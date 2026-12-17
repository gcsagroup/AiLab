use crate::{hub::digest, profile, records::text, runtime::sha256, weights};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
pub fn uid(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4().simple())
}
fn project(s: &str) -> Result<()> {
    ensure!(
        s.strip_prefix("project-").is_some_and(
            |v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        ),
        "项目编号无效"
    );
    Ok(())
}
#[derive(Default)]
pub struct Imports(Mutex<HashMap<String, Value>>);
impl Imports {
    pub fn inspect(&self, kind: &str, b: &Value) -> Result<Value> {
        project(text(b, "project_id"))?;
        let path = Path::new(text(b, "path"));
        ensure!(path.is_absolute(), "请输入本机绝对路径");
        let source = path.canonicalize()?;
        let source_for = text(b, "source_for");
        if kind == "models" {
            match source_for {
                "quantize" => ensure!(
                    source.is_file()
                        && source
                            .extension()
                            .is_some_and(|s| s.eq_ignore_ascii_case("gguf")),
                    "量化需要一个 F16、BF16 或 F32 的 GGUF 语言模型文件。"
                ),
                "convert" => ensure!(
                    source.is_dir() && source.join("config.json").is_file(),
                    "请选择包含 config.json、分词器和 Safetensors 权重的完整模型目录。"
                ),
                "" => (),
                _ => anyhow::bail!("未知的模型处理方式"),
            }
        }
        let mut info = json!({});
        let mut members = vec![];
        let mut name = source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut format = "gguf";
        let mut modality = "text";
        let mut fingerprint = None;
        if kind == "models"
            && source.is_dir()
            && source.join("config.json").is_file()
            && fs::read_dir(&source)?
                .flatten()
                .any(|e| e.path().extension().is_some_and(|s| s == "safetensors"))
        {
            let sf = weights::safetensors(&source)?;
            fingerprint = Some(text(&sf, "digest").to_owned());
            format = "safetensors";
            for f in sf["files"].as_array().unwrap() {
                members.push(json!({"source":source.join(text(f,"path")),"name":f["path"],"sha256":f["sha256"],"size":f["size"]}))
            }
            info["source_files"] = sf["files"].clone();
            // Preserve the original conversion fingerprint. The remote model has a
            // separate, pinned manifest which also includes these four files.
            if source_for.is_empty() && source.join("model.safetensors").is_file()
                && ["LICENSE","README.md","merges.txt","vocab.json"].iter().all(|f|source.join(f).is_file()) {
                let extras=["LICENSE","README.md","merges.txt","vocab.json"];
                if extras.iter().all(|f|source.join(f).symlink_metadata().is_ok_and(|m|m.is_file() && m.len()<=16<<20)) {
                    let more=extras.iter().map(|name| member(&source.join(name),name)).collect::<Result<Vec<_>>>()?;
                    if crate::remote::matches_model(&members,&more) { members.extend(more); }
                }
            }
        } else if kind == "models" {
            let files = if source.is_dir() {
                fs::read_dir(&source)?
                    .map(|e| Ok(e?.path()))
                    .collect::<std::io::Result<Vec<_>>>()?
            } else {
                vec![source.clone()]
            };
            let mut primary = None;
            let mut extra = vec![];
            let shard_name = regex::Regex::new(r"(?i)^(.*)-(\d{5})-of-(\d{5})\.gguf$")?;
            let mut other_shards = Vec::new();
            for f in files {
                if !f
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("gguf"))
                {
                    continue;
                }
                let name = f.file_name().unwrap().to_string_lossy().to_lowercase();
                if shard_name.captures(&name).is_some_and(|m| &m[2] != "00001") {
                    other_shards.push(f);
                    continue;
                }
                let role = if name.contains("mmproj") {
                    Some("projector")
                } else if name.contains("motion") {
                    Some("motion")
                } else {
                    None
                };
                if let Some(role) = role {
                    extra.push((role.to_owned(), f));
                    continue;
                }
                let metadata = weights::gguf(&f)?;
                if let Some(head) = metadata["specType"].as_str() {
                    let role = match head {
                        "draft-mtp" => "draft_mtp",
                        "draft-dflash" => "draft_dflash",
                        "draft-dspark" => "draft_dspark",
                        _ => "draft",
                    };
                    extra.push((role.to_owned(), f));
                    continue;
                }
                ensure!(
                    primary.is_none(),
                    "目录有多份主权重，请选择一个模型及其配套文件"
                );
                primary = Some(f);
            }
            let f = primary.context("缺少 GGUF 主权重")?;
            info = weights::gguf(&f)?;
            ensure!(!text(&info, "kind").is_empty(), "无法识别 GGUF 模型架构");
            modality = match text(&info, "kind") {
                "image" => "image",
                "video" => "video",
                "audio" => "audio",
                _ => "text",
            };
            if info["name"].is_string() {
                name = text(&info, "name").to_owned()
            }
            let count = info["splitCount"].as_u64().unwrap_or(1);
            let first = if count > 1 {
                ensure!(count <= 99999, "分片数量无效");
                let source_name = f
                    .file_name()
                    .and_then(|s| s.to_str())
                    .context("分片文件名无效")?;
                let m = shard_name
                    .captures(source_name)
                    .context("请选择完整 GGUF 分片目录或 00001 首分片")?;
                ensure!(
                    &m[2] == "00001" && m[3].parse::<u64>()? == count,
                    "GGUF 分片编号不符"
                );
                for i in 2..=count {
                    let part = f.with_file_name(format!("{}-{i:05}-of-{count:05}.gguf", &m[1]));
                    ensure!(part.is_file(), "缺少 GGUF 分片 {i}");
                    other_shards.retain(|p| p != &part);
                    extra.push((format!("shard_{i:05}"), part));
                }
                format!("model-00001-of-{count:05}.gguf")
            } else {
                "model.gguf".to_owned()
            };
            ensure!(other_shards.is_empty(), "目录包含其他模型的分片");
            crate::qwen4::validate(
                &info,
                extra.iter().filter(|(k, _)| k.starts_with("shard_")).map(|(_, p)| p.as_path()),
                extra.iter().find(|(k, _)| k == "projector").map(|(_, p)| p.as_path()),
            )?;
            members.push(member(&f, &first)?);
            let mut hashes = json!({});
            extra.sort_by(|a, b| a.0.cmp(&b.0));
            for (role, f) in extra {
                ensure!(hashes.get(&role).is_none(), "模型组件重复");
                let dest = role
                    .strip_prefix("shard_")
                    .map(|idx| format!("model-{idx}-of-{count:05}.gguf"))
                    .unwrap_or_else(|| format!("{role}.gguf"));
                let m = member(&f, &dest)?;
                hashes[&role] = m["sha256"].clone();
                members.push(m)
            }
            if !hashes.as_object().unwrap().is_empty() {
                fingerprint = Some(
                    if hashes.as_object().unwrap().len() == 1 && hashes["motion"].is_string() {
                        digest(&json!([members[0]["sha256"], hashes["motion"]]))
                    } else {
                        digest(&json!([
                            members[0]["sha256"],
                            hashes
                                .as_object()
                                .unwrap()
                                .iter()
                                .map(|(k, v)| json!([k, v]))
                                .collect::<Vec<_>>()
                        ]))
                    },
                );
                info["component_digests"] = hashes;
                if info["component_digests"]["motion"].is_string() {
                    modality = "video";
                    info["pipeline"] = "animatediff-sd15".into()
                }
            }
        } else if kind=="datasets" {
            ensure!(source.is_file() && source.extension().is_some_and(|e|e.eq_ignore_ascii_case("jsonl")) && source.metadata()?.len()<=4<<20,"请选择不超过 4 MiB 的 SFT JSONL 文件。");
            let bytes=fs::read(&source)?;
            let mut samples=0;
            for (index,line) in std::str::from_utf8(&bytes)?.lines().enumerate(){
                if line.trim().is_empty(){continue}
                ensure!(crate::remote::valid_sample(line),"第 {} 行需要 messages 格式的纯文本对话，以助手回答结束。",index+1);
                samples+=1;
            }
            ensure!(samples>0,"数据文件中没有有效对话。");
            info=json!({"schema":"sft","sample_count":samples});
            format="jsonl";
            let entry=member(&source,"train.jsonl")?;
            ensure!(entry["sha256"]==hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes)),"检查期间数据已改变");
            members.push(entry);
        } else {
            ensure!(
                kind == "materials" && source.is_file() && source.metadata()?.len() <= 128 << 20,
                "素材需为本机图片或音频文件"
            );
            let bytes = fs::read(&source)?;
            if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                ensure!(
                    bytes.len() >= 33
                        && &bytes[12..16] == b"IHDR"
                        && bytes[24] == 8
                        && matches!(bytes[25], 2 | 6)
                        && bytes[28] == 0,
                    "需要非隔行的 8-bit RGB/RGBA PNG"
                );
                let w = u32::from_be_bytes(bytes[16..20].try_into()?);
                let h = u32::from_be_bytes(bytes[20..24].try_into()?);
                ensure!(
                    w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 32_000_000,
                    "素材尺寸超出范围"
                );
                info = json!({"width":w,"height":h});
                format = "png";
                modality = "image";
            } else {
                check_wav(&bytes)?;
                format = "wav";
                modality = "audio"
            }
            members.push(member(&source, &format!("source.{format}"))?);
        }
        if source_for == "quantize" {
            ensure!(
                format == "gguf"
                    && info["kind"] == "text"
                    && info["floatWeights"] == true
                    && info["splitCount"].as_u64().unwrap_or(1) <= 1
                    && info["component_digests"].is_null(),
                "此文件不能用于量化。请选择单文件 F16、BF16 或 F32 语言 GGUF。"
            );
        } else if source_for == "convert" {
            ensure!(
                format == "safetensors" && modality == "text",
                "格式转换需要含配置、分词器和全部 Safetensors 权重的语言模型目录。"
            );
        }
        let sha = fingerprint.unwrap_or_else(|| text(&members[0], "sha256").to_owned());
        let size: u64 = members.iter().map(|m| m["size"].as_u64().unwrap()).sum();
        let id = uid("plan");
        if !text(b, "name").is_empty() {
            name = text(b, "name").to_owned()
        }
        let mut result = json!({"id":id,"plan_id":id,"can_import":true,"manifest_digest":sha,"name":name,"format":format.to_uppercase(),
            "file_count":members.len(),"total_bytes":size,"blocking":[],"warnings":[],"trust_class":"restricted_weights",
            "loader":if format=="safetensors"{"ailab.safetensors_conversion"}else{"ailab.gguf"},"execution_boundary":{
                "scope_semantics":"loader_policy_not_os_permissions","process":"separate_process","os_sandbox":false,
                "filesystem":"current_user_permissions","network":"offline_loader_options_not_os_block",
                "credentials":"environment_allowlist_not_filesystem_denial","custom_code":"not_supported"}});
        if kind=="datasets"{ result=json!({"id":id,"plan_id":id,"can_import":true,"manifest_digest":sha,"name":name,"file_count":1,"total_bytes":size,"schema":"SFT JSONL","sample_count":info["sample_count"]}); }
        let mut plans = self.0.lock().unwrap();
        if plans.len() >= 128 {
            if let Some(k) = plans.keys().next().cloned() {
                plans.remove(&k);
            }
        }
        plans.insert(id,json!({"kind":kind,"project":b["project_id"],"sha":sha,"format":format,"name":name,"modality":modality,"bytes":size,"info":info,"files":members}));
        Ok(result)
    }
    pub fn confirm(&self, dir: &Path, kind: &str, b: &Value) -> Result<Value> {
        let mut plans = self.0.lock().unwrap();
        let p = plans
            .get_mut(text(b, "plan_id"))
            .context("请重新检查所选文件")?;
        ensure!(
            p["kind"] == kind
                && p["sha"] == b["manifest_digest"]
                && (b["project_id"].is_null() || p["project"] == b["project_id"]),
            "导入计划已变化"
        );
        if !p["result"].is_null() {
            return Ok(p["result"].clone());
        }
        fs::create_dir_all(dir)?;
        let stage = tempfile::tempdir_in(dir)?;
        let id = uid(if kind == "models" {
            "local"
        } else if kind=="datasets" { "dataset" } else {
            "material"
        });
        let dest = dir.join(&id);
        for m in p["files"].as_array().unwrap() {
            let out = stage.path().join(text(m, "name"));
            fs::copy(PathBuf::from(text(m, "source")), &out)?;
            ensure!(
                sha256(&out)? == m["sha256"],
                "复制期间文件已变化，请重新检查模型"
            )
        }
        let fmt = text(p, "format");
        let info = &p["info"];
        let path = if fmt == "safetensors" {
            dest.clone()
        } else {
            dest.join(text(&p["files"][0], "name"))
        };
        let mut row = json!({"id":id,"name":p["name"],"project_id":p["project"],"modality":p["modality"],"kind":p["modality"],"format":fmt,
            "path":path,"version_id":p["sha"],"manifest_digest":p["sha"],"total_bytes":p["bytes"],"status":"ready","execution_available":kind=="models"&&fmt=="gguf",
            "default_engine":"ailab-gguf","media_type":match fmt{"png"=>"image/png","wav"=>"audio/wav",_=>"application/octet-stream"}});
        for key in [
            "source_files", "schema", "sample_count",
            "component_digests",
            "width",
            "height",
            "pipeline",
        ] {
            if !info[key].is_null() {
                row[key] = info[key].clone()
            }
        }
        row["gguf_quantizable"] = json!(
            fmt == "gguf"
                && info["kind"] == "text"
                && info["floatWeights"] == true
                && info["component_digests"].is_null()
        );
        row["gguf_has_experts"] = info["experts"].clone();
        if info["pipeline"] == crate::qwen4::PIPELINE {
            row["supports_thinking"] = true.into();
            row["supports_media"] = info["component_digests"]["projector"].is_string().into();
        }
        fs::rename(stage.path(), &dest)?;
        if let Err(e) = profile::save(&dir.join(format!("{id}.json")), &row) {
            fs::remove_dir_all(&dest)?;
            return Err(e);
        }
        p["result"] = row.clone();
        Ok(row)
    }
}
fn member(file: &Path, name: &str) -> Result<Value> {
    ensure!(file.symlink_metadata()?.is_file(), "模型文件不能是链接");
    Ok(json!({"source":file,"name":name,"size":file.metadata()?.len(),"sha256":sha256(file)?}))
}
fn check_wav(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE",
        "请选择 PNG 或 WAV"
    );
    let mut at = 12;
    let mut align = 0u64;
    let mut audio = 0u64;
    while at + 8 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into()?) as usize;
        let a = at + 8;
        let end = a.checked_add(len).context("WAV 块长度无效")?;
        ensure!(end <= bytes.len(), "WAV 数据不完整");
        if &bytes[at..at + 4] == b"fmt " && len >= 16 {
            let u16_at = |i: usize| u16::from_le_bytes([bytes[a + i], bytes[a + i + 1]]);
            let channels = u16_at(2);
            let bits = u16_at(14);
            let rate = u32::from_le_bytes(bytes[a + 4..a + 8].try_into()?);
            ensure!(
                matches!(channels, 1 | 2)
                    && (8000..=192000).contains(&rate)
                    && (u16_at(0) == 1 && matches!(bits, 8 | 16 | 24 | 32)
                        || u16_at(0) == 3 && bits == 32)
                    && u16_at(12) == channels * bits / 8,
                "WAV 格式无效"
            );
            align = u64::from(u16_at(12));
        } else if &bytes[at..at + 4] == b"data" {
            audio += len as u64
        }
        at = end + len % 2;
    }
    ensure!(
        align > 0 && audio > 0 && audio % align == 0,
        "WAV 音频数据无效"
    );
    Ok(())
}

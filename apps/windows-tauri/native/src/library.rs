use crate::{
    hub::{digest, now},
    imports::uid,
    records::{self, text},
    runtime::sha256,
    service::Service,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};
#[derive(Default)]
pub struct Library {
    pub write: Mutex<()>,
    exports: Mutex<HashMap<String, Value>>,
}
fn mime_kind(f: &Value) -> &'static str {
    match text(f, "media_type") {
        "text/plain" => "text",
        "image/png" => "image",
        "video/mp4" => "video",
        "audio/wav" => "audio",
        _ => "",
    }
}
fn artifact_draft(a: &Value, f: &Value) -> Value {
    let mut draft = a["snapshot"].clone();
    if f["media_type"] == "image/png" && f["image_index"].is_u64() && f["seed"].is_u64() {
        draft["runtime"]["seed"] = f["seed"].clone();
        draft["runtime"]["image_count"] = 1.into();
    }
    draft
}
fn recipe(a: &Value, f: &Value) -> Value {
    let mut r = artifact_draft(a, f);
    r["project_id"] = a["project_id"].clone();
    r["task_id"] = a["task_id"].clone();
    r["attempt_id"] = a["id"].clone();
    r["requested_config"] = r["runtime"].clone();
    r["effective_config"] = a["effective_config"].clone();
    if f["image_index"].is_u64() {
        r["effective_config"]["seed"] = r["runtime"]["seed"].clone();
        r["effective_config"]["image_count"] = 1.into();
    }
    for k in ["model_version_id", "model_manifest_digest"] {
        r[k] = a["effective_config"][k].clone()
    }
    if let Some(m) = a["material_identity"].as_object() {
        r.as_object_mut().unwrap().extend(m.clone())
    }
    r
}
fn artifact(a: &Value, id: &str) -> Result<Value> {
    let f = a["artifacts"]
        .as_array()
        .and_then(|items| items.iter().find(|f| f["id"] == id))
        .cloned()
        .context("来源产物不存在")?;
    // Completed images remain usable if a later image failed or was cancelled.
    ensure!(
        a["state"] == "succeeded"
            || (matches!(text(a, "state"), "failed" | "cancelled")
                && f["media_type"] == "image/png"
                && f["image_index"].is_u64()),
        "来源运行没有成功完成"
    );
    Ok(f)
}
#[test]
fn batch_work_uses_the_chosen_image_seed() -> Result<()> {
    let mut a = json!({"state":"succeeded","snapshot":{"kind":"image","runtime":{"seed":41,"image_count":2,"width":640}},
        "effective_config":{"seed":41,"image_count":2,"width":640},
        "artifacts":[{"id":"one","media_type":"image/png","image_index":1,"seed":41},
                     {"id":"two","media_type":"image/png","image_index":2,"seed":42}]});
    let second = artifact(&a, "two")?;
    let r = recipe(&a, &second);
    for key in ["runtime", "requested_config", "effective_config"] {
        assert_eq!(r[key]["seed"], 42);
        assert_eq!(r[key]["image_count"], 1);
        assert_eq!(r[key]["width"], 640);
    }
    assert_eq!(artifact_draft(&a, &second)["runtime"], r["runtime"]);
    assert_eq!(a["snapshot"]["runtime"]["seed"], 41);
    a["state"] = "cancelled".into();
    assert!(artifact(&a, "one").is_ok());
    assert!(artifact(&a, "absent").is_err());
    Ok(())
}
fn check(f: &Value) -> Result<()> {
    let p = Path::new(text(f, "path"));
    ensure!(
        p.metadata()?.len() == f["size"].as_u64().context("产物大小无效")?
            && sha256(p)? == f["sha256"],
        "作品文件大小或摘要已变化"
    );
    Ok(())
}
pub fn visible(w: Value) -> Value {
    let mut w = records::public(w, &["history", "recipe"]);
    if !mime_kind(&w).is_empty() {
        w["kind"] = mime_kind(&w).into()
    }
    w
}
pub fn create_work(s: &Service, b: &Value) -> Result<Value> {
    let a = s.row(text(b, "attempt_id"), "attempt", b["project_id"].as_str())?;
    let f = artifact(&a, text(b, "artifact_id"))?;
    check(&f)?;
    if let Some(w) = records::list(&s.trials(), "work", a["project_id"].as_str())?
        .into_iter()
        .find(|w| w["artifact_id"] == f["id"])
    {
        return Ok(visible(w));
    }
    let w = json!({"id":uid("work"),"project_id":a["project_id"],"kind":a["snapshot"]["kind"],"name":f["name"],"attempt_id":a["id"],"artifact_id":f["id"],"media_type":f["media_type"],"text":f["text"],"artifacts":[f],"recipe":recipe(&a, &f),"created_at":now(),"revision":1});
    s.save_row(&w)?;
    let mut a = a;
    if !a["saved_work_artifact_ids"].is_array() {
        a["saved_work_artifact_ids"] = json!([])
    }
    if !a["saved_work_artifact_ids"]
        .as_array()
        .unwrap()
        .contains(&f["id"])
    {
        a["saved_work_artifact_ids"]
            .as_array_mut()
            .unwrap()
            .push(f["id"].clone());
        s.save_row(&a)?
    }
    Ok(visible(w))
}
fn sourced(s: &Service, id: &str, p: Option<&str>) -> Result<(Value, Value, Value, Value)> {
    let w = s.row(id, "work", p)?;
    let a = s.row(text(&w, "attempt_id"), "attempt", w["project_id"].as_str())?;
    let f = artifact(&a, text(&w, "artifact_id"))?;
    ensure!(w["artifacts"][0]["sha256"] == f["sha256"], "作品来源已变化");
    let r = if w["recipe"].is_object() {
        w["recipe"].clone()
    } else {
        recipe(&a, &f)
    };
    Ok((w, a, f, r))
}
pub fn image_material(s: &Service, w: &Value, f: &Value, name: &str) -> Result<Value> {
    ensure!(
        f["media_type"] == "image/png" && records::valid_id(text(f, "id"), "artifact", 32),
        "仅可将 PNG 图片作品用作首帧"
    );
    check(f)?;
    let bytes = fs::read(text(f, "path"))?;
    ensure!(
        bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "PNG 文件无效"
    );
    let id = text(f, "id").replacen("artifact-", "material-", 1);
    let dir = s.trials().join(&id);
    let dest = dir.join("source.png");
    let existing = s.trials().join(format!("{id}.json"));
    let mut row = if existing.exists() {
        let row = s.row(&id, "material", w["project_id"].as_str())?;
        ensure!(row["manifest_digest"] == f["sha256"], "素材来源不符");
        row
    } else {
        json!({"id":id,"project_id":w["project_id"],"name":if name.is_empty(){text(w,"name")}else{name},"status":"ready","kind":"image","format":"png","media_type":"image/png","width":u32::from_be_bytes(bytes[16..20].try_into()?),"height":u32::from_be_bytes(bytes[20..24].try_into()?),"version_id":f["sha256"],"manifest_digest":f["sha256"],"total_bytes":bytes.len(),"source_work_id":w["id"],"source_attempt_id":w["attempt_id"],"created_at":now()})
    };
    fs::create_dir_all(&dir)?;
    if dest.exists() {
        ensure!(sha256(&dest)? == f["sha256"], "已保存的素材文件不匹配")
    } else {
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(&bytes)?;
        temp.persist_noclobber(&dest)?;
    }
    row["path"] = json!(dest);
    s.save_row(&row)?;
    Ok(row)
}
fn active(a: &Value) -> bool {
    matches!(text(a, "state"), "running" | "queued" | "cancelling")
}
fn owned(dir: &Path, id: &str) -> Result<PathBuf> {
    let path = dir.join(id);
    if path.try_exists()? {
        ensure!(
            !path.symlink_metadata()?.is_symlink()
                && path.canonicalize()?.parent() == Some(dir.canonicalize()?.as_path()),
            "存储目录已变化"
        )
    }
    Ok(path)
}
pub fn remove(s: &Service, kind: &str, id: &str, project: Option<&str>) -> Result<Value> {
    let p = project.context("请选择当前项目")?;
    let dir = s.trials();
    if kind == "model" && records::valid_id(id, "hf", 24) {
        ensure!(
            !s.attempts(Some(p), None)
                .iter()
                .any(|a| active(a) && a["snapshot"]["model_id"] == id),
            "模型正在运行"
        );
        s.resident.lock().unwrap().take();
        s.hub.remove_model(id, p)?;
        return Ok(json!({"deleted":true}));
    }
    let row = s.row(id, kind, Some(p))?;
    let attempts = s.attempts(Some(p), None);
    if kind == "local" || kind == "material" {
        ensure!(
            !attempts.iter().any(|a| active(a)
                && (a["snapshot"]["model_id"] == id
                    || a["material_id"] == id
                    || a["effective_config"]["decision_material_ids"]
                        .as_array()
                        .is_some_and(|v| v.contains(&json!(id))))),
            "资源正在使用，请等待运行结束"
        );
        if kind == "local" {
            s.resident.lock().unwrap().take();
        }
        let own = owned(&dir, id)?;
        if own.is_dir()
            && (kind == "local" || Path::new(text(&row, "path")).parent() == Some(own.as_path()))
        {
            fs::remove_dir_all(own)?;
        }
    } else if kind == "work" {
        let mut a = s.row(text(&row, "attempt_id"), "attempt", Some(p))?;
        let f = artifact(&a, text(&row, "artifact_id"))?;
        let dest = Path::new(text(&f, "path"));
        let parent = owned(&dir, text(&a, "id"))?;
        ensure!(
            dest.parent() == Some(parent.as_path()),
            "作品文件位于来源目录之外"
        );
        for m in records::list(&dir, "material", Some(p))? {
            if Path::new(text(&m, "path")) == dest {
                ensure!(
                    !attempts
                        .iter()
                        .any(|other| active(other) && other["material_id"] == m["id"]),
                    "关联素材正在使用"
                );
                check(&f)?;
                let own = owned(&dir, text(&m, "id"))?;
                fs::create_dir_all(&own)?;
                let new = own.join("source.png");
                fs::copy(dest, &new)?;
                let mut m = m;
                m["path"] = json!(new);
                s.save_row(&m)?;
            }
        }
        if dest.exists() {
            fs::remove_file(dest)?
        }
        a["artifacts"]
            .as_array_mut()
            .unwrap()
            .retain(|i| i["id"] != f["id"]);
        if let Some(v) = a["saved_work_artifact_ids"].as_array_mut() {
            v.retain(|i| i != &f["id"])
        }
        if a["artifacts"].as_array().unwrap().is_empty() || f["media_type"] == "text/plain" {
            a["output_text"] = "".into();
            a["reasoning_text"] = "".into();
            a["result"] = Value::Null;
            a["events"] = json!([])
        }
        s.save_row(&a)?;
    }
    fs::remove_file(dir.join(format!("{id}.json")))?;
    Ok(json!({"deleted":true}))
}
pub fn converted_model(s: &Service, id: &str, p: Option<&str>) -> Result<Value> {
    let a = s.row(id, "attempt", p)?;
    ensure!(
        a["state"] == "succeeded"
            && matches!(text(&a["snapshot"], "operation"), "convert" | "quantize"),
        "请先完成模型转换"
    );
    let f = &a["converted_weight"];
    let src = Path::new(text(f, "file"));
    ensure!(
        src.parent() == Some(s.trials().join(id).as_path()) && sha256(src)? == f["sha"],
        "转换产物已变化"
    );
    let mid = id.replacen("attempt-", "local-", 1);
    if s.trials().join(format!("{mid}.json")).exists() {
        return s.row(&mid, "local", a["project_id"].as_str());
    }
    let dir = owned(&s.trials(), &mid)?;
    fs::create_dir_all(&dir)?;
    let dest = dir.join("model.gguf");
    if !dest.is_file() {
        if fs::hard_link(src, &dest).is_err() {
            fs::copy(src, &dest)?;
        }
    }
    ensure!(sha256(&dest)? == f["sha"], "保存的模型摘要不一致");
    let r = json!({"id":mid,"project_id":a["project_id"],"name":f["name"],"kind":"text","modality":"text","format":"gguf","status":"ready","execution_available":true,
        "path":dest,"version_id":f["sha"],"manifest_digest":f["sha"],"total_bytes":f["size"],"default_engine":"ailab-gguf","media_type":"application/octet-stream",
        "source_model_id":a["snapshot"]["model_id"],"source_model_version_id":a["effective_config"]["model_version_id"],"source_attempt_id":id,"gguf_precision":a["effective_config"]["target_format"]});
    s.save_row(&r)?;
    Ok(r)
}
fn parse_movie(bytes: &[u8]) -> Option<u64> {
    fn atom<'a>(mut b: &'a [u8], tag: &[u8]) -> Option<&'a [u8]> {
        while b.len() >= 8 {
            let mut len = u32::from_be_bytes(b[..4].try_into().ok()?) as u64;
            let mut head = 8;
            if len == 1 {
                len = u64::from_be_bytes(b.get(8..16)?.try_into().ok()?);
                head = 16
            } else if len == 0 {
                len = b.len() as u64
            }
            let n = usize::try_from(len).ok()?;
            if n < head || n > b.len() {
                return None;
            }
            if &b[4..8] == tag {
                return b.get(head..n);
            }
            b = &b[n..]
        }
        None
    }
    let movie = atom(bytes, b"moov")?;
    if atom(bytes, b"moof").is_some() || atom(movie, b"mvex").is_some() {
        return None;
    }
    let h = atom(movie, b"mvhd")?;
    let (scale, ticks) = match *h.first()? {
        0 if h.len() == 100 => (
            u32::from_be_bytes(h[12..16].try_into().ok()?),
            u32::from_be_bytes(h[16..20].try_into().ok()?) as u64,
        ),
        1 if h.len() == 112 => (
            u32::from_be_bytes(h[20..24].try_into().ok()?),
            u64::from_be_bytes(h[24..32].try_into().ok()?),
        ),
        _ => return None,
    };
    (ticks.checked_mul(1000)?.checked_div(scale as u64)).filter(|n| (1..=3600000).contains(n))
}
fn content_text(v: &Value) -> Result<String> {
    if let Some(s) = v["text"].as_str() {
        return Ok(s.into());
    }
    let mut out = "WEBVTT\n\n".to_owned();
    let time = |n: u64| {
        format!(
            "{:02}:{:02}:{:02}.{:03}",
            n / 3600000,
            n / 60000 % 60,
            n / 1000 % 60,
            n % 1000
        )
    };
    for (i, c) in v["cues"]
        .as_array()
        .context("字幕内容无效")?
        .iter()
        .enumerate()
    {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            time(c["start_ms"].as_u64().context("字幕起始时间无效")?),
            time(c["end_ms"].as_u64().context("字幕截止时间无效")?),
            text(c, "text")
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        ))
    }
    Ok(out)
}
fn check_text(s: &str, max: usize) -> Result<()> {
    ensure!(
        !s.trim().is_empty()
            && s.chars().count() <= max
            && !s
                .chars()
                .any(|c| matches!(c,'\0'..='\u{8}'|'\u{B}'..='\u{1F}')),
        "文字为空、过长或包含无效字符"
    );
    Ok(())
}
pub fn work(
    s: &Service,
    id: &str,
    action: &str,
    method: &str,
    b: &Value,
    params: &HashMap<String, String>,
    key: &str,
) -> Result<Value> {
    let p = params
        .get("project_id")
        .map(String::as_str)
        .or_else(|| b["project_id"].as_str());
    let (mut w, a, f, r) = sourced(s, id, p)?;
    if action != "favorite" {
        check(&f)?
    }
    let kw = text(&w, "project_id");
    match (method, action) {
        ("PATCH", "favorite") => {
            ensure!(p == Some(kw) && b["favorite"].is_boolean(), "收藏参数无效");
            w["favorite"] = b["favorite"].clone();
            s.save_row(&w)?;
            Ok(visible(w))
        }
        ("GET", "recipe") => Ok(
            json!({"work":visible(w.clone()),"recipe":r,"source_work_id":id,"source_attempt_id":a["id"],"source_recipe_digest":digest(&r)}),
        ),
        ("POST", "materials") => image_material(s, &w, &f, text(b, "name")),
        ("POST", "reuse-task") => {
            ensure!(p == Some(kw) && !key.is_empty(), "复用任务请求无效");
            let draft = artifact_draft(&a, &f);
            let model = s
                .models(p)?
                .into_iter()
                .find(|m| m["id"] == draft["model_id"])
                .context("原配方引用的模型已删除")?;
            ensure!(
                (r["model_version_id"].is_null() || r["model_version_id"] == model["version_id"])
                    && (r["model_manifest_digest"].is_null()
                        || r["model_manifest_digest"] == model["manifest_digest"]),
                "模型版本已变化"
            );
            if let Some(mid) = a["material_id"]
                .as_str()
                .or_else(|| draft["input"]["material_id"].as_str())
            {
                let m = s.row(mid, "material", p)?;
                ensure!(
                    r["input_image_manifest_digest"].is_null()
                        || r["input_image_manifest_digest"] == m["manifest_digest"],
                    "素材已变化"
                )
            }
            Ok(
                json!({"id":format!("task-{}",&digest(&json!([id,key]))[..32]),"project_id":kw,"kind":draft["kind"],"operation":"generate","name":format!("{} · 配方复用",text(&w,"name")),"draft_revision":1,"draft":draft,"source_work_id":id,"source_attempt_id":a["id"],"source_recipe_digest":digest(&r),"created_at":now()}),
            )
        }
        (_, "revisions") => {
            let (kind, original, basis, duration) = match mime_kind(&f) {
                "text" => (
                    "text",
                    json!({"text":fs::read_to_string(text(&f,"path"))?}),
                    "artifact_text",
                    None,
                ),
                "audio" => (
                    "voice_script",
                    json!({"text":r["input"]["prompt"]}),
                    "snapshot_prompt",
                    None,
                ),
                "video" => (
                    "subtitles",
                    json!({"cues":[]}),
                    "no_embedded_subtitle_source",
                    parse_movie(&fs::read(text(&f, "path"))?),
                ),
                _ => bail!("此作品不支持文字修订"),
            };
            let history = w["history"].as_array().cloned().unwrap_or_default();
            if method == "GET" {
                let limit = params
                    .get("limit")
                    .map(|v| v.parse::<usize>())
                    .transpose()?
                    .unwrap_or(100);
                ensure!((1..=100).contains(&limit), "版本分页参数无效");
                let before = params
                    .get("before_revision")
                    .map(|v| v.parse::<u64>())
                    .transpose()?
                    .unwrap_or(u64::MAX);
                let rows: Vec<_> = history
                    .into_iter()
                    .filter(|v| v["revision"].as_u64().unwrap_or(0) < before)
                    .collect();
                let more = rows.len() > limit;
                let items = &rows[rows.len().saturating_sub(limit)..];
                return Ok(
                    json!({"work_id":id,"work_revision":w["revision"],"current_revision_id":w["current_revision_id"],"content_kind":kind,"duration_ms":duration,"original":{"revision_id":null,"artifact_id":f["id"],"sha256":f["sha256"],"content":original,"basis":basis},"items":items,"has_more":more,"next_before_revision":if more{items[0]["revision"].clone()}else{Value::Null}}),
                );
            }
            ensure!(method == "POST" && !key.is_empty(), "保存修订需要请求编号");
            let sign = digest(b);
            if let Some(rev) = history.iter().find(|v| v["request_key"] == key) {
                ensure!(rev["request_digest"] == sign, "重试内容已变化");
                return Ok(json!({"work":visible(w),"revision":rev}));
            }
            ensure!(
                w["revision"] == b["expected_revision"]
                    && w["current_revision_id"] == b["parent_revision_id"]
                    && b["content_kind"] == kind,
                "作品版本或内容类型已变化"
            );
            let content = &b["content"];
            if kind == "subtitles" {
                let d = duration.context("无法确认视频时长")?;
                let cues = content["cues"].as_array().context("字幕列表缺失")?;
                ensure!(cues.len() <= 200, "字幕条数过多");
                let (mut end, mut count) = (0, 0);
                for c in cues {
                    let a = c["start_ms"].as_u64().context("字幕时间无效")?;
                    let b = c["end_ms"].as_u64().context("字幕时间无效")?;
                    let t = text(c, "text");
                    check_text(t, 500)?;
                    count += t.chars().count();
                    ensure!(
                        a >= end
                            && b > a
                            && b <= d
                            && count <= 16000
                            && !t.contains("-->")
                            && !t.contains("\n\n")
                            && t.lines().count() <= 3,
                        "字幕参数无效"
                    );
                    end = b
                }
            } else {
                check_text(text(content, "text"), 16000)?
            }
            let old = history.last().map(|v| &v["content"]).unwrap_or(&original);
            let old = content_text(old)?;
            let new = content_text(content)?;
            ensure!(new != old, "修订内容与父版本相同");
            let old: Vec<_> = old.split('\n').collect();
            let new: Vec<_> = new.split('\n').collect();
            let first = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
            let last = old[first..]
                .iter()
                .rev()
                .zip(new[first..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let diff = old[first..old.len() - last]
                .iter()
                .map(|v| format!("- {v}"))
                .chain(
                    new[first..new.len() - last]
                        .iter()
                        .map(|v| format!("+ {v}")),
                )
                .collect::<Vec<_>>()
                .join("\n");
            let rev = json!({"id":uid("revision"),"work_id":id,"artifact_id":uid("artifact"),"revision":w["revision"].as_u64().unwrap_or(1)+1,"parent_revision_id":b["parent_revision_id"],"content_kind":kind,"content":content,"editor":"user_action","source_artifact_sha256":f["sha256"],"changes":{"diff":diff},"created_at":now(),"request_key":key,"request_digest":sign});
            w["revision"] = rev["revision"].clone();
            w["current_revision_id"] = rev["id"].clone();
            let mut history = history;
            history.push(rev.clone());
            w["history"] = json!(history);
            s.save_row(&w)?;
            Ok(json!({"work":visible(w),"revision":rev}))
        }
        _ => bail!("作品操作无效"),
    }
}
enum Payload {
    File(PathBuf),
    Data(Vec<u8>),
}
fn json_bytes(v: &Value) -> Result<Vec<u8>> {
    let mut b = serde_json::to_vec_pretty(v)?;
    b.push(b'\n');
    Ok(b)
}
fn exports(s: &Service, v: &Value) -> Result<Vec<(Value, Payload)>> {
    let id = text(v, "object_id");
    let p = v["project_id"].as_str();
    let mut files = vec![];
    let data = |name: &str, b: Vec<u8>| {
        (
            json!({"path":name,"size":b.len(),"sha256":hex::encode(Sha256::digest(&b))}),
            Payload::Data(b),
        )
    };
    if v["object_type"] == "model" {
        let m = s.row(id, "local", p)?;
        ensure!(m["source_attempt_id"].is_string(), "请选择已保存的转换模型");
        let precision = text(&m, "gguf_precision");
        ensure!(
            precision
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_'),
            "模型精度无效"
        );
        let file = PathBuf::from(text(&m, "path"));
        ensure!(sha256(&file)? == m["manifest_digest"], "模型已变化");
        let item = json!({"path":format!("model-{precision}.gguf"),"size":file.metadata()?.len(),"sha256":m["manifest_digest"]});
        files.push((item.clone(), Payload::File(file)));
        let mut desc = item;
        for (dest, src) in [
            ("source_model_id", "source_model_id"),
            ("source_version", "source_model_version_id"),
            ("attempt_id", "source_attempt_id"),
            ("target_format", "gguf_precision"),
        ] {
            desc[dest] = m[src].clone()
        }
        files.push(data("conversion.json", json_bytes(&desc)?));
    } else {
        ensure!(v["object_type"] == "work", "导出对象类型无效");
        let (w, a, f, r) = sourced(s, id, p)?;
        check(&f)?;
        let ext = match mime_kind(&f) {
            "text" => "txt",
            "image" => "png",
            "video" => "mp4",
            "audio" => "wav",
            _ => bail!("作品格式无效"),
        };
        files.push((
            json!({"path":format!("original.{ext}"),"size":f["size"],"sha256":f["sha256"]}),
            Payload::File(PathBuf::from(text(&f, "path"))),
        ));
        files.push(data("recipe.json", json_bytes(&r)?));
        if let Some(revision) = v["work_revision_id"].as_str() {
            let rev = w["history"]
                .as_array()
                .and_then(|a| a.iter().find(|v| v["id"] == revision))
                .context("作品版本不存在")?;
            let file = match text(rev, "content_kind") {
                "text" => "revised-text.txt",
                "subtitles" => "subtitles.vtt",
                "voice_script" => "voice-script.txt",
                _ => bail!("修订内容无效"),
            };
            files.push(data(file, content_text(&rev["content"])?.into_bytes()));
            files.push(data(
                "revision.json",
                json_bytes(&records::public(
                    rev.clone(),
                    &["request_key", "request_digest"],
                ))?,
            ));
        }
        files.push(data("manifest.json",json_bytes(&json!({"work_id":id,"attempt_id":a["id"],"artifact_id":f["id"],"work_revision_id":v["work_revision_id"],"files":files.iter().map(|(v,_)|v).collect::<Vec<_>>()}))?));
    }
    Ok(files)
}
impl Library {
    pub fn export(&self, s: &Service, prepare: bool, b: &Value) -> Result<Value> {
        let mut plans = self.exports.lock().unwrap();
        if prepare {
            let target = PathBuf::from(text(b, "target_dir"));
            ensure!(
                target.is_absolute()
                    && s.grants.lock().unwrap().get(text(b, "grant_id")) == Some(&target),
                "请使用目录选择窗口指定导出位置"
            );
            let dir = target.canonicalize()?;
            ensure!(
                dir.is_dir() && !dir.starts_with(s.trials().canonicalize()?),
                "请选择作品库外的保存目录"
            );
            let files = exports(s, b)?
                .into_iter()
                .map(|(i, _)| i)
                .collect::<Vec<_>>();
            let id = uid("exportplan");
            let mut plan = json!({"id":id,"project_id":b["project_id"],"object_type":b["object_type"],"object_id":b["object_id"],"work_revision_id":b["work_revision_id"],"target_dir":target,"files":files});
            plan["plan_digest"] = digest(&plan).into();
            if plans.len() >= 128 {
                if let Some(k) = plans.keys().next().cloned() {
                    plans.remove(&k);
                }
            }
            plans.insert(id, plan.clone());
            plan["can_export"] = true.into();
            plan["blocking"] = json!([]);
            plan["dependencies"] = json!([]);
            plan["file_count"] = files.len().into();
            plan["total_bytes"] = files
                .iter()
                .map(|v| v["size"].as_u64().unwrap_or(0))
                .sum::<u64>()
                .into();
            return Ok(plan);
        }
        let id = text(b, "plan_id");
        ensure!(records::valid_id(id, "exportplan", 32), "无效的导出计划");
        let eid = id.replacen("exportplan-", "export-", 1);
        if let Ok(row) = s.row(&eid, "export", None) {
            if row["plan_digest"] == b["plan_digest"] {
                return Ok(row);
            }
        }
        let plan = plans.get(id).context("请重新检查导出清单")?;
        ensure!(plan["plan_digest"] == b["plan_digest"], "导出计划已变化");
        let files = exports(s, plan)?;
        ensure!(
            plan["files"] == json!(files.iter().map(|(v, _)| v).collect::<Vec<_>>()),
            "导出文件清单已变化"
        );
        let dir = Path::new(text(plan, "target_dir"));
        let dest = dir.join(format!("AiLab-{eid}"));
        ensure!(!dest.try_exists()?, "目标目录已存在");
        let stage = tempfile::tempdir_in(dir)?;
        for (item, content) in files {
            let to = stage.path().join(records::safe_path(text(&item, "path"))?);
            match content {
                Payload::File(f) => {
                    fs::copy(f, &to)?;
                }
                Payload::Data(bytes) => fs::write(&to, bytes)?,
            }
            ensure!(sha256(&to)? == item["sha256"], "导出期间文件已变化")
        }
        let mut row = json!({"id":eid,"task_id":format!("task-{eid}"),"attempt_id":eid.replacen("export-","attempt-",1),"project_id":plan["project_id"],"object_type":plan["object_type"],"object_id":plan["object_id"],"work_revision_id":plan["work_revision_id"],"plan_digest":plan["plan_digest"],"state_version":1,"created_at":now(),"allowed_actions":[],"state":"running",
            "journal":{"stage":stage.path(),"dir":dir,"files":plan["files"]}});
        s.save_row(&row)?;
        fs::rename(stage.path(), &dest)?;
        row["state"] = "succeeded".into();
        row["state_version"] = 2.into();
        row["verified_path"] = json!(dest);
        row.as_object_mut().unwrap().remove("journal");
        s.save_row(&row)?;
        Ok(row)
    }
}

//! Project-scoped Windows remote execution. Local GGUF tasks never enter this module.
use crate::{
    hub::now,
    imports::uid,
    profile,
    records::{self, page, public, text},
    remote_protocol::{self as wire, digest, Executor},
    service::Service,
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    },
};

#[derive(Default)]
pub struct Remote {
    registry: Mutex<()>,
    jobs: Mutex<Jobs>,
}
#[derive(Default)]
struct Jobs {
    plans: HashMap<String, Plan>,
    running: HashMap<String, Arc<AtomicBool>>,
}
struct Plan {
    started: Instant,
    task: Value,
    target: Value,
    snapshot: Value,
    paths: Vec<PathBuf>,
    summary: Value,
}

fn validate_project(p: &str) -> Result<()> {
    ensure!(
        p.starts_with("project-")
            && (9..=100).contains(&p.len())
            && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "请选择当前项目。"
    );
    Ok(())
}
fn crypt(bytes: &[u8], target: &Value, protect: bool) -> Result<Vec<u8>> {
    let salt = digest(&json!([
        target["project_id"],
        target["id"],
        target["origin"],
        target["executor_id"]
    ]));
    let blob = |b: &[u8]| CRYPT_INTEGER_BLOB {
        cbData: b.len() as u32,
        pbData: b.as_ptr() as *mut u8,
    };
    let (input, entropy) = (blob(bytes), blob(salt.as_bytes()));
    let mut output = CRYPT_INTEGER_BLOB::default();
    use std::ptr::{null, null_mut};
    // User-scoped DPAPI. Input slices stay alive through the call; only the output
    // buffer is allocated by Windows and returned to LocalFree.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        ensure!(
            ok != 0 && !output.pbData.is_null(),
            "当前 Windows 用户无法处理该凭据，请重新输入。"
        );
        let value = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        std::ptr::write_bytes(output.pbData, 0, output.cbData as usize);
        LocalFree(output.pbData.cast());
        Ok(value)
    }
}
fn target_dir(s: &Service) -> PathBuf {
    s.profile.join("remote-nodes")
}
fn target_path(s: &Service, id: &str) -> Result<PathBuf> {
    ensure!(records::valid_id(id, "target", 32), "节点编号无效");
    Ok(target_dir(s).join(format!("{id}.json")))
}
fn read_target(s: &Service, id: &str, p: Option<&str>) -> Result<Value> {
    let row: Value =
        serde_json::from_slice(&fs::read(target_path(s, id)?).context("找不到已登记的节点。")?)?;
    ensure!(
        row["id"] == id && p.is_none_or(|p| row["project_id"] == p),
        "节点不属于当前项目"
    );
    Ok(row)
}
fn visible(row: Value) -> Value {
    public(row, &["protected", "creation_key"])
}
fn bound(row: &Value) -> Value {
    json!({"id":row["id"],"name":row["name"],"origin":row["origin"],"executor_id":row["executor_id"],"transport":row["transport"],"validation_scope":row["validation_scope"],"revision":row["revision"]})
}
fn connect(row: &Value) -> Result<Executor> {
    let sealed = text(row, "protected");
    ensure!(!sealed.is_empty(), "请先为此节点重新输入凭据。");
    let bytes = crypt(&STANDARD.decode(sealed)?, row, false)?;
    Executor::new(row, String::from_utf8(bytes)?)
}
fn credentials(row: &mut Value, b: &Value) -> Result<()> {
    let secret = text(b, "credential_token");
    ensure!(
        (32..=512).contains(&secret.len()) && secret.bytes().all(|b| b.is_ascii_graphic()),
        "访问凭据无效。"
    );
    row["protected"] = STANDARD.encode(crypt(secret.as_bytes(), row, true)?).into();
    row["credential_status"] = "available".into();
    Ok(())
}
fn create(s: &Service, b: &Value, key: &str) -> Result<Value> {
    let _guard = s.remote.registry.lock().unwrap();
    let project = text(b, "project_id");
    validate_project(project)?;
    let name = text(b, "name").trim();
    ensure!(
        !name.is_empty()
            && name.chars().count() <= 80
            && records::valid_id(text(b, "executor_id"), "executor", 32),
        "节点名称或执行器编号无效。"
    );
    let transport = text(b, "transport");
    let url = wire::origin(text(b, "origin"), transport)?;
    for other in records::list(&target_dir(s), "target", Some(project))? {
        if !key.is_empty() && other["creation_key"] == key {
            return Ok(visible(other));
        }
        ensure!(
            other["origin"] != url || other["executor_id"] != b["executor_id"],
            "节点已登记，请在原记录中验证连接或更新凭据。"
        );
    }
    let id = uid("target");
    let mut row = json!({"id":id,"project_id":project,"name":name,"origin":url,"transport":transport,
        "executor_id":b["executor_id"],"validation_scope":if transport=="https"{"https_protocol_only"}else{"loopback_protocol_only"},
        "revision":1,"connection_state":"unchecked","created_at":now(),"creation_key":key});
    credentials(&mut row, b)?;
    profile::save(&target_path(s, &id)?, &row)?;
    Ok(visible(row))
}
fn update(s: &Service, id: &str, b: &Value, action: &str) -> Result<Value> {
    let mut row = read_target(s, id, None)?;
    let revision = row["revision"].as_u64().context("节点版本无效")?;
    row["protocol_ready"] = false.into();
    row["nvidia_ready"] = false.into();
    row["last_error"] = Value::Null;
    row["connection_state"] = "unchecked".into();
    row["checked_at"] = Value::Null;
    if action == "check" {
        let client = connect(&row)?;
        row["checked_at"] = now().into();
        match client.identity() {
            Ok(identity) => {
                row["connection_state"] = "connected".into();
                row["protocol_ready"] = true.into();
                row["network_remote_ready"] = identity["network_remote_ready"].clone();
                if let Ok(probe) = client.probe(&identity) {
                    row["nvidia_ready"] = probe["ready"].clone();
                }
            }
            Err(err) => {
                row["connection_state"] = "disconnected".into();
                row["last_error"] = json!({"message":err.to_string(),"code":"REMOTE_UNAVAILABLE"});
            }
        }
    } else {
        ensure!(b["expected_revision"] == revision, "节点已变化，请刷新。");
        if action == "forget" {
            row["protected"] = Value::Null;
            row["credential_status"] = "required".into();
        } else {
            credentials(&mut row, b)?;
        }
        row["revision"] = (revision + 1).into();
    }
    let _guard = s.remote.registry.lock().unwrap();
    ensure!(
        read_target(s, id, None)?["revision"] == revision,
        "节点已变化，请刷新。"
    );
    profile::save(&target_path(s, id)?, &row)?;
    Ok(visible(row))
}
fn default_location(s: &Service, p: &str, b: Option<&Value>) -> Result<Value> {
    validate_project(p)?;
    let _guard = s.remote.registry.lock().unwrap();
    let file = target_dir(s).join(format!("{p}.json"));
    let mut location: Value = if file.try_exists()? {
        serde_json::from_slice(&fs::read(&file)?)?
    } else {
        json!({"revision":1,"execution_target_id":null})
    };
    if let Some(input) = b {
        ensure!(
            input["expected_revision"] == location["revision"],
            "项目默认位置已变化，请重新读取。"
        );
        if !input["execution_target_id"].is_null() {
            read_target(s, text(input, "execution_target_id"), Some(p))?;
        }
        location = json!({"revision":location["revision"].as_u64().context("版本无效")?+1,"execution_target_id":input["execution_target_id"]});
        profile::save(&file, &location)?;
    }
    Ok(location)
}

pub fn route(
    s: &Arc<Service>,
    method: &str,
    parts: &[&str],
    p: Option<&str>,
    filter: Option<&str>,
    req: &Value,
) -> Option<Result<Value>> {
    let b = &req["body"];
    let result = || -> Result<Value> {
        match (method, parts) {
            ("GET", ["execution-targets"]) => {
                let p = p.context("请选择项目")?;
                Ok(page(
                    records::list(&target_dir(s), "target", Some(p))?
                        .into_iter()
                        .map(visible),
                ))
            }
            ("GET", ["execution-targets", id]) => Ok(visible(read_target(s, id, p)?)),
            ("POST", ["execution-targets"]) => create(s, b, text(req, "idempotencyKey")),
            ("POST", ["execution-targets", id, action @ ("check" | "credentials")]) => {
                update(s, id, b, action)
            }
            ("DELETE", ["execution-targets", id, "credentials"]) => update(s, id, b, "forget"),
            ("POST" | "GET", ["projects", p, "execution-default"]) => {
                default_location(s, p, (method == "POST").then_some(b))
            }
            ("GET", ["remote-transfers"]) => {
                let p = p.context("请选择项目")?;
                Ok(page(s.attempts(Some(p), None).into_iter().filter(|r| {
                    r["snapshot"]["operation"] == "transfer"
                        && filter.is_none_or(|id| r["execution_target_id"] == id)
                })))
            }
            ("POST", ["remote-transfers", "prepare"]) => prepare_transfer(s, b),
            ("POST", ["remote-transfers"]) => submit(s, req, true),
            ("POST", ["tasks", id, action]) => {
                let task = &req["task"];
                ensure!(
                    task["id"] == *id && id.starts_with("task-"),
                    "任务身份不一致"
                );
                if *action == "preflight" {
                    Ok(prepare_task(s,task).unwrap_or_else(|err|json!({"can_submit":false,"blocking":[{"code":"REMOTE_CHECK","message":err.to_string()}],"warnings":[],"draft_revision":task["draft_revision"]})))
                } else {
                    submit(s, req, false)
                }
            }
            ("POST", ["attempts", id, action]) => control(s, id, action, b, p),
            _ => bail!("未开放的远程操作"),
        }
    };
    match parts {
        ["execution-targets" | "remote-transfers", ..] | ["projects", _, "execution-default"] => {
            Some(result())
        }
        ["tasks", _, "preflight" | "attempts"]
            if method == "POST" && !req["task"]["draft"]["execution_target_id"].is_null() =>
        {
            Some(result())
        }
        ["attempts", id, "collections" | "reconcile" | "reveal-remote" | "cancel" | "force-stop"]
            if method == "POST"
                && s.row(id, "attempt", p)
                    .is_ok_and(|r| r["executor_type"] == "remote") =>
        {
            Some(result())
        }
        _ => None,
    }
}

const MODEL_DIGEST: &str = "a9b08fa2b761cbfc7335b28c6b0997b6e7713893aaca4b215625ffc99a1d36b3";
const MODEL_FILES: [&str; 9] = [
    "LICENSE",
    "README.md",
    "config.json",
    "generation_config.json",
    "merges.txt",
    "model.safetensors",
    "tokenizer.json",
    "tokenizer_config.json",
    "vocab.json",
];

pub fn matches_model(members: &[Value], extras: &[Value]) -> bool {
    let entries: Vec<_> = MODEL_FILES
        .iter()
        .filter_map(|n| {
            members
                .iter()
                .chain(extras)
                .find(|v| v["name"] == *n)
                .map(|v| json!({"path":n,"size":v["size"],"sha256":v["sha256"]}))
        })
        .collect();
    entries.len() == 9 && digest(&json!(entries)) == MODEL_DIGEST
}
pub fn valid_sample(line: &str) -> bool {
    let Ok(obj) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let Some(messages) = obj["messages"].as_array() else {
        return false;
    };
    if obj.as_object().is_none_or(|v| v.len() != 1) {
        return false;
    }
    let mut role = "user";
    for (i, m) in messages.iter().enumerate() {
        if m.as_object().is_none_or(|v| v.len() != 2) || text(m, "content").trim().is_empty() {
            return false;
        }
        if i == 0 && m["role"] == "system" {
            continue;
        }
        if m["role"] != role {
            return false;
        }
        role = if role == "user" { "assistant" } else { "user" };
    }
    messages.last().is_some_and(|m| m["role"] == "assistant")
}

// Only open files owned by the registered model/material. Never use a path from a task.
fn member(root: &Path, name: &str, limit: u64) -> Result<(PathBuf, Value)> {
    let path = root.join(records::safe_path(name)?);
    let meta = path
        .symlink_metadata()
        .context("已登记文件缺失，请重新导入完整模型目录或数据。")?;
    ensure!(
        root.symlink_metadata()?.is_dir() && meta.is_file() && meta.len() <= limit,
        "文件目录、类型或大小不符合要求。"
    );
    let hash = crate::runtime::sha256(&path)?;
    Ok((path, json!({"path":name,"size":meta.len(),"sha256":hash})))
}
fn asset(s: &Service, p: &str, kind: &str, id: &str) -> Result<(PathBuf, Value)> {
    ensure!(
        matches!(kind, "dataset" | "material"),
        "只支持当前项目的素材或数据。"
    );
    let record = s.row(id, kind, Some(p))?;
    let (name, max) = match (kind, text(&record, "format")) {
        ("material", "png") => ("source.png", 64 << 20),
        ("material", "wav") => ("source.wav", 64 << 20),
        ("dataset", "jsonl") => ("train.jsonl", 4 << 20),
        _ => bail!("文件类型不支持验证传输。"),
    };
    let (path, file) = member(&s.trials().join(id), name, max)?;
    ensure!(
        record["deleted"] != true && record["manifest_digest"] == file["sha256"],
        "文件已变化，请重新导入。"
    );
    Ok((path, file))
}
fn register(
    s: &Service,
    task: Value,
    target: Value,
    mut snapshot: Value,
    paths: Vec<PathBuf>,
) -> Result<Value> {
    let transfer = snapshot["operation"] == "copy";
    let id = uid("plan");
    let target = bound(&target);
    let total: u64 = snapshot["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["size"].as_u64().unwrap())
        .sum();
    let summary = json!({"files":snapshot["inputs"],"total_bytes":total});
    snapshot["executor_id"] = target["executor_id"].clone();
    snapshot["transport"] = target["transport"].clone();
    snapshot["schema_version"] = 1.into();
    let reply = if transfer {
        json!({"prepare_id":id,"digest":digest(&json!([id,summary,target])),"target":target,"files":summary["files"],"total_bytes":total,"asset_manifest_digest":digest(&summary["files"])})
    } else {
        json!({"preflight_id":id,"id":id,"can_submit":true,"draft_revision":task["draft_revision"],"effective_config":snapshot["runtime"],"execution_target":target,"upload_summary":summary,"blocking":[],"warnings":[]})
    };
    let mut jobs = s.remote.jobs.lock().unwrap();
    jobs.plans
        .retain(|_, v| v.started.elapsed() < Duration::from_secs(300));
    ensure!(jobs.plans.len() < 128, "待确认的发送计划过多，请稍后重试");
    jobs.plans.insert(
        id,
        Plan {
            started: Instant::now(),
            task,
            target,
            snapshot,
            paths,
            summary,
        },
    );
    Ok(reply)
}
fn prepare_transfer(s: &Service, b: &Value) -> Result<Value> {
    let p = text(b, "project_id");
    let target = read_target(s, text(b, "execution_target_id"), Some(p))?;
    let (path, file) = asset(s, p, text(b, "asset_kind"), text(b, "asset_id"))?;
    let identity = connect(&target)?.identity()?;
    ensure!(
        identity["adapters"]["protocol-copy"]["operation"] == "copy",
        "节点不支持文件传输验证。"
    );
    let task = json!({"id":uid("task"),"project_id":p,"kind":"text","operation":"transfer","draft":{"kind":"text","operation":"transfer","asset_kind":b["asset_kind"],"asset_id":b["asset_id"],"execution_target_id":target["id"],"runtime":{},"input":{}}});
    let snapshot = json!({"operation":"copy","adapter_id":"protocol-copy","inputs":[file],"runtime":{"steps":5,"step_delay_ms":100}});
    register(s, task, target, snapshot, vec![path])
}
fn nvidia_runtime(r: &Value, train: bool) -> Result<Value> {
    ensure!(
        r["engine"] == "transformers" && r["device_id"] == "cuda:0" && r["precision"] == "bfloat16",
        "请选择 NVIDIA CUDA · BF16 执行位置。"
    );
    let mut cfg = json!({"engine":"transformers","device_id":"cuda:0","precision":"bfloat16"});
    let fields: &[(&str, u64, u64)] = if train {
        &[
            ("seed", 0, u32::MAX as u64),
            ("steps", 1, 200),
            ("batch_size", 1, 1),
            ("max_seq_length", 32, 2048),
            ("lora_rank", 1, 32),
            ("lora_alpha", 1, 64),
            ("num_layers", 1, 24),
        ]
    } else {
        &[("seed", 0, u32::MAX as u64), ("max_tokens", 1, 512)]
    };
    for &(key, min, max) in fields {
        ensure!(
            r[key].as_u64().is_some_and(|v| (min..=max).contains(&v)),
            "远程参数 {key} 超出支持范围。"
        );
        cfg[key] = r[key].clone();
    }
    let numbers: &[(&str, f64, f64)] = if train {
        &[("learning_rate", 1e-6, 0.01)]
    } else {
        &[("temperature", 0., 2.), ("top_p", 0.01, 1.)]
    };
    for &(key, min, max) in numbers {
        ensure!(
            r[key].as_f64().is_some_and(|v| (min..=max).contains(&v)),
            "远程参数 {key} 超出支持范围。"
        );
        cfg[key] = r[key].clone();
    }
    if !train {
        for (key, default) in [
            ("context_limit", json!(4096)),
            ("overflow", json!("reject")),
            ("stream", json!(true)),
            ("thinking", json!("default")),
            ("stop", json!([])),
        ] {
            cfg[key] = r.get(key).cloned().unwrap_or(default);
        }
        ensure!(
            cfg["context_limit"]
                .as_u64()
                .is_some_and(|n| (128..=4096).contains(&n))
                && cfg["stream"].is_boolean()
                && cfg["overflow"] == "reject"
                && cfg["thinking"] == "default"
                && text(r, "system_prompt").is_empty()
                && r["structured_output"] != true,
            "当前文本设置不适用于远程 Qwen2.5。"
        );
        let stops = cfg["stop"].as_array().context("停止序列格式无效。")?;
        ensure!(
            stops.len() <= 8
                && stops
                    .iter()
                    .enumerate()
                    .all(|(i, v)| !stops[..i].contains(v)
                        && v.as_str()
                            .is_some_and(|t| (1..=128).contains(&t.chars().count())
                                && !t
                                    .chars()
                                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t')))),
            "停止序列含重复或无效值。"
        );
    }
    Ok(cfg)
}
fn prepare_task(s: &Service, task: &Value) -> Result<Value> {
    let d = &task["draft"];
    let p = text(task, "project_id");
    let train = d["operation"] == "train";
    ensure!(
        d["kind"] == "text"
            && (train || d["operation"] == "generate")
            && d["operation"] == task["operation"]
            && d["kind"] == task["kind"],
        "远程节点只支持文本生成和 SFT＋LoRA。"
    );
    ensure!(
        ["adapter_id", "checkpoint_id", "evaluation_plan_id"]
            .iter()
            .all(|k| d[*k].is_null())
            && d["input"]["material_id"].is_null(),
        "远程任务暂不支持附带适配器、检查点、评测方案或媒体。"
    );
    let target = read_target(s, text(d, "execution_target_id"), Some(p))?;
    let client = connect(&target)?;
    let runtime = nvidia_runtime(&d["runtime"], train)?;
    let model = text(d, "model_id");
    let root = if records::valid_id(model, "local", 32) {
        let m = s.row(model, "local", Some(p))?;
        ensure!(
            m["format"] == "safetensors" && m["deleted"] != true,
            "请使用 Qwen2.5-0.5B-Instruct 原始 Safetensors 目录，GGUF 仅供本机使用。"
        );
        s.trials().join(model)
    } else {
        ensure!(
            records::valid_id(model, "hf", 24)
                && s.models(Some(p))?.iter().any(|m| m["id"] == model),
            "请先选择当前项目中完整的 Qwen2.5-0.5B-Instruct 原始模型。"
        );
        s.model_dir().join(model)
    };
    let mut files = vec![];
    let mut paths = vec![];
    for name in MODEL_FILES {
        let (path, entry) = member(&root, name, 2 << 30).context(
            "需导入完整 Qwen2.5-0.5B-Instruct 原始目录（含许可证、说明和分词器），或下载完整仓库。",
        )?;
        files.push(entry);
        paths.push(path);
    }
    ensure!(
        digest(&json!(files)) == MODEL_DIGEST,
        "模型摘要与固定 Qwen2.5-0.5B-Instruct 原权重不符，未上传。"
    );
    for f in &mut files {
        f["path"] = format!("model/{}", text(f, "path")).into()
    }
    let mut input = json!({"model_manifest_digest":MODEL_DIGEST});
    if train {
        let (path, mut entry) = asset(s, p, "dataset", text(d, "dataset_id"))
            .context("请先导入并选择当前项目的 SFT JSONL 训练数据。")?;
        input["dataset_manifest_digest"] = digest(&json!([entry])).into();
        entry["path"] = "data/train.jsonl".into();
        files.push(entry);
        paths.push(path);
    } else {
        let prompt = text(&d["input"], "prompt");
        ensure!(
            !prompt.trim().is_empty()
                && prompt.chars().count() <= 16000
                && d["dataset_id"].is_null(),
            "远程生成只接受 1 到 16000 字的文本，不携带数据集。"
        );
        input["prompt"] = prompt.into();
    }
    let probe = client.probe(&client.identity()?)?;
    ensure!(
        probe["ready"] == true,
        "节点的 NVIDIA 环境未通过检查，请确认 CUDA、BF16 和执行器依赖。"
    );
    input["source_code_digest"] = probe["source_code_digest"].clone();
    let snapshot = json!({"adapter_id":"nvidia-text","operation":d["operation"],"inputs":files,"input":input,"runtime":runtime});
    register(s, task.clone(), target, snapshot, paths)
}

pub fn active(r: &Value) -> bool {
    matches!(
        text(r, "state"),
        "queued" | "running" | "cancelling" | "finalizing"
    )
}
fn transition(row: &mut Value, state: &str, actions: Value) {
    row["state"] = state.into();
    row["allowed_actions"] = actions;
    row["state_version"] = (row["state_version"].as_u64().unwrap_or(0) + 1).into();
    if !active(row) {
        row["completed_at"] = now().into();
        row["phase"] = Value::Null;
    }
}
pub fn interrupted(row: &mut Value, message: &str) {
    row["error"] = json!({"message":message});
    row["connection_state"] = "disconnected".into();
    if row["compute_outcome"] == "succeeded" && row["output_manifest_ref"]["digest"].is_string() {
        row["collection_state"] = "failed".into();
        row["recovery_required"] = false.into();
        transition(row, "failed", json!(["collect"]));
    } else if row["remote_submission_started"] == true {
        row["recovery_required"] = true.into();
        row["stop_status"] = "unknown".into();
        transition(row, "failed", json!(["reconcile"]));
    } else {
        row["recovery_required"] = false.into();
        transition(row, "failed", json!([]));
    }
}
fn submit(s: &Arc<Service>, req: &Value, transfer: bool) -> Result<Value> {
    let b = &req["body"];
    let key = text(req, "idempotencyKey");
    ensure!(!key.is_empty() && key.len() <= 160, "缺少提交编号");
    let mut jobs = s.remote.jobs.lock().unwrap();
    let plan_id = text(
        b,
        if transfer {
            "prepare_id"
        } else {
            "preflight_id"
        },
    );
    let command = digest(&json!([key, plan_id, b, req["task"]]));
    if let Some(prev) = s
        .attempts(None, None)
        .into_iter()
        .find(|a| a["remote_command"] == command)
    {
        return Ok(prev);
    }
    let plan = jobs
        .plans
        .get(plan_id)
        .context("发送范围已失效，请重新检查。")?;
    ensure!(
        plan.started.elapsed() < Duration::from_secs(300)
            && transfer == (plan.snapshot["operation"] == "copy"),
        "发送计划已过期，请重新检查。"
    );
    if transfer {
        ensure!(
            b["digest"] == digest(&json!([plan_id, plan.summary, plan.target])),
            "上传清单已改变"
        );
    } else {
        ensure!(
            req["task"] == plan.task && b["expected_revision"] == plan.task["draft_revision"],
            "草稿变化，请重新检查。"
        );
    }
    let task = &plan.task;
    let target = read_target(s, text(&plan.target, "id"), task["project_id"].as_str())?;
    ensure!(
        bound(&target) == plan.target,
        "节点或凭据已更新，请重新检查。"
    );
    let client = connect(&target)?;
    ensure!(
        s.attempts(task["project_id"].as_str(), task["id"].as_str())
            .iter()
            .all(|a| !active(a) && a["recovery_required"] != true),
        "本任务已有执行或状态尚未核实。"
    );
    let id = uid("attempt");
    let mut snapshot = plan.snapshot.clone();
    snapshot["attempt_id"] = id.clone().into();
    let mut draft = task["draft"].clone();
    draft["execution_target"] = plan.target.clone();
    draft["upload_summary"] = plan.summary.clone();
    // The worker starts immediately. Hashing, uploading and waiting for the node
    // all allow the same cancel action, so keep its version stable across these phases.
    let row = json!({"id":id,"project_id":task["project_id"],"task_id":task["id"],"executor_type":"remote","execution_target_id":target["id"],
        "created_at":now(),"state":"running","state_version":1,"allowed_actions":["cancel"],"phase":"uploading","progress":0,
        "snapshot":draft,"remote_command":command,"remote_snapshot_digest":digest(&snapshot),"effective_config":snapshot["runtime"],
        "connection_state":"connected","stop_status":"not_requested","compute_outcome":"pending","collection_state":"not_started","collection_version":0,
        "remote_submission_started":false,"recovery_required":false,"events":[],"last_event_sequence":0,"artifacts":[],"output_text":""});
    s.save_row(&row)?;
    let paths = jobs.plans.remove(plan_id).unwrap().paths;
    launch(s, &mut jobs, row.clone(), client, Some((snapshot, paths)));
    Ok(row)
}
fn control(s: &Arc<Service>, id: &str, action: &str, b: &Value, p: Option<&str>) -> Result<Value> {
    let mut jobs = s.remote.jobs.lock().unwrap();
    let mut row = s.row(id, "attempt", p)?;
    if action == "reveal-remote" {
        let dir = s.trials().join(id).join("received");
        ensure!(
            row["collection_state"] == "succeeded" && dir.is_dir(),
            "没有已接收的文件"
        );
        std::process::Command::new("explorer.exe")
            .arg(dir)
            .spawn()?;
        return Ok(json!({}));
    }
    let allowed = if action == "collections" {
        "collect"
    } else {
        action
    };
    ensure!(
        row["allowed_actions"]
            .as_array()
            .is_some_and(|list| list.contains(&json!(allowed))),
        "当前状态不允许此操作"
    );
    if action == "collections" {
        ensure!(
            b["expected_collection_version"] == row["collection_version"]
                && b["manifest_digest"] == row["output_manifest_ref"]["digest"],
            "原始清单已改变"
        );
    } else {
        ensure!(
            b["expected_state_version"] == row["state_version"],
            "状态已改变，请重试。"
        );
    }
    if action == "cancel" {
        jobs.running
            .get(id)
            .context("请先核实原执行")?
            .store(true, Ordering::Release);
        return Ok(json!({}));
    }
    ensure!(!jobs.running.contains_key(id), "原任务仍在同步。");
    let target = read_target(
        s,
        text(&row, "execution_target_id"),
        row["project_id"].as_str(),
    )?;
    let original = &row["snapshot"]["execution_target"];
    ensure!(
        original["origin"] == target["origin"]
            && original["executor_id"] == target["executor_id"]
            && original["transport"] == target["transport"],
        "节点身份已改变。"
    );
    let client = connect(&target)?;
    row["error"] = Value::Null;
    row["completed_at"] = Value::Null;
    row["recovery_required"] = false.into();
    transition(&mut row, "running", json!([]));
    s.save_row(&row)?;
    launch(s, &mut jobs, row.clone(), client, None);
    Ok(row)
}

fn launch(
    s: &Arc<Service>,
    jobs: &mut Jobs,
    mut row: Value,
    client: Executor,
    upload: Option<(Value, Vec<PathBuf>)>,
) {
    let id = text(&row, "id").to_owned();
    let cancel = Arc::new(AtomicBool::new(row["remote_cancel_intent"] == true));
    jobs.running.insert(id.clone(), cancel.clone());
    let s = s.clone();
    thread::spawn(move || {
        let result = run(&s, &mut row, &client, &cancel, upload);
        let mut jobs = s.remote.jobs.lock().unwrap();
        if let Err(e) = result {
            if cancel.load(Ordering::Acquire) && row["remote_submission_started"] == false {
                transition(&mut row, "cancelled", json!([]));
            } else {
                interrupted(&mut row, &e.to_string());
            }
        }
        if let Err(e) = s.save_row(&row) {
            eprintln!("远程执行记录保存失败：{e}")
        }
        jobs.running.remove(&id);
    });
}
fn open_verified(path: &Path, entry: &Value) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    ensure!(
        path.symlink_metadata()?.is_file()
            && path
                .parent()
                .context("输入目录无效")?
                .symlink_metadata()?
                .is_dir(),
        "项目输入已变化。"
    );
    let mut f = File::options().read(true).share_mode(1).open(path)?;
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut f, &mut hash)?;
    ensure!(
        entry["size"] == size && entry["sha256"] == hex::encode(hash.finalize()),
        "文件已改变，未提交执行。"
    );
    f.seek(SeekFrom::Start(0))?;
    Ok(f)
}
fn run(
    s: &Service,
    row: &mut Value,
    client: &Executor,
    cancel: &AtomicBool,
    upload: Option<(Value, Vec<PathBuf>)>,
) -> Result<()> {
    let id = text(row, "id").to_owned();
    let identity = client.identity()?;
    if let Some((snapshot, paths)) = upload {
        if snapshot["adapter_id"] == "nvidia-text" {
            let probe = client.probe(&identity)?;
            ensure!(
                probe["ready"] == true
                    && probe["source_code_digest"] == snapshot["input"]["source_code_digest"],
                "节点环境已变化，请重新检查。"
            );
        }
        let inputs = snapshot["inputs"].as_array().context("清单为空")?;
        ensure!(inputs.len() == paths.len(), "上传文件与预览不符");
        let files = paths
            .iter()
            .zip(inputs)
            .map(|(p, v)| open_verified(p, v))
            .collect::<Result<Vec<_>>>()?;
        let total = row["snapshot"]["upload_summary"]["total_bytes"]
            .as_u64()
            .context("未确认发送总量")?
            .max(1);
        let mut sent = 0;
        let mut last = Instant::now();
        for (mut file, entry) in files.into_iter().zip(inputs) {
            client.upload(&mut file, entry, |offset| {
                ensure!(!cancel.load(Ordering::Acquire), "文件传输已停止");
                if last.elapsed() >= Duration::from_millis(400) {
                    row["progress"] = json!((sent + offset) as f64 / total as f64);
                    s.save_row(row)?;
                    last = Instant::now();
                }
                Ok(())
            })?;
            sent += entry["size"].as_u64().unwrap();
        }
        client.identity()?;
        ensure!(!cancel.load(Ordering::Acquire), "文件传输已停止");
        // Persist submission intent first. Reconnects below never repeat this POST.
        row["remote_submission_started"] = true.into();
        row["phase"] = "running".into();
        row["progress"] = Value::Null;
        s.save_row(row)?;
        client.post(
            "/attempts",
            &wire::payload(&snapshot),
            &format!("submit-{id}"),
        )?;
    }
    let path = format!("/attempts/{id}");
    let mut last_cancel = None;
    loop {
        let remote = client.get(&path)?;
        client.verify(&remote)?;
        ensure!(
            remote["id"] == id
                && remote["snapshot_sha256"] == row["remote_snapshot_digest"]
                && remote["snapshot"].is_object()
                && digest(&remote["snapshot"]) == row["remote_snapshot_digest"],
            "远端任务与确认的快照不符。"
        );
        let version = remote["state_version"]
            .as_u64()
            .context("远程状态版本无效")?;
        ensure!(
            version >= row["remote_state_version"].as_u64().unwrap_or(0),
            "远端状态版本回退。"
        );
        let mut changed = row["remote_state_version"] != version
            || row["connection_state"] != "connected"
            || row["stop_status"] != remote["stop_status"]
            || row["last_event_sequence"] != remote["last_event_sequence"];
        row["remote_state_version"] = version.into();
        row["connection_state"] = "connected".into();
        row["stop_status"] = remote["stop_status"].clone();
        sync_events(client, &path, &id, row, &remote)?;
        let state = text(&remote, "state");
        match state {
            "succeeded" => {
                let sha = text(&remote, "manifest_sha256");
                ensure!(
                    wire::valid_sha(sha)
                        && (row["output_manifest_ref"].is_null()
                            || row["output_manifest_ref"]["digest"] == sha),
                    "原执行产物清单已改变。"
                );
                row["compute_outcome"] = "succeeded".into();
                row["phase"] = "collecting".into();
                row["output_manifest_ref"] = json!({"digest":sha});
                row["collection_state"] = "collecting".into();
                row["collection_version"] =
                    (row["collection_version"].as_u64().unwrap_or(0) + 1).into();
                transition(row, "finalizing", json!([]));
                s.save_row(row)?;
                collect(s, client, row, &remote)?;
                row["collection_state"] = "succeeded".into();
                row["progress"] = 1.into();
                transition(row, "succeeded", json!([]));
                return Ok(());
            }
            "failed" | "cancelled" => {
                ensure!(row["compute_outcome"] != "succeeded", "原执行结果已改变");
                row["compute_outcome"] = state.into();
                if state == "failed" {
                    row["error"] =
                        json!({"message":"节点报告执行失败，请检查远端运行环境和输入。"});
                }
                transition(row, state, json!([]));
                return Ok(());
            }
            "authorizing" | "preparing" | "running" | "queued" | "cancelling" | "finalizing" => {}
            _ => bail!("远端状态无法识别，请核实原执行。"),
        }
        ensure!(
            row["compute_outcome"] != "succeeded",
            "原执行状态已发生变化。"
        );
        if cancel.load(Ordering::Acquire)
            && !matches!(state, "cancelling" | "finalizing")
            && last_cancel != Some(version)
        {
            row["remote_cancel_intent"] = true.into();
            s.save_row(row)?;
            client.post(
                &format!("{path}/cancel"),
                &json!({"expected_state_version":version}),
                &format!("cancel-{id}-{version}"),
            )?;
            last_cancel = Some(version);
        }
        let next = if state == "cancelling" || last_cancel.is_some() {
            "cancelling"
        } else if state == "finalizing" {
            "finalizing"
        } else {
            "running"
        };
        if row["state"] != next || row["allowed_actions"] == json!([]) && next == "running" {
            changed = true;
            transition(
                row,
                next,
                if next == "running" {
                    json!(["cancel"])
                } else {
                    json!([])
                },
            );
        }
        if changed {
            s.save_row(row)?;
        }
        thread::sleep(Duration::from_millis(650));
    }
}
fn sync_events(
    client: &Executor,
    path: &str,
    id: &str,
    row: &mut Value,
    remote: &Value,
) -> Result<()> {
    let mut cursor = row["last_event_sequence"].as_u64().unwrap_or(0);
    let end = remote["last_event_sequence"]
        .as_u64()
        .context("执行事件编号无效")?;
    ensure!(end >= cursor && end <= 50000, "执行事件数量异常");
    while cursor < end {
        let batch = client.get(&format!(
            "{path}/events?after={cursor}&limit={}",
            (end - cursor).min(100)
        ))?;
        let list = batch["items"].as_array().context("缺少执行事件")?;
        ensure!(
            !list.is_empty()
                && list.len() <= 100
                && batch["next_cursor"] == cursor + list.len() as u64,
            "远程事件游标异常"
        );
        for e in list {
            cursor += 1;
            ensure!(
                e["attempt_id"] == id && e["sequence"] == cursor && cursor <= end,
                "远程执行事件不连续"
            );
            let data = &e["data"];
            let payload = match text(e, "type") {
                "token" => json!({"text":text(data,"text").chars().take(2048).collect::<String>()}),
                "metric" => {
                    json!({"step":data["step"].as_u64(),"total_steps":data["total_steps"].as_u64(),"loss":data["loss"].as_f64()})
                }
                _ => json!({}),
            };
            row["events"].as_array_mut().unwrap().push(json!({"sequence":cursor,"type":text(e,"type").chars().take(32).collect::<String>(),"payload":payload,"created_at":now()}));
            row["last_event_sequence"] = cursor.into();
        }
    }
    Ok(())
}

fn validate_manifest(client: &Executor, row: &Value, sealed: &Value) -> Result<()> {
    let manifest = &sealed["manifest"];
    let sha = text(sealed, "manifest_sha256");
    client.verify(manifest)?;
    ensure!(
        manifest["schema_version"] == 1
            && manifest["attempt_id"] == row["id"]
            && manifest["snapshot_sha256"] == row["remote_snapshot_digest"]
            && row["output_manifest_ref"]["digest"] == sha
            && digest(manifest) == sha,
        "原始清单的身份或摘要不符。"
    );
    let list = manifest["files"].as_array().context("缺少产物列表")?;
    let operation = text(&row["snapshot"], "operation");
    let mut required = vec![
        "environment.json",
        "input-check.json",
        "effective-config.json",
        "metrics.json",
    ];
    match operation {
        "transfer" => required = vec!["file-000.bin"],
        "generate" => required.push("result.txt"),
        "train" => required.extend([
            "peft-adapter/adapter_model.safetensors",
            "peft-adapter/adapter_config.json",
            "mlx-adapter/adapters.safetensors",
            "mlx-adapter/adapter_config.json",
            "adapter-conversion.json",
        ]),
        _ => bail!("未知执行类型"),
    }
    let mut total = 0;
    for item in list {
        let name = records::safe_path(text(item, "name"))?;
        let i = required
            .iter()
            .position(|n| *n == name)
            .context("清单含非预期文件或重复文件")?;
        required.remove(i);
        let size = item["size"].as_u64().context("文件长度无效")?;
        ensure!(
            size <= 64 << 20 && wire::valid_sha(text(item, "sha256")),
            "远程文件大小或摘要无效。"
        );
        total += size;
        if operation == "transfer" {
            let source = &row["snapshot"]["upload_summary"]["files"][0];
            ensure!(
                source["sha256"] == item["sha256"] && source["size"] == size,
                "回读文件与原始文件不一致。"
            );
        }
    }
    ensure!(
        required.is_empty()
            && total
                <= if operation == "generate" {
                    4 << 20
                } else {
                    64 << 20
                },
        "返回文件不完整或已超过上限。"
    );
    Ok(())
}
fn verify_reports(dir: &Path, remote: &Value) -> Result<()> {
    let report = |name: &str| -> Result<Value> {
        let p = dir.join(name);
        ensure!(p.metadata()?.len() <= 4 << 20, "执行报告过大");
        Ok(serde_json::from_reader(File::open(p)?)?)
    };
    let cfg = report("effective-config.json")?;
    let snap = &remote["snapshot"];
    let runtime = snap["runtime"].as_object().context("缺少执行配置")?;
    ensure!(
        cfg == remote["effective_config"]
            && runtime.iter().all(|(k, v)| cfg[k] == *v)
            && cfg["model_manifest_digest"] == MODEL_DIGEST
            && cfg["source_code_digest"] == snap["input"]["source_code_digest"]
            && cfg["input_unchanged"] == true
            && cfg["tokenization_recipe"]["template_sha256"]
                == "cd8e9439f0570856fd70470bf8889ebd8b5d1107207f67a5efb46e342330527f",
        "实际参数、模板或模型与提交配置不一致。"
    );
    let env = report("environment.json")?;
    ensure!(
        env["ready"] == true
            && env["source_code_digest"] == cfg["source_code_digest"]
            && text(&env, "platform").starts_with("linux")
            && report("metrics.json")?["compute_device"] == "cuda:0",
        "运行环境未确认 NVIDIA 设备。"
    );
    if snap["operation"] == "train" {
        let check = report("adapter-conversion.json")?;
        let mlx = report("mlx-adapter/adapter_config.json")?;
        ensure!(
            check["source_attempt_id"] == snap["attempt_id"]
                && check["source_executor_id"] == snap["executor_id"]
                && check["source_model_manifest_digest"] == MODEL_DIGEST
                && mlx["base_input_manifest_digest"] == MODEL_DIGEST
                && mlx["training_recipe_digest"] == cfg["tokenization_recipe_digest"]
                && check["source_sha256"]
                    == crate::runtime::sha256(&dir.join("peft-adapter/adapter_model.safetensors"))?
                && check["output_sha256"]
                    == crate::runtime::sha256(&dir.join("mlx-adapter/adapters.safetensors"))?,
            "训练适配器与原始运行不匹配。"
        );
    }
    Ok(())
}
fn collect(s: &Service, client: &Executor, row: &mut Value, remote: &Value) -> Result<()> {
    let id = text(row, "id").to_owned();
    let sealed = client.get(&format!("/attempts/{id}/manifest"))?;
    validate_manifest(client, row, &sealed)?;
    let manifest = &sealed["manifest"];
    let root = s.trials().join(&id);
    fs::create_dir_all(&root)?;
    ensure!(root.symlink_metadata()?.is_dir(), "接收目录无效");
    let stage = tempfile::tempdir_in(&root)?;
    let dest = root.join("received");
    let existing = dest.try_exists()?;
    if existing {
        ensure!(
            dest.symlink_metadata()?.is_dir()
                && serde_json::from_reader::<_, Value>(File::open(dest.join("manifest.json"))?)?
                    == *manifest,
            "接收目录已存在，不能覆盖。"
        );
    }
    let mut artifacts = Vec::new();
    for (i, item) in manifest["files"].as_array().unwrap().iter().enumerate() {
        let name = text(item, "name");
        if existing {
            open_verified(&dest.join(name), item)?;
        } else {
            let path = stage.path().join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            let mut file = File::create_new(&path)?;
            client.download(&id, text(&sealed, "manifest_sha256"), i, item, &mut file)?;
        }
        let media = if name == "result.txt" {
            "text/plain"
        } else if name.ends_with(".json") {
            "application/json"
        } else {
            "application/octet-stream"
        };
        artifacts.push(json!({"id":uid("artifact"),"name":name,"path":dest.join(name),"sha256":item["sha256"],"size":item["size"],"media_type":media}));
    }
    let actual = if existing {
        dest.as_path()
    } else {
        stage.path()
    };
    if row["snapshot"]["operation"] != "transfer" {
        verify_reports(actual, remote)?;
        row["effective_config"] = remote["effective_config"].clone();
        if let Some(f) = artifacts.iter_mut().find(|f| f["name"] == "result.txt") {
            let result = fs::read_to_string(actual.join("result.txt"))?;
            f["text"] = json!(result);
            row["output_text"] = result.into();
        }
    }
    if !existing {
        profile::save(&stage.path().join("manifest.json"), manifest)?;
        fs::rename(stage.path(), &dest)?;
    }
    row["artifacts"] = Value::Array(artifacts);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_digest_and_addresses() -> Result<()> {
        assert_eq!(
            digest(&json!({"b":[{"y":1e-6,"x":0.02}],"a":"测试"})),
            "85f1e5c41a2c14fa9b71fcba4beb9c0503c61966d2f2ed46feb03710460d2c62"
        );
        assert_eq!(
            wire::origin("https://EXAMPLE.org:443/", "https")?,
            "https://example.org"
        );
        assert_eq!(
            wire::origin("http://127.0.0.1:80", "loopback_http")?,
            "http://127.0.0.1:80"
        );
        for name in [
            "http://example.org:80",
            "http://127.1:8000",
            "http://localhost:80",
            "http://127.0.0.1:0",
            "https://example.org:80",
        ] {
            assert!(wire::origin(name, "loopback_http").is_err());
        }
        for name in [
            "http://example.org",
            "https://x@example.org",
            "https://example.org/path",
            "https://127.1",
            "https://example.org?secret=1",
            "https://server:00080",
        ] {
            assert!(wire::origin(name, "https").is_err());
        }
        Ok(())
    }
    #[test]
    fn scoped_node_credentials_and_defaults() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let service = || {
            Service::new(
                tmp.path().into(),
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../app"),
                None,
            )
        };
        let s = service()?;
        let secret = uuid::Uuid::new_v4().to_string();
        let b = json!({"project_id":"project-one","name":"测试节点","origin":"https://test.example","transport":"https","executor_id":uid("executor"),"credential_token":secret});
        let t = create(&s, &b, "register")?;
        let id = text(&t, "id");
        assert_eq!(create(&s, &b, "register")?, t);
        assert!(!t.to_string().contains(&secret) && t.get("protected").is_none());
        assert!(read_target(&s, id, Some("project-two")).is_err());
        let choice = json!({"execution_target_id":id,"expected_revision":1});
        assert!(default_location(&s, "project-two", Some(&choice)).is_err());
        assert_eq!(
            default_location(&s, "project-one", Some(&choice))?["revision"],
            2
        );
        assert!(default_location(&s, "project-one", Some(&choice)).is_err());
        drop(s);
        let s = service()?;
        assert_eq!(
            default_location(&s, "project-one", None)?["execution_target_id"],
            id
        );
        assert!(default_location(&s, "project-two", None)?["execution_target_id"].is_null());
        let mut row = read_target(&s, id, None)?;
        assert!(!row.to_string().contains(&secret));
        connect(&row)?;
        row["origin"] = "https://different.example".into();
        assert!(connect(&row).is_err());
        update(&s, id, &json!({"expected_revision":1}), "forget")?;
        assert!(connect(&read_target(&s, id, None)?).is_err());
        assert!(update(
            &s,
            id,
            &json!({"credential_token":secret,"expected_revision":1}),
            "credentials"
        )
        .is_err());
        Ok(())
    }
    #[test]
    fn restart_never_marks_remote_computation_cancelled() {
        let mut row = json!({"state":"running","state_version":1,"remote_submission_started":true});
        interrupted(&mut row, "断线");
        assert!(row["recovery_required"] == true && row["allowed_actions"] == json!(["reconcile"]));
        row["compute_outcome"] = "succeeded".into();
        row["output_manifest_ref"] = json!({"digest":"abc"});
        interrupted(&mut row, "中断");
        assert!(row["recovery_required"] == false && row["allowed_actions"] == json!(["collect"]));
    }
    #[test]
    fn plain_text_dataset_and_generation_contract() {
        assert!(valid_sample(
            r#"{"messages":[{"role":"user","content":"早"},{"role":"assistant","content":"早上好"}]}"#
        ));
        assert!(!valid_sample(
            r#"{"messages":[{"role":"user","content":"提问"}]}"#
        ));
        let mut r = json!({"engine":"transformers","device_id":"cuda:0","precision":"bfloat16","seed":0,"temperature":0,"top_p":1,"max_tokens":128});
        assert!(nvidia_runtime(&r, false).is_ok());
        r["engine"] = "ailab-gguf".into();
        assert!(nvidia_runtime(&r, false).is_err());
    }
}

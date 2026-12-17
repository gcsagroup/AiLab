use crate::{
    hub::{digest, now},
    imports::uid,
    process, profile,
    records::{self, text},
    runtime::sha256,
    service::Service,
    weights,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Instant,
};

struct TaskRun {
    service: Arc<Service>,
    plan: Value,
    row: Value,
    cancel: Arc<AtomicBool>,
    queued: Instant,
}
pub struct Tasks {
    plans: Mutex<HashMap<String, Value>>,
    running: Mutex<HashMap<String, Arc<AtomicBool>>>,
    sender: mpsc::Sender<TaskRun>,
}
impl Default for Tasks {
    fn default() -> Self {
        let (sender, rx) = mpsc::channel::<TaskRun>();
        thread::spawn(move || {
            for mut job in rx {
                let service = job.service.clone();
                let result = job.run();
                let row = &mut job.row;
                let state = if job.cancel.load(Ordering::Acquire) {
                    "cancelled"
                } else if result.is_err() {
                    "failed"
                } else {
                    "succeeded"
                };
                row["state"] = state.into();
                row["allowed_actions"] = json!([]);
                row["completed_at"] = now().into();
                row["state_version"] =
                    (row["state_version"].as_u64().unwrap_or_default() + 1).into();
                row["performance"]["total_ms"] =
                    job.queued.elapsed().as_secs_f64().mul_add(1000., 0.).into();
                row["phase"] = Value::Null;
                row["performance"]["run_ms"] =
                    (row["performance"]["total_ms"].as_f64().unwrap_or(0.)
                        - row["performance"]["queue_ms"].as_f64().unwrap_or(0.))
                    .max(0.)
                    .into();
                if let Err(e) = result {
                    if state == "failed" {
                        row["error"] = json!({"message":format!("{e:#}")})
                    }
                }
                if state == "succeeded" {
                    row["compute_outcome"] = state.into();
                    row["collection_state"] = state.into()
                }
                if let Err(error) = service.save_row(row) {
                    eprintln!(
                        "保存任务最终状态失败：{error:#}；执行结果：{}",
                        row["error"]
                    )
                }
                service
                    .tasks
                    .running
                    .lock()
                    .unwrap()
                    .remove(text(row, "id"));
            }
        });
        Self {
            plans: Default::default(),
            running: Default::default(),
            sender,
        }
    }
}
impl Tasks {
    pub fn select(&self, s: &Service, b: &Value, release: bool) -> Result<Value> {
        let owner = text(b, "owner");
        ensure!(
            uuid::Uuid::parse_str(owner).is_ok() && text(b, "task_id").starts_with("task-"),
            "选择模型的任务编号无效"
        );
        let mut slot = s.resident.lock().unwrap();
        if release {
            if slot.as_ref().is_some_and(|s| s.owner == owner) {
                slot.take();
            }
            return Ok(Value::Null);
        }
        let mut r = b["runtime"].clone();
        if !r.is_object() {
            r = json!({})
        }
        r["engine"] = "ailab-gguf".into();
        r["seed"] = 0.into();
        r["max_tokens"] = 1.into();
        r["temperature"] = 0.into();
        r["top_p"] = 1.into();
        if r["device_id"].is_null() {
            r["device_id"] = "cpu".into()
        }
        let task = json!({"id":b["task_id"],"project_id":b["project_id"],"kind":"text","operation":"generate","draft_revision":0,"draft":{"kind":"text","operation":"generate","model_id":b["model_id"],"input":{"prompt":"预加载"},"runtime":r}});
        let mut plan = self.prepare(s, &task)?;
        let requested = plan["effective"]["device_id"].clone();
        let launch = |plan: &Value| {
            verify_plan_weights(plan, &AtomicBool::new(false))?;
            crate::resident::Host::open(plan, resident_key(plan), owner, &AtomicBool::new(false))
        };
        if slot
            .as_ref()
            .is_none_or(|v| v.identity != resident_key(&plan))
        {
            slot.take();
            let session = match launch(&plan) {
                Ok(session) => session,
                Err(e) if requested != "cpu" && e.to_string().to_lowercase().contains("memory") => {
                    let mut cpu = task;
                    cpu["draft"]["runtime"]["device_id"] = "cpu".into();
                    plan = self.prepare(s, &cpu)?;
                    launch(&plan)?
                }
                Err(e) => return Err(e),
            };
            *slot = Some(session);
        } else if let Some(v) = slot.as_mut() {
            v.owner = owner.to_owned()
        }
        Ok(
            json!({"device_id":plan["effective"]["device_id"],"device_name":plan["effective"]["device_name"],"fallback":requested!=plan["effective"]["device_id"]}),
        )
    }
    pub fn stop(&self) {
        for c in self.running.lock().unwrap().values() {
            c.store(true, Ordering::Release)
        }
    }
    pub fn cancel(&self, s: &Service, id: &str, p: Option<&str>) -> Result<Value> {
        let row = s.row(id, "attempt", p)?;
        if let Some(c) = self.running.lock().unwrap().get(id) {
            c.store(true, Ordering::Release)
        }
        Ok(records::public(row, &["events"]))
    }
    fn prepare(&self, s: &Service, task: &Value) -> Result<Value> {
        let draft = &task["draft"];
        let op = text(task, "operation");
        let project = text(task, "project_id");
        let kind = text(task, "kind");
        ensure!(
            project.starts_with("project-")
                && task["operation"] == draft["operation"]
                && task["kind"] == draft["kind"],
            "草稿任务类型无效"
        );
        ensure!(
            matches!(op, "generate" | "quantize" | "convert"),
            "Windows 本机训练执行器尚未接入。"
        );
        let model = s
            .models(Some(project))?
            .into_iter()
            .find(|m| m["id"] == draft["model_id"])
            .context("请选择本项目中已登记的模型")?;
        let mid = text(&model, "id");
        let path = Path::new(text(&model, "path"));
        let mut components = json!({});
        let mut hashes = json!({});
        let file = if records::valid_id(mid, "hf", 24) {
            let j = s.hub.record(&mid.replacen("hf-", "download-", 1))?;
            let files = j["files"].as_array().context("模型清单无效")?;
            let package = crate::generation::installed_job(&j);
            let selected = files
                .iter()
                .find(|f| {
                    f["path"] == j["filename"] && text(f, "path").to_lowercase().ends_with(".gguf")
                })
                .or_else(|| {
                    files
                        .iter()
                        .find(|f| package.is_some() && f["path"] == j["filename"])
                })
                .or_else(|| {
                    files.iter().find(|f| {
                        text(f, "path").to_lowercase().ends_with(".gguf")
                            && !text(f, "path").to_lowercase().contains("mmproj")
                    })
                });
            for f in files {
                let n = records::safe_path(text(f, "path"))?;
                let full = path.join(n);
                if let Some(role) = f["role"].as_str() {
                    ensure!(
                        role.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                        "组件角色无效"
                    );
                    components[role] = json!(full)
                } else if n
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_lowercase()
                    .starts_with("mmproj")
                {
                    components["projector"] = json!(full)
                }
                hashes[n] =
                    json!({"file":full,"size":f["size"],"sha256":f["sha256"],"gitOid":f["gitOid"]});
            }
            if let Some(entries) = j["derivedComponents"].as_object() {
                for (role, sha) in entries {
                    let file = crate::components::derived(
                        &s.profile.join("official-models"),
                        role,
                        j["derivedTypes"][role].as_str().or(if role == "encoder" {
                            Some("q4_0")
                        } else {
                            None
                        }),
                    )?;
                    components[role] = json!(file);
                    hashes[format!("derived/{role}")] = json!({"file":file,"sha256":sha});
                }
            }
            if let Some(id) = package {
                for (i, f) in crate::generation::spec(id).unwrap()["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .skip(1)
                {
                    components[format!("package_{id}__{i}")] =
                        json!(path.join(crate::generation::companion(i, f)))
                }
            }
            if op == "convert" {
                path.to_owned()
            } else {
                path.join(records::safe_path(text(
                    selected.context("模型缺少 GGUF 主权重")?,
                    "path",
                ))?)
            }
        } else {
            if let Some(comps) = model["component_digests"].as_object() {
                for (role, sha) in comps {
                    ensure!(
                        role.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                        "模型组件名称无效"
                    );
                    let dir = path.parent().context("模型目录无效")?;
                    let f = if let Some(shard) = role.strip_prefix("shard_") {
                        ensure!(
                            shard.len() == 5 && shard.bytes().all(|c| c.is_ascii_digit()),
                            "分片编号无效"
                        );
                        let main = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .filter(|s| s.contains("-00001-of-"))
                            .context("分片名称无效")?;
                        dir.join(main.replacen("-00001-of-", &format!("-{shard}-of-"), 1))
                    } else if let Some((id, idx)) = role
                        .strip_prefix("package_")
                        .and_then(|s| s.rsplit_once("__"))
                    {
                        let i = idx.parse::<usize>()?;
                        let f = crate::generation::spec(id)
                            .and_then(|s| s["files"].get(i))
                            .context("配方组件无效")?;
                        dir.join(
                            Path::new(&crate::generation::companion(i, f))
                                .file_name()
                                .unwrap(),
                        )
                    } else {
                        dir.join(match role.as_str() {
                            "voice_config" => "config.json".into(),
                            "pocket_voice" => "embeddings/alba.safetensors".into(),
                            "phonon_voice" => "default-voice.safetensors".into(),
                            _ => format!("{role}.gguf"),
                        })
                    };
                    components[role] = json!(f);
                    hashes[role] = json!({"file":f,"sha256":sha});
                }
            }
            path.to_owned()
        };
        let mut effective = draft["runtime"].clone();
        ensure!(effective.is_object(), "执行参数缺失");
        effective["model_manifest_digest"] = model["manifest_digest"].clone();
        effective["model_version_id"] = model["version_id"].clone();
        let mut source = Value::Null;
        let mut material = Value::Null;
        let mut input = draft["input"].clone();
        let exe = if matches!(op, "quantize" | "convert") {
            ensure!(
                effective["engine"] == "gguf-conversion" && kind == "text",
                "转换任务配方无效"
            );
            let target = target_format(op, &effective)?;
            if op == "convert" {
                source = weights::safetensors(&file)?;
                if let Some(expected) = model["source_files"].as_array() {
                    ensure!(source["files"] == json!(expected), "源模型文件已变化")
                }
                s.assets.join("hf/bin/hf-to-gguf.exe")
            } else {
                let info = weights::gguf(&file)?;
                ensure!(
                    info["kind"] == "text"
                        && info["floatWeights"] == true
                        && info["splitCount"].as_u64().unwrap_or(1) <= 1
                        && components.as_object().unwrap().is_empty(),
                    "量化需要独立的浮点语言 GGUF 主模型"
                );
                ensure!(
                    target["expertsOnly"] != true || info["experts"] == true,
                    "此精度要求混合专家模型"
                );
                if let Some(m) = effective["imatrix_path"].as_str() {
                    effective["imatrix_sha256"] = sha256(Path::new(m))?.into();
                }
                s.runtime.ensure("gguf-quantize")?;
                s.runtime.root.join("text/llama-quantize.exe")
            }
        } else {
            let package = model["generation_package"]
                .as_str()
                .and_then(crate::generation::spec);
            let info = if package.is_some() {
                json!({"kind":model["kind"],"pipeline":model["pipeline"]})
            } else {
                weights::gguf(&file)?
            };
            let is_qwen4 = info["pipeline"] == crate::qwen4::PIPELINE;
            let pipeline = if is_qwen4 {
                // Read the actual header even for models imported before Qwen4 support.
                let count = info["splitCount"].as_u64().unwrap_or(1);
                ensure!((1..=99999).contains(&count), "Qwen4 分片数量无效");
                let mut parts = Vec::new();
                if count > 1 {
                    let name = file.file_name().and_then(|n| n.to_str()).context("Qwen4 文件名无效")?;
                    let prefix = name.strip_suffix(&format!("-00001-of-{count:05}.gguf"))
                        .context("请选择 Qwen4 的首分片")?;
                    for i in 2..=count {
                        let part = file.with_file_name(format!("{prefix}-{i:05}-of-{count:05}.gguf"));
                        ensure!(hashes.as_object().unwrap().values().any(|item| Path::new(text(item,"file")) == part),
                            "模型清单缺少 Qwen4 分片 {i}，请重新导入完整目录。");
                        parts.push(part);
                    }
                }
                crate::qwen4::validate(&info, parts.iter().map(PathBuf::as_path),
                    components["projector"].as_str().map(Path::new))?;
                crate::qwen4::PIPELINE
            } else {
                model["pipeline"]
                .as_str()
                .or_else(|| info["pipeline"].as_str())
                .unwrap_or("")
            };
            ensure!(
                effective["engine"] == "ailab-gguf"
                    && draft["execution_target_id"].is_null()
                    && draft["adapter_id"].is_null()
                    && draft["checkpoint_id"].is_null(),
                "请选择本机 GGUF 模型"
            );
            let known_kind = if matches!(pipeline, "animatediff-sd15" | "h3-video") {
                "video"
            } else {
                text(&info, "kind")
            };
            ensure!(
                !known_kind.is_empty() && known_kind == kind,
                "模型与试用类别不匹配"
            );
            let prompt = text(&draft["input"], "prompt");
            ensure!(
                (kind == "video" || !prompt.trim().is_empty()) && prompt.chars().count() <= 32000,
                "请输入有效的试用内容"
            );
            let named = regex::Regex::new(r"^@素材[ \t]+([^\r\n]+)\r?\n")?.captures(prompt);
            let reference = named
                .as_ref()
                .map(|m| m[1].trim())
                .or(draft["input"]["material_id"].as_str())
                .filter(|s| !s.is_empty());
            if let Some(reference) = reference {
                let rows: Vec<_> = records::list(&s.trials(), "material", Some(project))?
                    .into_iter()
                    .filter(|r| r["id"] == reference || r["name"] == reference)
                    .collect();
                ensure!(rows.len() == 1, "请选择项目中的唯一素材");
                material = rows.into_iter().next().unwrap();
                ensure!(
                    kind != "text" || components["projector"].is_string(),
                    "此模型缺少视觉投影文件"
                );
                if let Some(m) = named {
                    input["prompt"] = prompt[m.get(0).unwrap().end()..].into()
                }
            }
            let device = text(&effective, "device_id").to_string();
            ensure!(
                device == "cpu" || regex::Regex::new(r"^(CUDA|Vulkan)\d+$")?.is_match(&device),
                "设备无效"
            );
            ensure!(
                effective["seed"]
                    .as_u64()
                    .is_some_and(|n| n <= u32::MAX as u64),
                "随机种子超出范围"
            );
            let component = match kind {
                "text" => "base",
                "image" | "video" => "image-video",
                "audio" => "audio",
                _ => bail!("任务类别无效"),
            };
            s.runtime.ensure(if is_qwen4 {
                if device.starts_with("CUDA") { "qwen4-cuda" } else { "qwen4" }
            } else if device.starts_with("CUDA") {
                match kind {
                    "text" => "text-cuda",
                    "audio" => "audio-cuda",
                    _ => "image-video-cuda",
                }
            } else {
                component
            })?;
            let inventory = s.devices(false);
            let dev = inventory
                .0
                .iter()
                .find(|v| v["id"] == device)
                .context("设备不可用，请刷新或选择 CPU")?;
            effective["device_name"] = dev["name"].clone();
            effective["pipeline"] = pipeline.into();
            if device == "cpu" {
                let cores = dev["logical_processors"]
                    .as_u64()
                    .unwrap_or(std::thread::available_parallelism()?.get() as u64);
                let threads = effective["cpu_threads"].as_u64().unwrap_or(cores);
                ensure!((1..=cores).contains(&threads), "CPU 线程数超出范围");
                effective["cpu_threads"] = threads.into();
            }
            effective["family"] = info["audioFamily"].clone();
            if let Some(spec) = package {
                effective["generation_package"] = model["generation_package"].clone();
                effective["family"] = spec["family"].clone();
                if spec["requiresReference"] == true || spec["imageReference"].is_string() {
                    ensure!(material.is_object(), "此配方需要参考素材")
                }
                if kind == "video" {
                    if effective["frames"].is_null() {
                        effective["frames"] = 5.into()
                    }
                    if effective["fps"].is_null() {
                        effective["fps"] = 8.into()
                    }
                }
            }
            if kind == "video"
                && pipeline == "h3-video"
                && (effective["frames"].is_null()
                    || matches!(effective["frames"].as_u64(), Some(14 | 5)))
            {
                effective["frames"] = 22.into();
                effective["fps"] = 24.into()
            }
            let (engine, folder, bin) = match kind {
                "text" if is_qwen4 => ("llama.cpp", crate::qwen4::ENGINE, "llama-server.exe"),
                "text" => ("llama.cpp", "text", "ailab-gguf.exe"),
                "audio" => ("audio.cpp", "audio", "audiocpp_cli.exe"),
                _ => ("stable-diffusion.cpp", "diffusion", "ailab-image.exe"),
            };
            effective["inference_engine"] = engine.into();
            let mut base = s.runtime.root.join(folder);
            if device.starts_with("CUDA") {
                base = base.join("cuda")
            } else if kind == "audio" && device.starts_with("Vulkan") {
                base = base.join("vulkan")
            }
            if kind == "text" {
                let tokens = effective["max_tokens"].as_u64().unwrap_or(128);
                let context = effective["context_limit"].as_u64().unwrap_or(2048);
                ensure!(
                    (1..=131072).contains(&tokens)
                        && (128..=1_048_576).contains(&context)
                        && tokens <= context,
                    "生成长度或上下文超出范围"
                );
                for (k, v) in [
                    ("max_tokens", json!(tokens)),
                    ("context_limit", json!(context)),
                    ("temperature", json!(0.7)),
                    ("top_p", json!(0.9)),
                    ("prefill_step_size", json!(512)),
                    ("kv_precision", json!("auto")),
                    ("stop", json!([])),
                    (
                        "cpu_threads",
                        json!(std::thread::available_parallelism()?.get().min(16)),
                    ),
                ] {
                    if effective[k].is_null() {
                        effective[k] = v
                    }
                }
                if effective["structured_output"] == true {
                    crate::text_server::output_schema(&effective)?;
                }
                crate::speculative::configure(&s.assets, &mut effective, &info, &components)?;
            } else if kind != "audio" {
                ensure!(
                    effective["steps"]
                        .as_u64()
                        .is_some_and(|n| (1..=100).contains(&n)),
                    "生成步数超出范围"
                );
                if kind == "image" {
                    crate::image_size::prepare(&mut effective)?;
                    if effective["inference_width"] != effective["width"]
                        || effective["inference_height"] != effective["height"]
                    {
                        ensure!(
                            s.runtime.root.join("diffusion/ffmpeg.exe").is_file(),
                            "自定义像素尺寸需要 FFmpeg，请先安装基础运行库"
                        );
                    }
                } else {
                    effective["inference_width"] = 512.into();
                    effective["inference_height"] = 320.into();
                    if pipeline == "animatediff-sd15" {
                        effective["strength"] = 0.55.into();
                    }
                    ensure!(
                        effective["frames"]
                            .as_u64()
                            .is_some_and(|n| (1..=129).contains(&n))
                            && effective["fps"]
                                .as_u64()
                                .is_some_and(|n| (1..=60).contains(&n)),
                        "视频帧数或帧率无效"
                    )
                }
            }
            let executable = package
                .map(|spec| crate::generation::engine(&s.runtime, spec, &device))
                .unwrap_or_else(|| {
                    if kind == "image"
                        && (effective["inference_width"] != 512
                            || effective["inference_height"] != 512)
                    {
                        base.join("sd-cli.exe")
                    } else {
                        base.join(bin)
                    }
                });
            if kind == "audio" && device != "cpu" {
                let backend = if device.starts_with("CUDA") {
                    "cuda"
                } else {
                    "vulkan"
                };
                let description = text(dev, "name")
                    .rsplit_once(" · ")
                    .map(|(n, _)| n)
                    .unwrap_or(text(dev, "name"))
                    .trim();
                let inventory = process::probe(&executable, &["--list-devices", "--json"], None)?;
                let rows = inventory
                    .lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .find_map(|v| v["devices"].as_array().cloned())
                    .context("音频设备列表缺失")?;
                let matches: Vec<_> = rows
                    .iter()
                    .filter(|v| {
                        v["backend"] == backend
                            && text(v, "description").trim() == description
                            && v["index"].is_u64()
                    })
                    .collect();
                effective["audio_device_index"] = matches
                    .iter()
                    .find(|v| v["name"] == device)
                    .or_else(|| {
                        if matches.len() == 1 {
                            matches.first()
                        } else {
                            None
                        }
                    })
                    .context("音频执行器未识别此 GPU")?["index"]
                    .clone();
            }
            executable
        };
        ensure!(exe.is_file(), "本机缺少执行器 {}", exe.display());
        Ok(
            json!({"task":task,"model":model,"file":file,"components":components,"hashes":hashes,"source":source,"exe":exe,"input":input,"material":material,"effective":effective,"fingerprint":digest(draft)}),
        )
    }
    pub fn preflight(&self, s: &Service, task: &Value) -> Value {
        let id = uid("preflight");
        let (can, effective, blocking) = match self.prepare(s, task) {
            Ok(plan) => {
                let cfg = plan["effective"].clone();
                let mut plans = self.plans.lock().unwrap();
                if plans.len() >= 128 {
                    if let Some(k) = plans.keys().next().cloned() {
                        plans.remove(&k);
                    }
                }
                plans.insert(id.clone(), plan);
                (true, cfg, json!([]))
            }
            Err(e) => (
                false,
                Value::Null,
                json!([{"code":"GGUF_PREFLIGHT","message":format!("{e:#}")}]),
            ),
        };
        json!({"id":id,"preflight_id":id,"can_submit":can,"draft_revision":task["draft_revision"],"blocking":blocking,"warnings":[],"effective_config":effective})
    }
    pub fn submit(&self, s: &Arc<Service>, req: &Value) -> Result<Value> {
        let task = &req["task"];
        let b = &req["body"];
        let mut plans = self.plans.lock().unwrap();
        let plan = plans
            .get_mut(text(b, "preflight_id"))
            .context("请重新检查草稿")?;
        ensure!(
            plan["task"]["id"] == task["id"]
                && plan["task"]["project_id"] == task["project_id"]
                && plan["task"]["draft_revision"] == task["draft_revision"]
                && b["expected_revision"] == task["draft_revision"]
                && plan["fingerprint"] == digest(&task["draft"]),
            "草稿已变化，请重新检查配置。"
        );
        if let Some(id) = plan["attempt"].as_str() {
            return Ok(records::public(
                s.row(id, "attempt", task["project_id"].as_str())?,
                &["events"],
            ));
        }
        let id = uid("attempt");
        let row = json!({"id":id,"task_id":task["id"],"project_id":task["project_id"],"state":"queued","state_version":1,"allowed_actions":["cancel"],"created_at":now(),
            "snapshot":task["draft"],"performance":{},"effective_config":plan["effective"],"material_id":plan["material"]["id"],"material_identity":plan["material"],"output_text":"","artifacts":[],"events":[],"idempotency_key":req["idempotencyKey"],"last_event_sequence":0});
        s.save_row(&row)?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.running
            .lock()
            .unwrap()
            .insert(id.clone(), cancel.clone());
        plan["attempt"] = id.into();
        self.sender
            .send(TaskRun {
                service: s.clone(),
                plan: plan.clone(),
                row: row.clone(),
                cancel,
                queued: Instant::now(),
            })
            .map_err(|_| anyhow::anyhow!("任务队列已关闭"))?;
        Ok(records::public(row, &["events"]))
    }
}
fn target_format(op: &str, r: &Value) -> Result<Value> {
    let targets: Value = serde_json::from_str(include_str!("../../app/hf/gguf-targets.json"))?;
    let target = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == r["target_format"])
        .context("目标精度无效")?;
    ensure!(op == "quantize" || target["name"] == "F16", "转换精度无效");
    let matrix = r["imatrix_path"].as_str();
    ensure!(
        target["requiresMatrix"] != true || matrix.is_some(),
        "该精度需要重要性矩阵"
    );
    if let Some(m) = matrix {
        let p = Path::new(m);
        ensure!(
            op == "quantize"
                && p.is_absolute()
                && p.is_file()
                && p.extension().and_then(|s| s.to_str()).is_some_and(|s| s
                    .eq_ignore_ascii_case("dat")
                    || s.eq_ignore_ascii_case("gguf"))
                && target["bits"].as_u64().unwrap_or(32) < 16,
            "重要性矩阵无效"
        )
    }
    Ok(target.clone())
}
pub fn conversion_task(op: &str, b: &Value, key: &str) -> Result<Value> {
    let id = text(b, "model_id");
    ensure!(
        text(b, "project_id").starts_with("project-")
            && (records::valid_id(id, "hf", 24) || records::valid_id(id, "local", 32))
            && !key.is_empty()
            && key.len() <= 150,
        "请选择当前项目中的源模型"
    );
    target_format(op, b)?;
    let mut identity = json!([b["project_id"], key, op, id, b["target_format"]]);
    let mut r = json!({"engine":"gguf-conversion","device_id":"cpu","seed":0,"target_format":b["target_format"]});
    if let Some(m) = b["imatrix_path"].as_str() {
        identity.as_array_mut().unwrap().push(m.into());
        r["imatrix_path"] = m.into()
    }
    let name = if op == "convert" {
        "Safetensors → GGUF "
    } else {
        "GGUF 量化 · "
    };
    Ok(
        json!({"id":format!("task-{}",&digest(&identity)[..32]),"project_id":b["project_id"],"name":format!("{name}{}",text(b,"target_format")),"kind":"text","operation":op,"created_at":now(),"draft_revision":1,
        "draft":{"kind":"text","operation":op,"model_id":id,"dataset_id":null,"input":{},"runtime":r}}),
    )
}
impl TaskRun {
    fn save(&self) -> Result<()> {
        self.service.save_row(&self.row)
    }
    fn run(&mut self) -> Result<()> {
        ensure!(!self.cancel.load(Ordering::Acquire), "任务已取消");
        self.row["state"] = "running".into();
        self.row["phase"] = "loading".into();
        self.row["started_at"] = now().into();
        self.row["state_version"] = 2.into();
        self.row["performance"]["queue_ms"] = (self.queued.elapsed().as_secs_f64() * 1000.).into();
        self.save()?;
        let start = Instant::now();
        let file = PathBuf::from(text(&self.plan, "file"));
        let exe = PathBuf::from(text(&self.plan, "exe"));
        let op = text(&self.row["snapshot"], "operation").to_owned();
        let dir = self.service.trials().join(text(&self.row, "id"));
        fs::create_dir_all(&dir)?;
        verify_plan_weights(&self.plan, &self.cancel)?;
        self.row["performance"]["verify_ms"] = (start.elapsed().as_secs_f64() * 1000.).into();
        self.row["phase"] = "generating".into();
        self.save()?;
        let render = Instant::now();
        if op == "generate" && self.row["snapshot"]["kind"] == "image" {
            let count = crate::image_size::batch_count(&self.plan["effective"])?;
            if count > 1 {
                let result = self.generate_images(&dir, &exe, &file, count);
                self.row["performance"]["render_ms"] =
                    (render.elapsed().as_secs_f64() * 1000.).into();
                return result;
            }
        }
        let (artifact, mime) = if matches!(op.as_str(), "quantize" | "convert") {
            self.convert(&dir, &exe, &file, &op)?;
            ("conversion.json", "application/json")
        } else {
            self.generate(&dir, &exe, &file)?
        };
        self.row["performance"]["render_ms"] = (render.elapsed().as_secs_f64() * 1000.).into();
        let output = dir.join(artifact);
        let size = output.metadata()?.len();
        ensure!(
            size > 0 && (mime == "text/plain" || size <= 64 << 20),
            "产物大小超出范围"
        );
        self.row["artifacts"] = json!([{"id":uid("artifact"),"name":artifact,"media_type":mime,"path":output,"sha256":sha256(&output)?,"size":size}]);
        if mime == "text/plain" {
            let txt = fs::read_to_string(output)?;
            self.row["output_text"] = txt.clone().into();
            self.row["artifacts"][0]["text"] = txt.into()
        }
        Ok(())
    }
    fn generate_images(&mut self, dir: &Path, exe: &Path, file: &Path, count: u64) -> Result<()> {
        let start = self.plan["effective"]["seed"]
            .as_u64()
            .context("缺少随机种子")?;
        for i in 0..count {
            ensure!(!self.cancel.load(Ordering::Acquire), "任务已取消");
            let seed = crate::image_size::batch_seed(start.try_into()?, i.try_into()?);
            // Only this job's private execution plan changes. The saved draft and
            // effective configuration retain the starting seed for the whole run.
            self.plan["effective"]["seed"] = seed.into();
            let staging = tempfile::tempdir_in(dir)?;
            let (generated, mime) = self.generate(staging.path(), exe, file)?;
            ensure!(mime == "image/png", "图片执行器返回了其他类型的产物");
            let source = staging.path().join(generated);
            let size = source.metadata()?.len();
            ensure!((1..=64 << 20).contains(&size), "产物大小超出范围");
            let digest = sha256(&source)?;
            let name = format!("image-{:02}.png", i + 1);
            let output = dir.join(&name);
            fs::rename(source, &output)?;
            let item = json!({"id":uid("artifact"),"name":name,"media_type":mime,"path":output,
                "sha256":digest,"size":size,"seed":seed,"image_index":i+1});
            self.row["artifacts"]
                .as_array_mut()
                .context("缺少图片产物列表")?
                .push(item);
            self.row["progress"] = ((i + 1) as f64 / count as f64).into();
            self.save()?;
        }
        Ok(())
    }
    fn convert(&mut self, dir: &Path, exe: &Path, file: &Path, op: &str) -> Result<()> {
        let cfg = &self.plan["effective"];
        let target = text(cfg, "target_format");
        let kind = target_format(op, cfg)?;
        let stage = tempfile::tempdir_in(dir)?;
        let pending = stage.path().join("pending.gguf");
        let mut args = vec![];
        if op == "quantize" {
            if let Some(m) = cfg["imatrix_path"].as_str() {
                ensure!(
                    sha256(Path::new(m))? == cfg["imatrix_sha256"],
                    "重要性矩阵已变化"
                );
                args.extend(["--imatrix".into(), m.into()])
            }
            args.extend([
                file.to_string_lossy().into_owned(),
                pending.to_string_lossy().into_owned(),
                target.to_owned(),
                std::thread::available_parallelism()?
                    .get()
                    .min(8)
                    .to_string(),
            ]);
        } else {
            let src = weights::safetensors(file)?;
            ensure!(
                src["digest"] == self.plan["source"]["digest"],
                "源权重已变化"
            );
            let input = stage.path().join("input");
            fs::create_dir(&input)?;
            for f in src["files"].as_array().unwrap() {
                let name = text(f, "path");
                if name == "tokenizer_config.json" && file.join("chat_template.jinja").is_file() {
                    continue;
                }
                let dest = input.join(name);
                if fs::hard_link(file.join(name), &dest).is_err() {
                    fs::copy(file.join(name), dest)?;
                }
            }
            if file.join("chat_template.jinja").is_file() {
                let mut cfg = if file.join("tokenizer_config.json").is_file() {
                    serde_json::from_slice(&fs::read(file.join("tokenizer_config.json"))?)?
                } else {
                    json!({})
                };
                cfg["chat_template"] = fs::read_to_string(file.join("chat_template.jinja"))?.into();
                profile::save(&input.join("tokenizer_config.json"), &cfg)?
            }
            args.extend([
                input.to_string_lossy().into_owned(),
                pending.to_string_lossy().into_owned(),
            ]);
        }
        // Quantization uses CPU kernels. Loading the Vulkan backend here can
        // compile shaders for several minutes before opening even a tiny model.
        let cli = if op == "quantize" {
            let tools = stage.path().join("cpu-tools");
            fs::create_dir(&tools)?;
            process::cpu_tool(exe, &tools)?
        } else {
            exe.to_owned()
        };
        process::execute(&cli, &args, dir, None, &self.cancel, |_| Ok(()))?;
        let info = weights::gguf(&pending)?;
        ensure!(
            info["kind"] == "text" && info["fileType"] == kind["fileType"],
            "输出架构或 GGUF 精度不匹配"
        );
        let validation = json!({"action":"generate","model":pending,"prompt":"Hello","runtime":{"engine":"ailab-gguf","device_id":"cpu","seed":0,"temperature":0,"top_p":1,"context_limit":128,"max_tokens":1,"cpu_threads":2,"stop":[],"prefill_step_size":512,"kv_precision":"auto"}});
        let mut done = false;
        process::execute(
            &self.service.runtime.root.join("text/ailab-gguf.exe"),
            &[],
            dir,
            Some(&validation),
            &self.cancel,
            |e| {
                done |= e["type"] == "done";
                Ok(())
            },
        )?;
        ensure!(done, "新模型加载检查失败");
        let sha = sha256(&pending)?;
        let dest = dir.join("converted.gguf");
        let size = pending.metadata()?.len();
        let report = json!({"source_model_id":self.plan["model"]["id"],"source_version":self.plan["model"]["version_id"],"source_manifest":self.plan["model"]["manifest_digest"],"output_weight_bytes":size,"target_format":target,"architecture":info["arch"],"sha256":sha});
        profile::save(&dir.join("conversion.json"), &report)?;
        fs::rename(&pending, &dest)?;
        self.row["converted_weight"] = json!({"file":dest,"sha":sha,"size":size,"name":format!("{} · {target}",text(&self.plan["model"],"name"))});
        self.row["effective_config"]["output_path"] = json!(dest);
        self.row["effective_config"]["output_weight_bytes"] = size.into();
        self.row["output_text"] =
            format!("已生成 {target} GGUF，并已通过本机执行器加载检查。").into();
        Ok(())
    }
    fn generate(
        &mut self,
        dir: &Path,
        exe: &Path,
        file: &Path,
    ) -> Result<(&'static str, &'static str)> {
        let cfg = self.plan["effective"].clone();
        let input = self.plan["input"].clone();
        let kind = text(&self.row["snapshot"], "kind").to_owned();
        let media = self.plan["material"]["path"].as_str();
        if let Some(file) = media {
            ensure!(
                sha256(Path::new(file))? == self.plan["material"]["manifest_digest"],
                "输入素材摘要已变化"
            )
        }
        let scratch = tempfile::tempdir_in(dir)?;
        let cwd = scratch.path();
        let run = |exe: &Path, args: &[String], input: Option<&Value>| {
            process::execute(exe, args, cwd, input, &self.cancel, |_| Ok(()))
        };
        let cpu_tool;
        let exe = if kind == "image"
            && cfg["device_id"] == "cpu"
            && exe.with_file_name("ggml-vulkan.dll").is_file()
        {
            let tools = cwd.join("diffusion");
            fs::create_dir(&tools)?;
            cpu_tool = process::cpu_tool(exe, &tools)?;
            cpu_tool.as_path()
        } else {
            exe
        };
        let finish_image = || {
            crate::image_size::finish(
                cwd,
                &cfg,
                &self.service.runtime.root.join("diffusion/ffmpeg.exe"),
                &self.cancel,
            )
        };
        if let Some(id) = cfg["generation_package"].as_str() {
            let job = crate::generation::Generation {
                exe,
                runtime: &self.service.runtime,
                cwd,
                weights: file,
                extra: &self.plan["components"],
                cfg: &cfg,
                input: &input,
                material: media,
                cancel: &self.cancel,
            };
            let result = job.run(id)?;
            if kind == "image" {
                finish_image()?;
            }
            fs::rename(cwd.join(result.0), dir.join(result.0))?;
            return Ok(result);
        }
        if kind == "text" {
            let mut request =
                json!({"action":"generate","model":file,"prompt":input["prompt"],"runtime":cfg});
            if let Some(media) = media {
                request["media"] = media.into();
                request["projector"] = self.plan["components"]["projector"].clone()
            }
            if let Some(ple) = self.plan["components"]["ple_table"].as_str() {
                request["ple_table"] = ple.into()
            }
            let mut bytes = Vec::new();
            let mut reasoning = String::new();
            let mut done = false;
            let mut last = Instant::now();
            let mut on_event = |ev: Value| {
                let t = text(&ev, "type");
                if t == "reasoning" {
                    reasoning.push_str(text(&ev, "text"));
                    if cfg["stream"] != false && last.elapsed().as_millis() > 200 {
                        self.row["reasoning_text"] = reasoning.clone().into();
                        self.service.save_row(&self.row)?;
                        last = Instant::now();
                    }
                    return Ok(());
                }
                if t == "bytes" {
                    bytes.extend(hex::decode(text(&ev, "hex"))?);
                    if cfg["stream"] != false {
                        let n = std::str::from_utf8(&bytes)
                            .map(|_| bytes.len())
                            .unwrap_or_else(|e| e.valid_up_to());
                        self.row["output_text"] =
                            String::from_utf8_lossy(&bytes[..n]).into_owned().into();
                    }
                }
                if t == "done" {
                    done = true;
                    self.row["result"] = ev.clone();
                }
                if (t == "first_token" || t == "bytes")
                    && self.row["performance"]["first_token_ms"].is_null()
                {
                    self.row["performance"]["first_token_ms"] =
                        (self.queued.elapsed().as_secs_f64() * 1000.).into();
                }
                if t == "prefill" {
                    for (field, key) in [
                        ("prefill_chunks", "chunks"),
                        ("actual_kv_precision", "kv_precision"),
                        ("micro_batch", "ubatch"),
                        ("actual_cpu_threads", "threads"),
                    ] {
                        if !ev[key].is_null() {
                            self.row["effective_config"][field] = ev[key].clone()
                        }
                    }
                }
                for (k, v) in ev.as_object().into_iter().flatten() {
                    if v.is_number()
                        && (k.ends_with("_ms") || k.ends_with("_tokens") || k.ends_with("_second"))
                    {
                        self.row["performance"][k] = v.clone()
                    }
                }
                if t != "bytes" {
                    let sequence = self.row["last_event_sequence"].as_u64().unwrap_or(0) + 1;
                    self.row["last_event_sequence"] = sequence.into();
                    self.row["events"].as_array_mut().unwrap().push(
                        json!({"type":t,"sequence":sequence,"payload":ev,"created_at":now()}),
                    );
                }
                if last.elapsed().as_millis() > 200 {
                    self.service.save_row(&self.row)?;
                    last = Instant::now()
                }
                Ok(())
            };
            let mut session = self.service.resident.lock().unwrap();
            if crate::text_server::required(&cfg) {
                let identity = resident_key(&self.plan);
                if session
                    .as_ref()
                    .is_none_or(|host| host.identity != identity)
                {
                    let owner = session.take().map(|h| h.owner).unwrap_or_default();
                    *session = Some(crate::resident::Host::open(
                        &self.plan,
                        identity,
                        &owner,
                        &self.cancel,
                    )?);
                }
                let Some(crate::resident::Backend::Http(host)) =
                    session.as_mut().map(|s| &mut s.backend)
                else {
                    bail!("语言服务状态无效")
                };
                let result = host.run(&self.plan, &self.cancel, &mut on_event);
                if !reasoning.is_empty() {
                    self.row["reasoning_text"] = reasoning.into();
                }
                if result.is_err() {
                    session.take();
                }
                let output = result?;
                fs::write(dir.join("result.txt"), output)?;
                return Ok(("result.txt", "text/plain"));
            }
            if let Some(host) = session
                .as_mut()
                .filter(|h| h.identity == resident_key(&self.plan))
            {
                let crate::resident::Backend::Native(host) = &mut host.backend else {
                    bail!("模型服务状态无效")
                };
                let result = host.run(&request, &self.cancel, &mut on_event);
                if result.is_err() {
                    session.take();
                }
                result?;
            } else {
                session.take();
                drop(session);
                process::execute(exe, &[], cwd, Some(&request), &self.cancel, &mut on_event)?
            }
            ensure!(done, "推理进程没有返回完成状态。");
            fs::write(dir.join("result.txt"), bytes)?;
            return Ok(("result.txt", "text/plain"));
        }
        let dest = cwd.join("weights.gguf");
        link_weight(file, &dest)?;
        for (role, path) in self.plan["components"].as_object().unwrap() {
            ensure!(
                role.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                "模型组件名称无效"
            );
            link_weight(
                Path::new(path.as_str().context("组件路径无效")?),
                &cwd.join(format!("{role}.gguf")),
            )?;
        }
        if kind == "audio" {
            let family = cfg["family"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("kokoro_tts");
            let device = text(&cfg, "device_id");
            let backend = if device == "cpu" {
                "cpu"
            } else if device.starts_with("CUDA") {
                "cuda"
            } else {
                "vulkan"
            };
            let args = [
                "--task",
                "tts",
                "--family",
                family,
                "--model",
                "weights.gguf",
                "--backend",
                backend,
                "--mode",
                "offline",
                "--text",
                text(&input, "prompt"),
                "--out",
                "speech.wav",
            ];
            let mut args = args.map(String::from).to_vec();
            args.extend([
                "--seed".into(),
                cfg["seed"].to_string(),
                "--threads".into(),
                cfg["cpu_threads"].as_u64().unwrap_or(4).to_string(),
            ]);
            if backend != "cpu" {
                args.extend(["--device".into(), cfg["audio_device_index"].to_string()])
            }
            if family == "kokoro_tts" {
                args.extend([
                    "--voice-id".into(),
                    cfg["voice"].as_str().unwrap_or("zf_xiaobei").into(),
                    "--language".into(),
                    "zh".into(),
                    "--request-option".into(),
                    format!("speed={}", cfg["speed"].as_f64().unwrap_or(1.)),
                ]);
            }
            if family == "qwen3_tts" {
                args.extend([
                    "--language".into(),
                    "zh".into(),
                    "--request-option".into(),
                    "voice_id=Vivian".into(),
                    "--request-option".into(),
                    format!("max_tokens={}", cfg["max_tokens"].as_u64().unwrap_or(2048)),
                    "--text-chunk-size".into(),
                    "8192".into(),
                ]);
            }
            run(exe, &args, None)?;
            fs::rename(cwd.join("speech.wav"), dir.join("speech.wav"))?;
            return Ok(("speech.wav", "audio/wav"));
        }
        if let Some(media) = media.filter(|_| kind == "video") {
            let args=["-v","error","-i",media,"-vf","scale=512:288:force_original_aspect_ratio=decrease,pad=512:288:(ow-iw)/2:(oh-ih)/2,pad=512:320:0:16,setsar=1","-frames:v","1","-pix_fmt","rgb24","-f","rawvideo","condition.rgb"].map(String::from);
            run(
                &self.service.runtime.root.join("diffusion/ffmpeg.exe"),
                &args,
                None,
            )?;
        }
        let request = json!({"kind":kind,"input":input,"runtime":cfg,"has_image":media.is_some(),"has_audio":!self.plan["components"]["audio_vae"].is_null()});
        if kind == "image" && exe.ends_with("sd-cli.exe") {
            crate::image_size::run_model(exe, cwd, &cfg, &input, &self.cancel)?;
        } else {
            run(exe, &[], Some(&request))?;
        }
        if kind == "image" {
            finish_image()?;
            fs::rename(cwd.join("image.png"), dir.join("image.png"))?;
            return Ok(("image.png", "image/png"));
        }
        let frames = cfg["frames"].as_u64().context("视频帧数无效")?;
        let fps = cfg["fps"].as_u64().context("视频帧率无效")?;
        ensure!(
            cwd.join("frames.rgb").metadata()?.len() == 512 * 320 * frames * 3,
            "视频帧数量不匹配"
        );
        let mut args = [
            "-v",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            "512x320",
            "-framerate",
        ]
        .map(String::from)
        .to_vec();
        args.extend([fps.to_string(), "-i".into(), "frames.rgb".into()]);
        if cwd.join("audio.json").is_file() {
            let audio: Value = serde_json::from_slice(&fs::read(cwd.join("audio.json"))?)?;
            let rate = audio["rate"].as_u64().context("音轨采样率无效")?;
            let channels = audio["channels"].as_u64().unwrap_or(0);
            ensure!(
                (8000..=192000).contains(&rate) && matches!(channels, 1 | 2),
                "无效的音轨"
            );
            args.extend([
                "-f".into(),
                "f32le".into(),
                "-ar".into(),
                rate.to_string(),
                "-ac".into(),
                channels.to_string(),
                "-i".into(),
                "audio.f32".into(),
                "-c:a".into(),
                "aac".into(),
            ]);
        }
        args.extend([
            "-frames:v".into(),
            frames.to_string(),
            "-vf".into(),
            "crop=512:288:0:16,scale=1024:576:flags=lanczos,setsar=1".into(),
            "-c:v".into(),
            "libx264".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-movflags".into(),
            "+faststart".into(),
            "video.mp4".into(),
        ]);
        run(
            &self.service.runtime.root.join("diffusion/ffmpeg.exe"),
            &args,
            None,
        )?;
        fs::rename(cwd.join("video.mp4"), dir.join("video.mp4"))?;
        Ok(("video.mp4", "video/mp4"))
    }
}
fn link_weight(src: &Path, dest: &Path) -> Result<()> {
    if fs::hard_link(src, dest).is_err() {
        fs::copy(src, dest)?;
    }
    Ok(())
}
fn verify_plan_weights(plan: &Value, cancel: &AtomicBool) -> Result<()> {
    let model = &plan["model"];
    let file = Path::new(text(plan, "file"));
    let op = text(&plan["task"], "operation");
    for f in plan["hashes"].as_object().unwrap().values() {
        ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
        let p = Path::new(text(f, "file"));
        if f["size"].is_number() {
            ensure!(
                f["size"].as_u64() == Some(p.metadata()?.len()),
                "模型文件大小已变化"
            )
        }
        if let Some(h) = f["sha256"].as_str() {
            ensure!(sha256(p)? == h, "模型文件摘要已变化")
        }
    }
    if records::valid_id(text(model, "id"), "local", 32) && op != "convert" {
        let base = sha256(&file)?;
        let hashes = &model["component_digests"];
        let identity = if !hashes.is_object() {
            base
        } else if hashes.as_object().unwrap().len() == 1 && hashes["motion"].is_string() {
            digest(&json!([base, hashes["motion"]]))
        } else {
            let mut pairs: Vec<_> = hashes.as_object().unwrap().iter().collect();
            pairs.sort_by_key(|(k, _)| *k);
            digest(&json!([base, pairs]))
        };
        ensure!(model["manifest_digest"] == identity, "本地模型文件已变化");
    }
    Ok(())
}
fn resident_key(p: &Value) -> String {
    let c = &p["effective"];
    digest(&json!([
        p["task"]["project_id"],
        p["task"]["id"],
        p["file"],
        p["model"]["manifest_digest"],
        p["exe"],
        c["device_id"],
        c["context_limit"],
        c["kv_precision"],
        c["cpu_threads"],
        c["prefill_step_size"],
        c["prefix_cache"],
        crate::text_server::required(c),
        c["speculative_mode"],
        c["speculative_draft_path"]
    ]))
}

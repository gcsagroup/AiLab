use crate::{
    environment, profile,
    records::{self, list, page, public, text},
    runtime::{sha256, Runtime},
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use url::Url;

pub struct Service {
    pub profile: PathBuf,
    pub assets: PathBuf,
    pub runtime: Runtime,
    pub smoke: Option<PathBuf>,
    pub grants: Mutex<HashMap<String, PathBuf>>,
    report: Mutex<Option<Value>>,
    inventory: Mutex<Option<environment::Inventory>>,
    inventory_probe: Mutex<()>,
    report_probe: Mutex<()>,
    weights: Mutex<HashMap<PathBuf, (std::time::SystemTime, u64, Value)>>,
    attempt_summaries: Mutex<BTreeMap<String, Value>>,
    pub hub: crate::hub::Hub,
    imports: crate::imports::Imports,
    pub tasks: crate::tasks::Tasks,
    pub remote: crate::remote::Remote,
    pub resident: Mutex<Option<crate::resident::Host>>,
    pub library: crate::library::Library,
}
impl Service {
    pub fn new(profile: PathBuf, assets: PathBuf, smoke: Option<PathBuf>) -> Result<Self> {
        let mut service = Self {
            runtime: Runtime::new(&profile, &assets)?,
            hub: crate::hub::Hub::new(&profile, &assets)?,
            profile,
            assets,
            smoke,
            grants: Mutex::new(HashMap::new()),
            report: Mutex::new(None),
            inventory: Mutex::new(None),
            inventory_probe: Mutex::new(()),
            report_probe: Mutex::new(()),
            weights: Default::default(),
            attempt_summaries: Default::default(),
            imports: Default::default(),
            tasks: Default::default(),
            remote: Default::default(),
            resident: Default::default(),
            library: Default::default(),
        };
        for mut row in list(&service.trials(), "attempt", None)? {
            if row["executor_type"]=="remote" && crate::remote::active(&row) {
                crate::remote::interrupted(&mut row,"上次关闭时远端状态尚未核实。");
                service.save_row(&row)?;
            } else if matches!(text(&row, "state"), "running" | "queued" | "cancelling") {
                row["state"] = "cancelled".into();
                row["phase"] = Value::Null;
                row["allowed_actions"] = json!([]);
                row["completed_at"] = crate::hub::now().into();
                row["state_version"] = (row["state_version"].as_u64().unwrap_or(0) + 1).into();
                row["error"] = json!({"message":"上次关闭程序时任务已中断。"});
                service.save_row(&row)?;
            } else {
                let id = text(&row, "id").to_owned();
                service
                    .attempt_summaries
                    .get_mut()
                    .unwrap()
                    .insert(id, public(row, &["events"]));
            }
        }
        Ok(service)
    }
    pub fn model_dir(&self) -> PathBuf {
        self.profile.join("official-models/models")
    }
    pub fn trials(&self) -> PathBuf {
        self.profile.join("official-models/trials")
    }
    pub fn save_row(&self, row: &Value) -> Result<()> {
        let id = text(row, "id");
        ensure!(
            ["attempt", "local", "work", "workflow", "export", "material"]
                .iter()
                .any(|k| records::valid_id(id, k, 32)),
            "记录编号无效"
        );
        let path = self.trials().join(format!("{id}.json"));
        if !id.starts_with("attempt-") {
            return profile::save(&path, row);
        }
        // Keep publication order identical on disk and in the list seen by the UI.
        let mut index = self.attempt_summaries.lock().unwrap();
        profile::save(&path, row)?;
        if row["deleted"] == true {
            index.remove(id);
        } else {
            let summary = row
                .as_object()
                .unwrap()
                .iter()
                .filter(|(k, _)| k.as_str() != "events")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            index.insert(id.to_owned(), Value::Object(summary));
        }
        Ok(())
    }
    pub fn attempts(&self, project: Option<&str>, task: Option<&str>) -> Vec<Value> {
        let mut items: Vec<_> = self
            .attempt_summaries
            .lock()
            .unwrap()
            .values()
            .filter(|r| {
                project.is_none_or(|p| r["project_id"] == p)
                    && task.is_none_or(|t| r["task_id"] == t)
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| text(b, "created_at").cmp(text(a, "created_at")));
        items
    }
    pub fn row(&self, id: &str, kind: &str, project: Option<&str>) -> Result<Value> {
        ensure!(records::valid_id(id, kind, 32), "记录编号无效");
        let row: Value =
            serde_json::from_slice(&fs::read(self.trials().join(format!("{id}.json")))?)?;
        ensure!(
            row["id"] == id && project.is_none_or(|p| row["project_id"] == p),
            "当前项目缺少该记录"
        );
        Ok(row)
    }
    pub fn devices(&self, refresh: bool) -> environment::Inventory {
        if !refresh {
            if let Some(data) = self.inventory.lock().unwrap().as_ref() {
                return data.clone();
            }
        }
        let _probe = self.inventory_probe.lock().unwrap();
        if !refresh {
            if let Some(data) = self.inventory.lock().unwrap().as_ref() {
                return data.clone();
            }
        }
        let data = environment::inventory(&self.runtime.root);
        *self.inventory.lock().unwrap() = Some(data.clone());
        data
    }
    fn report(&self, refresh: bool) -> Result<Value> {
        if !refresh {
            if let Some(report) = self.report.lock().unwrap().as_ref() {
                return Ok(report.clone());
            }
        }
        let _probe = self.report_probe.lock().unwrap();
        if !refresh {
            if let Some(report) = self.report.lock().unwrap().as_ref() {
                return Ok(report.clone());
            }
        }
        let report =
            environment::report(&self.runtime.root, &self.model_dir(), self.devices(refresh))?;
        *self.report.lock().unwrap() = Some(report.clone());
        Ok(report)
    }
    pub fn export_report(&self, id: &str, dest: Option<&Path>) -> Result<Value> {
        let saved = self.report.lock().unwrap();
        let report = saved.as_ref().context("请先检测环境")?;
        ensure!(report["id"] == id, "检测结果已更新，请刷新后导出。");
        if let Some(path) = dest {
            profile::save(path, report)?;
            return Ok(
                json!({"saved":true,"filename":path.file_name().unwrap_or_default().to_string_lossy()}),
            );
        }
        Ok(json!({"saved":false}))
    }
    fn weight_info(&self, file: &Path) -> Result<Value> {
        let stat = file.metadata()?;
        let stamp = stat.modified()?;
        let mut cache = self.weights.lock().unwrap();
        if let Some((time, len, info)) = cache.get(file) {
            if stamp == *time && stat.len() == *len {
                return Ok(info.clone());
            }
        }
        let info = crate::weights::gguf(file)?;
        if cache.len() >= 128 {
            cache.clear()
        }
        cache.insert(file.to_owned(), (stamp, stat.len(), info.clone()));
        Ok(info)
    }
    pub fn models(&self, p: Option<&str>) -> Result<Vec<Value>> {
        let mut models = vec![];
        for j in list(
            &self.profile.join("official-models/downloads"),
            "download",
            p,
        )? {
            if !j["registeredAt"].is_string() {
                continue;
            }
            let id = text(&j, "modelId");
            if !records::valid_id(id, "hf", 24) {
                continue;
            }
            let dir = self.model_dir().join(id);
            let kind = match text(&j, "task") {
                "text-to-image" | "image-to-image" | "unconditional-image-generation" => "image",
                "text-to-video" | "image-to-video" | "video-to-video" => "video",
                "text-to-speech"
                | "text-to-audio"
                | "audio-to-audio"
                | "automatic-speech-recognition" => "audio",
                _ => "text",
            };
            let name = records::download(&j)["name"].clone();
            let present = j["files"].as_array().is_some_and(|items| {
                !items.is_empty()
                    && items.iter().all(|f| {
                        records::safe_path(text(f, "path")).is_ok()
                            && dir
                                .join(text(f, "path"))
                                .metadata()
                                .is_ok_and(|m| m.is_file() && Some(m.len()) == f["size"].as_u64())
                    })
            });
            let main = j["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|f| f["role"].is_null())
                .map(|f| text(f, "path"))
                .filter(|n| {
                    n.to_ascii_lowercase().ends_with(".gguf")
                        && !n.to_ascii_lowercase().contains("mmproj")
                })
                .min_by_key(|n| *n != text(&j, "filename"));
            let mut info = main
                .filter(|_| present)
                .and_then(|n| self.weight_info(&dir.join(n)).ok())
                .unwrap_or_default();
            let package = crate::generation::installed_job(&j);
            if let Some(spec) = package
                .and_then(crate::generation::spec)
                .filter(|_| present)
            {
                info["kind"] = spec["kind"].clone();
                info["pipeline"] = if spec["kind"] == "audio" {
                    format!("audiocpp-{}", text(spec, "task"))
                } else {
                    format!("diffusion-{}", text(spec, "kind"))
                }
                .into();
            }
            let can_run = info["kind"].as_str().is_some_and(|k| !k.is_empty());
            let kind = if can_run { text(&info, "kind") } else { kind };
            let projector = j["files"].as_array().into_iter().flatten().any(|f| {
                f["role"] == "projector" || text(f, "path").to_ascii_lowercase().contains("mmproj")
            });
            models.push(json!({"id":id,"project_id":j["projectId"],"name":name,"format":j["format"],"status":"downloaded","kind":kind,"modality":kind,"path":dir,
                "version_id":j["revision"],"manifest_digest":j["manifestDigest"],"total_bytes":j["totalBytes"],"default_engine":"ailab-gguf",
                "execution_available":can_run,"pipeline":info["pipeline"],"generation_package":package,"supports_media":projector,"supports_thinking":info["arch"]=="qwen3" || info["pipeline"]==crate::qwen4::PIPELINE,
                "gguf_quantizable":can_run&&kind=="text"&&!projector&&info["floatWeights"]==true&&info["splitCount"].as_u64().unwrap_or(1)<=1,
                "gguf_has_experts":info["experts"],"workflow_eligible":can_run&&(matches!(kind,"image"|"audio")||info["pipeline"]=="h3-video"),
                "provenance":{"source":"huggingface","repo":j["repoId"],"revision":j["revision"],"license":j["license"],"source_url":format!("https://huggingface.co/{}/tree/{}",text(&j,"repoId"),text(&j,"revision"))}}));
        }
        for mut row in list(&self.trials(), "local", p)? {
            if !Path::new(text(&row, "path")).exists() || row["format"] == "safetensors" {
                row["execution_available"] = false.into()
            }
            if row["motion_digest"].is_string() {
                row["component_digests"]["motion"] = row["motion_digest"].clone();
                row["pipeline"] = "animatediff-sd15".into();
            }
            if row["execution_available"] == true
                && row["format"] == "gguf"
                && (row["gguf_quantizable"].is_null() || row["pipeline"] == "llama-chat")
            {
                if let Ok(info) = self.weight_info(Path::new(text(&row, "path"))) {
                    if info["pipeline"] == crate::qwen4::PIPELINE {
                        row["pipeline"] = info["pipeline"].clone();
                        row["supports_thinking"] = true.into();
                        row["supports_media"] = row["component_digests"]["projector"].is_string().into();
                    }
                    row["gguf_quantizable"] = json!(
                        row["kind"] == "text"
                            && row["component_digests"]
                                .as_object()
                                .is_none_or(|m| m.is_empty())
                            && info["floatWeights"] == true
                            && info["splitCount"].as_u64().unwrap_or(1) <= 1
                    );
                    row["gguf_has_experts"] = info["experts"].clone();
                }
            }
            if row["workflow_eligible"].is_null() {
                row["workflow_eligible"] = json!(
                    row["execution_available"] == true
                        && (row["kind"] == "image"
                            || row["kind"] == "audio"
                            || matches!(text(&row, "pipeline"), "animatediff-sd15" | "h3-video"))
                );
            }
            models.push(row);
        }
        Ok(models)
    }
    pub fn request(self: &std::sync::Arc<Self>, req: &Value) -> Result<Value> {
        let path = text(req, "path");
        let method = text(req, "method");
        ensure!(
            path.starts_with('/')
                && !path.starts_with("//")
                && matches!(method, "GET" | "POST" | "PATCH" | "DELETE")
                && req.to_string().len() <= 1024000,
            "工作台请求格式无效。"
        );
        let url = Url::parse("https://local.invalid")?.join(path)?;
        ensure!(
            url.host_str() == Some("local.invalid"),
            "工作台请求路径无效。"
        );
        let params: HashMap<_, _> = url.query_pairs().into_owned().collect();
        let param = |k: &str| params.get(k).map(String::as_str);
        let p = param("project_id");
        let refresh = param("refresh") == Some("true");
        let parts: Vec<_> = url.path().trim_matches('/').split('/').collect();
        let rows = |k: &str| list(&self.trials(), k, p);
        if let Some(answer) = crate::remote::route(self, method, &parts, p, param("execution_target_id"), req) {
            return answer;
        }
        if (parts.first() == Some(&"workflow-runs") && method != "GET")
            || (parts.first() == Some(&"tasks")
                && parts.get(1).is_some_and(|id| id.starts_with("task-wf-"))
                && parts.get(2) != Some(&"record"))
        {
            return crate::workflow::request(self, &parts, method, p, req);
        }
        let find = |kind: &str, id: &str| -> Result<Value> {
            rows(kind)?
                .into_iter()
                .find(|r| r["id"] == id)
                .context("当前项目缺少该记录。")
        };
        match (method, parts.as_slice()) {
            ("POST" | "DELETE", ["models", "resident"]) => {
                self.tasks.select(self, &req["body"], method == "DELETE")
            }
            ("POST", ["conversions"]) => {
                crate::tasks::conversion_task("quantize", &req["body"], text(req, "idempotencyKey"))
            }
            ("POST", ["format-conversions"]) => {
                crate::tasks::conversion_task("convert", &req["body"], text(req, "idempotencyKey"))
            }
            ("POST", ["tasks", id, action @ ("attempts" | "preflight")]) => {
                ensure!(
                    id.starts_with("task-") && req["task"]["id"] == *id,
                    "任务记录无效"
                );
                if *action == "preflight" {
                    Ok(self.tasks.preflight(self, &req["task"]))
                } else {
                    self.tasks.submit(self, req)
                }
            }
            ("POST", ["attempts", id, "cancel" | "force-stop"]) => self.tasks.cancel(self, id, p),
            ("POST", [kind @ ("models" | "materials" | "datasets"), "import-plans"]) => {
                self.imports.inspect(kind, &req["body"])
            }
            ("POST", [kind @ ("models" | "materials" | "datasets"), "imports"]) => {
                self.imports.confirm(&self.trials(), kind, &req["body"])
            }
            ("GET", ["devices"]) => Ok(page(self.devices(refresh).0)),
            ("GET", ["environment"]) => self.report(refresh),
            ("GET", ["capabilities"]) => Ok(page(
                self.report(refresh)?["capabilities"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            )),
            ("GET", ["models", "speculative-strategies"]) => {
                crate::speculative::catalog(&self.assets)
            }
            ("GET", ["models"]) => Ok(page(self.models(p)?)),
            ("GET", ["models", id]) => self
                .models(p)?
                .into_iter()
                .find(|v| v["id"] == *id)
                .context("当前项目缺少该模型。"),
            ("GET", ["datasets"]) => Ok(page(rows("dataset")?)),
            ("GET", ["datasets", id]) => find("dataset", id),
            ("GET", ["materials"]) => Ok(page(rows("material")?)),
            ("GET", ["materials", id]) => find("material", id),
            ("GET", ["works"]) => Ok(page(
                rows("work")?
                    .into_iter()
                    .map(|v| public(v, &["history", "recipe"])),
            )),
            ("GET", ["works", id]) => Ok(public(find("work", id)?, &["history", "recipe"])),
            ("POST", ["works"]) => {
                let _write = self.library.write.lock().unwrap();
                crate::library::create_work(self, &req["body"])
            }
            (_, ["works", id, action]) => {
                let _write = self.library.write.lock().unwrap();
                crate::library::work(
                    self,
                    id,
                    action,
                    method,
                    &req["body"],
                    &params,
                    text(req, "idempotencyKey"),
                )
            }
            ("POST", ["exports", "prepare"]) => self.library.export(self, true, &req["body"]),
            ("POST", ["exports"]) => self.library.export(self, false, &req["body"]),
            ("POST", ["attempts", id, "converted-models"]) => {
                let _write = self.library.write.lock().unwrap();
                crate::library::converted_model(self, id, p)
            }
            ("POST", ["attempts", id, "reveal-gguf"]) => {
                let row = self.row(id, "attempt", p)?;
                let output = &row["converted_weight"];
                let file = Path::new(text(output, "file"));
                ensure!(
                    row["state"] == "succeeded"
                        && file
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
                        && file.canonicalize()?.parent()
                            == Some(self.trials().join(id).canonicalize()?.as_path())
                        && sha256(file)? == output["sha"],
                    "找不到已验证的转换产物"
                );
                let explorer =
                    PathBuf::from(std::env::var_os("SystemRoot").context("Windows 目录不存在")?)
                        .join("explorer.exe");
                std::process::Command::new(explorer)
                    .arg(format!("/select,{}", file.display()))
                    .spawn()?;
                Ok(json!({}))
            }
            ("DELETE", ["models" | "materials" | "works", id]) => {
                let _write = self.library.write.lock().unwrap();
                let kind = match parts[0] {
                    "works" => "work",
                    "materials" => "material",
                    _ if id.starts_with("hf-") => "model",
                    _ => "local",
                };
                crate::library::remove(self, kind, id, p)
            }
            ("DELETE", ["tasks", id, "record"]) => {
                let p = p.context("请选择当前项目")?;
                if let Some(export) = id.strip_prefix("task-export-") {
                    let eid = format!("export-{export}");
                    self.row(&eid, "export", Some(p))?;
                    fs::remove_file(self.trials().join(format!("{eid}.json")))?
                } else {
                    ensure!(
                        !self.attempts(Some(p), Some(id)).iter().any(|a| (a["executor_type"]=="remote" && (crate::remote::active(a) || a["recovery_required"]==true)) || matches!(
                            text(a, "state"),
                            "running" | "queued" | "cancelling"
                        )),
                        "任务正在执行"
                    )
                }
                Ok(json!({"deleted":true}))
            }
            ("GET", ["exports"]) => Ok(page(rows("export")?)),
            ("GET", ["exports", id]) => find("export", id),
            ("GET", ["workflow-runs"]) => Ok(page(
                rows("workflow")?
                    .into_iter()
                    .map(|v| public(v, &["commands"])),
            )),
            ("GET", ["workflow-runs", id]) => Ok(public(find("workflow", id)?, &["commands"])),
            ("GET", ["workflow-tasks"]) => {
                let mut tasks = vec![];
                for run in rows("workflow")? {
                    for record in run["step_attempts"].as_array().into_iter().flatten() {
                        if record["task"].is_object() {
                            tasks.push(record["task"].clone())
                        }
                    }
                }
                Ok(page(tasks))
            }
            ("GET", ["attempts"]) | ("GET", ["tasks", _, "attempts"]) => {
                let task = if parts.len() == 3 {
                    Some(parts[1])
                } else {
                    param("task_id")
                };
                Ok(page(self.attempts(p, task)))
            }
            ("GET", ["attempts", id]) => self
                .attempt_summaries
                .lock()
                .unwrap()
                .get(*id)
                .filter(|r| p.is_none_or(|p| r["project_id"] == p))
                .cloned()
                .context("当前项目缺少该记录。"),
            ("GET", ["attempts", id, "events"]) => {
                let after = param("after").unwrap_or("0").parse::<u64>()?;
                let row = self.row(id, "attempt", p)?;
                ensure!(row["deleted"] != true, "当前项目缺少该记录。");
                Ok(page(
                    row["events"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|v| v["sequence"].as_u64().unwrap_or(0) > after)
                        .cloned(),
                ))
            }
            ("GET", ["artifacts", id] | ["artifacts", id, "content"]) => {
                for r in self.attempts(p, None) {
                    if let Some(f) = r["artifacts"]
                        .as_array()
                        .and_then(|a| a.iter().find(|v| v["id"] == *id))
                    {
                        ensure!(
                            matches!(
                                text(f, "media_type"),
                                "image/png" | "audio/wav" | "video/mp4"
                            ),
                            "产物格式无效"
                        );
                        let file = Path::new(text(f, "path"));
                        ensure!(sha256(file)? == text(f, "sha256"), "媒体产物摘要已变化。");
                        return Ok(
                            json!({"media_type":f["media_type"],"base64":STANDARD.encode(fs::read(file)?)}),
                        );
                    }
                }
                bail!("媒体产物不存在。")
            }
            ("POST", ["model-downloads", _, "models"]) => {
                let record = self
                    .hub
                    .request(method, &parts, &params, req, &self.runtime)?;
                self.models(p)?
                    .into_iter()
                    .find(|m| m["id"] == record["id"])
                    .context("登记后的模型不可用")
            }
            (_, ["model-downloads", ..]) | (_, ["model-catalog", ..]) => {
                self.hub
                    .request(method, &parts, &params, req, &self.runtime)
            }
            _ => bail!("Rust 服务尚未接入此操作：{method} {}", url.path()),
        }
    }
}

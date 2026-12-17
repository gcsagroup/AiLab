use crate::{
    hub::{digest, now},
    library,
    records::{self, text},
    service::Service,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
const STEPS: [&str; 3] = ["image", "video", "audio"];
fn next_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn note(run: &mut Value, action: &str, mut fields: Value) {
    fields["action"] = action.into();
    fields["created_at"] = now().into();
    fields["revision"] = run["revision"].clone();
    run["history"].as_array_mut().unwrap().push(fields)
}
fn new_task(run: &mut Value, idx: usize) {
    let kind = STEPS[idx];
    let step_id = next_id();
    let parents: Vec<_> = STEPS[..idx]
        .iter()
        .map(|s| run["steps"][s]["accepted"].clone())
        .collect();
    let mut draft = run["steps"][kind]["configuration"].clone();
    draft["kind"] = kind.into();
    draft["operation"] = "generate".into();
    draft["dataset_id"] = Value::Null;
    if kind == "video" {
        draft["input"]["material_id"] = parents[0]["material_id"].clone()
    }
    let id = format!("task-wf-{}-{step_id}", &text(run, "id")[9..]);
    let task = json!({"id":id,"project_id":run["project_id"],"kind":kind,"operation":"generate","name":format!("{} · {}",text(run,"name"),["商品图片","商品视频","中文配音"][idx]),"created_at":now(),"draft_revision":1,"immutable_draft":true,
        "workflow_ref":{"workflow_run_id":run["id"],"step_id":kind,"step_attempt_id":step_id,"upstream_refs":parents},"draft":draft});
    let step = &mut run["steps"][kind];
    step["task_id"] = id.clone().into();
    step["step_attempt_id"] = step_id.clone().into();
    step["input_revision"] = (step["input_revision"].as_u64().unwrap_or(0) + 1).into();
    step["input_digest"] = digest(&json!([draft, parents])).into();
    step["accepted"] = Value::Null;
    step["stale"] = false.into();
    run["step_attempts"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":step_id,"mode":"compute","task":task,"attempt_id":null,"source":null}));
    run["current_step"] = kind.into();
    run["status"] = "active".into();
    run["result_id"] = Value::Null;
    note(
        run,
        "input_created",
        json!({"step_id":kind,"input_revision":run["steps"][kind]["input_revision"],"task_id":id}),
    );
}
fn configuration(s: &Service, p: &str, kind: &str, c: &Value) -> Result<Value> {
    let model = s
        .models(Some(p))?
        .into_iter()
        .find(|m| m["id"] == c["model_id"])
        .context("请选择本项目中的模型")?;
    ensure!(
        (model["modality"] == kind || model["kind"] == kind)
            && model["execution_available"] == true,
        "所选模型与步骤不匹配或缺少执行器"
    );
    if kind == "video" {
        ensure!(
            matches!(text(&model, "pipeline"), "h3-video" | "animatediff-sd15"),
            "请选择能接收首帧的视频模型"
        )
    }
    let mut input = json!({});
    for key in if kind == "image" {
        &["prompt", "negative_prompt"][..]
    } else {
        &["prompt"][..]
    } {
        let v = text(&c["input"], key);
        ensure!(
            v.chars().count() <= if kind == "audio" { 120 } else { 2000 },
            "步骤输入过长"
        );
        input[key] = v.into()
    }
    ensure!(
        !text(&input, "prompt").trim().is_empty() || model["pipeline"] == "animatediff-sd15",
        "请填写步骤的文字内容"
    );
    ensure!(
        kind != "video" || !text(&input, "prompt").starts_with("@素材 "),
        "工作流会自动使用首帧"
    );
    let mut r = c["runtime"].clone();
    if !r.is_object() {
        r = json!({})
    }
    r["engine"] = "ailab-gguf".into();
    if matches!(text(&r, "device_id"), "" | "apple-gpu") {
        r["device_id"] = "cpu".into()
    }
    Ok(json!({"model_id":c["model_id"],"input":input,"runtime":r}))
}
fn artifact(s: &Service, p: &str, kind: &str, aid: &str, fid: &str) -> Result<(Value, Value)> {
    let a = s.row(aid, "attempt", Some(p))?;
    ensure!(
        a["state"] == "succeeded" && a["snapshot"]["kind"] == kind,
        "请选择本项目中已成功生成的结果"
    );
    let mime = match kind {
        "image" => "image/png",
        "audio" => "audio/wav",
        _ => "video/mp4",
    };
    let f = a["artifacts"]
        .as_array()
        .and_then(|l| l.iter().find(|v| v["id"] == fid && v["media_type"] == mime))
        .cloned()
        .context("步骤产物不存在")?;
    ensure!(
        crate::runtime::sha256(std::path::Path::new(text(&f, "path")))? == f["sha256"],
        "作品文件已变化"
    );
    Ok((a, f))
}
fn busy(s: &Service, rec: &Value, p: &str) -> bool {
    rec["attempt_id"]
        .as_str()
        .and_then(|id| s.row(id, "attempt", Some(p)).ok())
        .is_some_and(|v| matches!(text(&v, "state"), "running" | "queued" | "cancelling"))
}
pub fn request(
    s: &Arc<Service>,
    parts: &[&str],
    method: &str,
    p: Option<&str>,
    req: &Value,
) -> Result<Value> {
    let _guard = s.library.write.lock().unwrap();
    let b = &req["body"];
    let key = text(req, "idempotencyKey");
    if method != "GET" {
        ensure!(
            !key.is_empty()
                && key.len() <= 160
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
            "工作流请求编号无效"
        )
    }
    if parts == ["workflow-runs"] && method == "POST" {
        let p = text(b, "project_id");
        let name = text(b, "name").trim();
        ensure!(
            p.starts_with("project-")
                && b["definition_version"] == "product-story-v1"
                && !name.is_empty()
                && name.chars().count() <= 120,
            "工作流名称或项目无效"
        );
        let id = format!("workflow-{}", &digest(&json!([p, key]))[..32]);
        if s.trials().join(format!("{id}.json")).exists() {
            let run = s.row(&id, "workflow", Some(p))?;
            ensure!(
                run["commands"][key] == digest(b),
                "工作流创建请求与原记录不同"
            );
            return Ok(records::public(run, &["commands"]));
        }
        let mut steps = json!({});
        for kind in STEPS {
            steps[kind] = json!({"configuration":configuration(s,p,kind,&b["steps"][kind])?,"input_revision":0,"input_digest":null,"task_id":null,"step_attempt_id":null,"accepted":null,"stale":false})
        }
        let mut run = json!({"id":id,"name":name,"project_id":p,"definition_version":b["definition_version"],"steps":steps,"step_attempts":[],"history":[],"revision":1,"created_at":now(),"commands":{}});
        run["commands"][key] = digest(b).into();
        new_task(&mut run, 0);
        s.save_row(&run)?;
        return Ok(records::public(run, &["commands"]));
    }
    let id = parts.get(1).context("工作流编号缺失")?;
    let task = parts[0] == "tasks";
    let wid = if task {
        format!(
            "workflow-{}",
            id.strip_prefix("task-wf-")
                .and_then(|s| s.split_once('-'))
                .context("工作流任务编号无效")?
                .0
        )
    } else {
        id.to_string()
    };
    let mut run = s.row(&wid, "workflow", p)?;
    let project = text(&run, "project_id").to_owned();
    if task {
        let at = run["step_attempts"]
            .as_array()
            .unwrap()
            .iter()
            .position(|v| v["task"]["id"] == *id)
            .context("工作流任务不存在")?;
        let t = run["step_attempts"][at]["task"].clone();
        let attempts = s.attempts(Some(&project), Some(id));
        if method == "GET" {
            if parts.get(2) == Some(&"attempts") {
                return Ok(records::page(attempts));
            }
            let mut t = t;
            t["latest_attempt"] = attempts.first().cloned().unwrap_or_default();
            t["attempts"] = json!(attempts);
            return Ok(t);
        }
        let kind = text(&t, "kind");
        ensure!(
            run["current_step"] == kind
                && run["steps"][kind]["step_attempt_id"] == run["step_attempts"][at]["id"],
            "只能运行当前版本的步骤"
        );
        if parts.get(2) == Some(&"preflight") {
            return Ok(s.tasks.preflight(s, &t));
        }
        ensure!(
            method == "POST" && parts.get(2) == Some(&"attempts"),
            "工作流任务操作无效"
        );
        let attempt = if let Some(a) = attempts.first() {
            ensure!(a["idempotency_key"] == key, "此步骤已提交");
            a.clone()
        } else {
            let mut request = req.clone();
            request["task"] = t.clone();
            s.tasks.submit(s, &request)?
        };
        if run["step_attempts"][at]["attempt_id"].is_null() {
            run["step_attempts"][at]["attempt_id"] = attempt["id"].clone();
            run["revision"] = (run["revision"].as_u64().unwrap() + 1).into();
            note(
                &mut run,
                "submitted",
                json!({"step_id":kind,"attempt_id":attempt["id"]}),
            );
            s.save_row(&run)?
        }
        return Ok(attempt);
    }
    let fingerprint = digest(&json!([method, format!("/{}", parts.join("/")), b]));
    if let Some(old) = run["commands"].get(key) {
        ensure!(old == &fingerprint, "重试内容与原操作不符");
        return Ok(records::public(run, &["commands"]));
    }
    ensure!(
        run["revision"] == b["expected_revision"],
        "工作流版本已更新"
    );
    run["revision"] = (run["revision"].as_u64().context("工作流版本无效")? + 1).into();
    match (method, &parts[2..]) {
        ("PATCH", ["steps", kind, "input"]) => {
            let idx = STEPS.iter().position(|s| s == kind).context("步骤无效")?;
            let step = &run["steps"][kind];
            ensure!(
                step["stale"] != true && step["input_revision"].as_u64().unwrap_or(0) > 0,
                "请先完成上游步骤"
            );
            for name in &STEPS[idx..] {
                let step = &run["steps"][name];
                if let Some(rec) = run["step_attempts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["id"] == step["step_attempt_id"])
                {
                    ensure!(!busy(s, rec, &project), "请先停止活动步骤")
                }
                if name != kind && step["input_revision"].as_u64().unwrap_or(0) > 0 {
                    run["steps"][name]["stale"] = true.into();
                    run["steps"][name]["accepted"] = Value::Null;
                    note(&mut run, "invalidated", json!({"step_id":name}))
                }
            }
            run["steps"][kind]["configuration"] =
                configuration(s, &project, kind, &b["configuration"])?;
            new_task(&mut run, idx);
        }
        ("POST", ["reuse-output"]) | ("POST", ["advance"]) => {
            let kind = text(&run, "current_step").to_owned();
            let idx = STEPS
                .iter()
                .position(|s| *s == kind)
                .context("步骤尚未创建")?;
            let step = run["steps"][&kind].clone();
            let rec = run["step_attempts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["id"] == step["step_attempt_id"])
                .cloned()
                .context("步骤记录缺失")?;
            ensure!(
                b["input_revision"] == step["input_revision"],
                "步骤输入已变化"
            );
            if parts[2] == "reuse-output" {
                ensure!(
                    b["step_id"] == kind && !busy(s, &rec, &project),
                    "此步骤正在运行或无法复用"
                );
                let (a, f) = artifact(
                    s,
                    &project,
                    &kind,
                    text(b, "source_attempt_id"),
                    text(b, "artifact_id"),
                )?;
                let id = next_id();
                let current = if rec["task"]["draft"].is_object() {
                    &rec["task"]["draft"]
                } else {
                    &rec["source"]["differences"]["current"]
                };
                let reused = json!({"id":id,"mode":"reused","attempt_id":null,"source":{"attempt_id":a["id"],"artifact_id":f["id"],"selected_at":now(),"differences":{"original":a["snapshot"],"current":current}}});
                run["step_attempts"].as_array_mut().unwrap().push(reused);
                run["steps"][&kind]["step_attempt_id"] = id.into();
                run["steps"][&kind]["task_id"] = Value::Null;
                note(
                    &mut run,
                    "reused",
                    json!({"step_id":kind,"artifact_id":f["id"]}),
                );
            } else {
                ensure!(
                    rec["id"] == b["step_attempt_id"]
                        && b["artifact_ids"].as_array().is_some_and(|v| v.len() == 1),
                    "步骤或所选产物不符"
                );
                let fid = b["artifact_ids"][0].as_str().context("产物编号缺失")?;
                let aid = rec["source"]["attempt_id"]
                    .as_str()
                    .or_else(|| rec["attempt_id"].as_str())
                    .context("步骤尚未提交")?;
                ensure!(
                    rec["source"].is_null() || rec["source"]["artifact_id"] == fid,
                    "复用作品不符"
                );
                let (a, f) = artifact(s, &project, &kind, aid, fid)?;
                let work = library::create_work(
                    s,
                    &json!({"project_id":project,"attempt_id":aid,"artifact_id":fid}),
                )?;
                let mut accepted = json!({"step_id":kind,"step_attempt_id":rec["id"],"input_revision":step["input_revision"],"attempt_id":a["id"],"artifact_id":fid,"artifact_sha256":f["sha256"],"work_id":work["id"],"mode":rec["mode"],"computed":rec["mode"]=="compute"});
                if idx == 0 {
                    accepted["material_id"] = library::image_material(
                        s,
                        &work,
                        &f,
                        &format!("{} · 首帧", text(&run, "name")),
                    )?["id"]
                        .clone()
                }
                run["steps"][&kind]["accepted"] = accepted;
                note(
                    &mut run,
                    "accepted",
                    json!({"step_id":kind,"artifact_id":fid}),
                );
                if idx < 2 {
                    new_task(&mut run, idx + 1)
                } else {
                    run["status"] = "ready_to_save".into();
                    run["current_step"] = Value::Null
                }
            }
        }
        ("POST", ["save"]) => {
            ensure!(run["status"] == "ready_to_save", "请先接受三个步骤的结果");
            for kind in STEPS {
                let acc = &run["steps"][kind]["accepted"];
                artifact(
                    s,
                    &project,
                    kind,
                    text(acc, "attempt_id"),
                    text(acc, "artifact_id"),
                )?;
            }
            run["status"] = "saved".into();
            run["result_id"] = format!("result-{}", next_id()).into();
            note(&mut run, "saved", json!({}));
        }
        _ => bail!("工作流操作无效"),
    }
    run["commands"][key] = fingerprint.into();
    s.save_row(&run)?;
    Ok(records::public(run, &["commands"]))
}

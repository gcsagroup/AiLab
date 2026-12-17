use super::*;
use std::{
    thread,
    time::{Duration, Instant},
};

#[test]
fn image_batch_settings() -> Result<()> {
    assert_eq!(image_size::batch_count(&json!({}))?, 1);
    for n in [1, 2, 100] {
        let mut cfg = json!({"image_count": n});
        image_size::prepare(&mut cfg)?;
        assert_eq!(cfg["image_count"], n);
    }
    for n in [
        json!(0),
        json!(-1),
        json!(101),
        json!(2.5),
        json!("3"),
        Value::Null,
    ] {
        assert!(image_size::batch_count(&json!({"image_count":n})).is_err());
    }
    assert_eq!(image_size::batch_seed(42, 0), 42);
    assert_eq!(image_size::batch_seed(42, 1), 43);
    assert_eq!(image_size::batch_seed(u32::MAX, 1), 0);
    Ok(())
}

#[test]
fn image_trial_dimensions() -> Result<()> {
    for (mut cfg, output, sampling) in [
        (json!({}), (1024, 1024), (1024, 1024)),
        (json!({"size":512}), (512, 512), (512, 512)),
        (json!({"width":1024,"height":576}), (1024, 576), (1024, 576)),
        (json!({"width":1024,"height":683}), (1024, 683), (1024, 704)),
        (json!({"width":1024,"height":439}), (1024, 439), (1024, 448)),
        (
            json!({"size":512,"width":701,"height":999}),
            (701, 999),
            (704, 1024),
        ),
    ] {
        image_size::prepare(&mut cfg)?;
        assert_eq!(cfg["width"], output.0);
        assert_eq!(cfg["height"], output.1);
        assert!(cfg.get("size").is_none());
        assert_eq!(image_size::sampling(&cfg)?, sampling);
    }
    for mut cfg in [
        json!({"width":0,"height":16}),
        json!({"width":1024}),
        json!({"width":512,"height":4097}),
        json!({"width":512.5,"height":512}),
        json!({"width":"720","height":576}),
    ] {
        assert!(image_size::prepare(&mut cfg).is_err());
    }
    Ok(())
}

#[test]
fn existing_history_and_live_updates() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let dir = profile.path().join("official-models/trials");
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../app");
    let first = "attempt-00000000000000000000000000000001";
    let second = "attempt-00000000000000000000000000000002";
    let record = |id, project, state| json!({"id":id,"project_id":project,"task_id":"task-one","state":state,"created_at":"2026-12-01","events":[{"sequence":1}],"output_text":"已有结果"});
    profile::save(
        &dir.join(format!("{first}.json")),
        &record(first, "project-a", "succeeded"),
    )?;
    profile::save(
        &dir.join(format!("{second}.json")),
        &record(second, "project-b", "running"),
    )?;
    let service = Arc::new(Service::new(
        profile.path().to_owned(),
        assets.clone(),
        None,
    )?);
    let get = |path: String| service.request(&json!({"method":"GET","path":path}));
    let stored = fs::read(dir.join(format!("{first}.json")))?;
    let rows = get("/tasks/task-one/attempts?project_id=project-a".into())?;
    assert_eq!(rows["items"].as_array().unwrap().len(), 1);
    assert_eq!(rows["items"][0]["id"], first);
    assert!(rows["items"][0].get("events").is_none());
    assert_eq!(
        get(format!("/attempts/{second}?project_id=project-b"))?["state"],
        "cancelled"
    );
    assert!(get(format!("/attempts/{first}?project_id=project-b")).is_err());
    let events = get(format!(
        "/attempts/{first}/events?project_id=project-a&after=0"
    ))?;
    assert_eq!(events["items"][0]["sequence"], 1);
    assert_eq!(fs::read(dir.join(format!("{first}.json")))?, stored);
    let mut updated = service.row(first, "attempt", Some("project-a"))?;
    updated["output_text"] = "更新".into();
    service.save_row(&updated)?;
    assert_eq!(
        get("/attempts?project_id=project-a".into())?["items"][0]["output_text"],
        "更新"
    );
    drop(service);
    let restarted = Service::new(profile.path().to_owned(), assets, None)?;
    assert_eq!(
        restarted.attempts(Some("project-a"), Some("task-one"))[0]["output_text"],
        "更新"
    );
    assert_eq!(
        restarted.row(first, "attempt", None)?["events"],
        updated["events"]
    );
    Ok(())
}

#[test]
fn windows_member_names() {
    for name in [
        "../test",
        "foo\\weight",
        "COM3.gguf",
        "repo/.git/config",
        "a:/data",
        "name.",
    ] {
        assert!(records::safe_path(name).is_err())
    }
    assert!(records::safe_path("folder/权重-00001-of-00002.gguf").is_ok());
}

#[test]
fn sefi_layout_spans_shards() -> Result<()> {
    use std::io::Write;
    let dir = tempfile::tempdir()?;
    let mut shards = vec![];
    for (i, key) in ["to_q", "to_k", "to_v"].iter().enumerate() {
        let name = dir.path().join(format!("{key}.safetensors"));
        let mut f = fs::File::create(&name)?;
        let mut h = json!({});
        h[format!("backbone.transformer_blocks.0.attn.{key}.weight")] =
            json!({"dtype":"I8","shape":[1,2],"data_offsets":[0,2]});
        if i == 2 {
            h["norm_out.linear.bias"] = json!({"dtype":"I8","shape":[2],"data_offsets":[2,4]});
        }
        sefi::header(&mut f, &h)?;
        f.write_all(&[2 * i as u8, 2 * i as u8 + 1])?;
        if i == 2 {
            f.write_all(&[6, 7])?
        }
        shards.push(name);
    }
    let out = dir.path().join("merged.safetensors");
    sefi::rewrite(
        &shards,
        &out,
        false,
        &std::sync::atomic::AtomicBool::new(false),
    )?;
    let b = fs::read(out)?;
    let end = 8 + u64::from_le_bytes(b[..8].try_into()?) as usize;
    let h: Value = serde_json::from_slice(&b[8..end])?;
    assert_eq!(
        h["double_blocks.0.img_attn.qkv.weight"]["shape"],
        json!([3, 2])
    );
    assert_eq!(&b[end..], &[0, 1, 2, 3, 4, 5, 7, 6]);
    Ok(())
}

#[test]
#[ignore = "requires a previously downloaded Qwen model and its installed Windows CPU runtime"]
fn cached_cpu_trial() -> Result<()> {
    let fixture = PathBuf::from(std::env::var("AILAB_TEST_PROFILE")?).join("official-models");
    let dir = tempfile::tempdir()?;
    let local = dir.path().join("official-models");
    fs::create_dir_all(local.join("downloads"))?;
    let j = records::list(&fixture.join("downloads"), "download", None)?
        .into_iter()
        .find(|v| v["repoId"] == "Qwen/Qwen2.5-0.5B-Instruct-GGUF" && v["registeredAt"].is_string())
        .context("缺少缓存的测试权重")?;
    profile::save(
        &local
            .join("downloads")
            .join(format!("{}.json", records::text(&j, "id"))),
        &j,
    )?;
    let id = records::text(&j, "modelId");
    for f in j["files"].as_array().unwrap() {
        let name = records::safe_path(records::text(f, "path"))?;
        let rel = Path::new("models").join(id).join(name);
        let target = local.join(&rel);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::hard_link(fixture.join(rel), target)?;
    }
    let s = Arc::new(Service::new(
        dir.path().to_owned(),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../app"),
        None,
    )?);
    let task = json!({"id":"task-native-test","project_id":j["projectId"],"kind":"text","operation":"generate","draft_revision":1,"draft":{
        "kind":"text","operation":"generate","model_id":id,"input":{"prompt":"Say hello."},"runtime":{"engine":"ailab-gguf","device_id":"cpu","cpu_threads":2,"max_tokens":8,"context_limit":512,"seed":0,"temperature":0,"top_p":1}}});
    let check = s.request(
        &json!({"method":"POST","path":"/tasks/task-native-test/preflight","task":task}),
    )?;
    anyhow::ensure!(check["can_submit"] == true, "{}", check["blocking"]);
    let submit = json!({"method":"POST","path":"/tasks/task-native-test/attempts","task":task,"idempotencyKey":"native-test","body":{"preflight_id":check["id"],"expected_revision":1}});
    let run = s.request(&submit)?;
    assert_eq!(s.request(&submit)?["id"], run["id"]);
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        let row = s.row(
            records::text(&run, "id"),
            "attempt",
            j["projectId"].as_str(),
        )?;
        match records::text(&row, "state") {
            "failed" | "cancelled" => anyhow::bail!("运行失败：{}", row["error"]),
            "succeeded" => {
                assert!(!records::text(&row, "output_text").trim().is_empty());
                assert!(row["artifacts"][0]["sha256"].is_string());
                break;
            }
            _ => (),
        }
        anyhow::ensure!(Instant::now() < deadline, "CPU 推理验收超时");
        thread::sleep(Duration::from_millis(200))
    }
    let mut structured = task;
    structured["id"] = "task-json-test".into();
    structured["draft"]["input"]["prompt"] =
        "Return the capital of France in a JSON object. Use the key city.".into();
    structured["draft"]["runtime"]["structured_output"] = true.into();
    structured["draft"]["runtime"]["output_template"] = r#"{"city":""}"#.into();
    structured["draft"]["runtime"]["max_tokens"] = 64.into();
    structured["draft"]["runtime"]["prefix_cache"] = true.into();
    structured["draft"]["runtime"]["speculative_mode"] = "auto".into();
    for revision in 1..=2 {
        structured["draft_revision"] = revision.into();
        let check = s.request(
            &json!({"method":"POST","path":"/tasks/task-json-test/preflight","task":structured}),
        )?;
        anyhow::ensure!(check["can_submit"] == true, "{}", check["blocking"]);
        let run=s.request(&json!({"method":"POST","path":"/tasks/task-json-test/attempts","task":structured,"body":{"preflight_id":check["id"],"expected_revision":revision},"idempotencyKey":format!("structured-test-{revision}")}))?;
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let row = s.row(
                records::text(&run, "id"),
                "attempt",
                j["projectId"].as_str(),
            )?;
            if row["state"] == "succeeded" {
                assert!(
                    serde_json::from_str::<Value>(records::text(&row, "output_text"))?["city"]
                        .is_string()
                );
                if revision == 2 {
                    anyhow::ensure!(
                        row["performance"]["cached_prompt_tokens"]
                            .as_u64()
                            .unwrap_or(0)
                            > 0,
                        "第二次运行未记录缓存命中：{}",
                        row["performance"]
                    );
                }
                break;
            }
            if row["state"] == "failed" || Instant::now() > deadline {
                s.tasks.cancel(&s, records::text(&run, "id"), None)?;
                anyhow::bail!("结构化推理未完成：{}", row["error"])
            }
            thread::sleep(Duration::from_millis(150));
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a small Safetensors fixture and the installed Windows quantizer"]
fn convert_and_quantize() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let s = Arc::new(Service::new(
        dir.path().to_owned(),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../app"),
        None,
    )?);
    let project = "project-format-test";
    let source = PathBuf::from(std::env::var("AILAB_TEST_SAFETENSORS")?);
    let inspect = |path: &Path, operation: &str| {
        s.request(&json!({"method":"POST","path":"/models/import-plans","body":{"project_id":project,"path":path,"source_for":operation}}))
    };
    assert!(inspect(&source, "quantize").is_err());
    let form = inspect(&source, "convert")?;
    assert_eq!(
        form["execution_boundary"]["scope_semantics"],
        "loader_policy_not_os_permissions"
    );
    let mut model=s.request(&json!({"method":"POST","path":"/models/imports","body":{"project_id":project,"plan_id":form["id"],"manifest_digest":form["manifest_digest"]}}))?;
    for (endpoint, target) in [("format-conversions", "F16"), ("conversions", "Q4_0")] {
        let task=s.request(&json!({"method":"POST","path":format!("/{endpoint}"),"idempotencyKey":target,"body":{"project_id":project,"model_id":model["id"],"target_format":target}}))?;
        let base = format!("/tasks/{}", records::text(&task, "id"));
        let check =
            s.request(&json!({"method":"POST","path":format!("{base}/preflight"),"task":task}))?;
        anyhow::ensure!(check["can_submit"] == true, "{}", check["blocking"]);
        let run=s.request(&json!({"method":"POST","path":format!("{base}/attempts"),"task":task,"idempotencyKey":target,"body":{"preflight_id":check["id"],"expected_revision":task["draft_revision"]}}))?;
        let deadline = Instant::now() + Duration::from_secs(300);
        let id = records::text(&run, "id");
        loop {
            let row = s.row(id, "attempt", Some(project))?;
            if row["state"] == "succeeded" {
                break;
            }
            if Instant::now() >= deadline {
                s.tasks.cancel(&s, id, Some(project))?;
                anyhow::bail!("{target} 超时")
            }
            anyhow::ensure!(row["state"] != "failed", "{}: {}", target, row["error"]);
            thread::sleep(Duration::from_millis(150));
        }
        model=s.request(&json!({"method":"POST","path":format!("/attempts/{id}/converted-models?project_id={project}")}))?;
        assert_eq!(model["gguf_precision"], target);
        assert_eq!(
            model["manifest_digest"],
            runtime::sha256(Path::new(records::text(&model, "path")))?
        );
        let file = Path::new(records::text(&model, "path"));
        assert!(inspect(file, "convert").is_err());
        if target == "F16" {
            let input = inspect(file, "quantize")?;
            model=s.request(&json!({"method":"POST","path":"/models/imports","body":{"project_id":project,"plan_id":input["id"],"manifest_digest":input["manifest_digest"]}}))?;
            assert_eq!(model["gguf_quantizable"], true);
        } else {
            assert!(inspect(file, "quantize").is_err());
        }
    }
    Ok(())
}

#[test]
#[ignore = "reads an existing Chromium profile through a temporary LevelDB snapshot"]
fn reads_previous_drafts() -> Result<()> {
    let data = profile::legacy_storage(Path::new(&std::env::var("AILAB_TEST_PROFILE")?))?;
    let original = data["gcsa-ailab-windows-ui-v1"]
        .as_str()
        .context("未读取到旧版草稿")?;
    assert!(serde_json::from_str::<Value>(original)?["tasks"].is_array());
    Ok(())
}

#[test]
#[ignore = "downloads one small published configuration file from Hugging Face"]
fn official_download() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let s = Arc::new(Service::new(
        dir.path().to_owned(),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../app"),
        None,
    )?);
    let catalog=s.request(&json!({"method":"GET","path":"/model-catalog?repo=openai-community/gpt2&format=file&filename=config.json"}))?;
    let id = &catalog["items"][0]["id"];
    let submit = json!({"method":"POST","path":"/model-downloads","idempotencyKey":"download-test","body":{"project_id":"project-test","catalog_id":id,"manifest_digest":id}});
    let job = s.request(&submit)?;
    let id = records::text(&job, "id");
    let deadline = Instant::now() + Duration::from_secs(100);
    loop {
        let j=s.request(&json!({"method":"GET","path":format!("/model-downloads/{id}?project_id=project-test")}))?;
        if j["state"] == "completed" {
            break;
        }
        anyhow::ensure!(
            j["state"] != "failed" && Instant::now() < deadline,
            "{}",
            j["error"]
        );
        thread::sleep(Duration::from_millis(150));
    }
    let model=s.request(&json!({"method":"POST","path":format!("/model-downloads/{id}/models?project_id=project-test")}))?;
    let bytes = fs::read(
        s.model_dir()
            .join(records::text(&model, "id"))
            .join("config.json"),
    )?;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)?["model_type"],
        "gpt2"
    );
    Ok(())
}

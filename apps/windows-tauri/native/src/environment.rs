use crate::{process::probe, records::text};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    io::{Read, Seek, Write},
    path::Path,
    thread,
};

fn processors() -> usize {
    thread::available_parallelism().map_or(1, usize::from)
}
fn workers(root: &Path, cuda: bool, cpu: bool) -> Result<Vec<Value>> {
    let input = json!({"action":"devices","cpu_only":cpu}).to_string();
    let exe = if cuda {
        "text/cuda/ailab-gguf.exe"
    } else {
        "text/ailab-gguf.exe"
    };
    let out = probe(&root.join(exe), &[], Some(&input))?;
    let items = out
        .lines()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|v| v["type"] == "devices")
        .and_then(|v| v["items"].as_array().cloned())
        .context("GGML 执行器未返回设备")?;
    ensure!(items.iter().any(|v| v["id"] == "cpu"), "执行器未返回 CPU");
    Ok(items)
}
pub type Inventory = (Vec<Value>, Vec<Value>, bool);
pub fn inventory(root: &Path) -> Inventory {
    let first = workers(root, false, false);
    let fallback = first.is_err();
    let mut devices = first
        .or_else(|_| workers(root, false, true))
        .unwrap_or_default();
    let mut checks = vec![];
    for (engine, label, exe) in [
        ("text", "llama.cpp", "text/cuda/ailab-gguf.exe"),
        (
            "diffusion",
            "stable-diffusion.cpp",
            "diffusion/cuda/sd-cli.exe",
        ),
        ("audio", "audio.cpp", "audio/cuda/audiocpp_cli.exe"),
    ] {
        let id = format!("{engine}Cuda");
        let label = format!("{label} · CUDA 环境");
        if !root.join(exe).is_file() {
            checks.push(json!({"id":id,"label":label,"status":"optional","detail":"尚未配置此引擎的 CUDA 加速。"}));
            continue;
        }
        let rows = (|| -> Result<Vec<Value>> {
            if engine == "text" {
                return Ok(workers(root, true, false)?
                    .into_iter()
                    .filter(|v| text(v, "id").starts_with("CUDA"))
                    .collect());
            }
            if engine == "diffusion" {
                let out = probe(&root.join(exe), &["--list-devices"], None)?;
                return Ok(out
                    .lines()
                    .filter_map(|l| l.split_once('\t'))
                    .filter(|(k, _)| k.starts_with("CUDA"))
                    .map(|(k, n)| json!({"id":k,"name":n,"backend":k}))
                    .collect());
            }
            let out = probe(&root.join(exe), &["--list-devices", "--json"], None)?;
            let list = out
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find_map(|v| v["devices"].as_array().cloned())
                .context("音频设备响应无效")?;
            Ok(list
                .into_iter()
                .filter(|v| v["backend"] == "cuda")
                .map(|v| json!({"id":v["name"],"name":v["description"],"backend":v["name"]}))
                .collect())
        })();
        match rows {
            Ok(rows) => {
                let names = rows
                    .iter()
                    .map(|v| text(v, "name"))
                    .collect::<Vec<_>>()
                    .join("，");
                for mut row in rows {
                    let existing = devices.iter_mut().find(|d| d["id"] == row["id"]);
                    if let Some(d) = existing {
                        if !d["cuda_engines"].is_array() {
                            d["cuda_engines"] = json!([])
                        }
                        d["cuda_engines"]
                            .as_array_mut()
                            .unwrap()
                            .push(engine.into())
                    } else {
                        row["cuda_engines"] = json!([engine]);
                        devices.push(row)
                    }
                }
                checks.push(json!({"id":id,"label":label,"status":"ready","detail":if names.is_empty(){"执行器已响应，未检测到可用 CUDA 显卡。"}else{&names}}))
            }
            Err(e) => {
                checks.push(json!({"id":id,"label":label,"status":"failed","detail":e.to_string()}))
            }
        }
    }
    for d in &mut devices {
        if d["id"] == "cpu" {
            d["logical_processors"] = processors().into()
        }
        d["name"] = format!("{} · {}", text(d, "name").trim(), text(d, "backend")).into();
        d["status"] = "ready".into();
        d["engine"] = "AiLab GGUF".into();
    }
    (devices, checks, fallback)
}
pub fn report(root: &Path, storage: &Path, inventory: Inventory) -> Result<Value> {
    let (devices, mut checks, fallback) = inventory;
    checks.push(json!({"id":"devices","label":"GGML 设备枚举","status":if devices.is_empty(){"failed"}else if fallback{"partial"}else{"ready"},"detail":format!("执行器返回 {} 个可选设备。",devices.len())}));
    let version = &["--version"][..];
    let tests: Vec<(&str, &str, &str, &[&str], Option<&str>, &str)> = vec![
        (
            "server",
            "llama.cpp 多模态服务",
            "text/llama-server.exe",
            version,
            None,
            "version:",
        ),
        (
            "diffusion",
            "AiLab 图像与视频执行器",
            "diffusion/ailab-image.exe",
            &[],
            Some(r#"{"action":"probe"}"#),
            "diffusion_ready",
        ),
        (
            "sd",
            "stable-diffusion.cpp",
            "diffusion/sd-cli.exe",
            version,
            None,
            "stable-diffusion.cpp version",
        ),
        (
            "sdControl",
            "stable-diffusion.cpp 扩展配方",
            "diffusion/0d71f96/sd-cli.exe",
            version,
            None,
            "stable-diffusion.cpp version",
        ),
        (
            "audio",
            "audio.cpp",
            "audio/audiocpp_cli.exe",
            version,
            None,
            "audio.cpp",
        ),
        (
            "audioF5",
            "audio.cpp F5 配方",
            "audio/f5/audiocpp_cli.exe",
            version,
            None,
            "audio.cpp",
        ),
        (
            "audio96",
            "audio.cpp 0.9.6 配方",
            "audio/v0.9.6/audiocpp_cli.exe",
            version,
            None,
            "audio.cpp",
        ),
        (
            "videoEncode",
            "FFmpeg 视频编码",
            "diffusion/ffmpeg.exe",
            &[
                "-v",
                "error",
                "-nostats",
                "-progress",
                "pipe:1",
                "-f",
                "lavfi",
                "-i",
                "color=s=16x16:r=1",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-f",
                "null",
                "-",
            ],
            None,
            "frame=1",
        ),
        (
            "audioConvert",
            "FFmpeg 音频转换",
            "diffusion/ffmpeg.exe",
            &[
                "-v",
                "error",
                "-nostats",
                "-progress",
                "pipe:1",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-t",
                "0.05",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-c:a",
                "pcm_s16le",
                "-f",
                "null",
                "-",
            ],
            None,
            "progress=end",
        ),
        (
            "custom",
            "扩展语言架构执行器",
            "text/plm-worker.exe",
            &[],
            Some(r#"{"action":"devices","cpu_only":true}"#),
            "\"cpu\"",
        ),
    ];
    thread::scope(|scope| {
        let handles: Vec<_> = tests
            .into_iter()
            .map(|(id, label, exe, args, input, needle)| {
                scope.spawn(move || {
                    let result = probe(&root.join(exe), args, input).and_then(|out| {
                        let line = out
                            .lines()
                            .find(|l| l.to_ascii_lowercase().contains(needle))
                            .context("执行器没有返回预期结果")?;
                        Ok(line.chars().take(160).collect::<String>())
                    });
                    match result {
                        Ok(s) => json!({"id":id,"label":label,"status":"ready","detail":s}),
                        Err(e) => {
                            json!({"id":id,"label":label,"status":"failed","detail":e.to_string()})
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            checks.push(h.join().expect("engine probe"))
        }
    });
    let storage_check = (|| -> Result<u64> {
        std::fs::create_dir_all(storage)?;
        let mut f = tempfile::tempfile_in(storage)?;
        f.write_all(b"AiLab")?;
        f.rewind()?;
        let mut b = [0; 5];
        f.read_exact(&mut b)?;
        ensure!(&b == b"AiLab", "模型目录读写检查失败");
        Ok(fs2::available_space(storage)?)
    })();
    checks.push(match storage_check{Ok(space)=>json!({"id":"storage","label":"模型存储","status":"ready","detail":"模型目录已通过临时文件读写检查。","free_bytes":space}),Err(e)=>json!({"id":"storage","label":"模型存储","status":"failed","detail":e.to_string()})});
    let mut capabilities = vec![];
    for (kind, alternatives) in [
        (
            "text",
            vec![
                vec!["devices"],
                vec!["devices", "server"],
                vec!["devices", "custom"],
            ],
        ),
        (
            "image",
            vec![
                vec!["devices", "diffusion"],
                vec!["devices", "sd"],
                vec!["devices", "sdControl"],
            ],
        ),
        (
            "video",
            vec![
                vec!["devices", "diffusion", "videoEncode"],
                vec!["devices", "sd", "videoEncode"],
                vec!["devices", "sdControl", "videoEncode"],
            ],
        ),
        (
            "audio",
            vec![
                vec!["devices"],
                vec!["devices", "server"],
                vec!["devices", "audio"],
                vec!["devices", "audio", "audioConvert"],
                vec!["devices", "audioF5", "audioConvert"],
                vec!["devices", "audio96", "audioConvert"],
                vec!["devices", "server", "audioConvert"],
            ],
        ),
    ] {
        let status = |id: &str| {
            checks
                .iter()
                .find(|v| v["id"] == id)
                .map(|v| text(v, "status"))
                .unwrap_or("failed")
        };
        let enabled = alternatives
            .iter()
            .any(|r| r.iter().all(|id| status(id) != "failed"));
        let partial = alternatives
            .iter()
            .flatten()
            .any(|id| status(id) != "ready");
        let reasons = checks
            .iter()
            .filter(|c| {
                c["status"] != "ready" && alternatives.iter().flatten().any(|id| c["id"] == *id)
            })
            .map(|c| format!("{} · {}", text(c, "label"), text(c, "detail")))
            .collect::<Vec<_>>()
            .join("；");
        capabilities.push(json!({"kind":kind,"operation":"generate","supported":enabled,"status":if !enabled{"not_prepared"}else if partial{"partial"}else{"ready"},"reason":if reasons.is_empty(){"基础运行环境已响应。"}else{&reasons}}));
        capabilities.push(json!({"kind":kind,"operation":"train","supported":false,"status":"not_prepared","reason":"Windows 本机训练执行器尚未接入。"}));
    }
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut memory: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    memory.dwLength = std::mem::size_of_val(&memory) as u32;
    unsafe { GlobalMemoryStatusEx(&mut memory) };
    Ok(
        json!({"id":uuid::Uuid::new_v4().to_string(),"checked_at":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"app_version":env!("CARGO_PKG_VERSION"),
        "system":{"os":"Windows","release":std::env::consts::OS,"arch":"x64","cpu":std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default(),"logical_processors":processors(),"ram_bytes":memory.ullTotalPhys,"free_ram_bytes":memory.ullAvailPhys},
        "devices":devices,"checks":checks,"capabilities":capabilities}),
    )
}

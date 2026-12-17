use crate::{
    hub::file_url,
    process, profile,
    records::text,
    runtime::{sha256, Runtime},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, LazyLock},
};

static CATALOG: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../app/hf/h3-components.json"))
        .expect("embedded component catalog")
});

pub fn sources(repo: &str, file: &str) -> Result<Vec<Value>> {
    let lower = file.to_lowercase();
    if !lower.ends_with(".gguf") {
        return Ok(vec![]);
    }
    let roles: &[&str] = match repo.to_lowercase().as_str() {
        "justeleo/anima2-gguf" if lower.starts_with("anima-preview2_") => {
            &["anima_encoder", "anima_vae"]
        }
        "realrebelai/iris-3b_ggufs" if lower.starts_with("iris-3b-") => &["iris_encoder"],
        "samuelchristlie/wan2.1-t2v-1.3b-gguf" if lower.starts_with("wan2.1-t2v-1.3b-") => {
            &["umt5", "wan_vae"]
        }
        "unsloth/minimax-h3-image-gguf" if lower.starts_with("minimax_h3_image_pruned") => {
            &["encoder", "image_vae"]
        }
        "leejet/minimax-h3-gguf" if lower.starts_with("minimax_h3_fl2va") => {
            &["encoder", "video_vae", "audio_vae"]
        }
        _ => &[],
    };
    roles.iter().map(|role|{
        let c=&CATALOG[role];let member=text(c,"file");let ext=member.rsplit_once('.').context("组件扩展名缺失")?.1;
        Ok(json!({"role":role,"path":format!("components/{role}.{ext}"),"sha256":c["sha256"],"size":c["size"],"url":file_url(text(c,"repo"),text(c,"revision"),member)?.as_str()}))
    }).collect()
}
pub fn derived(root: &Path, role: &str, quant: Option<&str>) -> Result<PathBuf> {
    let c = CATALOG.get(role).context("未知组件")?;
    let precision = quant.or(c["quant"].as_str()).context("组件精度缺失")?;
    ensure!(
        c["quant"] == precision || role == "encoder" && precision == "q4_0",
        "组件精度无效"
    );
    Ok(root
        .join("derived-gguf")
        .join(format!("sd-532d2c1-{precision}-{}", text(c, "sha256")))
        .join(format!("{role}.gguf")))
}
pub fn prepare(root: &Path, job: &mut Value, runtime: &Runtime) -> Result<()> {
    let members = sources(text(job, "repoId"), text(job, "filename"))?;
    for member in members {
        let role = text(&member, "role");
        let c = &CATALOG[role];
        let Some(quant) = c["quant"].as_str() else {
            continue;
        };
        ensure!(
            job["files"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|f| f["path"] == member["path"] && f["sha256"] == member["sha256"]),
            "请补全模型组件 {role}"
        );
        let file = derived(root, role, Some(quant))?;
        let parent = file.parent().unwrap();
        let base = parent.parent().unwrap();
        fs::create_dir_all(base)?;
        if !file.is_file() {
            runtime.ensure("image-video")?;
            let stage = tempfile::tempdir_in(base)?;
            let source = root
                .join("models")
                .join(text(job, "modelId"))
                .join(text(&member, "path"));
            let link = stage.path().join("source.safetensors");
            fs::hard_link(&source, &link).or_else(|_| fs::copy(&source, &link).map(|_| ()))?;
            let mut args = vec!["-M".to_owned(), "convert".to_owned()];
            if matches!(role, "wan_vae" | "anima_vae") {
                args.extend(["--backend", "cpu", "--params-backend", "cpu"].map(String::from))
            }
            let out = format!("{role}.gguf");
            args.extend(
                ["-m", "source.safetensors", "--type", quant, "-o", &out].map(String::from),
            );
            process::execute(
                &runtime.root.join("diffusion/sd-cli.exe"),
                &args,
                stage.path(),
                None,
                &AtomicBool::new(false),
                |_| Ok(()),
            )?;
            crate::weights::gguf(&stage.path().join(&out))?;
            let sha = sha256(&stage.path().join(out))?;
            fs::remove_file(link)?;
            profile::save(&stage.path().join("manifest.json"), &json!({"sha256":sha}))?;
            if let Err(e) = fs::rename(stage.path(), parent) {
                if !file.is_file() {
                    return Err(e.into());
                }
            }
        }
        let manifest: Value = serde_json::from_slice(&fs::read(parent.join("manifest.json"))?)?;
        let sha = sha256(&file)?;
        ensure!(manifest["sha256"] == sha, "已有组件摘要不符");
        job["derivedTypes"][role] = quant.into();
        job["derivedComponents"][role] = sha.into();
    }
    Ok(())
}

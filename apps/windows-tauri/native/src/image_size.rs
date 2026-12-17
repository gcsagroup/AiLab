use crate::{process, records::text};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{fs, io::Read, path::Path, sync::atomic::AtomicBool};

pub fn batch_count(cfg: &Value) -> Result<u64> {
    match cfg.get("image_count") {
        None => Ok(1),
        Some(n) => n
            .as_u64()
            .filter(|v| (1..=100).contains(v))
            .context("生成次数需为 1 到 100 之间的整数"),
    }
}

pub fn batch_seed(start: u32, index: u32) -> u32 {
    start.wrapping_add(index)
}

// Saved square recipes used "size". New trials always carry both output axes.
pub fn prepare(cfg: &mut Value) -> Result<()> {
    cfg["image_count"] = batch_count(cfg)?.into();
    let (width, height) = match (cfg.get("width"), cfg.get("height")) {
        (None, None) => {
            let size = match cfg.get("size") {
                None => 1024,
                Some(n) => n.as_u64().context("图片尺寸必须是整数")?,
            };
            (size, size)
        }
        _ => (
            cfg["width"]
                .as_u64()
                .context("请输入图片长度（整数像素）")?,
            cfg["height"]
                .as_u64()
                .context("请输入图片宽度（整数像素）")?,
        ),
    };
    ensure!(
        (64..=4096).contains(&width) && (64..=4096).contains(&height),
        "图片长和宽需为 64 到 4096 之间的整数像素"
    );
    cfg.as_object_mut().context("缺少图片配置")?.remove("size");
    cfg["width"] = width.into();
    cfg["height"] = height.into();
    // Some backends need a full latent tile. Only the surplus border is removed.
    cfg["inference_width"] = (width.div_ceil(64) * 64).into();
    cfg["inference_height"] = (height.div_ceil(64) * 64).into();
    Ok(())
}

pub fn sampling(cfg: &Value) -> Result<(u64, u64)> {
    Ok((
        cfg["inference_width"].as_u64().context("缺少采样长度")?,
        cfg["inference_height"].as_u64().context("缺少采样宽度")?,
    ))
}

// The original single-file worker has a fixed 512-square canvas. The companion
// sd-cli uses the same runtime DLL and supports independent -W and -H.
pub fn run_model(
    exe: &Path,
    cwd: &Path,
    cfg: &Value,
    input: &Value,
    cancel: &AtomicBool,
) -> Result<()> {
    let (width, height) = sampling(cfg)?;
    let pipeline = text(cfg, "pipeline");
    let device = text(cfg, "device_id").to_ascii_lowercase();
    let threads = cfg["cpu_threads"].as_u64().unwrap_or(6);
    let mut args = vec![
        "-M".into(),
        "img_gen".into(),
        "--backend".into(),
        device,
        "--params-backend".into(),
        "cpu".into(),
        "-t".into(),
        threads.to_string(),
        "-W".into(),
        width.to_string(),
        "-H".into(),
        height.to_string(),
        "--steps".into(),
        cfg["steps"].to_string(),
        "--cfg-scale".into(),
        cfg["cfg"].as_f64().unwrap_or(7.5).to_string(),
        "-s".into(),
        cfg["seed"].to_string(),
        "--vae-tiling".into(),
        "-o".into(),
        "image.png".into(),
    ];
    match pipeline {
        "h3-image" => {
            args.extend(
                [
                    "--diffusion-model",
                    "weights.gguf",
                    "--llm",
                    "encoder.gguf",
                    "--vae",
                    "image_vae.gguf",
                    "--rng",
                    "cpu",
                    "--mmap",
                    "--diffusion-fa",
                    "--sampling-method",
                    "euler",
                ]
                .map(String::from),
            );
            if cfg["steps"] == 6 {
                args.extend(
                    [
                        "--sigmas",
                        "1,0.967523694,0.887548506,0.75,0.532773912,0.232008874,0",
                    ]
                    .map(String::from),
                );
            }
        }
        "z-image" => args.extend(
            [
                "--diffusion-model",
                "weights.gguf",
                "--llm",
                "qwen3_encoder.gguf",
                "--vae",
                "flux_vae.gguf",
                "--mmap",
            ]
            .map(String::from),
        ),
        _ => args.extend(["-m", "weights.gguf"].map(String::from)),
    }
    for (key, flag) in [
        ("prompt", "--prompt-file"),
        ("negative_prompt", "--negative-prompt-file"),
    ] {
        let prompt = text(input, key);
        if !prompt.is_empty() {
            let file = format!("{key}.txt");
            fs::write(cwd.join(&file), prompt)?;
            args.extend([flag.into(), file]);
        }
    }
    process::execute(exe, &args, cwd, None, cancel, |_| Ok(()))
}

fn png_size(file: &Path) -> Result<(u64, u64)> {
    let mut header = [0; 24];
    fs::File::open(file)?.read_exact(&mut header)?;
    ensure!(
        &header[..8] == b"\x89PNG\r\n\x1a\n" && &header[12..16] == b"IHDR",
        "图片执行器未生成有效 PNG"
    );
    Ok((
        u32::from_be_bytes(header[16..20].try_into()?) as u64,
        u32::from_be_bytes(header[20..24].try_into()?) as u64,
    ))
}

pub fn finish(cwd: &Path, cfg: &Value, ffmpeg: &Path, cancel: &AtomicBool) -> Result<()> {
    let width = cfg["width"].as_u64().context("缺少图片长度")?;
    let height = cfg["height"].as_u64().context("缺少图片宽度")?;
    let output = cwd.join("image.png");
    let actual = png_size(&output)?;
    if actual == (width, height) {
        return Ok(());
    }
    ensure!(
        actual == sampling(cfg)?,
        "模型返回的图片尺寸为 {} × {}，与请求尺寸不符",
        actual.0,
        actual.1
    );
    fs::rename(&output, cwd.join("sampled.png"))?;
    let filter = format!("crop={width}:{height}:(iw-ow)/2:(ih-oh)/2:exact=1,setsar=1");
    let args = [
        "-v",
        "error",
        "-i",
        "sampled.png",
        "-frames:v",
        "1",
        "-vf",
        &filter,
        "image.png",
    ]
    .map(String::from);
    process::execute(ffmpeg, &args, cwd, None, cancel, |_| Ok(()))?;
    ensure!(
        png_size(&output)? == (width, height),
        "输出图片像素尺寸不正确"
    );
    Ok(())
}

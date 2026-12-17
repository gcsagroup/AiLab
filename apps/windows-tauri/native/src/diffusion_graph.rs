use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
pub fn graph(
    family: &str,
    files: &BTreeMap<String, String>,
    cfg: &Value,
    prompt: &str,
    negative: &str,
    w: u64,
    h: u64,
    frames: u64,
) -> Result<String> {
    let asset = |role: &str| -> Result<String> {
        Ok(json!(files
            .get(role)
            .with_context(|| format!("缺少模型组件 {role}"))?
            .replace('\\', "/"))
        .to_string())
    };
    let video = family == "ltx25";
    ensure!(
        video || matches!(family, "llada_image" | "lens"),
        "未知分段采样模型"
    );
    let guid = cfg["cfg"].as_f64().context("缺少引导强度")?;
    let steps = cfg["steps"].as_u64().context("缺少步数")?;
    let fps = cfg["fps"].as_u64().unwrap_or(8);
    ensure!(
        w > 0 && h > 0 && steps > 0 && (!video || frames > 0 && fps > 0),
        "采样尺寸或帧数无效"
    );
    let seed = cfg["seed"]
        .as_i64()
        .filter(|n| *n >= 0)
        .unwrap_or_else(|| (uuid::Uuid::new_v4().as_u128() & 0x7fffffff) as i64);
    let backend = json!(cfg["device_id"].as_str().unwrap_or("cpu").to_lowercase());
    let loader = format!(
        "family = {}, backend = {backend}, params_backend = \"disk\"",
        json!(if video { "ltxav" } else { family })
    );
    let model = asset("--diffusion-model")?;
    let llm = asset("--llm")?;
    let vae = asset("--vae")?;
    let text = if video {
        format!("load_text_encoder({llm}, {loader}, projection_path = {model})")
    } else {
        let tokenizer = asset("--tokenizer")?;
        let connector = if family == "llada_image" {
            format!(", connectors_path = {}", asset("--embeddings-connectors")?)
        } else {
            String::new()
        };
        format!("load_text_encoder({llm}, tokenizer = {tokenizer}{connector}, {loader})")
    };
    let mut lines = vec![
        "fn main() {".into(),
        format!("  model = load_dit({model}, {loader})"),
        format!("  text = {text}"),
        format!("  vae = load_vae({vae}, {loader})"),
    ];
    if video {
        lines.extend([
            format!(
                "  sound_vae = load_audio_vae({}, {loader})",
                asset("--audio-vae")?
            ),
            format!("  v = latent_shape(vae, width = {w}, height = {h}, frames = {frames})"),
            format!("  audio_dims = audio_latent_shape(sound_vae, frames = {frames}, fps = {fps})"),
            "  tail = math::ceil_div(math::product(audio_dims), v[0] * v[1] * v[2])".into(),
            "  base = tensor::zeros([v[0], v[1], v[2], v[3] + tail, 1])".into(),
        ])
    } else {
        lines.push(format!(
            "  base = tensor::zeros(latent_shape(vae, width = {w}, height = {h}))"
        ))
    }
    let params = if video {
        format!(", audio_length = audio_dims[1], fps = {fps}")
    } else {
        String::new()
    };
    for (name, body) in [("pos", prompt), ("neg", negative)] {
        if name == "neg" && guid == 1. {
            continue;
        }
        lines.push(format!(
            "  {name}_text = encode_prompt(text, {}, width = {w}, height = {h})",
            json!(body)
        ));
        lines.push(format!("  {name} = predictor(model, {name}_text{params})"));
    }
    let predict = if guid == 1. {
        "pos"
    } else {
        lines.push(format!("  guided = cfg(pos, neg, scale = {guid})"));
        "guided"
    };
    let scheduler = if video {
        "ltx2"
    } else if family == "lens" {
        "discrete"
    } else {
        "llada_image"
    };
    lines.extend([format!("  sigmas = make_sigmas({predict}, latent = base, steps = {steps}, scheduler = {})",json!(scheduler)),format!("  rng = make_rng(\"cpu\", seed = {seed})"),format!("  start = add_noise({predict}, base, tensor::randn_like(base, rng = rng), sigma = sigmas[0])"),format!("  sampled = sample(start, sigmas, predict = {predict}, method = \"euler\", rng = rng)")]);
    if video {
        lines.extend([
            "  latent = sampled[:, :, :v[2], :v[3]]".into(),
            "  pixels = vae_decode(vae, dit_to_vae_latents(vae, latent))".into(),
            format!("  clip = {{frames = pixels, fps_num = {fps}, fps_den = 1}}"),
            "  video::save(\"package/video.avi\", clip)".into(),
            "  return {video = clip}".into(),
        ])
    } else {
        lines.extend([
            "  image = vae_decode(vae, dit_to_vae_latents(vae, sampled))".into(),
            "  image::save(\"image.png\", image)".into(),
            "  return {image = image}".into(),
        ])
    }
    lines.push("}".into());
    Ok(lines.join("\n"))
}

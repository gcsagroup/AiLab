use crate::{
    hub::file_url,
    process,
    records::{safe_path, text},
    runtime::Runtime,
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, LazyLock},
};

static RECIPES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../app/hf/generation-packages.json"))
        .expect("embedded generation recipes")
});
pub fn spec(id: &str) -> Option<&'static Value> {
    RECIPES.get(id)
}
pub fn upstream(repo: &str) -> Vec<&'static Value> {
    let mut releases: Vec<_> = RECIPES
        .as_object()
        .unwrap()
        .values()
        .filter(|s| {
            text(s, "upstreamRepo").eq_ignore_ascii_case(repo)
                || s["upstreamAliases"].as_array().is_some_and(|v| {
                    v.iter().any(|v| {
                        v.as_str()
                            .is_some_and(|name| name.eq_ignore_ascii_case(repo))
                    })
                })
        })
        .collect();
    releases.sort_by_key(|s| {
        (
            s["imageReference"].is_string(),
            s["files"][0]["size"].as_u64().unwrap_or(u64::MAX),
        )
    });
    releases.into_iter().map(|s| &s["files"][0]).collect()
}
pub fn identify(repo: &str, name: &str, hash: &Value) -> Option<&'static str> {
    RECIPES
        .as_object()?
        .iter()
        .find(|(_, r)| {
            let f = &r["files"][0];
            text(f, "repo").eq_ignore_ascii_case(repo)
                && f["path"] == name
                && f["sha256"].is_string()
                && f["sha256"] == *hash
        })
        .map(|(id, _)| id.as_str())
}
pub fn companion(i: usize, f: &Value) -> String {
    let ext = Path::new(text(f, "path"))
        .extension()
        .and_then(|s| s.to_str());
    format!(
        "components/component-{i}{}",
        ext.map_or(String::new(), |e| format!(".{e}"))
    )
}
pub fn sources(id: &str) -> Result<Vec<Value>> {
    spec(id).context("未知配方")?["files"].as_array().context("配方文件缺失")?.iter().enumerate().skip(1).map(|(i,f)|{
        Ok(json!({"path":companion(i,f),"role":format!("package_{id}__{i}"),"size":f["size"],"sha256":f["sha256"],"gitOid":f["git"],"url":file_url(text(f,"repo"),text(f,"rev"),text(f,"path"))?.as_str()}))
    }).collect()
}
pub fn installed_job(job: &Value) -> Option<&'static str> {
    let files = job["files"].as_array()?;
    let primary = files.iter().find(|f| f["path"] == job["filename"])?;
    let id = identify(
        text(job, "repoId"),
        text(primary, "path"),
        &primary["sha256"],
    )?;
    spec(id)?["files"]
        .as_array()?
        .iter()
        .enumerate()
        .skip(1)
        .all(|(i, f)| {
            files.iter().any(|m| {
                m["path"] == companion(i, f)
                    && m["size"] == f["size"]
                    && if f["sha256"].is_string() {
                        m["sha256"] == f["sha256"]
                    } else {
                        m["gitOid"] == f["git"]
                    }
            })
        })
        .then_some(id)
}
pub fn engine(runtime: &Runtime, spec: &Value, device: &str) -> PathBuf {
    let backend = if device.starts_with("CUDA") {
        "cuda"
    } else if device.starts_with("Vulkan") {
        "vulkan"
    } else {
        ""
    };
    if spec["kind"] == "audio" {
        let mut dir = runtime.root.join("audio");
        if spec["audioVersion"] == "0.9.6" {
            dir = dir.join("v0.9.6")
        }
        if !backend.is_empty() {
            dir = dir.join(backend)
        } else if matches!(text(spec, "audioWorker"), "f5" | "auk") {
            dir = runtime.root.join("audio/f5")
        }
        dir.join("audiocpp_cli.exe")
    } else {
        let mut dir = runtime.root.join("diffusion");
        if spec["diffusionVersion"] == "0d71f96" {
            dir = dir.join("0d71f96").join(backend)
        } else if backend == "cuda" {
            dir = dir.join(backend)
        }
        dir.join("sd-cli.exe")
    }
}
pub struct Generation<'a> {
    pub exe: &'a Path,
    pub runtime: &'a Runtime,
    pub cwd: &'a Path,
    pub weights: &'a Path,
    pub extra: &'a Value,
    pub cfg: &'a Value,
    pub input: &'a Value,
    pub material: Option<&'a str>,
    pub cancel: &'a AtomicBool,
}
impl Generation<'_> {
    pub fn run(&self, id: &str) -> Result<(&'static str, &'static str)> {
        let spec = spec(id).context("已登记的配方不存在")?;
        let cfg = self.cfg;
        let stage = self.cwd.join("package");
        fs::create_dir(&stage)?;
        let mut names = vec![];
        let files = spec["files"].as_array().context("配方缺少组件")?;
        for (i, f) in files.iter().enumerate() {
            let relative = Path::new("package").join(safe_path(text(f, "local"))?);
            let dest = self.cwd.join(&relative);
            fs::create_dir_all(dest.parent().unwrap())?;
            let source = if i == 0 {
                self.weights
            } else {
                Path::new(
                    self.extra[format!("package_{id}__{i}")]
                        .as_str()
                        .context("配套文件未登记")?,
                )
            };
            fs::hard_link(source, &dest).or_else(|_| fs::copy(source, &dest).map(|_| ()))?;
            names.push(relative.to_string_lossy().into_owned());
        }
        let run = |exe: &Path, args: &[String]| {
            process::execute(exe, args, self.cwd, None, self.cancel, |_| Ok(()))
        };
        let ffmpeg = self.runtime.root.join("diffusion/ffmpeg.exe");
        let threads = cfg["cpu_threads"].as_u64().unwrap_or(4).to_string();
        let seed = cfg["seed"].to_string();
        let device = text(cfg, "device_id").to_lowercase();
        let family = spec["family"].as_str().unwrap_or(id);
        let prompt = text(self.input, "prompt").trim();
        if spec["kind"] == "audio" {
            let mut body = prompt;
            let mut transcript = None;
            let mut speaker = spec["speaker"].as_str();
            let mut instruct = None;
            for _ in 0..2 {
                if let Some((line, rest)) = body.split_once('\n') {
                    if let Some(t) = line.strip_prefix("@参考文本 ") {
                        transcript = Some(t.trim());
                        body = rest.trim();
                        continue;
                    }
                    if let Some(v) = line.strip_prefix("@音色 ") {
                        speaker = Some(v.trim());
                        body = rest.trim();
                        continue;
                    }
                    if let Some(v) = line.strip_prefix("@音色描述 ") {
                        instruct = Some(v.trim());
                        body = rest.trim();
                        continue;
                    }
                }
                break;
            }
            ensure!(!body.is_empty(), "请填写要生成的文本");
            ensure!(
                spec["requiresReference"] != true || self.material.is_some(),
                "此模型需要参考 WAV"
            );
            let mut task = text(spec, "task");
            if self.material.is_some()
                && matches!(
                    family,
                    "zipvoice"
                        | "higgs_audio_tts"
                        | "chatterbox"
                        | "firered_audio"
                        | "fireredtts3"
                        | "mira_tts"
                        | "zonos2"
                        | "zonos3"
                        | "audio8_tts"
                        | "omnivoice"
                        | "voxmel_tts"
                        | "m5_tts"
                )
            {
                task = "clon"
            }
            let mut source: &str = if files.len() > 1
                && !matches!(
                    family,
                    "zonos2" | "zonos3" | "minimax_h3" | "vieneu_v3_turbo" | "miotts"
                ) {
                "package"
            } else {
                &names[0]
            };
            let sdk = self.runtime.root.join("audio");
            let package_model;
            if spec["conversion"] == "mira" {
                crate::mira::prepare(&stage, self.cancel)?;
                let mut pack = Vec::new();
                for (name, file) in [
                    ("language_model", "model.safetensors"),
                    ("speaker_encoder", "speaker_encoder.safetensors"),
                    ("processor", "processor.safetensors"),
                    ("decoder", "decoders/detokenizer.safetensors"),
                    ("upsampler", "upsampler.safetensors"),
                ] {
                    pack.extend(["--input".into(), format!("{name}={file}")]);
                }
                pack.extend(["--family", "mira_tts", "--model-spec"].map(String::from));
                pack.push(
                    sdk.join("model_specs/mira_tts.json")
                        .to_string_lossy()
                        .into_owned(),
                );
                pack.extend(
                    ["--root", ".", "--output", "mira-tts.gguf", "--type", "bf16"]
                        .map(String::from),
                );
                process::execute(
                    &sdk.join("audiocpp_gguf.exe"),
                    &pack,
                    &stage,
                    None,
                    self.cancel,
                    |_| Ok(()),
                )?;
                package_model = "package/mira-tts.gguf".to_owned();
                source = &package_model;
            }
            let music = matches!(
                family,
                "ace_step" | "heartmula" | "minimax_music3" | "mulacover" | "yue2"
            );
            let song = body
                .strip_prefix("@歌词 ")
                .and_then(|s| s.split_once('\n'))
                .map(|(lyrics, description)| (lyrics.trim(), description.trim()));
            let (lyrics, description) = song.unwrap_or((body, body));
            let spoken = if music {
                if family == "mulacover" {
                    lyrics.to_owned()
                } else {
                    description.to_owned()
                }
            } else if family == "echo_tts" && !body.starts_with("[S") {
                format!("[S1] {body}")
            } else if family == "vibevoice" && !body.to_lowercase().starts_with("speaker ") {
                format!("Speaker 1: {body}")
            } else if family == "midashenglm_gen"
                && !["caption", "asr", "speech", "music", "sfx", "env"]
                    .iter()
                    .any(|s| body.contains(&format!("<|{s}|>")))
            {
                format!("<|caption|> {body}")
            } else {
                body.to_owned()
            };
            let backend = if device == "cpu" {
                "cpu"
            } else if device.starts_with("cuda") {
                "cuda"
            } else {
                "vulkan"
            };
            let mut args = [
                "--family",
                family,
                "--task",
                task,
                "--mode",
                "offline",
                "--backend",
                backend,
                "--threads",
                &threads,
                "--model",
                source,
                "--text",
                &spoken,
                "--seed",
                &seed,
                "--out",
                "package/generated.wav",
            ]
            .map(String::from)
            .to_vec();
            if backend != "cpu" {
                args.extend([
                    "--device".into(),
                    cfg["audio_device_index"]
                        .as_u64()
                        .unwrap_or_else(|| {
                            device
                                .trim_start_matches("cuda")
                                .trim_start_matches("vulkan")
                                .parse()
                                .unwrap_or(0)
                        })
                        .to_string(),
                ])
            }
            if spec["acceptsLanguage"] == true {
                let langs = &spec["languages"];
                let allowed =
                    |name: &str| langs.as_array().is_some_and(|a| a.contains(&json!(name)));
                let lang = [
                    ("ja", 0x3040..=0x30ff),
                    ("ko", 0xac00..=0xd7af),
                    ("zh", 0x3400..=0x9fff),
                    ("ar", 0x0600..=0x06ff),
                    ("ru", 0x0400..=0x04ff),
                ]
                .into_iter()
                .find(|(name, range)| {
                    allowed(name) && body.chars().any(|c| range.contains(&(c as u32)))
                })
                .map(|(name, _)| name)
                .unwrap_or_else(|| {
                    if allowed("auto") {
                        "auto"
                    } else {
                        spec["language"].as_str().unwrap_or("auto")
                    }
                });
                if family == "kitten_tts2" && speaker == spec["speaker"].as_str() {
                    if let Some(label) = [
                        ("ar", "Arabic"),
                        ("zh", "Chinese"),
                        ("fr", "French"),
                        ("de", "German"),
                        ("hi", "Hindi"),
                        ("it", "Italian"),
                        ("pt", "Portuguese"),
                        ("ru", "Russian"),
                        ("es", "Spanish"),
                    ]
                    .into_iter()
                    .find(|(k, _)| *k == lang)
                    .map(|(_, l)| l)
                    {
                        speaker = Some(label);
                    }
                }
                let lang = if family == "moss_ttsd" {
                    if lang == "zh" {
                        "Chinese"
                    } else {
                        "English"
                    }
                } else {
                    lang
                };
                args.extend(["--language".into(), lang.into()]);
            }
            if let Some(speaker) = speaker {
                args.extend(["--request-option".into(), format!("voice_id={speaker}")])
            }
            if let Some(v) = instruct.or_else(|| {
                (spec["voiceDesign"] == true).then_some("A clear, natural speaking voice.")
            }) {
                args.extend(["--instruct".into(), v.into()])
            }
            if let Some(media) = self.material {
                args.extend([
                    if family == "mulacover" {
                        "--audio"
                    } else {
                        "--voice-ref"
                    }
                    .into(),
                    media.into(),
                ]);
                if let Some(t) = transcript {
                    args.extend([
                        if family == "vevo2" {
                            "--style-ref-text"
                        } else {
                            "--reference-text"
                        }
                        .into(),
                        t.into(),
                    ])
                } else if family == "qwen3_tts" {
                    args.extend(["--request-option".into(), "x_vector_only_mode=true".into()])
                }
            }
            if let Some(option) = spec["audioLimitOption"].as_str() {
                if let Some(n) = cfg["max_tokens"]
                    .as_u64()
                    .or_else(|| (family == "qwen3_tts").then_some(2048))
                {
                    args.extend(["--request-option".into(), format!("{option}={n}")])
                }
            }
            if family == "qwen3_tts" {
                args.extend(["--text-chunk-size".into(), "8192".into()]);
                for setting in [
                    "do_sample=true",
                    "temperature=0.9",
                    "top_k=50",
                    "top_p=1",
                    "repetition_penalty=1.05",
                    "subtalker_do_sample=true",
                    "subtalker_temperature=0.9",
                    "subtalker_top_k=50",
                    "subtalker_top_p=1",
                ] {
                    args.extend(["--request-option".into(), setting.into()])
                }
            }
            if spec["durationOption"] == true {
                let duration = cfg["duration_seconds"].as_u64().unwrap_or(2);
                args.extend([
                    "--duration-seconds".into(),
                    duration.to_string(),
                    "--request-option".into(),
                    format!("duration_sec={duration}"),
                ])
            }
            if let Some(n) = spec["minSteps"].as_u64() {
                let n = cfg["steps"].as_u64().unwrap_or(n).max(n);
                if spec["stepOption"] == "num_steps" {
                    args.extend(["--request-option".into(), format!("num_steps={n}")])
                } else {
                    args.extend(["--num-inference-steps".into(), n.to_string()])
                }
            }
            if music && (family != "ace_step" || song.is_some()) {
                args.extend(["--lyrics".into(), lyrics.into()]);
            }
            if family == "ace_step" {
                args.extend(["--task-route", "text2music"].map(String::from));
            }
            if matches!(family, "heartmula" | "mulacover") {
                args.extend(["--request-option".into(), format!("tags={description}")]);
            }
            if family == "minimax_music3" {
                args.extend(["--request-option".into(), format!("lyrics={lyrics}")]);
            }
            if matches!(family, "heartmula" | "dramabox" | "confucius4_tts") {
                args.extend([
                    "--session-option".into(),
                    format!("{family}.mem_saver=true"),
                ]);
            }
            if family == "moss_tts_local" {
                args.extend(
                    ["--session-option", "moss_tts_local.weight_type=native"].map(String::from),
                );
            }
            if matches!(family, "zonos2" | "zonos3" | "minimax_h3") {
                args.extend([
                    "--model-spec-override".into(),
                    sdk.join(format!("model_specs/{family}.json"))
                        .to_string_lossy()
                        .into_owned(),
                ]);
            }
            if family == "miotts" {
                args.extend([
                    "--session-option".into(),
                    format!(
                        "miotts.codec_model_path={}",
                        names.get(1).context("MioTTS 缺少 codec")?
                    ),
                ]);
            }
            if family == "firered_audio" {
                args.extend(["--request-option", "template_name=tts_clone"].map(String::from));
            }
            if family == "zipvoice" {
                for (k, f) in [
                    ("library_path", "espeak-ng.dll"),
                    ("data_path", "espeak-ng-data"),
                ] {
                    args.extend([
                        "--session-option".into(),
                        format!(
                            "zipvoice.espeak_{k}={}",
                            sdk.join("espeak").join(f).display()
                        ),
                    ]);
                }
            }
            if family == "soulx_singer" {
                let score: Value =
                    serde_json::from_str(body).context("请填写参考和目标歌谱 JSON")?;
                for key in ["reference", "target"] {
                    ensure!(
                        score[key].as_array().is_some_and(|a| !a.is_empty()),
                        "歌谱缺少 {key}"
                    );
                    let file = format!("package/{key}.json");
                    fs::write(self.cwd.join(&file), serde_json::to_vec(&score[key])?)?;
                    args.extend([
                        "--request-option".into(),
                        format!("{key}_metadata_file={file}"),
                    ]);
                }
                let mode = score["control"].as_str().unwrap_or("score");
                ensure!(matches!(mode, "score" | "melody"), "不支持的歌谱模式");
                args.extend(["--request-option".into(), format!("control={mode}")]);
                if let Some(i) = args.iter().position(|a| a == "--text") {
                    args.drain(i..i + 2);
                }
            }
            if family == "vieneu_v3_turbo" {
                for (key, file) in [
                    ("g2p_library", "sea_g2p_rs.dll"),
                    ("g2p_dict_file", "sea_g2p.bin"),
                ] {
                    args.extend([
                        "--session-option".into(),
                        format!("{family}.{key}={}", sdk.join(file).display()),
                    ]);
                }
                if self.material.is_none() {
                    args.extend(
                        [
                            "--request-option",
                            "reference_codes_file=package/voices/minh_quan_pro/ref_codes.txt",
                            "--request-option",
                            "speaker_embedding_file=package/voices/minh_quan_pro/speaker.emb.txt",
                        ]
                        .map(String::from),
                    );
                }
            }
            if family == "auk" {
                let main = text(&files[0], "local");
                for (key, prefix) in [("qwen_gguf", "qwen"), ("vae_gguf", "auk-vae-")] {
                    let member = files
                        .iter()
                        .map(|f| text(f, "local"))
                        .find(|f| f.starts_with(prefix) && f.ends_with(".gguf"))
                        .context("AuK 配套权重缺失")?;
                    args.extend(["--session-option".into(), format!("auk.{key}={member}")]);
                }
                let variant = if main.starts_with("auk-flash-") {
                    "flash"
                } else {
                    "base"
                };
                args.extend([
                    "--session-option".into(),
                    format!("auk.model_gguf={main}"),
                    "--session-option".into(),
                    format!("auk.variant={variant}"),
                ]);
                if self.material.is_none() {
                    let cjk = regex::Regex::new(r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]")?;
                    let seconds = (cjk.find_iter(body).count() as f64 / 4.
                        + regex::Regex::new(r"[\p{L}\p{N}]+")?
                            .find_iter(&cjk.replace_all(body, " "))
                            .count() as f64
                            / 2.5)
                        .ceil()
                        .max(2.);
                    args.extend(["--request-option".into(), format!("duration_sec={seconds}")]);
                }
            }
            if family == "yue2" {
                let duration = cfg["duration_seconds"].as_f64().unwrap_or(2.);
                let tokens = (25. * duration).round() as u64;
                args.extend([
                    "--session-option".into(),
                    format!("yue2.model_gguf={}", text(&files[0], "local")),
                ]);
                for option in [
                    format!("style={description}"),
                    "cot=off".into(),
                    format!("semantic_min_tokens={tokens}"),
                    format!("semantic_max_tokens={tokens}"),
                ] {
                    args.extend(["--request-option".into(), option]);
                }
            }
            if family == "minimax_h3" {
                let frames =
                    (24. * cfg["duration_seconds"].as_f64().unwrap_or(2.) + 1.).round() as u64;
                args.extend([
                    "--num-inference-steps".into(),
                    cfg["steps"].as_u64().unwrap_or(1).to_string(),
                    "--guidance-scale".into(),
                    "1".into(),
                    "--session-option".into(),
                    "minimax_h3.mem_saver=true".into(),
                ]);
                for option in [
                    "return_video=false".into(),
                    "width=32".into(),
                    "height=32".into(),
                    format!("num_frames={frames}"),
                    "text_layerwise=true".into(),
                    "text_layerwise_batch=1".into(),
                    "dit_layerwise=true".into(),
                    "dit_layerwise_batch=1".into(),
                ] {
                    args.extend(["--request-option".into(), option]);
                }
            }
            run(self.exe, &args)?;
            let mut encode = [
                "-v",
                "error",
                "-i",
                "package/generated.wav",
                "-map",
                "0:a:0",
            ]
            .map(String::from)
            .to_vec();
            if task == "tts" || task == "clon" {
                encode.extend([
                    "-af".into(),
                    format!("atempo={}", cfg["speed"].as_f64().unwrap_or(1.)),
                    "-ar".into(),
                    "24000".into(),
                    "-ac".into(),
                    "1".into(),
                ])
            }
            encode.extend(["-c:a", "pcm_s16le", "speech.wav"].map(String::from));
            run(&ffmpeg, &encode)?;
            return Ok(("speech.wav", "audio/wav"));
        }
        let video = spec["kind"] == "video";
        let mut args = [
            "-M",
            if video { "vid_gen" } else { "img_gen" },
            "--backend",
            &device,
            "--params-backend",
            "cpu",
            "--mmap",
            "-t",
            &threads,
        ]
        .map(String::from)
        .to_vec();
        if spec["disablePrefetch"] == true {
            args.push("--disable-prefetch".into())
        }
        let mut inputs: Vec<_> = files.iter().cloned().zip(names).collect();
        if family == "sefi_image" {
            for role in ["--diffusion-model", "--llm"] {
                let chosen: Vec<_> = inputs
                    .iter()
                    .filter(|(f, _)| f["flag"] == role)
                    .cloned()
                    .collect();
                if chosen.len() == 1 && chosen[0].1.to_ascii_lowercase().ends_with(".gguf") {
                    continue;
                }
                let asset = chosen.first().context("SeFi 缺少组件")?.0.clone();
                let paths = chosen
                    .iter()
                    .map(|(_, path)| self.cwd.join(path))
                    .collect::<Vec<_>>();
                let name = format!("package/{}.safetensors", role.trim_start_matches('-'));
                crate::sefi::rewrite(&paths, &self.cwd.join(&name), role == "--llm", self.cancel)?;
                inputs.retain(|(f, _)| f["flag"] != role);
                inputs.push((asset, name));
            }
        }
        let mut paths = std::collections::BTreeMap::new();
        for (i, (f, mut name)) in inputs.into_iter().enumerate() {
            let flag = text(&f, "flag");
            if name.to_ascii_lowercase().ends_with(".safetensors") {
                let converted = format!("package/converted-{i}.gguf");
                let rules = if family == "minit2i" && flag == "--diffusion-model" {
                    "(^|[.])num_batches_tracked$=f32,(^|[.])mask_token$=f32"
                } else {
                    "(^|[.])num_batches_tracked$=f32"
                };
                run(
                    self.exe,
                    &[
                        "-M",
                        "convert",
                        "--backend",
                        "cpu",
                        "--params-backend",
                        "cpu",
                        "-t",
                        &threads,
                        "-m",
                        &name,
                        "--type",
                        f["convertType"].as_str().unwrap_or("f16"),
                        "--tensor-type-rules",
                        rules,
                        "-o",
                        &converted,
                    ]
                    .map(String::from),
                )?;
                name = converted;
            }
            paths.insert(flag.to_owned(), name.clone());
            args.extend([flag.into(), name]);
        }
        if let Some(reference) = spec["imageReference"].as_str() {
            let media = self.material.context("该模型需要参考图片")?;
            let (w, h) = crate::image_size::sampling(cfg)?;
            let scale = spec["referenceScale"].as_u64().unwrap_or(1).max(1);
            let (rw, rh) = (w / scale, h / scale);
            run(
                &ffmpeg,
                &[
                    "-v",
                    "error",
                    "-i",
                    media,
                    "-frames:v",
                    "1",
                    "-vf",
                    &format!("scale={rw}:{rh}:force_original_aspect_ratio=decrease,pad={rw}:{rh}:(ow-iw)/2:(oh-ih)/2,setsar=1"),
                    "package/reference.png",
                ]
                .map(String::from),
            )?;
            if reference == "ref-image" {
                args.extend(["--ref-image", "package/reference.png"].map(String::from));
                if let Some(f) = spec["vaeFormat"].as_str() {
                    args.extend(["--vae-format".into(), f.into()])
                }
            } else {
                args.extend(
                    [
                        "--control-image",
                        "package/reference.png",
                        "--control-strength",
                        "0.8",
                    ]
                    .map(String::from),
                )
            }
        }
        let mut steps = cfg["steps"].as_u64().context("缺少采样步数")?;
        if files
            .iter()
            .any(|f| f["flag"] == "--high-noise-diffusion-model")
            && steps >= 2
        {
            let high = (steps * 8 / 18).max(1);
            args.extend(["--high-noise-steps".into(), high.to_string()]);
            steps -= high
        }
        let (w, h) = if video {
            (
                cfg["inference_width"].as_u64().unwrap_or(160),
                cfg["inference_height"].as_u64().unwrap_or(96),
            )
        } else {
            crate::image_size::sampling(cfg)?
        };
        let negative = cfg["negative_prompt"]
            .as_str()
            .unwrap_or_else(|| text(self.input, "negative_prompt"));
        let positive = if family == "lingbot_video" {
            json!({"caption":{"comprehensive_description":prompt}}).to_string()
        } else {
            prompt.to_owned()
        };
        let native_negative = if family == "lingbot_video" && !negative.is_empty() {
            json!({"universal_negative":{"visual_quality":[negative]}}).to_string()
        } else {
            negative.to_owned()
        };
        let output = if video {
            "package/video.avi"
        } else {
            "image.png"
        };
        args.extend(
            [
                "-p",
                &positive,
                "-n",
                &native_negative,
                "-W",
                &w.to_string(),
                "-H",
                &h.to_string(),
                "--steps",
                &steps.to_string(),
                "--cfg-scale",
                &cfg["cfg"].as_f64().unwrap_or(2.).to_string(),
                "--sampling-method",
                "euler",
                "-s",
                &seed,
                "-o",
                output,
            ]
            .map(String::from),
        );
        if !spec["flowShift"].is_null() {
            args.extend(["--flow-shift".into(), spec["flowShift"].to_string()])
        }
        let frames = cfg["frames"].as_u64().unwrap_or(5);
        let mut native_frames = frames;
        if video {
            let stride = spec["temporalStride"]
                .as_u64()
                .unwrap_or(if family == "ltx2" { 8 } else { 4 })
                .max(1);
            native_frames = 1 + stride * frames.saturating_sub(1).div_ceil(stride);
            args.extend([
                "--video-frames".into(),
                native_frames.to_string(),
                "--fps".into(),
                cfg["fps"].as_u64().unwrap_or(8).to_string(),
            ])
        }
        if let Some(limit) = spec["hostWeightLimitGiB"].as_u64() {
            let graph = crate::diffusion_graph::graph(
                family,
                &paths,
                cfg,
                prompt,
                negative,
                w,
                h,
                native_frames,
            )?;
            fs::write(stage.join("sample.dgl"), graph)?;
            run(
                self.exe,
                &[
                    "-M",
                    "dgl",
                    "--script",
                    "package/sample.dgl",
                    "--max-ram",
                    &limit.to_string(),
                    "--disable-prefetch",
                    "--run-once",
                    "on",
                    "-t",
                    &threads,
                ]
                .map(String::from),
            )?;
        } else {
            run(self.exe, &args)?;
        }
        if !video {
            return Ok(("image.png", "image/png"));
        }
        run(
            &ffmpeg,
            &[
                "-v",
                "error",
                "-i",
                output,
                "-map",
                "0:v:0",
                "-frames:v",
                &frames.to_string(),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "video.mp4",
            ]
            .map(String::from),
        )?;
        Ok(("video.mp4", "video/mp4"))
    }
}

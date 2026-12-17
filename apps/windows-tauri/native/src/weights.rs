use crate::{
    hub::digest,
    records::{safe_path, text},
    runtime::sha256,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

struct Reader {
    file: BufReader<fs::File>,
    len: u64,
}
impl Reader {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0; N];
        self.file.read_exact(&mut b)?;
        Ok(b)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn string(&mut self, max: u64) -> Result<String> {
        let n = self.u64()?;
        ensure!(n <= max, "GGUF 字符串过长");
        let mut b = vec![0; n as usize];
        self.file.read_exact(&mut b)?;
        Ok(String::from_utf8(b)?)
    }
    fn skip(&mut self, n: u64) -> Result<()> {
        // Tokenizer vocabularies contain many short strings. Seeking past each
        // string would discard buffered bytes from the same model header.
        if n <= self.file.buffer().len() as u64 {
            self.file.consume(n as usize);
            return Ok(());
        }
        let pos = self
            .file
            .stream_position()?
            .checked_add(n)
            .context("GGUF 偏移越界")?;
        ensure!(pos <= self.len, "GGUF 文件不完整");
        self.file.seek(SeekFrom::Start(pos))?;
        Ok(())
    }
    fn skip_values(&mut self, ty: u32, n: u64) -> Result<()> {
        let width = match ty {
            0 | 1 | 7 => 1,
            2 | 3 => 2,
            4 | 5 | 6 => 4,
            10 | 11 | 12 => 8,
            8 => {
                ensure!(n <= 10_000_000, "GGUF 数组过大");
                for _ in 0..n {
                    let size = self.u64()?;
                    self.skip(size)?
                }
                return Ok(());
            }
            _ => bail!("GGUF 元数据类型无效"),
        };
        self.skip(n.checked_mul(width).context("GGUF 数组过大")?)
    }
}
pub fn gguf(file: &Path) -> Result<Value> {
    let f = fs::File::open(file)?;
    let mut r = Reader {
        len: f.metadata()?.len(),
        file: BufReader::with_capacity(64 * 1024, f),
    };
    ensure!(
        &r.take::<4>()? == b"GGUF" && matches!(r.u32()?, 2 | 3),
        "不支持的 GGUF 文件头"
    );
    let tensors = r.u64()?;
    let fields = r.u64()?;
    ensure!(
        tensors > 0 && tensors <= 1_000_000 && fields <= 100_000,
        "GGUF 目录大小无效"
    );
    let mut meta = json!({});
    let mut tokenizer = false;
    for _ in 0..fields {
        let key = r.string(65536)?;
        let ty = r.u32()?;
        tokenizer |= key == "tokenizer.ggml.tokens";
        match ty {
            8 if matches!(
                key.as_str(),
                "general.architecture"
                    | "general.name"
                    | "tokenizer.ggml.pre"
                    | "clip.projector_type"
                    | "audiocpp.model_spec.family"
                    | "general.type"
            ) =>
            {
                meta[&key] = r.string(1 << 20)?.into()
            }
            4 | 5 => meta[&key] = r.u32()?.into(),
            2 => meta[&key] = u16::from_le_bytes(r.take()?).into(),
            9 => {
                let inner = r.u32()?;
                let count = r.u64()?;
                r.skip_values(inner, count)?
            }
            _ => r.skip_values(ty, 1)?,
        }
    }
    let mut visual = false;
    let mut expert = false;
    let mut floats = true;
    let mut max_offset = 0;
    let mut h3 = false;
    let mut h3audio = false;
    let mut tts = false;
    let mut mtp_head = false;
    let mut trunk = false;
    let mut markov = false;
    let mut ple_table = false;
    for _ in 0..tensors {
        let name = r.string(1 << 20)?;
        let dims = r.u32()?;
        ensure!((1..=4).contains(&dims), "张量维度无效");
        for _ in 0..dims {
            ensure!(r.u64()? > 0, "张量长度无效");
        }
        let ty = r.u32()?;
        let offset = r.u64()?;
        max_offset = max_offset.max(offset);
        if dims > 1 {
            floats &= matches!(ty, 0 | 1 | 30)
        }
        expert |= name.contains("_exps.");
        mtp_head |= name.starts_with("blk.") && name.ends_with(".nextn.eh_proj.weight");
        trunk |= name.starts_with("blk.0.") && !name.starts_with("blk.0.nextn.");
        markov |= name == "markov_w1.weight";
        ple_table |= name == "per_layer_token_embd.weight";
        visual |= name.contains("diffusion_model")
            || name.starts_with("first_stage_model.")
            || name.starts_with("unet.")
            || name.starts_with("vae.")
            || name.contains("input_blocks.");
        tts |= name.starts_with("kokoro.")
            || name.starts_with("bert.")
            || name.starts_with("predictor.");
        h3 |= name.ends_with("video_patch_proj.weight");
        h3audio |= name.ends_with("audio_patch_proj.weight");
    }
    let alignment = meta["general.alignment"].as_u64().unwrap_or(32);
    ensure!(
        alignment.is_power_of_two() && alignment <= 65536,
        "张量对齐无效"
    );
    let data = r.file.stream_position()?.div_ceil(alignment) * alignment;
    ensure!(
        data.checked_add(max_offset).is_some_and(|n| n < r.len),
        "GGUF 张量数据不完整"
    );
    let arch = text(&meta, "general.architecture");
    let family = text(&meta, "audiocpp.model_spec.family");
    let kokoro = format!(
        "{} {} {}",
        arch,
        text(&meta, "general.name"),
        file.file_name().unwrap_or_default().to_string_lossy()
    )
    .to_lowercase()
    .contains("kokoro");
    let (kind, pipeline) = if h3 && h3audio {
        ("video", "h3-video")
    } else if h3 {
        ("image", "h3-image")
    } else if !family.is_empty() || kokoro && (tts || arch.to_lowercase().contains("kokoro")) {
        ("audio", "audiocpp-tts")
    } else if visual {
        ("image", "stable-diffusion")
    } else if tokenizer && crate::qwen4::recognizes(&meta) {
        ("text", crate::qwen4::PIPELINE)
    } else if tokenizer && arch != "clip" {
        ("text", "llama-chat")
    } else {
        ("", "")
    };
    let mut info =
        json!({"arch":arch,"kind":kind,"pipeline":pipeline,"name":meta["general.name"],"fileType":meta["general.file_type"],"floatWeights":floats,"experts":expert,"splitCount":meta["split.count"],"audioFamily":family,"hasMtp":mtp_head && (trunk || meta["split.count"].as_u64().unwrap_or(1)>1),"specType":if arch=="dflash"{Some(if markov{"draft-dspark"}else{"draft-dflash"})}else if arch=="gemma4-assistant" || mtp_head && !trunk && meta["split.count"].as_u64().unwrap_or(1)<=1{Some("draft-mtp")}else if arch.contains("eagle3"){Some("draft-eagle3")}else{None}});
    info["splitIndex"] = meta["split.no"].clone();
    info["splitTensors"] = meta["split.tensors.count"].clone();
    info["tensors"] = tensors.into();
    info["pleTable"] = ple_table.into();
    info["projectorType"] = meta["clip.projector_type"].clone();
    info["projectionDim"] = meta["clip.vision.projection_dim"].clone();
    info["embeddingDim"] = meta["qwen4exp.embedding_length"].clone();
    Ok(info)
}
fn limited_json(path: &Path, limit: u64) -> Result<Value> {
    let file = fs::File::open(path)?;
    ensure!(file.metadata()?.len() <= limit, "配置文件过大");
    Ok(serde_json::from_reader(BufReader::new(file))?)
}
pub fn safetensors(dir: &Path) -> Result<Value> {
    let cfg = limited_json(&dir.join("config.json"), 4 << 20)?;
    let arch = cfg["architectures"][0].as_str().context("模型架构缺失")?;
    ensure!(arch != "Qwen4MoeForConditionalGeneration",
        "Qwen4-35B-A3B 本机试用需要 GGUF。请在“准备官方模型”选择 Qwen/Qwen4-35B-A3B 的 GGUF，或导入完整的 GGUF 分片目录。");
    ensure!(
        matches!(
            arch,
            "Qwen2ForCausalLM"
                | "LlamaForCausalLM"
                | "GemmaForCausalLM"
                | "Gemma2ForCausalLM"
                | "Phi3ForCausalLM"
                | "MixtralForCausalLM"
                | "CohereForCausalLM"
        ) && cfg["quantization_config"].is_null(),
        "转换工具尚未支持此模型架构或源权重精度"
    );
    ensure!(
        dir.join("tokenizer.model").is_file() || dir.join("tokenizer.json").is_file(),
        "缺少分词器"
    );
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let e = entry?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("模型文件名无效"))?;
        if name.ends_with(".safetensors")
            || matches!(
                name.as_str(),
                "config.json"
                    | "tokenizer.model"
                    | "tokenizer.json"
                    | "generation_config.json"
                    | "tokenizer_config.json"
                    | "special_tokens_map.json"
                    | "added_tokens.json"
                    | "model.safetensors.index.json"
                    | "chat_template.jinja"
            )
        {
            safe_path(&name)?;
            ensure!(e.file_type()?.is_file(), "模型成员不能是链接");
            paths.push(name);
        }
    }
    paths.sort_by_key(|s| (!s.ends_with(".safetensors"), s.clone()));
    let mut files = Vec::new();
    let mut tensors = HashSet::new();
    let mut shards = 0;
    let mut map = json!({});
    for name in paths {
        let path = dir.join(&name);
        let size = path.metadata()?.len();
        if name.ends_with(".safetensors") {
            shards += 1;
            let mut f = fs::File::open(&path)?;
            let mut prefix = [0; 8];
            f.read_exact(&mut prefix)?;
            let n = u64::from_le_bytes(prefix);
            ensure!(
                n >= 2 && n <= 64 << 20 && n <= size.saturating_sub(8),
                "Safetensors 文件头长度无效"
            );
            let mut bytes = vec![0; n as usize];
            f.read_exact(&mut bytes)?;
            let header: Value = serde_json::from_slice(&bytes)?;
            let mut ranges = vec![];
            for (key, t) in header.as_object().context("Safetensors 张量头无效")? {
                if key == "__metadata__" {
                    continue;
                }
                ensure!(tensors.insert(key.clone()), "张量重复 {key}");
                map[key] = name.clone().into();
                let width: u64 = match text(t, "dtype") {
                    "F16" | "BF16" => 2,
                    "F32" => 4,
                    _ => bail!("源权重精度无效"),
                };
                let mut extent = width;
                let shape = t["shape"].as_array().context("张量形状无效")?;
                ensure!(!shape.is_empty(), "张量形状无效");
                for d in shape {
                    extent = extent
                        .checked_mul(d.as_u64().filter(|d| *d > 0).context("张量维度无效")?)
                        .context("张量过大")?
                }
                let start = t["data_offsets"][0].as_u64().context("张量偏移无效")?;
                let end = t["data_offsets"][1].as_u64().context("张量偏移无效")?;
                ensure!(end.checked_sub(start) == Some(extent), "张量长度无效");
                ranges.push((start, end));
            }
            ranges.sort();
            let mut end = 0;
            for (a, b) in ranges {
                ensure!(a == end, "Safetensors 数据不连续");
                end = b
            }
            ensure!(end > 0 && end == size - n - 8, "Safetensors 权重不完整")
        }
        files.push(json!({"path":name,"size":size,"sha256":sha256(&path)?}));
    }
    ensure!(shards > 0, "缺少 Safetensors 权重");
    if shards > 1 || dir.join("model.safetensors.index.json").exists() {
        let index = limited_json(&dir.join("model.safetensors.index.json"), 16 << 20)?;
        ensure!(index["weight_map"] == map, "分片索引与张量清单不一致")
    }
    let fingerprint = digest(&json!(files));
    Ok(json!({"files":files,"arch":arch,"digest":fingerprint}))
}

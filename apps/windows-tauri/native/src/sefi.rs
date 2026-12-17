use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

fn rename(key: &str, encoder: bool) -> String {
    if encoder {
        return key.replacen(
            "model.language_model.",
            "model.",
            usize::from(key.starts_with("model.language_model.")),
        );
    }
    let root = key.strip_prefix("backbone.").unwrap_or(key);
    let (block, tail, single) = if let Some((group, sub)) = root.split_once('.') {
        if matches!(group, "transformer_blocks" | "single_transformer_blocks") {
            if let Some((index, tail)) = sub.split_once('.') {
                let single = group == "single_transformer_blocks";
                (
                    format!(
                        "{}.{index}.",
                        if single {
                            "single_blocks"
                        } else {
                            "double_blocks"
                        }
                    ),
                    tail,
                    single,
                )
            } else {
                (String::new(), root, false)
            }
        } else {
            (String::new(), root, false)
        }
    } else {
        (String::new(), root, false)
    };
    let names: &[(&str, &str)] = if single {
        &[
            ("norm.linear", "modulation.lin"),
            ("attn.norm_q.weight", "norm.query_norm.scale"),
            ("attn.norm_k.weight", "norm.key_norm.scale"),
            ("attn.to_qkv_mlp_proj", "linear1"),
            ("attn.to_out", "linear2"),
        ]
    } else {
        &[
            ("context_embedder", "txt_in"),
            ("x_embedder", "img_in"),
            ("proj_out", "final_layer.linear"),
            ("norm_out.linear", "final_layer.adaLN_modulation.1"),
            ("norm1.linear", "img_mod.lin"),
            ("norm1_context.linear", "txt_mod.lin"),
            ("attn.norm_q.weight", "img_attn.norm.query_norm.scale"),
            ("attn.norm_k.weight", "img_attn.norm.key_norm.scale"),
            ("attn.norm_added_q.weight", "txt_attn.norm.query_norm.scale"),
            ("attn.norm_added_k.weight", "txt_attn.norm.key_norm.scale"),
            ("attn.to_out.0", "img_attn.proj"),
            ("attn.to_add_out", "txt_attn.proj"),
            ("ff.net.0.proj", "img_mlp.0"),
            ("ff.net.2", "img_mlp.2"),
            ("ff_context.net.0.proj", "txt_mlp.0"),
            ("ff_context.net.2", "txt_mlp.2"),
            ("ff.linear_in", "img_mlp.0"),
            ("ff.linear_out", "img_mlp.2"),
            ("ff_context.linear_in", "txt_mlp.0"),
            ("ff_context.linear_out", "txt_mlp.2"),
        ]
    };
    for (src, dest) in names {
        if let Some(suffix) = tail.strip_prefix(src) {
            if matches!(suffix, "" | ".weight" | ".bias") {
                return format!("{block}{dest}{suffix}");
            }
        }
    }
    for prefix in [
        "double_stream_modulation_img",
        "double_stream_modulation_txt",
        "single_stream_modulation",
    ] {
        if let Some(end) = tail.strip_prefix(&format!("{prefix}.linear.")) {
            return format!("{block}{prefix}.lin.{end}");
        }
    }
    format!("{block}{tail}")
}

pub(crate) fn header(out: &mut impl Write, value: &Value) -> Result<()> {
    let mut buf = serde_json::to_vec(value)?;
    buf.resize(buf.len().next_multiple_of(8), b' ');
    out.write_all(&(buf.len() as u64).to_le_bytes())?;
    out.write_all(&buf)?;
    Ok(())
}
struct Tensor {
    dtype: String,
    shape: Vec<u64>,
    parts: Vec<(usize, u64, u64)>,
}
pub fn rewrite(sources: &[PathBuf], dest: &Path, encoder: bool, cancel: &AtomicBool) -> Result<()> {
    let mut readers = Vec::new();
    let mut tensors = BTreeMap::new();
    for (index, path) in sources.iter().enumerate() {
        let mut reader = File::open(path)?;
        let mut length = [0; 8];
        reader.read_exact(&mut length)?;
        let length = u64::from_le_bytes(length);
        let size = reader.metadata()?.len();
        ensure!(length <= 64 << 20 && length + 8 <= size, "SeFi 文件头无效");
        let base = length + 8;
        let mut buf = vec![0; length as usize];
        reader.read_exact(&mut buf)?;
        let info: Value = serde_json::from_slice(&buf)?;
        for (name, v) in info.as_object().context("SeFi 张量目录无效")? {
            if name == "__metadata__" {
                continue;
            }
            let a = v["data_offsets"][0].as_u64().context("张量缺少起点")?;
            let b = v["data_offsets"][1].as_u64().context("张量缺少终点")?;
            ensure!(a <= b && b <= size - base, "SeFi 张量范围无效");
            let shape: Vec<u64> = serde_json::from_value(v["shape"].clone())?;
            let name = rename(name, encoder);
            let count = b - a;
            let parts = if !encoder
                && matches!(
                    name.as_str(),
                    "final_layer.adaLN_modulation.1.weight" | "final_layer.adaLN_modulation.1.bias"
                ) {
                ensure!(
                    shape.first().is_some_and(|n| n % 2 == 0) && count % 2 == 0,
                    "SeFi 调制维度无效"
                );
                vec![
                    (index, base + a + count / 2, count / 2),
                    (index, base + a, count / 2),
                ]
            } else {
                vec![(index, base + a, count)]
            };
            let tensor = Tensor {
                dtype: v["dtype"].as_str().context("张量类型缺失")?.into(),
                shape,
                parts,
            };
            ensure!(
                tensors.insert(name, tensor).is_none(),
                "SeFi 分片包含重复张量"
            );
        }
        readers.push(reader);
    }
    for key in tensors.keys().cloned().collect::<Vec<_>>() {
        if !key.starts_with("double_blocks.") {
            continue;
        }
        let (prefix, image) = if let Some(p) = key.strip_suffix(".attn.to_q.weight") {
            (p, true)
        } else if let Some(p) = key.strip_suffix(".attn.add_q_proj.weight") {
            (p, false)
        } else {
            continue;
        };
        let mut q = tensors.remove(&key).unwrap();
        for c in ['k', 'v'] {
            let role = if image {
                format!("to_{c}")
            } else {
                format!("add_{c}_proj")
            };
            let t = tensors
                .remove(&format!("{prefix}.attn.{role}.weight"))
                .context("SeFi QKV 不完整")?;
            ensure!(
                q.dtype == t.dtype && q.shape == t.shape,
                "SeFi QKV 维度不符"
            );
            q.parts.extend(t.parts);
        }
        let rows = q.shape.first_mut().context("QKV 维度无效")?;
        *rows = rows.checked_mul(3).context("QKV 维度溢出")?;
        let role = if image { "img_attn" } else { "txt_attn" };
        ensure!(
            tensors
                .insert(format!("{prefix}.{role}.qkv.weight"), q)
                .is_none(),
            "SeFi QKV 重复"
        );
    }
    let mut end = 0u64;
    let mut info = json!({});
    for (name, t) in &tensors {
        let start = end;
        for &(_, _, count) in &t.parts {
            end = end.checked_add(count).context("权重过大")?
        }
        info[name] = json!({"dtype":t.dtype,"shape":t.shape,"data_offsets":[start,end]});
    }
    let mut out = BufWriter::new(File::create_new(dest)?);
    header(&mut out, &info)?;
    let mut buf = vec![0; 1 << 20];
    for t in tensors.values() {
        for &(index, offset, mut count) in &t.parts {
            let reader = &mut readers[index];
            reader.seek(SeekFrom::Start(offset))?;
            while count > 0 {
                ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
                let n = count.min(buf.len() as u64) as usize;
                reader.read_exact(&mut buf[..n])?;
                out.write_all(&buf[..n])?;
                count -= n as u64
            }
        }
    }
    out.flush()?;
    Ok(())
}

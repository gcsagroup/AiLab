use crate::{runtime::sha256, sefi::header};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
struct Tensor {
    dtype: String,
    shape: Vec<usize>,
    data: Vec<u8>,
}
type Tensors = BTreeMap<String, Tensor>;
fn tensor(file: &mut File, spec: &Value) -> Result<Tensor> {
    let offset = spec[0].as_u64().context("MiraTTS 张量偏移缺失")?;
    let mut shape: Vec<usize> = serde_json::from_value(spec[1].clone())?;
    let count = shape
        .iter()
        .try_fold(1usize, |a, n| a.checked_mul(*n))
        .context("张量维度溢出")?;
    let mut dtype = spec[2].as_str().context("MiraTTS 张量类型缺失")?.to_owned();
    let width = match dtype.as_str() {
        "I32" | "F32" => 4,
        "F16" => 2,
        "I64" => 8,
        _ => bail!("不支持的 MiraTTS 张量类型"),
    };
    let bytes = count.checked_mul(width).context("张量过大")?;
    ensure!(
        offset
            .checked_add(bytes as u64)
            .is_some_and(|end| end <= file.metadata().map_or(0, |m| m.len())),
        "MiraTTS 张量越界"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0; bytes];
    file.read_exact(&mut data)?;
    match spec[3].as_str() {
        Some("to-f32") => {
            ensure!(dtype == "F16", "半精度源张量无效");
            let mut out = Vec::with_capacity(count * 4);
            for v in data.chunks_exact(2) {
                let x = u16::from_le_bytes([v[0], v[1]]);
                let exponent = ((x >> 10) & 31) as i32;
                let m = (x & 1023) as f32;
                let v = if exponent == 0 {
                    m * 2f32.powi(-24)
                } else {
                    2f32.powi(exponent - 15) * (1. + m / 1024.)
                };
                out.extend((if x & 0x8000 != 0 { -v } else { v }).to_le_bytes());
            }
            dtype = "F32".into();
            data = out;
        }
        Some("transpose") => {
            ensure!(shape.len() == 2, "投影矩阵维数无效");
            let (rows, cols) = (shape[0], shape[1]);
            let mut out = vec![0; bytes];
            for r in 0..rows {
                for c in 0..cols {
                    let dst = (c * rows + r) * width;
                    let src = (r * cols + c) * width;
                    out[dst..dst + width].copy_from_slice(&data[src..src + width]);
                }
            }
            shape.swap(0, 1);
            data = out;
        }
        None => (),
        Some(_) => bail!("未知的 MiraTTS 张量变换"),
    }
    Ok(Tensor { dtype, shape, data })
}
fn float(b: &[u8]) -> f64 {
    f32::from_le_bytes(b.try_into().unwrap()) as f64
}
fn take(all: &mut Tensors, name: &str) -> Result<Tensor> {
    all.remove(name)
        .with_context(|| format!("MiraTTS 缺少张量 {name}"))
}
fn conv(all: &mut Tensors, out: &mut Tensors, name: &str) -> Result<()> {
    let prefix = format!("dec.{name}");
    let gain = take(all, &format!("{prefix}.weight_g"))?;
    let mut v = take(all, &format!("{prefix}.weight_v"))?;
    let rows = *v.shape.first().context("卷积维数无效")?;
    ensure!(
        v.dtype == "F32"
            && gain.dtype == "F32"
            && rows > 0
            && gain.data.len() == rows * 4
            && v.data.len() > 0
            && v.data.len() % (rows * 4) == 0,
        "卷积权重无效"
    );
    let row_bytes = v.data.len() / rows;
    for (row, g) in v
        .data
        .chunks_exact_mut(row_bytes)
        .zip(gain.data.chunks_exact(4))
    {
        let norm = row
            .chunks_exact(4)
            .map(|v| float(v).powi(2))
            .sum::<f64>()
            .sqrt()
            .max(1e-12);
        let scale = float(g) / norm;
        for cell in row.chunks_exact_mut(4) {
            cell.copy_from_slice(&((float(cell) * scale) as f32).to_le_bytes())
        }
    }
    out.insert(format!("{name}.weight"), v);
    out.insert(
        format!("{name}.bias"),
        take(all, &format!("{prefix}.bias"))?,
    );
    Ok(())
}
fn activation(all: &mut Tensors, out: &mut Tensors, src: &str, dest: &str) -> Result<()> {
    for (name, suffix) in [("alpha", "alpha"), ("beta", "inv_beta")] {
        let mut x = take(all, &format!("{src}.{name}"))?;
        ensure!(x.dtype == "F32" && x.data.len() == 128, "激活张量大小无效");
        x.shape = vec![1, 32, 1];
        for cell in x.data.chunks_exact_mut(4) {
            let v = float(cell).exp();
            let v = if name == "beta" { 1. / (v + 1e-9) } else { v };
            cell.copy_from_slice(&(v as f32).to_le_bytes());
        }
        out.insert(format!("{dest}.{suffix}"), x);
    }
    Ok(())
}
fn upsample(mut all: Tensors) -> Result<Tensors> {
    let mut out = Tensors::new();
    conv(&mut all, &mut out, "conv_pre")?;
    out.insert(
        "conv_post.weight".into(),
        take(&mut all, "dec.conv_post.weight")?,
    );
    out.insert(
        "activation_filter".into(),
        take(&mut all, "dec.activation_post.upsample.filter")?,
    );
    for block in [0, 2] {
        for group in [1, 2] {
            for i in 0..3 {
                conv(
                    &mut all,
                    &mut out,
                    &format!("resblocks.{block}.convs{group}.{i}"),
                )?
            }
        }
        for i in 0..6 {
            let name = format!("resblocks.{block}.activations.{i}");
            activation(&mut all, &mut out, &format!("dec.{name}.act"), &name)?
        }
    }
    activation(
        &mut all,
        &mut out,
        "dec.activation_post.act",
        "activation_post",
    )?;
    Ok(out)
}
pub fn prepare(root: &Path, cancel: &AtomicBool) -> Result<()> {
    let spec: Value = serde_json::from_str(include_str!("../../app/hf/mira-layout.json"))?;
    for (group, member) in [
        ("speaker_encoder", "s_encoder.onnx"),
        ("processor", "processer.onnx"),
        ("upsampler", "upsampler.pth"),
    ] {
        let p = root.join("decoders").join(member);
        ensure!(
            spec["source_sha256"][member] == sha256(&p)?,
            "MiraTTS 组件版本不符"
        );
        let mut src = File::open(p)?;
        let mut tensors = Tensors::new();
        for (name, layout) in spec[group].as_object().context("MiraTTS 布局无效")? {
            ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
            tensors.insert(name.clone(), tensor(&mut src, layout)?);
        }
        if group == "upsampler" {
            tensors = upsample(tensors)?
        }
        let mut info = json!({});
        let mut end = 0usize;
        for (name, t) in &tensors {
            let start = end;
            end = end.checked_add(t.data.len()).context("权重过大")?;
            info[name] = json!({"dtype":t.dtype,"shape":t.shape,"data_offsets":[start,end]});
        }
        let mut out = BufWriter::new(File::create_new(root.join(format!("{group}.safetensors")))?);
        header(&mut out, &info)?;
        for t in tensors.values() {
            ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
            out.write_all(&t.data)?;
        }
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projection_and_precision() -> Result<()> {
        let mut src = tempfile::tempfile()?;
        for n in 0i32..6 {
            src.write_all(&n.to_le_bytes())?;
        }
        for half in [0x3c00u16, 0xc000, 1] {
            src.write_all(&half.to_le_bytes())?;
        }
        let p = tensor(&mut src, &json!([0, [2, 3], "I32", "transpose"]))?;
        assert_eq!(p.shape, vec![3, 2]);
        assert_eq!(
            p.data
                .chunks_exact(4)
                .map(|v| i32::from_le_bytes(v.try_into().unwrap()))
                .collect::<Vec<_>>(),
            [0, 3, 1, 4, 2, 5]
        );
        let t = tensor(&mut src, &json!([24, [3], "F16", "to-f32"]))?;
        assert_eq!(t.dtype, "F32");
        assert_eq!(
            t.data.chunks_exact(4).map(float).collect::<Vec<_>>(),
            [1., -2., 2f64.powi(-24)]
        );
        Ok(())
    }
}

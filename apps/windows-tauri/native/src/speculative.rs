use crate::{records::text, weights};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs, path::Path};
fn plugins(assets: &Path) -> Result<Vec<Value>> {
    let mut list = vec![];
    for d in fs::read_dir(assets.join("hf/speculative"))? {
        let path = d?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let p: Value = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            p["id"].as_str().is_some_and(
                |v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            ) && p["type"].is_string(),
            "投机解码配置无效"
        );
        list.push(p);
    }
    list.sort_by_key(|p| p["order"].as_u64().unwrap_or(99));
    Ok(list)
}
pub fn catalog(assets: &Path) -> Result<Value> {
    let mut list = plugins(assets)?;
    for p in &mut list {
        p.as_object_mut().unwrap().retain(|k, _| {
            matches!(
                k.as_str(),
                "id" | "label" | "description" | "order" | "companion"
            )
        })
    }
    Ok(json!(list))
}
pub fn configure(assets: &Path, cfg: &mut Value, info: &Value, extra: &Value) -> Result<()> {
    let mode = cfg["speculative_mode"].as_str().unwrap_or("off");
    if matches!(mode, "off" | "") {
        return Ok(());
    }
    let list = plugins(assets)?;
    let companion = |p: &Value| {
        extra[format!("draft_{}", text(p, "id"))]
            .as_str()
            .or_else(|| {
                (p["type"] == info["specType"])
                    .then(|| extra["draft"].as_str())
                    .flatten()
            })
    };
    let embedded = |p: &Value| p["embedded"].as_str().is_some_and(|k| info[k] == true);
    let selected = if mode == "auto" {
        list.iter()
            .find(|p| p["companion"] == true && (embedded(p) || companion(p).is_some()))
            .or_else(|| list.iter().find(|p| p["id"] == "ngram"))
            .map(|p| text(p, "id"))
            .unwrap_or("off")
    } else {
        mode
    };
    if selected == "off" {
        return Ok(());
    }
    let mut types = vec![];
    let mut args = Vec::<String>::new();
    let mut ids = vec![];
    let mut draft = None;
    for (i, id) in selected.split('+').enumerate() {
        ensure!(
            i == 0 || i == 1 && selected.starts_with("ngram+") && id != "ngram",
            "投机解码组合无效"
        );
        if id == "custom" {
            let file = cfg["speculative_draft_path"]
                .as_str()
                .context("请选择本机草稿 GGUF")?;
            let path = Path::new(file);
            ensure!(path.is_absolute() && path.is_file(), "草稿模型文件不存在");
            let head = weights::gguf(path)?;
            let kind = if let Some(s) = head["specType"].as_str() {
                s.to_owned()
            } else {
                ensure!(head["kind"] == "text", "文件不能作为草稿语言模型");
                "draft-simple".into()
            };
            if let Some(count) = head["splitCount"].as_u64().filter(|n| *n > 1) {
                ensure!(count <= 99999, "草稿分片过多");
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .context("草稿文件名无效")?;
                let suffix = format!("-00001-of-{count:05}.gguf");
                let base = name.strip_suffix(&suffix).context("请选择草稿首分片")?;
                for part in 2..=count {
                    ensure!(
                        path.with_file_name(format!("{base}-{part:05}-of-{count:05}.gguf"))
                            .is_file(),
                        "草稿分片缺失"
                    )
                }
            }
            types.push(kind.clone());
            ids.push(kind);
            draft = Some(file.to_owned());
            continue;
        }
        let p = list
            .iter()
            .find(|p| p["id"] == id)
            .context("未识别的投机解码策略")?;
        if p["companion"] == true && !embedded(p) {
            let f = companion(p)
                .or_else(|| {
                    extra["draft"].as_str().filter(|s| {
                        weights::gguf(Path::new(s)).is_ok_and(|h| h["specType"] == p["type"])
                    })
                })
                .context("此策略缺少匹配的草稿模型")?;
            draft = Some(f.to_owned());
        }
        types.push(text(p, "type").to_owned());
        ids.push(id.to_owned());
        if let Some(a) = p["args"].as_array() {
            for param in a {
                let s = param.as_str().context("插件参数无效")?;
                if s.starts_with('-') && !s.starts_with("--spec-") {
                    bail!("投机解码插件包含非策略参数")
                }
                args.push(s.into());
            }
        }
    }
    cfg["speculative_effective"] = ids.join("+").into();
    cfg["speculative_types"] = types.join(",").into();
    cfg["speculative_arguments"] = json!(args);
    cfg["speculative_model"] = json!(draft);
    Ok(())
}

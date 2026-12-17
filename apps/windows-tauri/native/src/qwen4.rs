use crate::{records::text, weights};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::path::Path;

pub const PUBLISHER: &str = "Qwen/Qwen4-35B-A3B";
pub const GGUF_REPO: &str = "unsloth/Qwen4-35B-A3B-GGUF";
pub const PIPELINE: &str = "llama-qwen4";
pub const ENGINE: &str = "text/qwen4-b13382";

// The same architecture is used by Qwen3.8 Flash-Next. Its tokenizer and
// recovery adapters are different. Never infer this from the file name alone.
pub fn recognizes(meta: &Value) -> bool {
    meta["general.architecture"] == "qwen4exp"
        && (meta["tokenizer.ggml.pre"] == "qwen4"
            || text(meta, "general.name")
                .to_ascii_lowercase()
                .contains("qwen4-35b-a3b"))
}

pub fn primary(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or("");
    file.starts_with("Qwen4-35B-A3B-")
        && file.ends_with(".gguf")
        && !path.starts_with("MTP/")
        && !path.starts_with("engram/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn select_only_qwen4_main_model() {
        let known = json!({"general.architecture":"qwen4exp","tokenizer.ggml.pre":"qwen4"});
        assert!(recognizes(&known));
        assert!(!recognizes(
            &json!({"general.architecture":"qwen4exp","general.name":"Qwen3.8-Flash-Next"})
        ));
        assert!(!recognizes(
            &json!({"general.architecture":"qwen35moe","general.name":"Qwen4-35B-A3B"})
        ));
        assert!(primary(
            "UD-Q4_K_M/Qwen4-35B-A3B-UD-Q4_K_M-00001-of-00002.gguf"
        ));
        for f in [
            "MTP/mtp-Qwen4-35B-A3B-BF16.gguf",
            "mmproj-F16.gguf",
            "engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file",
            "MTP/dflash-Qwen4-35B-A3B-Q4_K_M.gguf",
        ] {
            assert!(!primary(f));
        }
        assert!(crate::text_server::required(&json!({"pipeline":PIPELINE})));
        assert!(!crate::text_server::required(
            &json!({"pipeline":"llama-chat"})
        ));
    }

    #[test]
    fn table_and_split_are_required() {
        let mut info = json!({"pipeline":PIPELINE,"splitCount":2,"splitIndex":0,"tensors":911,"splitTensors":912});
        assert!(validate(&info, [], None).is_err());
        info["splitCount"] = 1.into();
        info["splitTensors"] = 911.into();
        assert!(validate(&info, [], None).is_err());
        info["pleTable"] = true.into();
        assert!(validate(&info, [], None).is_ok());
        info["splitIndex"] = 1.into();
        assert!(validate(&info, [], None).is_err());
    }
}

// A split GGUF's later shards can contain only split metadata. In the
// published two-part quants the entire n-gram table lives in the second file.
pub fn validate<'a>(
    main: &Value,
    parts: impl IntoIterator<Item = &'a Path>,
    projector: Option<&Path>,
) -> Result<()> {
    if main["pipeline"] != PIPELINE {
        return Ok(());
    }
    let count = main["splitCount"].as_u64().unwrap_or(1);
    ensure!(
        count >= 1 && main["splitIndex"].as_u64().unwrap_or(0) == 0 && main["specType"].is_null(),
        "请使用 Qwen4 主模型的第一分片，不能单独使用草稿模型。"
    );
    let mut seen = 1;
    let mut tables = u64::from(main["pleTable"] == true);
    let mut tensors = main["tensors"].as_u64().unwrap_or(0);
    for file in parts {
        let part = weights::gguf(file).context("Qwen4 分片无法读取，请检查文件是否完整")?;
        ensure!(
            part["splitIndex"] == seen
                && part["splitCount"] == count
                && part["splitTensors"] == main["splitTensors"],
            "Qwen4 分片顺序或模型版本不匹配"
        );
        tensors += part["tensors"].as_u64().unwrap_or(0);
        tables += u64::from(part["pleTable"] == true);
        seen += 1;
    }
    ensure!(
        seen == count && main["splitTensors"].as_u64().is_none_or(|n| n == tensors),
        "请提供同一量化版本的全部 Qwen4 分片"
    );
    ensure!(
        tables == 1,
        "Qwen4 需要一份 n-gram 查找表，请保留完整的 GGUF 分片。"
    );
    if let Some(file) = projector {
        let p = weights::gguf(file).context("Qwen4 视觉投影文件无法读取")?;
        ensure!(
            p["arch"] == "clip"
                && p["projectorType"] == "qwen3vl_merger"
                && p["projectionDim"].is_number()
                && p["projectionDim"] == main["embeddingDim"],
            "请选择配套的 Qwen4-35B-A3B 视觉投影文件，纯文本试用可移除 mmproj。"
        );
    }
    Ok(())
}

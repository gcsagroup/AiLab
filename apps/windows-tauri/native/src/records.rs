use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{fs, path::Path};

pub fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item.get(key).and_then(Value::as_str).unwrap_or("")
}
pub fn page(items: impl IntoIterator<Item = Value>) -> Value {
    json!({"items":items.into_iter().collect::<Vec<_>>(),"next_cursor":null})
}
pub fn valid_id(id: &str, prefix: &str, length: usize) -> bool {
    id.strip_prefix(prefix)
        .and_then(|tail| tail.strip_prefix('-'))
        .is_some_and(|tail| {
            tail.len() == length
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}
pub fn list(dir: &Path, kind: &str, project: Option<&str>) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    if !dir.try_exists()? {
        return Ok(items);
    }
    let (len, project_field, date) = if kind == "download" {
        (24, "projectId", "createdAt")
    } else {
        (32, "project_id", "created_at")
    };
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if path.extension().and_then(|s| s.to_str()) != Some("json") || !valid_id(id, kind, len) {
            continue;
        }
        let bytes = fs::read(&path)?;
        let Ok(row) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if text(&row, "id") == id
            && row["deleted"] != true
            && project.is_none_or(|p| text(&row, project_field) == p)
        {
            items.push(row)
        }
    }
    items.sort_by(|a, b| text(b, date).cmp(text(a, date)));
    Ok(items)
}
pub fn public(mut row: Value, hidden: &[&str]) -> Value {
    if let Some(obj) = row.as_object_mut() {
        for name in hidden {
            obj.remove(*name);
        }
    }
    row
}
pub fn download(job: &Value) -> Value {
    let name = match job["filename"].as_str() {
        Some(f) if !f.is_empty() => format!("{} · {f}", text(job, "repoId")),
        _ => text(job, "repoId").to_owned(),
    };
    let state = text(job, "status");
    json!({"id":job["id"],"project_id":job["projectId"],"name":name,
        "state":if state=="paused" {"cancelled"} else {state},
        "received_bytes":job["downloadedBytes"],"total_bytes":job["totalBytes"],"current_file":job["currentFile"],
        "cancel_requested":false,"model_id":if job["registeredAt"].is_string(){&job["modelId"]}else{&Value::Null},
        "created_at":job["createdAt"],"error":job["error"].as_str().filter(|s|!s.is_empty()).map(|s|json!({"code":"MODEL_DOWNLOAD","message":s}))})
}
pub fn safe_path(name: &str) -> Result<&str> {
    ensure!(!name.is_empty() && name.len() <= 500, "文件名无效");
    for part in name.split('/') {
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "AUX" | "NUL" | "CON" | "PRN")
            || ["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit())
            });
        ensure!(
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !part.eq_ignore_ascii_case(".git")
                && !reserved
                && !part
                    .chars()
                    .any(|c| c.is_control() || "<>:\"\\|?*".contains(c)),
            "文件路径不兼容 Windows"
        );
    }
    Ok(name)
}

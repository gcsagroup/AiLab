use anyhow::{bail, Context, Result};
use rusty_leveldb::{LdbIterator, Options, DB};
use serde_json::{Map, Value};
use std::{
    fs,
    io::{BufWriter, Write},
    path::Path,
};

pub fn save(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().context("缺少保存目录")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(&mut temp);
        serde_json::to_writer_pretty(&mut writer, value)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    let mut pending = temp.into_temp_path();
    for retry in 0..8 {
        match pending.persist(path) {
            Ok(()) => return Ok(()),
            Err(e) if retry < 7 && matches!(e.error.raw_os_error(), Some(5 | 32 | 33)) => {
                pending = e.path;
                std::thread::sleep(std::time::Duration::from_millis(10 << retry));
            }
            Err(e) => return Err(e.error).with_context(|| format!("保存失败 {}", path.display())),
        }
    }
    unreachable!()
}

fn chromium_string(bytes: &[u8]) -> Result<String> {
    match bytes.split_first() {
        Some((1, bytes)) => Ok(bytes.iter().map(|&b| char::from(b)).collect()),
        Some((0, bytes)) if bytes.len() % 2 == 0 => {
            let units = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>();
            Ok(String::from_utf16(&units)?)
        }
        _ => bail!("旧版草稿使用了无法读取的字符编码"),
    }
}

// Chromium stores live keys across an append log and compacted tables. Use its
// manifest and tombstones so an old deleted project is never resurrected.
pub fn legacy_storage(profile: &Path) -> Result<Value> {
    let mut values = Map::new();
    let source = profile.join("Local Storage/leveldb");
    if !source.join("CURRENT").is_file() {
        return Ok(Value::Object(values));
    }
    let snapshot = tempfile::tempdir()?;
    for entry in fs::read_dir(&source)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let n = name.to_string_lossy();
        if n == "CURRENT"
            || n.starts_with("MANIFEST-")
            || [".ldb", ".sst", ".log"].iter().any(|ext| n.ends_with(ext))
        {
            fs::copy(entry.path(), snapshot.path().join(name))?;
        }
    }
    let mut db = DB::open(
        snapshot.path(),
        Options {
            create_if_missing: false,
            ..Default::default()
        },
    )
    .context("无法读取旧版工作台草稿")?;
    let mut iter = db.new_iter()?;
    while let Some((key, value)) = iter.next() {
        if let Some(name) = key.strip_prefix(b"_ailab://ui\0") {
            values.insert(
                chromium_string(name)?,
                Value::String(chromium_string(&value)?),
            );
        }
    }
    Ok(Value::Object(values))
}

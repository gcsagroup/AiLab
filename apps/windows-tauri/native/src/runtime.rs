use crate::{
    profile,
    records::{safe_path, text},
};
use anyhow::{bail, ensure, Context, Result};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Duration,
};

fn strings(v: &Value) -> impl Iterator<Item = &str> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str)
}
fn find_root(dir: &Path) -> Option<PathBuf> {
    [dir.to_owned(), dir.join("resources/app/runtime")]
        .into_iter()
        .find(|root| {
            root.is_absolute()
                && [
                    "text/ailab-gguf.exe",
                    "diffusion/ailab-image.exe",
                    "audio/audiocpp_cli.exe",
                ]
                .iter()
                .any(|exe| {
                    root.join(exe)
                        .metadata()
                        .is_ok_and(|m| m.is_file() && m.len() > 0)
                })
        })
}
pub fn sha256(file: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    std::io::copy(&mut fs::File::open(file)?, &mut digest)?;
    Ok(hex::encode(digest.finalize()))
}
pub struct Runtime {
    pub root: PathBuf,
    automatic: PathBuf,
    config: PathBuf,
    directory: Mutex<Value>,
    pub definitions: Value,
    progress: Mutex<Value>,
    cancel: AtomicBool,
}
impl Runtime {
    pub fn new(profile: &Path, assets: &Path) -> Result<Self> {
        let automatic = std::env::var_os("AILAB_RUNTIME_DIR")
            .and_then(|p| find_root(Path::new(&p)))
            .or_else(|| find_root(&assets.join("runtime")))
            .unwrap_or_else(|| profile.join("runtime"));
        let config = profile.join("runtime-directory.json");
        let saved = match fs::read(&config) {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v["directory"].as_str().map(PathBuf::from)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let valid = saved.as_deref().and_then(find_root);
        let root = valid.clone().unwrap_or_else(|| automatic.clone());
        let directory = json!({"root":root,"nextRoot":root,"selected":valid.is_some(),
            "directoryWarning":saved.as_ref().filter(|_|valid.is_none()).map(|p|format!("上次选择的运行库目录已不可用：{}",p.display()))});
        Ok(Self {
            root,
            automatic,
            config,
            directory: Mutex::new(directory),
            definitions: serde_json::from_str(include_str!("../runtime-components.json"))?,
            progress: Mutex::new(json!({"busy":false})),
            cancel: AtomicBool::new(false),
        })
    }
    pub fn select(&self, path: Option<&Path>) -> Result<()> {
        let mut info = self.directory.lock().unwrap();
        let next = if let Some(p) = path {
            let next = find_root(p).context("请选择包含 AiLab 执行器的目录")?;
            profile::save(&self.config, &json!({"directory":next}))?;
            next
        } else {
            match fs::remove_file(&self.config) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => (),
            }
            self.automatic.clone()
        };
        *info = json!({"root":self.root,"nextRoot":next,"selected":path.is_some()});
        Ok(())
    }
    fn inspect(&self, id: &str) -> Result<(bool, String)> {
        let d = &self.definitions[id];
        let missing: Vec<_> = strings(&d["required"])
            .filter(|f| {
                !self
                    .root
                    .join(f)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
            })
            .collect();
        if !missing.is_empty() {
            return Ok((false, format!("缺少文件 · {}", missing.join("、"))));
        }
        if self
            .root
            .join(format!(".installed-{id}-20261127"))
            .is_file()
        {
            return Ok((true, "已配置".into()));
        }
        let mut fp = strings(&d["fingerprint"]);
        let file = fp.next().context("缺少执行器指纹")?;
        let digest = sha256(&self.root.join(file))?;
        let matched = fp.any(|hash| hash == digest);
        Ok((
            matched,
            if matched {
                "已识别本机运行库".into()
            } else {
                format!("执行器版本不匹配 · {file}")
            },
        ))
    }
    pub fn status(&self) -> Value {
        let mut state = self.progress.lock().unwrap().clone();
        let entries: Vec<_> = self
            .definitions
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, def)| {
                let (installed, detail) =
                    self.inspect(id).unwrap_or_else(|e| (false, e.to_string()));
                json!({"id":id,"label":def["label"],"installed":installed,"detail":detail})
            })
            .collect();
        state["components"] = Value::Array(
            entries
                .iter()
                .map(|e| {
                    let mut v = e.clone();
                    let needed: Vec<_> = strings(&self.definitions[text(e, "id")]["needs"])
                        .filter(|k| {
                            !entries
                                .iter()
                                .any(|entry| entry["id"] == *k && entry["installed"] == true)
                        })
                        .map(|k| text(&self.definitions[k], "label"))
                        .collect();
                    if e["installed"] == true && !needed.is_empty() {
                        v["installed"] = false.into();
                        v["detail"] =
                            format!("{}，还需{}", text(e, "detail"), needed.join("、")).into()
                    }
                    v
                })
                .collect(),
        );
        state
            .as_object_mut()
            .unwrap()
            .extend(self.directory.lock().unwrap().as_object().unwrap().clone());
        state
    }
    pub fn cancel(&self, id: Option<&str>) {
        let s = self.progress.lock().unwrap();
        if id.is_none() || s["id"].as_str() == id {
            self.cancel.store(true, Ordering::Release);
        }
    }
    fn check_cancel(&self) -> Result<()> {
        ensure!(
            !self.cancel.load(Ordering::Acquire),
            "已取消，可以重新下载。"
        );
        Ok(())
    }
    pub fn ensure(&self, id: &str) -> Result<()> {
        let def = self.definitions.get(id).context("未知运行库组件")?;
        {
            let mut state = self.progress.lock().unwrap();
            ensure!(state["busy"] != true, "已有运行库正在准备。");
            self.cancel.store(false, Ordering::Release);
            *state = json!({"busy":true,"id":id,"phase":"准备下载","files":[]});
        }
        let result = (|| -> Result<()> {
            fs::create_dir_all(&self.root)?;
            for key in strings(&def["needs"]).chain(Some(id)) {
                self.check_cancel()?;
                if !self.inspect(key)?.0 {
                    self.install(key)?;
                }
            }
            Ok(())
        })();
        let mut state = self.progress.lock().unwrap();
        state["busy"] = false.into();
        if let Err(e) = &result {
            state["error"] = e.to_string().into()
        } else {
            state["phase"] = "准备完成".into()
        }
        result
    }
    fn install(&self, id: &str) -> Result<()> {
        let def = &self.definitions[id];
        ensure!(
            fs2::available_space(&self.root)?
                >= def["minFree"].as_u64().unwrap_or_default() * 1024 * 1024,
            "运行库空间不足"
        );
        let tmp = tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(&self.root)?;
        let stage = tmp.path().join("staged");
        fs::create_dir(&stage)?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(None)
            .redirect(reqwest::redirect::Policy::custom(|a| {
                let host = a.url().host_str().unwrap_or("");
                if a.previous().len() < 8
                    && a.url().scheme() == "https"
                    && (host == "github.com"
                        || host == "files.pythonhosted.org"
                        || host.ends_with(".githubusercontent.com"))
                {
                    a.follow()
                } else {
                    a.error("运行库来源无效")
                }
            }))
            .build()?;
        let mut files = BTreeSet::new();
        for item in def["files"].as_array().context("运行库文件清单无效")? {
            self.check_cancel()?;
            let url = text(item, "url");
            let mut response = client.get(url).send()?.error_for_status()?;
            let archive = tmp.path().join("archive");
            let mut output = fs::File::create(&archive)?;
            let mut digest = Sha256::new();
            let mut received = 0u64;
            let index = {
                let mut p = self.progress.lock().unwrap();
                p["phase"] = format!("下载 {}", text(def, "label")).into();
                p["component"] = id.into();
                let index = p["files"].as_array().unwrap().len();
                p["files"].as_array_mut().unwrap().push(json!({"name":url.rsplit('/').next(),"url":url,"status":"下载中","component":id,"received":0,"total":response.content_length().unwrap_or(0)}));
                index
            };
            let mut buf = vec![0; 256 * 1024];
            loop {
                self.check_cancel()?;
                let n = response.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                output.write_all(&buf[..n])?;
                digest.update(&buf[..n]);
                received += n as u64;
                let mut p = self.progress.lock().unwrap();
                p["received"] = received.into();
                p["total"] = response.content_length().unwrap_or(0).into();
                p["files"][index]["received"] = received.into();
            }
            drop(output);
            ensure!(
                hex::encode(digest.finalize()) == text(item, "hash"),
                "运行库文件摘要不一致"
            );
            let dest = text(item, "target");
            let filter = text(item, "filter");
            let mut write_member = |relative: &Path, reader: &mut dyn Read| -> Result<()> {
                let out = stage.join(relative);
                fs::create_dir_all(out.parent().unwrap())?;
                std::io::copy(reader, &mut fs::File::create(out)?)?;
                files.insert(relative.to_owned());
                Ok(())
            };
            if filter == "file" {
                write_member(Path::new(safe_path(dest)?), &mut fs::File::open(&archive)?)?
            } else {
                let mut zip = zip::ZipArchive::new(fs::File::open(&archive)?)?;
                let mut count = 0;
                for i in 0..zip.len() {
                    self.check_cancel()?;
                    let mut entry = zip.by_index(i)?;
                    if entry.is_dir() {
                        continue;
                    }
                    let name = entry.name().replace('\\', "/");
                    safe_path(&name)?;
                    if let Some(member) = installed_name(&name, filter) {
                        write_member(&Path::new(dest).join(member), &mut entry)?;
                        count += 1
                    }
                }
                ensure!(count > 0, "压缩包缺少指定组件");
            }
            fs::remove_file(archive)?;
            self.progress.lock().unwrap()["files"][index]["status"] = "已下载".into();
        }
        for pair in def["copies"].as_array().into_iter().flatten() {
            let from = pair[0].as_str().context("运行库复制来源无效")?;
            let to = PathBuf::from(pair[1].as_str().context("运行库复制目标无效")?);
            let mut src = stage.join(from);
            if !src.is_file() {
                src = self.root.join(from)
            }
            let dest = stage.join(&to);
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::copy(src, dest)?;
            files.insert(to);
        }
        for required in strings(&def["required"]) {
            ensure!(stage.join(required).is_file(), "缺少运行库文件 {required}")
        }
        self.check_cancel()?;
        let mut replaced = Vec::new();
        let mut installed = Vec::new();
        let result = (|| -> Result<()> {
            for relative in &files {
                let dest = self.root.join(relative);
                fs::create_dir_all(dest.parent().unwrap())?;
                ensure!(
                    dest.parent()
                        .unwrap()
                        .canonicalize()?
                        .starts_with(self.root.canonicalize()?),
                    "运行库目录已变化"
                );
                if dest.try_exists()? {
                    let backup = tmp.path().join("backup").join(relative);
                    fs::create_dir_all(backup.parent().unwrap())?;
                    fs::rename(&dest, &backup)?;
                    replaced.push((backup, dest.clone()));
                }
                fs::rename(stage.join(relative), &dest)?;
                installed.push(dest);
            }
            profile::save(
                &self.root.join(format!(".installed-{id}-20261127")),
                &json!(files),
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            for path in installed.into_iter().rev() {
                fs::remove_file(path)?
            }
            for (backup, path) in replaced.into_iter().rev() {
                fs::rename(backup, path)?
            }
            bail!("运行库配置失败：{error}")
        }
        Ok(())
    }
}
fn installed_name(name: &str, filter: &str) -> Option<String> {
    let base = name.rsplit('/').next()?;
    let lower = base.to_ascii_lowercase();
    let take = match filter {
        "all" => true,
        "quantize" => matches!(name, "llama-quantize.exe" | "llama-quantize-impl.dll"),
        "ffmpeg" => {
            return if name.starts_with("imageio_ffmpeg/binaries/") && lower.ends_with(".exe") {
                Some("ffmpeg.exe".into())
            } else if lower.contains("license") {
                Some(format!("ffmpeg-{base}"))
            } else {
                None
            }
        }
        "espeak" => {
            let member = name.strip_prefix("espeakng_loader/").unwrap_or(name);
            return (member == "espeak-ng.dll" || member.starts_with("espeak-ng-data/"))
                .then(|| member.to_owned());
        }
        "audio-base" => {
            lower.ends_with(".dll")
                || matches!(
                    base,
                    "audiocpp_cli.exe"
                        | "audiocpp_gguf.exe"
                        | "LICENSE"
                        | "kokoro_tts.json"
                        | "mira_tts.json"
                        | "zonos2.json"
                        | "zonos3.json"
                        | "minimax_h3.json"
                )
        }
        _ if base != name => false,
        _ if lower.starts_with("license") => true,
        "text" => {
            (lower.starts_with("ggml") && lower.ends_with(".dll"))
                || matches!(
                    lower.as_str(),
                    "llama.dll"
                        | "llama-server-impl.dll"
                        | "llama-common.dll"
                        | "libomp.dll"
                        | "mtmd.dll"
                        | "llama-server.exe"
                        | "build_info.txt"
                        | "third_party_licenses.txt"
                        | "unsloth_prebuilt_info.json"
                )
        }
        _ => {
            lower.ends_with(".dll")
                || lower.ends_with(".txt")
                || (filter == "sd" && name == "sd-cli.exe")
                || (filter == "audio" && name == "audiocpp_cli.exe")
        }
    };
    take.then(|| name.to_owned())
}

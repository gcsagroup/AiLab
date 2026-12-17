use crate::{
    profile,
    records::{self, page, safe_path, text},
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use regex::Regex;
use reqwest::{
    blocking::{Client, Response},
    header::{CONTENT_RANGE, LINK, RANGE},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use url::Url;
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
pub fn digest(v: &Value) -> String {
    hex::encode(Sha256::digest(v.to_string().as_bytes()))
}
const HF: &str = "https://huggingface.co";
const STARTERS: [&str; 14] = [
    "Qwen/Qwen2.5-0.5B-Instruct-GGUF",
    "unsloth/Qwen3.5-4B-GGUF",
    crate::qwen4::PUBLISHER,
    "ggml-org/gemma-4-E2B-it-GGUF",
    "unsloth/MiniMax-H3-Image-GGUF",
    "leejet/MiniMax-H3-GGUF",
    "Qwen/Qwen2.5-0.5B-Instruct",
    "HuggingFaceTB/SmolLM2-135M-Instruct",
    "EleutherAI/pythia-70m",
    "google/flan-t5-small",
    "allenai/OLMo-1B-hf",
    "microsoft/phi-1_5",
    "mistralai/Mistral-7B-Instruct-v0.3",
    "deepseek-ai/DeepSeek-R1-Distill-Qwen-1.5B",
];
fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(|h| {
            ["huggingface.co", "hf.co"]
                .iter()
                .any(|d| h == *d || h.ends_with(&format!(".{d}")))
        })
}
fn hash_like(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn repo(s: &str) -> Result<&str> {
    ensure!(
        s.split('/').count() <= 2
            && !s.contains("..")
            && !s.contains("--")
            && s.split('/').all(|p| !p.is_empty()
                && p.len() <= 96
                && p.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                && !p.starts_with(['.', '-'])
                && !p.ends_with(['.', '-'])),
        "模型 ID 无效"
    );
    Ok(s)
}
pub fn file_url(id: &str, rev: &str, file: &str) -> Result<Url> {
    let mut u = Url::parse(HF)?;
    u.path_segments_mut()
        .unwrap()
        .extend(repo(id)?.split('/'))
        .push("resolve")
        .push(rev)
        .extend(safe_path(file)?.split('/'));
    u.set_query(Some("download=true"));
    Ok(u)
}
fn family(path: &str) -> Option<&'static str> {
    let s = path.to_lowercase();
    let ext = s.rsplit('.').next()?;
    if s.contains("openvino") && matches!(ext, "xml" | "bin") {
        return Some("openvino");
    }
    if s.contains(".mlpackage/") || s.contains(".mlmodelc/") {
        return Some("coreml");
    }
    Some(match ext {
        "gguf" => "gguf",
        "safetensors" => "safetensors",
        "bin" | "pt" | "pth" | "ckpt" => "pytorch",
        "onnx" | "onnx_data" => "onnx",
        "h5" | "keras" | "tflite" => "tensorflow",
        "msgpack" => "flax",
        "mlmodel" | "mlpackage" | "mlmodelc" => "coreml",
        "ggml" => "ggml",
        _ => return None,
    })
}
struct Inner {
    finished: std::sync::Condvar,
    details: Mutex<HashMap<String, (Instant, Value)>>,
    client: Client,
    dir: PathBuf,
    catalog: PathBuf,
    plans: Mutex<HashMap<String, Value>>,
    active: Mutex<HashMap<String, Arc<AtomicBool>>>,
    mutations: Mutex<()>,
}
#[derive(Clone)]
pub struct Hub(Arc<Inner>);
impl Hub {
    pub fn new(profile: &Path, assets: &Path) -> Result<Self> {
        let client = Client::builder()
            .user_agent("GCSA-AiLab-Rust/3.0")
            .connect_timeout(Duration::from_secs(20))
            .timeout(None)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let dir = profile.join("official-models");
        fs::create_dir_all(dir.join("downloads"))?;
        fs::create_dir_all(dir.join("models"))?;
        let hub = Self(Arc::new(Inner {
            client,
            dir,
            catalog: assets.join("hf-language-repos.txt.gz"),
            plans: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            mutations: Mutex::new(()),
            finished: std::sync::Condvar::new(),
            details: Mutex::new(HashMap::new()),
        }));
        for mut j in records::list(&hub.0.dir.join("downloads"), "download", None)? {
            if matches!(text(&j, "status"), "queued" | "downloading") {
                j["status"] = "paused".into();
                hub.persist(&j)?
            }
        }
        Ok(hub)
    }
    fn fetch(&self, mut u: Url, offset: u64, metadata: bool) -> Result<Response> {
        for _ in 0..8 {
            ensure!(allowed(&u), "模型下载来源无效");
            let mut r = self
                .0
                .client
                .get(u.clone())
                .header("Accept-Encoding", "identity");
            if metadata {
                r = r.timeout(Duration::from_secs(35))
            }
            if u.host_str() == Some("huggingface.co") {
                if let Ok(token) = std::env::var("HF_TOKEN") {
                    r = r.bearer_auth(token)
                }
            }
            if offset != 0 {
                r = r.header(RANGE, format!("bytes={offset}-"))
            }
            let response = r
                .send()
                .map_err(|_| anyhow::anyhow!("无法连接 Hugging Face 官方来源。"))?;
            if response.status().is_redirection() {
                u = u.join(
                    response
                        .headers()
                        .get("location")
                        .context("下载重定向缺少地址")?
                        .to_str()?,
                )?;
                continue;
            }
            ensure!(
                response.status().is_success(),
                "Hugging Face 返回状态 {}",
                response.status()
            );
            return Ok(response);
        }
        bail!("下载重定向过多")
    }
    fn metadata(&self, u: Url) -> Result<(Value, Option<String>)> {
        let r = self.fetch(u, 0, true)?;
        let link = r
            .headers()
            .get(LINK)
            .and_then(|s| s.to_str().ok())
            .map(String::from);
        let mut bytes = vec![];
        r.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 32 * 1024 * 1024, "模型元数据过大");
        Ok((serde_json::from_slice(&bytes)?, link))
    }
    fn local(&self, q: &str, offset: usize) -> Result<Value> {
        let f = flate2::read::GzDecoder::new(fs::File::open(&self.0.catalog)?);
        let mut items = vec![];
        let mut next = None;
        let q = q.to_lowercase();
        if offset == 0 && crate::qwen4::PUBLISHER.to_lowercase().contains(&q) {
            items.push(crate::qwen4::PUBLISHER.to_owned());
        }
        for (i, s) in BufReader::new(f).lines().enumerate().skip(offset) {
            if items.len() == 50 {
                next = Some(format!("local-{i}"));
                break;
            }
            let s = s?;
            if s.to_lowercase().contains(&q) && !s.eq_ignore_ascii_case(crate::qwen4::PUBLISHER) {
                items.push(s)
            }
        }
        Ok(json!({"items":items,"next_cursor":next}))
    }
    fn search(&self, q: &str, cursor: &str) -> Result<Value> {
        if q.trim().is_empty() {
            return Ok(json!({"items":STARTERS,"next_cursor":null}));
        }
        if let Some(offset) = cursor.strip_prefix("local-") {
            return self.local(q, offset.parse()?);
        }
        let url = if cursor.is_empty() {
            let mut u = Url::parse(&format!("{HF}/api/models"))?;
            u.query_pairs_mut().extend_pairs([
                ("search", q),
                ("limit", "35"),
                ("sort", "downloads"),
                ("direction", "-1"),
                ("expand", "tags"),
            ]);
            u
        } else {
            ensure!(cursor.len() < 12000, "分页参数无效");
            let u = Url::parse(std::str::from_utf8(&URL_SAFE_NO_PAD.decode(cursor)?)?)?;
            ensure!(
                u.host_str() == Some("huggingface.co") && u.path() == "/api/models",
                "分页地址无效"
            );
            u
        };
        let (data, link) = match self.metadata(url) {
            Ok(v) => v,
            Err(_) if cursor.is_empty() => return self.local(q, 0),
            Err(e) => return Err(e),
        };
        let next = link.and_then(|l| {
            Regex::new(r#"<([^>]+)>;\s*rel="next""#)
                .unwrap()
                .captures(&l)
                .map(|c| URL_SAFE_NO_PAD.encode(&c[1]))
        });
        Ok(
            json!({"items":data.as_array().context("模型列表无效")?.iter().filter(|v|v["private"]!=true).filter_map(|v|v["id"].as_str()).collect::<Vec<_>>(),"next_cursor":next}),
        )
    }
    fn inspect(&self, id: &str, format: &str, choice: &str) -> Result<Value> {
        self.inspect_revision(id, format, choice, "main", None)
    }
    fn inspect_revision(
        &self,
        id: &str,
        format: &str,
        choice: &str,
        revision: &str,
        pin: Option<&Value>,
    ) -> Result<Value> {
        let id = repo(id)?;
        static LANGUAGE: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
            let mut releases: Value =
                serde_json::from_str(include_str!("../../app/hf/language-releases.json")).unwrap();
            let sources: Value =
                serde_json::from_str(include_str!("../../app/hf/language-sources.json")).unwrap();
            releases
                .as_object_mut()
                .unwrap()
                .extend(sources.as_object().unwrap().clone());
            releases
        });
        let direct_qwen4 = id.eq_ignore_ascii_case(crate::qwen4::GGUF_REPO);
        let language = LANGUAGE
            .get(
                if direct_qwen4 {
                    crate::qwen4::PUBLISHER
                } else {
                    id
                }
                .to_ascii_lowercase(),
            )
            .filter(|_| revision == "main");
        let want = matches!(format, "" | "gguf");
        let pinned = |l: &Value| {
            self.inspect_revision(
                text(l, "repo"),
                "gguf",
                if choice.is_empty() {
                    text(l, "filename")
                } else {
                    choice
                },
                text(l, "revision"),
                Some(l),
            )
        };
        if let Some(l) = language.filter(|l| {
            text(l, "repo").eq_ignore_ascii_case(id) && want && (choice.is_empty() || direct_qwen4)
        }) {
            return pinned(l);
        }
        let u = Url::parse(&format!(
            "{HF}/api/models/{id}/revision/{revision}?blobs=true"
        ))?;
        let key = u.to_string();
        let cached = self
            .0
            .details
            .lock()
            .unwrap()
            .get(&key)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(60))
            .map(|(_, v)| v.clone());
        let data = if let Some(data) = cached {
            data
        } else {
            match self.metadata(u) {
                Ok((data, _)) => {
                    let mut cache = self.0.details.lock().unwrap();
                    if cache.len() >= 8 {
                        if let Some(k) = cache.keys().next().cloned() {
                            cache.remove(&k);
                        }
                    }
                    cache.insert(key, (Instant::now(), data.clone()));
                    data
                }
                Err(e) => {
                    if let Some(l) = language.filter(|_| want) {
                        return pinned(l);
                    }
                    return Err(e);
                }
            }
        };
        let rev = text(&data, "sha");
        if pin.is_some() {
            ensure!(rev == revision, "固定的 GGUF 仓库版本不符");
        }
        ensure!(
            hash_like(rev, 40) || hash_like(rev, 64),
            "模型没有可固定的版本"
        );
        let siblings = data["siblings"].as_array().context("模型文件清单无效")?;
        let paths: Vec<_> = siblings.iter().map(|s| text(s, "rfilename")).collect();
        let mut formats: Vec<_> = [
            "gguf",
            "safetensors",
            "pytorch",
            "onnx",
            "tensorflow",
            "flax",
            "openvino",
            "coreml",
            "ggml",
        ]
        .into_iter()
        .filter(|f| paths.iter().any(|p| family(p) == Some(*f)))
        .collect();
        formats.extend(["snapshot", "file"]);
        if revision == "main" && !formats.contains(&"gguf") {
            let assets = crate::generation::upstream(id);
            if !assets.is_empty() || language.is_some() {
                formats.insert(0, "gguf");
                if want {
                    let release = if choice.is_empty() {
                        assets.first().copied()
                    } else {
                        assets.iter().copied().find(|v| v["path"] == choice)
                    };
                    let mut result = if let Some(asset) = release {
                        let mut result = self.inspect_revision(
                            text(asset, "repo"),
                            "gguf",
                            text(asset, "path"),
                            text(asset, "rev"),
                            None,
                        )?;
                        ensure!(
                            result["files"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|f| f["path"] == asset["path"]
                                    && f["sha256"] == asset["sha256"]),
                            "配方权重源已变化"
                        );
                        result["variants"] =
                            json!(assets.iter().map(|v| text(v, "path")).collect::<Vec<_>>());
                        result
                    } else {
                        pinned(language.context("请选择已发布的 GGUF 文件")?)?
                    };
                    result["formats"] = json!(formats);
                    return Ok(result);
                }
            }
        }
        let format = if format.is_empty() {
            formats[0]
        } else {
            format
        };
        ensure!(formats.contains(&format), "当前版本没有所选格式");
        let shard = Regex::new(r"(?i)^(.*)-(\d{5})-of-(\d{5})\.gguf$")?;
        let variants: Vec<_> = paths
            .iter()
            .copied()
            .filter(|p| {
                format == "file"
                    || (format == "gguf"
                        && family(p) == Some("gguf")
                        && (!direct_qwen4 || crate::qwen4::primary(p))
                        && !shard.captures(p).is_some_and(|m| &m[2] != "00001"))
            })
            .collect();
        let chosen = if !choice.is_empty() {
            ensure!(variants.contains(&choice), "所选文件不在固定版本内");
            choice
        } else {
            variants
                .iter()
                .copied()
                .find(|s| {
                    s.to_lowercase().contains("q4_k_m") && !s.to_lowercase().contains("mmproj")
                })
                .or_else(|| variants.first().copied())
                .unwrap_or("")
        };
        let mut selected = HashSet::new();
        if format == "gguf" {
            selected.insert(chosen.to_owned());
            if let Some(p) = pin
                .and_then(|l| l.get("projector"))
                .and_then(|p| p["path"].as_str())
            {
                ensure!(paths.contains(&p), "缺少配套的投影模型");
                selected.insert(p.to_owned());
            }
            if let Some(m) = shard.captures(chosen) {
                let count = m[3].parse::<usize>()?;
                ensure!((1..=10000).contains(&count), "分片数量无效");
                for i in 1..=count {
                    let name = format!("{}-{i:05}-of-{}.gguf", &m[1], &m[3]);
                    ensure!(paths.contains(&name.as_str()), "模型缺少分片 {name}");
                    selected.insert(name);
                }
            }
            let projectors: Vec<_> = paths
                .iter()
                .copied()
                .filter(|s| {
                    s.rsplit('/')
                        .next()
                        .unwrap_or("")
                        .to_lowercase()
                        .starts_with("mmproj")
                        && family(s) == Some("gguf")
                })
                .collect();
            let folder = |s: &str| {
                s.rsplit_once('/')
                    .map(|(_, b)| s.len() - b.len())
                    .unwrap_or(0)
            };
            let nearby: Vec<_> = projectors
                .iter()
                .copied()
                .filter(|s| s[..folder(s)] == chosen[..folder(chosen)])
                .collect();
            let candidates = if nearby.is_empty() {
                &projectors
            } else {
                &nearby
            };
            let suffix = Regex::new(r"(?i)[-_.](?:bf16|f32|f16|q\d+(?:_[a-z0-9]+)*)\.gguf$")?;
            if !pin.is_some_and(|p| p["projector"]["path"].is_string())
                && !chosen.to_lowercase().contains("mmproj")
                && candidates
                    .iter()
                    .map(|s| suffix.replace(&s.to_lowercase(), ".gguf").into_owned())
                    .collect::<HashSet<_>>()
                    .len()
                    == 1
            {
                if let Some(p) = candidates
                    .iter()
                    .find(|s| s.to_lowercase().contains("q8_0"))
                    .or_else(|| {
                        candidates
                            .iter()
                            .find(|s| s.to_lowercase().ends_with("f16.gguf"))
                    })
                    .or_else(|| candidates.first())
                {
                    selected.insert((*p).to_owned());
                }
            }
        }
        let mut files = vec![];
        let mut names = HashSet::new();
        let mut total = 0u64;
        for s in siblings {
            let name = text(s, "rfilename");
            let lower = name.to_lowercase();
            let docs = !lower.contains('/')
                && (lower.starts_with("license")
                    || lower.starts_with("notice")
                    || matches!(lower.as_str(), "readme" | "readme.md"));
            let wanted = match format {
                "file" => name == chosen,
                "snapshot" => true,
                "gguf" => docs || selected.contains(name),
                f => {
                    family(name) == Some(f)
                        || docs
                        || (family(name).is_none()
                            && [
                                ".json",
                                ".txt",
                                ".md",
                                ".yaml",
                                ".yml",
                                ".jinja",
                                ".jinja2",
                                ".model",
                                ".tiktoken",
                                ".spm",
                                ".vocab",
                                ".merges",
                            ]
                            .iter()
                            .any(|suffix| lower.ends_with(suffix)))
                }
            };
            if !wanted {
                continue;
            }
            safe_path(name)?;
            ensure!(names.insert(lower), "模型文件名冲突");
            let size = s["size"]
                .as_u64()
                .or_else(|| s["lfs"]["size"].as_u64())
                .context("模型文件大小未知")?;
            let sha = &s["lfs"]["sha256"];
            let oid = &s["blobId"];
            ensure!(
                if let Some(h) = sha.as_str() {
                    hash_like(h, 64)
                } else {
                    oid.as_str().is_some_and(|h| hash_like(h, 40))
                },
                "模型文件缺少摘要"
            );
            total = total.checked_add(size).context("模型体积无效")?;
            files.push(json!({"path":name,"size":size,"sha256":sha,"gitOid":oid,"url":file_url(id,rev,name)?.as_str()}));
        }
        if format == "gguf" {
            let mut extras = crate::components::sources(id, chosen)?;
            if let Some(recipe) = files
                .iter()
                .find(|f| f["path"] == chosen)
                .and_then(|f| crate::generation::identify(id, chosen, &f["sha256"]))
            {
                extras.extend(crate::generation::sources(recipe)?)
            }
            for f in extras {
                ensure!(
                    names.insert(text(&f, "path").to_lowercase()),
                    "组件路径重复"
                );
                total = total
                    .checked_add(f["size"].as_u64().context("缺少组件大小")?)
                    .context("模型过大")?;
                files.push(f)
            }
        }
        for name in &names {
            let mut p = Path::new(name);
            while let Some(parent) = p.parent() {
                ensure!(
                    !names.contains(&parent.to_string_lossy().replace('\\', "/")),
                    "文件与目录路径冲突"
                );
                p = parent;
            }
        }
        ensure!(!files.is_empty(), "文件清单为空");
        files.sort_by_key(|f| {
            if f["path"] == chosen {
                0
            } else if f["role"].is_string() || family(text(f, "path")).is_some() {
                1
            } else {
                2
            }
        });
        let plan = json!({"repoId":id,"revision":rev,"format":format,"filename":if chosen.is_empty(){None}else{Some(chosen)},"totalBytes":total,"files":files,"task":data["pipeline_tag"],"license":data["cardData"]["license"].as_str().unwrap_or("unknown")});
        let mut entry = catalog(&plan);
        if direct_qwen4 && format == "gguf" {
            entry["capability"] = "Qwen4-35B-A3B 本机文字与 PNG 试用。包含所选精度的全部分片、查找表和视觉投影。首次检查配置时按需安装独立运行库。内存有限时可选 UD-IQ2_XXS。".into();
        }
        if let Some(pin) = pin {
            if pin["filename"] == chosen {
                for part in pin["shards"].as_array().into_iter().flatten() {
                    ensure!(
                        files
                            .iter()
                            .any(|f| f["path"] == part["path"] && f["sha256"] == part["sha256"]),
                        "配套分片与已验证的发行清单不符"
                    );
                }
            }
            for p in [Some(pin), pin.get("projector")].into_iter().flatten() {
                let name = p["path"].as_str().unwrap_or(text(p, "filename"));
                if name == chosen || p["path"].is_string() {
                    ensure!(
                        files
                            .iter()
                            .any(|f| f["path"] == name && f["sha256"] == p["sha256"]),
                        "所选权重与已验证的发行清单不符"
                    )
                }
            }
        }
        entry["formats"] = json!(formats);
        entry["variants"] = json!(variants);
        entry["filename"] = plan["filename"].clone();
        entry["gated"] = data["gated"].clone();
        let key = text(&entry, "id").to_string();
        let mut plans = self.0.plans.lock().unwrap();
        if plans.len() >= 32 {
            if let Some(k) = plans.keys().next().cloned() {
                plans.remove(&k);
            }
        }
        plans.insert(key, plan);
        Ok(entry)
    }
    fn persist(&self, job: &Value) -> Result<()> {
        let id = text(job, "id");
        ensure!(records::valid_id(id, "download", 24), "下载编号无效");
        profile::save(
            &self.0.dir.join("downloads").join(format!("{id}.json")),
            job,
        )
    }
    pub fn record(&self, id: &str) -> Result<Value> {
        self.get(id)
    }
    pub fn remove_model(&self, mid: &str, p: &str) -> Result<()> {
        let _guard = self.0.mutations.lock().unwrap();
        ensure!(records::valid_id(mid, "hf", 24), "模型编号无效");
        let id = mid.replacen("hf-", "download-", 1);
        let row = self.get(&id)?;
        ensure!(
            row["projectId"] == p
                && row["registeredAt"].is_string()
                && !self.0.active.lock().unwrap().contains_key(&id),
            "模型仍在使用或不属于当前项目"
        );
        let root = self.0.dir.join("models");
        let dir = root.join(mid);
        if dir.try_exists()? {
            ensure!(
                !dir.symlink_metadata()?.is_symlink()
                    && dir.canonicalize()?.parent() == Some(root.canonicalize()?.as_path()),
                "模型目录已变化"
            );
            fs::remove_dir_all(dir)?
        }
        fs::remove_file(self.0.dir.join("downloads").join(format!("{id}.json")))?;
        Ok(())
    }
    fn get(&self, id: &str) -> Result<Value> {
        ensure!(records::valid_id(id, "download", 24), "下载编号无效");
        let j: Value = serde_json::from_slice(&fs::read(
            self.0.dir.join("downloads").join(format!("{id}.json")),
        )?)?;
        ensure!(
            j["id"] == id && j["modelId"] == id.replacen("download-", "hf-", 1),
            "下载记录无效"
        );
        Ok(j)
    }
    pub fn request(
        &self,
        method: &str,
        parts: &[&str],
        params: &HashMap<String, String>,
        req: &Value,
        runtime: &crate::runtime::Runtime,
    ) -> Result<Value> {
        let arg = |k: &str| params.get(k).map(String::as_str).unwrap_or("");
        let b = &req["body"];
        match (method, parts) {
            ("GET", ["model-catalog", "search"]) => self.search(arg("q"), arg("cursor")),
            ("GET", ["model-catalog"]) => {
                let item = if !arg("download").is_empty() {
                    catalog(&self.get(arg("download"))?)
                } else {
                    self.inspect(
                        if arg("repo").is_empty() {
                            STARTERS[0]
                        } else {
                            arg("repo")
                        },
                        arg("format"),
                        arg("filename"),
                    )?
                };
                Ok(page([item]))
            }
            ("GET", ["model-downloads"]) => Ok(page(
                records::list(
                    &self.0.dir.join("downloads"),
                    "download",
                    params.get("project_id").map(String::as_str),
                )?
                .iter()
                .filter(|j| j["hidden"] != true)
                .map(records::download),
            )),
            ("POST", ["model-downloads"]) => {
                let _guard = self.0.mutations.lock().unwrap();
                let project = text(b, "project_id");
                ensure!(
                    Regex::new(r"^project-[a-zA-Z0-9-]+$")?.is_match(project)
                        && !text(req, "idempotencyKey").is_empty(),
                    "无效的项目或下载请求"
                );
                let key = text(b, "catalog_id");
                ensure!(
                    hash_like(key, 64) && b["manifest_digest"] == key,
                    "模型清单已变化"
                );
                if let Some(mut j) =
                    records::list(&self.0.dir.join("downloads"), "download", Some(project))?
                        .into_iter()
                        .find(|v| v["manifestDigest"] == key)
                {
                    if j["hidden"] == true {
                        j["hidden"] = false.into();
                        self.persist(&j)?
                    }
                    return Ok(records::download(&j));
                }
                let mut j = self
                    .0
                    .plans
                    .lock()
                    .unwrap()
                    .get(key)
                    .cloned()
                    .context("请重新选择并核对文件清单。")?;
                let members: Vec<_> = j["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|f| text(f, "path"))
                    .collect();
                let identity = digest(&json!([
                    project,
                    j["repoId"],
                    j["revision"],
                    j["format"],
                    members
                ]));
                let id = format!("download-{}", &identity[..24]);
                ensure!(
                    fs2::available_space(&self.0.dir)?
                        > j["totalBytes"]
                            .as_u64()
                            .unwrap_or(0)
                            .saturating_add(64 << 20),
                    "磁盘空间不足"
                );
                for (k,v) in json!({"id":id,"modelId":format!("hf-{}",&identity[..24]),"projectId":project,"manifestDigest":key,"createdAt":now(),"status":"queued","downloadedBytes":0}).as_object().unwrap(){j[k]=v.clone()}
                self.persist(&j)?;
                self.start(j.clone())?;
                Ok(records::download(&j))
            }
            (_, ["model-downloads", id, ..]) => {
                let _guard = self.0.mutations.lock().unwrap();
                let mut j = self.get(id)?;
                ensure!(
                    arg("project_id").is_empty() || j["projectId"] == arg("project_id"),
                    "下载属于其他项目"
                );
                match (method, parts.get(2).copied()) {
                    ("GET", None) => Ok(records::download(&j)),
                    ("POST", Some("resume")) => {
                        if j["status"] != "completed" {
                            self.start(j.clone())?
                        }
                        Ok(records::download(&self.get(id)?))
                    }
                    ("POST", Some("cancel")) => {
                        let active = self.0.active.lock().unwrap();
                        if let Some(a) = active.get(*id) {
                            a.store(true, Ordering::Release);
                        }
                        let (active, _) = self
                            .0
                            .finished
                            .wait_timeout_while(active, Duration::from_secs(2), |a| {
                                a.contains_key(*id)
                            })
                            .unwrap();
                        let mut row = records::download(&self.get(id)?);
                        row["cancel_requested"] = active.contains_key(*id).into();
                        Ok(row)
                    }
                    ("POST", Some("models")) => {
                        ensure!(j["status"] == "completed", "请先完成下载");
                        for f in j["files"].as_array().context("文件清单无效")? {
                            verify(&self.model_path(&j, f)?, f)?
                        }
                        if j["registeredAt"].is_null() {
                            crate::components::prepare(&self.0.dir, &mut j, runtime)?;
                            j["registeredAt"] = now().into();
                            self.persist(&j)?
                        }
                        Ok(
                            json!({"id":j["modelId"],"name":records::download(&j)["name"],"project_id":j["projectId"],"format":j["format"],"status":"downloaded"}),
                        )
                    }
                    ("DELETE", None) => {
                        ensure!(
                            j["projectId"] == arg("project_id")
                                && !self.0.active.lock().unwrap().contains_key(*id),
                            "请先停止任务并选择当前项目"
                        );
                        if j["registeredAt"].is_string() {
                            j["hidden"] = true.into();
                            self.persist(&j)?
                        } else {
                            let root = self.0.dir.join("models");
                            let dir = root.join(text(&j, "modelId"));
                            if dir.exists() {
                                ensure!(
                                    dir.canonicalize()?.parent()
                                        == Some(root.canonicalize()?.as_path())
                                        && !dir.symlink_metadata()?.is_symlink(),
                                    "模型目录已变化"
                                );
                                fs::remove_dir_all(dir)?
                            }
                            fs::remove_file(
                                self.0.dir.join("downloads").join(format!("{id}.json")),
                            )?
                        }
                        Ok(json!({"deleted":true}))
                    }
                    _ => bail!("未知下载操作"),
                }
            }
            _ => bail!("无效的模型请求"),
        }
    }
    pub fn stop(&self) {
        for a in self.0.active.lock().unwrap().values() {
            a.store(true, Ordering::Release)
        }
    }
    fn start(&self, mut job: Value) -> Result<()> {
        let id = text(&job, "id").to_owned();
        let mut active = self.0.active.lock().unwrap();
        if active.contains_key(&id) {
            return Ok(());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        job["status"] = "downloading".into();
        job["error"] = Value::Null;
        self.persist(&job)?;
        active.insert(id.clone(), cancel.clone());
        let hub = self.clone();
        thread::spawn(move || {
            let result = hub.transfer(&mut job, &cancel);
            job["status"] = if result.is_ok() {
                "completed"
            } else if cancel.load(Ordering::Acquire) {
                "paused"
            } else {
                "failed"
            }
            .into();
            job["error"] = if job["status"] == "failed" {
                result.err().map(|e| e.to_string()).into()
            } else {
                Value::Null
            };
            job["currentFile"] = Value::Null;
            let mut active = hub.0.active.lock().unwrap();
            let _ = hub.persist(&job);
            active.remove(&id);
            hub.0.finished.notify_all();
        });
        Ok(())
    }
    fn model_path(&self, job: &Value, file: &Value) -> Result<PathBuf> {
        ensure!(
            records::valid_id(text(job, "modelId"), "hf", 24),
            "模型编号无效"
        );
        Ok(self
            .0
            .dir
            .join("models")
            .join(text(job, "modelId"))
            .join(safe_path(text(file, "path"))?))
    }
    fn transfer(&self, j: &mut Value, cancel: &AtomicBool) -> Result<()> {
        let mut completed = 0u64;
        let files = j["files"].as_array().context("文件清单无效")?.clone();
        for (i, f) in files.iter().enumerate() {
            let name = text(f, "path");
            let target = self.model_path(j, f)?;
            let parent = target.parent().unwrap();
            fs::create_dir_all(parent)?;
            let root = self
                .0
                .dir
                .join("models")
                .canonicalize()?
                .join(text(j, "modelId"));
            ensure!(
                parent.canonicalize()?.starts_with(&root),
                "模型路径包含链接"
            );
            let part = self
                .0
                .dir
                .join("downloads")
                .join(format!("{}.{i}.part", text(j, "id")));
            for path in [&target, &part] {
                if let Ok(m) = path.symlink_metadata() {
                    ensure!(m.is_file() && !m.is_symlink(), "模型文件路径无效")
                }
            }
            j["currentFile"] = name.into();
            let size = f["size"].as_u64().context("文件大小无效")?;
            if !target.is_file() || verify(&target, f).is_err() {
                let mut attempts = 0;
                loop {
                    ensure!(!cancel.load(Ordering::Acquire), "下载已取消");
                    let result = (|| -> Result<()> {
                        let mut offset = part.metadata().map(|m| m.len()).unwrap_or(0);
                        if offset >= size && part.is_file() {
                            if offset == size && verify(&part, f).is_ok() {
                                return Ok(());
                            }
                            fs::File::create(&part)?;
                            offset = 0;
                        }
                        let mut response =
                            self.fetch(Url::parse(text(f, "url"))?, offset, false)?;
                        if response.status().as_u16() == 206 {
                            let range = response
                                .headers()
                                .get(CONTENT_RANGE)
                                .context("下载范围缺失")?
                                .to_str()?;
                            ensure!(
                                range.starts_with(&format!("bytes {offset}-")),
                                "断点续传范围无效"
                            )
                        } else {
                            offset = 0
                        }
                        let mut output = fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .append(offset > 0)
                            .truncate(offset == 0)
                            .open(&part)?;
                        let mut received = offset;
                        let mut last = Instant::now();
                        let mut buf = vec![0; 256 * 1024];
                        loop {
                            ensure!(!cancel.load(Ordering::Acquire), "下载已取消");
                            let n = response.read(&mut buf)?;
                            if n == 0 {
                                break;
                            }
                            received += n as u64;
                            ensure!(received <= size, "文件超过清单大小");
                            output.write_all(&buf[..n])?;
                            j["downloadedBytes"] = (completed + received).into();
                            if last.elapsed() > Duration::from_millis(350) {
                                self.persist(j)?;
                                last = Instant::now()
                            }
                        }
                        output.sync_all()?;
                        drop(output);
                        verify(&part, f)
                    })();
                    if result.is_ok() {
                        break;
                    }
                    attempts += 1;
                    if attempts == 3 || cancel.load(Ordering::Acquire) {
                        result?
                    }
                    thread::sleep(Duration::from_millis(350));
                }
                fs::rename(&part, &target)?;
            }
            completed = completed.checked_add(size).context("文件总量无效")?;
            j["downloadedBytes"] = completed.into();
            j["files"][i]["verified"] = true.into();
            j["files"][i]["verification"] = if f["sha256"].is_string() {
                "sha256"
            } else {
                "sha1"
            }
            .into();
            self.persist(j)?;
        }
        Ok(())
    }
}
fn catalog(j: &Value) -> Value {
    let files:Vec<_>=j["files"].as_array().into_iter().flatten().map(|f|json!({"path":f["path"],"size":f["size"],"sha256":f["sha256"],"gitOid":f["gitOid"],"url":f["url"]})).collect();
    let key = digest(&json!([j["repoId"], j["revision"], j["format"], files]));
    json!({"id":key,"manifest_digest":key,"repo":j["repoId"],"name":j["repoId"],"revision":j["revision"],"format":j["format"],
        "license":j["license"],"total_bytes":j["totalBytes"],"source_url":format!("{HF}/{}/tree/{}",text(j,"repoId"),text(j,"revision")),"network_scope":"从 Hugging Face 官方来源下载。","capability":"下载并核验模型文件。","files":files})
}
#[cfg(test)]
mod qwen4_catalog {
    use super::*;
    use crate::qwen4::{GGUF_REPO, PUBLISHER};

    #[test]
    fn qwen4_release_plan_and_integrity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let hub = Hub::new(dir.path(), dir.path())?;
        let releases: Value =
            serde_json::from_str(include_str!("../../app/hf/language-sources.json"))?;
        let pin = &releases[PUBLISHER.to_lowercase()];
        let rev = text(pin, "revision");
        let key =
            |repo: &str, rev: &str| format!("{HF}/api/models/{repo}/revision/{rev}?blobs=true");
        let seed = |repo: &str, rev: &str, data: Value| {
            hub.0
                .details
                .lock()
                .unwrap()
                .insert(key(repo, rev), (Instant::now(), data));
        };
        let file =
            |path: &str, sha: &str| json!({"rfilename":path,"size":1024,"lfs":{"sha256":sha}});
        let dummy = "b".repeat(64);
        seed(
            PUBLISHER,
            "main",
            json!({"sha":"a".repeat(40),"siblings":[file("model.safetensors",&dummy)]}),
        );
        let mut data = json!({"sha":rev,"siblings":[file(text(pin,"filename"),text(pin,"sha256")),
            file(text(&pin["shards"][0],"path"),text(&pin["shards"][0],"sha256")),
            file("MTP/dflash-Qwen4-35B-A3B-Q4_K_M.gguf",&dummy), file("mmproj-BF16.gguf",&dummy),
            file("mmproj-F16.gguf", text(&pin["projector"],"sha256"))]});
        seed(GGUF_REPO, rev, data.clone());
        let entry = hub.inspect(PUBLISHER, "", "")?;
        assert_eq!(entry["repo"], GGUF_REPO);
        assert_eq!(entry["revision"], rev);
        assert_eq!(entry["variants"], json!([pin["filename"]]));
        assert_eq!(entry["files"].as_array().unwrap().len(), 3);
        assert!(hub.inspect(GGUF_REPO, "gguf", "mmproj-F16.gguf").is_err());
        assert_eq!(
            hub.inspect(PUBLISHER, "safetensors", "")?["repo"],
            PUBLISHER
        );
        data["siblings"][1]["lfs"]["sha256"] = dummy.into();
        seed(GGUF_REPO, rev, data.clone());
        assert!(hub.inspect(PUBLISHER, "gguf", "").is_err());
        data["siblings"].as_array_mut().unwrap().remove(1);
        seed(GGUF_REPO, rev, data);
        assert!(hub.inspect(PUBLISHER, "gguf", "").is_err());
        Ok(())
    }
}
fn verify(path: &Path, f: &Value) -> Result<()> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    ensure!(Some(size) == f["size"].as_u64(), "文件大小校验失败");
    if let Some(sha) = f["sha256"].as_str() {
        let mut h = Sha256::new();
        std::io::copy(&mut file, &mut h)?;
        ensure!(hex::encode(h.finalize()) == sha, "SHA-256 校验失败")
    } else {
        let mut h = sha1::Sha1::new();
        h.update(format!("blob {size}\0"));
        std::io::copy(&mut file, &mut h)?;
        ensure!(
            hex::encode(h.finalize()) == text(f, "gitOid"),
            "Git 文件摘要不匹配"
        )
    }
    Ok(())
}

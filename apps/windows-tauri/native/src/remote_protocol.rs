//! Client for the existing AiLab executor v1. Only this process handles the bearer token.
use crate::records::{text, valid_id};
use anyhow::{bail, ensure, Context, Result};
use reqwest::{
    blocking::{Client, RequestBuilder},
    redirect::Policy,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    time::Duration,
};

const CHUNK: u64 = 1024 * 1024;
pub fn valid_sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

// Match remote.protocol.encode (sorted keys, UTF-8, Python's two-digit exponent).
pub fn digest(v: &Value) -> String {
    fn write(v: &Value, out: &mut String) {
        match v {
            Value::Object(obj) => {
                let mut keys: Vec<_> = obj.keys().collect();
                keys.sort_unstable();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',')
                    }
                    out.push_str(&serde_json::to_string(k).unwrap());
                    out.push(':');
                    write(&obj[k], out);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (i, x) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',')
                    }
                    write(x, out);
                }
                out.push(']');
            }
            Value::Number(n) if n.is_f64() => {
                let formatted = format!("{:?}", n.as_f64().unwrap());
                if let Some((m, e)) = formatted.split_once('e') {
                    out.push_str(&format!("{m}e{:+03}", e.parse::<i32>().unwrap()));
                } else {
                    out.push_str(&formatted)
                }
            }
            _ => out.push_str(&v.to_string()),
        }
    }
    let mut s = String::new();
    write(v, &mut s);
    hex::encode(Sha256::digest(s.as_bytes()))
}

pub fn origin(raw: &str, transport: &str) -> Result<String> {
    let s = raw.strip_suffix('/').unwrap_or(raw).to_ascii_lowercase();
    ensure!(
        s.len() <= 2048
            && s.is_ascii()
            && !s.contains(['\\', '@', '#', '?', '%'])
            && s.bytes().all(|c| c.is_ascii_graphic()),
        "地址包含无效字符"
    );
    let u = url::Url::parse(&s).context("节点地址无效")?;
    let host = u.host_str().context("缺少服务地址")?;
    let base = u.origin().ascii_serialization();
    ensure!(
        s == base
            || (u.scheme() == "https" && s == format!("{base}:443"))
            || s == "http://127.0.0.1:80",
        "只填写协议、主机和端口，请勿包含路径或凭据"
    );
    if transport == "loopback_http" {
        ensure!(
            u.scheme() == "http"
                && host == "127.0.0.1"
                && u.port_or_known_default().is_some_and(|p| p > 0)
                && s.starts_with("http://127.0.0.1:"),
            "HTTP 仅允许 127.0.0.1 和明确端口"
        );
    } else {
        ensure!(
            transport == "https" && u.scheme() == "https" && u.port() != Some(0),
            "远程连接需要 HTTPS"
        );
        if let Some(url::Host::Domain(domain)) = u.host() {
            ensure!(
                domain.len() <= 253
                    && domain.split('.').all(|p| !p.is_empty()
                        && p.len() <= 63
                        && !p.starts_with('-')
                        && !p.ends_with('-')
                        && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')),
                "域名无效"
            );
        }
    }
    Ok(if transport == "loopback_http" {
        s
    } else {
        base
    })
}

pub struct Executor {
    http: Client,
    base: String,
    token: String,
    id: String,
    transport: String,
    scope: String,
}
impl Executor {
    pub fn new(target: &Value, token: String) -> Result<Self> {
        let id = text(target, "executor_id");
        let transport = text(target, "transport");
        ensure!(
            valid_id(id, "executor", 32)
                && (32..=512).contains(&token.len())
                && token.bytes().all(|b| b.is_ascii_graphic()),
            "执行器编号或凭据无效"
        );
        let base = origin(text(target, "origin"), transport)?;
        let http = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            base: format!("{base}/executor/v1"),
            token,
            id: id.into(),
            transport: transport.into(),
            scope: format!("{transport}_protocol_only").replace("loopback_http_", "loopback_"),
        })
    }
    fn send(&self, builder: RequestBuilder, limit: u64) -> Result<Vec<u8>> {
        let res = builder
            .bearer_auth(&self.token)
            .header("X-AILab-Executor", &self.id)
            .send()
            .map_err(|_| {
                anyhow::anyhow!("无法连接执行服务，请检查地址、SSH 隧道或 HTTPS 证书。")
            })?;
        let status = res.status();
        if !status.is_success() {
            match status.as_u16() {
                300..=399 => bail!("执行服务重定向已拒绝，请使用最终地址。"),
                401 | 403 => bail!("执行服务拒绝身份验证，请核对编号和访问凭据。"),
                404 => bail!("执行服务未找到此接口或原执行记录。"),
                409 => bail!("执行器身份、输入摘要或任务状态冲突，请重新核实。"),
                _ => bail!("执行服务拒绝了请求（HTTP {}）。", status.as_u16()),
            }
        }
        let mut raw = Vec::new();
        res.take(limit + 1)
            .read_to_end(&mut raw)
            .context("读取节点响应失败")?;
        ensure!(raw.len() as u64 <= limit, "节点响应超过大小限制");
        Ok(raw)
    }
    fn json(&self, b: RequestBuilder) -> Result<Value> {
        let v: Value =
            serde_json::from_slice(&self.send(b, 2 * CHUNK)?).context("执行服务响应格式无效")?;
        ensure!(v.is_object(), "节点未返回有效记录");
        Ok(v)
    }
    pub fn get(&self, path: &str) -> Result<Value> {
        self.json(self.http.get(format!("{}{path}", self.base)))
    }
    pub fn post(&self, path: &str, payload: &Value, key: &str) -> Result<Value> {
        self.json(
            self.http
                .post(format!("{}{path}", self.base))
                .header("Idempotency-Key", key)
                .json(payload),
        )
    }
    pub fn verify(&self, v: &Value) -> Result<()> {
        ensure!(
            v["executor_id"] == self.id
                && v["validation_scope"] == self.scope
                && (v["transport"] == self.transport
                    || (v["transport"].is_null() && self.transport == "loopback_http")),
            "节点身份或传输方式与登记信息不一致"
        );
        Ok(())
    }
    pub fn identity(&self) -> Result<Value> {
        let v = self.get("/identity")?;
        self.verify(&v)?;
        ensure!(
            v["protocol_version"] == 1 && v["network_remote_ready"] == (self.transport == "https"),
            "执行协议版本或验证范围不一致"
        );
        Ok(v)
    }
    pub fn probe(&self, identity: &Value) -> Result<Value> {
        let source = text(&identity["adapters"]["nvidia-text"], "source_code_digest");
        ensure!(valid_sha(source), "该节点未安装 NVIDIA 文本执行器。");
        let v = self.get("/adapters/nvidia-text/probe")?;
        ensure!(
            v["source_code_digest"] == source && v["ready"].is_boolean(),
            "设备探测与节点代码身份不一致"
        );
        Ok(v)
    }
    pub fn upload(
        &self,
        source: &mut File,
        item: &Value,
        mut progress: impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        let sha = text(item, "sha256");
        let size = item["size"].as_u64().context("文件长度缺失")?;
        ensure!(
            valid_sha(sha) && size <= 2 * 1024 * CHUNK && source.metadata()?.len() == size,
            "输入文件不匹配"
        );
        self.identity()?;
        let path = format!("/blobs/{sha}");
        let mut status = self.get(&path)?;
        let mut offset = status["offset"]
            .as_u64()
            .filter(|x| *x <= size)
            .context("续传位置不正确")?;
        ensure!(
            status["sha256"] == sha && (status["size"].is_null() || status["size"] == size),
            "节点文件声明冲突"
        );
        source.seek(SeekFrom::Start(offset))?;
        while status["complete"] == false {
            progress(offset)?;
            self.identity()?;
            let mut chunk = vec![0; CHUNK.min(size - offset) as usize];
            source.read_exact(&mut chunk)?;
            let next = offset + chunk.len() as u64;
            status = self.json(
                self.http
                    .put(format!("{}{path}?size={size}&offset={offset}", self.base))
                    .body(chunk),
            )?;
            ensure!(
                status["offset"] == next && (next > offset || status["complete"] == true),
                "节点续传位置不一致"
            );
            offset = next;
        }
        ensure!(
            status["complete"] == true
                && status["sha256"] == sha
                && status["size"] == size
                && offset == size,
            "文件未通过远端校验"
        );
        progress(size)
    }
    pub fn download(
        &self,
        id: &str,
        manifest: &str,
        index: usize,
        item: &Value,
        file: &mut File,
    ) -> Result<()> {
        let mut hasher = Sha256::new();
        let mut offset = 0;
        let size = item["size"].as_u64().context("缺少文件大小")?;
        while offset < size {
            let bytes=self.send(self.http.get(format!("{}/attempts/{id}/artifacts/{index}?manifest_sha256={manifest}&offset={offset}&limit={CHUNK}",self.base)),CHUNK)?;
            offset += bytes.len() as u64;
            ensure!(!bytes.is_empty() && offset <= size, "接收长度与清单不符");
            hasher.update(&bytes);
            file.write_all(&bytes)?;
        }
        ensure!(
            hex::encode(hasher.finalize()) == item["sha256"],
            "接收文件的 SHA-256 校验失败"
        );
        file.sync_all()?;
        Ok(())
    }
}

pub fn payload(snapshot: &Value) -> Value {
    json!({"snapshot":snapshot,"snapshot_sha256":digest(snapshot)})
}

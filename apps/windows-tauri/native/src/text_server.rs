use crate::{process::engine_command, records::text};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::Path,
    process::{Child, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

fn schema(example: &Value, depth: usize) -> Result<Value> {
    ensure!(depth < 49, "模板最多支持 48 层");
    Ok(match example {
        Value::Object(fields) => {
            let mut props = json!({});
            for (k, v) in fields {
                props[k] = schema(v, depth + 1)?
            }
            json!({"type":"object","properties":props,"required":fields.keys().collect::<Vec<_>>(),"additionalProperties":false})
        }
        Value::Array(list) => {
            let mut variants = vec![];
            for v in list {
                let s = schema(v, depth + 1)?;
                if !variants.contains(&s) {
                    variants.push(s)
                }
            }
            let items = match variants.len() {
                0 => json!({}),
                1 => variants.remove(0),
                _ => json!({"anyOf":variants}),
            };
            json!({"type":"array","items":items})
        }
        v => {
            json!({"type":match v{Value::String(_)=>"string",Value::Bool(_)=>"boolean",Value::Number(n) if n.is_f64()=>"number",Value::Number(_)=>"integer",_=>"null"}})
        }
    })
}
pub fn output_schema(cfg: &Value) -> Result<Value> {
    let input = cfg["output_template"]
        .as_str()
        .context("请填写 JSON 模板")?;
    ensure!(input.len() <= 131072, "JSON 模板过长");
    let template: Value = serde_json::from_str(input).context("JSON 模板无效")?;
    ensure!(
        template.is_object() || template.is_array(),
        "模板最外层需要是对象或数组"
    );
    schema(&template, 1)
}
fn satisfies(v: &Value, s: &Value) -> bool {
    if let Some(variants) = s["anyOf"].as_array() {
        return variants.iter().any(|variant| satisfies(v, variant));
    }
    match text(s, "type") {
        "object" => v.as_object().is_some_and(|o| {
            s["properties"].as_object().is_some_and(|fields| {
                o.len() == fields.len()
                    && fields
                        .iter()
                        .all(|(k, t)| o.get(k).is_some_and(|v| satisfies(v, t)))
            })
        }),
        "array" => v
            .as_array()
            .is_some_and(|items| items.iter().all(|v| satisfies(v, &s["items"]))),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        "string" => v.is_string(),
        "null" => v.is_null(),
        _ => true,
    }
}
pub fn required(cfg: &Value) -> bool {
    cfg["pipeline"] == crate::qwen4::PIPELINE
        || cfg["structured_output"] == true
        || cfg["prefix_cache"] == true
        || !text(cfg, "system_prompt").trim().is_empty()
        || cfg["speculative_types"].is_string()
}
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
pub struct Session {
    _server: Server,
    _stage: Option<tempfile::TempDir>,
    client: Client,
    address: String,
    key: String,
    load_ms: f64,
}
impl Session {
    pub fn open(exe: &Path, plan: &Value, cancel: &AtomicBool) -> Result<Self> {
        let cfg = &plan["effective"];
        let device = text(cfg, "device_id");
        let qwen4 = cfg["pipeline"] == crate::qwen4::PIPELINE;
        let fit = qwen4 && device != "cpu";
        let ctx = cfg["context_limit"].as_u64().unwrap_or(4096);
        let batch = cfg["prefill_step_size"].as_u64().unwrap_or(512).min(ctx);
        let key = uuid::Uuid::new_v4().to_string();
        let stage = if device == "cpu" {
            Some(tempfile::tempdir()?)
        } else {
            None
        };
        let worker = if let Some(stage) = &stage {
            crate::process::cpu_tool(exe, stage.path())?
        } else {
            exe.to_owned()
        };
        let exe = worker.as_path();
        let mut cmd = engine_command(exe)?;
        cmd.current_dir(exe.parent().unwrap()).args([
            "--model",
            text(plan, "file"),
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--api-key",
            &key,
            "--no-ui",
            "--offline",
            "--no-warmup",
            "--perf",
            "--parallel",
            "1",
            "--ctx-size",
            &ctx.to_string(),
            "--batch-size",
            &batch.to_string(),
            "--ubatch-size",
            &batch.to_string(),
            "--device",
            if device == "cpu" { "none" } else { device },
            "--gpu-layers",
            if device == "cpu" {
                "0"
            } else if fit {
                "auto"
            } else {
                "all"
            },
            "--fit",
            if fit { "on" } else { "off" },
        ]);
        if qwen4 {
            cmd.args(["--jinja", "--reasoning-format", "deepseek"]);
        }
        if device == "cpu" {
            let threads = cfg["cpu_threads"].as_u64().unwrap_or(4).to_string();
            cmd.args([
                "--no-mmproj-offload",
                "--threads",
                &threads,
                "--threads-batch",
                &threads,
            ]);
        }
        if let Some(projector) = plan["components"]["projector"].as_str() {
            cmd.args(["--mmproj", projector]);
        }
        if cfg["prefix_cache"] == true {
            cmd.args([
                "--cache-prompt",
                "--cache-ram",
                "256",
                "--slot-prompt-similarity",
                "0",
            ]);
        } else {
            cmd.args(["--no-cache-prompt", "--cache-ram", "0"]);
        }
        let cache = match text(cfg, "kv_precision") {
            "q4" => "q4_0",
            "q8" => "q8_0",
            _ => "f16",
        };
        cmd.args(["--cache-type-k", cache, "--cache-type-v", cache]);
        if cache != "f16" {
            cmd.args(["--flash-attn", "on"]);
        }
        cmd.args([
            "--spec-type",
            cfg["speculative_types"].as_str().unwrap_or("none"),
        ]);
        if let Some(extra) = cfg["speculative_arguments"].as_array() {
            cmd.args(extra.iter().filter_map(Value::as_str));
        }
        if let Some(file) = cfg["speculative_model"].as_str() {
            cmd.args(["--spec-draft-model", file]);
        }
        let mut server = Server(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        );
        let (tx, rx) = mpsc::channel();
        let logs: [Box<dyn Read + Send>; 2] = [
            Box::new(server.0.stdout.take().unwrap()),
            Box::new(server.0.stderr.take().unwrap()),
        ];
        for stream in logs {
            let tx = tx.clone();
            thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let lower = line.to_lowercase();
                    if lower.contains("listening on") {
                        if let Some((_, port)) = lower.split_once("127.0.0.1:") {
                            if let Ok(p) = port
                                .chars()
                                .take_while(char::is_ascii_digit)
                                .collect::<String>()
                                .parse::<u16>()
                            {
                                let _ = tx.send(p);
                            }
                        }
                    }
                }
            });
        }
        drop(tx);
        let start = Instant::now();
        // Older GPUs may compile kernels during the first load of this model.
        let startup = Duration::from_secs(if qwen4 { 600 } else { 240 });
        let port = loop {
            ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
            ensure!(start.elapsed() < startup, "语言服务启动超时");
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(p) => break p,
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("语言服务未能加载模型"),
                _ => {}
            }
        };
        let address = format!("http://127.0.0.1:{port}");
        let client = Client::builder().no_proxy().build()?;
        loop {
            ensure!(
                !cancel.load(Ordering::Acquire) && start.elapsed() < startup,
                "模型加载已取消或超时"
            );
            if client
                .get(format!("{address}/health"))
                .bearer_auth(&key)
                .timeout(Duration::from_secs(1))
                .send()
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            ensure!(server.0.try_wait()?.is_none(), "语言服务已退出");
            thread::sleep(Duration::from_millis(100));
        }
        Ok(Self {
            _server: server,
            _stage: stage,
            client,
            address,
            key,
            load_ms: start.elapsed().as_secs_f64() * 1000.,
        })
    }
    pub fn run(
        &mut self,
        plan: &Value,
        cancel: &AtomicBool,
        mut event: impl FnMut(Value) -> Result<()>,
    ) -> Result<String> {
        let cfg = &plan["effective"];
        let input = &plan["input"];
        let client = self.client.clone();
        let address = self.address.clone();
        let key = self.key.clone();
        event(json!({"type":"timing","model_load_ms":std::mem::take(&mut self.load_ms)}))?;
        let mut messages = vec![];
        if let Some(system) = cfg["system_prompt"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            messages.push(json!({"role":"system","content":system}));
        }
        let prompt = &input["prompt"];
        let media = &plan["material"];
        if let Some(file) = media["path"].as_str() {
            let bytes = fs::read(file)?;
            ensure!(bytes.len() <= 128 << 20, "素材过大");
            ensure!(media["kind"] == "image", "此服务入口需要 PNG 图片");
            messages.push(json!({"role":"user","content":[{"type":"image_url","image_url":{"url":format!("data:image/png;base64,{}",STANDARD.encode(bytes))}},{"type":"text","text":prompt}]}));
        } else {
            messages.push(json!({"role":"user","content":prompt}));
        }
        let mut body = json!({"messages":messages,"stream":true,"stream_options":{"include_usage":true},"max_tokens":cfg["max_tokens"],"seed":cfg["seed"],"stop":cfg["stop"],"temperature":cfg["temperature"],"top_p":cfg["top_p"],"cache_prompt":cfg["prefix_cache"]==true});
        let output = if cfg["structured_output"] == true {
            let schema = output_schema(cfg)?;
            body["response_format"] = json!({"type":"json_schema","json_schema":{"name":"result","strict":true,"schema":schema}});
            Some(schema)
        } else {
            None
        };
        let qwen4 = cfg["pipeline"] == crate::qwen4::PIPELINE;
        if qwen4 {
            // Qwen4 rejects reasoning_effort="none". The template uses a
            // boolean for on/off and its own effort default when left unset.
            if cfg["thinking"] == "disabled" || output.is_some() {
                body["chat_template_kwargs"] = json!({"enable_thinking":false});
            } else if cfg["thinking"] == "enabled" {
                body["chat_template_kwargs"] = json!({"enable_thinking":true});
            }
        } else if cfg["thinking"] == "disabled" || output.is_some() {
            body["chat_template_kwargs"] = json!({"enable_thinking":false});
            body["reasoning_effort"] = "none".into();
        }
        let (tx, rx) = mpsc::sync_channel(128);
        thread::spawn(move || {
            let result = (|| -> Result<()> {
                let res = client
                    .post(format!("{address}/v1/chat/completions"))
                    .bearer_auth(key)
                    .timeout(Duration::from_secs(7200))
                    .json(&body)
                    .send()?
                    .error_for_status()?;
                for line in BufReader::new(res).lines() {
                    let line = line?;
                    if let Some(s) = line.strip_prefix("data:") {
                        let s = s.trim();
                        if s == "[DONE]" {
                            return Ok(());
                        }
                        tx.send(Ok(Some(serde_json::from_str::<Value>(s)?)))
                            .map_err(|_| anyhow::anyhow!("任务已结束"))?;
                    }
                }
                Ok(())
            })();
            let _ = tx.send(result.map(|_| None).map_err(|e| e.to_string()));
        });
        let mut result = String::new();
        let mut has_reasoning = false;
        let mut finished = false;
        loop {
            ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(Some(data))) => {
                    let c = &data["choices"][0];
                    if qwen4 {
                        if let Some(s) = c["delta"]["reasoning_content"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                        {
                            if !has_reasoning && result.is_empty() {
                                event(json!({"type":"first_token"}))?;
                            }
                            has_reasoning = true;
                            event(json!({"type":"reasoning","text":s}))?;
                        }
                    }
                    if let Some(s) = c["delta"]["content"].as_str() {
                        if !s.is_empty() {
                            if !has_reasoning && result.is_empty() {
                                event(json!({"type":"first_token"}))?
                            }
                            result.push_str(s);
                            event(json!({"type":"bytes","hex":hex::encode(s)}))?;
                        }
                    }
                    if c["finish_reason"].is_string() {
                        finished = true
                    }
                    if let Some(u) = data["usage"].as_object() {
                        let mut e = json!({"type":"metrics"});
                        e.as_object_mut().unwrap().extend(u.clone());
                        if cfg["prefix_cache"] == true {
                            if let Some(n) = data["usage"]["prompt_tokens_details"]["cached_tokens"]
                                .as_u64()
                                .or_else(|| data["timings"]["cache_n"].as_u64())
                            {
                                e["cached_prompt_tokens"] = n.into();
                            }
                        }
                        event(e)?
                    }
                    if let Some(t) = data["timings"].as_object() {
                        let mut e = json!({"type":"timing"});
                        for (key, out) in [
                            ("prompt_n", "prefill_tokens"),
                            ("prompt_ms", "prefill_ms"),
                            ("predicted_ms", "decode_ms"),
                            ("predicted_per_second", "decode_tokens_per_second"),
                            ("cache_n", "cached_prompt_tokens"),
                        ] {
                            if let Some(v) = t.get(key) {
                                e[out] = v.clone()
                            }
                        }
                        event(e)?;
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => bail!("语言服务请求失败：{e}"),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => bail!("语言服务连接中断"),
            }
        }
        ensure!(finished, "语言生成未完成");
        ensure!(
            !has_reasoning || !result.trim().is_empty(),
            "Qwen4 尚未输出最终回答。请增加最大生成长度，或将思考模式设为关闭。"
        );
        if let Some(s) = output {
            ensure!(
                satisfies(
                    &serde_json::from_str(&result).context("生成的 JSON 未完成，请增加输出长度")?,
                    &s
                ),
                "生成内容与 JSON 模板不匹配"
            );
        }
        Ok(result)
    }
}

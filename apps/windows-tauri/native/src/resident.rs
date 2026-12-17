use crate::{process, records::text};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub enum Backend {
    Native(Session),
    Http(crate::text_server::Session),
}
pub struct Host {
    pub identity: String,
    pub owner: String,
    pub backend: Backend,
}
impl Host {
    pub fn open(plan: &Value, identity: String, owner: &str, cancel: &AtomicBool) -> Result<Self> {
        let exe = Path::new(text(plan, "exe"));
        let backend = if crate::text_server::required(&plan["effective"]) {
            Backend::Http(crate::text_server::Session::open(
                &exe.with_file_name("llama-server.exe"),
                plan,
                cancel,
            )?)
        } else {
            Backend::Native(Session::open(
                exe,
                serde_json::json!({"action":"preload","model":plan["file"],"runtime":plan["effective"]}),
            )?)
        };
        Ok(Self {
            identity,
            owner: owner.to_owned(),
            backend,
        })
    }
}
pub struct Session {
    child: Child,
    input: ChildStdin,
    replies: mpsc::Receiver<Result<Value, String>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Session {
    pub fn open(exe: &Path, message: Value) -> Result<Self> {
        let mut child = process::engine_command(exe)?
            .current_dir(exe.parent().context("执行器路径无效")?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (tx, rx) = mpsc::sync_channel(128);
        let out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        thread::spawn(move || {
            let _ = std::io::copy(&mut err, &mut std::io::sink());
        });
        thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let v = line
                    .map_err(|e| e.to_string())
                    .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string()));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let mut handle = Self {
            input: child.stdin.take().unwrap(),
            child,
            replies: rx,
        };
        handle.write(&message)?;
        let start = Instant::now();
        loop {
            if let Some(v) = handle.read()? {
                if v["type"] == "ready" {
                    break;
                }
            }
            ensure!(start.elapsed() < Duration::from_secs(180), "模型加载超时")
        }
        Ok(handle)
    }
    fn write(&mut self, message: &Value) -> Result<()> {
        writeln!(self.input, "{message}")?;
        self.input.flush()?;
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Value>> {
        match self.replies.recv_timeout(Duration::from_millis(90)) {
            Ok(Ok(v)) => {
                ensure!(v["type"] != "error", "{}", text(&v, "message"));
                Ok(Some(v))
            }
            Ok(Err(e)) => bail!("模型服务响应无效：{e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(_) => bail!("模型进程已退出"),
        }
    }
    pub fn run(
        &mut self,
        request: &Value,
        cancel: &AtomicBool,
        mut event: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        self.write(request)?;
        loop {
            ensure!(!cancel.load(Ordering::Acquire), "试用已取消");
            if let Some(v) = self.read()? {
                if v["type"] == "request_complete" {
                    return Ok(());
                }
                event(v)?
            }
        }
    }
}

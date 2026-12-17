use anyhow::{bail, Context, Result};
use std::{
    fs::File,
    io::{Read, Write},
    mem,
    os::windows::{
        io::{AsRawHandle, FromRawHandle},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_ALREADY_EXISTS},
    System::{JobObjects::*, Threading::CreateMutexW},
    UI::WindowsAndMessaging::*,
};

pub const TITLE: &str = "GCSA AI Lab · Windows UI 预览版";
// GPU backend discovery may compile driver shaders before a CPU-only CLI
// reads its model. Present the CPU backend and the CLI's DLLs in one directory.
pub fn cpu_tool(exe: &Path, dir: &Path) -> Result<std::path::PathBuf> {
    let filename = exe.file_name().context("缺少执行器名称")?;
    let implementation = format!("{}-impl.dll", exe.file_stem().unwrap().to_string_lossy());
    for entry in std::fs::read_dir(exe.parent().context("执行器目录无效")?)? {
        let entry = entry?;
        let name = entry.file_name();
        let n = name.to_string_lossy().to_ascii_lowercase();
        if name == filename
            || n == implementation
            || matches!(
                n.as_str(),
                "llama.dll"
                    | "ggml.dll"
                    | "ggml-base.dll"
                    | "llama-common.dll"
                    | "libomp.dll"
                    | "mtmd.dll"
                    | "stable-diffusion.dll"
                    | "libwebp.dll"
                    | "libsharpyuv.dll"
                    | "libwebpmux.dll"
                    | "webm.dll"
            )
            || n.starts_with("ggml-cpu-") && n.ends_with(".dll")
        {
            let target = dir.join(name);
            std::fs::hard_link(entry.path(), &target)
                .or_else(|_| std::fs::copy(entry.path(), target).map(|_| ()))?;
        }
    }
    Ok(dir.join(filename))
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn instance() -> Result<Option<File>> {
    unsafe {
        let h = CreateMutexW(
            std::ptr::null(),
            0,
            wide("Local\\org.gcsa.ailab.rust.windows-ui").as_ptr(),
        );
        if h.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let handle = File::from_raw_handle(h);
        if exists {
            let hwnd = FindWindowW(std::ptr::null(), wide(TITLE).as_ptr());
            if !hwnd.is_null() {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
            Ok(None)
        } else {
            Ok(Some(handle))
        }
    }
}

// The host joins the job before starting WebView2 or any engine. All child
// processes are covered from creation, including their subprocesses.
pub fn job() -> Result<File> {
    unsafe {
        let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if h.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let handle = File::from_raw_handle(h);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as _,
            mem::size_of_val(&limits) as _,
        ) == 0
            || AssignProcessToJobObject(
                handle.as_raw_handle(),
                windows_sys::Win32::System::Threading::GetCurrentProcess(),
            ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(handle)
    }
}

pub fn probe(exe: &Path, args: &[&str], input: Option<&str>) -> Result<String> {
    let mut child = engine_command(exe)?
        .args(args)
        .current_dir(exe.parent().context("执行器路径无效")?)
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("无法启动 {}", exe.display()))?;
    let mut stdin = child.stdin.take().unwrap();
    if let Some(data) = input {
        let _ = writeln!(stdin, "{data}");
    }
    drop(stdin);
    fn collect(stream: impl Read + Send + 'static) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            stream.take(8 * 1024 * 1024).read_to_end(&mut bytes)?;
            Ok(bytes)
        })
    }
    let out = collect(child.stdout.take().unwrap());
    let err = collect(child.stderr.take().unwrap());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("执行器响应超时");
        }
        thread::sleep(Duration::from_millis(30));
    };
    let mut bytes = out
        .join()
        .map_err(|_| anyhow::anyhow!("读取执行结果失败"))??;
    bytes.extend(
        err.join()
            .map_err(|_| anyhow::anyhow!("读取执行日志失败"))??,
    );
    if !status.success() {
        bail!("执行器退出码 {:?}", status.code())
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn engine_command(exe: &Path) -> Result<Command> {
    let mut cmd = Command::new(exe);
    cmd.creation_flags(0x08000000).env_clear();
    for k in [
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "LOCALAPPDATA",
        "USERPROFILE",
        "ProgramData",
        "SystemDrive",
    ] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    let parent = exe.parent().context("执行器路径无效")?;
    let system =
        std::path::PathBuf::from(std::env::var_os("SystemRoot").context("缺少 Windows 根目录")?)
            .join("System32");
    let mut dirs = vec![parent.to_owned()];
    if let Some(family) = parent.ancestors().find(|p| {
        p.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| matches!(n, "text" | "diffusion" | "audio"))
    }) {
        let name = family.file_name().unwrap();
        let local = std::path::PathBuf::from(
            std::env::var_os("LOCALAPPDATA").context("无法读取本地缓存目录")?,
        )
        .join("GCSA-AiLab-UI-Preview");
        let cache = local.join("engines").join(
            if exe
                .file_name()
                .is_some_and(|s| s.eq_ignore_ascii_case("ffmpeg.exe"))
            {
                std::ffi::OsStr::new("ffmpeg")
            } else {
                name
            },
        );
        for (dir, keys) in [
            ("temp", &["TEMP", "TMP"][..]),
            ("local", &["LOCALAPPDATA"]),
            ("roaming", &["APPDATA"]),
            ("cache", &["XDG_CACHE_HOME"]),
        ] {
            let path = cache.join(dir);
            std::fs::create_dir_all(&path)?;
            for key in keys {
                cmd.env(key, &path);
            }
        }
        if name == "text" {
            cmd.env("LLAMA_CACHE", cache.join("cache"));
        }
        if parent
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("cuda"))
        {
            dirs.push(family.join("cuda-runtime"));
            let cuda = local.join("cuda-cache").join(name);
            std::fs::create_dir_all(&cuda)?;
            cmd.env("CUDA_CACHE_PATH", cuda);
        }
    }
    dirs.push(system);
    cmd.env("PATH", std::env::join_paths(dirs)?);
    Ok(cmd)
}
pub fn execute(
    exe: &Path,
    args: &[String],
    dir: &Path,
    input: Option<&serde_json::Value>,
    cancel: &std::sync::atomic::AtomicBool,
    mut event: impl FnMut(serde_json::Value) -> Result<()>,
) -> Result<()> {
    use std::{
        io::{BufRead, BufReader},
        sync::{atomic::Ordering, mpsc},
    };
    anyhow::ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
    let mut child = engine_command(exe)?
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("无法启动 {}", exe.display()))?;
    let mut stdin = child.stdin.take().unwrap();
    if let Some(v) = input {
        if let Err(e) = writeln!(stdin, "{v}") {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }
    }
    drop(stdin);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (sender, lines) = mpsc::sync_channel(128);
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let err = thread::spawn(move || {
        let mut tail = Vec::new();
        let mut input = stderr;
        let mut buf = [0; 4096];
        while let Ok(n) = input.read(&mut buf) {
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 8192 {
                tail.drain(..tail.len() - 8192);
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    });
    let result = (|| -> Result<()> {
        loop {
            anyhow::ensure!(!cancel.load(Ordering::Acquire), "任务已取消");
            match lines.recv_timeout(Duration::from_millis(80)) {
                Ok(line) => {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) {
                        if v["type"] == "error" {
                            bail!("{}", v["message"].as_str().unwrap_or("执行器报错"))
                        }
                        event(v)?
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    })();
    drop(lines);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let _ = reader.join();
    let error = err.join().unwrap_or_default();
    result?;
    anyhow::ensure!(status.success(), "执行器退出 {}：{}", status, error.trim());
    Ok(())
}

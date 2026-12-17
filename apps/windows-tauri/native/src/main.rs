#![windows_subsystem = "windows"]
mod components;
mod diffusion_graph;
mod environment;
mod generation;
mod hub;
mod image_size;
mod imports;
mod library;
mod mira;
mod process;
mod profile;
mod qwen4;
mod records;
mod remote;
mod remote_protocol;
mod resident;
mod runtime;
mod sefi;
mod service;
mod speculative;
mod tasks;
#[cfg(test)]
mod tests;
mod text_server;
mod weights;
mod workflow;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use service::Service;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tauri::{Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use webview2_com::{
    take_pwstr, Microsoft::Web::WebView2::Win32::*, PermissionRequestedEventHandler,
    ProcessFailedEventHandler, WebMessageReceivedEventHandler,
};
use windows_core::{Interface, HSTRING, PWSTR};

fn argument(key: &str) -> Option<String> {
    std::env::args()
        .skip(1)
        .find_map(|a| a.strip_prefix(key).map(String::from))
}
type Services<'a> = State<'a, Arc<Service>>;
fn local(window: &WebviewWindow) -> Result<()> {
    let u = window.url()?;
    anyhow::ensure!(
        window.label() == "main"
            && u.host_str() == Some("tauri.localhost")
            && matches!(u.path(), "/" | "/index.html")
            && matches!(u.scheme(), "http" | "https"),
        "无效的工作台窗口"
    );
    Ok(())
}
fn pretty(e: impl std::fmt::Display) -> String {
    e.to_string()
}
#[tauri::command]
async fn pick_asset(
    window: WebviewWindow,
    services: Services<'_>,
    kind: String,
) -> Result<Value, String> {
    local(&window).map_err(pretty)?;
    let s = services.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let dialog = rfd::FileDialog::new().set_parent(&window);
        let path = match kind.as_str() {
            "dataset" => dialog.set_title("选择远程训练数据").add_filter("SFT 数据集", &["jsonl"]).pick_file(),
            "material" => dialog
                .set_title("选择输入素材")
                .add_filter("图片或音频素材", &["png", "wav"])
                .pick_file(),
            "imatrix" => dialog
                .set_title("选择源模型的重要性矩阵")
                .add_filter("重要性矩阵", &["gguf", "dat"])
                .pick_file(),
            "model-file" => dialog
                .set_title("选择 GGUF 模型文件")
                .add_filter("GGUF 模型", &["gguf"])
                .pick_file(),
            "model-directory" => dialog.set_title("选择模型目录").pick_folder(),
            "work-export" => dialog.set_title("选择作品导出目录").pick_folder(),
            _ => return Err("无效的文件选择请求".into()),
        };
        let Some(path) = path else {
            return Ok(Value::Null);
        };
        if kind != "work-export" {
            return Ok(json!({"path":path}));
        }
        let key = uuid::Uuid::new_v4().to_string();
        let mut grants = s.grants.lock().unwrap();
        if grants.len() >= 128 {
            if let Some(k) = grants.keys().next().cloned() {
                grants.remove(&k);
            }
        }
        grants.insert(key.clone(), path.clone());
        Ok(json!({"path":path,"grant_id":key}))
    })
    .await
    .map_err(pretty)?
}
#[tauri::command]
async fn runtime(
    window: WebviewWindow,
    services: Services<'_>,
    action: String,
    component: Option<String>,
) -> Result<Value, String> {
    local(&window).map_err(pretty)?;
    let s = services.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<Value, String> {
        match action.as_str() {
            "status" => (),
            "cancel" => s.runtime.cancel(component.as_deref()),
            "choose-directory" => {
                if let Some(p) = rfd::FileDialog::new()
                    .set_parent(&window)
                    .set_title("选择已有的 AiLab 程序或运行库目录")
                    .pick_folder()
                {
                    s.runtime.select(Some(&p)).map_err(pretty)?
                }
            }
            "reset-directory" => s.runtime.select(None).map_err(pretty)?,
            "prepare" => s
                .runtime
                .ensure(component.as_deref().unwrap_or(""))
                .map_err(pretty)?,
            _ => return Err("未知运行库操作".into()),
        }
        Ok(s.runtime.status())
    })
    .await
    .map_err(pretty)?
}
#[tauri::command]
async fn workbench(
    window: WebviewWindow,
    services: Services<'_>,
    action: String,
    payload: Value,
) -> Result<Value, String> {
    local(&window).map_err(pretty)?;
    if action != "workbench" {
        return Err("无效的工作台请求".into());
    }
    let s = services.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = (|| -> Result<Value> {
            if payload["method"] == "POST" && payload["path"] == "/environment/export" {
                let dest = if s.smoke.is_some() {
                    Some(s.profile.join("environment-smoke.json"))
                } else {
                    rfd::FileDialog::new()
                        .set_parent(&window)
                        .set_title("保存环境诊断摘要")
                        .add_filter("JSON 诊断摘要", &["json"])
                        .set_file_name(format!(
                            "AiLab-环境诊断-{}.json",
                            chrono::Local::now().format("%Y%m%d-%H%M%S")
                        ))
                        .save_file()
                };
                return s.export_report(records::text(&payload["body"], "id"), dest.as_deref());
            }
            s.request(&payload)
        })();
        match result {
            Ok(data) => json!({"ok":true,"data":{"handled":true,"data":data}}),
            Err(e) => {
                json!({"ok":false,"error":{"code":"MODEL_SERVICE","message":format!("{e:#}")}})
            }
        }
    })
    .await
    .map_err(pretty)
}
#[tauri::command]
fn smoke_done(app: tauri::AppHandle, services: Services<'_>, result: Value) -> Result<(), String> {
    let file = services.smoke.as_ref().ok_or("当前没有进行验收")?;
    let passed =
        result["passed"] == true && result["failures"].as_array().is_none_or(Vec::is_empty);
    profile::save(file, &result).map_err(pretty)?;
    app.exit(if passed { 0 } else { 1 });
    Ok(())
}
fn webview_handlers(window: &WebviewWindow) -> Result<()> {
    let app = window.app_handle().clone();
    window.with_webview(move |view| unsafe {
        let install = (|| -> windows_core::Result<()> {
            let web = view.controller().CoreWebView2()?;
            let mut token = 0;
            web.add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                    let (Some(sender), Some(args)) = (sender, args) else {
                        return Ok(());
                    };
                    let mut source = PWSTR::null();
                    args.Source(&mut source)?;
                    if !matches!(
                        take_pwstr(source).as_str(),
                        "http://tauri.localhost/" | "https://tauri.localhost/"
                    ) {
                        return Ok(());
                    }
                    let mut raw = PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut raw).is_err() {
                        return Ok(());
                    }
                    let message =
                        serde_json::from_str::<Value>(&take_pwstr(raw)).unwrap_or_default();
                    let Some(id) = message["ailabFile"].as_u64() else {
                        return Ok(());
                    };
                    let path = (|| -> windows_core::Result<String> {
                        let objects = args
                            .cast::<ICoreWebView2WebMessageReceivedEventArgs2>()?
                            .AdditionalObjects()?;
                        let file = objects.GetValueAtIndex(0)?.cast::<ICoreWebView2File>()?;
                        let mut path = PWSTR::null();
                        file.Path(&mut path)?;
                        Ok(take_pwstr(path))
                    })()
                    .ok();
                    sender.PostWebMessageAsJson(&HSTRING::from(
                        json!({"type":"ailab-file","id":id,"path":path}).to_string(),
                    ))
                })),
                &mut token,
            )?;
            web.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(|_, a| {
                    if let Some(a) = a {
                        a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let exited = app.clone();
            web.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, a| {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED;
                    if let Some(a) = a {
                        a.ProcessFailedKind(&mut kind)?
                    }
                    if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    {
                        exited.exit(1)
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            Ok(())
        })();
        if let Err(e) = install {
            if let Some(s) = app.try_state::<Arc<Service>>() {
                if let Some(p) = &s.smoke {
                    let _ = profile::save(p, &json!({"error":e.to_string()}));
                }
            }
            app.exit(1);
        }
    })?;
    Ok(())
}
fn smoke_script(assets: &Path) -> Result<String> {
    let args: Vec<_> = std::env::args().collect();
    let (file, params) = if let Some(kind) = argument("--smoke-gguf-trial=") {
        anyhow::ensure!(
            matches!(kind.as_str(), "text" | "image" | "video" | "audio"),
            "验收类型无效"
        );
        (
            "smoke-gguf-trial.cjs",
            Some(vec![
                json!(kind),
                json!(argument("--smoke-family=")),
                json!(argument("--smoke-steps=").and_then(|s| s.parse::<u32>().ok())),
                json!(argument("--smoke-device=")),
                json!(argument("--smoke-image-size=")),
                json!(argument("--smoke-image-count=").and_then(|s| s.parse::<u32>().ok())),
            ]),
        )
    } else if args.iter().any(|s| s == "--smoke-model-download") {
        (
            "smoke-model-download.cjs",
            Some(vec![json!(args.iter().any(|s| s == "--smoke-small-gguf"))]),
        )
    } else if args.iter().any(|s| s == "--smoke-ai-assistance") {
        ("smoke-ai-assistance.cjs", None)
    } else {
        ("smoke.cjs", None)
    };
    let mut script = fs::read_to_string(assets.join(file))?
        .trim()
        .trim_end_matches(';')
        .to_string();
    if let Some(args) = params {
        script = format!(
            "({script})({})",
            args.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(",")
        )
    }
    Ok(format!("addEventListener('DOMContentLoaded',async()=>{{const failures=[];const report=result=>window.__TAURI_INTERNALS__.invoke('smoke_done',{{result:{{...result,failures}}}});try{{await report(await ({script}));}}catch(e){{await report({{error:String(e),passed:false}})}}}},{{once:true}});"))
}
fn run(smoke: Option<PathBuf>) -> Result<()> {
    let _instance = if smoke.is_none() {
        let Some(lock) = process::instance()? else {
            return Ok(());
        };
        Some(lock)
    } else {
        None
    };
    let job = process::job().context("无法启用 Windows 子进程退出保护")?;
    std::mem::forget(job);
    let exe = std::env::current_exe()?;
    let mut resources = exe.parent().unwrap().join("resources");
    if smoke.is_some() {
        if let Some(root) = argument("--smoke-resources=") {
            resources = PathBuf::from(root)
        }
    }
    let profile = match &smoke {
        Some(p) => p.parent().context("缺少验收目录")?.join("smoke-profile"),
        None => PathBuf::from(std::env::var_os("APPDATA").context("未找到用户数据目录")?)
            .join("GCSA-AiLab-UI-Preview"),
    };
    fs::create_dir_all(&profile)?;
    let assets = resources.join("app");
    let state = Arc::new(Service::new(
        profile.clone(),
        assets.clone(),
        smoke.clone(),
    )?);
    let marker = profile.join("webview2-migration-v1.json");
    let mut init = include_str!("bridge.js").to_owned();
    if !marker.is_file() && !profile.join("Local Storage/leveldb/CURRENT").is_file() {
        profile::save(&marker, &json!({"keys":0}))?
    }
    if !marker.is_file() {
        let values = profile::legacy_storage(&profile)?;
        init.push_str(&format!("\nif (location.hostname==='tauri.localhost') {{const rows=Object.entries({values});for(const [k,v] of rows) if(localStorage.getItem(k)===null)localStorage.setItem(k,v);window.__TAURI_INTERNALS__.invoke('migration_done',{{count:rows.length}});}}"));
    }
    if smoke.is_some() {
        init.push('\n');
        init.push_str(&smoke_script(&assets)?)
    }
    let closing = state.clone();
    let app = tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            workbench,
            runtime,
            pick_asset,
            smoke_done,
            migration_done
        ])
        .setup(move |app| {
            let window =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title(process::TITLE)
                    .inner_size(1440., 960.)
                    .min_inner_size(480., 640.)
                    .visible(smoke.is_none())
                    .data_directory(profile.join("WebView2"))
                    .disable_drag_drop_handler()
                    .initialization_script(init)
                    .on_navigation(|u| {
                        matches!(u.host_str(), Some("tauri.localhost"))
                            && matches!(u.path(), "/" | "/index.html")
                            || u.as_str() == "about:blank"
                    })
                    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                    .on_download(|_, _| false)
                    .build()?;
            webview_handlers(&window)?;
            Ok(())
        })
        .build(tauri::generate_context!())?;
    app.run(move |_, ev| {
        if matches!(
            ev,
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
        ) {
            closing.hub.stop();
            closing.tasks.stop();
            closing.runtime.cancel(None)
        }
    });
    Ok(())
}
#[tauri::command]
fn migration_done(services: Services<'_>, window: WebviewWindow, count: u64) -> Result<(), String> {
    local(&window).map_err(pretty)?;
    profile::save(
        &services.profile.join("webview2-migration-v1.json"),
        &json!({"keys":count}),
    )
    .map_err(pretty)
}
fn main() {
    let smoke = argument("--smoke-result=").map(PathBuf::from);
    if let Err(e) = run(smoke.clone()) {
        let message = format!("{e:#}");
        if let Some(path) = smoke {
            let _ = profile::save(&path, &json!({"error":message,"passed":false}));
        } else {
            rfd::MessageDialog::new()
                .set_title("AiLab 启动失败")
                .set_description(message)
                .set_level(rfd::MessageLevel::Error)
                .show();
        }
        std::process::exit(1)
    }
}

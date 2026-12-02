mod files;
mod geo;
mod har;
#[cfg(target_os = "macos")]
mod macos_network;
#[cfg(target_os = "macos")]
mod macos_proxy;
mod mobile;
mod preferences;
mod renderer;
mod replay;
mod updates;

use crate::{App, assets, router, serve};
use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, Response, StatusCode, header},
    response::IntoResponse,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::run_return::EventLoopExtRunReturn,
    window::WindowBuilder,
};
use tower::ServiceExt;
use wry::{NewWindowResponse, WebViewBuilder};

#[cfg(windows)]
use wry::WebViewBuilderExtWindows;

#[cfg(target_os = "macos")]
const PAGE: &str = "librium://localhost/";
#[cfg(windows)]
const PAGE: &str = "https://librium.localhost/";
#[cfg(target_os = "macos")]
const PLATFORM: &str = "darwin";
#[cfg(windows)]
const PLATFORM: &str = "win32";

const SCRIPT: &str = include_str!("bridge.js");
const MAX_PAYLOAD: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
struct Message {
    id: String,
    command: String,
    args: Vec<Value>,
}

enum DesktopEvent {
    Reply(String, Result<Value>),
    CoreStopped,
    Smoke(Result<()>),
    HeldCount(u64),
    #[cfg(target_os = "macos")]
    ProxyIssue(String),
}

pub fn launch() -> Result<()> {
    let result = run();
    if let Err(error) = &result
        && !std::env::args_os().any(|arg| arg == "--desktop-smoke")
        && std::env::var("LIBRIUM_HEADLESS").as_deref() != Ok("1")
    {
        rfd::MessageDialog::new()
            .set_title("Librium")
            .set_description(format!("{error:#}"))
            .set_level(rfd::MessageLevel::Error)
            .show();
    }
    result
}

fn run() -> Result<()> {
    #[cfg(windows)]
    wry::webview_version()
        .context("Install the Microsoft Edge WebView2 Runtime, then restart Librium")?;
    let runtime = tokio::runtime::Runtime::new()?;
    let mut event_loop = EventLoopBuilder::<DesktopEvent>::with_user_event().build();
    let core_events = event_loop.create_proxy();
    let (ready, started) = tokio::sync::oneshot::channel();
    let core = runtime.spawn(async move {
        let result = serve(|app| {
            let _ = ready.send(app.clone());
        })
        .await;
        let _ = core_events.send_event(DesktopEvent::CoreStopped);
        result
    });
    let app = match runtime.block_on(started) {
        Ok(app) => app,
        Err(_) => return runtime.block_on(core)?,
    };

    let mobile = Arc::new(mobile::Mobile::new(&app)?);
    #[cfg(target_os = "macos")]
    let system_proxy = {
        let events = event_loop.create_proxy();
        macos_proxy::SystemProxy::new(app.clone(), move |issue| {
            let _ = events.send_event(DesktopEvent::ProxyIssue(issue));
        })
    };
    let mut core = Some(core);
    let mut shutdown = || {
        let Some(core) = core.take() else {
            return Ok(());
        };
        #[cfg(target_os = "macos")]
        runtime.block_on(system_proxy.close());
        runtime.block_on(mobile.disable());
        app.stop.notify_one();
        runtime.block_on(core)?
    };
    let result = (|| {
        let smoke = std::env::args_os().any(|arg| arg == "--desktop-smoke");
        let visible = !smoke && std::env::var("LIBRIUM_HEADLESS").as_deref() != Ok("1");
        let mut builder = WindowBuilder::new()
            .with_title("Librium")
            .with_inner_size(LogicalSize::new(1540, 980))
            .with_min_inner_size(LogicalSize::new(1040, 680))
            .with_visible(visible);
        if visible
            && let Some(bounds) = preferences::window_bounds(&app.data_dir)
            && event_loop.available_monitors().any(|monitor| {
                let position = monitor.position().to_logical::<f64>(monitor.scale_factor());
                let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
                bounds.x < position.x + size.width - 100.0
                    && bounds.x + bounds.width > position.x + 100.0
                    && bounds.y < position.y + size.height - 100.0
                    && bounds.y + bounds.height > position.y + 100.0
            })
        {
            builder = builder
                .with_inner_size(LogicalSize::new(bounds.width, bounds.height))
                .with_position(LogicalPosition::new(bounds.x, bounds.y));
        }
        let window = builder.build(&event_loop)?;

        let events = event_loop.create_proxy();
        let routes = router(app.clone());
        let replay_client = replay::client(&app)?;
        let renderer = Arc::new(renderer::Renderer::open(&app.data_dir)?);
        let fixture = if smoke {
            Some(runtime.block_on(smoke_fixture(&app))?)
        } else {
            None
        };
        let bridge = format!(
            "{SCRIPT}\nlibriumBridge({}, {}, {});",
            json!(PLATFORM),
            json!(fixture),
            json!(
                std::env::var("LIBRIUM_LANG")
                    .ok()
                    .filter(|value| matches!(value.as_str(), "en" | "ru"))
            ),
        );
        let response_renderer = renderer.clone();
        let handle = runtime.handle().clone();
        let desktop = Arc::new(Desktop {
            app: app.clone(),
            routes,
            replay_client,
            mobile: mobile.clone(),
            preferences: tokio::sync::Mutex::new(()),
            geo: geo::Geo::new(app.data_dir.join("ipinfo-cache.json"))?,
            uploads: har::Uploads::default(),
            renderer,
            updates: updates::Updates::default(),
            #[cfg(target_os = "macos")]
            system_proxy: system_proxy.clone(),
        });
        #[cfg(windows)]
        let mut context = wry::WebContext::new(Some(app.data_dir.join("WebView")));
        #[cfg(windows)]
        let builder = WebViewBuilder::new_with_web_context(&mut context).with_https_scheme(true);
        #[cfg(target_os = "macos")]
        let builder = WebViewBuilder::new();
        let builder = builder
            .with_background_color((30, 30, 30, 255))
            .with_initialization_script_for_main_only(bridge, true)
            .with_navigation_handler(is_page)
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_permission_handler(|_| wry::PermissionResponse::Deny)
            .with_custom_protocol("librium".into(), move |_, request| {
                let mut response = Response::builder()
                    .header(header::CACHE_CONTROL, "no-store")
                    .header("x-content-type-options", "nosniff");
                match assets::FILES
                    .iter()
                    .find(|(path, _, _)| request.uri().path() == *path)
                {
                    Some((_, media_type, contents)) if request.method() == Method::GET => {
                        response = response.header(header::CONTENT_TYPE, *media_type);
                        let body = if request.uri().path() == "/" {
                            let settings = json!(response_renderer.snapshot()).to_string().replace('<', "\\u003c");
                            let data = format!(r#"<script type="application/json" id="librium-preferences">{settings}</script>"#);
                            Cow::Owned(contents.replacen("<!-- renderer-settings -->", &data, 1).into_bytes())
                        } else {
                            Cow::Borrowed(contents.as_bytes())
                        };
                        response.body(body)
                    }
                    _ => response
                        .status(StatusCode::NOT_FOUND)
                        .body(Cow::Borrowed(&[][..])),
                }
                .expect("static desktop response")
            })
            .with_ipc_handler(move |request| {
                if !is_page(request.uri().to_string()) || request.body().len() > MAX_PAYLOAD {
                    return;
                }
                let Ok(message) = serde_json::from_str::<Message>(request.body()) else {
                    return;
                };
                if smoke && message.command == "smoke" {
                    let result = match message.args.as_slice() {
                        [Value::Null] => Ok(()),
                        [Value::String(error)] => Err(anyhow::anyhow!("{error}")),
                        _ => Err(anyhow::anyhow!("Invalid desktop smoke reply")),
                    };
                    let _ = events.send_event(DesktopEvent::Smoke(result));
                    return;
                }
                if message.command == "heldCount" {
                    if let [count] = message.args.as_slice()
                        && let Some(count) = count.as_u64()
                    {
                        let _ = events.send_event(DesktopEvent::HeldCount(count));
                    }
                    let _ = events.send_event(DesktopEvent::Reply(message.id, Ok(Value::Null)));
                    return;
                }
                let (events, desktop) = (events.clone(), desktop.clone());
                handle.spawn(async move {
                    let result = dispatch(&desktop, &message.command, &message.args).await;
                    let _ = events.send_event(DesktopEvent::Reply(message.id, result));
                });
            })
            .with_url("librium://localhost/");
        let webview = builder.build(&window)?;
        if let Some(address) = std::env::args()
            .skip(1)
            .find_map(|arg| arg.strip_prefix("--phone-lan=").map(str::to_owned))
            && !smoke
        {
            runtime.block_on(mobile.enable(
                &app,
                &address,
                std::env::var("LIBRIUM_LANG").as_deref() == Ok("ru"),
            ))?;
        }
        let mut smoke_result = if smoke {
            Some(Err(anyhow::anyhow!("Desktop smoke timed out")))
        } else {
            None
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut held_before = 0;
        let mut cleanup = Ok(());
        event_loop.run_return(|event, _, control| {
            if matches!(event, Event::LoopDestroyed) {
                if visible && let Err(error) = preferences::save_bounds(&app.data_dir, &window) {
                    eprintln!("Librium window bounds: {error:#}");
                }
                cleanup = shutdown();
                if let Err(error) = &cleanup {
                    eprintln!("Librium shutdown: {error:#}");
                }
                return;
            }
            if smoke && std::time::Instant::now() >= deadline {
                *control = ControlFlow::Exit;
                return;
            }
            if smoke {
                *control = ControlFlow::WaitUntil(deadline);
            }
            match event {
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                }
                | Event::UserEvent(DesktopEvent::CoreStopped) => *control = ControlFlow::Exit,
                Event::UserEvent(DesktopEvent::Reply(id, result)) => {
                    let (value, error) = match result {
                        Ok(value) => (value, None),
                        Err(error) => (Value::Null, Some(error.to_string())),
                    };
                    let _ = webview.evaluate_script(&format!(
                        "window.librium?.receive({}, {}, {});",
                        json!(id),
                        value,
                        json!(error)
                    ));
                }
                Event::UserEvent(DesktopEvent::Smoke(result)) => {
                    smoke_result = Some(result);
                    *control = ControlFlow::Exit;
                }
                Event::UserEvent(DesktopEvent::HeldCount(count)) => {
                    if !smoke {
                        #[cfg(target_os = "macos")]
                        {
                            use tao::platform::macos::WindowExtMacOS;
                            window.set_badge_label((count > 0).then(|| count.to_string()));
                        }
                        if count > held_before && !window.is_focused() {
                            window.request_user_attention(Some(tao::window::UserAttentionType::Informational));
                        }
                    }
                    held_before = count;
                }
                #[cfg(target_os = "macos")]
                Event::UserEvent(DesktopEvent::ProxyIssue(issue)) => {
                    let _ = webview.evaluate_script(&format!("window.dispatchEvent(new CustomEvent('librium-system-proxy', {{detail: {}}}));", json!(issue)));
                }
                _ => {}
            }
        });
        smoke_result.unwrap_or(Ok(())).and(cleanup)
    })();
    result.and(shutdown())
}

fn is_page(url: String) -> bool {
    url == PAGE || url == PAGE.trim_end_matches('/')
}

async fn smoke_fixture(app: &App) -> Result<String> {
    let proxy_port = app.info["proxy_port"]
        .as_u64()
        .context("Missing configured proxy port")?;
    let ui_port = app.info["ui_port"]
        .as_u64()
        .context("Missing configured HTTP port")?;
    let reserved = [ui_port, proxy_port, proxy_port + 1];
    let listener = loop {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        if !reserved.contains(&u64::from(listener.local_addr()?.port())) {
            break listener;
        }
    };
    let address = listener.local_addr()?;
    let router = Router::new().route(
        "/native-smoke",
        axum::routing::post(|body: String| async move {
            use std::io::Write;
            if body != "hello from Librium" {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let mut gzip =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gzip.write_all(body.as_bytes()).expect("write fixture");
            (
                StatusCode::CREATED,
                [(header::CONTENT_ENCODING, "gzip")],
                gzip.finish().expect("finish fixture"),
            )
                .into_response()
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(format!("http://{address}/native-smoke"))
}

struct Desktop {
    app: App,
    routes: Router,
    replay_client: reqwest::Client,
    mobile: Arc<mobile::Mobile>,
    preferences: tokio::sync::Mutex<()>,
    geo: geo::Geo,
    uploads: har::Uploads,
    renderer: Arc<renderer::Renderer>,
    updates: updates::Updates,
    #[cfg(target_os = "macos")]
    system_proxy: Arc<macos_proxy::SystemProxy>,
}

async fn dispatch(desktop: &Desktop, command: &str, args: &[Value]) -> Result<Value> {
    let app = &desktop.app;
    match (command, args) {
        ("request", [path, method, body]) => {
            let path = path.as_str().context("Invalid API path")?;
            let method = method.as_str().context("Invalid API method")?.parse()?;
            let body = if body.is_null() {
                None
            } else {
                Some(body.as_str().context("Invalid API body")?)
            };
            #[cfg(target_os = "macos")]
            if path == "intercept"
                && method == Method::PUT
                && desktop.system_proxy.in_use()
                && body
                    .and_then(|body| serde_json::from_str::<Value>(body).ok())
                    .is_some_and(|rules| rules["enabled"] == true)
            {
                bail!("systemProxy.stopBeforeIntercept");
            }
            api(app, desktop.routes.clone(), path, method, body).await
        }
        ("saveSettings", [value]) => {
            let value = serde_json::to_string(value)?;
            api(
                app,
                desktop.routes.clone(),
                "settings",
                Method::PUT,
                Some(&value),
            )
            .await
        }
        ("loadFilterSessions", []) => {
            let _guard = desktop.preferences.lock().await;
            preferences::load(&app.data_dir).await
        }
        ("saveFilterSessions", [value]) => {
            let _guard = desktop.preferences.lock().await;
            preferences::save(&app.data_dir, value).await?;
            Ok(Value::Null)
        }
        ("saveRendererSetting", [Value::String(key), Value::String(value)]) => {
            let renderer = desktop.renderer.clone();
            let (key, value) = (key.clone(), value.clone());
            tokio::task::spawn_blocking(move || renderer.set(&key, &value)).await??;
            Ok(Value::Null)
        }
        ("saveCertificate", []) => Ok(json!(files::save_certificate(&app.pem).await?)),
        ("installCertificate", [language]) => {
            files::install_certificate(&app.pem, language.as_str() == Some("ru")).await?;
            Ok(Value::Null)
        }
        ("exportRules", []) => files::export_rules(app).await,
        ("exportHar", [query, options]) => har::export(app, query, options).await,
        ("importHar", [input]) => har::import(app, input).await,
        ("harBegin", [size]) => {
            desktop
                .uploads
                .begin(size.as_u64().context("Invalid HAR file size")?)
                .await
        }
        ("harAppend", [Value::String(id), Value::String(data)]) => {
            desktop.uploads.append(id, data).await
        }
        ("harFinish", [Value::String(id)]) => desktop.uploads.finish(id, app).await,
        ("harAbort", [Value::String(id)]) => Ok(desktop.uploads.abort(id).await),
        ("importRules", [input]) => {
            let Some((rules, keys)) = files::import_rules(input).await? else {
                return Ok(Value::Null);
            };
            api(
                app,
                desktop.routes.clone(),
                "settings",
                Method::PUT,
                Some(&rules),
            )
            .await?;
            Ok(json!(keys))
        }
        ("decodeBody" | "saveMedia", [id, side]) => {
            let id = id
                .as_u64()
                .filter(|id| *id != 0)
                .context("Invalid exchange ID")?;
            let exchange = replay::exchange(app, id).await?;
            let payload = match side.as_str() {
                Some("request") => exchange.request,
                Some("response") => exchange.response,
                _ => bail!("Invalid body side"),
            };
            if command == "saveMedia" {
                Ok(json!(
                    files::save_media(payload, &exchange.summary.url, id).await?
                ))
            } else {
                tokio::task::spawn_blocking(move || files::decode(&payload)).await?
            }
        }
        ("copy", [value]) => {
            let value = value
                .as_str()
                .filter(|value| value.len() <= 500_000)
                .context("Invalid clipboard text")?
                .to_owned();
            tokio::task::spawn_blocking(move || arboard::Clipboard::new()?.set_text(value))
                .await??;
            Ok(Value::Null)
        }
        ("openUrl", [value]) => {
            open_url(replay::url(value.as_str().context("Invalid URL")?)?)?;
            Ok(Value::Null)
        }
        ("checkUpdate", []) => desktop.updates.check().await,
        ("openUpdate", [Value::String(version)]) => Ok(json!(desktop.updates.open(version).await?)),
        ("openBrowser", []) => {
            open_browser(app)?;
            Ok(json!(true))
        }
        ("mobileStatus", []) => Ok(desktop.mobile.status().await),
        ("mobileEnable", [address, language]) => {
            desktop
                .mobile
                .enable(
                    app,
                    address
                        .as_str()
                        .context("Invalid network interface address")?,
                    language.as_str() == Some("ru"),
                )
                .await
        }
        ("mobileDisable", []) => Ok(desktop.mobile.disable().await),
        ("deviceName", [address]) => Ok(json!(
            mobile::device_name(address.as_str().context("Invalid network address")?).await
        )),
        ("geoIp", [Value::String(host)]) => Ok(desktop.geo.info(host).await),
        #[cfg(target_os = "macos")]
        ("systemProxyStatus", []) => Ok(desktop.system_proxy.status().await),
        #[cfg(target_os = "macos")]
        ("setSystemProxy", [Value::Bool(enabled), language]) => {
            if *enabled {
                desktop
                    .system_proxy
                    .enable(language.as_str() == Some("ru"))
                    .await;
            } else {
                desktop.system_proxy.disable().await;
            }
            Ok(desktop.system_proxy.status().await)
        }
        #[cfg(target_os = "macos")]
        ("setProxyRoutes", [routes]) => {
            desktop.system_proxy.set_routes(routes.clone()).await?;
            Ok(desktop.system_proxy.status().await)
        }
        #[cfg(target_os = "macos")]
        ("openNetworkSettings", []) => {
            macos_network::command(
                "/usr/bin/open",
                &["/System/Applications/System Settings.app"],
            )
            .await
            .context("vpnMenu.settingsFailed")?;
            Ok(Value::Null)
        }
        ("replay", [id, edit]) => {
            let id = id.as_u64().context("Invalid exchange ID")?;
            let edit = if edit.is_null() {
                replay::Edit::default()
            } else {
                serde_json::from_value(edit.clone())?
            };
            Ok(json!({"status": replay::send(&desktop.replay_client, app, id, edit).await?}))
        }
        ("reportError", [message]) => {
            if let Some(message) = message.as_str() {
                eprintln!(
                    "Librium interface: {}",
                    message.chars().take(8000).collect::<String>()
                );
            }
            Ok(Value::Null)
        }
        _ => bail!("Unsupported desktop operation"),
    }
}

fn open_url(url: url::Url) -> Result<()> {
    #[cfg(target_os = "macos")]
    let result = Command::new("/usr/bin/open").arg(url.as_str()).spawn();
    #[cfg(windows)]
    let result = Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url.as_str()])
        .spawn();
    let mut process = result?;
    std::thread::spawn(move || process.wait());
    Ok(())
}

fn open_browser(app: &App) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let name = [
            "Google Chrome",
            "Chromium",
            "Microsoft Edge",
            "Brave Browser",
        ]
        .into_iter()
        .find(|name| std::path::Path::new(&format!("/Applications/{name}.app")).is_dir())
        .context("No supported Chromium browser was found in Applications")?;
        let mut command = Command::new("/usr/bin/open");
        command.args(["-na", name, "--args"]);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let roots: Vec<_> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(std::path::PathBuf::from)
            .collect();
        let path = [
            r"Google\Chrome\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
        ]
        .into_iter()
        .flat_map(|relative| roots.iter().map(move |root| root.join(relative)))
        .find(|path| path.is_file())
        .context("No supported Chromium browser was found")?;
        Command::new(path)
    };
    let port = app.info["proxy_port"]
        .as_u64()
        .context("Missing configured proxy port")?;
    let profile = if std::env::var_os("LIBRIUM_DATA_DIR").is_none() {
        preferences::legacy_data_dir()
            .map(|dir| dir.join("chrome-profile"))
            .filter(|dir| dir.is_dir())
    } else {
        None
    }
    .unwrap_or_else(|| app.data_dir.join("chrome-profile"));
    let mut profile_arg = std::ffi::OsString::from("--user-data-dir=");
    profile_arg.push(profile);
    let mut child = command
        .arg(format!("--proxy-server=127.0.0.1:{port}"))
        .arg(profile_arg)
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "http://example.com/",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

async fn api(
    app: &App,
    routes: Router,
    path: &str,
    method: Method,
    body: Option<&str>,
) -> Result<Value> {
    let (name, query) = path.split_once('?').unwrap_or((path, ""));
    let parts: Vec<_> = name.split('/').collect();
    let is_id = |part: &str| part.parse::<u64>().is_ok();
    let is_traffic = matches!(parts.as_slice(), ["traffic", id] if is_id(id));
    let is_ws = matches!(parts.as_slice(), ["traffic", id, "ws"] if is_id(id));
    let is_intercept = matches!(parts.as_slice(), ["intercept", id] if is_id(id));
    let has_query = path.contains('?');
    let is_filtered = matches!(name, "traffic-page" | "traffic-stats")
        && query
            .strip_prefix("q=")
            .is_some_and(|query| !query.is_empty() && !query.contains('&'));
    let is_ws_query = is_ws
        && (query
            .strip_prefix("before=")
            .or_else(|| query.strip_prefix("after=")))
        .is_some_and(is_id);
    let allowed = match method {
        Method::GET => {
            body.is_none()
                && if has_query {
                    is_filtered || is_ws_query
                } else {
                    matches!(
                        name,
                        "info" | "state" | "settings" | "intercept" | "recording" | "traffic"
                    ) || is_traffic
                        || is_ws
                }
        }
        Method::DELETE => {
            body.is_none()
                && ((!has_query && (name == "traffic" || is_traffic))
                    || (name == "traffic-page" && is_filtered))
        }
        Method::PUT => {
            !has_query
                && body.is_some_and(|body| match name {
                    "intercept" => body.len() <= 64 * 1024,
                    "recording" => body.len() <= 64,
                    "settings" => body.len() <= 2 * 1024 * 1024,
                    _ => false,
                })
        }
        Method::POST => {
            !has_query && is_intercept && body.is_some_and(|body| body.len() <= 16 * 1024 * 1024)
        }
        Method::PATCH => {
            !has_query && is_traffic && body.is_some_and(|body| body.len() <= 64 * 1024)
        }
        _ => false,
    };
    if !allowed {
        bail!("Invalid API operation");
    }
    let mut request = Request::builder()
        .uri(format!("/api/{path}"))
        .method(method)
        .header(header::HOST, &app.hosts[0])
        .header("x-librium-token", &app.token);
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request =
        request.body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))?;
    let response = tokio::time::timeout(Duration::from_secs(10), routes.oneshot(request)).await??;
    if !response.status().is_success() {
        bail!("API: {}", response.status().as_u16());
    }
    let data = to_bytes(response.into_body(), 64 * 1024 * 1024).await?;
    if data.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&data)?)
}

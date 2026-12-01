use super::macos_network::{self, ProxySettings, Routes};
use crate::App;
use anyhow::{Context, Result, bail};
use axum::{
    Router,
    extract::State as AxumState,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::{net::TcpListener, process::Child, sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub struct SystemProxy {
    app: App,
    operation: AsyncMutex<()>,
    state: Mutex<State>,
    routes_file: PathBuf,
    issue: Arc<dyn Fn(String) + Send + Sync>,
    closing: AtomicBool,
}

#[derive(Default)]
struct State {
    routes: Routes,
    cancel: Option<CancellationToken>,
    session: Option<Arc<Session>>,
    busy: bool,
    issue: String,
}

struct Session {
    _directory: tempfile::TempDir,
    lease: PathBuf,
    helper: AsyncMutex<Child>,
    pac: Pac,
    port: u16,
    active_url: Mutex<Option<String>>,
    cancel: CancellationToken,
}

struct Pac {
    url: String,
    scripts: Arc<RwLock<BTreeMap<u64, String>>>,
    task: JoinHandle<()>,
}

impl SystemProxy {
    pub fn new(app: App, issue: impl Fn(String) + Send + Sync + 'static) -> Arc<Self> {
        let routes_file = app.data_dir.join("proxy-routes.json");
        let routes = std::fs::read(&routes_file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .and_then(|value| Routes::parse(value).ok())
            .unwrap_or_default();
        Arc::new(Self {
            app,
            operation: AsyncMutex::new(()),
            state: Mutex::new(State {
                routes,
                ..State::default()
            }),
            routes_file,
            issue: Arc::new(issue),
            closing: AtomicBool::new(false),
        })
    }

    pub fn in_use(&self) -> bool {
        self.state.lock().unwrap().cancel.is_some()
    }

    pub async fn status(&self) -> Value {
        let mut network = macos_network::snapshot().await;
        let state = self.state.lock().unwrap();
        network["enabled"] = json!(
            state.session.as_ref().is_some_and(|session| session
                .active_url
                .lock()
                .unwrap()
                .is_some())
        );
        network["busy"] = json!(state.busy);
        network["issue"] = json!(state.issue);
        network["routes"] = json!(state.routes);
        network
    }

    async fn starting(
        self: &Arc<Self>,
        routes: Routes,
        cancel: CancellationToken,
        russian: bool,
    ) -> Result<()> {
        if self.intercepting() {
            bail!("systemProxy.intercept");
        }
        let port = self.app.info["proxy_port"]
            .as_u64()
            .and_then(|port| port.try_into().ok())
            .context("systemProxy.core")?;
        if ProxySettings::read().await?.has_proxy() {
            bail!("systemProxy.existing");
        }
        let id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let directory = tempfile::Builder::new()
            .prefix("librium-proxy-")
            .tempdir()?;
        let ca = directory.path().join("ca.crt");
        std::fs::write(&ca, &self.app.pem)?;
        macos_network::command(
            "/usr/bin/security",
            &[
                "verify-cert",
                "-q",
                "-L",
                "-l",
                "-p",
                "ssl",
                "-c",
                ca.to_str().context("systemProxy.certificate")?,
            ],
        )
        .await
        .context("systemProxy.certificate")?;
        if cancel.is_cancelled() {
            bail!("systemProxy.cancelled");
        }
        let pac = Pac::new(&id, port, &routes).await?;
        let lease = directory.path().join("lease");
        std::fs::File::create_new(&lease)?;
        write_revision(&lease, 1)?;
        let helper = launch(&lease, &pac.url, &id, russian)?;
        let session = Arc::new(Session {
            _directory: directory,
            lease,
            helper: AsyncMutex::new(helper),
            port,
            pac,
            active_url: Mutex::new(None),
            cancel,
        });
        self.state.lock().unwrap().session = Some(session.clone());
        self.monitor(session.clone());
        let url = format!("{}?v=1", session.pac.url);
        session
            .verify(&url, routes, Duration::from_secs(90))
            .await?;
        *session.active_url.lock().unwrap() = Some(url);
        Ok(())
    }

    pub async fn enable(self: &Arc<Self>, russian: bool) {
        let Ok(_operation) = self.operation.try_lock() else {
            return;
        };
        let (routes, cancel) = {
            let mut state = self.state.lock().unwrap();
            if state.cancel.is_some() || self.closing.load(Ordering::Acquire) {
                return;
            }
            let cancel = CancellationToken::new();
            state.cancel = Some(cancel.clone());
            state.busy = true;
            state.issue.clear();
            (state.routes.clone(), cancel)
        };
        let result = self.starting(routes, cancel.clone(), russian).await;
        if let Err(error) = result {
            let reason = error.to_string();
            let issue = if cancel.is_cancelled() {
                String::new()
            } else if reason.starts_with("systemProxy.") {
                reason
            } else {
                eprintln!("Librium system capture: {error:#}");
                "systemProxy.failed".into()
            };
            self.clear(None, &issue).await;
        } else {
            self.state.lock().unwrap().busy = false;
        }
    }

    pub async fn set_routes(&self, value: Value) -> Result<()> {
        let routes = Routes::parse(value)?;
        let _operation = self
            .operation
            .try_lock()
            .map_err(|_| anyhow::anyhow!("systemProxy.busy"))?;
        let (current, session) = {
            let mut state = self.state.lock().unwrap();
            if state.routes == routes {
                return Ok(());
            }
            state.busy = true;
            (state.routes.clone(), state.session.clone())
        };
        let result = self
            .change_routes(session.as_deref(), &current, routes)
            .await;
        self.state.lock().unwrap().busy = false;
        result
    }

    async fn change_routes(
        &self,
        session: Option<&Session>,
        current: &Routes,
        routes: Routes,
    ) -> Result<()> {
        let result = async {
            if let Some(session) = session {
                let url = session.publish(&routes)?;
                session
                    .verify(&url, routes.clone(), Duration::from_secs(6))
                    .await?;
                *session.active_url.lock().unwrap() = Some(url);
            }
            self.save_routes(routes)?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            if let Some(session) = session
                && !session.cancel.is_cancelled()
            {
                let recovery = async {
                    let url = session.publish(current)?;
                    session
                        .verify(&url, current.clone(), Duration::from_secs(6))
                        .await?;
                    *session.active_url.lock().unwrap() = Some(url);
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                if recovery.is_err() {
                    self.clear(Some(session), "systemProxy.changed").await;
                }
            }
            bail!("proxyRoutes.applyFailed");
        }
        Ok(())
    }

    fn save_routes(&self, routes: Routes) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.app.data_dir)?;
        serde_json::to_writer(&mut file, &routes)?;
        file.flush()?;
        file.persist(&self.routes_file)?;
        self.state.lock().unwrap().routes = routes;
        Ok(())
    }

    fn intercepting(&self) -> bool {
        self.app.intercept.lock().unwrap().view()["enabled"] == true
    }

    fn monitor(self: &Arc<Self>, session: Arc<Session>) {
        let owner = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = session.cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                }
                let Some(owner) = owner.upgrade() else {
                    return;
                };
                let expected = session.active_url.lock().unwrap().clone();
                let issue = if owner.intercepting() {
                    Some("systemProxy.intercept")
                } else if let Some(expected) = &expected {
                    let read = ProxySettings::read().await;
                    let helper = session.alive().await;
                    let busy = owner.state.lock().unwrap().busy;
                    let unchanged = *session.active_url.lock().unwrap() == Some(expected.clone());
                    let used = read
                        .as_ref()
                        .is_ok_and(|settings| settings.pac_url() == Some(expected));
                    (!busy && unchanged && (!used || !helper)).then_some("systemProxy.changed")
                } else {
                    None
                };
                if session.cancel.is_cancelled() {
                    return;
                }
                let issue = issue.or_else(|| session.touch().err().map(|_| "systemProxy.core"));
                if let Some(issue) = issue {
                    session.cancel.cancel();
                    let _operation = owner.operation.lock().await;
                    owner.clear(Some(&session), issue).await;
                    return;
                }
            }
        });
    }

    pub async fn disable(&self) {
        if let Some(cancel) = &self.state.lock().unwrap().cancel {
            cancel.cancel();
        }
        let _operation = self.operation.lock().await;
        self.clear(None, "").await;
    }

    pub async fn close(&self) {
        self.closing.store(true, Ordering::Release);
        self.disable().await;
    }

    async fn clear(&self, expected: Option<&Session>, issue: &str) {
        let session = {
            let mut state = self.state.lock().unwrap();
            if expected.is_some_and(|expected| {
                state
                    .session
                    .as_deref()
                    .is_none_or(|current| !std::ptr::eq(expected, current))
            }) {
                return;
            }
            state.busy = state.cancel.is_some();
            if let Some(cancel) = &state.cancel {
                cancel.cancel();
            }
            state.session.take()
        };
        if let Some(session) = session {
            session.close().await;
        }
        {
            let mut state = self.state.lock().unwrap();
            state.cancel = None;
            state.busy = false;
            state.issue = issue.to_owned();
        }
        if !issue.is_empty() {
            (self.issue)(issue.to_owned());
        }
    }
}

impl Session {
    fn touch(&self) -> Result<()> {
        std::fs::File::options()
            .write(true)
            .open(&self.lease)?
            .set_modified(SystemTime::now())?;
        Ok(())
    }

    async fn alive(&self) -> bool {
        matches!(self.helper.lock().await.try_wait(), Ok(None))
    }

    fn publish(&self, routes: &Routes) -> Result<String> {
        let revision = {
            let mut scripts = self.pac.scripts.write().unwrap();
            let revision = scripts.last_key_value().map_or(1, |(rev, _)| rev + 1);
            if scripts.len() >= 4 {
                scripts.pop_first();
            }
            scripts.insert(revision, routes.pac(self.port));
            revision
        };
        write_revision(&self.lease, revision)?;
        Ok(format!("{}?v={revision}", self.pac.url))
    }

    async fn verify(&self, url: &str, routes: Routes, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut visible = None;
        while Instant::now() < deadline {
            if self.cancel.is_cancelled() {
                bail!("systemProxy.cancelled");
            }
            if !self.alive().await {
                bail!("systemProxy.cancelled");
            }
            if ProxySettings::read()
                .await
                .is_ok_and(|settings| settings.pac_url() == Some(url))
            {
                let visible = *visible.get_or_insert_with(Instant::now);
                let (routes, port, url) = (routes.clone(), self.port, url.to_owned());
                let verified = tokio::task::spawn_blocking(move || {
                    macos_network::verifies(&routes, port, &url)
                });
                if tokio::time::timeout(Duration::from_secs(3), verified)
                    .await
                    .is_ok_and(|value| value.unwrap_or(false))
                {
                    if self.cancel.is_cancelled() {
                        bail!("systemProxy.cancelled");
                    }
                    return Ok(());
                }
                if visible.elapsed() > Duration::from_secs(5) {
                    break;
                }
            }
            tokio::select! {
                _ = self.cancel.cancelled() => bail!("systemProxy.cancelled"),
                _ = tokio::time::sleep(Duration::from_millis(350)) => {},
            }
        }
        bail!("systemProxy.ignored");
    }

    async fn close(&self) {
        self.cancel.cancel();
        let _ = std::fs::remove_file(&self.lease);
        let mut helper = self.helper.lock().await;
        if tokio::time::timeout(Duration::from_millis(2500), helper.wait())
            .await
            .is_err()
        {
            let _ = helper.kill().await;
        }
        drop(helper);
        for _ in 0..10 {
            let current = ProxySettings::read().await;
            if !current.is_ok_and(|settings| {
                settings
                    .pac_url()
                    .is_some_and(|url| url.starts_with(&self.pac.url))
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        self.pac.task.abort();
    }
}

impl Pac {
    async fn new(id: &str, port: u16, routes: &Routes) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let path = format!("/librium-{id}.pac");
        let url = format!("http://{}{path}", listener.local_addr()?);
        let scripts = Arc::new(RwLock::new(BTreeMap::from([(1, routes.pac(port))])));
        let router = Router::new()
            .route(&path, get(pac_response))
            .with_state(scripts.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self { url, scripts, task })
    }
}

impl Drop for Pac {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Scripts = Arc<RwLock<BTreeMap<u64, String>>>;

async fn pac_response(AxumState(scripts): AxumState<Scripts>, uri: Uri) -> Response {
    let Some(revision) = uri
        .query()
        .and_then(|query| query.strip_prefix("v="))
        .and_then(|rev| rev.parse::<u64>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(script) = scripts.read().unwrap().get(&revision).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "application/x-ns-proxy-autoconfig"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        script,
    )
        .into_response()
}

fn write_revision(lease: &Path, revision: u64) -> Result<()> {
    let mut temporary =
        tempfile::NamedTempFile::new_in(lease.parent().context("Missing lease directory")?)?;
    writeln!(temporary, "{revision}")?;
    temporary.flush()?;
    temporary.persist(lease.with_extension("revision"))?;
    Ok(())
}

fn launch(lease: &Path, url: &str, id: &str, russian: bool) -> Result<Child> {
    let helper = include_str!("proxy-lease.sh");
    let prompt = if russian {
        "Разреши Librium временно настроить системный прокси для записи трафика."
    } else {
        "Allow Librium to set a temporary system proxy for traffic capture."
    };
    Ok(tokio::process::Command::new("/usr/bin/osascript")
        .args([
            "-e", "on run argv", "-e", "with timeout of 604800 seconds", "-e",
            "do shell script (\"/bin/sh -c \" & quoted form of (item 1 of argv) & \" librium \" & quoted form of (item 2 of argv) & \" \" & quoted form of (item 3 of argv) & \" \" & quoted form of (item 4 of argv) & \" \" & quoted form of (item 5 of argv)) with prompt (item 6 of argv) with administrator privileges",
            "-e", "end timeout", "-e", "end run", helper,
        ])
        .arg(lease).args([std::process::id().to_string(), url.into(), id.into(), prompt.into()])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn()?)
}

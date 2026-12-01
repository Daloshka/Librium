use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
};

const LIMIT: usize = 64 * 1024 * 1024;
const NAME: &str = "filter-sessions.json";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sessions {
    version: u8,
    active_id: String,
    sessions: Vec<Session>,
}

#[derive(Deserialize)]
struct Session {
    id: String,
    name: String,
    query: String,
    method: String,
    status: String,
    #[serde(rename = "type")]
    traffic_type: String,
    #[serde(default)]
    client_ip: String,
    sort: Option<String>,
    order: Option<String>,
    rules: Vec<crate::storage::Rule>,
}

fn valid_scope(s: &Session) -> bool {
    s.query.len() <= 4096
        && matches!(
            s.method.as_str(),
            "" | "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "HEAD"
        )
        && matches!(s.status.as_str(), "" | "2" | "3" | "4" | "5" | "pending")
        && matches!(s.traffic_type.as_str(), "" | "http" | "ws")
        && (matches!(s.client_ip.as_str(), "" | "unknown")
            || s.client_ip.parse::<std::net::IpAddr>().is_ok())
        && matches!(
            s.sort.as_deref(),
            None | Some("id" | "method" | "url" | "status" | "size" | "elapsed")
        )
        && matches!(s.order.as_deref(), None | Some("asc" | "desc"))
        && s.rules.len() <= 32
        && s.rules.iter().all(valid_rule)
}

fn valid_rule(rule: &crate::storage::Rule) -> bool {
    if rule.value.len() > 4096 || rule.value.trim().is_empty() {
        return false;
    }
    let operator = rule.op.as_str();
    match rule.field.as_str() {
        "error" | "pending" | "starred" | "mock" => {
            operator == "eq" && matches!(rule.value.as_str(), "0" | "1")
        }
        "status" => {
            matches!(operator, "eq" | "ne" | "gte" | "lte")
                && rule
                    .value
                    .parse::<u16>()
                    .is_ok_and(|status| (100..600).contains(&status))
        }
        "id" | "size" | "time" | "elapsed" => {
            matches!(operator, "eq" | "ne" | "gte" | "lte") && rule.value.parse::<u64>().is_ok()
        }
        "frame" => matches!(operator, "contains" | "not_contains"),
        "host" | "path" | "url" | "method" | "type" | "body" | "header" | "note" => {
            matches!(operator, "contains" | "not_contains" | "eq" | "ne")
        }
        _ => false,
    }
}

fn validate(bytes: &[u8]) -> Result<Value> {
    if bytes.len() > LIMIT {
        bail!("The filter session file is too large");
    }
    let sessions: Sessions = serde_json::from_slice(bytes).context("Invalid filter sessions")?;
    if sessions.version != 1 || sessions.sessions.is_empty() || sessions.sessions.len() > 200 {
        bail!("Invalid filter sessions");
    }
    let mut ids = HashSet::new();
    for session in &sessions.sessions {
        if session.id.len() > 80
            || session.name.trim().is_empty()
            || session.name.chars().count() > 80
            || !valid_scope(session)
            || !ids.insert(session.id.as_str())
        {
            bail!("Invalid filter session");
        }
    }
    if !ids.contains(sessions.active_id.as_str()) {
        bail!("The active filter session is missing");
    }
    Ok(serde_json::from_slice(bytes)?)
}

fn sources(data: &Path) -> Vec<PathBuf> {
    let paths = vec![data.join(NAME)];
    if std::env::var_os("LIBRIUM_DATA_DIR").is_none()
        && let Some(previous) = legacy_data_dir()
    {
        return [paths, vec![previous.join(NAME)]].concat();
    }
    paths
}

pub fn legacy_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let path = PathBuf::from(std::env::var_os("APPDATA")?);
    #[cfg(target_os = "macos")]
    let path = PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support");
    Some(path.join("librium-desktop"))
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub fn window_bounds(data: &Path) -> Option<Bounds> {
    let path = data.join("window.json");
    let file = std::fs::read(path).ok().or_else(|| {
        std::env::var_os("LIBRIUM_DATA_DIR")
            .is_none()
            .then_some(())?;
        std::fs::read(legacy_data_dir()?.join("window.json")).ok()
    })?;
    let bounds: Bounds = serde_json::from_slice(&file).ok()?;
    (bounds.width >= 1040.0
        && bounds.height >= 680.0
        && bounds.width < 32768.0
        && bounds.height < 32768.0
        && bounds.x.is_finite()
        && bounds.y.is_finite())
    .then_some(bounds)
}

pub fn save_bounds(data: &Path, window: &tao::window::Window) -> Result<()> {
    if window.is_minimized() || window.is_maximized() || window.fullscreen().is_some() {
        return Ok(());
    }
    let scale = window.scale_factor();
    let position = window.outer_position()?.to_logical(scale);
    let size = window.inner_size().to_logical(scale);
    let bounds = Bounds {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    };
    let mut temporary = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer(&mut temporary, &bounds)?;
    temporary.flush()?;
    temporary.persist(data.join("window.json"))?;
    Ok(())
}

pub async fn load(data: &Path) -> Result<Value> {
    use tokio::io::AsyncReadExt;
    for path in sources(data) {
        let file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).await?;
        return validate(&bytes);
    }
    Ok(Value::Null)
}

pub async fn save(data: &Path, value: &Value) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    validate(&bytes)?;
    let dir = data.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut temporary = tempfile::NamedTempFile::new_in(&dir)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary.persist(dir.join(NAME))?;
        Ok(())
    })
    .await?
}

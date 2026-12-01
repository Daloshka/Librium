use crate::{App, capture::SavedExchange, detail};
use anyhow::{Context, Result, bail};
use axum::{
    extract::{Path, State},
    http::{HeaderName, HeaderValue, Method},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::Deserialize;
use std::time::Duration;
use url::Url;

#[derive(Default, Deserialize)]
pub struct Edit {
    method: Option<MethodName>,
    url: Option<String>,
    headers: Option<Vec<(String, String)>>,
    body: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum MethodName {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Head,
}

impl From<MethodName> for Method {
    fn from(value: MethodName) -> Self {
        match value {
            MethodName::Get => Self::GET,
            MethodName::Post => Self::POST,
            MethodName::Put => Self::PUT,
            MethodName::Patch => Self::PATCH,
            MethodName::Delete => Self::DELETE,
            MethodName::Options => Self::OPTIONS,
            MethodName::Head => Self::HEAD,
        }
    }
}

pub fn url(value: &str) -> Result<Url> {
    if value.len() > 16384 {
        bail!("URL is too long");
    }
    let url = Url::parse(value)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("An HTTP or HTTPS URL without credentials is required");
    }
    Ok(url)
}

pub fn client(app: &App) -> Result<reqwest::Client> {
    let port = app.info["proxy_port"]
        .as_u64()
        .context("Missing proxy port")?;
    let certificate = reqwest::Certificate::from_pem(app.pem.as_bytes())?;
    Ok(reqwest::Client::builder()
        .tls_built_in_root_certs(false)
        .add_root_certificate(certificate)
        .no_proxy()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?)
}

pub async fn exchange(app: &App, id: u64) -> Result<SavedExchange> {
    detail(State(app.clone()), Path(id))
        .await
        .map(|exchange| exchange.0)
        .map_err(|status| anyhow::anyhow!("API: {}", status.as_u16()))
}

pub async fn send(client: &reqwest::Client, app: &App, id: u64, edit: Edit) -> Result<u16> {
    let saved = if id == 0 {
        None
    } else {
        Some(exchange(app, id).await?)
    };
    if saved
        .as_ref()
        .is_some_and(|row| row.summary.status == Some(101))
    {
        bail!("WebSocket exchanges cannot be replayed");
    }
    let address = edit
        .url
        .as_deref()
        .or_else(|| saved.as_ref().map(|row| row.summary.url.as_str()))
        .context("A request URL is required")?;
    let method = match edit.method {
        Some(method) => method.into(),
        None => saved
            .as_ref()
            .context("A request method is required")?
            .summary
            .method
            .parse::<Method>()?,
    };
    if method == Method::CONNECT {
        bail!("CONNECT requests cannot be replayed");
    }
    let mut request = client.request(method, url(address)?);
    let headers = edit
        .headers
        .as_deref()
        .or_else(|| saved.as_ref().map(|row| row.request.headers.as_slice()))
        .unwrap_or_default();
    if edit.headers.is_some() && headers.len() > 200 {
        bail!("Too many request headers");
    }
    for (name, value) in headers {
        let Ok(parsed_name) = HeaderName::from_bytes(name.as_bytes()) else {
            if edit.headers.is_some() {
                bail!("Invalid request header name");
            }
            continue;
        };
        if matches!(
            parsed_name.as_str(),
            "host"
                | "content-length"
                | "connection"
                | "proxy-connection"
                | "keep-alive"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "expect"
                | "proxy-authorization"
                | "x-librium-client-ip"
        ) || (edit.body.is_some() && parsed_name.as_str() == "content-encoding")
            || headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
                .flat_map(|(_, value)| value.split(','))
                .any(|token| token.trim().eq_ignore_ascii_case(name))
        {
            continue;
        }
        let Ok(parsed_value) = HeaderValue::from_str(value) else {
            if edit.headers.is_some() {
                bail!("Invalid request header value");
            }
            continue;
        };
        if edit.headers.is_some() && (name.len() > 200 || value.len() > 16384) {
            bail!("Request header is too long");
        }
        request = request.header(parsed_name, parsed_value);
    }
    if let Some(body) = edit.body {
        if body.len() > 8 * 1024 * 1024 {
            bail!("Request body is too large");
        }
        request = request.body(body);
    } else if let Some(saved) = saved.filter(|row| row.request.size != 0) {
        if !saved.request.complete || saved.request.truncated {
            bail!("The recorded request body is incomplete");
        }
        request = request.body(BASE64_STANDARD.decode(saved.request.base64)?);
    }
    let mut response = request.send().await?;
    let status = response.status().as_u16();
    while response.chunk().await?.is_some() {}
    Ok(status)
}

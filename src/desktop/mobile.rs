use crate::{App, capture::Capture};
use anyhow::{Context, Result, bail};
use axum::{Router, extract::ConnectInfo, routing::any};
use hudsucker::{
    Body, HttpContext, HttpHandler, Proxy, RequestOrResponse,
    hyper::{
        Method, Request, Response, StatusCode, Uri,
        header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE},
    },
    rustls::crypto::aws_lc_rs::default_provider,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize)]
struct Adapter {
    name: String,
    address: Ipv4Addr,
    netmask: Ipv4Addr,
}

impl Adapter {
    fn contains(&self, address: IpAddr) -> bool {
        let IpAddr::V4(address) = address.to_canonical() else {
            return false;
        };
        address.is_private()
            && (u32::from(address) & u32::from(self.netmask))
                == (u32::from(self.address) & u32::from(self.netmask))
    }
}

fn addresses() -> Vec<Adapter> {
    let mut adapters: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|adapter| match adapter.addr {
            if_addrs::IfAddr::V4(address) if address.ip.is_private() => Some(Adapter {
                name: adapter.name,
                address: address.ip,
                netmask: address.netmask,
            }),
            _ => None,
        })
        .collect();
    adapters.sort_by_key(|adapter| {
        let name = adapter.name.to_lowercase();
        let virtual_adapter = ["tun", "tap", "vpn", "wsl", "virtual", "docker"]
            .iter()
            .any(|kind| name.contains(kind));
        (virtual_adapter, name)
    });
    adapters
}

pub async fn device_name(value: &str) -> Option<String> {
    let ip = value.parse::<IpAddr>().ok()?;
    if !addresses().iter().any(|adapter| adapter.contains(ip)) {
        return None;
    }
    let hostname = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || dns_lookup::lookup_addr(&ip)),
    )
    .await
    .ok()?
    .ok()?
    .ok()?;
    let hostname = hostname.trim().trim_end_matches('.');
    let hostname = hostname.strip_suffix(".local").unwrap_or(hostname);
    if hostname.is_empty() || hostname.parse::<IpAddr>().is_ok() {
        return None;
    }
    Some(hostname.chars().take(80).collect())
}

pub struct Mobile {
    active: AsyncMutex<Option<Running>>,
    ui_port: u16,
    proxy_port: u16,
}

struct Running {
    adapter: Adapter,
    url: String,
    last_client: Arc<Mutex<Option<IpAddr>>>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl Mobile {
    pub fn new(app: &App) -> Result<Self> {
        let port = |key| {
            app.info[key]
                .as_u64()
                .and_then(|port| port.try_into().ok())
                .context("Missing configured port")
        };
        Ok(Self {
            active: AsyncMutex::new(None),
            ui_port: port("ui_port")?,
            proxy_port: port("proxy_port")?,
        })
    }

    fn describe(&self, active: Option<&Running>) -> Value {
        let mut status = json!({
            "enabled": active.is_some(),
            "addresses": addresses(),
            "proxyPort": self.proxy_port,
            "certificatePort": self.proxy_port + 1,
            "lastClient": null,
        });
        if let Some(active) = active {
            status["address"] = json!(active.adapter.address);
            status["url"] = json!(active.url);
            status["lastClient"] = json!(*active.last_client.lock().unwrap());
        }
        status
    }

    pub async fn status(&self) -> Value {
        self.describe(self.active.lock().await.as_ref())
    }

    pub async fn enable(&self, app: &App, address: &str, russian: bool) -> Result<Value> {
        let address: Ipv4Addr = address.parse().context("Select a local IPv4 address")?;
        let mut active = self.active.lock().await;
        if let Some(active) = active.as_ref() {
            if active.adapter.address != address {
                bail!("Turn off the active phone connection first");
            }
            return Ok(self.describe(Some(active)));
        }
        let adapter = addresses()
            .into_iter()
            .find(|adapter| adapter.address == address)
            .context("Select a local private network interface")?;
        let port = self.proxy_port;
        let certificate_port = port + 1;
        let proxy_listener = TcpListener::bind((address, port)).await?.into_std()?;
        let cert_listener = TcpListener::bind((address, certificate_port))
            .await?
            .into_std()?;
        let (authority, pem) = crate::ca::load(&app.data_dir)?;
        if pem != app.pem {
            bail!("The CA changed on disk. Restart Librium before connecting a phone");
        }
        let der = super::files::certificate_der(&pem)?;
        let key = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
        let prefix = format!("/{key}");
        let url = format!("http://{address}:{certificate_port}{prefix}");
        let page = CertificatePage {
            download: format!("{prefix}/ca.crt"),
            html: certificate_page(&prefix, address, port, russian),
            prefix,
            der,
        };
        let page = Arc::new(page);
        let last_client = Arc::new(Mutex::new(None));
        let cancel = CancellationToken::new();
        let handler = PhoneProxy {
            capture: app.capture(self.ui_port, port),
            adapter: adapter.clone(),
            last_client: last_client.clone(),
            page: page.clone(),
            cancel: cancel.clone(),
        };
        let cert_adapter = adapter.clone();
        let cert_cancel = cancel.clone();
        let certificate =
            move |ConnectInfo(peer): ConnectInfo<SocketAddr>, method: Method, uri: Uri| {
                let (page, cert_adapter, cert_cancel) =
                    (page.clone(), cert_adapter.clone(), cert_cancel.clone());
                async move {
                    if cert_cancel.is_cancelled() || !cert_adapter.contains(peer.ip()) {
                        return error_response(
                            StatusCode::FORBIDDEN,
                            "Phone access is only available on the selected network",
                        )
                        .map(axum::body::Body::from);
                    }
                    page.reply(
                        &method,
                        uri.path_and_query().map_or("/", |path| path.as_str()),
                    )
                    .map(axum::body::Body::from)
                }
            };
        let cert_routes = Router::new().fallback(any(certificate));
        let stop = cancel.clone();
        let (ready, started) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            let result = (|| -> Result<()> {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()?;
                let result = runtime.block_on(async move {
                    let proxy = Proxy::builder()
                        .with_listener(TcpListener::from_std(proxy_listener)?)
                        .with_ca(authority)
                        .with_rustls_connector(default_provider())
                        .with_http_handler(handler)
                        .build()?;
                    let cert_listener = TcpListener::from_std(cert_listener)?;
                    let _ = ready.send(());
                    tokio::select! {
                        result = proxy.start() => result.context("Phone proxy stopped"),
                        result = axum::serve(cert_listener, cert_routes.into_make_service_with_connect_info::<SocketAddr>()) => result.context("Phone setup page stopped"),
                        _ = stop.cancelled() => Ok(()),
                    }
                });
                runtime.shutdown_timeout(Duration::from_millis(250));
                result
            })();
            if let Err(error) = result {
                eprintln!("Librium phone connection: {error:#}");
            }
        });
        started.await.context("Could not start the phone proxy")?;
        *active = Some(Running {
            adapter,
            url,
            last_client,
            cancel,
            task,
        });
        Ok(self.describe(active.as_ref()))
    }

    pub async fn disable(&self) -> Value {
        let mut active = self.active.lock().await;
        if let Some(mut previous) = active.take() {
            previous.cancel.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut previous.task).await;
        }
        self.describe(None)
    }
}

#[derive(Clone)]
struct PhoneProxy {
    capture: Capture,
    adapter: Adapter,
    last_client: Arc<Mutex<Option<IpAddr>>>,
    page: Arc<CertificatePage>,
    cancel: CancellationToken,
}

impl PhoneProxy {
    fn local_response(&self, ip: IpAddr, method: &Method, uri: &Uri) -> Option<Response<Vec<u8>>> {
        if self.cancel.is_cancelled() || !self.adapter.contains(ip) {
            return Some(error_response(
                StatusCode::FORBIDDEN,
                "Phone access is only available on the selected network",
            ));
        }
        let port = uri.port_u16().or_else(|| match uri.scheme_str() {
            Some("http") => Some(80),
            Some("https") => Some(443),
            _ => None,
        });
        let ports = self.capture.control_ports;
        if uri.scheme_str() == Some("http")
            && port == Some(ports[2])
            && uri.host().and_then(|host| host.parse::<Ipv4Addr>().ok())
                == Some(self.adapter.address)
        {
            return Some(self.page.reply(
                method,
                uri.path_and_query().map_or("/", |path| path.as_str()),
            ));
        }
        if port.is_some_and(|port| ports.contains(&port)) {
            return Some(error_response(
                StatusCode::FORBIDDEN,
                "Librium control ports are not proxy destinations",
            ));
        }
        if uri.host().is_none() {
            return Some(error_response(
                StatusCode::BAD_REQUEST,
                "An absolute proxy destination is required",
            ));
        }
        None
    }
}

impl HttpHandler for PhoneProxy {
    async fn handle_request(
        &mut self,
        context: &HttpContext,
        request: Request<Body>,
    ) -> RequestOrResponse {
        let ip = context.client_addr.ip();
        if let Some(response) = self.local_response(ip, request.method(), request.uri()) {
            return response.map(Body::from).into();
        }
        *self.last_client.lock().unwrap() = Some(ip.to_canonical());
        self.capture.handle_request(context, request).await
    }

    async fn handle_response(
        &mut self,
        context: &HttpContext,
        response: Response<Body>,
    ) -> Response<Body> {
        self.capture.handle_response(context, response).await
    }

    async fn handle_error(
        &mut self,
        context: &HttpContext,
        error: hyper_util::client::legacy::Error,
    ) -> Response<Body> {
        self.capture.handle_error(context, error).await
    }
}

struct CertificatePage {
    prefix: String,
    download: String,
    html: String,
    der: Vec<u8>,
}

impl CertificatePage {
    fn reply(&self, method: &Method, path: &str) -> Response<Vec<u8>> {
        if *method != Method::GET && *method != Method::HEAD {
            return error_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
        }
        let headers = Response::builder()
            .header(CACHE_CONTROL, "no-store")
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'");
        if path == self.download {
            headers
                .header(CONTENT_TYPE, "application/x-x509-ca-cert")
                .header(
                    CONTENT_DISPOSITION,
                    "attachment; filename=\"librium-ca.crt\"",
                )
                .header("content-length", self.der.len())
                .body(if *method == Method::HEAD {
                    Vec::new()
                } else {
                    self.der.clone()
                })
        } else if path
            .strip_prefix(&self.prefix)
            .is_some_and(|rest| rest.is_empty() || rest == "/")
        {
            headers
                .header(CONTENT_TYPE, "text/html; charset=utf-8")
                .header("content-length", self.html.len())
                .body(if *method == Method::HEAD {
                    Vec::new()
                } else {
                    self.html.as_bytes().to_vec()
                })
        } else {
            return error_response(StatusCode::NOT_FOUND, "Not found");
        }
        .expect("static setup page response")
    }
}

fn error_response(status: StatusCode, message: &str) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header(CACHE_CONTROL, "no-store")
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(message.as_bytes().to_vec())
        .expect("static error response")
}

fn certificate_page(prefix: &str, address: Ipv4Addr, port: u16, russian: bool) -> String {
    let (language, download, intro, ios, android) = if russian {
        (
            "ru",
            "Скачать сертификат CA",
            "Скачай и установи сертификат, затем настрой прокси Wi-Fi вручную.",
            "Установи профиль через Настройки, затем включи доверие к Librium Local CA в разделе «Об этом устройстве». Настрой прокси вручную в свойствах сети Wi-Fi.",
            "Выбери «Сертификат ЦС» в настройках безопасности и установи librium-ca.crt. Настрой прокси вручную в свойствах сети Wi-Fi.",
        )
    } else {
        (
            "en",
            "Download the CA certificate",
            "Download and install the certificate, then configure the Wi-Fi proxy manually.",
            "Install the downloaded profile in Settings, then enable full trust for Librium Local CA in About. Configure the proxy manually in Wi-Fi settings.",
            "Choose CA certificate in Security settings and install librium-ca.crt. Configure the proxy manually in Wi-Fi settings.",
        )
    };
    format!(
        r#"<!doctype html><html lang="{language}"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Librium · Wi-Fi</title><style>body{{font:16px/1.6 system-ui;background:#151a2d;color:#d9e3ff;max-width:600px;padding:25px;margin:auto}}a{{display:block;background:#7553ba;padding:15px;border-radius:9px;color:white;text-align:center}}code{{color:#93e8c6}}</style><h1>Librium · Wi-Fi</h1><p>{intro}</p><a href="{prefix}/ca.crt">{download}</a><p><code>{address}:{port}</code></p><h2>iPhone / iPad</h2><p>{ios}</p><h2>Android</h2><p>{android}</p></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_proxy_blocks_other_subnets_control_ports_and_stopped_sessions() {
        let proxy = PhoneProxy {
            capture: Capture {
                history: Default::default(),
                current: None,
                relay_key: Arc::new(aws_lc_rs::hmac::Key::new(
                    aws_lc_rs::hmac::HMAC_SHA256,
                    b"mobile test",
                )),
                tunnel_client_ip: None,
                control_ports: [3000, 8080, 8081],
                settings: Default::default(),
                intercept: Default::default(),
                recording: Default::default(),
            },
            adapter: Adapter {
                name: "test".into(),
                address: "192.168.10.1".parse().unwrap(),
                netmask: "255.255.255.0".parse().unwrap(),
            },
            last_client: Default::default(),
            page: Arc::new(CertificatePage {
                prefix: "/code".into(),
                download: "/code/ca.crt".into(),
                html: "Setup".into(),
                der: vec![1, 2, 3],
            }),
            cancel: CancellationToken::new(),
        };
        let outside = "192.168.20.2".parse().unwrap();
        let inside = "192.168.10.2".parse().unwrap();
        for (peer, path, status) in [
            (
                outside,
                "http://192.168.10.1:8081/code/ca.crt",
                StatusCode::FORBIDDEN,
            ),
            (
                inside,
                "http://192.168.10.1:8081/code/ca.crt",
                StatusCode::OK,
            ),
            (
                inside,
                "http://127.0.0.1:3000/api/info",
                StatusCode::FORBIDDEN,
            ),
            (
                inside,
                "http://192.168.10.1:8081/wrong/ca.crt",
                StatusCode::NOT_FOUND,
            ),
        ] {
            let response = proxy
                .local_response(peer, &Method::GET, &path.parse().unwrap())
                .unwrap();
            assert_eq!(response.status(), status);
        }
        proxy.cancel.cancel();
        let response = proxy
            .local_response(
                inside,
                &Method::GET,
                &"http://example.org/".parse().unwrap(),
            )
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

const IP_TTL: u64 = 7 * 24 * 3600 * 1000;
const ERROR_TTL: u64 = 5 * 60 * 1000;
const RATE_PAUSE: u64 = 15 * 60 * 1000;
const MAX_ENTRIES: usize = 5000;

#[derive(Clone, Deserialize, Serialize)]
struct Entry {
    data: Value,
    at: u64,
    #[serde(default)]
    error: bool,
}

#[derive(Default)]
struct Cache {
    hosts: HashMap<String, (u64, IpAddr)>,
    addresses: HashMap<IpAddr, Entry>,
    pause_until: u64,
}

pub struct Geo {
    client: reqwest::Client,
    token: Option<String>,
    file: PathBuf,
    cache: Mutex<Cache>,
}

impl Geo {
    pub fn new(file: PathBuf) -> Result<Self> {
        let addresses = std::fs::read(&file)
            .ok()
            .filter(|bytes| bytes.len() < 8 * 1024 * 1024)
            .and_then(|bytes| serde_json::from_slice::<HashMap<IpAddr, Entry>>(&bytes).ok())
            .unwrap_or_default();
        let now = now();
        let mut cache = Cache::default();
        for (ip, entry) in addresses
            .into_iter()
            .filter(|(_, entry)| now.saturating_sub(entry.at) < IP_TTL)
            .take(MAX_ENTRIES)
        {
            cache.addresses.insert(ip, entry);
        }
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
            token: std::env::var("IPINFO_TOKEN")
                .ok()
                .filter(|token| !token.is_empty()),
            file,
            cache: Mutex::new(cache),
        })
    }

    async fn lookup(&self, host: &str) -> Option<IpAddr> {
        if host.is_empty() || host.len() > 255 {
            return None;
        }
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Some(ip.to_canonical());
        }
        let host = match url::Host::parse(host).ok()? {
            url::Host::Domain(host) => host,
            url::Host::Ipv4(ip) => return Some(ip.into()),
            url::Host::Ipv6(ip) => return Some(IpAddr::V6(ip).to_canonical()),
        };
        let now = now();
        {
            let cache = self.cache.lock().await;
            if let Some((at, address)) = cache.hosts.get(&host)
                && now.saturating_sub(*at) < ERROR_TTL
            {
                return Some(*address);
            }
        }
        let address = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((host.as_str(), 0)),
        )
        .await
        .ok()?
        .ok()?
        .next()?
        .ip()
        .to_canonical();
        let mut cache = self.cache.lock().await;
        if cache.hosts.len() >= MAX_ENTRIES {
            cache
                .hosts
                .retain(|_, (at, _)| now.saturating_sub(*at) < ERROR_TTL);
            if cache.hosts.len() >= MAX_ENTRIES {
                cache.hosts.clear();
            }
        }
        cache.hosts.insert(host, (now, address));
        Some(address)
    }

    pub async fn info(&self, host: &str) -> Value {
        let Some(ip) = self.lookup(host).await else {
            return json!({"ip":null,"error":"dns"});
        };
        if private_address(ip) {
            return json!({"ip":ip,"private":true});
        }
        let now = now();
        {
            let cache = self.cache.lock().await;
            if let Some(entry) = cache.addresses.get(&ip)
                && now.saturating_sub(entry.at) < if entry.error { ERROR_TTL } else { IP_TTL }
            {
                return with_ip(entry.data.clone(), ip);
            }
            if now < cache.pause_until {
                return json!({"ip":ip,"error":"rate"});
            }
        }
        let data = self
            .fetch(ip)
            .await
            .unwrap_or_else(|_| json!({"error":"lookup"}));
        let error = data.get("error").is_some();
        let mut cache = self.cache.lock().await;
        if data["error"] == "rate" {
            cache.pause_until = now + RATE_PAUSE;
        } else {
            if cache.addresses.len() >= MAX_ENTRIES
                && let Some(oldest) = cache
                    .addresses
                    .iter()
                    .min_by_key(|(_, entry)| entry.at)
                    .map(|(ip, _)| *ip)
            {
                cache.addresses.remove(&oldest);
            }
            cache.addresses.insert(
                ip,
                Entry {
                    data: data.clone(),
                    at: now,
                    error,
                },
            );
            if !error {
                let stored: HashMap<_, _> = cache
                    .addresses
                    .iter()
                    .filter(|(_, entry)| !entry.error)
                    .collect();
                if let Ok(contents) = serde_json::to_vec(&stored) {
                    let temporary = self.file.with_extension("tmp");
                    if tokio::fs::write(&temporary, contents).await.is_ok() {
                        let _ = tokio::fs::rename(temporary, &self.file).await;
                    }
                }
            }
        }
        with_ip(data, ip)
    }

    async fn fetch(&self, ip: IpAddr) -> Result<Value> {
        let mut request = self
            .client
            .get(format!("https://ipinfo.io/{ip}/json"))
            .header("accept", "application/json");
        if let Some(token) = &self.token {
            request = request.query(&[("token", token)]);
        }
        let mut response = request.send().await?;
        if response.status() == axum::http::StatusCode::TOO_MANY_REQUESTS {
            return Ok(json!({"error":"rate"}));
        }
        response.error_for_status_ref()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > 256 * 1024 {
                bail!("IP information response is too large");
            }
            bytes.extend_from_slice(&chunk);
        }
        let data: Value = serde_json::from_slice(&bytes)?;
        let text = |key| data[key].as_str().unwrap_or_default();
        let organization = text("org");
        let (first, rest) = organization.split_once(' ').unwrap_or((organization, ""));
        let (asn, organization) = if first.strip_prefix("AS").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            (first, rest.trim_start())
        } else {
            ("", organization)
        };
        Ok(
            json!({"asn":asn,"org":organization,"country":text("country"),"region":text("region"),"city":text("city"),"hostname":text("hostname")}),
        )
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn with_ip(mut value: Value, ip: IpAddr) -> Value {
    if !value.is_object() {
        value = json!({"error":"lookup"});
    }
    value["ip"] = json!(ip);
    value
}

fn private_address(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || first == 0
                || first >= 224
                || (first == 100 && (64..=127).contains(&second))
                || ip == Ipv4Addr::BROADCAST
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
        }
    }
}

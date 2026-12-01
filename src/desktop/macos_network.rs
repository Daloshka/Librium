use anyhow::{Context, Result, bail};
use objc2_cf_network as cf;
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType, CFURL};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    time::Duration,
};

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Routes {
    mode: Mode,
    domains: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    All,
    Only,
    Except,
}

impl Routes {
    pub fn parse(value: Value) -> Result<Self> {
        let mut routes: Self = serde_json::from_value(value).context("proxyRoutes.invalid")?;
        if routes.domains.len() > 100 {
            bail!("proxyRoutes.invalid");
        }
        let mut seen = BTreeSet::new();
        for domain in &mut routes.domains {
            let input = domain.trim().strip_prefix("*.").unwrap_or(domain.trim());
            let input = input.strip_suffix('.').unwrap_or(input);
            if input.len() > 253
                || input
                    .chars()
                    .any(|c| c.is_whitespace() || "/:?#@\\%".contains(c))
            {
                bail!("proxyRoutes.invalid");
            }
            let url::Host::Domain(host) = url::Host::parse(input).context("proxyRoutes.invalid")?
            else {
                bail!("proxyRoutes.invalid");
            };
            if host.len() > 253
                || !host.contains('.')
                || host.ends_with(".local")
                || host.ends_with(".localhost")
                || host.split('.').any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
            {
                bail!("proxyRoutes.invalid");
            }
            *domain = host;
        }
        routes.domains.retain(|domain| seen.insert(domain.clone()));
        if routes.mode != Mode::All && routes.domains.is_empty() {
            bail!("proxyRoutes.empty");
        }
        Ok(routes)
    }

    pub fn pac(&self, port: u16) -> String {
        let mode = json!(self.mode);
        let domains = json!(self.domains);
        format!(
            r#"function FindProxyForURL(url, host) {{
  host = host.toLowerCase().replace(/\.$/, '');
  var localV4 = /^[0-9.]+$/.test(host) && /^(?:(?:127|10)\.|192\.168\.|169\.254\.|172\.(?:1[6-9]|2[0-9]|3[01])\.)/.test(host);
  var localV6 = /^(?:::1$|fe[89ab][0-9a-f]:|f[cd][0-9a-f]{{2}}:)/.test(host.replace(/^\[|\]$/g, ''));
  if ((host.indexOf(':') < 0 && isPlainHostName(host)) || dnsDomainIs(host, '.localhost') || dnsDomainIs(host, '.local') || localV4 || localV6) return 'DIRECT';
  var mode = {mode};
  if (mode !== 'all') {{
    var domains = {domains};
    var matched = false;
    for (var i = 0; i < domains.length; i++) {{
      if (host === domains[i] || dnsDomainIs(host, '.' + domains[i])) {{ matched = true; break; }}
    }}
    if (mode === 'only' ? !matched : matched) return 'DIRECT';
  }}
  return 'PROXY 127.0.0.1:{port}; DIRECT';
}}"#
        )
    }

    fn checks(&self) -> [(String, bool); 2] {
        if self.mode == Mode::All {
            return [
                ("http://example.com/".into(), true),
                ("https://example.com/".into(), true),
            ];
        }
        let probe = (0..)
            .map(|id| format!("librium-check-{id}.invalid"))
            .find(|domain| !self.domains.contains(domain))
            .expect("unused test domain");
        [
            (
                format!("https://{}/", self.domains[0]),
                self.mode == Mode::Only,
            ),
            (format!("http://{probe}/"), self.mode == Mode::Except),
        ]
    }
}

pub struct ProxySettings(HashMap<String, String>);

impl ProxySettings {
    pub async fn read() -> Result<Self> {
        Ok(Self::parse(
            &command("/usr/sbin/scutil", &["--proxy"]).await?,
        ))
    }

    fn parse(output: &str) -> Self {
        Self(
            output
                .lines()
                .filter_map(|line| {
                    let (key, value) = line.strip_prefix("  ")?.split_once(" : ")?;
                    let valid = !key.is_empty()
                        && key
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
                    valid.then(|| (key.to_owned(), value.trim().to_owned()))
                })
                .collect(),
        )
    }

    pub fn has_proxy(&self) -> bool {
        [
            "HTTPEnable",
            "HTTPSEnable",
            "SOCKSEnable",
            "ProxyAutoConfigEnable",
            "ProxyAutoDiscoveryEnable",
        ]
        .iter()
        .any(|key| self.0.get(*key).is_some_and(|value| value == "1"))
    }

    pub fn pac_url(&self) -> Option<&str> {
        if self
            .0
            .get("ProxyAutoConfigEnable")
            .is_some_and(|value| value == "1")
        {
            self.0.get("ProxyAutoConfigURLString").map(String::as_str)
        } else {
            None
        }
    }
}

pub async fn command(path: &str, args: &[&str]) -> Result<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new(path)
            .args(args)
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !output.status.success() {
        bail!("{path} failed with {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub async fn snapshot() -> Value {
    let (connections, ipv4, ipv6) = tokio::join!(
        command("/usr/sbin/scutil", &["--nc", "list"]),
        command("/sbin/route", &["-n", "get", "default"]),
        command("/sbin/route", &["-n", "get", "-inet6", "default"]),
    );
    let ipv4 = interface(ipv4.as_deref().unwrap_or_default());
    let ipv6 = interface(ipv6.as_deref().unwrap_or_default());
    let mut profiles = Vec::new();
    if let Ok(connections) = &connections {
        for line in connections.lines() {
            if let Some(profile) = profile(line) {
                profiles.push(profile);
            }
        }
    }
    profiles.sort_by_key(|profile| {
        (
            profile["status"] != "connected",
            profile["name"].as_str().unwrap_or_default().to_lowercase(),
        )
    });
    let defaults = [ipv4, ipv6];
    let mut tunnels: BTreeSet<String> = defaults
        .iter()
        .filter(|name| tunnel(name))
        .map(|name| (*name).into())
        .collect();
    if let Ok(adapters) = if_addrs::get_if_addrs() {
        for adapter in adapters {
            if tunnel(&adapter.name)
                && match adapter.ip() {
                    IpAddr::V4(address) => !address.is_loopback() && !address.is_link_local(),
                    IpAddr::V6(address) => {
                        !address.is_loopback() && !address.is_unicast_link_local()
                    }
                }
            {
                tunnels.insert(adapter.name);
            }
        }
    }
    let active = profiles
        .iter()
        .any(|profile| profile["status"] == "connected")
        || defaults.iter().any(|name| tunnel(name));
    let vpn = if active {
        Some(true)
    } else if connections.is_ok() && (!ipv4.is_empty() || !ipv6.is_empty()) {
        Some(false)
    } else {
        None
    };
    json!({"vpn":vpn,"profiles":profiles,"defaults":{"ipv4":ipv4,"ipv6":ipv6},"tunnels":tunnels})
}

fn interface(result: &str) -> &str {
    result
        .lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix("interface:")
                .and_then(|value| value.split_ascii_whitespace().next())
        })
        .unwrap_or_default()
}

fn tunnel(name: &str) -> bool {
    ["utun", "tun", "tap", "ppp", "ipsec", "wg"]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

fn profile(line: &str) -> Option<Value> {
    let line = line
        .trim_start_matches([' ', '\t', '*'])
        .strip_prefix('(')?;
    let (status, line) = line.split_once(')')?;
    let mut fields = line.split_ascii_whitespace();
    let id = uuid::Uuid::parse_str(fields.next()?).ok()?;
    let kind = fields.next()?;
    if !kind.eq_ignore_ascii_case("VPN") {
        let lower = line.to_ascii_lowercase();
        if !["[ppp:pptp]", "[ppp:l2tp]", "[ppp:ipsec]", "[ipsec:ipsec]"]
            .iter()
            .any(|family| lower.contains(family))
        {
            return None;
        }
    }
    let (_, quoted) = line.split_once('"')?;
    let (name, _) = quoted.rsplit_once('"')?;
    let status = status.to_ascii_lowercase();
    let status = if matches!(
        status.as_str(),
        "connected" | "connecting" | "disconnecting" | "disconnected"
    ) {
        &status
    } else {
        "unknown"
    };
    Some(json!({"id":id.to_string(),"name":name,"status":status}))
}

type Proxy = CFDictionary<CFString, CFType>;

fn first_proxy(proxies: &CFArray) -> Option<CFRetained<Proxy>> {
    let proxies: &CFArray<CFType> = unsafe { proxies.cast_unchecked() };
    let dictionary = proxies.get(0)?.downcast::<CFDictionary>().ok()?;
    Some(unsafe { CFRetained::cast_unchecked(dictionary) })
}

pub fn verifies(routes: &Routes, port: u16, pac_url: &str) -> bool {
    let Some(settings) = (unsafe { cf::CFNetworkCopySystemProxySettings() }) else {
        return false;
    };
    let pac = CFString::from_str(&routes.pac(port));
    for (target, proxied) in routes.checks() {
        let Some(target) = CFURL::from_string(None, &CFString::from_str(&target), None) else {
            return false;
        };
        let proxies = unsafe { cf::CFNetworkCopyProxiesForURL(&target, &settings) };
        let Some(proxy) = first_proxy(&proxies) else {
            return false;
        };
        let Some(url) = proxy
            .get(unsafe { cf::kCFProxyAutoConfigurationURLKey })
            .and_then(|url| url.downcast::<CFURL>().ok())
        else {
            return false;
        };
        if url.string().to_string() != pac_url {
            return false;
        }
        if !evaluate_pac(&pac, &target, port, proxied) {
            return false;
        }
    }
    true
}

fn evaluate_pac(pac: &CFString, target: &CFURL, port: u16, proxied: bool) -> bool {
    let Some(proxies) = (unsafe {
        cf::CFNetworkCopyProxiesForAutoConfigurationScript(pac, target, std::ptr::null_mut())
    }) else {
        return false;
    };
    let Some(first) = first_proxy(&proxies) else {
        return false;
    };
    let Some(kind) = first
        .get(unsafe { cf::kCFProxyTypeKey })
        .and_then(|value| value.downcast::<CFString>().ok())
    else {
        return false;
    };
    if !proxied {
        return &*kind == unsafe { cf::kCFProxyTypeNone };
    }
    let host = first
        .get(unsafe { cf::kCFProxyHostNameKey })
        .and_then(|value| value.downcast::<CFString>().ok());
    let actual_port = first
        .get(unsafe { cf::kCFProxyPortNumberKey })
        .and_then(|value| value.downcast::<CFNumber>().ok());
    (&*kind == unsafe { cf::kCFProxyTypeHTTP } || &*kind == unsafe { cf::kCFProxyTypeHTTPS })
        && host.is_some_and(|host| *host == *CFString::from_str("127.0.0.1"))
        && actual_port.and_then(|number| number.as_i64()) == Some(i64::from(port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_evaluates_site_routes_and_loopback_fallback() {
        let routes = Routes::parse(json!({"mode":"only", "domains":["*.Example.COM."]})).unwrap();
        let pac = CFString::from_str(&routes.pac(8080));
        for (url, proxied) in [
            ("https://example.com/", true),
            ("http://api.example.com/", true),
            ("https://notexample.com/", false),
            ("http://127.0.0.1:8080/", false),
        ] {
            let url = CFURL::from_string(None, &CFString::from_str(url), None).unwrap();
            assert!(evaluate_pac(&pac, &url, 8080, proxied));
        }
    }

    #[test]
    fn scoped_settings_do_not_look_like_a_global_proxy() {
        let settings = ProxySettings::parse(
            "<dictionary> {\n  HTTPEnable : 0\n  __SCOPED__ : <dictionary> {\n    en0 : <dictionary> {\n      HTTPEnable : 1\n    }\n  }\n}",
        );
        assert!(!settings.has_proxy());
        assert_eq!(settings.pac_url(), None);
        assert!(profile("* (Connected) 11111111-2222-3333-4444-555555555555 VPN (com.example.vpn) \"Work VPN\" [VPN:WireGuard]").is_some());
    }
}

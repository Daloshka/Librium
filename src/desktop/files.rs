use crate::{App, capture::PayloadView};
use anyhow::{Context, Result, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf, time::Duration};

const OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
const RULES_LIMIT: u64 = 16 * 1024 * 1024;
const RULE_KEYS: [&str; 5] = [
    "ignore_hosts",
    "rewrites",
    "response_rewrites",
    "delays",
    "mocks",
];

async fn save(name: String, filter: &[&str], data: Vec<u8>) -> Result<Option<PathBuf>> {
    let mut dialog = rfd::AsyncFileDialog::new().set_file_name(name);
    if !filter.is_empty() {
        dialog = dialog.add_filter("File", filter);
    }
    let Some(file) = dialog.save_file().await else {
        return Ok(None);
    };
    tokio::fs::write(file.path(), data).await?;
    Ok(Some(file.path().to_owned()))
}

pub async fn save_certificate(pem: &str) -> Result<bool> {
    Ok(
        save("librium-ca.crt".into(), &["crt"], pem.as_bytes().to_vec())
            .await?
            .is_some(),
    )
}

pub fn decode(payload: &PayloadView) -> Result<Value> {
    let (bytes, encoding, decoded) = body(payload)?;
    Ok(json!({
        "decoded": decoded,
        "encoding": encoding,
        "size": bytes.len(),
        "base64": if decoded { BASE64_STANDARD.encode(bytes) } else { String::new() },
    }))
}

pub fn body(payload: &PayloadView) -> Result<(Vec<u8>, String, bool)> {
    let encoding = header(payload, "content-encoding")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let bytes = BASE64_STANDARD.decode(&payload.base64)?;
    if matches!(encoding.as_str(), "" | "identity") {
        return Ok((bytes, String::new(), true));
    }
    if !payload.complete || payload.truncated {
        return Ok((bytes, encoding, false));
    }
    let decompressed = match encoding.as_str() {
        "gzip" | "x-gzip" => bounded(flate2::read::MultiGzDecoder::new(bytes.as_slice())),
        "deflate" => bounded(flate2::read::ZlibDecoder::new(bytes.as_slice()))
            .or_else(|_| bounded(flate2::read::DeflateDecoder::new(bytes.as_slice()))),
        "br" => bounded(brotli::Decompressor::new(bytes.as_slice(), 8192)),
        "zstd" => zstd::stream::read::Decoder::new(bytes.as_slice()).and_then(bounded),
        _ => return Ok((bytes, encoding, false)),
    };
    match decompressed {
        Ok(decoded) => Ok((decoded, encoding, true)),
        Err(_) => Ok((bytes, encoding, false)),
    }
}

fn bounded(reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > OUTPUT_LIMIT {
        return Err(std::io::Error::other("Decoded body is too large"));
    }
    Ok(bytes)
}

pub fn header<'a>(payload: &'a PayloadView, header: &str) -> Option<&'a str> {
    payload
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(header))
        .map(|(_, value)| value.as_str())
}

pub async fn save_media(payload: PayloadView, url: &str, id: u64) -> Result<bool> {
    if !payload.complete || payload.truncated {
        bail!("The recorded body is incomplete");
    }
    let name = media_name(url, id, &payload);
    let (bytes, encoding, decoded) = tokio::task::spawn_blocking(move || body(&payload)).await??;
    if !decoded {
        bail!("Could not decode the {encoding} body");
    }
    Ok(save(name, &[], bytes).await?.is_some())
}

fn media_name(url: &str, id: u64, payload: &PayloadView) -> String {
    let tail = url::Url::parse(url)
        .ok()
        .and_then(|url| url.path_segments()?.next_back().map(str::to_owned))
        .filter(|tail| !tail.is_empty())
        .unwrap_or_else(|| "media".into());
    let mut name: String = percent_encoding::percent_decode_str(&tail)
        .decode_utf8_lossy()
        .chars()
        .take(180)
        .map(|character| {
            if character.is_control() || "<>:\"/\\|?*".contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect();
    name.truncate(name.trim_end_matches(['.', ' ']).len());
    let basename = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_lowercase();
    if name.is_empty()
        || matches!(basename.as_str(), "con" | "prn" | "aux" | "nul")
        || matches!(
            basename.as_bytes(),
            [b'c', b'o', b'm', b'1'..=b'9'] | [b'l', b'p', b't', b'1'..=b'9']
        )
    {
        name = format!("media-{id}");
    }
    let mime = header(payload, "content-type").map(|value| {
        value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    });
    if let Some(ext) = mime.as_deref().and_then(extension)
        && !name.to_ascii_lowercase().ends_with(&format!(".{ext}"))
    {
        name.push('.');
        name.push_str(ext);
    }
    name
}

fn extension(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/avif" => "avif",
        "image/bmp" => "bmp",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "audio/ogg" | "application/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/flac" => "flac",
        "audio/mp4" => "m4a",
        "audio/aac" => "aac",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "application/json" | "application/ld+json" | "application/manifest+json" => "json",
        "text/html" | "application/xhtml+xml" => "html",
        "text/plain" | "application/x-www-form-urlencoded" | "text/event-stream" => "txt",
        "text/css" => "css",
        "text/javascript" | "application/javascript" | "application/x-javascript" => "js",
        "application/xml" | "text/xml" => "xml",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/wasm" => "wasm",
        "font/woff2" => "woff2",
        "font/woff" => "woff",
        "font/ttf" => "ttf",
        "text/csv" => "csv",
        "text/markdown" => "md",
        _ => return None,
    })
}

pub fn certificate_der(pem: &str) -> Result<Vec<u8>> {
    let (remaining, pem) = x509_parser::pem::parse_x509_pem(pem.as_bytes())
        .map_err(|error| anyhow::anyhow!("Invalid certificate: {error}"))?;
    if !remaining.iter().all(u8::is_ascii_whitespace) || pem.label != "CERTIFICATE" {
        bail!("Invalid certificate");
    }
    let cert = pem
        .parse_x509()
        .map_err(|error| anyhow::anyhow!("Invalid certificate: {error}"))?;
    if !cert.is_ca() || cert.subject() != cert.issuer() || cert.verify_signature(None).is_err() {
        bail!("A self-signed CA certificate is required");
    }
    Ok(pem.contents)
}

pub async fn install_certificate(pem: &str, russian: bool) -> Result<()> {
    certificate_der(pem)?;
    #[cfg(target_os = "macos")]
    let command = {
        let script = r#"set -eu
file=$(/usr/bin/mktemp /private/tmp/librium-ca.XXXXXX)
trap '/bin/rm -f "$file"' EXIT
/usr/bin/printf '%s\n' "$1" > "$file"
/usr/bin/security add-trusted-cert -d -r trustRoot -p ssl -k /Library/Keychains/System.keychain "$file""#;
        let prompt = if russian {
            "Librium запрашивает разрешение на добавление сертификата в системную связку ключей."
        } else {
            "Librium requests permission to add its certificate to the System keychain."
        };
        let mut command = tokio::process::Command::new("/usr/bin/osascript");
        command.args([
            "-e", "on run argv", "-e",
            "do shell script (\"/bin/sh -c \" & quoted form of (item 1 of argv) & \" librium-ca \" & quoted form of (item 2 of argv)) with prompt (item 3 of argv) with administrator privileges",
            "-e", "end run", script, pem, prompt,
        ]);
        command
    };
    #[cfg(windows)]
    let (command, _file) = {
        use std::io::Write;
        let _ = russian;
        let mut file = tempfile::Builder::new().suffix(".crt").tempfile()?;
        file.write_all(pem.as_bytes())?;
        let mut command = tokio::process::Command::new("certutil.exe");
        command
            .args(["-user", "-addstore", "Root"])
            .arg(file.path())
            .creation_flags(0x08000000);
        (command, file)
    };
    let mut command = command;
    let output = tokio::time::timeout(
        Duration::from_secs(120),
        command.kill_on_drop(true).output(),
    )
    .await??;
    if !output.status.success() {
        let message = if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        let message: String = String::from_utf8_lossy(message)
            .trim()
            .chars()
            .take(400)
            .collect();
        bail!("Certificate installation failed: {message}");
    }
    Ok(())
}

pub async fn export_rules(app: &App) -> Result<Value> {
    let mut settings = serde_json::to_value(app.settings.read().unwrap().clone())?;
    settings["librium_rules"] = json!(1);
    let file = save(
        "librium-rules.json".into(),
        &["json"],
        serde_json::to_vec_pretty(&settings)?,
    )
    .await?;
    Ok(json!(file))
}

pub async fn pick_file(extensions: &[&str], size_limit: u64) -> Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;
    let file = rfd::AsyncFileDialog::new()
        .add_filter("File", extensions)
        .pick_file()
        .await;
    let Some(file) = file else {
        return Ok(None);
    };
    let file = tokio::fs::File::open(file.path()).await?;
    let mut contents = Vec::new();
    file.take(size_limit + 1).read_to_end(&mut contents).await?;
    if contents.len() as u64 > size_limit {
        bail!("The selected file is too large");
    }
    Ok(Some(contents))
}

pub async fn import_rules(input: &Value) -> Result<Option<(String, Vec<&'static str>)>> {
    let mut value: Value = match input {
        Value::String(contents) if contents.len() as u64 <= RULES_LIMIT => {
            serde_json::from_str(contents)
        }
        Value::Null => {
            let Some(contents) = pick_file(&["json"], RULES_LIMIT).await? else {
                return Ok(None);
            };
            serde_json::from_slice(&contents)
        }
        _ => bail!("Invalid rule file"),
    }
    .context("Invalid rule file")?;
    let mut rules = serde_json::Map::new();
    let mut keys = Vec::new();
    let value = value.as_object_mut().context("Invalid rule file")?;
    for key in RULE_KEYS {
        if let Some(rule) = value.remove(key) {
            rules.insert(key.into(), rule);
            keys.push(key);
        }
    }
    if keys.is_empty() {
        bail!("The file does not contain Librium rules");
    }
    Ok(Some((serde_json::to_string(&rules)?, keys)))
}

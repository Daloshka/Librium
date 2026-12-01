use crate::{
    App,
    capture::{self, ImportedExchange, PayloadView, SavedExchange, Summary},
    storage::{Rule, Search, Store},
    websocket::ImportedFrame,
};
use anyhow::{Context, Result, bail};
use axum::http::StatusCode;
use base64::{
    Engine,
    prelude::{BASE64_STANDARD, BASE64_STANDARD_NO_PAD},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufWriter, Read, Write},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const MAX_FILE: u64 = 512 * 1024 * 1024;
const CHUNK: usize = 1024 * 1024;

#[derive(Default)]
pub struct Uploads(tokio::sync::Mutex<HashMap<String, Upload>>);

struct Upload {
    file: tokio::fs::File,
    temporary: tempfile::NamedTempFile,
    size: u64,
    received: u64,
    touched: Instant,
}

impl Uploads {
    pub async fn begin(&self, size: u64) -> Result<Value> {
        if size > MAX_FILE {
            bail!("The HAR file is too large");
        }
        let mut uploads = self.0.lock().await;
        uploads.retain(|_, upload| upload.touched.elapsed() < Duration::from_secs(60));
        if uploads.len() >= 4 {
            bail!("Too many HAR files are being imported");
        }
        let temporary = tempfile::NamedTempFile::new()?;
        let file = tokio::fs::File::from_std(temporary.reopen()?);
        let id = uuid::Uuid::new_v4().simple().to_string();
        uploads.insert(
            id.clone(),
            Upload {
                file,
                temporary,
                size,
                received: 0,
                touched: Instant::now(),
            },
        );
        Ok(json!(id))
    }

    pub async fn append(&self, id: &str, data: &str) -> Result<Value> {
        use tokio::io::AsyncWriteExt;
        if data.len() > CHUNK.div_ceil(3) * 4 {
            bail!("Invalid HAR file chunk");
        }
        let data = BASE64_STANDARD.decode(data)?;
        let size = data.len();
        let mut uploads = self.0.lock().await;
        let upload = uploads
            .get_mut(id)
            .context("HAR upload is no longer active")?;
        if size > CHUNK || upload.received + size as u64 > upload.size {
            bail!("Invalid HAR file chunk");
        }
        upload.file.write_all(&data).await?;
        upload.received += size as u64;
        upload.touched = Instant::now();
        Ok(Value::Null)
    }

    pub async fn finish(&self, id: &str, app: &App) -> Result<Value> {
        use tokio::io::AsyncWriteExt;
        let Upload {
            mut file,
            temporary,
            size,
            received,
            ..
        } = self
            .0
            .lock()
            .await
            .remove(id)
            .context("HAR upload is no longer active")?;
        if size != received {
            bail!("The HAR upload is incomplete");
        }
        file.flush().await?;
        drop(file);
        let result = import_reader(app, std::io::BufReader::new(temporary.reopen()?)).await;
        drop(temporary);
        result
    }

    pub async fn abort(&self, id: &str) -> Value {
        self.0.lock().await.remove(id);
        Value::Null
    }
}

pub async fn import(app: &App, input: &Value) -> Result<Value> {
    let source = match input {
        Value::String(contents) if contents.len() as u64 <= MAX_FILE => {
            contents.as_bytes().to_vec()
        }
        Value::Null => {
            let Some(contents) = super::files::pick_file(&["har", "json"], MAX_FILE).await? else {
                return Ok(Value::Null);
            };
            contents
        }
        _ => bail!("Invalid HAR file"),
    };
    import_reader(app, std::io::Cursor::new(source)).await
}

pub async fn import_reader(app: &App, source: impl Read + Send + 'static) -> Result<Value> {
    let history = app.history.clone();
    tokio::task::spawn_blocking(move || {
        let rows = import_rows(source)?;
        let count = capture::with_writer(&history, |history| {
            let count = history.import(rows)?;
            history.flush()?;
            Ok(count)
        })?;
        Ok(json!(count))
    })
    .await?
}

fn import_rows(reader: impl Read) -> Result<Vec<ImportedExchange>> {
    let mut har: Value = serde_json::from_reader(reader).context("Invalid HAR file")?;
    let entries = har["log"]["entries"]
        .as_array_mut()
        .context("The file is missing HAR entries")?;
    if entries.len() > 100_000 {
        bail!("The HAR file has too many entries");
    }
    let mut rows = Vec::new();
    for entry in entries.drain(..) {
        let request = &entry["request"];
        let response = &entry["response"];
        let Some(url) = request["url"].as_str() else {
            continue;
        };
        let request_body = content_bytes(&request["postData"])?;
        let response_body = content_bytes(&response["content"])?;
        let status = response["status"]
            .as_u64()
            .and_then(|status| u16::try_from(status).ok())
            .filter(|status| *status != 0);
        let date = string(&entry["startedDateTime"], "");
        let started = OffsetDateTime::parse(date, &Rfc3339).map_or(0, |value| {
            u64::try_from(value.unix_timestamp_nanos() / 1_000_000).unwrap_or_default()
        });
        let version = string(&request["httpVersion"], "").to_ascii_uppercase();
        let size = response_body.len();
        let request = import_payload(&request["headers"], request_body, &request["bodySize"]);
        let response = import_payload(
            &response["headers"],
            response_body,
            &response["content"]["size"],
        );
        let content_type = super::files::header(&response, "content-type")
            .unwrap_or_else(|| string(&entry["response"]["content"]["mimeType"], ""))
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let meta = &entry["_librium"];
        let frames = entry["_webSocketMessages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|frame| {
                let data = frame["data"].as_str()?;
                let kind = frame_kind(frame["opcode"].as_u64().unwrap_or(1));
                let base64 = if kind != "TEXT" && BASE64_STANDARD.decode(data).is_ok() {
                    data.to_owned()
                } else {
                    BASE64_STANDARD.encode(data)
                };
                let time = frame["time"]
                    .as_f64()
                    .filter(|time| time.is_finite() && *time > 0.0)
                    .map_or(u128::from(started), |time| (time * 1000.0).round() as u128);
                let direction = if frame["type"] == "send" {
                    "sent"
                } else {
                    "received"
                };
                Some(ImportedFrame {
                    time,
                    direction: direction.into(),
                    kind: kind.into(),
                    base64,
                })
            })
            .collect();
        rows.push(ImportedExchange {
            summary: Summary {
                id: 0,
                time: started,
                method: string(&entry["request"]["method"], "GET").to_ascii_uppercase(),
                url: url.into(),
                version: if version == "HTTP/2.0" {
                    "HTTP/2".into()
                } else {
                    version
                },
                content_type,
                status,
                elapsed_ms: entry["time"]
                    .as_f64()
                    .filter(|time| *time >= 0.0)
                    .map(|time| time.round() as u128),
                size,
                error: None,
                finished: true,
                starred: meta["starred"].as_bool().unwrap_or_default(),
                note: string(&meta["note"], "").chars().take(4096).collect(),
                mock: meta["mock"].as_bool().unwrap_or_default(),
                client_ip: None,
            },
            request,
            response,
            frames,
        });
    }
    Ok(rows)
}

fn string<'a>(value: &'a Value, fallback: &'a str) -> &'a str {
    value.as_str().unwrap_or(fallback)
}

fn content_bytes(content: &Value) -> Result<Vec<u8>> {
    let text = string(&content["text"], "");
    if content["encoding"] == "base64" {
        let compact: String = text
            .chars()
            .filter(|character| !character.is_ascii_whitespace())
            .collect();
        return BASE64_STANDARD
            .decode(&compact)
            .or_else(|_| BASE64_STANDARD_NO_PAD.decode(compact))
            .context("Invalid base64 body in HAR");
    }
    Ok(text.as_bytes().to_vec())
}

fn import_payload(headers: &Value, bytes: Vec<u8>, declared: &Value) -> PayloadView {
    let headers = headers
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|header| {
            Some((
                header["name"].as_str()?.to_owned(),
                string(&header["value"], "").to_owned(),
            ))
        })
        .collect();
    let size = declared
        .as_u64()
        .and_then(|size| usize::try_from(size).ok())
        .unwrap_or_default()
        .max(bytes.len());
    PayloadView {
        headers,
        text: String::from_utf8_lossy(&bytes[..bytes.len().min(capture::PREVIEW_LIMIT)])
            .into_owned(),
        base64: BASE64_STANDARD.encode(&bytes),
        size,
        complete: true,
        truncated: size > bytes.len(),
    }
}

pub async fn export(app: &App, query: &Value, options: &Value) -> Result<Value> {
    let search: Search = serde_json::from_value(query.clone()).context("Invalid history filter")?;
    if search.rules.len() > 32 {
        bail!("Too many history filters");
    }
    let redact = options == &Value::Bool(true) || options["redact"] == true;
    let stamp = date(OffsetDateTime::now_utc())
        .chars()
        .take(19)
        .collect::<String>()
        .replace(['T', ':'], "-");
    let file = rfd::AsyncFileDialog::new()
        .set_file_name(format!("librium-{stamp}.har"))
        .add_filter("HAR", &["har"])
        .save_file()
        .await;
    let Some(file) = file else {
        return Ok(Value::Null);
    };
    let app = app.clone();
    tokio::task::spawn_blocking(move || Ok(json!(export_to(&app, search, redact, file.path())?)))
        .await?
}

fn export_to(app: &App, mut search: Search, redact: bool, path: &Path) -> Result<usize> {
    capture::flush_shared(&app.history)?;
    let store = Store::open_reader(&app.history_path)?;
    let temporary =
        tempfile::NamedTempFile::new_in(path.parent().context("Missing HAR output directory")?)?;
    let mut out = BufWriter::new(temporary.as_file());
    write!(
        out,
        "{{\"log\":{{\"version\":\"1.2\",\"creator\":{{\"name\":\"Librium\",\"version\":\"{}\"}},\"entries\":[",
        env!("CARGO_PKG_VERSION")
    )?;
    search.sort = "id".into();
    search.order = "asc".into();
    search.limit = 1000;
    search.offset = 0;
    search.before = None;
    search.rules.push(Rule {
        field: "id".into(),
        op: "gte".into(),
        value: "1".into(),
    });
    let mut count = 0;
    loop {
        let page = store.search(&search)?;
        let Some(last) = page.rows.last() else {
            break;
        };
        search.before.get_or_insert(page.newest);
        search.rules.last_mut().expect("export cursor").value =
            last.id.saturating_add(1).to_string();
        for row in page.rows {
            let Some(exchange) = store.detail(row.id)? else {
                continue;
            };
            if count > 0 {
                out.write_all(b",")?;
            }
            out.write_all(b"\n")?;
            let entry = export_entry(exchange, redact)?;
            if row.status == Some(101) {
                let mut encoded = serde_json::to_vec(&entry)?;
                encoded.pop();
                out.write_all(&encoded)?;
                out.write_all(b",\"_webSocketMessages\":[")?;
                write_frames(&mut out, &store, row.id)?;
                out.write_all(b"]}")?;
            } else {
                serde_json::to_writer(&mut out, &entry)?;
            }
            count += 1;
        }
    }
    out.write_all(b"\n]}}\n")?;
    out.flush()?;
    drop(out);
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(count)
}

fn export_entry(mut exchange: SavedExchange, redact: bool) -> Result<Value> {
    let summary = &exchange.summary;
    if redact {
        for (name, value) in exchange
            .request
            .headers
            .iter_mut()
            .chain(exchange.response.headers.iter_mut())
        {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "authorization"
                    | "proxy-authorization"
                    | "cookie"
                    | "set-cookie"
                    | "x-api-key"
                    | "x-auth-token"
                    | "x-csrf-token"
                    | "x-xsrf-token"
                    | "api-key"
                    | "apikey"
                    | "x-access-token"
                    | "x-amz-security-token"
            ) {
                *value = "«redacted»".into();
            }
        }
    }
    let request = &exchange.request;
    let response = &exchange.response;
    let headers = |payload: &PayloadView| {
        payload
            .headers
            .iter()
            .map(|(name, value)| pair(name, value))
            .collect::<Vec<_>>()
    };
    let query = url::Url::parse(&summary.url)
        .ok()
        .map_or_else(Vec::new, |url| {
            url.query_pairs()
                .map(|(name, value)| pair(&name, &value))
                .collect()
        });
    let version = if summary.version.is_empty() {
        "HTTP/1.1"
    } else {
        &summary.version
    };
    let elapsed = summary
        .elapsed_ms
        .unwrap_or_default()
        .min(u128::from(u64::MAX)) as u64;
    let started = OffsetDateTime::from_unix_timestamp_nanos(i128::from(summary.time) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    let status_text = summary
        .status
        .and_then(|status| StatusCode::from_u16(status).ok()?.canonical_reason())
        .unwrap_or_default();
    let content = payload_content(response, true)?;
    let mut entry = json!({
        "startedDateTime": date(started), "time": elapsed,
        "request": {"method":summary.method,"url":summary.url,"httpVersion":version,
            "cookies":cookies(request, false),"headers":headers(request),"queryString":query,
            "headersSize":-1,"bodySize":request.size},
        "response":{"status":summary.status.unwrap_or_default(),"statusText":status_text,"httpVersion":version,
            "cookies":cookies(response, true),"headers":headers(response),"content":content,
            "redirectURL":super::files::header(response,"location").unwrap_or_default(),"headersSize":-1,"bodySize":response.size},
        "cache":{},"timings":{"send":0,"wait":elapsed,"receive":0},
    });
    if request.size > 0 {
        entry["request"]["postData"] = payload_content(request, false)?;
    }
    if let Some(error) = &summary.error {
        entry["comment"] = json!(error);
    }
    if summary.starred || !summary.note.is_empty() || summary.mock {
        entry["_librium"] =
            json!({"starred":summary.starred, "note":summary.note, "mock":summary.mock});
    }
    Ok(entry)
}

fn pair(name: &str, value: &str) -> Value {
    json!({"name":name,"value":value})
}

fn cookies(payload: &PayloadView, response: bool) -> Vec<Value> {
    let mut cookies = Vec::new();
    let name = if response { "set-cookie" } else { "cookie" };
    for (_, value) in payload
        .headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        let pairs = value
            .split(';')
            .map(str::trim)
            .filter(|pair| !pair.is_empty());
        let parse = |pair: &str| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            json!({"name":name.trim(),"value":value.trim()})
        };
        if !response {
            cookies.extend(pairs.map(parse));
        } else {
            let mut attributes = pairs;
            let mut cookie = attributes.next().map_or_else(|| pair("", ""), parse);
            for item in attributes {
                let (name, value) = item.split_once('=').unwrap_or((item, ""));
                match name.trim().to_ascii_lowercase().as_str() {
                    key @ ("path" | "domain") => cookie[key] = json!(value.trim()),
                    "httponly" => cookie["httpOnly"] = json!(true),
                    "secure" => cookie["secure"] = json!(true),
                    "expires" => {
                        if let Ok(expiration) = httpdate::parse_http_date(value.trim()) {
                            cookie["expires"] = json!(date(system_date(expiration)));
                        }
                    }
                    _ => {}
                }
            }
            cookies.push(cookie);
        }
    }
    cookies
}

fn system_date(time: SystemTime) -> OffsetDateTime {
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    OffsetDateTime::from_unix_timestamp_nanos(nanos).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn date(time: OffsetDateTime) -> String {
    time.format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

fn payload_content(payload: &PayloadView, response: bool) -> Result<Value> {
    let (bytes, encoding, decoded) = super::files::body(payload)?;
    let altered = decoded && !encoding.is_empty();
    let mut value =
        json!({"mimeType":super::files::header(payload, "content-type").unwrap_or_default()});
    match std::str::from_utf8(&bytes) {
        Ok(text) => value["text"] = json!(text),
        Err(_) => {
            value["text"] = json!(BASE64_STANDARD.encode(&bytes));
            value["encoding"] = json!("base64");
        }
    }
    if response {
        value["size"] = json!(if altered { bytes.len() } else { payload.size });
        if altered {
            value["compression"] = json!(bytes.len() as i64 - payload.size as i64);
        }
    }
    if payload.truncated {
        value["comment"] = json!("Body captured partially");
    } else if !payload.complete {
        value["comment"] = json!("Body incomplete");
    } else if !decoded {
        value["comment"] = json!(format!(
            "Body kept as transmitted (Content-Encoding: {encoding})"
        ));
    }
    Ok(value)
}

fn frame_kind(opcode: u64) -> &'static str {
    match opcode {
        2 => "BINARY",
        8 => "CLOSE",
        9 => "PING",
        10 => "PONG",
        _ => "TEXT",
    }
}

fn write_frames(out: &mut impl Write, store: &Store, id: u64) -> Result<()> {
    let mut cursor = 0;
    loop {
        let page = store.ws_page(id, None, Some(cursor))?;
        let messages = page["messages"]
            .as_array()
            .context("Invalid WebSocket history")?;
        if messages.is_empty() {
            break;
        }
        for message in messages {
            let time = message["time"].as_f64().unwrap_or_default() / 1000.0;
            let outbound = message["direction"] == "sent";
            let kind = string(&message["kind"], "TEXT");
            let opcode = match kind {
                "BINARY" => 2,
                "CLOSE" => 8,
                "PING" => 9,
                "PONG" => 10,
                _ => 1,
            };
            let data = if opcode == 1 {
                &message["text"]
            } else {
                &message["base64"]
            };
            if cursor > 0 {
                out.write_all(b",")?;
            }
            serde_json::to_writer(
                &mut *out,
                &json!({"type":if outbound {"send"} else {"receive"},"time":time,"opcode":opcode,"data":data}),
            )?;
            cursor = message["id"]
                .as_i64()
                .context("Invalid WebSocket message ID")?;
        }
        if page["more"] != true {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_and_export_keep_binary_bodies_queries_cookies_and_marks() {
        let fixture = json!({"log":{"entries":[{
            "startedDateTime":"2026-01-03T00:00:00Z",
            "time":23,
            "request":{"url":"https://example.org/a?x=1&x=2","method":"POST",
                "headers":[{"name":"cookie","value":"key=secret"},{"name":"accept","value":"*/*"}],
                "bodySize":3,"postData":{"text":"abc"}},
            "response":{"status":200,"content":{"text":"/wA=","encoding":"base64","size":2}},
            "_librium":{"starred":true,"note":"Keep"},
            "_webSocketMessages":[{"type":"send","opcode":2,"data":"/wA="}]
        }]}});
        let mut rows = import_rows(serde_json::to_vec(&fixture).unwrap().as_slice()).unwrap();
        let row = rows.pop().unwrap();
        assert_eq!(row.frames[0].base64, "/wA=");
        let entry = export_entry(
            SavedExchange {
                summary: row.summary,
                request: row.request,
                response: row.response,
            },
            false,
        )
        .unwrap();
        assert_eq!(entry["response"]["content"]["text"], "/wA=");
        assert_eq!(entry["response"]["content"]["encoding"], "base64");
        assert_eq!(entry["request"]["queryString"][1]["value"], "2");
        assert_eq!(entry["request"]["cookies"][0]["value"], "secret");
        assert_eq!(entry["_librium"]["note"], "Keep");

        let row = import_rows(serde_json::to_vec(&fixture).unwrap().as_slice())
            .unwrap()
            .pop()
            .unwrap();
        let redacted = export_entry(
            SavedExchange {
                summary: row.summary,
                request: row.request,
                response: row.response,
            },
            true,
        )
        .unwrap();
        assert_eq!(redacted["request"]["headers"][0]["value"], "«redacted»");
        assert!(!redacted.to_string().contains("secret"));
    }
}

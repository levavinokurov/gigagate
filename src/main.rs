// gigagate: a local OpenAI-compatible server in front of the GigaChat API (Sber), so that programs that speak
// OpenAI's chat format (DNR AI, OpenCode, …) can use GigaChat.
//
//   GET  /v1/models              — GigaChat's list of models, as OpenAI gives it
//   POST /v1/chat/completions    — a chat request, plain or streamed (SSE), with tools
//
// What it translates:
// - the access token: GigaChat wants a token got with the authorization key and renewed every 30 minutes; done here,
//   the clients send any key;
// - tools: OpenAI's `tools` / `tool_choice` / `tool_calls` / role `tool` ⇄ GigaChat's `functions` / `function_call` /
//   role `function` (one call per answer; several calls of one OpenAI answer become several GigaChat turns);
//   api.aistudio.giga.chat is already OpenAI-compatible, so for it `tools` and messages are passed through unchanged
//   (see `openai_compat`), otherwise GigaChat answers with the call as text (`<invoke ...>`) instead of `tool_calls`;
// - the arguments of a call: a JSON text in OpenAI, a JSON object in GigaChat; a tool's result must be JSON there;
// - GigaChat's `functions_state_id` rides in the id of the call (`call_<id>`), so it comes back with the result;
// - text in parts (OpenAI's content arrays) is joined; pictures are not passed (GigaChat takes them as uploaded files);
// - finish reasons, usage, ids, the streamed chunks.
//
// Settings (environment variables; the key is never kept in a file):
//   GIGACHAT_AUTH_KEY   the authorization key from the GigaChat personal page (Base64 of client_id:secret) — needed
//   GIGACHAT_AUTH_KEY_2 a second key (e.g. GigaChat 4), listened on GIGACHAT_PORT_2
//   GIGACHAT_SCOPE      GIGACHAT_API_PERS (default, individuals), GIGACHAT_API_B2B or GIGACHAT_API_CORP
//   GIGACHAT_PORT       the local port, 8790 by default (listens on 127.0.0.1 only)
//   GIGACHAT_PORT_2     the second local port, 8791 by default
//   GIGACHAT_CA         another file with the root certificate GigaChat's certificate is signed by (PEM or DER);
//                       by default the Russian Trusted Root CA built into the program. It is trusted for this
//                       program's connections only, besides the roots of Windows; the certificate is still checked
//   GIGACHAT_OAUTH_URL, GIGACHAT_API_URL   other addresses, if Sber moves them
//   GIGACHAT_OAUTH_URL_2, GIGACHAT_API_URL_2   other addresses for the second key

mod keystore;
mod manager;

use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::net::ToSocketAddrs;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Config {
    auth_key: String,
    scope: String,
    oauth_url: String,
    api_url: String,
    port: u16,
    /// true if auth_key is already a Bearer token (GigaChat 4 style), not a Basic-Auth credential.
    bearer_token: bool,
    /// How many requests may go to GigaChat at once (the free plan takes one; GigaChat 4 takes more).
    concurrency: usize,
    /// true when the endpoint is already OpenAI-compatible (api.aistudio.giga.chat): tools and messages are then
    /// passed through as OpenAI sends them, instead of being translated into GigaChat's own `functions` format.
    openai_compat: bool,
}

struct State {
    cfg: Config,
    http: ureq::Agent,
    /// The access token and when it ends (ms since 1970).
    token: Mutex<Option<(String, u64)>>,
    /// Serializes OAuth requests: only one runs at a time, and the token cache lock is not held meanwhile.
    token_fetch: Mutex<()>,
    /// How many chat requests are at GigaChat right now; a new one waits while it is at the limit.
    active: Mutex<usize>,
    turn: Condvar,
    /// Uploaded images: their URL (or data URL) → the file id GigaChat gave.
    uploads: Mutex<HashMap<String, String>>,
    /// The last /models answer and when it was got (ms), so clients polling it do not ask GigaChat every time.
    models_cache: Mutex<Option<(u64, Arc<Value>)>>,
}

/// Per-request timing: how long the request waited for GigaChat's queue and for GigaChat itself, the rest is the
/// program's own work (parsing, translating, sending). Kept in a thread-local because each request runs in its thread.
#[derive(Default)]
struct Timing {
    queue_ns: u64,
    upstream_ns: u64,
}

thread_local! {
    static TIMING: RefCell<Timing> = RefCell::new(Timing::default());
}

fn timing_reset() {
    TIMING.with(|t| *t.borrow_mut() = Timing::default());
}

fn timing_add(field: fn(&mut Timing) -> &mut u64, d: Duration) {
    TIMING.with(|t| *field(&mut t.borrow_mut()) += d.as_nanos() as u64);
}

/// Marks the start of waiting for GigaChat (or its queue); the returned guard adds the elapsed time on drop.
struct WaitGuard(fn(&mut Timing) -> &mut u64, Option<Instant>);

impl WaitGuard {
    fn new(field: fn(&mut Timing) -> &mut u64) -> Self {
        WaitGuard(field, Some(Instant::now()))
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if let Some(t) = self.1.take() {
            timing_add(self.0, t.elapsed());
        }
    }
}

fn upstream_wait() -> WaitGuard {
    WaitGuard::new(|t| &mut t.upstream_ns)
}

/// A chat request's turn at GigaChat; the next one goes when this is dropped (a stream holds it to its end).
struct Turn(Arc<State>);

impl Turn {
    fn take(st: &Arc<State>) -> Turn {
        let _wait = WaitGuard::new(|t| &mut t.queue_ns);
        let mut a = st.active.lock().unwrap();
        while *a >= st.cfg.concurrency {
            a = st.turn.wait(a).unwrap();
        }
        *a += 1;
        drop(_wait);
        Turn(st.clone())
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap() -= 1;
        self.0.turn.notify_one();
    }
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The first `max_chars` characters of `s`. Unlike slicing by bytes, it never splits a UTF-8 character
/// (a byte slice on the middle of a character panics).
fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &x in bytes {
        s.push(HEX[(x >> 4) as usize] as char);
        s.push(HEX[(x & 15) as usize] as char);
    }
    s
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    let _ = getrandom::getrandom(&mut b);
    hex(&b)
}

/// A random UUID v4 (GigaChat's RqUID).
fn uuid4() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Check if a key looks like a direct Bearer token (starts with aisk_).
fn is_bearer_token(key: &str) -> bool {
    key.starts_with("aisk_")
}

// ---------- the token ----------

impl State {
    fn token(&self, fresh: bool) -> Result<String, (u16, String)> {
        if self.cfg.bearer_token {
            // GigaChat 4 style: the auth_key is already a Bearer token.
            return Ok(self.cfg.auth_key.clone());
        }
        if !fresh {
            if let Some((t, until)) = self.token.lock().unwrap().as_ref() {
                if *until > now_ms() + 60_000 {
                    return Ok(t.clone());
                }
            }
        }
        // One OAuth request at a time. The token cache lock is not held during the network call, so other requests
        // are not stuck behind it for the whole read timeout (a hung OAuth must not block everything).
        let _fetching = self.token_fetch.lock().unwrap();
        if !fresh {
            // Somebody may have refreshed the token while we were waiting for the OAuth slot.
            if let Some((t, until)) = self.token.lock().unwrap().as_ref() {
                if *until > now_ms() + 60_000 {
                    return Ok(t.clone());
                }
            }
        }
        let r = self
            .http
            .post(&self.cfg.oauth_url)
            .set("Authorization", &format!("Basic {}", self.cfg.auth_key))
            .set("RqUID", &uuid4())
            .set("Accept", "application/json")
            .send_form(&[("scope", &self.cfg.scope)]);
        let v: Value = match r {
            Ok(resp) => resp.into_json().map_err(|e| {
                (
                    502,
                    format!("GigaChat: непонятный ответ на запрос токена: {e}"),
                )
            })?,
            Err(e) => return Err(upstream_error("токен", e)),
        };
        let t = v["access_token"]
            .as_str()
            .ok_or((502, "GigaChat не выдал токен".to_string()))?
            .to_string();
        // expires_at is in ms; a token lives 30 minutes.
        let until = v["expires_at"].as_u64().unwrap_or(now_ms() + 29 * 60_000);
        *self.token.lock().unwrap() = Some((t.clone(), until));
        Ok(t)
    }

    /// A request to the GigaChat API with the token; a refused token is renewed once.
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<ureq::Response, (u16, String)> {
        let url = format!("{}{}", self.cfg.api_url, path);
        // Serialize once, then drop the tree: while waiting for GigaChat only the bytes stay in memory, and a big
        // request is not kept twice (tree + serialized copy) for the whole upstream call.
        let json: Option<Vec<u8>> =
            body.map(|b| serde_json::to_vec(&b).unwrap_or_else(|_| b"{}".to_vec()));
        let _wait = upstream_wait();
        let (mut renewed, mut fresh, mut busy) = (false, false, 0u32);
        loop {
            let token = self.token(std::mem::take(&mut fresh))?;
            let mut req = self
                .http
                .request(method, &url)
                .set("Authorization", &format!("Bearer {token}"))
                .set("Accept", "application/json");
            if json.is_some() {
                req = req.set("Content-Type", "application/json");
            }
            let r = match &json {
                Some(b) => req.send_bytes(b),
                None => req.call(),
            };
            match r {
                Ok(resp) => return Ok(resp),
                Err(ureq::Error::Status(401, _)) if !renewed => {
                    renewed = true;
                    fresh = true;
                    continue;
                }
                // The free plan takes one request at a time: wait and try again (about a minute in all).
                Err(ureq::Error::Status(429, _)) if busy < 8 => {
                    busy += 1;
                    std::thread::sleep(std::time::Duration::from_millis(
                        500 * (1u64 << busy.min(4)),
                    ));
                    continue;
                }
                Err(e) => return Err(upstream_error(path, e)),
            }
        }
    }

    /// Uploads an image to GigaChat's file storage and returns its id (cached by URL).
    fn upload_image(&self, url: &str) -> Result<String, (u16, String)> {
        if let Some(id) = self.uploads.lock().unwrap().get(url) {
            return Ok(id.clone());
        }
        let (mime, data) = if let Some(rest) = url.strip_prefix("data:") {
            let (meta, b64) = rest
                .split_once(',')
                .ok_or((400, "Плохой data URL картинки".to_string()))?;
            if !meta.ends_with(";base64") {
                return Err((400, "Картинка в data URL должна быть base64".to_string()));
            }
            let mime = meta
                .split(';')
                .next()
                .filter(|m| m.starts_with("image/"))
                .unwrap_or("image/png")
                .to_string();
            (
                mime,
                base64_decode(b64).ok_or((400, "base64 картинки не читается".to_string()))?,
            )
        } else if url.starts_with("http://") || url.starts_with("https://") {
            // SSRF guard: only public hosts; localhost and private networks are refused (an internal page must not be
            // uploaded to GigaChat or read through an error message).
            check_public_host(url)?;
            let resp = self.http.get(url).call().map_err(image_fetch_error)?;
            let mime = resp
                .header("Content-Type")
                .map(|h| {
                    h.split(';')
                        .next()
                        .unwrap_or("image/png")
                        .trim()
                        .to_string()
                })
                .filter(|m| m.starts_with("image/"))
                .unwrap_or_else(|| "image/png".to_string());
            let mut data = Vec::new();
            resp.into_reader()
                .take(15 * 1024 * 1024)
                .read_to_end(&mut data)
                .map_err(|e| (502, format!("Картинка не скачалась: {e}")))?;
            (mime, data)
        } else {
            return Err((
                400,
                format!("Картинка не поддерживается (нужен data: или http(s)): {url}"),
            ));
        };
        let id = self.upload_file(&mime, &data)?;
        // Cache only short http(s) URLs: a data URL is unique per request and can be megabytes long.
        if url.len() <= 2048 {
            let mut cache = self.uploads.lock().unwrap();
            // A convenience cache, not a store: bound both the number of entries and their total size.
            // (Counting characters is cheap and close enough to bytes for ASCII URLs.)
            const MAX_UPLOAD_CACHE_BYTES: usize = 32 * 1024;
            let total: usize = cache.keys().map(|k| k.len()).sum();
            if cache.len() >= 64 || total >= MAX_UPLOAD_CACHE_BYTES {
                cache.clear();
            }
            cache.insert(url.to_string(), id.clone());
        }
        Ok(id)
    }

    /// POST /files as multipart/form-data; a refused token is renewed once.
    fn upload_file(&self, mime: &str, data: &[u8]) -> Result<String, (u16, String)> {
        let _wait = upstream_wait();
        let boundary = format!("----gigachat{}", random_hex(12));
        let ext = match mime {
            "image/jpeg" => "jpg",
            "image/png" => "png",
            "image/tiff" => "tiff",
            "image/bmp" => "bmp",
            _ => "bin",
        };
        let mut body = Vec::new();
        // The `purpose` field is required (GigaChat's own SDK sends it).
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\ngeneral\r\n").as_bytes(),
        );
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image.{ext}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let url = format!("{}/files", self.cfg.api_url);
        let (mut renewed, mut fresh, mut busy) = (false, false, 0u32);
        loop {
            let token = self.token(std::mem::take(&mut fresh))?;
            let r = self
                .http
                .post(&url)
                .set("Authorization", &format!("Bearer {token}"))
                .set("Accept", "application/json")
                .set(
                    "Content-Type",
                    &format!("multipart/form-data; boundary={boundary}"),
                )
                .send_bytes(&body);
            match r {
                Ok(resp) => {
                    let v: Value = resp.into_json().map_err(|e| {
                        (
                            502,
                            format!("GigaChat: непонятный ответ на загрузку файла: {e}"),
                        )
                    })?;
                    return v["id"]
                        .as_str()
                        .map(String::from)
                        .ok_or((502, "GigaChat не вернул id файла".to_string()));
                }
                Err(ureq::Error::Status(401, _)) if !renewed => {
                    renewed = true;
                    fresh = true;
                }
                // The plan may be busy with another request: wait and try again, same as chat requests do.
                Err(ureq::Error::Status(429, _)) if busy < 8 => {
                    busy += 1;
                    std::thread::sleep(std::time::Duration::from_millis(
                        500 * (1u64 << busy.min(4)),
                    ));
                }
                Err(e) => return Err(upstream_error("загрузка файла", e)),
            }
        }
    }
}

fn upstream_error(what: &str, e: ureq::Error) -> (u16, String) {
    match e {
        ureq::Error::Status(code, resp) => {
            let text = resp.into_string().unwrap_or_default();
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v["message"]
                        .as_str()
                        .or(v["error"]["message"].as_str())
                        .map(String::from)
                })
                .unwrap_or(text);
            (code, format!("GigaChat ({what}): {msg}"))
        }
        ureq::Error::Transport(t) => {
            let s = t.to_string();
            let low = s.to_lowercase();
            let hint = if low.contains("certificate")
                || low.contains("сертификат")
                || s.contains("-2146762487")
                || s.contains("0x800B0109")
            {
                " — нет корневого сертификата Минцифры (Russian Trusted Root CA): встроенный сертификат не подошёл, укажите другой в GIGACHAT_CA"
            } else {
                ""
            };
            (502, format!("GigaChat ({what}): нет связи: {s}{hint}"))
        }
    }
}

/// An error while fetching an image from a URL: no response body is passed on (it may be an internal page).
fn image_fetch_error(e: ureq::Error) -> (u16, String) {
    match e {
        ureq::Error::Status(code, _) => (502, format!("Картинка не скачалась: HTTP {code}")),
        ureq::Error::Transport(t) => (502, format!("Картинка не скачалась: {t}")),
    }
}

/// True for addresses the image fetcher must not touch: loopback, private, link-local, CGNAT, multicast.
fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
                || o[0] == 0
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| is_blocked_ip(IpAddr::V4(v4)))
                    .unwrap_or(false)
        }
    }
}

/// Host and port of an http(s) URL (userinfo and path are dropped).
fn url_host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        Some((host.to_string(), port))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                Some((h.to_string(), p.parse().ok()?))
            }
            _ => Some((authority.to_string(), default_port)),
        }
    }
}

/// Refuses image URLs that point to localhost or a private network (checked after DNS resolution).
fn check_public_host(url: &str) -> Result<(), (u16, String)> {
    let Some((host, port)) = url_host_port(url) else {
        return Err((400, "Плохой адрес картинки".to_string()));
    };
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return Err((
            400,
            "Адрес картинки ведёт на локальную сеть — отклонено".to_string(),
        ));
    }
    let addrs = (host.as_str(), port).to_socket_addrs().map_err(|e| {
        (
            502,
            format!("Картинка не скачалась: адрес {host} не разрешается: {e}"),
        )
    })?;
    let mut any = false;
    for a in addrs {
        any = true;
        if is_blocked_ip(a.ip()) {
            return Err((
                400,
                "Адрес картинки ведёт на локальную или частную сеть — отклонено".to_string(),
            ));
        }
    }
    if !any {
        return Err((
            502,
            format!("Картинка не скачалась: адрес {host} не разрешается"),
        ));
    }
    Ok(())
}

// ---------- OpenAI → GigaChat ----------

/// Text of OpenAI content: a string, or the text parts of an array (pictures are left out).
/// Text of OpenAI content, moved out of the value (no copy of large strings).
fn text_of_owned(content: &mut Value) -> String {
    match content {
        Value::String(s) => std::mem::take(s),
        Value::Array(parts) => {
            let parts = std::mem::take(parts);
            parts
                .into_iter()
                .filter_map(|mut p| match p.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") => match p.get_mut("text") {
                        Some(Value::String(s)) => Some(std::mem::take(s)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") | Some("input_text") => {
                    p.get("text").and_then(Value::as_str).map(String::from)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Image URLs in OpenAI content, moved out of the value.
fn image_urls(content: &mut Value) -> Vec<String> {
    let Value::Array(parts) = content else {
        return Vec::new();
    };
    let parts = std::mem::take(parts);
    parts
        .into_iter()
        .filter_map(|mut p| match p.get("type").and_then(Value::as_str) {
            Some("image_url") => match p.get_mut("image_url") {
                Some(Value::String(s)) => Some(std::mem::take(s)),
                Some(u) => match u.get_mut("url") {
                    Some(Value::String(s)) => Some(std::mem::take(s)),
                    _ => None,
                },
                None => None,
            },
            Some("input_image") => match p.get_mut("image_url") {
                Some(Value::String(s)) => Some(std::mem::take(s)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Standard base64 (with or without padding); whitespace is skipped.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
fn base64_encode(data: &[u8]) -> String {
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    base64_encode_into(&data[..data.len() / 3 * 3], &mut out);
    let rem = &data[data.len() / 3 * 3..];
    if rem.len() == 1 {
        let n = (rem[0] as u32) << 16;
        out.push(B64[(n >> 18) as usize & 63]);
        out.push(B64[(n >> 12) as usize & 63]);
        out.extend_from_slice(b"==");
    } else if rem.len() == 2 {
        let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
        out.push(B64[(n >> 18) as usize & 63]);
        out.push(B64[(n >> 12) as usize & 63]);
        out.push(B64[(n >> 6) as usize & 63]);
        out.push(b'=');
    }
    String::from_utf8(out).unwrap_or_default()
}

/// Encodes a slice whose length is a multiple of 3 (no padding needed).
fn base64_encode_into(data: &[u8], out: &mut Vec<u8>) {
    let (chunks, _) = data.as_chunks::<3>();
    for c in chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | c[2] as u32;
        out.push(B64[(n >> 18) as usize & 63]);
        out.push(B64[(n >> 12) as usize & 63]);
        out.push(B64[(n >> 6) as usize & 63]);
        out.push(B64[n as usize & 63]);
    }
}

/// `call_<uuid>`: the functions_state_id that GigaChat gave the call.
fn state_of(id: &str) -> Option<&str> {
    let s = id.strip_prefix("call_")?;
    (s.len() == 36 && s.chars().filter(|c| *c == '-').count() == 4).then_some(s)
}

/// Arguments as GigaChat wants them: an object.
fn args_object(args: &Value) -> Value {
    match args {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v @ Value::Object(_)) => v,
            Ok(other) => json!({ "value": other }),
            Err(_) if s.trim().is_empty() => json!({}),
            Err(_) => json!({ "input": s }),
        },
        Value::Object(_) => args.clone(),
        Value::Null => json!({}),
        other => json!({ "value": other }),
    }
}

/// A tool's result as GigaChat wants it: a JSON text.
fn result_json(content: &mut Value) -> String {
    let text = text_of_owned(content);
    match serde_json::from_str::<Value>(&text) {
        Ok(v) if v.is_object() || v.is_array() => text,
        _ => json!({ "result": text }).to_string(),
    }
}

/// The request for an OpenAI-compatible endpoint (api.aistudio.giga.chat): tools and messages go as they are.
/// Consumes the request: strings are moved, not copied, so a large body does not double in memory.
fn to_openai(mut req: Value) -> Value {
    let model = req["model"]
        .as_str()
        .unwrap_or("GigaChat-2-Max")
        .to_string();
    let msgs_val = std::mem::take(&mut req["messages"]);
    let msgs = match msgs_val {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    let out: Vec<Value> = msgs
        .into_iter()
        .map(|mut m| {
            let Some(obj) = m.as_object_mut() else {
                return json!({ "role": "user", "content": Value::Null });
            };
            if obj.get("role").and_then(Value::as_str) == Some("developer") {
                obj.insert("role".to_string(), json!("system"));
            }
            let content = obj.entry("content").or_insert(Value::Null);
            if !content.is_null() && !content.is_string() {
                // Parts are joined; pictures are not passed (this endpoint takes none).
                let text = text_of_owned(content);
                *content = Value::String(text);
            }
            // Keep only the message fields OpenAI-compatible endpoints understand.
            obj.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "role" | "content" | "tool_calls" | "tool_call_id" | "name"
                )
            });
            m
        })
        .collect();
    let mut obj = match req {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    // Top-level fields: the whitelist, plus model/messages/temperature/max_tokens/stream handled below.
    let temperature = obj.get("temperature").and_then(Value::as_f64);
    let max_tokens = obj
        .get("max_completion_tokens")
        .and_then(Value::as_u64)
        .or_else(|| obj.get("max_tokens").and_then(Value::as_u64));
    let stream = obj.get("stream") == Some(&Value::Bool(true));
    obj.retain(|k, _| {
        matches!(
            k.as_str(),
            "tools"
                | "tool_choice"
                | "top_p"
                | "repetition_penalty"
                | "presence_penalty"
                | "frequency_penalty"
                | "stop"
                | "response_format"
                | "stream_options"
                | "seed"
        )
    });
    let mut body = Value::Object(obj);
    body["model"] = json!(model);
    body["messages"] = Value::Array(out);
    if let Some(t) = temperature {
        body["temperature"] = json!(if t <= 0.0 { 0.01 } else { t.min(2.0) });
    }
    if let Some(n) = max_tokens {
        body["max_tokens"] = json!(n);
    }
    if stream {
        body["stream"] = json!(true);
    }
    body
}

/// Consumes the request: text strings are moved into the translated request, not copied.
fn to_giga(mut req: Value, st: Option<&State>) -> Result<Value, (u16, String)> {
    if st.map(|s| s.cfg.openai_compat).unwrap_or(false) {
        return Ok(to_openai(req));
    }
    let msgs_val = std::mem::take(&mut req["messages"]);
    let msgs: Vec<Value> = match msgs_val {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    // Tool call id → its function's name (a tool's result names the function in GigaChat).
    let mut names: Map<String, Value> = Map::new();
    for m in &msgs {
        for c in m["tool_calls"].as_array().into_iter().flatten() {
            if let (Some(id), Some(n)) = (c["id"].as_str(), c["function"]["name"].as_str()) {
                names.insert(id.to_string(), Value::String(n.to_string()));
            }
        }
    }
    let mut system: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    let mut used = vec![false; msgs.len()];
    let mut msgs: Vec<Option<Value>> = msgs.into_iter().map(Some).collect();
    for i in 0..msgs.len() {
        if used[i] || msgs[i].is_none() {
            continue;
        }
        let mut m = msgs[i].take().unwrap_or(Value::Null);
        let role = m["role"].as_str().unwrap_or("user").to_string();
        match role.as_str() {
            "system" | "developer" => system.push(text_of_owned(&mut m["content"])),
            "assistant" => {
                let text = text_of_owned(&mut m["content"]);
                let calls_val = std::mem::take(&mut m["tool_calls"]);
                let calls = match calls_val {
                    Value::Array(a) => a,
                    _ => Vec::new(),
                };
                if calls.is_empty() {
                    out.push(json!({ "role": "assistant", "content": text }));
                    continue;
                }
                // One function call per GigaChat turn: each call, then its result.
                for (k, c) in calls.iter().enumerate() {
                    let id = c["id"].as_str().unwrap_or("");
                    let mut a = json!({
                        "role": "assistant",
                        "content": if k == 0 { text.clone() } else { String::new() },
                        "function_call": { "name": c["function"]["name"], "arguments": args_object(&c["function"]["arguments"]) }
                    });
                    if let Some(s) = state_of(id) {
                        a["functions_state_id"] = json!(s);
                    }
                    out.push(a);
                    let found = (i + 1..msgs.len()).find(|&j| {
                        !used[j]
                            && msgs[j].is_some()
                            && msgs[j]
                                .as_ref()
                                .map(|x| {
                                    x["role"] == "tool" && x["tool_call_id"].as_str() == Some(id)
                                })
                                .unwrap_or(false)
                    });
                    if let Some(j) = found {
                        used[j] = true;
                        let content = msgs[j]
                            .as_mut()
                            .map(|x| result_json(&mut x["content"]))
                            .unwrap_or_default();
                        out.push(json!({ "role": "function", "name": c["function"]["name"], "content": content }));
                        msgs[j] = None;
                    }
                }
            }
            "tool" | "function" => {
                let name = m["name"].as_str().map(String::from).or_else(|| {
                    m["tool_call_id"]
                        .as_str()
                        .and_then(|id| names.get(id))
                        .and_then(Value::as_str)
                        .map(String::from)
                });
                let content = result_json(&mut m["content"]);
                out.push(json!({ "role": "function", "name": name.unwrap_or_default(), "content": content }));
            }
            _ => {
                let text = text_of_owned(&mut m["content"]);
                let urls = image_urls(&mut m["content"]);
                let mut msg = json!({ "role": "user", "content": text });
                // Pictures go to GigaChat as uploaded files, named in `attachments`.
                if let Some(st) = st {
                    if !urls.is_empty() {
                        let mut ids = Vec::new();
                        for u in urls {
                            ids.push(json!(st.upload_image(&u)?));
                        }
                        msg["attachments"] = json!(ids);
                    }
                }
                out.push(msg);
            }
        }
    }
    // GigaChat takes the system prompt as the first message.
    if !system.is_empty() {
        out.insert(
            0,
            json!({ "role": "system", "content": system.join("\n\n") }),
        );
    }

    let mut body =
        json!({ "model": req["model"].as_str().unwrap_or("GigaChat-2-Max"), "messages": out });
    let functions: Vec<Value> = req["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "function")
        .map(|t| {
            let f = &t["function"];
            let mut g = json!({ "name": f["name"], "parameters": if f["parameters"].is_object() { f["parameters"].clone() } else { json!({ "type": "object", "properties": {} }) } });
            if let Some(d) = f["description"].as_str() {
                g["description"] = json!(d);
            }
            g
        })
        .collect();
    let choice = &req["tool_choice"];
    if !functions.is_empty() && choice != "none" {
        body["functions"] = Value::Array(functions);
        body["function_call"] = match choice {
            Value::Object(o) => {
                json!({ "name": o.get("function").and_then(|f| f.get("name")).cloned().unwrap_or(Value::Null) })
            }
            _ => json!("auto"),
        };
    }
    if let Some(t) = req["temperature"].as_f64() {
        // GigaChat wants more than 0: the nearest it takes.
        body["temperature"] = json!(if t <= 0.0 { 0.01 } else { t.min(2.0) });
    }
    if let Some(p) = req["top_p"].as_f64() {
        body["top_p"] = json!(p);
    }
    if let Some(n) = req["max_completion_tokens"]
        .as_u64()
        .or(req["max_tokens"].as_u64())
    {
        body["max_tokens"] = json!(n);
    }
    if let Some(r) = req["repetition_penalty"].as_f64() {
        body["repetition_penalty"] = json!(r);
    }
    if req["stream"] == true {
        body["stream"] = json!(true);
    }
    Ok(body)
}

// ---------- GigaChat → OpenAI ----------

fn finish(reason: &Value) -> Value {
    match reason.as_str() {
        Some("function_call") => json!("tool_calls"),
        Some("blacklist") => json!("content_filter"),
        Some("length") => json!("length"),
        Some(_) => json!("stop"),
        None => Value::Null,
    }
}

fn usage(u: &Value) -> Value {
    if !u.is_object() {
        return Value::Null;
    }
    let mut out = json!({
        "prompt_tokens": u["prompt_tokens"].as_u64().unwrap_or(0),
        "completion_tokens": u["completion_tokens"].as_u64().unwrap_or(0),
        "total_tokens": u["total_tokens"].as_u64().unwrap_or(0)
    });
    if let Some(c) = u["precached_prompt_tokens"].as_u64() {
        out["prompt_tokens_details"] = json!({ "cached_tokens": c });
    }
    out
}

/// GigaChat's call as an OpenAI tool call (the arguments as a JSON text, the state in the id).
fn tool_call(m: &Value) -> Option<Value> {
    let fc = m.get("function_call").filter(|f| f.is_object())?;
    let args = match &fc["arguments"] {
        Value::String(s) => s.clone(),
        Value::Null => "{}".to_string(),
        v => v.to_string(),
    };
    let id = m["functions_state_id"]
        .as_str()
        .map(|s| format!("call_{s}"))
        .unwrap_or_else(|| format!("call_{}", random_hex(12)));
    Some(
        json!({ "id": id, "type": "function", "function": { "name": fc["name"], "arguments": args } }),
    )
}

fn from_giga(v: &Value, model: &str) -> Value {
    let choices: Vec<Value> = v["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, c)| {
            let m = &c["message"];
            let call = tool_call(m);
            let content = m["content"].as_str().filter(|s| !s.is_empty() || call.is_none()).map(|s| json!(s)).unwrap_or(Value::Null);
            let mut msg = json!({ "role": "assistant", "content": content });
            if let Some(r) = m["reasoning_content"].as_str().or_else(|| m["reasoning"].as_str()) {
                if !r.is_empty() {
                    msg["reasoning_content"] = json!(r);
                }
            }
            if let Some(call) = call {
                msg["tool_calls"] = json!([call]);
            }
            json!({ "index": c["index"].as_u64().unwrap_or(i as u64), "message": msg, "finish_reason": finish(&c["finish_reason"]), "logprobs": null })
        })
        .collect();
    let mut out = json!({
        "id": format!("chatcmpl-{}", random_hex(12)),
        "object": "chat.completion",
        "created": v["created"].as_u64().unwrap_or(now_ms() / 1000),
        "model": v["model"].as_str().unwrap_or(model),
        "choices": choices
    });
    let u = usage(&v["usage"]);
    if !u.is_null() {
        out["usage"] = u;
    }
    out
}

/// An answer from an OpenAI-compatible endpoint: almost as it is, only `reasoning` is renamed to `reasoning_content`.
fn from_openai(v: &Value, model: &str) -> Value {
    let choices: Vec<Value> = v["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, c)| {
            let m = &c["message"];
            let mut msg = json!({ "role": "assistant" });
            msg["content"] = if m["content"].is_null() { Value::Null } else { m["content"].clone() };
            if let Some(r) = m["reasoning_content"].as_str().or_else(|| m["reasoning"].as_str()) {
                if !r.is_empty() {
                    msg["reasoning_content"] = json!(r);
                }
            }
            if let Some(tc) = m.get("tool_calls").filter(|t| t.is_array()) {
                msg["tool_calls"] = tc.clone();
            }
            let finish = match c["finish_reason"].as_str() {
                Some("blacklist") => json!("content_filter"),
                Some(r) => json!(r),
                None => Value::Null,
            };
            json!({ "index": c["index"].as_u64().unwrap_or(i as u64), "message": msg, "finish_reason": finish, "logprobs": null })
        })
        .collect();
    let mut out = json!({
        "id": format!("chatcmpl-{}", random_hex(12)),
        "object": "chat.completion",
        "created": v["created"].as_u64().unwrap_or(now_ms() / 1000),
        "model": v["model"].as_str().unwrap_or(model),
        "choices": choices
    });
    let u = usage(&v["usage"]);
    if !u.is_null() {
        out["usage"] = u;
    }
    out
}

/// One streamed chunk of GigaChat as OpenAI's.
fn chunk_from_giga(v: &Value, id: &str, model: &str, role_sent: &mut bool) -> Value {
    let choices: Vec<Value> = v["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, c)| {
            let d = &c["delta"];
            let mut delta = json!({});
            if !*role_sent {
                delta["role"] = json!("assistant");
                *role_sent = true;
            }
            if let Some(t) = d["content"].as_str() {
                if !t.is_empty() {
                    delta["content"] = json!(t);
                }
            }
            if let Some(r) = d["reasoning_content"].as_str().or_else(|| d["reasoning"].as_str()) {
                if !r.is_empty() {
                    delta["reasoning_content"] = json!(r);
                }
            }
            if let Some(mut call) = tool_call(d) {
                call["index"] = json!(0);
                delta["tool_calls"] = json!([call]);
            }
            json!({ "index": c["index"].as_u64().unwrap_or(i as u64), "delta": delta, "finish_reason": finish(&c["finish_reason"]), "logprobs": null })
        })
        .collect();
    let mut out = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": v["created"].as_u64().unwrap_or(now_ms() / 1000),
        "model": v["model"].as_str().unwrap_or(model),
        "choices": choices
    });
    let u = usage(&v["usage"]);
    if !u.is_null() {
        out["usage"] = u;
    }
    out
}

/// One streamed chunk of an OpenAI-compatible endpoint: almost as it is, `reasoning` renamed.
fn chunk_from_openai(v: &Value, id: &str, model: &str, role_sent: &mut bool) -> Value {
    let choices: Vec<Value> = v["choices"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, c)| {
            let d = &c["delta"];
            let mut delta = json!({});
            if !*role_sent {
                delta["role"] = json!(d["role"].as_str().unwrap_or("assistant"));
                *role_sent = true;
            }
            if let Some(t) = d["content"].as_str() {
                if !t.is_empty() {
                    delta["content"] = json!(t);
                }
            }
            if let Some(r) = d["reasoning_content"].as_str().or_else(|| d["reasoning"].as_str()) {
                if !r.is_empty() {
                    delta["reasoning_content"] = json!(r);
                }
            }
            if let Some(tc) = d.get("tool_calls").filter(|t| t.is_array()) {
                delta["tool_calls"] = tc.clone();
            }
            let finish = match c["finish_reason"].as_str() {
                Some("blacklist") => json!("content_filter"),
                Some(r) => json!(r),
                None => Value::Null,
            };
            json!({ "index": c["index"].as_u64().unwrap_or(i as u64), "delta": delta, "finish_reason": finish, "logprobs": null })
        })
        .collect();
    let mut out = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": v["created"].as_u64().unwrap_or(now_ms() / 1000),
        "model": v["model"].as_str().unwrap_or(model),
        "choices": choices
    });
    let u = usage(&v["usage"]);
    if !u.is_null() {
        out["usage"] = u;
    }
    out
}

/// GigaChat's stream (SSE) read line by line and given out as OpenAI's.
struct Stream {
    up: BufReader<Box<dyn Read + Send + Sync>>,
    out: Vec<u8>,
    at: usize,
    /// Reused line buffer: one allocation per stream instead of one per SSE line.
    line: String,
    done: bool,
    id: String,
    model: String,
    role_sent: bool,
    /// true when the upstream is OpenAI-compatible (api.aistudio.giga.chat).
    openai: bool,
    _turn: Option<Turn>,
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.at >= self.out.len() {
            if self.done {
                return Ok(0);
            }
            self.out.clear();
            self.at = 0;
            self.line.clear();
            // Waiting for the next piece from GigaChat is upstream time, not the program's own.
            let read = {
                let _wait = upstream_wait();
                self.up.read_line(&mut self.line)
            };
            if read? == 0 {
                self.done = true;
                self.out.extend_from_slice(b"data: [DONE]\n\n");
                continue;
            }
            let line = self.line.trim_end();
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                self.done = true;
                self.out.extend_from_slice(b"data: [DONE]\n\n");
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            let c = if self.openai {
                chunk_from_openai(&v, &self.id, &self.model, &mut self.role_sent)
            } else {
                chunk_from_giga(&v, &self.id, &self.model, &mut self.role_sent)
            };
            // Serialize straight into the output buffer: no temporary String per chunk.
            self.out.extend_from_slice(b"data: ");
            let _ = serde_json::to_writer(&mut self.out, &c);
            self.out.extend_from_slice(b"\n\n");
        }
        let n = (self.out.len() - self.at).min(buf.len());
        buf[..n].copy_from_slice(&self.out[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

// ---------- the server ----------

type Reply = tiny_http::Response<Box<dyn Read + Send>>;

fn header(k: &str, v: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

// The Origin of the current request when CORS is allowed for it ("*" for requests without an Origin, which
// are not browser cross-site calls). Set at the start of handle; each request runs in its own thread.
thread_local! {
    static CORS_ORIGIN: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// True for browser origins on this machine: `http(s)://localhost[:port]`, `127.0.0.1`, `[::1]`.
/// Any other site (a page on the internet) must not use the user's GigaChat key through the browser.
fn is_local_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(v6) = authority.strip_prefix('[') {
        match v6.split_once(']') {
            Some((h, _)) => format!("[{h}]"),
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

/// CORS headers: for a local browser origin — that origin echoed back; for a non-browser request (no Origin) — `*`;
/// for any other origin — none (the browser blocks the page's read of the response).
fn cors_headers() -> Vec<tiny_http::Header> {
    let origin = CORS_ORIGIN.with(|c| c.borrow().clone());
    let Some(origin) = origin else {
        return Vec::new();
    };
    let mut v = vec![
        header("Access-Control-Allow-Origin", &origin),
        header("Access-Control-Allow-Methods", "GET, POST, OPTIONS"),
        header(
            "Access-Control-Allow-Headers",
            "Content-Type, Authorization",
        ),
    ];
    if origin != "*" {
        v.push(header("Vary", "Origin"));
    }
    v
}

fn json_reply(status: u16, v: &Value) -> Reply {
    let body = v.to_string().into_bytes();
    let len = body.len();
    let mut headers = vec![header("Content-Type", "application/json; charset=utf-8")];
    headers.extend(cors_headers());
    tiny_http::Response::new(
        tiny_http::StatusCode(status),
        headers,
        Box::new(std::io::Cursor::new(body)) as Box<dyn Read + Send>,
        Some(len),
        None,
    )
}

/// 204 No Content with CORS headers — the answer to a browser's OPTIONS preflight.
fn no_content() -> Reply {
    tiny_http::Response::new(
        tiny_http::StatusCode(204),
        cors_headers(),
        Box::new(std::io::Cursor::new(Vec::<u8>::new())) as Box<dyn Read + Send>,
        Some(0),
        None,
    )
}

fn error_reply(status: u16, message: &str) -> Reply {
    json_reply(
        status,
        &json!({ "error": { "message": message, "type": "gigachat_error", "code": status } }),
    )
}

/// The context window of a model, in tokens (GigaChat 4 has a million; the older ones are smaller).
fn context_of(id: &str) -> u64 {
    if id.contains("GigaChat-4") {
        1_048_576
    } else if id.contains("GigaChat-3") {
        131_072
    } else {
        32_768
    }
}

/// How long the /models answer is served from memory before asking GigaChat again (ms).
const MODELS_CACHE_MS: u64 = 5 * 60_000;

/// The cached /models answer as a shared reference (no copy of the list on every call).
fn models_value(st: &Arc<State>) -> Result<Arc<Value>, (u16, String)> {
    if let Some((at, v)) = st.models_cache.lock().unwrap().as_ref() {
        if now_ms().saturating_sub(*at) < MODELS_CACHE_MS {
            return Ok(v.clone());
        }
    }
    // Asking for the models is a request to GigaChat too: it takes its turn like a chat request, so it cannot
    // overrun the plan's one-at-a-time limit.
    let _turn = Turn::take(st);
    if let Some((at, v)) = st.models_cache.lock().unwrap().as_ref() {
        if now_ms().saturating_sub(*at) < MODELS_CACHE_MS {
            return Ok(v.clone());
        }
    }
    let v = st
        .call("GET", "/models", None)
        .and_then(|r| r.into_json::<Value>().map_err(|e| (502, e.to_string())))?;
    let data: Vec<Value> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let id = m["id"].as_str().unwrap_or("");
            let ctx = context_of(id);
            let mut o = json!({
                "id": m["id"], "object": "model", "created": 0,
                "owned_by": m["owned_by"].as_str().unwrap_or("salutedevices"),
                "context_length": ctx, "max_context_length": ctx,
                "max_input_tokens": ctx, "max_output_tokens": ctx
            });
            if let Some(t) = m["type"].as_str() {
                o["type"] = json!(t);
            }
            if let Some(f) = m.get("features") {
                o["features"] = f.clone();
            }
            o
        })
        .collect();
    let out = Arc::new(json!({ "object": "list", "data": data }));
    *st.models_cache.lock().unwrap() = Some((now_ms(), out.clone()));
    Ok(out)
}

fn models(st: &Arc<State>) -> Reply {
    match models_value(st) {
        Ok(v) => json_reply(200, &v),
        Err((code, msg)) => error_reply(code, &msg),
    }
}

/// GET /v1/models/{id}: one model from the same list (SDKs and editors often ask for it by name).
fn model_one(st: &Arc<State>, id: &str) -> Reply {
    let id = id.strip_prefix("models/").unwrap_or(id);
    match models_value(st) {
        Ok(v) => match v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["id"].as_str() == Some(id))
        {
            Some(m) => json_reply(200, m),
            None => error_reply(404, &format!("Нет такой модели: {id}")),
        },
        Err((code, msg)) => error_reply(code, &msg),
    }
}

/// POST /v1/tokens/count: GigaChat counts the tokens of the given texts (OpenAI has no such endpoint).
fn tokens_count(st: &Arc<State>, body: Vec<u8>) -> Reply {
    let mut req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return error_reply(400, &format!("Тело запроса — не JSON: {e}")),
    };
    drop(body);
    if !req.is_object() {
        return error_reply(400, "Тело запроса должно быть JSON-объектом");
    }
    if req["input"].is_null() {
        return error_reply(400, "Нужно поле input");
    }
    let _turn = Turn::take(st);
    let model = req["model"]
        .as_str()
        .unwrap_or("GigaChat-2-Max")
        .to_string();
    // The input is moved, not cloned; the rest of the request is dropped right away.
    let input = std::mem::take(&mut req["input"]);
    drop(req);
    let giga = json!({ "model": model, "input": input });
    match st.call("POST", "/tokens/count", Some(giga)) {
        Ok(r) => match r.into_json::<Value>() {
            Ok(mut v) => {
                // GigaChat answers with an array of per-text objects; add the OpenAI-ish object field to each.
                if let Some(arr) = v.as_array_mut() {
                    for item in arr {
                        if let Some(o) = item.as_object_mut() {
                            o.entry("object").or_insert_with(|| json!("tokens"));
                        }
                    }
                } else if let Some(o) = v.as_object_mut() {
                    o.entry("object").or_insert_with(|| json!("tokens"));
                }
                json_reply(200, &v)
            }
            Err(e) => error_reply(502, &format!("GigaChat: непонятный ответ: {e}")),
        },
        Err((code, msg)) => error_reply(code, &msg),
    }
}

/// GET /v1/balance: the account balance from GigaChat (only for accounts that have it).
fn balance(st: &Arc<State>) -> Reply {
    let _turn = Turn::take(st);
    match st.call("GET", "/balance", None) {
        Ok(r) => match r.into_json::<Value>() {
            Ok(v) => json_reply(200, &v),
            Err(e) => error_reply(502, &format!("GigaChat: непонятный ответ: {e}")),
        },
        Err((code, msg)) => error_reply(code, &msg),
    }
}

fn chat(st: &Arc<State>, body: Vec<u8>) -> Reply {
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return error_reply(400, &format!("Тело запроса — не JSON: {e}")),
    };
    // The raw body is no longer needed once parsed: free it before the translation (a big request is not kept twice).
    drop(body);
    // The turn is taken before the request is built: uploading pictures is also a call to GigaChat and has to respect
    // the same one-at-a-time limit as chat requests.
    let turn = Turn::take(st);
    let giga = match to_giga(req, Some(st)) {
        Ok(v) => v,
        Err((code, msg)) => return error_reply(code, &msg),
    };
    let model = giga["model"]
        .as_str()
        .unwrap_or("GigaChat-2-Max")
        .to_string();
    if std::env::var("GIGACHAT_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        let s = giga.to_string();
        eprintln!("→ GigaChat: {}", truncate_chars(&s, 4000));
    }
    let streaming = giga["stream"] == true;
    let resp = match st.call("POST", "/chat/completions", Some(giga)) {
        Ok(r) => r,
        Err((code, msg)) => return error_reply(code, &msg),
    };
    if streaming {
        let stream = Stream {
            up: BufReader::new(resp.into_reader()),
            out: Vec::new(),
            at: 0,
            line: String::new(),
            done: false,
            id: format!("chatcmpl-{}", random_hex(12)),
            model,
            role_sent: false,
            openai: st.cfg.openai_compat,
            _turn: Some(turn),
        };
        let mut headers = vec![
            header("Content-Type", "text/event-stream; charset=utf-8"),
            header("Cache-Control", "no-cache"),
        ];
        headers.extend(cors_headers());
        return tiny_http::Response::new(
            tiny_http::StatusCode(200),
            headers,
            Box::new(stream) as Box<dyn Read + Send>,
            None,
            None,
        );
    }
    match resp.into_json::<Value>() {
        Ok(v) => {
            let answer = if st.cfg.openai_compat {
                from_openai(&v, &model)
            } else {
                from_giga(&v, &model)
            };
            json_reply(200, &answer)
        }
        Err(e) => error_reply(502, &format!("GigaChat: непонятный ответ: {e}")),
    }
}

// ---------- картинки и эмбеддинги ----------

/// The file id from GigaChat's `<img src="file_id" fuse="true"/>` in the answer text.
fn extract_img_id(content: &str) -> Option<String> {
    let start = content.find("<img")?;
    let rest = &content[start..];
    let src = rest.find("src=")?;
    let rest = &rest[src + 4..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &rest[1..];
    let end = rest.find(quote)?;
    let id = rest[..end].trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// The id of the generated image in a GigaChat chat answer: v2 puts it in `message.files`,
/// v1 in `<img src="...">` inside `message.content`.
fn image_file_id(v: &Value) -> Option<String> {
    let msg = &v["choices"][0]["message"];
    if let Some(files) = msg["files"].as_array() {
        for f in files {
            let is_image = f["target"].as_str() == Some("image")
                || f["mime"]
                    .as_str()
                    .map(|m| m.starts_with("image/"))
                    .unwrap_or(false);
            if is_image {
                if let Some(id) = f["id"].as_str() {
                    return Some(id.to_string());
                }
            }
        }
    }
    msg["content"].as_str().and_then(extract_img_id)
}

/// Downloads a file from GigaChat's storage: GET first (v2), POST as the v1 docs say.
fn download_file(st: &State, id: &str) -> Result<ureq::Response, (u16, String)> {
    let path = format!("/files/{id}/content");
    match st.call("GET", &path, None) {
        Ok(r) => Ok(r),
        Err((code, _)) if code == 404 || code == 405 => st.call("POST", &path, None),
        Err(e) => Err(e),
    }
}

/// Streams `{"created":N,"data":[{"b64_json":"..."}]}`: the image is base64-encoded in 3 KiB pieces
/// straight into the response, so the whole picture (and its base64 copy) never sits in memory.
struct ImageJson {
    head: Vec<u8>,
    head_at: usize,
    up: BufReader<Box<dyn Read + Send + Sync>>,
    carry: [u8; 2],
    carry_len: usize,
    out: Vec<u8>,
    out_at: usize,
    tail: &'static [u8],
    tail_at: usize,
    done: bool,
    _turn: Option<Turn>,
}

impl Read for ImageJson {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.head_at < self.head.len() {
                let n = (self.head.len() - self.head_at).min(buf.len());
                buf[..n].copy_from_slice(&self.head[self.head_at..self.head_at + n]);
                self.head_at += n;
                return Ok(n);
            }
            if self.out_at < self.out.len() {
                let n = (self.out.len() - self.out_at).min(buf.len());
                buf[..n].copy_from_slice(&self.out[self.out_at..self.out_at + n]);
                self.out_at += n;
                return Ok(n);
            }
            if self.done {
                if self.tail_at < self.tail.len() {
                    let n = (self.tail.len() - self.tail_at).min(buf.len());
                    buf[..n].copy_from_slice(&self.tail[self.tail_at..self.tail_at + n]);
                    self.tail_at += n;
                    return Ok(n);
                }
                return Ok(0);
            }
            let mut tmp = [0u8; 3 * 1024 + 2];
            tmp[..self.carry_len].copy_from_slice(&self.carry[..self.carry_len]);
            let n = {
                let _wait = upstream_wait();
                self.up.read(&mut tmp[self.carry_len..])?
            };
            self.out.clear();
            self.out_at = 0;
            if n == 0 {
                if self.carry_len > 0 {
                    let s = base64_encode(&self.carry[..self.carry_len]);
                    self.out.extend_from_slice(s.as_bytes());
                }
                self.carry_len = 0;
                self.done = true;
                continue;
            }
            let filled = self.carry_len + n;
            let full = filled / 3 * 3;
            base64_encode_into(&tmp[..full], &mut self.out);
            self.carry_len = filled - full;
            self.carry[..self.carry_len].copy_from_slice(&tmp[full..filled]);
        }
    }
}

/// POST /v1/images/generations: OpenAI-style image generation backed by GigaChat's built-in image tool.
fn images_generations(st: &Arc<State>, body: Vec<u8>) -> Reply {
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return error_reply(400, &format!("Тело запроса — не JSON: {e}")),
    };
    drop(body);
    let prompt = req["prompt"].as_str().unwrap_or("").trim().to_string();
    if prompt.is_empty() {
        return error_reply(400, "Нужно непустое поле prompt");
    }
    if req["n"].as_u64().unwrap_or(1) != 1 {
        return error_reply(400, "Поддерживается только n=1");
    }
    if req["response_format"].as_str().unwrap_or("b64_json") != "b64_json" {
        return error_reply(400, "Поддерживается только response_format=b64_json");
    }
    let model = req["model"]
        .as_str()
        .unwrap_or("GigaChat-2-Max")
        .to_string();
    drop(req);
    let turn = Turn::take(st);
    let mut giga = json!({
        "model": model,
        "messages": [{ "role": "user", "content": prompt }],
    });
    if st.cfg.openai_compat {
        // GigaChat v2 / OpenAI-совместимый эндпоинт: встроенный инструмент image_generation.
        giga["tools"] = json!([{ "type": "image_generation" }]);
        giga["tool_choice"] = json!("required");
    } else {
        // GigaChat v1: встроенная функция text2image вызывается при function_call=auto.
        giga["function_call"] = json!("auto");
    }
    let resp = match st.call("POST", "/chat/completions", Some(giga)) {
        Ok(r) => r,
        Err((code, msg)) => return error_reply(code, &msg),
    };
    let v: Value = match resp.into_json() {
        Ok(v) => v,
        Err(e) => return error_reply(502, &format!("GigaChat: непонятный ответ: {e}")),
    };
    let Some(id) = image_file_id(&v) else {
        return error_reply(502, "GigaChat не вернул картинку (в ответе нет файла)");
    };
    let file = match download_file(st, &id) {
        Ok(r) => r,
        Err((code, msg)) => return error_reply(code, &msg),
    };
    let head = format!(
        "{{\"created\":{},\"data\":[{{\"b64_json\":\"",
        now_ms() / 1000
    );
    let stream = ImageJson {
        head: head.into_bytes(),
        head_at: 0,
        up: BufReader::new(file.into_reader()),
        carry: [0; 2],
        carry_len: 0,
        out: Vec::new(),
        out_at: 0,
        tail: b"\"}]}",
        tail_at: 0,
        done: false,
        _turn: Some(turn),
    };
    let mut headers = vec![header("Content-Type", "application/json; charset=utf-8")];
    headers.extend(cors_headers());
    tiny_http::Response::new(
        tiny_http::StatusCode(200),
        headers,
        Box::new(stream) as Box<dyn Read + Send>,
        None,
        None,
    )
}

/// POST /v1/embeddings: passed through to GigaChat's /embeddings (the answer is already OpenAI-shaped).
fn embeddings(st: &Arc<State>, body: Vec<u8>) -> Reply {
    let mut req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return error_reply(400, &format!("Тело запроса — не JSON: {e}")),
    };
    drop(body);
    if !req.is_object() {
        return error_reply(400, "Тело запроса должно быть JSON-объектом");
    }
    if req["input"].is_null() {
        return error_reply(400, "Нужно поле input");
    }
    let _turn = Turn::take(st);
    let model = req["model"].as_str().unwrap_or("Embeddings").to_string();
    let input = std::mem::take(&mut req["input"]);
    drop(req);
    let giga = json!({ "model": model, "input": input });
    match st.call("POST", "/embeddings", Some(giga)) {
        Ok(r) => match r.into_json::<Value>() {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.entry("object").or_insert_with(|| json!("list"));
                }
                json_reply(200, &v)
            }
            Err(e) => error_reply(502, &format!("GigaChat: непонятный ответ: {e}")),
        },
        Err((code, msg)) => error_reply(code, &msg),
    }
}

/// Returns as many pages as possible from the process working set (Windows), so idle memory stays low.
/// Returns idle memory to the system (Windows): compacts the process heap (freed blocks of a big request) and
/// trims the working set, so the idle numbers stay low after large payloads.
#[cfg(windows)]
fn trim_working_set() {
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSize(h: isize, min: usize, max: usize) -> i32;
        fn GetProcessHeap() -> *mut core::ffi::c_void;
        fn HeapCompact(heap: *mut core::ffi::c_void, flags: u32) -> usize;
    }
    unsafe {
        HeapCompact(GetProcessHeap(), 0);
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
fn trim_working_set() {}

/// How big a request body is accepted (bytes). GigaChat itself refuses chat bodies from ~10 MB ("Тело запроса
/// слишком большое") and times out around 5 MB, so 16 MB leaves room for base64 pictures (a 12 MB body is ~9 MB
/// of image) while keeping the peak memory of the server bounded (~60–90 MB instead of ~390 MB at 64 MB).
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

fn handle(st: &Arc<State>, mut rq: tiny_http::Request) {
    let t = Instant::now();
    timing_reset();
    // CORS is allowed only for pages on this machine (localhost / 127.0.0.1 / [::1]): a page on an arbitrary
    // website must not spend the user's GigaChat key through the local server.
    let origin = rq
        .headers()
        .iter()
        .find(|h| h.field.equiv("Origin"))
        .map(|h| h.value.as_str().to_string());
    CORS_ORIGIN.with(|c| {
        *c.borrow_mut() = match origin {
            Some(o) if is_local_origin(&o) => Some(o),
            Some(_) => None,
            None => Some("*".to_string()),
        }
    });
    let method = rq.method().to_string();
    let path = rq
        .url()
        .split('?')
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    // Read as bytes: a body that is not UTF-8 (a console in another code page) must not come out empty.
    // One byte over the limit is read to tell "exactly at the limit" from "over it".
    // Pre-sized from Content-Length: a large body is not reallocated while it is read.
    let cap = rq.body_length().unwrap_or(0).min(MAX_BODY_BYTES as usize);
    // +1 covers the "one byte over the limit" read, so the buffer never has to grow (a grow doubles the size).
    let mut raw = Vec::with_capacity(cap + 1);
    let _ = rq
        .as_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut raw);
    if raw.len() as u64 > MAX_BODY_BYTES {
        let _ = rq.respond(error_reply(413, "Тело запроса слишком большое"));
        eprintln!("{method} {path} → 413 ({} мс)", t.elapsed().as_millis());
        return;
    }
    // Parsed straight from bytes: no extra copy of the whole body (up to 64 MB with pictures).
    let reply = match (method.as_str(), path.as_str()) {
        ("OPTIONS", _) => no_content(),
        ("GET", "/v1/models") | ("GET", "/models") => models(st),
        ("GET", p)
            if p.starts_with("/v1/models/") || (p.starts_with("/models/") && p != "/models/") =>
        {
            let id = p.rsplit('/').next().unwrap_or("");
            model_one(st, id)
        }
        ("POST", "/v1/chat/completions") | ("POST", "/chat/completions") => chat(st, raw),
        ("POST", "/v1/images/generations") | ("POST", "/images/generations") => {
            images_generations(st, raw)
        }
        ("POST", "/v1/embeddings") | ("POST", "/embeddings") => embeddings(st, raw),
        ("POST", "/v1/tokens/count") | ("POST", "/tokens/count") => tokens_count(st, raw),
        ("GET", "/v1/balance") | ("GET", "/balance") => balance(st),
        ("GET", "") | ("GET", "/v1") => {
            json_reply(200, &json!({ "ok": true, "service": "gigagate" }))
        }
        ("GET", "/healthz") | ("GET", "/health") => json_reply(200, &json!({ "ok": true })),
        _ => error_reply(404, &format!("Нет такого адреса: {method} {path}")),
    };
    let code = reply.status_code().0;
    let _ = rq.respond(reply);
    let total = t.elapsed();
    let (queue_ns, upstream_ns) = TIMING.with(|tm| {
        let tm = tm.borrow();
        (tm.queue_ns, tm.upstream_ns)
    });
    let total_ns = total.as_nanos() as u64;
    let own_ns = total_ns.saturating_sub(queue_ns + upstream_ns);
    let ms = |ns: u64| ns as f64 / 1_000_000.0;
    if queue_ns + upstream_ns > 0 {
        eprintln!(
            "{method} {path} → {code} (всего {:.0} мс: GigaChat {:.0} мс, очередь {:.0} мс, своё {:.3} мс)",
            ms(total_ns),
            ms(upstream_ns),
            ms(queue_ns),
            ms(own_ns)
        );
    } else {
        eprintln!("{method} {path} → {code} ({:.0} мс)", ms(total_ns));
    }
    trim_working_set();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    manager::set_utf8_console();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("gigagate {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--server") {
        run_server();
        return;
    }
    if manager::is_manager_mode(&args) {
        if let Err(e) = manager::run(&args) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    eprintln!("Неизвестные аргументы. Запустите с --help.");
    std::process::exit(2);
}

fn print_help() {
    println!(
        concat!(
            "gigagate {}\n",
            "Локальный OpenAI-совместимый сервер перед GigaChat API и панель управления.\n\n",
            "Запуск без аргументов открывает панель.\n\n",
            "Использование:\n",
            "  gigagate              панель управления\n",
            "  gigagate --server     сервер без панели (для автозапуска)\n",
            "  gigagate --status     статус и выход\n",
            "  gigagate --start      запустить сервер и выйти\n",
            "  gigagate --stop       остановить сервер и выйти\n",
            "  gigagate --restart    перезапустить сервер и выйти\n",
            "  gigagate --migrate    перенести ключи в зашифрованное хранилище\n",
            "  gigagate --autostart-on   включить автозапуск и выйти\n",
            "  gigagate --autostart-off  выключить автозапуск и выйти\n",
            "  gigagate --version    версия\n",
            "  gigagate --help       эта справка\n\n",
            "Настройки (переменные окружения):\n",
            "  GIGACHAT_AUTH_KEY     ключ 1 (запасной вариант, если не в хранилище)\n",
            "  GIGACHAT_AUTH_KEY_2 … GIGACHAT_AUTH_KEY_10   ключи 2…10, порты 8791…8799\n",
            "  GIGACHAT_PORT         8790 по умолчанию; GIGACHAT_PORT_N — порт ключа N\n",
            "  GIGACHAT_API_URL      по умолчанию https://api.giga.chat/v1; GIGACHAT_API_URL_N — для ключа N\n",
            "  GIGACHAT_SCOPE        GIGACHAT_API_PERS (по умолчанию), _B2B, _CORP (GIGACHAT_SCOPE_N — для ключа N)\n",
            "  GIGACHAT_CONCURRENCY  запросов к GigaChat одновременно: 1, для Bearer-токена — 4\n",
            "  GIGACHAT_DEBUG=1      печатать тело запроса в GigaChat\n\n",
            "Ключи читаются из DPAPI-хранилища первыми; переменные — запасной вариант.\n",
            "Подробности — в README.md.",
        ),
        env!("CARGO_PKG_VERSION")
    );
}

fn run_server() {
    // Keys come from the DPAPI-encrypted store. Plain environment variables are still accepted as a fallback
    // for the first run; the terminal panel moves them into the store and removes the plain-text copies.
    let stored = keystore::load();
    let mut keys = stored.clone().unwrap_or_default();
    for slot in 1..=keystore::MAX_KEYS {
        let name = keystore::env_name(slot);
        let v = env(&name, "");
        if !v.is_empty() {
            // A set variable is the user's latest word for its slot.
            keys.set(slot, Some(v));
        }
    }
    if stored.is_none() && keys.any() && keystore::save(&keys).is_ok() {
        // A first start after installation: keep the keys, but no longer in plain sight.
        eprintln!("Ключи перенесены в зашифрованное хранилище (DPAPI).");
    }
    if stored.is_some() {
        eprintln!("Ключи: зашифрованное хранилище (DPAPI).");
    }
    if !keys.any() {
        eprintln!(
            "Нет ключа: задайте его в панели (gigagate без аргументов) или в переменных GIGACHAT_AUTH_KEY … GIGACHAT_AUTH_KEY_{}.",
            keystore::MAX_KEYS
        );
        std::process::exit(2);
    }
    // The Russian Trusted Root CA, added to the roots this program trusts (Windows' own stay; nothing is installed):
    // built in (russian_trusted_root_ca.crt from Gosuslugi, SHA-256 D2:6D:2D:02…:CA:8E:CF:31, valid until 2032), or
    // another file named by GIGACHAT_CA.
    const BUILT_IN_CA: &[u8] = include_bytes!("../russian_trusted_root_ca.crt");
    let (ca_bytes, ca_from) = match std::env::var("GIGACHAT_CA")
        .ok()
        .filter(|p| !p.trim().is_empty())
    {
        Some(p) => (
            std::fs::read(&p)
                .unwrap_or_else(|e| panic!("Не удалось прочитать сертификат {p}: {e}")),
            p,
        ),
        None => (BUILT_IN_CA.to_vec(), "встроенный".to_string()),
    };
    let ca = native_tls::Certificate::from_pem(&ca_bytes)
        .or_else(|_| native_tls::Certificate::from_der(&ca_bytes))
        .unwrap_or_else(|e| panic!("Сертификат {ca_from} не читается: {e}"));
    let mut tls = native_tls::TlsConnector::builder();
    tls.add_root_certificate(ca);
    let ca_note = format!(", корневой сертификат Минцифры: {ca_from}");
    let tls = tls.build().expect("TLS");
    let http = ureq::AgentBuilder::new()
        .tls_connector(Arc::new(tls))
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(600))
        .build();
    // One server per key: slot 1 → port 8790, slot 2 → 8791, … slot 10 → 8799 (GIGACHAT_PORT[_N] overrides).
    let mut configs: Vec<(Config, String)> = Vec::new();
    for slot in 1..=keystore::MAX_KEYS {
        let Some(auth_key) = keys.get(slot).map(String::from) else {
            continue;
        };
        let suffix = if slot == 1 {
            String::new()
        } else {
            format!("_{slot}")
        };
        // The first key goes to api.giga.chat, the second (as before) to the OpenAI-compatible aistudio;
        // the rest default to api.giga.chat too.
        let def_api = if slot == 2 {
            "https://api.aistudio.giga.chat/v1"
        } else {
            "https://api.giga.chat/v1"
        };
        let api_url = env(&format!("GIGACHAT_API_URL{suffix}"), def_api)
            .trim_end_matches('/')
            .to_string();
        // An OpenAI-compatible endpoint (api.aistudio.giga.chat) gets tools as is, without translation.
        let compat = env(
            &format!("GIGACHAT_OPENAI_COMPAT{suffix}"),
            if api_url.contains("aistudio") {
                "1"
            } else {
                "0"
            },
        ) != "0";
        let bearer = is_bearer_token(&auth_key);
        let def_port = (8790 + slot as u16 - 1).to_string();
        let label = match (slot, bearer) {
            (1, false) => "GigaChat".to_string(),
            (1, true) => "Bearer-токен".to_string(),
            (n, false) => format!("GigaChat {n}"),
            (n, true) => format!("Bearer-токен {n}"),
        };
        configs.push((
            Config {
                auth_key,
                scope: env(&format!("GIGACHAT_SCOPE{suffix}"), "GIGACHAT_API_PERS"),
                oauth_url: env(
                    &format!("GIGACHAT_OAUTH_URL{suffix}"),
                    "https://ngw.devices.sberbank.ru:9443/api/v2/oauth",
                ),
                api_url,
                port: env(&format!("GIGACHAT_PORT{suffix}"), &def_port)
                    .parse()
                    .unwrap_or(8790 + slot as u16 - 1),
                bearer_token: bearer,
                concurrency: env(
                    &format!("GIGACHAT_CONCURRENCY{suffix}"),
                    if bearer && compat { "4" } else { "1" },
                )
                .parse()
                .unwrap_or(if bearer && compat { 4 } else { 1 })
                .max(1),
                openai_compat: compat,
            },
            label,
        ));
    }

    // Each server runs in its own thread, so all keys answer at the same time.
    let mut started = 0usize;
    for (cfg, label) in configs {
        let addr = format!("127.0.0.1:{}", cfg.port);
        let server = match tiny_http::Server::http(&addr) {
            Ok(s) => s,
            Err(e) => {
                // One busy port must not bring down the other server: report it and keep the rest running.
                eprintln!("Не удалось занять {addr}: {e}");
                continue;
            }
        };
        started += 1;
        eprintln!(
            "gigagate ({label}): http://{addr}/v1 (GigaChat, {}{ca_note})",
            cfg.scope
        );
        let st = Arc::new(State {
            cfg,
            http: http.clone(),
            token: Mutex::new(None),
            token_fetch: Mutex::new(()),
            active: Mutex::new(0),
            turn: Condvar::new(),
            uploads: Mutex::new(HashMap::new()),
            models_cache: Mutex::new(None),
        });
        spawn_small(move || serve(server, st));
    }
    if started == 0 {
        eprintln!("Ни один порт не удалось занять — выйти.");
        std::process::exit(1);
    }
    // The panel finds the server through this PID file: killing every gigagate.exe would kill the panel too,
    // because the panel and the server are now the same program.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let root = manager::project_root(dir);
            let pid = manager::pid_path(&root);
            if let Some(d) = pid.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(pid, std::process::id().to_string());
        }
    }
    loop {
        std::thread::sleep(Duration::from_secs(5));
        trim_working_set();
    }
}

/// Stack size of the request and server threads: they do only shallow work (JSON, TLS), so 256 KiB is plenty and
/// the default 1–2 MiB reserved stack per thread is not wasted (10 keys × server thread + one thread per request).
const THREAD_STACK: usize = 256 * 1024;

/// Spawns a thread with a small stack (the program may handle many threads; virtual memory stays low).
fn spawn_small<F: FnOnce() + Send + 'static>(f: F) {
    let _ = std::thread::Builder::new()
        .stack_size(THREAD_STACK)
        .spawn(f);
}

/// Accepts requests on one server, each in its own thread.
fn serve(server: tiny_http::Server, st: Arc<State>) {
    for rq in server.incoming_requests() {
        let st = st.clone();
        spawn_small(move || handle(&st, rq));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_and_results_become_functions() {
        let req = json!({
            "model": "GigaChat-2-Max",
            "temperature": 0,
            "messages": [
                { "role": "system", "content": "Ты помощник." },
                { "role": "user", "content": [{ "type": "text", "text": "Погода?" }, { "type": "image_url", "image_url": { "url": "data:x" } }] },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "call_6f1e0f8c-1b2a-4c3d-9e8f-0123456789ab", "type": "function", "function": { "name": "weather", "arguments": "{\"city\":\"Москва\"}" } },
                    { "id": "call_x2", "type": "function", "function": { "name": "time", "arguments": "" } }
                ]},
                { "role": "tool", "tool_call_id": "call_6f1e0f8c-1b2a-4c3d-9e8f-0123456789ab", "content": "+5, дождь" },
                { "role": "tool", "tool_call_id": "call_x2", "content": "{\"now\":\"12:00\"}" }
            ],
            "tools": [{ "type": "function", "function": { "name": "weather", "description": "Погода", "parameters": { "type": "object", "properties": { "city": { "type": "string" } } } } }],
            "tool_choice": "auto"
        });
        let g = to_giga(req.clone(), None).unwrap();
        let m = g["messages"].as_array().unwrap();
        assert_eq!(m[0], json!({ "role": "system", "content": "Ты помощник." }));
        assert_eq!(m[1], json!({ "role": "user", "content": "Погода?" }));
        assert_eq!(
            m[2]["function_call"],
            json!({ "name": "weather", "arguments": { "city": "Москва" } })
        );
        assert_eq!(
            m[2]["functions_state_id"],
            "6f1e0f8c-1b2a-4c3d-9e8f-0123456789ab"
        );
        assert_eq!(
            m[3],
            json!({ "role": "function", "name": "weather", "content": "{\"result\":\"+5, дождь\"}" })
        );
        assert_eq!(
            m[4]["function_call"],
            json!({ "name": "time", "arguments": {} })
        );
        assert!(m[4].get("functions_state_id").is_none());
        assert_eq!(
            m[5],
            json!({ "role": "function", "name": "time", "content": "{\"now\":\"12:00\"}" })
        );
        assert_eq!(g["functions"][0]["name"], "weather");
        assert_eq!(g["function_call"], "auto");
        assert_eq!(g["temperature"], 0.01);
    }

    #[test]
    fn none_choice_drops_functions_and_named_choice_is_kept() {
        let base = json!({ "messages": [], "tools": [{ "type": "function", "function": { "name": "f" } }] });
        let mut none = base.clone();
        none["tool_choice"] = json!("none");
        assert!(to_giga(none.clone(), None)
            .unwrap()
            .get("functions")
            .is_none());
        let mut named = base.clone();
        named["tool_choice"] = json!({ "type": "function", "function": { "name": "f" } });
        assert_eq!(
            to_giga(named.clone(), None).unwrap()["function_call"],
            json!({ "name": "f" })
        );
        assert_eq!(
            to_giga(base.clone(), None).unwrap()["functions"][0]["parameters"],
            json!({ "type": "object", "properties": {} })
        );
    }

    #[test]
    fn base64_and_images_are_understood() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVsbG8").unwrap(), b"hello");
        assert!(base64_decode("!!!").is_none());
        let content = json!([
            { "type": "text", "text": "Что тут?" },
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
            { "type": "image_url", "image_url": "https://x/y.jpg" }
        ]);
        assert_eq!(
            image_urls(&mut content.clone()),
            vec![
                "data:image/png;base64,AAAA".to_string(),
                "https://x/y.jpg".to_string()
            ]
        );
        assert_eq!(text_of(&content), "Что тут?");
    }

    #[test]
    fn context_and_bearer_detection() {
        assert_eq!(context_of("GigaChat-4-708B-A41B"), 1_048_576);
        assert_eq!(context_of("GigaChat-3-Ultra"), 131_072);
        assert_eq!(context_of("GigaChat-2-Max"), 32_768);
        assert!(is_bearer_token("aisk_abc"));
        assert!(!is_bearer_token("MDFhMWIyYzct"));
    }

    #[test]
    fn reasoning_is_passed_through() {
        let v = json!({ "choices": [{ "index": 0, "finish_reason": "stop", "message": {
            "role": "assistant", "content": "Ответ", "reasoning_content": "думал так" } }] });
        let o = from_giga(&v, "m");
        assert_eq!(o["choices"][0]["message"]["reasoning_content"], "думал так");
        let mut sent = false;
        let c = chunk_from_giga(
            &json!({ "choices": [{ "index": 0, "delta": { "reasoning_content": "дум" } }] }),
            "id",
            "m",
            &mut sent,
        );
        assert_eq!(c["choices"][0]["delta"]["reasoning_content"], "дум");
    }

    #[test]
    fn openai_endpoint_passes_tools_and_tool_calls_through() {
        let req = json!({
            "model": "GigaChat-4-708B-A41B",
            "messages": [
                { "role": "system", "content": "s" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "abc", "type": "function", "function": { "name": "f", "arguments": "{\"a\":1}" } }
                ]},
                { "role": "tool", "tool_call_id": "abc", "content": "{\"ok\":true}" }
            ],
            "tools": [{ "type": "function", "function": { "name": "f", "parameters": { "type": "object", "properties": {} } } }],
            "tool_choice": "auto"
        });
        let g = to_openai(req.clone());
        assert_eq!(g["tools"][0]["function"]["name"], "f");
        assert_eq!(g["tool_choice"], "auto");
        assert!(g["functions"].is_null());
        assert_eq!(g["messages"][1]["tool_calls"][0]["id"], "abc");
        assert_eq!(g["messages"][2]["role"], "tool");
        assert_eq!(g["messages"][2]["tool_call_id"], "abc");

        let v = json!({
            "choices": [{ "index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": null, "reasoning": "думаю",
                "tool_calls": [{ "index": 0, "type": "function", "id": "abc", "function": { "name": "f", "arguments": "{}" } }] } }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3 }, "model": "m", "created": 1
        });
        let o = from_openai(&v, "m");
        assert_eq!(o["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(o["choices"][0]["message"]["reasoning_content"], "думаю");
        assert_eq!(
            o["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "f"
        );
        assert_eq!(o["choices"][0]["message"]["content"], Value::Null);
    }

    #[test]
    fn answer_with_a_call_becomes_tool_calls() {
        let v = json!({
            "choices": [{ "index": 0, "finish_reason": "function_call", "message": {
                "role": "assistant", "content": "", "functions_state_id": "6f1e0f8c-1b2a-4c3d-9e8f-0123456789ab",
                "function_call": { "name": "weather", "arguments": { "city": "Москва" } } } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15, "precached_prompt_tokens": 4 },
            "model": "GigaChat-2-Max", "created": 1
        });
        let o = from_giga(&v, "x");
        let c = &o["choices"][0];
        assert_eq!(c["finish_reason"], "tool_calls");
        assert_eq!(c["message"]["content"], Value::Null);
        assert_eq!(
            c["message"]["tool_calls"][0]["id"],
            "call_6f1e0f8c-1b2a-4c3d-9e8f-0123456789ab"
        );
        assert_eq!(
            c["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"city\":\"Москва\"}"
        );
        assert_eq!(o["usage"]["prompt_tokens_details"]["cached_tokens"], 4);
        assert_eq!(o["object"], "chat.completion");
    }

    #[test]
    fn plain_answer_and_stream_chunks() {
        let v = json!({ "choices": [{ "index": 0, "finish_reason": "stop", "message": { "role": "assistant", "content": "Привет" } }] });
        let o = from_giga(&v, "GigaChat");
        assert_eq!(
            o["choices"][0]["message"],
            json!({ "role": "assistant", "content": "Привет" })
        );
        assert_eq!(o["model"], "GigaChat");

        let mut sent = false;
        let a = chunk_from_giga(
            &json!({ "choices": [{ "index": 0, "delta": { "content": "При" } }] }),
            "id1",
            "m",
            &mut sent,
        );
        assert_eq!(
            a["choices"][0]["delta"],
            json!({ "role": "assistant", "content": "При" })
        );
        assert_eq!(a["choices"][0]["finish_reason"], Value::Null);
        let b = chunk_from_giga(
            &json!({ "choices": [{ "index": 0, "delta": { "content": "вет" }, "finish_reason": "stop" }] }),
            "id1",
            "m",
            &mut sent,
        );
        assert_eq!(b["choices"][0]["delta"], json!({ "content": "вет" }));
        assert_eq!(b["choices"][0]["finish_reason"], "stop");
        let f = chunk_from_giga(
            &json!({ "choices": [{ "index": 0, "delta": { "function_call": { "name": "f", "arguments": { "a": 1 } } }, "finish_reason": "function_call" }] }),
            "id1",
            "m",
            &mut sent,
        );
        assert_eq!(f["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        assert_eq!(
            f["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(f["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn stream_reader_converts_lines() {
        let up = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"а\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"б\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\n";
        let mut s = Stream {
            up: BufReader::new(Box::new(std::io::Cursor::new(up.as_bytes().to_vec()))
                as Box<dyn Read + Send + Sync>),
            out: Vec::new(),
            at: 0,
            line: String::new(),
            done: false,
            id: "x".into(),
            model: "m".into(),
            role_sent: false,
            openai: false,
            _turn: None,
        };
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        let events: Vec<&str> = text.split("\n\n").filter(|e| !e.is_empty()).collect();
        assert_eq!(events.len(), 3);
        assert!(
            events[0].contains("\"content\":\"а\"") && events[0].contains("\"role\":\"assistant\"")
        );
        assert!(events[1].contains("\"total_tokens\":3"));
        assert_eq!(events[2], "data: [DONE]");
    }

    #[test]
    fn truncation_never_splits_a_character() {
        // Byte 4000 of this string is inside a 3-byte character; slicing by bytes would panic here.
        let s = "€".repeat(5000);
        let t = truncate_chars(&s, 4000);
        assert_eq!(t.chars().count(), 4000);
        assert_eq!(t, "€".repeat(4000));
        assert_eq!(truncate_chars("abcdef", 3), "abc");
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("", 0), "");
    }

    #[test]
    fn base64_handles_long_input() {
        // 10000 'A' = 2500 groups of 4 = 7500 zero bytes; catches any overflow in the bit buffer.
        let d = base64_decode(&"A".repeat(10_000)).unwrap();
        assert_eq!(d.len(), 7500);
        assert!(d.iter().all(|b| *b == 0));
    }

    #[test]
    fn cors_only_for_local_origins() {
        for ok in [
            "http://localhost",
            "http://localhost:3000",
            "https://localhost:8443",
            "http://127.0.0.1:8790",
            "http://[::1]:5173",
        ] {
            assert!(is_local_origin(ok), "{ok}");
        }
        for bad in [
            "https://evil.example",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "http://192.168.1.5",
            "null",
            "file:///c:/x.html",
            "",
        ] {
            assert!(!is_local_origin(bad), "{bad}");
        }
    }

    #[test]
    fn image_urls_to_private_hosts_are_refused() {
        use std::net::IpAddr;
        let parse = |s: &str| s.parse::<IpAddr>().unwrap();
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.0.1",
            "172.16.5.4",
            "169.254.1.1",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
        ] {
            assert!(is_blocked_ip(parse(ip)), "{ip}");
        }
        assert!(!is_blocked_ip(parse("8.8.8.8")));
        assert!(!is_blocked_ip(parse("2606:4700:4700::1111")));
        assert_eq!(
            url_host_port("https://example.com/a b?x=1"),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(
            url_host_port("http://user:pw@example.com:8080/x"),
            Some(("example.com".to_string(), 8080))
        );
        assert_eq!(
            url_host_port("http://[::1]:5173/"),
            Some(("::1".to_string(), 5173))
        );
        assert!(check_public_host("http://127.0.0.1/secret").is_err());
        assert!(check_public_host("http://localhost:8790/healthz").is_err());
        assert!(check_public_host("http://[::1]/x").is_err());
        assert!(check_public_host("ftp://example.com/x").is_err());
    }

    #[test]
    fn openai_passthrough_keeps_extra_params() {
        let req = json!({
            "messages": [], "stop": ["x"], "response_format": { "type": "json_object" },
            "stream_options": { "include_usage": true }, "presence_penalty": 0.5,
            "frequency_penalty": -0.5, "seed": 7
        });
        let g = to_openai(req.clone());
        assert_eq!(g["stop"], json!(["x"]));
        assert_eq!(g["response_format"]["type"], "json_object");
        assert_eq!(g["stream_options"]["include_usage"], true);
        assert_eq!(g["presence_penalty"], 0.5);
        assert_eq!(g["frequency_penalty"], -0.5);
        assert_eq!(g["seed"], 7);
    }

    #[test]
    fn base64_encode_roundtrip() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        for len in 0..40 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&data)).unwrap(), data);
        }
    }

    #[test]
    fn image_id_is_found_in_both_formats() {
        let v1 = json!({ "choices": [{ "message": {
            "content": "Готово <img src=\"b28fbd4f-105a-43e0-ba5a-2faa80b1f43c\" fuse=\"true\"/> кот"
        } }] });
        assert_eq!(
            image_file_id(&v1).as_deref(),
            Some("b28fbd4f-105a-43e0-ba5a-2faa80b1f43c")
        );
        let v2 = json!({ "choices": [{ "message": {
            "content": "",
            "files": [
                { "id": "doc-1", "mime": "application/pdf", "target": "doc" },
                { "id": "img-1", "mime": "image/jpeg", "target": "image" }
            ]
        } }] });
        assert_eq!(image_file_id(&v2).as_deref(), Some("img-1"));
        let none = json!({ "choices": [{ "message": { "content": "просто текст" } }] });
        assert_eq!(image_file_id(&none), None);
        assert_eq!(extract_img_id("<img src='abc'/>").as_deref(), Some("abc"));
    }

    #[test]
    fn image_json_streams_base64_in_pieces() {
        // 5000 bytes is not a multiple of 3: the tail must be padded correctly across chunk borders.
        let data: Vec<u8> = (0..5000).map(|i| (i * 13 + 7) as u8).collect();
        let mut s = ImageJson {
            head: b"{\"created\":1,\"data\":[{\"b64_json\":\"".to_vec(),
            head_at: 0,
            up: BufReader::new(
                Box::new(std::io::Cursor::new(data.clone())) as Box<dyn Read + Send + Sync>
            ),
            carry: [0; 2],
            carry_len: 0,
            out: Vec::new(),
            out_at: 0,
            tail: b"\"}]}",
            tail_at: 0,
            done: false,
            _turn: None,
        };
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["created"], 1);
        let b64 = v["data"][0]["b64_json"].as_str().unwrap();
        assert_eq!(base64_decode(b64).unwrap(), data);
    }
}

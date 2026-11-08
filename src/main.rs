// gigachat-openai: a local OpenAI-compatible server in front of the GigaChat API (Sber), so that programs that speak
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
// - the arguments of a call: a JSON text in OpenAI, a JSON object in GigaChat; a tool's result must be JSON there;
// - GigaChat's `functions_state_id` rides in the id of the call (`call_<id>`), so it comes back with the result;
// - text in parts (OpenAI's content arrays) is joined; pictures are not passed (GigaChat takes them as uploaded files);
// - finish reasons, usage, ids, the streamed chunks.
//
// Settings (environment variables; the key is never kept in a file):
//   GIGACHAT_AUTH_KEY   the authorization key from the GigaChat personal page (Base64 of client_id:secret) — needed
//   GIGACHAT_SCOPE      GIGACHAT_API_PERS (default, individuals), GIGACHAT_API_B2B or GIGACHAT_API_CORP
//   GIGACHAT_PORT       the local port, 8790 by default (listens on 127.0.0.1 only)
//   GIGACHAT_CA         another file with the root certificate GigaChat's certificate is signed by (PEM or DER);
//                       by default the Russian Trusted Root CA built into the program. It is trusted for this
//                       program's connections only, besides the roots of Windows; the certificate is still checked
//   GIGACHAT_OAUTH_URL, GIGACHAT_API_URL   other addresses, if Sber moves them

use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Config {
    auth_key: String,
    scope: String,
    oauth_url: String,
    api_url: String,
    port: u16,
}

struct State {
    cfg: Config,
    http: ureq::Agent,
    /// The access token and when it ends (ms since 1970).
    token: Mutex<Option<(String, u64)>>,
    /// The free plan answers one request at a time: a chat request waits here for its turn.
    busy: Mutex<bool>,
    turn: Condvar,
}

/// A chat request's turn at GigaChat; the next one goes when this is dropped (a stream holds it to its end).
struct Turn(Arc<State>);

impl Turn {
    fn take(st: &Arc<State>) -> Turn {
        let mut b = st.busy.lock().unwrap();
        while *b {
            b = st.turn.wait(b).unwrap();
        }
        *b = true;
        Turn(st.clone())
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap() = false;
        self.0.turn.notify_one();
    }
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    let _ = getrandom::getrandom(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A random UUID v4 (GigaChat's RqUID).
fn uuid4() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

// ---------- the token ----------

impl State {
    fn token(&self, fresh: bool) -> Result<String, (u16, String)> {
        let mut held = self.token.lock().unwrap();
        if !fresh {
            if let Some((t, until)) = held.as_ref() {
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
            Ok(resp) => resp.into_json().map_err(|e| (502, format!("GigaChat: непонятный ответ на запрос токена: {e}")))?,
            Err(e) => return Err(upstream_error("токен", e)),
        };
        let t = v["access_token"].as_str().ok_or((502, "GigaChat не выдал токен".to_string()))?.to_string();
        // expires_at is in ms; a token lives 30 minutes.
        let until = v["expires_at"].as_u64().unwrap_or(now_ms() + 29 * 60_000);
        *held = Some((t.clone(), until));
        Ok(t)
    }

    /// A request to the GigaChat API with the token; a refused token is renewed once.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<ureq::Response, (u16, String)> {
        let url = format!("{}{}", self.cfg.api_url, path);
        let (mut renewed, mut fresh, mut busy) = (false, false, 0u32);
        loop {
            let token = self.token(std::mem::take(&mut fresh))?;
            let req = self.http.request(method, &url).set("Authorization", &format!("Bearer {token}")).set("Accept", "application/json");
            let r = match body {
                Some(b) => req.send_json(b.clone()),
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
                    std::thread::sleep(std::time::Duration::from_millis(500 * (1u64 << busy.min(4))));
                    continue;
                }
                Err(e) => return Err(upstream_error(path, e)),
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
                .and_then(|v| v["message"].as_str().or(v["error"]["message"].as_str()).map(String::from))
                .unwrap_or(text);
            (code, format!("GigaChat ({what}): {msg}"))
        }
        ureq::Error::Transport(t) => {
            let s = t.to_string();
            let low = s.to_lowercase();
            let hint = if low.contains("certificate") || low.contains("сертификат") || s.contains("-2146762487") || s.contains("0x800B0109") {
                " — нет корневого сертификата Минцифры (Russian Trusted Root CA): встроенный сертификат не подошёл, укажите другой в GIGACHAT_CA"
            } else {
                ""
            };
            (502, format!("GigaChat ({what}): нет связи: {s}{hint}"))
        }
    }
}

// ---------- OpenAI → GigaChat ----------

/// Text of OpenAI content: a string, or the text parts of an array (pictures are left out).
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") | Some("input_text") => p.get("text").and_then(Value::as_str).map(String::from),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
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
fn result_json(content: &Value) -> String {
    let text = text_of(content);
    match serde_json::from_str::<Value>(&text) {
        Ok(v) if v.is_object() || v.is_array() => text,
        _ => json!({ "result": text }).to_string(),
    }
}

fn to_giga(req: &Value) -> Value {
    let msgs = req["messages"].as_array().cloned().unwrap_or_default();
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
    for (i, m) in msgs.iter().enumerate() {
        if used[i] {
            continue;
        }
        let role = m["role"].as_str().unwrap_or("user");
        match role {
            "system" | "developer" => system.push(text_of(&m["content"])),
            "assistant" => {
                let text = text_of(&m["content"]);
                let calls = m["tool_calls"].as_array().cloned().unwrap_or_default();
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
                    if let Some(j) = (i + 1..msgs.len()).find(|&j| !used[j] && msgs[j]["role"] == "tool" && msgs[j]["tool_call_id"].as_str() == Some(id)) {
                        used[j] = true;
                        out.push(json!({ "role": "function", "name": c["function"]["name"], "content": result_json(&msgs[j]["content"]) }));
                    }
                }
            }
            "tool" | "function" => {
                let name = m["name"].as_str().map(String::from).or_else(|| m["tool_call_id"].as_str().and_then(|id| names.get(id)).and_then(Value::as_str).map(String::from));
                out.push(json!({ "role": "function", "name": name.unwrap_or_default(), "content": result_json(&m["content"]) }));
            }
            _ => out.push(json!({ "role": "user", "content": text_of(&m["content"]) })),
        }
    }
    // GigaChat takes the system prompt as the first message.
    if !system.is_empty() {
        out.insert(0, json!({ "role": "system", "content": system.join("\n\n") }));
    }

    let mut body = json!({ "model": req["model"].as_str().unwrap_or("GigaChat"), "messages": out });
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
            Value::Object(o) => json!({ "name": o.get("function").and_then(|f| f.get("name")).cloned().unwrap_or(Value::Null) }),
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
    if let Some(n) = req["max_completion_tokens"].as_u64().or(req["max_tokens"].as_u64()) {
        body["max_tokens"] = json!(n);
    }
    if let Some(r) = req["repetition_penalty"].as_f64() {
        body["repetition_penalty"] = json!(r);
    }
    if req["stream"] == true {
        body["stream"] = json!(true);
    }
    body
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
    let id = m["functions_state_id"].as_str().map(|s| format!("call_{s}")).unwrap_or_else(|| format!("call_{}", random_hex(12)));
    Some(json!({ "id": id, "type": "function", "function": { "name": fc["name"], "arguments": args } }))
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

/// GigaChat's stream (SSE) read line by line and given out as OpenAI's.
struct Stream {
    up: BufReader<Box<dyn Read + Send + Sync>>,
    out: Vec<u8>,
    at: usize,
    done: bool,
    id: String,
    model: String,
    role_sent: bool,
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
            let mut line = String::new();
            if self.up.read_line(&mut line)? == 0 {
                self.done = true;
                self.out.extend_from_slice(b"data: [DONE]\n\n");
                continue;
            }
            let line = line.trim_end();
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" {
                self.done = true;
                self.out.extend_from_slice(b"data: [DONE]\n\n");
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
            let c = chunk_from_giga(&v, &self.id, &self.model, &mut self.role_sent);
            self.out.extend_from_slice(format!("data: {c}\n\n").as_bytes());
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

fn json_reply(status: u16, v: &Value) -> Reply {
    let body = v.to_string().into_bytes();
    let len = body.len();
    tiny_http::Response::new(
        tiny_http::StatusCode(status),
        vec![header("Content-Type", "application/json; charset=utf-8")],
        Box::new(std::io::Cursor::new(body)) as Box<dyn Read + Send>,
        Some(len),
        None,
    )
}

fn error_reply(status: u16, message: &str) -> Reply {
    json_reply(status, &json!({ "error": { "message": message, "type": "gigachat_error", "code": status } }))
}

fn models(st: &State) -> Reply {
    match st.call("GET", "/models", None).and_then(|r| r.into_json::<Value>().map_err(|e| (502, e.to_string()))) {
        Ok(v) => {
            let data: Vec<Value> = v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| json!({ "id": m["id"], "object": "model", "created": 0, "owned_by": m["owned_by"].as_str().unwrap_or("salutedevices") }))
                .collect();
            json_reply(200, &json!({ "object": "list", "data": data }))
        }
        Err((code, msg)) => error_reply(code, &msg),
    }
}

fn chat(st: &Arc<State>, body: &str) -> Reply {
    let req: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => return error_reply(400, &format!("Тело запроса — не JSON: {e}")),
    };
    let giga = to_giga(&req);
    let model = giga["model"].as_str().unwrap_or("GigaChat").to_string();
    let turn = Turn::take(st);
    let resp = match st.call("POST", "/chat/completions", Some(&giga)) {
        Ok(r) => r,
        Err((code, msg)) => return error_reply(code, &msg),
    };
    if giga["stream"] == true {
        let stream = Stream {
            up: BufReader::new(resp.into_reader()),
            out: Vec::new(),
            at: 0,
            done: false,
            id: format!("chatcmpl-{}", random_hex(12)),
            model,
            role_sent: false,
            _turn: Some(turn),
        };
        return tiny_http::Response::new(
            tiny_http::StatusCode(200),
            vec![header("Content-Type", "text/event-stream; charset=utf-8"), header("Cache-Control", "no-cache")],
            Box::new(stream) as Box<dyn Read + Send>,
            None,
            None,
        );
    }
    match resp.into_json::<Value>() {
        Ok(v) => json_reply(200, &from_giga(&v, &model)),
        Err(e) => error_reply(502, &format!("GigaChat: непонятный ответ: {e}")),
    }
}

fn handle(st: &Arc<State>, mut rq: tiny_http::Request) {
    let t = Instant::now();
    let method = rq.method().to_string();
    let path = rq.url().split('?').next().unwrap_or("").trim_end_matches('/').to_string();
    // Read as bytes: a body that is not UTF-8 (a console in another code page) must not come out empty.
    let mut raw = Vec::new();
    let _ = rq.as_reader().read_to_end(&mut raw);
    let body = String::from_utf8_lossy(&raw).into_owned();
    let reply = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/models") | ("GET", "/models") => models(st),
        ("POST", "/v1/chat/completions") | ("POST", "/chat/completions") => chat(st, &body),
        ("GET", "") | ("GET", "/v1") => json_reply(200, &json!({ "ok": true, "service": "gigachat-openai" })),
        _ => error_reply(404, &format!("Нет такого адреса: {method} {path}")),
    };
    let code = reply.status_code().0;
    let _ = rq.respond(reply);
    eprintln!("{method} {path} → {code} ({} мс)", t.elapsed().as_millis());
}

fn main() {
    let auth_key = env("GIGACHAT_AUTH_KEY", "");
    if auth_key.is_empty() {
        eprintln!("Нет ключа: задайте переменную окружения GIGACHAT_AUTH_KEY (ключ авторизации из личного кабинета GigaChat).");
        std::process::exit(2);
    }
    // The Russian Trusted Root CA, added to the roots this program trusts (Windows' own stay; nothing is installed):
    // built in (russian_trusted_root_ca.crt from Gosuslugi, SHA-256 D2:6D:2D:02…:CA:8E:CF:31, valid until 2032), or
    // another file named by GIGACHAT_CA.
    const BUILT_IN_CA: &[u8] = include_bytes!("../russian_trusted_root_ca.crt");
    let (ca_bytes, ca_from) = match std::env::var("GIGACHAT_CA").ok().filter(|p| !p.trim().is_empty()) {
        Some(p) => (std::fs::read(&p).unwrap_or_else(|e| panic!("Не удалось прочитать сертификат {p}: {e}")), p),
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
    let cfg = Config {
        auth_key,
        scope: env("GIGACHAT_SCOPE", "GIGACHAT_API_PERS"),
        oauth_url: env("GIGACHAT_OAUTH_URL", "https://ngw.devices.sberbank.ru:9443/api/v2/oauth"),
        api_url: env("GIGACHAT_API_URL", "https://api.giga.chat/v1").trim_end_matches('/').to_string(),
        port: env("GIGACHAT_PORT", "8790").parse().unwrap_or(8790),
    };
    let addr = format!("127.0.0.1:{}", cfg.port);
    let server = match tiny_http::Server::http(&addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Не удалось занять {addr}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("gigachat-openai: http://{addr}/v1 (GigaChat, {}{ca_note})", cfg.scope);
    let st = Arc::new(State { cfg, http, token: Mutex::new(None), busy: Mutex::new(false), turn: Condvar::new() });
    for rq in server.incoming_requests() {
        let st = st.clone();
        std::thread::spawn(move || handle(&st, rq));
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
        let g = to_giga(&req);
        let m = g["messages"].as_array().unwrap();
        assert_eq!(m[0], json!({ "role": "system", "content": "Ты помощник." }));
        assert_eq!(m[1], json!({ "role": "user", "content": "Погода?" }));
        assert_eq!(m[2]["function_call"], json!({ "name": "weather", "arguments": { "city": "Москва" } }));
        assert_eq!(m[2]["functions_state_id"], "6f1e0f8c-1b2a-4c3d-9e8f-0123456789ab");
        assert_eq!(m[3], json!({ "role": "function", "name": "weather", "content": "{\"result\":\"+5, дождь\"}" }));
        assert_eq!(m[4]["function_call"], json!({ "name": "time", "arguments": {} }));
        assert!(m[4].get("functions_state_id").is_none());
        assert_eq!(m[5], json!({ "role": "function", "name": "time", "content": "{\"now\":\"12:00\"}" }));
        assert_eq!(g["functions"][0]["name"], "weather");
        assert_eq!(g["function_call"], "auto");
        assert_eq!(g["temperature"], 0.01);
    }

    #[test]
    fn none_choice_drops_functions_and_named_choice_is_kept() {
        let base = json!({ "messages": [], "tools": [{ "type": "function", "function": { "name": "f" } }] });
        let mut none = base.clone();
        none["tool_choice"] = json!("none");
        assert!(to_giga(&none).get("functions").is_none());
        let mut named = base.clone();
        named["tool_choice"] = json!({ "type": "function", "function": { "name": "f" } });
        assert_eq!(to_giga(&named)["function_call"], json!({ "name": "f" }));
        assert_eq!(to_giga(&base)["functions"][0]["parameters"], json!({ "type": "object", "properties": {} }));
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
        assert_eq!(c["message"]["tool_calls"][0]["id"], "call_6f1e0f8c-1b2a-4c3d-9e8f-0123456789ab");
        assert_eq!(c["message"]["tool_calls"][0]["function"]["arguments"], "{\"city\":\"Москва\"}");
        assert_eq!(o["usage"]["prompt_tokens_details"]["cached_tokens"], 4);
        assert_eq!(o["object"], "chat.completion");
    }

    #[test]
    fn plain_answer_and_stream_chunks() {
        let v = json!({ "choices": [{ "index": 0, "finish_reason": "stop", "message": { "role": "assistant", "content": "Привет" } }] });
        let o = from_giga(&v, "GigaChat");
        assert_eq!(o["choices"][0]["message"], json!({ "role": "assistant", "content": "Привет" }));
        assert_eq!(o["model"], "GigaChat");

        let mut sent = false;
        let a = chunk_from_giga(&json!({ "choices": [{ "index": 0, "delta": { "content": "При" } }] }), "id1", "m", &mut sent);
        assert_eq!(a["choices"][0]["delta"], json!({ "role": "assistant", "content": "При" }));
        assert_eq!(a["choices"][0]["finish_reason"], Value::Null);
        let b = chunk_from_giga(&json!({ "choices": [{ "index": 0, "delta": { "content": "вет" }, "finish_reason": "stop" }] }), "id1", "m", &mut sent);
        assert_eq!(b["choices"][0]["delta"], json!({ "content": "вет" }));
        assert_eq!(b["choices"][0]["finish_reason"], "stop");
        let f = chunk_from_giga(&json!({ "choices": [{ "index": 0, "delta": { "function_call": { "name": "f", "arguments": { "a": 1 } } }, "finish_reason": "function_call" }] }), "id1", "m", &mut sent);
        assert_eq!(f["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        assert_eq!(f["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"], "{\"a\":1}");
        assert_eq!(f["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn stream_reader_converts_lines() {
        let up = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"а\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"б\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\n";
        let mut s = Stream {
            up: BufReader::new(Box::new(std::io::Cursor::new(up.as_bytes().to_vec())) as Box<dyn Read + Send + Sync>),
            out: Vec::new(),
            at: 0,
            done: false,
            id: "x".into(),
            model: "m".into(),
            role_sent: false,
            _turn: None,
        };
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        let events: Vec<&str> = text.split("\n\n").filter(|e| !e.is_empty()).collect();
        assert_eq!(events.len(), 3);
        assert!(events[0].contains("\"content\":\"а\"") && events[0].contains("\"role\":\"assistant\""));
        assert!(events[1].contains("\"total_tokens\":3"));
        assert_eq!(events[2], "data: [DONE]");
    }
}

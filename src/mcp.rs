use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::prospect::{
    try_update_stored_data, AppData, HitListContact, HitListTarget, Prospect, SpecialField,
};
use crate::resume::WorkHistoryEntry;

pub const DEFAULT_MCP_PORT: u16 = 42427;
const MAX_ACTIVE_CONNECTIONS: usize = 32;
const MAX_HEADER_COUNT: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 8192;
const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;

static MCP_BEARER_TOKEN: OnceLock<String> = OnceLock::new();
static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn generate_bearer_token() -> String {
    let mut out = String::with_capacity(64);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for i in 0..4u64 {
        let state = RandomState::new();
        let mut hasher = state.build_hasher();
        hasher.write_u64(i);
        hasher.write_u32(pid);
        hasher.write_u128(nanos);
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out
}

/// Returns the random per-session bearer token required for MCP `/mcp` and `/sse` requests.
pub fn get_mcp_bearer_token() -> String {
    MCP_BEARER_TOKEN.get_or_init(generate_bearer_token).clone()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_acquire_connection(counter: &Arc<AtomicUsize>) -> Option<ConnectionGuard> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        if current >= MAX_ACTIVE_CONNECTIONS {
            return None;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return Some(ConnectionGuard(counter.clone())),
            Err(actual) => current = actual,
        }
    }
}

struct ServerSession {
    stop_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpUiStatus {
    pub enabled: bool,
    pub port: u16,
    pub endpoint: String,
    pub last_action: Option<String>,
}

pub struct McpManager {
    enabled: Arc<AtomicBool>,
    port: u16,
    last_action: Arc<Mutex<Option<String>>>,
    server_session: Mutex<Option<ServerSession>>,
    active_connections: Arc<AtomicUsize>,
}

impl McpManager {
    pub fn new(port: u16) -> Self {
        // Ensure per-session bearer token is initialized
        let _ = get_mcp_bearer_token();
        Self {
            enabled: Arc::new(AtomicBool::new(false)),
            port,
            last_action: Arc::new(Mutex::new(None)),
            server_session: Mutex::new(None),
            active_connections: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn set_last_action(&self, action: impl Into<String>) {
        if let Ok(mut last) = self.last_action.lock() {
            *last = Some(action.into());
        }
    }

    pub fn status(&self) -> McpUiStatus {
        let enabled = self.is_enabled();
        let last_action = self
            .last_action
            .lock()
            .ok()
            .and_then(|g| g.clone());

        McpUiStatus {
            enabled,
            port: self.port,
            endpoint: format!("http://127.0.0.1:{}/mcp", self.port),
            last_action,
        }
    }

    pub fn set_enabled<F>(&self, enable: bool, on_change: F)
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        let mut session_guard = self
            .server_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if enable {
            if self.enabled.load(Ordering::SeqCst) {
                return;
            }
            // Stop any lingering previous session and take its JoinHandle to join off-UI-thread
            let prev_handle = if let Some(mut prev) = session_guard.take() {
                prev.stop_flag.store(true, Ordering::SeqCst);
                prev.join_handle.take()
            } else {
                None
            };

            let session_stop = Arc::new(AtomicBool::new(false));
            self.enabled.store(true, Ordering::SeqCst);

            let enabled_flag = self.enabled.clone();
            let stop_flag = session_stop.clone();
            let port = self.port;
            let last_action = self.last_action.clone();
            let active_connections = self.active_connections.clone();
            let on_change = Arc::new(on_change);

            if let Ok(mut last) = self.last_action.lock() {
                *last = Some(format!("Listening on 127.0.0.1:{}", port));
            }

            let join_handle = std::thread::spawn(move || {
                // Wait for any previous listener thread to release the socket before binding
                if let Some(handle) = prev_handle {
                    let _ = handle.join();
                }
                if stop_flag.load(Ordering::SeqCst) {
                    return;
                }

                let addr = format!("127.0.0.1:{}", port);
                let listener = match TcpListener::bind(&addr) {
                    Ok(l) => {
                        let _ = l.set_nonblocking(true);
                        println!("[Tailorbird MCP] Server listening on http://{}/mcp", addr);
                        l
                    }
                    Err(e) => {
                        eprintln!("[Tailorbird MCP] Failed to bind {}: {}", addr, e);
                        if !stop_flag.load(Ordering::SeqCst) {
                            enabled_flag.store(false, Ordering::SeqCst);
                            if let Ok(mut last) = last_action.lock() {
                                *last = Some(format!("Port {} busy", port));
                            }
                            on_change(format!("Port {} busy", port));
                        }
                        return;
                    }
                };

                while !stop_flag.load(Ordering::SeqCst) && enabled_flag.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stop_flag.load(Ordering::SeqCst)
                                || !enabled_flag.load(Ordering::SeqCst)
                            {
                                break;
                            }
                            let _ = stream.set_nonblocking(false);
                            let Some(conn_guard) = try_acquire_connection(&active_connections) else {
                                let mut s = stream;
                                let _ = write_http_response(
                                    &mut s,
                                    503,
                                    "application/json",
                                    r#"{"error":"Too many active connections"}"#,
                                );
                                continue;
                            };

                            let last_clone = last_action.clone();
                            let cb_clone = on_change.clone();
                            let enabled_clone = enabled_flag.clone();
                            let stop_clone = stop_flag.clone();
                            std::thread::spawn(move || {
                                let _guard = conn_guard;
                                handle_http_connection(
                                    stream,
                                    port,
                                    &enabled_clone,
                                    &stop_clone,
                                    &last_clone,
                                    &*cb_clone,
                                );
                            });
                        }
                        Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
                println!(
                    "[Tailorbird MCP] Server stopped listening on 127.0.0.1:{}",
                    port
                );
            });

            *session_guard = Some(ServerSession {
                stop_flag: session_stop,
                join_handle: Some(join_handle),
            });
        } else {
            self.enabled.store(false, Ordering::SeqCst);
            if let Some(ref session) = *session_guard {
                session.stop_flag.store(true, Ordering::SeqCst);
            }
            if let Ok(mut last) = self.last_action.lock() {
                *last = None;
            }
        }
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<Option<String>, &'static str> {
    let mut line = String::new();
    let bytes = reader
        .take((max_len + 1) as u64)
        .read_line(&mut line)
        .map_err(|_| "IO error")?;
    if bytes == 0 {
        return Ok(None);
    }
    if bytes > max_len && !line.ends_with('\n') {
        return Err("Header line too long");
    }
    if bytes > max_len {
        return Err("Header line too long");
    }
    Ok(Some(line))
}

fn validate_host_and_origin(
    host: Option<&str>,
    origin: Option<&str>,
    port: u16,
) -> Result<(), (u16, &'static str)> {
    if origin.is_some() {
        return Err((403, r#"{"error":"Forbidden: Origin header not allowed"}"#));
    }
    let expected_ip = format!("127.0.0.1:{}", port);
    let expected_localhost = format!("localhost:{}", port);
    match host {
        Some(h)
            if h.eq_ignore_ascii_case(&expected_ip)
                || h.eq_ignore_ascii_case(&expected_localhost) =>
        {
            Ok(())
        }
        _ => Err((403, r#"{"error":"Forbidden: invalid Host header"}"#)),
    }
}

fn validate_bearer_auth(
    auth_header: Option<&str>,
    expected_token: &str,
) -> Result<(), (u16, &'static str)> {
    let Some(header_val) = auth_header else {
        return Err((401, r#"{"error":"Unauthorized: missing bearer token"}"#));
    };
    let Some((scheme, token)) = header_val.split_once(' ') else {
        return Err((401, r#"{"error":"Unauthorized: invalid authorization header"}"#));
    };
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return Err((401, r#"{"error":"Unauthorized: bearer scheme required"}"#));
    }
    if constant_time_eq(token.trim().as_bytes(), expected_token.as_bytes()) {
        Ok(())
    } else {
        Err((401, r#"{"error":"Unauthorized: invalid bearer token"}"#))
    }
}

fn requires_auth(method: &str, path: &str) -> bool {
    path.starts_with("/mcp") || path.starts_with("/sse") || method == "POST"
}

fn handle_http_connection<F>(
    mut stream: TcpStream,
    port: u16,
    enabled: &Arc<AtomicBool>,
    stop_flag: &Arc<AtomicBool>,
    last_action: &Arc<Mutex<Option<String>>>,
    on_change: &F,
) where
    F: Fn(String),
{
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(_) => return,
    };

    let request_line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return,
        Err(_) => {
            let _ = write_http_response(
                &mut stream,
                431,
                "application/json",
                r#"{"error":"Request line too large"}"#,
            );
            return;
        }
    };

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_uppercase();
    let path = parts[1];

    let mut content_length: usize = 0;
    let mut accept_header = String::new();
    let mut host_header: Option<String> = None;
    let mut origin_header: Option<String> = None;
    let mut auth_header: Option<String> = None;
    let mut header_count: usize = 0;

    loop {
        let line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(_) => {
                let _ = write_http_response(
                    &mut stream,
                    431,
                    "application/json",
                    r#"{"error":"Request header line too large"}"#,
                );
                return;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADER_COUNT {
            let _ = write_http_response(
                &mut stream,
                431,
                "application/json",
                r#"{"error":"Too many request headers"}"#,
            );
            return;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-length" => match val.parse::<usize>() {
                    Ok(n) => content_length = n,
                    Err(_) => {
                        let _ = write_http_response(
                            &mut stream,
                            400,
                            "application/json",
                            r#"{"error":"Invalid Content-Length header"}"#,
                        );
                        return;
                    }
                },
                "accept" => accept_header = val.to_ascii_lowercase(),
                "host" => host_header = Some(val.to_string()),
                "origin" => origin_header = Some(val.to_string()),
                "authorization" => auth_header = Some(val.to_string()),
                _ => {}
            }
        }
    }

    if stop_flag.load(Ordering::SeqCst) || !enabled.load(Ordering::SeqCst) {
        let _ = write_http_response(
            &mut stream,
            503,
            "application/json",
            r#"{"error":"MCP server is disabled"}"#,
        );
        return;
    }

    if let Err((code, body)) = validate_host_and_origin(
        host_header.as_deref(),
        origin_header.as_deref(),
        port,
    ) {
        let _ = write_http_response(&mut stream, code, "application/json", body);
        return;
    }

    if requires_auth(&method, path) {
        let token = get_mcp_bearer_token();
        if let Err((code, body)) = validate_bearer_auth(auth_header.as_deref(), &token) {
            let _ = write_http_response(&mut stream, code, "application/json", body);
            return;
        }
    }

    if method == "OPTIONS" {
        let _ = write_http_response(&mut stream, 204, "text/plain", "");
        return;
    }

    if method == "GET" {
        if path.starts_with("/sse") || accept_header.contains("text/event-stream") {
            let _ = stream.set_read_timeout(None);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

            // Distinguish legacy MCP SSE endpoint (/sse) from Streamable HTTP (/mcp)
            let is_legacy_sse = path.starts_with("/sse");
            let initial_response = if is_legacy_sse {
                format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: text/event-stream\r\n\
                     Cache-Control: no-cache\r\n\
                     Connection: keep-alive\r\n\r\n\
                     event: endpoint\r\n\
                     data: http://127.0.0.1:{}/mcp\r\n\r\n",
                    port
                )
            } else {
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/event-stream\r\n\
                 Cache-Control: no-cache\r\n\
                 Connection: keep-alive\r\n\r\n\
                 : stream opened\r\n\r\n"
                    .to_string()
            };

            if stream.write_all(initial_response.as_bytes()).is_ok() && stream.flush().is_ok() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = [0u8; 16];
                let mut ping_ticks = 0;
                while !stop_flag.load(Ordering::SeqCst) && enabled.load(Ordering::SeqCst) {
                    match stream.read(&mut buf) {
                        Ok(0) => {
                            // Client closed connection (FIN / EOF received)
                            break;
                        }
                        Ok(_) => {
                            // Non-empty client data on GET stream, ignore and continue
                        }
                        Err(ref e)
                            if e.kind() == ErrorKind::WouldBlock
                                || e.kind() == ErrorKind::TimedOut =>
                        {
                            // 500ms timeout expired with no data; connection is alive and idle
                        }
                        Err(_) => {
                            // Socket reset or network error, terminate stream
                            break;
                        }
                    }

                    ping_ticks += 1;
                    // Send an SSE keep-alive comment every 15 seconds (30 * 500ms)
                    if ping_ticks >= 30 {
                        ping_ticks = 0;
                        if stream.write_all(b": ping\r\n\r\n").is_err() || stream.flush().is_err() {
                            break;
                        }
                    }
                }
            }
            return;
        }

        let info = json!({
            "name": "tailorbird-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "status": "ready",
            "endpoint": format!("http://127.0.0.1:{}/mcp", port),
            "description": "Tailorbird Local MCP Server for managing candidate profile, work history, prospects, and outreach cards."
        });
        let _ = write_http_response(&mut stream, 200, "application/json", &info.to_string());
        return;
    }

    if method != "POST" {
        let _ = write_http_response(
            &mut stream,
            405,
            "application/json",
            r#"{"error":"Method not allowed"}"#,
        );
        return;
    }

    if content_length > MAX_BODY_BYTES {
        let _ = write_http_response(
            &mut stream,
            413,
            "application/json",
            r#"{"error":"Payload too large"}"#,
        );
        return;
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
        let _ = write_http_response(
            &mut stream,
            400,
            "application/json",
            r#"{"error":"Failed to read request body"}"#,
        );
        return;
    }

    let body_str = String::from_utf8_lossy(&body_bytes);
    let parsed: Value = match serde_json::from_str(&body_str) {
        Ok(v) => v,
        Err(e) => {
            let err_resp = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {}", e) }
            });
            let _ = write_http_response(&mut stream, 200, "application/json", &err_resp.to_string());
            return;
        }
    };

    if let Some(arr) = parsed.as_array() {
        let mut responses = Vec::new();
        for item in arr {
            if let Some(resp) = process_jsonrpc_message(item, last_action, on_change) {
                responses.push(resp);
            }
        }
        if responses.is_empty() {
            let _ = write_http_response(&mut stream, 202, "application/json", "");
        } else {
            let out = Value::Array(responses).to_string();
            let _ = write_http_response(&mut stream, 200, "application/json", &out);
        }
    } else if let Some(resp) = process_jsonrpc_message(&parsed, last_action, on_change)
    {
        let _ = write_http_response(&mut stream, 200, "application/json", &resp.to_string());
    } else {
        // JSON-RPC notification (no id)
        let _ = write_http_response(&mut stream, 202, "application/json", "");
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status_code: u16,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let status_text = match status_code {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let bytes = body.as_bytes();
    let header = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        status_code,
        status_text,
        content_type,
        bytes.len()
    );
    stream.write_all(header.as_bytes())?;
    if !bytes.is_empty() {
        stream.write_all(bytes)?;
    }
    stream.flush()
}

fn process_jsonrpc_message<F>(
    req: &Value,
    last_action: &Arc<Mutex<Option<String>>>,
    on_change: &F,
) -> Option<Value>
where
    F: Fn(String),
{
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications without an `id` do not expect a JSON-RPC response object
    id.as_ref()?;
    let req_id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let client_version = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": client_version,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "tailorbird",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": mcp_tool_definitions()
            }
        })),
        "tools/call" => {
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

            let mut tool_error = false;

            let update_res = try_update_stored_data(|current_data| {
                match execute_mcp_tool(tool_name, &args, current_data) {
                    Ok(exec_out) => {
                        let should_save = exec_out.write_label.is_some();
                        Ok((exec_out, should_save))
                    }
                    Err(err_msg) => {
                        tool_error = true;
                        Err(err_msg)
                    }
                }
            });

            match update_res {
                Ok(exec_out) => {
                    if let Some(write_label) = exec_out.write_label {
                        if let Ok(mut last) = last_action.lock() {
                            *last = Some(write_label.clone());
                        }
                        on_change(write_label);
                    }

                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "isError": false,
                            "content": [
                                {
                                    "type": "text",
                                    "text": exec_out.response_text
                                }
                            ]
                        }
                    }))
                }
                Err(err_msg) => {
                    let message = if tool_error {
                        err_msg
                    } else {
                        format!("Failed to save data: {}", err_msg)
                    };
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "isError": true,
                            "content": [
                                {
                                    "type": "text",
                                    "text": message
                                }
                            ]
                        }
                    }))
                }
            }
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {}", method)
            }
        })),
    }
}

pub struct ToolExecutionOutput {
    pub response_text: String,
    /// When `Some(label)`, indicates the tool modified `AppData` and should record an Undo snapshot.
    pub write_label: Option<String>,
}

pub fn normalize_prospect_status(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "interested" | "saved" | "bookmarked" | "new" | "todo" | "target" => "Interested".to_string(),
        "applied" | "submitted" | "sent" => "Applied".to_string(),
        "screening" | "screen" | "phone screen" | "recruiter screen" | "responded" => "Screening".to_string(),
        "interviewing" | "interview" | "onsite" | "technical" | "final round" => "Interviewing".to_string(),
        "offer" | "offered" | "accepted" => "Offer".to_string(),
        "rejected" | "archived" | "closed" | "declined" | "withdrawn" => "Rejected".to_string(),
        _ => "Interested".to_string(),
    }
}

pub fn normalize_outreach_status(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "contacted" | "reached out" | "sent" | "messaged" | "replied" | "meeting" | "emailed" => {
            "Contacted".to_string()
        }
        _ => "Targeted".to_string(),
    }
}

fn current_date_iso() -> String {
    // Simple UTC date string fallback using UNIX_EPOCH days calculation
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm)
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", year, m, d)
}

fn generate_id(prefix: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{}", prefix, millis, seq)
}

pub fn execute_mcp_tool(
    tool_name: &str,
    args: &Value,
    data: &mut AppData,
) -> Result<ToolExecutionOutput, String> {
    match tool_name {
        "get_tailorbird_data" => {
            let section = args
                .get("section")
                .and_then(|v| v.as_str())
                .unwrap_or("all")
                .to_ascii_lowercase();
            let payload = match section.as_str() {
                "profile" => json!({ "candidateProfile": data.candidate_profile }),
                "work_history" | "workhistory" => json!({ "workHistory": data.work_history }),
                "special_fields" | "specialfields" | "snippets" => {
                    json!({ "specialFields": data.special_fields })
                }
                "prospects" => json!({ "prospects": data.prospects }),
                "outreach" | "outreach_roster" | "hit_list" | "roster" => {
                    json!({ "outreachRoster": data.hit_list })
                }
                _ => json!({
                    "candidateProfile": data.candidate_profile,
                    "workHistory": data.work_history,
                    "specialFields": data.special_fields,
                    "prospects": data.prospects,
                    "outreachRoster": data.hit_list,
                    "searchCriteria": data.search_criteria
                }),
            };
            let pretty = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
            Ok(ToolExecutionOutput {
                response_text: pretty,
                write_label: None,
            })
        }

        "update_candidate_profile" => {
            let mut profile = data.candidate_profile.clone().unwrap_or_default();
            let mut profile_changes: Vec<(&'static str, String, String)> = Vec::new();

            macro_rules! update_profile_field {
                ($arg_key:literal, $field:expr) => {
                    if let Some(v) = args.get($arg_key).and_then(|v| v.as_str()) {
                        let next_val = v.trim().to_string();
                        if $field != next_val {
                            let prev_val = std::mem::replace(&mut $field, next_val.clone());
                            profile_changes.push(($arg_key, prev_val, next_val));
                        }
                    }
                };
            }

            update_profile_field!("fullName", profile.full_name);
            update_profile_field!("role", profile.role);
            update_profile_field!("pronouns", profile.pronouns);
            update_profile_field!("email", profile.email);
            update_profile_field!("phone", profile.phone);
            update_profile_field!("location", profile.location);
            update_profile_field!("currentCompany", profile.current_company);
            update_profile_field!("linkedin", profile.linkedin);
            update_profile_field!("github", profile.github);
            update_profile_field!("portfolioUrl", profile.portfolio_url);
            update_profile_field!("experienceYears", profile.experience_years);
            update_profile_field!("salaryMin", profile.salary_min);
            update_profile_field!("salaryMax", profile.salary_max);
            update_profile_field!("gender", profile.gender);
            update_profile_field!("race", profile.race);
            update_profile_field!("veteranStatus", profile.veteran_status);
            update_profile_field!("disabilityStatus", profile.disability_status);

            if let Some(v) = args.get("resumePath").and_then(|v| v.as_str()) {
                let next_val = v.trim().to_string();
                let prev_val = if !profile.resume_path.is_empty() {
                    profile.resume_path.clone()
                } else {
                    data.resume_source.clone()
                };
                if prev_val != next_val {
                    profile_changes.push(("resumePath", prev_val, next_val.clone()));
                }
                profile.resume_path = next_val.clone();
                data.resume_source = next_val;
            }
            if let Some(v) = args.get("coverLetterPath").and_then(|v| v.as_str()) {
                let next_val = v.trim().to_string();
                let prev_val = if !profile.cover_letter_path.is_empty() {
                    profile.cover_letter_path.clone()
                } else {
                    data.cover_letter_source.clone()
                };
                if prev_val != next_val {
                    profile_changes.push(("coverLetterPath", prev_val, next_val.clone()));
                }
                profile.cover_letter_path = next_val.clone();
                data.cover_letter_source = next_val;
            }

            let summary_name = if profile.full_name.is_empty() {
                "Candidate Profile".to_string()
            } else {
                profile.full_name.clone()
            };
            data.candidate_profile = Some(profile.clone());
            for (field_key, prev_val, next_val) in profile_changes {
                data.record_profile_revert(field_key, prev_val, &next_val);
            }

            Ok(ToolExecutionOutput {
                response_text: format!(
                    "Updated candidate profile for {}.",
                    summary_name
                ),
                write_label: Some(format!("Profile: {}", summary_name)),
            })
        }

        "set_work_history" => {
            let mode = args
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("append")
                .to_ascii_lowercase();
            let entries_val = args
                .get("entries")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "Missing 'entries' array parameter.".to_string())?;

            let mut parsed_entries = Vec::new();
            for (idx, item) in entries_val.iter().enumerate() {
                let id = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("{}-{}", generate_id("wh"), idx));
                let company = item
                    .get("company")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let role = item
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let start_date = item
                    .get("startDate")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let end_date = item
                    .get("endDate")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let summary = item
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();

                parsed_entries.push(WorkHistoryEntry {
                    id,
                    company,
                    role,
                    start_date,
                    end_date,
                    summary,
                });
            }

            let count = parsed_entries.len();
            if mode == "replace" {
                data.work_history = parsed_entries;
            } else {
                for new_entry in parsed_entries {
                    if let Some(existing) = data.work_history.iter_mut().find(|e| {
                        e.id == new_entry.id
                            || (!new_entry.company.is_empty()
                                && e.company.eq_ignore_ascii_case(&new_entry.company)
                                && e.role.eq_ignore_ascii_case(&new_entry.role))
                    }) {
                        *existing = new_entry;
                    } else {
                        data.work_history.push(new_entry);
                    }
                }
            }

            if let Some(ref mut prof) = data.candidate_profile {
                prof.work_history = data.work_history.clone();
            }

            Ok(ToolExecutionOutput {
                response_text: format!(
                    "Saved {} work history position(s) (total: {}).",
                    count,
                    data.work_history.len()
                ),
                write_label: Some(format!("Work History ({} role{})", count, if count == 1 { "" } else { "s" })),
            })
        }

        "upsert_special_field" => {
            let label = args
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if label.is_empty() {
                return Err("Parameter 'label' is required for upsert_special_field.".to_string());
            }

            let id_arg = args.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let (sf_id, prev_sf, next_sf) = if let Some(existing) = data.special_fields.iter_mut().find(|f| {
                (!id_arg.is_empty() && f.id == id_arg) || f.label.eq_ignore_ascii_case(&label)
            }) {
                let prev = existing.clone();
                if existing.id.is_empty() {
                    existing.id = generate_id("sf");
                }
                existing.label = label.clone();
                existing.content = content;
                let updated = existing.clone();
                (updated.id.clone(), Some(prev), updated)
            } else {
                let new_sf = SpecialField {
                    id: if id_arg.is_empty() {
                        generate_id("sf")
                    } else {
                        id_arg.to_string()
                    },
                    label: label.clone(),
                    content,
                };
                let id = new_sf.id.clone();
                data.special_fields.push(new_sf.clone());
                (id, None, new_sf)
            };
            data.record_special_field_revert(&sf_id, prev_sf, &next_sf);

            if let Some(ref mut prof) = data.candidate_profile {
                prof.special_fields = data.special_fields.clone();
            }

            Ok(ToolExecutionOutput {
                response_text: format!("Saved custom snippet '{}'.", label),
                write_label: Some(format!("Snippet: {}", label)),
            })
        }

        "add_prospect" => {
            let company = args
                .get("company")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let job_title = args
                .get("jobTitle")
                .or_else(|| args.get("role"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if company.is_empty() && job_title.is_empty() {
                return Err("At least 'company' or 'jobTitle' must be provided.".to_string());
            }
            let url = args
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let raw_status = args
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("Interested");
            let status = normalize_prospect_status(raw_status);
            let notes = args
                .get("notes")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let date_added = args
                .get("dateAdded")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .unwrap_or_else(current_date_iso);

            let prospect = Prospect {
                id: generate_id("prospect"),
                company: if company.is_empty() {
                    "Unknown Company".to_string()
                } else {
                    company.clone()
                },
                job_title: if job_title.is_empty() {
                    "Open Role".to_string()
                } else {
                    job_title.clone()
                },
                url,
                status: status.clone(),
                date_added,
                notes,
            };

            let display_company = prospect.company.clone();
            let display_title = prospect.job_title.clone();
            let prospect_id = prospect.id.clone();
            let prospect_for_revert = prospect.clone();
            data.prospects.insert(0, prospect);
            data.record_prospect_revert(&prospect_id, None, &prospect_for_revert);

            Ok(ToolExecutionOutput {
                response_text: format!(
                    "Added prospect '{} — {}' with status '{}'.",
                    display_company, display_title, status
                ),
                write_label: Some(format!("Add Prospect: {}", display_company)),
            })
        }

        "update_prospect_status" => {
            let id_filter = args
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let company_filter = args
                .get("company")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let title_filter = args
                .get("jobTitle")
                .or_else(|| args.get("role"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();

            let target = data.prospects.iter_mut().find(|p| {
                if !id_filter.is_empty() && p.id == id_filter {
                    return true;
                }
                let comp_match = !company_filter.is_empty()
                    && p.company.to_ascii_lowercase().contains(&company_filter);
                let title_match = !title_filter.is_empty()
                    && p.job_title.to_ascii_lowercase().contains(&title_filter);
                if !company_filter.is_empty() && !title_filter.is_empty() {
                    comp_match && title_match
                } else {
                    comp_match || title_match
                }
            });

            let prospect = target.ok_or_else(|| {
                "Could not find a matching prospect by id, company, or jobTitle.".to_string()
            })?;

            let prev_prospect = prospect.clone();
            if let Some(raw_status) = args.get("status").and_then(|v| v.as_str()) {
                prospect.status = normalize_prospect_status(raw_status);
            }
            if let Some(notes) = args.get("notes").and_then(|v| v.as_str()) {
                prospect.notes = notes.trim().to_string();
            }
            if let Some(url) = args.get("url").and_then(|v| v.as_str()) {
                if !url.trim().is_empty() {
                    prospect.url = url.trim().to_string();
                }
            }
            if let Some(new_title) = args.get("newJobTitle").and_then(|v| v.as_str()) {
                if !new_title.trim().is_empty() {
                    prospect.job_title = new_title.trim().to_string();
                }
            }

            let prospect_id = prospect.id.clone();
            let updated_prospect = prospect.clone();
            let company_name = prospect.company.clone();
            let updated_status = prospect.status.clone();
            data.record_prospect_revert(&prospect_id, Some(prev_prospect), &updated_prospect);

            Ok(ToolExecutionOutput {
                response_text: format!(
                    "Updated prospect '{}' to status '{}'.",
                    company_name, updated_status
                ),
                write_label: Some(format!("{} → {}", company_name, updated_status)),
            })
        }

        "add_outreach_card" => {
            let company_name = args
                .get("companyName")
                .or_else(|| args.get("company"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if company_name.is_empty() {
                return Err("Parameter 'companyName' is required for add_outreach_card.".to_string());
            }

            let website_url = args
                .get("websiteUrl")
                .or_else(|| args.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let industry = args
                .get("industry")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let status = normalize_outreach_status(
                args.get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Targeted"),
            );

            let contact_obj = args.get("contact").cloned().unwrap_or_else(|| json!({}));
            let contact = HitListContact {
                name: contact_obj
                    .get("name")
                    .or_else(|| args.get("contactName"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                title: contact_obj
                    .get("title")
                    .or_else(|| args.get("contactTitle"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                linkedin_url: contact_obj
                    .get("linkedinUrl")
                    .or_else(|| args.get("contactLinkedin"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                email: contact_obj
                    .get("email")
                    .or_else(|| args.get("contactEmail"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                twitter_url: contact_obj
                    .get("twitterUrl")
                    .or_else(|| args.get("contactTwitter"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                github_url: contact_obj
                    .get("githubUrl")
                    .or_else(|| args.get("contactGithub"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            };

            let draft_message = args
                .get("draftMessage")
                .or_else(|| args.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let value_angle = args
                .get("valueAngle")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let notes = args
                .get("notes")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let today = current_date_iso();

            let card = HitListTarget {
                id: generate_id("target"),
                company_name: company_name.clone(),
                website_url,
                industry,
                status: status.clone(),
                contact,
                value_angle,
                draft_message,
                notes,
                date_added: today.clone(),
                last_contacted: if status == "Contacted" {
                    today
                } else {
                    String::new()
                },
            };

            let card_id = card.id.clone();
            let card_for_revert = card.clone();
            data.hit_list.insert(0, card);
            data.record_outreach_revert(&card_id, None, &card_for_revert);

            Ok(ToolExecutionOutput {
                response_text: format!(
                    "Added outreach card for '{}' ({}).",
                    company_name, status
                ),
                write_label: Some(format!("Outreach: {}", company_name)),
            })
        }

        "update_outreach_card" => {
            let id_filter = args
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let company_filter = args
                .get("companyName")
                .or_else(|| args.get("company"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();

            let card = data
                .hit_list
                .iter_mut()
                .find(|c| {
                    if !id_filter.is_empty() && c.id == id_filter {
                        return true;
                    }
                    !company_filter.is_empty()
                        && c.company_name.to_ascii_lowercase().contains(&company_filter)
                })
                .ok_or_else(|| {
                    "Could not find a matching outreach card by 'id' or 'companyName'.".to_string()
                })?;

            let prev_card = card.clone();
            if let Some(status_raw) = args.get("status").and_then(|v| v.as_str()) {
                card.status = normalize_outreach_status(status_raw);
                if card.status == "Contacted" && card.last_contacted.is_empty() {
                    card.last_contacted = current_date_iso();
                }
            }
            if let Some(v) = args.get("websiteUrl").and_then(|v| v.as_str()) {
                card.website_url = v.trim().to_string();
            }
            if let Some(v) = args.get("industry").and_then(|v| v.as_str()) {
                card.industry = v.trim().to_string();
            }
            if let Some(v) = args.get("draftMessage").or_else(|| args.get("message")).and_then(|v| v.as_str()) {
                card.draft_message = v.trim().to_string();
            }
            if let Some(v) = args.get("valueAngle").and_then(|v| v.as_str()) {
                card.value_angle = v.trim().to_string();
            }
            if let Some(v) = args.get("notes").and_then(|v| v.as_str()) {
                card.notes = v.trim().to_string();
            }
            if let Some(contact_obj) = args.get("contact").and_then(|v| v.as_object()) {
                if let Some(v) = contact_obj.get("name").and_then(|v| v.as_str()) {
                    card.contact.name = v.trim().to_string();
                }
                if let Some(v) = contact_obj.get("title").and_then(|v| v.as_str()) {
                    card.contact.title = v.trim().to_string();
                }
                if let Some(v) = contact_obj.get("linkedinUrl").and_then(|v| v.as_str()) {
                    card.contact.linkedin_url = v.trim().to_string();
                }
                if let Some(v) = contact_obj.get("email").and_then(|v| v.as_str()) {
                    card.contact.email = v.trim().to_string();
                }
                if let Some(v) = contact_obj.get("twitterUrl").and_then(|v| v.as_str()) {
                    card.contact.twitter_url = v.trim().to_string();
                }
                if let Some(v) = contact_obj.get("githubUrl").and_then(|v| v.as_str()) {
                    card.contact.github_url = v.trim().to_string();
                }
            }

            let card_id = card.id.clone();
            let updated_card = card.clone();
            let company_name = card.company_name.clone();
            let status = card.status.clone();
            data.record_outreach_revert(&card_id, Some(prev_card), &updated_card);

            Ok(ToolExecutionOutput {
                response_text: format!(
                    "Updated outreach card for '{}' (status: {}).",
                    company_name, status
                ),
                write_label: Some(format!("Outreach: {}", company_name)),
            })
        }

        _ => Err(format!("Unknown tool: {}", tool_name)),
    }
}

pub fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "get_tailorbird_data",
            "description": "Read the user's Tailorbird job search workspace data (candidate profile, work history, custom snippets, job prospects, and outreach cards).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "section": {
                        "type": "string",
                        "enum": ["all", "profile", "work_history", "special_fields", "prospects", "outreach_roster"],
                        "description": "Which section of Tailorbird data to retrieve (defaults to 'all')."
                    }
                }
            }
        },
        {
            "name": "update_candidate_profile",
            "description": "Populate or update the user's candidate profile fields in Tailorbird. Only provided fields are updated.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fullName": { "type": "string", "description": "Candidate full name, e.g. 'Robin Featherstone'" },
                    "role": { "type": "string", "description": "Target role/title, e.g. 'Senior Nest Architect'" },
                    "pronouns": { "type": "string", "description": "Preferred pronouns" },
                    "email": { "type": "string", "description": "Email address, e.g. 'robin@maplegrove.dev'" },
                    "phone": { "type": "string", "description": "Phone number, e.g. '(555) 247-3637'" },
                    "location": { "type": "string", "description": "Location, e.g. 'Maple Grove Canopy'" },
                    "currentCompany": { "type": "string", "description": "Current or most recent company, e.g. 'Wren Industries'" },
                    "linkedin": { "type": "string", "description": "LinkedIn or professional profile URL" },
                    "github": { "type": "string", "description": "GitHub profile URL" },
                    "portfolioUrl": { "type": "string", "description": "Personal website or portfolio URL" },
                    "experienceYears": { "type": "string", "description": "Years of professional experience" },
                    "salaryMin": { "type": "string", "description": "Minimum target salary" },
                    "salaryMax": { "type": "string", "description": "Maximum target salary" },
                    "gender": { "type": "string" },
                    "race": { "type": "string" },
                    "veteranStatus": { "type": "string" },
                    "disabilityStatus": { "type": "string" },
                    "resumePath": { "type": "string", "description": "Local filesystem path to resume file" },
                    "coverLetterPath": { "type": "string", "description": "Local filesystem path to cover letter file" }
                }
            }
        },
        {
            "name": "set_work_history",
            "description": "Add, update, or replace positions in the user's Tailorbird Work History.",
            "inputSchema": {
                "type": "object",
                "required": ["entries"],
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["append", "replace"],
                        "description": "'append' (default) merges/adds positions; 'replace' overwrites the entire work history list."
                    },
                    "entries": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["company", "role"],
                            "properties": {
                                "id": { "type": "string" },
                                "company": { "type": "string", "description": "Company name, e.g. 'Wren Industries'" },
                                "role": { "type": "string", "description": "Job title, e.g. 'Senior Nest Architect'" },
                                "startDate": { "type": "string", "description": "Start date, e.g. '2022-03'" },
                                "endDate": { "type": "string", "description": "End date, e.g. 'Present'" },
                                "summary": { "type": "string", "description": "Accomplishments and responsibilities" }
                            }
                        }
                    }
                }
            }
        },
        {
            "name": "upsert_special_field",
            "description": "Create or update a reusable custom snippet / application Q&A response in Tailorbird.",
            "inputSchema": {
                "type": "object",
                "required": ["label", "content"],
                "properties": {
                    "id": { "type": "string" },
                    "label": { "type": "string", "description": "Snippet title, e.g. 'Why Canopy Architecture?'" },
                    "content": { "type": "string", "description": "Reusable text content" }
                }
            }
        },
        {
            "name": "add_prospect",
            "description": "Add a new job listing to the Tailorbird Prospects tracker.",
            "inputSchema": {
                "type": "object",
                "required": ["company", "jobTitle"],
                "properties": {
                    "company": { "type": "string", "description": "Company name, e.g. 'Falcon Dynamics'" },
                    "jobTitle": { "type": "string", "description": "Role title, e.g. 'High Velocity Flight Engineer'" },
                    "url": { "type": "string", "description": "Job posting URL" },
                    "status": {
                        "type": "string",
                        "enum": ["Interested", "Applied", "Screening", "Interviewing", "Offer", "Rejected"],
                        "description": "Initial application stage (defaults to 'Interested')"
                    },
                    "notes": { "type": "string", "description": "Optional notes on the role" }
                }
            }
        },
        {
            "name": "update_prospect_status",
            "description": "Update the application status or notes of an existing job prospect in Tailorbird (matches by id, company name, or jobTitle).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Prospect ID if known" },
                    "company": { "type": "string", "description": "Company name to match, e.g. 'Falcon Dynamics'" },
                    "jobTitle": { "type": "string", "description": "Job title to match" },
                    "status": {
                        "type": "string",
                        "enum": ["Interested", "Applied", "Screening", "Interviewing", "Offer", "Rejected"],
                        "description": "New status stage"
                    },
                    "notes": { "type": "string", "description": "Updated notes" },
                    "url": { "type": "string", "description": "Updated job posting URL" }
                }
            }
        },
        {
            "name": "add_outreach_card",
            "description": "Add a target company & decision-maker contact card to the Tailorbird Outreach Roster.",
            "inputSchema": {
                "type": "object",
                "required": ["companyName"],
                "properties": {
                    "companyName": { "type": "string", "description": "Target company name, e.g. 'Owl Analytics'" },
                    "websiteUrl": { "type": "string", "description": "Company website URL" },
                    "industry": { "type": "string", "description": "Industry or focus area" },
                    "status": {
                        "type": "string",
                        "enum": ["Targeted", "Contacted"],
                        "description": "Outreach stage ('Targeted' or 'Contacted')"
                    },
                    "contact": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string", "description": "Contact person name, e.g. 'Finley Sparrow'" },
                            "title": { "type": "string", "description": "Contact title, e.g. 'Seed Procurement Lead'" },
                            "linkedinUrl": { "type": "string" },
                            "email": { "type": "string", "description": "e.g. 'nest@aviary.example'" },
                            "twitterUrl": { "type": "string" },
                            "githubUrl": { "type": "string" }
                        }
                    },
                    "valueAngle": { "type": "string", "description": "Tailored value proposition or alignment angle for the company" },
                    "draftMessage": { "type": "string", "description": "Customized outreach message and value alignment hook" },
                    "notes": { "type": "string", "description": "Research and follow-up notes" }
                }
            }
        },
        {
            "name": "update_outreach_card",
            "description": "Update an existing company card in the Tailorbird Outreach Roster (matches by id or companyName).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "companyName": { "type": "string", "description": "Company name to match, e.g. 'Owl Analytics'" },
                    "status": {
                        "type": "string",
                        "enum": ["Targeted", "Contacted"]
                    },
                    "websiteUrl": { "type": "string" },
                    "industry": { "type": "string" },
                    "contact": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "title": { "type": "string" },
                            "linkedinUrl": { "type": "string" },
                            "email": { "type": "string" },
                            "twitterUrl": { "type": "string" },
                            "githubUrl": { "type": "string" }
                        }
                    },
                    "valueAngle": { "type": "string", "description": "Updated value proposition or alignment angle" },
                    "draftMessage": { "type": "string" },
                    "notes": { "type": "string" }
                }
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_per_field_profile_and_special_field_reverts() {
        let mut data = AppData {
            candidate_profile: Some(crate::autofill::CandidateProfile {
                full_name: "Wren Macaw".to_string(),
                role: "Lead Twig Engineer".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };

        let args = json!({
            "fullName": "Robin Featherstone",
            "role": "Senior Nest Architect",
            "email": "robin@maplegrove.dev"
        });
        let res = execute_mcp_tool("update_candidate_profile", &args, &mut data)
            .expect("update_candidate_profile should succeed");
        assert!(res.write_label.is_some());
        assert_eq!(
            data.mcp_reverts.profile.get("fullName").map(String::as_str),
            Some("Wren Macaw")
        );
        assert_eq!(
            data.mcp_reverts.profile.get("role").map(String::as_str),
            Some("Lead Twig Engineer")
        );
        assert_eq!(
            data.mcp_reverts.profile.get("email").map(String::as_str),
            Some("")
        );

        // Second MCP edit on the same field must preserve original pre-MCP human baseline
        execute_mcp_tool(
            "update_candidate_profile",
            &json!({ "role": "Principal Canopy Architect" }),
            &mut data,
        )
        .expect("second update should succeed");
        assert_eq!(
            data.mcp_reverts.profile.get("role").map(String::as_str),
            Some("Lead Twig Engineer")
        );

        // Human accepts fullName; only role and email remain revertable
        assert!(data.accept_mcp_item("profile", "fullName"));
        assert!(!data.mcp_reverts.profile.contains_key("fullName"));

        // Reverting role restores human baseline without touching fullName or email
        assert!(data.revert_mcp_item("profile", "role").is_some());
        assert_eq!(
            data.candidate_profile.as_ref().unwrap().role,
            "Lead Twig Engineer"
        );
        assert_eq!(
            data.candidate_profile.as_ref().unwrap().full_name,
            "Robin Featherstone"
        );
        assert_eq!(
            data.candidate_profile.as_ref().unwrap().email,
            "robin@maplegrove.dev"
        );

        // Special field add + revert deletes it
        execute_mcp_tool(
            "upsert_special_field",
            &json!({ "label": "Why Wren?", "content": "Because canopy engineering rocks." }),
            &mut data,
        )
        .expect("upsert_special_field should succeed");
        assert_eq!(data.special_fields.len(), 1);
        let sf_id = data.special_fields[0].id.clone();
        assert_eq!(data.mcp_reverts.special_fields.get(&sf_id), Some(&None));
        assert!(data.revert_mcp_item("special_fields", &sf_id).is_some());
        assert!(data.special_fields.is_empty());
        assert!(data.mcp_reverts.special_fields.is_empty());
    }

    #[test]
    fn test_mcp_prospect_add_and_status_update() {
        let mut data = AppData::default();
        let add_args = json!({
            "company": "Falcon Dynamics",
            "jobTitle": "High Velocity Flight Engineer",
            "url": "https://aviary.network/jobs/falcon-1",
            "status": "Saved"
        });
        execute_mcp_tool("add_prospect", &add_args, &mut data).expect("add_prospect should work");
        assert_eq!(data.prospects.len(), 1);
        assert_eq!(data.prospects[0].company, "Falcon Dynamics");
        assert_eq!(data.prospects[0].status, "Interested");
        let pid = data.prospects[0].id.clone();
        assert_eq!(data.mcp_reverts.prospects.get(&pid), Some(&None));

        // Even after MCP updates its own newly created prospect, baseline stays None (added by MCP)
        let update_args = json!({
            "company": "falcon",
            "status": "Interview",
            "notes": "Panel flight check on Friday"
        });
        execute_mcp_tool("update_prospect_status", &update_args, &mut data)
            .expect("update_prospect_status should work");
        assert_eq!(data.prospects[0].status, "Interviewing");
        assert_eq!(data.prospects[0].notes, "Panel flight check on Friday");
        assert_eq!(data.mcp_reverts.prospects.get(&pid), Some(&None));

        // Human accepts prospect, then MCP updates it again -> baseline is Some(prev)
        assert!(data.accept_mcp_item("prospects", &pid));
        execute_mcp_tool(
            "update_prospect_status",
            &json!({ "id": pid, "status": "Offer" }),
            &mut data,
        )
        .expect("second prospect update should work");
        assert_eq!(data.prospects[0].status, "Offer");
        assert!(matches!(data.mcp_reverts.prospects.get(&pid), Some(Some(_))));

        // Reverting restores Interviewing
        assert!(data.revert_mcp_item("prospects", &pid).is_some());
        assert_eq!(data.prospects[0].status, "Interviewing");
        assert!(!data.mcp_reverts.prospects.contains_key(&pid));
    }

    #[test]
    fn test_mcp_outreach_card_add_and_update() {
        let mut data = AppData::default();
        let add_args = json!({
            "companyName": "Owl Analytics",
            "industry": "Nocturnal Telemetry",
            "websiteUrl": "https://maplegrove.dev/owl",
            "status": "Targeted",
            "contact": {
                "name": "Finley Sparrow",
                "title": "Night Shift Data Scientist",
                "email": "nest@aviary.example"
            },
            "draftMessage": "Hello Finley, excited about Owl Analytics' canopy sensors."
        });
        execute_mcp_tool("add_outreach_card", &add_args, &mut data)
            .expect("add_outreach_card should succeed");
        assert_eq!(data.hit_list.len(), 1);
        assert_eq!(data.hit_list[0].company_name, "Owl Analytics");
        assert_eq!(data.hit_list[0].contact.name, "Finley Sparrow");
        let cid = data.hit_list[0].id.clone();
        assert_eq!(data.mcp_reverts.outreach.get(&cid), Some(&None));

        // Human accepts, then MCP edits card -> reverting restores previous card
        assert!(data.accept_mcp_item("outreach", &cid));
        let upd_args = json!({
            "companyName": "Owl Analytics",
            "status": "Reached Out",
            "notes": "Sent intro note via carrier pigeon"
        });
        execute_mcp_tool("update_outreach_card", &upd_args, &mut data)
            .expect("update_outreach_card should succeed");
        assert_eq!(data.hit_list[0].status, "Contacted");
        assert_eq!(data.hit_list[0].notes, "Sent intro note via carrier pigeon");
        assert!(data.revert_mcp_item("outreach", &cid).is_some());
        assert_eq!(data.hit_list[0].status, "Targeted");
        assert_eq!(data.hit_list[0].notes, "");
    }

    #[test]
    fn test_mcp_security_host_origin_and_bearer_auth() {
        let port = 42427;
        let token = get_mcp_bearer_token();
        assert_eq!(token.len(), 64, "Bearer token should be 64 hex chars (256-bit)");

        // Valid hosts without Origin
        assert!(validate_host_and_origin(Some("127.0.0.1:42427"), None, port).is_ok());
        assert!(validate_host_and_origin(Some("localhost:42427"), None, port).is_ok());
        assert!(validate_host_and_origin(Some("LOCALHOST:42427"), None, port).is_ok());

        // Origin header must always be rejected with 403
        assert_eq!(
            validate_host_and_origin(Some("127.0.0.1:42427"), Some("https://evil.example"), port)
                .unwrap_err()
                .0,
            403
        );
        assert_eq!(
            validate_host_and_origin(Some("localhost:42427"), Some("http://localhost:42427"), port)
                .unwrap_err()
                .0,
            403
        );

        // Invalid or missing Host must be rejected with 403 (DNS rebinding protection)
        assert_eq!(
            validate_host_and_origin(Some("rebind.attacker.example:42427"), None, port)
                .unwrap_err()
                .0,
            403
        );
        assert_eq!(
            validate_host_and_origin(Some("127.0.0.1:9999"), None, port)
                .unwrap_err()
                .0,
            403
        );
        assert_eq!(validate_host_and_origin(None, None, port).unwrap_err().0, 403);

        // Bearer auth validation
        assert_eq!(validate_bearer_auth(None, &token).unwrap_err().0, 401);
        assert_eq!(
            validate_bearer_auth(Some("Bearer wrong-token"), &token)
                .unwrap_err()
                .0,
            401
        );
        assert_eq!(
            validate_bearer_auth(Some(&format!("Basic {}", token)), &token)
                .unwrap_err()
                .0,
            401
        );
        assert!(validate_bearer_auth(Some(&format!("Bearer {}", token)), &token).is_ok());
    }

    fn send_raw_http_to_handler(raw_request: &str, port: u16) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("Bind ephemeral port");
        let addr = listener.local_addr().unwrap();
        let enabled = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let last_action = Arc::new(Mutex::new(None));

        let server_thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("Accept connection");
            handle_http_connection(
                stream,
                port,
                &enabled,
                &stop,
                &last_action,
                &|_| {},
            );
        });

        let mut client = TcpStream::connect(addr).expect("Connect to test server");
        client
            .write_all(raw_request.as_bytes())
            .expect("Write HTTP request");
        let mut resp = String::new();
        let _ = client.read_to_string(&mut resp);
        let _ = server_thread.join();
        resp
    }

    #[test]
    fn test_mcp_http_rejects_origin_bad_host_unauth_and_413_and_no_cors() {
        let port = 42427;
        let token = get_mcp_bearer_token();

        // 1. Origin header -> 403, no CORS header
        let req_origin = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\n\r\n{{}}",
            port, token
        );
        let resp_origin = send_raw_http_to_handler(&req_origin, port);
        assert!(resp_origin.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(!resp_origin.contains("Access-Control-Allow-Origin"));

        // 2. Bad Host -> 403
        let req_host = format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example:{}\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\n\r\n{{}}",
            port, token
        );
        let resp_host = send_raw_http_to_handler(&req_host, port);
        assert!(resp_host.starts_with("HTTP/1.1 403 Forbidden"));

        // 3. Missing Authorization on /mcp -> 401
        let req_unauth = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 2\r\n\r\n{{}}",
            port
        );
        let resp_unauth = send_raw_http_to_handler(&req_unauth, port);
        assert!(resp_unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        // 4. Missing Authorization on /sse -> 401
        let req_sse_unauth = format!("GET /sse HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", port);
        let resp_sse_unauth = send_raw_http_to_handler(&req_sse_unauth, port);
        assert!(resp_sse_unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        // 5. Oversized Content-Length (> 10 MB) -> 413 Payload Too Large
        let req_large = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n",
            port,
            token,
            MAX_BODY_BYTES + 1
        );
        let resp_large = send_raw_http_to_handler(&req_large, port);
        assert!(resp_large.starts_with("HTTP/1.1 413 Payload Too Large"));

        // 6. Valid authenticated initialize request -> 200 OK with Cargo version and no CORS header
        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#;
        let req_ok = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            port,
            token,
            init_body.len(),
            init_body
        );
        let resp_ok = send_raw_http_to_handler(&req_ok, port);
        assert!(resp_ok.starts_with("HTTP/1.1 200 OK"));
        assert!(!resp_ok.contains("Access-Control-Allow-Origin"));
        assert!(resp_ok.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn test_mcp_schema_sync_and_salary_fields() {
        let tools = mcp_tool_definitions();
        let arr = tools.as_array().expect("Tools should be an array");

        let profile_tool = arr
            .iter()
            .find(|t| t["name"] == "update_candidate_profile")
            .expect("update_candidate_profile schema should exist");
        let profile_props = &profile_tool["inputSchema"]["properties"];
        assert!(profile_props.get("currentCompany").is_some());
        assert!(profile_props.get("salaryMin").is_some());
        assert!(profile_props.get("salaryMax").is_some());

        let add_outreach = arr
            .iter()
            .find(|t| t["name"] == "add_outreach_card")
            .expect("add_outreach_card schema should exist");
        assert!(add_outreach["inputSchema"]["properties"]
            .get("valueAngle")
            .is_some());

        let upd_outreach = arr
            .iter()
            .find(|t| t["name"] == "update_outreach_card")
            .expect("update_outreach_card schema should exist");
        assert!(upd_outreach["inputSchema"]["properties"]
            .get("valueAngle")
            .is_some());

        // Execute update_candidate_profile with currentCompany, salaryMin, salaryMax
        let mut data = AppData::default();
        let args = json!({
            "fullName": "Peregrine Swift",
            "currentCompany": "Wren Industries",
            "salaryMin": "140000",
            "salaryMax": "180000"
        });
        execute_mcp_tool("update_candidate_profile", &args, &mut data)
            .expect("update_candidate_profile should succeed");
        let prof = data.candidate_profile.expect("Profile should be created");
        assert_eq!(prof.current_company, "Wren Industries");
        assert_eq!(prof.salary_min, "140000");
        assert_eq!(prof.salary_max, "180000");
    }

    #[test]
    fn test_generate_id_uniqueness() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = generate_id("prospect");
            assert!(ids.insert(id), "Generated IDs must be strictly unique");
        }
    }
}

//! HTTP solve server (`window-vm --server`) modelled on cfsolve's `cf-server`.
//!
//! Each POST /solve runs an independent v2 solve (own V8 isolate, cookie jar, HTTP client,
//! identity/profile) and returns the minted `g-recaptcha-response` token in JSON.
//! POST /solve-v3 (or POST /solve with `"version":"v3"`) runs the pure-HTTP anchor ->
//! reload flow and returns a v3 token. No dumps are written to disk. `GET /health` is the
//! liveness probe.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::chain::{self, ChainOpts};
use crate::emit::SolveReport;

const MAX_BODY: usize = 1 << 20;
const MAX_HEADER: usize = 64 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const PROFILES: &[&str] = &["mac", "win", "linux"];

#[derive(Clone)]
pub struct ServerConfig {
    pub listen: String,
    pub concurrency: usize,
    pub default_profile: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SolveRequest {
    url: String,
    sitekey: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    rounds: Option<u32>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    proxy: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    solve_image: Option<bool>,
    #[serde(default)]
    window: Option<String>,
}

struct Busy(Arc<AtomicUsize>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn env_nonempty(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub fn run(config: ServerConfig) -> i32 {
    let listener = match TcpListener::bind(&config.listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("[server] bind {} failed: {error}", config.listen);
            return 2;
        }
    };
    let busy = Arc::new(AtomicUsize::new(0));
    eprintln!(
        "[server] recaptcha-v8 listening on {} concurrency={} profiles={}",
        config.listen,
        config.concurrency,
        PROFILES.join(",")
    );
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("[server] accept error: {error}");
                continue;
            }
        };
        let config = config.clone();
        let busy = busy.clone();
        std::thread::spawn(move || handle_connection(stream, config, busy));
    }
    0
}

fn random_profile() -> String {
    use rand::Rng as _;
    let index = rand::thread_rng().gen_range(0..PROFILES.len());
    PROFILES[index].to_string()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn respond(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        reason(status),
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn error_json(error: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": error.to_string()})
}

struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut buffer = Vec::with_capacity(8192);
    let header_end;
    loop {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).map_err(|e| format!("read failed: {e}"))?;
        if read == 0 {
            return Err("empty request".into());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = index;
            break;
        }
        if buffer.len() > MAX_HEADER {
            return Err("request headers too large".into());
        }
    }
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or("/").split('?').next().unwrap_or("/").to_string();
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY {
        return Err("request body too large".into());
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let mut chunk = vec![0u8; (content_length - body.len()).min(8192)];
        let read = stream.read(&mut chunk).map_err(|e| format!("read body failed: {e}"))?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(HttpRequest { method, path, body })
}

fn solve_response(report: SolveReport, elapsed_ms: u64) -> Value {
    let ok = report.token && report.token_value.is_some();
    let mut value = json!({
        "ok": ok,
        "token": if ok { json!(report.token_value) } else { Value::Null },
        "profile": report.profile,
        "elapsed_ms": elapsed_ms,
        "anchor": report.anchor,
        "reload": report.reload,
        "challenge": report.challenge,
        "solved": report.solved,
        "error": if ok { Value::Null } else { json!(report.error.unwrap_or_else(|| "solve_failed".into())) },
    });
    if !ok {
        value["token"] = Value::Null;
    }
    value
}

fn wants_v3(request: &SolveRequest) -> bool {
    matches!(
        request.version.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("v3" | "recaptcha-v3" | "recaptcha_v3" | "3")
    )
}

fn handle_solve_v3(request: &SolveRequest, profile: String) -> Result<Value, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    let report = runtime.block_on(crate::v3::solve(crate::v3::V3Opts {
        url: request.url.clone(),
        sitekey: request.sitekey.clone(),
        action: request.action.clone().unwrap_or_default(),
        endpoint: request.endpoint.clone().unwrap_or_else(|| "api2".into()),
        profile_id: profile,
        proxy: request.proxy.clone(),
    }));
    let mut value = report.to_json();
    if !report.ok && value.get("error").map(Value::is_null).unwrap_or(true) {
        value["error"] = json!("v3_solve_failed");
    }
    Ok(value)
}

fn handle_solve(config: &ServerConfig, request: SolveRequest) -> Result<Value, String> {
    if request.url.trim().is_empty() {
        return Err("url is required".into());
    }
    if request.sitekey.trim().is_empty() {
        return Err("sitekey is required".into());
    }
    let profile = request
        .profile
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| config.default_profile.clone())
        .unwrap_or_else(random_profile);
    if wants_v3(&request) {
        return handle_solve_v3(&request, profile);
    }
    let opts = ChainOpts {
        url: request.url,
        sitekey: request.sitekey,
        profile_id: profile,
        vm_name: "script_7".into(),
        rounds: request.rounds.unwrap_or(8).clamp(1, 16),
        model: request.model.unwrap_or_else(|| "parakeet-v2".into()),
        solve_image: request.solve_image.unwrap_or(false),
        mode: request.mode.unwrap_or_else(|| "demo".into()),
        alias: request.alias.unwrap_or_default(),
        code: request.code.unwrap_or_default(),
        window_off: request.window.as_deref() == Some("off"),
        timeout_ms: request.timeout_ms.unwrap_or(600_000).clamp(5_000, 600_000),
        dump_dir: None,
        proxy: request.proxy,
        page_context: None,
        fresh_session: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    let started = Instant::now();
    let report = runtime.block_on(chain::solve(opts));
    Ok(solve_response(report, started.elapsed().as_millis() as u64))
}

fn handle_connection(mut stream: TcpStream, config: ServerConfig, busy: Arc<AtomicUsize>) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let request = match read_request(&mut stream) {
        Ok(request) => request,
        Err(error) => {
            let _ = respond(&mut stream, 400, &error_json(error));
            return;
        }
    };
    if request.method == "GET" && request.path == "/health" {
        let _ = respond(
            &mut stream,
            200,
            &json!({
                "ok": true,
                "solver": "recaptcha-v8",
                "versions": ["v2", "v3"],
                "profiles": PROFILES,
                "concurrency": config.concurrency,
            }),
        );
        return;
    }
    if request.method == "GET" && request.path == "/profiles" {
        let _ = respond(&mut stream, 200, &json!({"ok": true, "profiles": PROFILES}));
        return;
    }
    if request.method != "POST" {
        let _ = respond(&mut stream, 405, &error_json("use POST /solve or GET /health"));
        return;
    }
    if request.path != "/solve" && request.path != "/solve-v3" {
        let _ = respond(&mut stream, 404, &error_json("unknown endpoint"));
        return;
    }

    // Acquire a concurrency slot without blocking the accept loop.
    let mut current = busy.load(Ordering::SeqCst);
    loop {
        if current >= config.concurrency {
            let _ = respond(&mut stream, 429, &error_json("solve concurrency limit reached"));
            return;
        }
        match busy.compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
    let _slot = Busy(busy);

    let mut parsed: SolveRequest = match serde_json::from_slice(&request.body) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = respond(&mut stream, 400, &error_json(format!("invalid JSON: {error}")));
            return;
        }
    };
    if request.path == "/solve-v3" {
        parsed.version = Some("v3".into());
    }
    let profile = parsed
        .profile
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| config.default_profile.clone())
        .unwrap_or_else(random_profile);
    parsed.profile = Some(profile.clone());
    eprintln!(
        "[server] solve start profile={} url={}",
        profile,
        parsed.url.chars().take(120).collect::<String>()
    );
    let result = handle_solve(&config, parsed);
    let (status, value) = match result {
        Ok(value) => {
            let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if ok { (200, value) } else { (500, value) }
        }
        Err(error) => (400, error_json(error)),
    };
    eprintln!(
        "[server] solve done profile={} status={} ok={} elapsed_ms={}",
        profile,
        status,
        value.get("ok").and_then(Value::as_bool).unwrap_or(false),
        value.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0)
    );
    let _ = respond(&mut stream, status, &value);
}

pub fn config_from_cli(
    listen: Option<String>,
    concurrency: Option<usize>,
    default_profile: Option<String>,
) -> ServerConfig {
    let listen = listen
        .filter(|value| !value.trim().is_empty())
        .or_else(|| env_nonempty(&["RC_LISTEN", "CF_LISTEN"]))
        .unwrap_or_else(|| "127.0.0.1:8080".into());
    let concurrency = concurrency
        .filter(|value| *value > 0)
        .or_else(|| env_nonempty(&["RC_CONCURRENCY", "CF_CONCURRENCY"]).and_then(|v| v.parse::<usize>().ok()))
        .filter(|value| *value > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2));
    let default_profile = default_profile
        .filter(|value| !value.trim().is_empty())
        .or_else(|| env_nonempty(&["RC_PROFILE", "CF_MACHINE"]))
        .map(|value| {
            // CF_MACHINE is a directory in cfsolve (`profiles/linux`); keep only its leaf.
            std::path::Path::new(&value)
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
                .unwrap_or(value)
        });
    ServerConfig { listen, concurrency, default_profile }
}

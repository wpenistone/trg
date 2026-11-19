use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent::{AgentResponse, HostIdentity};
use crate::manifest::BenchManifest;
use crate::runner::{run_baseline, run_check};

const MAX_REQUEST_LINE: usize = 4 * 1024;
const MAX_HEADER_LINE: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 16;

/// Configuration for the single-tenant bare-metal benchmark worker daemon.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    /// Listen `host:port` (defaults to `127.0.0.1:7700`).
    pub bind_addr: String,
    /// Bearer token required on `POST /v1/jobs` (mandatory for non-loopback binds).
    pub auth_token: Option<String>,
}

impl WorkerConfig {
    /// Create a worker config bound to `bind_addr`, reading `TRG_WORKER_TOKEN` from env if set.
    pub fn new(bind_addr: impl Into<String>) -> Self {
        let auth_token = std::env::var("TRG_WORKER_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty());
        Self {
            bind_addr: bind_addr.into(),
            auth_token,
        }
    }

    /// Set an explicit bearer authentication token.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        let t = token.into();
        self.auth_token = (!t.trim().is_empty()).then_some(t);
        self
    }
}

/// Remote job submission payload accepted by `POST /v1/jobs`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerJobRequest {
    pub manifest: BenchManifest,
    pub suite: String,
    /// `"baseline"` or `"check"`.
    pub mode: String,
    #[serde(default)]
    pub fast_probe: bool,
}

/// Handle to a running single-tenant HTTP bare-metal benchmark worker; stops on drop.
pub struct WorkerHandle {
    addr: String,
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    /// Bound `host:port` address of this worker.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Base HTTP URL of this worker.
    pub fn url(&self) -> String {
        format!("http://{}", wakeup_addr(self.local_addr))
    }

    /// Stop accepting new jobs and join the listener thread.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&wakeup_addr(self.local_addr), Duration::from_secs(1));
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Start a strictly single-tenant bare-metal worker HTTP/1.1 daemon in a background thread.
pub fn spawn_worker(bind_addr: &str) -> Result<WorkerHandle, String> {
    spawn_worker_with_config(WorkerConfig::new(bind_addr))
}

/// Start a configured worker daemon (enforcing bearer auth on non-loopback binds).
pub fn spawn_worker_with_config(config: WorkerConfig) -> Result<WorkerHandle, String> {
    let listener = bind_and_verify(&config)?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?;
    let addr = local_addr.to_string();
    let _ = listener.set_nonblocking(false);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let state = Arc::new(WorkerState {
        exec_lock: Mutex::new(()),
        auth_token: config.auth_token,
        active_conns: AtomicUsize::new(0),
    });

    let thread = thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            let Ok(stream) = stream else {
                continue;
            };
            dispatch_connection(stream, Arc::clone(&state));
        }
    });

    Ok(WorkerHandle {
        addr,
        local_addr,
        stop,
        thread: Some(thread),
    })
}

/// Run the single-tenant worker daemon synchronously in the foreground until terminated.
pub fn serve_worker_blocking(bind_addr: &str) -> Result<(), String> {
    serve_worker_with_config(WorkerConfig::new(bind_addr))
}

/// Run a configured single-tenant worker synchronously in the foreground.
pub fn serve_worker_with_config(config: WorkerConfig) -> Result<(), String> {
    let listener = bind_and_verify(&config)?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?;
    let state = Arc::new(WorkerState {
        exec_lock: Mutex::new(()),
        auth_token: config.auth_token,
        active_conns: AtomicUsize::new(0),
    });
    eprintln!(
        "trg single-tenant worker listening on http://{local} (auth={})",
        state.auth_token.is_some()
    );
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        dispatch_connection(stream, Arc::clone(&state));
    }
    Ok(())
}

/// Submit a benchmark job to a remote bare-metal `trg worker` over HTTP/1.1 (uses `TRG_WORKER_TOKEN` if set).
pub fn submit_remote(base_url: &str, request: &WorkerJobRequest) -> Result<AgentResponse, String> {
    let token = std::env::var("TRG_WORKER_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty());
    submit_remote_with_token(base_url, request, token.as_deref())
}

/// Submit a benchmark job to a remote bare-metal `trg worker` with an explicit bearer token.
pub fn submit_remote_with_token(
    base_url: &str,
    request: &WorkerJobRequest,
    token: Option<&str>,
) -> Result<AgentResponse, String> {
    let host_port = base_url
        .trim()
        .strip_prefix("http://")
        .unwrap_or(base_url.trim())
        .trim_end_matches('/');
    let body = serde_json::to_vec(request).map_err(|e| format!("encode request failed: {e}"))?;

    let mut stream = TcpStream::connect(host_port)
        .map_err(|e| format!("failed to connect to remote worker `{host_port}`: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let auth_hdr = match token {
        Some(t) if !t.is_empty() => format!("Authorization: Bearer {t}\r\n"),
        _ => String::new(),
    };
    let header = format!(
        "POST /v1/jobs HTTP/1.1\r\nHost: {host_port}\r\n{auth_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(header.as_bytes())
        .and_then(|_| stream.write_all(&body))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("failed sending job to worker: {e}"))?;

    let mut raw = Vec::new();
    let read_res = stream
        .take((MAX_BODY_BYTES + 64 * 1024) as u64)
        .read_to_end(&mut raw);
    if let Err(e) = read_res
        && !raw.windows(4).any(|w| w == b"\r\n\r\n")
    {
        return Err(format!("failed reading worker response: {e}"));
    }
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from worker".to_string())?;
    if head.starts_with("HTTP/1.1 401") {
        return Err(
            "remote worker rejected request (401 Unauthorized: set TRG_WORKER_TOKEN)".into(),
        );
    }
    serde_json::from_str::<AgentResponse>(resp_body)
        .map_err(|e| format!("invalid AgentResponse JSON from worker: {e}"))
}

struct WorkerState {
    exec_lock: Mutex<()>,
    auth_token: Option<String>,
    active_conns: AtomicUsize,
}

fn bind_and_verify(config: &WorkerConfig) -> Result<TcpListener, String> {
    let listener = TcpListener::bind(&config.bind_addr)
        .map_err(|e| format!("failed to bind worker on {}: {e}", config.bind_addr))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?;
    if !local.ip().is_loopback() && config.auth_token.is_none() {
        return Err(format!(
            "refusing to bind non-loopback address {local} without TRG_WORKER_TOKEN / --token"
        ));
    }
    Ok(listener)
}

fn wakeup_addr(local: SocketAddr) -> SocketAddr {
    match local.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), local.port())
        }
        _ => local,
    }
}

fn dispatch_connection(mut stream: TcpStream, state: Arc<WorkerState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let prev = state.active_conns.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_CONCURRENT_CONNS {
        state.active_conns.fetch_sub(1, Ordering::AcqRel);
        write_http_json(&mut stream, 503, "{\"error\":\"too_many_connections\"}");
        return;
    }
    // Handle each socket off the accept loop so /v1/health stays live while exec_lock is held.
    let _ = thread::spawn(move || {
        handle_connection(stream, &state);
        state.active_conns.fetch_sub(1, Ordering::AcqRel);
    });
}

fn handle_connection(mut stream: TcpStream, state: &WorkerState) {
    let Some(req) = read_http_request(&mut stream) else {
        write_http_json(&mut stream, 400, "{\"error\":\"bad_request\"}");
        return;
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/health") => {
            let busy = state.exec_lock.try_lock().is_err();
            write_http_json(
                &mut stream,
                200,
                &format!("{{\"ok\":true,\"busy\":{busy}}}"),
            );
        }
        ("GET", "/v1/hardware") => {
            let id = HostIdentity::capture(true);
            let json = serde_json::to_string(&id).unwrap_or_else(|_| "{}".into());
            write_http_json(&mut stream, 200, &json);
        }
        ("POST", "/v1/jobs") => {
            if let Some(ref expected) = state.auth_token {
                let authorized = req
                    .authorization
                    .as_deref()
                    .and_then(|h| h.strip_prefix("Bearer "))
                    .is_some_and(|given| ct_eq(given.as_bytes(), expected.as_bytes()));
                if !authorized {
                    write_http_json(&mut stream, 401, "{\"error\":\"unauthorized\"}");
                    return;
                }
            }
            let job: WorkerJobRequest = match serde_json::from_slice(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    let err = AgentResponse::infra_error("worker", format!("bad job JSON: {e}"));
                    let json = serde_json::to_string(&err).unwrap_or_else(|_| "{}".into());
                    write_http_json(&mut stream, 400, &json);
                    return;
                }
            };
            if let Err(msg) = validate_worker_paths(&job.manifest) {
                let err = AgentResponse::infra_error("worker", msg);
                let json = serde_json::to_string(&err).unwrap_or_else(|_| "{}".into());
                write_http_json(&mut stream, 400, &json);
                return;
            }
            // Strictly single-tenant execution: only one benchmark runs on this machine at a time.
            let _serial_guard = state.exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let resp = match job.mode.as_str() {
                "baseline" => run_baseline(&job.manifest, &job.suite, job.fast_probe),
                _ => run_check(&job.manifest, &job.suite, job.fast_probe),
            };
            let json = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into());
            write_http_json(&mut stream, 200, &json);
        }
        _ => {
            write_http_json(&mut stream, 404, "{\"error\":\"not_found\"}");
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

fn read_bounded_line(reader: &mut BufReader<TcpStream>, max_bytes: usize) -> Option<String> {
    let mut out = Vec::new();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_until(b'\n', &mut out).ok()?;
    if n == 0 || out.len() > max_bytes {
        return None;
    }
    String::from_utf8(out).ok()
}

fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let req_line = read_bounded_line(&mut reader, MAX_REQUEST_LINE)?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut content_len = 0usize;
    let mut authorization = None;
    let mut headers_seen = 0usize;
    loop {
        let line = read_bounded_line(&mut reader, MAX_HEADER_LINE)?;
        if line == "\r\n" || line == "\n" {
            break;
        }
        headers_seen += 1;
        if headers_seen > MAX_HEADERS {
            return None;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_len = val.parse().ok()?;
            } else if key.eq_ignore_ascii_case("authorization") {
                authorization = Some(val.to_owned());
            } else if key.eq_ignore_ascii_case("transfer-encoding") {
                return None;
            }
        }
    }
    if content_len > MAX_BODY_BYTES {
        return None;
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(HttpRequest {
        method,
        path,
        authorization,
        body,
    })
}

fn validate_worker_paths(manifest: &BenchManifest) -> Result<(), String> {
    if has_parent_dir(&manifest.state_dir) {
        return Err("manifest.state_dir must not contain `..` path traversal".into());
    }
    if let Some(ref cal) = manifest.calibration_output
        && has_parent_dir(cal)
    {
        return Err("manifest.calibration_output must not contain `..` path traversal".into());
    }
    Ok(())
}

fn has_parent_dir(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_http_json(stream: &mut TcpStream, status: u16, json: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

use crate::credit::{APICreditError, APICreditEvents, APICreditRequest, APICreditStore};
use crate::endpoint_launch::{MANAGED_SETTINGS_FILE, SettingsOverride, is_telemetry_key};
use crate::launch::read_bounded_regular;
use crate::profile::{Profile, ProfileAuthKind, hex_lower};
use chrono::Utc;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fmt;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const EXPORT_INTERVAL_MS: u32 = 1000;
const DEFAULT_MAX_BODY: usize = 4 * 1_048_576;
const DISCARD_LIMIT: usize = 64 * 1_048_576;
const HEAD_LIMIT: usize = 16_384;
const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const MAXIMUM_CONNECTIONS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum APICreditLaunchError {
    ReceiverUnavailable,
    LaunchFailed(i32),
}

impl fmt::Display for APICreditLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReceiverUnavailable => {
                f.write_str("Could not start Claudock's local usage receiver.")
            }
            Self::LaunchFailed(code) => {
                let err = std::io::Error::from_raw_os_error(*code);
                write!(f, "Could not launch Claude Code: {err}.")
            }
        }
    }
}

impl std::error::Error for APICreditLaunchError {}

// ---------------------------------------------------------------------------
// APICreditCapture (`Sources/UsageCore/APICredit.swift`)
// ---------------------------------------------------------------------------

pub struct APICreditCapture;

impl APICreditCapture {
    pub const EXPORT_INTERVAL_MS: u32 = EXPORT_INTERVAL_MS;

    pub fn managed_settings_files() -> Vec<String> {
        vec![MANAGED_SETTINGS_FILE.to_owned()]
    }

    /// Replaces every inherited `OTEL_*` variable and `CLAUDE_CODE_ENABLE_TELEMETRY` with
    /// OTLP/HTTP JSON log export to the loopback receiver's `port` and `path`.
    pub fn environment(
        base: &BTreeMap<String, String>,
        port: u16,
        path: &str,
    ) -> BTreeMap<String, String> {
        let mut result: BTreeMap<String, String> = base
            .iter()
            .filter(|(k, _)| !is_telemetry_key(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        result.insert("CLAUDE_CODE_ENABLE_TELEMETRY".to_owned(), "1".to_owned());
        result.insert("OTEL_LOGS_EXPORTER".to_owned(), "otlp".to_owned());
        result.insert(
            "OTEL_EXPORTER_OTLP_PROTOCOL".to_owned(),
            "http/json".to_owned(),
        );
        result.insert(
            "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL".to_owned(),
            "http/json".to_owned(),
        );
        result.insert(
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT".to_owned(),
            format!("http://127.0.0.1:{port}{path}"),
        );
        result.insert(
            "OTEL_LOGS_EXPORT_INTERVAL".to_owned(),
            EXPORT_INTERVAL_MS.to_string(),
        );
        result
    }

    /// Lists settings files whose `env` defines any telemetry key that could override capture.
    pub fn overriding_settings(
        config_directory: &str,
        working_directory: &str,
        managed_settings: &[String],
    ) -> Vec<SettingsOverride> {
        let mut files = vec![
            format!("{config_directory}/settings.json"),
            format!("{config_directory}/settings.local.json"),
            format!("{working_directory}/.claude/settings.json"),
            format!("{working_directory}/.claude/settings.local.json"),
        ];
        files.extend(managed_settings.iter().cloned());
        let mut out = Vec::new();
        for file in files {
            let Some(data) = read_bounded_regular(Path::new(&file), 1_048_576) else {
                continue;
            };
            let Ok(root) = serde_json::from_slice::<Value>(&data) else {
                continue;
            };
            let Some(env_obj) = root.get("env").and_then(Value::as_object) else {
                continue;
            };
            let mut keys: Vec<&String> = env_obj.keys().filter(|k| is_telemetry_key(k)).collect();
            keys.sort();
            for key in keys {
                out.push(SettingsOverride {
                    file: file.clone(),
                    key: key.clone(),
                });
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// APICreditReceiver (pure HTTP/1.1 loopback OTLP log receiver)
// ---------------------------------------------------------------------------

struct ConnEntry {
    fd: RawFd,
    opened: Instant,
    active: bool,
    trusted: bool,
}

struct ConnState {
    connections: Vec<ConnEntry>,
    active_handlers: usize,
}

struct ReceiverInner {
    path: String,
    maximum_body: usize,
    on_body: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
    stopping: AtomicBool,
    wake_write_fd: AtomicI32,
    state: Mutex<ConnState>,
    done_cv: Condvar,
}

/// Ephemeral loopback-only HTTP/1.1 server for OTLP/HTTP JSON log exports.
pub struct APICreditReceiver {
    port: u16,
    path: String,
    inner: Arc<ReceiverInner>,
    accept_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl APICreditReceiver {
    pub fn start<F>(on_body: F) -> Result<Self, APICreditLaunchError>
    where
        F: Fn(Vec<u8>) + Send + Sync + 'static,
    {
        Self::start_with_limit(DEFAULT_MAX_BODY, on_body)
    }

    pub fn start_with_limit<F>(
        maximum_body: usize,
        on_body: F,
    ) -> Result<Self, APICreditLaunchError>
    where
        F: Fn(Vec<u8>) + Send + Sync + 'static,
    {
        let token = hex_lower(Uuid::new_v4().as_bytes());
        let path = format!("/{token}/v1/logs");

        let listener = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        if listener < 0 {
            return Err(APICreditLaunchError::ReceiverUnavailable);
        }
        if !prepare_socket(listener) {
            unsafe {
                libc::close(listener);
            }
            return Err(APICreditLaunchError::ReceiverUnavailable);
        }

        let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        #[cfg(target_os = "macos")]
        {
            addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
        }
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_port = 0;
        addr.sin_addr.s_addr = u32::from_be_bytes([127, 0, 0, 1]).to_be();

        let mut addr_len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let bound = unsafe {
            libc::bind(
                listener,
                (&addr as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        let named = unsafe {
            libc::getsockname(
                listener,
                (&mut addr as *mut libc::sockaddr_in).cast::<libc::sockaddr>(),
                &mut addr_len,
            )
        };
        let flags = unsafe { libc::fcntl(listener, libc::F_GETFL) };
        let ok = bound == 0
            && named == 0
            && unsafe { libc::listen(listener, 16) } == 0
            && flags >= 0
            && unsafe { libc::fcntl(listener, libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0;
        if !ok {
            unsafe {
                libc::close(listener);
            }
            return Err(APICreditLaunchError::ReceiverUnavailable);
        }
        let port = u16::from_be(addr.sin_port);

        let mut pipe_fds = [0i32; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            unsafe {
                libc::close(listener);
            }
            return Err(APICreditLaunchError::ReceiverUnavailable);
        }
        for &fd in &pipe_fds {
            let f = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            if f >= 0 {
                let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, f | libc::O_NONBLOCK) };
            }
        }
        let (wake_read, wake_write) = (pipe_fds[0], pipe_fds[1]);

        let inner = Arc::new(ReceiverInner {
            path: path.clone(),
            maximum_body,
            on_body: Arc::new(on_body),
            stopping: AtomicBool::new(false),
            wake_write_fd: AtomicI32::new(wake_write),
            state: Mutex::new(ConnState {
                connections: Vec::new(),
                active_handlers: 0,
            }),
            done_cv: Condvar::new(),
        });

        let accept_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("claudock-otlp-accept".to_owned())
            .spawn(move || accept_loop(listener, wake_read, accept_inner))
            .map_err(|_| {
                unsafe {
                    libc::close(listener);
                    libc::close(wake_read);
                    libc::close(wake_write);
                }
                APICreditLaunchError::ReceiverUnavailable
            })?;

        Ok(Self {
            port,
            path,
            inner,
            accept_thread: Mutex::new(Some(handle)),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// Stops accepting, lets active requests finish (up to 3 s), then shuts down idle/stalled
    /// connections and waits up to 1 s more.
    pub fn stop(&self) {
        if self.inner.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let wake_fd = self.inner.wake_write_fd.swap(-1, Ordering::SeqCst);
        if wake_fd >= 0 {
            let byte = 1u8;
            unsafe {
                let _ = libc::write(wake_fd, (&byte as *const u8).cast(), 1);
                libc::close(wake_fd);
            }
        }
        if let Some(handle) = self
            .accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_secs(3);
        while guard.active_handlers > 0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (g, timeout) = self
                .inner
                .done_cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if timeout.timed_out() {
                break;
            }
        }
        if guard.active_handlers > 0 {
            let open: Vec<RawFd> = guard.connections.iter().map(|c| c.fd).collect();
            drop(guard);
            for fd in open {
                unsafe {
                    libc::shutdown(fd, libc::SHUT_RDWR);
                }
            }
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let final_deadline = Instant::now() + Duration::from_secs(1);
            while guard.active_handlers > 0 {
                let Some(rem) = final_deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, timeout) = self
                    .inner
                    .done_cv
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                if timeout.timed_out() {
                    break;
                }
            }
        }
    }
}

impl Drop for APICreditReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::needless_bool)]
fn prepare_socket(fd: RawFd) -> bool {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let one: libc::c_int = 1;
        if unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        } != 0
        {
            return false;
        }
    }
    true
}

fn accept_loop(listener: RawFd, wake_read: RawFd, inner: Arc<ReceiverInner>) {
    loop {
        if inner.stopping.load(Ordering::SeqCst) {
            break;
        }
        let mut pfds = [
            libc::pollfd {
                fd: listener,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 100) };
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if ready == 0 {
            continue;
        }
        if (pfds[1].revents & libc::POLLIN) != 0 || inner.stopping.load(Ordering::SeqCst) {
            break;
        }
        if (pfds[0].revents & libc::POLLIN) != 0 {
            accept_pending(listener, &inner);
        }
    }
    unsafe {
        libc::close(listener);
        libc::close(wake_read);
    }
}

fn accept_pending(listener: RawFd, inner: &Arc<ReceiverInner>) {
    loop {
        let conn = unsafe { libc::accept(listener, std::ptr::null_mut(), std::ptr::null_mut()) };
        if conn < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            if err == libc::EMFILE || err == libc::ENFILE {
                thread::sleep(Duration::from_millis(100));
            }
            return;
        }
        let flags = unsafe { libc::fcntl(conn, libc::F_GETFL) };
        let ok = prepare_socket(conn)
            && flags >= 0
            && unsafe { libc::fcntl(conn, libc::F_SETFL, flags & !libc::O_NONBLOCK) } == 0;
        if !ok {
            unsafe {
                libc::close(conn);
            }
            continue;
        }

        let opened = Instant::now();
        let accepted = {
            let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut accept = !inner.stopping.load(Ordering::SeqCst);
            if accept && guard.connections.len() >= MAXIMUM_CONNECTIONS {
                if let Some(idle_idx) = guard.connections.iter().position(|c| {
                    !c.active
                        && !c.trusted
                        && opened.duration_since(c.opened) > Duration::from_secs(1)
                }) {
                    let evicted = guard.connections.remove(idle_idx);
                    unsafe {
                        libc::shutdown(evicted.fd, libc::SHUT_RDWR);
                    }
                } else {
                    accept = false;
                }
            }
            if accept {
                guard.connections.push(ConnEntry {
                    fd: conn,
                    opened,
                    active: false,
                    trusted: false,
                });
                guard.active_handlers += 1;
            }
            accept
        };

        if !accepted {
            unsafe {
                libc::close(conn);
            }
            continue;
        }

        let handler_inner = Arc::clone(inner);
        let spawned = thread::Builder::new()
            .name("claudock-otlp-conn".to_owned())
            .spawn(move || {
                serve_connection(&handler_inner, conn, opened);
                let mut guard = handler_inner
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.connections.retain(|c| c.fd != conn);
                unsafe {
                    libc::close(conn);
                }
                guard.active_handlers = guard.active_handlers.saturating_sub(1);
                if guard.active_handlers == 0 {
                    handler_inner.done_cv.notify_all();
                }
            });
        if spawned.is_err() {
            let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.connections.retain(|c| c.fd != conn);
            unsafe {
                libc::close(conn);
            }
            guard.active_handlers = guard.active_handlers.saturating_sub(1);
            if guard.active_handlers == 0 {
                inner.done_cv.notify_all();
            }
        }
    }
}

fn mark_connection(inner: &ReceiverInner, fd: RawFd, f: impl FnOnce(&mut ConnEntry)) {
    let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.connections.iter_mut().find(|c| c.fd == fd) {
        f(entry);
    }
}

fn serve_connection(inner: &ReceiverInner, fd: RawFd, opened: Instant) {
    let mut reader = ConnReader {
        fd,
        buffer: Vec::new(),
        deadline: opened + HEAD_TIMEOUT,
    };
    let mut trusted = false;
    loop {
        reader.deadline = if trusted {
            Instant::now() + KEEP_ALIVE_IDLE_TIMEOUT
        } else {
            opened + HEAD_TIMEOUT
        };
        if reader.buffer.is_empty() && !reader.fill(Some(&inner.stopping)) {
            return;
        }
        if trusted {
            reader.deadline = Instant::now() + HEAD_TIMEOUT;
        } else {
            mark_connection(inner, fd, |c| c.active = true);
        }
        let Some(head_bytes) = reader.read_head(HEAD_LIMIT) else {
            respond(fd, "400 Bad Request", true);
            return;
        };
        let Some(req) = HttpRequest::parse(&head_bytes) else {
            respond(fd, "400 Bad Request", true);
            return;
        };
        if req.method != "POST" || req.path != inner.path || req.from_browser {
            respond(fd, "404 Not Found", true);
            return;
        }
        if !req.json {
            respond(fd, "415 Unsupported Media Type", true);
            return;
        }
        if !trusted {
            trusted = true;
            mark_connection(inner, fd, |c| c.trusted = true);
        }
        reader.deadline = Instant::now() + BODY_TIMEOUT;
        if req.expects_continue {
            send_all(fd, b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        let body = if req.chunked {
            reader.read_chunked_body(inner.maximum_body, DISCARD_LIMIT)
        } else if let Some(len) = req.content_length
            && len <= DISCARD_LIMIT
        {
            reader.read_body(len, inner.maximum_body)
        } else {
            None
        };
        let Some(body_opt) = body else {
            respond(fd, "413 Content Too Large", true);
            return;
        };
        if let Some(data) = body_opt
            && req.identity_encoding
        {
            (inner.on_body)(data);
        }
        respond(fd, "200 OK", req.closes);
        if req.closes {
            return;
        }
    }
}

fn respond(fd: RawFd, status: &str, close: bool) {
    let body = if status.starts_with("200") { "{}" } else { "" };
    let close_hdr = if close { "Connection: close\r\n" } else { "" };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{close_hdr}\r\n{body}",
        body.len()
    );
    send_all(fd, resp.as_bytes());
}

fn send_all(fd: RawFd, data: &[u8]) {
    #[cfg(target_os = "macos")]
    let flags = 0;
    #[cfg(not(target_os = "macos"))]
    let flags = libc::MSG_NOSIGNAL;

    let mut offset = 0usize;
    while offset < data.len() {
        let n = unsafe {
            libc::send(
                fd,
                data.as_ptr().add(offset).cast(),
                data.len() - offset,
                flags,
            )
        };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }
        if n == 0 {
            return;
        }
        offset += n as usize;
    }
}

struct HttpRequest {
    method: String,
    path: String,
    content_length: Option<usize>,
    chunked: bool,
    closes: bool,
    expects_continue: bool,
    identity_encoding: bool,
    json: bool,
    from_browser: bool,
}

impl HttpRequest {
    fn parse(head: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(head).ok()?;
        let mut lines = text.split("\r\n");
        let first = lines.next()?;
        let parts: Vec<&str> = first.split(' ').filter(|s| !s.is_empty()).collect();
        if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
            return None;
        }
        let mut headers: HashMap<String, String> = HashMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let (name, val) = line.split_once(':')?;
            headers.insert(name.to_ascii_lowercase(), val.trim().to_owned());
        }
        let method = parts[0].to_owned();
        let path = parts[1].split('?').next().unwrap_or("").to_owned();
        let chunked = headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let content_length = if let Some(raw) = headers.get("content-length") {
            Some(raw.parse::<usize>().ok()?)
        } else if chunked {
            None
        } else {
            Some(0)
        };
        let conn = headers
            .get("connection")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let closes =
            conn.contains("close") || (parts[2] == "HTTP/1.0" && !conn.contains("keep-alive"));
        let expects_continue = headers
            .get("expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"));
        let identity_encoding = matches!(
            headers
                .get("content-encoding")
                .map(|v| v.to_ascii_lowercase())
                .as_deref(),
            None | Some("") | Some("identity")
        );
        let json = headers
            .get("content-type")
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("application/json"));
        let from_browser = headers.contains_key("origin") || headers.contains_key("sec-fetch-mode");
        Some(Self {
            method,
            path,
            content_length,
            chunked,
            closes,
            expects_continue,
            identity_encoding,
            json,
            from_browser,
        })
    }
}

struct ConnReader {
    fd: RawFd,
    buffer: Vec<u8>,
    deadline: Instant,
}

impl ConnReader {
    fn fill(&mut self, stopping: Option<&AtomicBool>) -> bool {
        let mut chunk = [0u8; 65_536];
        loop {
            let Some(remaining) = self.deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let wait_ms = (remaining.as_millis().min(100) as libc::c_int).max(1);
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if ready < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return false;
            }
            if ready == 0 {
                if stopping.is_some_and(|s| s.load(Ordering::SeqCst)) {
                    return false;
                }
                continue;
            }
            let n = unsafe { libc::recv(self.fd, chunk.as_mut_ptr().cast(), chunk.len(), 0) };
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return false;
            }
            if n == 0 {
                return false;
            }
            self.buffer.extend_from_slice(&chunk[..n as usize]);
            return true;
        }
    }

    fn read_head(&mut self, limit: usize) -> Option<Vec<u8>> {
        loop {
            if let Some(pos) = find_bytes(&self.buffer, b"\r\n\r\n") {
                let head = self.buffer[..pos].to_vec();
                self.buffer.drain(..pos + 4);
                return Some(head);
            }
            if self.buffer.len() > limit || !self.fill(None) {
                return None;
            }
        }
    }

    fn read_line(&mut self, limit: usize) -> Option<String> {
        loop {
            if let Some(pos) = find_bytes(&self.buffer, b"\r\n") {
                let line = std::str::from_utf8(&self.buffer[..pos]).ok()?.to_owned();
                self.buffer.drain(..pos + 2);
                return Some(line);
            }
            if self.buffer.len() > limit || !self.fill(None) {
                return None;
            }
        }
    }

    /// Returns `None` on early EOF/timeout, `Some(Some(data))` if kept, `Some(None)` if discarded (> keep_up_to).
    fn read_body(&mut self, length: usize, keep_up_to: usize) -> Option<Option<Vec<u8>>> {
        let keep = length <= keep_up_to;
        let mut data = if keep {
            Vec::with_capacity(length.min(65_536))
        } else {
            Vec::new()
        };
        let mut remaining = length;
        while remaining > 0 {
            if self.buffer.is_empty() && !self.fill(None) {
                return None;
            }
            let take = remaining.min(self.buffer.len());
            if keep {
                data.extend_from_slice(&self.buffer[..take]);
            }
            self.buffer.drain(..take);
            remaining -= take;
        }
        Some(if keep { Some(data) } else { None })
    }

    fn read_chunked_body(&mut self, keep_up_to: usize, limit: usize) -> Option<Option<Vec<u8>>> {
        let mut data = Vec::new();
        let mut total = 0usize;
        let mut keep = true;
        loop {
            let line = self.read_line(1024)?;
            let size_field = line.split(';').next()?.trim();
            let size = usize::from_str_radix(size_field, 16).ok()?;
            if size == 0 {
                let mut trailers = 0usize;
                loop {
                    let trailer = self.read_line(HEAD_LIMIT)?;
                    if trailer.is_empty() {
                        return Some(if keep { Some(data) } else { None });
                    }
                    trailers += trailer.len();
                    if trailers > HEAD_LIMIT {
                        return None;
                    }
                }
            }
            if size > limit.saturating_sub(total) {
                return None;
            }
            total += size;
            if total > keep_up_to {
                keep = false;
                data.clear();
            }
            let keep_limit = if keep { size } else { 0 };
            let chunk = if keep {
                self.read_body(size, keep_limit)?
            } else {
                // Force discard even when size == 0 (already handled above).
                let _ = self.read_body(size, 0)?;
                None
            };
            if self.read_line(2).as_deref() != Some("") {
                return None;
            }
            if keep && let Some(bytes) = chunk {
                data.extend_from_slice(&bytes);
            }
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// CaptureSession (serial background worker with 5s retry backoff)
// ---------------------------------------------------------------------------

enum CaptureMsg {
    Body(Vec<u8>),
    Finish(mpsc::Sender<CaptureSummary>),
}

struct CaptureSummary {
    sessions: HashSet<String>,
    unsaved: usize,
    failure: Option<APICreditError>,
}

struct CaptureSession {
    tx: mpsc::Sender<CaptureMsg>,
    write_lock: Arc<Mutex<()>>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl CaptureSession {
    fn start(profile_id: String, home: String) -> Self {
        let (tx, rx) = mpsc::channel::<CaptureMsg>();
        let write_lock = Arc::new(Mutex::new(()));
        let worker_lock = Arc::clone(&write_lock);
        let worker = thread::Builder::new()
            .name("claudock-credit-capture".to_owned())
            .spawn(move || {
                let mut pending: Vec<APICreditRequest> = Vec::new();
                let mut sessions: HashSet<String> = HashSet::new();
                let mut failure: Option<APICreditError> = None;
                let mut retry_after: Option<Instant> = None;

                let save = |pending: &mut Vec<APICreditRequest>,
                            failure: &mut Option<APICreditError>,
                            retry_after: &mut Option<Instant>| {
                    if pending.is_empty() {
                        return;
                    }
                    let _guard = worker_lock.lock().unwrap_or_else(|e| e.into_inner());
                    match APICreditStore::record_requests(pending, &profile_id, &home) {
                        Ok(_) => {
                            pending.clear();
                            *failure = None;
                            *retry_after = None;
                        }
                        Err(err) => {
                            *failure = Some(err);
                            *retry_after = Some(Instant::now() + Duration::from_secs(5));
                        }
                    }
                };

                while let Ok(msg) = rx.recv() {
                    match msg {
                        CaptureMsg::Body(body) => {
                            let reqs = APICreditEvents::requests_from_otlp_json(&body);
                            if reqs.is_empty() {
                                continue;
                            }
                            for req in &reqs {
                                sessions.insert(req.session_id.clone());
                            }
                            pending.extend(reqs);
                            if retry_after.is_none_or(|at| Instant::now() >= at) {
                                save(&mut pending, &mut failure, &mut retry_after);
                            }
                        }
                        CaptureMsg::Finish(reply) => {
                            save(&mut pending, &mut failure, &mut retry_after);
                            let _ = reply.send(CaptureSummary {
                                sessions,
                                unsaved: pending.len(),
                                failure,
                            });
                            break;
                        }
                    }
                }
            })
            .expect("spawn capture worker");

        Self {
            tx,
            write_lock,
            worker: Mutex::new(Some(worker)),
        }
    }

    fn enqueue(&self, body: Vec<u8>) {
        let _ = self.tx.send(CaptureMsg::Body(body));
    }

    fn while_idle<F: FnOnce()>(&self, body: F) {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        body();
    }

    fn finish(&self) -> CaptureSummary {
        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self.tx.send(CaptureMsg::Finish(reply_tx));
        let summary = reply_rx.recv().unwrap_or(CaptureSummary {
            sessions: HashSet::new(),
            unsaved: 0,
            failure: None,
        });
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        summary
    }
}

// ---------------------------------------------------------------------------
// APICreditLaunch (supervised child process with signal forwarding & job control)
// ---------------------------------------------------------------------------

const JOB_CONTROL_SIGNALS: &[libc::c_int] = &[
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
    libc::SIGPIPE,
];
const FORWARDED_SIGNALS: &[libc::c_int] = &[libc::SIGTERM, libc::SIGHUP];
const TRACKED_SIGNALS: &[libc::c_int] = &[
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
    libc::SIGPIPE,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGCHLD,
];

static CHILD_PID: AtomicI32 = AtomicI32::new(0);
static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_to_child(sig: libc::c_int) {
    let child = CHILD_PID.load(Ordering::Relaxed);
    if child > 0 {
        unsafe {
            libc::kill(child, sig);
        }
    } else {
        PENDING_SIGNAL.store(sig, Ordering::Relaxed);
    }
}

struct Dispositions {
    actions: Vec<(libc::c_int, libc::sigaction)>,
}

impl Dispositions {
    fn capture() -> Self {
        let mut actions = Vec::with_capacity(TRACKED_SIGNALS.len());
        for &sig in TRACKED_SIGNALS {
            let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
            unsafe {
                libc::sigaction(sig, std::ptr::null(), &mut current);
            }
            actions.push((sig, current));
        }
        Self { actions }
    }

    fn handler_addr(action: &libc::sigaction) -> usize {
        action.sa_sigaction
    }

    fn is_default(&self, sig: libc::c_int) -> bool {
        self.actions
            .iter()
            .find(|(s, _)| *s == sig)
            .is_some_and(|(_, act)| Self::handler_addr(act) == libc::SIG_DFL)
    }

    fn is_ignored(&self, sig: libc::c_int) -> bool {
        self.actions
            .iter()
            .find(|(s, _)| *s == sig)
            .is_some_and(|(_, act)| Self::handler_addr(act) == libc::SIG_IGN)
    }

    fn set_handler(sig: libc::c_int, handler: usize) {
        let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
        act.sa_sigaction = handler;
        unsafe {
            libc::sigemptyset(&mut act.sa_mask);
        }
        act.sa_flags = libc::SA_RESTART;
        unsafe {
            libc::sigaction(sig, &act, std::ptr::null_mut());
        }
    }

    fn take_over(&self) -> Vec<libc::c_int> {
        CHILD_PID.store(0, Ordering::SeqCst);
        PENDING_SIGNAL.store(0, Ordering::SeqCst);
        if self.is_ignored(libc::SIGCHLD) {
            Self::set_handler(libc::SIGCHLD, libc::SIG_DFL);
        }
        let mut changed = Vec::new();
        for &sig in JOB_CONTROL_SIGNALS {
            if !self.is_ignored(sig) {
                Self::set_handler(sig, libc::SIG_IGN);
                changed.push(sig);
            }
        }
        for &sig in FORWARDED_SIGNALS {
            if !self.is_ignored(sig) {
                Self::set_handler(sig, forward_to_child as *const () as usize);
                changed.push(sig);
            }
        }
        changed
    }

    fn ignore_forwarded(&self) {
        for &sig in FORWARDED_SIGNALS {
            if !self.is_ignored(sig) {
                Self::set_handler(sig, libc::SIG_IGN);
            }
        }
    }

    fn restore(&self) {
        for &(sig, act) in &self.actions {
            unsafe {
                libc::sigaction(sig, &act, std::ptr::null_mut());
            }
        }
    }
}

pub struct APICreditLaunch;

impl APICreditLaunch {
    /// Runs Claude Code as a supervised child with loopback OTLP spend capture, ledger recording,
    /// and `.claude.json` session-total reconciliation. Returns child exit status or `128 + signal`.
    pub fn run<W>(
        profile: &Profile,
        executable: &str,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        working_directory: &str,
        home: impl AsRef<Path>,
        mut warn: W,
    ) -> Result<i32, APICreditLaunchError>
    where
        W: FnMut(&str),
    {
        let home = home.as_ref();
        let label = if profile.auth_kind == ProfileAuthKind::Vertex {
            "Vertex budget"
        } else {
            "Console credit"
        };
        for ov in APICreditCapture::overriding_settings(
            &profile.config_directory,
            working_directory,
            &APICreditCapture::managed_settings_files(),
        ) {
            warn(&format!(
                "{} sets {} for Claude Code, which can send its usage events elsewhere; this run's spend may be missing from the {label} estimate.",
                ov.file, ov.key
            ));
        }

        let capture = Arc::new(CaptureSession::start(
            profile.id(),
            home.to_string_lossy().into_owned(),
        ));
        let capture_cb = Arc::clone(&capture);
        let receiver = APICreditReceiver::start(move |body| capture_cb.enqueue(body))?;

        let capture_env =
            APICreditCapture::environment(environment, receiver.port(), receiver.path());
        let original = Dispositions::capture();
        let reset = original.take_over();
        let spawned = Utc::now();

        let pid = match spawn_child(executable, arguments, &capture_env, &reset) {
            Ok(pid) => pid,
            Err(err) => {
                original.restore();
                receiver.stop();
                let _ = capture.finish();
                return Err(err);
            }
        };

        CHILD_PID.store(pid, Ordering::SeqCst);
        let pending = PENDING_SIGNAL.swap(0, Ordering::SeqCst);
        if pending != 0 {
            unsafe {
                libc::kill(pid, pending);
            }
        }

        let status = wait_for_child(pid, original.is_default(libc::SIGTSTP), |body| {
            capture.while_idle(body);
        });
        let exited = Utc::now();
        CHILD_PID.store(0, Ordering::SeqCst);
        original.ignore_forwarded();

        receiver.stop();
        let summary = capture.finish();

        if let Some(state) = read_bounded_regular(
            &Path::new(&profile.config_directory).join(".claude.json"),
            64 * 1_048_576,
        ) && let Err(err) = APICreditStore::reconcile(
            &profile.id(),
            home,
            &state,
            spawned,
            exited,
            &summary.sessions,
            Utc::now(),
        ) {
            warn(&format!(
                "Could not compare Claude Code's session total with the credit ledger: {err}"
            ));
        }

        if summary.unsaved > 0 {
            let plural = if summary.unsaved == 1 { "" } else { "s" };
            let detail = summary
                .failure
                .map(|e| format!(": {e}"))
                .unwrap_or_else(|| ".".to_owned());
            warn(&format!(
                "{} usage event{plural} from this run could not be saved to the Console credit ledger{detail} Set the credit again from the Console balance.",
                summary.unsaved
            ));
        }

        original.restore();
        Ok(status)
    }

    /// Runs a supervised child without OTLP capture (for `profile login NAME --console` switch).
    pub fn supervise(
        executable: &str,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
    ) -> Result<i32, APICreditLaunchError> {
        let original = Dispositions::capture();
        let reset = original.take_over();
        let pid = match spawn_child(executable, arguments, environment, &reset) {
            Ok(pid) => pid,
            Err(err) => {
                original.restore();
                return Err(err);
            }
        };
        CHILD_PID.store(pid, Ordering::SeqCst);
        let pending = PENDING_SIGNAL.swap(0, Ordering::SeqCst);
        if pending != 0 {
            unsafe {
                libc::kill(pid, pending);
            }
        }
        let status = wait_for_child(pid, original.is_default(libc::SIGTSTP), |body| body());
        CHILD_PID.store(0, Ordering::SeqCst);
        original.restore();
        Ok(status)
    }
}

fn spawn_child(
    executable: &str,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
    defaults: &[libc::c_int],
) -> Result<libc::pid_t, APICreditLaunchError> {
    let exe_c =
        CString::new(executable).map_err(|_| APICreditLaunchError::LaunchFailed(libc::EINVAL))?;
    let mut argv_c = Vec::with_capacity(arguments.len() + 1);
    argv_c.push(exe_c.clone());
    for arg in arguments {
        argv_c.push(
            CString::new(arg.as_str())
                .map_err(|_| APICreditLaunchError::LaunchFailed(libc::EINVAL))?,
        );
    }
    let mut argv_ptrs: Vec<*mut libc::c_char> = argv_c
        .iter()
        .map(|s| s.as_ptr() as *mut libc::c_char)
        .collect();
    argv_ptrs.push(std::ptr::null_mut());

    let mut envp_c = Vec::with_capacity(environment.len());
    for (k, v) in environment {
        if k.is_empty() || k.contains('=') {
            return Err(APICreditLaunchError::LaunchFailed(libc::EINVAL));
        }
        envp_c.push(
            CString::new(format!("{k}={v}"))
                .map_err(|_| APICreditLaunchError::LaunchFailed(libc::EINVAL))?,
        );
    }
    let mut envp_ptrs: Vec<*mut libc::c_char> = envp_c
        .iter()
        .map(|s| s.as_ptr() as *mut libc::c_char)
        .collect();
    envp_ptrs.push(std::ptr::null_mut());

    let mut attr: libc::posix_spawnattr_t = unsafe { std::mem::zeroed() };
    let init_rc = unsafe { libc::posix_spawnattr_init(&mut attr) };
    if init_rc != 0 {
        return Err(APICreditLaunchError::LaunchFailed(init_rc));
    }

    let mut sigdefault: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut sigmask: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut sigdefault);
        libc::sigemptyset(&mut sigmask);
        for &sig in defaults {
            libc::sigaddset(&mut sigdefault, sig);
        }
        libc::posix_spawnattr_setsigdefault(&mut attr, &sigdefault);
        libc::posix_spawnattr_setsigmask(&mut attr, &sigmask);
        libc::posix_spawnattr_setflags(
            &mut attr,
            (libc::POSIX_SPAWN_SETSIGDEF | libc::POSIX_SPAWN_SETSIGMASK) as libc::c_short,
        );
    }

    let mut pid: libc::pid_t = 0;
    let rc = unsafe {
        libc::posix_spawn(
            &mut pid,
            exe_c.as_ptr(),
            std::ptr::null(),
            &attr,
            argv_ptrs.as_ptr(),
            envp_ptrs.as_ptr(),
        )
    };
    unsafe {
        libc::posix_spawnattr_destroy(&mut attr);
    }
    if rc != 0 {
        return Err(APICreditLaunchError::LaunchFailed(rc));
    }
    Ok(pid)
}

fn wait_for_child<F>(pid: libc::pid_t, job_control: bool, mut while_idle: F) -> i32
where
    F: FnMut(&mut dyn FnMut()),
{
    loop {
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) };
        if waited < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return 1;
        }
        if libc::WIFSTOPPED(status) {
            if !job_control {
                continue;
            }
            let stop_sig = libc::WSTOPSIG(status);
            let mut stopped = false;
            while_idle(&mut || {
                stopped = stop_alongside(pid, stop_sig);
            });
            if stopped {
                unsafe {
                    libc::kill(pid, libc::SIGCONT);
                }
            }
            continue;
        }
        if libc::WIFEXITED(status) {
            return libc::WEXITSTATUS(status);
        }
        if libc::WIFSIGNALED(status) {
            return 128 + libc::WTERMSIG(status);
        }
        return 1;
    }
}

fn stop_alongside(child: libc::pid_t, stop: libc::c_int) -> bool {
    if !is_process_stopped(child) {
        return false;
    }
    if !matches!(stop, libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU) {
        unsafe {
            libc::kill(libc::getpid(), libc::SIGSTOP);
        }
        return true;
    }
    let mut standard: libc::sigaction = unsafe { std::mem::zeroed() };
    let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
    standard.sa_sigaction = libc::SIG_DFL;
    unsafe {
        libc::sigemptyset(&mut standard.sa_mask);
        libc::sigaction(stop, &standard, &mut previous);
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut saved: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, stop);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, &mut saved);
        libc::raise(stop);
        libc::pthread_sigmask(libc::SIG_SETMASK, &saved, std::ptr::null_mut());
        libc::sigaction(stop, &previous, std::ptr::null_mut());
    }
    true
}

#[cfg(target_os = "macos")]
fn is_process_stopped(pid: libc::pid_t) -> bool {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    ret == size && info.pbi_status == 4 // SSTOP
}

#[cfg(target_os = "linux")]
fn is_process_stopped(pid: libc::pid_t) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(after_comm) = stat.rsplit_once(')') else {
        return false;
    };
    matches!(
        after_comm.1.trim_start().as_bytes().first().copied(),
        Some(b'T' | b't')
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn is_process_stopped(_pid: libc::pid_t) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Mutex as StdMutex;

    fn send_http(port: u16, raw: &[u8]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(raw).unwrap();
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp);
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[test]
    fn receiver_enforces_token_origin_chunked_keepalive_and_size_bounds() {
        let received: Arc<StdMutex<Vec<Vec<u8>>>> = Arc::new(StdMutex::new(Vec::new()));
        let recv_cb = Arc::clone(&received);
        let receiver = APICreditReceiver::start_with_limit(256, move |body| {
            recv_cb.lock().unwrap().push(body);
        })
        .unwrap();
        let port = receiver.port();
        let path = receiver.path().to_owned();

        // Wrong path -> 404.
        let r_wrong = send_http(
            port,
            b"POST /wrong/v1/logs HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        assert!(r_wrong.starts_with("HTTP/1.1 404 Not Found"));

        // Browser Origin header -> 404.
        let r_origin = send_http(
            port,
            format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert!(r_origin.starts_with("HTTP/1.1 404 Not Found"));

        // Sec-Fetch-Mode header -> 404.
        let r_sfm = send_http(
            port,
            format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nSec-Fetch-Mode: cors\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert!(r_sfm.starts_with("HTTP/1.1 404 Not Found"));

        // Wrong Content-Type -> 415.
        let r_ct = send_http(
            port,
            format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .as_bytes(),
        );
        assert!(r_ct.starts_with("HTTP/1.1 415 Unsupported Media Type"));

        // Keep-alive: 2 requests over one TCP socket (Content-Length + chunked + Expect: 100-continue).
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req1 = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nExpect: 100-continue\r\nContent-Length: 10\r\n\r\n"
        );
        stream.write_all(req1.as_bytes()).unwrap();
        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 100 Continue"),
            "expected 100 Continue"
        );
        stream.write_all(b"{\"one\": 1}").unwrap();
        let n = stream.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200 OK"));

        // Second request on same keep-alive socket using chunked transfer encoding.
        let req2 = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\n{{\"a\":\r\n5\r\n\"ok\"}}\r\n0\r\n\r\n"
        );
        stream.write_all(req2.as_bytes()).unwrap();
        let mut resp2 = Vec::new();
        let _ = stream.read_to_end(&mut resp2);
        assert!(String::from_utf8_lossy(&resp2).starts_with("HTTP/1.1 200 OK"));

        // Oversized (> 256 bytes max body, <= 64 MiB discard limit) -> 200 OK, body dropped.
        let big = vec![b' '; 400];
        let mut big_req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            big.len()
        )
        .into_bytes();
        big_req.extend_from_slice(&big);
        let r_big = send_http(port, &big_req);
        assert!(r_big.starts_with("HTTP/1.1 200 OK"));

        receiver.stop();
        let got = received.lock().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], b"{\"one\": 1}");
        assert_eq!(got[1], b"{\"a\":\"ok\"}");
    }

    #[test]
    fn api_credit_capture_environment_and_override_detection() {
        let mut base = BTreeMap::new();
        base.insert(
            "OTEL_EXPORTER_OTLP_ENDPOINT".into(),
            "https://old.invalid".into(),
        );
        base.insert("OTEL_METRICS_EXPORTER".into(), "otlp".into());
        base.insert("CLAUDE_CODE_ENABLE_TELEMETRY".into(), "0".into());
        base.insert("KEEP".into(), "1".into());
        let env = APICreditCapture::environment(&base, 43180, "/abc/v1/logs");
        assert_eq!(env.get("KEEP").map(String::as_str), Some("1"));
        assert!(!env.contains_key("OTEL_EXPORTER_OTLP_ENDPOINT"));
        assert!(!env.contains_key("OTEL_METRICS_EXPORTER"));
        assert_eq!(
            env.get("CLAUDE_CODE_ENABLE_TELEMETRY").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("OTEL_LOGS_EXPORTER").map(String::as_str),
            Some("otlp")
        );
        assert_eq!(
            env.get("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
                .map(String::as_str),
            Some("http://127.0.0.1:43180/abc/v1/logs")
        );
        assert_eq!(
            env.get("OTEL_LOGS_EXPORT_INTERVAL").map(String::as_str),
            Some("1000")
        );

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        std::fs::write(
            cfg.join("settings.json"),
            r#"{"env":{"OTEL_LOGS_EXPORTER":"console","OTHER":"1"}}"#,
        )
        .unwrap();
        std::fs::write(
            cwd.join(".claude/settings.local.json"),
            r#"{"env":{"CLAUDE_CODE_ENABLE_TELEMETRY":"0"}}"#,
        )
        .unwrap();
        let overrides = APICreditCapture::overriding_settings(
            cfg.to_str().unwrap(),
            cwd.to_str().unwrap(),
            &[],
        );
        assert_eq!(overrides.len(), 2);
        assert_eq!(overrides[0].key, "OTEL_LOGS_EXPORTER");
        assert_eq!(overrides[1].key, "CLAUDE_CODE_ENABLE_TELEMETRY");
    }
}

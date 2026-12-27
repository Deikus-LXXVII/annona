use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, PoisonError, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::collectors::{claude_observation_is_outdated, default_collector, CollectorFn};
use crate::config::Config;
use crate::error::Error;
use crate::mcp::{compact_overview, compact_route};
use crate::metrics::render_prometheus_metrics;
use crate::assignment::{route_with_assignment, AssignmentFilters};
use crate::pacing::{RouteRequest, IMPORTANCE_LEVELS, PSTACK_ROLES};
use crate::plan::{plan_batch, run_reserve, PlanRequest, MAX_PLAN_BODY_BYTES};
use crate::process::read_keychain_secret;
use crate::secrets::configured_secret;
use crate::reservation::{CONFLICT_KIND, NOT_FOUND_KIND};
use crate::store::Store;
use crate::util::{
    display_or, finite, now_ts, parse_iso_timestamp, round_to, scrub_text, truncate_chars,
};
use crate::VERSION;

pub const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
pub const WILDCARD_HOSTS: [&str; 2] = ["0.0.0.0", "::"];
pub const MAX_POST_BODY_BYTES: usize = 16384;
const MAX_LINE_BYTES: usize = 65536;
const MAX_HEADER_COUNT: usize = 100;
const IDLE_AFTER_SEC: f64 = 900.0;
const CONNECTION_STACK_BYTES: usize = 1024 * 1024;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);
const REJECTION_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const REJECTION_LINGER: Duration = Duration::from_millis(250);
const REJECTION_LINGER_BYTES: u64 = 64 * 1024;
const REJECTION_QUEUE_CAPACITY: usize = 32;
const REJECTED_BODY_LINGER: Duration = Duration::from_millis(500);
const REJECTED_BODY_LINGER_BYTES: u64 = 4 * 1024 * 1024;
pub const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(10);
pub const MAX_CONCURRENT_CONNECTIONS: usize = 64;

pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

pub struct MonotonicClock;

impl Clock for MonotonicClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub enum PollOutcome {
    Overview(Value),
    InProgress(Option<Value>),
    Error(String),
}

impl PollOutcome {
    pub fn into_value(self) -> Value {
        match self {
            Self::Overview(overview) => overview,
            Self::InProgress(overview) => {
                json!({"status": "poll_in_progress", "overview": overview.unwrap_or(Value::Null)})
            }
            Self::Error(message) => json!({"error": message}),
        }
    }
}

pub struct PollLoop {
    config: Config,
    store: Arc<Store>,
    collector: Arc<CollectorFn>,
    interval_sec: u64,
    idle_interval_sec: u64,
    pub poll_lock: Mutex<()>,
    last_poll: Mutex<(Option<f64>, Option<String>)>,
    last_activity_bits: AtomicU64,
    wakeup: (Mutex<bool>, Condvar),
    stopping: AtomicBool,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl PollLoop {
    pub fn new(config: Config, store: Arc<Store>, collector: Arc<CollectorFn>) -> Arc<Self> {
        let interval_sec = config.poll_interval_sec.max(30);
        let idle_interval_sec = config.idle_poll_interval_sec.max(interval_sec);
        Arc::new(Self {
            config,
            store,
            collector,
            interval_sec,
            idle_interval_sec,
            poll_lock: Mutex::new(()),
            last_poll: Mutex::new((None, None)),
            last_activity_bits: AtomicU64::new(now_ts().to_bits()),
            wakeup: (Mutex::new(false), Condvar::new()),
            stopping: AtomicBool::new(false),
            worker: Mutex::new(None),
        })
    }

    pub fn touch_activity(&self) {
        self.last_activity_bits.store(now_ts().to_bits(), Ordering::Relaxed);
    }

    fn next_sleep(&self) -> Duration {
        let last_activity = f64::from_bits(self.last_activity_bits.load(Ordering::Relaxed));
        let seconds = if now_ts() - last_activity > IDLE_AFTER_SEC {
            self.idle_interval_sec
        } else {
            self.interval_sec
        };
        Duration::from_secs(seconds)
    }

    pub fn start(self: &Arc<Self>) {
        let poller = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("annona-poller".to_string())
            .stack_size(CONNECTION_STACK_BYTES)
            .spawn(move || poller.run())
            .ok();
        *self.worker.lock().unwrap_or_else(PoisonError::into_inner) = handle;
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let (flag, condvar) = &self.wakeup;
        *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        condvar.notify_all();
        let handle = self.worker.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    pub fn poll_now(&self, probe_claude: bool) -> PollOutcome {
        self.poll_exclusively(|| self.collect(probe_claude))
    }

    fn poll_exclusively(&self, poll: impl FnOnce() -> PollOutcome) -> PollOutcome {
        let _guard = match self.poll_lock.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                let cached = self.store.load_latest_overview().ok().flatten();
                return PollOutcome::InProgress(cached);
            }
        };
        poll()
    }

    fn collect(&self, probe_claude: bool) -> PollOutcome {
        let attempt = catch_unwind(AssertUnwindSafe(|| {
            (self.collector)(&self.config, &self.store, probe_claude)
        }));
        let (outcome, error) = match attempt {
            Ok(Ok(overview)) => (PollOutcome::Overview(overview), None),
            Ok(Err(error)) => {
                let message = scrub_text(&error.describe());
                (PollOutcome::Error(message.clone()), Some(message))
            }
            Err(_) => {
                let message = scrub_text("RuntimeError: collector panicked");
                (PollOutcome::Error(message.clone()), Some(message))
            }
        };
        *self.last_poll.lock().unwrap_or_else(PoisonError::into_inner) = (Some(now_ts()), error);
        outcome
    }

    pub fn scheduled_poll(&self) -> PollOutcome {
        self.poll_exclusively(|| self.collect_with_recent_claude_quota())
    }

    fn collect_with_recent_claude_quota(&self) -> PollOutcome {
        let cached = self.collect(false);
        let max_age_sec = self.config.claude_refresh_sec;
        let outdated = matches!(&cached, PollOutcome::Overview(overview)
            if claude_observation_is_outdated(overview, max_age_sec, now_ts()));
        if max_age_sec == 0 || !outdated || self.stopping.load(Ordering::SeqCst) {
            return cached;
        }
        let cooldown_sec = max_age_sec.max(self.config.probe_cooldown_sec);
        let Some(claim) = self.store.claim_probe("claude", cooldown_sec).ok().filter(|claim| claim.allowed) else {
            return cached;
        };
        let probed = self.collect(true);
        if matches!(probed, PollOutcome::Error(_)) {
            let _ = self.store.restore_probe("claude", claim.previous_ts, claim.claimed_ts);
        }
        probed
    }

    pub fn status(&self) -> Value {
        let (timestamp, error) = self
            .last_poll
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        json!({"ts": timestamp, "error": error})
    }

    fn run(&self) {
        let (flag, condvar) = &self.wakeup;
        while !self.stopping.load(Ordering::SeqCst) {
            *flag.lock().unwrap_or_else(PoisonError::into_inner) = false;
            self.scheduled_poll();
            let guard = flag.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = condvar.wait_timeout_while(guard, self.next_sleep(), |woken| {
                !*woken && !self.stopping.load(Ordering::SeqCst)
            });
        }
    }
}

pub struct ServerContext {
    pub config: Config,
    pub store: Arc<Store>,
    pub poller: Arc<PollLoop>,
    pub started_at: f64,
    pub auth_token: String,
    valid_hosts: HashSet<String>,
    wildcard_bound: bool,
    request_read_deadline: Duration,
    clock: Arc<dyn Clock>,
    remote_connections: ConnectionPool,
    local_connections: ConnectionPool,
    slot_release_events: Option<Sender<()>>,
}

struct ConnectionPool {
    limit: usize,
    active: AtomicUsize,
}

impl ConnectionPool {
    fn new(limit: usize) -> Self {
        Self { limit, active: AtomicUsize::new(0) }
    }
}

impl ServerContext {
    pub fn new(
        config: Config,
        store: Arc<Store>,
        poller: Arc<PollLoop>,
        started_at: f64,
        auth_token: String,
        allowed_hosts: Option<&[String]>,
    ) -> Self {
        let mut valid_hosts: HashSet<String> = match allowed_hosts {
            Some(hosts) if !hosts.is_empty() => hosts.iter().map(|host| host.to_lowercase()).collect(),
            _ => LOOPBACK_HOSTS.iter().map(|host| (*host).to_string()).collect(),
        };
        let wildcard_bound = WILDCARD_HOSTS.iter().any(|host| valid_hosts.contains(*host));
        valid_hosts.extend(LOOPBACK_HOSTS.iter().map(|host| (*host).to_string()));
        Self {
            config,
            store,
            poller,
            started_at,
            auth_token,
            valid_hosts,
            wildcard_bound,
            request_read_deadline: REQUEST_READ_DEADLINE,
            clock: Arc::new(MonotonicClock),
            remote_connections: ConnectionPool::new(MAX_CONCURRENT_CONNECTIONS),
            local_connections: ConnectionPool::new(MAX_CONCURRENT_CONNECTIONS),
            slot_release_events: None,
        }
    }

    pub fn with_limits(mut self, request_read_deadline: Duration, max_remote_connections: usize) -> Self {
        self.request_read_deadline = request_read_deadline;
        self.remote_connections = ConnectionPool::new(max_remote_connections);
        self
    }

    pub fn with_local_connection_limit(mut self, max_local_connections: usize) -> Self {
        self.local_connections = ConnectionPool::new(max_local_connections);
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_slot_release_events(mut self, events: Sender<()>) -> Self {
        self.slot_release_events = Some(events);
        self
    }

    fn pool_for(&self, trusted_local: bool) -> &ConnectionPool {
        if trusted_local {
            &self.local_connections
        } else {
            &self.remote_connections
        }
    }
}

struct ConnectionSlot {
    context: Arc<ServerContext>,
    trusted_local: bool,
}

impl ConnectionSlot {
    fn acquire(context: &Arc<ServerContext>, trusted_local: bool) -> Option<Self> {
        let pool = context.pool_for(trusted_local);
        let previous = pool.active.fetch_add(1, Ordering::SeqCst);
        if previous >= pool.limit {
            pool.active.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self { context: Arc::clone(context), trusted_local })
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.context.pool_for(self.trusted_local).active.fetch_sub(1, Ordering::SeqCst);
        if let Some(events) = &self.context.slot_release_events {
            let _ = events.send(());
        }
    }
}

struct DeadlineReader<S> {
    stream: S,
    deadline: Instant,
    clock: Arc<dyn Clock>,
}

impl<S: ClientStream> Read for DeadlineReader<S> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let remaining = self.deadline.saturating_duration_since(self.clock.now());
            if remaining.is_zero() {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "request read deadline exceeded"));
            }
            self.stream.set_read_wait(remaining.min(CONNECTION_TIMEOUT));
            match self.stream.read(buffer) {
                Err(error) if is_timeout(&error) => continue,
                outcome => return outcome,
            }
        }
    }
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
}

pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

type Reply<T> = std::result::Result<T, Response>;

fn json_response(status: u16, payload: &Value) -> Response {
    Response {
        status,
        content_type: "application/json; charset=utf-8".to_string(),
        body: serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec()),
    }
}

fn error_response(status: u16, message: &str) -> Response {
    json_response(status, &json!({"error": message}))
}

fn route_error(error: Error) -> Response {
    if error.kind == "ValueError" {
        return error_response(400, &error.message);
    }
    internal_error(error)
}

fn internal_error(error: Error) -> Response {
    error_response(500, &scrub_text(&error.describe()))
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        414 => "URI Too Long",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

pub struct Request<R> {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    reader: R,
    trusted_local: bool,
    body_bytes_read: u64,
}

impl<R> Request<R> {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn unread_body_bytes(&self) -> u64 {
        let declared = self
            .header("content-length")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        declared.saturating_sub(self.body_bytes_read)
    }

    fn query_has(&self, name: &str) -> bool {
        self.query.iter().any(|(key, _)| key == name)
    }

    fn query_value(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.as_str())
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => decoded.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                match hex.and_then(|digits| u8::from_str_radix(digits, 16).ok()) {
                    Some(byte) => {
                        decoded.push(byte);
                        index += 2;
                    }
                    None => decoded.push(b'%'),
                }
            }
            other => decoded.push(other),
        }
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| (percent_decode(name), percent_decode(value)))
        .collect()
}

fn read_limited_line<R: BufRead>(reader: &mut R) -> std::io::Result<Option<String>> {
    let mut buffer = Vec::new();
    let mut limited = reader.take(MAX_LINE_BYTES as u64 + 1);
    let read = limited.read_until(b'\n', &mut buffer)?;
    if read == 0 {
        return Ok(None);
    }
    if buffer.len() > MAX_LINE_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line too long"));
    }
    let line: String = buffer.iter().map(|byte| char::from(*byte)).collect();
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
}

enum ParseFailure {
    Closed,
    Reply(u16, &'static str),
}

fn parse_request<R: BufRead>(mut reader: R) -> std::result::Result<(Request<R>, String), ParseFailure> {
    let request_line = match read_limited_line(&mut reader) {
        Ok(Some(line)) => line,
        Err(error) if is_timeout(&error) => return Err(ParseFailure::Reply(408, "request timed out")),
        Ok(None) | Err(_) => return Err(ParseFailure::Closed),
    };
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    let [method, target, version] = parts.as_slice() else {
        return Err(ParseFailure::Reply(400, "bad request syntax"));
    };
    if !version.starts_with("HTTP/") {
        return Err(ParseFailure::Reply(400, "bad request version"));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let line = match read_limited_line(&mut reader) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) if is_timeout(&error) => return Err(ParseFailure::Reply(408, "request timed out")),
            Err(_) => return Err(ParseFailure::Reply(431, "header line too long")),
        };
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return Err(ParseFailure::Reply(431, "too many headers"));
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let without_fragment = target.split('#').next().unwrap_or("");
    let (path, query) = without_fragment
        .split_once('?')
        .unwrap_or((without_fragment, ""));
    let request = Request {
        method: (*method).to_string(),
        path: path.to_string(),
        query: parse_query(query),
        headers,
        reader,
        trusted_local: false,
        body_bytes_read: 0,
    };
    Ok((request, request_line))
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn check_host<R>(context: &ServerContext, request: &Request<R>) -> Option<Response> {
    if context.wildcard_bound {
        return None;
    }
    let host_header = request.header("host").unwrap_or("").trim().to_lowercase();
    if host_header.is_empty() {
        return Some(error_response(400, "missing Host header"));
    }
    let hostname = match host_header.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or("").to_string(),
        None => host_header.split(':').next().unwrap_or("").to_string(),
    };
    if context.valid_hosts.contains(&hostname) {
        None
    } else {
        Some(error_response(403, "forbidden host"))
    }
}

fn check_auth<R>(context: &ServerContext, request: &Request<R>) -> Option<Response> {
    if request.trusted_local {
        return None;
    }
    if let Some(denied) = check_host(context, request) {
        return Some(denied);
    }
    if context.auth_token.is_empty() {
        return None;
    }
    let supplied = request.header("authorization").unwrap_or("");
    let supplied_bytes: Vec<u8> = supplied.chars().flat_map(|character| {
        let mut buffer = [0u8; 4];
        character.encode_utf8(&mut buffer).as_bytes().to_vec()
    }).collect();
    let expected = format!("Bearer {}", context.auth_token);
    if constant_time_equal(&supplied_bytes, expected.as_bytes()) {
        None
    } else {
        Some(error_response(401, "unauthorized"))
    }
}

fn latest_or_poll(context: &ServerContext) -> Reply<Value> {
    if let Some(cached) = context.store.load_latest_overview().map_err(internal_error)? {
        return Ok(cached);
    }
    match context.poller.poll_now(false) {
        PollOutcome::Overview(overview) | PollOutcome::InProgress(Some(overview)) => Ok(overview),
        PollOutcome::InProgress(None) => Err(error_response(503, "poll_in_progress")),
        PollOutcome::Error(message) => Err(error_response(503, &message)),
    }
}

fn query_flag<R>(request: &Request<R>, key: &str) -> bool {
    request
        .query_value(key)
        .is_some_and(|value| matches!(value.to_lowercase().as_str(), "1" | "true" | "yes"))
}

fn maybe_compact_overview(overview: Value, compact: bool) -> Value {
    if compact && overview.is_object() {
        compact_overview(&overview)
    } else {
        overview
    }
}

fn handle_status<R>(context: &ServerContext, request: &Request<R>) -> Reply<Response> {
    let refresh = query_flag(request, "refresh");
    let compact = query_flag(request, "compact");
    if refresh {
        let fetch_site = request.header("sec-fetch-site").unwrap_or("").trim().to_lowercase();
        let fetch_dest = request.header("sec-fetch-dest").unwrap_or("").trim().to_lowercase();
        let has_origin = request.header("origin").is_some_and(|value| !value.is_empty());
        if has_origin
            || fetch_site == "cross-site"
            || matches!(fetch_dest.as_str(), "image" | "document" | "script" | "iframe")
        {
            return Ok(error_response(403, "browser/cross-origin refresh blocked"));
        }
    }
    let outcome = if refresh {
        context.poller.poll_now(false)
    } else {
        match context.store.load_latest_overview().map_err(internal_error)? {
            Some(cached) => PollOutcome::Overview(cached),
            None => context.poller.poll_now(false),
        }
    };
    Ok(match outcome {
        PollOutcome::Overview(overview) => {
            json_response(200, &maybe_compact_overview(overview, compact))
        }
        PollOutcome::Error(message) => error_response(503, &message),
        PollOutcome::InProgress(Some(Value::Object(mut cached))) => {
            cached.insert("poll_in_progress".to_string(), Value::Bool(true));
            json_response(200, &maybe_compact_overview(Value::Object(cached), compact))
        }
        PollOutcome::InProgress(_) => error_response(503, "poll_in_progress"),
    })
}

fn handle_history<R>(context: &ServerContext, request: &Request<R>) -> Reply<Response> {
    let pool_id = request.query_value("pool_id").unwrap_or("").trim().to_string();
    let raw_hours = request.query_value("hours").unwrap_or("168");
    let Ok(parsed_hours) = raw_hours.trim().parse::<i128>() else {
        return Ok(error_response(400, "hours must be an integer"));
    };
    let hours = parsed_hours.clamp(1, 24 * 35) as i64;
    let points = context
        .store
        .history(&pool_id, hours, 500)
        .map_err(internal_error)?;
    Ok(json_response(
        200,
        &json!({
            "pool_id": if pool_id.is_empty() { Value::Null } else { Value::from(pool_id) },
            "hours": hours,
            "count": points.len(),
            "points": points,
        }),
    ))
}

fn handle_get<R>(context: &ServerContext, request: &Request<R>) -> Reply<Response> {
    if request.path == "/health" {
        let mut payload = Map::new();
        payload.insert("status".to_string(), Value::from("ok"));
        payload.insert("version".to_string(), Value::from(VERSION));
        payload.insert(
            "uptime_sec".to_string(),
            Value::from(round_to(now_ts() - context.started_at, 1)),
        );
        if context.auth_token.is_empty() {
            payload.insert("poller".to_string(), context.poller.status());
        }
        return Ok(json_response(200, &Value::Object(payload)));
    }
    if let Some(denied) = check_auth(context, request) {
        return Ok(denied);
    }
    context.poller.touch_activity();
    match request.path.as_str() {
        "/metrics" => {
            let overview = latest_or_poll(context)?;
            Ok(Response {
                status: 200,
                content_type: "text/plain; version=0.0.4; charset=utf-8".to_string(),
                body: render_prometheus_metrics(&overview).into_bytes(),
            })
        }
        "/api/status" => handle_status(context, request),
        "/api/route" => {
            let task_kind = request.query_value("task_kind").unwrap_or("general").trim().to_lowercase();
            let urgency = request.query_value("urgency").unwrap_or("normal").trim().to_lowercase();
            let role = request.query_value("role").map(|value| value.trim().to_lowercase());
            let importance = request.query_value("importance").map(|value| value.trim().to_lowercase());
            if let Some(role) = role.as_deref().filter(|role| !role.is_empty() && !PSTACK_ROLES.contains(role)) {
                return Ok(error_response(400, &format!("unsupported role: {role}")));
            }
            if let Some(importance) = importance
                .as_deref()
                .filter(|importance| !importance.is_empty() && !IMPORTANCE_LEVELS.contains(importance))
            {
                return Ok(error_response(400, &format!("unsupported importance: {importance}")));
            }
            let require_independent_review = match request.query_value("require_independent_review") {
                None => None,
                Some(value) => match value.trim().to_lowercase().as_str() {
                    "1" | "true" | "yes" => Some(true),
                    "0" | "false" | "no" => Some(false),
                    other => {
                        return Ok(error_response(
                            400,
                            &format!("unsupported require_independent_review: {other}"),
                        ))
                    }
                },
            };
            let available_models: Option<Vec<String>> = request.query_has("available_models").then(|| {
                request
                    .query_value("available_models")
                    .unwrap_or("")
                    .split(',')
                    .map(|model| model.trim().to_string())
                    .filter(|model| !model.is_empty())
                    .collect()
            });
            let compact = query_flag(request, "compact");
            let overview = latest_or_poll(context)?;
            let route = route_with_assignment(
                &context.store,
                &overview,
                &RouteRequest {
                    task_kind: &task_kind,
                    role: role.as_deref().filter(|role| !role.is_empty()),
                    urgency: &urgency,
                    importance: importance.as_deref().filter(|importance| !importance.is_empty()),
                },
                &AssignmentFilters {
                    author_family: request.query_value("author_family"),
                    available_models: available_models.as_deref(),
                    require_independent_review,
                },
            )
            .map_err(route_error)?;
            let payload = if compact { compact_route(&route) } else { route };
            Ok(json_response(200, &payload))
        }
        "/api/history" => handle_history(context, request),
        _ => Ok(error_response(404, "not found")),
    }
}

fn body_limit_for(path: &str) -> usize {
    match path {
        "/api/plan" => MAX_PLAN_BODY_BYTES,
        _ => MAX_POST_BODY_BYTES,
    }
}

fn read_json_body<R: Read>(request: &mut Request<R>) -> std::result::Result<Value, Response> {
    let bad_request = |message: &str| error_response(400, message);
    let raw_length = request.header("content-length").unwrap_or("").to_string();
    if raw_length.is_empty() {
        return Ok(json!({}));
    }
    let length: i64 = raw_length
        .trim()
        .parse()
        .map_err(|_| bad_request("invalid Content-Length"))?;
    if length < 0 || length as usize > body_limit_for(&request.path) {
        return Err(bad_request("request body too large"));
    }
    if length == 0 {
        return Ok(json!({}));
    }
    let mut body = Vec::new();
    let read_outcome = request.reader.by_ref().take(length as u64).read_to_end(&mut body);
    request.body_bytes_read = body.len() as u64;
    read_outcome.map_err(|error| {
        if is_timeout(&error) {
            error_response(408, "request timed out")
        } else {
            bad_request(&error.to_string())
        }
    })?;
    let text = String::from_utf8(body).map_err(|error| bad_request(&error.to_string()))?;
    let data: Value = serde_json::from_str(&text).map_err(|error| bad_request(&error.to_string()))?;
    if data.is_object() {
        Ok(data)
    } else {
        Err(bad_request("JSON body must be an object"))
    }
}

fn handle_probe(context: &ServerContext, body: &Value, compact: bool) -> Reply<Response> {
    let provider = display_or(body.get("provider"), "all").trim().to_lowercase();
    if !matches!(provider.as_str(), "all" | "claude" | "antigravity" | "opencode") {
        return Ok(error_response(400, &format!("unsupported provider: {provider}")));
    }
    let want_claude = matches!(provider.as_str(), "all" | "claude");
    let mut claim = None;
    if want_claude {
        let outcome = context
            .store
            .claim_probe("claude", context.config.probe_cooldown_sec)
            .map_err(internal_error)?;
        if !outcome.allowed {
            if let Some(cached) = context.store.load_latest_overview().map_err(internal_error)? {
                return Ok(json_response(
                    200,
                    &json!({
                        "status": "cooldown",
                        "cooldown_remaining_sec": outcome.wait_sec,
                        "overview": maybe_compact_overview(cached, compact),
                    }),
                ));
            }
            return Ok(match context.poller.poll_now(false) {
                PollOutcome::Overview(overview) => json_response(
                    200,
                    &json!({
                        "status": "cooldown",
                        "cooldown_remaining_sec": outcome.wait_sec,
                        "overview": maybe_compact_overview(overview, compact),
                    }),
                ),
                PollOutcome::InProgress(overview) => json_response(
                    200,
                    &json!({
                        "status": "cooldown",
                        "cooldown_remaining_sec": outcome.wait_sec,
                        "poll_in_progress": true,
                        "overview": overview.map_or(Value::Null, |value| maybe_compact_overview(value, compact)),
                    }),
                ),
                PollOutcome::Error(message) => json_response(
                    503,
                    &json!({
                        "status": "cooldown",
                        "cooldown_remaining_sec": outcome.wait_sec,
                        "error": message,
                    }),
                ),
            });
        }
        claim = Some(outcome);
    }
    let restore = || {
        if let Some(outcome) = claim {
            let _ = context
                .store
                .restore_probe("claude", outcome.previous_ts, outcome.claimed_ts);
        }
    };
    match context.poller.poll_now(want_claude) {
        PollOutcome::InProgress(overview) => {
            restore();
            let compacted = overview.map(|value| maybe_compact_overview(value, compact));
            Ok(json_response(200, &PollOutcome::InProgress(compacted).into_value()))
        }
        PollOutcome::Error(message) => {
            restore();
            Ok(error_response(503, &message))
        }
        PollOutcome::Overview(overview) => Ok(json_response(
            200,
            &json!({"status": "ok", "overview": maybe_compact_overview(overview, compact)}),
        )),
    }
}

fn valid_used_pct(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(number) => number.as_f64().and_then(finite)?,
        _ => return None,
    };
    (0.0..=100.0).contains(&number).then_some(number)
}

fn handle_anchor(context: &ServerContext, body: &Value, compact: bool) -> Reply<Response> {
    let pool_id = display_or(body.get("pool_id"), "").trim().to_string();
    let resets_at = parse_iso_timestamp(body.get("resets_at"));
    let note = truncate_chars(&display_or(body.get("note"), ""), 200);
    let Some(used_pct) = valid_used_pct(body.get("used_pct")).filter(|_| !pool_id.is_empty()) else {
        return Ok(error_response(
            400,
            "pool_id and finite numeric used_pct (0..100) are required",
        ));
    };
    let Some(resets_at) = resets_at.filter(|reset| *reset > now_ts()) else {
        return Ok(error_response(400, "resets_at must be a future ISO timestamp or epoch"));
    };
    let anchor = context
        .store
        .set_anchor(&pool_id, used_pct, resets_at, &note)
        .map_err(internal_error)?;
    Ok(match context.poller.poll_now(false) {
        PollOutcome::Error(message) => {
            json_response(503, &json!({"anchor": anchor, "error": message}))
        }
        PollOutcome::InProgress(overview) => json_response(
            200,
            &json!({
                "status": "poll_in_progress",
                "anchor": anchor,
                "overview": overview.map_or(Value::Null, |value| maybe_compact_overview(value, compact)),
            }),
        ),
        PollOutcome::Overview(overview) => json_response(
            200,
            &json!({
                "status": "ok",
                "anchor": anchor,
                "overview": maybe_compact_overview(overview, compact),
            }),
        ),
    })
}

fn reservation_error(error: Error) -> Response {
    let message = scrub_text(&error.message);
    match error.kind {
        "ValueError" => error_response(400, &message),
        NOT_FOUND_KIND => error_response(404, &message),
        CONFLICT_KIND => error_response(409, &message),
        _ => internal_error(error),
    }
}

fn handle_plan(context: &ServerContext, body: &Value) -> Reply<Response> {
    let request = match PlanRequest::from_value(body) {
        Ok(request) => request,
        Err(error) => return Ok(reservation_error(error)),
    };
    let overview = latest_or_poll(context)?;
    match plan_batch(&context.store, &overview, &request, now_ts()) {
        Ok(plan) => Ok(json_response(200, &plan)),
        Err(error) => Ok(reservation_error(error)),
    }
}

fn handle_reserve(context: &ServerContext, body: &Value) -> Reply<Response> {
    match run_reserve(&context.store, body, now_ts()) {
        Ok(reservation) => Ok(json_response(200, &reservation)),
        Err(error) => Ok(reservation_error(error)),
    }
}

fn handle_post<R: Read>(context: &ServerContext, request: &mut Request<R>) -> Reply<Response> {
    if let Some(denied) = check_auth(context, request) {
        return Ok(denied);
    }
    context.poller.touch_activity();
    if request.header("origin").is_some_and(|value| !value.is_empty()) {
        return Ok(error_response(403, "cross-origin POST blocked"));
    }
    let body = match read_json_body(request) {
        Ok(body) => body,
        Err(response) => return Ok(response),
    };
    let compact = query_flag(request, "compact");
    match request.path.as_str() {
        "/api/probe" => handle_probe(context, &body, compact),
        "/api/anchor" => handle_anchor(context, &body, compact),
        "/api/plan" => handle_plan(context, &body),
        "/api/reserve" => handle_reserve(context, &body),
        _ => Ok(error_response(404, "not found")),
    }
}

pub trait ClientStream: Read + Write + Sized + Send + 'static {
    const TRUSTED_LOCAL: bool;
    fn duplicate(&self) -> std::io::Result<Self>;
    fn apply_timeouts(&self, timeout: Duration);
    fn set_read_wait(&self, wait: Duration);
    fn finish_writing(&self);
    fn peer_label(&self) -> String;
}

impl ClientStream for TcpStream {
    const TRUSTED_LOCAL: bool = false;

    fn duplicate(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn apply_timeouts(&self, timeout: Duration) {
        let _ = self.set_read_timeout(Some(timeout));
        let _ = self.set_write_timeout(Some(timeout));
    }

    fn set_read_wait(&self, wait: Duration) {
        let _ = self.set_read_timeout(Some(wait));
    }

    fn finish_writing(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }

    fn peer_label(&self) -> String {
        self.peer_addr()
            .map_or_else(|_| "-".to_string(), |address| address.ip().to_string())
    }
}

impl ClientStream for UnixStream {
    const TRUSTED_LOCAL: bool = true;

    fn duplicate(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn apply_timeouts(&self, timeout: Duration) {
        let _ = self.set_read_timeout(Some(timeout));
        let _ = self.set_write_timeout(Some(timeout));
    }

    fn set_read_wait(&self, wait: Duration) {
        let _ = self.set_read_timeout(Some(wait));
    }

    fn finish_writing(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }

    fn peer_label(&self) -> String {
        "unix".to_string()
    }
}

fn write_response<W: Write>(stream: &mut W, response: &Response) {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        response.status,
        reason_phrase(response.status),
        response.content_type,
        response.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

fn log_request(peer: &str, request_line: &str, status: u16) {
    let timestamp = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{timestamp} {peer} \"{request_line}\" {status} -");
    let _ = stdout.flush();
}

fn dispatch<S: ClientStream>(
    context: &ServerContext,
    request: &mut Request<BufReader<DeadlineReader<S>>>,
) -> Response {
    let outcome = catch_unwind(AssertUnwindSafe(|| match request.method.as_str() {
        "GET" => handle_get(context, request),
        "POST" => handle_post(context, request),
        _ => Ok(error_response(501, "unsupported method")),
    }));
    match outcome {
        Ok(Ok(response)) | Ok(Err(response)) => response,
        Err(_) => error_response(500, "RuntimeError: handler panicked"),
    }
}

fn discard_unread_body<S: ClientStream>(
    context: &ServerContext,
    request: &mut Request<BufReader<DeadlineReader<S>>>,
) {
    let unread = request.unread_body_bytes();
    if unread == 0 {
        return;
    }
    request.reader.get_mut().deadline = context.clock.now() + REJECTED_BODY_LINGER;
    let _ = std::io::copy(
        &mut request.reader.by_ref().take(unread.min(REJECTED_BODY_LINGER_BYTES)),
        &mut std::io::sink(),
    );
}

pub fn handle_connection<S: ClientStream>(stream: S, context: &ServerContext) {
    stream.apply_timeouts(CONNECTION_TIMEOUT);
    let peer = stream.peer_label();
    let Ok(mut writer) = stream.duplicate() else {
        return;
    };
    let reader = BufReader::new(DeadlineReader {
        stream,
        deadline: context.clock.now() + context.request_read_deadline,
        clock: Arc::clone(&context.clock),
    });
    match parse_request(reader) {
        Ok((mut request, request_line)) => {
            request.trusted_local = S::TRUSTED_LOCAL;
            let response = dispatch(context, &mut request);
            write_response(&mut writer, &response);
            log_request(&peer, &request_line, response.status);
            if request.method == "POST" && response.status == 400 {
                writer.finish_writing();
                discard_unread_body(context, &mut request);
            }
        }
        Err(ParseFailure::Reply(status, message)) => {
            write_response(&mut writer, &error_response(status, message));
        }
        Err(ParseFailure::Closed) => {}
    }
}

pub fn reject_connection<S: ClientStream>(mut stream: S, context: &ServerContext) {
    stream.apply_timeouts(REJECTION_WRITE_TIMEOUT);
    write_response(&mut stream, &error_response(503, "too many connections"));
    stream.finish_writing();
    let mut request_reader = DeadlineReader {
        stream,
        deadline: context.clock.now() + REJECTION_LINGER,
        clock: Arc::clone(&context.clock),
    };
    let _ = std::io::copy(
        &mut request_reader.by_ref().take(REJECTION_LINGER_BYTES),
        &mut std::io::sink(),
    );
}

fn spawn_rejection_worker<S: ClientStream>(context: &Arc<ServerContext>) -> SyncSender<S> {
    let (rejected_streams, pending) = sync_channel::<S>(REJECTION_QUEUE_CAPACITY);
    let worker_context = Arc::clone(context);
    let _ = thread::Builder::new()
        .name("annona-rejection".to_string())
        .stack_size(CONNECTION_STACK_BYTES)
        .spawn(move || {
            for stream in pending {
                reject_connection(stream, &worker_context);
            }
        });
    rejected_streams
}

fn accept_loop<S: ClientStream>(
    connections: impl Iterator<Item = std::io::Result<S>>,
    context: Arc<ServerContext>,
    stop: Arc<AtomicBool>,
) {
    let rejected_streams = spawn_rejection_worker::<S>(&context);
    for incoming in connections {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else {
            continue;
        };
        let Some(slot) = ConnectionSlot::acquire(&context, S::TRUSTED_LOCAL) else {
            let _ = rejected_streams.try_send(stream);
            continue;
        };
        let connection_context = Arc::clone(&context);
        let _ = thread::Builder::new()
            .stack_size(CONNECTION_STACK_BYTES)
            .spawn(move || {
                let _slot = slot;
                handle_connection(stream, &connection_context);
            });
    }
}

pub fn serve(listener: TcpListener, context: Arc<ServerContext>, stop: Arc<AtomicBool>) {
    accept_loop(listener.incoming(), context, stop);
}

pub fn serve_unix(listener: UnixListener, context: Arc<ServerContext>, stop: Arc<AtomicBool>) {
    accept_loop(listener.incoming(), context, stop);
}

pub fn bind_unix_socket(path: &Path) -> std::io::Result<UnixListener> {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if !metadata.file_type().is_socket() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn truthy_env(name: &str) -> bool {
    std::env::var(name)
        .map(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn resolve_auth_token() -> Result<String, String> {
    if let Some(configured) = configured_secret("ANNONA_TOKEN")? {
        return Ok(configured);
    }
    if truthy_env("ANNONA_USE_KEYCHAIN") {
        return Ok(read_keychain_secret("annona-token"));
    }
    Ok(String::new())
}

fn resolve_bind_address(host: &str, port: u16) -> Option<SocketAddr> {
    if host.contains(':') {
        return host
            .parse::<Ipv6Addr>()
            .ok()
            .map(|address| SocketAddr::new(IpAddr::V6(address), port));
    }
    if let Ok(address) = host.parse::<Ipv4Addr>() {
        return Some(SocketAddr::new(IpAddr::V4(address), port));
    }
    (host, port)
        .to_socket_addrs()
        .ok()?
        .find(SocketAddr::is_ipv4)
}

fn wake_address(address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), address.port()),
        IpAddr::V6(ip) if ip.is_unspecified() => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), address.port()),
        _ => address,
    }
}

pub fn parse_hosts(bind_host: &str) -> Vec<String> {
    let hosts: Vec<String> = bind_host
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_string)
        .collect();
    if hosts.is_empty() {
        vec!["127.0.0.1".to_string()]
    } else {
        hosts
    }
}

pub fn run_daemon(config: Config) -> i32 {
    let auth_token = match resolve_auth_token() {
        Ok(token) => token,
        Err(message) => {
            eprintln!("Refusing to start without the configured ANNONA_TOKEN: {message}");
            return 1;
        }
    };
    let allow_unauthenticated_remote = truthy_env("ANNONA_ALLOW_UNAUTH_REMOTE");
    let hosts = parse_hosts(&config.bind_host);
    let remote = hosts.iter().any(|host| !LOOPBACK_HOSTS.contains(&host.as_str()));
    if auth_token.is_empty() && remote && !allow_unauthenticated_remote {
        eprintln!(
            "Refusing to bind non-loopback address without ANNONA_TOKEN. Set ANNONA_TOKEN (or ANNONA_USE_KEYCHAIN=1 on macOS) or pass ANNONA_ALLOW_UNAUTH_REMOTE=1."
        );
        return 1;
    }

    let started_at = now_ts();
    let store = match Store::open(&config.db_path()) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            eprintln!("{}", error.describe());
            return 1;
        }
    };
    let mut listeners = Vec::new();
    for host in &hosts {
        let bound = resolve_bind_address(host, config.bind_port)
            .ok_or_else(|| format!("cannot resolve bind host {host}"))
            .and_then(|address| TcpListener::bind(address).map_err(|error| format!("{host}: {error}")));
        match bound {
            Ok(listener) => listeners.push(listener),
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        }
    }

    let socket_path = config.socket_path();
    let unix_listener = match bind_unix_socket(&socket_path) {
        Ok(listener) => Some(listener),
        Err(error) => {
            eprintln!("unix socket disabled: {error}");
            None
        }
    };

    let poller = PollLoop::new(config.clone(), Arc::clone(&store), default_collector());
    let allowed: Vec<String> = hosts.iter().map(|host| host.to_lowercase()).collect();
    let context = Arc::new(ServerContext::new(
        config.clone(),
        Arc::clone(&store),
        Arc::clone(&poller),
        started_at,
        auth_token,
        Some(&allowed),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let wake_targets: Vec<SocketAddr> = listeners
        .iter()
        .filter_map(|listener| listener.local_addr().ok())
        .map(wake_address)
        .collect();
    let handler_stop = Arc::clone(&stop);
    let wake_socket = unix_listener.as_ref().map(|_| socket_path.clone());
    let _ = ctrlc::set_handler(move || {
        handler_stop.store(true, Ordering::SeqCst);
        for target in &wake_targets {
            let _ = TcpStream::connect_timeout(target, Duration::from_secs(1));
        }
        if let Some(path) = &wake_socket {
            let _ = UnixStream::connect(path);
        }
    });

    poller.start();
    let outcome_refresher = crate::outcomes::OutcomeRefresher::start(config.clone(), Arc::clone(&store));
    let bound_list: Vec<String> = hosts
        .iter()
        .zip(&listeners)
        .map(|(host, listener)| {
            let port = listener.local_addr().map_or(config.bind_port, |address| address.port());
            if host.contains(':') {
                format!("http://[{host}]:{port}")
            } else {
                format!("http://{host}:{port}")
            }
        })
        .collect();
    let socket_note = if unix_listener.is_some() {
        format!(" socket={}", socket_path.display())
    } else {
        String::new()
    };
    println!(
        "annona-daemon listening on {} poll={}s db={}{socket_note}",
        bound_list.join(", "),
        config.poll_interval_sec,
        config.db_path().display()
    );
    let _ = std::io::stdout().flush();

    let socket_bound = unix_listener.is_some();
    let mut workers: Vec<JoinHandle<()>> = listeners
        .into_iter()
        .map(|listener| {
            let worker_context = Arc::clone(&context);
            let worker_stop = Arc::clone(&stop);
            thread::spawn(move || serve(listener, worker_context, worker_stop))
        })
        .collect();
    if let Some(listener) = unix_listener {
        let worker_context = Arc::clone(&context);
        let worker_stop = Arc::clone(&stop);
        workers.push(thread::spawn(move || serve_unix(listener, worker_context, worker_stop)));
    }
    for worker in workers {
        let _ = worker.join();
    }
    if socket_bound {
        let _ = std::fs::remove_file(&socket_path);
    }
    if let Some(refresher) = &outcome_refresher {
        refresher.stop();
    }
    poller.stop();
    0
}


#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use annona::collectors::CollectorFn;
use annona::config::Config;
use annona::daemon::{serve, ClientStream, Clock, PollLoop, ServerContext};
use annona::pacing::{evaluate_pool_pacing, PacingInput};
use annona::store::Store;
use annona::util::now_ts;
use serde_json::{json, Value};

pub fn test_config(directory: &std::path::Path) -> Config {
    let mut config = Config::from_env();
    config.data_dir = directory.to_path_buf();
    config.t3_userdata_dir = directory.join("t3");
    config.fornax_url = String::new();
    config.tabularium_url = String::new();
    config.claude_quota_bin = "annona-test-missing-claude-quota".to_string();
    config.agy_bin = "annona-test-missing-agy".to_string();
    config.opencode_bin = "annona-test-missing-opencode".to_string();
    config
}

pub fn fake_overview(store: &Store, probe_claude: bool) -> Value {
    let now = now_ts();
    let resets_at = now + 48.0 * 3600.0;
    let anchor = store.get_anchor("cursor-grok").unwrap();
    let anchor_field = |key: &str| anchor.as_ref().map(|value| value[key].clone()).unwrap_or(Value::Null);
    let cursor_pacing = evaluate_pool_pacing(&PacingInput {
        used_pct: anchor.as_ref().and_then(|value| value["used_pct"].as_f64()),
        resets_at: anchor.as_ref().and_then(|value| value["resets_at"].as_f64()),
        now_ts: Some(now),
        ..PacingInput::default()
    });
    let claude_pacing = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(40.0),
        resets_at: Some(resets_at),
        five_hour_used_pct: Some(10.0),
        now_ts: Some(now),
        ..PacingInput::default()
    });
    let overview = json!({
        "version": annona::VERSION,
        "ts": now_ts(),
        "target_remaining_pct": 10.0,
        "summary": {
            "total_pools": 2,
            "tracked_pct_pools": if anchor.is_some() { 2 } else { 1 },
            "surge_pools": ["claude"],
            "cooldown_pools": [],
        },
        "pools": [
            {
                "pool_id": "claude",
                "label": "Claude Code",
                "provider": "claude",
                "models": ["claude-opus-5-6"],
                "ok": true,
                "source": if probe_claude { "claude-quota:probe" } else { "claude-quota:status" },
                "confidence": "exact_cli",
                "resets_at": resets_at,
                "five_hour_resets_at": now + 3.0 * 3600.0,
                "spend": {"cost_7d_usd": 120.5, "cost_24h_usd": 20.0},
                "pacing": claude_pacing,
            },
            {
                "pool_id": "cursor-grok",
                "label": "Grok Build / Cursor",
                "provider": "cursor",
                "models": ["grok-4.7"],
                "ok": true,
                "source": if anchor.is_some() { "anchored" } else { "t3-local-cache" },
                "confidence": if anchor.is_some() { "anchored_manual" } else { "tokens_only" },
                "resets_at": anchor_field("resets_at"),
                "five_hour_resets_at": Value::Null,
                "spend": {"cost_7d_usd": 15.0, "cost_24h_usd": 3.0},
                "pacing": cursor_pacing,
            },
        ],
        "colab": {"ok": true, "balance_cu": 1500.0, "active_sessions": 0, "active_jobs": 0},
    });
    store.record_snapshot(&overview).unwrap();
    overview
}

pub fn scenario_pacing(state: &str) -> Value {
    let now = now_ts();
    let hour = 3600.0;
    let input = match state {
        "conserve" => PacingInput {
            used_pct: Some(89.0),
            resets_at: Some(now + 20.0 * hour),
            five_hour_used_pct: Some(20.0),
            ..PacingInput::default()
        },
        "surge" => PacingInput {
            used_pct: Some(37.0),
            resets_at: Some(now + 10.0 * hour),
            five_hour_used_pct: Some(5.0),
            ..PacingInput::default()
        },
        "burn" => PacingInput {
            used_pct: Some(35.0),
            resets_at: Some(now + 84.0 * hour),
            five_hour_used_pct: Some(15.0),
            ..PacingInput::default()
        },
        "standard" => PacingInput {
            used_pct: Some(43.0),
            resets_at: Some(now + 84.0 * hour),
            five_hour_used_pct: Some(10.0),
            ..PacingInput::default()
        },
        "cooldown" => PacingInput {
            used_pct: Some(40.0),
            resets_at: Some(now + 12.0 * hour),
            five_hour_used_pct: Some(95.0),
            five_hour_resets_at: Some(now + 0.4 * hour),
            ..PacingInput::default()
        },
        _ => PacingInput::default(),
    };
    evaluate_pool_pacing(&PacingInput {
        now_ts: Some(now),
        ..input
    })
}

pub fn scenario_collector(states: [&'static str; 4]) -> Arc<CollectorFn> {
    let pool_ids = [
        ("claude", "Claude Code", "claude", "claude-opus-5-6"),
        ("antigravity-3p", "Antigravity · Claude/GPT", "antigravity", "claude-opus-5-5"),
        ("antigravity-gemini", "Antigravity · Gemini", "antigravity", "gemini-4-neon"),
        ("cursor-grok", "Grok Build / Cursor", "cursor", "grok-4.7"),
    ];
    Arc::new(move |_config, store, _probe| {
        let mut pools: Vec<Value> = pool_ids
            .iter()
            .zip(states)
            .map(|((pool_id, label, provider, model), state)| {
                json!({
                    "pool_id": pool_id,
                    "label": label,
                    "provider": provider,
                    "models": [model],
                    "ok": true,
                    "pacing": scenario_pacing(state),
                })
            })
            .collect();
        annona::pacing::apply_cross_provider_offload(&mut pools);
        let overview = json!({
            "version": annona::VERSION,
            "ts": now_ts(),
            "target_remaining_pct": 10.0,
            "summary": {"total_pools": 4, "tracked_pct_pools": 3, "surge_pools": [], "cooldown_pools": []},
            "pools": pools,
        });
        store.record_snapshot(&overview).unwrap();
        Ok(overview)
    })
}

pub fn fake_collector() -> Arc<CollectorFn> {
    Arc::new(|_config, store, probe_claude| Ok(fake_overview(store, probe_claude)))
}

pub struct TestServer {
    pub address: SocketAddr,
    pub context: Arc<ServerContext>,
    pub store: Arc<Store>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

pub fn start_server(
    config: Config,
    collector: Arc<CollectorFn>,
    token: &str,
    allowed_hosts: Option<&[String]>,
) -> TestServer {
    start_server_with_limits(config, collector, token, allowed_hosts, None)
}

pub fn start_server_with_limits(
    config: Config,
    collector: Arc<CollectorFn>,
    token: &str,
    allowed_hosts: Option<&[String]>,
    limits: Option<(Duration, usize)>,
) -> TestServer {
    start_server_with(config, collector, token, allowed_hosts, |context| match limits {
        Some((request_read_deadline, max_connections)) => context.with_limits(request_read_deadline, max_connections),
        None => context,
    })
}

pub fn build_context(
    config: Config,
    collector: Arc<CollectorFn>,
    token: &str,
    allowed_hosts: Option<&[String]>,
) -> (ServerContext, Arc<Store>) {
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let poller = PollLoop::new(config.clone(), Arc::clone(&store), collector);
    let context = ServerContext::new(
        config,
        Arc::clone(&store),
        poller,
        now_ts(),
        token.to_string(),
        allowed_hosts,
    );
    (context, store)
}

pub fn start_server_with(
    config: Config,
    collector: Arc<CollectorFn>,
    token: &str,
    allowed_hosts: Option<&[String]>,
    configure: impl FnOnce(ServerContext) -> ServerContext,
) -> TestServer {
    let (context, store) = build_context(config, collector, token, allowed_hosts);
    let context = Arc::new(configure(context));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let worker_context = Arc::clone(&context);
    let worker_stop = Arc::clone(&stop);
    let worker = std::thread::spawn(move || serve(listener, worker_context, worker_stop));
    TestServer {
        address,
        context,
        store,
        stop,
        worker: Some(worker),
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub struct RawResponse {
    pub status: u16,
    pub body: String,
}

impl RawResponse {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

pub fn send_raw(address: SocketAddr, request: &str) -> RawResponse {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut bytes = Vec::new();
    let _ = stream.read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or(String::new(), |(_, body)| body.to_string());
    RawResponse { status, body }
}

pub fn request(
    address: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> RawResponse {
    let mut text = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
        text.push_str(&format!("Host: {address}\r\n"));
    }
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        text.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    text.push_str("\r\n");
    if let Some(body) = body {
        text.push_str(body);
    }
    send_raw(address, &text)
}

pub struct ManualClock {
    origin: Instant,
    elapsed_nanos: AtomicU64,
}

impl ManualClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { origin: Instant::now(), elapsed_nanos: AtomicU64::new(0) })
    }

    pub fn advance(&self, step: Duration) {
        self.elapsed_nanos.fetch_add(step.as_nanos() as u64, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.origin + Duration::from_nanos(self.elapsed_nanos.load(Ordering::SeqCst))
    }
}

type ReadScript = Box<dyn FnMut(&mut [u8]) -> std::io::Result<usize> + Send>;

pub struct ScriptedStream {
    script: Arc<Mutex<ReadScript>>,
    written: Arc<Mutex<Vec<u8>>>,
}

impl ScriptedStream {
    pub fn new(
        script: impl FnMut(&mut [u8]) -> std::io::Result<usize> + Send + 'static,
    ) -> (Self, Arc<Mutex<Vec<u8>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let stream = Self { script: Arc::new(Mutex::new(Box::new(script))), written: Arc::clone(&written) };
        (stream, written)
    }
}

impl Read for ScriptedStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        (self.script.lock().unwrap())(buffer)
    }
}

impl Write for ScriptedStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.written.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl ClientStream for ScriptedStream {
    const TRUSTED_LOCAL: bool = false;

    fn duplicate(&self) -> std::io::Result<Self> {
        Ok(Self { script: Arc::clone(&self.script), written: Arc::clone(&self.written) })
    }

    fn apply_timeouts(&self, _timeout: Duration) {}

    fn set_read_wait(&self, _wait: Duration) {}

    fn finish_writing(&self) {}

    fn peer_label(&self) -> String {
        "scripted".to_string()
    }
}

pub fn copy_into(buffer: &mut [u8], bytes: &[u8]) -> usize {
    buffer[..bytes.len()].copy_from_slice(bytes);
    bytes.len()
}

pub fn status_line(written: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = written.lock().unwrap();
    String::from_utf8_lossy(&bytes).lines().next().unwrap_or("").to_string()
}

pub fn write_executable_from_child_process(path: &std::path::Path, body: &str) {
    let status = std::process::Command::new("sh")
        .args(["-c", "printf '%s' \"$2\" > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .arg(body)
        .status()
        .unwrap();
    assert!(status.success());
}

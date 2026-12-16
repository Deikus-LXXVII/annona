mod support;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use annona::daemon::{parse_hosts, parse_query, PollOutcome};
use annona::error::Error;
use annona::store::Store;
use serde_json::{json, Value};
use support::{
    fake_collector, fake_overview, request, scenario_collector, send_raw, start_server, start_server_with_limits,
    test_config,
};

const TOKEN: &str = "secret-tok";

fn authorized() -> Vec<(&'static str, &'static str)> {
    vec![("Authorization", "Bearer secret-tok"), ("Content-Type", "application/json")]
}

fn secured_server() -> (tempfile::TempDir, support::TestServer) {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(test_config(directory.path()), fake_collector(), TOKEN, None);
    (directory, server)
}

#[test]
fn health_hides_poller_details_when_token_is_set() {
    let (_directory, server) = secured_server();
    let response = request(server.address, "GET", "/health", &[], None);
    assert_eq!(response.status, 200);
    let body = response.json();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], annona::VERSION);
    assert!(body.get("poller").is_none());
    assert!(body["uptime_sec"].as_f64().unwrap() >= 0.0);
}

#[test]
fn health_shows_poller_when_unauthenticated_loopback() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(test_config(directory.path()), fake_collector(), "", None);
    let body = request(server.address, "GET", "/health", &[], None).json();
    assert!(body.get("poller").is_some());
}

#[test]
fn host_and_bearer_checks_gate_every_api_route() {
    let (_directory, server) = secured_server();
    let no_host = send_raw(server.address, "GET /api/status HTTP/1.1\r\nAuthorization: Bearer secret-tok\r\n\r\n");
    assert_eq!(no_host.status, 400);
    assert_eq!(no_host.json()["error"], "missing Host header");

    let foreign = request(server.address, "GET", "/api/status", &[("Host", "evil.example"), ("Authorization", "Bearer secret-tok")], None);
    assert_eq!(foreign.status, 403);
    let foreign_with_port = request(server.address, "GET", "/api/status", &[("Host", "evil.example:8766"), ("Authorization", "Bearer secret-tok")], None);
    assert_eq!(foreign_with_port.status, 403);
    let ipv6 = request(server.address, "GET", "/api/history", &[("Host", "[::1]:8766"), ("Authorization", "Bearer secret-tok")], None);
    assert_eq!(ipv6.status, 200);
    let localhost = request(server.address, "GET", "/api/history", &[("Host", "LocalHost:1"), ("Authorization", "Bearer secret-tok")], None);
    assert_eq!(localhost.status, 200);

    assert_eq!(request(server.address, "GET", "/api/status", &[], None).status, 401);
    assert_eq!(request(server.address, "GET", "/api/status", &[("Authorization", "Bearer wrong")], None).status, 401);
    assert_eq!(request(server.address, "GET", "/api/status", &[("Authorization", "secret-tok")], None).status, 401);
    assert_eq!(request(server.address, "GET", "/metrics", &[], None).status, 401);
    assert_eq!(request(server.address, "POST", "/api/probe", &[], Some("{}")).status, 401);
    assert_eq!(request(server.address, "GET", "/nope", &authorized(), None).status, 404);
    assert_eq!(request(server.address, "PUT", "/api/status", &authorized(), None).status, 501);
}

#[test]
fn wildcard_bind_accepts_lan_hosts_and_scrubs_collector_errors() {
    let directory = tempfile::tempdir().unwrap();
    let failing = Arc::new(|_: &annona::config::Config, _: &Store, _: bool| -> annona::error::Result<Value> {
        Err(Error::runtime("Bearer sk-ant-api03-verysecretvalue12345"))
    });
    let hosts = vec!["0.0.0.0".to_string()];
    let server = start_server(test_config(directory.path()), failing, "tok", Some(&hosts));
    let response = request(
        server.address,
        "GET",
        "/api/status?refresh=1",
        &[("Host", "192.168.1.20:8766"), ("Authorization", "Bearer tok")],
        None,
    );
    assert_eq!(response.status, 503);
    assert!(!response.body.contains("sk-ant-api03-verysecretvalue12345"));
    assert!(response.body.contains("[REDACTED]"));
    let missing_host = send_raw(server.address, "GET /api/status HTTP/1.1\r\nAuthorization: Bearer tok\r\n\r\n");
    assert_ne!(missing_host.status, 400);
}

#[test]
fn browser_style_refresh_requests_are_blocked() {
    let (_directory, server) = secured_server();
    for extra in [("Origin", "https://evil.example"), ("Sec-Fetch-Dest", "image"), ("Sec-Fetch-Dest", "document"), ("Sec-Fetch-Dest", "script"), ("Sec-Fetch-Dest", "iframe"), ("Sec-Fetch-Site", "cross-site")] {
        let mut headers = authorized();
        headers.push(extra);
        let response = request(server.address, "GET", "/api/status?refresh=1", &headers, None);
        assert_eq!(response.status, 403, "{extra:?}");
    }
    let mut empty_origin = authorized();
    empty_origin.push(("Sec-Fetch-Dest", "empty"));
    assert_eq!(request(server.address, "GET", "/api/status?refresh=1", &empty_origin, None).status, 200);
    let mut cached_with_origin = authorized();
    cached_with_origin.push(("Origin", "https://evil.example"));
    assert_eq!(request(server.address, "GET", "/api/status", &cached_with_origin, None).status, 200);
}

#[test]
fn busy_poller_serves_cached_overview_flagged_in_progress() {
    let (_directory, server) = secured_server();
    fake_overview(&server.store, false);
    let _held = server.context.poller.poll_lock.lock().unwrap();
    let status = request(server.address, "GET", "/api/status?refresh=1", &authorized(), None);
    assert_eq!(status.status, 200);
    let body = status.json();
    assert!(body.get("pools").is_some());
    assert_eq!(body["poll_in_progress"], true);

    let probe = request(server.address, "POST", "/api/probe", &authorized(), Some(r#"{"provider":"claude"}"#));
    assert_eq!(probe.status, 200);
    assert_eq!(probe.json()["status"], "poll_in_progress");
    assert!(server.store.can_probe("claude", 300).unwrap().0);
}

#[test]
fn busy_poller_without_cache_returns_503() {
    let (_directory, server) = secured_server();
    let _held = server.context.poller.poll_lock.lock().unwrap();
    let response = request(server.address, "GET", "/api/status?refresh=1", &authorized(), None);
    assert_eq!(response.status, 503);
    assert_eq!(response.json()["error"], "poll_in_progress");
}

#[test]
fn status_polls_when_cache_is_empty_and_serves_cache_afterwards() {
    let (_directory, server) = secured_server();
    let first = request(server.address, "GET", "/api/status", &authorized(), None);
    assert_eq!(first.status, 200);
    assert_eq!(first.json()["pools"].as_array().unwrap().len(), 2);
    let refreshed = request(server.address, "GET", "/api/status?refresh=true", &authorized(), None);
    assert_eq!(refreshed.status, 200);
    assert!(refreshed.json().get("poll_in_progress").is_none());
}

#[test]
fn metrics_and_route_and_history_endpoints() {
    let (_directory, server) = secured_server();
    let metrics = request(server.address, "GET", "/metrics", &authorized(), None);
    assert_eq!(metrics.status, 200);
    assert!(metrics.body.contains("annona_pool_used_pct{pool=\"claude\",provider=\"claude\"} 40.0"));
    assert!(metrics.body.contains("annona_colab_balance_cu 1500.0"));

    let route = request(server.address, "GET", "/api/route?task_kind=CODE&urgency=normal", &authorized(), None);
    assert_eq!(route.status, 200);
    assert_eq!(route.json()["task_kind"], "code");
    assert_eq!(route.json()["recommended"]["pool_id"], "claude");

    let history = request(server.address, "GET", "/api/history?pool_id=claude&hours=24", &authorized(), None);
    assert_eq!(history.status, 200);
    let body = history.json();
    assert_eq!(body["pool_id"], "claude");
    assert_eq!(body["hours"], 24);
    assert!(body["count"].as_i64().unwrap() >= 1);
    assert_eq!(request(server.address, "GET", "/api/history?hours=abc", &authorized(), None).status, 400);
    let clamped = request(server.address, "GET", "/api/history?hours=99999", &authorized(), None).json();
    assert_eq!(clamped["hours"], 840);
    let floor = request(server.address, "GET", "/api/history?hours=-5", &authorized(), None).json();
    assert_eq!(floor["hours"], 1);
    assert!(floor["pool_id"].is_null());
}

#[test]
fn probe_cooldown_and_validation() {
    let (_directory, server) = secured_server();
    let ok = request(server.address, "POST", "/api/probe", &authorized(), Some(r#"{"provider":"claude"}"#));
    assert_eq!(ok.status, 200);
    assert_eq!(ok.json()["status"], "ok");
    let cooldown = request(server.address, "POST", "/api/probe", &authorized(), Some("{}"));
    assert_eq!(cooldown.status, 200);
    assert_eq!(cooldown.json()["status"], "cooldown");
    assert!(cooldown.json()["cooldown_remaining_sec"].as_i64().unwrap() >= 1);
    let bad = request(server.address, "POST", "/api/probe", &authorized(), Some(r#"{"provider":"grok"}"#));
    assert_eq!(bad.status, 400);
    assert_eq!(bad.json()["error"], "unsupported provider: grok");
    let opencode = request(server.address, "POST", "/api/probe", &authorized(), Some(r#"{"provider":"OpenCode"}"#));
    assert_eq!(opencode.status, 200);
    assert_eq!(opencode.json()["status"], "ok");
}

#[test]
fn post_body_rules() {
    let (_directory, server) = secured_server();
    let mut with_origin = authorized();
    with_origin.push(("Origin", "https://evil.example"));
    assert_eq!(request(server.address, "POST", "/api/probe", &with_origin, Some("{}")).status, 403);
    let oversized = "x".repeat(16385);
    assert_eq!(request(server.address, "POST", "/api/probe", &authorized(), Some(&oversized)).status, 400);
    let at_limit = format!("{{\"note\":\"{}\"}}", "y".repeat(16384 - 11));
    assert_eq!(at_limit.len(), 16384);
    assert_eq!(request(server.address, "POST", "/api/probe", &authorized(), Some(&at_limit)).status, 200);
    assert_eq!(request(server.address, "POST", "/api/probe", &authorized(), Some("[1]")).status, 400);
    assert_eq!(request(server.address, "POST", "/api/probe", &authorized(), Some("{nope")).status, 400);
    let bad_length = send_raw(
        server.address,
        "POST /api/probe HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-tok\r\nContent-Length: abc\r\n\r\n",
    );
    assert_eq!(bad_length.status, 400);
    assert_eq!(bad_length.json()["error"], "invalid Content-Length");
    let negative = send_raw(
        server.address,
        "POST /api/probe HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-tok\r\nContent-Length: -1\r\n\r\n",
    );
    assert_eq!(negative.status, 400);
    assert_eq!(request(server.address, "POST", "/api/unknown", &authorized(), Some("{}")).status, 404);
}

#[test]
fn anchor_endpoint_validates_and_applies() {
    let (_directory, server) = secured_server();
    let future = annona::util::format_utc_timestamp(annona::util::now_ts() + 72.0 * 3600.0);
    let body = json!({"pool_id": "cursor-grok", "used_pct": 25.0, "resets_at": future}).to_string();
    let response = request(server.address, "POST", "/api/anchor", &authorized(), Some(&body));
    assert_eq!(response.status, 200);
    let data = response.json();
    assert_eq!(data["status"], "ok");
    assert_eq!(data["anchor"]["used_pct"], 25.0);
    let grok = data["overview"]["pools"].as_array().unwrap().iter().find(|pool| pool["pool_id"] == "cursor-grok").unwrap();
    assert_eq!(grok["pacing"]["used_pct"], 25.0);

    for invalid in [
        json!({"pool_id": "", "used_pct": 25, "resets_at": future}),
        json!({"pool_id": "x", "used_pct": "25", "resets_at": future}),
        json!({"pool_id": "x", "used_pct": true, "resets_at": future}),
        json!({"pool_id": "x", "used_pct": -1, "resets_at": future}),
        json!({"pool_id": "x", "used_pct": 101, "resets_at": future}),
        json!({"pool_id": "x", "used_pct": 5, "resets_at": "2001-01-01T00:00:00Z"}),
        json!({"pool_id": "x", "used_pct": 5}),
        json!({"pool_id": "x", "used_pct": 5, "resets_at": "garbage"}),
    ] {
        let rejected = request(server.address, "POST", "/api/anchor", &authorized(), Some(&invalid.to_string()));
        assert_eq!(rejected.status, 400, "{invalid}");
    }
}

#[test]
fn poll_loop_reports_status_and_scrubs_failures() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let failing = Arc::new(|_: &annona::config::Config, _: &Store, _: bool| -> annona::error::Result<Value> {
        Err(Error::runtime("ya29.abcdefghijklmnopqrstuv"))
    });
    let poller = annona::daemon::PollLoop::new(config, store, failing);
    match poller.poll_now(false) {
        PollOutcome::Error(message) => assert!(message.contains("[REDACTED]")),
        _ => panic!("expected error outcome"),
    }
    assert!(poller.status()["error"].is_string());
    assert!(poller.status()["ts"].is_number());
}

#[test]
fn poll_loop_start_polls_immediately_and_stops_cleanly() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let poller = annona::daemon::PollLoop::new(config, Arc::clone(&store), fake_collector());
    poller.start();
    for _ in 0..200 {
        if store.load_latest_overview().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(store.load_latest_overview().unwrap().is_some());
    poller.stop();
}

#[test]
fn query_and_host_parsing() {
    let query = parse_query("task_kind=code&urgency=&hours=2%34&flag&name=a+b%20c&bad=%zz");
    assert!(query.contains(&("task_kind".to_string(), "code".to_string())));
    assert!(query.contains(&("hours".to_string(), "24".to_string())));
    assert!(query.contains(&("name".to_string(), "a b c".to_string())));
    assert!(query.contains(&("bad".to_string(), "%zz".to_string())));
    assert!(!query.iter().any(|(name, _)| name == "flag"));
    assert_eq!(parse_hosts(" 127.0.0.1, ::1 ,,"), vec!["127.0.0.1", "::1"]);
    assert_eq!(parse_hosts(""), vec!["127.0.0.1"]);
}

#[test]
fn route_endpoint_accepts_role_and_importance() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(
        test_config(directory.path()),
        scenario_collector(["conserve", "conserve", "surge", "observe"]),
        TOKEN,
        None,
    );
    let critical = request(
        server.address,
        "GET",
        "/api/route?task_kind=code&role=Bug-Fix&importance=CRITICAL",
        &authorized(),
        None,
    );
    assert_eq!(critical.status, 200);
    let body = critical.json();
    assert_eq!(body["role"], "bug-fix");
    assert_eq!(body["pstack_model"], "opus");
    assert_eq!(body["importance"], "critical");
    assert_eq!(body["recommended"]["pool_id"], "claude");
    assert_eq!(body["offload_suppressed"], false);
    let candidate_pools: Vec<&str> = body["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["pool_id"].as_str().unwrap())
        .collect();
    assert_eq!(candidate_pools, ["claude", "antigravity-3p"]);
    let compact = request(server.address, "GET", "/api/route?role=feature&importance=high&compact=1", &authorized(), None).json();
    assert_eq!(compact["recommended"]["pool_id"], "claude");
    assert!(compact.get("offload_suppressed").is_none());
    let reviewer = request(server.address, "GET", "/api/route?role=thermos&importance=critical&compact=1", &authorized(), None).json();
    assert_eq!(reviewer["recommended"]["pool_id"], "claude");
    assert_eq!(reviewer["offload_suppressed"], true);
    let routine = request(server.address, "GET", "/api/route?task_kind=code", &authorized(), None).json();
    assert_eq!(routine["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(routine["offload_suppressed"], false);
    let empty_values = request(server.address, "GET", "/api/route?task_kind=review&role=&importance=", &authorized(), None);
    assert_eq!(empty_values.status, 200);
    assert_eq!(empty_values.json()["role"], "review");
    let unknown_kind = request(server.address, "GET", "/api/route?task_kind=banana", &authorized(), None);
    assert_eq!(unknown_kind.status, 200);
    assert_eq!(unknown_kind.json()["task_kind"], "general");
}

#[test]
fn route_endpoint_rejects_unknown_role_and_importance() {
    let (_directory, server) = secured_server();
    let bad_role = request(server.address, "GET", "/api/route?role=wizard", &authorized(), None);
    assert_eq!(bad_role.status, 400);
    assert!(bad_role.body.contains("unsupported role: wizard"));
    let bad_importance = request(server.address, "GET", "/api/route?importance=urgent", &authorized(), None);
    assert_eq!(bad_importance.status, 400);
    assert!(bad_importance.body.contains("unsupported importance: urgent"));
    let both = request(server.address, "GET", "/api/route?role=feature&importance=low&task_kind=code", &authorized(), None);
    assert_eq!(both.status, 400);
}

fn status_of(raw: &[u8]) -> u16 {
    String::from_utf8_lossy(raw)
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

fn drip_feed(address: SocketAddr, prefix: &str, interval: Duration, patience: Duration) -> (u16, Duration) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(patience)).unwrap();
    stream.write_all(prefix.as_bytes()).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let writer_finished = Arc::clone(&finished);
    let feeder = std::thread::spawn(move || {
        while !writer_finished.load(Ordering::SeqCst) && writer.write_all(b"x").is_ok() {
            std::thread::sleep(interval);
        }
    });
    let started = Instant::now();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let elapsed = started.elapsed();
    finished.store(true, Ordering::SeqCst);
    feeder.join().unwrap();
    (status_of(&raw), elapsed)
}

#[test]
fn header_only_oversized_post_is_rejected_at_once_without_reading_the_body() {
    let (_directory, server) = secured_server();
    for path in ["/api/probe", "/api/plan"] {
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-tok\r\nContent-Length: 4194304\r\n\r\n"
        );
        let mut stream = TcpStream::connect(server.address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(head.as_bytes()).unwrap();
        let started = Instant::now();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        assert_eq!(status_of(&raw), 400, "{path}: {}", String::from_utf8_lossy(&raw));
        assert!(String::from_utf8_lossy(&raw).contains("request body too large"), "{path}");
        assert!(started.elapsed() < Duration::from_secs(1), "{path}: {:?}", started.elapsed());
    }
}

#[test]
fn a_drip_fed_body_is_cut_at_the_request_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server_with_limits(
        test_config(directory.path()),
        fake_collector(),
        TOKEN,
        None,
        Some((Duration::from_millis(800), 64)),
    );
    let prefix = "POST /api/probe HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-tok\r\nContent-Length: 200\r\n\r\n";
    let (status, elapsed) = drip_feed(server.address, prefix, Duration::from_millis(50), Duration::from_secs(10));
    assert_eq!(status, 408);
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[test]
fn a_drip_fed_request_head_is_cut_at_the_request_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server_with_limits(
        test_config(directory.path()),
        fake_collector(),
        TOKEN,
        None,
        Some((Duration::from_millis(800), 64)),
    );
    let prefix = "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ";
    let (status, elapsed) = drip_feed(server.address, prefix, Duration::from_millis(50), Duration::from_secs(10));
    assert_eq!(status, 408);
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[test]
fn connections_beyond_the_handler_cap_get_503_and_slots_return_when_clients_leave() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server_with_limits(
        test_config(directory.path()),
        fake_collector(),
        TOKEN,
        None,
        Some((Duration::from_secs(30), 2)),
    );
    let first = TcpStream::connect(server.address).unwrap();
    let second = TcpStream::connect(server.address).unwrap();
    let mut third = TcpStream::connect(server.address).unwrap();
    third.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut raw = Vec::new();
    let _ = third.read_to_end(&mut raw);
    assert_eq!(status_of(&raw), 503, "{}", String::from_utf8_lossy(&raw));

    drop(first);
    let deadline = Instant::now() + Duration::from_secs(5);
    let recovered = loop {
        let health = request(server.address, "GET", "/health", &[], None);
        if health.status == 200 || Instant::now() > deadline {
            break health.status;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(recovered, 200);
    drop(second);
}

#[test]
fn a_rejected_oversized_post_releases_its_handler_slot_within_a_second() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server_with_limits(
        test_config(directory.path()),
        fake_collector(),
        TOKEN,
        None,
        Some((Duration::from_secs(30), 1)),
    );
    let head = "POST /api/probe HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-tok\r\nContent-Length: 4194304\r\n\r\n";
    let mut stalled = TcpStream::connect(server.address).unwrap();
    stalled.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stalled.write_all(head.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = stalled.read_to_end(&mut raw);
    assert_eq!(status_of(&raw), 400);

    let started = Instant::now();
    let deadline = started + Duration::from_secs(3);
    let status = loop {
        let health = request(server.address, "GET", "/health", &[], None);
        if health.status == 200 || Instant::now() > deadline {
            break health.status;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(status, 200);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    drop(stalled);
}

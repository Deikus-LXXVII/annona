mod support;

use std::os::unix::fs::{symlink, PermissionsExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use annona::daemon::{bind_unix_socket, serve_unix};
use annona::ipc::{encode_query_component, get_json, post_json};
use annona::mcp::{handle_request, McpContext};
use annona::store::Store;
use serde_json::{json, Value};
use support::{fake_collector, scenario_collector, start_server, start_server_with, test_config, TestServer};

struct SocketServer {
    _server: TestServer,
    stop: Arc<AtomicBool>,
    path: std::path::PathBuf,
    worker: Option<JoinHandle<()>>,
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&self.path);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn start_socket_server(directory: &std::path::Path, token: &str) -> SocketServer {
    start_socket_server_with(directory, token, fake_collector())
}

fn start_socket_server_with(
    directory: &std::path::Path,
    token: &str,
    collector: Arc<annona::collectors::CollectorFn>,
) -> SocketServer {
    start_socket_server_configured(directory, token, collector, |context| context)
}

fn start_socket_server_configured(
    directory: &std::path::Path,
    token: &str,
    collector: Arc<annona::collectors::CollectorFn>,
    configure: impl FnOnce(annona::daemon::ServerContext) -> annona::daemon::ServerContext,
) -> SocketServer {
    let config = test_config(directory);
    let path = config.socket_path();
    let server = start_server_with(config, collector, token, None, configure);
    let listener = bind_unix_socket(&path).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let context = Arc::clone(&server.context);
    let worker_stop = Arc::clone(&stop);
    let worker = std::thread::spawn(move || serve_unix(listener, context, worker_stop));
    SocketServer {
        _server: server,
        stop,
        path,
        worker: Some(worker),
    }
}

fn call(context: &McpContext, name: &str, arguments: Value) -> Value {
    let response = handle_request(
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
        context,
    )
    .unwrap();
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn socket_is_private_and_skips_token_and_host_checks() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_socket_server(directory.path(), "secret-token");
    let mode = std::fs::metadata(&server.path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let overview = get_json(&server.path, "/api/status").unwrap().expect("daemon answers");
    assert!(overview["pools"].is_array());
    let route = get_json(&server.path, "/api/route?task_kind=code&urgency=normal")
        .unwrap()
        .unwrap();
    assert_eq!(route["task_kind"], "code");
    assert!(route["swarm_split"].is_object());
}

#[test]
fn the_trusted_socket_keeps_serving_when_remote_clients_fill_the_tcp_handler_cap() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_socket_server_configured(directory.path(), "secret-token", fake_collector(), |context| {
        context.with_limits(std::time::Duration::from_secs(30), 2)
    });
    let address = server._server.address;
    let idle_remote_clients: Vec<std::net::TcpStream> =
        (0..2).map(|_| std::net::TcpStream::connect(address).unwrap()).collect();
    let mut overflow = std::net::TcpStream::connect(address).unwrap();
    overflow.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut overflow, &mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 503"), "{raw}");

    let overview = get_json(&server.path, "/api/status").unwrap().expect("daemon answers");
    assert!(overview["pools"].is_array());
    drop(idle_remote_clients);
}

#[test]
fn the_trusted_socket_has_its_own_handler_cap() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_socket_server_configured(directory.path(), "", fake_collector(), |context| {
        context.with_local_connection_limit(1)
    });
    let idle_local_client = std::os::unix::net::UnixStream::connect(&server.path).unwrap();
    let error = get_json(&server.path, "/api/status").unwrap_err();
    assert!(error.describe().contains("HTTP 503"), "{}", error.describe());
    drop(idle_local_client);
}

#[test]
fn offline_socket_reports_none_and_errors_surface_as_runtime_errors() {
    let directory = tempfile::tempdir().unwrap();
    assert!(get_json(&directory.path().join("missing.sock"), "/api/status").unwrap().is_none());
    let server = start_socket_server(directory.path(), "");
    let error = get_json(&server.path, "/api/unknown").unwrap_err();
    assert!(error.describe().contains("not found"), "{}", error.describe());
}

#[test]
fn bind_replaces_stale_socket_and_refuses_regular_files() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("daemon.sock");
    drop(bind_unix_socket(&path).unwrap());
    assert!(path.exists());
    drop(bind_unix_socket(&path).unwrap());
    let regular = directory.path().join("regular.sock");
    std::fs::write(&regular, "data").unwrap();
    assert!(bind_unix_socket(&regular).is_err());
    assert_eq!(std::fs::read_to_string(&regular).unwrap(), "data");
}

#[test]
fn mcp_prefers_the_daemon_socket_and_falls_back_to_direct_mode() {
    let directory = tempfile::tempdir().unwrap();
    let failing: Arc<annona::collectors::CollectorFn> =
        Arc::new(|_config, _store, _probe| Err(annona::error::Error::runtime("direct collector must not run")));
    let config = test_config(directory.path());
    {
        let _server = start_socket_server(directory.path(), "");
        let context = McpContext::new(config.clone()).with_collector(Arc::clone(&failing));
        let status = call(&context, "annona_status", json!({}));
        assert!(status["pools"].is_array(), "{status}");
        let route = call(&context, "annona_route", json!({"task_kind": "review"}));
        assert_eq!(route["task_kind"], "review");
        let history = call(&context, "annona_history", json!({"hours": 24}));
        assert_eq!(history["hours"], 24);
        let probe = call(&context, "annona_probe", json!({"provider": "antigravity"}));
        assert_eq!(probe["status"], "ok");
        assert!(probe["overview"]["pools"].is_array());
        let anchor = call(
            &context,
            "annona_anchor",
            json!({
                "pool_id": "claude",
                "used_pct": 42.0,
                "resets_at": "2099-01-01T00:00:00Z",
                "note": "via socket",
            }),
        );
        assert_eq!(anchor["anchor"]["pool_id"], "claude");
        assert!(anchor["overview"]["pools"].is_array());
    }
    let direct = McpContext::new(config).with_collector(fake_collector());
    let status = call(&direct, "annona_status", json!({}));
    assert!(status["pools"].is_array(), "{status}");
}

#[test]
fn ipc_rejects_symlink_and_group_accessible_sockets() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_socket_server(directory.path(), "");
    let link_path = directory.path().join("link.sock");
    symlink(&server.path, &link_path).unwrap();
    assert!(get_json(&link_path, "/api/status").unwrap().is_none());

    std::fs::set_permissions(&server.path, std::fs::Permissions::from_mode(0o660)).unwrap();
    assert!(get_json(&server.path, "/api/status").unwrap().is_none());

    std::fs::set_permissions(&server.path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(get_json(&server.path, "/api/status").unwrap().is_some());
}

#[test]
fn probe_cooldown_without_snapshot_propagates_collector_error() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let path = config.socket_path();
    let failing: Arc<annona::collectors::CollectorFn> =
        Arc::new(|_config, _store, _probe| Err(annona::error::Error::runtime("collector down")));
    let server = start_server(config.clone(), failing, "", None);
    let claim = server.context.store.claim_probe("claude", 600).unwrap();
    assert!(claim.allowed);
    let listener = bind_unix_socket(&path).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let context = Arc::clone(&server.context);
    let worker_stop = Arc::clone(&stop);
    let worker = std::thread::spawn(move || serve_unix(listener, context, worker_stop));
    let _guard = SocketServer {
        _server: server,
        stop,
        path: path.clone(),
        worker: Some(worker),
    };
    let mcp_context = McpContext::new(config);
    let response = handle_request(
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "annona_probe", "arguments": {"provider": "claude"}}}),
        &mcp_context,
    )
    .unwrap();
    assert_eq!(response["result"]["isError"], true);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("collector down"), "{text}");
}

#[test]
fn query_components_are_percent_encoded() {
    assert_eq!(encode_query_component("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
    assert_eq!(encode_query_component("antigravity-3p_1.0~x"), "antigravity-3p_1.0~x");
}

#[test]
fn mcp_forwards_role_and_importance_over_the_daemon_socket() {
    let directory = tempfile::tempdir().unwrap();
    let failing: Arc<annona::collectors::CollectorFn> =
        Arc::new(|_config, _store, _probe| Err(annona::error::Error::runtime("direct collector must not run")));
    let _server = start_socket_server_with(
        directory.path(),
        "",
        scenario_collector(["conserve", "conserve", "surge", "observe"]),
    );
    let context = McpContext::new(test_config(directory.path())).with_collector(failing);
    let critical = call(&context, "annona_route", json!({"task_kind": "code", "role": "perf-issue", "importance": "critical"}));
    assert_eq!(critical["role"], "perf-issue");
    assert_eq!(critical["importance"], "critical");
    assert_eq!(critical["recommended"]["pool_id"], "claude");
    assert!(critical.get("offload_suppressed").is_none());
    let reviewer = call(&context, "annona_route", json!({"role": "thermos", "importance": "critical"}));
    assert_eq!(reviewer["recommended"]["pool_id"], "claude");
    assert_eq!(reviewer["offload_suppressed"], true);
    let routine = call(&context, "annona_route", json!({"task_kind": "code"}));
    assert_eq!(routine["recommended"]["pool_id"], "antigravity-gemini");
    let verbose = call(&context, "annona_route", json!({"role": "thermos", "verbose": true}));
    assert_eq!(verbose["pstack_skill"], "thermos");
}

#[test]
fn mcp_forwards_assignment_filters_over_the_daemon_socket() {
    let directory = tempfile::tempdir().unwrap();
    let failing: Arc<annona::collectors::CollectorFn> =
        Arc::new(|_config, _store, _probe| Err(annona::error::Error::runtime("direct collector must not run")));
    let server = start_socket_server_with(
        directory.path(),
        "",
        scenario_collector(["surge", "surge", "surge", "surge"]),
    );
    let context = McpContext::new(test_config(directory.path())).with_collector(failing);

    let unrestricted = call(&context, "annona_route", json!({"role": "review"}));
    assert_eq!(unrestricted["assignment"]["target"]["pool_id"], "cursor-grok");

    let authored = call(&context, "annona_route", json!({"role": "review", "author_family": "grok-4.7"}));
    assert_ne!(authored["assignment"]["target"]["pool_id"], "cursor-grok");
    let route_id = authored["assignment"]["route_id"].as_str().unwrap();
    let stored = server._server.store.load_route_decision(route_id).unwrap().unwrap();
    assert_eq!(stored["author_family"], "grok");

    let narrowed = call(
        &context,
        "annona_route",
        json!({"role": "review", "available_models": ["gemini-4-neon"]}),
    );
    assert_eq!(narrowed["assignment"]["target"]["model"], "gemini-4-neon");

    let independent = call(
        &context,
        "annona_route",
        json!({"role": "feature", "author_family": "claude", "require_independent_review": true}),
    );
    assert_eq!(independent["assignment"]["decision"], "dispatch");
    assert_ne!(independent["assignment"]["target"]["pool_id"], "claude");
    assert_ne!(independent["assignment"]["target"]["pool_id"], "antigravity-3p");
    let implicit = call(&context, "annona_route", json!({"role": "feature", "author_family": "claude"}));
    assert_eq!(implicit["assignment"]["target"]["pool_id"], "claude");
}

#[test]
fn mcp_plan_and_reserve_go_through_the_daemon_socket_and_share_one_ledger() {
    let directory = tempfile::tempdir().unwrap();
    let failing: Arc<annona::collectors::CollectorFn> =
        Arc::new(|_config, _store, _probe| Err(annona::error::Error::runtime("direct collector must not run")));
    let config = test_config(directory.path());
    let _server = start_socket_server_with(directory.path(), "", scenario_collector(["surge", "surge", "surge", "surge"]));
    let context = McpContext::new(config.clone()).with_collector(failing);
    let planned = call(
        &context,
        "annona_plan",
        json!({"tasks": [{"key": "a", "role": "research", "importance": "high"}], "available_models": ["gemini-4-neon"]}),
    );
    assert_eq!(planned["plan"][0]["decision"], "start_now");
    let id = planned["plan"][0]["assignment"]["route_id"].as_str().unwrap().to_string();
    let confirmed = call(&context, "annona_reserve", json!({"action": "confirm", "assignment_id": id}));
    assert_eq!(confirmed["state"], "active");
    let direct = Store::open(&config.db_path()).unwrap();
    assert_eq!(direct.find_reservation(&id).unwrap().unwrap().state.code(), "active");
}

#[test]
fn oversized_plan_body_over_the_socket_is_an_error_not_a_silent_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_socket_server_with(directory.path(), "", scenario_collector(["surge", "surge", "surge", "surge"]));
    let oversized = json!({"tasks": [{"key": "a"}], "available_models": vec!["x".repeat(100); 5000]});
    let error = post_json(&server.path, "/api/plan", &oversized).unwrap_err();
    assert!(error.message.contains("too large") && error.message.contains("400"), "{}", error.message);

    let fits = json!({"tasks": [{"key": "a", "role": "research"}], "available_models": ["gemini-4-neon"]});
    assert!(post_json(&server.path, "/api/plan", &fits).unwrap().is_some());
}

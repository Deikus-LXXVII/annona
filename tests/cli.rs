mod support;

use std::os::unix::process::CommandExt;
use std::process::{Command, Output};

use serde_json::Value;

fn run(arg0: Option<&str>, arguments: &[&str], data_dir: &std::path::Path) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_annona"));
    if let Some(name) = arg0 {
        command.arg0(name);
    }
    command
        .args(arguments)
        .env("ANNONA_DATA_DIR", data_dir)
        .env("ANNONA_T3_USERDATA", data_dir.join("t3"))
        .env("ANNONA_FORNAX_URL", "")
        .env("ANNONA_CLAUDE_QUOTA_BIN", "annona-test-missing")
        .env("ANNONA_AGY_BIN", "annona-test-missing")
        .env("ANNONA_OPENCODE_BIN", "annona-test-missing")
        .env("ANNONA_SECRETS_FILE", "/nonexistent/annona-secrets.env")
        .env_remove("ANNONA_TOKEN")
        .env_remove("ANNONA_HOST")
        .env_remove("ANNONA_ALLOW_UNAUTH_REMOTE")
        .output()
        .unwrap()
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!("invalid JSON ({error}): {}", String::from_utf8_lossy(&output.stdout))
    })
}

#[test]
fn version_flag_prints_package_version() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(None, &["--version"], directory.path());
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), format!("annona {}", annona::VERSION));
}

#[test]
fn usage_errors_exit_with_code_two() {
    let directory = tempfile::tempdir().unwrap();
    for arguments in [
        vec![],
        vec!["bogus"],
        vec!["route", "--task-kind", "sleep"],
        vec!["route", "--urgency"],
        vec!["route", "--role", "wizard"],
        vec!["route", "--importance", "urgent"],
        vec!["route", "--role"],
        vec!["history", "--hours", "many"],
        vec!["anchor"],
        vec!["anchor", "pool"],
        vec!["status", "--nope"],
        vec!["probe", "--provider", "grok"],
    ] {
        let output = run(None, &arguments, directory.path());
        assert_eq!(output.status.code(), Some(2), "{arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
    }
}

#[test]
fn status_route_history_roundtrip_with_missing_clis() {
    let directory = tempfile::tempdir().unwrap();
    let status = run(None, &["status", "--refresh"], directory.path());
    assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
    let overview = stdout_json(&status);
    assert_eq!(overview["summary"]["total_pools"], 4);
    assert_eq!(overview["version"], annona::VERSION);

    let route = run(None, &["route", "--task-kind", "code"], directory.path());
    assert!(route.status.success());
    assert_eq!(stdout_json(&route)["task_kind"], "code");

    let prometheus = run(None, &["status", "--prometheus"], directory.path());
    let text = String::from_utf8_lossy(&prometheus.stdout);
    assert!(text.contains("annona_pool_mode_priority"));

    let history = run(None, &["history", "--pool-id", "claude", "--hours", "24"], directory.path());
    let points = stdout_json(&history);
    assert_eq!(points["pool_id"], "claude");
    assert!(points["count"].as_i64().unwrap() >= 1);
    let abbreviated = run(None, &["route", "--task-k", "review", "--ref"], directory.path());
    assert!(abbreviated.status.success());
    assert_eq!(stdout_json(&abbreviated)["task_kind"], "review");
}

#[test]
fn anchor_validates_and_persists() {
    let directory = tempfile::tempdir().unwrap();
    let past = run(None, &["anchor", "cursor-grok", "--used", "10", "--resets-at", "2001-01-01T00:00:00Z"], directory.path());
    assert_eq!(past.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&past.stderr).contains("future ISO-8601"));
    let too_high = run(None, &["anchor", "cursor-grok", "--used", "101", "--resets-at", "2099-01-01T00:00:00Z"], directory.path());
    assert_eq!(too_high.status.code(), Some(1));
    let nan = run(None, &["anchor", "cursor-grok", "--used", "nan", "--resets-at", "2099-01-01T00:00:00Z"], directory.path());
    assert_eq!(nan.status.code(), Some(1));
    let good = run(None, &["anchor", "cursor-grok", "--used=40", "--resets-at", "2099-01-01T00:00:00Z", "--note", "n"], directory.path());
    assert!(good.status.success(), "{}", String::from_utf8_lossy(&good.stderr));
    let body = stdout_json(&good);
    assert_eq!(body["anchor"]["used_pct"], 40.0);
    assert_eq!(body["anchor"]["note"], "n");
    assert_eq!(body["summary"]["tracked_pct_pools"], 1);
}

#[test]
fn probe_honours_cooldown_and_force() {
    let directory = tempfile::tempdir().unwrap();
    let first = run(None, &["probe", "--provider", "claude"], directory.path());
    assert_eq!(stdout_json(&first)["status"], "ok");
    let second = run(None, &["probe", "--provider", "claude"], directory.path());
    assert_eq!(stdout_json(&second)["status"], "cooldown");
    let forced = run(None, &["probe", "--provider", "claude", "--force"], directory.path());
    assert_eq!(stdout_json(&forced)["status"], "ok");
}

#[test]
fn doctor_reports_binaries_and_summary() {
    let directory = tempfile::tempdir().unwrap();
    let output = run(None, &["doctor"], directory.path());
    assert!(output.status.success());
    let report = stdout_json(&output);
    assert_eq!(report["version"], annona::VERSION);
    assert_eq!(report["bins"]["claude_quota"]["found"], false);
    assert_eq!(report["t3_summary_exists"], false);
    assert_eq!(report["summary"]["total_pools"], 4);
}

#[test]
fn setup_mcp_prints_client_configs() {
    let directory = tempfile::tempdir().unwrap();
    let generic = stdout_json(&run(None, &["setup-mcp", "--client", "generic"], directory.path()));
    assert!(generic["mcpServers"]["annona"]["command"].is_string());
    let codex = run(None, &["setup-mcp", "--client", "codex"], directory.path());
    let text = String::from_utf8_lossy(&codex.stdout);
    assert!(text.starts_with("[mcp_servers.annona]\ncommand = \""));
    assert!(text.contains("args = "));
    let codex_json = stdout_json(&run(None, &["setup-mcp", "--client", "codex", "--json"], directory.path()));
    assert!(codex_json["mcpServers"]["annona"]["args"].is_array());
}

#[test]
fn daemon_refuses_remote_bind_without_token() {
    let directory = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_annona"));
    command
        .arg0("annona-daemon")
        .env("ANNONA_DATA_DIR", directory.path())
        .env("ANNONA_HOST", "0.0.0.0")
        .env("ANNONA_PORT", "0")
        .env_remove("ANNONA_TOKEN")
        .env_remove("ANNONA_USE_KEYCHAIN")
        .env("ANNONA_SECRETS_FILE", directory.path().join("absent.env"))
        .env_remove("ANNONA_ALLOW_UNAUTH_REMOTE");
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Refusing to bind non-loopback address without ANNONA_TOKEN"));
}

#[test]
fn serve_subcommand_answers_health_and_stops_on_sigterm() {
    use std::io::{BufRead, BufReader, Read, Write};
    let directory = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_annona"))
        .args(["serve", "--host", "127.0.0.1", "--port", "0"])
        .env("ANNONA_DATA_DIR", directory.path())
        .env("ANNONA_T3_USERDATA", directory.path().join("t3"))
        .env("ANNONA_FORNAX_URL", "")
        .env("ANNONA_CLAUDE_QUOTA_BIN", "annona-test-missing")
        .env("ANNONA_AGY_BIN", "annona-test-missing")
        .env("ANNONA_OPENCODE_BIN", "annona-test-missing")
        .env("ANNONA_SECRETS_FILE", directory.path().join("absent.env"))
        .env_remove("ANNONA_TOKEN")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut banner = String::new();
    reader.read_line(&mut banner).unwrap();
    let announced = banner
        .strip_prefix("annona-daemon listening on http://127.0.0.1:")
        .unwrap_or_else(|| panic!("{banner}"));
    let port: u16 = announced.split_whitespace().next().unwrap().parse().unwrap();
    assert_ne!(port, 0, "{banner}");

    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(stream, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("\"status\":\"ok\""));

    let killed = Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap();
    assert!(killed.success());
    assert!(child.wait().unwrap().success());
}

#[test]
fn route_accepts_role_and_importance_flags() {
    let directory = tempfile::tempdir().unwrap();
    let route = run(None, &["route", "--role", "bug-fix", "--importance", "critical", "--refresh"], directory.path());
    assert!(route.status.success(), "{}", String::from_utf8_lossy(&route.stderr));
    let body = stdout_json(&route);
    assert_eq!(body["role"], "bug-fix");
    assert_eq!(body["task_kind"], "code");
    assert_eq!(body["pstack_model"], "opus");
    assert_eq!(body["importance"], "critical");
    assert_eq!(body["quality_priority"], true);
    assert!(body["routing_guidance"].is_string());
    let defaulted = run(None, &["route", "--task-kind", "architecture"], directory.path());
    let defaulted = stdout_json(&defaulted);
    assert_eq!(defaulted["role"], "strongest-judgment");
    assert_eq!(defaulted["importance"], "critical");
    let rejected = run(None, &["route", "--role", "wizard"], directory.path());
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--role"));
}

fn seed_surging_snapshot(data_dir: &std::path::Path) {
    let config = support::test_config(data_dir);
    let store = annona::store::Store::open(&config.db_path()).unwrap();
    let collector = support::scenario_collector(["surge", "surge", "surge", "surge"]);
    collector(&config, &store, false).unwrap();
}

fn route_assignment(data_dir: &std::path::Path, extra: &[&str]) -> Value {
    let mut arguments = vec!["route"];
    arguments.extend_from_slice(extra);
    let output = run(None, &arguments, data_dir);
    assert!(output.status.success(), "{extra:?}: {}", String::from_utf8_lossy(&output.stderr));
    stdout_json(&output)["assignment"].clone()
}

#[test]
fn route_prints_assignment_and_applies_independence_flags() {
    let directory = tempfile::tempdir().unwrap();
    seed_surging_snapshot(directory.path());

    let unrestricted = route_assignment(directory.path(), &["--role", "feature"]);
    assert!(unrestricted["route_id"].as_str().unwrap().starts_with("rt_"));
    assert_eq!(unrestricted["decision"], "dispatch");
    assert_eq!(unrestricted["target"]["pool_id"], "claude");

    let reviewed = route_assignment(directory.path(), &["--role", "review", "--author-family", "claude"]);
    assert_eq!(reviewed["decision"], "dispatch");
    assert!(matches!(reviewed["target"]["pool_id"].as_str(), Some("cursor-grok" | "antigravity-gemini")));

    let narrowed = route_assignment(
        directory.path(),
        &[
            "--role",
            "review",
            "--author-family",
            "claude",
            "--available-models",
            "gemini-4-neon, claude-sonnet-5-6",
            "--require-independent-review",
            "true",
        ],
    );
    assert_eq!(narrowed["decision"], "dispatch");
    assert_eq!(narrowed["target"]["pool_id"], "antigravity-gemini");
    assert_eq!(narrowed["target"]["model"], "gemini-4-neon");

    let enforced = route_assignment(
        directory.path(),
        &["--role", "feature", "--author-family", "claude", "--require-independent-review", "true"],
    );
    assert_eq!(enforced["decision"], "dispatch");
    assert_ne!(enforced["target"]["pool_id"], "claude");
    assert_ne!(enforced["target"]["pool_id"], "antigravity-3p");

    let opted_out = route_assignment(
        directory.path(),
        &["--role", "review", "--author-family", "claude", "--require-independent-review", "false", "--available-models", "claude-sonnet-5-6"],
    );
    assert_eq!(opted_out["target"]["pool_id"], "claude");

    let rejected = run(None, &["route", "--require-independent-review", "maybe"], directory.path());
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--require-independent-review"));
}

#[test]
fn route_rejects_unknown_author_family() {
    let directory = tempfile::tempdir().unwrap();
    seed_surging_snapshot(directory.path());
    let output = run(None, &["route", "--role", "review", "--author-family", "claud"], directory.path());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("author_family") && stderr.contains("claud"), "{stderr}");
    assert!(output.stdout.is_empty());
}

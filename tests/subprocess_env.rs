mod support;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use annona::collectors::{collect_claude, collect_fornax_companion};
use annona::httpclient::{origin_of, resolve_location};
use annona::process::{run_command, CommandResult};
use support::{test_config, write_executable_from_child_process};

fn write_script(path: &Path, body: &str) {
    write_executable_from_child_process(path, &format!("#!/bin/sh\n{body}\n"));
}

fn serve_once(listener: TcpListener, response: String, seen: Arc<Mutex<Vec<String>>>) {
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            seen.lock().unwrap().push(String::from_utf8_lossy(&buffer[..read]).into_owned());
            let _ = stream.write_all(response.as_bytes());
            let _ = TcpStream::shutdown(&stream, std::net::Shutdown::Both);
        }
    });
}

#[test]
fn collectors_strip_secrets_decode_lossily_and_drop_cross_origin_auth() {
    let directory = tempfile::tempdir().unwrap();
    std::env::set_var("ANNONA_SECRETS_FILE", directory.path().join("absent.env"));
    std::env::set_var("ANNONA_TOKEN", "leak-annona");
    std::env::set_var("FORNAX_TOKEN", "fornax-secret");
    std::env::set_var("TABULARIUM_TOKEN", "leak-tabularium");
    std::env::set_var("T3_MEMORY_TOKEN", "leak-memory");

    let quota_script = directory.path().join("claude-quota");
    write_script(
        &quota_script,
        r#"if [ -n "${ANNONA_TOKEN}${FORNAX_TOKEN}${TABULARIUM_TOKEN}${T3_MEMORY_TOKEN}" ]; then echo leaked >&2; exit 3; fi
printf '{"seven_day":{"used_percentage":12.5,"resets_at":"2099-01-01T00:00:00Z","source":"fake"},"five_hour":{"used_percentage":3,"resets_at":"2099-01-01T00:00:00Z"}}'"#,
    );
    let mut config = test_config(directory.path());
    config.claude_quota_bin = quota_script.to_string_lossy().into_owned();
    let pool = collect_claude(&config, false);
    assert_eq!(pool["ok"], true, "{pool}");
    assert_eq!(pool["used_pct"], 12.5);
    assert_eq!(pool["source"], "claude-quota:fake");
    assert_eq!(pool["confidence"], "exact_cli");
    assert_eq!(pool["weekly_reset_elapsed"], false);

    let broken_script = directory.path().join("broken-quota");
    write_script(&broken_script, r"printf '\377bad token Bearer abcdefghijklmnop' >&2; exit 1");
    config.claude_quota_bin = broken_script.to_string_lossy().into_owned();
    let broken = collect_claude(&config, false);
    assert_eq!(broken["ok"], false);
    let error = broken["error"].as_str().unwrap();
    assert!(error.contains('\u{fffd}'), "{error}");
    assert!(error.contains("[REDACTED]"));
    assert!(!error.contains("abcdefghijklmnop"));

    let expired_script = directory.path().join("expired-quota");
    write_script(
        &expired_script,
        r#"printf '{"seven_day":{"used_percentage":99,"resets_at":"2001-01-01T00:00:00Z"},"five_hour":{"used_percentage":95,"reset_elapsed":true}}'"#,
    );
    config.claude_quota_bin = expired_script.to_string_lossy().into_owned();
    let expired = collect_claude(&config, false);
    assert_eq!(expired["used_pct"], 0.0);
    assert!(expired["resets_at"].is_null());
    assert_eq!(expired["weekly_reset_elapsed"], true);
    assert_eq!(expired["five_hour_used_pct"], 0.0);

    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_seen = Arc::new(Mutex::new(Vec::new()));
    let target_port = target.local_addr().unwrap().port();
    serve_once(
        target,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"usage\":{\"balance_cu\":321.5,\"usage_rate_cu_per_hour\":1.25},\"active_sessions_count\":2,\"active_jobs_count\":1}".to_string(),
        Arc::clone(&target_seen),
    );
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_seen = Arc::new(Mutex::new(Vec::new()));
    let origin_port = origin.local_addr().unwrap().port();
    serve_once(
        origin,
        format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/api/overview\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        Arc::clone(&origin_seen),
    );
    config.fornax_url = format!("http://127.0.0.1:{origin_port}/");
    let companion = collect_fornax_companion(&config).expect("companion data");
    assert_eq!(companion["balance_cu"], 321.5);
    assert_eq!(companion["active_sessions"], 2);
    assert_eq!(companion["active_jobs"], 1);
    assert_eq!(companion["usage_rate_cu_per_hour"], 1.25);

    let first_request = origin_seen.lock().unwrap()[0].to_lowercase();
    assert!(first_request.contains("authorization: bearer fornax-secret"), "{first_request}");
    let redirected_request = target_seen.lock().unwrap()[0].to_lowercase();
    assert!(!redirected_request.contains("authorization"), "{redirected_request}");
    assert!(redirected_request.contains("accept: application/json"));

    check_same_origin_redirect_keeps_authorization();

    std::env::remove_var("FORNAX_TOKEN");
    config.fornax_url = "http://127.0.0.1:1".to_string();
    assert!(collect_fornax_companion(&config).is_none());
    config.fornax_url = String::new();
    assert!(collect_fornax_companion(&config).is_none());
}

fn check_same_origin_redirect_keeps_authorization() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_for_thread = Arc::clone(&seen);
    std::thread::spawn(move || {
        for index in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            seen_for_thread.lock().unwrap().push(String::from_utf8_lossy(&buffer[..read]).into_owned());
            let response = if index == 0 {
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /moved\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"usage\":{\"balance_cu\":1}}".to_string()
            };
            let _ = stream.write_all(response.as_bytes());
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let mut config = test_config(directory.path());
    config.fornax_url = format!("http://127.0.0.1:{port}");
    let companion = collect_fornax_companion(&config).expect("companion data");
    assert_eq!(companion["balance_cu"], 1.0);
    let requests = seen.lock().unwrap();
    assert!(requests[1].starts_with("GET /moved"));
    assert!(requests[1].to_lowercase().contains("authorization: bearer fornax-secret"));
}

#[test]
fn commands_time_out_and_report_missing_binaries() {
    let started = std::time::Instant::now();
    let outcome = run_command(&["sleep".to_string(), "5".to_string()], Duration::from_millis(200));
    assert!(matches!(outcome, CommandResult::TimedOut));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(matches!(run_command(&["annona-test-missing-binary".to_string()], Duration::from_secs(1)), CommandResult::NotFound));
    match run_command(&["sh".to_string(), "-c".to_string(), "echo out; echo err >&2; exit 4".to_string()], Duration::from_secs(5)) {
        CommandResult::Finished { code, stdout, stderr } => {
            assert_eq!(code, 4);
            assert_eq!(stdout.trim(), "out");
            assert_eq!(stderr.trim(), "err");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn url_helpers_resolve_and_compare_origins() {
    assert_eq!(resolve_location("http://a.example:80/x/y?q=1", "/z").unwrap(), "http://a.example:80/z");
    assert_eq!(resolve_location("http://a.example/x/y", "z").unwrap(), "http://a.example/x/z");
    assert_eq!(resolve_location("http://a.example/x/y", "//b.example/p").unwrap(), "http://b.example/p");
    assert_eq!(resolve_location("http://a.example/x/y", "https://b.example/p").unwrap(), "https://b.example/p");
    let first = origin_of("HTTP://User:pw@Example.COM:8080/path").unwrap();
    assert_eq!(first.host, "example.com");
    assert_eq!(first.port, Some(8080));
    assert_eq!(first.scheme, "http");
    assert_ne!(origin_of("http://a.example/"), origin_of("http://a.example:80/"));
    assert_eq!(origin_of("http://[::1]:9/").unwrap().host, "::1");
    assert!(origin_of("not a url").is_none());
}

#[test]
fn failed_claude_probe_falls_back_to_the_last_observation() {
    let directory = tempfile::tempdir().unwrap();
    let quota_script = directory.path().join("claude-quota");
    let status_answer = r#"printf '{"seven_day":{"used_percentage":54,"resets_at":"2099-01-01T00:00:00Z","observed_at":1000},"last_used_at":2000}'"#;
    write_script(&quota_script, &format!("if [ \"$1\" = probe ]; then echo 'login expired' >&2; exit 1; fi\n{status_answer}"));
    let mut config = test_config(directory.path());
    config.claude_quota_bin = quota_script.to_string_lossy().into_owned();
    let pool = collect_claude(&config, true);
    assert_eq!(pool["ok"], true, "{pool}");
    assert_eq!(pool["used_pct"], 54.0);
    assert_eq!(pool["observed_at"], 1000.0);
    assert_eq!(pool["unobserved_use_at"], 2000.0);
    assert_eq!(pool["error"], "live probe failed: login expired");
    let compact = annona::mcp::compact_overview(&serde_json::json!({"pools": [pool]}));
    assert_eq!(compact["pools"][0]["error"], "live probe failed: login expired");
    assert!(collect_claude(&config, false)["error"].is_null());

    write_script(&quota_script, "echo \"$1 broken\" >&2; exit 1");
    let unavailable = collect_claude(&config, true);
    assert_eq!(unavailable["ok"], false);
    assert_eq!(unavailable["error"].as_str().unwrap().trim(), "live probe failed: probe broken; status broken");
}

#[test]
fn claude_use_counts_as_unobserved_only_after_the_observation_and_the_last_window() {
    let directory = tempfile::tempdir().unwrap();
    let quota_script = directory.path().join("claude-quota");
    let mut config = test_config(directory.path());
    config.claude_quota_bin = quota_script.to_string_lossy().into_owned();
    for (observed_at, window_end, used_at, expected) in [
        ("1000", "2000", "3000", Some(3000.0)),
        ("1000", "2000", "1500", None),
        ("1000", "4102444800", "1500", Some(1500.0)),
        ("1000", "4102444800", "900", None),
        ("null", "null", "1500", Some(1500.0)),
        ("1000", "2000", "null", None),
    ] {
        let answer = format!(
            r#"{{"seven_day":{{"used_percentage":54,"observed_at":{observed_at}}},"five_hour":{{"resets_at":{window_end}}},"last_used_at":{used_at}}}"#
        );
        write_script(&quota_script, &format!("printf '%s' '{answer}'"));
        let pool = collect_claude(&config, false);
        assert_eq!(pool["ok"], true, "{pool}");
        assert_eq!(pool["unobserved_use_at"].as_f64(), expected, "{answer}");
    }
}

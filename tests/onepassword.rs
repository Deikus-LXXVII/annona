use annona::secrets::configured_secret;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

fn write_fake_op(directory: &Path) -> PathBuf {
    let program = directory.join("fake-op");
    let calls = directory.join("calls.log");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$3\" in\n  op://vault/good/credential) printf 'resolved-secret' ;;\n  *) echo 'missing item' >&2; exit 1 ;;\nesac\n",
        calls.display()
    );
    std::fs::write(&program, body).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    program
}

fn recorded_calls(directory: &Path) -> Vec<String> {
    std::fs::read_to_string(directory.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn references_in_the_secrets_file_are_read_once_through_the_op_command() {
    let directory = tempfile::tempdir().unwrap();
    let secrets_file = directory.path().join("secrets.env");
    let program = write_fake_op(directory.path());
    std::fs::write(
        &secrets_file,
        format!(
            "ANNONA_OP_BIN={}\nGOOD_SECRET=op://vault/good/credential\nBROKEN_SECRET=op://vault/absent/credential\nPLAIN_SECRET=written-in-clear\n",
            program.display()
        ),
    )
    .unwrap();
    std::env::set_var("ANNONA_SECRETS_FILE", &secrets_file);
    std::env::remove_var("ANNONA_OP_BIN");
    std::env::set_var("DIRECT_SECRET", "from-environment");
    std::env::set_var("REFERENCE_SECRET", "op://vault/good/credential");

    assert_eq!(configured_secret("GOOD_SECRET"), Ok(Some("resolved-secret".to_string())));
    assert_eq!(configured_secret("REFERENCE_SECRET"), Ok(Some("resolved-secret".to_string())));
    assert!(configured_secret("BROKEN_SECRET").is_err());
    assert!(configured_secret("BROKEN_SECRET").is_err());
    assert!(configured_secret("PLAIN_SECRET").is_err());
    assert_eq!(configured_secret("DIRECT_SECRET"), Ok(Some("from-environment".to_string())));
    assert_eq!(configured_secret("UNSET_SECRET"), Ok(None));
    std::env::set_var("ANNONA_SECRETS_FILE", directory.path());
    assert!(configured_secret("UNSET_SECRET").is_err());
    std::env::set_var("ANNONA_SECRETS_FILE", &secrets_file);
    assert_eq!(
        recorded_calls(directory.path()),
        ["read --no-newline op://vault/good/credential", "read --no-newline op://vault/absent/credential"]
    );

    std::env::remove_var("FORNAX_TOKEN");
    std::env::set_var("ANNONA_DATA_DIR", directory.path());
    std::fs::write(
        &secrets_file,
        format!("ANNONA_OP_BIN={}\nFORNAX_TOKEN=op://vault/good/credential\n", program.display()),
    )
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut config = annona::config::Config::from_env();
    config.fornax_url = format!("http://{}", listener.local_addr().unwrap());
    let request = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut buffer = [0u8; 4096];
        let length = stream.read(&mut buffer).unwrap();
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
        String::from_utf8_lossy(&buffer[..length]).into_owned()
    });
    annona::collectors::collect_fornax_companion(&config);
    assert!(request.join().unwrap().contains("Bearer resolved-secret"));
}

#[test]
fn servers_refuse_to_start_on_loopback_when_the_configured_token_cannot_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let program = write_fake_op(directory.path());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_annona"))
        .arg0("annona-daemon")
        .env("ANNONA_DATA_DIR", directory.path())
        .env("ANNONA_HOST", "127.0.0.1")
        .env("ANNONA_PORT", "0")
        .env("ANNONA_OP_BIN", &program)
        .env("ANNONA_SECRETS_FILE", directory.path().join("absent.env"))
        .env("ANNONA_TOKEN", "op://vault/absent/credential")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(message.contains("Refusing to start without the configured ANNONA_TOKEN"), "{message}");
}

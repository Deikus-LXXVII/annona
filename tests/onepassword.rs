use annona::secrets::configured_secret;
use std::os::unix::fs::PermissionsExt;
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

    assert_eq!(configured_secret("GOOD_SECRET").as_deref(), Some("resolved-secret"));
    assert_eq!(configured_secret("REFERENCE_SECRET").as_deref(), Some("resolved-secret"));
    assert_eq!(configured_secret("BROKEN_SECRET").as_deref(), Some(""));
    assert_eq!(configured_secret("BROKEN_SECRET").as_deref(), Some(""));
    assert_eq!(configured_secret("PLAIN_SECRET").as_deref(), Some(""));
    assert_eq!(configured_secret("DIRECT_SECRET").as_deref(), Some("from-environment"));
    assert_eq!(configured_secret("UNSET_SECRET"), None);
    assert_eq!(
        recorded_calls(directory.path()),
        ["read --no-newline op://vault/good/credential", "read --no-newline op://vault/absent/credential"]
    );
}

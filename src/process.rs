use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::util::{which, STRIPPED_SUBPROCESS_ENV_KEYS};

#[derive(Debug)]
pub enum CommandResult {
    Finished {
        code: i32,
        stdout: String,
        stderr: String,
    },
    NotFound,
    TimedOut,
    Failed(String),
}

fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut stream) = pipe {
            let _ = stream.read_to_end(&mut buffer);
        }
        buffer
    })
}

fn collect_output(reader: JoinHandle<Vec<u8>>) -> String {
    let bytes = reader.join().unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn run_command(argv: &[String], timeout: Duration) -> CommandResult {
    let Some((program, arguments)) = argv.split_first() else {
        return CommandResult::Failed("empty command".to_string());
    };
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in STRIPPED_SUBPROCESS_ENV_KEYS {
        command.env_remove(key);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return CommandResult::NotFound,
        Err(error) => return CommandResult::Failed(error.to_string()),
    };
    let stdout_reader = spawn_reader(child.stdout.take());
    let stderr_reader = spawn_reader(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CommandResult::TimedOut;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return CommandResult::Failed(error.to_string()),
        }
    };
    let code = status
        .code()
        .or_else(|| status.signal().map(|signal| -signal))
        .unwrap_or(-1);
    CommandResult::Finished {
        code,
        stdout: collect_output(stdout_reader),
        stderr: collect_output(stderr_reader),
    }
}

pub fn read_keychain_secret(service: &str) -> String {
    if !cfg!(target_os = "macos") || which("security").is_none() {
        return String::new();
    }
    let argv = vec![
        "security".to_string(),
        "find-generic-password".to_string(),
        "-s".to_string(),
        service.to_string(),
        "-w".to_string(),
    ];
    match run_command(&argv, Duration::from_secs(3)) {
        CommandResult::Finished { code: 0, stdout, .. } => stdout.trim().to_string(),
        _ => String::new(),
    }
}

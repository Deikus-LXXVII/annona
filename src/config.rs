use std::path::PathBuf;

use crate::util::{expand_user, home_dir, which};

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub t3_userdata_dir: PathBuf,
    pub claude_quota_bin: String,
    pub agy_bin: String,
    pub opencode_bin: String,
    pub grok_bin: String,
    pub fornax_url: String,
    pub tabularium_url: String,
    pub bind_host: String,
    pub bind_port: u16,
    pub poll_interval_sec: u64,
    pub idle_poll_interval_sec: u64,
    pub probe_cooldown_sec: u64,
    pub claude_refresh_sec: u64,
    pub target_remaining_pct: f64,
}

fn env_trimmed(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_parsed<T: std::str::FromStr>(name: &str, default: T) -> T {
    env_trimmed(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

pub fn resolve_bin(env_var: &str, name: &str) -> String {
    if let Some(configured) = env_trimmed(env_var) {
        return configured;
    }
    if let Some(found) = which(name) {
        return found.to_string_lossy().into_owned();
    }
    let candidates = [
        home_dir().join(".local/bin").join(name),
        PathBuf::from("/opt/homebrew/bin").join(name),
        PathBuf::from("/usr/local/bin").join(name),
    ];
    candidates
        .iter()
        .find(|candidate| candidate.is_file())
        .map_or_else(|| name.to_string(), |found| found.to_string_lossy().into_owned())
}

fn default_data_dir() -> PathBuf {
    if let Some(configured) = env_trimmed("ANNONA_DATA_DIR") {
        return expand_user(&configured);
    }
    let base = env_trimmed("XDG_DATA_HOME")
        .map(|value| expand_user(&value))
        .unwrap_or_else(|| home_dir().join(".local/share"));
    base.join("annona")
}

impl Config {
    pub fn from_env() -> Self {
        let t3_userdata_dir = env_trimmed("ANNONA_T3_USERDATA")
            .map(|value| expand_user(&value))
            .unwrap_or_else(|| home_dir().join(".t3/userdata"));
        Self {
            data_dir: default_data_dir(),
            t3_userdata_dir,
            claude_quota_bin: resolve_bin("ANNONA_CLAUDE_QUOTA_BIN", "claude-quota"),
            agy_bin: resolve_bin("ANNONA_AGY_BIN", "agy"),
            opencode_bin: resolve_bin("ANNONA_OPENCODE_BIN", "opencode"),
            grok_bin: resolve_bin("ANNONA_GROK_BIN", "grok"),
            fornax_url: std::env::var("ANNONA_FORNAX_URL")
                .map(|value| value.trim().to_string())
                .unwrap_or_else(|_| "http://127.0.0.1:8765".to_string()),
            tabularium_url: env_trimmed("ANNONA_TABULARIUM_URL").unwrap_or_default(),
            bind_host: env_trimmed("ANNONA_HOST").unwrap_or_else(|| "127.0.0.1".to_string()),
            bind_port: env_parsed("ANNONA_PORT", 8766),
            poll_interval_sec: env_parsed("ANNONA_POLL_SEC", 300),
            idle_poll_interval_sec: env_parsed("ANNONA_IDLE_POLL_SEC", 600),
            probe_cooldown_sec: env_parsed("ANNONA_PROBE_COOLDOWN_SEC", 300),
            claude_refresh_sec: env_parsed("ANNONA_CLAUDE_REFRESH_SEC", 900),
            target_remaining_pct: env_parsed("ANNONA_TARGET_REMAINING_PCT", 10.0),
        }
    }

    pub fn socket_path(&self) -> PathBuf {
        self.data_dir.join("daemon.sock")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("state.sqlite")
    }
}

"""Configuration, defaults, and binary discovery for Annona."""

import os
import shutil
from dataclasses import dataclass, field
from pathlib import Path

HOME = Path.home()
DEFAULT_DATA_DIR = Path(os.environ.get("XDG_DATA_HOME", HOME / ".local/share")) / "annona"
DATA_DIR = Path(os.environ.get("ANNONA_DATA_DIR") or DEFAULT_DATA_DIR).expanduser()
DEFAULT_HOST = os.environ.get("ANNONA_HOST", "127.0.0.1").strip()
DEFAULT_PORT = int(os.environ.get("ANNONA_PORT", "8766"))
DEFAULT_POLL_SEC = int(os.environ.get("ANNONA_POLL_SEC", "300"))
DEFAULT_IDLE_POLL_SEC = int(os.environ.get("ANNONA_IDLE_POLL_SEC", "600"))
DEFAULT_PROBE_COOLDOWN_SEC = int(os.environ.get("ANNONA_PROBE_COOLDOWN_SEC", "300"))
DEFAULT_TARGET_REMAINING_PCT = float(os.environ.get("ANNONA_TARGET_REMAINING_PCT", "10.0"))
DEFAULT_T3_USERDATA = Path(os.environ.get("ANNONA_T3_USERDATA") or (HOME / ".t3/userdata")).expanduser()
DEFAULT_FORNAX_URL = os.environ.get("ANNONA_FORNAX_URL", "http://127.0.0.1:8765").strip()
KEYCHAIN_SERVICE = os.environ.get("ANNONA_KEYCHAIN_SERVICE", "annona-token")


def resolve_bin(env_var: str, name: str) -> str:
    env_val = os.environ.get(env_var, "").strip()
    if env_val:
        return env_val
    found = shutil.which(name)
    if found:
        return found
    for candidate in (
        str(HOME / ".local/bin" / name),
        f"/opt/homebrew/bin/{name}",
        f"/usr/local/bin/{name}",
    ):
        if os.path.isfile(candidate):
            return candidate
    return name


@dataclass(frozen=True)
class AnnonaConfig:
    data_dir: Path = field(default_factory=lambda: DATA_DIR)
    t3_userdata_dir: Path = field(default_factory=lambda: DEFAULT_T3_USERDATA)
    claude_quota_bin: str = field(default_factory=lambda: resolve_bin("ANNONA_CLAUDE_QUOTA_BIN", "claude-quota"))
    agy_bin: str = field(default_factory=lambda: resolve_bin("ANNONA_AGY_BIN", "agy"))
    opencode_bin: str = field(default_factory=lambda: resolve_bin("ANNONA_OPENCODE_BIN", "opencode"))
    grok_bin: str = field(default_factory=lambda: resolve_bin("ANNONA_GROK_BIN", "grok"))
    fornax_url: str = field(default_factory=lambda: DEFAULT_FORNAX_URL)
    bind_host: str = field(default_factory=lambda: DEFAULT_HOST)
    bind_port: int = field(default_factory=lambda: DEFAULT_PORT)
    poll_interval_sec: int = field(default_factory=lambda: DEFAULT_POLL_SEC)
    idle_poll_interval_sec: int = field(default_factory=lambda: DEFAULT_IDLE_POLL_SEC)
    probe_cooldown_sec: int = field(default_factory=lambda: DEFAULT_PROBE_COOLDOWN_SEC)
    target_remaining_pct: float = field(default_factory=lambda: DEFAULT_TARGET_REMAINING_PCT)

    @property
    def db_path(self) -> Path:
        return self.data_dir / "state.sqlite"

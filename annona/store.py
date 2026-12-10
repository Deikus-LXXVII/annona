"""SQLite state store for quota snapshots, manual calibration anchors, and probe cooldowns."""

import json
import os
import sqlite3
import threading
import time
from pathlib import Path

RETENTION_SECONDS = 35 * 24 * 3600


class AnnonaStore:
    def __init__(self, db_path: Path):
        self.db_path = db_path
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        try:
            os.chmod(self.db_path.parent, 0o700)
        except OSError:
            pass
        self._lock = threading.RLock()
        self._con = sqlite3.connect(db_path, timeout=30, check_same_thread=False, isolation_level=None)
        self._con.execute("pragma journal_mode=WAL")
        self._con.execute("pragma synchronous=NORMAL")
        self._init_schema()
        try:
            os.chmod(self.db_path, 0o600)
        except OSError:
            pass

    def _init_schema(self) -> None:
        with self._lock:
            self._con.executescript(
                """
                create table if not exists pool_snapshots(
                    id integer primary key autoincrement,
                    ts real not null,
                    pool_id text not null,
                    provider text not null,
                    used_pct real,
                    remaining_pct real,
                    five_hour_used_pct real,
                    resets_at real,
                    five_hour_resets_at real,
                    mode text not null,
                    gap_pct real,
                    source text not null,
                    cost_7d_usd real,
                    meta_json text
                );
                create index if not exists idx_pool_snap_id_ts on pool_snapshots(pool_id, ts desc);
                create index if not exists idx_pool_snap_ts on pool_snapshots(ts desc);

                create table if not exists anchors(
                    pool_id text primary key,
                    used_pct real not null,
                    resets_at real not null,
                    anchored_at real not null,
                    note text
                );

                create table if not exists probe_log(
                    provider text primary key,
                    last_probe_ts real not null
                );

                create table if not exists latest_state(
                    key text primary key,
                    ts real not null,
                    payload_json text not null
                );
                """
            )

    def close(self) -> None:
        with self._lock:
            self._con.close()

    def record_snapshot(self, overview: dict) -> None:
        ts = float(overview.get("ts") or time.time())
        pools = overview.get("pools") or []
        cutoff = ts - RETENTION_SECONDS
        payload_json = json.dumps(overview, ensure_ascii=False, allow_nan=False)
        with self._lock:
            self._con.execute("begin immediate")
            try:
                for pool in pools:
                    pacing = pool.get("pacing") or {}
                    spend = pool.get("spend") or {}
                    self._con.execute(
                        """insert into pool_snapshots(
                               ts, pool_id, provider, used_pct, remaining_pct, five_hour_used_pct,
                               resets_at, five_hour_resets_at, mode, gap_pct, source, cost_7d_usd, meta_json
                           ) values(?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                        (
                            ts,
                            pool["pool_id"],
                            pool["provider"],
                            pacing.get("used_pct"),
                            pacing.get("remaining_pct"),
                            pacing.get("five_hour_used_pct"),
                            pool.get("resets_at"),
                            pool.get("five_hour_resets_at"),
                            pacing.get("mode") or "OBSERVE_ONLY",
                            pacing.get("gap_pct"),
                            pool.get("source") or "unknown",
                            spend.get("cost_7d_usd"),
                            json.dumps({"models": pool.get("models") or []}, ensure_ascii=False, allow_nan=False),
                        ),
                    )
                self._con.execute(
                    "insert or replace into latest_state(key, ts, payload_json) values('overview', ?, ?)",
                    (ts, payload_json),
                )
                self._con.execute("delete from pool_snapshots where ts < ?", (cutoff,))
                self._con.execute("commit")
            except Exception:
                self._con.execute("rollback")
                raise

    def load_latest_overview(self) -> dict | None:
        with self._lock:
            row = self._con.execute("select payload_json from latest_state where key='overview'").fetchone()
        if not row:
            return None
        try:
            data = json.loads(row[0])
            return data if isinstance(data, dict) else None
        except json.JSONDecodeError:
            return None

    def set_anchor(
        self,
        pool_id: str,
        used_pct: float,
        resets_at: float,
        note: str = "",
    ) -> dict:
        now = time.time()
        with self._lock:
            self._con.execute("begin immediate")
            try:
                self._con.execute(
                    """insert or replace into anchors(pool_id, used_pct, resets_at, anchored_at, note)
                       values(?,?,?,?,?)""",
                    (pool_id, float(used_pct), float(resets_at), now, note),
                )
                self._con.execute("commit")
            except Exception:
                self._con.execute("rollback")
                raise
        return self.get_anchor(pool_id)

    def get_anchor(self, pool_id: str) -> dict | None:
        with self._lock:
            row = self._con.execute(
                "select pool_id, used_pct, resets_at, anchored_at, note from anchors where pool_id=?",
                (pool_id,),
            ).fetchone()
        if not row:
            return None
        return {
            "pool_id": row[0],
            "used_pct": row[1],
            "resets_at": row[2],
            "anchored_at": row[3],
            "note": row[4] or "",
        }

    def list_anchors(self) -> dict[str, dict]:
        with self._lock:
            rows = self._con.execute(
                "select pool_id, used_pct, resets_at, anchored_at, note from anchors"
            ).fetchall()
        return {
            r[0]: {
                "pool_id": r[0],
                "used_pct": r[1],
                "resets_at": r[2],
                "anchored_at": r[3],
                "note": r[4] or "",
            }
            for r in rows
        }

    def claim_probe(self, provider: str, cooldown_sec: int) -> tuple[bool, int, float | None, float | None]:
        """Atomically check probe cooldown and claim the probe slot across threads and processes."""
        now = time.time()
        with self._lock:
            self._con.execute("begin immediate")
            try:
                row = self._con.execute(
                    "select last_probe_ts from probe_log where provider=?",
                    (provider,),
                ).fetchone()
                prev_ts = float(row[0]) if row else None
                if prev_ts is not None:
                    elapsed = now - prev_ts
                    if elapsed < cooldown_sec:
                        self._con.execute("commit")
                        return False, max(1, int(round(cooldown_sec - elapsed))), prev_ts, None
                self._con.execute(
                    "insert or replace into probe_log(provider, last_probe_ts) values(?, ?)",
                    (provider, now),
                )
                self._con.execute("commit")
                return True, 0, prev_ts, now
            except Exception:
                self._con.execute("rollback")
                raise

    def restore_probe(self, provider: str, previous_ts: float | None, claimed_ts: float | None = None) -> None:
        """Restore previous probe timestamp only if no newer claim overwrote it."""
        with self._lock:
            self._con.execute("begin immediate")
            try:
                if claimed_ts is not None:
                    row = self._con.execute(
                        "select last_probe_ts from probe_log where provider=?",
                        (provider,),
                    ).fetchone()
                    if not row or float(row[0]) != claimed_ts:
                        self._con.execute("commit")
                        return
                if previous_ts is None:
                    self._con.execute("delete from probe_log where provider=?", (provider,))
                else:
                    self._con.execute(
                        "insert or replace into probe_log(provider, last_probe_ts) values(?, ?)",
                        (provider, previous_ts),
                    )
                self._con.execute("commit")
            except Exception:
                self._con.execute("rollback")
                raise

    def can_probe(self, provider: str, cooldown_sec: int) -> tuple[bool, int]:
        now = time.time()
        with self._lock:
            row = self._con.execute("select last_probe_ts from probe_log where provider=?", (provider,)).fetchone()
        if not row:
            return True, 0
        elapsed = now - float(row[0])
        if elapsed >= cooldown_sec:
            return True, 0
        return False, max(1, int(round(cooldown_sec - elapsed)))

    def mark_probed(self, provider: str) -> None:
        with self._lock:
            self._con.execute("begin immediate")
            try:
                self._con.execute(
                    "insert or replace into probe_log(provider, last_probe_ts) values(?, ?)",
                    (provider, time.time()),
                )
                self._con.execute("commit")
            except Exception:
                self._con.execute("rollback")
                raise

    def observed_burn_rate_pct_per_hour(self, pool_id: str, lookback_hours: float = 24.0) -> float | None:
        cutoff = time.time() - lookback_hours * 3600.0
        with self._lock:
            rows = self._con.execute(
                """select ts, used_pct, resets_at from pool_snapshots
                   where pool_id=? and ts >= ? and used_pct is not null
                   order by ts asc""",
                (pool_id, cutoff),
            ).fetchall()
        if len(rows) < 2:
            return None
        latest_ts, latest_used, latest_reset = rows[-1]
        same_cycle = [
            (ts, used)
            for ts, used, r_at in rows
            if latest_reset is None or r_at is None or abs(float(r_at) - float(latest_reset)) < 600.0
        ]
        if len(same_cycle) < 2:
            return None
        first_ts, first_used = same_cycle[0]
        dt_hours = (latest_ts - first_ts) / 3600.0
        if dt_hours < 0.25:
            return None
        delta = float(latest_used) - float(first_used)
        if delta < 0.0:
            return None
        return round(delta / dt_hours, 4)

    def history(self, pool_id: str = "", hours: int = 168, limit: int = 500) -> list[dict]:
        cutoff = time.time() - max(1, hours) * 3600.0
        with self._lock:
            if pool_id:
                cur = self._con.execute(
                    """select ts, pool_id, provider, used_pct, remaining_pct, five_hour_used_pct,
                              resets_at, mode, gap_pct, source, cost_7d_usd
                       from pool_snapshots where pool_id=? and ts >= ?
                       order by ts desc limit ?""",
                    (pool_id, cutoff, limit),
                )
            else:
                cur = self._con.execute(
                    """select ts, pool_id, provider, used_pct, remaining_pct, five_hour_used_pct,
                              resets_at, mode, gap_pct, source, cost_7d_usd
                       from pool_snapshots where ts >= ?
                       order by ts desc limit ?""",
                    (cutoff, limit),
                )
            cols = [c[0] for c in cur.description]
            rows = cur.fetchall()
        return [dict(zip(cols, r)) for r in reversed(rows)]

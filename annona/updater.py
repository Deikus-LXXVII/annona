"""Safe tag-and-commit-SHA verified GitHub Releases self-updater for Annona."""

import json
import os
import re
import shutil
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path

from annona import __repo__, __version__

SEMVER_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)$")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")


def parse_version(text: str) -> tuple[int, int, int] | None:
    m = SEMVER_RE.match((text or "").strip())
    return (int(m.group(1)), int(m.group(2)), int(m.group(3))) if m else None


def _github_json(url: str, timeout: int = 10) -> dict:
    req = urllib.request.Request(
        url,
        headers={"Accept": "application/vnd.github+json", "User-Agent": f"annona/{__version__}"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except (urllib.error.URLError, TimeoutError, json.JSONDecodeError, OSError) as exc:
        raise RuntimeError(f"failed to query GitHub API {url}: {exc}") from exc
    if not isinstance(data, dict):
        raise RuntimeError(f"unexpected GitHub API response shape from {url}")
    return data


def resolve_release_commit_sha(repo: str, tag: str, timeout: int = 10) -> str:
    """Resolve a GitHub release tag to its exact 40-char commit SHA via the Git Data API."""
    ref_data = _github_json(f"https://api.github.com/repos/{repo}/git/ref/tags/{tag}", timeout=timeout)
    obj = ref_data.get("object") if isinstance(ref_data.get("object"), dict) else {}
    obj_type = obj.get("type")
    obj_sha = str(obj.get("sha") or "").strip().lower()
    if obj_type == "tag" and SHA_RE.match(obj_sha):
        tag_data = _github_json(f"https://api.github.com/repos/{repo}/git/tags/{obj_sha}", timeout=timeout)
        inner = tag_data.get("object") if isinstance(tag_data.get("object"), dict) else {}
        obj_type = inner.get("type")
        obj_sha = str(inner.get("sha") or "").strip().lower()
    if obj_type != "commit" or not SHA_RE.match(obj_sha):
        raise RuntimeError(f"could not resolve release tag {tag!r} in {repo} to a verified commit SHA")
    return obj_sha


def check_for_update(repo: str | None = None, timeout: int = 10) -> dict:
    target_repo = repo or os.environ.get("ANNONA_UPDATE_REPO") or __repo__
    data = _github_json(f"https://api.github.com/repos/{target_repo}/releases/latest", timeout=timeout)
    tag = str(data.get("tag_name") or "").strip()
    latest = parse_version(tag)
    current = parse_version(__version__)
    return {
        "repo": target_repo,
        "current_version": __version__,
        "latest_tag": tag,
        "update_available": bool(latest and current and latest > current),
        "html_url": data.get("html_url"),
    }


def _pip_install(target: str, editable: bool = False) -> tuple[int, str]:
    uv = shutil.which("uv")
    if uv:
        cmd = [uv, "pip", "install", "--python", sys.executable]
        if editable:
            cmd.extend(["-e", target])
        else:
            cmd.append(target)
        res = subprocess.run(cmd, capture_output=True, text=True)
        return res.returncode, (res.stdout + "\n" + res.stderr).strip()
    cmd = [sys.executable, "-m", "pip", "install", "--quiet"]
    if editable:
        cmd.extend(["-e", target])
    else:
        cmd.append(target)
    res = subprocess.run(cmd, capture_output=True, text=True)
    return res.returncode, (res.stdout + "\n" + res.stderr).strip()


def apply_update(repo: str | None = None) -> dict:
    info = check_for_update(repo=repo)
    if not info["update_available"]:
        return {"updated": False, "reason": "already_up_to_date", **info}
    tag = info["latest_tag"]
    if not parse_version(tag):
        raise RuntimeError(f"refusing invalid release tag: {tag!r}")
    expected_sha = resolve_release_commit_sha(info["repo"], tag)

    pkg_root = Path(__file__).resolve().parent.parent
    if (pkg_root / ".git").exists():
        status = subprocess.run(["git", "-C", str(pkg_root), "status", "--porcelain"], capture_output=True, text=True)
        if status.returncode != 0:
            raise RuntimeError(f"git status failed: {status.stderr.strip()}")
        if status.stdout.strip():
            raise RuntimeError("refusing to update dirty git checkout; commit or stash local changes first")
        prev_rev = subprocess.run(["git", "-C", str(pkg_root), "rev-parse", "HEAD"], capture_output=True, text=True)
        prev_sha = prev_rev.stdout.strip() if prev_rev.returncode == 0 else ""
        fetch = subprocess.run(
            ["git", "-C", str(pkg_root), "fetch", "origin", f"refs/tags/{tag}:refs/tags/{tag}"],
            capture_output=True,
            text=True,
        )
        if fetch.returncode != 0:
            raise RuntimeError(f"git fetch tag {tag} failed: {fetch.stderr.strip()}")
        verify = subprocess.run(
            ["git", "-C", str(pkg_root), "rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}"],
            capture_output=True,
            text=True,
        )
        local_sha = verify.stdout.strip().lower() if verify.returncode == 0 else ""
        if local_sha != expected_sha:
            raise RuntimeError(
                f"tag {tag} commit SHA mismatch: origin={local_sha or 'missing'} expected={expected_sha}"
            )
        merge = subprocess.run(["git", "-C", str(pkg_root), "merge", "--ff-only", expected_sha], capture_output=True, text=True)
        if merge.returncode != 0:
            raise RuntimeError(f"git merge --ff-only {tag} failed: {merge.stderr.strip()}")
        rc, out = _pip_install(str(pkg_root), editable=True)
        if rc != 0:
            if prev_sha:
                subprocess.run(["git", "-C", str(pkg_root), "reset", "--hard", prev_sha], capture_output=True)
            raise RuntimeError(f"package reinstall failed (rolled back): {out[:400]}")
        return {"updated": True, "method": "git_tag_sha", "from": __version__, "to": tag, "commit": expected_sha}

    rc, out = _pip_install(f"git+https://github.com/{info['repo']}.git@{expected_sha}")
    if rc != 0:
        raise RuntimeError(f"pip install failed: {out[:400]}")
    return {"updated": True, "method": "pip_commit_sha", "from": __version__, "to": tag, "commit": expected_sha}

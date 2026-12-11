use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::httpclient;
use crate::util::{scrub_text, truncate_chars};
use crate::{REPOSITORY, VERSION};

pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let trimmed = text.trim();
    let body = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let parts: Vec<&str> = body.split('.').collect();
    let [major, minor, patch] = parts.as_slice() else {
        return None;
    };
    let numeric = |part: &str| {
        (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse::<u64>().ok())
            .flatten()
    };
    Some((numeric(major)?, numeric(minor)?, numeric(patch)?))
}

fn is_commit_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn github_json(url: &str) -> Result<Value> {
    let user_agent = format!("annona/{VERSION}");
    let headers = [
        ("Accept", "application/vnd.github+json"),
        ("User-Agent", user_agent.as_str()),
    ];
    let response = httpclient::get(url, &headers, Duration::from_secs(10))
        .map_err(|message| Error::runtime(format!("failed to query GitHub API {url}: {message}")))?;
    if !(200..300).contains(&response.status) {
        return Err(Error::runtime(format!(
            "failed to query GitHub API {url}: HTTP {}",
            response.status
        )));
    }
    let data: Value = serde_json::from_str(&response.body)
        .map_err(|error| Error::runtime(format!("failed to query GitHub API {url}: {error}")))?;
    if data.is_object() {
        Ok(data)
    } else {
        Err(Error::runtime(format!("unexpected GitHub API response shape from {url}")))
    }
}

fn object_sha(data: &Value) -> (String, String) {
    let object = data.get("object").unwrap_or(&Value::Null);
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let sha = object
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    (kind, sha)
}

pub fn resolve_release_commit_sha(repo: &str, tag: &str) -> Result<String> {
    let reference = github_json(&format!("https://api.github.com/repos/{repo}/git/ref/tags/{tag}"))?;
    let (mut kind, mut sha) = object_sha(&reference);
    if kind == "tag" && is_commit_sha(&sha) {
        let tag_data = github_json(&format!("https://api.github.com/repos/{repo}/git/tags/{sha}"))?;
        (kind, sha) = object_sha(&tag_data);
    }
    if kind != "commit" || !is_commit_sha(&sha) {
        return Err(Error::runtime(format!(
            "could not resolve release tag {tag:?} in {repo} to a verified commit SHA"
        )));
    }
    Ok(sha)
}

pub fn check_for_update(repo: Option<&str>) -> Result<Value> {
    let target_repo = repo
        .map(str::to_string)
        .or_else(|| std::env::var("ANNONA_UPDATE_REPO").ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| REPOSITORY.to_string());
    let data = github_json(&format!("https://api.github.com/repos/{target_repo}/releases/latest"))?;
    let tag = data
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let update_available = match (parse_version(&tag), parse_version(VERSION)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    };
    Ok(json!({
        "repo": target_repo,
        "current_version": VERSION,
        "latest_tag": tag,
        "update_available": update_available,
        "html_url": data.get("html_url").cloned().unwrap_or(Value::Null),
    }))
}

struct CommandOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run(program: &str, arguments: &[&str], directory: Option<&Path>) -> Result<CommandOutput> {
    let mut command = Command::new(program);
    command.args(arguments);
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    let output = command.output()?;
    Ok(CommandOutput {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

fn find_source_checkout() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
    executable
        .ancestors()
        .skip(1)
        .find(|directory| directory.join(".git").exists() && directory.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

fn update_checkout(root: &Path, tag: &str, expected_sha: &str) -> Result<Value> {
    let root_text = root.to_string_lossy().into_owned();
    let status = run("git", &["-C", &root_text, "status", "--porcelain"], None)?;
    if !status.success {
        return Err(Error::runtime(format!("git status failed: {}", scrub_text(&status.stderr))));
    }
    if !status.stdout.is_empty() {
        return Err(Error::runtime(
            "refusing to update dirty git checkout; commit or stash local changes first",
        ));
    }
    let previous = run("git", &["-C", &root_text, "rev-parse", "HEAD"], None)?;
    let previous_sha = if previous.success { previous.stdout } else { String::new() };
    let refspec = format!("refs/tags/{tag}:refs/tags/{tag}");
    let fetch = run("git", &["-C", &root_text, "fetch", "origin", &refspec], None)?;
    if !fetch.success {
        return Err(Error::runtime(format!("git fetch tag {tag} failed: {}", scrub_text(&fetch.stderr))));
    }
    let verify_ref = format!("refs/tags/{tag}^{{commit}}");
    let verify = run("git", &["-C", &root_text, "rev-parse", "--verify", &verify_ref], None)?;
    let local_sha = if verify.success { verify.stdout.to_lowercase() } else { String::new() };
    if local_sha != expected_sha {
        let shown = if local_sha.is_empty() { "missing" } else { local_sha.as_str() };
        return Err(Error::runtime(format!(
            "tag {tag} commit SHA mismatch: origin={shown} expected={expected_sha}"
        )));
    }
    let merge = run("git", &["-C", &root_text, "merge", "--ff-only", expected_sha], None)?;
    if !merge.success {
        return Err(Error::runtime(format!("git merge --ff-only {tag} failed: {}", scrub_text(&merge.stderr))));
    }
    let build = run("cargo", &["build", "--release", "--locked"], Some(root))?;
    if !build.success {
        if !previous_sha.is_empty() {
            let _ = run("git", &["-C", &root_text, "reset", "--hard", &previous_sha], None);
        }
        let detail = truncate_chars(&scrub_text(format!("{}\n{}", build.stdout, build.stderr).trim()), 400);
        return Err(Error::runtime(format!("cargo build failed (rolled back): {detail}")));
    }
    Ok(json!({"updated": true, "method": "git_tag_sha", "from": VERSION, "to": tag, "commit": expected_sha}))
}

fn install_root() -> Result<PathBuf> {
    let executable = std::env::current_exe()?;
    let bin_directory = executable.parent();
    let root = bin_directory
        .filter(|directory| directory.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent);
    root.map(Path::to_path_buf)
        .ok_or_else(|| Error::runtime("cannot determine install root from executable location"))
}

fn install_commit(repo: &str, tag: &str, expected_sha: &str) -> Result<Value> {
    let root = install_root()?;
    let root_text = root.to_string_lossy().into_owned();
    let git_url = format!("https://github.com/{repo}.git");
    let install = run(
        "cargo",
        &["install", "--git", &git_url, "--rev", expected_sha, "--locked", "--force", "--root", &root_text, "annona"],
        None,
    )?;
    if !install.success {
        let detail = truncate_chars(&scrub_text(format!("{}\n{}", install.stdout, install.stderr).trim()), 400);
        return Err(Error::runtime(format!("cargo install failed: {detail}")));
    }
    Ok(json!({"updated": true, "method": "cargo_install_commit_sha", "from": VERSION, "to": tag, "commit": expected_sha}))
}

pub fn apply_update(repo: Option<&str>) -> Result<Value> {
    let info = check_for_update(repo)?;
    if info["update_available"] != Value::Bool(true) {
        let mut result = json!({"updated": false, "reason": "already_up_to_date"});
        if let (Some(target), Some(source)) = (result.as_object_mut(), info.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        return Ok(result);
    }
    let tag = info["latest_tag"].as_str().unwrap_or("").to_string();
    if parse_version(&tag).is_none() {
        return Err(Error::runtime(format!("refusing invalid release tag: {tag:?}")));
    }
    let repository = info["repo"].as_str().unwrap_or(REPOSITORY).to_string();
    let expected_sha = resolve_release_commit_sha(&repository, &tag)?;
    match find_source_checkout() {
        Some(root) => update_checkout(&root, &tag, &expected_sha),
        None => install_commit(&repository, &tag, &expected_sha),
    }
}

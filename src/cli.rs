use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use serde_json::{json, Value};

use crate::collectors::collect_overview;
use crate::config::Config;
use crate::daemon::run_daemon;
use crate::error::{Error, Result};
use crate::mcp::{run_stdio, McpContext};
use crate::metrics::render_prometheus_metrics;
use crate::assignment::{route_with_assignment, AssignmentFilters};
use crate::pacing::{RouteRequest, IMPORTANCE_LEVELS, PSTACK_ROLES, TASK_KINDS};
use crate::store::Store;
use crate::updater;
use crate::util::{now_ts, parse_iso_timestamp, which};
use crate::VERSION;

struct CommandSpec {
    name: &'static str,
    help: &'static str,
    flags: &'static [&'static str],
    options: &'static [&'static str],
    positionals: &'static [&'static str],
    required_options: &'static [&'static str],
}

const COMMANDS: [CommandSpec; 10] = [
    CommandSpec { name: "doctor", help: "verify quota collectors and print summary", flags: &[], options: &[], positionals: &[], required_options: &[] },
    CommandSpec { name: "status", help: "print live quota status and pacing modes", flags: &["--refresh", "--prometheus"], options: &[], positionals: &[], required_options: &[] },
    CommandSpec { name: "route", help: "recommend best provider pool and concurrency for a task", flags: &["--refresh"], options: &["--task-kind", "--role", "--urgency", "--importance", "--author-family", "--available-models", "--require-independent-review"], positionals: &[], required_options: &[] },
    CommandSpec { name: "history", help: "print historical quota snapshots", flags: &[], options: &["--pool-id", "--hours"], positionals: &[], required_options: &[] },
    CommandSpec { name: "anchor", help: "set manual calibration anchor for a pool", flags: &[], options: &["--used", "--resets-at", "--note"], positionals: &["pool_id"], required_options: &["--used", "--resets-at"] },
    CommandSpec { name: "probe", help: "run cooldown-protected live quota probe", flags: &["--force"], options: &["--provider"], positionals: &[], required_options: &[] },
    CommandSpec { name: "setup-mcp", help: "print MCP config for coding agents", flags: &["--json"], options: &["--client"], positionals: &[], required_options: &[] },
    CommandSpec { name: "serve", help: "run background poller + HTTP/JSON/Prometheus server", flags: &[], options: &["--host", "--port", "--interval"], positionals: &[], required_options: &[] },
    CommandSpec { name: "mcp", help: "start stdio MCP server", flags: &[], options: &[], positionals: &[], required_options: &[] },
    CommandSpec { name: "update", help: "check or apply GitHub Release updates", flags: &["--check", "--yes"], options: &[], positionals: &[], required_options: &[] },
];

#[derive(Default, Debug)]
pub struct ParsedArgs {
    flags: HashSet<String>,
    options: HashMap<String, String>,
    positionals: Vec<String>,
}

impl ParsedArgs {
    fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    fn option(&self, name: &str) -> Option<&str> {
        self.options.get(name).map(String::as_str)
    }
}

enum ArgOutcome {
    Parsed(ParsedArgs),
    Help,
    Failure(String),
}

fn emit(text: &str) {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn emit_line(text: &str) {
    emit(&format!("{text}\n"));
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
}

fn resolve_name(spec: &CommandSpec, given: &str) -> std::result::Result<String, String> {
    let known: Vec<&str> = spec.flags.iter().chain(spec.options.iter()).copied().collect();
    if known.contains(&given) {
        return Ok(given.to_string());
    }
    let matches: Vec<&str> = known.iter().copied().filter(|name| name.starts_with(given)).collect();
    match matches.as_slice() {
        [single] => Ok((*single).to_string()),
        [] => Err(format!("unrecognized arguments: {given}")),
        many => Err(format!("ambiguous option: {given} could match {}", many.join(", "))),
    }
}

fn parse_command_args(spec: &CommandSpec, args: &[String]) -> ArgOutcome {
    let mut parsed = ParsedArgs::default();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        index += 1;
        if argument == "-h" || argument == "--help" {
            return ArgOutcome::Help;
        }
        if !argument.starts_with("--") {
            if parsed.positionals.len() < spec.positionals.len() {
                parsed.positionals.push(argument.clone());
                continue;
            }
            return ArgOutcome::Failure(format!("unrecognized arguments: {argument}"));
        }
        let (given, inline_value) = match argument.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (argument.as_str(), None),
        };
        let name = match resolve_name(spec, given) {
            Ok(name) => name,
            Err(message) => return ArgOutcome::Failure(message),
        };
        if spec.flags.contains(&name.as_str()) {
            if inline_value.is_some() {
                return ArgOutcome::Failure(format!("argument {name}: ignored explicit argument"));
            }
            parsed.flags.insert(name);
            continue;
        }
        let value = match inline_value {
            Some(value) => value,
            None => match args.get(index) {
                Some(next) if !next.starts_with("--") => {
                    index += 1;
                    next.clone()
                }
                _ => return ArgOutcome::Failure(format!("argument {name}: expected one argument")),
            },
        };
        parsed.options.insert(name, value);
    }
    if parsed.positionals.len() < spec.positionals.len() {
        let missing: Vec<&str> = spec.positionals[parsed.positionals.len()..].to_vec();
        return ArgOutcome::Failure(format!("the following arguments are required: {}", missing.join(", ")));
    }
    let missing_options: Vec<&str> = spec
        .required_options
        .iter()
        .copied()
        .filter(|name| !parsed.options.contains_key(*name))
        .collect();
    if !missing_options.is_empty() {
        return ArgOutcome::Failure(format!("the following arguments are required: {}", missing_options.join(", ")));
    }
    ArgOutcome::Parsed(parsed)
}

fn choice_error(name: &str, given: &str, choices: &[&str]) -> String {
    let quoted: Vec<String> = choices.iter().map(|choice| format!("'{choice}'")).collect();
    format!("argument {name}: invalid choice: '{given}' (choose from {})", quoted.join(", "))
}

fn choice_option<'a>(parsed: &'a ParsedArgs, name: &str, choices: &[&str], default: &'a str) -> std::result::Result<&'a str, String> {
    match parsed.option(name) {
        None => Ok(default),
        Some(given) if choices.contains(&given) => Ok(given),
        Some(given) => Err(choice_error(name, given, choices)),
    }
}

fn optional_choice_option<'a>(parsed: &'a ParsedArgs, name: &str, choices: &[&str]) -> std::result::Result<Option<&'a str>, String> {
    match parsed.option(name) {
        None => Ok(None),
        Some(given) if choices.contains(&given) => Ok(Some(given)),
        Some(given) => Err(choice_error(name, given, choices)),
    }
}

fn number_option<T: std::str::FromStr>(parsed: &ParsedArgs, name: &str, kind: &str, default: T) -> std::result::Result<T, String> {
    match parsed.option(name) {
        None => Ok(default),
        Some(given) => given
            .trim()
            .parse()
            .map_err(|_| format!("argument {name}: invalid {kind} value: '{given}'")),
    }
}

fn usage() -> String {
    let mut lines = vec![
        "usage: annona [-h] [--version] {doctor,status,route,history,anchor,probe,setup-mcp,serve,mcp,update} ...".to_string(),
        String::new(),
        "commands:".to_string(),
    ];
    for command in &COMMANDS {
        lines.push(format!("  {:<10} {}", command.name, command.help));
    }
    lines.join("\n")
}

fn bin_ready(path_or_name: &str) -> bool {
    Path::new(path_or_name).is_file() || which(path_or_name).is_some()
}

fn current_or_collect(config: &Config, store: &Store, refresh: bool) -> Result<Value> {
    if !refresh {
        if let Some(cached) = store.load_latest_overview()? {
            return Ok(cached);
        }
    }
    collect_overview(config, store, false)
}

fn run_doctor(config: &Config) -> Result<()> {
    let store = Store::open(&config.db_path())?;
    let overview = collect_overview(config, &store, false)?;
    let report = json!({
        "version": VERSION,
        "runtime": "rust",
        "data_dir": config.data_dir.to_string_lossy(),
        "target_remaining_pct": config.target_remaining_pct,
        "bins": {
            "claude_quota": {"path": config.claude_quota_bin, "found": bin_ready(&config.claude_quota_bin)},
            "agy": {"path": config.agy_bin, "found": bin_ready(&config.agy_bin)},
            "opencode": {"path": config.opencode_bin, "found": bin_ready(&config.opencode_bin)},
        },
        "t3_summary_exists": config.t3_userdata_dir.join("usage-summary-cache-v1.json").is_file(),
        "summary": overview["summary"],
    });
    emit_line(&pretty(&report));
    Ok(())
}

fn run_status(config: &Config, parsed: &ParsedArgs) -> Result<()> {
    let store = Store::open(&config.db_path())?;
    let overview = current_or_collect(config, &store, parsed.flag("--refresh"))?;
    if parsed.flag("--prometheus") {
        emit(&render_prometheus_metrics(&overview));
    } else {
        emit_line(&pretty(&overview));
    }
    Ok(())
}

fn run_route(config: &Config, parsed: &ParsedArgs, request: &RouteRequest, filters: &AssignmentFilters) -> Result<()> {
    let store = Store::open(&config.db_path())?;
    let overview = current_or_collect(config, &store, parsed.flag("--refresh"))?;
    emit_line(&pretty(&route_with_assignment(&store, &overview, request, filters)?));
    Ok(())
}

fn run_history(config: &Config, pool_id: &str, hours: i64) -> Result<()> {
    let store = Store::open(&config.db_path())?;
    let points = store.history(pool_id, hours, 500)?;
    emit_line(&pretty(&json!({
        "pool_id": if pool_id.is_empty() { Value::Null } else { Value::from(pool_id) },
        "hours": hours,
        "count": points.len(),
        "points": points,
    })));
    Ok(())
}

fn run_anchor(config: &Config, pool_id: &str, used: f64, resets_at_text: &str, note: &str) -> std::result::Result<(), String> {
    let resets_at = parse_iso_timestamp(Some(&Value::from(resets_at_text)))
        .filter(|resets_at| *resets_at > now_ts())
        .ok_or("resets_at must be a future ISO-8601 timestamp (e.g. 2026-12-14T08:00:00Z)")?;
    if !used.is_finite() || !(0.0..=100.0).contains(&used) {
        return Err("--used must be a finite number between 0 and 100".to_string());
    }
    let store = Store::open(&config.db_path()).map_err(|error| error.describe())?;
    let anchor = store.set_anchor(pool_id, used, resets_at, note).map_err(|error| error.describe())?;
    let overview = collect_overview(config, &store, false).map_err(|error| error.describe())?;
    emit_line(&pretty(&json!({"anchor": anchor, "summary": overview["summary"]})));
    Ok(())
}

fn run_probe(config: &Config, provider: &str, force: bool) -> Result<()> {
    let store = Store::open(&config.db_path())?;
    let want_claude = matches!(provider, "all" | "claude");
    let mut claim = None;
    if want_claude {
        if force {
            store.mark_probed("claude")?;
        } else {
            let outcome = store.claim_probe("claude", config.probe_cooldown_sec)?;
            if !outcome.allowed {
                let cached = match store.load_latest_overview()? {
                    Some(cached) => cached,
                    None => collect_overview(config, &store, false)?,
                };
                emit_line(&pretty(&json!({
                    "status": "cooldown",
                    "cooldown_remaining_sec": outcome.wait_sec,
                    "overview": cached,
                })));
                return Ok(());
            }
            claim = Some(outcome);
        }
    }
    match collect_overview(config, &store, want_claude) {
        Ok(overview) => {
            emit_line(&pretty(&json!({"status": "ok", "overview": overview})));
            Ok(())
        }
        Err(error) => {
            if let Some(outcome) = claim {
                let _ = store.restore_probe("claude", outcome.previous_ts, outcome.claimed_ts);
            }
            Err(error)
        }
    }
}

fn run_setup_mcp(client: &str, as_json: bool) {
    let (command, arguments) = match which("annona-mcp") {
        Some(path) => (path.to_string_lossy().into_owned(), json!([])),
        None => {
            let executable = std::env::current_exe()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "annona".to_string());
            (executable, json!(["mcp"]))
        }
    };
    if client == "codex" && !as_json {
        let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
        emit(&format!("[mcp_servers.annona]\ncommand = \"{escaped}\"\nargs = {arguments}\n"));
    } else {
        emit_line(&pretty(&json!({"mcpServers": {"annona": {"command": command, "args": arguments}}})));
    }
}

fn run_update(parsed: &ParsedArgs) -> Result<()> {
    let result = if parsed.flag("--yes") && !parsed.flag("--check") {
        updater::apply_update(None)?
    } else {
        updater::check_for_update(None)?
    };
    emit_line(&pretty(&result));
    Ok(())
}

fn command_failure(error: &Error) -> i32 {
    eprintln!("error: {}", crate::util::scrub_text(&error.describe()));
    1
}

fn dispatch_command(spec: &CommandSpec, parsed: &ParsedArgs) -> std::result::Result<i32, String> {
    let config = Config::from_env();
    let outcome: Result<()> = match spec.name {
        "doctor" => run_doctor(&config),
        "status" => run_status(&config, parsed),
        "route" => {
            let task_kind = choice_option(parsed, "--task-kind", &TASK_KINDS, "general")?;
            let urgency = choice_option(parsed, "--urgency", &["normal", "high"], "normal")?;
            let role = optional_choice_option(parsed, "--role", &PSTACK_ROLES)?;
            let importance = optional_choice_option(parsed, "--importance", &IMPORTANCE_LEVELS)?;
            let require_independent_review = optional_choice_option(parsed, "--require-independent-review", &["true", "false"])?
                .map(|given| given == "true");
            let available_models: Option<Vec<String>> = parsed.option("--available-models").map(|given| {
                given
                    .split(',')
                    .map(|model| model.trim().to_string())
                    .filter(|model| !model.is_empty())
                    .collect()
            });
            let filters = AssignmentFilters {
                author_family: parsed.option("--author-family"),
                available_models: available_models.as_deref(),
                require_independent_review,
            };
            run_route(&config, parsed, &RouteRequest { task_kind, role, urgency, importance }, &filters)
        }
        "history" => {
            let hours = number_option(parsed, "--hours", "int", 168_i64)?;
            run_history(&config, parsed.option("--pool-id").unwrap_or(""), hours)
        }
        "anchor" => {
            let used: f64 = number_option(parsed, "--used", "float", 0.0)?;
            let outcome = run_anchor(
                &config,
                &parsed.positionals[0],
                used,
                parsed.option("--resets-at").unwrap_or(""),
                parsed.option("--note").unwrap_or(""),
            );
            return match outcome {
                Ok(()) => Ok(0),
                Err(message) => {
                    eprintln!("{message}");
                    Ok(1)
                }
            };
        }
        "probe" => {
            let provider = choice_option(parsed, "--provider", &["all", "claude", "antigravity", "opencode"], "all")?;
            run_probe(&config, provider, parsed.flag("--force"))
        }
        "setup-mcp" => {
            let client = choice_option(parsed, "--client", &["generic", "claude", "codex"], "generic")?;
            run_setup_mcp(client, parsed.flag("--json"));
            Ok(())
        }
        "serve" => {
            let mut serve_config = config.clone();
            serve_config.bind_host = parsed.option("--host").map_or(config.bind_host.clone(), str::to_string);
            serve_config.bind_port = number_option(parsed, "--port", "int", config.bind_port)?;
            serve_config.poll_interval_sec = number_option(parsed, "--interval", "int", config.poll_interval_sec)?;
            return Ok(run_daemon(serve_config));
        }
        "mcp" => return Ok(run_mcp_server(config)),
        "update" => run_update(parsed),
        _ => Ok(()),
    };
    Ok(match outcome {
        Ok(()) => 0,
        Err(error) => command_failure(&error),
    })
}

fn run_mcp_server(config: Config) -> i32 {
    match run_stdio(&McpContext::new(config)) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    }
}

fn run_cli(args: &[String]) -> i32 {
    let Some(first) = args.first() else {
        eprintln!("{}\nannona: error: the following arguments are required: cmd", usage());
        return 2;
    };
    match first.as_str() {
        "-h" | "--help" => {
            emit_line(&usage());
            return 0;
        }
        "--version" => {
            emit_line(&format!("annona {VERSION}"));
            return 0;
        }
        _ => {}
    }
    let Some(spec) = COMMANDS.iter().find(|command| command.name == first) else {
        let names: Vec<&str> = COMMANDS.iter().map(|command| command.name).collect();
        let quoted: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
        eprintln!(
            "{}\nannona: error: argument cmd: invalid choice: '{first}' (choose from {})",
            usage(),
            quoted.join(", ")
        );
        return 2;
    };
    match parse_command_args(spec, &args[1..]) {
        ArgOutcome::Help => {
            emit_line(&format!("usage: annona {} [-h] ...\n\n{}", spec.name, spec.help));
            0
        }
        ArgOutcome::Failure(message) => {
            eprintln!("usage: annona {} [-h] ...\nannona {}: error: {message}", spec.name, spec.name);
            2
        }
        ArgOutcome::Parsed(parsed) => match dispatch_command(spec, &parsed) {
            Ok(code) => code,
            Err(message) => {
                eprintln!("usage: annona {} [-h] ...\nannona {}: error: {message}", spec.name, spec.name);
                2
            }
        },
    }
}

pub fn invoked_name(program: &OsString) -> String {
    Path::new(program)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn run(arguments: Vec<OsString>) -> i32 {
    let program = arguments.first().map(invoked_name).unwrap_or_default();
    match program.as_str() {
        "annona-mcp" => run_mcp_server(Config::from_env()),
        "annona-daemon" => run_daemon(Config::from_env()),
        _ => {
            let rest: Vec<String> = arguments
                .iter()
                .skip(1)
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            run_cli(&rest)
        }
    }
}

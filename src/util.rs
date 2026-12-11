use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use regex::Regex;
use serde_json::Value;

pub const STRIPPED_SUBPROCESS_ENV_KEYS: [&str; 4] = [
    "ANNONA_TOKEN",
    "FORNAX_TOKEN",
    "TABULARIUM_TOKEN",
    "T3_MEMORY_TOKEN",
];

const SCRUB_PATTERN: &str = concat!(
    r"(?i)(Bearer\s+[A-Za-z0-9._~+/=-]{12,}|ya29\.[0-9A-Za-z_-]{16,}|",
    r"sk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{16,}|",
    r"github_pat_[A-Za-z0-9_]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|hf_[A-Za-z0-9]{20,}|",
    r"(?:AKIA|ASIA)[0-9A-Z]{16}|",
    r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,})"
);

pub fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn round_to(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.digits$}").parse().unwrap_or(value)
}

pub fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

pub fn finite_float(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64().and_then(finite),
        Value::String(text) => text.trim().parse::<f64>().ok().and_then(finite),
        _ => None,
    }
}

pub fn safe_int(value: Option<&Value>, default: i64) -> i64 {
    match finite_float(value) {
        Some(number) => number.round_ties_even() as i64,
        None => default,
    }
}

pub fn number(value: f64) -> Value {
    Value::from(value)
}

pub fn optional_number(value: Option<f64>) -> Value {
    value.map_or(Value::Null, Value::from)
}

pub fn optional_int(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::from)
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_none_or(|float| float != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub fn truthy_optional(value: Option<&Value>) -> bool {
    value.is_some_and(truthy)
}

pub fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(text) => text.clone(),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => integer.to_string(),
            None => number
                .as_f64()
                .map_or_else(|| number.to_string(), |float| format!("{float:?}")),
        },
        other => other.to_string(),
    }
}

pub fn display_or(value: Option<&Value>, default: &str) -> String {
    match value {
        Some(inner) if truthy(inner) => display_value(inner),
        _ => default.to_string(),
    }
}

pub fn display_int_option(value: Option<i64>) -> String {
    value.map_or_else(|| "None".to_string(), |integer| integer.to_string())
}

pub fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn scrub_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(SCRUB_PATTERN).expect("scrub pattern is valid"))
}

pub fn scrub_text(text: &str) -> String {
    let replaced = scrub_regex().replace_all(text, "[REDACTED]");
    truncate_chars(&replaced, 400)
}

fn ascii_digits(text: &str, expected_len: usize) -> Option<u32> {
    if text.len() != expected_len || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_fraction_nanos(fraction: &str) -> Option<i32> {
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let micros: String = fraction.chars().take(6).collect();
    let padded = format!("{micros:0<6}");
    let value: i32 = padded.parse().ok()?;
    Some(value * 1000)
}

struct ClockTime {
    hour: u32,
    minute: u32,
    second: u32,
    nanos: i32,
}

fn split_clock_fields(text: &str) -> Option<(u32, u32, u32)> {
    if text.contains(':') {
        let parts: Vec<&str> = text.split(':').collect();
        return match parts.as_slice() {
            [hour] => Some((ascii_digits(hour, 2)?, 0, 0)),
            [hour, minute] => Some((ascii_digits(hour, 2)?, ascii_digits(minute, 2)?, 0)),
            [hour, minute, second] => Some((
                ascii_digits(hour, 2)?,
                ascii_digits(minute, 2)?,
                ascii_digits(second, 2)?,
            )),
            _ => None,
        };
    }
    match text.len() {
        2 => Some((ascii_digits(text, 2)?, 0, 0)),
        4 => Some((ascii_digits(&text[..2], 2)?, ascii_digits(&text[2..], 2)?, 0)),
        6 => Some((
            ascii_digits(&text[..2], 2)?,
            ascii_digits(&text[2..4], 2)?,
            ascii_digits(&text[4..], 2)?,
        )),
        _ => None,
    }
}

fn parse_clock(text: &str) -> Option<ClockTime> {
    let (main, fraction) = match text.split_once('.') {
        Some((main, fraction)) => (main, Some(fraction)),
        None => (text, None),
    };
    let nanos = match fraction {
        Some(fraction) => parse_fraction_nanos(fraction)?,
        None => 0,
    };
    let (hour, minute, second) = split_clock_fields(main)?;
    Some(ClockTime {
        hour,
        minute,
        second,
        nanos,
    })
}

fn parse_offset_seconds(text: &str) -> Option<i32> {
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = text[1..].split('.').next()?;
    let (hour, minute, second) = split_clock_fields(body)?;
    Some(sign * (hour * 3600 + minute * 60 + second) as i32)
}

fn parse_date(text: &str) -> Option<(i16, i8, i8)> {
    let bytes = text.as_bytes();
    let (year, month, day) = if text.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        (&text[..4], &text[5..7], &text[8..10])
    } else if text.len() == 8 {
        (&text[..4], &text[4..6], &text[6..8])
    } else {
        return None;
    };
    Some((
        ascii_digits(year, 4)? as i16,
        ascii_digits(month, 2)? as i8,
        ascii_digits(day, 2)? as i8,
    ))
}

fn split_date_and_rest(text: &str) -> Option<(&str, &str)> {
    let date_len = if text.len() >= 5 && text.as_bytes()[4] == b'-' { 10 } else { 8 };
    if text.len() < date_len {
        return None;
    }
    Some(text.split_at(date_len))
}

fn split_clock_and_offset(time_part: &str) -> (&str, &str) {
    let offset_start = time_part
        .char_indices()
        .skip(1)
        .find(|(_, character)| matches!(character, '+' | '-'))
        .map(|(index, _)| index);
    match offset_start {
        Some(index) => time_part.split_at(index),
        None => (time_part, ""),
    }
}

fn parse_iso_string(raw: &str) -> Option<f64> {
    let normalized = raw.trim().replace('Z', "+00:00");
    if normalized.is_empty() || !normalized.is_ascii() {
        return None;
    }
    let (date_text, rest) = split_date_and_rest(&normalized)?;
    let (year, month, day) = parse_date(date_text)?;
    let (clock, offset_text) = if rest.is_empty() {
        (
            ClockTime {
                hour: 0,
                minute: 0,
                second: 0,
                nanos: 0,
            },
            "",
        )
    } else {
        let mut characters = rest.chars();
        let separator = characters.next()?;
        if !matches!(separator, 'T' | 't' | ' ') {
            return None;
        }
        let (clock_text, offset_text) = split_clock_and_offset(characters.as_str());
        (parse_clock(clock_text)?, offset_text)
    };
    let civil = DateTime::new(
        year,
        month,
        day,
        clock.hour as i8,
        clock.minute as i8,
        clock.second as i8,
        clock.nanos,
    )
    .ok()?;
    let timestamp = if offset_text.is_empty() {
        TimeZone::system()
            .to_ambiguous_timestamp(civil)
            .compatible()
            .ok()?
    } else {
        Offset::from_seconds(parse_offset_seconds(offset_text)?)
            .ok()?
            .to_timestamp(civil)
            .ok()?
    };
    let seconds = timestamp.as_second() as f64 + f64::from(timestamp.subsec_nanosecond()) / 1e9;
    (seconds.is_finite() && seconds > 86400.0).then_some(seconds)
}

pub fn parse_iso_timestamp(raw: Option<&Value>) -> Option<f64> {
    match raw? {
        Value::Number(number) => {
            let value = number.as_f64()?;
            if !value.is_finite() || value <= 0.0 {
                return None;
            }
            Some(if value > 1e12 { value / 1000.0 } else { value })
        }
        Value::String(text) => parse_iso_string(text),
        _ => None,
    }
}

pub fn format_utc_timestamp(seconds: f64) -> String {
    jiff::Timestamp::from_second(seconds as i64)
        .map(|timestamp| timestamp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

pub fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    match path.strip_prefix("~/") {
        Some(rest) => home_dir().join(rest),
        None => PathBuf::from(path),
    }
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let direct = PathBuf::from(name);
        return is_executable_file(&direct).then_some(direct);
    }
    let search_path = std::env::var_os("PATH")?;
    std::env::split_paths(&search_path)
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable_file(candidate))
}

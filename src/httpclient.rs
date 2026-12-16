use std::sync::Once;
use std::time::{Duration, Instant};

const REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];
const MAX_REDIRECTS: usize = 10;

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTimeouts {
    pub connect: Duration,
    pub read: Duration,
    pub total: Duration,
}

impl HttpTimeouts {
    pub fn uniform(timeout: Duration) -> Self {
        Self { connect: timeout, read: timeout, total: timeout }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Origin {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
}

struct UrlParts<'a> {
    scheme: &'a str,
    authority: &'a str,
    rest: &'a str,
}

fn split_url(url: &str) -> Option<UrlParts<'_>> {
    let (scheme, remainder) = url.split_once("://")?;
    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    Some(UrlParts {
        scheme,
        authority: &remainder[..authority_end],
        rest: &remainder[authority_end..],
    })
}

pub fn origin_of(url: &str) -> Option<Origin> {
    let parts = split_url(url)?;
    let host_and_port = parts.authority.rsplit('@').next()?;
    let (host, port) = if let Some(stripped) = host_and_port.strip_prefix('[') {
        let (host, after) = stripped.split_once(']')?;
        (host, after.strip_prefix(':'))
    } else {
        match host_and_port.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_and_port, None),
        }
    };
    Some(Origin {
        scheme: parts.scheme.to_ascii_lowercase(),
        host: host.to_ascii_lowercase(),
        port: port.and_then(|text| text.parse().ok()),
    })
}

pub fn resolve_location(base: &str, location: &str) -> Option<String> {
    if location.contains("://") {
        return Some(location.to_string());
    }
    let parts = split_url(base)?;
    if let Some(network_path) = location.strip_prefix("//") {
        return Some(format!("{}://{network_path}", parts.scheme));
    }
    if location.starts_with('/') {
        return Some(format!("{}://{}{location}", parts.scheme, parts.authority));
    }
    let path_end = parts.rest.find(['?', '#']).unwrap_or(parts.rest.len());
    let path = &parts.rest[..path_end];
    let directory = path.rfind('/').map_or("/", |index| &path[..=index]);
    Some(format!("{}://{}{directory}{location}", parts.scheme, parts.authority))
}

fn install_tls_provider() {
    static INSTALL: Once = Once::new();
    #[allow(deprecated)]
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn build_agent(timeouts: &HttpTimeouts, remaining: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(remaining))
        .timeout_connect(Some(timeouts.connect.min(remaining)))
        .timeout_recv_response(Some(timeouts.read.min(remaining)))
        .timeout_recv_body(Some(timeouts.read.min(remaining)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into()
}

pub fn get(
    url: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<HttpResponse, String> {
    get_within(url, headers, &HttpTimeouts::uniform(timeout))
}

pub fn get_within(
    url: &str,
    headers: &[(&str, &str)],
    timeouts: &HttpTimeouts,
) -> Result<HttpResponse, String> {
    if url.starts_with("https://") {
        install_tls_provider();
    }
    let started = Instant::now();
    let mut current_url = url.to_string();
    let mut current_headers: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    for _ in 0..=MAX_REDIRECTS {
        let remaining = timeouts.total.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err("request timed out".to_string());
        }
        let agent = build_agent(timeouts, remaining);
        let mut request = agent.get(&current_url);
        for (name, value) in &current_headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let mut response = request.call().map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        if REDIRECT_STATUSES.contains(&status) {
            let location = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let Some(target) = location.and_then(|value| resolve_location(&current_url, &value)) else {
                return Err(format!("redirect without usable Location (status {status})"));
            };
            if origin_of(&current_url) != origin_of(&target) {
                current_headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
            }
            current_url = target;
            continue;
        }
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|error| error.to_string())?;
        return Ok(HttpResponse { status, body });
    }
    Err("too many redirects".to_string())
}

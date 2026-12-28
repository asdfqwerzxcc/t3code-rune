//! Read-only GitLab access for HelmR through the real, authenticated `glab` CLI.
//!
//! Ported from T3 Code's `packages/source-control-gitlab` server provider (GitLabCli /
//! GitLabPullRequestCli / GitLabIssueTracker): the same `glab api` endpoints and query parameters,
//! reduced to the read-only surface HelmR exposes. Only read requests are built (GET endpoints
//! plus the read-only GraphQL list-state query), and no token is read or stored here: `glab` uses
//! its own existing authentication for the project's host.
//!
//! Every process is run with direct argv (no shell), a pinned target host, a deadline, and bounded
//! stdout/stderr. Error text from glab is classified into honest categories and redacted before it
//! reaches the UI.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::forge;
use crate::git_support;
use crate::projects::Project;

const GLAB_TIMEOUT: Duration = Duration::from_secs(25);
/// Whole-operation budget for one forge read, kept below the shim's 25 s host-call timeout so the
/// shim always receives a classified `timeout` rather than its own generic deadline error.
pub(crate) const FORGE_DEADLINE: Duration = Duration::from_secs(18);
const MAX_GLAB_STDOUT: usize = 8 * 1024 * 1024;
const MAX_GLAB_STDERR: usize = 64 * 1024;
const MAX_GLAB_PATCH: usize = 2 * 1024 * 1024;
const MAX_MESSAGE: usize = 1200;
const MAX_PR_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_NOTES: usize = 100;
const MAX_PAGES: usize = 10;
const MAX_GRAPHQL_IIDS: usize = 100;
const AUTH_CACHE_TTL: Duration = Duration::from_secs(30);
const AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLabRemote {
    /// Web host, lower case, with its port when the remote names one (e.g. `gitlab.example:8443`).
    pub host: String,
    /// Full project path including nested groups, e.g. `group/sub/project`.
    pub project: String,
}

#[derive(Clone, Debug)]
pub(crate) struct GlabFailure {
    pub(crate) reason: String,
    pub(crate) message: String,
}

impl GlabFailure {
    pub(crate) fn new(reason: &str, message: &str) -> Self {
        Self { reason: reason.into(), message: trim_message(message) }
    }

    fn value(&self) -> Value {
        json!({ "reason": self.reason, "message": self.message })
    }
}

fn cap_text(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn trim_message(text: &str) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cap_text(&compact, MAX_MESSAGE)
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn encode_project_path(path: &str) -> String {
    percent_encode(path.trim().trim_matches('/'))
}

/// GitLab hosts: gitlab.com, its altssh alias, or any host with a `gitlab` label. Other
/// self-managed hosts are claimed only when `glab auth status` names them as signed in.
fn is_gitlab_hostname(hostname: &str) -> bool {
    let host = hostname.trim_end_matches('.').to_ascii_lowercase();
    host == "gitlab.com"
        || host == "altssh.gitlab.com"
        || host.split('.').any(|label| label == "gitlab")
}

fn hostname_of(host: &str) -> &str {
    host.split(':').next().unwrap_or(host)
}

fn normalize_host(value: &str) -> String {
    let trimmed = value.trim().to_ascii_lowercase();
    let rest = trimmed.split_once("://").map(|(_, rest)| rest).unwrap_or(&trimmed);
    let rest = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = rest.rsplit('@').next().unwrap_or("").trim();
    host.to_string()
}

/// Splits a git remote URL into `(host[:port], path)`. SSH/git transports drop their port: an
/// SSH port such as 2222 is not the web/API port. http(s) keeps its port.
fn split_remote_url(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let (authority, path, keep_port) = if let Some((scheme, rest)) = url.split_once("://") {
        let rest = rest.split(['?', '#']).next()?;
        let (authority, path) = rest.split_once('/')?;
        let keep_port = match scheme.to_ascii_lowercase().as_str() {
            "https" | "http" => true,
            "ssh" | "git" => false,
            _ => return None,
        };
        (authority.to_string(), path.to_string(), keep_port)
    } else {
        // scp-like [user@]host:path; a bare host must not be a Windows drive letter.
        let rest = url.rsplit_once('@').map(|(_, rest)| rest).unwrap_or(url);
        let (host, path) = rest.split_once(':')?;
        let valid_scp_host = !host.is_empty()
            && !(host.len() == 1 && host.chars().all(|c| c.is_ascii_alphabetic()))
            && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !valid_scp_host {
            return None;
        }
        (host.to_string(), path.to_string(), false)
    };
    let mut host = authority.rsplit('@').next()?.trim().trim_end_matches(':').to_ascii_lowercase();
    if !keep_port {
        host = hostname_of(&host).to_string();
    }
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    let path = path.split(['?', '#']).next()?.trim().trim_matches('/').to_string();
    Some((host, path))
}

fn cleaned_project(path: &str) -> Option<String> {
    let project = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    let segments: Vec<&str> = project.split('/').filter(|part| !part.is_empty()).collect();
    if segments.len() < 2 {
        return None;
    }
    let valid = segments.iter().all(|segment| {
        *segment != "."
            && *segment != ".."
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
    });
    valid.then(|| segments.join("/"))
}

/// Any git remote whose URL names a host and a nested project path, before provider recognition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCandidate {
    pub host: String,
    pub project: String,
}

pub fn parse_remote_candidate(url: &str) -> Option<RemoteCandidate> {
    let (host, path) = split_remote_url(url)?;
    let project = cleaned_project(&path)?;
    Some(RemoteCandidate { host, project })
}

/// Recognizes labelled GitLab remotes (`gitlab.com`, `altssh.gitlab.com`, or any `gitlab` label).
pub fn parse_gitlab_remote(url: &str) -> Option<GitLabRemote> {
    let candidate = parse_remote_candidate(url)?;
    if !is_gitlab_hostname(hostname_of(&candidate.host)) {
        return None;
    }
    let host = if hostname_of(&candidate.host) == "altssh.gitlab.com" {
        "gitlab.com".into()
    } else {
        candidate.host
    };
    Some(GitLabRemote { host, project: candidate.project })
}

/// Hostnames `glab auth status` reports as signed in, used only to refine an unlabelled remote.
pub fn parse_auth_status_hosts(text: &str) -> Vec<String> {
    fn flush(
        current: &mut Option<String>,
        logged_in: &mut bool,
        api_host: &mut Option<String>,
        hosts: &mut Vec<String>,
    ) {
        if let Some(host) = current.take()
            && *logged_in
        {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
            if let Some(api) = api_host.take()
                && !api.is_empty()
                && !hosts.contains(&api)
            {
                hosts.push(api);
            }
        }
        *logged_in = false;
        *api_host = None;
    }
    let mut hosts: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    let mut logged_in = false;
    let mut api_host: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let unindented = raw.len() == raw.trim_start().len();
        let looks_host = unindented
            && !line.contains(|c: char| c.is_whitespace() || c == '/')
            && (line.contains('.') || line.contains(':'))
            && line
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
        if looks_host {
            flush(&mut current, &mut logged_in, &mut api_host, &mut hosts);
            current = Some(line.to_ascii_lowercase());
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if let Some((_, rest)) = lower.split_once("rest api endpoint:") {
            let api = normalize_host(rest);
            if !api.is_empty() {
                api_host = Some(api);
            }
            continue;
        }
        if current.is_some() {
            if lower.contains("logged in to")
                && lower.contains(" as ")
                && !lower.contains("not logged")
            {
                logged_in = true;
            }
        } else if let Some((_, rest)) = lower.split_once("logged in to ")
            && let Some((host, _)) = rest.split_once(" as ")
        {
            let host = normalize_host(host);
            if !host.is_empty() && !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    }
    flush(&mut current, &mut logged_in, &mut api_host, &mut hosts);
    hosts
}

#[derive(Clone, Debug)]
struct AuthCache {
    hosts: Vec<String>,
    checked_at: Instant,
    failure: Option<GlabFailure>,
}

/// Result of asking for authenticated hosts: hosts from the last successful probe (retained on
/// failure) plus the latest probe failure, if the latest probe did not succeed.
#[derive(Clone, Debug)]
pub(crate) struct AuthLookup {
    pub(crate) hosts: Vec<String>,
    pub(crate) failure: Option<GlabFailure>,
}

static AUTH_HOSTS_CACHE: Mutex<Option<AuthCache>> = Mutex::new(None);
static AUTH_REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
pub(crate) static AUTH_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn seed_auth_cache_for_test(hosts: Vec<String>, failure: Option<GlabFailure>) {
    *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(AuthCache { hosts, checked_at: Instant::now(), failure });
}

#[cfg(test)]
pub(crate) fn reset_auth_cache_for_test() {
    *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

#[cfg(test)]
fn wait_for_background_auth_refresh() {
    for _ in 0..400 {
        if !AUTH_REFRESH_IN_FLIGHT.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
/// Serializes probes so a stale background refresh can never overwrite a newer explicit one.
static AUTH_PROBE_LOCK: Mutex<()> = Mutex::new(());
type AuthRefreshHook = Box<dyn Fn() + Send + Sync>;
static AUTH_REFRESH_HOOK: Mutex<Option<AuthRefreshHook>> = Mutex::new(None);

/// Registers the host callback run when a background or explicit auth probe changes the cached
/// host list, so refreshed project identities can be pushed to connected clients.
pub(crate) fn set_auth_refresh_hook(hook: impl Fn() + Send + Sync + 'static) {
    *AUTH_REFRESH_HOOK.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
}

#[cfg(test)]
fn clear_auth_refresh_hook() {
    *AUTH_REFRESH_HOOK.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

fn notify_auth_refresh() {
    let guard = AUTH_REFRESH_HOOK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(hook) = guard.as_ref() {
        hook();
    }
}

const AUTH_TOKEN_ENV_VARS: [&str; 4] =
    ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN", "CI_JOB_TOKEN"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthProbeAttempt {
    args: Vec<String>,
    withhold: bool,
    pin_host: Option<String>,
}

/// Hosts found by a probe together with the classified failure, if any. A partial probe can
/// carry both so callers keep new hosts without forgetting an earlier cached set.
#[derive(Clone, Debug, Default)]
struct AuthProbeOutcome {
    hosts: Vec<String>,
    failure: Option<GlabFailure>,
}

impl AuthProbeOutcome {
    fn ok(hosts: Vec<String>) -> Self {
        Self { hosts, failure: None }
    }

    fn failed(failure: GlabFailure) -> Self {
        Self { hosts: Vec::new(), failure: Some(failure) }
    }
}

impl From<Result<Vec<String>, GlabFailure>> for AuthProbeOutcome {
    fn from(result: Result<Vec<String>, GlabFailure>) -> Self {
        match result {
            Ok(hosts) => Self::ok(hosts),
            Err(failure) => Self::failed(failure),
        }
    }
}

fn has_environment_token() -> bool {
    AUTH_TOKEN_ENV_VARS
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()))
}

/// Probe attempts in the reference discovery order: the current-host plain status first, then
/// `--all` for glab 1.79+ which only lists every host with that flag, then the default host by
/// name with its environment token kept (host-agnostic probes withhold the token).
#[cfg(test)]
fn auth_probe_attempts(has_env_token: bool, default_host: &str) -> Vec<AuthProbeAttempt> {
    auth_probe_attempts_for(has_env_token, default_host, None)
}

fn auth_probe_attempts_for(
    has_env_token: bool,
    default_host: &str,
    candidate_host: Option<&str>,
) -> Vec<AuthProbeAttempt> {
    let mut attempts = vec![
        AuthProbeAttempt {
            args: vec!["auth".to_string(), "status".to_string()],
            withhold: true,
            pin_host: None,
        },
        AuthProbeAttempt {
            args: vec!["auth".to_string(), "status".to_string(), "--all".to_string()],
            withhold: true,
            pin_host: None,
        },
    ];
    let host = default_host.trim();
    if has_env_token && !host.is_empty() {
        if host.contains(':') {
            // glab rejects ports in --hostname; pin the port-bearing target through GITLAB_HOST.
            attempts.push(AuthProbeAttempt {
                args: vec!["auth".to_string(), "status".to_string()],
                withhold: false,
                pin_host: Some(host.to_string()),
            });
        } else {
            attempts.push(AuthProbeAttempt {
                args: vec![
                    "auth".to_string(),
                    "status".to_string(),
                    "--hostname".to_string(),
                    host.to_string(),
                ],
                withhold: false,
                pin_host: None,
            });
        }
    }
    if let Some(candidate) = candidate_host.map(str::trim).filter(|host| !host.is_empty()) {
        let candidate = candidate.to_ascii_lowercase();
        if candidate.contains(':') {
            // glab rejects ports in --hostname; pin the candidate via GITLAB_HOST.
            attempts.push(AuthProbeAttempt {
                args: vec!["auth".to_string(), "status".to_string()],
                withhold: true,
                pin_host: Some(candidate),
            });
        } else {
            attempts.push(AuthProbeAttempt {
                args: vec![
                    "auth".to_string(),
                    "status".to_string(),
                    "--hostname".to_string(),
                    candidate,
                ],
                withhold: true,
                pin_host: None,
            });
        }
    }
    attempts
}

fn auth_attempt_envs(withhold: bool, pin_host: Option<&str>) -> Vec<(String, String)> {
    let mut envs: Vec<(String, String)> = if withhold {
        AUTH_TOKEN_ENV_VARS.iter().map(|name| (name.to_string(), String::new())).collect()
    } else {
        Vec::new()
    };
    if let Some(host) = pin_host {
        envs.push(("GITLAB_HOST".to_string(), host.to_string()));
    }
    envs
}

fn run_auth_probe(
    bin: &str,
    attempts: &[AuthProbeAttempt],
    deadline: Option<Instant>,
) -> AuthProbeOutcome {
    run_auth_probe_outcome(attempts, deadline, |args, withhold, pin_host, timeout| {
        let envs = auth_attempt_envs(withhold, pin_host);
        run_glab_command(bin, Path::new("."), args, &envs, None, true, timeout)
    })
}

fn unsupported_all_attempt(args: &[String], error: &GlabFailure) -> bool {
    if !args.iter().any(|arg| arg == "--all") || error.reason != "operation-failed" {
        return false;
    }
    let message = error.message.to_lowercase();
    message.contains("unknown flag")
        || message.contains("unrecognized flag")
        || message.contains("flag provided but not defined")
}

fn run_auth_probe_outcome(
    attempts: &[AuthProbeAttempt],
    deadline: Option<Instant>,
    mut run: impl FnMut(
        &[String],
        bool,
        Option<&str>,
        Duration,
    ) -> Result<(bool, String, String), GlabFailure>,
) -> AuthProbeOutcome {
    let mut last_error: Option<GlabFailure> = None;
    let mut found: Vec<String> = Vec::new();
    for attempt in attempts {
        let args = &attempt.args;
        let timeout = match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    last_error = Some(GlabFailure::new(
                        "timeout",
                        "The GitLab auth probe exceeded its time budget.",
                    ));
                    break;
                }
                (deadline - now).min(AUTH_STATUS_TIMEOUT)
            }
            None => AUTH_STATUS_TIMEOUT,
        };
        let result = run(args, attempt.withhold, attempt.pin_host.as_deref(), timeout);
        match result {
            Ok((success, stdout, stderr)) => {
                match auth_hosts_from_output(success, &stdout, &stderr) {
                    Ok(outcome) => {
                        for host in outcome.hosts {
                            if !found.contains(&host) {
                                found.push(host);
                            }
                        }
                        if let Some(error) = outcome.failure
                            && !unsupported_all_attempt(args, &error)
                        {
                            last_error = Some(error);
                        }
                    }
                    Err(error) => {
                        if !unsupported_all_attempt(args, &error) {
                            last_error = Some(error);
                        }
                    }
                }
            }
            Err(error) => {
                if !unsupported_all_attempt(args, &error) {
                    last_error = Some(error);
                }
            }
        }
    }
    AuthProbeOutcome { hosts: found, failure: last_error }
}

#[cfg(test)]
fn run_auth_probe_with(
    attempts: &[AuthProbeAttempt],
    deadline: Option<Instant>,
    mut run: impl FnMut(&[String], bool, Duration) -> Result<(bool, String, String), GlabFailure>,
) -> Result<Vec<String>, GlabFailure> {
    let outcome = run_auth_probe_outcome(attempts, deadline, |args, withhold, _, timeout| {
        run(args, withhold, timeout)
    });
    if !outcome.hosts.is_empty() {
        Ok(outcome.hosts)
    } else {
        match outcome.failure {
            Some(failure) => Err(failure),
            None => Ok(Vec::new()),
        }
    }
}

fn auth_status_hosts(
    bin: &str,
    deadline: Option<Instant>,
    candidate_host: Option<&str>,
) -> AuthProbeOutcome {
    let default_host = default_glab_host(&|key| std::env::var(key).ok());
    let attempts = auth_probe_attempts_for(has_environment_token(), &default_host, candidate_host);
    run_auth_probe(bin, &attempts, deadline)
}

/// Non-login failure markers in glab auth output (offline/denied/unauthorized/generic error).
fn auth_failure_text(text: &str) -> Option<String> {
    let mut failures: Vec<&str> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("not logged in") || lower.contains("logged in to ") {
            continue;
        }
        let failure = lower.contains("connection refused")
            || lower.contains("could not resolve host")
            || lower.contains("no such host")
            || lower.contains("network is unreachable")
            || lower.contains("network unreachable")
            || lower.contains("temporary failure in name resolution")
            || lower.contains("dial tcp")
            || lower.contains("no route to host")
            || lower.contains("tls handshake timeout")
            || lower.contains("connection timed out")
            || lower.contains("i/o timeout")
            || lower.contains("error connecting")
            || lower.contains("http 401")
            || lower.contains("401 unauthorized")
            || lower.contains("unauthorized")
            || lower.contains("bad credentials")
            || lower.contains("invalid token")
            || lower.contains("invalid_grant")
            || lower.contains("http 403")
            || lower.contains("403 forbidden")
            || lower.contains("forbidden")
            || lower.contains("insufficient permission")
            || lower.contains("access denied")
            || lower.contains("permission denied")
            || lower.contains("rate limit")
            || lower.contains("http 429")
            || lower.contains("429 too many")
            || lower.contains("error:")
            || lower.contains("error ")
            || lower.contains("fatal")
            || (lower.starts_with('✗') && !lower.contains("not logged in"));
        if failure {
            failures.push(line);
        }
    }
    (!failures.is_empty()).then(|| failures.join("\n"))
}

/// Interprets one `glab auth status` result. A failed process with no logged-in host block is a
/// classified probe failure (offline/denied/etc.) unless it is glab's genuine "not logged in"
/// answer; per-host failures alongside a logged-in host are also preserved.
fn auth_hosts_from_output(
    success: bool,
    stdout: &str,
    stderr: &str,
) -> Result<AuthProbeOutcome, GlabFailure> {
    let combined = format!("{stdout}\n{stderr}");
    let hosts = parse_auth_status_hosts(&combined);
    let failure = auth_failure_text(&combined).map(|text| classify_glab_failure("", &text));
    if !hosts.is_empty() {
        return Ok(AuthProbeOutcome { hosts, failure });
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    if success {
        return Ok(AuthProbeOutcome::ok(Vec::new()));
    }
    let lower = combined.to_lowercase();
    if lower.contains("not logged in") || lower.contains("not logged into any gitlab") {
        return Ok(AuthProbeOutcome::ok(Vec::new()));
    }
    Err(classify_glab_failure(stderr, stdout))
}

fn cache_fresh(cache: &AuthCache) -> bool {
    cache.checked_at.elapsed() < AUTH_CACHE_TTL
}

fn lookup_from_cache(cache: &AuthCache) -> AuthLookup {
    AuthLookup { hosts: cache.hosts.clone(), failure: cache.failure.clone() }
}

/// Merges a probe result into the cache. A failed probe retains the last successful host list so
/// a temporary timeout/offline/auth error never forgets a previously recognised self-managed host.
fn merge_auth_probe(
    previous: Option<&AuthCache>,
    result: AuthProbeOutcome,
) -> (AuthCache, AuthLookup, bool) {
    let previous_hosts = previous.map(|cache| cache.hosts.clone()).unwrap_or_default();
    let cache = match result.failure {
        None => AuthCache { hosts: result.hosts, checked_at: Instant::now(), failure: None },
        Some(failure) => {
            let mut hosts = previous_hosts.clone();
            for host in result.hosts {
                if !hosts.contains(&host) {
                    hosts.push(host);
                }
            }
            AuthCache { hosts, checked_at: Instant::now(), failure: Some(failure) }
        }
    };
    let changed = cache.hosts != previous_hosts;
    let lookup = lookup_from_cache(&cache);
    (cache, lookup, changed)
}

/// Authenticated GitLab hosts according to `glab auth status`, cached briefly. Only explicit
/// forge requests (off the host connection loop and outside the core lock) may block on this.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn authenticated_hosts_until(deadline: Option<Instant>) -> AuthLookup {
    authenticated_hosts_for_until(None, deadline)
}

/// Resolves authenticated hosts, ensuring an unlabelled candidate remote host is probed by name
/// (token withheld) even when a general probe or old glab without `--all` misses its login.
pub(crate) fn authenticated_hosts_for_until(
    candidate_host: Option<&str>,
    deadline: Option<Instant>,
) -> AuthLookup {
    let Some(candidate) =
        candidate_host.map(str::trim).filter(|host| !host.is_empty()).map(str::to_ascii_lowercase)
    else {
        let probe = || auth_status_hosts(&glab_bin(), deadline, None);
        return authenticated_hosts_impl_until(&probe, true, deadline);
    };
    let candidate_bare = hostname_of(&candidate).to_string();
    let (previous_hosts, previous_lookup, previous_fresh) = {
        let guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cache) = guard.as_ref() {
            if cache_fresh(cache)
                && cache.hosts.iter().any(|host| {
                    host.eq_ignore_ascii_case(&candidate)
                        || host.eq_ignore_ascii_case(&candidate_bare)
                })
            {
                return lookup_from_cache(cache);
            }
            (cache.hosts.clone(), lookup_from_cache(cache), cache_fresh(cache))
        } else {
            (Vec::new(), AuthLookup { hosts: Vec::new(), failure: None }, false)
        }
    };
    let probe = || {
        let mut outcome = auth_status_hosts(&glab_bin(), deadline, Some(&candidate));
        for host in &previous_hosts {
            if !outcome.hosts.iter().any(|known| known.eq_ignore_ascii_case(host)) {
                outcome.hosts.push(host.clone());
            }
        }
        let candidate_found = outcome.hosts.iter().any(|host| {
            host.eq_ignore_ascii_case(&candidate) || host.eq_ignore_ascii_case(&candidate_bare)
        });
        if previous_fresh && !candidate_found && outcome.failure.is_some() {
            // A cached probe result already explained the host; do not replace its classified
            // failure (or clean empty result) with a repeated candidate-probe failure.
            return AuthProbeOutcome {
                hosts: previous_lookup.hosts.clone(),
                failure: previous_lookup.failure.clone(),
            };
        }
        outcome
    };
    authenticated_hosts_impl_until(&probe, false, deadline)
}

/// Runs a probe without holding the cache lock, so hot-path readers never wait on it.
#[cfg(test)]
pub(crate) fn authenticated_hosts_with(
    probe: &dyn Fn() -> Result<Vec<String>, GlabFailure>,
) -> AuthLookup {
    let outcome = || AuthProbeOutcome::from(probe());
    authenticated_hosts_impl_until(&outcome, true, None)
}

#[cfg(test)]
fn authenticated_hosts_impl(probe: &dyn Fn() -> AuthProbeOutcome, use_cache: bool) -> AuthLookup {
    authenticated_hosts_impl_until(probe, use_cache, None)
}

fn lock_auth_probe_until(deadline: Option<Instant>) -> Option<std::sync::MutexGuard<'static, ()>> {
    loop {
        match AUTH_PROBE_LOCK.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(poison)) => return Some(poison.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                let Some(deadline) = deadline else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(2)));
            }
        }
    }
}

fn authenticated_hosts_impl_until(
    probe: &dyn Fn() -> AuthProbeOutcome,
    use_cache: bool,
    deadline: Option<Instant>,
) -> AuthLookup {
    if use_cache {
        let guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cache) = guard.as_ref()
            && cache_fresh(cache)
        {
            return lookup_from_cache(cache);
        }
    }
    let Some(_probe) = lock_auth_probe_until(deadline) else {
        let guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        let hosts = guard.as_ref().map(|cache| cache.hosts.clone()).unwrap_or_default();
        return AuthLookup {
            hosts,
            failure: Some(GlabFailure::new(
                "timeout",
                "The GitLab auth probe exceeded its time budget.",
            )),
        };
    };
    if use_cache {
        let guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cache) = guard.as_ref()
            && cache_fresh(cache)
        {
            return lookup_from_cache(cache);
        }
    }
    AUTH_REFRESH_IN_FLIGHT.store(true, Ordering::SeqCst);
    let result = probe();
    let changed = {
        let mut guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        let (cache, _, changed) = merge_auth_probe(guard.as_ref(), result);
        *guard = Some(cache);
        changed
    };
    AUTH_REFRESH_IN_FLIGHT.store(false, Ordering::SeqCst);
    if changed {
        notify_auth_refresh();
    }
    let guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    guard.as_ref().map(lookup_from_cache).unwrap_or(AuthLookup { hosts: Vec::new(), failure: None })
}

/// Non-blocking variant for hot paths (project summaries, local Git status): returns the cached
/// hosts (possibly stale/empty) and starts one background refresh when the cache is cold or old.
pub(crate) fn cached_authenticated_hosts() -> Vec<String> {
    let (hosts, fresh) = {
        let guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            Some(cache) => (cache.hosts.clone(), cache_fresh(cache)),
            None => (Vec::new(), false),
        }
    };
    if !fresh && !AUTH_REFRESH_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        std::thread::spawn(|| {
            let _probe = AUTH_PROBE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            let still_fresh = {
                let guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
                guard.as_ref().is_some_and(cache_fresh)
            };
            if still_fresh {
                AUTH_REFRESH_IN_FLIGHT.store(false, Ordering::SeqCst);
                return;
            }
            let result = auth_status_hosts(&glab_bin(), None, None);
            let changed = {
                let mut guard = AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
                let (cache, _, changed) = merge_auth_probe(guard.as_ref(), result);
                *guard = Some(cache);
                changed
            };
            AUTH_REFRESH_IN_FLIGHT.store(false, Ordering::SeqCst);
            if changed {
                notify_auth_refresh();
            }
        });
    }
    hosts
}

/// An unlabelled remote whose host `glab auth status` reports as signed in becomes GitLab.
pub fn refine_unknown_remote(
    candidate: &RemoteCandidate,
    authenticated: &[String],
) -> Option<GitLabRemote> {
    if is_gitlab_hostname(hostname_of(&candidate.host)) {
        return None;
    }
    let hostname = hostname_of(&candidate.host);
    let known = authenticated.iter().any(|entry| {
        entry.eq_ignore_ascii_case(&candidate.host) || entry.eq_ignore_ascii_case(hostname)
    });
    known.then(|| GitLabRemote { host: candidate.host.clone(), project: candidate.project.clone() })
}

/// The configured remotes of a checkout as `(name, url)` pairs.
pub fn git_remotes(root: &Path) -> Result<Vec<(String, String)>, String> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let (ok, raw) =
        git_support::run_git(root, &["config", "--get-regexp", r"^remote\..*\.url$"], true)?;
    if !ok || raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut remotes = Vec::new();
    for line in raw.lines() {
        let Some((key, value)) = line.trim().split_once(' ') else { continue };
        let Some(name) = key.strip_prefix("remote.").and_then(|rest| rest.strip_suffix(".url"))
        else {
            continue;
        };
        remotes.push((name.to_string(), value.to_string()));
    }
    Ok(remotes)
}

/// The project's GitLab remote with the remote name it was found under. A labelled remote is
/// used directly; `glab auth status` is consulted only when an unlabelled candidate could win
/// (an unlabelled `origin`, or no labelled remote at all), so ordinary checkouts never spawn it.
/// Probe failures keep the last known hosts and return the classified failure if no labelled
/// remote can answer.
fn gitlab_remote_named_resolved(
    root: &Path,
    deadline: Option<Instant>,
) -> Result<Option<(String, GitLabRemote)>, GlabFailure> {
    let remotes = git_remotes(root).map_err(|message| GlabFailure::new("git-error", &message))?;
    if remotes.is_empty() {
        return Ok(None);
    }
    let mut entries: Vec<(String, Option<GitLabRemote>, Option<RemoteCandidate>)> = Vec::new();
    for (name, url) in remotes {
        if crate::github::parse_github_remote(&url).is_some() {
            continue;
        }
        if let Some(remote) = parse_gitlab_remote(&url) {
            entries.push((name, Some(remote), None));
        } else if let Some(candidate) = parse_remote_candidate(&url) {
            entries.push((name, None, Some(candidate)));
        }
    }
    let origin = entries.iter().find(|(name, _, _)| name == "origin");
    if let Some((name, Some(remote), _)) = origin {
        return Ok(Some((name.clone(), remote.clone())));
    }
    if let Some((name, None, Some(candidate))) = origin {
        let lookup = authenticated_hosts_for_until(Some(&candidate.host), deadline);
        if let Some(remote) = refine_unknown_remote(candidate, &lookup.hosts) {
            return Ok(Some((name.clone(), remote)));
        }
    }
    if let Some((name, remote)) = entries
        .iter()
        .find(|(_, remote, _)| remote.is_some())
        .and_then(|(name, remote, _)| remote.clone().map(|remote| (name.clone(), remote)))
    {
        return Ok(Some((name, remote)));
    }
    let mut candidate_failure: Option<GlabFailure> = None;
    for (name, _, candidate) in &entries {
        if let Some(candidate) = candidate {
            let lookup = authenticated_hosts_for_until(Some(&candidate.host), deadline);
            if let Some(remote) = refine_unknown_remote(candidate, &lookup.hosts) {
                return Ok(Some((name.clone(), remote)));
            }
            if candidate_failure.is_none() {
                candidate_failure = lookup.failure;
            }
        }
    }
    if let Some(failure) = candidate_failure {
        return Err(failure);
    }
    Ok(None)
}

#[cfg(test)]
pub fn gitlab_remote_named_for(root: &Path) -> Result<Option<(String, GitLabRemote)>, String> {
    gitlab_remote_named_resolved(root, None).map_err(|failure| failure.message)
}

/// The project's GitLab remote (labelled, or refined by `glab auth status`), preferring `origin`.
#[cfg(test)]
pub fn gitlab_remote_for(root: &Path) -> Result<Option<GitLabRemote>, String> {
    Ok(gitlab_remote_named_for(root)?.map(|(_, remote)| remote))
}

/// Provider metadata for a refined GitLab remote, shared with local Git status.
pub fn provider_info(remote: &GitLabRemote) -> Value {
    let hostname = hostname_of(&remote.host).to_ascii_lowercase();
    let name = if hostname == "gitlab.com" { "GitLab" } else { "GitLab Self-Hosted" };
    json!({
        "kind": "gitlab",
        "name": name,
        "baseUrl": format!("https://{}", remote.host),
    })
}

/// Local Git status provider metadata for a GitLab remote URL (labelled or authenticated).
pub fn provider_for_remote_url(url: &str) -> Option<Value> {
    if let Some(remote) = parse_gitlab_remote(url) {
        return Some(provider_info(&remote));
    }
    if crate::github::parse_github_remote(url).is_some() {
        return None;
    }
    let candidate = parse_remote_candidate(url)?;
    let remote = refine_unknown_remote(&candidate, &cached_authenticated_hosts())?;
    Some(provider_info(&remote))
}

/// A repository identity for a GitLab remote, in the shape the T3 UI reads. The canonical key is
/// per host and full project path (nested groups included), so two hosts or two groups never
/// collapse into one repository.
pub fn repository_identity_for(root: &Path, remote: &GitLabRemote) -> Value {
    let segments: Vec<&str> = remote.project.split('/').collect();
    let owner = segments.first().copied().unwrap_or("");
    let name = segments.last().copied().unwrap_or("");
    json!({
        "canonicalKey": format!("{}/{}", remote.host.to_lowercase(), remote.project.to_lowercase()),
        "webUrl": format!("https://{}/{}", remote.host, remote.project),
        "rootPath": root.display().to_string(),
        "displayName": remote.project,
        "provider": "gitlab",
        "owner": owner,
        "name": name,
        "locator": {},
    })
}

fn glab_bin() -> String {
    std::env::var("HELMR_GLAB_BIN").unwrap_or_else(|_| "glab".into())
}

/// Redacts credential-looking material from CLI text before it can become an error message.
/// Character-safe: non-ASCII text at any offset is preserved without slicing inside a character.
fn redact(text: &str) -> String {
    const TOKEN_PREFIXES: &[&str] = &[
        "glpat-",
        "gldt-",
        "glft-",
        "gloas-",
        "glrt-",
        "glcbt-",
        "glptt-",
        "glsoat-",
        "glab_",
        "gr1348941",
    ];
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        let head: String = chars[at..chars.len().min(at + 16)].iter().collect();
        let head_lower = head.to_ascii_lowercase();
        if let Some(prefix) = TOKEN_PREFIXES.iter().find(|prefix| head_lower.starts_with(**prefix))
        {
            out.push_str("[redacted]");
            at += prefix.chars().count();
            while at < chars.len()
                && !chars[at].is_whitespace()
                && !matches!(chars[at], '"' | '\'' | ',' | ')' | ']' | '}')
            {
                at += 1;
            }
            continue;
        }
        if head.starts_with("://") {
            let after: String = chars[at + 3..chars.len().min(at + 3 + 200)].iter().collect();
            let end = after.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(after.len());
            let authority = &after[..end];
            if let Some((_, host)) = authority.split_once('@') {
                out.push_str("://[redacted]@");
                out.push_str(host);
                at += 3 + authority.chars().count();
                continue;
            }
        }
        let secret_marks = [
            "bearer ",
            "basic ",
            "token=",
            "token:",
            "private_token=",
            "private_token:",
            "private-token=",
            "private-token:",
            "job-token=",
            "job-token:",
            "access_token=",
            "access_token:",
        ];
        if let Some(mark) = secret_marks.iter().find(|mark| head_lower.starts_with(**mark)) {
            let keep = mark.chars().count();
            out.extend(chars[at..at + keep].iter());
            at += keep;
            // "Header: value" keeps the space before the redacted value.
            let spaces_start = at;
            while at < chars.len() && chars[at] == ' ' {
                at += 1;
            }
            out.extend(chars[spaces_start..at].iter());
            out.push_str("[redacted]");
            while at < chars.len()
                && !chars[at].is_whitespace()
                && !matches!(chars[at], '&' | '"' | '\'' | ',' | ')' | ']' | '}')
            {
                at += 1;
            }
            continue;
        }
        let ch = chars[at];
        out.push(if ch.is_control() { ' ' } else { ch });
        at += 1;
    }
    out
}

fn classify_glab_failure(stderr: &str, stdout: &str) -> GlabFailure {
    let detail = if stderr.trim().is_empty() { stdout } else { stderr };
    let lower = detail.to_lowercase();
    if lower.contains("not logged in")
        || lower.contains("glab auth login")
        || lower.contains("authentication")
        || lower.contains("unauthorized")
        || lower.contains("bad credentials")
        || lower.contains("invalid token")
        || lower.contains("invalid_grant")
        || lower.contains("http 401")
        || lower.contains("401 unauthorized")
    {
        return GlabFailure::new(
            "cli-unauthenticated",
            "The GitLab CLI (glab) is not signed in for this host. Run `glab auth login`.",
        );
    }
    if lower.contains("http 403")
        || lower.contains("403 forbidden")
        || lower.contains("forbidden")
        || lower.contains("insufficient permission")
        || lower.contains("access denied")
        || lower.contains("permission denied")
    {
        return GlabFailure::new(
            "denied",
            "GitLab denied this read for the signed-in account (HTTP 403).",
        );
    }
    if lower.contains("rate limit") || lower.contains("http 429") || lower.contains("429 too many")
    {
        return GlabFailure::new("rate-limited", "GitLab rate limit was reached. Try again later.");
    }
    if lower.contains("could not resolve host")
        || lower.contains("no such host")
        || lower.contains("connection refused")
        || lower.contains("network is unreachable")
        || lower.contains("network unreachable")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("dial tcp")
        || lower.contains("no route to host")
        || lower.contains("tls handshake timeout")
        || lower.contains("connection timed out")
        || lower.contains("i/o timeout")
        || lower.contains("error connecting to")
    {
        return GlabFailure::new(
            "offline",
            "Could not reach the GitLab host. Check the network connection and try again.",
        );
    }
    if lower.contains("project not found")
        || lower.contains("404 not found")
        || lower.contains("http 404")
        || lower.contains("resource not found")
        || lower.contains("not found")
    {
        return GlabFailure::new("not-found", "The GitLab project or item was not found.");
    }
    if detail.trim().is_empty() {
        return GlabFailure::new("operation-failed", "The GitLab CLI command failed.");
    }
    let cleaned = trim_message(&redact(detail));
    if cleaned.is_empty() {
        return GlabFailure::new("operation-failed", "The GitLab CLI command failed.");
    }
    GlabFailure::new("operation-failed", &format!("The GitLab CLI command failed: {cleaned}"))
}

/// The `glab api` argv for one host-pinned read. `--hostname` is always explicit for a bare
/// hostname, including `gitlab.com`; a host with a port is pinned through `GITLAB_HOST` because
/// glab rejects ports in `--hostname`. Only GET is used unless a read-only GraphQL POST asks for
/// `--method POST` with its query on stdin.
pub fn api_argv(host: &str, path: &str) -> Vec<String> {
    let mut args = vec!["api".to_string()];
    if !host.contains(':') {
        args.push("--hostname".into());
        args.push(host.to_ascii_lowercase());
    }
    args.push(path.into());
    args
}

fn default_glab_host(get: &dyn Fn(&str) -> Option<String>) -> String {
    get("GITLAB_HOST")
        .map(|value| normalize_host(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "gitlab.com".into())
}

/// Environment overrides for one glab call: the target host is pinned via `GITLAB_HOST`, and the
/// process-wide token variables (which glab applies to its default host) are cleared whenever the
/// target host is not that default, so one host's environment token never reaches another host.
fn glab_child_env(host: &str, get: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let target = normalize_host(host);
    let default = default_glab_host(get);
    let mut envs = vec![("GITLAB_HOST".to_string(), target.clone())];
    if target != default {
        for name in ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN", "CI_JOB_TOKEN"] {
            envs.push((name.to_string(), String::new()));
        }
        envs.push(("GLAB_ENABLE_CI_AUTOLOGIN".into(), "false".into()));
    }
    envs
}

/// Reads a pipe to EOF, keeping at most `cap` bytes and reporting whether more arrived. The
/// rest is drained so the child never dies on a broken pipe (which would hide the cap hit).
fn read_capped(reader: &mut dyn Read, cap: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut overflow = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(buf.len());
                if n > room {
                    overflow = true;
                }
                if room > 0 {
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
    }
    (buf, overflow)
}

fn run_glab_command(
    bin: &str,
    cwd: &Path,
    args: &[String],
    envs: &[(String, String)],
    stdin_text: Option<&str>,
    allow_nonzero: bool,
    timeout: Duration,
) -> Result<(bool, String, String), GlabFailure> {
    let mut command = Command::new(bin);
    command
        .args(args)
        .current_dir(if cwd.is_dir() { cwd } else { Path::new(".") })
        .stdin(if stdin_text.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GLAB_CHECK_UPDATE", "false");
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            GlabFailure::new(
                "cli-missing",
                "The GitLab CLI (glab) is not installed or not on PATH for helmr-host.",
            )
        } else {
            GlabFailure::new("operation-failed", &format!("Could not run glab: {error}"))
        }
    })?;
    if let Some(text) = stdin_text
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(text.as_bytes());
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_rx = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut overflow = false;
        if let Some(mut stream) = stdout {
            (buf, overflow) = read_capped(&mut stream, MAX_GLAB_STDOUT);
        }
        (buf, overflow)
    });
    let err_rx = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut stream) = stderr {
            (buf, _) = read_capped(&mut stream, MAX_GLAB_STDERR);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GlabFailure::new("timeout", "The GitLab CLI command timed out."));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GlabFailure::new(
                    "operation-failed",
                    &format!("glab could not be waited on: {error}"),
                ));
            }
        }
    };
    let (stdout, stdout_overflow) = out_rx.join().unwrap_or_default();
    let stderr = err_rx.join().unwrap_or_default();
    finish_glab_output(status.success(), stdout, stdout_overflow, stderr, allow_nonzero)
}

/// Applies the output cap before any exit-status classification: a child that died because its
/// pipe filled is still an oversized answer, not an ordinary command failure.
fn finish_glab_output(
    success: bool,
    stdout: Vec<u8>,
    stdout_overflow: bool,
    stderr: Vec<u8>,
    allow_nonzero: bool,
) -> Result<(bool, String, String), GlabFailure> {
    if stdout_overflow || stdout.len() > MAX_GLAB_STDOUT {
        return Err(GlabFailure::new(
            "output-too-large",
            "The GitLab CLI answer exceeded the 8 MiB limit.",
        ));
    }
    let out = String::from_utf8_lossy(&stdout).into_owned();
    let err = String::from_utf8_lossy(&stderr).into_owned();
    if !success && !allow_nonzero {
        return Err(classify_glab_failure(&err, &out));
    }
    Ok((success, out, err))
}

/// One read request to `glab api`: path, optional method (used only for the read-only GraphQL
/// list-state query), and optional JSON body for stdin.
#[derive(Clone, Copy)]
struct GlabRequest<'a> {
    path: &'a str,
    method: Option<&'a str>,
    stdin: Option<&'a str>,
    /// Ask `glab api` to include HTTP status/headers before the body (`--include`).
    include_headers: bool,
    /// Time left in the current forge operation; the process runner never outlives it.
    remaining: Option<Duration>,
}

impl<'a> GlabRequest<'a> {
    fn get(path: &'a str) -> Self {
        Self { path, method: None, stdin: None, include_headers: false, remaining: None }
    }
}

fn api_request_args(host: &str, request: &GlabRequest) -> Vec<String> {
    let mut args = api_argv(host, request.path);
    if let Some(method) = request.method {
        args.push("--method".into());
        args.push(method.into());
    }
    if request.stdin.is_some() {
        args.push("--input".into());
        args.push("-".into());
        args.push("--header".into());
        args.push("Content-Type: application/json".into());
    }
    if request.include_headers {
        args.push("--include".into());
    }
    args
}

fn run_glab_with(
    bin: &str,
    cwd: &Path,
    host: &str,
    request: &GlabRequest,
) -> Result<String, GlabFailure> {
    let timeout = match request.remaining {
        Some(remaining) if remaining.is_zero() => {
            return Err(GlabFailure::new("timeout", "The GitLab read exceeded its time budget."));
        }
        Some(remaining) => remaining.min(GLAB_TIMEOUT),
        None => GLAB_TIMEOUT,
    };
    let args = api_request_args(host, request);
    let envs = glab_child_env(host, &|key| std::env::var(key).ok());
    let (ok, stdout, stderr) =
        run_glab_command(bin, cwd, &args, &envs, request.stdin, false, timeout)?;
    if !ok {
        return Err(classify_glab_failure(&stderr, &stdout));
    }
    Ok(stdout)
}

type Runner<'a> = dyn Fn(&Path, &str, &GlabRequest) -> Result<String, GlabFailure> + Sync + 'a;

fn run_glab(root: &Path, host: &str, request: &GlabRequest) -> Result<String, GlabFailure> {
    run_glab_with(&glab_bin(), root, host, request)
}

/// One forge read's time budget. Independent endpoint reads share it and run in parallel, so the
/// whole operation settles below the shim's host-call timeout and returns a classified timeout.
struct ForgeCtx<'a> {
    run: &'a Runner<'a>,
    deadline: Instant,
}

impl<'a> ForgeCtx<'a> {
    fn new(run: &'a Runner<'a>, timeout: Duration) -> Self {
        Self { run, deadline: Instant::now() + timeout }
    }

    fn remaining(&self) -> Result<Duration, GlabFailure> {
        let now = Instant::now();
        if now >= self.deadline {
            Err(GlabFailure::new("timeout", "The GitLab read exceeded its time budget."))
        } else {
            Ok(self.deadline - now)
        }
    }

    fn call(&self, root: &Path, host: &str, request: &GlabRequest) -> Result<String, GlabFailure> {
        let remaining = self.remaining()?;
        let adjusted = GlabRequest { remaining: Some(remaining), ..*request };
        let result = (self.run)(root, host, &adjusted);
        match result {
            Ok(value) => {
                self.remaining()?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    fn get(&self, root: &Path, host: &str, path: &str) -> Result<String, GlabFailure> {
        self.call(root, host, &GlabRequest::get(path))
    }
}

fn parse_json(raw: &str, what: &str) -> Result<Value, GlabFailure> {
    serde_json::from_str(raw).map_err(|_| {
        GlabFailure::new("operation-failed", &format!("glab {what} returned invalid JSON."))
    })
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

fn as_str(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

struct ResolvedProject {
    project: Project,
    remote: GitLabRemote,
    remote_name: String,
    root: PathBuf,
}

fn resolve_projects(
    projects: &[Project],
    request: &Value,
    deadline: Option<Instant>,
) -> (Vec<ResolvedProject>, Vec<Value>) {
    let selected = match deadline {
        Some(deadline) => forge::selected_projects_until(projects, request, deadline),
        None => forge::selected_projects(projects, request),
    };
    let mut resolved = Vec::new();
    let mut errors = Vec::new();
    for project in selected {
        let root = project.root_path();
        let (remote_name, remote) = match gitlab_remote_named_resolved(&root, deadline) {
            Ok(Some((name, remote))) => (name, remote),
            Ok(None) => {
                errors.push(json!({
                    "projectId": project.id,
                    "projectTitle": project.title,
                    "provider": "gitlab",
                    "host": "",
                    "reason": "no-gitlab-remote",
                    "message": "No GitLab remote is configured for this project.",
                }));
                continue;
            }
            Err(failure) => {
                errors.push(json!({
                    "projectId": project.id,
                    "projectTitle": project.title,
                    "provider": "gitlab",
                    "host": "",
                    "reason": failure.reason,
                    "message": failure.message,
                }));
                continue;
            }
        };
        resolved.push(ResolvedProject { project, remote, remote_name, root });
    }
    (resolved, errors)
}

fn project_payload(resolved: &ResolvedProject) -> Value {
    json!({
        "projectId": resolved.project.id,
        "projectTitle": resolved.project.title,
        "workspaceRoot": resolved.project.workspace_root,
        "repository": resolved.remote.project,
        "host": resolved.remote.host,
        "provider": "gitlab",
        "remoteName": resolved.remote_name,
    })
}

fn failure_response(error: GlabFailure) -> Value {
    let mut value = error.value();
    value["ok"] = json!(false);
    value
}

fn target_failure(reason: &str, message: &str) -> Value {
    json!({ "ok": false, "reason": reason, "message": message })
}

fn requested_number(request: &Value) -> Option<u64> {
    request.get("number").and_then(Value::as_u64).or_else(|| {
        request
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .and_then(|key| key.trim_start_matches('#').trim_start_matches('!').parse().ok())
    })
}

/// Explicit target repository from an issue link (`scope`) or pull-request link (`repository`).
fn explicit_repository(request: &Value) -> Option<String> {
    ["repository", "scope"].iter().find_map(|key| {
        request
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn explicit_target_host(request: &Value) -> Option<String> {
    request
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_ascii_lowercase)
}

fn find_target(
    projects: &[Project],
    request: &Value,
    deadline: Option<Instant>,
) -> Result<(ResolvedProject, u64), Value> {
    let number = requested_number(request).ok_or_else(|| {
        target_failure("invalid-request", "Missing merge request or issue number.")
    })?;
    let project_id = request.get("projectId").and_then(Value::as_str).unwrap_or("");
    let wanted_repo = explicit_repository(request);
    let wanted_host = explicit_target_host(request);
    let mut pool: Vec<Project> = if !project_id.is_empty() {
        projects.iter().filter(|p| p.id == project_id).cloned().collect()
    } else {
        projects.iter().filter(|p| p.archived_at.is_none()).cloned().collect()
    };
    if pool.is_empty() && !project_id.is_empty() {
        return Err(target_failure("not-found", "No project with this id was found."));
    }
    // Without an explicit project, prefer a project whose own remote is the requested repository.
    if project_id.is_empty()
        && let Some(repo) = &wanted_repo
    {
        pool.sort_by_key(|project| {
            !gitlab_remote_named_resolved(&project.root_path(), deadline)
                .ok()
                .flatten()
                .is_some_and(|(_, remote)| remote.project.eq_ignore_ascii_case(repo))
        });
    }
    let mut last_error: Option<Value> = None;
    for project in pool {
        let root = project.root_path();
        let (remote_name, mut remote) = match gitlab_remote_named_resolved(&root, deadline) {
            Ok(Some(found)) => found,
            Ok(None) => {
                last_error = Some(target_failure(
                    "no-gitlab-remote",
                    "No GitLab remote is configured for this project.",
                ));
                continue;
            }
            Err(failure) => {
                last_error = Some(target_failure(&failure.reason, &failure.message));
                continue;
            }
        };
        if let Some(host) = &wanted_host
            && !remote.host.eq_ignore_ascii_case(host)
        {
            last_error = Some(target_failure(
                "host-mismatch",
                "The requested host does not match this project's GitLab remote.",
            ));
            continue;
        }
        // An explicit link scope/repository names the sibling project while this checkout keeps
        // supplying the checkout root and glab auth for the same host.
        if let Some(repo) = &wanted_repo {
            remote.project = repo.clone();
        }
        return Ok((ResolvedProject { project, remote, remote_name, root }, number));
    }
    Err(last_error.unwrap_or_else(|| {
        target_failure("no-gitlab-remote", "No project with a matching GitLab remote was found.")
    }))
}

fn map_state(value: Option<&str>, fallback: &str) -> String {
    match value.unwrap_or(fallback).to_ascii_lowercase().as_str() {
        "open" | "opened" => "open".into(),
        "closed" => "closed".into(),
        "merged" => "merged".into(),
        "all" => "all".into(),
        other => other.to_string(),
    }
}

/// GitLab pipeline status (plus GitHub-style values used by fixtures) to the one word the T3
/// check list reads.
fn pipeline_conclusion(status: &str) -> &'static str {
    match status.to_ascii_lowercase().as_str() {
        "success" => "SUCCESS",
        "failed" | "failure" | "error" => "FAILURE",
        "canceled" | "cancelled" => "CANCELLED",
        "skipped" | "neutral" => "SKIPPED",
        "action_required" => "ACTION_REQUIRED",
        "manual" => "NEUTRAL",
        "running" | "pending" | "created" | "preparing" | "waiting_for_resource" | "scheduled" => {
            "PENDING"
        }
        _ => "PENDING",
    }
}

fn pipeline_check(mr: &Value) -> Option<Value> {
    let pipeline = mr.get("head_pipeline")?;
    if !pipeline.is_object() {
        return None;
    }
    let id = pipeline.get("id").and_then(Value::as_u64).unwrap_or(0);
    let status = as_str(pipeline, "status");
    let name = pipeline
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Pipeline #{id}"));
    Some(json!({
        "name": name,
        "state": pipeline_conclusion(&status),
        "description": if status.is_empty() { Value::Null } else { json!(status) },
        "detailsUrl": pipeline.get("web_url").and_then(Value::as_str),
    }))
}

fn mergeability(mr: &Value) -> &'static str {
    if mr.get("has_conflicts").and_then(Value::as_bool) == Some(true) {
        return "CONFLICTING";
    }
    let detailed = as_str(mr, "detailed_merge_status").to_ascii_lowercase();
    if detailed == "conflict" || detailed == "need_rebase" {
        return "CONFLICTING";
    }
    if detailed == "mergeable" {
        return "MERGEABLE";
    }
    match as_str(mr, "merge_status").to_ascii_lowercase().as_str() {
        "can_be_merged" => "MERGEABLE",
        "cannot_be_merged" | "cannot_be_merged_recheck" => "CONFLICTING",
        _ => "UNKNOWN",
    }
}

fn normalized_labels(mr: &Value) -> Vec<Value> {
    mr.get("labels")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| match label {
                    Value::String(name) => Some(json!({ "name": name, "color": Value::Null })),
                    Value::Object(map) => {
                        let name = map.get("name").and_then(Value::as_str)?;
                        Some(json!({
                            "name": name,
                            "color": map.get("color").and_then(Value::as_str),
                        }))
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

const MIN_GITLAB_SEARCH_LEN: usize = 3;

/// Exact issue/MR number from `5`, `#5` or `!5`.
fn query_iid(query: &str) -> Option<u64> {
    let trimmed = query.trim();
    let digits = trimmed.strip_prefix('#').or_else(|| trimmed.strip_prefix('!')).unwrap_or(trimmed);
    if digits.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// GitLab's search index does not answer queries shorter than three characters and never matches
/// an IID through `search`, so those read the unsearched page and are narrowed here.
fn needs_local_query(query: &str) -> bool {
    query.chars().count() < MIN_GITLAB_SEARCH_LEN || query_iid(query).is_some()
}

fn matches_short_query(value: &Value, query: &str) -> bool {
    if let Some(iid) = query_iid(query) {
        return value.get("iid").and_then(Value::as_u64) == Some(iid);
    }
    let needle = query.to_lowercase();
    let in_field = |field: &str| {
        value
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|text| text.to_lowercase().contains(&needle))
    };
    in_field("title") || in_field("description")
}

fn normalized_people(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .map(|people| {
            people
                .iter()
                .filter_map(|person| {
                    let login = person.get("username").and_then(Value::as_str)?;
                    Some(json!({
                        "login": login,
                        "name": person.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn normalized_author(mr: &Value) -> Value {
    match mr.get("author") {
        Some(author) => json!({
            "login": author.get("username").and_then(Value::as_str).unwrap_or("ghost"),
            "name": author.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
        }),
        None => json!({ "login": "ghost", "name": Value::Null }),
    }
}

fn normalize_pr_item(mr: &Value) -> Value {
    let state = as_str(mr, "state").to_ascii_uppercase();
    let draft = mr.get("draft").and_then(Value::as_bool).unwrap_or(false)
        || mr.get("work_in_progress").and_then(Value::as_bool).unwrap_or(false);
    let mut checks = Vec::new();
    if let Some(check) = pipeline_check(mr) {
        checks.push(check);
    }
    json!({
        "number": mr.get("iid").and_then(Value::as_u64).unwrap_or(0),
        "title": mr.get("title").and_then(Value::as_str).unwrap_or(""),
        "url": mr.get("web_url").and_then(Value::as_str).unwrap_or(""),
        "author": normalized_author(mr),
        "headRefName": mr.get("source_branch").and_then(Value::as_str).unwrap_or(""),
        "baseRefName": mr.get("target_branch").and_then(Value::as_str).unwrap_or(""),
        "state": match state.as_str() {
            "MERGED" => "MERGED",
            "CLOSED" => "CLOSED",
            _ => "OPEN",
        },
        "isDraft": draft,
        "mergeable": mergeability(mr),
        "additions": 0,
        "deletions": 0,
        "createdAt": mr.get("created_at").and_then(Value::as_str).unwrap_or(""),
        "updatedAt": mr.get("updated_at").and_then(Value::as_str).unwrap_or(""),
        "labels": normalized_labels(mr),
        "reviewDecision": Value::Null,
        "statusCheckRollup": checks,
    })
}

fn pr_checks_state(item: &Value) -> Option<&'static str> {
    let checks = item.get("statusCheckRollup").and_then(Value::as_array)?;
    if checks.is_empty() {
        return None;
    }
    let mut pending = false;
    let mut passed = false;
    for check in checks {
        let status = check
            .get("state")
            .or_else(|| check.get("conclusion"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        match status.as_str() {
            "SUCCESS" | "COMPLETED" => passed = true,
            "NEUTRAL" | "SKIPPED" => {}
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" => {
                return Some("failing");
            }
            _ => pending = true,
        }
    }
    if pending {
        Some("pending")
    } else if passed {
        Some("passing")
    } else {
        None
    }
}

fn pr_matches_filters(item: &Value, filters: &Value) -> bool {
    let is_draft = item.get("isDraft").and_then(Value::as_bool).unwrap_or(false);
    if let Some(draft) = filters.get("draft").and_then(Value::as_str) {
        match draft {
            "only" if !is_draft => return false,
            "hide" if is_draft => return false,
            _ => {}
        }
    }
    if let Some(author) = filters.get("author").and_then(Value::as_str) {
        let login =
            item.get("author").and_then(|a| a.get("login")).and_then(Value::as_str).unwrap_or("");
        if !login.eq_ignore_ascii_case(author) {
            return false;
        }
    }
    let labels: Vec<String> = item
        .get("labels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|label| label.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(groups) = filters.get("labels").and_then(Value::as_array) {
        for group in groups {
            let wanted: Vec<&str> = group
                .as_array()
                .map(|g| g.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !wanted.is_empty()
                && !wanted
                    .iter()
                    .any(|want| labels.iter().any(|name| name.eq_ignore_ascii_case(want)))
            {
                return false;
            }
        }
    }
    for excluded in string_list(filters.get("excludedLabels")) {
        if labels.iter().any(|name| name.eq_ignore_ascii_case(&excluded)) {
            return false;
        }
    }
    if let Some(review) = filters.get("review").and_then(Value::as_str) {
        let decision = item.get("reviewDecision").and_then(Value::as_str).unwrap_or("");
        let want = match review {
            "approved" => "APPROVED",
            "changes-requested" => "CHANGES_REQUESTED",
            "review-required" => "REVIEW_REQUIRED",
            "none" => "",
            _ => return true,
        };
        if review == "none" {
            if decision == "APPROVED"
                || decision == "CHANGES_REQUESTED"
                || decision == "REVIEW_REQUIRED"
            {
                return false;
            }
        } else if decision != want {
            return false;
        }
    }
    if let Some(checks) = filters.get("checks").and_then(Value::as_str) {
        let actual = pr_checks_state(item);
        let want = match checks {
            "passing" => Some("passing"),
            "failing" => Some("failing"),
            "pending" => Some("pending"),
            _ => None,
        };
        if want.is_some() && actual != want {
            return false;
        }
    }
    true
}

fn viewer_username(ctx: &ForgeCtx, root: &Path, host: &str) -> Result<String, GlabFailure> {
    let raw = ctx.get(root, host, "user")?;
    let value = parse_json(&raw, "user")?;
    value
        .get("username")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GlabFailure::new("operation-failed", "GitLab returned no username."))
}

const LIST_STATES_GRAPHQL_QUERY: &str = r#"query($fullPath: ID!, $iids: [String!]) {
  metadata { enterprise }
  project(fullPath: $fullPath) {
    mergeRequests(iids: $iids, first: 100) {
      nodes {
        iid
        approved
        approvedBy(first: 1) { nodes { username } }
        reviewers(first: 20) { nodes { username mergeRequestInteraction { reviewState } } }
        headPipeline { status }
      }
    }
  }
}"#;

struct ListState {
    review_decision: Option<&'static str>,
    /// Whether the decision was actually knowable (as opposed to a missing query field).
    review_known: bool,
    /// GitLab's batched `headPipeline { status }`; the REST list omits `head_pipeline`.
    pipeline_status: Option<String>,
    reviewed_logins: Vec<String>,
    /// Reviewers whose review is requested and not yet answered.
    pending_reviewers: Vec<String>,
}

fn list_state_from_node(node: &Value, enterprise: Option<bool>) -> ListState {
    let mut reviewed_logins = Vec::new();
    let mut pending_reviewers = Vec::new();
    let mut changes_requested = false;
    if let Some(reviewers) =
        node.get("reviewers").and_then(|reviewers| reviewers.get("nodes")).and_then(Value::as_array)
    {
        for reviewer in reviewers {
            let Some(login) =
                reviewer.get("username").and_then(Value::as_str).filter(|login| !login.is_empty())
            else {
                continue;
            };
            let state = reviewer
                .get("mergeRequestInteraction")
                .and_then(|interaction| interaction.get("reviewState"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if state == "REQUESTED_CHANGES" {
                changes_requested = true;
            }
            if matches!(state, "APPROVED" | "REQUESTED_CHANGES" | "REVIEWED") {
                reviewed_logins.push(login.to_string());
            } else {
                // REVIEWED/APPROVED/REQUESTED_CHANGES are answered; UNREVIEWED (or an absent
                // interaction) is a pending request from the viewer's point of view.
                pending_reviewers.push(login.to_string());
            }
        }
    }
    let (review_decision, review_known) = if changes_requested {
        (Some("CHANGES_REQUESTED"), true)
    } else {
        let approved = node.get("approved").and_then(Value::as_bool);
        let approvals = node
            .get("approvedBy")
            .and_then(|list| list.get("nodes"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if approved == Some(true) {
            (Some("APPROVED"), true)
        } else if approved.is_none()
            || (approved == Some(false) && approvals == 0 && enterprise.is_none())
        {
            (None, false)
        } else if approved == Some(false) && (enterprise == Some(true) || approvals > 0) {
            (Some("REVIEW_REQUIRED"), true)
        } else if approvals > 0 {
            (Some("APPROVED"), true)
        } else {
            (None, true)
        }
    };
    let pipeline_status = node
        .get("headPipeline")
        .and_then(|pipeline| pipeline.get("status"))
        .and_then(Value::as_str)
        .filter(|status| !status.is_empty())
        .map(str::to_string);
    ListState { review_decision, review_known, pipeline_status, reviewed_logins, pending_reviewers }
}

/// One read-only GraphQL request per up-to-100 merge requests, mirroring T3's list-state query.
fn graphql_iid(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str().map(str::trim).and_then(|text| text.parse().ok()))
}

fn fetch_list_states(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    project: &str,
    numbers: &[u64],
) -> Result<HashMap<u64, ListState>, GlabFailure> {
    let mut states = HashMap::new();
    for chunk in numbers.chunks(MAX_GRAPHQL_IIDS) {
        let variables = json!({
            "fullPath": project,
            "iids": chunk.iter().map(u64::to_string).collect::<Vec<_>>(),
        });
        let body =
            json!({ "query": LIST_STATES_GRAPHQL_QUERY, "variables": variables }).to_string();
        let request = GlabRequest {
            path: "graphql",
            method: Some("POST"),
            stdin: Some(body.as_str()),
            include_headers: false,
            remaining: None,
        };
        let raw = ctx.call(root, host, &request)?;
        let value = parse_json(&raw, "list states")?;
        if value.get("errors").and_then(Value::as_array).is_some_and(|errors| !errors.is_empty()) {
            return Err(GlabFailure::new(
                "operation-failed",
                "GitLab could not answer the merge request review state query.",
            ));
        }
        let data = value.get("data").filter(|data| data.is_object()).ok_or_else(|| {
            GlabFailure::new(
                "operation-failed",
                "GitLab returned no data for the merge request review state query.",
            )
        })?;
        let enterprise =
            data.get("metadata").and_then(|meta| meta.get("enterprise")).and_then(Value::as_bool);
        let nodes = data
            .get("project")
            .and_then(|project| project.get("mergeRequests"))
            .and_then(|list| list.get("nodes"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for node in &nodes {
            if let Some(iid) = node.get("iid").and_then(graphql_iid) {
                states.insert(iid, list_state_from_node(node, enterprise));
            }
        }
    }
    Ok(states)
}

/// Applies list-state verdicts to a page and, while reviewing, drops merge requests the viewer has
/// already answered (GitLab's reviewer_username filter alone still returns those).
/// Returns whether verdicts were available. When `strict` (a review filter or the reviewing
/// queue depends on them) a failed read propagates; otherwise it is optional and surfaces as
/// `statesUnavailable` on the project payload.
struct ListStateOptions<'a> {
    viewer: Option<&'a str>,
    reviewing: bool,
    strict: bool,
}

fn apply_list_states(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    project: &str,
    items: &mut Vec<Value>,
    options: &ListStateOptions,
) -> Result<bool, GlabFailure> {
    let numbers: Vec<u64> = items.iter().filter_map(|item| item["number"].as_u64()).collect();
    if numbers.is_empty() {
        return Ok(true);
    }
    let states = match fetch_list_states(ctx, root, host, project, &numbers) {
        Ok(states) => states,
        Err(error) if options.strict => return Err(error),
        Err(error) => {
            eprintln!("helmr-host: gitlab list states unavailable: {}", error.message);
            HashMap::new()
        }
    };
    let available = !states.is_empty();
    for item in items.iter_mut() {
        let Some(number) = item["number"].as_u64() else { continue };
        let state = states.get(&number);
        if let Some(state) = state {
            item["reviewDecision"] =
                state.review_decision.map(|value| json!(value)).unwrap_or(Value::Null);
            if let Some(status) = &state.pipeline_status {
                item["statusCheckRollup"] = json!([{
                    "name": "Pipeline",
                    "state": pipeline_conclusion(status),
                    "description": status,
                    "detailsUrl": Value::Null,
                }]);
            }
        } else {
            item["reviewDecision"] = Value::Null;
        }
        if let Some(viewer) = options.viewer {
            item["viewer"] = json!(viewer);
            item["viewerReviewRequested"] = match state {
                Some(state) => json!(
                    state.pending_reviewers.iter().any(|login| login.eq_ignore_ascii_case(viewer))
                ),
                None => Value::Null,
            };
        } else {
            item["viewerReviewRequested"] = match state {
                Some(_) => json!(false),
                None => Value::Null,
            };
        }
    }
    if options.reviewing
        && let Some(viewer) = options.viewer
    {
        items.retain(|item| {
            item["number"].as_u64().and_then(|number| states.get(&number)).is_none_or(|state| {
                !state.reviewed_logins.iter().any(|login| login.eq_ignore_ascii_case(viewer))
            })
        });
    }
    Ok(available)
}

fn handle_pr_list(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    let (resolved, mut errors) = resolve_projects(projects, request, Some(ctx.deadline));
    let state = map_state(request.get("state").and_then(Value::as_str), "open");
    let state = match state.as_str() {
        "closed" | "merged" | "all" => state,
        _ => "open".into(),
    };
    let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 500) as usize;
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_string);
    let involvement = request.get("involvement").and_then(Value::as_str).unwrap_or("all");
    let filters = request.get("filters").cloned().unwrap_or_else(|| json!({}));
    let author_filter = filters
        .get("author")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|author| !author.is_empty())
        .map(str::to_string);
    let author_is_me = author_filter.as_deref().is_some_and(|author| {
        author.eq_ignore_ascii_case("me") || author.eq_ignore_ascii_case("@me")
    });
    let review_filter = filters.get("review").and_then(Value::as_str);
    let short_query = query.as_deref().filter(|text| needs_local_query(text)).map(str::to_string);
    let has_client_filter = filters.as_object().is_some_and(|object| !object.is_empty())
        || involvement == "reviewing"
        || short_query.is_some();
    let checks_filter = filters.get("checks").and_then(Value::as_str).is_some();
    let strict_states = review_filter.is_some() || involvement == "reviewing" || checks_filter;
    let mut results = Vec::new();
    for project in resolved {
        let host = project.remote.host.clone();
        let encoded = encode_project_path(&project.remote.project);
        let must_viewer = involvement == "authored" || involvement == "reviewing" || author_is_me;
        let viewer = match viewer_username(ctx, &project.root, &host) {
            Ok(name) => Some(name),
            Err(error) if must_viewer => {
                let mut entry = error.value();
                entry["projectId"] = json!(project.project.id);
                entry["projectTitle"] = json!(project.project.title);
                entry["provider"] = json!("gitlab");
                entry["host"] = json!(host);
                errors.push(entry);
                continue;
            }
            // For an ordinary list the viewer only decorates rows; missing it is not fatal.
            Err(_) => None,
        };
        let authored = involvement == "authored";
        let effective_author = if author_is_me { viewer.clone() } else { author_filter.clone() };
        // Authored involvement constrains the server to the viewer; a conflicting author
        // filter stays as an additional client-side intersection instead of replacing it.
        let server_author = if authored { viewer.clone() } else { effective_author.clone() };
        let mut match_filters = filters.clone();
        if let Some(author) = &effective_author {
            match_filters["author"] = json!(author);
        }
        let state_param = match state.as_str() {
            "open" => "opened",
            other => other,
        };
        let mut base_params: Vec<(String, String)> = vec![
            ("state".into(), state_param.into()),
            ("order_by".into(), "updated_at".into()),
            ("sort".into(), "desc".into()),
            ("with_labels_details".into(), "true".into()),
        ];
        if let Some(author) = &server_author {
            base_params.push(("author_username".into(), author.clone()));
        }
        if involvement == "reviewing"
            && let Some(name) = &viewer
        {
            base_params.push(("reviewer_username".into(), name.clone()));
        }
        if let Some(iid) = query.as_deref().and_then(query_iid) {
            base_params.push(("iids[]".into(), iid.to_string()));
        } else if let Some(text) = query.as_deref().filter(|text| !needs_local_query(text)) {
            base_params.push(("search".into(), text.to_string()));
        }
        let groups: Vec<Vec<String>> = filters
            .get("labels")
            .and_then(Value::as_array)
            .map(|groups| groups.iter().map(|group| string_list(Some(group))).collect())
            .unwrap_or_default();
        let single_labels: Vec<String> = groups
            .iter()
            .filter(|group| group.len() == 1)
            .map(|group| group[0].clone())
            .filter(|name| {
                !name.contains(',')
                    && !name.eq_ignore_ascii_case("any")
                    && !name.eq_ignore_ascii_case("none")
            })
            .collect();
        if !single_labels.is_empty() {
            base_params.push(("labels".into(), single_labels.join(",")));
        }
        let excluded: Vec<String> = string_list(filters.get("excludedLabels"))
            .into_iter()
            .filter(|name| {
                !name.contains(',')
                    && !name.eq_ignore_ascii_case("any")
                    && !name.eq_ignore_ascii_case("none")
            })
            .collect();
        if !excluded.is_empty() {
            base_params.push(("not[labels]".into(), excluded.join(",")));
        }
        if let Some(draft) = filters.get("draft").and_then(Value::as_str) {
            match draft {
                "only" => base_params.push(("wip".into(), "yes".into())),
                "hide" => base_params.push(("wip".into(), "no".into())),
                _ => {}
            }
        }
        match review_filter {
            Some("approved") => base_params.push(("approved_by_usernames[]".into(), "Any".into())),
            Some("none") => base_params.push(("approved_by_ids[]".into(), "None".into())),
            _ => {}
        }
        let per_page = if has_client_filter { 100 } else { (limit + 1).min(100) };
        let mut survivors: Vec<Value> = Vec::new();
        let mut page = 1usize;
        let mut more_pages = false;
        let mut states_unavailable = false;
        let mut failed: Option<GlabFailure> = None;
        loop {
            let mut params = base_params.clone();
            params.push(("per_page".into(), per_page.to_string()));
            params.push(("page".into(), page.to_string()));
            let qs = params
                .iter()
                .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
                .collect::<Vec<_>>()
                .join("&");
            let path = format!("projects/{encoded}/merge_requests?{qs}");
            let raw = match ctx.get(&project.root, &host, &path) {
                Ok(raw) => raw,
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            };
            let items = match parse_json(&raw, "merge_requests") {
                Ok(Value::Array(items)) => items,
                _ => {
                    failed = Some(GlabFailure::new(
                        "operation-failed",
                        "glab merge_requests returned a response that was not a JSON array.",
                    ));
                    break;
                }
            };
            let raw_count = items.len();
            let mut page_items: Vec<Value> = items
                .iter()
                .filter(|mr| {
                    short_query.as_deref().is_none_or(|needle| matches_short_query(mr, needle))
                })
                .map(normalize_pr_item)
                .collect();
            match apply_list_states(
                ctx,
                &project.root,
                &host,
                &project.remote.project,
                &mut page_items,
                &ListStateOptions {
                    viewer: viewer.as_deref(),
                    reviewing: involvement == "reviewing",
                    strict: strict_states,
                },
            ) {
                Ok(available) => {
                    if !available {
                        states_unavailable = true;
                    }
                }
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            }
            survivors.extend(
                page_items.into_iter().filter(|item| pr_matches_filters(item, &match_filters)),
            );
            if survivors.len() > limit {
                more_pages = true;
                break;
            }
            if raw_count < per_page {
                break;
            }
            if page >= MAX_PAGES {
                more_pages = true;
                break;
            }
            page += 1;
        }
        if let Some(error) = failed {
            let mut entry = error.value();
            entry["projectId"] = json!(project.project.id);
            entry["projectTitle"] = json!(project.project.title);
            entry["provider"] = json!("gitlab");
            entry["host"] = json!(host);
            errors.push(entry);
            continue;
        }
        let truncated = more_pages || survivors.len() > limit;
        let page_items: Vec<Value> = survivors.into_iter().take(limit).collect();
        let mut payload = project_payload(&project);
        payload["items"] = Value::Array(page_items);
        payload["truncated"] = json!(truncated);
        if let Some(viewer) = &viewer {
            payload["viewer"] = json!(viewer);
        }
        if states_unavailable {
            payload["statesUnavailable"] = json!(true);
        }
        results.push(payload);
    }
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "results": results,
        "errors": errors,
    })
}

fn note_author(note: &Value) -> Value {
    match note.get("author") {
        Some(author) => json!({
            "login": author.get("username").and_then(Value::as_str).unwrap_or("ghost"),
            "name": author.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
        }),
        None => json!({ "login": "ghost", "name": Value::Null }),
    }
}

fn note_url(mr_url: &str, id: u64) -> String {
    format!("{mr_url}#note_{id}")
}

/// Maps GitLab discussions (diff threads) and plain notes into the shapes the T3 activity
/// builders already read: `comments` (issue-style) and `reviewComments` (diff threads).
struct ApprovalNote {
    at: String,
    author: Value,
    approved: bool,
}

/// True when a thread's saved diff refs differ from the merge request's current diff refs.
fn refs_are_outdated(position: &Value, current: Option<&Value>) -> bool {
    let Some(current) = current.filter(|refs| refs.is_object()) else {
        return false;
    };
    let mut complete = true;
    let mut differs = false;
    for key in ["base_sha", "start_sha", "head_sha"] {
        let stored = position.get(key).and_then(Value::as_str);
        let now = current.get(key).and_then(Value::as_str);
        match (stored, now) {
            (Some(stored), Some(now)) => {
                if stored != now {
                    differs = true;
                }
            }
            _ => {
                complete = false;
            }
        }
    }
    complete && differs
}

/// Maps GitLab discussions (diff threads) and plain notes into the shapes the T3 activity
/// builders read: `comments` (issue-style), `reviewComments` (diff threads), and the raw
/// approval/unapproval system notes for the fallback when `/approvals` is unsupported.
fn normalize_discussions(
    discussions: &Value,
    mr_url: &str,
    mr_diff_refs: Option<&Value>,
) -> (Vec<Value>, Vec<Value>, Vec<ApprovalNote>) {
    let mut comments = Vec::new();
    let mut review_comments = Vec::new();
    let mut approval_notes: Vec<ApprovalNote> = Vec::new();
    let Some(list) = discussions.as_array() else {
        return (comments, review_comments, approval_notes);
    };
    for discussion in list {
        let notes = discussion.get("notes").and_then(Value::as_array);
        let Some(notes) = notes else { continue };
        let mut root_review_id: Option<u64> = None;
        let thread_resolved = notes
            .first()
            .and_then(|note| note.get("resolved"))
            .and_then(Value::as_bool)
            .or_else(|| discussion.get("resolved").and_then(Value::as_bool))
            .unwrap_or(false);
        for note in notes {
            let id = note.get("id").and_then(Value::as_u64).unwrap_or(0);
            if note.get("system").and_then(Value::as_bool) == Some(true) {
                let body = as_str(note, "body").to_ascii_lowercase();
                if body.contains("unapproved this merge request") {
                    approval_notes.push(ApprovalNote {
                        at: as_str(note, "created_at"),
                        author: note_author(note),
                        approved: false,
                    });
                } else if body.contains("approved this merge request") {
                    approval_notes.push(ApprovalNote {
                        at: as_str(note, "created_at"),
                        author: note_author(note),
                        approved: true,
                    });
                }
                continue;
            }
            let body = as_str(note, "body");
            let author = note_author(note);
            let created_at = as_str(note, "created_at");
            if let Some(position) = note.get("position").filter(|position| position.is_object()) {
                let root = match root_review_id {
                    Some(root) => root,
                    None => {
                        root_review_id = Some(id);
                        id
                    }
                };
                let position_type =
                    position.get("position_type").and_then(Value::as_str).unwrap_or("text");
                let new_line =
                    position.get("new_line").and_then(Value::as_u64).filter(|line| *line > 0);
                let old_line =
                    position.get("old_line").and_then(Value::as_u64).filter(|line| *line > 0);
                let (path, side, line): (String, &str, Option<u64>) = match position_type {
                    "file" | "image" => {
                        let path = position
                            .get("new_path")
                            .and_then(Value::as_str)
                            .filter(|path| !path.is_empty())
                            .or_else(|| position.get("old_path").and_then(Value::as_str))
                            .unwrap_or("");
                        (path.to_string(), "RIGHT", None)
                    }
                    "text" => {
                        let (side, raw_line) = match new_line {
                            Some(line) => ("RIGHT", Some(line)),
                            None => ("LEFT", old_line),
                        };
                        let path = if side == "LEFT" {
                            position
                                .get("old_path")
                                .and_then(Value::as_str)
                                .filter(|path| !path.is_empty())
                                .or_else(|| position.get("new_path").and_then(Value::as_str))
                        } else {
                            position
                                .get("new_path")
                                .and_then(Value::as_str)
                                .filter(|path| !path.is_empty())
                                .or_else(|| position.get("old_path").and_then(Value::as_str))
                        };
                        (path.unwrap_or("").to_string(), side, raw_line)
                    }
                    _ => continue,
                };
                if path.is_empty() {
                    continue;
                }
                let outdated = refs_are_outdated(position, mr_diff_refs);
                review_comments.push(json!({
                    "id": id,
                    "in_reply_to_id": if root == id { Value::Null } else { json!(root) },
                    "path": path,
                    "line": line.map(Value::from).unwrap_or(Value::Null),
                    "original_line": line.map(Value::from).unwrap_or(Value::Null),
                    "side": side,
                    "is_resolved": thread_resolved,
                    "is_outdated": outdated,
                    "user": author,
                    "body": body,
                    "created_at": created_at,
                    "updated_at": note.get("updated_at").and_then(Value::as_str),
                    "html_url": note_url(mr_url, id),
                    "reactions": Value::Null,
                }));
            } else {
                comments.push(json!({
                    "id": format!("note-{id}"),
                    "author": author,
                    "body": body,
                    "createdAt": created_at,
                    "url": note_url(mr_url, id),
                    "reactions": Value::Null,
                }));
            }
        }
    }
    (comments, review_comments, approval_notes)
}

/// Replays approved/unapproved system notes in time order for hosts whose `/approvals` is absent.
fn approvals_from_notes(notes: &[ApprovalNote]) -> (Option<&'static str>, Vec<Value>) {
    let mut ordered: Vec<&ApprovalNote> = notes.iter().collect();
    ordered.sort_by(|left, right| left.at.cmp(&right.at));
    let mut current: Vec<Value> = Vec::new();
    for note in ordered {
        let login = note.author["login"].as_str().unwrap_or("").to_string();
        if note.approved {
            let known = current.iter().any(|actor| {
                actor["login"].as_str().is_some_and(|it| it.eq_ignore_ascii_case(&login))
            });
            if !known {
                current.push(note.author.clone());
            }
        } else {
            current.retain(|actor| {
                !actor["login"].as_str().is_some_and(|it| it.eq_ignore_ascii_case(&login))
            });
        }
    }
    let decision = if current.is_empty() { None } else { Some("APPROVED") };
    (decision, current)
}

fn merge_request_approvals(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    encoded: &str,
    number: u64,
) -> Result<(Option<&'static str>, Vec<Value>), GlabFailure> {
    let path = format!("projects/{encoded}/merge_requests/{number}/approvals");
    let raw = ctx.get(root, host, &path)?;
    let value = parse_json(&raw, "approvals")?;
    if !value.is_object() {
        return Err(GlabFailure::new(
            "operation-failed",
            "glab approvals returned a response that was not a JSON object.",
        ));
    }
    let approvers: Vec<Value> = value
        .get("approved_by")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|entry| {
                    let user = entry.get("user")?;
                    Some(json!({
                        "login": user.get("username").and_then(Value::as_str).unwrap_or("ghost"),
                        "name": user.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    // `approved` is authoritative: rules may still require approvals when nobody has approved.
    let count = |key: &str| {
        value
            .get(key)
            .and_then(|field| field.as_u64().or_else(|| field.as_str()?.trim().parse().ok()))
            .unwrap_or(0)
    };
    let required = count("approvals_required");
    let left = count("approvals_left");
    let needs_more = required > 0 || left > 0;
    let decision = match value.get("approved").and_then(Value::as_bool) {
        Some(true) => Some("APPROVED"),
        Some(false) if !approvers.is_empty() || needs_more => Some("REVIEW_REQUIRED"),
        Some(false) => None,
        None if approvers.is_empty() && needs_more => Some("REVIEW_REQUIRED"),
        None if approvers.is_empty() => None,
        None => Some("APPROVED"),
    };
    Ok((decision, approvers))
}

fn fetch_discussions(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    encoded: &str,
    number: u64,
) -> Result<(Value, bool), GlabFailure> {
    let mut all: Vec<Value> = Vec::new();
    let mut truncated = false;
    for page in 1..=MAX_PAGES {
        let path = format!(
            "projects/{encoded}/merge_requests/{number}/discussions?per_page={MAX_NOTES}&page={page}"
        );
        let raw = ctx.get(root, host, &path)?;
        let items = match parse_json(&raw, "discussions") {
            Ok(Value::Array(items)) => items,
            _ => {
                return Err(GlabFailure::new(
                    "operation-failed",
                    "glab discussions returned invalid JSON.",
                ));
            }
        };
        let count = items.len();
        all.extend(items);
        if count < MAX_NOTES {
            return Ok((Value::Array(all), truncated));
        }
        if page == MAX_PAGES {
            truncated = true;
        }
    }
    Ok((Value::Array(all), truncated))
}

fn fetch_commits(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    encoded: &str,
    number: u64,
) -> Result<(Vec<Value>, bool), GlabFailure> {
    let mut commits: Vec<Value> = Vec::new();
    let mut truncated = false;
    for page in 1..=MAX_PAGES {
        let path = format!(
            "projects/{encoded}/merge_requests/{number}/commits?per_page={MAX_NOTES}&page={page}"
        );
        let raw = ctx.get(root, host, &path)?;
        let items = match parse_json(&raw, "commits") {
            Ok(Value::Array(items)) => items,
            _ => {
                return Err(GlabFailure::new(
                    "operation-failed",
                    "glab commits returned invalid JSON.",
                ));
            }
        };
        let count = items.len();
        commits.extend(items.iter().map(|commit| {
            json!({
                "oid": commit.get("id").and_then(Value::as_str).unwrap_or(""),
                "messageHeadline": commit.get("title").and_then(Value::as_str).unwrap_or(""),
                "committedDate": commit.get("created_at").and_then(Value::as_str).unwrap_or(""),
            })
        }));
        if count < MAX_NOTES {
            return Ok((commits, truncated));
        }
        if page == MAX_PAGES {
            truncated = true;
        }
    }
    Ok((commits, truncated))
}

const MERGE_REQUEST_STATS_GRAPHQL_QUERY: &str = r#"query($fullPath: ID!, $iids: [String!]) {
  project(fullPath: $fullPath) {
    mergeRequests(iids: $iids, first: 100) {
      nodes { iid diffStatsSummary { additions deletions } }
    }
  }
}"#;

/// Best-effort line counts through GraphQL's diff summary, never the full raw `/changes` payload.
fn fetch_merge_request_stats_batch(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    project: &str,
    numbers: &[u64],
) -> Result<HashMap<u64, (u64, u64)>, GlabFailure> {
    if numbers.is_empty() {
        return Ok(HashMap::new());
    }
    let variables = json!({
        "fullPath": project,
        "iids": numbers.iter().map(|number| number.to_string()).collect::<Vec<_>>(),
    });
    let body =
        json!({ "query": MERGE_REQUEST_STATS_GRAPHQL_QUERY, "variables": variables }).to_string();
    let request = GlabRequest {
        path: "graphql",
        method: Some("POST"),
        stdin: Some(body.as_str()),
        include_headers: false,
        remaining: None,
    };
    let raw = ctx.call(root, host, &request)?;
    let value = parse_json(&raw, "merge request stats")?;
    if value.get("errors").and_then(Value::as_array).is_some_and(|errors| !errors.is_empty()) {
        return Err(GlabFailure::new(
            "operation-failed",
            "GitLab could not answer the merge request stats query.",
        ));
    }
    let mut stats = HashMap::new();
    if let Some(nodes) =
        value.pointer("/data/project/mergeRequests/nodes").and_then(Value::as_array)
    {
        for node in nodes {
            let Some(iid) = node.get("iid").and_then(graphql_iid) else { continue };
            if iid == 0 || !numbers.contains(&iid) {
                continue;
            }
            let Some(summary) = node.get("diffStatsSummary").filter(|s| s.is_object()) else {
                continue;
            };
            let additions = summary.get("additions").and_then(Value::as_u64).unwrap_or(0);
            let deletions = summary.get("deletions").and_then(Value::as_u64).unwrap_or(0);
            stats.insert(iid, (additions, deletions));
        }
    }
    Ok(stats)
}

fn fetch_merge_request_stats(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    project: &str,
    number: u64,
) -> Result<(u64, u64), GlabFailure> {
    let stats = fetch_merge_request_stats_batch(ctx, root, host, project, &[number])?;
    Ok(stats.get(&number).copied().unwrap_or((0, 0)))
}

fn handle_pr_view(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    let (target, number) = match find_target(projects, request, Some(ctx.deadline)) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let host = target.remote.host.clone();
    let encoded = encode_project_path(&target.remote.project);
    let view_path = format!("projects/{encoded}/merge_requests/{number}");
    let raw = match ctx.get(&target.root, &host, &view_path) {
        Ok(raw) => raw,
        Err(error) => return failure_response(error),
    };
    let mr = match parse_json(&raw, "merge_request") {
        Ok(value) if value.is_object() => value,
        _ => {
            return failure_response(GlabFailure::new(
                "operation-failed",
                "glab merge_request returned invalid JSON.",
            ));
        }
    };
    let url = as_str(&mr, "web_url");
    let sha = mr
        .get("sha")
        .and_then(Value::as_str)
        .or_else(|| {
            mr.get("diff_refs").and_then(|refs| refs.get("head_sha")).and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();
    // Independent endpoint reads share the operation deadline and run together.
    let (discussions_res, approvals_res, commits_res, stats_res, states_res) =
        std::thread::scope(|scope| {
            let discussions =
                scope.spawn(|| fetch_discussions(ctx, &target.root, &host, &encoded, number));
            let approvals =
                scope.spawn(|| merge_request_approvals(ctx, &target.root, &host, &encoded, number));
            let commits = scope.spawn(|| fetch_commits(ctx, &target.root, &host, &encoded, number));
            let stats = scope.spawn(|| {
                fetch_merge_request_stats(ctx, &target.root, &host, &target.remote.project, number)
            });
            let states = scope.spawn(|| {
                fetch_list_states(ctx, &target.root, &host, &target.remote.project, &[number])
            });
            (discussions.join(), approvals.join(), commits.join(), stats.join(), states.join())
        });
    let join_failure =
        || GlabFailure::new("operation-failed", "A GitLab read stopped unexpectedly.");
    let (discussions, comments_truncated) = match discussions_res {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => return failure_response(error),
        Err(_) => return failure_response(join_failure()),
    };
    let (comments, review_comments, approval_notes) =
        normalize_discussions(&discussions, &url, mr.get("diff_refs"));
    // /approvals is authoritative when it answers (it lists only current approvers). GitLab CE
    // may not serve it (404): then replay approved/unapproved notes, which keep revocations.
    let (approval_decision, approvers) = match approvals_res {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) if error.reason == "not-found" => approvals_from_notes(&approval_notes),
        Ok(Err(error)) => return failure_response(error),
        Err(_) => return failure_response(join_failure()),
    };
    // Match the list verdict when GraphQL reviewer interaction state is available; otherwise
    // keep the approvals-based verdict above.
    let list_state = match states_res {
        Ok(Ok(mut states)) => states.remove(&number),
        _ => None,
    };
    let review_decision = match list_state.as_ref() {
        Some(state) if state.review_known => state.review_decision,
        other => approval_decision.or(other.and_then(|state| state.review_decision)),
    };
    let (commits, commits_truncated) = match commits_res {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => return failure_response(error),
        Err(_) => return failure_response(join_failure()),
    };
    // Line stats are optional: a failed or unavailable GraphQL summary leaves zero counts rather
    // than blocking the merge request detail (the paginated /diffs reads serve the diff itself).
    let (additions, deletions) = match stats_res {
        Ok(Ok(stats)) => stats,
        Ok(Err(error)) => {
            eprintln!("helmr-host: gitlab merge request stats unavailable: {}", error.message);
            (0, 0)
        }
        Err(_) => (0, 0),
    };
    let changed_files: u64 = mr
        .get("changes_count")
        .and_then(|value| {
            value.as_u64().or_else(|| value.as_str()?.trim_end_matches('+').parse().ok())
        })
        .unwrap_or(0);
    let reviews: Vec<Value> = approvers
        .iter()
        .map(|approver| {
            json!({
                "id": format!("approval-{}", approver["login"].as_str().unwrap_or("user")),
                "state": "APPROVED",
                "body": "",
                "author": approver,
                "submittedAt": mr.get("updated_at").and_then(Value::as_str).unwrap_or(""),
                "url": Value::Null,
                "reactions": Value::Null,
            })
        })
        .collect();
    let mut checks = Vec::new();
    if let Some(check) = pipeline_check(&mr) {
        checks.push(check);
    }
    let draft = mr.get("draft").and_then(Value::as_bool).unwrap_or(false)
        || mr.get("work_in_progress").and_then(Value::as_bool).unwrap_or(false);
    let source_project_id = mr.get("source_project_id").and_then(Value::as_u64);
    let target_project_id = mr.get("target_project_id").and_then(Value::as_u64);
    let fork_source_id =
        source_project_id.filter(|source| target_project_id.is_none_or(|target| target != *source));
    let source_project = fork_source_id.and_then(|source_id| {
        let inline = mr
            .get("source_project")
            .and_then(|project| project.get("path_with_namespace"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        if inline.is_some() {
            return inline;
        }
        let path = format!("projects/{source_id}");
        ctx.get(&target.root, &host, &path)
            .ok()
            .and_then(|raw| parse_json(&raw, "project").ok())
            .and_then(|project| {
                project
                    .get("path_with_namespace")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
            })
    });
    let merged_by = mr.get("merged_by").and_then(|user| {
        user.get("username").and_then(Value::as_str).map(|username| {
            json!({
                "login": username,
                "name": user.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()),
            })
        })
    });
    let data = json!({
        "number": mr.get("iid").and_then(Value::as_u64).unwrap_or(number),
        "title": mr.get("title").and_then(Value::as_str).unwrap_or(""),
        "body": mr.get("description").and_then(Value::as_str).unwrap_or(""),
        "url": url,
        "author": normalized_author(&mr),
        "state": match as_str(&mr, "state").to_ascii_uppercase().as_str() {
            "MERGED" => "MERGED",
            "CLOSED" => "CLOSED",
            _ => "OPEN",
        },
        "isDraft": draft,
        "mergeable": mergeability(&mr),
        "additions": additions,
        "deletions": deletions,
        "changedFiles": changed_files,
        "headRefName": mr.get("source_branch").and_then(Value::as_str).unwrap_or(""),
        "baseRefName": mr.get("target_branch").and_then(Value::as_str).unwrap_or(""),
        "headRefOid": sha,
        "headRepository": match source_project {
            Some(name) => json!({ "nameWithOwner": name }),
            None => Value::Null,
        },
        "createdAt": mr.get("created_at").and_then(Value::as_str).unwrap_or(""),
        "updatedAt": mr.get("updated_at").and_then(Value::as_str).unwrap_or(""),
        "mergedAt": mr.get("merged_at"),
        "mergedBy": merged_by,
        "closedAt": mr.get("closed_at"),
        "labels": normalized_labels(&mr),
        "reviewDecision": review_decision.map(|value| if value.is_empty() { Value::Null } else { json!(value) }).unwrap_or(Value::Null),
        "statusCheckRollup": checks,
        "maintainerCanModify": false,
        "comments": comments,
        "commentsTruncated": comments_truncated,
        "reviews": reviews,
        "latestReviews": [],
        "reviewers": normalized_people(mr.get("reviewers")),
        "commits": commits,
        "commitsTruncated": commits_truncated,
        "reviewComments": review_comments,
    });
    let mut payload = project_payload(&target);
    payload["ok"] = json!(true);
    payload["type"] = json!("forge_result");
    payload["data"] = data;
    payload
}

fn quote_git_path(path: &str) -> String {
    let plain = !path.is_empty()
        && path.chars().all(|c| !c.is_whitespace() && !c.is_control() && c != '"' && c != '\\');
    if plain {
        return path.to_string();
    }
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for ch in path.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\t' => quoted.push_str("\\t"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

struct PatchSlice {
    patch: String,
    truncated: bool,
    withheld_paths: Vec<String>,
}

/// Builds a unified patch from GitLab diff entries. An entry whose hunks GitLab withheld
/// (`too_large` or `collapsed`) keeps its header with no hunks, which the UI renders as a withheld
/// file, and marks the slice truncated. Entries that are not objects also mark it truncated.
fn build_patch_entries(entries: &[Value]) -> PatchSlice {
    let mut sections: Vec<String> = Vec::new();
    let mut withheld_paths: Vec<String> = Vec::new();
    let mut truncated = false;
    for entry in entries {
        if !entry.is_object() {
            truncated = true;
            continue;
        }
        let old_path = as_str(entry, "old_path");
        let new_path = match entry.get("new_path").and_then(Value::as_str) {
            Some(path) => path.to_string(),
            None => old_path.clone(),
        };
        let new_file = entry.get("new_file").and_then(Value::as_bool).unwrap_or(false);
        let deleted = entry.get("deleted_file").and_then(Value::as_bool).unwrap_or(false);
        let renamed = entry.get("renamed_file").and_then(Value::as_bool).unwrap_or(false);
        let hunks = entry.get("diff").and_then(Value::as_str).unwrap_or("");
        let too_large = entry.get("too_large").and_then(Value::as_bool).unwrap_or(false);
        let collapsed = entry.get("collapsed").and_then(Value::as_bool).unwrap_or(false);
        let withheld = hunks.is_empty() && (too_large || collapsed);
        let a_mode = entry.get("a_mode").and_then(Value::as_str).filter(|mode| !mode.is_empty());
        let b_mode = entry.get("b_mode").and_then(Value::as_str).filter(|mode| !mode.is_empty());
        let mut header: Vec<String> = Vec::new();
        header.push(format!(
            "diff --git {} {}",
            quote_git_path(&format!("a/{old_path}")),
            quote_git_path(&format!("b/{new_path}"))
        ));
        if new_file {
            header.push(format!("new file mode {}", b_mode.unwrap_or("100644")));
        }
        if deleted {
            header.push(format!("deleted file mode {}", a_mode.unwrap_or("100644")));
        }
        if !new_file
            && !deleted
            && let (Some(a_mode), Some(b_mode)) = (a_mode, b_mode)
            && a_mode != b_mode
        {
            header.push(format!("old mode {a_mode}"));
            header.push(format!("new mode {b_mode}"));
        }
        if renamed {
            // GitLab /diffs supplies no similarity percentage. A pure rename (no hunks) is
            // exactly 100%; renamed-with-hunks/withheld entries omit the unknown line rather
            // than fabricating a 0% similarity index.
            if hunks.is_empty() && !withheld {
                header.push("similarity index 100%".to_string());
            }
            header.push(format!("rename from {}", quote_git_path(&old_path)));
            header.push(format!("rename to {}", quote_git_path(&new_path)));
        }
        header.push(format!(
            "--- {}",
            if new_file {
                "/dev/null".to_string()
            } else {
                quote_git_path(&format!("a/{old_path}"))
            }
        ));
        header.push(format!(
            "+++ {}",
            if deleted {
                "/dev/null".to_string()
            } else {
                quote_git_path(&format!("b/{new_path}"))
            }
        ));
        if withheld {
            truncated = true;
            withheld_paths.push(new_path.clone());
        }
        let mut section = header.join("\n");
        if !hunks.is_empty() {
            section.push('\n');
            section.push_str(hunks.trim_end_matches('\n'));
        }
        sections.push(section);
    }
    let patch =
        if sections.is_empty() { String::new() } else { format!("{}\n", sections.join("\n")) };
    PatchSlice { patch, truncated, withheld_paths }
}

const DIFF_PAGE_SIZE: usize = 30;

/// Accumulates pages of diff entries under a 10-page read window, stopping at page boundaries
/// before the 2 MiB patch budget would be exceeded. The cursor always names the first page not
/// returned, so a byte-capped or window-capped read never drops already-fetched pages.
fn accumulate_diff_pages(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    page_path: &dyn Fn(usize) -> String,
    start_page: usize,
) -> Result<(PatchSlice, Option<String>), GlabFailure> {
    let mut patch = String::new();
    let mut truncated = false;
    let mut withheld_paths: Vec<String> = Vec::new();
    let mut page = start_page.max(1);
    let last_page = page.saturating_add(MAX_PAGES - 1);
    loop {
        let path = page_path(page);
        let raw = ctx.get(root, host, &path)?;
        let value = parse_json(&raw, "diffs")?;
        let entries = match value {
            Value::Array(entries) => entries,
            _ => {
                return Err(GlabFailure::new(
                    "operation-failed",
                    "glab diffs returned a response that was not a JSON array.",
                ));
            }
        };
        let raw_count = entries.len();
        let slice = build_patch_entries(&entries);
        let fits = patch.len() + slice.patch.len() <= MAX_GLAB_PATCH;
        if !fits {
            if patch.is_empty() {
                // A single page cannot be split at entry boundaries without losing the cursor;
                // fail explicitly instead of returning a prefix whose cursor skips the rest.
                return Err(GlabFailure::new(
                    "output-too-large",
                    &format!(
                        "GitLab diff page {page} exceeds the {MAX_GLAB_PATCH}-byte patch budget."
                    ),
                ));
            }
            // Stop before this page; the cursor points at the first unreturned page.
            return Ok((
                PatchSlice { patch, truncated: true, withheld_paths },
                Some(page.to_string()),
            ));
        }
        if !slice.patch.is_empty() {
            patch.push_str(&slice.patch);
        }
        truncated |= slice.truncated;
        for withheld in slice.withheld_paths {
            if !withheld_paths.contains(&withheld) {
                withheld_paths.push(withheld);
            }
        }
        if raw_count < DIFF_PAGE_SIZE {
            return Ok((PatchSlice { patch, truncated, withheld_paths }, None));
        }
        if page >= last_page {
            return Ok((
                PatchSlice { patch, truncated: true, withheld_paths },
                Some((page + 1).to_string()),
            ));
        }
        page += 1;
    }
}

/// Reads a merge request's diff from GitLab's paged `/diffs` endpoint (GitLab 15.7+), falling back
/// to the legacy single-slice `/changes?access_raw_diffs=true` on a 404. Truncation from
/// GitLab-side withholding, `overflow`, `changes_count` ending in `+`, and unread pages is kept.
fn fetch_mr_diff(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    encoded: &str,
    number: u64,
    start_page: usize,
) -> Result<(PatchSlice, Option<String>), GlabFailure> {
    let page_path = |page: usize| {
        format!(
            "projects/{encoded}/merge_requests/{number}/diffs?per_page={DIFF_PAGE_SIZE}&page={page}"
        )
    };
    match accumulate_diff_pages(ctx, root, host, &page_path, start_page) {
        Ok(result) => Ok(result),
        Err(error) if error.reason == "not-found" && start_page <= 1 => {
            let legacy =
                format!("projects/{encoded}/merge_requests/{number}/changes?access_raw_diffs=true");
            let raw = ctx.get(root, host, &legacy)?;
            let value = parse_json(&raw, "changes")?;
            if !value.is_object() {
                return Err(GlabFailure::new(
                    "operation-failed",
                    "glab changes returned a response that was not a JSON object.",
                ));
            }
            let entries =
                value.get("changes").and_then(Value::as_array).cloned().unwrap_or_default();
            let slice = build_patch_entries(&entries);
            let overflow = value.get("overflow").and_then(Value::as_bool) == Some(true);
            let count_plus = value
                .get("changes_count")
                .and_then(Value::as_str)
                .is_some_and(|count| count.trim_end().ends_with('+'));
            let oversized = slice.patch.len() > MAX_GLAB_PATCH;
            let patch =
                if oversized { cap_text(&slice.patch, MAX_GLAB_PATCH) } else { slice.patch };
            let truncated = slice.truncated || overflow || count_plus || oversized;
            Ok((PatchSlice { patch, truncated, withheld_paths: slice.withheld_paths }, None))
        }
        Err(error) => Err(error),
    }
}

fn valid_commit_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Diff for one commit (the Code tab's commit selection), from `repository/commits/:sha/diff`.
fn fetch_commit_diff(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    encoded: &str,
    commit: &str,
    start_page: usize,
) -> Result<(PatchSlice, Option<String>), GlabFailure> {
    let page_path = |page: usize| {
        format!(
            "projects/{encoded}/repository/commits/{commit}/diff?per_page={DIFF_PAGE_SIZE}&page={page}"
        )
    };
    accumulate_diff_pages(ctx, root, host, &page_path, start_page)
}

/// Resolves the requested commit (or the merge request head) and fetches a file's raw text.
fn fetch_target_file_text(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    encoded: &str,
    number: u64,
    path: &str,
    requested_commit: Option<&str>,
) -> Result<(String, String), GlabFailure> {
    let commit = match requested_commit.map(str::trim).filter(|commit| !commit.is_empty()) {
        Some(commit) => commit.to_string(),
        None => {
            let head_path = format!("projects/{encoded}/merge_requests/{number}");
            let raw = ctx.get(root, host, &head_path)?;
            parse_json(&raw, "merge_request")?
                .get("sha")
                .and_then(Value::as_str)
                .filter(|sha| !sha.is_empty())
                .map(str::to_string)
                .unwrap_or_default()
        }
    };
    if commit.is_empty() {
        return Err(GlabFailure::new(
            "operation-failed",
            "The merge request head commit is unavailable.",
        ));
    }
    let encoded_path = encode_project_path(path);
    let file_path = format!(
        "projects/{encoded}/repository/files/{encoded_path}/raw?ref={}",
        percent_encode(&commit)
    );
    let text = ctx.get(root, host, &file_path)?;
    if text.len() > MAX_PR_FILE_BYTES {
        return Err(GlabFailure::new(
            "file-too-large",
            &format!(
                "The file is too large to load as read-only text ({} bytes; limit {}).",
                text.len(),
                MAX_PR_FILE_BYTES
            ),
        ));
    }
    if text.contains('\0') || text.contains('\u{FFFD}') {
        return Err(GlabFailure::new(
            "binary-file",
            "Binary files cannot be loaded as UTF-8 text.",
        ));
    }
    Ok((commit, text))
}

fn decode_git_path_token(raw: &str) -> String {
    let raw = raw.trim();
    if !raw.starts_with('"') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut index = 1usize;
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'"' => break,
            b'\\' => {
                index += 1;
                if index >= bytes.len() {
                    break;
                }
                let escaped = bytes[index];
                match escaped {
                    b'n' => {
                        out.push(b'\n');
                        index += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        index += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        index += 1;
                    }
                    b'\\' => {
                        out.push(b'\\');
                        index += 1;
                    }
                    b'"' => {
                        out.push(b'"');
                        index += 1;
                    }
                    b'0'..=b'7' => {
                        let mut value = 0u32;
                        let mut count = 0;
                        while count < 3
                            && index < bytes.len()
                            && (b'0'..=b'7').contains(&bytes[index])
                        {
                            value = value * 8 + u32::from(bytes[index] - b'0');
                            index += 1;
                            count += 1;
                        }
                        out.push(value as u8);
                    }
                    other => {
                        out.push(b'\\');
                        out.push(other);
                        index += 1;
                    }
                }
            }
            _ => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn take_git_path_token(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    if text.starts_with('"') {
        let mut escaped = false;
        for (index, ch) in text.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                let end = index + 1;
                return Some((&text[..end], text[end..].trim_start()));
            }
        }
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    Some((&text[..end], text[end..].trim_start()))
}

fn strip_diff_side(path: &str, side: char) -> String {
    let prefix = format!("{side}/");
    path.strip_prefix(&prefix).unwrap_or(path).to_string()
}

fn raw_section_paths(section: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut push = |path: String| {
        if !path.is_empty() && !paths.contains(&path) {
            paths.push(path);
        }
    };
    for line in section.lines() {
        // Only the file header block names paths; hunk content can contain "---"/"+++" lines.
        if line.starts_with("@@") {
            break;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some((first, rest)) = take_git_path_token(rest) {
                push(strip_diff_side(&decode_git_path_token(first), 'a'));
                if let Some((second, _)) = take_git_path_token(rest) {
                    push(strip_diff_side(&decode_git_path_token(second), 'b'));
                }
            }
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            push(decode_git_path_token(rest));
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            push(decode_git_path_token(rest));
        } else if let Some(rest) = line.strip_prefix("--- ") {
            let token = decode_git_path_token(rest);
            if token != "/dev/null" {
                push(strip_diff_side(&token, 'a'));
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let token = decode_git_path_token(rest);
            if token != "/dev/null" {
                push(strip_diff_side(&token, 'b'));
            }
        }
    }
    paths
}

fn raw_diff_section<'a>(text: &'a str, path: &str) -> Option<&'a str> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    for (index, start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(text.len());
        let section = &text[*start..end];
        if raw_section_paths(section).iter().any(|candidate| candidate == path) {
            return Some(section);
        }
    }
    None
}

/// Reads the real withheld file section from GitLab's raw merge request diff. This preserves
/// modifications, renames, and deletions rather than synthesizing an all-added file.
fn fetch_withheld_file_section(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    encoded: &str,
    number: u64,
    path: &str,
    requested_commit: Option<&str>,
) -> Result<String, GlabFailure> {
    if requested_commit.map(str::trim).filter(|commit| !commit.is_empty()).is_some() {
        return Err(GlabFailure::new(
            "unsupported-change",
            "A commit's withheld files cannot be read one at a time.",
        ));
    }
    let raw_path = format!("projects/{encoded}/merge_requests/{number}/raw_diffs");
    let raw = match ctx.get(root, host, &raw_path) {
        Ok(raw) => raw,
        Err(error) if error.reason == "not-found" => {
            return Err(GlabFailure::new(
                "unsupported-change",
                "GitLab's raw merge request diffs are unavailable for this host.",
            ));
        }
        Err(error) => return Err(error),
    };
    let text = if raw.trim_start().starts_with('"') {
        serde_json::from_str::<String>(raw.trim()).unwrap_or(raw)
    } else {
        raw
    };
    let Some(section) = raw_diff_section(&text, path) else {
        return Err(GlabFailure::new(
            "not-found",
            &format!("GitLab's raw merge request diff does not include {path}."),
        ));
    };
    if section.contains("Binary files ") || section.contains("GIT binary patch") {
        return Err(GlabFailure::new(
            "unsupported-change",
            "Binary withheld files cannot be represented as a text patch.",
        ));
    }
    Ok(section.to_string())
}

fn handle_pr_diff(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    let (target, number) = match find_target(projects, request, Some(ctx.deadline)) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let requested_path =
        request.get("path").and_then(Value::as_str).map(str::trim).filter(|path| !path.is_empty());
    if let Some(path) = requested_path {
        let encoded = encode_project_path(&target.remote.project);
        let requested_commit = request.get("commit").and_then(Value::as_str);
        let section = match fetch_withheld_file_section(
            ctx,
            &target.root,
            &target.remote.host,
            &encoded,
            number,
            path,
            requested_commit,
        ) {
            Ok(section) => section,
            Err(error) => return failure_response(error),
        };
        return json!({
            "ok": true,
            "type": "forge_result",
            "provider": "gitlab",
            "projectId": target.project.id,
            "repository": target.remote.project,
            "host": target.remote.host,
            "path": path,
            "commit": Value::Null,
            "patch": section,
            "truncated": false,
            "withheldPaths": [],
            "nextCursor": Value::Null,
            "withheldFilesReadable": true,
        });
    }
    let start_page = match request.get("cursor").and_then(Value::as_str).map(str::trim) {
        None | Some("") => 1usize,
        Some(cursor) => match cursor.parse::<usize>() {
            Ok(page) if page >= 1 => page,
            _ => {
                return target_failure("invalid-request", "The diff cursor must be a page number.");
            }
        },
    };
    let commit = match request.get("commit").and_then(Value::as_str).map(str::trim) {
        None | Some("") => None,
        Some(commit) if valid_commit_sha(commit) => Some(commit.to_string()),
        Some(_) => {
            return target_failure("invalid-request", "The commit must be a hexadecimal SHA.");
        }
    };
    let encoded = encode_project_path(&target.remote.project);
    let result = match &commit {
        Some(commit) => {
            fetch_commit_diff(ctx, &target.root, &target.remote.host, &encoded, commit, start_page)
        }
        None => fetch_mr_diff(ctx, &target.root, &target.remote.host, &encoded, number, start_page),
    };
    match result {
        Ok((slice, next_cursor)) => {
            let size_truncated = slice.patch.len() > MAX_GLAB_PATCH;
            let patch =
                if size_truncated { cap_text(&slice.patch, MAX_GLAB_PATCH) } else { slice.patch };
            let truncated = slice.truncated || size_truncated || next_cursor.is_some();
            json!({
                "ok": true,
                "type": "forge_result",
                "provider": "gitlab",
                "projectId": target.project.id,
                "repository": target.remote.project,
                "host": target.remote.host,
                "patch": patch,
                "truncated": truncated,
                "withheldPaths": slice.withheld_paths,
                "nextCursor": next_cursor,
                "withheldFilesReadable": commit.is_none(),
            })
        }
        Err(error) => failure_response(error),
    }
}

fn handle_pr_file_contents(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    let (target, number) = match find_target(projects, request, Some(ctx.deadline)) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let path = request
        .get("newPath")
        .or_else(|| request.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let Some(path) = path else {
        return target_failure("invalid-request", "Missing file path for merge request contents.");
    };
    if request.get("changeType").and_then(Value::as_str) == Some("deleted") {
        return failure_response(GlabFailure::new(
            "unsupported-change",
            "Deleted files have no new-side contents to load read-only.",
        ));
    }
    let host = target.remote.host.clone();
    let encoded = encode_project_path(&target.remote.project);
    let requested_commit = request.get("commit").and_then(Value::as_str);
    let (commit, text) = match fetch_target_file_text(
        ctx,
        &target.root,
        &host,
        &encoded,
        number,
        path,
        requested_commit,
    ) {
        Ok(found) => found,
        Err(error) => return failure_response(error),
    };
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "projectId": target.project.id,
        "repository": target.remote.project,
        "host": host,
        "path": path,
        "commit": commit,
        "sizeBytes": text.len(),
        "newContents": text,
    })
}

fn normalize_issue_list_item(issue: &Value) -> Value {
    let state = as_str(issue, "state").to_ascii_lowercase();
    json!({
        "number": issue.get("iid").and_then(Value::as_u64).unwrap_or(0),
        "title": issue.get("title").and_then(Value::as_str).unwrap_or(""),
        "html_url": issue.get("web_url").and_then(Value::as_str).unwrap_or(""),
        "url": issue.get("web_url").and_then(Value::as_str).unwrap_or(""),
        "state": if state == "closed" { "closed" } else { "opened" },
        "author": normalized_author(issue),
        "labels": normalized_labels(issue),
        "assignees": normalized_people(issue.get("assignees")),
        "comments": issue.get("user_notes_count").and_then(Value::as_i64).unwrap_or(0),
        "created_at": issue.get("created_at").and_then(Value::as_str).unwrap_or(""),
        "updated_at": issue.get("updated_at").and_then(Value::as_str).unwrap_or(""),
        "closed_at": issue.get("closed_at"),
        "stateReason": Value::Null,
    })
}

type IssueParams = (Vec<(String, String)>, Option<String>);

fn issue_involvement_params(
    ctx: &ForgeCtx,
    root: &Path,
    host: &str,
    request: &Value,
) -> Result<IssueParams, GlabFailure> {
    let involvement = request.get("involvement").and_then(Value::as_str).unwrap_or("all");
    let assignee = request
        .get("assignee")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let mut params = Vec::new();
    match involvement {
        "authored" => {
            let viewer = viewer_username(ctx, root, host)?;
            params.push(("author_username".into(), viewer));
        }
        "assigned" => {
            let viewer = viewer_username(ctx, root, host)?;
            if assignee.is_some() {
                // handle_issue_list sends the named assignee itself; only host-side filtering here.
                return Ok((params, Some(viewer)));
            }
            params.push(("assignee_username".into(), viewer));
        }
        "mentioned" => {
            return Err(GlabFailure::new(
                "unsupported-filter",
                "GitLab issue list cannot filter by mentions; clear the mentioning filter to list issues.",
            ));
        }
        _ => {}
    }
    Ok((params, None))
}

/// Batched line stats for GitLab list rows through GraphQL's diffStatsSummary shape.
fn handle_pr_list_stats(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    type StatsGroup = (String, PathBuf, String, String, Vec<u64>);
    let refs = request.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut remotes: HashMap<String, Option<(PathBuf, String, String)>> = HashMap::new();
    let mut groups: Vec<StatsGroup> = Vec::new();
    for entry in refs {
        let Some(project_id) =
            entry.get("projectId").and_then(Value::as_str).filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(number) = entry.get("number").and_then(Value::as_u64) else {
            continue;
        };
        if !remotes.contains_key(project_id) {
            let resolved =
                projects.iter().find(|project| project.id == project_id).and_then(|project| {
                    let root = project.root_path();
                    match gitlab_remote_named_resolved(&root, Some(ctx.deadline)) {
                        Ok(Some((_, remote))) => Some((root, remote.host, remote.project)),
                        _ => None,
                    }
                });
            remotes.insert(project_id.to_string(), resolved);
        }
        let Some((root, host, repository)) = remotes.get(project_id).cloned().flatten() else {
            continue;
        };
        let position = groups.iter().position(|(id, _, group_host, group_repo, _)| {
            id == project_id && group_host == &host && group_repo == &repository
        });
        match position {
            Some(index) => {
                if !groups[index].4.contains(&number) {
                    groups[index].4.push(number);
                }
            }
            None => groups.push((project_id.to_string(), root, host, repository, vec![number])),
        }
    }
    let mut stats: Vec<Value> = Vec::new();
    for (project_id, root, host, repository, numbers) in groups {
        for chunk in numbers.chunks(MAX_GRAPHQL_IIDS) {
            match fetch_merge_request_stats_batch(ctx, &root, &host, &repository, chunk) {
                Ok(found) => {
                    for number in chunk {
                        if let Some((additions, deletions)) = found.get(number) {
                            stats.push(json!({
                                "projectId": project_id,
                                "host": host,
                                "repository": repository,
                                "number": number,
                                "additions": additions,
                                "deletions": deletions,
                            }));
                        }
                    }
                }
                Err(error) => {
                    eprintln!("helmr-host: gitlab list stats unavailable: {}", error.message);
                }
            }
        }
    }
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "stats": stats,
    })
}

fn handle_issue_list(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    let (resolved, mut errors) = resolve_projects(projects, request, Some(ctx.deadline));
    let state = match request.get("state").and_then(Value::as_str).unwrap_or("open") {
        "closed" => "closed",
        "all" => "all",
        _ => "opened",
    };
    let limit = request.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 100);
    let cursors = request.get("cursors").and_then(Value::as_object);
    let labels: Vec<String> = string_list(request.get("labels"))
        .into_iter()
        .map(|label| label.trim().to_string())
        .filter(|label| !label.is_empty())
        .collect();
    let assignee = request
        .get("assignee")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let query =
        request.get("query").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
    let short_query = query.filter(|text| needs_local_query(text));
    let order = match request.get("sort").and_then(Value::as_str).unwrap_or("updated") {
        "created" => "created_at",
        _ => "updated_at",
    };
    let mut results = Vec::new();
    for project in resolved {
        let host = project.remote.host.clone();
        let encoded = encode_project_path(&project.remote.project);
        let cursor_key = format!("{host} {}", project.remote.project);
        let page = cursors
            .and_then(|map| map.get(&cursor_key))
            .and_then(Value::as_str)
            .and_then(|cursor| cursor.parse::<u64>().ok())
            .unwrap_or(1)
            .max(1);
        let (involvement, also_assigned_to) =
            match issue_involvement_params(ctx, &project.root, &host, request) {
                Ok(pair) => pair,
                Err(error) => {
                    let mut entry = error.value();
                    entry["projectId"] = json!(project.project.id);
                    entry["projectTitle"] = json!(project.project.title);
                    entry["repository"] = json!(project.remote.project);
                    entry["provider"] = json!("gitlab");
                    entry["host"] = json!(host);
                    errors.push(entry);
                    continue;
                }
            };
        let mut params: Vec<(String, String)> = vec![
            ("state".into(), state.into()),
            ("order_by".into(), order.into()),
            ("sort".into(), "desc".into()),
            ("with_labels_details".into(), "true".into()),
            ("per_page".into(), limit.to_string()),
            ("page".into(), page.to_string()),
        ];
        params.extend(involvement);
        if let Some(iid) = query.and_then(query_iid) {
            params.push(("iids[]".into(), iid.to_string()));
        } else if let Some(text) = query.filter(|text| !needs_local_query(text)) {
            params.push(("search".into(), text.to_string()));
        }
        if !labels.is_empty() {
            params.push(("labels".into(), labels.join(",")));
        }
        if let Some(name) = &assignee {
            params.push(("assignee_username".into(), name.clone()));
        }
        let qs = params
            .iter()
            .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let path = format!("projects/{encoded}/issues?{qs}");
        match ctx.get(&project.root, &host, &path) {
            Ok(raw) => match parse_json(&raw, "issues") {
                Ok(Value::Array(items)) => {
                    let raw_count = items.len();
                    let kept: Vec<Value> = items
                        .iter()
                        .filter(|issue| match &also_assigned_to {
                            Some(viewer) => issue
                                .get("assignees")
                                .and_then(Value::as_array)
                                .is_some_and(|people| {
                                    people.iter().any(|person| {
                                        person
                                            .get("username")
                                            .and_then(Value::as_str)
                                            .is_some_and(|name| name.eq_ignore_ascii_case(viewer))
                                    })
                                }),
                            None => true,
                        })
                        .filter(|issue| {
                            short_query.is_none_or(|needle| matches_short_query(issue, needle))
                        })
                        .map(normalize_issue_list_item)
                        .collect();
                    let has_more = raw_count >= limit as usize;
                    let mut payload = project_payload(&project);
                    payload["items"] = Value::Array(kept);
                    payload["nextCursor"] =
                        if has_more { json!((page + 1).to_string()) } else { Value::Null };
                    results.push(payload);
                }
                _ => {
                    errors.push(json!({
                        "projectId": project.project.id,
                        "projectTitle": project.project.title,
                        "repository": project.remote.project,
                        "provider": "gitlab",
                        "host": host,
                        "reason": "operation-failed",
                        "message": "glab issues returned invalid JSON.",
                    }));
                }
            },
            Err(error) => {
                let mut entry = error.value();
                entry["projectId"] = json!(project.project.id);
                entry["projectTitle"] = json!(project.project.title);
                entry["repository"] = json!(project.remote.project);
                entry["provider"] = json!("gitlab");
                entry["host"] = json!(host);
                errors.push(entry);
            }
        }
    }
    json!({
        "ok": true,
        "type": "forge_result",
        "provider": "gitlab",
        "results": results,
        "errors": errors,
    })
}

/// Splits `glab api --include` output into its body and GitLab's `X-Next-Page` header.
/// `None` means the header was absent (fallback to the full-page heuristic); `Some(None)` means
/// GitLab said there is no next page; `Some(Some(page))` names the page that follows.
fn split_paged_response(raw: &str) -> (&str, Option<Option<u64>>) {
    if !raw.starts_with("HTTP/") {
        return (raw, None);
    }
    let (headers, body) = match raw.find("\r\n\r\n") {
        Some(at) => (&raw[..at], &raw[at + 4..]),
        None => match raw.find("\n\n") {
            Some(at) => (&raw[..at], &raw[at + 2..]),
            None => ("", ""),
        },
    };
    let mut header_next: Option<Option<u64>> = None;
    for line in headers.lines() {
        let line = line.trim_end_matches('\r');
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("x-next-page")
        {
            let value = value.trim();
            header_next = Some(value.parse::<u64>().ok().filter(|page| *page >= 1));
        }
    }
    (body, header_next)
}

fn handle_issue_detail(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    let (target, number) = match find_target(projects, request, Some(ctx.deadline)) {
        Ok(found) => found,
        Err(error) => return error,
    };
    let page = match request.get("cursor").and_then(Value::as_str).map(str::trim) {
        None | Some("") => 1usize,
        Some(cursor) => match cursor.parse::<usize>() {
            Ok(page) if page >= 1 => page,
            _ => {
                return target_failure(
                    "invalid-request",
                    "The comments cursor must be a page number.",
                );
            }
        },
    };
    let host = target.remote.host.clone();
    let encoded = encode_project_path(&target.remote.project);
    let issue_path = format!("projects/{encoded}/issues/{number}");
    let raw = match ctx.get(&target.root, &host, &issue_path) {
        Ok(raw) => raw,
        Err(error) => return failure_response(error),
    };
    let issue = match parse_json(&raw, "issue") {
        Ok(value) if value.is_object() => value,
        _ => {
            return failure_response(GlabFailure::new(
                "operation-failed",
                "glab issue returned invalid JSON.",
            ));
        }
    };
    let url = issue.get("web_url").and_then(Value::as_str).unwrap_or("");
    // Newest page first; the UI asks for older pages through the returned cursor.
    let notes_path = format!(
        "projects/{encoded}/issues/{number}/notes?per_page={MAX_NOTES}&page={page}&order_by=created_at&sort=desc&activity_filter=only_comments"
    );
    let notes_request = GlabRequest { include_headers: true, ..GlabRequest::get(&notes_path) };
    let notes_raw = match ctx.call(&target.root, &host, &notes_request) {
        Ok(raw) => raw,
        Err(error) => return failure_response(error),
    };
    let (notes_body, header_next) = split_paged_response(&notes_raw);
    let (comments, next_cursor) = match parse_json(notes_body, "issue notes") {
        Ok(Value::Array(notes)) => {
            let raw_count = notes.len();
            let mut comments: Vec<Value> = notes
                .iter()
                .filter(|note| note.get("system").and_then(Value::as_bool) != Some(true))
                .map(|note| {
                    let id = note.get("id").and_then(Value::as_u64).unwrap_or(0);
                    json!({
                        "id": format!("note-{id}"),
                        "author": note_author(note),
                        "body": note.get("body").and_then(Value::as_str).unwrap_or(""),
                        "createdAt": note.get("created_at").and_then(Value::as_str).unwrap_or(""),
                        "url": note_url(url, id),
                        "reactions": Value::Null,
                    })
                })
                .collect();
            comments.reverse();
            let next = match header_next {
                Some(next_page) => next_page,
                None => (raw_count >= MAX_NOTES).then_some((page + 1) as u64),
            };
            (comments, next.map(|next_page| next_page.to_string()))
        }
        _ => {
            return failure_response(GlabFailure::new(
                "operation-failed",
                "glab issue notes returned invalid JSON.",
            ));
        }
    };
    let total_comments =
        issue.get("user_notes_count").and_then(Value::as_i64).unwrap_or(comments.len() as i64);
    let mut data = normalize_issue_list_item(&issue);
    data["body"] = json!(issue.get("description").and_then(Value::as_str).unwrap_or(""));
    data["comments"] = Value::Array(comments);
    data["commentCount"] = json!(total_comments);
    data["commentsTruncated"] = json!(next_cursor.is_some());
    data["commentsNextCursor"] = next_cursor.map(Value::String).unwrap_or(Value::Null);
    let mut payload = project_payload(&target);
    payload["ok"] = json!(true);
    payload["type"] = json!("forge_result");
    payload["data"] = data;
    payload
}

#[cfg(test)]
fn handle_with<'a>(projects: &[Project], request: &Value, run: &'a Runner<'a>) -> Value {
    handle_with_deadline(projects, request, run, FORGE_DEADLINE)
}

#[cfg(test)]
fn handle_with_deadline<'a>(
    projects: &[Project],
    request: &Value,
    run: &'a Runner<'a>,
    timeout: Duration,
) -> Value {
    let ctx = ForgeCtx::new(run, timeout);
    dispatch_gitlab(projects, request, &ctx)
}

/// Dispatches a GitLab read under one absolute operation deadline; provider resolution time is
/// already spent out of it, so probe time and forge time together stay under the shim timeout.
pub(crate) fn handle_until(projects: &[Project], request: &Value, deadline: Instant) -> Value {
    handle_until_with(projects, request, &run_glab, deadline)
}

fn handle_until_with<'a>(
    projects: &[Project],
    request: &Value,
    run: &'a Runner<'a>,
    deadline: Instant,
) -> Value {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return failure_response(GlabFailure::new(
            "timeout",
            "The GitLab read exceeded its time budget.",
        ));
    }
    let ctx = ForgeCtx::new(run, remaining);
    dispatch_gitlab(projects, request, &ctx)
}

fn dispatch_gitlab(projects: &[Project], request: &Value, ctx: &ForgeCtx) -> Value {
    match request.get("type").and_then(Value::as_str).unwrap_or("") {
        "gitlab_pr_list" | "github_pr_list" => handle_pr_list(projects, request, ctx),
        "gitlab_pr_view" | "github_pr_view" => handle_pr_view(projects, request, ctx),
        "gitlab_pr_diff" | "github_pr_diff" => handle_pr_diff(projects, request, ctx),
        "gitlab_pr_file_contents" | "github_pr_file_contents" => {
            handle_pr_file_contents(projects, request, ctx)
        }
        "gitlab_issue_list" | "github_issue_list" => handle_issue_list(projects, request, ctx),
        "gitlab_issue_detail" | "github_issue_detail" => {
            handle_issue_detail(projects, request, ctx)
        }
        "gitlab_pr_list_stats" | "github_pr_list_stats" => {
            handle_pr_list_stats(projects, request, ctx)
        }
        other => json!({
            "ok": false,
            "reason": "invalid-request",
            "message": format!("Unknown GitLab request: {other}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helmr-gitlab-{name}-{}-{}",
            std::process::id(),
            crate::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let (ok, err) = git_support::run_git(dir, args, true).unwrap();
        assert!(ok, "git {args:?} failed: {err}");
    }

    fn project(id: &str, root: &Path) -> Project {
        Project {
            id: id.into(),
            title: "Repo".into(),
            workspace_root: root.display().to_string(),
            created_at: 0,
            updated_at: 0,
            archived_at: None,
            default_thread_env_mode: None,
            default_provider: None,
            default_model: None,
            default_runtime_mode: None,
        }
    }

    #[test]
    fn parses_https_ssh_and_self_managed_gitlab_remotes() {
        let remote = parse_gitlab_remote("https://gitlab.com/group/sub/project.git").unwrap();
        assert_eq!(remote.host, "gitlab.com");
        assert_eq!(remote.project, "group/sub/project");
        let remote = parse_gitlab_remote("git@gitlab.example.com:team/app.git").unwrap();
        let upper = parse_gitlab_remote("HTTPS://gitlab.example.com/team/app.git").unwrap();
        assert_eq!(upper.host, "gitlab.example.com");
        assert_eq!(upper.project, "team/app");
        let other_user = parse_gitlab_remote("user@gitlab.example.com:team/app.git").unwrap();
        assert_eq!(other_user.host, "gitlab.example.com");
        assert_eq!(other_user.project, "team/app");
        let scp_candidate =
            parse_remote_candidate("some.user@code.acme.dev:group/tool.git").unwrap();
        assert_eq!(scp_candidate.host, "code.acme.dev");
        assert_eq!(scp_candidate.project, "group/tool");
        let userless = parse_gitlab_remote("gitlab.example.com:group/app.git").unwrap();
        assert_eq!(userless.host, "gitlab.example.com");
        assert_eq!(userless.project, "group/app");
        assert!(parse_remote_candidate("C:/tmp/bare.git").is_none());
        assert_eq!(remote.host, "gitlab.example.com");
        assert_eq!(remote.project, "team/app");
        let remote = parse_gitlab_remote("ssh://git@code.gitlab.test:2222/team/deep/app").unwrap();
        assert_eq!(remote.host, "code.gitlab.test");
        assert_eq!(remote.project, "team/deep/app");
        let remote = parse_gitlab_remote("https://code.gitlab.test:8443/team/deep/app").unwrap();
        assert_eq!(remote.host, "code.gitlab.test:8443");
        // `internal` is not a GitLab host label, so this is not claimed.
        assert_eq!(parse_gitlab_remote("ssh://git@git.internal:2222/team/deep/app"), None);
        let remote = parse_gitlab_remote("https://code.gitlab.company.test/a/b/c").unwrap();
        assert_eq!(remote.host, "code.gitlab.company.test");
        assert_eq!(remote.project, "a/b/c");
        let remote = parse_gitlab_remote("git@altssh.gitlab.com:group/project.git").unwrap();
        assert_eq!(remote.host, "gitlab.com");
        // GitHub and local paths are not GitLab remotes.
        assert_eq!(parse_gitlab_remote("https://github.com/owner/repo.git"), None);
        assert_eq!(parse_gitlab_remote("C:/tmp/bare.git"), None);
        assert_eq!(parse_gitlab_remote("https://gitlab.com/only-one"), None);
        assert_eq!(parse_gitlab_remote(""), None);
    }

    #[test]
    fn identity_is_per_host_and_keeps_nested_groups_and_worktrees() {
        let dir = scratch("identity");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", "https://gitlab.example.com/acme/platform/api.git"]);
        let remote = gitlab_remote_for(&dir).unwrap().unwrap();
        let identity = repository_identity_for(&dir, &remote);
        assert_eq!(identity["provider"], "gitlab");
        assert_eq!(identity["canonicalKey"], "gitlab.example.com/acme/platform/api");
        assert_eq!(identity["displayName"], "acme/platform/api");
        assert_eq!(identity["owner"], "acme");
        assert_eq!(identity["name"], "api");
        assert_eq!(identity["webUrl"], "https://gitlab.example.com/acme/platform/api");

        // A linked worktree resolves the same explicit host and project identity.
        git(&dir, &["config", "user.email", "t@example.com"]);
        git(&dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-m", "init"]);
        let worktree = scratch("identity-wt");
        let _ = std::fs::remove_dir_all(&worktree);
        git(&dir, &["worktree", "add", "-b", "wt", &worktree.display().to_string()]);
        let wt_remote = gitlab_remote_for(&worktree).unwrap().unwrap();
        assert_eq!(wt_remote, remote);

        // The same project path on another GitLab host is a different repository.
        let other = parse_gitlab_remote("https://gitlab.com/acme/platform/api.git").unwrap();
        let other_identity = repository_identity_for(&dir, &other);
        assert_ne!(other_identity["canonicalKey"], identity["canonicalKey"]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    #[test]
    fn identity_absent_for_local_only_and_github_remotes() {
        let dir = scratch("identity-local");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", "C:/tmp/local-bare.git"]);
        assert!(gitlab_remote_for(&dir).unwrap().is_none());
        git(&dir, &["remote", "add", "upstream", "https://github.com/owner/repo.git"]);
        assert!(gitlab_remote_for(&dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_argv_pins_every_host() {
        assert_eq!(
            api_argv("gitlab.com", "projects/acme%2Fapp/merge_requests"),
            vec!["api", "--hostname", "gitlab.com", "projects/acme%2Fapp/merge_requests"]
        );
        assert_eq!(
            api_argv("gitlab.example.com", "projects/acme%2Fapp/issues"),
            vec!["api", "--hostname", "gitlab.example.com", "projects/acme%2Fapp/issues"]
        );
        assert_eq!(api_argv("gitlab.example.com:8443", "user"), vec!["api", "user"]);
        for argv in [
            api_argv("gitlab.com", "projects/a%2Fb/merge_requests/1"),
            api_argv("gitlab.example.com", "projects/a%2Fb/issues"),
        ] {
            assert!(!argv.iter().any(|arg| matches!(arg.as_str(), "--method" | "-X" | "--input")));
        }
    }

    #[test]
    fn missing_glab_reports_cli_missing_and_never_shells_out() {
        let dir = scratch("missing-glab");
        let error = run_glab_with(
            "helmr-glab-definitely-missing",
            &dir,
            "gitlab.com",
            &GlabRequest::get("user"),
        )
        .unwrap_err();
        assert_eq!(error.reason, "cli-missing");
        assert!(error.message.contains("glab"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_glab_failures_and_redacts_secrets() {
        assert_eq!(
            classify_glab_failure("You are not logged into glab.com", "").reason,
            "cli-unauthenticated"
        );
        assert_eq!(classify_glab_failure("HTTP 403 Forbidden", "").reason, "denied");
        assert_eq!(classify_glab_failure("HTTP 429 Too Many Requests", "").reason, "rate-limited");
        assert_eq!(
            classify_glab_failure("dial tcp: lookup gitlab.example.com: no such host", "").reason,
            "offline"
        );
        assert_eq!(classify_glab_failure("404 Not Found", "").reason, "not-found");
        let error = classify_glab_failure(
            "fatal: Authorization: Bearer glpat-SECRETTOKEN123 at https://user:p4ss@gitlab.example.com/x token=abc",
            "",
        );
        assert_eq!(error.reason, "operation-failed");
        assert!(!error.message.contains("SECRETTOKEN123"), "{}", error.message);
        assert!(!error.message.contains("p4ss"), "{}", error.message);
        assert!(!error.message.contains("abc"), "{}", error.message);
        assert!(error.message.contains("[redacted]"));
    }

    fn gitlab_repo(name: &str, url: &str) -> (PathBuf, Project) {
        let dir = scratch(name);
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", url]);
        let project = project("p1", &dir);
        (dir, project)
    }

    #[test]
    fn pr_list_maps_gitlab_mrs_with_explicit_host_and_provider() {
        let (dir, project) =
            gitlab_repo("list", "https://gitlab.example.com/acme/platform/api.git");
        let mr = r#"[
          {"iid": 7, "title": "Add button", "web_url": "https://gitlab.example.com/acme/platform/api/-/merge_requests/7",
           "author": {"username": "ada", "name": "Ada"}, "source_branch": "feat/button", "target_branch": "main",
           "state": "opened", "draft": true, "has_conflicts": false, "detailed_merge_status": "mergeable",
           "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
           "labels": [{"name": "ui", "color": "ff0000"}]}
        ]"#;
        let run = move |_root: &Path,
                        host: &str,
                        req: &GlabRequest|
              -> Result<String, GlabFailure> {
            let path = req.path;
            assert_eq!(host, "gitlab.example.com");
            if path == "graphql" {
                return Ok(r#"{"data": {"metadata": {"enterprise": true}, "project": {"mergeRequests": {"nodes": [
                    {"iid": "7", "approved": true, "approvedBy": {"nodes": [{"username": "carol"}]}, "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "UNREVIEWED"}}, {"username": "bob", "mergeRequestInteraction": {"reviewState": "APPROVED"}}]}, "headPipeline": {"status": "success"}}
                ]}}}}"#.to_string());
            }
            if path == "user" {
                return Ok(r#"{"username": "ada"}"#.to_string());
            }
            assert!(path.starts_with("projects/acme%2Fplatform%2Fapi/merge_requests?"), "{path}");
            assert!(path.contains("state=opened"));
            Ok(mr.to_string())
        };
        let reply = handle_with(
            &[project],
            &json!({"type": "github_pr_list", "state": "open", "limit": 10}),
            &run,
        );
        assert_eq!(reply["ok"], true);
        let result = &reply["results"][0];
        assert_eq!(result["provider"], "gitlab");
        assert_eq!(result["host"], "gitlab.example.com");
        assert_eq!(result["repository"], "acme/platform/api");
        let item = &result["items"][0];
        assert_eq!(item["number"], 7);
        assert_eq!(item["state"], "OPEN");
        assert_eq!(item["isDraft"], true);
        assert_eq!(item["mergeable"], "MERGEABLE");
        assert_eq!(item["author"]["login"], "ada");
        assert_eq!(item["statusCheckRollup"][0]["state"], "SUCCESS");
        assert_eq!(
            item["reviewDecision"], "APPROVED",
            "normal list carries verdicts, string iids included"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_view_and_diff_read_fixture_payloads_only() {
        let (dir, project) = gitlab_repo("view", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 3, "title": "Fix", "description": "Body", "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3",
            "author": {"username": "ada", "name": "Ada"}, "source_branch": "fix", "target_branch": "main",
            "state": "opened", "sha": "abc123", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z",
            "labels": ["bug"], "changes_count": "2+", "head_pipeline": {"id": 9, "status": "failed", "web_url": "https://gitlab.example.com/acme/api/-/pipelines/9"}}"#;
        let discussions = r#"[{"notes": [{"id": 11, "system": false, "body": "Nice", "created_at": "2026-01-02T00:00:00Z", "author": {"username": "bob"}},
            {"id": 12, "system": false, "body": "Inline", "created_at": "2026-01-02T00:01:00Z", "author": {"username": "bob"},
             "position": {"new_path": "src/lib.rs", "new_line": 5, "old_path": "src/lib.rs", "old_line": 4}}]}]"#;
        let approvals = r#"{"approved": true, "approved_by": [{"user": {"username": "carol", "name": "Carol"}}]}"#;
        let commits =
            r#"[{"id": "abc123", "title": "Fix it", "created_at": "2026-01-01T01:00:00Z"}]"#;
        let stats = r#"{"data": {"project": {"mergeRequests": {"nodes": [{"iid": "3", "diffStatsSummary": {"additions": 3, "deletions": 1}}]}}}}"#;
        let changes = r#"{"changes": [{"old_path": "src/lib.rs", "new_path": "src/lib.rs", "new_file": false, "deleted_file": false, "renamed_file": false, "too_large": false, "diff": "@@ -1,2 +1,3 @@\n a\n-b\n+c\n+d\n"}, {"old_path": "b.txt", "new_path": "b.txt", "new_file": true, "deleted_file": false, "renamed_file": false, "too_large": false, "diff": "@@ -0,0 +1 @@\n+new\n"}]}"#;
        let run =
            move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                let path = req.path;
                let body = if path.ends_with("/merge_requests/3") {
                    mr
                } else if path.contains("/merge_requests/3/discussions") {
                    discussions
                } else if path.contains("/merge_requests/3/approvals") {
                    approvals
                } else if path.contains("/merge_requests/3/commits") {
                    commits
                } else if path == "graphql" {
                    stats
                } else if path.contains("/merge_requests/3/changes") {
                    changes
                } else {
                    return Err(GlabFailure::new("not-found", "fixture has no answer"));
                };
                Ok(body.to_string())
            };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["provider"], "gitlab");
        let data = &reply["data"];
        assert_eq!(data["title"], "Fix");
        assert_eq!(data["headRefOid"], "abc123");
        assert_eq!(data["changedFiles"], 2);
        assert_eq!(data["additions"], 3);
        assert_eq!(data["deletions"], 1);
        assert_eq!(data["reviewDecision"], "APPROVED");
        assert_eq!(data["statusCheckRollup"][0]["state"], "FAILURE");
        assert_eq!(data["comments"][0]["body"], "Nice");
        assert_eq!(data["comments"][0]["author"]["login"], "bob");
        assert_eq!(data["reviewComments"][0]["path"], "src/lib.rs");
        assert_eq!(data["reviewComments"][0]["line"], 5);
        assert_eq!(data["commits"][0]["oid"], "abc123");
        assert_eq!(data["reviews"][0]["state"], "APPROVED");
        assert_eq!(data["reviews"][0]["author"]["login"], "carol");

        let diff = handle_with(
            &[project],
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(diff["ok"], true);
        let patch = diff["patch"].as_str().unwrap();
        assert!(patch.contains("diff --git a/src/lib.rs b/src/lib.rs"));
        assert!(patch.contains("--- a/src/lib.rs"));
        assert!(patch.contains("+++ b/src/lib.rs"));
        assert!(patch.contains("diff --git a/b.txt b/b.txt"));
        assert!(patch.contains("--- /dev/null"));
        assert_eq!(diff["truncated"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_list_and_detail_map_gitlab_issues_and_notes() {
        let (dir, project) = gitlab_repo("issues", "https://gitlab.com/acme/shop.git");
        let issues = r#"[{"iid": 5, "title": "Broken", "web_url": "https://gitlab.com/acme/shop/-/issues/5",
            "state": "opened", "author": {"username": "ada", "name": "Ada"}, "labels": [{"name": "bug", "color": "d73a4a"}],
            "assignees": [{"username": "bob", "name": "Bob"}], "user_notes_count": 2,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z", "closed_at": null}]"#;
        let detail = r#"{"iid": 5, "title": "Broken", "description": "It breaks", "web_url": "https://gitlab.com/acme/shop/-/issues/5",
            "state": "opened", "author": {"username": "ada", "name": "Ada"}, "labels": [], "assignees": [],
            "user_notes_count": 1, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z", "closed_at": null}"#;
        let notes = r#"[{"id": 21, "system": false, "body": "Confirmed", "author": {"username": "bob"}, "created_at": "2026-01-02T00:00:00Z"}]"#;
        let run =
            move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                let path = req.path;
                let body = if path.ends_with("/issues/5") {
                    detail
                } else if path.contains("/issues/5/notes") {
                    notes
                } else if path.contains("/issues?") {
                    issues
                } else {
                    return Err(GlabFailure::new("not-found", "fixture has no answer"));
                };
                Ok(body.to_string())
            };
        let list = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "limit": 10}),
            &run,
        );
        assert_eq!(list["ok"], true, "{list}");
        let result = &list["results"][0];
        assert_eq!(result["provider"], "gitlab");
        assert_eq!(result["host"], "gitlab.com");
        assert_eq!(result["repository"], "acme/shop");
        assert_eq!(result["items"][0]["number"], 5);
        assert_eq!(result["items"][0]["url"], "https://gitlab.com/acme/shop/-/issues/5");
        assert_eq!(result["items"][0]["comments"], 2);
        assert_eq!(result["nextCursor"], Value::Null);

        let detail_reply = handle_with(
            &[project],
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5"}),
            &run,
        );
        assert_eq!(detail_reply["ok"], true, "{detail_reply}");
        assert_eq!(detail_reply["data"]["body"], "It breaks");
        assert_eq!(detail_reply["data"]["comments"][0]["author"]["login"], "bob");
        assert_eq!(detail_reply["data"]["comments"][0]["body"], "Confirmed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_without_gitlab_remote_returns_honest_error_and_empty_list() {
        let dir = scratch("no-remote");
        git(&dir, &["init"]);
        let project = project("p-local", &dir);
        let run = |_: &Path, _: &str, _: &GlabRequest| -> Result<String, GlabFailure> {
            panic!("no glab call may run for a project without a GitLab remote")
        };
        let reply =
            handle_with(&[project], &json!({"type": "github_pr_list", "state": "open"}), &run);
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["results"].as_array().unwrap().len(), 0);
        let errors = reply["errors"].as_array().unwrap();
        assert_eq!(errors[0]["reason"], "no-gitlab-remote");
        assert_eq!(errors[0]["provider"], "gitlab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_env_pins_target_and_isolates_default_host_tokens() {
        let inherited = |key: &str| match key {
            "GITLAB_HOST" => Some("gitlab.corp".into()),
            "GITLAB_TOKEN" | "GITLAB_ACCESS_TOKEN" | "OAUTH_TOKEN" => Some("secret".into()),
            _ => None,
        };
        let same = glab_child_env("gitlab.corp", &inherited);
        assert!(same.contains(&("GITLAB_HOST".into(), "gitlab.corp".into())));
        assert!(!same.iter().any(|(key, _)| key == "GITLAB_TOKEN"));
        let other = glab_child_env("gitlab.com", &inherited);
        assert!(other.contains(&("GITLAB_HOST".into(), "gitlab.com".into())));
        for cleared in ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN", "CI_JOB_TOKEN"] {
            assert!(other.contains(&(cleared.into(), String::new())), "{cleared} must be cleared");
        }
        let none = |_: &str| None;
        assert!(
            glab_child_env("gitlab.example.com", &none)
                .iter()
                .any(|(key, value)| key == "GITLAB_TOKEN" && value.is_empty())
        );
        assert!(!glab_child_env("gitlab.com", &none).iter().any(|(key, _)| key == "GITLAB_TOKEN"));
        let port = glab_child_env("gitlab.example.com:8443", &inherited);
        assert!(port.contains(&("GITLAB_HOST".into(), "gitlab.example.com:8443".into())));
        assert!(port.iter().any(|(key, value)| key == "GITLAB_TOKEN" && value.is_empty()));
    }

    #[test]
    fn redaction_is_character_safe_around_non_ascii_text() {
        for text in [
            "€€€ secret",
            "abc€ glpat-SECRET123",
            "ü€é Bearer SECRET123",
            "日本語 token=SECRET123",
            "€€€https://user:pass@host/x",
        ] {
            let redacted = redact(text);
            assert!(!redacted.contains("SECRET123"), "{redacted}");
            assert!(!redacted.contains("pass"), "{redacted}");
        }
        for text in [
            "private_token=SECRET123&x=1",
            "access_token=SECRET123",
            "Authorization: Basic QWxhZGRpbjpvcGVuc2VzYW1l",
            "PRIVATE-TOKEN: SECRET123",
            "JOB-TOKEN: SECRET123",
        ] {
            let redacted = redact(text);
            assert!(!redacted.contains("SECRET123"), "{redacted}");
            assert!(!redacted.contains("QWxhZGRpbjpvcGVuc2VzYW1l"), "{redacted}");
            assert!(redacted.contains("[redacted]"), "{redacted}");
        }
        let redacted = redact("éé€glpat-SECRET123 ok");
        assert!(redacted.contains("[redacted]"), "{redacted}");
        assert!(!redacted.contains("SECRET123"), "{redacted}");
        assert!(redacted.contains("ok"));
        assert_eq!(redact("é€ plain"), "é€ plain");
    }

    fn view_runner(
        inject: Option<(&'static str, u8)>,
    ) -> impl Fn(&Path, &str, &GlabRequest) -> Result<String, GlabFailure> + Sync {
        move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            let path = req.path;
            let mr = r#"{"iid": 3, "title": "Fix", "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3", "state": "opened", "sha": "abc"}"#;
            let (key, body) = if path.ends_with("/merge_requests/3") {
                ("main", mr)
            } else if path.contains("/discussions") {
                ("discussions", "[]")
            } else if path.contains("/approvals") {
                ("approvals", r#"{"approved": false, "approved_by": []}"#)
            } else if path.contains("/commits") {
                ("commits", "[]")
            } else if path == "graphql" {
                (
                    "stats",
                    r#"{"data": {"project": {"mergeRequests": {"nodes": [{"iid": "3", "diffStatsSummary": {"additions": 2, "deletions": 1}}]}}}}"#,
                )
            } else {
                return Err(GlabFailure::new("not-found", "fixture has no answer"));
            };
            if let Some((target, mode)) = inject
                && key == target
            {
                return match mode {
                    1 => Err(classify_glab_failure("HTTP 403 Forbidden", "")),
                    2 => Ok("not json".to_string()),
                    3 => Err(classify_glab_failure("404 Not Found", "")),
                    _ => Ok(body.to_string()),
                };
            }
            Ok(body.to_string())
        }
    }

    #[test]
    fn secondary_endpoint_failures_are_reported_instead_of_empty_sections() {
        let (dir, project) = gitlab_repo("secondary", "https://gitlab.example.com/acme/api.git");
        let view = |run: &Runner| {
            handle_with(
                std::slice::from_ref(&project),
                &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
                run,
            )
        };
        for key in ["discussions", "approvals", "commits"] {
            let denied = view_runner(Some((key, 1)));
            let reply = view(&denied);
            assert_eq!(reply["ok"], false, "{key} denied must not look empty: {reply}");
            assert_eq!(reply["reason"], "denied", "{key}");
            let malformed = view_runner(Some((key, 2)));
            let reply = view(&malformed);
            assert_eq!(reply["ok"], false, "{key} malformed JSON must fail: {reply}");
            assert_eq!(reply["reason"], "operation-failed", "{key}");
        }
        // A CE host that does not serve approvals (404) reports no verdict, not a fake empty one.
        let unsupported = view_runner(Some(("approvals", 3)));
        let reply = view(&unsupported);
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["reviewDecision"], Value::Null);
        assert_eq!(reply["data"]["reviews"], json!([]));

        let notes_run = |_: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            let path = req.path;
            if path.contains("/issues/5/notes") {
                return Err(classify_glab_failure("HTTP 403 Forbidden", ""));
            }
            if path.ends_with("/issues/5") {
                return Ok(r#"{"iid": 5, "title": "Broken", "web_url": "https://gitlab.example.com/acme/api/-/issues/5", "state": "opened"}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5"}),
            &notes_run,
        );
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["reason"], "denied");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_list_resolves_me_and_uses_batched_review_verdicts() {
        let (dir, project) = gitlab_repo("filters", "https://gitlab.example.com/acme/api.git");
        let mrs = r#"[
          {"iid": 1, "title": "Approved", "author": {"username": "ada"}, "state": "opened", "web_url": "u1", "updated_at": "2026-01-05T00:00:00Z"},
          {"iid": 2, "title": "Mine", "author": {"username": "ada"}, "state": "opened", "web_url": "u2", "updated_at": "2026-01-04T00:00:00Z"},
          {"iid": 3, "title": "Changes", "author": {"username": "bob"}, "state": "opened", "web_url": "u3", "updated_at": "2026-01-03T00:00:00Z"},
          {"iid": 4, "title": "Needs review", "author": {"username": "bob"}, "state": "opened", "web_url": "u4", "updated_at": "2026-01-02T00:00:00Z"},
          {"iid": 5, "title": "No verdict", "author": {"username": "bob"}, "state": "opened", "web_url": "u5", "updated_at": "2026-01-01T00:00:00Z"}
        ]"#;
        let graphql = r#"{"data": {"metadata": {"enterprise": true}, "project": {"mergeRequests": {"nodes": [
            {"iid": "1", "approved": true, "approvedBy": {"nodes": [{"username": "carol"}]}, "reviewers": {"nodes": []}},
            {"iid": "2", "approved": null, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}},
            {"iid": "3", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": [{"username": "dana", "mergeRequestInteraction": {"reviewState": "REQUESTED_CHANGES"}}]}},
            {"iid": "4", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}},
            {"iid": "5", "approved": null, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}}
        ]}}}}"#;
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            match req.path {
                "user" => {
                    calls.lock().unwrap().push("user".into());
                    Ok(r#"{"username": "ada"}"#.into())
                }
                "graphql" => {
                    calls.lock().unwrap().push("graphql".into());
                    assert_eq!(req.method, Some("POST"));
                    let body: Value =
                        serde_json::from_str(req.stdin.unwrap_or("")).map_err(|_| {
                            GlabFailure::new("operation-failed", "graphql body was not JSON")
                        })?;
                    assert_eq!(body["query"], LIST_STATES_GRAPHQL_QUERY);
                    assert_eq!(body["variables"]["fullPath"], "acme/api");
                    assert_eq!(body["variables"]["iids"].as_array().map(Vec::len), Some(5));
                    Ok(graphql.to_string())
                }
                path => {
                    calls.lock().unwrap().push(path.to_string());
                    if path.starts_with("projects/acme%2Fapi/merge_requests?") {
                        Ok(mrs.to_string())
                    } else {
                        Err(GlabFailure::new("not-found", "no fixture"))
                    }
                }
            }
        };
        let list = |filters: Value| {
            handle_with(
                std::slice::from_ref(&project),
                &json!({"type": "github_pr_list", "state": "open", "limit": 10, "filters": filters}),
                &run,
            )
        };
        let numbers = |reply: &Value| -> Vec<u64> {
            reply["results"][0]["items"]
                .as_array()
                .map(|items| {
                    items.iter().filter_map(|item| item["number"].as_u64()).collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        for author in ["me", "@me"] {
            calls.lock().unwrap().clear();
            let reply = list(json!({ "author": author }));
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(numbers(&reply), vec![1, 2], "author {author}");
            assert!(calls.lock().unwrap().iter().any(|call| call.contains("author_username=ada")));
            assert_eq!(reply["results"][0]["items"][0]["author"]["login"], "ada");
        }
        calls.lock().unwrap().clear();
        let approved = list(json!({ "review": "approved" }));
        assert_eq!(numbers(&approved), vec![1]);
        let graphql_calls = calls.lock().unwrap().iter().filter(|call| *call == "graphql").count();
        assert_eq!(graphql_calls, 1, "verdicts must be one batched GraphQL call");
        assert!(!calls.lock().unwrap().iter().any(|call| call.contains("/approvals")));
        assert_eq!(numbers(&list(json!({ "review": "changes-requested" }))), vec![3]);
        assert_eq!(numbers(&list(json!({ "review": "review-required" }))), vec![4]);
        assert_eq!(numbers(&list(json!({ "review": "none" }))), vec![2, 5]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unlabelled_hosts_need_glab_auth_confirmation() {
        let status = "git.acme.dev\n  ✓ Logged in to git.acme.dev as alice (token)\n  ✓ Git operations for git.acme.dev configured to use ssh protocol.\nother.example.com\n  ✗ Not logged in to other.example.com\n";
        let hosts = parse_auth_status_hosts(status);
        assert_eq!(hosts, vec!["git.acme.dev".to_string()]);
        assert!(parse_auth_status_hosts("You are not logged into any GitLab hosts.").is_empty());
        let with_api = "git.acme.dev\n  ✓ Logged in to git.acme.dev as alice (token)\n  ✓ REST API Endpoint: https://api.acme.dev/api/v4/\n";
        let hosts_with_api = parse_auth_status_hosts(with_api);
        assert_eq!(hosts_with_api, vec!["git.acme.dev".to_string(), "api.acme.dev".to_string()]);
        let api_candidate = parse_remote_candidate("https://api.acme.dev/acme/tool.git").unwrap();
        assert_eq!(
            refine_unknown_remote(&api_candidate, &hosts_with_api).unwrap().host,
            "api.acme.dev"
        );
        assert!(refine_unknown_remote(&api_candidate, &hosts).is_none());

        let candidate = parse_remote_candidate("https://git.acme.dev/acme/tool.git").unwrap();
        assert_eq!(candidate.host, "git.acme.dev");
        assert!(parse_gitlab_remote("https://git.acme.dev/acme/tool.git").is_none());
        let refined = refine_unknown_remote(&candidate, &hosts).unwrap();
        assert_eq!(refined.host, "git.acme.dev");
        assert_eq!(refined.project, "acme/tool");
        assert!(refine_unknown_remote(&candidate, &[]).is_none());
        assert!(refine_unknown_remote(&candidate, &["other.example.com".to_string()]).is_none());

        let dir = scratch("unlabelled");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", "https://git.acme.invalid/acme/tool.git"]);
        // A successful probe with zero hosts leaves the unlabelled host unclaimed.
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        seed_auth_cache_for_test(Vec::new(), None);
        assert!(gitlab_remote_for(&dir).unwrap().is_none());
        // A failed probe keeps the classified failure instead of pretending zero hosts.
        seed_auth_cache_for_test(
            Vec::new(),
            Some(GlabFailure::new("cli-missing", "The GitLab CLI (glab) is not installed.")),
        );
        let error = gitlab_remote_for(&dir).unwrap_err();
        assert!(error.contains("not installed"), "{error}");
        reset_auth_cache_for_test();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_list_filter_pagination_reaches_older_matching_rows() {
        let (dir, project) = gitlab_repo("paged-filter", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path == "graphql" {
                calls.lock().unwrap().push("graphql".into());
                let body: Value = serde_json::from_str(req.stdin.unwrap_or("")).unwrap();
                let iids: Vec<String> = body["variables"]["iids"]
                    .as_array()
                    .map(|items| {
                        items.iter().filter_map(Value::as_str).map(str::to_string).collect()
                    })
                    .unwrap_or_default();
                let nodes: Vec<String> = iids
                    .iter()
                    .map(|iid| {
                        if iid.parse::<u64>().unwrap() > 100 {
                            format!(r#"{{"iid": "{iid}", "approved": true, "approvedBy": {{"nodes": [{{"username": "carol"}}]}}, "reviewers": {{"nodes": []}}}}"#)
                        } else {
                            format!(r#"{{"iid": "{iid}", "approved": null, "approvedBy": {{"nodes": []}}, "reviewers": {{"nodes": []}}}}"#)
                        }
                    })
                    .collect();
                return Ok(format!(
                    r#"{{"data": {{"metadata": {{"enterprise": true}}, "project": {{"mergeRequests": {{"nodes": [{}]}}}}}}}}"#,
                    nodes.join(",")
                ));
            }
            calls.lock().unwrap().push(req.path.to_string());
            if req.path.starts_with("projects/acme%2Fapi/merge_requests?") {
                if req.path.contains("page=2") {
                    let items: Vec<String> = [101u64, 102]
                        .iter()
                        .map(|iid| format!(r#"{{"iid": {iid}, "title": "Older {iid}", "author": {{"username": "ada"}}, "state": "opened", "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/{iid}"}}"#))
                        .collect();
                    return Ok(format!("[{}]", items.join(",")));
                }
                let items: Vec<String> = (1..=100u64)
                    .map(|iid| format!(r#"{{"iid": {iid}, "title": "New {iid}", "author": {{"username": "ada"}}, "state": "opened", "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/{iid}"}}"#))
                    .collect();
                return Ok(format!("[{}]", items.join(",")));
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "limit": 2, "filters": {"review": "approved"}}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let result = &reply["results"][0];
        let numbers: Vec<u64> = result["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["number"].as_u64())
            .collect();
        assert_eq!(
            numbers,
            vec![101, 102],
            "older approved MRs beyond the first page must be found"
        );
        assert_eq!(result["truncated"], false);
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.iter().filter(|call| *call == "graphql").count(), 2);
            let rest: Vec<&String> =
                calls.iter().filter(|call| call.starts_with("projects/")).collect();
            assert_eq!(rest.len(), 2);
            assert!(rest[0].contains("approved_by_usernames%5B%5D=Any"), "{}", rest[0]);
        }

        let none = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "limit": 2, "filters": {"review": "none"}}),
            &run,
        );
        assert_eq!(none["ok"], true, "{none}");
        assert_eq!(none["results"][0]["items"].as_array().map(Vec::len), Some(2));
        assert_eq!(none["results"][0]["truncated"], true, "more clearing rows remain");
        let none_path = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|call| call.starts_with("projects/"))
            .cloned()
            .unwrap_or_default();
        assert!(none_path.contains("approved_by_ids%5B%5D=None"), "{none_path}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reviewing_involvement_drops_merge_requests_the_viewer_already_reviewed() {
        let (dir, project) = gitlab_repo("reviewing", "https://gitlab.example.com/acme/api.git");
        let mrs = r#"[
          {"iid": 1, "title": "Mine approved", "author": {"username": "ada"}, "state": "opened", "web_url": "u1"},
          {"iid": 2, "title": "Bob reviewed", "author": {"username": "bob"}, "state": "opened", "web_url": "u2"},
          {"iid": 3, "title": "Mine reviewed", "author": {"username": "carl"}, "state": "opened", "web_url": "u3"},
          {"iid": 4, "title": "Mine wants changes", "author": {"username": "dana"}, "state": "opened", "web_url": "u4"},
          {"iid": 5, "title": "Pending my review", "author": {"username": "erin"}, "state": "opened", "web_url": "u5"}
        ]"#;
        let graphql = r#"{"data": {"metadata": {"enterprise": false}, "project": {"mergeRequests": {"nodes": [
            {"iid": "1", "approved": true, "approvedBy": {"nodes": [{"username": "ada"}]}, "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "APPROVED"}}]}},
            {"iid": "2", "approved": null, "approvedBy": {"nodes": []}, "reviewers": {"nodes": [{"username": "bob", "mergeRequestInteraction": {"reviewState": "APPROVED"}}]}},
            {"iid": "3", "approved": null, "approvedBy": {"nodes": []}, "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "REVIEWED"}}]}},
            {"iid": "4", "approved": null, "approvedBy": {"nodes": []}, "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "REQUESTED_CHANGES"}}]}},
            {"iid": "5", "approved": null, "approvedBy": {"nodes": []}, "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "UNREVIEWED"}}]}}
        ]}}}}"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            match req.path {
                "user" => Ok(r#"{"username": "ada"}"#.into()),
                "graphql" => Ok(graphql.to_string()),
                path if path.starts_with("projects/acme%2Fapi/merge_requests?") => {
                    assert!(path.contains("reviewer_username=ada"), "{path}");
                    Ok(mrs.to_string())
                }
                _ => Err(GlabFailure::new("not-found", "no fixture")),
            }
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "limit": 10, "involvement": "reviewing"}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let numbers: Vec<u64> = reply["results"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["number"].as_u64())
            .collect();
        assert_eq!(numbers, vec![2, 5], "only MRs the viewer has not answered");
        let result = &reply["results"][0];
        assert_eq!(result["viewer"], "ada", "viewer reaches the UI viewers map");
        let items = result["items"].as_array().unwrap();
        let pending = items.iter().find(|item| item["number"] == 5).unwrap();
        assert_eq!(pending["viewer"], "ada");
        assert_eq!(
            pending["viewerReviewRequested"], true,
            "UNREVIEWED reviewer is a pending request"
        );
        let other = items.iter().find(|item| item["number"] == 2).unwrap();
        assert_eq!(other["viewerReviewRequested"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn authored_list_carries_viewer_for_the_ui_contract() {
        let (dir, project) = gitlab_repo("authored", "https://gitlab.example.com/acme/api.git");
        let mrs = r#"[{"iid": 1, "title": "Mine", "author": {"username": "ada"}, "state": "opened", "web_url": "u1"}]"#;
        let graphql = r#"{"data": {"metadata": {"enterprise": false}, "project": {"mergeRequests": {"nodes": [
            {"iid": "1", "approved": null, "approvedBy": {"nodes": []}, "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "UNREVIEWED"}}]}}
        ]}}}}"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            match req.path {
                "user" => Ok(r#"{"username": "ada"}"#.to_string()),
                "graphql" => Ok(graphql.to_string()),
                path if path.starts_with("projects/acme%2Fapi/merge_requests?") => {
                    assert!(path.contains("author_username=ada"), "{path}");
                    Ok(mrs.to_string())
                }
                _ => Err(GlabFailure::new("not-found", "no fixture")),
            }
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "limit": 10, "involvement": "authored"}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let result = &reply["results"][0];
        assert_eq!(result["viewer"], "ada");
        let item = &result["items"][0];
        assert_eq!(item["author"]["login"], "ada");
        assert_eq!(item["viewer"], "ada");
        assert_eq!(item["viewerReviewRequested"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_uses_paged_diffs_and_keeps_gitlab_side_truncation() {
        let (dir, project) = gitlab_repo("diff-paged", "https://gitlab.example.com/acme/api.git");
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.contains("/diffs?") {
                if req.path.contains("page=1") {
                    let mut entries: Vec<String> = vec![
                        r#"{"old_path": "big.bin", "new_path": "big.bin", "new_file": false, "deleted_file": false, "renamed_file": false, "collapsed": true, "too_large": false, "diff": ""}"#.to_string(),
                    ];
                    for at in 2..=30u64 {
                        entries.push(format!(r#"{{"old_path": "f{at}.txt", "new_path": "f{at}.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-a\n+b\n"}}"#));
                    }
                    return Ok(format!("[{}]", entries.join(",")));
                }
                return Ok(r#"[{"old_path": "last.txt", "new_path": "last.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-x\n+y\n"}]"#.to_string());
            }
            if req.path.contains("/changes") {
                panic!("paged /diffs must not fall back to /changes while it answers");
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["truncated"], true, "a collapsed entry marks the diff truncated");
        assert_eq!(reply["withheldPaths"], json!(["big.bin"]));
        let patch = reply["patch"].as_str().unwrap();
        assert!(patch.contains("diff --git a/big.bin b/big.bin\n"), "{patch}");
        assert!(!patch.contains("Binary files"));
        assert!(patch.contains("diff --git a/f30.txt b/f30.txt"));
        assert!(patch.contains("diff --git a/last.txt b/last.txt"), "second page must be included");

        let legacy_run = |_root: &Path,
                          _host: &str,
                          req: &GlabRequest|
         -> Result<String, GlabFailure> {
            if req.path.contains("/diffs?") {
                return Err(classify_glab_failure("404 Not Found", ""));
            }
            if req.path.contains("/changes") {
                assert!(req.path.contains("access_raw_diffs=true"), "{}", req.path);
                return Ok(r#"{"overflow": true, "changes_count": "5+", "changes": [{"old_path": "a.txt", "new_path": "a.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-a\n+b\n"}]}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let legacy = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &legacy_run,
        );
        assert_eq!(legacy["ok"], true, "{legacy}");
        assert_eq!(legacy["truncated"], true, "overflow/changes_count+ marks truncated");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_headers_cover_deleted_renamed_quoted_and_withheld_entries() {
        let slice = build_patch_entries(&[
            json!({"old_path": "gone.txt", "new_path": "gone.txt", "deleted_file": true, "a_mode": "100755", "diff": "@@ -1 +0,0 @@\n-bye\n"}),
            json!({"old_path": "old name.rs", "new_path": "new name.rs", "renamed_file": true, "diff": ""}),
            json!({"old_path": "old edited.rs", "new_path": "new edited.rs", "renamed_file": true, "diff": "@@ -1 +1 @@\n-a\n+b\n"}),
            json!({"old_path": "huge.zip", "new_path": "huge.zip", "too_large": true, "diff": ""}),
        ]);
        assert!(slice.truncated);
        assert_eq!(slice.withheld_paths, vec!["huge.zip".to_string()]);
        let patch = slice.patch;
        assert!(patch.contains("diff --git a/gone.txt b/gone.txt\n"), "{patch}");
        assert!(patch.contains("deleted file mode 100755\n"), "{patch}");
        assert!(patch.contains("+++ /dev/null\n"), "{patch}");
        assert!(patch.contains("diff --git \"a/old name.rs\" \"b/new name.rs\"\n"), "{patch}");
        assert!(patch.contains("similarity index 100%\n"), "{patch}");
        assert!(patch.contains("rename from \"old name.rs\"\n"), "{patch}");
        assert!(patch.contains("rename to \"new name.rs\"\n"), "{patch}");
        assert!(
            patch.contains("diff --git \"a/old edited.rs\" \"b/new edited.rs\"\nrename from \"old edited.rs\"\nrename to \"new edited.rs\"\n"),
            "{patch}"
        );
        assert!(
            patch.contains("rename from \"old edited.rs\"\nrename to \"new edited.rs\"\n--- \"a/old edited.rs\"\n+++ \"b/new edited.rs\"\n@@ -1 +1 @@"),
            "renamed-with-hunks omits unknown similarity: {patch}"
        );
        assert!(!patch.contains("similarity index 0%"), "{patch}");
        assert_eq!(patch.matches("similarity index").count(), 1, "{patch}");
        assert!(
            patch.contains("diff --git a/huge.zip b/huge.zip\n--- a/huge.zip\n+++ b/huge.zip\n"),
            "{patch}"
        );
        assert!(patch.ends_with("\n"));
    }

    #[test]
    fn file_contents_build_encoded_path_and_ref_and_reject_deleted_or_binary() {
        let (dir, project) =
            gitlab_repo("file-contents", "https://gitlab.example.com/acme/api.git");
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.contains("/repository/files/src%2Fdir%2Fmy%20file.rs/raw?ref=abc123") {
                return Ok("hello\n".to_string());
            }
            if req.path.contains("/repository/files/bad.bin/raw?ref=abc123") {
                return Ok("bin\u{0}ary".to_string());
            }
            if req.path.contains("/repository/files/head.txt/raw?ref=headsha") {
                return Ok("at head".to_string());
            }
            if req.path == "projects/acme%2Fapi/merge_requests/3" {
                return Ok(r#"{"iid": 3, "sha": "headsha", "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3"}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_file_contents", "projectId": "p1", "number": 3, "newPath": "src/dir/my file.rs", "commit": "abc123"}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["path"], "src/dir/my file.rs");
        assert_eq!(reply["commit"], "abc123");
        assert_eq!(reply["sizeBytes"], 6);
        assert_eq!(reply["newContents"], "hello\n");

        let at_head = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_file_contents", "projectId": "p1", "number": 3, "path": "head.txt"}),
            &run,
        );
        assert_eq!(at_head["ok"], true, "{at_head}");
        assert_eq!(at_head["commit"], "headsha");
        assert_eq!(at_head["newContents"], "at head");

        let binary = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_file_contents", "projectId": "p1", "number": 3, "path": "bad.bin", "commit": "abc123"}),
            &run,
        );
        assert_eq!(binary["ok"], false);
        assert_eq!(binary["reason"], "binary-file");

        let deleted = handle_with(
            &[project],
            &json!({"type": "github_pr_file_contents", "projectId": "p1", "number": 3, "path": "gone.txt", "commit": "abc123", "changeType": "deleted"}),
            &run,
        );
        assert_eq!(deleted["ok"], false);
        assert_eq!(deleted["reason"], "unsupported-change");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assigned_issue_filter_sends_one_assignee_parameter_and_keeps_viewer_rows() {
        let (dir, project) = gitlab_repo("assigned", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            match req.path {
                "user" => Ok(r#"{"username": "ada"}"#.into()),
                path if path.starts_with("projects/acme%2Fapi/issues?") => {
                    calls.lock().unwrap().push(path.to_string());
                    Ok(r#"[
                      {"iid": 1, "title": "Both", "web_url": "u1", "state": "opened", "assignees": [{"username": "ada"}, {"username": "bob"}]},
                      {"iid": 2, "title": "Bob only", "web_url": "u2", "state": "opened", "assignees": [{"username": "bob"}]}
                    ]"#.to_string())
                }
                _ => Err(GlabFailure::new("not-found", "no fixture")),
            }
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "limit": 10, "involvement": "assigned", "assignee": "bob"}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let path = calls.lock().unwrap().first().cloned().unwrap_or_default();
        assert_eq!(path.matches("assignee_username=").count(), 1, "{path}");
        assert!(path.contains("assignee_username=bob"), "{path}");
        let numbers: Vec<u64> = reply["results"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["number"].as_u64())
            .collect();
        assert_eq!(numbers, vec![1], "narrowed to the viewer as well");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_metadata_matches_local_git_and_remote_name_is_preserved() {
        let remote = parse_gitlab_remote("https://gitlab.example.com/acme/api.git").unwrap();
        assert_eq!(
            provider_for_remote_url("https://gitlab.example.com/acme/api.git"),
            Some(provider_info(&remote))
        );
        assert!(provider_for_remote_url("https://git.acme.invalid/acme/api.git").is_none());

        let dir = scratch("upstream-name");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "upstream", "https://gitlab.example.com/acme/api.git"]);
        let (name, _) = gitlab_remote_named_for(&dir).unwrap().unwrap();
        assert_eq!(name, "upstream");
        let project = project("p1", &dir);
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.starts_with("projects/acme%2Fapi/merge_requests?") {
                Ok("[]".to_string())
            } else {
                Err(GlabFailure::new("not-found", "no fixture"))
            }
        };
        let reply =
            handle_with(&[project], &json!({"type": "github_pr_list", "state": "open"}), &run);
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["results"][0]["remoteName"], "upstream");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn graphql_iids_accept_strings_and_numbers_and_skip_junk() {
        assert_eq!(graphql_iid(&json!("42")), Some(42));
        assert_eq!(graphql_iid(&json!(42)), Some(42));
        assert_eq!(graphql_iid(&json!(" 7 ")), Some(7));
        assert_eq!(graphql_iid(&json!("not-a-number")), None);
        assert_eq!(graphql_iid(&Value::Null), None);
        let node = json!({
            "iid": "42",
            "approved": true,
            "approvedBy": {"nodes": [{"username": "carol"}]},
            "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "REQUESTED_CHANGES"}}]}
        });
        let state = list_state_from_node(&node, Some(true));
        assert_eq!(state.review_decision, Some("CHANGES_REQUESTED"));
        assert_eq!(state.reviewed_logins, vec!["ada".to_string()]);
    }

    #[test]
    fn normal_list_fills_verdicts_and_state_failure_leaves_them_unknown() {
        let (dir, project) =
            gitlab_repo("states-optional", "https://gitlab.example.com/acme/api.git");
        let mrs = r#"[{"iid": 1, "title": "One", "author": {"username": "ada"}, "state": "opened", "web_url": "u1"}]"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            match req.path {
                "graphql" => Ok(r#"{"data": {"metadata": {"enterprise": true}, "project": {"mergeRequests": {"nodes": [
                    {"iid": "1", "approved": true, "approvedBy": {"nodes": [{"username": "carol"}]}, "reviewers": {"nodes": []}}
                ]}}}}"#.to_string()),
                path if path.starts_with("projects/acme%2Fapi/merge_requests?") => Ok(mrs.to_string()),
                _ => Err(GlabFailure::new("not-found", "no fixture")),
            }
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "limit": 10}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["results"][0]["items"][0]["reviewDecision"], "APPROVED");

        let failing_states =
            |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                match req.path {
                    "graphql" => Err(classify_glab_failure("HTTP 403 Forbidden", "")),
                    path if path.starts_with("projects/acme%2Fapi/merge_requests?") => {
                        Ok(mrs.to_string())
                    }
                    _ => Err(GlabFailure::new("not-found", "no fixture")),
                }
            };
        let unknown = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "limit": 10}),
            &failing_states,
        );
        assert_eq!(unknown["ok"], true, "{unknown}");
        assert_eq!(
            unknown["errors"].as_array().map(Vec::len),
            Some(0),
            "state failure is not a list error"
        );
        assert_eq!(unknown["results"][0]["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(unknown["results"][0]["items"][0]["reviewDecision"], Value::Null);
        assert_eq!(
            unknown["results"][0]["items"][0]["viewerReviewRequested"],
            Value::Null,
            "unknown reviewer state is not presented as a definitive false"
        );
        assert_eq!(
            unknown["results"][0]["statesUnavailable"], true,
            "optional failure is surfaced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slow_reads_hit_the_forge_deadline_with_a_classified_timeout() {
        let (dir, project) = gitlab_repo("slow", "https://gitlab.example.com/acme/api.git");
        let slow = |_root: &Path, _host: &str, _req: &GlabRequest| -> Result<String, GlabFailure> {
            std::thread::sleep(Duration::from_millis(150));
            Ok(r#"{"iid": 3, "web_url": "u"}"#.to_string())
        };
        let started = Instant::now();
        let reply = handle_with_deadline(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &slow,
            Duration::from_millis(50),
        );
        let elapsed = started.elapsed();
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["reason"], "timeout", "a slow read must be classified, not generic");
        assert!(elapsed < Duration::from_millis(800), "settled in {elapsed:?} despite five reads");

        let list_slow =
            |_root: &Path, _host: &str, _req: &GlabRequest| -> Result<String, GlabFailure> {
                std::thread::sleep(Duration::from_millis(150));
                Ok("[]".to_string())
            };
        let started = Instant::now();
        let reply = handle_with_deadline(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open"}),
            &list_slow,
            Duration::from_millis(50),
        );
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["errors"][0]["reason"], "timeout", "{reply}");
        assert!(started.elapsed() < Duration::from_millis(800));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn independent_view_reads_run_concurrently() {
        let (dir, project) = gitlab_repo("parallel", "https://gitlab.example.com/acme/api.git");
        let active = std::sync::atomic::AtomicUsize::new(0);
        let peak = std::sync::atomic::AtomicUsize::new(0);
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            let path = req.path;
            if path.ends_with("/merge_requests/3") {
                return Ok(r#"{"iid": 3, "web_url": "u", "sha": "abc"}"#.to_string());
            }
            let now = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(80));
            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            if path.contains("/discussions") {
                Ok("[]".to_string())
            } else if path.contains("/approvals") {
                Ok(r#"{"approved": false, "approved_by": []}"#.to_string())
            } else if path.contains("/commits") {
                Ok("[]".to_string())
            } else if path.contains("/changes") {
                Ok(r#"{"changes": []}"#.to_string())
            } else {
                Err(GlabFailure::new("not-found", "no fixture"))
            }
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(
            peak.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "secondary reads must overlap, peak was {}",
            peak.load(std::sync::atomic::Ordering::SeqCst)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_notes_are_newest_first_and_continue_with_cursor() {
        let (dir, project) = gitlab_repo("notes", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.ends_with("/issues/5") {
                return Ok(r#"{"iid": 5, "title": "Broken", "web_url": "https://gitlab.example.com/acme/api/-/issues/5", "state": "opened"}"#.to_string());
            }
            if req.path.contains("/issues/5/notes") {
                calls.lock().unwrap().push(req.path.to_string());
                if req.path.contains("page=2") {
                    return Ok(r#"[{"id": 2, "system": false, "body": "note-2", "author": {"username": "bob"}}, {"id": 1, "system": false, "body": "note-1", "author": {"username": "ada"}}]"#.to_string());
                }
                let notes: Vec<String> = (101..=200u64)
                    .rev()
                    .map(|id| format!(r#"{{"id": {id}, "system": false, "body": "note-{id}", "author": {{"username": "bob"}}}}"#))
                    .collect();
                return Ok(format!("[{}]", notes.join(",")));
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let first = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5"}),
            &run,
        );
        assert_eq!(first["ok"], true, "{first}");
        let comments = first["data"]["comments"].as_array().unwrap();
        assert_eq!(comments.len(), 100);
        assert_eq!(
            comments[0]["body"], "note-101",
            "page shown oldest-to-newest within the newest page"
        );
        assert_eq!(comments[99]["body"], "note-200");
        assert_eq!(first["data"]["commentsNextCursor"], "2");
        assert_eq!(first["data"]["commentsTruncated"], true);
        let first_path = calls.lock().unwrap().first().cloned().unwrap_or_default();
        assert!(first_path.contains("sort=desc"), "{first_path}");
        assert!(first_path.contains("activity_filter=only_comments"), "{first_path}");

        let older = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5", "cursor": "2"}),
            &run,
        );
        assert_eq!(older["ok"], true, "{older}");
        let comments = older["data"]["comments"].as_array().unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0]["body"], "note-1");
        assert_eq!(comments[1]["body"], "note-2");
        assert_eq!(older["data"]["commentsNextCursor"], Value::Null);
        assert_eq!(older["data"]["commentsTruncated"], false);

        let invalid = handle_with(
            &[project],
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5", "cursor": "abc"}),
            &run,
        );
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["reason"], "invalid-request");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn view_paging_runner()
    -> impl Fn(&Path, &str, &GlabRequest) -> Result<String, GlabFailure> + Sync {
        move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            let path = req.path;
            if path.ends_with("/merge_requests/3") {
                return Ok(r#"{"iid": 3, "web_url": "u", "sha": "abc"}"#.to_string());
            }
            if path.contains("/approvals") {
                return Ok(r#"{"approved": false, "approved_by": []}"#.to_string());
            }
            if path.contains("/changes") {
                return Ok(r#"{"changes": []}"#.to_string());
            }
            if path.contains("/discussions") {
                let page_number: usize = path
                    .split("&page=")
                    .nth(1)
                    .and_then(|rest| rest.split('&').next())
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1);
                let count = if page_number == 1 { 100 } else { 1 };
                let entries: Vec<String> = (0..count)
                    .map(|at| {
                        let id = (page_number - 1) * 100 + at + 1;
                        format!(r#"{{"notes": [{{"id": {id}, "system": false, "body": "c{id}", "author": {{"username": "bob"}}}}]}}"#)
                    })
                    .collect();
                return Ok(format!("[{}]", entries.join(",")));
            }
            if path.contains("/commits") {
                let page_number: usize = path
                    .split("&page=")
                    .nth(1)
                    .and_then(|rest| rest.split('&').next())
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1);
                let count = if page_number == 1 { 100 } else { 1 };
                let entries: Vec<String> = (0..count)
                    .map(|at| format!(r#"{{"id": "c{}", "title": "t", "created_at": "2026-01-01T00:00:00Z"}}"#, at + 1))
                    .collect();
                return Ok(format!("[{}]", entries.join(",")));
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        }
    }

    #[test]
    fn discussions_and_commits_page_past_the_first_hundred() {
        let (dir, project) =
            gitlab_repo("paged-activity", "https://gitlab.example.com/acme/api.git");
        let run = view_paging_runner();
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["comments"].as_array().map(Vec::len), Some(101));
        assert_eq!(reply["data"]["commentsTruncated"], false);
        assert_eq!(reply["data"]["commits"].as_array().map(Vec::len), Some(101));

        let capped = |_root: &Path,
                      _host: &str,
                      req: &GlabRequest|
         -> Result<String, GlabFailure> {
            let path = req.path;
            if path.ends_with("/merge_requests/3") {
                return Ok(r#"{"iid": 3, "web_url": "u", "sha": "abc"}"#.to_string());
            }
            if path.contains("/approvals") {
                return Ok(r#"{"approved": false, "approved_by": []}"#.to_string());
            }
            if path.contains("/changes") {
                return Ok(r#"{"changes": []}"#.to_string());
            }
            if path.contains("/commits") {
                return Ok("[]".to_string());
            }
            if path.contains("/discussions") {
                let entries: Vec<String> = (1..=100u64)
                    .map(|id| format!(r#"{{"notes": [{{"id": {id}, "system": false, "body": "c{id}", "author": {{"username": "bob"}}}}]}}"#))
                    .collect();
                return Ok(format!("[{}]", entries.join(",")));
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let capped_reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &capped,
        );
        assert_eq!(capped_reply["ok"], true, "{capped_reply}");
        assert_eq!(
            capped_reply["data"]["commentsTruncated"], true,
            "a capped 10-page read says so"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_cursor_continues_from_the_requested_page() {
        let (dir, project) = gitlab_repo("diff-cursor", "https://gitlab.example.com/acme/api.git");
        let continuation_run = |_root: &Path,
                                _host: &str,
                                req: &GlabRequest|
         -> Result<String, GlabFailure> {
            if req.path.contains("&page=11") {
                return Ok(r#"[{"old_path": "tail.txt", "new_path": "tail.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-a\n+b\n"}]"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let continuation = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "cursor": "11"}),
            &continuation_run,
        );
        assert_eq!(continuation["ok"], true, "{continuation}");
        let patch = continuation["patch"].as_str().unwrap();
        assert!(patch.contains("diff --git a/tail.txt b/tail.txt"), "{patch}");
        assert_eq!(continuation["nextCursor"], Value::Null);
        assert_eq!(continuation["truncated"], false);

        let window_run = |_root: &Path,
                          _host: &str,
                          req: &GlabRequest|
         -> Result<String, GlabFailure> {
            if req.path.contains("/diffs?") {
                let entries: Vec<String> = (1..=30)
                        .map(|at| format!(r#"{{"old_path": "f{at}.txt", "new_path": "f{at}.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-a\n+b\n"}}"#))
                        .collect();
                return Ok(format!("[{}]", entries.join(",")));
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let window = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "cursor": "10"}),
            &window_run,
        );
        assert_eq!(window["ok"], true, "{window}");
        assert_eq!(
            window["nextCursor"], "20",
            "a ten-page window starting at cursor 10 ends at page 20"
        );
        assert_eq!(window["truncated"], true);

        let invalid = handle_with(
            &[project],
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "cursor": "abc"}),
            &continuation_run,
        );
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["reason"], "invalid-request");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_pipeline_is_neutral_while_github_action_required_stays_failing() {
        assert_eq!(pipeline_conclusion("manual"), "NEUTRAL");
        assert_eq!(pipeline_conclusion("action_required"), "ACTION_REQUIRED");
        assert_eq!(pipeline_conclusion("failed"), "FAILURE");
        let item = normalize_pr_item(&json!({
            "iid": 1,
            "title": "Manual",
            "web_url": "u",
            "state": "opened",
            "head_pipeline": {"id": 5, "status": "manual", "web_url": "p"}
        }));
        assert_eq!(item["statusCheckRollup"][0]["state"], "NEUTRAL");
        assert_eq!(pr_checks_state(&item), None, "manual is not a passing checks state");
        let skipped = normalize_pr_item(&json!({
            "iid": 2,
            "title": "Skipped",
            "web_url": "u",
            "state": "opened",
            "head_pipeline": {"id": 6, "status": "skipped", "web_url": "p"}
        }));
        assert_eq!(skipped["statusCheckRollup"][0]["state"], "SKIPPED");
        assert_eq!(pr_checks_state(&skipped), None, "skipped is not a passing checks state");
    }

    #[test]
    fn commit_scoped_diff_uses_commit_endpoint_and_rejects_bad_shas() {
        let (dir, project) = gitlab_repo("commit-diff", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            calls.lock().unwrap().push(req.path.to_string());
            assert!(
                !req.path.contains("/merge_requests/"),
                "a commit request must never read the MR diff: {}",
                req.path
            );
            if req.path.contains("repository/commits/abcdef1234567890/diff") {
                if req.path.contains("&page=2") {
                    return Ok(r#"[{"old_path": "tail.txt", "new_path": "tail.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-a\n+b\n"}]"#.to_string());
                }
                return Ok(r#"[{"old_path": "first.txt", "new_path": "first.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-a\n+b\n"}]"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "commit": "abcdef1234567890"}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let patch = reply["patch"].as_str().unwrap();
        assert!(patch.contains("diff --git a/first.txt b/first.txt"), "{patch}");
        assert!(!patch.contains("merge_requests"));
        let second = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "commit": "abcdef1234567890", "cursor": "2"}),
            &run,
        );
        assert_eq!(second["ok"], true, "{second}");
        assert!(second["patch"].as_str().unwrap().contains("diff --git a/tail.txt b/tail.txt"));
        for bad in ["not-a-sha", "abc", "abcdef1234567890xyz"] {
            let invalid = handle_with(
                std::slice::from_ref(&project),
                &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "commit": bad}),
                &run,
            );
            assert_eq!(invalid["ok"], false, "{bad}");
            assert_eq!(invalid["reason"], "invalid-request", "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_read_failure_is_an_error_for_review_filters_and_reviewing() {
        let (dir, project) =
            gitlab_repo("states-strict", "https://gitlab.example.com/acme/api.git");
        let mrs = r#"[{"iid": 1, "title": "One", "author": {"username": "ada"}, "state": "opened", "web_url": "u1"}]"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            match req.path {
                "graphql" => Err(classify_glab_failure("HTTP 403 Forbidden", "")),
                "user" => Ok(r#"{"username": "ada"}"#.to_string()),
                path if path.starts_with("projects/acme%2Fapi/merge_requests?") => {
                    Ok(mrs.to_string())
                }
                _ => Err(GlabFailure::new("not-found", "no fixture")),
            }
        };
        for request in [
            json!({"type": "github_pr_list", "state": "open", "filters": {"review": "approved"}}),
            json!({"type": "github_pr_list", "state": "open", "filters": {"review": "changes-requested"}}),
            json!({"type": "github_pr_list", "state": "open", "filters": {"checks": "passing"}}),
            json!({"type": "github_pr_list", "state": "open", "involvement": "reviewing"}),
        ] {
            let reply = handle_with(std::slice::from_ref(&project), &request, &run);
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(reply["results"].as_array().map(Vec::len), Some(0), "no false empty list");
            let errors = reply["errors"].as_array().unwrap();
            assert_eq!(errors.len(), 1, "{reply}");
            assert_eq!(errors[0]["projectId"], "p1");
            assert_eq!(errors[0]["provider"], "gitlab");
            assert_eq!(errors[0]["host"], "gitlab.example.com");
            assert_eq!(errors[0]["reason"], "denied");
            assert!(errors[0]["message"].as_str().unwrap_or("").contains("403"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_notes_use_x_next_page_headers_on_short_pages() {
        let (dir, project) =
            gitlab_repo("notes-headers", "https://gitlab.example.com/acme/api.git");
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.ends_with("/issues/5") {
                return Ok(r#"{"iid": 5, "title": "Broken", "web_url": "https://gitlab.example.com/acme/api/-/issues/5", "state": "opened"}"#.to_string());
            }
            if req.path.contains("/issues/5/notes") {
                assert!(req.include_headers, "--include must be requested for notes pages");
                if req.path.contains("page=3") {
                    return Ok("HTTP/2 200\r\nX-Next-Page: \r\n\r\n[{\"id\": 1, \"system\": false, \"body\": \"oldest\", \"author\": {\"username\": \"ada\"}}]".to_string());
                }
                return Ok("HTTP/2 200\r\nContent-Type: application/json\r\nX-Next-Page: 3\r\n\r\n[{\"id\": 3, \"system\": false, \"body\": \"newest\", \"author\": {\"username\": \"bob\"}}, {\"id\": 2, \"system\": false, \"body\": \"older\", \"author\": {\"username\": \"bob\"}}]".to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let first = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5"}),
            &run,
        );
        assert_eq!(first["ok"], true, "{first}");
        let comments = first["data"]["comments"].as_array().unwrap();
        assert_eq!(comments.len(), 2, "a short page is still a page, not the end");
        assert_eq!(comments[0]["body"], "older");
        assert_eq!(comments[1]["body"], "newest");
        assert_eq!(first["data"]["commentsNextCursor"], "3");
        assert_eq!(first["data"]["commentsTruncated"], true);

        let last = handle_with(
            &[project],
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5", "cursor": "3"}),
            &run,
        );
        assert_eq!(last["ok"], true, "{last}");
        assert_eq!(
            last["data"]["commentsNextCursor"],
            Value::Null,
            "empty X-Next-Page ends the thread"
        );
        assert_eq!(last["data"]["commentsTruncated"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_byte_budget_stops_at_a_page_boundary_and_returns_its_cursor() {
        let (dir, project) = gitlab_repo("diff-budget", "https://gitlab.example.com/acme/api.git");
        let line = format!("+{}\\n", "x".repeat(70));
        let big_entry = |name: &str| {
            format!(
                r#"{{"old_path": "{name}", "new_path": "{name}", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1,600 +1,600 @@\n{line}"}}"#,
                line = line.repeat(600)
            )
        };
        let page_entries = |prefix: &str| -> String {
            (1..=30)
                .map(|at| big_entry(&format!("{prefix}_{at}.txt")))
                .collect::<Vec<_>>()
                .join(",")
        };
        let page1 = page_entries("p1");
        let page2 = page_entries("p2");
        let run = move |_root: &Path,
                        _host: &str,
                        req: &GlabRequest|
              -> Result<String, GlabFailure> {
            if req.path.contains("&page=1") {
                return Ok(format!("[{page1}]"));
            }
            if req.path.contains("&page=2") {
                return Ok(format!("[{page2}]"));
            }
            if req.path.contains("&page=3") {
                return Ok(r#"[{"old_path": "p3.txt", "new_path": "p3.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1 +1 @@\n-a\n+b\n"}]"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let first = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(first["ok"], true, "{first}");
        assert!(first["patch"].as_str().unwrap().len() <= MAX_GLAB_PATCH);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["nextCursor"], "2", "page 2 was not returned and is the cursor");
        assert!(!first["patch"].as_str().unwrap().contains("p2_1.txt"));

        let second = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "cursor": "2"}),
            &run,
        );
        assert_eq!(second["ok"], true, "{second}");
        assert!(second["patch"].as_str().unwrap().contains("p2_1.txt"));
        assert_eq!(second["nextCursor"], Value::Null);
        assert_eq!(second["truncated"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_cap_is_classified_before_exit_status_and_drains_the_pipe() {
        let mut source = std::io::Cursor::new(vec![b'a'; 4096]);
        let (buf, overflow) = read_capped(&mut source, 1000);
        assert_eq!(buf.len(), 1000);
        assert!(overflow);
        assert_eq!(
            source.position(),
            4096,
            "the reader drains the pipe so the child is not killed"
        );

        let mut small = std::io::Cursor::new(vec![b'b'; 10]);
        let (buf, overflow) = read_capped(&mut small, 1000);
        assert_eq!(buf.len(), 10);
        assert!(!overflow);

        let huge = vec![b'x'; 64];
        let error = finish_glab_output(false, huge, true, b"HTTP 401 Unauthorized".to_vec(), false)
            .unwrap_err();
        assert_eq!(error.reason, "output-too-large", "cap wins over a nonzero exit");
        let auth = finish_glab_output(
            false,
            b"{}".to_vec(),
            false,
            b"HTTP 401 Unauthorized".to_vec(),
            false,
        )
        .unwrap_err();
        assert_eq!(auth.reason, "cli-unauthenticated");
    }

    #[test]
    fn hot_cached_auth_never_blocks_on_a_cli_probe() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let started = Instant::now();
        let _ = cached_authenticated_hosts();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "cached auth must return immediately even with a cold cache"
        );
        let cached = |_: &str| Some("git.acme.dev".to_string());
        let candidate = parse_remote_candidate("https://git.acme.dev/acme/tool.git").unwrap();
        let remote = refine_unknown_remote(&candidate, &[cached("").unwrap()]).unwrap();
        assert_eq!(remote.host, "git.acme.dev");
    }

    fn view_fixture_runner(
        mr: &'static str,
        discussions: &'static str,
        approvals: Result<&'static str, GlabFailure>,
    ) -> impl Fn(&Path, &str, &GlabRequest) -> Result<String, GlabFailure> + Sync {
        let approvals = approvals.map(|body| body.to_string());
        move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            let path = req.path;
            if path.ends_with("/merge_requests/3") {
                return Ok(mr.to_string());
            }
            if path.contains("/discussions") {
                return Ok(discussions.to_string());
            }
            if path.contains("/approvals") {
                return match &approvals {
                    Ok(body) => Ok(body.clone()),
                    Err(error) => Err(GlabFailure::new(&error.reason, &error.message)),
                };
            }
            if path.contains("/commits") {
                return Ok("[]".to_string());
            }
            if path.contains("/changes") {
                return Ok(r#"{"changes": []}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        }
    }

    #[test]
    fn thread_metadata_keeps_left_side_resolution_and_outdated_state() {
        let (dir, project) = gitlab_repo("threads", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 3, "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3", "sha": "head",
            "diff_refs": {"base_sha": "base", "start_sha": "start", "head_sha": "head"}}"#;
        let discussions = r#"[
          {"notes": [
            {"id": 11, "system": false, "body": "left current", "created_at": "2026-01-01T00:00:00Z", "author": {"username": "bob"}, "resolved": true,
             "position": {"position_type": "text", "old_path": "src/a.rs", "new_path": "src/a.rs", "old_line": 7, "new_line": null, "base_sha": "base", "start_sha": "start", "head_sha": "head"}},
            {"id": 12, "system": false, "in_reply_to_id": 11, "body": "reply", "created_at": "2026-01-01T00:01:00Z", "author": {"username": "carl"},
             "position": {"position_type": "text", "old_path": "src/a.rs", "new_path": "src/a.rs", "old_line": 7, "new_line": null, "base_sha": "base", "start_sha": "start", "head_sha": "head"}}
          ]},
          {"notes": [
            {"id": 21, "system": false, "body": "right outdated", "created_at": "2026-01-01T00:02:00Z", "author": {"username": "bob"}, "resolved": false,
             "position": {"position_type": "text", "old_path": "src/b.rs", "new_path": "src/b.rs", "old_line": 3, "new_line": 9, "base_sha": "oldbase", "start_sha": "start", "head_sha": "head"}}
          ]},
          {"notes": [
            {"id": 31, "system": false, "body": "file level", "created_at": "2026-01-01T00:03:00Z", "author": {"username": "dana"}, "resolved": false,
             "position": {"position_type": "file", "new_path": "asset.bin", "old_path": "asset.bin"}}
          ]}
        ]"#;
        let run =
            view_fixture_runner(mr, discussions, Ok(r#"{"approved": false, "approved_by": []}"#));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let comments = reply["data"]["reviewComments"].as_array().unwrap();
        let left = comments.iter().find(|comment| comment["id"] == 11).unwrap();
        assert_eq!(left["side"], "LEFT");
        assert_eq!(left["line"], 7, "left-side comments keep old_line");
        assert_eq!(left["original_line"], 7);
        assert_eq!(left["is_resolved"], true);
        assert_eq!(left["is_outdated"], false);
        let reply_note = comments.iter().find(|comment| comment["id"] == 12).unwrap();
        assert_eq!(reply_note["in_reply_to_id"], 11);
        assert_eq!(reply_note["is_resolved"], true);
        let outdated = comments.iter().find(|comment| comment["id"] == 21).unwrap();
        assert_eq!(outdated["side"], "RIGHT");
        assert_eq!(outdated["line"], 9);
        assert_eq!(outdated["is_outdated"], true, "older diff refs mark the thread outdated");
        let file_level = comments.iter().find(|comment| comment["id"] == 31).unwrap();
        assert_eq!(file_level["line"], Value::Null);
        assert_eq!(file_level["is_outdated"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revoked_approvals_are_not_current_and_notes_fallback_replays_revocations() {
        let (dir, project) = gitlab_repo("revoked", "https://gitlab.example.com/acme/api.git");
        let mr =
            r#"{"iid": 3, "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3"}"#;
        let discussions = r#"[
          {"notes": [{"id": 1, "system": true, "body": "carol approved this merge request", "created_at": "2026-01-01T00:00:00Z", "author": {"username": "carol", "name": "Carol"}}]},
          {"notes": [{"id": 2, "system": true, "body": "carol unapproved this merge request", "created_at": "2026-01-02T00:00:00Z", "author": {"username": "carol", "name": "Carol"}}]}
        ]"#;
        // /approvals answers with no current approver: the revoked note must not resurrect carol.
        let revoked =
            view_fixture_runner(mr, discussions, Ok(r#"{"approved": false, "approved_by": []}"#));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &revoked,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["reviews"], json!([]), "revoked approver is not current");
        assert_eq!(reply["data"]["reviewDecision"], Value::Null);

        // /approvals unsupported (404): replay notes in order so revocations remove approvers.
        let notes = r#"[
          {"notes": [{"id": 1, "system": true, "body": "carol approved this merge request", "created_at": "2026-01-01T00:00:00Z", "author": {"username": "carol"}}]},
          {"notes": [{"id": 2, "system": true, "body": "carol unapproved this merge request", "created_at": "2026-01-02T00:00:00Z", "author": {"username": "carol"}}]},
          {"notes": [{"id": 3, "system": true, "body": "dave approved this merge request", "created_at": "2026-01-03T00:00:00Z", "author": {"username": "dave"}}]},
          {"notes": [{"id": 4, "system": true, "body": "bob approved this merge request", "created_at": "2026-01-04T00:00:00Z", "author": {"username": "bob"}}]},
          {"notes": [{"id": 5, "system": true, "body": "bob unapproved this merge request", "created_at": "2026-01-05T00:00:00Z", "author": {"username": "bob"}}]}
        ]"#;
        let missing = GlabFailure::new("not-found", "404 Not Found");
        let fallback = view_fixture_runner(mr, notes, Err(missing));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &fallback,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let reviews = reply["data"]["reviews"].as_array().unwrap();
        assert_eq!(reviews.len(), 1, "{reviews:?}");
        assert_eq!(reviews[0]["author"]["login"], "dave");
        assert_eq!(reply["data"]["reviewDecision"], "APPROVED");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_detail_keeps_total_comment_count_beyond_page() {
        let (dir, project) = gitlab_repo("issue-total", "https://gitlab.example.com/acme/api.git");
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.ends_with("/issues/5") {
                return Ok(r#"{"iid": 5, "title": "Busy", "web_url": "https://gitlab.example.com/acme/api/-/issues/5", "state": "opened", "user_notes_count": 130}"#.to_string());
            }
            if req.path.contains("/issues/5/notes") {
                let notes: Vec<String> = (1..=100u64)
                    .map(|id| format!(r#"{{"id": {id}, "system": false, "body": "c{id}", "author": {{"username": "bob"}}}}"#))
                    .collect();
                return Ok(format!("[{}]", notes.join(",")));
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_detail", "projectId": "p1", "key": "5"}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["commentCount"], 130, "total survives the page array");
        assert_eq!(reply["data"]["comments"].as_array().map(Vec::len), Some(100));
        assert_eq!(reply["data"]["commentsNextCursor"], "2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_path_never_waits_for_an_in_flight_auth_probe() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        // Holding the probe lock simulates a probe in flight without racing other tests.
        let probe_guard = AUTH_PROBE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        AUTH_REFRESH_IN_FLIGHT.store(true, Ordering::SeqCst);
        let began = Instant::now();
        let cached = cached_authenticated_hosts();
        let elapsed = began.elapsed();
        assert!(elapsed < Duration::from_millis(250), "hot path waited {elapsed:?} on the probe");
        assert!(cached.is_empty());
        AUTH_REFRESH_IN_FLIGHT.store(false, Ordering::SeqCst);
        drop(probe_guard);
    }

    #[test]
    fn partial_approval_reports_review_required() {
        let (dir, project) = gitlab_repo("partial", "https://gitlab.example.com/acme/api.git");
        let mr =
            r#"{"iid": 3, "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3"}"#;
        let approvals = r#"{"approved": false, "approved_by": [{"user": {"username": "carol", "name": "Carol"}}], "approvals_required": 2}"#;
        let run = view_fixture_runner(mr, "[]", Ok(approvals));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            reply["data"]["reviewDecision"], "REVIEW_REQUIRED",
            "approvers present while approved=false must not read as APPROVED"
        );
        assert_eq!(reply["data"]["reviews"][0]["author"]["login"], "carol");

        let approved = r#"{"approved": true, "approved_by": [{"user": {"username": "carol"}}], "approvals_required": 1}"#;
        let run = view_fixture_runner(mr, "[]", Ok(approved));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["data"]["reviewDecision"], "APPROVED");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cold_start_unlabelled_identity_recovers_when_auth_refresh_fires_the_hook() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let dir = scratch("cold-identity");
        git(&dir, &["init"]);
        git(&dir, &["remote", "add", "origin", "https://git.cold.test/acme/tool.git"]);
        // Cold cache: the hot path answers null without blocking, and starts a background refresh.
        assert!(crate::forge::repository_identity_for(&dir).is_none());
        for _ in 0..400 {
            if !AUTH_REFRESH_IN_FLIGHT.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;

        let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pushed = std::sync::Arc::new(Mutex::new(Value::Null));
        let hook_dir = dir.clone();
        let hook_fired = std::sync::Arc::clone(&fired);
        let hook_pushed = std::sync::Arc::clone(&pushed);
        set_auth_refresh_hook(move || {
            hook_fired.fetch_add(1, Ordering::SeqCst);
            // This is what the host broadcasts after the background probe stores its hosts.
            *hook_pushed.lock().unwrap_or_else(PoisonError::into_inner) =
                crate::forge::repository_identity_for(&hook_dir).unwrap_or(Value::Null);
        });

        let lookup = authenticated_hosts_with(&|| Ok(vec!["git.cold.test".to_string()]));
        assert_eq!(lookup.hosts, vec!["git.cold.test".to_string()]);
        assert!(lookup.failure.is_none());
        assert!(fired.load(Ordering::SeqCst) >= 1, "refresh hook must push refreshed summaries");
        assert_eq!(pushed.lock().unwrap()["provider"], "gitlab");
        assert_eq!(pushed.lock().unwrap()["canonicalKey"], "git.cold.test/acme/tool");

        // After the warm cache, the hot path resolves the same identity synchronously.
        let identity = crate::forge::repository_identity_for(&dir).unwrap();
        assert_eq!(identity["provider"], "gitlab");
        assert_eq!(identity["canonicalKey"], "git.cold.test/acme/tool");
        clear_auth_refresh_hook();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requested_reviewers_are_kept_before_any_approval() {
        let (dir, project) =
            gitlab_repo("requested-reviewers", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 3, "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3", "sha": "head",
            "reviewers": [{"username": "carol", "name": "Carol"}, {"username": "dave", "name": ""}]}"#;
        let approvals = r#"{"approved": false, "approved_by": []}"#;
        let run = view_fixture_runner(mr, "[]", Ok(approvals));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let reviewers = reply["data"]["reviewers"].as_array().expect("reviewers array");
        assert_eq!(reviewers.len(), 2);
        assert_eq!(reviewers[0]["login"], "carol");
        assert_eq!(reviewers[0]["name"], "Carol");
        assert_eq!(reviewers[1]["login"], "dave");
        assert!(reviewers[1]["name"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn short_merge_request_queries_are_narrowed_locally() {
        let (dir, project) =
            gitlab_repo("mr-short-search", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let mrs = r#"[
            {"iid": 1, "title": "Add ab feature", "description": "body", "author": {"username": "ada"}, "state": "opened", "web_url": "u1"},
            {"iid": 2, "title": "Other", "description": "contains ab in description", "author": {"username": "ada"}, "state": "opened", "web_url": "u2"},
            {"iid": 3, "title": "Unrelated", "description": "nothing", "author": {"username": "ada"}, "state": "opened", "web_url": "u3"}
        ]"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.starts_with("projects/acme%2Fapi/merge_requests?") {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(req.path.to_string());
                return Ok(mrs.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let short = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "query": "ab", "limit": 10}),
            &run,
        );
        assert_eq!(short["ok"], true, "{short}");
        let path = calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[0].clone();
        assert!(!path.contains("search="), "short MR queries must not go to GitLab search: {path}");
        let numbers: Vec<u64> = short["results"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["number"].as_u64())
            .collect();
        assert_eq!(numbers, vec![1, 2], "title and description matches survive local narrowing");

        calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        let long = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "query": "abc", "limit": 10}),
            &run,
        );
        assert_eq!(long["ok"], true, "{long}");
        let path = calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[0].clone();
        assert!(path.contains("search=abc"), "three-character queries use GitLab search: {path}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn short_issue_queries_are_narrowed_locally() {
        let (dir, project) =
            gitlab_repo("issue-short-search", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let issues = r#"[
            {"iid": 9, "title": "Unrelated title", "description": "contains ab only here", "web_url": "u9", "state": "opened"},
            {"iid": 10, "title": "ab in title", "description": "other", "web_url": "u10", "state": "opened"},
            {"iid": 11, "title": "Other", "description": "nothing", "web_url": "u11", "state": "opened"}
        ]"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.starts_with("projects/acme%2Fapi/issues?") {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(req.path.to_string());
                return Ok(issues.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let short = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "query": "ab", "limit": 10}),
            &run,
        );
        assert_eq!(short["ok"], true, "{short}");
        let path = calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[0].clone();
        assert!(
            !path.contains("search="),
            "short issue queries must not go to GitLab search: {path}"
        );
        let numbers: Vec<u64> = short["results"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["number"].as_u64())
            .collect();
        assert_eq!(
            numbers,
            vec![9, 10],
            "description-only and title matches survive local narrowing"
        );

        calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        let long = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "query": "abc", "limit": 10}),
            &run,
        );
        assert_eq!(long["ok"], true, "{long}");
        let path = calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[0].clone();
        assert!(
            path.contains("search=abc"),
            "three-character issue queries use GitLab search: {path}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_search_sends_the_query_and_keeps_description_only_matches() {
        let (dir, project) = gitlab_repo("issue-search", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.starts_with("projects/acme%2Fapi/issues?") {
                calls.lock().unwrap().push(req.path.to_string());
                // GitLab matched this on its description though the title lacks the query.
                return Ok(r#"[{"iid": 9, "title": "Unrelated title", "description": "needle appears only here", "web_url": "https://gitlab.example.com/acme/api/-/issues/9", "state": "opened"}]"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "query": "needle", "limit": 10}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let path = calls.lock().unwrap().first().cloned().unwrap_or_default();
        assert!(path.contains("search=needle"), "host performs server-side search: {path}");
        assert_eq!(reply["results"][0]["items"][0]["number"], 9);
        assert_eq!(reply["results"][0]["provider"], "gitlab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_probe_preserves_cached_host_identity_and_classifies_failure() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let seeded = authenticated_hosts_impl(
            &|| AuthProbeOutcome::ok(vec!["code.acme.dev".to_string()]),
            false,
        );
        assert_eq!(seeded.hosts, vec!["code.acme.dev".to_string()]);

        let timed_out = authenticated_hosts_impl(
            &|| {
                AuthProbeOutcome::failed(GlabFailure::new(
                    "timeout",
                    "The GitLab CLI command timed out.",
                ))
            },
            false,
        );
        assert_eq!(timed_out.hosts, vec!["code.acme.dev".to_string()], "timeout retains hosts");
        assert_eq!(
            timed_out.failure.as_ref().map(|failure| failure.reason.as_str()),
            Some("timeout")
        );
        assert_eq!(cached_authenticated_hosts(), vec!["code.acme.dev".to_string()]);

        let missing = authenticated_hosts_impl(
            &|| auth_status_hosts("helmr-glab-definitely-missing", None, None),
            false,
        );
        assert_eq!(missing.hosts, vec!["code.acme.dev".to_string()], "missing glab retains hosts");
        assert_eq!(
            missing.failure.as_ref().map(|failure| failure.reason.as_str()),
            Some("cli-missing")
        );

        let (dir, _) = gitlab_repo("probe-preserve", "https://code.acme.dev/acme/tool.git");
        let identity =
            crate::forge::repository_identity_for(&dir).expect("cached identity survives");
        assert_eq!(identity["provider"], "gitlab");
        assert_eq!(identity["canonicalKey"], "code.acme.dev/acme/tool");
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mr_detail_does_not_fetch_changes_and_tolerates_stats_failure() {
        let (dir, project) =
            gitlab_repo("stats-optional", "https://gitlab.example.com/acme/api.git");
        let fixture = |stats: Option<&'static str>| {
            move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                let path = req.path;
                if path.contains("/changes") {
                    return Err(GlabFailure::new(
                        "output-too-large",
                        "The GitLab CLI answer exceeded the 8 MiB limit.",
                    ));
                }
                if path.ends_with("/merge_requests/3") {
                    return Ok(
                        r#"{"iid": 3, "title": "Big", "web_url": "u", "sha": "abc"}"#.to_string()
                    );
                }
                if path.contains("/discussions") || path.contains("/commits") {
                    return Ok("[]".to_string());
                }
                if path.contains("/approvals") {
                    return Ok(r#"{"approved": false, "approved_by": []}"#.to_string());
                }
                if path == "graphql" {
                    return match stats {
                        Some(body) => Ok(body.to_string()),
                        None => Err(GlabFailure::new("output-too-large", "stats answer too large")),
                    };
                }
                Err(GlabFailure::new("not-found", "no fixture"))
            }
        };
        let with_stats = fixture(Some(
            r#"{"data": {"project": {"mergeRequests": {"nodes": [{"iid": "3", "diffStatsSummary": {"additions": 12, "deletions": 4}}]}}}}"#,
        ));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &with_stats,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["additions"], 12);
        assert_eq!(reply["data"]["deletions"], 4);

        let without_stats = fixture(None);
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &without_stats,
        );
        assert_eq!(reply["ok"], true, "failed stats must not fail the detail: {reply}");
        assert_eq!(reply["data"]["additions"], 0);
        assert_eq!(reply["data"]["deletions"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ce_unapproved_with_zero_approvers_stays_null_while_enterprise_needs_review() {
        let node = json!({
            "iid": "1",
            "approved": false,
            "approvedBy": {"nodes": []},
            "reviewers": {"nodes": []}
        });
        let ce = list_state_from_node(&node, Some(false));
        assert_eq!(ce.review_decision, None, "Community Edition requires no review");
        assert!(ce.review_known);
        assert_eq!(
            list_state_from_node(&node, Some(true)).review_decision,
            Some("REVIEW_REQUIRED")
        );
        let unknown = list_state_from_node(&node, None);
        assert_eq!(unknown.review_decision, None);
        assert!(!unknown.review_known, "missing enterprise with zero approvers stays unknown");
    }

    #[test]
    fn auth_probe_time_is_subtracted_from_the_forge_deadline() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let (dir, project) =
            gitlab_repo("combined-deadline", "https://code.deadline.test/acme/tool.git");
        let deadline = Instant::now() + Duration::from_millis(160);
        let started = Instant::now();
        let lookup = authenticated_hosts_impl(
            &|| {
                std::thread::sleep(Duration::from_millis(80));
                AuthProbeOutcome::ok(vec!["code.deadline.test".to_string()])
            },
            false,
        );
        assert_eq!(lookup.hosts, vec!["code.deadline.test".to_string()]);
        let slow = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.ends_with("/merge_requests/3") {
                return Ok(r#"{"iid": 3, "title": "T", "web_url": "u", "sha": "abc"}"#.to_string());
            }
            std::thread::sleep(Duration::from_millis(120));
            Ok("[]".to_string())
        };
        let reply = handle_until_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &slow,
            deadline,
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["reason"], "timeout", "probe time must reduce the forge budget: {reply}");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "combined probe+operation settled promptly: {:?}",
            started.elapsed()
        );
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_scope_and_repository_target_sibling_projects_on_the_same_host() {
        let (dir, project) =
            gitlab_repo("sibling-target", "https://gitlab.example.com/acme/lender.git");
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            let path = req.path;
            if path == "projects/acme%2Ftarget/issues/5" {
                return Ok(r#"{"iid": 5, "title": "Target issue", "description": "body", "web_url": "https://gitlab.example.com/acme/target/-/issues/5", "state": "opened", "author": {"username": "ada"}, "labels": [], "assignees": [], "user_notes_count": 0}"#.to_string());
            }
            if path.starts_with("projects/acme%2Ftarget/issues/5/notes") {
                return Ok("[]".to_string());
            }
            if path == "projects/acme%2Ftarget/merge_requests/3" {
                return Ok(r#"{"iid": 3, "title": "Target MR", "web_url": "https://gitlab.example.com/acme/target/-/merge_requests/3", "sha": "abc", "state": "opened", "author": {"username": "ada"}}"#.to_string());
            }
            if path.contains("projects/acme%2Ftarget/merge_requests/3/discussions") {
                return Ok("[]".to_string());
            }
            if path.contains("projects/acme%2Ftarget/merge_requests/3/approvals") {
                return Ok(r#"{"approved": false, "approved_by": [], "approvals_required": 1}"#
                    .to_string());
            }
            if path.contains("projects/acme%2Ftarget/merge_requests/3/commits") {
                return Ok("[]".to_string());
            }
            if path == "graphql" {
                return Ok(r#"{"data": {"metadata": {"enterprise": true}, "project": {"mergeRequests": {"nodes": [{"iid": "3", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}}]}}}}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let issue = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_issue_detail",
                "projectId": "p1",
                "host": "gitlab.example.com",
                "scope": "acme/target",
                "key": "5"
            }),
            &run,
        );
        assert_eq!(issue["ok"], true, "{issue}");
        assert_eq!(issue["data"]["title"], "Target issue");
        assert_eq!(issue["repository"], "acme/target");
        assert_eq!(issue["projectId"], "p1");

        let view = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_view",
                "projectId": "p1",
                "host": "gitlab.example.com",
                "repository": "acme/target",
                "number": 3
            }),
            &run,
        );
        assert_eq!(view["ok"], true, "{view}");
        assert_eq!(view["data"]["title"], "Target MR");
        assert_eq!(view["repository"], "acme/target");
        assert_eq!(view["projectId"], "p1");
        assert_eq!(view["host"], "gitlab.example.com");
        assert_eq!(view["data"]["reviewDecision"], "REVIEW_REQUIRED");

        let mismatch = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_view",
                "projectId": "p1",
                "host": "other.example.com",
                "repository": "acme/target",
                "number": 3
            }),
            &run,
        );
        assert_eq!(mismatch["ok"], false, "{mismatch}");
        assert_eq!(mismatch["reason"], "host-mismatch");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mentioned_issue_filter_is_explicitly_unsupported_not_unfiltered() {
        let (dir, project) = gitlab_repo("mentioned", "https://gitlab.example.com/acme/api.git");
        let called = std::sync::Arc::new(AtomicBool::new(false));
        let run = |_root: &Path, _host: &str, _req: &GlabRequest| -> Result<String, GlabFailure> {
            called.store(true, Ordering::SeqCst);
            Ok(r#"[{"iid": 1, "title": "Unrelated", "web_url": "u", "state": "opened"}]"#
                .to_string())
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "involvement": "mentioned", "limit": 10}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["results"], json!([]), "mentioned must not return unrelated issues");
        let errors = reply["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{reply}");
        assert_eq!(errors[0]["reason"], "unsupported-filter");
        assert!(errors[0]["message"].as_str().unwrap_or("").contains("mentions"));
        assert!(!called.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approval_requirements_and_reviewer_changes_match_list_verdicts() {
        let (dir, project) =
            gitlab_repo("detail-verdicts", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 3, "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3", "sha": "abc"}"#;
        let zero_approvers = view_fixture_runner(
            mr,
            "[]",
            Ok(
                r#"{"approved": false, "approved_by": [], "approvals_required": 2, "approvals_left": 2}"#,
            ),
        );
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &zero_approvers,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            reply["data"]["reviewDecision"], "REVIEW_REQUIRED",
            "required approvals with nobody approved must need review"
        );

        let changes_requested = |_root: &Path,
                                 _host: &str,
                                 req: &GlabRequest|
         -> Result<String, GlabFailure> {
            let path = req.path;
            if path.ends_with("/merge_requests/3") {
                return Ok(mr.to_string());
            }
            if path.contains("/discussions") || path.contains("/commits") {
                return Ok("[]".to_string());
            }
            if path.contains("/approvals") {
                return Ok(r#"{"approved": false, "approved_by": []}"#.to_string());
            }
            if path == "graphql" {
                return Ok(r#"{"data": {"metadata": {"enterprise": false}, "project": {"mergeRequests": {"nodes": [{"iid": "3", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": [{"username": "ada", "mergeRequestInteraction": {"reviewState": "REQUESTED_CHANGES"}}]}}]}}}}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &changes_requested,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            reply["data"]["reviewDecision"], "CHANGES_REQUESTED",
            "detail must match the list's requested-changes verdict"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_status_exit_status_distinguishes_no_login_from_failure() {
        let failed = auth_hosts_from_output(
            false,
            "",
            "error connecting to git.cold.test: connection refused",
        )
        .unwrap_err();
        assert_eq!(failed.reason, "offline");
        let not_logged =
            auth_hosts_from_output(false, "You are not logged into any GitLab hosts.", "").unwrap();
        assert!(not_logged.hosts.is_empty());
        assert!(not_logged.failure.is_none());
        let not_logged_success =
            auth_hosts_from_output(true, "You are not logged into any GitLab hosts.", "").unwrap();
        assert!(not_logged_success.hosts.is_empty());
        assert!(not_logged_success.failure.is_none());
        let logged = auth_hosts_from_output(
            false,
            "git.acme.dev\n  ✓ Logged in to git.acme.dev as ada (token)",
            "",
        )
        .unwrap();
        assert_eq!(logged.hosts, vec!["git.acme.dev".to_string()]);
        assert!(logged.failure.is_none());

        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let seeded = authenticated_hosts_impl(
            &|| AuthProbeOutcome::ok(vec!["code.acme.dev".to_string()]),
            false,
        );
        assert_eq!(seeded.hosts, vec!["code.acme.dev".to_string()]);
        let nonzero = authenticated_hosts_impl(
            &|| match auth_hosts_from_output(
                false,
                "",
                "error connecting to code.acme.dev: connection refused",
            ) {
                Ok(outcome) => outcome,
                Err(error) => AuthProbeOutcome::failed(error),
            },
            false,
        );
        assert_eq!(nonzero.hosts, vec!["code.acme.dev".to_string()]);
        assert_eq!(
            nonzero.failure.as_ref().map(|failure| failure.reason.as_str()),
            Some("offline")
        );
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[test]
    fn hash_and_bang_iid_queries_match_locally_without_server_search() {
        let (dir, project) = gitlab_repo("iid-queries", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let mrs = r##"[
            {"iid": 5, "title": "Five", "description": "", "author": {"username": "ada"}, "state": "opened", "web_url": "u5"},
            {"iid": 12, "title": "Twelve", "description": "", "author": {"username": "ada"}, "state": "opened", "web_url": "u12"},
            {"iid": 15, "title": "Fifteen", "description": "", "author": {"username": "ada"}, "state": "opened", "web_url": "u15"},
            {"iid": 99, "title": "#5 and #12 and !5 in the title", "description": "mentions #5 #12 !5", "author": {"username": "ada"}, "state": "opened", "web_url": "u99"}
        ]"##;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.starts_with("projects/acme%2Fapi/merge_requests?") {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(req.path.to_string());
                return Ok(mrs.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        for (query, expected) in [("#5", vec![5u64]), ("#12", vec![12]), ("!5", vec![5])] {
            calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            let reply = handle_with(
                std::slice::from_ref(&project),
                &json!({"type": "github_pr_list", "state": "open", "query": query, "limit": 10}),
                &run,
            );
            assert_eq!(reply["ok"], true, "{query}: {reply}");
            let path = calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[0].clone();
            assert!(!path.contains("search="), "{query} must not go to GitLab search: {path}");
            assert!(
                path.contains(&format!("iids%5B%5D={}", expected[0])),
                "{query} must request the exact IID server-side: {path}"
            );
            let numbers: Vec<u64> = reply["results"][0]["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["number"].as_u64())
                .collect();
            assert_eq!(numbers, expected, "{query} must match the exact IID");
        }

        let issue_calls = std::sync::Mutex::new(Vec::<String>::new());
        let issues = r#"[
            {"iid": 5, "title": "Five", "description": "", "web_url": "u5", "state": "opened"},
            {"iid": 12, "title": "Twelve", "description": "", "web_url": "u12", "state": "opened"}
        ]"#;
        let issue_run =
            |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                if req.path.starts_with("projects/acme%2Fapi/issues?") {
                    issue_calls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(req.path.to_string());
                    return Ok(issues.to_string());
                }
                Err(GlabFailure::new("not-found", "no fixture"))
            };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_issue_list", "state": "open", "query": "#12", "limit": 10}),
            &issue_run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let path = issue_calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[0].clone();
        assert!(!path.contains("search="), "issue IID query must not use search: {path}");
        assert!(
            path.contains("iids%5B%5D=12"),
            "issue IID query must request the IID server-side: {path}"
        );
        assert_eq!(reply["results"][0]["items"][0]["number"], 12);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_probe_uses_plain_status_first_and_continues_past_an_all_failure() {
        let attempts = auth_probe_attempts(false, "");
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].args, vec!["auth", "status"]);
        assert_eq!(attempts[1].args, vec!["auth", "status", "--all"]);
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let hosts = run_auth_probe_with(&attempts, None, |args, withhold, _| {
            assert!(withhold, "host-agnostic probes withhold the environment token");
            let joined = args.join(" ");
            calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(joined.clone());
            if joined.contains("--all") {
                return Err(GlabFailure::new("operation-failed", "unknown flag: --all"));
            }
            Ok((
                true,
                "git.acme.dev\n  ✓ Logged in to git.acme.dev as ada (token)".to_string(),
                String::new(),
            ))
        })
        .unwrap();
        assert_eq!(hosts, vec!["git.acme.dev".to_string()]);
        assert_eq!(
            calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_slice(),
            ["auth status", "auth status --all"],
            "plain runs first and --all is still consulted to cover every host"
        );

        // Old glab can reject --all outright; the next attempt must still run and list the host.
        let legacy_order = vec![
            AuthProbeAttempt {
                args: vec!["auth".to_string(), "status".to_string(), "--all".to_string()],
                withhold: true,
                pin_host: None,
            },
            AuthProbeAttempt {
                args: vec!["auth".to_string(), "status".to_string()],
                withhold: true,
                pin_host: None,
            },
        ];
        let hosts = run_auth_probe_with(&legacy_order, None, |args, _, _| {
            if args.iter().any(|arg| arg == "--all") {
                Err(GlabFailure::new("operation-failed", "unknown flag: --all"))
            } else {
                Ok((
                    true,
                    "git.acme.dev\n  ✓ Logged in to git.acme.dev as ada (token)".to_string(),
                    String::new(),
                ))
            }
        })
        .unwrap();
        assert_eq!(hosts, vec!["git.acme.dev".to_string()]);
    }

    #[test]
    fn env_token_only_self_managed_host_is_retried_by_name_with_token_kept() {
        assert_eq!(auth_probe_attempts(false, "code.acme.dev").len(), 2);
        let attempts = auth_probe_attempts(true, "code.acme.dev");
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[0].args, vec!["auth", "status"]);
        assert_eq!(attempts[1].args, vec!["auth", "status", "--all"]);
        assert_eq!(attempts[2].args, vec!["auth", "status", "--hostname", "code.acme.dev"]);
        assert!(attempts[0].withhold && attempts[1].withhold);
        assert!(!attempts[2].withhold, "the default host keeps its environment token");

        let calls = std::sync::Mutex::new(Vec::<(String, bool)>::new());
        let hosts = run_auth_probe_with(&attempts, None, |args, withhold, _| {
            let joined = args.join(" ");
            calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((joined.clone(), withhold));
            if joined.contains("--hostname") && !withhold {
                Ok((
                    true,
                    "code.acme.dev\n  ✓ Logged in to code.acme.dev as ada (token)".to_string(),
                    String::new(),
                ))
            } else {
                Ok((true, "You are not logged into any GitLab hosts.".to_string(), String::new()))
            }
        })
        .unwrap();
        assert_eq!(hosts, vec!["code.acme.dev".to_string()]);
        let calls = calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].0, "auth status --hostname code.acme.dev");
        assert!(!calls[2].1);
    }

    #[test]
    fn ce_detail_verdict_is_null_when_enterprise_false_and_no_approvers() {
        let (dir, project) = gitlab_repo("ce-detail", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 3, "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3", "sha": "abc", "reviewers": [{"username": "carol"}]}"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            let path = req.path;
            if path.ends_with("/merge_requests/3") {
                return Ok(mr.to_string());
            }
            if path.contains("/discussions") || path.contains("/commits") {
                return Ok("[]".to_string());
            }
            if path.contains("/approvals") {
                return Ok(r#"{"approved": false, "approved_by": [], "approvals_required": 2}"#
                    .to_string());
            }
            if path == "graphql" {
                return Ok(r#"{"data": {"metadata": {"enterprise": false}, "project": {"mergeRequests": {"nodes": [{"iid": "3", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}}]}}}}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            reply["data"]["reviewDecision"],
            Value::Null,
            "CE detail must match CE list state/null for zero approvers"
        );
        let reviewers = reply["data"]["reviewers"].as_array().unwrap();
        assert_eq!(reviewers[0]["login"], "carol");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_pipeline_checks_come_from_graphql_and_drive_checks_filter() {
        let (dir, project) =
            gitlab_repo("graphql-pipeline", "https://gitlab.example.com/acme/api.git");
        let mrs = r#"[
          {"iid": 1, "title": "Passing", "author": {"username": "ada"}, "state": "opened", "web_url": "u1"},
          {"iid": 2, "title": "Failing", "author": {"username": "ada"}, "state": "opened", "web_url": "u2"},
          {"iid": 3, "title": "Manual", "author": {"username": "ada"}, "state": "opened", "web_url": "u3"},
          {"iid": 4, "title": "Locked", "author": {"username": "ada"}, "state": "locked", "web_url": "u4"}
        ]"#;
        let graphql = r#"{"data": {"metadata": {"enterprise": true}, "project": {"mergeRequests": {"nodes": [
            {"iid": "1", "approved": true, "approvedBy": {"nodes": [{"username": "ada"}]}, "reviewers": {"nodes": []}, "headPipeline": {"status": "success"}},
            {"iid": "2", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}, "headPipeline": {"status": "failed"}},
            {"iid": "3", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}, "headPipeline": {"status": "manual"}},
            {"iid": "4", "approved": false, "approvedBy": {"nodes": []}, "reviewers": {"nodes": []}, "headPipeline": {"status": "skipped"}}
        ]}}}}"#;
        let run =
            move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                match req.path {
                    "graphql" => Ok(graphql.to_string()),
                    path if path.starts_with("projects/acme%2Fapi/merge_requests?") => {
                        Ok(mrs.to_string())
                    }
                    _ => Err(GlabFailure::new("not-found", "no fixture")),
                }
            };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_list", "state": "open", "limit": 10}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let items = reply["results"][0]["items"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        let check_state = |number: u64| {
            items
                .iter()
                .find(|item| item["number"] == number)
                .and_then(|item| item["statusCheckRollup"].as_array())
                .and_then(|checks| checks.first())
                .and_then(|check| check["state"].as_str())
                .unwrap_or("")
                .to_string()
        };
        assert_eq!(check_state(1), "SUCCESS");
        assert_eq!(check_state(2), "FAILURE");
        assert_eq!(check_state(3), "NEUTRAL", "manual does not pass");
        assert_eq!(check_state(4), "SKIPPED", "skipped does not pass");
        let locked = items.iter().find(|item| item["number"] == 4).unwrap();
        assert_eq!(locked["state"], "OPEN", "locked is transitional, not closed");

        for (filter, expected) in
            [("passing", vec![1u64]), ("failing", vec![2]), ("pending", vec![])]
        {
            let filtered = handle_with(
                std::slice::from_ref(&project),
                &json!({"type": "github_pr_list", "state": "open", "limit": 10, "filters": {"checks": filter}}),
                &run,
            );
            assert_eq!(filtered["ok"], true, "{filter}: {filtered}");
            assert!(
                filtered.get("errors").and_then(Value::as_array).is_none_or(Vec::is_empty),
                "{filter}: {filtered}"
            );
            let numbers: Vec<u64> = filtered["results"][0]["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["number"].as_u64())
                .collect();
            assert_eq!(numbers, expected, "checks={filter}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_merge_request_detail_stays_open() {
        let (dir, project) =
            gitlab_repo("locked-detail", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 3, "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/3", "sha": "abc", "state": "locked"}"#;
        let run = view_fixture_runner(mr, "[]", Ok(r#"{"approved": false, "approved_by": []}"#));
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["state"], "OPEN");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn withheld_path_diff_serves_real_raw_diff_section_for_modified_file() {
        let (dir, project) =
            gitlab_repo("withheld-path", "https://gitlab.example.com/acme/api.git");
        let raw = r#"diff --git "a/huge file.txt" "b/huge file.txt"
index 1111111..2222222 100644
--- "a/huge file.txt"
+++ "b/huge file.txt"
@@ -1,2 +1,2 @@
-first line
+second line
 unchanged
diff --git a/other.txt b/other.txt
--- a/other.txt
+++ b/other.txt
@@ -1 +1 @@
-old
+new
"#;
        let run =
            move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                let path = req.path;
                assert_eq!(
                    path, "projects/acme%2Fapi/merge_requests/3/raw_diffs",
                    "path-bearing withheld request must fetch the real raw diff section"
                );
                Ok(raw.to_string())
            };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff",
                "projectId": "p1",
                "host": "gitlab.example.com",
                "repository": "acme/api",
                "number": 3,
                "path": "huge file.txt"
            }),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["provider"], "gitlab");
        assert_eq!(reply["repository"], "acme/api");
        assert_eq!(reply["truncated"], false);
        assert_eq!(reply["withheldPaths"], json!([]));
        assert_eq!(reply["withheldFilesReadable"], true);
        assert_eq!(reply["nextCursor"], Value::Null);
        let patch = reply["patch"].as_str().unwrap();
        assert!(patch.contains("-first line\n+second line\n unchanged\n"), "{patch}");
        assert!(patch.contains("--- \"a/huge file.txt\"\n+++ \"b/huge file.txt\""), "{patch}");
        assert!(!patch.contains("new file mode"), "{patch}");
        assert!(!patch.contains("--- /dev/null"), "{patch}");
        assert!(!patch.contains("other.txt"), "only the requested section is returned: {patch}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn withheld_path_diff_preserves_rename_and_delete_semantics() {
        let (dir, project) =
            gitlab_repo("withheld-rename-delete", "https://gitlab.example.com/acme/api.git");
        let raw = r#"diff --git a/old.txt b/new.txt
similarity index 66%
rename from old.txt
rename to new.txt
--- a/old.txt
+++ b/new.txt
@@ -1 +1 @@
-old line
+new line
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1,2 +0,0 @@
-one
-two
"#;
        let run = move |_root: &Path,
                        _host: &str,
                        _req: &GlabRequest|
              -> Result<String, GlabFailure> { Ok(raw.to_string()) };
        let renamed = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 3, "path": "new.txt"
            }),
            &run,
        );
        assert_eq!(renamed["ok"], true, "{renamed}");
        let patch = renamed["patch"].as_str().unwrap();
        assert!(patch.contains("rename from old.txt\nrename to new.txt\n"), "{patch}");
        assert!(patch.contains("--- a/old.txt\n+++ b/new.txt\n"), "{patch}");
        assert!(patch.contains("-old line\n+new line\n"), "{patch}");
        assert!(!patch.contains("new file mode"), "{patch}");
        assert!(!patch.contains("gone.txt"), "{patch}");

        let deleted = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 3, "path": "gone.txt"
            }),
            &run,
        );
        assert_eq!(deleted["ok"], true, "{deleted}");
        let patch = deleted["patch"].as_str().unwrap();
        assert!(patch.contains("deleted file mode 100644\n"), "{patch}");
        assert!(patch.contains("--- a/gone.txt\n+++ /dev/null\n"), "{patch}");
        assert!(patch.contains("-one\n-two\n"), "{patch}");
        assert!(!patch.contains("new file mode"), "{patch}");
        assert!(!patch.contains("+one"), "{patch}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn withheld_path_diff_rejects_unrepresentable_commit_and_binary_cases() {
        let (dir, project) =
            gitlab_repo("withheld-unsupported", "https://gitlab.example.com/acme/api.git");
        let commit_run =
            |_root: &Path, _host: &str, _req: &GlabRequest| -> Result<String, GlabFailure> {
                panic!("commit withheld read must fail before calling raw_diffs");
            };
        let commit = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 3, "path": "huge file.txt", "commit": "abc123"
            }),
            &commit_run,
        );
        assert_eq!(commit["ok"], false, "{commit}");
        assert_eq!(commit["reason"], "unsupported-change", "{commit}");
        assert!(commit["message"].as_str().unwrap_or("").contains("commit"), "{commit}");

        let raw =
            "diff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\n";
        let binary_run = |_root: &Path,
                          _host: &str,
                          _req: &GlabRequest|
         -> Result<String, GlabFailure> { Ok(raw.to_string()) };
        let binary = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 3, "path": "logo.png"
            }),
            &binary_run,
        );
        assert_eq!(binary["ok"], false, "{binary}");
        assert_eq!(binary["reason"], "unsupported-change", "{binary}");

        let missing = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 3, "path": "absent.txt"
            }),
            &binary_run,
        );
        assert_eq!(missing["ok"], false, "{missing}");
        assert_eq!(missing["reason"], "not-found", "{missing}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_page_advertises_withheld_readability_only_for_merge_request_pages() {
        let (dir, project) =
            gitlab_repo("withheld-advertise", "https://gitlab.example.com/acme/api.git");
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path.starts_with("projects/acme%2Fapi/merge_requests/3/diffs?")
                || req.path.starts_with("projects/acme%2Fapi/repository/commits/abc1234/diff?")
            {
                return Ok("[]".to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let mr_page = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(mr_page["ok"], true, "{mr_page}");
        assert_eq!(mr_page["withheldFilesReadable"], true);
        let commit_page = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3, "commit": "abc1234"}),
            &run,
        );
        assert_eq!(commit_page["ok"], true, "{commit_page}");
        assert_eq!(commit_page["withheldFilesReadable"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn withheld_renamed_too_large_page_marks_path_and_serves_renamed_section() {
        let (dir, project) =
            gitlab_repo("withheld-renamed-too-large", "https://gitlab.example.com/acme/api.git");
        let entries = r#"[{"old_path": "old_name.rs", "new_path": "new_name.rs", "new_file": false, "deleted_file": false, "renamed_file": true, "too_large": true, "diff": ""},
            {"old_path": "collapsed.txt", "new_path": "collapsed.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "collapsed": true, "diff": ""}]"#;
        let raw = r#"diff --git a/old_name.rs b/new_name.rs
similarity index 40%
rename from old_name.rs
rename to new_name.rs
--- a/old_name.rs
+++ b/new_name.rs
@@ -1,2 +1,2 @@
-let old = 1;
+let new = 1;
 keep();
diff --git a/collapsed.txt b/collapsed.txt
--- a/collapsed.txt
+++ b/collapsed.txt
@@ -1 +1 @@
-before
+after
"#;
        let run =
            move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                let path = req.path;
                if path.contains("/merge_requests/3/diffs?") {
                    return Ok(entries.to_string());
                }
                if path == "projects/acme%2Fapi/merge_requests/3/raw_diffs" {
                    return Ok(raw.to_string());
                }
                Err(GlabFailure::new("not-found", "no fixture"))
            };
        let page = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(page["ok"], true, "{page}");
        assert_eq!(page["withheldFilesReadable"], true);
        assert_eq!(page["withheldPaths"], json!(["new_name.rs", "collapsed.txt"]));
        assert_eq!(page["truncated"], true);
        let patch = page["patch"].as_str().unwrap();
        assert!(
            patch.contains(
                "diff --git a/old_name.rs b/new_name.rs\nrename from old_name.rs\nrename to new_name.rs\n"
            ),
            "{patch}"
        );
        assert!(
            !patch.contains("similarity index 100%"),
            "a withheld rename must not claim to be a pure rename: {patch}"
        );

        let renamed = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "number": 3, "path": "new_name.rs"
            }),
            &run,
        );
        assert_eq!(renamed["ok"], true, "{renamed}");
        assert_eq!(renamed["withheldFilesReadable"], true);
        assert_eq!(renamed["withheldPaths"], json!([]));
        let section = renamed["patch"].as_str().unwrap();
        assert!(
            section
                .contains("similarity index 40%\nrename from old_name.rs\nrename to new_name.rs\n"),
            "{section}"
        );
        assert!(section.contains("--- a/old_name.rs\n+++ b/new_name.rs\n"), "{section}");
        assert!(section.contains("-let old = 1;\n+let new = 1;\n keep();\n"), "{section}");
        assert!(!section.contains("new file mode"), "{section}");
        assert!(!section.contains("--- /dev/null"), "{section}");
        assert!(!section.contains("collapsed.txt"), "{section}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn withheld_raw_diff_matches_quoted_octal_unicode_paths() {
        let (dir, project) =
            gitlab_repo("withheld-unicode", "https://gitlab.example.com/acme/api.git");
        let raw = r#"diff --git "a/caf\303\251/\346\226\207\344\273\266.txt" "b/caf\303\251/\346\226\207\344\273\266.txt"
index 1111111..2222222 100644
--- "a/caf\303\251/\346\226\207\344\273\266.txt"
+++ "b/caf\303\251/\346\226\207\344\273\266.txt"
@@ -1 +1 @@
-old text
+new text
"#;
        let run = move |_root: &Path,
                        _host: &str,
                        _req: &GlabRequest|
              -> Result<String, GlabFailure> { Ok(raw.to_string()) };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 3, "path": "café/文件.txt"
            }),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let patch = reply["patch"].as_str().unwrap();
        assert!(patch.contains("-old text\n+new text\n"), "{patch}");
        assert!(patch.contains("caf\\303\\251"), "the raw quoted path is preserved: {patch}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn withheld_raw_diff_ignores_hunk_lines_that_look_like_file_headers() {
        let (dir, project) =
            gitlab_repo("withheld-hunk-headers", "https://gitlab.example.com/acme/api.git");
        let raw = r#"diff --git a/alpha.txt b/alpha.txt
--- a/alpha.txt
+++ b/alpha.txt
@@ -1,2 +1,2 @@
 keep
--- fake-target.txt
+++ fake-target.txt
diff --git a/fake-target.txt b/fake-target.txt
--- a/fake-target.txt
+++ b/fake-target.txt
@@ -1 +1 @@
-old target
+new target
"#;
        let run = move |_root: &Path,
                        _host: &str,
                        _req: &GlabRequest|
              -> Result<String, GlabFailure> { Ok(raw.to_string()) };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_diff", "projectId": "p1", "host": "gitlab.example.com",
                "repository": "acme/api", "number": 3, "path": "fake-target.txt"
            }),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let patch = reply["patch"].as_str().unwrap();
        assert!(patch.contains("diff --git a/fake-target.txt b/fake-target.txt"), "{patch}");
        assert!(patch.contains("-old target\n+new target\n"), "{patch}");
        assert!(
            !patch.contains("diff --git a/alpha.txt"),
            "a removed hunk line must not select the alpha section: {patch}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inner_resolution_uses_the_outer_deadline_not_a_fresh_budget() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let (dir, project) =
            gitlab_repo("outer-deadline", "https://code.deadline.test/acme/tool.git");
        let expired = Instant::now() - Duration::from_millis(1);
        let (resolved, errors) =
            resolve_projects(&[project], &json!({"type": "github_pr_list"}), Some(expired));
        assert!(resolved.is_empty());
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["reason"], "timeout");
        assert!(errors[0]["message"].as_str().unwrap_or("").contains("time budget"));
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_merges_hosts_when_plain_lists_only_the_current_host() {
        let attempts = auth_probe_attempts(false, "");
        let hosts = run_auth_probe_with(&attempts, None, |args, _, _| {
            let joined = args.join(" ");
            if joined == "auth status" {
                Ok((
                    true,
                    "gitlab.com\n  ✓ Logged in to gitlab.com as ada (token)".to_string(),
                    String::new(),
                ))
            } else if joined == "auth status --all" {
                Ok((
                    true,
                    "gitlab.com\n  ✓ Logged in to gitlab.com as ada (token)\ncode.acme.dev\n  ✓ Logged in to code.acme.dev as ada (token)".to_string(),
                    String::new(),
                ))
            } else {
                Err(GlabFailure::new("operation-failed", "unexpected probe"))
            }
        })
        .unwrap();
        assert_eq!(hosts, vec!["gitlab.com".to_string(), "code.acme.dev".to_string()]);
        let candidate = parse_remote_candidate("https://code.acme.dev/acme/tool.git").unwrap();
        let remote = refine_unknown_remote(&candidate, &hosts)
            .expect("target host discovered by --all is not hidden by the current host");
        assert_eq!(remote.host, "code.acme.dev");
    }

    #[test]
    fn authored_involvement_intersects_with_conflicting_author_filter() {
        let (dir, project) =
            gitlab_repo("authored-conflict", "https://gitlab.example.com/acme/api.git");
        let mrs = r#"[{"iid": 1, "title": "Ada MR", "author": {"username": "ada"}, "state": "opened", "web_url": "u1"}]"#;
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            match req.path {
                "user" => Ok(r#"{"username": "ada"}"#.to_string()),
                "graphql" => Ok(r#"{"data": {"metadata": {"enterprise": true}, "project": {"mergeRequests": {"nodes": [{"iid": "1", "approved": true, "approvedBy": {"nodes": [{"username": "ada"}]}, "reviewers": {"nodes": []}}]}}}}"#.to_string()),
                path if path.starts_with("projects/acme%2Fapi/merge_requests?") => {
                    assert!(path.contains("author_username=ada"), "{path}");
                    assert!(!path.contains("author_username=bob"), "{path}");
                    Ok(mrs.to_string())
                }
                _ => Err(GlabFailure::new("not-found", "no fixture")),
            }
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_list",
                "state": "open",
                "limit": 10,
                "involvement": "authored",
                "filters": {"author": "bob"}
            }),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(reply["errors"].as_array().is_none_or(Vec::is_empty), "{reply}");
        let items = reply["results"][0]["items"].as_array().unwrap();
        assert!(
            items.is_empty(),
            "the server constraint stays viewer-authored and the author filter only narrows it: {reply}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn not_logged_in_plus_failed_probe_keeps_cache_and_returns_classified_failure() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let seeded = authenticated_hosts_impl(
            &|| AuthProbeOutcome::ok(vec!["code.acme.dev".to_string()]),
            false,
        );
        assert_eq!(seeded.hosts, vec!["code.acme.dev".to_string()]);

        let attempts = auth_probe_attempts(false, "");
        let lookup = authenticated_hosts_impl(
            &|| {
                run_auth_probe_outcome(&attempts, None, |args, _, _, _| {
                    if args.iter().any(|arg| arg == "--all") {
                        Err(GlabFailure::new("timeout", "The GitLab CLI command timed out."))
                    } else {
                        Ok((
                            true,
                            "You are not logged into any GitLab hosts.".to_string(),
                            String::new(),
                        ))
                    }
                })
            },
            false,
        );
        assert_eq!(
            lookup.hosts,
            vec!["code.acme.dev".to_string()],
            "a failed probe must not clear the cached host set"
        );
        assert_eq!(
            lookup.failure.as_ref().map(|failure| failure.reason.as_str()),
            Some("timeout"),
            "the classified failure must survive an empty not-logged-in answer"
        );
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;

        // Old glab rejecting --all with plain not-logged-in still means genuinely empty.
        let hosts = run_auth_probe_with(&attempts, None, |args, _, _| {
            if args.iter().any(|arg| arg == "--all") {
                Err(GlabFailure::new("operation-failed", "unknown flag: --all"))
            } else {
                Ok((true, "You are not logged into any GitLab hosts.".to_string(), String::new()))
            }
        })
        .unwrap();
        assert!(hosts.is_empty());
    }

    #[test]
    fn oversized_first_diff_page_fails_explicitly_without_a_skipping_cursor() {
        let (dir, project) =
            gitlab_repo("diff-oversized-page", "https://gitlab.example.com/acme/api.git");
        let line = format!("+{}\\n", "y".repeat(5000));
        let entries: Vec<String> = (1..=30)
            .map(|at| {
                format!(
                    r#"{{"old_path": "huge_{at}.txt", "new_path": "huge_{at}.txt", "new_file": false, "deleted_file": false, "renamed_file": false, "diff": "@@ -1,20 +1,20 @@\n{body}"}}"#,
                    body = line.repeat(20)
                )
            })
            .collect();
        let page = format!("[{}]", entries.join(","));
        let run =
            move |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
                if req.path.contains("&page=1") {
                    return Ok(page.clone());
                }
                Err(GlabFailure::new("not-found", "no fixture"))
            };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_diff", "projectId": "p1", "number": 3}),
            &run,
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["reason"], "output-too-large", "{reply}");
        assert!(reply.get("nextCursor").is_none_or(Value::is_null), "{reply}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_token_port_host_probe_pins_gitlab_host_without_hostname_flag() {
        let attempts = auth_probe_attempts(true, "code.acme.dev:8443");
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[2].args, vec!["auth", "status"]);
        assert_eq!(attempts[2].pin_host.as_deref(), Some("code.acme.dev:8443"));
        assert!(!attempts[2].withhold);
        let calls = std::sync::Mutex::new(Vec::<(String, bool, Option<String>)>::new());
        let outcome = run_auth_probe_outcome(&attempts, None, |args, withhold, pin, _| {
            calls.lock().unwrap_or_else(PoisonError::into_inner).push((
                args.join(" "),
                withhold,
                pin.map(str::to_string),
            ));
            if pin == Some("code.acme.dev:8443") && !withhold {
                Ok((
                    true,
                    "code.acme.dev:8443\n  ✓ Logged in to code.acme.dev:8443 as ada (token)"
                        .to_string(),
                    String::new(),
                ))
            } else {
                Ok((true, "You are not logged into any GitLab hosts.".to_string(), String::new()))
            }
        });
        assert_eq!(outcome.hosts, vec!["code.acme.dev:8443".to_string()]);
        let calls = calls.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].0, "auth status");
        assert!(!calls[2].0.contains("--hostname"));
        assert_eq!(calls[2].2.as_deref(), Some("code.acme.dev:8443"));
        assert!(!calls[2].1);
        let envs = auth_attempt_envs(attempts[2].withhold, attempts[2].pin_host.as_deref());
        assert!(
            envs.iter().any(|(key, value)| key == "GITLAB_HOST" && value == "code.acme.dev:8443")
        );
        assert!(
            !envs.iter().any(|(_, value)| value.is_empty()),
            "the environment token is kept for the pinned default host"
        );
    }

    #[test]
    fn partial_probe_success_and_timeout_union_with_cached_hosts() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let seeded = authenticated_hosts_impl(
            &|| AuthProbeOutcome::ok(vec!["a.example".to_string(), "b.example".to_string()]),
            false,
        );
        assert_eq!(seeded.hosts, vec!["a.example".to_string(), "b.example".to_string()]);
        let attempts = auth_probe_attempts(false, "");
        let lookup = authenticated_hosts_impl(
            &|| {
                run_auth_probe_outcome(&attempts, None, |args, _, _, _| {
                    if args.iter().any(|arg| arg == "--all") {
                        Err(GlabFailure::new("timeout", "The GitLab CLI command timed out."))
                    } else {
                        Ok((
                            true,
                            "a.example\n  ✓ Logged in to a.example as ada (token)".to_string(),
                            String::new(),
                        ))
                    }
                })
            },
            false,
        );
        assert_eq!(
            lookup.hosts,
            vec!["a.example".to_string(), "b.example".to_string()],
            "partial success keeps the previously cached host"
        );
        assert_eq!(
            lookup.failure.as_ref().map(|failure| failure.reason.as_str()),
            Some("timeout"),
            "partial success still records the failed attempt"
        );
        assert_eq!(cached_authenticated_hosts(), lookup.hosts);
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[test]
    fn explicit_probe_lock_wait_respects_deadline_and_keeps_cache() {
        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = Some(AuthCache {
            hosts: vec!["code.acme.dev".to_string()],
            checked_at: Instant::now() - Duration::from_secs(120),
            failure: None,
        });
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = AUTH_PROBE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
        });
        locked_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let started = Instant::now();
        let lookup = authenticated_hosts_impl_until(
            &|| AuthProbeOutcome::ok(vec!["new.example".to_string()]),
            true,
            Some(Instant::now() + Duration::from_millis(40)),
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "explicit request must not wait through the in-flight probe: {:?}",
            started.elapsed()
        );
        assert_eq!(lookup.hosts, vec!["code.acme.dev".to_string()]);
        assert_eq!(lookup.failure.as_ref().map(|failure| failure.reason.as_str()), Some("timeout"));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[test]
    fn candidate_host_probe_discovers_login_when_old_glab_rejects_all() {
        let attempts = auth_probe_attempts_for(false, "", Some("code.acme.dev"));
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[2].args, vec!["auth", "status", "--hostname", "code.acme.dev"]);
        assert!(attempts[2].withhold, "candidate probe withholds environment tokens");
        assert_eq!(attempts[2].pin_host, None);
        let calls = std::sync::Mutex::new(Vec::<(String, bool, Option<String>)>::new());
        let outcome = run_auth_probe_outcome(&attempts, None, |args, withhold, pin, _| {
            calls.lock().unwrap_or_else(PoisonError::into_inner).push((
                args.join(" "),
                withhold,
                pin.map(str::to_string),
            ));
            if args.iter().any(|arg| arg == "--all") {
                Err(GlabFailure::new("operation-failed", "unknown flag: --all"))
            } else if args.iter().any(|arg| arg == "--hostname") {
                Ok((
                    true,
                    "code.acme.dev\n  ✓ Logged in to code.acme.dev as ada (token)".to_string(),
                    String::new(),
                ))
            } else {
                Ok((true, "You are not logged into any GitLab hosts.".to_string(), String::new()))
            }
        });
        assert_eq!(outcome.hosts, vec!["code.acme.dev".to_string()]);
        assert!(outcome.failure.is_none(), "{:?}", outcome.failure);
        let calls = calls.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].0, "auth status --hostname code.acme.dev");
        assert!(calls[2].1);

        let port_attempts = auth_probe_attempts_for(false, "", Some("code.acme.dev:8443"));
        let port_attempt = &port_attempts[2];
        assert_eq!(port_attempt.args, vec!["auth", "status"]);
        assert_eq!(port_attempt.pin_host.as_deref(), Some("code.acme.dev:8443"));
        assert!(port_attempt.withhold);
        let envs = auth_attempt_envs(port_attempt.withhold, port_attempt.pin_host.as_deref());
        assert!(
            envs.iter().any(|(key, value)| key == "GITLAB_HOST" && value == "code.acme.dev:8443")
        );
        assert!(
            envs.iter().any(|(_, value)| value.is_empty()),
            "candidate probes withhold inherited token environment variables"
        );
    }

    #[test]
    fn list_stats_batches_diff_summary_graphql_for_rows() {
        let (dir, project) = gitlab_repo("list-stats", "https://gitlab.example.com/acme/api.git");
        let calls = std::sync::Mutex::new(Vec::<Value>::new());
        let run = |_root: &Path, _host: &str, req: &GlabRequest| -> Result<String, GlabFailure> {
            if req.path != "graphql" {
                return Err(GlabFailure::new("not-found", "no fixture"));
            }
            let body: Value = serde_json::from_str(req.stdin.unwrap_or(""))
                .map_err(|_| GlabFailure::new("operation-failed", "graphql body was not JSON"))?;
            calls.lock().unwrap_or_else(PoisonError::into_inner).push(body.clone());
            Ok(r#"{"data":{"project":{"mergeRequests":{"nodes":[
                {"iid":"3","diffStatsSummary":{"additions":3,"deletions":1}},
                {"iid":"7","diffStatsSummary":{"additions":10,"deletions":2}}
            ]}}}}"#
                .to_string())
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({
                "type": "github_pr_list_stats",
                "refs": [
                    {"projectId": "p1", "host": "gitlab.example.com", "repository": "acme/api", "number": 3},
                    {"projectId": "p1", "host": "gitlab.example.com", "repository": "acme/api", "number": 7}
                ]
            }),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["provider"], "gitlab");
        let stats = reply["stats"].as_array().unwrap();
        assert_eq!(stats.len(), 2, "{reply}");
        let stat = |number: u64| {
            stats.iter().find(|stat| stat["number"] == number).unwrap_or_else(|| panic!("{reply}"))
        };
        assert_eq!(stat(3)["additions"], 3);
        assert_eq!(stat(3)["deletions"], 1);
        assert_eq!(stat(3)["host"], "gitlab.example.com");
        assert_eq!(stat(3)["repository"], "acme/api");
        assert_eq!(stat(7)["additions"], 10);
        assert_eq!(stat(7)["deletions"], 2);
        let calls = calls.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(calls.len(), 1, "two rows share one batched GraphQL read");
        assert_eq!(calls[0]["query"], MERGE_REQUEST_STATS_GRAPHQL_QUERY);
        assert_eq!(calls[0]["variables"]["iids"], json!(["3", "7"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_status_partial_host_failure_keeps_hosts_and_offline_failure() {
        let mixed = "gitlab.com\n  ✓ Logged in to gitlab.com as ada (token)\ncode.acme.dev\n  ✗ Error connecting to code.acme.dev: dial tcp: connection refused\n";
        let outcome = auth_hosts_from_output(true, mixed, "").unwrap();
        assert_eq!(outcome.hosts, vec!["gitlab.com".to_string()]);
        assert_eq!(
            outcome.failure.as_ref().map(|failure| failure.reason.as_str()),
            Some("offline")
        );

        let masked = auth_hosts_from_output(
            false,
            "You are not logged into any GitLab hosts.\nerror connecting to code.acme.dev: connection refused",
            "",
        )
        .unwrap_err();
        assert_eq!(masked.reason, "offline", "not-logged-in must not mask offline");

        let _auth_guard = AUTH_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        wait_for_background_auth_refresh();
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let seeded = authenticated_hosts_impl(
            &|| AuthProbeOutcome::ok(vec!["gitlab.com".to_string(), "code.acme.dev".to_string()]),
            false,
        );
        assert_eq!(seeded.hosts.len(), 2);
        let attempts = auth_probe_attempts(false, "");
        let lookup = authenticated_hosts_impl(
            &|| {
                run_auth_probe_outcome(&attempts, None, |args, _, _, _| {
                    if args.iter().any(|arg| arg == "--all") {
                        Ok((true, mixed.to_string(), String::new()))
                    } else {
                        Ok((
                            true,
                            "You are not logged into any GitLab hosts.".to_string(),
                            String::new(),
                        ))
                    }
                })
            },
            false,
        );
        assert!(
            lookup.hosts.iter().any(|host| host == "gitlab.com")
                && lookup.hosts.iter().any(|host| host == "code.acme.dev"),
            "partial host failure must union with cached hosts: {lookup:?}"
        );
        assert_eq!(lookup.failure.as_ref().map(|failure| failure.reason.as_str()), Some("offline"));
        *AUTH_HOSTS_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[test]
    fn fork_mr_detail_resolves_source_project_id_when_object_is_absent() {
        let (dir, project) = gitlab_repo("fork-source", "https://gitlab.example.com/acme/api.git");
        let mr = r#"{"iid": 7, "title": "Fork fix", "web_url": "https://gitlab.example.com/acme/api/-/merge_requests/7", "sha": "abc123", "source_project_id": 99, "target_project_id": 1}"#;
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = std::sync::Arc::clone(&calls);
        let run = move |_root: &Path,
                        _host: &str,
                        req: &GlabRequest|
              -> Result<String, GlabFailure> {
            seen.lock().unwrap_or_else(PoisonError::into_inner).push(req.path.to_string());
            let path = req.path;
            if path.ends_with("/merge_requests/7") {
                return Ok(mr.to_string());
            }
            if path == "projects/99" {
                return Ok(r#"{"id": 99, "path_with_namespace": "fork-user/app"}"#.to_string());
            }
            if path.contains("/discussions")
                || path.contains("/commits")
                || path.contains("/approvals")
            {
                return Ok(if path.contains("/approvals") {
                    r#"{"approved": false, "approved_by": []}"#.to_string()
                } else {
                    "[]".to_string()
                });
            }
            if path == "graphql" {
                return Ok(r#"{"data":{"metadata":{"enterprise":true},"project":{"mergeRequests":{"nodes":[{"iid":"7","approved":false,"approvedBy":{"nodes":[]},"reviewers":{"nodes":[]}}]}}}}"#.to_string());
            }
            Err(GlabFailure::new("not-found", "no fixture"))
        };
        let reply = handle_with(
            std::slice::from_ref(&project),
            &json!({"type": "github_pr_view", "projectId": "p1", "number": 7}),
            &run,
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["headRepository"]["nameWithOwner"], "fork-user/app", "{reply}");
        let calls = calls.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            calls.iter().filter(|path| *path == "projects/99").count(),
            1,
            "source project id resolved once: {calls:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approved_true_with_empty_approvers_keeps_approved_verdict() {
        let node = json!({
            "iid": "7",
            "approved": true,
            "approvedBy": {"nodes": []},
            "reviewers": {"nodes": []}
        });
        let state = list_state_from_node(&node, Some(false));
        assert!(state.review_known);
        assert_eq!(state.review_decision, Some("APPROVED"));
    }
}

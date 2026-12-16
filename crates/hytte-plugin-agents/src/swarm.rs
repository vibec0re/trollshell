//! The swarm's HTTP API as the roster's source and the way to change an agent:
//! `GET /api/agents/status` and `PUT /api/hives/{hive}/agents/{agent}/state`
//! through the swarm domain's gateway, in place of `host.sock`.
//!
//! The gateway's `/api/` takes an OAuth bearer token for the operator's own SSO
//! account. This crate never holds a login: it asks `swarmctl token` for a
//! token each time it polls (the [`Swarmctl`] token source), and after a 401 it
//! asks once more with `--refresh`. That keeps authelia's refresh-token
//! rotation in `swarmctl`, which does it under its own cache lock. Reading
//! swarmctl's cache here would race it, and a used refresh token presented
//! twice revokes the whole login.
//!
//! The swarm's roster row (`SwarmRow`, private) is not `host.sock`'s: one row per
//! agent across every hive, with the agent's own report under `snapshot` and
//! the swarm's declaration beside it. [`rows`] maps it onto [`AgentStatusRow`],
//! so the reducer and the view see the shape they already render.
//!
//! The mapping follows hyperhive's `GET /api/agents/status` (the controller's
//! `AgentStatusView`) and the `agent-status` snapshot (`swarm-wire`'s
//! `AgentStatus`): neither is linked here, for the reason [`crate::hive::wire`]
//! gives for the `host.sock` mirror.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::hive::client::MAX_ANSWER_BYTES;
use crate::hive::{AgentStatusRow, HiveError};
use crate::model::AgentName;

/// The roster route, relative to the swarm's origin.
pub const STATUS_PATH: &str = "api/agents/status";

/// Bound on reaching the gateway.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound on one whole request, body included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one `swarmctl token` may run. Its own HTTP calls stop at 30 s (5 s
/// to connect), so a call that needs a refresh and waits on the cache lock
/// still ends inside this; past it the child is stuck, not slow.
const SWARMCTL_DEADLINE: Duration = Duration::from_secs(40);

/// The environment variable `swarmctl` reads the swarm's own CA from. This
/// crate reads the same one, so the token and the roster agree on whom to trust.
pub const CA_FILE_ENV: &str = "SWARMCTL_CA_FILE";

/// The token the gateway refused twice in a row, kept between polls: see
/// [`fetch_status`].
pub type RefusedToken = Arc<Mutex<Option<String>>>;

/// Where the bearer token comes from.
pub trait TokenSource {
    /// A token the gateway should accept. `refresh` asks for a new one even
    /// though the cached one looks good: the gateway just refused it.
    ///
    /// # Errors
    ///
    /// A short operator-facing reason, such as "not logged in".
    fn token(&self, refresh: bool) -> Result<String, String>;
}

/// `swarmctl --swarm <origin> token`, run as a child process.
#[derive(Clone, Debug)]
pub struct Swarmctl {
    /// The program to run: `swarmctl`, or the path [`crate::poll::SwarmEnv`] names.
    pub bin: String,
    /// The swarm, as `swarmctl --swarm` takes it.
    pub swarm: String,
    /// How long the child may run before it is killed.
    pub deadline: Duration,
}

impl Swarmctl {
    /// `bin` for `swarm`, with the default deadline.
    #[must_use]
    pub fn new(bin: impl Into<String>, swarm: impl Into<String>) -> Self {
        Self {
            bin: bin.into(),
            swarm: swarm.into(),
            deadline: SWARMCTL_DEADLINE,
        }
    }

    /// Run the child to its end or its deadline: its exit status, stdout and
    /// stderr.
    ///
    /// The child writes to two anonymous temporary files, not pipes, and they
    /// are read after it has exited. Nothing here ever blocks on the child's
    /// output: a chatty child cannot fill a pipe and stall, and a background
    /// process a wrapper left holding its stdout cannot hold a reader (there is
    /// none) past the deadline.
    fn run(&self, refresh: bool) -> Result<(std::process::ExitStatus, String, String), String> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(["--swarm", &self.swarm, "token"]);
        if refresh {
            cmd.arg("--refresh");
        }
        let scratch = || tempfile::tempfile().map_err(|e| format!("no scratch file: {e}"));
        let (mut stdout, mut stderr) = (scratch()?, scratch()?);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(stdout.try_clone().map_err(|e| e.to_string())?))
            .stderr(Stdio::from(stderr.try_clone().map_err(|e| e.to_string())?));
        let mut child = spawn_retrying_busy(&mut cmd)
            .map_err(|e| format!("could not run {}: {e}", self.bin))?;
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < self.deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} did not answer within {:.1} s",
                        self.bin,
                        self.deadline.as_secs_f32()
                    ));
                }
                Err(e) => return Err(format!("could not wait for {}: {e}", self.bin)),
            }
        };
        Ok((status, kept(&mut stdout), kept(&mut stderr)))
    }
}

/// Spawn `cmd`, trying again a few times while the kernel says the program is
/// busy (`ETXTBSY`): it refuses to execute a file that something still has open
/// for writing, and another thread's `fork` can briefly hold a copy of a
/// descriptor this process just closed. Go's `os/exec` retries the same way. A
/// real `swarmctl` is never being written, so this costs nothing there.
fn spawn_retrying_busy(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 5 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

/// The most of a child's output kept as text.
const OUTPUT_KEEP_BYTES: u64 = 64 * 1024;

/// What a child wrote to its scratch file, up to [`OUTPUT_KEEP_BYTES`].
fn kept(file: &mut std::fs::File) -> String {
    use std::io::Seek as _;
    let mut bytes = Vec::new();
    let _ = file.rewind();
    let _ = file.take(OUTPUT_KEEP_BYTES).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The reason in swarmctl's stderr. Its `main` returns an `anyhow` error, which
/// prints `Error: <headline>`, a blank line and a `Caused by:` list: the
/// headline carries the fix ("run `swarmctl login`"), the last line is the root
/// cause. A swarmctl too old for the `token` verb fails in clap's own spelling,
/// `error: unrecognized subcommand 'token'`, and its last line is only a hint to
/// try `--help`. Other output (a warning, a plain line) falls back to the last
/// line.
fn swarmctl_reason(stderr: &str) -> Option<String> {
    let headline = stderr
        .lines()
        .map(str::trim)
        .find_map(|l| {
            l.strip_prefix("Error: ")
                .or_else(|| l.strip_prefix("error: "))
        })
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let reason =
        headline.or_else(|| stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()))?;
    Some(if reason.contains("unrecognized subcommand") {
        format!("{reason} - this swarmctl has no `token` verb; update it")
    } else {
        reason.to_owned()
    })
}

impl TokenSource for Swarmctl {
    fn token(&self, refresh: bool) -> Result<String, String> {
        let (status, stdout, stderr) = self.run(refresh)?;
        if !status.success() {
            return Err(swarmctl_reason(&stderr)
                .unwrap_or_else(|| format!("{} token failed ({status})", self.bin)));
        }
        // `swarmctl` prints the token alone on its line; the last line survives a
        // wrapper that prints a notice first.
        let token = stdout
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or_default()
            .to_owned();
        if token.is_empty() {
            Err(format!("{} printed no token", self.bin))
        } else {
            Ok(token)
        }
    }
}

/// The roster URL for `swarm`: an `https://` origin or a bare domain, as
/// `swarmctl --swarm` takes it (the scheme in any case). `http://` is only
/// for a loopback gateway in tests. A path on it is dropped; the route is fixed.
/// A value that is not an origin (a query, a fragment, userinfo, a backslash,
/// whitespace) is refused rather than turned into some other URL.
fn status_url(swarm: &str) -> Result<String, HiveError> {
    let refuse = || HiveError::Refused {
        reason: format!("swarm {swarm:?} is not a domain or an https:// URL"),
    };
    let (scheme, rest) = match swarm.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("https".to_owned(), swarm),
    };
    let authority = rest.split('/').next().unwrap_or("");
    let bad = |c: char| c.is_whitespace() || matches!(c, '?' | '#' | '@' | '\\');
    if !matches!(scheme.as_str(), "https" | "http") || authority.is_empty() || swarm.contains(bad) {
        return Err(refuse());
    }
    Ok(format!("{scheme}://{authority}/{STATUS_PATH}"))
}

/// Whether `swarm` is a value `swarmctl --swarm` takes: a domain or an
/// `https://` origin. `agents.toml` rejects anything else at load time, `http://`
/// included (swarmctl refuses it before it mints a token).
#[must_use]
pub fn is_swarm(swarm: &str) -> bool {
    status_url(swarm).is_ok_and(|url| url.starts_with("https://"))
}

/// What one request to the gateway came to.
enum Answer {
    Body(Vec<u8>),
    /// 401: the token was not accepted.
    Unauthorized,
    /// Anything else the gateway or the controller answered.
    Failed(HiveError),
}

/// The certificates in a PEM file; an item that is not one is skipped.
fn pem_certs(pem: &[u8]) -> Result<Vec<ureq::tls::Certificate<'static>>, ureq::Error> {
    ureq::tls::parse_pem(pem)
        .filter_map(|item| match item {
            Ok(ureq::tls::PemItem::Certificate(cert)) => Some(Ok(cert)),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
        .collect()
}

/// The machine's trust bundle, the way `SSL_CERT_FILE` and NixOS name it.
fn system_bundle() -> Option<String> {
    ["SSL_CERT_FILE", "NIX_SSL_CERT_FILE"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .chain(["/etc/ssl/certs/ca-certificates.crt".to_owned()])
        .find(|path| std::path::Path::new(path).is_file())
}

/// Whom the gateway's certificate is checked against: the system trust bundle
/// plus the swarm's own CA when `ca_file` names one (a swarm whose gateway
/// serves a certificate nobody public signed, as hyperhive's default does), so
/// a CA added machine-wide (`security.pki.certificateFiles`) counts too.
/// Mozilla's bundled roots are the fallback when the machine has no bundle to
/// read.
///
/// This is what `swarmctl --ca-file` does: the CA is trusted beside the
/// system roots, not instead of them.
fn root_certs(ca_file: Option<&str>, system: Option<&str>) -> Result<ureq::tls::RootCerts, String> {
    let mut certs = system
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|pem| pem_certs(&pem).ok())
        .unwrap_or_default();
    if let Some(path) = ca_file.filter(|p| !p.trim().is_empty()) {
        let pem =
            std::fs::read(path).map_err(|e| format!("could not read {CA_FILE_ENV} {path}: {e}"))?;
        let own = pem_certs(&pem)
            .map_err(|e| format!("{CA_FILE_ENV} {path} is not a PEM certificate: {e}"))?;
        if own.is_empty() {
            return Err(format!("{CA_FILE_ENV} {path} holds no certificate"));
        }
        certs.extend(own);
    }
    if certs.is_empty() {
        Ok(ureq::tls::RootCerts::WebPki)
    } else {
        Ok(ureq::tls::RootCerts::new_with_certs(&certs))
    }
}

fn http_agent(roots: ureq::tls::RootCerts) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
        // A redirect from the gateway means "log in"; following it would land
        // on the login page and parse as garbage.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .build()
        .into()
}

/// The most of a refusal's reason shown, in characters.
const REASON_CHARS: usize = 300;

/// The most of a refusal body read: a problem+json wrapper with a long
/// `detail` (an `anyhow` chain) is well past a few hundred bytes.
const REASON_BODY_BYTES: u64 = 8 * 1024;

/// The reason a refusal body gives: a problem+json `detail` (or `title`), else
/// the first line of a plain body, never a page of HTML. Control characters
/// become spaces and a long reason is cut on a character boundary.
fn reason_in(body: &str) -> Option<String> {
    let found = if let Ok(serde_json::Value::Object(problem)) = serde_json::from_str(body) {
        ["detail", "title"]
            .iter()
            .filter_map(|key| problem.get(*key)?.as_str())
            .map(str::trim)
            .find(|text| !text.is_empty())
            .map(str::to_owned)
    } else {
        body.lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('<'))
            .map(str::to_owned)
    }?;
    let clean: String = found
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut chars = clean.chars();
    let head: String = chars.by_ref().take(REASON_CHARS).collect();
    Some(if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    })
}

/// One request to the gateway: `GET`, or a `PUT` carrying `json`.
fn send(agent: &ureq::Agent, url: &str, token: &str, json: Option<&str>) -> Answer {
    let auth = format!("Bearer {token}");
    let called = match json {
        None => agent
            .get(url)
            .header("Authorization", &auth)
            .header("Accept", "application/json")
            .call(),
        Some(body) => agent
            .put(url)
            .header("Authorization", &auth)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .send(body),
    };
    let mut resp = match called {
        Ok(resp) => resp,
        Err(e) => {
            let hint = if e.to_string().contains("UnknownIssuer") {
                format!("; set {CA_FILE_ENV} to the swarm's CA")
            } else {
                String::new()
            };
            return Answer::Failed(HiveError::Unreachable {
                reason: format!("can't reach the swarm: {e}{hint}"),
            });
        }
    };
    let status = resp.status().as_u16();
    match status {
        200..=299 => {}
        401 => return Answer::Unauthorized,
        300..=399 => {
            return Answer::Failed(HiveError::Refused {
                reason: "the swarm's gateway asked for a login instead of answering; run \
                         `swarmctl login`"
                    .to_owned(),
            });
        }
        _ => {
            // The controller names its reason in a short body ("no identity
            // bridge is configured on this host", or a problem+json `detail`);
            // show what it says.
            let why = resp
                .body_mut()
                .with_config()
                .limit(REASON_BODY_BYTES)
                .read_to_string()
                .ok()
                .and_then(|b| reason_in(&b));
            return Answer::Failed(HiveError::Refused {
                reason: match why {
                    Some(why) => format!("the swarm answered {status}: {why}"),
                    None => format!("the swarm answered {status}"),
                },
            });
        }
    }
    match resp
        .body_mut()
        .with_config()
        .limit(MAX_ANSWER_BYTES as u64)
        .read_to_vec()
    {
        Ok(body) => Answer::Body(body),
        Err(e) => Answer::Failed(HiveError::Protocol {
            reason: format!("the swarm's answer could not be read: {e}"),
        }),
    }
}

/// One call to the gateway with the operator's login: a token from `tokens`,
/// the request `request` makes with it, and on a 401 one refresh and one retry.
/// What the request answered is the body, or why it did not.
///
/// `refused` carries what a second 401 learned from one call to the next: the
/// token the gateway refused even fresh. While `swarmctl token` still hands
/// back that token, the call refuses without asking the gateway or refreshing
/// again, so a login the gateway will not accept costs one refresh, not one
/// every poll. A different token, or an answer, clears it.
///
/// `ca_file` is the PEM of the swarm's own CA, when its gateway needs one.
fn call(
    tokens: &dyn TokenSource,
    ca_file: Option<&str>,
    refused: &RefusedToken,
    request: impl Fn(&ureq::Agent, &str) -> Answer,
) -> Result<Vec<u8>, HiveError> {
    let refuse = |reason: String| HiveError::Refused { reason };
    let agent = http_agent(root_certs(ca_file, system_bundle().as_deref()).map_err(refuse)?);
    let login_refused = || HiveError::Refused {
        reason: "the swarm refused the login; run `swarmctl login`".to_owned(),
    };
    let mut token = tokens.token(false).map_err(refuse)?;
    let mut last = refused
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.as_deref() == Some(token.as_str()) {
        return Err(login_refused());
    }
    let mut answer = request(&agent, &token);
    if matches!(answer, Answer::Unauthorized) {
        token = tokens.token(true).map_err(refuse)?;
        answer = request(&agent, &token);
    }
    match answer {
        Answer::Body(body) => {
            *last = None;
            Ok(body)
        }
        Answer::Unauthorized => {
            *last = Some(token);
            Err(login_refused())
        }
        Answer::Failed(e) => Err(e),
    }
}

/// The roster as the swarm serves it, mapped to the rows the plugin renders,
/// and which hive each agent is on (a write needs it).
///
/// Blocking: call it from `spawn_blocking`. The token comes from `tokens`; a 401
/// is answered by one refresh and one retry, and `refused` carries the token a
/// second 401 refused from one poll to the next, so a login the gateway will not
/// accept costs one refresh, not one every poll.
///
/// # Errors
///
/// [`HiveError::Unreachable`] when the gateway cannot be reached,
/// [`HiveError::Refused`] when there is no login, the login is refused, the CA
/// file is unusable or the swarm answers an error status,
/// [`HiveError::Protocol`] when the answer is not a roster.
pub fn fetch_status(
    swarm: &str,
    tokens: &dyn TokenSource,
    ca_file: Option<&str>,
    refused: &RefusedToken,
) -> Result<Roster, HiveError> {
    let url = status_url(swarm)?;
    let body = call(tokens, ca_file, refused, |agent, token| {
        send(agent, &url, token, None)
    })?;
    roster(&body)
}

/// What the swarm should want of one agent, as `PUT .../state` spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// Running.
    Up,
    /// Not running.
    Offline,
    /// Running with its turn loop parked.
    Paused,
}

impl Wanted {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Offline => "offline",
            Self::Paused => "paused",
        }
    }
}

/// Declare what the swarm wants of `agent` on `hive`: `PUT
/// /api/hives/{hive}/agents/{agent}/state`. The swarm converges the agent to it
/// after this returns; nothing here waits for that. Blocking, like
/// [`fetch_status`].
///
/// # Errors
///
/// As [`fetch_status`], and [`HiveError::Refused`] with the controller's reason
/// when it declines (an agent it does not know, a destroyed one) or when a name
/// is not an identifier.
pub fn set_state(
    swarm: &str,
    tokens: &dyn TokenSource,
    ca_file: Option<&str>,
    refused: &RefusedToken,
    (hive, agent): (&str, &str),
    wanted: Wanted,
) -> Result<(), HiveError> {
    // `AgentName` is the controller's own `Ident` rule, so nothing a name can
    // hold changes the path.
    if AgentName::parse(hive).is_none() || AgentName::parse(agent).is_none() {
        return Err(HiveError::Refused {
            reason: format!("{hive:?}/{agent:?} is not a hive and an agent name"),
        });
    }
    let status = status_url(swarm)?;
    let base = status.strip_suffix(STATUS_PATH).unwrap_or(&status);
    let url = format!("{base}api/hives/{hive}/agents/{agent}/state");
    let json = serde_json::json!({ "state": wanted.as_str() }).to_string();
    call(tokens, ca_file, refused, |client, token| {
        send(client, &url, token, Some(&json))
    })
    .map(|_| ())
}

/// The roster the swarm served.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Roster {
    /// The rows, mapped to what the plugin renders.
    pub rows: Vec<AgentStatusRow>,
    /// Where each agent is and what the swarm says of it, by agent name, for the
    /// agents that named a hive.
    pub placed: std::collections::HashMap<String, Placed>,
}

/// What a write needs to know of one agent from the last roster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// The hive the agent is on.
    pub hive: String,
    /// Whether it is reported running now (a fresh report that says so).
    pub running: bool,
    /// What the swarm last declared of it: `up`, `offline` or `paused`.
    pub wanted: Option<String>,
    /// Whether it is parked on a used-up usage window, which `up` does not lift.
    pub usage_parked: bool,
}

/// One roster row, as the swarm serves it. Only what the plugin shows is read;
/// the rest (config PR, archetype, last-seen time) is ignored.
#[derive(Debug, Deserialize)]
struct SwarmRow {
    name: String,
    /// The hive the agent is on; `null` for one the swarm has not placed.
    #[serde(default)]
    hive: Option<String>,
    /// `fresh`, `stale`, `never_reported` or `unknown`. `unknown` is an agent
    /// that reports but is not in the swarm's roster; it never counts as
    /// running, however recent its report.
    #[serde(default)]
    freshness: Option<String>,
    /// The agent's own report; `null` for one that never reported.
    #[serde(default)]
    snapshot: Option<Snapshot>,
    /// The swarm's declaration: `up`, `offline`, `paused` or `destroyed`. A
    /// destroyed agent has no row.
    #[serde(default)]
    wanted: Option<String>,
    #[serde(default)]
    needs_login: Option<bool>,
    /// Why the agent's own harness paused its turn loop, when it did.
    #[serde(default)]
    paused_by_hive: Option<String>,
    /// Set while the agent is parked on a used-up usage window. Its own field,
    /// not a `paused_by_hive` reason; the content (when the window resets) is
    /// not shown.
    #[serde(default)]
    paused_usage_limit: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    #[serde(default)]
    status_text: Option<String>,
    /// Unix seconds.
    #[serde(default)]
    status_set_at: Option<i64>,
    #[serde(default)]
    running: bool,
}

impl From<SwarmRow> for AgentStatusRow {
    fn from(row: SwarmRow) -> Self {
        let fresh = row.freshness.as_deref() == Some("fresh");
        let snapshot = row.snapshot;
        AgentStatusRow {
            name: row.name,
            // A report that went quiet says nothing about now, and an agent that
            // never reported is not known to be up.
            running: fresh && snapshot.as_ref().is_some_and(|s| s.running),
            needs_login: row.needs_login.unwrap_or(false),
            paused: row.wanted.as_deref() == Some("paused")
                || row.paused_by_hive.is_some()
                || row.paused_usage_limit.is_some(),
            status_text: snapshot.as_ref().and_then(|s| s.status_text.clone()),
            status_set_at: snapshot
                .and_then(|s| s.status_set_at)
                .and_then(|secs| jiff::Timestamp::from_second(secs).ok())
                .map(|at| at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()),
            // Only a fresh report can be behind the declaration: a quiet one
            // says nothing about now, so a declaration set against it would
            // read `starting...` for as long as the hive stayed silent.
            wants_running: match row.wanted.as_deref() {
                Some("up") if fresh => Some(true),
                Some("offline") if fresh => Some(false),
                _ => None,
            },
            ..AgentStatusRow::default()
        }
    }
}

/// Map the body of `GET /api/agents/status` onto roster rows.
///
/// A row this build cannot read costs that row, not the roster: it is skipped
/// with a warning, the rule the `host.sock` mirror keeps for its own rows.
///
/// # Errors
///
/// [`HiveError::Protocol`] when the body is not a JSON array.
pub fn rows(body: &[u8]) -> Result<Vec<AgentStatusRow>, HiveError> {
    roster(body).map(|roster| roster.rows)
}

/// [`rows`], with the hive each agent is on.
///
/// # Errors
///
/// As [`rows`].
pub fn roster(body: &[u8]) -> Result<Roster, HiveError> {
    let values: Vec<serde_json::Value> =
        serde_json::from_slice(body).map_err(|e| HiveError::Protocol {
            reason: format!("the swarm's roster is not a JSON array: {e}"),
        })?;
    let mut roster = Roster::default();
    for value in values {
        match serde_json::from_value::<SwarmRow>(value) {
            Ok(row) if row.wanted.as_deref() == Some("destroyed") => {}
            Ok(row) => {
                let placed = row.hive.clone().map(|hive| Placed {
                    hive,
                    running: row.freshness.as_deref() == Some("fresh")
                        && row.snapshot.as_ref().is_some_and(|s| s.running),
                    wanted: row.wanted.clone(),
                    usage_parked: row.paused_usage_limit.is_some(),
                });
                let name = row.name.clone();
                roster.rows.push(row.into());
                if let Some(placed) = placed {
                    roster.placed.insert(name, placed);
                }
            }
            Err(e) => tracing::warn!(%e, "skipping a roster row this build cannot read"),
        }
    }
    Ok(roster)
}

/// A loopback gateway for tests here and in [`crate::poll`].
#[cfg(test)]
pub(crate) mod testing {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// One scripted reply per connection, and what each request carried.
    pub(crate) struct Gateway {
        pub(crate) origin: String,
        pub(crate) requests: Arc<Mutex<Vec<String>>>,
    }

    /// Serve `replies` in order, one per connection, with `Connection: close`
    /// so the client opens a new one for a retry.
    pub(crate) fn gateway(replies: Vec<(u16, &'static str, &'static str)>) -> Gateway {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for (status, extra, body) in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                // A request with a body (`PUT`): read what `Content-Length` says
                // follows the head, so the test can see it.
                let text = String::from_utf8_lossy(&head).into_owned();
                let want = text
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .and_then(|n| n.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let split = text.find("\r\n\r\n").map_or(text.len(), |at| at + 4);
                let mut got = head[split..].to_vec();
                while got.len() < want {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                }
                seen.lock().expect("requests").push(format!(
                    "{}{}",
                    &text[..split],
                    String::from_utf8_lossy(&got)
                ));
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        Gateway { origin, requests }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::gateway;
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::net::TcpListener;

    /// Rows as `GET /api/agents/status` serves them: the shape of hyperhive's
    /// `swarm-mock` fixture (`frontend/packages/swarm-mock/fixtures.json`), with
    /// the fields the controller's `AgentStatusView` documents added.
    const ROSTER: &str = r#"[
      {"name":"iris","hive":"pr1ma","freshness":"fresh","last_seen_unix":1796464867,
       "snapshot":{"status_text":"reviewing a PR","status_set_at":1796464800,"running":true},
       "config_pr":null,"wanted":"up","needs_login":false},
      {"name":"argus","hive":"pr1ma","freshness":"fresh","last_seen_unix":1796464830,
       "snapshot":{"status_text":null,"status_set_at":null,"running":true},
       "wanted":"paused","needs_login":true},
      {"name":"lexis","hive":"pr1ma","freshness":"stale","last_seen_unix":1796000000,
       "snapshot":{"status_text":"old news","status_set_at":1796000000,"running":true},
       "wanted":"up"},
      {"name":"updo","hive":"pr1ma","freshness":"never_reported","snapshot":null,"wanted":"up"},
      {"name":"atlas","hive":"pr1ma","freshness":"fresh",
       "snapshot":{"status_text":"stuck","status_set_at":null,"running":true},
       "wanted":"up","paused_by_hive":"usage limit"}
    ]"#;

    fn fetch(origin: &str, tokens: &dyn TokenSource) -> Result<Vec<AgentStatusRow>, HiveError> {
        fetch_status(origin, tokens, None, &RefusedToken::default()).map(|r| r.rows)
    }

    fn by_name<'a>(rows: &'a [AgentStatusRow], name: &str) -> &'a AgentStatusRow {
        rows.iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("no row for {name}"))
    }

    /// The written `…Z` form as literal bytes at the edges: the epoch, a
    /// single-digit month/day/hour, and the last second of a year.
    #[test]
    fn a_status_time_is_written_as_second_precision_rfc3339_utc_literally() {
        let written = |secs: i64| {
            let body = format!(
                r#"[{{"name":"a","hive":"h","freshness":"fresh",
                    "snapshot":{{"status_set_at":{secs},"running":true}},"wanted":"up"}}]"#
            );
            rows(body.as_bytes()).expect("a roster")[0]
                .status_set_at
                .clone()
        };
        assert_eq!(written(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(
            written(1_767_225_599).as_deref(),
            Some("2025-12-31T23:59:59Z")
        );
        assert_eq!(
            written(1_788_775_200).as_deref(),
            Some("2026-09-07T10:00:00Z")
        );
        assert_eq!(
            written(1_767_228_065).as_deref(),
            Some("2026-01-01T00:41:05Z")
        );
        // Out of range: no label, never a panic.
        assert_eq!(written(i64::MAX), None);
    }

    #[test]
    fn a_fresh_running_agent_maps_with_its_status_and_an_rfc3339_time() {
        let all = rows(ROSTER.as_bytes()).expect("a roster");
        assert_eq!(all.len(), 5);
        let iris = by_name(&all, "iris");
        assert!(iris.running && !iris.paused && !iris.needs_login);
        assert_eq!(iris.status_text.as_deref(), Some("reviewing a PR"));
        // 1796464800 is 2026-12-05T10:00:00Z.
        assert_eq!(iris.status_set_at.as_deref(), Some("2026-12-05T10:00:00Z"));
        assert_eq!(iris.url, None, "the swarm names no per-agent page here");
    }

    #[test]
    fn the_swarms_declaration_and_flags_map_to_the_rows_flags() {
        let all = rows(ROSTER.as_bytes()).expect("a roster");
        let argus = by_name(&all, "argus");
        assert!(argus.paused, "wanted = paused");
        assert!(argus.needs_login);
        assert_eq!(argus.status_text, None);
        assert_eq!(argus.status_set_at, None);
        let atlas = by_name(&all, "atlas");
        assert!(atlas.paused, "the harness paused itself");
    }

    /// A quiet report says nothing about now, and a never-reported agent is not
    /// known to be up, however its snapshot reads.
    #[test]
    fn only_a_fresh_report_counts_as_running() {
        let all = rows(ROSTER.as_bytes()).expect("a roster");
        assert!(!by_name(&all, "lexis").running, "stale");
        assert!(!by_name(&all, "updo").running, "never reported");
        assert_eq!(by_name(&all, "updo").status_text, None);
    }

    #[test]
    fn a_row_this_build_cannot_read_costs_that_row_not_the_roster() {
        let body = r#"[{"name":"iris","freshness":"fresh"},{"hive":"pr1ma"},
                       {"name":"argus","snapshot":{"running":"yes"}}]"#;
        let all = rows(body.as_bytes()).expect("a roster");
        assert_eq!(
            all.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["iris"]
        );
    }

    #[test]
    fn an_answer_that_is_not_an_array_is_a_protocol_error() {
        for body in ["{}", "<html>log in</html>", "", "null"] {
            let err = rows(body.as_bytes()).expect_err(body);
            assert!(matches!(err, HiveError::Protocol { .. }), "{body}: {err:?}");
        }
        assert_eq!(rows(b"[]").expect("empty"), Vec::new());
    }

    #[test]
    fn the_status_url_takes_a_domain_or_an_origin_and_drops_any_path() {
        for (swarm, want) in [
            ("swarm.example", "https://swarm.example/api/agents/status"),
            (
                "https://swarm.example/",
                "https://swarm.example/api/agents/status",
            ),
            (
                "https://swarm.example/ui/x",
                "https://swarm.example/api/agents/status",
            ),
            (
                "http://127.0.0.1:8080",
                "http://127.0.0.1:8080/api/agents/status",
            ),
        ] {
            assert_eq!(status_url(swarm).as_deref(), Ok(want), "{swarm}");
        }
        assert_eq!(
            status_url("HTTPS://swarm.example").as_deref(),
            Ok("https://swarm.example/api/agents/status"),
            "swarmctl lowercases the scheme"
        );
        for bad in [
            "",
            "ftp://swarm.example",
            "https://",
            "swarm.example?x",
            "swarm.example#x",
            "user@swarm.example",
            "swarm.example\\x",
            "two words",
        ] {
            assert!(
                matches!(status_url(bad), Err(HiveError::Refused { .. })),
                "{bad:?}"
            );
        }
    }

    // ── The request, against a loopback server ───────────────────────────────

    /// Hands out scripted tokens and counts the asks.
    struct Tokens {
        queue: RefCell<Vec<Result<String, String>>>,
        asked: RefCell<Vec<bool>>,
        calls: Cell<u32>,
    }

    impl Tokens {
        fn new(tokens: Vec<Result<String, String>>) -> Self {
            Self {
                queue: RefCell::new(tokens),
                asked: RefCell::new(Vec::new()),
                calls: Cell::new(0),
            }
        }
    }

    impl TokenSource for Tokens {
        fn token(&self, refresh: bool) -> Result<String, String> {
            self.calls.set(self.calls.get() + 1);
            self.asked.borrow_mut().push(refresh);
            self.queue.borrow_mut().remove(0)
        }
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "the scripted answers are a Vec of Results; this builds the Ok ones"
    )]
    fn ok_token(t: &str) -> Result<String, String> {
        Ok(t.to_owned())
    }

    #[test]
    fn the_roster_is_fetched_with_the_bearer_token_and_mapped() {
        let gw = gateway(vec![(200, "", ROSTER)]);
        let tokens = Tokens::new(vec![ok_token("at-1")]);
        let all = fetch(&gw.origin, &tokens).expect("a roster");
        assert_eq!(all.len(), 5);
        let sent = gw.requests.lock().expect("requests");
        assert!(
            sent[0].starts_with("GET /api/agents/status "),
            "{}",
            sent[0]
        );
        assert!(
            sent[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer at-1"),
            "{}",
            sent[0]
        );
        assert_eq!(*tokens.asked.borrow(), [false]);
    }

    /// The gateway refuses the token the clock called good: ask `swarmctl` for
    /// a refreshed one and retry once with it.
    #[test]
    fn a_401_is_answered_by_one_refresh_and_one_retry() {
        let gw = gateway(vec![(401, "", ""), (200, "", ROSTER)]);
        let tokens = Tokens::new(vec![ok_token("at-old"), ok_token("at-new")]);
        let all = fetch(&gw.origin, &tokens).expect("the retry succeeds");
        assert_eq!(all.len(), 5);
        assert_eq!(*tokens.asked.borrow(), [false, true]);
        let sent = gw.requests.lock().expect("requests");
        assert_eq!(sent.len(), 2);
        assert!(
            sent[1].to_ascii_lowercase().contains("bearer at-new"),
            "{}",
            sent[1]
        );
    }

    #[test]
    fn a_second_401_says_to_log_in_and_does_not_retry_again() {
        let gw = gateway(vec![(401, "", ""), (401, "", "")]);
        let tokens = Tokens::new(vec![ok_token("a"), ok_token("b")]);
        let err = fetch(&gw.origin, &tokens).expect_err("refused");
        let HiveError::Refused { reason } = err else {
            panic!("not a refusal");
        };
        assert!(reason.contains("swarmctl login"), "{reason}");
        assert_eq!(tokens.calls.get(), 2, "one refresh, no more");
    }

    /// The gateway's answer to a request it will not authenticate is a redirect
    /// to the login page; it must not be followed into HTML.
    #[test]
    fn a_login_redirect_is_a_refusal_not_a_page_to_parse() {
        let gw = gateway(vec![(302, "Location: /login\r\n", "")]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = fetch(&gw.origin, &tokens).expect_err("refused");
        let HiveError::Refused { reason } = err else {
            panic!("not a refusal");
        };
        assert!(reason.contains("swarmctl login"), "{reason}");
        assert_eq!(
            gw.requests.lock().expect("requests").len(),
            1,
            "not followed"
        );
    }

    #[test]
    fn an_error_status_is_a_refusal_naming_the_status() {
        let gw = gateway(vec![(503, "", "")]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = fetch(&gw.origin, &tokens).expect_err("refused");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: "the swarm answered 503".to_owned()
            }
        );
    }

    #[test]
    fn a_gateway_that_is_down_is_unreachable_and_no_login_is_a_refusal() {
        // A port nothing listens on: bind, note it, drop.
        let port = TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = fetch(&format!("http://127.0.0.1:{port}"), &tokens).expect_err("down");
        assert!(matches!(err, HiveError::Unreachable { .. }), "{err:?}");

        let tokens = Tokens::new(vec![Err("not logged in to https://s/".to_owned())]);
        let err = fetch("http://127.0.0.1:1", &tokens).expect_err("no login");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: "not logged in to https://s/".to_owned()
            }
        );
    }

    // ── The `swarmctl token` child ────────────────────────────────────────────

    /// A stand-in `swarmctl`: a script that records its arguments.
    ///
    /// A script another test thread's `fork` still holds a write descriptor of
    /// cannot be executed (`ETXTBSY`), whatever its name; [`Swarmctl`] retries
    /// that spawn, so a test needs nothing here.
    fn fake_swarmctl(dir: &std::path::Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path.display().to_string()
    }

    /// A script something still has open for writing cannot be executed
    /// (`ETXTBSY`); the spawn is tried again until the writer lets go.
    #[test]
    fn a_swarmctl_that_is_briefly_open_for_writing_is_run_after_a_retry() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("busy");
        let mut writer = std::fs::File::create(&path).expect("create");
        writer.write_all(b"#!/bin/sh\necho tok\n").expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(writer);
        });
        let source = Swarmctl::new(path.display().to_string(), "s");
        assert_eq!(source.token(false).as_deref(), Ok("tok"));
        release.join().expect("writer released");
    }

    #[test]
    fn swarmctl_is_asked_for_the_token_of_the_swarm_and_for_a_refresh_after_a_401() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(dir.path(), "echoes", r#"echo "tok:$*""#);
        let source = Swarmctl::new(bin, "https://swarm.example");
        assert_eq!(
            source.token(false).as_deref(),
            Ok("tok:--swarm https://swarm.example token")
        );
        assert_eq!(
            source.token(true).as_deref(),
            Ok("tok:--swarm https://swarm.example token --refresh")
        );
    }

    #[test]
    fn a_swarmctl_that_fails_is_reported_with_its_own_last_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(
            dir.path(),
            "fails",
            "echo 'warning: noise' >&2; echo 'not logged in to https://s/ - run swarmctl login' >&2; exit 1",
        );
        let source = Swarmctl::new(bin, "s");
        assert_eq!(
            source.token(false),
            Err("not logged in to https://s/ - run swarmctl login".to_owned())
        );
        let empty = fake_swarmctl(dir.path(), "silent", "true");
        let source = Swarmctl::new(empty, "s");
        assert!(
            source
                .token(false)
                .expect_err("no token")
                .contains("no token")
        );
        let missing = Swarmctl::new("/nonexistent/swarmctl", "s");
        assert!(
            missing
                .token(false)
                .expect_err("cannot run")
                .contains("could not run")
        );
    }

    /// swarmctl's `main` returns an `anyhow` error: the fix is on the headline
    /// line, the root cause is the last line.
    #[test]
    fn a_swarmctl_error_chain_is_reported_by_its_headline_not_its_root_cause() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(
            dir.path(),
            "chain",
            "cat >&2 <<'E'\nError: the refresh failed; the login may be revoked - run `swarmctl --swarm https://s/ login`\n\nCaused by:\n    0: calling https://auth.s/api/oidc/token\n    1: Connection refused (os error 111)\nE\nexit 1",
        );
        let err = Swarmctl::new(bin, "s").token(false).expect_err("fails");
        assert!(err.contains("swarmctl --swarm https://s/ login"), "{err}");
        assert!(!err.starts_with("Error: "), "{err}");
    }

    /// A child that never exits is killed at its deadline, so the poll task is
    /// not wedged behind it.
    #[test]
    fn a_swarmctl_that_hangs_is_given_up_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(dir.path(), "hangs", "sleep 30; echo late");
        let source = Swarmctl {
            deadline: Duration::from_millis(300),
            ..Swarmctl::new(bin, "s")
        };
        let started = Instant::now();
        let err = source.token(false).expect_err("gave up");
        assert!(err.contains("did not answer within"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// The controller's bytes, not a hand-trimmed copy: every row carries
    /// `age_seconds` and the null `paused_*` / `archetype` fields.
    #[test]
    fn the_controllers_literal_rows_map() {
        let body = br#"[{"name":"iris","hive":"pr1ma","freshness":"fresh","last_seen_unix":1796464867,"age_seconds":7,"snapshot":{"status_text":"reviewing","status_set_at":1796464800,"running":true},"config_pr":null,"wanted":"up","needs_login":false,"paused_by_hive":null,"paused_usage_limit":null,"archetype":null},
{"name":"updo","hive":null,"freshness":"never_reported","last_seen_unix":null,"age_seconds":null,"snapshot":null,"config_pr":null,"wanted":"offline","needs_login":null,"paused_by_hive":null,"paused_usage_limit":null,"archetype":null},
{"name":"argus","hive":"pr1ma","freshness":"fresh","last_seen_unix":1796464867,"age_seconds":1,"snapshot":{"status_text":null,"status_set_at":null,"running":true,"updating":true},"config_pr":null,"wanted":"up","needs_login":null,"paused_by_hive":null,"paused_usage_limit":{"resets_at":1796470000},"archetype":{"source":"hyperhive","name":"reviewer"}},
{"name":"gone","hive":null,"freshness":"stale","last_seen_unix":1,"age_seconds":9,"snapshot":null,"config_pr":null,"wanted":"destroyed","needs_login":null,"paused_by_hive":null,"paused_usage_limit":null,"archetype":null},
{"name":"stray","hive":"pr1ma","freshness":"unknown","last_seen_unix":1796464867,"age_seconds":1,"snapshot":{"status_text":"hi","status_set_at":null,"running":true},"config_pr":null,"wanted":"up","needs_login":null,"paused_by_hive":null,"paused_usage_limit":null,"archetype":null}]"#;
        let all = rows(body).expect("a roster");
        assert_eq!(
            all.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["iris", "updo", "argus", "stray"],
            "a destroyed agent has no row"
        );
        let iris = by_name(&all, "iris");
        assert!(iris.running && !iris.paused && !iris.needs_login);
        assert_eq!(iris.status_set_at.as_deref(), Some("2026-12-05T10:00:00Z"));
        let updo = by_name(&all, "updo");
        assert!(!updo.running && !updo.paused);
        let argus = by_name(&all, "argus");
        assert!(argus.running && argus.paused, "parked on the usage limit");
        assert!(!by_name(&all, "stray").running, "not in the roster");
    }

    // ── The gateway's certificate ────────────────────────────────────────────

    const TLS_DIR: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../trollshell-agent-window/tests/fixtures/tls/"
    );

    fn certs_of(roots: &ureq::tls::RootCerts) -> usize {
        match roots {
            ureq::tls::RootCerts::Specific(certs) => certs.len(),
            _ => 0,
        }
    }

    /// The swarm's CA is trusted beside the machine's bundle, as `swarmctl` does,
    /// and the public roots are the fallback for a machine with no bundle.
    #[test]
    fn the_swarms_own_ca_is_trusted_beside_the_system_bundle() {
        use ureq::tls::RootCerts;
        let ca = format!("{TLS_DIR}fixture-ca.pem");
        let bundle = format!("{TLS_DIR}gateway.pem");
        assert!(matches!(root_certs(None, None), Ok(RootCerts::WebPki)));
        assert!(matches!(
            root_certs(Some("  "), None),
            Ok(RootCerts::WebPki)
        ));
        let system = certs_of(&root_certs(None, Some(&bundle)).expect("the bundle"));
        assert!(system > 0, "the machine's bundle is read");
        let both = certs_of(&root_certs(Some(&ca), Some(&bundle)).expect("both"));
        assert!(
            both > system,
            "{both} should add the swarm's CA to {system}"
        );
        let only = certs_of(&root_certs(Some(&ca), None).expect("the CA"));
        assert!(
            only > 0,
            "a machine with no bundle trusts the swarm's CA alone"
        );
    }

    #[test]
    fn an_unusable_ca_file_is_a_refusal_naming_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let junk = dir.path().join("junk.pem");
        std::fs::write(&junk, "not a certificate").expect("write");
        let junk = junk.display().to_string();
        for path in ["/nonexistent/ca.pem", junk.as_str()] {
            let err = root_certs(Some(path), None).expect_err(path);
            assert!(err.contains(CA_FILE_ENV) && err.contains(path), "{err}");
            let tokens = Tokens::new(Vec::new());
            let refusal = fetch_status("https://s", &tokens, Some(path), &RefusedToken::default())
                .expect_err("refused");
            assert!(matches!(refusal, HiveError::Refused { .. }), "{refusal:?}");
            assert_eq!(
                tokens.calls.get(),
                0,
                "no token is minted for a swarm we cannot verify"
            );
        }
    }

    /// A TLS gateway on loopback with `leaf`, answering the roster.
    fn tls_gateway(leaf: &str, key: &str) -> String {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        use std::io::{Read, Write};
        let certs = CertificateDer::pem_file_iter(format!("{TLS_DIR}{leaf}"))
            .expect("leaf")
            .collect::<Result<Vec<_>, _>>()
            .expect("pem");
        let key = PrivateKeyDer::from_pem_file(format!("{TLS_DIR}{key}")).expect("key");
        let cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(
                rustls::crypto::ring::default_provider().into(),
            )
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("cfg"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let conn = rustls::ServerConnection::new(Arc::clone(&cfg)).expect("conn");
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let (mut buf, mut chunk) = (Vec::new(), [0u8; 1024]);
                while let Ok(n @ 1..) = tls.read(&mut chunk) {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let body = ROSTER.as_bytes();
                        let _ = write!(
                            tls,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = tls.write_all(body);
                        tls.conn.send_close_notify();
                        let _ = tls.flush();
                        break;
                    }
                }
            }
        });
        format!("https://127.0.0.1:{port}")
    }

    /// The swarm's CA is what the handshake checks: the gateway's chain passes
    /// with it, fails `UnknownIssuer` (with a hint at the variable) without it,
    /// and a leaf from another CA fails even with it.
    #[test]
    fn the_ca_file_is_what_the_handshake_trusts() {
        let ca = format!("{TLS_DIR}fixture-ca.pem");
        let ours = tls_gateway("server-leaf.pem", "server-leaf-key.pem");
        let tokens = Tokens::new(vec![ok_token("t"), ok_token("t")]);
        let all = fetch_status(&ours, &tokens, Some(&ca), &RefusedToken::default())
            .expect("trusted through the file");
        assert_eq!(all.rows.len(), 5);
        let err =
            fetch_status(&ours, &tokens, None, &RefusedToken::default()).expect_err("unknown CA");
        let HiveError::Unreachable { reason } = &err else {
            panic!("{err:?}");
        };
        assert!(
            reason.contains("UnknownIssuer") && reason.contains(CA_FILE_ENV),
            "{reason}"
        );

        let theirs = tls_gateway("other-leaf.pem", "other-leaf-key.pem");
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = fetch_status(&theirs, &tokens, Some(&ca), &RefusedToken::default())
            .expect_err("another CA");
        assert!(
            matches!(&err, HiveError::Unreachable { reason } if reason.contains("UnknownIssuer")),
            "{err:?}"
        );
    }

    // ── What the gateway answers ─────────────────────────────────────────────

    #[test]
    fn an_error_status_shows_the_controllers_reason() {
        let gw = gateway(vec![(
            503,
            "",
            "no identity bridge is configured on this host\nmore",
        )]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = fetch(&gw.origin, &tokens).expect_err("refused");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: "the swarm answered 503: no identity bridge is configured on this host"
                    .to_owned()
            }
        );
    }

    /// A roster past the answer cap is a protocol error, not memory.
    #[test]
    fn an_answer_past_the_cap_is_a_protocol_error() {
        let big: &'static str = Box::leak("x".repeat(MAX_ANSWER_BYTES + 16).into_boxed_str());
        let gw = gateway(vec![(200, "", big)]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = fetch(&gw.origin, &tokens).expect_err("too big");
        assert!(matches!(err, HiveError::Protocol { .. }), "{err:?}");
    }

    // ── swarmctl's pipes ─────────────────────────────────────────────────────

    #[test]
    fn a_swarmctl_that_writes_more_than_a_pipe_buffer_still_answers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(
            dir.path(),
            "chatty",
            "head -c 70000 /dev/zero | tr '\\0' x >&2; echo tok",
        );
        let source = Swarmctl {
            deadline: Duration::from_secs(3),
            ..Swarmctl::new(bin, "s")
        };
        assert_eq!(source.token(false).as_deref(), Ok("tok"));
    }

    /// A wrapper that exits while a background process still holds its stdout
    /// must not hold the poll past the deadline.
    #[test]
    fn a_background_process_holding_stdout_neither_delays_nor_leaks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(dir.path(), "bg", "sleep 4 & echo tok");
        let source = Swarmctl {
            deadline: Duration::from_secs(1),
            ..Swarmctl::new(bin, "s")
        };
        let started = Instant::now();
        assert_eq!(source.token(false).as_deref(), Ok("tok"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// Before the `token` verb existed, clap's own words are the headline.
    #[test]
    fn a_swarmctl_without_the_token_verb_is_named_not_its_help_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(
            dir.path(),
            "old",
            "printf \"error: unrecognized subcommand 'token'\\n\\nUsage: swarmctl [OPTIONS] <COMMAND>\\n\\nFor more information, try '--help'.\\n\" >&2; exit 2",
        );
        let err = Swarmctl::new(bin, "s")
            .token(false)
            .expect_err("old swarmctl");
        assert!(err.contains("unrecognized subcommand"), "{err}");
        assert!(err.contains("update it"), "{err}");
    }

    /// The token is the last line of stdout, so a notice a wrapper prints first
    /// is not part of it.
    #[test]
    fn the_token_is_the_last_line_of_stdout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = fake_swarmctl(dir.path(), "notice", "echo 'using the cache'; echo tok");
        assert_eq!(Swarmctl::new(bin, "s").token(false).as_deref(), Ok("tok"));
    }

    // ── A refused login is not re-presented every poll ──────────────────────

    /// A gateway that 401s a freshly minted token must not cost a refresh per
    /// poll: the second poll sees the same refused token and stops.
    #[test]
    fn a_login_the_gateway_refuses_is_refreshed_once_not_every_poll() {
        let gw = gateway(vec![(401, "", ""), (401, "", "")]);
        let tokens = Tokens::new(vec![ok_token("a"), ok_token("b"), ok_token("b")]);
        let refused = RefusedToken::default();
        for _ in 0..2 {
            let err = fetch_status(&gw.origin, &tokens, None, &refused).expect_err("refused");
            let HiveError::Refused { reason } = err else {
                panic!("not a refusal");
            };
            assert!(reason.contains("swarmctl login"), "{reason}");
        }
        assert_eq!(*tokens.asked.borrow(), [false, true, false]);
        assert_eq!(
            gw.requests.lock().expect("requests").len(),
            2,
            "no third GET"
        );
    }

    /// A different token, or an answer, ends the refusal.
    #[test]
    fn a_new_token_is_tried_again_and_an_answer_clears_the_latch() {
        let gw = gateway(vec![(401, "", ""), (401, "", ""), (200, "", ROSTER)]);
        let tokens = Tokens::new(vec![ok_token("a"), ok_token("b"), ok_token("c")]);
        let refused = RefusedToken::default();
        fetch_status(&gw.origin, &tokens, None, &refused).expect_err("refused");
        assert_eq!(refused.lock().expect("latch").as_deref(), Some("b"));
        let all = fetch_status(&gw.origin, &tokens, None, &refused).expect("c is accepted");
        assert_eq!(all.rows.len(), 5);
        assert_eq!(*refused.lock().expect("latch"), None);
    }

    // ── Declaring what the swarm wants of an agent ──────────────────────────

    fn put(
        origin: &str,
        tokens: &dyn TokenSource,
        hive: &str,
        agent: &str,
        w: Wanted,
    ) -> Result<(), HiveError> {
        set_state(
            origin,
            tokens,
            None,
            &RefusedToken::default(),
            (hive, agent),
            w,
        )
    }

    #[test]
    fn the_roster_keeps_where_each_agent_is_and_what_the_swarm_says_of_it() {
        let roster = roster(ROSTER.as_bytes()).expect("a roster");
        assert_eq!(roster.placed.len(), 5);
        let iris = &roster.placed["iris"];
        assert_eq!(
            (
                iris.hive.as_str(),
                iris.running,
                iris.wanted.as_deref(),
                iris.usage_parked
            ),
            ("pr1ma", true, Some("up"), false)
        );
        assert!(
            !roster.placed["lexis"].running,
            "a stale report is not running"
        );
        assert!(!roster.placed["updo"].running, "never reported");
        let unplaced = br#"[{"name":"x","hive":null,"wanted":"up"},{"name":"y","wanted":"up"}]"#;
        assert!(self::roster(unplaced).expect("a roster").placed.is_empty());
        let parked = br#"[{"name":"z","hive":"h","freshness":"fresh","snapshot":{"running":true},"wanted":"up","paused_usage_limit":{"resets_at":1}}]"#;
        assert!(self::roster(parked).expect("a roster").placed["z"].usage_parked);
    }

    #[test]
    fn a_fresh_declaration_is_carried_to_the_row_and_a_quiet_report_carries_none() {
        let wants = |body: &str| {
            let rows = rows(body.as_bytes()).expect("a roster");
            rows[0].wants_running
        };
        let row = |freshness: &str, wanted: &str| {
            format!(
                r#"[{{"name":"a","hive":"h","freshness":"{freshness}","snapshot":{{"running":false}},"wanted":"{wanted}"}}]"#
            )
        };
        assert_eq!(wants(&row("fresh", "up")), Some(true));
        assert_eq!(wants(&row("fresh", "offline")), Some(false));
        assert_eq!(wants(&row("fresh", "paused")), None);
        assert_eq!(wants(&row("stale", "up")), None, "a quiet report");
        assert_eq!(wants(&row("never_reported", "up")), None);
        assert_eq!(wants(&row("unknown", "offline")), None);
    }

    #[test]
    fn a_state_is_put_to_the_agents_path_with_the_bearer_token() {
        let gw = gateway(vec![(200, "", "[]")]);
        let tokens = Tokens::new(vec![ok_token("at-1")]);
        put(&gw.origin, &tokens, "pr1ma", "iris", Wanted::Offline).expect("declared");
        let sent = gw.requests.lock().expect("requests");
        assert!(
            sent[0].starts_with("PUT /api/hives/pr1ma/agents/iris/state "),
            "{}",
            sent[0]
        );
        let lower = sent[0].to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer at-1"), "{}", sent[0]);
        assert!(
            lower.contains("content-type: application/json"),
            "{}",
            sent[0]
        );
        assert!(sent[0].ends_with(r#"{"state":"offline"}"#), "{}", sent[0]);
    }

    #[test]
    fn a_state_put_is_answered_by_one_refresh_after_a_401_too() {
        let gw = gateway(vec![(401, "", ""), (200, "", "[]")]);
        let tokens = Tokens::new(vec![ok_token("old"), ok_token("new")]);
        put(&gw.origin, &tokens, "pr1ma", "iris", Wanted::Up).expect("declared");
        assert_eq!(*tokens.asked.borrow(), [false, true]);
    }

    /// The controller's problem+json reason reaches the operator, not just "404".
    #[test]
    fn a_controller_refusal_shows_its_reason() {
        let gw = gateway(vec![(
            404,
            "",
            r#"{"status":404,"title":"Not Found","detail":"agent \"iris\" is not declared at swarm level on hive \"pr1ma\"; create it there"}"#,
        )]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = put(&gw.origin, &tokens, "pr1ma", "iris", Wanted::Up).expect_err("declined");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: "the swarm answered 404: agent \"iris\" is not declared at swarm level on hive \"pr1ma\"; create it there"
                    .to_owned()
            }
        );
    }

    /// A name that is not an identifier never reaches the path.
    #[test]
    fn a_name_that_could_change_the_path_is_refused_before_any_token() {
        let tokens = Tokens::new(Vec::new());
        for (hive, agent) in [
            ("pr1ma", "../x"),
            ("pr1ma", "a/b"),
            ("", "iris"),
            ("p?q", "iris"),
            ("pr1ma", ""),
        ] {
            let err = put("https://s", &tokens, hive, agent, Wanted::Up).expect_err(agent);
            assert!(
                matches!(err, HiveError::Refused { .. }),
                "{hive}/{agent}: {err:?}"
            );
        }
        assert_eq!(tokens.calls.get(), 0);
    }

    #[test]
    fn each_wanted_state_has_the_controllers_spelling() {
        assert_eq!(
            [Wanted::Up, Wanted::Offline, Wanted::Paused].map(Wanted::as_str),
            ["up", "offline", "paused"]
        );
    }

    /// The request as the controller reads it, and its literal conflict answer.
    #[test]
    fn the_put_bytes_and_the_controllers_literal_conflict() {
        let detail = "agent \"iris\" is placed on hive pr1ma, not \"beta\" - agent names are unique across the swarm; declare its state there, or destroy it there first to move it";
        let body: &'static str = Box::leak(
            format!(
                r#"{{"status":409,"title":"Conflict","detail":"{}"}}"#,
                detail.replace('"', "\\\"")
            )
            .into_boxed_str(),
        );
        let gw = gateway(vec![(
            409,
            "Content-Type: application/problem+json\r\n",
            body,
        )]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = put(&gw.origin, &tokens, "beta", "iris", Wanted::Up).expect_err("409");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: format!("the swarm answered 409: {detail}")
            }
        );
        let sent = gw.requests.lock().expect("requests")[0].clone();
        let lower = sent.to_ascii_lowercase();
        assert!(
            sent.starts_with("PUT /api/hives/beta/agents/iris/state HTTP/1.1\r\n"),
            "{sent}"
        );
        assert!(lower.contains("authorization: bearer t\r\n"), "{sent}");
        assert_eq!(lower.matches("content-type:").count(), 1, "{sent}");
        assert!(
            lower.contains("content-type: application/json\r\n"),
            "{sent}"
        );
        assert!(sent.ends_with("\r\n\r\n{\"state\":\"up\"}"), "{sent}");
    }

    /// A long `detail` (an `anyhow` chain) is shortened, not dropped, and its
    /// control characters do not reach the toast.
    #[test]
    fn a_long_problem_detail_is_shortened_not_dropped() {
        let detail = format!(
            "cannot tell whether iris is already declared, so it was not placed:\\n{}",
            "reading hive-wanted-pr1ma: nats: timed out: ".repeat(40)
        );
        let body: &'static str = Box::leak(
            format!(r#"{{"status":500,"title":"Internal Server Error","detail":"{detail}"}}"#)
                .into_boxed_str(),
        );
        assert!(body.len() > 1024);
        let gw = gateway(vec![(500, "", body)]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = put(&gw.origin, &tokens, "pr1ma", "iris", Wanted::Up).expect_err("500");
        let HiveError::Refused { reason } = &err else {
            panic!("{err:?}");
        };
        assert!(
            reason.starts_with(
                "the swarm answered 500: cannot tell whether iris is already declared"
            ),
            "{reason}"
        );
        assert!(reason.ends_with('…'), "{reason}");
        assert!(
            !reason.contains('\n') && reason.chars().count() < 340,
            "{reason}"
        );
    }

    #[test]
    fn an_empty_detail_falls_back_to_the_title_and_then_to_the_bare_status() {
        let gw = gateway(vec![(409, "", r#"{"title":"Conflict","detail":""}"#)]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = put(&gw.origin, &tokens, "pr1ma", "iris", Wanted::Up).expect_err("409");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: "the swarm answered 409: Conflict".to_owned()
            }
        );
        let gw = gateway(vec![(409, "", r#"{"detail":""}"#)]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = put(&gw.origin, &tokens, "pr1ma", "iris", Wanted::Up).expect_err("409");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: "the swarm answered 409".to_owned()
            }
        );
    }

    /// An nginx error page is not a reason.
    #[test]
    fn an_html_error_page_is_not_shown_as_the_reason() {
        let gw = gateway(vec![(
            403,
            "Content-Type: text/html\r\n",
            "<html>\r\n<head><title>403 Forbidden</title></head>\r\n<body>\r\n<center><h1>403 Forbidden</h1></center>\r\n<hr><center>nginx</center>\r\n</body>\r\n</html>\r\n",
        )]);
        let tokens = Tokens::new(vec![ok_token("t")]);
        let err = put(&gw.origin, &tokens, "pr1ma", "iris", Wanted::Up).expect_err("403");
        assert_eq!(
            err,
            HiveError::Refused {
                reason: "the swarm answered 403".to_owned()
            }
        );
    }
}

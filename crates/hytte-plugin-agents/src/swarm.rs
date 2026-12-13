//! The swarm's HTTP API as the roster's source: `GET /api/agents/status` through
//! the swarm domain's gateway, in place of `host.sock`.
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

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;

use crate::hive::client::MAX_ANSWER_BYTES;
use crate::hive::{AgentStatusRow, HiveError};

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
    /// The program to run, `swarmctl` unless the operator names another path.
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
    /// stderr. A token is a few bytes, so the pipes are read after the exit.
    fn run(&self, refresh: bool) -> Result<(std::process::ExitStatus, String, String), String> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(["--swarm", &self.swarm, "token"]);
        if refresh {
            cmd.arg("--refresh");
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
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
                        "{} did not answer within {} s",
                        self.bin,
                        self.deadline.as_secs()
                    ));
                }
                Err(e) => return Err(format!("could not wait for {}: {e}", self.bin)),
            }
        };
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        Ok((status, stdout, stderr))
    }
}

/// Everything left in a child's pipe, as text.
fn drain(pipe: Option<impl Read>) -> String {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The reason in swarmctl's stderr. Its `main` returns an `anyhow` error, which
/// prints `Error: <headline>`, a blank line and a `Caused by:` list: the
/// headline carries the fix ("run `swarmctl login`"), the last line is the root
/// cause. Other output (a warning, a plain line) falls back to the last line.
fn swarmctl_reason(stderr: &str) -> Option<String> {
    let headline = stderr
        .lines()
        .find_map(|l| l.trim().strip_prefix("Error: "))
        .map(str::trim)
        .filter(|l| !l.is_empty());
    headline
        .or_else(|| stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()))
        .map(str::to_owned)
}

impl TokenSource for Swarmctl {
    fn token(&self, refresh: bool) -> Result<String, String> {
        let (status, stdout, stderr) = self.run(refresh)?;
        if !status.success() {
            return Err(swarmctl_reason(&stderr)
                .unwrap_or_else(|| format!("{} token failed ({status})", self.bin)));
        }
        let token = stdout.trim().to_owned();
        if token.is_empty() {
            Err(format!("{} printed no token", self.bin))
        } else {
            Ok(token)
        }
    }
}

/// The roster URL for `swarm`: an `https://` origin or a bare domain, as
/// `swarmctl --swarm` takes it. A path on it is dropped; the route is fixed.
fn status_url(swarm: &str) -> Result<String, HiveError> {
    let full = if swarm.contains("://") {
        swarm.to_owned()
    } else {
        format!("https://{swarm}")
    };
    let (scheme, rest) = full.split_once("://").unwrap_or(("", ""));
    let host = rest.split('/').next().unwrap_or("");
    if !matches!(scheme, "https" | "http") || host.is_empty() {
        return Err(HiveError::Refused {
            reason: format!("swarm {swarm:?} is not a domain or an https:// URL"),
        });
    }
    Ok(format!("{scheme}://{host}/{STATUS_PATH}"))
}

/// What one request to the gateway came to.
enum Answer {
    Body(Vec<u8>),
    /// 401: the token was not accepted.
    Unauthorized,
    /// Anything else the gateway or the controller answered.
    Failed(HiveError),
}

/// Whom the gateway's certificate is checked against: Mozilla's roots, or
/// only the swarm's own CA when `ca_file` names one (a swarm whose gateway
/// serves a certificate nobody public signed, as hyperhive's default does).
///
/// Pinning to the one CA is the stricter choice for a client that talks to one
/// origin, and it is what `swarmctl --ca-file` does.
fn root_certs(ca_file: Option<&str>) -> Result<ureq::tls::RootCerts, String> {
    let Some(path) = ca_file.filter(|p| !p.trim().is_empty()) else {
        return Ok(ureq::tls::RootCerts::WebPki);
    };
    let pem =
        std::fs::read(path).map_err(|e| format!("could not read {CA_FILE_ENV} {path}: {e}"))?;
    let certs = ureq::tls::parse_pem(&pem)
        .filter_map(|item| match item {
            Ok(ureq::tls::PemItem::Certificate(cert)) => Some(Ok(cert)),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{CA_FILE_ENV} {path} is not a PEM certificate: {e}"))?;
    if certs.is_empty() {
        return Err(format!("{CA_FILE_ENV} {path} holds no certificate"));
    }
    Ok(ureq::tls::RootCerts::new_with_certs(&certs))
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

fn get(agent: &ureq::Agent, url: &str, token: &str) -> Answer {
    let mut resp = match agent
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .call()
    {
        Ok(resp) => resp,
        Err(e) => {
            return Answer::Failed(HiveError::Unreachable {
                reason: format!("can't reach the swarm: {e}"),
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
            return Answer::Failed(HiveError::Refused {
                reason: format!("the swarm answered {status}"),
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

/// The roster as the swarm serves it, mapped to the rows the plugin renders.
///
/// Blocking: call it from `spawn_blocking`. A 401 is answered by one token
/// refresh and one retry; a second 401 is a refusal that says to log in.
///
/// `refused` carries what that second 401 learned from one poll to the next:
/// the token the gateway refused even fresh. While `swarmctl token` still
/// hands back that token, the poll refuses without asking the gateway or
/// refreshing again, so a login the gateway will not accept costs one refresh,
/// not one every poll. A different token, or an answer, clears it.
///
/// `ca_file` is the PEM of the swarm's own CA, when its gateway needs one.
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
) -> Result<Vec<AgentStatusRow>, HiveError> {
    let url = status_url(swarm)?;
    let refuse = |reason: String| HiveError::Refused { reason };
    let agent = http_agent(root_certs(ca_file).map_err(refuse)?);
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
    let mut answer = get(&agent, &url, &token);
    if matches!(answer, Answer::Unauthorized) {
        token = tokens.token(true).map_err(refuse)?;
        answer = get(&agent, &url, &token);
    }
    match answer {
        Answer::Body(body) => {
            *last = None;
            rows(&body)
        }
        Answer::Unauthorized => {
            *last = Some(token);
            Err(login_refused())
        }
        Answer::Failed(e) => Err(e),
    }
}

/// One roster row, as the swarm serves it. Only what the plugin shows is read;
/// the rest (config PR, archetype, last-seen time) is ignored.
#[derive(Debug, Deserialize)]
struct SwarmRow {
    name: String,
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
                .and_then(|secs| DateTime::<Utc>::from_timestamp(secs, 0))
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true)),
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
    let values: Vec<serde_json::Value> =
        serde_json::from_slice(body).map_err(|e| HiveError::Protocol {
            reason: format!("the swarm's roster is not a JSON array: {e}"),
        })?;
    Ok(values
        .into_iter()
        .filter_map(|v| match serde_json::from_value::<SwarmRow>(v) {
            Ok(row) if row.wanted.as_deref() == Some("destroyed") => None,
            Ok(row) => Some(row.into()),
            Err(e) => {
                tracing::warn!(%e, "skipping a roster row this build cannot read");
                None
            }
        })
        .collect())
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
                seen.lock()
                    .expect("requests")
                    .push(String::from_utf8_lossy(&head).into_owned());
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
        fetch_status(origin, tokens, None, &RefusedToken::default())
    }

    fn by_name<'a>(rows: &'a [AgentStatusRow], name: &str) -> &'a AgentStatusRow {
        rows.iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("no row for {name}"))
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
        for bad in ["", "ftp://swarm.example", "https://"] {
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
    /// Each script gets its own file name: executing a path another test just
    /// wrote can fail with `ETXTBSY` while a sibling thread still has it open.
    fn fake_swarmctl(dir: &std::path::Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path.display().to_string()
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

    #[test]
    fn the_swarms_own_ca_replaces_the_public_roots_when_a_file_names_it() {
        use ureq::tls::RootCerts;
        assert!(matches!(root_certs(None), Ok(RootCerts::WebPki)));
        assert!(matches!(root_certs(Some("  ")), Ok(RootCerts::WebPki)));
        let ca = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../trollshell-agent-window/tests/fixtures/tls/fixture-ca.pem"
        );
        match root_certs(Some(ca)) {
            Ok(RootCerts::Specific(certs)) => assert!(!certs.is_empty()),
            other => panic!("expected the file's roots, got {other:?}"),
        }
    }

    #[test]
    fn an_unusable_ca_file_is_a_refusal_naming_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let junk = dir.path().join("junk.pem");
        std::fs::write(&junk, "not a certificate").expect("write");
        let junk = junk.display().to_string();
        for path in ["/nonexistent/ca.pem", junk.as_str()] {
            let err = root_certs(Some(path)).expect_err(path);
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
        assert_eq!(all.len(), 5);
        assert_eq!(*refused.lock().expect("latch"), None);
    }
}

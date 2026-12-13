//! The plugin's own I/O: the swarm poll loop plus the command lane.
//!
//! Spec §5.1 picks the shape deliberately. `hytte-claude-bridge` binds its
//! listener *before* handing the main thread to the SDK, because its clients
//! are other plugins; `hytte-plugin-infobroker` starts its server from
//! `sources()`, because it serves the shell. This plugin is the infobroker's
//! shape: it serves nobody but the shell, so with no shell there is nothing to
//! render and a poll loop that outlived the session would burn round trips for
//! no reader. The loop is created per session and dies with it.
//!
//! The roster comes from the swarm (`agents.toml`'s `swarm`). The old
//! `host.sock` path is gone (#1466): with `swarm` blank each poll answers one
//! refusal telling the operator to set it, with no I/O.
//!
//! # Parking
//!
//! The plugin mounts in the **sidebar**, so it subscribes `StateKey::SlotVisible`
//! and parks the poll while the sidebar is closed; and a poll answering
//! identically re-renders to an identical `View`, which the SDK dedups before
//! it reaches the wire, so a quiet swarm costs one round trip and zero frames.
//!
//! One deliberate exception to the parking: a **single seed poll at task
//! start**, regardless of visibility. The `SlotVisible` seed the runtime
//! delivers at register is whatever the sidebar happens to be
//! (`crates/hytte-plugin/src/lib.rs:472-476`), usually closed, and a card
//! reading "connecting…" until the sidebar is first opened would be a worse
//! trade than one round trip at startup.
//!
//! **A known tension, recorded rather than silently resolved.** §8's
//! `Effect::Notify` fires on a `failed` / `needs_login` **edge**, and a parked
//! poll observes no edges - so with the sidebar closed the toast does not
//! fire. If toasts from a closed sidebar are wanted, the change is a slow
//! hidden cadence here plus one key in `agents.toml`, and nothing else moves.

use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use hytte_config::xdg::Layers;
use hytte_plugin::CmdReceiver;
use hytte_plugin::poll::{Gate, Wake};
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{self, AgentsConfig, AgentsFile};
use crate::hive::HiveError;
use crate::hive::wire::{AgentStatusRow, Request};
use crate::swarm::{self, CA_FILE_ENV, Placed, RefusedToken, Swarmctl, TokenSource, Wanted};

/// What a poll or a write says when `agents.toml` names no swarm.
pub const NO_SWARM: &str = "set `swarm` in `agents.toml`";

/// A command from the reducer to this task — the sanctioned outbound lane
/// (#280). `update` is sync, so it cannot do the I/O itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// The mount surface showed (`true`) or hid (`false`).
    SetVisible(bool),
    /// Declare one write to the swarm, then re-poll immediately so the row
    /// reconciles against reality rather than against the optimistic flip.
    Send(Request),
}

/// A message from this task back into the reducer, folded as `Input::App`.
#[derive(Clone, Debug)]
pub enum Msg {
    /// `agents.toml` was (re)loaded. Boxed because it is much larger than the
    /// other variants and `clippy::large_enum_variant` is right about it.
    Config(Box<AgentsConfig>),
    /// One poll answered. With no `swarm` configured this is a refusal that
    /// says so.
    Status(Result<Vec<AgentStatusRow>, HiveError>),
    /// A [`Cmd::Send`] the swarm did not accept.
    ///
    /// The row un-sticks on the next poll either way, but "the button flipped
    /// and snapped back" explains nothing — least of all on the two failures
    /// most likely in practice, a permission problem and
    /// `agent "…" is not managed by this hive`. The reducer turns this into
    /// exactly one `Effect::Notify`; the request rides along un-phrased so
    /// the wording stays where the plugin's other toast is.
    WriteRefused {
        /// The frame that was refused.
        request: Request,
        /// The hive's own message.
        reason: String,
    },
}

/// Where the running config comes from, and how a change to it is noticed.
///
/// The same live-reload `places` gets, arrived at the same way: stat the
/// layers rather than re-parsing them every tick. `hytte-config` resolves the
/// search path (`crates/hytte-config/src/xdg.rs:130-156`), so an edit to any
/// layer — the nix-provided base or the user's overlay — is seen.
///
/// [`ConfigSource::over`] is the test seam: the production path watches the
/// process's XDG layers, which a test cannot point at a tempdir without
/// mutating global environment every other test in the binary shares.
pub struct ConfigSource {
    layers: Layers,
    stamps: Vec<Option<SystemTime>>,
}

impl ConfigSource {
    /// The real thing: `$XDG_CONFIG_DIRS` bases then the `$XDG_CONFIG_HOME`
    /// overlay, exactly the list [`config::load`] reads.
    #[must_use]
    pub fn xdg() -> Self {
        Self::over(hytte_config::xdg::config_layers(config::NAME))
    }

    /// Watch explicit layers: a [`Layers`], whose overlay slot is named, or a
    /// bare list — lowest precedence first, its last path the overlay slot —
    /// read the way `hytte_config::subsystem::load_from` reads one.
    #[must_use]
    pub fn over(layers: impl Into<Layers>) -> Self {
        let layers = layers.into();
        let stamps = layers.paths().iter().map(|p| stamp(p)).collect();
        Self { layers, stamps }
    }

    /// `true` when any layer's mtime (or existence) moved since the last call.
    fn changed(&mut self) -> bool {
        let now: Vec<Option<SystemTime>> = self.layers.paths().iter().map(|p| stamp(p)).collect();
        let moved = now != self.stamps;
        self.stamps = now;
        moved
    }

    /// Re-read the layers, with one journal line per rejected key (#1451: a
    /// bad value costs its own key here too, not the reload).
    ///
    /// `None` when a layer is unusable as a file (not TOML, or unreadable) —
    /// already logged. This is a *live* reload, so the caller keeps the config
    /// it is running on rather than swapping in the built-in default: that
    /// would point the poll at the default socket and reset `[display]` over
    /// one typo. Only the startup read ([`config::load`]) falls back to the
    /// default, because there is nothing better yet.
    fn read(&self) -> Option<AgentsConfig> {
        match hytte_config::subsystem::load_layer::<AgentsFile>(&self.layers) {
            Ok(config) => Some(config),
            Err(e) => {
                tracing::error!(%e, "agents.toml is unusable; keeping the config already in use");
                None
            }
        }
    }
}

fn stamp(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// The I/O task behind `crate::plugin::Agents::sources`.
///
/// Owns both directions: it drains the command lane and re-emits every poll as
/// a [`Msg`] on the message stream. Returns when the lane closes, which is the
/// session tearing down.
pub async fn poll_task(cmds: CmdReceiver<Cmd>, msg_tx: UnboundedSender<Msg>) {
    poll_task_with(cmds, msg_tx, config::load(), ConfigSource::xdg()).await;
}

/// [`poll_task`] with its seed config injected — the seam the park / reload /
/// seed tests drive.
///
/// It exists only because [`poll_task`] resolves its config from the **process
/// environment** (`$XDG_CONFIG_HOME`, `$HOME`), which a test cannot set without
/// serialising every other test in the binary against a global mutation. With
/// `cfg` passed in, the loop's four behaviours — parking on visibility,
/// reloading on an `agents.toml` mtime and the seed poll — are drivable in a
/// tempdir with no environment at all. The live reload still watches the real XDG layers, so what the
/// tests do not cover is only *which files* are watched.
pub async fn poll_task_with(
    cmds: CmdReceiver<Cmd>,
    msg_tx: UnboundedSender<Msg>,
    cfg: AgentsConfig,
    watch: ConfigSource,
) {
    poll_task_with_swarm(cmds, msg_tx, cfg, watch, SwarmEnv::from_env()).await;
}

/// What a swarm poll runs and trusts, apart from `agents.toml`.
#[derive(Clone, Debug)]
pub struct SwarmEnv {
    /// The program that prints the bearer token.
    pub bin: String,
    /// The PEM of the swarm's own CA, when its gateway needs one.
    pub ca_file: Option<String>,
}

impl SwarmEnv {
    /// `swarmctl` from `PATH`, and the CA in the variable `swarmctl` itself
    /// reads, so the token and the roster trust the same CA.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            bin: "swarmctl".to_owned(),
            ca_file: std::env::var(CA_FILE_ENV).ok(),
        }
    }
}

/// [`poll_task_with`] with the swarm's program and CA given, so a test can run a
/// fake `swarmctl` (a test cannot set `PATH`).
pub async fn poll_task_with_swarm(
    cmds: CmdReceiver<Cmd>,
    msg_tx: UnboundedSender<Msg>,
    mut cfg: AgentsConfig,
    mut watch: ConfigSource,
    swarm_env: SwarmEnv,
) {
    if msg_tx.send(Msg::Config(Box::new(cfg.clone()))).is_err() {
        return;
    }

    let memory = SwarmMemory::default();

    // The parking, the cadence, the `biased;` lane-before-tick ordering and
    // the reset on the open edge are the SDK's since #1168 — `departures`,
    // `usage` and this file had each written the same loop out. This one
    // drives [`Gate`] rather than [`hytte_plugin::poll::gated`] because its
    // lane carries a second verb (`Cmd::Send`) and its cadence comes from a
    // config file that can be edited while the task runs.
    let mut gate = Gate::new(cmds, cfg.poll_interval(), |cmd: &Cmd| match cmd {
        Cmd::SetVisible(want) => Some(*want),
        Cmd::Send(_) => None,
    });

    // The seed poll — see the module docs on why it ignores visibility.
    poll_once(&cfg, &msg_tx, &memory, &swarm_env).await;

    while let Some(wake) = gate.next().await {
        match wake {
            // An open edge or a due tick — the gate has already reset the
            // cadence on the edge, so both run the same body.
            Wake::Refresh => {
                if reload(&mut cfg, &mut watch, &msg_tx) {
                    gate.set_period(cfg.poll_interval());
                }
                poll_once(&cfg, &msg_tx, &memory, &swarm_env).await;
            }
            Wake::Cmd(Cmd::Send(req)) => {
                // A start, stop or pause is a declaration to the swarm; with no
                // swarm configured it is refused with the way to set one.
                let written = match cfg.swarm.as_deref() {
                    Some(swarm) => write_swarm(&req, swarm, &swarm_env, &memory).await,
                    None => Err(NO_SWARM.to_owned()),
                };
                if let Err(reason) = written {
                    tracing::warn!(?req, %reason, "swarm write refused");
                    let _ = msg_tx.send(Msg::WriteRefused {
                        request: req.clone(),
                        reason,
                    });
                }
                // Re-poll regardless: the roster is the truth, and a refused
                // write (the plugin's own included) must un-stick the row's
                // optimistic flip just as fast.
                gate.reset();
                poll_once(&cfg, &msg_tx, &memory, &swarm_env).await;
            }
            // Absorbed by the gate, which answers an open edge with
            // `Wake::Refresh`. Spelled out rather than caught by a wildcard so
            // a third `Cmd` variant fails to compile here.
            Wake::Cmd(Cmd::SetVisible(_)) => {}
        }
        if msg_tx.is_closed() {
            return;
        }
    }
}

/// One roster poll against the swarm: the blocking fetch on a blocking thread,
/// its answer sent as a [`Msg::Status`].
///
/// `ca_file` is the swarm's own CA, when its gateway needs one; `memory` is what
/// the task keeps between polls.
pub(crate) async fn poll_swarm_with(
    swarm: &str,
    tokens: Arc<dyn TokenSource + Send + Sync>,
    ca_file: Option<String>,
    memory: &SwarmMemory,
    msg_tx: &UnboundedSender<Msg>,
) {
    let swarm = swarm.to_owned();
    let refused = Arc::clone(&memory.refused);
    let roster = tokio::task::spawn_blocking(move || {
        swarm::fetch_status(&swarm, tokens.as_ref(), ca_file.as_deref(), &refused)
    })
    .await
    .unwrap_or_else(|e| {
        Err(HiveError::Protocol {
            reason: format!("the roster fetch stopped unexpectedly: {e}"),
        })
    });
    let status = roster.map(|roster| {
        *memory
            .placed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = roster.placed;
        roster.rows
    });
    let _ = msg_tx.send(Msg::Status(status));
}

/// What a swarm poll task keeps between polls.
#[derive(Clone, Debug, Default)]
pub struct SwarmMemory {
    /// The token the gateway refused even fresh ([`swarm::fetch_status`]).
    pub refused: RefusedToken,
    /// Where each agent is and what the swarm says of it, from the last roster:
    /// a write names the hive and checks the click against it.
    pub placed: Arc<std::sync::Mutex<std::collections::HashMap<String, Placed>>>,
}

/// What `req` asks of the swarm, or why the swarm has no such thing: the agent
/// and what the swarm should want of it. A resume is `up`, since the swarm's
/// `paused` is an agent that is running with its turn loop parked.
///
/// Every [`Request`] is named, so a new one has to be decided here.
fn swarm_wanted(req: &Request) -> Result<(String, Wanted), String> {
    let one = |scope: &crate::hive::wire::Scope| match scope.agent_names() {
        [name] => Ok(name.clone()),
        _ => Err("the swarm starts and stops one agent at a time".to_owned()),
    };
    match req {
        Request::Start { scope } => Ok((one(scope)?, Wanted::Up)),
        Request::Stop { scope, .. } => Ok((one(scope)?, Wanted::Offline)),
        Request::SetPaused { name, paused } => Ok((
            name.clone(),
            if *paused { Wanted::Paused } else { Wanted::Up },
        )),
        Request::Restart { .. } => {
            Err("the swarm has no restart; stop the agent, then start it".to_owned())
        }
        Request::Approve { .. } | Request::Deny { .. } => {
            Err("the swarm has no approval queue here; use the swarm UI".to_owned())
        }
        Request::List
        | Request::AgentStatus
        | Request::SubscribeAgentStatus
        | Request::Urls
        | Request::Pending => Err("that is not a write the swarm takes".to_owned()),
    }
}

/// Why a click would do nothing or the wrong thing, from what the last roster
/// said of the agent; `None` when the write should go.
///
/// The swarm's `paused` is a running agent with its turn loop parked, so
/// pausing a stopped one would start it. A resume of a stopped one is let
/// through: for an agent still deploying it is the only way to start it.
fn pointless_or_wrong(agent: &str, wanted: Wanted, placed: &Placed) -> Option<String> {
    let said = placed.wanted.as_deref();
    if wanted == Wanted::Paused && !placed.running {
        return Some(format!(
            "{agent} is stopped; the swarm's `paused` is a running agent, so pausing would start it"
        ));
    }
    if wanted == Wanted::Up && placed.usage_parked && said == Some("up") {
        return Some(format!(
            "{agent} is parked on its usage limit, which resuming does not lift"
        ));
    }
    (said == Some(wanted.as_str())).then(|| {
        format!(
            "the swarm already wants {agent} {}; it reports it {}",
            wanted.as_str(),
            if placed.running { "running" } else { "stopped" }
        )
    })
}

/// A write to the swarm: declare what it wants of one agent.
async fn write_swarm(
    req: &Request,
    swarm: &str,
    env: &SwarmEnv,
    memory: &SwarmMemory,
) -> Result<(), String> {
    let (agent, wanted) = swarm_wanted(req)?;
    let placed = memory
        .placed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&agent)
        .cloned()
        .ok_or_else(|| format!("the swarm's roster names no hive for {agent}"))?;
    if let Some(reason) = pointless_or_wrong(&agent, wanted, &placed) {
        return Err(reason);
    }
    let (swarm, ca_file) = (swarm.to_owned(), env.ca_file.clone());
    let tokens = Swarmctl::new(env.bin.clone(), swarm.clone());
    let refused = Arc::clone(&memory.refused);
    tokio::task::spawn_blocking(move || {
        swarm::set_state(
            &swarm,
            &tokens,
            ca_file.as_deref(),
            &refused,
            (&placed.hive, &agent),
            wanted,
        )
    })
    .await
    .map_err(|e| format!("the write stopped unexpectedly: {e}"))?
    .map_err(|e| e.to_string())
}

/// Re-read `agents.toml` when a layer moved. `true` when the config changed
/// and the caller must re-arm its interval.
fn reload(cfg: &mut AgentsConfig, watch: &mut ConfigSource, msg_tx: &UnboundedSender<Msg>) -> bool {
    if !watch.changed() {
        return false;
    }
    let Some(next) = watch.read() else {
        return false;
    };
    if next == *cfg {
        // An mtime moved but nothing we read did (a comment edit, a touch).
        return false;
    }
    tracing::info!(swarm = ?next.swarm, poll_seconds = next.poll_seconds, "agents.toml reloaded");
    *cfg = next;
    let _ = msg_tx.send(Msg::Config(Box::new(cfg.clone())));
    true
}

/// One roster poll: the swarm's, or - with no `swarm` configured, and no I/O -
/// the refusal that says to set one.
async fn poll_once(
    cfg: &AgentsConfig,
    msg_tx: &UnboundedSender<Msg>,
    memory: &SwarmMemory,
    swarm_env: &SwarmEnv,
) {
    let Some(swarm) = &cfg.swarm else {
        let _ = msg_tx.send(Msg::Status(Err(HiveError::Refused {
            reason: NO_SWARM.to_owned(),
        })));
        return;
    };
    let source = Arc::new(Swarmctl::new(swarm_env.bin.clone(), swarm.clone()));
    poll_swarm_with(swarm, source, swarm_env.ca_file.clone(), memory, msg_tx).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::testing::gateway;
    use tokio::sync::mpsc;

    /// A token source that hands out one answer.
    struct Fixed(Result<String, String>);

    impl TokenSource for Fixed {
        fn token(&self, _refresh: bool) -> Result<String, String> {
            self.0.clone()
        }
    }

    /// The swarm's roster reaches the reducer as the same `Msg::Status` a
    /// poll sends, with the swarm's rows mapped onto the hive's.
    #[tokio::test]
    async fn a_swarm_poll_sends_the_mapped_roster_as_the_status_message() {
        let gw = gateway(vec![(
            200,
            "",
            r#"[{"name":"iris","freshness":"fresh","snapshot":{"running":true,"status_text":"busy"},"wanted":"up"},
                {"name":"argus","freshness":"fresh","snapshot":{"running":true},"wanted":"paused"}]"#,
        )]);
        let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
        poll_swarm_with(
            &gw.origin,
            Arc::new(Fixed(Ok("t".to_owned()))),
            None,
            &SwarmMemory::default(),
            &msg_tx,
        )
        .await;

        let Some(Msg::Status(Ok(rows))) = msg_rx.recv().await else {
            panic!("no roster");
        };
        assert_eq!(
            rows.iter()
                .map(|r| (r.name.as_str(), r.running, r.paused))
                .collect::<Vec<_>>(),
            [("iris", true, false), ("argus", true, true)]
        );
        assert_eq!(rows[0].status_text.as_deref(), Some("busy"));
        assert!(msg_rx.try_recv().is_err(), "one message per poll");
    }

    /// No login is a refusal that reaches the row as text, not a panic or a
    /// silent empty roster.
    #[tokio::test]
    async fn a_swarm_poll_without_a_login_sends_the_refusal() {
        let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
        let tokens = Fixed(Err("not logged in to https://s/".to_owned()));
        poll_swarm_with(
            "http://127.0.0.1:1",
            Arc::new(tokens),
            None,
            &SwarmMemory::default(),
            &msg_tx,
        )
        .await;
        let Some(Msg::Status(Err(HiveError::Refused { reason }))) = msg_rx.recv().await else {
            panic!("no refusal");
        };
        assert_eq!(reason, "not logged in to https://s/");
    }
}

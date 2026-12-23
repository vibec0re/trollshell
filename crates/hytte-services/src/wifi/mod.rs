//! Wi-Fi station tracking + network list, backed by either iwd or
//! `NetworkManager` depending on which daemon is running on the host.
//!
//! The backend is probed at startup via [`crate::wifi_backend::probe_backend`],
//! inside the service's own supervised task and retried while the probe is
//! *inconclusive* (see `probe_until_conclusive`), so a system bus that is
//! still coming up no longer latches "no wireless backend" for the process
//! lifetime (#613). Widgets are backend-agnostic — they only see the public
//! types and signal accessors exported from this module.
//!
//! # Switching backend at runtime (#633)
//!
//! The verdict is no longer latched at all. The same task then subscribes to
//! `NameOwnerChanged` for the two daemon bus names and re-probes whenever
//! either starts or stops, so a `NetworkManager` installed and started
//! mid-session, or a host moving between iwd and NM, is picked up without
//! `systemctl --user restart trollshell`.
//!
//! Three things had to exist for that to be safe, and they are worth finding
//! quickly when reading this module:
//!
//! - **A way to stop a supervised task.** `spawn_supervised` returns `()`, so
//!   the outgoing watcher could not be stopped and would race the incoming one
//!   to write the same `Mutable`s. [`hytte_reactive::spawn_supervised_handle`]
//!   is the primitive #633 added for this; `tear_down` uses it and *waits*
//!   for the watcher to unwind before clearing anything.
//! - **One place to reset per-backend state.** See `IwdPaths` on why the iwd
//!   path caches moved out of process-global `OnceLock`s and into the
//!   `WifiBackend` payload, where NM's device path already lived.
//! - **A rule for when to switch at all.** See `switch_needed`; the short
//!   version is that only a verdict naming a *different* daemon acts, so a
//!   daemon restart is not mistaken for a backend change.
//!
//! # Keeping the NM secret agent registered
//!
//! That restart rule keeps the NM backend — and its secret-agent export —
//! alive across `systemctl restart NetworkManager`, but the agent's
//! *registration* lives in NM and does not survive it, nor a reconnect of our
//! system connection. The same `NameOwnerChanged` watch therefore also renews
//! the registration (`DaemonChange::renews_nm_registration`), through a task
//! per NM commit that registers, retries and re-registers on request: see
//! the crate-private `nm_registrar` module. While the watch's match rule is
//! out, so that none of that reaches it, it re-checks on a timer instead
//! (#1710, `follow_daemon_changes`), and those re-checks, and the hole that
//! ends such an outage, ask the registrar for a check that never withdraws a
//! registration NM holds rather than a renewal (#1743).
//!
//! # Public API
//!
//! ```ignore
//! // Register once at startup:
//! .with(wifi::service())
//!
//! // Subscribe in widgets:
//! wifi::station() -> impl Signal<Item = Option<Station>>
//! wifi::networks() -> impl Signal<Item = Vec<WifiNetwork>>
//! wifi::active_prompt() -> impl Signal<Item = Option<PromptRequest>>
//!
//! // Fire-and-forget commands:
//! wifi::scan();
//! wifi::connect_network(path);
//! wifi::disconnect();
//! wifi::submit_prompt(id, &secrets);   // one value per PromptRequest::secret_keys
//! wifi::cancel_prompt(id);
//! ```

mod agent;
mod client;
mod nm_agent;
// `pub(crate)` only so `crate::retry`'s shipped-policy list can name
// `REGISTER_RETRY`; nothing outside `wifi` calls into it.
pub(crate) mod nm_registrar;
mod parse;
mod types;
mod watcher;

use futures_channel::oneshot;
use futures_signals::signal::{Mutable, Signal};
use futures_util::StreamExt as _;
use hytte_bus::{BusKind, SignalItem};
use hytte_reactive::{Service, registry, runtime, spawn_supervised, spawn_supervised_handle};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, RwLock};

use crate::retry;
// `ProbeError` is no longer named outside the tests: since #646 the policy is
// generic over the `Result`, so only `probe_backend`'s own signature mentions it.
use crate::wifi_backend::BackendChoice;

// ── Public re-exports ─────────────────────────────────────────────────────────

pub use crate::wifi_nm::{VpnProfile, WiredProfile};
pub use types::{Adapter, PromptKind, PromptRequest, Station, StationState, WifiNetwork};

// ── iwd path cache ────────────────────────────────────────────────────────────

/// The iwd object paths the watcher discovered, which the iwd command arms need
/// in order to address anything.
///
/// **Owned by the committed backend, not by the process.** Until #633 these were
/// two process-global `OnceLock<Arc<RwLock<String>>>` statics, which was fine
/// while the backend verdict was latched for the process lifetime and fatal the
/// moment it was not: a `OnceLock` is initialised once and has no clear path, so
/// an iwd → NM → iwd cycle would leave the second iwd backend reading the first
/// one's station path — addressing an object that no longer exists, with nothing
/// able to invalidate it.
///
/// Living in [`WifiBackend::Iwd`]'s payload makes teardown structural instead:
/// dropping the outgoing `WifiBackend` drops its paths, and the incoming one
/// starts from empty. That also makes the two backends symmetric — `NM` already
/// threaded its device path through [`WifiBackend::NetworkManager`]'s payload,
/// and the asymmetry was the whole of the "two mechanisms for the same job"
/// obstacle.
///
/// An `RwLock` rather than a plain `String` because the watcher rewrites it
/// whenever the station changes *within* one backend's lifetime (a USB dongle
/// swap), which is a different event from a backend switch.
///
/// Each path names what the watcher publishes, and is empty while it
/// publishes nothing there: the watcher's clears clear the paths too, before
/// the panel's values (#1659). Until #1659 they kept the last paths forever,
/// so after a station's removal or iwd's exit `scan` and `disconnect`
/// addressed a station that was gone and `set_powered` an adapter that was.
#[derive(Clone, Default)]
pub(crate) struct IwdPaths {
    station: Arc<RwLock<String>>,
    adapter: Arc<RwLock<String>>,
}

impl IwdPaths {
    /// The published `net.connman.iwd.Station` object path, or empty.
    pub(super) async fn station_path(&self) -> String {
        self.station.read().await.clone()
    }

    /// The published `net.connman.iwd.Adapter` object path, or empty.
    pub(super) async fn adapter_path(&self) -> String {
        self.adapter.read().await.clone()
    }

    /// Name the station the watcher publishes; `None` when it publishes none.
    pub(super) async fn set_station_path(&self, path: Option<&str>) {
        *self.station.write().await = path.unwrap_or_default().to_owned();
    }

    /// Name the adapter the watcher publishes; `None` when it publishes none.
    pub(super) async fn set_adapter_path(&self, path: Option<&str>) {
        *self.adapter.write().await = path.unwrap_or_default().to_owned();
    }
}

// ── Agent waiter map (module-level OnceLock for public API access) ────────────

/// Pending prompt waiters: request id → the oneshot the overlay resolves.
///
/// The payload is a `Vec<String>` — **one value per
/// [`PromptRequest::secret_keys`] entry, in that order** — not a single
/// string, because a `GetSecrets` round can ask for several secrets at once
/// and NM expects them all back in one reply. The single-secret case is simply
/// a one-element vector.
pub(super) type WaitersMap =
    Arc<AsyncMutex<HashMap<u64, oneshot::Sender<Result<Vec<String>, String>>>>>;

static WAITERS: OnceLock<WaitersMap> = OnceLock::new();

fn waiters() -> Option<&'static WaitersMap> {
    WAITERS.get()
}

pub(super) static NEXT_ID: AtomicU64 = AtomicU64::new(1);

// ── Backend discriminant (stored in WifiHandles) ──────────────────────────────

/// Which daemon is backing the Wi-Fi service on this host.
///
/// Cloneable so command functions can read it from the registry (GTK thread)
/// and then use it inside a spawned tokio task.
///
/// Both daemon variants carry the object paths their command arms address, so
/// that retiring a backend is a `drop` rather than a list of caches to
/// remember to clear (#633).
#[derive(Clone)]
pub(crate) enum WifiBackend {
    /// iwd is managing the radio. Commands use the iwd D-Bus paths its watcher
    /// discovered — see [`IwdPaths`].
    Iwd(IwdPaths),
    /// `NetworkManager` is managing the radio.
    /// The inner `Arc<RwLock<String>>` stores the current NM Wi-Fi device path
    /// (e.g. `/org/freedesktop/NetworkManager/Devices/3`), written by the
    /// watcher task once the device is discovered and updated if it changes.
    NetworkManager(Arc<RwLock<String>>),
    /// Neither backend was detected; commands are no-ops.
    None,
}

impl WifiBackend {
    /// The payload-free discriminant, for comparing a committed backend against
    /// a fresh probe verdict.
    fn kind(&self) -> BackendKind {
        match self {
            Self::Iwd(_) => BackendKind::Iwd,
            Self::NetworkManager(_) => BackendKind::NetworkManager,
            Self::None => BackendKind::None,
        }
    }
}

/// [`WifiBackend`] and [`BackendChoice`] reduced to the one thing a switch
/// decision compares: *which daemon*, with no handles attached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BackendKind {
    Iwd,
    NetworkManager,
    None,
}

impl From<BackendChoice> for BackendKind {
    fn from(choice: BackendChoice) -> Self {
        match choice {
            BackendChoice::Iwd => Self::Iwd,
            BackendChoice::NetworkManager => Self::NetworkManager,
            BackendChoice::None => Self::None,
        }
    }
}

// ── Service handle ────────────────────────────────────────────────────────────

/// Shared mutable state held in the service registry.
#[doc(hidden)]
pub struct WifiHandles {
    pub(crate) station: Mutable<Option<Station>>,
    pub(crate) networks: Mutable<Vec<WifiNetwork>>,
    pub(crate) prompts: Mutable<Option<PromptRequest>>,
    pub(crate) adapter: Mutable<Option<Adapter>>,
    /// Saved wired (ethernet) profiles. Only populated by the NM backend;
    /// stays empty for iwd / no-backend (iwd doesn't manage ethernet).
    pub(crate) wired: Mutable<Vec<WiredProfile>>,
    /// Saved VPN profiles. Only populated by the NM backend; stays empty for
    /// iwd / no-backend (iwd doesn't manage VPNs). Distinct from the poll-only
    /// `vpn::tunnels()` live-tunnel detection — these are NM connection profiles.
    pub(crate) vpn: Mutable<Vec<VpnProfile>>,
    /// iwd name-ownership signal; stays empty unless the iwd backend is chosen
    /// at least once.
    ///
    /// A `OnceLock` rather than a plain `Option` because the backend probe
    /// concludes *after* `start()` returns (see [`probe_until_conclusive`]), so
    /// the handle is parked here by the probe task.
    ///
    /// **Set at most once, and never released** — including across the backend
    /// switches #633 added. `own_name(…).start()` discards its `JoinHandle` and
    /// `OwnNameSignal` has no `Drop`, so there is nothing here to cancel; #633's
    /// plan allowed for either giving it a teardown handle or documenting why
    /// the ownership task is intentionally immortal, and this is that
    /// documentation. Keeping `mov.vibec0re.trollshell.iwd-agent` owned while NM
    /// is the live backend costs one bus name and inconveniences nobody: the
    /// object it serves answers iwd's `RequestPassphrase` callbacks, and iwd is
    /// by definition not the backend then. Re-owning it on the way back to iwd
    /// would be the actual hazard — a second export at [`AGENT_PATH`] whose
    /// eventual drop unmounts the live one — so [`start_iwd`] reuses the
    /// existing ownership instead. The agent it exported closes over the same
    /// process-lifetime `prompts`/`waiters` handles either way.
    _ownership: Arc<OnceLock<hytte_bus::OwnNameSignal>>,
    /// The committed backend and the resources it owns, or `None` before the
    /// first commit. Shared with the supervising task, which is what makes a
    /// switch — and a restart of that task — reconcile against what is already
    /// running rather than start a second copy of it.
    _live: LiveSlot,
    /// The committed backend. Starts at [`WifiBackend::None`] and is set once
    /// the probe reaches a conclusive verdict; commands issued before that see
    /// no backend, which is the same window that already exists between
    /// `start()` and the watcher's first discovery.
    ///
    /// Re-set on every backend switch, and set back to [`WifiBackend::None`]
    /// for the duration of a teardown, so a command can never dispatch against
    /// a backend whose watcher is being stopped.
    pub(crate) backend: Mutable<WifiBackend>,
}

// ── The live backend, and switching it ───────────────────────────────────────

/// Everything one committed backend started, gathered so that retiring it is a
/// single move rather than a checklist.
struct LiveBackend {
    /// What commands dispatch against; mirrored into
    /// [`WifiHandles::backend`] for the registry.
    backend: WifiBackend,
    /// Cancellation for the backend's watcher task. `None` for
    /// [`WifiBackend::None`], which starts no watcher.
    watcher: Option<hytte_reactive::SupervisorHandle>,
    /// The NM secret agent — its export and the task keeping it registered;
    /// `None` for the other two backends.
    nm_agent: Option<NmAgentLive>,
}

/// The two halves of the NM secret agent, which NM sees as one thing and this
/// process has to keep alive separately (see [`nm_registrar`]).
struct NmAgentLive {
    /// Dropping it unmounts the agent object — see
    /// [`hytte_bus::ExportHandle`], whose `Drop` is destructive by design.
    export: hytte_bus::ExportHandle,
    /// The registrar task: registers on start-up, retries a failure, and
    /// registers again on every [`Self::ask`]. Cancelled — and waited for —
    /// by [`tear_down`] before it unregisters.
    registrar: hytte_reactive::SupervisorHandle,
    /// How the `NameOwnerChanged` watch asks the registrar to register again.
    wake: Arc<nm_registrar::Wake>,
}

impl NmAgentLive {
    /// Ask the registrar to register the agent again, `how`: a renewal or a
    /// check (see `nm_registrar`'s "Two kinds of wake"). Coalescing and
    /// non-blocking: see `nm_registrar::run_registrar` for why any number of
    /// asks during one attempt cost exactly one more.
    fn ask(&self, how: nm_registrar::Ask) {
        self.wake.ask(how);
    }

    /// Tell the registrar that NM may hold none of its registration now,
    /// waking nothing: see `nm_registrar::Wake::lost`.
    fn lost(&self) {
        self.wake.lost();
    }
}

impl Drop for LiveBackend {
    fn drop(&mut self) {
        // Backstop for the one path that does not go through `tear_down`: a
        // panic unwinding a switch, which drops the outgoing backend without
        // ever having cancelled it. Its watcher would then keep running and
        // race the replacement the restarted supervisor is about to start —
        // the exact failure #633 exists to prevent, arrived at sideways. The
        // registrar the same: left running, it would keep registering an agent
        // whose export this drop is about to unmount.
        //
        // A `Drop` cannot await, so this only ends the restart loops; the
        // *waiting* stays in `tear_down`, which takes the handles out first
        // and leaves this a no-op on the ordinary path.
        if let Some(watcher) = &self.watcher {
            watcher.cancel();
        }
        if let Some(agent) = &self.nm_agent {
            agent.registrar.cancel();
        }
    }
}

/// The one committed backend, shared between the supervising task and
/// [`WifiHandles`].
///
/// An async mutex because teardown awaits (cancelling a watcher waits for its
/// run to unwind, and unregistering the NM agent is a bus call), and because
/// holding it for the whole of a switch is what serialises two changes arriving
/// back to back.
type LiveSlot = Arc<AsyncMutex<Option<LiveBackend>>>;

/// How long a switch waits for the outgoing watcher to stop before giving up on
/// it and proceeding.
///
/// The wait exists so the outgoing watcher cannot write `station`/`networks`
/// after the switch has cleared them; the bound exists because
/// [`hytte_reactive::SupervisorHandle::stopped`] is only as prompt as the run's
/// next `await`, and a wedged watcher must not take the whole service down with
/// it. Overshooting the bound is logged and then tolerated: a stale write from a
/// watcher that eventually unwinds is a cosmetic glitch, a hung switch is not.
const TEARDOWN_GRACE: Duration = Duration::from_secs(5);

/// How long to let the bus settle after a name-ownership change before
/// re-probing.
///
/// A daemon *restart* is two `NameOwnerChanged` events — the name lost, then
/// re-acquired — and probing between them reads a host that momentarily has no
/// Wi-Fi daemon. [`switch_needed`] already refuses to act on that verdict, so
/// this is the second line of defence rather than the first; it mostly saves a
/// pair of pointless bus round-trips.
const CHANGE_SETTLE: Duration = Duration::from_secs(1);

/// Whether a fresh probe verdict should replace the committed backend.
///
/// Two rules, and the second is the interesting one:
///
/// 1. Nothing committed yet — the start-up path — always commits, including
///    committing [`BackendChoice::None`] on a host that genuinely runs no Wi-Fi
///    daemon. That is the pre-#633 behaviour, unchanged.
/// 2. Afterwards, only a verdict naming a *different daemon* switches. A
///    conclusive `None` while a daemon is committed is explicitly **not** a
///    switch: that is what `systemctl restart NetworkManager` looks like from
///    the bus, and both watchers already reconnect across a daemon restart on
///    their own (`wifi_nm`'s discovery retries every 5 s, `watcher.rs` has its
///    `'discovery` loop). Tearing down there would trade a self-healing blip
///    for a guaranteed one — watcher down, panel emptied, an identical watcher
///    back up — and would do it every time the daemon is restarted.
///
/// The cost of rule 2 is that a host whose only Wi-Fi daemon is uninstalled
/// mid-session keeps a watcher looking for something that will not return,
/// which is what it already did before any of this and is cheap (a retry loop
/// on a bus name that never appears).
fn switch_needed(committed: Option<BackendKind>, probed: BackendKind) -> bool {
    match committed {
        None => true,
        Some(kind) => probed != kind && probed != BackendKind::None,
    }
}

impl Default for WifiHandles {
    fn default() -> Self {
        // We can't call own_name here without the runtime; ownership is set
        // in Service::start. Use a placeholder that gets replaced immediately.
        // This is never called in practice — start() constructs WifiHandles directly.
        unreachable!("WifiHandles must be constructed via Service::start")
    }
}

// ── Service marker ────────────────────────────────────────────────────────────

/// The Wi-Fi service marker type — pass to `App::with`.
pub struct WifiService;

pub(super) const AGENT_PATH: &str = "/mov/vibec0re/trollshell/iwd_agent";
const ANCHOR_NAME: &str = "mov.vibec0re.trollshell.iwd-agent";

// ── Backend selection: retry while inconclusive, commit once conclusive ───────
//
// Committing to the wrong backend is expensive — a *different* watcher runs per
// verdict — so before #613 an **inconclusive** probe ([`ProbeError`], "I could
// not ask") being collapsed straight into [`BackendChoice::None`] ("the bus
// answered and nobody is there") disabled Wi-Fi for the whole session; only a
// shell restart brought it back (#607).
//
// The fix is to keep asking until the answer means something. Retrying can't
// happen on the calling thread — `Service::start` runs on the GTK main thread,
// so a `block_on` retry loop there would freeze shell startup — so the probe
// and the per-verdict branch both moved inside the service's own supervised
// task, the shape `networkd.rs` already uses.
//
// What follows is the **start-up** path specifically. Since #633 a commit is no
// longer final: `recheck` re-runs the probe when a daemon starts or stops, and
// deliberately does *not* reuse this policy — see its docs for why the two
// paths want opposite things from an unanswerable bus.
//
// The retry *mechanism* — schedule, budget, the pure decision — lives in
// `crate::retry`, shared with `networkd`'s startup seed since #646. What stays
// here is the *judgement*: which probe outcomes are worth asking again about,
// and why the shipped budget is unbounded.

/// The policy this service runs: **unbounded** retry with capped backoff.
///
/// Attempt 1 is immediate; each retry waits 0.5s doubled per elapsed attempt
/// and clamped at 8s, so the schedule settles into one probe every 8s forever.
/// Wall-clock cost per attempt is *not* zero and is not worth predicting: on a
/// healthy bus a probe is sub-millisecond, but the failure mode being retried
/// is exactly the one where it is slow — [`crate::wifi_backend::probe_backend`]
/// makes two sequential `hytte_bus::call`s, each with a 25s timeout and
/// [`hytte_bus::RetryPolicy::Once`] (a different, per-call policy — not this
/// one), so a down socket costs roughly 10s per attempt (fast
/// fail plus a 5s reconnect wait, twice) and a wedged peer up to ~50s (two full
/// timeouts, which `is_transient_zbus_error` does not classify as transient, so
/// there is no retry).
///
/// **Why unbounded.** `networkd.rs` already decided this same question the
/// other way round and its reasoning transfers wholesale: picking the inert
/// verdict "leaves the link list permanently empty even once the bus recovers
/// … the cost if NM genuinely never appears is a periodic warn, which beats an
/// inert service". Both Wi-Fi watchers self-heal the same way — `wifi_nm.rs`'s
/// discovery retries every 5s and `watcher.rs` has its `'discovery` loop — so
/// there is nothing to gain by stopping. A bounded give-up would leave the user
/// in precisely #607's state (Wi-Fi gone, restart the only cure) whenever the
/// bus takes longer than the bound: the bug this fix closes, on a longer fuse.
/// The bound cannot be justified by its own give-up being logged, either — that
/// argues for a bound from the visibility of the bound being wrong.
///
/// Visibility is preserved without the latch: **every** attempt logs at
/// `error!`, deliberately and not merely every Nth, because the backoff caps at
/// 8s — so a genuinely dead bus is loud in the journal forever rather than
/// silently polled.
///
/// **The policy is one field to change.** A bounded policy is
/// `max_attempts: Some(n)` and nothing else; `networkd`'s startup refresh
/// answered the same question the same way on #621, and since #646 the two
/// subsystems share [`retry::Policy`] rather than a hand-kept cross-reference.
///
/// The schedule's invariants — a nonzero first delay, a ceiling that is
/// actually reached — are asserted over *every* shipped policy in
/// `retry`'s tests (#665), not here.
pub(crate) const PROBE_RETRY: retry::Policy = retry::Policy {
    max_attempts: None,
    initial: Duration::from_millis(500),
    max_backoff: Duration::from_secs(8),
};

/// Probe for the Wi-Fi backend, retrying only while the probe is
/// *inconclusive*, and return the verdict to commit to.
///
/// `None` means the policy told us to stop asking before the bus ever answered
/// — the service stays inert, and the give-up is logged at `error!`. Under the
/// shipped unbounded [`PROBE_RETRY`] that cannot happen; this returns only once
/// it has a real verdict.
///
/// Every inconclusive attempt is logged at `error!` and a successful retry logs
/// a `RECOVERED` line naming the attempt count: #609's diagnostic exists to
/// *measure* how often this fires, and a retry that healed quietly would trade
/// a visible permanent bug for an invisible intermittent one.
async fn probe_until_conclusive(policy: retry::Policy) -> Option<BackendChoice> {
    let mut attempt: u32 = 1;
    loop {
        let outcome = crate::wifi_backend::probe_backend().await;
        // Rendered up front so the log arms below can name the failure. Empty
        // on `Ok`, which only ever reaches the `Proceed` arm.
        let reason = outcome
            .as_ref()
            .err()
            .map_or_else(String::new, ToString::to_string);

        // The verdict is weighed *here*, not inside the policy (#646). All
        // [`retry::Policy::step`] sees is the `Ok`/`Err` split — and for this
        // probe that split already is the distinction that matters: any answer
        // is conclusive and commits, **including `Ok(BackendChoice::None)`**
        // ("the bus replied and neither daemon is present"), while `ProbeError`
        // ("I could not ask") is the only retryable outcome. Retrying a real
        // `None` would be a bug of its own — an endless poll on a host that
        // simply has no Wi-Fi daemon — and committing an `Err` as `None` was
        // #613 itself.
        let step = policy.step(&outcome, attempt);
        match step {
            retry::Step::Proceed => {
                // `Proceed` is returned for `Ok` and nothing else, so the
                // verdict is right here in the probe's own `Result`. Reading it
                // off `outcome` rather than out of the step is what keeps the
                // policy generic — and means no code path can conjure a
                // `BackendChoice` out of an error.
                let choice = outcome.expect("retry::Step::Proceed is returned only for Ok");
                // The recovery wording is gated on the *verdict*, not just on
                // having retried: a host that genuinely runs no Wi-Fi daemon
                // recovers into `None`, and telling that user "Wi-Fi is coming
                // up" would be a false line in the very diagnostic this fix
                // exists to keep trustworthy.
                if attempt == 1 {
                    tracing::info!(?choice, "wifi: selected backend");
                } else if matches!(choice, BackendChoice::None) {
                    tracing::warn!(
                        attempts = attempt,
                        "wifi: backend probe RECOVERED — the system bus is answering again, and \
                         the verdict is that NO Wi-Fi daemon is present. That is a real finding, \
                         unlike the earlier 'could not ask'; the service stays inert, correctly \
                         (issue #613)."
                    );
                } else {
                    tracing::warn!(
                        attempts = attempt,
                        ?choice,
                        "wifi: backend probe RECOVERED — an earlier attempt could not reach the \
                         system bus, and a retry has now returned a real verdict. Wi-Fi is \
                         coming up without a shell restart (issue #613)."
                    );
                }
                return Some(choice);
            }
            retry::Step::Retry { after } => {
                // Logged on *every* attempt, not every Nth: the backoff caps at
                // 8s, so a permanently dead bus stays loud here rather than
                // degrading into a silent poll. See `PROBE_RETRY`.
                tracing::error!(
                    attempt,
                    retry_in_secs = after.as_secs_f64(),
                    error = %reason,
                    "wifi: backend probe was INCONCLUSIVE — the system bus could not be queried, \
                     so it is unknown whether a Wi-Fi daemon is running. This is NOT a finding \
                     that the host has no wireless hardware. Retrying until it answers; this \
                     line repeating means the bus is still unreachable, and a \
                     `backend probe RECOVERED` line follows once it heals (issues #607, #613)."
                );
                tokio::time::sleep(after).await;
                attempt += 1;
            }
            retry::Step::GiveUp => {
                tracing::error!(
                    attempts = attempt,
                    error = %reason,
                    "wifi: backend probe STILL INCONCLUSIVE after every retry — giving up and \
                     starting inert. Wi-Fi will not work this session; this is NOT a finding \
                     that the host has no wireless hardware. Run \
                     `systemctl --user restart trollshell` once the system bus is up to \
                     re-probe (issues #607, #613)."
                );
                return None;
            }
        }
    }
}

/// The state slots a backend watcher writes into.
///
/// Grouped so the per-backend start helpers below take three arguments instead
/// of eight, and so the probe task can carry all of them across a restart with
/// one clone.
#[derive(Clone)]
struct WatchTargets {
    station: Mutable<Option<Station>>,
    networks: Mutable<Vec<WifiNetwork>>,
    prompts: Mutable<Option<PromptRequest>>,
    adapter: Mutable<Option<Adapter>>,
    wired: Mutable<Vec<WiredProfile>>,
    vpn: Mutable<Vec<VpnProfile>>,
}

/// Commit to the iwd backend: own the agent name (once per process) and start
/// the iwd watcher.
///
/// Parks the ownership handle in `ownership_out` so it outlives this call, and
/// so a later switch back to iwd finds it already there — see the field's docs
/// on why that ownership is deliberately never released.
fn start_iwd(
    targets: &WatchTargets,
    waiters: WaitersMap,
    ownership_out: &OnceLock<hytte_bus::OwnNameSignal>,
) -> LiveBackend {
    if ownership_out.get().is_none() {
        // Mount the iwd Agent on the SYSTEM bus (same as iwd's AgentManager).
        // iwd records our system-bus unique name when we call RegisterAgent,
        // then issues RequestPassphrase callbacks on the system bus. The agent
        // answers only iwd, whose unique name it looks up per call: the export
        // is reachable by any peer on the system bus (#1605). It shares the
        // prompt slot and waiters with the NM agent, but its `Cancel` reaches
        // only the requests it raised itself.
        let agent = agent::IwdAgent::new(targets.prompts.clone(), waiters);
        let own = hytte_bus::own_name(BusKind::System, ANCHOR_NAME)
            .at_path(AGENT_PATH, agent)
            .start();
        // Discarding a rejected `OwnNameSignal` is genuinely inert: it has no
        // `Drop`, so dropping it drops read access to the ownership state and
        // nothing else — the ownership task it spawned keeps running regardless.
        // Contrast `ExportHandle` in `start_network_manager`, whose drop is
        // destructive and is therefore guarded.
        let _ = ownership_out.set(own);
    }

    let paths = IwdPaths::default();
    let watcher = {
        let targets = targets.clone();
        let paths = paths.clone();
        spawn_supervised_handle("wifi", move || {
            watcher::run_wifi_watcher(
                targets.station.clone(),
                targets.networks.clone(),
                targets.prompts.clone(),
                targets.adapter.clone(),
                paths.clone(),
            )
        })
    };

    LiveBackend {
        backend: WifiBackend::Iwd(paths),
        watcher: Some(watcher),
        nm_agent: None,
    }
}

/// Commit to the `NetworkManager` backend: start the NM watcher and export the
/// secret agent.
fn start_network_manager(targets: &WatchTargets, waiters: WaitersMap) -> LiveBackend {
    let device_path_store: Arc<RwLock<String>> = Arc::new(RwLock::new(String::new()));
    let watcher = {
        let targets = targets.clone();
        let store = Arc::clone(&device_path_store);
        spawn_supervised_handle("wifi", move || {
            crate::wifi_nm::run_nm_wifi_watcher(
                targets.station.clone(),
                targets.networks.clone(),
                targets.adapter.clone(),
                targets.wired.clone(),
                targets.vpn.clone(),
                store.clone(),
            )
        })
    };

    // Mount the NM SecretAgent on the SYSTEM bus and register it with NM's
    // AgentManager. Unlike the iwd agent, NM secret agents do NOT own a
    // well-known name — NM records our system connection's unique name and
    // calls GetSecrets back on it, so we export the object name-lessly (no
    // system-bus policy entry needed). Export first, then register, so the
    // object is present before NM can call back.
    //
    // The handle goes into the returned `LiveBackend` rather than a `OnceLock`
    // that only the first commit could fill: this export is *per commit*, and
    // switching away from NM drops it, which is what unmounts the agent. That
    // also retires the "exported twice" hazard the `OnceLock` was guarding —
    // there is exactly one live export because there is exactly one live
    // backend, and `tear_down` runs before the next `start_network_manager`.
    // The agent answers only `NetworkManager`, whose unique name it looks up
    // per call: the export is reachable by any peer on the system bus.
    let nm_agent = nm_agent::NmAgent::new(targets.prompts.clone(), waiters);
    let export =
        hytte_bus::export_object(BusKind::System, crate::wifi_nm::NM_AGENT_PATH).start(nm_agent);

    // The registration is NM's to lose — an NM restart, a reconnect of our
    // system connection, or a first attempt that found no NM — so it gets a
    // task of its own that keeps it current rather than one fire-and-forget
    // call. Per commit, like the export, and stopped by `tear_down`.
    let wake = Arc::new(nm_registrar::Wake::default());
    let registrar = {
        let wake = Arc::clone(&wake);
        spawn_supervised_handle("wifi-nm-agent", move || {
            nm_registrar::run(Arc::clone(&wake))
        })
    };

    LiveBackend {
        backend: WifiBackend::NetworkManager(device_path_store),
        watcher: Some(watcher),
        nm_agent: Some(NmAgentLive {
            export,
            registrar,
            wake,
        }),
    }
}

/// Start whichever backend `choice` names, and everything that backend owns.
fn start_backend(
    choice: BackendChoice,
    targets: &WatchTargets,
    waiters: WaitersMap,
    ownership_out: &OnceLock<hytte_bus::OwnNameSignal>,
) -> LiveBackend {
    match choice {
        BackendChoice::Iwd => start_iwd(targets, waiters, ownership_out),
        BackendChoice::NetworkManager => start_network_manager(targets, waiters),
        BackendChoice::None => {
            // A positive finding: the bus answered and neither daemon is
            // present. An *inconclusive* probe never lands here — it either
            // recovered on a retry or gave up before this (#613).
            tracing::warn!("wifi: no Wi-Fi backend present — service is inactive");
            LiveBackend {
                backend: WifiBackend::None,
                watcher: None,
                nm_agent: None,
            }
        }
    }
}

/// Stop everything a committed backend started, and clear what it published.
///
/// The order is the contract. The watcher is cancelled and **waited for** first,
/// so that by the time the `Mutable`s are reset there is no task left that could
/// repopulate them — the race #633 named as the reason a naive switch is wrong
/// ("a naive switch leaves the old watcher running and racing the new one to
/// write the same `Mutable`s"). Then the NM registrar is stopped and waited for
/// the same way, so no registration can land after the `Unregister` that
/// follows it; only then does the NM registration go, then the export, then the
/// backend value itself — which is what drops the path caches.
async fn tear_down(mut live: LiveBackend, targets: &WatchTargets) {
    // Taken out rather than destructured: `LiveBackend` has a `Drop` backstop
    // (which forbids a partial move), and taking the handle here is also what
    // makes that backstop a no-op once this function has done the job properly.
    if let Some(watcher) = live.watcher.take() {
        watcher.cancel();
        if tokio::time::timeout(TEARDOWN_GRACE, watcher.stopped())
            .await
            .is_err()
        {
            tracing::warn!(
                grace_secs = TEARDOWN_GRACE.as_secs_f64(),
                "wifi: the outgoing backend's watcher did not stop within the teardown grace \
                 period; continuing the switch anyway. It may briefly write stale station or \
                 network state over the incoming backend's."
            );
        }
    }

    if let Some(agent) = live.nm_agent.take() {
        // Stop the registrar before unregistering, and wait for it: a renewal
        // that ran after the `Unregister` below would put the registration
        // back for an object this function is about to unmount — the very
        // hazard the `Unregister` exists to prevent. (A registration already
        // on the wire when the abort lands is ahead of the `Unregister` on the
        // same connection, so NM sees the two in that order.)
        agent.registrar.cancel();
        if tokio::time::timeout(TEARDOWN_GRACE, agent.registrar.stopped())
            .await
            .is_err()
        {
            tracing::warn!(
                grace_secs = TEARDOWN_GRACE.as_secs_f64(),
                "wifi_nm: the secret-agent registrar did not stop within the teardown grace \
                 period; unregistering anyway"
            );
        }

        // Withdraw the registration *before* the object goes away: NM calls
        // `GetSecrets` back on the unique name of the connection the agent
        // registered from, and that connection is `hytte_bus`'s pooled system
        // connection, which outlives this backend. Unmounting the object
        // without unregistering would leave NM calling into nothing, and
        // passphrase prompts silently failing.
        if let Err(e) = crate::wifi_nm::unregister_nm_agent().await {
            tracing::warn!(error = %e, "wifi_nm: unregistering the secret agent failed");
        }

        // `ExportHandle::drop` unmounts the interface; explicit so the
        // ordering relative to the `Unregister` above is visible rather than
        // incidental to where a binding happens to fall.
        drop(agent.export);
    }
    // `live` — and with it the `WifiBackend` holding this backend's object-path
    // caches — is dropped when this returns, which is the whole point of moving
    // those caches into the payload (see `IwdPaths`).
    drop(live);

    // Safe now, and only now: nothing is left to race these writes.
    targets.station.set(None);
    targets.networks.set(Vec::new());
    targets.prompts.set(None);
    targets.adapter.set(None);
    targets.wired.set(Vec::new());
    targets.vpn.set(Vec::new());
}

/// What a reconcile needs. Bundled because it is carried across every restart
/// of the supervising task and rebuilt on each one.
#[derive(Clone)]
struct BackendCtx {
    targets: WatchTargets,
    waiters: WaitersMap,
    ownership: Arc<OnceLock<hytte_bus::OwnNameSignal>>,
    live: LiveSlot,
    published: Mutable<WifiBackend>,
}

/// Bring the committed backend in line with `choice`, doing nothing if it
/// already is. Returns whether it started a new backend.
///
/// Holds the [`LiveSlot`] for the whole switch, so two changes arriving back to
/// back cannot interleave a teardown with a commit.
async fn apply(ctx: &BackendCtx, choice: BackendChoice) -> bool {
    let mut slot = ctx.live.lock().await;
    let committed = slot.as_ref().map(|live| live.backend.kind());
    if !switch_needed(committed, choice.into()) {
        return false;
    }

    if let Some(outgoing) = slot.take() {
        tracing::info!(
            from = ?outgoing.backend.kind(),
            to = ?choice,
            "wifi: switching wireless backend at runtime (#633)"
        );
        // Stop dispatching commands at the outgoing backend before its watcher
        // is torn down, so nothing addresses a path that is about to be
        // dropped. `None` is the same inert state the service starts in.
        ctx.published.set(WifiBackend::None);
        tear_down(outgoing, &ctx.targets).await;
    }

    let incoming = start_backend(choice, &ctx.targets, ctx.waiters.clone(), &ctx.ownership);
    // Published last, so a command can never see a backend whose watcher has
    // not been spawned yet.
    ctx.published.set(incoming.backend.clone());
    *slot = Some(incoming);
    true
}

/// Re-probe after the daemon set changed, and switch if the verdict moved.
///
/// Unlike the start-up path this does **not** retry an inconclusive probe. The
/// two paths want opposite things from a failure: at start-up giving up means
/// Wi-Fi is dead for the session, which is #607/#613 and why [`PROBE_RETRY`] is
/// unbounded. Here a backend is already committed and working, so an
/// unanswerable bus just means "ask again next time" — and there will be a next
/// time, because every daemon start and stop produces another
/// `NameOwnerChanged`. Retrying here would instead pin this task on a dead bus
/// while further events pile up behind it in a bounded channel.
///
/// `probe_backend` already logs an inconclusive result at `error!`, so
/// declining to act on it stays visible without a line of its own.
///
/// Returns whether it started a new backend — never the case for an
/// inconclusive probe.
async fn recheck(ctx: &BackendCtx) -> bool {
    let Ok(choice) = crate::wifi_backend::probe_backend().await else {
        tracing::debug!(
            "wifi: re-probe after a daemon change was inconclusive; keeping the committed backend"
        );
        return false;
    };
    apply(ctx, choice).await
}

/// Ask the committed backend's NM secret-agent registrar, if it has one, to
/// register again, `how` ([`follow_daemon_changes`] decides which). A no-op
/// on the iwd and no-daemon backends.
///
/// Takes the [`LiveSlot`] lock only to reach the wake, so a renewal requested
/// while a switch is in progress waits for the switch and then reaches
/// whichever backend it committed.
async fn renew_nm_registration(ctx: &BackendCtx, how: nm_registrar::Ask) {
    if let Some(agent) = ctx
        .live
        .lock()
        .await
        .as_ref()
        .and_then(|live| live.nm_agent.as_ref())
    {
        agent.ask(how);
    }
}

/// Tell the committed backend's NM secret-agent registrar, if it has one,
/// that NM may hold none of its registration now
/// (`nm_registrar::Wake::lost`): [`follow_daemon_changes`] does when it sees
/// its rule go. Wakes nothing. A no-op on the iwd and no-daemon backends, and
/// reaches the wake as [`renew_nm_registration`] does, so a loss told during
/// a switch reaches whichever backend the switch commits (a new NM backend's
/// registrar knows nothing yet anyway).
async fn nm_registration_lost(ctx: &BackendCtx) {
    if let Some(agent) = ctx
        .live
        .lock()
        .await
        .as_ref()
        .and_then(|live| live.nm_agent.as_ref())
    {
        agent.lost();
    }
}

/// What one item on the `NameOwnerChanged` stream means for the Wi-Fi service.
///
/// Two separate questions ride the one subscription, and this is where they are
/// told apart: whether the committed *backend* may be stale (#633 — re-probe),
/// and whether the NM secret agent's *registration* may be gone (re-register;
/// see [`nm_registrar`]). The second is the narrower one, and
/// [`Self::renews_nm_registration`] answers it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DaemonChange {
    /// One of the two Wi-Fi daemons' bus names changed hands.
    Owner {
        /// `NetworkManager`'s name gained a new, non-empty owner — it started
        /// or restarted. Its `AgentManager` is then empty, whatever this
        /// process registered with the previous instance.
        nm_appeared: bool,
    },
    /// The subscription reported a hole in its history:
    /// [`SignalItem::Resubscribed`] or [`SignalItem::Lagged`]. Anything could
    /// have changed unseen, so both questions get a "maybe". A
    /// `Resubscribed` is also how a reconnect of the pooled system connection
    /// reaches this stream — and a reconnect gives this process a new unique
    /// name, which NM's agent registry is keyed to.
    Hole,
}

impl DaemonChange {
    /// Classify one stream item, or `None` when it concerns neither daemon.
    ///
    /// Filtered in-process because [`hytte_bus::signals`] builds no `arg0=`
    /// match rule, so the subscription receives every name-ownership change on
    /// the system bus. That is one tuple decode and two string compares per
    /// event against traffic that is a handful of events a minute on an idle
    /// session — cheaper than the alternative of polling the bus for a change
    /// that usually never comes.
    fn of(item: &SignalItem) -> Option<Self> {
        match item {
            SignalItem::Event(evt) => evt
                .body
                .body()
                .deserialize::<(String, String, String)>()
                .ok()
                .and_then(|(name, _old_owner, new_owner)| Self::of_owner_change(&name, &new_owner)),
            SignalItem::Resubscribed | SignalItem::Lagged { .. } => Some(Self::Hole),
        }
    }

    /// [`Self::of`] for a decoded `NameOwnerChanged(name, old_owner,
    /// new_owner)`, less the old owner, which no rule here reads — the pure
    /// half, so the rule is testable without building a D-Bus message.
    fn of_owner_change(name: &str, new_owner: &str) -> Option<Self> {
        if name == crate::wifi_backend::NM_BUS_NAME {
            Some(Self::Owner {
                nm_appeared: !new_owner.is_empty(),
            })
        } else if name == crate::wifi_backend::IWD_BUS_NAME {
            Some(Self::Owner { nm_appeared: false })
        } else {
            None
        }
    }

    /// Whether this change may have cost the NM secret agent its registration.
    ///
    /// **Not** NM *losing* its name: the instance that held the registration
    /// is gone, and there is nobody to register with until the next one
    /// appears — which is its own event. And not iwd changing hands, which NM
    /// never hears about. A renewal that turns out unneeded is not free (see
    /// `crate::wifi_nm::ensure_nm_agent_registered_via`), so this stays as
    /// narrow as the two events that really do lose it. Which way the
    /// registrar is asked to register is [`follow_daemon_changes`]' call.
    fn renews_nm_registration(self) -> bool {
        matches!(self, Self::Owner { nm_appeared: true } | Self::Hole)
    }
}

/// Watch the system bus for either Wi-Fi daemon appearing or disappearing, and
/// reconcile the committed backend when one does — and keep the NM secret
/// agent registered across the events that cost it its registration.
///
/// `NameOwnerChanged` rather than a poll: it is the event that actually
/// corresponds to "a wireless daemon started or stopped", and it costs nothing
/// while nothing happens. The gap it leaves is a daemon that is *installed* but
/// never started — that produces no bus traffic at all, so it is picked up on
/// the next event or the next shell start, which for a daemon nobody has
/// launched is the right amount of urgency.
///
/// Reads [`hytte_bus::SignalSubscription::items`] rather than `events`, so a
/// hole in the stream (#1173) is seen rather than silently skipped: a daemon
/// change missed during it is caught by the re-probe, and a reconnect — which
/// is what a `Resubscribed` here usually is — renews the NM registration. A
/// renewal is skipped when the re-probe has just committed a new backend,
/// whose own registrar registers on start-up anyway.
///
/// The subscription's match rule can be out, and then none of that arrives:
/// before it first lands, and after a reconnect of the shell's own system
/// connection that the bus refuses it on (#1710). [`follow_daemon_changes`]
/// asks on a timer while it is out; see there.
///
/// What a change does is decided there too, including which way the
/// registrar is asked to register ([`follow_committed`] carries the wake
/// out).
///
/// Returns only if the subscription ends, which it does not in practice; the
/// caller is a supervised task, so a panic here is restarted and re-reconciled.
async fn watch_for_daemon_changes(ctx: &BackendCtx) {
    let sub = hytte_bus::signals(BusKind::System, "org.freedesktop.DBus")
        .at_path("/org/freedesktop/DBus")
        .iface("org.freedesktop.DBus")
        .signal("NameOwnerChanged")
        .start();
    let mut items = sub.items();

    follow_committed(ctx, &sub, &mut items, nm_owner, |_change| async move {
        tokio::time::sleep(CHANGE_SETTLE).await;
        recheck(ctx).await
    })
    .await;
    tracing::warn!(
        "wifi: the NameOwnerChanged subscription ended; runtime backend switching and NM \
         secret-agent re-registration are off until this task restarts"
    );
}

/// [`follow_daemon_changes`] waking the registrar of `ctx`'s committed
/// backend ([`renew_nm_registration`]) the way the loop asks, and telling it
/// of a loss ([`nm_registration_lost`]), with `reprobe` as the settle and the
/// re-probe ([`recheck`] in production). The production loop's wiring, split
/// out so a system test can run it over a committed NM backend of its own
/// with the re-probe left out, which needs the host's bus: every hop from the
/// loop's choice of [`nm_registrar::Ask`] to the registrar's attempt is then
/// the production one.
async fn follow_committed<W, S, Q, QF, P, PF>(
    ctx: &BackendCtx,
    rule: &W,
    items: &mut S,
    nm_owner: Q,
    reprobe: P,
) where
    W: crate::handshake::RuleWatch,
    S: futures_util::Stream<Item = SignalItem> + Unpin,
    Q: Fn() -> QF,
    QF: Future<Output = Result<Option<String>, hytte_bus::BusError>>,
    P: Fn(DaemonChange) -> PF,
    PF: Future<Output = bool>,
{
    follow_daemon_changes(
        rule,
        items,
        nm_owner,
        reprobe,
        |how| renew_nm_registration(ctx, how),
        || nm_registration_lost(ctx),
    )
    .await;
}

/// How often a Wi-Fi watch whose match rule the bus has lost asks on a timer
/// instead (#1710): the NM agent's renewal ([`follow_daemon_changes`]) and the
/// iwd watcher's agent ([`watcher`]'s event pump). `bluetooth`'s pairing
/// agent re-checks on the same numbers, for the same reasons:
///
/// - **10 s** is how long the agent goes unregistered after a reconnect the
///   bus refuses the rule on, at first. That is short next to someone joining
///   a network, and long next to a rule's own `AddMatch` (`hytte-bus` retries
///   a refused one from 250 ms), so on an ordinary reconnect the rule is back
///   before the first re-check is due, and none goes out.
/// - **Three** of them cover the first half-minute after the rule went.
/// - **A minute** after that bounds what a bus that never installs the rule
///   again costs: one call a minute, which its daemon or the bus answers at
///   once.
#[derive(Clone, Copy, Debug)]
struct RuleRecheck {
    /// The wait before each of the first [`Self::quick`] re-checks.
    first: Duration,
    /// How many re-checks wait [`Self::first`].
    quick: u32,
    /// The wait before every re-check after those.
    then: Duration,
}

impl RuleRecheck {
    /// The wait before the next re-check, when `done` have gone out since the
    /// rule went.
    fn after(self, done: u32) -> Duration {
        if done < self.quick {
            self.first
        } else {
            self.then
        }
    }
}

/// The re-check's numbers: see [`RuleRecheck`].
const RULE_RECHECK: RuleRecheck = RuleRecheck {
    first: Duration::from_secs(10),
    quick: 3,
    then: Duration::from_mins(1),
};

/// Who owns `NetworkManager`'s bus name now, asked of the bus itself
/// (`GetNameOwner`): `None` when nobody does. Starts nothing.
async fn nm_owner() -> Result<Option<String>, hytte_bus::BusError> {
    nm_owner_via(hytte_bus::call(BusKind::System, "org.freedesktop.DBus")).await
}

/// [`nm_owner`] over `bus`, a call builder addressed to the bus itself, so a
/// system test can point it at a throwaway broker.
async fn nm_owner_via(
    bus: hytte_bus::CallBuilder<()>,
) -> Result<Option<String>, hytte_bus::BusError> {
    nm_owner_of(
        bus.at_path("/org/freedesktop/DBus")
            .iface("org.freedesktop.DBus")
            .method("GetNameOwner")
            .args((crate::wifi_backend::NM_BUS_NAME.to_owned(),))
            .send::<String>()
            .await,
    )
}

/// Read the bus's answer to `GetNameOwner(org.freedesktop.NetworkManager)`:
/// the owner's unique name, `None` for the bus's no-owner answer, and every
/// other failure kept as one. The pure half of [`nm_owner_via`], pinned on
/// its own (#1742 review): a failed question, `hytte-bus`'s own timeout or a
/// transient error as a slow reconnect answers it, says nothing about NM,
/// and read as "no owner" it would make [`RuleOut::weigh`] see NM leave and
/// come back, which renews on a healthy NM.
fn nm_owner_of(
    reply: Result<String, hytte_bus::BusError>,
) -> Result<Option<String>, hytte_bus::BusError> {
    match reply {
        Ok(owner) => Ok(Some(owner)),
        Err(e) if e.is_no_owner() => Ok(None),
        Err(e) => Err(e),
    }
}

/// What [`follow_daemon_changes`] keeps while the match rule is out.
#[derive(Debug, Default)]
struct RuleOut {
    /// The rule went since it was in: the first re-check stands for the
    /// `Resubscribed` marker a rebuild that lands would have sent.
    hole_owed: bool,
    /// When the next re-check is due, once one has been timed.
    due: Option<tokio::time::Instant>,
    /// How many re-checks have gone out since the rule went
    /// ([`RuleRecheck::after`]).
    rechecks: u32,
    /// `NetworkManager`'s owner as the last answered re-check found it.
    nm_owner: NmOwnerSeen,
}

/// What [`RuleOut`] knows of `NetworkManager`'s owner.
#[derive(Debug, Default, PartialEq, Eq)]
enum NmOwnerSeen {
    /// No re-check has been answered yet.
    #[default]
    Unasked,
    /// The last answer: the owner's unique name, or `None` for no owner.
    Answered(Option<String>),
}

impl RuleOut {
    /// What one re-check's answer about `NetworkManager`'s owner means, if
    /// anything: the hole owed for the rule's going, or else a change of
    /// owner since the re-check before. The first answer is the baseline. A
    /// failed question changes nothing; the next re-check asks again.
    fn weigh(
        &mut self,
        answer: Result<Option<String>, hytte_bus::BusError>,
    ) -> Option<DaemonChange> {
        let hole = std::mem::take(&mut self.hole_owed).then_some(DaemonChange::Hole);
        let owner = match answer {
            Ok(owner) => owner,
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    "wifi: GetNameOwner(org.freedesktop.NetworkManager) failed on a re-check; \
                     asking again at the next"
                );
                return hole;
            }
        };
        let appeared = owner.is_some();
        let before = std::mem::replace(&mut self.nm_owner, NmOwnerSeen::Answered(owner.clone()));
        match before {
            NmOwnerSeen::Answered(before) if before != owner && hole.is_none() => {
                tracing::info!(
                    appeared,
                    "wifi: NetworkManager changed hands while the bus has no NameOwnerChanged \
                     rule for this shell; reacting as to its owner change"
                );
                Some(DaemonChange::Owner {
                    nm_appeared: appeared,
                })
            }
            _ => hole,
        }
    }
}

/// [`watch_for_daemon_changes`]' loop over `rule` (the subscription) and
/// `items` (its receiver), with the bus question, the re-probe and the
/// registrar's two hooks injected so a test can drive it under paused time.
/// `reprobe` is the settle and the re-probe one [`DaemonChange`] costs,
/// answering whether it committed a new backend; `ask` wakes the registrar,
/// which a change that [renews](DaemonChange::renews_nm_registration) does
/// unless the re-probe switched backend, and which every re-check does;
/// `lost` tells the registrar its registration may be gone
/// ([`nm_registrar::Wake::lost`]), which the rule's going does. Returns when
/// `items` ends.
///
/// # While the rule is out (#1710)
///
/// Every owner change reaches this loop through the subscription's match
/// rule, and the rule can be out: before it first lands, and from a reconnect
/// of the shell's own system connection until the bus installs it again on
/// the new one, which a bus past its match-rule quota, or a policy, may
/// refuse for good. Nothing arrives meanwhile: no owner change, and no
/// `Resubscribed` marker, since `hytte-bus` queues that only once a rebuild
/// lands. Until #1710 that cost the NM agent its registration for good: NM
/// keys it to this process's unique name, the reconnect brought a new one,
/// and only the marker renewed it.
///
/// So the loop waits for the rule to go beside its items
/// ([`RuleWatch::unsubscribed`](crate::handshake::RuleWatch::unsubscribed)),
/// and while it is out re-checks on a timer
/// ([`RULE_RECHECK`]: every 10 s three times, then every minute).
///
/// The rule's going is handled at the first pass that finds it out, whether
/// that wait saw it go or it went while the loop was handling a change (the
/// re-probe's settle alone is a second): the hole is owed, and the registrar
/// is told its registration may be gone (`lost`), since the reconnect that
/// costs the rule brings a unique name NM holds nothing for. Until it
/// registers again, the registrar reads NM's "already registered" as another
/// holder's (#1746 review, LOW-1; see `nm_registrar`).
///
/// While it is out:
///
/// - **Every re-check asks the registrar for a check**
///   ([`nm_registrar::Ask::Check`], #1743): one registration attempt, with
///   "already registered" never escalated, so it never withdraws a
///   registration NM holds. That is the question that matters for the agent,
///   and it
///   covers what the owner question below cannot see: a second reconnect of
///   the shell's own connection while the rule is still out (nothing in this
///   API reports this process's unique name changing), and an NM that
///   restarted before there was an answer to compare with.
/// - **The first re-check after the rule went is the hole** its marker would
///   have been ([`DaemonChange::Hole`]): the re-probe, and the check, which
///   registers the agent from the new unique name.
/// - **Every re-check asks the bus who owns `NetworkManager`'s name**
///   ([`nm_owner`]), which disturbs nothing, for #633's backend re-probe: an
///   owner that differs from the last answer is handled as the owner change
///   it is ([`DaemonChange::Owner`]), so an NM that appeared or left is
///   re-probed.
///
/// The re-checks never renew. A renewal NM did not need is not free:
/// `crate::wifi_nm::ensure_nm_agent_registered_via` withdraws the
/// registration NM holds and makes it again, and NM drops any `GetSecrets` in
/// flight with the agent it removed, so renewing on a re-check would cancel
/// a passphrase prompt the user is typing into.
///
/// # When the rule is back
///
/// A rule that comes back after a loss comes behind its marker, and the
/// marker is a hole like any other: the re-probe, and the registrar woken.
/// **How** it is woken depends on what came before it:
///
/// - **No re-check since the rule went**, an ordinary reconnect: a renewal,
///   as before #1743. NM may still hold the old name's registration for a
///   moment, and a renewal's retry ramp is what waits that out.
/// - **A re-check since the rule went**, an outage longer than 10 s: a check.
///   A re-check has already registered from the new name by then, so NM
///   holds it, and a renewal would withdraw it (#1742 review, LOW-2). If NM
///   holds another process's registration under our identifier instead, the
///   registrar is still checking on its ramp, and goes on until it can
///   register (#1746 review, LOW-1). The marker cannot be skipped instead,
///   since a second reconnect during the outage would have left nothing to
///   register the agent but it.
///
/// The rule landing for the first time comes with no marker. After re-checks
/// have run (the bus refused it at first) the landing stands for one: the
/// owner is asked once more, for a change made since the last one, and the
/// registrar is asked for a check.
///
/// Everything else wakes the registrar as on a healthy bus: an owner change
/// read off the stream asks for a renewal, and so does a `Lagged` with no
/// re-check before it.
///
/// It waits for the rule to go only while the rule reads as in, and for it
/// to come back only while it reads as out: both waits read the state, and
/// one armed on every pass would resolve at once on every pass for the whole
/// outage (the "In a loop" rule of
/// [`SignalSubscription::unsubscribed`](hytte_bus::SignalSubscription::unsubscribed)).
/// With the rule in, no timer is armed, no question is asked and no check is
/// sent.
async fn follow_daemon_changes<W, S, Q, QF, P, PF, A, AF, L, LF>(
    rule: &W,
    items: &mut S,
    nm_owner: Q,
    reprobe: P,
    ask: A,
    lost: L,
) where
    W: crate::handshake::RuleWatch,
    S: futures_util::Stream<Item = SignalItem> + Unpin,
    Q: Fn() -> QF,
    QF: Future<Output = Result<Option<String>, hytte_bus::BusError>>,
    P: Fn(DaemonChange) -> PF,
    PF: Future<Output = bool>,
    A: Fn(nm_registrar::Ask) -> AF,
    AF: Future<Output = ()>,
    L: Fn() -> LF,
    LF: Future<Output = ()>,
{
    use nm_registrar::Ask;

    // One change: its re-probe, then, if it may have cost the registration
    // and the backend stayed, the registrar woken `how`.
    let react = async |change: DaemonChange, how: Ask| {
        let switched = reprobe(change).await;
        if change.renews_nm_registration() && !switched {
            ask(how).await;
        }
    };
    // One re-check's reaction: the change its question found, or else just
    // the check every re-check sends.
    let rechecked = async |change: Option<DaemonChange>| match change {
        Some(change) => {
            // NM changed hands, so its registry is empty: what the registrar
            // knows of this shell's registration describes the old NM.
            if matches!(change, DaemonChange::Owner { .. }) {
                lost().await;
            }
            react(change, Ask::Check).await;
        }
        None => ask(Ask::Check).await,
    };

    let mut out = RuleOut::default();
    // Whether the rule has been in since the loop started: a landing after
    // that comes behind a marker, which is the hole.
    let mut ever_in = false;
    // How a hole read off the stream wakes the registrar: a renewal, unless a
    // re-check has run since the rule last went (see "When the rule is
    // back"). Kept outside `out`, which is reset as soon as the rule reads
    // as in, usually before its marker is read.
    let mut hole_asks = Ask::Renew;
    // Whether the rule read as in at the last pass, so the first pass that
    // finds it out handles its going: whether the wait below saw it go, or it
    // went while this loop was handling a change.
    let mut was_in = false;
    loop {
        let item = if rule.is_subscribed() {
            ever_in = true;
            was_in = true;
            out = RuleOut::default();
            tokio::select! {
                // The loss first, so an item still queued from before it is
                // taken with the rule out.
                biased;
                () = rule.unsubscribed() => continue,
                item = items.next() => item,
            }
        } else {
            if std::mem::take(&mut was_in) {
                tracing::debug!(
                    every = ?RULE_RECHECK.first,
                    "wifi: the bus has lost the NameOwnerChanged rule; re-checking \
                     NetworkManager and the NM agent on a timer until it is back"
                );
                out.hole_owed = true;
                hole_asks = Ask::Renew;
                // The reconnect that costs the rule brings a unique name NM
                // holds nothing for (#1746 review, LOW-1).
                lost().await;
            }
            let due = *out.due.get_or_insert_with(|| {
                tokio::time::Instant::now() + RULE_RECHECK.after(out.rechecks)
            });
            tokio::select! {
                biased;
                () = rule.subscribed() => {
                    if !ever_in && out.rechecks > 0 {
                        // The first landing, after re-checks: no marker
                        // comes, so it is the last re-check.
                        let change = if out.nm_owner == NmOwnerSeen::Unasked {
                            None
                        } else {
                            out.weigh(nm_owner().await)
                        };
                        rechecked(change).await;
                        hole_asks = Ask::Renew;
                    }
                    continue;
                }
                item = items.next() => item,
                () = tokio::time::sleep_until(due) => {
                    out.rechecks = out.rechecks.saturating_add(1);
                    out.due = None;
                    hole_asks = Ask::Check;
                    tracing::debug!(
                        rechecks = out.rechecks,
                        hole = out.hole_owed,
                        "wifi: the bus has not installed the NameOwnerChanged rule; re-checking \
                         NetworkManager and the NM agent's registration"
                    );
                    let change = out.weigh(nm_owner().await);
                    rechecked(change).await;
                    continue;
                }
            }
        };
        let Some(item) = item else { return };
        let Some(change) = DaemonChange::of(&item) else {
            continue;
        };
        let how = if change == DaemonChange::Hole {
            // The marker is the hole the first re-check would have stood
            // for.
            out.hole_owed = false;
            let how = hole_asks;
            if matches!(item, SignalItem::Resubscribed) {
                // The rule's return is handled; the next one starts afresh.
                hole_asks = Ask::Renew;
            }
            how
        } else {
            Ask::Renew
        };
        react(change, how).await;
    }
}

impl Service for WifiService {
    type Handles = WifiHandles;

    fn start(self, _rt: &tokio::runtime::Handle) -> Self::Handles {
        // Initialise the WAITERS map once so public API functions can reach it.
        let waiters_arc: WaitersMap = Arc::new(AsyncMutex::new(HashMap::new()));
        let _ = WAITERS.set(waiters_arc.clone());

        let ctx = BackendCtx {
            targets: WatchTargets {
                station: Mutable::new(None),
                networks: Mutable::new(Vec::new()),
                prompts: Mutable::new(None),
                adapter: Mutable::new(None),
                wired: Mutable::new(Vec::new()),
                vpn: Mutable::new(Vec::new()),
            },
            waiters: waiters_arc,
            ownership: Arc::new(OnceLock::new()),
            live: Arc::new(AsyncMutex::new(None)),
            published: Mutable::new(WifiBackend::None),
        };

        // One supervised task owns the whole decision: probe (retrying while
        // inconclusive), commit to exactly one backend, then keep watching in
        // case the answer changes. It runs off the GTK main thread, so
        // `start()` returns immediately and the shell never blocks on the bus.
        // Same shape as `networkd::NetworkdService::start`.
        //
        // Before #633 this task *returned* once it had committed, which is what
        // made a double-start impossible. It no longer returns, so that
        // guarantee moved into the `LiveSlot`: a restart after a panic
        // re-probes, finds the same backend already committed, and
        // `switch_needed` says no. Only a verdict that genuinely names a
        // different daemon starts anything.
        {
            let ctx = ctx.clone();
            spawn_supervised("wifi-backend", move || {
                let ctx = ctx.clone();
                async move {
                    // The start-up probe keeps #613's unbounded retry: until
                    // something is committed, giving up means no Wi-Fi at all.
                    if let Some(choice) = probe_until_conclusive(PROBE_RETRY).await {
                        apply(&ctx, choice).await;
                    }
                    // …and then stay up for the switching case, whether or not
                    // the start-up probe ever produced a verdict.
                    watch_for_daemon_changes(&ctx).await;
                }
            });
        }

        WifiHandles {
            station: ctx.targets.station,
            networks: ctx.targets.networks,
            prompts: ctx.targets.prompts,
            adapter: ctx.targets.adapter,
            wired: ctx.targets.wired,
            vpn: ctx.targets.vpn,
            _ownership: ctx.ownership,
            _live: ctx.live,
            backend: ctx.published,
        }
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Returns the Wi-Fi service to register with the hytte runtime.
#[must_use]
pub fn service() -> WifiService {
    WifiService
}

/// Signal that emits the current station state, or `None` when no adapter
/// is present or iwd is not running.
pub fn station() -> impl Signal<Item = Option<Station>> {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .station
            .signal_cloned()
    })
}

/// Signal emitting the current Adapter snapshot, or `None` when no adapter
/// is present.
pub fn adapter() -> impl Signal<Item = Option<Adapter>> {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .adapter
            .signal_cloned()
    })
}

/// Signal that emits the current list of visible networks (ordered by signal
/// strength as returned by `GetOrderedNetworks`).
pub fn networks() -> impl Signal<Item = Vec<WifiNetwork>> {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .networks
            .signal_cloned()
    })
}

/// Signal emitting the saved wired (ethernet) NM connection profiles, sorted by
/// name. Empty on the iwd / no backend (only `NetworkManager` manages ethernet).
pub fn wired_profiles() -> impl Signal<Item = Vec<WiredProfile>> {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .wired
            .signal_cloned()
    })
}

/// Signal emitting the saved VPN NM connection profiles, sorted by name. Empty
/// on the iwd / no backend (only `NetworkManager` manages VPN profiles).
///
/// Distinct from [`crate::vpn::tunnels`], which polls the live tunnel
/// interfaces — these are NM *connection profiles* the user can activate.
pub fn vpn_profiles() -> impl Signal<Item = Vec<VpnProfile>> {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .vpn
            .signal_cloned()
    })
}

/// Read the active [`WifiBackend`] from the registry.
///
/// A snapshot of the current value: the backend is committed by the probe task
/// (see [`probe_until_conclusive`]), so this reports [`WifiBackend::None`] until
/// the probe concludes — the same window in which the watcher has not yet
/// discovered a station and every command already no-ops.
fn get_backend() -> WifiBackend {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .backend
            .get_cloned()
    })
}

/// Fire-and-forget: trigger a Wi-Fi scan on the station.
pub fn scan() {
    match get_backend() {
        WifiBackend::Iwd(paths) => {
            runtime::handle().spawn(async move {
                let path = paths.station_path().await;
                if path.is_empty() {
                    tracing::debug!("wifi::scan: no station published");
                    return;
                }
                if let Err(e) = do_station_call(&path, "Scan").await {
                    tracing::warn!(error = %e, "wifi scan failed");
                }
            });
        }
        WifiBackend::NetworkManager(store) => {
            runtime::handle().spawn(async move {
                let path = store.read().await.clone();
                if path.is_empty() {
                    tracing::warn!("wifi::scan: NM device path not yet known");
                    return;
                }
                if let Err(e) = crate::wifi_nm::nm_scan(&path).await {
                    tracing::warn!(error = %e, "wifi scan (NM) failed");
                }
            });
        }
        WifiBackend::None => {
            tracing::warn!("wifi::scan: no backend available");
        }
    }
}

/// Whether the network at `network_path` in the current scan snapshot already
/// has stored credentials / a saved profile.
///
/// Read from the registry on the calling (GTK) thread — same as
/// [`get_backend`] — so the answer can be moved into the spawned task. Networks
/// that have dropped out of the snapshot report `false`.
fn network_is_known(network_path: &str) -> bool {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .networks
            .lock_ref()
            .iter()
            .any(|n| n.path == network_path && n.known)
    })
}

/// Fire-and-forget: connect to the network at `network_path`.
///
/// For the iwd backend, `network_path` is an iwd `Network` object path.
/// For the `NetworkManager` backend, `network_path` is an NM `AccessPoint` object path.
///
/// The `NetworkManager` backend needs to know whether a profile already exists
/// for the target: joining a *new* network takes NM's
/// `AddAndActivateConnection` (which creates one), not `ActivateConnection`
/// (which can only select one). That flag comes from the scan snapshot the user
/// clicked — see `crate::wifi_nm::nm_connect`.
pub fn connect_network(network_path: &str) {
    let path = network_path.to_string();
    match get_backend() {
        WifiBackend::Iwd(_) => {
            runtime::handle().spawn(async move {
                if let Err(e) = do_network_call(&path, "Connect").await {
                    tracing::warn!(error = %e, path, "wifi connect_network failed (may need agent)");
                    crate::notifications::post_local(
                        "Wi-Fi",
                        "Wi-Fi connection failed",
                        &e.to_string(),
                        crate::notifications::Urgency::Critical,
                    );
                }
            });
        }
        WifiBackend::NetworkManager(store) => {
            let known = network_is_known(network_path);
            runtime::handle().spawn(async move {
                let device_path = store.read().await.clone();
                if device_path.is_empty() {
                    tracing::warn!("wifi::connect_network: NM device path not yet known");
                    return;
                }
                if let Err(e) = crate::wifi_nm::nm_connect(&device_path, &path, known).await {
                    tracing::warn!(error = %e, path, "wifi connect_network (NM) failed");
                    crate::notifications::post_local(
                        "Wi-Fi",
                        "Wi-Fi connection failed",
                        &e.to_string(),
                        crate::notifications::Urgency::Critical,
                    );
                }
            });
        }
        WifiBackend::None => {
            tracing::warn!("wifi::connect_network: no backend available");
        }
    }
}

/// Fire-and-forget: disconnect from the current network.
pub fn disconnect() {
    match get_backend() {
        WifiBackend::Iwd(paths) => {
            runtime::handle().spawn(async move {
                let path = paths.station_path().await;
                if path.is_empty() {
                    tracing::debug!("wifi::disconnect: no station published");
                    return;
                }
                if let Err(e) = do_station_call(&path, "Disconnect").await {
                    tracing::warn!(error = %e, "wifi disconnect failed");
                    crate::notifications::post_local(
                        "Wi-Fi",
                        "Wi-Fi disconnect failed",
                        &e.to_string(),
                        crate::notifications::Urgency::Critical,
                    );
                }
            });
        }
        WifiBackend::NetworkManager(store) => {
            runtime::handle().spawn(async move {
                let path = store.read().await.clone();
                if path.is_empty() {
                    tracing::warn!("wifi::disconnect: NM device path not yet known");
                    return;
                }
                if let Err(e) = crate::wifi_nm::nm_disconnect(&path).await {
                    tracing::warn!(error = %e, "wifi disconnect (NM) failed");
                    crate::notifications::post_local(
                        "Wi-Fi",
                        "Wi-Fi disconnect failed",
                        &e.to_string(),
                        crate::notifications::Urgency::Critical,
                    );
                }
            });
        }
        WifiBackend::None => {
            tracing::warn!("wifi::disconnect: no backend available");
        }
    }
}

/// Fire-and-forget: set the radio powered state.
///
/// For iwd, sets `Powered` on the `Adapter` object.
/// For `NetworkManager`, sets `WirelessEnabled` on the manager.
pub fn set_powered(on: bool) {
    match get_backend() {
        WifiBackend::Iwd(paths) => {
            runtime::handle().spawn(async move {
                let path = paths.adapter_path().await;
                if path.is_empty() {
                    tracing::debug!("wifi::set_powered: no adapter published");
                    return;
                }
                if let Err(e) = do_set_powered(&path, on).await {
                    tracing::warn!(error = %e, on, "wifi set_powered failed");
                }
            });
        }
        WifiBackend::NetworkManager(_) => {
            runtime::handle().spawn(async move {
                if let Err(e) = crate::wifi_nm::nm_set_powered(on).await {
                    tracing::warn!(error = %e, on, "wifi set_powered (NM) failed");
                }
            });
        }
        WifiBackend::None => {
            tracing::warn!("wifi::set_powered: no backend available");
        }
    }
}

/// Fire-and-forget: forget the network with the given path.
///
/// For iwd, calls `Forget` on the `KnownNetwork` object at `known_network_path`.
/// For `NetworkManager`, calls `Settings.Connection.Delete` on the saved
/// connection profile at `known_network_path` (the path the watcher records in
/// [`WifiNetwork::known_network_path`] from the saved-connection enumeration).
pub fn forget(known_network_path: &str) {
    let path = known_network_path.to_string();
    match get_backend() {
        WifiBackend::Iwd(_) => {
            runtime::handle().spawn(async move {
                if let Err(e) = do_known_network_call(&path, "Forget").await {
                    tracing::warn!(error = %e, path, "wifi forget failed");
                }
            });
        }
        WifiBackend::NetworkManager(_) => {
            runtime::handle().spawn(async move {
                if path.is_empty() {
                    tracing::warn!("wifi::forget: NM connection path is empty");
                    return;
                }
                if let Err(e) = crate::wifi_nm::nm_forget(&path).await {
                    tracing::warn!(error = %e, path, "wifi forget (NM) failed");
                }
            });
        }
        WifiBackend::None => {
            tracing::warn!("wifi::forget: no backend available");
        }
    }
}

/// Fire-and-forget: activate the saved wired (ethernet) profile at
/// `connection_path` on `device_path` (NM `ActivateConnection`).
///
/// NM-only: wired profiles are surfaced solely by the `NetworkManager` backend,
/// so this is a no-op on iwd / no backend (there are never any wired profiles to
/// act on there).
pub fn wired_activate(connection_path: &str, device_path: &str) {
    let conn = connection_path.to_string();
    let dev = device_path.to_string();
    let WifiBackend::NetworkManager(_) = get_backend() else {
        tracing::warn!("wifi::wired_activate: NM backend not active");
        return;
    };
    if conn.is_empty() || dev.is_empty() {
        tracing::warn!("wifi::wired_activate: empty connection or device path");
        return;
    }
    runtime::handle().spawn(async move {
        if let Err(e) = crate::wifi_nm::nm_activate_connection(&conn, &dev).await {
            tracing::warn!(error = %e, conn, dev, "wired activate (NM) failed");
        }
    });
}

/// Fire-and-forget: deactivate the wired connection on `device_path`
/// (NM `Device.Disconnect`). NM-only (see [`wired_activate`]).
pub fn wired_deactivate(device_path: &str) {
    let dev = device_path.to_string();
    let WifiBackend::NetworkManager(_) = get_backend() else {
        tracing::warn!("wifi::wired_deactivate: NM backend not active");
        return;
    };
    if dev.is_empty() {
        tracing::warn!("wifi::wired_deactivate: empty device path");
        return;
    }
    runtime::handle().spawn(async move {
        if let Err(e) = crate::wifi_nm::nm_disconnect(&dev).await {
            tracing::warn!(error = %e, dev, "wired deactivate (NM) failed");
        }
    });
}

/// Fire-and-forget: forget (delete) the saved wired profile at
/// `connection_path` (NM `Settings.Connection.Delete`). NM-only (see
/// [`wired_activate`]).
pub fn wired_forget(connection_path: &str) {
    let conn = connection_path.to_string();
    let WifiBackend::NetworkManager(_) = get_backend() else {
        tracing::warn!("wifi::wired_forget: NM backend not active");
        return;
    };
    if conn.is_empty() {
        tracing::warn!("wifi::wired_forget: empty connection path");
        return;
    }
    runtime::handle().spawn(async move {
        if let Err(e) = crate::wifi_nm::nm_forget(&conn).await {
            tracing::warn!(error = %e, conn, "wired forget (NM) failed");
        }
    });
}

/// Fire-and-forget: activate the saved VPN profile at `connection_path`
/// (NM `ActivateConnection` with `"/"` for device + specific-object — a VPN
/// rides the primary connection, see `crate::wifi_nm::nm_activate_vpn`).
///
/// NM-only: VPN profiles are surfaced solely by the `NetworkManager` backend, so
/// this is a no-op on iwd / no backend. If the profile needs credentials NM
/// doesn't hold, our secret agent surfaces an interactive prompt.
pub fn vpn_activate(connection_path: &str) {
    let conn = connection_path.to_string();
    let WifiBackend::NetworkManager(_) = get_backend() else {
        tracing::warn!("wifi::vpn_activate: NM backend not active");
        return;
    };
    if conn.is_empty() {
        tracing::warn!("wifi::vpn_activate: empty connection path");
        return;
    }
    runtime::handle().spawn(async move {
        if let Err(e) = crate::wifi_nm::nm_activate_vpn(&conn).await {
            tracing::warn!(error = %e, conn, "vpn activate (NM) failed");
            crate::notifications::post_local(
                "VPN",
                "VPN connection failed",
                &e.to_string(),
                crate::notifications::Urgency::Critical,
            );
        }
    });
}

/// Fire-and-forget: deactivate the active VPN connection at
/// `active_connection_path` (NM `Manager.DeactivateConnection` — **not**
/// `Device.Disconnect`, which is wrong for a device-less VPN).
///
/// `active_connection_path` is the *active-connection* object path captured in
/// [`VpnProfile::active_connection_path`] while the profile is up. NM-only (see
/// [`vpn_activate`]).
pub fn vpn_deactivate(active_connection_path: &str) {
    let active = active_connection_path.to_string();
    let WifiBackend::NetworkManager(_) = get_backend() else {
        tracing::warn!("wifi::vpn_deactivate: NM backend not active");
        return;
    };
    if active.is_empty() {
        tracing::warn!("wifi::vpn_deactivate: empty active-connection path");
        return;
    }
    runtime::handle().spawn(async move {
        if let Err(e) = crate::wifi_nm::nm_deactivate_connection(&active).await {
            tracing::warn!(error = %e, active, "vpn deactivate (NM) failed");
            crate::notifications::post_local(
                "VPN",
                "VPN disconnect failed",
                &e.to_string(),
                crate::notifications::Urgency::Critical,
            );
        }
    });
}

/// Signal emitting `Some(PromptRequest)` when iwd needs a passphrase, `None`
/// otherwise.  Only one prompt can be active at a time — v0.6.1 serialises.
pub fn active_prompt() -> impl Signal<Item = Option<PromptRequest>> {
    registry::with(|r| {
        r.get::<WifiHandles>()
            .expect("wifi::service() not registered")
            .prompts
            .signal_cloned()
    })
}

/// Submit the secret(s) for the prompt with `id`.
///
/// `secrets` carries **one value per [`PromptRequest::secret_keys`] entry, in
/// the same order**. A Wi-Fi passphrase is a one-element slice; a VPN round
/// that asked for several secrets returns all of them here, so the agent can
/// answer `NetworkManager`'s whole `GetSecrets` request in a single reply
/// instead of leaving the rest unfilled for NM to re-ask or fail on.
///
/// Resolving the waiter *removes* it, so a second submit for the same `id` is
/// a silent no-op — the overlay's in-flight latch is the first line of defence
/// against a double submit, this is the second.
pub fn submit_prompt(id: u64, secrets: &[String]) {
    let secrets = secrets.to_vec();
    let Some(arc) = waiters() else { return };
    let arc = arc.clone();
    runtime::handle().spawn(async move {
        let mut map = arc.lock().await;
        if let Some(tx) = map.remove(&id) {
            let _ = tx.send(Ok(secrets));
        }
    });
}

/// Dismiss the prompt with `id` without submitting (signals `Error.Canceled`).
pub fn cancel_prompt(id: u64) {
    let Some(arc) = waiters() else { return };
    let arc = arc.clone();
    runtime::handle().spawn(async move {
        let mut map = arc.lock().await;
        if let Some(tx) = map.remove(&id) {
            let _ = tx.send(Err("cancelled".into()));
        }
    });
}

// ── Command helpers ───────────────────────────────────────────────────────────

async fn do_station_call(path: &str, method: &str) -> Result<(), hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, "net.connman.iwd")
        .at_path(path.to_string())
        .iface("net.connman.iwd.Station")
        .method(method)
        .args(())
        .send::<()>()
        .await
}

async fn do_network_call(path: &str, method: &str) -> Result<(), hytte_bus::BusError> {
    let call = hytte_bus::call(BusKind::System, "net.connman.iwd")
        .at_path(path.to_string())
        .iface("net.connman.iwd.Network")
        .method(method);
    let call = match client::network_call_deadline(method) {
        Some(deadline) => call.timeout(deadline),
        None => call,
    };
    call.args(()).send::<()>().await
}

async fn do_set_powered(adapter_path: &str, on: bool) -> Result<(), hytte_bus::BusError> {
    let value =
        zbus::Variant::from(on)
            .try_to_owned()
            .map_err(|e| hytte_bus::BusError::Permanent {
                reason: e.to_string(),
                dbus_name: None,
            })?;
    hytte_bus::call(BusKind::System, "net.connman.iwd")
        .at_path(adapter_path.to_string())
        .iface("org.freedesktop.DBus.Properties")
        .method("Set")
        .args((parse::IWD_ADAPTER_IFACE, "Powered", value))
        .send::<()>()
        .await
}

async fn do_known_network_call(path: &str, method: &str) -> Result<(), hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, "net.connman.iwd")
        .at_path(path.to_string())
        .iface("net.connman.iwd.KnownNetwork")
        .method(method)
        .args(())
        .send::<()>()
        .await
}

#[cfg(test)]
mod tests {
    use super::{BackendChoice, BackendKind, Duration, retry, switch_needed};
    use crate::wifi_backend::ProbeError;

    // Since #646 the retry *mechanism* — the doubling schedule, the attempt
    // budget, the give-up boundary — is tested once, in `crate::retry`, over the
    // shared type; so are the shipped constants' delay invariants (#665), over
    // *every* shipped policy rather than this one. What is asserted here is the
    // part that is specific to this probe: which outcomes count as an answer.

    /// Test policy: a small, explicit budget so the give-up boundary is easy to
    /// name. Deliberately not [`super::PROBE_RETRY`] — these tests assert the
    /// *decision*, not the shipped numbers, so tuning the policy does not
    /// redden them.
    fn bounded() -> retry::Policy {
        retry::Policy {
            max_attempts: Some(3),
            initial: Duration::from_millis(10),
            max_backoff: Duration::from_millis(40),
        }
    }

    /// The "I could not ask" outcome: both bus queries failed.
    fn inconclusive() -> Result<BackendChoice, ProbeError> {
        Err(ProbeError::Both {
            list_names: "bus not reachable".to_string(),
            list_activatable_names: "bus not reachable".to_string(),
        })
    }

    // ── A conclusive probe commits, on whatever attempt produced it ───────────

    #[test]
    fn ok_commits_on_the_first_attempt() {
        assert_eq!(
            bounded().step(&Ok::<_, ProbeError>(BackendChoice::NetworkManager), 1),
            retry::Step::Proceed
        );
        assert_eq!(
            bounded().step(&Ok::<_, ProbeError>(BackendChoice::Iwd), 1),
            retry::Step::Proceed
        );
    }

    /// `BackendChoice::None` is a *positive* finding — the bus replied and
    /// neither daemon is present. Retrying "nobody is there" would be a bug of
    /// its own (an endless poll on a host that simply has no Wi-Fi daemon), so
    /// it must commit exactly like the other two verdicts.
    #[test]
    fn ok_none_commits_and_does_not_retry() {
        assert_eq!(
            bounded().step(&Ok::<_, ProbeError>(BackendChoice::None), 1),
            retry::Step::Proceed
        );
    }

    /// The #613 regression itself: an inconclusive probe must never commit to
    /// "no backend". That collapse is what latched Wi-Fi off for a whole
    /// session and made a shell restart the only cure (#607).
    ///
    /// Since #646 the type system carries half of this: `retry::Step::Proceed`
    /// has no payload, so `probe_until_conclusive` can only ever return a
    /// `BackendChoice` it read out of an `Ok` — there is no longer a code path
    /// that could manufacture `None` from a `ProbeError`. What is left to assert
    /// is that an inconclusive probe does not reach that arm at all.
    #[test]
    fn inconclusive_probe_never_commits_to_no_backend() {
        let policy = bounded();
        for attempt in 1..=12_u32 {
            let step = policy.step(&inconclusive(), attempt);
            assert_ne!(
                step,
                retry::Step::Proceed,
                "attempt {attempt}: an inconclusive probe was treated as an answer"
            );
            assert!(
                matches!(step, retry::Step::Retry { .. } | retry::Step::GiveUp),
                "attempt {attempt}: expected retry-or-give-up, got {step:?}"
            );
        }
    }

    // ── Policy shape ─────────────────────────────────────────────────────────

    /// The policy this service actually ships must be the unbounded one: a
    /// bounded give-up would re-create #607 (Wi-Fi gone, restart the only cure)
    /// whenever the bus takes longer than the bound. A bounded policy stays
    /// expressible, and `crate::retry`'s tests keep its give-up path covered.
    ///
    /// The delays are asserted in `crate::retry` over every shipped policy —
    /// deliberately not here, and deliberately never against
    /// `PROBE_RETRY.backoff(attempt)`, which is the expression `step` computes
    /// internally and therefore pins nothing (#665).
    #[test]
    fn the_shipped_policy_never_goes_inert() {
        assert_eq!(
            super::PROBE_RETRY.max_attempts,
            None,
            "the shipped probe policy must never give up; see PROBE_RETRY's docs and #613"
        );
        for attempt in [1_u32, 3, 100, u32::MAX] {
            assert!(
                matches!(
                    super::PROBE_RETRY.step(&inconclusive(), attempt),
                    retry::Step::Retry { .. }
                ),
                "attempt {attempt}: an inconclusive probe ended the task instead of retrying"
            );
        }
    }

    // ── Switching backend at runtime (#633) ──────────────────────────────────
    //
    // `switch_needed` is the whole of the switch *decision*; everything around
    // it is teardown and start-up mechanics that need a live system bus. So it
    // is the piece worth pinning hermetically, and the table below is the
    // policy in full.

    /// Nothing is committed only at start-up, and then every verdict commits —
    /// including `None` on a host that genuinely has no Wi-Fi daemon, which is
    /// what puts the service into its documented inert state rather than
    /// leaving it undecided.
    #[test]
    fn the_first_verdict_always_commits() {
        for probed in [
            BackendKind::Iwd,
            BackendKind::NetworkManager,
            BackendKind::None,
        ] {
            assert!(
                switch_needed(None, probed),
                "{probed:?}: the start-up path must commit whatever the probe concluded"
            );
        }
    }

    /// Re-probing the same answer must be a no-op. `NameOwnerChanged` fires for
    /// plenty of reasons that leave the verdict unchanged, and each one reaches
    /// this decision.
    #[test]
    fn an_unchanged_verdict_does_not_switch() {
        for kind in [
            BackendKind::Iwd,
            BackendKind::NetworkManager,
            BackendKind::None,
        ] {
            assert!(
                !switch_needed(Some(kind), kind),
                "{kind:?}: re-committing the backend already running would restart it for nothing"
            );
        }
    }

    /// The feature itself: a daemon appearing where there was none, and a host
    /// moving from one daemon to the other, both switch.
    #[test]
    fn a_different_daemon_switches() {
        assert!(switch_needed(Some(BackendKind::None), BackendKind::Iwd));
        assert!(switch_needed(
            Some(BackendKind::None),
            BackendKind::NetworkManager
        ));
        assert!(switch_needed(
            Some(BackendKind::Iwd),
            BackendKind::NetworkManager
        ));
        assert!(switch_needed(
            Some(BackendKind::NetworkManager),
            BackendKind::Iwd
        ));
    }

    /// The rule that keeps a daemon *restart* from looking like a backend
    /// change. `systemctl restart NetworkManager` momentarily owns no bus name,
    /// so a probe landing in that window concludes `None` — conclusively and
    /// correctly, which is exactly why the verdict cannot be trusted as a
    /// teardown trigger. Both watchers already reconnect on their own, so
    /// switching here would guarantee the blip it was meant to avoid.
    #[test]
    fn a_vanished_daemon_does_not_tear_down_the_running_backend() {
        assert!(!switch_needed(Some(BackendKind::Iwd), BackendKind::None));
        assert!(!switch_needed(
            Some(BackendKind::NetworkManager),
            BackendKind::None
        ));
    }

    /// The verdict and the committed backend are compared through
    /// [`BackendKind`], so the mapping from a probe result must be exact — a
    /// wrong arm here would read as "unchanged" and silently disable switching.
    #[test]
    fn every_probe_verdict_maps_to_its_own_kind() {
        assert_eq!(BackendKind::from(BackendChoice::Iwd), BackendKind::Iwd);
        assert_eq!(
            BackendKind::from(BackendChoice::NetworkManager),
            BackendKind::NetworkManager
        );
        assert_eq!(BackendKind::from(BackendChoice::None), BackendKind::None);
    }

    // ── Keeping the NM secret agent registered ───────────────────────────────
    //
    // `DaemonChange` is the whole of the "should the agent register again"
    // decision; the registrar it wakes is tested in `nm_registrar`, and the
    // two together over a real bus in `nm_agent`'s system tests.

    use super::DaemonChange;
    use crate::wifi_backend::{IWD_BUS_NAME, NM_BUS_NAME};
    use hytte_bus::{SignalEvent, SignalItem};

    /// A `NameOwnerChanged` item as the subscription delivers it, built as a
    /// real D-Bus message so the decode in `DaemonChange::of` is exercised too.
    fn owner_changed(name: &str, old_owner: &str, new_owner: &str) -> SignalItem {
        let body = zbus::Message::signal(
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
        )
        .build(&(name, old_owner, new_owner))
        .expect("a valid NameOwnerChanged body");
        SignalItem::Event(SignalEvent {
            body,
            sender: Some("org.freedesktop.DBus".to_string()),
            timestamp: std::time::SystemTime::now(),
        })
    }

    /// The bug itself: `systemctl restart NetworkManager` is NM's name lost and
    /// then re-acquired, and the re-acquire must renew the registration —
    /// NM's `AgentManager` comes back empty. Before the fix nothing did, and
    /// the agent stayed deaf until the shell restarted.
    #[test]
    fn nm_gaining_an_owner_renews_the_registration() {
        let change = DaemonChange::of(&owner_changed(NM_BUS_NAME, "", ":1.77"))
            .expect("NM's name is one of the two daemons");
        assert_eq!(change, DaemonChange::Owner { nm_appeared: true });
        assert!(change.renews_nm_registration());
    }

    /// NM losing its name re-probes (the #633 rule) but does not renew: there
    /// is no NM to register with until the next one appears, and that is its
    /// own event. Renewing here would be a call to a name nobody owns.
    #[test]
    fn nm_losing_its_owner_does_not_renew() {
        let change = DaemonChange::of(&owner_changed(NM_BUS_NAME, ":1.5", ""))
            .expect("NM's name is one of the two daemons");
        assert_eq!(change, DaemonChange::Owner { nm_appeared: false });
        assert!(!change.renews_nm_registration());
    }

    /// iwd changing hands is a backend question only; NM never hears of it.
    #[test]
    fn iwd_changing_hands_re_probes_but_does_not_renew() {
        for (old, new) in [("", ":1.9"), (":1.9", "")] {
            let change = DaemonChange::of(&owner_changed(IWD_BUS_NAME, old, new))
                .expect("iwd's name is one of the two daemons");
            assert!(!change.renews_nm_registration(), "iwd {old:?} → {new:?}");
        }
    }

    /// Everything else on the system bus is filtered out before either
    /// question is asked — including this process's own unique names coming
    /// and going, which is not how a reconnect is detected (see the next test).
    #[test]
    fn other_names_are_not_a_daemon_change() {
        assert_eq!(
            DaemonChange::of(&owner_changed("org.freedesktop.UPower", "", ":1.3")),
            None
        );
        assert_eq!(DaemonChange::of(&owner_changed(":1.42", ":1.42", "")), None);
    }

    /// The bus-reconnect half: a reconnect of the pooled system connection
    /// reaches this stream as `Resubscribed`, and it gives this process a new
    /// unique name NM has never seen, so it must renew. A `Lagged` hole might
    /// have swallowed either that or an NM restart, so it renews too.
    #[test]
    fn a_hole_in_the_stream_renews_the_registration() {
        for item in [SignalItem::Resubscribed, SignalItem::Lagged { skipped: 3 }] {
            let change = DaemonChange::of(&item).expect("a hole is always a change");
            assert_eq!(change, DaemonChange::Hole);
            assert!(change.renews_nm_registration(), "{item:?}");
        }
    }

    /// A body that is not `(sss)` is ignored rather than misread.
    #[test]
    fn an_undecodable_body_is_not_a_daemon_change() {
        let body = zbus::Message::signal(
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
        )
        .build(&(7_u32,))
        .expect("a valid body");
        let item = SignalItem::Event(SignalEvent {
            body,
            sender: None,
            timestamp: std::time::SystemTime::now(),
        });
        assert_eq!(DaemonChange::of(&item), None);
    }

    // ── The NameOwnerChanged rule going (#1710) ──────────────────────────────
    //
    // `follow_daemon_changes` under paused time, over a subscription double
    // whose rule the test installs and takes away, a fed item stream, and a
    // scripted `GetNameOwner(NetworkManager)`. `rule_lost_real_bus` runs the
    // same loop against a broker's match-rule quota.

    use super::follow_daemon_changes;
    use super::nm_registrar::Ask;
    use crate::handshake::{Handshake, RuleWatch};
    use futures_util::StreamExt as _;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// How many waits for the rule to go [`Rule`] lets the loop arm before
    /// it fails the test: one per pass with the rule in, a handful here.
    /// The limit is what can see a busy loop at all, as `watcher`'s
    /// `rule_lost_tests` say of their own.
    const ARM_LIMIT: u32 = 100;

    /// The subscription: its rule in while the test holds the gate open
    /// (`true`), counting the waits for it to go that the loop arms. A test
    /// keeps the sender alive while the loop runs.
    struct Rule {
        installed: tokio::sync::watch::Receiver<bool>,
        armed: Cell<u32>,
    }

    impl Handshake for Rule {
        fn subscribed(&self) -> impl Future<Output = ()> {
            let mut installed = self.installed.clone();
            async move {
                installed
                    .wait_for(|installed| *installed)
                    .await
                    .expect("the test keeps the rule's sender alive");
            }
        }
    }

    impl RuleWatch for Rule {
        fn unsubscribed(&self) -> impl Future<Output = ()> {
            let armed = self.armed.get() + 1;
            assert!(
                armed <= ARM_LIMIT,
                "the wait for the rule to go was armed {armed} times: a busy loop"
            );
            self.armed.set(armed);
            let mut installed = self.installed.clone();
            async move {
                installed
                    .wait_for(|installed| !*installed)
                    .await
                    .expect("the test keeps the rule's sender alive");
            }
        }

        fn is_subscribed(&self) -> bool {
            *self.installed.borrow()
        }
    }

    /// One step of a script: at `at` seconds from the start, the rule goes
    /// in or out, or an item arrives.
    enum Step {
        Rule(u64, bool),
        Item(u64, SignalItem),
    }

    /// What [`follow`] saw, each instant in whole seconds from its start.
    #[derive(Debug, Default)]
    struct Seen {
        /// Each change the loop handled (re-probed).
        handled: Vec<(u64, DaemonChange)>,
        /// Each `GetNameOwner(NetworkManager)` it asked.
        asked: Vec<u64>,
        /// Each time it woke the registrar, and how (#1743).
        woke: Vec<(u64, Ask)>,
        /// Each time it told the registrar its registration may be gone
        /// (#1746 review, LOW-1).
        lost: Vec<u64>,
    }

    /// One scripted answer of the bus's to `GetNameOwner(NetworkManager)`,
    /// as the bus gives it: [`follow`] reads it through the production
    /// [`super::nm_owner_of`], as [`super::nm_owner_via`] does.
    #[derive(Clone, Copy, Debug)]
    enum Reply {
        /// NM's unique name.
        Owner(&'static str),
        /// The bus's `NameHasNoOwner`: NM is not running.
        NoOwner,
        /// `hytte-bus`'s own deadline: a reconnect slower than the call's
        /// deadline answers this.
        TimedOut,
        /// The connection gone under the call.
        Transient,
    }

    impl Reply {
        fn reply(self) -> Result<String, hytte_bus::BusError> {
            match self {
                Self::Owner(owner) => Ok(owner.to_owned()),
                Self::NoOwner => Err(refused("org.freedesktop.DBus.Error.NameHasNoOwner")),
                Self::TimedOut => Err(timed_out()),
                Self::Transient => Err(transient()),
            }
        }
    }

    /// An error answer named `name`, as `hytte-bus` hands one over.
    fn refused(name: &str) -> hytte_bus::BusError {
        hytte_bus::BusError::Permanent {
            reason: name.rsplit('.').next().unwrap_or(name).to_owned(),
            dbus_name: Some(name.to_owned()),
        }
    }

    /// `hytte-bus`'s own deadline running out: what a call answers when the
    /// pool could not get it a connection in time.
    fn timed_out() -> hytte_bus::BusError {
        hytte_bus::BusError::Timeout {
            reason: "call timeout".to_owned(),
        }
    }

    /// The connection gone under a call.
    fn transient() -> hytte_bus::BusError {
        hytte_bus::BusError::Transient {
            source: zbus::Error::FDO(Box::new(zbus::fdo::Error::Disconnected(
                "bus mid-reconnect".to_owned(),
            ))),
        }
    }

    /// Run [`follow_daemon_changes`] for `budget` seconds of paused time,
    /// with the rule in at the start if `rule_in`, `script` played beside it
    /// and `GetNameOwner(NetworkManager)` answered from `owners` in order
    /// (then the last answer again; no owner when none is scripted). No
    /// re-probe switches backend. Returns what it saw and how many waits for
    /// the rule to go it armed.
    async fn follow(
        rule_in: bool,
        script: Vec<Step>,
        owners: Vec<Reply>,
        budget: u64,
    ) -> (Seen, u32) {
        follow_switching(rule_in, script, owners, budget, |_| false).await
    }

    /// [`follow`], with the re-probe of a change at second `at` reporting a
    /// new backend committed when `switched(at)`.
    async fn follow_switching(
        rule_in: bool,
        script: Vec<Step>,
        owners: Vec<Reply>,
        budget: u64,
        switched: impl Fn(u64) -> bool,
    ) -> (Seen, u32) {
        follow_with(rule_in, script, owners, budget, switched, Duration::ZERO).await
    }

    /// [`follow_switching`], with each re-probe taking `takes`, as the
    /// production one's settle and probe do. A change is recorded as handled
    /// when its re-probe starts.
    async fn follow_with(
        rule_in: bool,
        script: Vec<Step>,
        owners: Vec<Reply>,
        budget: u64,
        switched: impl Fn(u64) -> bool,
        takes: Duration,
    ) -> (Seen, u32) {
        let started = tokio::time::Instant::now();
        let at = || started.elapsed().as_secs();
        let (rule_tx, rule_rx) = tokio::sync::watch::channel(rule_in);
        let rule = Rule {
            installed: rule_rx,
            armed: Cell::new(0),
        };
        let (item_tx, item_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut items = futures_util::stream::unfold(item_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        })
        .boxed_local();
        let owners = RefCell::new(VecDeque::from(owners));
        let last = RefCell::new(Reply::NoOwner);
        let seen = RefCell::new(Seen::default());
        let following = follow_daemon_changes(
            &rule,
            &mut items,
            || {
                seen.borrow_mut().asked.push(at());
                let answer = owners
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| *last.borrow());
                *last.borrow_mut() = answer;
                let read = super::nm_owner_of(answer.reply());
                async move { read }
            },
            |change| {
                seen.borrow_mut().handled.push((at(), change));
                let committed = switched(at());
                async move {
                    if !takes.is_zero() {
                        tokio::time::sleep(takes).await;
                    }
                    committed
                }
            },
            |how| {
                seen.borrow_mut().woke.push((at(), how));
                async {}
            },
            || {
                seen.borrow_mut().lost.push(at());
                async {}
            },
        );
        let play = async {
            for step in script {
                let when = match &step {
                    Step::Rule(when, _) | Step::Item(when, _) => *when,
                };
                tokio::time::sleep_until(started + Duration::from_secs(when)).await;
                match step {
                    Step::Rule(_, installed) => {
                        rule_tx.send_replace(installed);
                    }
                    Step::Item(_, item) => item_tx.send(item).expect("the loop reads its items"),
                }
            }
            std::future::pending::<()>().await;
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(budget),
            futures_util::future::join(following, play),
        )
        .await;
        (seen.into_inner(), rule.armed.get())
    }

    const NM_OWNED: DaemonChange = DaemonChange::Owner { nm_appeared: true };
    const NM_LOST: DaemonChange = DaemonChange::Owner { nm_appeared: false };

    /// **A healthy bus is unchanged.** With the rule in for an hour, an
    /// owner change is handled as it comes and renews, as before #1743, and
    /// nothing is asked or checked on a timer.
    ///
    /// **Falsification:** re-check with the rule in too (the timer armed in
    /// both branches) and questions are asked; ask an owner change for a
    /// check and the wake reads so.
    #[tokio::test(start_paused = true)]
    async fn with_the_rule_in_nothing_is_asked() {
        let (seen, armed) = follow(
            true,
            vec![Step::Item(5, owner_changed(NM_BUS_NAME, "", ":1.9"))],
            Vec::new(),
            3600,
        )
        .await;
        assert_eq!(seen.handled, [(5, NM_OWNED)]);
        assert_eq!(seen.woke, [(5, Ask::Renew)]);
        assert!(seen.asked.is_empty(), "{:?}", seen.asked);
        assert!(seen.lost.is_empty(), "{:?}", seen.lost);
        assert_eq!(armed, 2, "one wait per pass with the rule in");
    }

    /// **The #1710 case, with #1743's check.** The rule goes with a
    /// reconnect and the bus never installs it again. Every re-check, 10 s
    /// apart three times and then a minute, asks the registrar for a check,
    /// never a renewal: a renewal NM did not need withdraws the registration
    /// and drops the `GetSecrets` it has in flight, while a check NM already
    /// holds is refused harmlessly. The first is also the hole the marker
    /// would have been, which re-probes. Every re-check asks who owns
    /// `NetworkManager`'s name too, and with the same answer that is all.
    /// The wait for the rule to go is not armed while it is out.
    ///
    /// **Falsification:** drop the loss arm and nothing is handled, asked or
    /// checked; renew at a re-check (the escalating path) and the wakes say
    /// so; check only at the hole and the later wakes are missing; arm the
    /// wait for the rule to go whatever the state and the arm limit fails;
    /// time every re-check 10 s apart and the 95 s one comes at 45 s.
    #[tokio::test(start_paused = true)]
    async fn a_rule_lost_for_good_checks_at_every_recheck_and_never_renews() {
        let (seen, armed) = follow(
            true,
            vec![Step::Rule(5, false)],
            vec![Reply::Owner(":1.5")],
            600,
        )
        .await;
        assert_eq!(seen.handled, [(15, DaemonChange::Hole)]);
        let mut asked = vec![15, 25, 35];
        asked.extend((1..=9).map(|n| 35 + 60 * n));
        assert_eq!(seen.asked, asked);
        let checks: Vec<_> = asked.iter().map(|&at| (at, Ask::Check)).collect();
        assert_eq!(seen.woke, checks);
        assert_eq!(seen.lost, [5], "the registrar is told once, at the loss");
        assert_eq!(armed, 1);
    }

    /// An NM that stops and starts again while the rule is out is seen by
    /// the re-checks' question and handled as the owner changes the rule
    /// would have carried: the re-probe each time, and once a new NM owns
    /// the name, the check that registers with it. The re-check that finds
    /// NM gone wakes nothing, as the owner change it stands for would not.
    ///
    /// **Falsification:** compare each answer with the first rather than the
    /// last and the new NM is handled again at 155 s; handle the first
    /// answer as a change and the record gains one at 15 s.
    #[tokio::test(start_paused = true)]
    async fn an_nm_restart_while_the_rule_is_out_is_handled() {
        let (seen, _) = follow(
            true,
            vec![Step::Rule(5, false)],
            vec![
                Reply::Owner(":1.5"),
                Reply::Owner(":1.5"),
                Reply::NoOwner,
                Reply::Owner(":1.9"),
            ],
            160,
        )
        .await;
        assert_eq!(seen.asked, [15, 25, 35, 95, 155]);
        assert_eq!(
            seen.handled,
            [(15, DaemonChange::Hole), (35, NM_LOST), (95, NM_OWNED)]
        );
        assert_eq!(
            seen.woke,
            [
                (15, Ask::Check),
                (25, Ask::Check),
                (95, Ask::Check),
                (155, Ask::Check)
            ]
        );
    }

    /// A marker read while the rule is out (a `Lagged` for items queued
    /// before the loss) is the hole the first re-check would have stood
    /// for, so that re-check only asks and checks. With no re-check before
    /// it, the marker renews, as on a healthy bus.
    ///
    /// **Falsification:** leave the hole owed past the marker and the record
    /// gains a second hole at 15 s.
    #[tokio::test(start_paused = true)]
    async fn a_marker_while_the_rule_is_out_is_the_hole() {
        let (seen, _) = follow(
            true,
            vec![
                Step::Rule(5, false),
                Step::Item(7, SignalItem::Lagged { skipped: 2 }),
            ],
            vec![Reply::Owner(":1.5")],
            30,
        )
        .await;
        assert_eq!(seen.handled, [(7, DaemonChange::Hole)]);
        assert_eq!(seen.asked, [15, 25]);
        assert_eq!(
            seen.woke,
            [(7, Ask::Renew), (15, Ask::Check), (25, Ask::Check)]
        );
    }

    /// **An ordinary reconnect is unchanged**: the rule goes and is back
    /// with its marker before the first re-check is due. The marker is the
    /// hole, and it renews, as before #1743: NM may still hold the old name's
    /// registration for a moment, and the renewal's retry ramp waits that
    /// out. Nothing is asked or checked besides.
    ///
    /// **Falsification:** renew on the loss itself and the record gains a
    /// hole at 5 s; check at every marker and the wake reads so.
    #[tokio::test(start_paused = true)]
    async fn a_rule_back_before_the_first_recheck_asks_nothing() {
        let (seen, _) = follow(
            true,
            vec![
                Step::Rule(5, false),
                Step::Item(6, SignalItem::Resubscribed),
                Step::Rule(6, true),
            ],
            Vec::new(),
            600,
        )
        .await;
        assert_eq!(seen.handled, [(6, DaemonChange::Hole)]);
        assert_eq!(seen.woke, [(6, Ask::Renew)]);
        assert!(seen.asked.is_empty(), "{:?}", seen.asked);
        assert_eq!(seen.lost, [5]);
    }

    /// **#1743, the #1742 review's LOW-2.** An outage longer than 10 s: the
    /// first re-check has registered the agent from the new name by the time
    /// the rule is back. Its marker re-probes and asks for a check, which NM
    /// refuses as held, rather than a renewal, which would withdraw the
    /// registration and close a passphrase prompt open on it. The marker is
    /// not skipped: after a second reconnect during the outage, it is what
    /// registers the agent. The next ordinary reconnect renews again.
    ///
    /// **Falsification:** renew at the marker (the escalating path) and the
    /// 30 s wake reads so; keep the outage's check past its marker and the
    /// 101 s one does.
    #[tokio::test(start_paused = true)]
    async fn the_marker_after_an_outage_checks() {
        let (seen, _) = follow(
            true,
            vec![
                Step::Rule(5, false),
                Step::Item(30, SignalItem::Resubscribed),
                Step::Rule(30, true),
                Step::Rule(100, false),
                Step::Item(101, SignalItem::Resubscribed),
                Step::Rule(101, true),
            ],
            vec![Reply::Owner(":1.5")],
            600,
        )
        .await;
        assert_eq!(
            seen.handled,
            [
                (15, DaemonChange::Hole),
                (30, DaemonChange::Hole),
                (101, DaemonChange::Hole)
            ]
        );
        assert_eq!(
            seen.woke,
            [
                (15, Ask::Check),
                (25, Ask::Check),
                (30, Ask::Check),
                (101, Ask::Renew)
            ]
        );
        assert_eq!(seen.asked, [15, 25]);
        assert_eq!(seen.lost, [5, 100], "each loss, and nothing else");
    }

    /// The same, with the marker read before the rule reads as in: queued
    /// ahead of its return, it can be taken while the loop still has the rule
    /// out. It checks all the same, and the next ordinary reconnect renews.
    ///
    /// **Falsification:** read a marker taken with the rule out as a renewal
    /// and the 30 s wake reads so; leave its check owed and the 101 s one
    /// does.
    #[tokio::test(start_paused = true)]
    async fn the_marker_after_an_outage_checks_when_read_with_the_rule_out() {
        let (seen, _) = follow(
            true,
            vec![
                Step::Rule(5, false),
                Step::Item(30, SignalItem::Resubscribed),
                Step::Rule(31, true),
                Step::Rule(100, false),
                Step::Item(101, SignalItem::Resubscribed),
                Step::Rule(101, true),
            ],
            vec![Reply::Owner(":1.5")],
            600,
        )
        .await;
        assert_eq!(
            seen.woke,
            [
                (15, Ask::Check),
                (25, Ask::Check),
                (30, Ask::Check),
                (101, Ask::Renew)
            ]
        );
    }

    /// A `Lagged` read after an outage, ahead of the marker, checks as the
    /// marker does, and leaves the marker its check: only the marker ends
    /// the outage. Ended by the `Lagged`, the marker behind it would renew.
    ///
    /// **Falsification:** end the outage at any hole and the 30 s marker
    /// renews.
    #[tokio::test(start_paused = true)]
    async fn a_lagged_ahead_of_the_marker_leaves_it_its_check() {
        let (seen, _) = follow(
            true,
            vec![
                Step::Rule(5, false),
                Step::Item(30, SignalItem::Lagged { skipped: 1 }),
                Step::Item(30, SignalItem::Resubscribed),
                Step::Rule(30, true),
            ],
            vec![Reply::Owner(":1.5")],
            60,
        )
        .await;
        assert_eq!(
            seen.woke,
            [
                (15, Ask::Check),
                (25, Ask::Check),
                (30, Ask::Check),
                (30, Ask::Check)
            ]
        );
    }

    /// An outage whose marker never came (a `Lagged` can cost the receiver
    /// the marker itself) leaves nothing owed past the next loss: a reconnect
    /// gives this process a new unique name, so NM may again hold the old
    /// name's registration for a moment, and the next ordinary reconnect's
    /// marker renews.
    ///
    /// **Falsification:** keep the outage's check across the next loss
    /// (drop the loss arm's reset) and the 101 s wake is a check.
    #[tokio::test(start_paused = true)]
    async fn the_next_loss_starts_with_a_renewal_whatever_the_last_outage_left() {
        let (seen, _) = follow(
            true,
            vec![
                Step::Rule(5, false),
                Step::Rule(30, true),
                Step::Rule(100, false),
                Step::Item(101, SignalItem::Resubscribed),
                Step::Rule(101, true),
            ],
            vec![Reply::Owner(":1.5")],
            600,
        )
        .await;
        assert_eq!(
            seen.woke,
            [(15, Ask::Check), (25, Ask::Check), (101, Ask::Renew)]
        );
    }

    /// A bus that refuses the rule from the start: no loss, so no hole (the
    /// registrar registers on start-up by itself), but the re-checks ask and
    /// check, and an NM that changes hands meanwhile is handled. When the
    /// rule lands at last, with no marker, it stands for one: the owner is
    /// asked once more, and the registrar is asked for a check.
    ///
    /// **Falsification:** owe a hole before the first landing and the record
    /// gains one at 10 s; skip the question at the late landing and the
    /// change made since the last re-check is missed.
    #[tokio::test(start_paused = true)]
    async fn a_rule_refused_from_the_start_is_asked_about_and_its_landing_asks_again() {
        let (seen, _) = follow(
            false,
            vec![Step::Rule(25, true)],
            vec![
                Reply::Owner(":1.5"),
                Reply::Owner(":1.9"),
                Reply::Owner(":1.11"),
            ],
            600,
        )
        .await;
        assert_eq!(seen.asked, [10, 20, 25]);
        assert_eq!(seen.handled, [(20, NM_OWNED), (25, NM_OWNED)]);
        assert_eq!(
            seen.woke,
            [(10, Ask::Check), (20, Ask::Check), (25, Ask::Check)]
        );
        // Each new NM instance the re-checks found (20 s and 25 s) is told
        // of as a loss, since it emptied NM's registry; the rule itself was
        // never in, so nothing else is.
        assert_eq!(
            seen.lost.len(),
            2,
            "one loss per NM that changed hands: {:?}",
            seen.lost
        );
    }

    /// The late first landing checks even when no question was answered,
    /// since the check is what notices a reconnect while the rule was out.
    /// It asks no question then, with no answer to compare one with. No
    /// marker comes, so the landing stands for it and owes nothing after:
    /// a `Lagged` with the rule in renews, as on a healthy bus, and so does
    /// the next ordinary reconnect.
    ///
    /// **Falsification:** gate the landing's check on an answered question
    /// and the 25 s wake is missing; leave the check owed past the landing
    /// and the 50 s wake is a check (the 101 s one is the loss arm's to
    /// reset, `the_next_loss_starts_with_a_renewal_…`).
    #[tokio::test(start_paused = true)]
    async fn a_late_first_landing_checks_with_no_answer_and_owes_nothing() {
        let (seen, _) = follow(
            false,
            vec![
                Step::Rule(25, true),
                Step::Item(50, SignalItem::Lagged { skipped: 1 }),
                Step::Rule(100, false),
                Step::Item(101, SignalItem::Resubscribed),
                Step::Rule(101, true),
            ],
            vec![Reply::TimedOut, Reply::Transient],
            600,
        )
        .await;
        assert_eq!(seen.asked, [10, 20]);
        assert_eq!(
            seen.handled,
            [(50, DaemonChange::Hole), (101, DaemonChange::Hole)]
        );
        assert_eq!(
            seen.woke,
            [
                (10, Ask::Check),
                (20, Ask::Check),
                (25, Ask::Check),
                (50, Ask::Renew),
                (101, Ask::Renew)
            ]
        );
    }

    /// A re-probe that commits a new backend wakes nothing: the new
    /// backend's registrar registers on start-up. Moved into the loop with
    /// #1743, so it is pinned here: an owner change read off the stream, a
    /// re-check's hole, and a re-check with no change, which still checks.
    ///
    /// **Falsification:** wake the registrar whatever the re-probe answered
    /// and the 5 s and 20 s wakes appear.
    #[tokio::test(start_paused = true)]
    async fn a_reprobe_that_switches_backend_wakes_nothing() {
        let (seen, _) = follow_switching(
            true,
            vec![
                Step::Item(5, owner_changed(NM_BUS_NAME, "", ":1.9")),
                Step::Rule(10, false),
            ],
            vec![Reply::Owner(":1.9")],
            35,
            |at| at == 5 || at == 20,
        )
        .await;
        assert_eq!(seen.handled, [(5, NM_OWNED), (20, DaemonChange::Hole)]);
        assert_eq!(seen.woke, [(30, Ask::Check)]);
    }

    /// **#1746 review, LOW-1: a loss is seen however busy the loop was.**
    /// The rule goes at 6 s, while the loop is re-probing an owner change
    /// read at 5 s (the production re-probe's settle alone is a second), so
    /// the wait for the rule to go is never polled with it gone. The first
    /// pass after the change finds the rule out and handles its going as the
    /// wait would have: the registrar is told its registration may be gone,
    /// which is what lets it read another holder's registration as one, and
    /// the hole is owed, so the first re-check re-probes.
    ///
    /// **Falsification:** handle the loss only where the wait for it
    /// resolves (`#1742`'s shape) and the registrar is never told, and the
    /// 18 s hole is missing.
    #[tokio::test(start_paused = true)]
    async fn a_loss_while_a_change_is_handled_is_seen_once_it_is_done() {
        let (seen, _) = follow_with(
            true,
            vec![
                Step::Item(5, owner_changed(NM_BUS_NAME, "", ":1.9")),
                Step::Rule(6, false),
            ],
            vec![Reply::Owner(":1.9")],
            35,
            |_| false,
            Duration::from_secs(3),
        )
        .await;
        assert_eq!(seen.handled, [(5, NM_OWNED), (18, DaemonChange::Hole)]);
        assert_eq!(seen.lost, [8], "told once the owner change was handled");
        assert_eq!(
            seen.woke,
            [(8, Ask::Renew), (21, Ask::Check), (31, Ask::Check)]
        );
        assert_eq!(seen.asked, [18, 31]);
    }

    /// **#1742 review, NIT-2.** A second outage in one session starts the
    /// ladder and the hole afresh: its first re-check is 10 s after its own
    /// loss, as the first outage's was, and it owes its own hole. Kept from
    /// the first outage, the out-state's stale due time would fire that
    /// re-check at the loss itself, so even an ordinary reconnect after an
    /// earlier long outage would wake the registrar at once as well as at
    /// its marker.
    ///
    /// **Falsification:** keep the out-state across the rule's return (drop
    /// `out = RuleOut::default()`, the review's Y5) and the second outage's
    /// first re-check comes at 100 s, at the loss.
    #[tokio::test(start_paused = true)]
    async fn a_second_outage_starts_afresh() {
        let (seen, _) = follow(
            true,
            vec![
                Step::Rule(5, false),
                Step::Item(30, SignalItem::Resubscribed),
                Step::Rule(30, true),
                Step::Rule(100, false),
            ],
            vec![Reply::Owner(":1.5")],
            115,
        )
        .await;
        assert_eq!(
            seen.handled,
            [
                (15, DaemonChange::Hole),
                (30, DaemonChange::Hole),
                (110, DaemonChange::Hole)
            ]
        );
        assert_eq!(seen.asked, [15, 25, 110]);
        assert_eq!(
            seen.woke,
            [
                (15, Ask::Check),
                (25, Ask::Check),
                (30, Ask::Check),
                (110, Ask::Check)
            ]
        );
    }

    /// **#1742 review, LOW-3, through the loop.** The review's scenario: a
    /// reconnect slower than the first re-check makes that re-check's
    /// question fail (`hytte-bus`'s deadline), and a later one fails
    /// transiently, between answers naming the same NM. Only the hole the
    /// first re-check owes is handled. Read as "no owner", either failure
    /// would make the next answer an NM that appeared, and a re-probe. Every
    /// re-check still checks, whatever its question answered.
    ///
    /// **Falsification:** read a failed question as no owner, in
    /// `RuleOut::weigh` (the review's Y1) or in `nm_owner_of` (its Y2), and
    /// the record gains an NM appearing at 25 s.
    #[tokio::test(start_paused = true)]
    async fn a_question_that_fails_changes_nothing() {
        let (seen, _) = follow(
            true,
            vec![Step::Rule(5, false)],
            vec![
                Reply::TimedOut,
                Reply::Owner(":1.5"),
                Reply::Transient,
                Reply::Owner(":1.5"),
            ],
            100,
        )
        .await;
        assert_eq!(seen.asked, [15, 25, 35, 95]);
        assert_eq!(seen.handled, [(15, DaemonChange::Hole)]);
        assert_eq!(
            seen.woke,
            [
                (15, Ask::Check),
                (25, Ask::Check),
                (35, Ask::Check),
                (95, Ask::Check)
            ]
        );
    }

    /// **#1743, the loop and the registrar together.** The loop's wakes and
    /// its loss through the real [`super::nm_registrar::Wake`] into the real
    /// [`super::nm_registrar::run_registrar`], on the shipped ramp, whose
    /// attempts are answered as the bus would and read by the production
    /// `answer`. The rule goes at 5 s and stays out, and the loss tells the
    /// registrar its registration may be gone. The first re-check's check is
    /// unanswered (a reconnect slower than 10 s), and so is its retry: with
    /// nothing known of the registration, they are retried on the ramp
    /// (#1746 review, NIT-1), still as checks, until one registers fresh.
    /// Every later re-check's check is refused as held and parks. After the
    /// start-up registration nothing renews, so nothing could send
    /// `Unregister`.
    ///
    /// **Falsification:** park an unanswered check whatever is known and the
    /// 15.5 s retry waits for the 25 s re-check; never tell the registrar of
    /// the loss and the same; renew at a re-check and the attempts say so.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_check_after_a_loss_is_retried_on_the_ramp() {
        use super::nm_registrar::{Wake, answer, run_registrar};
        let started = tokio::time::Instant::now();
        let at_ms = || {
            u64::try_from(started.elapsed().as_millis()).expect("a test runs for less than an age")
        };
        let (rule_tx, rule_rx) = tokio::sync::watch::channel(true);
        let rule = Rule {
            installed: rule_rx,
            armed: Cell::new(0),
        };
        let mut items = futures_util::stream::pending::<SignalItem>();
        let wake = std::sync::Arc::new(Wake::default());
        let attempts = RefCell::new(Vec::new());
        let checks = RefCell::new(VecDeque::from([Err(timed_out()), Err(transient()), Ok(())]));
        let registrar = run_registrar(
            wake.clone(),
            |how| {
                attempts.borrow_mut().push((at_ms(), how));
                let outcome = match how {
                    Ask::Renew => Ok(()),
                    Ask::Check => checks
                        .borrow_mut()
                        .pop_front()
                        .unwrap_or_else(|| Err(already_registered())),
                };
                std::future::ready(answer(how, outcome))
            },
            super::nm_registrar::REGISTER_RETRY,
            Duration::from_millis(10),
        );
        let following = follow_daemon_changes(
            &rule,
            &mut items,
            || std::future::ready(Ok(Some(":1.5".to_owned()))),
            |_| std::future::ready(false),
            |how| {
                wake.ask(how);
                std::future::ready(())
            },
            || {
                wake.lost();
                std::future::ready(())
            },
        );
        let play = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            rule_tx.send_replace(false);
            std::future::pending::<()>().await;
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(100),
            futures_util::future::join3(registrar, following, play),
        )
        .await;
        // The shipped ramp's 500 ms then 1 s, each after the 10 ms settle.
        assert_eq!(
            attempts.into_inner(),
            [
                (10, Ask::Renew),
                (15_010, Ask::Check),
                (15_520, Ask::Check),
                (16_530, Ask::Check),
                (25_010, Ask::Check),
                (35_010, Ask::Check),
                (95_010, Ask::Check)
            ]
        );
    }

    /// Who holds our identifier at the scripted NM of
    /// `another_holder_during_an_outage_is_taken_over_once_it_leaves`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Holder {
        Nobody,
        /// This shell.
        Us,
        /// Another process for the same user: a second trollshell.
        Other,
    }

    /// **#1746 review, LOW-1, the loop and the registrar together.** Every
    /// trollshell registers under one identifier, and NM refuses by
    /// identifier and uid, not by sender. The rule goes at 5 s with a
    /// reconnect, and NM drops this shell's agent as the old name leaves the
    /// bus. A second shell takes the identifier at 6 s, so every re-check's
    /// check, and the marker's at 30 s, is refused as already registered.
    /// Since this connection has not registered since the loss, the registrar
    /// reads that as another holder's and keeps checking on the shipped
    /// ramp, past the marker, though nothing re-checks once the rule is in.
    /// The other shell exits at 100 s, and this one registers within the
    /// ramp's ceiling, by a check, and then parks. Nothing renews after the
    /// start-up registration, so nothing could send `Unregister`.
    ///
    /// **Falsification:** read every "already registered" as this shell's
    /// (the PR's first shape) and the registrar parks at the marker for good;
    /// never tell it of the loss and the same.
    #[tokio::test(start_paused = true)]
    async fn another_holder_during_an_outage_is_taken_over_once_it_leaves() {
        use super::nm_registrar::{REGISTER_RETRY, Wake, answer, run_registrar};
        const SETTLE: Duration = Duration::from_millis(10);
        let started = tokio::time::Instant::now();
        let at_ms = || {
            u64::try_from(started.elapsed().as_millis()).expect("a test runs for less than an age")
        };
        let (rule_tx, rule_rx) = tokio::sync::watch::channel(true);
        let rule = Rule {
            installed: rule_rx,
            armed: Cell::new(0),
        };
        let (item_tx, item_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut items = futures_util::stream::unfold(item_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        })
        .boxed_local();
        let wake = std::sync::Arc::new(Wake::default());
        let holder = Cell::new(Holder::Nobody);
        let attempts = RefCell::new(Vec::new());
        // NM's rules: one agent per identifier, a repeat refused, and a
        // renewal's `Unregister` removing only this shell's.
        let registrar = run_registrar(
            wake.clone(),
            |how| {
                attempts.borrow_mut().push((at_ms(), how));
                let outcome = match (holder.get(), how) {
                    (Holder::Nobody, _) | (Holder::Us, Ask::Renew) => {
                        holder.set(Holder::Us);
                        Ok(())
                    }
                    (Holder::Us, Ask::Check) | (Holder::Other, _) => Err(already_registered()),
                };
                std::future::ready(answer(how, outcome))
            },
            REGISTER_RETRY,
            SETTLE,
        );
        let following = follow_daemon_changes(
            &rule,
            &mut items,
            || std::future::ready(Ok(Some(":1.5".to_owned()))),
            |_| std::future::ready(false),
            |how| {
                wake.ask(how);
                std::future::ready(())
            },
            || {
                wake.lost();
                std::future::ready(())
            },
        );
        let play = async {
            let at = |secs| tokio::time::sleep_until(started + Duration::from_secs(secs));
            at(5).await;
            rule_tx.send_replace(false);
            holder.set(Holder::Nobody);
            at(6).await;
            holder.set(Holder::Other);
            at(30).await;
            item_tx
                .send(SignalItem::Resubscribed)
                .expect("the loop reads its items");
            rule_tx.send_replace(true);
            at(100).await;
            holder.set(Holder::Nobody);
            std::future::pending::<()>().await;
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(300),
            futures_util::future::join3(registrar, following, play),
        )
        .await;

        let attempts = attempts.into_inner();
        assert_eq!(holder.get(), Holder::Us, "{attempts:?}");
        assert_eq!(
            attempts
                .iter()
                .filter(|(_, how)| *how == Ask::Renew)
                .count(),
            1,
            "only the start-up registration renews: {attempts:?}"
        );
        assert!(
            attempts.iter().any(|&(at, _)| at > 30_010 && at < 100_000),
            "nothing checked between the marker and the other shell's exit: {attempts:?}"
        );
        let &(registered_at, how) = attempts.last().expect("the start-up registration");
        assert_eq!(how, Ask::Check);
        let ceiling = u64::try_from((REGISTER_RETRY.max_backoff + SETTLE).as_millis())
            .expect("a ceiling of seconds");
        assert!(
            registered_at > 100_000 && registered_at <= 100_000 + ceiling,
            "registered at {registered_at} ms, not within the ramp's ceiling of the other \
             shell's exit at 100 s: {attempts:?}"
        );
    }

    /// **#1746 re-check, LOW-A.** The rule goes at 5 s and the first re-check
    /// registers fresh, so the registrar knows it holds the identifier. NM
    /// restarts at 40 s and a second shell takes the identifier at once. The
    /// 95 s re-check finds NM changed hands and checks, and NM refuses it as
    /// already registered; the registrar must not read that as this shell's,
    /// since the fact described the old NM. The other shell exits at 120 s
    /// and this one registers within the ramp's ceiling.
    ///
    /// **Falsification:** drop the `lost()` call on an `Owner` change in
    /// `rechecked` and the registrar parks, never registering.
    #[tokio::test(start_paused = true)]
    async fn an_nm_restart_a_recheck_sees_is_taken_over_once_the_other_leaves() {
        use super::nm_registrar::{REGISTER_RETRY, Wake, answer, run_registrar};
        const SETTLE: Duration = Duration::from_millis(10);
        let started = tokio::time::Instant::now();
        let at_ms = || {
            u64::try_from(started.elapsed().as_millis()).expect("a test runs for less than an age")
        };
        let (rule_tx, rule_rx) = tokio::sync::watch::channel(true);
        let rule = Rule {
            installed: rule_rx,
            armed: Cell::new(0),
        };
        let (item_tx, item_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut items = futures_util::stream::unfold(item_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        })
        .boxed_local();
        let wake = std::sync::Arc::new(Wake::default());
        let holder = Cell::new(Holder::Nobody);
        let nm = Cell::new(":1.5");
        let attempts = RefCell::new(Vec::new());
        let registrar = run_registrar(
            wake.clone(),
            |how| {
                attempts.borrow_mut().push((at_ms(), how));
                let outcome = match (holder.get(), how) {
                    (Holder::Nobody, _) | (Holder::Us, Ask::Renew) => {
                        holder.set(Holder::Us);
                        Ok(())
                    }
                    (Holder::Us, Ask::Check) | (Holder::Other, _) => Err(already_registered()),
                };
                std::future::ready(answer(how, outcome))
            },
            REGISTER_RETRY,
            SETTLE,
        );
        let following = follow_daemon_changes(
            &rule,
            &mut items,
            || std::future::ready(Ok(Some(nm.get().to_owned()))),
            |_| std::future::ready(false),
            |how| {
                wake.ask(how);
                std::future::ready(())
            },
            || {
                wake.lost();
                std::future::ready(())
            },
        );
        let play = async {
            let at = |secs| tokio::time::sleep_until(started + Duration::from_secs(secs));
            at(5).await;
            rule_tx.send_replace(false);
            holder.set(Holder::Nobody);
            at(40).await;
            nm.set(":1.9");
            holder.set(Holder::Other);
            at(100).await;
            item_tx
                .send(SignalItem::Resubscribed)
                .expect("the loop reads its items");
            rule_tx.send_replace(true);
            at(120).await;
            holder.set(Holder::Nobody);
            std::future::pending::<()>().await;
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(400),
            futures_util::future::join3(registrar, following, play),
        )
        .await;
        let attempts = attempts.into_inner();
        assert_eq!(holder.get(), Holder::Us, "{attempts:?}");
    }

    /// NM's refusal of a registration under an identifier it already holds
    /// for this user, as `hytte-bus` hands it over (NM 1.58.1's literals).
    fn already_registered() -> hytte_bus::BusError {
        hytte_bus::BusError::Permanent {
            reason: "An agent with this ID is already registered for this user.".to_owned(),
            dbus_name: Some(
                "org.freedesktop.NetworkManager.AgentManager.PermissionDenied".to_owned(),
            ),
        }
    }

    /// **#1742 review, LOW-3.** `RuleOut::weigh` over a run of answers. A
    /// question that fails changes nothing: not the baseline, before any
    /// answer or after one, and not NM's owner. Only an answer that names a
    /// different owner than the last answer is a change. The review's S2 is
    /// its first rows.
    ///
    /// **Falsification:** read a failed question as no owner (the review's
    /// Y1) and the baseline row after the first failure reads as an NM that
    /// appeared.
    #[test]
    fn a_failed_question_is_no_change() {
        /// A row: what it shows, the answer `weigh` is given, and the change
        /// it is to make of it.
        type Row = (
            &'static str,
            Result<Option<String>, hytte_bus::BusError>,
            Option<DaemonChange>,
        );
        let owner = |name: &str| Ok(Some(name.to_owned()));
        let rows: [Row; 10] = [
            ("a failure before any answer", Err(timed_out()), None),
            ("the first answer: the baseline", owner(":1.5"), None),
            ("a timeout", Err(timed_out()), None),
            ("the same owner again", owner(":1.5"), None),
            ("a transient failure", Err(transient()), None),
            ("the same owner again", owner(":1.5"), None),
            ("NM gone", Ok(None), Some(NM_LOST)),
            ("a timeout while NM is gone", Err(timed_out()), None),
            ("still gone", Ok(None), None),
            ("a new NM", owner(":1.9"), Some(NM_OWNED)),
        ];
        let mut out = super::RuleOut::default();
        for (what, answer, expected) in rows {
            assert_eq!(out.weigh(answer), expected, "{what}");
        }
        // The hole a loss owes is handled at the first re-check whatever its
        // question answers: the renewal it stands for is the registrar's to
        // retry, and the next answer is the baseline.
        let mut owed = super::RuleOut {
            hole_owed: true,
            ..super::RuleOut::default()
        };
        assert_eq!(owed.weigh(Err(timed_out())), Some(DaemonChange::Hole));
        assert_eq!(owed.weigh(owner(":1.5")), None, "the baseline");
    }

    /// **#1742 review, LOW-3.** How `GetNameOwner(NetworkManager)`'s answer
    /// is read ([`super::nm_owner_of`]): only the bus's no-owner answer
    /// means NM is not running. `hytte-bus`'s own deadline, a transient error
    /// and any other error answer stay failures, which `RuleOut::weigh` reads
    /// as no change.
    ///
    /// **Falsification:** map every error to "no owner" (the review's Y2)
    /// and the failure rows fail.
    #[test]
    fn get_name_owner_is_read_by_what_it_says() {
        type Expected = Result<Option<&'static str>, fn(&hytte_bus::BusError) -> bool>;
        let permanent: fn(&hytte_bus::BusError) -> bool =
            |e| matches!(e, hytte_bus::BusError::Permanent { .. });
        let rows: [(&str, Result<String, hytte_bus::BusError>, Expected); 6] = [
            ("an owner", Ok(":1.5".to_owned()), Ok(Some(":1.5"))),
            (
                "no owner",
                Err(refused("org.freedesktop.DBus.Error.NameHasNoOwner")),
                Ok(None),
            ),
            (
                "hytte-bus's deadline",
                Err(timed_out()),
                Err(hytte_bus::BusError::is_timeout),
            ),
            (
                "transient",
                Err(transient()),
                Err(hytte_bus::BusError::is_transient),
            ),
            (
                "the bus's NoReply",
                Err(refused("org.freedesktop.DBus.Error.NoReply")),
                Err(permanent),
            ),
            (
                "an error answer",
                Err(refused("org.freedesktop.DBus.Error.AccessDenied")),
                Err(permanent),
            ),
        ];
        for (what, reply, expected) in rows {
            match (super::nm_owner_of(reply), expected) {
                (Ok(owner), Ok(want)) => assert_eq!(owner.as_deref(), want, "{what}"),
                (Err(e), Err(is_it)) => assert!(is_it(&e), "{what}: {e}"),
                (read, _) => panic!("{what}: read as {read:?}"),
            }
        }
    }
}

/// The NM agent's renewal ([`follow_committed`] waking the registrar)
/// against a real `dbus-daemon` that caps the match rules each connection may
/// add, so a test can make it refuse the `NameOwnerChanged` rule only on the
/// connection a reconnect brings (#1710).
///
/// Everything runs on a [`SharedConnection`](hytte_bus::test_support::SharedConnection)
/// of the test's own, through `hytte-bus`'s `*_with` builders, so no re-exec
/// is needed and nothing here reaches the host's buses. The loop, its wake
/// and the registrar are the production ones (`follow_committed` over a
/// committed NM backend of the test's own, whose registrar is
/// `nm_registrar::run_over` with the production renewal and check), with the
/// re-probe left out, against a scripted `AgentManager` that keeps NM's
/// rules: one agent per identifier, a repeat refused as already registered,
/// `Unregister` removing only the caller's, and an agent dropped once its
/// unique name leaves the bus (#1743).
///
/// Run with:
///
/// ```sh
/// cargo test -p hytte-services --features system-tests --lib wifi::rule_lost_real_bus
/// ```
#[cfg(all(test, feature = "system-tests"))]
mod rule_lost_real_bus {
    use super::nm_agent::NmAgent;
    use super::{
        AsyncMutex, BackendCtx, DaemonChange, LiveBackend, NmAgentLive, RULE_RECHECK, RwLock,
        WaitersMap, WatchTargets, WifiBackend, follow_committed, nm_owner_via, nm_registrar,
    };
    use crate::wifi_backend::NM_BUS_NAME;
    use futures_signals::signal::Mutable;
    use futures_util::StreamExt as _;
    use hytte_bus::test_support::SharedConnection;
    use std::collections::HashMap;
    use std::process::Stdio;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::{Child, Command};
    use tokio::time::Instant;

    /// Upper bound on any one wait: a liveness guard, not a latency
    /// assertion.
    const BUDGET: Duration = Duration::from_secs(30);

    /// Upper bound on a refused rule landing once the broker has room: the
    /// subscription task retries on `hytte-bus`'s ramp, whose ceiling is
    /// 30 s, with [`BUDGET`] on top.
    const LANDING: Duration = Duration::from_secs(30).saturating_add(BUDGET);

    /// Kills the spawned `dbus-daemon` on drop; the `TempDir` holding its
    /// socket outlives it.
    struct Broker {
        child: Option<Child>,
        _tmp: TempDir,
        address: String,
    }

    impl Drop for Broker {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.start_kill();
                tokio::task::block_in_place(|| {
                    let _ = tokio::runtime::Handle::current().block_on(child.wait());
                });
            }
        }
    }

    /// A fresh `dbus-daemon` refusing match rules past `match_limit` per
    /// connection.
    async fn broker(match_limit: u32) -> Broker {
        broker_activating(match_limit, None).await.0
    }

    /// [`broker`], which, with `activatable`, ships an activation file for
    /// that name whose command appends a line to the returned file and exits
    /// without taking the name: `hytte-bus`'s `ephemeral_bus_activating`
    /// shape, so a test can count what a call started.
    async fn broker_activating(
        match_limit: u32,
        activatable: Option<&str>,
    ) -> (Broker, std::path::PathBuf) {
        let tmp = TempDir::new().expect("a tempdir for dbus-daemon");
        let address = format!("unix:path={}", tmp.path().join("bus").display());
        let services = tmp.path().join("services");
        std::fs::create_dir(&services).expect("create the service directory");
        let activations = tmp.path().join("activations");
        if let Some(name) = activatable {
            std::fs::write(
                services.join(format!("{name}.service")),
                format!(
                    "[D-BUS Service]\nName={name}\nExec=/bin/sh -c \"echo activated >> {}; exit 1\"\n",
                    activations.display()
                ),
            )
            .expect("write the activation file");
        }
        let config = tmp.path().join("bus.conf");
        let servicedir = services.display();
        std::fs::write(
            &config,
            format!(
                r#"<?xml version="1.0"?>
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <servicedir>{servicedir}</servicedir>
  <limit name="max_match_rules_per_connection">{match_limit}</limit>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
            ),
        )
        .expect("write the dbus-daemon config");
        let mut child = Command::new("dbus-daemon")
            .arg("--config-file")
            .arg(&config)
            .arg("--print-address=1")
            .arg("--nofork")
            .stdout(Stdio::piped())
            // Nothing reads it, and a pipe nobody reads blocks the broker
            // once it is full (#1651 review).
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn dbus-daemon (package `dbus`)");
        let stdout = child.stdout.take().expect("dbus-daemon's stdout");
        let printed = tokio::time::timeout(BUDGET, BufReader::new(stdout).lines().next_line())
            .await
            .expect("dbus-daemon printed no address")
            .expect("read dbus-daemon's address")
            .expect("dbus-daemon closed its stdout");
        assert!(printed.contains("unix:path="), "{printed}");
        (
            Broker {
                child: Some(child),
                _tmp: tmp,
                address,
            },
            activations,
        )
    }

    /// One `AgentManager` call the scripted NM answered, by the unique name
    /// it came from.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum NmCall {
        /// A registration NM took: it held none under our identifier.
        Took(String),
        /// A registration NM refused as already registered.
        Refused(String),
        /// An `Unregister`, whatever it removed.
        Unregister(String),
    }

    /// What the scripted NM keeps: who holds our identifier, and every
    /// `AgentManager` call it answered, in order, with when.
    #[derive(Clone, Default)]
    struct Nm {
        holder: Arc<Mutex<Option<String>>>,
        calls: Arc<Mutex<Vec<(Instant, NmCall)>>>,
    }

    impl Nm {
        fn holder(&self) -> Option<String> {
            self.holder.lock().expect("holder").clone()
        }

        /// How many of the calls answered since `since` are `call`.
        fn count_since(&self, call: &NmCall, since: Instant) -> usize {
            self.calls
                .lock()
                .expect("calls")
                .iter()
                .filter(|(at, seen)| *at >= since && seen == call)
                .count()
        }

        /// Every `Unregister` NM was sent.
        fn unregisters(&self) -> Vec<NmCall> {
            self.calls
                .lock()
                .expect("calls")
                .iter()
                .filter(|(_, call)| matches!(call, NmCall::Unregister(_)))
                .map(|(_, call)| call.clone())
                .collect()
        }

        fn record(&self, call: NmCall) {
            self.calls
                .lock()
                .expect("calls")
                .push((Instant::now(), call));
        }

        /// `RegisterWithCapabilities` from `sender`: NM 1.58.1's
        /// `agent_manager_register_with_capabilities`, which refuses a second
        /// agent under one identifier for one uid (a test bus has one) before
        /// it creates anything. `None` takes it; `Some` is the refusal.
        fn register(&self, sender: &str) -> Option<&'static str> {
            let mut holder = self.holder.lock().expect("holder");
            if holder.is_some() {
                self.record(NmCall::Refused(sender.to_owned()));
                Some("An agent with this ID is already registered for this user.")
            } else {
                *holder = Some(sender.to_owned());
                self.record(NmCall::Took(sender.to_owned()));
                None
            }
        }

        /// `Unregister` from `sender`: removes only the caller's own agent.
        fn unregister(&self, sender: &str) -> bool {
            self.record(NmCall::Unregister(sender.to_owned()));
            let mut holder = self.holder.lock().expect("holder");
            let ours = holder.as_deref() == Some(sender);
            if ours {
                *holder = None;
            }
            ours
        }

        /// NM's third rule: an agent whose unique name left the bus is gone.
        fn name_left(&self, name: &str) {
            let mut holder = self.holder.lock().expect("holder");
            if holder.as_deref() == Some(name) {
                *holder = None;
            }
        }
    }

    /// A scripted `NetworkManager` owning its name, whose `AgentManager`
    /// keeps NM's rules ([`Nm`]) and answers as NM does: a refused
    /// registration with `PermissionDenied` and NM's message, an `Unregister`
    /// of nothing with `NotRegistered`. It takes the name with a bare
    /// `RequestName` and spends its one match rule on `NameOwnerChanged`, to
    /// drop an agent whose name leaves the bus, so it fits a broker that
    /// allows one.
    async fn fake_nm(address: &str) -> (zbus::Connection, Nm) {
        /// `DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER`.
        const PRIMARY_OWNER: u32 = 1;
        let conn = zbus::connection::Builder::address(address)
            .build()
            .await
            .expect("the scripted NM connects");
        let mut stream = zbus::MessageStream::from(&conn);
        let nm = Nm::default();
        let (task_conn, task_nm) = (conn.clone(), nm.clone());
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let hdr = msg.header();
                let iface = hdr.interface().map(ToString::to_string).unwrap_or_default();
                let member = hdr.member().map(ToString::to_string).unwrap_or_default();
                if msg.message_type() == zbus::message::Type::Signal {
                    if iface == "org.freedesktop.DBus"
                        && member == "NameOwnerChanged"
                        && let Ok((name, _old, new)) =
                            msg.body().deserialize::<(String, String, String)>()
                        && new.is_empty()
                    {
                        task_nm.name_left(&name);
                    }
                    continue;
                }
                if msg.message_type() != zbus::message::Type::MethodCall {
                    continue;
                }
                if iface != "org.freedesktop.NetworkManager.AgentManager" {
                    let _ = task_conn
                        .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                        .await;
                    continue;
                }
                let sender = hdr.sender().map(ToString::to_string).unwrap_or_default();
                let refusal = match member.as_str() {
                    "RegisterWithCapabilities" => task_nm.register(&sender).map(|message| {
                        (
                            "org.freedesktop.NetworkManager.AgentManager.PermissionDenied",
                            message,
                        )
                    }),
                    "Unregister" => (!task_nm.unregister(&sender)).then_some((
                        "org.freedesktop.NetworkManager.AgentManager.NotRegistered",
                        "Caller is not registered as an Agent",
                    )),
                    _ => Some(("org.freedesktop.DBus.Error.UnknownMethod", "no")),
                };
                let _ = match refusal {
                    Some((name, message)) => task_conn.reply_error(&hdr, name, &message).await,
                    None => task_conn.reply(&hdr, &()).await,
                };
            }
        });
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "AddMatch",
            &(
                "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
               member='NameOwnerChanged'",
            ),
        )
        .await
        .expect("the scripted NM's one match rule");
        let reply = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "RequestName",
                &(NM_BUS_NAME, 0_u32),
            )
            .await
            .expect("RequestName org.freedesktop.NetworkManager");
        let reply: u32 = reply.body().deserialize().expect("RequestName's reply");
        assert_eq!(reply, PRIMARY_OWNER, "the scripted NM owns its name");
        (conn, nm)
    }

    /// Spend `conn`'s one match rule on a filler, and check a second is
    /// refused, as `hytte-bus`'s `tests/rule_lost.rs` does. That the filler
    /// lands is how the test knows `conn` started with no rule of its own;
    /// that the second is refused, that the broker enforces the quota.
    async fn use_up_quota(conn: &zbus::Connection) -> zbus::MessageStream {
        let rule = |member: &str| {
            format!("type='signal',interface='mov.vibec0re.test.Filler',member='{member}'")
        };
        let filler = zbus::MessageStream::for_match_rule(rule("Filler").as_str(), conn, None)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "the filler was refused ({e}): the replacement connection did not start \
                     with an empty quota"
                )
            });
        assert!(
            zbus::MessageStream::for_match_rule(rule("Overflow").as_str(), conn, None)
                .await
                .is_err(),
            "a second rule was accepted, so the broker is not enforcing the quota"
        );
        filler
    }

    /// Wait until `done` holds, polling: a liveness guard bounded by `within`.
    async fn until(what: &str, within: Duration, done: impl Fn() -> bool) {
        tokio::time::timeout(within, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never saw {what}"));
    }

    /// A committed NM backend on `shared`, as `start_network_manager` builds
    /// one, less the device watcher: the secret agent exported, and the
    /// production registrar (`nm_registrar::run_over`: the production
    /// renewal and check), supervised as the backend supervises it, with a
    /// ramp and a settle fast enough for a test. Woken only through
    /// `renew_nm_registration` and `NmAgentLive::ask`.
    fn nm_committed(shared: &SharedConnection) -> BackendCtx {
        let targets = WatchTargets {
            station: Mutable::new(None),
            networks: Mutable::new(Vec::new()),
            prompts: Mutable::new(None),
            adapter: Mutable::new(None),
            wired: Mutable::new(Vec::new()),
            vpn: Mutable::new(Vec::new()),
        };
        let waiters: WaitersMap = Arc::new(AsyncMutex::new(HashMap::new()));
        let export = hytte_bus::export_object_with(shared, crate::wifi_nm::NM_AGENT_PATH)
            .start(NmAgent::new(targets.prompts.clone(), waiters.clone()));
        let wake = Arc::new(nm_registrar::Wake::default());
        let registrar = {
            let (wake, shared) = (wake.clone(), shared.clone());
            hytte_reactive::spawn_supervised_handle("wifi-nm-agent-test", move || {
                let shared = shared.clone();
                nm_registrar::run_over(
                    wake.clone(),
                    move || hytte_bus::call_with(&shared, NM_BUS_NAME),
                    crate::retry::Policy {
                        max_attempts: None,
                        initial: Duration::from_millis(50),
                        max_backoff: Duration::from_millis(200),
                    },
                    Duration::from_millis(20),
                )
            })
        };
        let live = LiveBackend {
            backend: WifiBackend::NetworkManager(Arc::new(RwLock::new(String::new()))),
            watcher: None,
            nm_agent: Some(NmAgentLive {
                export,
                registrar,
                wake,
            }),
        };
        BackendCtx {
            targets,
            waiters,
            ownership: Arc::new(OnceLock::new()),
            live: Arc::new(AsyncMutex::new(Some(live))),
            published: Mutable::new(WifiBackend::None),
        }
    }

    /// Each change [`spawn_following`]'s loop re-probed, with when.
    type Reprobed = Arc<Mutex<Vec<(Instant, DaemonChange)>>>;

    /// The production loop and its wake ([`follow_committed`]) over `sub`
    /// and `ctx`'s committed backend, asking the bus on `shared`, with the
    /// re-probe left out (it needs the host's bus; it commits nothing here).
    /// Returns its task, and the record of each change it re-probed, with
    /// when.
    fn spawn_following(
        sub: &hytte_bus::SignalSubscription,
        shared: &SharedConnection,
        ctx: &BackendCtx,
    ) -> (tokio::task::JoinHandle<()>, Reprobed) {
        let (sub, shared, ctx) = (sub.clone(), shared.clone(), ctx.clone());
        let reprobed = Arc::new(Mutex::new(Vec::new()));
        let record = reprobed.clone();
        let task = tokio::spawn(async move {
            let mut items = sub.items();
            follow_committed(
                &ctx,
                &sub,
                &mut items,
                || nm_owner_via(hytte_bus::call_with(&shared, "org.freedesktop.DBus")),
                |change| {
                    record
                        .lock()
                        .expect("reprobed")
                        .push((Instant::now(), change));
                    std::future::ready(false)
                },
            )
            .await;
        });
        (task, reprobed)
    }

    /// When each hole in `reprobed` was re-probed.
    fn holes(reprobed: &Reprobed) -> Vec<Instant> {
        reprobed
            .lock()
            .expect("reprobed")
            .iter()
            .filter(|(_, change)| *change == DaemonChange::Hole)
            .map(|(at, _)| *at)
            .collect()
    }

    /// The reconnect: a replacement connection whose one match rule is spent
    /// on a filler goes in where the supervisor installs one, the rule reads
    /// as gone, and the old connection is closed, as a reconnect's is, so NM
    /// drops the agent registered from it once its name leaves the bus.
    /// Returns the new unique name, the filler and when the swap was made.
    async fn reconnect_without_room(
        bus: &Broker,
        shared: &SharedConnection,
        sub: &hytte_bus::SignalSubscription,
        old: zbus::Connection,
        nm: &Nm,
    ) -> (String, zbus::MessageStream, Instant) {
        let old_name = old.unique_name().expect("a unique name").to_string();
        let replacement = hytte_bus::test_support::connect(&bus.address)
            .await
            .expect("build the replacement connection");
        let new_name = replacement
            .unique_name()
            .expect("the replacement's unique name")
            .to_string();
        assert_ne!(new_name, old_name, "the reconnect brings a new unique name");
        let filler = use_up_quota(&replacement).await;
        let swapped = Instant::now();
        shared.install_fresh_connection_for_test(replacement).await;
        tokio::time::timeout(BUDGET, sub.unsubscribed())
            .await
            .expect("the rule never read as gone after the reconnect");
        old.close()
            .await
            .expect("close the pre-reconnect connection");
        until("NM dropping the old name's agent", BUDGET, || {
            nm.holder().is_none()
        })
        .await;
        (new_name, filler, swapped)
    }

    /// **The #1710 case for the NM agent on a real broker, with #1743's
    /// check.** The `NameOwnerChanged` rule is in, a reconnect of the shell's
    /// own system connection costs it, and the broker refuses it on the new
    /// connection. NM keys the agent to the unique name it registered from,
    /// drops it once that name leaves the bus, and the reconnect brings a new
    /// one, so the agent has to be registered again from it, and with the
    /// rule out no `Resubscribed` marker comes to ask. The loop sees the rule
    /// go and, at its first re-check, checks from the new connection, which
    /// NM takes fresh. The second re-check checks again, and NM refuses it as
    /// already registered, as NM 1.58.1 does. Once the broker has room the
    /// rule lands behind its marker, and the marker checks too, refused the
    /// same way. **Nothing sends `Unregister`**, during the outage or at the
    /// rule's return: until #1743 the marker renewed through
    /// `ensure_nm_agent_registered_via`, whose answer to that refusal is
    /// `Unregister` and a second registration, which closes a passphrase
    /// prompt open at that moment (#1742 review, LOW-2).
    ///
    /// Every hop from the loop's choice of wake to NM is the production one:
    /// `follow_committed`, `renew_nm_registration`, `NmAgentLive::ask`, the
    /// registrar and its attempts. Only the re-probe is left out.
    ///
    /// The broker allows one match rule per connection, which is what the
    /// subscription costs (one to `org.freedesktop.DBus` itself, measured in
    /// `hytte-bus`'s `tests/rule_lost.rs`); the scripted NM spends its own one
    /// on `NameOwnerChanged`, and the export, the registration's calls and
    /// `GetNameOwner` add none. The replacement's one rule is spent on a
    /// filler before it is installed where the supervisor installs one, and
    /// the swap is made before the epoch moves, so the rebuild can only find
    /// the new connection.
    ///
    /// **Falsification:** drop the loss arm from `follow_daemon_changes` and
    /// no registration comes from the new name while the filler is held;
    /// renew at a re-check or at the marker, anywhere between the loop and
    /// the registrar, or make a check through the renewal, and NM is sent
    /// `Unregister`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rule_lost_on_a_reconnect_and_refused_checks_from_the_new_connection() {
        let bus = broker(1).await;
        let (_nm_conn, nm) = fake_nm(&bus.address).await;
        let first = hytte_bus::test_support::connect(&bus.address)
            .await
            .expect("connect the shell");
        let old_name = first.unique_name().expect("a unique name").to_string();
        let old = first.clone();
        let shared = SharedConnection::for_test_system(first);
        let sub = hytte_bus::signals_with(&shared, "org.freedesktop.DBus")
            .at_path("/org/freedesktop/DBus")
            .iface("org.freedesktop.DBus")
            .signal("NameOwnerChanged")
            .start();
        tokio::time::timeout(BUDGET, sub.subscribed())
            .await
            .expect("the broker installs the rule on the first connection");

        let started = Instant::now();
        let ctx = nm_committed(&shared);
        let (following, reprobed) = spawn_following(&sub, &shared, &ctx);
        until("the start-up registration", BUDGET, || {
            nm.count_since(&NmCall::Took(old_name.clone()), started) == 1
        })
        .await;

        let (new_name, filler, swapped) =
            reconnect_without_room(&bus, &shared, &sub, old, &nm).await;

        // The first re-check checks from the new connection, NM takes it
        // fresh, and nothing before it registers.
        let fresh = NmCall::Took(new_name.clone());
        until(
            "a registration from the new connection",
            RULE_RECHECK.first + BUDGET,
            || nm.count_since(&fresh, started) >= 1,
        )
        .await;
        let took = swapped.elapsed();
        assert!(
            took >= RULE_RECHECK.first && took < RULE_RECHECK.first + Duration::from_secs(5),
            "registered from the new connection {took:?} after the reconnect: not at the first \
             re-check"
        );
        assert!(
            !sub.is_subscribed(),
            "the broker installed the rule on the new connection, so this test shows nothing"
        );

        // The second re-check checks again, and NM refuses it as held.
        let held = NmCall::Refused(new_name.clone());
        until(
            "the second re-check's check, refused as already registered",
            RULE_RECHECK.first + BUDGET,
            || nm.count_since(&held, started) >= 1,
        )
        .await;

        // The broker has room again: the rule lands behind its marker, and
        // the marker checks, which NM refuses as held too. The marker is the
        // second hole re-probed: the owner never changes, so no other
        // re-check re-probes.
        tokio::time::timeout(BUDGET, zbus::AsyncDrop::async_drop(filler))
            .await
            .expect("the filler's RemoveMatch");
        tokio::time::timeout(LANDING, sub.subscribed())
            .await
            .expect("the rule never landed once the broker had room");
        until("the marker's hole", BUDGET, || holes(&reprobed).len() == 2).await;
        let marker = holes(&reprobed)[1];
        until(
            "the marker's check, refused as already registered",
            BUDGET,
            || nm.count_since(&held, marker) >= 1,
        )
        .await;
        // Room for an escalation to show itself: a renewal sends its
        // `Unregister` straight after the refusal.
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert_eq!(
            nm.unregisters(),
            [],
            "a check, or a renewal NM did not need, withdrew the agent's registration"
        );
        assert_eq!(nm.holder().as_deref(), Some(new_name.as_str()));
        assert_eq!(
            nm.count_since(&fresh, started),
            1,
            "registered once from the new connection, and never again"
        );
        following.abort();
    }

    /// **#1743: a check starts nothing.** The registrar sends a check on a
    /// timer of its own, so one that lands just after NM has stopped must not
    /// D-Bus-activate it (#1551) and undo a `systemctl stop NetworkManager`.
    /// It is sent `no_auto_start()`, and NM's absence answers the bus's
    /// `NameHasNoOwner`, which the registrar reads as NM gone. The broker
    /// ships an activation file for NM's name that counts every start. A
    /// renewal, which a real NM restart asks for and which is sent as any
    /// call is, is the positive control that the count sees one.
    ///
    /// **Falsification:** send the check without `no_auto_start()` and the
    /// broker runs NM's activation command for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_never_starts_nm() {
        let (bus, activations) = broker_activating(8, Some(NM_BUS_NAME)).await;
        let conn = hytte_bus::test_support::connect(&bus.address)
            .await
            .expect("connect the shell");
        let shared = SharedConnection::for_test_system(conn);
        let started = || std::fs::read_to_string(&activations).map_or(0, |s| s.lines().count());
        let manager = || hytte_bus::call_with(&shared, NM_BUS_NAME);

        let check = nm_registrar::attempt_via(nm_registrar::Ask::Check, manager).await;
        assert_eq!(started(), 0, "a check started NM ({check:?})");
        assert!(
            matches!(&check, nm_registrar::Answer::Failed(e) if e.is_no_owner()),
            "a check with NM stopped is NM gone: {check:?}"
        );

        let renewal = nm_registrar::attempt_via(nm_registrar::Ask::Renew, manager).await;
        assert_eq!(
            started(),
            1,
            "the control: a renewal starts NM ({renewal:?})"
        );
    }

    /// **#1746 review, LOW-1, on a real broker.** NM refuses a second agent
    /// by identifier and uid, not by sender, and every trollshell registers
    /// under one identifier. A reconnect the broker refuses the rule on costs
    /// this shell its registration, and before its first re-check a second
    /// shell for the same user registers under the identifier. The re-check's
    /// check is refused as already registered, and since this connection has
    /// not registered since the loss, the registrar reads that as another
    /// holder's and checks again on its ramp rather than parking. When the
    /// other shell exits, NM drops its agent and the ramp registers this one,
    /// well before the next re-check would have. Nothing sends `Unregister`.
    ///
    /// Every hop is the production one, as in
    /// `a_rule_lost_on_a_reconnect_and_refused_checks_from_the_new_connection`:
    /// the loop's loss reaches the registrar through `follow_committed`,
    /// `nm_registration_lost` and `NmAgentLive::lost`.
    ///
    /// **Falsification:** read every "already registered" as this shell's,
    /// or drop any hop of the loss, and the registrar parks at the first
    /// refusal: no check follows on the ramp.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_holder_during_an_outage_is_taken_over_once_it_leaves() {
        let bus = broker(1).await;
        let (_nm_conn, nm) = fake_nm(&bus.address).await;
        let first = hytte_bus::test_support::connect(&bus.address)
            .await
            .expect("connect the shell");
        let old_name = first.unique_name().expect("a unique name").to_string();
        let old = first.clone();
        let shared = SharedConnection::for_test_system(first);
        let sub = hytte_bus::signals_with(&shared, "org.freedesktop.DBus")
            .at_path("/org/freedesktop/DBus")
            .iface("org.freedesktop.DBus")
            .signal("NameOwnerChanged")
            .start();
        tokio::time::timeout(BUDGET, sub.subscribed())
            .await
            .expect("the broker installs the rule on the first connection");

        let started = Instant::now();
        let ctx = nm_committed(&shared);
        let (following, _reprobed) = spawn_following(&sub, &shared, &ctx);
        until("the start-up registration", BUDGET, || {
            nm.count_since(&NmCall::Took(old_name.clone()), started) == 1
        })
        .await;

        let (new_name, _filler, swapped) =
            reconnect_without_room(&bus, &shared, &sub, old, &nm).await;

        // A second shell for this user takes the identifier while this one
        // holds none.
        let other = hytte_bus::test_support::connect(&bus.address)
            .await
            .expect("connect the other shell");
        let other_name = other.unique_name().expect("a unique name").to_string();
        other
            .call_method(
                Some(NM_BUS_NAME),
                "/org/freedesktop/NetworkManager/AgentManager",
                Some("org.freedesktop.NetworkManager.AgentManager"),
                "RegisterWithCapabilities",
                &(crate::wifi_nm::NM_AGENT_IDENTIFIER, 1_u32),
            )
            .await
            .expect("the other shell registers");
        assert_eq!(nm.holder().as_deref(), Some(other_name.as_str()));
        assert!(
            swapped.elapsed() < RULE_RECHECK.first,
            "the other shell registered after the first re-check, so this test shows nothing"
        );

        // The first re-check's check is refused as already registered, and
        // checked again on the ramp, not parked.
        let refused = NmCall::Refused(new_name.clone());
        until(
            "the first re-check's check, refused as already registered",
            RULE_RECHECK.first + BUDGET,
            || nm.count_since(&refused, started) >= 1,
        )
        .await;
        until(
            "a check on the ramp after the refusal",
            Duration::from_secs(5),
            || nm.count_since(&refused, started) >= 2,
        )
        .await;

        // The other shell exits: NM drops its agent, and this one registers
        // from the ramp, well before the second re-check.
        other.close().await.expect("close the other shell");
        let fresh = NmCall::Took(new_name.clone());
        until(
            "a registration from this shell once the other left",
            Duration::from_secs(5),
            || nm.count_since(&fresh, started) == 1,
        )
        .await;
        assert!(
            swapped.elapsed() < RULE_RECHECK.first * 2,
            "registered {:?} after the reconnect: at the second re-check, not on the ramp",
            swapped.elapsed()
        );
        assert!(
            !sub.is_subscribed(),
            "the broker installed the rule on the new connection, so this test shows nothing"
        );
        assert_eq!(
            nm.unregisters(),
            [],
            "a check withdrew a registration, or something renewed"
        );
        assert_eq!(nm.holder().as_deref(), Some(new_name.as_str()));
        following.abort();
    }

    /// **#1746 review, LOW-2 (N2 to N4): the production wake still renews.**
    /// With the rule in, NM's name gaining an owner is read off the stream
    /// and asks for a renewal, through every production hop:
    /// `follow_committed`, `renew_nm_registration`, `NmAgentLive::ask` and
    /// the registrar. The scripted NM takes its name again while keeping its
    /// registry, which a restarted NM would not, so that the two kinds differ
    /// on the wire: the renewal's escalation of NM's "already registered" is
    /// `Unregister` and a second registration, and a check would send
    /// neither.
    ///
    /// **Falsification:** turn every wake into a check at any of those hops
    /// and no `Unregister` comes.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_nm_owner_change_with_the_rule_in_renews() {
        let bus = broker(1).await;
        let (nm_conn, nm) = fake_nm(&bus.address).await;
        let conn = hytte_bus::test_support::connect(&bus.address)
            .await
            .expect("connect the shell");
        let name = conn.unique_name().expect("a unique name").to_string();
        let shared = SharedConnection::for_test_system(conn);
        let sub = hytte_bus::signals_with(&shared, "org.freedesktop.DBus")
            .at_path("/org/freedesktop/DBus")
            .iface("org.freedesktop.DBus")
            .signal("NameOwnerChanged")
            .start();
        tokio::time::timeout(BUDGET, sub.subscribed())
            .await
            .expect("the broker installs the rule");

        let started = Instant::now();
        let ctx = nm_committed(&shared);
        let (following, reprobed) = spawn_following(&sub, &shared, &ctx);
        let took = NmCall::Took(name.clone());
        until("the start-up registration", BUDGET, || {
            nm.count_since(&took, started) == 1
        })
        .await;

        let retaken = Instant::now();
        nm_conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "ReleaseName",
                &(NM_BUS_NAME,),
            )
            .await
            .expect("the scripted NM releases its name");
        nm_conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "RequestName",
                &(NM_BUS_NAME, 0_u32),
            )
            .await
            .expect("the scripted NM takes its name again");

        until("the renewal's Unregister", BUDGET, || {
            nm.count_since(&NmCall::Unregister(name.clone()), retaken) == 1
        })
        .await;
        until("the renewal's second registration", BUDGET, || {
            nm.count_since(&took, retaken) == 1
        })
        .await;
        assert!(
            reprobed
                .lock()
                .expect("reprobed")
                .iter()
                .any(|(_, change)| *change == DaemonChange::Owner { nm_appeared: true }),
            "the owner change was not read off the stream"
        );
        assert!(
            sub.is_subscribed(),
            "the rule went, so this test shows nothing"
        );
        assert_eq!(nm.holder().as_deref(), Some(name.as_str()));
        following.abort();
    }
}

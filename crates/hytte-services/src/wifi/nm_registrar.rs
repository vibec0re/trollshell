//! Keeping the `NetworkManager` secret agent **registered** for as long as it
//! is exported — the half of the agent's lifetime `nm_agent` does not cover.
//!
//! Exporting the agent object and registering it with NM's `AgentManager` are
//! two separate facts with two separate owners. The export lives on our side,
//! and `hytte_bus::export_object` already re-mounts it on every reconnect of
//! the pooled system connection. The registration lives in **NM's memory**,
//! keyed to the unique name the `RegisterWithCapabilities` call arrived from,
//! and it is lost three ways nothing on our side used to notice:
//!
//! 1. **NM restarts.** Its `AgentManager` comes back empty.
//! 2. **Our system connection reconnects.** The new connection has a new
//!    unique name, and NM drops the old name's agent the moment that name
//!    leaves the bus ("agent unregistered or disappeared" in NM's log).
//! 3. **The one attempt fails** — most often because the shell started before
//!    NM was answering.
//!
//! Until this module there was exactly one `RegisterWithCapabilities`, 500 ms
//! after the export, and a failure was only `warn!`ed. Any of the three left
//! the shell deaf: NM never called `GetSecrets` again, so joining a new
//! secured network or a VPN failed with "secrets required" and no prompt,
//! until the shell was restarted. `wifi::switch_needed` deliberately keeps the
//! backend alive across an NM restart, which made (1) the common case.
//!
//! The fix is one task per NM backend commit — [`run`] — that registers on
//! start-up, retries a failure on [`REGISTER_RETRY`], and registers again
//! whenever it is woken. The wakes come from the `wifi` service's existing
//! `NameOwnerChanged` watch (NM gaining a new owner, or the subscription
//! reporting a hole, which is how a reconnect shows up there); see
//! `wifi::DaemonChange`. It is a single task with a single call site, so two
//! registrations can never be in flight at once, and the backend teardown
//! stops it and waits for it before `Unregister` — see `wifi::tear_down`.
//!
//! # Two kinds of wake (#1743)
//!
//! A wake says how to register ([`Ask`]):
//!
//! - **A renewal** ([`Ask::Renew`]) converges on "NM holds this connection's
//!   registration" whatever NM held before
//!   (`crate::wifi_nm::ensure_nm_agent_registered_via`). NM refuses a second
//!   registration under our identifier, so on that refusal the renewal sends
//!   `Unregister` and registers again. `Unregister` costs the `GetSecrets` NM
//!   has in flight with the agent: NM sends it `CancelGetSecrets` and, with
//!   no other agent, fails the request with `NoSecrets`, so a passphrase
//!   prompt open at that moment closes. The start-up registration is a
//!   renewal, and so is every wake on a healthy bus: NM gaining an owner, and
//!   a hole in the stream that no re-check came before.
//! - **A check** ([`Ask::Check`]) is one registration attempt with no
//!   escalation (`crate::wifi_nm::check_nm_agent_registered_via`), and NM's
//!   answer is the question: a registration taken fresh means NM held none
//!   for us, and "already registered" means it holds one, which is left
//!   alone. The `wifi` watch asks for one at each re-check while its
//!   `NameOwnerChanged` rule is out, and for the hole that ends such an
//!   outage (see `wifi::follow_daemon_changes`): by then NM may well hold the
//!   agent under this connection's name, and a renewal would withdraw it.
//!
//! [`answer`] reads every outcome. A check that finds NM not running goes on
//! the retry ramp, as a failed renewal does. A check nothing answered (a
//! timeout, a transient error, any refusal but "already registered") is read
//! as neither NM gone nor a fresh registration, and is not retried on the
//! ramp: the next wake, which the re-check timer sends, checks again. A check
//! never turns into a renewal by itself: the ramp retries what failed, and
//! only a wake that asks for a renewal makes one. A renewal asked for while a
//! check is pending wins, so an NM restart is never answered with only a
//! check.
//!
//! NM keys the "already registered" refusal by identifier and uid, not by
//! sender. So "held" is ours in the common case, but can also mean a stale
//! entry from this process's previous unique name, which NM drops once that
//! name leaves the bus (the next check then registers fresh), or a second
//! shell for this user, which the registrar cannot fix either way.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

use crate::retry;

/// Retry ramp for a registration NM refused or never answered.
///
/// **Unbounded**, for the reason `wifi::PROBE_RETRY` gives (#607/#613) and
/// `geoclue::RESOLVE_RETRY` repeats: a budget that runs out leaves the shell
/// deaf to NM for the rest of the session — the bug this module closes, on a
/// longer fuse. The *delay* is what is bounded, at 30 s.
///
/// Most failures never reach the ceiling, because the ramp is not the only
/// thing that ends a failure streak: a wake (NM gaining an owner, the bus
/// reconnecting) cuts any pending backoff short. What the ramp is for is the
/// failure no event announces — NM owning its name a moment before its
/// `AgentManager` answers, or the identifier still being held by a
/// registration NM has not dropped yet (see
/// `crate::wifi_nm::ensure_nm_agent_registered_via`). The floor matches
/// `wifi::PROBE_RETRY`'s, since the first of those is a start-up race of well
/// under a second.
///
/// A permanent refusal — policy denying this user an agent, or another
/// process holding our identifier — therefore costs one cheap call every 30 s
/// forever. It stays *quiet* rather than becoming a log flood via
/// [`retry::FailureLatch`]: one `warn!`, then `debug!` until it heals.
pub(crate) const REGISTER_RETRY: retry::Policy = retry::Policy {
    max_attempts: None,
    initial: Duration::from_millis(500),
    max_backoff: Duration::from_secs(30),
};

/// How long to wait before each registration attempt.
///
/// NM may call `GetSecrets` as soon as an agent registers — a request that was
/// waiting for an agent is handed to the new one — so the agent object has to
/// be mounted on the connection *before* the registration arrives from it.
/// After a reconnect the re-mount (`hytte_bus::export_object`'s epoch watch)
/// and the wake that leads here are both reactions to the same epoch bump,
/// with nothing ordering them. Waiting first is the start-up path's original
/// 500 ms, kept and applied to every attempt rather than only the first.
const REGISTER_SETTLE: Duration = Duration::from_millis(500);

/// How a wake asks the registrar to register: see the module doc's "Two
/// kinds of wake".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    /// Converge on this connection's registration whatever NM holds, through
    /// `Unregister` if NM already holds one under our identifier.
    Renew,
    /// One registration attempt with no escalation, "already registered"
    /// read as held.
    Check,
}

impl Ask {
    /// The one attempt two asks come to: a renewal if either is one. A check
    /// covers nothing a renewal does not, and an NM restart asks for the
    /// renewal.
    fn or(self, other: Self) -> Self {
        if self == Self::Renew || other == Self::Renew {
            Self::Renew
        } else {
            Self::Check
        }
    }
}

/// How the `wifi` service wakes the registrar, and which way ([`Ask`]).
///
/// A [`Notify`] for the wake, coalescing and non-blocking because
/// `notify_one` stores a permit when nobody is waiting (see
/// [`run_registrar`]). Beside it, whether any wake since the registrar last
/// read it asked for a renewal, so a renewal and a check that land during one
/// attempt cost one renewal.
#[derive(Debug, Default)]
pub(super) struct Wake {
    notify: Notify,
    renew: AtomicBool,
}

impl Wake {
    /// Ask the registrar to register again, `how`. Any number of asks during
    /// one attempt cost exactly one more, a renewal if any of them was one.
    pub(super) fn ask(&self, how: Ask) {
        if how == Ask::Renew {
            self.renew.store(true, Ordering::SeqCst);
        }
        self.notify.notify_one();
    }

    /// Wait for the next wake, and read which way it asks.
    async fn woken(&self) -> Ask {
        self.notify.notified().await;
        self.take()
    }

    /// Which way the wakes since the last read ask, clearing it.
    fn take(&self) -> Ask {
        if self.renew.swap(false, Ordering::SeqCst) {
            Ask::Renew
        } else {
            Ask::Check
        }
    }
}

/// What one registration attempt came to, as [`run_registrar`] acts on it.
/// [`answer`] reads a bus outcome into it.
#[derive(Debug)]
pub(super) enum Answer<E> {
    /// NM took the registration from this connection: a renewal that
    /// succeeded, or a check NM registered fresh because it held none for
    /// us.
    Registered,
    /// A check NM refused as already registered: it holds an agent under our
    /// identifier for this user. Left alone.
    Held,
    /// Retried on the ramp: a renewal that failed, or a check that found NM
    /// not running (the bus's no-owner answer), which takes the path a failed
    /// renewal does.
    Failed(E),
    /// A check that came back with anything else: `hytte-bus`'s own timeout,
    /// a transient error, any refusal but "already registered". It says
    /// nothing about NM's name or its registry (the call may never have
    /// reached the bus, which is what a slow reconnect does to it), so it is
    /// read as neither of the two above, and not retried on the ramp: the
    /// next wake checks again.
    Unanswered(E),
}

/// Read one attempt's bus outcome. The pure half of [`attempt_via`], pinned
/// on its own (#1743): a renewal's error is always a failure for the ramp,
/// and a check's is read by what it says.
pub(super) fn answer(
    how: Ask,
    outcome: Result<(), hytte_bus::BusError>,
) -> Answer<hytte_bus::BusError> {
    match (how, outcome) {
        (_, Ok(())) => Answer::Registered,
        (Ask::Renew, Err(e)) => Answer::Failed(e),
        (Ask::Check, Err(e)) if crate::wifi_nm::is_already_registered(&e) => Answer::Held,
        (Ask::Check, Err(e)) if e.is_no_owner() => Answer::Failed(e),
        (Ask::Check, Err(e)) => Answer::Unanswered(e),
    }
}

/// One registration attempt on `manager` (which builds each call to NM's
/// `AgentManager`), `how`, read by [`answer`]. The production registrar's
/// attempt, and the system tests' over a throwaway bus.
pub(super) async fn attempt_via<M>(how: Ask, manager: M) -> Answer<hytte_bus::BusError>
where
    M: Fn() -> hytte_bus::CallBuilder<()>,
{
    let outcome = match how {
        Ask::Renew => crate::wifi_nm::ensure_nm_agent_registered_via(manager).await,
        Ask::Check => crate::wifi_nm::check_nm_agent_registered_via(manager()).await,
    };
    answer(how, outcome)
}

/// The production registrar: [`run_over`] the real `AgentManager` on the
/// pooled system connection.
///
/// Never returns. Spawned per NM backend commit, cancelled by the backend's
/// teardown; `wake` is how the `wifi` service asks it to register again.
pub(super) async fn run(wake: Arc<Wake>) {
    run_over(
        wake,
        crate::wifi_nm::agent_manager,
        REGISTER_RETRY,
        REGISTER_SETTLE,
    )
    .await;
}

/// [`run_registrar`] with every attempt made by [`attempt_via`] on
/// `manager`: [`run`] with the connection, the ramp and the settle injected,
/// so the system tests can point it at a fake `AgentManager` on a throwaway
/// bus.
pub(super) async fn run_over<M>(
    wake: Arc<Wake>,
    manager: M,
    policy: retry::Policy,
    settle: Duration,
) where
    M: Fn() -> hytte_bus::CallBuilder<()> + Clone,
{
    run_registrar(
        wake,
        move |how| attempt_via(how, manager.clone()),
        policy,
        settle,
    )
    .await;
}

/// [`run`]'s body, with the registration attempt, the ramp and the settle
/// injected — the `geoclue::run_resolve_loop` seam, so the hermetic tests can
/// count registrations under paused time.
///
/// Registers once without being asked (the start-up registration, a
/// renewal), then parks until either the retry delay of a failed attempt
/// elapses or `wake` fires, and registers again, the way the wake asks
/// ([`Ask`]). Never returns.
///
/// **One registration in flight at a time, by construction**: this is one
/// task, and the `await` on `register` is its only call site. A wake that lands
/// while a registration is in flight is not lost either — `Notify::notify_one`
/// stores a permit when nobody is waiting, so the loop registers once more
/// after the current attempt, which is right when the wake was "NM just
/// restarted" and that attempt may have reached the old NM. Any number of
/// wakes during one attempt cost exactly one more, a renewal if any of them
/// asked for one ([`Wake::ask`]).
///
/// A retry on the ramp is made the way the failed attempt was, so a check
/// never becomes a renewal by itself. A wake that cuts the backoff short adds
/// its own [`Ask`] to it ([`Ask::or`]).
pub(super) async fn run_registrar<R, RFut, E>(
    wake: Arc<Wake>,
    register: R,
    policy: retry::Policy,
    settle: Duration,
) where
    R: Fn(Ask) -> RFut,
    RFut: Future<Output = Answer<E>>,
    E: std::fmt::Display,
{
    let mut latch = retry::FailureLatch::new();
    // 1-based and counts the attempt that produced the outcome being weighed,
    // per `retry::Policy::step`. Reset by a success, so a later failure streak
    // is priced from the bottom of the ramp.
    let mut attempt: u32 = 1;
    let mut how = Ask::Renew;

    loop {
        tokio::time::sleep(settle).await;
        // Scoped so the answer — and the error inside it — is gone before the
        // park below awaits.
        let retry_in = {
            let answer = register(how).await;
            weigh(&answer, how, policy, &mut attempt, &mut latch)
        };

        how = match retry_in {
            Some(after) => tokio::select! {
                () = wake.notify.notified() => how.or(wake.take()),
                () = tokio::time::sleep(after) => how,
            },
            None => wake.woken().await,
        };
    }
}

/// Weigh one attempt's [`Answer`]: say what it is worth saying, move the
/// failure streak on, and give the ramp's delay when there is a retry.
fn weigh<E: std::fmt::Display>(
    answer: &Answer<E>,
    how: Ask,
    policy: retry::Policy,
    attempt: &mut u32,
    latch: &mut retry::FailureLatch,
) -> Option<Duration> {
    match answer {
        Answer::Registered | Answer::Held => {
            let held = matches!(answer, Answer::Held);
            log_registered(held, how, latch.record(true), attempt.saturating_sub(1));
            *attempt = 1;
            None
        }
        Answer::Failed(error) => {
            let verdict = policy.step(&Err::<(), _>(error), *attempt);
            log_failed(error, latch.record(false), *attempt, verdict);
            if let retry::Step::Retry { after } = verdict {
                *attempt = attempt.saturating_add(1);
                Some(after)
            } else {
                // `GiveUp` is unreachable under the unbounded
                // `REGISTER_RETRY`; a bounded policy parks until the next
                // wake, with a fresh budget.
                *attempt = 1;
                None
            }
        }
        Answer::Unanswered(error) => {
            log_unanswered(error, latch.record(false), *attempt);
            *attempt = attempt.saturating_add(1);
            None
        }
    }
}

/// What an attempt that left NM holding an agent under our identifier is
/// worth saying, given the ones before it: `held` when a check found it so.
///
/// A registration is always an `info!` — it is rare (start-up, NM restarts,
/// reconnects) and it is the line a reader looks for after restarting NM. A
/// check NM took fresh says so, since it means NM held no agent for this
/// shell until then. A check NM answered as held says nothing above `debug!`
/// unless it ends a failure streak. A failure streak is latched the way
/// `geoclue::log_no_location` latches its own: one `warn!` naming what it
/// costs and that it will not repeat, `debug!` for as long as nothing
/// changes, and an `info!` retraction when it heals.
fn log_registered(held: bool, how: Ask, report: retry::Report, failed_attempts: u32) {
    let recovered = report == retry::Report::Recovered;
    match (held, how, recovered) {
        (true, _, true) => tracing::info!(
            failed_attempts,
            "wifi_nm: NM holds a secret agent under this shell's identifier, after earlier \
             registration attempts failed"
        ),
        (true, _, false) => tracing::debug!(
            "wifi_nm: NM already holds a secret agent under this shell's identifier; leaving it \
             alone"
        ),
        (false, Ask::Renew, true) => tracing::info!(
            failed_attempts,
            "wifi_nm: secret agent registered with NM after earlier attempts failed"
        ),
        (false, Ask::Renew, false) => tracing::info!("wifi_nm: secret agent registered with NM"),
        (false, Ask::Check, true) => tracing::info!(
            failed_attempts,
            "wifi_nm: secret agent registered with NM by a check, after earlier attempts failed: \
             NM held none for this shell"
        ),
        (false, Ask::Check, false) => tracing::info!(
            "wifi_nm: secret agent registered with NM by a check: NM held none for this shell"
        ),
    }
}

/// What a failed attempt bound for the ramp is worth saying: the latch's
/// `warn!` once, then `debug!`.
fn log_failed<E: std::fmt::Display>(
    error: &E,
    report: retry::Report,
    attempt: u32,
    verdict: retry::Step,
) {
    let retry_in_secs = match verdict {
        retry::Step::Retry { after } => after.as_secs_f64(),
        retry::Step::Proceed | retry::Step::GiveUp => 0.0,
    };
    if report == retry::Report::Opened {
        tracing::warn!(
            attempt,
            retry_in_secs,
            %error,
            "wifi_nm: secret agent registration failed — NM will not ask this shell for Wi-Fi or \
             VPN secrets until it succeeds. Retrying with backoff, and again whenever NM restarts \
             or the system bus reconnects; this line does not repeat while the failure does"
        );
    } else {
        tracing::debug!(
            attempt,
            retry_in_secs,
            %error,
            "wifi_nm: secret agent registration still failing"
        );
    }
}

/// What an unanswered check is worth saying: the latch's `warn!` once, then
/// `debug!`.
fn log_unanswered<E: std::fmt::Display>(error: &E, report: retry::Report, attempt: u32) {
    if report == retry::Report::Opened {
        tracing::warn!(
            attempt,
            %error,
            "wifi_nm: a check of the secret agent's registration with NM went unanswered — if NM \
             has lost the registration, it will not ask this shell for Wi-Fi or VPN secrets until \
             a later check or renewal makes it. Checking again at the next re-check; this line \
             does not repeat while the failure does"
        );
    } else {
        tracing::debug!(
            attempt,
            %error,
            "wifi_nm: a check of the secret agent's registration with NM is still unanswered"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Answer, Arc, Ask, Duration, Wake, answer, retry, run_registrar};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU32, Ordering};

    // Everything here drives `run_registrar` directly under paused time: no
    // NM, no bus, and the sleeps cost no wall clock. The `nm_agent` system
    // tests and `wifi::rule_lost_real_bus` cover the same loop over a real
    // `dbus-daemon` against a fake `AgentManager`.

    /// The test ramp: the same *shape* as `REGISTER_RETRY` (unbounded,
    /// doubling, capped). Deliberately not the shipped constant — tuning that
    /// must not redden these, and `retry.rs`'s `every_shipped_policy_*` tests
    /// own the real numbers.
    const FAST_RETRY: retry::Policy = retry::Policy {
        max_attempts: None,
        initial: Duration::from_millis(100),
        max_backoff: Duration::from_millis(400),
    };

    /// A ramp whose first retry is an hour away, so any attempt that happens
    /// sooner was caused by a wake and not by the backoff.
    const GLACIAL_RETRY: retry::Policy = retry::Policy {
        max_attempts: None,
        initial: Duration::from_hours(1),
        max_backoff: Duration::from_hours(1),
    };

    const SETTLE: Duration = Duration::from_millis(10);

    /// A registration that fails for its first `failures` calls and succeeds
    /// after, counting every call.
    fn failing_then_ok(
        calls: &Arc<AtomicU32>,
        failures: u32,
    ) -> impl Fn(Ask) -> std::future::Ready<Answer<&'static str>> + use<> {
        let calls = calls.clone();
        move |_| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if n < failures {
                Answer::Failed("NetworkManager is not answering")
            } else {
                Answer::Registered
            })
        }
    }

    /// Poll `calls` until it reaches `n`, under paused time (each sleep lets
    /// the registrar's own timers fire). Panics if it never does.
    async fn until_calls(calls: &AtomicU32, n: u32) {
        for _ in 0..10_000 {
            if calls.load(Ordering::SeqCst) >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!(
            "the registrar made {} registrations, never reached {n}",
            calls.load(Ordering::SeqCst)
        );
    }

    /// The start-up registration needs no wake, and is a renewal — and after
    /// it succeeds the loop parks, rather than polling NM.
    ///
    /// Falsify by making the loop wait on the wake *before* its first attempt:
    /// this reads 0.
    #[tokio::test(start_paused = true)]
    async fn registers_once_on_start_and_then_parks() {
        let attempts = scripted(Vec::new(), Vec::new(), FAST_RETRY, Duration::from_hours(6)).await;
        assert_eq!(attempts, [(10, Ask::Renew)]);
    }

    /// The third way the agent went deaf: the one start-up attempt failed (NM
    /// not up yet) and nothing ever tried again. Now a failure is retried on
    /// the ramp until it succeeds, and the loop parks once it has.
    ///
    /// Falsify by parking on the wake whatever `step` said (the pre-fix
    /// single attempt): this reads 1.
    #[tokio::test(start_paused = true)]
    async fn a_failed_registration_is_retried_until_it_succeeds() {
        let calls = Arc::new(AtomicU32::new(0));
        let _ = tokio::time::timeout(
            Duration::from_hours(6),
            run_registrar(
                Arc::new(Wake::default()),
                failing_then_ok(&calls, 3),
                FAST_RETRY,
                SETTLE,
            ),
        )
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "three failures, one success, and then nothing more for six hours"
        );
    }

    /// A wake after a successful registration — NM restarted, the bus
    /// reconnected — registers again. This is the first two ways the agent
    /// went deaf.
    #[tokio::test(start_paused = true)]
    async fn a_wake_registers_again() {
        let calls = Arc::new(AtomicU32::new(0));
        let wake = Arc::new(Wake::default());
        let task = tokio::spawn(run_registrar(
            wake.clone(),
            failing_then_ok(&calls, 0),
            FAST_RETRY,
            SETTLE,
        ));

        until_calls(&calls, 1).await;
        // Long after the start-up registration, with nothing pending.
        tokio::time::sleep(Duration::from_hours(1)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        wake.ask(Ask::Renew);
        until_calls(&calls, 2).await;
        tokio::time::sleep(Duration::from_hours(1)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one wake, one renewal — then parked again"
        );
        task.abort();
    }

    /// A wake cuts a pending backoff short: NM appearing is exactly the moment
    /// a registration that failed because NM was absent can succeed, and
    /// waiting out the ramp would leave the agent deaf for no reason.
    ///
    /// Falsify by dropping the `wake.notified()` arm of the retry `select!`:
    /// the second attempt waits the full hour and this times out.
    #[tokio::test(start_paused = true)]
    async fn a_wake_cuts_a_backoff_short() {
        let calls = Arc::new(AtomicU32::new(0));
        let wake = Arc::new(Wake::default());
        let task = tokio::spawn(run_registrar(
            wake.clone(),
            failing_then_ok(&calls, 1),
            GLACIAL_RETRY,
            SETTLE,
        ));

        until_calls(&calls, 1).await;
        let woken_at = tokio::time::Instant::now();
        wake.ask(Ask::Renew);
        until_calls(&calls, 2).await;
        assert!(
            woken_at.elapsed() < Duration::from_secs(1),
            "the retry after a wake waited {:?} — the backoff, not the wake, drove it",
            woken_at.elapsed()
        );
        task.abort();
    }

    /// However many wakes land while a registration is in flight, they cost
    /// exactly one more registration, and never a concurrent one — the "do
    /// not register twice at once" half of the fix. Checks and a renewal
    /// among them come to one renewal: the check covers nothing the renewal
    /// does not.
    ///
    /// Falsify by spawning each registration instead of awaiting it: the
    /// in-flight high-water mark reads above 1. Drop the renewal flag
    /// (`Wake::ask` storing nothing) and the one more is a check.
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_wakes_during_a_registration_costs_one_more_and_never_overlaps() {
        let asks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let in_flight = Arc::new(AtomicU32::new(0));
        let high_water = Arc::new(AtomicU32::new(0));
        let wake = Arc::new(Wake::default());

        let register = {
            let (asks, in_flight, high_water) =
                (asks.clone(), in_flight.clone(), high_water.clone());
            move |how| {
                let (asks, in_flight, high_water) =
                    (asks.clone(), in_flight.clone(), high_water.clone());
                async move {
                    asks.lock().expect("asks").push(how);
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    high_water.fetch_max(now, Ordering::SeqCst);
                    // A slow NM: the round trip is long enough for the burst
                    // below to land inside it.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Answer::<&'static str>::Registered
                }
            }
        };
        let task = tokio::spawn(run_registrar(wake.clone(), register, FAST_RETRY, SETTLE));

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            *asks.lock().expect("asks"),
            [Ask::Renew],
            "the start-up one"
        );
        for how in [Ask::Check, Ask::Check, Ask::Renew, Ask::Check, Ask::Check] {
            wake.ask(how);
        }
        tokio::time::sleep(Duration::from_hours(1)).await;

        assert_eq!(
            *asks.lock().expect("asks"),
            [Ask::Renew, Ask::Renew],
            "five wakes during one registration must coalesce into one renewal"
        );
        assert_eq!(high_water.load(Ordering::SeqCst), 1);
        task.abort();
    }

    // ── Checks (#1743) ───────────────────────────────────────────────────────
    //
    // `run_registrar` over a scripted `AgentManager` whose answers are the
    // bus's, read by the production `answer`, so these see what the
    // classification does to the loop, not only what it returns.

    /// NM's refusal of a registration under an identifier it already holds
    /// for this user, as `hytte-bus` hands it over: NM 1.58.1's literals
    /// (`nm-agent-manager.c:474-481`), spelled out rather than borrowed from
    /// `wifi_nm`, so a change there cannot move this along with it.
    fn already_registered() -> hytte_bus::BusError {
        hytte_bus::BusError::Permanent {
            reason: "An agent with this ID is already registered for this user.".to_owned(),
            dbus_name: Some(
                "org.freedesktop.NetworkManager.AgentManager.PermissionDenied".to_owned(),
            ),
        }
    }

    /// An error answer named `name`, as `hytte-bus` hands one over.
    fn refused(name: &str) -> hytte_bus::BusError {
        hytte_bus::BusError::Permanent {
            reason: name.rsplit('.').next().unwrap_or(name).to_owned(),
            dbus_name: Some(name.to_owned()),
        }
    }

    /// The bus's answer for a name nobody owns, to a call sent
    /// `no_auto_start()`: NM is not running.
    fn no_nm() -> hytte_bus::BusError {
        refused("org.freedesktop.DBus.Error.NameHasNoOwner")
    }

    /// `hytte-bus`'s own deadline: what a call answers when the pool could not
    /// get it a connection in time.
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

    /// Milliseconds since `started`.
    fn ms(started: tokio::time::Instant) -> u64 {
        u64::try_from(started.elapsed().as_millis()).expect("a test runs for less than an age")
    }

    /// Run [`run_registrar`] for `budget` of paused time, its attempts
    /// answered from `outcomes` in order and read by the production
    /// [`answer`], and `asks` sent to its wake at the given milliseconds.
    /// Once `outcomes` runs out, NM holds our agent: a renewal succeeds (its
    /// `Unregister` and second register, in production) and a check is
    /// refused as already registered. Returns each attempt, by the
    /// millisecond it was made and how.
    async fn scripted(
        outcomes: Vec<Result<(), hytte_bus::BusError>>,
        asks: Vec<(u64, Ask)>,
        policy: retry::Policy,
        budget: Duration,
    ) -> Vec<(u64, Ask)> {
        let started = tokio::time::Instant::now();
        let wake = Arc::new(Wake::default());
        let outcomes = RefCell::new(VecDeque::from(outcomes));
        let attempts = RefCell::new(Vec::new());
        let registrar = run_registrar(
            wake.clone(),
            |how| {
                attempts.borrow_mut().push((ms(started), how));
                let outcome = outcomes
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| match how {
                        Ask::Renew => Ok(()),
                        Ask::Check => Err(already_registered()),
                    });
                std::future::ready(answer(how, outcome))
            },
            policy,
            SETTLE,
        );
        let play = async {
            for (at, how) in asks {
                tokio::time::sleep_until(started + Duration::from_millis(at)).await;
                wake.ask(how);
            }
            std::future::pending::<()>().await;
        };
        let _ = tokio::time::timeout(budget, futures_util::future::join(registrar, play)).await;
        attempts.into_inner()
    }

    /// How many lines at `level` contain `needle`.
    fn said(
        captured: &hytte_config::test_support::Captured,
        level: tracing::Level,
        needle: &str,
    ) -> usize {
        captured
            .messages_at(level)
            .iter()
            .filter(|m| m.contains(needle))
            .count()
    }

    /// **A check NM answers as held does nothing more**: no second attempt,
    /// no retry, and no line above `debug!`. That is the whole point of a
    /// check: a renewal would have withdrawn the registration NM holds, and
    /// with it any passphrase prompt open on it.
    ///
    /// **Falsification:** read "already registered" as a failure (to the
    /// ramp) and the record gains retries; read it as fresh and it logs a
    /// registration.
    #[tokio::test(start_paused = true)]
    async fn a_check_nm_answers_as_held_does_nothing_more() {
        let (captured, guard) = hytte_config::test_support::capture();
        let attempts = scripted(
            vec![Ok(()), Err(already_registered())],
            vec![(10_000, Ask::Check)],
            FAST_RETRY,
            Duration::from_hours(1),
        )
        .await;
        drop(guard);
        assert_eq!(attempts, [(10, Ask::Renew), (10_010, Ask::Check)]);
        assert_eq!(
            captured.messages_at(tracing::Level::INFO),
            ["wifi_nm: secret agent registered with NM"],
            "only the start-up registration says anything"
        );
        assert!(captured.warnings().is_empty(), "{:?}", captured.warnings());
    }

    /// **A check NM takes fresh says so once**: NM held no agent for this
    /// shell, which is what a re-check is there to find. The checks after
    /// it are refused as held, and say nothing more.
    ///
    /// **Falsification:** log "registered" for a held answer and the count
    /// reads 3.
    #[tokio::test(start_paused = true)]
    async fn a_check_nm_takes_fresh_logs_at_info_once() {
        let (captured, guard) = hytte_config::test_support::capture();
        let attempts = scripted(
            vec![Ok(()), Ok(())],
            vec![
                (10_000, Ask::Check),
                (20_000, Ask::Check),
                (30_000, Ask::Check),
            ],
            FAST_RETRY,
            Duration::from_hours(1),
        )
        .await;
        drop(guard);
        assert_eq!(
            attempts,
            [
                (10, Ask::Renew),
                (10_010, Ask::Check),
                (20_010, Ask::Check),
                (30_010, Ask::Check)
            ]
        );
        assert_eq!(
            said(
                &captured,
                tracing::Level::INFO,
                "registered with NM by a check"
            ),
            1
        );
        assert_eq!(said(&captured, tracing::Level::INFO, "registered"), 2);
        assert!(captured.warnings().is_empty(), "{:?}", captured.warnings());
    }

    /// **A check that finds NM not running takes the existing path**: the
    /// ramp, with the registrar's own `warn!` once and its retraction when
    /// NM is back, as a failed renewal does. Its retries stay checks: a check
    /// never becomes a renewal by itself.
    ///
    /// **Falsification:** read NM gone as unanswered and the ramp's retries
    /// never come; retry a check as a renewal and the record says so.
    #[tokio::test(start_paused = true)]
    async fn a_check_that_finds_nm_gone_is_retried_on_the_ramp_as_a_check() {
        let (captured, guard) = hytte_config::test_support::capture();
        let attempts = scripted(
            vec![Ok(()), Err(no_nm()), Err(no_nm()), Ok(())],
            vec![(10_000, Ask::Check)],
            FAST_RETRY,
            Duration::from_hours(1),
        )
        .await;
        drop(guard);
        // The ramp's 100 ms then 200 ms, each after the 10 ms settle.
        assert_eq!(
            attempts,
            [
                (10, Ask::Renew),
                (10_010, Ask::Check),
                (10_120, Ask::Check),
                (10_330, Ask::Check)
            ]
        );
        assert_eq!(
            said(&captured, tracing::Level::WARN, "registration failed"),
            1
        );
        assert_eq!(captured.warnings().len(), 1, "{:?}", captured.warnings());
        assert_eq!(
            said(
                &captured,
                tracing::Level::INFO,
                "by a check, after earlier attempts failed"
            ),
            1
        );
    }

    /// **A check nothing answered is checked again at the next wake**, not
    /// on the ramp: `hytte-bus`'s own timeout, a transient error and any
    /// other refusal say nothing about NM, and the re-check timer sends the
    /// next wake. It warns once, and the check that registers retracts it.
    ///
    /// **Falsification:** read a timeout or a transient error as NM gone and
    /// the ramp retries it at once; read it as fresh and it logs a
    /// registration and no warning.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_check_is_checked_again_at_the_next_wake() {
        let (captured, guard) = hytte_config::test_support::capture();
        let attempts = scripted(
            vec![
                Ok(()),
                Err(timed_out()),
                Err(transient()),
                Err(refused("org.freedesktop.DBus.Error.AccessDenied")),
                Ok(()),
            ],
            vec![
                (10_000, Ask::Check),
                (20_000, Ask::Check),
                (30_000, Ask::Check),
                (90_000, Ask::Check),
            ],
            FAST_RETRY,
            Duration::from_hours(1),
        )
        .await;
        drop(guard);
        assert_eq!(
            attempts,
            [
                (10, Ask::Renew),
                (10_010, Ask::Check),
                (20_010, Ask::Check),
                (30_010, Ask::Check),
                (90_010, Ask::Check)
            ]
        );
        assert_eq!(said(&captured, tracing::Level::WARN, "went unanswered"), 1);
        assert_eq!(captured.warnings().len(), 1, "{:?}", captured.warnings());
        assert_eq!(
            said(
                &captured,
                tracing::Level::INFO,
                "by a check, after earlier attempts failed"
            ),
            1
        );
    }

    /// A renewal asked for while a check is on the ramp wins: an NM that
    /// restarts while a check is waiting out its backoff gets the renewal it
    /// asked for. The check's own retry stays a check.
    ///
    /// **Falsification:** make a woken retry the way the failed attempt was
    /// (drop `Ask::or`) and the 20 s attempt is a check.
    #[tokio::test(start_paused = true)]
    async fn a_renewal_cuts_a_checks_backoff_short_as_a_renewal() {
        let attempts = scripted(
            vec![Ok(()), Err(no_nm()), Ok(())],
            vec![(10_000, Ask::Check), (20_000, Ask::Renew)],
            GLACIAL_RETRY,
            Duration::from_mins(30),
        )
        .await;
        assert_eq!(
            attempts,
            [(10, Ask::Renew), (10_010, Ask::Check), (20_010, Ask::Renew)]
        );
    }

    /// **#1743, the classification.** Every outcome of an attempt, read by
    /// [`answer`]. A renewal's error always goes to the ramp:
    /// `ensure_nm_agent_registered_via` has already escalated an "already
    /// registered" by then. A check's is read by what it says: "already
    /// registered" is held, the bus's no-owner answer is NM gone (the ramp,
    /// as a failed renewal), and everything else is unanswered, which must
    /// read as neither NM gone nor fresh.
    ///
    /// **Falsification:** read "already registered" as fresh, or a timeout
    /// or a transient error as NM gone, and its row fails.
    #[test]
    fn every_answer_is_read_by_what_it_says() {
        /// What a row expects, by name.
        fn read(answer: &Answer<hytte_bus::BusError>) -> &'static str {
            match answer {
                Answer::Registered => "registered",
                Answer::Held => "held",
                Answer::Failed(_) => "ramp",
                Answer::Unanswered(_) => "unanswered",
            }
        }
        type Row = (
            &'static str,
            Ask,
            Result<(), hytte_bus::BusError>,
            &'static str,
        );
        let rows: [Row; 15] = [
            ("a renewal NM took", Ask::Renew, Ok(()), "registered"),
            (
                "a renewal still refused after its escalation",
                Ask::Renew,
                Err(already_registered()),
                "ramp",
            ),
            ("a renewal with NM gone", Ask::Renew, Err(no_nm()), "ramp"),
            ("a renewal timed out", Ask::Renew, Err(timed_out()), "ramp"),
            (
                "a check NM took: registered fresh",
                Ask::Check,
                Ok(()),
                "registered",
            ),
            (
                "a check NM refused as already registered: held",
                Ask::Check,
                Err(already_registered()),
                "held",
            ),
            ("a check with NM gone", Ask::Check, Err(no_nm()), "ramp"),
            (
                "a check with NM gone, from a bus that words it so",
                Ask::Check,
                Err(refused("org.freedesktop.DBus.Error.ServiceUnknown")),
                "ramp",
            ),
            (
                "a check hytte-bus's deadline ended",
                Ask::Check,
                Err(timed_out()),
                "unanswered",
            ),
            (
                "a transient check",
                Ask::Check,
                Err(transient()),
                "unanswered",
            ),
            (
                "a check NM exited under",
                Ask::Check,
                Err(refused("org.freedesktop.DBus.Error.NoReply")),
                "unanswered",
            ),
            (
                "a check policy refused",
                Ask::Check,
                Err(refused("org.freedesktop.DBus.Error.AccessDenied")),
                "unanswered",
            ),
            (
                "a check NM refused for want of a uid",
                Ask::Check,
                Err(hytte_bus::BusError::Permanent {
                    reason: "Unable to determine request UID.".to_owned(),
                    dbus_name: Some(
                        "org.freedesktop.NetworkManager.AgentManager.PermissionDenied".to_owned(),
                    ),
                }),
                "unanswered",
            ),
            (
                "NM's message under another name",
                Ask::Check,
                Err(hytte_bus::BusError::Permanent {
                    reason: "An agent with this ID is already registered for this user.".to_owned(),
                    dbus_name: Some("org.freedesktop.DBus.Error.AccessDenied".to_owned()),
                }),
                "unanswered",
            ),
            (
                "a check whose AgentManager is not up yet",
                Ask::Check,
                Err(refused("org.freedesktop.DBus.Error.UnknownObject")),
                "unanswered",
            ),
        ];
        for (what, how, outcome, expected) in rows {
            assert_eq!(read(&answer(how, outcome)), expected, "{what}");
        }
    }
}

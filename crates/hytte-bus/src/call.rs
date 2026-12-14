//! Primitive #3 — one-shot D-Bus method call.
//!
//! See spec section 3.3.

use crate::connection::SharedConnection;
use crate::error::{BusError, reply_error};
use futures_signals::signal::SignalExt;
use futures_util::StreamExt;
use serde::{Serialize, de::DeserializeOwned};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use zbus::Type;

/// A leased file descriptor returned by a D-Bus method whose reply carries a
/// `UNIX_FD` (`h`), wrapping an owned [`std::os::fd::OwnedFd`].
///
/// The fd stays open for exactly as long as this guard is alive; dropping it
/// closes the fd. For resources whose lifetime *is* an open fd — most notably a
/// logind inhibitor from `org.freedesktop.login1.Manager.Inhibit` — that drop
/// **releases** the resource. Store the lease wherever the hold should persist
/// (e.g. a service's `Handles`) and drop it to release.
///
/// Obtained from [`CallBuilder::call_fd`]. The fd is `dup`'d out of the reply
/// message, so it is fully independent of the D-Bus call machinery and remains
/// valid after that call resolves.
#[derive(Debug)]
#[must_use = "dropping the FdLease closes the fd, releasing the underlying \
              resource (e.g. a logind inhibitor)"]
pub struct FdLease {
    fd: std::os::fd::OwnedFd,
}

impl FdLease {
    /// Consume the lease and hand back the raw [`std::os::fd::OwnedFd`].
    ///
    /// The fd remains open; the caller takes over responsibility for keeping it
    /// alive (and, eventually, closing it). The lease's `drop`-releases-the-fd
    /// contract no longer applies once the fd has been extracted.
    #[must_use]
    pub fn into_inner(self) -> std::os::fd::OwnedFd {
        self.fd
    }
}

impl std::os::fd::AsFd for FdLease {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.fd)
    }
}

impl std::os::fd::AsRawFd for FdLease {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        std::os::fd::AsRawFd::as_raw_fd(&self.fd)
    }
}

/// Retry behavior on transient bus failure (the bus was mid-reconnect when
/// the call landed).
#[derive(Clone, Copy, Debug)]
pub enum RetryPolicy {
    /// Never retry; surface `BusError::Transient` immediately.
    Never,
    /// Retry once after the supervisor re-establishes the connection.
    /// This is the default — the only legitimate transient on a local bus.
    Once,
    /// Exponential backoff, on the crate's shared 250 ms → 30 s ramp
    /// (`backoff::delay_for`).
    ///
    /// `max_attempts` is the number of **calls issued**, counting the first —
    /// so `max_attempts: 1` never retries and `max_attempts: 3` makes at most
    /// three calls with two sleeps between them. Until #1173 it issued
    /// `max_attempts + 1`, because the loop started its counter after the first
    /// call had already been made and then made one more on the iteration that
    /// hit the bound.
    Backoff { max_attempts: u32 },
}

/// Builder for a one-shot D-Bus method call.
pub struct CallBuilder<A> {
    shared: SharedConnection,
    destination: String,
    path: String,
    iface: String,
    method: String,
    args: A,
    timeout: Duration,
    retry: RetryPolicy,
    auto_start: bool,
}

/// Owned version of `CallBuilder` used internally for `fire_and_forget` spawning.
/// Holds `SharedConnection` by value (cheap — it's an Arc clone) so it can be
/// sent across a `'static` future boundary.
struct OwnedCall<A> {
    shared: SharedConnection,
    destination: String,
    path: String,
    iface: String,
    method: String,
    args: A,
    timeout: Duration,
    retry: RetryPolicy,
    /// `false` sends the call with `NO_AUTO_START` ([`CallBuilder::no_auto_start`]).
    auto_start: bool,
}

impl<A> OwnedCall<A>
where
    A: Serialize + Type + Clone,
{
    async fn do_call<R>(&self) -> Result<R, BusError>
    where
        R: DeserializeOwned + Type,
    {
        // One budget for the whole attempt: getting the pooled connection,
        // building the proxy and the call itself. Until #1658 the deadline
        // wrapped only the call, so a caller queued behind the pool's lock
        // waited for it with no bound (`with_conn_within` has why that wait
        // can be indefinite).
        //
        // Set once the pool hands over the connection, so the journal can say
        // which stage a deadline ran out in: the `Timeout` reads the same
        // either way, and "never got the connection" points at a wedged pool,
        // not at a slow peer.
        let got_connection = AtomicBool::new(false);
        let answered = self
            .shared
            .with_conn_within(self.timeout, |conn| {
                got_connection.store(true, Ordering::Relaxed);
                let dest = self.destination.clone();
                let path = self.path.clone();
                let iface = self.iface.clone();
                let method = self.method.clone();
                let args = self.args.clone();
                let auto_start = self.auto_start;
                async move {
                    let proxy =
                        zbus::Proxy::new(&conn, dest.as_str(), path.as_str(), iface.as_str())
                            .await?;
                    let answered = if auto_start {
                        proxy.call::<_, _, R>(method.as_str(), &args).await
                    } else {
                        // `call_with_flags` answers `None` only for a call
                        // sent with `NO_REPLY_EXPECTED`, which this one is not.
                        proxy
                            .call_with_flags::<_, _, R>(
                                method.as_str(),
                                zbus::proxy::MethodFlags::NO_AUTO_START,
                                &args,
                            )
                            .await
                            .and_then(|reply| reply.ok_or(zbus::Error::InvalidReply))
                    };
                    // Before the pool's tail sees it: an `fdo`-named error
                    // reply must neither lose its name nor, as `Disconnected`,
                    // read as a lost connection (#1469).
                    answered.map_err(reply_error)
                }
            })
            .await?;
        // The deadline is not a zbus error, so it does not travel as one: it
        // leaves `with_conn_within` as `Ok(Err(elapsed))` and becomes
        // `BusError::Timeout` here. Until #1551 it was a
        // `zbus::Error::Failure("call timeout")`, which callers could only
        // recognise by that string. It never counted as a lost connection
        // either way.
        answered.map_err(|_elapsed| {
            tracing::debug!(
                destination = %self.destination,
                method = %self.method,
                got_connection = got_connection.load(Ordering::Relaxed),
                "call ran out of its deadline",
            );
            BusError::call_timeout()
        })
    }

    async fn execute<R>(self) -> Result<R, BusError>
    where
        R: DeserializeOwned + Type + 'static,
        A: Send + Sync + 'static,
    {
        // The epoch the first attempt is issued under, read *before* it is
        // issued. Read after the failure instead, it misses a reconnect that
        // completed while the attempt was in flight; see `wait_for_reconnect`.
        let issued_at = self.shared.epoch();
        let attempt_one = self.do_call::<R>().await;
        match (attempt_one, self.retry) {
            (Ok(r), _) => Ok(r),
            (Err(e), RetryPolicy::Never) => Err(e),
            (Err(e), _) if !e.is_transient() => Err(e),
            (Err(_), RetryPolicy::Once) => {
                // Wait for the supervisor to re-establish the connection (epoch
                // advances) before retrying. This avoids an immediate second
                // attempt that would also fail if the supervisor hasn't reconnected.
                wait_for_reconnect(&self.shared, issued_at, self.timeout).await;
                self.do_call::<R>().await
            }
            (Err(e), RetryPolicy::Backoff { max_attempts }) => {
                retry_with_backoff(e, max_attempts, || self.do_call::<R>()).await
            }
        }
    }
}

/// Entry point for constructing a one-shot D-Bus method call.
///
/// # Example
/// ```ignore
/// let names: Vec<String> = call_with(&shared, "org.freedesktop.DBus")
///     .at_path("/org/freedesktop/DBus")
///     .iface("org.freedesktop.DBus")
///     .method("ListNames")
///     .args(())
///     .send()
///     .await?;
/// ```
#[doc(hidden)]
#[must_use]
pub fn call_with(shared: &SharedConnection, destination: impl Into<String>) -> CallBuilder<()> {
    CallBuilder {
        shared: shared.clone(),
        destination: destination.into(),
        path: String::new(),
        iface: String::new(),
        method: String::new(),
        args: (),
        timeout: Duration::from_secs(25),
        retry: RetryPolicy::Once,
        auto_start: true,
    }
}

impl<A> CallBuilder<A> {
    /// Set the object path.
    #[must_use]
    pub fn at_path(mut self, p: impl Into<String>) -> Self {
        self.path = p.into();
        self
    }

    /// Set the D-Bus interface name.
    #[must_use]
    pub fn iface(mut self, i: impl Into<String>) -> Self {
        self.iface = i.into();
        self
    }

    /// Set the method name.
    #[must_use]
    pub fn method(mut self, m: impl Into<String>) -> Self {
        self.method = m.into();
        self
    }

    /// Override the call timeout (default: 25 s). A call that gets no reply
    /// within it returns [`BusError::Timeout`], which no [`RetryPolicy`]
    /// retries.
    ///
    /// It is one budget for the whole attempt: the time spent getting the
    /// pooled connection counts against it as well as the wait for the reply
    /// (#1658), so a [`BusError::Timeout`] may also mean the call was never
    /// sent. A retry after a lost connection is a new attempt with a budget
    /// of its own.
    ///
    /// The cleanup after a lost connection is not under the deadline. A call
    /// whose connection fails under it clears that connection and wakes the
    /// supervisor before it answers, and waits for the pool's lock to do so
    /// however long that takes: cancelling it would leave the dead connection
    /// cached and turn a [`BusError::Transient`], which
    /// [`RetryPolicy::Once`] retries, into a `Timeout`, which nothing retries.
    #[must_use]
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = d;
        self
    }

    /// Override the retry policy (default: `RetryPolicy::Once`).
    #[must_use]
    pub fn retry(mut self, r: RetryPolicy) -> Self {
        self.retry = r;
        self
    }

    /// Send the call with the `NO_AUTO_START` flag: if the destination name
    /// has no owner, the bus answers with an error instead of
    /// D-Bus-activating the service that ships it (#1551).
    ///
    /// Without it, a call to an unowned well-known name starts the daemon
    /// behind it: on a system bus that is the activation file's
    /// `SystemdService`, e.g. `bluetooth.service` for `org.bluez`. That is
    /// right for a call a user asked for. It is wrong for one a watch sends
    /// on its own, such as a re-read the daemon's own exit can race: the call
    /// lands just after the daemon has gone and brings it back, undoing the
    /// user's `systemctl stop`.
    ///
    /// With the flag, that call fails as a [`BusError::Permanent`] whose
    /// `dbus_name` is `org.freedesktop.DBus.Error.NameHasNoOwner`. Both
    /// brokers answer that, measured: `dbus-daemon`, and `dbus-broker` 37 for
    /// an activatable and a non-activatable name alike (#1651 review).
    /// `org.freedesktop.DBus.Error.ServiceUnknown` is what the same call gets
    /// *without* the flag when the name is not activatable, so a caller that
    /// means "nobody owns it" may as well accept both, as `bluetooth`'s fold
    /// does. Either is the bus's own answer and says nothing about the object
    /// or method called, so a caller must not read it as one. A name that has
    /// an owner is called as without the flag. The flag holds on every
    /// attempt, the [`RetryPolicy::Once`] and [`RetryPolicy::Backoff`]
    /// retries after a lost connection included. The default is off: a call
    /// auto-starts, as D-Bus specifies. `tests/call.rs` pins these cases
    /// against a broker that counts its activations.
    #[must_use]
    pub fn no_auto_start(mut self) -> Self {
        self.auto_start = false;
        self
    }

    /// Set the call arguments, changing the type parameter.
    #[must_use]
    pub fn args<NewA>(self, args: NewA) -> CallBuilder<NewA>
    where
        NewA: Serialize + Type,
    {
        CallBuilder {
            shared: self.shared,
            destination: self.destination,
            path: self.path,
            iface: self.iface,
            method: self.method,
            args,
            timeout: self.timeout,
            retry: self.retry,
            auto_start: self.auto_start,
        }
    }

    /// Convert this builder into an owned call.
    fn into_owned(self) -> OwnedCall<A> {
        OwnedCall {
            shared: self.shared,
            destination: self.destination,
            path: self.path,
            iface: self.iface,
            method: self.method,
            args: self.args,
            timeout: self.timeout,
            retry: self.retry,
            auto_start: self.auto_start,
        }
    }
}

impl<A> CallBuilder<A>
where
    A: Serialize + Type + Send + Sync + Clone + 'static,
{
    /// Execute the call. Returns the deserialized reply, or a `BusError`.
    pub async fn send<R>(self) -> Result<R, BusError>
    where
        R: DeserializeOwned + Type + 'static,
    {
        self.into_owned().execute::<R>().await
    }

    /// Execute a method whose reply carries a single `UNIX_FD` (`h`) and take
    /// **ownership** of that fd, returning it as an [`FdLease`].
    ///
    /// The canonical use is a logind inhibitor:
    /// `org.freedesktop.login1.Manager.Inhibit(what, who, why, mode)` returns an
    /// fd whose open-ness *is* the lock — the inhibition lasts exactly as long
    /// as the returned [`FdLease`] is alive. Hold the lease (e.g. in a service's
    /// `Handles`) for as long as the inhibition should last; drop it to release.
    ///
    /// The fd is `dup`'d out of the reply message during deserialization, so it
    /// is fully independent of the D-Bus call machinery and stays valid after
    /// this future resolves (the reply message — and the fd it carried — is
    /// dropped while our independent dup lives on in the [`FdLease`]).
    ///
    /// `login1` lives on the **system** bus, so construct the call with
    /// `call(BusKind::System, …)`. Retry/timeout behaviour is identical to
    /// [`send`](Self::send).
    ///
    /// # Errors
    /// Returns a [`BusError`] if the call fails: a transient bus error (subject
    /// to the configured [`RetryPolicy`]), a timeout, or a D-Bus error reply.
    pub async fn call_fd(self) -> Result<FdLease, BusError> {
        let fd: zbus::OwnedFd = self.into_owned().execute().await?;
        Ok(FdLease { fd: fd.into() })
    }

    /// Spawn the call onto the runtime and ignore the reply. Errors are
    /// logged via `tracing::warn!` with destination and method context.
    /// For calls that return a non-unit reply but where the caller does not
    /// need the result, use `runtime::handle().spawn(self.send::<R>())`
    /// directly.
    pub fn fire_and_forget(self) {
        // Clone SharedConnection (cheap — it's an Arc) so the future is 'static.
        let dest_log = self.destination.clone();
        let method_log = self.method.clone();
        let owned = self.into_owned();
        hytte_reactive::runtime::handle().spawn(async move {
            if let Err(e) = owned.execute::<()>().await {
                tracing::warn!(
                    destination = %dest_log,
                    method = %method_log,
                    error = %e,
                    "fire_and_forget call failed",
                );
            }
        });
    }
}

/// Keep calling `attempt` until it succeeds, fails permanently, or the call
/// budget is spent, sleeping the crate's shared ramp in between.
///
/// `first` is the outcome of call #1, which the caller has already made, and
/// `max_attempts` counts calls — so this issues at most `max_attempts - 1`
/// more. The loop this replaces started its counter at 1 *after* the first call
/// and then made one further call on the very iteration that hit the bound, so
/// `Backoff { max_attempts: n }` issued n + 1 calls and `max_attempts: 1` —
/// which can only mean "do not retry" — bought a retry anyway (#1173).
///
/// Taking the attempt as a closure is what makes that countable: `mod tests`
/// drives this exact loop with a counting closure under paused time, so the
/// assertion is about the shipped control flow rather than a restatement of it.
///
/// The delays come from [`crate::backoff::delay_for`] rather than a private
/// doubling cursor. The ramp is numerically identical to the one it replaces
/// (250 ms doubling to a 30 s ceiling); what it buys is that there is one of
/// them.
async fn retry_with_backoff<R, F, Fut>(
    first: BusError,
    max_attempts: u32,
    mut attempt: F,
) -> Result<R, BusError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<R, BusError>>,
{
    let mut last = first;
    let mut calls = 1u32;
    while calls < max_attempts {
        tokio::time::sleep(crate::backoff::delay_for(calls)).await;
        calls += 1;
        match attempt().await {
            Ok(v) => return Ok(v),
            Err(e) if !e.is_transient() => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Wait until the connection epoch has advanced past `issued_at` — the epoch
/// the failed attempt was issued under — indicating the supervisor has
/// reconnected since, or until `deadline` expires. Used by the
/// `RetryPolicy::Once` path to avoid an immediate retry that would also fail.
///
/// **The baseline is the caller's, read before the attempt, not read here.**
/// Until this took `issued_at` it read the epoch itself, after the attempt had
/// already failed. A bus restart with several calls in flight is the case that
/// breaks: whichever call notices first clears the cached connection, the
/// supervisor reinstalls one in milliseconds, and every call whose failure
/// surfaces after that read the *new* epoch as its baseline — so it waited for
/// a second reconnect that nothing was going to perform, and slept the whole
/// `timeout.min(5 s)` before a retry that then succeeded at once.
/// `tests/call.rs` pins it both ways: deterministically, with the reconnect
/// completed before any in-flight call fails, and end to end across a broker
/// restart.
///
/// A reconnect that has already happened therefore returns at once, without
/// subscribing. The epoch is bumped only after the new connection is installed
/// (`supervisor_loop`), so an epoch past `issued_at` always has a connection
/// behind it — unless it has failed again since, in which case the retry meets
/// that and reports it, the same answer `Once` gives any second failure.
async fn wait_for_reconnect(shared: &SharedConnection, issued_at: u64, timeout: Duration) {
    if shared.epoch() > issued_at {
        return;
    }
    let mut epoch_stream = shared.epoch_signal().to_stream();
    // Give the supervisor a reasonable time to reconnect, bounded by the
    // caller's overall timeout (so fire_and_forget paths don't wait forever).
    let deadline = timeout.min(Duration::from_secs(5));
    let _ = tokio::time::timeout(deadline, async {
        while let Some(epoch) = epoch_stream.next().await {
            if epoch > issued_at {
                return;
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::{BusError, RetryPolicy, call_with, retry_with_backoff};
    use crate::BusKind;
    use crate::test_support::SharedConnection;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;
    use tokio::time::Instant;

    /// Far past every deadline below, so a call that waits with no bound fails
    /// the test by name instead of hanging it. Paused time reaches it at once.
    const NEVER: Duration = Duration::from_hours(1);

    /// A ping to a peer nobody is serving: on an
    /// [`unconnected_for_test`](SharedConnection::unconnected_for_test) pool
    /// it never gets as far as being sent, so only what happens before the
    /// connection is under test.
    async fn ping(shared: &SharedConnection, retry: RetryPolicy) -> Result<(), BusError> {
        let call = call_with(shared, "org.example.Peer")
            .at_path("/org/example/Peer")
            .iface("org.example.Peer")
            .method("Ping")
            .timeout(Duration::from_millis(100))
            .retry(retry)
            .send::<()>();
        tokio::time::timeout(NEVER, call)
            .await
            .expect("a call must answer within its own deadline, not wait with no bound")
    }

    /// A call queued behind the pool's lock gives up when its own deadline
    /// runs out, with the same `BusError::Timeout` a peer that never answers
    /// gets, and the default `RetryPolicy::Once` does not retry it (#1658).
    /// The lock is held for the whole test, as a waiter that was handed it and
    /// is never polled again would hold it.
    ///
    /// **Falsification:** put `do_call`'s deadline back around the method
    /// call alone, with the connection fetched outside it, and the call waits
    /// for the lock until [`NEVER`].
    #[tokio::test(start_paused = true)]
    async fn a_call_waiting_for_the_pool_lock_times_out_at_its_own_deadline() {
        let shared = SharedConnection::unconnected_for_test(BusKind::Session);
        let _held = shared.hold_lock_for_test().await;

        let started = Instant::now();
        let err = ping(&shared, RetryPolicy::Once)
            .await
            .expect_err("a call that never got the connection cannot have answered");

        assert!(
            err.is_timeout() && !err.is_transient(),
            "running out of time waiting for the connection is BusError::Timeout, got {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "bus operation permanently failed: call timeout"
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_millis(100),
            "the call must give up at its own deadline, with no retry after it"
        );
    }

    /// The other side: a wait for the lock that ends inside the budget is not
    /// a timeout. The call goes on to the connection and gets what it always
    /// got there, here the `Transient` mid-reconnect sentinel (this pool has
    /// no connection) at the moment the lock came free, so the retry policy
    /// sees what it saw before #1658.
    #[tokio::test(start_paused = true)]
    async fn a_wait_for_the_pool_lock_inside_the_budget_is_not_a_timeout() {
        let shared = SharedConnection::unconnected_for_test(BusKind::Session);
        let held = shared.hold_lock_for_test().await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            drop(held);
        });

        let started = Instant::now();
        let err = ping(&shared, RetryPolicy::Never)
            .await
            .expect_err("a pool with no connection cannot answer");

        assert!(
            err.is_transient() && !err.is_timeout(),
            "a call that got the lock in time reaches the mid-reconnect sentinel, got {err:?}"
        );
        assert_eq!(started.elapsed(), Duration::from_millis(60));
    }

    /// The wedge itself, rather than a lock the test holds for the whole call:
    /// a `call()` that queued for the pool's lock and is then never polled
    /// again is handed the lock on release (tokio's mutex is fair), and keeps
    /// it. A second call behind it runs out its own deadline (#1658). This is
    /// the premise `with_conn_within`'s docs rest on, exercised through two
    /// real `call()`s; `hold_lock_for_test` only provides the initial
    /// contention.
    ///
    /// **Falsification:** put `do_call`'s deadline back around the method
    /// call alone and the second call waits for the lock until [`NEVER`].
    #[tokio::test(start_paused = true)]
    async fn a_call_behind_an_unpolled_waiter_times_out_at_its_own_deadline() {
        let shared = SharedConnection::unconnected_for_test(BusKind::Session);
        let held = shared.hold_lock_for_test().await;
        let mut first = std::pin::pin!(ping(&shared, RetryPolicy::Never));
        tokio::select! {
            biased;
            _ = &mut first => panic!("the lock is held: the first call cannot have answered"),
            () = std::future::ready(()) => {}
        }
        // The first call is queued. Releasing hands it the lock; nothing
        // polls it again until the second call has answered.
        drop(held);

        let started = Instant::now();
        let err = ping(&shared, RetryPolicy::Once)
            .await
            .expect_err("a call behind a wedged lock cannot have answered");
        assert!(
            err.is_timeout() && !err.is_transient(),
            "a call behind an unpolled waiter is BusError::Timeout, got {err:?}"
        );
        assert_eq!(started.elapsed(), Duration::from_millis(100));

        // Polled at last, the first call takes the lock it was handed.
        first
            .await
            .expect_err("a pool with no connection cannot answer");
    }

    /// The only failure class `Backoff` retries.
    fn transient() -> BusError {
        BusError::Transient {
            source: zbus::Error::FDO(Box::new(zbus::fdo::Error::Disconnected(
                "bus mid-reconnect".to_owned(),
            ))),
        }
    }

    fn permanent() -> BusError {
        BusError::Permanent {
            reason: "no such method".to_owned(),
            dbus_name: Some("org.freedesktop.DBus.Error.UnknownMethod".to_owned()),
        }
    }

    /// Run the shipped retry loop against a bus that never comes back and
    /// report how many calls were issued in total — the first one the caller
    /// already made, plus every retry the loop drove.
    async fn calls_issued(max_attempts: u32) -> u32 {
        let count = AtomicU32::new(1);
        let outcome: Result<(), BusError> = retry_with_backoff(transient(), max_attempts, || {
            count.fetch_add(1, Ordering::Relaxed);
            std::future::ready(Err(transient()))
        })
        .await;
        assert!(outcome.is_err(), "a bus that never answers cannot succeed");
        count.load(Ordering::Relaxed)
    }

    /// `max_attempts` is a count of calls, not of retries-after-the-first.
    ///
    /// The pre-#1173 loop returns `n + 1` for every one of these, so `1` — the
    /// only spelling of "do not retry" the variant has — issued two calls.
    #[tokio::test(start_paused = true)]
    async fn max_attempts_is_the_number_of_calls_issued() {
        for n in 1..=6u32 {
            assert_eq!(
                calls_issued(n).await,
                n,
                "Backoff {{ max_attempts: {n} }} must issue exactly {n} calls"
            );
        }
    }

    /// Zero is not a spelling anyone should use, but it must not mean
    /// "unbounded": the loop has to terminate having made only the call the
    /// caller already made.
    #[tokio::test(start_paused = true)]
    async fn a_zero_budget_retries_nothing() {
        assert_eq!(calls_issued(0).await, 1);
    }

    /// The waits between calls walk the crate's shared ramp — 250 ms, 500 ms,
    /// 1 s — rather than a private cursor that can drift from it. Paused time
    /// makes this exact.
    #[tokio::test(start_paused = true)]
    async fn the_waits_walk_the_shared_ramp() {
        let start = tokio::time::Instant::now();
        assert_eq!(calls_issued(4).await, 4);
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(250 + 500 + 1000),
            "four calls means three waits, at backoff::delay_for's first three steps"
        );
    }

    /// A success stops the loop where it happened, and nothing is called after
    /// it.
    #[tokio::test(start_paused = true)]
    async fn a_success_ends_the_run() {
        let count = AtomicU32::new(1);
        let outcome: Result<u32, BusError> = retry_with_backoff(transient(), 10, || {
            let n = count.fetch_add(1, Ordering::Relaxed) + 1;
            std::future::ready(if n == 3 { Ok(n) } else { Err(transient()) })
        })
        .await;
        assert_eq!(outcome.ok(), Some(3));
        assert_eq!(
            count.load(Ordering::Relaxed),
            3,
            "no call after the success"
        );
    }

    /// A permanent failure ends the run too: retrying an `UnknownMethod` is
    /// just latency. The budget is irrelevant once the answer cannot change.
    #[tokio::test(start_paused = true)]
    async fn a_permanent_failure_ends_the_run() {
        let count = AtomicU32::new(1);
        let outcome: Result<(), BusError> = retry_with_backoff(transient(), 10, || {
            count.fetch_add(1, Ordering::Relaxed);
            std::future::ready(Err(permanent()))
        })
        .await;
        assert!(outcome.is_err_and(|e| !e.is_transient()));
        assert_eq!(
            count.load(Ordering::Relaxed),
            2,
            "the first permanent answer must be the last call"
        );
    }

    /// A call that ran out of its own deadline ends the run as a permanent
    /// answer does. It was a `Permanent` until it got its own variant
    /// (#1551), and the variant must not make it retryable: the peer may still
    /// carry the call out, so issuing it again could do it twice.
    ///
    /// **Falsification:** make `is_transient` count `Timeout` too and the
    /// count reads 10.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_ends_the_run() {
        let count = AtomicU32::new(1);
        let outcome: Result<(), BusError> = retry_with_backoff(transient(), 10, || {
            count.fetch_add(1, Ordering::Relaxed);
            std::future::ready(Err(BusError::call_timeout()))
        })
        .await;
        assert!(outcome.is_err_and(|e| e.is_timeout()));
        assert_eq!(
            count.load(Ordering::Relaxed),
            2,
            "the first deadline must be the last call"
        );
    }
}

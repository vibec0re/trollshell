//! Process-wide shared D-Bus connections, one per `BusKind`, with a
//! supervisor that owns reconnect with bounded exponential backoff.
//!
//! Six of the seven capability primitives (`own_name`, `signals`, `call`,
//! `property`, `proxy`, `export_object`) sit on top of `SharedConnection`.
//! The seventh, `caller_check`, asks on the connection an exported method's
//! call arrived on, which zbus hands the method and which in production is
//! one of these. No
//! other code in the workspace should call `zbus::Connection::session()` /
//! `system()`, or `zbus::connection::Builder::session()` / `system()`
//! (`clippy.toml` bans all four; `open_connection` is the one allowed site).
//!
//! Every connection this module builds is built through `build_pooled`, which
//! stages the [`Ready`] placeholder interface so zbus's object server is
//! dispatching before the first inbound message can be read (#1423).

// The "Task N" cross-references this file carried until #1173 pointed at the
// numbered steps of the build plan that produced the crate
// (`docs/superpowers/plans/2026-04-27-hytte-bus-foundation.md`). That plan is
// part of the April 2026 archive and its numbering is not a live reference: it
// predates the issue workflow, so there is no issue number to swap in, and
// every step it deferred has long since landed. The file is still worth
// reading for the crate's original intent; what it is not is a place to look
// up what a piece of this file does today, which is what "wired up in Task 12"
// invited a reader to try.

use crate::BusError;
use crate::backoff::{FailureStreak, RetryStep};
use crate::error::is_transient_zbus_error;
use crate::ready::{READY_PATH, Ready};
use futures_signals::signal::Mutable;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::error::Elapsed;
use zbus::Connection;
use zbus::connection::Builder;

/// Which D-Bus to connect to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BusKind {
    /// The user session bus (`$DBUS_SESSION_BUS_ADDRESS`). Default for
    /// most consumer-facing services (notifications, screensaver, mpris).
    Session,
    /// The system bus (`/run/dbus/system_bus_socket`). Default for daemon
    /// integrations (login1, networkd, upower, iwd, polkit).
    System,
}

/// The internal mutable state of a `SharedConnection`.
///
/// `conn = None` means "currently reconnecting" — `with_conn` will return
/// a transient error until the supervisor re-establishes it.
struct Inner {
    conn: Option<Connection>,
    /// Monotonic counter, bumped every time a fresh `conn` is installed.
    /// `with_conn` captures it before running an op and, on a transient
    /// failure, only clears the cached connection if it is unchanged — so a
    /// late failure from a superseded connection attempt cannot clobber a
    /// newer, already-established connection.
    ///
    /// **This is the connection's identity, and the only one.** Both
    /// invalidation tails — `with_conn`'s and
    /// [`SharedConnection::invalidate_if_generation`] — compare it, and both
    /// compare it under this lock, which is what makes the comparison exact:
    /// it is written in the same critical section as `conn`. The epoch is
    /// *not* an identity. `supervisor_loop` bumps it after releasing this lock,
    /// so it can trail the connection it announces; until the proxy tail
    /// compared this instead, a `BusProxy::call` failing in that gap saw its
    /// old epoch unchanged and cleared the connection just installed.
    generation: u64,
}

/// Which installed connection an operation ran on: [`Inner::generation`] as
/// [`SharedConnection::with_conn_tagged`] read it, under the lock, together
/// with the connection it handed out.
///
/// A newtype rather than a bare `u64` so it cannot be confused with an epoch —
/// confusing the two is the bug [`SharedConnection::invalidate_if_generation`]
/// exists to close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Generation(u64);

/// Process-wide shared connection to one bus. Cloned freely (cheap, Arc).
///
/// Outside this crate, access is gated through the `test_support` re-export so
/// test code can construct instances. Production code never names this type:
/// it calls one of the [`crate`]-level builders, each of which resolves its
/// [`BusKind`] argument through `for_kind` to the process-wide singleton the
/// supervisor keeps alive.
#[derive(Clone)]
pub struct SharedConnection {
    kind: BusKind,
    inner: Arc<Mutex<Inner>>,
    epoch: Arc<AtomicU64>,
    epoch_signal: Mutable<u64>,
}

// ── Supervisor notify side-table ──────────────────────────────────────────────

/// Side-table mapping `SharedConnection` instances (keyed by Arc pointer
/// identity) to their supervisor's `Notify` channel. Used by
/// `simulate_disconnect_for_test` and by `with_conn`'s transient-error path
/// to wake the supervisor without storing the notifier inside `Inner`.
struct SupervisorNotifyTable {
    inner: StdMutex<HashMap<usize, Arc<tokio::sync::Notify>>>,
}

impl SupervisorNotifyTable {
    fn register(&self, owner: &SharedConnection, notify: Arc<tokio::sync::Notify>) {
        let key = Arc::as_ptr(&owner.inner) as usize;
        self.inner.lock().unwrap().insert(key, notify);
    }

    fn lookup(&self, owner: &SharedConnection) -> Option<Arc<tokio::sync::Notify>> {
        let key = Arc::as_ptr(&owner.inner) as usize;
        self.inner.lock().unwrap().get(&key).cloned()
    }
}

static SUPERVISOR_NOTIFY: LazyLock<SupervisorNotifyTable> =
    LazyLock::new(|| SupervisorNotifyTable {
        inner: StdMutex::new(HashMap::new()),
    });

/// Test-only side-table: pre-injected connections the supervisor should use
/// instead of calling `open_connection`. Keyed by the same Arc
/// pointer identity as `SUPERVISOR_NOTIFY`. The value is consumed on first use.
struct InjectedConnTable {
    inner: StdMutex<HashMap<usize, Connection>>,
}

impl InjectedConnTable {
    fn inject(&self, owner: &SharedConnection, conn: Connection) {
        let key = Arc::as_ptr(&owner.inner) as usize;
        self.inner.lock().unwrap().insert(key, conn);
    }

    fn take(&self, owner_key: usize) -> Option<Connection> {
        self.inner.lock().unwrap().remove(&owner_key)
    }
}

static INJECTED_CONN: LazyLock<InjectedConnTable> = LazyLock::new(|| InjectedConnTable {
    inner: StdMutex::new(HashMap::new()),
});

// ── Process-wide singletons ───────────────────────────────────────────────────

static SESSION: OnceLock<SharedConnection> = OnceLock::new();
static SYSTEM: OnceLock<SharedConnection> = OnceLock::new();

/// Lazy global accessor for the session-bus shared connection. First call
/// constructs the singleton, opens the connection, and spawns the supervisor
/// on the hytte tokio runtime.
pub(crate) fn session() -> &'static SharedConnection {
    SESSION.get_or_init(|| SharedConnection::start(BusKind::Session))
}

/// Lazy global accessor for the system-bus shared connection.
pub(crate) fn system() -> &'static SharedConnection {
    SYSTEM.get_or_init(|| SharedConnection::start(BusKind::System))
}

/// Resolve a [`BusKind`] to its process-wide shared connection singleton. The
/// single place the builder constructors map their explicit bus argument onto a
/// connection.
pub(crate) fn for_kind(kind: BusKind) -> &'static SharedConnection {
    match kind {
        BusKind::Session => session(),
        BusKind::System => system(),
    }
}

// ── SharedConnection public API ───────────────────────────────────────────────

impl SharedConnection {
    /// The kind of bus this connection talks to.
    #[must_use]
    pub fn kind(&self) -> BusKind {
        self.kind
    }

    /// Current epoch — bumped each time the supervisor successfully
    /// re-establishes the connection. Primitives subscribe to
    /// `epoch_signal()` to know when to re-establish their state.
    ///
    /// A notification counter, not a connection identity: it is bumped after
    /// the new connection is installed and the lock released, so for a moment
    /// it can still read the previous value with the new connection already in
    /// place. Never compare it to decide *which* connection a failure belongs
    /// to — that is the private `Inner::generation`'s job.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Reactive view of the epoch. Returns an `impl Signal` (not `Mutable`)
    /// so consumers cannot call `.set()` on it — only the supervisor does that
    /// through the struct field directly.
    pub fn epoch_signal(&self) -> impl futures_signals::signal::Signal<Item = u64> + use<> {
        self.epoch_signal.signal_cloned()
    }

    /// Run `f` against the current connection. On transient zbus errors
    /// (`InputOutput`, FDO `Disconnected`), maps to `BusError::Transient`,
    /// clears the cached connection, and notifies the supervisor to reconnect.
    /// Returns `BusError::Transient` immediately when no cached connection is
    /// available (mid-reconnect).
    pub async fn with_conn<F, R, Fut>(&self, f: F) -> Result<R, BusError>
    where
        F: FnOnce(Connection) -> Fut,
        Fut: std::future::Future<Output = Result<R, zbus::Error>>,
    {
        self.with_conn_tagged(f).await.map(|(r, _)| r)
    }

    /// [`with_conn`](Self::with_conn), additionally reporting the
    /// [`Generation`] of the connection `f` ran on.
    ///
    /// For a primitive that keeps something built on the connection past the
    /// call that built it — [`BusProxy`](crate::BusProxy)'s cached
    /// `zbus::Proxy` — and so must later be able to say which connection a
    /// failure on that thing belongs to, through
    /// [`invalidate_if_generation`](Self::invalidate_if_generation).
    pub(crate) async fn with_conn_tagged<F, R, Fut>(
        &self,
        f: F,
    ) -> Result<(R, Generation), BusError>
    where
        F: FnOnce(Connection) -> Fut,
        Fut: std::future::Future<Output = Result<R, zbus::Error>>,
    {
        let (conn, generation) = self.current().await?;
        let result = f(conn).await;
        self.settle(result, generation).await
    }

    /// [`with_conn`](Self::with_conn) under a deadline: `budget` bounds
    /// acquiring the connection **and** running `f` on it, as one budget, so
    /// time spent waiting for this pool's lock is time `f` no longer has.
    /// Returns `Ok(Err(elapsed))` once it runs out, whichever stage it was in;
    /// the deadline is not a zbus error, so it never reaches the transient
    /// tail and never clears the connection.
    ///
    /// For [`CallBuilder`](crate::CallBuilder), whose deadline until #1658
    /// started only once it had the connection: a call queued behind this
    /// pool's lock waited for it with no bound. Nothing outside `test_support`
    /// holds that lock across an `.await`, but tokio's mutex is fair, so a release
    /// hands it to the first waiter in the queue, and a waiter whose future is
    /// never polled again keeps it — see the crate docs' unpolled-call
    /// hazard.
    ///
    /// The tail ([`settle`](Self::settle)) stays outside the budget on
    /// purpose. It runs only once `f` has come back with a transport error,
    /// i.e. once the answer is known, and cancelling it would leave a dead
    /// connection cached with the supervisor never woken, and would turn that
    /// `Transient` (which `RetryPolicy::Once` retries) into a timeout (which
    /// nothing retries).
    pub(crate) async fn with_conn_within<F, R, Fut>(
        &self,
        budget: Duration,
        f: F,
    ) -> Result<Result<R, Elapsed>, BusError>
    where
        F: FnOnce(Connection) -> Fut,
        Fut: std::future::Future<Output = Result<R, zbus::Error>>,
    {
        let attempt = tokio::time::timeout(budget, async {
            let (conn, generation) = self.current().await?;
            Ok::<_, BusError>((f(conn).await, generation))
        })
        .await;
        match attempt {
            Err(elapsed) => Ok(Err(elapsed)),
            Ok(ran) => {
                let (result, generation) = ran?;
                self.settle(result, generation).await.map(|(r, _)| Ok(r))
            }
        }
    }

    /// The cached connection and the generation it was installed as, or the
    /// `Transient` mid-reconnect sentinel when none is cached.
    ///
    /// Cancel-safe: the lock is released before this returns, and dropping it
    /// while it waits gives up its place in the lock's queue, handing back a
    /// lock it was assigned but had not yet taken.
    async fn current(&self) -> Result<(Connection, u64), BusError> {
        let guard = self.inner.lock().await;
        if let Some(c) = guard.conn.as_ref() {
            Ok((c.clone(), guard.generation))
        } else {
            // No cached connection — mid-reconnect.
            let sentinel = zbus::Error::FDO(Box::new(zbus::fdo::Error::Disconnected(
                "no cached connection (mid-reconnect)".into(),
            )));
            Err(BusError::Transient { source: sentinel })
        }
    }

    /// The tail every operation run on a connection [`current`](Self::current)
    /// handed out goes through: map `result` to a [`BusError`], and on a
    /// transport-level failure clear the cached connection and wake the
    /// supervisor — if it is still the one `generation` names.
    async fn settle<R>(
        &self,
        result: Result<R, zbus::Error>,
        generation: u64,
    ) -> Result<(R, Generation), BusError> {
        if let Err(ref e) = result
            && is_transient_zbus_error(e)
        {
            // Was try_lock; replaced with lock().await so a concurrent with_conn doesn't
            // race us into leaving a known-broken connection cached. The lock is held briefly
            // — only long enough to write None — so the contention window is small.
            let mut guard = self.inner.lock().await;
            // Only clear if the connection we used is still the current one.
            // At disconnect several ops are in flight on the old connection;
            // without this guard each late failure would null the *fresh*
            // connection the supervisor already re-established and force yet
            // another reconnect + epoch bump (re-Get / re-subscribe across
            // every service).
            //
            // `take().is_some()` rather than `= None`, so "did I clear it" is
            // the same test as the write. The generation guard alone does not
            // make this once-per-disconnect: every in-flight op on the *same*
            // generation passes it, and each of them would re-notify and —
            // since #798 — re-log a loss that has already been reported.
            // Losing the redundant notifies costs nothing, because the first
            // one already left a permit on the `Notify` and the supervisor
            // re-reads `conn.is_none()` at the top of every iteration anyway.
            if guard.generation == generation && guard.conn.take().is_some() {
                drop(guard);
                log_connection_lost(self.kind, "with_conn", e);
                if let Some(notify) = SUPERVISOR_NOTIFY.lookup(self) {
                    notify.notify_one();
                }
            }
        }
        result
            .map(|r| (r, Generation(generation)))
            .map_err(BusError::from_zbus)
    }

    /// Invalidate the cached connection and wake the supervisor to reconnect,
    /// but only if it is still the connection `issued_on` names (i.e. no
    /// reconnect has installed another since the caller's call was built on
    /// it).
    ///
    /// This mirrors the generation-guarded invalidate + notify tail of
    /// [`with_conn`](Self::with_conn) exactly, for primitives that issue calls
    /// on a cached `zbus::Proxy` (notably [`BusProxy`](crate::BusProxy)) and
    /// thus bypass `with_conn`. Routing their transient failures here keeps
    /// them on the same shared reconnect path as everything else — a wedged
    /// peer's connection-level error still kicks the supervisor rather than
    /// being silently swallowed. Idempotent: a no-op once the connection was
    /// already replaced or cleared.
    ///
    /// Until this compared the generation it was `invalidate_if_epoch`,
    /// guarded by an epoch the caller snapshotted when its call started. That
    /// cleared a *fresh* connection — a spurious reconnect, and with it an
    /// epoch bump that sends every subscription on the bus back to re-`Get`
    /// and re-subscribe — in two windows:
    ///
    /// - **The supervisor's install gap.** `supervisor_loop` installs the new
    ///   connection under the lock and bumps the epoch only after releasing
    ///   it. A call that snapshotted the old epoch, failing on its old
    ///   connection in between, found the epoch unchanged and a connection
    ///   present, and took it.
    /// - **A stale cache after the bump.** `BusProxy`'s watcher clears its
    ///   cached proxy when it sees the epoch advance, which is a task wake-up
    ///   later. A call that started in between snapshotted the *new* epoch but
    ///   cloned the proxy built on the *old* connection, so its failure there
    ///   matched.
    ///
    /// Both are gone for the same reason: `issued_on` is the generation the
    /// cached proxy was built on, read by
    /// [`with_conn_tagged`](Self::with_conn_tagged) in the critical section
    /// that handed out its connection, and it is compared here in the critical
    /// section that would clear it. Neither window can be held open by any
    /// test seam this crate has — `install_fresh_connection_for_test` performs
    /// the install and the bump back to back, as the supervisor does, and the
    /// watcher is a task on the shared runtime. What *is* pinned is the
    /// comparison both windows reduce to: `tests/generation_guard.rs` (#1551)
    /// checks that a stale generation keeps the installed connection and does
    /// not wake the supervisor, that the current one clears it and wakes the
    /// supervisor once, and that with no connection it is a no-op.
    pub(crate) async fn invalidate_if_generation(&self, issued_on: Generation) {
        let mut guard = self.inner.lock().await;
        if Generation(guard.generation) == issued_on && guard.conn.take().is_some() {
            drop(guard);
            log_connection_lost(
                self.kind,
                "proxy",
                &"a call on a cached proxy failed at the transport level",
            );
            if let Some(notify) = SUPERVISOR_NOTIFY.lookup(self) {
                notify.notify_one();
            }
        }
    }
}

// ── Production constructor ────────────────────────────────────────────────────

impl SharedConnection {
    /// Production constructor: creates the `SharedConnection` with `conn = None`
    /// and spawns the supervisor on the hytte tokio runtime. The supervisor's
    /// first iteration opens the real connection asynchronously.
    fn start(kind: BusKind) -> Self {
        let inner = Arc::new(Mutex::new(Inner {
            conn: None,
            generation: 0,
        }));
        let epoch = Arc::new(AtomicU64::new(0));
        let epoch_signal = Mutable::new(0u64);
        let notify = Arc::new(tokio::sync::Notify::new());

        let me = Self {
            kind,
            inner: inner.clone(),
            epoch: epoch.clone(),
            epoch_signal: epoch_signal.clone(),
        };

        SUPERVISOR_NOTIFY.register(&me, notify.clone());

        let inner_key = Arc::as_ptr(&me.inner) as usize;
        let task_notify = notify;
        hytte_reactive::runtime::handle().spawn(async move {
            supervisor_loop(kind, inner_key, inner, epoch, epoch_signal, task_notify).await;
        });

        me
    }
}

// ── Test-only constructors and accessors ──────────────────────────────────────

/// Test-only constructors and accessors. Production code reaches the same
/// connections through `session()` / `system()`, via `for_kind`.
#[doc(hidden)]
pub mod test_support {
    use super::{
        Arc, AtomicU64, Builder, BusKind, Connection, INJECTED_CONN, Inner, Mutable, Mutex,
        Ordering, SUPERVISOR_NOTIFY,
    };

    pub use super::SharedConnection;

    /// Test-only: open a connection to the bus at `address` the way the
    /// supervisor opens a production one — through `build_pooled`, the same
    /// function `open_connection` calls — so it serves
    /// [`READY_INTERFACE`](crate::READY_INTERFACE) at
    /// [`READY_PATH`](crate::READY_PATH) and its object server is dispatching
    /// before anything can be read from its socket (#1423).
    ///
    /// This is how a test gets a connection to hand to
    /// [`SharedConnection::for_test_session`] and its siblings. Those accept
    /// any `Connection`, but only one built here behaves like a production
    /// one: a connection built with a bare `Builder::address(..).build()` has
    /// no object server until the first `export`/`own` mount, and a method
    /// call that reaches it before then is dropped with no reply. That is
    /// harmless for a test that never receives a call (and is what the
    /// `for_test_*` constructors themselves no longer paper over — they used
    /// to start the dispatch task, in the function #1423 removed).
    ///
    /// # Errors
    ///
    /// Whatever zbus returns for an address it cannot parse or a bus it
    /// cannot reach.
    pub async fn connect(address: &str) -> zbus::Result<Connection> {
        super::build_pooled(Builder::address(address)).await
    }

    /// Test-only: the process-wide pooled connection for `kind` — the
    /// singleton every production builder (`export_object`, `own_name`,
    /// `call`, …) resolves to, started on first use exactly as those start it,
    /// so its connection comes from the supervisor's real connect path.
    ///
    /// That path reads `DBUS_SESSION_BUS_ADDRESS` / `DBUS_SYSTEM_BUS_ADDRESS`,
    /// which no test in this crate can point at a test bus for itself
    /// (`std::env::set_var` is `unsafe`, forbidden workspace-wide). So this is
    /// only for a process started with both set — `tests/ready.rs` re-execs its
    /// own binary that way. Anywhere else it would reach the host's buses.
    #[must_use]
    pub fn pooled(kind: BusKind) -> SharedConnection {
        super::for_kind(kind).clone()
    }

    impl SharedConnection {
        /// Construct a `SharedConnection` wrapping an existing test
        /// `Connection`. Bypasses the supervisor — for unit tests of
        /// individual primitives that want full control over reconnect.
        ///
        /// Build `conn` with [`connect`] to get a production-shaped connection
        /// (see there for what one built any other way lacks).
        #[must_use]
        pub fn for_test_session(conn: Connection) -> Self {
            Self::for_test(BusKind::Session, conn)
        }

        /// Like `for_test_session` but for the system bus.
        #[must_use]
        pub fn for_test_system(conn: Connection) -> Self {
            Self::for_test(BusKind::System, conn)
        }

        fn for_test(kind: BusKind, conn: Connection) -> Self {
            // No dispatch-task kick here any more (#1423): whether a
            // connection answers method calls from the moment it exists is
            // decided where it is *built* — `build_pooled`, reached from tests
            // through `connect` — not where it is installed.
            Self {
                kind,
                inner: Arc::new(Mutex::new(Inner {
                    conn: Some(conn),
                    generation: 1,
                })),
                epoch: Arc::new(AtomicU64::new(1)),
                epoch_signal: Mutable::new(1),
            }
        }

        /// Test-only: a `SharedConnection` with **no** connection installed
        /// and no supervisor, built without a bus: the "bus is mid-reconnect"
        /// state from the start, so every `with_conn` on it returns its
        /// `Transient` sentinel once it has the lock. For hermetic tests of
        /// what a primitive does before it reaches a connection — with
        /// [`Self::hold_lock_for_test`], of how long it waits to get there
        /// (#1658).
        #[doc(hidden)]
        #[must_use]
        #[cfg(any(test, feature = "system-tests"))]
        pub fn unconnected_for_test(kind: BusKind) -> Self {
            Self {
                kind,
                inner: Arc::new(Mutex::new(Inner {
                    conn: None,
                    generation: 0,
                })),
                epoch: Arc::new(AtomicU64::new(0)),
                epoch_signal: Mutable::new(0),
            }
        }

        /// Test-only: take this pool's lock and keep it until the returned
        /// value is dropped. Every primitive on the pool then waits to get
        /// the connection, as it would behind a waiter that was handed the
        /// lock and is never polled again — the wedge a `call()`'s deadline
        /// is bounded against since #1658.
        ///
        /// Compiled only for this crate's own tests (`cfg(test)` or the
        /// `system-tests` feature), as is [`Self::unconnected_for_test`]:
        /// anything holding a [`pooled`] singleton could otherwise wedge every
        /// primitive on that bus, the supervisor included.
        #[doc(hidden)]
        #[must_use = "the lock is released as soon as this is dropped"]
        #[cfg(any(test, feature = "system-tests"))]
        pub async fn hold_lock_for_test(&self) -> impl Send + 'static {
            Arc::clone(&self.inner).lock_owned().await
        }

        /// Test-only: install a fresh connection exactly as the supervisor does
        /// on a successful reconnect (bump generation + epoch). Lets a test
        /// deterministically reproduce "a fresh connection was installed while
        /// an old op was still in flight" without racing a real supervisor.
        #[doc(hidden)]
        pub async fn install_fresh_connection_for_test(&self, conn: Connection) {
            let mut g = self.inner.lock().await;
            g.conn = Some(conn);
            g.generation += 1;
            drop(g);
            let new_epoch = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
            self.epoch_signal.set(new_epoch);
        }

        /// Test-only: spawn a supervisor loop for a `for_test_*`
        /// `SharedConnection`. Production code never calls this — it is
        /// invoked from `start()` and from integration tests that need to
        /// exercise the reconnect path.
        ///
        /// Call this once per test, not once per reconnect cycle. Each call
        /// registers one `SUPERVISOR_NOTIFY` entry and spawns one orphaned
        /// tokio task that is never removed; this is harmless because each
        /// integration test binary runs in its own process and the runtime is
        /// torn down at process exit. Production code uses `start()` instead,
        /// which lives in an `OnceLock` for the lifetime of the process.
        #[doc(hidden)]
        pub fn spawn_supervisor_for_test(&self) {
            let inner = self.inner.clone();
            let inner_key = Arc::as_ptr(&self.inner) as usize;
            let epoch = self.epoch.clone();
            let signal = self.epoch_signal.clone();
            let notify = Arc::new(tokio::sync::Notify::new());
            SUPERVISOR_NOTIFY.register(self, notify.clone());
            let kind = self.kind;
            tokio::spawn(async move {
                super::supervisor_loop(kind, inner_key, inner, epoch, signal, notify).await;
            });
        }

        /// Test-only: pre-inject the connection the supervisor should use on
        /// its next reconnect, then drop the cached connection and wake the
        /// supervisor. This lets tests exercise the full supervisor reconnect
        /// path without needing to mutate `DBUS_SESSION_BUS_ADDRESS` (which
        /// is not allowed under `unsafe_code = "forbid"`).
        ///
        /// **Not usable for testing *detection*.** Clearing the cache and
        /// waking the supervisor is exactly the work `with_conn`'s own tail is
        /// supposed to do when an operation comes back transient; a test that
        /// calls this has performed the step it means to verify. Use
        /// [`Self::arm_reconnect_for_test`] instead, which arms only the
        /// recovery half — see `tests/resubscribe.rs` (#1173).
        #[doc(hidden)]
        pub async fn simulate_disconnect_for_test(&self, replacement: Connection) {
            self.arm_reconnect_for_test(replacement);
            self.drop_connection_for_test().await;
            if let Some(notify) = SUPERVISOR_NOTIFY.lookup(self) {
                notify.notify_one();
            }
        }

        /// Test-only: pre-arm the connection the supervisor will install on its
        /// next reconnect — and nothing else. The cached connection is left
        /// alone and the supervisor is not woken.
        ///
        /// This is [`Self::simulate_disconnect_for_test`] minus the two steps
        /// that make it useless for testing detection. A test that kills a real
        /// `dbus-daemon` and then arms a replacement requires the *primitive*
        /// to notice the dead connection, clear it through `with_conn`, and
        /// wake the supervisor on its own; the supervisor then finds this
        /// injection where it would otherwise call `open_connection` (which
        /// reads `$DBUS_SESSION_BUS_ADDRESS` / `$DBUS_SYSTEM_BUS_ADDRESS`,
        /// variables no test in this crate can safely repoint in its own
        /// process — mutating them needs `unsafe`, forbidden workspace-wide;
        /// `tests/ready.rs` reaches `open_connection` from a re-exec'd child
        /// instead).
        #[doc(hidden)]
        pub fn arm_reconnect_for_test(&self, replacement: Connection) {
            INJECTED_CONN.inject(self, replacement);
        }

        /// Test-only: drop the cached connection without arming a replacement
        /// and without waking the supervisor — the "bus is mid-reconnect" state,
        /// held open for as long as the test needs it. Every subsequent
        /// `with_conn` returns its `Transient` sentinel without running the
        /// caller's closure.
        #[doc(hidden)]
        pub async fn drop_connection_for_test(&self) {
            let mut guard = self.inner.lock().await;
            guard.conn = None;
            // Release the lock explicitly so a waiting supervisor (if the
            // caller goes on to wake one) can acquire it immediately.
            drop(guard);
        }

        /// Test-only: drop the cached connection and wake the supervisor with
        /// **nothing** armed, so it opens the replacement itself — on a
        /// [`pooled`] singleton, through `open_connection`, the same call the
        /// first connect made. That is the reconnect path #1423 had to cover.
        ///
        /// [`Self::simulate_disconnect_for_test`] is the other way to drive a
        /// reconnect, and it deliberately skips that path: it arms a
        /// test-built replacement, which the supervisor installs instead of
        /// connecting.
        #[doc(hidden)]
        pub async fn reconnect_for_test(&self) {
            self.drop_connection_for_test().await;
            if let Some(notify) = SUPERVISOR_NOTIFY.lookup(self) {
                notify.notify_one();
            }
        }

        /// Test-only: the generation of the connection currently installed,
        /// as the `u64` [`Inner::generation`] holds it. `for_test_*` starts at
        /// 1 and each [`Self::install_fresh_connection_for_test`] adds one.
        #[doc(hidden)]
        pub async fn generation_for_test(&self) -> u64 {
            self.inner.lock().await.generation
        }

        /// Test-only: whether a connection is currently installed (`false`
        /// is the "bus is mid-reconnect" state).
        #[doc(hidden)]
        pub async fn is_connected_for_test(&self) -> bool {
            self.inner.lock().await.conn.is_some()
        }

        /// Test-only: run [`SharedConnection::invalidate_if_generation`] with
        /// `issued_on` standing for the generation a failed call's cached
        /// proxy was built on. This is what lets a test pin the comparison
        /// itself, "an old generation keeps the fresh connection, the current
        /// one clears it", without holding either race window open (#1551).
        #[doc(hidden)]
        pub async fn invalidate_if_generation_for_test(&self, issued_on: u64) {
            self.invalidate_if_generation(super::Generation(issued_on))
                .await;
        }

        /// Test-only: register a bare `Notify` as this connection's supervisor
        /// wake-up, with **no** supervisor loop behind it, and return it. A
        /// test then observes whether an invalidation woke the supervisor
        /// (`notified()` completes) without a real reconnect running.
        #[doc(hidden)]
        pub fn supervisor_notify_for_test(&self) -> Arc<tokio::sync::Notify> {
            let notify = Arc::new(tokio::sync::Notify::new());
            SUPERVISOR_NOTIFY.register(self, notify.clone());
            notify
        }
    }
}

// ── Supervisor logging ────────────────────────────────────────────────────────
//
// The three lines this file emits, kept together so their levels and their
// cadences can be read against one another rather than drifting apart at three
// call sites — the same reason `own.rs` funnels its four acquisition arms
// through one `log_acquire_failure`.

/// Report that the shared connection dropped out from under us: something ran
/// an operation on it, got a transport-level error back, and cleared the cache
/// so the supervisor will rebuild it.
///
/// **Level: `warn!`**, paired with [`log_connected`]'s reconnect arm — see
/// there for why the retraction takes the same level.
///
/// Before #798 this line did not exist at all. A blip that reconnected on the
/// first attempt therefore logged nothing but `bus connected`: a recovery with
/// no death, the mirror image of the asymmetry #765 objects to, and a reader of
/// the journal had no way to tell an ordinary startup from a bus that had just
/// come back. It also made a claim elsewhere in the crate untrue —
/// [`STREAK_IS_NO_LONGER_A_BLIP`](crate::backoff::STREAK_IS_NO_LONGER_A_BLIP)
/// keeps `own.rs`'s first four acquisition failures at `debug!` on the grounds
/// that `connection.rs` "already warns about the disconnect itself", when the
/// only `warn!` here was about a failed *reconnect*, which a single-attempt
/// recovery never reaches.
///
/// **Cadence: once per disconnect, not once per failed operation.** At a
/// disconnect several calls are in flight on the dead connection and every one
/// of them comes back transient. Both callers gate this on having been the one
/// that actually cleared the cache (`conn.take().is_some()`, under the
/// generation guard), so the losers stay silent and a disconnect costs
/// exactly one line however many operations noticed it.
fn log_connection_lost(kind: BusKind, via: &'static str, reason: &dyn std::fmt::Display) {
    tracing::warn!(
        ?kind,
        %via,
        %reason,
        "bus connection lost; every primitive on this bus is inert until the supervisor re-establishes it"
    );
}

/// Whether a successful connect *closes* an incident already in the journal,
/// rather than simply starting this process's bus life.
///
/// Epoch 1 is the first connection the process ever made: nothing was lost, no
/// [`log_connection_lost`] or [`log_connect_failure`] line precedes it, and
/// there is nothing to retract. Every later epoch was reached by way of a
/// cleared connection, and clearing it is what emits the loss.
///
/// Split out as a pure function for the same reason `own.rs`'s
/// `closes_a_give_up` is: it is the whole condition for the recovery line, and
/// the only part of it worth testing without a bus.
const fn closes_a_connection_loss(epoch: u64) -> bool {
    epoch > 1
}

/// Log that the shared connection is live.
///
/// **Level: `info!` for the first connection of the process, `warn!` for every
/// re-establishment after one.** That split is #765's both-halves invariant,
/// which `own.rs`'s `log_recovered` states in full: a filter that shows "the
/// bus is gone" must also show the line retracting it, or a `RUST_LOG=warn`
/// journal reports every death and no recovery. A retraction is not good news
/// logged at `warn!`; it is the second half of a `warn!`, and a level is a
/// filter salience rather than a sentiment. The first connect retracts nothing,
/// so it stays routine.
///
/// **Cadence:** one line per real transition, of which there is exactly one per
/// connection actually established — the supervisor cannot reach this arm twice
/// without a disconnect in between.
fn log_connected(kind: BusKind, epoch: u64) {
    if closes_a_connection_loss(epoch) {
        tracing::warn!(
            ?kind,
            epoch,
            "bus connection re-established; the earlier report that it was lost is now closed"
        );
    } else {
        tracing::info!(?kind, epoch, "bus connected");
    }
}

/// Emit the supervisor's failed-reconnect line at the cadence the ramp selects,
/// and report whether it spoke.
///
/// **Cadence (#798): only on the attempts
/// [`logs_at`](crate::backoff::logs_at) picks** — 1, 2, 4, 8, … — so a bus that
/// is unreachable for a day costs ~11 lines rather than one per attempt. Until
/// #797 this arm warned on every attempt, which is the flat uncapped retry
/// logging #646 objects to, and it could not be fixed: the private duration
/// cursor this loop carried had no attempt number for a cadence to be a
/// function of. #766 is what made it matter — the shell now defaults to `INFO`
/// instead of inheriting `EnvFilter`'s `ERROR`-only fallback, so these lines
/// reach a deployed journal for the first time.
///
/// The first failure of every streak is always loud, because `logs_at(1)` is
/// true and [`FailureStreak`] is cleared by any successful connect: a bus that
/// has just gone away says so immediately, and it is only the repeats that thin
/// out. Nothing is emitted on the thinned attempts, at any level — the same
/// choice `log_acquire_failure` makes in `own.rs`, and what actually bounds the
/// volume rather than moving it down one filter.
///
/// **Level: `warn!` on every line it emits**, deliberately *not* escalating
/// through [`RetryStep::is_serious`] the way `own.rs` does. That predicate
/// exists to lift `own.rs`'s acquisition failures out of `debug!` once they
/// have outlived the explanation "the bus blipped, and `connection.rs` already
/// warned about it" — an explanation only available to a caller downstream of
/// this loop. Here every line *is* the primary report of the condition, `warn!`
/// is already its honest level, and #765 is explicit that reaching for `error!`
/// to buy salience is the move to avoid.
///
/// The return value exists for `mod tests`, which walks a whole outage and
/// counts the lines it would emit without needing a bus or a subscriber.
fn log_connect_failure(kind: BusKind, error: &zbus::Error, step: RetryStep) -> bool {
    if !step.log {
        return false;
    }
    tracing::warn!(
        ?kind,
        error = %error,
        attempt = step.attempt,
        retry_in_ms = step.delay.as_millis(),
        "bus connect failed; retrying"
    );
    true
}

// ── Supervisor loop ───────────────────────────────────────────────────────────

// `inner_key` is the stable pointer identity of `inner` (Arc::as_ptr cast to
// usize). It is pre-computed by the caller so the supervisor can look up the
// injection table without borrowing the Arc.
async fn supervisor_loop(
    kind: BusKind,
    inner_key: usize,
    inner: Arc<Mutex<Inner>>,
    epoch: Arc<AtomicU64>,
    signal: Mutable<u64>,
    notify: Arc<tokio::sync::Notify>,
) {
    // The crate's shared retry ramp (`backoff.rs`), which this loop used to
    // carry a private duration-cursor copy of until #797. The walk is
    // unchanged (250 ms → 30 s, cleared on a successful connect); what the
    // shared type added is the attempt number, and #798 is where this loop
    // spends it — `log_connect_failure` gates on `RetryStep::log`, so a
    // permanently-unreachable bus costs O(log n) lines instead of one per
    // attempt.
    let mut backoff = FailureStreak::default();
    loop {
        // 1. If inner.conn is None, open a fresh connection.
        let needs_connect = {
            let g = inner.lock().await;
            g.conn.is_none()
        };

        if needs_connect {
            // Check for a test-injected replacement before hitting the real bus.
            let result = if let Some(conn) = INJECTED_CONN.take(inner_key) {
                Ok(conn)
            } else {
                open_connection(kind).await
            };

            match result {
                Ok(conn) => {
                    // Already able to answer an inbound method call: in
                    // production this came from `open_connection`, i.e.
                    // `build_pooled`, whose barrier means zbus was dispatching
                    // before it read a single message (#1423). Nothing to
                    // start here. (A test's injected replacement is whatever
                    // the test built; this crate's suite builds them with
                    // `test_support::connect`, the same `build_pooled`.)
                    let mut g = inner.lock().await;
                    g.conn = Some(conn);
                    g.generation += 1;
                    drop(g);
                    // Bumped after the lock is released, so for a moment the
                    // epoch trails the connection it announces. That is safe
                    // only because nothing identifies a connection by its
                    // epoch: both invalidation tails compare
                    // `Inner::generation`, under the lock.
                    let new_epoch = epoch.fetch_add(1, Ordering::AcqRel) + 1;
                    signal.set(new_epoch);
                    backoff.reset();
                    log_connected(kind, new_epoch);
                }
                Err(e) => {
                    let step = backoff.record();
                    log_connect_failure(kind, &e, step);
                    tokio::time::sleep(step.delay).await;
                    continue;
                }
            }
        }

        // 2. Wait for someone to notify us that the conn is broken.
        notify.notified().await;
    }
}

/// Open the pooled connection for `kind`.
///
/// This is the single site that opens a production D-Bus connection — for the
/// first connect and for every reconnect alike, since `supervisor_loop` has no
/// other. All other crates must use the `hytte::bus::*` primitives instead:
/// `clippy.toml` bans `Connection::session`/`system` and, since #1423, the
/// `Builder::session`/`system` this calls, so the `allow` below marks the one
/// place either may appear. It no longer calls `Connection::session`/`system`:
/// those are `Builder::session().build()` and `Builder::system().build()`
/// (`zbus-6.6.0/src/connection/mod.rs:1577-1584`), which is exactly the shape
/// that cannot stage an interface, so it takes the builders and hands them to
/// [`build_pooled`] — and builds and mounts nothing itself, which
/// `tests::open_connection_builds_only_through_build_pooled` pins.
///
/// Since zbus 6 the builders cannot fail (#1469): a bus address that cannot be
/// found is recorded in the builder and reported by `build()`
/// (`connection/builder.rs:133-151`, `:770-776`), so it reaches the supervisor
/// as the same `Err` from the same `await`, through the same backoff.
#[allow(
    clippy::disallowed_methods,
    reason = "the one production site that opens a pooled connection; the builder goes straight into build_pooled (#1423)"
)]
async fn open_connection(kind: BusKind) -> Result<Connection, zbus::Error> {
    let builder = match kind {
        BusKind::Session => Builder::session(),
        BusKind::System => Builder::system(),
    };
    build_pooled(builder).await
}

/// Build a pooled connection from `builder`, with the [`Ready`] placeholder
/// staged on it, so zbus's object server is **dispatching before anything is
/// read from the socket** (#1423).
///
/// The one place a `hytte-bus` connection is built: [`open_connection`] (the
/// supervisor's connect path, first connect and reconnect alike) and
/// `test_support::connect` both come through here.
///
/// All line numbers below are zbus 6.6.0, the version this workspace pins. They
/// were re-read against it for #1469: the mechanism is the one #1423 found in
/// zbus 5.14.0, at new places.
///
/// ## The window this closes
///
/// zbus creates its object server lazily, and the object server's dispatch task
/// is the only consumer of inbound `MethodCall` messages: it subscribes by adding
/// a `msg_type=MethodCall, destination=<our unique name>` rule to the
/// connection's routing table (`connection/mod.rs:1243-1292`). The socket reader
/// hands each message to whichever rules exist at that instant and never replays
/// it (`connection/socket_reader.rs:103-176`), and no arm anywhere answers an
/// unclaimed call with an error. So a call read before that rule exists is
/// **dropped with no reply**, and its caller — a zbus call has no reply timeout
/// unless its connection was built with one (`connection/mod.rs:535-539`) —
/// waits forever. That is what #1011 was.
///
/// `Builder::build_` (`connection/builder.rs:786-877`) has a barrier against
/// exactly this, and applies it only when the builder has at least one
/// interface staged (`Builder::serve_at`, `:509`): it registers the interfaces,
/// spawns the dispatch task with a `started_event`, awaits that event — which
/// the task notifies once its `add_match` has returned
/// (`connection/mod.rs:1264`, `:1290-1292`) — and only then starts the socket
/// reader (`builder.rs:830-869`). With nothing staged it skips all of that and starts
/// the reader at once. Staging [`Ready`] is what buys the barrier: by the time
/// anything can be read from this connection, every inbound method call has a
/// consumer. The wait cannot hang: `add_match`'s only early return is "the
/// socket reader has ended", read off a sender map `Connection::new` seeds
/// before any of this (`connection/mod.rs:1369-1371`, `:1393-1396`,
/// `:1507-1510`). (zbus 6 has a third, the handover feature's stop check at
/// `:1366-1367`; that feature is not enabled here.)
///
/// Three things make that enough for everything mounted *later*, not just for
/// [`Ready`]:
///
/// - The rule is per connection, not per path. It matches every `MethodCall`
///   addressed to us — a well-known destination included
///   (`match_rule/mod.rs:226-227`, `:272-280`) — and `ObjectServer::dispatch_call`
///   looks the path up only when the message is dispatched
///   (`object_server/mod.rs:605-660`, `:716-744`).
///   So an [`export_object`](crate::export_object) or
///   [`own_name`](crate::own_name) mounted after the build is served from its
///   first message.
/// - A call that lands *before* that mount is not dropped either. It is
///   dispatched, finds no object, and is answered with
///   `org.freedesktop.DBus.Error.UnknownObject` (`object_server/mod.rs:646-650`,
///   `:739`): its caller hears "not there yet", which it can retry, rather
///   than nothing.
/// - The unique name is known before the rule is built, because zbus pipelines
///   `Hello` into the handshake (`connection/handshake/client.rs:88-89`,
///   `:200-205`). So
///   the rule's `destination` is set, and the earliest moment a peer can learn
///   that name — the broker's `NameOwnerChanged` — is already behind the
///   barrier.
///
/// ## What it replaced
///
/// From #1011 until #1423 this was `begin_dispatching`: a bare
/// `conn.object_server()` after `build()`, in `supervisor_loop` and in both
/// test-support installers. That starts the same task but cannot wait for it,
/// so the reader was already running while the task waited to be polled. It
/// narrowed the window — #1392 measured the first call lost 35 / 900 times with
/// no kick and 9 / 600 with it on the production path — but did not close it,
/// and on a test body's `block_on` thread, where the task lands on tokio's
/// global injection queue, it measured worse (94 / 900). With the barrier the
/// kick is redundant everywhere, so it is gone rather than kept as a second
/// mechanism nobody could tell was still load-bearing. `tests/ready.rs`
/// provokes the old window on purpose, and #1423's PR has its campaign against
/// both trees.
///
/// ## Why a placeholder rather than a real interface
///
/// A pooled connection is shared, and what is exported on it is decided later
/// by its callers, so there is no real interface to stage. zbus's own `Peer`
/// would do, but it is `pub(crate)` (`fdo/peer.rs:9`). The cost is one object
/// on the bus, [`READY_INTERFACE`](crate::READY_INTERFACE) at
/// [`READY_PATH`], with no methods and no properties. It
/// claims no name, so the system bus needs no policy for it.
///
/// ## See also
///
/// `hytte-services`' `wifi/nm_agent.rs` (`mount_and_proxy`, #756) stages its
/// agent through this same barrier in its tests, which is where the mechanism
/// was first worked out. `tests/common/mod.rs`'s `CALL_BUDGET` is why a
/// regression here would fail this crate's suite by name instead of hanging it.
/// All three point at each other; keep them in step if zbus's internals move.
///
/// # Errors
///
/// Whatever zbus returns for a bus it cannot reach or a handshake that fails.
/// Staging [`Ready`] itself cannot fail: [`READY_PATH`] is a valid object path
/// (`ready.rs`'s tests pin it).
async fn build_pooled(builder: Builder<'_>) -> Result<Connection, zbus::Error> {
    builder.serve_at(READY_PATH, Ready).build().await
}

#[cfg(test)]
mod tests {
    use super::{BusKind, FailureStreak, closes_a_connection_loss, log_connect_failure};
    use std::time::Duration;

    /// The failure the supervisor is reacting to. Its content is irrelevant to
    /// the cadence — the ramp is indexed by attempt number, not by what broke.
    fn unreachable_bus() -> zbus::Error {
        zbus::Error::Failure("no bus at $DBUS_SESSION_BUS_ADDRESS".into())
    }

    /// Walk `supervisor_loop`'s failure arm `attempts` times against a bus that
    /// never comes back, and collect the attempt numbers that actually emit a
    /// line. This calls the real emitter, so deleting its `if !step.log` gate
    /// reddens every assertion below rather than quietly restoring the
    /// per-attempt `warn!` #798 removed.
    fn attempts_that_speak(attempts: u32) -> Vec<u32> {
        let error = unreachable_bus();
        let mut streak = FailureStreak::default();
        (0..attempts)
            .filter_map(|_| {
                let step = streak.record();
                log_connect_failure(BusKind::Session, &error, step).then_some(step.attempt)
            })
            .collect()
    }

    /// A bus that has just gone away must say so at once. The cadence is
    /// allowed to thin the repeats; it is not allowed to swallow the report.
    #[test]
    fn the_first_failure_of_a_streak_is_always_loud() {
        assert_eq!(
            attempts_that_speak(1),
            vec![1],
            "the first connect failure must emit its line immediately"
        );
    }

    /// The whole point of #798: the line fires at every doubling and nowhere
    /// else, so its volume is logarithmic in the length of the outage. The
    /// unconditional `warn!` this replaces would return all 1024 attempts.
    #[test]
    fn a_long_outage_costs_a_line_per_doubling_not_per_attempt() {
        assert_eq!(
            attempts_that_speak(1024),
            vec![1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024],
            "the supervisor must log at the ramp's doublings only"
        );
    }

    /// The claim stated as the budget it buys, on the supervisor's own walk
    /// rather than on `backoff.rs`'s: an hour with the bus unreachable is a
    /// handful of lines. At the flat pre-#798 cadence the same hour is ~120.
    #[test]
    fn an_hour_of_unreachable_bus_is_a_handful_of_lines() {
        let error = unreachable_bus();
        let mut streak = FailureStreak::default();
        let mut elapsed = Duration::ZERO;
        let mut attempts = 0u32;
        let mut lines = 0u32;
        while elapsed < Duration::from_hours(1) {
            let step = streak.record();
            attempts += 1;
            if log_connect_failure(BusKind::Session, &error, step) {
                lines += 1;
            }
            elapsed += step.delay;
        }
        assert!(
            attempts >= 100,
            "the 30 s ceiling implies ~120 attempts an hour; got {attempts}"
        );
        assert!(
            lines <= 8,
            "an hour of failure must not cost more than a handful of lines; got {lines}"
        );
    }

    /// The other half of the cadence: a successful connect clears the streak,
    /// so the *next* outage is reported the moment it starts rather than
    /// inheriting the previous one's thinning. Without the `backoff.reset()`
    /// the success arm performs, a flapping bus would go quiet.
    #[test]
    fn a_successful_connect_makes_the_next_failure_loud_again() {
        let error = unreachable_bus();
        let mut streak = FailureStreak::default();
        for _ in 0..12 {
            let _ = streak.record();
        }
        assert!(
            !log_connect_failure(BusKind::Session, &error, streak.record()),
            "a long streak must be thinned before the reset means anything"
        );

        streak.reset();

        assert!(
            log_connect_failure(BusKind::Session, &error, streak.record()),
            "the first failure after a successful connect must be loud again"
        );
    }

    /// #765's both-halves invariant, as the predicate that implements it: the
    /// process's first connection retracts nothing and stays at `info!`, while
    /// every re-establishment closes a `warn!` that is already in the journal
    /// and must be visible at the same filter.
    #[test]
    fn only_a_reconnect_closes_an_incident() {
        assert!(
            !closes_a_connection_loss(1),
            "the first connection of the process opens no incident to close"
        );
        for epoch in [2u64, 3, 100, u64::MAX] {
            assert!(
                closes_a_connection_loss(epoch),
                "epoch {epoch} was reached through a cleared connection, which was reported lost"
            );
        }
    }

    /// `open_connection` must get its connection from `build_pooled` and build
    /// nothing itself (#1423).
    ///
    /// Nothing behavioural can see this. `tests/ready.rs`'s re-exec test proves
    /// the production connections *serve* `Ready`, but a `Ready` mounted with
    /// `object_server().at(..)` after a plain `build()` is served too, with no
    /// barrier; and the race test reaches `build_pooled` only through
    /// `test_support::connect`. So a production-only bypass that still mounts
    /// the placeholder leaves the whole suite green. This scan goes red on it.
    #[test]
    fn open_connection_builds_only_through_build_pooled() {
        let src = include_str!("connection.rs");
        let start = src
            .find("async fn open_connection(")
            .expect("open_connection is defined in connection.rs");
        let body = &src[start..];
        let body = &body[..body.find("\n}\n").expect("open_connection's body closes")];
        assert!(
            body.contains("build_pooled(builder).await"),
            "open_connection no longer hands its builder to build_pooled (#1423):\n{body}"
        );
        for bypass in [".build()", "object_server", "Connection::"] {
            assert!(
                !body.contains(bypass),
                "open_connection builds or mounts on its own (`{bypass}`), so the \
                 production path can skip build_pooled's Ready barrier (#1423):\n{body}"
            );
        }
    }
}

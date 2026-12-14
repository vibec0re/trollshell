//! Shared D-Bus capability layer for hytte services.
//!
//! See `docs/superpowers/specs/2026-04-27-shared-bus-connections-design.md`
//! for the design.
//!
//! ## Never leave a call unpolled while awaiting another on the same bus
//!
//! A task that starts a call on a pooled connection and then awaits a second
//! call on the same bus, without polling the first, can deadlock itself. zbus's
//! write lock is a fair tokio mutex, which hands the lock to the first waiter
//! even if that waiter is never polled (zbus 6.6.0 takes `tokio::sync::Mutex`
//! under its `tokio` feature, `runtime/locks.rs:8-9`, and holds it across the
//! write, `connection/mod.rs:344-346`). That is the hang #1657 fixed in the
//! iwd watcher: an in-flight `RegisterAgent` held as one `select!` arm while
//! another arm's handler awaited a read. It hung 3 runs in 60. Under zbus 5 a
//! reply nobody read also stalled the socket reader once the connection's
//! method-return queue (8 deep) filled; zbus 6 hands each reply to its own
//! call's one-slot channel without waiting
//! (`connection/pending_method_calls.rs:33`, `:160-162`), so that half is gone
//! and the write lock is what is left (#1469).
//!
//! So never hold an in-flight call future unpolled while the same task awaits
//! another call on the same bus: poll both (`join!`, or a `select!` that keeps
//! polling the first) or spawn one. The pool's own lock is a fair tokio mutex
//! too, so a call queued for the connection and then left unpolled can keep
//! every other primitive on that bus waiting, and a `BusProxy`'s cached-proxy
//! lock is a fair tokio `RwLock`. Since #1658 a `call()` waiting for the first,
//! or a `BusProxy::call` for the second, runs out its own deadline instead of
//! hanging, but that bounds the victims, it does not free the lock. The one
//! wait left outside the deadline is the cleanup after a call's connection
//! fails under it, on purpose: see [`CallBuilder::timeout`].

#![doc(html_no_source)]

mod backoff;
mod call;
mod caller;
mod connection;
mod error;
mod export;
mod handle;
mod own;
mod property;
mod proxy;
mod ready;
mod signals;

pub use call::{CallBuilder, FdLease, RetryPolicy, call_with};
pub use caller::{CallerCheck, CallerRefused};
pub use connection::BusKind;
pub use error::BusError;
pub use export::{ExportBuilder, ExportHandle, export_object_with};
pub use own::{OwnNameBuilder, OwnNameSignal, OwnState, UNKNOWN_HOLDER, own_name_with};
pub use property::{PropState, PropertyBuilder, PropertySignal, property_with};
pub use proxy::{BusProxy, ProxyBuilder, ProxyState, proxy_with};
pub use ready::{READY_INTERFACE, READY_PATH};
pub use signals::{SignalEvent, SignalItem, SignalSubscription, SignalsBuilder, signals_with};

#[doc(hidden)]
pub use connection::test_support;

// ── Public global accessors ───────────────────────────────────────────────────
//
// These are the production API that `hytte-services` consumers call. Each takes
// the target [`BusKind`] as its first argument — there is no default. The bus
// is stated at the constructor so a call to a system daemon can never silently
// land on the session bus (or vice versa); it routes to the lazily-initialised
// session-bus / system-bus `SharedConnection` singleton.

/// Build an [`OwnNameBuilder`] against the given `bus`.
#[must_use]
pub fn own_name(bus: BusKind, name: impl Into<String>) -> OwnNameBuilder {
    own::own_name_with(connection::for_kind(bus), name)
}

/// Build an [`ExportBuilder`] against the given `bus` — exports a D-Bus
/// interface at an object path *without* owning a well-known name.
///
/// For agents whose host daemon calls back on the registering connection's
/// unique name (e.g. `NetworkManager`'s secret agent), this avoids needing a
/// well-known name (and the system-bus policy that would require).
#[must_use]
pub fn export_object(bus: BusKind, path: impl Into<String>) -> ExportBuilder {
    export::export_object_with(connection::for_kind(bus), path)
}

/// Build a [`SignalsBuilder`] against the given `bus`.
#[must_use]
pub fn signals(bus: BusKind, destination: impl Into<String>) -> SignalsBuilder {
    signals::signals_with(connection::for_kind(bus), destination)
}

/// Build a [`CallBuilder`] against the given `bus`.
#[must_use]
pub fn call(bus: BusKind, destination: impl Into<String>) -> CallBuilder<()> {
    call::call_with(connection::for_kind(bus), destination)
}

/// Build a [`CallerCheck`] that admits a call only from the current owner of
/// the well-known `name` — for an agent a daemon calls back on, such as
/// `NetworkManager`'s secret agent or `BlueZ`'s `Agent1`.
///
/// Unlike the other builders it takes no [`BusKind`]: it asks on the
/// connection each call arrived on ([`CallerCheck::check`]), so the bus is
/// whichever one delivered the call, and building one opens nothing.
#[must_use]
pub fn caller_check(name: impl Into<String>) -> CallerCheck {
    CallerCheck::new(name)
}

/// Build a [`PropertyBuilder`] against the given `bus`.
#[must_use]
pub fn property<T>(bus: BusKind, destination: impl Into<String>) -> PropertyBuilder<T>
where
    T: Clone
        + Send
        + Sync
        + 'static
        + TryFrom<zbus::OwnedVariant, Error = zbus::Error>
        + for<'v> TryFrom<zbus::Variant<'v>, Error = zbus::Error>,
{
    property::property_with(connection::for_kind(bus), destination)
}

/// Build a [`ProxyBuilder`] against the given `bus`.
pub fn proxy(bus: BusKind, destination: impl Into<String>) -> ProxyBuilder {
    proxy::proxy_with(connection::for_kind(bus), destination)
}

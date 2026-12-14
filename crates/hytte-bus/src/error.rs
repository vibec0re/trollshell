//! Error types for the hytte-bus layer.
//!
//! `BusError` distinguishes transient (bus mid-reconnect) from permanent
//! (the operation itself failed) failure modes, and keeps a call that ran out
//! of its own deadline apart from both. The mapping from `zbus::Error` to
//! `BusError` lives here as the single source of truth.

use thiserror::Error;
use zbus::DBusError as _;

/// Outcome of a bus operation that the consumer might want to handle
/// differently depending on whether the failure is transient (retry will
/// likely succeed once the supervisor reconnects) or permanent (the
/// operation will never succeed; consumer must decide how to surface it).
#[derive(Debug, Error)]
pub enum BusError {
    /// The bus connection was lost while the operation was in flight.
    /// `RetryPolicy::Once` (the `call` default) automatically retries this
    /// once after the supervisor re-establishes the connection.
    #[error("bus connection transient failure: {source}")]
    Transient {
        #[source]
        source: zbus::Error,
    },

    /// The operation itself failed in a way that retrying will not fix
    /// (`UnknownMethod`, type mismatch, peer rejected the args, etc.). The
    /// consumer must decide what to do.
    #[error("bus operation permanently failed: {reason}")]
    Permanent {
        /// Human-readable description.
        reason: String,
        /// Originating D-Bus error name (e.g. `org.freedesktop.DBus.Error.UnknownMethod`)
        /// when the underlying error carried one.
        dbus_name: Option<String>,
    },

    /// The call got no reply before its own deadline: the `timeout` on
    /// [`CallBuilder`](crate::CallBuilder) or
    /// [`ProxyBuilder`](crate::ProxyBuilder). It says nothing about what the
    /// peer did with the call, which may still be carried out.
    ///
    /// It may also mean the call was never sent. Since #1658 the deadline
    /// covers getting the connection (for a `BusProxy`, reading its cached
    /// proxy) as well as the reply, and a call that ran out of time there
    /// answers this same variant, with the same `reason`.
    ///
    /// This is `hytte-bus`'s own timer only. The bus daemon's
    /// `org.freedesktop.DBus.Error.NoReply` is an answer from the bus, and
    /// arrives as [`Permanent`](Self::Permanent) with that `dbus_name`.
    ///
    /// Like `Permanent`, it is not transient: no [`RetryPolicy`] retries it.
    /// Until #1551 it *was* a `Permanent`, recognisable only by its `reason`
    /// string, so a caller that needed to tell "no answer" from "an error
    /// answer" had to match that string. Match the variant, or
    /// [`is_timeout`](Self::is_timeout).
    ///
    /// [`RetryPolicy`]: crate::RetryPolicy
    #[error("bus operation permanently failed: {reason}")]
    Timeout {
        /// Human-readable description. The variant, not this text, is what
        /// says the deadline ran out.
        reason: String,
    },
}

/// `reason` of the [`BusError::Timeout`] a `call()` answers when its deadline
/// runs out. The wording predates the variant and is kept, so `Display` (and
/// every toast and log line built from it) reads as it did.
const CALL_TIMEOUT: &str = "call timeout";

/// [`CALL_TIMEOUT`] for a [`BusProxy::call`](crate::BusProxy::call).
const PROXY_CALL_TIMEOUT: &str = "proxy call timeout";

impl BusError {
    /// Map a `zbus::Error` produced by an in-flight operation to a
    /// `BusError`. Connection-level failures (`InputOutput`, FDO
    /// `Disconnected`) become `Transient`; method-level failures become
    /// `Permanent`.
    ///
    /// Note: `zbus` 5.x removed the top-level `Disconnected` variant; the
    /// equivalent is `zbus::Error::FDO(Box<fdo::Error::Disconnected>)`.
    ///
    /// An error **reply** to a method call this crate made itself does not
    /// come here as zbus hands it over: `reply_error` re-tags it first,
    /// which is what keeps its `dbus_name` (see there, #1469).
    #[must_use]
    pub fn from_zbus(err: zbus::Error) -> Self {
        if is_transient_zbus_error(&err) {
            return Self::Transient { source: err };
        }
        match &err {
            zbus::Error::FDO(fdo_err) => Self::Permanent {
                reason: fdo_err.to_string(),
                dbus_name: None,
            },
            zbus::Error::MethodError(name, msg, _) => Self::Permanent {
                reason: msg.clone().unwrap_or_else(|| name.to_string()),
                dbus_name: Some(name.to_string()),
            },
            // An error reply `reply_error` re-tagged, or any other D-Bus
            // error zbus carries by name: the shape a `MethodError` maps to.
            zbus::Error::DBus(dbus_err) => {
                let name = dbus_err.name().to_string();
                Self::Permanent {
                    reason: dbus_err
                        .description()
                        .filter(|description| !description.is_empty())
                        .map_or_else(|| name.clone(), str::to_owned),
                    dbus_name: Some(name),
                }
            }
            _ => Self::Permanent {
                reason: err.to_string(),
                dbus_name: None,
            },
        }
    }

    /// The [`Timeout`](Self::Timeout) a `call()` answers when its own
    /// deadline runs out.
    pub(crate) fn call_timeout() -> Self {
        Self::Timeout {
            reason: CALL_TIMEOUT.to_owned(),
        }
    }

    /// The [`Timeout`](Self::Timeout) a [`BusProxy::call`](crate::BusProxy::call)
    /// answers when the proxy's deadline runs out.
    pub(crate) fn proxy_call_timeout() -> Self {
        Self::Timeout {
            reason: PROXY_CALL_TIMEOUT.to_owned(),
        }
    }

    /// True if this error is a transient bus-level failure (and therefore
    /// a candidate for retry across a supervisor reconnect).
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }

    /// True if the call got no reply before its own deadline
    /// ([`Timeout`](Self::Timeout)), rather than an answer that was an error.
    ///
    /// False for the bus daemon's `org.freedesktop.DBus.Error.NoReply`: see
    /// [`Timeout`](Self::Timeout) for why the two are kept apart.
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }

    /// True if the bus answered that nothing owns the destination name.
    ///
    /// That is `org.freedesktop.DBus.Error.NameHasNoOwner` for a call sent
    /// `no_auto_start()`, and `org.freedesktop.DBus.Error.ServiceUnknown` for
    /// one the bus refused to activate (the name is not activatable).
    /// `dbus-daemon` and `dbus-broker` both answer `NameHasNoOwner` to a
    /// `NO_AUTO_START` call (measured, #1651 review); `ServiceUnknown` is
    /// accepted as the same answer from a bus that words it so. Either is the
    /// bus's own and says nothing about the object or method called, so a
    /// caller must not read it as an error of the daemon's own.
    ///
    /// False for every other error, including the bus's `NoReply` (a daemon
    /// that exited mid-call is not a name with no owner) and a
    /// [`Permanent`](Self::Permanent) with no D-Bus error name.
    #[must_use]
    pub fn is_no_owner(&self) -> bool {
        matches!(
            self,
            Self::Permanent { dbus_name: Some(name), .. }
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.NameHasNoOwner"
                        | "org.freedesktop.DBus.Error.ServiceUnknown"
                )
        )
    }
}

/// Returns `true` for `zbus::Error` variants that indicate a lost or
/// unavailable connection (transient; the supervisor should reconnect and
/// callers should retry). Single classification point — consumed by both
/// `BusError::from_zbus` and `SharedConnection::with_conn`.
///
/// In zbus 5.x the top-level `Disconnected` variant was removed; the
/// equivalent is `zbus::Error::FDO(Box<fdo::Error::Disconnected>)`.
pub(crate) fn is_transient_zbus_error(err: &zbus::Error) -> bool {
    match err {
        // `InputOutput` is a transport failure on a live connection; zbus 6
        // reports a failed *connect* as `Connection(io error, address)`, which
        // zbus 5 had as `InputOutput` (#1683). zbus 6.6.0 builds it only from
        // the transports' connect step (`address/transport/{unix,tcp,unixexec}.rs`),
        // with the io error that made the socket unreachable, so a retry once
        // the bus is back is the right answer.
        zbus::Error::InputOutput(_) | zbus::Error::Connection(..) => true,
        zbus::Error::FDO(fdo_err) => matches!(**fdo_err, zbus::fdo::Error::Disconnected(_)),
        _ => false,
    }
}

/// Re-tag the error a **method call** this crate sent came back with, so it
/// maps as zbus 5 mapped it (#1469). Apply it to the outcome of
/// `Connection::call_method` / `Proxy::call` / `Proxy::call_with_flags`:
/// `call()`, [`BusProxy::call`](crate::BusProxy::call) and
/// [`CallerCheck`](crate::CallerCheck)'s `GetNameOwner`; and to every
/// subscription, whose `AddMatch` zbus sends through `call_method` too
/// (`connection/mod.rs:1380-1388`): `signals()`, `property()`'s
/// `PropertiesChanged`, and the `NameOwnerChanged` streams of `BusProxy` and
/// `own_name`. Not to anything that answers through an `fdo::Result`
/// (`property()`'s `Get`, `own_name`'s `RequestName`): zbus 5 turned an
/// `fdo`-named reply into `Error::FDO` there as well, so its shape is
/// unchanged and re-tagging it would change it.
///
/// zbus 5 reported every error reply to such a call as
/// `Error::MethodError(name, detail, reply)`, which [`BusError::from_zbus`]
/// maps to `Permanent` with `dbus_name: Some(name)`, the shape every caller in
/// the workspace matches on (`NameHasNoOwner`, `ServiceUnknown`,
/// `UnknownObject`, `AccessDenied`, `NoReply`, …). zbus 6 reports a reply
/// whose name [`zbus::fdo::Error`] defines as `Error::FDO` instead: the
/// conversion runs through `fdo::Error` and only an unknown name falls back
/// to `MethodError` (`zbus-6.6.0/src/error.rs:407-436`, `From<Message> for
/// Error`). Left alone, those replies would reach the `FDO` arm, lose their
/// `dbus_name`, and every one of those matches would silently stop matching.
/// A reply named `org.freedesktop.DBus.Error.Disconnected` would even turn
/// transient and clear the pooled connection, which an answer from a live
/// peer never did.
///
/// So an `FDO` here is wrapped as `Error::DBus`, which `from_zbus` maps to
/// the `MethodError` shape. Only an error reply can be an `FDO` on this path:
/// zbus 6 builds no `fdo::Error` of its own on the way through
/// `call_method`, the transport failures being `InputOutput`: the reader's
/// read error and its drop fail every pending call
/// (`connection/socket_reader.rs:134-136`, `:355-360`), a call registered after
/// that fails with the same error (`connection/pending_method_calls.rs:25-32`),
/// and a reply channel that closes is `BrokenPipe` (`:112-124`).
/// The name is the reply's own, since `fdo::Error` is chosen by it and names
/// itself back with it (`fdo/error.rs:5`, `prefix = "org.freedesktop.DBus.Error"`).
///
/// One thing does not round-trip. zbus 6 turns a reply that had no string body
/// into an `fdo::Error` holding `""`, so "no detail" and "an empty detail"
/// are the same by the time they arrive; `from_zbus` takes both as no detail
/// and uses the name for `reason`, as zbus 5 did for a reply with no body. A
/// reply whose name `fdo::Error` does not define is still a `MethodError` and
/// keeps the difference.
pub(crate) fn reply_error(err: zbus::Error) -> zbus::Error {
    match err {
        zbus::Error::FDO(fdo_err) => zbus::Error::DBus(std::sync::Arc::new(*fdo_err)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// The bus's no-owner answers, and nothing else, read as `is_no_owner`.
    ///
    /// **Falsification:** accept only `NameHasNoOwner` and the
    /// `ServiceUnknown` row fails.
    #[test]
    fn only_the_buss_no_owner_answers_are_no_owner() {
        let named = |name: &str| BusError::Permanent {
            reason: "x".to_owned(),
            dbus_name: Some(name.to_owned()),
        };
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
        ] {
            assert!(named(name).is_no_owner(), "{name}");
        }
        for name in [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.UnknownObject",
        ] {
            assert!(!named(name).is_no_owner(), "{name}");
        }
        assert!(
            !BusError::Permanent {
                reason: "org.freedesktop.DBus.Error.NameHasNoOwner".to_owned(),
                dbus_name: None,
            }
            .is_no_owner()
        );
        assert!(
            !BusError::Transient {
                source: zbus::Error::InterfaceNotFound,
            }
            .is_no_owner()
        );
        assert!(!BusError::call_timeout().is_no_owner());
    }

    #[test]
    fn io_error_is_transient() {
        let io_err = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let bus_err = BusError::from_zbus(zbus::Error::InputOutput(Arc::new(io_err)));
        assert!(bus_err.is_transient(), "InputOutput must be Transient");
    }

    /// zbus 6 reports a failed connect as `Error::Connection` (zbus 5: `InputOutput`),
    /// so it must classify the same way: transient.
    ///
    /// **Falsification:** drop `zbus::Error::Connection(..)` from
    /// `is_transient_zbus_error` and this goes red.
    #[test]
    fn a_failed_connect_is_transient() {
        let address: zbus::address::Address = "unix:path=/nonexistent/hytte-bus-test"
            .parse()
            .expect("parse address");
        let io_err = std::io::Error::from(std::io::ErrorKind::NotFound);
        let raw = zbus::Error::Connection(Arc::new(io_err), Box::new(address));
        assert!(is_transient_zbus_error(&raw));
        assert!(BusError::from_zbus(raw).is_transient());
    }

    #[test]
    fn fdo_disconnected_is_transient() {
        let fdo = zbus::fdo::Error::Disconnected("peer gone".to_owned());
        let bus_err = BusError::from_zbus(zbus::Error::FDO(Box::new(fdo)));
        assert!(bus_err.is_transient(), "FDO Disconnected must be Transient");
    }

    #[test]
    fn service_unknown_is_permanent() {
        // An absent daemon (e.g. UPower disabled) surfaces as ServiceUnknown.
        let raw = zbus::Error::FDO(Box::new(zbus::fdo::Error::ServiceUnknown(
            "org.freedesktop.UPower".to_owned(),
        )));
        assert!(
            !is_transient_zbus_error(&raw),
            "ServiceUnknown must not be treated as transient"
        );
        assert!(
            !BusError::from_zbus(raw).is_transient(),
            "ServiceUnknown must be Permanent"
        );
    }

    #[test]
    fn access_denied_is_permanent() {
        let raw = zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(
            "not authorised".to_owned(),
        )));
        assert!(
            !BusError::from_zbus(raw).is_transient(),
            "AccessDenied must be Permanent"
        );
    }

    #[test]
    fn unknown_object_is_permanent() {
        let raw = zbus::Error::FDO(Box::new(zbus::fdo::Error::UnknownObject(
            "/no/such/object".to_owned(),
        )));
        assert!(
            !BusError::from_zbus(raw).is_transient(),
            "UnknownObject must be Permanent"
        );
    }

    #[test]
    fn method_error_is_permanent_with_dbus_name() {
        // Build a minimal method-call Message to satisfy the MethodError variant's
        // third field.  The message contents are not examined by from_zbus; only
        // the error name and detail string matter.
        let msg = zbus::Message::method_call("/", "Foo").build(&()).unwrap();

        let raw = zbus::Error::MethodError(
            "org.freedesktop.DBus.Error.UnknownMethod"
                .try_into()
                .unwrap(),
            Some("no such method".to_owned()),
            msg,
        );
        let bus_err = BusError::from_zbus(raw);
        match bus_err {
            BusError::Permanent { reason, dbus_name } => {
                assert_eq!(reason, "no such method");
                assert_eq!(
                    dbus_name.as_deref(),
                    Some("org.freedesktop.DBus.Error.UnknownMethod")
                );
            }
            other => panic!("MethodError must be Permanent, got {other:?}"),
        }
    }

    /// The error zbus 6 makes of an error reply named `name` with `body`,
    /// through the same `From<Message>` a method call's reply goes through.
    fn reply(name: &str, body: &str) -> zbus::Error {
        let call = zbus::Message::method_call("/", "Foo")
            .destination(":1.2")
            .build(&())
            .unwrap();
        zbus::Message::error(&call.header(), name)
            .build(&body)
            .unwrap()
            .into()
    }

    /// The same, for a reply with no body at all.
    fn bodyless_reply(name: &str) -> zbus::Error {
        let call = zbus::Message::method_call("/", "Foo")
            .destination(":1.2")
            .build(&())
            .unwrap();
        zbus::Message::error(&call.header(), name)
            .build(&())
            .unwrap()
            .into()
    }

    /// The names the workspace matches `dbus_name` against, each one a name
    /// `fdo::Error` defines, so each one is an `Error::FDO` in zbus 6. Through
    /// `reply_error` every one keeps its name and its detail, the shape zbus 5's
    /// `MethodError` mapped to (#1469).
    ///
    /// **Falsification:** make `reply_error` return its argument unchanged and
    /// every name here maps to `dbus_name: None`.
    #[test]
    fn an_fdo_named_reply_keeps_its_name() {
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.InvalidArgs",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.Failed",
            "org.freedesktop.DBus.Error.Timeout",
            "org.freedesktop.DBus.Error.Spawn.ServiceNotFound",
        ] {
            let raw = reply(name, "the detail");
            assert!(
                matches!(raw, zbus::Error::FDO(_)),
                "zbus reports {name} as an FDO error: {raw:?}"
            );
            match BusError::from_zbus(reply_error(raw)) {
                BusError::Permanent { reason, dbus_name } => {
                    assert_eq!(dbus_name.as_deref(), Some(name));
                    assert_eq!(reason, "the detail", "{name}");
                }
                other => panic!("{name} must be Permanent, got {other:?}"),
            }
        }
    }

    /// A reply named `Disconnected` is an answer from a live peer. zbus 5 had
    /// it as a `MethodError`, which is not transient, so it never cleared the
    /// pooled connection; zbus 6 makes it `FDO(Disconnected)`, which
    /// `is_transient_zbus_error` reads as a lost connection unless
    /// `reply_error` has re-tagged it.
    #[test]
    fn a_disconnected_reply_is_not_a_lost_connection() {
        let raw = reply("org.freedesktop.DBus.Error.Disconnected", "from the peer");
        let tagged = reply_error(raw);
        assert!(!is_transient_zbus_error(&tagged), "{tagged:?}");
        assert!(matches!(
            BusError::from_zbus(tagged),
            BusError::Permanent { dbus_name: Some(name), .. }
                if name == "org.freedesktop.DBus.Error.Disconnected"
        ));
    }

    /// An `fdo`-named reply with no body arrives holding `""`, so the name
    /// stands in for the detail, as zbus 5 did for a reply with no body.
    #[test]
    fn an_fdo_named_reply_without_a_detail_reads_as_its_name() {
        let name = "org.freedesktop.DBus.Error.ServiceUnknown";
        match BusError::from_zbus(reply_error(bodyless_reply(name))) {
            BusError::Permanent { reason, dbus_name } => {
                assert_eq!(reason, name);
                assert_eq!(dbus_name.as_deref(), Some(name));
            }
            other => panic!("expected Permanent, got {other:?}"),
        }
    }

    /// A name `fdo::Error` does not define is still a `MethodError`, which
    /// `reply_error` leaves alone, with the detail and its absence intact.
    #[test]
    fn a_reply_of_another_domain_is_untouched() {
        let name = "org.bluez.Error.AlreadyExists";
        let raw = reply_error(reply(name, "Already Exists"));
        assert!(matches!(raw, zbus::Error::MethodError(..)), "{raw:?}");
        match BusError::from_zbus(raw) {
            BusError::Permanent { reason, dbus_name } => {
                assert_eq!(reason, "Already Exists");
                assert_eq!(dbus_name.as_deref(), Some(name));
            }
            other => panic!("expected Permanent, got {other:?}"),
        }
        match BusError::from_zbus(reply_error(bodyless_reply(name))) {
            BusError::Permanent { reason, .. } => assert_eq!(reason, name),
            other => panic!("expected Permanent, got {other:?}"),
        }
    }

    /// Off the method-call paths an `FDO` keeps the shape it always had:
    /// `property()`'s `Get` and `own_name`'s `RequestName` get theirs through
    /// `fdo::Result` APIs (`PropertiesProxy::get`, `DBusProxy`), which zbus 5
    /// turned into `Error::FDO` as well, with no `dbus_name` and `name: detail`
    /// as the reason. `reply_error` is not applied there, so that does not
    /// change.
    #[test]
    fn an_fdo_error_off_the_call_paths_keeps_its_shape() {
        match BusError::from_zbus(reply("org.freedesktop.DBus.Error.ServiceUnknown", "gone")) {
            BusError::Permanent { reason, dbus_name } => {
                assert_eq!(reason, "org.freedesktop.DBus.Error.ServiceUnknown: gone");
                assert_eq!(dbus_name, None);
            }
            other => panic!("expected Permanent, got {other:?}"),
        }
    }

    /// The deadline is a variant, not a string: a `zbus` `Failure` that reads
    /// exactly like it is still an ordinary `Permanent`, and the `Timeout`
    /// the call path builds is recognised by its type whatever it says.
    ///
    /// **Falsification:** make `is_timeout` match `Permanent` with a
    /// `reason` of `"call timeout"` (the string coupling #1551 removed) and
    /// the first assertion fails.
    #[test]
    fn a_timeout_is_its_variant_not_its_wording() {
        let lookalike = BusError::from_zbus(zbus::Error::Failure(CALL_TIMEOUT.into()));
        assert!(
            !lookalike.is_timeout(),
            "a zbus Failure is an answer, whatever it says: {lookalike:?}"
        );

        for timeout in [BusError::call_timeout(), BusError::proxy_call_timeout()] {
            assert!(timeout.is_timeout(), "{timeout:?}");
            assert!(
                !timeout.is_transient(),
                "a deadline is not a lost connection, so no RetryPolicy retries it"
            );
        }
    }

    /// The wording the deadline had while it was a `Permanent` (#1551): every
    /// toast and log line formats a `BusError` with `Display`, so the variant
    /// must not change what they read.
    #[test]
    fn a_timeout_displays_as_it_did_before_it_had_a_variant() {
        assert_eq!(
            BusError::call_timeout().to_string(),
            "bus operation permanently failed: call timeout"
        );
        assert_eq!(
            BusError::proxy_call_timeout().to_string(),
            "bus operation permanently failed: proxy call timeout"
        );
    }
}

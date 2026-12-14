#![cfg(feature = "system-tests")]
//! The four `AddMatch` re-tags (#1683, from #1469).
//!
//! zbus 6 sends a subscription's `AddMatch` through `call_method`, and reports
//! an error reply whose name `zbus::fdo::Error` defines as `Error::FDO`. Left
//! as that, `BusError::from_zbus` would drop the reply's name and keep only
//! `fdo::Error`'s own text. `hytte_bus::error::reply_error` re-tags it as
//! `Error::DBus`, which maps to the `MethodError` shape zbus 5 produced: the
//! reply's detail as the `reason`. Four sites do it, one per subscription
//! primitive: `signals()`, `property()`, `proxy()` and `own_name()`.
//!
//! Each of those loops answers a refused `AddMatch` by logging the `BusError`
//! and backing off, so the log line is the only place its shape is visible
//! from outside the crate. These tests make a real `dbus-daemon` refuse the
//! `AddMatch` with the named error `LimitsExceeded` (the broker's
//! `max_match_rules_per_connection` quota) and read the `error` field of the
//! line each loop logs.
//!
//! A quota, measured: a quota of 1 lets the first subscription through
//! (building the connection spends none), so 0 is the value that refuses all
//! four. `dbus_name` itself is not in any log line; what the line does carry is
//! the `reason`, and that is where the two shapes differ: re-tagged, it is the
//! broker's detail; untagged, it is `fdo::Error`'s text, which leads with the
//! error's name.
//!
//! The capture is a process-global `tracing` subscriber (the loops run on the
//! runtime's worker threads, where a thread-local default is not seen), so
//! every test filters its lines by a destination name of its own.

mod common;

use common::ephemeral_bus_configured;
use hytte_bus::test_support::SharedConnection;
use hytte_bus::{own_name_with, property_with, proxy_with, signals_with};
use std::fmt::Write as _;
use std::sync::{Mutex, Once};
use std::time::Duration;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// The text of the quota refusal, once `reply_error` has made it a `Permanent`
/// whose `reason` is the broker's own detail. `dbus_name` is not in a log line;
/// this `reason` is what tells the re-tagged shape from the untagged one.
const REFUSAL: &str =
    "error=bus operation permanently failed: Connection \":1.0\" is not allowed to add more match rules";

/// The broker config: no match rule at all per connection.
const NO_RULES: &str = "<limit name=\"max_match_rules_per_connection\">0</limit>";

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();

/// Records every event as one `field=value ...` line.
struct Capture;

struct Render(String);

impl Visit for Render {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl Subscriber for Capture {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        meta.target().starts_with("hytte_bus")
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut render = Render(String::new());
        event.record(&mut render);
        LINES.lock().expect("lines").push(render.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

fn install_capture() {
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(Capture).expect("install the capture");
    });
}

/// The first captured line that names `needle`, waited for.
async fn line_naming(needle: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let found = LINES
            .lock()
            .expect("lines")
            .iter()
            .find(|line| line.contains(needle))
            .cloned();
        if let Some(line) = found {
            return line;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no log line naming {needle} within the budget; got {:#?}",
            LINES.lock().expect("lines")
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A refused `AddMatch` keeps the broker's own words: the line carries the
/// detail the broker sent, not `fdo::Error`'s `Display`, which would lead with
/// the error's name.
fn assert_reply_shape(line: &str) {
    assert!(line.contains(REFUSAL), "{line}");
    assert!(
        !line.contains("org.freedesktop.DBus.Error"),
        "the reply's error name leaked into the reason, so it was not re-tagged: {line}"
    );
}

/// **Falsification:** remove the `.map_err(crate::error::reply_error)` at the
/// `receive_signal` in `signals.rs`'s `run_subscription` and the line reads
/// the `fdo::Error` text instead.
#[tokio::test(flavor = "multi_thread")]
async fn signals_keeps_the_name_of_a_refused_add_match() {
    install_capture();
    let (conn, _guard) = ephemeral_bus_configured(NO_RULES).await;
    let shared = SharedConnection::for_test_session(conn);
    let _sub = signals_with(&shared, "mov.vibec0re.test.RefusedSignals")
        .at_path("/p")
        .iface("mov.vibec0re.test.I")
        .signal("Ping")
        .start();
    assert_reply_shape(&line_naming("mov.vibec0re.test.RefusedSignals").await);
}

/// **Falsification:** remove the `.map_err(reply_error)` after
/// `receive_properties_changed` in `property.rs`'s
/// `subscribe_properties_changed`.
#[tokio::test(flavor = "multi_thread")]
async fn property_keeps_the_name_of_a_refused_add_match() {
    install_capture();
    let (conn, _guard) = ephemeral_bus_configured(NO_RULES).await;
    let shared = SharedConnection::for_test_session(conn);
    let _prop = property_with::<u32>(&shared, "mov.vibec0re.test.RefusedProperty")
        .at_path("/p")
        .iface("mov.vibec0re.test.I")
        .name("Value")
        .start();
    assert_reply_shape(&line_naming("mov.vibec0re.test.RefusedProperty").await);
}

/// **Falsification:** remove the `.map_err(reply_error)` after
/// `MessageStream::for_match_rule` in `proxy.rs`'s `subscribe_noc`.
#[tokio::test(flavor = "multi_thread")]
async fn proxy_keeps_the_name_of_a_refused_add_match() {
    install_capture();
    let (conn, _guard) = ephemeral_bus_configured(NO_RULES).await;
    let shared = SharedConnection::for_test_session(conn);
    let _proxy = proxy_with(&shared, "mov.vibec0re.test.RefusedProxy")
        .at_path("/p")
        .iface("mov.vibec0re.test.I")
        .build()
        .await;
    assert_reply_shape(&line_naming("mov.vibec0re.test.RefusedProxy").await);
}

/// **Falsification:** remove the `.map_err(crate::error::reply_error)` after
/// `MessageStream::for_match_rule` in `own.rs`'s `run_ownership`.
#[tokio::test(flavor = "multi_thread")]
async fn own_name_keeps_the_name_of_a_refused_add_match() {
    install_capture();
    let (conn, _guard) = ephemeral_bus_configured(NO_RULES).await;
    let shared = SharedConnection::for_test_session(conn);
    let _state = own_name_with(&shared, "mov.vibec0re.test.RefusedOwn").start();
    assert_reply_shape(&line_naming("mov.vibec0re.test.RefusedOwn").await);
}

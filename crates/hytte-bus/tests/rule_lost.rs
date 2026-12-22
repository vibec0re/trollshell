#![cfg(feature = "system-tests")]
//! A rule that goes with a reconnect and is then refused (#1710):
//! [`SignalSubscription::unsubscribed`] and
//! [`SignalSubscription::is_subscribed`] report it, and nothing else does.
//!
//! When a subscription's rule is lost and the bus refuses the rebuild, the
//! subscription task backs off and retries with no deadline. It sends no
//! [`SignalItem::Resubscribed`], because that marker is queued only once a
//! rebuild lands, and `subscribed()` just goes back to pending, which a
//! consumer that has already seen it resolve never asks again. These tests
//! hold the other edge to that sequence against a real `dbus-daemon`.
//!
//! **How the bus is made to refuse only the rebuild.** The broker gets a
//! per-connection `max_match_rules_per_connection` quota exactly as large as
//! the subscription needs, so the first connection takes the rule. The
//! replacement connection has its whole quota spent on fillers before it is
//! installed: rules nothing listens to, each with its own member, because
//! zbus sends one `AddMatch` per distinct rule per connection. `fill_quota`
//! asserts that every filler lands and that one more is refused, which is how
//! the test knows the replacement started with no rule of its own and that
//! the quota applies. Releasing the fillers goes through
//! [`zbus::AsyncDrop::async_drop`], which waits for the `RemoveMatch` reply. A
//! plain `drop` only queues it.
//!
//! **What a subscription costs.** It depends on the destination. zbus resolves
//! a well-known destination's owner through a `NameOwnerChanged` rule of its
//! own, added before the signal's, so a subscription to one costs two rules
//! (`zbus-6.6.0/src/proxy/mod.rs:1197-1290`). A unique-name destination costs
//! one. That is why the first test listens to a peer by its unique name, under
//! a quota of 1, and the second, which listens to the bus itself as the
//! shell's `NameOwnerChanged` watches do, runs under a quota of 2. A peer that
//! owned a well-known name would not fit under a quota of 1 at all: zbus adds
//! a `NameAcquired` and a `NameLost` rule to request it.
//!
//! The refusal itself is read off the subscription task's log line, the only
//! place it shows from outside the crate. The capture is a process-global
//! `tracing` subscriber (the task runs on the runtime's worker threads, where
//! a thread-local default is not seen), a copy of `addmatch_refused.rs`'s, so
//! each test filters its lines by a destination of its own.
//!
//! [`SignalSubscription::unsubscribed`]: hytte_bus::SignalSubscription::unsubscribed
//! [`SignalSubscription::is_subscribed`]: hytte_bus::SignalSubscription::is_subscribed

mod common;

use common::{connect, ephemeral_bus_configured, restart_on_same_address};
use futures_util::{FutureExt, Stream, StreamExt};
use hytte_bus::test_support::SharedConnection;
use hytte_bus::{SignalItem, SignalSubscription, signals_with};
use std::fmt::Write as _;
use std::sync::{Mutex, Once};
use std::time::Duration;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

const PATH: &str = "/mov/vibec0re/test/Emitter";
const IFACE: &str = "mov.vibec0re.test.Emitter";

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

/// The broker's reply to an `AddMatch` past the quota, as the subscription
/// task's log line carries it.
const REFUSED: &str = "is not allowed to add more match rules";

/// The subscription task's line for a failed attempt.
const COULD_NOT: &str = "bus subscription could not be established";

/// Liveness guard for one await. Not a latency assertion: the suite runs
/// beside whole-workspace compiles in CI.
const BUDGET: Duration = Duration::from_secs(30);

/// How long a refused rebuild is watched for a marker, an emission or a
/// `subscribed()`. A bounded negative: a runtime too slow to retry in this
/// window passes it vacuously, never spuriously. At the crate's ramp
/// (250 ms, then 500 ms) the task makes two or three refused attempts in it.
const OUTAGE: Duration = Duration::from_secs(1);

// ── Log capture ──────────────────────────────────────────────────────────────

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();

/// Records every `hytte_bus` event as one `field=value ...` line.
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

/// The first line saying an attempt to subscribe to `dest` was refused past
/// the quota, waited for.
///
/// The task logs a failed attempt at the 1st, 2nd, 4th, 8th, … of a streak,
/// so a refusal that comes after an attempt or two that failed for another
/// reason (the second test's dead connection) is logged by the 2nd or the
/// 4th. Hence the longer budget.
async fn refusal_for(dest: &str) -> String {
    let needle = format!("dest={dest:?} ");
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    loop {
        let found = LINES
            .lock()
            .expect("lines")
            .iter()
            .find(|line| line.contains(&needle) && line.contains(REFUSED))
            .cloned();
        if let Some(line) = found {
            return line;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no refused attempt naming {dest} within the budget; got {:#?}",
            LINES.lock().expect("lines")
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// A broker config allowing `n` match rules per connection.
fn quota(n: usize) -> String {
    format!("<limit name=\"max_match_rules_per_connection\">{n}</limit>")
}

/// Spend all `quota` of `conn`'s match rules on fillers, and check one more
/// is refused. See the module doc.
async fn fill_quota(conn: &zbus::Connection, quota: usize) -> Vec<zbus::MessageStream> {
    let rule = |i: usize| {
        format!("type='signal',interface='mov.vibec0re.test.Filler',member='Filler{i}'")
    };
    let mut fillers = Vec::with_capacity(quota);
    for i in 0..quota {
        let filler = zbus::MessageStream::for_match_rule(rule(i).as_str(), conn, None)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "filler {} of {quota} was refused ({e}): the replacement connection did \
                     not start with an empty quota",
                    i + 1
                )
            });
        fillers.push(filler);
    }
    assert!(
        zbus::MessageStream::for_match_rule(rule(quota).as_str(), conn, None)
            .await
            .is_err(),
        "a rule past the quota was accepted, so the broker is not enforcing it"
    );
    fillers
}

/// Give `fillers`' rules back, waiting until the broker has removed each.
async fn release(fillers: Vec<zbus::MessageStream>) {
    for filler in fillers {
        within("the filler's RemoveMatch", zbus::AsyncDrop::async_drop(filler)).await;
    }
}

async fn within<F: Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(BUDGET, fut)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// The next item on `items`.
async fn next_item<S>(items: &mut S, what: &str) -> SignalItem
where
    S: Stream<Item = SignalItem> + Unpin,
{
    within(what, items.next())
        .await
        .unwrap_or_else(|| panic!("the stream ended while waiting for {what}"))
}

/// The `u32` of the next emission on `items`. A marker is a failure.
async fn next_value<S>(items: &mut S, what: &str) -> u32
where
    S: Stream<Item = SignalItem> + Unpin,
{
    match next_item(items, what).await {
        SignalItem::Event(evt) => evt.body.body().deserialize().expect("decode the value"),
        other => panic!("expected an emission while waiting for {what}, got {other:?}"),
    }
}

/// Wait for the bus's `NameOwnerChanged` for `name`, skipping the ones for
/// other connections. A marker is a failure.
async fn owner_change_of<S>(items: &mut S, name: &str)
where
    S: Stream<Item = SignalItem> + Unpin,
{
    let what = format!("the NameOwnerChanged for {name}");
    loop {
        match next_item(items, &what).await {
            SignalItem::Event(evt) => {
                let (changed, _old, _new): (String, String, String) =
                    evt.body.body().deserialize().expect("decode NameOwnerChanged");
                if changed == name {
                    return;
                }
            }
            other => panic!("expected an emission while waiting for {what}, got {other:?}"),
        }
    }
}

/// A connection the bus announces with a `NameOwnerChanged` for its unique
/// name, returned with that name. It adds no match rule.
async fn newcomer(address: &str) -> (zbus::Connection, String) {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("build a client connection");
    let name = conn.unique_name().expect("a unique name").to_string();
    (conn, name)
}

/// Step 4 of both tests: for [`OUTAGE`], the refused rebuild must stay
/// pending, and nothing at all may arrive on `items`.
async fn assert_outage<S>(sub: &SignalSubscription, items: &mut S)
where
    S: Stream<Item = SignalItem> + Unpin,
{
    let outage = tokio::time::timeout(OUTAGE, async {
        tokio::select! {
            () = sub.subscribed() => "subscribed() resolved".to_owned(),
            item = items.next() => format!("an item arrived: {item:?}"),
        }
    })
    .await;
    if let Ok(what) = outage {
        panic!("while every rebuild was being refused, {what}");
    }
    assert!(
        !sub.is_subscribed(),
        "is_subscribed() read true while every rebuild was being refused"
    );
}

/// Step 6 of both tests: the rebuild has landed. `subscribed()` resolves,
/// the rebuild's marker is already queued when it does, and the state reads
/// subscribed again.
async fn assert_landed<S>(sub: &SignalSubscription, items: &mut S)
where
    S: Stream<Item = SignalItem> + Unpin,
{
    within("subscribed() once the quota has room", sub.subscribed()).await;
    // `unconstrained` so tokio's cooperative budget cannot answer for the
    // channel. The marker is queued before the rebuild counts as subscribed,
    // so it must already be there: no wait.
    let queued = tokio::task::unconstrained(items.next()).now_or_never();
    assert!(
        matches!(queued, Some(Some(SignalItem::Resubscribed))),
        "the rebuild's Resubscribed marker must be queued by the time subscribed() resolves, \
         ahead of anything else; got {queued:?}"
    );
    assert!(sub.is_subscribed(), "is_subscribed() read false once the rebuild landed");
    assert!(
        tokio::task::unconstrained(sub.unsubscribed())
            .now_or_never()
            .is_none(),
        "unsubscribed() still resolved once the rebuild landed"
    );
}

// ── The tests ────────────────────────────────────────────────────────────────

/// **The #1710 case, with the connection swapped under the subscription.**
/// The rule is in; a replacement connection whose quota is already spent is
/// installed, as the supervisor installs one; the rebuild on it is refused
/// and retried. Through all of it `unsubscribed()` resolves and
/// `is_subscribed()` reads `false`, while the item stream says nothing and
/// `subscribed()` stays pending. Once the quota has room, the rule lands
/// behind its marker and the state flips back.
///
/// The old connection stays up here, so the task's teardown comes from the
/// epoch advancing; [`a_rule_refused_after_a_real_daemon_restart_reads_as_unsubscribed_until_it_lands`]
/// is the stream-end arm.
///
/// **Falsification:**
/// - Make `unsubscribed()` latch (answer the state it was asked in), or
///   delete the `live.send_replace(false)` after the drain in
///   `run_subscription`: step 3 times out.
/// - Send `Resubscribed` on the task's subscribe-error arm: step 4 fails on
///   the marker.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_refused_after_a_reconnect_reads_as_unsubscribed_until_it_lands() {
    install_capture();
    let (conn_a, guard) = ephemeral_bus_configured(&quota(1)).await;
    let shared = SharedConnection::for_test_session(conn_a);
    // A peer with no well-known name, listened to by its unique name: one
    // rule, and the peer itself needs none (see the module doc).
    let peer = zbus::connection::Builder::address(guard.address.as_str())
        .build()
        .await
        .expect("build the peer connection");
    let dest = peer.unique_name().expect("the peer's unique name").to_string();
    let emit = async |value: u32| {
        peer.emit_signal(None::<&str>, PATH, IFACE, "Ping", &value)
            .await
            .expect("emit signal");
    };

    // 1. Subscribe and see it in.
    let sub = signals_with(&shared, dest.as_str())
        .at_path(PATH)
        .iface(IFACE)
        .signal("Ping")
        .start();
    let mut items = sub.items();
    within("the first subscribed()", sub.subscribed()).await;
    assert!(sub.is_subscribed(), "is_subscribed() read false with the rule in");
    let mut gone = std::pin::pin!(sub.unsubscribed());
    assert!(
        gone.as_mut().now_or_never().is_none(),
        "unsubscribed() resolved with the rule in"
    );
    emit(1).await;
    assert_eq!(next_value(&mut items, "the emission with the rule in").await, 1);

    // 2. Install a replacement whose quota is used up.
    let conn_b = connect(&guard.address).await;
    let fillers = fill_quota(&conn_b, 1).await;
    shared.install_fresh_connection_for_test(conn_b).await;

    // 3. The rule reads as gone, and the rebuild was refused: the task's line
    // for it names this destination.
    within("unsubscribed() after the reconnect", gone).await;
    assert!(!sub.is_subscribed(), "is_subscribed() read true after the reconnect");
    let line = refusal_for(&dest).await;
    assert!(line.contains(COULD_NOT), "{line}");

    // 4. While it is refused, nothing comes: not a marker, not the emission
    // made in the meantime, and not `subscribed()`.
    emit(2).await;
    assert_outage(&sub, &mut items).await;

    // 5. Give the quota room.
    release(fillers).await;

    // 6. The rule lands behind its marker, and is live: what the peer emits
    // now is delivered, and the emission made while it was out never is.
    assert_landed(&sub, &mut items).await;
    emit(3).await;
    assert_eq!(
        next_value(&mut items, "the emission after the rebuild landed").await,
        3,
        "an emission made after subscribed() resolved again was lost"
    );
}

/// **The #1710 sequence end to end.** The shell's own case: a watch on the
/// bus's `NameOwnerChanged` (the rule six of `hytte-services`' consumers
/// share), a real `dbus-daemon` restart on the same address, and a broker
/// that refuses the rule on the connection that replaces the dead one.
///
/// No supervisor runs, as in `subscribed.rs`'s
/// `after_the_bus_dies_subscribed_waits_for_the_replacement_rule`: the test
/// installs the replacement itself once the task has seen the death, so
/// nothing can open a connection to the host's own session bus in between.
/// Noticing the death is left to the subscription task, through its stream
/// ending.
///
/// **Falsification:** delete the `live.send_replace(false)` after the drain
/// in `run_subscription` and step 3 times out; send `Resubscribed` on the
/// subscribe-error arm and step 4 fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_refused_after_a_real_daemon_restart_reads_as_unsubscribed_until_it_lands() {
    install_capture();
    // Two: zbus resolves the owner of a well-known destination through a rule
    // of its own (see the module doc).
    let (conn_a, guard_a) = ephemeral_bus_configured(&quota(2)).await;
    let shared = SharedConnection::for_test_session(conn_a);

    // 1. Subscribe and see it in.
    let sub = signals_with(&shared, BUS)
        .at_path(BUS_PATH)
        .iface(BUS)
        .signal("NameOwnerChanged")
        .start();
    let mut items = sub.items();
    within("the first subscribed()", sub.subscribed()).await;
    assert!(sub.is_subscribed(), "is_subscribed() read false with the rule in");
    let mut gone = std::pin::pin!(sub.unsubscribed());
    assert!(
        gone.as_mut().now_or_never().is_none(),
        "unsubscribed() resolved with the rule in"
    );
    let (_first, first) = newcomer(&guard_a.address).await;
    owner_change_of(&mut items, &first).await;

    // 2. The daemon restarts. The subscription task notices on its own: its
    // stream ends.
    let (conn_b, guard_b) = restart_on_same_address(guard_a).await;
    within("unsubscribed() after the daemon died", gone).await;
    assert!(!sub.is_subscribed(), "is_subscribed() read true after the daemon died");

    // 3. The replacement, its quota used up, goes in where the supervisor
    // would put it, and the rebuild on it is refused.
    let fillers = fill_quota(&conn_b, 2).await;
    shared.install_fresh_connection_for_test(conn_b).await;
    let line = refusal_for(BUS).await;
    assert!(line.contains(COULD_NOT), "{line}");
    assert!(
        tokio::task::unconstrained(sub.unsubscribed())
            .now_or_never()
            .is_some(),
        "unsubscribed() was pending while the rebuild was refused"
    );

    // 4. While it is refused, nothing comes, not even the bus announcing a
    // newcomer.
    let (_unseen, _) = newcomer(&guard_b.address).await;
    assert_outage(&sub, &mut items).await;

    // 5. Give the quota room.
    release(fillers).await;

    // 6. The rule lands behind its marker, and is live.
    assert_landed(&sub, &mut items).await;
    let (_second, second) = newcomer(&guard_b.address).await;
    owner_change_of(&mut items, &second).await;
}

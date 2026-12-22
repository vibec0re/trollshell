#![cfg(feature = "system-tests")]
//! A rule that goes with a reconnect and is then refused (#1710):
//! [`SignalSubscription::unsubscribed`] and
//! [`SignalSubscription::is_subscribed`] report it, and nothing else in the API
//! does.
//!
//! When a subscription's rule is lost and the bus refuses the rebuild, the
//! subscription task backs off and retries with no deadline. It sends no
//! [`SignalItem::Resubscribed`], because that marker is queued only once a
//! rebuild lands, and `subscribed()` just goes back to pending, which a
//! consumer that has already seen it resolve never asks again. These tests
//! hold the other edge to that sequence against a real `dbus-daemon`.
//!
//! **How the bus is made to refuse only the rebuild.** The broker allows one
//! match rule per connection (`max_match_rules_per_connection`), which is
//! what each subscription here costs, so the first connection takes the rule.
//! The replacement connection has its one rule spent on a filler before it is
//! installed: a rule with a member nothing emits, distinct from the
//! subscription's because zbus sends one `AddMatch` per distinct rule per
//! connection. `use_up_quota` asserts that the filler lands and that a second
//! rule is refused, which is how the test knows the replacement started with
//! no rule of its own and that the quota applies. Releasing the filler goes
//! through [`zbus::AsyncDrop::async_drop`], which waits for the `RemoveMatch`
//! reply. A plain `drop` only queues it.
//!
//! **What a subscription costs.** Measured under a quota of 3, with fillers
//! counting what is left: a subscription to the bus's own
//! `org.freedesktop.DBus` costs one rule, and so does one to a unique name. A
//! subscription to any other well-known name costs two, because zbus first
//! adds a `NameOwnerChanged` rule of its own to resolve the owner
//! (`zbus-6.6.0/src/proxy/mod.rs:1197-1290`). Owning a well-known name costs
//! two as well (a `NameAcquired` and a `NameLost` rule, `connection/mod.rs:930-937`),
//! and a fresh connection holds none. That is why the first test listens to
//! its peer by the peer's unique name: under a quota of 1, a peer that owned a
//! name could not get one, and a subscription to that name would not fit.
//!
//! The refusal itself is read off the subscription task's log line, the only
//! place it shows from outside the crate. The capture is a process-global
//! `tracing` subscriber (the task runs on the runtime's worker threads, where
//! a thread-local default is not seen), a copy of `addmatch_refused.rs`'s, so
//! each test filters its lines by a destination of its own. That filter is
//! all there is: the line names the destination but neither the path nor the
//! member (`backoff.rs`' `back_off_resubscribe` logs `what`, `dest`, `error`,
//! `attempt` and `retry_in_ms`), and every new `dbus-daemon` hands its unique
//! names out from the start again. So the first test, which listens to a
//! unique name, owns the filter only while no other test here listens to
//! one; a test added here must listen to a well-known name of its own.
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

/// The crate's retry ramp's ceiling, `backoff.rs`' `RAMP_CAP` (crate-private).
const RAMP_CEILING: Duration = Duration::from_secs(30);

/// Liveness guard for a rebuild landing once the quota has room. The task
/// retries on the crate's ramp, so the attempt that lands can be a full
/// [`RAMP_CEILING`] after the release however slow the runner. [`BUDGET`] on
/// top of that is the guard.
const LANDING: Duration = RAMP_CEILING.saturating_add(BUDGET);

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
/// and only those. Both tests arrange for the refusal to be the streak's 1st
/// or 2nd attempt, so it is always logged and comes within one ramp step:
/// the first test's replacement goes in before the task can try it, and the
/// second's goes in with at most one attempt, on the dead connection, made
/// ahead of it (see there). The deadline is a liveness guard.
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

/// The broker config both tests run under: one match rule per connection,
/// what each test's subscription costs (see the module doc).
const ONE_RULE: &str = "<limit name=\"max_match_rules_per_connection\">1</limit>";

/// Spend `conn`'s one match rule on a filler, and check a second rule is
/// refused. See the module doc.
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

/// Give the filler's rule back, waiting until the broker has removed it.
async fn release(filler: zbus::MessageStream) {
    within(
        "the filler's RemoveMatch",
        zbus::AsyncDrop::async_drop(filler),
    )
    .await;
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
                let (changed, _old, _new): (String, String, String) = evt
                    .body
                    .body()
                    .deserialize()
                    .expect("decode NameOwnerChanged");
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
///
/// This cannot see the two writes behind it swapped (the handshake before the
/// marker): the task makes them with no await in between, so by the time this
/// thread wakes the marker is there either way. `signals.rs`'s
/// `the_marker_is_queued_before_the_rebuild_counts_as_subscribed` pins that
/// order by stopping the writer between the two.
async fn assert_landed<S>(sub: &SignalSubscription, items: &mut S)
where
    S: Stream<Item = SignalItem> + Unpin,
{
    tokio::time::timeout(LANDING, sub.subscribed())
        .await
        .expect("timed out waiting for subscribed() once the quota has room");
    // `unconstrained` so tokio's cooperative budget cannot answer for the
    // channel. The marker is queued before the rebuild counts as subscribed,
    // so it must already be there: no wait.
    let queued = tokio::task::unconstrained(items.next()).now_or_never();
    assert!(
        matches!(queued, Some(Some(SignalItem::Resubscribed))),
        "the rebuild's Resubscribed marker must be queued by the time subscribed() resolves, \
         ahead of anything else; got {queued:?}"
    );
    assert!(
        sub.is_subscribed(),
        "is_subscribed() read false once the rebuild landed"
    );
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
///   delete the `rule.publish_torn_down()` after the drain in
///   `run_subscription`: step 3 times out. Moving that write into the
///   subscribe-error arm instead leaves this test green, since every rebuild
///   here is refused; the second test is the one that sees it.
/// - Send `Resubscribed` on the task's subscribe-error arm: step 4 fails on
///   the marker.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_refused_after_a_reconnect_reads_as_unsubscribed_until_it_lands() {
    install_capture();
    let (conn_a, guard) = ephemeral_bus_configured(ONE_RULE).await;
    let shared = SharedConnection::for_test_session(conn_a);
    // A peer with no well-known name, listened to by its unique name: one
    // rule, and the peer itself needs none (see the module doc).
    let peer = zbus::connection::Builder::address(guard.address.as_str())
        .build()
        .await
        .expect("build the peer connection");
    let dest = peer
        .unique_name()
        .expect("the peer's unique name")
        .to_string();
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
    assert!(
        sub.is_subscribed(),
        "is_subscribed() read false with the rule in"
    );
    let mut gone = std::pin::pin!(sub.unsubscribed());
    assert!(
        gone.as_mut().now_or_never().is_none(),
        "unsubscribed() resolved with the rule in"
    );
    emit(1).await;
    assert_eq!(
        next_value(&mut items, "the emission with the rule in").await,
        1
    );

    // 2. Install a replacement whose quota is used up.
    let conn_b = connect(&guard.address).await;
    let filler = use_up_quota(&conn_b).await;
    shared.install_fresh_connection_for_test(conn_b).await;

    // 3. The rule reads as gone, and the rebuild was refused: the task's line
    // for it names this destination.
    within("unsubscribed() after the reconnect", gone).await;
    assert!(
        !sub.is_subscribed(),
        "is_subscribed() read true after the reconnect"
    );
    let line = refusal_for(&dest).await;
    assert!(line.contains(COULD_NOT), "{line}");

    // 4. While it is refused, nothing comes: not a marker, not the emission
    // made in the meantime, and not `subscribed()`.
    emit(2).await;
    assert_outage(&sub, &mut items).await;

    // 5. Give the quota room.
    release(filler).await;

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
/// **The pool's lock is held from before the restart until the replacement
/// is queued to go in**, so the task can make no attempt in between. That
/// buys two things:
///
/// - **Step 2 sees the teardown's own write.** No attempt can fail while the
///   lock is held, so the loss reads as one only if the task publishes it
///   the moment its stream ends, before any attempt. Where a rebuild would
///   land first time, nothing else would publish it.
/// - **Step 3 does not depend on how long the restart takes.** The install
///   is queued on the lock before the lock is let go, and the lock is FIFO,
///   so at most one attempt (on the dead connection, if the task queued
///   first) comes ahead of it, and that attempt's own clean-up queues behind
///   it. The refusal is then the 1st or 2nd attempt of the task's streak,
///   which the task always logs, and the streak is short when the quota gets
///   room. Without the lock, a slow restart let the task fail on the dead
///   connection for as long as it took, into attempts it does not log, and
///   the next attempt after the release could be up to the ramp's 30 s
///   ceiling away.
///
/// **Falsification:**
/// - Move the `rule.publish_torn_down()` after the drain in
///   `run_subscription` into the subscribe-error arm, or delete it: step 2
///   times out.
/// - Send `Resubscribed` on the subscribe-error arm: step 4 fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_refused_after_a_real_daemon_restart_reads_as_unsubscribed_until_it_lands() {
    install_capture();
    let (conn_a, guard_a) = ephemeral_bus_configured(ONE_RULE).await;
    let shared = SharedConnection::for_test_session(conn_a);

    // 1. Subscribe and see it in.
    let sub = signals_with(&shared, BUS)
        .at_path(BUS_PATH)
        .iface(BUS)
        .signal("NameOwnerChanged")
        .start();
    let mut items = sub.items();
    within("the first subscribed()", sub.subscribed()).await;
    assert!(
        sub.is_subscribed(),
        "is_subscribed() read false with the rule in"
    );
    let mut gone = std::pin::pin!(sub.unsubscribed());
    assert!(
        gone.as_mut().now_or_never().is_none(),
        "unsubscribed() resolved with the rule in"
    );
    let (_first, first) = newcomer(&guard_a.address).await;
    owner_change_of(&mut items, &first).await;

    // 2. The daemon restarts, with the pool's lock held so the task can make
    // no attempt on either bus. It notices on its own (its stream ends), and
    // the teardown alone must read as the rule going.
    let held = shared.hold_lock_for_test().await;
    let (conn_b, guard_b) = restart_on_same_address(guard_a).await;
    within(
        "unsubscribed() after the daemon died, with every attempt held at the pool's lock",
        gone,
    )
    .await;
    assert!(
        !sub.is_subscribed(),
        "is_subscribed() read true after the daemon died"
    );

    // 3. The replacement, its quota used up, goes in where the supervisor
    // would put it, and the rebuild on it is refused. The install is queued on
    // the lock before the lock is let go: polled once, it waits in the lock's
    // queue (`unconstrained`, so tokio's budget cannot stop it before it gets
    // there).
    let filler = use_up_quota(&conn_b).await;
    let mut install = std::pin::pin!(tokio::task::unconstrained(
        shared.install_fresh_connection_for_test(conn_b)
    ));
    assert!(
        install.as_mut().now_or_never().is_none(),
        "the replacement went in while the test held the pool's lock"
    );
    drop(held);
    within("the replacement's install", install).await;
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
    release(filler).await;

    // 6. The rule lands behind its marker, and is live.
    assert_landed(&sub, &mut items).await;
    let (_second, second) = newcomer(&guard_b.address).await;
    owner_change_of(&mut items, &second).await;
}

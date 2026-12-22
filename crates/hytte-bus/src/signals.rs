//! Primitive #2 — subscribe to D-Bus signals on a remote object.
//!
//! See spec section 3.2.

use crate::backoff::FailureStreak;
use crate::connection::SharedConnection;
use crate::handle::HandleTracker;
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::SystemTime;

/// A single signal emission delivered to the consumer.
#[derive(Clone, Debug)]
pub struct SignalEvent {
    /// The raw zbus message; consumer calls `.body().deserialize::<T>()`
    /// to decode arguments.
    pub body: zbus::Message,
    /// Sender's unique name, if known.
    pub sender: Option<String>,
    /// Local clock when the event was received.
    pub timestamp: SystemTime,
}

/// One item on a subscription's stream: an emission, or the notice that the
/// subscription behind it was rebuilt.
///
/// **Why an in-stream marker rather than a side channel** (#1173, closing the
/// half of #433 that was closed by *deleting* `missed_emissions` instead of
/// wiring it). Between a subscription dying and its replacement going up, every
/// emission the peer made is gone: the broker had no match rule to route it
/// through, and D-Bus replays nothing. A consumer whose state is a fold over
/// those emissions — `upower`, `mpris`, `bluetooth`, `networkd_nm`, … — is
/// silently wrong from that point until the peer happens to emit again, which
/// for a `PropertiesChanged` fold can be never. The one correct reaction is to
/// re-read the state the fold was tracking, and the consumer is the only party
/// that knows what that is.
///
/// A marker on the *same broadcast channel as the events* is totally ordered
/// with them: everything a consumer reads after it came from the new
/// `AddMatch`, and everything before it from the old one. A separate `Signal`
/// or counter would deliver the same fact out of band, so a consumer could
/// re-`Get` and then apply an event it had already folded in, or fold a new
/// event before learning that its history had a hole — the ordering would have
/// to be re-established by the consumer, once per consumer.
///
/// It is ignorable by default: [`SignalSubscription::events`] keeps its
/// `SignalEvent` item type and drops markers, so every existing consumer
/// compiles and behaves exactly as before. [`SignalSubscription::items`] is the
/// opt-in.
///
/// Two variants carry a hole in a consumer's history — [`Self::Resubscribed`]
/// (the *sender* side: the subscription itself was rebuilt) and
/// [`Self::Lagged`] (the *receiver* side: this particular consumer fell behind
/// the broadcast channel and the runtime dropped buffered items to catch it
/// up). They are kept distinct rather than folded into one variant so a
/// journal can still tell "the subscription was rebuilt" apart from "this
/// consumer specifically fell behind" — but every consumer that reacts to
/// [`Self::Resubscribed`] must react to [`Self::Lagged`] the same way: both
/// mean re-read whatever state this subscription feeds.
#[derive(Clone, Debug)]
pub enum SignalItem {
    /// One signal emission from the peer.
    Event(SignalEvent),
    /// The subscription was torn down and rebuilt — bus reconnect, broker
    /// restart, or the stream simply ending. Emissions made while it was down
    /// were never delivered and never will be; re-read whatever state this
    /// subscription feeds.
    ///
    /// Emitted only for a *re*-subscription: the first one has no history to
    /// have missed.
    ///
    /// This is one of two variants that report a hole in a consumer's
    /// history — see [`Self::Lagged`] for the other, and react to both the
    /// same way.
    Resubscribed,
    /// This receiver fell behind the broadcast channel and the runtime
    /// dropped `skipped` buffered items before it could see them — same
    /// underlying condition as [`Self::Resubscribed`] (emissions that will
    /// never be delivered), just discovered on the receiving end instead of
    /// the sending end. React to it the same way: re-read whatever state this
    /// subscription feeds.
    ///
    /// Before this variant existed, a lag silently swallowed any
    /// `Resubscribed` marker it overran (the marker is just another item in
    /// the same buffer), so a consumer folding emissions into state carried a
    /// stale fold with no notice at all.
    Lagged {
        /// Number of buffered items the broadcast channel dropped before this
        /// receiver could see them. Mirrors
        /// `tokio::sync::broadcast::error::RecvError::Lagged`'s count.
        skipped: u64,
    },
}

/// Handle on a live signal subscription. Cloning is cheap and does not cancel;
/// dropping the last clone tears down the subscription (push-based, via
/// `HandleTracker`).
pub struct SignalSubscription {
    inner: Arc<SubInner>,
    tracker: Arc<HandleTracker>,
}

impl Clone for SignalSubscription {
    fn clone(&self) -> Self {
        self.tracker.inc();
        Self {
            inner: self.inner.clone(),
            tracker: self.tracker.clone(),
        }
    }
}

impl Drop for SignalSubscription {
    fn drop(&mut self) {
        // Wake the subscription task on the last clone drop so it exits.
        self.tracker.dec();
    }
}

struct SubInner {
    sender: tokio::sync::broadcast::Sender<Arc<SignalItem>>,
    /// Whether the subscription task currently holds an installed match rule.
    /// The receiving end of the task's [`RuleState`](rule_state::RuleState),
    /// which holds the only sender, so the handles can read the state and
    /// nothing but the task can write it. Read by
    /// [`SignalSubscription::subscribed`], [`SignalSubscription::unsubscribed`]
    /// and [`SignalSubscription::is_subscribed`].
    live: tokio::sync::watch::Receiver<bool>,
    /// A oneshot receiver that resolves when the internal task exits.
    /// Exposed via `task_done_receiver()` for integration tests.
    task_done_rx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl SignalSubscription {
    /// Stream of signal emissions. Each call to `events()` returns an
    /// independent receiver; backpressure is handled by zbus' broadcast
    /// channel (slow consumers may lag).
    ///
    /// [`SignalItem::Resubscribed`] and [`SignalItem::Lagged`] markers are
    /// dropped here — this is the ignore-by-default half of #1173. Use
    /// [`Self::items`] to see them.
    ///
    /// `+ use<>` for the reason `OwnNameSignal::signal_cloned` carries it
    /// (#750): without it the opaque type captures `&self` under Rust 2024's
    /// rules and is never `'static`, so it could not be spawned onto a task or
    /// stored. The stream owns its `broadcast::Receiver` and borrows nothing.
    pub fn events(&self) -> impl futures_util::Stream<Item = SignalEvent> + Unpin + use<> {
        let mut items = self.items();
        Box::pin(async_stream::stream! {
            while let Some(item) = items.next().await {
                if let SignalItem::Event(evt) = item {
                    yield evt;
                }
            }
        })
    }

    /// Stream of emissions **and** [`SignalItem::Resubscribed`] /
    /// [`SignalItem::Lagged`] markers, in the order the subscription task
    /// produced them (for `Lagged`, the order this receiver observed them —
    /// see below). Each call returns an independent receiver.
    ///
    /// Reach for this when the consumer folds emissions into state that goes
    /// stale if any are missed — see [`SignalItem`] for the argument. A
    /// consumer that just reacts to each emission in isolation wants
    /// [`Self::events`].
    pub fn items(&self) -> impl futures_util::Stream<Item = SignalItem> + Unpin + use<> {
        use tokio::sync::broadcast::error::RecvError;
        let mut rx = self.inner.sender.subscribe();
        Box::pin(async_stream::stream! {
            loop {
                match rx.recv().await {
                    Ok(item) => yield (*item).clone(),
                    // A burst overflowed the broadcast channel and this
                    // consumer fell behind. The receiver is still usable — the
                    // next `recv()` yields the oldest event still buffered —
                    // so warn and keep going (the old `while let Ok` treated
                    // this as end-of-stream and permanently froze every
                    // downstream subscriber after an event burst, #428).
                    //
                    // A lag can overrun a buffered `Resubscribed` marker the
                    // same way it overruns an event — the marker is just
                    // another item in the same channel — so without a
                    // `Lagged` item of its own, a fold-over-emissions consumer
                    // would carry a stale fold with no notice at all. Yield
                    // one so `events()` can keep filtering by variant
                    // (unaffected: it only ever extracts `Event`) while
                    // `items()` reports the hole either way it opened.
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!(
                            missed = n,
                            "signal event consumer lagged behind the broadcast \
                             channel; dropped buffered events and continuing \
                             (only channel close ends the stream)"
                        );
                        yield SignalItem::Lagged { skipped: n };
                    }
                    // The sender was dropped — no more events will ever arrive.
                    Err(RecvError::Closed) => break,
                }
            }
        })
    }

    /// Resolves once this subscription's match rule is installed on the bus:
    /// the bus has answered the `AddMatch`, and the stream that feeds
    /// [`Self::items`]/[`Self::events`] exists. This is the "subscribed"
    /// handshake of #1551.
    ///
    /// [`SignalsBuilder::start`] returns before any of that has happened. It
    /// installs the rule from a spawned task, so a caller that subscribes and
    /// then reads the peer's state can have its read answered before the bus
    /// routes anything to it, and an emission made in between is lost with no
    /// marker: there was no earlier subscription for a
    /// [`SignalItem::Resubscribed`] to report a hole in. To close that window:
    ///
    /// 1. take a receiver ([`Self::items`]);
    /// 2. await `subscribed()`;
    /// 3. read the state.
    ///
    /// The read is then sent after the bus installed the rule, so every
    /// emission the bus routes after the read was answered reaches that
    /// receiver, or is followed on it by a [`SignalItem::Resubscribed`] /
    /// [`SignalItem::Lagged`] marker. The receiver comes first because a
    /// broadcast receiver sees only what is sent after it exists.
    ///
    /// An emission made between the `AddMatch` and the read may or may not be
    /// delivered. zbus adds this subscription's sender to the connection only
    /// once the `AddMatch` reply has arrived, and the connection's socket
    /// reader hands each message to the senders registered when it reads it,
    /// so an emission the broker routes right behind that reply can be read
    /// and dropped before the sender exists. The state read covers it either
    /// way. A dropped emission reached this process before `subscribed()`
    /// resolved, so the peer made it before the read was even sent, and the
    /// read's answer already reflects it. A delivered one is older than the
    /// read, and the consumer has to tolerate that replay.
    ///
    /// # Across a reconnect
    ///
    /// "Subscribed" is a statement about the subscription task's **current**
    /// match rule, not a latch. When the task sees its stream end or the
    /// connection's epoch advance, this goes back to pending until the
    /// replacement rule is installed on the new connection, and it can be
    /// awaited again at any time; each call returns a fresh future that reads
    /// the current state, so on a rule that is installed it resolves at once
    /// rather than waiting for the next change. The
    /// [`SignalItem::Resubscribed`] marker for a rebuild is queued *before*
    /// the rebuild counts as subscribed, so a receiver taken earlier has the
    /// marker by the time this resolves again.
    ///
    /// The other direction is [`Self::unsubscribed`], and
    /// [`Self::is_subscribed`] reads the same state without waiting (#1710).
    /// A consumer that has seen this resolve is not told, by it or by
    /// [`Self::items`], when the rule goes. No marker comes with a teardown,
    /// and none while the bus refuses the rebuild, because the marker is
    /// queued only once a rebuild lands, which against a quota or a policy may
    /// be never. Through those two alone, a rule refused after a reconnect
    /// looks exactly like a quiet peer. A consumer that must notice it waits
    /// on `unsubscribed()` beside its items, as that method's "In a loop"
    /// section describes. Both futures are level-triggered, so the same care
    /// applies to this one: a loop that has seen it resolve does not re-arm
    /// it until it has seen `unsubscribed()` resolve, or it spins for as long
    /// as the rule is in.
    ///
    /// One window stays open by nature: a connection that has died but whose
    /// death the task has not seen yet still reads as subscribed. That is the
    /// case the marker covers. A receiver taken before the state was read
    /// gets `Resubscribed` once the rule is back, which says to read again.
    /// So the handshake covers the first subscription, the marker covers
    /// every later one, and a consumer needs both: [`Self::items`], not
    /// [`Self::events`].
    ///
    /// # Liveness
    ///
    /// The future has no deadline. It stays pending for as long as the
    /// subscription cannot be established, because the task retries every
    /// failure the same way, on the crate's backoff ramp (up to 30 s between
    /// attempts) and with no deadline of its own. That covers two cases:
    ///
    /// - **The bus is unreachable.** A state read would fail for as long.
    /// - **The bus is up but refuses this `AddMatch`**: past the broker's
    ///   `max_match_rules_per_connection`, or by a bus or LSM policy. Here a
    ///   state read would succeed. A caller that waits gets no snapshot at
    ///   all until the rule lands, where without the wait it would have had
    ///   one with no live updates. The journal says why only through the
    ///   task's one `warn!` for the failed subscription.
    ///
    /// A destination with no owner does not hold it up: the rule is installed
    /// against the name, not its owner. A future that outlives every
    /// [`SignalSubscription`] handle before the rule is installed never
    /// resolves: the task exits and the watch closes, and a closed watch is
    /// not read as "subscribed".
    ///
    /// `+ use<>` for the reason [`Self::events`] carries it: the future owns
    /// its receiver and borrows nothing, so it can be a `select!` arm or be
    /// spawned.
    pub fn subscribed(&self) -> impl Future<Output = ()> + Send + use<> {
        self.wait_for_live(true)
    }

    /// Resolves while the subscription task holds **no** installed match rule:
    /// the other edge of [`Self::subscribed`] (#1710).
    ///
    /// No rule is installed before the first `AddMatch` has been answered, and
    /// again from the moment the task sees its stream end or the connection's
    /// epoch advance until a rebuild lands, through every attempt on the way
    /// that fails or that the bus refuses. The last of those is the case
    /// nothing else in this API surfaces (only the task's `warn!` reaches the
    /// journal). A rule that was in, went with a reconnect and is then
    /// refused on the new connection (past the broker's
    /// `max_match_rules_per_connection`, or by a bus or LSM policy) sends
    /// nothing on [`Self::items`] until a retry lands. The task retries on the
    /// crate's backoff ramp with no deadline, so against a quota that may be
    /// never.
    ///
    /// Like `subscribed()` it reads the current state and does not latch.
    /// Each call returns a fresh future that resolves at once while no rule
    /// is installed. While a handle is alive, exactly one of a fresh
    /// `subscribed()` and a fresh `unsubscribed()` resolves at once, and
    /// [`Self::is_subscribed`] says which.
    ///
    /// A future made while a rule is installed resolves once the task has
    /// published the rule's loss, **if the state still says so when the
    /// future is next polled**. It reads the state when it wakes, not the
    /// history, so a teardown and a rebuild that both land while it is not
    /// being polled are missed. The two are at least the task's 50 ms pause
    /// and one `AddMatch` apart, which a `select!` arm's body can outlast.
    /// Such a flap is never silent: the rebuild's
    /// [`SignalItem::Resubscribed`] marker reports it on `items()`. So a
    /// consumer can rely on this to see a loss that lasts, not every loss.
    ///
    /// # In a loop
    ///
    /// Being level-triggered, it keeps resolving at once for as long as the
    /// rule is out. A `select!` loop that arms it on every pass therefore
    /// spins for the whole outage. A consumer that has seen it resolve
    /// switches mode instead: it stops arming `unsubscribed()`, runs whatever
    /// fallback it has for the outage (a re-check timer, say) beside a wait on
    /// `subscribed()`, and arms `unsubscribed()` again only once
    /// `subscribed()` has resolved.
    ///
    /// Two things it does not say:
    ///
    /// - **That the connection died.** It shares `subscribed()`'s open
    ///   window: a connection that has died but whose death the task has not
    ///   seen yet still reads as subscribed.
    /// - **That there is a hole to re-read.** The emissions missed while the
    ///   rule was out are reported by the [`SignalItem::Resubscribed`] marker,
    ///   queued before the replacement counts as subscribed, so every
    ///   receiver taken before the loss has it (or a [`SignalItem::Lagged`])
    ///   waiting by the time `subscribed()` resolves again. What a consumer
    ///   does on this edge is switch on whatever fallback it has for a bus
    ///   that tells it nothing, such as a timer or a question, until then.
    ///
    /// # Safe beside an in-flight call
    ///
    /// This and `subscribed()` are plain [`tokio::sync::watch`] waits on
    /// state the subscription task publishes. Neither takes the pool's lock
    /// or zbus's write lock, so either can be a `select!` arm beside a call on
    /// the same bus, or be left unpolled, without the self-deadlock the crate
    /// docs describe (#1657).
    ///
    /// # Once the handles are gone
    ///
    /// A future that outlives every [`SignalSubscription`] handle is asking
    /// about a subscription that no longer exists. The task exits without
    /// publishing anything and the watch closes, so the future answers the
    /// last state the task published, for good: it resolves if that was "no
    /// rule" (the first `AddMatch` not yet answered, or an outage), and never
    /// otherwise. Dropping a subscription whose rule is in is not reported as
    /// a loss. `subscribed()` answers from the same last state.
    ///
    /// `+ use<>` for the reason [`Self::events`] carries it.
    pub fn unsubscribed(&self) -> impl Future<Output = ()> + Send + use<> {
        self.wait_for_live(false)
    }

    /// Whether the subscription task holds an installed match rule right now:
    /// the state [`Self::subscribed`] and [`Self::unsubscribed`] wait on, read
    /// without waiting (#1710). `true` exactly when a fresh `subscribed()`
    /// would resolve at once, `false` exactly when a fresh `unsubscribed()`
    /// would.
    ///
    /// Prefer it to polling one of those futures once with `now_or_never`.
    /// tokio budgets a `watch` wait (`cooperative`), so on a task that has
    /// spent its budget that poll answers `Pending` before the watch is even
    /// looked at, and a rule that is in reads as one that is not. A plain read
    /// has no budget to spend.
    ///
    /// It holds the watch's read lock for the length of the read and takes
    /// nothing else, so it is as safe beside an in-flight call as the two
    /// futures.
    ///
    /// It needs a handle, and the task runs for as long as any handle is
    /// alive, so it reads a running task's state. Were the task itself to die
    /// under a live handle (a panic, or the runtime shutting down), this
    /// would keep answering the last state the task published.
    #[must_use]
    pub fn is_subscribed(&self) -> bool {
        *self.inner.live.borrow()
    }

    fn wait_for_live(&self, want: bool) -> impl Future<Output = ()> + Send + use<> {
        let mut live = self.inner.live.clone();
        async move {
            let closed = live.wait_for(|live| *live == want).await.is_err();
            if closed {
                // The task is gone, and the last state it published is not
                // `want`: `wait_for` checks that state before it reports the
                // close. Nothing can change it again, so stay pending. A
                // `subscribed()` made before any rule was installed must not
                // read as subscribed, and an `unsubscribed()` made while the
                // rule was in must not read the subscription's end as a loss.
                std::future::pending::<()>().await;
            }
        }
    }

    /// Take the oneshot receiver that fires when the internal subscription
    /// task exits. May only be called once per subscription; returns `None`
    /// on subsequent calls. Intended for integration tests that need to verify
    /// the task actually shuts down when the subscription is dropped.
    #[doc(hidden)]
    pub async fn task_done_receiver(&self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.inner.task_done_rx.lock().await.take()
    }
}

/// Context passed to `run_subscription` to avoid too-many-arguments lint.
struct RunCtx {
    shared: SharedConnection,
    dest: String,
    path: String,
    iface: String,
    signal_name: String,
    tx: tokio::sync::broadcast::Sender<Arc<SignalItem>>,
    /// The task's end of [`SubInner::live`], and the only way it can write it.
    rule: rule_state::RuleState,
    /// Live-handle tracker. When every `SignalSubscription` clone has been
    /// dropped, `all_dropped()` becomes true — the definitive signal that no
    /// consumer will ever call `events()` again and the task can exit.
    tracker: Arc<HandleTracker>,
    /// Fired when the task exits so integration tests can verify teardown.
    task_done_tx: tokio::sync::oneshot::Sender<()>,
}

/// Builder.
pub struct SignalsBuilder {
    shared: SharedConnection,
    destination: String,
    path: String,
    iface: String,
    signal: String,
}

impl SignalsBuilder {
    /// Set the object path to listen on.
    #[must_use]
    pub fn at_path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// Set the D-Bus interface name.
    #[must_use]
    pub fn iface(mut self, name: impl Into<String>) -> Self {
        self.iface = name.into();
        self
    }

    /// Set the signal member name to subscribe to.
    #[must_use]
    pub fn signal(mut self, name: impl Into<String>) -> Self {
        self.signal = name.into();
        self
    }

    /// Spawn the subscription task. Returns a [`SignalSubscription`] handle
    /// from which independent event streams can be obtained.
    ///
    /// This returns at once; the match rule is installed by the task. A
    /// caller that reads the peer's state after subscribing awaits
    /// [`SignalSubscription::subscribed`] in between.
    #[must_use]
    pub fn start(self) -> SignalSubscription {
        let (tx, _) = tokio::sync::broadcast::channel(64);
        let (task_done_tx, task_done_rx) = tokio::sync::oneshot::channel::<()>();
        let tracker = HandleTracker::new();
        let (rule, live) = rule_state::RuleState::channel();

        let inner = Arc::new(SubInner {
            sender: tx.clone(),
            live,
            task_done_rx: tokio::sync::Mutex::new(Some(task_done_rx)),
        });
        let sub = SignalSubscription {
            inner,
            tracker: tracker.clone(),
        };
        let ctx = RunCtx {
            shared: self.shared,
            dest: self.destination,
            path: self.path,
            iface: self.iface,
            signal_name: self.signal,
            tx,
            rule,
            tracker,
            task_done_tx,
        };
        hytte_reactive::runtime::handle().spawn(async move {
            run_subscription(ctx).await;
        });
        sub
    }
}

/// Entry point for creating a signal subscription builder.
///
/// # Example
/// ```ignore
/// let sub = signals_with(&shared, "org.example.Service")
///     .at_path("/org/example/Service")
///     .iface("org.example.Service")
///     .signal("Changed")
///     .start();
/// ```
#[doc(hidden)]
#[must_use]
pub fn signals_with(shared: &SharedConnection, destination: impl Into<String>) -> SignalsBuilder {
    SignalsBuilder {
        shared: shared.clone(),
        destination: destination.into(),
        path: String::new(),
        iface: String::new(),
        signal: String::new(),
    }
}

/// Why `drain_signal_stream` returned.
enum DrainOutcome {
    /// All `SignalSubscription` handles dropped — task must exit.
    NoSubscribers,
    /// Stream ended or epoch advanced — outer loop should reconnect.
    Reconnect,
}

/// Drain context passed to `drain_signal_stream` to stay under the argument limit.
struct DrainCtx<'a> {
    shared: &'a SharedConnection,
    current_epoch: u64,
    tx: &'a tokio::sync::broadcast::Sender<Arc<SignalItem>>,
    /// Live-handle tracker — `all_dropped()` means every subscription handle
    /// has been dropped. Also the push-based drop wakeup (`dropped()`).
    tracker: &'a HandleTracker,
    dest: &'a str,
    path: &'a str,
    iface: &'a str,
    signal_name: &'a str,
}

/// Consume one connected signal stream until it ends, the epoch advances,
/// or all subscription handles are dropped.
async fn drain_signal_stream(
    mut stream: zbus::proxy::SignalStream<'static>,
    dc: DrainCtx<'_>,
) -> DrainOutcome {
    use futures_signals::signal::SignalExt;
    let mut epoch_stream = dc.shared.epoch_signal().to_stream();

    loop {
        tokio::select! {
            msg = stream.next() => {
                if let Some(msg) = msg {
                    let event = SignalEvent {
                        body: msg.clone(),
                        sender: msg.header().sender().map(ToString::to_string),
                        timestamp: SystemTime::now(),
                    };
                    let _ = dc.tx.send(Arc::new(SignalItem::Event(event)));
                } else {
                    tracing::debug!(dest = dc.dest, path = dc.path, iface = dc.iface,
                        signal_name = dc.signal_name, "signal stream ended; will re-subscribe");
                    return DrainOutcome::Reconnect;
                }
            }
            epoch_update = epoch_stream.next() => {
                if let Some(new_epoch) = epoch_update && new_epoch > dc.current_epoch {
                    tracing::debug!(dest = dc.dest, path = dc.path, iface = dc.iface,
                        signal_name = dc.signal_name, new_epoch, "epoch advanced; re-subscribing");
                    return DrainOutcome::Reconnect;
                }
            }
            // The last subscription handle was dropped — fall through to the
            // all-dropped check below, which exits the task.
            () = dc.tracker.dropped() => {}
        }
        // After each select arm: exit if all subscription handles are gone.
        if dc.tracker.all_dropped() {
            tracing::debug!(
                dest = dc.dest,
                path = dc.path,
                iface = dc.iface,
                signal_name = dc.signal_name,
                "all subscribers dropped; exiting subscription task"
            );
            return DrainOutcome::NoSubscribers;
        }
    }
}

/// The subscription task's rule state, in a module of its own so that nothing
/// else in this file can write it (#1735 review). The handles hold only a
/// receiver ([`SubInner::live`]), and [`RuleState`](rule_state::RuleState)'s
/// sender is private to this module, so `run_subscription` publishes through
/// [`publish_installed`](rule_state::RuleState::publish_installed) and
/// [`publish_torn_down`](rule_state::RuleState::publish_torn_down) or not at
/// all. That makes the order `publish_installed` keeps the only order
/// there is: a write of "installed" at its call site, ahead of the marker,
/// does not compile, and no test against a bus could have seen it.
mod rule_state {
    use super::SignalItem;
    use std::sync::Arc;

    pub(super) struct RuleState {
        live: tokio::sync::watch::Sender<bool>,
        /// Whether a rule has ever been installed, so the
        /// [`SignalItem::Resubscribed`] marker goes out for the rebuilds only.
        installed_before: bool,
    }

    impl RuleState {
        /// A state that reads "no rule", and the receiver the handles read it
        /// through. Nothing is installed until the first `AddMatch` has been
        /// answered.
        pub(super) fn channel() -> (Self, tokio::sync::watch::Receiver<bool>) {
            let (live, rx) = tokio::sync::watch::channel(false);
            let state = Self {
                live,
                installed_before: false,
            };
            (state, rx)
        }

        /// Publish a subscribe that succeeded: a rebuild's
        /// [`SignalItem::Resubscribed`] marker first, then the handshake.
        ///
        /// The marker tells consumers the subscription behind them is a new
        /// one, so a fold over emissions can re-read the state it was tracking
        /// (#1173). It goes out after the subscribe succeeded and before any
        /// event from it is pushed, so the marker and the events it precedes
        /// are one ordered sequence on one channel. Never on the first
        /// subscription: there is no history to have missed. `send` failing
        /// means nobody is listening, which is fine.
        ///
        /// The handshake (#1551): `receive_signal` has returned, so the bus
        /// has answered the `AddMatch` and the stream exists. After the
        /// marker, so a receiver that waits on
        /// [`SignalSubscription::subscribed`](super::SignalSubscription::subscribed)
        /// across a rebuild already has its `Resubscribed` queued when the
        /// wait ends.
        ///
        /// The two writes have no await between them, so a reader on another
        /// thread sees both long before it could catch one without the other,
        /// and no test against a bus can tell the two orders apart.
        /// `the_marker_is_queued_before_the_rebuild_counts_as_subscribed`
        /// stops this between the two writes instead.
        pub(super) fn publish_installed(
            &mut self,
            tx: &tokio::sync::broadcast::Sender<Arc<SignalItem>>,
        ) {
            if self.installed_before {
                let _ = tx.send(Arc::new(SignalItem::Resubscribed));
            }
            self.installed_before = true;
            self.live.send_replace(true);
        }

        /// Publish that the rule is gone: its stream ended, or its connection
        /// was replaced. No marker: the next [`Self::publish_installed`] sends
        /// the one for this hole.
        pub(super) fn publish_torn_down(&self) {
            self.live.send_replace(false);
        }
    }
}

async fn run_subscription(ctx: RunCtx) {
    let RunCtx {
        shared,
        dest,
        path,
        iface,
        signal_name,
        tx,
        mut rule,
        tracker,
        task_done_tx,
    } = ctx;

    // The crate's retry ramp, owned across the outer loop's iterations so a bus
    // that will not answer actually backs off instead of resetting to 250 ms
    // every time round. Cleared by a successful subscribe.
    let mut failures = FailureStreak::default();

    loop {
        // Exit cleanly if all handles have been dropped (checked at each reconnect boundary).
        if tracker.all_dropped() {
            tracing::debug!(
                dest,
                path,
                iface,
                signal_name,
                "all subscribers dropped; exiting subscription task"
            );
            let _ = task_done_tx.send(());
            return;
        }

        // Build the proxy and issue the `AddMatch` **inside** `with_conn`
        // (#1173), rather than pulling the connection out through an
        // infallible `Ok(conn)` and subscribing on it afterwards.
        //
        // `Connection::add_match` answers `InputOutput(BrokenPipe)` the moment
        // its socket reader task has died, and that is precisely the error
        // `with_conn`'s tail is watching for: it clears the cached connection
        // and wakes the supervisor. Subscribing outside the closure — as this
        // did until #1173 — turned a dead connection into a silent retry
        // forever, because nothing ever invalidated the cache. `own.rs` and
        // `proxy.rs` always subscribed inside the closure; this is the same
        // shape.
        //
        // `new_owned` (not `new`) because the resulting stream outlives the
        // closure: it takes the `Connection` by value and owned name strings,
        // so the `Proxy` is `'static` and nothing borrows a local. The
        // `signal_name` goes in as an owned `String` for the same reason —
        // `receive_signal`'s lifetime parameter comes from the member name, not
        // from `&self`.
        //
        // Capture epoch AFTER with_conn returns so that current_epoch reflects
        // the epoch under which the subscription was actually built. Capturing
        // it before with_conn would race against the supervisor's first connect
        // (which bumps epoch 0 → 1), causing drain_signal_stream to see an
        // immediate epoch advance and needlessly tear down and rebuild the
        // subscription on cold start before any genuine reconnect has occurred.
        let stream_result: Result<zbus::proxy::SignalStream<'static>, crate::BusError> = shared
            .with_conn(|conn| {
                let dest = dest.clone();
                let path = path.clone();
                let iface = iface.clone();
                let signal_name = signal_name.clone();
                async move {
                    let proxy = zbus::Proxy::new_owned(conn, dest, path, iface).await?;
                    // `AddMatch` is a method call answered straight into a
                    // `zbus::Result`; see `reply_error` (#1469).
                    proxy
                        .receive_signal(signal_name)
                        .await
                        .map_err(crate::error::reply_error)
                }
            })
            .await;
        let current_epoch = shared.epoch();

        let stream = match stream_result {
            Ok(s) => {
                failures.reset();
                // After the subscribe succeeded and before any event from it
                // is pushed: see `RuleState::publish_installed`.
                rule.publish_installed(&tx);
                s
            }
            Err(e) => {
                crate::backoff::back_off_resubscribe(
                    &mut failures,
                    "signals: receive_signal",
                    &dest,
                    &e,
                )
                .await;
                continue;
            }
        };

        let outcome = drain_signal_stream(
            stream,
            DrainCtx {
                shared: &shared,
                current_epoch,
                tx: &tx,
                tracker: &tracker,
                dest: &dest,
                path: &path,
                iface: &iface,
                signal_name: &signal_name,
            },
        )
        .await;

        if matches!(outcome, DrainOutcome::NoSubscribers) {
            // Nothing is published on the way out: a future that outlives the
            // handles answers the last state (`unsubscribed()`'s doc).
            let _ = task_done_tx.send(());
            return;
        }

        // This rule is gone (stream ended) or on a connection that has been
        // replaced (epoch advanced). Re-arm the handshake, so `subscribed()`
        // waits for the replacement rule instead of answering for this one.
        // Here, before the pause and before any attempt at a rebuild, so the
        // loss reads as one even when the first rebuild lands: `rule_lost.rs`'
        // second test holds the pool's lock so that no attempt can be made.
        rule.publish_torn_down();

        // Brief pause before re-subscribing to avoid a tight loop when the bus
        // is cycling rapidly.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::rule_state::RuleState;
    use super::{SignalEvent, SignalItem, SignalSubscription, SubInner};
    use futures_util::StreamExt;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};
    use tokio::sync::broadcast;

    fn event(value: u32) -> Arc<SignalItem> {
        let body = zbus::Message::signal("/t", "t.I", "Ping")
            .build(&value)
            .expect("build signal message");
        Arc::new(SignalItem::Event(SignalEvent {
            body,
            sender: None,
            timestamp: SystemTime::now(),
        }))
    }

    fn subscription(tx: broadcast::Sender<Arc<SignalItem>>) -> SignalSubscription {
        subscription_with_rule(tx).0
    }

    /// A handle with no task behind it, and the task's end of its rule state,
    /// so a test can make the task's writes itself. Dropping the
    /// [`RuleState`] is the task's exit: it closes the watch.
    fn subscription_with_rule(
        tx: broadcast::Sender<Arc<SignalItem>>,
    ) -> (SignalSubscription, RuleState) {
        let (_done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let (rule, live) = RuleState::channel();
        let sub = SignalSubscription {
            inner: Arc::new(SubInner {
                sender: tx,
                live,
                task_done_rx: tokio::sync::Mutex::new(Some(done_rx)),
            }),
            tracker: crate::handle::HandleTracker::new(),
        };
        (sub, rule)
    }

    fn value_of(evt: &SignalEvent) -> u32 {
        evt.body.body().deserialize().expect("decode signal body")
    }

    /// Regression for #428: a broadcast `Lagged(n)` must NOT end the stream.
    /// Before the fix, `events()` used `while let Ok(..)`, so the first
    /// `Lagged` after an overflow terminated the stream and permanently froze
    /// every downstream subscriber.
    #[tokio::test]
    async fn events_survive_broadcast_lag() {
        let (tx, _keep) = broadcast::channel::<Arc<SignalItem>>(4);
        let sub = subscription(tx.clone());
        let mut events = sub.events();

        // Overflow the capacity-4 channel without consuming: the receiver now
        // lags, so the next internal `recv()` returns `Lagged`.
        for i in 0..8u32 {
            let _ = tx.send(event(i));
        }

        // First delivery: the implementation swallows `Lagged` and yields the
        // oldest still-buffered event instead of terminating.
        let first = tokio::time::timeout(Duration::from_secs(1), events.next())
            .await
            .expect("stream must not end on broadcast lag (#428)")
            .expect("stream yielded None after lag — #428 regression");
        // Oldest events were dropped; the first survivor is one of the newest 4.
        assert!(
            value_of(&first) >= 4,
            "expected a post-lag survivor value, got {}",
            value_of(&first)
        );

        // The stream keeps working: a subsequent send is delivered.
        let _ = tx.send(event(100));
        let mut saw_100 = false;
        for _ in 0..16 {
            match tokio::time::timeout(Duration::from_millis(200), events.next()).await {
                Ok(Some(evt)) => {
                    if value_of(&evt) == 100 {
                        saw_100 = true;
                        break;
                    }
                }
                Ok(None) => panic!("stream ended after lag — #428 regression"),
                Err(_) => break,
            }
        }
        assert!(saw_100, "stream did not deliver the post-lag event");
    }

    /// The other end of the #428 arm, read from the opposite direction: a
    /// `Lagged` must not silently swallow a buffered `Resubscribed` marker.
    ///
    /// Capacity 2, one marker then ten events with nothing draining in
    /// between: the receiver falls behind before it ever polls, so its first
    /// `recv()` answers `Lagged` having skipped the marker along with most of
    /// the events. Before the fix, `items()` only warned and kept going —
    /// `markers` came back 0 here, which is exactly the "the consumer lagged
    /// past the `Resubscribed` marker and was never told to re-read" hole
    /// `mpris::watch_properties` depends on `items()` to report.
    #[tokio::test]
    async fn lagged_yields_a_re_read_item() {
        let (tx, _keep) = broadcast::channel::<Arc<SignalItem>>(2);
        let sub = subscription(tx.clone());
        let mut items = sub.items();

        let _ = tx.send(Arc::new(SignalItem::Resubscribed));
        for i in 0..10u32 {
            let _ = tx.send(event(i));
        }

        let mut events_seen = 0u32;
        let mut markers = 0u32;
        loop {
            match tokio::time::timeout(Duration::from_millis(50), items.next()).await {
                Ok(Some(SignalItem::Event(_))) => events_seen += 1,
                Ok(Some(SignalItem::Resubscribed | SignalItem::Lagged { .. })) => markers += 1,
                // `Ok(None)`: the sender was dropped. `Err(_)`: nothing more
                // within the timeout, i.e. the channel is drained. Either way
                // there is nothing left to read.
                Ok(None) | Err(_) => break,
            }
        }

        assert!(events_seen > 0, "expected at least the buffered survivors");
        assert_eq!(
            markers, 1,
            "the consumer lagged past the Resubscribed marker and was never \
             told to re-read (#1197 review)"
        );
    }

    /// #1710: `subscribed()`, `unsubscribed()` and `is_subscribed()` are three
    /// readings of one state. The test makes the task's own writes, through
    /// its [`RuleState`] (none yet, a rule landing, a teardown, a rebuild
    /// landing, a second teardown). At every step exactly one of the two
    /// futures resolves at once, and `is_subscribed()` names that one. A
    /// future made in one state resolves once the state flips, so neither
    /// latches.
    ///
    /// A plain `#[test]` with no runtime on purpose: outside a runtime tokio's
    /// cooperative budget is unconstrained, so each `now_or_never` here reads
    /// the watch rather than the budget.
    ///
    /// **Falsification:** return a constant from `is_subscribed()` and one of
    /// the two states reddens. Make `unsubscribed()` wait for the watch's next
    /// change instead of reading it and the very first step does. Do that to
    /// `subscribed()` and the first step still passes, since `subscribed()` is
    /// not meant to resolve there anyway; "the first rule landed" is where it
    /// reddens. Make `publish_torn_down` write `true` and the wait just before
    /// "the task saw its stream end" does.
    #[test]
    fn exactly_one_edge_resolves_and_is_subscribed_names_it() {
        use futures_util::FutureExt;

        let (tx, _keep) = broadcast::channel::<Arc<SignalItem>>(4);
        let (sub, mut rule) = subscription_with_rule(tx.clone());

        let assert_state = |want: bool, step: &str| {
            let up = sub.subscribed().now_or_never().is_some();
            let down = sub.unsubscribed().now_or_never().is_some();
            assert_ne!(
                up, down,
                "{step}: exactly one of subscribed() ({up}) and unsubscribed() ({down}) must \
                 resolve"
            );
            assert_eq!(up, want, "{step}: subscribed() resolved = {up}");
            assert_eq!(
                sub.is_subscribed(),
                want,
                "{step}: is_subscribed() disagrees with the future that resolved"
            );
        };

        assert_state(false, "before the first AddMatch is answered");

        let mut landing = std::pin::pin!(sub.subscribed());
        assert!(landing.as_mut().now_or_never().is_none());
        rule.publish_installed(&tx);
        assert!(
            landing.now_or_never().is_some(),
            "a subscribed() made before the rule landed must resolve once it has"
        );
        assert_state(true, "the first rule landed");

        let mut going = std::pin::pin!(sub.unsubscribed());
        assert!(going.as_mut().now_or_never().is_none());
        rule.publish_torn_down();
        assert!(
            going.now_or_never().is_some(),
            "an unsubscribed() made while the rule was in must resolve once the task saw it go"
        );
        assert_state(false, "the task saw its stream end");

        rule.publish_installed(&tx);
        assert_state(true, "the rebuild landed");

        rule.publish_torn_down();
        assert_state(false, "the epoch advanced again");
    }

    /// The order `subscribed()`'s doc promises across a rebuild: the
    /// `Resubscribed` marker is queued before the rebuild counts as subscribed
    /// (#1551), so every receiver taken before a loss has it waiting by the
    /// time `subscribed()` resolves again (#1710).
    ///
    /// `publish_installed` makes the two writes with no await between them,
    /// so a reader on another thread sees both long before it could catch one
    /// without the other: `tests/rule_lost.rs` stays green with them swapped.
    /// This test stops the writer between them instead. A read guard on the
    /// watch, held here, keeps `send_replace` from completing (tokio documents
    /// that an outstanding borrow blocks the producer), so the publishing
    /// thread parks at the handshake, and whatever it sent before that is
    /// already on the channel. Nothing here touches the watch while the guard
    /// is held, which would deadlock behind the waiting writer.
    ///
    /// It pins the order inside `publish_installed` only, and that is enough:
    /// the task cannot write the state any other way (`rule_state`'s doc).
    ///
    /// **Falsification:** swap the two writes in `publish_installed` and the
    /// marker never arrives while the handshake is held back. Send the marker
    /// on the first install too and the first assertion reddens.
    #[test]
    fn the_marker_is_queued_before_the_rebuild_counts_as_subscribed() {
        use tokio::sync::broadcast::error::TryRecvError;

        let (tx, mut rx) = broadcast::channel::<Arc<SignalItem>>(4);
        let (mut rule, live) = RuleState::channel();

        // The first subscription has no history to have missed: no marker.
        rule.publish_installed(&tx);
        let first = rx.try_recv();
        assert!(
            matches!(first, Err(TryRecvError::Empty)),
            "the first subscription queued a marker: {first:?}"
        );
        assert!(
            *live.borrow(),
            "the first install did not count as subscribed"
        );
        rule.publish_torn_down();

        let (marker, parked) = std::thread::scope(|scope| {
            let held = live.borrow();
            let publisher = scope.spawn(|| rule.publish_installed(&tx));
            // A liveness bound, not a latency one: the marker is sent as soon
            // as the thread runs, and only a swapped order waits this out.
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let marker = loop {
                match rx.try_recv() {
                    Ok(item) => break Some(item),
                    Err(TryRecvError::Empty) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break None,
                }
            };
            let parked = !publisher.is_finished();
            drop(held);
            publisher.join().expect("the publishing thread");
            (marker, parked)
        });

        assert!(
            matches!(marker.as_deref(), Some(SignalItem::Resubscribed)),
            "the rebuild counted as subscribed before its Resubscribed marker was queued; got \
             {marker:?}"
        );
        assert!(
            parked,
            "the publisher was not held at the handshake, so this test proved nothing about \
             the order"
        );
        assert!(
            *live.borrow(),
            "the rebuild must count as subscribed once it is let through"
        );
    }

    /// A future that outlives the subscription answers the last state the
    /// task published, for good (`unsubscribed()`'s "Once the handles are
    /// gone"). The handles go, then the task's end of the watch (its exit),
    /// so the watch closes.
    ///
    /// The real task publishes nothing on its way out, which this cannot see:
    /// `tests/subscribed.rs`' `unsubscribed_stays_pending_once_every_handle_is_gone`
    /// pins that against a bus.
    ///
    /// **Falsification:** resolve `unsubscribed()` on the closed arm of
    /// `wait_for_live` and the first half reddens; resolve `subscribed()`
    /// there and the second half does.
    #[test]
    fn a_future_that_outlives_the_subscription_answers_its_last_state() {
        use futures_util::FutureExt;

        let (tx, _keep) = broadcast::channel::<Arc<SignalItem>>(4);

        // The rule was in when the subscription went.
        let (sub, mut rule) = subscription_with_rule(tx.clone());
        rule.publish_installed(&tx);
        let (up, down) = (sub.subscribed(), sub.unsubscribed());
        drop(sub);
        drop(rule);
        assert!(
            down.now_or_never().is_none(),
            "an unsubscribed() made while the rule was in read the subscription's end as a loss"
        );
        assert!(
            up.now_or_never().is_some(),
            "a subscribed() made while the rule was in did not resolve on the last state"
        );

        // No rule had landed when it went.
        let (sub, rule) = subscription_with_rule(tx);
        let (up, down) = (sub.subscribed(), sub.unsubscribed());
        drop(sub);
        drop(rule);
        assert!(
            up.now_or_never().is_none(),
            "a subscribed() made before any rule landed read the closed watch as subscribed"
        );
        assert!(
            down.now_or_never().is_some(),
            "an unsubscribed() made before any rule landed did not resolve on the last state"
        );
    }

    /// The reason `is_subscribed()` exists: on a task that has spent tokio's
    /// cooperative budget, a one-shot poll of `subscribed()` answers `Pending`
    /// before it looks at the watch, so a rule that is in reads as out. The
    /// plain read does not spend budget. A consumer reaches this in a busy
    /// `select!` loop, which is where `is_subscribed()` is meant to be read.
    ///
    /// The test spends the budget on ready polls (its own `#[tokio::test]`
    /// task is budgeted like any other), checks that it is spent and that the
    /// one-shot poll now lies, then reads the state.
    ///
    /// **Falsification:** implement `is_subscribed()` as
    /// `subscribed().now_or_never().is_some()` and the last assertion
    /// reddens.
    #[tokio::test]
    async fn is_subscribed_reads_the_state_on_a_spent_budget() {
        use futures_util::FutureExt;

        let (tx, _keep) = broadcast::channel::<Arc<SignalItem>>(4);
        let (sub, mut rule) = subscription_with_rule(tx.clone());
        rule.publish_installed(&tx);

        let mut polls = 0u32;
        while tokio::task::coop::has_budget_remaining() {
            assert!(
                sub.subscribed().now_or_never().is_some(),
                "subscribed() was pending on an installed rule with budget left"
            );
            polls += 1;
            assert!(
                polls < 100_000,
                "tokio never ran this task out of budget, so this test proves nothing"
            );
        }
        assert!(
            sub.subscribed().now_or_never().is_none(),
            "with the budget spent, a one-shot poll of subscribed() still read the watch, so \
             this test proves nothing"
        );
        assert!(
            sub.is_subscribed(),
            "is_subscribed() read the spent budget instead of the state"
        );
    }
}

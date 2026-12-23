//! The seam over `hytte-bus`'s "subscribed" handshake (#1551).
//!
//! A service that subscribes and then reads a daemon's state has to wait for
//! [`hytte_bus::SignalSubscription::subscribed`] in between, or whatever the
//! daemon emits before the match rule lands is lost. The helpers that order
//! those steps ([`subscribe_then_snapshot`], and `wifi`'s `open_discovery`)
//! take the subscription as a [`Handshake`] and do the waiting **themselves**.
//! A call site cannot leave the wait out, and a test can hand the helper a
//! recording stand-in and read the order back.
//!
//! [`subscribe_then_snapshot`] serves every site where the read comes after
//! one wait and nothing else may go on meanwhile: `bluetooth`'s `listen` (its
//! owner subscription, then the snapshot) and its `wait_for_bluez` (the owner
//! subscription, then `NameHasOwner`), and `networkd`'s two watches,
//! `takeover_reading` and `fallback_reading` (the owner subscription, then
//! networkd's links). The networkd watches hand it an `OwnerRule`, whose wait
//! gives up after `NETWORKD_RECHECK` and reads without the rule, and which
//! takes a rule that lands later as a hole (#1713 review, LOW-3). The `BlueZ`
//! device watch's two first waits, `listen` and `wait_for_bluez`, hand it an
//! `OwnerRule` of their own, whose wait gives up after `BLUEZ_RECHECK` (10 s)
//! with one `warn!` and asks without the rule (#1741). `wifi`'s
//! `open_discovery` has an extra step between the receivers and the wait, so
//! it orders its own; since #1742 that wait has a deadline too,
//! `DISCOVERY_RULES_DEADLINE` (5 s), past which the pass takes its snapshot
//! without the missing rule and starts its pump as with a rule out. Three
//! sites must go on meanwhile, so they wait beside their work rather than
//! before it:
//!
//! - the iwd station's subscription is waited for by `wifi`'s event pump, as
//!   one of its arms, so the network read and the agent registration do not
//!   wait on it (#1647 review);
//! - `bluetooth`'s pairing agent registers with bluetoothd at once and waits
//!   for its owner subscription beside the owner stream (`agent_loop`), so a
//!   rule the bus refuses cannot keep a running bluetoothd without an agent
//!   (#1680). A registration that went out before the rule was in is made
//!   again once it is, and on a timer while it is not (#1707 review). It
//!   takes the subscription as a [`RuleWatch`], so it also sees the rule go:
//!   a rule lost with a reconnect of the shell's own connection and refused
//!   on the new one puts it back on that timer until the rule is back
//!   (#1710);
//! - `bluetooth`'s fold reads bluetoothd's owner while it waits for its three
//!   top-level rules, then arms its resync (`arm_once_subscribed`), so a rule
//!   the bus refuses cannot hide bluetoothd's exit (#1647 second review).
//!   That wait has a deadline, as the networkd watches' does: past it the
//!   resync is armed without the missing rule, and once more when the rule
//!   lands (#1651 review).
//!
//! A [`Handshake`] says when the rule is in, not when it goes: a consumer
//! that has seen it resolve is told nothing by it, or by the item stream,
//! when a reconnect costs the rule and the bus refuses it on the new
//! connection. [`RuleWatch`] adds that edge, for a consumer with a fallback
//! to switch on while the rule is out (#1710). Its consumers:
//!
//! - `bluetooth`'s pairing agent, above (#1737);
//! - `networkd`'s two watches, `takeover_reading` and `fallback_reading`,
//!   whose `NETWORKD_RECHECK` questions for a bus that refuses the rule from
//!   the start are asked after a loss too (#1738, #1740);
//! - `bluetooth`'s device fold (`fold`), which asks the bus who owns
//!   `org.bluez` on `BLUEZ_RECHECK` while its owner rule is out (#1741);
//! - `wifi`'s iwd event pump (`pump_iwd_events`), which re-checks iwd's agent
//!   with one `RegisterAgent` on `wifi`'s `RULE_RECHECK` while one of its
//!   three long-lived rules is out, and ends the pass once all three are
//!   back (#1742);
//! - `wifi`'s NM secret-agent renewal (`follow_daemon_changes`), which while
//!   its `NameOwnerChanged` rule is out asks the bus who owns
//!   `NetworkManager`'s name on the same `RULE_RECHECK` and has the
//!   registrar check the agent's registration, never renew it; the marker
//!   that ends such an outage checks too (#1742, #1743).

use hytte_bus::SignalSubscription;

/// Something whose match rule can be waited for.
pub(crate) trait Handshake {
    /// Resolves once the bus has installed this subscription's match rule.
    /// See [`SignalSubscription::subscribed`] for what that does and does not
    /// promise across a reconnect.
    fn subscribed(&self) -> impl Future<Output = ()>;
}

impl Handshake for SignalSubscription {
    fn subscribed(&self) -> impl Future<Output = ()> {
        SignalSubscription::subscribed(self)
    }
}

/// A [`Handshake`] that also says when its match rule is **not** installed
/// (#1710): before the first `AddMatch` is answered, and from the moment a
/// reconnect of this process's own connection costs the rule until the bus
/// installs it again, through every rebuild it refuses on the way.
///
/// Both are the current state, not a history. The rule for a consumer, from
/// the #1710 design: losing the rule switches on the fallback it already has
/// for a bus that tells it nothing (a re-check timer, a question), and is not
/// itself a hole to re-read. Owner changes made while it is out are covered
/// by the `Resubscribed` marker queued ahead of its return, or by the
/// fallback if it never returns.
pub(crate) trait RuleWatch: Handshake {
    /// Resolves while no match rule is installed. See
    /// [`SignalSubscription::unsubscribed`].
    ///
    /// Level-triggered: it resolves at once for as long as the rule is out,
    /// so a loop that has seen it resolve does not arm it again until the
    /// rule is back ([`Handshake::subscribed`] resolved, or
    /// [`Self::is_subscribed`] reads `true`), or it spins for the whole
    /// outage (the "In a loop" section of
    /// [`SignalSubscription::unsubscribed`]).
    fn unsubscribed(&self) -> impl Future<Output = ()>;

    /// Whether the match rule is installed now, read without waiting. See
    /// [`SignalSubscription::is_subscribed`]: unlike polling one of the two
    /// futures once, it has no cooperative budget to spend, so a rule that
    /// is in never reads as one that is not.
    fn is_subscribed(&self) -> bool;
}

impl RuleWatch for SignalSubscription {
    fn unsubscribed(&self) -> impl Future<Output = ()> {
        SignalSubscription::unsubscribed(self)
    }

    fn is_subscribed(&self) -> bool {
        SignalSubscription::is_subscribed(self)
    }
}

/// Subscribe (`subscribe`, which takes its receivers too), wait for the bus
/// to have the match rule, then read (`snapshot`), in that order (#1551).
///
/// A helper rather than three lines at each site so the order is pinned
/// (#1573 review): the pre-#1551 regression was the subscribe and the
/// snapshot swapped, which no test could see.
///
/// The wait in the middle is `hytte-bus`'s handshake
/// ([`SignalSubscription::subscribed`]). A subscription installs its match
/// rule from a spawned task, so without the wait the read could be answered
/// before the bus routed anything here. It is made here, on what `subscribe`
/// returned, and not handed in as a step, so a call site cannot leave it out.
/// `snapshot` is not called until the wait is over, so its request is not
/// even built before then.
pub(crate) async fn subscribe_then_snapshot<H, R, T, F>(
    subscribe: impl FnOnce() -> (H, R),
    snapshot: impl FnOnce() -> F,
) -> ((H, R), T)
where
    H: Handshake,
    F: Future<Output = T>,
{
    let (subscription, receiver) = subscribe();
    subscription.subscribed().await;
    let taken = snapshot().await;
    ((subscription, receiver), taken)
}

#[cfg(test)]
mod tests {
    use super::{Handshake, subscribe_then_snapshot};
    use std::cell::RefCell;

    /// A subscription whose handshake is not ready until polled twice, so a
    /// helper that only *creates* the wait without awaiting it to the end is
    /// caught too.
    struct Recording<'a>(&'a RefCell<Vec<&'static str>>);

    impl Handshake for Recording<'_> {
        fn subscribed(&self) -> impl Future<Output = ()> {
            let log = self.0;
            async move {
                tokio::task::yield_now().await;
                log.borrow_mut().push("match rule installed");
            }
        }
    }

    /// The helper subscribes, waits for the bus to have the match rule, and
    /// only then reads (#1573 review, #1551).
    ///
    /// **Falsification:** take the snapshot first (the pre-#1551 order) and
    /// the recorded order flips. Drop the `subscribed().await` and "match
    /// rule installed" never reaches the log; move it below the snapshot and
    /// the order flips. Call `snapshot` before the wait and poll it after,
    /// and "snapshot called" moves up.
    #[tokio::test]
    async fn the_read_waits_for_the_match_rule() {
        let log = RefCell::new(Vec::new());
        let ((_subscription, ()), ()) = subscribe_then_snapshot(
            || {
                log.borrow_mut().push("subscribe");
                (Recording(&log), ())
            },
            || {
                log.borrow_mut().push("snapshot called");
                async { log.borrow_mut().push("snapshot sent") }
            },
        )
        .await;
        assert_eq!(
            log.into_inner(),
            [
                "subscribe",
                "match rule installed",
                "snapshot called",
                "snapshot sent"
            ]
        );
    }
}

#![cfg(feature = "system-tests")]

mod common;

use common::ephemeral_bus;
use futures_signals::signal::SignalExt;
use futures_util::StreamExt;
use hytte_bus::test_support::SharedConnection;
use hytte_bus::{ProxyState, proxy_with};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread")]
async fn live_when_peer_present() {
    let (conn, _guard) = ephemeral_bus().await;
    let shared = SharedConnection::for_test_session(conn);
    shared.spawn_supervisor_for_test();

    let proxy = proxy_with(&shared, "org.freedesktop.DBus")
        .at_path("/org/freedesktop/DBus")
        .iface("org.freedesktop.DBus")
        .build()
        .await
        .expect("build proxy");

    let mut stream = proxy.liveness().to_stream();
    let mut saw_live = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(s)) = tokio::time::timeout(Duration::from_millis(50), stream.next()).await
            && matches!(s, ProxyState::Live)
        {
            saw_live = true;
            break;
        }
    }
    assert!(saw_live, "proxy never reached Live state");

    // Verify a method call works through the proxy.
    let names: Vec<String> = proxy.call("ListNames", &()).await.expect("ListNames");
    assert!(names.iter().any(|n| n == "org.freedesktop.DBus"));
}

#[tokio::test(flavor = "multi_thread")]
async fn peer_gone_then_back() {
    let (conn, guard) = ephemeral_bus().await;
    let address = guard.address.clone();

    // Stand up a peer that owns "mov.vibec0re.test.Vanishable".
    let peer = zbus::connection::Builder::address(address.as_str())
        .name("mov.vibec0re.test.Vanishable")
        .build()
        .await
        .unwrap();

    let shared = SharedConnection::for_test_session(conn);
    shared.spawn_supervisor_for_test();

    let proxy = proxy_with(&shared, "mov.vibec0re.test.Vanishable")
        .at_path("/")
        .iface("org.freedesktop.DBus.Peer")
        .build()
        .await
        .expect("build");

    let mut liveness = proxy.liveness().to_stream();
    // Wait for Live.
    while let Ok(Some(s)) = tokio::time::timeout(Duration::from_secs(1), liveness.next()).await {
        if matches!(s, ProxyState::Live) {
            break;
        }
    }

    // Drop the peer.
    drop(peer);

    // Expect PeerGone within 2s.
    let mut saw_peer_gone = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(s)) = tokio::time::timeout(Duration::from_millis(50), liveness.next()).await
            && matches!(s, ProxyState::PeerGone)
        {
            saw_peer_gone = true;
            break;
        }
    }
    assert!(saw_peer_gone, "expected PeerGone after peer dropped");
}

#[derive(Clone)]
struct Slowpoke;

#[zbus::interface(name = "mov.vibec0re.test.Slowpoke")]
impl Slowpoke {
    /// Deliberately never replies within a normal timeout.
    #[allow(clippy::unused_self)]
    async fn slow(&self) -> String {
        tokio::time::sleep(Duration::from_secs(3)).await;
        "eventually".to_string()
    }

    #[allow(clippy::unused_self)]
    fn fast(&self) -> String {
        "quick".to_string()
    }
}

/// A `BusProxy::call` to a wedged peer must return a (permanent) timeout error
/// bounded by the proxy's timeout, not hang the caller's task forever.
#[tokio::test(flavor = "multi_thread")]
async fn call_times_out_on_slow_peer() {
    let (conn, guard) = ephemeral_bus().await;
    let address = guard.address.clone();

    let _peer = zbus::connection::Builder::address(address.as_str())
        .name("mov.vibec0re.test.Slowpoke")
        .serve_at("/", Slowpoke)
        .build()
        .await
        .unwrap();

    let shared = SharedConnection::for_test_session(conn);
    shared.spawn_supervisor_for_test();

    let proxy = proxy_with(&shared, "mov.vibec0re.test.Slowpoke")
        .at_path("/")
        .iface("mov.vibec0re.test.Slowpoke")
        .timeout(Duration::from_millis(150))
        .build()
        .await
        .expect("build proxy");

    // Wait for Live.
    let mut liveness = proxy.liveness().to_stream();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ProxyState::Live)) =
            tokio::time::timeout(Duration::from_millis(50), liveness.next()).await
        {
            break;
        }
    }

    // A fast method completes well within the 150 ms timeout.
    let fast: Result<String, _> = proxy.call("Fast", &()).await;
    assert_eq!(fast.expect("fast call should succeed"), "quick");

    // The slow method (3 s) exceeds the timeout: the call must RETURN a
    // timeout error. Bound the whole thing so a regression (no timeout) fails
    // the test rather than hanging it.
    let slow: Result<String, hytte_bus::BusError> =
        tokio::time::timeout(Duration::from_secs(2), proxy.call("Slow", &()))
            .await
            .expect("BusProxy::call must return within its own timeout, not hang");
    let err = slow.expect_err("slow call should have timed out");
    // Typed, so a caller tells "no answer" from an error answer without
    // matching the text (#1551) — which still reads as it did before.
    assert!(
        matches!(err, hytte_bus::BusError::Timeout { .. }) && err.is_timeout(),
        "a call timeout is BusError::Timeout, got {err:?}"
    );
    assert!(
        !err.is_transient(),
        "a call timeout is not a lost connection, got {err:?}"
    );
    assert_eq!(
        err.to_string(),
        "bus operation permanently failed: proxy call timeout"
    );
}

/// A `BusProxy::call` queued behind the cached proxy's write lock gives up at
/// its own deadline, with the same `BusError::Timeout` a peer that never
/// answers gets (#1658). The lock is held as the watcher holds it to rebuild
/// or clear the cache, for the whole call, as a reader that was handed it and
/// is never polled again would keep the next rebuild (and every reader behind
/// that) waiting. Once it is released the same proxy answers as before.
///
/// **Falsification:** take the read lock outside the deadline again and the
/// call waits for it until the test's own 5 s bound.
#[tokio::test(flavor = "multi_thread")]
async fn call_waiting_for_the_cached_proxy_times_out_at_its_own_deadline() {
    let (conn, _guard) = ephemeral_bus().await;
    let shared = SharedConnection::for_test_session(conn);
    shared.spawn_supervisor_for_test();

    let proxy = proxy_with(&shared, "org.freedesktop.DBus")
        .at_path("/org/freedesktop/DBus")
        .iface("org.freedesktop.DBus")
        .timeout(Duration::from_millis(150))
        .build()
        .await
        .expect("build proxy");
    let mut liveness = proxy.liveness().to_stream();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(liveness.next().await, Some(ProxyState::Live)) {}
    })
    .await
    .expect("the proxy never went Live");

    let held = proxy.hold_cache_for_test().await;
    let waited: Result<Vec<String>, hytte_bus::BusError> =
        tokio::time::timeout(Duration::from_secs(5), proxy.call("ListNames", &()))
            .await
            .expect("BusProxy::call must answer within its own timeout, not wait for the cache");
    let err = waited.expect_err("a call that never got the cached proxy cannot have answered");
    assert!(
        err.is_timeout() && !err.is_transient(),
        "running out of time waiting for the cached proxy is BusError::Timeout, got {err:?}"
    );
    assert_eq!(
        err.to_string(),
        "bus operation permanently failed: proxy call timeout"
    );

    drop(held);
    let names: Vec<String> = proxy
        .call("ListNames", &())
        .await
        .expect("with the cache free again the proxy answers");
    assert!(names.iter().any(|n| n == "org.freedesktop.DBus"));
}

/// `BusProxy::call`'s transient tail runs outside the deadline too (#1658):
/// a call whose connection dies under it is reported `Transient` and clears
/// that connection even when the pool's lock, which the tail needs, is only
/// free after the proxy's timeout has passed. No supervisor loop runs, so a
/// cleared connection cannot reconnect to `$DBUS_SESSION_BUS_ADDRESS`.
///
/// **Falsification:** move the `invalidate_if_generation` tail inside the
/// timed block and the call answers `Timeout`.
#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_transport_error_is_settled_even_once_the_deadline_has_passed() {
    const BUDGET: Duration = Duration::from_secs(1);

    let (conn, guard) = ephemeral_bus().await;
    let peer = zbus::connection::Builder::address(guard.address.as_str())
        .name("mov.vibec0re.test.Slowpoke")
        .serve_at("/", Slowpoke)
        .build()
        .await
        .unwrap();
    let shared = SharedConnection::for_test_session(conn);
    let woken = shared.supervisor_notify_for_test();
    let proxy = proxy_with(&shared, "mov.vibec0re.test.Slowpoke")
        .at_path("/")
        .iface("mov.vibec0re.test.Slowpoke")
        .timeout(BUDGET)
        .build()
        .await
        .expect("build proxy");

    let call = tokio::spawn({
        let proxy = proxy.clone();
        async move { proxy.call::<_, String>("Slow", &()).await }
    });
    // In flight: `Slow` sleeps 3 s before it answers.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let held = shared.hold_lock_for_test().await;
    drop(peer);
    drop(guard);
    tokio::time::sleep(BUDGET * 3).await;
    drop(held);

    let err = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call must answer once the lock is free")
        .expect("the call task panicked")
        .expect_err("a call whose broker died cannot have answered");
    assert!(
        err.is_transient() && !err.is_timeout(),
        "a transport error that arrived inside the deadline is Transient however long \
         its tail waited for the lock, got {err:?}"
    );
    assert!(
        !shared.is_connected_for_test().await,
        "the dead connection must be cleared"
    );
    tokio::time::timeout(Duration::from_secs(1), woken.notified())
        .await
        .expect("the supervisor must be woken");
}

/// An error reply to a `BusProxy::call` keeps its D-Bus name (#1469). zbus 6
/// reports a reply whose name `zbus::fdo::Error` defines, such as the bus's
/// own `NameHasNoOwner`, as `zbus::Error::FDO` rather than the `MethodError`
/// zbus 5 gave, and `BusProxy::call` re-tags it so `dbus_name` still carries
/// the name every caller in the workspace matches on. It is an answer, not a
/// lost connection, so the pooled connection stays installed.
///
/// **Falsification:** drop `.map_err(reply_error)` from `BusProxy::call` and
/// `dbus_name` comes back `None`.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_reply_to_a_proxy_call_keeps_its_name() {
    let (conn, _guard) = ephemeral_bus().await;
    let shared = SharedConnection::for_test_session(conn);
    shared.spawn_supervisor_for_test();

    let proxy = proxy_with(&shared, "org.freedesktop.DBus")
        .at_path("/org/freedesktop/DBus")
        .iface("org.freedesktop.DBus")
        .build()
        .await
        .expect("build proxy");

    let answer: Result<String, hytte_bus::BusError> = proxy
        .call("GetNameOwner", &("mov.vibec0re.test.NobodyOwnsThis",))
        .await;
    match answer {
        Err(hytte_bus::BusError::Permanent { dbus_name, .. }) => assert_eq!(
            dbus_name.as_deref(),
            Some("org.freedesktop.DBus.Error.NameHasNoOwner")
        ),
        other => panic!("expected the bus's NameHasNoOwner, got {other:?}"),
    }
    assert!(
        shared.is_connected_for_test().await,
        "an error reply must not clear the pooled connection"
    );
}

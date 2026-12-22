//! The pairing agent's production registration, through the process-global
//! system connection, against a real `dbus-daemon` that counts every start
//! of `org.bluez` (#1652).
//!
//! Each test re-execs this test binary with `DBUS_SYSTEM_BUS_ADDRESS` set to
//! a fresh broker, for the reason and in the shape `bluetooth::devices`'
//! `real_bus` module gives (the harness is duplicated per module, the house
//! pattern for broker tests in this crate). The broker gives `org.bluez` an
//! activation file whose `Exec` appends a line to a file and exits 1: a start
//! the bus counts, and one that fails, so the name stays unowned. The broker
//! answers the call that caused it only once that process has exited, so the
//! line is written by the time the call's answer is in. Nothing here reaches
//! the host's buses.
//!
//! Some brokers cap the match rules each connection may add, which is how a
//! test makes the bus refuse the agent's owner rule: for good (a cap of 0),
//! or only on the connection a reconnect brings (a cap of 1 and a filler
//! spending the new connection's rule, #1710).
//!
//! Run with:
//!
//! ```sh
//! cargo test -p hytte-services --features system-tests --lib bluetooth::agent::real_bus
//! ```

use futures_util::StreamExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

/// Set on a child to the test it is to run.
const CHILD_ENV: &str = "HYTTE_BLUEZ_AGENT_REAL_BUS_CHILD";

/// Set on a child to the file its broker's `org.bluez` activation appends a
/// line to ([`activations`]).
const ACTIVATIONS_ENV: &str = "HYTTE_BLUEZ_AGENT_REAL_BUS_ACTIVATIONS";

/// Printed by a child that got to the end of its test, so the parent can
/// tell a pass from a filter that matched nothing.
const CHILD_OK: &str = "HYTTE_BLUEZ_AGENT_REAL_BUS_OK";

/// Upper bound on any one wait: a liveness guard, not a latency assertion.
const BUDGET: Duration = Duration::from_secs(30);

/// Upper bound on a refused rule landing once the broker has room. The
/// subscription task retries on `hytte-bus`'s ramp, whose ceiling is 30 s, so
/// the attempt that lands can come that long after the room does; [`BUDGET`]
/// on top of it is the guard.
const LANDING: Duration = Duration::from_secs(30).saturating_add(BUDGET);

/// Upper bound on a whole child process.
const CHILD_BUDGET: Duration = Duration::from_mins(2);

// ── The broker and the re-exec ──────────────────────────────────────────────

/// Kills the spawned `dbus-daemon` on drop; the `TempDir` holding its socket
/// outlives it.
struct Broker {
    child: Option<Child>,
    tmp: TempDir,
    address: String,
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            tokio::task::block_in_place(|| {
                let _ = tokio::runtime::Handle::current().block_on(child.wait());
            });
        }
    }
}

/// The file a broker's `org.bluez` activation appends to, in its tempdir.
fn activations_file(tmp: &TempDir) -> std::path::PathBuf {
    tmp.path().join("activations")
}

/// A fresh `dbus-daemon` with a counting `org.bluez` activation file, which
/// refuses match rules past `match_limit` per connection when it is `Some`.
async fn broker(match_limit: Option<u32>) -> Broker {
    let tmp = TempDir::new().expect("a tempdir for dbus-daemon");
    let address = format!("unix:path={}", tmp.path().join("bus").display());
    let limit = match_limit.map_or_else(String::new, |n| {
        format!(r#"<limit name="max_match_rules_per_connection">{n}</limit>"#)
    });
    let services = tmp.path().join("services");
    std::fs::create_dir(&services).expect("create the service directory");
    std::fs::write(
        services.join("org.bluez.service"),
        format!(
            "[D-BUS Service]\nName=org.bluez\nExec=/bin/sh -c \"echo activated >> {}; exit 1\"\n",
            activations_file(&tmp).display()
        ),
    )
    .expect("write the org.bluez activation file");
    let config = tmp.path().join("bus.conf");
    std::fs::write(
        &config,
        format!(
            r#"<?xml version="1.0"?>
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  {limit}
  <servicedir>{}</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            services.display()
        ),
    )
    .expect("write the dbus-daemon config");
    let mut child = Command::new("dbus-daemon")
        .arg("--config-file")
        .arg(&config)
        .arg("--print-address=1")
        .arg("--nofork")
        .stdout(Stdio::piped())
        // Nothing reads it, and a pipe nobody reads blocks the broker once
        // it is full (#1651 review).
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn dbus-daemon (package `dbus`)");
    let stdout = child.stdout.take().expect("dbus-daemon's stdout");
    let printed = tokio::time::timeout(BUDGET, BufReader::new(stdout).lines().next_line())
        .await
        .expect("dbus-daemon printed no address")
        .expect("read dbus-daemon's address")
        .expect("dbus-daemon closed its stdout");
    assert!(printed.contains("unix:path="), "{printed}");
    Broker {
        child: Some(child),
        tmp,
        address,
    }
}

/// This test's name as the harness filters it (`--exact`).
fn test_name(test: &str) -> String {
    let module = module_path!();
    let module = module.split_once("::").map_or(module, |(_, rest)| rest);
    format!("{module}::{test}")
}

/// The system bus address when this process is the child running `test`;
/// `None` in the parent.
fn in_child(test: &str) -> Option<String> {
    (std::env::var(CHILD_ENV).ok() == Some(test_name(test)))
        .then(|| std::env::var("DBUS_SYSTEM_BUS_ADDRESS").expect("the broker's address"))
}

/// Run `test` in a re-exec'd child whose system bus is a fresh broker, set up
/// with `match_limit` ([`broker`]).
async fn run_in_child(test: &str, match_limit: Option<u32>) {
    let name = test_name(test);
    let bus = broker(match_limit).await;
    let no_session = format!("unix:path={}", bus.tmp.path().join("no-session").display());
    let out = tokio::time::timeout(
        CHILD_BUDGET,
        Command::new(std::env::current_exe().expect("this test binary's path"))
            .args(["--exact", "--nocapture", "--test-threads=1", &name])
            .env(CHILD_ENV, &name)
            .env(ACTIVATIONS_ENV, activations_file(&bus.tmp))
            .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.address)
            .env("DBUS_SESSION_BUS_ADDRESS", &no_session)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("the child finished")
    .expect("spawn the child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(&format!("{CHILD_OK} {name}")),
        "{name} failed in the child ({:?})\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        out.status
    );
}

/// In a child: how many times its broker has started `org.bluez` so far.
fn activations() -> usize {
    let file = std::env::var(ACTIVATIONS_ENV).expect("the activation file's path");
    std::fs::read_to_string(file).map_or(0, |s| s.lines().count())
}

/// The positive control of the activation counts: a call to `org.bluez`
/// sent **plain**, which the broker counts as a start while nothing owns the
/// name. So a zero beside it is a zero.
async fn plain_call_to_bluez() -> Result<String, hytte_bus::BusError> {
    hytte_bus::call(hytte_bus::BusKind::System, "org.bluez")
        .at_path("/")
        .iface("org.freedesktop.DBus.Introspectable")
        .method("Introspect")
        .args(())
        .send::<String>()
        .await
}

fn no_owner<T>(answer: &Result<T, hytte_bus::BusError>) -> bool {
    matches!(answer, Err(e) if e.is_no_owner())
}

// ── A scripted bluetoothd's AgentManager1 ───────────────────────────────────

/// A connection owning `org.bluez` that answers `AgentManager1`'s two calls.
/// With `leave_on_register` it gives the name up on `RegisterAgent`, before
/// it answers it: bluetoothd exiting between the agent's two calls.
///
/// Like bluetoothd it answers a second `RegisterAgent` from a unique name it
/// already took one from with `org.bluez.Error.AlreadyExists`
/// (`register_agent`, `src/agent.c`), and unlike it, it keeps every caller's
/// agent when the caller's connection goes.
struct FakeBluez {
    conn: zbus::Connection,
    /// The `AgentManager1` members it was sent, in order, each with the
    /// unique name that sent it.
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

async fn fake_bluez(address: &str, leave_on_register: bool) -> FakeBluez {
    let fake = serve_agent_manager(address, leave_on_register).await;
    fake.conn
        .request_name("org.bluez")
        .await
        .expect("own org.bluez");
    fake
}

/// [`fake_bluez`] for a broker that refuses every match rule. zbus's
/// `request_name` adds two (`NameAcquired`, `NameLost`) before it asks, so
/// there it fails; this takes `org.bluez` with a bare `RequestName` instead.
/// zbus's `release_name` gives up only what `request_name` took, so this one
/// owns `org.bluez` until its connection goes.
async fn fake_bluez_without_rules(address: &str) -> FakeBluez {
    /// `DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER`.
    const PRIMARY_OWNER: u32 = 1;
    let fake = serve_agent_manager(address, false).await;
    let reply = fake
        .conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "RequestName",
            &("org.bluez", 0_u32),
        )
        .await
        .expect("RequestName org.bluez");
    let reply: u32 = reply.body().deserialize().expect("RequestName's reply");
    assert_eq!(reply, PRIMARY_OWNER, "the scripted bluez owns org.bluez");
    fake
}

/// A connection that answers `AgentManager1`'s two calls, as [`fake_bluez`]
/// describes, and owns nothing yet. Its responder adds no match rule.
async fn serve_agent_manager(address: &str, leave_on_register: bool) -> FakeBluez {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the scripted bluez connects");
    let mut stream = zbus::MessageStream::from(&conn);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (task_conn, task_calls) = (conn.clone(), calls.clone());
    tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let hdr = msg.header();
            let iface = hdr.interface().map(ToString::to_string).unwrap_or_default();
            let member = hdr.member().map(ToString::to_string).unwrap_or_default();
            if iface != "org.bluez.AgentManager1" {
                let _ = task_conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                    .await;
                continue;
            }
            let sender = hdr.sender().map(ToString::to_string).unwrap_or_default();
            let held = {
                let mut calls = task_calls.lock().expect("calls");
                let held = member == "RegisterAgent"
                    && calls
                        .iter()
                        .any(|(m, s)| m == "RegisterAgent" && *s == sender);
                calls.push((member.clone(), sender));
                held
            };
            if leave_on_register && member == "RegisterAgent" {
                let _ = task_conn.release_name("org.bluez").await;
            }
            if held {
                let _ = task_conn
                    .reply_error(&hdr, "org.bluez.Error.AlreadyExists", &"Already Exists")
                    .await;
                continue;
            }
            let _ = task_conn.reply(&hdr, &()).await;
        }
    });
    FakeBluez { conn, calls }
}

impl FakeBluez {
    /// The `AgentManager1` members it was sent, in order.
    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .map(|(member, _)| member.clone())
            .collect()
    }

    /// The unique names that registered, in the order they finished: each
    /// sent a `RegisterAgent` and a `RequestDefaultAgent`, which the agent
    /// sends only after a `RegisterAgent` that was taken.
    fn registered_from(&self) -> Vec<String> {
        let calls = self.calls.lock().expect("calls");
        let mut senders: Vec<String> = Vec::new();
        for (member, sender) in calls.iter() {
            if member == "RequestDefaultAgent"
                && !senders.contains(sender)
                && calls
                    .iter()
                    .any(|(m, s)| m == "RegisterAgent" && s == sender)
            {
                senders.push(sender.clone());
            }
        }
        senders
    }

    /// How many registrations `name` finished: the `RequestDefaultAgent`s it
    /// sent, which the agent sends only after a `RegisterAgent` that was
    /// taken or already held.
    fn registrations_from(&self, name: &str) -> usize {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|(member, sender)| member == "RequestDefaultAgent" && sender == name)
            .count()
    }
}

/// Spend `conn`'s one match rule on a filler, and check a second rule is
/// refused, as `hytte-bus`'s `tests/rule_lost.rs` does: a rule with a member
/// nothing emits, distinct from any the shell adds, since zbus sends one
/// `AddMatch` per distinct rule per connection. That the filler lands is how
/// a test knows `conn` started with no rule of its own; that the second is
/// refused, that the broker enforces the quota.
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

/// Wait until `done` holds, polling: a liveness guard bounded by [`BUDGET`].
async fn until(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(BUDGET, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never saw {what}"));
}

// ── The tests ───────────────────────────────────────────────────────────────

/// Neither of the registration's two calls starts bluetoothd (#1652), and
/// the bus answers each with what `register_until_accepted` reads as
/// bluetoothd not running.
///
/// `RegisterAgent` is sent to an `org.bluez` that has never had an owner.
/// Then a scripted bluetoothd takes `RegisterAgent` and gives its name up
/// before answering, so `RequestDefaultAgent` goes to an `org.bluez` with no
/// owner. The positive control is a plain call to the same name
/// ([`plain_call_to_bluez`]): the broker counts its start.
///
/// **Falsification:** drop `no_auto_start()` from `RegisterAgent` in
/// `register_agent_once` and the first registration starts bluetoothd; drop
/// it from `RequestDefaultAgent` and the second one does.
#[tokio::test(flavor = "multi_thread")]
async fn the_registration_never_starts_bluetoothd() {
    const TEST: &str = "the_registration_never_starts_bluetoothd";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };

    let unowned = super::register_agent_once().await;
    assert_eq!(
        activations(),
        0,
        "RegisterAgent started bluetoothd ({unowned:?})"
    );
    assert!(
        no_owner(&unowned),
        "the bus did not answer that nothing owns org.bluez: {unowned:?}"
    );

    let fake = fake_bluez(&address, true).await;
    let half = super::register_agent_once().await;
    assert_eq!(
        fake.calls(),
        ["RegisterAgent"],
        "bluetoothd was not left between the two calls"
    );
    assert_eq!(
        activations(),
        0,
        "RequestDefaultAgent started bluetoothd ({half:?})"
    );
    assert!(
        no_owner(&half),
        "the bus did not answer RequestDefaultAgent that nothing owns org.bluez: {half:?}"
    );

    let plain = plain_call_to_bluez().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain call starts bluetoothd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The production registration loop does not start a bluetoothd that is not
/// running at start-up, and registers with one that starts later (#1652).
/// Until #1652 the start-up registration was sent plain, and it was what
/// started bluetoothd.
///
/// The loop runs on the production owner subscription, registration and bus
/// question (`run_agent`'s own pieces), with the registration wrapped to
/// count its answers, so the test knows the start-up one was answered before
/// it starts bluetoothd. The positive control is a plain call to
/// `org.bluez` once bluetoothd has left again ([`plain_call_to_bluez`]).
///
/// Since #1680 the start-up registration does not wait for the owner rule,
/// and on this fresh broker the bluetoothd started after its answer is
/// there before the rule is: its `NameOwnerChanged` reaches nobody, and it
/// is the loop's repeat of the start-up registration, once the rule is in,
/// that registers with it (8 of 8 runs with the repeat dropped never
/// registered). Which of the two registers is down to how fast the rule
/// lands, so this test takes either; the `NameOwnerChanged` path alone is
/// `a_bluetoothd_that_starts_after_the_owner_rule_is_registered_on_its_owner_change`'s.
///
/// **Falsification:** drop `no_auto_start()` from `RegisterAgent` in
/// `register_agent_once` and the start-up registration starts bluetoothd;
/// drop the repeat (`agent_loop`'s `rule.subscribed()` arm owes no
/// `Pass::Repeat`) and the bluetoothd that starts is never registered with.
#[tokio::test(flavor = "multi_thread")]
async fn the_agent_registers_with_a_bluetoothd_that_starts_later() {
    const TEST: &str = "the_agent_registers_with_a_bluetoothd_that_starts_later";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };

    let answered = Arc::new(AtomicU32::new(0));
    let registering = {
        let answered = answered.clone();
        tokio::spawn(async move {
            let owner_sub = crate::bluetooth::devices::name_owner_changed();
            let mut owner_items = owner_sub.items();
            super::agent_loop(
                &owner_sub,
                &mut owner_items,
                || {
                    let answered = answered.clone();
                    async move {
                        let answer = super::register_agent_once().await;
                        answered.fetch_add(1, Ordering::SeqCst);
                        answer
                    }
                },
                crate::bluetooth::devices::bluez_has_owner,
                crate::wifi::nm_registrar::REGISTER_RETRY,
            )
            .await;
        })
    };
    until("the start-up registration answered", || {
        answered.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(
        activations(),
        0,
        "the start-up registration started bluetoothd"
    );

    // bluetoothd starts. The loop's repeat registers with it, or its
    // `NameOwnerChanged` does, or both, so there can be more than one
    // `RegisterAgent`. Registered means a `RequestDefaultAgent`, which only
    // follows a `RegisterAgent` that was taken.
    let fake = fake_bluez(&address, false).await;
    until("the agent registered with the new bluetoothd", || {
        fake.calls().last().map(String::as_str) == Some("RequestDefaultAgent")
    })
    .await;
    assert_eq!(activations(), 0, "nothing was started on the way");

    // bluetoothd leaves again, for the control.
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");
    let plain = plain_call_to_bluez().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain call starts bluetoothd ({:?})",
        plain.err()
    );
    registering.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// With the owner rule installed before the start-up registration goes out,
/// a bluetoothd that starts later is registered with by its
/// `NameOwnerChanged` (#1652), and nothing is repeated: the registration
/// went out with the rule in (#1680). The test waits for the rule before it
/// starts the loop, which is how every registration after the start-up one
/// goes out, since the wakes come through the rule.
///
/// **Falsification:** let a new owner not wake the waiting loop (its
/// `AgentWake::Register` arm sets nothing) and the bluetoothd that starts is
/// never registered with.
#[tokio::test(flavor = "multi_thread")]
async fn a_bluetoothd_that_starts_after_the_owner_rule_is_registered_on_its_owner_change() {
    const TEST: &str =
        "a_bluetoothd_that_starts_after_the_owner_rule_is_registered_on_its_owner_change";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };

    let owner_sub = crate::bluetooth::devices::name_owner_changed();
    let mut owner_items = owner_sub.items();
    tokio::time::timeout(BUDGET, owner_sub.subscribed())
        .await
        .expect("the broker installs the owner rule");
    let answered = Arc::new(AtomicU32::new(0));
    let registering = {
        let answered = answered.clone();
        tokio::spawn(async move {
            super::agent_loop(
                &owner_sub,
                &mut owner_items,
                || {
                    let answered = answered.clone();
                    async move {
                        let answer = super::register_agent_once().await;
                        answered.fetch_add(1, Ordering::SeqCst);
                        answer
                    }
                },
                crate::bluetooth::devices::bluez_has_owner,
                crate::wifi::nm_registrar::REGISTER_RETRY,
            )
            .await;
        })
    };
    until("the start-up registration answered", || {
        answered.load(Ordering::SeqCst) >= 1
    })
    .await;

    // bluetoothd starts.
    let fake = fake_bluez(&address, false).await;
    until(
        "the registration its owner change asked for answered",
        || answered.load(Ordering::SeqCst) >= 2,
    )
    .await;
    assert_eq!(
        fake.calls(),
        ["RegisterAgent", "RequestDefaultAgent"],
        "the agent registered with the new bluetoothd once"
    );
    assert_eq!(activations(), 0, "nothing was started on the way");
    registering.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// On a bus that refuses the owner subscription's match rule, the agent
/// still registers with a running bluetoothd (#1680). The broker allows no
/// match rule at all (`max_match_rules_per_connection` 0), so the rule
/// `agent_loop` follows bluetoothd by is never installed; the test checks
/// that. From #1652 until #1680 the start-up registration waited for that
/// rule, with no deadline, so the agent was never registered. Nothing more
/// goes out before the first re-check (`RULE_RECHECK`), which the next two
/// tests are about.
///
/// The loop runs on `run_agent`'s own pieces, as in
/// `the_agent_registers_with_a_bluetoothd_that_starts_later`.
///
/// **Falsification:** put `rule.subscribed().await` back in front of the
/// start-up registration and the agent never registers.
#[tokio::test(flavor = "multi_thread")]
async fn the_agent_registers_on_a_bus_that_refuses_the_owner_rule() {
    const TEST: &str = "the_agent_registers_on_a_bus_that_refuses_the_owner_rule";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(0)).await;
    };

    // bluetoothd is running when the shell starts.
    let fake = fake_bluez_without_rules(&address).await;
    let owner_sub = crate::bluetooth::devices::name_owner_changed();
    let registering = {
        let owner_sub = owner_sub.clone();
        tokio::spawn(async move {
            let mut owner_items = owner_sub.items();
            super::agent_loop(
                &owner_sub,
                &mut owner_items,
                super::register_agent_once,
                crate::bluetooth::devices::bluez_has_owner,
                crate::wifi::nm_registrar::REGISTER_RETRY,
            )
            .await;
        })
    };
    until("the agent registered with the running bluetoothd", || {
        fake.calls() == ["RegisterAgent", "RequestDefaultAgent"]
    })
    .await;

    // The control: the broker refused the rule, so the registration above
    // did not wait for it.
    assert!(
        tokio::time::timeout(Duration::from_secs(1), owner_sub.subscribed())
            .await
            .is_err(),
        "the broker installed the owner rule, so this test shows nothing"
    );
    assert_eq!(
        fake.calls(),
        ["RegisterAgent", "RequestDefaultAgent"],
        "the agent registered more than once before the first re-check"
    );
    assert_eq!(activations(), 0, "nothing was started on the way");
    registering.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The control both refused-rule tests below share: the broker really
/// refused the owner rule, so nothing reached the agent through it.
async fn assert_the_rule_was_refused(owner_sub: &hytte_bus::SignalSubscription) {
    assert!(
        tokio::time::timeout(Duration::from_secs(1), owner_sub.subscribed())
            .await
            .is_err(),
        "the broker installed the owner rule, so this test shows nothing"
    );
}

/// On a bus that refuses the owner rule, a bluetoothd that starts half a
/// second after the shell, so after the start-up registration met no owner,
/// is registered with within the first re-check period (#1707 review,
/// LOW-2). No `NameOwnerChanged` reaches the agent there, so before the
/// re-check it waited for the rule for good: the review measured no call in
/// 10 s.
///
/// **Falsification:** remove the timer arm from `agent_loop`'s wait for the
/// rule and the bluetoothd is never registered with.
#[tokio::test(flavor = "multi_thread")]
async fn on_a_bus_that_refuses_the_owner_rule_a_bluetoothd_that_starts_later_is_registered_with() {
    const TEST: &str =
        "on_a_bus_that_refuses_the_owner_rule_a_bluetoothd_that_starts_later_is_registered_with";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(0)).await;
    };

    let started = tokio::time::Instant::now();
    let owner_sub = crate::bluetooth::devices::name_owner_changed();
    let answered = Arc::new(AtomicU32::new(0));
    let registering = {
        let (owner_sub, answered) = (owner_sub.clone(), answered.clone());
        tokio::spawn(async move {
            let mut owner_items = owner_sub.items();
            super::agent_loop(
                &owner_sub,
                &mut owner_items,
                || {
                    let answered = answered.clone();
                    async move {
                        let answer = super::register_agent_once().await;
                        answered.fetch_add(1, Ordering::SeqCst);
                        answer
                    }
                },
                crate::bluetooth::devices::bluez_has_owner,
                crate::wifi::nm_registrar::REGISTER_RETRY,
            )
            .await;
        })
    };
    until("the start-up registration answered", || {
        answered.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(
        activations(),
        0,
        "the start-up registration started bluetoothd"
    );

    // bluetoothd starts half a second after the shell.
    tokio::time::sleep_until(started + Duration::from_millis(500)).await;
    let fake = fake_bluez_without_rules(&address).await;
    until(
        "the agent registered with the bluetoothd that started",
        || !fake.registered_from().is_empty(),
    )
    .await;
    let took = started.elapsed();
    assert!(
        took < super::RULE_RECHECK.first + Duration::from_secs(5),
        "registered {took:?} in: not at the first re-check"
    );
    assert_the_rule_was_refused(&owner_sub).await;
    assert_eq!(activations(), 0, "nothing was started on the way");
    registering.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// On a bus that refuses the owner rule, a reconnect of the shell's own
/// system-bus connection does not lose the agent for good (#1707 review,
/// LOW-2). bluetoothd keys agents by the caller's unique name and drops one
/// whose connection goes, and the reconnect brings a new name. On a bus with
/// the rule, the rebuilt subscription's `Resubscribed` marker registers again;
/// with the rule refused no marker ever comes, and before the re-check the
/// agent stayed registered under the old name only. Here the scripted
/// bluetoothd keeps every caller, so the test asks for a registration from a
/// unique name other than the first.
///
/// **Falsification:** remove the timer arm from `agent_loop`'s wait for the
/// rule and only the first unique name ever registers.
#[tokio::test(flavor = "multi_thread")]
async fn on_a_bus_that_refuses_the_owner_rule_a_reconnect_registers_the_agent_again() {
    const TEST: &str = "on_a_bus_that_refuses_the_owner_rule_a_reconnect_registers_the_agent_again";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(0)).await;
    };

    // bluetoothd is running when the shell starts.
    let fake = fake_bluez_without_rules(&address).await;
    let owner_sub = crate::bluetooth::devices::name_owner_changed();
    let registering = {
        let owner_sub = owner_sub.clone();
        tokio::spawn(async move {
            let mut owner_items = owner_sub.items();
            super::agent_loop(
                &owner_sub,
                &mut owner_items,
                super::register_agent_once,
                crate::bluetooth::devices::bluez_has_owner,
                crate::wifi::nm_registrar::REGISTER_RETRY,
            )
            .await;
        })
    };
    until("the agent registered with the running bluetoothd", || {
        fake.calls() == ["RegisterAgent", "RequestDefaultAgent"]
    })
    .await;
    let first = fake.registered_from();
    assert_eq!(first.len(), 1, "one unique name registered: {first:?}");

    // The shell's system-bus connection is replaced.
    let reconnected = tokio::time::Instant::now();
    hytte_bus::test_support::pooled(hytte_bus::BusKind::System)
        .reconnect_for_test()
        .await;
    until("the agent registered again from the new connection", || {
        fake.registered_from().iter().any(|name| *name != first[0])
    })
    .await;
    let took = reconnected.elapsed();
    assert!(
        took < super::RULE_RECHECK.first + Duration::from_secs(5),
        "registered again {took:?} after the reconnect: not at the first re-check"
    );
    assert_the_rule_was_refused(&owner_sub).await;
    assert_eq!(activations(), 0, "nothing was started on the way");
    registering.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// `register_agent_once` tells a registration bluetoothd takes fresh from one
/// it already holds (#1710 item 2), which is what lets a repeat that a
/// bluetoothd that took over since takes fresh be said at `info!`. The
/// scripted bluetoothd answers a second `RegisterAgent` from the same unique
/// name `AlreadyExists`, as bluetoothd does, and `RequestDefaultAgent` still
/// follows it, as it always has.
///
/// **Falsification:** read `AlreadyExists` as a fresh registration in
/// `register_agent_once` and the second answer is `Fresh`; return before
/// `RequestDefaultAgent` on it and the calls stop at the second
/// `RegisterAgent`.
#[tokio::test(flavor = "multi_thread")]
async fn a_registration_bluetoothd_already_holds_is_told_from_a_fresh_one() {
    const TEST: &str = "a_registration_bluetoothd_already_holds_is_told_from_a_fresh_one";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };

    let fake = fake_bluez(&address, false).await;
    let first = super::register_agent_once().await;
    let again = super::register_agent_once().await;
    assert_eq!(
        first.as_ref().ok(),
        Some(&super::Registered::Fresh),
        "the first registration: {first:?}"
    );
    assert_eq!(
        again.as_ref().ok(),
        Some(&super::Registered::Held),
        "the one bluetoothd already holds: {again:?}"
    );
    assert_eq!(
        fake.calls(),
        [
            "RegisterAgent",
            "RequestDefaultAgent",
            "RegisterAgent",
            "RequestDefaultAgent"
        ],
        "RequestDefaultAgent follows both"
    );
    assert_eq!(activations(), 0, "nothing was started on the way");
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// **The #1710 case on a real broker.** The owner rule is in, a reconnect
/// of the shell's own system-bus connection costs it, and the broker refuses
/// it on the new connection. bluetoothd keys agents by the caller's unique
/// name and drops one whose connection goes, so the agent has to be
/// registered again from the new name, and with the rule out no owner change
/// and no `Resubscribed` marker comes to ask for that. The loop sees the rule
/// go (`SignalSubscription::unsubscribed`, through `RuleWatch`) and goes back
/// to its re-check timer, whose first re-check registers from the new
/// connection. Once the broker has room again, the rule lands behind its
/// marker, and the marker registers again. Until #1710 the first
/// registration from the new name was the marker's, and against a quota
/// that never frees there was none.
///
/// **How the broker refuses only the new connection's rule.** It allows one
/// match rule per connection, which is what the owner subscription costs: a
/// subscription to `org.freedesktop.DBus` itself is one rule, where one to
/// any other well-known name is two, zbus adding a rule of its own to follow
/// the owner (measured in `hytte-bus`'s `tests/rule_lost.rs`). The scripted
/// bluetoothd takes `org.bluez` without a rule
/// ([`fake_bluez_without_rules`]), and the calls the agent makes add none.
/// The replacement connection is built the way the supervisor builds one,
/// and its one rule is spent on a filler ([`use_up_quota`]) before it is
/// installed where the supervisor installs one. The hook drops the pool.s lock before it
/// bumps the epoch, but the connection is swapped first, so the rebuild the
/// epoch starts can only find the new connection, and be refused there; no
/// failed attempt on a dead connection comes in between.
///
/// **Falsification:** remove the loss arm from `agent_loop`'s wait with the
/// rule in, and the new connection never registers while the filler is
/// held.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_lost_on_a_reconnect_and_refused_is_rechecked_from_the_new_connection() {
    const TEST: &str =
        "a_rule_lost_on_a_reconnect_and_refused_is_rechecked_from_the_new_connection";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(1)).await;
    };

    // bluetoothd is running when the shell starts, and the rule is in before
    // the loop starts, so the start-up registration goes out with it in and
    // the loop then waits with the rule in.
    let fake = fake_bluez_without_rules(&address).await;
    let owner_sub = crate::bluetooth::devices::name_owner_changed();
    tokio::time::timeout(BUDGET, owner_sub.subscribed())
        .await
        .expect("the broker installs the owner rule on the first connection");
    let registering = {
        let owner_sub = owner_sub.clone();
        tokio::spawn(async move {
            let mut owner_items = owner_sub.items();
            super::agent_loop(
                &owner_sub,
                &mut owner_items,
                super::register_agent_once,
                crate::bluetooth::devices::bluez_has_owner,
                crate::wifi::nm_registrar::REGISTER_RETRY,
            )
            .await;
        })
    };
    until("the start-up registration", || {
        fake.registered_from().len() == 1
    })
    .await;
    let old_name = fake.registered_from()[0].clone();

    // The reconnect, onto a connection whose quota is spent.
    let replacement = hytte_bus::test_support::connect(&address)
        .await
        .expect("build the replacement connection");
    let new_name = replacement
        .unique_name()
        .expect("the replacement's unique name")
        .to_string();
    assert_ne!(new_name, old_name, "the reconnect brings a new unique name");
    let filler = use_up_quota(&replacement).await;
    let swapped = tokio::time::Instant::now();
    hytte_bus::test_support::pooled(hytte_bus::BusKind::System)
        .install_fresh_connection_for_test(replacement)
        .await;
    tokio::time::timeout(BUDGET, owner_sub.unsubscribed())
        .await
        .expect("the owner rule never read as gone after the reconnect");

    // The first re-check registers from the new connection.
    until("the agent registered from the new connection", || {
        fake.registrations_from(&new_name) >= 1
    })
    .await;
    let took = swapped.elapsed();
    assert!(
        took < super::RULE_RECHECK.first + Duration::from_secs(5),
        "registered from the new connection {took:?} after the reconnect: not at the first \
         re-check"
    );
    assert!(
        !owner_sub.is_subscribed(),
        "the broker installed the owner rule on the new connection, so this test shows nothing"
    );

    // The broker has room again: the rule lands behind its marker, and the
    // marker registers.
    let before = fake.registrations_from(&new_name);
    tokio::time::timeout(BUDGET, zbus::AsyncDrop::async_drop(filler))
        .await
        .expect("the filler's RemoveMatch");
    tokio::time::timeout(LANDING, owner_sub.subscribed())
        .await
        .expect("the owner rule never landed once the broker had room");
    until("the marker's registration once the rule is back", || {
        fake.registrations_from(&new_name) > before
    })
    .await;
    assert_eq!(activations(), 0, "nothing was started on the way");
    registering.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

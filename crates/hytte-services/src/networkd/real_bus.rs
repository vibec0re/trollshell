//! networkd's production link reads, through the process-global system
//! connection, against a real `dbus-daemon` that counts every start of
//! `org.freedesktop.network1`, and a scripted networkd (#1652).
//!
//! Each test re-execs this test binary with `DBUS_SYSTEM_BUS_ADDRESS` set to
//! a fresh broker, for the reason and in the shape `bluetooth::devices`'
//! `real_bus` module gives (the harness is duplicated per module, the house
//! pattern for broker tests in this crate). The broker gives
//! `org.freedesktop.network1` an activation file whose `Exec` appends a line
//! to a file and exits 1: a start the bus counts, and one that fails, so the
//! name stays unowned. The broker answers the call that caused it only once
//! that process has exited, so the line is written by the time the call's
//! answer is in. Nothing here reaches the host's buses.
//!
//! Run with:
//!
//! ```sh
//! cargo test -p hytte-services --features system-tests --lib networkd::real_bus
//! ```

use super::{
    Link, LinkBackend, LinkSource, NETWORKD_NAME, OperationalState, networkd_not_running,
    probe_link_backend, read_networkd_links, refresh,
};
use futures_signals::signal::Mutable;
use futures_util::StreamExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use zbus::zvariant::OwnedObjectPath;

/// Set on a child to the test it is to run.
const CHILD_ENV: &str = "HYTTE_NETWORKD_REAL_BUS_CHILD";

/// Set on a child to the file its broker's `org.freedesktop.network1`
/// activation appends a line to ([`activations`]).
const ACTIVATIONS_ENV: &str = "HYTTE_NETWORKD_REAL_BUS_ACTIVATIONS";

/// Printed by a child that got to the end of its test, so the parent can
/// tell a pass from a filter that matched nothing.
const CHILD_OK: &str = "HYTTE_NETWORKD_REAL_BUS_OK";

/// Upper bound on any one wait: a liveness guard, not a latency assertion.
const BUDGET: Duration = Duration::from_secs(30);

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

/// The file a broker's activation appends to, in its tempdir.
fn activations_file(tmp: &TempDir) -> std::path::PathBuf {
    tmp.path().join("activations")
}

/// A fresh `dbus-daemon` with a counting `org.freedesktop.network1`
/// activation file.
async fn broker() -> Broker {
    let tmp = TempDir::new().expect("a tempdir for dbus-daemon");
    let address = format!("unix:path={}", tmp.path().join("bus").display());
    let services = tmp.path().join("services");
    std::fs::create_dir(&services).expect("create the service directory");
    std::fs::write(
        services.join(format!("{NETWORKD_NAME}.service")),
        format!(
            "[D-BUS Service]\nName={NETWORKD_NAME}\nExec=/bin/sh -c \"echo activated >> {}; exit 1\"\n",
            activations_file(&tmp).display()
        ),
    )
    .expect("write the network1 activation file");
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

/// Run `test` in a re-exec'd child whose system bus is a fresh broker.
async fn run_in_child(test: &str) {
    let name = test_name(test);
    let bus = broker().await;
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

/// In a child: how many times its broker has started networkd so far.
fn activations() -> usize {
    let file = std::env::var(ACTIVATIONS_ENV).expect("the activation file's path");
    std::fs::read_to_string(file).map_or(0, |s| s.lines().count())
}

/// The positive control of the activation counts: `ListLinks`, sent
/// **plain**, which the broker counts as a start while nothing owns
/// networkd's name. So a zero beside it is a zero.
async fn plain_list_links() -> Result<Vec<(i32, String, OwnedObjectPath)>, hytte_bus::BusError> {
    hytte_bus::call(hytte_bus::BusKind::System, NETWORKD_NAME)
        .at_path(super::MANAGER_PATH)
        .iface(super::MANAGER_IFACE)
        .method("ListLinks")
        .args(())
        .send()
        .await
}

// ── A scripted networkd ─────────────────────────────────────────────────────

/// One `Describe` answer: an address and a default route
/// (`networkd`'s own JSON shape, as `parse_describe` reads it).
const DESCRIBE: &str = r#"{
    "OperationalState": "routable",
    "Addresses": [{"Family": 2, "Address": [192, 168, 1, 42], "PrefixLength": 24}],
    "RouteData": [{"Family": 2, "Destination": [0, 0, 0, 0], "DestinationPrefixLength": 0, "Gateway": [192, 168, 1, 1]}]
}"#;

/// A connection owning networkd's name with two links, `eth0` and `wlan0`,
/// both routable. With `leave_on = Some((member, nth))`, it gives the name up
/// when it is sent that member (`ListLinks`, `Describe` or `Get`) for the
/// `nth` time (from 1), before it answers: networkd exiting in the middle of
/// a read. Returns the connection and the members it was sent.
async fn fake_networkd(
    address: &str,
    leave_on: Option<(&'static str, usize)>,
) -> (zbus::Connection, Arc<Mutex<Vec<String>>>) {
    let conn = zbus::connection::Builder::address(address)
        .expect("the broker's address")
        .build()
        .await
        .expect("the scripted networkd connects");
    let mut stream = zbus::MessageStream::from(&conn);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (task_conn, task_calls) = (conn.clone(), calls.clone());
    tokio::spawn(async move {
        let mut leave_on = leave_on;
        while let Some(Ok(msg)) = stream.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let hdr = msg.header();
            let member = hdr.member().map(ToString::to_string).unwrap_or_default();
            let nth = {
                let mut calls = task_calls.lock().expect("calls");
                calls.push(member.clone());
                calls.iter().filter(|m| **m == member).count()
            };
            if leave_on == Some((member.as_str(), nth)) {
                leave_on = None;
                let _ = task_conn.release_name(NETWORKD_NAME).await;
            }
            let _ = match member.as_str() {
                "ListLinks" => {
                    let links: Vec<(i32, String, OwnedObjectPath)> = [(2, "eth0"), (3, "wlan0")]
                        .into_iter()
                        .map(|(idx, name)| {
                            let path = format!("{}/link/_3{idx}", super::MANAGER_PATH);
                            (
                                idx,
                                name.to_owned(),
                                OwnedObjectPath::try_from(path).expect("a path"),
                            )
                        })
                        .collect();
                    task_conn.reply(&hdr, &links).await
                }
                "Describe" => task_conn.reply(&hdr, &DESCRIBE).await,
                "Get" => {
                    task_conn
                        .reply(&hdr, &zbus::zvariant::Value::from("routable"))
                        .await
                }
                _ => {
                    task_conn
                        .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                        .await
                }
            };
        }
    });
    conn.request_name(NETWORKD_NAME)
        .await
        .expect("own org.freedesktop.network1");
    (conn, calls)
}

/// The links a refresh had published before: one, named so that a list
/// networkd answers differs from it.
fn published_before() -> Mutable<Vec<Link>> {
    Mutable::new(vec![Link {
        idx: 9,
        name: "before0".to_owned(),
        operational: OperationalState::Routable,
        ..Link::default()
    }])
}

/// What a refresh can change about the links, for comparing.
fn link_view(links: &Mutable<Vec<Link>>) -> Vec<(String, OperationalState, usize)> {
    links
        .get_cloned()
        .into_iter()
        .map(|l| (l.name, l.operational, l.addresses.len()))
        .collect()
}

// ── The tests ───────────────────────────────────────────────────────────────

/// networkd not running: no read starts it, the read's error is networkd not
/// running, a refresh keeps the links it had and marks them unanswered, and
/// the backend probe falls back to `NetworkManager` on that error the way it
/// does for a networkd that is not enabled (#1652). The shell reads the links
/// on its own every 5 s, so until #1652 a networkd the user stopped was
/// started again within 5 s.
///
/// The probe's `NetworkManager` is a connection that owns its name; the
/// probe asks only the bus about it. The positive control is the same
/// `ListLinks` sent plain ([`plain_list_links`]): the broker counts its
/// start.
///
/// **Falsification:** drop `no_auto_start()` from `ListLinks` in
/// `read_networkd_links` and the first read starts networkd.
#[tokio::test(flavor = "multi_thread")]
async fn n1_networkd_not_running_is_not_started_and_falls_back() {
    const TEST: &str = "n1_networkd_not_running_is_not_started_and_falls_back";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };

    let read = read_networkd_links().await;
    assert_eq!(
        activations(),
        0,
        "reading the links started networkd ({read:?})"
    );
    assert!(
        matches!(&read, Err(e) if networkd_not_running(e)),
        "the bus did not answer that nothing owns networkd's name: {read:?}"
    );

    let links = published_before();
    let primary = Mutable::new(None);
    let source = Mutable::new(LinkSource::Networkd);
    let before = link_view(&links);
    let refreshed = refresh(&links, &primary, &source).await;
    assert_eq!(activations(), 0, "a refresh started networkd");
    assert!(
        matches!(&refreshed, Err(e) if networkd_not_running(e)),
        "{refreshed:?}"
    );
    assert_eq!(
        link_view(&links),
        before,
        "a refused refresh changed the links"
    );
    assert_eq!(
        source.get(),
        LinkSource::Unknown,
        "a refused refresh left the links marked as answered"
    );

    let nm = zbus::connection::Builder::address(address.as_str())
        .expect("the broker's address")
        .build()
        .await
        .expect("the scripted NetworkManager connects");
    nm.request_name("org.freedesktop.NetworkManager")
        .await
        .expect("own org.freedesktop.NetworkManager");
    let backend = tokio::time::timeout(BUDGET, probe_link_backend())
        .await
        .expect("the probe answered");
    assert_eq!(activations(), 0, "the backend probe started networkd");
    assert_eq!(
        backend,
        LinkBackend::NetworkManager,
        "networkd not running did not fall back to NetworkManager"
    );

    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// networkd exiting in the middle of a read, after it answered `ListLinks`
/// or the last link's `Describe`: the read's next call goes to networkd's
/// name with no owner, starts nothing, and fails the whole read, so a refresh
/// keeps the links it had (#1652). Read as a failed state read, as any other
/// error there is, the bus's answer would publish the last link `Missing`,
/// which is not what networkd had.
///
/// The first round is the scripted networkd staying up, so the reads are
/// known to publish its two links when nothing goes wrong. The positive
/// control is a plain `ListLinks` ([`plain_list_links`]).
///
/// **Falsification:** drop `no_auto_start()` from `Describe` and the round
/// that leaves on `ListLinks` starts networkd; drop it from the
/// `OperationalState` read and the round that leaves on the last `Describe`
/// does; drop the state read's no-owner arm and that round publishes the
/// last link `Missing`. `Describe`'s own no-owner arm does not show here
/// (measured): a `Describe` the bus refuses is followed by that link's state
/// read, which the bus refuses too, and the read fails either way. The arm
/// saves that call and the "treating link as address-less" `warn!` the
/// refused `Describe` would log.
#[tokio::test(flavor = "multi_thread")]
async fn n2_networkd_leaving_mid_read_starts_nothing_and_keeps_the_links() {
    const TEST: &str = "n2_networkd_leaving_mid_read_starts_nothing_and_keeps_the_links";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };

    // networkd up throughout: the reads publish its links.
    let (up, _) = fake_networkd(&address, None).await;
    let links = published_before();
    let primary = Mutable::new(None);
    let source = Mutable::new(LinkSource::Unknown);
    refresh(&links, &primary, &source)
        .await
        .expect("a refresh of a running networkd");
    assert_eq!(
        link_view(&links),
        [
            ("eth0".to_owned(), OperationalState::Routable, 1),
            ("wlan0".to_owned(), OperationalState::Routable, 1),
        ],
        "a running networkd's links"
    );
    assert_eq!(source.get(), LinkSource::Networkd);
    up.release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");

    // On `ListLinks`, `Describe` meets no owner; on the second (last)
    // `Describe`, the state read of the last link does.
    for leave_on in [("ListLinks", 1), ("Describe", 2)] {
        let (_networkd, calls) = fake_networkd(&address, Some(leave_on)).await;
        let links = published_before();
        let primary = Mutable::new(None);
        let source = Mutable::new(LinkSource::Networkd);
        let before = link_view(&links);
        let refreshed = refresh(&links, &primary, &source).await;
        let seen = calls.lock().expect("calls").clone();
        assert_eq!(
            activations(),
            0,
            "networkd left on {leave_on:?} and the read started it; it saw {seen:?}"
        );
        assert!(
            matches!(&refreshed, Err(e) if networkd_not_running(e)),
            "networkd left on {leave_on:?}: {refreshed:?}"
        );
        assert_eq!(
            link_view(&links),
            before,
            "networkd left on {leave_on:?} and the read changed the links"
        );
        assert_eq!(source.get(), LinkSource::Unknown, "left on {leave_on:?}");
    }

    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

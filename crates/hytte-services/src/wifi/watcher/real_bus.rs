//! The production `run_wifi_watcher`, through the process-global system
//! connection, against a real `dbus-daemon` and a scripted `net.connman.iwd`
//! (#1647 review: W1 and W2, and W3 for the network read a re-read can add;
//! #1654: W5 for a disconnect, W6 for an iwd or station gone inside a hole;
//! #1656: W7 for the adapter powered off and on again; #1659: W8 for the
//! commands' paths and a second station; #1652: W9 for the pump handlers'
//! station and network reads; #1680: W10 for the watcher's first discovery
//! with iwd stopped, and W9's station re-read log levels).
//!
//! Each test re-execs this test binary with `DBUS_SYSTEM_BUS_ADDRESS` set to
//! a fresh broker, for the reason and in the shape `bluetooth::devices`'
//! `real_bus` module gives (the harness is duplicated per module, the house
//! pattern for broker tests in this crate). Nothing here reaches the host's
//! buses.
//!
//! Run with:
//!
//! ```sh
//! cargo test -p hytte-services --features system-tests --lib wifi::watcher::real_bus
//! ```

use super::{Adapter, IwdPaths, Station, StationState, WifiNetwork, run_wifi_watcher};
use futures_signals::signal::{Mutable, SignalExt};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use zbus::{OwnedObjectPath, OwnedVariant};

/// Set on a child to the test it is to run.
const CHILD_ENV: &str = "HYTTE_IWD_REAL_BUS_CHILD";

/// Printed by a child that got to the end of its test.
const CHILD_OK: &str = "HYTTE_IWD_REAL_BUS_OK";

/// Upper bound on any one wait: a liveness guard, not a latency assertion.
const BUDGET: Duration = Duration::from_secs(30);

/// Upper bound on a whole child process.
const CHILD_BUDGET: Duration = Duration::from_mins(2);

type Props = HashMap<String, OwnedVariant>;
type Ifaces = HashMap<String, Props>;

fn v<T: Into<zbus::Variant<'static>>>(x: T) -> OwnedVariant {
    x.into().try_to_owned().expect("an owned value")
}

fn clone_props(props: &Props) -> Props {
    props
        .iter()
        .map(|(k, x)| (k.clone(), x.try_clone().expect("a cloneable value")))
        .collect()
}

fn path(p: &str) -> OwnedVariant {
    v(zbus::ObjectPath::try_from(p.to_owned()).expect("an object path"))
}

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

/// Set on a child to the file its broker's `net.connman.iwd` activation
/// appends a line to ([`activations`]).
const ACTIVATIONS_ENV: &str = "HYTTE_IWD_REAL_BUS_ACTIVATIONS";

/// The file a broker's `net.connman.iwd` activation appends to, in its
/// tempdir.
fn activations_file(tmp: &TempDir) -> std::path::PathBuf {
    tmp.path().join("activations")
}

/// In a child: how many times its broker has started `net.connman.iwd` so
/// far. Zero on a broker that cannot ([`run_in_activating_child`]).
fn activations() -> usize {
    let file = std::env::var(ACTIVATIONS_ENV).expect("the activation file's path");
    std::fs::read_to_string(file).map_or(0, |s| s.lines().count())
}

/// A fresh `dbus-daemon`, refusing match rules past `match_limit` per
/// connection when given. With `activatable`, `net.connman.iwd` gets an
/// activation file whose `Exec` appends a line to [`activations_file`] and
/// exits 1, `bluetooth::devices`' `real_bus` shape (#1651): a start the bus
/// counts, and one that fails, so the name stays unowned. The broker answers
/// the call that caused it once that process has exited, so the line is
/// written by the time the call's answer is in.
async fn broker(match_limit: Option<u32>, activatable: bool) -> Broker {
    let tmp = TempDir::new().expect("a tempdir for dbus-daemon");
    let address = format!("unix:path={}", tmp.path().join("bus").display());
    let limit = match_limit.map_or_else(String::new, |n| {
        format!(r#"<limit name="max_match_rules_per_connection">{n}</limit>"#)
    });
    let servicedir = if activatable {
        let services = tmp.path().join("services");
        std::fs::create_dir(&services).expect("create the service directory");
        std::fs::write(
            services.join("net.connman.iwd.service"),
            format!(
                "[D-BUS Service]\nName=net.connman.iwd\nExec=/bin/sh -c \"echo activated >> {}; exit 1\"\n",
                activations_file(&tmp).display()
            ),
        )
        .expect("write the net.connman.iwd activation file");
        format!("<servicedir>{}</servicedir>", services.display())
    } else {
        String::new()
    };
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
  {servicedir}
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
        ),
    )
    .expect("write the dbus-daemon config");
    let mut child = Command::new("dbus-daemon")
        .arg("--config-file")
        .arg(&config)
        .arg("--print-address=1")
        .arg("--nofork")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
async fn run_in_child(test: &str, match_limit: Option<u32>) {
    run_in(test, broker(match_limit, false).await).await;
}

/// [`run_in_child`], on a broker that can start `net.connman.iwd` and counts
/// each start ([`activations`]).
async fn run_in_activating_child(test: &str) {
    run_in(test, broker(None, true).await).await;
}

/// The positive control of the activation counts: iwd's `GetManagedObjects`,
/// sent **plain**. To `net.connman.iwd` with no owner on an activating broker
/// ([`run_in_activating_child`]) it is counted as a start, so a zero beside it
/// is a zero. Every production call to iwd is sent `no_auto_start()`, the
/// watcher's first snapshot included since #1680, so this one is built here.
async fn plain_managed_objects() -> Result<HashMap<OwnedObjectPath, Ifaces>, hytte_bus::BusError> {
    hytte_bus::call(hytte_bus::BusKind::System, "net.connman.iwd")
        .at_path("/")
        .iface("org.freedesktop.DBus.ObjectManager")
        .method("GetManagedObjects")
        .args(())
        .send()
        .await
}

/// Every method call the broker routes from now on, as `"<destination>
/// <member>"`, with the call's argument appended when it is one string
/// (`NameHasOwner`'s name): a `BecomeMonitor` connection (#1680). A monitor
/// sees a call to a name nobody owns as well, which no scripted daemon can:
/// the bus answers that one itself.
async fn monitor(address: &str) -> Arc<Mutex<Vec<String>>> {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the monitor connects");
    let mut stream = zbus::MessageStream::from(&conn);
    zbus::fdo::MonitoringProxy::new(&conn)
        .await
        .expect("MonitoringProxy")
        .become_monitor(&[], 0)
        .await
        .expect("BecomeMonitor: the broker's config allows it");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let task_seen = seen.clone();
    tokio::spawn(async move {
        // The stream ends with its connection.
        let _conn = conn;
        while let Some(Ok(msg)) = stream.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let hdr = msg.header();
            let destination = hdr.destination().map(ToString::to_string);
            let member = hdr.member().map(ToString::to_string);
            let mut call = format!(
                "{} {}",
                destination.unwrap_or_default(),
                member.unwrap_or_default()
            );
            if let Ok(arg) = msg.body().deserialize::<String>() {
                call = format!("{call} {arg}");
            }
            task_seen.lock().expect("seen").push(call);
        }
    });
    seen
}

/// Wait until [`monitor`]'s `seen` has recorded `call`.
async fn wait_seen(seen: &Mutex<Vec<String>>, call: &str) {
    let recorded = |seen: &Mutex<Vec<String>>| seen.lock().expect("seen").iter().any(|c| c == call);
    let waited = tokio::time::timeout(BUDGET, async {
        // Polled: the monitor has no notifier, and a call is a message away.
        while !recorded(seen) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        waited.is_ok(),
        "the bus never routed {call:?}; it saw {:?}",
        seen.lock().expect("seen")
    );
}

async fn run_in(test: &str, bus: Broker) {
    let name = test_name(test);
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

// ── A scripted iwd ──────────────────────────────────────────────────────────

const ADAPTER: &str = "/net/connman/iwd/0";
const STATION: &str = "/net/connman/iwd/0/4";
/// iwd's path for the `psk` network "home" on [`STATION`].
const HOME_NET: &str = "/net/connman/iwd/0/4/686f6d65_psk";

/// What the scripted iwd's station does around the watcher's reads. Each
/// change updates the station first and then emits its `PropertiesChanged`,
/// after the reply it follows and before the fake reads the next call.
#[derive(Default)]
struct Script {
    /// The station's properties when the snapshot is taken.
    station: Props,
    /// Changed right after the (first) snapshot is answered.
    after_snapshot: Props,
    /// Changed right after the first station `GetAll` is answered.
    after_first_read: Props,
    /// Dropped from the station in that same change, and listed in its
    /// `PropertiesChanged` as invalidated: how iwd reports a property its
    /// getter no longer answers, `ConnectedNetwork` after a disconnect.
    invalidated_after_first_read: &'static [&'static str],
    /// The station's networks, as `(path, name)`.
    networks: Vec<(&'static str, &'static str)>,
    /// A `GetOrderedNetworks` the fake holds.
    hold: Option<Hold>,
    /// The call, as `(member, path)`, on which the fake drops off the bus
    /// without answering: iwd exiting with that call in flight, which the
    /// bus answers `NoReply` (#1688).
    leave_on: Option<(&'static str, &'static str)>,
    /// When given, every `RegisterAgent`'s sender is recorded here, and one
    /// from a unique name already recorded is answered
    /// `net.connman.iwd.AlreadyExists`, iwd's rule (`agent_register`, iwd
    /// 3.12 `src/agent.c`) (#1710). Without it every `RegisterAgent` is taken.
    agents: Option<Arc<Mutex<Vec<String>>>>,
}

/// The `nth` `GetOrderedNetworks` (from 1): the fake sends on `held`, then
/// answers once `release` fires, so the test can read what the watcher
/// published while that read is out.
struct Hold {
    nth: usize,
    held: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

/// The adapter's `net.connman.iwd.Adapter` properties.
fn adapter_props(powered: bool) -> Props {
    HashMap::from([
        ("Powered".to_owned(), v(powered)),
        ("Name".to_owned(), v("phy0")),
    ])
}

/// iwd's `GetManagedObjects` answer: the adapter, and the station with
/// `station`'s properties.
fn managed_objects(station: &Props) -> HashMap<OwnedObjectPath, Ifaces> {
    HashMap::from([
        (
            OwnedObjectPath::try_from(ADAPTER).expect("a path"),
            HashMap::from([("net.connman.iwd.Adapter".to_owned(), adapter_props(true))]),
        ),
        (
            OwnedObjectPath::try_from(STATION).expect("a path"),
            HashMap::from([
                (
                    "net.connman.iwd.Device".to_owned(),
                    HashMap::from([("Name".to_owned(), v("wlan0"))]),
                ),
                ("net.connman.iwd.Station".to_owned(), clone_props(station)),
            ]),
        ),
    ])
}

/// A change iwd makes to its station: the station first, then the signal.
async fn change_station(
    conn: &zbus::Connection,
    station: &Mutex<Props>,
    changed: Props,
    invalidated: &[&str],
) {
    if changed.is_empty() && invalidated.is_empty() {
        return;
    }
    {
        let mut station = station.lock().expect("station");
        for (k, x) in &changed {
            station.insert(k.clone(), x.try_clone().expect("a cloneable value"));
        }
        for k in invalidated {
            station.remove(*k);
        }
    }
    conn.emit_signal(
        None::<zbus::names::BusName<'_>>,
        STATION,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &("net.connman.iwd.Station", changed, invalidated),
    )
    .await
    .expect("emit PropertiesChanged");
}

/// Start the scripted iwd. Returns its connection (dropping it is iwd
/// leaving) and the calls it answered, as `"<member> <path>"`.
async fn fake_iwd(address: &str, script: Script) -> (zbus::Connection, Arc<Mutex<Vec<String>>>) {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the scripted iwd connects");
    let mut stream = zbus::MessageStream::from(&conn);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (task_conn, task_calls) = (conn.clone(), calls.clone());
    tokio::spawn(async move {
        let Script {
            station,
            after_snapshot,
            after_first_read,
            invalidated_after_first_read,
            networks,
            mut hold,
            leave_on,
            agents,
        } = script;
        let station = Mutex::new(station);
        let mut after_snapshot = Some(after_snapshot);
        let mut after_first_read = Some(after_first_read);
        let mut network_reads = 0_usize;
        while let Some(Ok(msg)) = stream.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let hdr = msg.header();
            let at = hdr.path().map(ToString::to_string).unwrap_or_default();
            let member = hdr.member().map(ToString::to_string).unwrap_or_default();
            task_calls
                .lock()
                .expect("calls")
                .push(format!("{member} {at}"));
            if leave_on == Some((member.as_str(), at.as_str())) {
                let _ = task_conn.close().await;
                return;
            }
            match member.as_str() {
                "GetManagedObjects" => {
                    let reply = managed_objects(&station.lock().expect("station"));
                    let _ = task_conn.reply(&hdr, &reply).await;
                    if let Some(changed) = after_snapshot.take() {
                        change_station(&task_conn, &station, changed, &[]).await;
                    }
                }
                "GetAll" if at == STATION => {
                    let props = clone_props(&station.lock().expect("station"));
                    let _ = task_conn.reply(&hdr, &props).await;
                    if let Some(changed) = after_first_read.take() {
                        change_station(&task_conn, &station, changed, invalidated_after_first_read)
                            .await;
                    }
                }
                "GetAll" if at == ADAPTER => {
                    let _ = task_conn.reply(&hdr, &adapter_props(true)).await;
                }
                "GetAll" => {
                    let name = networks
                        .iter()
                        .find(|(p, _)| *p == at)
                        .map_or("", |(_, name)| *name);
                    let props: Props = HashMap::from([
                        ("Name".to_owned(), v(name.to_owned())),
                        ("Type".to_owned(), v("psk")),
                    ]);
                    let _ = task_conn.reply(&hdr, &props).await;
                }
                "GetOrderedNetworks" => {
                    network_reads += 1;
                    if hold.as_ref().is_some_and(|hold| hold.nth == network_reads)
                        && let Some(Hold { held, release, .. }) = hold.take()
                    {
                        let _ = held.send(());
                        let _ = release.await;
                    }
                    let ordered: Vec<(OwnedObjectPath, i16)> = networks
                        .iter()
                        .map(|(p, _)| (OwnedObjectPath::try_from(*p).expect("a path"), -5000))
                        .collect();
                    let _ = task_conn.reply(&hdr, &ordered).await;
                }
                "RegisterAgent" => answer_register(&task_conn, &hdr, agents.as_deref()).await,
                _ => {
                    let _ = task_conn
                        .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                        .await;
                }
            }
        }
    });
    conn.request_name("net.connman.iwd")
        .await
        .expect("own net.connman.iwd");
    (conn, calls)
}

/// The scripted iwd's answer to a `RegisterAgent`: taken, unless `agents`
/// is given and already holds the sender, which iwd answers
/// `net.connman.iwd.AlreadyExists` ([`Script::agents`]).
async fn answer_register(
    conn: &zbus::Connection,
    hdr: &zbus::message::Header<'_>,
    agents: Option<&Mutex<Vec<String>>>,
) {
    let held = agents.is_some_and(|agents| {
        let sender = hdr.sender().map(ToString::to_string).unwrap_or_default();
        let mut agents = agents.lock().expect("agents");
        let held = agents.contains(&sender);
        agents.push(sender);
        held
    });
    if held {
        let _ = conn
            .reply_error(hdr, "net.connman.iwd.AlreadyExists", &"Already exists")
            .await;
    } else {
        let _ = conn.reply(hdr, &()).await;
    }
}

fn station_props(state: &str) -> Props {
    HashMap::from([
        ("State".to_owned(), v(state.to_owned())),
        ("Scanning".to_owned(), v(false)),
    ])
}

fn state_change(state: &str) -> Props {
    HashMap::from([("State".to_owned(), v(state.to_owned()))])
}

/// The watcher's station, networks and adapter, the paths it hands the
/// commands, and the task running it.
struct Watcher {
    station: Mutable<Option<Station>>,
    networks: Mutable<Vec<WifiNetwork>>,
    adapter: Mutable<Option<Adapter>>,
    paths: IwdPaths,
    task: tokio::task::JoinHandle<()>,
}

fn spawn_watcher() -> Watcher {
    let station = Mutable::new(None);
    let networks = Mutable::new(Vec::new());
    let adapter = Mutable::new(None);
    let paths = IwdPaths::default();
    let task = tokio::spawn(run_wifi_watcher(
        station.clone(),
        networks.clone(),
        Mutable::new(None),
        adapter.clone(),
        paths.clone(),
    ));
    Watcher {
        station,
        networks,
        adapter,
        paths,
        task,
    }
}

/// Wait until the station satisfies `done`; the last station seen if it
/// never does.
async fn wait_station(
    station: &Mutable<Option<Station>>,
    done: impl Fn(&Station) -> bool,
) -> Result<(), Option<Station>> {
    let mut published = station.signal_cloned().to_stream();
    let mut last = None;
    tokio::time::timeout(BUDGET, async {
        while let Some(st) = published.next().await {
            if st.as_ref().is_some_and(&done) {
                return;
            }
            last = st;
        }
    })
    .await
    .map_err(|_| last)
}

/// Wait until the scripted iwd was called with every one of `members`.
async fn wait_calls(calls: &Mutex<Vec<String>>, members: &[&str]) -> Result<(), Vec<String>> {
    let seen = |calls: &Mutex<Vec<String>>| {
        let calls = calls.lock().expect("calls");
        members
            .iter()
            .all(|m| calls.iter().any(|c| c.starts_with(&format!("{m} "))))
    };
    tokio::time::timeout(BUDGET, async {
        // Polled: the fake has no notifier, and a call is a message away.
        while !seen(calls) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| calls.lock().expect("calls").clone())
}

// ── W1: a station change after the re-read ──────────────────────────────────

/// iwd's station moves on right after each read of it: the snapshot shows
/// `disconnected` and is followed by `connecting` (made before the
/// station's rule can be in place, so lost), and the first station `GetAll`
/// shows `connecting` and is followed by `connected`. The watcher must end
/// on `connected` (#1647 review W1): its re-read is sent once the station's
/// rule is in place, so the change after it is delivered. Before #1551's
/// follow-up nothing read the station after the snapshot, and the panel
/// stayed `disconnected`.
///
/// **Falsification:** read the station before subscribing to it, drop
/// `refresh_station` from the re-read, subscribe the station at the
/// adapter's path, or hand the pump a stream other than the station's, and
/// the panel never shows `connected`.
#[tokio::test(flavor = "multi_thread")]
async fn w1_a_station_change_after_the_re_read_reaches_the_panel() {
    const TEST: &str = "w1_a_station_change_after_the_re_read_reaches_the_panel";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let (_iwd, calls) = fake_iwd(
        &address,
        Script {
            station: station_props("disconnected"),
            after_snapshot: state_change("connecting"),
            after_first_read: state_change("connected"),
            networks: Vec::new(),
            ..Script::default()
        },
    )
    .await;
    let watcher = spawn_watcher();

    let reached = wait_station(&watcher.station, |st| st.state == StationState::Connected).await;
    if let Err(last) = reached {
        panic!(
            "the panel stayed at {:?}; iwd is connected. Calls: {:?}",
            last.map(|st| st.state),
            calls.lock().expect("calls")
        );
    }
    watcher.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W2: a refused station rule ──────────────────────────────────────────────

/// A system bus that refuses the station's `AddMatch` (here dbus-daemon's
/// per-connection limit at 4: the watcher's three discovery rules and the
/// connection's own fit, the station's does not) costs the station's live
/// updates only. The network list is still read and the agent still
/// registered, so iwd can ask for a passphrase (#1647 review W2). Until the
/// review the station's rule was waited for before both, so the watcher sat
/// with neither, and iwd answered `NoAgent` for every network that needs a
/// passphrase.
///
/// The premise is checked too: with the station's rule refused, the station
/// is never read again, since that read waits for the rule. If it is read,
/// the limit no longer refuses the station's rule and the test says so.
///
/// **Falsification:** wait for the station's rule before the pump (the
/// #1647 head) and neither call is made.
#[tokio::test(flavor = "multi_thread")]
async fn w2_a_refused_station_rule_costs_only_the_stations_updates() {
    const TEST: &str = "w2_a_refused_station_rule_costs_only_the_stations_updates";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(4)).await;
    };
    let (_iwd, calls) = fake_iwd(
        &address,
        Script {
            station: station_props("disconnected"),
            after_snapshot: Props::new(),
            after_first_read: Props::new(),
            networks: Vec::new(),
            ..Script::default()
        },
    )
    .await;
    let watcher = spawn_watcher();

    let made = wait_calls(&calls, &["GetOrderedNetworks", "RegisterAgent"]).await;
    assert!(
        made.is_ok(),
        "the networks were not read or the agent not registered. Calls: {made:?}"
    );
    // A bounded negative, for the premise: a station re-read would follow
    // its rule within a round trip or two.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let calls = calls.lock().expect("calls").clone();
    assert!(
        !calls.contains(&format!("GetAll {STATION}")),
        "the station was read again, so its rule was installed: this limit no longer \
         refuses it. Calls: {calls:?}"
    );
    watcher.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W3: the networks follow a re-read that found a change ───────────────────

/// The station joins another network between the snapshot and the
/// station's rule (a change that is lost). Its re-read finds the new
/// network, and since the station changed, the network list is read again,
/// so the panel names the network the station is on now
/// (`reread_station`).
///
/// While that network read is out the panel names no network at all: the
/// re-read keeps the SSID only on the same network (#1654). It used to keep
/// "home" for `WORK` until the read landed.
///
/// **Falsification:** skip the network read after a re-read that found a
/// change and the fake never holds a second read; skip the re-read and the
/// panel shows the old network too; keep the SSID across the re-read's
/// network change (`refresh_station`'s pre-#1654 field update) and the held
/// read sees "home".
#[tokio::test(flavor = "multi_thread")]
async fn w3_a_re_read_that_finds_a_change_reads_the_networks() {
    const TEST: &str = "w3_a_re_read_that_finds_a_change_reads_the_networks";
    const HOME: &str = "/net/connman/iwd/0/4/686f6d65_psk";
    const WORK: &str = "/net/connman/iwd/0/4/776f726b_psk";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let mut station = station_props("connected");
    station.insert("ConnectedNetwork".to_owned(), path(HOME));
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (_iwd, calls) = fake_iwd(
        &address,
        Script {
            station,
            after_snapshot: HashMap::from([("ConnectedNetwork".to_owned(), path(WORK))]),
            networks: vec![(HOME, "home"), (WORK, "work")],
            // The first read follows the snapshot; the second, the re-read.
            hold: Some(Hold {
                nth: 2,
                held: held_tx,
                release: release_rx,
            }),
            ..Script::default()
        },
    )
    .await;
    let watcher = spawn_watcher();

    tokio::time::timeout(BUDGET, held_rx)
        .await
        .expect("the re-read found the change and read the networks")
        .expect("the fake held that read");
    let st = watcher.station.get_cloned();
    let _ = release_tx.send(());
    assert_eq!(
        st.as_ref().map(|st| (
            st.connected_network.as_deref(),
            st.connected_ssid.as_deref()
        )),
        Some((Some(WORK), None)),
        "the re-read published {st:?} before its network read"
    );

    let reached = wait_station(&watcher.station, |st| {
        st.connected_network.as_deref() == Some(WORK)
            && st.connected_ssid.as_deref() == Some("work")
    })
    .await;
    if let Err(last) = reached {
        panic!(
            "the panel stayed at {:?}; iwd is on \"work\". Calls: {:?}",
            last.map(|st| (st.connected_network, st.connected_ssid)),
            calls.lock().expect("calls")
        );
    }
    watcher.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W4: the SSID crosses the pass boundary ──────────────────────────────────

/// The network W4's station stays on.
const W4_HOME: &str = "/net/connman/iwd/0/4/686f6d65_psk";

/// More `InterfacesAdded` than hytte-bus's broadcast holds (64), so the
/// pump's receiver for them reports `Lagged`.
const W4_BURST: usize = 200;

/// Emit [`W4_BURST`] `InterfacesAdded` without reading a call in between, so
/// a pump waiting on this fake's reply cannot drain them.
async fn w4_burst(conn: &zbus::Connection) {
    let added = OwnedObjectPath::try_from("/net/connman/iwd/0/4/6e6577_psk").expect("a path");
    for _ in 0..W4_BURST {
        let ifaces: HashMap<String, Props> = HashMap::new();
        let _ = conn
            .emit_signal(
                None::<zbus::names::BusName<'_>>,
                "/",
                "org.freedesktop.DBus.ObjectManager",
                "InterfacesAdded",
                &(added.clone(), ifaces),
            )
            .await;
    }
}

/// W4's scripted iwd: connected on [`W4_HOME`] ("home") throughout. It
/// answers the first `RegisterAgent` with a burst ([`w4_burst`]), and it holds
/// the first `GetOrderedNetworks` after the second snapshot: it sends `held`,
/// then answers once `release` fires. `stream` is made before the fake owns
/// iwd's name, so no call can arrive before it.
async fn w4_fake(
    conn: zbus::Connection,
    mut stream: zbus::MessageStream,
    held: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
) {
    let mut station = station_props("connected");
    station.insert("ConnectedNetwork".to_owned(), path(W4_HOME));
    let mut snapshots = 0_u32;
    let mut burst_sent = false;
    let mut to_hold = Some((held, release));
    while let Some(Ok(msg)) = stream.next().await {
        if msg.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        let hdr = msg.header();
        let at = hdr.path().map(ToString::to_string).unwrap_or_default();
        let member = hdr.member().map(ToString::to_string).unwrap_or_default();
        match member.as_str() {
            "GetManagedObjects" => {
                snapshots += 1;
                let _ = conn.reply(&hdr, &managed_objects(&station)).await;
            }
            "GetAll" if at == STATION => {
                let _ = conn.reply(&hdr, &clone_props(&station)).await;
            }
            "GetAll" => {
                let props: Props = HashMap::from([
                    ("Name".to_owned(), v("home".to_owned())),
                    ("Type".to_owned(), v("psk")),
                ]);
                let _ = conn.reply(&hdr, &props).await;
            }
            "GetOrderedNetworks" => {
                if snapshots == 2
                    && let Some((held, release)) = to_hold.take()
                {
                    let _ = held.send(());
                    let _ = release.await;
                }
                let ordered: Vec<(OwnedObjectPath, i16)> =
                    vec![(OwnedObjectPath::try_from(W4_HOME).expect("a path"), -5000)];
                let _ = conn.reply(&hdr, &ordered).await;
            }
            "RegisterAgent" => {
                let _ = conn.reply(&hdr, &()).await;
                if !std::mem::replace(&mut burst_sent, true) {
                    w4_burst(&conn).await;
                }
            }
            _ => {
                let _ = conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                    .await;
            }
        }
    }
}

/// The station stays on "home" while a hole sends the watcher back to
/// discovery. The second pass's snapshot names the same network, so the
/// station that pass publishes keeps "home" while its own network read is
/// still out (#1551). The hole is a `Lagged` on the `InterfacesAdded`
/// receiver ([`w4_burst`]), sent while the pump waits on the fake's reply.
///
/// **Falsification:** clear the station anywhere between the pump's return
/// and `refresh_station_from_managed`, or publish the parsed station without
/// `with_kept_ssid`, and the held read sees no SSID.
#[tokio::test(flavor = "multi_thread")]
async fn w4_a_rediscovery_keeps_the_ssid_while_its_network_read_is_out() {
    const TEST: &str = "w4_a_rediscovery_keeps_the_ssid_while_its_network_read_is_out";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let conn = zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .expect("the scripted iwd connects");
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let stream = zbus::MessageStream::from(&conn);
    let fake = tokio::spawn(w4_fake(conn.clone(), stream, held_tx, release_rx));
    conn.request_name("net.connman.iwd")
        .await
        .expect("own net.connman.iwd");
    let watcher = spawn_watcher();

    tokio::time::timeout(BUDGET, held_rx)
        .await
        .expect("a second pass read the networks: the burst made a hole")
        .expect("the fake held that read");
    let st = watcher.station.get_cloned();
    let _ = release_tx.send(());
    assert_eq!(
        st.as_ref().and_then(|st| st.connected_ssid.as_deref()),
        Some("home"),
        "the second pass published {st:?} before its network read"
    );
    watcher.task.abort();
    fake.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W5: a disconnect clears the network ─────────────────────────────────────

/// iwd disconnects the station the way it does on a real disconnect: one
/// `PropertiesChanged` with `State` changed to `disconnected` and
/// `ConnectedNetwork` (and `ConnectedAccessPoint`) in its invalidated list,
/// since that getter answers nothing once the network is gone (iwd 3.12
/// `src/station.c:1988-1991`, ell `dbus-service.c:985-994`). The panel must
/// lose the network and its name (#1654). It used to keep both, and the old
/// network's row its "Connected" mark. The disconnect is sent right after the
/// station's re-read, so the station's rule is in place.
///
/// **Falsification:** read only the changed dict (drop the invalidated list
/// in `handle_station_props_event` or in `apply_station_props_delta`) and
/// the station keeps `HOME_NET` and "home".
#[tokio::test(flavor = "multi_thread")]
async fn w5_a_disconnect_clears_the_network_and_its_name() {
    const TEST: &str = "w5_a_disconnect_clears_the_network_and_its_name";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let mut station = station_props("connected");
    station.insert("ConnectedNetwork".to_owned(), path(HOME_NET));
    let (_iwd, calls) = fake_iwd(
        &address,
        Script {
            station,
            after_first_read: state_change("disconnected"),
            invalidated_after_first_read: &["ConnectedNetwork", "ConnectedAccessPoint"],
            networks: vec![(HOME_NET, "home")],
            ..Script::default()
        },
    )
    .await;
    let watcher = spawn_watcher();

    let reached = wait_station(&watcher.station, |st| {
        st.state == StationState::Disconnected
            && st.connected_network.is_none()
            && st.connected_ssid.is_none()
    })
    .await;
    if let Err(last) = reached {
        panic!(
            "the panel stayed at {:?}; iwd is disconnected. Calls: {:?}",
            last.map(|st| (st.state, st.connected_network, st.connected_ssid)),
            calls.lock().expect("calls")
        );
    }
    watcher.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W6: iwd or its station gone inside a hole ───────────────────────────────

/// What W6's iwd does inside the hole that ends the watcher's first pass.
/// Each goes on while the fake holds that pass's network read, so no pump
/// is reading yet, and ends in more signals than hytte-bus's broadcast holds
/// (64), so the pump's first read of that receiver is a `Lagged` and it
/// never reads what went before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum W6Hole {
    /// iwd releases its name, then [`W4_BURST`] `NameOwnerChanged` for
    /// another name overrun the owner receiver.
    IwdLeaves,
    /// iwd removes its station, then [`W4_BURST`] `InterfacesRemoved` for a
    /// network overrun that receiver. iwd keeps its name.
    StationRemoved,
    /// Nothing goes: [`w4_burst`] overruns the `InterfacesAdded` receiver,
    /// and the next pass's snapshot fails.
    SnapshotFails,
}

/// [`W4_BURST`] `NameOwnerChanged` for a name of its own, from a connection
/// with no message stream, so nothing the bus sends it back can fill a queue
/// (zbus drops what no stream reads).
async fn w6_owner_flood(flood: &zbus::Connection) {
    const NAME: &str = "org.example.Flood";
    const BUS: Option<&str> = Some("org.freedesktop.DBus");
    for _ in 0..W4_BURST / 2 {
        flood
            .call_method(
                BUS,
                "/org/freedesktop/DBus",
                BUS,
                "RequestName",
                &(NAME, 0_u32),
            )
            .await
            .expect("RequestName");
        flood
            .call_method(BUS, "/org/freedesktop/DBus", BUS, "ReleaseName", &(NAME,))
            .await
            .expect("ReleaseName");
    }
}

/// The station's removal, then [`W4_BURST`] removals of a network.
async fn w6_remove_station(conn: &zbus::Connection) {
    let removed = |p: &str, iface: &str| {
        (
            OwnedObjectPath::try_from(p.to_owned()).expect("a path"),
            vec![iface.to_owned()],
        )
    };
    let station = removed(STATION, "net.connman.iwd.Station");
    let network = removed("/net/connman/iwd/0/4/6e6577_psk", "net.connman.iwd.Network");
    for body in std::iter::once(&station).chain(std::iter::repeat_n(&network, W4_BURST)) {
        let _ = conn
            .emit_signal(
                None::<zbus::names::BusName<'_>>,
                "/",
                "org.freedesktop.DBus.ObjectManager",
                "InterfacesRemoved",
                body,
            )
            .await;
    }
}

/// A one-shot hold: the fake sends on the first, then waits for the second.
type W6Hold = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// W6's scripted iwd: connected on [`HOME_NET`] ("home"). At the first
/// `GetOrderedNetworks` (the first pass's network read, before its pump
/// starts) it sends `hole_made` and makes `hole`, then answers. With
/// [`W6Hole::SnapshotFails`] it answers the second snapshot with an error
/// and holds the third (`third_snapshot`).
struct W6Fake {
    conn: zbus::Connection,
    stream: zbus::MessageStream,
    flood: zbus::Connection,
    hole: W6Hole,
    hole_made: tokio::sync::oneshot::Sender<()>,
    third_snapshot: Option<W6Hold>,
}

async fn w6_fake(fake: W6Fake) {
    let W6Fake {
        conn,
        mut stream,
        flood,
        hole,
        hole_made,
        mut third_snapshot,
    } = fake;
    let mut station = station_props("connected");
    station.insert("ConnectedNetwork".to_owned(), path(HOME_NET));
    let mut station_gone = false;
    let mut snapshots = 0_u32;
    let mut hole_made = Some(hole_made);
    while let Some(Ok(msg)) = stream.next().await {
        if msg.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        let hdr = msg.header();
        let at = hdr.path().map(ToString::to_string).unwrap_or_default();
        let member = hdr.member().map(ToString::to_string).unwrap_or_default();
        match member.as_str() {
            "GetManagedObjects" => {
                snapshots += 1;
                if hole == W6Hole::SnapshotFails && snapshots == 2 {
                    let _ = conn
                        .reply_error(&hdr, "org.freedesktop.DBus.Error.Failed", &"scripted")
                        .await;
                    continue;
                }
                if snapshots == 3
                    && let Some((held, release)) = third_snapshot.take()
                {
                    let _ = held.send(());
                    let _ = release.await;
                }
                let mut managed = managed_objects(&station);
                if station_gone {
                    managed.retain(|p, _| p.as_str() != STATION);
                }
                let _ = conn.reply(&hdr, &managed).await;
            }
            "GetAll" if at == STATION && station_gone => {
                let _ = conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownObject", &"gone")
                    .await;
            }
            "GetAll" if at == STATION => {
                let _ = conn.reply(&hdr, &clone_props(&station)).await;
            }
            "GetAll" if at == ADAPTER => {
                let _ = conn.reply(&hdr, &adapter_props(true)).await;
            }
            "GetAll" => {
                let props: Props = HashMap::from([
                    ("Name".to_owned(), v("home".to_owned())),
                    ("Type".to_owned(), v("psk")),
                ]);
                let _ = conn.reply(&hdr, &props).await;
            }
            "GetOrderedNetworks" => {
                if let Some(hole_made) = hole_made.take() {
                    let _ = hole_made.send(());
                    match hole {
                        W6Hole::IwdLeaves => {
                            conn.release_name("net.connman.iwd")
                                .await
                                .expect("release iwd's name");
                            w6_owner_flood(&flood).await;
                        }
                        W6Hole::StationRemoved => {
                            station_gone = true;
                            w6_remove_station(&conn).await;
                        }
                        W6Hole::SnapshotFails => w4_burst(&conn).await,
                    }
                }
                let ordered: Vec<(OwnedObjectPath, i16)> =
                    vec![(OwnedObjectPath::try_from(HOME_NET).expect("a path"), -5000)];
                let _ = conn.reply(&hdr, &ordered).await;
            }
            "RegisterAgent" => {
                let _ = conn.reply(&hdr, &()).await;
            }
            _ => {
                let _ = conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                    .await;
            }
        }
    }
}

/// Start W6's iwd for `hole` and the watcher, and wait for the hole: the
/// station and adapter the first pass published are on the panel then.
async fn w6_start(
    address: &str,
    hole: W6Hole,
    third_snapshot: Option<W6Hold>,
) -> (Watcher, tokio::task::JoinHandle<()>) {
    let connect = || async {
        zbus::connection::Builder::address(address)
            .build()
            .await
            .expect("connect to the broker")
    };
    let conn = connect().await;
    let flood = connect().await;
    let (hole_tx, hole_rx) = tokio::sync::oneshot::channel::<()>();
    let stream = zbus::MessageStream::from(&conn);
    let fake = tokio::spawn(w6_fake(W6Fake {
        conn: conn.clone(),
        stream,
        flood,
        hole,
        hole_made: hole_tx,
        third_snapshot,
    }));
    conn.request_name("net.connman.iwd")
        .await
        .expect("own net.connman.iwd");
    let watcher = spawn_watcher();

    tokio::time::timeout(BUDGET, hole_rx)
        .await
        .expect("the first pass read the networks")
        .expect("the fake made the hole");
    assert!(
        watcher.station.lock_ref().is_some() && watcher.adapter.lock_ref().is_some(),
        "the first pass published its station and adapter before its network read"
    );
    (watcher, fake)
}

/// Wait until the watcher has cleared its station and adapter. Clear is
/// final in W6: nothing republishes them without iwd or its station. The
/// error is what the panel kept, already formatted (a small `Err`).
async fn w6_wait_cleared(watcher: &Watcher) -> Result<(), String> {
    tokio::time::timeout(BUDGET, async {
        // Polled, as `wait_calls` is: the end state is final here.
        while watcher.station.lock_ref().is_some() || watcher.adapter.lock_ref().is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "{:?}",
            (watcher.station.get_cloned(), watcher.adapter.get_cloned())
        )
    })
}

/// iwd leaves inside the hole that ends a pass, so no pump reads its
/// `NameOwnerChanged`. The next pass finds iwd's name without an owner and
/// must clear the station and adapter before it waits (#1654). It used to
/// wait with both on the panel until iwd came back.
///
/// **Falsification:** never run `wait_for_owner`'s `gone`, or hand
/// `wait_for_iwd` a closure that clears nothing, and the panel keeps both.
#[tokio::test(flavor = "multi_thread")]
async fn w6_an_iwd_that_leaves_inside_a_hole_is_cleared() {
    const TEST: &str = "w6_an_iwd_that_leaves_inside_a_hole_is_cleared";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let (watcher, fake) = w6_start(&address, W6Hole::IwdLeaves, None).await;
    if let Err(kept) = w6_wait_cleared(&watcher).await {
        panic!("iwd is gone and the panel kept {kept}");
    }
    watcher.task.abort();
    fake.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// iwd removes its station inside the hole that ends a pass, and keeps its
/// name and its adapter. The next pass's snapshot has the adapter and no
/// station: it must clear the station and its networks (#1654), and publish
/// the snapshot's adapter rather than clear it (#1656). Before #1654 it
/// retried with the station on the panel; from #1654 to #1656 it cleared the
/// adapter too, which is what took the power switch away with the radio off.
///
/// **Falsification:** do not clear the station's side on a snapshot with no
/// station and the panel keeps the station; clear the adapter there too (the
/// #1654 clear) and the adapter is gone.
#[tokio::test(flavor = "multi_thread")]
async fn w6_a_station_removed_inside_a_hole_clears_the_station_and_keeps_the_adapter() {
    const TEST: &str =
        "w6_a_station_removed_inside_a_hole_clears_the_station_and_keeps_the_adapter";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let (watcher, fake) = w6_start(&address, W6Hole::StationRemoved, None).await;
    let settled = wait_for(&watcher, |w| {
        w.station.lock_ref().is_none()
            && w.networks.lock_ref().is_empty()
            && w.adapter.lock_ref().as_ref().map(|a| a.path.as_str()) == Some(ADAPTER)
    })
    .await;
    if let Err(state) = settled {
        panic!("the station is gone and its adapter is not; the panel has {state}");
    }
    watcher.task.abort();
    fake.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// Wait until `done` holds for the watcher's published state; that state if
/// it never does.
async fn wait_for(watcher: &Watcher, done: impl Fn(&Watcher) -> bool) -> Result<(), String> {
    tokio::time::timeout(BUDGET, async {
        // Polled, as `wait_calls` is: each state waited for here is one the
        // test holds still until the next step.
        while !done(watcher) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "station {:?}, {} network(s), adapter {:?}",
            watcher.station.get_cloned(),
            watcher.networks.lock_ref().len(),
            watcher.adapter.get_cloned()
        )
    })
}

/// A pass whose snapshot fails learns nothing about iwd, so it keeps what
/// the last pass published, as a hole does, and the pass after it still
/// finds the station there, SSID and all (#1654: only a pass that finds no
/// owner or no station clears).
///
/// **Falsification:** clear on a failed snapshot too and the third snapshot
/// finds the panel empty.
#[tokio::test(flavor = "multi_thread")]
async fn w6_a_failed_snapshot_keeps_the_station() {
    const TEST: &str = "w6_a_failed_snapshot_keeps_the_station";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (watcher, fake) =
        w6_start(&address, W6Hole::SnapshotFails, Some((held_tx, release_rx))).await;

    tokio::time::timeout(BUDGET, held_rx)
        .await
        .expect("a third pass took a snapshot")
        .expect("the fake held it");
    let (st, adapter) = (watcher.station.get_cloned(), watcher.adapter.get_cloned());
    let _ = release_tx.send(());
    assert_eq!(
        st.as_ref().map(|st| (
            st.connected_network.as_deref(),
            st.connected_ssid.as_deref()
        )),
        Some((Some(HOME_NET), Some("home"))),
        "a failed snapshot dropped {st:?}"
    );
    assert!(adapter.is_some(), "a failed snapshot dropped the adapter");
    watcher.task.abort();
    fake.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W7: the adapter powered off and on again ────────────────────────────────

/// W7's iwd: the adapter's power, and whether its station exists. The fake
/// answers every call from it, and the steps below change it before they
/// emit, as iwd does.
#[derive(Clone, Copy)]
struct W7State {
    powered: bool,
    station: bool,
    /// A second adapter, powered off and with no netdev, at
    /// [`SPARE_ADAPTER`].
    spare: bool,
}

/// [`W7State::spare`]'s adapter. Its path sorts before [`ADAPTER`]'s, so a
/// snapshot with no station that took the lowest path would publish it. No
/// path iwd gives an adapter can do that (it numbers wiphys from 0); the
/// watcher reads any object carrying `net.connman.iwd.Adapter` as one.
const SPARE_ADAPTER: &str = "/net/connman/0";

/// W7's station: connected on [`HOME_NET`] ("home").
fn w7_station_props() -> Props {
    let mut station = station_props("connected");
    station.insert("ConnectedNetwork".to_owned(), path(HOME_NET));
    station
}

/// iwd's tree for `state`: the adapter always, at [`ADAPTER`]; the netdev's
/// `Device` always, at [`STATION`]; its `Station` only while it exists. That
/// is what iwd 3.12 keeps with the adapter powered off: the adapter's object
/// goes only with the wiphy (`src/wiphy.c:2478-2490`) and the `Device` only
/// with the netdev (`src/device.c:362-364`), while the netdev going down
/// removes the `Station` (`src/station.c:5941-5945`).
fn w7_tree(state: W7State) -> HashMap<OwnedObjectPath, Ifaces> {
    let mut netdev = HashMap::from([(
        "net.connman.iwd.Device".to_owned(),
        HashMap::from([
            ("Name".to_owned(), v("wlan0")),
            ("Powered".to_owned(), v(state.station)),
        ]),
    )]);
    if state.station {
        netdev.insert("net.connman.iwd.Station".to_owned(), w7_station_props());
    }
    let mut tree = HashMap::from([
        (
            OwnedObjectPath::try_from(ADAPTER).expect("a path"),
            HashMap::from([(
                "net.connman.iwd.Adapter".to_owned(),
                adapter_props(state.powered),
            )]),
        ),
        (OwnedObjectPath::try_from(STATION).expect("a path"), netdev),
    ]);
    if state.spare {
        tree.insert(
            OwnedObjectPath::try_from(SPARE_ADAPTER).expect("a path"),
            HashMap::from([("net.connman.iwd.Adapter".to_owned(), adapter_props(false))]),
        );
    }
    tree
}

/// Emit a `PropertiesChanged` for `iface` at `at`.
async fn w7_properties_changed(conn: &zbus::Connection, at: &str, iface: &str, changed: Props) {
    let none: &[&str] = &[];
    conn.emit_signal(
        None::<zbus::names::BusName<'_>>,
        at,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(iface, changed, none),
    )
    .await
    .expect("emit PropertiesChanged");
}

/// The netdev going down: the `Station` interface removed, then the
/// `Device`'s `Powered` false at the same path (`src/device.c:371-375`).
async fn w7_remove_station(conn: &zbus::Connection, state: &Mutex<W7State>) {
    state.lock().expect("state").station = false;
    let station = OwnedObjectPath::try_from(STATION).expect("a path");
    conn.emit_signal(
        None::<zbus::names::BusName<'_>>,
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "InterfacesRemoved",
        &(station, vec!["net.connman.iwd.Station".to_owned()]),
    )
    .await
    .expect("emit InterfacesRemoved");
    let device = HashMap::from([("Powered".to_owned(), v(false))]);
    w7_properties_changed(conn, STATION, "net.connman.iwd.Device", device).await;
}

/// The rfkill state changing: the adapter's `Powered` at the adapter's own
/// path (`wiphy_rfkill_cb`, `src/wiphy.c:2492-2520`).
async fn w7_set_powered(conn: &zbus::Connection, state: &Mutex<W7State>, on: bool) {
    state.lock().expect("state").powered = on;
    let adapter = HashMap::from([("Powered".to_owned(), v(on))]);
    w7_properties_changed(conn, ADAPTER, "net.connman.iwd.Adapter", adapter).await;
}

/// The netdev coming up: the `Device`'s `Powered` true, then the `Station`
/// added (`src/station.c:5936-5939`).
async fn w7_add_station(conn: &zbus::Connection, state: &Mutex<W7State>) {
    state.lock().expect("state").station = true;
    let device = HashMap::from([("Powered".to_owned(), v(true))]);
    w7_properties_changed(conn, STATION, "net.connman.iwd.Device", device).await;
    let station = OwnedObjectPath::try_from(STATION).expect("a path");
    let ifaces: HashMap<String, Props> =
        HashMap::from([("net.connman.iwd.Station".to_owned(), w7_station_props())]);
    conn.emit_signal(
        None::<zbus::names::BusName<'_>>,
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "InterfacesAdded",
        &(station, ifaces),
    )
    .await
    .expect("emit InterfacesAdded");
}

/// W7's scripted iwd. It answers from `state`, and records each call as
/// `"<member> <path>"` **after** its reply is sent, so a test that sees a
/// read recorded knows a signal it emits now reaches the watcher after that
/// read's answer. A `Set` of the adapter's `Powered` to true powers the
/// radio on as iwd does: the adapter's `Powered`, then the station.
async fn w7_fake(
    conn: zbus::Connection,
    mut stream: zbus::MessageStream,
    state: Arc<Mutex<W7State>>,
    calls: Arc<Mutex<Vec<String>>>,
) {
    let unknown = "org.freedesktop.DBus.Error.UnknownObject";
    while let Some(Ok(msg)) = stream.next().await {
        if msg.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        let hdr = msg.header();
        let at = hdr.path().map(ToString::to_string).unwrap_or_default();
        let member = hdr.member().map(ToString::to_string).unwrap_or_default();
        let now = *state.lock().expect("state");
        let mut power_on = false;
        match member.as_str() {
            "GetManagedObjects" => {
                let _ = conn.reply(&hdr, &w7_tree(now)).await;
            }
            "GetAll" if at == ADAPTER => {
                let _ = conn.reply(&hdr, &adapter_props(now.powered)).await;
            }
            "GetAll" if at == SPARE_ADAPTER && now.spare => {
                let _ = conn.reply(&hdr, &adapter_props(false)).await;
            }
            "GetAll" | "GetOrderedNetworks" if at == STATION && !now.station => {
                let _ = conn.reply_error(&hdr, unknown, &"no station").await;
            }
            "GetAll" if at == STATION => {
                let _ = conn.reply(&hdr, &w7_station_props()).await;
            }
            "GetAll" => {
                let props: Props = HashMap::from([
                    ("Name".to_owned(), v("home".to_owned())),
                    ("Type".to_owned(), v("psk")),
                ]);
                let _ = conn.reply(&hdr, &props).await;
            }
            "GetOrderedNetworks" => {
                let ordered: Vec<(OwnedObjectPath, i16)> =
                    vec![(OwnedObjectPath::try_from(HOME_NET).expect("a path"), -5000)];
                let _ = conn.reply(&hdr, &ordered).await;
            }
            "RegisterAgent" => {
                let _ = conn.reply(&hdr, &()).await;
            }
            "Set" if at == ADAPTER => {
                let (iface, name, value) = msg
                    .body()
                    .deserialize::<(String, String, OwnedVariant)>()
                    .expect("Set's (s, s, v)");
                assert_eq!(
                    (iface.as_str(), name.as_str()),
                    ("net.connman.iwd.Adapter", "Powered")
                );
                power_on = bool::try_from(value).expect("a bool");
                let _ = conn.reply(&hdr, &()).await;
            }
            _ => {
                let _ = conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                    .await;
            }
        }
        calls.lock().expect("calls").push(format!("{member} {at}"));
        if power_on {
            w7_set_powered(&conn, &state, true).await;
            w7_add_station(&conn, &state).await;
        }
    }
}

/// W7's scripted iwd, running: its connection (dropping it is iwd leaving),
/// its state, the calls it answered, and its task.
struct W7Fake {
    conn: zbus::Connection,
    state: Arc<Mutex<W7State>>,
    calls: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

/// Start W7's iwd in `state`, then the watcher.
async fn w7_start(address: &str, state: W7State) -> (W7Fake, Watcher) {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the scripted iwd connects");
    let state = Arc::new(Mutex::new(state));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let stream = zbus::MessageStream::from(&conn);
    let task = tokio::spawn(w7_fake(conn.clone(), stream, state.clone(), calls.clone()));
    conn.request_name("net.connman.iwd")
        .await
        .expect("own net.connman.iwd");
    let fake = W7Fake {
        conn,
        state,
        calls,
        task,
    };
    (fake, spawn_watcher())
}

/// How many times the scripted iwd was called with `member` at `at`.
fn w7_count(calls: &Mutex<Vec<String>>, member: &str, at: &str) -> usize {
    let call = format!("{member} {at}");
    calls
        .lock()
        .expect("calls")
        .iter()
        .filter(|c| **c == call)
        .count()
}

/// The adapter is published at its own path with `powered`.
fn adapter_is(watcher: &Watcher, powered: bool) -> bool {
    watcher
        .adapter
        .lock_ref()
        .as_ref()
        .map(|a| (a.path.as_str(), a.powered))
        == Some((ADAPTER, powered))
}

/// Wait for one W7 step's state, or fail naming the step.
async fn w7_step(watcher: &Watcher, fake: &W7Fake, step: &str, done: impl Fn(&Watcher) -> bool) {
    if let Err(state) = wait_for(watcher, done).await {
        panic!(
            "{step}: the panel has {state}. Calls: {:?}",
            fake.calls.lock().expect("calls")
        );
    }
}

/// Every value the watcher's adapter took, in order ([`w7_watch_adapter`]).
type W7Seen = Arc<Mutex<Vec<Option<Adapter>>>>;

/// Record every value the watcher's adapter takes, as the panel's signal
/// sees it, from now until the returned task is aborted: a `None` there is
/// the card reading "No adapter" and its power switch going insensitive,
/// however briefly. A wait on the end state cannot see that.
fn w7_watch_adapter(watcher: &Watcher) -> (W7Seen, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut values = watcher.adapter.signal_cloned().to_stream();
    let record = seen.clone();
    let task = tokio::spawn(async move {
        while let Some(value) = values.next().await {
            record.lock().expect("seen").push(value);
        }
    });
    (seen, task)
}

/// The radio switched off and on again, as iwd does it (#1656). Powering
/// off: the station's interface removed, then the adapter's `Powered` false
/// at the adapter's path. The panel must keep the adapter, show it off with
/// no station and no networks, and follow `Powered` back on; then iwd adds
/// the station again and the panel must show it. Until #1656 the station's
/// removal cleared the adapter, nothing read the adapter's path, and a pass
/// with no station published no adapter: the card read "No adapter" and the
/// power switch went insensitive.
///
/// The station's removal ends the pass (#1657 review), and `Powered` false
/// is emitted while the pump pauses, so the next snapshot carries it. The
/// radio coming back on is emitted once the panel shows it off, i.e. after
/// that snapshot, so only the adapter's subscription can carry it: a pass
/// with no station takes no other. The adapter is watched across all of it
/// ([`w7_watch_adapter`]) and must never leave the panel.
///
/// **Falsification:** clear the adapter on the station's removal and the
/// watch sees it gone (the end states all hold, a snapshot later); drop the
/// adapter's subscription, or ignore its delta, and the fourth step fails;
/// do not rediscover on the station's return and the last does.
#[tokio::test(flavor = "multi_thread")]
async fn w7_the_radio_switched_off_and_on_keeps_the_adapter() {
    const TEST: &str = "w7_the_radio_switched_off_and_on_keeps_the_adapter";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let on = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, on).await;

    w7_step(&watcher, &fake, "connected", |w| {
        w.station.lock_ref().is_some()
            && !w.networks.lock_ref().is_empty()
            && adapter_is(w, true)
            && w7_count(&fake.calls, "GetAll", STATION) > 0
            && w7_count(&fake.calls, "GetAll", ADAPTER) > 0
    })
    .await;
    let (seen, watch) = w7_watch_adapter(&watcher);

    w7_remove_station(&fake.conn, &fake.state).await;
    w7_step(&watcher, &fake, "the station removed", |w| {
        w.station.lock_ref().is_none() && w.networks.lock_ref().is_empty() && adapter_is(w, true)
    })
    .await;

    w7_set_powered(&fake.conn, &fake.state, false).await;
    w7_step(&watcher, &fake, "powered off", |w| {
        w.station.lock_ref().is_none() && w.networks.lock_ref().is_empty() && adapter_is(w, false)
    })
    .await;

    w7_set_powered(&fake.conn, &fake.state, true).await;
    w7_step(&watcher, &fake, "powered on", |w| {
        w.station.lock_ref().is_none() && adapter_is(w, true)
    })
    .await;

    w7_add_station(&fake.conn, &fake.state).await;
    w7_step(&watcher, &fake, "the station back", |w| {
        w.station.lock_ref().as_ref().map(|st| st.path.as_str()) == Some(STATION)
            && !w.networks.lock_ref().is_empty()
            && adapter_is(w, true)
    })
    .await;

    watch.abort();
    let seen = seen.lock().expect("seen");
    assert!(
        seen.iter()
            .all(|a| a.as_ref().is_some_and(|a| a.path == ADAPTER)),
        "the adapter left the panel on the way: {seen:?}"
    );
    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The shell starts with the radio already off: iwd's tree has the adapter,
/// powered off, and no station (#1656). The panel must show the adapter off,
/// so the card reads "Disabled" and the power switch is live, and the
/// watcher must not poll for the station: one snapshot, however long the
/// radio stays off. Then the power switch's own call, addressed through the
/// path the watcher hands the commands, must reach the adapter while no
/// station exists, and the station iwd brings up must reach the panel.
///
/// The switch's call is `set_powered`'s iwd arm without the registry
/// lookup: [`IwdPaths::adapter_path`], then `do_set_powered`.
///
/// **Falsification:** publish no adapter from a snapshot with no station
/// (the pre-#1656 discovery) and the first step fails; retry the snapshot on
/// a timer and the snapshot count does; set the commands' adapter path from
/// the station's (there is none) and the path assertion does.
#[tokio::test(flavor = "multi_thread")]
async fn w7_a_radio_off_at_start_is_published_and_switched_on() {
    const TEST: &str = "w7_a_radio_off_at_start_is_published_and_switched_on";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let off = W7State {
        powered: false,
        station: false,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, off).await;

    w7_step(&watcher, &fake, "off at start", |w| {
        w.station.lock_ref().is_none()
            && adapter_is(w, false)
            && w7_count(&fake.calls, "GetAll", ADAPTER) > 0
    })
    .await;

    // A bounded negative: longer than the pre-#1656 no-station retry.
    tokio::time::sleep(super::DISCOVERY_RETRY + Duration::from_secs(1)).await;
    assert_eq!(
        w7_count(&fake.calls, "GetManagedObjects", "/"),
        1,
        "the watcher polled a radio that is off. Calls: {:?}",
        fake.calls.lock().expect("calls")
    );
    assert!(
        adapter_is(&watcher, false),
        "the adapter moved: {:?}",
        watcher.adapter.get_cloned()
    );

    let adapter_path = watcher.paths.adapter_path().await;
    assert_eq!(
        adapter_path, ADAPTER,
        "the power switch has no adapter to address"
    );
    crate::wifi::do_set_powered(&adapter_path, true)
        .await
        .expect("the adapter takes Powered");

    w7_step(&watcher, &fake, "switched on", |w| {
        w.station.lock_ref().as_ref().map(|st| st.path.as_str()) == Some(STATION)
            && !w.networks.lock_ref().is_empty()
            && adapter_is(w, true)
    })
    .await;
    // Recorded before the fake powered on, so in by now.
    assert_eq!(w7_count(&fake.calls, "Set", ADAPTER), 1);

    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The radio off at start, on a bus that refuses the adapter's `AddMatch`
/// (W2's per-connection limit at 4: the watcher's three discovery rules and
/// the connection's own fit, the adapter's does not). With no rule there is
/// no re-read, so the adapter on the panel is the snapshot's own: a pass
/// that publishes it and then clears it would leave the panel at "No
/// adapter", where with the rule the re-read would put it back and hide that
/// (#1656).
///
/// The premise is checked too: the adapter is never read again. If it is,
/// the limit no longer refuses its rule and the test says so.
///
/// **Falsification:** clear the adapter with the station's side on a
/// snapshot with no station (the #1654 clear at the call site), or publish
/// no adapter from it, and the panel never shows the adapter.
#[tokio::test(flavor = "multi_thread")]
async fn w7_a_snapshot_with_no_station_publishes_its_adapter_itself() {
    const TEST: &str = "w7_a_snapshot_with_no_station_publishes_its_adapter_itself";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(4)).await;
    };
    let off = W7State {
        powered: false,
        station: false,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, off).await;

    w7_step(&watcher, &fake, "off at start", |w| {
        w.station.lock_ref().is_none()
            && adapter_is(w, false)
            && w7_count(&fake.calls, "GetManagedObjects", "/") > 0
    })
    .await;
    // A bounded negative, for the premise: a re-read would follow the rule
    // within a round trip or two.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        w7_count(&fake.calls, "GetAll", ADAPTER),
        0,
        "the adapter was read again, so its rule was installed: this limit no longer \
         refuses it"
    );
    assert!(
        adapter_is(&watcher, false),
        "the adapter went: {:?}",
        watcher.adapter.get_cloned()
    );

    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The adapter's re-read, sent to `net.connman.iwd` with no owner on a bus
/// that could start it, is refused by the bus and starts nothing, and the
/// adapter it was reading stays published (#1656; #1551, #1652). The watcher
/// sends that read on its own, after a rule lands or a signal does not
/// decode, and iwd may have exited in between. The positive control is a
/// plain call to the same name: the broker counts its start, so a zero above
/// is a zero.
///
/// **Falsification:** drop `no_auto_start()` from `refresh_adapter` and the
/// re-read starts iwd.
#[tokio::test(flavor = "multi_thread")]
async fn w7_the_adapter_reread_never_starts_iwd() {
    const TEST: &str = "w7_the_adapter_reread_never_starts_iwd";
    if in_child(TEST).is_none() {
        return run_in_activating_child(TEST).await;
    }
    let off = Adapter {
        path: ADAPTER.to_owned(),
        powered: false,
        name: "phy0".to_owned(),
    };
    let adapter = Mutable::new(Some(off.clone()));

    let before = activations();
    crate::wifi::client::refresh_adapter(ADAPTER, &adapter).await;
    assert_eq!(activations(), before, "the adapter's re-read started iwd");
    assert_eq!(
        adapter.get_cloned(),
        Some(off),
        "a refused re-read changed the adapter"
    );

    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        before + 1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The agent registration, sent to `net.connman.iwd` with no owner on a bus
/// that could start it, starts nothing, and the bus answers it with what
/// `is_no_owner` reads as iwd gone, which ends the registration (#1657
/// review). The pump polls the registration beside its events, so a retry
/// can go out while a handler awaits with iwd's `Lost` queued unread. The
/// positive control is the same plain call
/// `w7_the_adapter_reread_never_starts_iwd` uses.
///
/// **Falsification:** drop `no_auto_start()` from `register_iwd_agent` and
/// the registration starts iwd.
#[tokio::test(flavor = "multi_thread")]
async fn w7_the_registration_never_starts_iwd() {
    const TEST: &str = "w7_the_registration_never_starts_iwd";
    if in_child(TEST).is_none() {
        return run_in_activating_child(TEST).await;
    }
    let before = activations();
    let refused = crate::wifi::client::register_iwd_agent(crate::wifi::AGENT_PATH).await;
    assert_eq!(activations(), before, "the registration started iwd");
    assert!(
        matches!(&refused, Err(e) if e.is_no_owner()),
        "the bus did not answer that nobody owns iwd's name: {refused:?}"
    );

    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        before + 1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1652: the pump handlers' station and network reads ─────────────────────

/// What a pump handler had published before its read: a connected station
/// and its one network, named so that a list iwd answers (`home`) differs.
fn published_before() -> (Mutable<Option<Station>>, Mutable<Vec<WifiNetwork>>) {
    let station = Station {
        path: STATION.to_owned(),
        state: StationState::Connected,
        scanning: false,
        connected_network: Some(HOME_NET.to_owned()),
        connected_ssid: Some("before".to_owned()),
    };
    let network = WifiNetwork {
        path: HOME_NET.to_owned(),
        ssid: "before".to_owned(),
        security: "psk".to_owned(),
        known: false,
        connected: true,
        signal_dbm: -50,
        known_network_path: None,
        ap_count: 1,
        active_signal_dbm: Some(-50),
    };
    (Mutable::new(Some(station)), Mutable::new(vec![network]))
}

/// The station's state, network and SSID, and each network's path and SSID.
type Published = (
    Option<(StationState, Option<String>, Option<String>)>,
    Vec<(String, String)>,
);

/// The parts of [`published_before`] a read can change, for comparing.
fn published(
    station: &Mutable<Option<Station>>,
    networks: &Mutable<Vec<WifiNetwork>>,
) -> Published {
    (
        station
            .get_cloned()
            .map(|st| (st.state, st.connected_network, st.connected_ssid)),
        networks
            .get_cloned()
            .into_iter()
            .map(|n| (n.path, n.ssid))
            .collect(),
    )
}

/// The station re-read and the network read, sent to `net.connman.iwd` with
/// no owner on a bus that could start it, start nothing, and what the watcher
/// published stays as it was (#1652). The pump's handlers send both on their
/// own (after a station signal, an object added or removed, a rule landing),
/// and iwd may have exited with its `Lost` queued behind the handler. The
/// positive control is a plain call to the same name, as in
/// `w7_the_adapter_reread_never_starts_iwd`.
///
/// **Falsification:** drop `no_auto_start()` from `refresh_station`'s
/// `GetAll` or from `read_networks`' `GetOrderedNetworks` and that read
/// starts iwd; drop `read_networks`' no-owner arm for `GetOrderedNetworks`
/// and the refused read empties the list and the station's SSID.
#[tokio::test(flavor = "multi_thread")]
async fn w9_the_station_and_network_reads_never_start_iwd() {
    const TEST: &str = "w9_the_station_and_network_reads_never_start_iwd";
    if in_child(TEST).is_none() {
        return run_in_activating_child(TEST).await;
    }
    let (station, networks) = published_before();
    let before = published(&station, &networks);

    crate::wifi::client::refresh_station(STATION, &station).await;
    assert_eq!(activations(), 0, "the station re-read started iwd");
    assert_eq!(
        published(&station, &networks),
        before,
        "a refused station re-read changed what was published"
    );

    crate::wifi::client::refresh_networks(STATION, &station, &networks).await;
    assert_eq!(activations(), 0, "the network read started iwd");
    assert_eq!(
        published(&station, &networks),
        before,
        "a refused network read changed what was published"
    );

    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// iwd exiting in the middle of a network read: it answers
/// `GetOrderedNetworks` and gives its name up, so the read's per-network
/// `GetAll` goes to `net.connman.iwd` with no owner (#1652). That call starts
/// nothing, and the read publishes nothing: neither a list missing the rows
/// it could not read nor the station's SSID cleared with it. The scripted iwd
/// holds `GetOrderedNetworks` until it has released its name, so the order is
/// the test's. The positive control is a plain call to the same name.
///
/// **Falsification:** drop `no_auto_start()` from `read_networks`' per-network
/// `GetAll` and the read starts iwd; drop its no-owner arm and the read skips
/// the network and publishes an empty list.
#[tokio::test(flavor = "multi_thread")]
async fn w9_iwd_leaving_mid_network_read_starts_nothing_and_keeps_the_list() {
    const TEST: &str = "w9_iwd_leaving_mid_network_read_starts_nothing_and_keeps_the_list";
    let Some(address) = in_child(TEST) else {
        return run_in_activating_child(TEST).await;
    };
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    let (conn, calls) = fake_iwd(
        &address,
        Script {
            networks: vec![(HOME_NET, "home")],
            hold: Some(Hold {
                nth: 1,
                held: held_tx,
                release: release_rx,
            }),
            ..Script::default()
        },
    )
    .await;
    let (station, networks) = published_before();
    let before = published(&station, &networks);

    let read = {
        let (station, networks) = (station.clone(), networks.clone());
        tokio::spawn(async move {
            crate::wifi::client::refresh_networks(STATION, &station, &networks).await;
        })
    };
    tokio::time::timeout(BUDGET, held)
        .await
        .expect("iwd was asked for its networks")
        .expect("the scripted iwd is alive");
    // iwd exits with the answer still to send.
    conn.release_name("net.connman.iwd")
        .await
        .expect("release net.connman.iwd");
    let _ = release.send(());
    tokio::time::timeout(BUDGET, read)
        .await
        .expect("the network read ended")
        .expect("the network read did not panic");

    assert_eq!(
        activations(),
        0,
        "the network read started iwd after it left; iwd saw {:?}",
        calls.lock().expect("calls")
    );
    assert_eq!(
        published(&station, &networks),
        before,
        "a network read cut short by iwd leaving changed what was published"
    );

    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// A connection owning iwd's name that refuses every call with iwd's own
/// `net.connman.iwd.Failed`: an iwd that is there and fails the read.
async fn refusing_iwd(address: &str) -> zbus::Connection {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the refusing iwd connects");
    let mut stream = zbus::MessageStream::from(&conn);
    let task_conn = conn.clone();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let _ = task_conn
                .reply_error(&msg.header(), "net.connman.iwd.Failed", &"scripted")
                .await;
        }
    });
    conn.request_name("net.connman.iwd")
        .await
        .expect("own net.connman.iwd");
    conn
}

/// The station re-read that the bus refuses for want of an owner keeps the
/// station and says so at `debug!` only, while one that iwd itself refuses
/// still `warn!`s (#1680 item 4). That arm changes only the level, and the
/// #1679 review found nothing that covered it.
///
/// The `warn!` and `debug!` are `refresh_station`'s own, captured on the
/// thread that awaits it (`hytte_config::test_support::capture`).
///
/// **Falsification:** drop `refresh_station`'s no-owner arm (so the bus's
/// answer takes the other one) and the first read warns; log the other arm
/// at `debug!` and iwd's refusal does not warn.
#[tokio::test(flavor = "multi_thread")]
async fn w9_a_station_reread_with_no_iwd_logs_no_warning() {
    const TEST: &str = "w9_a_station_reread_with_no_iwd_logs_no_warning";
    const FAILED: &str = "wifi: refresh_station GetAll failed";
    let Some(address) = in_child(TEST) else {
        return run_in_activating_child(TEST).await;
    };
    let (station, networks) = published_before();
    let before = published(&station, &networks);

    let (captured, guard) = hytte_config::test_support::capture();
    crate::wifi::client::refresh_station(STATION, &station).await;
    drop(guard);
    assert!(
        captured.warnings().is_empty(),
        "a re-read with no iwd warned: {:?}",
        captured.warnings()
    );
    assert!(
        captured
            .messages_at(tracing::Level::DEBUG)
            .iter()
            .any(|m| m.contains("iwd left before the station re-read")),
        "the no-owner arm said nothing: {:?}",
        captured.events()
    );
    assert_eq!(published(&station, &networks), before);
    assert_eq!(activations(), 0, "the station re-read started iwd");

    let iwd = refusing_iwd(&address).await;
    let (captured, guard) = hytte_config::test_support::capture();
    crate::wifi::client::refresh_station(STATION, &station).await;
    drop(guard);
    assert_eq!(
        captured.warnings(),
        [FAILED],
        "iwd's own refusal must warn once"
    );
    assert_eq!(published(&station, &networks), before);

    iwd.release_name("net.connman.iwd")
        .await
        .expect("release net.connman.iwd");
    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1680: the watcher's first discovery ────────────────────────────────────

/// The shell starts with iwd stopped. The watcher's first discovery starts
/// nothing (#1680), the next pass waits for iwd to have an owner, and an iwd
/// that starts later is picked up: its station is published. Until #1680
/// that first snapshot was sent plain, so an iwd stopped before the shell
/// started came back with the shell.
///
/// iwd starts only once the monitor has seen the first snapshot go out and
/// the wait ask the bus whether iwd's name has an owner, so the station
/// comes from the wait, not from a first snapshot that happened to find iwd
/// already there. The positive control is the same snapshot sent plain.
///
/// **Falsification:** drop `no_auto_start()` from `get_managed_objects` and
/// the first discovery starts iwd (one activation, before the wait asks);
/// skip the wait on every pass (`open_discovery`'s first-pass test always
/// true) and the bus is never asked about iwd's owner.
#[tokio::test(flavor = "multi_thread")]
async fn w10_a_shell_started_with_iwd_stopped_starts_nothing_and_picks_it_up() {
    const TEST: &str = "w10_a_shell_started_with_iwd_stopped_starts_nothing_and_picks_it_up";
    let Some(address) = in_child(TEST) else {
        return run_in_activating_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let watcher = spawn_watcher();
    wait_seen(&seen, "net.connman.iwd GetManagedObjects").await;
    wait_seen(&seen, "org.freedesktop.DBus NameHasOwner net.connman.iwd").await;
    assert_eq!(activations(), 0, "the first discovery started iwd");
    assert!(
        watcher.station.get_cloned().is_none() && watcher.adapter.get_cloned().is_none(),
        "a discovery iwd did not answer published something"
    );

    let (iwd, calls) = fake_iwd(
        &address,
        Script {
            station: station_props("connected"),
            ..Script::default()
        },
    )
    .await;
    if let Err(last) =
        wait_station(&watcher.station, |st| st.state == StationState::Connected).await
    {
        panic!(
            "the iwd that started was not picked up: {last:?}; it saw {:?}",
            calls.lock().expect("calls")
        );
    }
    assert!(
        watcher.adapter.get_cloned().is_some(),
        "no adapter published"
    );
    assert_eq!(activations(), 0, "nothing was started on the way");

    watcher.task.abort();
    iwd.release_name("net.connman.iwd")
        .await
        .expect("release net.connman.iwd");
    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1657 review: a station flap, the agent across passes, LOW 1 and 3 ──────

/// iwd takes the station down and brings it straight back up (a netdev
/// flap). Its `InterfacesRemoved` and `InterfacesAdded` reach the pump on
/// two receivers fed by two subscription tasks, so the pump can see the add
/// first (`bluetooth::devices`' fold doc names the same mis-order). Here the
/// scripted iwd emits them in that order, with its station present
/// throughout, as the pump would see the flap reordered. The panel must end
/// with the station iwd has (#1657 review).
///
/// **Falsification:** keep the pass running without the station on its
/// removal (this PR's first head) and the panel waits for an add it has
/// already read.
#[tokio::test(flavor = "multi_thread")]
async fn w7_a_station_flap_seen_reordered_keeps_the_station() {
    const TEST: &str = "w7_a_station_flap_seen_reordered_keeps_the_station";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let on = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, on).await;
    w7_step(&watcher, &fake, "connected", |w| {
        w.station.lock_ref().is_some()
            && !w.networks.lock_ref().is_empty()
            && adapter_is(w, true)
            && w7_count(&fake.calls, "GetAll", STATION) > 0
            && w7_count(&fake.calls, "GetAll", ADAPTER) > 0
    })
    .await;

    // Let the pass's own re-reads (and the network read a changed station
    // adds) land, so the count below moves only for the add.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let snapshots = w7_count(&fake.calls, "GetManagedObjects", "/");
    // The add, seen first: the pump reads the networks for it.
    let reads = w7_count(&fake.calls, "GetOrderedNetworks", STATION);
    let station = OwnedObjectPath::try_from(STATION).expect("a path");
    let ifaces: HashMap<String, Props> =
        HashMap::from([("net.connman.iwd.Station".to_owned(), w7_station_props())]);
    fake.conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesAdded",
            &(station.clone(), ifaces),
        )
        .await
        .expect("emit InterfacesAdded");
    w7_step(&watcher, &fake, "the add read", |_| {
        w7_count(&fake.calls, "GetOrderedNetworks", STATION) > reads
    })
    .await;
    assert_eq!(
        w7_count(&fake.calls, "GetManagedObjects", "/"),
        snapshots,
        "the add was not read by the pass that has the station"
    );

    // The removal, seen second. iwd's station is up.
    fake.conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesRemoved",
            &(station, vec!["net.connman.iwd.Station".to_owned()]),
        )
        .await
        .expect("emit InterfacesRemoved");
    w7_step(&watcher, &fake, "the removal applied", |w| {
        w.station.lock_ref().is_none()
    })
    .await;

    w7_step(&watcher, &fake, "iwd has its station", |w| {
        w.station.lock_ref().as_ref().map(|st| st.path.as_str()) == Some(STATION)
            && !w.networks.lock_ref().is_empty()
    })
    .await;

    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// A radio off at start registers no agent while there is no station, and
/// the pass that finds the station registers it (#1657 review). Nothing in
/// the suite counted `RegisterAgent` across passes.
///
/// **Falsification:** register only on a pass that follows a pass with a
/// station and the second step never sees `RegisterAgent`.
#[tokio::test(flavor = "multi_thread")]
async fn w7_the_station_pass_registers_after_a_radio_off_start() {
    const TEST: &str = "w7_the_station_pass_registers_after_a_radio_off_start";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let off = W7State {
        powered: false,
        station: false,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, off).await;
    w7_step(&watcher, &fake, "off at start", |w| {
        adapter_is(w, false) && w7_count(&fake.calls, "GetAll", ADAPTER) > 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        w7_count(&fake.calls, "RegisterAgent", "/net/connman/iwd"),
        0,
        "registered with no station"
    );
    crate::wifi::do_set_powered(ADAPTER, true)
        .await
        .expect("the adapter takes Powered");
    w7_step(&watcher, &fake, "registered once the station is up", |w| {
        w.station.lock_ref().is_some()
            && w7_count(&fake.calls, "RegisterAgent", "/net/connman/iwd") == 1
    })
    .await;
    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// iwd leaves and a new iwd takes its name; the new one must get the agent
/// (#1551's reason for re-registering on `Appeared`; #1657 review).
///
/// **Falsification:** register only on the watcher's first pass with a
/// station and the second iwd never sees `RegisterAgent`; clear only the
/// station's side on iwd's `Lost` and the second step never sees the
/// adapter go.
#[tokio::test(flavor = "multi_thread")]
async fn w7_a_new_iwd_gets_the_agent() {
    const TEST: &str = "w7_a_new_iwd_gets_the_agent";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let on = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, on).await;
    w7_step(&watcher, &fake, "registered with the first iwd", |w| {
        w.station.lock_ref().is_some()
            && w7_count(&fake.calls, "RegisterAgent", "/net/connman/iwd") == 1
    })
    .await;
    fake.conn
        .release_name("net.connman.iwd")
        .await
        .expect("release iwd's name");
    w7_step(&watcher, &fake, "the first iwd gone", |w| {
        w.station.lock_ref().is_none() && w.adapter.lock_ref().is_none()
    })
    .await;
    fake.task.abort();

    let conn = zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .expect("the second iwd connects");
    let state = Arc::new(Mutex::new(on));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let stream = zbus::MessageStream::from(&conn);
    let task = tokio::spawn(w7_fake(conn.clone(), stream, state.clone(), calls.clone()));
    conn.request_name("net.connman.iwd")
        .await
        .expect("the second iwd owns the name");
    let second = W7Fake {
        conn,
        state,
        calls,
        task,
    };
    w7_step(&watcher, &second, "registered with the second iwd", |w| {
        w.station.lock_ref().is_some()
            && w7_count(&second.calls, "RegisterAgent", "/net/connman/iwd") == 1
    })
    .await;
    watcher.task.abort();
    second.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The radio switched off on a bus that refuses the adapter's `AddMatch`
/// (and the station's: the limit at 4 of
/// `w7_a_snapshot_with_no_station_publishes_its_adapter_itself`). With no
/// rule there is no live `Powered` and no re-read, so the snapshot that
/// follows the station's removal is what must show the radio off, and the
/// one that follows its return what must show it on (#1657 review, LOW 3:
/// while a pass went on without the station, the card kept the radio on).
/// The rfkill's `Powered` is emitted first, unheard, then the netdev goes
/// down, as iwd may order them.
///
/// The premise is checked too: the adapter is never read again.
///
/// **Falsification:** keep the pass running on the station's removal and
/// the panel keeps the radio on.
#[tokio::test(flavor = "multi_thread")]
async fn w7_with_the_adapters_rule_refused_a_power_off_still_reads_off() {
    const TEST: &str = "w7_with_the_adapters_rule_refused_a_power_off_still_reads_off";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(4)).await;
    };
    let on = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, on).await;
    w7_step(&watcher, &fake, "connected", |w| {
        w.station.lock_ref().is_some() && !w.networks.lock_ref().is_empty() && adapter_is(w, true)
    })
    .await;

    w7_set_powered(&fake.conn, &fake.state, false).await;
    w7_remove_station(&fake.conn, &fake.state).await;
    w7_step(&watcher, &fake, "switched off", |w| {
        w.station.lock_ref().is_none() && w.networks.lock_ref().is_empty() && adapter_is(w, false)
    })
    .await;

    crate::wifi::do_set_powered(ADAPTER, true)
        .await
        .expect("the adapter takes Powered");
    w7_step(&watcher, &fake, "switched on", |w| {
        w.station.lock_ref().as_ref().map(|st| st.path.as_str()) == Some(STATION)
            && adapter_is(w, true)
    })
    .await;
    assert_eq!(
        w7_count(&fake.calls, "GetAll", ADAPTER),
        0,
        "the adapter was read again, so its rule was installed: this limit no longer \
         refuses it"
    );

    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// Two adapters, and the one carrying the station is switched off (#1657
/// review, LOW 1). The snapshot after the station's removal has no station,
/// and the other adapter's path sorts first ([`SPARE_ADAPTER`]): the panel
/// must keep the adapter it showed, so its switch turns back on the radio it
/// turned off, not the spare. `Powered` false is emitted once the panel shows
/// the station gone, while the pump pauses, so only that snapshot can carry
/// it.
///
/// **Falsification:** without a station, take the lowest path whatever is
/// published (ignore `kept` in `adapter_in`, or pass `None` for it at the
/// watcher's call site), or clear the adapter on the station's removal, and
/// the panel switches to the spare.
#[tokio::test(flavor = "multi_thread")]
async fn w7_with_two_adapters_the_switch_keeps_the_one_it_turned_off() {
    const TEST: &str = "w7_with_two_adapters_the_switch_keeps_the_one_it_turned_off";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let on = W7State {
        powered: true,
        station: true,
        spare: true,
    };
    let (fake, watcher) = w7_start(&address, on).await;
    w7_step(&watcher, &fake, "connected", |w| {
        w.station.lock_ref().is_some()
            && !w.networks.lock_ref().is_empty()
            && adapter_is(w, true)
            && w7_count(&fake.calls, "GetAll", ADAPTER) > 0
    })
    .await;

    w7_remove_station(&fake.conn, &fake.state).await;
    w7_step(&watcher, &fake, "the station removed", |w| {
        w.station.lock_ref().is_none()
    })
    .await;
    w7_set_powered(&fake.conn, &fake.state, false).await;
    w7_step(&watcher, &fake, "switched off", |w| {
        w.station.lock_ref().is_none() && adapter_is(w, false)
    })
    .await;

    let adapter_path = watcher.paths.adapter_path().await;
    assert_eq!(
        adapter_path, ADAPTER,
        "the switch addresses another adapter"
    );
    crate::wifi::do_set_powered(&adapter_path, true)
        .await
        .expect("the adapter takes Powered");
    w7_step(&watcher, &fake, "switched on", |w| {
        w.station.lock_ref().as_ref().map(|st| st.path.as_str()) == Some(STATION)
            && adapter_is(w, true)
    })
    .await;

    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// (#1657 second review) a W7 iwd, on, whose first `RegisterAgent`
/// is refused (so the registration backs off on its ramp) and which leaves
/// the bus as soon as the pump's station re-read reaches it, holding that
/// read's answer for 2 s: the registration's retry goes out while the
/// handler awaits, with iwd's `Lost` queued unread.
async fn w7_leaving_fake(
    conn: zbus::Connection,
    mut stream: zbus::MessageStream,
    calls: Arc<Mutex<Vec<String>>>,
) {
    let state = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let (mut refused, mut left) = (false, false);
    while let Some(Ok(msg)) = stream.next().await {
        if msg.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        let hdr = msg.header();
        let at = hdr.path().map(ToString::to_string).unwrap_or_default();
        let member = hdr.member().map(ToString::to_string).unwrap_or_default();
        match member.as_str() {
            "GetManagedObjects" => {
                let _ = conn.reply(&hdr, &w7_tree(state)).await;
            }
            "GetAll" if at == ADAPTER => {
                let _ = conn.reply(&hdr, &adapter_props(true)).await;
            }
            "GetAll" if at == STATION && !left => {
                left = true;
                let conn = conn.clone();
                let msg = msg.clone();
                tokio::spawn(async move {
                    conn.release_name("net.connman.iwd")
                        .await
                        .expect("release iwd's name");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let _ = conn.reply(&msg.header(), &w7_station_props()).await;
                });
            }
            "GetAll" if at == STATION => {
                let _ = conn.reply(&hdr, &w7_station_props()).await;
            }
            "GetAll" => {
                let props: Props = HashMap::from([
                    ("Name".to_owned(), v("home".to_owned())),
                    ("Type".to_owned(), v("psk")),
                ]);
                let _ = conn.reply(&hdr, &props).await;
            }
            "GetOrderedNetworks" => {
                let ordered: Vec<(OwnedObjectPath, i16)> =
                    vec![(OwnedObjectPath::try_from(HOME_NET).expect("a path"), -5000)];
                let _ = conn.reply(&hdr, &ordered).await;
            }
            "RegisterAgent" if !refused => {
                refused = true;
                let _ = conn
                    .reply_error(&hdr, "net.connman.iwd.Failed", &"not yet")
                    .await;
            }
            "RegisterAgent" => {
                let _ = conn.reply(&hdr, &()).await;
            }
            _ => {
                let _ = conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                    .await;
            }
        }
        calls.lock().expect("calls").push(format!("{member} {at}"));
    }
}

/// (#1657 second review) iwd leaves while the pump's station re-read is held and
/// the registration is backing off: the registration's retry reaches the bus
/// with nobody owning iwd's name. It must start nothing (the broker here can
/// activate iwd and counts it), and the next iwd must still get the agent:
/// the registration that ended on the bus's no-owner answer is armed again
/// by the next iwd's pass.
///
/// **Falsification:** drop `no_auto_start()` from `register_iwd_agent` and
/// the retries start iwd (2 activations measured); remember the no-owner end
/// process-wide and never register again, and the second iwd never gets
/// `RegisterAgent`.
#[tokio::test(flavor = "multi_thread")]
async fn w7_a_registration_iwd_left_behind_starts_nothing_and_the_next_iwd_gets_the_agent() {
    const TEST: &str =
        "w7_a_registration_iwd_left_behind_starts_nothing_and_the_next_iwd_gets_the_agent";
    if in_child(TEST).is_none() {
        return run_in_activating_child(TEST).await;
    }
    let address = std::env::var("DBUS_SYSTEM_BUS_ADDRESS").expect("the broker's address");
    let conn = zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .expect("the first iwd connects");
    let first_calls = Arc::new(Mutex::new(Vec::new()));
    let stream = zbus::MessageStream::from(&conn);
    let first_task = tokio::spawn(w7_leaving_fake(conn.clone(), stream, first_calls.clone()));
    conn.request_name("net.connman.iwd")
        .await
        .expect("the first iwd owns the name");
    let watcher = spawn_watcher();

    // The re-read held, iwd gone; then the held answer, then the `Lost`.
    let deadline = tokio::time::Instant::now() + BUDGET;
    while w7_count(&first_calls, "GetAll", STATION) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the re-read never came: {:?}",
            first_calls.lock().expect("calls")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if let Err(state) = wait_for(&watcher, |w| {
        w.station.lock_ref().is_none() && w.adapter.lock_ref().is_none()
    })
    .await
    {
        panic!(
            "the first iwd's exit never cleared the panel: {state}. Calls: {:?}",
            first_calls.lock().expect("calls")
        );
    }
    assert_eq!(activations(), 0, "a call while iwd was gone started it");
    assert!(
        w7_count(&first_calls, "RegisterAgent", "/net/connman/iwd") <= 1,
        "the first iwd took more than one RegisterAgent: {:?}",
        first_calls.lock().expect("calls")
    );
    first_task.abort();

    let second = zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .expect("the second iwd connects");
    let on = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let state = Arc::new(Mutex::new(on));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let stream = zbus::MessageStream::from(&second);
    let task = tokio::spawn(w7_fake(
        second.clone(),
        stream,
        state.clone(),
        calls.clone(),
    ));
    second
        .request_name("net.connman.iwd")
        .await
        .expect("the second iwd owns the name");
    let fake = W7Fake {
        conn: second,
        state,
        calls,
        task,
    };
    w7_step(&watcher, &fake, "registered with the second iwd", |w| {
        w.station.lock_ref().is_some()
            && w7_count(&fake.calls, "RegisterAgent", "/net/connman/iwd") == 1
    })
    .await;
    assert_eq!(activations(), 0, "a call started iwd");
    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// (#1657 second review) W7's iwd, on, whose adapter and netdev can
/// be unplugged (`gone`): from then on its tree has neither, and reads of
/// either are refused, as for a USB adapter pulled out.
async fn w7_unplug_fake(
    conn: zbus::Connection,
    mut stream: zbus::MessageStream,
    gone: Arc<std::sync::atomic::AtomicBool>,
    calls: Arc<Mutex<Vec<String>>>,
) {
    let on = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let unknown = "org.freedesktop.DBus.Error.UnknownObject";
    while let Some(Ok(msg)) = stream.next().await {
        if msg.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        let hdr = msg.header();
        let at = hdr.path().map(ToString::to_string).unwrap_or_default();
        let member = hdr.member().map(ToString::to_string).unwrap_or_default();
        let unplugged = gone.load(std::sync::atomic::Ordering::SeqCst);
        match member.as_str() {
            "GetManagedObjects" if unplugged => {
                let empty: HashMap<OwnedObjectPath, Ifaces> = HashMap::new();
                let _ = conn.reply(&hdr, &empty).await;
            }
            "GetManagedObjects" => {
                let _ = conn.reply(&hdr, &w7_tree(on)).await;
            }
            "GetAll" | "GetOrderedNetworks" if unplugged => {
                let _ = conn.reply_error(&hdr, unknown, &"unplugged").await;
            }
            "GetAll" if at == ADAPTER => {
                let _ = conn.reply(&hdr, &adapter_props(true)).await;
            }
            "GetAll" if at == STATION => {
                let _ = conn.reply(&hdr, &w7_station_props()).await;
            }
            "GetAll" => {
                let props: Props = HashMap::from([
                    ("Name".to_owned(), v("home".to_owned())),
                    ("Type".to_owned(), v("psk")),
                ]);
                let _ = conn.reply(&hdr, &props).await;
            }
            "GetOrderedNetworks" => {
                let ordered: Vec<(OwnedObjectPath, i16)> =
                    vec![(OwnedObjectPath::try_from(HOME_NET).expect("a path"), -5000)];
                let _ = conn.reply(&hdr, &ordered).await;
            }
            "RegisterAgent" => {
                let _ = conn.reply(&hdr, &()).await;
            }
            _ => {
                let _ = conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                    .await;
            }
        }
        calls.lock().expect("calls").push(format!("{member} {at}"));
    }
}

/// (#1657 second review) A USB adapter pulled out: iwd removes the netdev (the
/// station's interfaces) and then the wiphy (the adapter's object). The pump
/// reads the station's removal and pauses, so the adapter's removal lands
/// while nothing reads it; the snapshot after the pause has no adapter, and
/// the panel must drop the one it kept through the pause, or its switch
/// stays live for a radio that is gone.
///
/// **Falsification:** publish the snapshot's adapter only when it has one
/// (`if adapter.is_some() { adapter_mutable.set_neq(adapter) }`) and the
/// panel keeps `/net/connman/iwd/0`, powered; set the adapter's path only when
/// the pass has one and the switch keeps addressing it (#1659).
#[tokio::test(flavor = "multi_thread")]
async fn w7_an_adapter_unplugged_during_the_pause_leaves_the_panel() {
    const TEST: &str = "w7_an_adapter_unplugged_during_the_pause_leaves_the_panel";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let conn = zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .expect("the scripted iwd connects");
    let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let stream = zbus::MessageStream::from(&conn);
    let task = tokio::spawn(w7_unplug_fake(
        conn.clone(),
        stream,
        gone.clone(),
        calls.clone(),
    ));
    conn.request_name("net.connman.iwd")
        .await
        .expect("own net.connman.iwd");
    let watcher = spawn_watcher();
    let fake = W7Fake {
        conn,
        state: Arc::new(Mutex::new(W7State {
            powered: true,
            station: true,
            spare: false,
        })),
        calls,
        task,
    };
    w7_step(&watcher, &fake, "connected", |w| {
        w.station.lock_ref().is_some() && !w.networks.lock_ref().is_empty() && adapter_is(w, true)
    })
    .await;

    let station = OwnedObjectPath::try_from(STATION).expect("a path");
    fake.conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesRemoved",
            &(
                station,
                vec![
                    "net.connman.iwd.Station".to_owned(),
                    "net.connman.iwd.Device".to_owned(),
                ],
            ),
        )
        .await
        .expect("emit InterfacesRemoved");
    w7_step(&watcher, &fake, "the station removed", |w| {
        w.station.lock_ref().is_none()
    })
    .await;
    gone.store(true, std::sync::atomic::Ordering::SeqCst);
    let adapter = OwnedObjectPath::try_from(ADAPTER).expect("a path");
    fake.conn
        .emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesRemoved",
            &(adapter, vec!["net.connman.iwd.Adapter".to_owned()]),
        )
        .await
        .expect("emit InterfacesRemoved");
    w7_step(&watcher, &fake, "the adapter gone from the panel", |w| {
        w.adapter.lock_ref().is_none() && w.station.lock_ref().is_none()
    })
    .await;
    // #1659: the pass with no adapter takes the adapter's path with it.
    assert_eq!(
        w8_paths(&watcher).await,
        (String::new(), String::new()),
        "the switch still names the radio that was pulled out"
    );
    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W8: the commands' paths, and the station a pass keeps ───────────────────

/// The station's and the adapter's path the watcher hands the commands.
async fn w8_paths(watcher: &Watcher) -> (String, String) {
    let paths = &watcher.paths;
    (paths.station_path().await, paths.adapter_path().await)
}

/// The commands address what the panel shows and nothing else (#1659): with
/// the station, its path and the adapter's; with the station removed, the
/// adapter's only, so the power switch still reaches the radio; with iwd
/// gone, neither. Until #1659 the paths were never cleared. iwd leaves while
/// the pass with no station is pumping, so the pump's clear is the one read.
///
/// **Falsification:** hand the pump other paths than the watcher's, or keep
/// them in `clear_published`, and the last step keeps the adapter's; clear
/// the adapter's path with the station's side and the second step loses it;
/// set the station's path after the pass's network read and the first step
/// reads an empty one.
#[tokio::test(flavor = "multi_thread")]
async fn w8_the_commands_paths_follow_the_panel() {
    const TEST: &str = "w8_the_commands_paths_follow_the_panel";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let on = W7State {
        powered: true,
        station: true,
        spare: false,
    };
    let (fake, watcher) = w7_start(&address, on).await;
    // The station's path the commands read whenever the first pass hands the
    // panel a station: named before the panel shows it (#1661 review).
    let (shown_tx, mut shown) = tokio::sync::mpsc::unbounded_channel();
    let observer = tokio::spawn({
        let paths = watcher.paths.clone();
        watcher
            .station
            .signal_ref(Option::is_some)
            .for_each(move |some| {
                let (paths, shown_tx) = (paths.clone(), shown_tx.clone());
                async move {
                    if some {
                        let _ = shown_tx.send(paths.station_path().await);
                    }
                }
            })
    });
    w7_step(&watcher, &fake, "connected", |w| {
        w.station.lock_ref().is_some() && w7_count(&fake.calls, "GetAll", ADAPTER) > 0
    })
    .await;
    let first = tokio::time::timeout(Duration::from_secs(5), shown.recv()).await;
    observer.abort();
    let mut read = vec![
        first
            .ok()
            .flatten()
            .unwrap_or_else(|| "no station".to_owned()),
    ];
    while let Ok(path) = shown.try_recv() {
        read.push(path);
    }
    assert!(
        read.iter().all(|path| path == STATION),
        "the panel showed a station the commands could not address: {read:?}"
    );
    let both = (STATION.to_owned(), ADAPTER.to_owned());
    assert_eq!(w8_paths(&watcher).await, both);

    w7_remove_station(&fake.conn, &fake.state).await;
    // The next pass, with no station, is pumping: it read the adapter again.
    w7_step(&watcher, &fake, "the station removed", |w| {
        w.station.lock_ref().is_none() && w7_count(&fake.calls, "GetAll", ADAPTER) > 1
    })
    .await;
    let adapter_only = (String::new(), ADAPTER.to_owned());
    assert_eq!(
        w8_paths(&watcher).await,
        adapter_only,
        "the switch lost its radio"
    );

    fake.conn
        .release_name("net.connman.iwd")
        .await
        .expect("release iwd's name");
    w7_step(&watcher, &fake, "iwd gone", |w| {
        w.adapter.lock_ref().is_none()
    })
    .await;
    assert_eq!(w8_paths(&watcher).await, (String::new(), String::new()));
    watcher.task.abort();
    fake.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// W6's iwd leaving inside a hole: the next pass's wait clears, not a pump,
/// and the commands' paths go with the panel's state there too (#1659).
///
/// **Falsification:** hand the wait's clear other paths than the watcher's
/// and both paths stay.
#[tokio::test(flavor = "multi_thread")]
async fn w8_an_iwd_that_leaves_inside_a_hole_takes_the_paths_too() {
    const TEST: &str = "w8_an_iwd_that_leaves_inside_a_hole_takes_the_paths_too";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let (watcher, fake) = w6_start(&address, W6Hole::IwdLeaves, None).await;
    if let Err(kept) = w6_wait_cleared(&watcher).await {
        panic!("iwd is gone and the panel kept {kept}");
    }
    assert_eq!(w8_paths(&watcher).await, (String::new(), String::new()));
    watcher.task.abort();
    fake.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// W6's station removed inside a hole: no pump sees it go, and the next
/// pass, whose snapshot has the adapter and no station, clears the station's
/// path and keeps the adapter's (#1659).
///
/// **Falsification:** hand that pass's station-side clear other paths than
/// the watcher's and the station's path stays.
#[tokio::test(flavor = "multi_thread")]
async fn w8_a_station_removed_inside_a_hole_takes_its_path() {
    const TEST: &str = "w8_a_station_removed_inside_a_hole_takes_its_path";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let (watcher, fake) = w6_start(&address, W6Hole::StationRemoved, None).await;
    let settled = wait_for(&watcher, |w| {
        w.station.lock_ref().is_none() && w.adapter.lock_ref().is_some()
    })
    .await;
    if let Err(state) = settled {
        panic!("the station is gone and its adapter is not; the panel has {state}");
    }
    assert_eq!(
        w8_paths(&watcher).await,
        (String::new(), ADAPTER.to_owned())
    );
    watcher.task.abort();
    fake.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The adapter of [`W8_STATION`].
const W8_ADAPTER: &str = "/net/connman/iwd/1";
/// The station W8's iwd starts with. Its path sorts after [`STATION`]'s.
const W8_STATION: &str = "/net/connman/iwd/1/9";

/// W8's iwd: [`W8_STATION`] on [`W8_ADAPTER`], disconnected. Its first
/// `RegisterAgent` brings up a second interface, [`STATION`] on [`ADAPTER`],
/// and answers with a burst ([`w4_burst`]), so the watcher rediscovers,
/// keeping what it published, from a snapshot with both stations.
async fn w8_fake(
    conn: zbus::Connection,
    mut stream: zbus::MessageStream,
    calls: Arc<Mutex<Vec<String>>>,
) {
    let path = |p: &str| OwnedObjectPath::try_from(p.to_owned()).expect("a path");
    let object = |iface: &str, props| HashMap::from([(iface.to_owned(), props)]);
    let mut both = false;
    while let Some(Ok(msg)) = stream.next().await {
        if msg.message_type() != zbus::message::Type::MethodCall {
            continue;
        }
        let hdr = msg.header();
        let at = hdr.path().map(ToString::to_string).unwrap_or_default();
        let member = hdr.member().map(ToString::to_string).unwrap_or_default();
        match member.as_str() {
            "GetManagedObjects" => {
                let up = if both { 2 } else { 1 };
                let mut tree: HashMap<OwnedObjectPath, Ifaces> = HashMap::new();
                for (adapter, station) in [(W8_ADAPTER, W8_STATION), (ADAPTER, STATION)]
                    .into_iter()
                    .take(up)
                {
                    let station_props = station_props("disconnected");
                    tree.insert(
                        path(adapter),
                        object("net.connman.iwd.Adapter", adapter_props(true)),
                    );
                    tree.insert(
                        path(station),
                        object("net.connman.iwd.Station", station_props),
                    );
                }
                let _ = conn.reply(&hdr, &tree).await;
            }
            "GetAll" if at == W8_ADAPTER || at == ADAPTER => {
                let _ = conn.reply(&hdr, &adapter_props(true)).await;
            }
            "GetAll" => {
                let _ = conn.reply(&hdr, &station_props("disconnected")).await;
            }
            "GetOrderedNetworks" => {
                let _ = conn
                    .reply(&hdr, &Vec::<(OwnedObjectPath, i16)>::new())
                    .await;
            }
            "RegisterAgent" => {
                let _ = conn.reply(&hdr, &()).await;
                if !std::mem::replace(&mut both, true) {
                    w4_burst(&conn).await;
                }
            }
            _ => {
                let _ = conn
                    .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                    .await;
            }
        }
        calls.lock().expect("calls").push(format!("{member} {at}"));
    }
}

/// Two Wi-Fi interfaces, and a rediscovery after the second came up (#1659):
/// the next pass must keep the station it published, and its adapter, though
/// the new station's path sorts first. Until #1659 a snapshot named the first
/// station in its map's order, so the card could move from one interface to
/// the other from pass to pass.
///
/// **Falsification:** pass `None` for the published station at the
/// watcher's discovery call site, or ignore it in `station_in`, and the
/// second pass publishes [`STATION`].
#[tokio::test(flavor = "multi_thread")]
async fn w8_with_two_stations_a_rediscovery_keeps_the_published_one() {
    const TEST: &str = "w8_with_two_stations_a_rediscovery_keeps_the_published_one";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, None).await;
    };
    let conn = zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .expect("the scripted iwd connects");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let stream = zbus::MessageStream::from(&conn);
    let fake = tokio::spawn(w8_fake(conn.clone(), stream, calls.clone()));
    conn.request_name("net.connman.iwd")
        .await
        .expect("own net.connman.iwd");
    let watcher = spawn_watcher();

    // A pass registers once it has published: the second one has.
    let second = wait_for(&watcher, |_| {
        w7_count(&calls, "RegisterAgent", "/net/connman/iwd") > 1
    })
    .await;
    if let Err(state) = second {
        let calls = calls.lock().expect("calls");
        panic!("no second pass: the panel has {state}. Calls: {calls:?}");
    }
    let published = (
        watcher.station.get_cloned().map(|st| st.path),
        watcher.adapter.get_cloned().map(|a| a.path),
    );
    let kept = (Some(W8_STATION.to_owned()), Some(W8_ADAPTER.to_owned()));
    assert_eq!(
        published, kept,
        "the second pass moved to the other interface"
    );
    watcher.task.abort();
    fake.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1688: what the wait says, and NoReply in the network read ──────────────

/// Wait until `done` holds, polling every 20 ms; `Err` if it never does.
async fn eventually(done: impl Fn() -> bool) -> Result<(), ()> {
    tokio::time::timeout(BUDGET, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| ())
}

/// The watcher's wait for iwd says which iwd it waits for (#1688), worded as
/// `bluetooth`'s watcher words it. A shell started with iwd stopped waits
/// for one "to start": its first discovery is refused and the next pass's
/// wait finds no owner. Once that iwd has started, been picked up and
/// stopped cleanly (its station removed, then its name released, the order
/// #1551 saw from a real iwd), the pass after the removal finds no owner and
/// waits for it "to return". Until #1688 both said "to start". The watcher
/// runs under the capture's dispatcher (`WithSubscriber`), so its lines are
/// captured on whichever worker thread polls it. Nothing starts iwd.
///
/// **Falsification:** never set `seen = Seen::Before` in `run_wifi_watcher`
/// and the stop says "to start"; set it before the snapshot is answered (at
/// the top of each pass) and the cold start's wait says "to return".
#[tokio::test(flavor = "multi_thread")]
async fn w11_the_wait_says_whether_iwd_is_to_start_or_to_return() {
    use tracing::instrument::WithSubscriber;
    const TEST: &str = "w11_the_wait_says_whether_iwd_is_to_start_or_to_return";
    const TO_START: &str = "wifi: iwd is not running; waiting for it to start";
    const TO_RETURN: &str = "wifi: waiting for iwd to return";
    let Some(address) = in_child(TEST) else {
        return run_in_activating_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let (captured, _guard) = hytte_config::test_support::capture();
    let said = |line: &str| {
        captured
            .messages_at(tracing::Level::INFO)
            .iter()
            .filter(|m| m.as_str() == line)
            .count()
    };
    let lines = || captured.messages_at(tracing::Level::INFO);
    let station = Mutable::new(None);
    let task = tokio::spawn(
        run_wifi_watcher(
            station.clone(),
            Mutable::new(Vec::new()),
            Mutable::new(None),
            Mutable::new(None),
            IwdPaths::default(),
        )
        .with_subscriber(tracing::Dispatch::new(captured.clone())),
    );

    // The cold start: the second pass's wait finds no owner.
    wait_seen(&seen, "org.freedesktop.DBus NameHasOwner net.connman.iwd").await;
    assert!(
        eventually(|| said(TO_START) == 1).await.is_ok(),
        "the cold start's wait did not say iwd is to start: {:?}",
        lines()
    );
    assert_eq!(said(TO_RETURN), 0, "{:?}", lines());

    // iwd starts and is picked up.
    let (iwd, calls) = fake_iwd(
        &address,
        Script {
            station: station_props("connected"),
            ..Script::default()
        },
    )
    .await;
    if let Err(last) = wait_station(&station, |st| st.state == StationState::Connected).await {
        panic!(
            "the iwd that started was not picked up: {last:?}; it saw {:?}",
            calls.lock().expect("calls")
        );
    }

    // A clean stop: the station first, then the name.
    iwd.emit_signal(
        None::<zbus::names::BusName<'_>>,
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "InterfacesRemoved",
        &(
            OwnedObjectPath::try_from(STATION).expect("a path"),
            vec!["net.connman.iwd.Station".to_owned()],
        ),
    )
    .await
    .expect("emit InterfacesRemoved");
    assert!(
        eventually(|| station.lock_ref().is_none()).await.is_ok(),
        "the station's removal was not read"
    );
    iwd.release_name("net.connman.iwd")
        .await
        .expect("release net.connman.iwd");
    assert!(
        eventually(|| said(TO_RETURN) == 1).await.is_ok(),
        "the wait after iwd stopped did not say it is to return: {:?}",
        lines()
    );
    assert_eq!(
        said(TO_START),
        1,
        "a stop was said as a cold start: {:?}",
        lines()
    );
    assert_eq!(activations(), 0, "nothing was started on the way");

    task.abort();
    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// iwd dropping off the bus with one of the network read's calls in flight
/// (#1688). The bus answers that call `NoReply`, not the no-owner answer the
/// calls after it would get, so it is the one answer #1652's arm did not
/// cover: on `GetOrderedNetworks` it emptied the list, and on the **last**
/// network's `GetAll` (no call after it to meet the no-owner answer) it
/// published the list without that row, both until iwd's `Lost` cleared the
/// panel. Now the read keeps what was published, and still `warn!`s, since a
/// `NoReply` can also be a bus's own reply timeout on an iwd that is there.
/// The read runs on the test's thread, so the capture sees its lines.
///
/// **Falsification:** drop `read_networks`' `NoReply` arm for
/// `GetOrderedNetworks` and the first round publishes an empty list; drop
/// the per-network one and the second publishes the list without `work`;
/// log either at `debug!` and its round has no warning.
#[tokio::test(flavor = "multi_thread")]
async fn w12_iwd_leaving_with_a_network_read_in_flight_keeps_the_list() {
    const TEST: &str = "w12_iwd_leaving_with_a_network_read_in_flight_keeps_the_list";
    const WORK_NET: &str = "/net/connman/iwd/0/4/776f726b_psk";
    let Some(address) = in_child(TEST) else {
        return run_in_activating_child(TEST).await;
    };
    for leave_on in [("GetOrderedNetworks", STATION), ("GetAll", WORK_NET)] {
        let (_iwd, calls) = fake_iwd(
            &address,
            Script {
                networks: vec![(HOME_NET, "home"), (WORK_NET, "work")],
                leave_on: Some(leave_on),
                ..Script::default()
            },
        )
        .await;
        let (station, networks) = published_before();
        let before = published(&station, &networks);

        let (captured, guard) = hytte_config::test_support::capture();
        tokio::time::timeout(
            BUDGET,
            crate::wifi::client::refresh_networks(STATION, &station, &networks),
        )
        .await
        .expect("the network read ended");
        drop(guard);

        let asked = calls.lock().expect("calls").clone();
        let left_on = format!("{} {}", leave_on.0, leave_on.1);
        assert_eq!(
            asked.last(),
            Some(&left_on),
            "iwd was not read up to the call it left on: {asked:?}"
        );
        assert_eq!(
            published(&station, &networks),
            before,
            "iwd left on {leave_on:?} and the read changed what was published"
        );
        let warnings = captured.warnings();
        assert!(
            warnings.len() == 1 && warnings[0].contains("got no reply"),
            "iwd left on {leave_on:?}: the NoReply was not warned once: {warnings:?}"
        );
        assert_eq!(
            activations(),
            0,
            "the read started iwd (left on {leave_on:?})"
        );
    }

    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── W13: the watcher's match rules refused (#1710) ──────────────────────────

/// How many match rules the watcher's connection needs with a station and an
/// adapter: iwd's owner (one, a subscription to `org.freedesktop.DBus`
/// itself), the rule zbus adds to follow `net.connman.iwd`'s owner (one,
/// shared by every subscription to iwd's name, since zbus sends one
/// `AddMatch` per distinct rule per connection), and one each for
/// `InterfacesAdded`, `InterfacesRemoved`, the station's and the adapter's
/// `PropertiesChanged` (the costs measured in `hytte-bus`'s
/// `tests/rule_lost.rs`).
const W13_RULES: u32 = 6;

/// Spend `conn`'s whole quota of `quota` rules on fillers and check one more
/// is refused, as `hytte-bus`'s `tests/rule_lost.rs` does: rules with members
/// nothing emits, distinct from any the shell adds. That every filler lands
/// is how a test knows `conn` started with no rule of its own; that the next
/// is refused, that the broker enforces the quota.
async fn w13_use_up_quota(conn: &zbus::Connection, quota: u32) -> Vec<zbus::MessageStream> {
    let rule = |member: &str| {
        format!("type='signal',interface='mov.vibec0re.test.Filler',member='{member}'")
    };
    let mut fillers = Vec::new();
    for n in 0..quota {
        let filler =
            zbus::MessageStream::for_match_rule(rule(&format!("Filler{n}")).as_str(), conn, None)
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "filler {n} was refused ({e}): the replacement connection did not \
                         start with an empty quota"
                    )
                });
        fillers.push(filler);
    }
    assert!(
        zbus::MessageStream::for_match_rule(rule("Overflow").as_str(), conn, None)
            .await
            .is_err(),
        "a rule past the quota was accepted, so the broker is not enforcing it"
    );
    fillers
}

/// How many times `member` at `at` was called.
fn w13_count(calls: &Mutex<Vec<String>>, member: &str, at: &str) -> usize {
    let call = format!("{member} {at}");
    calls
        .lock()
        .expect("calls")
        .iter()
        .filter(|c| **c == call)
        .count()
}

/// How many `RegisterAgent`s came from `name`.
fn w13_from(agents: &Mutex<Vec<String>>, name: &str) -> usize {
    agents
        .lock()
        .expect("agents")
        .iter()
        .filter(|sender| *sender == name)
        .count()
}

/// Wait until `done` holds, polling, for at most `within`.
async fn w13_until(what: &str, within: Duration, done: impl Fn() -> bool) {
    tokio::time::timeout(within, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never saw {what}"));
}

/// **The #1710 case for the iwd agent on a real broker.** Every one of the
/// watcher's rules is in, a reconnect of the shell's own system connection
/// costs them, and the broker refuses every one on the new connection. iwd
/// keys the agent to the unique name it was registered from, and the
/// reconnect brings a new one; with the rules out no `Resubscribed` marker
/// comes to send the pump back to discovery, which registers. The pump sees
/// the rules go, and its first re-check registers from the new connection.
/// iwd takes it fresh, which says an owner change went unseen, so the pump
/// rediscovers, once. Once the broker has room the rules land, the watcher
/// rediscovers again, and the station's rule is in again. Until #1710
/// nothing registered from the new name while the broker refused the rules.
///
/// The broker allows [`W13_RULES`] per connection, exactly what the watcher
/// needs; the scripted iwd's connection takes two of its own to own its
/// name. That the first pass read the station and the adapter again (each
/// only once its rule is in) is the check that they all fit. The replacement
/// connection's whole quota is spent on fillers before it is installed where
/// the supervisor installs one, and the swap is made before the epoch moves,
/// so every rebuild can only find the new connection, and be refused there.
///
/// **Falsification:** drop the pump's loss arm (`LongLived::one_goes`) and
/// nothing registers from the new name while the fillers are held; read a
/// fresh re-check as "registered" and no rediscovery follows it.
#[tokio::test(flavor = "multi_thread")]
async fn w13_a_reconnect_whose_rules_are_refused_registers_from_the_new_connection() {
    const TEST: &str = "w13_a_reconnect_whose_rules_are_refused_registers_from_the_new_connection";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(W13_RULES)).await;
    };
    let agents = Arc::new(Mutex::new(Vec::new()));
    let (_iwd, calls) = fake_iwd(
        &address,
        Script {
            station: station_props("connected"),
            networks: vec![(HOME_NET, "home")],
            agents: Some(agents.clone()),
            ..Script::default()
        },
    )
    .await;
    let watcher = spawn_watcher();
    let reads = || {
        (
            w13_count(&calls, "GetAll", STATION),
            w13_count(&calls, "GetAll", ADAPTER),
        )
    };
    w13_until(
        "the first pass's re-reads, each made once its rule is in",
        BUDGET,
        || {
            let (station, adapter) = reads();
            station >= 1 && adapter >= 1
        },
    )
    .await;
    w13_until("the first registration", BUDGET, || {
        !agents.lock().expect("agents").is_empty()
    })
    .await;
    let old_name = agents.lock().expect("agents")[0].clone();

    // The reconnect, onto a connection whose whole quota is spent.
    let replacement = hytte_bus::test_support::connect(&address)
        .await
        .expect("build the replacement connection");
    let new_name = replacement
        .unique_name()
        .expect("the replacement's unique name")
        .to_string();
    assert_ne!(new_name, old_name, "the reconnect brings a new unique name");
    let fillers = w13_use_up_quota(&replacement, W13_RULES).await;
    let snapshots = w13_count(&calls, "GetManagedObjects", "/");
    let swapped = tokio::time::Instant::now();
    hytte_bus::test_support::pooled(hytte_bus::BusKind::System)
        .install_fresh_connection_for_test(replacement)
        .await;

    // The first re-check registers from the new connection, and iwd takes
    // it fresh, so the pump rediscovers.
    let recheck = crate::wifi::RULE_RECHECK.after(0);
    w13_until(
        "a registration from the new connection",
        recheck + BUDGET,
        || w13_from(&agents, &new_name) >= 1,
    )
    .await;
    let took = swapped.elapsed();
    assert!(
        took >= recheck && took < recheck + Duration::from_secs(5),
        "registered from the new connection {took:?} after the reconnect: not at the first \
         re-check"
    );
    w13_until("the rediscovery after the fresh re-check", BUDGET, || {
        w13_count(&calls, "GetManagedObjects", "/") > snapshots
    })
    .await;
    // Past the new pass's deadline and its registration, which iwd answers
    // `AlreadyExists`: nothing more is rediscovered.
    w13_until("the new pass's registration", BUDGET, || {
        w13_from(&agents, &new_name) >= 2
    })
    .await;
    assert_eq!(
        w13_count(&calls, "GetManagedObjects", "/"),
        snapshots + 1,
        "more than one rediscovery while the rules are out"
    );

    // The broker has room again: the rules land, the watcher rediscovers,
    // and the next pass's station rule is in (its re-read). The rules land
    // at their tasks' next attempt, up to `hytte-bus`'s 30 s ceiling away.
    for filler in fillers {
        tokio::time::timeout(BUDGET, zbus::AsyncDrop::async_drop(filler))
            .await
            .expect("a filler's RemoveMatch");
    }
    w13_until(
        "the rediscovery once the rules are back, and its pass's station re-read",
        Duration::from_secs(30) + BUDGET,
        || w13_read_after_snapshot(&calls, snapshots + 2),
    )
    .await;
    watcher.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// Whether the station was read again (`GetAll` at [`STATION`], which only
/// the re-read once its rule is in sends) after the `nth` snapshot (from 1).
fn w13_read_after_snapshot(calls: &Mutex<Vec<String>>, nth: usize) -> bool {
    let snapshot = "GetManagedObjects /";
    let read = format!("GetAll {STATION}");
    let calls = calls.lock().expect("calls");
    calls
        .iter()
        .enumerate()
        .filter(|(_, call)| *call == snapshot)
        .nth(nth - 1)
        .is_some_and(|(at, _)| calls[at..].contains(&read))
}

/// **A bus that refuses one of the three discovery rules from the start**
/// (#1710). The broker allows three rules per connection and the watcher's
/// three long-lived subscriptions need four (the owner's, zbus's rule
/// following iwd's owner, and one each for `InterfacesAdded` and
/// `InterfacesRemoved`), so whichever order their tasks add them in, one
/// subscription is left out. Until #1710 the first discovery waited for it
/// with no deadline: no snapshot, no network list, and iwd with no agent,
/// answering `NoAgent` for every network that needs a passphrase. Now the
/// pass waits [`super::DISCOVERY_RULES_DEADLINE`] and goes on without it.
///
/// That the snapshot comes no sooner than the deadline is the check that a
/// rule was refused at all.
///
/// **Falsification:** drop `open_discovery`'s deadline and no snapshot is
/// taken.
#[tokio::test(flavor = "multi_thread")]
async fn w13_a_discovery_rule_refused_from_the_start_costs_the_pass_its_deadline_only() {
    const TEST: &str =
        "w13_a_discovery_rule_refused_from_the_start_costs_the_pass_its_deadline_only";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(3)).await;
    };
    let (_iwd, calls) = fake_iwd(
        &address,
        Script {
            station: station_props("disconnected"),
            ..Script::default()
        },
    )
    .await;
    let started = tokio::time::Instant::now();
    let watcher = spawn_watcher();
    let made = wait_calls(&calls, &["GetManagedObjects", "RegisterAgent"]).await;
    assert!(
        made.is_ok(),
        "the pass never took its snapshot or registered the agent. Calls: {made:?}"
    );
    let took = started.elapsed();
    assert!(
        took >= super::DISCOVERY_RULES_DEADLINE,
        "the snapshot came {took:?} in, before the deadline, so every rule was installed and \
         this quota no longer refuses one"
    );
    watcher.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// **#1742 re-check, NIT-1: the production hand-off of the deadline's
/// flag.** The same outage as the first test of this group, but the second
/// pass's network read is held, so its discovery is overdue (every rule is
/// still refused) and the rules land while the read is out, before the pump
/// starts. iwd may have answered the snapshot before they landed, so the pass
/// must hand its pump the flag and rediscover once the read is released.
/// The hermetic tests drive a copy of that hand-off; this one runs
/// `run_wifi_watcher`'s own.
///
/// **Falsification:** hand the pump `Rules { overdue: false, ..rules }` at
/// `run_wifi_watcher`'s call to `pump_iwd_events` and no snapshot follows
/// the release.
#[tokio::test(flavor = "multi_thread")]
async fn w13_an_overdue_pass_whose_rules_land_during_its_snapshot_rediscovers() {
    const TEST: &str = "w13_an_overdue_pass_whose_rules_land_during_its_snapshot_rediscovers";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, Some(W13_RULES)).await;
    };
    let agents = Arc::new(Mutex::new(Vec::new()));
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (_iwd, calls) = fake_iwd(
        &address,
        Script {
            station: station_props("connected"),
            networks: vec![(HOME_NET, "home")],
            agents: Some(agents.clone()),
            // The first read is the first pass's; the second, the pass the
            // reconnect sends the pump back to.
            hold: Some(Hold {
                nth: 2,
                held: held_tx,
                release: release_rx,
            }),
            ..Script::default()
        },
    )
    .await;
    let seen = monitor(&address).await;
    let watcher = spawn_watcher();
    w13_until("the first registration", BUDGET, || {
        !agents.lock().expect("agents").is_empty()
    })
    .await;
    let old_name = agents.lock().expect("agents")[0].clone();

    // The reconnect, onto a connection whose whole quota is spent.
    let replacement = hytte_bus::test_support::connect(&address)
        .await
        .expect("build the replacement connection");
    let new_name = replacement
        .unique_name()
        .expect("the replacement's unique name")
        .to_string();
    assert_ne!(new_name, old_name, "the reconnect brings a new unique name");
    let fillers = w13_use_up_quota(&replacement, W13_RULES).await;
    let snapshots = w13_count(&calls, "GetManagedObjects", "/");
    hytte_bus::test_support::pooled(hytte_bus::BusKind::System)
        .install_fresh_connection_for_test(replacement)
        .await;

    // The first re-check registers, iwd takes it fresh, the pump goes back
    // to discovery: its rules refused, it waits out the deadline, takes the
    // snapshot, and its network read is held.
    tokio::time::timeout(crate::wifi::RULE_RECHECK.after(0) + BUDGET, held_rx)
        .await
        .expect("the second pass never reached its network read")
        .expect("the fake dropped its hold");
    assert_eq!(
        w13_count(&calls, "GetManagedObjects", "/"),
        snapshots + 1,
        "the pass did not hold the one rediscovery's network read"
    );

    // Room again: the rules land, the pump not yet running. Each of the
    // pass's three rules is asked for again once the fillers are gone, so
    // wait for all three, then let the broker answer.
    let adds = |member: &str| {
        seen.lock()
            .expect("seen")
            .iter()
            .filter(|c| c.starts_with("org.freedesktop.DBus AddMatch") && c.contains(member))
            .count()
    };
    let before = (
        adds("NameOwnerChanged"),
        adds("InterfacesAdded"),
        adds("InterfacesRemoved"),
    );
    for filler in fillers {
        tokio::time::timeout(BUDGET, zbus::AsyncDrop::async_drop(filler))
            .await
            .expect("a filler's RemoveMatch");
    }
    w13_until(
        "the three discovery rules asked for again",
        Duration::from_secs(30) + BUDGET,
        || {
            adds("NameOwnerChanged") > before.0
                && adds("InterfacesAdded") > before.1
                && adds("InterfacesRemoved") > before.2
        },
    )
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    release_tx.send(()).expect("the fake is waiting");

    w13_until(
        "a rediscovery after the overdue pass's rules landed during its snapshot",
        BUDGET,
        || w13_count(&calls, "GetManagedObjects", "/") > snapshots + 1,
    )
    .await;
    watcher.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

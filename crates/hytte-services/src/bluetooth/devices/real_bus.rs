//! The production `listen` → `event_loop` → `fold` → `SystemBluez`, through
//! the process-global system connection, against a real `dbus-daemon` and a
//! scripted `org.bluez` (#1647 review, R1–R3, and from its second round R4d;
//! #1651 review, R5 with each top-level rule refused in turn, and R6; #1652,
//! R7 for the shell's first watch; #1680, R8 for the supervised loop's wait
//! for bluetoothd, read off a `BecomeMonitor` connection; #1736, R9–R11 for
//! the owner rule refused, after a reconnect or from the start).
//!
//! # Why each test runs in a re-exec'd child
//!
//! `listen` reaches D-Bus only through `hytte-bus`'s pooled system
//! connection, which the supervisor opens from `DBUS_SYSTEM_BUS_ADDRESS`. So
//! each test is its own parent: it spawns one ephemeral `dbus-daemon` and
//! re-execs this test binary, filtered with `--exact` to itself, with that
//! variable (and a marker) set on the **child** through `Command::env`, which
//! needs no `unsafe`. The child sees the marker and does the work. It is
//! `tests/notifications_dbus.rs`'s shape, for the system bus, and it needs a
//! child module because `listen` is private.
//!
//! Nothing here reaches the host's buses: the child's system bus is the
//! parent's broker, and its session bus is a socket path nothing listens on.
//! The broker is configured as a session bus (no policy beyond "allow"), so
//! the scripted `org.bluez` can own its name without root. A test that
//! needs the broker to refuse match rules sets its per-connection limit
//! ([`BrokerConfig`]); one that needs it to refuse a rule only on the
//! connection a reconnect brings spends that connection's room before it is
//! installed ([`reconnect_without_room_for_the_owner_rule`]). A test that
//! needs to see whether anything starts
//! bluetoothd gives the broker an `org.bluez` activation file that counts
//! its starts ([`activations`]): what a real system bus does with a call to
//! `org.bluez` that has no owner.
//!
//! The scripted bluez answers calls off a raw `zbus` connection's
//! `MessageStream` with `reply`, `reply_error` and `emit_signal`, so the
//! order of replies and signals, and the errors, are the test's. A change it
//! makes updates its own state first and then emits the signal, as bluez
//! does.
//!
//! Run with:
//!
//! ```sh
//! cargo test -p hytte-services --features system-tests --lib bluetooth::devices::real_bus
//! ```

use super::{Device, FoldBus, ListenEnd, listen};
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
const CHILD_ENV: &str = "HYTTE_BLUEZ_REAL_BUS_CHILD";

/// Set on a child to the file its broker's `org.bluez` activation appends a
/// line to ([`activations`]).
const ACTIVATIONS_ENV: &str = "HYTTE_BLUEZ_REAL_BUS_ACTIVATIONS";

/// Printed by a child that got to the end of its test, so the parent can
/// tell a pass from a filter that matched nothing.
const CHILD_OK: &str = "HYTTE_BLUEZ_REAL_BUS_OK";

/// Upper bound on any one wait. A liveness guard, not a latency assertion:
/// the same reasoning and number as this crate's other broker tests, which
/// run inside `nix flake check` next to heavier derivations.
const BUDGET: Duration = Duration::from_secs(30);

/// Upper bound on a whole child process, so a hung child fails its parent
/// test by name instead of parking the binary.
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

fn clone_ifaces(ifaces: &Ifaces) -> Ifaces {
    ifaces
        .iter()
        .map(|(k, props)| (k.clone(), clone_props(props)))
        .collect()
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

/// How [`run_in_child`] sets up the child's broker.
#[derive(Clone, Copy, Default)]
struct BrokerConfig {
    /// Refuse match rules past this many per connection.
    match_limit: Option<u32>,
    /// Give `org.bluez` an activation file whose `Exec` appends a line to the
    /// child's [`activations`] file and exits 1: a start the bus counts, and
    /// one that fails, so the name stays unowned. The broker answers the call
    /// that caused it only once that process has exited, so the line is
    /// written by the time the call's answer is in.
    activatable: bool,
}

/// The file a broker's `org.bluez` activation appends to, in its tempdir.
fn activations_file(tmp: &TempDir) -> std::path::PathBuf {
    tmp.path().join("activations")
}

/// A fresh `dbus-daemon`, set up as `config` says.
async fn broker(config: BrokerConfig) -> Broker {
    let tmp = TempDir::new().expect("a tempdir for dbus-daemon");
    let address = format!("unix:path={}", tmp.path().join("bus").display());
    let limit = config.match_limit.map_or_else(String::new, |n| {
        format!(r#"<limit name="max_match_rules_per_connection">{n}</limit>"#)
    });
    let servicedir = if config.activatable {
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
        // Nothing reads it, and a pipe nobody reads blocks the broker once
        // it is full: an activating broker writes about 250 B per
        // activation, so some 130 would wedge it (#1651 review).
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
async fn run_in_child(test: &str, config: BrokerConfig) {
    let name = test_name(test);
    let bus = broker(config).await;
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

/// In a child: how many times its broker has started `org.bluez` so far
/// ([`BrokerConfig::activatable`]).
fn activations() -> usize {
    let file = std::env::var(ACTIVATIONS_ENV).expect("the activation file's path");
    std::fs::read_to_string(file).map_or(0, |s| s.lines().count())
}

// ── A scripted org.bluez ────────────────────────────────────────────────────

/// What the scripted bluez holds and has been asked.
#[derive(Default)]
struct FakeState {
    /// Its objects, by path.
    objects: HashMap<String, Ifaces>,
    /// Paths whose `GetAll` is answered with this error instead.
    errors: HashMap<String, &'static str>,
    /// `GetManagedObjects` calls answered.
    managed_served: u32,
    /// When each `GetManagedObjects` was answered.
    managed_at: Vec<std::time::Instant>,
    /// `GetAll` calls answered, as `(path, interface)`.
    get_all: Vec<(String, String)>,
    /// Give up `org.bluez` right after answering the `GetAll` that brings
    /// `get_all` to this length, and clear this: bluetoothd answering what
    /// it has queued and then exiting.
    leave_after_get_all: Option<usize>,
}

struct FakeBluez {
    conn: zbus::Connection,
    state: Arc<Mutex<FakeState>>,
    /// Bumped after every answer, so a test can wait on what was asked.
    answered: tokio::sync::watch::Receiver<u32>,
}

async fn fake_bluez(address: &str, objects: HashMap<String, Ifaces>) -> FakeBluez {
    let fake = serve_bluez(address, objects).await;
    fake.conn
        .request_name("org.bluez")
        .await
        .expect("own org.bluez");
    fake
}

/// A connection that answers as [`fake_bluez`] does, and owns nothing yet.
/// Its responder adds no match rule; zbus's `request_name` adds two
/// (`NameAcquired`, `NameLost`), so a broker that refuses every rule needs
/// [`FakeBluez::take_name_bare`] instead.
async fn serve_bluez(address: &str, objects: HashMap<String, Ifaces>) -> FakeBluez {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the scripted bluez connects");
    let mut calls = zbus::MessageStream::from(&conn);
    let state = Arc::new(Mutex::new(FakeState {
        objects,
        ..FakeState::default()
    }));
    let (answered_tx, answered) = tokio::sync::watch::channel(0_u32);
    let (task_conn, task_state) = (conn.clone(), state.clone());
    tokio::spawn(async move {
        while let Some(Ok(msg)) = calls.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let hdr = msg.header();
            let path = hdr.path().map(ToString::to_string).unwrap_or_default();
            let iface = hdr.interface().map(ToString::to_string).unwrap_or_default();
            let member = hdr.member().map(ToString::to_string).unwrap_or_default();
            match (iface.as_str(), member.as_str()) {
                ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects") => {
                    let reply: HashMap<OwnedObjectPath, Ifaces> = {
                        let mut st = task_state.lock().expect("fake state");
                        st.managed_served += 1;
                        st.managed_at.push(std::time::Instant::now());
                        st.objects
                            .iter()
                            .map(|(p, i)| {
                                (
                                    OwnedObjectPath::try_from(p.as_str()).expect("a path"),
                                    clone_ifaces(i),
                                )
                            })
                            .collect()
                    };
                    let _ = task_conn.reply(&hdr, &reply).await;
                }
                ("org.freedesktop.DBus.Properties", "GetAll") => {
                    let wanted: String = msg.body().deserialize().unwrap_or_default();
                    let (answer, leave) = {
                        let mut st = task_state.lock().expect("fake state");
                        st.get_all.push((path.clone(), wanted.clone()));
                        let leave = st.leave_after_get_all == Some(st.get_all.len());
                        if leave {
                            st.leave_after_get_all = None;
                        }
                        let answer = if let Some(error) = st.errors.get(&path) {
                            Err((*error, "scripted".to_owned()))
                        } else {
                            match st.objects.get(&path) {
                                // libdbus's answer for a path with no object.
                                None => Err((
                                    "org.freedesktop.DBus.Error.UnknownObject",
                                    format!("no object at {path}"),
                                )),
                                // gdbus's answer for an interface the object
                                // lacks.
                                Some(ifaces) => ifaces.get(&wanted).map(clone_props).ok_or((
                                    "org.freedesktop.DBus.Error.InvalidArgs",
                                    format!("No such interface '{wanted}'"),
                                )),
                            }
                        };
                        (answer, leave)
                    };
                    let _ = match answer {
                        Ok(props) => task_conn.reply(&hdr, &props).await,
                        Err((name, detail)) => task_conn.reply_error(&hdr, name, &detail).await,
                    };
                    if leave {
                        let _ = task_conn.release_name("org.bluez").await;
                    }
                }
                _ => {
                    let _ = task_conn
                        .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                        .await;
                }
            }
            answered_tx.send_modify(|n| *n += 1);
        }
    });
    FakeBluez {
        conn,
        state,
        answered,
    }
}

/// `DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER`.
const PRIMARY_OWNER: u32 = 1;

/// `DBUS_REQUEST_NAME_REPLY_IN_QUEUE`.
const IN_QUEUE: u32 = 2;

impl FakeBluez {
    /// Ask for `org.bluez` with a bare `RequestName` and no flags, which adds
    /// no match rule: the broker makes this connection its owner, or, while
    /// another one owns it, queues it to take over when that one lets go, in
    /// one step and with no moment in between without an owner. zbus's
    /// `release_name` gives up only what its `request_name` took, so this one
    /// is let go with [`Self::release_name_bare`].
    async fn take_name_bare(&self) -> u32 {
        let reply = self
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
        reply.body().deserialize().expect("RequestName's reply")
    }

    /// Give up what [`Self::take_name_bare`] took.
    async fn release_name_bare(&self) {
        self.conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "ReleaseName",
                &("org.bluez",),
            )
            .await
            .expect("ReleaseName org.bluez");
    }

    /// Wait until what bluez has answered satisfies `done`.
    async fn wait_for(&self, what: &str, done: impl Fn(&FakeState) -> bool) {
        let mut answered = self.answered.clone();
        let waited = tokio::time::timeout(BUDGET, async {
            loop {
                if done(&self.state.lock().expect("fake state")) {
                    return;
                }
                answered
                    .changed()
                    .await
                    .expect("the scripted bluez is alive");
            }
        })
        .await;
        let st = self.state.lock().expect("fake state");
        assert!(
            waited.is_ok(),
            "bluez never saw {what}: GetManagedObjects answered {}×, GetAll calls {:?}",
            st.managed_served,
            st.get_all
        );
    }

    fn get_all_served(&self, path: &str) -> bool {
        self.state
            .lock()
            .expect("fake state")
            .get_all
            .iter()
            .any(|(p, _)| p == path)
    }

    async fn emit_added(&self, path: &str, ifaces: &Ifaces) {
        let path = zbus::ObjectPath::try_from(path).expect("a path");
        self.conn
            .emit_signal(
                None::<zbus::names::BusName<'_>>,
                "/",
                "org.freedesktop.DBus.ObjectManager",
                "InterfacesAdded",
                &(path, ifaces),
            )
            .await
            .expect("emit InterfacesAdded");
    }

    /// A change bluez makes to a device: its state first, then the signal.
    async fn change_device(&self, path: &str, changed: &Props) {
        if let Some(device) = self
            .state
            .lock()
            .expect("fake state")
            .objects
            .get_mut(path)
            .and_then(|ifaces| ifaces.get_mut("org.bluez.Device1"))
        {
            for (k, x) in changed {
                device.insert(k.clone(), x.try_clone().expect("a cloneable value"));
            }
        }
        let invalidated: Vec<String> = Vec::new();
        self.conn
            .emit_signal(
                None::<zbus::names::BusName<'_>>,
                path,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &("org.bluez.Device1", changed, invalidated),
            )
            .await
            .expect("emit PropertiesChanged");
    }
}

const ADAPTER: &str = "/org/bluez/hci0";

fn adapter() -> Ifaces {
    HashMap::from([(
        "org.bluez.Adapter1".to_owned(),
        HashMap::from([
            ("Address".to_owned(), v("00:00:00:00:00:01")),
            ("Name".to_owned(), v("hci0")),
            ("Powered".to_owned(), v(true)),
            ("Discoverable".to_owned(), v(false)),
            ("Discovering".to_owned(), v(true)),
        ]),
    )])
}

fn device(address: &str, alias: &str, connected: bool, battery: Option<u8>) -> Ifaces {
    let mut ifaces = HashMap::from([(
        "org.bluez.Device1".to_owned(),
        HashMap::from([
            ("Address".to_owned(), v(address.to_owned())),
            ("Alias".to_owned(), v(alias.to_owned())),
            ("Paired".to_owned(), v(true)),
            ("Connected".to_owned(), v(connected)),
            ("Trusted".to_owned(), v(true)),
        ]),
    )]);
    if let Some(percentage) = battery {
        ifaces.insert(
            "org.bluez.Battery1".to_owned(),
            HashMap::from([("Percentage".to_owned(), v(percentage))]),
        );
    }
    ifaces
}

/// `n` scanned devices under the adapter, with the adapter.
fn adapter_with_devices(n: u8) -> HashMap<String, Ifaces> {
    adapter_with_named_devices(n, "Device")
}

/// [`adapter_with_devices`], each device's alias `"<name> NN"`: the same
/// objects at the same paths, as another bluetoothd would read them.
fn adapter_with_named_devices(n: u8, name: &str) -> HashMap<String, Ifaces> {
    let mut objects = HashMap::from([(ADAPTER.to_owned(), adapter())]);
    for i in 0..n {
        let address = format!("10:00:00:00:00:{i:02X}");
        objects.insert(
            format!("{ADAPTER}/dev_{}", address.replace(':', "_")),
            device(&address, &format!("{name} {i:02}"), false, None),
        );
    }
    objects
}

type Row = (String, bool, Option<u8>);

fn rows(list: &[Device]) -> Vec<Row> {
    let mut rows: Vec<Row> = list
        .iter()
        .map(|dev| (dev.alias.clone(), dev.connected, dev.battery))
        .collect();
    rows.sort();
    rows
}

/// Wait until the published list is `want`; the last list published if it
/// never is.
async fn wait_rows(
    devices: &Mutable<Vec<Device>>,
    want: &[(&str, bool, Option<u8>)],
) -> Result<(), Vec<Row>> {
    let want: Vec<Row> = want
        .iter()
        .map(|(alias, connected, battery)| ((*alias).to_owned(), *connected, *battery))
        .collect();
    let mut published = devices.signal_cloned().to_stream();
    let mut last = Vec::new();
    tokio::time::timeout(BUDGET, async {
        while let Some(list) = published.next().await {
            last = rows(&list);
            if last == want {
                return;
            }
        }
    })
    .await
    .map_err(|_| last)
}

/// Wait until `len` devices are published (`listen`'s snapshot).
async fn wait_published(devices: &Mutable<Vec<Device>>, len: usize) {
    let mut published = devices.signal_cloned().to_stream();
    tokio::time::timeout(BUDGET, async {
        while let Some(list) = published.next().await {
            if list.len() == len {
                return;
            }
        }
    })
    .await
    .expect("listen published its snapshot");
}

/// Run the production `listen` on its own task.
fn spawn_listen(
    adapter: &Mutable<Option<super::Adapter>>,
    devices: &Mutable<Vec<Device>>,
) -> tokio::task::JoinHandle<Result<ListenEnd, anyhow::Error>> {
    let (adapter, devices) = (adapter.clone(), devices.clone());
    tokio::spawn(async move {
        let store = Arc::new(tokio::sync::RwLock::new(String::new()));
        listen(&adapter, &devices, &store).await
    })
}

/// The positive control of the activation counts: bluez's
/// `GetManagedObjects`, sent **plain**. To an `org.bluez` with no owner on an
/// activating broker ([`BrokerConfig::activatable`]) it is counted as a start,
/// so a zero beside it is a zero. Every production read of bluez is sent
/// `no_auto_start()`, the shell's first snapshot included since #1652, so
/// this one is built here.
async fn plain_managed_objects() -> Result<super::ManagedObjects, hytte_bus::BusError> {
    hytte_bus::call(hytte_bus::BusKind::System, "org.bluez")
        .at_path("/")
        .iface("org.freedesktop.DBus.ObjectManager")
        .method("GetManagedObjects")
        .args(())
        .send::<super::ManagedObjects>()
        .await
}

// ── R1: the fold, through the production FoldBus ───────────────────────────

/// Through the production `SystemBluez`, once the handshake's resync has
/// been served (#1551, #1647 review R1):
///
/// - `KEYBOARD`, in `listen`'s snapshot, is subscribed by that resync and
///   read again once its rule is in place; a `Connected=false` bluez makes
///   **after** that re-read reaches its row, so only the device's live
///   subscription can have carried it.
/// - `GHOST`: an `InterfacesAdded` for a device bluez does not have (a
///   replayed add). Its re-read answers `UnknownObject`: dropped.
/// - `HEADSET`: added as its address with a battery of 50, when bluez by
///   then has its name and 40 %. The re-read wins, battery included.
/// - `SLOW`: added, and its re-read answers `NoReply`: kept as added.
///
/// This is the first test to send a real `UnknownObject` or `NoReply` reply
/// through `hytte_bus::call` into `device_is_gone`; the hermetic suite builds
/// the `BusError` by hand.
///
/// **Falsification:** hand `forward_device`'s forwarder no handshake (no
/// device is ever re-read), make `SystemBluez::get_all` ignore its
/// interface, count every error as gone, hand `arm_once_subscribed` another
/// channel's wake (no resync), or subscribe a device's `PropertiesChanged` at
/// `/org/bluez`, and this fails.
#[tokio::test(flavor = "multi_thread")]
async fn r1_the_fold_settles_on_bluez_through_the_production_bus() {
    const TEST: &str = "r1_the_fold_settles_on_bluez_through_the_production_bus";
    const KEYBOARD: &str = "/org/bluez/hci0/dev_11_11_11_11_11_11";
    const HEADSET: &str = "/org/bluez/hci0/dev_22_22_22_22_22_22";
    const GHOST: &str = "/org/bluez/hci0/dev_33_33_33_33_33_33";
    const SLOW: &str = "/org/bluez/hci0/dev_44_44_44_44_44_44";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, BrokerConfig::default()).await;
    };

    let fake = fake_bluez(
        &address,
        HashMap::from([
            (ADAPTER.to_owned(), adapter()),
            (
                KEYBOARD.to_owned(),
                device("11:11:11:11:11:11", "Keyboard", true, None),
            ),
        ]),
    )
    .await;
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let watch = spawn_listen(&adapter_m, &devices_m);

    // `listen`'s snapshot, the handshake's resync, and the snapshot
    // device's re-read once its rule is in place.
    fake.wait_for("the handshake's resync", |st| st.managed_served >= 2)
        .await;
    fake.wait_for("the keyboard's re-read", |st| {
        st.get_all.iter().any(|(p, _)| p == KEYBOARD)
    })
    .await;
    wait_rows(&devices_m, &[("Keyboard", true, None)])
        .await
        .expect("the snapshot");

    fake.change_device(
        KEYBOARD,
        &HashMap::from([("Connected".to_owned(), v(false))]),
    )
    .await;
    wait_rows(&devices_m, &[("Keyboard", false, None)])
        .await
        .expect("a change after the keyboard's re-read reaches its row live");

    {
        let mut st = fake.state.lock().expect("fake state");
        st.objects.insert(
            HEADSET.to_owned(),
            device("22:22:22:22:22:22", "Headset", true, Some(40)),
        );
        st.objects.insert(
            SLOW.to_owned(),
            device("44:44:44:44:44:44", "Slow", false, None),
        );
        st.errors
            .insert(SLOW.to_owned(), "org.freedesktop.DBus.Error.NoReply");
    }
    fake.emit_added(GHOST, &device("33:33:33:33:33:33", "Ghost", false, None))
        .await;
    fake.emit_added(SLOW, &device("44:44:44:44:44:44", "Slow", false, None))
        .await;
    fake.emit_added(
        HEADSET,
        &device("22:22:22:22:22:22", "22-22-22-22-22-22", false, Some(50)),
    )
    .await;

    let settled = wait_rows(
        &devices_m,
        &[
            ("Headset", true, Some(40)),
            ("Keyboard", false, None),
            ("Slow", false, None),
        ],
    )
    .await;
    let reads = fake.state.lock().expect("fake state").get_all.clone();
    assert!(
        settled.is_ok(),
        "the fold never settled on bluez's state: last published {settled:?}; GetAll calls {reads:?}"
    );
    assert!(
        fake.get_all_served(GHOST),
        "the replayed add was read again"
    );
    assert!(!watch.is_finished(), "the watch ended: {:?}", watch.await);
    watch.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── R2: a refused device rule ───────────────────────────────────────────────

/// A system bus that refuses some of the fold's device `AddMatch`es (here
/// dbus-daemon's `max_match_rules_per_connection` at 16, against 24 known
/// devices; the system bus default is 512) does not hold up the fold, so
/// bluetoothd exiting ends the watch (#1647 review R2). At the #1647 head
/// the fold waited for every snapshot device's rule before it read
/// anything, owner stream included, so it never started: the old daemon's
/// 24 devices stayed on screen and the exit went unnoticed. On `main` this
/// passes too: the fold started with the refused subscriptions missing.
///
/// Any end will do here; which one is R3's business.
///
/// **Falsification:** make the fold wait for the snapshot devices' rules
/// before it starts (the #1647 head) and the watch never ends.
#[tokio::test(flavor = "multi_thread")]
async fn r2_a_refused_device_rule_does_not_hold_up_the_fold() {
    const TEST: &str = "r2_a_refused_device_rule_does_not_hold_up_the_fold";
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                match_limit: Some(16),
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let fake = fake_bluez(&address, adapter_with_devices(24)).await;
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let watch = spawn_listen(&adapter_m, &devices_m);
    wait_published(&devices_m, 24).await;

    // bluetoothd exits.
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");
    let ended = tokio::time::timeout(BUDGET, watch).await;
    let served = fake.state.lock().expect("fake state").managed_served;
    assert!(
        matches!(ended, Ok(Ok(_))),
        "bluetoothd left but the watch did not end ({ended:?}); GetManagedObjects answered \
         {served}×; still published: adapter {:?}, {} devices",
        adapter_m.get_cloned().map(|a: super::Adapter| a.powered),
        devices_m.get_cloned().len(),
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── R3: the handshake's resync and a queued `Lost` ──────────────────────────

/// bluetoothd leaving while the fold's rules are being installed: the
/// owner's `Lost` and the handshake's resync can both be queued when the
/// fold next turns. The `Lost` must win, every time: the resync is a call to
/// `org.bluez`, which, sent plain, D-Bus-activates the bluetoothd the user
/// just stopped on a real system bus. Here the resync is refused instead
/// (it is sent `no_auto_start()`, so the broker answers `NameHasNoOwner`)
/// and `listen` ends with that error instead of `DaemonExited`. #1647
/// review R3: 14 of 20 rounds lost it unbiased.
///
/// Probabilistic by nature: each round is one draw of a race, which is why
/// there are twenty.
///
/// **Falsification:** arm the resync in `event_loop` without waiting for the
/// rules and most rounds send it after bluez has gone (18 of 20, #1651
/// review). Dropping `biased;` from the fold's `select!` no longer shows
/// here (20 of 20 green, #1651 review): with the wait beside the fold, the
/// resync is armed only after the rules' round trips, by when the `Lost` has
/// been read. The bias is pinned by the hermetic
/// `a_queued_lost_ends_the_fold_before_any_queued_read` and
/// `a_device_removed_and_added_back_stays`.
#[tokio::test(flavor = "multi_thread")]
async fn r3_a_queued_lost_wins_over_the_handshakes_resync() {
    const TEST: &str = "r3_a_queued_lost_wins_over_the_handshakes_resync";
    const ROUNDS: u32 = 20;
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST, BrokerConfig::default()).await;
    };
    let fake = fake_bluez(&address, adapter_with_devices(4)).await;
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");

    let mut lost = Vec::new();
    for round in 0..ROUNDS {
        fake.conn
            .request_name("org.bluez")
            .await
            .expect("own org.bluez");
        let served = fake.state.lock().expect("fake state").managed_served;
        let devices_m = Mutable::new(Vec::new());
        let watch = spawn_listen(&Mutable::new(None), &devices_m);
        fake.wait_for("listen's snapshot", |st| st.managed_served > served)
            .await;
        wait_published(&devices_m, 4).await;
        // bluetoothd exits while the fold's rules are being installed.
        fake.conn
            .release_name("org.bluez")
            .await
            .expect("release org.bluez");
        let ended = tokio::time::timeout(BUDGET, watch)
            .await
            .expect("the watch ended")
            .expect("listen did not panic");
        if !matches!(ended, Ok(ListenEnd::DaemonExited)) {
            lost.push(format!("round {round}: {ended:?}"));
        }
    }
    assert!(
        lost.is_empty(),
        "{}/{ROUNDS} watches called org.bluez after it had no owner: {lost:?}",
        lost.len()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── R4d: bluetoothd answers a re-read and exits ─────────────────────────────

/// bluetoothd answering a device re-read and then exiting, while more
/// re-reads are queued behind it, is not started again (#1647 second
/// review, R4d; #1551).
///
/// Each `listen` re-reads every device its handshake's resync subscribes,
/// back to back. When bluetoothd answers one and exits, the answer reaches
/// the fold before the `NameOwnerChanged` does, so the fold's bias cannot
/// help: the next queued re-read goes out to an `org.bluez` with no owner.
/// Sent plain, that call D-Bus-activates bluetoothd, which the review
/// measured in 78 of 120 rounds. The fold's reads are sent `no_auto_start()`
/// so the bus refuses them instead; the `Lost` then ends every watch.
///
/// The broker counts every start of `org.bluez`
/// ([`BrokerConfig::activatable`]). Each round, the scripted bluez owns the
/// name, holds 20 devices and gives the name up right after answering its
/// third `GetAll`. The last step is the positive control: a plain call to
/// `org.bluez` with no owner, which the count has to see.
///
/// Probabilistic by nature: each round is one draw of a race, which is why
/// there are thirty.
///
/// **Falsification:** send the device re-reads plain (drop `no_auto_start()`
/// from `get_all_props`) and rounds start bluetoothd.
#[tokio::test(flavor = "multi_thread")]
async fn r4d_bluetoothd_exiting_after_a_re_read_is_not_started_again() {
    const TEST: &str = "r4d_bluetoothd_exiting_after_a_re_read_is_not_started_again";
    const ROUNDS: usize = 30;
    const LEAVE_AFTER: usize = 3;
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                activatable: true,
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let fake = fake_bluez(&address, adapter_with_devices(20)).await;
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");

    let mut started = Vec::new();
    let mut ends = Vec::new();
    for round in 0..ROUNDS {
        let before = activations();
        {
            let mut st = fake.state.lock().expect("fake state");
            st.leave_after_get_all = Some(st.get_all.len() + LEAVE_AFTER);
        }
        fake.conn
            .request_name("org.bluez")
            .await
            .expect("own org.bluez");
        let watch = spawn_listen(&Mutable::new(None), &Mutable::new(Vec::new()));
        // Every call the watch made has its answer by the time it ends, and
        // a call that started bluetoothd is answered only once that start
        // has finished: no wait is needed for the count.
        let ended = tokio::time::timeout(BUDGET, watch)
            .await
            .expect("the watch ended")
            .expect("listen did not panic");
        assert!(
            fake.state
                .lock()
                .expect("fake state")
                .leave_after_get_all
                .is_none(),
            "round {round}: bluez never answered {LEAVE_AFTER} re-reads, so it never left"
        );
        let after = activations();
        if after > before {
            started.push(format!(
                "round {round}: {} start(s), {ended:?}",
                after - before
            ));
        }
        if !matches!(ended, Ok(ListenEnd::DaemonExited)) {
            ends.push(format!("round {round}: {ended:?}"));
        }
    }
    assert!(
        started.is_empty(),
        "{}/{ROUNDS} watches started bluetoothd after it left: {started:?}",
        started.len()
    );
    assert!(
        ends.is_empty(),
        "{}/{ROUNDS} watches did not end on bluetoothd's exit: {ends:?}",
        ends.len()
    );

    // The control: the same snapshot, sent plain, to `org.bluez` with no
    // owner. The count sees it, so a zero above is a zero.
    let before = activations();
    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        before + 1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// Each read the fold makes, sent through the production `SystemBluez` to an
/// `org.bluez` with no owner, is refused by the bus and starts nothing
/// (#1551). R4d reaches the re-read by a race; this reaches every read, the
/// resync's `GetManagedObjects` and a device's `GetAll` of `Device1` and of
/// `Battery1` (the battery's since the #1651 review), every time. The
/// refusal is also what `device_is_gone` is handed in that case, so it is
/// checked there with the broker's own error: a device whose re-read meets
/// it is kept.
///
/// The positive control is the same snapshot sent plain
/// ([`plain_managed_objects`]): the broker counts its start.
///
/// **Falsification:** drop `no_auto_start()` from either read
/// (`managed_objects_call`, `get_all_props`), or from
/// `get_all_props` for `Battery1` only, and that call starts bluetoothd;
/// count `NameHasNoOwner` as gone and the device read fails the
/// `device_is_gone` check.
#[tokio::test(flavor = "multi_thread")]
async fn r4_the_folds_reads_never_start_bluetoothd() {
    const TEST: &str = "r4_the_folds_reads_never_start_bluetoothd";
    const DEVICE: &str = "/org/bluez/hci0/dev_11_11_11_11_11_11";
    if in_child(TEST).is_none() {
        return run_in_child(
            TEST,
            BrokerConfig {
                activatable: true,
                ..BrokerConfig::default()
            },
        )
        .await;
    }
    let (props_tx, _props_rx) = tokio::sync::mpsc::unbounded_channel();
    let (resync_tx, _resync_rx) = tokio::sync::mpsc::channel(super::RESYNC_WAKE_QUEUE);
    let bus = super::SystemBluez {
        props_tx,
        resync_tx,
    };

    let no_owner = |error: Option<&hytte_bus::BusError>| {
        matches!(
            error,
            Some(hytte_bus::BusError::Permanent { dbus_name: Some(name), .. })
                if name == "org.freedesktop.DBus.Error.NameHasNoOwner"
        )
    };

    let resync = bus.managed_objects().await.err();
    assert_eq!(
        activations(),
        0,
        "the resync's read started bluetoothd ({resync:?})"
    );
    assert!(no_owner(resync.as_ref()), "the resync's read: {resync:?}");

    let reread = bus.get_all(DEVICE, "org.bluez.Device1").await.err();
    assert_eq!(
        activations(),
        0,
        "a device's re-read started bluetoothd ({reread:?})"
    );
    assert!(no_owner(reread.as_ref()), "the re-read: {reread:?}");
    assert!(
        reread.as_ref().is_some_and(|e| !super::device_is_gone(e)),
        "the bus refusing a re-read for want of an owner was read as the device gone: {reread:?}"
    );

    let battery = bus.get_all(DEVICE, "org.bluez.Battery1").await.err();
    assert_eq!(
        activations(),
        0,
        "a battery re-read started bluetoothd ({battery:?})"
    );
    assert!(
        no_owner(battery.as_ref()),
        "the battery re-read: {battery:?}"
    );

    let before = activations();
    let answer = plain_managed_objects().await;
    assert_eq!(
        activations(),
        before + 1,
        "the broker did not count a plain call's start ({:?})",
        answer.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── R5: each top-level rule refused in turn, while bluetoothd stays up ──────

/// Emit with `emit` until the published state satisfies `seen`: a probe that
/// a rule is installed and delivering to the fold. A single emission can be
/// lost while the rule is still on its way, hence the repeat.
async fn until_seen<E, F>(what: &str, emit: E, seen: impl Fn() -> bool)
where
    E: Fn() -> F,
    F: std::future::Future<Output = ()>,
{
    let probed = tokio::time::timeout(BUDGET, async {
        while !seen() {
            emit().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(probed.is_ok(), "{what} never reached the fold");
}

/// A system bus that refuses one of the fold's three top-level `AddMatch`es
/// (#1647 second review, R5; #1651 review):
///
/// - the fold runs meanwhile: the two rules that did land deliver to it;
/// - the handshake's resync waits for the refused rule, and only for it;
/// - past `FOLD_RULES_DEADLINE` that resync goes out without it, so the
///   snapshot's devices are subscribed after all;
/// - bluetoothd exiting ends the watch.
///
/// The refused rule is chosen. The two that must land are installed first on
/// the shell's own connection, with the builders `event_loop` uses: zbus
/// counts identical match rules per connection, so `event_loop`'s copies
/// need no `AddMatch`, and the one left to ask for is `refused`, the
/// connection's fifth rule (the two held, their shared
/// `NameOwnerChanged(arg0=org.bluez)`, `listen`'s owner rule), which a limit
/// of 4 refuses. bluetoothd stays up until the end.
///
/// Until the #1651 review R5 released `org.bluez` as soon as `listen`
/// published, before the fold's `AddMatch`es reached the broker
/// (dbus-monitor showed no rule refused): the watch ended on the `Lost` with
/// the handshake still pending, so its premise check held whether or not a
/// rule was refused, and it could not see a resync armed without one rule.
///
/// **Falsification:** arm the resync in `event_loop` without waiting for any
/// one of the three rules (at the call site or in `FoldSubscriptions`'
/// `subscribed`) and that rule's variant sees a second `GetManagedObjects`
/// within the second it is given; drop `arm_once_subscribed`'s deadline and
/// no variant ever sees one; await the wait before the fold (the #1647 head)
/// and no probe reaches it.
async fn r5_with_refused(test: &'static str, refused: &'static str) {
    let Some(address) = in_child(test) else {
        return run_in_child(
            test,
            BrokerConfig {
                match_limit: Some(4),
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let fake = fake_bluez(&address, adapter_with_devices(4)).await;
    let _ = super::bluez_has_owner().await; // a warm connection
    let held = hold_every_rule_but(refused).await;
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let watch = spawn_listen(&adapter_m, &devices_m);
    wait_published(&devices_m, 4).await;
    probe_every_rule_but(refused, &fake, &adapter_m, &devices_m).await;

    // Every rule but `refused` delivers. A resync armed without it would be
    // served within milliseconds; give it a second, well inside the
    // deadline.
    let mut answered = fake.answered.clone();
    let resynced = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if fake.state.lock().expect("fake state").managed_served >= 2 {
                return;
            }
            answered
                .changed()
                .await
                .expect("the scripted bluez is alive");
        }
    })
    .await;
    assert!(
        resynced.is_err(),
        "{refused} refused, yet the handshake's resync ran: the fold did not wait for that rule"
    );

    // Past the deadline it goes out without that rule.
    fake.wait_for("the overdue resync, past FOLD_RULES_DEADLINE", |st| {
        st.managed_served >= 2
    })
    .await;

    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");
    let ended = tokio::time::timeout(BUDGET, watch).await;
    assert!(
        matches!(ended, Ok(Ok(Ok(ListenEnd::DaemonExited)))),
        "{refused} refused: the watch did not end on bluetoothd's exit ({ended:?})"
    );
    drop(held);
    println!("{CHILD_OK} {}", test_name(test));
}

/// Install every top-level rule of the fold's but `refused` on the shell's
/// own connection, with the builders `event_loop` uses, and hold them.
async fn hold_every_rule_but(refused: &str) -> Vec<hytte_bus::SignalSubscription> {
    let mut held = Vec::new();
    for rule in ["InterfacesAdded", "InterfacesRemoved", "adapter"] {
        if rule == refused {
            continue;
        }
        let sub = if rule == "adapter" {
            super::props_changed_signal(ADAPTER)
        } else {
            super::object_manager_signal(rule)
        };
        tokio::time::timeout(BUDGET, sub.subscribed())
            .await
            .expect("a rule that must land landed");
        held.push(sub);
    }
    held
}

/// Show that every top-level rule but `refused` delivers to the fold: one
/// emission of each, repeated until it shows in what the fold publishes.
async fn probe_every_rule_but(
    refused: &str,
    fake: &FakeBluez,
    adapter_m: &Mutable<Option<super::Adapter>>,
    devices_m: &Mutable<Vec<Device>>,
) {
    const NEW: &str = "/org/bluez/hci0/dev_20_00_00_00_00_00";
    const GONE: &str = "/org/bluez/hci0/dev_10_00_00_00_00_00";
    let fk = fake;
    let new_device = device("20:00:00:00:00:00", "New", false, None);
    let new_device = &new_device;

    for rule in ["InterfacesAdded", "InterfacesRemoved", "adapter"] {
        match rule {
            r if r == refused => {}
            "adapter" => {
                until_seen(
                    "the adapter's PropertiesChanged",
                    move || async move {
                        let invalidated: Vec<String> = Vec::new();
                        let _ = fk
                            .conn
                            .emit_signal(
                                None::<zbus::names::BusName<'_>>,
                                ADAPTER,
                                "org.freedesktop.DBus.Properties",
                                "PropertiesChanged",
                                &(
                                    "org.bluez.Adapter1",
                                    HashMap::from([("Powered".to_owned(), v(false))]),
                                    invalidated,
                                ),
                            )
                            .await;
                    },
                    || {
                        adapter_m
                            .get_cloned()
                            .is_some_and(|a: super::Adapter| !a.powered)
                    },
                )
                .await;
            }
            "InterfacesAdded" => {
                until_seen(
                    "an InterfacesAdded",
                    move || fk.emit_added(NEW, new_device),
                    || devices_m.get_cloned().iter().any(|d| d.path == NEW),
                )
                .await;
            }
            _ => {
                until_seen(
                    "an InterfacesRemoved",
                    move || async move {
                        let path = zbus::ObjectPath::try_from(GONE).expect("a path");
                        let _ = fk
                            .conn
                            .emit_signal(
                                None::<zbus::names::BusName<'_>>,
                                "/",
                                "org.freedesktop.DBus.ObjectManager",
                                "InterfacesRemoved",
                                &(path, vec!["org.bluez.Device1"]),
                            )
                            .await;
                    },
                    || !devices_m.get_cloned().iter().any(|d| d.path == GONE),
                )
                .await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn r5_refused_interfaces_added() {
    r5_with_refused("r5_refused_interfaces_added", "InterfacesAdded").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn r5_refused_interfaces_removed() {
    r5_with_refused("r5_refused_interfaces_removed", "InterfacesRemoved").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn r5_refused_adapter_properties() {
    r5_with_refused("r5_refused_adapter_properties", "adapter").await;
}

// ── R6: bluetoothd stopped between the wait and the next snapshot ───────────

/// A watch after the wait sends its snapshot without starting bluetoothd
/// (#1651 review). bluetoothd stopped after `wait_for_bluez` saw its owner,
/// before the next `listen`'s `GetManagedObjects`, stays stopped, and the
/// watch ends `NotRunning`, which sends the supervised loop back to
/// `wait_for_bluez`. Nothing is published.
///
/// The positive control is the same snapshot sent plain
/// ([`plain_managed_objects`]): the broker counts its start, so the zero
/// before it is a zero.
///
/// **Falsification:** drop `no_auto_start()` from `managed_objects_call` and
/// bluetoothd is started; read its refusal as any other failure (drop
/// `listen`'s no-owner arm) and the watch ends with an error instead.
#[tokio::test(flavor = "multi_thread")]
async fn r6_a_later_watchs_snapshot_never_starts_bluetoothd() {
    const TEST: &str = "r6_a_later_watchs_snapshot_never_starts_bluetoothd";
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                activatable: true,
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let fake = fake_bluez(&address, adapter_with_devices(4)).await;
    tokio::time::timeout(BUDGET, super::wait_for_bluez(Duration::ZERO))
        .await
        .expect("the wait saw bluez's owner");
    // bluetoothd is stopped right after.
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");

    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let store = Arc::new(tokio::sync::RwLock::new(String::new()));
    let later = tokio::time::timeout(BUDGET, listen(&adapter_m, &devices_m, &store))
        .await
        .expect("the later watch ended");
    assert_eq!(
        activations(),
        0,
        "a later watch's snapshot started bluetoothd ({later:?})"
    );
    assert!(
        matches!(later, Ok(ListenEnd::NotRunning)),
        "a later watch's refused snapshot did not read as bluetoothd gone: {later:?}"
    );
    assert!(
        adapter_m.get_cloned().is_none() && devices_m.get_cloned().is_empty(),
        "a watch with no snapshot published something"
    );

    // The control: the same snapshot, sent plain, starts it.
    let plain = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain snapshot starts bluetoothd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── R7: the shell's first watch, with bluetoothd not running (#1652) ────────

/// The shell's first watch does not start a bluetoothd that is not running,
/// and a bluetoothd that starts later is still picked up (#1652). Until
/// #1652 that first snapshot was sent plain, so a bluetoothd stopped before
/// the shell started came back with it.
///
/// `org.bluez` has never had an owner here. The first `listen` is refused by
/// the bus, starts nothing, publishes nothing and ends `NotRunning`. The
/// supervised loop in `mod.rs` waits for an owner after every end of a watch,
/// this one included, so the test takes that step next: bluetoothd starts
/// while `wait_for_bluez` waits, the wait sees its owner, and the next
/// `listen` publishes its snapshot. Nothing is started on the way. The
/// positive control is the same snapshot sent plain
/// ([`plain_managed_objects`]): the broker counts its start.
///
/// **Falsification:** drop `no_auto_start()` from `managed_objects_call` and
/// the first watch starts bluetoothd: one activation, and the watch ends with
/// the activation's error; drop `listen`'s no-owner arm and the first watch
/// ends with an error instead of `NotRunning`.
#[tokio::test(flavor = "multi_thread")]
async fn r7_the_first_watch_never_starts_bluetoothd_and_waits_for_it() {
    const TEST: &str = "r7_the_first_watch_never_starts_bluetoothd_and_waits_for_it";
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                activatable: true,
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let store = Arc::new(tokio::sync::RwLock::new(String::new()));
    let first = tokio::time::timeout(BUDGET, listen(&adapter_m, &devices_m, &store))
        .await
        .expect("the first watch ended");
    assert_eq!(
        activations(),
        0,
        "the shell's first snapshot started bluetoothd ({first:?})"
    );
    assert!(
        matches!(first, Ok(ListenEnd::NotRunning)),
        "the first watch's refused snapshot did not read as bluetoothd not running: {first:?}"
    );
    assert!(
        adapter_m.get_cloned().is_none() && devices_m.get_cloned().is_empty(),
        "a watch with no snapshot published something"
    );

    // The supervised loop's next step: wait for an owner. bluetoothd starts
    // while it waits.
    let wait = tokio::spawn(super::wait_for_bluez(Duration::ZERO));
    let fake = fake_bluez(&address, adapter_with_devices(4)).await;
    tokio::time::timeout(BUDGET, wait)
        .await
        .expect("the wait saw the new bluetoothd")
        .expect("the wait did not panic");
    let watch = spawn_listen(&adapter_m, &devices_m);
    wait_published(&devices_m, 4).await;
    assert!(
        adapter_m.get_cloned().is_some(),
        "the watch after the wait published no adapter"
    );
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");
    let ended = tokio::time::timeout(BUDGET, watch)
        .await
        .expect("the watch ended")
        .expect("listen did not panic");
    assert!(
        matches!(ended, Ok(ListenEnd::DaemonExited)),
        "bluetoothd left but the watch did not end on it: {ended:?}"
    );
    assert_eq!(activations(), 0, "nothing was started on the way");

    let plain = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain snapshot starts bluetoothd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── R8: the supervised loop's owner wait (#1680) ────────────────────────────

/// Every method call the broker routes from now on, as `"<destination>
/// <member>"`, with the call's argument appended when it is one string
/// (`NameHasOwner`'s name): a `BecomeMonitor` connection. A monitor sees a
/// call to a name nobody owns as well, which the scripted bluez cannot: the
/// bus answers that one itself.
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

/// How many `info!` lines `captured` holds that contain `line`.
fn info_lines(captured: &hytte_config::test_support::Captured, line: &str) -> usize {
    captured
        .messages_at(tracing::Level::INFO)
        .iter()
        .filter(|m| m.contains(line))
        .count()
}

/// Wait until `captured` holds an `info!` line containing `line`.
async fn wait_said(captured: &hytte_config::test_support::Captured, line: &str) {
    let said = tokio::time::timeout(BUDGET, async {
        while info_lines(captured, line) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        said.is_ok(),
        "the loop never said {line:?}: {:?}",
        captured.messages_at(tracing::Level::INFO)
    );
}

/// The production supervised loop (`watch_devices` in `mod.rs`), from a
/// cold start with bluetoothd stopped. Its first watch is refused and starts
/// nothing, and the loop then waits for `org.bluez` to have an owner,
/// asking the bus, rather than sending bluez another snapshot on a timer. A
/// bluetoothd that starts during the wait is picked up and its devices
/// published (#1680 item 4).
///
/// The #1679 review replaced that wait (`wait_for_bluez`) with a sleep of
/// the same delay and every test stayed green: `r7` calls `wait_for_bluez`
/// itself rather than through the loop. Here the monitor reads what the
/// loop sends: the first snapshot, then the wait's `NameHasOwner` about
/// `org.bluez`. Replaced by a sleep, the loop's next call is a second
/// snapshot, and the bus is never asked.
///
/// What the loop says while it waits is pinned too (#1688): the cold start's
/// wait is for a bluetoothd "to start", since there is none it has seen
/// (#1680 item 5), and the wait after the bluetoothd it watched leaves is
/// for one "to return", the line `docs/live-verify.md` quotes. The loop's
/// own log lines are captured by running it under the capture's dispatcher
/// (`WithSubscriber`), on whichever worker thread polls it.
///
/// **Falsification:** replace `wait_for_bluez(delay)` in `watch_devices`
/// with `tokio::time::sleep(delay)` and a second snapshot follows the first
/// where the wait's question should; log "waiting for bluetoothd to return"
/// on the `NotRunning` arm too (the line before #1680 item 5) and the cold
/// start's line is wrong; log "to start" on the `DaemonExited` arm and the
/// exit's is.
#[tokio::test(flavor = "multi_thread")]
async fn r8_the_supervised_loop_waits_for_bluetoothd_and_does_not_poll() {
    use tracing::instrument::WithSubscriber;
    const TEST: &str = "r8_the_supervised_loop_waits_for_bluetoothd_and_does_not_poll";
    const SNAPSHOT: &str = "org.bluez GetManagedObjects";
    const ASK: &str = "org.freedesktop.DBus NameHasOwner org.bluez";
    const TO_START: &str = "bluetoothd is not running; waiting for it to start";
    const TO_RETURN: &str = "waiting for bluetoothd to return";
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                activatable: true,
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let seen = monitor(&address).await;
    let (captured, _guard) = hytte_config::test_support::capture();
    let said = |line: &str| info_lines(&captured, line);
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let supervised = {
        let (adapter_m, devices_m) = (adapter_m.clone(), devices_m.clone());
        tokio::spawn(
            async move {
                let store = Arc::new(tokio::sync::RwLock::new(String::new()));
                super::super::watch_devices(&adapter_m, &devices_m, &store).await;
            }
            .with_subscriber(tracing::Dispatch::new(captured.clone())),
        )
    };

    // The loop's first two calls about bluetoothd.
    let about_bluez = || {
        seen.lock()
            .expect("seen")
            .iter()
            .filter(|c| c.as_str() == SNAPSHOT || c.as_str() == ASK)
            .cloned()
            .collect::<Vec<_>>()
    };
    let two = tokio::time::timeout(BUDGET, async {
        loop {
            let calls = about_bluez();
            if calls.len() >= 2 {
                return calls;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| about_bluez());
    assert_eq!(
        two.get(..2),
        Some(&[SNAPSHOT.to_owned(), ASK.to_owned()][..]),
        "after the refused first watch the loop did not wait for bluetoothd: {two:?}"
    );
    assert_eq!(activations(), 0, "the first watch started bluetoothd");
    assert!(
        adapter_m.get_cloned().is_none() && devices_m.get_cloned().is_empty(),
        "a watch with no snapshot published something"
    );
    // The line comes before the wait's question, which the monitor has seen.
    assert_eq!(
        (said(TO_START), said(TO_RETURN)),
        (1, 0),
        "the cold start's wait was not for a bluetoothd to start: {:?}",
        captured.messages_at(tracing::Level::INFO)
    );

    // bluetoothd starts while the loop waits.
    let fake = fake_bluez(&address, adapter_with_devices(4)).await;
    wait_published(&devices_m, 4).await;
    assert!(
        adapter_m.get_cloned().is_some(),
        "the watch after the wait published no adapter"
    );
    assert_eq!(activations(), 0, "nothing was started on the way");

    // The bluetoothd it watched leaves: the loop waits for it to return.
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");
    wait_said(&captured, TO_RETURN).await;
    assert_eq!(
        said(TO_START),
        1,
        "an exit was logged as a cold start: {:?}",
        captured.messages_at(tracing::Level::INFO)
    );
    assert_eq!(activations(), 0, "the exit started bluetoothd");

    supervised.abort();
    let plain = plain_managed_objects().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain snapshot starts bluetoothd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── R9–R11: the owner rule refused (#1736) ──────────────────────────────────

/// The match rules a watch of [`adapter_with_devices`]`(2)` holds on the
/// shell's connection, which R9 and R10 make the broker's per-connection
/// limit, so the first connection has room for every one of them:
///
/// - `listen`'s owner rule, `NameOwnerChanged` on the bus itself: one rule
///   (the probe the tests hold is the same rule, which zbus sends once);
/// - zbus's own `NameOwnerChanged(arg0=org.bluez)`, which it adds ahead of a
///   subscription to a well-known name to follow its owner, and shares
///   between every subscription to `org.bluez`: one;
/// - the fold's three top-level rules, and one per device: five.
///
/// `hytte-bus`'s `tests/rule_lost.rs` measured the per-name costs. The fake
/// bluetoothd has its own connection, and so its own room.
const WATCH_RULES: u32 = 7;

/// Upper bound on a refused rule landing once the broker has room. The
/// subscription task retries on `hytte-bus`'s ramp, whose ceiling is 30 s, so
/// the attempt that lands can come that long after the room does; [`BUDGET`]
/// on top of it is the guard.
const LANDING: Duration = Duration::from_secs(30).saturating_add(BUDGET);

/// Spend `conn`'s last free match rule on a filler, and check a second rule
/// is refused, as `hytte-bus`'s `tests/rule_lost.rs` does: a rule with a
/// member nothing emits, distinct from any the shell adds, since zbus sends
/// one `AddMatch` per distinct rule per connection. That the filler lands is
/// how a test knows `conn` held exactly the rules put on it; that the second
/// is refused, that the broker enforces the limit.
async fn use_up_quota(conn: &zbus::Connection) -> zbus::MessageStream {
    let rule = |member: &str| {
        format!("type='signal',interface='mov.vibec0re.test.Filler',member='{member}'")
    };
    let filler = zbus::MessageStream::for_match_rule(rule("Filler").as_str(), conn, None)
        .await
        .unwrap_or_else(|e| {
            panic!(
                "the filler was refused ({e}): the replacement connection holds more rules than \
                 were put on it"
            )
        });
    assert!(
        zbus::MessageStream::for_match_rule(rule("Overflow").as_str(), conn, None)
            .await
            .is_err(),
        "a second rule was accepted, so the broker is not enforcing the limit"
    );
    filler
}

/// Put every rule the watch holds but its owner rule on `conn`, built as
/// `hytte-bus` builds them (`Proxy::new_owned` + `receive_signal`), so the
/// `MatchRule`s are equal and zbus counts the watch's own copies against
/// these instead of sending `AddMatch` for them: zbus's
/// `NameOwnerChanged(arg0=org.bluez)`, the fold's three top-level rules and
/// one per device.
///
/// Each stream is drained on a task of its own for the rest of the test. A
/// rule's stream shares one channel with every other copy of the rule on
/// the connection, and zbus's reader waits on a full one, so a copy nobody
/// reads would end up stalling the connection the watch reads too.
async fn hold_every_rule_but_the_owners(
    conn: &zbus::Connection,
    devices: &[String],
) -> Vec<tokio::task::JoinHandle<()>> {
    const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    let mut rules = vec![
        ("/".to_owned(), OBJECT_MANAGER, "InterfacesAdded"),
        ("/".to_owned(), OBJECT_MANAGER, "InterfacesRemoved"),
        (ADAPTER.to_owned(), PROPERTIES, "PropertiesChanged"),
    ];
    rules.extend(
        devices
            .iter()
            .map(|path| (path.clone(), PROPERTIES, "PropertiesChanged")),
    );
    let mut held = Vec::new();
    for (path, iface, member) in rules {
        let proxy = zbus::Proxy::new_owned(
            conn.clone(),
            "org.bluez".to_owned(),
            path.clone(),
            iface.to_owned(),
        )
        .await
        .expect("a proxy on the replacement connection");
        let mut stream = proxy
            .receive_signal(member.to_owned())
            .await
            .unwrap_or_else(|e| panic!("{member} at {path} was refused on the replacement: {e}"));
        held.push(tokio::spawn(async move {
            while stream.next().await.is_some() {}
        }));
    }
    held
}

/// What a reconnect onto a connection without room for the owner rule
/// leaves the test holding ([`reconnect_without_room_for_the_owner_rule`]).
struct NoRoom {
    /// The drainers of the rules put on the replacement for the watch.
    held: Vec<tokio::task::JoinHandle<()>>,
    /// The rule that spends the replacement's last free one. Dropped with
    /// `zbus::AsyncDrop`, it gives the room back.
    filler: zbus::MessageStream,
}

/// The watch has every rule in on the shell's first connection: its
/// handshake's resync and both devices' re-reads are served. Then the
/// reconnect: a replacement connection, built the way the supervisor builds
/// one, with every rule the watch holds but its owner rule already on it
/// ([`hold_every_rule_but_the_owners`]) and its last free rule spent
/// ([`use_up_quota`]), installed where the supervisor installs one. The
/// hook drops the pool's lock before it bumps the epoch, but the connection
/// is swapped first, so each rebuild the epoch starts finds the new
/// connection: every rule but the owner rule is already there and lands
/// with its marker, and the owner rule alone is refused (#1736).
///
/// Checked on the way: `probe`, a subscription to the owner rule, reads the
/// rule as gone; the adapter's rule delivers on the new connection, so the
/// refusal is the owner rule's alone; and the fold's first re-check has
/// re-synced, about `BLUEZ_RECHECK` after the reconnect and well after the
/// re-syncs its markers asked for, with the owner rule still out.
async fn reconnect_without_room_for_the_owner_rule(
    address: &str,
    fake: &FakeBluez,
    probe: &hytte_bus::SignalSubscription,
    adapter_m: &Mutable<Option<super::Adapter>>,
) -> NoRoom {
    let devices: Vec<String> = fake
        .state
        .lock()
        .expect("fake state")
        .objects
        .keys()
        .filter(|path| path.as_str() != ADAPTER)
        .cloned()
        .collect();
    fake.wait_for("the handshake's resync and every device's re-read", |st| {
        st.managed_served >= 2 && st.get_all.len() >= devices.len()
    })
    .await;
    tokio::time::timeout(BUDGET, probe.subscribed())
        .await
        .expect("the broker installs the owner rule on the first connection");

    let replacement = hytte_bus::test_support::connect(address)
        .await
        .expect("build the replacement connection");
    let held = hold_every_rule_but_the_owners(&replacement, &devices).await;
    let filler = use_up_quota(&replacement).await;
    let swapped = std::time::Instant::now();
    hytte_bus::test_support::pooled(hytte_bus::BusKind::System)
        .install_fresh_connection_for_test(replacement)
        .await;
    tokio::time::timeout(BUDGET, probe.unsubscribed())
        .await
        .expect("the owner rule never read as gone after the reconnect");

    // The adapter's rule is back on the new connection.
    let fk = fake;
    until_seen(
        "the adapter's PropertiesChanged on the new connection",
        move || async move {
            let invalidated: Vec<String> = Vec::new();
            let _ = fk
                .conn
                .emit_signal(
                    None::<zbus::names::BusName<'_>>,
                    ADAPTER,
                    "org.freedesktop.DBus.Properties",
                    "PropertiesChanged",
                    &(
                        "org.bluez.Adapter1",
                        HashMap::from([("Powered".to_owned(), v(false))]),
                        invalidated,
                    ),
                )
                .await;
        },
        || {
            adapter_m
                .get_cloned()
                .is_some_and(|a: super::Adapter| !a.powered)
        },
    )
    .await;

    // The first re-check's re-sync.
    fake.wait_for("the first re-check's re-sync", |st| {
        st.managed_at
            .iter()
            .any(|at| *at >= swapped + super::BLUEZ_RECHECK / 2)
    })
    .await;
    assert!(
        !probe.is_subscribed(),
        "the broker installed the owner rule on the new connection, so this test shows nothing"
    );
    NoRoom { held, filler }
}

/// Run the production `listen` on its own task, its log lines captured into
/// `captured` (`WithSubscriber`, on whichever worker thread polls it).
fn spawn_listen_logged(
    adapter: &Mutable<Option<super::Adapter>>,
    devices: &Mutable<Vec<Device>>,
    captured: &hytte_config::test_support::Captured,
) -> tokio::task::JoinHandle<Result<ListenEnd, anyhow::Error>> {
    use tracing::instrument::WithSubscriber;
    let (adapter, devices) = (adapter.clone(), devices.clone());
    tokio::spawn(
        async move {
            let store = Arc::new(tokio::sync::RwLock::new(String::new()));
            listen(&adapter, &devices, &store).await
        }
        .with_subscriber(tracing::Dispatch::new(captured.clone())),
    )
}

/// How each "bluetoothd exited" line `captured` holds came: `Some("re-check")`
/// from the fold's re-check, `None` from the owner stream's `Lost`.
fn exits(captured: &hytte_config::test_support::Captured) -> Vec<Option<String>> {
    captured
        .events()
        .into_iter()
        .filter(|e| {
            e.level == tracing::Level::INFO
                && e.message
                    .contains("bluetoothd exited (org.bluez has no owner)")
        })
        .map(|e| e.fields.get("via").cloned())
        .collect()
}

/// A reconnect of the shell's own connection that costs the watch its owner
/// rule, and a bus that refuses it on the new connection while it takes
/// every other rule the watch holds: bluetoothd exiting then sends the watch
/// no owner change and no marker, and the watch sees it at its next
/// re-check, by asking the bus who owns `org.bluez` (#1736). Until #1736
/// nothing asked, and the dead daemon's devices stayed on screen for the
/// session.
///
/// How the broker refuses the owner rule alone:
/// [`reconnect_without_room_for_the_owner_rule`].
///
/// **Falsification:** drop the fold's loss arm, or its re-check, and the
/// watch never ends; ignore the re-check's "no owner" and it never ends
/// either.
#[tokio::test(flavor = "multi_thread")]
async fn r9_an_owner_rule_lost_on_a_reconnect_still_sees_bluetoothd_exit() {
    const TEST: &str = "r9_an_owner_rule_lost_on_a_reconnect_still_sees_bluetoothd_exit";
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                match_limit: Some(WATCH_RULES),
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let (captured, _guard) = hytte_config::test_support::capture();
    let fake = fake_bluez(&address, adapter_with_devices(2)).await;
    let probe = super::name_owner_changed();
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let watch = spawn_listen_logged(&adapter_m, &devices_m, &captured);
    let no_room =
        reconnect_without_room_for_the_owner_rule(&address, &fake, &probe, &adapter_m).await;

    // bluetoothd exits.
    let released = std::time::Instant::now();
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");
    let ended = tokio::time::timeout(BUDGET, watch).await;
    let took = released.elapsed();
    assert!(
        matches!(ended, Ok(Ok(Ok(ListenEnd::DaemonExited)))),
        "bluetoothd left with the owner rule out, and the watch did not end on it ({ended:?})"
    );
    assert!(
        took < super::BLUEZ_RECHECK + Duration::from_secs(5),
        "the exit was seen {took:?} after it: not at the next re-check"
    );
    assert_eq!(
        exits(&captured),
        [Some("re-check".to_owned())],
        "the exit, said once, by the re-check"
    );
    assert!(
        !probe.is_subscribed(),
        "the owner rule landed meanwhile, so this test shows nothing"
    );
    drop(no_room);
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The same reconnect, and bluetoothd changing hands while the owner rule is
/// out: the next re-check finds another owner and re-syncs, and the list
/// follows the new daemon's devices (#1736). Then the broker has room again:
/// the owner rule lands behind its marker, the watch stops re-checking, and
/// bluetoothd exiting reaches it through the rule.
///
/// The new bluetoothd queues for `org.bluez` before the old one lets go
/// ([`FakeBluez::take_name_bare`]), so the name changes hands with no moment
/// in between without an owner that a re-check could land in. Its devices
/// are the old one's, at the same paths, under other names: a list that
/// shows those names was read from it.
///
/// **Falsification:** ask whether `org.bluez` has an owner instead of who it
/// is, or ignore an answer naming another owner, and the list keeps the old
/// daemon's names; stay on the timer once the rule is back and the exit is
/// said by the re-check.
#[tokio::test(flavor = "multi_thread")]
async fn r10_an_owner_rule_lost_on_a_reconnect_still_sees_bluetoothd_change_hands() {
    const TEST: &str = "r10_an_owner_rule_lost_on_a_reconnect_still_sees_bluetoothd_change_hands";
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                match_limit: Some(WATCH_RULES),
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let (captured, _guard) = hytte_config::test_support::capture();
    let fake = fake_bluez(&address, adapter_with_devices(2)).await;
    let probe = super::name_owner_changed();
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let watch = spawn_listen_logged(&adapter_m, &devices_m, &captured);
    let no_room =
        reconnect_without_room_for_the_owner_rule(&address, &fake, &probe, &adapter_m).await;

    // bluetoothd changes hands.
    let next = serve_bluez(&address, adapter_with_named_devices(2, "Renamed")).await;
    assert_eq!(
        next.take_name_bare().await,
        IN_QUEUE,
        "the next bluetoothd queues for the name"
    );
    let changed = std::time::Instant::now();
    fake.conn
        .release_name("org.bluez")
        .await
        .expect("release org.bluez");
    let followed = wait_rows(
        &devices_m,
        &[("Renamed 00", false, None), ("Renamed 01", false, None)],
    )
    .await;
    let took = changed.elapsed();
    assert!(
        followed.is_ok(),
        "the list never followed the new bluetoothd: last published {followed:?}"
    );
    assert!(
        took < super::BLUEZ_RECHECK + Duration::from_secs(5),
        "the change of hands was seen {took:?} after it: not at the next re-check"
    );
    assert!(
        !probe.is_subscribed(),
        "the owner rule landed meanwhile, so the change may have come through it"
    );
    assert!(!watch.is_finished(), "the watch ended: {:?}", watch.await);

    // The broker has room again: the rule lands behind its marker, and the
    // watch reads it in again.
    tokio::time::timeout(BUDGET, zbus::AsyncDrop::async_drop(no_room.filler))
        .await
        .expect("the filler's RemoveMatch");
    let back = tokio::time::timeout(LANDING, async {
        while !captured.events().iter().any(|e| {
            e.message
                .contains("installed the NameOwnerChanged rule again")
        }) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        back.is_ok(),
        "the watch never read the owner rule as back once the broker had room"
    );

    // bluetoothd exits, through the rule.
    next.release_name_bare().await;
    let ended = tokio::time::timeout(BUDGET, watch).await;
    assert!(
        matches!(ended, Ok(Ok(Ok(ListenEnd::DaemonExited)))),
        "bluetoothd left with the owner rule back, and the watch did not end on it ({ended:?})"
    );
    assert_eq!(
        exits(&captured),
        [None],
        "the exit, said once, by the owner stream"
    );
    drop(no_room.held);
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// A bus that refuses the owner rule from the start (a limit of 0, every rule
/// refused): the supervised loop's wait for bluetoothd and the watch's
/// snapshot each go out past their first wait's `BLUEZ_RECHECK` deadline,
/// the running bluetoothd's devices are published, and its exit is seen at a
/// re-check (#1736). Until #1736 both first waits had no deadline: on such a
/// bus `wait_for_bluez` never returned, and a `listen` reached any other way
/// never published anything.
///
/// The release waits for the fold's first re-check to have re-synced: every
/// read before it (the snapshot, `arm_once_subscribed`'s overdue resync and
/// that re-sync) has then been served, so the only thing left to see the
/// exit is the next re-check.
///
/// **Falsification:** drop `wait_for_bluez_with`'s `OwnerRule` and the wait
/// never returns; drop `listen`'s and nothing is published; drop the fold's
/// re-check and the watch never ends.
#[tokio::test(flavor = "multi_thread")]
async fn r11_a_bus_that_refuses_the_owner_rule_from_the_start_is_watched_on_the_timer() {
    const TEST: &str =
        "r11_a_bus_that_refuses_the_owner_rule_from_the_start_is_watched_on_the_timer";
    let Some(address) = in_child(TEST) else {
        return run_in_child(
            TEST,
            BrokerConfig {
                match_limit: Some(0),
                ..BrokerConfig::default()
            },
        )
        .await;
    };
    let (captured, _guard) = hytte_config::test_support::capture();
    let fake = serve_bluez(&address, adapter_with_devices(2)).await;
    assert_eq!(
        fake.take_name_bare().await,
        PRIMARY_OWNER,
        "the scripted bluez owns org.bluez"
    );
    let probe = super::name_owner_changed();

    // The supervised loop's wait for bluetoothd.
    let started = std::time::Instant::now();
    tokio::time::timeout(BUDGET, super::wait_for_bluez(Duration::ZERO))
        .await
        .expect("the wait never asked without the owner rule");
    let waited = started.elapsed();
    assert!(
        waited >= super::BLUEZ_RECHECK.saturating_sub(Duration::from_millis(100)),
        "the wait asked after {waited:?}, so it did not wait for the rule: this test shows nothing"
    );

    // Then the watch.
    let adapter_m = Mutable::new(None);
    let devices_m = Mutable::new(Vec::new());
    let watch = spawn_listen_logged(&adapter_m, &devices_m, &captured);
    wait_published(&devices_m, 2).await;
    fake.wait_for("the fold's first re-check's re-sync", |st| {
        st.managed_served >= 3
    })
    .await;
    assert!(
        !probe.is_subscribed(),
        "the broker installed the owner rule, so this test shows nothing"
    );

    // bluetoothd exits.
    let released = std::time::Instant::now();
    fake.release_name_bare().await;
    let ended = tokio::time::timeout(BUDGET, watch).await;
    let took = released.elapsed();
    assert!(
        matches!(ended, Ok(Ok(Ok(ListenEnd::DaemonExited)))),
        "bluetoothd left on a bus that refuses the owner rule, and the watch did not end on it \
         ({ended:?})"
    );
    assert!(
        took < super::BLUEZ_RECHECK + Duration::from_secs(5),
        "the exit was seen {took:?} after it: not at the next re-check"
    );
    assert_eq!(exits(&captured), [Some("re-check".to_owned())]);
    println!("{CHILD_OK} {}", test_name(TEST));
}

//! The history poll against a real `dbus-daemon` and a scripted `UPower`
//! (#1662): the production [`poll_with`] → [`super::fetch`] →
//! [`super::assemble`] path, with only the bus and the cadence swapped.
//!
//! The scripted `UPower` is a `#[zbus::interface]` per object, so its
//! properties are served by zbus's own `org.freedesktop.DBus.Properties`, the
//! way `UPower`'s `GDBus` skeletons serve theirs. It lists `DisplayDevice` in
//! `EnumerateDevices`, which upower 1.91.5 does not (`up_daemon_enumerate_devices`
//! walks `power_devices` only), so a filter that let the display device
//! through would be asked here. Its `GetHistory` answers newest first and
//! refuses a device without history with upower's own message
//! (`src/up-device.c:657-662`). It can also give up its name half way through
//! a pass ([`Leave`]), the way a `systemctl restart upower` lands between two
//! of the poll's calls.
//!
//! Nothing here reaches the host's buses: the poll's calls go through a
//! `SharedConnection` built on this test's broker. The broker is a session-type
//! config (no policy beyond "allow"), so the scripted daemon can own
//! `org.freedesktop.UPower` without root. One broker can also D-Bus-activate
//! `org.freedesktop.UPower`, counting every start ([`broker`]), which is what
//! the system bus does with a call to a stopped `UPower` (#1652).
//!
//! Run with:
//!
//! ```sh
//! cargo test -p hytte-services --features system-tests --lib upower::history::real_bus
//! ```

use super::{BatteryHistory, HistoryRow, poll_with};
use crate::upower::{DISPLAY_DEVICE_PATH, MANAGER_PATH, UPOWER_NAME};
use futures_signals::signal::Mutable;
use hytte_bus::test_support::{self, SharedConnection};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use zbus::OwnedObjectPath;
use zbus::connection::Builder;

/// Upper bound on any one wait. A liveness guard, not a latency assertion:
/// the same number as this crate's other broker tests.
const BUDGET: Duration = Duration::from_secs(30);

/// The test's poll and retry cadence: fast enough that every step below waits
/// on a pass, not on the minute production waits.
const FAST: Duration = Duration::from_millis(50);

const BAT0: &str = "/org/freedesktop/UPower/devices/battery_BAT0";
const BAT1: &str = "/org/freedesktop/UPower/devices/battery_BAT1";
const AC: &str = "/org/freedesktop/UPower/devices/line_power_AC";
const MOUSE: &str = "/org/freedesktop/UPower/devices/mouse_hidpp_battery_0";

/// `UpDeviceState`s and `UpDeviceKind`s, as the wire carries them.
const UNKNOWN: u32 = 0;
const DISCHARGING: u32 = 2;
const FULL: u32 = 4;
const KIND_LINE_POWER: u32 = 1;
const KIND_BATTERY: u32 = 2;

// ── The broker ─────────────────────────────────────────────────────────────

/// Kills the spawned `dbus-daemon` on drop (see `wifi::nm_agent`).
struct BusGuard {
    child: Option<Child>,
    _tmp: TempDir,
    address: String,
}

impl Drop for BusGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            tokio::task::block_in_place(|| {
                let handle = tokio::runtime::Handle::current();
                let _ = handle.block_on(child.wait());
            });
        }
    }
}

/// Spawn a fresh `dbus-daemon` and return a guard that kills it on drop.
/// Replicates `hytte-bus/tests/common/mod.rs::ephemeral_bus` (a crate's
/// test-only module cannot be imported across crates).
///
/// With `activatable`, the broker also has an activation file for
/// `org.freedesktop.UPower` whose `Exec` appends a line to the returned file
/// and exits 1: the bus counts every start, and the name stays unowned
/// (`bluetooth::devices::real_bus`'s shape, #1651).
async fn broker(activatable: bool) -> (BusGuard, PathBuf) {
    let tmp = TempDir::new().expect("create tempdir for dbus-daemon");
    let socket: PathBuf = tmp.path().join("bus");
    let address = format!("unix:path={}", socket.display());
    let activations = tmp.path().join("activations");
    let servicedir = if activatable {
        let services = tmp.path().join("services");
        std::fs::create_dir(&services).expect("create the service directory");
        std::fs::write(
            services.join(format!("{UPOWER_NAME}.service")),
            format!(
                "[D-BUS Service]\nName={UPOWER_NAME}\nExec=/bin/sh -c \"echo activated >> {}; exit 1\"\n",
                activations.display()
            ),
        )
        .expect("write the activation file");
        format!("<servicedir>{}</servicedir>", services.display())
    } else {
        String::new()
    };
    let config = tmp.path().join("session.conf");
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
    .expect("write dbus-daemon config");
    let mut child = Command::new("dbus-daemon")
        .arg("--config-file")
        .arg(&config)
        .arg("--print-address=1")
        .arg("--nofork")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn dbus-daemon — install package `dbus` if missing");
    let stdout = child.stdout.take().expect("dbus-daemon stdout");
    let printed = tokio::time::timeout(BUDGET, BufReader::new(stdout).lines().next_line())
        .await
        .expect("dbus-daemon address timeout")
        .expect("dbus-daemon read address")
        .expect("dbus-daemon closed stdout");
    assert!(printed.contains("unix:path="), "{printed}");
    (
        BusGuard {
            child: Some(child),
            _tmp: tmp,
            address,
        },
        activations,
    )
}

/// The shell's side of `bus`: a production-shaped connection, as the poll's
/// `SharedConnection`.
async fn shell(bus: &BusGuard) -> SharedConnection {
    SharedConnection::for_test_system(
        test_support::connect(&bus.address)
            .await
            .expect("the shell's connection"),
    )
}

// ── A scripted UPower ──────────────────────────────────────────────────────

/// Every `GetHistory` the scripted daemon answered or refused:
/// `(path, type, timespan, resolution)`.
type Asked = Arc<Mutex<Vec<(String, String, u32, u32)>>>;

/// Set to make the scripted daemon give up `org.freedesktop.UPower` when it is
/// next asked BAT0's charge history, before it answers: a daemon that exits
/// between two of a pass's calls. It clears itself.
type Leave = Arc<AtomicBool>;

struct FakeManager {
    devices: Vec<OwnedObjectPath>,
}

#[zbus::interface(name = "org.freedesktop.UPower")]
impl FakeManager {
    fn enumerate_devices(&self) -> Vec<OwnedObjectPath> {
        self.devices.clone()
    }
}

struct FakeDevice {
    path: &'static str,
    kind: u32,
    power_supply: bool,
    has_history: bool,
    /// `None` refuses that series the way upower refuses a device whose
    /// history it has not got.
    charge: Option<Vec<HistoryRow>>,
    rate: Option<Vec<HistoryRow>>,
    /// The live `Percentage` property.
    percentage: f64,
    /// The `NativePath` property: the kernel's name for the device.
    native_path: &'static str,
    asked: Asked,
    leave: Leave,
}

#[zbus::interface(name = "org.freedesktop.UPower.Device")]
impl FakeDevice {
    #[zbus(property, name = "Type")]
    fn kind(&self) -> u32 {
        self.kind
    }

    #[zbus(property)]
    fn power_supply(&self) -> bool {
        self.power_supply
    }

    #[zbus(property)]
    fn has_history(&self) -> bool {
        self.has_history
    }

    #[zbus(property)]
    fn percentage(&self) -> f64 {
        self.percentage
    }

    #[zbus(property)]
    fn native_path(&self) -> String {
        self.native_path.to_owned()
    }

    async fn get_history(
        &self,
        kind: String,
        timespan: u32,
        resolution: u32,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<Vec<HistoryRow>> {
        self.asked.lock().expect("asked").push((
            self.path.to_owned(),
            kind.clone(),
            timespan,
            resolution,
        ));
        if kind == "charge" && self.leave.swap(false, Ordering::SeqCst) {
            conn.release_name(UPOWER_NAME)
                .await
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        }
        if !self.has_history {
            return Err(zbus::fdo::Error::Failed(
                "device does not support getting history".to_owned(),
            ));
        }
        let rows = match kind.as_str() {
            "charge" => self.charge.clone(),
            "rate" => self.rate.clone(),
            _ => None,
        };
        rows.ok_or_else(|| zbus::fdo::Error::Failed("device has no history".to_owned()))
    }
}

fn now() -> u32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs();
    u32::try_from(secs).expect("before 2106")
}

/// The rows upower writes for a value that sat at `value` in `state` over the
/// last `hours`: one, when it got there, since upower writes a row only when
/// the value changes (`src/up-history.c:773`, `:804`). `marker_at`, if given,
/// puts a daemon-start marker (state unknown, value 0) that many seconds ago,
/// and after it the row the restarted upower writes for the same value: its
/// last value starts at 0, so its first read writes one (`up_history_init`,
/// `src/up-history.c:948`). Newest first, as upower sends them.
fn steady(hours: u32, value: f64, state: u32, marker_at: Option<u32>) -> Vec<HistoryRow> {
    let now = now();
    let mut out: Vec<HistoryRow> = vec![(now - hours * 3_600, value, state)];
    if let Some(ago) = marker_at {
        out.push((now - ago, 0.0, UNKNOWN));
        out.push((now - ago + 1, value, state));
    }
    out.sort_by_key(|row| std::cmp::Reverse(row.0));
    out
}

/// The rows upower writes for a discharge rate that moves every five
/// minutes over the last `hours`, alternating 8.5 W (the newest) and 8.0 W:
/// one row per change, newest first; `marker_at` as for [`steady`].
fn moving_rate(hours: u32, marker_at: Option<u32>) -> Vec<HistoryRow> {
    let now = now();
    let mut out: Vec<HistoryRow> = (0..=hours * 12)
        .map(|i| {
            let watts = if i % 2 == 0 { 8.5 } else { 8.0 };
            (now - i * 300, watts, DISCHARGING)
        })
        .collect();
    if let Some(ago) = marker_at {
        out.push((now - ago, 0.0, UNKNOWN));
    }
    out.sort_by_key(|row| std::cmp::Reverse(row.0));
    out
}

/// What the scripted laptop holds: BAT0's charge `charge` %, and a restart
/// marker in it with `marker`.
struct Laptop {
    charge: f64,
    marker: bool,
}

/// Own `org.freedesktop.UPower` on `bus` with the laptop this test is about:
/// two batteries (BAT1's rate refused), the display device, the AC adapter
/// and a mouse.
async fn fake_upower(
    bus: &BusGuard,
    asked: &Asked,
    leave: &Leave,
    laptop: &Laptop,
) -> zbus::Connection {
    let path = |p: &str| OwnedObjectPath::try_from(p).expect("an object path");
    let manager = FakeManager {
        devices: vec![
            path(DISPLAY_DEVICE_PATH),
            path(BAT0),
            path(AC),
            path(MOUSE),
            path(BAT1),
        ],
    };
    // Only BAT0 can leave; the others hold a flag nobody sets.
    let device = |path, kind, power_supply, has_history, charge, rate| FakeDevice {
        path,
        kind,
        power_supply,
        has_history,
        charge,
        rate,
        percentage: 42.0,
        native_path: path.rsplit_once('_').map_or("", |(_, name)| name),
        asked: asked.clone(),
        leave: if path == BAT0 {
            leave.clone()
        } else {
            Leave::default()
        },
    };
    let marker_at = laptop.marker.then_some(1_000);
    let history = || Some(steady(3, 57.0, DISCHARGING, None));
    Builder::address(bus.address.as_str())
        .name(UPOWER_NAME)
        .serve_at(MANAGER_PATH, manager)
        .serve_at(
            DISPLAY_DEVICE_PATH,
            device(
                DISPLAY_DEVICE_PATH,
                KIND_BATTERY,
                true,
                false,
                history(),
                history(),
            ),
        )
        .serve_at(
            BAT0,
            device(
                BAT0,
                KIND_BATTERY,
                true,
                true,
                Some(steady(3, laptop.charge, DISCHARGING, marker_at)),
                Some(moving_rate(3, marker_at)),
            ),
        )
        .serve_at(AC, device(AC, KIND_LINE_POWER, true, false, None, None))
        .serve_at(
            MOUSE,
            device(MOUSE, KIND_BATTERY, false, true, history(), history()),
        )
        .serve_at(
            BAT1,
            device(
                BAT1,
                KIND_BATTERY,
                true,
                true,
                Some(steady(1, 90.0, FULL, None)),
                None,
            ),
        )
        .build()
        .await
        .expect("the scripted upower connects")
}

/// Wait until `writer` holds a history `done` accepts, and return it.
async fn wait_for(
    writer: &Mutable<BatteryHistory>,
    what: &str,
    done: impl Fn(&BatteryHistory) -> bool,
) -> BatteryHistory {
    let deadline = Instant::now() + BUDGET;
    loop {
        let history = writer.get_cloned();
        if done(&history) {
            return history;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {history:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Every flag the poll asked its cadence with, in order: `true` after a pass
/// `UPower` did not finish.
type Cadences = Arc<Mutex<Vec<bool>>>;

/// A cadence that records what it is asked and always answers [`FAST`].
fn recording(log: &Cadences) -> impl Fn(bool) -> Duration + use<> {
    let log = log.clone();
    move |failed| {
        log.lock().expect("cadences").push(failed);
        FAST
    }
}

/// Wait until the poll has asked its cadence with `true` after the first
/// `from` entries: a pass after that point failed.
async fn wait_for_a_failed_pass(log: &Cadences, from: usize) {
    let deadline = Instant::now() + BUDGET;
    while !log
        .lock()
        .expect("cadences")
        .iter()
        .skip(from)
        .any(|&failed| failed)
    {
        assert!(Instant::now() < deadline, "no pass failed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// [`fake_upower`]'s laptop as the poll should publish it: both batteries, in
/// enumeration order; the charge in percent and the rate in watts exactly as
/// the rows carry them (57.0, and 8.5 and 8.0, literals, not this crate's
/// constants); BAT1's refused rate empty while its charge draws; one time
/// axis; the draw now from the newest rate row.
fn assert_is_the_scripted_laptop(history: &BatteryHistory) {
    let paths: Vec<&str> = history.batteries.iter().map(|b| b.path.as_str()).collect();
    assert_eq!(paths, [BAT0, BAT1]);
    let (bat0, bat1) = (&history.batteries[0], &history.batteries[1]);
    // Each battery's `NativePath`, read with the pass's `GetAll`.
    assert_eq!(bat0.native_path.as_deref(), Some("BAT0"));
    assert_eq!(bat1.native_path.as_deref(), Some("BAT1"));
    let len = bat0.charge.len();
    assert!(
        (12..=13).contains(&len),
        "three hours of quarter hours: {len}"
    );
    // One charge row three hours ago: a plateau, never a gap.
    assert_eq!(bat0.charge, vec![Some(57.0); len]);
    assert_eq!(bat0.rate.len(), len);
    assert_eq!(bat0.rate_now, Some(8.5));
    assert!(
        bat0.rate
            .iter()
            .all(|r| r.is_some_and(|r| r > 0.0 && r <= 8.5)),
        "a row every five minutes while discharging, so no gap: {:?}",
        bat0.rate
    );
    // Past the first quarter hour, which the rows reach only part of, every
    // bucket is a mean of 8.5 W and 8.0 W readings.
    assert!(
        bat0.rate[1..]
            .iter()
            .all(|r| r.is_some_and(|r| (8.0..=8.5).contains(&r))),
        "{:?}",
        bat0.rate
    );
    // BAT1's hour starts where its own rows do (#1667), on BAT0's axis: an
    // hour of rows reaches into four or five quarter hours, depending on
    // where the clock falls.
    assert_eq!(bat1.charge.len(), len);
    let own = bat1.charge.iter().position(Option::is_some);
    assert!(
        own.is_some_and(|own| (4..=5).contains(&(len - own))),
        "BAT1's hour, not held back to BAT0's start: {:?}",
        bat1.charge
    );
    assert!(
        bat1.charge[own.unwrap_or(len)..]
            .iter()
            .all(|c| *c == Some(90.0)),
        "{:?}",
        bat1.charge
    );
    assert!(
        bat1.rate.is_empty(),
        "BAT1's refused rate is hidden: {:?}",
        bat1.rate
    );
    assert_eq!(bat1.rate_now, None);
    let span = history.span.as_secs();
    assert!((3 * 3_600..=3 * 3_600 + 900).contains(&span), "{span}");
}

/// `GetHistory` was asked of the two batteries only, never the display
/// device, the AC adapter or the mouse, with `("charge", 636 632, 4 294 967 295)`
/// (seven days) and `("rate", 91 895, 4 294 967 295)`, literally: both raw
/// (#1720 re-review, HIGH-1).
fn assert_asked_only_the_batteries(asked: &Asked) {
    let asked = asked.lock().expect("asked");
    assert!(!asked.is_empty());
    for (path, kind, timespan, resolution) in asked.iter() {
        assert!(path == BAT0 || path == BAT1, "asked {path} for its history");
        let want = match kind.as_str() {
            "charge" => (636_632, 4_294_967_295),
            "rate" => (91_895, 4_294_967_295),
            other => panic!("asked for {other}"),
        };
        assert_eq!((*timespan, *resolution), want, "{kind}");
    }
}

/// The poll, end to end over a real bus:
///
/// 1. With the gate closed it asks `UPower` nothing.
/// 2. Opened, it reads at once: both batteries, in enumeration order; the
///    charge in percent and the rate in watts exactly as the rows carry them
///    (57.0 and 8.5, literals, not this crate's constants); BAT1's refused rate
///    empty while its charge draws; one time axis; the draw now from the
///    newest rate row.
/// 3. It asked `GetHistory` of the two batteries only — never the display
///    device, the AC adapter or the mouse — with `("charge", 636 632,
///    4 294 967 295)` (seven days) and `("rate", 91 895, 4 294 967 295)`,
///    literally: both raw.
/// 4. `UPower` going away fails the pass: the cadence goes quick and the last
///    history stays up. A restarted `UPower`, whose history now carries a
///    restart marker and reads 56 %, replaces it, with no dip to 0 %.
///
/// **Falsified** by dropping the `DisplayDevice` path and `HasHistory` checks
/// in `is_history_battery` (the display device is asked), by starting the
/// gate open (step 1 sees calls), by publishing the empty history after a
/// failed pass (step 4's history is gone), and by never setting the
/// failed-pass flag (step 4 waits for a quick cadence that never comes).
#[tokio::test(flavor = "multi_thread")]
async fn the_poll_reads_the_batteries_history_over_a_real_bus() {
    let (bus, _) = broker(false).await;
    let asked: Asked = Arc::default();
    let leave: Leave = Arc::default();
    let upower = fake_upower(
        &bus,
        &asked,
        &leave,
        &Laptop {
            charge: 57.0,
            marker: false,
        },
    )
    .await;

    let shared = shell(&bus).await;
    let active = Mutable::new(false);
    let writer = Mutable::new(BatteryHistory::default());
    let cadences: Cadences = Arc::default();
    let task = tokio::spawn(poll_with(
        active.clone(),
        writer.clone(),
        move || hytte_bus::call_with(&shared, UPOWER_NAME),
        recording(&cadences),
    ));

    // 1. Closed: nothing asked, over many cadences' worth of time.
    tokio::time::sleep(FAST * 10).await;
    assert!(
        asked.lock().expect("asked").is_empty(),
        "the closed gate read upower"
    );
    assert_eq!(writer.get_cloned(), BatteryHistory::default());

    // 2. Open: the batteries' history.
    active.set(true);
    let history = wait_for(&writer, "the batteries", |h| h.batteries.len() == 2).await;
    assert_is_the_scripted_laptop(&history);

    // 3. What was asked.
    assert_asked_only_the_batteries(&asked);

    // 4. UPower goes away: the pass fails, and the last history stays up.
    let before = cadences.lock().expect("cadences").len();
    upower
        .release_name(UPOWER_NAME)
        .await
        .expect("release org.freedesktop.UPower");
    wait_for_a_failed_pass(&cadences, before).await;
    let kept = writer.get_cloned();
    assert_eq!(kept.batteries.len(), 2, "the graphs went away: {kept:?}");
    assert_eq!(
        kept.batteries[0].charge,
        vec![Some(57.0); kept.batteries[0].charge.len()]
    );

    // …and comes back, with a restart marker in BAT0 and a new charge.
    drop(upower);
    let restarted = fake_upower(
        &bus,
        &asked,
        &leave,
        &Laptop {
            charge: 56.0,
            marker: true,
        },
    )
    .await;
    let back = wait_for(&writer, "the restarted upower's history", |h| {
        h.batteries.len() == 2 && h.batteries[0].charge.first() == Some(&Some(56.0))
    })
    .await;
    let charge = &back.batteries[0].charge;
    assert_eq!(
        *charge,
        vec![Some(56.0); charge.len()],
        "the restart marker is not a reading"
    );

    task.abort();
    drop(restarted);
}

/// A `UPower` that exits between two of a pass's calls (review of #1666,
/// finding 7): the pass is not published, so the good history read before
/// stays up instead of half a pass replacing it, and the next pass comes on
/// the quick cadence.
///
/// The scripted daemon answers `EnumerateDevices` and every `GetAll`, then
/// gives up its name while answering BAT0's charge: BAT0's rate and BAT1 then
/// meet `NameHasNoOwner`.
///
/// **Falsified** by reading `NameHasNoOwner` as a refusal: the history becomes
/// BAT0's charge alone, with no rate and no BAT1.
#[tokio::test(flavor = "multi_thread")]
async fn a_upower_that_leaves_mid_pass_publishes_nothing() {
    let (bus, _) = broker(false).await;
    let asked: Asked = Arc::default();
    let leave: Leave = Arc::default();
    let upower = fake_upower(
        &bus,
        &asked,
        &leave,
        &Laptop {
            charge: 57.0,
            marker: false,
        },
    )
    .await;
    let shared = shell(&bus).await;
    let writer = Mutable::new(BatteryHistory::default());
    let cadences: Cadences = Arc::default();
    let task = tokio::spawn(poll_with(
        Mutable::new(true),
        writer.clone(),
        move || hytte_bus::call_with(&shared, UPOWER_NAME),
        recording(&cadences),
    ));
    wait_for(&writer, "a good history", |h| h.batteries.len() == 2).await;

    let (before, asked_before) = (
        cadences.lock().expect("cadences").len(),
        asked.lock().expect("asked").len(),
    );
    leave.store(true, Ordering::SeqCst);
    wait_for_a_failed_pass(&cadences, before).await;
    // Let a few more passes fail too: none may publish.
    let more = cadences.lock().expect("cadences").len() + 3;
    let deadline = Instant::now() + BUDGET;
    while cadences.lock().expect("cadences").len() < more {
        assert!(Instant::now() < deadline, "the poll stopped");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let asked_after: Vec<(String, String)> = asked.lock().expect("asked")[asked_before..]
        .iter()
        .map(|(path, kind, _, _)| (path.clone(), kind.clone()))
        .collect();
    // The pass that was in flight may have finished first; the last thing
    // asked is the charge the daemon left while answering.
    assert_eq!(
        asked_after.last(),
        Some(&(BAT0.to_owned(), "charge".to_owned())),
        "the daemon left mid-pass, while answering BAT0's charge"
    );
    let kept = writer.get_cloned();
    assert_eq!(
        kept.batteries.len(),
        2,
        "half a pass was published: {kept:?}"
    );
    assert!(
        !kept.batteries[0].rate.is_empty(),
        "half a pass was published: {kept:?}"
    );

    task.abort();
    drop(upower);
}

/// With the Power page open and `UPower` stopped, the poll retries on the
/// quick cadence and never D-Bus-activates `UPower` (#1652): every call
/// carries `NO_AUTO_START`. Review of #1666, findings 3 and 4.
///
/// **Falsified** by dropping `.no_auto_start()` from `EnumerateDevices`
/// (activations > 0), and by never setting the failed-pass flag (the
/// cadence is asked with `false`).
#[tokio::test(flavor = "multi_thread")]
async fn the_poll_never_starts_a_stopped_upower() {
    let (bus, activations) = broker(true).await;
    let shared = shell(&bus).await;
    let cadences: Cadences = Arc::default();
    let task = tokio::spawn(poll_with(
        Mutable::new(true),
        Mutable::new(BatteryHistory::default()),
        move || hytte_bus::call_with(&shared, UPOWER_NAME),
        recording(&cadences),
    ));
    let deadline = Instant::now() + BUDGET;
    while cadences.lock().expect("cadences").len() < 5 {
        assert!(Instant::now() < deadline, "the poll never cycled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    task.abort();
    let starts = std::fs::read_to_string(&activations).map_or(0, |s| s.lines().count());
    assert_eq!(starts, 0, "the poll D-Bus-activated a stopped UPower");
    let cadences = cadences.lock().expect("cadences");
    assert!(
        cadences.iter().all(|&failed| failed),
        "a failed pass takes the retry cadence: {cadences:?}"
    );
}

/// A battery that has not moved a percent in over the 7 days `UPower` answers
/// from (#1667 item 1): its charge reply is empty, but its `Percentage` is 83.
/// The pass reads that with the `GetAll` it already makes, and the graph is a
/// flat 83 across the whole day, captioned as a whole day.
///
/// **Falsified** by dropping the live fallback in `assemble` (no battery is
/// published).
#[tokio::test(flavor = "multi_thread")]
async fn a_week_old_plateau_draws_the_live_percentage_over_a_real_bus() {
    let (bus, _) = broker(false).await;
    let asked: Asked = Arc::default();
    let path = |p: &str| OwnedObjectPath::try_from(p).expect("an object path");
    let upower = Builder::address(bus.address.as_str())
        .name(UPOWER_NAME)
        .serve_at(
            MANAGER_PATH,
            FakeManager {
                devices: vec![path(BAT0)],
            },
        )
        .serve_at(
            BAT0,
            FakeDevice {
                path: BAT0,
                kind: KIND_BATTERY,
                power_supply: true,
                has_history: true,
                charge: Some(vec![]),
                rate: Some(vec![]),
                percentage: 83.0,
                native_path: "BAT0",
                asked: asked.clone(),
                leave: Leave::default(),
            },
        )
        .build()
        .await
        .expect("the scripted upower connects");

    let shared = shell(&bus).await;
    let writer = Mutable::new(BatteryHistory::default());
    let task = tokio::spawn(poll_with(
        Mutable::new(true),
        writer.clone(),
        move || hytte_bus::call_with(&shared, UPOWER_NAME),
        |_| FAST,
    ));
    let history = wait_for(&writer, "the plateau", |h| h.batteries.len() == 1).await;
    assert_eq!(history.span, Duration::from_hours(24));
    assert_eq!(history.batteries[0].charge, vec![Some(83.0); 96]);

    task.abort();
    drop(upower);
}

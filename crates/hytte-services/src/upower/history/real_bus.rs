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
//! (`src/up-device.c:657-662`).
//!
//! Nothing here reaches the host's buses: the poll's calls go through a
//! `SharedConnection` built on this test's broker. The broker is a session-type
//! config (no policy beyond "allow"), so the scripted daemon can own
//! `org.freedesktop.UPower` without root.
//!
//! Run with:
//!
//! ```sh
//! cargo test -p hytte-services --features system-tests --lib upower::history::real_bus
//! ```

use super::{BatteryHistory, FETCH_TIMESPAN, HISTORY_RESOLUTION, HistoryRow, poll_with};
use crate::upower::{DISPLAY_DEVICE_PATH, MANAGER_PATH, UPOWER_NAME};
use futures_signals::signal::Mutable;
use hytte_bus::test_support::{self, SharedConnection};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use zbus::connection::Builder;
use zbus::zvariant::OwnedObjectPath;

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
async fn ephemeral_bus() -> BusGuard {
    let tmp = TempDir::new().expect("create tempdir for dbus-daemon");
    let socket: PathBuf = tmp.path().join("bus");
    let address = format!("unix:path={}", socket.display());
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
    BusGuard {
        child: Some(child),
        _tmp: tmp,
        address,
    }
}

// ── A scripted UPower ──────────────────────────────────────────────────────

/// Every `GetHistory` the scripted daemon answered or refused:
/// `(path, type, timespan, resolution)`.
type Asked = Arc<Mutex<Vec<(String, String, u32, u32)>>>;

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
    asked: Asked,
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

    fn get_history(
        &self,
        kind: &str,
        timespan: u32,
        resolution: u32,
    ) -> zbus::fdo::Result<Vec<HistoryRow>> {
        self.asked.lock().expect("asked").push((
            self.path.to_owned(),
            kind.to_owned(),
            timespan,
            resolution,
        ));
        if !self.has_history {
            return Err(zbus::fdo::Error::Failed(
                "device does not support getting history".to_owned(),
            ));
        }
        let rows = match kind {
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

/// A row every five minutes over the last `hours`, newest first as upower
/// sends them, each reading `value` in `state`; `marker_at`, if given, puts a
/// daemon-start marker (state unknown, value 0) at that many seconds ago.
fn rows(hours: u32, value: f64, state: u32, marker_at: Option<u32>) -> Vec<HistoryRow> {
    let now = now();
    let mut out: Vec<HistoryRow> = (0..hours * 12)
        .map(|i| (now - i * 300, value, state))
        .collect();
    if let Some(ago) = marker_at {
        out.push((now - ago, 0.0, UNKNOWN));
        out.sort_by_key(|row| std::cmp::Reverse(row.0));
    }
    out
}

/// Own `org.freedesktop.UPower` on `bus` with the laptop this test is about:
/// two batteries (BAT1's rate refused), the display device, the AC adapter
/// and a mouse. `marker` puts a restart marker into BAT0's charge.
async fn fake_upower(bus: &BusGuard, asked: &Asked, marker: bool) -> zbus::Connection {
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
    let device = |path, kind, power_supply, has_history, charge, rate| FakeDevice {
        path,
        kind,
        power_supply,
        has_history,
        charge,
        rate,
        asked: asked.clone(),
    };
    let marker_at = marker.then_some(1_000);
    let history = || Some(rows(3, 57.0, DISCHARGING, None));
    Builder::address(bus.address.as_str())
        .expect("parse ephemeral bus address")
        .name(UPOWER_NAME)
        .expect("a well-known name")
        .serve_at(MANAGER_PATH, manager)
        .expect("stage the manager")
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
        .expect("stage the display device")
        .serve_at(
            BAT0,
            device(
                BAT0,
                KIND_BATTERY,
                true,
                true,
                Some(rows(3, 57.0, DISCHARGING, marker_at)),
                Some(rows(3, 8.5, DISCHARGING, None)),
            ),
        )
        .expect("stage BAT0")
        .serve_at(AC, device(AC, KIND_LINE_POWER, true, false, None, None))
        .expect("stage the AC adapter")
        .serve_at(
            MOUSE,
            device(MOUSE, KIND_BATTERY, false, true, history(), history()),
        )
        .expect("stage the mouse")
        .serve_at(
            BAT1,
            device(
                BAT1,
                KIND_BATTERY,
                true,
                true,
                Some(rows(1, 90.0, FULL, None)),
                None,
            ),
        )
        .expect("stage BAT1")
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

/// The poll, end to end over a real bus:
///
/// 1. With the gate closed it asks `UPower` nothing.
/// 2. Opened, it reads at once: both batteries, in enumeration order; the
///    charge in percent and the rate in watts exactly as the rows carry them
///    (57.0 and 8.5, literals, not this crate's constants); BAT1's refused rate
///    empty while its charge draws; one time axis.
/// 3. It asked `GetHistory` of the two batteries only — never the display
///    device, the AC adapter or the mouse — with `("charge"|"rate", 91 895,
///    1 000)`, literally.
/// 4. `UPower` going away hides the graphs; a restarted `UPower`, whose
///    history now carries a restart marker, brings them back with no dip to
///    0 %.
///
/// **Falsified** by dropping the `DisplayDevice` path and `HasHistory` checks
/// in `is_history_battery` (the display device is asked), by starting the
/// gate open (step 1 sees calls), and by publishing the last history instead
/// of the empty one after a failed enumeration (step 4 never hides).
#[tokio::test(flavor = "multi_thread")]
async fn the_poll_reads_the_batteries_history_over_a_real_bus() {
    let bus = ephemeral_bus().await;
    let asked: Asked = Arc::default();
    let upower = fake_upower(&bus, &asked, false).await;

    let shared = SharedConnection::for_test_system(
        test_support::connect(&bus.address)
            .await
            .expect("the shell's connection"),
    );
    let active = Mutable::new(false);
    let writer = Mutable::new(BatteryHistory::default());
    let task = tokio::spawn(poll_with(
        active.clone(),
        writer.clone(),
        move || hytte_bus::call_with(&shared, UPOWER_NAME),
        |_| FAST,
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
    let paths: Vec<&str> = history.batteries.iter().map(|b| b.path.as_str()).collect();
    assert_eq!(paths, [BAT0, BAT1]);
    let (bat0, bat1) = (&history.batteries[0], &history.batteries[1]);
    let len = bat0.charge.len();
    assert!(
        (12..=13).contains(&len),
        "three hours of quarter hours: {len}"
    );
    assert_eq!(bat0.charge, vec![57.0; len]);
    assert_eq!(bat0.rate.len(), len);
    assert_eq!(bat0.rate.last(), Some(&8.5));
    assert!(
        bat0.rate.iter().all(|&r| r > 0.0 && r <= 8.5),
        "{:?}",
        bat0.rate
    );
    assert_eq!(
        bat1.charge,
        vec![90.0; len],
        "BAT1's hour, held back to BAT0's start"
    );
    assert!(
        bat1.rate.is_empty(),
        "BAT1's refused rate is hidden: {:?}",
        bat1.rate
    );
    let span = history.span.as_secs();
    assert!((3 * 3_600..=3 * 3_600 + 900).contains(&span), "{span}");

    // 3. What was asked.
    {
        let asked = asked.lock().expect("asked");
        assert!(!asked.is_empty());
        for (path, kind, timespan, resolution) in asked.iter() {
            assert!(path == BAT0 || path == BAT1, "asked {path} for its history");
            assert!(kind == "charge" || kind == "rate", "{kind}");
            assert_eq!((*timespan, *resolution), (91_895, 1_000));
        }
        assert_eq!((FETCH_TIMESPAN, HISTORY_RESOLUTION), (91_895, 1_000));
    }

    // 4. UPower goes away, and comes back with a restart marker in BAT0.
    upower
        .release_name(UPOWER_NAME)
        .await
        .expect("release org.freedesktop.UPower");
    wait_for(&writer, "the graphs to hide", |h| h.batteries.is_empty()).await;
    drop(upower);
    let restarted = fake_upower(&bus, &asked, true).await;
    let back = wait_for(&writer, "the graphs to come back", |h| {
        h.batteries.len() == 2
    })
    .await;
    let charge = &back.batteries[0].charge;
    assert_eq!(
        *charge,
        vec![57.0; charge.len()],
        "the restart marker is not a reading"
    );

    task.abort();
    drop(restarted);
}

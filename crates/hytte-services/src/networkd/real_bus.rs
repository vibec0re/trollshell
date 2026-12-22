//! networkd's production link reads, through the process-global system
//! connection, against a real `dbus-daemon` that counts every start of
//! `org.freedesktop.network1`, and a scripted networkd (#1652). Since #1680
//! also the whole service task, against a networkd that starts after the
//! shell picked `NetworkManager` (with a scripted one) or no source (N3,
//! N4), and a networkd that leaves with a call in flight (N5). Since #1688
//! the scripted networkd reports each link's `AdministrativeState`, and a
//! networkd that lists only links it leaves alone is held to the rule that
//! it manages nothing: at the start-up probe (N7) and mid-session (N3), with
//! the watch's own subscription's markers pinned too (N6). N7 also holds the
//! probe to a `pending` link, a refused `Describe`, a `failed` link with no
//! `.network` file and a link configured only by systemd's own `.network`
//! file (the scripted `Describe` carries `NetworkFile`). A
//! `BecomeMonitor` connection ([`monitor`]) shows the calls the bus answers
//! itself. Since #1688's switch back, also a networkd that stops mid-session:
//! the link list moves to a running `NetworkManager` after the grace period
//! and back to networkd once it manages a link again (N8), stays
//! networkd's while no `NetworkManager` runs, without starting one (N9),
//! and stays networkd's through a restart within the grace period (N10).
//! Since #1713's review, a `NetworkManager` that leaves between answering
//! `GetDevices` and the read of its device is not taken for one with no
//! links (N11 gives its name up, N12 drops off with the read in flight),
//! and a networkd that stops between the start-up probe and the seed is
//! replaced by `NetworkManager` rather than seeded for the rest of the
//! session (N13), also on a broker that refuses every match rule, so the
//! watch's own is never installed (N14). Since #1688's last residual, a
//! `NetworkManager` that starts beside a networkd the probe kept although
//! it manages nothing takes the link list, which goes back to networkd only
//! once networkd manages a link (N15); one that starts beside a networkd
//! that manages a link changes nothing (N16); and one that starts while
//! networkd has a link it has not decided about waits for a decided reading
//! (N17). Since the #1718 review, such a `NetworkManager` that restarts
//! keeps the list, and one that then stops for good gives it back to the
//! networkd that still answers (N18). Since #1722, a networkd that runs idle
//! beside a `NetworkManager` source and starts managing a link without
//! changing hands takes the list at the takeover watch's idle re-read, a
//! minute after its last read (N19). Since #1724, the mirror: a networkd
//! that is the source beside a running `NetworkManager` and stops managing
//! its link without changing hands gives the list back, since #1726 on
//! `listen`'s next poll (N20). Since the #1725 review, a device networkd
//! manages that comes and goes leaves the list on `NetworkManager` a minute
//! at a time (N21). Since #1726, a `listen` that `listen_forever` restarts
//! sends its verdicts on the channel the stop watch reads, and only when
//! they change (N22). Since #1710, a reconnect of the shell's own system
//! connection that costs the watches' owner rule, which the broker then
//! refuses on the new connection (a per-connection match-rule quota, spent
//! on fillers on the replacement before it is installed): the stop watch
//! still replaces a networkd that stops (N23), and the takeover watch still
//! reads a networkd that starts, from no source (N24), and still sees a
//! `NetworkManager` that stops, from `NetworkManager` (N25).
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
    Link, LinkBackend, LinkSource, Manages, NETWORKD_NAME, NETWORKD_STOP_GRACE, OperationalState,
    listen_forever, networkd_not_running, probe_link_backend, read_networkd_links, refresh,
};
use futures_signals::signal::Mutable;
use futures_util::StreamExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use zbus::OwnedObjectPath;

/// Set on a child to the test it is to run.
const CHILD_ENV: &str = "HYTTE_NETWORKD_REAL_BUS_CHILD";

/// Set on a child to the file its broker's `org.freedesktop.network1`
/// activation appends a line to ([`activations`]).
const ACTIVATIONS_ENV: &str = "HYTTE_NETWORKD_REAL_BUS_ACTIVATIONS";

/// Set on a child to the file its broker's `org.freedesktop.NetworkManager`
/// activation appends a line to, when it has one ([`nm_activations`],
/// [`NmActivation`]).
const NM_ACTIVATIONS_ENV: &str = "HYTTE_NETWORKD_REAL_BUS_NM_ACTIVATIONS";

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

/// The file a broker's `NetworkManager` activation appends to, in its
/// tempdir.
fn nm_activations_file(tmp: &TempDir) -> std::path::PathBuf {
    tmp.path().join("nm-activations")
}

/// Whether a broker can start `org.freedesktop.NetworkManager` too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NmActivation {
    /// It has no activation file for the name, as on a host whose
    /// `NetworkManager` installs none (1.58.1 measured): the default, since
    /// the start-up probe counts an activatable name as present.
    None,
    /// It has one that counts its starts, as [`broker`] does for networkd's
    /// name: a start, and one that fails, so the name stays unowned (#1688).
    Counted,
}

/// A fresh `dbus-daemon` with a counting `org.freedesktop.network1`
/// activation file, and with `nm` a counting
/// `org.freedesktop.NetworkManager` one too. With `match_limit`, it refuses
/// match rules past that many per connection, `bluetooth::agent`'s
/// `real_bus` shape (#1707).
async fn broker(nm: NmActivation, match_limit: Option<u32>) -> Broker {
    let tmp = TempDir::new().expect("a tempdir for dbus-daemon");
    let address = format!("unix:path={}", tmp.path().join("bus").display());
    let limit = match_limit.map_or_else(String::new, |n| {
        format!(r#"<limit name="max_match_rules_per_connection">{n}</limit>"#)
    });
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
    if nm == NmActivation::Counted {
        std::fs::write(
            services.join(format!("{NM_NAME}.service")),
            format!(
                "[D-BUS Service]\nName={NM_NAME}\nExec=/bin/sh -c \"echo activated >> {}; exit 1\"\n",
                nm_activations_file(&tmp).display()
            ),
        )
        .expect("write the NetworkManager activation file");
    }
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

/// Run `test` in a re-exec'd child whose system bus is a fresh broker.
async fn run_in_child(test: &str) {
    run_in_child_on(test, NmActivation::None).await;
}

/// [`run_in_child`] on a broker that can start `NetworkManager` as `nm` says.
async fn run_in_child_on(test: &str, nm: NmActivation) {
    run_in(test, broker(nm, None).await).await;
}

/// [`run_in_child`] on a broker that refuses every match rule
/// (`max_match_rules_per_connection` 0, #1713 review, LOW-3).
async fn run_in_child_refusing_rules(test: &str) {
    run_in(test, broker(NmActivation::None, Some(0)).await).await;
}

/// [`run_in_child`] on a broker that allows `quota` match rules per
/// connection, for a test that spends a reconnect's whole quota on fillers
/// ([`reconnect_onto_a_spent_quota`], #1710).
async fn run_in_child_with_quota(test: &str, quota: u32) {
    run_in(test, broker(NmActivation::None, Some(quota)).await).await;
}

/// Run `test` in a re-exec'd child whose system bus is `bus`.
async fn run_in(test: &str, bus: Broker) {
    let name = test_name(test);
    let no_session = format!("unix:path={}", bus.tmp.path().join("no-session").display());
    let out = tokio::time::timeout(
        CHILD_BUDGET,
        Command::new(std::env::current_exe().expect("this test binary's path"))
            .args(["--exact", "--nocapture", "--test-threads=1", &name])
            .env(CHILD_ENV, &name)
            .env(ACTIVATIONS_ENV, activations_file(&bus.tmp))
            .env(NM_ACTIVATIONS_ENV, nm_activations_file(&bus.tmp))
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

/// In a child: how many times its broker has started `NetworkManager` so
/// far. Always 0 on a broker that cannot ([`NmActivation::None`]).
fn nm_activations() -> usize {
    let file = std::env::var(NM_ACTIVATIONS_ENV).expect("the NM activation file's path");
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

/// The positive control of the `NetworkManager` activation counts:
/// `GetDevices`, sent **plain**, which a broker that can start
/// `NetworkManager` ([`NmActivation::Counted`]) counts as a start while
/// nothing owns its name.
async fn plain_get_devices() -> Result<Vec<OwnedObjectPath>, hytte_bus::BusError> {
    hytte_bus::call(hytte_bus::BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(NM_NAME)
        .method("GetDevices")
        .args(())
        .send()
        .await
}

// ── A scripted networkd ─────────────────────────────────────────────────────

/// One `Describe` answer for a link in administrative state `state`,
/// configured with the `.network` file `file` if any: an address and a
/// default route (`networkd`'s own JSON shape, as `parse_describe` reads it;
/// the keys are systemd 262.2's `src/network/networkd-json.c:1560` and
/// `:449-450`, #1688). networkd writes `NetworkFile` only for a link it has a
/// file for, so `None` leaves the key out.
fn describe(state: &str, file: Option<&str>) -> String {
    let file = file.map_or_else(String::new, |file| {
        format!(r#""NetworkFile": "{file}", "NetworkFileDropins": [],"#)
    });
    format!(
        r#"{{
    "AdministrativeState": "{state}",
    "OperationalState": "routable",{file}
    "Addresses": [{{"Family": 2, "Address": [192, 168, 1, 42], "PrefixLength": 24}}],
    "RouteData": [{{"Family": 2, "Destination": [0, 0, 0, 0], "DestinationPrefixLength": 0, "Gateway": [192, 168, 1, 1]}}]
}}"#
    )
}

/// One link of the scripted networkd: its index, its name, its
/// `AdministrativeState` and the `.network` file networkd configures it
/// with, if any.
type FakeLink = (i32, &'static str, &'static str, Option<&'static str>);

/// The `AdministrativeState` that makes the scripted networkd refuse the
/// link's `Describe` (`org.freedesktop.DBus.Error.Failed`), so the read
/// costs that link its state and nothing else (#1688).
const DESCRIBE_FAILS: &str = "<Describe fails>";

/// An operator's `.network` file, where `NixOS`'s `systemd.network` and an
/// operator put one.
const OPERATOR_FILE: Option<&str> = Some("/etc/systemd/network/40-wired.network");

/// systemd 262.2's own `80-container-ve.network`, where `NixOS` has it: the
/// systemd package's `lib/systemd/network`.
const VENDOR_VE: Option<&str> = Some(
    "/nix/store/4hkhxjgvcdww7ahaiwnld5klv4m7f6py-systemd-262.2/lib/systemd/network/80-container-ve.network",
);

/// The same file copied to `/run/systemd/network`, which overrides the
/// vendor one: an operator's (or a generator's) now.
const RUN_VE: Option<&str> = Some("/run/systemd/network/80-container-ve.network");

/// The links the scripted networkd has unless a test says otherwise: two it
/// has configured.
const TWO_LINKS: &[FakeLink] = &[
    (2, "eth0", "configured", OPERATOR_FILE),
    (3, "wlan0", "configured", OPERATOR_FILE),
];

/// What a networkd with no `.network` files lists (#1688): every kernel link,
/// `lo` first, and each one `unmanaged`. On a `NetworkManager` box that is
/// the networkd `systemctl start systemd-networkd` starts. Until #1688 the
/// tests stood that networkd in with one that lists no links at all, which
/// no running networkd does: it always lists `lo`.
const UNMANAGED_LINKS: &[FakeLink] = &[
    (1, "lo", "unmanaged", None),
    (2, "enp0s1", "unmanaged", None),
    (3, "wlan0", "unmanaged", None),
];

/// [`UNMANAGED_LINKS`] once networkd has taken one of them on: a `.network`
/// file for `enp0s1` added and `networkctl reload` run, or the same host's
/// networkd restarted with that file in place.
const ONE_MANAGED: &[FakeLink] = &[
    (1, "lo", "unmanaged", None),
    (2, "enp0s1", "configured", OPERATOR_FILE),
    (3, "wlan0", "unmanaged", None),
];

/// [`UNMANAGED_LINKS`] with `enp0s1` not yet processed by udev: what a
/// networkd that has just started can list (#1688).
const ONE_PENDING: &[FakeLink] = &[
    (1, "lo", "unmanaged", None),
    (2, "enp0s1", "pending", None),
    (3, "wlan0", "unmanaged", None),
];

/// [`UNMANAGED_LINKS`] with `enp0s1`'s `Describe` refused, so its state is
/// unread (#1688).
const ONE_UNREAD: &[FakeLink] = &[
    (1, "lo", "unmanaged", None),
    (2, "enp0s1", DESCRIBE_FAILS, None),
    (3, "wlan0", "unmanaged", None),
];

/// [`UNMANAGED_LINKS`] with `enp0s1` `failed` before networkd looked for a
/// `.network` file, so its `Describe` names none: networkd could not process
/// the new link at all (#1688, the #1706 review's LOW-3).
const ONE_FAILED_UNMATCHED: &[FakeLink] = &[
    (1, "lo", "unmanaged", None),
    (2, "enp0s1", "failed", None),
    (3, "wlan0", "unmanaged", None),
];

/// A `NetworkManager` box running a `NixOS` container with
/// `privateNetwork = true` and a host address (which is what makes its
/// `ve-` link), and a networkd (#1688): networkd configures the host side
/// of the container's link, `ve-web`, with systemd's own
/// `80-container-ve.network`, and leaves every other link alone.
const CONTAINER_HOST: &[FakeLink] = &[
    (1, "lo", "unmanaged", None),
    (2, "enp0s1", "unmanaged", None),
    (4, "ve-web", "configured", VENDOR_VE),
];

/// [`CONTAINER_HOST`] with the operator's copy of that file in
/// `/run/systemd/network`.
const CONTAINER_HOST_RUN: &[FakeLink] = &[
    (1, "lo", "unmanaged", None),
    (2, "enp0s1", "unmanaged", None),
    (4, "ve-web", "configured", RUN_VE),
];

/// The object path the scripted networkd gives the link with index `idx`.
fn link_path(idx: i32) -> String {
    format!("{}/link/_3{idx}", super::MANAGER_PATH)
}

/// A running scripted networkd.
struct ScriptedNetworkd {
    /// Its connection: release the name or drop it to stop it.
    conn: zbus::Connection,
    /// The members it was sent, in order.
    calls: Arc<Mutex<Vec<String>>>,
    /// The links it lists. A test can change them while it runs, which is
    /// networkd reconfiguring its links without changing hands.
    links: Arc<Mutex<Vec<FakeLink>>>,
}

impl ScriptedNetworkd {
    /// How many times it was sent `member`.
    fn sent(&self, member: &str) -> usize {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|m| m.as_str() == member)
            .count()
    }

    /// Wait until it has answered `n` whole reads: the last call of a read
    /// is the last link's state read, so `n` reads of `links` links are
    /// `n * links` of them.
    async fn wait_read(&self, n: usize) {
        let gets = n * self.links.lock().expect("links").len();
        let waited = tokio::time::timeout(BUDGET, async {
            while self.sent("Get") < gets {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "networkd was not read {n}× (it was sent {:?})",
            self.calls.lock().expect("calls")
        );
    }
}

/// How the scripted networkd leaves in the middle of a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leave {
    /// It gives its name up, then answers the call: the calls after it meet
    /// no owner (#1652).
    Release,
    /// It drops off the bus without answering: the bus answers the call in
    /// flight with `NoReply` (#1680).
    Disconnect,
}

/// A connection owning networkd's name with two links, `eth0` and `wlan0`,
/// both configured and routable. With `leave_on = Some((member, nth))`, it
/// gives the name up when it is sent that member (`ListLinks`, `Describe` or
/// `Get`) for the `nth` time (from 1), before it answers: networkd exiting in
/// the middle of a read. Returns the connection and the members it was sent.
async fn fake_networkd(
    address: &str,
    leave_on: Option<(&'static str, usize)>,
) -> (zbus::Connection, Arc<Mutex<Vec<String>>>) {
    let networkd = scripted_networkd(
        address,
        TWO_LINKS,
        leave_on.map(|(member, nth)| (member, nth, Leave::Release)),
    )
    .await;
    (networkd.conn, networkd.calls)
}

/// [`fake_networkd`] with its links (each routable, in the administrative
/// state given) and the way it leaves given.
async fn scripted_networkd(
    address: &str,
    links: &'static [FakeLink],
    leave_on: Option<(&'static str, usize, Leave)>,
) -> ScriptedNetworkd {
    let networkd = serve_networkd(address, links, leave_on).await;
    networkd
        .conn
        .request_name(NETWORKD_NAME)
        .await
        .expect("own org.freedesktop.network1");
    networkd
}

/// [`scripted_networkd`], answering but not owning networkd's name yet.
/// Its responder adds no match rule.
async fn serve_networkd(
    address: &str,
    links: &'static [FakeLink],
    leave_on: Option<(&'static str, usize, Leave)>,
) -> ScriptedNetworkd {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the scripted networkd connects");
    let mut stream = zbus::MessageStream::from(&conn);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let links = Arc::new(Mutex::new(links.to_vec()));
    let (task_conn, task_calls, task_links) = (conn.clone(), calls.clone(), links.clone());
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
            if let Some((on, at, how)) = leave_on
                && on == member
                && at == nth
            {
                leave_on = None;
                match how {
                    Leave::Release => {
                        let _ = task_conn.release_name(NETWORKD_NAME).await;
                    }
                    Leave::Disconnect => {
                        let _ = task_conn.close().await;
                        return;
                    }
                }
            }
            let listed = task_links.lock().expect("links").clone();
            let _ = match member.as_str() {
                "ListLinks" => {
                    let links: Vec<(i32, String, OwnedObjectPath)> = listed
                        .iter()
                        .map(|&(idx, name, _, _)| {
                            (
                                idx,
                                name.to_owned(),
                                OwnedObjectPath::try_from(link_path(idx)).expect("a path"),
                            )
                        })
                        .collect();
                    task_conn.reply(&hdr, &links).await
                }
                "Describe" => {
                    let at = hdr.path().map(ToString::to_string).unwrap_or_default();
                    let (state, file) = listed
                        .iter()
                        .find(|&&(idx, _, _, _)| link_path(idx) == at)
                        .map_or(("", None), |&(_, _, state, file)| (state, file));
                    if state == DESCRIBE_FAILS {
                        task_conn
                            .reply_error(
                                &hdr,
                                "org.freedesktop.DBus.Error.Failed",
                                &"scripted: Describe fails",
                            )
                            .await
                    } else {
                        task_conn.reply(&hdr, &describe(state, file)).await
                    }
                }
                "Get" => {
                    task_conn
                        .reply(&hdr, &zbus::Variant::from("routable"))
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
    ScriptedNetworkd { conn, calls, links }
}

// ── A monitor and a scripted NetworkManager (#1680) ─────────────────────────

/// Every method call the broker routes from now on, as `"<destination>
/// <member>"`, with the call's argument appended when it is one string
/// (`NameHasOwner`'s name): a `BecomeMonitor` connection. A monitor sees a
/// call to a name nobody owns as well, which no scripted daemon can: the bus
/// answers that one itself.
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

/// How many of the calls `seen` recorded are `call`.
fn count(seen: &Mutex<Vec<String>>, call: &str) -> usize {
    seen.lock()
        .expect("seen")
        .iter()
        .filter(|c| c.as_str() == call)
        .count()
}

/// How many of the calls `seen` recorded before the `nth` (from 1) of
/// `before` are `call`. The monitor records in the order the bus routes, so
/// this is the order the service sent them in.
fn count_before(seen: &Mutex<Vec<String>>, call: &str, (before, nth): (&str, usize)) -> usize {
    let seen = seen.lock().expect("seen");
    let at = seen
        .iter()
        .enumerate()
        .filter(|(_, c)| c.as_str() == before)
        .nth(nth - 1)
        .map_or_else(
            || panic!("the bus never routed {before:?} {nth}×: {seen:?}"),
            |(at, _)| at,
        );
    seen[..at].iter().filter(|c| c.as_str() == call).count()
}

/// Wait until `seen` has recorded `call` at least `times` times.
async fn wait_seen(seen: &Mutex<Vec<String>>, call: &str, times: usize) {
    let waited = tokio::time::timeout(BUDGET, async {
        // Polled: the monitor has no notifier, and a call is a message away.
        while count(seen, call) < times {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        waited.is_ok(),
        "the bus never routed {call:?} {times}×; it saw {:?}",
        seen.lock().expect("seen")
    );
}

/// `ListLinks` to networkd's name, as [`monitor`] records it.
const LIST_LINKS: &str = "org.freedesktop.network1 ListLinks";

const NM_NAME: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_DEVICE: &str = "/org/freedesktop/NetworkManager/Devices/1";

fn v<T: Into<zbus::Variant<'static>>>(x: T) -> zbus::OwnedVariant {
    x.into().try_to_owned().expect("an owned value")
}

/// A connection owning `NetworkManager`'s name with one activated device,
/// `nm0`: what `networkd_nm`'s watcher reads (`GetDevices`, then the device's
/// `GetAll`; its IP configs are `/`, which the watcher does not read).
/// Returns the connection and the members it was sent.
async fn fake_networkmanager(address: &str) -> (zbus::Connection, Arc<Mutex<Vec<String>>>) {
    let (conn, calls) = serve_networkmanager(address).await;
    conn.request_name(NM_NAME)
        .await
        .expect("own org.freedesktop.NetworkManager");
    (conn, calls)
}

/// [`fake_networkmanager`], answering but not owning `NetworkManager`'s
/// name yet. Its responder adds no match rule.
async fn serve_networkmanager(address: &str) -> (zbus::Connection, Arc<Mutex<Vec<String>>>) {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the scripted NetworkManager connects");
    let mut stream = zbus::MessageStream::from(&conn);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (task_conn, task_calls) = (conn.clone(), calls.clone());
    tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let hdr = msg.header();
            let member = hdr.member().map(ToString::to_string).unwrap_or_default();
            task_calls.lock().expect("calls").push(member.clone());
            let _ = match member.as_str() {
                "GetDevices" => {
                    let devices = vec![OwnedObjectPath::try_from(NM_DEVICE).expect("a path")];
                    task_conn.reply(&hdr, &devices).await
                }
                "GetAll" => {
                    let nil = || v(zbus::ObjectPath::try_from("/").expect("a path"));
                    let props: std::collections::HashMap<String, zbus::OwnedVariant> = [
                        ("Interface", v("nm0")),
                        ("Ifindex", v(7_i32)),
                        ("State", v(100_u32)),
                        ("Ip4Config", nil()),
                        ("Ip6Config", nil()),
                    ]
                    .into_iter()
                    .map(|(k, x)| (k.to_owned(), x))
                    .collect();
                    task_conn.reply(&hdr, &props).await
                }
                _ => {
                    task_conn
                        .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                        .await
                }
            };
        }
    });
    (conn, calls)
}

/// Take `name` on `conn` with a bare `RequestName`, for a broker that
/// refuses every match rule: zbus's `request_name` adds two (`NameAcquired`,
/// `NameLost`) before it asks, so there it fails (`bluetooth::agent`'s
/// `real_bus`, #1707). Give it up with [`release_without_rules`].
async fn own_without_rules(conn: &zbus::Connection, name: &str) {
    /// `DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER`.
    const PRIMARY_OWNER: u32 = 1;
    let reply = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "RequestName",
            &(name, 0_u32),
        )
        .await
        .expect("RequestName");
    let reply: u32 = reply.body().deserialize().expect("RequestName's reply");
    assert_eq!(
        reply, PRIMARY_OWNER,
        "{name} is owned by the scripted daemon"
    );
}

/// Give up `name`, taken with [`own_without_rules`], with a bare
/// `ReleaseName`: zbus's `release_name` gives up only what its own
/// `request_name` took.
async fn release_without_rules(conn: &zbus::Connection, name: &str) {
    /// `DBUS_RELEASE_NAME_REPLY_RELEASED`.
    const RELEASED: u32 = 1;
    let reply = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ReleaseName",
            &(name,),
        )
        .await
        .expect("ReleaseName");
    let reply: u32 = reply.body().deserialize().expect("ReleaseName's reply");
    assert_eq!(reply, RELEASED, "{name} was released");
}

/// Spend `conn`'s whole quota of `quota` match rules on fillers, and check
/// that one more is refused, as `hytte-bus`'s `tests/rule_lost.rs` and
/// `bluetooth::agent`'s `real_bus` do (#1710). Each filler is a rule with a
/// member nothing emits, distinct from every other and from any the shell
/// adds, since zbus sends one `AddMatch` per distinct rule per connection.
/// That every filler lands is how a test knows `conn` started with no rule
/// of its own; that the next is refused, that the broker enforces the quota.
/// The fillers hold their rules for as long as they live.
async fn use_up_quota(conn: &zbus::Connection, quota: u32) -> Vec<zbus::MessageStream> {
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
                        "filler {n} of {quota} was refused ({e}): the replacement connection did \
                         not start with an empty quota"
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

/// The #1710 reconnect: a replacement for the shell's own system connection,
/// built the way the supervisor builds one, whose whole quota of `quota`
/// match rules is spent on fillers ([`use_up_quota`]) before it is installed
/// where the supervisor installs one. The connection is swapped before the
/// epoch is bumped, so every subscription's rebuild can only find the new
/// connection, and be refused there. The fillers are returned, to be held
/// for as long as the broker is to refuse.
async fn reconnect_onto_a_spent_quota(address: &str, quota: u32) -> Vec<zbus::MessageStream> {
    let replacement = hytte_bus::test_support::connect(address)
        .await
        .expect("build the replacement connection");
    let fillers = use_up_quota(&replacement, quota).await;
    hytte_bus::test_support::pooled(hytte_bus::BusKind::System)
        .install_fresh_connection_for_test(replacement)
        .await;
    fillers
}

/// The service's three handles, and its task.
struct Service {
    links: Mutable<Vec<Link>>,
    source: Mutable<LinkSource>,
    task: tokio::task::JoinHandle<()>,
}

/// Run the production service task ([`super::run`]) on fresh handles.
fn spawn_service() -> Service {
    let links = Mutable::new(Vec::new());
    let source = Mutable::new(LinkSource::Unknown);
    let task = tokio::spawn(super::run(
        links.clone(),
        Mutable::new(None),
        source.clone(),
    ));
    Service {
        links,
        source,
        task,
    }
}

fn link_names(links: &Mutable<Vec<Link>>) -> Vec<String> {
    links.get_cloned().into_iter().map(|l| l.name).collect()
}

/// Wait until the service publishes `want` (link names) from `source`.
async fn wait_published(service: &Service, source: LinkSource, want: &[&str]) {
    let waited = tokio::time::timeout(BUDGET, async {
        loop {
            if service.source.get() == source && link_names(&service.links) == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        waited.is_ok(),
        "the service never published {want:?} from {source:?}; it has {:?} from {:?}",
        link_names(&service.links),
        service.source.get()
    );
}

/// What [`record`] saw: each published link list (by name) with the source
/// published beside it.
type Published = Arc<Mutex<Vec<(Vec<String>, LinkSource)>>>;

/// Record every link list and every source the service publishes from now
/// on, as the signals deliver them (a value that is replaced before the
/// recorder runs is not seen; one that stays is).
fn record(service: &Service) -> Published {
    use futures_signals::signal::SignalExt;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let task_seen = seen.clone();
    let both = futures_signals::map_ref! {
        let links = service.links.signal_cloned(),
        let source = service.source.signal() =>
        (links.iter().map(|l| l.name.clone()).collect::<Vec<_>>(), *source)
    };
    tokio::spawn(async move {
        let mut both = both.to_stream();
        while let Some(published) = both.next().await {
            task_seen.lock().expect("seen").push(published);
        }
    });
    seen
}

/// Where a test that calls [`refresh`] on its own sends the verdict, which
/// no stop watch reads (#1726).
fn no_watch() -> tokio::sync::watch::Sender<Manages> {
    tokio::sync::watch::channel(Manages::Yes).0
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
    let refreshed = refresh(&links, &primary, &source, &no_watch()).await;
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
/// error there is, the bus's answer would publish the last link in state
/// `Unknown` (what an unread state parses to), which is not what networkd
/// had.
///
/// The first round is the scripted networkd staying up, so the reads are
/// known to publish its two links when nothing goes wrong. The positive
/// control is a plain `ListLinks` ([`plain_list_links`]).
///
/// **Falsification:** drop `no_auto_start()` from `Describe` and the round
/// that leaves on `ListLinks` starts networkd; drop it from the
/// `OperationalState` read and the round that leaves on the last `Describe`
/// does; drop the state read's no-owner arm and that round publishes the
/// last link `Unknown`. `Describe`'s own no-owner arm does not show here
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
    refresh(&links, &primary, &source, &no_watch())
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
        let refreshed = refresh(&links, &primary, &source, &no_watch()).await;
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

// ── #1680: a networkd that starts after the shell, and NoReply mid-read ─────

/// The shell starts with networkd stopped and `NetworkManager` running, so
/// the probe picks `NetworkManager` and its watcher publishes `nm0`. Then a
/// networkd with no `.network` files starts (`systemctl start
/// systemd-networkd` on a `NetworkManager` box): it lists `lo`, `enp0s1` and
/// `wlan0`, every one `unmanaged`, and the working `NetworkManager` source is
/// kept (#1688). Until #1688 that networkd took over, because it lists links;
/// this step used to stand it in with a networkd listing none, which cannot
/// exist. Then a networkd starts that manages its links, and the link list
/// moves to it (#1680): `eth0` and `wlan0` from `Networkd`. The
/// `NetworkManager` watcher is stopped by then, so a device `NetworkManager`
/// adds afterwards is never even read. Nothing starts networkd: the broker
/// counts no activation until the positive control.
///
/// Each networkd starts only once the monitor has seen the watch read
/// networkd (after the probe's own read), so the switch comes from the
/// owner change, not from the read the subscription opens with. What the
/// service published on the way is recorded, and no recorded list is empty,
/// mixes the two sources' links, or is `NetworkManager`'s `nm0` labelled
/// `Networkd` (#1688: until then, publishing the label before the list was
/// green).
///
/// **Falsification:** never read networkd again after the watch's first
/// read (the owner wait replaced by `pending`) and the list stays `nm0`;
/// take over from `NetworkManager` on any answer, or on any listed link (the
/// rule until #1688), and the unmanaged networkd's links are published;
/// publish `LinkSource::Networkd` before networkd's list (300 ms before
/// `take_over`) and `nm0` is recorded labelled `Networkd`; keep the
/// `NetworkManager` watcher running after the switch (spawn it instead of
/// racing it) and it reads the device `NetworkManager` adds.
#[tokio::test(flavor = "multi_thread")]
async fn n3_a_networkd_that_starts_later_takes_over_from_networkmanager() {
    const TEST: &str = "n3_a_networkd_that_starts_later_takes_over_from_networkmanager";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let (nm, nm_calls) = fake_networkmanager(&address).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    // The probe's read, then the watch's first.
    wait_seen(&seen, LIST_LINKS, 2).await;
    assert_eq!(activations(), 0, "the probe or the watch started networkd");
    let published = record(&service);

    // A networkd that manages nothing: NetworkManager stays the source.
    let idle = scripted_networkd(&address, UNMANAGED_LINKS, None).await;
    idle.wait_read(1).await;
    // Let the service act on that answer before looking.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (vec!["nm0".to_owned()], LinkSource::NetworkManager),
        "a networkd that manages none of its links replaced a working NetworkManager source"
    );
    idle.conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");

    // A networkd that manages its links takes over.
    let networkd = scripted_networkd(&address, TWO_LINKS, None).await;
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    let nm_asked = nm_calls.lock().expect("calls").len();

    // NetworkManager adds a device: nothing reads it any more.
    nm.emit_signal(
        None::<zbus::names::BusName<'_>>,
        NM_PATH,
        NM_NAME,
        "DeviceAdded",
        &(OwnedObjectPath::try_from(NM_DEVICE).expect("a path"),),
    )
    .await
    .expect("emit DeviceAdded");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        nm_calls.lock().expect("calls").len(),
        nm_asked,
        "the NetworkManager watcher still ran after the switch"
    );
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (
            vec!["eth0".to_owned(), "wlan0".to_owned()],
            LinkSource::Networkd
        ),
    );

    let published = published.lock().expect("published").clone();
    for (links, source) in &published {
        assert!(
            !links.is_empty(),
            "an empty list was published: {published:?}"
        );
        let nm_links = links.iter().any(|l| l == "nm0");
        let networkd_links = links.iter().any(|l| l == "eth0" || l == "wlan0");
        assert!(
            !(nm_links && networkd_links),
            "a list mixing both sources was published: {published:?}"
        );
        assert!(
            !(nm_links && *source == LinkSource::Networkd),
            "NetworkManager's list was published labelled Networkd: {published:?}"
        );
        assert_ne!(
            *source,
            LinkSource::Unknown,
            "the switch retracted the source on the way: {published:?}"
        );
    }
    assert!(
        published
            .iter()
            .any(|(links, source)| links == &["nm0"] && *source == LinkSource::NetworkManager),
        "the recorder never saw the NetworkManager reading it started on: {published:?}"
    );
    assert_eq!(activations(), 0, "nothing was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The shell starts with neither networkd nor `NetworkManager` running, so
/// the probe finds no link manager and publishes `Unavailable`. A networkd
/// that starts later takes the link list over (#1680); until #1680 the
/// session stayed at no source until the shell restarted. Nothing starts
/// networkd on the way.
///
/// **Falsification:** never read networkd again after the watch's first
/// read (the owner wait replaced by `pending`) and the source stays
/// `Unavailable`. (Reading networkd before the subscription's rule is in
/// place changes nothing here: that order is pinned by
/// `the_watch_reads_networkd_only_once_its_rule_is_in_place`.)
#[tokio::test(flavor = "multi_thread")]
async fn n4_a_networkd_that_starts_later_takes_over_from_no_source() {
    const TEST: &str = "n4_a_networkd_that_starts_later_takes_over_from_no_source";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Unavailable, &[]).await;
    wait_seen(&seen, LIST_LINKS, 2).await;

    let networkd = scripted_networkd(&address, TWO_LINKS, None).await;
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    assert_eq!(activations(), 0, "nothing was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// networkd drops off the bus while the last link's state read is in
/// flight. The bus answers that call `NoReply` (#1680, measured here), not
/// `NameHasNoOwner`, which only the calls sent after it left get. The read
/// fails as a whole, so a refresh keeps the links it had and marks them
/// unanswered, instead of publishing the last link in state `Unknown` from
/// `Networkd`. It is not read as networkd not running: that stays the
/// no-owner answer. Nothing starts networkd.
///
/// **Falsification:** drop the `NoReply` arm of `ends_the_read` and the
/// refresh publishes `wlan0` in state `Unknown`; let `networkd_not_running`
/// accept `NoReply` and the assertion on the error fails.
#[tokio::test(flavor = "multi_thread")]
async fn n5_networkd_leaving_with_a_call_in_flight_keeps_the_links() {
    const TEST: &str = "n5_networkd_leaving_with_a_call_in_flight_keeps_the_links";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let ScriptedNetworkd {
        conn: _networkd,
        calls,
        ..
    } = scripted_networkd(&address, TWO_LINKS, Some(("Get", 2, Leave::Disconnect))).await;
    let links = published_before();
    let primary = Mutable::new(None);
    let source = Mutable::new(LinkSource::Networkd);
    let before = link_view(&links);

    let refreshed = tokio::time::timeout(BUDGET, refresh(&links, &primary, &source, &no_watch()))
        .await
        .expect("the refresh ended");
    let asked = calls.lock().expect("calls").clone();
    assert_eq!(
        asked,
        ["ListLinks", "Describe", "Get", "Describe", "Get"],
        "networkd was not read up to the last state read"
    );
    assert_eq!(activations(), 0, "the read started networkd");
    assert_eq!(
        link_view(&links),
        before,
        "a read cut short by networkd leaving changed the links: {refreshed:?}"
    );
    assert_eq!(source.get(), LinkSource::Unknown);
    let error = refreshed.expect_err("a read cut short is a failed refresh");
    let answer = error.downcast_ref::<hytte_bus::BusError>();
    assert!(
        matches!(
            answer,
            Some(hytte_bus::BusError::Permanent { dbus_name: Some(name), .. })
                if name == "org.freedesktop.DBus.Error.NoReply"
        ),
        "the call in flight was not answered NoReply: {error:?}"
    );
    println!("measured: {answer:?}");
    assert!(
        !networkd_not_running(&error),
        "NoReply was read as networkd not running"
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

// ── #1688: listing a link is not managing it ────────────────────────────────

/// A hole in the watch's own subscription reads networkd again (#1688). The
/// shell starts with `NetworkManager` running and a networkd that manages
/// nothing ([`UNMANAGED_LINKS`]), so the probe picks `NetworkManager` and the
/// watch, reading networkd once, keeps it. Then networkd takes a link on
/// without changing hands (a `.network` file added and reloaded,
/// [`ONE_MANAGED`]): no owner change, so nothing reads it, which is checked.
/// Then the shell's system-bus connection reconnects
/// (`hytte_bus::test_support::pooled(..).reconnect_for_test()`), so the
/// subscription is rebuilt and sends its `Resubscribed` marker: an owner
/// change may have fallen into that hole. The watch reads networkd again on
/// the marker and the link list moves to it. Before it reads, it asks the
/// bus whether `NetworkManager` still has its name, since an owner change
/// of `NetworkManager`'s may have fallen into the hole too (#1725 review,
/// LOW 3).
///
/// The unit test `a_marker_reads_networkd_again` hands `takeover_reading` its
/// markers itself, so it cannot see what `until_networkd_takes_over` does with
/// the production subscription; here the marker is the bus's own.
///
/// **Falsification:** read the subscription as `sub.events().map(SignalItem::Event)`
/// in `until_networkd_takes_over` (every marker mapped away) and the watch
/// never reads networkd again: the list stays `nm0`. Ask about
/// `NetworkManager` on the idle timer alone (the watch before the review)
/// and the bus sees one question ahead of the third `ListLinks`, not two.
#[tokio::test(flavor = "multi_thread")]
async fn n6_a_hole_in_the_watch_reads_networkd_again() {
    const TEST: &str = "n6_a_hole_in_the_watch_reads_networkd_again";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let (_nm, _) = fake_networkmanager(&address).await;
    let networkd = scripted_networkd(&address, UNMANAGED_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    // The probe's read, then the watch's first, both answered.
    wait_seen(&seen, LIST_LINKS, 2).await;
    networkd.wait_read(2).await;

    // networkd takes `enp0s1` on: nothing reads it without a sign.
    *networkd.links.lock().expect("links") = ONE_MANAGED.to_vec();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        count(&seen, LIST_LINKS),
        2,
        "networkd was read again with no owner change and no hole"
    );
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (vec!["nm0".to_owned()], LinkSource::NetworkManager)
    );

    // A hole: the shell's system bus connection is replaced.
    hytte_bus::test_support::pooled(hytte_bus::BusKind::System)
        .reconnect_for_test()
        .await;
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    // The hole asked the bus whether `NetworkManager` still has its name
    // before it read networkd (#1725 review, LOW 3): the watch's first
    // question, then the hole's, ahead of the third `ListLinks`.
    assert_eq!(
        count_before(&seen, NM_HAS_OWNER, (LIST_LINKS, 3)),
        2,
        "the hole did not ask whether NetworkManager has its name before it read networkd: \
         {:?}",
        seen.lock().expect("seen")
    );
    assert_eq!(activations(), 0, "nothing was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The start-up probe prefers networkd only when it manages a link (#1688).
/// With `NetworkManager` running, a networkd that lists only links it leaves
/// alone ([`UNMANAGED_LINKS`], what a `NetworkManager` box's networkd lists)
/// gives `NetworkManager`; once it manages one of them ([`ONE_MANAGED`]) it
/// gives networkd, `NetworkManager` or not, so a host networkd manages is
/// unchanged. A link networkd has not decided about yet ([`ONE_PENDING`])
/// or whose `Describe` it refused ([`ONE_UNREAD`]) is no reason to prefer
/// it either; the mid-session watch reads it again instead. Nor is a link
/// configured only by systemd's own `80-container-ve.network`
/// ([`CONTAINER_HOST`]), though the same file in `/run/systemd/network`
/// ([`CONTAINER_HOST_RUN`]) is the operator's, and is. Nor is a link
/// networkd failed before it looked for a `.network` file
/// ([`ONE_FAILED_UNMATCHED`]). With no `NetworkManager`, the networkd that manages nothing, or nothing yet, is
/// still picked, as before: it answered, and nothing else can. Nothing
/// starts networkd.
///
/// **Falsification:** go back to "networkd lists a link" in
/// `networkd_manages` (`Yes` for any non-empty reading) and the first probe
/// picks networkd; drop `configured` from `AdministrativeState::is_managed`
/// and the second picks `NetworkManager`; return `Networkd` from the probe
/// on `Manages::NotYet` as well as `Yes` and the pending and unread rows
/// pick networkd; count an unread state as managed and the unread row does;
/// accept systemd's own files in `is_networkds_own` and the container host
/// does; count a managed link that names no file and the failed one picks
/// networkd; count every `/run` path as systemd's and its `/run` copy picks
/// `NetworkManager`.
#[tokio::test(flavor = "multi_thread")]
async fn n7_the_probe_prefers_networkd_only_when_it_manages_a_link() {
    const TEST: &str = "n7_the_probe_prefers_networkd_only_when_it_manages_a_link";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let nm = zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .expect("the scripted NetworkManager connects");
    nm.request_name(NM_NAME)
        .await
        .expect("own org.freedesktop.NetworkManager");
    let networkd = scripted_networkd(&address, UNMANAGED_LINKS, None).await;
    let probe = || async {
        tokio::time::timeout(BUDGET, probe_link_backend())
            .await
            .expect("the probe answered")
    };

    for (links, want, why) in [
        (
            UNMANAGED_LINKS,
            LinkBackend::NetworkManager,
            "a networkd that manages nothing was preferred to NetworkManager",
        ),
        (
            ONE_MANAGED,
            LinkBackend::Networkd,
            "a networkd that manages a link was not preferred",
        ),
        (
            ONE_PENDING,
            LinkBackend::NetworkManager,
            "a networkd with a link still pending was preferred to NetworkManager",
        ),
        (
            ONE_UNREAD,
            LinkBackend::NetworkManager,
            "a networkd whose Describe failed was preferred to NetworkManager",
        ),
        (
            ONE_FAILED_UNMATCHED,
            LinkBackend::NetworkManager,
            "a networkd with a link failed before any .network file was preferred to \
             NetworkManager",
        ),
        (
            CONTAINER_HOST,
            LinkBackend::NetworkManager,
            "a networkd configuring only a container's link with systemd's own file was \
             preferred to NetworkManager",
        ),
        (
            CONTAINER_HOST_RUN,
            LinkBackend::Networkd,
            "a networkd configuring a link with an operator's file was not preferred",
        ),
    ] {
        *networkd.links.lock().expect("links") = links.to_vec();
        assert_eq!(probe().await, want, "with NetworkManager: {why}");
    }

    nm.release_name(NM_NAME)
        .await
        .expect("release org.freedesktop.NetworkManager");
    for links in [UNMANAGED_LINKS, ONE_PENDING, CONTAINER_HOST] {
        *networkd.links.lock().expect("links") = links.to_vec();
        assert_eq!(
            probe().await,
            LinkBackend::Networkd,
            "with no NetworkManager, a networkd that answered was not picked ({links:?})"
        );
    }
    assert_eq!(activations(), 0, "the probe started networkd");

    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1688: a networkd that stops mid-session ────────────────────────────────

/// The stop watch asking the bus whether networkd's name has an owner, as
/// [`monitor`] records it: every `NETWORKD_RECHECK` while networkd runs on a
/// bus without the watch's rule (n14), or since a reconnect cost it (n23,
/// #1710), and, without the rule, before it reads `NetworkManager` on a
/// timer and every `NETWORKD_RECHECK` while neither daemon runs (the #1738
/// review). Until the #1718 review it was also
/// the watch's first question, and until its re-review what a hole while
/// networkd was away asked.
const NETWORKD_HAS_OWNER: &str = "org.freedesktop.DBus NameHasOwner org.freedesktop.network1";

/// Wait until the stop watch has read networkd's links for the first time,
/// which it does once its rule is in place, so a networkd that loses its
/// name, or a `NetworkManager` that takes its own, after this is seen doing
/// so (#1718 review, LOW-3: the watch asked `NameHasOwner` there before).
/// On a networkd whose probe picked it, that is the fourth `ListLinks`: the
/// probe's, the seed's and `listen`'s first refresh come before it or beside
/// it, and `listen`'s next is 5 s off.
async fn wait_stop_watch(seen: &Mutex<Vec<String>>) {
    wait_seen(seen, LIST_LINKS, 4).await;
}

/// `GetDevices` to `NetworkManager`'s name, as [`monitor`] records it: the
/// first call of every read of its links.
const NM_GET_DEVICES: &str = "org.freedesktop.NetworkManager GetDevices";

/// A watch asking the bus whether `NetworkManager`'s name has an owner, as
/// [`monitor`] records it. The takeover watch asks it from
/// `NetworkManager` once its rule is in place, before it first waits
/// (#1718 re-review, LOW 2), at a hole (#1725 review) and, while its rule
/// is not in, every `NETWORKD_RECHECK` and before every read (#1724; n25,
/// #1710, the #1738 review). The stop watch asks it once per change of
/// `listen`'s verdict that is not back to `Manages::Yes` (networkd no
/// longer manages a link, undecided or not), before it reads anything for
/// it (#1726), and, while its rule is not in, at each question on its timer
/// beside such a networkd (#1710) and every `NETWORKD_RECHECK` while
/// neither daemon runs (the #1738 review).
const NM_HAS_OWNER: &str = "org.freedesktop.DBus NameHasOwner org.freedesktop.NetworkManager";

/// Whether a recorded link list is `NetworkManager`'s (`nm0`) and whether it
/// is networkd's (`eth0`, `wlan0`).
fn whose(links: &[String]) -> (bool, bool) {
    (
        links.iter().any(|l| l == "nm0"),
        links.iter().any(|l| l == "eth0" || l == "wlan0"),
    )
}

/// The shell starts on a networkd that manages its links, with
/// `NetworkManager` running too, so the probe picks networkd. networkd stops
/// (gives its name up). For the grace period the panel keeps networkd's
/// links and `NetworkManager` is not read; then the link list moves to
/// `NetworkManager`: `nm0` from `NetworkManager`, where until #1688
/// networkd's links stayed, marked unanswered, until the shell restarted.
/// networkd comes back managing its links and takes the list over again, as
/// from a probe that picked `NetworkManager` (#1680). Nothing starts
/// networkd.
///
/// Everything the service published from just before the stop on is
/// recorded. No recorded list is empty or mixes the two sources' links,
/// `nm0` is never labelled `Networkd`, and up to networkd's return
/// networkd's links are never labelled `NetworkManager`. (The switch to
/// networkd writes its list before its label, as it always has, so a
/// recorder can catch networkd's list beside the `NetworkManager` label for
/// the length of those writes; n3 holds that switch to what it promises.)
///
/// **Falsification:** never switch back (the stop watch replaced by
/// `pending`) and the list stays networkd's; read `NetworkManager` at the
/// loss (no grace period) and it is read before half the grace period is
/// out; publish `LinkSource::NetworkManager` before `NetworkManager`'s list
/// (300 ms before `fall_back`) and networkd's links are recorded labelled
/// `NetworkManager`.
#[tokio::test(flavor = "multi_thread")]
async fn n8_a_networkd_that_stops_falls_back_to_networkmanager() {
    const TEST: &str = "n8_a_networkd_that_stops_falls_back_to_networkmanager";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let (_nm, nm_calls) = fake_networkmanager(&address).await;
    let networkd = scripted_networkd(&address, TWO_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    let published = record(&service);

    // networkd stops.
    let stopped = tokio::time::Instant::now();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    tokio::time::sleep(NETWORKD_STOP_GRACE / 2).await;
    assert_eq!(
        count(&seen, NM_GET_DEVICES),
        0,
        "NetworkManager was read before the grace period was out"
    );
    assert_eq!(
        link_names(&service.links),
        ["eth0", "wlan0"],
        "networkd's links were replaced before the grace period was out"
    );
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    assert!(
        stopped.elapsed() >= NETWORKD_STOP_GRACE,
        "the list moved {:?} after networkd stopped",
        stopped.elapsed()
    );
    let to_networkmanager = published.lock().expect("published").clone();

    // networkd comes back, managing its links: it takes over again.
    assert!(
        !nm_calls.lock().expect("calls").is_empty(),
        "the scripted NetworkManager was never read"
    );
    networkd
        .conn
        .request_name(NETWORKD_NAME)
        .await
        .expect("own org.freedesktop.network1 again");
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;

    for (links, source) in &to_networkmanager {
        let (_, networkd_links) = whose(links);
        assert!(
            !(networkd_links && *source == LinkSource::NetworkManager),
            "networkd's list was published labelled NetworkManager: {to_networkmanager:?}"
        );
    }
    assert!(
        to_networkmanager
            .iter()
            .any(|(links, source)| links == &["eth0", "wlan0"] && *source == LinkSource::Unknown),
        "the recorder never saw networkd's links marked unanswered: {to_networkmanager:?}"
    );
    let published = published.lock().expect("published").clone();
    for (links, source) in &published {
        let (nm_links, networkd_links) = whose(links);
        assert!(
            !links.is_empty(),
            "an empty list was published: {published:?}"
        );
        assert!(
            !(nm_links && networkd_links),
            "a list mixing both sources was published: {published:?}"
        );
        assert!(
            !(nm_links && *source == LinkSource::Networkd),
            "NetworkManager's list was published labelled Networkd: {published:?}"
        );
    }
    assert!(
        published
            .iter()
            .any(|(links, source)| links == &["nm0"] && *source == LinkSource::NetworkManager),
        "the recorder never saw the NetworkManager reading: {published:?}"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The shell starts on a networkd that manages its links, and no
/// `NetworkManager` runs, though the broker can start one
/// ([`NmActivation::Counted`]). networkd stops. After the grace period the
/// watch reads `NetworkManager`, sent `no_auto_start()`, so the bus answers
/// that nothing owns it instead of starting it, and networkd's links stay,
/// marked unanswered, as they did before #1688. Then a `NetworkManager`
/// starts while networkd is still away, and the link list moves to it.
///
/// **Falsification:** drop `no_auto_start()` from `networkd_nm`'s
/// `GetDevices` and the read starts `NetworkManager`; ignore
/// `NetworkManager` gaining its name while it is absent and the list stays
/// networkd's.
#[tokio::test(flavor = "multi_thread")]
async fn n9_with_no_networkmanager_a_stopped_networkds_links_stay() {
    const TEST: &str = "n9_with_no_networkmanager_a_stopped_networkds_links_stay";
    let Some(address) = in_child(TEST) else {
        return run_in_child_on(TEST, NmActivation::Counted).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, TWO_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    wait_stop_watch(&seen).await;

    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    // The watch reads NetworkManager once the grace period is out.
    wait_seen(&seen, NM_GET_DEVICES, 1).await;
    // Let the service act on the answer before looking.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(nm_activations(), 0, "the read started NetworkManager");
    assert_eq!(
        count(&seen, NM_GET_DEVICES),
        1,
        "a NetworkManager that is not running was read again with nothing to say it started"
    );
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (
            vec!["eth0".to_owned(), "wlan0".to_owned()],
            LinkSource::Unknown
        ),
        "with no NetworkManager, networkd's last links were not kept, marked unanswered"
    );

    // A NetworkManager starts while networkd is away: the list moves to it.
    let (nm, _) = fake_networkmanager(&address).await;
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    assert_eq!(nm_activations(), 0, "NetworkManager was started on the way");
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    nm.release_name(NM_NAME)
        .await
        .expect("release org.freedesktop.NetworkManager");
    let plain = plain_get_devices().await;
    assert_eq!(
        nm_activations(),
        1,
        "the control: a plain GetDevices starts NetworkManager ({:?})",
        plain.err()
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

/// The shell starts on a networkd that manages its links, with
/// `NetworkManager` running too. networkd restarts: it gives its name up and
/// takes it back a second later, well within the grace period. The watch
/// reads networkd once it is back (#1718 review) and finds it managing its
/// links, so the panel stays on networkd: `NetworkManager` is never read,
/// its list is never published, and once the grace period is out the list
/// is networkd's, labelled `Networkd`.
///
/// **Falsification:** read `NetworkManager` at the loss (no grace period),
/// or let networkd's owner not end the grace period, and `NetworkManager` is
/// read and `nm0` published.
#[tokio::test(flavor = "multi_thread")]
async fn n10_a_networkd_restarted_within_the_grace_period_is_kept() {
    const TEST: &str = "n10_a_networkd_restarted_within_the_grace_period_is_kept";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let (_nm, nm_calls) = fake_networkmanager(&address).await;
    let networkd = scripted_networkd(&address, TWO_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    let published = record(&service);

    let stopped = tokio::time::Instant::now();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    tokio::time::sleep(Duration::from_secs(1)).await;
    networkd
        .conn
        .request_name(NETWORKD_NAME)
        .await
        .expect("own org.freedesktop.network1 again");

    // Past the end of the grace period that loss started, with room.
    tokio::time::sleep_until(stopped + NETWORKD_STOP_GRACE + Duration::from_secs(3)).await;
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    assert_eq!(
        count(&seen, NM_GET_DEVICES),
        0,
        "NetworkManager was read for a networkd that restarted"
    );
    assert!(
        nm_calls.lock().expect("calls").is_empty(),
        "the scripted NetworkManager was asked something"
    );
    let published = published.lock().expect("published").clone();
    assert!(
        published
            .iter()
            .all(|(links, _)| links == &["eth0", "wlan0"]),
        "the panel left networkd's links for a restart: {published:?}"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1713 review: a NetworkManager that leaves mid-read ─────────────────────

/// A device `GetAll` to `NetworkManager`'s name, as [`monitor`] records it:
/// the first call of a read once `GetDevices` has answered.
const NM_DEVICE_GET_ALL: &str =
    "org.freedesktop.NetworkManager GetAll org.freedesktop.NetworkManager.Device";

/// A `NetworkManager` that answers `GetDevices` with one device and has left
/// by the time that device is read, the way `how` says: it gives its name up
/// before it answers `GetDevices`, so the device's `GetAll` meets no owner
/// ([`Leave::Release`]), or it answers and drops off the bus when the
/// `GetAll` arrives, which the bus answers `NoReply` ([`Leave::Disconnect`]).
/// Returns the members it was sent.
async fn leaving_networkmanager(address: &str, how: Leave) -> Arc<Mutex<Vec<String>>> {
    let conn = zbus::connection::Builder::address(address)
        .build()
        .await
        .expect("the leaving NetworkManager connects");
    let mut stream = zbus::MessageStream::from(&conn);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (task_conn, task_calls) = (conn.clone(), calls.clone());
    tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let hdr = msg.header();
            let member = hdr.member().map(ToString::to_string).unwrap_or_default();
            task_calls.lock().expect("calls").push(member.clone());
            match (member.as_str(), how) {
                ("GetDevices", _) => {
                    if how == Leave::Release {
                        let _ = task_conn.release_name(NM_NAME).await;
                    }
                    let devices = vec![OwnedObjectPath::try_from(NM_DEVICE).expect("a path")];
                    let _ = task_conn.reply(&hdr, &devices).await;
                }
                ("GetAll", Leave::Disconnect) => {
                    let _ = task_conn.close().await;
                    return;
                }
                _ => {
                    let _ = task_conn
                        .reply_error(&hdr, "org.freedesktop.DBus.Error.UnknownMethod", &"no")
                        .await;
                }
            }
        }
    });
    conn.request_name(NM_NAME)
        .await
        .expect("own org.freedesktop.NetworkManager");
    calls
}

/// The body of n11 and n12: networkd stops, and the `NetworkManager` the
/// watch reads after the grace period leaves as `how` says, between
/// `GetDevices` and its device's `GetAll`. The watch reads it `reads` times
/// in all. Nothing it answered is published: networkd's last links stay,
/// marked unanswered, as with no `NetworkManager` at all (n9).
async fn a_networkmanager_leaving_mid_read(address: &str, how: Leave, reads: usize) {
    let seen = monitor(address).await;
    let nm_calls = leaving_networkmanager(address, how).await;
    let networkd = scripted_networkd(address, TWO_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    let published = record(&service);

    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    wait_seen(&seen, NM_GET_DEVICES, reads).await;
    // Let the service act on the last answer before looking.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        count(&seen, NM_DEVICE_GET_ALL) >= 1,
        "the read never got to the device, so this test shows nothing: {:?}",
        seen.lock().expect("seen")
    );
    assert_eq!(
        count(&seen, NM_GET_DEVICES),
        reads,
        "NetworkManager was read again with nothing to say it is back (it was sent {:?})",
        nm_calls.lock().expect("calls")
    );
    let published = published.lock().expect("published").clone();
    assert!(
        published.iter().all(|(links, _)| !links.is_empty()),
        "an empty list was published: {published:?}"
    );
    assert!(
        published
            .iter()
            .all(|(_, source)| *source != LinkSource::NetworkManager),
        "a reading NetworkManager never finished was published as its answer: {published:?}"
    );
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (
            vec!["eth0".to_owned(), "wlan0".to_owned()],
            LinkSource::Unknown
        ),
        "networkd's last links were not kept, marked unanswered"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");
    service.task.abort();
}

/// networkd stops, and the `NetworkManager` the watch then reads gives its
/// name up after answering `GetDevices`, so its device's `GetAll` meets no
/// owner (#1713 review, LOW-1). That read fails as a whole, on the bus's
/// no-owner answer, which is `NetworkManager` not running: the watch waits
/// for a sign and reads it once only. The review measured the read
/// answering `Ok([])` instead, and the list ending on `[]` from an
/// answering source.
///
/// **Falsification:** let `link_from_device` leave the device out on the
/// no-owner answer (`Ok(None)`, the rule before the review) and the
/// recording ends on `([], NetworkManager)`.
#[tokio::test(flavor = "multi_thread")]
async fn n11_a_networkmanager_that_leaves_mid_read_is_not_its_answer() {
    const TEST: &str = "n11_a_networkmanager_that_leaves_mid_read_is_not_its_answer";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    a_networkmanager_leaving_mid_read(&address, Leave::Release, 1).await;
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// n11 with the `NetworkManager` dropping off the bus while its device's
/// `GetAll` is in flight, which the bus answers `NoReply` (#1713 review,
/// LOW-1). That read fails as a whole too. `NoReply` is not the no-owner
/// answer, so the watch reads `NetworkManager` again 10 s later
/// (`NmFailed`), which then meets no owner and waits for a sign: two reads.
///
/// **Falsification:** let `link_from_device` leave the device out on
/// `NoReply` and the first read publishes `([], NetworkManager)`.
#[tokio::test(flavor = "multi_thread")]
async fn n12_a_networkmanager_that_drops_off_mid_read_is_not_its_answer() {
    const TEST: &str = "n12_a_networkmanager_that_drops_off_mid_read_is_not_its_answer";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    a_networkmanager_leaving_mid_read(&address, Leave::Disconnect, 2).await;
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1713 review: a networkd that stops before the seed ────────────────────

/// The start-up probe finds networkd managing its links, with
/// `NetworkManager` running too, and networkd gives its name up as the seed
/// reads it (its second `ListLinks`, the probe's being the first), so the
/// seed's read fails and `seed_links` retries it, without end
/// (`STARTUP_REFRESH_RETRY`). The seed runs beside the watch for networkd
/// stopping (#1713 review, LOW-2), which sees networkd gone and moves the
/// list to `NetworkManager` after the grace period, dropping the seed with
/// it: its retries stop. Until #1688 the seed ran before anything watched,
/// and retried for the rest of the session.
///
/// **Falsification:** await the seed before `until_networkd_stops` (outside
/// the race) and the list never moves to `NetworkManager`.
#[tokio::test(flavor = "multi_thread")]
async fn n13_a_networkd_that_stops_before_the_seed_falls_back() {
    const TEST: &str = "n13_a_networkd_that_stops_before_the_seed_falls_back";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let (_nm, _) = fake_networkmanager(&address).await;
    let _networkd =
        scripted_networkd(&address, TWO_LINKS, Some(("ListLinks", 2, Leave::Release))).await;
    let service = spawn_service();
    let published = record(&service);
    let started = tokio::time::Instant::now();

    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    assert!(
        started.elapsed() >= NETWORKD_STOP_GRACE,
        "the list moved {:?} after the seed started, inside the grace period",
        started.elapsed()
    );
    assert!(
        count(&seen, LIST_LINKS) >= 4,
        "the seed was not retried, so it never failed and this test shows nothing (the \
         probe, the seed and the stop watch's first read are three): {:?}",
        seen.lock().expect("seen")
    );
    let to_networkmanager = published.lock().expect("published").clone();
    assert!(
        to_networkmanager
            .iter()
            .all(|(_, source)| *source != LinkSource::Networkd),
        "a seed was published, so networkd was not gone by then: {to_networkmanager:?}"
    );

    // The seed went with the switch: no `ListLinks` of its own follows. The
    // takeover watch's first read is the one `ListLinks` after the switch,
    // and it is in by the time a second has passed.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after_switch = count(&seen, LIST_LINKS);
    // Longer than the seed's longest retry interval (8 s).
    tokio::time::sleep(Duration::from_secs(9)).await;
    assert_eq!(
        count(&seen, LIST_LINKS),
        after_switch,
        "networkd was read again after the switch: the seed is still retrying"
    );
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (vec!["nm0".to_owned()], LinkSource::NetworkManager)
    );
    assert_eq!(activations(), 0, "networkd was started on the way");
    service.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1713 review: a bus that refuses the owner rule ─────────────────────────

/// On a bus that refuses every match rule (`max_match_rules_per_connection`
/// 0), so the stop watch's `NameOwnerChanged` rule is never installed, a
/// networkd that stops is still replaced by `NetworkManager` (#1713 review,
/// LOW-3). The watch reads networkd once its wait for the rule is out
/// (`NETWORKD_RECHECK`), and while networkd runs asks for its owner every
/// `NETWORKD_RECHECK` after that (the first question, before the #1718
/// review); the answer that finds it gone starts the grace period. The review found the watch waiting for the rule with no
/// deadline: it never asked, and never fell back. The scripted daemons take
/// their names with a bare `RequestName`, since zbus's adds match rules.
///
/// **Falsification:** wait for the rule with no deadline and the bus never
/// sees the watch's `NameHasOwner`; drop the timer from the stop watch's
/// `Running` wait and the list stays networkd's, marked unanswered.
#[tokio::test(flavor = "multi_thread")]
async fn n14_on_a_bus_that_refuses_the_owner_rule_a_networkd_that_stops_falls_back() {
    const TEST: &str = "n14_on_a_bus_that_refuses_the_owner_rule_a_networkd_that_stops_falls_back";
    let Some(address) = in_child(TEST) else {
        return run_in_child_refusing_rules(TEST).await;
    };
    let seen = monitor(&address).await;
    let (nm, _) = serve_networkmanager(&address).await;
    own_without_rules(&nm, NM_NAME).await;
    let networkd = serve_networkd(&address, TWO_LINKS, None).await;
    own_without_rules(&networkd.conn, NETWORKD_NAME).await;
    let started = tokio::time::Instant::now();
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;

    // The control: the broker refuses the rule.
    let control = super::name_owner_changed();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), control.subscribed())
            .await
            .is_err(),
        "the broker installed a NameOwnerChanged rule, so this test shows nothing"
    );
    // The watch asks once its wait for the rule is out and it has read
    // networkd.
    wait_seen(&seen, NETWORKD_HAS_OWNER, 1).await;
    assert!(
        started.elapsed() >= super::NETWORKD_RECHECK,
        "the watch asked {:?} in, before its wait for the rule was out",
        started.elapsed()
    );

    // networkd stops after that question, unseen by any rule.
    let stopped = tokio::time::Instant::now();
    release_without_rules(&networkd.conn, NETWORKD_NAME).await;
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    assert!(
        stopped.elapsed() >= NETWORKD_STOP_GRACE,
        "the list moved {:?} after networkd stopped, inside the grace period",
        stopped.elapsed()
    );
    assert!(
        count(&seen, NETWORKD_HAS_OWNER) >= 2,
        "the watch did not ask again: {:?}",
        seen.lock().expect("seen")
    );
    assert_eq!(activations(), 0, "networkd was started on the way");
    service.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1688: a NetworkManager that starts beside a networkd that manages nothing

/// Whether a recorded link list is `NetworkManager`'s (`nm0`) and whether it
/// is the scripted networkd's when it lists [`UNMANAGED_LINKS`] or one of
/// its variants (`lo`, `enp0s1`, `wlan0`).
fn whose_unmanaged(links: &[String]) -> (bool, bool) {
    (
        links.iter().any(|l| l == "nm0"),
        links
            .iter()
            .any(|l| l == "lo" || l == "enp0s1" || l == "wlan0"),
    )
}

/// What every switch here must hold to, over everything `published`
/// recorded: no list is empty or mixes the two sources' links, and `nm0` is
/// never labelled `Networkd`.
fn assert_never_empty_mixed_or_mislabelled(published: &[(Vec<String>, LinkSource)]) {
    for (links, source) in published {
        let (nm_links, networkd_links) = whose_unmanaged(links);
        assert!(
            !links.is_empty(),
            "an empty list was published: {published:?}"
        );
        assert!(
            !(nm_links && networkd_links),
            "a list mixing both sources was published: {published:?}"
        );
        assert!(
            !(nm_links && *source == LinkSource::Networkd),
            "NetworkManager's list was published labelled Networkd: {published:?}"
        );
    }
}

/// The shell starts with no `NetworkManager` and a networkd that answers but
/// manages none of its links ([`UNMANAGED_LINKS`]), so the probe keeps
/// networkd (#1690: with no `NetworkManager`, an answering networkd is all
/// there is). Then a `NetworkManager` starts. networkd still runs, so the
/// grace period has nothing to do with it: the watch reads networkd, finds
/// it managing nothing, reads `NetworkManager`, and the link list moves to
/// it, `nm0` from `NetworkManager`, well inside what a stop would take.
/// Until this, the list stayed networkd's for the rest of the session.
///
/// It does not come back by itself: the takeover watch that runs from then
/// on reads networkd at once, finds it still managing nothing, and leaves
/// the list on `NetworkManager`. networkd restarted with a link it manages
/// ([`ONE_MANAGED`]) takes it over again by the takeover rule (#1680).
///
/// Everything published from just before `NetworkManager` started is
/// recorded: no list is empty or mixed, `nm0` is never labelled `Networkd`,
/// and up to the switch networkd's links are never labelled
/// `NetworkManager`. (The switch back to networkd writes its list before its
/// label, as n8 says.) Nothing starts networkd.
///
/// **Falsification:** ignore `NetworkManager` taking its name while
/// networkd runs (`(Running, NmOwned) → Running`, the rule before this) and
/// the list stays networkd's; take the list back on any answer from the
/// takeover watch and it returns to networkd at once; skip the takeover
/// watch's first read (or keep `listen` past the switch) and the count of
/// `ListLinks` since `NetworkManager` started is one short (one over).
/// Publishing
/// `LinkSource::NetworkManager` before `NetworkManager`'s list leaves this
/// test green (#1718 review, LOW-4): the recorder runs on another task and
/// sees a state between the switch's synchronous writes only by luck, and
/// catches it only with the writes 300 ms apart (n8). That order is pinned
/// write by write instead, through the recording seam, by
/// `networkd::tests::the_switch_to_networkmanager_never_mislabels_a_list`.
#[tokio::test(flavor = "multi_thread")]
async fn n15_a_networkmanager_that_starts_beside_an_idle_networkd_takes_the_list() {
    const TEST: &str = "n15_a_networkmanager_that_starts_beside_an_idle_networkd_takes_the_list";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, UNMANAGED_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    let published = record(&service);

    // NetworkManager starts just after one of `listen`'s 5 s polls (from
    // here on every `ListLinks` is one of them until NetworkManager starts),
    // so `listen`'s next is seconds off and every `ListLinks` from here to
    // the switch is the check's: then the count after the switch can tell
    // the takeover watch's read from a poll of `listen`'s (#1718 review).
    let polled = count(&seen, LIST_LINKS);
    wait_seen(&seen, LIST_LINKS, polled + 1).await;
    let poll = tokio::time::Instant::now();
    let before = count(&seen, LIST_LINKS);
    let started = tokio::time::Instant::now();
    let (_nm, nm_calls) = fake_networkmanager(&address).await;
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    assert!(
        started.elapsed() < NETWORKD_STOP_GRACE,
        "the list moved {:?} after NetworkManager started, as late as a stop would",
        started.elapsed()
    );
    assert!(
        poll.elapsed() < Duration::from_secs(4),
        "the switch came {:?} after `listen`'s poll, so one of its own may be in the count",
        poll.elapsed()
    );
    assert!(
        !nm_calls.lock().expect("calls").is_empty(),
        "the scripted NetworkManager was never read"
    );
    let to_networkmanager = published.lock().expect("published").clone();
    for (links, source) in &to_networkmanager {
        let (_, networkd_links) = whose_unmanaged(links);
        assert!(
            !(networkd_links && *source == LinkSource::NetworkManager),
            "networkd's list was published labelled NetworkManager: {to_networkmanager:?}"
        );
    }

    // It stays there: the takeover watch's first read finds networkd still
    // managing nothing. Longer than `listen`'s 5 s poll, which went with the
    // switch.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (vec!["nm0".to_owned()], LinkSource::NetworkManager),
        "the list went back to a networkd that manages nothing"
    );
    // Two reads since NetworkManager started, and no more: the check's,
    // before the switch, and the takeover watch's first, after it. `listen`
    // went with the switch, before its next poll was due.
    let after = count(&seen, LIST_LINKS);
    assert_eq!(
        after,
        before + 2,
        "networkd was not read once by the check and once by the takeover watch: {:?}",
        seen.lock().expect("seen")
    );
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        count(&seen, LIST_LINKS),
        after,
        "networkd was read again with nothing to say it changed: `listen` outlived the switch"
    );

    // networkd restarts managing `enp0s1`: it takes the list over again.
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    *networkd.links.lock().expect("links") = ONE_MANAGED.to_vec();
    networkd
        .conn
        .request_name(NETWORKD_NAME)
        .await
        .expect("own org.freedesktop.network1 again");
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;

    let published = published.lock().expect("published").clone();
    assert_never_empty_mixed_or_mislabelled(&published);
    assert!(
        published
            .iter()
            .any(|(links, source)| links == &["nm0"] && *source == LinkSource::NetworkManager),
        "the recorder never saw the NetworkManager reading: {published:?}"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The shell starts with no `NetworkManager` and a networkd that manages its
/// links ([`TWO_LINKS`]). A `NetworkManager` that starts then changes
/// nothing: networkd manages a link, which is the one case the probe prefers
/// networkd in whether `NetworkManager` runs or not, so `NetworkManager` is
/// not even read and the list stays networkd's, labelled `Networkd`.
///
/// **Falsification:** hand the list over on `NetworkManager` starting
/// whatever networkd manages (`Manages::Yes` read as `No` in
/// `Fallback::after_checking`) and `nm0` is published.
#[tokio::test(flavor = "multi_thread")]
async fn n16_a_networkmanager_that_starts_beside_a_managing_networkd_changes_nothing() {
    const TEST: &str =
        "n16_a_networkmanager_that_starts_beside_a_managing_networkd_changes_nothing";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, TWO_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    let published = record(&service);

    let (_nm, nm_calls) = fake_networkmanager(&address).await;
    // Longer than `listen`'s 5 s poll: the panel is live throughout.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (
            vec!["eth0".to_owned(), "wlan0".to_owned()],
            LinkSource::Networkd
        ),
        "a networkd that manages its links lost the list to a NetworkManager that started"
    );
    assert_eq!(
        count(&seen, NM_GET_DEVICES),
        0,
        "NetworkManager was read beside a networkd that manages a link"
    );
    assert!(
        nm_calls.lock().expect("calls").is_empty(),
        "the scripted NetworkManager was asked something"
    );
    let published = published.lock().expect("published").clone();
    assert!(
        published
            .iter()
            .all(|(links, source)| links == &["eth0", "wlan0"] && *source == LinkSource::Networkd),
        "the panel left networkd's links: {published:?}"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// The shell starts with no `NetworkManager` and a networkd that manages
/// nothing yet and has a link it has not decided about ([`ONE_PENDING`],
/// what a networkd that has just started lists). A `NetworkManager` starts:
/// that reading is undecided, so the list stays networkd's and
/// `NetworkManager` is not read. udev then answers and networkd leaves the
/// link alone ([`UNMANAGED_LINKS`]); the watch's re-read, 10 s after its
/// first, finds networkd managing nothing, and the list moves to
/// `NetworkManager`.
///
/// **Falsification:** read an undecided reading as nothing managed and the
/// list moves at once; as a link managed (no re-read) and it never moves.
#[tokio::test(flavor = "multi_thread")]
async fn n17_an_undecided_networkd_keeps_the_list_until_a_decided_reading() {
    const TEST: &str = "n17_an_undecided_networkd_keeps_the_list_until_a_decided_reading";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, ONE_PENDING, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    let published = record(&service);

    let started = tokio::time::Instant::now();
    let (_nm, _) = fake_networkmanager(&address).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (
            vec!["lo".to_owned(), "enp0s1".to_owned(), "wlan0".to_owned()],
            LinkSource::Networkd
        ),
        "the list left a networkd that has not decided about a link yet"
    );
    assert_eq!(
        count(&seen, NM_GET_DEVICES),
        0,
        "NetworkManager was read on an undecided reading"
    );

    // udev has answered, and networkd leaves `enp0s1` alone.
    *networkd.links.lock().expect("links") = UNMANAGED_LINKS.to_vec();
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    assert!(
        started.elapsed() >= super::NETWORKD_RECHECK,
        "the list moved {:?} after NetworkManager started, before the re-read was due",
        started.elapsed()
    );
    let published = published.lock().expect("published").clone();
    assert_never_empty_mixed_or_mislabelled(&published);
    for (links, source) in &published {
        let (_, networkd_links) = whose_unmanaged(links);
        assert!(
            !(networkd_links && *source == LinkSource::NetworkManager),
            "networkd's list was published labelled NetworkManager: {published:?}"
        );
    }
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1718 review: a NetworkManager that stops after taking the list ─────────

/// n15's start: no `NetworkManager`, and a networkd that answers but
/// manages none of its links ([`UNMANAGED_LINKS`]), so the probe keeps
/// networkd. The stop watch asks once whether `NetworkManager` has its
/// name, on `listen`'s first verdict, and reads nothing for it (#1726). A
/// `NetworkManager` starts and takes the list. Then:
///
/// - `NetworkManager` restarts, giving its name up and taking it back a
///   second later, well within the grace period: the list stays `nm0`,
///   and networkd is not even read;
/// - `NetworkManager` stops for good: once the grace period is out, the
///   takeover watch reads networkd and takes the list on its answer, by the
///   rule from no source, since nothing is left to keep the list for.
///
/// The review measured the list still `(["nm0"], Unknown)` 20 s after the
/// stop, beside a networkd that answered, with no read of networkd since
/// the switch (#1718 review, MED). Everything published from the restart
/// on is recorded: no list is empty or mixed, and `nm0` is never labelled
/// `Networkd`. Nothing starts networkd. (The broker cannot start
/// `NetworkManager` here: the start-up probe counts an activatable name as
/// present, and would not keep networkd.)
///
/// **Falsification:** leave `NetworkManager`'s name out of the takeover
/// watch and the list stays `nm0`; read networkd at the loss (no grace)
/// and the restart reads it and moves the list; hand
/// `until_networkd_takes_over` a question that answers `true` without the
/// bus and the bus never sees it asked.
#[tokio::test(flavor = "multi_thread")]
async fn n18_a_networkmanager_that_stops_after_the_switch_gives_the_list_back() {
    const TEST: &str = "n18_a_networkmanager_that_stops_after_the_switch_gives_the_list_back";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, UNMANAGED_LINKS, None).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    // The stop watch's one question: `listen`'s first verdict is that
    // networkd manages nothing, and the bus says `NetworkManager` has no
    // owner, so nothing is read for it (#1726).
    wait_seen(&seen, NM_HAS_OWNER, 1).await;

    let (nm, _) = fake_networkmanager(&address).await;
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    // The takeover watch's first read is in by then, and its one question
    // whether `NetworkManager` has its name: the production watch asks it
    // through the bus (#1718 re-review, LOW 2; the unit tests inject it).
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        count(&seen, NM_HAS_OWNER),
        2,
        "the stop watch and then the takeover watch did not ask once each whether \
         NetworkManager has its name: {:?}",
        seen.lock().expect("seen")
    );
    let published = record(&service);
    let before = count(&seen, LIST_LINKS);

    // NetworkManager restarts, within the grace period.
    let restarted = tokio::time::Instant::now();
    nm.release_name(NM_NAME)
        .await
        .expect("release org.freedesktop.NetworkManager");
    tokio::time::sleep(Duration::from_secs(1)).await;
    nm.request_name(NM_NAME)
        .await
        .expect("own org.freedesktop.NetworkManager again");
    tokio::time::sleep_until(restarted + NETWORKD_STOP_GRACE + Duration::from_secs(3)).await;
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    assert_eq!(
        count(&seen, LIST_LINKS),
        before,
        "networkd was read for a NetworkManager that restarted: {:?}",
        seen.lock().expect("seen")
    );
    let through_restart = published.lock().expect("published").clone();
    assert!(
        through_restart.iter().all(|(links, _)| links == &["nm0"]),
        "the list left NetworkManager for a restart: {through_restart:?}"
    );

    // NetworkManager stops for good, beside a networkd that still answers.
    let stopped = tokio::time::Instant::now();
    nm.release_name(NM_NAME)
        .await
        .expect("release org.freedesktop.NetworkManager");
    drop(nm);
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    assert!(
        stopped.elapsed() >= NETWORKD_STOP_GRACE,
        "the list moved {:?} after NetworkManager stopped, inside the grace period",
        stopped.elapsed()
    );
    let published = published.lock().expect("published").clone();
    assert_never_empty_mixed_or_mislabelled(&published);
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1722: a running networkd that starts managing a link ───────────────────

/// The shell starts with `NetworkManager` running and a networkd that
/// answers but manages none of its links ([`UNMANAGED_LINKS`]), so the probe
/// picks `NetworkManager` and the takeover watch runs from it. The watch's
/// first read finds networkd idle. Then networkd takes `enp0s1` on
/// ([`ONE_MANAGED`]) without changing hands: an operator added a `.network`
/// file and ran `networkctl reload`. Nothing on the bus says so to the watch
/// (it follows owner changes only, and the scripted networkd sends no
/// `PropertiesChanged`; `NETWORKD_IDLE_RECHECK` says why the watch does not
/// subscribe to one). The watch's idle re-read, a minute after its first
/// read and no sooner, finds the managed link, and the list moves to
/// networkd, labelled `Networkd` (#1722). Until #1722 it stayed `nm0` until
/// networkd next restarted.
///
/// The re-read asks nothing first: with the watch's rule in, a loss of
/// `NetworkManager`'s name reaches the watch as a sign or falls into a hole,
/// which asks (#1725 review, LOW 3; on a bus without the rule the re-read
/// asks, #1724). So the one question on the bus ahead of the third
/// `ListLinks` is the watch's first.
///
/// From the switch on, the list stays networkd's: the stop watch's first
/// read finds a link networkd manages, so `NetworkManager` is not read
/// again, and `listen`'s first verdict says the same, so the stop watch asks
/// nothing (#1726; under #1724 it asked when it started, a second question).
/// Everything published from just before the flip is recorded: no list is
/// empty or mixed, and `nm0` is never labelled `Networkd`. Nothing starts
/// networkd.
///
/// **Falsification:** drop the idle re-read's timer (the watch before
/// #1722) and the list stays `nm0`; time it with the fast re-check and
/// networkd is read again 10 s after the first read, before the lower bound;
/// switch on the re-read whatever networkd manages and the first read takes
/// the list at start-up; hand the takeover watch a question that answers
/// without the bus and the count of questions is short; let the stop watch
/// ask when it starts, as under #1724, and it is long.
#[tokio::test(flavor = "multi_thread")]
async fn n19_a_running_networkd_that_starts_managing_a_link_takes_the_list() {
    const TEST: &str = "n19_a_running_networkd_that_starts_managing_a_link_takes_the_list";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, UNMANAGED_LINKS, None).await;
    let (_nm, _) = fake_networkmanager(&address).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    // The probe's read, then the takeover watch's first, then its first
    // question whether `NetworkManager` has its name, after which it arms
    // the idle re-read: from here the re-read is a minute off.
    wait_seen(&seen, NM_HAS_OWNER, 1).await;
    let armed = tokio::time::Instant::now();
    assert_eq!(
        count(&seen, LIST_LINKS),
        2,
        "networkd was not read once by the probe and once by the takeover watch: {:?}",
        seen.lock().expect("seen")
    );
    let published = record(&service);

    // networkd takes `enp0s1` on while it runs: `networkctl reload`.
    *networkd.links.lock().expect("links") = ONE_MANAGED.to_vec();

    let bound = super::NETWORKD_IDLE_RECHECK + Duration::from_secs(5);
    let reread = tokio::time::timeout(bound, async {
        while count(&seen, LIST_LINKS) < 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        armed.elapsed()
    })
    .await;
    let Ok(reread) = reread else {
        panic!(
            "networkd was not read again within {bound:?} of the takeover watch's first read; \
             the list is {:?} from {:?}",
            link_names(&service.links),
            service.source.get()
        );
    };
    // `armed` is taken once the monitor has seen the question, a poll after
    // the timer was armed, and a slow test task can make it later still, so
    // only half the minute is asserted: a re-read on the 10 s timer is far
    // short of that, and a correct one cannot be.
    assert!(
        reread >= super::NETWORKD_IDLE_RECHECK / 2,
        "networkd was read again {reread:?} after the takeover watch's first read, sooner than \
         the idle re-read: {:?}",
        seen.lock().expect("seen")
    );
    // The one question ahead of the re-read's `ListLinks` is the takeover
    // watch's first: with its rule in, the re-read asks nothing.
    assert_eq!(
        count_before(&seen, NM_HAS_OWNER, (LIST_LINKS, 3)),
        1,
        "the takeover watch did not ask exactly once whether NetworkManager has its name \
         before its idle re-read read networkd: {:?}",
        seen.lock().expect("seen")
    );
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;

    // It stays: the stop watch's first read finds the managed link, so
    // `NetworkManager` is not read again. Longer than `listen`'s 5 s poll.
    let nm_reads = count(&seen, NM_GET_DEVICES);
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        count(&seen, NM_HAS_OWNER),
        1,
        "the stop watch asked whether NetworkManager has its name beside a networkd that \
         manages a link: {:?}",
        seen.lock().expect("seen")
    );
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (
            vec!["lo".to_owned(), "enp0s1".to_owned(), "wlan0".to_owned()],
            LinkSource::Networkd
        ),
        "the list left a networkd that manages a link"
    );
    assert_eq!(
        count(&seen, NM_GET_DEVICES),
        nm_reads,
        "NetworkManager was read again after networkd took the list: {:?}",
        seen.lock().expect("seen")
    );
    let published = published.lock().expect("published").clone();
    assert_never_empty_mixed_or_mislabelled(&published);
    assert!(
        published
            .iter()
            .any(|(links, source)| links == &["lo", "enp0s1", "wlan0"]
                && *source == LinkSource::Networkd),
        "the recorder never saw networkd's reading: {published:?}"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1724, #1726: a networkd that stops managing its links while it runs ────

/// How soon after networkd's reading changes the stop watch must have moved
/// the list (#1726): `listen`'s 5 s poll, and a `NETWORKD_RECHECK` of room
/// for the check, the read of `NetworkManager` and a loaded test machine.
/// Under #1724 the stop watch read networkd on a minute's timer instead, so
/// the list moved up to 60 s after the change, and never sooner than 30 s
/// after the timer was armed (n20's lower bound then).
const POLL_BOUND: Duration = Duration::from_secs(15);

/// The state n19 ends in, reached through the probe so the child fits its
/// budget: `NetworkManager` running and a networkd that manages `enp0s1`
/// ([`ONE_MANAGED`]), so the probe picks networkd. The stop watch's first
/// read finds the managed link, and `listen`'s readings say the same, so
/// the stop watch asks nothing. Then networkd stops managing `enp0s1`
/// ([`UNMANAGED_LINKS`]) without changing hands: the hot-plugged device
/// unplugged, or the operator's file removed and `networkctl reload` run
/// again. Nothing on the bus says so. `listen`'s next poll, within 5 s,
/// finds networkd managing nothing, and its verdict moves the stop watch:
/// it asks the bus whether `NetworkManager` has its name, reads networkd,
/// reads `NetworkManager`, and the list moves to it: `nm0` from
/// `NetworkManager` (#1724, #1726). The #1723 review measured the list
/// still networkd's 65 s after the flip, with `NetworkManager` never read,
/// although a fresh shell's probe would pick it; #1724's minute re-read
/// moved it within a minute.
///
/// It stays there: the takeover watch's first read finds networkd still
/// managing nothing. Everything published from just before the flip is
/// recorded: no list is empty or mixed, `nm0` is never labelled `Networkd`,
/// and networkd's list is never labelled `NetworkManager`. Nothing starts
/// networkd.
///
/// **Falsification:** wait in `Running` for a sign alone (the watch before
/// #1724) and the list stays networkd's; put the minute's re-read back in
/// its place and the list moves after [`POLL_BOUND`]; hand
/// `until_networkd_stops` a question that answers `true` without the bus
/// and the bus never sees it asked.
#[tokio::test(flavor = "multi_thread")]
async fn n20_a_networkd_that_stops_managing_beside_networkmanager_gives_the_list_back() {
    const TEST: &str =
        "n20_a_networkd_that_stops_managing_beside_networkmanager_gives_the_list_back";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, ONE_MANAGED, None).await;
    let (_nm, nm_calls) = fake_networkmanager(&address).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    assert_eq!(
        (count(&seen, NM_HAS_OWNER), count(&seen, NM_GET_DEVICES)),
        (0, 0),
        "the stop watch asked about or read NetworkManager beside a networkd that manages a \
         link: {:?}",
        seen.lock().expect("seen")
    );
    let published = record(&service);

    // networkd lets `enp0s1` go while it runs.
    *networkd.links.lock().expect("links") = UNMANAGED_LINKS.to_vec();
    let flipped = tokio::time::Instant::now();

    let handed = tokio::time::timeout(POLL_BOUND, async {
        while !(service.source.get() == LinkSource::NetworkManager
            && link_names(&service.links) == ["nm0"])
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        flipped.elapsed()
    })
    .await;
    let Ok(handed) = handed else {
        panic!(
            "the list did not move to NetworkManager within {POLL_BOUND:?} of networkd letting \
             its link go; it is {:?} from {:?}, and NetworkManager was read {}×",
            link_names(&service.links),
            service.source.get(),
            count(&seen, NM_GET_DEVICES)
        );
    };
    println!("n20: the list moved {handed:?} after networkd let its link go");
    // The stop watch's question, once, before its read of NetworkManager.
    assert_eq!(
        count_before(&seen, NM_HAS_OWNER, (NM_GET_DEVICES, 1)),
        1,
        "the stop watch did not ask once whether NetworkManager has its name before it read \
         it: {:?}",
        seen.lock().expect("seen")
    );
    assert!(
        !nm_calls.lock().expect("calls").is_empty(),
        "the scripted NetworkManager was never read"
    );

    // It stays: the takeover watch's first read finds networkd still
    // managing nothing. Longer than `listen`'s 5 s poll, which went with
    // the switch.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        (link_names(&service.links), service.source.get()),
        (vec!["nm0".to_owned()], LinkSource::NetworkManager),
        "the list went back to a networkd that manages nothing"
    );
    let published = published.lock().expect("published").clone();
    assert_never_empty_mixed_or_mislabelled(&published);
    for (links, source) in &published {
        let (_, networkd_links) = whose_unmanaged(links);
        assert!(
            !(networkd_links && *source == LinkSource::NetworkManager),
            "networkd's list was published labelled NetworkManager: {published:?}"
        );
    }
    assert!(
        published
            .iter()
            .any(|(links, source)| links == &["nm0"] && *source == LinkSource::NetworkManager),
        "the recorder never saw the NetworkManager reading: {published:?}"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");

    service.task.abort();
    networkd
        .conn
        .release_name(NETWORKD_NAME)
        .await
        .expect("release org.freedesktop.network1");
    let plain = plain_list_links().await;
    assert_eq!(
        activations(),
        1,
        "the control: a plain ListLinks starts networkd ({:?})",
        plain.err()
    );
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1725 review, #1726: a device that comes and goes ───────────────────────

/// n20's start, and then a device that comes and goes (a flaky USB tether
/// an operator's `.network` file matches). Since #1724 each watch switches
/// on a decided reading, so nothing keeps a networkd that took the list, as
/// before it. What bounds the rate since #1726 is the takeover watch alone:
/// it reads networkd at once after a switch, finding what the switch was
/// made on, and then not for a minute, so each stay on `NetworkManager`
/// lasts a minute. The stop watch moves on `listen`'s poll, so a stay on
/// networkd can be one poll long, and the list moves each way at most once
/// a minute rather than once a minute in all (#1725 review, LOW 1, which
/// #1724's minute re-read bounded at that).
///
/// `enp0s1` goes as soon as the stop watch has made its first read, so the
/// poll moves the list to `NetworkManager` within [`POLL_BOUND`] (switch
/// 1). It comes back as soon as the takeover watch that follows has made
/// its first read, which finds it gone, and asked its question; the
/// takeover watch's idle re-read takes the list back a minute later (switch
/// 2). It goes again as soon as networkd has the list, and the poll moves
/// the list to `NetworkManager` within [`POLL_BOUND`] again (switch 3).
/// Every switch a 200 ms sampler sees is recorded: those three, the stay on
/// `NetworkManager` between the first two at least a minute, and so no two
/// switches the same way less than a minute apart. The review's scratch
/// test ran the device on and off for 270 s and saw a switch a minute
/// under #1724.
///
/// **Falsification:** read an idle networkd from `NetworkManager` again on
/// the fast re-check (`NextRead::Idle` timed `recheck(0)`) and the list
/// goes back to networkd about 10 s after the first switch; put #1724's
/// minute re-read back in the stop watch and switch 1 comes after
/// [`POLL_BOUND`].
#[tokio::test(flavor = "multi_thread")]
async fn n21_a_device_that_comes_and_goes_moves_the_list_each_way_at_most_once_a_minute() {
    const TEST: &str =
        "n21_a_device_that_comes_and_goes_moves_the_list_each_way_at_most_once_a_minute";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd = scripted_networkd(&address, ONE_MANAGED, None).await;
    let (_nm, _nm_calls) = fake_networkmanager(&address).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    wait_stop_watch(&seen).await;

    // The device goes.
    *networkd.links.lock().expect("links") = UNMANAGED_LINKS.to_vec();
    let started = tokio::time::Instant::now();
    // Past the takeover watch's minute, with room for switch 3.
    let watch_for = super::NETWORKD_IDLE_RECHECK + 2 * POLL_BOUND;
    let mut switches: Vec<(Duration, LinkSource)> = Vec::new();
    let mut last = service.source.get();
    let mut back = false;
    while switches.len() < 3 && started.elapsed() < watch_for {
        // `fall_back` retracts the source before it publishes
        // `NetworkManager`'s: that is not a switch.
        let now = service.source.get();
        if now != last && now != LinkSource::Unknown {
            switches.push((started.elapsed(), now));
            last = now;
        }
        match (switches.len(), back) {
            // The stop watch's question (1), then the takeover watch's
            // first read, which found the device gone, and its question
            // (2). The device comes back.
            (1, false) if count(&seen, NM_HAS_OWNER) >= 2 => {
                *networkd.links.lock().expect("links") = ONE_MANAGED.to_vec();
                back = true;
            }
            // networkd has the list again. The device goes again.
            (2, true) => {
                *networkd.links.lock().expect("links") = UNMANAGED_LINKS.to_vec();
                back = false;
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    println!("n21: switches {switches:?}");
    let to = |at: usize| switches.get(at).map(|&(_, to)| to);
    assert_eq!(
        (to(0), to(1), to(2)),
        (
            Some(LinkSource::NetworkManager),
            Some(LinkSource::Networkd),
            Some(LinkSource::NetworkManager)
        ),
        "the device going, coming back and going again did not move the list there, back and \
         there again within {watch_for:?}: {switches:?} ({:?})",
        seen.lock().expect("seen")
    );
    let (one, two, three) = (switches[0].0, switches[1].0, switches[2].0);
    assert!(
        one <= POLL_BOUND,
        "the list moved to NetworkManager {one:?} after the device went, later than the poll: \
         {switches:?}"
    );
    // A sampler 200 ms apart can see two switches up to that much closer
    // than they were.
    let minute = super::NETWORKD_IDLE_RECHECK.saturating_sub(Duration::from_secs(1));
    assert!(
        two.saturating_sub(one) >= minute,
        "the list stayed on NetworkManager for {:?}, less than a minute: {switches:?}",
        two.saturating_sub(one)
    );
    assert!(
        three.saturating_sub(two) <= POLL_BOUND,
        "the list stayed on networkd for {:?} after the device went again, longer than the \
         poll: {switches:?}",
        three.saturating_sub(two)
    );

    service.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1726: the verdict across a restart of `listen` ─────────────────────────

/// `listen_forever` restarts `listen` when its first read fails, and every
/// `listen` it starts sends its verdicts on the one sender it was given
/// (#1726): the receiver the stop watch holds in the service outlives the
/// restart. The scripted networkd gives its name up in the middle of
/// `listen`'s first read (its first `Describe`), so that read fails, and
/// every read after it meets no owner, each a restart, until it takes the
/// name back, managing nothing now: the next `listen`'s first read sends
/// `No` on the same channel. A link managed again is sent as `Yes` within a
/// poll, and a poll that finds the same sends nothing. A read that failed
/// sent nothing. Nothing starts networkd.
///
/// **Falsification:** have `listen_forever` hand each `listen` a channel of
/// its own and the receiver never sees `No`; send the verdict on every
/// poll (`send_replace` in `send_verdict`) and the unchanged poll marks
/// the receiver changed; send one on a failed read and it is changed
/// before networkd is back.
#[tokio::test(flavor = "multi_thread")]
async fn n22_a_restarted_listen_sends_its_verdicts_on_the_same_channel() {
    const TEST: &str = "n22_a_restarted_listen_sends_its_verdicts_on_the_same_channel";
    let Some(address) = in_child(TEST) else {
        return run_in_child(TEST).await;
    };
    let seen = monitor(&address).await;
    let networkd =
        scripted_networkd(&address, ONE_MANAGED, Some(("Describe", 1, Leave::Release))).await;
    let (verdict_out, mut verdict) = tokio::sync::watch::channel(Manages::Yes);
    let task = tokio::spawn(async move {
        let (links, primary, source) = (
            Mutable::new(Vec::new()),
            Mutable::new(None),
            Mutable::new(LinkSource::Unknown),
        );
        listen_forever(&links, &primary, &source, &verdict_out).await;
    });

    // The first read failed, and at least one restart's read met no owner.
    wait_seen(&seen, LIST_LINKS, 2).await;
    assert!(
        !verdict
            .has_changed()
            .expect("listen_forever holds the sender"),
        "a read that failed sent a verdict"
    );

    // networkd is back, managing nothing.
    *networkd.links.lock().expect("links") = UNMANAGED_LINKS.to_vec();
    networkd
        .conn
        .request_name(NETWORKD_NAME)
        .await
        .expect("own org.freedesktop.network1 again");
    // The restart's back-off, then the next `listen`'s first read.
    tokio::time::timeout(BUDGET, verdict.changed())
        .await
        .expect("no verdict after networkd came back")
        .expect("listen_forever holds the sender");
    assert_eq!(*verdict.borrow_and_update(), Manages::No);

    // A link managed again: the next poll says so.
    *networkd.links.lock().expect("links") = ONE_MANAGED.to_vec();
    tokio::time::timeout(POLL_BOUND, verdict.changed())
        .await
        .expect("no verdict within a poll of networkd managing a link again")
        .expect("listen_forever holds the sender");
    assert_eq!(*verdict.borrow_and_update(), Manages::Yes);

    // A poll that finds the same sends nothing. Longer than one poll.
    let gets = networkd.sent("Get");
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(
        networkd.sent("Get") > gets,
        "listen did not poll networkd again: {:?}",
        networkd.calls.lock().expect("calls")
    );
    assert!(
        !verdict
            .has_changed()
            .expect("listen_forever holds the sender"),
        "a poll that found the same reading sent a verdict"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");

    task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

// ── #1710: a rule lost on a reconnect and refused on the new connection ─────

/// How much later than its earliest a watch that has lost its rule may act
/// on a real broker: the subscription task's 50 ms pause and its first
/// refused `AddMatch` between the swap and the loss, and the scheduling of
/// the calls after it. A liveness margin, not a latency claim.
const SLACK: Duration = Duration::from_secs(5);

/// **#1710 on a real broker: the stop watch** (the #1727 review's case).
/// `NetworkManager` runs and networkd manages its links, so the probe picks
/// networkd and the stop watch waits with its owner rule in, asking
/// nothing. A reconnect of the shell's own system connection costs the
/// rule, and the broker refuses it on the new connection; then networkd
/// stops. No owner change and no `Resubscribed` marker comes, and
/// `listen`'s `refresh` sends no verdict on a failed read. The watch sees
/// the rule go (`SignalSubscription::unsubscribed`, through `OwnerRule`)
/// and asks for networkd's owner on its timer: the first question after the
/// stop finds none, and the list moves to `NetworkManager` at the end of the
/// grace period, within `NETWORKD_RECHECK` and the grace period of the
/// stop. Until #1710 the watch went on counting the rule as in, and the list
/// stayed on networkd's dead links for the session.
///
/// **How the broker refuses only the new connection's rule.** It allows one
/// match rule per connection. The stop watch's subscription to
/// `NameOwnerChanged` on `org.freedesktop.DBus` itself costs one (one to any
/// other well-known name costs two, zbus adding a rule to follow its owner;
/// measured in `hytte-bus`'s `tests/rule_lost.rs`), `listen` polls and adds
/// none, and no call does. The scripted daemons take their names without
/// rules ([`own_without_rules`]). The replacement's one rule is spent on a
/// filler before it is installed ([`reconnect_onto_a_spent_quota`]). A
/// control subscription with the same rule string shares the watch's (zbus
/// sends one `AddMatch` per distinct rule per connection, and holds its lock
/// across it), so its state is the watch's: in on the first connection, out
/// once the reconnect has cost it, and still out when the list moves.
///
/// **Falsification:** remove the loss arm from `OwnerRule::with_rule`, or
/// read the rule as in once it has landed, and the list stays networkd's.
#[tokio::test(flavor = "multi_thread")]
async fn n23_a_networkd_that_stops_after_the_rule_is_lost_on_a_reconnect_falls_back() {
    const TEST: &str = "n23_a_networkd_that_stops_after_the_rule_is_lost_on_a_reconnect_falls_back";
    let Some(address) = in_child(TEST) else {
        return run_in_child_with_quota(TEST, 1).await;
    };
    let seen = monitor(&address).await;
    let (nm, _) = serve_networkmanager(&address).await;
    own_without_rules(&nm, NM_NAME).await;
    let networkd = serve_networkd(&address, TWO_LINKS, None).await;
    own_without_rules(&networkd.conn, NETWORKD_NAME).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    wait_stop_watch(&seen).await;
    let control = super::name_owner_changed();
    tokio::time::timeout(BUDGET, control.subscribed())
        .await
        .expect("the broker installs the owner rule on the first connection");
    assert_eq!(
        count(&seen, NETWORKD_HAS_OWNER),
        0,
        "the watch asked for networkd's owner with its rule in"
    );

    let _fillers = reconnect_onto_a_spent_quota(&address, 1).await;
    tokio::time::timeout(BUDGET, control.unsubscribed())
        .await
        .expect("the owner rule never read as gone after the reconnect");

    // networkd stops, unseen by any rule.
    let stopped = tokio::time::Instant::now();
    release_without_rules(&networkd.conn, NETWORKD_NAME).await;
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    let took = stopped.elapsed();
    assert!(
        took >= NETWORKD_STOP_GRACE,
        "the list moved {took:?} after networkd stopped, inside the grace period"
    );
    assert!(
        took <= super::NETWORKD_RECHECK + NETWORKD_STOP_GRACE + SLACK,
        "the list moved {took:?} after networkd stopped: not at the first question after it"
    );
    assert!(
        count(&seen, NETWORKD_HAS_OWNER) >= 1,
        "the watch never asked for networkd's owner: {:?}",
        seen.lock().expect("seen")
    );
    assert!(
        !control.is_subscribed(),
        "the broker installed the owner rule on the new connection, so this test shows nothing"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");
    service.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// **#1710 on a real broker: the takeover watch, from no source.** Neither
/// daemon runs when the shell starts, so the probe finds no link manager
/// and the takeover watch waits for networkd with its owner rule in. A
/// reconnect costs the rule, and the broker refuses it on the new
/// connection; then networkd starts. Its owner change reaches nobody, and
/// no marker comes. The watch sees the rule go and reads a networkd that is
/// not running every `NETWORKD_RECHECK` while it is out (the #1710 design's
/// Q2, answer A), so the first read after the start finds networkd, which
/// takes the list. Until #1710 the rule still counted as in, a networkd that
/// was not running was waited for on the bus alone, and the session stayed
/// at no source.
///
/// Before networkd starts, the test waits for one `ListLinks` after the
/// swap, the timer's read of a networkd that is not running: nothing but
/// the timer reads networkd then, so the read that later finds it is the
/// timer's too, not one an owner change sent before the old connection went
/// (the #1738 review, NIT-3).
///
/// The broker allows one match rule per connection, as in n23: the
/// takeover watch's subscription is the one, and from no source nothing
/// runs beside it.
///
/// **Falsification:** remove the loss arm from `OwnerRule::with_rule`, or
/// drop the takeover watch's timer while its rule is out, and networkd is
/// never read again after the swap.
#[tokio::test(flavor = "multi_thread")]
async fn n24_a_networkd_that_starts_after_the_rule_is_lost_on_a_reconnect_takes_over() {
    const TEST: &str =
        "n24_a_networkd_that_starts_after_the_rule_is_lost_on_a_reconnect_takes_over";
    let Some(address) = in_child(TEST) else {
        return run_in_child_with_quota(TEST, 1).await;
    };
    let seen = monitor(&address).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::Unavailable, &[]).await;
    // The probe's read, and the watch's first, once its rule is in.
    wait_seen(&seen, LIST_LINKS, 2).await;
    let control = super::name_owner_changed();
    tokio::time::timeout(BUDGET, control.subscribed())
        .await
        .expect("the broker installs the owner rule on the first connection");

    let read = count(&seen, LIST_LINKS);
    let _fillers = reconnect_onto_a_spent_quota(&address, 1).await;
    tokio::time::timeout(BUDGET, control.unsubscribed())
        .await
        .expect("the owner rule never read as gone after the reconnect");
    // The timer's read of a networkd that is not running: the watch reads
    // on its timer with the rule out.
    wait_seen(&seen, LIST_LINKS, read + 1).await;

    // networkd starts, unseen by any rule.
    let networkd = serve_networkd(&address, TWO_LINKS, None).await;
    let started = tokio::time::Instant::now();
    own_without_rules(&networkd.conn, NETWORKD_NAME).await;
    wait_published(&service, LinkSource::Networkd, &["eth0", "wlan0"]).await;
    let took = started.elapsed();
    assert!(
        took <= super::NETWORKD_RECHECK + SLACK,
        "networkd took the list {took:?} after it started: not at the watch's next read"
    );
    assert!(
        !control.is_subscribed(),
        "the broker installed the owner rule on the new connection, so this test shows nothing"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");
    service.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

/// **#1710 on a real broker: the takeover watch, from `NetworkManager`**
/// (the #1725 re-check's first case). The shell starts with
/// `NetworkManager` running beside a networkd that manages nothing, so the
/// probe picks `NetworkManager`, and the takeover watch waits with its
/// owner rule in. A reconnect costs the rule, and the broker refuses it on
/// the new connection; then `NetworkManager` stops. Its loss reaches
/// nobody, and no marker comes. The watch sees the rule go and asks every
/// `NETWORKD_RECHECK` whether `NetworkManager` still has its name, without
/// reading the idle networkd for it (the #1738 review, LOW-3): no owner
/// starts the grace period, and at its end the watch asks once more (LOW-2)
/// and networkd takes the list by the rule from no source. Until #1710 the
/// rule still counted as in, the idle re-read asked nothing, and the list
/// stayed on `NetworkManager`'s last links for the session.
///
/// Here the broker allows 16 match rules per connection, room for all of
/// the service's on the first one: the takeover watch's own, and the
/// `NetworkManager` watcher's beside it (three on the manager and one per
/// device, each on a well-known name, with zbus's rule to follow that
/// name's owner). The replacement's 16 are all spent on fillers, so every
/// one of them is refused there; the watcher reads `NetworkManager` on its
/// own 5 s poll meanwhile.
///
/// **Falsification:** read the rule as in once it has landed, or drop the
/// question at a read on a timer without the rule, and the list stays
/// `nm0`.
#[tokio::test(flavor = "multi_thread")]
async fn n25_a_networkmanager_that_stops_after_the_rule_is_lost_gives_the_list_back() {
    const TEST: &str = "n25_a_networkmanager_that_stops_after_the_rule_is_lost_gives_the_list_back";
    const QUOTA: u32 = 16;
    let Some(address) = in_child(TEST) else {
        return run_in_child_with_quota(TEST, QUOTA).await;
    };
    let seen = monitor(&address).await;
    let _networkd = scripted_networkd(&address, UNMANAGED_LINKS, None).await;
    let (nm, _) = fake_networkmanager(&address).await;
    let service = spawn_service();
    wait_published(&service, LinkSource::NetworkManager, &["nm0"]).await;
    // The takeover watch's question before it first waits, once its rule
    // is in.
    wait_seen(&seen, NM_HAS_OWNER, 1).await;
    let control = super::name_owner_changed();
    tokio::time::timeout(BUDGET, control.subscribed())
        .await
        .expect("the broker installs the owner rule on the first connection");

    let _fillers = reconnect_onto_a_spent_quota(&address, QUOTA).await;
    tokio::time::timeout(BUDGET, control.unsubscribed())
        .await
        .expect("the owner rule never read as gone after the reconnect");

    // NetworkManager stops, unseen by any rule.
    let asked = count(&seen, NM_HAS_OWNER);
    let stopped = tokio::time::Instant::now();
    nm.release_name(NM_NAME)
        .await
        .expect("release org.freedesktop.NetworkManager");
    drop(nm);
    wait_published(&service, LinkSource::Networkd, &["lo", "enp0s1", "wlan0"]).await;
    let took = stopped.elapsed();
    assert!(
        took >= NETWORKD_STOP_GRACE,
        "the list moved {took:?} after NetworkManager stopped, inside the grace period"
    );
    assert!(
        took <= super::NETWORKD_RECHECK + NETWORKD_STOP_GRACE + SLACK,
        "the list moved {took:?} after NetworkManager stopped: not at the first question after it"
    );
    assert!(
        count(&seen, NM_HAS_OWNER) > asked,
        "the watch did not ask about NetworkManager after the reconnect: {:?}",
        seen.lock().expect("seen")
    );
    assert!(
        !control.is_subscribed(),
        "the broker installed the owner rule on the new connection, so this test shows nothing"
    );
    assert_eq!(activations(), 0, "networkd was started on the way");
    service.task.abort();
    println!("{CHILD_OK} {}", test_name(TEST));
}

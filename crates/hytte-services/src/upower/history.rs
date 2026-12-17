//! Battery history from `UPower`'s own record (#1662): charge and discharge
//! rate per battery over the last day, put on a fixed time axis for the Power
//! drawer's graphs.
//!
//! The data lives in the daemon, like the rest of this crate's state. Each
//! battery's `org.freedesktop.UPower.Device.GetHistory(type, timespan,
//! resolution) → a(udu)` answers `(unix time, value, state)` rows out of the
//! log `UPower` keeps in memory, saves every ten minutes and keeps for seven
//! days (`src/up-device.c:642` and `src/up-history.c` in upower 1.91.5, the
//! nixpkgs version). A shell restart, or a reboot, therefore loses nothing,
//! and nothing here accumulates.
//!
//! # What the reply looks like, and what this module does about it
//!
//! Every rule below is read from the upower 1.91.5 source:
//!
//! - **Only real batteries keep history.** `DisplayDevice` is created with no
//!   `has-history` (`src/up-daemon.c:1297`) and `GetHistory` refuses such a
//!   device (`src/up-device.c:657`), so [`fetch`] walks `EnumerateDevices`
//!   and keeps the devices [`is_history_battery`] admits: `Type` battery,
//!   `PowerSupply`, `HasHistory`, and never the display device's path.
//! - **A row is written only when the value changes**, whatever the state
//!   does (`src/up-history.c:773` for the charge, `:804` for the rate), and
//!   only while the state is known (`:771`, and `up_device_history_filter` at
//!   `src/up-device.c:187`). On Linux the charge is the kernel's integer
//!   `capacity` (`src/linux/up-device-supply-battery.c:530`), so charge rows
//!   come in 1 % steps. The series is irregular in time, so [`resample`] reads
//!   it as a step function (a reading stands until the next row) and averages
//!   that over fixed time buckets. It cannot go into a sparkline as evenly
//!   spaced samples.
//! - **A silence is usually a plateau.** `UPower` re-reads a battery every 30
//!   seconds (`UP_DAEMON_SHORT_TIMEOUT`), every 5 while a rate estimate needs
//!   another read (`UP_DAEMON_ESTIMATE_TIMEOUT`), and every second for 5
//!   seconds after the AC adapter changes (`src/up-device-battery.c:195-226`),
//!   but a battery that sits at one value (full on AC, held at a charge
//!   threshold, or discharging at a rate that does not move) writes no row
//!   for as long as it stays there, while `UPower` keeps reading it. So a
//!   reading stands until the next row ([`resample`]), unless the read that
//!   wrote that row says `UPower` had stopped reading (see "Gaps" below): the
//!   rate as it is, and the charge for [`MAX_HOLD`] and then as a straight line
//!   to its next reading, within one 1 % step of right. At the window's
//!   left edge a plateau would lose the day, so the charge is read over the
//!   whole log `UPower` keeps ([`CHARGE_TIMESPAN`]) and the newest charge
//!   reading at or before the window's start seeds the start whatever its age
//!   ([`resample`]). (The rate is read over the window and one [`MAX_HOLD`]
//!   only, [`RATE_TIMESPAN`], so a discharge rate that has not moved since
//!   before that reads 0 W until its next row.) A charge row older than the
//!   log is still in `UPower`'s
//!   memory until it restarts (it culls only when it saves,
//!   `src/up-history.c:448`); the request does not reach it, so a battery that
//!   has not moved a percent in over a week has no seed row. Its charge is
//!   still known: the pass already read the live `Percentage` with `GetAll`,
//!   and a reply with no charge reading at all seeds the start from that
//!   ([`seed_from_live`]), so it draws at worst a flat line. A seed row still
//!   wins, and a reply with readings inside the window but none before it is
//!   a short history, which the live value does not touch.
//! - **Every daemon start appends a marker** to every series: state unknown,
//!   value 0 (`src/up-history.c:709`). It is not a reading. It ends the one
//!   before it and is otherwise skipped, or every `systemctl restart upower`
//!   would draw the charge falling to 0 %.
//! - **The reply is newest first**: `up_history_copy_array_timespan` walks the
//!   log backwards (`src/up-history.c:225`). [`resample`] sorts by time.
//! - **The timespan is cut to 95 %** (`timespan *= 0.95f`,
//!   `src/up-history.c:224`), so [`RATE_TIMESPAN`] and [`CHARGE_TIMESPAN`] ask
//!   for a little more than they need.
//! - **Both series are asked for raw.** A reply shorter than `resolution` is
//!   the log as it is (`src/up-history.c:139`); a longer one is averaged into
//!   about that many time slices, split wherever the state changes
//!   (`up_history_array_limit_resolution`, `:114`), and `0` answers nothing
//!   (`:132`). The gap rule cannot read an averaged reply: it would lose the
//!   resume's 0 W row into its neighbour's mean and read the newest slice as
//!   a daemon-start marker (#1720 re-review, HIGH-1 and MED-1; see
//!   [`RATE_RESOLUTION`]). So [`RATE_RESOLUTION`] and [`CHARGE_RESOLUTION`]
//!   are `u32::MAX`, more rows than any log holds.
//!
//! # The discharge rate
//!
//! `EnergyRate` is unsigned and is the *charging* rate on AC. A graph labelled
//! "discharge" counts a reading as discharge only when it was taken while the
//! battery was discharging; every other known state is 0 W. A discharging
//! rate that held one value draws that value across its plateau, and time
//! `UPower` was not reading is a gap (below). A bucket is a 15-minute mean, so
//! for "now" the value column reads [`BatteryTrace::rate_now`], the newest
//! rate row, instead of the last bucket.
//!
//! # Gaps: where `UPower` was not reading (#1667)
//!
//! A series breaks only where `UPower`'s own record says it was not reading
//! the battery. No single row says so: it takes a silence, and a read after
//! it that shows a break ([`unread`]).
//!
//! - **Nothing marks the start of a suspend.** On logind's
//!   `PrepareForSleep(true)` `UPower` pauses its poll and writes nothing
//!   (`up_backend_prepare_for_sleep`, `src/linux/up-backend.c:825-851`;
//!   `up_daemon_pause_poll`, `src/up-daemon.c:1087`). No row is ever written
//!   in the unknown state (`up_device_history_filter`, `src/up-device.c:187`),
//!   so the only state-unknown rows are the daemon-start markers.
//! - **The silence: a discharging rate row, then nothing for more than
//!   [`MAX_HOLD`].** A discharging battery's rate is re-read every 30 seconds
//!   and usually moves: it is the kernel's `power_now` in µW, or `current_now`
//!   (`src/linux/up-device-supply-battery.c:507-518`). The stretch runs from
//!   [`MAX_HOLD`] after that row to the next row of either series. Only a
//!   discharging rate row starts one: the charge is written only on a
//!   whole-percent change (`src/up-history.c:773`), and on AC the rate is
//!   often constant (0 W when full) and reads 0 W asleep or awake.
//! - **The break: the read that ends the silence shows that `UPower` had
//!   stopped reading.** A row is written only when its value changes
//!   (`src/up-history.c:773`, `:804`), so a silence alone proves nothing: a
//!   discharging rate can hold one value too, from firmware that reports a
//!   constant rate, or from `UPower`'s own estimate, which reads exactly 0 W
//!   while the energy reading does not move (`src/up-device-battery.c:174-178`).
//!   So the read after the silence must be one a stop writes
//!   ([`shows_a_break`]):
//!   - a **daemon-start marker** (`src/up-history.c:709-716`): the machine
//!     was off, or `UPower` stopped;
//!   - a **resume**: on the way back from a suspend `UPower` re-reads every
//!     battery (`UP_REFRESH_RESUME`, `src/linux/up-backend.c:857-868`) and
//!     distrusts its rate for 10 seconds, writing a 0 W row
//!     ([`DISTRUSTED_RATE`] or less; `src/up-device-battery.c:262-265`,
//!     `:355-358`). That row is recorded in the state the battery woke in:
//!     discharging on battery, or charging or full if it was plugged in
//!     while asleep, and either way the battery was not being read. It need
//!     not be the first row after the night: a battery uevent the resume
//!     raised can be read before logind's signal reaches `UPower`, writing a
//!     real reading first, so the 0 W row counts up to [`RESUME_LATENESS`]
//!     (a minute) after the row that ends the silence (#1720 re-review,
//!     LOW-2), unless the silence opened at 0 W itself (an estimate's
//!     plateau; see [`RESUME_LATENESS`]).
//!
//!   Neither row is a stop's alone, though. `UPower` writes the same
//!   distrusted 0 W while it reads on, whenever it re-reads every
//!   power-supply battery as a line-power change (`UP_REFRESH_LINE_POWER`,
//!   `src/up-daemon.c:482-505`): when the AC adapter goes on or off line
//!   (`:1002-1005`), and when **any** device is removed
//!   (`up_daemon_device_removed_cb`, `:1237`), down to a Bluetooth mouse
//!   disconnecting, whose battery `UPower` drops with the `org.bluez.Battery1`
//!   interface (`bluez_interface_removed`, `src/linux/up-backend.c:308-325`).
//!   Such a row reads as a resume when it ends a silence, which is a cost
//!   (below), not a stop.
//!
//!   A low rate is therefore a resume only **after** a silence: a 0 W
//!   estimate that *starts* a plateau is the row the silence follows, not
//!   the one that ends it, and the plateau ends with the estimate moving
//!   again, which no stop writes. A silence ended by any other read, or by
//!   none (it runs up to now, and `UPower` has just answered `GetHistory`),
//!   was read all along.
//! - **A bucket wholly inside a stretch is a gap in both series**, since
//!   `UPower` read neither; a bucket partly inside it is the mean of the part
//!   `UPower` did read. A reading never stands into a stretch ([`resample`]).
//! - **Drawn as a line, because no row says otherwise:**
//!   - a suspend on AC;
//!   - a suspend entered while the rate read 0 W, so that the resume's 0 W
//!     changes nothing and writes no row: within about a quarter minute of
//!     an unplug, since `UPower` distrusts the rate for 10 seconds after it
//!     and re-reads it within 5 more (`src/up-device-battery.c:195`,
//!     `:379-382`), or on a battery whose estimated rate read 0 W;
//!   - a suspend that began before the rate reply reaches ([`RATE_TIMESPAN`]),
//!     since the discharging row that would start it is not in the reply;
//!   - a battery whose rate history `UPower` refused;
//!   - a suspend short enough that its unrecorded part fills no whole bucket.
//!   - a night of suspend-then-hibernate, if each of its hourly estimation
//!     wakes writes a reading: the parts of the night between them are then
//!     drawn as a line (inferred from the mode's design, not measured).
//! - **Drawn as a break although `UPower` was reading:** a discharging rate
//!   that held one value for more than [`MAX_HOLD`] before a suspend breaks
//!   from [`MAX_HOLD`] after its last row rather than from the suspend; and
//!   such a plateau (one that opened above 0 W) breaks across itself when
//!   what ends it, or what follows its end within [`RESUME_LATENESS`], is
//!   - an AC plug-in, whose distrusted rate is the same 0 W a resume writes;
//!   - a device removal, down to a Bluetooth mouse disconnecting, which
//!     writes that 0 W too (above): the one cost here that needs neither a
//!     charger nor a suspend, so an idle laptop on battery can show a break
//!     while it was awake;
//!   - any other rate row at or below [`DISTRUSTED_RATE`] within
//!     [`RESUME_LATENESS`] after the plateau: a short accidental suspend that
//!     starts just after it, or a 0 W pending-charge reading from an
//!     underpowered USB-C charger;
//!
//!   or when a `systemctl restart upower` ends it.
//!
//! The shell does not watch logind's `PrepareForSleep` to tell these apart
//! (`idle_notify` does, for the relock): it sees only the sleeps that happen
//! while the shell runs, so the same record would draw differently after a
//! shell restart, and the shell would be keeping state the daemon already
//! keeps.
//!
//! Each battery's lines also start where its own record does ([`assemble`]):
//! on the shared time axis, a battery whose history is shorter than
//! another's opens with gaps rather than being held back to the other's
//! start. Its own record is all `UPower` keeps for it, though: a pack swapped
//! back in reloads the log `UPower` kept under the battery's id
//! (`up_history_set_id` → `up_history_load_data`, `src/up-history.c:727-742`),
//! so a pack `UPower` logged in the last seven days ([`CHARGE_TIMESPAN`])
//! has its newest charge row from before the swap seed the window's start,
//! and draws from the left edge at the charge it was pulled at (#1720
//! review, LOW-3). Only a pack new to `UPower`, or away longer than that,
//! starts at its insertion.
//!
//! # A pass `UPower` did not finish
//!
//! A pass makes `3 + 2 × batteries` calls, and a `systemctl restart upower`
//! can land between any two. A call that meets no owner on the name, a lost
//! connection or its own deadline ([`upower_did_not_answer`]) fails the whole
//! pass: nothing is published, so the last good history stays up, and the
//! next pass comes after [`HISTORY_RETRY`] instead of [`HISTORY_POLL`]. An
//! error `UPower` *answered* (a device without history, a battery unplugged
//! mid-pass) costs only that series or that device.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_signals::signal::Mutable;
use hytte_bus::{BusError, CallBuilder};
use hytte_reactive::gated_poll;
use zbus::{OwnedObjectPath, OwnedVariant};

use super::{DEVICE_IFACE, DISPLAY_DEVICE_PATH, MANAGER_PATH, UPOWER_NAME};

/// How far back the graphs reach.
pub const HISTORY_WINDOW: Duration = Duration::from_hours(24);

/// How many equal time buckets [`HISTORY_WINDOW`] is cut into: one per 15
/// minutes, so a day is 96 samples. A series in [`BatteryHistory`] is never
/// longer than this.
pub const HISTORY_BUCKETS: usize = 96;

/// One bucket, in seconds.
const BUCKET_SECS: u32 = 15 * 60;

/// [`HISTORY_WINDOW`] in seconds.
const WINDOW_SECS: u32 = 24 * 60 * 60;

const _: () = assert!(
    WINDOW_SECS / BUCKET_SECS == 96
        && HISTORY_BUCKETS == 96
        && HISTORY_WINDOW.as_secs() == 86_400
        && WINDOW_SECS == 86_400
);

/// The longest a reading stands without a row after it, except the charge
/// reading that seeds the window's start. See the module docs: past this, a
/// discharging battery's `UPower` was not reading.
const MAX_HOLD: u32 = 15 * 60;

/// `GetHistory`'s `timespan` for the rate: the window plus one [`MAX_HOLD`],
/// over the 95 % `UPower` cuts every timespan to (`src/up-history.c:224`):
/// `(86 400 + 900) / 0.95 = 91 894.7`.
///
/// The extra [`MAX_HOLD`] is what [`unread`] needs at the left edge: a
/// stretch starts [`MAX_HOLD`] after the discharging row before it, so for a
/// suspend that starts in the window's first quarter hour that row is still
/// in the reply. It does not reach every reading that stands at the left
/// edge: a rate reading stands until its next row however old it is
/// ([`Kind::hold`]), and one older than this is not in the reply, so a
/// discharge rate that has not moved since before it reads 0 W from the
/// window's start to its next row (see the module docs).
const RATE_TIMESPAN: u32 = 91_895;

/// `GetHistory`'s `timespan` for the charge: the whole log `UPower` keeps
/// (`UP_HISTORY_DEFAULT_MAX_DATA_AGE`, seven days, `src/up-history.c:39`), so
/// the newest charge row at or before the window's start is in the reply
/// however long ago the charge last moved. Over the 95 % cut:
/// `604 800 / 0.95 = 636 631.6`.
const CHARGE_TIMESPAN: u32 = 636_632;

/// `UPower`'s usual fastest battery poll, in seconds: every 5 while a rate
/// estimate needs another read (`UP_DAEMON_ESTIMATE_TIMEOUT`,
/// `src/up-constants.h:31`; `src/up-device-battery.c:195`). A series that
/// changes on every such read writes `timespan / 5` rows. It is typical, not a
/// hard limit: the poll is 1 second after an AC change or while the state is
/// unknown (`src/up-constants.h:29-30`), and a uevent read is not throttled.
const UP_DAEMON_ESTIMATE_TIMEOUT: u32 = 5;

/// `GetHistory`'s `resolution` for the rate: the raw log, never averaged
/// (#1720 re-review, HIGH-1 and MED-1). `UPower` copies a reply shorter than
/// `resolution` as it is (`length < max_num`, `src/up-history.c:139`) and
/// averages a longer one, time and value, into slices of about
/// `timespan / resolution`, split only where the state changes (`:154-189`).
/// The gap rule cannot read that:
///
/// - the resume's 0 W row shares its state with the reading 10 seconds after
///   it, so the two usually share a slice, which reads their mean; with no
///   row at or below [`DISTRUSTED_RATE`] left, the night reads as a plateau,
///   and the rate from before the suspend stands across it;
/// - the slicing loop's `state` starts unknown and is set only when a slice
///   is emitted (`:123`, `:173`), so the newest row comes out alone, in the
///   unknown state: a daemon-start marker, as this module reads rows.
///
/// `u32::MAX` is more rows than a log holds, so no reply is averaged. The cost
/// is one row per change: about 3 000 a day at the 30-second read (some 70 KB
/// on the wire, 24 bytes a row), and at most one per
/// [`UP_DAEMON_ESTIMATE_TIMEOUT`], `91 895 / 5`, about 18 400 rows in
/// [`RATE_TIMESPAN`] (typical, for the reason above; `u32::MAX` is above any
/// of these counts).
const RATE_RESOLUTION: u32 = u32::MAX;

/// `GetHistory`'s `resolution` for the charge: the raw log, for
/// [`RATE_RESOLUTION`]'s reasons (a marker read where there is none would
/// end a charge reading early). Charge rows come in 1 % steps on most
/// batteries, at most a few hundred a day, so [`CHARGE_TIMESPAN`] holds a few
/// thousand. Not on all: a `MacBook` computes a fractional percentage
/// (`src/linux/up-enumerator-udev.c:117`, `src/up-device-battery.c:330`), a
/// row on nearly every read, about 20 000 charge rows a week. `u32::MAX` is
/// above that too.
const CHARGE_RESOLUTION: u32 = u32::MAX;

// Neither reply is averaged, however often `UPower` writes: more rows than a
// series written on every one of its fastest reads can hold.
const _: () = assert!(
    RATE_RESOLUTION > RATE_TIMESPAN / UP_DAEMON_ESTIMATE_TIMEOUT
        && CHARGE_RESOLUTION > CHARGE_TIMESPAN / UP_DAEMON_ESTIMATE_TIMEOUT
);

/// How often the open Power drawer re-reads the history. `UPower` writes a row
/// at most every 30 seconds on a steady battery, and a bucket is 15 minutes.
const HISTORY_POLL: Duration = Duration::from_mins(1);

/// How soon to try again after a pass `UPower` did not finish: a `systemctl
/// restart upower` is back in about a second, and until then the graphs show
/// the last history read.
const HISTORY_RETRY: Duration = Duration::from_secs(5);

/// Each call's deadline. These are reads for a drawer someone is looking at.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// `UpDeviceKind`'s battery (`libupower-glib/up-types.h:41`).
const KIND_BATTERY: u32 = 2;

/// `UpDeviceState`'s unknown: the state of the marker rows (`up-types.h:77`).
const STATE_UNKNOWN: u32 = 0;

/// `UpDeviceState`'s discharging (`up-types.h:79`).
const STATE_DISCHARGING: u32 = 2;

/// The most the rate `UPower` writes on a resume can read, in watts, in
/// whatever state the battery woke in. For 10 seconds after a resume or an
/// AC change `UPower` distrusts the battery's rate and writes 0 W
/// (`UP_DAEMON_DISTRUST_RATE_TIMEOUT`, `src/up-constants.h:35`;
/// `src/up-device-battery.c:262-265`, `:355-358`).
/// A battery whose rate it estimates instead, having never read one above
/// this (`:352-353`), keeps the hardware's own reading of at most this at a
/// resume, since the resume left it no earlier read to estimate from
/// (`:147-150`).
const DISTRUSTED_RATE: f64 = 0.01;

/// How long after the read that ends a silence the resume's 0 W row can
/// still come, in seconds (#1720 re-review, LOW-2). Only logind's
/// `PrepareForSleep(false)` makes `UPower` write it
/// (`src/linux/up-backend.c:857-868`), but the battery `change` uevent a
/// resume raises is read as it arrives (`UP_REFRESH_EVENT`,
/// `src/linux/up-enumerator-udev.c:370`): the suspend pauses only the poll
/// (`src/up-daemon.c:1025`, `:1087-1092`). When that uevent is handled first,
/// the first row after the night is a real reading and the 0 W row follows
/// it, as many seconds later as logind's signal lags. A minute is generous
/// for that lag.
///
/// What the minute costs: any rate row at or below [`DISTRUSTED_RATE`] (0.01 W)
/// within a minute after a discharging plateau ends breaks that plateau too:
/// a plug-in or a device removal (which write the same 0 W, see the module
/// docs), a short accidental suspend that starts just after the plateau, and a
/// 0 W pending-charge reading from an underpowered USB-C charger. It is granted only to a silence whose own
/// row read above [`DISTRUSTED_RATE`] ([`shows_a_break`]): `UPower`'s
/// estimate for a battery that reports no rate sits at 0 W while the energy
/// reading does not move (`src/up-device-battery.c:174-178`), which on a gauge
/// that reports only a percentage (the energy is inferred from it, `:309-311`)
/// is for as long as the percentage holds; it reads a rate at the step and 0 W
/// again at the next read, 30 seconds on (its reference is the newest read at
/// least 15 seconds old, `:117-135`). Such a silence, opened at 0 W, keeps the
/// one-second read; and a resume after a 0 W row writes no row of its own to
/// find, since its 0 W changes nothing.
const RESUME_LATENESS: u32 = 60;

/// One `GetHistory` row as `UPower` sends it (`a(udu)`): the unix time in
/// seconds, the value, and the `UpDeviceState` it was recorded in.
pub(crate) type HistoryRow = (u32, f64, u32);

/// Every battery's charge and discharge rate on one time axis.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BatteryHistory {
    /// One per battery that has something to draw, in `EnumerateDevices`
    /// order. Empty when nothing does: no battery, no `UPower`, or no history
    /// yet.
    pub batteries: Vec<BatteryTrace>,
    /// How far back every series reaches, ending at the read: each covers
    /// `span` in equal buckets of 15 minutes, the newest last. It is
    /// [`HISTORY_WINDOW`] unless no battery has history that old.
    pub span: Duration,
}

/// One battery's two series. Each is empty or has the same length as every
/// other battery's non-empty series, so they share one time axis: bucket `i`
/// of every series is the same quarter hour. A `None` is a gap, a bucket with
/// no value to draw (see the module docs): before this battery's own record
/// starts, or while `UPower` was not reading it. A non-empty series has at
/// least one value.
#[derive(Clone, Debug, PartialEq)]
pub struct BatteryTrace {
    /// The device's object path, e.g.
    /// `/org/freedesktop/UPower/devices/battery_BAT0`: what identifies the
    /// battery across reads, whatever order `EnumerateDevices` lists it in.
    pub path: String,
    /// The kernel's name for the battery, `UPower`'s `NativePath` (`BAT0`,
    /// `cw2015-battery`): for a power supply, the device's own name
    /// (`up_native_get_native_path`, `src/linux/up-native.c:55-56`), which
    /// the object path spells differently (`battery_cw2015_battery`,
    /// `src/up-device.c:455-470`). `None` when `UPower` sent none, or an empty
    /// one.
    pub native_path: Option<String>,
    /// Charge in percent, oldest first. Empty when `UPower` answered no charge
    /// history for this battery.
    pub charge: Vec<Option<f64>>,
    /// Discharge rate in watts, oldest first, `0.0` wherever the battery was
    /// not discharging. Empty when `UPower` refused the rate history.
    pub rate: Vec<Option<f64>>,
    /// The battery's discharge rate now, in watts: the newest rate row's value
    /// when it was recorded discharging, else `0.0`. `None` when `UPower` sent
    /// no rate row. A bucket of [`Self::rate`] is a 15-minute mean, which
    /// reads a fraction of the draw for a quarter of an hour after an unplug
    /// or a resume; this is what to show as the current draw.
    pub rate_now: Option<f64>,
}

/// Which `GetHistory` series.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Charge,
    Rate,
}

impl Kind {
    /// `GetHistory`'s `type` argument (`src/up-device.c:665-674`).
    fn wire(self) -> &'static str {
        match self {
            Self::Charge => "charge",
            Self::Rate => "rate",
        }
    }

    /// `GetHistory`'s `timespan` and `resolution` for this series.
    fn request(self) -> (u32, u32) {
        match self {
            Self::Charge => (CHARGE_TIMESPAN, CHARGE_RESOLUTION),
            Self::Rate => (RATE_TIMESPAN, RATE_RESOLUTION),
        }
    }

    /// Whether the newest reading at or before the window's start stands
    /// across the first bucket whatever its age (the charge: a plateau writes
    /// no rows, see the module docs).
    fn seeds_the_start(self) -> bool {
        matches!(self, Self::Charge)
    }

    /// How long a reading stands when no row follows it soon, short of a
    /// stretch `UPower` was not reading ([`resample`]). The rate stands until
    /// the next row: a discharging rate that holds one value writes none while
    /// `UPower` keeps reading it, and every other state reads 0 W anyway. The
    /// charge stands [`MAX_HOLD`], and [`fill_gaps`] draws a straight line
    /// from there to the next reading.
    fn hold(self) -> u32 {
        match self {
            Self::Charge => MAX_HOLD,
            Self::Rate => u32::MAX,
        }
    }

    /// What a row reads: its value, or `None` for a row that is not a reading
    /// (a marker, whose state is unknown, or a value that is not a number).
    /// A rate read while the battery was not discharging is no discharge.
    fn reading(self, value: f64, state: u32) -> Option<f64> {
        if state == STATE_UNKNOWN || !value.is_finite() {
            return None;
        }
        match self {
            Self::Charge => Some(value),
            Self::Rate => Some(if state == STATE_DISCHARGING {
                value
            } else {
                0.0
            }),
        }
    }
}

/// The time axis: `buckets` equal buckets of `bucket` seconds, the last one
/// ending at `end` (unix seconds).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Window {
    pub(crate) end: u32,
    pub(crate) bucket: u32,
    pub(crate) buckets: usize,
}

impl Window {
    /// The production axis: [`HISTORY_BUCKETS`] buckets of 15 minutes, ending
    /// `now`.
    pub(crate) fn ending(now: u32) -> Self {
        Self {
            end: now,
            bucket: BUCKET_SECS,
            buckets: HISTORY_BUCKETS,
        }
    }

    /// Where bucket `index` starts.
    fn bucket_start(self, index: usize) -> u32 {
        let back = self.buckets.saturating_sub(index);
        let back = u32::try_from(back).unwrap_or(u32::MAX);
        self.end.saturating_sub(back.saturating_mul(self.bucket))
    }

    /// Whether the window would start before the epoch (a clock within a
    /// day of 1970: a board with no RTC, before NTP). Such a window covers
    /// nothing: its bucket arithmetic would underflow.
    fn before_the_epoch(self) -> bool {
        let span = u32::try_from(self.buckets)
            .ok()
            .and_then(|n| n.checked_mul(self.bucket));
        span.is_none_or(|span| self.end < span)
    }

    /// How many seconds of `from..until` (unix seconds) fall in each bucket
    /// they reach, as `(bucket index, seconds)`: nothing before the window's
    /// start or past its end. The window must not start before the epoch.
    fn overlaps(self, from: u32, until: u32) -> impl Iterator<Item = (usize, u32)> {
        let start = self.bucket_start(0);
        let (from, until) = (from.max(start), until.min(self.end));
        let first = if until > from {
            usize::try_from((from - start) / self.bucket).unwrap_or(usize::MAX)
        } else {
            self.buckets
        };
        (first..self.buckets).map_while(move |index| {
            let lo = self.bucket_start(index);
            (lo < until).then(|| {
                let hi = lo.saturating_add(self.bucket);
                (index, until.min(hi) - from.max(lo))
            })
        })
    }
}

/// One bucket of one series: how many of its seconds a reading covered, and
/// the reading integrated over them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Coverage {
    pub(crate) seconds: f64,
    pub(crate) integral: f64,
}

impl Coverage {
    fn covered(self) -> bool {
        self.seconds > 0.0
    }
}

/// Lay `rows` over `window`: each reading stands from its own time until the
/// next row, and the part of that inside each bucket is added to the bucket.
/// Rows in any order; a row outside the window counts for the part it stands
/// inside it.
///
/// A reading never stands into a stretch `UPower` was not reading (`unread`,
/// from [`unread`]): it stops where that stretch starts. Past that, how long a
/// reading stands with no row after it is [`Kind::hold`]: for the rate, as
/// long as nothing follows, since a rate that holds one value writes no row
/// while `UPower` keeps reading it (a silence `unread` does not hold is such a
/// plateau, or runs up to now); for the charge, at most [`MAX_HOLD`], after
/// which [`fill_gaps`] draws on from it.
///
/// For the charge, the newest reading at or before the window's start stands
/// across the first bucket (or until the row after it) whatever its age: a
/// battery that sat at one value wrote no row since, so that reading is what
/// the battery read at the start, and [`fill_gaps`] draws on from it.
///
/// A window that would start before the epoch (a clock within a day of 1970:
/// a board with no RTC, before NTP) covers nothing.
pub(crate) fn resample(
    rows: &[HistoryRow],
    kind: Kind,
    window: Window,
    unread: &[(u32, u32)],
) -> Vec<Coverage> {
    let mut out = vec![Coverage::default(); window.buckets];
    if window.before_the_epoch() {
        return out;
    }
    let mut rows = rows.to_vec();
    rows.sort_by_key(|row| row.0);
    let start = window.bucket_start(0);
    let seed = kind
        .seeds_the_start()
        .then(|| {
            rows.iter().rposition(|&(time, value, state)| {
                time <= start && kind.reading(value, state).is_some()
            })
        })
        .flatten();
    for (i, &(time, value, state)) in rows.iter().enumerate() {
        let Some(reading) = kind.reading(value, state) else {
            continue;
        };
        let next = rows.get(i + 1).map_or(u32::MAX, |row| row.0);
        // The next row, or where the next stretch `UPower` was not reading
        // starts if that is sooner: the reading stops there.
        let stop = unread
            .iter()
            .map(|&(from, _)| from)
            .filter(|&from| from > time)
            .fold(next, u32::min);
        let mut until = stop.min(time.saturating_add(kind.hold())).min(window.end);
        if seed == Some(i) {
            let first_bucket = start.saturating_add(window.bucket);
            until = until.max(stop.min(first_bucket).min(window.end));
        }
        for (index, seconds) in window.overlaps(time, until) {
            let seconds = f64::from(seconds);
            out[index].seconds += seconds;
            out[index].integral += seconds * reading;
        }
    }
    out
}

/// Whether the rows from `at` on, `at` being the first row after a silence
/// that followed a discharging rate row reading `opened`, show that `UPower`
/// had not been reading the battery before them (see the module docs'
/// "Gaps"):
///
/// - a daemon-start marker, in either series, in the read at `at`;
/// - the rate `UPower` writes on a resume, [`DISTRUSTED_RATE`] or less, from
///   `at` to [`RESUME_LATENESS`] after it, since a uevent's read can come
///   first; or in the read at `at` alone when `opened` was itself
///   [`DISTRUSTED_RATE`] or less (an estimate's 0 W plateau, which reads 0 W
///   again within the minute after its next step). That row is recorded in
///   whatever state the battery wakes in: discharging on battery, but
///   charging, full or waiting to charge if it was plugged in while asleep,
///   and a suspend on battery is as unread either way.
///
/// A read is the rows stamped in the second of `at` or the one after it:
/// `UPower` writes a read's charge row and then its rate row, each stamped
/// with its own clock reading (`update_history`, `src/up-device.c:211-213`;
/// `up_history_item_set_time_to_present`,
/// `libupower-glib/up-history-item.c:117-125`), so a second can turn between
/// the two.
fn shows_a_break(at: u32, opened: f64, rate: &[HistoryRow], charge: &[HistoryRow]) -> bool {
    let of_the_read = |time: u32| (at..=at.saturating_add(1)).contains(&time);
    let lateness = if opened > DISTRUSTED_RATE {
        RESUME_LATENESS
    } else {
        1
    };
    let of_the_resume = |time: u32| (at..=at.saturating_add(lateness)).contains(&time);
    rate.iter()
        .chain(charge)
        .any(|&(time, _, state)| of_the_read(time) && state == STATE_UNKNOWN)
        || rate
            .iter()
            .any(|&(time, value, _)| of_the_resume(time) && value <= DISTRUSTED_RATE)
}

/// The stretches `UPower` was not reading this battery, as `(from, until)`
/// in unix seconds, oldest first, from its `rate` and `charge` rows in any
/// order (see the module docs' "Gaps").
///
/// A stretch needs two things from the record, a silence and a break:
///
/// - **The silence:** a rate row recorded **discharging**, then no row of
///   either series for more than [`MAX_HOLD`]. The stretch runs from
///   [`MAX_HOLD`] after that row to the next row. Only such a row opens one:
///   a silence after any other row, and any silence in the charge, is taken
///   for a plateau.
/// - **The break:** the read that ends the silence, or the resume's row up to
///   [`RESUME_LATENESS`] after it, shows that `UPower` had stopped reading
///   ([`shows_a_break`]): a daemon start, or a resume. A
///   silence ended by anything else was a discharging rate that held one
///   value while `UPower` read it all along (#1720 review, MED-1). A silence
///   with no row after it is never a stretch: it runs up to now, and `UPower`
///   has just answered `GetHistory`, so it is reading.
pub(crate) fn unread(rate: &[HistoryRow], charge: &[HistoryRow]) -> Vec<(u32, u32)> {
    let mut times: Vec<u32> = rate.iter().chain(charge).map(|row| row.0).collect();
    times.sort_unstable();
    let mut out: Vec<(u32, u32)> = rate
        .iter()
        .filter(|&&(_, value, state)| state == STATE_DISCHARGING && value.is_finite())
        .filter_map(|&(time, opened, _)| {
            let next = *times.get(times.partition_point(|&t| t <= time))?;
            let from = time.saturating_add(MAX_HOLD);
            (next > from && shows_a_break(next, opened, rate, charge)).then_some((from, next))
        })
        .collect();
    out.sort_unstable();
    out
}

/// How many seconds of each bucket of `window` lie in the stretches `unread`
/// ([`unread`]).
///
/// A window that would start before the epoch covers nothing.
pub(crate) fn unrecorded(unread: &[(u32, u32)], window: Window) -> Vec<f64> {
    let mut out = vec![0.0; window.buckets];
    if window.before_the_epoch() {
        return out;
    }
    for &(from, until) in unread {
        for (index, seconds) in window.overlaps(from, until) {
            out[index] += f64::from(seconds);
        }
    }
    out
}

/// The drawn series for `coverage`, of which `unrecorded` seconds per bucket
/// `UPower` was not reading ([`unrecorded`]). A bucket it read none of is a
/// gap (`None`) in either series.
///
/// The charge is each covered bucket's mean, filled by [`fill_gaps`]
/// between the stretches `UPower` was not reading: a straight line across a
/// stretch with no row (a plateau), and the last reading held up to a gap or
/// the window's end; it starts at its first reading rather than holding that
/// back to the window's start. With no bucket covered there is no charge to
/// draw, and it is empty. The rate is each bucket's mean over the part of it
/// `UPower` read, uncovered seconds there counting as no discharge, so a rate
/// history `UPower` answered with nothing in the window (a battery docked all
/// day) draws 0 W.
pub(crate) fn finish(
    kind: Kind,
    coverage: &[Coverage],
    unrecorded: &[f64],
    bucket: u32,
) -> Vec<Option<f64>> {
    let full = f64::from(bucket);
    let unread = |i: usize| unrecorded.get(i).copied().unwrap_or(0.0);
    match kind {
        Kind::Rate => coverage
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let read = full - unread(i);
                (read > 0.0).then(|| c.integral / read)
            })
            .collect(),
        Kind::Charge if !coverage.iter().any(|c| c.covered()) => Vec::new(),
        Kind::Charge => {
            let means: Vec<Option<f64>> = coverage
                .iter()
                .map(|c| c.covered().then(|| c.integral / c.seconds))
                .collect();
            let read: Vec<bool> = (0..coverage.len()).map(|i| unread(i) < full).collect();
            fill_gaps(&means, &read)
        }
    }
}

/// `means`, filled in every bucket `read` says `UPower` read, and `None` (a
/// gap) in every other.
///
/// The read buckets fall into runs between the gaps, and each run is filled
/// on its own (#1720 review), so no line reaches across a gap to bend the
/// buckets on either side of it: between two values on the straight line
/// joining them, and after a run's last value with that value, up to the gap.
/// Before a run's first value it holds the last value before the gap: the
/// reading that stood, since `UPower` writes a charge row on a resume only
/// when the charge moved. Before the first value of all it stays `None`: a
/// line starts where its readings start.
fn fill_gaps(means: &[Option<f64>], read: &[bool]) -> Vec<Option<f64>> {
    let is_read = |i: usize| read.get(i).copied().unwrap_or(true);
    let mut out = vec![None; means.len()];
    // The last value before the run being filled.
    let mut held = None;
    let mut start = 0;
    while start < means.len() {
        if !is_read(start) {
            start += 1;
            continue;
        }
        let end = (start..means.len())
            .find(|&i| !is_read(i))
            .unwrap_or(means.len());
        let known: Vec<(usize, f64)> = (start..end)
            .filter_map(|i| means[i].map(|v| (i, v)))
            .collect();
        let mut after = 0;
        for (i, slot) in out.iter_mut().enumerate().take(end).skip(start) {
            while after < known.len() && known[after].0 < i {
                after += 1;
            }
            *slot = match (after.checked_sub(1).map(|b| known[b]), known.get(after)) {
                (_, Some(&(at, v))) if at == i => Some(v),
                (Some((lo, a)), Some(&(hi, b))) => {
                    let t = crate::cast::usize_to_f64(i - lo) / crate::cast::usize_to_f64(hi - lo);
                    Some((b - a).mul_add(t, a))
                }
                (Some((_, a)), None) => Some(a),
                (None, _) => held,
            };
        }
        held = known.last().map(|&(_, v)| v).or(held);
        start = end;
    }
    out
}

/// `series`, or nothing when it has no value at all: a series of gaps alone
/// is no line, and [`BatteryTrace`]'s non-empty series always have one.
fn drawn(series: Vec<Option<f64>>) -> Vec<Option<f64>> {
    if series.iter().any(Option::is_some) {
        series
    } else {
        Vec::new()
    }
}

/// What one pass read for one battery: each series' rows, or `None` where
/// `GetHistory` failed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fetched {
    pub(crate) path: String,
    pub(crate) charge: Option<Vec<HistoryRow>>,
    pub(crate) rate: Option<Vec<HistoryRow>>,
    /// The battery's live `Percentage`, from the pass's `GetAll`: what the
    /// charge falls back on when its reply has no row to seed the window's
    /// start from (see [`seed_from_live`]). `None` when the property is
    /// missing or not a number.
    pub(crate) live_charge: Option<f64>,
    /// The battery's `NativePath`, from the same `GetAll`
    /// ([`BatteryTrace::native_path`]). `None` when it is missing, not a
    /// string, or empty.
    pub(crate) native_path: Option<String>,
}

/// The charge rows to lay over `window`: `rows` as `UPower` sent them, plus,
/// when `rows` holds no reading at all (an empty reply, or nothing but
/// markers), one reading of the battery's live `Percentage` at the window's
/// start.
///
/// Only then. A seed row at or before the start wins over the live value, and
/// so does any reading inside the window with nothing older: that is a short
/// history (a fresh install), which starts the graph where it starts and
/// reads `last N h`. What is left is a battery that has not moved a whole
/// percent for longer than the log `UPower` answers from; its charge is known,
/// so it draws at worst a flat line at the value it has now.
fn seed_from_live(rows: &[HistoryRow], live: Option<f64>, window: Window) -> Vec<HistoryRow> {
    let mut rows = rows.to_vec();
    let has_reading = rows
        .iter()
        .any(|&(_, value, state)| Kind::Charge.reading(value, state).is_some());
    if let Some(live) = live.filter(|live| live.is_finite() && !has_reading) {
        // The state only has to be a known one for the row to read.
        rows.push((window.bucket_start(0), live, STATE_DISCHARGING));
    }
    rows
}

/// The newest row of `rows` that is a reading, as `kind` reads it.
fn newest_reading(rows: &[HistoryRow], kind: Kind) -> Option<f64> {
    rows.iter()
        .filter_map(|&(time, value, state)| kind.reading(value, state).map(|r| (time, r)))
        .max_by_key(|&(time, _)| time)
        .map(|(_, reading)| reading)
}

/// Put every battery's series on `window`, trimmed so they all start at the
/// first bucket any of them covers, with each battery's own record starting
/// where it does: before the first bucket any of a battery's series covers,
/// both its series are gaps, so a battery with a shorter history is not held
/// back to another's start (#1667). A battery with nothing covered is left
/// out. Nothing to draw (no battery covers two buckets) is the empty history.
pub(crate) fn assemble(fetched: &[Fetched], window: Window) -> BatteryHistory {
    /// One battery's two series laid over the whole window.
    struct Laid<'a> {
        path: &'a str,
        native_path: Option<&'a str>,
        charge: Option<Vec<Coverage>>,
        rate: Option<Vec<Coverage>>,
        rate_now: Option<f64>,
        /// Seconds per bucket `UPower` was not reading it ([`unrecorded`]).
        unrecorded: Vec<f64>,
    }

    /// The first bucket a battery's series cover: where its record starts.
    fn first_covered(laid: &Laid<'_>) -> Option<usize> {
        [&laid.charge, &laid.rate]
            .into_iter()
            .filter_map(|series| series.as_ref()?.iter().position(|c| c.covered()))
            .min()
    }

    let laid: Vec<Laid<'_>> = fetched
        .iter()
        .map(|f| {
            // Read from `UPower`'s own rows: the live percentage's seed row is
            // not one.
            let unread = unread(
                f.rate.as_deref().unwrap_or_default(),
                f.charge.as_deref().unwrap_or_default(),
            );
            Laid {
                path: f.path.as_str(),
                native_path: f.native_path.as_deref(),
                charge: f.charge.as_deref().map(|rows| {
                    resample(
                        &seed_from_live(rows, f.live_charge, window),
                        Kind::Charge,
                        window,
                        &unread,
                    )
                }),
                rate: f
                    .rate
                    .as_deref()
                    .map(|rows| resample(rows, Kind::Rate, window, &unread)),
                rate_now: f
                    .rate
                    .as_deref()
                    .and_then(|rows| newest_reading(rows, Kind::Rate)),
                unrecorded: unrecorded(&unread, window),
            }
        })
        .collect();
    let first = laid.iter().filter_map(first_covered).min();
    let Some(first) = first.filter(|&first| window.buckets.saturating_sub(first) >= 2) else {
        return BatteryHistory::default();
    };
    let batteries = laid
        .iter()
        .filter_map(|l| {
            // Before its own record starts, a battery has no value to draw.
            let own = first_covered(l)?;
            let unread = &l.unrecorded[first..];
            let draw = |series: &Option<Vec<Coverage>>, kind| {
                let mut drawn_series = series.as_ref().map_or_else(Vec::new, |c| {
                    finish(kind, &c[first..], unread, window.bucket)
                });
                for value in drawn_series.iter_mut().take(own - first) {
                    *value = None;
                }
                drawn(drawn_series)
            };
            Some(BatteryTrace {
                path: l.path.to_owned(),
                native_path: l.native_path.map(str::to_owned),
                charge: draw(&l.charge, Kind::Charge),
                rate: draw(&l.rate, Kind::Rate),
                rate_now: l.rate_now,
            })
        })
        .filter(|trace| !trace.charge.is_empty() || !trace.rate.is_empty())
        .collect();
    BatteryHistory {
        batteries,
        span: Duration::from_secs(u64::from(window.end - window.bucket_start(first))),
    }
}

/// Whether the device at `path` with these `org.freedesktop.UPower.Device`
/// properties is a battery whose history the graphs draw: a battery
/// (`Type`), that powers the machine (`PowerSupply`, which a mouse's or a
/// headset's does not), that keeps history (`HasHistory`, which a removed
/// battery and the display device do not), and is not the display device.
pub(crate) fn is_history_battery(path: &str, props: &HashMap<String, OwnedVariant>) -> bool {
    path != DISPLAY_DEVICE_PATH
        && property::<u32>(props, "Type") == Some(KIND_BATTERY)
        && property::<bool>(props, "PowerSupply") == Some(true)
        && property::<bool>(props, "HasHistory") == Some(true)
}

fn property<T>(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<T>
where
    T: TryFrom<OwnedVariant>,
{
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| T::try_from(v).ok())
}

/// The reads whose failure is being reported, by name: one warning when a
/// failure starts, debug lines while it lasts, and an info line when the read
/// answers again.
#[derive(Debug, Default)]
pub(crate) struct Streaks(HashSet<String>);

impl Streaks {
    fn failed(&mut self, what: &str, error: &BusError) {
        if self.0.insert(what.to_owned()) {
            tracing::warn!(what, %error, "upower history: a read failed");
        } else {
            tracing::debug!(what, %error, "upower history: a read is still failing");
        }
    }

    fn answered(&mut self, what: &str) {
        if self.0.remove(what) {
            tracing::info!(what, "upower history: a read answers again");
        }
    }
}

/// Whether `error` says `UPower` did not answer the call at all, rather than
/// answering with an error: nothing owns its name (it stopped, or is between
/// the two halves of a restart), it left without replying (`NoReply`, what the
/// bus answers for a daemon that exits mid-call), the connection dropped, or
/// the call ran out of its own deadline. See the module docs: such an error
/// fails the whole pass.
fn upower_did_not_answer(error: &BusError) -> bool {
    error.is_transient()
        || error.is_timeout()
        || error.is_no_owner()
        || matches!(
            error,
            BusError::Permanent { dbus_name: Some(name), .. }
                if name == "org.freedesktop.DBus.Error.NoReply"
        )
}

/// How one call of a pass went.
enum Read<T> {
    /// `UPower` answered.
    Answered(T),
    /// `UPower` answered with an error: that device or series is left out.
    Refused,
    /// `UPower` did not answer ([`upower_did_not_answer`]): the pass fails.
    NoAnswer,
}

/// Sort one call's `result` into a [`Read`], reporting a failure through
/// `streaks` under `what`.
fn read<T>(result: Result<T, BusError>, what: &str, streaks: &mut Streaks) -> Read<T> {
    match result {
        Ok(answer) => {
            streaks.answered(what);
            Read::Answered(answer)
        }
        Err(error) => {
            streaks.failed(what, &error);
            if upower_did_not_answer(&error) {
                Read::NoAnswer
            } else {
                Read::Refused
            }
        }
    }
}

/// One pass over `UPower`: enumerate, keep the history batteries, and read
/// both series of each. `call` is the builder every call starts from (the
/// system bus in production, a test's bus in a test).
///
/// `None` when the pass failed: `EnumerateDevices` failed, or any call met a
/// `UPower` that did not answer (see the module docs). A device whose
/// properties `UPower` refused is skipped; a series whose `GetHistory` it
/// refused is `None`. Each call is awaited before the next is built, so no
/// call is ever held unpolled behind another (#1657).
pub(crate) async fn fetch<C>(call: &C, streaks: &mut Streaks) -> Option<Vec<Fetched>>
where
    C: Fn() -> CallBuilder<()>,
{
    const ENUMERATE: &str = "EnumerateDevices";
    let paths = call()
        .at_path(MANAGER_PATH)
        .iface(UPOWER_NAME)
        .method("EnumerateDevices")
        .args(())
        .timeout(CALL_TIMEOUT)
        .no_auto_start()
        .send::<Vec<OwnedObjectPath>>()
        .await;
    let Read::Answered(paths) = read(paths, ENUMERATE, streaks) else {
        return None;
    };
    let mut out = Vec::new();
    for path in &paths {
        let path = path.as_str();
        let props = call()
            .at_path(path)
            .iface("org.freedesktop.DBus.Properties")
            .method("GetAll")
            .args((DEVICE_IFACE,))
            .timeout(CALL_TIMEOUT)
            .no_auto_start()
            .send::<HashMap<String, OwnedVariant>>()
            .await;
        let props = match read(props, &format!("{path} properties"), streaks) {
            Read::Answered(props) => props,
            Read::Refused => continue,
            Read::NoAnswer => return None,
        };
        if !is_history_battery(path, &props) {
            continue;
        }
        let mut series = [None, None];
        for (slot, kind) in series.iter_mut().zip([Kind::Charge, Kind::Rate]) {
            *slot = match history(call, path, kind, streaks).await {
                Read::Answered(rows) => Some(rows),
                Read::Refused => None,
                Read::NoAnswer => return None,
            };
        }
        let [charge, rate] = series;
        out.push(Fetched {
            path: path.to_owned(),
            charge,
            rate,
            live_charge: property::<f64>(&props, "Percentage"),
            native_path: property::<String>(&props, "NativePath").filter(|name| !name.is_empty()),
        });
    }
    Some(out)
}

/// One `GetHistory` call, its failure reported through `streaks`.
async fn history<C>(
    call: &C,
    path: &str,
    kind: Kind,
    streaks: &mut Streaks,
) -> Read<Vec<HistoryRow>>
where
    C: Fn() -> CallBuilder<()>,
{
    let (timespan, resolution) = kind.request();
    let rows = call()
        .at_path(path)
        .iface(DEVICE_IFACE)
        .method("GetHistory")
        .args((kind.wire(), timespan, resolution))
        .timeout(CALL_TIMEOUT)
        .no_auto_start()
        .send::<Vec<HistoryRow>>()
        .await;
    read(
        rows,
        &format!("{path} GetHistory({})", kind.wire()),
        streaks,
    )
}

/// The poll cadence: [`HISTORY_RETRY`] right after a pass `UPower` did not
/// finish, [`HISTORY_POLL`] otherwise.
fn cadence(pass_failed: bool) -> Duration {
    if pass_failed {
        HISTORY_RETRY
    } else {
        HISTORY_POLL
    }
}

/// Now, in unix seconds as `UPower` counts them.
fn unix_now() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u32::try_from(d.as_secs()).unwrap_or(u32::MAX))
}

/// The history poll: while `active` (the Power drawer is on screen), read
/// `UPower` at once and then every [`HISTORY_POLL`], and publish what it
/// answers to `writer`; while not, read nothing. A failed pass publishes
/// nothing and tries again after [`HISTORY_RETRY`], so the graphs keep the last
/// history read, the way the Charge row keeps `UPower`'s last values while it
/// is gone. With no history ever read, `writer` stays empty and the graphs
/// stay hidden.
pub(crate) async fn poll<C>(active: Mutable<bool>, writer: Mutable<BatteryHistory>, call: C)
where
    C: Fn() -> CallBuilder<()> + Clone + Send + Sync + 'static,
{
    poll_with(active, writer, call, cadence).await;
}

/// [`poll`] with the cadence injected, so a test against a real bus can poll
/// every few milliseconds instead of every minute.
async fn poll_with<C, K>(
    active: Mutable<bool>,
    writer: Mutable<BatteryHistory>,
    call: C,
    cadence: K,
) where
    C: Fn() -> CallBuilder<()> + Clone + Send + Sync + 'static,
    K: Fn(bool) -> Duration,
{
    // State that lives across passes, behind the `Arc`s `gated_poll`'s plain
    // `FnMut() -> Fut` sampler needs (see `app_usage::poll_loop`). The streak
    // set is moved into each pass and back, so no lock is held across an await.
    let streaks = Arc::new(Mutex::new(Streaks::default()));
    let pass_failed = Arc::new(AtomicBool::new(false));
    let failed = pass_failed.clone();
    gated_poll(
        active,
        move || cadence(failed.load(Ordering::Relaxed)),
        writer,
        move || {
            let (call, streaks, pass_failed) = (call.clone(), streaks.clone(), pass_failed.clone());
            async move {
                let mut own =
                    std::mem::take(&mut *streaks.lock().unwrap_or_else(PoisonError::into_inner));
                let fetched = fetch(&call, &mut own).await;
                *streaks.lock().unwrap_or_else(PoisonError::into_inner) = own;
                pass_failed.store(fetched.is_none(), Ordering::Relaxed);
                // `None` leaves `writer` as it is: `gated_poll` publishes only
                // a `Some`.
                fetched.map(|fetched| assemble(&fetched, Window::ending(unix_now())))
            }
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::{
        BatteryHistory, BatteryTrace, CHARGE_TIMESPAN, Coverage, Fetched, HISTORY_POLL,
        HISTORY_RETRY, HistoryRow, Kind, MAX_HOLD, RATE_TIMESPAN, Window, assemble, cadence,
        fill_gaps, finish, is_history_battery, resample, unread, unrecorded, upower_did_not_answer,
    };
    use hytte_bus::BusError;
    use std::collections::HashMap;
    use std::time::Duration;
    use zbus::OwnedVariant;

    /// `UpDeviceState`s, as the wire carries them.
    const UNKNOWN: u32 = 0;
    const CHARGING: u32 = 1;
    const DISCHARGING: u32 = 2;
    const FULL: u32 = 4;

    /// Six buckets of 100 s, the last ending at 1 600: buckets start at
    /// 1 000, 1 100, …, 1 500. Small numbers, so every expected value below is
    /// worked by hand.
    fn window() -> Window {
        Window {
            end: 1_600,
            bucket: 100,
            buckets: 6,
        }
    }

    fn seconds(coverage: &[Coverage]) -> Vec<f64> {
        coverage.iter().map(|c| c.seconds).collect()
    }

    fn means(coverage: &[Coverage]) -> Vec<Option<f64>> {
        coverage
            .iter()
            .map(|c| (c.seconds > 0.0).then(|| c.integral / c.seconds))
            .collect()
    }

    // ── The `a(udu)` rows → readings ─────────────────────────────────────────

    /// A marker (state unknown, value 0) is not a reading, and neither is a
    /// value that is not a number. A rate is discharge only while discharging.
    #[test]
    fn a_row_reads_by_its_state() {
        assert_eq!(Kind::Charge.reading(57.0, DISCHARGING), Some(57.0));
        assert_eq!(Kind::Charge.reading(80.0, CHARGING), Some(80.0));
        assert_eq!(
            Kind::Charge.reading(0.0, UNKNOWN),
            None,
            "the restart marker"
        );
        assert_eq!(Kind::Rate.reading(0.0, UNKNOWN), None, "the restart marker");
        assert_eq!(Kind::Charge.reading(f64::NAN, DISCHARGING), None);
        assert_eq!(Kind::Rate.reading(f64::INFINITY, DISCHARGING), None);
        assert_eq!(Kind::Rate.reading(8.5, DISCHARGING), Some(8.5));
        assert_eq!(
            Kind::Rate.reading(30.0, CHARGING),
            Some(0.0),
            "charging is no discharge"
        );
        assert_eq!(Kind::Rate.reading(0.0, FULL), Some(0.0));
    }

    /// The `type` argument is `UPower`'s own spelling (`src/up-device.c:665`).
    #[test]
    fn the_wire_names_are_upowers() {
        assert_eq!(Kind::Charge.wire(), "charge");
        assert_eq!(Kind::Rate.wire(), "rate");
    }

    // ── Resampling onto the time axis ─────────────────────────────────────────

    /// A reading stands until the next row: 50 % at 1 000 and 60 % at 1 150
    /// split bucket 1 in half, and each bucket's value is the time-weighted
    /// mean of what stood in it.
    ///
    /// **Falsified** by laying rows out by index (each row its own bucket):
    /// bucket 1 then reads 60 instead of 55.
    #[test]
    fn a_reading_stands_until_the_next_row() {
        let rows: Vec<HistoryRow> = vec![(1_000, 50.0, DISCHARGING), (1_150, 60.0, CHARGING)];
        let laid = resample(&rows, Kind::Charge, window(), &[]);
        assert_eq!(
            means(&laid),
            vec![
                Some(50.0),
                Some(55.0),
                Some(60.0),
                Some(60.0),
                Some(60.0),
                Some(60.0)
            ]
        );
        assert_eq!(seconds(&laid), vec![100.0; 6]);
    }

    /// `UPower` answers newest first (`src/up-history.c:225`); the order the rows
    /// arrive in changes nothing.
    #[test]
    fn rows_in_any_order_resample_the_same() {
        let sorted: Vec<HistoryRow> = vec![
            (1_000, 50.0, DISCHARGING),
            (1_150, 60.0, DISCHARGING),
            (1_300, 40.0, DISCHARGING),
        ];
        let mut newest_first = sorted.clone();
        newest_first.reverse();
        let shuffled = vec![sorted[1], sorted[2], sorted[0]];
        let want = resample(&sorted, Kind::Charge, window(), &[]);
        assert_eq!(resample(&newest_first, Kind::Charge, window(), &[]), want);
        assert_eq!(resample(&shuffled, Kind::Charge, window(), &[]), want);
    }

    /// A charge reading with no row after it stands for [`MAX_HOLD`] and no
    /// longer ([`fill_gaps`] draws on from it). Here the hold is 900 s, so a
    /// reading at 1 000 in a window ending at 1 600 still covers all of it —
    /// and one in a 30-bucket window covers 9 buckets.
    #[test]
    fn a_reading_stands_for_at_most_the_hold() {
        let long = Window {
            end: 4_000,
            bucket: 100,
            buckets: 30,
        };
        let laid = resample(&[(1_000, 80.0, DISCHARGING)], Kind::Charge, long, &[]);
        let covered: Vec<bool> = laid.iter().map(|c| c.seconds > 0.0).collect();
        let hold_buckets = usize::try_from(MAX_HOLD / 100).expect("small");
        let mut want = vec![false; 30];
        for w in &mut want[..hold_buckets] {
            *w = true;
        }
        assert_eq!(covered, want, "a reading covers {MAX_HOLD} s after its row");
    }

    /// The marker a daemon start appends ends the reading before it and draws
    /// nothing itself: no dip to 0 %.
    ///
    /// **Falsified** by treating a state-unknown row as a reading: bucket 2
    /// then reads 0.
    #[test]
    fn a_restart_marker_ends_the_reading_before_it_and_reads_nothing() {
        let rows: Vec<HistoryRow> = vec![
            (1_000, 70.0, DISCHARGING),
            (1_200, 0.0, UNKNOWN),
            (1_300, 68.0, DISCHARGING),
        ];
        let laid = resample(&rows, Kind::Charge, window(), &[]);
        assert_eq!(seconds(&laid), vec![100.0, 100.0, 0.0, 100.0, 100.0, 100.0]);
        assert_eq!(
            means(&laid),
            vec![
                Some(70.0),
                Some(70.0),
                None,
                Some(68.0),
                Some(68.0),
                Some(68.0)
            ]
        );
    }

    /// A row before the window counts for the part of its hold inside it; a
    /// row after the window's end (a clock that moved) counts for nothing.
    #[test]
    fn rows_outside_the_window_count_only_inside_it() {
        let rows: Vec<HistoryRow> = vec![
            (500, 42.0, DISCHARGING),   // holds 900 s: 500..1 400
            (1_700, 99.0, DISCHARGING), // after the end
        ];
        let laid = resample(&rows, Kind::Charge, window(), &[]);
        assert_eq!(seconds(&laid), vec![100.0, 100.0, 100.0, 100.0, 0.0, 0.0]);
        assert_eq!(means(&laid)[0], Some(42.0));
    }

    /// An empty reply covers nothing, and a single row covers from its own
    /// time on.
    #[test]
    fn empty_and_single_point_replies() {
        assert_eq!(
            seconds(&resample(&[], Kind::Charge, window(), &[])),
            vec![0.0; 6]
        );
        let laid = resample(&[(1_450, 33.0, DISCHARGING)], Kind::Charge, window(), &[]);
        assert_eq!(seconds(&laid), vec![0.0, 0.0, 0.0, 0.0, 50.0, 100.0]);
        assert_eq!(means(&laid)[4], Some(33.0));
    }

    // ── Drawing a series ─────────────────────────────────────────────────────

    /// The charge draws a straight line across a stretch with no row and holds
    /// its last reading after the last row, but starts at its first reading;
    /// with nothing covered there is no charge to draw. The rate counts
    /// uncovered time `UPower` read as no discharge, so an answered rate
    /// history with nothing in the window draws 0 W.
    ///
    /// **Falsified** by holding the first reading back to the start (the
    /// leading bucket reads 80).
    #[test]
    fn gaps_fill_by_kind() {
        assert_eq!(
            fill_gaps(
                &[None, Some(80.0), None, None, Some(50.0), None],
                &[true; 6]
            ),
            vec![
                None,
                Some(80.0),
                Some(70.0),
                Some(60.0),
                Some(50.0),
                Some(50.0)
            ]
        );
        let half = Coverage {
            seconds: 50.0,
            integral: 50.0 * 8.0,
        };
        let none = Coverage::default();
        let read = [0.0, 0.0];
        assert_eq!(
            finish(Kind::Rate, &[half, none], &read, 100),
            vec![Some(4.0), Some(0.0)]
        );
        assert_eq!(
            finish(Kind::Rate, &[none, none], &read, 100),
            vec![Some(0.0), Some(0.0)]
        );
        assert_eq!(finish(Kind::Charge, &[none, none], &read, 100), Vec::new());
    }
    /// The suspend the gap rule exists for: discharging at 8 W, asleep, and
    /// awake again with the 0 W row a resume writes (`UPower` distrusts the
    /// rate for 10 s, `src/up-device-battery.c:262-265`, `:355-358`), then
    /// 6 W. Past the hold `UPower` was not reading, so both series are gaps
    /// across the night; the bucket the machine fell asleep in is the mean of
    /// the part `UPower` read.
    ///
    /// Production's own geometry: buckets of 900 s, a hold of 900 s.
    ///
    /// **Falsified** by a reading that stands into the stretch (the rate reads
    /// 8 W across the night), or by [`unread`] never finding the night (it is
    /// drawn as 0 W and a straight line).
    #[test]
    fn a_suspend_on_battery_is_a_gap_in_both_series() {
        let night = Window {
            end: 4_500,
            bucket: 900,
            buckets: 5,
        };
        // Bucket starts: 0, 900, 1 800, 2 700, 3 600. The last reading before
        // the suspend is at 450, so its hold ends at 1 350, half way through
        // bucket 1, and `UPower` read nothing from there to the wake at 3 600.
        let rate: Vec<HistoryRow> = vec![
            (450, 8.0, DISCHARGING),
            (3_600, 0.0, DISCHARGING),
            (3_630, 6.0, DISCHARGING),
        ];
        let charge: Vec<HistoryRow> = vec![(450, 90.0, DISCHARGING), (3_600, 60.0, DISCHARGING)];
        let stretches = unread(&rate, &charge);
        assert_eq!(stretches, [(1_350, 3_600)]);
        let not_read = unrecorded(&stretches, night);
        assert_eq!(not_read, vec![0.0, 450.0, 900.0, 900.0, 0.0]);
        assert_eq!(
            finish(
                Kind::Rate,
                &resample(&rate, Kind::Rate, night, &stretches),
                &not_read,
                night.bucket
            ),
            vec![Some(4.0), Some(8.0), None, None, Some(5.8)],
            "half of bucket 0 at 8 W and half at nothing yet; bucket 1 read only its \
             first half, at 8 W; then nothing until the wake; then 30 s at 0 W and \
             870 s at 6 W"
        );
        assert_eq!(
            finish(
                Kind::Charge,
                &resample(&charge, Kind::Charge, night, &stretches),
                &not_read,
                night.bucket
            ),
            vec![Some(90.0), Some(90.0), None, None, Some(60.0)]
        );
    }

    /// **The charge holds its reading up to a gap (#1720 review, NIT).** Awake
    /// and discharging from 0, with the rate moving every 30 s and the charge
    /// at 90 % with no whole percent gone before the suspend at 2 400 s; asleep
    /// until 15 300 s, when the resume writes its 0 W row and a charge row at
    /// 83 %. The awake buckets read 90 % right up to the break, not a slope
    /// toward the 83 % on its far side; and with no charge row at the resume
    /// (the charge had not moved), the reading before the gap stands on after
    /// it until the next row.
    ///
    /// **Falsified** by filling the charge across the whole window before
    /// masking the gaps (`90, 89.6, 89.2, 88.8` before the break).
    #[test]
    fn the_charge_holds_its_reading_up_to_a_gap() {
        let w = Window {
            end: 18_000,
            bucket: 900,
            buckets: 20,
        };
        let moving = |from: u32, to: u32| {
            (0..)
                .map(move |i: u32| from + i * 30)
                .take_while(move |t| *t <= to)
                .map(|t| (t, 6.0 + f64::from(t / 30 % 5) * 0.1, DISCHARGING))
        };
        let mut rate: Vec<HistoryRow> = moving(0, 2_400).collect();
        rate.push((15_300, 0.0, DISCHARGING));
        rate.extend(moving(15_330, 18_000));
        let drawn = |charge: &[HistoryRow]| {
            let stretches = unread(&rate, charge);
            finish(
                Kind::Charge,
                &resample(charge, Kind::Charge, w, &stretches),
                &unrecorded(&stretches, w),
                w.bucket,
            )
        };
        let mut want = vec![Some(90.0); 4];
        want.extend([None; 13]);
        want.extend([Some(83.0); 3]);
        assert_eq!(
            drawn(&[(0, 90.0, DISCHARGING), (15_300, 83.0, DISCHARGING)]),
            want
        );
        // No charge row at the resume: 90 % stands until 89 % at 16 200.
        let mut want = vec![Some(90.0); 4];
        want.extend([None; 13]);
        want.extend([Some(90.0), Some(89.0), Some(89.0)]);
        assert_eq!(
            drawn(&[(0, 90.0, DISCHARGING), (16_200, 89.0, DISCHARGING)]),
            want
        );
        // The fill itself: a run's end holds; a run's start holds the value
        // before the gap.
        assert_eq!(
            fill_gaps(
                &[Some(90.0), None, None, None, Some(60.0)],
                &[true, true, false, false, true]
            ),
            [Some(90.0), Some(90.0), None, None, Some(60.0)]
        );
        assert_eq!(
            fill_gaps(
                &[Some(90.0), None, None, Some(80.0)],
                &[true, false, true, true]
            ),
            [Some(90.0), None, Some(90.0), Some(80.0)]
        );
    }

    // ── The gap rule: where `UPower` was not reading ─────────────────────────

    /// Six buckets of 900 s from 0 to 5 400: production's bucket and hold.
    fn day() -> Window {
        Window {
            end: 5_400,
            bucket: 900,
            buckets: 6,
        }
    }

    /// [`unrecorded`] over the stretches [`unread`] finds in these rows.
    fn unread_seconds(rate: &[HistoryRow], charge: &[HistoryRow], window: Window) -> Vec<f64> {
        unrecorded(&unread(rate, charge), window)
    }

    /// A discharging rate row, more than [`MAX_HOLD`] of silence, then a
    /// resume: a stretch `UPower` was not reading, from the hold's end to the
    /// resume. A silence with no row after it opens nothing: it runs up to
    /// now, and `UPower` has just answered.
    ///
    /// **Falsified** by reading a silence that runs up to now as unread (the
    /// trailing case reads `2 700 .. the end`).
    #[test]
    fn a_silence_after_a_discharging_rate_row_was_not_read() {
        // Awake again from 3 600, rows every ten minutes; the last one's hold
        // runs past the window's end.
        let rate: Vec<HistoryRow> = vec![
            (0, 8.0, DISCHARGING),
            (3_600, 0.0, DISCHARGING),
            (3_615, 7.0, DISCHARGING),
            (4_200, 7.5, DISCHARGING),
            (4_800, 7.2, DISCHARGING),
        ];
        assert_eq!(
            unread_seconds(&rate, &[], day()),
            vec![0.0, 900.0, 900.0, 900.0, 0.0, 0.0],
            "900 .. 3 600"
        );
        let trailing: Vec<HistoryRow> = vec![(1_800, 8.0, DISCHARGING)];
        assert_eq!(
            unread_seconds(&trailing, &[], day()),
            vec![0.0; 6],
            "a silence up to now was read"
        );
    }

    /// **A silence that runs up to now is read** (#1720 review, MED-2): a
    /// laptop idle on battery whose rate settled at a steady 1.2 W fifty
    /// minutes ago, so `UPower` has written no row since, while it answers
    /// `GetHistory` now. Neither series has a gap, and the discharge reads
    /// that 1.2 W up to now, the value the value column shows beside it.
    ///
    /// **Falsified** by reading the silence as unread (the last two buckets
    /// are gaps), or by holding the newest rate for [`MAX_HOLD`] only (they
    /// read 0 W).
    #[test]
    fn a_silence_up_to_now_is_read() {
        let now = 1_000_000;
        // Rows every 30 s with a moving rate for a day, until the reading
        // settles at 1.2 W 3 000 s ago; a charge row per percent.
        let mut rate: Vec<HistoryRow> = (0..2_780_u32)
            .map(|i| {
                (
                    now - 86_400 + i * 30,
                    4.0 + f64::from(i % 7) * 0.1,
                    DISCHARGING,
                )
            })
            .filter(|row| row.0 < now - 3_000)
            .collect();
        rate.push((now - 3_000, 1.2, DISCHARGING));
        let charge: Vec<HistoryRow> = (0..37_u32)
            .map(|k| (now - 86_400 + k * 2_300, 100.0 - f64::from(k), DISCHARGING))
            .collect();
        let history = assemble(
            &[fetched("/bat0", Some(charge), Some(rate))],
            Window::ending(now),
        );
        let bat0 = &history.batteries[0];
        assert!(bat0.charge.iter().all(Option::is_some), "{:?}", bat0.charge);
        assert!(bat0.rate.iter().all(Option::is_some), "{:?}", bat0.rate);
        assert_eq!(bat0.rate[93..], [Some(1.2); 3], "{:?}", &bat0.rate[90..]);
        assert_eq!(bat0.charge[93..], [Some(64.0); 3]);
        assert_eq!(bat0.rate_now, Some(1.2));
    }

    /// Rows every 30 s, a discharging battery being read, leave nothing
    /// unread, and a silence no longer than the hold is no stretch, even one
    /// a resume ends.
    #[test]
    fn rows_within_the_hold_are_read() {
        let moving: Vec<HistoryRow> = (0..180)
            .map(|i| (i * 30, 8.0 + f64::from(i % 3) * 0.1, DISCHARGING))
            .collect();
        assert_eq!(unread_seconds(&moving, &[], day()), vec![0.0; 6]);
        let just_held: Vec<HistoryRow> = vec![(0, 8.0, DISCHARGING), (MAX_HOLD, 0.0, DISCHARGING)];
        assert_eq!(unread_seconds(&just_held, &[], day()), vec![0.0; 6]);
    }

    /// **The plateau rule (#1720 review, MED-1).** A silence after a
    /// discharging rate row is a stretch only when the read that ends it shows
    /// a break. `UPower` writes a row only when the value changes
    /// (`src/up-history.c:773`, `:804`), so a discharging rate that holds one
    /// value, from firmware that reports a constant rate or an estimate whose
    /// energy reading does not move, is a long silence `UPower` read all
    /// along: it ends with the rate moving again, which no stop writes.
    ///
    /// **Falsified** by opening a stretch at any silence after a discharging
    /// rate row, whatever ends it.
    #[test]
    fn a_silence_a_moving_rate_ends_was_read() {
        let steady: Vec<HistoryRow> = vec![(0, 2.0, DISCHARGING), (3_600, 2.1, DISCHARGING)];
        assert_eq!(unread_seconds(&steady, &[], day()), vec![0.0; 6]);
        // Ended by a charge row alone: a whole percent gone, the rate still.
        let charge: Vec<HistoryRow> = vec![(3_600, 79.0, DISCHARGING)];
        assert_eq!(
            unread_seconds(&[(0, 2.0, DISCHARGING)], &charge, day()),
            vec![0.0; 6]
        );
        // And the rate stands across it, rather than reading 0 W.
        let laid = resample(&steady, Kind::Rate, day(), &unread(&steady, &[]));
        assert_eq!(
            finish(Kind::Rate, &laid, &[0.0; 6], day().bucket),
            [
                Some(2.0),
                Some(2.0),
                Some(2.0),
                Some(2.0),
                Some(2.1),
                Some(2.1)
            ]
        );
    }

    /// **A 0 W row is a resume only after a silence.** `UPower`'s estimated
    /// rate reads exactly 0 W while the battery's energy reading does not move
    /// (`src/up-device-battery.c:174-178`). Such a row that *starts* a plateau
    /// is the row a silence follows, and the rate moving again ends it: read
    /// all along. The same 0 W after a silence is the resume's distrusted rate
    /// (`:262-265`, `:355-358`): not read. The bound is `UPower`'s own trust
    /// threshold, 0.01 W (`:352`), and the resume's row can come up to
    /// `RESUME_LATENESS` after the row that ends the silence, not later.
    ///
    /// **Falsified** by reading any 0 W row as a resume (the estimate's
    /// plateau breaks), by reading none as one (the suspend draws as a line),
    /// or by matching the resume only in the second of the row that ends the
    /// silence (the rate row 2 s after the charge row draws as a line).
    #[test]
    fn a_low_rate_is_a_resume_only_after_a_silence() {
        // A 0 W estimate 30 s after a moving reading, then nothing until the
        // estimate moves again an hour later.
        let estimate: Vec<HistoryRow> = vec![
            (0, 1.5, DISCHARGING),
            (30, 0.0, DISCHARGING),
            (3_600, 1.2, DISCHARGING),
        ];
        assert_eq!(
            unread_seconds(&estimate, &[], day()),
            vec![0.0; 6],
            "a 0 W row that starts a plateau"
        );
        for resume in [0.0, 0.01] {
            let rate: Vec<HistoryRow> = vec![
                (0, 1.5, DISCHARGING),
                (3_600, resume, DISCHARGING),
                (3_615, 1.2, DISCHARGING),
            ];
            assert_eq!(
                unread_seconds(&rate, &[], day()),
                vec![0.0, 900.0, 900.0, 900.0, 0.0, 0.0],
                "{resume} W after a silence"
            );
        }
        let above: Vec<HistoryRow> = vec![(0, 1.5, DISCHARGING), (3_600, 0.02, DISCHARGING)];
        assert_eq!(
            unread_seconds(&above, &[], day()),
            vec![0.0; 6],
            "0.02 W is a reading"
        );
        let charging: Vec<HistoryRow> = vec![(0, 1.5, CHARGING), (3_600, 0.0, CHARGING)];
        assert_eq!(
            unread_seconds(&charging, &[], day()),
            vec![0.0; 6],
            "after a charging row a silence is a plateau, whatever ends it"
        );
        // The resume's charge row, and its rate row a second later, or up to
        // `RESUME_LATENESS` later, but not after that.
        let charge: Vec<HistoryRow> = vec![(3_600, 79.0, DISCHARGING)];
        for (late, want) in [
            (1, vec![0.0, 900.0, 900.0, 900.0, 0.0, 0.0]),
            (2, vec![0.0, 900.0, 900.0, 900.0, 0.0, 0.0]),
            (60, vec![0.0, 900.0, 900.0, 900.0, 0.0, 0.0]),
            (61, vec![0.0; 6]),
        ] {
            let rate: Vec<HistoryRow> =
                vec![(0, 1.5, DISCHARGING), (3_600 + late, 0.0, DISCHARGING)];
            assert_eq!(
                unread_seconds(&rate, &charge, day()),
                want,
                "the rate row {late} s after the charge row"
            );
        }
    }

    /// **A suspend on battery that resumes on AC is a gap too.** Plugged in
    /// while asleep, the battery wakes charging, full or waiting to charge,
    /// and the resume's distrusted 0 W rate row is recorded in that state
    /// (`src/up-device-battery.c:262-265`, `:355-358` zero the rate whatever
    /// the state). Read as a plateau instead, the last discharge rate before
    /// the suspend would stand across the whole night.
    ///
    /// **Falsified** by counting only a discharging 0 W row as a resume (the
    /// night is read, and draws 8 W).
    #[test]
    fn a_suspend_that_resumes_on_ac_is_a_gap() {
        for woke in [CHARGING, FULL, 5] {
            let rate: Vec<HistoryRow> = vec![
                (0, 8.0, DISCHARGING),
                (3_600, 0.0, woke),
                (3_615, 20.0, woke),
            ];
            let stretches = unread(&rate, &[]);
            assert_eq!(stretches, [(900, 3_600)], "woke in state {woke}");
            let not_read = unrecorded(&stretches, day());
            assert_eq!(
                finish(
                    Kind::Rate,
                    &resample(&rate, Kind::Rate, day(), &stretches),
                    &not_read,
                    day().bucket
                ),
                [Some(8.0), None, None, None, Some(0.0), Some(0.0)],
                "woke in state {woke}"
            );
        }
    }

    /// **An accepted cost (#1720 re-review, LOW-1): a device removal after a
    /// plateau breaks it, although `UPower` was reading.** A steady 1.8 W for
    /// 40 min, then a Bluetooth mouse disconnects: `UPower` re-reads every
    /// power-supply battery as a line-power change (`src/up-daemon.c:1237`,
    /// `:482-505`) and writes the distrusted 0 W a resume writes
    /// (`src/up-device-battery.c:262-265`, `:355-358`), then the real 1.8 W
    /// again. Nothing in the record tells it from a resume, so the 25 min
    /// from a quarter hour after the plateau's row to the removal are drawn
    /// as a gap. This test pins the cost as documented, so a change that
    /// removes it (or widens it) is seen.
    #[test]
    fn a_device_removal_after_a_plateau_breaks_it_an_accepted_cost() {
        let rate: Vec<HistoryRow> = vec![
            (0, 1.8, DISCHARGING),
            (2_400, 0.0, DISCHARGING),
            (2_430, 1.8, DISCHARGING),
        ];
        assert_eq!(unread(&rate, &[]), [(900, 2_400)]);
        assert_eq!(
            unread_seconds(&rate, &[], day()),
            vec![0.0, 900.0, 600.0, 0.0, 0.0, 0.0]
        );
    }

    /// **A uevent read before the resume (#1720 re-review, LOW-2).** On battery
    /// at 8 W, asleep, and the battery's `change` uevent read before logind's
    /// resume signal: the first row after the night is a real 6.9 W, and the
    /// resume's distrusted 0 W comes 3 s later, then 6.8 W. The night is still
    /// a gap in both series, and does not draw 8 W.
    ///
    /// **Falsified** by matching the resume's row only in the read that ends
    /// the silence (the night reads 8 W and the charge slopes across it).
    #[test]
    fn a_uevent_read_before_the_resume_still_breaks() {
        let night = Window {
            end: 4_500,
            bucket: 900,
            buckets: 5,
        };
        let rate: Vec<HistoryRow> = vec![
            (0, 8.0, DISCHARGING),
            (3_600, 6.9, DISCHARGING),
            (3_603, 0.0, DISCHARGING),
            (3_613, 6.8, DISCHARGING),
        ];
        let charge: Vec<HistoryRow> = vec![(0, 90.0, DISCHARGING), (3_600, 60.0, DISCHARGING)];
        assert_eq!(unread(&rate, &charge), [(900, 3_600)]);
        let history = assemble(&[fetched("/bat0", Some(charge), Some(rate))], night);
        let bat0 = &history.batteries[0];
        assert_eq!(bat0.charge, [Some(90.0), None, None, None, Some(60.0)]);
        assert_eq!(bat0.rate[..4], [Some(8.0), None, None, None]);
        assert!(bat0.rate[4].is_some_and(|w| w < 6.9), "{:?}", bat0.rate[4]);
    }

    /// **An accepted cost of `RESUME_LATENESS` (#1720 re-review, LOW-2): a
    /// plug-in up to a minute after a plateau ends breaks the plateau.** A
    /// steady 1.8 W for 40 min ends with the rate moving, the laptop awake;
    /// the charger goes in `after` seconds later, and `UPower` writes the
    /// distrusted 0 W a resume writes, recorded charging. Within the minute it
    /// reads as a resume after the plateau, past it as a plug-in.
    #[test]
    fn a_plug_in_within_a_minute_of_a_plateau_ending_breaks_it_an_accepted_cost() {
        for (after, want) in [
            (5, vec![(900, 2_400)]),
            (30, vec![(900, 2_400)]),
            (60, vec![(900, 2_400)]),
            (61, vec![]),
        ] {
            let rate: Vec<HistoryRow> = vec![
                (0, 1.8, DISCHARGING),
                (2_400, 1.7, DISCHARGING),
                (2_400 + after, 0.0, CHARGING),
                (2_415 + after, 25.0, CHARGING),
            ];
            assert_eq!(unread(&rate, &[]), want, "plugged in {after} s after");
        }
    }

    /// **An estimate's return to 0 W is no resume.** A battery that reports
    /// no rate of its own, with a gauge that reports only a percentage, at a
    /// low draw: `UPower`'s estimate reads 0 W while the percentage holds
    /// (`src/up-device-battery.c:174-178`, `:309-311`), a rate at the step,
    /// and 0 W again at the next read 30 s later (its reference is the newest
    /// read at least 15 s old, `:117-135`). That 0 W is within
    /// `RESUME_LATENESS` of the step, but the silence opened at 0 W, so only
    /// the step's own read can end it in a break, and it does not.
    ///
    /// **Falsified** by granting every silence the minute (the idle hour is a
    /// gap after every percent).
    #[test]
    fn an_estimates_return_to_zero_after_a_step_is_no_resume() {
        let rate: Vec<HistoryRow> = vec![
            (0, 0.0, DISCHARGING),
            (2_400, 120.0, DISCHARGING),
            (2_430, 0.0, DISCHARGING),
            (4_800, 120.0, DISCHARGING),
            (4_830, 0.0, DISCHARGING),
        ];
        let charge: Vec<HistoryRow> = vec![
            (0, 80.0, DISCHARGING),
            (2_400, 79.0, DISCHARGING),
            (4_800, 78.0, DISCHARGING),
        ];
        let stretches = unread(&rate, &charge);
        assert!(stretches.is_empty(), "{stretches:?}");
    }

    /// A silence after a rate row in any other state is a plateau, whatever
    /// its length and whatever ends it: on AC the rate is often constant (0 W
    /// when full), and the discharge is 0 W there asleep or awake. A marker is
    /// a row and opens nothing.
    ///
    /// **Falsified** by opening a stretch after any rate row (a docked laptop's
    /// discharge graph then breaks at an unplug during a suspend).
    #[test]
    fn a_silence_after_any_other_rate_row_is_a_plateau() {
        for state in [CHARGING, FULL, 3, 5, 6, UNKNOWN] {
            let rate: Vec<HistoryRow> = vec![(0, 5.0, state), (3_600, 0.0, DISCHARGING)];
            assert_eq!(
                unread_seconds(&rate, &[], day()),
                vec![0.0; 6],
                "state {state}"
            );
        }
    }

    /// Any row of either series ends a silence, and that read decides it: a
    /// charge row inside the hold means `UPower` was still reading; one after
    /// a silence is no break on its own, but is with the resume's rate row
    /// beside it; and a daemon-start marker in that read is a break, while
    /// one anywhere else is not.
    ///
    /// **Falsified** by reading no marker as a break (the restarts draw as a
    /// line), or any marker anywhere (the last plateau breaks).
    #[test]
    fn the_read_that_ends_a_silence_decides_it() {
        let rate: Vec<HistoryRow> = vec![(0, 8.0, DISCHARGING), (5_000, 7.0, DISCHARGING)];
        let charge_inside: Vec<HistoryRow> = vec![(600, 79.0, DISCHARGING)];
        assert_eq!(
            unread_seconds(&rate, &charge_inside, day()),
            vec![0.0; 6],
            "a charge row 10 min on: read"
        );
        let charge_later: Vec<HistoryRow> = vec![(2_700, 79.0, DISCHARGING)];
        assert_eq!(
            unread_seconds(&rate, &charge_later, day()),
            vec![0.0; 6],
            "a charge row alone after a silence: read"
        );
        let resumed: Vec<HistoryRow> = vec![
            (0, 8.0, DISCHARGING),
            (2_700, 0.0, DISCHARGING),
            (5_000, 7.0, DISCHARGING),
        ];
        assert_eq!(
            unread_seconds(&resumed, &charge_later, day()),
            vec![0.0, 900.0, 900.0, 0.0, 0.0, 0.0],
            "900 .. the resume at 2 700"
        );
        let marker: Vec<HistoryRow> = vec![(0, 8.0, DISCHARGING), (1_800, 0.0, UNKNOWN)];
        assert_eq!(
            unread_seconds(&marker, &[], day()),
            vec![0.0, 900.0, 0.0, 0.0, 0.0, 0.0],
            "900 .. the restart at 1 800"
        );
        let charge_marker: Vec<HistoryRow> = vec![(1_800, 0.0, UNKNOWN)];
        assert_eq!(
            unread_seconds(&[(0, 8.0, DISCHARGING)], &charge_marker, day()),
            vec![0.0, 900.0, 0.0, 0.0, 0.0, 0.0],
            "the marker in the charge series"
        );
        // A marker elsewhere in the record breaks nothing: only one in the
        // read that ends the silence counts. A steady 8 W from 100 s, ended
        // by the rate moving at 5 000 s, with a restart before it and one
        // after it (#1720 re-review, NIT).
        let elsewhere: Vec<HistoryRow> = vec![
            (0, 0.0, UNKNOWN),
            (100, 8.0, DISCHARGING),
            (5_000, 7.0, DISCHARGING),
        ];
        let later_marker: Vec<HistoryRow> = vec![(5_300, 0.0, UNKNOWN)];
        assert_eq!(
            unread_seconds(&elsewhere, &later_marker, day()),
            vec![0.0; 6],
            "a plateau with a restart elsewhere in its record"
        );
    }

    /// **The plateau rule, end to end.** A battery that sits at one value
    /// writes no charge row for hours while `UPower` keeps reading it: its
    /// line is never broken, whether it is docked full (no rate rows either)
    /// or discharging slowly at a rate that does not move. `UPower` writes the
    /// one rate row such a rate gets (`src/up-history.c:804`), not one per
    /// read (#1720 review, MED-1).
    ///
    /// **Falsified** by breaking at a silence no break ends (47 of the 96
    /// buckets are gaps), by breaking the charge at a silence of its own
    /// longer than the hold, or by not filling a stretch with no row (the
    /// plateau's buckets are gaps).
    #[test]
    fn a_charge_plateau_is_never_broken() {
        let now = 1_000_000;
        let w = Window::ending(now);
        let docked = assemble(
            &[fetched(
                "/bat0",
                Some(vec![(now - 30 * 3_600, 100.0, FULL)]),
                Some(vec![]),
            )],
            w,
        );
        assert_eq!(docked.batteries[0].charge, vec![Some(100.0); 96]);
        assert_eq!(docked.batteries[0].rate, vec![Some(0.0); 96]);

        // Discharging slowly: 80 % for twelve hours, then 79 %, at a steady
        // 2.0 W from a day ago: one rate row.
        let slow = assemble(
            &[fetched(
                "/bat0",
                Some(vec![
                    (now - 90_000, 80.0, DISCHARGING),
                    (now - 43_200, 79.0, DISCHARGING),
                ]),
                Some(vec![(now - 86_400, 2.0, DISCHARGING)]),
            )],
            w,
        );
        let charge = &slow.batteries[0].charge;
        assert_eq!(charge.len(), 96);
        assert!(charge.iter().all(Option::is_some), "{charge:?}");
        assert_eq!(slow.batteries[0].rate, vec![Some(2.0); 96]);
    }

    // ── Assembling the batteries ─────────────────────────────────────────────

    fn fetched(
        path: &str,
        charge: Option<Vec<HistoryRow>>,
        rate: Option<Vec<HistoryRow>>,
    ) -> Fetched {
        Fetched {
            path: path.to_owned(),
            charge,
            rate,
            live_charge: None,
            native_path: None,
        }
    }

    /// `fetched` with the battery's live `Percentage`.
    fn fetched_live(
        path: &str,
        charge: Option<Vec<HistoryRow>>,
        rate: Option<Vec<HistoryRow>>,
        live: f64,
    ) -> Fetched {
        Fetched {
            live_charge: Some(live),
            ..fetched(path, charge, rate)
        }
    }

    /// A battery that has not moved a percent in more than the 7 days `UPower`
    /// answers from has no charge row to seed from, but its live `Percentage`
    /// is known: a flat line across the whole day, and the caption does not
    /// claim a short history.
    ///
    /// **Falsified** by deleting the live fallback (the graph is hidden).
    #[test]
    fn a_week_old_plateau_draws_flat_at_the_live_percentage() {
        let w = Window::ending(1_000_000);
        for charge in [
            vec![],
            // Nothing but a daemon-start marker.
            vec![(900_000, 0.0, UNKNOWN)],
        ] {
            let history = assemble(
                &[fetched_live("/bat0", Some(charge), Some(vec![]), 83.0)],
                w,
            );
            assert_eq!(
                history.span,
                super::HISTORY_WINDOW,
                "caption must read 24 h"
            );
            assert_eq!(history.batteries[0].charge, vec![Some(83.0); 96]);
            assert_eq!(history.batteries[0].rate, vec![Some(0.0); 96]);
        }
        // A refused charge reply is not a reply with no row.
        let refused = assemble(&[fetched_live("/bat0", None, None, 83.0)], w);
        assert_eq!(refused, BatteryHistory::default());
    }

    /// A seed row, however old, still beats the live value, and so do readings
    /// inside the window with nothing older (a short history, whose graph
    /// starts at its first row and says so).
    ///
    /// **Falsified** by letting the live value override the seed row (the
    /// first bucket reads 83).
    #[test]
    fn the_live_percentage_never_replaces_a_row() {
        let now = 1_000_000;
        let w = Window::ending(now);
        let seeded = assemble(
            &[fetched_live(
                "/bat0",
                Some(vec![(now - 30 * 3_600, 100.0, FULL)]),
                None,
                83.0,
            )],
            w,
        );
        assert_eq!(seeded.span, super::HISTORY_WINDOW);
        assert_eq!(seeded.batteries[0].charge, vec![Some(100.0); 96]);

        let fresh = assemble(
            &[fetched_live(
                "/bat0",
                Some(vec![(now - 3_600, 60.0, DISCHARGING)]),
                None,
                83.0,
            )],
            w,
        );
        assert_eq!(fresh.span, Duration::from_hours(1), "a short history");
        assert_eq!(fresh.batteries[0].charge, vec![Some(60.0); 4]);
    }

    /// Every series starts at the first bucket any battery covers, so two
    /// batteries share one time axis, and the span says how far back that is.
    /// **Each battery's lines start where its own record does** (#1667): the
    /// battery whose first row is later opens with gaps in both series, rather
    /// than having its first reading held back to the other's start, which
    /// would draw a flat stretch nothing recorded.
    ///
    /// **Falsified** by holding the charge's first reading back (`/bat1`'s
    /// charge reads 90 from the start), or by dropping the own-start mask
    /// (`/bat1`'s rate reads 0 W from the start).
    #[test]
    fn batteries_share_one_axis_each_from_its_own_start() {
        let bat0 = fetched(
            "/bat0",
            Some(vec![(1_200, 50.0, DISCHARGING)]),
            Some(vec![(1_200, 4.0, DISCHARGING)]),
        );
        let bat1 = fetched(
            "/bat1",
            Some(vec![(1_400, 90.0, FULL)]),
            Some(vec![(1_400, 0.0, FULL)]),
        );
        let history = assemble(&[bat0, bat1], window());
        assert_eq!(history.span, Duration::from_secs(400));
        assert_eq!(
            history.batteries,
            vec![
                BatteryTrace {
                    path: "/bat0".to_owned(),
                    native_path: None,
                    charge: vec![Some(50.0); 4],
                    rate: vec![Some(4.0); 4],
                    rate_now: Some(4.0),
                },
                BatteryTrace {
                    path: "/bat1".to_owned(),
                    native_path: None,
                    charge: vec![None, None, Some(90.0), Some(90.0)],
                    rate: vec![None, None, Some(0.0), Some(0.0)],
                    rate_now: Some(0.0),
                },
            ]
        );
    }

    /// A battery that answered but whose record covers nothing (an empty rate
    /// reply, its charge refused) has no start of its own, so it draws no
    /// line: not a 0 W line borrowed from another battery's axis.
    #[test]
    fn a_battery_with_no_record_draws_nothing_beside_another() {
        let bat0 = fetched("/bat0", Some(vec![(1_000, 50.0, DISCHARGING)]), None);
        let empty = fetched("/bat1", None, Some(vec![]));
        let history = assemble(&[bat0, empty], window());
        let paths: Vec<&str> = history.batteries.iter().map(|b| b.path.as_str()).collect();
        assert_eq!(paths, ["/bat0"]);
    }

    /// Two batteries asleep together: each one's gap is its own, read from its
    /// own rows. `/bat0`'s rate went silent while discharging, `/bat1` was on a
    /// plateau of its own (full), so only `/bat0` breaks.
    #[test]
    fn each_battery_breaks_where_its_own_record_does() {
        let night = Window {
            end: 4_500,
            bucket: 900,
            buckets: 5,
        };
        let bat0 = fetched(
            "/bat0",
            Some(vec![(0, 90.0, DISCHARGING), (3_600, 60.0, DISCHARGING)]),
            Some(vec![
                (0, 8.0, DISCHARGING),
                (3_600, 0.0, DISCHARGING),
                (3_630, 6.0, DISCHARGING),
            ]),
        );
        let bat1 = fetched(
            "/bat1",
            Some(vec![(0, 100.0, FULL)]),
            Some(vec![(0, 0.0, FULL)]),
        );
        let history = assemble(&[bat0, bat1], night);
        assert_eq!(
            history.batteries[0].charge,
            vec![Some(90.0), None, None, None, Some(60.0)]
        );
        assert_eq!(
            history.batteries[0].rate,
            vec![Some(8.0), None, None, None, Some(5.8)]
        );
        assert!(history.batteries[1].charge.iter().all(Option::is_some));
        assert!(history.batteries[1].rate.iter().all(Option::is_some));
    }

    /// A series `GetHistory` refused is empty and the other still draws; a
    /// battery with nothing to draw is left out; no history at all, or one
    /// bucket of it, is the empty history.
    #[test]
    fn missing_series_and_batteries_are_left_out() {
        let one = fetched("/bat0", Some(vec![(1_000, 50.0, DISCHARGING)]), None);
        let history = assemble(&[one, fetched("/bat1", None, None)], window());
        assert_eq!(history.batteries.len(), 1);
        assert_eq!(history.batteries[0].charge, vec![Some(50.0); 6]);
        assert!(history.batteries[0].rate.is_empty());
        assert_eq!(history.span, Duration::from_mins(10));

        assert_eq!(assemble(&[], window()), BatteryHistory::default());
        let only_markers = fetched("/bat0", Some(vec![(1_000, 0.0, UNKNOWN)]), Some(vec![]));
        assert_eq!(
            assemble(&[only_markers], window()),
            BatteryHistory::default()
        );
        let last_bucket = fetched("/bat0", Some(vec![(1_550, 50.0, DISCHARGING)]), None);
        assert_eq!(
            assemble(&[last_bucket], window()),
            BatteryHistory::default(),
            "one bucket is not a line"
        );
    }

    /// The production axis: 96 buckets of 15 minutes, a day, ending now.
    #[test]
    fn the_production_window_is_a_day_of_quarter_hours() {
        let w = Window::ending(100_000);
        assert_eq!((w.bucket, w.buckets), (900, 96));
        assert_eq!(w.end - w.bucket_start(0), 86_400);
    }

    /// `GetHistory` keeps rows newer than 95 % of the timespan
    /// (`src/up-history.c:224`). What is left must still reach, for the rate,
    /// one hold behind the window, or the reading standing at its left edge is
    /// not in the reply; and for the charge, the seven days `UPower` keeps
    /// (`UP_HISTORY_DEFAULT_MAX_DATA_AGE`, `src/up-history.c:39`).
    #[test]
    fn the_fetch_timespans_survive_upowers_cut() {
        for (timespan, needed) in [
            (RATE_TIMESPAN, 86_400 + MAX_HOLD),
            (CHARGE_TIMESPAN, 604_800),
        ] {
            let kept = f64::from(timespan) * 0.95;
            assert!(kept >= f64::from(needed), "{timespan}: {kept}");
            assert!(
                kept < f64::from(needed) + 1.0,
                "no more than it needs: {kept}"
            );
        }
        assert_eq!(Kind::Rate.request(), (91_895, 4_294_967_295));
        assert_eq!(Kind::Charge.request(), (636_632, 4_294_967_295));
    }

    // ── What `GetHistory` answers (#1720 re-review, HIGH-1, MED-1) ─────────

    /// `up_history_copy_array_timespan` (upower 1.91.5,
    /// `src/up-history.c:200-232`), line for line: `timespan *= 0.95f` in
    /// single precision, then the log walked from its newest row down to index
    /// 1 (index 0 is never copied), keeping the rows younger than that, so the
    /// copy is newest first. Times are compared in 64-bit signed arithmetic, as
    /// the C's `gint64` does.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn copy_timespan(log: &[HistoryRow], timespan: u32, now: u32) -> Vec<HistoryRow> {
        if timespan == 0 {
            return log.to_vec();
        }
        let timespan = (timespan as f32 * 0.95_f32) as u32;
        (1..log.len())
            .rev()
            .map(|i| log[i])
            .filter(|&(time, _, _)| i64::from(now) - i64::from(time) < i64::from(timespan))
            .collect()
    }

    /// `up_history_array_limit_resolution` (`src/up-history.c:114-195`), line
    /// for line, over what [`copy_timespan`] hands it (newest first): `0`
    /// answers nothing, a copy shorter than `max_num` is answered as it is
    /// (`:139`), and a longer one is averaged, time and value, into a new
    /// point whenever a row is older than the next of `max_num` equal time
    /// slices or its state differs from the point's. `state` starts unknown
    /// and is set only when a point is emitted (`:123`, `:173`). The `guint64`
    /// arithmetic wraps as the C's does.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn limit_resolution(array: &[HistoryRow], max_num: u32) -> Vec<HistoryRow> {
        if max_num == 0 || array.is_empty() {
            return Vec::new();
        }
        let length = u32::try_from(array.len()).expect("a guint holds the length");
        if length < max_num {
            return array.to_vec();
        }
        let last = u64::from(array[array.len() - 1].0);
        let first = u64::from(array[0].0);
        let mut new = Vec::new();
        let (mut state, mut time_s, mut value, mut count, mut step) =
            (UNKNOWN, 0_u64, 0.0_f64, 0_u64, 1_u64);
        for &(time, item_value, item_state) in array {
            let preset = first
                .wrapping_sub(first.wrapping_sub(last).wrapping_mul(step) / u64::from(max_num));
            if count > 0 && (u64::from(time) < preset || item_state != state) {
                new.push(((time_s / count) as u32, value / count as f64, state));
                step += 1;
                time_s = u64::from(time);
                value = item_value;
                state = item_state;
                count = 1;
            } else {
                count += 1;
                time_s += u64::from(time);
                value += item_value;
            }
        }
        // "only add if nonzero" (`:182-189`).
        if let Some(time) = time_s.checked_div(count) {
            new.push((time as u32, value / count as f64, state));
        }
        new
    }

    /// What `UPower` answers `GetHistory(type, timespan, resolution)` with at
    /// `now`, from its in-memory log `log` of that series (oldest first, as it
    /// appends): `up_history_get_data` (`src/up-history.c:238-274`), the
    /// timespan cut and then the resolution limit. A log `UPower` holds no row
    /// of is a refusal, which this does not model: `log` is never empty here.
    fn upower_reply(
        log: &[HistoryRow],
        now: u32,
        (timespan, resolution): (u32, u32),
    ) -> Vec<HistoryRow> {
        assert!(!log.is_empty(), "an empty log is a refusal");
        limit_resolution(&copy_timespan(log, timespan, now), resolution)
    }

    /// The transcription, worked by hand. Raw, the reply is the log newest
    /// first, without its oldest row (index 0) and without rows older than
    /// 95 % of the timespan. Averaged, two rows become one at their mean time
    /// and value, and the newest row comes out on its own, in the unknown
    /// state: what this module reads as a daemon-start marker.
    #[test]
    fn the_transcribed_reply_is_upowers() {
        let log: Vec<HistoryRow> = vec![
            (0, 1.0, DISCHARGING),
            (100, 1.0, DISCHARGING),
            (200, 2.0, DISCHARGING),
            (300, 3.0, DISCHARGING),
        ];
        assert_eq!(
            upower_reply(&log, 300, (10_000, 4)),
            [
                (300, 3.0, DISCHARGING),
                (200, 2.0, DISCHARGING),
                (100, 1.0, DISCHARGING)
            ]
        );
        assert_eq!(
            upower_reply(&log, 300, (200, u32::MAX)),
            [(300, 3.0, DISCHARGING), (200, 2.0, DISCHARGING)],
            "95 % of 200 s keeps the rows after 110"
        );
        // Three rows at a resolution of two: slices of 100 s from the newest.
        // The newest is emitted when the next row's state differs from the
        // loop's unknown; the other two share a slice.
        assert_eq!(
            upower_reply(&log, 300, (10_000, 2)),
            [(300, 3.0, UNKNOWN), (150, 1.5, DISCHARGING)]
        );
        assert!(upower_reply(&log, 300, (10_000, 0)).is_empty());
    }

    /// A day as `UPower` logs it, one row per change (`src/up-history.c:773`,
    /// `:804`): on battery with a rate moving every 30 s for 12 h up to the
    /// suspend at `suspend`; asleep 8 h; the resume writes its distrusted 0 W
    /// row, then the rate moves every 30 s from 10 s later up to `now`. The
    /// charge falls a percent every 20 min while awake: 100 % to 64 % by the
    /// suspend, 58 % at the resume. Both logs oldest first, as `UPower` keeps
    /// them.
    fn a_logged_day(suspend: u32, now: u32) -> (Vec<HistoryRow>, Vec<HistoryRow>) {
        let resume = suspend + 28_800;
        let mut rate: Vec<HistoryRow> = (0..=1_440_u32)
            .map(|i| {
                (
                    suspend - 43_200 + i * 30,
                    8.0 + f64::from(i % 5) * 0.1,
                    DISCHARGING,
                )
            })
            .collect();
        rate.push((resume, 0.0, DISCHARGING));
        rate.extend(
            (0..)
                .map(|i: u32| {
                    (
                        resume + 10 + i * 30,
                        6.0 + f64::from(i % 7) * 0.1,
                        DISCHARGING,
                    )
                })
                .take_while(|row| row.0 <= now),
        );
        let mut charge: Vec<HistoryRow> = (0..37_u32)
            .map(|k| {
                (
                    suspend - 43_200 + k * 1_200,
                    100.0 - f64::from(k),
                    DISCHARGING,
                )
            })
            .collect();
        charge.extend(
            (0..30_u32)
                .map(|k| (resume + k * 1_200, 58.0 - f64::from(k), DISCHARGING))
                .take_while(|row| row.0 <= now),
        );
        (rate, charge)
    }

    /// **Both series are asked for raw (#1720 re-review, HIGH-1).** The day
    /// above, read the way the open drawer reads it: once a minute for an
    /// hour, from 4 h after the resume, each read what `UPower` answers the
    /// request [`Kind::request`] makes. The rate reply then holds some 2 000
    /// rows. Asked raw, the night is a gap in every read.
    ///
    /// Asked at a resolution of 1 000 (this module's value until the
    /// re-review), `UPower` averages the reply, the resume's 0 W row with the
    /// reading 10 s after it, and the night reads as a plateau at the 8 W from
    /// before the suspend in most reads: the control below.
    ///
    /// **Falsified** by asking the rate at 1 000 again.
    #[test]
    fn an_averaged_reply_would_hide_the_resume_so_it_is_asked_raw() {
        let suspend = 1_000_000;
        let resume = suspend + 28_800;
        // The bucket of `Window::ending(now)` holding time `t`, before `now`.
        let bucket_of =
            |now: u32, t: u32| 95 - usize::try_from((now - t - 1) / 900).expect("a small index");
        let mut averaged_drew_the_night = 0;
        for k in 0..60_u32 {
            let now = resume + 14_400 + k * 60;
            let (rate_log, charge_log) = a_logged_day(suspend, now);
            let charge = upower_reply(&charge_log, now, Kind::Charge.request());
            let read = |rate: Vec<HistoryRow>| {
                assemble(
                    &[fetched("/bat0", Some(charge.clone()), Some(rate))],
                    Window::ending(now),
                )
            };
            let rate = upower_reply(&rate_log, now, Kind::Rate.request());
            assert!(
                rate.len() > 1_000,
                "{} rows: past the old resolution",
                rate.len()
            );
            // The buckets wholly inside the stretch: from a quarter hour
            // after the last row before the suspend to the resume.
            let night = bucket_of(now, suspend + 1_800)..=bucket_of(now, resume - 900);
            let history = read(rate);
            let bat0 = &history.batteries[0];
            assert!(
                bat0.rate[night.clone()].iter().all(Option::is_none),
                "read {k}: the night is no gap in the rate: {:?}",
                &bat0.rate[night.clone()]
            );
            assert!(
                bat0.charge[night.clone()].iter().all(Option::is_none),
                "read {k}: the night is no gap in the charge"
            );

            let averaged = read(upower_reply(
                &rate_log,
                now,
                (Kind::Rate.request().0, 1_000),
            ));
            // The pre-suspend rate moves between 8.0 and 8.4 W.
            if averaged.batteries[0].rate[night]
                .iter()
                .all(|r| r.is_some_and(|watts| watts >= 7.9))
            {
                averaged_drew_the_night += 1;
            }
        }
        assert!(
            averaged_drew_the_night > 30,
            "the control: averaged, the night drew the pre-suspend rate in \
             {averaged_drew_the_night} of 60 reads"
        );
    }

    /// **Averaging would also stamp the newest row a marker (#1720
    /// re-review, MED-1).** [`a_silence_up_to_now_is_read`]'s day of rows,
    /// as `UPower` answers the request this module makes: the discharge reads
    /// the steady 1.2 W up to now, and so does the value beside it.
    ///
    /// **Falsified** by asking the rate at 1 000 (the newest row is read as a
    /// marker: the value column reads another rate, and the last buckets 0 W).
    #[test]
    fn the_newest_row_of_the_reply_is_a_reading() {
        let now = 1_000_000;
        let mut rate_log: Vec<HistoryRow> = (0..2_780_u32)
            .map(|i| {
                (
                    now - 86_400 + i * 30,
                    4.0 + f64::from(i % 7) * 0.1,
                    DISCHARGING,
                )
            })
            .filter(|row| row.0 < now - 3_000)
            .collect();
        rate_log.push((now - 3_000, 1.2, DISCHARGING));
        let charge_log: Vec<HistoryRow> = (0..37_u32)
            .map(|k| (now - 86_400 + k * 2_300, 100.0 - f64::from(k), DISCHARGING))
            .collect();
        let rate = upower_reply(&rate_log, now, Kind::Rate.request());
        assert_eq!(rate.first(), Some(&(now - 3_000, 1.2, DISCHARGING)));
        let history = assemble(
            &[fetched(
                "/bat0",
                Some(upower_reply(&charge_log, now, Kind::Charge.request())),
                Some(rate),
            )],
            Window::ending(now),
        );
        let bat0 = &history.batteries[0];
        assert_eq!(bat0.rate_now, Some(1.2));
        assert_eq!(bat0.rate[93..], [Some(1.2); 3], "{:?}", &bat0.rate[90..]);
        assert!(bat0.rate.iter().all(Option::is_some), "{:?}", bat0.rate);
    }

    /// Slow while `UPower` answers, quick right after a pass it did not finish.
    #[test]
    fn the_cadence_retries_soon_after_a_failed_pass() {
        assert_eq!(cadence(false), HISTORY_POLL);
        assert_eq!(cadence(true), HISTORY_RETRY);
        assert!(HISTORY_RETRY < HISTORY_POLL);
    }

    /// The errors that fail a pass are the ones where `UPower` did not answer:
    /// no owner on its name, a daemon that left without replying, a lost
    /// connection, the call's own deadline. An error `UPower` answered costs
    /// only that series.
    ///
    /// **Falsified** by reading every error as no answer (a device without
    /// history then fails every pass), or none (a restart between two calls
    /// publishes half a pass).
    #[test]
    fn only_a_upower_that_did_not_answer_fails_the_pass() {
        let named = |name: &str| BusError::Permanent {
            reason: "x".to_owned(),
            dbus_name: Some(name.to_owned()),
        };
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NoReply",
        ] {
            assert!(upower_did_not_answer(&named(name)), "{name}");
        }
        assert!(upower_did_not_answer(&BusError::Timeout {
            reason: "call timeout".to_owned()
        }));
        assert!(upower_did_not_answer(&BusError::Transient {
            source: zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::other("gone"))),
        }));
        for name in [
            "org.freedesktop.UPower.GeneralError",
            "org.freedesktop.DBus.Error.Failed",
            "org.freedesktop.DBus.Error.UnknownObject",
        ] {
            assert!(!upower_did_not_answer(&named(name)), "{name}");
        }
    }

    // ── Review #1666: a battery that sat at one value ──────────────────────

    /// A battery that sits full on AC writes no row while it stays full: a row
    /// is written only when the value changes (`src/up-history.c:773`, `:804`)
    /// and Linux reads the integer sysfs `capacity`
    /// (`src/linux/up-device-supply-battery.c:530`). Charged to 100 % 30 h
    /// ago and unplugged an hour ago, the day is known: 100 % until the unplug.
    /// The 100 % row carries `CHARGING`, not `FULL`: the row is written when
    /// the value reaches 100, and the later flip to fully-charged changes no
    /// value, so it writes no charge row.
    ///
    /// **Falsified** by dropping the charge's seed (the span is the last hour).
    #[test]
    fn a_battery_that_sat_full_draws_the_whole_day() {
        let now = 1_000_000;
        let w = Window::ending(now);
        let charge: Vec<HistoryRow> = vec![
            (now - 30 * 3_600, 100.0, CHARGING),
            (now - 3_600, 99.0, DISCHARGING),
            (now - 1_800, 98.0, DISCHARGING),
        ];
        let history = assemble(&[fetched("/bat0", Some(charge), Some(vec![]))], w);
        assert_eq!(
            history.span,
            Duration::from_hours(24),
            "UPower knows the whole day; the graph says {:?}",
            history.span
        );
        assert_eq!(history.batteries[0].charge.first(), Some(&Some(100.0)));
    }

    /// The same battery, still plugged in: one row, 30 h old. The graph must
    /// not vanish while the charge is known to be 100 %, and the discharge
    /// reads 0 W all day.
    #[test]
    fn a_battery_full_for_more_than_a_day_still_draws() {
        let now = 1_000_000;
        let w = Window::ending(now);
        let history = assemble(
            &[fetched(
                "/bat0",
                Some(vec![(now - 30 * 3_600, 100.0, FULL)]),
                Some(vec![(now - 30 * 3_600, 0.0, FULL)]),
            )],
            w,
        );
        assert!(!history.batteries.is_empty(), "the graphs are hidden");
        assert_eq!(history.batteries[0].charge, vec![Some(100.0); 96]);
        assert_eq!(history.batteries[0].rate, vec![Some(0.0); 96]);
        assert_eq!(history.batteries[0].rate_now, Some(0.0));
    }

    /// Only the charge is seeded, and only by the newest reading at or before
    /// the start: an older one or a marker leaves the start alone, and a row
    /// inside the first bucket ends the seed there. The rate needs no seed.
    #[test]
    fn the_seed_is_the_newest_charge_reading_before_the_start() {
        // `window()` starts at 1 000, so a reading at 50 is past its hold
        // (50 + 900 = 950) before the window opens.
        let rows: Vec<HistoryRow> = vec![(10, 10.0, DISCHARGING), (50, 40.0, DISCHARGING)];
        let laid = resample(&rows, Kind::Charge, window(), &[]);
        assert_eq!(seconds(&laid), vec![100.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(means(&laid)[0], Some(40.0), "the newest reading seeds");
        // The rate needs no seed: it stands until its next row anyway, unless
        // that row ends a stretch `UPower` was not reading.
        let mut rate = rows.clone();
        rate.push((1_300, 30.0, DISCHARGING));
        assert_eq!(
            seconds(&resample(&rate, Kind::Rate, window(), &unread(&rate, &[]))),
            vec![100.0; 6],
            "a plateau"
        );
        let mut resumed = rows.clone();
        resumed.push((1_300, 0.0, DISCHARGING));
        assert_eq!(
            seconds(&resample(
                &resumed,
                Kind::Rate,
                window(),
                &unread(&resumed, &[])
            )),
            vec![0.0, 0.0, 0.0, 100.0, 100.0, 100.0],
            "a suspend from 950 to 1 300"
        );

        let marker_last: Vec<HistoryRow> = vec![(50, 40.0, DISCHARGING), (60, 0.0, UNKNOWN)];
        let laid = resample(&marker_last, Kind::Charge, window(), &[]);
        assert_eq!(
            seconds(&laid).first(),
            Some(&0.0),
            "a marker after the reading ends it, as it does inside the window"
        );

        let next_inside: Vec<HistoryRow> =
            vec![(50, 40.0, DISCHARGING), (1_030, 39.0, DISCHARGING)];
        let laid = resample(&next_inside, Kind::Charge, window(), &[]);
        assert_eq!(seconds(&laid).first(), Some(&100.0));
        assert_eq!(means(&laid)[0], Some((30.0 * 40.0 + 70.0 * 39.0) / 100.0));
    }

    // ── Review #1666: the model from its other side ──────────────────────────

    /// A rate recorded in any state but discharging is no discharge, not only
    /// a charging one: a full battery whose firmware reports a non-zero
    /// `power_now` on AC reads 0 W.
    #[test]
    fn only_discharging_counts_as_discharge() {
        for state in [1, 3, 4, 5, 6] {
            assert_eq!(Kind::Rate.reading(12.0, state), Some(0.0), "state {state}");
        }
    }

    /// A battery whose charge history `UPower` refused still draws its
    /// discharge: the trim reads every series, not only the charge.
    #[test]
    fn a_battery_with_only_rate_history_still_draws_its_discharge() {
        let only_rate = fetched("/bat0", None, Some(vec![(1_000, 8.0, DISCHARGING)]));
        let history = assemble(&[only_rate], window());
        assert_eq!(history.batteries.len(), 1, "{history:?}");
        assert_eq!(history.batteries[0].rate, vec![Some(8.0); 6]);
        assert!(history.batteries[0].charge.is_empty());
    }

    /// The draw now is the newest rate row, read as discharge, not the last
    /// bucket's 15-minute mean: two minutes after an unplug at 8 W the bucket
    /// reads 8 × 120 / 900 W, and `rate_now` reads 8 W.
    ///
    /// **Falsified** by taking the oldest row, or the row's raw value whatever
    /// its state.
    #[test]
    fn the_draw_now_is_the_newest_rate_row() {
        let now = 1_000_000;
        let rate: Vec<HistoryRow> = vec![
            (now - 120, 8.0, DISCHARGING),
            (now - 3_000, 25.0, CHARGING),
            (now - 2_000, 0.0, UNKNOWN),
        ];
        let history = assemble(&[fetched("/bat0", None, Some(rate))], Window::ending(now));
        let bat0 = &history.batteries[0];
        assert_eq!(bat0.rate_now, Some(8.0));
        assert!(
            bat0.rate.last().is_some_and(|r| r.is_some_and(|r| r < 2.0)),
            "{:?}",
            bat0.rate.last()
        );

        // Rows 1 000 s back, so they cover two buckets and there is a line.
        let charging = fetched("/bat0", None, Some(vec![(now - 1_000, 25.0, CHARGING)]));
        let history = assemble(&[charging], Window::ending(now));
        assert_eq!(
            history.batteries[0].rate_now,
            Some(0.0),
            "charging is no draw"
        );

        let refused = fetched("/bat0", Some(vec![(now - 1_000, 50.0, CHARGING)]), None);
        let history = assemble(&[refused], Window::ending(now));
        assert_eq!(history.batteries[0].rate_now, None);
    }

    /// A clock within a day of the epoch (a board with no RTC before NTP) must
    /// not underflow the bucket arithmetic: the window would start before 1970,
    /// so nothing is drawn.
    ///
    /// **Falsified** by dropping the early return: `attempt to subtract with
    /// overflow`.
    #[test]
    fn a_clock_near_the_epoch_does_not_underflow() {
        let w = Window::ending(1_000);
        let laid = resample(&[(950, 50.0, DISCHARGING)], Kind::Charge, w, &[]);
        assert!(laid.iter().all(|c| c.seconds <= 900.0), "{laid:?}");
        assert_eq!(laid.len(), 96);
    }

    // ── Which devices ────────────────────────────────────────────────────────

    fn props(kind: u32, power_supply: bool, has_history: bool) -> HashMap<String, OwnedVariant> {
        HashMap::from([
            ("Type".to_owned(), OwnedVariant::from(kind)),
            ("PowerSupply".to_owned(), OwnedVariant::from(power_supply)),
            ("HasHistory".to_owned(), OwnedVariant::from(has_history)),
        ])
    }

    const BAT0: &str = "/org/freedesktop/UPower/devices/battery_BAT0";

    /// The laptop's own battery is drawn.
    #[test]
    fn a_power_supply_battery_with_history_is_drawn() {
        assert!(is_history_battery(BAT0, &props(2, true, true)));
    }

    /// The display device is never asked, whatever it claims.
    ///
    /// **Falsified** by dropping the path check.
    #[test]
    fn the_display_device_is_never_drawn() {
        assert!(!is_history_battery(
            "/org/freedesktop/UPower/devices/DisplayDevice",
            &props(2, true, true)
        ));
    }

    /// A device without history (the display device as `UPower` creates it, a
    /// removed battery) is not drawn.
    ///
    /// **Falsified** by dropping the `HasHistory` check.
    #[test]
    fn a_device_without_history_is_not_drawn() {
        assert!(!is_history_battery(BAT0, &props(2, true, false)));
    }

    /// A mouse's battery (no power supply), the AC adapter (line power, kind
    /// 1), a UPS (kind 3), and a device whose properties are missing are not
    /// drawn.
    #[test]
    fn other_devices_are_not_drawn() {
        let mouse = "/org/freedesktop/UPower/devices/mouse_hidpp_battery_0";
        assert!(!is_history_battery(mouse, &props(2, false, true)));
        assert!(!is_history_battery(
            "/org/freedesktop/UPower/devices/line_power_AC",
            &props(1, true, false)
        ));
        assert!(!is_history_battery(
            "/org/freedesktop/UPower/devices/ups_hiddev0",
            &props(3, true, true)
        ));
        assert!(!is_history_battery(BAT0, &HashMap::new()));
    }
}

#[cfg(all(test, feature = "system-tests"))]
mod real_bus;

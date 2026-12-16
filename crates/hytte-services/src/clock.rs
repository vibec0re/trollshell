//! Wall-clock service. Ticks a `Mutable<jiff::ZonedDateTime>`, in the system
//! zone, once per second on the GTK main loop.
//!
//! ## A zone change reaches the clock within a minute (#1695)
//!
//! jiff caches [`TimeZone::system`](jiff::tz::TimeZone::system) process-wide
//! for five minutes, where chrono's `Local` (this service's clock until #1695)
//! rechecked about once a second. So the tick drops that cache itself: once
//! when the service starts, then at most once a minute (`ZONE_REFRESH`). A
//! zone change (`timedatectl set-timezone`, a rebuild that points
//! `/etc/localtime` somewhere else) therefore reaches the clock within 61 s:
//! the minute, plus the one tick that reads it. The cache is process-wide, so
//! every other `TimeZone::system()` reader in the shell refreshes with it.
//!
//! Once a minute rather than on systemd-timedated's `Timezone` property: that
//! signal only covers changes made **through** timedated, and a NixOS rebuild
//! with a new `time.timeZone` rewrites `/etc/localtime` without it. It would
//! also make this service a system-bus client, where today it needs nothing
//! but a `glib` timer. A minute is the bar clock's own resolution (`HH:MM`), and
//! the cost is one re-read of `/etc/localtime` a minute.

use futures_signals::signal::{Mutable, Signal};
use gtk::glib;
use hytte_reactive::{Service, registry};
use jiff::ZonedDateTime;
use std::time::{Duration, Instant};

/// How often the clock reads the time.
const TICK: Duration = Duration::from_secs(1);

/// How often the tick drops jiff's cached system zone: the longest a zone
/// change waits before the clock reads it, give or take one [`TICK`].
const ZONE_REFRESH: Duration = Duration::from_secs(60);

pub struct ClockService;

#[derive(Clone)]
#[doc(hidden)]
pub struct ClockHandles {
    pub(crate) now: Mutable<ZonedDateTime>,
}

impl Service for ClockService {
    type Handles = ClockHandles;

    fn start(self, _rt: &tokio::runtime::Handle) -> Self::Handles {
        install(Ticker::start(Instant::now()))
    }
}

/// Seed the clock from `ticker` and hand the ticker to the glib timer that
/// keeps it going. Split from `start` so a test can build a ticker with a short
/// refresh period and watch the timer itself, not a free-standing ticker.
fn install(mut ticker: Ticker) -> ClockHandles {
    let handles = ClockHandles {
        now: Mutable::new(ticker.tick(Instant::now())),
    };
    let writer = handles.now.clone();
    glib::timeout_add_local(TICK, move || {
        writer.set(ticker.tick(Instant::now()));
        glib::ControlFlow::Continue
    });
    handles
}

/// The tick's one piece of state: when it last dropped jiff's cached system
/// zone. The monotonic `now` is passed in, rather than read here, so a test
/// can step a minute without waiting one.
struct Ticker {
    zone_reset_at: Instant,
    /// How old that reset may get; `ZONE_REFRESH` outside tests.
    refresh: Duration,
}

impl Ticker {
    /// A ticker whose first read sees the zone as it is **now**: a zone
    /// something else in the process cached before the service started could
    /// otherwise be served for up to five more minutes.
    fn start(now: Instant) -> Self {
        jiff::tz::reset_system_time_zone_cache();
        Self {
            zone_reset_at: now,
            refresh: ZONE_REFRESH,
        }
    }

    /// The time, in the system zone, re-reading that zone first if the last
    /// re-read is [`ZONE_REFRESH`] old.
    fn tick(&mut self, now: Instant) -> ZonedDateTime {
        if now.saturating_duration_since(self.zone_reset_at) >= self.refresh {
            jiff::tz::reset_system_time_zone_cache();
            self.zone_reset_at = now;
        }
        ZonedDateTime::now()
    }
}

#[must_use]
pub fn service() -> ClockService {
    ClockService
}

/// The current time in the system zone, once a second. See the module doc
/// for how soon a zone change shows up.
pub fn now() -> impl Signal<Item = ZonedDateTime> {
    registry::with(|r| {
        r.get::<ClockHandles>()
            .expect("clock::service() not registered")
            .now
            .signal_cloned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Set in the re-exec'd child to the path its `TZ` names.
    const ZONE_CHILD: &str = "HYTTE_CLOCK_ZONE_CHILD";

    /// +05:45 (Nepal) and −03:30 (Newfoundland, standard time): two offsets
    /// nothing else in the process could produce by accident.
    const EAST: i32 = 5 * 3600 + 45 * 60;
    const WEST: i32 = -(3 * 3600 + 30 * 60);

    /// A minimal `TZif` v2 file for a fixed offset, the shape jiff-core's own
    /// parser tests build: one local time type, no transitions, and a POSIX
    /// footer that says the same. Hand-built so the test needs no tzdb.
    fn fixed_tzif(utoff: i32, abbr: &str, posix: &str) -> Vec<u8> {
        let chars = format!("{abbr}\0");
        let charcnt = u32::try_from(chars.len()).expect("a short abbreviation");
        let mut out = Vec::new();
        // The v1 block, then the v2 one: identical when there are no
        // transitions to widen to 64 bits.
        for _ in 0..2 {
            out.extend_from_slice(b"TZif2");
            out.extend_from_slice(&[0; 15]);
            // ttisutcnt, ttisstdcnt, leapcnt, timecnt, typecnt, charcnt
            for count in [0, 0, 0, 0, 1, charcnt] {
                out.extend_from_slice(&u32::to_be_bytes(count));
            }
            out.extend_from_slice(&utoff.to_be_bytes());
            out.extend_from_slice(&[0, 0]); // isdst, designation index
            out.extend_from_slice(chars.as_bytes());
        }
        out.push(b'\n');
        out.extend_from_slice(posix.as_bytes());
        out.push(b'\n');
        out
    }

    fn write_zone(path: &Path, utoff: i32) {
        let bytes = match utoff {
            EAST => fixed_tzif(EAST, "NPT", "NPT-5:45"),
            WEST => fixed_tzif(WEST, "NST", "NST3:30"),
            other => unreachable!("no fixture for {other}"),
        };
        std::fs::write(path, bytes).expect("write the zone file TZ names");
    }

    fn offset(t: &ZonedDateTime) -> i32 {
        t.offset().seconds()
    }

    /// A zone change reaches the clock once the service starts, then within a
    /// minute of the last re-read and not sooner.
    ///
    /// jiff's system-zone cache is process-wide, so this runs in a re-exec'd
    /// child whose `TZ` names a `TZif` file the child rewrites between reads:
    /// the zone changes on disk while `TZ` itself stays put, the way
    /// `/etc/localtime` changes under a running shell. Every step is a real
    /// jiff read; only the monotonic clock is stepped by hand. The 59 s and
    /// 60 s are literals, so a change to `ZONE_REFRESH` fails here too.
    #[test]
    fn a_zone_change_reaches_the_clock_within_a_minute() {
        if let Some(zone) = std::env::var_os(ZONE_CHILD) {
            let zone = Path::new(&zone);
            write_zone(zone, EAST);
            // Something read the system zone before the service started...
            assert_eq!(offset(&ZonedDateTime::now()), EAST);
            write_zone(zone, WEST);
            // ...and jiff keeps serving it: the cache this test is about.
            assert_eq!(offset(&ZonedDateTime::now()), EAST, "jiff did not cache");

            // The service's first value is read after the reset in `start`.
            let handles = glib::MainContext::default()
                .with_thread_default(|| ClockService.start(hytte_reactive::runtime::handle()))
                .expect("acquire the main context");
            assert_eq!(offset(&handles.now.get_cloned()), WEST, "start");

            let t0 = Instant::now();
            let mut ticker = Ticker::start(t0);
            assert_eq!(offset(&ticker.tick(t0)), WEST);
            write_zone(zone, EAST);
            assert_eq!(
                offset(&ticker.tick(t0 + Duration::from_secs(59))),
                WEST,
                "re-read before the minute was up"
            );
            assert_eq!(
                offset(&ticker.tick(t0 + Duration::from_secs(60))),
                EAST,
                "not re-read once the minute was up"
            );
            // The next minute runs from that re-read, not from `start`.
            write_zone(zone, WEST);
            assert_eq!(offset(&ticker.tick(t0 + Duration::from_secs(119))), EAST);
            assert_eq!(offset(&ticker.tick(t0 + Duration::from_secs(120))), WEST);

            // The timer the service installs steps its own ticker: the cache
            // above holds WEST, the file now says EAST, and a ticker built
            // by hand (no reset) is due 500 ms from now.
            write_zone(zone, EAST);
            let refresh = Duration::from_millis(500);
            let ctx = glib::MainContext::default();
            let handles = ctx
                .with_thread_default(|| {
                    install(Ticker {
                        zone_reset_at: Instant::now(),
                        refresh,
                    })
                })
                .expect("acquire the main context");
            assert_eq!(
                offset(&handles.now.get_cloned()),
                WEST,
                "seed re-read early"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            while offset(&handles.now.get_cloned()) != EAST && Instant::now() < deadline {
                ctx.iteration(false);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                offset(&handles.now.get_cloned()),
                EAST,
                "the timer never re-read the zone"
            );
            return;
        }

        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        // jiff reads whatever follows `zoneinfo/` in `TZ` as a tzdb name.
        assert!(!zone.to_string_lossy().contains("zoneinfo/"));
        let exe = std::env::current_exe().expect("this test binary's own path");
        let out = std::process::Command::new(exe)
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .arg("clock::tests::a_zone_change_reaches_the_clock_within_a_minute")
            .env(ZONE_CHILD, &zone)
            .env("TZ", &zone)
            .output()
            .expect("re-exec this test binary");
        assert!(
            out.status.success(),
            "child failed\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // The filter must have matched: a child that ran 0 tests passes too.
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }
}

//! #1685 spike: the calendar and tasks time-zone kernels, chrono/chrono-tz
//! (the code on `main`) against a `jiff` transcription, on the same inputs.
//!
//! Throwaway reference code on `spike/jiff-calendar-tzid`; nothing here is
//! meant for `main`. Run it with the tzdb pinned:
//!
//! ```sh
//! TZDIR=$(nix eval --raw --inputs-from . nixpkgs#tzdata)/share/zoneinfo \
//!   cargo test -p hytte-services jiff_spike -- --nocapture --test-threads=1
//! ```
//!
//! The two kernels every production DST decision goes through:
//!
//! - [`hytte_ecal::wall_clock_to_unix`]: a wall clock in a zone → one instant
//!   by RFC 5545 §3.3.5 (first occurrence in a fold, the offset before the gap
//!   in a gap). Floating `DTSTART`/`DUE` (in `Local`), `TZID` `DUE` (in a
//!   chrono-tz zone), `TZID` `DTSTART` (in a libical zone, `IcalZone`).
//! - [`crate::calendar::local_midnight`]: the first instant of a calendar day.
//!   Date-only `DUE`, all-day events, the scan window, the due picker.
//!
//! Their jiff transcriptions:
//!
//! - [`jiff_wall`]: `TimeZone::to_ambiguous_timestamp(dt).compatible()`.
//!   jiff's `Compatible` is "the offset before" for both a gap and a fold
//!   (`jiff-core-1.1.1/src/tz/offset.rs`, `AmbiguousTimestamp::compatible`),
//!   which is RFC 5545 §3.3.5's rule.
//! - [`jiff_midnight`]: `Date::to_zoned_datetime(tz)`, which is
//!   `TimeZone::start_of_day` (`jiff-1.1.1/src/tz/timezone.rs`): `compatible`
//!   off a gap, and in a gap the transition instant itself.
//! - [`offset_map_wall`]: the rule over a UTC → offset map alone, which is all
//!   `hytte-ecal`'s `IcalZone` has (libical zones cannot become a
//!   `jiff::tz::TimeZone`). The proposed replacement for
//!   `wall_clock_to_unix<Tz: chrono::TimeZone>` + `offset_before_gap`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Mutex;

use chrono::{
    DateTime, Datelike as _, Local, NaiveDate, NaiveDateTime, Offset as _, TimeZone as _,
    Timelike as _, Utc,
};
use icalendar::{CalendarDateTime, DatePerhapsTime};
use jiff::Timestamp;
use jiff::tz::TimeZone as JTz;

use crate::calendar::local_midnight;
use crate::tasks::{bare_tzid, dpt_to_zone};

// ── Conversions ─────────────────────────────────────────────────────────────

fn civil_date(d: NaiveDate) -> Option<jiff::civil::Date> {
    jiff::civil::Date::new(
        i16::try_from(d.year()).ok()?,
        i8::try_from(d.month()).ok()?,
        i8::try_from(d.day()).ok()?,
    )
    .ok()
}

fn civil(n: NaiveDateTime) -> Option<jiff::civil::DateTime> {
    let t = jiff::civil::Time::new(
        i8::try_from(n.hour()).ok()?,
        i8::try_from(n.minute()).ok()?,
        i8::try_from(n.second()).ok()?,
        0,
    )
    .ok()?;
    Some(civil_date(n.date())?.to_datetime(t))
}

/// A wall clock held as "seconds since the epoch, read as if it were UTC".
fn naive_of(wall: i64) -> NaiveDateTime {
    DateTime::<Utc>::from_timestamp(wall, 0)
        .expect("in range")
        .naive_utc()
}

fn wall_of(n: NaiveDateTime) -> i64 {
    n.and_utc().timestamp()
}

fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("a date")
}

fn at(y: i32, m: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
    ymd(y, m, d).and_hms_opt(h, mi, 0).expect("a time")
}

fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
    Utc.with_ymd_and_hms(y, m, d, h, mi, 0)
        .single()
        .expect("utc")
        .timestamp()
}

fn iso(unix: Option<i64>) -> String {
    unix.and_then(|u| DateTime::<Utc>::from_timestamp(u, 0))
        .map_or_else(
            || "None".to_string(),
            |t| t.format("%Y-%m-%dT%H:%MZ").to_string(),
        )
}

// ── The jiff transcriptions ─────────────────────────────────────────────────

/// The harness's own falsification switch: `HYTTE_1685_SPIKE_MUTATE=earlier`
/// or `=later` swaps jiff's disambiguation for a wrong one (and `later` also
/// takes a doubled midnight's later instant), so a sweep that still reports
/// no semantic difference under it has no detection power.
fn mutation() -> Option<&'static str> {
    static M: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::env::var("HYTTE_1685_SPIKE_MUTATE").ok())
        .as_deref()
}

/// `hytte_ecal::wall_clock_to_unix` in jiff: `Compatible` disambiguation.
fn jiff_wall(tz: &JTz, naive: NaiveDateTime) -> Option<i64> {
    let amb = tz.to_ambiguous_timestamp(civil(naive)?);
    match mutation() {
        Some("earlier") => amb.earlier(),
        Some("later") => amb.later(),
        _ => amb.compatible(),
    }
    .ok()
    .map(Timestamp::as_second)
}

/// `calendar::local_midnight` in jiff: `TimeZone::start_of_day`.
fn jiff_midnight(tz: &JTz, d: NaiveDate) -> Option<i64> {
    if mutation() == Some("later") {
        let midnight = civil_date(d)?.to_datetime(jiff::civil::Time::midnight());
        return tz
            .to_ambiguous_timestamp(midnight)
            .later()
            .ok()
            .map(Timestamp::as_second);
    }
    civil_date(d)?
        .to_zoned_datetime(tz.clone())
        .ok()
        .map(|z| z.timestamp().as_second())
}

fn jiff_offset(tz: &JTz, unix: i64) -> Option<i32> {
    Timestamp::from_second(unix)
        .ok()
        .map(|t| tz.to_offset(t).seconds())
}

/// RFC 5545 §3.3.5 over a UTC → offset map alone, the shape `IcalZone` can
/// supply. Candidates are the offsets a day either side (`hytte-ecal`'s
/// `local_offsets`); a fold takes the larger offset (earlier instant), a gap
/// the offset before it, which with at most one transition in the 48 h window
/// is the one a day earlier.
fn offset_map_wall(offset_at: impl Fn(i64) -> Option<i32>, naive: NaiveDateTime) -> Option<i64> {
    const DAY: i64 = 86_400;
    let wall = wall_of(naive);
    let before = offset_at(wall.checked_sub(DAY)?)?;
    let after = offset_at(wall.checked_add(DAY)?)?;
    let valid = |o: i32| wall.checked_sub(i64::from(o)).and_then(&offset_at) == Some(o);
    let o = match (valid(before), after != before && valid(after)) {
        (true, true) => before.max(after),
        (true, false) | (false, false) => before,
        (false, true) => after,
    };
    wall.checked_sub(i64::from(o))
}

/// `tasks::dpt_to_zone` in jiff, against a jiff viewer zone.
fn jiff_dpt(dpt: DatePerhapsTime, viewer: &JTz) -> Option<(i64, bool)> {
    match dpt {
        DatePerhapsTime::Date(d) => Some((jiff_midnight(viewer, d)?, true)),
        DatePerhapsTime::DateTime(cdt) => match cdt {
            CalendarDateTime::Utc(dt) => Some((dt.timestamp(), false)),
            CalendarDateTime::Floating(naive) => Some((jiff_wall(viewer, naive)?, false)),
            CalendarDateTime::WithTimezone { date_time, tzid } => JTz::get(bare_tzid(&tzid))
                .ok()
                .and_then(|own| jiff_wall(&own, date_time))
                .or_else(|| jiff_wall(viewer, date_time))
                .map(|t| (t, false)),
        },
    }
}

fn chrono_dpt<Tz: chrono::TimeZone>(dpt: DatePerhapsTime, viewer: &Tz) -> Option<(i64, bool)> {
    dpt_to_zone(dpt, viewer).map(|(t, all_day)| (t.timestamp(), all_day))
}

fn ctz_offset(tz: chrono_tz::Tz, unix: i64) -> Option<i32> {
    DateTime::<Utc>::from_timestamp(unix, 0).map(|u| {
        tz.offset_from_utc_datetime(&u.naive_utc())
            .fix()
            .local_minus_utc()
    })
}

fn local_offset(unix: i64) -> Option<i32> {
    DateTime::<Utc>::from_timestamp(unix, 0).map(|u| {
        Local
            .offset_from_utc_datetime(&u.naive_utc())
            .fix()
            .local_minus_utc()
    })
}

fn require_tzdb() {
    assert!(
        jiff::tz::db().available().next().is_some(),
        "jiff found no zoneinfo: set TZDIR (nixpkgs' tzdata, as checks.workspace-tests does)"
    );
}

// ── 1. The vectors #1554/#1577/#1579/#1585/#1588/#1589/#1590/#1594 pinned ──

/// One pinned row: a zone, a wall clock (or a date), and the UTC instant the
/// tests on `main` pin for it.
struct Pinned {
    zone: &'static str,
    what: &'static str,
    wall: NaiveDateTime,
    want: i64,
}

fn pinned_walls() -> Vec<Pinned> {
    let p = |zone, what, wall, want| Pinned {
        zone,
        what,
        wall,
        want,
    };
    vec![
        // hytte-ecal (#1490/#1579/#1585/#1594): Berlin, New York.
        p(
            "Europe/Berlin",
            "fold lower bound",
            at(2026, 10, 25, 2, 0),
            utc(2026, 10, 25, 0, 0),
        ),
        p(
            "Europe/Berlin",
            "fold",
            at(2026, 10, 25, 2, 30),
            utc(2026, 10, 25, 0, 30),
        ),
        p(
            "Europe/Berlin",
            "fold upper bound",
            at(2026, 10, 25, 3, 0),
            utc(2026, 10, 25, 2, 0),
        ),
        p(
            "Europe/Berlin",
            "before fold",
            at(2026, 10, 25, 1, 59),
            utc(2026, 10, 24, 23, 59),
        ),
        p(
            "Europe/Berlin",
            "gap start",
            at(2026, 3, 29, 2, 0),
            utc(2026, 3, 29, 1, 0),
        ),
        p(
            "Europe/Berlin",
            "gap",
            at(2026, 3, 29, 2, 30),
            utc(2026, 3, 29, 1, 30),
        ),
        p(
            "Europe/Berlin",
            "gap end",
            at(2026, 3, 29, 3, 0),
            utc(2026, 3, 29, 1, 0),
        ),
        p(
            "Europe/Berlin",
            "before gap",
            at(2026, 3, 29, 1, 59),
            utc(2026, 3, 29, 0, 59),
        ),
        p(
            "Europe/Berlin",
            "CET",
            at(2026, 1, 15, 11, 30),
            utc(2026, 1, 15, 10, 30),
        ),
        p(
            "Europe/Berlin",
            "CEST",
            at(2026, 7, 22, 11, 30),
            utc(2026, 7, 22, 9, 30),
        ),
        p(
            "America/New_York",
            "fold lower bound",
            at(2026, 11, 1, 1, 0),
            utc(2026, 11, 1, 5, 0),
        ),
        p(
            "America/New_York",
            "fold",
            at(2026, 11, 1, 1, 30),
            utc(2026, 11, 1, 5, 30),
        ),
        p(
            "America/New_York",
            "fold upper bound",
            at(2026, 11, 1, 2, 0),
            utc(2026, 11, 1, 7, 0),
        ),
        p(
            "America/New_York",
            "gap",
            at(2026, 3, 8, 2, 30),
            utc(2026, 3, 8, 7, 30),
        ),
        // #1579: a fall-back at 24:00, the day after's 00:00 happens once.
        p(
            "Africa/Cairo",
            "after 24:00 fall-back",
            at(2026, 10, 30, 0, 0),
            utc(2026, 10, 29, 22, 0),
        ),
        p(
            "Africa/Cairo",
            "fold",
            at(2026, 10, 29, 23, 30),
            utc(2026, 10, 29, 20, 30),
        ),
        p(
            "America/Santiago",
            "after 24:00 fall-back",
            at(2026, 4, 5, 0, 0),
            utc(2026, 4, 5, 4, 0),
        ),
        p(
            "America/Santiago",
            "fold",
            at(2026, 4, 4, 23, 30),
            utc(2026, 4, 5, 2, 30),
        ),
        p(
            "America/Santiago",
            "midnight gap",
            at(2026, 9, 6, 0, 30),
            utc(2026, 9, 6, 4, 30),
        ),
        // The 24-hour gap (#1490's search depth).
        p(
            "Pacific/Apia",
            "skipped day",
            at(2011, 12, 30, 12, 0),
            utc(2011, 12, 30, 22, 0),
        ),
        // #1594's far-east fold (`LOCAL_OFFSET_SAMPLE_SECS`).
        p(
            "Pacific/Auckland",
            "fold",
            at(2026, 4, 5, 2, 30),
            utc(2026, 4, 4, 13, 30),
        ),
        p(
            "Pacific/Auckland",
            "fold upper bound",
            at(2026, 4, 5, 3, 0),
            utc(2026, 4, 4, 15, 0),
        ),
        p(
            "Pacific/Auckland",
            "gap",
            at(2026, 9, 27, 2, 30),
            utc(2026, 9, 26, 14, 30),
        ),
        // tasks (#1588/#1589): Chicago, Lord Howe's half-hour DST.
        p(
            "America/Chicago",
            "fold",
            at(2026, 11, 1, 1, 30),
            utc(2026, 11, 1, 6, 30),
        ),
        p(
            "America/Chicago",
            "gap",
            at(2026, 3, 8, 2, 30),
            utc(2026, 3, 8, 8, 30),
        ),
        p(
            "America/Chicago",
            "ordinary",
            at(2026, 7, 22, 9, 0),
            utc(2026, 7, 22, 14, 0),
        ),
        p(
            "Australia/Lord_Howe",
            "half-hour fold",
            at(2026, 4, 5, 1, 45),
            utc(2026, 4, 4, 14, 45),
        ),
        p(
            "Australia/Lord_Howe",
            "half-hour gap",
            at(2026, 10, 4, 2, 15),
            utc(2026, 10, 3, 15, 45),
        ),
    ]
}

fn pinned_midnights() -> Vec<Pinned> {
    let p = |zone, what, d: NaiveDate, want| Pinned {
        zone,
        what,
        wall: d.and_hms_opt(0, 0, 0).expect("midnight"),
        want,
    };
    vec![
        // #1554 MIDNIGHT_GAPS: the day starts at the transition (01:00 local).
        p(
            "America/Sao_Paulo",
            "midnight gap",
            ymd(2018, 11, 4),
            utc(2018, 11, 4, 3, 0),
        ),
        p(
            "America/Havana",
            "midnight gap",
            ymd(2026, 3, 8),
            utc(2026, 3, 8, 5, 0),
        ),
        p(
            "Asia/Beirut",
            "midnight gap",
            ymd(2026, 3, 29),
            utc(2026, 3, 28, 22, 0),
        ),
        p(
            "America/Asuncion",
            "midnight gap",
            ymd(2024, 10, 6),
            utc(2024, 10, 6, 4, 0),
        ),
        p(
            "America/Santiago",
            "midnight gap",
            ymd(2026, 9, 6),
            utc(2026, 9, 6, 4, 0),
        ),
        // The earlier of a doubled midnight.
        p(
            "America/Havana",
            "midnight fold",
            ymd(2026, 11, 1),
            utc(2026, 11, 1, 4, 0),
        ),
        // #1577: the day after a fall-back at 24:00 starts at its own 00:00.
        p(
            "America/Santiago",
            "after 24:00 fall-back",
            ymd(2026, 4, 5),
            utc(2026, 4, 5, 4, 0),
        ),
        p(
            "Africa/Cairo",
            "after 24:00 fall-back",
            ymd(2026, 10, 30),
            utc(2026, 10, 29, 22, 0),
        ),
        p(
            "Asia/Beirut",
            "after 24:00 fall-back",
            ymd(2026, 10, 25),
            utc(2026, 10, 24, 22, 0),
        ),
        // A skipped day holds nothing: it and the next start at the transition.
        p(
            "Pacific/Apia",
            "skipped day",
            ymd(2011, 12, 30),
            utc(2011, 12, 30, 10, 0),
        ),
        p(
            "Pacific/Apia",
            "day after skip",
            ymd(2011, 12, 31),
            utc(2011, 12, 30, 10, 0),
        ),
        // Ordinary days.
        p(
            "America/Santiago",
            "ordinary",
            ymd(2026, 6, 10),
            utc(2026, 6, 10, 4, 0),
        ),
        p(
            "Europe/Berlin",
            "ordinary",
            ymd(2026, 6, 10),
            utc(2026, 6, 9, 22, 0),
        ),
    ]
}

#[test]
fn spike_pinned_vectors_agree() {
    require_tzdb();
    let mut out = String::new();
    let mut bad = 0;
    writeln!(
        out,
        "| zone | case | wall | pinned | chrono-tz | jiff compatible | offset-map rule |"
    )
    .unwrap();
    writeln!(out, "|---|---|---|---|---|---|---|").unwrap();
    for row in pinned_walls() {
        let ctz: chrono_tz::Tz = row.zone.parse().expect("chrono-tz knows it");
        let jz = JTz::get(row.zone).expect("jiff knows it");
        let c = hytte_ecal::wall_clock_to_unix(&ctz, row.wall);
        let j = jiff_wall(&jz, row.wall);
        let m = offset_map_wall(|u| jiff_offset(&jz, u), row.wall);
        let ok = c == Some(row.want) && j == Some(row.want) && m == Some(row.want);
        bad += usize::from(!ok);
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} |{}",
            row.zone,
            row.what,
            row.wall.format("%Y-%m-%d %H:%M"),
            iso(Some(row.want)),
            iso(c),
            iso(j),
            iso(m),
            if ok { "" } else { " **DIFF**" }
        )
        .unwrap();
    }
    writeln!(out).unwrap();
    writeln!(
        out,
        "| zone | case | date | pinned | chrono-tz `local_midnight` | jiff `start_of_day` |"
    )
    .unwrap();
    writeln!(out, "|---|---|---|---|---|---|").unwrap();
    for row in pinned_midnights() {
        let ctz: chrono_tz::Tz = row.zone.parse().expect("chrono-tz knows it");
        let jz = JTz::get(row.zone).expect("jiff knows it");
        let c = local_midnight(row.wall.date(), &ctz).timestamp();
        let j = jiff_midnight(&jz, row.wall.date());
        let ok = c == row.want && j == Some(row.want);
        bad += usize::from(!ok);
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |{}",
            row.zone,
            row.what,
            row.wall.date(),
            iso(Some(row.want)),
            iso(Some(c)),
            iso(j),
            if ok { "" } else { " **DIFF**" }
        )
        .unwrap();
    }
    println!("{out}");
    assert_eq!(bad, 0, "pinned rows that differ:\n{out}");
}

/// `dpt_to_zone` end to end: every `DUE` shape the task tests pin, from four
/// viewers, chrono (chrono-tz viewer) against jiff (jiff viewer).
#[test]
fn spike_task_dues_agree() {
    require_tzdb();
    let tzid = |tzid: &str, wall| {
        DatePerhapsTime::DateTime(CalendarDateTime::WithTimezone {
            date_time: wall,
            tzid: tzid.to_string(),
        })
    };
    let mut dues: Vec<(String, DatePerhapsTime)> = Vec::new();
    for t in [
        "America/Chicago",
        "/freeassociation.sourceforge.net/America/Chicago",
        "/freeassociation.sourceforge.net/Tzfile/America/Chicago",
        "Europe/Berlin",
        "Australia/Lord_Howe",
        "W. Europe Standard Time",
        "/freeassociation.sourceforge.net/Nowhere/Atlantis",
    ] {
        for wall in [
            at(2026, 11, 1, 1, 30),
            at(2026, 3, 8, 2, 30),
            at(2026, 7, 22, 9, 0),
            at(2026, 10, 25, 2, 30),
            at(2026, 10, 25, 3, 0),
            at(2026, 3, 29, 2, 30),
            at(2026, 4, 5, 1, 45),
            at(2026, 10, 4, 2, 15),
        ] {
            dues.push((format!("TZID={t} {wall}"), tzid(t, wall)));
        }
    }
    for wall in [
        at(2026, 10, 25, 2, 30),
        at(2026, 3, 29, 2, 30),
        at(2026, 10, 25, 3, 0),
    ] {
        dues.push((
            format!("floating {wall}"),
            DatePerhapsTime::DateTime(CalendarDateTime::Floating(wall)),
        ));
    }
    for d in [
        ymd(2026, 11, 1),
        ymd(2026, 9, 6),
        ymd(2026, 6, 10),
        ymd(2026, 10, 30),
    ] {
        dues.push((format!("date {d}"), DatePerhapsTime::Date(d)));
    }
    dues.push((
        "UTC 2026-11-01T06:30Z".to_string(),
        DatePerhapsTime::DateTime(CalendarDateTime::Utc(
            DateTime::<Utc>::from_timestamp(utc(2026, 11, 1, 6, 30), 0).expect("utc"),
        )),
    ));
    let mut rows = 0;
    let mut diffs = Vec::new();
    for viewer in [
        "America/New_York",
        "Europe/Berlin",
        "Asia/Kolkata",
        "UTC",
        "America/Havana",
        "America/Santiago",
        "Africa/Cairo",
    ] {
        let cv: chrono_tz::Tz = viewer.parse().expect("chrono-tz viewer");
        let jv = JTz::get(viewer).expect("jiff viewer");
        for (what, dpt) in &dues {
            let c = chrono_dpt(dpt.clone(), &cv);
            let j = jiff_dpt(dpt.clone(), &jv);
            rows += 1;
            if c != j {
                // Data or semantics: do chrono-tz and jiff disagree on the
                // UTC -> offset map of the zone the due was read in (its own
                // `TZID` zone, else the viewer's) around that wall clock?
                let (wall, own) = match dpt {
                    DatePerhapsTime::Date(d) => (d.and_hms_opt(0, 0, 0).expect("midnight"), None),
                    DatePerhapsTime::DateTime(CalendarDateTime::WithTimezone {
                        date_time,
                        tzid,
                    }) => (*date_time, bare_tzid(tzid).parse::<chrono_tz::Tz>().ok()),
                    DatePerhapsTime::DateTime(CalendarDateTime::Floating(n)) => (*n, None),
                    DatePerhapsTime::DateTime(CalendarDateTime::Utc(u)) => (u.naive_utc(), None),
                };
                let zone = own.unwrap_or(cv);
                let jzone = JTz::get(zone.name()).expect("jiff zone");
                let data = data_differs(
                    &|u: i64| ctz_offset(zone, u),
                    &|u: i64| jiff_offset(&jzone, u),
                    wall_of(wall),
                );
                diffs.push((
                    data,
                    format!(
                        "{what} viewed from {viewer}: chrono {} jiff {} ({} offsets {})",
                        iso(c.map(|x| x.0)),
                        iso(j.map(|x| x.0)),
                        zone.name(),
                        if data {
                            "differ: tz data"
                        } else {
                            "agree: SEMANTIC"
                        }
                    ),
                ));
            }
        }
    }
    println!("task dues compared: {rows}, differing: {}", diffs.len());
    for (_, d) in &diffs {
        println!("  {d}");
    }
    assert!(
        diffs.iter().all(|(data, _)| *data),
        "a difference the tz data does not explain"
    );
}

/// The user-visible face of the tzdb lag: a `TZID` task due in each zone
/// whose rules changed after chrono-tz 0.10.4's bundled 2025b, read today
/// (chrono-tz) and after the port (jiff, host tzdata). The event path reads
/// the host tzdata already (libical), so after the port the two agree.
#[test]
fn spike_tzdb_lag_examples() {
    require_tzdb();
    println!(
        "| TZID | wall clock | chrono-tz {} | jiff (host tzdata) |",
        chrono_tz::IANA_TZDB_VERSION
    );
    println!("|---|---|---|---|");
    for (zone, wall) in [
        ("America/Vancouver", at(2027, 1, 15, 9, 0)),
        ("America/Vancouver", at(2027, 3, 14, 2, 30)),
        ("America/Edmonton", at(2027, 1, 15, 9, 0)),
        ("America/Winnipeg", at(2027, 1, 15, 9, 0)),
        ("America/Inuvik", at(2027, 1, 15, 9, 0)),
        ("Africa/Casablanca", at(2026, 12, 15, 9, 0)),
        ("America/Havana", at(2026, 11, 15, 9, 0)),
        ("Europe/Chisinau", at(2026, 3, 29, 2, 30)),
        ("Europe/Chisinau", at(2026, 10, 25, 3, 30)),
    ] {
        let ctz: chrono_tz::Tz = zone.parse().expect("zone");
        let jz = JTz::get(zone).expect("zone");
        println!(
            "| {zone} | {} | {} | {} |",
            wall.format("%Y-%m-%d %H:%M"),
            iso(hytte_ecal::wall_clock_to_unix(&ctz, wall)),
            iso(jiff_wall(&jz, wall))
        );
    }
}

// ── 2. TZID name resolution ─────────────────────────────────────────────────

#[test]
fn spike_tzid_name_resolution() {
    require_tzdb();
    let ctz_names: BTreeSet<&str> = chrono_tz::TZ_VARIANTS.iter().map(|z| z.name()).collect();
    let jiff_names: BTreeSet<String> = jiff::tz::db()
        .available()
        .map(|n| n.as_str().to_string())
        .collect();
    let only_ctz: Vec<&&str> = ctz_names.iter().filter(|n| JTz::get(n).is_err()).collect();
    let only_jiff: Vec<&String> = jiff_names
        .iter()
        .filter(|n| n.parse::<chrono_tz::Tz>().is_err())
        .collect();
    println!(
        "chrono-tz {} ({}) names, jiff {} names in its zoneinfo",
        ctz_names.len(),
        chrono_tz::IANA_TZDB_VERSION,
        jiff_names.len()
    );
    println!(
        "chrono-tz names jiff cannot resolve ({}): {only_ctz:?}",
        only_ctz.len()
    );
    println!(
        "jiff names chrono-tz cannot parse ({}): {only_jiff:?}",
        only_jiff.len()
    );
    // TZIDs from the wild: how each resolves (Ok = read in that zone; Err =
    // falls back to the viewer's zone, like a floating time).
    for tzid in [
        "America/Chicago",
        "america/chicago",
        "AMERICA/CHICAGO",
        "US/Central",
        "CST6CDT",
        "EST5EDT",
        "EST",
        "UTC",
        "utc",
        "Etc/UTC",
        "Etc/GMT+5",
        "GMT",
        "Z",
        "Etc/Unknown",
        "Europe/Kyiv",
        "Europe/Kiev",
        "W. Europe Standard Time",
        "Central Standard Time",
        "/freeassociation.sourceforge.net/America/Chicago",
        "/freeassociation.sourceforge.net/Tzfile/America/Chicago",
        "/citadel.org/20190914_1/America/Chicago",
        "/etc/localtime",
        "../../../../etc/localtime",
        "posix/America/Chicago",
        "right/America/Chicago",
        "localtime",
        "Factory",
        "",
        "  America/Chicago",
    ] {
        let bare = bare_tzid(tzid);
        let c = bare.parse::<chrono_tz::Tz>().map(|z| z.name().to_string());
        let j = JTz::get(bare).map(|z| z.iana_name().unwrap_or("<unnamed>").to_string());
        let mark = if c.is_ok() == j.is_ok() {
            ""
        } else {
            "   <-- differs"
        };
        println!(
            "  {tzid:?}: chrono-tz {} | jiff {}{mark}",
            c.map_or_else(|_| "Err".to_string(), |n| format!("Ok({n})")),
            j.map_or_else(|_| "Err".to_string(), |n| format!("Ok({n})"))
        );
    }
}

// ── 3. Sweep: chrono-tz (bundled tzdb) vs jiff (TZDIR), every zone ─────────

const SWEEP_FROM: i64 = -2_208_988_800; // 1900-01-01T00:00Z
const SWEEP_TO: i64 = 4_102_444_800; // 2100-01-01T00:00Z
const STEP: i64 = 900; // 15 minutes
const STEPS: i64 = 8; // ±2 h around a transition's wall clock

/// Every instant in `[from, to)` where `offset_at` changes, found by a daily
/// scan bisected to the second. (Two transitions inside one day that cancel
/// out are missed; the jiff transition list covers jiff's own view of those.)
fn scanned_transitions(offset_at: &impl Fn(i64) -> Option<i32>, from: i64, to: i64) -> Vec<i64> {
    const DAY: i64 = 86_400;
    let mut out = Vec::new();
    let mut t = from;
    let mut prev = offset_at(t);
    while t < to {
        let next = t + DAY;
        let cur = offset_at(next);
        if cur != prev {
            let (mut lo, mut hi) = (t, next);
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if offset_at(mid) == prev {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            out.push(hi);
        }
        prev = cur;
        t = next;
    }
    out
}

fn jiff_transitions(tz: &JTz, from: i64, to: i64) -> Vec<i64> {
    let start = Timestamp::from_second(from).expect("in range");
    tz.following(start)
        .map(|t| t.timestamp().as_second())
        .take_while(|&t| t < to)
        .collect()
}

/// Wall clocks (as seconds) around every transition in `transitions`, read on
/// both sides' offsets by every offset map in `maps`, plus two samples a month.
fn probe_walls(
    transitions: &BTreeSet<i64>,
    maps: &[&dyn Fn(i64) -> Option<i32>],
) -> (BTreeSet<i64>, BTreeSet<NaiveDate>) {
    let mut walls = BTreeSet::new();
    let mut dates = BTreeSet::new();
    for &t in transitions {
        for map in maps {
            for o in [map(t - 1), map(t)].into_iter().flatten() {
                let base = t + i64::from(o);
                for k in -STEPS..=STEPS {
                    walls.insert(base + k * STEP);
                }
                let d = naive_of(base).date();
                for dd in [d.pred_opt(), Some(d), d.succ_opt()].into_iter().flatten() {
                    dates.insert(dd);
                }
            }
        }
    }
    for y in 1900..2100 {
        for m in 1..=12 {
            walls.insert(wall_of(at(y, m, 1, 12, 0)));
            walls.insert(wall_of(at(y, m, 15, 2, 30)));
        }
    }
    (walls, dates)
}

/// Whether the two UTC → offset maps disagree anywhere within a day of `wall`
/// (hourly), i.e. whether the tz *data* differs there.
fn data_differs(
    a: &impl Fn(i64) -> Option<i32>,
    b: &impl Fn(i64) -> Option<i32>,
    wall: i64,
) -> bool {
    (-30..=30).any(|h| {
        let u = wall + h * 3600;
        a(u) != b(u)
    })
}

#[derive(Default)]
struct ZoneTally {
    walls: usize,
    midnights: usize,
    /// (kind, wall, chrono, jiff) where the offset maps disagree near it.
    data: Vec<(String, i64, Option<i64>, Option<i64>)>,
    /// Same, where the offset maps agree: a semantic difference.
    semantic: Vec<(String, i64, Option<i64>, Option<i64>)>,
    /// `offset_map_wall` (over jiff's map) against jiff's `compatible`.
    kernel: Vec<(i64, Option<i64>, Option<i64>)>,
}

#[test]
fn spike_chrono_tz_vs_jiff_sweep() {
    require_tzdb();
    let zones: Vec<chrono_tz::Tz> = chrono_tz::TZ_VARIANTS.to_vec();
    let work = Mutex::new(zones);
    let results: Mutex<BTreeMap<String, ZoneTally>> = Mutex::new(BTreeMap::new());
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let Some(ctz) = work.lock().unwrap().pop() else {
                        return;
                    };
                    let name = ctz.name();
                    let Ok(jz) = JTz::get(name) else {
                        continue;
                    };
                    let c_off = |u: i64| ctz_offset(ctz, u);
                    let j_off = |u: i64| jiff_offset(&jz, u);
                    let mut ts: BTreeSet<i64> = jiff_transitions(&jz, SWEEP_FROM, SWEEP_TO)
                        .into_iter()
                        .collect();
                    ts.extend(scanned_transitions(&c_off, SWEEP_FROM, SWEEP_TO));
                    let maps: [&dyn Fn(i64) -> Option<i32>; 2] = [&c_off, &j_off];
                    let (walls, dates) = probe_walls(&ts, &maps);
                    let mut tally = ZoneTally::default();
                    for &w in &walls {
                        let naive = naive_of(w);
                        let c = hytte_ecal::wall_clock_to_unix(&ctz, naive);
                        let j = jiff_wall(&jz, naive);
                        let m = offset_map_wall(j_off, naive);
                        tally.walls += 1;
                        if m != j {
                            tally.kernel.push((w, m, j));
                        }
                        if c != j {
                            let row = ("wall".to_string(), w, c, j);
                            if data_differs(&c_off, &j_off, w) {
                                tally.data.push(row);
                            } else {
                                tally.semantic.push(row);
                            }
                        }
                    }
                    for d in dates {
                        let c = Some(local_midnight(d, &ctz).timestamp());
                        let j = jiff_midnight(&jz, d);
                        tally.midnights += 1;
                        if c != j {
                            let w = wall_of(d.and_hms_opt(0, 0, 0).expect("midnight"));
                            let row = ("midnight".to_string(), w, c, j);
                            if data_differs(&c_off, &j_off, w) {
                                tally.data.push(row);
                            } else {
                                tally.semantic.push(row);
                            }
                        }
                    }
                    results.lock().unwrap().insert(name.to_string(), tally);
                }
            });
        }
    });
    let results = results.into_inner().unwrap();
    report_sweep("chrono-tz (bundled) vs jiff (TZDIR)", &results);
    let semantic: usize = results.values().map(|t| t.semantic.len()).sum();
    let kernel: usize = results.values().map(|t| t.kernel.len()).sum();
    assert_eq!(
        semantic, 0,
        "semantic differences with identical offset maps"
    );
    assert_eq!(kernel, 0, "offset-map rule against jiff's compatible");
}

fn year_of(w: i64) -> i32 {
    naive_of(w).year()
}

fn report_sweep(title: &str, results: &BTreeMap<String, ZoneTally>) {
    let walls: usize = results.values().map(|t| t.walls).sum();
    let midnights: usize = results.values().map(|t| t.midnights).sum();
    let data: usize = results.values().map(|t| t.data.len()).sum();
    let semantic: usize = results.values().map(|t| t.semantic.len()).sum();
    let kernel: usize = results.values().map(|t| t.kernel.len()).sum();
    println!(
        "== {title}: {} zones, {walls} wall clocks, {midnights} midnights; \
         differing: {data} where the tz data differs, {semantic} where it agrees; \
         offset-map rule vs jiff compatible: {kernel} differ",
        results.len()
    );
    for (zone, t) in results {
        if t.data.is_empty() && t.semantic.is_empty() && t.kernel.is_empty() {
            continue;
        }
        let years: BTreeSet<i32> = t.data.iter().map(|r| year_of(r.1)).collect();
        let span = match (years.first(), years.last()) {
            (Some(a), Some(b)) if a == b => format!("{a}"),
            (Some(a), Some(b)) => format!("{a}..{b}"),
            _ => String::new(),
        };
        let walls = t.data.iter().filter(|r| r.0 == "wall").count();
        let mids = t.data.iter().filter(|r| r.0 == "midnight").count();
        println!(
            "  {zone}: data-diff walls {walls}, midnights {mids}, years {span} ({} distinct); semantic {}; kernel {}",
            years.len(),
            t.semantic.len(),
            t.kernel.len()
        );
        for r in t.data.iter().filter(|r| r.0 == "wall").take(2) {
            println!(
                "      e.g. wall {} chrono {} jiff {}",
                naive_of(r.1).format("%Y-%m-%d %H:%M"),
                iso(r.2),
                iso(r.3)
            );
        }
        for r in t.semantic.iter().take(5) {
            println!(
                "      SEMANTIC {} {} chrono {} jiff {}",
                r.0,
                naive_of(r.1).format("%Y-%m-%d %H:%M"),
                iso(r.2),
                iso(r.3)
            );
        }
        for r in t.kernel.iter().take(5) {
            println!(
                "      KERNEL {} offset-map {} jiff {}",
                naive_of(r.0).format("%Y-%m-%d %H:%M"),
                iso(r.1),
                iso(r.2)
            );
        }
    }
}

// ── 4. Sweep: chrono `Local` vs jiff `TimeZone::system()`, same TZif bytes ──

const LOCAL_CHILD: &str = "HYTTE_1685_JIFF_LOCAL_CHILD";
const LOCAL_CHILD_OK: &str = "hytte-1685-jiff-local-child-reached-the-end";

/// The POSIX `TZ` strings the re-exec tests on `main` use, plus a negative-DST
/// rule (Dublin), a half-hour one (Lord Howe) and a far-east one (Auckland).
const POSIX_TZS: &[&str] = &[
    "CET-1CEST,M3.5.0,M10.5.0/3",
    "EST5EDT,M3.2.0,M11.1.0",
    "CST5CDT,M3.2.0/0,M11.1.0/1",
    "CLT4CLST,M9.1.6/24,M4.1.6/24",
    "EET-2EEST,M4.5.5/0,M10.5.4/24",
    "EET-2EEST,M3.5.0/0,M10.5.0/0",
    "UTC0",
    "IST-1GMT0,M10.5.0,M3.5.0/1",
    "<+1030>-10:30<+11>-11,M10.1.0,M4.1.0",
    "NZST-12NZDT,M9.5.0,M4.1.0/3",
];

/// Production's floating-time and local-midnight paths (chrono `Local`)
/// against jiff's system zone, with both reading the same `TZ`: a POSIX
/// string, or an absolute path into `TZDIR` (chrono's `Local` ignores `TZDIR`
/// but opens an absolute `TZ` path; jiff maps `…/zoneinfo/<name>` to `<name>`
/// in its `TZDIR` database), so both see identical TZif bytes. One re-exec'd
/// child per `TZ`, since the process-wide `TZ` cannot be set per test.
#[test]
fn spike_local_vs_jiff_system_sweep() {
    require_tzdb();
    let tzdir = std::env::var("TZDIR").unwrap_or_else(|_| "/etc/zoneinfo".to_string());
    let mut tzs: Vec<String> = POSIX_TZS.iter().map(ToString::to_string).collect();
    tzs.extend(
        jiff::tz::db()
            .available()
            .map(|n| format!("{tzdir}/{}", n.as_str())),
    );
    let total = tzs.len();
    let work = Mutex::new(tzs);
    let lines: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let failures: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let exe = std::env::current_exe().expect("test binary");
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let Some(tz) = work.lock().unwrap().pop() else {
                        return;
                    };
                    let out = std::process::Command::new(&exe)
                        .args([
                            "--exact",
                            "--nocapture",
                            "--test-threads=1",
                            "jiff_spike::spike_local_child",
                        ])
                        .env("TZ", &tz)
                        .env(LOCAL_CHILD, &tz)
                        .output()
                        .expect("re-exec the test binary");
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    if !(out.status.success() && stdout.contains(LOCAL_CHILD_OK)) {
                        failures.lock().unwrap().push(format!(
                            "TZ={tz}:\n{stdout}\n{}",
                            String::from_utf8_lossy(&out.stderr)
                        ));
                    }
                    lines.lock().unwrap().extend(
                        stdout
                            .lines()
                            .filter_map(|l| l.find("SPIKE-LOCAL").map(|i| &l[i..]))
                            .map(str::to_string),
                    );
                }
            });
        }
    });
    let mut lines = lines.into_inner().unwrap();
    lines.sort();
    let (mut walls, mut mids, mut wall_diffs, mut mid_diffs, mut kernel_diffs, mut map_diffs) =
        (0_u64, 0_u64, 0_u64, 0_u64, 0_u64, 0_u64);
    for l in &lines {
        if let Some(rest) = l.strip_prefix("SPIKE-LOCAL-SUM ") {
            for kv in rest.split_whitespace() {
                let Some((k, v)) = kv.split_once('=') else {
                    continue;
                };
                let Ok(v) = v.parse::<u64>() else { continue };
                match k {
                    "walls" => walls += v,
                    "midnights" => mids += v,
                    "wall_diffs" => wall_diffs += v,
                    "midnight_diffs" => mid_diffs += v,
                    "kernel_diffs" => kernel_diffs += v,
                    "offset_map_diffs" => map_diffs += v,
                    _ => {}
                }
            }
        }
    }
    println!(
        "== chrono Local vs jiff system, {total} TZ values: {walls} wall clocks, {mids} midnights; \
         wall diffs {wall_diffs}, midnight diffs {mid_diffs}, offset-map rule vs jiff {kernel_diffs}, \
         UTC->offset map diffs {map_diffs}"
    );
    for l in lines.iter().filter(|l| {
        !l.starts_with("SPIKE-LOCAL-SUM")
            || !l.contains(" wall_diffs=0 midnight_diffs=0 kernel_diffs=0 offset_map_diffs=0")
    }) {
        println!("  {l}");
    }
    let failures = failures.into_inner().unwrap();
    assert!(
        failures.is_empty(),
        "children failed:\n{}",
        failures.join("\n")
    );
}

/// The child half of the test above; a no-op outside its child.
#[test]
fn spike_local_child() {
    let Ok(label) = std::env::var(LOCAL_CHILD) else {
        return;
    };
    let sys = JTz::try_system().expect("jiff reads this TZ");
    // The POSIX rule strings have no transitions table, so start late enough
    // that chrono's rule path and jiff's agree on "the rule applies".
    let from = if label.starts_with('/') {
        SWEEP_FROM
    } else {
        utc(1971, 1, 1, 0, 0)
    };
    let j_off = |u: i64| jiff_offset(&sys, u);
    let mut ts: BTreeSet<i64> = jiff_transitions(&sys, from, SWEEP_TO).into_iter().collect();
    ts.extend(scanned_transitions(&local_offset, from, SWEEP_TO));
    let maps: [&dyn Fn(i64) -> Option<i32>; 2] = [&local_offset, &j_off];
    let (walls, dates) = probe_walls(&ts, &maps);
    let (mut n_walls, mut n_mids, mut wall_diffs, mut mid_diffs, mut kernel_diffs, mut map_diffs) =
        (0, 0, 0, 0, 0, 0);
    let mut shown = 0;
    for &w in walls.iter().filter(|&&w| w >= from) {
        let naive = naive_of(w);
        let c = hytte_ecal::wall_clock_to_unix(&Local, naive);
        let j = jiff_wall(&sys, naive);
        let m = offset_map_wall(j_off, naive);
        n_walls += 1;
        if local_offset(w) != j_off(w) {
            map_diffs += 1;
        }
        if m != j {
            kernel_diffs += 1;
        }
        if c != j {
            wall_diffs += 1;
            if shown < 8 {
                shown += 1;
                println!(
                    "SPIKE-LOCAL-DIFF {label} wall {} chrono {} jiff {} (offset map {})",
                    naive.format("%Y-%m-%d %H:%M"),
                    iso(c),
                    iso(j),
                    if data_differs(&local_offset, &j_off, w) {
                        "differs"
                    } else {
                        "agrees"
                    }
                );
            }
        }
    }
    for d in dates
        .into_iter()
        .filter(|d| wall_of(d.and_hms_opt(0, 0, 0).expect("midnight")) >= from)
    {
        let c = Some(local_midnight(d, &Local).timestamp());
        let j = jiff_midnight(&sys, d);
        n_mids += 1;
        if c != j {
            mid_diffs += 1;
            if shown < 8 {
                shown += 1;
                println!(
                    "SPIKE-LOCAL-DIFF {label} midnight {d} chrono {} jiff {}",
                    iso(c),
                    iso(j)
                );
            }
        }
    }
    println!(
        "SPIKE-LOCAL-SUM {label} walls={n_walls} midnights={n_mids} wall_diffs={wall_diffs} \
         midnight_diffs={mid_diffs} kernel_diffs={kernel_diffs} offset_map_diffs={map_diffs}"
    );
    println!("{LOCAL_CHILD_OK}");
}

// ── 6. Format strings: chrono `format` vs jiff `strftime` ──────────────────

/// Every strftime string the workspace formats with, on a spread of instants
/// (every weekday and month, single-digit days, both DST offsets), plus the
/// two RFC 3339 spellings on the wire.
#[test]
fn spike_format_parity() {
    require_tzdb();
    const FORMATS: &[&str] = &[
        "%a %d %b  %H:%M", // widgets/clock.rs
        "%H:%M",           // calendar/tasks, notifications, caw, departures
        "%A %H:%M",        // caw briefing prompt
        "%Y%m%d-%H%M%S",   // recorder file name
        "%Y%m%dT%H%M%SZ",  // tasks DTSTAMP/LAST-MODIFIED (in UTC)
        "%a %-d %b",       // widgets/calendar day header
        "%B %Y",           // widgets/calendar month title
    ];
    let ctz: chrono_tz::Tz = "Europe/Berlin".parse().expect("zone");
    let jz = JTz::get("Europe/Berlin").expect("zone");
    // chrono's `to_rfc3339()` is `SecondsFormat::AutoSi`: no fraction, or 3,
    // 6 or 9 digits, whichever is exact. jiff's `%.f` trims to the shortest.
    let autosi = |z: &jiff::ZonedDateTime| {
        let ns = z.subsec_nanosecond();
        let frac = if ns == 0 {
            String::new()
        } else if ns % 1_000_000 == 0 {
            format!(".{:03}", ns / 1_000_000)
        } else if ns % 1_000 == 0 {
            format!(".{:06}", ns / 1_000)
        } else {
            format!(".{ns:09}")
        };
        format!(
            "{}{frac}{}",
            z.strftime("%Y-%m-%dT%H:%M:%S"),
            z.strftime("%:z")
        )
    };
    let mut n = 0;
    let mut diffs: BTreeMap<String, (usize, Vec<String>)> = BTreeMap::new();
    let mut note = |key: &str, a: &str, b: &str| {
        let e = diffs.entry(key.to_string()).or_default();
        e.0 += 1;
        if e.1.len() < 2 {
            e.1.push(format!("chrono {a:?} jiff {b:?}"));
        }
    };
    let mut unix = utc(2026, 1, 1, 0, 7) + 123;
    let mut nanos = 0_u32;
    while unix < utc(2027, 1, 1, 0, 0) {
        let c = DateTime::<Utc>::from_timestamp(unix, nanos)
            .expect("in range")
            .with_timezone(&ctz);
        let j = Timestamp::new(unix, i32::try_from(nanos).expect("nanos"))
            .expect("in range")
            .to_zoned_datetime(jz.clone());
        for f in FORMATS {
            let (cs, js) = (c.format(f).to_string(), j.strftime(f).to_string());
            n += 1;
            if cs != js {
                note(f, &cs, &js);
            }
        }
        // `to_rfc3339()` (pump.rs's `ClockState.iso`) and
        // `to_rfc3339_opts(Secs, true)` (effects.rs, swarm.rs).
        let rfc = c.to_rfc3339();
        for (key, js) in [
            (
                "to_rfc3339 vs display_with_offset",
                j.timestamp().display_with_offset(j.offset()).to_string(),
            ),
            (
                "to_rfc3339 vs strftime %.f%:z",
                j.strftime("%Y-%m-%dT%H:%M:%S%.f%:z").to_string(),
            ),
            ("to_rfc3339 vs AutoSi transcription", autosi(&j)),
        ] {
            n += 1;
            if rfc != js {
                note(key, &rfc, &js);
            }
        }
        let z = c
            .with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let jz_s = j.timestamp().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
        n += 1;
        if z != jz_s {
            note("to_rfc3339_opts(Secs, true) vs strftime", &z, &jz_s);
        }
        unix += 86_400 * 3 + 3_671;
        nanos = (nanos + 120_000_000) % 1_000_000_000;
        if nanos % 3 == 0 {
            nanos = nanos.wrapping_add(1_000) % 1_000_000_000; // exercise 6- and 9-digit fractions
        }
    }
    println!("formats compared: {n}; keys that differ: {}", diffs.len());
    for (k, (count, ex)) in &diffs {
        println!("  {k}: {count} differ, e.g. {ex:?}");
    }
}

// ── 5. The event path (libical's builtin zones, `TZDIR`) vs jiff (`TZDIR`) ──

/// A resolved-`TZID` `DTSTART` goes through libical's builtin zone (read from
/// `TZDIR`), `IcalZone` and `wall_clock_to_unix`. jiff reads the same
/// `TZDIR`, so after a port the task path (jiff) and the event path (libical)
/// read one tzdb, where today tasks read chrono-tz's bundled 2025b. This
/// measures both: event vs jiff, event vs chrono-tz, around every transition
/// from 2025 to 2030 in every zone libical's builtin table resolves.
#[test]
fn spike_event_path_vs_jiff() {
    require_tzdb();
    let from = utc(2025, 1, 1, 0, 0);
    let to = utc(2031, 1, 1, 0, 0);
    let window = (utc(2024, 12, 1, 0, 0), utc(2031, 2, 1, 0, 0));
    let names: Vec<String> = jiff::tz::db()
        .available()
        .map(|n| n.as_str().to_string())
        .collect();
    let (mut zones, mut unresolved, mut rows) = (0, Vec::new(), 0);
    let mut vs_jiff = BTreeMap::<String, usize>::new();
    let mut vs_ctz = BTreeMap::<String, usize>::new();
    let mut examples = Vec::new();
    for name in &names {
        let jz = JTz::get(name).expect("listed");
        let ctz = name.parse::<chrono_tz::Tz>().ok();
        let event = |wall: NaiveDateTime| {
            let ical = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//spike//\r\nBEGIN:VEVENT\r\n\
                 UID:spike\r\nDTSTAMP:20260101T000000Z\r\n\
                 DTSTART;TZID=/freeassociation.sourceforge.net/{name}:{}\r\n\
                 SUMMARY:s\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
                wall.format("%Y%m%dT%H%M%S")
            );
            hytte_ecal::expand_ical_for_test(&ical, window.0, window.1)
                .ok()
                .and_then(|v| v.first().map(|i| i.start_unix))
        };
        let j_off = |u: i64| jiff_offset(&jz, u);
        let ts: BTreeSet<i64> = jiff_transitions(&jz, from, to).into_iter().collect();
        let mut walls = BTreeSet::new();
        for &t in &ts {
            for o in [j_off(t - 1), j_off(t)].into_iter().flatten() {
                for k in -4..=4 {
                    walls.insert(t + i64::from(o) + k * STEP);
                }
            }
        }
        // libical reads a `TZID` it cannot resolve as floating, i.e. in
        // `Local`: count a zone as resolved only where its answer at a probe
        // is jiff's and not the floating one (or the two coincide).
        let probe = at(2026, 7, 1, 12, 0);
        walls.insert(wall_of(probe));
        let floating = hytte_ecal::wall_clock_to_unix(&Local, probe);
        let (e, j) = (event(probe), jiff_wall(&jz, probe));
        if e.is_none() || (e == floating && j != floating) {
            unresolved.push(name.clone());
            continue;
        }
        zones += 1;
        for &w in &walls {
            let naive = naive_of(w);
            let e = event(naive);
            let j = jiff_wall(&jz, naive);
            let c = ctz.and_then(|z| hytte_ecal::wall_clock_to_unix(&z, naive));
            rows += 1;
            if e != j {
                *vs_jiff.entry(name.clone()).or_default() += 1;
                if examples.len() < 20 {
                    examples.push(format!(
                        "{name} {}: event {} jiff {} chrono-tz {}",
                        naive.format("%Y-%m-%d %H:%M"),
                        iso(e),
                        iso(j),
                        iso(c)
                    ));
                }
            }
            if ctz.is_some() && e != c {
                *vs_ctz.entry(name.clone()).or_default() += 1;
            }
        }
    }
    println!(
        "== event path (libical builtin, TZDIR) vs jiff (TZDIR): {zones} zones, {rows} wall clocks; \
         event != jiff in {} zones ({} rows); event != chrono-tz in {} zones ({} rows); \
         {} names libical did not expand: {unresolved:?}",
        vs_jiff.len(),
        vs_jiff.values().sum::<usize>(),
        vs_ctz.len(),
        vs_ctz.values().sum::<usize>(),
        unresolved.len()
    );
    println!("  event != jiff by zone: {vs_jiff:?}");
    println!("  event != chrono-tz by zone: {vs_ctz:?}");
    for e in &examples {
        println!("  e.g. {e}");
    }
}

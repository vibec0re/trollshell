//! Shared date-label helpers for the two EDS-backed drawer pages
//! ([`crate::calendar`]'s `format_when`, [`crate::tasks`]'s `format_due`) —
//! issue #1172.
//!
//! Both modules independently formatted a date relative to "today" as one of
//! "Today", "Tomorrow", or `"Wed 15 Apr"` — `calendar.rs` called it
//! `short_date`, `tasks.rs` called the identical body `day_label` — plus the
//! weekday/month abbreviation tables that back the third case. One copy
//! drifting from the other (a renamed weekday abbreviation, a reordered
//! `day month` vs `month day`) would silently make the calendar and tasks
//! drawers disagree about how "the same date" reads, so this module is the
//! one place both now import from.
//!
//! The dates are jiff's since #1696; the labels are byte for byte what the
//! chrono version wrote, which the tests below pin literally, from 1900 to
//! 2100 (#1698 replaced a differential against chrono's own `%a %-d %b` with
//! those rows).

use jiff::civil::{Date, Weekday};

/// Render a date as one of "Today", "Tomorrow", or `"Mon 14 Apr"` relative to
/// `today`. Used by both the calendar drawer (event start/end) and the tasks
/// drawer (a task's due date).
pub(crate) fn short_date(d: Date, today: Date) -> String {
    match days_between(today, d) {
        0 => "Today".to_string(),
        1 => "Tomorrow".to_string(),
        _ => format!(
            "{} {} {}",
            weekday_short(d.weekday()),
            d.day(),
            month_short(d.month()),
        ),
    }
}

/// The number of calendar days from `from` to `to`: negative when `to` is
/// earlier. Calendar days, not elapsed time, so a 23- or 25-hour DST day
/// still counts as one. What chrono's `signed_duration_since(..).num_days()`
/// answered on two dates: jiff's civil days are exactly 24 hours each.
pub(crate) fn days_between(from: Date, to: Date) -> i64 {
    to.duration_since(from).as_hours() / 24
}

pub(crate) fn weekday_short(w: Weekday) -> &'static str {
    match w {
        Weekday::Monday => "Mon",
        Weekday::Tuesday => "Tue",
        Weekday::Wednesday => "Wed",
        Weekday::Thursday => "Thu",
        Weekday::Friday => "Fri",
        Weekday::Saturday => "Sat",
        Weekday::Sunday => "Sun",
    }
}

pub(crate) fn month_short(m: i8) -> &'static str {
    match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "?",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    /// **The byte-identity pin (#1172).** Before this module existed,
    /// `calendar.rs`'s `short_date` and `tasks.rs`'s `day_label` were two
    /// independent copies of this exact body — written and verified
    /// byte-identical (`diff` of the two functions was empty) before they
    /// were collapsed into this one implementation. These are their outputs,
    /// pinned as literals, so a future edit to the shared function that
    /// changes what either drawer displays fails here first instead of the
    /// two call sites quietly re-diverging one edit at a time.
    ///
    /// Falsification: swap the `weekday_short`/`day`/`month_short` order, or
    /// change a weekday/month abbreviation, and the last two assertions red.
    #[test]
    fn short_date_matches_the_pre_consolidation_output() {
        let today = date(2026, 4, 1);

        assert_eq!(short_date(today, today), "Today");
        assert_eq!(short_date(today.tomorrow().unwrap(), today), "Tomorrow");

        // 2026-04-15 is a Wednesday.
        assert_eq!(short_date(date(2026, 4, 15), today), "Wed 15 Apr");

        // A date before "today" (an overdue task, a past event edge) takes
        // the same weekday-form branch — there is no special "yesterday"
        // case at this layer (tasks.rs's `overdue_label` adds that on top).
        assert_eq!(short_date(date(2026, 3, 20), today), "Fri 20 Mar");
        // The day after tomorrow, and a single-digit day across a year end.
        assert_eq!(short_date(date(2026, 4, 3), today), "Fri 3 Apr");
        assert_eq!(
            short_date(date(2027, 1, 4), date(2026, 12, 31)),
            "Mon 4 Jan"
        );
        assert_eq!(short_date(date(2027, 1, 1), date(2026, 12, 31)), "Tomorrow");
    }

    /// The day counts the labels branch on, across a DST change (the EU's
    /// 2026 spring-forward and fall-back days are 23 and 25 hours long, which
    /// a count of elapsed time would get wrong) and a year end.
    #[test]
    fn days_between_counts_calendar_days() {
        for (from, to, want) in [
            (date(2026, 3, 28), date(2026, 3, 29), 1),
            (date(2026, 3, 29), date(2026, 3, 30), 1),
            (date(2026, 10, 25), date(2026, 10, 26), 1),
            (date(2026, 10, 26), date(2026, 10, 25), -1),
            (date(2026, 12, 31), date(2027, 1, 1), 1),
            (date(2026, 7, 22), date(2026, 7, 15), -7),
            (date(2026, 7, 22), date(2026, 7, 22), 0),
            (date(2024, 2, 28), date(2024, 3, 1), 2),
            (Date::MIN, Date::MAX, 7_304_483),
        ] {
            assert_eq!(days_between(from, to), want, "{from} -> {to}");
        }
    }

    /// The weekday mapping, by jiff's own reading of a week of real dates
    /// (2026-07-20 is a Monday), so a table that swapped two days fails here
    /// as well as in the label pins.
    #[test]
    fn weekday_short_covers_every_day() {
        let names: Vec<&str> = (20..=26)
            .map(|d| weekday_short(date(2026, 7, d).weekday()))
            .collect();
        assert_eq!(names, ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]);
    }

    #[test]
    fn month_short_covers_every_month_and_falls_back_on_invalid() {
        let expected = [
            (1, "Jan"),
            (2, "Feb"),
            (3, "Mar"),
            (4, "Apr"),
            (5, "May"),
            (6, "Jun"),
            (7, "Jul"),
            (8, "Aug"),
            (9, "Sep"),
            (10, "Oct"),
            (11, "Nov"),
            (12, "Dec"),
        ];
        for (m, label) in expected {
            assert_eq!(month_short(m), label);
        }
        assert_eq!(month_short(0), "?");
        assert_eq!(month_short(13), "?");
    }

    /// **The labels across two centuries (#1698)**, literally: what chrono's
    /// `%a %-d %b` wrote for these days (until #1698 a differential held
    /// every day from 1900 to 2100 to it; the rows are chrono's answers,
    /// printed by one last run of it). The firsts of 1900's months fall on
    /// every weekday and name every month; then 1900's 28 February (not a
    /// leap year), the days either side of the epoch, 2000's leap day and
    /// 2099's last day. "Tomorrow" across a month, a year and both kinds of
    /// century end, and "Today" at either end of the range.
    #[test]
    fn short_date_reads_the_chrono_labels_from_1900_to_2100() {
        let far = date(2200, 1, 1);
        for (day, want) in [
            (date(1900, 1, 1), "Mon 1 Jan"),
            (date(1900, 2, 1), "Thu 1 Feb"),
            (date(1900, 3, 1), "Thu 1 Mar"),
            (date(1900, 4, 1), "Sun 1 Apr"),
            (date(1900, 5, 1), "Tue 1 May"),
            (date(1900, 6, 1), "Fri 1 Jun"),
            (date(1900, 7, 1), "Sun 1 Jul"),
            (date(1900, 8, 1), "Wed 1 Aug"),
            (date(1900, 9, 1), "Sat 1 Sep"),
            (date(1900, 10, 1), "Mon 1 Oct"),
            (date(1900, 11, 1), "Thu 1 Nov"),
            (date(1900, 12, 1), "Sat 1 Dec"),
            (date(1900, 2, 28), "Wed 28 Feb"),
            (date(1969, 12, 31), "Wed 31 Dec"),
            (date(1970, 1, 1), "Thu 1 Jan"),
            (date(2000, 2, 29), "Tue 29 Feb"),
            (date(2099, 12, 31), "Thu 31 Dec"),
        ] {
            assert_eq!(short_date(day, far), want, "{day}");
        }
        for (today, day, want) in [
            (date(1900, 2, 28), date(1900, 3, 1), "Tomorrow"),
            (date(1969, 12, 31), date(1970, 1, 1), "Tomorrow"),
            (date(2000, 2, 28), date(2000, 2, 29), "Tomorrow"),
            (date(2000, 2, 29), date(2000, 3, 1), "Tomorrow"),
            (date(2099, 12, 31), date(2100, 1, 1), "Tomorrow"),
            (date(1900, 1, 1), date(1900, 1, 1), "Today"),
            (date(2099, 12, 31), date(2099, 12, 31), "Today"),
        ] {
            assert_eq!(short_date(day, today), want, "{day} against {today}");
        }
    }
}

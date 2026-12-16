use hytte::gtk::{self, prelude::*};
use hytte::prelude::*;
use hytte::services::clock;

/// Clock chip — date + time. Click toggles the per-monitor Calendar drawer
/// page so the user can browse upcoming events.
pub fn widget(monitor: &Monitor) -> gtk::Widget {
    let btn = crate::components::chip::indicator("ts-clock", crate::modal::Page::Calendar, monitor);

    let label = gtk::Label::new(None);
    bind_text(clock::now().map(|t| text(&t)), &label);
    btn.set_child(Some(&label));

    btn.upcast()
}

/// The chip's text: abbreviated English weekday, zero-padded day, abbreviated
/// month, **two** spaces, then the 24-hour `HH:MM` (`Thu 05 Mar  07:04`).
fn text(t: &jiff::ZonedDateTime) -> String {
    t.strftime("%a %d %b  %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::text;

    /// `rfc3339` on a clock `hours` east of UTC.
    fn at(rfc3339: &str, hours: i8) -> jiff::ZonedDateTime {
        rfc3339
            .parse::<jiff::Timestamp>()
            .expect("valid rfc3339")
            .to_zoned_datetime(jiff::tz::offset(hours).to_time_zone())
    }

    /// The literal string the chrono clock drew (#1695), double space
    /// included: single-digit days and hours keep their zero, and seconds
    /// never show.
    #[test]
    fn the_label_reads_weekday_day_month_two_spaces_and_24h_time() {
        assert_eq!(text(&at("2026-03-05T06:04:59Z", 1)), "Thu 05 Mar  07:04");
        assert_eq!(text(&at("2026-12-16T17:57:00Z", 1)), "Wed 16 Dec  18:57");
        assert_eq!(text(&at("2027-01-01T00:00:00Z", 0)), "Fri 01 Jan  00:00");
    }

    /// The wall clock is the zone's: one instant, two zones, two days.
    #[test]
    fn the_label_is_the_zones_wall_clock() {
        assert_eq!(text(&at("2026-12-31T20:30:00Z", 0)), "Thu 31 Dec  20:30");
        assert_eq!(text(&at("2026-12-31T20:30:00Z", 6)), "Fri 01 Jan  02:30");
    }
}

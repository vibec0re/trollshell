//! `build_history_row` — the row primitive used by the stats panels, by
//! the per-interface rows in `panel_network`, and by the Power drawer's
//! battery-history graphs. Returns
//! `[name 80px | sparkline hexpand | value 80px]` as a plain `gtk::Box`
//! (not an `AdwActionRow`) so the sparkline takes the row's full width.

use hytte::gtk::{self, prelude::*};
use hytte::ui::Sparkline;

/// Build a `[name | Sparkline | value]` row styled `.ts-history-row`, its
/// sparkline keeping the last 60 samples (a minute of the 1 Hz stats).
/// Returns the box, the Sparkline (caller pushes samples), and the
/// value label (caller binds text on it).
pub(crate) fn build_history_row(name: &str) -> (gtk::Box, Sparkline, gtk::Label) {
    build_history_row_holding(name, 60)
}

/// [`build_history_row`] with a sparkline that keeps the last `capacity`
/// samples: for a series that is not a minute of 1 Hz samples, like the
/// battery history's day of quarter hours (#1662).
pub(crate) fn build_history_row_holding(
    name: &str,
    capacity: usize,
) -> (gtk::Box, Sparkline, gtk::Label) {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("ts-history-row");

    let name_label = gtk::Label::new(Some(name));
    name_label.add_css_class("ts-stat-name");
    name_label.set_xalign(0.0);
    name_label.set_size_request(crate::scale::scale(80), -1);
    row.append(&name_label);

    let spark = Sparkline::new(capacity);
    spark.widget().set_hexpand(true);
    row.append(spark.widget());

    let value_label = gtk::Label::new(None);
    value_label.add_css_class("ts-stat-value");
    value_label.set_xalign(1.0);
    value_label.set_size_request(crate::scale::scale(80), -1);
    row.append(&value_label);

    (row, spark, value_label)
}

/// The rings the two builders hand out. Needs a display server to build the
/// sparkline, hence the `system-tests` gate.
#[cfg(all(test, feature = "system-tests"))]
mod tests {
    use hytte::gtk;

    use super::{build_history_row, build_history_row_holding};

    /// The Stats and network rows keep a minute of their 1 Hz samples, and a
    /// row built for another series keeps what it asks for (#1662).
    ///
    /// **Falsified** by `build_history_row` holding anything but 60: the Stats
    /// graphs would silently become a different window.
    #[gtk::test]
    fn the_stats_rows_hold_a_minute() {
        let (_, spark, _) = build_history_row("CPU");
        assert_eq!(spark.capacity(), 60);
        let (_, spark, _) = build_history_row_holding("Charge", 96);
        assert_eq!(spark.capacity(), 96);
    }
}

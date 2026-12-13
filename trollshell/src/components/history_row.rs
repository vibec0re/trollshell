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

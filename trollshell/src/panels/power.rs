//! Drawer panel for battery + brightness — battery state, its last day of
//! charge and discharge (#1662), power profile, brightness slider.

use std::collections::VecDeque;
use std::time::Duration;

use hytte::adw::{self, prelude::*};
use hytte::gtk::{self};
use hytte::prelude::*;
use hytte::services::brightness::{self, Brightness};
use hytte::services::fullscreen_inhibit;
use hytte::services::screensaver::{self, Inhibitor};
use hytte::services::upower::{self, Battery, BatteryHistory, BatteryState, BatteryTrace};
use hytte::ui::MultiSparkline;

use crate::components::format::fmt_dur;
use crate::components::history_row::build_history_row_holding;
use crate::components::layout::{boxed_list, finish_page, page_box, section};
use crate::components::markup;
use crate::components::power_profile::build_power_profile_expander;

pub fn panel_power() -> gtk::Widget {
    let column = page_box();

    let battery = section("Battery");

    let battery_group = adw::PreferencesGroup::new();
    let battery_row = adw::ActionRow::builder().title("Charge").build();
    bind(
        upower::battery().map(|b: Battery| describe_battery(&b)),
        &battery_row,
        |row, text| row.set_subtitle(&text),
    );
    let pct_lbl = gtk::Label::new(None);
    pct_lbl.add_css_class("dim-label");
    bind_text(
        upower::battery().map(|b: Battery| format!("{:.0}%", b.percentage)),
        &pct_lbl,
    );
    battery_row.add_suffix(&pct_lbl);
    battery_group.add(&battery_row);
    battery_group.add(&history_row_from(Graph::Charge, upower::battery_history()));
    battery_group.add(&history_row_from(
        Graph::Discharge,
        upower::battery_history(),
    ));
    battery_group.add(&build_power_profile_expander());
    battery.append(&battery_group);
    column.append(&battery);

    let bright = section("Brightness");
    bright.append(&build_brightness_row());
    column.append(&bright);

    let awake = section("Keep awake");
    awake.append(&build_keep_awake_row());
    column.append(&awake);

    finish_page(&column)
}

/// "Keep awake" caffeine toggle: an `adw::SwitchRow` whose state is derived
/// from the daemon's authoritative inhibitor list (`screensaver::keep_awake()`),
/// NOT local widget state — so any monitor's drawer reflects the same toggle
/// and a drawer rebuild never loses track (issue #270). Flipping it acquires /
/// releases a logind idle-inhibitor fd held in the screensaver service; the
/// native idle manager honors that inhibitor (via logind's `BlockInhibited`)
/// and skips dim/lock while it's held.
fn build_keep_awake_row() -> gtk::ListBox {
    let list = boxed_list();
    list.append(&keep_awake_switch_row());
    list.append(&build_fullscreen_inhibit_row());
    list
}

/// The "Keep awake" switch row itself — this drawer's, and the Settings
/// drawer's mirror of it (#513), which used to be a second hand-copied body.
/// One builder so the two cannot drift: the copy is how the mirror missed the
/// `plain_text` below while this one was being fixed.
pub(crate) fn keep_awake_switch_row() -> adw::SwitchRow {
    keep_awake_switch_row_from(screensaver::keep_awake(), screensaver::other_inhibitors())
}

/// [`keep_awake_switch_row`] over injected signals — the seam a test drives
/// without registering the screensaver service.
fn keep_awake_switch_row_from(
    awake: impl hytte::futures_signals::signal::Signal<Item = bool> + 'static,
    others: impl hytte::futures_signals::signal::Signal<Item = Vec<Inhibitor>> + 'static,
) -> adw::SwitchRow {
    let row = keep_awake_row_shell();

    // Two-way: the authoritative signal drives `active` (block prevents the
    // programmatic set_active from re-entering the handler); a user flip calls
    // set_keep_awake, which is idempotent so mirrored state can't thrash the fd.
    bind_two_way(awake, &row, adw::SwitchRow::set_active, |r| {
        r.connect_active_notify(|r| screensaver::set_keep_awake(r.is_active()))
    });

    // Subtitle: what else is holding the system awake (Firefox, mpv, screen
    // share, …), so an off toggle doesn't imply the screen will sleep.
    bind(others, &row, |r, others| {
        r.set_subtitle(&keep_awake_subtitle(&others));
    });

    row
}

/// [`keep_awake_switch_row`] before its bindings, which `.expect()` the
/// screensaver service — the seam the markup test drives.
///
/// The subtitle joins `application_name`s exactly as each
/// `org.freedesktop.ScreenSaver.Inhibit` caller sent them, and *any* client on
/// the session bus may call it: a name carrying `&` blanked the subtitle, and
/// one carrying a `<span>` restyled the row. Markup is never wanted here
/// (#753).
fn keep_awake_row_shell() -> adw::SwitchRow {
    let row = adw::SwitchRow::new();
    markup::plain_text(&row);
    row.set_title("Keep awake");
    row
}

/// "Keep awake when fullscreen" policy toggle (#404): an `adw::SwitchRow`
/// bound to the authoritative `fullscreen_inhibit::enabled()` flag (default
/// ON, persisted). While it's on, the shell holds a logind idle inhibitor for
/// as long as a window is genuinely fullscreen (movie/game/presentation), so
/// the native idle manager skips dim/lock/suspend — an automatic sibling of
/// the manual caffeine switch above. Turning it off lets fullscreen windows
/// dim/lock as normal (well-behaved players like mpv/Firefox still self-inhibit
/// on their own).
fn build_fullscreen_inhibit_row() -> adw::SwitchRow {
    let row = adw::SwitchRow::builder()
        .title("Keep awake when fullscreen")
        .subtitle("Hold off dim/lock while a window is fullscreen")
        .build();

    // Two-way, same shape as the caffeine row: the authoritative signal drives
    // `active` (block guards re-entry); a user flip calls set_enabled, which is
    // idempotent so mirrored state can't thrash the policy or its fd.
    bind_two_way(
        fullscreen_inhibit::enabled(),
        &row,
        adw::SwitchRow::set_active,
        |r| r.connect_active_notify(|r| fullscreen_inhibit::set_enabled(r.is_active())),
    );

    row
}

/// Build the "Keep awake" subtitle from the external inhibitors: a deduped
/// "Also awake: …" app list, or default help text when nothing else holds it.
/// `pub(crate)` so the Settings drawer's mirror of this toggle
/// (`panels::settings`) shows the identical live subtitle.
pub(crate) fn keep_awake_subtitle(others: &[Inhibitor]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for i in others {
        let name = i.application.as_str();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        "Prevent the screen from blanking or locking".to_string()
    } else {
        format!("Also awake: {}", names.join(", "))
    }
}

/// Adwaita-flavoured brightness control: icon + slider + live percentage,
/// inside a single boxed-list row so it visually matches the battery panel.
fn build_brightness_row() -> gtk::ListBox {
    let list = boxed_list();

    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);

    let inner = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    inner.set_margin_start(12);
    inner.set_margin_end(12);
    inner.set_margin_top(8);
    inner.set_margin_bottom(8);

    let icon = gtk::Image::from_icon_name("display-brightness-symbolic");
    icon.add_css_class("dim-label");
    inner.append(&icon);

    // Every value the user drags to is a write, and the base the chip's next
    // scroll notch steps from (#1559).
    let slider = brightness_slider_from(
        brightness::current(),
        crate::widgets::brightness::set_from_slider,
    );
    inner.append(&slider);

    let pct_lbl = gtk::Label::new(None);
    pct_lbl.add_css_class("dim-label");
    pct_lbl.set_width_chars(4);
    pct_lbl.set_xalign(1.0);
    bind_text(
        brightness::current().map(|b| match b {
            Some(b) => format!("{:.0}%", b.level * 100.0),
            None => "—".to_string(),
        }),
        &pct_lbl,
    );
    inner.append(&pct_lbl);

    row.set_child(Some(&inner));
    list.append(&row);
    list
}

/// The brightness slider, bound to `level` and writing through `set`.
///
/// The seam a display test drives: the real signal `.expect()`s the brightness
/// service, and the real `set` writes the backlight through logind.
fn brightness_slider_from(
    level: impl hytte::futures_signals::signal::Signal<Item = Option<Brightness>> + 'static,
    set: impl Fn(f64) + 'static,
) -> gtk::Scale {
    // The floor is the service's, so the slider's lowest stop is exactly the
    // lowest level `brightness::set` will write.
    let slider = gtk::Scale::with_range(
        gtk::Orientation::Horizontal,
        brightness::MIN_LEVEL,
        1.0,
        0.05,
    );
    slider.set_draw_value(false);
    slider.set_hexpand(true);

    // Drag-safe: the service re-reads sysfs every second and the binding
    // would `set_value` each new reading straight back into the slider —
    // mid-drag, that yanks the thumb to wherever the backlight had got to.
    // `bind_two_way_drag_safe` holds those applies while the user holds the
    // slider (and briefly after), then applies the newest one it held, once
    // (#1504), the same fix the media seek bar takes for its position poller
    // (#445). So a reading that changed mid-drag (a brightness key) is not
    // lost. The writes themselves are coalesced by the service, so a drag's
    // stream of `value-changed` is not a stream of `SetBrightness` calls racing
    // each other to logind.
    bind_two_way_drag_safe(
        level,
        &slider,
        |s, b| {
            if let Some(b) = b {
                s.set_value(b.level);
            }
            s.set_sensitive(b.is_some());
        },
        move |s| s.connect_value_changed(move |s| set(s.value())),
    );
    slider
}

/// One of the Battery section's two history graphs (#1662), drawn from
/// `upower::battery_history`, which reads `UPower`'s own record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Graph {
    /// Charge in percent, on a fixed 0–100 % axis.
    Charge,
    /// Discharge rate in watts, scaled to the largest value drawn. `upower`
    /// counts time the battery was not discharging as 0 W.
    Discharge,
}

impl Graph {
    fn name(self) -> &'static str {
        match self {
            Self::Charge => "Charge",
            Self::Discharge => "Discharge",
        }
    }

    fn series(self, trace: &BatteryTrace) -> &[f64] {
        match self {
            Self::Charge => &trace.charge,
            Self::Discharge => &trace.rate,
        }
    }

    /// One line per battery that has this series; none hides the graph.
    fn lines(self, history: &BatteryHistory) -> Vec<Line<'_>> {
        history
            .batteries
            .iter()
            .filter_map(|trace| {
                let samples = self.series(trace);
                let newest = *samples.last()?;
                let now = match self {
                    // The last bucket is the last quarter hour's mean, and the
                    // charge moves 1 % in about that long at the very least.
                    Self::Charge => newest,
                    // A 15-minute mean reads a fraction of the draw for a
                    // quarter of an hour after an unplug: use the newest row.
                    Self::Discharge => trace.rate_now.unwrap_or(newest),
                };
                Some(Line { samples, now })
            })
            .collect()
    }

    fn domain_max(self) -> Option<f64> {
        match self {
            Self::Charge => Some(100.0),
            Self::Discharge => None,
        }
    }

    fn format(self, value: f64) -> String {
        match self {
            Self::Charge => format!("{value:.0}%"),
            Self::Discharge => format!("{value:.1} W"),
        }
    }
}

/// One battery's line in a graph.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Line<'a> {
    /// The buckets drawn, oldest first.
    samples: &'a [f64],
    /// The value column's reading: the newest bucket for the charge, the
    /// newest rate row (`BatteryTrace::rate_now`) for the discharge.
    now: f64,
}

/// The value column and the line under a graph: each battery's reading now
/// (one per line, `57% / 80%` for two batteries), then the lowest and highest
/// value shown and how far back the graph reaches, as the Stats page's Disk
/// I/O row does over its own window. The range covers the readings in the
/// value column too, so it never reads below the value beside it. Both empty
/// with no lines.
fn history_text(graph: Graph, lines: &[Line<'_>], span: Duration) -> (String, String) {
    let current: Vec<String> = lines.iter().map(|line| graph.format(line.now)).collect();
    let (min, max) = lines
        .iter()
        .flat_map(|line| line.samples.iter().copied().chain([line.now]))
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    if !min.is_finite() || !max.is_finite() {
        return (String::new(), String::new());
    }
    let detail = format!(
        "min {} \u{00b7} max {} \u{00b7} {}",
        graph.format(min),
        graph.format(max),
        reach(span),
    );
    (current.join(" / "), detail)
}

/// How far back a graph reaches: `last 24 h`, or less while `UPower` has
/// less history than that (to the nearest hour, or in minutes under one).
fn reach(span: Duration) -> String {
    let secs = span.as_secs();
    if secs >= 3_600 {
        format!("last {} h", (secs + 1_800) / 3_600)
    } else {
        format!("last {} min", secs / 60)
    }
}

/// A history graph as a row of the Battery group: the Stats page's
/// `[name | graph | value]` history row with a `min · max · reach` line under
/// it. One battery draws in the shell's accent colour; several draw one
/// coloured line each. Hidden while there is nothing to draw (no battery, no
/// `UPower`, or `GetHistory` refused this series).
///
/// `history` is injected so a display test can drive it without registering
/// the `upower` service.
fn history_row_from(
    graph: Graph,
    history: impl hytte::futures_signals::signal::Signal<Item = BatteryHistory> + 'static,
) -> gtk::ListBoxRow {
    graph_row(graph, history).row
}

/// [`history_row_from`]'s row with its two graphs, which a display test reads
/// back (their ring capacity: a day is [`upower::HISTORY_BUCKETS`] samples).
struct GraphRow {
    row: gtk::ListBoxRow,
    #[cfg_attr(not(all(test, feature = "system-tests")), allow(dead_code))]
    spark: hytte::ui::Sparkline,
    #[cfg_attr(not(all(test, feature = "system-tests")), allow(dead_code))]
    multi: MultiSparkline,
}

fn graph_row(
    graph: Graph,
    history: impl hytte::futures_signals::signal::Signal<Item = BatteryHistory> + 'static,
) -> GraphRow {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 2);
    outer.set_hexpand(true);

    let (top, spark, value) = build_history_row_holding(graph.name(), upower::HISTORY_BUCKETS);
    spark.set_domain_max(graph.domain_max());
    let multi = MultiSparkline::new(upower::HISTORY_BUCKETS);
    multi.set_domain_max(graph.domain_max());
    multi.widget().set_hexpand(true);
    multi.widget().set_visible(false);
    top.insert_child_after(multi.widget(), Some(spark.widget()));
    outer.append(&top);

    let detail = gtk::Label::new(None);
    detail.add_css_class("ts-stat-value");
    detail.set_xalign(0.0);
    detail.set_margin_start(crate::scale::scale(88));
    detail.set_margin_bottom(4);
    outer.append(&detail);

    // A non-interactive `ListBoxRow`, so the group draws it inside its boxed
    // list between the Charge row and the power profile, rather than below
    // the list (the network traffic rows' shape).
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_child(Some(&outer));
    row.set_visible(false);

    let (bound_spark, bound_multi) = (spark.clone(), multi.clone());
    bind(history, &row, move |row, history| {
        let lines = graph.lines(&history);
        row.set_visible(!lines.is_empty());
        match lines.as_slice() {
            [] => return,
            [one] => {
                let samples: VecDeque<f64> = one.samples.iter().copied().collect();
                bound_spark.set_samples(&samples);
            }
            many => {
                let series: Vec<&[f64]> = many.iter().map(|l| l.samples).collect();
                bound_multi.set_series(&series);
            }
        }
        bound_spark.widget().set_visible(lines.len() == 1);
        bound_multi.widget().set_visible(lines.len() > 1);
        let (current, text) = history_text(graph, &lines, history.span);
        value.set_text(&current);
        detail.set_text(&text);
    });

    GraphRow { row, spark, multi }
}

fn describe_battery(b: &Battery) -> String {
    let state = match b.state {
        BatteryState::Charging => "Charging",
        BatteryState::Discharging => "Discharging",
        BatteryState::Empty => "Empty",
        BatteryState::FullyCharged => "Fully charged",
        BatteryState::PendingCharge => "Pending charge",
        BatteryState::PendingDischarge => "Pending discharge",
        BatteryState::Unknown => "Unknown",
    };
    let remaining = match b.state {
        BatteryState::Discharging => b.time_to_empty.map(|d| fmt_dur(d, "until empty")),
        BatteryState::Charging => b.time_to_full.map(|d| fmt_dur(d, "until full")),
        _ => None,
    };
    match remaining {
        Some(r) => format!("{state} \u{2014} {r}"),
        None => state.to_string(),
    }
}

/// The battery-history graphs' text and line choice (#1662), pure.
#[cfg(test)]
mod history_text_tests {
    use std::time::Duration;

    use hytte::services::upower::{BatteryHistory, BatteryTrace};

    use super::{Graph, Line, history_text, reach};

    fn trace(path: &str, charge: Vec<f64>, rate: Vec<f64>, rate_now: Option<f64>) -> BatteryTrace {
        BatteryTrace {
            path: path.to_owned(),
            charge,
            rate,
            rate_now,
        }
    }

    /// Each graph reads its own series, one line per battery that has it. The
    /// charge's reading now is its newest bucket; the discharge's is the
    /// newest rate row, falling back to the newest bucket.
    #[test]
    fn each_graph_draws_its_own_series_per_battery() {
        let history = BatteryHistory {
            batteries: vec![
                trace("/bat0", vec![50.0, 49.0], vec![8.0, 1.5], Some(8.0)),
                trace("/bat1", vec![90.0, 90.0], vec![], None),
                trace("/bat2", vec![], vec![0.0, 2.0], None),
            ],
            span: Duration::from_mins(30),
        };
        assert_eq!(
            Graph::Charge.lines(&history),
            vec![
                Line {
                    samples: &[50.0, 49.0],
                    now: 49.0
                },
                Line {
                    samples: &[90.0, 90.0],
                    now: 90.0
                },
            ]
        );
        assert_eq!(
            Graph::Discharge.lines(&history),
            vec![
                Line {
                    samples: &[8.0, 1.5],
                    now: 8.0
                },
                Line {
                    samples: &[0.0, 2.0],
                    now: 2.0
                },
            ],
            "a battery with no rate history draws no discharge line"
        );
        assert!(Graph::Charge.lines(&BatteryHistory::default()).is_empty());
    }

    /// The reading now per line, then min, max and reach over every line and
    /// every reading.
    ///
    /// **Falsified** by reading the discharge's value column off the newest
    /// bucket (it then reads 1.6 W, a fifth of the draw, three minutes after
    /// an unplug).
    #[test]
    fn the_text_names_the_reading_now_and_the_range() {
        let one = Line {
            samples: &[80.0, 61.4, 57.2],
            now: 57.2,
        };
        assert_eq!(
            history_text(Graph::Charge, &[one], Duration::from_hours(24)),
            (
                "57%".to_owned(),
                "min 57% \u{00b7} max 80% \u{00b7} last 24 h".to_owned()
            )
        );
        let first = Line {
            samples: &[8.5, 4.0, 6.0],
            now: 6.0,
        };
        let other = Line {
            samples: &[0.0, 3.25, 11.0],
            now: 11.0,
        };
        assert_eq!(
            history_text(Graph::Discharge, &[first, other], Duration::from_mins(45)),
            (
                "6.0 W / 11.0 W".to_owned(),
                "min 0.0 W \u{00b7} max 11.0 W \u{00b7} last 45 min".to_owned()
            )
        );
        // Three minutes after an unplug at 8 W: the last bucket is 8 × 180 /
        // 900 = 1.6 W, the draw now is 8 W, and the range covers it.
        let history = BatteryHistory {
            batteries: vec![trace("/bat0", vec![], vec![0.0, 0.0, 1.6], Some(8.0))],
            span: Duration::from_mins(45),
        };
        assert_eq!(
            history_text(
                Graph::Discharge,
                &Graph::Discharge.lines(&history),
                history.span
            ),
            (
                "8.0 W".to_owned(),
                "min 0.0 W \u{00b7} max 8.0 W \u{00b7} last 45 min".to_owned()
            )
        );
        assert_eq!(
            history_text(Graph::Charge, &[], Duration::ZERO),
            (String::new(), String::new())
        );
    }

    /// A day reads as a day; a shorter history says how short, to the hour.
    #[test]
    fn the_reach_rounds_to_the_hour() {
        assert_eq!(reach(Duration::from_hours(24)), "last 24 h");
        assert_eq!(reach(Duration::from_mins(23 * 60 + 45)), "last 24 h");
        assert_eq!(reach(Duration::from_mins(6 * 60 + 15)), "last 6 h");
        assert_eq!(reach(Duration::from_hours(1)), "last 1 h");
        assert_eq!(reach(Duration::from_mins(30)), "last 30 min");
    }
}

/// The battery-history rows as the drawer mounts them (#1662): hidden with
/// nothing to draw, one accent line for one battery, one line each for
/// several. Needs a display server, hence the `system-tests` gate.
#[cfg(all(test, feature = "system-tests"))]
mod history_row_tests {
    use std::time::Duration;

    use hytte::adw;
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk::{self, prelude::*};
    use hytte::services::upower::{BatteryHistory, BatteryTrace};

    use super::{Graph, graph_row, history_row_from};

    fn pump() {
        while gtk::glib::MainContext::default().iteration(false) {}
    }

    /// Every label's text and every drawing area's visibility under `widget`,
    /// depth first.
    fn read(widget: &gtk::Widget, labels: &mut Vec<String>, graphs: &mut Vec<(String, bool)>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            labels.push(label.text().to_string());
        }
        if widget.is::<gtk::DrawingArea>() {
            let class = widget
                .css_classes()
                .first()
                .map(ToString::to_string)
                .unwrap_or_default();
            graphs.push((class, widget.is_visible()));
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            read(&c, labels, graphs);
            child = c.next_sibling();
        }
    }

    fn battery(path: &str, charge: f64) -> BatteryTrace {
        BatteryTrace {
            path: path.to_owned(),
            charge: vec![charge; 12],
            rate: vec![0.0; 12],
            rate_now: Some(0.0),
        }
    }

    /// Both graphs keep a whole day: [`upower::HISTORY_BUCKETS`] samples, not
    /// the Stats rows' 60, or a day's graph would draw only its newest 15 h
    /// under a caption that says 24 h.
    ///
    /// **Falsified** by building the Power rows with `build_history_row`'s 60.
    ///
    /// [`upower::HISTORY_BUCKETS`]: hytte::services::upower::HISTORY_BUCKETS
    #[gtk::test]
    fn the_power_rows_hold_a_whole_day() {
        adw::init().expect("libadwaita init");
        for graph in [Graph::Charge, Graph::Discharge] {
            let parts = graph_row(
                graph,
                Mutable::new(BatteryHistory::default()).signal_cloned(),
            );
            assert_eq!(parts.spark.capacity(), 96, "{graph:?}");
            assert_eq!(parts.multi.capacity(), 96, "{graph:?}");
            assert_eq!(hytte::services::upower::HISTORY_BUCKETS, 96);
        }
    }

    /// The Discharge value column reads the newest rate row, not the last
    /// bucket's 15-minute mean.
    #[gtk::test]
    fn the_discharge_value_is_the_draw_now() {
        adw::init().expect("libadwaita init");
        let history = Mutable::new(BatteryHistory {
            batteries: vec![BatteryTrace {
                path: "/bat0".to_owned(),
                charge: vec![57.0; 12],
                rate: vec![0.0, 0.0, 1.6],
                rate_now: Some(8.0),
            }],
            span: Duration::from_mins(45),
        });
        let row = history_row_from(Graph::Discharge, history.signal_cloned());
        pump();
        let (mut labels, mut graphs) = (Vec::new(), Vec::new());
        read(row.upcast_ref(), &mut labels, &mut graphs);
        assert!(labels.contains(&"8.0 W".to_owned()), "{labels:?}");
    }

    /// **Falsified** by leaving the row visible with no lines (the first
    /// assertion reds), and by always drawing the single-line sparkline
    /// (the two-battery assertions red).
    #[gtk::test]
    fn the_charge_row_hides_draws_one_line_or_many() {
        adw::init().expect("libadwaita init");
        let history = Mutable::new(BatteryHistory::default());
        let row = history_row_from(Graph::Charge, history.signal_cloned());
        pump();
        assert!(!row.is_visible(), "nothing to draw: the row is hidden");

        history.set(BatteryHistory {
            batteries: vec![battery("/bat0", 57.0)],
            span: Duration::from_hours(3),
        });
        pump();
        assert!(row.is_visible());
        let (mut labels, mut graphs) = (Vec::new(), Vec::new());
        read(row.upcast_ref(), &mut labels, &mut graphs);
        assert!(labels.contains(&"Charge".to_owned()), "{labels:?}");
        assert!(labels.contains(&"57%".to_owned()), "{labels:?}");
        assert!(
            labels.contains(&"min 57% \u{00b7} max 57% \u{00b7} last 3 h".to_owned()),
            "{labels:?}"
        );
        assert_eq!(
            graphs,
            [
                ("hytte-sparkline".to_owned(), true),
                ("hytte-multi-sparkline".to_owned(), false)
            ]
        );

        history.set(BatteryHistory {
            batteries: vec![battery("/bat0", 57.0), battery("/bat1", 80.0)],
            span: Duration::from_hours(3),
        });
        pump();
        let (mut labels, mut graphs) = (Vec::new(), Vec::new());
        read(row.upcast_ref(), &mut labels, &mut graphs);
        assert!(labels.contains(&"57% / 80%".to_owned()), "{labels:?}");
        assert_eq!(
            graphs,
            [
                ("hytte-sparkline".to_owned(), false),
                ("hytte-multi-sparkline".to_owned(), true)
            ]
        );

        history.set(BatteryHistory::default());
        pump();
        assert!(!row.is_visible(), "the battery went away: hidden again");
    }

    /// A battery whose rate history `UPower` refused draws a charge graph and
    /// no discharge graph.
    #[gtk::test]
    fn the_discharge_row_hides_when_only_the_charge_is_known() {
        adw::init().expect("libadwaita init");
        let history = Mutable::new(BatteryHistory {
            batteries: vec![BatteryTrace {
                path: "/bat0".to_owned(),
                charge: vec![57.0; 12],
                rate: Vec::new(),
                rate_now: None,
            }],
            span: Duration::from_hours(3),
        });
        let charge = history_row_from(Graph::Charge, history.signal_cloned());
        let discharge = history_row_from(Graph::Discharge, history.signal_cloned());
        pump();
        assert!(charge.is_visible());
        assert!(!discharge.is_visible());
    }
}

/// The keep-awake subtitle renders inhibitor names **literally** (#753's
/// rule). Needs a display server to construct the row, hence the
/// `system-tests` gate.
///
/// **Falsification:** delete the `markup::plain_text` call in
/// `keep_awake_row_shell` → this reds (the `&` blanks the subtitle).
#[cfg(all(test, feature = "system-tests"))]
mod markup_tests {
    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::services::screensaver::Inhibitor;

    use super::{keep_awake_row_shell, keep_awake_subtitle};
    use crate::components::markup::test_support::assert_shows;

    #[gtk::test]
    fn an_inhibitor_name_is_shown_literally() {
        adw::init().expect("libadwaita init");
        let row = keep_awake_row_shell();
        let others = [Inhibitor {
            cookie: 1,
            application: "Tom & <b>Jerry</b>".to_owned(),
            reason: "Playing video".to_owned(),
        }];
        // What the binding does on every inhibitor change.
        row.set_subtitle(&keep_awake_subtitle(&others));
        assert_shows(&row, "Also awake: Tom & <b>Jerry</b>");
    }

    /// The row **both** drawers mount, bindings and all — not just its shell.
    ///
    /// **Falsification:** build `keep_awake_switch_row_from`'s row with
    /// `adw::SwitchRow::builder()` instead of `keep_awake_row_shell()` → this
    /// reds, where `an_inhibitor_name_is_shown_literally` stays green.
    #[gtk::test]
    fn the_mounted_keep_awake_row_shows_an_inhibitor_name_literally() {
        use super::keep_awake_switch_row_from;
        use hytte::futures_signals::signal::always;

        adw::init().expect("libadwaita init");
        let row = keep_awake_switch_row_from(
            always(false),
            always(vec![Inhibitor {
                cookie: 1,
                application: "Tom & <b>Jerry</b>".to_owned(),
                reason: "Playing video".to_owned(),
            }]),
        );
        // Let the `bind` apply-loop deliver the first emission.
        while gtk::glib::MainContext::default().iteration(false) {}
        assert_shows(&row, "Also awake: Tom & <b>Jerry</b>");
    }
}

/// The brightness slider under a **real** drag (#1559, from #1495), and the
/// drawer row's choice of setter.
///
/// What #1495 changed here is GTK-only: the slider binds through
/// `bind_two_way_drag_safe`, whose grab tracker is a capture-phase controller
/// fed by the pointer. Its input type is private to `hytte-reactive`, so a test
/// in this crate cannot hand it a press the way `hytte-reactive`'s own display
/// tests do. These send one instead: `XTest` input into the `xvfb-run` display
/// through `xdotool`, with `test_support::real_pointer`, the helpers
/// `plugins::region`'s press-tracker tests use too (#1413), so the press, the
/// drag and the release go down GTK's own dispatch to the controller the
/// binding installed, as a user's would.
///
/// They need a display and `xdotool`; see `real_pointer::available_or_skip` for
/// when a missing `xdotool` fails rather than skips.
#[cfg(all(test, feature = "system-tests"))]
mod slider_tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use hytte::adw;
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk::{self, glib, prelude::*};
    use hytte::services::brightness::Brightness;

    use super::brightness_slider_from;
    use crate::test_support::real_pointer::{RealPointer, available_or_skip, wait_for};

    /// Iterate the main context for `span`, so a binding that would apply a
    /// value has had every chance to.
    fn pump_for(span: Duration) {
        let until = Instant::now() + span;
        let context = glib::MainContext::default();
        while Instant::now() < until {
            if !context.iteration(false) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    /// A slider on screen in its own window, laid out and under real pointer
    /// control.
    fn mount(slider: &gtk::Scale) -> RealPointer {
        let window = gtk::Window::new();
        window.set_default_size(400, 60);
        window.set_child(Some(slider));
        let pointer = RealPointer::attach(&window, "brightness-slider");
        wait_for(
            "the slider's layout",
            || slider.width() > 100,
            || format!("width {}", slider.width()),
        );
        pointer
    }

    /// A brightness reading that arrives while the user drags the slider does
    /// not move the thumb, and lands once the drag has settled (#1495, #1504).
    ///
    /// The reading changes once and never again, the way a brightness key does
    /// (`brightness::current()` emits on change only), so this also pins that a
    /// held reading is delivered rather than dropped. And it is applied with the
    /// slider's own handler blocked, so it is not written back to the backlight
    /// as if the user had asked for it.
    ///
    /// **Mutation:** bind with `bind_two_way` instead of
    /// `bind_two_way_drag_safe` → this reds on "the reading moved the thumb
    /// mid-drag".
    #[gtk::test]
    fn a_reading_that_arrives_mid_drag_lands_after_the_release() {
        adw::init().expect("libadwaita init");
        if !available_or_skip("a_reading_that_arrives_mid_drag_lands_after_the_release") {
            return;
        }
        let level = Mutable::new(Some(Brightness { level: 0.5 }));
        let writes: Rc<RefCell<Vec<f64>>> = Rc::default();
        let sink = Rc::clone(&writes);
        let slider = brightness_slider_from(level.signal(), move |v| sink.borrow_mut().push(v));
        let pointer = mount(&slider);
        wait_for(
            "the first reading",
            || close(slider.value(), 0.5),
            || format!("at {}", slider.value()),
        );

        // Grab the slider and drag it towards the top.
        pointer.at(&slider, (0.5, 0.5), &["mousedown", "1"], 1, 0);
        pointer.at(&slider, (0.8, 0.5), &[], 0, 0);
        wait_for(
            "the drag",
            || slider.value() > 0.65,
            || format!("at {}, writes {:?}", slider.value(), writes.borrow()),
        );
        let dragged = slider.value();
        assert!(
            writes.borrow().iter().any(|w| close(*w, dragged)),
            "the drag is written as the user's request: {:?}",
            writes.borrow()
        );

        // A reading arrives mid-drag.
        level.set(Some(Brightness { level: 0.2 }));
        pump_for(Duration::from_millis(200));
        assert!(
            close(slider.value(), dragged),
            "the reading moved the thumb mid-drag: {} (dragged to {dragged})",
            slider.value()
        );

        // Let go. Inside the settle window the thumb stays put; after it, the
        // held reading lands.
        pointer.send(&["mouseup", "1"], 0, 1);
        assert!(
            close(slider.value(), dragged),
            "the reading landed the instant the drag ended: {}",
            slider.value()
        );
        wait_for(
            "the held reading",
            || close(slider.value(), 0.2),
            || format!("at {} (dragged to {dragged})", slider.value()),
        );
        assert!(
            !writes.borrow().iter().any(|w| close(*w, 0.2)),
            "the reading was written back as a request: {:?}",
            writes.borrow()
        );
    }

    /// The first `gtk::Scale` under `widget`, depth first.
    fn find_scale(widget: &gtk::Widget) -> Option<gtk::Scale> {
        if let Some(scale) = widget.downcast_ref::<gtk::Scale>() {
            return Some(scale.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(scale) = find_scale(&c) {
                return Some(scale);
            }
            child = c.next_sibling();
        }
        None
    }

    /// The drawer's brightness row writes through
    /// `widgets::brightness::set_from_slider`, so what the user sets on the
    /// slider is what the chip's next scroll notch steps from (#1559). The
    /// `brightness_slider_from` seam takes the setter as a parameter, so this
    /// pins the one line that picks it, in `build_brightness_row` itself.
    ///
    /// The row is built against a registered brightness service whose handles
    /// are the defaults (no reading), so nothing polls sysfs. The setter's own
    /// `brightness::set` does start the writer task, but the writer cannot reach
    /// logind: `do_set` stops at "no backlight device discovered yet", because
    /// only the service's poll loop ever records a device, and nothing here
    /// starts it. No pointer is needed: `set_value` emits `value-changed`
    /// synchronously, insensitive slider or not.
    ///
    /// **Mutation:** pass `brightness::set` in `build_brightness_row` → this
    /// reds with "None".
    #[gtk::test]
    fn the_drawer_row_records_the_chips_base() {
        use hytte::prelude::Service;
        use hytte::services::brightness::BrightnessHandles;

        struct NoBacklight;
        impl Service for NoBacklight {
            type Handles = BrightnessHandles;
            fn start(self, _rt: &tokio::runtime::Handle) -> BrightnessHandles {
                BrightnessHandles::default()
            }
        }

        adw::init().expect("libadwaita init");
        if hytte::reactive::registry::with(|r| r.get::<BrightnessHandles>().is_none()) {
            hytte::reactive::registry::install(
                Box::new(NoBacklight),
                hytte::reactive::runtime::handle(),
            );
        }
        crate::widgets::brightness::forget_last_request();

        let row = super::build_brightness_row();
        let scale = find_scale(row.upcast_ref()).expect("the row holds the slider");
        scale.set_value(0.3);

        let base = crate::widgets::brightness::last_request_level();
        assert!(
            base.is_some_and(|b| close(b, 0.3)),
            "the drawer slider's write is not the chip's base: {base:?}"
        );
    }
}

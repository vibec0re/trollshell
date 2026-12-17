//! Drawer panel for battery + brightness — battery state, its last day of
//! charge and discharge (#1662), power profile, brightness slider.

use std::cell::RefCell;
use std::time::Duration;

use hytte::adw::{self, prelude::*};
use hytte::gtk::{self, gdk};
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
    let columns = Columns::new();
    battery_group.add(&history_row_from(
        Graph::Charge,
        upower::battery_history(),
        &columns,
    ));
    battery_group.add(&history_row_from(
        Graph::Discharge,
        upower::battery_history(),
        &columns,
    ));
    battery_group.add(&legend_row_from(upower::battery_history()));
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

    fn series(self, trace: &BatteryTrace) -> &[Option<f64>] {
        match self {
            Self::Charge => &trace.charge,
            Self::Discharge => &trace.rate,
        }
    }

    /// One line per battery that has this series, in the order of the
    /// batteries' device paths, the legend's order; none hides the graph.
    fn lines(self, history: &BatteryHistory) -> Vec<Line<'_>> {
        let mut lines: Vec<Line<'_>> = history
            .batteries
            .iter()
            .filter_map(|trace| {
                Some(Line {
                    path: &trace.path,
                    samples: self.series(trace),
                    now: self.now(trace)?,
                })
            })
            .collect();
        lines.sort_by_key(|line| line.path);
        lines
    }

    /// `trace`'s reading now in this graph, or `None` when it has no value in
    /// this series (and so no line).
    fn now(self, trace: &BatteryTrace) -> Option<f64> {
        // The newest bucket with a value: `UPower` may not have read the
        // battery since its last row (see `upower::BatteryTrace`).
        let newest = self.series(trace).iter().rev().find_map(|s| *s)?;
        Some(match self {
            // The last bucket is the last quarter hour's mean, and the charge
            // moves 1 % in about that long at the very least.
            Self::Charge => newest,
            // A 15-minute mean reads a fraction of the draw for a quarter of
            // an hour after an unplug: use the newest row.
            Self::Discharge => trace.rate_now.unwrap_or(newest),
        })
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
    /// The battery's device path: what its colour is looked up by
    /// ([`battery_color`]).
    path: &'a str,
    /// The buckets drawn, oldest first; `None` is a gap (#1667).
    samples: &'a [Option<f64>],
    /// The battery's reading now ([`Graph::now`]): the newest bucket with a
    /// value for the charge, the newest rate row (`BatteryTrace::rate_now`)
    /// for the discharge.
    now: f64,
}

/// The colours several batteries' lines take, as `#rrggbb` bytes: GNOME's
/// palette at its second shade (blue, orange, green, purple), legible on the
/// drawer's dark surface. One battery draws in the accent colour instead.
const BATTERY_PALETTE: [[u8; 3]; 4] = [
    [0x62, 0xa0, 0xea],
    [0xff, 0xa3, 0x48],
    [0x57, 0xe3, 0x89],
    [0xc0, 0x61, 0xcb],
];

/// The colour of the battery at `path` among `history`'s batteries (#1667):
/// its slot of [`BATTERY_PALETTE`] from [`palette_slots`], keyed by the
/// battery itself, not by where `UPower` listed it or which graph it is drawn
/// in. So a battery keeps its colour across both graphs, in the legend,
/// across reads that list the batteries in another order, and when another
/// battery is pulled, with one exception: a battery whose name wants a slot
/// another holds (`BAT4` beside `BAT0`) was moved to the next free one, and
/// moves again when the batteries around it change (#1720 re-review, NIT).
fn battery_color(history: &BatteryHistory, path: &str) -> [u8; 3] {
    let slot = palette_slots(history)
        .into_iter()
        .find_map(|(battery, slot)| (battery == path).then_some(slot))
        .unwrap_or_default();
    BATTERY_PALETTE[slot]
}

/// The number a battery's kernel name ends in (`BAT0` → 0, `CMB12` → 12), or
/// `None` for a name that ends in none (`cw2015-battery`).
fn trailing_number(name: &str) -> Option<usize> {
    let digits = name.trim_end_matches(|c: char| c.is_ascii_digit());
    name[digits.len()..].parse().ok()
}

/// Every battery's slot of [`BATTERY_PALETTE`], by device path (#1720
/// review, LOW-2). A battery wants the number its kernel name ends in, modulo
/// the palette (`BAT0` → 0, `BAT1` → 1, …), so pulling `BAT0` leaves `BAT1`
/// and `BAT2` on their colours; a name that ends in no number wants its rank
/// by path among the batteries whose names end in none. Two batteries that
/// want one slot are told apart deterministically: the numbered ones choose
/// first, each kind in path order, and a battery whose slot is taken takes the
/// next free one (or, with every slot taken, shares the one it wanted).
fn palette_slots(history: &BatteryHistory) -> Vec<(&str, usize)> {
    let slots = BATTERY_PALETTE.len();
    let batteries = by_path(history);
    let mut unnumbered = 0;
    let wanted: Vec<(Option<usize>, usize)> = batteries
        .iter()
        .map(|battery| {
            let number = trailing_number(battery_name(battery));
            let want = number.unwrap_or_else(|| {
                unnumbered += 1;
                unnumbered - 1
            });
            (number, want % slots)
        })
        .collect();
    let mut taken = vec![false; slots];
    let mut chosen = vec![0; batteries.len()];
    for numbered in [true, false] {
        for (index, &(number, want)) in wanted.iter().enumerate() {
            if number.is_some() != numbered {
                continue;
            }
            let slot = (0..slots)
                .map(|step| (want + step) % slots)
                .find(|&slot| !taken[slot])
                .unwrap_or(want);
            taken[slot] = true;
            chosen[index] = slot;
        }
    }
    batteries
        .into_iter()
        .map(|battery| battery.path.as_str())
        .zip(chosen)
        .collect()
}

/// `history`'s batteries in the order of their device paths, which the legend
/// and each graph's lines follow.
fn by_path(history: &BatteryHistory) -> Vec<&BatteryTrace> {
    let mut batteries: Vec<&BatteryTrace> = history.batteries.iter().collect();
    batteries.sort_by(|a, b| a.path.cmp(&b.path));
    batteries
}

fn rgba([r, g, b]: [u8; 3]) -> gdk::RGBA {
    gdk::RGBA::new(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        1.0,
    )
}

/// What the drawer calls a battery: the kernel's name for it, `UPower`'s
/// `NativePath` (`BAT0`, `cw2015-battery`; [`BatteryTrace::native_path`]),
/// its last component should it ever be a path (#1720 review, NIT). Without
/// one, the name read back out of the device path ([`path_name`]).
fn battery_name(battery: &BatteryTrace) -> &str {
    battery
        .native_path
        .as_deref()
        .and_then(|native| native.rsplit('/').next())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path_name(&battery.path))
}

/// The kernel's name as far as the device path keeps it: its last part, which
/// `UPower` builds as `battery_` and the last component of the native path,
/// with `-`, `.`, `:` and `@` rewritten (`up_device_compute_object_path`,
/// `src/up-device.c:441-471` in upower 1.91.5), so `battery_cw2015_battery`
/// for `cw2015-battery`. A path of another shape is named by its last
/// component.
fn path_name(path: &str) -> &str {
    let last = path.rsplit('/').next().unwrap_or(path);
    last.strip_prefix("battery_")
        .filter(|name| !name.is_empty())
        .unwrap_or(last)
}

/// One battery's row of the legend (#1667): its name, its colour, and its
/// reading now in each graph (`None` where it has no line in that graph).
#[derive(Clone, Debug, PartialEq)]
struct LegendEntry {
    name: String,
    color: [u8; 3],
    charge: Option<String>,
    rate: Option<String>,
}

/// The legend's entries (#1667): one per battery, in path order, when there
/// is more than one battery to tell apart; none for one battery, whose line
/// is the accent colour and needs no key. Each carries the battery's readings
/// now, which with several batteries the value column leaves to the legend
/// (#1720 re-review, LOW-3; see [`history_text`]).
fn legend(history: &BatteryHistory) -> Vec<LegendEntry> {
    if history.batteries.len() < 2 {
        return Vec::new();
    }
    let reading = |graph: Graph, battery| graph.now(battery).map(|now| graph.format(now));
    by_path(history)
        .into_iter()
        .map(|battery| LegendEntry {
            name: battery_name(battery).to_owned(),
            color: battery_color(history, &battery.path),
            charge: reading(Graph::Charge, battery),
            rate: reading(Graph::Discharge, battery),
        })
        .collect()
}

/// The value column and the line under a graph: the battery's reading now
/// (`57%`), then the lowest and highest value shown and how far back the
/// graph reaches, as the Stats page's Disk I/O row does over its own window.
/// The range covers the readings too, so it never reads below the value
/// beside it or in the legend. Both empty with no lines.
///
/// With `several` batteries the value column is empty, and each battery's
/// readings stand in the legend under the graphs, by its name and colour
/// (#1720 re-review, LOW-3): naming every reading in the value column made it
/// one line per battery and as wide as the longest name, which set each
/// graph's height and width by what stood beside it. One line of text, or
/// none, keeps both graphs one size whatever the batteries are called.
fn history_text(
    graph: Graph,
    lines: &[Line<'_>],
    span: Duration,
    several: bool,
) -> (String, String) {
    let current = match (several, lines) {
        (false, [one]) => graph.format(one.now),
        _ => String::new(),
    };
    let (min, max) = lines
        .iter()
        .flat_map(|line| line.samples.iter().flatten().copied().chain([line.now]))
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
    (current, detail)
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
/// it. One battery draws in the shell's accent colour; several draw one line
/// each, in the battery's own colour ([`battery_color`]) in both graphs, even
/// where only one of them has this series. A gap in a series (#1667) is a
/// break in its line. Hidden while there is nothing to draw (no battery, no
/// `UPower`, or `GetHistory` refused this series).
///
/// `history` is injected so a display test can drive it without registering
/// the `upower` service. `columns` is shared by the two graph rows.
fn history_row_from(
    graph: Graph,
    history: impl hytte::futures_signals::signal::Signal<Item = BatteryHistory> + 'static,
    columns: &Columns,
) -> gtk::ListBoxRow {
    graph_row(graph, history, columns).row
}

/// What the two graph rows share so that their graphs line up (#1720
/// re-review, LOW-3): one width for both rows' name column, whatever
/// `Charge` and `Discharge` measure in the font at hand, not only while both
/// fit the row's 80 px. The value column needs none: it holds one reading or
/// nothing, within the row's 80 px in either row ([`history_text`]).
struct Columns {
    names: gtk::SizeGroup,
}

impl Columns {
    fn new() -> Self {
        Self {
            names: gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal),
        }
    }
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
    columns: &Columns,
) -> GraphRow {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 2);
    outer.set_hexpand(true);

    let (top, spark, value) = build_history_row_holding(graph.name(), upower::HISTORY_BUCKETS);
    // `build_history_row_holding`'s row is `[name | graph | value]`.
    if let Some(name) = top.first_child() {
        columns.names.add_widget(&name);
    }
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
        // Several batteries draw the multi-line graph in both graphs, keyed
        // colours and all, even when only one of them has this series: one
        // battery's line is then the same colour here as in the other graph
        // and the legend, never the accent colour in one and a hue in the
        // other.
        let several = history.batteries.len() > 1;
        let (current, text) = history_text(graph, &lines, history.span, several);
        // Set before the early return too, so a hidden row keeps no stale
        // reading.
        value.set_text(&current);
        detail.set_text(&text);
        match (several, lines.as_slice()) {
            (_, []) => return,
            (false, [one]) => bound_spark.set_samples_with_gaps(one.samples),
            (_, lines) => {
                let series: Vec<&[Option<f64>]> = lines.iter().map(|l| l.samples).collect();
                let colors: Vec<gdk::RGBA> = lines
                    .iter()
                    .map(|l| rgba(battery_color(&history, l.path)))
                    .collect();
                bound_multi.set_series_colors(&colors);
                bound_multi.set_series_with_gaps(&series);
            }
        }
        bound_spark.widget().set_visible(!several);
        bound_multi.widget().set_visible(several);
    });

    GraphRow { row, spark, multi }
}

/// The battery legend (#1667): one line per battery, `● name  57%  8.5 W`, the
/// dot in its line colour and the readings its own in the Charge and
/// Discharge graphs (blank where it has no line), under the two graphs, so it
/// keys both. The readings stand here rather than beside the graphs with
/// several batteries ([`history_text`]). Shown only while there is more than
/// one battery ([`legend`]); one battery draws in the accent colour and needs
/// no key.
///
/// `history` is injected so a display test can drive it without registering
/// the `upower` service.
fn legend_row_from(
    history: impl hytte::futures_signals::signal::Signal<Item = BatteryHistory> + 'static,
) -> gtk::ListBoxRow {
    let entries = gtk::Grid::new();
    entries.set_column_spacing(12);
    entries.set_row_spacing(2);
    entries.set_margin_start(crate::scale::scale(88));
    entries.set_margin_top(4);
    entries.set_margin_bottom(8);

    // A non-interactive `ListBoxRow`, for `graph_row`'s reason: inside the
    // group's boxed list, under the graphs it keys.
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_child(Some(&entries));
    row.set_visible(false);

    // The entries are rebuilt only when what they show changes.
    let shown: RefCell<Vec<LegendEntry>> = RefCell::default();
    bind(history, &row, move |row, history| {
        let wanted = legend(&history);
        row.set_visible(!wanted.is_empty());
        if *shown.borrow() == wanted {
            return;
        }
        while let Some(child) = entries.first_child() {
            entries.remove(&child);
        }
        for (line, entry) in (0..).zip(&wanted) {
            legend_entry(&entries, line, entry);
        }
        *shown.borrow_mut() = wanted;
    });
    row
}

/// One battery's line of the legend, at `line` of `grid`: a dot in its
/// colour, its name, and its reading in each graph. The name and readings are
/// plain text (the name comes from `UPower`, #753's rule); only the dot, whose
/// markup is this function's own, is markup. An unusually long name is capped
/// at 16 characters wide and cut with an ellipsis, so it does not widen the
/// drawer, and reads whole in its tooltip.
fn legend_entry(grid: &gtk::Grid, line: i32, entry: &LegendEntry) {
    let [r, g, b] = entry.color;
    let swatch = gtk::Label::new(None);
    swatch.set_markup(&format!(
        "<span foreground=\"#{r:02x}{g:02x}{b:02x}\">\u{25cf}</span>"
    ));
    grid.attach(&swatch, 0, line, 1, 1);
    let name = gtk::Label::new(Some(&entry.name));
    name.add_css_class("ts-stat-value");
    name.set_xalign(0.0);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    // Without a cap the label asks for its whole text as its natural width, so
    // an unusually long name would widen the drawer despite the ellipsis
    // (that only lets it shrink).
    name.set_max_width_chars(16);
    name.set_tooltip_text(Some(&entry.name));
    grid.attach(&name, 1, line, 1, 1);
    for (column, reading) in [(2, &entry.charge), (3, &entry.rate)] {
        let label = gtk::Label::new(reading.as_deref());
        label.add_css_class("ts-stat-value");
        label.set_xalign(1.0);
        grid.attach(&label, column, line, 1, 1);
    }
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

    use super::{
        BATTERY_PALETTE, Graph, LegendEntry, Line, battery_color, battery_name, history_text,
        legend, reach,
    };

    /// A gapless series, as the history carries it.
    fn some(values: &[f64]) -> Vec<Option<f64>> {
        values.iter().copied().map(Some).collect()
    }

    fn trace(path: &str, charge: &[f64], rate: &[f64], rate_now: Option<f64>) -> BatteryTrace {
        BatteryTrace {
            path: path.to_owned(),
            native_path: None,
            charge: some(charge),
            rate: some(rate),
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
                trace("/bat0", &[50.0, 49.0], &[8.0, 1.5], Some(8.0)),
                trace("/bat1", &[90.0, 90.0], &[], None),
                trace("/bat2", &[], &[0.0, 2.0], None),
            ],
            span: Duration::from_mins(30),
        };
        assert_eq!(
            Graph::Charge.lines(&history),
            vec![
                Line {
                    path: "/bat0",
                    samples: &[Some(50.0), Some(49.0)],
                    now: 49.0
                },
                Line {
                    path: "/bat1",
                    samples: &[Some(90.0), Some(90.0)],
                    now: 90.0
                },
            ]
        );
        assert_eq!(
            Graph::Discharge.lines(&history),
            vec![
                Line {
                    path: "/bat0",
                    samples: &[Some(8.0), Some(1.5)],
                    now: 8.0
                },
                Line {
                    path: "/bat2",
                    samples: &[Some(0.0), Some(2.0)],
                    now: 2.0
                },
            ],
            "a battery with no rate history draws no discharge line"
        );
        assert!(Graph::Charge.lines(&BatteryHistory::default()).is_empty());
    }

    /// A gap is no reading: the value column reads the newest bucket that has
    /// one, the range skips the gaps, and a series of gaps alone is no line.
    #[test]
    fn the_text_skips_the_gaps() {
        let history = BatteryHistory {
            batteries: vec![BatteryTrace {
                path: "/bat0".to_owned(),
                native_path: None,
                charge: vec![Some(90.0), None, Some(60.0), None],
                rate: vec![None, None, None, None],
                rate_now: Some(0.0),
            }],
            span: Duration::from_hours(1),
        };
        let lines = Graph::Charge.lines(&history);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].now, 60.0, "the newest bucket with a value");
        assert_eq!(
            history_text(Graph::Charge, &lines, history.span, false),
            (
                "60%".to_owned(),
                "min 60% \u{00b7} max 90% \u{00b7} last 1 h".to_owned()
            )
        );
        assert!(Graph::Discharge.lines(&history).is_empty());
    }

    /// **With several batteries the readings stand in the legend (#1720
    /// re-review, LOW-3).** The value column beside each graph is empty, and
    /// the legend names every battery with its reading in each graph, blank
    /// where it has no line: so a graph only one battery has a series for
    /// still says whose reading it is (#1720 review, NIT), and nothing beside
    /// the graphs grows with the names. One battery's reading stands beside
    /// its graph, with no legend.
    ///
    /// **Falsified** by leaving the readings in the value column (the column
    /// reads `57%`, or a line per battery), or by leaving them out of the
    /// legend.
    #[test]
    fn with_several_batteries_the_legend_carries_the_readings() {
        let named = |path: &str, native: &str, charge: &[f64], rate: &[f64]| BatteryTrace {
            native_path: Some(native.to_owned()),
            ..trace(path, charge, rate, None)
        };
        let two = BatteryHistory {
            batteries: vec![
                named(BAT1, "cw2015-battery", &[80.0, 80.0], &[8.0, 8.5]),
                named(BAT0, "BAT0", &[57.0, 57.0], &[]),
            ],
            span: Duration::from_mins(30),
        };
        let text = |graph: Graph, history: &BatteryHistory| {
            let several = history.batteries.len() > 1;
            history_text(graph, &graph.lines(history), history.span, several).0
        };
        assert_eq!(text(Graph::Charge, &two), "");
        assert_eq!(text(Graph::Discharge, &two), "", "one line, two batteries");
        assert_eq!(
            legend(&two),
            [
                LegendEntry {
                    name: "BAT0".to_owned(),
                    color: battery_color(&two, BAT0),
                    charge: Some("57%".to_owned()),
                    rate: None,
                },
                LegendEntry {
                    name: "cw2015-battery".to_owned(),
                    color: battery_color(&two, BAT1),
                    charge: Some("80%".to_owned()),
                    rate: Some("8.5 W".to_owned()),
                },
            ]
        );
        let one = BatteryHistory {
            batteries: vec![named(BAT1, "cw2015-battery", &[80.0, 80.0], &[8.0, 8.5])],
            span: Duration::from_mins(30),
        };
        assert_eq!(text(Graph::Charge, &one), "80%");
        assert_eq!(text(Graph::Discharge, &one), "8.5 W");
        assert!(legend(&one).is_empty());
    }

    /// The lines read in the batteries' path order, the legend's, whatever
    /// order `UPower` listed them in.
    #[test]
    fn the_lines_read_in_path_order() {
        let history = BatteryHistory {
            batteries: vec![
                trace("/bat1", &[80.0, 80.0], &[], None),
                trace("/bat0", &[57.0, 57.0], &[], None),
            ],
            span: Duration::from_mins(30),
        };
        let paths: Vec<&str> = Graph::Charge
            .lines(&history)
            .iter()
            .map(|line| line.path)
            .collect();
        assert_eq!(paths, ["/bat0", "/bat1"]);
    }

    /// One battery's reading now, then min, max and reach over every line and
    /// every reading; with several batteries the range alone.
    ///
    /// **Falsified** by reading the discharge's value column off the newest
    /// bucket (it then reads 1.6 W, a fifth of the draw, three minutes after
    /// an unplug).
    #[test]
    fn the_text_names_the_reading_now_and_the_range() {
        let one = Line {
            path: "/bat0",
            samples: &[Some(80.0), Some(61.4), Some(57.2)],
            now: 57.2,
        };
        assert_eq!(
            history_text(Graph::Charge, &[one], Duration::from_hours(24), false),
            (
                "57%".to_owned(),
                "min 57% \u{00b7} max 80% \u{00b7} last 24 h".to_owned()
            )
        );
        let first = Line {
            path: "/bat0",
            samples: &[Some(8.5), Some(4.0), Some(6.0)],
            now: 6.0,
        };
        let other = Line {
            path: "/bat1",
            samples: &[Some(0.0), Some(3.25), Some(11.0)],
            now: 11.0,
        };
        assert_eq!(
            history_text(
                Graph::Discharge,
                &[first, other],
                Duration::from_mins(45),
                true
            ),
            (
                String::new(),
                "min 0.0 W \u{00b7} max 11.0 W \u{00b7} last 45 min".to_owned()
            )
        );
        // Three minutes after an unplug at 8 W: the last bucket is 8 × 180 /
        // 900 = 1.6 W, the draw now is 8 W, and the range covers it.
        let history = BatteryHistory {
            batteries: vec![trace("/bat0", &[], &[0.0, 0.0, 1.6], Some(8.0))],
            span: Duration::from_mins(45),
        };
        assert_eq!(
            history_text(
                Graph::Discharge,
                &Graph::Discharge.lines(&history),
                history.span,
                false
            ),
            (
                "8.0 W".to_owned(),
                "min 0.0 W \u{00b7} max 8.0 W \u{00b7} last 45 min".to_owned()
            )
        );
        assert_eq!(
            history_text(Graph::Charge, &[], Duration::ZERO, false),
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

    const BAT0: &str = "/org/freedesktop/UPower/devices/battery_BAT0";
    const BAT1: &str = "/org/freedesktop/UPower/devices/battery_BAT1";
    const BAT2: &str = "/org/freedesktop/UPower/devices/battery_BAT2";

    /// **Colour keying (#1667).** A battery's colour is the same whichever
    /// order `UPower` lists the batteries in, and different for different
    /// batteries.
    ///
    /// **Falsified** by keying the colour by the battery's position in the
    /// history (the flipped order swaps the colours).
    #[test]
    fn a_batterys_colour_ignores_the_listing_order() {
        let (forward, flipped) = (batteries(&[BAT0, BAT1]), batteries(&[BAT1, BAT0]));
        for path in [BAT0, BAT1] {
            assert_eq!(
                battery_color(&forward, path),
                battery_color(&flipped, path),
                "{path} changed colour when the order flipped"
            );
        }
        assert_ne!(battery_color(&forward, BAT0), battery_color(&forward, BAT1));
        assert_eq!(battery_color(&forward, BAT0), BATTERY_PALETTE[0]);
        assert_eq!(battery_color(&forward, BAT1), BATTERY_PALETTE[1]);
    }

    /// `paths` as batteries, each with a line to draw.
    fn batteries(paths: &[&str]) -> BatteryHistory {
        BatteryHistory {
            batteries: paths
                .iter()
                .map(|p| trace(p, &[50.0, 50.0], &[1.0, 1.0], None))
                .collect(),
            span: Duration::from_mins(30),
        }
    }

    /// The palette slot of each of `paths` among those batteries.
    fn slots(paths: &[&str]) -> Vec<usize> {
        let history = batteries(paths);
        paths
            .iter()
            .map(|path| {
                let color = battery_color(&history, path);
                BATTERY_PALETTE
                    .iter()
                    .position(|c| *c == color)
                    .expect("a palette colour")
            })
            .collect()
    }

    /// **A colour is a key, not a rank (#1720 review, LOW-2).** A battery's
    /// slot is the number its kernel name ends in, so pulling `BAT0` leaves
    /// `BAT1` and `BAT2` on their colours rather than shifting them down one.
    /// A name that ends in no number ranks among those that end in none, and
    /// two batteries that want one slot are told apart in path order, the
    /// numbered ones first. With every slot taken, a battery shares the one it
    /// wants. A battery moved off the slot it wants is the one that can move
    /// again when another is pulled (#1720 re-review, NIT).
    ///
    /// **Falsified** by ranking every battery by path (pulling `BAT0` turns
    /// `BAT1` blue), by letting two batteries share a slot while another is
    /// free, or by sharing slot 0 rather than the wanted one when the palette
    /// is full.
    #[test]
    fn a_batterys_colour_survives_another_being_pulled() {
        assert_eq!(slots(&[BAT0, BAT1, BAT2]), [0, 1, 2]);
        assert_eq!(slots(&[BAT1, BAT2]), [1, 2], "BAT0 pulled");
        assert_eq!(slots(&[BAT0, BAT2]), [0, 2], "BAT1 pulled");
        let devices = "/org/freedesktop/UPower/devices";
        let (cmb0, bat3, bat4) = (
            format!("{devices}/battery_CMB0"),
            format!("{devices}/battery_BAT3"),
            format!("{devices}/battery_BAT4"),
        );
        let (cw, other) = (
            format!("{devices}/battery_cw2015_battery"),
            format!("{devices}/battery_slice"),
        );
        let (cmb0, bat3, bat4, cw, other) = (
            cmb0.as_str(),
            bat3.as_str(),
            bat4.as_str(),
            cw.as_str(),
            other.as_str(),
        );
        assert_eq!(slots(&[BAT0, bat4]), [0, 1], "BAT4 wraps onto BAT0's slot");
        assert_eq!(
            slots(&[BAT0, cmb0]),
            [0, 1],
            "CMB0 after BAT0 in path order"
        );
        assert_eq!(slots(&[BAT1, cw]), [1, 0], "a name with no number ranks");
        assert_eq!(slots(&[cw, other, BAT0]), [1, 2, 0], "numbered first");
        assert_eq!(
            slots(&[BAT0, BAT1, BAT2, bat3, bat4]),
            [0, 1, 2, 3, 0],
            "five batteries: one slot is shared"
        );
        let bat5 = format!("{devices}/battery_BAT5");
        assert_eq!(
            slots(&[BAT0, BAT1, BAT2, bat3, bat5.as_str()]),
            [0, 1, 2, 3, 1],
            "a full palette: BAT5 shares the slot its name wants, not the first"
        );
        // The documented exception: a battery moved off the slot it wants
        // moves again when the batteries around it change.
        assert_eq!(slots(&[BAT0, BAT1, bat4]), [0, 1, 2]);
        assert_eq!(
            slots(&[BAT0, bat4]),
            [0, 1],
            "BAT1 pulled: BAT4 takes its slot"
        );
    }

    /// The legend names each battery by the kernel's name in its device path,
    /// in its colour, in path order; one battery has no legend.
    ///
    /// **Falsified** by a legend for one battery.
    #[test]
    fn the_legend_keys_several_batteries_and_not_one() {
        let one = BatteryHistory {
            batteries: vec![trace(BAT0, &[50.0, 50.0], &[], None)],
            span: Duration::from_mins(30),
        };
        assert!(legend(&one).is_empty());
        let two = BatteryHistory {
            batteries: vec![
                trace(BAT1, &[80.0, 80.0], &[], None),
                trace(BAT0, &[], &[2.0, 2.0], None),
            ],
            span: Duration::from_mins(30),
        };
        let keys: Vec<(String, [u8; 3])> = legend(&two)
            .into_iter()
            .map(|entry| (entry.name, entry.color))
            .collect();
        assert_eq!(
            keys,
            [
                ("BAT0".to_owned(), battery_color(&two, BAT0)),
                ("BAT1".to_owned(), battery_color(&two, BAT1)),
            ]
        );
    }

    /// The name is the kernel's, `UPower`'s `NativePath` (#1720 review, NIT):
    /// `cw2015-battery` reads `cw2015-battery`, not the device path's
    /// `cw2015_battery`. Without one, or with an empty one, it is the device
    /// path's last part without `UPower`'s `battery_` prefix, and any other
    /// path is named by its last part.
    ///
    /// **Falsified** by naming a battery by its device path alone (the first
    /// case reads `cw2015_battery`).
    #[test]
    fn a_battery_is_named_by_its_kernel_name() {
        let named = |path: &str, native: Option<&str>| BatteryTrace {
            native_path: native.map(str::to_owned),
            ..trace(path, &[50.0], &[], None)
        };
        let cw = "/org/freedesktop/UPower/devices/battery_cw2015_battery";
        let name = |path, native| battery_name(&named(path, native)).to_owned();
        assert_eq!(name(cw, Some("cw2015-battery")), "cw2015-battery");
        assert_eq!(name(cw, None), "cw2015_battery");
        assert_eq!(name(BAT0, Some("")), "BAT0");
        assert_eq!(name(BAT0, Some("/sys/class/power_supply/BAT0")), "BAT0");
        assert_eq!(
            name("/org/freedesktop/UPower/devices/battery_CMB1", None),
            "CMB1"
        );
        assert_eq!(
            name("/org/freedesktop/UPower/devices/ups_hiddev0", None),
            "ups_hiddev0"
        );
        assert_eq!(
            name("/org/freedesktop/UPower/devices/battery_", None),
            "battery_"
        );
        assert_eq!(name("bat0", None), "bat0");
    }

    /// The colour slot reads the same name: a battery whose `NativePath`
    /// ends in a number takes that slot whatever its device path says.
    #[test]
    fn the_colour_reads_the_kernel_name() {
        let history = BatteryHistory {
            batteries: vec![
                trace(BAT0, &[50.0, 50.0], &[], None),
                BatteryTrace {
                    native_path: Some("BAT2".to_owned()),
                    ..trace(
                        "/org/freedesktop/UPower/devices/battery_x",
                        &[50.0],
                        &[],
                        None,
                    )
                },
            ],
            span: Duration::from_mins(30),
        };
        assert_eq!(
            battery_color(&history, "/org/freedesktop/UPower/devices/battery_x"),
            BATTERY_PALETTE[2]
        );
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

    use super::{
        Columns, Graph, battery_color, graph_row, history_row_from, legend_row_from, rgba,
    };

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
            native_path: None,
            charge: vec![Some(charge); 12],
            rate: vec![Some(0.0); 12],
            rate_now: Some(0.0),
        }
    }

    const BAT0: &str = "/org/freedesktop/UPower/devices/battery_BAT0";
    const BAT1: &str = "/org/freedesktop/UPower/devices/battery_BAT1";

    /// Every label's text and markup under `widget`, depth first.
    fn markups(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            markups(&c, out);
            child = c.next_sibling();
        }
    }

    /// **The legend (#1667).** With two batteries the legend is shown, naming
    /// each in path order with a dot in its line colour and its reading in
    /// each graph (#1720 re-review, LOW-3); with one it is hidden, and so it
    /// is with none.
    ///
    /// **Falsified** by showing the legend for one battery.
    #[gtk::test]
    fn the_legend_shows_for_two_batteries_and_not_one() {
        adw::init().expect("libadwaita init");
        let history = Mutable::new(BatteryHistory::default());
        let row = legend_row_from(history.signal_cloned());
        pump();
        assert!(!row.is_visible(), "no battery: no legend");

        history.set(BatteryHistory {
            batteries: vec![battery(BAT0, 57.0)],
            span: Duration::from_hours(3),
        });
        pump();
        assert!(!row.is_visible(), "one battery: no legend");

        // Listed BAT1 first: the legend still reads in path order.
        let two = BatteryHistory {
            batteries: vec![battery(BAT1, 80.0), battery(BAT0, 57.0)],
            span: Duration::from_hours(3),
        };
        history.set(two.clone());
        pump();
        assert!(row.is_visible(), "two batteries: a legend");
        let mut labels = Vec::new();
        markups(row.upcast_ref(), &mut labels);
        let hex = |path| {
            let [r, g, b] = battery_color(&two, path);
            format!("<span foreground=\"#{r:02x}{g:02x}{b:02x}\">\u{25cf}</span>")
        };
        assert_eq!(
            labels,
            [
                hex(BAT0),
                "BAT0".to_owned(),
                "57%".to_owned(),
                "0.0 W".to_owned(),
                hex(BAT1),
                "BAT1".to_owned(),
                "80%".to_owned(),
                "0.0 W".to_owned()
            ]
        );

        history.set(BatteryHistory {
            batteries: vec![battery(BAT1, 80.0)],
            span: Duration::from_hours(3),
        });
        pump();
        assert!(!row.is_visible(), "back to one battery: hidden again");
    }

    /// **One colour per battery, in both graphs (#1667).** `BAT0` has no rate
    /// history: the Discharge graph has one line, `BAT1`'s, which is still the
    /// multi-line graph in `BAT1`'s own colour, the colour `BAT1` has in the
    /// Charge graph, rather than the accent colour.
    ///
    /// **Falsified** by choosing the single-line graph by the number of lines
    /// rather than of batteries (the Discharge graph draws the accent line), or
    /// by colouring the lines by their position in the graph (`BAT1` is line 0
    /// in one graph and line 1 in the other).
    #[gtk::test]
    fn a_battery_keeps_its_colour_across_both_graphs() {
        adw::init().expect("libadwaita init");
        let history = BatteryHistory {
            batteries: vec![
                battery(BAT1, 80.0),
                BatteryTrace {
                    rate: Vec::new(),
                    rate_now: None,
                    ..battery(BAT0, 57.0)
                },
            ],
            span: Duration::from_hours(3),
        };
        let charge = graph_row(
            Graph::Charge,
            Mutable::new(history.clone()).signal_cloned(),
            &Columns::new(),
        );
        let discharge = graph_row(
            Graph::Discharge,
            Mutable::new(history.clone()).signal_cloned(),
            &Columns::new(),
        );
        pump();
        assert!(discharge.multi.widget().is_visible());
        assert!(!discharge.spark.widget().is_visible());
        let (c0, c1) = (
            rgba(battery_color(&history, BAT0)),
            rgba(battery_color(&history, BAT1)),
        );
        assert_ne!(c0, c1);
        assert_eq!(charge.multi.series_colors(), [c0, c1]);
        assert_eq!(discharge.multi.series_colors(), [c1]);
    }

    /// **Gaps reach the widget (#1667).** A gap in a series is a gap in the
    /// graph's ring, for one battery's line and for several, and a second
    /// battery's leading gaps (its own start) are kept, not filled.
    ///
    /// **Falsified** by handing the widget `set_samples`/`set_series` with the
    /// gaps filled in.
    #[gtk::test]
    fn the_gaps_reach_the_graphs() {
        adw::init().expect("libadwaita init");
        let gapped = vec![Some(90.0), None, None, Some(60.0)];
        let one = BatteryHistory {
            batteries: vec![BatteryTrace {
                charge: gapped.clone(),
                ..battery(BAT0, 0.0)
            }],
            span: Duration::from_hours(1),
        };
        let parts = graph_row(
            Graph::Charge,
            Mutable::new(one).signal_cloned(),
            &Columns::new(),
        );
        pump();
        assert_eq!(parts.spark.samples(), gapped);

        let late = vec![None, None, Some(80.0), Some(80.0)];
        let two = BatteryHistory {
            batteries: vec![
                BatteryTrace {
                    charge: gapped.clone(),
                    ..battery(BAT0, 0.0)
                },
                BatteryTrace {
                    charge: late.clone(),
                    ..battery(BAT1, 0.0)
                },
            ],
            span: Duration::from_hours(1),
        };
        let parts = graph_row(
            Graph::Charge,
            Mutable::new(two).signal_cloned(),
            &Columns::new(),
        );
        pump();
        assert_eq!(parts.multi.series(), [gapped, late]);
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
                &Columns::new(),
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
                native_path: None,
                charge: vec![Some(57.0); 12],
                rate: vec![Some(0.0), Some(0.0), Some(1.6)],
                rate_now: Some(8.0),
            }],
            span: Duration::from_mins(45),
        });
        let row = history_row_from(Graph::Discharge, history.signal_cloned(), &Columns::new());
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
        let row = history_row_from(Graph::Charge, history.signal_cloned(), &Columns::new());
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
        assert_eq!(
            labels,
            ["Charge", "", "min 57% \u{00b7} max 80% \u{00b7} last 3 h"],
            "two batteries: the readings stand in the legend"
        );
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
                native_path: None,
                charge: vec![Some(57.0); 12],
                rate: Vec::new(),
                rate_now: None,
            }],
            span: Duration::from_hours(3),
        });
        let charge = history_row_from(Graph::Charge, history.signal_cloned(), &Columns::new());
        let discharge =
            history_row_from(Graph::Discharge, history.signal_cloned(), &Columns::new());
        pump();
        assert!(charge.is_visible());
        assert!(!discharge.is_visible());
    }

    /// The allocated `(width, height)` of the Charge and the Discharge graph
    /// (whichever of each row's two is shown), with the legend under them, as
    /// the drawer mounts them: in one list, sharing one [`Columns`], in a
    /// window 640 px wide, so that no row's minimum decides the width in any
    /// font: with no fonts at all (the CI sandbox has none) every glyph is a
    /// box, and the legend's minimum alone is some 424 px.
    ///
    /// The graphs' own stylesheet floors (`.hytte-sparkline` 1.846em,
    /// `.hytte-multi-sparkline` 4em) are set to 0 inside this window, by a
    /// provider above every other: whether a test before this one installed
    /// the shipped stylesheets on the display (several do, for the whole
    /// process) must not change what this measures, which is what the row's
    /// own content makes of the graphs.
    fn graph_sizes(batteries: Vec<BatteryTrace>) -> ((i32, i32), (i32, i32)) {
        let floors = gtk::CssProvider::new();
        floors.load_from_string(
            ".ts-graph-geometry .hytte-sparkline, \
             .ts-graph-geometry .hytte-multi-sparkline { min-height: 0; }",
        );
        let display = gtk::gdk::Display::default().expect("a display");
        gtk::style_context_add_provider_for_display(
            &display,
            &floors,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 100,
        );
        let history = Mutable::new(BatteryHistory {
            batteries,
            span: Duration::from_hours(3),
        });
        let columns = Columns::new();
        let charge = graph_row(Graph::Charge, history.signal_cloned(), &columns);
        let discharge = graph_row(Graph::Discharge, history.signal_cloned(), &columns);
        let list = gtk::ListBox::new();
        list.append(&charge.row);
        list.append(&discharge.row);
        list.append(&legend_row_from(history.signal_cloned()));
        let window = gtk::Window::new();
        window.add_css_class("ts-graph-geometry");
        window.set_default_size(640, -1);
        window.set_child(Some(&list));
        window.present();
        let shown = |row: &super::GraphRow| {
            if row.multi.widget().is_visible() {
                row.multi.widget().clone()
            } else {
                row.spark.widget().clone()
            }
        };
        // Until both graphs have an allocation, then a few frames more for it
        // to settle.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while [shown(&charge), shown(&discharge)]
            .iter()
            .any(|graph| graph.width() == 0)
            && std::time::Instant::now() < deadline
        {
            pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..40 {
            pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        let size = |graph: gtk::DrawingArea| (graph.width(), graph.height());
        let sizes = (size(shown(&charge)), size(shown(&discharge)));
        window.destroy();
        gtk::style_context_remove_provider_for_display(&display, &floors);
        sizes
    }

    /// **Both graphs keep one size, whatever the batteries (#1720
    /// re-review, LOW-3).** One battery; `BAT0` and `BAT1`; `BAT0` and the
    /// long `cw2015-battery`; three batteries: in each, the Charge and the
    /// Discharge graph have the same width and height, and the same as with
    /// one battery, though only some of the batteries have a rate history.
    /// Naming each reading in the value column made the Charge graph two or
    /// three lines tall and as narrow as the longest name left it.
    ///
    /// Measured under the graphs' stylesheet floors set to 0 ([`graph_sizes`]):
    /// on glass one battery's single line is 1.846em tall and several
    /// batteries' multi-line graph 4em, the shipped stylesheet's heights for
    /// the two widgets, so the height changes once, from one battery to two,
    /// by design. What this pins is that nothing beside the graphs changes
    /// them.
    ///
    /// **Falsified** by putting the readings back in the value column, one per
    /// line (the Charge graph is taller than the Discharge graph beside
    /// it), and, with no fonts, by dropping the name column's `SizeGroup`.
    #[gtk::test]
    fn the_graphs_keep_one_size_whatever_the_batteries() {
        adw::init().expect("libadwaita init");
        let named = |path: &str, native: &str, charge: f64, rate: Option<f64>| BatteryTrace {
            path: path.to_owned(),
            native_path: Some(native.to_owned()),
            charge: vec![Some(charge); 12],
            rate: rate.map_or_else(Vec::new, |rate| vec![Some(rate); 12]),
            rate_now: rate,
        };
        let devices = "/org/freedesktop/UPower/devices";
        let (b2, cw) = (
            format!("{devices}/battery_BAT2"),
            format!("{devices}/battery_cw2015_battery"),
        );
        let cases = [
            ("one battery", vec![named(BAT0, "BAT0", 57.0, Some(8.5))]),
            (
                "BAT0 + BAT1",
                vec![
                    named(BAT0, "BAT0", 57.0, None),
                    named(BAT1, "BAT1", 80.0, Some(10.5)),
                ],
            ),
            (
                "BAT0 + cw2015-battery",
                vec![
                    named(BAT0, "BAT0", 57.0, None),
                    named(&cw, "cw2015-battery", 100.0, Some(10.5)),
                ],
            ),
            (
                "three batteries",
                vec![
                    named(BAT0, "BAT0", 57.0, Some(4.2)),
                    named(BAT1, "BAT1", 80.0, None),
                    named(&b2, "BAT2", 100.0, None),
                ],
            ),
        ];
        let mut one = None;
        for (what, batteries) in cases {
            let (charge, discharge) = graph_sizes(batteries);
            assert!(charge.0 > 0 && charge.1 > 0, "{what}: {charge:?}");
            assert_eq!(charge, discharge, "{what}: Charge against Discharge");
            let first = *one.get_or_insert(charge);
            assert_eq!(charge, first, "{what} against one battery");
        }
    }

    /// The Battery section's natural width, as the drawer's column asks for
    /// it: the three rows in one list, measured with no window and no default
    /// size to hide a widening (#1720 final re-check, LOW-1).
    fn natural_width(batteries: Vec<BatteryTrace>) -> i32 {
        let history = Mutable::new(BatteryHistory {
            batteries,
            span: Duration::from_hours(3),
        });
        let columns = Columns::new();
        let list = gtk::ListBox::new();
        list.append(&graph_row(Graph::Charge, history.signal_cloned(), &columns).row);
        list.append(&graph_row(Graph::Discharge, history.signal_cloned(), &columns).row);
        list.append(&legend_row_from(history.signal_cloned()));
        pump();
        list.measure(gtk::Orientation::Horizontal, -1).1
    }

    /// **A long battery name does not widen the drawer (#1720 final
    /// re-check, LOW-1).** A 30-character name leaves the Battery section's
    /// natural width what `BAT0` and `BAT1` give it, not wider by the name.
    ///
    /// **Falsified** by removing the legend name's `set_max_width_chars`.
    #[gtk::test]
    fn a_long_battery_name_does_not_widen_the_section() {
        adw::init().expect("libadwaita init");
        let named = |path: &str, native: &str, charge: f64| BatteryTrace {
            native_path: Some(native.to_owned()),
            ..battery(path, charge)
        };
        let long = "a-very-long-battery-name-30-ch";
        assert_eq!(long.len(), 30);
        let with = |name: &str| {
            natural_width(vec![
                named(BAT0, "BAT0", 57.0),
                named("/org/freedesktop/UPower/devices/battery_x", name, 80.0),
            ])
        };
        let short = natural_width(vec![named(BAT0, "BAT0", 57.0), named(BAT1, "BAT1", 80.0)]);
        assert!(short > 0, "{short}");
        // The cap is on the name, so a name past it asks for no more than one
        // at it (a 16-character name is the widest the legend ever asks for,
        // which is a little wider than `BAT1`).
        let capped = with("0123456789abcdef");
        assert_eq!(
            with(long),
            capped,
            "a 30-character name widened the section"
        );
        assert_eq!(with(&long.repeat(3)), capped, "a 90-character name did");
        assert!(capped < short + 60, "{capped} against {short}");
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

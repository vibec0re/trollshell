//! Drawer panel showing notification history grouped per app, plus a
//! Do-Not-Disturb toggle that suppresses future toasts.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use hytte::adw::{self, prelude::*};
use hytte::futures_signals::map_ref;
use hytte::futures_signals::signal::Signal;
use hytte::gtk;
use hytte::prelude::*;
use hytte::services::{dnd, notifications, notifications_mute};

use crate::components::format::truncate_for_row;
use crate::components::layout::{finish_page, page_box};
use crate::components::{markup, notif_actions};

pub fn panel_notifications() -> gtk::Widget {
    let column = page_box();

    // Do-Not-Disturb toggle. When on, non-critical toasts are suppressed;
    // history below still records every notification.
    let dnd_group = adw::PreferencesGroup::new();
    let dnd_row = adw::ActionRow::builder()
        .title("Do Not Disturb")
        .subtitle("Suppress toast popups; history still records.")
        .build();
    let dnd_switch = gtk::Switch::new();
    dnd_switch.set_valign(gtk::Align::Center);
    bind_two_way(dnd::enabled(), &dnd_switch, gtk::Switch::set_active, |w| {
        w.connect_active_notify(|sw| dnd::set_enabled(sw.is_active()))
    });
    dnd_row.add_suffix(&dnd_switch);
    dnd_row.set_activatable_widget(Some(&dnd_switch));
    dnd_group.add(&dnd_row);
    column.append(&dnd_group);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header.set_margin_top(6);
    header.set_margin_bottom(6);
    let title = gtk::Label::new(Some("History"));
    title.add_css_class("ts-popup-headline");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    header.append(&title);
    let clear_btn = gtk::Button::with_label("Clear all");
    clear_btn.add_css_class("ts-notif-clear-btn");
    clear_btn.connect_clicked(|_| notifications::clear_history());
    header.append(&clear_btn);
    column.append(&header);

    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_hscrollbar_policy(gtk::PolicyType::Never);
    scrolled.set_vscrollbar_policy(gtk::PolicyType::Automatic);
    scrolled.set_vexpand(true);
    // Design-baseline px, routed through `scale()` so this floor tracks font
    // size / text-scaling too (#708) — unlike the two `set_max_content_height`
    // siblings above, this is a *minimum*, so leaving it raw was the more
    // annoying bypass: at large text scale it can force the history list
    // taller than its content actually needs.
    scrolled.set_min_content_height(crate::scale::scale(380));
    scrolled.add_css_class("ts-notif-history");

    // Group entries by app_name into per-app AdwExpanderRows. Each app row's
    // mute switch controls notifications_mute for future TOASTS only —
    // history always records.
    let groups_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
    scrolled.set_child(Some(&groups_box));
    column.append(&scrolled);

    // Track the per-app ExpanderRows from the previous bind emission so we can
    // restore each row's `is_expanded()` state across the clear+rebuild —
    // otherwise an arriving notification collapses every open app row.
    let current_rows: Rc<RefCell<HashMap<String, adw::ExpanderRow>>> =
        Rc::new(RefCell::new(HashMap::new()));
    let combined = map_ref! {
        let entries = notifications::history(),
        let muted = notifications_mute::muted_apps() => {
            (entries.clone(), muted.clone())
        }
    };
    bind_history_groups(&groups_box, combined, &current_rows);

    finish_page(&column)
}

/// Rebuild the per-app history groups inside `groups_box` from `signal`,
/// tracking the live `adw::ExpanderRow`s in `current_rows` so each row's
/// expanded state survives the clear+rebuild.
///
/// Split out of [`panel_notifications`] so this `bind` call site's `WeakRef`
/// contract (#224, `hytte-reactive/src/bind.rs:16-22`) can be driven with a
/// synthetic signal in tests, the same extraction #772 made for
/// `bind_device_groups`. The builder reads `notifications::history()` and
/// `notifications_mute::muted_apps()` inline, both of which `.expect()`
/// without a registered `Registry` (#831).
fn bind_history_groups<S>(
    groups_box: &gtk::Box,
    signal: S,
    current_rows: &Rc<RefCell<HashMap<String, adw::ExpanderRow>>>,
) where
    S: Signal<Item = (Vec<notifications::HistoryEntry>, HashSet<String>)> + 'static,
{
    let current_rows = current_rows.clone();
    bind(signal, groups_box, move |groups_box, (entries, muted)| {
        // Stash prior expand-state keyed by app_name before teardown.
        let prior_expanded: HashMap<String, bool> = current_rows
            .borrow()
            .iter()
            .map(|(name, row)| (name.clone(), row.is_expanded()))
            .collect();
        current_rows.borrow_mut().clear();
        while let Some(child) = groups_box.first_child() {
            groups_box.remove(&child);
        }
        if entries.is_empty() {
            let group = adw::PreferencesGroup::new();
            let empty = adw::ActionRow::builder().title("No notifications").build();
            group.add(&empty);
            groups_box.append(&group);
            return;
        }
        // Group entries by app_name, preserving newest-first ordering by
        // walking entries (already newest-first) and pushing into per-app
        // Vec<&HistoryEntry> on first sighting.
        let mut order: Vec<String> = Vec::new();
        let mut buckets: HashMap<String, Vec<&notifications::HistoryEntry>> = HashMap::new();
        for entry in &entries {
            // freedesktop spec allows empty `app_name`; substitute "Unknown"
            // so we don't render a blank ExpanderRow or persist "" to the
            // muted-apps file when the user toggles its switch.
            let key = if entry.app_name.trim().is_empty() {
                "Unknown".to_string()
            } else {
                entry.app_name.clone()
            };
            if !buckets.contains_key(&key) {
                order.push(key.clone());
            }
            buckets.entry(key).or_default().push(entry);
        }
        let group = adw::PreferencesGroup::new();
        for app in &order {
            let bucket = buckets.get(app).expect("bucket present for tracked app");
            let row = build_history_app_row(app, bucket, &muted);
            if prior_expanded.get(app).copied().unwrap_or(false) {
                row.set_expanded(true);
            }
            group.add(&row);
            current_rows.borrow_mut().insert(app.clone(), row);
        }
        groups_box.append(&group);
    });
}

/// Build the `AdwExpanderRow` for a single app's history bucket.
fn build_history_app_row(
    app: &str,
    entries: &[&notifications::HistoryEntry],
    muted: &HashSet<String>,
) -> adw::ExpanderRow {
    const MAX_PER_APP: usize = 20;

    let row = build_history_app_row_shell(app, entries);

    // Per-app mute switch.
    let mute_switch = gtk::Switch::new();
    mute_switch.set_valign(gtk::Align::Center);
    mute_switch.set_tooltip_text(Some("Mute toasts from this app"));
    mute_switch.set_active(muted.contains(app));
    let app_for_bind = app.to_string();
    let app_for_handler = app.to_string();
    bind_two_way(
        notifications_mute::muted_apps().map(move |m| m.contains(&app_for_bind)),
        &mute_switch,
        gtk::Switch::set_active,
        move |w| {
            w.connect_active_notify(move |sw| {
                notifications_mute::set_app_muted(&app_for_handler, sw.is_active());
            })
        },
    );
    row.add_suffix(&mute_switch);

    for entry in entries.iter().take(MAX_PER_APP) {
        row.add_row(&build_history_action_row(entry));
    }

    row
}

/// The title/subtitle half of [`build_history_app_row`] — everything except
/// the mute switch (whose `bind_two_way(notifications_mute::muted_apps(), …)`
/// needs a registered `Registry`, per this file's own `pin_tests` doc) and
/// the per-entry rows. Extracted so the colocated `#[gtk::test]` can drive the
/// #1302 title-capping behavior standalone, without registering a service
/// whose `Default` reads the real `~/.config/trollshell` mute file.
fn build_history_app_row_shell(
    app: &str,
    entries: &[&notifications::HistoryEntry],
) -> adw::ExpanderRow {
    let row = adw::ExpanderRow::new();
    // Title and subtitle are both sender text — the `app_name` and the latest
    // `summary` straight off a `Notify` call — and `AdwExpanderRow` parses
    // them as Pango markup by default: `notify-send "Tom & Jerry" x` rendered
    // a blank row, `notify-send "<b>hi</b>" x` a bold one. The spec's summary
    // is plain text, and this daemon advertises no `body-markup`, so markup
    // goes off for the whole row (#753's idiom, `components::markup`) —
    // *before* the title is set: the result is the same either way, but a
    // label handed `Tom & Jerry` while markup is still on logs a Gtk-WARNING
    // for the failed parse, once per row per history rebuild.
    markup::plain_text(&row);
    row.set_title(&truncate_for_row(app));
    // The freedesktop `app_name` is free text sent by whatever is posting
    // notifications — capped (see `truncate_for_row`) rather than letting it
    // push the whole drawer wider (#1302); `title_lines(1)` is a second line
    // of defense. The body (below, unbounded) already wraps by design, so
    // it's left alone.
    row.set_title_lines(1);
    row.set_tooltip_text(Some(app));
    let count = entries.len();
    if let Some(latest) = entries.first() {
        let subtitle = if count == 1 {
            latest.summary.clone()
        } else {
            format!("{} · {} entries", latest.summary, count)
        };
        // Round 3 review, HIGH: the latest entry's `summary` is free text
        // from whatever posted the notification — just as unbounded as
        // `app_name` above, and the same `AdwExpanderRow`-subtitle-is-
        // unboundable finding applies (see `truncate_for_row`'s doc). Capped
        // the same way; the full summary/count is still one hover away.
        row.set_subtitle(&truncate_for_row(&subtitle));
        row.set_subtitle_lines(1);
        row.set_tooltip_text(Some(&format!("{app}\n{subtitle}")));
    }
    row
}

fn build_history_action_row(entry: &notifications::HistoryEntry) -> adw::ActionRow {
    let row = adw::ActionRow::new();
    // Summary (title) and stripped body (subtitle) are sender text, rendered
    // literally — same reason, and same before-the-title order, as
    // `build_history_app_row_shell`'s row: an `&` anywhere blanked the field,
    // a tag was obeyed (#753).
    markup::plain_text(&row);
    row.set_title(&truncate_for_row(&entry.summary));
    // The summary is a single-line freedesktop field with no bound — capped
    // (see `truncate_for_row`) rather than letting it push the whole drawer
    // wider (#1302); `title_lines(1)` is a second line of defense. The body
    // just below is left alone: it already wraps freely (no `subtitle_lines`
    // cap), which is the intended multi-line rendering for a notification
    // body.
    row.set_title_lines(1);
    row.set_tooltip_text(Some(&entry.summary));
    if !entry.body.is_empty() {
        // Round 3 review, HIGH: "the body already wraps freely" is the same
        // fallacy `truncate_for_row`'s own doc debunks — at `for_size = -1`
        // Pango lays the whole string out on one line regardless of wrap
        // mode, so an ordinary sentence (or a single-token URL) still drove
        // the page to the full clamp on arrival. Capped the same way as the
        // title; the full body is still one hover away via the tooltip
        // (merged with the summary already set above, so hovering the row
        // never loses either field).
        row.set_subtitle(&truncate_for_row(&entry.body));
        row.set_subtitle_lines(1);
        row.set_tooltip_text(Some(&format!("{}\n{}", entry.summary, entry.body)));
    }
    if entry.urgency == notifications::Urgency::Critical {
        row.add_css_class("critical");
    }

    // Time stamp on the left side as a prefix (small label).
    let time_label = gtk::Label::new(Some(&fmt_notif_time(entry.dismissed_at)));
    time_label.add_css_class("dim-label");
    time_label.set_valign(gtk::Align::Center);
    row.add_prefix(&time_label);

    // Action buttons (cap at 3 — same as toasts). The reserved `default`
    // action is excluded — it's not meant to render as a button (see
    // `notif_actions`).
    let mut visible = notif_actions::visible_actions(&entry.actions).peekable();
    if visible.peek().is_some() {
        let actions_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        actions_box.set_valign(gtk::Align::Center);
        for action in visible.take(3) {
            let btn = gtk::Button::with_label(&action.label);
            btn.add_css_class("flat");
            let id = entry.id;
            let key = action.key.clone();
            btn.connect_clicked(move |_| {
                notifications::invoke_action(id, &key);
            });
            actions_box.append(&btn);
        }
        row.add_suffix(&actions_box);
    }

    row
}

fn fmt_notif_time(unix_secs: u64) -> String {
    fmt_notif_time_in(unix_secs, &jiff::tz::TimeZone::system())
}

/// `HH:MM` of `unix_secs` in `tz`. Past jiff's range (the second after
/// 9999-12-30T22:00:00Z; chrono read on to `8_210_266_876_799` and panicked
/// beyond that) it reads `--:--`. Unreachable in practice: a row's time is
/// `now()`.
fn fmt_notif_time_in(unix_secs: u64, tz: &jiff::tz::TimeZone) -> String {
    i64::try_from(unix_secs)
        .ok()
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
        .map_or_else(
            || "--:--".to_owned(),
            |t| {
                t.to_zoned_datetime(tz.clone())
                    .strftime("%H:%M")
                    .to_string()
            },
        )
}

#[cfg(test)]
mod time_tests {
    use super::fmt_notif_time_in;
    use jiff::tz::TimeZone;

    #[test]
    fn notification_time_is_the_zones_hh_mm() {
        // 2026-07-22T13:05:09Z.
        let t = 1_784_725_509;
        assert_eq!(fmt_notif_time_in(t, &TimeZone::UTC), "13:05");
        let berlin = TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(fmt_notif_time_in(t, &berlin), "15:05");
        // The epoch, and midnight rolling over in a zone ahead of UTC.
        assert_eq!(fmt_notif_time_in(0, &TimeZone::UTC), "00:00");
        assert_eq!(fmt_notif_time_in(23 * 3600 + 59 * 60, &berlin), "00:59");
        // Winter reading of the same zone: +01:00.
        assert_eq!(fmt_notif_time_in(1_767_268_800, &berlin), "13:00");
        // The last second jiff can name, and the one after it.
        assert_eq!(fmt_notif_time_in(253_402_207_200, &TimeZone::UTC), "22:00");
        assert_eq!(fmt_notif_time_in(253_402_207_201, &TimeZone::UTC), "--:--");
        assert_eq!(fmt_notif_time_in(u64::MAX, &TimeZone::UTC), "--:--");
    }
}

/// #831 regression coverage for this file's widget-pinning `bind` call site,
/// in the shape `panels/connections.rs` established for #772: the apply
/// closure must take the `&gtk::Box` `bind` hands it rather than a strong
/// clone captured from the enclosing scope, or the binding keeps the box
/// alive for its own lifetime and defeats #224's `WeakRef` contract
/// (`hytte-reactive/src/bind.rs:16-22`).
///
/// # Why only the empty emission is driven
///
/// A `HistoryEntry` is trivially constructible (every field is `pub`), so the
/// blocker is not the value — it is one line inside the closure's non-empty
/// arm. [`build_history_app_row`] wires its mute switch with
/// `bind_two_way(notifications_mute::muted_apps(), …)`, and `muted_apps()` is
/// `registry::with(|r| r.get::<NotificationsMuteHandles>().expect(…))`, so a
/// non-empty emission panics with no `Registry` registered.
///
/// Registering one is **not** the cheap fix it looks like: the registry is a
/// `thread_local!`, `#[gtk::test]` funnels every test in this binary onto one
/// shared worker thread (see `widgets/tray.rs`'s `test_monitor`), and
/// `Registry::insert` `debug_assert!`s on a duplicate — so a second test doing
/// the same would abort the binary, and `NotificationsMuteHandles::default()`
/// reads the real `~/.config/trollshell` mute file on the way in. No test in
/// this workspace mutates the shared registry today and this is not the place
/// to start.
///
/// So the bucketing, the `prior_expanded` restore and the `current_rows`
/// insert stay uncovered here, and that is recorded rather than papered over.
/// The cheap seam if it is worth closing later is to lift the pure
/// `entries -> (order, buckets)` grouping into its own function and test it
/// hermetically, with no display server at all; that is a body change this PR
/// deliberately does not make, because its equivalence argument rests on all
/// ten apply bodies moving verbatim.
///
/// The empty branch is still an emission of the same closure into the same
/// widget, which is what both assertions below are about.
#[cfg(all(test, feature = "system-tests"))]
mod pin_tests {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk;
    use hytte::services::notifications::HistoryEntry;

    use super::bind_history_groups;

    type Emission = (Vec<HistoryEntry>, HashSet<String>);

    /// Run the GTK main loop until it has nothing left to dispatch.
    fn pump() {
        while gtk::glib::MainContext::default().iteration(false) {}
    }

    /// Anti-vacuity guard for the pin test below: the binding must actually
    /// apply, or "the widget died" would prove nothing about the closure.
    #[gtk::test]
    fn history_groups_binding_applies_a_value() {
        adw::init().expect("libadwaita init");
        let groups_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let current_rows: Rc<RefCell<HashMap<String, adw::ExpanderRow>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let history: Mutable<Emission> = Mutable::new((Vec::new(), HashSet::new()));
        bind_history_groups(&groups_box, history.signal_cloned(), &current_rows);
        pump();

        assert!(
            groups_box.first_child().is_some(),
            "the empty-history emission must reach the box as the \"No notifications\" group"
        );
    }

    /// Falsified by reintroducing the `groups_for_signal` strong clone the
    /// apply closure used to capture: with it, `drop(groups_box)` is not the
    /// last strong ref and the weak upgrade still succeeds.
    #[gtk::test]
    fn history_groups_binding_does_not_pin_groups_box() {
        adw::init().expect("libadwaita init");
        let groups_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let weak = groups_box.downgrade();
        let current_rows: Rc<RefCell<HashMap<String, adw::ExpanderRow>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let history: Mutable<Emission> = Mutable::new((Vec::new(), HashSet::new()));
        bind_history_groups(&groups_box, history.signal_cloned(), &current_rows);
        pump();

        drop(current_rows);
        drop(groups_box);

        assert!(
            weak.upgrade().is_none(),
            "bind_history_groups must not pin its groups_box: a strong clone captured by the \
             apply closure (rather than taking the closure's own `&gtk::Box` argument from \
             `bind`) would keep this alive for the life of the binding, defeating #224's WeakRef \
             contract"
        );

        // The binding must release cleanly on the next emission, not panic on
        // a dead weak ref: `bind` upgrades, gets `None`, and breaks its loop.
        history.set((Vec::new(), ["Spotify".to_owned()].into_iter().collect()));
        pump();
    }
}

/// Needs a real display server (the rows have to be constructible for
/// `measure` to mean anything), hence the `system-tests` gate, like the rest
/// of this bug class.
#[cfg(all(test, feature = "system-tests"))]
mod width_tests {
    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::services::notifications::{HistoryEntry, Urgency};

    use super::{build_history_action_row, build_history_app_row_shell};

    fn entry(summary: &str, body: &str) -> HistoryEntry {
        HistoryEntry {
            id: 1,
            app_name: "Firefox".to_string(),
            app_icon: String::new(),
            summary: summary.to_string(),
            body: body.to_string(),
            urgency: Urgency::Normal,
            image: None,
            actions: Vec::new(),
            reason: 2,
            created_at: 0,
            dismissed_at: 0,
        }
    }

    /// **The #1302 fix, pinned** for the per-app `ExpanderRow`'s title: two
    /// `app_name`s both past `truncate_for_row`'s cap, of different lengths,
    /// must render the row at the exact same width — `title_lines(1)` alone
    /// does not bound `AdwExpanderRow`'s natural width (see
    /// `components::format::truncate_for_row`'s doc) — and the tooltip must
    /// still carry the full name.
    ///
    /// Falsified by reverting the `truncate_for_row` call in
    /// [`build_history_app_row_shell`] to the raw name: measured `left: 2421
    /// / right: 764`.
    ///
    /// Drives [`build_history_app_row_shell`] rather than
    /// `build_history_app_row` itself: the latter's mute switch needs a
    /// registered `notifications_mute` service (see the shell's own doc), and
    /// the title-capping behavior under test lives entirely in the shell.
    #[gtk::test]
    fn history_app_row_title_ellipsises_a_long_app_name() {
        adw::init().expect("libadwaita init");
        let far_over = "x".repeat(300);
        let over = "x".repeat(90);
        let e = entry("New message", "");
        let bucket = [&e];

        let row_far = build_history_app_row_shell(&far_over, &bucket);
        let (_, nat_far, _, _) = row_far.measure(gtk::Orientation::Horizontal, -1);
        let row_over = build_history_app_row_shell(&over, &bucket);
        let (_, nat_over, _, _) = row_over.measure(gtk::Orientation::Horizontal, -1);
        let row_short = build_history_app_row_shell("abcde", &bucket);
        let (_, nat_short, _, _) = row_short.measure(gtk::Orientation::Horizontal, -1);

        assert_eq!(
            nat_far, nat_over,
            "two over-the-cap app names must render the row at the exact same width — growth \
             must stop at the cap"
        );
        assert!(
            nat_short < nat_far,
            "sanity: a 5-char name must measure narrower"
        );
        let tooltip = row_far.tooltip_text().expect("tooltip must be set");
        assert!(
            tooltip.contains(&far_over),
            "tooltip must carry the full app name, got {tooltip:?}"
        );
    }

    /// **Round 3 review, HIGH**: varying only the app name (as the test
    /// above does) left the entry's `summary` field — the other half of this
    /// row's subtitle, and just as free-text/unbounded — completely
    /// untested; production capped the title but not the summary, so an
    /// ordinary notification's page still jumped to the drawer's clamp on
    /// arrival. Two summaries both past the cap, of different lengths, must
    /// render the row at the exact same width, and the tooltip must still
    /// carry the full summary (merged with the app name — the row now sets
    /// one tooltip for both halves of what it shows).
    ///
    /// Falsified by reverting the `truncate_for_row` call added to the
    /// summary branch in [`build_history_app_row_shell`].
    #[gtk::test]
    fn history_app_row_summary_ellipsises_a_long_summary() {
        adw::init().expect("libadwaita init");
        let far_over = "x".repeat(300);
        let over = "x".repeat(90);

        let e_far = entry(&far_over, "");
        let row_far = build_history_app_row_shell("Firefox", &[&e_far]);
        let (_, nat_far, _, _) = row_far.measure(gtk::Orientation::Horizontal, -1);
        let e_over = entry(&over, "");
        let row_over = build_history_app_row_shell("Firefox", &[&e_over]);
        let (_, nat_over, _, _) = row_over.measure(gtk::Orientation::Horizontal, -1);
        let e_short = entry("abcde", "");
        let row_short = build_history_app_row_shell("Firefox", &[&e_short]);
        let (_, nat_short, _, _) = row_short.measure(gtk::Orientation::Horizontal, -1);

        assert_eq!(
            nat_far, nat_over,
            "two over-the-cap summaries must render the row at the exact same width — growth \
             must stop at the cap"
        );
        assert!(
            nat_short < nat_far,
            "sanity: a 5-char summary must measure narrower"
        );
        let tooltip = row_far.tooltip_text().expect("tooltip must be set");
        assert!(
            tooltip.contains(&far_over),
            "tooltip must carry the full, untruncated summary, got {tooltip:?}"
        );
    }

    /// **The #1302 fix, pinned** for one history entry's summary title: two
    /// summaries both past the cap, of different lengths, must render the row
    /// at the exact same width, and the tooltip must still carry the full
    /// summary. The body stays empty here — see the sibling test below for
    /// the body's own cap.
    ///
    /// Falsified by reverting the `truncate_for_row` call in
    /// [`build_history_action_row`] to the raw summary: measured `left: 2443
    /// / right: 786`.
    #[gtk::test]
    fn history_action_row_title_ellipsises_a_long_summary() {
        adw::init().expect("libadwaita init");
        let far_over = "x".repeat(300);
        let over = "x".repeat(90);

        let row_far = build_history_action_row(&entry(&far_over, ""));
        let (_, nat_far, _, _) = row_far.measure(gtk::Orientation::Horizontal, -1);
        let row_over = build_history_action_row(&entry(&over, ""));
        let (_, nat_over, _, _) = row_over.measure(gtk::Orientation::Horizontal, -1);
        let row_short = build_history_action_row(&entry("abcde", ""));
        let (_, nat_short, _, _) = row_short.measure(gtk::Orientation::Horizontal, -1);

        assert_eq!(
            nat_far, nat_over,
            "two over-the-cap summaries must render the row at the exact same width — growth \
             must stop at the cap"
        );
        assert!(
            nat_short < nat_far,
            "sanity: a 5-char summary must measure narrower"
        );
        assert_eq!(row_far.tooltip_text().as_deref(), Some(far_over.as_str()));
    }

    /// **Round 3 review, HIGH**: the previous test above varies only the
    /// title/summary field, which was already capped — the `body` field
    /// (the free-form notification text, e.g. an email preview or a URL) was
    /// left completely untested and, per the review, still uncapped in
    /// production: "the body already wraps freely" is the same fallacy
    /// `truncate_for_row`'s own doc debunks, since a wrapping label's
    /// natural width at `for_size = -1` is still the full single-line width.
    /// Two bodies both past the cap, of different lengths, must render the
    /// row at the exact same width, and the tooltip must carry the full body
    /// (merged with the summary).
    ///
    /// Falsified by reverting the `truncate_for_row` call added to the body
    /// branch in [`build_history_action_row`].
    #[gtk::test]
    fn history_action_row_body_ellipsises_a_long_body() {
        adw::init().expect("libadwaita init");
        let far_over = "x".repeat(300);
        let over = "x".repeat(90);

        let row_far = build_history_action_row(&entry("New message", &far_over));
        let (_, nat_far, _, _) = row_far.measure(gtk::Orientation::Horizontal, -1);
        let row_over = build_history_action_row(&entry("New message", &over));
        let (_, nat_over, _, _) = row_over.measure(gtk::Orientation::Horizontal, -1);
        let row_short = build_history_action_row(&entry("New message", "abcde"));
        let (_, nat_short, _, _) = row_short.measure(gtk::Orientation::Horizontal, -1);

        assert_eq!(
            nat_far, nat_over,
            "two over-the-cap bodies must render the row at the exact same width — growth must \
             stop at the cap"
        );
        assert!(
            nat_short < nat_far,
            "sanity: a 5-char body must measure narrower"
        );
        let tooltip = row_far.tooltip_text().expect("tooltip must be set");
        assert!(
            tooltip.contains(&far_over),
            "tooltip must carry the full, untruncated body, got {tooltip:?}"
        );
    }
}

/// The history rows render sender text **literally** (#753's rule, applied to
/// the one surface it had missed). Asserted on what the row's own `GtkLabel`s
/// actually display — `Label::text()` is the text after Pango has parsed the
/// markup — rather than on the `use-markup` flag, so the test pins the user-
/// visible symptom: with markup on, `"Tom & Jerry"` fails to parse and the
/// label shows nothing, and `"<b>hi</b>"` shows `hi`.
///
/// Falsified by deleting either `markup::plain_text` call in this file.
/// Needs a display server to construct the rows, hence the `system-tests`
/// gate.
#[cfg(all(test, feature = "system-tests"))]
mod markup_tests {
    use hytte::adw;
    use hytte::gtk;
    use hytte::services::notifications::{HistoryEntry, Urgency};

    use super::{build_history_action_row, build_history_app_row_shell};
    use crate::components::markup::test_support::assert_shows;

    fn entry(summary: &str, body: &str) -> HistoryEntry {
        HistoryEntry {
            id: 1,
            app_name: "Firefox".to_string(),
            app_icon: String::new(),
            summary: summary.to_string(),
            body: body.to_string(),
            urgency: Urgency::Normal,
            image: None,
            actions: Vec::new(),
            reason: 2,
            created_at: 0,
            dismissed_at: 0,
        }
    }

    /// `notify-send "Tom & Jerry" "Fish & Chips"`: an unescaped `&` is a
    /// markup parse error, which blanked both fields of the entry row.
    #[gtk::test]
    fn history_entry_row_shows_an_ampersand_literally() {
        adw::init().expect("libadwaita init");
        let row = build_history_action_row(&entry("Tom & Jerry", "Fish & Chips"));
        assert_shows(&row, "Tom & Jerry");
        assert_shows(&row, "Fish & Chips");
    }

    /// `notify-send "<b>hi</b>" "<i>there</i>"`: a tag is shown, not obeyed.
    #[gtk::test]
    fn history_entry_row_shows_a_tag_as_text() {
        adw::init().expect("libadwaita init");
        let row = build_history_action_row(&entry("<b>hi</b>", "<i>there</i>"));
        assert_shows(&row, "<b>hi</b>");
        assert_shows(&row, "<i>there</i>");
    }

    /// The per-app expander: its title is the sender's `app_name`, its
    /// subtitle the latest `summary` — both sender text, both literal.
    #[gtk::test]
    fn history_app_row_shows_app_name_and_summary_literally() {
        adw::init().expect("libadwaita init");
        let e = entry("<b>Fish & Chips</b>", "");
        let row = build_history_app_row_shell("Tom & Jerry", &[&e]);
        assert_shows(&row, "Tom & Jerry");
        assert_shows(&row, "<b>Fish & Chips</b>");
    }
}

/// Pins the one line [`fmt_notif_time`] adds over [`fmt_notif_time_in`]: that
/// it reads the *system* zone. A child re-exec'd under a POSIX `TZ`, because
/// the zone is process state and jiff caches it on first read.
#[cfg(test)]
mod zone_tests {
    use super::fmt_notif_time;

    const ZONE_CHILD: &str = "TROLLSHELL_NOTIF_ZONE_CHILD";

    #[test]
    fn the_wrapper_reads_the_system_zone() {
        if std::env::var_os(ZONE_CHILD).is_some() {
            // 2026-07-22T13:05:09Z, summer time in Berlin: UTC would say 13:05.
            assert_eq!(fmt_notif_time(1_784_725_509), "15:05");
            return;
        }
        let exe = std::env::current_exe().expect("this test binary's own path");
        let out = std::process::Command::new(exe)
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .arg("panels::notifications::zone_tests::the_wrapper_reads_the_system_zone")
            .env(ZONE_CHILD, "1")
            .env("TZ", "CET-1CEST,M3.5.0,M10.5.0/3")
            .output()
            .expect("re-exec this test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "child failed\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The filter must have matched: a child that ran 0 tests passes too.
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
}

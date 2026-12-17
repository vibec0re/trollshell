//! Sidebar calendar widget: GNOME-Calendar-style month grid + 7-day
//! upcoming events list. Sibling to the drawer panel
//! `trollshell/src/panels/calendar.rs` — same data source
//! (`hytte::services::calendar::events`), parallel rendering for the
//! always-on left sidebar surface.
//!
//! The month grid is custom-built (not `gtk::Calendar`) so each day cell
//! can hold a row of small dots colored by calendar source, and so the
//! today/selected highlight is a proper Adwaita-style filled pill instead
//! of GTK's default underline. See
//! `docs/superpowers/specs/2026-05-14-calendar-widget-design.md` for the
//! original (`gtk::Calendar`) design — this is the v2 redesign.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use hytte::adw::{self, prelude::*};
use hytte::futures_signals::signal::Signal;
use hytte::gtk::{self, gio, glib};
use hytte::prelude::*;
use hytte::services::calendar::{self, CalendarEvent};
use jiff::ToSpan as _;
use jiff::civil::Date;

/// Stable palette of dot colors. Each calendar source name hashes into one
/// of these indices via [`color_class_for_calendar`]; the CSS rules for
/// `.ts-cal-color-N` live in `style.css`.
const PALETTE_SIZE: usize = 8;

/// Up to this many dots per day cell before we stop appending. Three is
/// enough to convey "busy" without crowding the 36 px cell.
const MAX_DOTS_PER_DAY: usize = 3;

/// Maximum number of event rows shown in the upcoming list (day-section
/// headers do not count toward this cap). Five rows keeps the list compact
/// without a scrollbar while still covering a typical busy day + a peek at
/// the next.
const UPCOMING_LIMIT: usize = 5;

/// Shared state used by every wired handler — render reads from here, the
/// nav/click handlers write to it and trigger a re-render.
#[derive(Clone)]
struct State {
    viewed: Rc<Cell<(i32, u32)>>,
    selected: Rc<Cell<Option<Date>>>,
    today: Rc<Cell<Date>>,
    events: Rc<RefCell<Vec<CalendarEvent>>>,
    cells: Rc<Vec<DayCell>>,
    month_label: gtk::Label,
}

/// The handle a **day cell's own** click handler gets (#1176).
///
/// `State` owns `cells`, and `cells` owns all 42 day buttons — so a handler
/// on one of those buttons that captures a strong `State` closes
/// `cells → button → handler → State → cells`. GTK breaks no refcount cycle,
/// so every day cell survives its grid: 42 buttons plus their labels and dot
/// rows per calendar surface, leaked once per monitor hot-plug and once per
/// drawer-page rebuild.
///
/// Only the two widget-bearing fields are weakened. The four `Rc` cells hold
/// plain data, close no cycle, and keeping them strong is what lets
/// [`Self::upgrade`] hand back a real [`State`] instead of a second set of
/// accessors — the same split `widgets/tasks.rs`'s `WeakDuePicker` and
/// `widgets/mpris.rs`'s `Refreeze` make.
///
/// The *header* handlers (prev/next month) and the two binds deliberately
/// keep a strong `State`: neither is reachable from `cells`, so neither
/// closes a cycle, and between them they are what keeps the `Rc` alive for
/// the day cells to upgrade through while the block is mounted.
///
/// A day-cell handler's handle on the **`group`** has to be weak for a
/// second, longer reason that has nothing to do with ancestry — see the
/// comment in [`wire_day_clicks`]. In short: the group is
/// [`wire_events_bind`]'s bind target and that bind's closure owns a strong
/// `State`, so a strong `group` here runs the chain
/// `events-bind task → State → cells → button → handler → group` around the
/// one widget the bind holds weakly, and the bind can then never end.
#[derive(Clone)]
struct WeakState {
    viewed: Rc<Cell<(i32, u32)>>,
    selected: Rc<Cell<Option<Date>>>,
    today: Rc<Cell<Date>>,
    events: Rc<RefCell<Vec<CalendarEvent>>>,
    cells: std::rc::Weak<Vec<DayCell>>,
    month_label: glib::WeakRef<gtk::Label>,
}

impl State {
    /// A handle this state's own day buttons may hold — see [`WeakState`].
    fn downgrade(&self) -> WeakState {
        WeakState {
            viewed: Rc::clone(&self.viewed),
            selected: Rc::clone(&self.selected),
            today: Rc::clone(&self.today),
            events: Rc::clone(&self.events),
            cells: Rc::downgrade(&self.cells),
            month_label: self.month_label.downgrade(),
        }
    }
}

impl WeakState {
    /// The state, or `None` once the grid it renders into has been freed.
    ///
    /// The `None` arm **logs**, for the reason `widgets/tasks.rs`'s
    /// `WeakDuePicker::upgrade` does: it is expected during teardown and
    /// nothing is wrong then, hence `debug!` rather than `warn!` — but the
    /// upgrade is all-or-nothing across `cells` and `month_label`, and if the
    /// invariant behind it ever breaks the failure mode is a month grid whose
    /// every day is silently unclickable. The invariant: the two binds and the
    /// header's prev/next handlers keep a strong [`State`] alive for the whole
    /// time the block is mounted, so an upgrade can only fail after the column
    /// is gone.
    fn upgrade(&self) -> Option<State> {
        let state = self.try_upgrade();
        if state.is_none() {
            tracing::debug!(
                "calendar: a day-cell handler fired after the grid was freed — ignoring. \
                 Expected while a sidebar block is being torn down; if it appears while the \
                 calendar is on screen every day in the grid is a no-op (#1176)"
            );
        }
        state
    }

    /// Both widget handles, or nothing. See [`Self::upgrade`] — this half
    /// exists only so the `?` chain stays a chain and the `None` arm has
    /// somewhere to be logged.
    fn try_upgrade(&self) -> Option<State> {
        Some(State {
            viewed: Rc::clone(&self.viewed),
            selected: Rc::clone(&self.selected),
            today: Rc::clone(&self.today),
            events: Rc::clone(&self.events),
            cells: self.cells.upgrade()?,
            month_label: self.month_label.upgrade()?,
        })
    }
}

/// One slot in the 6×7 day grid. Built once at widget-build time; the
/// `date`/text/css-classes/dot row are rewritten on each render.
struct DayCell {
    button: gtk::Button,
    number: gtk::Label,
    dots: gtk::Box,
    date: Cell<Option<Date>>,
}

/// Build the sidebar calendar widget. Owns its own subscriptions to
/// `calendar::events()`, `clock::now()`, and `sidebar::open_signal(monitor)`
/// — the last one fires a refresh on each sidebar open so users don't see
/// up-to-60-second-stale data.
pub fn widget(monitor: &Monitor) -> gtk::Widget {
    let column = build_block();
    // Refresh on each sidebar open so users don't see up-to-60-second-stale
    // data. Scoped to `column`'s lifetime so a hot-plug rebuild drops it
    // instead of leaking a subscription per cycle (#439).
    crate::components::open_refresh::on_open(monitor, &column, calendar::refresh);
    column.upcast()
}

/// Same calendar block used in the drawer's Calendar page. Identical UI to
/// [`widget`] minus the sidebar-open refresh — the drawer triggers
/// `calendar::refresh()` from `modal::on_page_show` instead.
pub fn widget_for_drawer() -> gtk::Widget {
    build_block().upcast()
}

/// Common builder used by both surfaces. Returns the configured column
/// without any monitor-specific wiring.
fn build_block() -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.add_css_class("ts-sidebar-calendar");

    let today = zoned_now().date();
    let state = State {
        viewed: Rc::new(Cell::new(year_month(today))),
        selected: Rc::new(Cell::new(None)),
        today: Rc::new(Cell::new(today)),
        events: Rc::new(RefCell::new(Vec::new())),
        cells: Rc::new((0..42).map(|_| build_day_cell()).collect()),
        month_label: gtk::Label::new(None),
    };

    column.append(&build_grid_header(&state));
    column.append(&build_day_names_row());
    column.append(&build_day_grid(&state.cells));

    let upcoming_header = gtk::Label::new(Some("UPCOMING"));
    upcoming_header.add_css_class("ts-sidebar-cal-header");
    upcoming_header.set_halign(gtk::Align::Start);
    column.append(&upcoming_header);

    let group = adw::PreferencesGroup::new();
    group.add_css_class("ts-sidebar-cal-list");
    column.append(&group);

    let rows_track: Rc<RefCell<Vec<(Date, gtk::Widget)>>> = Rc::new(RefCell::new(Vec::new()));
    let placeholder_track: Rc<RefCell<Option<adw::ActionRow>>> = Rc::new(RefCell::new(None));

    wire_day_clicks(&state, &group, &rows_track, &placeholder_track);
    wire_events_bind(&state, &group, &rows_track, &placeholder_track);
    wire_clock_bind(
        hytte::services::clock::now(),
        &state,
        &column,
        &group,
        &rows_track,
        &placeholder_track,
    );

    // Inform the service of the initial viewed month so the first scan
    // covers the current month's past days (issue #100).
    let (iy, im) = state.viewed.get();
    calendar::set_viewed_month(iy, im);

    render(&state);
    column
}

// ── Header (prev | "Month YYYY" | next) ───────────────────────────────────────

fn build_grid_header(state: &State) -> gtk::Box {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header.add_css_class("ts-cal-header");

    let prev_btn = nav_button("pan-start-symbolic");
    let next_btn = nav_button("pan-end-symbolic");

    state.month_label.add_css_class("ts-cal-month-label");
    state.month_label.set_hexpand(true);
    state.month_label.set_halign(gtk::Align::Center);

    header.append(&prev_btn);
    header.append(&state.month_label);
    header.append(&next_btn);

    let state_prev = state.clone();
    prev_btn.connect_clicked(move |_| {
        let (y, m) = state_prev.viewed.get();
        let (ny, nm) = prev_month(y, m);
        state_prev.viewed.set((ny, nm));
        // Notify the service so it re-scans to cover this month's past days.
        calendar::set_viewed_month(ny, nm);
        render(&state_prev);
    });
    let state_next = state.clone();
    next_btn.connect_clicked(move |_| {
        let (y, m) = state_next.viewed.get();
        let (ny, nm) = next_month(y, m);
        state_next.viewed.set((ny, nm));
        calendar::set_viewed_month(ny, nm);
        render(&state_next);
    });

    header
}

fn nav_button(icon: &str) -> gtk::Button {
    let btn = gtk::Button::from_icon_name(icon);
    btn.add_css_class("ts-cal-nav-btn");
    btn.add_css_class("flat");
    btn
}

// ── Day-name row (MO TU WE TH FR SA SU) ───────────────────────────────────────

fn build_day_names_row() -> gtk::Grid {
    let row = gtk::Grid::new();
    row.add_css_class("ts-cal-daynames");
    row.set_column_homogeneous(true);
    for (i, name) in ["MO", "TU", "WE", "TH", "FR", "SA", "SU"]
        .iter()
        .enumerate()
    {
        let lbl = gtk::Label::new(Some(name));
        lbl.add_css_class("ts-cal-dayname");
        row.attach(&lbl, i32::try_from(i).unwrap_or(0), 0, 1, 1);
    }
    row
}

// ── 6×7 day grid ──────────────────────────────────────────────────────────────

fn build_day_grid(cells: &Rc<Vec<DayCell>>) -> gtk::Grid {
    let grid = gtk::Grid::new();
    grid.add_css_class("ts-cal-grid");
    grid.set_column_homogeneous(true);
    grid.set_row_homogeneous(true);
    grid.set_row_spacing(2);
    grid.set_column_spacing(2);
    for (i, cell) in cells.iter().enumerate() {
        let col = i32::try_from(i % 7).unwrap_or(0);
        let row = i32::try_from(i / 7).unwrap_or(0);
        grid.attach(&cell.button, col, row, 1, 1);
    }
    grid
}

fn build_day_cell() -> DayCell {
    let button = gtk::Button::new();
    button.add_css_class("ts-cal-day");
    button.add_css_class("flat");
    // Don't let the homogeneous grid column stretch the button into a wide
    // rectangle — keep it at its 36×36 min size so the 18px border-radius reads
    // as a circle (the grid itself still spans the full width).
    button.set_halign(gtk::Align::Center);

    let cell_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    cell_box.set_valign(gtk::Align::Center);
    cell_box.set_halign(gtk::Align::Center);

    let number = gtk::Label::new(None);
    number.add_css_class("ts-cal-day-number");
    cell_box.append(&number);

    let dots = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    dots.add_css_class("ts-cal-event-dots");
    dots.set_halign(gtk::Align::Center);
    // Hidden until a day actually has events; an empty-but-visible dots row
    // reserves vertical space that pushes the day number above the circle's
    // centre. `repaint_dots` flips this back on for days with events.
    dots.set_visible(false);
    cell_box.append(&dots);

    button.set_child(Some(&cell_box));
    DayCell {
        button,
        number,
        dots,
        date: Cell::new(None),
    }
}

// ── Click wiring ──────────────────────────────────────────────────────────────

fn wire_day_clicks(
    state: &State,
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<(Date, gtk::Widget)>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
) {
    for (idx, cell) in state.cells.iter().enumerate() {
        // Both widget handles are weak (#1176); the two `Rc` tracks stay
        // strong because they hold no widget that owns anything here.
        //
        // `state`, because this handler lives on a button the state's own
        // `cells` vector holds, so a strong capture closes
        // `cells → button → handler → State → cells` — see [`WeakState`].
        //
        // `group` is the subtler one, and a strong clone here is a leak even
        // with `state` already weakened. The group is not an ancestor of this
        // button — it is the upcoming list, a sibling of the grid — so it
        // looks like the sibling capture that is always fine. But it is
        // [`wire_events_bind`]'s **bind target**, and that bind's apply
        // closure owns a strong `State`. So 42 strong clones here close
        // `events-bind task → State → cells → button → handler → group`
        // around the one widget that bind holds weakly: dropping the column
        // frees the column and aborts the clock bind, and then stops — the
        // group is still held by these handlers, so it is never destroyed, so
        // `abort_on_destroy` never fires for the events bind, so the `State`
        // is never released and all 42 cells stay on the heap. Measured on
        // the tree that had `state` weak and `group` strong:
        //
        //     column destroyed=true  column alive=false  group alive=true
        //     cells alive=42
        //
        // A bind whose closure transitively owns its own target can never
        // end, which is #224's `WeakRef` contract defeated by a longer route
        // than `nix/lint-bind-pins.py`'s rule (b) reads (it resolves a
        // *field* relation, not a walk through the widget graph).
        let state = state.downgrade();
        let group = group.downgrade();
        let rows_track = rows_track.clone();
        let placeholder_track = placeholder_track.clone();
        cell.button.connect_clicked(move |_| {
            let (Some(state), Some(group)) = (state.upgrade(), group.upgrade()) else {
                return;
            };
            let Some(d) = state.cells[idx].date.get() else {
                return;
            };
            on_day_clicked(d, &state, &group, &rows_track, &placeholder_track);
        });
    }
}

fn on_day_clicked(
    date: Date,
    state: &State,
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<(Date, gtk::Widget)>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
) {
    state.selected.set(Some(date));
    if year_month(date) != state.viewed.get() {
        let (ny, nm) = year_month(date);
        state.viewed.set((ny, nm));
        // Month changed — re-scan so the new month's events are loaded.
        calendar::set_viewed_month(ny, nm);
    }
    render(state);
    refresh_upcoming_list(state, group, rows_track, placeholder_track);

    // Clone the hit out and drop the borrow before flashing: `rows_track` is
    // `borrow_mut()`-ed by `rebuild_upcoming_list`, so a shared borrow held
    // across a GTK call is the same hazard from the other side (#643).
    let hit = rows_track
        .borrow()
        .iter()
        .find(|(d, _)| *d == date)
        .map(|(_d, row)| row.clone());
    if let Some(row) = hit {
        flash_row_highlight(&row);
    }
}

// ── Upcoming events list ──────────────────────────────────────────────────────

/// Refresh the upcoming-events list AND re-render the grid on every snapshot
/// from `calendar::events()`. The grid uses the same snapshot to draw dots
/// per day, so both consumers share the bind.
fn wire_events_bind(
    state: &State,
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<(Date, gtk::Widget)>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
) {
    let state = state.clone();
    let rows_track = rows_track.clone();
    let placeholder_track = placeholder_track.clone();
    bind(calendar::events(), group, move |group, evs| {
        state.events.borrow_mut().clone_from(&evs);
        refresh_upcoming_list(&state, group, &rows_track, &placeholder_track);
        render(&state);
    });
}

/// Rebuild the upcoming list grouped into day sections, iOS-calendar style
/// (#46): a slim header per day ("Today" / "Tomorrow" / "Wed 18 Jun") with
/// that day's events under it.
///
/// `now` is the one clock read the whole list is drawn from
/// ([`upcoming_plan`]): today's date (the relative day labels and the
/// placeholder wording), the anchor — the first day to display, which is
/// today unless the user has clicked a day in the grid, `selected` (fix for
/// #36) — and the cutoff that drops fully-elapsed events when the anchor is
/// today (#389), see [`bucket_events_from_anchor`]. The anchor section always
/// leads: when no events fall on that day it shows a "No events" placeholder
/// row.
fn rebuild_upcoming_list(
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<(Date, gtk::Widget)>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
    evs: &[CalendarEvent],
    selected: Option<Date>,
    now: &jiff::ZonedDateTime,
) {
    // Take before removing: both cells must be un-borrowed across `remove()`,
    // which can emit synchronously into a handler that re-enters them (a
    // `BorrowMutError` inside a glib callback aborts the process, #643).
    for (_d, row) in rows_track.take() {
        group.remove(&row);
    }
    // `RefCell::take()` rather than `borrow_mut().take()`: the latter's `RefMut`
    // is a scrutinee temporary that stays alive for the whole `if let` body,
    // i.e. across `remove()`. `take()`'s own borrow ends before it returns.
    if let Some(p) = placeholder_track.take() {
        group.remove(&p);
    }

    if evs.is_empty() {
        let placeholder = adw::ActionRow::builder()
            .title("No upcoming events")
            .subtitle("Add a calendar via Settings \u{2192} Online Accounts.")
            .activatable(false)
            .build();
        group.add(&placeholder);
        *placeholder_track.borrow_mut() = Some(placeholder);
        return;
    }

    let UpcomingPlan {
        today,
        anchor,
        by_day,
    } = upcoming_plan(evs, selected, now);

    // Lead with the anchor day even when it has no events.
    let mut days: Vec<Date> = by_day.keys().copied().collect();
    if !by_day.contains_key(&anchor) {
        days.insert(0, anchor);
    }

    let mut new_rows: Vec<(Date, gtk::Widget)> = Vec::with_capacity(evs.len() + days.len());
    // Count only event rows (not day-section headers) against the cap.
    let mut event_count: usize = 0;
    for day in days {
        // Check the cap before emitting the day header so a day that exactly
        // fills the cap doesn't leave the next day's header dangling with no
        // event rows under it.
        if event_count >= UPCOMING_LIMIT {
            break;
        }

        if let Some(day_evs) = by_day.get(&day) {
            // Day has events: emit the slim section header first, then each
            // event row.
            let header = build_day_header(day, today);
            group.add(&header);
            new_rows.push((day, header.upcast()));
            for ev in day_evs {
                if event_count >= UPCOMING_LIMIT {
                    break;
                }
                let row = build_calendar_row(ev);
                group.add(&row);
                new_rows.push((day, row.upcast()));
                event_count += 1;
            }
        } else {
            // Only the anchor-day section reaches here (every other shown
            // day has at least one event). Collapse the header + "No events"
            // placeholder into a single combined row so there is no dead
            // double-row when today/the selected day is empty.
            let combined = build_empty_day_row(day, today);
            group.add(&combined);
            new_rows.push((day, combined.upcast()));
        }
    }
    *rows_track.borrow_mut() = new_rows;
}

/// What the Upcoming list shows, all from one clock read `now`: today's date,
/// the anchor (the selected day, else today) and the events bucketed by day
/// from it ([`bucket_events_from_anchor`], whose cutoff is `now` itself when
/// the anchor is today).
///
/// One read for all three since #1696 (#1703 re-review): "today" was
/// chrono's `Local` and the cutoff jiff's cached system zone, so for up to 5
/// minutes after a host time-zone change the anchor could be one zone's date
/// and the cutoff another's, and an in-progress event dropped off the list.
/// Pinned by `the_upcoming_list_reads_today_and_its_cutoff_from_one_clock_read`.
struct UpcomingPlan<'a> {
    today: Date,
    anchor: Date,
    by_day: BTreeMap<Date, Vec<&'a CalendarEvent>>,
}

fn upcoming_plan<'a>(
    evs: &'a [CalendarEvent],
    selected: Option<Date>,
    now: &jiff::ZonedDateTime,
) -> UpcomingPlan<'a> {
    let today = now.date();
    // Anchor the list to the selected day when one is chosen; fall back to
    // today when nothing is selected (or today itself is selected).
    let anchor = selected.unwrap_or(today);
    UpcomingPlan {
        today,
        anchor,
        by_day: bucket_events_from_anchor(evs, anchor, now),
    }
}

/// Recompute and redraw the Upcoming list from the widget's current state
/// (selected day, cached events) against a fresh clock read ([`zoned_now`]).
/// Shared by the events-signal callback and the day-click handler; the
/// per-minute clock tick ([`wire_clock_bind`]) hands its own read to
/// [`refresh_upcoming_list_at`], so a fully-elapsed event drops off the list
/// wherever any of the three fire next (#389).
fn refresh_upcoming_list(
    state: &State,
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<(Date, gtk::Widget)>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
) {
    refresh_upcoming_list_at(state, group, rows_track, placeholder_track, &zoned_now());
}

/// [`refresh_upcoming_list`] at the clock read `now`. The grid's "today"
/// follows the same read: a new date (midnight, or a host time-zone change)
/// moves `state.today` and repaints the grid's today pill, so the grid, the
/// list's labels, its anchor and its cutoff never read two clocks.
fn refresh_upcoming_list_at(
    state: &State,
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<(Date, gtk::Widget)>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
    now: &jiff::ZonedDateTime,
) {
    if state.today.replace(now.date()) != now.date() {
        render(state);
    }
    // Clone the snapshot rather than passing a live `Ref`: `rebuild_upcoming_list`
    // runs a long stretch of `group.remove()`/`group.add()` calls, and this same
    // cell is `borrow_mut()`-ed by the events bind ([`wire_events_bind`]). A
    // shared borrow held across all that would panic on any re-entry (#643).
    let evs = state.events.borrow().clone();
    rebuild_upcoming_list(
        group,
        rows_track,
        placeholder_track,
        &evs,
        state.selected.get(),
        now,
    );
}

/// iOS-style day-section label: "Today" / "Tomorrow" / "Wed 18 Jun". Byte for
/// byte what chrono's `%a %-d %b` wrote (#1696):
/// `day_header_label_matches_the_chrono_labels`.
fn day_header_label(day: Date, today: Date) -> String {
    if day == today {
        "Today".to_string()
    } else if today.tomorrow().ok() == Some(day) {
        "Tomorrow".to_string()
    } else {
        // Code-generated (no user data) so it needs no markup escaping.
        day.strftime("%a %-d %b").to_string()
    }
}

/// A slim, muted day-section header — a bare `GtkListBoxRow` wrapping a
/// label, NOT an `AdwActionRow` (whose intrinsic header-box min-height can't
/// be collapsed below a floor, making a 1-line header almost as tall as a
/// 2-line event row — #127). It must be a `GtkListBoxRow`, not a plain
/// `gtk::Label`: `adw_preferences_group_add` routes non-`GtkListBoxRow`
/// children to a box *below* the list, so a bare label would detach the
/// headers from their events instead of interleaving above each day. The
/// `ts-cal-day-header` class sits on the row (font props inherit to the
/// label) so styling and the day-click highlight flash cover the full row.
fn build_day_header(day: Date, today: Date) -> gtk::ListBoxRow {
    let label = gtk::Label::new(Some(day_header_label(day, today).as_str()));
    label.set_halign(gtk::Align::Start);
    label.set_xalign(0.0);
    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&label));
    row.set_activatable(false);
    row.set_selectable(false);
    row.add_css_class("ts-cal-day-header");
    row
}

/// Combined row for an anchor day with no events. Using a single
/// `adw::ActionRow` with title = the day label and subtitle = the empty
/// message collapses what was previously two stacked rows (a day-section
/// header + a separate placeholder) into one, eliminating dead space when
/// today / the selected day has nothing scheduled.
fn build_empty_day_row(day: Date, today: Date) -> adw::ActionRow {
    let subtitle = if day == today {
        "No more events today"
    } else {
        "No events"
    };
    let row = adw::ActionRow::builder()
        .title(day_header_label(day, today).as_str())
        .subtitle(subtitle)
        .activatable(false)
        .selectable(false)
        .build();
    row.add_css_class("ts-cal-day-empty");
    row
}

// ── Today rollover + live Upcoming-list refresh ──────────────────────────────

/// Re-render the month grid when the calendar date rolls over (midnight) so
/// "today" stays accurate, and re-filter the Upcoming list once a minute so a
/// fully-elapsed event drops off within a minute of ending rather than
/// lingering until some unrelated re-render (#389). `clock::now()` ticks
/// every second; the manual minute-key check below collapses the other
/// 59/60 ticks to no-ops.
///
/// The minute key is the instant's own minute, so the other 59 ticks read no
/// zone at all; the tick that passes reads it afresh ([`minute_tick`],
/// through [`zoned_at`], the read [`zoned_now`] makes too) and hands that one
/// read to the grid's "today" and the whole Upcoming list
/// ([`refresh_upcoming_list_at`]).
fn wire_clock_bind<S>(
    tick: S,
    state: &State,
    anchor: &gtk::Box,
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<(Date, gtk::Widget)>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
) where
    S: Signal + 'static,
    S::Item: 'static,
{
    let state = state.clone();
    let group = group.clone();
    let rows_track = rows_track.clone();
    let placeholder_track = placeholder_track.clone();
    let last_minute: Rc<Cell<Option<i64>>> = Rc::new(Cell::new(None));
    bind(tick, anchor, move |_, _tick| {
        if let Some(now) = minute_tick(&last_minute, jiff::Timestamp::now()) {
            refresh_upcoming_list_at(&state, &group, &rows_track, &placeholder_track, &now);
        }
    });
}

/// One step of the clock tick ([`wire_clock_bind`]) at the instant `at`:
/// `None` while `at` is in the minute `last` already saw, else the clock read
/// in the zone the host has now ([`zoned_at`]), which the tick hands to the
/// whole refresh. Pinned with [`zoned_now`] by
/// `tests::the_drawer_clock_reads_the_zone_the_host_has_now`.
fn minute_tick(last: &Cell<Option<i64>>, at: jiff::Timestamp) -> Option<jiff::ZonedDateTime> {
    let minute_key = at.as_second().div_euclid(60);
    if last.replace(Some(minute_key)) == Some(minute_key) {
        return None;
    }
    Some(zoned_at(at))
}

// ── Render ────────────────────────────────────────────────────────────────────

fn render(state: &State) {
    let (year, month) = state.viewed.get();
    state.month_label.set_text(&month_label_text(year, month));

    let today = state.today.get();
    let selected = state.selected.get();
    let events_by_day = group_events_by_day(&state.events.borrow());
    let grid_start = grid_origin(year, month);

    for (i, cell) in state.cells.iter().enumerate() {
        let date = grid_day(grid_start, i);
        let sources = date.and_then(|date| events_by_day.get(&date));
        paint_cell(cell, date, month, today, selected, sources);
    }
}

/// The date in cell `index` of a grid that starts at `origin`
/// ([`grid_origin`]), or `None` past the last date jiff has (9999-12-31):
/// December 9999's nine trailing cells, which chrono drew as 1 to 9 January
/// 10000. They saturated to the 31st, so all ten cells were that day, each
/// painted as one of the month's, and selecting the 31st marked all ten
/// (#1715 review).
fn grid_day(origin: Date, index: usize) -> Option<Date> {
    origin.checked_add(i64::try_from(index).ok()?.days()).ok()
}

/// Paint one grid cell for `date` ([`grid_day`]). A cell past the last date
/// jiff has (`None`) still reads 31, as the saturated date did, but stands
/// for no date: it is painted as another month's ([`cell_classes`]), carries
/// no dots, and a click on it does nothing.
fn paint_cell(
    cell: &DayCell,
    date: Option<Date>,
    viewed_month: u32,
    today: Date,
    selected: Option<Date>,
    sources: Option<&Vec<String>>,
) {
    cell.date.set(date);
    cell.number
        .set_text(&date.unwrap_or(Date::MAX).day().to_string());

    for klass in [
        "ts-cal-day-today",
        "ts-cal-day-selected",
        "ts-cal-day-othermonth",
    ] {
        cell.button.remove_css_class(klass);
    }
    for klass in cell_classes(date, viewed_month, today, selected) {
        cell.button.add_css_class(klass);
    }

    repaint_dots(&cell.dots, sources);
}

/// The state classes [`paint_cell`] gives the cell for `date` in the grid of
/// `viewed_month`: another month's day, today, the selected day. A cell past
/// the last date jiff has (`None`, [`grid_day`]) is another month's and is
/// never today or selected, so selecting the real 9999-12-31 marks one cell.
fn cell_classes(
    date: Option<Date>,
    viewed_month: u32,
    today: Date,
    selected: Option<Date>,
) -> Vec<&'static str> {
    let Some(date) = date else {
        return vec!["ts-cal-day-othermonth"];
    };
    let mut classes = Vec::with_capacity(3);
    if year_month(date).1 != viewed_month {
        classes.push("ts-cal-day-othermonth");
    }
    if date == today {
        classes.push("ts-cal-day-today");
    }
    if selected == Some(date) {
        classes.push("ts-cal-day-selected");
    }
    classes
}

fn repaint_dots(dots: &gtk::Box, sources: Option<&Vec<String>>) {
    while let Some(child) = dots.first_child() {
        dots.remove(&child);
    }
    let Some(sources) = sources else {
        dots.set_visible(false);
        return;
    };
    for name in sources.iter().take(MAX_DOTS_PER_DAY) {
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("ts-cal-event-dot");
        dot.add_css_class(color_class_for_calendar(name));
        dots.append(&dot);
    }
    // Only reserve the dots row's vertical space when there's actually a dot to
    // show, so days without events keep the number vertically centred.
    dots.set_visible(!sources.is_empty());
}

// ── Month arithmetic ──────────────────────────────────────────────────────────

fn prev_month(year: i32, month: u32) -> (i32, u32) {
    if month == 1 {
        (year - 1, 12)
    } else {
        (year, month - 1)
    }
}

fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    }
}

/// The first of `(year, month)`, or `None` where that is not a date jiff has
/// (a month outside 1..=12, a year outside −9999..=9999).
fn month_first(year: i32, month: u32) -> Option<Date> {
    Date::new(i16::try_from(year).ok()?, i8::try_from(month).ok()?, 1).ok()
}

/// `date`'s `(year, month)`, the shape the viewed month is kept in (and
/// [`calendar::set_viewed_month`] takes).
fn year_month(date: Date) -> (i32, u32) {
    (
        i32::from(date.year()),
        u32::from(date.month().unsigned_abs()),
    )
}

/// The grid header: `"May 2026"`, byte for byte what chrono's `%B %Y` wrote
/// (#1696): the month's full English name, then the year as chrono wrote it,
/// four digits (zero-padded) and signed past that. jiff's own `%Y` counts the
/// sign in its width (`-001` for the year −1, where chrono wrote `-0001`), so
/// the year is written here. Empty for a month jiff has no date for, as it
/// was for one chrono had none for.
fn month_label_text(year: i32, month: u32) -> String {
    month_first(year, month)
        .map(|d| {
            let year = if (0..=9999).contains(&year) {
                format!("{year:04}")
            } else {
                format!("{year:+05}")
            };
            format!("{} {year}", d.strftime("%B"))
        })
        .unwrap_or_default()
}

/// The Monday on/before the first day of `(year, month)` — the date that
/// goes in cell 0 of the 6×7 grid. A month jiff has no date for (past the
/// year 9999) falls back to today's, as one chrono had none for did.
fn grid_origin(year: i32, month: u32) -> Date {
    let first = month_first(year, month).unwrap_or_else(|| zoned_now().date());
    // Weekday numbering as chrono's `num_days_from_monday` (#1696): Monday 0
    // through Sunday 6.
    let dow = i64::from(first.weekday().to_monday_zero_offset());
    first.saturating_sub(dow.days())
}

fn group_events_by_day(events: &[CalendarEvent]) -> HashMap<Date, Vec<String>> {
    let mut out: HashMap<Date, Vec<String>> = HashMap::new();
    for ev in events {
        out.entry(ev.start.date())
            .or_default()
            .push(ev.calendar_name.clone());
    }
    out
}

/// Pure helper: group `events` into the day buckets that should appear in the
/// Upcoming list, relative to `anchor` — the first day the list should show.
/// `now` is the live wall-clock read, threaded in (rather than read
/// internally via [`zoned_now`]) so this stays pure and testable.
///
/// Rules (issue #100 fix — keeps the Upcoming list future-focused; issue
/// #389 — keeps it *live*-focused when the anchor is today):
/// - When `anchor` is the current day (`anchor == now.date()` — the
///   default Upcoming view, whether reached by falling through or by
///   explicitly clicking today in the grid), the skip-threshold is **`now`**
///   itself: an event that has **fully ended** (`end <= now`) drops off the
///   list the moment it's over. An event you're currently in (`end > now`)
///   stays visible until it ends.
/// - When `anchor` is a *different* day — the user navigated to a past/other
///   day via the day grid (#36) — the threshold falls back to **midnight of
///   the anchor day**, so browsing still shows that day's full set instead of
///   hiding events relative to the live clock.
/// - Either way, events that started before the anchor but are still running
///   at the threshold are **clamped** to the anchor day — shown as ongoing
///   under today/the anchor section. Events on or after the anchor land on
///   their own start date.
///
/// The return value is sorted ascending by day. Used by
/// [`rebuild_upcoming_list`] and tested directly (no GTK required).
fn bucket_events_from_anchor<'a>(
    events: &'a [CalendarEvent],
    anchor: Date,
    now: &jiff::ZonedDateTime,
) -> BTreeMap<Date, Vec<&'a CalendarEvent>> {
    let threshold = browse_threshold(anchor, now);

    let mut by_day: BTreeMap<Date, Vec<&'a CalendarEvent>> = BTreeMap::new();
    for ev in events {
        // Skip events that fully ended before or exactly at the threshold.
        // Using <= so an all-day event ending exactly at 00:00 of the anchor
        // day (e.g. a 1-day all-day event on the day before) is excluded.
        if ev.end <= threshold {
            continue;
        }
        // Clamp ongoing events (started before anchor, still running) to anchor.
        let day = ev.start.date().max(anchor);
        by_day.entry(day).or_default().push(ev);
    }
    by_day
}

/// The cutoff [`bucket_events_from_anchor`] drops events at or before.
///
/// Anchor is "today" (the default forward view): the live clock, so
/// fully-elapsed events disappear as soon as they're over. Anchor is some
/// other day the user navigated to: the start of that day
/// ([`calendar::local_midnight`]), so browsing still shows the full set for
/// it. That start was `.earliest()`, which on Unix `Local` is the later of a
/// fold's two midnights (hiding the day's first hour), and which a zone that
/// reads a gap strictly answers with `None`, where `now` stood in and hid
/// the whole browsed day (#1554).
///
/// In `now`'s zone, so the DST cases can be tested against a real zone
/// without touching the process-wide `TZ`.
fn browse_threshold(anchor: jiff::civil::Date, now: &jiff::ZonedDateTime) -> jiff::ZonedDateTime {
    if anchor == now.date() {
        now.clone()
    } else {
        calendar::local_midnight(anchor, now.time_zone())
    }
}

/// The live clock in the viewer's zone as the host has it now: the zone is
/// [`calendar::fresh_system_zone`], reread past jiff's 5-minute cache of it.
///
/// The drawer's one clock read: a refresh takes it once and hands it to the
/// grid's "today", the Upcoming list's anchor and its cutoff
/// ([`refresh_upcoming_list_at`]); so does the tasks widget's due picker
/// (`widgets::tasks`). Until #1696 "today" was chrono's `Local` and the
/// cutoff jiff's cached system zone (the #1703 re-review's LOW: within
/// minutes of a host time-zone change an in-progress event could drop off
/// the list). Pinned by `tests::the_drawer_clock_reads_the_zone_the_host_has_now`.
pub(super) fn zoned_now() -> jiff::ZonedDateTime {
    zoned_at(jiff::Timestamp::now())
}

/// The instant `at` in the viewer's zone as the host has it now
/// ([`calendar::fresh_system_zone`]): [`zoned_now`]'s read, and the clock
/// tick's ([`minute_tick`]), which has its instant already. One place reads
/// the zone for both, so neither can fall back to jiff's cached one alone.
fn zoned_at(at: jiff::Timestamp) -> jiff::ZonedDateTime {
    at.to_zoned_datetime(calendar::fresh_system_zone())
}

// ── Calendar-source color hashing ────────────────────────────────────────────

/// Deterministic palette index for a calendar source name (djb2 mod
/// `PALETTE_SIZE`). Two calendars with the same name always hash to the
/// same index — useful when the same source appears across daily renders.
fn color_index_for_calendar(name: &str) -> usize {
    let mut h: u32 = 5381;
    for b in name.bytes() {
        h = h.wrapping_mul(33).wrapping_add(u32::from(b));
    }
    (h as usize) % PALETTE_SIZE
}

fn color_class_for_calendar(name: &str) -> &'static str {
    color_class_for_index(color_index_for_calendar(name))
}

fn color_class_for_index(idx: usize) -> &'static str {
    match idx % PALETTE_SIZE {
        0 => "ts-cal-color-0",
        1 => "ts-cal-color-1",
        2 => "ts-cal-color-2",
        3 => "ts-cal-color-3",
        4 => "ts-cal-color-4",
        5 => "ts-cal-color-5",
        6 => "ts-cal-color-6",
        _ => "ts-cal-color-7",
    }
}

// ── Per-source colour from EDS (#1223 item 1) ────────────────────────────────

/// Class-name prefix for a source-supplied colour. The suffix is the parsed
/// colour's own 8-digit hex, so two calendars that picked the same colour share
/// one class and one CSS rule.
const SOURCE_COLOR_CLASS_PREFIX: &str = "ts-cal-src-";

thread_local! {
    /// The one provider carrying every `.ts-cal-src-<rgba>` rule this session
    /// has needed, plus the set of colour strings already reported as
    /// unparseable.
    ///
    /// One provider for the whole shell rather than one per row: a dot is
    /// rebuilt on every `rebuild_upcoming_list` (per drawer open, per monitor),
    /// so a per-widget `CssProvider` would mint and install a provider per row
    /// per render and never drop one. Distinct colours, by contrast, are
    /// bounded by the number of configured calendars.
    ///
    /// Thread-local because it is only ever touched from the GTK main thread —
    /// `gtk::CssProvider` is not [`Send`], and `build_calendar_row` runs
    /// nowhere else.
    static SOURCE_COLORS: RefCell<SourceColors> = RefCell::new(SourceColors::default());
}

/// The registry behind [`SOURCE_COLORS`]. `rules` is class → CSS colour text;
/// `unparseable` is the debug-once set.
#[derive(Default)]
struct SourceColors {
    provider: Option<gtk::CssProvider>,
    /// Whether [`Self::provider`] has been handed to a `gdk::Display`. Tracked
    /// separately from the `Option` because the two can legitimately disagree:
    /// a provider built while `Display::default()` was `None` carries every
    /// rule and paints nothing, and folding the install into the provider's
    /// construction would cache that orphan for the rest of the session. The
    /// install is retried on each reload until it lands (#1223 review, LOW-9).
    installed: bool,
    rules: BTreeMap<String, String>,
    unparseable: std::collections::BTreeSet<String>,
}

/// Resolve `color` (an EDS `[Calendar] Color=` value) to a CSS class that paints
/// a dot in it, registering the rule on the shared provider the first time that
/// colour is seen. Returns `None` — so the caller falls back to the hash
/// palette — when there is no colour, or when GTK itself can't parse the one
/// EDS stored.
///
/// The class is keyed by the **parsed** RGBA, not the input string, so
/// `#FF8800` and `#ff8800` are one rule; and the rule's value is written as
/// `rgba(…)` from that same parse rather than by echoing the input, so nothing
/// GTK's own parser rejected can ever reach the stylesheet.
fn source_color_class(color: Option<&str>) -> Option<String> {
    let color = color?;
    let Ok(rgba) = gtk::gdk::RGBA::parse(color) else {
        SOURCE_COLORS.with_borrow_mut(|state| {
            if state.unparseable.insert(color.to_owned()) {
                tracing::debug!(
                    color,
                    "calendar: source colour is not one GTK can parse; \
                     falling back to the name-hashed palette"
                );
            }
        });
        return None;
    };
    let quad = rgba_quad(&rgba);
    let class = source_color_class_name(quad);
    SOURCE_COLORS.with_borrow_mut(|state| {
        if !state.rules.contains_key(&class) {
            state
                .rules
                .insert(class.clone(), source_color_css_value(quad));
            reload_source_color_provider(state);
        }
    });
    Some(class)
}

/// A `gdk::RGBA` (channels in `0.0..=1.0`) as an `[r, g, b, a]` byte quad —
/// the single quantisation both the class name and the rule it names derive
/// from, so the two cannot drift. Alpha is **kept**, unlike
/// `plugins::pump`'s `rgba_to_bytes`: a calendar's `#rrggbbaa` may legitimately
/// be translucent.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn rgba_quad(rgba: &gtk::gdk::RGBA) -> [u8; 4] {
    // Each channel is clamped to 0.0..=1.0 then ×255 → 0.0..=255.0 and rounded,
    // so the cast is exact (the idiom `plugins::pump::rgba_to_bytes` uses).
    let chan = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        chan(rgba.red()),
        chan(rgba.green()),
        chan(rgba.blue()),
        chan(rgba.alpha()),
    ]
}

/// `ts-cal-src-rrggbbaa` for a quantised colour.
fn source_color_class_name([r, g, b, a]: [u8; 4]) -> String {
    format!("{SOURCE_COLOR_CLASS_PREFIX}{r:02x}{g:02x}{b:02x}{a:02x}")
}

/// The CSS colour text for a quantised colour: `rgba(r,g,b,a)` with the
/// channels GTK itself parsed. Written out rather than echoing the source
/// string, so an exotic (but parseable) spelling still lands as something GTK's
/// CSS parser accepts — and so nothing EDS stored reaches the stylesheet
/// verbatim.
fn source_color_css_value([r, g, b, a]: [u8; 4]) -> String {
    let alpha = f64::from(a) / 255.0;
    format!("rgba({r},{g},{b},{alpha:.3})")
}

/// Rebuild the shared provider's sheet from `state.rules` and, until it lands,
/// install it on the default display.
///
/// Installed at `STYLE_PROVIDER_PRIORITY_USER` — the same *priority* the
/// shell's own `style.css` (and its `.ts-cal-color-N` palette) holds. Equal
/// priority is not equal authority, though: GTK's cascade appends an
/// equal-priority provider *after* the ones already installed and consults the
/// list from the end, so this one — installed lazily, at the first coloured row,
/// long after `app.rs` loads `style.css` — wins any property both declare
/// (#1223 review, LOW-7). That is inert today and must stay a deliberate fact
/// rather than an accident: a dot carries the palette class or a source class,
/// never both, and nothing else in either sheet declares a background on
/// `.ts-cal-src-*`. A future rule that *does* want to beat these (the month
/// grid's `.ts-cal-day-selected .ts-cal-event-dot`, say) cannot rely on
/// specificity alone — measure it.
fn reload_source_color_provider(state: &mut SourceColors) {
    use std::fmt::Write as _;

    let mut sheet = String::new();
    for (class, value) in &state.rules {
        // Writing to a `String` is infallible; the `Result` exists only to
        // satisfy the `fmt::Write` signature.
        let _ = writeln!(sheet, ".{class} {{ background: {value}; }}");
    }
    let provider = state.provider.get_or_insert_with(gtk::CssProvider::new);
    provider.load_from_string(&sheet);
    // Not folded into the construction above: see `SourceColors::installed`.
    if !state.installed
        && let Some(display) = gtk::gdk::Display::default()
    {
        gtk::style_context_add_provider_for_display(
            &display,
            &*provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER,
        );
        state.installed = true;
    }
}

// ── Upcoming-list row builder + helpers ──────────────────────────────────────

/// Format just the time portion of an event for the upcoming-list subtitle:
/// all-day → `"All day"`, timed same-day → `"HH:MM – HH:MM"` (en-dash),
/// timed same start==end → `"HH:MM"`. Location is intentionally excluded
/// (meeting join-URLs cause too much noise in the compact list — issue #101).
/// Each time reads in the zone the event carries (the calendar pass's).
fn format_time_subtitle(ev: &CalendarEvent) -> String {
    if ev.all_day {
        return "All day".to_string();
    }
    let start_str = ev.start.strftime("%H:%M").to_string();
    let end_str = ev.end.strftime("%H:%M").to_string();
    if start_str == end_str {
        start_str
    } else {
        format!("{start_str}\u{2013}{end_str}")
    }
}

/// Build an `adw::ActionRow` for a single calendar event. The prefix is a
/// colored dot: the **source's own** colour when EDS has one for that calendar
/// (`calendar_color`, #1223 item 1), else the palette class keyed by
/// `calendar_name`. The subtitle shows the time only (no location — join-URLs
/// are too noisy in this compact list). The row is activatable: clicking it
/// launches `gnome-calendar` (graceful if absent).
fn build_calendar_row(ev: &CalendarEvent) -> adw::ActionRow {
    let subtitle = format_time_subtitle(ev);

    // AdwActionRow renders title/subtitle as Pango markup, so an unescaped
    // `&`/`<`/`>` in a summary silently blanks the field (#30).
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&ev.summary).as_str())
        .subtitle(glib::markup_escape_text(&subtitle).as_str())
        .activatable(true)
        .build();
    row.set_subtitle_lines(1);
    row.set_title_lines(1);

    row.connect_activated(|_row| {
        launch_gnome_calendar();
    });

    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("ts-cal-source-dot");
    // The source's own colour wins; the hash palette is what a calendar with no
    // `[Calendar] Color=` (or one GTK can't parse) falls back to. Exactly one of
    // the two classes is ever added, so their CSS rules never compete.
    match source_color_class(ev.calendar_color.as_deref()) {
        Some(class) => dot.add_css_class(&class),
        None => dot.add_css_class(color_class_for_calendar(&ev.calendar_name)),
    }
    dot.set_valign(gtk::Align::Center);
    dot.set_halign(gtk::Align::Center);
    row.add_prefix(&dot);

    row
}

/// Launch gnome-calendar via its registered `gio::AppInfo` desktop entry
/// instead of shelling out to the `gnome-calendar` binary with
/// `std::process::Command` + a reaper thread — `gio` tracks and reaps the
/// child itself, so no thread is needed here.
///
/// `gio::DesktopAppInfo` is not available in the gio 0.22 bindings this
/// workspace vendors (see `components/desktop_entry.rs`'s module doc for the
/// same constraint), so this scans `gio::AppInfo::all()` for the desktop id
/// instead ([`gnome_calendar_entry`]). Logs a warning if the desktop entry
/// isn't installed or the launch otherwise fails; never panics.
fn launch_gnome_calendar() {
    let Some(app) = gnome_calendar_entry() else {
        tracing::warn!("gnome-calendar desktop entry not found");
        return;
    };
    if let Err(e) = app.launch(&[], gio::AppLaunchContext::NONE) {
        tracing::warn!(error = %e, "could not launch gnome-calendar");
    }
}

/// gnome-calendar's desktop-file id.
const GNOME_CALENDAR_DESKTOP_ID: &str = "org.gnome.Calendar.desktop";

/// gnome-calendar's installed desktop entry, through
/// `components::desktop_entry::listed` — the shell's one gio lookup by id,
/// which skips a desktop file whose name is not UTF-8 instead of panicking a
/// debug build on it, as the `info.id()` walk this used to spell out did when
/// the entry was missing (#1441).
fn gnome_calendar_entry() -> Option<gio::AppInfo> {
    crate::components::desktop_entry::listed(GNOME_CALENDAR_DESKTOP_ID)
}

/// How long a clicked day's matching row stays highlighted.
const FLASH_DURATION: std::time::Duration = std::time::Duration::from_millis(1500);

fn flash_row_highlight(row: &gtk::Widget) {
    flash_row_highlight_for(row, FLASH_DURATION);
}

/// The body of [`flash_row_highlight`], with the timer length as a parameter
/// so a test can run the timeout to completion instead of waiting 1.5 s.
///
/// The timeout holds the row **weakly** (#1176). A strong clone kept it alive
/// for the whole 1.5 s window regardless of what happened in between — and
/// `rebuild_upcoming_list` tears the list down on every `calendar::events()`
/// emission and every minute tick, so a click followed by a refresh left a
/// retired row alive with a timer pointing at it. Nothing crashed (the row was
/// already unparented), but the row, its labels and its dot row all sat on the
/// heap until the timer fired.
fn flash_row_highlight_for(row: &gtk::Widget, duration: std::time::Duration) {
    use hytte::gtk::prelude::WidgetExt;
    row.add_css_class("ts-cal-day-hit");
    let row_for_clear = row.downgrade();
    glib::timeout_add_local_once(duration, move || {
        if let Some(row) = row_for_clear.upgrade() {
            row.remove_css_class("ts-cal-day-hit");
        }
    });
}

/// Zones for the DST tests here and in `widgets::tasks` (#1554, #1694): the
/// host tzdb's as jiff reads it (`TZDIR`, else the standard zoneinfo
/// directories), and Havana's 2026 rules as a POSIX string. Plus a
/// fixed-offset `TZif` file, for a test that changes the system zone under a
/// running process (#1703).
#[cfg(test)]
pub(super) mod tz_fixtures {
    use jiff::tz::TimeZone;

    /// America/Havana under the rules it kept until tzdb 2026: CST (−05:00)
    /// and CDT (−04:00), springing forward at 00:00 on the second Sunday of
    /// March and falling back at 01:00 CDT on the first Sunday of November.
    /// So 2026-03-08 skips 00:00 and 2026-11-01 has it twice. tzdb 2026
    /// dropped Havana's 2026 fall-back, so the IANA zone no longer has that
    /// doubled midnight (#1685); as a POSIX rule the fixture is the rule the
    /// tests are about, whatever tzdb the host has.
    pub(in crate::widgets) fn havana() -> TimeZone {
        TimeZone::posix("CST5CDT,M3.2.0/0,M11.1.0/1").expect("a POSIX TZ string")
    }

    /// The host tzdb's zone `name`, or `None` with a skip line where jiff
    /// finds no zoneinfo. Under `TROLLSHELL_REQUIRE_TZDATA=1` (the test
    /// checks, #1595) that is a failure naming `TZDIR` instead, on the
    /// `TROLLSHELL_REQUIRE_GL` precedent: a skip reads as a pass.
    pub(in crate::widgets) fn tzdb_zone_or_skip(name: &str) -> Option<TimeZone> {
        match TimeZone::get(name) {
            Ok(tz) => Some(tz),
            Err(e) => {
                let required =
                    std::env::var_os("TROLLSHELL_REQUIRE_TZDATA").is_some_and(|want| want == "1");
                assert!(
                    !required,
                    "TROLLSHELL_REQUIRE_TZDATA=1, but jiff cannot read the zone {name} ({e}): \
                     no zoneinfo under TZDIR={:?} or the system zoneinfo paths",
                    std::env::var_os("TZDIR")
                );
                eprintln!("skipped: jiff cannot read the zone {name} here ({e})");
                None
            }
        }
    }

    /// A `TZif` file (RFC 8536, version 1) for a zone `utoff` seconds east of
    /// UTC all year: no transitions, one local time type. What a re-exec'd
    /// child's `TZ` names, so the system zone can change under a running
    /// process without any tzdata.
    pub(in crate::widgets) fn fixed_offset_tzif(utoff: i32) -> Vec<u8> {
        let mut tzif = b"TZif".to_vec();
        tzif.push(0); // version 1
        tzif.extend_from_slice(&[0; 15]);
        // isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt
        for count in [0_u32, 0, 0, 0, 1, 4] {
            tzif.extend_from_slice(&count.to_be_bytes());
        }
        tzif.extend_from_slice(&utoff.to_be_bytes());
        tzif.extend_from_slice(&[0, 0]); // isdst, designation index
        tzif.extend_from_slice(b"TST\0");
        tzif
    }

    /// The instant `y-m-d h:00` UTC.
    pub(in crate::widgets) fn utc(y: i16, m: i8, d: i8, h: i8) -> jiff::Timestamp {
        jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(y, m, d).at(h, 0, 0, 0))
            .unwrap()
    }

    /// `y-m-d h:00` on `tz`'s clocks, an hour that happens once.
    pub(in crate::widgets) fn zoned(
        tz: &TimeZone,
        y: i16,
        m: i8,
        d: i8,
        h: i8,
    ) -> jiff::ZonedDateTime {
        tz.to_ambiguous_zoned_datetime(jiff::civil::date(y, m, d).at(h, 0, 0, 0))
            .unambiguous()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::{Weekday, date};
    use jiff::tz::TimeZone;
    use jiff::{SignedDuration, ZonedDateTime};

    /// A wall clock in the system zone for a test's `now`/event boundaries,
    /// one that happens once.
    fn ldt(date: Date, hour: i8, min: i8, sec: i8) -> ZonedDateTime {
        TimeZone::system()
            .to_ambiguous_zoned_datetime(date.at(hour, min, sec, 0))
            .unambiguous()
            .unwrap()
    }

    /// `day` plus `n` calendar days.
    fn plus_days(day: Date, n: i64) -> Date {
        day.checked_add(n.days()).unwrap()
    }

    #[test]
    fn grid_origin_lands_on_monday_at_or_before_first_of_month() {
        // May 2026 starts on a Friday. The grid's cell 0 should be Mon Apr 27.
        let origin = grid_origin(2026, 5);
        assert_eq!(origin, date(2026, 4, 27));
        assert_eq!(origin.weekday(), Weekday::Monday);
    }

    #[test]
    fn grid_origin_for_month_starting_monday_is_the_first() {
        // June 2026 starts on a Monday.
        let origin = grid_origin(2026, 6);
        assert_eq!(origin, date(2026, 6, 1));
    }

    /// **December 9999's cells past the last date stand for none** (#1715
    /// review): the grid runs from Monday 29 November to the 31st in 33
    /// cells, and the nine after it would be January 10000, which jiff has
    /// no date for. They saturated to the 31st and were painted as the
    /// month's own, so selecting the 31st marked all ten. Now they are
    /// another month's and never today or selected, and only the real 31st
    /// is marked. Every other month has a date in every cell, the first one
    /// jiff has (−9999-01-01, a Monday) included.
    #[test]
    fn the_grid_cells_past_the_last_date_are_another_months_and_never_selected() {
        let last = date(9999, 12, 31);
        let origin = grid_origin(9999, 12);
        let days: Vec<Option<Date>> = (0..42).map(|i| grid_day(origin, i)).collect();
        assert_eq!(days[0], Some(date(9999, 11, 29)), "fixture");
        assert_eq!(days[32], Some(last), "fixture");
        assert!(days[33..].iter().all(Option::is_none), "{days:?}");

        let classes: Vec<Vec<&str>> = days
            .iter()
            .map(|day| cell_classes(*day, 12, last, Some(last)))
            .collect();
        assert_eq!(classes[0], ["ts-cal-day-othermonth"]);
        assert_eq!(classes[31], Vec::<&str>::new());
        assert_eq!(classes[32], ["ts-cal-day-today", "ts-cal-day-selected"]);
        for (i, past_the_end) in classes.iter().enumerate().skip(33) {
            assert_eq!(past_the_end, &["ts-cal-day-othermonth"], "cell {i}");
        }
        let selected = classes
            .iter()
            .filter(|c| c.contains(&"ts-cal-day-selected"))
            .count();
        assert_eq!(selected, 1, "only the real 31st is selected");

        for (year, month) in [(2026, 12), (9999, 11), (-9999, 1)] {
            let origin = grid_origin(year, month);
            assert!(
                (0..42).all(|i| grid_day(origin, i).is_some()),
                "{year}-{month}"
            );
        }
        assert_eq!(grid_origin(-9999, 1), date(-9999, 1, 1), "a Monday");
    }

    /// **Weekday numbering is unchanged (#1696)**: chrono's
    /// `num_days_from_monday` became jiff's `to_monday_zero_offset`, and a
    /// month starting on each weekday puts the same Monday in cell 0. The
    /// literals are what the chrono version answered on `main` (a month that
    /// starts on a Sunday, the case a Sunday-zero or a one-based numbering
    /// gets wrong, is the first row). Then every month of 1600, whose firsts
    /// fall on all seven weekdays; March of 1900, 2000 and 2100, after a
    /// non-leap, a leap and a non-leap February; and December 2399: chrono's
    /// own answers, printed by one last run of the differential that held
    /// every month from 1600 to 2400 to it until #1698.
    #[test]
    fn grid_origin_numbers_weekdays_from_monday_as_chrono_did() {
        for ((year, month), want) in [
            ((2026, 3), date(2026, 2, 23)),
            ((2026, 5), date(2026, 4, 27)),
            ((2026, 6), date(2026, 6, 1)),
            ((2026, 2), date(2026, 1, 26)),
            ((2027, 8), date(2027, 7, 26)),
            ((1, 1), date(1, 1, 1)),
            ((9999, 12), date(9999, 11, 29)),
            // 1600, a month at a time: Saturday, Tuesday, Wednesday,
            // Saturday, Monday, Thursday, Saturday, Tuesday, Friday, Sunday,
            // Wednesday, Friday.
            ((1600, 1), date(1599, 12, 27)),
            ((1600, 2), date(1600, 1, 31)),
            ((1600, 3), date(1600, 2, 28)),
            ((1600, 4), date(1600, 3, 27)),
            ((1600, 5), date(1600, 5, 1)),
            ((1600, 6), date(1600, 5, 29)),
            ((1600, 7), date(1600, 6, 26)),
            ((1600, 8), date(1600, 7, 31)),
            ((1600, 9), date(1600, 8, 28)),
            ((1600, 10), date(1600, 9, 25)),
            ((1600, 11), date(1600, 10, 30)),
            ((1600, 12), date(1600, 11, 27)),
            ((1900, 3), date(1900, 2, 26)),
            ((2000, 3), date(2000, 2, 28)),
            ((2100, 3), date(2100, 3, 1)),
            ((2399, 12), date(2399, 11, 29)),
        ] {
            assert_eq!(grid_origin(year, month), want, "{year}-{month}");
        }
    }

    #[test]
    fn prev_next_month_wrap_year_boundaries() {
        assert_eq!(prev_month(2026, 1), (2025, 12));
        assert_eq!(next_month(2026, 12), (2027, 1));
        assert_eq!(prev_month(2026, 5), (2026, 4));
        assert_eq!(next_month(2026, 5), (2026, 6));
    }

    #[test]
    fn color_index_is_deterministic_per_name() {
        let a1 = color_index_for_calendar("work@example.com");
        let a2 = color_index_for_calendar("work@example.com");
        assert_eq!(a1, a2);
        assert!(a1 < PALETTE_SIZE);
    }

    #[test]
    fn color_index_distributes_across_palette() {
        // Sample names should land on more than one index — guards
        // against a hash collapse.
        let names = [
            "personal",
            "work",
            "shared-team",
            "birthdays",
            "holidays",
            "school",
            "fitness",
            "side-project",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for n in names {
            seen.insert(color_index_for_calendar(n));
        }
        assert!(seen.len() > 1, "hash collapsed to one bucket");
    }

    #[test]
    fn month_label_formats_as_full_name_plus_year() {
        assert_eq!(month_label_text(2026, 5), "May 2026");
        assert_eq!(month_label_text(2026, 12), "December 2026");
    }

    /// **The grid header is byte-identical (#1696).** The literals are what
    /// chrono's `%B %Y` wrote on `main` for these months, the zero-padded,
    /// zero and negative years among them, and a month that is no date
    /// (empty). Then every month's full name, and years of each width either
    /// side of zero down to jiff's first: chrono's own answers, printed by one
    /// last run of the differential that held every month of every year jiff
    /// has to it until #1698.
    #[test]
    fn month_label_matches_the_chrono_labels() {
        for ((year, month), want) in [
            ((2026, 5), "May 2026"),
            ((2026, 12), "December 2026"),
            ((999, 1), "January 0999"),
            ((1, 1), "January 0001"),
            ((9999, 12), "December 9999"),
            ((0, 6), "June 0000"),
            ((-1, 2), "February -0001"),
            ((2026, 13), ""),
            ((2026, 0), ""),
            ((1900, 1), "January 1900"),
            ((1900, 2), "February 1900"),
            ((1900, 3), "March 1900"),
            ((1900, 4), "April 1900"),
            ((1900, 5), "May 1900"),
            ((1900, 6), "June 1900"),
            ((1900, 7), "July 1900"),
            ((1900, 8), "August 1900"),
            ((1900, 9), "September 1900"),
            ((1900, 10), "October 1900"),
            ((1900, 11), "November 1900"),
            ((1900, 12), "December 1900"),
            ((-9999, 1), "January -9999"),
            ((-999, 3), "March -0999"),
            ((-10, 7), "July -0010"),
            ((9, 9), "September 0009"),
            ((10, 10), "October 0010"),
            ((99, 11), "November 0099"),
            ((1000, 8), "August 1000"),
        ] {
            assert_eq!(month_label_text(year, month), want, "{year}-{month}");
        }
    }

    /// **The Upcoming list's day headers are byte-identical (#1696).** The
    /// literals are what chrono's `%a %-d %b` (and the "Today"/"Tomorrow"
    /// arms) wrote on `main` for these days against 2026-07-22, the day
    /// before, a single-digit day and a year end among them. Then, against a
    /// "today" far from them, the firsts of 1900's months (every weekday and
    /// every month), 1900's 28 February (not a leap year), the days either
    /// side of the epoch, 2000's leap day and 2099's last day, and "Tomorrow"
    /// across both kinds of century end: chrono's own answers, printed by one
    /// last run of the differential that held every day from 1900 to 2100 to
    /// it until #1698.
    #[test]
    fn day_header_label_matches_the_chrono_labels() {
        let today = date(2026, 7, 22);
        for (day, want) in [
            (date(2026, 7, 22), "Today"),
            (date(2026, 7, 23), "Tomorrow"),
            (date(2026, 7, 24), "Fri 24 Jul"),
            (date(2026, 7, 21), "Tue 21 Jul"),
            (date(2026, 8, 5), "Wed 5 Aug"),
            (date(2026, 12, 31), "Thu 31 Dec"),
            (date(2027, 1, 1), "Fri 1 Jan"),
            (date(2026, 3, 1), "Sun 1 Mar"),
        ] {
            assert_eq!(day_header_label(day, today), want, "{day}");
        }
        assert_eq!(
            day_header_label(date(2027, 1, 1), date(2026, 12, 31)),
            "Tomorrow"
        );
        let far = date(2500, 1, 1);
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
            assert_eq!(day_header_label(day, far), want, "{day}");
        }
        for (today, day) in [
            (date(1900, 2, 28), date(1900, 3, 1)),
            (date(1969, 12, 31), date(1970, 1, 1)),
            (date(2000, 2, 28), date(2000, 2, 29)),
            (date(2000, 2, 29), date(2000, 3, 1)),
            (date(2099, 12, 31), date(2100, 1, 1)),
        ] {
            assert_eq!(
                day_header_label(day, today),
                "Tomorrow",
                "{day} against {today}"
            );
        }
    }

    /// **The Upcoming list's event subtitle is byte-identical (#1696)**: the
    /// literals are what chrono's `%H:%M` gave on `main` for these events
    /// (an en dash between two times, one time when they are equal, "All
    /// day"), and every minute of a day reads as a hand-built `HH:MM`, in
    /// the zone the event carries.
    #[test]
    fn format_time_subtitle_matches_the_chrono_labels() {
        let cet = TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let ev = |(sh, sm): (i8, i8), (eh, em): (i8, i8), all_day: bool| {
            let at = |h, m| {
                cet.to_zoned_datetime(date(2026, 7, 22).at(h, m, 0, 0))
                    .unwrap()
            };
            CalendarEvent {
                start: at(sh, sm),
                end: at(eh, em),
                all_day,
                ..make_event(date(2026, 7, 22))
            }
        };
        for (start, end, all_day, want) in [
            ((9, 0), (10, 30), false, "09:00\u{2013}10:30"),
            ((9, 5), (9, 5), false, "09:05"),
            ((0, 0), (23, 59), false, "00:00\u{2013}23:59"),
            ((0, 0), (0, 0), true, "All day"),
            ((23, 0), (23, 59), false, "23:00\u{2013}23:59"),
        ] {
            assert_eq!(format_time_subtitle(&ev(start, end, all_day)), want);
        }
        let plus_3 = jiff::tz::Offset::from_seconds(3 * 3600)
            .unwrap()
            .to_time_zone();
        for minute in 0..24 * 60 {
            let (h, m) = (minute / 60, minute % 60);
            // 3 hours ahead of UTC: the subtitle reads the event's zone.
            let at =
                jiff::Timestamp::from_second(1_784_678_400 + i64::from(minute) * 60 - 3 * 3600)
                    .unwrap()
                    .to_zoned_datetime(plus_3.clone());
            let event = CalendarEvent {
                start: at.clone(),
                end: at,
                ..make_event(date(2026, 7, 22))
            };
            assert_eq!(format_time_subtitle(&event), format!("{h:02}:{m:02}"));
        }
    }

    // ── bucket_events_from_anchor tests (#36, #100) ───────────────────────────

    fn make_event(start: Date) -> CalendarEvent {
        let dt = ldt(start, 9, 0, 0);
        CalendarEvent {
            uid: start.to_string(),
            summary: "test".into(),
            start: dt.clone(),
            end: dt.checked_add(SignedDuration::from_hours(1)).unwrap(),
            location: None,
            all_day: false,
            calendar_name: "cal".into(),
            calendar_color: None,
        }
    }

    fn make_event_spanning(start: Date, end: Date) -> CalendarEvent {
        CalendarEvent {
            uid: format!("{start}-{end}"),
            summary: "spanning".into(),
            start: ldt(start, 9, 0, 0),
            end: ldt(end, 17, 0, 0),
            location: None,
            all_day: false,
            calendar_name: "cal".into(),
            calendar_color: None,
        }
    }

    /// Build a 1-day all-day event for `day`. The iCalendar convention for
    /// all-day events is `DTEND = day + 1` at 00:00 (exclusive upper bound).
    fn make_allday_event(day: Date) -> CalendarEvent {
        let system = TimeZone::system();
        CalendarEvent {
            uid: format!("allday-{day}"),
            summary: "all-day".into(),
            start: calendar::local_midnight(day, &system),
            // iCal DTEND for a 1-day all-day event is the *next* day at 00:00.
            end: calendar::local_midnight(plus_days(day, 1), &system),
            location: None,
            all_day: true,
            calendar_name: "cal".into(),
            calendar_color: None,
        }
    }

    #[test]
    fn anchor_today_shows_all_upcoming() {
        // When anchor == today (the default), all events are shown on their
        // actual start dates. `now` is midnight so the #389 live-clock
        // threshold doesn't interfere with this pre-existing scenario.
        let today = date(2026, 6, 17);
        let now = ldt(today, 0, 0, 0);
        let ev_today = make_event(today);
        let ev_tomorrow = make_event(plus_days(today, 1));
        let ev_next_week = make_event(plus_days(today, 7));

        let evs = vec![ev_today.clone(), ev_tomorrow.clone(), ev_next_week.clone()];
        let by_day = bucket_events_from_anchor(&evs, today, &now);

        let days: Vec<Date> = by_day.keys().copied().collect();
        assert_eq!(days.len(), 3);
        assert_eq!(days[0], today);
        assert_eq!(days[1], plus_days(today, 1));
        assert_eq!(days[2], plus_days(today, 7));
    }

    #[test]
    fn anchor_future_day_excludes_fully_past_short_events() {
        // When user clicks a day 3 days out, a short event (1h) that started
        // and ended on today must be fully excluded — NOT clamped to anchor.
        let today = date(2026, 6, 17);
        let anchor = plus_days(today, 3);
        // `now` stays on `today`, distinct from `anchor`, so this exercises
        // the browsed-day (midnight-cutoff) path, not the #389 live-clock one.
        let now = ldt(today, 12, 0, 0);
        // ev_today: 1h event today; fully ends before anchor.
        let ev_today = make_event(today);
        let ev_anchor = make_event(anchor);
        let ev_later = make_event(plus_days(anchor, 2));

        let evs = vec![ev_today, ev_anchor.clone(), ev_later.clone()];
        let by_day = bucket_events_from_anchor(&evs, anchor, &now);

        // ev_today fully ended before anchor → excluded entirely.
        assert!(
            !by_day.contains_key(&today),
            "fully-past event must be excluded from upcoming list"
        );
        // anchor and anchor+2d should be present.
        assert!(by_day.contains_key(&anchor));
        assert!(by_day.contains_key(&plus_days(anchor, 2)));
        // No day before the anchor.
        for d in by_day.keys() {
            assert!(*d >= anchor, "found pre-anchor day {d}");
        }
    }

    #[test]
    fn anchor_multiday_ongoing_event_buckets_under_anchor() {
        // A multi-day event that started before the anchor but ends on/after
        // it (e.g. a conference that began yesterday) should appear under the
        // anchor day — it is still ongoing.
        let today = date(2026, 6, 17);
        let anchor = plus_days(today, 2);
        let now = ldt(today, 12, 0, 0);

        // Event spans today → anchor+1: it is still running at the anchor.
        let ev_ongoing = make_event_spanning(today, plus_days(anchor, 1));

        let evs = vec![ev_ongoing];
        let by_day = bucket_events_from_anchor(&evs, anchor, &now);

        // Must be bucketed under anchor, not under today.
        assert!(
            by_day.contains_key(&anchor),
            "ongoing event must appear under anchor"
        );
        assert!(
            !by_day.contains_key(&today),
            "ongoing event must not appear under pre-anchor day"
        );
    }

    #[test]
    fn anchor_fully_past_multiday_event_excluded() {
        // A multi-day event that ended before the anchor is fully past and
        // must be excluded from the list (issue #100: past events in the feed
        // must not pollute the Upcoming list).
        let today = date(2026, 6, 17);
        let anchor = plus_days(today, 3);
        let now = ldt(today, 12, 0, 0);

        // Event ended yesterday (before anchor).
        let ev_past = make_event_spanning(plus_days(today, -2), plus_days(today, -1));

        let evs = vec![ev_past];
        let by_day = bucket_events_from_anchor(&evs, anchor, &now);

        assert!(
            by_day.is_empty(),
            "fully-past multi-day event must be excluded"
        );
    }

    /// Regression for the strict-`<` bug: a 1-day all-day event on the day
    /// before the anchor has `end == anchor 00:00 == anchor_day_start`.  With
    /// the old `<` it leaked into the anchor section; with `<=` it is excluded.
    #[test]
    fn allday_event_ending_exactly_at_anchor_midnight_is_excluded() {
        let anchor = date(2026, 6, 17);
        let yesterday = plus_days(anchor, -1);
        // `now` is 5 days after the browsed anchor, so this exercises the
        // midnight-of-anchor path, not the #389 live-clock one.
        let now = ldt(plus_days(anchor, 5), 12, 0, 0);
        // 1-day all-day event for yesterday: end = anchor 00:00.
        let ev_yesterday = make_allday_event(yesterday);
        let evs = [ev_yesterday];
        let by_day = bucket_events_from_anchor(&evs, anchor, &now);
        assert!(
            by_day.is_empty(),
            "all-day event ending exactly at anchor midnight must be excluded"
        );
    }

    /// Complement: a 1-day all-day event *on* the anchor day has
    /// `end == anchor+1 00:00 > anchor_day_start` — it must be kept.
    #[test]
    fn allday_event_on_anchor_day_is_kept() {
        let anchor = date(2026, 6, 17);
        let now = ldt(plus_days(anchor, 5), 12, 0, 0);
        let ev_anchor = make_allday_event(anchor);
        let evs = [ev_anchor];
        let by_day = bucket_events_from_anchor(&evs, anchor, &now);
        assert!(
            by_day.contains_key(&anchor),
            "all-day event on the anchor day must appear in the list"
        );
    }

    #[test]
    fn anchor_empty_events_gives_empty_map() {
        let anchor = date(2026, 6, 17);
        let now = ldt(anchor, 0, 0, 0);
        let by_day = bucket_events_from_anchor(&[], anchor, &now);
        assert!(by_day.is_empty());
    }

    // ── #389: hide fully-past events from the "today" Upcoming view ──────────

    #[test]
    fn anchor_today_now_threshold_hides_fully_elapsed_event() {
        // When anchor is today, an event that has fully ended relative to the
        // live clock must be hidden even though it's well after the anchor's
        // midnight (the pre-#389 cutoff).
        let today = date(2026, 6, 17);
        let ev_earlier = make_event(today); // 09:00–10:00
        let now = ldt(today, 14, 0, 0); // 14:00 — event is long over.

        let evs = vec![ev_earlier];
        let by_day = bucket_events_from_anchor(&evs, today, &now);

        assert!(
            by_day.is_empty(),
            "fully-elapsed event on the anchor day must be hidden once past `now`"
        );
    }

    #[test]
    fn anchor_today_now_threshold_keeps_in_progress_event() {
        // An event you're currently in (end > now) must stay visible until it
        // ends — the triage's chosen semantics (cutoff on `end`, not `start`).
        let today = date(2026, 6, 17);
        let ev_in_progress = make_event(today); // 09:00–10:00
        let now = ldt(today, 9, 30, 0); // 09:30 — mid-event.

        let evs = vec![ev_in_progress];
        let by_day = bucket_events_from_anchor(&evs, today, &now);

        assert!(
            by_day.contains_key(&today),
            "in-progress event must remain visible until it ends"
        );
    }

    #[test]
    fn anchor_today_event_ending_exactly_at_now_is_hidden() {
        // `end <= now` (not strict `<`) so an event ending at this instant
        // already reads as over, matching the anchor-midnight `<=` convention.
        let today = date(2026, 6, 17);
        let ev = make_event(today); // ends 10:00
        let now = ldt(today, 10, 0, 0);

        let evs = vec![ev];
        let by_day = bucket_events_from_anchor(&evs, today, &now);

        assert!(
            by_day.is_empty(),
            "event ending exactly at `now` must be hidden"
        );
    }

    #[test]
    fn browsing_past_day_uses_midnight_not_live_clock() {
        // Navigating to a past/other day (anchor != now's date) must keep the
        // midnight-of-anchor cutoff — browsing still shows that day's full
        // set even though the event is long over relative to the live clock.
        let anchor = date(2026, 6, 10);
        let ev = make_event(anchor); // 09:00–10:00 on the browsed day.
        let now = ldt(plus_days(anchor, 5), 14, 0, 0);

        let evs = vec![ev];
        let by_day = bucket_events_from_anchor(&evs, anchor, &now);

        assert!(
            by_day.contains_key(&anchor),
            "browsed day's events must stay visible regardless of the live clock"
        );
    }

    // ── browse_threshold in a real zone (#1554) ───────────────────────────────
    //
    // `bucket_events_from_anchor` runs in the system zone, which is UTC on a
    // CI host, so its cutoff is driven here through `browse_threshold` with
    // explicit zones instead: IANA ones from the host tzdb, and Havana's 2026
    // rules as a POSIX string (`tz_fixtures`).

    use super::tz_fixtures::{fixed_offset_tzif, havana, tzdb_zone_or_skip, utc, zoned};

    #[test]
    fn browsing_a_day_whose_midnight_is_skipped_cuts_off_at_its_first_instant() {
        // Santiago skips 00:00 on Sunday 2026-09-06 (00:00 -04 -> 01:00 -03).
        // Browsing it from a week later must cut off where that day starts,
        // not at the live clock, which would hide the whole day.
        let Some(tz) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        let anchor = jiff::civil::date(2026, 9, 6);
        let now = zoned(&tz, 2026, 9, 13, 14);
        assert_eq!(
            browse_threshold(anchor, &now).timestamp(),
            utc(2026, 9, 6, 4)
        );
    }

    #[test]
    fn browsing_a_day_whose_midnight_is_doubled_cuts_off_at_the_earlier_one() {
        // Havana's 00:00 happens twice on 2026-11-01 (04:00Z CDT, 05:00Z CST).
        let tz = havana();
        let anchor = jiff::civil::date(2026, 11, 1);
        let now = zoned(&tz, 2026, 11, 8, 14);
        assert_eq!(
            browse_threshold(anchor, &now).timestamp(),
            utc(2026, 11, 1, 4)
        );
    }

    #[test]
    fn browse_threshold_is_midnight_on_an_ordinary_day_and_now_on_today() {
        let Some(tz) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        let anchor = jiff::civil::date(2026, 6, 10);
        let now = zoned(&tz, 2026, 6, 15, 14);
        assert_eq!(
            browse_threshold(anchor, &now).timestamp(),
            utc(2026, 6, 10, 4)
        );
        // On the gap day itself the cutoff is the live clock, as for any today.
        let gap_now = zoned(&tz, 2026, 9, 6, 14);
        assert_eq!(browse_threshold(gap_now.date(), &gap_now), gap_now);
    }

    /// Browsing a past day keeps an event that ended a second into it and
    /// drops one that ended exactly at its start, to the second: the cutoff
    /// `browse_threshold` names is the one `bucket_events_from_anchor`
    /// compares with. (Until #1696 it crossed from jiff to chrono on the way,
    /// and this pinned the crossing.)
    #[test]
    fn a_browsed_day_cuts_off_exactly_at_its_start() {
        let day = date(2026, 11, 1);
        let now = ldt(date(2026, 11, 8), 14, 0, 0);
        let start = browse_threshold(day, &now);
        assert_eq!(start, calendar::local_midnight(day, now.time_zone()));
        let ending = |end: ZonedDateTime| CalendarEvent {
            start: end.checked_sub(SignedDuration::from_hours(1)).unwrap(),
            end,
            ..make_event(day)
        };
        let a_second_in = start.checked_add(SignedDuration::from_secs(1)).unwrap();
        let evs = [ending(start.clone()), ending(a_second_in.clone())];
        let by_day = bucket_events_from_anchor(&evs, day, &now);
        let kept: Vec<_> = by_day.values().flatten().map(|e| e.end.clone()).collect();
        assert_eq!(kept, vec![a_second_in]);
    }

    /// **The drawer's "today" and its cutoff come from one clock read**
    /// (#1703 re-review): [`upcoming_plan`] takes today's date, the anchor
    /// and the cutoff all from the `now` it is handed: the instant the
    /// system zone reads 21:00 on 2026-07-22, in a zone 3 h 17 min east of
    /// the system zone's offset then, where it is already 00:17 on the 23rd.
    /// Today and the anchor are the 23rd, an event in progress since the
    /// 22nd (in that zone) is kept under the 23rd, and one that ended a
    /// second before `now` is dropped. Until #1696 "today" was chrono's
    /// `Local` and the cutoff jiff's cached zone, two reads; a plan reading
    /// today anywhere but `now` fails every row here.
    ///
    /// Both the instant and the zone are built from the system zone's own
    /// clock, so the system zone reads the 22nd and the handed one the 23rd
    /// in every host zone. They were 21:00Z and a fixed +03:17, and a host
    /// at +03:00 or east read the 23rd too, which failed the fixture check
    /// (#1715 review).
    #[test]
    fn the_upcoming_list_reads_today_and_its_cutoff_from_one_clock_read() {
        let system = TimeZone::system();
        let nine_pm = system
            .to_zoned_datetime(date(2026, 7, 22).at(21, 0, 0, 0))
            .unwrap();
        let handed =
            jiff::tz::Offset::from_seconds(nine_pm.offset().seconds() + 3 * 3600 + 17 * 60)
                .unwrap()
                .to_time_zone();
        let at = |second: i64| {
            nine_pm
                .timestamp()
                .checked_add(SignedDuration::from_secs(second))
                .unwrap()
                .to_zoned_datetime(handed.clone())
        };
        let now = at(0);
        assert_eq!(now.date(), date(2026, 7, 23), "fixture");
        assert_ne!(
            now.timestamp().to_zoned_datetime(system).date(),
            now.date(),
            "fixture: the system zone reads another date at that instant"
        );
        let in_progress = CalendarEvent {
            uid: "in-progress".into(),
            start: at(-1800),
            end: at(1800),
            ..make_event(date(2026, 7, 22))
        };
        let over = CalendarEvent {
            uid: "over".into(),
            start: at(-3600),
            end: at(-1),
            ..make_event(date(2026, 7, 22))
        };
        let evs = [in_progress, over];

        let plan = upcoming_plan(&evs, None, &now);
        assert_eq!(
            (plan.today, plan.anchor),
            (date(2026, 7, 23), date(2026, 7, 23))
        );
        let shown: Vec<(Date, Vec<&str>)> = plan
            .by_day
            .iter()
            .map(|(day, evs)| (*day, evs.iter().map(|e| e.uid.as_str()).collect()))
            .collect();
        assert_eq!(shown, [(date(2026, 7, 23), vec!["in-progress"])]);

        // A day the user picked is the anchor; today stays the clock's.
        let plan = upcoming_plan(&evs, Some(date(2026, 7, 22)), &now);
        assert_eq!(
            (plan.today, plan.anchor),
            (date(2026, 7, 23), date(2026, 7, 22))
        );
        assert_eq!(
            plan.by_day.keys().copied().collect::<Vec<_>>(),
            [date(2026, 7, 22)],
            "browsing the 22nd shows both, from that day's start in the same zone"
        );
    }

    const CLOCK_CHILD: &str = "TROLLSHELL_1696_DRAWER_CLOCK_CHILD";
    const CLOCK_CHILD_OK: &str = "trollshell-1696-drawer-clock-child-reached-the-end";

    /// **The drawer's clock reads the zone the host has now** ([`zoned_now`],
    /// #1703 re-review): the Upcoming list's cutoff read jiff's cached system
    /// zone, so for up to 5 minutes after a host time-zone change an
    /// in-progress event could be hidden. The child runs with `TZ` naming a
    /// scratch `TZif` file, as `/etc/localtime` names the host's: one read in
    /// +01:00, then the file becomes a −05:00 zone, jiff still holds +01:00
    /// (the child checks it), and the clock tick's next read
    /// ([`minute_tick`], #1715 review) must be −05:00. Then the file becomes
    /// +01:00 again, jiff holds the tick's −05:00, and [`zoned_now`]'s next
    /// read must be +01:00. Each read is checked against a cache the other
    /// did not refresh, so either one falling back to jiff's cached zone
    /// fails.
    #[test]
    fn the_drawer_clock_reads_the_zone_the_host_has_now() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        std::fs::write(&zone, fixed_offset_tzif(3_600)).expect("write the zone");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "widgets::calendar::tests::drawer_clock_child",
            ])
            .env("TZ", &zone)
            .env(CLOCK_CHILD, &zone)
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(CLOCK_CHILD_OK) && stdout.contains("1 passed"),
            "--- stdout ---\n{stdout}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn drawer_clock_child() {
        let Some(zone) = std::env::var_os(CLOCK_CHILD) else {
            return;
        };
        let zone = std::path::Path::new(&zone);
        let offset = |seconds| jiff::tz::Offset::from_seconds(seconds).unwrap();
        let switch_to = |seconds: i32| {
            let next = zone.with_extension("next");
            std::fs::write(&next, fixed_offset_tzif(seconds)).expect("write the next zone");
            std::fs::rename(&next, zone).expect("switch the zone");
            assert_ne!(
                TimeZone::system().to_offset(jiff::Timestamp::now()),
                offset(seconds),
                "fixture: jiff still holds the zone the last read took"
            );
        };
        assert_eq!(zoned_now().offset(), offset(3_600), "a read in +01:00");

        // The clock tick's own read (#1715 review): the tick has its instant
        // already, and reads the zone through the same `zoned_at`.
        switch_to(-5 * 3_600);
        let last_minute = std::cell::Cell::new(None);
        let at = jiff::Timestamp::now();
        assert_eq!(
            minute_tick(&last_minute, at).map(|now| now.offset()),
            Some(offset(-5 * 3_600)),
            "the tick's read, in -05:00"
        );
        assert_eq!(minute_tick(&last_minute, at), None, "the same minute again");

        switch_to(3_600);
        assert_eq!(
            zoned_now().offset(),
            offset(3_600),
            "the next read, in +01:00 again"
        );
        println!("{CLOCK_CHILD_OK}");
    }

    const LOOKUP_CHILD: &str = "TROLLSHELL_CALENDAR_1441_LOOKUP_CHILD";
    const LOOKUP_CHILD_OK: &str = "calendar-1441-lookup-child-reached-the-end";

    /// **#1441: the gnome-calendar lookup skips a desktop file whose name is
    /// not UTF-8**, next to it and without it: with the entry installed it is
    /// found, and without it the lookup walks every listed entry — the one
    /// named `ts-\xff\xfe.desktop` included — and answers `None` rather than
    /// panicking a debug build in glib-rs's UTF-8 `debug_assert!`.
    ///
    /// Two children, because GIO keeps its listing for the life of a process:
    /// the inner test reads which fixture it got from the disk.
    ///
    /// Falsified by putting the old `info.id()` walk back in
    /// [`gnome_calendar_entry`] (the child without the entry panics), and by
    /// `desktop_entry::utf8_id` calling `id()` unchecked (the same).
    #[test]
    fn the_gnome_calendar_lookup_skips_a_file_name_that_is_not_utf8() {
        use crate::components::app_meta::test_support::Fixture;
        for installed in [false, true] {
            let f = Fixture::new();
            f.non_utf8_entry();
            if installed {
                f.program("gnome-calendar");
                f.entry(
                    GNOME_CALENDAR_DESKTOP_ID,
                    "[Desktop Entry]\nType=Application\nName=Calendar\nExec=gnome-calendar\n",
                );
            }
            f.run_child(
                "widgets::calendar::tests::the_gnome_calendar_lookup_skips_a_file_name_that_is_not_utf8_inner",
                LOOKUP_CHILD,
                LOOKUP_CHILD_OK,
            );
        }
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn the_gnome_calendar_lookup_skips_a_file_name_that_is_not_utf8_inner() {
        let Some(root) = std::env::var_os(LOOKUP_CHILD) else {
            return;
        };
        crate::components::app_meta::test_support::Fixture::assert_gio_lists_the_non_utf8_entry();
        let installed = std::path::Path::new(&root)
            .join("data-home/applications")
            .join(GNOME_CALENDAR_DESKTOP_ID)
            .exists();
        let found = gnome_calendar_entry().map(|app| app.display_name().to_string());
        assert_eq!(
            found.as_deref(),
            installed.then_some("Calendar"),
            "installed: {installed}"
        );
        println!("{LOOKUP_CHILD_OK}");
    }
}

// ── Reentrancy regression tests ───────────────────────────────────────────────

/// The `RefCell`-across-a-GTK-call abort class (#674) for this file.
///
/// ## Why there is no production change alongside these tests
///
/// `rebuild_upcoming_list` is already a private free function taking both
/// cells, the event slice, and the three date/clock inputs as explicit
/// parameters — no seam needed to reach it from a colocated test, by module
/// privacy alone. Nothing was extracted, reordered, or reshaped to make this
/// module compile; see `rebuild_upcoming_list`'s own comments above for why
/// both cells are `take()`n rather than `borrow_mut()`-ed (#643).
///
/// Unlike `workspaces.rs`'s `update_workspaces`, `rebuild_upcoming_list`
/// never diffs by identity — every call unconditionally tears down whatever
/// the last call left in both cells and rebuilds fresh from `evs`. That means
/// a test doesn't need to change the event set between calls to force a
/// removal; calling twice with the *same* events still exercises the full
/// take/remove/rebuild path each time (same shape as `tasks.rs`'s
/// `rebuild_list`).
///
/// ## Why the probe is `destroy`, not `unmap`
///
/// `overlays/notifications.rs` (#817) found that a removed widget's `destroy`
/// can be silently deferred when the widget is still referenced by something
/// outside the cell under test — with its toast window actually mapped, a
/// focusable dismiss button kept a card alive past `vbox.remove()`, so
/// `destroy` never fired *inside* the call and the probe had to switch to
/// `unmap`.
///
/// That trap doesn't apply here: `group` in these tests is a bare
/// `adw::PreferencesGroup`, never added to any shown window (production only
/// ever calls `rebuild_upcoming_list` on a group `build_block` has already
/// mounted; these tests don't need it mounted at all). With no `GtkRoot`
/// there is no focus-widget chain to retain a removed header, event row, or
/// placeholder past `group.remove()` — `destroy` fires off pure refcounting,
/// the same signal `tasks.rs`'s and `workspaces.rs`'s regression tests rest
/// on. Each test below asserts this rather than assuming it: the anti-vacuity
/// check on `fired_inside` is what would catch it if it were ever untrue.
///
/// ## A hazard investigated and NOT covered: the `on_day_clicked` hit-lookup
///
/// `on_day_clicked`'s own `#643` comment (immediately above its
/// `rows_track.borrow()` call) flags a second hazard: a *shared* borrow held
/// across `flash_row_highlight`, the same class from the read side. It was
/// investigated for a test here and dropped — not because it's safe by
/// construction, but because it cannot be independently falsified with the
/// current call shape:
///
/// `flash_row_highlight`'s only synchronous side effect is
/// `row.add_css_class(…)` on the "hit" row, which measurably *does* emit
/// `notify::css-classes` synchronously (GTK4's `gtk_widget_add_css_class`
/// calls `g_object_notify` on the `css-classes` property before returning).
/// That would be a usable probe *if* the "hit" row were a widget a test
/// could attach a handler to beforehand. It isn't: `rebuild_upcoming_list`
/// never reuses row identity (see above), so the row `flash_row_highlight`
/// touches is always freshly built by the *same* `on_day_clicked` call,
/// inside `refresh_upcoming_list`, which runs before the hit-lookup. There is
/// no point at which an external test can get a handle on that exact widget
/// and attach a probe to it before `flash_row_highlight` fires — by the time
/// the widget exists, the call that will flash it has already started.
/// Reaching this site would need `on_day_clicked` restructured so the
/// hit-lookup and the flash step are independently callable — a production
/// change this task deliberately doesn't ask for. Recorded here rather than
/// silently dropped.
///
/// Needs a real display server (`adw::PreferencesGroup`/`adw::ActionRow` have
/// to be constructible and actually run GTK's dispose machinery), hence the
/// `system-tests` gate, like the rest of this bug class.
#[cfg(all(test, feature = "system-tests"))]
mod reentrancy_tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::services::calendar::CalendarEvent;
    use jiff::civil::Date;
    use jiff::{SignedDuration, ZonedDateTime};

    use super::rebuild_upcoming_list;

    type RowsTrack = Rc<RefCell<Vec<(Date, gtk::Widget)>>>;
    type PlaceholderTrack = Rc<RefCell<Option<adw::ActionRow>>>;

    /// A system-zone wall clock for a test's `now`/event boundaries.
    /// Kept separate from `mod tests::ldt` above: that module isn't gated on
    /// `system-tests`, this one is, and there's no third module either could
    /// `use super::` from without pulling the gate along.
    fn ldt(date: Date, hour: i8, min: i8, sec: i8) -> ZonedDateTime {
        jiff::tz::TimeZone::system()
            .to_ambiguous_zoned_datetime(date.at(hour, min, sec, 0))
            .unambiguous()
            .expect("unambiguous local time")
    }

    /// A one-hour event starting 09:00 on `day` — the same shape as `mod
    /// tests::make_event`, duplicated locally for the reason above.
    fn evt(uid: &str, day: Date) -> CalendarEvent {
        let start = ldt(day, 9, 0, 0);
        CalendarEvent {
            uid: uid.to_owned(),
            summary: uid.to_owned(),
            end: start
                .checked_add(SignedDuration::from_hours(1))
                .expect("in range"),
            start,
            location: None,
            all_day: false,
            calendar_name: "cal".to_owned(),
            calendar_color: None,
        }
    }

    /// The two cells `rebuild_upcoming_list` takes, exactly as `build_block`
    /// builds them, plus a fresh group. No `Monitor`/`App` needed:
    /// `rebuild_upcoming_list` never touches either.
    fn fresh() -> (adw::PreferencesGroup, RowsTrack, PlaceholderTrack) {
        (
            adw::PreferencesGroup::new(),
            Rc::new(RefCell::new(Vec::new())),
            Rc::new(RefCell::new(None)),
        )
    }

    /// Cell 1, the rows list: `group.remove(&row)` drops the group's
    /// reference, and the loop-owned `row` binding drops its own at the end
    /// of that iteration — the last strong ref, so `GtkWidget::destroy` fires
    /// **synchronously** from dispose (see the module doc for why no focus
    /// chain defers it here).
    ///
    /// The handler re-enters `rebuild_upcoming_list` on the same two cells.
    /// Against the pre-#643 `let mut rows = rows_track.borrow_mut();`
    /// (closing write-back dropped) the inner call hits a live `RefMut` and
    /// aborts the binary with `BorrowMutError` rather than failing one test —
    /// #663's SIGABRT, the failure mode #674 exists for. With `take()` the
    /// cell is free for the whole call, so the inner call simply finds an
    /// empty `Vec`.
    #[gtk::test]
    fn rebuild_upcoming_list_tolerates_a_reentrant_rebuild_from_a_removed_row_destroy() {
        adw::init().expect("libadwaita init");
        let (group, rows_track, placeholder_track) = fresh();
        let today = jiff::civil::date(2026, 6, 17);
        let now = ldt(today, 8, 0, 0);
        let evs = vec![evt("e1", today)];

        rebuild_upcoming_list(
            &group,
            &rows_track,
            &placeholder_track,
            &evs,
            Some(today),
            &now,
        );
        assert_eq!(
            rows_track.borrow().len(),
            2,
            "a day header + one event row must be rendered after the seeding call"
        );

        // True only while the outer `rebuild_upcoming_list` is on the stack,
        // so the handler can record whether it ran inside the call or was
        // deferred.
        let in_outer = Rc::new(Cell::new(false));
        let fired_inside = Rc::new(Cell::new(None::<bool>));

        // Arm the event row's (index 1: index 0 is the day header) destroy
        // to re-enter rebuild_upcoming_list.
        let row = rows_track.borrow()[1].1.clone();
        {
            let group = group.clone();
            let rows_track = Rc::clone(&rows_track);
            let placeholder_track = Rc::clone(&placeholder_track);
            let evs = evs.clone();
            let in_outer = Rc::clone(&in_outer);
            let fired_inside = Rc::clone(&fired_inside);
            let armed = Cell::new(true);
            let now = now.clone();
            row.connect_destroy(move |_| {
                if !armed.replace(false) {
                    return;
                }
                fired_inside.set(Some(in_outer.get()));
                rebuild_upcoming_list(
                    &group,
                    &rows_track,
                    &placeholder_track,
                    &evs,
                    Some(today),
                    &now,
                );
            });
        }
        // Drop our clone before the removing pass: while it lives the row
        // has a second strong ref, `group.remove()` won't dispose it, and
        // `destroy` never fires — the test would pass vacuously.
        drop(row);

        in_outer.set(true);
        rebuild_upcoming_list(
            &group,
            &rows_track,
            &placeholder_track,
            &evs,
            Some(today),
            &now,
        );
        in_outer.set(false);

        assert_eq!(
            fired_inside.get(),
            Some(true),
            "the removed row's `destroy` must fire synchronously inside `rebuild_upcoming_list`; if \
             GTK ever defers it, or the row outlives the removal loop, this test proves nothing \
             about the borrow discipline"
        );
        assert_eq!(
            rows_track.borrow().len(),
            2,
            "the outer call's write-back must still land: re-entry may not leave the cell holding \
             the inner call's rows or an empty Vec"
        );
    }

    /// Cell 2, the placeholder: an empty event slice renders "No upcoming
    /// events", torn down and rebuilt on every call that stays empty — there
    /// is no reuse arm here either. Falsifiable independently of the row-list
    /// test above: reverting only `placeholder_track`'s `take()` to a held
    /// `borrow_mut()` makes the abort name `placeholder_track` and no other
    /// cell.
    #[gtk::test]
    fn rebuild_upcoming_list_tolerates_a_reentrant_rebuild_from_a_removed_placeholder_destroy() {
        adw::init().expect("libadwaita init");
        let (group, rows_track, placeholder_track) = fresh();
        let today = jiff::civil::date(2026, 6, 17);
        let now = ldt(today, 8, 0, 0);

        rebuild_upcoming_list(
            &group,
            &rows_track,
            &placeholder_track,
            &[],
            Some(today),
            &now,
        );
        assert!(
            placeholder_track.borrow().is_some(),
            "an empty event list must render the placeholder after the seeding call"
        );

        let in_outer = Rc::new(Cell::new(false));
        let fired_inside = Rc::new(Cell::new(None::<bool>));

        let placeholder = placeholder_track
            .borrow()
            .clone()
            .expect("just asserted Some above");
        {
            let group = group.clone();
            let rows_track = Rc::clone(&rows_track);
            let placeholder_track = Rc::clone(&placeholder_track);
            let in_outer = Rc::clone(&in_outer);
            let fired_inside = Rc::clone(&fired_inside);
            let armed = Cell::new(true);
            let now = now.clone();
            placeholder.connect_destroy(move |_| {
                if !armed.replace(false) {
                    return;
                }
                fired_inside.set(Some(in_outer.get()));
                rebuild_upcoming_list(
                    &group,
                    &rows_track,
                    &placeholder_track,
                    &[],
                    Some(today),
                    &now,
                );
            });
        }
        // Same reasoning as the row test: a second strong ref would keep it
        // alive past `group.remove()`.
        drop(placeholder);

        in_outer.set(true);
        rebuild_upcoming_list(
            &group,
            &rows_track,
            &placeholder_track,
            &[],
            Some(today),
            &now,
        );
        in_outer.set(false);

        assert_eq!(
            fired_inside.get(),
            Some(true),
            "the retired placeholder's `destroy` must fire synchronously inside \
             `rebuild_upcoming_list`; if it does not, this test proves nothing about the borrow \
             discipline"
        );
        assert!(
            placeholder_track.borrow().is_some(),
            "the outer call's write-back must still land: re-entry may not leave the cell empty or \
             holding the inner call's placeholder"
        );
    }
}

/// Widget-lifetime coverage for #1176: this block's own widgets must not keep
/// themselves alive through the handlers hanging off them.
///
/// Both shapes here are invisible to `nix/lint-bind-pins.py`'s original
/// `bind*` rule and to every other check in the tree, because neither is a
/// `bind` call:
///
/// 1. **The day grid.** `State` owns `cells`, `cells` owns all 42 day
///    buttons, and each button's `connect_clicked` used to capture a strong
///    `State` — `cells → button → handler → State → cells`, a refcount cycle
///    GTK never breaks. The whole grid leaked once per monitor hot-plug and
///    once per drawer-page rebuild.
/// 2. **The click flash.** `flash_row_highlight`'s 1.5 s timeout held its row
///    strongly, so a row retired by the refresh that a click itself triggers
///    stayed on the heap until the timer fired.
///
/// Needs a real display server (`gtk::Button`s have to be constructible),
/// hence the `system-tests` gate, like the re-entrancy module above.
#[cfg(all(test, feature = "system-tests"))]
mod lifetime_tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;

    use hytte::adw::{self, prelude::*};
    use hytte::gtk::{self, glib};

    use hytte::futures_signals::signal::Mutable;
    use hytte::prelude::bind;
    use hytte::services::calendar::CalendarEvent;
    use jiff::civil::Date;

    use super::{
        DayCell, State, build_day_cell, build_day_grid, build_day_names_row, build_grid_header,
        flash_row_highlight_for, refresh_upcoming_list, render, year_month, zoned_now,
    };
    use super::{wire_clock_bind, wire_day_clicks};

    /// Run the GTK main loop until it has nothing left to dispatch.
    fn pump() {
        while glib::MainContext::default().iteration(false) {}
    }

    /// A `State` shaped exactly as `build_block` builds one.
    fn fresh_state() -> State {
        let today = zoned_now().date();
        State {
            viewed: Rc::new(Cell::new(year_month(today))),
            selected: Rc::new(Cell::new(None)),
            today: Rc::new(Cell::new(today)),
            events: Rc::new(RefCell::new(Vec::new())),
            cells: Rc::new((0..42).map(|_| build_day_cell()).collect::<Vec<DayCell>>()),
            month_label: gtk::Label::new(None),
        }
    }

    /// Everything `build_block` wires, so the teardown this test measures is
    /// the one the shell actually performs.
    ///
    /// The events bind is a **stand-in**: `bind` reaches the thread-local
    /// `Registry` through `calendar::events()`, which `.expect()`s a registered
    /// service, so the real wiring cannot be called here. What matters for the
    /// cycle is what the apply closure *captures*, and the stand-in captures
    /// exactly what `wire_events_bind` does: a `bind` on `group` owning a
    /// strong `State` and both tracks. The clock bind is the real
    /// `wire_clock_bind`, which takes its tick signal as an argument for this
    /// reason: a `bind` on `column` owning a strong `State` **and** a strong
    /// `group`.
    ///
    /// The `Mutable`s are handed back to the caller rather than dropped here,
    /// and that is load-bearing: dropping a `Mutable` ends its signal, which
    /// ends `bind`'s apply-loop and releases the closure's captures on its own.
    /// A test that let them fall out of scope would pass for a reason
    /// production never enjoys — a service accessor's signal never ends.
    ///
    /// Returned: `column` (the only thing `build_block` itself returns), a weak
    /// handle per day cell, a weak handle on the `group`, and the two signal
    /// sources to keep alive. Every other local falls out of scope *inside*
    /// this function, exactly as it does inside `build_block`.
    #[expect(
        clippy::type_complexity,
        reason = "a test fixture's return tuple; naming a struct for it would not make the \
                  three weak handles clearer"
    )]
    fn build_block_for_test() -> (
        gtk::Box,
        Vec<glib::WeakRef<gtk::Button>>,
        glib::WeakRef<adw::PreferencesGroup>,
        (Mutable<Vec<CalendarEvent>>, Mutable<u8>),
    ) {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let state = fresh_state();
        let cells: Vec<glib::WeakRef<gtk::Button>> =
            state.cells.iter().map(|c| c.button.downgrade()).collect();

        column.append(&build_grid_header(&state));
        column.append(&build_day_names_row());
        column.append(&build_day_grid(&state.cells));

        let group = adw::PreferencesGroup::new();
        let weak_group = group.downgrade();
        column.append(&group);

        let rows_track: Rc<RefCell<Vec<(Date, gtk::Widget)>>> = Rc::new(RefCell::new(Vec::new()));
        let placeholder_track: Rc<RefCell<Option<adw::ActionRow>>> = Rc::new(RefCell::new(None));

        wire_day_clicks(&state, &group, &rows_track, &placeholder_track);

        let events: Mutable<Vec<CalendarEvent>> = Mutable::new(Vec::new());
        {
            let state = state.clone();
            let rows_track = Rc::clone(&rows_track);
            let placeholder_track = Rc::clone(&placeholder_track);
            bind(events.signal_cloned(), &group, move |group, evs| {
                state.events.borrow_mut().clone_from(&evs);
                refresh_upcoming_list(&state, group, &rows_track, &placeholder_track);
                render(&state);
            });
        }

        // The real `wire_clock_bind`, fed a signal this test owns: the shell's
        // feeds it `clock::now()`, whose tick value it ignores.
        let tick: Mutable<u8> = Mutable::new(0);
        wire_clock_bind(
            tick.signal(),
            &state,
            &column,
            &group,
            &rows_track,
            &placeholder_track,
        );

        render(&state);
        (column, cells, weak_group, (events, tick))
    }

    /// Falsified by restoring `let state = state.clone();` in
    /// `wire_day_clicks`: the count below reads **42** instead of 0 and the
    /// group survives too.
    ///
    /// This wires all of `build_block`, not just `wire_day_clicks`, because the
    /// rest of it is what makes the fix load-bearing rather than incidental.
    /// Production installs two `bind`s whose apply closures own a strong
    /// `State`, while every day-cell handler captures a strong `group` — a live
    /// chain of bind-task → `State` → `cells` → button → handler → `group`, in
    /// which `group` is the events bind's own weak target. Wiring only
    /// `wire_day_clicks` (as this test did) measures none of it, and adding the
    /// events-bind stand-in *without* a `column` parent reads 42 of 42 even
    /// with the fix present: the grid is then held by a live bind task, not by
    /// a cycle.
    ///
    /// What resolves it is the teardown, and the teardown is `build_block`'s:
    /// dropping `column` emits `destroy`, each `bind`'s `abort_on_destroy`
    /// fires, the apply closures are dropped and the last strong `State` goes
    /// with them. So this test drops exactly one thing — and would notice if
    /// someone later removed a bind's `abort_on_destroy`.
    #[gtk::test]
    fn day_cell_handlers_do_not_pin_the_grid() {
        adw::init().expect("libadwaita init");
        let (column, cells, weak_group, signals) = build_block_for_test();
        pump();

        assert_eq!(
            cells.iter().filter(|c| c.upgrade().is_some()).count(),
            42,
            "all 42 cells must be alive while the block is mounted — a zero here would make the \
             assertion below pass vacuously"
        );

        // The only thing the shell drops on a hot-plug: the block itself.
        // Every builder local is already out of scope, as it is in `build_block`.
        //
        // `column`'s own `destroy` is witnessed rather than assumed. Both
        // cycles this test can fail on free the column perfectly well and
        // stall further up, so "the column died" is the fact that tells the
        // next reader the teardown *started* and points them at the bind
        // whose `abort_on_destroy` never fired.
        let destroyed = Rc::new(Cell::new(false));
        let witness = Rc::clone(&destroyed);
        column.connect_destroy(move |_| witness.set(true));
        let weak_column = column.downgrade();
        drop(column);
        pump();

        let alive = cells.iter().filter(|c| c.upgrade().is_some()).count();
        let diag = format!(
            "column destroyed={} column alive={} group alive={} cells alive={alive}",
            destroyed.get(),
            weak_column.upgrade().is_some(),
            weak_group.upgrade().is_some(),
        );
        assert_eq!(
            alive, 0,
            "all 42 day cells must be freed once the block is dropped, and two different strong \
             captures in `wire_day_clicks` can keep them:\n  \
             `state` — `cells → button → handler → State → cells`, a plain refcount cycle;\n  \
             `group` — `events-bind task → State → cells → button → handler → group`, which \
             wraps around the one widget that bind holds *weakly*, so the group is never \
             destroyed, `abort_on_destroy` never fires and the `State` is never released.\n\
             Either way the grid outlives its column once per monitor hot-plug and once per \
             drawer-page rebuild (#1176).\n  measured: {diag}"
        );
        assert!(
            weak_group.upgrade().is_none(),
            "the upcoming-events group must go with the block too — it is the events bind's own \
             target, and a group kept alive by the day-cell handlers is exactly what stops that \
             bind from ever ending: {diag}"
        );

        // Held to here on purpose: an early drop would end both signals and
        // release the bindings' captures without the teardown being tested.
        drop(signals);
    }

    /// The live control for [`WeakState`](super::WeakState) (#1176): a day cell
    /// must still select its day.
    ///
    /// `wire_day_clicks` upgrades and `return`s as its first statement, so a
    /// handle that never upgraded would make every day in the grid silently
    /// unclickable — and `day_cell_handlers_do_not_pin_the_grid` above would
    /// stay green through it, because an inert grid frees at least as cleanly
    /// as a working one.
    ///
    /// Falsified by making `WeakState::upgrade` return `None`: the click then
    /// leaves `selected` untouched.
    #[gtk::test]
    fn a_day_click_still_selects_through_the_weak_state() {
        adw::init().expect("libadwaita init");
        let state = fresh_state();
        let group = adw::PreferencesGroup::new();
        let rows_track = Rc::new(RefCell::new(Vec::new()));
        let placeholder_track = Rc::new(RefCell::new(None));

        let grid = build_day_grid(&state.cells);
        wire_day_clicks(&state, &group, &rows_track, &placeholder_track);
        // Day cells carry no date until the first render assigns one.
        render(&state);
        pump();

        assert_eq!(
            state.selected.get(),
            None,
            "nothing is selected before the click — otherwise the assertion below proves nothing"
        );
        let cell = &state.cells[20];
        let date = cell
            .date
            .get()
            .expect("render assigns every one of the 42 cells a date");

        cell.button.emit_clicked();
        pump();

        assert_eq!(
            state.selected.get(),
            Some(date),
            "a day cell's click handler must still reach the state through its weak handle: it \
             upgrades and returns as the first statement, so a stale handle turns every day in \
             the grid into a no-op while every leak test stays green (#1176)"
        );
        assert!(
            cell.button.has_css_class("ts-cal-day-selected"),
            "`on_day_clicked` also re-renders, so the selected pill is a second, independent \
             witness that the whole handler body ran"
        );

        drop(grid);
    }

    /// Falsified by restoring `let row_for_clear = row.clone();`: the timeout
    /// then owns the row for the full duration and the upgrade succeeds.
    #[gtk::test]
    fn the_flash_timer_does_not_hold_a_retired_row() {
        adw::init().expect("libadwaita init");
        let row: gtk::Widget = adw::ActionRow::new().upcast();
        let weak = row.downgrade();

        flash_row_highlight_for(&row, Duration::from_secs(30));
        drop(row);

        assert!(
            weak.upgrade().is_none(),
            "a row retired between the click and the timer must be freed immediately: a strong \
             capture keeps it (and its labels and dot row) on the heap for the whole flash \
             window, and `rebuild_upcoming_list` retires rows on every `events()` emission and \
             every minute tick (#1176)"
        );
    }

    /// The other half of the same contract, and the reason the weak handle is
    /// an upgrade rather than a no-op: a row that is *still alive* when the
    /// timer fires must have its highlight cleared.
    #[gtk::test]
    fn the_flash_timer_still_clears_a_live_row() {
        adw::init().expect("libadwaita init");
        let row: gtk::Widget = adw::ActionRow::new().upcast();

        flash_row_highlight_for(&row, Duration::from_millis(1));
        assert!(
            row.has_css_class("ts-cal-day-hit"),
            "the flash class must go on synchronously"
        );

        // `iteration(true)` blocks until the pending timeout is ready, so this
        // needs no sleep and cannot spin.
        for _ in 0..50 {
            if !row.has_css_class("ts-cal-day-hit") {
                break;
            }
            glib::MainContext::default().iteration(true);
        }

        assert!(
            !row.has_css_class("ts-cal-day-hit"),
            "the timeout must still clear the class on a live row — if this fails the weak \
             handle is upgrading to `None` when it should not, and the highlight would stick \
             forever"
        );
    }
}

/// The per-source colour on a row's dot (#1223 item 1).
///
/// Needs a real display server: `adw::ActionRow` has to be constructible for
/// `build_calendar_row`, and `gtk::style_context_add_provider_for_display` needs
/// a `gdk::Display` — hence the `system-tests` gate, like the modules above.
#[cfg(all(test, feature = "system-tests"))]
mod source_color_tests {
    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::services::calendar::CalendarEvent;

    use super::{
        PALETTE_SIZE, SOURCE_COLOR_CLASS_PREFIX, SOURCE_COLORS, build_calendar_row,
        color_class_for_calendar, color_class_for_index, source_color_class,
    };

    /// A one-hour event on a fixed day, with the source colour under test.
    fn evt(color: Option<&str>) -> CalendarEvent {
        let start = jiff::tz::TimeZone::system()
            .to_ambiguous_zoned_datetime(jiff::civil::date(2026, 6, 17).at(9, 0, 0, 0))
            .unambiguous()
            .expect("unambiguous local time");
        CalendarEvent {
            uid: "e1".to_owned(),
            summary: "Standup".to_owned(),
            end: start
                .checked_add(jiff::SignedDuration::from_hours(1))
                .expect("in range"),
            start,
            location: None,
            all_day: false,
            calendar_name: "Work".to_owned(),
            calendar_color: color.map(str::to_owned),
        }
    }

    /// The `ts-cal-source-dot` prefix `build_calendar_row` adds, found by
    /// walking the row rather than by holding a handle the builder doesn't
    /// return.
    fn dot_of(row: &adw::ActionRow) -> gtk::Widget {
        let mut stack = vec![row.clone().upcast::<gtk::Widget>()];
        while let Some(w) = stack.pop() {
            if w.has_css_class("ts-cal-source-dot") {
                return w;
            }
            let mut child = w.first_child();
            while let Some(c) = child {
                child = c.next_sibling();
                stack.push(c);
            }
        }
        panic!("no .ts-cal-source-dot in the row");
    }

    /// Every palette class, so a test can assert none of them is present.
    fn palette_classes() -> Vec<&'static str> {
        (0..PALETTE_SIZE).map(color_class_for_index).collect()
    }

    /// The shared provider's current sheet, as **GTK re-serialises it** —
    /// `CssProvider::to_str` returns the parsed rules expanded to longhand, not
    /// the text we loaded, so a rule GTK refused simply isn't there. That makes
    /// this a check on what the display will paint rather than on our own
    /// `format!`.
    fn provider_sheet() -> String {
        SOURCE_COLORS.with_borrow(|state| {
            state
                .provider
                .as_ref()
                .expect("a provider once a colour has been registered")
                .to_str()
                .to_string()
        })
    }

    /// A source with a colour paints the dot in it — and the hash palette class
    /// is **not** also applied, so the two rules can never compete.
    #[gtk::test]
    fn a_source_colour_replaces_the_palette_class_on_the_dot() {
        adw::init().expect("libadwaita init");
        let row = build_calendar_row(&evt(Some("#ff8800")));
        let dot = dot_of(&row);

        assert!(
            dot.has_css_class("ts-cal-src-ff8800ff"),
            "the dot must carry the class for #ff8800 (opaque); classes were {:?}",
            dot.css_classes()
        );
        for palette in palette_classes() {
            assert!(
                !dot.has_css_class(palette),
                "the hash palette class {palette} must not also be applied"
            );
        }
    }

    /// …and the class actually paints: the shared provider carries a rule for
    /// it, with the channels GTK parsed. Without this the assertion above would
    /// pass on an inert string.
    #[gtk::test]
    fn the_shared_provider_carries_a_rule_for_that_colour() {
        adw::init().expect("libadwaita init");
        let class = source_color_class(Some("#ff8800")).expect("a parseable colour");
        assert_eq!(class, "ts-cal-src-ff8800ff");

        let sheet = provider_sheet();
        assert!(
            sheet.contains(".ts-cal-src-ff8800ff"),
            "the provider's sheet must name the class: {sheet}"
        );
        // The first `background-color:` **after our own selector** — the sheet
        // carries a block per colour any test in this module registered, and
        // `#[gtk::test]` bodies share one thread (and so one `SOURCE_COLORS`),
        // so scanning from the top would read whichever class sorts first. The
        // `take_while` bounds the scan at this rule's own closing brace: without
        // it, a block that lost its `background-color` would silently borrow a
        // neighbouring colour's (#1223 review, LOW-8).
        let background = sheet
            .lines()
            .skip_while(|l| !l.trim_start().starts_with(".ts-cal-src-ff8800ff"))
            .take_while(|l| !l.contains('}'))
            .find(|l| l.trim_start().starts_with("background-color:"))
            .unwrap_or_else(|| panic!("the rule must set a background-color: {sheet}"));
        assert!(
            background.contains("255,136,0"),
            "the rule must paint the channels GTK parsed — note an opaque alpha \
             collapses `rgba(…)` back to `rgb(…)` in GTK's own re-serialisation: \
             {background}"
        );
    }

    /// A source with no colour keeps the name-hashed palette dot — the
    /// pre-#1223 behaviour, unchanged.
    #[gtk::test]
    fn no_source_colour_keeps_the_hash_palette_class() {
        adw::init().expect("libadwaita init");
        let row = build_calendar_row(&evt(None));
        let dot = dot_of(&row);

        assert!(
            dot.has_css_class(color_class_for_calendar("Work")),
            "classes were {:?}",
            dot.css_classes()
        );
        assert!(
            !dot.css_classes()
                .iter()
                .any(|c| c.starts_with(SOURCE_COLOR_CLASS_PREFIX)),
            "no source-colour class may appear without a source colour: {:?}",
            dot.css_classes()
        );
    }

    /// A stored value GTK's colour parser rejects falls back to the palette
    /// rather than reaching the stylesheet. `hytte-ecal` already drops non-hex
    /// spellings, so this is the belt to that braces — it guards the case where
    /// the two ends of the contract disagree.
    #[gtk::test]
    fn an_unparseable_colour_falls_back_to_the_palette() {
        adw::init().expect("libadwaita init");
        assert!(source_color_class(Some("not-a-colour")).is_none());

        let row = build_calendar_row(&evt(Some("not-a-colour")));
        let dot = dot_of(&row);
        assert!(
            dot.has_css_class(color_class_for_calendar("Work")),
            "classes were {:?}",
            dot.css_classes()
        );
    }

    /// …and the rule is not merely *built*, it is **installed on the display**,
    /// so the class actually paints. This renders the dot and reads its pixels
    /// back through cairo: it pins the whole chain at once — class on the
    /// widget, rule in the provider, provider on the display, and GTK resolving
    /// the three onto that node.
    ///
    /// Its own reason to exist: deleting
    /// `style_context_add_provider_for_display` from
    /// `reload_source_color_provider` leaves every other assertion in this
    /// module green while every coloured dot draws literally nothing — the
    /// sheet test reads the provider out of `SOURCE_COLORS`, so it cannot tell
    /// an installed provider from an orphan (#1223 review, HIGH-1; the same
    /// shape as #1321/#1322's "seam extraction leaves the wrapper unpinned").
    #[gtk::test]
    fn the_source_colour_actually_paints_the_dot() {
        adw::init().expect("libadwaita init");
        let row = build_calendar_row(&evt(Some("#ff8800")));
        let dot = dot_of(&row);
        dot.set_size_request(16, 16);

        // A realized, allocated widget is what `WidgetPaintable` can snapshot;
        // an unmapped one has no size and renders to nothing. The row goes into
        // an `adw::PreferencesGroup` because that is what `rebuild_upcoming_list`
        // parents it to — an `AdwActionRow` is a `GtkListBoxRow`, and one
        // without a `GtkListBox` above it criticals on the focus grab
        // `present()` performs.
        let group = adw::PreferencesGroup::new();
        group.add(&row);
        let window = gtk::Window::new();
        window.set_child(Some(&group));
        window.present();
        let ctx = hytte::gtk::glib::MainContext::default();
        for _ in 0..200 {
            if !ctx.iteration(false) {
                break;
            }
        }

        let paintable = gtk::WidgetPaintable::new(Some(&dot));
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, f64::from(READBACK), f64::from(READBACK));
        let node = snapshot
            .to_node()
            .expect("the dot must draw something — an uninstalled provider draws nothing at all");

        let mut surface = hytte::gtk::cairo::ImageSurface::create(
            hytte::gtk::cairo::Format::ARgb32,
            READBACK,
            READBACK,
        )
        .expect("image surface");
        {
            let cr = hytte::gtk::cairo::Context::new(&surface).expect("cairo context");
            node.draw(&cr);
        }
        let stride = usize::try_from(surface.stride()).expect("a non-negative cairo stride");
        let data = surface.data().expect("surface data");

        // The dot carries a CSS margin, so its painted box is inset inside the
        // 16×16 readback and off-centre; assert over every opaque pixel instead
        // of guessing where the box landed. `#ff8800` is nothing the
        // `.ts-cal-color-N` palette paints, so "opaque pixels exist and every
        // one of them is this colour" is exactly the claim.
        window.destroy();
        let mut opaque = 0usize;
        for y in 0..usize::try_from(READBACK).expect("positive") {
            for x in 0..usize::try_from(READBACK).expect("positive") {
                // ARGB32 is little-endian in memory: B, G, R, A.
                let off = y * stride + x * 4;
                let (b, g, r, a) = (data[off], data[off + 1], data[off + 2], data[off + 3]);
                if a <= 200 {
                    continue;
                }
                opaque += 1;
                assert!(
                    r > 230 && (120..=155).contains(&g) && b < 40,
                    "every opaque pixel of the dot must be the source colour #ff8800, \
                     got rgba({r},{g},{b},{a}) at ({x},{y})"
                );
            }
        }
        assert!(
            opaque > 0,
            "the dot must paint at least one opaque pixel — a provider that was \
             built but never added to the display paints none"
        );
    }

    /// Side length of the cairo readback in
    /// [`the_source_colour_actually_paints_the_dot`], in pixels.
    const READBACK: i32 = 16;

    /// Two calendars that picked the same colour share one class and one rule —
    /// the reason this is a registry and not a provider per row.
    #[gtk::test]
    fn the_same_colour_registers_one_rule_however_it_is_spelled() {
        adw::init().expect("libadwaita init");
        let lower = source_color_class(Some("#3584e4")).expect("parseable");
        let upper = source_color_class(Some("#3584E4")).expect("parseable");
        assert_eq!(lower, upper);

        let sheet = provider_sheet();
        assert_eq!(
            sheet.matches(".ts-cal-src-3584e4ff").count(),
            1,
            "one rule per distinct colour: {sheet}"
        );
    }
}

//! Sidebar tasks widget. Subscribes to
//! [`hytte::services::tasks::tasks()`] and renders incomplete VTODOs from
//! every EDS task list. Reads + writes go through libecal via
//! `hytte_services::tasks`, so the widget treats every task (local
//! and remote-synced alike) as editable — the service handles per-
//! backend transport.
//!
//! ## Layout
//!
//! Same shape as the calendar widget's "UPCOMING" block: a small header
//! row with title + add-button, then a scrolled list of rows. Sits
//! immediately under the calendar widget in `overlays::sidebar::build_card`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use hytte::adw::{self, prelude::*};
use hytte::futures_signals::signal::Signal;
use hytte::gtk::{self, glib};
use hytte::prelude::*;
use hytte::services::calendar::{fresh_system_zone, local_midnight};
use hytte::services::tasks::{self, Task, TaskList};
use jiff::civil::{Date, Weekday};

use super::calendar::zoned_now;

/// Build the sidebar tasks widget. Owns its own subscriptions to
/// `tasks::tasks()` and, for its rows' day tick (#1719), `clock::now()`;
/// refreshes on each sidebar open like the calendar widget so the user never
/// sees up-to-60-second-stale data.
pub fn widget(monitor: &Monitor) -> gtk::Widget {
    let column = build_block(monitor);
    // Refresh on each sidebar open like the calendar widget, scoped to
    // `column`'s lifetime so a hot-plug rebuild drops the subscription instead
    // of leaking one per cycle (#439).
    crate::components::open_refresh::on_open(monitor, &column, tasks::refresh);
    column.upcast()
}

/// Maximum number of task rows rendered inline. The list isn't
/// scrollable (an inner SW inside the sidebar swallowed mouse-wheel
/// events for nested scroll, and felt visually cramped) — anything
/// past this surfaces as a "+N more" indicator.
const MAX_VISIBLE_TASKS: usize = 5;

fn build_block(monitor: &Monitor) -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.add_css_class("ts-sidebar-tasks");

    // Shared track of the currently-known task lists. The header's create
    // popover binds to this to render its list-picker dropdown; refreshes
    // come in via [`tasks::task_lists`].
    let lists_track: Rc<RefCell<Vec<TaskList>>> = Rc::new(RefCell::new(Vec::new()));

    column.append(&build_header(&lists_track, monitor));

    let group = adw::PreferencesGroup::new();
    group.add_css_class("ts-sidebar-tasks-list");
    column.append(&group);

    let rows_track: Rc<RefCell<Vec<adw::PreferencesRow>>> = Rc::new(RefCell::new(Vec::new()));
    let placeholder_track: Rc<RefCell<Option<adw::ActionRow>>> = Rc::new(RefCell::new(None));
    let overflow_track: Rc<RefCell<Option<adw::ActionRow>>> = Rc::new(RefCell::new(None));
    wire_tasks_bind(
        tasks::tasks(),
        hytte::services::clock::now(),
        &group,
        &rows_track,
        &placeholder_track,
        &overflow_track,
        monitor,
    );
    wire_lists_bind(&group, &lists_track);

    column
}

/// Track the latest `tasks::task_lists()` snapshot on `lists_track` so
/// the create popover always picks from a current set. We anchor the
/// bind to a long-lived widget that lives at least as long as the
/// popover (the prefs group). No widget mutation needed — just keep the
/// `Rc<RefCell<Vec<TaskList>>>` warm.
fn wire_lists_bind(anchor: &adw::PreferencesGroup, lists_track: &Rc<RefCell<Vec<TaskList>>>) {
    let lists_track = lists_track.clone();
    bind(tasks::task_lists(), anchor, move |_, ls| {
        *lists_track.borrow_mut() = ls;
    });
}

// ── Header row ───────────────────────────────────────────────────────────────

fn build_header(lists_track: &Rc<RefCell<Vec<TaskList>>>, monitor: &Monitor) -> gtk::Box {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header.add_css_class("ts-sidebar-tasks-header");

    let title = gtk::Label::new(Some("TASKS"));
    title.add_css_class("ts-sidebar-cal-header");
    title.set_halign(gtk::Align::Start);
    title.set_hexpand(true);
    title.set_xalign(0.0);
    header.append(&title);

    let add_btn = gtk::MenuButton::new();
    add_btn.set_icon_name("list-add-symbolic");
    add_btn.add_css_class("flat");
    add_btn.add_css_class("ts-sidebar-tasks-add-btn");
    add_btn.set_popover(Some(&build_create_popover(&add_btn, lists_track, monitor)));
    header.append(&add_btn);

    header
}

// ── Bind: the rows redraw on each tasks() emission, and on a new day ─────────

/// What the rows were last drawn from, and on (#1719): the list `tasks` last
/// emitted, and the date "today" was in the clock they were drawn at. The day
/// tick ([`day_tick`]) redraws that list when the date moves under it, which
/// the list never says by itself: the service publishes a list only when it
/// changed (`needs_publish` in `hytte-services`), so rows drawn yesterday kept
/// yesterday's "Today" and "Tomorrow" until some task changed or a monitor
/// hot-plug rebuilt the sidebar.
#[derive(Clone, Default)]
struct Drawn {
    tasks: Rc<RefCell<Vec<Task>>>,
    on: Rc<Cell<Option<Date>>>,
}

/// Draw the rows from each list `tasks` emits, and redraw the last one when
/// `clock` ticks into another day ([`day_tick`], #1719), without the list
/// being published again. The shell feeds them `tasks::tasks()` and
/// `clock::now()`; a test, signals it owns.
///
/// Each render reads its clock once and hands that one read to every row's
/// label ([`rebuild_list`]): a publish reads it fresh ([`zoned_now`]), the
/// day tick reads it at the tick's instant. Both binds hold `group` weakly
/// and use their own `group` parameter, so neither pins the widget they
/// draw into; what they capture is the three row tracks, the monitor and
/// [`Drawn`], none of which holds `group`.
fn wire_tasks_bind<T, C>(
    tasks: T,
    clock: C,
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<adw::PreferencesRow>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
    overflow_track: &Rc<RefCell<Option<adw::ActionRow>>>,
    monitor: &Monitor,
) where
    T: Signal<Item = Vec<Task>> + 'static,
    C: Signal<Item = jiff::ZonedDateTime> + 'static,
{
    let drawn = Drawn::default();
    {
        let rows_track = rows_track.clone();
        let placeholder_track = placeholder_track.clone();
        let overflow_track = overflow_track.clone();
        let monitor = monitor.clone();
        let drawn = drawn.clone();
        bind(tasks, group, move |group, ts| {
            let now = zoned_now();
            rebuild_list(
                group,
                &rows_track,
                &placeholder_track,
                &overflow_track,
                &ts,
                &monitor,
                &now,
            );
            drawn.on.set(Some(now.date()));
            *drawn.tasks.borrow_mut() = ts;
        });
    }
    let rows_track = rows_track.clone();
    let placeholder_track = placeholder_track.clone();
    let overflow_track = overflow_track.clone();
    let monitor = monitor.clone();
    let last_minute: Cell<Option<i64>> = Cell::new(None);
    bind(clock, group, move |group, tick| {
        let Some(now) = day_tick(&last_minute, drawn.on.get(), tick.timestamp()) else {
            return;
        };
        // Cloned out rather than borrowed across the rebuild's GTK calls
        // (#643); a list is a few `Task`s, and this runs once a day.
        let ts = drawn.tasks.borrow().clone();
        rebuild_list(
            group,
            &rows_track,
            &placeholder_track,
            &overflow_track,
            &ts,
            &monitor,
            &now,
        );
        drawn.on.set(Some(now.date()));
    });
}

/// One step of the rows' day tick ([`wire_tasks_bind`], #1719) at the instant
/// `at`: the clock to redraw the rows at when its date is not `drawn_on`, the
/// date they were last drawn on; `None` otherwise, and while nothing has been
/// drawn yet.
///
/// Shaped on the calendar drawer's `minute_tick`: the key is the instant's
/// own minute, so 59 ticks in 60 read no zone at all, and the tick that
/// passes reads the zone the host has now, past jiff's 5-minute cache of it
/// ([`fresh_system_zone`], the read [`zoned_now`] makes). So the rows turn
/// over at the first tick past midnight (a local midnight falls on a minute
/// wherever the offset is whole minutes), and within a minute of a host
/// time-zone change that moves the date, with no republish of the list.
fn day_tick(
    last_minute: &Cell<Option<i64>>,
    drawn_on: Option<Date>,
    at: jiff::Timestamp,
) -> Option<jiff::ZonedDateTime> {
    let minute = at.as_second().div_euclid(60);
    if last_minute.replace(Some(minute)) == Some(minute) {
        return None;
    }
    let drawn_on = drawn_on?;
    let now = at.to_zoned_datetime(fresh_system_zone());
    (now.date() != drawn_on).then_some(now)
}

/// Replace the rows with `ts`'s first [`MAX_VISIBLE_TASKS`], drawn at `now`:
/// the clock every row's due label reads ([`tasks::format_due_at`]), read
/// once by the caller for the whole render (#1717 review), so no two rows
/// can read different days or zones, and a test can draw them at any day.
fn rebuild_list(
    group: &adw::PreferencesGroup,
    rows_track: &Rc<RefCell<Vec<adw::PreferencesRow>>>,
    placeholder_track: &Rc<RefCell<Option<adw::ActionRow>>>,
    overflow_track: &Rc<RefCell<Option<adw::ActionRow>>>,
    ts: &[Task],
    monitor: &Monitor,
    now: &jiff::ZonedDateTime,
) {
    // All three cells are taken, not `borrow_mut()`-ed: a chained `RefMut`
    // temporary stays alive across the `remove()` calls below (for a `for` it
    // spans the whole loop; for an `if let` the whole then-block), and a
    // synchronous emission re-entering any of them panics from inside a glib
    // callback, which aborts the process. `RefCell::take()` ends its borrow
    // before it returns (#643).
    for row in rows_track.take() {
        group.remove(&row);
    }
    if let Some(p) = placeholder_track.take() {
        group.remove(&p);
    }
    if let Some(o) = overflow_track.take() {
        group.remove(&o);
    }

    if ts.is_empty() {
        let placeholder = adw::ActionRow::builder()
            .title("No tasks")
            .subtitle("Tap + to add one.")
            .activatable(false)
            .build();
        group.add(&placeholder);
        *placeholder_track.borrow_mut() = Some(placeholder);
        return;
    }

    let visible = ts.len().min(MAX_VISIBLE_TASKS);
    let mut new_rows: Vec<adw::PreferencesRow> = Vec::with_capacity(visible);
    for t in ts.iter().take(visible) {
        let row = build_task_row(t, monitor, now);
        group.add(&row);
        new_rows.push(row);
    }
    *rows_track.borrow_mut() = new_rows;

    if ts.len() > visible {
        let hidden = ts.len() - visible;
        let overflow = adw::ActionRow::builder()
            .title(format!("+ {hidden} more"))
            .subtitle("Open in Evolution / GNOME To Do for the full list.")
            .activatable(false)
            .build();
        overflow.add_css_class("dim-label");
        group.add(&overflow);
        *overflow_track.borrow_mut() = Some(overflow);
    }
}

// ── One row ──────────────────────────────────────────────────────────────────

/// Build a custom two-line task row as an `adw::PreferencesRow`.
///
/// Layout:
/// ```text
/// ┌─────────────────────────────────────────────────────┐
/// │ [✓] Bold title            [due chip]  [list badge]  │
/// │     Note / description line (ellipsized, muted)     │
/// └─────────────────────────────────────────────────────┘
/// ```
///
/// Using `adw::PreferencesRow` (an `AdwPreferencesRow` subclass of
/// `GtkListBoxRow`) ensures `adw::PreferencesGroup::add` inserts the row
/// directly rather than double-wrapping it in an anonymous
/// `GtkListBoxRow`. The row is `activatable`; clicking its body (anywhere
/// except the checkbox) opens the edit popover. The checkbox fires
/// `set_completed` directly.
///
/// The due chip reads "today" at `now`, the render's one clock read
/// ([`rebuild_list`]).
fn build_task_row(
    task: &Task,
    monitor: &Monitor,
    now: &jiff::ZonedDateTime,
) -> adw::PreferencesRow {
    let row = adw::PreferencesRow::new();
    row.add_css_class("ts-task-row");
    row.set_activatable(true);

    // Outer padding box — gives the row the same inset as adw::ActionRow.
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    outer.set_margin_top(8);
    outer.set_margin_bottom(8);
    outer.set_margin_start(12);
    outer.set_margin_end(12);
    outer.set_valign(gtk::Align::Center);

    // Checkbox — wired to set_completed. NeedsAction + InProcess both
    // render unchecked (those are the only states the service surfaces).
    let check = gtk::CheckButton::new();
    check.set_valign(gtk::Align::Center);
    check.set_active(false);
    let list_uid_cb = task.list_uid.clone();
    let uid_cb = task.uid.clone();
    check.connect_toggled(move |c| {
        tasks::set_completed(&list_uid_cb, &uid_cb, c.is_active());
    });
    outer.append(&check);

    // Content: vertical box holding header line + optional note line.
    let content = gtk::Box::new(gtk::Orientation::Vertical, 2);
    content.set_hexpand(true);
    content.set_valign(gtk::Align::Center);

    // ── Header line: bold title | spacer | optional due chip | list badge ──
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    header.set_hexpand(true);

    let title_lbl = gtk::Label::new(Some(&task.summary));
    title_lbl.add_css_class("ts-task-title");
    title_lbl.set_halign(gtk::Align::Start);
    title_lbl.set_hexpand(true);
    title_lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_lbl.set_xalign(0.0);
    header.append(&title_lbl);

    // Optional due chip — small muted label before the badge.
    let due_text = tasks::format_due_at(task, now);
    if !due_text.is_empty() {
        let due_lbl = gtk::Label::new(Some(&due_text));
        due_lbl.add_css_class("ts-task-due");
        due_lbl.set_halign(gtk::Align::End);
        due_lbl.set_valign(gtk::Align::Center);
        header.append(&due_lbl);
    }

    // List-name badge pill — top-right, identifies which task list.
    let badge = gtk::Label::new(Some(&task.list_name));
    badge.add_css_class("ts-task-badge");
    badge.set_halign(gtk::Align::End);
    badge.set_valign(gtk::Align::Center);
    header.append(&badge);

    content.append(&header);

    // ── Note line — hidden when description is None/empty ──────────────
    if let Some(ref desc) = task.description {
        // The VTODO DESCRIPTION is stored verbatim (only trimmed) in the
        // service layer, so it can carry embedded hard `\n` newlines. Pango
        // treats each `\n` as a separate paragraph, and `set_lines(n)` only
        // caps wrapping *within* a paragraph — it does NOT limit the number of
        // hard-newline paragraphs. That's why PR #129's `set_lines(2)` still
        // rendered every line of a multi-line body (issue #126). We must
        // pre-clamp the text ourselves before handing it to the label.
        let logical: Vec<&str> = desc.lines().take(2).collect();
        let note_lbl = if logical.len() == 2 {
            // ≥2 logical lines: keep the first two, one physical line each
            // (wrap OFF so a long line can't spill onto a 3rd line), and let
            // ellipsize trim any over-wide line. Guaranteed ≤2 visual lines.
            let clamped = logical[..2].join("\n");
            let lbl = gtk::Label::new(Some(&clamped));
            lbl.set_wrap(false);
            lbl
        } else {
            // Exactly one logical line: allow wrapping so a long single line
            // flows onto a 2nd line, then `set_lines(2)` + ellipsize cap it.
            let lbl = gtk::Label::new(Some(desc));
            lbl.set_wrap(true);
            lbl.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            lbl.set_lines(2);
            lbl
        };
        note_lbl.add_css_class("ts-task-note");
        note_lbl.set_halign(gtk::Align::Start);
        note_lbl.set_xalign(0.0);
        note_lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
        content.append(&note_lbl);
    }

    outer.append(&content);
    row.set_child(Some(&outer));

    // Tap-to-edit: `row-activated` fires when the body (not checkbox) is clicked.
    let task_for_edit = task.clone();
    let monitor_for_edit = monitor.clone();
    row.connect_activate(move |r| {
        open_edit_popover(r.upcast_ref(), &task_for_edit, &monitor_for_edit);
    });

    row
}

// ── Create popover (add button) ──────────────────────────────────────────────

fn build_create_popover(
    anchor: &gtk::MenuButton,
    lists_track: &Rc<RefCell<Vec<TaskList>>>,
    monitor: &Monitor,
) -> gtk::Popover {
    let popover = gtk::Popover::new();
    popover.add_css_class("ts-task-popover");
    // The sidebar is a layer-shell surface; without a catcher this popover
    // wouldn't dismiss on outside-click under niri (issue #9).
    hytte::ui::attach_dismiss_catcher(&popover, monitor);

    let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
    column.set_margin_top(8);
    column.set_margin_bottom(8);
    column.set_margin_start(8);
    column.set_margin_end(8);
    column.set_width_request(280);

    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("New task…"));
    entry.add_css_class("ts-task-entry");
    column.append(&entry);

    // List picker — populated each time the popover opens from the
    // shared `lists_track`. Hidden when there's only one list (clutter
    // when there's no choice to make).
    let list_picker = gtk::DropDown::from_strings(&[]);
    list_picker.add_css_class("ts-task-list-picker");
    column.append(&list_picker);

    let due_picker = DuePicker::new();
    column.append(due_picker.widget());

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    let create = gtk::Button::with_label("Add");
    create.add_css_class("suggested-action");
    create.set_sensitive(false);
    actions.append(&cancel);
    actions.append(&create);
    column.append(&actions);

    // Enable Create button only when the entry has non-whitespace text
    // AND at least one task list exists (otherwise there's nowhere to
    // put the new task).
    let create_for_changed = create.clone();
    let lists_for_changed = lists_track.clone();
    entry.connect_changed(move |e| {
        let has_text = !e.text().trim().is_empty();
        let has_list = !lists_for_changed.borrow().is_empty();
        create_for_changed.set_sensitive(has_text && has_list);
    });

    // Cancel: just close the popover and reset state.
    //
    // The popover handle is **weak** (#1176). `cancel` is a descendant of the
    // popover (`popover → column → actions → cancel`), so a strong
    // `popover.clone()` here closes a refcount cycle GTK never breaks and the
    // whole popover subtree outlives the sidebar block that built it — one
    // copy per monitor hot-plug. `entry`/`due_picker` are *siblings*, not
    // ancestors, so capturing those strongly is not a cycle and stays as it
    // was (the `bind`-pin carve-out, applied to `connect_*`).
    let popover_for_cancel = popover.downgrade();
    let entry_for_cancel = entry.clone();
    let due_picker_for_cancel = due_picker.clone();
    cancel.connect_clicked(move |_| {
        if let Some(popover) = popover_for_cancel.upgrade() {
            popover.popdown();
        }
        entry_for_cancel.set_text("");
        due_picker_for_cancel.reset();
    });

    // Create.
    //
    // Both the popover and the `anchor` are weak, for the same reason: the
    // anchor is the `gtk::MenuButton` this popover is *set on*
    // (`build_header`'s `add_btn.set_popover(…)`), so a strong capture makes
    // `add_btn → popover → column → create → do_create → add_btn`.
    //
    // `do_create` takes the entry as its **own argument** rather than
    // capturing a clone (#1176 item 3). The handler below hangs off `entry`
    // itself, so a captured `entry.clone()` would put the entry in its own
    // handler list — the `panels/bluetooth.rs` self-pin one file over, and
    // the reason the whole `DuePicker` this closure holds used to leak once
    // per Add-button press: an immortal entry keeps everything its handler
    // owns immortal too. The Add *button*'s handler is a **different**
    // widget's, so the clone it needs is the sibling carve-out and stays a
    // clone.
    let popover_for_create = popover.downgrade();
    let anchor_for_create = anchor.downgrade();
    let due_picker_for_create = due_picker.clone();
    let lists_for_create = lists_track.clone();
    let list_picker_for_create = list_picker.clone();
    let do_create = move |entry: &gtk::Entry| {
        let summary = entry.text().trim().to_string();
        if summary.is_empty() {
            return;
        }
        // Read the dropdown *before* borrowing (#643). The `drop(lists)` below
        // used to come after `list_picker_for_create.selected()`, so the `Ref`
        // was live across that call; the sweep's four-spelling definition says
        // "any borrow across a GTK call" and does not carve out getters, so
        // rather than lean on `selected()` being a plain property read, the two
        // statements are simply swapped. `wire_lists_bind` holds the
        // `borrow_mut()` counterparty on this cell.
        let idx = list_picker_for_create.selected() as usize;
        let lists = lists_for_create.borrow();
        let Some(list) = lists.get(idx) else {
            return;
        };
        let _ = tasks::create_task(list.uid.clone(), summary, due_picker_for_create.value());
        drop(lists);
        entry.set_text("");
        due_picker_for_create.reset();
        if let Some(popover) = popover_for_create.upgrade() {
            popover.popdown();
        }
        if let Some(anchor) = anchor_for_create.upgrade() {
            anchor.grab_focus();
        }
    };
    // The Add button's handle on the entry is **weak**, which is not the
    // sibling carve-out it looks like. `entry.connect_changed` above holds a
    // strong `create` (it toggles the button's sensitivity), so a strong
    // `entry.clone()` here closes `entry → create → entry`: a two-widget
    // refcount cycle in which each capture is, on its own, the perfectly
    // correct sibling shape. Measured — with a strong clone here the entry
    // and the whole `DuePicker` behind it survive the popover exactly as
    // they did before this fix. `nix/lint-bind-pins.py` cannot see this one
    // (it reads ancestry, and these two are siblings); the test below is what
    // holds it.
    let do_create_for_button = do_create.clone();
    let entry_for_button = entry.downgrade();
    create.connect_clicked(move |_| {
        if let Some(entry) = entry_for_button.upgrade() {
            do_create_for_button(&entry);
        }
    });

    entry.connect_activate(move |entry| do_create(entry));

    // Reset state every time the popover opens; sync the list picker
    // to whatever the current `lists_track` contains.
    let entry_for_show = entry.clone();
    let due_picker_for_show = due_picker.clone();
    let list_picker_for_show = list_picker.clone();
    let lists_for_show = lists_track.clone();
    let create_for_show = create.clone();
    popover.connect_show(move |_| {
        entry_for_show.set_text("");
        due_picker_for_show.reset();
        // Clone out first: an argument-position `Ref` lives for the whole
        // statement, i.e. across `sync_list_picker`'s GTK work, while
        // `wire_lists_bind` holds the `borrow_mut()` counterparty (#643).
        let lists = lists_for_show.borrow().clone();
        sync_list_picker(&list_picker_for_show, &lists);
        // Re-evaluate the Add button: empty entry but maybe now with
        // lists (or still without).
        create_for_show.set_sensitive(false);
        entry_for_show.grab_focus();
    });

    popover.set_child(Some(&column));
    popover
}

/// Rebuild the `GtkDropDown`'s items from `lists`. Hides the picker
/// entirely when there's zero or one list (no choice to make). Selects
/// the first item by default.
fn sync_list_picker(picker: &gtk::DropDown, lists: &[TaskList]) {
    let names: Vec<&str> = lists.iter().map(|l| l.display_name.as_str()).collect();
    let strings = gtk::StringList::new(&names);
    picker.set_model(Some(&strings));
    if !lists.is_empty() {
        picker.set_selected(0);
    }
    picker.set_visible(lists.len() > 1);
}

// ── Edit popover (row body click) ────────────────────────────────────────────

fn open_edit_popover(parent: &gtk::Widget, task: &Task, monitor: &Monitor) {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
    column.set_margin_top(8);
    column.set_margin_bottom(8);
    column.set_margin_start(8);
    column.set_margin_end(8);
    column.set_width_request(260);

    let entry = gtk::Entry::new();
    entry.set_text(&task.summary);
    column.append(&entry);

    let due_picker = DuePicker::new();
    due_picker.set_value(task.due.as_ref(), task.due_all_day);
    column.append(due_picker.widget());

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.set_halign(gtk::Align::End);
    let delete = gtk::Button::with_label("Delete");
    delete.add_css_class("destructive-action");
    delete.add_css_class("flat");
    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("flat");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    actions.append(&delete);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    actions.append(&spacer);
    actions.append(&cancel);
    actions.append(&save);
    column.append(&actions);

    // `Popup` folds in what this used to hand-roll: the per-monitor
    // outside-click catcher the sidebar layer surface needs under niri (#9),
    // and unparent-on-close so each row-tap builds a fresh popover instead of
    // accumulating them on the row.
    let popup = Popup::new(parent)
        .child(column)
        .has_arrow(true)
        .css_class("ts-task-popover")
        .dismiss_catcher(monitor)
        .unparent_on_close(true)
        .build();
    let popover = popup.popover().clone();

    // Weak popover handles throughout (#1176): every one of these buttons is
    // a descendant of the popover it dismisses (`popover → column → actions →
    // save|cancel|delete`), so a strong clone is a cycle GTK never breaks and
    // the popover — plus its entry, due picker and dismiss catcher — survives
    // the row tap that built it, once per tap. `unparent_on_close` retires the
    // popover from the row but cannot free it while its own children hold it.
    // `do_save` takes the entry as its own argument for the reason
    // `build_create_popover`'s `do_create` does (#1176 item 3) — and this is
    // the site that shape costs the most, because `open_edit_popover` runs
    // **once per task row tap**: a captured `entry.clone()` would leave every
    // tapped row's entry in its own handler list, and with it the whole
    // `DuePicker` this closure holds.
    let popover_for_save = popover.downgrade();
    let due_picker_for_save = due_picker.clone();
    let list_uid_for_save = task.list_uid.clone();
    let uid_for_save = task.uid.clone();
    let do_save = move |entry: &gtk::Entry| {
        let summary = entry.text().trim().to_string();
        if summary.is_empty() {
            return;
        }
        tasks::edit_task(
            &list_uid_for_save,
            &uid_for_save,
            summary,
            due_picker_for_save.value(),
        );
        if let Some(popover) = popover_for_save.upgrade() {
            popover.popdown();
        }
    };
    // Weak for the reason `build_create_popover`'s Add button is weak, taken
    // here pre-emptively: this entry has no `connect_changed` holding `save`
    // today, so a strong clone would close no cycle *yet* — and that is
    // exactly the kind of edge a later "disable Save on an empty summary"
    // would add without anyone re-deriving the two-hop argument. The upgrade
    // costs one branch on a button press.
    let do_save_for_button = do_save.clone();
    let entry_for_button = entry.downgrade();
    save.connect_clicked(move |_| {
        if let Some(entry) = entry_for_button.upgrade() {
            do_save_for_button(&entry);
        }
    });

    entry.connect_activate(move |entry| do_save(entry));

    let popover_for_cancel = popover.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(popover) = popover_for_cancel.upgrade() {
            popover.popdown();
        }
    });

    let popover_for_delete = popover.downgrade();
    let list_uid_for_delete = task.list_uid.clone();
    let uid_for_delete = task.uid.clone();
    delete.connect_clicked(move |_| {
        tasks::delete_task(&list_uid_for_delete, &uid_for_delete);
        if let Some(popover) = popover_for_delete.upgrade() {
            popover.popdown();
        }
    });

    popup.show();
    entry.grab_focus();
}

// ── Inline due picker (used by both popovers) ────────────────────────────────

/// Compact mini-picker: "No date" / "Today" / "Tomorrow" / "Pick…" toggle
/// row. The "Pick…" branch surfaces a `gtk::Calendar` underneath. Dates
/// are stored as local-midnight (all-day semantics); the service maps
/// them back into a UTC DTSTART on write.
#[derive(Clone)]
struct DuePicker {
    container: gtk::Box,
    mode: Rc<RefCell<DueMode>>,
    selected: Rc<RefCell<Option<Date>>>,
    summary_label: gtk::Label,
    calendar: gtk::Calendar,
    calendar_wrap: gtk::Revealer,
    // Chip references kept so [`Self::set_value`] can sync the visible
    // toggle when seeding the picker from an existing task.
    chip_none: gtk::ToggleButton,
    chip_today: gtk::ToggleButton,
    chip_tomorrow: gtk::ToggleButton,
    chip_pick: gtk::ToggleButton,
}

/// Handler-side view of [`DuePicker`] holding every widget weakly (#1176).
///
/// [`DuePicker`] is `Clone` and five of its own widgets' handlers need it —
/// four `connect_toggled`, one `connect_day_selected` — so a strong clone on
/// that side means the container is reachable from its own children's handler
/// lists. GTK breaks no refcount cycle, so the picker (and the popover column
/// it sits in) would leak once per row tap. The two `Rc` cells stay strong
/// deliberately: they hold no widget, so they close no cycle, and keeping
/// them means [`Self::upgrade`] can hand back a whole `DuePicker` instead of
/// a parallel set of accessors. Same shape as `widgets/mpris.rs`'s
/// `Refreeze`, which weakens its handles for the same reason.
struct WeakDuePicker {
    container: glib::WeakRef<gtk::Box>,
    mode: Rc<RefCell<DueMode>>,
    selected: Rc<RefCell<Option<Date>>>,
    summary_label: glib::WeakRef<gtk::Label>,
    calendar: glib::WeakRef<gtk::Calendar>,
    calendar_wrap: glib::WeakRef<gtk::Revealer>,
    chip_none: glib::WeakRef<gtk::ToggleButton>,
    chip_today: glib::WeakRef<gtk::ToggleButton>,
    chip_tomorrow: glib::WeakRef<gtk::ToggleButton>,
    chip_pick: glib::WeakRef<gtk::ToggleButton>,
}

impl WeakDuePicker {
    /// The picker, or `None` once its widgets have been freed — which is the
    /// whole point: a handler that fires during teardown does nothing rather
    /// than keeping the tree alive to be able to.
    ///
    /// The `None` arm **logs**. It is expected during teardown and nothing is
    /// wrong when it happens then, hence `debug!` rather than `warn!` — but
    /// the upgrade is all-or-nothing across nine handles, so if the invariant
    /// behind it ever breaks the failure mode is a visible, clickable,
    /// completely **inert** due picker, and a log line is the difference
    /// between diagnosing that in one `RUST_LOG=trollshell=debug` run and
    /// staring at a chip that silently does nothing. The invariant: a strong
    /// [`DuePicker`] always lives in a *sibling's* handler while the popover
    /// is mounted (the Add/Save button's closure holds one), so an upgrade can
    /// only fail once the popover itself is gone.
    fn upgrade(&self) -> Option<DuePicker> {
        let picker = self.try_upgrade();
        if picker.is_none() {
            tracing::debug!(
                "tasks: a due-picker handler fired after the picker's widgets were freed — \
                 ignoring. Expected while a popover is being torn down; if it appears while the \
                 popover is on screen the picker is inert, and the sibling strong handle that \
                 should have kept it alive is gone (#1176)"
            );
        }
        picker
    }

    /// All nine widget handles, or nothing. See [`Self::upgrade`], which is
    /// the entry point every handler uses; this half exists only so the `?`
    /// chain stays a chain and the `None` arm has somewhere to be logged.
    fn try_upgrade(&self) -> Option<DuePicker> {
        Some(DuePicker {
            container: self.container.upgrade()?,
            mode: Rc::clone(&self.mode),
            selected: Rc::clone(&self.selected),
            summary_label: self.summary_label.upgrade()?,
            calendar: self.calendar.upgrade()?,
            calendar_wrap: self.calendar_wrap.upgrade()?,
            chip_none: self.chip_none.upgrade()?,
            chip_today: self.chip_today.upgrade()?,
            chip_tomorrow: self.chip_tomorrow.upgrade()?,
            chip_pick: self.chip_pick.upgrade()?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DueMode {
    None,
    Today,
    Tomorrow,
    Pick,
}

/// [`DuePicker::value`]'s pure part: the due instant `mode` (and, in "Pick"
/// mode, the `selected` date) stands for, read in `now`'s zone. A day is
/// the instant it starts ([`hytte::services::calendar::local_midnight`]).
///
/// That was local 00:00 via `.single()`, which is `None` on a day whose
/// midnight happens twice (a fall-back fold at 00:00, e.g. Havana's November
/// Sunday) and, in a zone that reads a gap strictly, on one whose midnight
/// is skipped. `None` is this picker's "No date", so saving such a day
/// created the task with no due date, and editing a task due that day
/// removed its due date (#1554).
///
/// In `now`'s zone, so those days can be tested against a real zone without
/// touching the process-wide `TZ`. `None` too for a "Tomorrow" past the last
/// day jiff has (9999-12-31), which nobody picks.
fn due_value(
    mode: DueMode,
    selected: Option<jiff::civil::Date>,
    now: &jiff::ZonedDateTime,
) -> Option<jiff::ZonedDateTime> {
    let today = now.date();
    let date = match mode {
        DueMode::None => return None,
        DueMode::Today => today,
        DueMode::Tomorrow => today.tomorrow().ok()?,
        DueMode::Pick => selected?,
    };
    Some(local_midnight(date, now.time_zone()))
}

/// [`DuePicker::value`] without the widget: the due instant `mode` (and, in
/// "Pick" mode, `selected`) stands for, by [`due_value`], with today and the
/// day's start read in the viewer's zone as of this call.
///
/// The zone is [`fresh_system_zone`] (through [`zoned_now`]), read once and
/// used for the whole answer. Reread: jiff keeps the system zone for up to 5
/// minutes, so just after a host time-zone change a "Today" would be today's
/// start in the old zone: the #1703 review moved a running shell from Berlin
/// to New York at 20:00 on 2026-12-15 and the picker wrote
/// `DUE:20261215T230000Z`, 18:00 that day in New York, already overdue. Read
/// once: today and the day's start come from the same zone even if another
/// thread resets jiff's process-wide cache in between. Once per read, which is
/// once per save, not per task row. The answer is what
/// `tasks::create_task`/`edit_task` take since #1696, and they write it as
/// the UTC instant it names, byte for byte as before.
fn picked_due(mode: DueMode, selected: Option<Date>) -> Option<jiff::ZonedDateTime> {
    due_value(mode, selected, &zoned_now())
}

/// [`DuePicker::set_value`]'s pure part: the chip `due` seeds the picker with
/// at `now`, the instant in the zone the host has now, and in "Pick" mode the
/// date it selects. The due's date is its own (read in the zone it carries,
/// the tasks pass's), and "today" is `now`'s date, for every due: the today
/// [`due_value`] saves "Today" and "Tomorrow" against. A seam, so the seeding
/// can be tested without GTK, the real clock or the host's zone.
///
/// **Not the label's "today".** [`tasks::format_due`] reads a timed due's
/// "today" in the zone the due carries ([`tasks::today_for_due`]), because
/// the label also shows the due's wall clock, read in that zone: "Today,
/// 06:00" is one zone's date and clock. The picker shows no clock. It names
/// a day and saves that day's midnight in the zone the host has now, so it
/// reads "today" there too. The two differ only for a timed due, and only
/// after a host time-zone change until the next tasks pass republishes the
/// list in the new zone (`needs_publish`). There, a today read in the due's
/// zone moved a saved due: the #1717 review's Berlin pass read
/// `DUE:20261217T050000Z` (00:00 on the 17th in New York), and at 19:00 on
/// the 16th in New York (the 17th in Berlin) the popover opened on "Today"
/// and saving it unchanged wrote `…16T05:00Z`, a day early. `main` before
/// #1696 read chrono's `Local` today here for every due, as this does.
fn seeded_mode(
    due: Option<&jiff::ZonedDateTime>,
    now: &jiff::ZonedDateTime,
) -> (DueMode, Option<Date>) {
    let Some(due) = due else {
        return (DueMode::None, None);
    };
    let date = due.date();
    let today = now.date();
    if date == today {
        (DueMode::Today, None)
    } else if today.tomorrow().ok() == Some(date) {
        (DueMode::Tomorrow, None)
    } else {
        (DueMode::Pick, Some(date))
    }
}

/// [`DuePicker::set_value`] without the widget: [`seeded_mode`] now, in the
/// viewer's zone as the host has it now ([`zoned_now`], reread past jiff's
/// cache of it, as [`picked_due`] reads it), so a due seeds from the host's
/// today, the one a save reads, even before the next tasks pass republishes
/// the list in a new zone (#1716). Once per seeding, which is once per
/// popover open.
fn seeded_now(due: Option<&jiff::ZonedDateTime>) -> (DueMode, Option<Date>) {
    seeded_mode(due, &zoned_now())
}

impl DuePicker {
    fn new() -> Self {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 6);
        container.add_css_class("ts-task-due-picker");

        let chips = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        chips.add_css_class("linked");

        let none_btn = gtk::ToggleButton::with_label("No date");
        let today_btn = gtk::ToggleButton::with_label("Today");
        let tomorrow_btn = gtk::ToggleButton::with_label("Tomorrow");
        let pick_btn = gtk::ToggleButton::with_label("Pick\u{2026}");
        for b in [&none_btn, &today_btn, &tomorrow_btn, &pick_btn] {
            b.add_css_class("ts-task-due-chip");
        }
        // Group so exactly one stays toggled at a time.
        today_btn.set_group(Some(&none_btn));
        tomorrow_btn.set_group(Some(&none_btn));
        pick_btn.set_group(Some(&none_btn));
        none_btn.set_active(true);

        chips.append(&none_btn);
        chips.append(&today_btn);
        chips.append(&tomorrow_btn);
        chips.append(&pick_btn);
        container.append(&chips);

        let summary_label = gtk::Label::new(None);
        summary_label.add_css_class("dim-label");
        summary_label.add_css_class("ts-task-due-summary");
        summary_label.set_halign(gtk::Align::Start);
        summary_label.set_visible(false);
        container.append(&summary_label);

        let calendar = gtk::Calendar::new();
        let calendar_wrap = gtk::Revealer::new();
        calendar_wrap.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        calendar_wrap.set_transition_duration(140);
        calendar_wrap.set_child(Some(&calendar));
        container.append(&calendar_wrap);

        let picker = Self {
            container,
            mode: Rc::new(RefCell::new(DueMode::None)),
            selected: Rc::new(RefCell::new(None)),
            summary_label,
            calendar: calendar.clone(),
            calendar_wrap: calendar_wrap.clone(),
            chip_none: none_btn.clone(),
            chip_today: today_btn.clone(),
            chip_tomorrow: tomorrow_btn.clone(),
            chip_pick: pick_btn.clone(),
        };

        // Hook up the chips — through [`WeakDuePicker`], never `picker.clone()`
        // (#1176). Each of these handlers hangs off a widget the picker itself
        // holds, so a strong self-clone closes `container → chips → chip_none →
        // handler → picker → container`, a refcount cycle GTK never breaks: the
        // whole picker would outlive the popover that built it, once per task
        // row tap and once per Add-button press.
        let p = picker.downgrade();
        none_btn.connect_toggled(move |b| {
            if b.is_active()
                && let Some(p) = p.upgrade()
            {
                p.set_mode(DueMode::None);
            }
        });
        let p = picker.downgrade();
        today_btn.connect_toggled(move |b| {
            if b.is_active()
                && let Some(p) = p.upgrade()
            {
                p.set_mode(DueMode::Today);
            }
        });
        let p = picker.downgrade();
        tomorrow_btn.connect_toggled(move |b| {
            if b.is_active()
                && let Some(p) = p.upgrade()
            {
                p.set_mode(DueMode::Tomorrow);
            }
        });
        let p = picker.downgrade();
        pick_btn.connect_toggled(move |b| {
            if b.is_active()
                && let Some(p) = p.upgrade()
            {
                p.set_mode(DueMode::Pick);
            }
        });

        let p = picker.downgrade();
        calendar.connect_day_selected(move |c| {
            let y = c.year();
            let m = c.month() + 1; // gtk::Calendar months are 0-indexed
            let d = c.day();
            if let (Ok(y), Ok(m), Ok(d)) = (i16::try_from(y), i8::try_from(m), i8::try_from(d))
                && let Ok(date) = Date::new(y, m, d)
                && let Some(p) = p.upgrade()
            {
                *p.selected.borrow_mut() = Some(date);
                p.refresh_summary();
            }
        });

        picker
    }

    fn widget(&self) -> &gtk::Box {
        &self.container
    }

    /// A handle this picker's own widgets may hold — see [`WeakDuePicker`].
    fn downgrade(&self) -> WeakDuePicker {
        WeakDuePicker {
            container: self.container.downgrade(),
            mode: Rc::clone(&self.mode),
            selected: Rc::clone(&self.selected),
            summary_label: self.summary_label.downgrade(),
            calendar: self.calendar.downgrade(),
            calendar_wrap: self.calendar_wrap.downgrade(),
            chip_none: self.chip_none.downgrade(),
            chip_today: self.chip_today.downgrade(),
            chip_tomorrow: self.chip_tomorrow.downgrade(),
            chip_pick: self.chip_pick.downgrade(),
        }
    }

    fn set_mode(&self, mode: DueMode) {
        *self.mode.borrow_mut() = mode;
        match mode {
            DueMode::None | DueMode::Today | DueMode::Tomorrow => {
                self.calendar_wrap.set_reveal_child(false);
            }
            DueMode::Pick => {
                self.calendar_wrap.set_reveal_child(true);
                // Seed the calendar with today if nothing selected yet.
                if self.selected.borrow().is_none() {
                    let today = zoned_now().date();
                    *self.selected.borrow_mut() = Some(today);
                    if let Some(dt) = glib_date(today) {
                        self.calendar.select_day(&dt);
                    }
                }
            }
        }
        self.refresh_summary();
    }

    fn refresh_summary(&self) {
        // Copy both values out first (#643). `match *self.mode.borrow() { … }`
        // borrows the place expression for the *whole* match, so the `Ref` was
        // live across every arm's `set_visible`/`set_text` — spelling (3) — with
        // a second, nested `self.selected.borrow()` inside the `Pick` arm. Three
        // `borrow_mut()` counterparties sit on `mode` (`set_mode`, `set_value`,
        // `reset`) and three more on `selected`, and one of them —
        // `set_mode` — is reached from a `connect_toggled` handler on the chips.
        // Both cells hold `Copy` payloads, so this is a plain register copy.
        let mode = *self.mode.borrow();
        let selected = *self.selected.borrow();
        match mode {
            DueMode::None => {
                self.summary_label.set_visible(false);
            }
            DueMode::Today => {
                self.summary_label.set_visible(true);
                self.summary_label.set_text("Due today");
            }
            DueMode::Tomorrow => {
                self.summary_label.set_visible(true);
                self.summary_label.set_text("Due tomorrow");
            }
            DueMode::Pick => {
                let label = selected.map_or_else(
                    || "Pick a date".to_string(),
                    |d| pick_summary(d, zoned_now().date()),
                );
                self.summary_label.set_visible(true);
                self.summary_label.set_text(&label);
            }
        }
    }

    /// Current value as the start of the chosen day, in local time. Returns
    /// `None` when the picker is in "No date" mode, or in "Pick" mode with no
    /// date selected yet. See [`picked_due`].
    fn value(&self) -> Option<jiff::ZonedDateTime> {
        picked_due(*self.mode.borrow(), *self.selected.borrow())
    }

    /// Seed the picker from an existing task. Picks "Today"/"Tomorrow" when
    /// the date matches; otherwise falls to "Pick" with the date selected.
    /// Flips the visible chip in sync so the popover doesn't open with
    /// `mode = Today` but the "No date" chip still pressed.
    ///
    /// "Today" is read where the host is now, for a timed due and a
    /// date-only one (`_all_day`) alike: the today a save reads
    /// ([`seeded_now`], [`seeded_mode`] for why it is not the label's).
    fn set_value(&self, due: Option<&jiff::ZonedDateTime>, _all_day: bool) {
        let (mode, picked) = seeded_now(due);
        if let Some(date) = picked {
            *self.selected.borrow_mut() = Some(date);
            if let Some(gdt) = glib_date(date) {
                self.calendar.select_day(&gdt);
            }
        }
        *self.mode.borrow_mut() = mode;
        self.set_active_chip(mode);
        self.calendar_wrap.set_reveal_child(mode == DueMode::Pick);
        self.refresh_summary();
    }

    /// Flip the matching chip on; `set_group` deactivates the siblings.
    /// The resulting `toggled` signal fires the chip's handler which
    /// re-runs `set_mode` — that's idempotent (same mode is already
    /// stored), so the redundancy is harmless.
    fn set_active_chip(&self, mode: DueMode) {
        let target = match mode {
            DueMode::None => &self.chip_none,
            DueMode::Today => &self.chip_today,
            DueMode::Tomorrow => &self.chip_tomorrow,
            DueMode::Pick => &self.chip_pick,
        };
        target.set_active(true);
    }

    fn reset(&self) {
        *self.mode.borrow_mut() = DueMode::None;
        *self.selected.borrow_mut() = None;
        self.calendar_wrap.set_reveal_child(false);
        self.refresh_summary();
    }
}

fn glib_date(d: Date) -> Option<glib::DateTime> {
    glib::DateTime::from_local(
        i32::from(d.year()),
        i32::from(d.month()),
        i32::from(d.day()),
        0,
        0,
        0.0,
    )
    .ok()
}

/// The "Pick" summary line: `"Due today"`, `"Due tomorrow"` or
/// `"Due Wed 15 Apr"` relative to `today`, byte for byte as before #1696
/// (`pick_summary_matches_the_chrono_labels`).
fn pick_summary(d: Date, today: Date) -> String {
    format!("Due {}", short_date(d, today))
}

fn short_date(d: Date, today: Date) -> String {
    if d == today {
        "today".to_string()
    } else if today.tomorrow().ok() == Some(d) {
        "tomorrow".to_string()
    } else {
        format!("{} {} {}", weekday(d), d.day(), month(d.month()))
    }
}

fn weekday(d: Date) -> &'static str {
    match d.weekday() {
        Weekday::Monday => "Mon",
        Weekday::Tuesday => "Tue",
        Weekday::Wednesday => "Wed",
        Weekday::Thursday => "Thu",
        Weekday::Friday => "Fri",
        Weekday::Saturday => "Sat",
        Weekday::Sunday => "Sun",
    }
}

fn month(m: i8) -> &'static str {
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

/// [`due_value`] against real IANA zones from the host tzdb, and Havana's
/// 2026 rules as a POSIX string (#1554, #1694). Hermetic apart from the tzdb,
/// unlike the GTK modules below: the pure part needs no display, and an
/// explicit zone is what makes a DST day reachable on a UTC CI host. A tzdb
/// zone the host lacks skips the test, or fails it under
/// `TROLLSHELL_REQUIRE_TZDATA=1` (#1595).
#[cfg(test)]
mod due_value_tests {
    use super::super::calendar::tz_fixtures::{
        fixed_offset_tzif, havana, tzdb_zone_or_skip, utc, zoned,
    };
    use super::{DueMode, due_value, pick_summary, picked_due, seeded_mode, seeded_now};

    /// **A due seeds "Tomorrow" and saves unchanged, whichever zone's pass
    /// published it** (#1715 review, MED, the picker's half;
    /// `hytte_services::tasks`' `the_first_pass_after_a_zone_change_republishes_the_list`
    /// is the list's). `DUE:20261217T050000Z` is 00:00 on the 17th in New
    /// York. At 19:00 on the 16th there, the due a New York pass publishes
    /// seeds the edit popover with "Tomorrow", and saving that writes the
    /// same instant back. So does the due a Berlin pass read (06:00 on the
    /// 17th there, where it is already the 17th), which the list keeps until
    /// the next pass republishes it: the picker's "today" is New York's for
    /// every due (#1717 review, LOW). #1715 read it in the zone the due carries, so
    /// that due seeded "Today", and saving it unchanged wrote 05:00Z on the
    /// 16th: the due moved a day early, as the review's run under libfaketime
    /// showed. A date three days out seeds "Pick" with that date.
    #[test]
    fn a_due_republished_in_the_new_zone_seeds_tomorrow_and_saves_unchanged() {
        let (Some(berlin), Some(new_york)) = (
            tzdb_zone_or_skip("Europe/Berlin"),
            tzdb_zone_or_skip("America/New_York"),
        ) else {
            return;
        };
        let stored = utc(2026, 12, 17, 5);
        let now = utc(2026, 12, 17, 0);
        let now_in_new_york = now.to_zoned_datetime(new_york.clone());
        let save = |mode| due_value(mode, None, &now_in_new_york).map(|t| t.timestamp());

        let republished = stored.to_zoned_datetime(new_york.clone());
        let (mode, picked) = seeded_mode(Some(&republished), &now_in_new_york);
        assert_eq!((mode, picked), (DueMode::Tomorrow, None));
        assert_eq!(save(mode), Some(stored), "saved unchanged");

        let berlin_read = stored.to_zoned_datetime(berlin);
        assert_eq!(
            now.to_zoned_datetime(berlin_read.time_zone().clone())
                .date(),
            berlin_read.date(),
            "fixture: in Berlin, the due is today"
        );
        let (mode, picked) = seeded_mode(Some(&berlin_read), &now_in_new_york);
        assert_eq!(
            (mode, picked, save(mode)),
            (DueMode::Tomorrow, None, Some(stored)),
            "the list a Berlin pass left seeds New York's Tomorrow, and saves unchanged"
        );

        let later = utc(2026, 12, 20, 5).to_zoned_datetime(new_york);
        assert_eq!(
            seeded_mode(Some(&later), &now_in_new_york),
            (DueMode::Pick, Some(jiff::civil::date(2026, 12, 20)))
        );
        assert_eq!(seeded_mode(None, &now_in_new_york), (DueMode::None, None));
    }

    /// Berlin's and New York's current clocks as POSIX rules, so the #1716
    /// scenario below needs no tzdata.
    const CET: &str = "CET-1CEST,M3.5.0,M10.5.0/3";
    const EST: &str = "EST5EDT,M3.2.0,M11.1.0";

    /// **A date-only due seeds from the host's today, not the published
    /// zone's, and saves on its own date** (#1716, the picker's half;
    /// `hytte_services::tasks`' `a_date_only_due_reads_today_where_the_host_is_now`
    /// is the label's). A Berlin pass published the list, the host is now in
    /// New York at 19:00 on the 16th (01:00 on the 17th in Berlin), and no
    /// New York pass has run yet. Each `DUE;VALUE=DATE` due, held as its
    /// date's Berlin midnight, seeds from New York's today: the 16th
    /// "Today", the 17th "Tomorrow", the 18th "Pick" on the 18th. Saving that
    /// writes the due's own date's New York midnight, as `main` did. Against
    /// Berlin's today the 17th seeded "Today" and the 18th "Tomorrow", and
    /// saving moved both a day early. A timed due seeds from New York's today
    /// too (#1717 review): `DUE:20261217T050000Z` from the Berlin list seeds
    /// "Tomorrow" and saves unchanged
    /// (`a_due_republished_in_the_new_zone_seeds_tomorrow_and_saves_unchanged`).
    #[test]
    fn a_date_only_due_seeds_from_the_hosts_today_and_saves_on_its_date() {
        let berlin = jiff::tz::TimeZone::posix(CET).unwrap();
        let new_york = jiff::tz::TimeZone::posix(EST).unwrap();
        let now = utc(2026, 12, 17, 0).to_zoned_datetime(new_york.clone());
        assert_eq!(
            (now.date(), now.with_time_zone(berlin.clone()).date()),
            (
                jiff::civil::date(2026, 12, 16),
                jiff::civil::date(2026, 12, 17)
            ),
            "fixture: the 16th in New York, the 17th in Berlin"
        );
        for (day, seeds, saved) in [
            (16, (DueMode::Today, None), utc(2026, 12, 16, 5)),
            (17, (DueMode::Tomorrow, None), utc(2026, 12, 17, 5)),
            (
                18,
                (DueMode::Pick, Some(jiff::civil::date(2026, 12, 18))),
                utc(2026, 12, 18, 5),
            ),
        ] {
            let due = hytte::services::calendar::local_midnight(
                jiff::civil::date(2026, 12, day),
                &berlin,
            );
            let (mode, picked) = seeded_mode(Some(&due), &now);
            assert_eq!((mode, picked), seeds, "the {day}th, seeded");
            assert_eq!(
                due_value(mode, picked, &now).map(|t| t.timestamp()),
                Some(saved),
                "the {day}th, saved"
            );
        }
        let stored = utc(2026, 12, 17, 5);
        let timed = stored.to_zoned_datetime(berlin);
        let (mode, picked) = seeded_mode(Some(&timed), &now);
        assert_eq!(
            (
                mode,
                picked,
                due_value(mode, picked, &now).map(|t| t.timestamp())
            ),
            (DueMode::Tomorrow, None, Some(stored)),
            "a timed due in the Berlin list seeds New York's Tomorrow too, and saves unchanged"
        );
    }

    /// [`due_value`] in `now`'s zone, as the instant it names.
    fn due(
        mode: DueMode,
        selected: Option<jiff::civil::Date>,
        now: &jiff::ZonedDateTime,
    ) -> Option<jiff::Timestamp> {
        due_value(mode, selected, now).map(|t| t.timestamp())
    }

    #[test]
    fn a_due_date_whose_midnight_is_skipped_is_kept() {
        // Santiago skips 00:00 on Sunday 2026-09-06 (00:00 -04 -> 01:00 -03).
        // `None` would be "No date": the task would be saved without one.
        let Some(santiago) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        let now = zoned(&santiago, 2026, 9, 1, 9);
        let picked = due(DueMode::Pick, Some(jiff::civil::date(2026, 9, 6)), &now);
        assert_eq!(picked, Some(utc(2026, 9, 6, 4)));
        // "Tomorrow" from the day before reaches the same day.
        let eve = zoned(&santiago, 2026, 9, 5, 21);
        assert_eq!(due(DueMode::Tomorrow, None, &eve), Some(utc(2026, 9, 6, 4)));
    }

    #[test]
    fn a_due_date_whose_midnight_is_doubled_is_kept_at_the_earlier_one() {
        // Havana's 00:00 happens twice on 2026-11-01 (04:00Z CDT, 05:00Z CST).
        let now = zoned(&havana(), 2026, 11, 1, 9);
        assert_eq!(due(DueMode::Today, None, &now), Some(utc(2026, 11, 1, 4)));
    }

    #[test]
    fn an_ordinary_due_date_is_local_midnight_and_no_date_stays_none() {
        let Some(santiago) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        let now = zoned(&santiago, 2026, 6, 10, 9);
        assert_eq!(due(DueMode::Today, None, &now), Some(utc(2026, 6, 10, 4)));
        assert_eq!(
            due(DueMode::Pick, Some(jiff::civil::date(2026, 6, 20)), &now),
            Some(utc(2026, 6, 20, 4))
        );
        assert_eq!(
            due(DueMode::None, Some(jiff::civil::date(2026, 6, 20)), &now),
            None
        );
        assert_eq!(due(DueMode::Pick, None, &now), None);
    }

    /// **The "Pick" summary line is byte-identical (#1696)**: "Due today",
    /// "Due tomorrow" (across a year end too), and the weekday form, whose
    /// weekday and month tables run on jiff's numbering now. Then, against a
    /// "today" far from them, the firsts of 1900's months (every weekday and
    /// every month, so every row of both tables), 1900's 28 February (not a
    /// leap year), the days either side of the epoch, 2000's leap day and
    /// 2099's last day, and "Due tomorrow" across both kinds of century end:
    /// chrono's own `%a %-d %b`, printed by one last run of the differential
    /// that held every day from 1900 to 2100 to it until #1698.
    #[test]
    fn pick_summary_matches_the_chrono_labels() {
        use jiff::civil::date;
        let today = date(2026, 4, 1);
        assert_eq!(pick_summary(today, today), "Due today");
        assert_eq!(pick_summary(date(2026, 4, 2), today), "Due tomorrow");
        assert_eq!(pick_summary(date(2026, 4, 15), today), "Due Wed 15 Apr");
        assert_eq!(pick_summary(date(2026, 3, 31), today), "Due Tue 31 Mar");
        assert_eq!(
            pick_summary(date(2027, 1, 1), date(2026, 12, 31)),
            "Due tomorrow"
        );
        let far = date(2500, 1, 1);
        for (day, want) in [
            (date(1900, 1, 1), "Due Mon 1 Jan"),
            (date(1900, 2, 1), "Due Thu 1 Feb"),
            (date(1900, 3, 1), "Due Thu 1 Mar"),
            (date(1900, 4, 1), "Due Sun 1 Apr"),
            (date(1900, 5, 1), "Due Tue 1 May"),
            (date(1900, 6, 1), "Due Fri 1 Jun"),
            (date(1900, 7, 1), "Due Sun 1 Jul"),
            (date(1900, 8, 1), "Due Wed 1 Aug"),
            (date(1900, 9, 1), "Due Sat 1 Sep"),
            (date(1900, 10, 1), "Due Mon 1 Oct"),
            (date(1900, 11, 1), "Due Thu 1 Nov"),
            (date(1900, 12, 1), "Due Sat 1 Dec"),
            (date(1900, 2, 28), "Due Wed 28 Feb"),
            (date(1969, 12, 31), "Due Wed 31 Dec"),
            (date(1970, 1, 1), "Due Thu 1 Jan"),
            (date(2000, 2, 29), "Due Tue 29 Feb"),
            (date(2099, 12, 31), "Due Thu 31 Dec"),
        ] {
            assert_eq!(pick_summary(day, far), want, "{day}");
        }
        for (today, day, want) in [
            (date(1900, 2, 28), date(1900, 3, 1), "Due tomorrow"),
            (date(1969, 12, 31), date(1970, 1, 1), "Due tomorrow"),
            (date(2000, 2, 28), date(2000, 2, 29), "Due tomorrow"),
            (date(2000, 2, 29), date(2000, 3, 1), "Due tomorrow"),
            (date(2099, 12, 31), date(2100, 1, 1), "Due tomorrow"),
            (date(1900, 1, 1), date(1900, 1, 1), "Due today"),
        ] {
            assert_eq!(pick_summary(day, today), want, "{day} against {today}");
        }
    }

    const PICKER_CHILD: &str = "TROLLSHELL_1703_DUE_PICKER_CHILD";
    const PICKER_CHILD_OK: &str = "trollshell-1703-due-picker-child-reached-the-end";

    /// A due picked just after a host time-zone change starts its day in the
    /// new zone, not in the one jiff cached up to 5 minutes earlier
    /// ([`picked_due`], #1703 review). The child runs with `TZ` naming a
    /// scratch `TZif` file, as `/etc/localtime` names the host's: one pick in
    /// +01:00, then the file becomes a −05:00 zone, and the next pick must be
    /// −05:00's midnight. jiff still holds +01:00 at that point (the child
    /// checks it), so what is measured is the picker's own reread.
    #[test]
    fn a_due_picked_after_a_zone_change_starts_in_the_new_zone() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        std::fs::write(&zone, fixed_offset_tzif(3_600)).expect("write the zone");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "widgets::tasks::due_value_tests::due_picker_child",
            ])
            .env("TZ", &zone)
            .env(PICKER_CHILD, &zone)
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(PICKER_CHILD_OK),
            "--- stdout ---\n{stdout}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn due_picker_child() {
        let Some(zone) = std::env::var_os(PICKER_CHILD) else {
            return;
        };
        let zone = std::path::Path::new(&zone);
        let day = Some(jiff::civil::date(2026, 6, 15));
        let pick = || picked_due(DueMode::Pick, day).map(|due| due.timestamp().as_second());
        assert_eq!(
            pick(),
            Some(utc(2026, 6, 14, 23).as_second()),
            "a pick in +01:00"
        );
        let next = zone.with_extension("next");
        std::fs::write(&next, fixed_offset_tzif(-5 * 3_600)).expect("write the next zone");
        std::fs::rename(&next, zone).expect("switch the zone");
        assert_eq!(
            jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::now()),
            jiff::tz::Offset::from_seconds(3_600).unwrap(),
            "fixture: jiff still holds the zone the last pick read"
        );
        assert_eq!(
            pick(),
            Some(utc(2026, 6, 15, 5).as_second()),
            "the next pick, in -05:00"
        );
        println!("{PICKER_CHILD_OK}");
    }

    const SEED_CHILD: &str = "TROLLSHELL_1716_DUE_SEED_CHILD";
    const SEED_CHILD_OK: &str = "trollshell-1716-due-seed-child-reached-the-end";

    /// **A due seeds from the zone the host has now** (#1716,
    /// [`seeded_now`]): not from the zone the due was read in, and not from
    /// the one jiff cached. The child runs with `TZ` naming a scratch `TZif`
    /// file at +12:00, as `/etc/localtime` names the host's, and reads a
    /// date-only due there (the published list). Then the file becomes
    /// −12:00, and jiff still holds +12:00 (the child checks it). The two
    /// zones are a day apart at every instant, so a due on −12:00's tomorrow
    /// seeds "Tomorrow" only if the seeding rereads the zone and reads the
    /// due's today there; either other reading seeds "Today".
    /// [`seeded_mode`]'s own rule is
    /// `a_date_only_due_seeds_from_the_hosts_today_and_saves_on_its_date`.
    #[test]
    fn a_date_only_due_seeds_from_the_zone_the_host_has_now() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        std::fs::write(&zone, fixed_offset_tzif(12 * 3_600)).expect("write the zone");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "widgets::tasks::due_value_tests::due_seed_child",
            ])
            .env("TZ", &zone)
            .env(SEED_CHILD, &zone)
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(SEED_CHILD_OK),
            "--- stdout ---\n{stdout}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The child half of the test above; a no-op outside its child. A run
    /// that crosses midnight in −12:00 while it seeds starts over.
    #[test]
    fn due_seed_child() {
        let Some(zone) = std::env::var_os(SEED_CHILD) else {
            return;
        };
        let zone = std::path::Path::new(&zone);
        let offset = |hours: i32| jiff::tz::Offset::from_seconds(hours * 3_600).unwrap();
        let published = jiff::tz::TimeZone::system();
        assert_eq!(
            published.to_offset(jiff::Timestamp::now()),
            offset(12),
            "fixture: the zone the list was read in"
        );
        let next = zone.with_extension("next");
        std::fs::write(&next, fixed_offset_tzif(-12 * 3_600)).expect("write the next zone");
        std::fs::rename(&next, zone).expect("switch the zone");
        assert_eq!(
            jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::now()),
            offset(12),
            "fixture: jiff still holds the zone the list was read in"
        );
        let west = offset(-12).to_time_zone();
        let today = || {
            jiff::Timestamp::now()
                .to_zoned_datetime(west.clone())
                .date()
        };
        for _ in 0..3 {
            let on = today();
            let due = hytte::services::calendar::local_midnight(
                on.tomorrow().expect("in range"),
                &published,
            );
            let seeded = seeded_now(Some(&due));
            if today() != on {
                continue;
            }
            assert_eq!(
                seeded,
                (DueMode::Tomorrow, None),
                "-12:00's tomorrow, seeded in -12:00"
            );
            println!("{SEED_CHILD_OK}");
            return;
        }
        panic!("the clock crossed midnight in -12:00 on three runs");
    }
}

/// The rows' day tick ([`day_tick`], #1719) without GTK: the step the clock
/// bind runs on every tick, driven across a midnight at instants the test
/// picks. [`day_tick`] reads the zone the host has now, so the instants are
/// built in that zone, whatever `TZ` the run has; the child test pins that
/// read against a zone changed under a running process. The bind itself is
/// `day_tests`' GTK test.
#[cfg(test)]
mod day_tick_tests {
    use std::cell::Cell;

    use hytte::services::calendar::{fresh_system_zone, local_midnight};
    use hytte::services::tasks::{self, Task, TaskStatus};
    use jiff::civil::date;

    use super::super::calendar::tz_fixtures::{fixed_offset_tzif, zoned};
    use super::day_tick;

    fn task(due: jiff::ZonedDateTime, all_day: bool) -> Task {
        Task {
            uid: "u".to_owned(),
            summary: "s".to_owned(),
            description: None,
            due: Some(due),
            due_all_day: all_day,
            status: TaskStatus::NeedsAction,
            list_uid: "l".to_owned(),
            list_name: "L".to_owned(),
        }
    }

    /// **An unchanged list is redrawn on the next day** (#1719). Rows drawn
    /// at 23:58:30 on the 16th, from a list with date-only dues on the 16th
    /// and the 17th and a timed one at 09:00 on the 17th, read "Today",
    /// "Tomorrow" and "Tomorrow, 09:00". The list is never published again.
    /// Ticked across midnight, the rows are redrawn once, at the first tick
    /// of the 17th, and then read "Overdue · Yesterday", "Today" and "Today,
    /// 09:00". A tick in another minute of the same day redraws nothing, nor
    /// does one in a minute already seen, nor one before anything is drawn.
    #[test]
    fn an_unchanged_list_is_redrawn_on_the_next_day() {
        let zone = fresh_system_zone();
        let (sixteenth, seventeenth) = (date(2026, 12, 16), date(2026, 12, 17));
        let list = [
            task(local_midnight(sixteenth, &zone), true),
            task(local_midnight(seventeenth, &zone), true),
            task(zoned(&zone, 2026, 12, 17, 9), false),
        ];
        let labels = |now: &jiff::ZonedDateTime| {
            list.iter()
                .map(|t| tasks::format_due_at(t, now))
                .collect::<Vec<_>>()
        };
        let midnight = local_midnight(seventeenth, &zone).timestamp();
        let at = |seconds: i64| {
            midnight
                .checked_add(jiff::SignedDuration::from_secs(seconds))
                .expect("in range")
        };

        let last_minute = Cell::new(None);
        assert_eq!(
            day_tick(&last_minute, None, at(-150)),
            None,
            "nothing drawn yet, nothing to redraw"
        );

        let drawn_at = at(-90).to_zoned_datetime(zone.clone());
        let mut drawn_on = Some(drawn_at.date());
        let mut shown = labels(&drawn_at);
        assert_eq!(drawn_on, Some(sixteenth), "fixture: drawn on the 16th");
        assert_eq!(
            shown,
            ["Today", "Tomorrow", "Tomorrow, 09:00"],
            "fixture: the rows as a publish on the 16th drew them"
        );

        let mut redrawn = Vec::new();
        for seconds in [-60, -30, -1, 0, 1, 59, 60, 3_600] {
            if let Some(now) = day_tick(&last_minute, drawn_on, at(seconds)) {
                drawn_on = Some(now.date());
                shown = labels(&now);
                redrawn.push(seconds);
            }
        }
        assert_eq!(redrawn, [0], "one redraw, at the first tick of the 17th");
        assert_eq!(drawn_on, Some(seventeenth));
        assert_eq!(
            shown,
            ["Overdue \u{b7} Yesterday", "Today", "Today, 09:00"],
            "the same list, redrawn on the 17th"
        );
    }

    const DAY_CHILD: &str = "TROLLSHELL_1719_DAY_TICK_CHILD";
    const DAY_CHILD_OK: &str = "trollshell-1719-day-tick-child-reached-the-end";

    /// **The day tick reads the zone the host has now** ([`day_tick`],
    /// #1719), not the one jiff cached. The child runs with `TZ` naming a
    /// scratch `TZif` file at +12:00, as `/etc/localtime` names the host's,
    /// and the rows were drawn on +12:00's today. Then the file becomes
    /// −12:00, and jiff still holds +12:00 (the child checks it). The two
    /// zones are a day apart at every instant, so the next tick redraws the
    /// rows, at −12:00's today, only if it rereads the zone: in jiff's cached
    /// +12:00 the date has not moved.
    #[test]
    fn the_day_tick_reads_the_zone_the_host_has_now() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        std::fs::write(&zone, fixed_offset_tzif(12 * 3_600)).expect("write the zone");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "widgets::tasks::day_tick_tests::day_tick_child",
            ])
            .env("TZ", &zone)
            .env(DAY_CHILD, &zone)
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(DAY_CHILD_OK),
            "--- stdout ---\n{stdout}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The child half of the test above; a no-op outside its child. A run
    /// that crosses midnight in +12:00 while it ticks starts over.
    #[test]
    fn day_tick_child() {
        let Some(zone) = std::env::var_os(DAY_CHILD) else {
            return;
        };
        let zone = std::path::Path::new(&zone);
        let offset = |hours: i32| jiff::tz::Offset::from_seconds(hours * 3_600).unwrap();
        assert_eq!(
            jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::now()),
            offset(12),
            "fixture: the zone the rows were drawn in"
        );
        let next = zone.with_extension("next");
        std::fs::write(&next, fixed_offset_tzif(-12 * 3_600)).expect("write the next zone");
        std::fs::rename(&next, zone).expect("switch the zone");
        assert_eq!(
            jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::now()),
            offset(12),
            "fixture: jiff still holds the zone the rows were drawn in"
        );
        let east = offset(12).to_time_zone();
        let drawn_on = || {
            jiff::Timestamp::now()
                .to_zoned_datetime(east.clone())
                .date()
        };
        for _ in 0..3 {
            let on = drawn_on();
            let ticked = day_tick(&Cell::new(None), Some(on), jiff::Timestamp::now());
            if drawn_on() != on {
                continue;
            }
            assert_eq!(
                ticked.map(|now| (now.offset(), now.date())),
                Some((offset(-12), on.yesterday().expect("in range"))),
                "the tick's read, in -12:00, a day before the rows"
            );
            println!("{DAY_CHILD_OK}");
            return;
        }
        panic!("the clock crossed midnight in +12:00 on three runs");
    }
}

/// Regression coverage for [`DuePicker`]'s two synchronous re-entry edges
/// (#762, split out of #759, part of #674's `RefCell`-across-a-GTK-call
/// sweep). A `BorrowMutError` unwinding out of a GTK signal handler is a
/// **process abort**, not a test failure — that is the class #627/#630/#631/
/// #632/#638/#643/#644/#663/#673 fixed at roughly 50 sites, and here the fix
/// is invisible: it is *the semicolons*.
///
/// [`DuePicker`] hands itself to five of its own widget handlers (four
/// `connect_toggled`, one `connect_day_selected`), so `mode` and `selected`
/// are anything but closure-private. Since #1176 it hands them a
/// [`WeakDuePicker`] rather than a `#[derive(Clone)]` self-clone — that fixed
/// a refcount cycle, and changes nothing here: the two `Rc` cells are shared
/// across the weak handle exactly as they were, and a handler that re-enters
/// during a live edit upgrades successfully (its own widget is alive, or it
/// would not be emitting). Two of the calls
/// [`DuePicker::set_value`] makes re-enter those handlers **synchronously**:
///
/// 1. `self.calendar.select_day(&gdt)` re-enters the `connect_day_selected`
///    handler, which does `*p.selected.borrow_mut() = Some(date)`.
/// 2. `self.set_active_chip(mode)` → `ToggleButton::set_active(true)`
///    re-enters the chip's `connect_toggled` handler, which calls
///    [`DuePicker::set_mode`] → `*self.mode.borrow_mut() = mode`.
///
/// Both survive only because the counterpart write in `set_value` is a
/// **statement-scoped temporary** (`*self.selected.borrow_mut() = …;`) whose
/// `RefMut` is already dropped when the emitting call runs. Written the
/// obvious way — `let mut sel = self.selected.borrow_mut();` and then
/// `select_day` inside that binding's scope — both abort. Verified: see the
/// PR for #762.
///
/// ## Measured, not argued (gtk4 crate 0.11.2 / GTK 4.22.4, under `xvfb-run`)
///
/// Both edges were probed with throwaway harnesses before this module was
/// written, because reasoning about which GTK setters emit is unreliable:
///
/// | call | emissions |
/// |---|---|
/// | `Calendar::select_day` onto a different **day-of-month** | 1 |
/// | `Calendar::select_day` onto a different month, same day-of-month | **0** |
/// | `Calendar::select_day` onto a different year, same day-of-month | **0** |
/// | `Calendar::select_day` onto the already-selected date | **0** |
/// | `ToggleButton::set_active(true)` on an **inactive** grouped member | 1 on the arriving chip + 1 on the leaving sibling |
/// | `ToggleButton::set_active(true)` on the **already-active** member | **0**, on every member of the group |
///
/// Two consequences that the tests below encode, and that anyone editing them
/// must not "simplify" away:
///
/// * **`day-selected` tracks the day-of-month only.** `gtk_calendar_select_day`
///   sets year, month and day through three change-guarded setters and only
///   the day setter emits. So the test date must differ from today *in its
///   day-of-month*, or the test silently covers nothing. Today plus
///   5 days satisfies this unconditionally: it is neither today nor tomorrow
///   (so `set_value` reaches the `else` branch that calls `select_day` at all)
///   and it can never share today's day-of-month, since that would need a
///   five-day month. "A month out" or "same day next year" both emit zero.
/// * **The `set_active_chip` edge exists only on a real flip — and that is
///   what bounds it.** [`DuePicker::set_active_chip`]'s doc comment is
///   accurate: on a genuine flip the arriving chip's `toggled` handler does
///   re-run `set_mode`, which does re-store the mode it already holds. What
///   the measurement adds is why that redundancy stops at one hop. The
///   re-entrant `set_mode` calls `set_active_chip` again, and by then the chip
///   *is* active — so `set_active(true)` short-circuits and emits nothing.
///   The already-active zero in the table above is the recursion's
///   termination condition, not a refutation of the comment. Hence the
///   emission log asserted below is exactly `["none:off", "pick:on"]`: one
///   hop, not an unbounded chain.
///
/// Also measured directly rather than inferred: holding a `RefMut` across
/// either call and `try_borrow_mut`-ing the same cell from the handler reports
/// `RefCell already borrowed`. The hazard is reachable; the statement scoping
/// is load-bearing.
///
/// ## Deliberately **not** covered
///
/// [`DuePicker::set_mode`]'s own `select_day` (the "seed the calendar with
/// today if nothing selected yet" branch) is **dead as a test target**: it
/// seeds *today* onto a `gtk::Calendar` that is already sitting on today, i.e.
/// row 4 of the table above — zero emissions, no re-entry, nothing to falsify.
///
/// [`DuePicker::refresh_summary`]'s pre-#643 shape (`match *self.mode.borrow()`
/// holding the `Ref` across every arm) is likewise unfalsifiable: every arm
/// touches only `self.summary_label`, and nothing is connected to that label,
/// so reverting it emits nothing and panics nowhere.
///
/// Needs a real display server (a `gtk::Calendar` has to be constructible and
/// actually run its setters), so this sits in the `system-tests` bucket and
/// runs under `xvfb-run`, like the rest of this bug class.
#[cfg(all(test, feature = "system-tests"))]
mod tests {
    use super::{DueMode, DuePicker};
    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use jiff::ToSpan as _;
    use jiff::civil::Date;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    /// `set_value` reads only `dt.date()`, so the wall-clock time is
    /// irrelevant to the code under test — but local *midnight* does not exist
    /// on a spring-forward day in some zones, and `.unambiguous()` fails
    /// there. Noon exists everywhere.
    fn at_noon(date: Date) -> jiff::ZonedDateTime {
        jiff::tz::TimeZone::system()
            .to_ambiguous_zoned_datetime(date.at(12, 0, 0, 0))
            .unambiguous()
            .expect("local noon is unambiguous in every real time zone")
    }

    /// Today, as the picker reads it.
    fn today() -> Date {
        super::zoned_now().date()
    }

    /// A Pick-mode date whose **day-of-month** is guaranteed to differ from
    /// today's — see the module doc. `+5 days` is neither today nor tomorrow
    /// (so `set_value` takes the branch that calls `select_day`) and cannot
    /// land on today's day-of-month, since that would need a five-day month.
    fn pick_date() -> Date {
        today().checked_add(5.days()).expect("in range")
    }

    /// Count `day-selected` emissions on the picker's own calendar, and record
    /// whether `selected` was free at the moment the handler chain ran.
    fn watch_calendar(picker: &DuePicker) -> (Rc<Cell<u32>>, Rc<Cell<Option<bool>>>) {
        let emissions = Rc::new(Cell::new(0_u32));
        let free_inside = Rc::new(Cell::new(None));
        let n = Rc::clone(&emissions);
        let free = Rc::clone(&free_inside);
        let selected = Rc::clone(&picker.selected);
        picker.calendar.connect_day_selected(move |_| {
            n.set(n.get() + 1);
            free.set(Some(selected.try_borrow_mut().is_ok()));
        });
        (emissions, free_inside)
    }

    /// **`set_value` reads a due's date in the zone the due carries, against
    /// the host's today** (#1715 review, MED; #1717 review, LOW): a due at
    /// the start of the host's tomorrow, held in a zone 3 h 17 min east of
    /// the host's, opens the picker on "Tomorrow", with that chip pressed, on
    /// the real clock. In the host's zone that due is about 20:43 today, so a
    /// picker that reread the due there would open on "Today". The due is
    /// built from the host's date, the one the seeding compares against, so
    /// the answer does not depend on the time of day (it did while the
    /// seeding read "today" in the due's zone: from 20:43 on the host, that
    /// zone is a day ahead). A run that crosses midnight on the host while it
    /// seeds starts over. The rule itself is `due_value_tests`'
    /// `a_due_republished_in_the_new_zone_seeds_tomorrow_and_saves_unchanged`,
    /// on a fixed clock; this is its wiring to the picker.
    #[gtk::test]
    fn set_value_seeds_tomorrow_in_the_zone_the_due_carries() {
        adw::init().expect("libadwaita init");
        let host = jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::now());
        let east = jiff::tz::Offset::from_seconds(host.seconds() + 3 * 3600 + 17 * 60)
            .expect("an offset")
            .to_time_zone();
        for _ in 0..3 {
            let seeded_on = today();
            let due = hytte::services::calendar::local_midnight(
                seeded_on.tomorrow().expect("in range"),
                &east,
            );
            let picker = DuePicker::new();
            picker.set_value(Some(&due), false);
            if today() != seeded_on {
                continue;
            }
            assert_eq!(*picker.mode.borrow(), DueMode::Tomorrow);
            assert!(
                picker.chip_tomorrow.is_active(),
                "the Tomorrow chip is pressed"
            );
            return;
        }
        panic!("the clock crossed midnight on the host on three runs");
    }

    /// **`set_value` seeds every due from the host's today** (#1716; #1717
    /// review, LOW). A due on the host's tomorrow, read in a zone 24 h from
    /// the host's (so the two zones' dates differ at every instant), opens
    /// the picker on "Tomorrow", with that chip pressed, as a date-only due
    /// and as a timed one. Today read in the due's own zone, or the due
    /// reread in the host's, opens it on another chip either way. The rule
    /// itself is `due_value_tests`'
    /// `a_date_only_due_seeds_from_the_hosts_today_and_saves_on_its_date`,
    /// on a fixed clock; this is its wiring to the picker. A run that crosses
    /// midnight on the host while it seeds starts over.
    #[gtk::test]
    fn set_value_seeds_a_date_only_due_from_the_hosts_today() {
        adw::init().expect("libadwaita init");
        let host = jiff::tz::TimeZone::system()
            .to_offset(jiff::Timestamp::now())
            .seconds();
        let a_day = 24 * 3600;
        let away = jiff::tz::Offset::from_seconds(if host >= 0 {
            host - a_day
        } else {
            host + a_day
        })
        .expect("an offset")
        .to_time_zone();
        for _ in 0..3 {
            let seeded_on = today();
            let due = hytte::services::calendar::local_midnight(
                seeded_on.tomorrow().expect("in range"),
                &away,
            );
            let date_only = DuePicker::new();
            date_only.set_value(Some(&due), true);
            let timed = DuePicker::new();
            timed.set_value(Some(&due), false);
            if today() != seeded_on {
                continue;
            }
            for (picker, kind) in [(&date_only, "date-only"), (&timed, "timed")] {
                assert_eq!(*picker.mode.borrow(), DueMode::Tomorrow, "{kind}");
                assert!(
                    picker.chip_tomorrow.is_active(),
                    "{kind}: the Tomorrow chip is pressed"
                );
            }
            return;
        }
        panic!("the clock crossed midnight on the host on three runs");
    }

    /// Leg 1: `set_value` → `Calendar::select_day` → `day-selected` →
    /// `*p.selected.borrow_mut()`.
    ///
    /// The emission count is asserted rather than assumed: if a future GTK
    /// stops emitting here, this test would otherwise keep passing while
    /// covering nothing at all.
    #[gtk::test]
    fn set_value_does_not_hold_selected_across_select_day() {
        adw::init().expect("libadwaita init");
        let picker = DuePicker::new();
        let (emissions, free_inside) = watch_calendar(&picker);

        let date = pick_date();
        picker.set_value(Some(&at_noon(date)), false);

        assert_eq!(
            emissions.get(),
            1,
            "select_day must emit day-selected synchronously inside set_value — the count is read \
             with no main-loop pump. A zero here means this test covers nothing: check that the \
             date still differs from today in its day-of-month (see the module doc)."
        );
        assert_eq!(
            free_inside.get(),
            Some(true),
            "the `selected` cell must not be borrowed while the day-selected handler chain runs; \
             the handler's own `borrow_mut()` would abort the process, not fail this assertion"
        );
        assert_eq!(*picker.selected.borrow(), Some(date));
        assert_eq!(*picker.mode.borrow(), DueMode::Pick);
        assert!(picker.chip_pick.is_active());

        emissions.set(0);
        picker.set_value(Some(&at_noon(date)), false);
        assert_eq!(
            emissions.get(),
            0,
            "re-seeding the same date must be silent — without this control the assertion above \
             could be satisfied by a calendar that emits on every select_day call"
        );
    }

    /// Leg 2: `set_value` → `set_active_chip` → `ToggleButton::set_active` →
    /// `toggled` → `set_mode` → `*self.mode.borrow_mut()`.
    ///
    /// Also pins the measured shape of the edge: the leaving sibling emits
    /// first, the arriving chip second, and a redundant `set_active(true)` on
    /// the already-active member emits nothing at all.
    #[gtk::test]
    fn set_value_does_not_hold_mode_across_set_active_chip() {
        adw::init().expect("libadwaita init");
        let picker = DuePicker::new();
        assert!(
            picker.chip_none.is_active(),
            "a fresh picker starts on \"No date\"; the flip this test needs depends on it"
        );

        let order: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let mode_free_inside = Rc::new(Cell::new(None));

        let log = Rc::clone(&order);
        picker.chip_none.connect_toggled(move |b| {
            log.borrow_mut()
                .push(if b.is_active() { "none:on" } else { "none:off" });
        });
        let log = Rc::clone(&order);
        let free = Rc::clone(&mode_free_inside);
        let mode = Rc::clone(&picker.mode);
        picker.chip_pick.connect_toggled(move |b| {
            log.borrow_mut()
                .push(if b.is_active() { "pick:on" } else { "pick:off" });
            if b.is_active() {
                free.set(Some(mode.try_borrow_mut().is_ok()));
            }
        });

        picker.set_value(Some(&at_noon(pick_date())), false);

        assert_eq!(
            *order.borrow(),
            ["none:off", "pick:on"],
            "set_active_chip must move the group synchronously inside set_value, leaving chip \
             first then arriving chip. An empty log means this test covers nothing."
        );
        assert_eq!(
            mode_free_inside.get(),
            Some(true),
            "the `mode` cell must not be borrowed while the toggled handler chain runs; the \
             chip's own handler re-runs set_mode, whose `borrow_mut()` would abort the process"
        );
        assert_eq!(*picker.mode.borrow(), DueMode::Pick);

        drop(order.take());
        mode_free_inside.set(None);
        picker.set_active_chip(DueMode::Pick);
        let redundant = order.take();
        assert!(
            redundant.is_empty(),
            "measured: set_active(true) on the already-active member of a group emits nothing on \
             any member. This zero is what bounds the re-entry above to a single hop — the \
             re-entrant set_mode calls set_active_chip on a chip that is already active. If this \
             ever fires, that bound is gone and the redundant set_mode chain no longer \
             terminates here: {redundant:?}"
        );
        assert_eq!(
            mode_free_inside.get(),
            None,
            "no toggled emission means the handler never ran, so the witness stays unset"
        );
    }

    /// The live control for [`WeakDuePicker`] (#1176): the chips must still
    /// drive the picker they hang off.
    ///
    /// `DuePicker::new` hands each chip's `connect_toggled` a weak view of the
    /// picker, because a strong self-clone closes `container → chips →
    /// chip_today → handler → picker → container`. The upgrade is all-or-nothing
    /// across nine widget handles, so a single stale one turns the whole
    /// picker into a visible, clickable, completely **inert** control — and
    /// `a_due_picker_dies_with_its_last_reference` would stay green through
    /// it, since an inert picker frees just as cleanly as a working one.
    ///
    /// Falsified by making `WeakDuePicker::upgrade` return `None`: the chip
    /// then toggles visibly and the mode never moves.
    #[gtk::test]
    fn a_chip_still_drives_the_picker_through_the_weak_view() {
        adw::init().expect("libadwaita init");
        let picker = DuePicker::new();
        assert_eq!(
            picker.value(),
            None,
            "a fresh picker starts on \"No date\"; the move this test measures depends on it"
        );

        picker.chip_today.set_active(true);

        assert_eq!(
            *picker.mode.borrow(),
            DueMode::Today,
            "the chip's `connect_toggled` must still reach `set_mode` through the weak view — an \
             upgrade that resolved to `None` would leave the chip looking pressed while the \
             picker's mode never moved (#1176)"
        );
        let due = picker
            .value()
            .expect("Today mode yields a due date without touching `selected`");
        assert_eq!(due.date(), today(), "the \"Today\" chip must mean today");
        assert!(
            picker.summary_label.is_visible(),
            "`set_mode` also reveals the summary label, so this is a second, independent witness \
             that the whole handler body ran rather than only the mode cell being written"
        );
    }

    /// The tripwire under both tests' choice of date: `day-selected` follows
    /// the **day-of-month**, not the date. A month-only or year-only move is
    /// silent, which is exactly how this coverage would rot into a false pass.
    ///
    /// If a future GTK emits on any field change these zeros flip and this
    /// test fails — that is a behaviour change to record, not a defect: the
    /// `+5 days` date the other tests use stays correct under either rule.
    #[gtk::test]
    fn day_selected_tracks_the_day_of_month_only() {
        adw::init().expect("libadwaita init");
        let picker = DuePicker::new();
        let (emissions, _) = watch_calendar(&picker);

        // A fresh gtk::Calendar sits on *today*, so the first move has to
        // differ from today's day-of-month to emit at all. Anchor on a day
        // that exists in every month and is never today's.
        let anchor = if today().day() == 15 { 14 } else { 15 };
        let on = |y, m, d| Date::new(y, m, d).expect("hand-written calendar date is valid");
        let take = || {
            let n = emissions.get();
            emissions.set(0);
            n
        };

        picker.set_value(Some(&at_noon(on(2020, 3, anchor))), false);
        assert_eq!(take(), 1, "a first move to a new day-of-month emits");
        picker.set_value(Some(&at_noon(on(2020, 4, anchor))), false);
        assert_eq!(take(), 0, "month-only change is silent (measured)");
        picker.set_value(Some(&at_noon(on(2021, 4, anchor))), false);
        assert_eq!(take(), 0, "year-only change is silent (measured)");
        picker.set_value(Some(&at_noon(on(2021, 4, anchor + 1))), false);
        assert_eq!(take(), 1, "day-of-month change emits");
    }
}

// ── Reentrancy regression tests ───────────────────────────────────────────────

/// The `RefCell`-across-a-GTK-call abort class (#674) for this file.
///
/// ## Why there is no production change alongside these tests
///
/// `rebuild_list` is already a private free function taking its three cells,
/// the task slice, a `&Monitor` and (since #1719) the clock it draws at as
/// explicit parameters — no seam needed to
/// reach it from a colocated test, by module privacy alone. Nothing was
/// extracted, reordered, or reshaped to make this module compile; see
/// `rebuild_list`'s own doc comment above for why all three cells are
/// `take()`n rather than `borrow_mut()`-ed (#643).
///
/// Unlike `workspaces.rs`'s `update_workspaces` or `window_list.rs`'s
/// `update_windows`, `rebuild_list` never diffs by identity — every call
/// unconditionally tears down whatever the last call left in all three cells
/// and rebuilds fresh from `ts`. That means a test doesn't need to change the
/// task set between calls to force a removal; calling twice with the *same*
/// tasks still exercises the full take/remove/rebuild path each time.
///
/// ## Why this needs `App::run`
///
/// `rebuild_list` threads its `&Monitor` down into `build_task_row` (for the
/// edit popover's dismiss-catcher target). `Monitor`'s only constructor is
/// `pub(crate)` to `hytte-ui`, so the sole way to obtain one from this crate
/// is `App::monitors` — which exists only inside a running `App::run` body.
/// `test_monitor` does that once, lazily, and caches the result. None of the
/// tests below ever activate a row (so the monitor is never read past the
/// type-check), but the signature still demands a real one.
///
/// ## Why the probe is `destroy`, not `unmap`
///
/// PR #817's first attempt at this bug class (`overlays/notifications.rs`)
/// found that a removed widget's `destroy` can be silently deferred when the
/// widget is still referenced by something outside the cell under test — its
/// toast cards held a focusable dismiss button, and with the toast window
/// actually mapped, that kept the card alive past `vbox.remove()`, so
/// `destroy` never fired *inside* the call and the probe had to switch to
/// `unmap` instead.
///
/// That trap doesn't apply here: `group` in these tests is a bare
/// `adw::PreferencesGroup`, never added to any shown window (production only
/// ever calls `rebuild_list` on a group some other function has already
/// mounted; these tests don't need it mounted at all). With no `GtkRoot`
/// there is no focus-widget chain to retain a removed row, placeholder, or
/// overflow row past `group.remove()` — `destroy` fires off pure refcounting,
/// the same signal `workspaces.rs`'s #814 and `window_list.rs`'s regression
/// tests rest on. Each test below asserts this rather than assuming it: the
/// anti-vacuity check on `fired_inside` is what would catch it if it were
/// ever untrue.
///
/// Needs a real display server (a `Monitor` has to come from a live GDK
/// backend), hence the `system-tests` gate, like the `DuePicker` tests above.
#[cfg(all(test, feature = "system-tests"))]
mod reentrancy_tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::prelude::*;
    use hytte::services::tasks::{Task, TaskStatus};

    use super::{MAX_VISIBLE_TASKS, rebuild_list, zoned_now};

    thread_local! {
        /// The output every `Monitor` in this module is built from, captured
        /// once by [`test_monitor`]. `Monitor` is `!Send` and this binary's
        /// `#[gtk::test]`s all share one thread, so a `thread_local!` needs no
        /// synchronisation.
        static TEST_MONITOR: RefCell<Option<Monitor>> = const { RefCell::new(None) };
    }

    /// A real `Monitor`, captured from a one-shot `App::run`.
    ///
    /// Cached, because `App::run` has process-global side effects (`adw::init`,
    /// the dark colour scheme, the default stylesheet, a leaked application
    /// hold) and this is a unit-test binary shared with several hundred other
    /// tests — running it per test would repeat all of that per test.
    /// `#[gtk::test]` runs every test in this binary on one thread, so the
    /// cache needs no locking and cannot be raced regardless of test order.
    pub(super) fn test_monitor() -> Monitor {
        if let Some(monitor) = TEST_MONITOR.with(|cell| cell.borrow().clone()) {
            return monitor;
        }
        App::new(&crate::test_support::app_id(
            "mov.vibec0re.trollshell.test.tasks-reentrancy",
        ))
        .run(|app| {
            let first = app.monitors().first().cloned();
            TEST_MONITOR.with(|cell| *cell.borrow_mut() = first);
            app.quit();
        })
        .expect("App::run");
        TEST_MONITOR
            .with(|cell| cell.borrow().clone())
            .expect("the display server must report at least one output; `xvfb-run` provides one")
    }

    /// The clock a render here is drawn at. These tasks have no due, so no
    /// label reads it; `rebuild_list` takes one per render (#1719).
    fn now() -> jiff::ZonedDateTime {
        zoned_now()
    }

    /// A task identified by `uid`/`summary` alone. `rebuild_list` never diffs
    /// by identity, so no other field matters to these tests — `format_due_at`
    /// on a `None` due renders an empty chip, and `list_name` only feeds a
    /// label nothing here inspects.
    fn task(uid: &str, summary: &str) -> Task {
        Task {
            uid: uid.to_owned(),
            summary: summary.to_owned(),
            description: None,
            due: None,
            due_all_day: false,
            status: TaskStatus::NeedsAction,
            list_uid: "list-1".to_owned(),
            list_name: "Personal".to_owned(),
        }
    }

    /// `task("t{n}", "{n}")` for `n` in `1..=count` — the shape the overflow
    /// test needs to push past `MAX_VISIBLE_TASKS`.
    fn tasks(count: usize) -> Vec<Task> {
        (1..=count)
            .map(|n| task(&format!("t{n}"), &n.to_string()))
            .collect()
    }

    type RowsTrack = Rc<RefCell<Vec<adw::PreferencesRow>>>;
    type OptRow = Rc<RefCell<Option<adw::ActionRow>>>;

    /// The three cells `rebuild_list` takes, exactly as `build_block` builds
    /// them, plus a fresh group and a real `Monitor`.
    fn fresh() -> (adw::PreferencesGroup, RowsTrack, OptRow, OptRow, Monitor) {
        (
            adw::PreferencesGroup::new(),
            Rc::new(RefCell::new(Vec::new())),
            Rc::new(RefCell::new(None)),
            Rc::new(RefCell::new(None)),
            test_monitor(),
        )
    }

    /// Cell 1, the row list: `group.remove(&row)` drops the group's
    /// reference, and the loop-owned `row` binding drops its own at the end
    /// of that iteration — the last strong ref, so `GtkWidget::destroy` fires
    /// **synchronously** from dispose (see the module doc for why no focus
    /// chain defers it here).
    ///
    /// The handler re-enters `rebuild_list` on the same three cells. Against
    /// the pre-#643 `let mut rows = rows_track.borrow_mut();` (closing
    /// write-back dropped) the inner call hits a live `RefMut` and aborts the
    /// binary with `BorrowMutError` rather than failing one test — #663's
    /// SIGABRT, the failure mode #674 exists for. With `take()` the cell is
    /// free for the whole call, so the inner call simply finds an empty `Vec`.
    #[gtk::test]
    fn rebuild_list_tolerates_a_reentrant_rebuild_from_a_removed_rows_destroy() {
        let (group, rows_track, placeholder_track, overflow_track, monitor) = fresh();
        let seed = tasks(2);

        rebuild_list(
            &group,
            &rows_track,
            &placeholder_track,
            &overflow_track,
            &seed,
            &monitor,
            &now(),
        );
        assert_eq!(
            rows_track.borrow().len(),
            2,
            "both tasks must be rendered after the seeding call"
        );

        // True only while the outer `rebuild_list` is on the stack, so the
        // handler can record whether it ran inside the call or was deferred.
        let in_outer = Rc::new(Cell::new(false));
        let fired_inside = Rc::new(Cell::new(None::<bool>));

        // Arm the second row's destroy to re-enter rebuild_list.
        let row2 = rows_track.borrow()[1].clone();
        {
            let group = group.clone();
            let rows_track = Rc::clone(&rows_track);
            let placeholder_track = Rc::clone(&placeholder_track);
            let overflow_track = Rc::clone(&overflow_track);
            let monitor = monitor.clone();
            let seed = seed.clone();
            let in_outer = Rc::clone(&in_outer);
            let fired_inside = Rc::clone(&fired_inside);
            let armed = Cell::new(true);
            row2.connect_destroy(move |_| {
                if !armed.replace(false) {
                    return;
                }
                fired_inside.set(Some(in_outer.get()));
                rebuild_list(
                    &group,
                    &rows_track,
                    &placeholder_track,
                    &overflow_track,
                    &seed,
                    &monitor,
                    &now(),
                );
            });
        }
        // Drop our clone before the removing pass: while it lives the row has
        // a second strong ref, `group.remove()` won't dispose it, and
        // `destroy` never fires — the test would pass vacuously.
        drop(row2);

        in_outer.set(true);
        rebuild_list(
            &group,
            &rows_track,
            &placeholder_track,
            &overflow_track,
            &seed,
            &monitor,
            &now(),
        );
        in_outer.set(false);

        assert_eq!(
            fired_inside.get(),
            Some(true),
            "the removed row's `destroy` must fire synchronously inside `rebuild_list`; if GTK \
             ever defers it, or the row outlives the removal loop, this test proves nothing about \
             the borrow discipline"
        );
        assert_eq!(
            rows_track.borrow().len(),
            2,
            "the outer call's write-back must still land: re-entry may not leave the cell holding \
             the inner call's rows or an empty Vec"
        );
    }

    /// Cell 2, the placeholder: an empty `ts` renders "No tasks", torn down
    /// and rebuilt on every call that stays empty — there is no reuse arm
    /// here either. Falsifiable independently of the row-list test above:
    /// reverting only `placeholder_track`'s `take()` to a held `borrow_mut()`
    /// makes the abort name `placeholder_track` and no other cell.
    #[gtk::test]
    fn rebuild_list_tolerates_a_reentrant_rebuild_from_a_removed_placeholder_destroy() {
        let (group, rows_track, placeholder_track, overflow_track, monitor) = fresh();

        rebuild_list(
            &group,
            &rows_track,
            &placeholder_track,
            &overflow_track,
            &[],
            &monitor,
            &now(),
        );
        assert!(
            placeholder_track.borrow().is_some(),
            "an empty task list must render the placeholder after the seeding call"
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
            let overflow_track = Rc::clone(&overflow_track);
            let monitor = monitor.clone();
            let in_outer = Rc::clone(&in_outer);
            let fired_inside = Rc::clone(&fired_inside);
            let armed = Cell::new(true);
            placeholder.connect_destroy(move |_| {
                if !armed.replace(false) {
                    return;
                }
                fired_inside.set(Some(in_outer.get()));
                rebuild_list(
                    &group,
                    &rows_track,
                    &placeholder_track,
                    &overflow_track,
                    &[],
                    &monitor,
                    &now(),
                );
            });
        }
        // Drop our clone before the removing pass, same reasoning as the row
        // test: a second strong ref would keep it alive past `group.remove()`.
        drop(placeholder);

        in_outer.set(true);
        rebuild_list(
            &group,
            &rows_track,
            &placeholder_track,
            &overflow_track,
            &[],
            &monitor,
            &now(),
        );
        in_outer.set(false);

        assert_eq!(
            fired_inside.get(),
            Some(true),
            "the retired placeholder's `destroy` must fire synchronously inside `rebuild_list`; \
             if it does not, this test proves nothing about the borrow discipline"
        );
        assert!(
            placeholder_track.borrow().is_some(),
            "the outer call's write-back must still land: re-entry may not leave the cell empty \
             or holding the inner call's placeholder"
        );
    }

    /// Cell 3, the overflow row: one more task than `MAX_VISIBLE_TASKS`
    /// collapses the tail into a "+N more" row, torn down and rebuilt on
    /// every call whose tail still overflows. Falsifiable independently of
    /// the two tests above: reverting only `overflow_track`'s `take()` names
    /// that cell and no other.
    #[gtk::test]
    fn rebuild_list_tolerates_a_reentrant_rebuild_from_a_removed_overflow_destroy() {
        let (group, rows_track, placeholder_track, overflow_track, monitor) = fresh();
        let over = tasks(MAX_VISIBLE_TASKS + 1);

        rebuild_list(
            &group,
            &rows_track,
            &placeholder_track,
            &overflow_track,
            &over,
            &monitor,
            &now(),
        );
        assert!(
            overflow_track.borrow().is_some(),
            "one task past the cap must collapse into an overflow row after the seeding call"
        );

        let in_outer = Rc::new(Cell::new(false));
        let fired_inside = Rc::new(Cell::new(None::<bool>));

        let overflow = overflow_track
            .borrow()
            .clone()
            .expect("just asserted Some above");
        {
            let group = group.clone();
            let rows_track = Rc::clone(&rows_track);
            let placeholder_track = Rc::clone(&placeholder_track);
            let overflow_track = Rc::clone(&overflow_track);
            let monitor = monitor.clone();
            let over = over.clone();
            let in_outer = Rc::clone(&in_outer);
            let fired_inside = Rc::clone(&fired_inside);
            let armed = Cell::new(true);
            overflow.connect_destroy(move |_| {
                if !armed.replace(false) {
                    return;
                }
                fired_inside.set(Some(in_outer.get()));
                rebuild_list(
                    &group,
                    &rows_track,
                    &placeholder_track,
                    &overflow_track,
                    &over,
                    &monitor,
                    &now(),
                );
            });
        }
        drop(overflow);

        in_outer.set(true);
        rebuild_list(
            &group,
            &rows_track,
            &placeholder_track,
            &overflow_track,
            &over,
            &monitor,
            &now(),
        );
        in_outer.set(false);

        assert_eq!(
            fired_inside.get(),
            Some(true),
            "the retired overflow row's `destroy` must fire synchronously inside `rebuild_list`; \
             if it does not, this test proves nothing about the borrow discipline"
        );
        assert!(
            overflow_track.borrow().is_some(),
            "the outer call's write-back must still land: re-entry may not leave the cell empty \
             or holding the inner call's overflow row"
        );
        assert_eq!(
            rows_track.borrow().len(),
            MAX_VISIBLE_TASKS,
            "the outer call's row write-back must also land, not just the overflow row's"
        );
    }
}

/// Widget-lifetime coverage for #1176: nothing this module builds may be kept
/// alive by a handler hanging off one of its own descendants.
///
/// Two shapes live here, both of which `nix/lint-bind-pins.py` was blind to
/// before #1176 because neither is a `bind*` call:
///
/// 1. **The create popover's anchor.** `do_create` captured `anchor.clone()`
///    — the `gtk::MenuButton` the popover is *set on* — so
///    `add_btn → popover → column → create → do_create → add_btn` closed a
///    cycle, one per sidebar block, i.e. one per monitor hot-plug.
/// 2. **[`DuePicker`]'s self-clones.** It is `#[derive(Clone)]` and hands a
///    clone of itself to five of its own widgets' handlers, each of which
///    then owns the container those widgets hang from. Every task row tap
///    builds one.
///
/// 3. **The create/edit row's entry.** `do_create` and `do_save` captured
///    `entry.clone()` and were installed on the entry's *own*
///    `connect_activate`, so the entry sat in its own handler list — and
///    since both closures also hold a strong [`DuePicker`], an immortal
///    entry made the whole picker immortal with it. Both now take the entry
///    as the closure's own argument; the Add/Save *button*'s handler is a
///    different widget's, so its clone is the sibling carve-out.
///
/// ## The popover itself
///
/// `build_create_popover` calls `hytte::ui::attach_dismiss_catcher`, which
/// used to capture a strong `popover.clone()` in the popover's *own*
/// `connect_show` handler (`crates/hytte-ui/src/popup.rs`) — the same defect
/// one crate down. **#1199 fixed it**, so an assertion about this popover
/// being freed can now pass, and
/// `the_create_row_does_not_pin_its_entry_or_due_picker` below makes it: it
/// is the precondition for that test's other two, since an immortal popover
/// would keep the whole column alive no matter what this file does. The
/// anchor stays asserted separately because it isolates this module's half:
/// with `anchor.clone()` restored the anchor never dies; with `downgrade()`
/// it dies the moment the test drops it. `open_edit_popover`'s popdown
/// handles get their end-to-end coverage from the sibling popovers —
/// `panels/bluetooth.rs`'s device menu and `panels/clipboard.rs`'s row menu,
/// both live-path tested — plus the `bind-pins` scan, which reports the shape
/// at every site it can resolve an ancestor for.
///
/// Needs a real display server, hence the `system-tests` gate.
#[cfg(all(test, feature = "system-tests"))]
mod lifetime_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::services::tasks::TaskList;

    use super::reentrancy_tests::test_monitor;
    use super::{DuePicker, build_create_popover};

    /// Run the GTK main loop until it has nothing left to dispatch.
    fn pump() {
        while gtk::glib::MainContext::default().iteration(false) {}
    }

    /// Falsified by restoring `let anchor_for_create = anchor.clone();` and
    /// the bare `anchor_for_create.grab_focus()` body.
    #[gtk::test]
    fn the_create_popover_does_not_pin_its_anchor() {
        adw::init().expect("libadwaita init");
        let monitor = test_monitor();
        let lists: Rc<RefCell<Vec<TaskList>>> = Rc::new(RefCell::new(Vec::new()));

        let anchor = gtk::MenuButton::new();
        let popover = build_create_popover(&anchor, &lists, &monitor);
        anchor.set_popover(Some(&popover));
        let weak_anchor = anchor.downgrade();

        drop(popover);
        drop(anchor);
        pump();

        assert!(
            weak_anchor.upgrade().is_none(),
            "the add-task popover must not pin the menu button it hangs from: the anchor owns \
             the popover, so a strong `anchor.clone()` inside `do_create` — a closure the \
             popover's own Add button holds — is a cycle GTK never breaks, and the sidebar \
             leaks one per monitor hot-plug (#1176)"
        );
    }

    /// Falsified by restoring any of the five `let p = picker.clone();`
    /// captures in `DuePicker::new` (the four chips and the calendar): the
    /// picker's container then outlives every reference to it.
    #[gtk::test]
    fn a_due_picker_dies_with_its_last_reference() {
        adw::init().expect("libadwaita init");
        let picker = DuePicker::new();
        let weak_container = picker.widget().downgrade();
        let weak_chip = picker.chip_none.downgrade();
        let weak_calendar = picker.calendar.downgrade();

        drop(picker);
        pump();

        assert!(
            weak_container.upgrade().is_none(),
            "the due picker's container must die with the picker: `DuePicker` is `Clone` and \
             hands itself to its own chips' `connect_toggled` handlers, so a strong clone there \
             means `container → chips → chip_none → handler → picker → container` — a cycle GTK \
             never breaks, built fresh on every task row tap (#1176)"
        );
        assert!(
            weak_chip.upgrade().is_none(),
            "the chips must go with the container, not merely be unparented from it"
        );
        assert!(
            weak_calendar.upgrade().is_none(),
            "the `gtk::Calendar` must go too — `connect_day_selected` captured the picker that \
             holds it"
        );
    }

    /// The first descendant of `root` (depth-first, `root` itself included)
    /// that is a `W`.
    ///
    /// The real-row probe below needs handles to two widgets
    /// `build_create_popover` keeps private — the entry and the due picker's
    /// `gtk::Calendar` — and walking the tree is how a test reaches them
    /// without adding a test-only accessor to the production builder. Both
    /// call sites `.expect(..)`, so a walk that finds nothing fails the test
    /// instead of leaving it to pass vacuously on an absent widget.
    fn find_descendant<W: IsA<gtk::Widget>>(root: &gtk::Widget) -> Option<W> {
        if let Some(w) = root.downcast_ref::<W>() {
            return Some(w.clone());
        }
        let mut child = root.first_child();
        while let Some(c) = child {
            if let Some(found) = find_descendant::<W>(&c) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }

    /// The **real create row** — entry, due picker and popover built together
    /// by the production builder — which is the shape item 3 of #1176 names
    /// and the one `a_due_picker_dies_with_its_last_reference` above cannot
    /// see: that test drops a bare `DuePicker::new()`, which has no entry
    /// beside it to pin it.
    ///
    /// Falsified by restoring the pair
    ///
    /// ```ignore
    /// let entry_for_create = entry.clone();   // captured by `do_create`
    /// let do_create_for_entry = do_create;
    /// entry.connect_activate(move |_| do_create_for_entry());
    /// ```
    ///
    /// `entry`'s own handler list then owns a closure that owns `entry`, so
    /// the entry outlives its column — and because the same closure holds a
    /// strong [`DuePicker`], so does the whole picker (container, four chips,
    /// revealer, `gtk::Calendar`, summary label), once per Add-button press
    /// and once per task row tap. Measured on the unfixed tree with #1199
    /// present, so the dismiss catcher is not the cause:
    /// `popover alive=false  entry alive=true  due-picker calendar alive=true`.
    #[gtk::test]
    fn the_create_row_does_not_pin_its_entry_or_due_picker() {
        adw::init().expect("libadwaita init");
        let monitor = test_monitor();
        let lists: Rc<RefCell<Vec<TaskList>>> = Rc::new(RefCell::new(Vec::new()));

        let anchor = gtk::MenuButton::new();
        let popover = build_create_popover(&anchor, &lists, &monitor);
        anchor.set_popover(Some(&popover));

        let entry: gtk::Entry = find_descendant(popover.upcast_ref())
            .expect("the create popover builds a gtk::Entry — without it this probe is vacuous");
        let calendar: gtk::Calendar = find_descendant(popover.upcast_ref()).expect(
            "the create popover's DuePicker builds a gtk::Calendar — without it this probe is \
             vacuous",
        );

        let weak_popover = popover.downgrade();
        let weak_entry = entry.downgrade();
        let weak_calendar = calendar.downgrade();

        drop(entry);
        drop(calendar);
        drop(popover);
        drop(anchor);
        pump();

        assert!(
            weak_popover.upgrade().is_none(),
            "the create popover must be freed once its anchor and the builder's handle are gone \
             — this is the assertion #1199 made possible (the dismiss catcher used to hold it \
             strongly in its own `connect_show`); if it fails, the two below cannot mean \
             anything, because an immortal popover keeps the whole column alive"
        );
        assert!(
            weak_entry.upgrade().is_none(),
            "the entry must not pin itself: `do_create` takes the entry as its own argument, so \
             the only strong clone lives in the *sibling* Add button's handler (the carve-out). \
             A strong clone inside `do_create` puts the entry in its own handler list and it \
             never dies (#1176 item 3)"
        );
        assert!(
            weak_calendar.upgrade().is_none(),
            "the due picker's `gtk::Calendar` must go with the row: an entry pinned by its own \
             handler also pins everything that handler holds, and `do_create` holds a strong \
             `DuePicker`. This is the assertion \
             `a_due_picker_dies_with_its_last_reference` cannot make — it has no entry beside \
             the picker to pin it"
        );
    }

    /// The create popover's action row, by label.
    fn action_button(popover: &gtk::Popover, label: &str) -> gtk::Button {
        let mut child = popover
            .child()
            .expect("the create popover holds its column")
            .last_child();
        while let Some(c) = child {
            if let Ok(btn) = c.clone().downcast::<gtk::Button>()
                && btn.label().is_some_and(|l| l == label)
            {
                return btn;
            }
            if let Some(found) = c.first_child() {
                let mut inner = Some(found);
                while let Some(i) = inner {
                    if let Ok(btn) = i.clone().downcast::<gtk::Button>()
                        && btn.label().is_some_and(|l| l == label)
                    {
                        return btn;
                    }
                    inner = i.next_sibling();
                }
            }
            child = c.prev_sibling();
        }
        panic!("the create popover has no {label:?} button");
    }

    /// The **live** half of the create popover's weak handles, and the reason
    /// each is an `upgrade()` rather than a no-op: a handle that silently
    /// resolved to `None` would satisfy every leak assertion above exactly as
    /// well as a correct one does, while the popover stopped closing and the
    /// Add button stopped adding. Both weak sites are exercised here:
    ///
    ///  * `popover_for_cancel` / `popover_for_create` — the popdown;
    ///  * `entry_for_button` — the Add button's **weak** handle on the entry,
    ///    which is weak because `entry.connect_changed` holds a strong
    ///    `create` and a strong clone here would close `entry → create →
    ///    entry` (see the comment at that site).
    ///
    /// Falsified by replacing either `upgrade()` arm with a no-op.
    #[gtk::test]
    fn the_create_popover_buttons_still_act_through_their_weak_handles() {
        adw::init().expect("libadwaita init");
        let monitor = test_monitor();
        let lists: Rc<RefCell<Vec<TaskList>>> = Rc::new(RefCell::new(vec![TaskList {
            uid: "list-uid".to_owned(),
            display_name: "Inbox".to_owned(),
        }]));

        let anchor = gtk::MenuButton::new();
        let popover = build_create_popover(&anchor, &lists, &monitor);
        anchor.set_popover(Some(&popover));
        let entry: gtk::Entry =
            find_descendant(popover.upcast_ref()).expect("the create popover builds a gtk::Entry");
        let cancel = action_button(&popover, "Cancel");
        let add = action_button(&popover, "Add");

        // A popover needs a real toplevel: popping one up with no surface
        // realizes a popover with no window and segfaults rather than failing.
        let window = gtk::Window::new();
        window.set_child(Some(&anchor));
        window.present();
        pump();

        // ── Cancel dismisses, and clears the row it left behind ──
        popover.popup();
        pump();
        assert!(
            popover.is_visible(),
            "the popover must actually be up, or both halves below pass vacuously"
        );
        // After `popup()`, not before: `connect_show` resets the entry.
        entry.set_text("Buy milk");
        cancel.emit_clicked();
        pump();
        assert!(
            !popover.is_visible(),
            "Cancel must still dismiss the popover through its weak handle (#1176)"
        );
        assert_eq!(
            entry.text().as_str(),
            "",
            "Cancel also clears the entry — a *sibling* strong clone, and the live control that \
             says the handler body ran at all rather than the popdown happening some other way"
        );

        // ── Add acts through the weak entry, then dismisses ──
        popover.popup();
        pump();
        entry.set_text("Buy milk");
        assert!(
            add.is_sensitive(),
            "`entry.connect_changed` must have enabled Add — text plus one list. If this fails \
             the click below would be on a dead button, not a live path"
        );
        add.emit_clicked();
        pump();

        assert_eq!(
            entry.text().as_str(),
            "",
            "Add must still reach the entry through its weak handle: `do_create` clears the \
             entry after handing the summary to `tasks::create_task`, so an empty entry here is \
             the proof that the upgrade succeeded and the body ran. A weak handle that resolved \
             to `None` would leave the typed text sitting there and add nothing"
        );
        assert!(
            !popover.is_visible(),
            "Add must still dismiss the popover through its own weak handle"
        );

        window.destroy();
    }
}

/// The rows' day tick wired to the rows (#1719): the real
/// [`wire_tasks_bind`], fed a list and a clock this test owns (the shell's
/// are `tasks::tasks()` and `clock::now()`), draws into a real group, and
/// the due labels are read off the rows it drew. `day_tick_tests` drives the
/// step without GTK; this is what would notice the bind itself going
/// missing, or a row reading a clock other than the one the render hands it.
///
/// Needs a real display server (a `Monitor` and the rows' widgets), hence
/// the `system-tests` gate.
#[cfg(all(test, feature = "system-tests"))]
mod day_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk::{self, glib};
    use hytte::services::calendar::{fresh_system_zone, local_midnight};
    use hytte::services::tasks::{Task, TaskStatus};

    use super::super::calendar::tz_fixtures::zoned;
    use super::reentrancy_tests::test_monitor;
    use super::{wire_tasks_bind, zoned_now};

    /// Run the GTK main loop until it has nothing left to dispatch.
    fn pump() {
        while glib::MainContext::default().iteration(false) {}
    }

    fn task(uid: &str, due: jiff::ZonedDateTime, all_day: bool) -> Task {
        Task {
            uid: uid.to_owned(),
            summary: uid.to_owned(),
            description: None,
            due: Some(due),
            due_all_day: all_day,
            status: TaskStatus::NeedsAction,
            list_uid: "list-1".to_owned(),
            list_name: "Personal".to_owned(),
        }
    }

    /// Each row's due chip, in order: the `ts-task-due` label
    /// `build_task_row` adds, found by walking the row rather than by
    /// holding a handle the builder doesn't return.
    fn due_labels(rows: &[adw::PreferencesRow]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                let mut stack = vec![row.clone().upcast::<gtk::Widget>()];
                while let Some(w) = stack.pop() {
                    if w.has_css_class("ts-task-due") {
                        return w
                            .downcast::<gtk::Label>()
                            .expect("the due chip is a label")
                            .text()
                            .to_string();
                    }
                    let mut child = w.first_child();
                    while let Some(c) = child {
                        child = c.next_sibling();
                        stack.push(c);
                    }
                }
                panic!("a row with no .ts-task-due chip");
            })
            .collect()
    }

    /// **An unchanged list is redrawn when the day changes** (#1719). A list
    /// with date-only dues today and tomorrow and a timed one at 09:00
    /// tomorrow is drawn once, on the real clock: "Today", "Tomorrow",
    /// "Tomorrow, 09:00". It is never published again. A clock tick at noon
    /// today redraws nothing (the rows are the same widgets). A tick 30 s
    /// into tomorrow redraws them, and they read "Overdue · Yesterday",
    /// "Today" and "Today, 09:00": at the tick's instant, which no row could
    /// read off the real clock. A run that crosses midnight on the host while
    /// it draws starts over.
    #[gtk::test]
    fn an_unchanged_list_is_redrawn_when_the_day_changes() {
        adw::init().expect("libadwaita init");
        let monitor = test_monitor();
        for _ in 0..3 {
            let zone = fresh_system_zone();
            let today = zoned_now().date();
            let tomorrow = today.tomorrow().expect("in range");
            let list = Mutable::new(vec![
                task("t1", local_midnight(today, &zone), true),
                task("t2", local_midnight(tomorrow, &zone), true),
                task(
                    "t3",
                    zoned(&zone, tomorrow.year(), tomorrow.month(), tomorrow.day(), 9),
                    false,
                ),
            ]);
            let clock = Mutable::new(zoned_now());
            let group = adw::PreferencesGroup::new();
            let rows_track = Rc::new(RefCell::new(Vec::new()));
            let placeholder_track = Rc::new(RefCell::new(None));
            let overflow_track = Rc::new(RefCell::new(None));
            wire_tasks_bind(
                list.signal_cloned(),
                clock.signal_cloned(),
                &group,
                &rows_track,
                &placeholder_track,
                &overflow_track,
                &monitor,
            );
            pump();
            let drawn = rows_track.borrow().clone();

            clock.set(zoned(&zone, today.year(), today.month(), today.day(), 12));
            pump();
            let same_day = rows_track.borrow().clone();

            clock.set(
                local_midnight(tomorrow, &zone)
                    .checked_add(jiff::SignedDuration::from_secs(30))
                    .expect("in range"),
            );
            pump();
            let next_day = rows_track.borrow().clone();

            if zoned_now().date() != today {
                continue;
            }
            assert_eq!(
                due_labels(&drawn),
                ["Today", "Tomorrow", "Tomorrow, 09:00"],
                "fixture: the rows as the list drew them today"
            );
            assert_eq!(same_day, drawn, "a tick later the same day redraws nothing");
            assert_ne!(
                next_day, drawn,
                "the first tick of the next day redraws the rows"
            );
            assert_eq!(
                due_labels(&next_day),
                ["Overdue \u{b7} Yesterday", "Today", "Today, 09:00"],
                "the same list, redrawn at the next day's tick"
            );
            return;
        }
        panic!("the clock crossed midnight on the host on three runs");
    }
}

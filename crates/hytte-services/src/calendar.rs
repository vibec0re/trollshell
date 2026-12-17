//! Calendar service backed by Evolution Data Server via libecal FFI.
//!
//! Reads go through [`hytte_ecal`] (our hand-written libecal-2.0 /
//! libedataserver-1.2 / libical-glib bindings) — the same path the task
//! service uses, so this sees **ANY** EDS backend the user has
//! configured: local `.ics`, `CalDAV` (Nextcloud / generic), Google (via
//! the GOA bridge), Microsoft EWS, etc. This replaces the original
//! `.ics`-cache file-poller, which could only see local sources: `CalDAV`
//! calendars cache to an `SQLite` `cache.db` under `~/.cache/evolution`, not
//! the `calendar.ics` the poller walked, so they were invisible by
//! construction. libecal reads them all uniformly.
//!
//! ## Threading
//!
//! Calling libecal from arbitrary tokio worker threads doesn't compose
//! with `GObject`'s main-context model and isn't [`Sync`]-safe — so (as in
//! [`crate::tasks`]) all EDS work happens on a single dedicated thread that
//! owns one [`hytte_ecal::Registry`] and a [`HashMap`] of cached
//! [`hytte_ecal::CalClient`] connections (one per calendar source UID,
//! opened lazily on first use).
//!
//! Both the init and the cache are resilient (#432, shared machinery in
//! `crate::eds_retry`): a failed worker init retries with backoff (the
//! boot race against evolution-data-server's own activation), a cached
//! client that errors is evicted and reconnected (EDS restart / calendar
//! removed), and repeated all-sources failures rebuild the whole session.
//!
//! The service exposes [`events()`] — `Signal<Vec<CalendarEvent>>`, sorted
//! by start time. It covers the **union** of:
//!
//! 1. The currently-viewed calendar month (set by the widget via
//!    [`set_viewed_month`]) — so past-day dots + past-day click-to-list work
//!    for the visible month grid (issue #100).
//! 2. The forward upcoming window `[now, now + WINDOW_DAYS]` — keeps the
//!    Upcoming list data intact.
//!
//! [`refresh()`] enqueues an out-of-cycle re-scan onto the worker. The
//! public surface is read-only and identical to the prior file-poller, so
//! the bar widget + drawer page need no changes beyond calling
//! `set_viewed_month`.
//!
//! ## Recurrence expansion (issue #29)
//!
//! The scan asks libecal to **expand** every component over the query window
//! via [`CalClient::generate_instances`][hytte_ecal::CalClient::generate_instances]
//! (which drives libical's recurrence iterator). Recurring events (RRULE)
//! come back as **one occurrence per instance** inside the window — a daily
//! standup yields ~`WINDOW_DAYS` rows, matching GNOME Calendar — and
//! non-recurring events as a single instance.
//!
//! Previously the scan used `get_object_strings("#t")`, which returns only
//! the **master** component: a recurring event surfaced at most one row (on
//! its original DTSTART, frequently outside the then-7-day window → nothing
//! at all). That was the empty-month-grid half of #29.
//!
//! The window is the **only** bound on expansion, so an unbounded
//! `FREQ=DAILY` series is naturally capped by the range rather than expanded
//! years out. The rest of the recurrence set (RFC 5545 §3.8.5) is applied by
//! `hytte-ecal` during that expansion: `EXDATE` occurrences are dropped and
//! in-window `RDATE`s added (deduped against the RRULE-expanded starts, with
//! `EXDATE` winning when the two collide), in both DATE and DATE-TIME forms.
//!
//! # Limitations / notes
//!
//! - Timezones: instance bounds come back as absolute UTC seconds (libical
//!   anchors the recurrence to UTC during expansion), so the old per-field
//!   `WithTimezone`/chrono-tz fallback no longer gates recurring events.
//!   All-day instances anchor to local midnight.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration as StdDuration;

use futures_signals::signal::{Mutable, Signal};
use hytte_ecal::sys::ECalClientSourceType;
use hytte_ecal::{CalClient, EventInstance, Registry};
use hytte_reactive::{Service, registry, spawn_supervised};
use icalendar::{Calendar, CalendarComponent, Component, EventLike, EventStatus};

use crate::eds_labels::short_date;
use crate::eds_retry::{
    INIT_BACKOFF_START, SourceFailureStreak, maybe_rebuild_session, next_backoff, spawn_eds_worker,
    wait_backoff, with_client_retry,
};

// ── Public data types ────────────────────────────────────────────────────────

/// One upcoming calendar event ready for rendering. Times are normalised
/// to local time at parse time so the UI never re-runs timezone math.
///
/// `start` and `end` are jiff's since #1696 (chrono's `DateTime<Local>`
/// before). Each is the instant in the viewer's zone the pass that read it
/// had ([`fresh_system_zone`]), so its wall clock (`date()`, `%H:%M`) reads in
/// that zone, as the chrono value read in the offset it was built with.
/// Equality and order compare the instants alone, as chrono's did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarEvent {
    /// VEVENT UID. Stable across edits to the same event; used by future
    /// "open in calendar app" actions.
    pub uid: String,
    /// SUMMARY field, trimmed. Empty SUMMARYs become `"(no title)"`.
    pub summary: String,
    /// Local-time start. For all-day events this is the first instant of the
    /// date ([`local_midnight`]).
    pub start: jiff::ZonedDateTime,
    /// Local-time end. For all-day events this is the end-of-day boundary
    /// derived from DTEND or DTSTART+1d.
    pub end: jiff::ZonedDateTime,
    /// LOCATION field if present and non-empty.
    pub location: Option<String>,
    /// True when DTSTART was a DATE (no time-of-day). Drives the "All day"
    /// label in the page.
    pub all_day: bool,
    /// Calendar source label, from the EDS source's `DisplayName=`. With
    /// the libecal backend this is the human-readable calendar title
    /// (e.g. "Personal", "Work") rather than the UUID dir-name the old
    /// `.ics` poller was limited to.
    pub calendar_name: String,
    /// The colour the user picked for this calendar, from the EDS source's
    /// `[Calendar] Color=` key ([`hytte_ecal::Source::color`]) — a `#rrggbb`
    /// or `#rrggbbaa` string, already shape-checked there. `None` when the
    /// source carries no colour, when its spelling isn't hex, **or** when EDS
    /// is reporting its own construct-time default rather than a choice
    /// ([`hytte_ecal::EDS_DEFAULT_CALENDAR_COLOR`] — there is no "unset" at
    /// the FFI layer, so without that the fallback below would be dead code
    /// and every uncoloured calendar would share one blue). In each case the
    /// UI falls back to its hash-derived palette keyed by
    /// [`calendar_name`](Self::calendar_name). Deliberately **not** on the
    /// plugin wire — `plugins::pump` sends `calendar_name` only (#542).
    pub calendar_color: Option<String>,
}

/// How far ahead to expand + surface events, as a rolling window from now.
///
/// **Scope default (issue #29):** 30 days. This decouples the data window
/// from the old hard 7-day cap, so events further out — and recurrences
/// expanded across the next month — actually show. The recurrence
/// expansion is bounded by this same window (a daily event yields ~30
/// instances, never an unbounded series), so widening it is the only knob.
/// Tune here if the upcoming list should reach further (e.g. the full
/// visible month-grid) or shorter.
const WINDOW_DAYS: i64 = 30;

/// Background refresh cadence. EDS syncs upstream on its own schedule
/// (typically minutes); 60 s catches changes within a minute without
/// hammering the backend.
const POLL_INTERVAL: StdDuration = StdDuration::from_mins(1);

// ── Worker channel ───────────────────────────────────────────────────────────

/// Channel handle to the dedicated EDS thread. A unit message is a
/// "re-scan now" request — the calendar is read-only, so there's nothing
/// richer to carry (cf. `tasks::Op`, which also encodes writes).
static SENDER: OnceLock<mpsc::Sender<()>> = OnceLock::new();

fn send_refresh() {
    let Some(tx) = SENDER.get() else {
        tracing::warn!("calendar: worker not started; refresh dropped");
        return;
    };
    if let Err(e) = tx.send(()) {
        tracing::warn!(error = %e, "calendar: worker channel closed");
    }
}

// ── Viewed-month state (issue #100) ─────────────────────────────────────────

/// The (year, month) the grid is currently displaying, as set by the widget
/// via [`set_viewed_month`]. `None` means "not yet set" — the scan falls
/// back to the current month. Stored as a pair of `i32`/`u32` wrapped in a
/// `Mutex` so the GTK-main-thread widget can write without a tokio context.
static VIEWED_MONTH: Mutex<Option<(i32, u32)>> = Mutex::new(None);

/// Tell the service which month the calendar grid is currently showing.
///
/// Call this from the widget whenever `viewed` changes — in `prev_btn` /
/// `next_btn` handlers, in `on_day_clicked` if the month changes, and once
/// at init. The service will compute a query window that is the **union** of
/// the viewed month's full 6-week grid range and the forward upcoming window,
/// then trigger a re-scan so the grid can show past-day dots and click-to-list
/// events.
pub fn set_viewed_month(year: i32, month: u32) {
    {
        let mut guard = VIEWED_MONTH
            .lock()
            .expect("calendar VIEWED_MONTH lock poisoned");
        *guard = Some((year, month));
    }
    send_refresh();
}

// ── Service handle ───────────────────────────────────────────────────────────

#[doc(hidden)]
pub struct CalendarHandles {
    pub(crate) events: Mutable<Vec<CalendarEvent>>,
}

impl Default for CalendarHandles {
    fn default() -> Self {
        Self {
            events: Mutable::new(Vec::new()),
        }
    }
}

/// Service marker. Pass to `App::with` to register handles, spawn the EDS
/// worker thread, and start the 60 s refresh ticker. The ticker fires an
/// initial refresh immediately.
pub struct CalendarService;

impl Service for CalendarService {
    type Handles = CalendarHandles;

    fn start(self, _rt: &tokio::runtime::Handle) -> Self::Handles {
        let handles = CalendarHandles::default();
        let writer = handles.events.clone();

        // Channel: tokio ticker + public refresh() → dedicated EDS thread.
        let (tx, rx) = mpsc::channel::<()>();
        let _ = SENDER.set(tx);

        // libecal isn't Sync and wants to be pinned to one thread (the same
        // constraint the tasks service handles); give the calendar its own
        // EDS worker thread owning a Registry + a per-source CalClient cache.
        //
        // Supervised since #1170 (the residual of #430): a panic under
        // `run_worker` — libecal FFI, or `icalendar` parsing whatever a CalDAV
        // server returned — used to kill the thread and freeze `events` for the
        // session with no log line and nothing to restart it.
        //
        // **What a restart re-does:** a fresh `hytte_ecal::Registry` and an
        // empty per-source `CalClient` cache, then the #432 init-with-backoff
        // dance again — i.e. it reconnects to the daemon that holds the state,
        // which is the supervisor's own restart-safety argument. `SENDER` is
        // set once here, not per run, and the `Receiver` outlives every run
        // inside `spawn_eds_worker`, so refresh pings queued while the worker
        // was down are picked up by the run that follows — bar the one already
        // `recv`'d when the panic hit, which costs this service a refresh the
        // next ping repairs (`tasks`' loss is worse; see its call site).
        spawn_eds_worker("calendar-eds", rx, move |rx| run_worker(rx, &writer));

        // Refresh ticker. The first send fires immediately (initial
        // populate); thereafter every POLL_INTERVAL.
        spawn_supervised("calendar", || async {
            loop {
                send_refresh();
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        });

        handles
    }
}

#[must_use]
pub fn service() -> CalendarService {
    CalendarService
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Signal of events covering the union of the viewed month's grid range and
/// the forward upcoming window (`now … now + WINDOW_DAYS`), sorted ascending
/// by start. Empty until the first refresh completes (or if EDS has no
/// calendar sources configured).
pub fn events() -> impl Signal<Item = Vec<CalendarEvent>> {
    registry::with(|r| {
        r.get::<CalendarHandles>()
            .expect("calendar::service() not registered")
            .events
            .signal_cloned()
    })
}

/// Trigger an out-of-cycle refresh. Idempotent — safe to call from
/// page-show handlers (the drawer calls this on `Page::Calendar`). The
/// EDS round-trip runs on the dedicated worker thread, so this returns
/// immediately.
pub fn refresh() {
    send_refresh();
}

// ── EDS worker thread ────────────────────────────────────────────────────────

struct Worker {
    registry: Registry,
    clients: HashMap<String, CalClient>,
    /// Consecutive all-sources-failed scan tracker (#432). When it trips,
    /// [`Worker::maybe_rebuild`] tears down and reopens the whole session.
    failure_streak: SourceFailureStreak,
    /// Set by [`Worker::scan_all`] when the streak trips; consumed by
    /// [`Worker::maybe_rebuild`].
    rebuild_pending: bool,
}

impl Worker {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            registry: Registry::new()?,
            clients: HashMap::new(),
            failure_streak: SourceFailureStreak::default(),
            rebuild_pending: false,
        })
    }

    /// Query expanded instances for one source (#1172: the evict-and-retry
    /// policy now lives in [`with_client_retry`], shared with `tasks.rs`
    /// rather than hand-rolled here) — a cached [`CalClient`] whose backing
    /// daemon restarted (or whose calendar was removed) errors on use, and a
    /// failure on a *previously cached* client is the EDS-restart signature,
    /// so the shared helper evicts it and retries immediately on a fresh
    /// connection. One EDS restart then costs one poll cycle, not the rest of
    /// the session (#432).
    fn instances(
        &mut self,
        source_uid: &str,
        start_unix: i64,
        end_unix: i64,
        viewer: &jiff::tz::TimeZone,
    ) -> anyhow::Result<Vec<EventInstance>> {
        // Bound separately from `self.clients` so the two are disjoint
        // borrows across the call below (the `open` closure only touches
        // `registry`, never `self` as a whole).
        let registry = &self.registry;
        // 5 s connect budget — same as the task service; bumped above the
        // libecal default so CalDAV/Google backends have time to come online.
        with_client_retry(
            "calendar",
            &mut self.clients,
            source_uid,
            || {
                let Some(src) = registry.ref_source(source_uid)? else {
                    anyhow::bail!("EDS source '{source_uid}' not found");
                };
                CalClient::connect(&src, ECalClientSourceType::Events, 5)
            },
            |c| c.generate_instances(start_unix, end_unix, viewer),
            // Nothing else is tied to a source UID here — `calendar.rs` keeps
            // no per-source view cache the way `tasks.rs` does.
            || {},
        )
    }

    /// If the last scan tripped the all-sources-failed streak, tear down and
    /// rebuild the whole EDS session (#1172: shared with `tasks.rs` via
    /// [`maybe_rebuild_session`]) — the per-client evict path above can't
    /// help when the registry connection itself died. Returns `true` when a
    /// rebuild happened (the caller should rescan immediately on the fresh
    /// session).
    fn maybe_rebuild(&mut self) -> bool {
        maybe_rebuild_session(
            "calendar",
            &mut self.rebuild_pending,
            &mut self.registry,
            Registry::new,
            || self.clients.clear(),
        )
    }

    /// Re-scan every calendar source and publish a fresh `Vec` on **every**
    /// pass — unconditionally, not only when the event set changed. Downstream
    /// consumers derive *time-relative* views off this signal at emit time: the
    /// plugin host's upcoming-calendar digest projects a rolling 24 h window
    /// (`plugins::pump::to_upcoming_events`), and the drawer widget drops
    /// fully-elapsed events against a live `now`. Both need a wall-clock re-emit
    /// to stay fresh between calendar changes, so the minutely poll tick
    /// (`POLL_INTERVAL`) doubles as that re-anchor. Re-publishing an unchanged
    /// list every minute is cheap; the earlier `PartialEq` emit-dedup instead
    /// left those windows frozen at the last list change, drifting to surface
    /// just-ended events (#542). Writes are single-owner (this worker thread), so
    /// the unconditional `set` can't race the on-demand `refresh()` path.
    fn refresh(&mut self, writer: &Mutable<Vec<CalendarEvent>>) {
        let mut snapshot = self.scan_all();
        if self.maybe_rebuild() {
            // The session was just rebuilt after repeated total failures —
            // rescan now on the fresh connection rather than serving the
            // failed pass and waiting out another poll interval.
            snapshot = self.scan_all();
        }
        writer.set(snapshot);
    }

    fn scan_all(&mut self) -> Vec<CalendarEvent> {
        let viewed = *VIEWED_MONTH
            .lock()
            .expect("calendar VIEWED_MONTH lock poisoned");

        // Re-read the source list each pass so a calendar added/removed at
        // runtime (e.g. a new Nextcloud calendar discovered under the
        // collection source) is picked up without a restart.
        let sources: Vec<PassSource> = self
            .registry
            .calendars()
            .iter()
            .map(|src| PassSource {
                uid: src.uid(),
                name: src.display_name(),
                // Read once per source per scan, not once per instance — the
                // colour is a property of the source, and every event it
                // yields carries the same one.
                color: src.color(),
            })
            .collect();
        // Drop cached clients for sources that no longer exist — a removed
        // calendar's handle would otherwise sit dead in the cache forever
        // (#432).
        let live: HashSet<&str> = sources.iter().map(|src| src.uid.as_str()).collect();
        self.clients.retain(|uid, _| live.contains(uid.as_str()));
        let (out, failed) = scan_pass(viewed, &sources, |uid, start, end, zone| {
            self.instances(uid, start, end, zone)
        });
        // Every source failing repeatedly means the registry session itself
        // is likely dead — schedule a full rebuild (#432).
        if self.failure_streak.record(sources.len(), failed) {
            self.rebuild_pending = true;
        }
        out
    }
}

/// One calendar source as a pass reads it: what [`Worker::scan_all`] takes off
/// each [`hytte_ecal::Source`] before the pass, so [`scan_pass`] runs without
/// a live EDS.
struct PassSource {
    /// The source's UID, which [`Worker::instances`] connects by.
    uid: String,
    /// Its `DisplayName=`, every event's [`CalendarEvent::calendar_name`].
    name: String,
    /// Its `[Calendar] Color=`, every event's
    /// [`CalendarEvent::calendar_color`] (#1223 item 1).
    color: Option<String>,
}

/// One calendar pass over `sources`, sorted ascending by start, and how many
/// sources failed. `instances` is [`Worker::instances`]: a source's expanded
/// instances over `[start, end)`, its floating times read in the zone handed.
///
/// The pass reads the viewer's zone once ([`begin_pass`]) and hands **that**
/// zone to every source it asks about and to every event it builds, never the
/// system zone: jiff's cache of the system zone is process-wide, so a reset
/// by another thread (the tasks pass, the due picker, the clock's tick) can
/// land between two sources, and a second read would split the pass across
/// two zones (#1703 review). Pinned by
/// `local_midnight_local_tests::a_pass_hands_its_one_zone_to_every_source_and_event`,
/// whose child moves the system zone in the middle of a pass; out of
/// [`Worker::scan_all`] so that needs no EDS (#1703 re-review: there,
/// passing `TimeZone::system()` instead stayed green).
fn scan_pass(
    viewed: Option<(i32, u32)>,
    sources: &[PassSource],
    mut instances: impl FnMut(&str, i64, i64, &jiff::tz::TimeZone) -> anyhow::Result<Vec<EventInstance>>,
) -> (Vec<CalendarEvent>, usize) {
    let (zone, scan_start, scan_end) = begin_pass(viewed);
    let start_unix = scan_start.as_second();
    let end_unix = scan_end.as_second();
    let mut failed = 0usize;
    let mut out: Vec<CalendarEvent> = Vec::new();
    for src in sources {
        // Ask libecal to EXPAND every component over the window: each
        // recurring event yields one instance per occurrence inside
        // [start_unix, end_unix), with authoritative per-instance
        // start/end (RRULE/RDATE applied, EXDATE removed). Non-recurring
        // events come back as a single instance. This replaces the old
        // `get_object_strings("#t")` master-only path — see the
        // module-level "Recurrence expansion" note (#29).
        let found = match instances(&src.uid, start_unix, end_unix, &zone) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(source = %src.uid, error = %e, "calendar: source scan failed; will reconnect on the next refresh");
                failed += 1;
                continue;
            }
        };
        out.extend(source_instances_to_events(
            &found,
            &src.name,
            src.color.as_deref(),
            scan_start,
            out.len(),
            &zone,
        ));
    }
    out.sort_by(|a, b| a.start.cmp(&b.start));
    (out, failed)
}

/// The viewer's zone as the host has it now: jiff's
/// [`TimeZone::system`](jiff::tz::TimeZone::system), reread rather than
/// cached. A calendar or tasks pass reads it once, at its start, and hands it
/// down to every item. Its other readers each read it once per answer and
/// hand that read down the same way: the due picker once per save and once
/// per seeding (each edit popover open), [`format_due`](crate::tasks::format_due)
/// once per call, and the sidebar's task rows once per render, on each list
/// `tasks()` emits and on their day tick (#1719), whose one read every row's
/// label then shares.
///
/// **Reread.** jiff keeps the system zone it last read for up to 5 minutes.
/// Until #1696 [`CalendarEvent`] and [`Task`](crate::tasks::Task) were shown
/// through chrono's `Local`, which rereads it about once a second, so across a
/// host time-zone change the two disagreed for those minutes, an instant
/// computed in the old zone and shown in the new one: the #1703 review moved a
/// running shell from Berlin to New York and saw an all-day event land on the
/// day before, a floating 09:00 show at 03:00 and the due picker store an
/// already-overdue "Today". Both are jiff now and carry the zone they were
/// read in, but a stale read would still put a host's zone change up to 5
/// minutes behind, so this drops jiff's cache
/// (`reset_system_time_zone_cache`) before it reads. The calendar drawer, the
/// due picker and the task rows' render on a publish read it through
/// `widgets::calendar::zoned_now` in `trollshell`, once per refresh, pick,
/// seeding or render; the drawer's clock tick and the task rows' day tick
/// (`widgets::tasks`) read it at the tick's own instant, each at most once
/// a minute.
///
/// **Once, handed down.** That cache is process-wide, and so is a reset of it:
/// another thread's (another pass, the due picker, the clock's tick), or its
/// own expiry, can land in the middle of a pass. An item that read the system
/// zone itself could then read a different zone from the item before it, so a
/// pass reads the zone here once and passes it on, to
/// [`hytte_ecal::CalClient::generate_instances`] (floating times),
/// `unix_to_zone` (each instance's start and end) and the task list's due
/// reading. It costs a `readlink` of `/etc/localtime` (or a parse of `TZ`) and
/// a lookup in jiff's tzdb, which caches zones by name.
#[must_use]
pub fn fresh_system_zone() -> jiff::tz::TimeZone {
    jiff::tz::reset_system_time_zone_cache();
    jiff::tz::TimeZone::system()
}

/// What one [`Worker::scan_all`] pass reads before it asks libecal for
/// anything: the viewer's zone ([`fresh_system_zone`]), which every instance
/// of the pass is then read in, and the window [`scan_window`] gives from now
/// in that zone.
fn begin_pass(
    viewed: Option<(i32, u32)>,
) -> (jiff::tz::TimeZone, jiff::Timestamp, jiff::Timestamp) {
    let zone = fresh_system_zone();
    let now = jiff::Timestamp::now().to_zoned_datetime(zone.clone());
    let (start, end) = scan_window(&now, viewed);
    (zone, start, end)
}

/// The `[start, end)` window [`Worker::scan_all`] asks libecal to expand every
/// source over: the union of the viewed month's grid (`viewed`, or `now`'s own
/// month when the widget has not set one) and the forward upcoming window
/// `[now, now + WINDOW_DAYS]`.
///
/// The grid is the full 6-week block the calendar widget shows: it starts at
/// the Monday on/before the first of the month and spans 42 days, with one
/// extra day at the end as a buffer for timezone rounding at the edge. The
/// start reaches back to the grid origin (or today, whichever is earlier) so
/// past events in the viewed month are kept.
///
/// Both grid edges are the first instant of their day ([`local_midnight`]).
/// They were `.earliest()`, which on Unix `Local` is the later of a fold's two
/// midnights, and which a zone that reads a gap strictly answers with `None`,
/// where `now` (start) and the forward end (end) stood in and clipped the
/// day's already-past events off the grid (#1554).
///
/// The forward window is `WINDOW_DAYS` × 24 hours of elapsed time, as it was;
/// the grid is counted in calendar days, which is what the widget shows.
fn scan_window(
    now: &jiff::ZonedDateTime,
    viewed: Option<(i32, u32)>,
) -> (jiff::Timestamp, jiff::Timestamp) {
    use jiff::ToSpan as _;

    let tz = now.time_zone();
    let today = now.date();
    let forward_end = now
        .timestamp()
        .saturating_add(jiff::SignedDuration::from_hours(24 * WINDOW_DAYS))
        .unwrap_or(jiff::Timestamp::MAX);

    // No viewed month is `now`'s own; one that names no month is today.
    let month_first = viewed.map_or_else(
        || today.first_of_month(),
        |(year, month)| {
            let year = i16::try_from(year).ok();
            let month = i8::try_from(month).ok();
            year.zip(month)
                .and_then(|(year, month)| jiff::civil::Date::new(year, month, 1).ok())
                .unwrap_or(today)
        },
    );
    let dow_offset = i64::from(month_first.weekday().to_monday_zero_offset());
    // Grid origin = Monday on/before month_first.
    let grid_origin = month_first.saturating_add((-dow_offset).days());
    // Grid covers 42 cells (6 weeks); end is exclusive (+1 day buffer).
    let grid_end_date = grid_origin.saturating_add((42 + 1).days());

    let scan_start = local_midnight(grid_origin.min(today), tz).timestamp();
    let scan_end = forward_end.max(local_midnight(grid_end_date, tz).timestamp());
    (scan_start, scan_end)
}

/// Map one source's expanded instances to [`CalendarEvent`]s, every one of them
/// carrying that source's display name and its `[Calendar] Color=` (#1223
/// item 1). `base_index` is the number of events already collected this scan,
/// so the synthesised UIDs [`instance_to_calendar_event`] mints for
/// UID-less components stay unique across sources.
///
/// Hoisted out of the pass's loop (then in [`Worker::scan_all`], now in
/// [`scan_pass`]) to give "the colour is read once per source per scan and
/// threaded onto *every* event that source yields" a pure home a test can
/// call: dropping `calendar_color` on the way in fails
/// `every_event_of_a_source_carries_that_sources_colour`, where inside the loop
/// it was green (#1223 review, MED-4).
///
/// What this deliberately does **not** pin is `src.color()` being *called* at
/// all — that needs a seam over `hytte_ecal::Source`, i.e. a live EDS. The
/// scan's own read is covered by the `eds-nixos-test` VM (which seeds one
/// coloured and one uncoloured calendar, so a constant cannot satisfy it) and
/// by the `docs/live-verify.md` entry, not by anything here.
fn source_instances_to_events(
    instances: &[EventInstance],
    calendar_name: &str,
    calendar_color: Option<&str>,
    window_start: jiff::Timestamp,
    base_index: usize,
    viewer: &jiff::tz::TimeZone,
) -> Vec<CalendarEvent> {
    let mut out = Vec::with_capacity(instances.len());
    for inst in instances {
        if let Some(ev) = instance_to_calendar_event(
            inst,
            calendar_name,
            calendar_color,
            window_start,
            base_index + out.len(),
            viewer,
        ) {
            out.push(ev);
        }
    }
    out
}

/// Build a [`CalendarEvent`] from one libecal-expanded [`EventInstance`].
///
/// The **timing** (`start`/`end`/`all_day`) comes from the instance, which
/// libecal computed by applying the recurrence rule + timezone — so a
/// recurring event's third occurrence lands on the right day, not its
/// series origin. The **metadata** (UID, SUMMARY, LOCATION, cancelled
/// status) is parsed out of the component's iCal serialisation, which is
/// identical across a series' instances.
///
/// Returns `None` if the component is cancelled, undatable, or entirely
/// before the scan window start. `window_start` is the beginning of the
/// query window (which can be in the past for the viewed-month range); an
/// event whose `end` is before `window_start` is dropped. An ongoing
/// multi-day event that started before `window_start` but ends after it is
/// kept. `anon_index` disambiguates a synthesised UID for components with
/// no UID of their own. `calendar_color` is the source's own `[Calendar]
/// Color=` if it has one (#1223 item 1) — threaded through unchanged, so a
/// source with no colour yields events with `calendar_color: None` and the UI
/// falls back to its palette.
fn instance_to_calendar_event(
    inst: &EventInstance,
    calendar_name: &str,
    calendar_color: Option<&str>,
    window_start: jiff::Timestamp,
    anon_index: usize,
    viewer: &jiff::tz::TimeZone,
) -> Option<CalendarEvent> {
    let start = unix_to_zone(inst.start_unix, inst.all_day, viewer)?;
    // A zero/negative-length instance (libecal can hand back end == start
    // for a DATE-TIME with no DTEND) gets a UI-friendly fabricated end so
    // the row isn't a coincident edge — same spirit as the raw-parse path.
    let raw_end = unix_to_zone(inst.end_unix, inst.all_day, viewer)?;
    let end = if raw_end > start {
        raw_end
    } else if inst.all_day {
        next_day_start(&start)
    } else {
        start
            .timestamp()
            .saturating_add(jiff::SignedDuration::from_hours(1))
            .unwrap_or(jiff::Timestamp::MAX)
            .to_zoned_datetime(viewer.clone())
    };

    // Drop only if the event ended before the scan window start.
    // This is always a no-op for a forward-only window (window_start == now,
    // generate_instances won't return events that end before the window
    // start), so the eds-nixos-test probe path is unaffected.
    // For a past-covering window (viewed month), past events within the
    // grid are kept; events before the grid start are already excluded by
    // the generate_instances call itself.
    if end.timestamp() < window_start {
        return None;
    }

    let meta = parse_event_meta(&inst.ical);
    if meta.cancelled {
        return None;
    }

    let uid = meta
        .uid
        .unwrap_or_else(|| format!("anon:{calendar_name}:{anon_index}"));
    // Disambiguate a recurring series' occurrences (which all share one UID)
    // by appending the instance start — keeps per-row identity correct when
    // several instances are in the window.
    let uid = format!("{uid}@{}", inst.start_unix);
    let summary = meta.summary.unwrap_or_else(|| "(no title)".to_string());

    Some(CalendarEvent {
        uid,
        summary,
        start,
        end,
        location: meta.location,
        all_day: inst.all_day,
        calendar_name: calendar_name.to_string(),
        calendar_color: calendar_color.map(str::to_string),
    })
}

/// The first instant of the calendar day `date` in `tz`, i.e. where that day
/// starts: jiff's [`Date::to_zoned_datetime`](jiff::civil::Date::to_zoned_datetime)
/// (#1694).
///
/// - Local 00:00, when that wall-clock time exists once.
/// - The **earlier** of the two instants when 00:00 happens twice, i.e. a
///   fall-back fold at midnight (America/Havana in November, under its
///   rules before tzdb 2026).
/// - The first instant the day has when 00:00 is skipped, i.e. a
///   spring-forward gap at midnight (America/Santiago in September,
///   America/Havana in March). That is the transition itself, which reads
///   01:00 on a one-hour gap. If a zone skipped the whole day (Pacific/Apia
///   on 2011-12-30), it is the first instant of the next day, so the skipped
///   day holds nothing.
/// - On the day after a fall-back at 24:00 (Santiago in April, Cairo and
///   Beirut in October), 00:00 happens once, and the day starts there, not at
///   the transition, which reads 23:00 the day before (#1577).
///
/// Total: it never panics, for any date and zone. Where the day's start is
/// not an instant jiff can represent, at the far ends of its range, this
/// answers the nearest one it can: jiff's first instant for a day that starts
/// at or before it, its last for one that starts after it.
///
/// jiff has one other error here, which is not a range error: its search for
/// the transition a skipped midnight falls in can come back empty
/// (`StartOfDayInGap`). POSIX rules build it at both ends of the range (the
/// #1703 re-review), where that transition is itself past the end, and there
/// the day's start is out of range too, so the same nearest instant answers
/// (pinned by `a_skipped_midnight_at_either_end_of_the_range_starts_at_the_nearest_instant`).
/// Inside the range no zone a test can build gives it (the #1703 review saw
/// none in about 2.9 million tzdb days, and the tzdb midnight sweep below
/// would fail on one); were one to, saturating would start a 2026 day in
/// 9999, so midnight's `compatible` reading answers instead (the offset
/// before the gap, an instant on that day).
///
/// The sites it replaced each lost a day on one of these (#1554): `.single()`
/// is `None` on a fold, which dropped a task's due date or an all-day event;
/// `.earliest()` on chrono's Unix `Local` is the later midnight of a fold
/// (#1490); and a zone that reads a gap strictly answers `None` to both, where
/// the old fallbacks put `now` in place of the day's start. Until #1694 this
/// was a search over chrono's local → UTC lookup, which also had to step
/// around `Local` reporting a fold's upper bound as part of the fold (#1577);
/// jiff's `start_of_day` reads the zone's own transitions instead.
#[must_use]
pub fn local_midnight(date: jiff::civil::Date, tz: &jiff::tz::TimeZone) -> jiff::ZonedDateTime {
    date.to_zoned_datetime(tz.clone()).unwrap_or_else(|_| {
        // jiff's `start_of_day` fails on range where the day starts past an
        // end of the range, and with `StartOfDayInGap` where its walk back
        // from a skipped midnight finds no transition into the post-gap
        // offset. Where the first instant jiff has already reads the day (or
        // a later one), the day started at or before it; where the last one
        // still reads an earlier day, the day starts after it. Either way the
        // nearest instant is that end, for both errors (#1703 re-review: the
        // `compatible` reading came first, and at the start of the range it
        // answered midnight read with the pre-gap offset, up to the gap's
        // length after the first instant jiff has, which reads the day).
        let first = jiff::Timestamp::MIN.to_zoned_datetime(tz.clone());
        if first.date() >= date {
            return first;
        }
        let last = jiff::Timestamp::MAX.to_zoned_datetime(tz.clone());
        if last.date() < date {
            return last;
        }
        // Inside the range only `StartOfDayInGap`, which no zone a test can
        // build gives there, so this arm is argued rather than pinned (#1703
        // review): the `compatible` reading is midnight read with the offset
        // before the gap, a later time on that day (the next day's start for
        // a whole skipped day).
        tz.to_ambiguous_zoned_datetime(date.to_datetime(jiff::civil::Time::midnight()))
            .compatible()
            .unwrap_or_else(|_| if date.year() < 0 { first } else { last })
    })
}

/// The first instant of the calendar day after `start`'s, by
/// [`local_midnight`]. A fixed `+ 24 h` is wrong on a DST transition: from
/// local midnight it lands at 23:00 the same day on a 25-hour fall-back day
/// and at 01:00 on a 23-hour spring-forward one. Not "the same wall-clock time
/// tomorrow" either: an all-day start on a day whose midnight was skipped
/// reads 01:00, and its next day starts at 00:00 (#1554). Only the last
/// representable date, which has no next day, falls back to `+ 24 h`, or to
/// `start` itself if even that overflows.
fn next_day_start(start: &jiff::ZonedDateTime) -> jiff::ZonedDateTime {
    match start.date().tomorrow() {
        Ok(next) => local_midnight(next, start.time_zone()),
        Err(_) => start
            .timestamp()
            .checked_add(jiff::SignedDuration::from_hours(24))
            .map_or_else(
                |_| start.clone(),
                |at| at.to_zoned_datetime(start.time_zone().clone()),
            ),
    }
}

/// Convert a POSIX UTC timestamp to the viewer's zone `tz`, the one the pass
/// read once ([`fresh_system_zone`]). For all-day instances we anchor to the
/// start of the same calendar date ([`local_midnight`]): libecal hands back a
/// midnight-UTC `time_t` for DATE values, and reinterpreting it as a local
/// date keeps the dot on the intended day regardless of the viewer's offset.
///
/// The zone is a parameter, so the all-day anchor can be tested against a
/// real DST rule without touching the process-wide `TZ`, and so a pass reads
/// every instance in one zone. Until the #1703 review each instance read
/// jiff's system zone itself (`unix_to_local`). The all-day arm was
/// `.single()`, which is `None` when the date's midnight happens twice
/// (Havana's November fall-back), and that dropped the event (#1554).
///
/// `None` only for a timestamp outside jiff's range, which ends at
/// 9999-12-30T22:00Z so that every instant has a civil reading in every
/// offset. libecal hands a DATE back as that day's midnight UTC, so the last
/// two days lose their all-day events (chrono's `DateTime` held both until
/// #1694; #1703 review and re-review): one on 9999-12-31 starts past the end,
/// and one on 9999-12-30 starts inside it but ends at 9999-12-31's midnight
/// UTC, past it, and [`instance_to_calendar_event`] reads the end here too.
/// Pinned by `an_all_day_event_on_either_of_the_last_two_days_is_dropped`.
fn unix_to_zone(unix: i64, all_day: bool, tz: &jiff::tz::TimeZone) -> Option<jiff::ZonedDateTime> {
    let at = jiff::Timestamp::from_second(unix).ok()?;
    if all_day {
        let date = jiff::tz::Offset::UTC.to_datetime(at).date();
        Some(local_midnight(date, tz))
    } else {
        Some(at.to_zoned_datetime(tz.clone()))
    }
}

/// Per-component metadata pulled out of an instance's iCal serialisation —
/// the fields that are constant across a recurring series' occurrences.
struct EventMeta {
    uid: Option<String>,
    summary: Option<String>,
    location: Option<String>,
    cancelled: bool,
}

/// Parse UID / SUMMARY / LOCATION / cancelled-status out of an iCal body.
/// Times are deliberately ignored here — the authoritative per-instance
/// bounds come from the [`EventInstance`], not the embedded (series-origin)
/// DTSTART.
fn parse_event_meta(ical: &str) -> EventMeta {
    let parsed = ical.parse::<Calendar>().ok().or_else(|| {
        let wrapped = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//hytte//\r\n{ical}\r\nEND:VCALENDAR\r\n"
        );
        wrapped.parse::<Calendar>().ok()
    });
    let Some(parsed) = parsed else {
        tracing::warn!("calendar: instance iCal failed to parse; using fallbacks");
        return EventMeta {
            uid: None,
            summary: None,
            location: None,
            cancelled: false,
        };
    };
    let event = parsed.components.iter().find_map(|c| match c {
        CalendarComponent::Event(e) => Some(e),
        _ => None,
    });
    let Some(event) = event else {
        return EventMeta {
            uid: None,
            summary: None,
            location: None,
            cancelled: false,
        };
    };
    EventMeta {
        uid: event.get_uid().map(str::to_string),
        summary: event
            .get_summary()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        location: event
            .get_location()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        cancelled: event.get_status() == Some(EventStatus::Cancelled),
    }
}

fn run_worker(rx: &mpsc::Receiver<()>, writer: &Mutable<Vec<CalendarEvent>>) {
    // Init with retry + backoff instead of going permanently inert: at
    // session bring-up trollshell and evolution-data-server activate
    // concurrently, so the first `Registry::new()` (a blocking D-Bus
    // round-trip) plausibly times out. Refresh pings consumed while backing
    // off are subsumed by the retry itself (#432).
    let mut attempts = 0u32;
    let mut backoff = INIT_BACKOFF_START;
    let mut worker = loop {
        match Worker::new() {
            Ok(w) => break w,
            Err(e) => {
                attempts = attempts.saturating_add(1);
                // First failure at warn for visibility; the rest at debug so
                // a machine where EDS never appears doesn't fill the journal.
                if attempts == 1 {
                    tracing::warn!(error = %e, retry_in_s = backoff.as_secs(), "calendar: EDS worker init failed; retrying");
                } else {
                    tracing::debug!(error = %e, attempts, retry_in_s = backoff.as_secs(), "calendar: EDS worker init failed; retrying");
                }
                if !wait_backoff(rx, backoff, |()| {}) {
                    return; // every sender gone — shutting down
                }
                backoff = next_backoff(backoff);
            }
        }
    };
    if attempts > 0 {
        tracing::info!(
            attempts,
            "calendar: EDS worker init succeeded after retries"
        );
        // Refresh pings were consumed while backing off — populate now
        // rather than waiting out the next poll tick.
        worker.refresh(writer);
    }
    while rx.recv().is_ok() {
        worker.refresh(writer);
    }
}

// ── Helpers used by the page (formatting) ────────────────────────────────────

/// Format an event's start (and optionally end) for an `AdwActionRow`
/// subtitle. Public so the page can use it without re-implementing the
/// rules; format choices match the user-visible spec in the task brief.
///
/// "Today" is read in the zone the event's own times are in (the pass's,
/// [`fresh_system_zone`]), so both sides of "Today"/"Tomorrow" are one zone's
/// dates even just after a host time-zone change, before the next pass. Until
/// #1696 it was chrono's `Local`, read afresh, against dates read in the
/// offset the pass had.
#[must_use]
pub fn format_when(event: &CalendarEvent) -> String {
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(event.start.time_zone().clone())
        .date();
    format_when_on(event, today)
}

/// [`format_when`] with "today" supplied, so the labels can be tested
/// without depending on the real date. Everything here is calendar-date
/// arithmetic on [`jiff::civil::Date`]s, never elapsed time, so the length of
/// a DST day cannot shift a label. Byte for byte what the chrono version
/// wrote (#1696): `format_when_matches_the_chrono_labels_literally`.
fn format_when_on(event: &CalendarEvent, today: jiff::civil::Date) -> String {
    let start_date = event.start.date();
    let end_date = event.end.date();

    if event.all_day {
        // iCal DTEND for DATE-typed events is exclusive (the day *after*
        // the last day). Subtract 1 day to recover the inclusive last-day
        // for display.
        let inclusive_end = end_date.yesterday().unwrap_or(end_date);
        if inclusive_end > start_date {
            return format!(
                "All day, {} \u{2192} {}",
                short_date(start_date, today),
                short_date(inclusive_end, today),
            );
        }
        return format!("All day, {}", short_date(start_date, today));
    }

    let start_label = short_date(start_date, today);
    let start_hm = event.start.strftime("%H:%M");
    if start_date == end_date {
        let end_hm = event.end.strftime("%H:%M");
        return format!("{start_label} {start_hm}\u{2013}{end_hm}");
    }

    // Multi-day timed event: show both endpoints so a Sat 09:00 → Mon
    // 17:00 conference doesn't lose its Monday.
    let end_label = short_date(end_date, today);
    let end_hm = event.end.strftime("%H:%M");
    format!("{start_label} {start_hm} \u{2192} {end_label} {end_hm}")
}

// `short_date` (the "Today"/"Tomorrow"/"Mon 14 Apr" formatter) now lives in
// `crate::eds_labels` (#1172) — `tasks.rs`'s `day_label` was a byte-identical
// copy of this same body, imported at the top of this file.

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::{Date, Time, date};
    use jiff::tz::TimeZone;
    use jiff::{SignedDuration, Timestamp, ZonedDateTime};

    fn ev_at(start: ZonedDateTime, end: ZonedDateTime, all_day: bool) -> CalendarEvent {
        CalendarEvent {
            uid: "u".into(),
            summary: "s".into(),
            start,
            end,
            location: None,
            all_day,
            calendar_name: "c".into(),
            calendar_color: None,
        }
    }

    /// `at` moved by `hours` of elapsed time.
    fn plus(at: Timestamp, hours: i64) -> Timestamp {
        at.checked_add(SignedDuration::from_hours(hours)).unwrap()
    }

    /// Build an `EventInstance` from a UID/summary plus explicit instance
    /// bounds — mirrors what libecal's expansion hands the worker.
    fn inst(uid: &str, summary: &str, start: Timestamp, end: Timestamp) -> EventInstance {
        let ical = format!(
            "BEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:{summary}\r\nDTSTART:{}\r\nEND:VEVENT\r\n",
            start.strftime("%Y%m%dT%H%M%SZ"),
        );
        EventInstance {
            ical: ical.into(),
            start_unix: start.as_second(),
            end_unix: end.as_second(),
            all_day: false,
        }
    }

    #[test]
    fn instance_uses_authoritative_times_not_embedded_dtstart() {
        // The instance's embedded DTSTART is the SERIES ORIGIN (2 days ago);
        // the authoritative occurrence is in two days. The CalendarEvent must
        // follow the instance bounds, not the embedded master DTSTART.
        let now = Timestamp::now();
        let series_origin = plus(now, -48);
        let occurrence = plus(now, 48);
        let ical = format!(
            "BEGIN:VEVENT\r\nUID:daily-1\r\nSUMMARY:Standup\r\nDTSTART:{}\r\n\
             RRULE:FREQ=DAILY\r\nEND:VEVENT\r\n",
            series_origin.strftime("%Y%m%dT%H%M%SZ"),
        );
        let instance = EventInstance {
            ical: ical.into(),
            start_unix: occurrence.as_second(),
            end_unix: plus(occurrence, 1).as_second(),
            all_day: false,
        };
        // window_start is now - 1h (simulates a past-covering window)
        let ev = instance_to_calendar_event(
            &instance,
            "test-cal",
            None,
            plus(now, -1),
            0,
            &TimeZone::system(),
        )
        .expect("occurrence is in-window");
        assert_eq!(ev.summary, "Standup");
        assert!(ev.uid.starts_with("daily-1@"), "uid was {}", ev.uid);
        // Within a second of the occurrence start, not the series origin.
        assert!(
            (ev.start.timestamp().as_second() - occurrence.as_second()).abs() <= 1,
            "{} vs {occurrence}",
            ev.start
        );
        assert_eq!(ev.calendar_name, "test-cal");
        // A source with no `[Calendar] Color=` yields no colour — the UI then
        // falls back to its name-hashed palette (#1223 item 1).
        assert_eq!(ev.calendar_color, None);
    }

    /// The source's own colour reaches the event unchanged, and only when the
    /// source has one. Both occurrences of one series carry it, since it is a
    /// property of the source rather than of the instance.
    #[test]
    fn instance_carries_the_sources_colour_when_it_has_one() {
        let now = Timestamp::now();
        let day1 = plus(now, 24);
        let day2 = plus(now, 48);

        let coloured = instance_to_calendar_event(
            &inst("series", "Daily", day1, plus(day1, 1)),
            "cal",
            Some("#ff8800"),
            now,
            0,
            &TimeZone::system(),
        )
        .expect("in-window");
        assert_eq!(coloured.calendar_color.as_deref(), Some("#ff8800"));

        let also_coloured = instance_to_calendar_event(
            &inst("series", "Daily", day2, plus(day2, 1)),
            "cal",
            Some("#ff8800"),
            now,
            1,
            &TimeZone::system(),
        )
        .expect("in-window");
        assert_eq!(also_coloured.calendar_color.as_deref(), Some("#ff8800"));

        // Same instance, colourless source: `None` stays `None` — the whole
        // fallback contract the widget relies on.
        let plain = instance_to_calendar_event(
            &inst("series", "Daily", day1, plus(day1, 1)),
            "cal",
            None,
            now,
            0,
            &TimeZone::system(),
        )
        .expect("in-window");
        assert_eq!(plain.calendar_color, None);
    }

    /// Every event a source yields in one scan carries **that source's**
    /// colour — the fan-out `scan_pass` performs, with the colour read once per
    /// source and threaded onto each instance. Dropping the argument on the way
    /// through was green before this existed (#1223 review, MED-4); the
    /// `base_index` assertion keeps the anon-UID counter honest across sources
    /// at the same time.
    #[test]
    fn every_event_of_a_source_carries_that_sources_colour() {
        let now = Timestamp::now();
        let day1 = plus(now, 24);
        let day2 = plus(now, 48);
        let instances = vec![
            inst("series", "Daily", day1, plus(day1, 1)),
            inst("series", "Daily", day2, plus(day2, 1)),
        ];

        let coloured = source_instances_to_events(
            &instances,
            "Work",
            Some("#ff8800"),
            now,
            0,
            &TimeZone::system(),
        );
        assert_eq!(coloured.len(), 2, "both occurrences are in-window");
        for ev in &coloured {
            assert_eq!(
                ev.calendar_color.as_deref(),
                Some("#ff8800"),
                "every event of a coloured source must carry its colour: {ev:?}"
            );
            assert_eq!(ev.calendar_name, "Work");
        }

        // A source with no `[Calendar] Color=` yields all-`None`, so the widget
        // falls back to its name-hashed palette for the whole calendar.
        let plain = source_instances_to_events(
            &instances,
            "Home",
            None,
            now,
            coloured.len(),
            &TimeZone::system(),
        );
        assert_eq!(plain.len(), 2);
        assert!(
            plain.iter().all(|e| e.calendar_color.is_none()),
            "a colourless source must yield no colours: {plain:?}"
        );

        // Two UID-less components in one scan must not collide on a synthesised
        // UID — the reason `base_index` is threaded in rather than each call
        // counting from zero. Same calendar name on both, so only `base_index`
        // can tell them apart.
        let anon = vec![EventInstance {
            ical: "BEGIN:VEVENT\r\nSUMMARY:Anon\r\nEND:VEVENT\r\n".into(),
            start_unix: day1.as_second(),
            end_unix: plus(day1, 1).as_second(),
            all_day: false,
        }];
        let first = source_instances_to_events(&anon, "Work", None, now, 0, &TimeZone::system());
        let second = source_instances_to_events(&anon, "Work", None, now, 7, &TimeZone::system());
        assert!(
            first[0].uid.starts_with("anon:Work:0@"),
            "uid was {}",
            first[0].uid
        );
        assert_ne!(
            first[0].uid, second[0].uid,
            "a UID-less component must not synthesise the same uid twice in one scan"
        );
    }

    /// Every instance of one pass is read in the zone the pass was handed
    /// ([`fresh_system_zone`]), not in the system zone (#1703 review): an
    /// all-day instance starts at its date's midnight in +03:17, a zone the
    /// test process is not in, and one with no length of its own ends at the
    /// next midnight there. Each instance used to read jiff's system zone
    /// itself, whose process-wide cache another thread can reset between two
    /// of them, so one pass could read two zones. Since #1696 the events also
    /// carry that zone, so they show in it.
    #[test]
    fn every_instance_of_a_pass_is_read_in_the_zone_it_was_handed() {
        let handed = jiff::tz::Offset::from_seconds(3 * 3_600 + 17 * 60)
            .unwrap()
            .to_time_zone();
        let midnight_in = |tz: &TimeZone, day: i8| {
            tz.to_timestamp(date(2026, 7, day).at(0, 0, 0, 0))
                .unwrap()
                .as_second()
        };
        assert_ne!(
            midnight_in(&TimeZone::system(), 22),
            midnight_in(&handed, 22),
            "fixture: the system zone's midnight is another instant"
        );
        // libecal hands a DATE back as that date's midnight UTC.
        let all_day = |day: i8, end_day: i8| EventInstance {
            ical: format!("BEGIN:VEVENT\r\nUID:off-{day}\r\nSUMMARY:Off\r\nEND:VEVENT\r\n").into(),
            start_unix: midnight_in(&TimeZone::UTC, day),
            end_unix: midnight_in(&TimeZone::UTC, end_day),
            all_day: true,
        };
        let events = source_instances_to_events(
            &[all_day(22, 23), all_day(24, 24)],
            "Cal",
            None,
            Timestamp::MIN,
            0,
            &handed,
        );
        let got: Vec<(i64, i64)> = events
            .iter()
            .map(|e| {
                (
                    e.start.timestamp().as_second(),
                    e.end.timestamp().as_second(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (midnight_in(&handed, 22), midnight_in(&handed, 23)),
                (midnight_in(&handed, 24), midnight_in(&handed, 25)),
            ]
        );
        for e in &events {
            assert_eq!(
                (e.start.offset(), e.end.offset()),
                (
                    handed.to_offset(Timestamp::UNIX_EPOCH),
                    handed.to_offset(Timestamp::UNIX_EPOCH)
                ),
                "an event shows in the zone it was read in"
            );
            assert_eq!(e.start.time(), Time::midnight());
        }
    }

    #[test]
    fn instance_recurring_distinct_uids_per_occurrence() {
        // Two occurrences of one series (same UID) must produce DISTINCT
        // CalendarEvent uids so per-row identity holds.
        let now = Timestamp::now();
        let day1 = plus(now, 24);
        let day2 = plus(now, 48);
        let a = instance_to_calendar_event(
            &inst("series", "Daily", day1, plus(day1, 1)),
            "cal",
            None,
            now,
            0,
            &TimeZone::system(),
        )
        .unwrap();
        let b = instance_to_calendar_event(
            &inst("series", "Daily", day2, plus(day2, 1)),
            "cal",
            None,
            now,
            1,
            &TimeZone::system(),
        )
        .unwrap();
        assert_ne!(a.uid, b.uid);
    }

    #[test]
    fn instance_skips_cancelled() {
        let now = Timestamp::now();
        let start = plus(now, 24);
        let ical = format!(
            "BEGIN:VEVENT\r\nUID:cx\r\nSUMMARY:Off\r\nSTATUS:CANCELLED\r\nDTSTART:{}\r\nEND:VEVENT\r\n",
            start.strftime("%Y%m%dT%H%M%SZ"),
        );
        let instance = EventInstance {
            ical: ical.into(),
            start_unix: start.as_second(),
            end_unix: plus(start, 1).as_second(),
            all_day: false,
        };
        assert!(
            instance_to_calendar_event(&instance, "cal", None, now, 0, &TimeZone::system())
                .is_none()
        );
    }

    #[test]
    fn instance_past_event_kept_when_window_covers_it() {
        // An occurrence that ended before `now` is KEPT when window_start is
        // set to a past time (i.e. the viewed-month window covers the past).
        // This is the #100 fix: past events in the viewed month must be kept.
        let now = Timestamp::now();
        let start = plus(now, -48);
        let end = plus(start, 1);
        // window_start is 3 days ago — the event falls inside the window.
        let window_start = plus(now, -72);
        let ev = instance_to_calendar_event(
            &inst("past-visible", "Old", start, end),
            "cal",
            None,
            window_start,
            0,
            &TimeZone::system(),
        );
        assert!(
            ev.is_some(),
            "past event inside viewed-month window must be kept"
        );
    }

    #[test]
    fn instance_past_event_dropped_when_before_window() {
        // An event that ended before window_start is always dropped.
        // In a forward-only window (window_start == now), this is the same
        // behaviour as before — the eds-nixos-test probe path is unaffected.
        let now = Timestamp::now();
        let start = plus(now, -5 * 24);
        let end = plus(start, 1);
        // window_start == now: event ended 5 days before the window start.
        assert!(
            instance_to_calendar_event(
                &inst("past", "Old", start, end),
                "cal",
                None,
                now,
                0,
                &TimeZone::system()
            )
            .is_none(),
            "event before window_start must be dropped"
        );
    }

    #[test]
    fn instance_keeps_ongoing_multiday() {
        // Started in the past but still running ⇒ kept (the "hasn't ended"
        // half of the window check).
        let now = Timestamp::now();
        let start = plus(now, -24);
        let end = plus(now, 24);
        let ev = instance_to_calendar_event(
            &inst("ongoing", "Trip", start, end),
            "cal",
            None,
            now,
            0,
            &TimeZone::system(),
        )
        .expect("still running");
        assert_eq!(ev.summary, "Trip");
    }

    #[test]
    fn instance_zero_length_gets_fabricated_end() {
        // libecal can hand back end == start for a DATE-TIME with no DTEND.
        let now = Timestamp::now();
        let start = plus(now, 24);
        let ev = instance_to_calendar_event(
            &inst("z", "Ping", start, start),
            "cal",
            None,
            now,
            0,
            &TimeZone::system(),
        )
        .expect("in-window");
        assert_eq!(
            ev.start.timestamp().duration_until(ev.end.timestamp()),
            SignedDuration::from_hours(1)
        );
    }

    #[test]
    fn instance_all_day_anchors_local_midnight() {
        let now = Timestamp::now();
        let date = plus(now, 24).to_zoned_datetime(TimeZone::system()).date();
        let midnight_utc = jiff::tz::Offset::UTC
            .to_timestamp(date.to_datetime(Time::midnight()))
            .unwrap();
        let instance = EventInstance {
            ical: format!(
                "BEGIN:VEVENT\r\nUID:ad\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:{}\r\nEND:VEVENT\r\n",
                date.strftime("%Y%m%d"),
            )
            .into(),
            start_unix: midnight_utc.as_second(),
            end_unix: midnight_utc.as_second(),
            all_day: true,
        };
        let ev = instance_to_calendar_event(&instance, "cal", None, now, 0, &TimeZone::system())
            .expect("in-window");
        assert!(ev.all_day);
        assert_eq!(ev.start.time(), Time::midnight());
        assert_eq!(ev.start.date(), date);
    }

    /// libecal hands a DATE back as that day's midnight UTC, and jiff's range
    /// ends at 9999-12-30T22:00Z (#1703 re-review): an all-day event on
    /// 9999-12-31 starts past the end, and one on 9999-12-30 ends past it, so
    /// both are dropped, while one on 9999-12-29 is kept. chrono's range held
    /// all three until #1694; the doc at [`unix_to_zone`] says so.
    #[test]
    fn an_all_day_event_on_either_of_the_last_two_days_is_dropped() {
        // Midnight UTC of a December 9999 day, counted without a `Timestamp`,
        // which cannot hold the last one.
        let midnight = |day: i8| {
            date(9999, 12, day)
                .duration_since(date(1970, 1, 1))
                .as_secs()
        };
        let all_day = |day: i8| EventInstance {
            ical: format!("BEGIN:VEVENT\r\nUID:end-{day}\r\nSUMMARY:End\r\nEND:VEVENT\r\n").into(),
            start_unix: midnight(day),
            end_unix: midnight(day) + 86_400,
            all_day: true,
        };
        let kept: Vec<Date> = [29, 30, 31]
            .into_iter()
            .filter_map(|day| {
                instance_to_calendar_event(
                    &all_day(day),
                    "cal",
                    None,
                    Timestamp::MIN,
                    0,
                    &TimeZone::UTC,
                )
            })
            .map(|ev| ev.start.date())
            .collect();
        assert_eq!(kept, [date(9999, 12, 29)]);
        assert!(
            Timestamp::from_second(midnight(30)).is_ok(),
            "fixture: the 30th's start is inside the range, only its end is past it"
        );
    }

    #[test]
    fn parse_event_meta_extracts_fields() {
        let ical = "BEGIN:VEVENT\r\nUID:m1\r\nSUMMARY: Lunch \r\nLOCATION: Cafe \r\nEND:VEVENT\r\n";
        let meta = parse_event_meta(ical);
        assert_eq!(meta.uid.as_deref(), Some("m1"));
        assert_eq!(meta.summary.as_deref(), Some("Lunch"));
        assert_eq!(meta.location.as_deref(), Some("Cafe"));
        assert!(!meta.cancelled);
    }

    #[test]
    fn parse_event_meta_handles_bare_vevent_and_missing_fields() {
        // Bare VEVENT (no VCALENDAR wrapper) with no SUMMARY/LOCATION.
        let meta = parse_event_meta("BEGIN:VEVENT\r\nUID:bare\r\nEND:VEVENT\r\n");
        assert_eq!(meta.uid.as_deref(), Some("bare"));
        assert!(meta.summary.is_none());
        assert!(meta.location.is_none());
    }

    #[test]
    fn instance_missing_summary_falls_back_to_no_title() {
        let now = Timestamp::now();
        let start = plus(now, 24);
        let instance = EventInstance {
            ical: "BEGIN:VEVENT\r\nUID:nt\r\nEND:VEVENT\r\n".into(),
            start_unix: start.as_second(),
            end_unix: plus(start, 1).as_second(),
            all_day: false,
        };
        let ev = instance_to_calendar_event(&instance, "cal", None, now, 0, &TimeZone::system())
            .unwrap();
        assert_eq!(ev.summary, "(no title)");
    }

    /// Local wall-clock `h:00` on `date`. Dates, not elapsed time: adding
    /// 24 hours to a local time is wrong across a DST transition (the
    /// wall-clock time shifts by an hour).
    fn local_at(date: Date, h: i8) -> ZonedDateTime {
        TimeZone::system()
            .to_ambiguous_zoned_datetime(date.at(h, 0, 0, 0))
            .compatible()
            .unwrap()
    }

    /// `date` plus `days` calendar days.
    fn days_after(date: Date, days: i64) -> Date {
        date.checked_add(SignedDuration::from_hours(24 * days))
            .unwrap()
    }

    /// The 2026 EU transitions, plus an ordinary day for contrast. On the
    /// fall-back day local midnight + 24 h is 23:00 the *same* date, which
    /// is what this suite's fixture used to build "tomorrow" from.
    const DAYS: [(i16, i8, i8); 3] = [(2026, 3, 29), (2026, 10, 25), (2026, 6, 10)];

    #[test]
    fn format_when_all_day() {
        for (y, m, d) in DAYS {
            let today = date(y, m, d);
            let tomorrow = today.tomorrow().unwrap();
            let start = local_at(tomorrow, 0);
            let end = local_at(tomorrow.tomorrow().unwrap(), 0);
            let s = format_when_on(&ev_at(start, end, true), today);
            assert_eq!(s, "All day, Tomorrow", "today = {today}");
        }
    }

    #[test]
    fn format_when_all_day_today() {
        for (y, m, d) in DAYS {
            let today = date(y, m, d);
            let start = local_at(today, 0);
            let end = local_at(today.tomorrow().unwrap(), 0);
            let s = format_when_on(&ev_at(start, end, true), today);
            assert_eq!(s, "All day, Today", "today = {today}");
        }
    }

    #[test]
    fn format_when_today_timed() {
        for (y, m, d) in DAYS {
            let today = date(y, m, d);
            let event = ev_at(local_at(today, 14), local_at(today, 15), false);
            let s = format_when_on(&event, today);
            assert!(s.starts_with("Today"), "got {s}");
            assert!(s.contains("14:00"), "got {s}");
            assert!(s.contains("15:00"), "got {s}");
        }
    }

    #[test]
    fn format_when_multi_day_timed() {
        // Sat 09:00 -> Mon 17:00 must show both endpoints.
        for (y, m, d) in DAYS {
            let today = date(y, m, d);
            let start = local_at(days_after(today, 2), 9);
            let end = local_at(days_after(today, 4), 17);
            let s = format_when_on(&ev_at(start, end, false), today);
            assert!(s.contains("09:00"), "got {s}");
            assert!(s.contains("17:00"), "got {s}");
            assert!(s.contains('\u{2192}'), "expected arrow in {s}");
        }
    }

    #[test]
    fn format_when_multi_day_all_day() {
        for (y, m, d) in DAYS {
            let today = date(y, m, d);
            let start = local_at(days_after(today, 1), 0);
            // 3-day span: DTEND is exclusive => start + 3 calendar days.
            let end = local_at(days_after(today, 4), 0);
            let s = format_when_on(&ev_at(start, end, true), today);
            assert!(s.starts_with("All day, Tomorrow"), "got {s}");
            assert!(s.contains('\u{2192}'), "expected arrow in {s}");
        }
    }

    /// **The byte-identity pin (#1696).** Every label shape [`format_when`]
    /// produces, as literals the chrono version wrote for these events on
    /// `main` before the port (recorded under `TZ` = the same POSIX
    /// CET/CEST rule these are built in): all-day one day, a span, today, a
    /// far day and a past span; timed today, a zero-length one, a span, one
    /// across a year end, one in the fall-back fold (02:30 CEST, the first
    /// occurrence) and one across midnight. A changed `%H:%M`, a swapped
    /// weekday or month table, a lost en dash or arrow, or a "today" read in
    /// another place reddens a row.
    #[test]
    fn format_when_matches_the_chrono_labels_literally() {
        let cet = TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let at = |y: i16, m: i8, d: i8, h: i8, mi: i8| {
            cet.to_ambiguous_zoned_datetime(date(y, m, d).at(h, mi, 0, 0))
                .earlier()
                .unwrap()
        };
        let today = date(2026, 7, 22);
        for (start, end, all_day, want) in [
            (
                at(2026, 7, 23, 0, 0),
                at(2026, 7, 24, 0, 0),
                true,
                "All day, Tomorrow",
            ),
            (
                at(2026, 7, 23, 0, 0),
                at(2026, 7, 26, 0, 0),
                true,
                "All day, Tomorrow \u{2192} Sat 25 Jul",
            ),
            (
                at(2026, 7, 22, 0, 0),
                at(2026, 7, 23, 0, 0),
                true,
                "All day, Today",
            ),
            (
                at(2026, 8, 5, 0, 0),
                at(2026, 8, 6, 0, 0),
                true,
                "All day, Wed 5 Aug",
            ),
            (
                at(2026, 7, 18, 0, 0),
                at(2026, 7, 21, 0, 0),
                true,
                "All day, Sat 18 Jul \u{2192} Mon 20 Jul",
            ),
            (
                at(2026, 7, 22, 14, 0),
                at(2026, 7, 22, 15, 30),
                false,
                "Today 14:00\u{2013}15:30",
            ),
            (
                at(2026, 7, 23, 9, 5),
                at(2026, 7, 23, 9, 5),
                false,
                "Tomorrow 09:05\u{2013}09:05",
            ),
            (
                at(2026, 7, 25, 9, 0),
                at(2026, 7, 27, 17, 0),
                false,
                "Sat 25 Jul 09:00 \u{2192} Mon 27 Jul 17:00",
            ),
            (
                at(2026, 12, 31, 22, 0),
                at(2027, 1, 1, 2, 0),
                false,
                "Thu 31 Dec 22:00 \u{2192} Fri 1 Jan 02:00",
            ),
            (
                at(2026, 10, 25, 2, 30),
                at(2026, 10, 25, 3, 30),
                false,
                "Sun 25 Oct 02:30\u{2013}03:30",
            ),
            (
                at(2026, 7, 20, 23, 59),
                at(2026, 7, 21, 0, 1),
                false,
                "Mon 20 Jul 23:59 \u{2192} Tue 21 Jul 00:01",
            ),
        ] {
            assert_eq!(
                format_when_on(&ev_at(start.clone(), end, all_day), today),
                want,
                "{start}"
            );
        }
    }

    /// `%H:%M` for every minute of a day, against a hand-built `HH:MM`: the
    /// one format string the timed labels carry, checked where it could
    /// drift (a 12-hour clock, a dropped pad, seconds).
    #[test]
    fn format_when_writes_every_minute_as_hh_mm() {
        let today = date(2026, 7, 22);
        for minute in 0..24 * 60 {
            let (h, m) = (minute / 60, minute % 60);
            let at = TimeZone::UTC
                .to_zoned_datetime(today.at(
                    i8::try_from(h).unwrap(),
                    i8::try_from(m).unwrap(),
                    59,
                    999_999_999,
                ))
                .unwrap();
            assert_eq!(
                format_when_on(&ev_at(at.clone(), at, false), today),
                format!("Today {h:02}:{m:02}\u{2013}{h:02}:{m:02}")
            );
        }
    }

    #[test]
    fn next_day_start_is_the_next_calendar_date() {
        // Only bites when the host zone observes DST (e.g. Europe/Berlin);
        // under UTC it still pins the contract.
        let system = TimeZone::system();
        for (y, m, d) in DAYS {
            let today = date(y, m, d);
            let next = next_day_start(&local_midnight(today, &system));
            assert_eq!(next.date(), today.tomorrow().unwrap());
            assert_eq!(next.time(), Time::midnight());
        }
    }

    #[test]
    fn all_day_instance_without_end_spans_one_calendar_day() {
        // libecal can hand back end == start; the fabricated end must be the
        // next local midnight even when that day is 23 or 25 hours long.
        for (y, m, d) in DAYS {
            let day = date(y, m, d);
            let ts = jiff::tz::Offset::UTC
                .to_timestamp(day.to_datetime(Time::midnight()))
                .unwrap()
                .as_second();
            let instance = EventInstance {
                ical: "BEGIN:VEVENT\r\nUID:x\r\nSUMMARY:s\r\nEND:VEVENT\r\n".into(),
                start_unix: ts,
                end_unix: ts,
                all_day: true,
            };
            let before = plus(local_at(day, 0).timestamp(), -24);
            let ev =
                instance_to_calendar_event(&instance, "c", None, before, 0, &TimeZone::system())
                    .expect("event kept");
            assert_eq!(ev.end.date(), day.tomorrow().unwrap());
        }
    }
}

/// #1554: where a day starts when the zone skips or doubles its 00:00, against
/// real IANA rules from the host tzdb (jiff reads `TZDIR`, else the standard
/// zoneinfo directories) and, for Havana's 2026, a POSIX rule no tzdb release
/// can change. An explicit zone is what makes these bite on a UTC CI host; the
/// process-wide `TZ` cannot be set per test without racing the parallel suite
/// (#1472).
///
/// A test that needs a tzdb zone skips with a line where there is none, and
/// fails instead under `TROLLSHELL_REQUIRE_TZDATA=1`, which the test checks
/// set (#1595), so a skip there cannot pass for a run.
#[cfg(test)]
pub(crate) mod local_midnight_tests {
    use super::*;
    use jiff::civil::Date;
    use jiff::tz::{AmbiguousOffset, TimeZone};
    use jiff::{SignedDuration, Timestamp};

    /// America/Havana under the rules it kept until tzdb 2026: CST (−05:00)
    /// and CDT (−04:00), springing forward at 00:00 on the second Sunday of
    /// March and falling back at 01:00 CDT on the first Sunday of November.
    /// So 2026-03-08 skips 00:00 and 2026-11-01 has it twice. tzdb 2026
    /// dropped Havana's 2026 fall-back, so the IANA zone no longer has that
    /// doubled midnight (#1685); as a POSIX rule the fixture is the rule these
    /// tests are about, whatever tzdb the host has.
    pub(crate) const HAVANA_RULE: &str = "CST5CDT,M3.2.0/0,M11.1.0/1";

    /// [`HAVANA_RULE`] as a zone.
    pub(crate) fn havana() -> TimeZone {
        TimeZone::posix(HAVANA_RULE).expect("a POSIX TZ string")
    }

    /// The host tzdb's zone `name`, or `None` with a skip line where jiff
    /// finds no zoneinfo. Under `TROLLSHELL_REQUIRE_TZDATA=1` (the test
    /// checks, #1595) that is a failure naming `TZDIR` instead, on the
    /// `TROLLSHELL_REQUIRE_GL` precedent: a skip reads as a pass.
    pub(crate) fn tzdb_zone_or_skip(name: &str) -> Option<TimeZone> {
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

    /// [`tzdb_zone_or_skip`] for several zones at once: all of them, or `None`.
    pub(crate) fn tzdb_zones_or_skip<const N: usize>(names: [&str; N]) -> Option<[TimeZone; N]> {
        let zones: Vec<TimeZone> = names
            .iter()
            .map(|name| tzdb_zone_or_skip(name))
            .collect::<Option<_>>()?;
        zones.try_into().ok()
    }

    pub(crate) fn ymd(y: i16, m: i8, d: i8) -> Date {
        Date::new(y, m, d).unwrap()
    }

    /// The instant `y-m-d h:00` UTC.
    pub(crate) fn utc(y: i16, m: i8, d: i8, h: i8) -> Timestamp {
        jiff::tz::Offset::UTC
            .to_timestamp(ymd(y, m, d).at(h, 0, 0, 0))
            .unwrap()
    }

    /// The day after a fall-back at 24:00 starts at its own 00:00, not at the
    /// transition (#1577 review). chrono's Unix `Local` reported a fold at
    /// that 00:00, whose earlier side is the transition instant, which reads
    /// 23:00 the day before; this ran on a model of that `Local` until #1694.
    /// jiff answers from the zone's own transitions, so the model went, and
    /// the case runs on the real rule instead: Santiago's POSIX string, where
    /// Saturday 2026-04-04 24:00 −03 (2026-04-05T03:00Z) becomes 23:00 −04, so
    /// Sunday 00:00 happens once, at 04:00Z.
    #[test]
    fn a_fall_back_at_24_00_starts_the_next_day_at_its_own_midnight() {
        let zone = TimeZone::posix("CLT4CLST,M9.1.6/24,M4.1.6/24").unwrap();
        let day = ymd(2026, 4, 5);
        let midnight = day.to_datetime(jiff::civil::Time::midnight());
        assert!(
            matches!(
                zone.to_ambiguous_timestamp(midnight).offset(),
                AmbiguousOffset::Unambiguous { .. }
            ),
            "fixture: 00:00 on the day after the fall-back happens once"
        );
        assert_eq!(
            utc(2026, 4, 5, 3)
                .to_zoned_datetime(zone.clone())
                .datetime(),
            ymd(2026, 4, 4).at(23, 0, 0, 0),
            "fixture: the transition reads 23:00 the day before"
        );
        assert_eq!(
            utc(2026, 4, 5, 3)
                .checked_sub(SignedDuration::from_secs(1))
                .unwrap()
                .to_zoned_datetime(zone.clone())
                .datetime(),
            ymd(2026, 4, 4).at(23, 59, 59, 0),
            "fixture: and a second before it reads 23:59:59, so the fold ends at 00:00"
        );

        let start = local_midnight(day, &zone);
        assert_eq!(start.timestamp(), utc(2026, 4, 5, 4));
        assert_first_instant_of(&start, day, "Santiago's fall-back at 24:00");
        // The sites that go through it.
        assert_eq!(
            next_day_start(&local_midnight(ymd(2026, 4, 4), &zone)).timestamp(),
            utc(2026, 4, 5, 4)
        );
        let at = utc(2026, 4, 5, 0).as_second();
        assert_eq!(
            unix_to_zone(at, true, &zone).map(|t| t.timestamp()),
            Some(utc(2026, 4, 5, 4))
        );
        // Viewing May, whose grid starts on Monday 2026-04-27, the scan
        // reaches back to today.
        let now = utc(2026, 4, 5, 19).to_zoned_datetime(zone.clone());
        let (scan_start, _) = scan_window(&now, Some((2026, 5)));
        assert_eq!(scan_start, utc(2026, 4, 5, 4));
    }

    /// One midnight gap per zone #1554 names, each checked against the zone's
    /// own data by the first assertion of the test below: the IANA name for
    /// the tzdb ones, `None` for Havana's [`HAVANA_RULE`].
    const MIDNIGHT_GAPS: [(&str, (i16, i8, i8)); 5] = [
        // Brazil's last spring-forward; Brazil dropped DST in 2019.
        ("America/Sao_Paulo", (2018, 11, 4)),
        ("Havana", (2026, 3, 8)),
        ("Asia/Beirut", (2026, 3, 29)),
        // Paraguay's last; it has been on permanent -03 since 2024-10-15.
        ("America/Asuncion", (2024, 10, 6)),
        ("America/Santiago", (2026, 9, 6)),
    ];

    /// `start` is the first instant of `day` in `start`'s zone: it reads `day`
    /// or later, and one second earlier still reads an earlier day.
    fn assert_first_instant_of(start: &jiff::ZonedDateTime, day: Date, what: &str) {
        let midnight = day.to_datetime(jiff::civil::Time::midnight());
        assert!(
            start.datetime() >= midnight,
            "{what} {day}: the start reads {}, before the day",
            start.datetime()
        );
        let before = start
            .timestamp()
            .checked_sub(SignedDuration::from_secs(1))
            .unwrap()
            .to_zoned_datetime(start.time_zone().clone());
        assert!(
            before.datetime() < midnight,
            "{what} {day}: one second before the start already reads {}, so the day began earlier",
            before.datetime()
        );
    }

    #[test]
    fn a_skipped_midnight_starts_the_day_at_the_transition() {
        for (name, (y, m, d)) in MIDNIGHT_GAPS {
            let tz = if name == "Havana" {
                havana()
            } else {
                let Some(tz) = tzdb_zone_or_skip(name) else {
                    continue;
                };
                tz
            };
            let day = ymd(y, m, d);
            assert!(
                matches!(
                    tz.to_ambiguous_timestamp(day.to_datetime(jiff::civil::Time::midnight()))
                        .offset(),
                    AmbiguousOffset::Gap { .. }
                ),
                "{name} {day}: 00:00 must fall in a gap for this case to test anything"
            );
            let start = local_midnight(day, &tz);
            // A one-hour gap at midnight: the day's first instant reads 01:00.
            assert_eq!(start.datetime(), day.at(1, 0, 0, 0), "{name} {day}");
            assert_first_instant_of(&start, day, name);
        }
    }

    #[test]
    fn a_doubled_midnight_starts_the_day_at_the_earlier_one() {
        // Havana falls back from 01:00 CDT to 00:00 CST on 2026-11-01, so
        // 00:00 happens at 04:00Z (CDT) and again at 05:00Z (CST).
        let havana = havana();
        let day = ymd(2026, 11, 1);
        let midnight =
            havana.to_ambiguous_timestamp(day.to_datetime(jiff::civil::Time::midnight()));
        assert!(
            matches!(midnight.offset(), AmbiguousOffset::Fold { .. }),
            "Havana's 2026-11-01 00:00 must be a fold for this case to test anything"
        );
        assert_eq!(
            midnight.later().unwrap(),
            utc(2026, 11, 1, 5),
            "fixture: the fold's later midnight is the one a wrong pick would take"
        );
        assert_eq!(
            local_midnight(day, &havana).timestamp(),
            utc(2026, 11, 1, 4)
        );
    }

    #[test]
    fn an_ordinary_midnight_is_local_00_00() {
        let day = ymd(2026, 6, 10);
        // Havana's POSIX rule is on -04 in June.
        assert_eq!(
            local_midnight(day, &havana()).timestamp(),
            utc(2026, 6, 10, 4)
        );
        assert_eq!(
            local_midnight(day, &TimeZone::UTC).timestamp(),
            utc(2026, 6, 10, 0)
        );
        let ist = jiff::tz::Offset::from_seconds(5 * 3600 + 1800)
            .unwrap()
            .to_time_zone();
        assert_eq!(
            local_midnight(day, &ist).timestamp(),
            utc(2026, 6, 9, 18)
                .checked_add(SignedDuration::from_mins(30))
                .unwrap()
        );
        // The tzdb row last, so a host without zoneinfo still runs the
        // hermetic ones above (#1703 review). Santiago is on -04 in June too.
        let Some(santiago) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        assert_eq!(
            local_midnight(day, &santiago).timestamp(),
            utc(2026, 6, 10, 4)
        );
    }

    #[test]
    fn a_skipped_day_holds_nothing() {
        // Samoa skipped 2011-12-30 entirely: 2011-12-29 24:00 (-10) became
        // 2011-12-31 00:00 (+14) at 2011-12-30 10:00Z.
        let Some(apia) = tzdb_zone_or_skip("Pacific/Apia") else {
            return;
        };
        let skipped = local_midnight(ymd(2011, 12, 30), &apia);
        assert_eq!(skipped.timestamp(), utc(2011, 12, 30, 10));
        assert_eq!(skipped, local_midnight(ymd(2011, 12, 31), &apia));
        assert_first_instant_of(&skipped, ymd(2011, 12, 30), "Pacific/Apia");
    }

    /// The definition itself, for every day of three years, in zones with a
    /// midnight gap, a midnight fold, a gap and a fold away from midnight and
    /// a 30-minute shift, and in the POSIX rules the re-exec tests read
    /// production's system zone through (whose answers come from the rule,
    /// not a transition table). Until #1694 each tzdb zone also ran in the
    /// fold order of chrono's Unix `Local`, which no longer has a part here.
    #[test]
    fn every_day_starts_at_its_first_instant() {
        fn sweep(tz: &TimeZone, what: &str) {
            let mut day = ymd(2024, 1, 1);
            while day < ymd(2027, 1, 1) {
                assert_first_instant_of(&local_midnight(day, tz), day, what);
                day = day.tomorrow().unwrap();
            }
        }
        sweep(&havana(), HAVANA_RULE);
        for rule in [
            "CLT4CLST,M9.1.6/24,M4.1.6/24",
            "EET-2EEST,M4.5.5/0,M10.5.4/24",
            "EET-2EEST,M3.5.0/0,M10.5.0/0",
        ] {
            sweep(&TimeZone::posix(rule).unwrap(), rule);
        }
        for name in [
            "America/Santiago",
            "America/Havana",
            "Asia/Beirut",
            "America/Asuncion",
            "Europe/Berlin",
            "Australia/Lord_Howe",
        ] {
            if let Some(tz) = tzdb_zone_or_skip(name) {
                sweep(&tz, name);
            }
        }
    }

    /// The definition again, on the day of every transition from 1900 to
    /// 2100 in every zone of the host tzdb, and the days either side of it
    /// (read on both the old and the new offset): every midnight gap and fold
    /// the tzdb has, including the historical ones no other test here names.
    /// Skipped where there is no zoneinfo, or failed under
    /// `TROLLSHELL_REQUIRE_TZDATA=1`.
    #[test]
    fn every_day_around_every_transition_in_the_tzdb_starts_at_its_first_instant() {
        use std::collections::BTreeSet;
        use std::sync::Mutex;

        if tzdb_zone_or_skip("Europe/Berlin").is_none() {
            return;
        }
        let zones: Vec<(String, TimeZone)> = jiff::tz::db()
            .available()
            .filter_map(|name| {
                let tz = TimeZone::get(name.as_str()).ok()?;
                Some((name.as_str().to_string(), tz))
            })
            .collect();
        let count = zones.len();
        let (from, to) = (utc(1900, 1, 1, 0), utc(2100, 1, 1, 0));
        let work = Mutex::new(zones);
        let tally = Mutex::new((0_usize, 0_usize, 0_usize, Vec::<String>::new()));
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let next = work.lock().unwrap().pop();
                        let Some((name, tz)) = next else {
                            return;
                        };
                        let mut days = BTreeSet::new();
                        for transition in tz.following(from) {
                            let at = transition.timestamp();
                            if at >= to {
                                break;
                            }
                            let before = at.checked_sub(SignedDuration::from_secs(1)).unwrap();
                            for side in [before, at] {
                                let day = side.to_zoned_datetime(tz.clone()).date();
                                days.extend([day.yesterday().ok(), Some(day), day.tomorrow().ok()]);
                            }
                        }
                        let (mut checked, mut gaps, mut folds, mut bad) = (0, 0, 0, Vec::new());
                        for day in days.into_iter().flatten() {
                            let midnight = day.to_datetime(jiff::civil::Time::midnight());
                            match tz.to_ambiguous_timestamp(midnight).offset() {
                                AmbiguousOffset::Gap { .. } => gaps += 1,
                                AmbiguousOffset::Fold { .. } => folds += 1,
                                AmbiguousOffset::Unambiguous { .. } => {}
                            }
                            let start = local_midnight(day, &tz);
                            let one_before = start
                                .timestamp()
                                .checked_sub(SignedDuration::from_secs(1))
                                .unwrap()
                                .to_zoned_datetime(tz.clone());
                            checked += 1;
                            if start.datetime() < midnight || one_before.datetime() >= midnight {
                                bad.push(format!(
                                    "{name} {day}: starts at {} (reads {}), a second before reads {}",
                                    start.timestamp(),
                                    start.datetime(),
                                    one_before.datetime()
                                ));
                            }
                        }
                        let mut tally = tally.lock().unwrap();
                        tally.0 += checked;
                        tally.1 += gaps;
                        tally.2 += folds;
                        tally.3.extend(bad);
                    }
                });
            }
        });
        let (checked, gaps, folds, bad) = tally.into_inner().unwrap();
        eprintln!(
            "{count} tzdb zones: {checked} days, {gaps} with 00:00 in a gap, {folds} with it in a fold"
        );
        assert!(
            bad.is_empty(),
            "{} days do not start at their first instant, e.g.:\n{}",
            bad.len(),
            bad.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
        );
        assert!(count > 300, "the host tzdb lists only {count} zones");
        assert!(
            gaps > 100 && folds > 100,
            "the sweep must reach midnight gaps and folds: {gaps} and {folds}"
        );
    }

    /// Never a panic, even where the day's start is past the end of jiff's
    /// range: there the answer is the nearest instant jiff has.
    #[test]
    fn local_midnight_is_total_at_the_ends_of_the_calendar() {
        let mut zones = vec![
            TimeZone::UTC,
            jiff::tz::Offset::from_seconds(86_399)
                .unwrap()
                .to_time_zone(),
            jiff::tz::Offset::from_seconds(-86_399)
                .unwrap()
                .to_time_zone(),
            jiff::tz::Offset::MAX.to_time_zone(),
            jiff::tz::Offset::MIN.to_time_zone(),
            havana(),
        ];
        if let Some(more) = tzdb_zones_or_skip(["America/Santiago", "Asia/Tokyo"]) {
            zones.extend(more);
        }
        for tz in &zones {
            let _ = local_midnight(Date::MIN, tz);
            let _ = local_midnight(Date::MAX, tz);
        }
        // In UTC neither end day starts inside jiff's range (which leaves
        // room for every offset): the nearest instants it has.
        assert_eq!(
            local_midnight(Date::MIN, &TimeZone::UTC).timestamp(),
            Timestamp::MIN
        );
        assert_eq!(
            local_midnight(Date::MAX, &TimeZone::UTC).timestamp(),
            Timestamp::MAX
        );
    }

    /// jiff's `StartOfDayInGap`, which POSIX rules build at both ends of its
    /// range (#1703 re-review), answers the nearest instant jiff has, as a
    /// day starting past either end does. At the start, a −02:00 zone that
    /// springs forward at 23:59 on 1 January skips −9999-01-02's midnight, and
    /// the transition (01:59Z) is a second before `Timestamp::MIN`: the day's
    /// first instant jiff has is `MIN` itself, which reads 00:59:59 that day.
    /// The `compatible` reading this used to answer is 02:00Z, which reads
    /// 01:00, a second later. At the end, a −10:00 zone skipping
    /// 9999-12-31's midnight has its transition at 10:00Z, past
    /// `Timestamp::MAX`, and so does that midnight's every reading: `MAX`.
    #[test]
    fn a_skipped_midnight_at_either_end_of_the_range_starts_at_the_nearest_instant() {
        let start = TimeZone::posix("<-02>2<-01>,J1/23:59,J300/0").unwrap();
        let day = ymd(-9999, 1, 2);
        assert!(
            matches!(
                start
                    .to_ambiguous_timestamp(day.to_datetime(jiff::civil::Time::midnight()))
                    .offset(),
                AmbiguousOffset::Gap { .. }
            ),
            "fixture: the day's midnight is skipped"
        );
        assert!(
            day.to_zoned_datetime(start.clone()).is_err(),
            "fixture: jiff finds no start of that day"
        );
        let first = local_midnight(day, &start);
        assert_eq!(first.timestamp(), Timestamp::MIN);
        assert_eq!(
            first.date(),
            day,
            "the first instant jiff has reads the day"
        );

        let end = TimeZone::posix("<-10>10<-09>,J365/0,J1/0").unwrap();
        let day = ymd(9999, 12, 31);
        assert!(
            day.to_zoned_datetime(end.clone()).is_err(),
            "fixture: jiff finds no start of that day"
        );
        assert_eq!(local_midnight(day, &end).timestamp(), Timestamp::MAX);
    }

    #[test]
    fn next_day_start_lands_on_the_next_days_first_instant() {
        // Into a doubled midnight.
        assert_eq!(
            next_day_start(&local_midnight(ymd(2026, 10, 31), &havana())).timestamp(),
            utc(2026, 11, 1, 4)
        );
        // The last day has no next one: 24 hours on.
        let last = local_midnight(Date::MAX, &TimeZone::UTC);
        assert_eq!(
            next_day_start(&last).timestamp(),
            last.timestamp()
                .checked_add(SignedDuration::from_hours(24))
                .unwrap_or(last.timestamp())
        );
        // The tzdb rows last, so a host without zoneinfo still runs the
        // hermetic ones above (#1703 review).
        let Some(santiago) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        // Out of a day that began at 01:00 because its midnight was skipped:
        // the next day still starts at its own 00:00, not at 01:00.
        let gap_day = local_midnight(ymd(2026, 9, 6), &santiago);
        let next = next_day_start(&gap_day);
        assert_eq!(
            next.datetime(),
            ymd(2026, 9, 7).to_datetime(jiff::civil::Time::midnight())
        );
        // Into a skipped midnight.
        assert_eq!(
            next_day_start(&local_midnight(ymd(2026, 9, 5), &santiago)).timestamp(),
            utc(2026, 9, 6, 4)
        );
    }

    #[test]
    fn an_all_day_instance_on_a_skipped_or_doubled_midnight_is_kept() {
        let Some(santiago) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        // libecal hands a DATE back as that date's midnight UTC.
        let at = |day: Date| {
            jiff::tz::Offset::UTC
                .to_timestamp(day.to_datetime(jiff::civil::Time::midnight()))
                .unwrap()
                .as_second()
        };
        assert_eq!(
            unix_to_zone(at(ymd(2026, 9, 6)), true, &santiago).map(|t| t.timestamp()),
            Some(utc(2026, 9, 6, 4))
        );
        assert_eq!(
            unix_to_zone(at(ymd(2026, 11, 1)), true, &havana()).map(|t| t.timestamp()),
            Some(utc(2026, 11, 1, 4))
        );
        // A timed instant is the instant, whatever the day.
        let t = utc(2026, 9, 6, 4).as_second() - 1;
        assert_eq!(
            unix_to_zone(t, false, &santiago).map(|t| t.timestamp().as_second()),
            Some(t)
        );
    }

    #[test]
    fn the_scan_window_starts_a_skipped_midnight_at_the_transition() {
        let Some(santiago) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        // Sunday 2026-09-06 skips 00:00 in Santiago. Viewing October, whose
        // grid starts on Monday 2026-09-28, the scan reaches back to today.
        let now = utc(2026, 9, 6, 18).to_zoned_datetime(santiago);
        let (start, _) = scan_window(&now, Some((2026, 10)));
        assert_eq!(start, utc(2026, 9, 6, 4));
    }

    #[test]
    fn the_scan_window_starts_a_doubled_midnight_at_the_earlier_one() {
        // Sunday 2026-11-01 has 00:00 twice in Havana. Viewing December, whose
        // grid starts on Monday 2026-11-30, the scan reaches back to today.
        let now = utc(2026, 11, 1, 20).to_zoned_datetime(havana());
        let (start, _) = scan_window(&now, Some((2026, 12)));
        assert_eq!(start, utc(2026, 11, 1, 4));
    }

    #[test]
    fn the_scan_window_spans_the_viewed_grid_and_the_forward_window() {
        let Some(santiago) = tzdb_zone_or_skip("America/Santiago") else {
            return;
        };
        // June 2026 starts on a Monday, so its grid is 06-01 .. 07-14 (43 days).
        let now = utc(2026, 6, 10, 16).to_zoned_datetime(santiago);
        let (start, end) = scan_window(&now, None);
        assert_eq!(start, utc(2026, 6, 1, 4));
        assert_eq!(end, utc(2026, 7, 14, 4));
        // A grid that ends before the forward window: the forward end wins.
        let (_, end) = scan_window(&now, Some((2026, 5)));
        assert_eq!(
            end,
            now.timestamp()
                .checked_add(SignedDuration::from_hours(24 * WINDOW_DAYS))
                .unwrap()
        );
    }
}

/// #1577 review: on the day after a fall-back at 24:00, 00:00 happens once,
/// and the day starts there; the transition itself reads 23:00 the day
/// before. chrono 0.4.44's Unix `Local` reported a fold at that 00:00 and so
/// put the start at the transition, which only the real system zone showed.
/// Since #1694 production reads the system zone through jiff's
/// `TimeZone::system()`, and this still drives it for real: it re-execs the
/// test binary with a POSIX `TZ` string, which jiff parses itself, so no
/// tzdata file is needed and the parallel suite's `TZ` is never touched.
#[cfg(test)]
mod local_midnight_local_tests {
    use super::*;

    const CHILD: &str = "HYTTE_1577_LOCAL_MIDNIGHT_CHILD";
    const CHILD_OK: &str = "hytte-1577-local-midnight-child-reached-the-end";

    #[test]
    fn a_day_after_a_fall_back_at_24_00_starts_at_its_own_midnight_in_local() {
        for (tz, day, want) in [
            // Santiago: Saturday 2026-04-04 24:00 -03 becomes 23:00 -04.
            (
                "CLT4CLST,M9.1.6/24,M4.1.6/24",
                "2026-04-05",
                "2026-04-05T04:00:00Z",
            ),
            // Cairo: Thursday 2026-10-29 24:00 +03 becomes 23:00 +02.
            (
                "EET-2EEST,M4.5.5/0,M10.5.4/24",
                "2026-10-30",
                "2026-10-29T22:00:00Z",
            ),
            // Beirut: Saturday 2026-10-24 24:00 +03 becomes 23:00 +02.
            (
                "EET-2EEST,M3.5.0/0,M10.5.0/0",
                "2026-10-25",
                "2026-10-24T22:00:00Z",
            ),
            // Santiago's gap at 00:00.
            (
                "CLT4CLST,M9.1.6/24,M4.1.6/24",
                "2026-09-06",
                "2026-09-06T04:00:00Z",
            ),
        ] {
            let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                    "calendar::local_midnight_local_tests::local_midnight_child",
                ])
                .env("TZ", tz)
                .env(CHILD, format!("{day} {want}"))
                .output()
                .expect("re-exec the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains(CHILD_OK),
                "TZ={tz} {day}:\n--- stdout ---\n{stdout}\n--- stderr ---\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn local_midnight_child() {
        let Ok(arg) = std::env::var(CHILD) else {
            return;
        };
        let (day, want) = arg.split_once(' ').expect("`<day> <want>`");
        let day: jiff::civil::Date = day.parse().expect("a date");
        let system = jiff::tz::TimeZone::system();
        let start = local_midnight(day, &system);
        assert_eq!(start.timestamp().to_string(), want, "{day}");
        // Read back through the zone's own UTC-to-local map, not the offset
        // the result happens to carry.
        let midnight = day.to_datetime(jiff::civil::Time::midnight());
        assert!(
            start
                .timestamp()
                .to_zoned_datetime(system.clone())
                .datetime()
                >= midnight,
            "{day}: reads the day before"
        );
        assert!(
            start
                .timestamp()
                .checked_sub(jiff::SignedDuration::from_secs(1))
                .unwrap()
                .to_zoned_datetime(system)
                .datetime()
                < midnight,
            "{day}: the day began earlier"
        );
        println!("{CHILD_OK}");
    }

    const PASS_CHILD: &str = "HYTTE_1703_PASS_ZONE_CHILD";
    const PASS_CHILD_OK: &str = "hytte-1703-pass-zone-child-reached-the-end";

    /// A `TZif` file (RFC 8536, version 1) for a zone `utoff` seconds east of
    /// UTC all year: no transitions, one local time type. What a re-exec'd
    /// child's `TZ` names, so the system zone can change under a running
    /// process without any tzdata.
    fn fixed_offset_tzif(utoff: i32) -> Vec<u8> {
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

    /// Replace the `TZif` file at `path` with one for `utoff`, by rename, the way
    /// a host replaces `/etc/localtime`.
    fn switch_zone(path: &std::path::Path, utoff: i32) {
        let next = path.with_extension("next");
        std::fs::write(&next, fixed_offset_tzif(utoff)).expect("write the next zone");
        std::fs::rename(&next, path).expect("switch the zone");
    }

    /// A host time-zone change reaches the next calendar pass, not one up to 5
    /// minutes later, when jiff's cache of the system zone runs out (#1703
    /// review, [`begin_pass`]). The child runs with `TZ` naming a scratch
    /// `TZif` file, as `/etc/localtime` names the host's: one pass in +01:00,
    /// then the file becomes a −05:00 zone, and the next pass must read
    /// −05:00 and start its window at −05:00's midnight. jiff still holds
    /// +01:00 at that point (the child checks it), so what is measured is the
    /// pass's own reread.
    #[test]
    fn the_next_pass_reads_the_zone_the_host_has_now() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        std::fs::write(&zone, fixed_offset_tzif(3_600)).expect("write the zone");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "calendar::local_midnight_local_tests::pass_zone_child",
            ])
            .env("TZ", &zone)
            .env(PASS_CHILD, &zone)
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(PASS_CHILD_OK),
            "--- stdout ---\n{stdout}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn pass_zone_child() {
        let Some(zone) = std::env::var_os(PASS_CHILD) else {
            return;
        };
        let zone = std::path::Path::new(&zone);
        // Viewing January 2000, whose grid starts on Monday 1999-12-27, before
        // today: the window starts at that day's midnight in the pass's zone.
        let viewed = Some((2000, 1));
        let utc = |d: i8, h: i8| {
            jiff::tz::Offset::UTC
                .to_timestamp(jiff::civil::date(1999, 12, d).at(h, 0, 0, 0))
                .unwrap()
        };
        let offset = |seconds| jiff::tz::Offset::from_seconds(seconds).unwrap();
        let (pass_zone, start, _) = begin_pass(viewed);
        assert_eq!(
            pass_zone.to_offset(start),
            offset(3_600),
            "a pass in +01:00"
        );
        assert_eq!(start, utc(26, 23), "a pass in +01:00");
        switch_zone(zone, -5 * 3_600);
        assert_eq!(
            jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::now()),
            offset(3_600),
            "fixture: jiff still holds the zone the last pass read"
        );
        let (pass_zone, start, _) = begin_pass(viewed);
        assert_eq!(
            pass_zone.to_offset(start),
            offset(-5 * 3_600),
            "the next pass, in -05:00"
        );
        assert_eq!(start, utc(27, 5), "the next pass, in -05:00");
        println!("{PASS_CHILD_OK}");
    }

    const SCAN_CHILD: &str = "HYTTE_1696_SCAN_ZONE_CHILD";
    const SCAN_CHILD_OK: &str = "hytte-1696-scan-zone-child-reached-the-end";

    /// One pass hands the zone it read to every source it asks libecal about
    /// and to every event it builds, not the system zone (#1703 re-review:
    /// the hand-down in `scan_all` was unpinned, so passing
    /// `TimeZone::system()` there stayed green). The child runs with `TZ`
    /// naming a scratch `TZif` file in +01:00; while the pass asks its first
    /// source, the file becomes a −05:00 zone and jiff's cache is reset, as
    /// another thread's pass or the clock's tick can do mid-pass. The second
    /// source must still be asked in +01:00, and both sources' all-day events
    /// must start at +01:00's midnight.
    #[test]
    fn a_pass_hands_its_one_zone_to_every_source_and_event() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        std::fs::write(&zone, fixed_offset_tzif(3_600)).expect("write the zone");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "calendar::local_midnight_local_tests::scan_zone_child",
            ])
            .env("TZ", &zone)
            .env(SCAN_CHILD, &zone)
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(SCAN_CHILD_OK) && stdout.contains("1 passed"),
            "--- stdout ---\n{stdout}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn scan_zone_child() {
        let Some(zone) = std::env::var_os(SCAN_CHILD) else {
            return;
        };
        let zone = std::path::Path::new(&zone);
        let offset = |seconds| jiff::tz::Offset::from_seconds(seconds).unwrap();
        let utc = |d: i8, h: i8| {
            jiff::tz::Offset::UTC
                .to_timestamp(jiff::civil::date(2000, 1, d).at(h, 0, 0, 0))
                .unwrap()
        };
        // libecal hands a DATE back as that date's midnight UTC; a zero-length
        // instance gets the next day as its end.
        let all_day = |d: i8| EventInstance {
            ical: format!("BEGIN:VEVENT\r\nUID:day-{d}\r\nSUMMARY:Off\r\nEND:VEVENT\r\n").into(),
            start_unix: utc(d, 0).as_second(),
            end_unix: utc(d, 0).as_second(),
            all_day: true,
        };
        let sources = ["first", "second"].map(|uid| PassSource {
            uid: uid.to_string(),
            name: uid.to_string(),
            color: None,
        });
        let mut asked = Vec::new();
        let (events, failed) = scan_pass(Some((2000, 1)), &sources, |uid, _, _, handed| {
            asked.push((
                uid.to_string(),
                handed.to_offset(jiff::Timestamp::UNIX_EPOCH),
            ));
            if uid == "first" {
                switch_zone(zone, -5 * 3_600);
                jiff::tz::reset_system_time_zone_cache();
                assert_eq!(
                    jiff::tz::TimeZone::system().to_offset(jiff::Timestamp::UNIX_EPOCH),
                    offset(-5 * 3_600),
                    "fixture: the system zone moved mid-pass"
                );
                Ok(vec![all_day(5)])
            } else {
                Ok(vec![all_day(6)])
            }
        });
        assert_eq!(failed, 0);
        assert_eq!(
            asked,
            [
                ("first".to_string(), offset(3_600)),
                ("second".to_string(), offset(3_600)),
            ],
            "every source is asked in the zone the pass read"
        );
        let starts: Vec<(jiff::Timestamp, jiff::tz::Offset)> = events
            .iter()
            .map(|e| (e.start.timestamp(), e.start.offset()))
            .collect();
        assert_eq!(
            starts,
            [(utc(4, 23), offset(3_600)), (utc(5, 23), offset(3_600))],
            "every event starts at the pass's midnight, and shows in its zone"
        );
        println!("{SCAN_CHILD_OK}");
    }
}

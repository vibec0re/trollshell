//! Task list service backed by Evolution Data Server via libecal FFI.
//!
//! Reads and writes go through [`hytte_ecal`] (our hand-written
//! libecal-2.0 / libedataserver-1.2 / libical-glib bindings). Same API
//! libecal provides to gnome-tasks and Evolution, so this works against
//! ANY EDS backend the user has configured: local files, `CalDAV`
//! (Nextcloud, generic), Google Tasks (via the `goa-google` bridge),
//! Microsoft EWS, etc.
//!
//! ## Threading
//!
//! Calling libecal from arbitrary tokio worker threads doesn't compose
//! with `GObject`'s main-context model and isn't [`Sync`]-safe — so all
//! EDS work happens on a single dedicated thread that owns one
//! [`hytte_ecal::Registry`] and a [`HashMap`] of cached
//! [`hytte_ecal::CalClient`] connections (one per source UID, opened
//! lazily on first use).
//!
//! Both the init and the caches are resilient (#432, shared machinery in
//! `crate::eds_retry`): a failed worker init retries with backoff (the
//! boot race against evolution-data-server's own activation; user writes
//! queued meanwhile are replayed), a cached client that errors is evicted —
//! together with its live view — and reconnected (EDS restart / list
//! removed), and repeated all-lists failures rebuild the whole session.
//!
//! Public functions enqueue `Op` variants onto the worker's channel
//! and return immediately. Writes are fire-and-forget — errors are
//! logged via `tracing::warn`. Reads are pushed to a `Mutable<Vec<Task>>`
//! signal that subscribers (the sidebar widget) bind to.
//!
//! ## Refresh cadence
//!
//! Refreshes are **event-driven**: the worker opens a live
//! [`hytte_ecal::CalClientView`] over each task list (`watch`) and EDS
//! pushes `objects-added/modified/removed` notifications the moment *any*
//! client — Endeavour, Evolution, a `CalDAV` sync — touches a task. The
//! worker re-reads and updates the signal on each push, so external edits
//! surface in ~instantly rather than on a poll boundary (issue #33).
//!
//! `POLL_INTERVAL` (5 min) remains only as a cheap safety net — a backend
//! whose view stalls (transient D-Bus hiccup, a source added at runtime
//! before its watch is wired) still reconciles within five minutes. It's
//! deliberately long so the idle path stays quiet (no per-minute wakeups);
//! the live view, not the poll, is what makes the list feel live. Writes
//! also enqueue an immediate refresh.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::sync::{OnceLock, PoisonError, RwLock};
use std::time::Duration as StdDuration;

use chrono::{DateTime, NaiveDateTime};
use futures_signals::signal::{Mutable, Signal};
use hytte_ecal::sys::ECalClientSourceType;
use hytte_ecal::{CalClient, CalClientView, MainContext, Registry, Source, Waker};
use hytte_reactive::{Service, registry, spawn_supervised};
use icalendar::{
    Calendar, CalendarComponent, CalendarDateTime, Component, DatePerhapsTime, Todo, TodoStatus,
};

use crate::eds_labels::{days_between, short_date as day_label};
use crate::eds_retry::{
    INIT_BACKOFF_START, SourceFailureStreak, maybe_rebuild_session, next_backoff, spawn_eds_worker,
    wait_backoff, with_client, with_client_retry,
};

// ── Public data types ────────────────────────────────────────────────────────

/// One incomplete task ready for rendering. Surfaced in the
/// [`tasks()`] signal; the sidebar widget binds to that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    /// VTODO UID assigned by EDS. Stable for the lifetime of the task.
    pub uid: String,
    /// SUMMARY field, trimmed. Empty SUMMARYs become `"(no title)"`.
    pub summary: String,
    /// DESCRIPTION field, trimmed. `None` when absent or whitespace-only.
    pub description: Option<String>,
    /// Local-time due, if DUE was present on the VTODO: the instant, in the
    /// viewer's zone the pass that read it had
    /// ([`fresh_system_zone`](crate::calendar::fresh_system_zone)), so its
    /// wall clock reads in that zone. jiff's since #1696 (chrono's
    /// `DateTime<Local>` before); equality and order compare the instant
    /// alone, as chrono's did. Whether a pass republishes the list compares
    /// the zone too (`needs_publish`).
    pub due: Option<jiff::ZonedDateTime>,
    /// True when DUE was a DATE (no time-of-day). `due` is then that date's
    /// first instant in the pass's zone
    /// ([`local_midnight`](crate::calendar::local_midnight)), so `due`'s own
    /// date is the date the `DUE` names, whatever zone the host is in now,
    /// on a day whose midnight is skipped or doubled too; its "today" is read
    /// where the host is now ([`today_for_due`], #1716). The exception is a
    /// date the pass's zone skipped whole, which has no first instant: it is
    /// held as the next day's midnight, so `due`'s date is the next day.
    /// Seven tzdb zone names have such a day: 2011-12-30 in Pacific/Apia and
    /// Pacific/Fakaofo, 1994-12-31 in Pacific/Kanton, Pacific/Enderbury and
    /// Pacific/Kiritimati, and 1993-08-21 in Pacific/Kwajalein and its alias
    /// Kwajalein (the #1717 review's scan of 598 zones over 1900 to 2037).
    pub due_all_day: bool,
    /// Coarse STATUS bucket — Completed and Cancelled are dropped at
    /// parse time.
    pub status: TaskStatus,
    /// EDS source UID; needed to dispatch writes to the right client.
    pub list_uid: String,
    /// Best-effort display name (from the source's `DisplayName=`).
    pub list_name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskStatus {
    NeedsAction,
    InProcess,
}

/// One configured task list (EDS source). Surfaced via [`task_lists()`]
/// so the widget can populate a list picker in the create popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskList {
    /// EDS source UID — the value to pass back as `list_uid` on
    /// [`create_task`]/etc.
    pub uid: String,
    /// `DisplayName=` from the `.source` file.
    pub display_name: String,
}

/// Safety-net reconciliation interval. The live [`hytte_ecal::CalClientView`]
/// is the primary refresh path (see the module docs); this long poll only
/// catches the rare case where a view never delivers (e.g. a source added at
/// runtime before its watch is wired). Kept long so the idle path stays quiet.
const POLL_INTERVAL: StdDuration = StdDuration::from_mins(5);

// ── Worker channel ───────────────────────────────────────────────────────────

/// Operations the EDS worker thread processes. All fire-and-forget;
/// writes that need to surface success/failure log via `tracing`.
enum Op {
    /// Re-query every task list and push a fresh `Vec<Task>` to the signal.
    Refresh,
    /// Create a new VTODO on `list_uid` with the given summary + optional
    /// due. The caller-provided UID is included in the iCal payload so
    /// the same string can later identify the row.
    Create {
        list_uid: String,
        uid: String,
        summary: String,
        due: Option<jiff::ZonedDateTime>,
    },
    /// Flip an existing VTODO between NEEDS-ACTION and COMPLETED (with
    /// PERCENT-COMPLETE=100 + COMPLETED stamp on the way to done).
    SetCompleted {
        list_uid: String,
        uid: String,
        completed: bool,
    },
    /// Replace SUMMARY + DUE on an existing VTODO, preserving every
    /// other property by reading the current iCal, mutating, and
    /// writing back.
    Edit {
        list_uid: String,
        uid: String,
        summary: String,
        due: Option<jiff::ZonedDateTime>,
    },
    /// Remove a VTODO. No undo.
    Delete { list_uid: String, uid: String },
}

/// Channel handle to the worker. `OnceLock` so the service can be
/// registered exactly once; subsequent `service()` calls overwrite
/// nothing.
static SENDER: OnceLock<mpsc::Sender<Op>> = OnceLock::new();

/// Wakes the worker out of its blocking [`MainContext`] iteration once an op
/// has been queued, so commands are picked up promptly instead of waiting for
/// the next EDS push or poll tick. Published once the worker's context exists.
///
/// A slot rather than a `OnceLock` since #1170: the worker is supervised, and a
/// restarted run builds a *fresh* [`MainContext`]. A set-once cell would keep
/// the dead incarnation's waker, so every later `send_op` would wake a context
/// nobody iterates and the op would sit in the channel until the next EDS push
/// or the 60s poll tick — a restart that half-works is worse to diagnose than
/// one that does not happen.
static WAKER: RwLock<Option<Waker>> = RwLock::new(None);

fn send_op(op: Op) {
    let Some(tx) = SENDER.get() else {
        tracing::warn!("tasks: worker not started; op dropped");
        return;
    };
    if let Err(e) = tx.send(op) {
        tracing::warn!(error = %e, "tasks: worker channel closed");
        return;
    }
    // Break the worker out of `MainContext::iterate(block=true)` so it drains
    // the queue now rather than on the next push/poll. No-op until the worker
    // has published its waker.
    if let Some(w) = WAKER
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        w.wake();
    }
}

// ── Service handle ───────────────────────────────────────────────────────────

#[doc(hidden)]
pub struct TaskHandles {
    pub(crate) tasks: Mutable<Vec<Task>>,
    pub(crate) lists: Mutable<Vec<TaskList>>,
}

impl Default for TaskHandles {
    fn default() -> Self {
        Self {
            tasks: Mutable::new(Vec::new()),
            lists: Mutable::new(Vec::new()),
        }
    }
}

/// Service marker. Pass to `App::with` to register handles + spawn the
/// EDS worker thread + start the 60 s refresh ticker.
pub struct TasksService;

impl Service for TasksService {
    type Handles = TaskHandles;

    fn start(self, _rt: &tokio::runtime::Handle) -> Self::Handles {
        let handles = TaskHandles::default();
        let tasks_writer = handles.tasks.clone();
        let lists_writer = handles.lists.clone();

        // Channel: tokio polling task + public API → EDS worker.
        let (tx, rx) = mpsc::channel::<Op>();
        let _ = SENDER.set(tx);

        // Dedicated thread, supervised (#1170; the residual of #430). EDS state
        // lives here exclusively and nothing else can rebuild it, so a panic
        // anywhere under `run_worker` — libecal FFI, an iCal parse of
        // server-supplied data — used to freeze `tasks` and `lists` for the
        // rest of the session with no log line and nothing to restart it.
        //
        // **What a restart re-does:** a fresh `MainContext` (pushed
        // thread-default on the new blocking thread, its waker republished —
        // see `WAKER`), a fresh `hytte_ecal::Registry` and an empty per-source
        // `CalClient` cache, then the whole #432 init-with-backoff dance again.
        // `SENDER` is set once here, not per run, and the `Receiver` outlives
        // every run in `spawn_eds_worker`'s mutex — so ops queued while the
        // worker was down are delivered by the run that follows, not dropped.
        // **Except the one already `recv`'d when the panic hit**, which goes
        // with the run that took it: for `tasks` that can be an `Op::Create` or
        // `Op::Delete`, i.e. a user write that silently does not happen. See
        // `eds_retry::spawn_eds_worker`.
        spawn_eds_worker("tasks-eds", rx, move |rx| {
            run_worker(rx, &tasks_writer, &lists_writer);
        });

        // Refresh ticker on the tokio runtime.
        spawn_supervised("tasks", || async {
            loop {
                send_op(Op::Refresh);
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        });

        handles
    }
}

#[must_use]
pub fn service() -> TasksService {
    TasksService
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Signal of incomplete tasks across every EDS task list. Sorted so
/// dated tasks ascend by due (overdue → soonest), then no-due tasks
/// alphabetised. Empty until the first refresh completes.
pub fn tasks() -> impl Signal<Item = Vec<Task>> {
    registry::with(|r| {
        r.get::<TaskHandles>()
            .expect("tasks::service() not registered")
            .tasks
            .signal_cloned()
    })
}

/// Signal of the EDS task lists this account knows about. The widget
/// uses this to populate the create-popover's list picker. Refreshed
/// in lockstep with [`tasks()`].
pub fn task_lists() -> impl Signal<Item = Vec<TaskList>> {
    registry::with(|r| {
        r.get::<TaskHandles>()
            .expect("tasks::service() not registered")
            .lists
            .signal_cloned()
    })
}

/// Trigger an out-of-cycle refresh. Safe to call from page-show /
/// sidebar-open handlers.
pub fn refresh() {
    send_op(Op::Refresh);
}

/// Create a new task on `list_uid` with the given summary + optional
/// due. The returned UID is generated client-side and burned into the
/// VTODO before submission, so the caller can correlate the new row
/// without waiting for the refresh round-trip.
///
/// The due is written as the UTC instant it names (`DUE:…Z`), whatever zone
/// it carries, byte for byte as before #1696 (`new_todo`).
#[must_use = "the returned UID is the only way to address the new task"]
pub fn create_task(list_uid: String, summary: String, due: Option<jiff::ZonedDateTime>) -> String {
    let uid = generate_uid();
    send_op(Op::Create {
        list_uid,
        uid: uid.clone(),
        summary,
        due,
    });
    uid
}

/// Toggle a task's completed flag. Reads the current VTODO from EDS,
/// flips STATUS + PERCENT-COMPLETE + COMPLETED, writes it back —
/// preserves every other property (DESCRIPTION, CATEGORIES, etc.).
pub fn set_completed(list_uid: &str, uid: &str, completed: bool) {
    send_op(Op::SetCompleted {
        list_uid: list_uid.to_string(),
        uid: uid.to_string(),
        completed,
    });
}

/// Edit a task's SUMMARY + DUE. Same read-modify-write cycle as
/// [`set_completed`]. A due is written as the UTC instant it names, and
/// `None` removes the `DUE` (`edit_todo`).
pub fn edit_task(list_uid: &str, uid: &str, summary: String, due: Option<jiff::ZonedDateTime>) {
    send_op(Op::Edit {
        list_uid: list_uid.to_string(),
        uid: uid.to_string(),
        summary,
        due,
    });
}

/// Remove a task. No undo path; the widget should confirm before
/// calling.
pub fn delete_task(list_uid: &str, uid: &str) {
    send_op(Op::Delete {
        list_uid: list_uid.to_string(),
        uid: uid.to_string(),
    });
}

// ── EDS worker thread ───────────────────────────────────────────────────────

struct Worker {
    registry: Registry,
    clients: HashMap<String, CalClient>,
    list_names: HashMap<String, String>,
    /// Live push subscriptions, one per task list, keyed by source UID. Kept
    /// alive here so EDS keeps delivering `objects-{added,modified,removed}`
    /// for that list; opened lazily in [`Worker::ensure_watch`] right after the
    /// list's [`CalClient`]. Dropping an entry stops its view.
    views: HashMap<String, CalClientView>,
    /// Consecutive all-lists-failed scan tracker (#432). When it trips,
    /// [`Worker::maybe_rebuild`] tears down and reopens the whole session.
    failure_streak: SourceFailureStreak,
    /// Set by [`Worker::scan_all`] when the streak trips; consumed by
    /// [`Worker::maybe_rebuild`].
    rebuild_pending: bool,
}

impl Worker {
    fn new() -> anyhow::Result<Self> {
        let registry = Registry::new()?;
        let mut list_names = HashMap::new();
        for src in registry.task_lists() {
            list_names.insert(src.uid(), src.display_name());
        }
        // Make sure the user always has somewhere to put a new task.
        // Users with only Calendar sources configured (no Task List
        // sources) would otherwise see a "+" with a disabled Add
        // button — provision a local "Trollshell Tasks" source so the
        // widget can write somewhere on a fresh account.
        if list_names.is_empty() {
            match ensure_default_local_list() {
                Ok(()) => {
                    tracing::info!("tasks: provisioned default local list 'trollshell-tasks'");
                    // The newly-written .source file races EDS's
                    // inotify pickup; refresh the registry so we don't
                    // miss it on this first scan.
                    let registry = Registry::new()?;
                    for src in registry.task_lists() {
                        list_names.insert(src.uid(), src.display_name());
                    }
                    return Ok(Self::from_parts(registry, list_names));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "tasks: failed to provision default local list");
                }
            }
        }
        Ok(Self::from_parts(registry, list_names))
    }

    fn from_parts(registry: Registry, list_names: HashMap<String, String>) -> Self {
        Self {
            registry,
            clients: HashMap::new(),
            list_names,
            views: HashMap::new(),
            failure_streak: SourceFailureStreak::default(),
            rebuild_pending: false,
        }
    }

    /// Look up and connect `list_uid`'s client fresh — the `open` half of
    /// [`Worker::with_client`]/[`Worker::with_client_retry`] below. 5 s
    /// connect budget — bumped for CalDAV/EWS at the cost of slower
    /// initial-open feedback on broken networks.
    fn connect(registry: &Registry, list_uid: &str) -> anyhow::Result<CalClient> {
        let Some(src) = registry.ref_source(list_uid)? else {
            anyhow::bail!("EDS source '{list_uid}' not found");
        };
        CalClient::connect(&src, ECalClientSourceType::Tasks, 5)
    }

    /// Run `op` against `list_uid`'s (lazily opened) client, evicting the
    /// cached connection state — the client **and** its live view — on
    /// failure so the next use reconnects instead of being served a dead
    /// handle forever (#432; #1172: the policy itself now lives in
    /// [`with_client`], shared with `calendar.rs`, this just supplies the
    /// `open`/`on_evict` halves). The view holds the (possibly dead)
    /// client's proxy: keeping it would both stop push delivery for good and
    /// block [`Worker::ensure_watch`] from ever re-subscribing. No automatic
    /// retry — the safe default for writes, where a timed-out-but-applied
    /// call must not be replayed.
    fn with_client<T>(
        &mut self,
        list_uid: &str,
        op: impl FnOnce(&CalClient) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let registry = &self.registry;
        let views = &mut self.views;
        with_client(
            &mut self.clients,
            list_uid,
            || Self::connect(registry, list_uid),
            op,
            || {
                tracing::debug!(list = %list_uid, "tasks: evicted cached EDS client");
                views.remove(list_uid);
            },
        )
    }

    /// Like [`Worker::with_client`], but when the failure hit a *previously
    /// cached* client — the EDS-restart signature: the daemon died under a
    /// handle we were holding — reconnect and retry once immediately. Only
    /// for idempotent operations (reads, opening a view).
    fn with_client_retry<T>(
        &mut self,
        list_uid: &str,
        op: impl Fn(&CalClient) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let registry = &self.registry;
        let views = &mut self.views;
        with_client_retry(
            "tasks",
            &mut self.clients,
            list_uid,
            || Self::connect(registry, list_uid),
            op,
            || {
                tracing::debug!(list = %list_uid, "tasks: evicted cached EDS client");
                views.remove(list_uid);
            },
        )
    }

    /// Open a live [`CalClientView`] over `list_uid`'s client (once) so EDS
    /// pushes change notifications for it. The view's callback enqueues an
    /// `Op::Refresh` — coalesced by the channel + the content-diff in
    /// [`Worker::refresh`] — so any external edit re-reads the list. Idempotent:
    /// a list already watched is a no-op. Best-effort — a watch that fails to
    /// open just leaves that list on the safety-net poll (with the failing
    /// client evicted, so the next pass starts from a fresh connection).
    fn ensure_watch(&mut self, list_uid: &str) {
        if self.views.contains_key(list_uid) {
            return;
        }
        // The callback runs on this worker thread (inside MainContext::iterate),
        // so it just queues a refresh; the loop drains it on the next turn.
        match self.with_client_retry(list_uid, |c| c.watch("#t", || send_op(Op::Refresh))) {
            Ok(view) => {
                tracing::debug!(list = %list_uid, "tasks: live view watching");
                self.views.insert(list_uid.to_string(), view);
            }
            Err(e) => {
                tracing::warn!(list = %list_uid, error = %e, "tasks: get_view failed; poll only");
            }
        }
    }

    /// If the last scan tripped the all-lists-failed streak, tear down and
    /// rebuild the whole EDS session (#1172: shared with `calendar.rs` via
    /// [`maybe_rebuild_session`]) — the per-client evict path above can't
    /// help when the registry connection itself died. Returns `true` when a
    /// rebuild happened (the caller should rescan immediately on the fresh
    /// session).
    fn maybe_rebuild(&mut self) -> bool {
        maybe_rebuild_session(
            "tasks",
            &mut self.rebuild_pending,
            &mut self.registry,
            Registry::new,
            || {
                self.clients.clear();
                self.views.clear();
            },
        )
    }

    /// Re-scan every task list and emit fresh signals if either the
    /// tasks Vec or the lists Vec differs from the current snapshot.
    fn refresh(
        &mut self,
        tasks_writer: &Mutable<Vec<Task>>,
        lists_writer: &Mutable<Vec<TaskList>>,
    ) {
        let (mut tasks, mut lists) = self.scan_all();
        if self.maybe_rebuild() {
            // The session was just rebuilt after repeated total failures —
            // rescan now on the fresh connection rather than serving the
            // failed pass and waiting out another poll interval.
            (tasks, lists) = self.scan_all();
        }
        let tasks_changed = needs_publish(&tasks_writer.lock_ref(), &tasks);
        if tasks_changed {
            tasks_writer.set(tasks);
        }
        let lists_changed = {
            let cur = lists_writer.lock_ref();
            *cur != lists
        };
        if lists_changed {
            lists_writer.set(lists);
        }
    }

    fn scan_all(&mut self) -> (Vec<Task>, Vec<TaskList>) {
        // The viewer's zone as the host has it now, read once for the whole
        // pass and handed to every task (see `fresh_system_zone`): reread, so a
        // host time-zone change reaches the next pass, and read once, so a
        // reset of jiff's process-wide cache elsewhere cannot split the pass
        // across two zones.
        let viewer = crate::calendar::fresh_system_zone();
        // Re-read the source list each refresh — a user adding/removing
        // an account at runtime is rare, but cheap to handle.
        let sources = self.registry.task_lists();
        // Drop cached clients + views for sources that no longer exist — a
        // removed list's handles would otherwise sit dead in the caches
        // forever (#432).
        let live: HashSet<String> = sources.iter().map(Source::uid).collect();
        self.clients.retain(|uid, _| live.contains(uid));
        self.views.retain(|uid, _| live.contains(uid));
        let mut failed = 0usize;
        let mut tasks: Vec<Task> = Vec::new();
        let mut lists: Vec<TaskList> = Vec::with_capacity(sources.len());
        for src in &sources {
            let list_uid = src.uid();
            let list_name = src.display_name();
            self.list_names.insert(list_uid.clone(), list_name.clone());
            lists.push(TaskList {
                uid: list_uid.clone(),
                display_name: list_name.clone(),
            });
            // Establish the live push subscription before reading (idempotent),
            // so newly-appeared lists start delivering change notifications.
            self.ensure_watch(&list_uid);
            let objects = match self.with_client_retry(&list_uid, |c| c.get_object_strings("#t")) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(list = %list_uid, error = %e, "tasks: query failed; will reconnect on the next refresh");
                    failed += 1;
                    continue;
                }
            };
            for body in objects {
                if let Some(t) = parse_one(&body, &list_uid, &list_name, &viewer) {
                    tasks.push(t);
                }
            }
        }
        // Every list failing repeatedly means the registry session itself is
        // likely dead — schedule a full rebuild (#432).
        if self.failure_streak.record(sources.len(), failed) {
            self.rebuild_pending = true;
        }
        tasks.sort_by(sort_tasks);
        (tasks, lists)
    }

    fn create(
        &mut self,
        list_uid: &str,
        uid: &str,
        summary: &str,
        due: Option<&jiff::ZonedDateTime>,
    ) -> anyhow::Result<()> {
        let ical = wrap(&new_todo(uid, summary, due, jiff::Timestamp::now()));
        // Evict-on-error only (no auto-retry): a timed-out-but-applied
        // create must not be replayed into a duplicate. The eviction still
        // means the *next* attempt reconnects fresh (#432).
        self.with_client(list_uid, |client| {
            client.create_from_ical(&ical).map(|_uid| ())
        })
    }

    fn modify_in_place<F: FnOnce(&mut Todo)>(
        &mut self,
        list_uid: &str,
        uid: &str,
        mutate: F,
    ) -> anyhow::Result<()> {
        // Read phase — idempotent, so a dead cached client is retried on a
        // fresh connection: the first edit after an EDS restart succeeds
        // instead of burning the user's click on the reconnect (#432).
        let current = self
            .with_client_retry(list_uid, |c| c.get_object_as_string(uid, None))?
            .ok_or_else(|| anyhow::anyhow!("task '{uid}' not found on list '{list_uid}'"))?;
        let parsed: Calendar = current
            .parse()
            .map_err(|e| anyhow::anyhow!("parse current: {e}"))?;
        // Take ownership of the first VTODO so we can mutate via &mut.
        let mut todo = parsed
            .components
            .into_iter()
            .find_map(|c| match c {
                CalendarComponent::Todo(t) => Some(t),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("current iCal has no VTODO"))?;
        mutate(&mut todo);
        bump_last_modified(&mut todo, jiff::Timestamp::now());
        let ical = wrap(&todo);
        // Write phase — evict-on-error only: a timed-out-but-applied modify
        // must not be replayed. The read phase above just proved the
        // connection, so this almost always runs against a live client.
        self.with_client(list_uid, |c| c.modify_from_ical(&ical))
    }

    fn delete(&mut self, list_uid: &str, uid: &str) -> anyhow::Result<()> {
        // Evict-on-error only: replaying a delete that actually applied
        // would surface a confusing not-found warning.
        self.with_client(list_uid, |c| c.remove(uid, None))
    }
}

fn run_worker(
    rx: &mpsc::Receiver<Op>,
    tasks_writer: &Mutable<Vec<Task>>,
    lists_writer: &Mutable<Vec<TaskList>>,
) {
    // Create the worker thread's private GMainContext *before* anything opens a
    // view: EDS attaches each `CalClientView`'s signal sources to whatever
    // context is thread-default at `get_view` time, and iterating this context
    // is what dispatches their callbacks (on this thread). Publish its waker so
    // `send_op` can break the blocking iteration to deliver commands promptly.
    let Some(ctx) = MainContext::new() else {
        tracing::error!("tasks: GMainContext alloc failed; service inert");
        for _ in rx {}
        return;
    };
    *WAKER.write().unwrap_or_else(PoisonError::into_inner) = Some(ctx.waker());

    // Init with retry + backoff instead of going permanently inert: at
    // session bring-up trollshell and evolution-data-server activate
    // concurrently, so the first `Registry::new()` (a blocking D-Bus
    // round-trip) plausibly times out. Ops consumed while backing off are
    // kept: refreshes are subsumed by the post-init refresh, writes are
    // buffered and replayed so an early user action isn't dropped (#432).
    let mut attempts = 0u32;
    let mut backoff = INIT_BACKOFF_START;
    let mut pending: Vec<Op> = Vec::new();
    let mut worker = loop {
        match Worker::new() {
            Ok(w) => break w,
            Err(e) => {
                attempts = attempts.saturating_add(1);
                // First failure at warn for visibility; the rest at debug so
                // a machine where EDS never appears doesn't fill the journal.
                if attempts == 1 {
                    tracing::warn!(error = %e, retry_in_s = backoff.as_secs(), "tasks: EDS worker init failed; retrying");
                } else {
                    tracing::debug!(error = %e, attempts, retry_in_s = backoff.as_secs(), "tasks: EDS worker init failed; retrying");
                }
                let alive = wait_backoff(rx, backoff, |op| {
                    if !matches!(op, Op::Refresh) {
                        pending.push(op);
                    }
                });
                if !alive {
                    return; // every sender gone — shutting down
                }
                backoff = next_backoff(backoff);
            }
        }
    };
    if attempts > 0 {
        tracing::info!(attempts, "tasks: EDS worker init succeeded after retries");
    }
    if pending.is_empty() {
        if attempts > 0 {
            // Refresh pings were consumed while backing off — populate now
            // rather than waiting out the next poll tick.
            worker.refresh(tasks_writer, lists_writer);
        }
    } else {
        // Replay buffered writes; each one refreshes via `handle`.
        for op in pending {
            handle(&mut worker, op, tasks_writer, lists_writer);
        }
    }

    // Event loop. Each turn: drain every queued op (so a burst of commands or
    // view-pushed refreshes coalesces), then block in one GMainContext
    // iteration until EDS pushes a change notification or `send_op` wakes us.
    // No polling, no busy spin — fully idle when nothing is happening.
    loop {
        loop {
            match rx.try_recv() {
                Ok(op) => handle(&mut worker, op, tasks_writer, lists_writer),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        // Blocks until a view signal is ready or a wakeup fires. View callbacks
        // run *inside* this call (on this thread) and queue `Op::Refresh`s,
        // which the next `try_recv` drain above picks up.
        ctx.iterate(true);
    }
}

fn handle(
    worker: &mut Worker,
    op: Op,
    tasks_writer: &Mutable<Vec<Task>>,
    lists_writer: &Mutable<Vec<TaskList>>,
) {
    match op {
        Op::Refresh => worker.refresh(tasks_writer, lists_writer),
        Op::Create {
            list_uid,
            uid,
            summary,
            due,
        } => {
            tracing::info!(list = %list_uid, uid = %uid, %summary, "tasks: creating");
            if let Err(e) = worker.create(&list_uid, &uid, &summary, due.as_ref()) {
                tracing::warn!(error = %e, "tasks: create failed");
            }
            worker.refresh(tasks_writer, lists_writer);
        }
        Op::SetCompleted {
            list_uid,
            uid,
            completed,
        } => {
            let res = worker.modify_in_place(&list_uid, &uid, |todo| {
                complete_todo(todo, completed, jiff::Timestamp::now());
            });
            if let Err(e) = res {
                tracing::warn!(error = %e, "tasks: set_completed failed");
            }
            worker.refresh(tasks_writer, lists_writer);
        }
        Op::Edit {
            list_uid,
            uid,
            summary,
            due,
        } => {
            let res = worker.modify_in_place(&list_uid, &uid, |todo| {
                edit_todo(todo, &summary, due.as_ref());
            });
            if let Err(e) = res {
                tracing::warn!(error = %e, "tasks: edit failed");
            }
            worker.refresh(tasks_writer, lists_writer);
        }
        Op::Delete { list_uid, uid } => {
            if let Err(e) = worker.delete(&list_uid, &uid) {
                tracing::warn!(error = %e, "tasks: delete failed");
            }
            worker.refresh(tasks_writer, lists_writer);
        }
    }
}

// ── iCalendar parsing + helpers ──────────────────────────────────────────────

/// Parse one iCalendar body that came back from libecal into a [`Task`],
/// or `None` when the body wasn't a usable VTODO (parse error, status
/// = COMPLETED/CANCELLED, or PERCENT-COMPLETE = 100). Its `DUE` is read in
/// `viewer`, the zone the pass read once ([`dpt_to_local`]).
fn parse_one(
    body: &str,
    list_uid: &str,
    list_name: &str,
    viewer: &jiff::tz::TimeZone,
) -> Option<Task> {
    let parsed: Calendar = body.parse().ok().or_else(|| {
        // libecal hands us bare VTODO without VCALENDAR wrapper sometimes —
        // wrap it ourselves before retrying.
        let wrapped = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//hytte//\r\n{body}\r\nEND:VCALENDAR\r\n"
        );
        wrapped.parse().ok()
    })?;
    let todo = parsed.components.iter().find_map(|c| match c {
        CalendarComponent::Todo(t) => Some(t),
        _ => None,
    })?;

    let status = match todo.get_status() {
        Some(TodoStatus::Completed | TodoStatus::Cancelled) => return None,
        Some(TodoStatus::InProcess) => TaskStatus::InProcess,
        Some(TodoStatus::NeedsAction) | None => TaskStatus::NeedsAction,
    };
    if todo.get_percent_complete() == Some(100) {
        return None;
    }

    let (due, due_all_day) = todo
        .get_due()
        .and_then(|due| dpt_to_local(due, viewer))
        .map_or((None, false), |(dt, all_day)| (Some(dt), all_day));
    let uid = todo
        .get_uid()
        .map_or_else(|| format!("anon:{list_uid}"), str::to_string);
    let summary = todo
        .property_value("SUMMARY")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(no title)".to_string());
    let description = todo
        .property_value("DESCRIPTION")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Some(Task {
        uid,
        summary,
        description,
        due,
        due_all_day,
        status,
        list_uid: list_uid.to_string(),
        list_name: list_name.to_string(),
    })
}

/// Whether a pass's `scanned` list must be published over `published`, the
/// list the last publish left: when any task differs, or when any due is in
/// another zone.
///
/// [`Task`]'s equality compares a due's instant alone, as chrono's did, but
/// since #1696 a due also carries the zone its pass read
/// ([`fresh_system_zone`](crate::calendar::fresh_system_zone)), and
/// a due label reads a timed due's "today" in it ([`today_for_due`]; a
/// date-only due's is read where the host is now, as is every due's in the
/// due picker, so those do not depend on this republish, #1716). After a host
/// time-zone change a pass reads every due at the same instant, so the two
/// lists compared equal and the published one kept the old zone until some
/// task changed: in the #1715 review's run, a due at 00:00 on the 17th in New
/// York, last published by a Berlin pass, read "Today, 06:00" at 19:00 on the
/// 16th in New York, and the edit popover opened on "Today" and saved the due
/// a day early. Comparing the zones too republishes on the first pass after
/// the change. Two reads of one zone compare equal (jiff compares a tzdb zone
/// by its name and its data's checksum, a POSIX rule by its rule), so a pass
/// in an unchanged zone does not republish.
fn needs_publish(published: &[Task], scanned: &[Task]) -> bool {
    published != scanned
        || published.iter().zip(scanned).any(|(a, b)| {
            a.due.as_ref().map(jiff::ZonedDateTime::time_zone)
                != b.due.as_ref().map(jiff::ZonedDateTime::time_zone)
        })
}

fn sort_tasks(a: &Task, b: &Task) -> std::cmp::Ordering {
    match (&a.due, &b.due) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.summary.cmp(&b.summary),
    }
}

/// A task's `DUE` by [`dpt_to_zone`], as the instant in the viewer's zone
/// `viewer` the [`Task`] holds: its wall clock reads in that zone. A plain
/// UTC → local reading of the instant, with no DST choice left to make.
///
/// `viewer` is the system zone the pass read once
/// ([`fresh_system_zone`](crate::calendar::fresh_system_zone)) and hands to
/// every task. Each due used to read jiff's system zone itself, whose
/// process-wide cache another thread can reset between two tasks, so one pass
/// could read two zones across a host time-zone change (#1703 review).
fn dpt_to_local(
    dpt: DatePerhapsTime,
    viewer: &jiff::tz::TimeZone,
) -> Option<(jiff::ZonedDateTime, bool)> {
    let (due, all_day) = dpt_to_zone(dpt, viewer)?;
    Some((due.to_zoned_datetime(viewer.clone()), all_day))
}

/// [`dpt_to_local`] in an explicit viewer zone `tz`, so the DST edges can be
/// tested against real zones without touching the process-wide `TZ`. Each
/// arm used to build its instant with `.single()?`, which is `None` when the
/// wall clock happens twice or never, and `None` here is "no due date"
/// (#1554):
///
/// - A date-only `DUE` is the first instant of that day,
///   [`local_midnight`](crate::calendar::local_midnight): the earlier
///   midnight on a fold (Havana's November Sunday), the transition on a gap.
/// - A floating `DUE` is read by RFC 5545 §3.3.5's rule, through the same
///   [`hytte_ecal::wall_clock_to_unix`] the calendar reads a floating
///   `DTSTART` by (#1490): the first occurrence in a fold, the offset before
///   the gap in a gap, and at a fold's upper bound the instant that reads it
///   (#1579).
/// - A `TZID` `DUE` is read by that same rule **in its own zone** (#1588),
///   resolved against the host tzdb by jiff's
///   [`TimeZone::get`](jiff::tz::TimeZone::get) (#1694). Until #1588 a
///   `TZID=America/Chicago` 01:30 on 2026-11-01, in Chicago's fold, fell
///   through to the viewer's zone: viewed from New York it read 05:30Z
///   instead of 06:30Z (01:30 CDT). A `TZID` the tzdb does not know (a
///   Windows zone name, say) is read in the viewer's zone, like a floating
///   time. libical's own spelling of a builtin zone,
///   `/freeassociation.sourceforge.net/America/Chicago` (what Evolution
///   writes), is first reduced to the bare IANA name by [`bare_tzid`], so it
///   resolves like the plain one (#1590).
///
/// Since #1694 the `TZID` is read in the **host's** tzdb, the one libical
/// reads an event's `TZID` in, where until then chrono-tz's bundled copy
/// lagged it (2025b against the host's 2026f, #1685): a task and an event
/// with the same `TZID` and wall clock now name the same instant in every
/// zone, including the ones whose rules changed after chrono-tz's copy. And
/// the name is matched without regard to case, as jiff matches it.
///
/// `None` only where the due names no instant jiff can hold:
///
/// - a date or wall clock past jiff's civil range (years −9999 to 9999),
///   which chrono's is wider than ([`civil_date`], [`civil_datetime`]);
/// - a UTC `DUE` past jiff's [`Timestamp`](jiff::Timestamp) range, which
///   ends at 9999-12-30T22:00Z so that every instant has a civil reading in
///   every offset;
/// - a floating or `TZID` wall clock whose instant is past that range,
///   which [`hytte_ecal::wall_clock_to_unix`] decides by the instant alone
///   since #1696: a wall clock after 9999-12-30T22:00 in a zone east of UTC
///   (or before −9999-01-02T01:59:59 in one west of it) still names one
///   inside it. Until then it read the wall clock as a UTC instant first,
///   which had none there (#1703 re-review).
///
/// A date-only `DUE` inside the civil range is never `None`: one whose day
/// starts past the range's end (9999-12-31 in any zone west of +02:00) is the
/// last instant jiff has, by
/// [`local_midnight`](crate::calendar::local_midnight)'s saturation, which
/// reads 9999-12-30 in those zones (#1703 review).
fn dpt_to_zone(dpt: DatePerhapsTime, tz: &jiff::tz::TimeZone) -> Option<(jiff::Timestamp, bool)> {
    match dpt {
        DatePerhapsTime::Date(d) => Some((
            crate::calendar::local_midnight(civil_date(d)?, tz).timestamp(),
            true,
        )),
        DatePerhapsTime::DateTime(cdt) => match cdt {
            CalendarDateTime::Utc(dt) => Some((utc_timestamp(dt)?, false)),
            CalendarDateTime::Floating(naive) => {
                Some((wall_clock_in(tz, civil_datetime(naive)?)?, false))
            }
            // The `TZID`'s own zone, else (a name the tzdb does not know) the
            // viewer's, by one rule either way.
            CalendarDateTime::WithTimezone { date_time, tzid } => {
                let wall = civil_datetime(date_time)?;
                jiff::tz::TimeZone::get(bare_tzid(&tzid))
                    .ok()
                    .and_then(|own| wall_clock_in(&own, wall))
                    .or_else(|| wall_clock_in(tz, wall))
                    .map(|at| (at, false))
            }
        },
    }
}

/// `tzid` without libical's builtin-zone prefix (#1590).
///
/// libical 3.0.x names every builtin zone
/// `/freeassociation.sourceforge.net/<IANA name>` (`BUILTIN_TZID_PREFIX` in its
/// `icaltimezone.c`; the shipped `libical.so` also carries the
/// `/freeassociation.sourceforge.net/Tzfile/` form its
/// `icaltimezone_get_builtin_timezone_from_tzid` accepts), and Evolution takes
/// its zones from that table, so its `TZID`s carry the prefix. jiff's
/// [`TimeZone::get`](jiff::tz::TimeZone::get) looks up only the bare name (as
/// chrono-tz did before #1694), so without this such a due fell back to the
/// viewer's zone on every day, not just at a transition. The other `/…/`
/// strings in that binary (`/citadel.org/`) belong to other generators, not
/// libical's builtin table. Any other `TZID` is returned unchanged.
fn bare_tzid(tzid: &str) -> &str {
    tzid.strip_prefix("/freeassociation.sourceforge.net/")
        .map_or(tzid, |rest| rest.strip_prefix("Tzfile/").unwrap_or(rest))
}

/// The instant the wall clock `wall` names in `tz`, by
/// [`hytte_ecal::wall_clock_to_unix`]'s rule over `tz`'s UTC → offset map
/// ([`hytte_ecal::offset_map`]).
fn wall_clock_in(tz: &jiff::tz::TimeZone, wall: jiff::civil::DateTime) -> Option<jiff::Timestamp> {
    let unix = hytte_ecal::wall_clock_to_unix(hytte_ecal::offset_map(tz), wall)?;
    jiff::Timestamp::from_second(unix).ok()
}

// ── The `icalendar` boundary ─────────────────────────────────────────────────
//
// `icalendar` hands a `DUE` back in chrono's types and has no jiff option, so
// it stays on chrono (#1685); the first three below are where its values cross
// into the jiff time-zone core, and `ical_utc` is the one crossing back out,
// for the UTC values this module writes (`DUE`, `COMPLETED` and the stamps).
// Each is exact: chrono's and jiff's civil types name the same proleptic
// Gregorian dates and times, and an instant is an instant. Nothing outside
// this section converts between the two (#1696). Since #1698 `hytte-services`
// is the only member that depends on chrono, and only for this boundary: these
// conversions, `format_utc` below, the `DatePerhapsTime` match in
// `dpt_to_zone` that hands icalendar's values to them, and the tests that
// build `icalendar` values.

/// A `DUE` date as a jiff date. `None` outside jiff's range (years −9999 to
/// 9999), which chrono's is wider than.
fn civil_date(date: chrono::NaiveDate) -> Option<jiff::civil::Date> {
    use chrono::Datelike as _;
    jiff::civil::Date::new(
        i16::try_from(date.year()).ok()?,
        i8::try_from(date.month()).ok()?,
        i8::try_from(date.day()).ok()?,
    )
    .ok()
}

/// A `DUE` wall clock as a jiff civil datetime, to the nanosecond. chrono
/// spells a leap second as a nanosecond count past 999 999 999, which jiff
/// has no room for: that one is read as the last nanosecond of its second.
fn civil_datetime(wall: NaiveDateTime) -> Option<jiff::civil::DateTime> {
    use chrono::Timelike as _;
    let time = jiff::civil::Time::new(
        i8::try_from(wall.hour()).ok()?,
        i8::try_from(wall.minute()).ok()?,
        i8::try_from(wall.second()).ok()?,
        i32::try_from(wall.nanosecond().min(999_999_999)).ok()?,
    )
    .ok()?;
    Some(civil_date(wall.date())?.to_datetime(time))
}

/// A UTC `DUE` (`…Z`) as a jiff instant, to the nanosecond.
fn utc_timestamp(at: DateTime<chrono::Utc>) -> Option<jiff::Timestamp> {
    let nanos = at.timestamp_subsec_nanos().min(999_999_999);
    jiff::Timestamp::new(at.timestamp(), i32::try_from(nanos).ok()?).ok()
}

/// An instant as the chrono UTC value `icalendar`'s setters take, to the
/// nanosecond: the inverse of [`utc_timestamp`]. `None` never happens in
/// practice, since chrono's range is wider than jiff's.
fn ical_utc(at: jiff::Timestamp) -> Option<DateTime<chrono::Utc>> {
    // jiff gives a negative instant's fraction the instant's sign; chrono
    // wants it non-negative, with the second below.
    let (secs, nanos) = match at.subsec_nanosecond() {
        nanos if nanos < 0 => (at.as_second().checked_sub(1)?, nanos + 1_000_000_000),
        nanos => (at.as_second(), nanos),
    };
    DateTime::from_timestamp(secs, u32::try_from(nanos).ok()?)
}

// ── What the writes put on a VTODO ──────────────────────────────────────────
//
// Pure, with the clock passed in, so the bytes each write produces are pinned
// literally (`the_written_due_and_completed_lines_are_byte_identical`): until
// #1696 they were inline in `Worker::create` and `handle`, on chrono's clock.

/// The VTODO [`create_task`] writes: UID, SUMMARY, `STATUS:NEEDS-ACTION`, the
/// three stamps at `now`, and the due if there is one.
fn new_todo(
    uid: &str,
    summary: &str,
    due: Option<&jiff::ZonedDateTime>,
    now: jiff::Timestamp,
) -> Todo {
    let mut todo = Todo::new();
    todo.uid(uid);
    todo.summary(summary);
    todo.status(TodoStatus::NeedsAction);
    stamp_now(&mut todo, now);
    if let Some(due) = due {
        set_due(&mut todo, due);
    }
    todo
}

/// What [`edit_task`] changes on the VTODO it read back: SUMMARY, and the
/// `DUE`, which `None` removes. Every other property is kept.
fn edit_todo(todo: &mut Todo, summary: &str, due: Option<&jiff::ZonedDateTime>) {
    todo.summary(summary);
    match due {
        Some(due) => set_due(todo, due),
        None => {
            todo.remove_due();
        }
    }
}

/// What [`set_completed`] changes on the VTODO it read back: on the way to
/// done `STATUS:COMPLETED`, `PERCENT-COMPLETE:100` and `COMPLETED` at `now`;
/// on the way back, icalendar's `mark_uncompleted`.
fn complete_todo(todo: &mut Todo, completed: bool, now: jiff::Timestamp) {
    if completed {
        todo.status(TodoStatus::Completed);
        todo.percent_complete(100);
        if let Some(now) = ical_utc(now) {
            todo.completed(now);
        }
    } else {
        todo.mark_uncompleted();
    }
}

/// Write `due` as the UTC instant it names (`DUE:YYYYMMDDTHHMMSSZ`), in
/// icalendar's own spelling of a UTC `DATE-TIME`, whatever zone `due` carries:
/// a date-only pick is the first instant of that day, as it always was.
fn set_due(todo: &mut Todo, due: &jiff::ZonedDateTime) {
    if let Some(utc) = ical_utc(due.timestamp()) {
        todo.due(DatePerhapsTime::DateTime(CalendarDateTime::Utc(utc)));
    } else {
        tracing::warn!(%due, "tasks: a due chrono cannot hold; DUE left as it was");
    }
}

fn stamp_now(todo: &mut Todo, now: jiff::Timestamp) {
    let Some(now) = ical_utc(now) else {
        return;
    };
    todo.add_property("DTSTAMP", format_utc(now).as_str());
    todo.add_property("CREATED", format_utc(now).as_str());
    todo.add_property("LAST-MODIFIED", format_utc(now).as_str());
}

fn bump_last_modified(todo: &mut Todo, now: jiff::Timestamp) {
    let Some(now) = ical_utc(now) else {
        return;
    };
    todo.add_property("LAST-MODIFIED", format_utc(now).as_str());
    todo.add_property("DTSTAMP", format_utc(now).as_str());
}

fn format_utc(dt: chrono::DateTime<chrono::Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

fn wrap(todo: &Todo) -> String {
    let mut cal = Calendar::new();
    cal.push(todo.clone());
    cal.to_string()
}

/// Write `~/.config/evolution/sources/trollshell-tasks.source` if it
/// doesn't already exist, then ping EDS's `SourceManager.Reload` so the
/// registry picks it up immediately. Idempotent and best-effort — if
/// gdbus isn't on $PATH we just return the file-write result.
fn ensure_default_local_list() -> anyhow::Result<()> {
    let home = std::env::var("HOME").map_err(|e| anyhow::anyhow!("HOME unset: {e}"))?;
    let xdg_config = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{home}/.config"));
    let sources_dir = std::path::PathBuf::from(xdg_config).join("evolution/sources");
    let src_path = sources_dir.join("trollshell-tasks.source");
    if src_path.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(&sources_dir)?;
    std::fs::write(
        &src_path,
        "[Data Source]\nDisplayName=Trollshell Tasks\nEnabled=true\nParent=local-stub\n\n\
         [Task List]\nBackendName=local\nColor=#e6194b\nSelected=true\n",
    )?;
    // Best-effort: SourceManager.Reload picks up our .source immediately.
    // EDS also inotify-watches the dir, so missing this is recoverable —
    // the source shows up on the next refresh tick either way.
    let _ = std::process::Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.gnome.evolution.dataserver.Sources5",
            "--object-path",
            "/org/gnome/evolution/dataserver/SourceManager",
            "--method",
            "org.gnome.evolution.dataserver.SourceManager.Reload",
        ])
        .output();
    Ok(())
}

fn generate_uid() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("trollshell-{}-{nanos}-{n}", std::process::id())
}

// ── Display helpers used by the widget (unchanged from the prior impl) ──────

/// Format a task's due for an `AdwActionRow` subtitle. Empty string when
/// the task has no due.
///
/// "Today" is [`today_for_due`] at now in the zone the host has now
/// ([`fresh_system_zone`](crate::calendar::fresh_system_zone), reread past
/// jiff's cache of it): for a date-only due, that zone's date; for a timed
/// one, now's date in the due's own zone (the pass's). The first pass after
/// a zone change republishes the list in the new zone (`needs_publish`), so
/// a timed due is in the old zone for one pass at most. Until #1696 "today"
/// was chrono's `Local`, read afresh, for both.
///
/// One clock read per call: a list labels its tasks with [`format_due_at`]
/// at one read instead, as the sidebar's rows do since #1719.
#[must_use]
pub fn format_due(task: &Task) -> String {
    format_due_at(
        task,
        &jiff::Timestamp::now().to_zoned_datetime(crate::calendar::fresh_system_zone()),
    )
}

/// [`format_due`] at `now`, the instant in the zone the host has now: "today"
/// is [`today_for_due`]'s. For a caller that labels several tasks, which
/// reads the clock once and labels each at that one read: the sidebar's rows
/// (`widgets::tasks` in `trollshell`) read it once per render, on a publish
/// and on their day tick (#1719). Also the seam that tests which zone "today"
/// is read in without the real clock or the host's zone.
#[must_use]
pub fn format_due_at(task: &Task, now: &jiff::ZonedDateTime) -> String {
    let Some(due) = &task.due else {
        return String::new();
    };
    format_due_on(task, today_for_due(due, task.due_all_day, now))
}

/// The date a due's label ([`format_due`], [`format_due_at`]) compares the
/// due's own date against as "today", at `now` (the instant in the zone the
/// host has now). The label's rule only: the due picker's seeding
/// (`widgets::tasks` in `trollshell`) reads "today" as `now`'s date for every
/// due, since it shows no clock and saves the day's midnight in `now`'s zone
/// (#1717 review).
///
/// - **Date-only** (`all_day`): `now`'s own date. Such a due names a date,
///   not an instant; a pass holds it as that date's first instant in the zone
///   the pass read, so `due`'s date in that zone is the date the `DUE` names,
///   in any zone the host is in now. Comparing it against the pass's zone's
///   today instead read a day off after a host time-zone change, until the
///   next pass republished the list in the new zone, whenever the two zones'
///   dates differed (#1716): with a Berlin pass's list, at 19:00 on the 16th
///   in New York, `DUE;VALUE=DATE:20261217` was labelled "Today" (New York's
///   "Tomorrow"). `main` before #1696 read chrono's `Local` afresh, which is
///   right for these. Not the due reread in `now`'s zone either: the 17th's
///   Berlin midnight is 18:00 on the 16th in New York.
/// - **Timed**: `now`'s date in the due's own zone. Its label carries its
///   wall clock, which reads in that zone, so "Today, 06:00" is one zone's
///   date and clock. After a host zone change that zone is the old one until
///   the next pass (`needs_publish`), as #1715 left it.
///
/// **Where the two rules show.** They differ only for a label drawn from a
/// list an old zone's pass published, after a host time-zone change and
/// before the next pass republishes the list in the new zone. From that
/// pass on, every due carries the zone the host is in, and both rules read
/// the same today. The sidebar's rows are drawn on a publish, which in that
/// window is the next pass's, so a publish alone does not show the difference
/// (the #1717 review). They are also drawn without one: on their day tick
/// since #1719, which sees a zone change that moves the date within a
/// minute, and so can run before the next pass (an EDS push, a sidebar open
/// or the 5-minute poll); and when a monitor hot-plug rebuilds the sidebar.
/// On those draws a date-only due's "today" has to be the host's.
#[must_use]
pub fn today_for_due(
    due: &jiff::ZonedDateTime,
    all_day: bool,
    now: &jiff::ZonedDateTime,
) -> jiff::civil::Date {
    if all_day {
        now.date()
    } else {
        now.timestamp()
            .to_zoned_datetime(due.time_zone().clone())
            .date()
    }
}

/// [`format_due`] with "today" supplied, so the labels can be tested
/// without depending on the real date. Calendar-date arithmetic on
/// [`jiff::civil::Date`]s throughout, never elapsed time, so the length of a
/// DST day cannot shift a label. Byte for byte what the chrono version wrote
/// (#1696): `format_due_matches_the_chrono_labels_literally`.
fn format_due_on(task: &Task, today: jiff::civil::Date) -> String {
    let Some(due) = &task.due else {
        return String::new();
    };
    let due_date = due.date();
    let delta_days = days_between(today, due_date);
    let day_label_str = day_label(due_date, today);

    if delta_days < 0 {
        return overdue_label(delta_days, &day_label_str);
    }
    if task.due_all_day {
        return day_label_str;
    }
    format!("{day_label_str}, {}", due.strftime("%H:%M"))
}

fn overdue_label(delta_days: i64, day_label_str: &str) -> String {
    match delta_days {
        -1 => "Overdue \u{00b7} Yesterday".to_string(),
        d if d > -7 => format!("Overdue \u{00b7} {} days ago", -d),
        _ => format!("Overdue \u{00b7} {day_label_str}"),
    }
}

// `day_label` (the "Today"/"Tomorrow"/"Mon 14 Apr" formatter) now lives in
// `crate::eds_labels` as `short_date` (#1172) — this was a byte-identical
// copy of that same body, imported under its old name at the top of this
// file so every call site below is unchanged.

#[cfg(test)]
mod tests {
    use super::*;

    fn task_with(due: Option<jiff::ZonedDateTime>) -> Task {
        Task {
            uid: "u".into(),
            summary: "s".into(),
            description: None,
            due,
            due_all_day: false,
            status: TaskStatus::NeedsAction,
            list_uid: "l".into(),
            list_name: "L".into(),
        }
    }

    #[test]
    fn sort_dated_before_undated() {
        let now = jiff::ZonedDateTime::now();
        let hours = |h: i64| {
            now.checked_add(jiff::SignedDuration::from_hours(h))
                .unwrap()
        };
        let mut v = [
            task_with(None),
            task_with(Some(hours(48))),
            task_with(Some(hours(-24))),
        ];
        v.sort_by(sort_tasks);
        assert_eq!(v[0].due, Some(hours(-24)));
        assert_eq!(v[1].due, Some(hours(48)));
        assert!(v[2].due.is_none());
    }

    #[test]
    fn parse_drops_completed() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
                    BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Done\r\nSTATUS:COMPLETED\r\nEND:VTODO\r\n\
                    END:VCALENDAR\r\n";
        assert!(parse_one(body, "l", "L", &jiff::tz::TimeZone::UTC).is_none());
    }

    #[test]
    fn parse_keeps_needs_action() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
                    BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Live\r\nSTATUS:NEEDS-ACTION\r\nEND:VTODO\r\n\
                    END:VCALENDAR\r\n";
        let t = parse_one(body, "l", "L", &jiff::tz::TimeZone::UTC).unwrap();
        assert_eq!(t.uid, "a");
        assert_eq!(t.summary, "Live");
        assert_eq!(t.status, TaskStatus::NeedsAction);
    }

    #[test]
    fn parse_drops_percent_complete_100() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
                    BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Hidden\r\nPERCENT-COMPLETE:100\r\nEND:VTODO\r\n\
                    END:VCALENDAR\r\n";
        assert!(parse_one(body, "l", "L", &jiff::tz::TimeZone::UTC).is_none());
    }

    #[test]
    fn parse_description_present() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
                    BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Task\r\nDESCRIPTION:Some note\r\nEND:VTODO\r\n\
                    END:VCALENDAR\r\n";
        let t = parse_one(body, "l", "L", &jiff::tz::TimeZone::UTC).unwrap();
        assert_eq!(t.description, Some("Some note".to_string()));
    }

    #[test]
    fn parse_description_absent_is_none() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
                    BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Task\r\nEND:VTODO\r\n\
                    END:VCALENDAR\r\n";
        let t = parse_one(body, "l", "L", &jiff::tz::TimeZone::UTC).unwrap();
        assert_eq!(t.description, None);
    }

    #[test]
    fn parse_description_whitespace_only_is_none() {
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
                    BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Task\r\nDESCRIPTION:   \r\nEND:VTODO\r\n\
                    END:VCALENDAR\r\n";
        let t = parse_one(body, "l", "L", &jiff::tz::TimeZone::UTC).unwrap();
        assert_eq!(t.description, None);
    }

    /// Every due of one pass is read in the zone the pass was handed
    /// ([`fresh_system_zone`](crate::calendar::fresh_system_zone)), not in the
    /// system zone (#1703 review): a floating `DUE` and a date-only one land
    /// at their wall clock and their midnight in +03:17, a zone the test
    /// process is not in. Each due used to read jiff's system zone itself,
    /// whose process-wide cache another thread can reset between two tasks,
    /// so one pass could read two zones.
    #[test]
    fn every_due_of_a_pass_is_read_in_the_zone_it_was_handed() {
        let handed = jiff::tz::Offset::from_seconds(3 * 3_600 + 17 * 60)
            .unwrap()
            .to_time_zone();
        let at_in = |tz: &jiff::tz::TimeZone, hour: i8| {
            tz.to_timestamp(jiff::civil::date(2026, 7, 22).at(hour, 0, 0, 0))
                .unwrap()
                .as_second()
        };
        assert_ne!(
            at_in(&jiff::tz::TimeZone::system(), 9),
            at_in(&handed, 9),
            "fixture: the system zone reads 09:00 at another instant"
        );
        let due = |line: &str| {
            let body = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
                 BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Task\r\n{line}\r\nEND:VTODO\r\n\
                 END:VCALENDAR\r\n"
            );
            parse_one(&body, "l", "L", &handed)
                .and_then(|t| t.due)
                .map(|due| (due.timestamp().as_second(), due.offset()))
        };
        // Since #1696 a due also carries that zone, so it shows in it.
        let shown_in = handed.to_offset(jiff::Timestamp::UNIX_EPOCH);
        assert_eq!(
            due("DUE:20260722T090000"),
            Some((at_in(&handed, 9), shown_in))
        );
        assert_eq!(
            due("DUE;VALUE=DATE:20260722"),
            Some((at_in(&handed, 0), shown_in))
        );
    }

    /// **The first pass after a host zone change republishes the list**
    /// (#1715 review, MED). The review's run: a task due
    /// `DUE:20261217T050000Z` (00:00 on the 17th in New York) was last
    /// published by a pass in Berlin, and the host moved to New York. The New
    /// York pass reads the due at the same instant, so [`Task`]'s equality
    /// (the instant alone) called the two lists equal, nothing was published,
    /// and the list kept Berlin's zone until some task changed: at 19:00 on
    /// the 16th in New York (01:00 on the 17th in Berlin) the due read "Today,
    /// 06:00", and the edit popover opened on "Today" and saved it a day early
    /// (the picker's half is `widgets::tasks`'
    /// `a_due_republished_in_the_new_zone_seeds_tomorrow_and_saves_unchanged`).
    /// [`needs_publish`] compares the zones too, so that pass republishes, and
    /// the label then reads New York's today: "Tomorrow, 00:00".
    ///
    /// Two reads of one zone compare equal, so a pass in an unchanged zone
    /// publishes nothing: two lookups of a tzdb zone, two reads of the host's
    /// own ([`fresh_system_zone`](crate::calendar::fresh_system_zone), which
    /// drops jiff's cache and rereads it), and one POSIX rule parsed twice.
    #[test]
    fn the_first_pass_after_a_zone_change_republishes_the_list() {
        let Some([berlin, new_york]) = tzdb_zones_or_skip(["Europe/Berlin", "America/New_York"])
        else {
            return;
        };
        let body = vtodo_with("DUE:20261217T050000Z");
        let pass = |zone: &jiff::tz::TimeZone| {
            vec![parse_one(&body, "l", "L", zone).expect("a live task")]
        };
        let published = pass(&berlin);
        let scanned = pass(&new_york);
        assert_eq!(
            published, scanned,
            "fixture: the due is one instant, so the lists compare equal"
        );
        assert!(
            needs_publish(&published, &scanned),
            "a pass in New York republishes a list a Berlin pass published"
        );

        let now = "2026-12-17T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(new_york.clone());
        assert_eq!(
            format_due_at(&published[0], &now),
            "Today, 06:00",
            "fixture: the list the Berlin pass left reads Berlin's today"
        );
        assert_eq!(
            format_due_at(&scanned[0], &now),
            "Tomorrow, 00:00",
            "the republished list reads New York's today"
        );

        assert!(
            !needs_publish(
                &scanned,
                &pass(&jiff::tz::TimeZone::get("America/New_York").unwrap())
            ),
            "two lookups of one tzdb zone"
        );
        let host = pass(&crate::calendar::fresh_system_zone());
        assert!(
            !needs_publish(&host, &pass(&crate::calendar::fresh_system_zone())),
            "two reads of the host's zone"
        );
        let cet = || jiff::tz::TimeZone::posix(CET).unwrap();
        assert!(
            !needs_publish(&pass(&cet()), &pass(&cet())),
            "one POSIX rule, parsed twice"
        );
    }

    /// The POSIX rule for New York's current clocks, [`CET`]'s
    /// counterpart for the #1716 scenario: no tzdata needed.
    const EST: &str = "EST5EDT,M3.2.0,M11.1.0";

    /// **A date-only due reads "today" where the host is now, not in the zone
    /// its list was published in** (#1716). The #1715 review round's
    /// scenario: a Berlin pass published the list, the host is now in New
    /// York at 19:00 on the 16th (01:00 on the 17th in Berlin), and no New
    /// York pass has run yet. Each date-only due reads New York's labels from
    /// either pass's list: the 16th "Today", the 17th "Tomorrow", the 18th
    /// "Fri 18 Dec". Against Berlin's today, as #1715 read them, the Berlin
    /// list said "Overdue · Yesterday", "Today" and "Tomorrow". A timed due
    /// keeps #1715's rule, its own zone's today: the Berlin list's
    /// `DUE:20261217T050000Z` still reads "Today, 06:00" until the New York
    /// pass republishes it as "Tomorrow, 00:00".
    ///
    /// POSIX rules for both zones, so this runs without tzdata.
    #[test]
    fn a_date_only_due_reads_today_where_the_host_is_now() {
        let berlin = jiff::tz::TimeZone::posix(CET).unwrap();
        let new_york = jiff::tz::TimeZone::posix(EST).unwrap();
        let read_in = |zone: &jiff::tz::TimeZone, line: &str| {
            parse_one(&vtodo_with(line), "l", "L", zone).expect("a live task")
        };
        let now = "2026-12-17T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(new_york.clone());
        assert_eq!(
            (
                now.date(),
                now.hour(),
                now.with_time_zone(berlin.clone()).date()
            ),
            (
                jiff::civil::date(2026, 12, 16),
                19,
                jiff::civil::date(2026, 12, 17)
            ),
            "fixture: 19:00 on the 16th in New York, the 17th in Berlin"
        );
        let seventeenth = read_in(&berlin, "DUE;VALUE=DATE:20261217")
            .due
            .expect("a due");
        assert_eq!(
            (
                seventeenth.date(),
                seventeenth.with_time_zone(new_york.clone()).date()
            ),
            (
                jiff::civil::date(2026, 12, 17),
                jiff::civil::date(2026, 12, 16)
            ),
            "fixture: the Berlin pass's 17th is the 17th in its own zone, and the 16th reread in \
             New York's"
        );

        for (line, want) in [
            ("DUE;VALUE=DATE:20261216", "Today"),
            ("DUE;VALUE=DATE:20261217", "Tomorrow"),
            ("DUE;VALUE=DATE:20261218", "Fri 18 Dec"),
        ] {
            assert_eq!(
                format_due_at(&read_in(&berlin, line), &now),
                want,
                "{line}, in the list the Berlin pass published"
            );
            assert_eq!(
                format_due_at(&read_in(&new_york, line), &now),
                want,
                "{line}, in the list a New York pass publishes"
            );
        }

        let timed = "DUE:20261217T050000Z";
        assert_eq!(
            format_due_at(&read_in(&berlin, timed), &now),
            "Today, 06:00",
            "a timed due in the Berlin pass's list still reads Berlin's today and clock"
        );
        assert_eq!(
            format_due_at(&read_in(&new_york, timed), &now),
            "Tomorrow, 00:00",
            "a timed due in a New York pass's list"
        );
    }

    const DUE_LABEL_CHILD: &str = "HYTTE_1716_DUE_LABEL_CHILD";
    const DUE_LABEL_CHILD_OK: &str = "hytte-1716-due-label-child-reached-the-end";

    /// A `TZif` file (RFC 8536, version 1) for a zone `utoff` seconds east of
    /// UTC all year: no transitions, one local time type. What a re-exec'd
    /// child's `TZ` names, so the system zone can change under a running
    /// process without any tzdata; `calendar`'s tests write the same.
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

    /// **[`format_due`] reads a date-only due's "today" in the zone the host
    /// has now** (#1716): not in the zone the due was read in, and not in the
    /// one jiff cached. The child runs with `TZ` naming a scratch `TZif` file
    /// at +12:00, as `/etc/localtime` names the host's, and reads a date-only
    /// due there (the published list). Then the file becomes −12:00, and jiff
    /// still holds +12:00 (the child checks it). The two zones are a day apart
    /// at every instant, so a due on −12:00's tomorrow reads "Tomorrow" only
    /// if `format_due` rereads the zone and reads the due's today there;
    /// either other reading says "Today". [`format_due_at`]'s own rule is
    /// `a_date_only_due_reads_today_where_the_host_is_now`; this is the real
    /// clock and zone read wired to it.
    #[test]
    fn format_due_reads_a_date_only_today_in_the_zone_the_host_has_now() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let zone = dir.path().join("localtime");
        std::fs::write(&zone, fixed_offset_tzif(12 * 3_600)).expect("write the zone");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "--nocapture",
                "--test-threads=1",
                "tasks::tests::due_label_child",
            ])
            .env("TZ", &zone)
            .env(DUE_LABEL_CHILD, &zone)
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(DUE_LABEL_CHILD_OK),
            "--- stdout ---\n{stdout}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The child half of the test above; a no-op outside its child. A run
    /// that crosses midnight in −12:00 while it formats starts over.
    #[test]
    fn due_label_child() {
        let Some(zone) = std::env::var_os(DUE_LABEL_CHILD) else {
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
            let task = Task {
                due: Some(crate::calendar::local_midnight(
                    on.tomorrow().expect("in range"),
                    &published,
                )),
                due_all_day: true,
                ..task_with(None)
            };
            let label = format_due(&task);
            if today() != on {
                continue;
            }
            assert_eq!(label, "Tomorrow", "-12:00's tomorrow, read in -12:00");
            println!("{DUE_LABEL_CHILD_OK}");
            return;
        }
        panic!("the clock crossed midnight in -12:00 on three runs");
    }

    #[test]
    fn format_due_no_due_is_empty() {
        assert_eq!(format_due(&task_with(None)), "");
    }

    #[test]
    fn format_due_overdue_prefixed() {
        // The 2026 EU transitions plus an ordinary day: on the fall-back day
        // `now - 24 h` can land on the same date, which is what this test
        // used to build "yesterday" from.
        for (y, m, d) in [(2026, 3, 29), (2026, 10, 25), (2026, 6, 10)] {
            let today = jiff::civil::date(y, m, d);
            let yesterday = today.yesterday().unwrap();
            let due = jiff::tz::TimeZone::system()
                .to_ambiguous_zoned_datetime(yesterday.at(12, 0, 0, 0))
                .earlier()
                .unwrap();
            let s = format_due_on(
                &Task {
                    due_all_day: true,
                    ..task_with(Some(due))
                },
                today,
            );
            assert_eq!(s, "Overdue \u{00b7} Yesterday", "today = {today}");
        }
    }

    /// A VTODO with `line` as its only date property, as libecal hands one.
    fn vtodo_with(line: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//\r\n\
             BEGIN:VTODO\r\nUID:a\r\nSUMMARY:Task\r\n{line}\r\nEND:VTODO\r\n\
             END:VCALENDAR\r\n"
        )
    }

    /// The POSIX rule for Europe/Berlin's current clocks, the zone the
    /// literals below were recorded in on `main` before #1696 (under that
    /// `TZ`, through chrono's `Local`): no tzdata needed, and no tzdb release
    /// can move it.
    const CET: &str = "CET-1CEST,M3.5.0,M10.5.0/3";

    /// The `DUE` shapes the literals below cover, each as libecal hands it:
    /// date-only, floating, UTC, a `TZID` (a plain IANA name) and libical's
    /// prefixed one in its own zone's fold, a date-only due on a fall-back
    /// day and on a spring-forward day, and a floating time in the fold.
    const DUE_SHAPES: [&str; 8] = [
        "DUE;VALUE=DATE:20260722",
        "DUE:20260722T090000",
        "DUE:20260722T090000Z",
        "DUE;TZID=America/New_York:20260722T090000",
        "DUE;TZID=/freeassociation.sourceforge.net/Europe/Berlin:20261025T023000",
        "DUE;VALUE=DATE:20261025",
        "DUE:20261025T023000",
        "DUE;VALUE=DATE:20260329",
    ];

    /// `line`'s task, read in [`CET`]. The two `TZID` rows need the host
    /// tzdb: `None` (with a skip line) where there is none, a failure under
    /// `TROLLSHELL_REQUIRE_TZDATA=1` (#1595).
    fn cet_task(line: &str) -> Option<Task> {
        if line.contains("TZID=") {
            tzdb_zones_or_skip(["America/New_York", "Europe/Berlin"])?;
        }
        let cet = jiff::tz::TimeZone::posix(CET).unwrap();
        Some(parse_one(&vtodo_with(line), "l", "L", &cet).expect("a live task"))
    }

    /// The eight "today"s [`DUE_LABELS`] are read on: on, before, after, a
    /// few days on, far on, far before, and the EU fall-back day and the day
    /// after it.
    const LABEL_TODAYS: [(i16, i8, i8); 8] = [
        (2026, 7, 22),
        (2026, 7, 21),
        (2026, 7, 23),
        (2026, 7, 25),
        (2026, 8, 5),
        (2026, 7, 1),
        (2026, 10, 25),
        (2026, 10, 26),
    ];

    /// Each [`DUE_SHAPES`] task's label on each of [`LABEL_TODAYS`], as the
    /// chrono version wrote it on `main` before #1696.
    const DUE_LABELS: [(&str, [&str; 8]); 8] = [
        (
            DUE_SHAPES[0],
            [
                "Today",
                "Tomorrow",
                "Overdue \u{b7} Yesterday",
                "Overdue \u{b7} 3 days ago",
                "Overdue \u{b7} Wed 22 Jul",
                "Wed 22 Jul",
                "Overdue \u{b7} Wed 22 Jul",
                "Overdue \u{b7} Wed 22 Jul",
            ],
        ),
        (
            DUE_SHAPES[1],
            [
                "Today, 09:00",
                "Tomorrow, 09:00",
                "Overdue \u{b7} Yesterday",
                "Overdue \u{b7} 3 days ago",
                "Overdue \u{b7} Wed 22 Jul",
                "Wed 22 Jul, 09:00",
                "Overdue \u{b7} Wed 22 Jul",
                "Overdue \u{b7} Wed 22 Jul",
            ],
        ),
        (
            DUE_SHAPES[2],
            [
                "Today, 11:00",
                "Tomorrow, 11:00",
                "Overdue \u{b7} Yesterday",
                "Overdue \u{b7} 3 days ago",
                "Overdue \u{b7} Wed 22 Jul",
                "Wed 22 Jul, 11:00",
                "Overdue \u{b7} Wed 22 Jul",
                "Overdue \u{b7} Wed 22 Jul",
            ],
        ),
        (
            DUE_SHAPES[3],
            [
                "Today, 15:00",
                "Tomorrow, 15:00",
                "Overdue \u{b7} Yesterday",
                "Overdue \u{b7} 3 days ago",
                "Overdue \u{b7} Wed 22 Jul",
                "Wed 22 Jul, 15:00",
                "Overdue \u{b7} Wed 22 Jul",
                "Overdue \u{b7} Wed 22 Jul",
            ],
        ),
        (
            DUE_SHAPES[4],
            [
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Today, 02:30",
                "Overdue \u{b7} Yesterday",
            ],
        ),
        (
            DUE_SHAPES[5],
            [
                "Sun 25 Oct",
                "Sun 25 Oct",
                "Sun 25 Oct",
                "Sun 25 Oct",
                "Sun 25 Oct",
                "Sun 25 Oct",
                "Today",
                "Overdue \u{b7} Yesterday",
            ],
        ),
        (
            DUE_SHAPES[6],
            [
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Sun 25 Oct, 02:30",
                "Today, 02:30",
                "Overdue \u{b7} Yesterday",
            ],
        ),
        (DUE_SHAPES[7], ["Overdue \u{b7} Sun 29 Mar"; 8]),
    ];

    /// **The byte-identity pin for the due labels (#1696).** Every
    /// [`DUE_SHAPES`] task's [`format_due_on`] label on eight "today"s
    /// (before, on, after, a week out, far out, the DST days), as literals
    /// the chrono version wrote for the same tasks on `main`: "Today",
    /// "Tomorrow", the weekday form, `, HH:MM` for a timed due (in the
    /// viewer's zone, so a UTC 09:00 reads 11:00), and the three overdue
    /// forms. The weekday numbering, the tables, `%H:%M` and the day count
    /// across a DST change are each a row here.
    #[test]
    fn format_due_matches_the_chrono_labels_literally() {
        for (line, labels) in DUE_LABELS {
            let Some(task) = cet_task(line) else {
                continue;
            };
            for ((y, m, d), want) in LABEL_TODAYS.into_iter().zip(labels) {
                let today = jiff::civil::date(y, m, d);
                assert_eq!(format_due_on(&task, today), want, "{line}, today {today}");
            }
        }
    }

    /// **The byte-identity pin for what the writes put on a VTODO (#1696).**
    /// Each [`DUE_SHAPES`] due, read in [`CET`] and written back by
    /// [`edit_todo`] (what the edit popover's Save sends) and by [`new_todo`]
    /// (the create popover's Add), is the `DUE` line the chrono version
    /// wrote for it on `main`: always the UTC instant, `DUE:…Z`. `None`
    /// removes it on an edit and writes none on a create; `COMPLETED` and
    /// the three stamps are the instant they were handed, in the same
    /// spelling; and a whole created VTODO is pinned, so a property gained or
    /// lost on the way reddens too.
    #[test]
    fn the_written_due_and_completed_lines_are_byte_identical() {
        let line_of = |todo: &Todo, key: &str| {
            wrap(todo)
                .lines()
                .find(|l| l.starts_with(key))
                .map(str::to_string)
        };
        for (line, want) in DUE_SHAPES.into_iter().zip([
            "DUE:20260721T220000Z",
            "DUE:20260722T070000Z",
            "DUE:20260722T090000Z",
            "DUE:20260722T130000Z",
            "DUE:20261025T003000Z",
            "DUE:20261024T220000Z",
            "DUE:20261025T003000Z",
            "DUE:20260328T230000Z",
        ]) {
            let Some(task) = cet_task(line) else {
                continue;
            };
            let due = task.due.expect("a due");
            let mut edited = vtodo_with(line)
                .parse::<Calendar>()
                .ok()
                .and_then(|cal| {
                    cal.components.into_iter().find_map(|c| match c {
                        CalendarComponent::Todo(t) => Some(t),
                        _ => None,
                    })
                })
                .expect("a VTODO");
            edit_todo(&mut edited, "Task", Some(&due));
            assert_eq!(
                line_of(&edited, "DUE").as_deref(),
                Some(want),
                "{line}, edited"
            );
            let created = new_todo("u", "s", Some(&due), jiff::Timestamp::UNIX_EPOCH);
            assert_eq!(
                line_of(&created, "DUE").as_deref(),
                Some(want),
                "{line}, created"
            );
            edit_todo(&mut edited, "Task", None);
            assert_eq!(line_of(&edited, "DUE"), None, "{line}: no date removes it");
        }

        let at = jiff::Timestamp::from_second(1_797_456_600).unwrap();
        let mut todo = Todo::new();
        complete_todo(&mut todo, true, at);
        assert_eq!(
            line_of(&todo, "COMPLETED").as_deref(),
            Some("COMPLETED:20261216T213000Z")
        );
        assert_eq!(
            line_of(&todo, "STATUS").as_deref(),
            Some("STATUS:COMPLETED")
        );
        assert_eq!(
            line_of(&todo, "PERCENT-COMPLETE").as_deref(),
            Some("PERCENT-COMPLETE:100")
        );
        complete_todo(&mut todo, false, at);
        assert_eq!(line_of(&todo, "COMPLETED"), None);
        assert_eq!(line_of(&todo, "STATUS"), None);

        let due = jiff::tz::TimeZone::posix(CET)
            .unwrap()
            .to_zoned_datetime(jiff::civil::date(2026, 12, 16).at(0, 0, 0, 0))
            .unwrap();
        assert_eq!(
            wrap(&new_todo("u-1", "Buy milk", Some(&due), at)),
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:ICALENDAR-RS\r\nCALSCALE:GREGORIAN\r\n\
             BEGIN:VTODO\r\nCREATED:20261216T213000Z\r\nDTSTAMP:20261216T213000Z\r\n\
             DUE:20261215T230000Z\r\nLAST-MODIFIED:20261216T213000Z\r\n\
             STATUS:NEEDS-ACTION\r\nSUMMARY:Buy milk\r\nUID:u-1\r\nEND:VTODO\r\n\
             END:VCALENDAR\r\n"
        );
        assert_eq!(
            line_of(&new_todo("u-1", "Buy milk", None, at), "DUE"),
            None,
            "no date writes none"
        );
        let mut bumped = Todo::new();
        bump_last_modified(&mut bumped, at);
        assert_eq!(
            (
                line_of(&bumped, "LAST-MODIFIED").as_deref(),
                line_of(&bumped, "DTSTAMP").as_deref()
            ),
            (
                Some("LAST-MODIFIED:20261216T213000Z"),
                Some("DTSTAMP:20261216T213000Z")
            )
        );
    }

    // ── A due on a DST transition (#1554, #1579) ─────────────────────────
    //
    // `dpt_to_zone` is the zone-parameterised half of `dpt_to_local`, so the
    // hermetic tests drive it with explicit jiff zones instead of the system
    // zone: IANA ones from the host tzdb (skipped without zoneinfo, failed
    // without it under `TROLLSHELL_REQUIRE_TZDATA=1`, #1595), and Havana's
    // 2026 rules as a POSIX string no tzdb release can change.
    // `a_due_on_a_transition_resolves_in_local` covers the system zone itself.

    use crate::calendar::local_midnight_tests::{havana, tzdb_zone_or_skip, tzdb_zones_or_skip};
    use jiff::tz::AmbiguousOffset;

    /// A due's wall clock as icalendar hands it back.
    fn naive(y: i32, m: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
    }

    /// The instant `y-m-d h:mi` UTC.
    fn utc(y: i16, m: i8, d: i8, h: i8, mi: i8) -> jiff::Timestamp {
        jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(y, m, d).at(h, mi, 0, 0))
            .unwrap()
    }

    fn date(y: i32, m: u32, d: u32) -> DatePerhapsTime {
        DatePerhapsTime::Date(chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap())
    }

    fn floating(at: NaiveDateTime) -> DatePerhapsTime {
        DatePerhapsTime::DateTime(CalendarDateTime::Floating(at))
    }

    fn with_tzid(tzid: &str, at: NaiveDateTime) -> DatePerhapsTime {
        DatePerhapsTime::DateTime(CalendarDateTime::WithTimezone {
            date_time: at,
            tzid: tzid.to_string(),
        })
    }

    /// `dpt_to_zone`'s answer as (UTC instant, all-day).
    fn due_in(dpt: DatePerhapsTime, tz: &jiff::tz::TimeZone) -> Option<(jiff::Timestamp, bool)> {
        dpt_to_zone(dpt, tz)
    }

    /// What `zone`'s own data says the wall clock `at` is: `"fold"`, `"gap"`
    /// or `"single"`. jiff's answer, not the rule's, so a fixture checked
    /// with it does not lean on the code under test.
    fn kind_of(zone: &jiff::tz::TimeZone, at: NaiveDateTime) -> &'static str {
        match zone
            .to_ambiguous_timestamp(civil_datetime(at).unwrap())
            .offset()
        {
            AmbiguousOffset::Fold { .. } => "fold",
            AmbiguousOffset::Gap { .. } => "gap",
            AmbiguousOffset::Unambiguous { .. } => "single",
        }
    }

    /// A date-only due on a day whose midnight happens twice or never keeps
    /// its date. Both used to be `None` (`.single()`), i.e. no due date.
    #[test]
    fn a_date_only_due_on_a_doubled_or_skipped_midnight_keeps_its_date() {
        let Some([santiago, berlin]) = tzdb_zones_or_skip(["America/Santiago", "Europe/Berlin"])
        else {
            return;
        };
        let havana = havana();
        assert_eq!(
            kind_of(&havana, naive(2026, 11, 1, 0, 0)),
            "fold",
            "fixture: Havana's 2026-11-01 midnight happens twice"
        );
        assert_eq!(
            kind_of(&santiago, naive(2026, 9, 6, 0, 0)),
            "gap",
            "fixture: Santiago's 2026-09-06 midnight never happens"
        );
        // The earlier midnight, 00:00 CDT.
        assert_eq!(
            due_in(date(2026, 11, 1), &havana),
            Some((utc(2026, 11, 1, 4, 0), true))
        );
        // The day's first instant, 01:00 −03.
        assert_eq!(
            due_in(date(2026, 9, 6), &santiago),
            Some((utc(2026, 9, 6, 4, 0), true))
        );
        // An ordinary day is local midnight.
        assert_eq!(
            due_in(date(2026, 6, 10), &berlin),
            Some((utc(2026, 6, 9, 22, 0), true))
        );
    }

    /// A floating due inside a fold is its first occurrence, and one in a gap
    /// is read with the offset before it (RFC 5545 §3.3.5, #1490). Both used
    /// to be `None`.
    #[test]
    fn a_floating_due_in_a_fold_or_a_gap_keeps_its_time() {
        let Some(berlin) = tzdb_zone_or_skip("Europe/Berlin") else {
            return;
        };
        // 02:30 CEST, not the CET repeat at 01:30Z.
        assert_eq!(
            due_in(floating(naive(2026, 10, 25, 2, 30)), &berlin),
            Some((utc(2026, 10, 25, 0, 30), false))
        );
        // Read at +01:00: 03:30 CEST.
        assert_eq!(
            due_in(floating(naive(2026, 3, 29, 2, 30)), &berlin),
            Some((utc(2026, 3, 29, 1, 30), false))
        );
        // Off a transition, unchanged.
        assert_eq!(
            due_in(floating(naive(2026, 7, 22, 11, 30)), &berlin),
            Some((utc(2026, 7, 22, 9, 30), false))
        );
    }

    /// A `TZID` the tzdb does not know (a Windows zone name, say) falls back
    /// to the viewer's zone, by the same rule as a floating time. It used to
    /// be `.single()` too. A `TZID` it does know is still read in that zone.
    #[test]
    fn a_due_in_an_unresolvable_tzid_is_read_like_a_floating_one() {
        const UNKNOWN: &str = "W. Europe Standard Time";
        let Some(berlin) = tzdb_zone_or_skip("Europe/Berlin") else {
            return;
        };
        assert!(
            jiff::tz::TimeZone::get(bare_tzid(UNKNOWN)).is_err(),
            "fixture: the tzdb must not know this TZID"
        );
        assert_eq!(
            due_in(with_tzid(UNKNOWN, naive(2026, 10, 25, 2, 30)), &berlin),
            Some((utc(2026, 10, 25, 0, 30), false))
        );
        assert_eq!(
            due_in(with_tzid(UNKNOWN, naive(2026, 3, 29, 2, 30)), &berlin),
            Some((utc(2026, 3, 29, 1, 30), false))
        );
        // 09:00 EDT, whatever the viewer's zone.
        assert_eq!(
            due_in(
                with_tzid("America/New_York", naive(2026, 7, 22, 9, 0)),
                &berlin
            ),
            Some((utc(2026, 7, 22, 13, 0), false))
        );
    }

    /// libical's `/freeassociation.sourceforge.net/<IANA>` `TZID` (what Evolution
    /// writes) is read in its IANA zone, on an ordinary day and in a fold, and
    /// an unknown zone behind the prefix still falls back to the viewer (#1590).
    #[test]
    fn a_libical_prefixed_tzid_resolves_like_its_plain_iana_name() {
        let Some(berlin) = tzdb_zone_or_skip("Europe/Berlin") else {
            return;
        };
        for prefix in [
            "/freeassociation.sourceforge.net/",
            "/freeassociation.sourceforge.net/Tzfile/",
        ] {
            let tzid = format!("{prefix}America/Chicago");
            assert!(
                jiff::tz::TimeZone::get(&tzid).is_err(),
                "fixture: the tzdb must not know {tzid} as it is spelled"
            );
            // An ordinary day: 09:00 CDT, the same as the plain name.
            let ordinary = due_in(with_tzid(&tzid, naive(2026, 7, 22, 9, 0)), &berlin);
            assert_eq!(
                ordinary,
                due_in(
                    with_tzid("America/Chicago", naive(2026, 7, 22, 9, 0)),
                    &berlin
                ),
                "{tzid}, ordinary"
            );
            assert_eq!(ordinary, Some((utc(2026, 7, 22, 14, 0), false)));
            // Chicago's fold, 01:30 CDT, its first occurrence: 06:30Z.
            assert_eq!(
                due_in(with_tzid(&tzid, naive(2026, 11, 1, 1, 30)), &berlin),
                Some((utc(2026, 11, 1, 6, 30), false)),
                "{tzid}, fold"
            );
            // An unknown zone behind the prefix is read in the viewer's zone.
            let unknown = format!("{prefix}Nowhere/Atlantis");
            assert_eq!(
                due_in(with_tzid(&unknown, naive(2026, 7, 22, 9, 0)), &berlin),
                Some((utc(2026, 7, 22, 7, 0), false)),
                "{unknown}"
            );
        }
    }

    /// #1694: a `TZID` is matched without regard to case, as jiff matches a
    /// zone name. chrono-tz matched it exactly, so `TZID=america/chicago`
    /// used to fall back to the viewer's zone.
    #[test]
    fn a_tzid_matches_its_zone_without_regard_to_case() {
        let Some(berlin) = tzdb_zone_or_skip("Europe/Berlin") else {
            return;
        };
        let at = naive(2026, 11, 1, 1, 30);
        let want = Some((utc(2026, 11, 1, 6, 30), false));
        assert_eq!(
            due_in(floating(at), &berlin),
            Some((utc(2026, 11, 1, 0, 30), false)),
            "fixture: the viewer's own reading is another instant"
        );
        for tzid in [
            "America/Chicago",
            "america/chicago",
            "AMERICA/CHICAGO",
            "/freeassociation.sourceforge.net/america/chicago",
        ] {
            assert_eq!(due_in(with_tzid(tzid, at), &berlin), want, "{tzid}");
        }
    }

    const LOCAL_CHILD: &str = "HYTTE_1579_TASK_DUE_LOCAL_CHILD";
    const LOCAL_CHILD_OK: &str = "hytte-1579-task-due-local-child-reached-the-end";

    /// The same against the real system zone, the one production passes,
    /// whose answers until #1694 came from chrono's Unix `Local`, which also
    /// counted a fold's upper bound as part of the fold (#1579). This re-execs
    /// the test binary with a POSIX `TZ` string, which jiff's
    /// `TimeZone::system()` parses itself, so no tzdata file is needed and the
    /// parallel suite's `TZ` is never touched (the pattern of `calendar`'s
    /// `local_midnight_local_tests`, #1577).
    #[test]
    fn a_due_on_a_transition_resolves_in_local() {
        const BERLIN: &str = "CET-1CEST,M3.5.0,M10.5.0/3";
        const HAVANA: &str = "CST5CDT,M3.2.0/0,M11.1.0/1";
        const SANTIAGO: &str = "CLT4CLST,M9.1.6/24,M4.1.6/24";
        const CAIRO: &str = "EET-2EEST,M4.5.5/0,M10.5.4/24";
        for (tz, kind, at, want) in [
            // A floating 03:00 at Berlin's fold's upper bound: 03:00 CET,
            // not 01:00Z (which reads 02:00).
            (
                BERLIN,
                "floating",
                "2026-10-25T03:00:00",
                "2026-10-25T02:00:00+00:00",
            ),
            // The same through a TZID the tzdb does not know.
            (
                BERLIN,
                "unknown-tzid",
                "2026-10-25T03:00:00",
                "2026-10-25T02:00:00+00:00",
            ),
            // Santiago falls back at Saturday 24:00: Sunday 00:00 −04.
            (
                SANTIAGO,
                "floating",
                "2026-04-05T00:00:00",
                "2026-04-05T04:00:00+00:00",
            ),
            // A date-only due on Havana's doubled midnight: the earlier one.
            (
                HAVANA,
                "date",
                "2026-11-01T00:00:00",
                "2026-11-01T04:00:00+00:00",
            ),
            // A date-only due the day after Cairo's fall-back at 24:00:
            // Friday 00:00 +02, not 23:00 on Thursday.
            (
                CAIRO,
                "date",
                "2026-10-30T00:00:00",
                "2026-10-29T22:00:00+00:00",
            ),
        ] {
            let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                    "tasks::tests::due_local_child",
                ])
                .env("TZ", tz)
                .env(LOCAL_CHILD, format!("{kind} {at} {want}"))
                .output()
                .expect("re-exec the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains(LOCAL_CHILD_OK),
                "TZ={tz} {kind} {at}:\n--- stdout ---\n{stdout}\n--- stderr ---\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn due_local_child() {
        let Ok(arg) = std::env::var(LOCAL_CHILD) else {
            return;
        };
        let mut args = arg.split(' ');
        let (Some(kind), Some(at), Some(want)) = (args.next(), args.next(), args.next()) else {
            panic!("`<kind> <wall clock> <want>`: {arg}");
        };
        let at: NaiveDateTime = at.parse().expect("a wall clock");
        let (dpt, all_day) = match kind {
            "date" => (DatePerhapsTime::Date(at.date()), true),
            "floating" => (floating(at), false),
            "unknown-tzid" => (with_tzid("W. Europe Standard Time", at), false),
            other => panic!("unknown kind {other}"),
        };
        let (due, got_all_day) =
            dpt_to_local(dpt, &jiff::tz::TimeZone::system()).expect("the due date is kept");
        assert_eq!(
            due.timestamp(),
            want.parse::<jiff::Timestamp>().expect("an instant"),
            "{kind} {at}"
        );
        assert_eq!(got_all_day, all_day, "{kind} {at}");
        // The wall clock the `Task` shows (its own zone, since #1696): the
        // wall clock itself, or for a date-only due, that date. The instant
        // is the literal `want` above, so the row's `TZ`, wall clock and
        // instant are all pinned; until #1698 a read back through chrono's
        // `Local` checked them a second time.
        let shown = civil_datetime(at).unwrap();
        if all_day {
            assert_eq!(due.date(), shown.date(), "{kind} {at}: shows another day");
        } else {
            assert_eq!(
                due.datetime(),
                shown,
                "{kind} {at}: shows another wall clock"
            );
        }
        println!("{LOCAL_CHILD_OK}");
    }

    // ── A resolved `TZID` due on its own zone's transition (#1588) ───────
    //
    // icalendar's `try_into_utc` resolved the `TZID` and then took
    // `.single()`, which is `None` when the wall clock happens twice or never
    // in that zone, and the due then fell through to the viewer's zone. These
    // pin that such a due is read by #1490's rule in the task's own zone. They
    // ran against chrono-tz's bundled zones until #1694; they read the host
    // tzdb now, like everything else here.

    /// The UTC instant `naive` names in `zone` by `wall_clock_to_unix`'s
    /// rule, for the fixtures below.
    fn instant_in(zone: &jiff::tz::TimeZone, naive: NaiveDateTime) -> jiff::Timestamp {
        wall_clock_in(zone, civil_datetime(naive).unwrap()).expect("an instant")
    }

    /// Asserts `at` is a fold or a gap in the `TZID`'s own zone, where a
    /// `.single()`-style reading gives up (so the row reaches the fold/gap
    /// path), and that the viewer's own reading of `at` is not `want` (so a
    /// due read in the viewer's zone fails the row).
    fn assert_bites(
        tzid: &str,
        zone: &jiff::tz::TimeZone,
        at: NaiveDateTime,
        viewer: &jiff::tz::TimeZone,
        want: jiff::Timestamp,
    ) {
        assert!(
            zone.to_ambiguous_timestamp(civil_datetime(at).unwrap())
                .unambiguous()
                .is_err(),
            "fixture: {tzid} {at} happens once, so it does not reach the fold/gap path"
        );
        assert_ne!(
            instant_in(viewer, at),
            want,
            "fixture: the viewer reads {at} as {want} too, so the row cannot tell the zones apart"
        );
    }

    /// The issue's example: `TZID=America/Chicago` 01:30 on 2026-11-01 is in
    /// Chicago's fold, and New York, which falls back at the same wall time,
    /// has its own fold there. The first Chicago 01:30 is 01:30 CDT, 06:30Z.
    /// Read in New York's zone it was 05:30Z, an hour early.
    #[test]
    fn a_chicago_due_in_its_fold_viewed_from_new_york_is_01_30_cdt() {
        let Some([chicago, new_york]) = tzdb_zones_or_skip(["America/Chicago", "America/New_York"])
        else {
            return;
        };
        let at = naive(2026, 11, 1, 1, 30);
        assert_eq!(
            kind_of(&chicago, at),
            "fold",
            "fixture: Chicago's 01:30 on 2026-11-01 happens twice"
        );
        assert_eq!(
            instant_in(&new_york, at),
            utc(2026, 11, 1, 5, 30),
            "fixture: New York's own first 01:30 is 05:30Z"
        );
        assert_bites(
            "America/Chicago",
            &chicago,
            at,
            &new_york,
            utc(2026, 11, 1, 6, 30),
        );
        assert_eq!(
            due_in(with_tzid("America/Chicago", at), &new_york),
            Some((utc(2026, 11, 1, 6, 30), false))
        );
    }

    /// The four viewers the rows below are read from: two zones with DST
    /// transitions of their own, one with none, and UTC. `None` where the
    /// tzdb is missing.
    fn viewers() -> Option<Vec<(&'static str, jiff::tz::TimeZone)>> {
        let names = ["America/New_York", "Europe/Berlin", "Asia/Kolkata", "UTC"];
        let zones = tzdb_zones_or_skip(names)?;
        Some(names.into_iter().zip(zones).collect())
    }

    /// A due in its own zone's fold is that zone's first occurrence, whatever
    /// zone the viewer is in, including one with no transition that day.
    #[test]
    fn a_resolved_tzid_due_in_its_own_fold_is_the_first_occurrence_there() {
        let Some(viewers) = viewers() else {
            return;
        };
        for (tzid, at, want) in [
            // 01:30 CDT, not 01:30 CST (07:30Z).
            (
                "America/Chicago",
                naive(2026, 11, 1, 1, 30),
                utc(2026, 11, 1, 6, 30),
            ),
            // 02:30 CEST, not 02:30 CET (01:30Z).
            (
                "Europe/Berlin",
                naive(2026, 10, 25, 2, 30),
                utc(2026, 10, 25, 0, 30),
            ),
            // Lord Howe's half-hour fold: 01:45 +11:00, not +10:30 (15:15Z).
            (
                "Australia/Lord_Howe",
                naive(2026, 4, 5, 1, 45),
                utc(2026, 4, 4, 14, 45),
            ),
        ] {
            let Some(zone) = tzdb_zone_or_skip(tzid) else {
                return;
            };
            assert_eq!(
                kind_of(&zone, at),
                "fold",
                "fixture: {tzid} {at} happens twice"
            );
            for (name, viewer) in &viewers {
                if *name == tzid {
                    continue;
                }
                assert_bites(tzid, &zone, at, viewer, want);
                assert_eq!(
                    due_in(with_tzid(tzid, at), viewer),
                    Some((want, false)),
                    "{tzid} {at} viewed from {name}"
                );
            }
            // In its own zone too, where it now reads back as the wall clock.
            assert_eq!(
                due_in(with_tzid(tzid, at), &zone),
                Some((want, false)),
                "{tzid} {at} viewed from its own zone"
            );
            assert_eq!(
                want.to_zoned_datetime(zone.clone()).datetime(),
                civil_datetime(at).unwrap(),
                "{tzid} {at}"
            );
        }
    }

    /// A due in its own zone's gap is read with that zone's offset before
    /// the gap (RFC 5545 §3.3.5, #1490), whatever zone the viewer is in.
    #[test]
    fn a_resolved_tzid_due_in_its_own_gap_is_read_with_the_offset_before_it() {
        let Some(viewers) = viewers() else {
            return;
        };
        for (tzid, at, want) in [
            // Read at CST −06:00: 03:30 CDT. New York springs forward at the
            // same wall time, and read there it was 07:30Z.
            (
                "America/Chicago",
                naive(2026, 3, 8, 2, 30),
                utc(2026, 3, 8, 8, 30),
            ),
            // Read at CET +01:00: 03:30 CEST.
            (
                "Europe/Berlin",
                naive(2026, 3, 29, 2, 30),
                utc(2026, 3, 29, 1, 30),
            ),
            // Lord Howe's half-hour gap, read at +10:30: 02:45 +11:00.
            (
                "Australia/Lord_Howe",
                naive(2026, 10, 4, 2, 15),
                utc(2026, 10, 3, 15, 45),
            ),
        ] {
            let Some(zone) = tzdb_zone_or_skip(tzid) else {
                return;
            };
            assert_eq!(
                kind_of(&zone, at),
                "gap",
                "fixture: {tzid} {at} never happens"
            );
            for (name, viewer) in &viewers {
                if *name == tzid {
                    continue;
                }
                assert_bites(tzid, &zone, at, viewer, want);
                assert_eq!(
                    due_in(with_tzid(tzid, at), viewer),
                    Some((want, false)),
                    "{tzid} {at} viewed from {name}"
                );
            }
            assert_eq!(
                due_in(with_tzid(tzid, at), &zone),
                Some((want, false)),
                "{tzid} {at} viewed from its own zone"
            );
        }
    }

    /// What a `TZID` due at `at` in `zone` must resolve to, worked out without
    /// `wall_clock_to_unix`, and which case that is: the zone's one reading
    /// where it has one (what icalendar's `try_into_utc` answered there
    /// before #1694); else the earlier instant in a fold; else `at` read with
    /// the offset three hours before it, in a gap (no zone swept here
    /// changes twice within three hours).
    fn expected_due(
        zone: &jiff::tz::TimeZone,
        at: NaiveDateTime,
    ) -> (jiff::Timestamp, &'static str) {
        let wall = civil_datetime(at).unwrap();
        let ambiguous = zone.to_ambiguous_timestamp(wall);
        match ambiguous.offset() {
            AmbiguousOffset::Unambiguous { offset } => {
                (offset.to_timestamp(wall).unwrap(), "ordinary")
            }
            AmbiguousOffset::Fold { before, after } => {
                let earlier = before
                    .to_timestamp(wall)
                    .unwrap()
                    .min(after.to_timestamp(wall).unwrap());
                (earlier, "fold")
            }
            AmbiguousOffset::Gap { .. } => {
                let three_hours_before = zone
                    .to_ambiguous_timestamp(
                        wall.checked_sub(jiff::SignedDuration::from_hours(3))
                            .unwrap(),
                    )
                    .unambiguous()
                    .expect("no transition three hours before a gap");
                let offset = zone.to_offset(three_hours_before);
                (offset.to_timestamp(wall).unwrap(), "gap")
            }
        }
    }

    /// Off a transition, a resolved `TZID` due is the zone's one reading of
    /// its wall clock, as icalendar's `try_into_utc` resolved it before
    /// #1588; on one, it is the zone's own answer by the rule. Every 30
    /// minutes of 2026 in six zones, with half-hour and southern-hemisphere
    /// DST among them, from two viewers.
    #[test]
    fn a_resolved_tzid_due_off_a_transition_is_the_zones_one_reading() {
        let Some([new_york, kolkata]) = tzdb_zones_or_skip(["America/New_York", "Asia/Kolkata"])
        else {
            return;
        };
        let (mut ordinary, mut folds, mut gaps) = (0_u32, 0_u32, 0_u32);
        for tzid in [
            "America/Chicago",
            "America/New_York",
            "Europe/Berlin",
            "Australia/Lord_Howe",
            "America/Santiago",
            "Asia/Kolkata",
        ] {
            let Some(zone) = tzdb_zone_or_skip(tzid) else {
                return;
            };
            let mut at = naive(2026, 1, 1, 0, 0);
            while at < naive(2027, 1, 1, 0, 0) {
                let (want, kind) = expected_due(&zone, at);
                for (name, viewer) in [("America/New_York", &new_york), ("Asia/Kolkata", &kolkata)]
                {
                    assert_eq!(
                        due_in(with_tzid(tzid, at), viewer),
                        Some((want, false)),
                        "{kind}: {tzid} {at} viewed from {name}"
                    );
                }
                match kind {
                    "fold" => folds += 1,
                    "gap" => gaps += 1,
                    _ => ordinary += 1,
                }
                at += chrono::Duration::minutes(30);
            }
        }
        // Two 30-minute slots in each one-hour fold and gap of Chicago, New
        // York, Berlin and Santiago, one in each of Lord Howe's half-hour
        // ones, none in Kolkata (the same under chrono-tz's tzdb 2025b and
        // the host's 2026f).
        assert_eq!((folds, gaps), (9, 9), "the sweep's folds and gaps");
        assert_eq!(ordinary, 6 * 365 * 48 - 18, "the sweep's ordinary slots");
    }

    const TZID_CHILD: &str = "HYTTE_1588_TZID_DUE_LOCAL_CHILD";
    const TZID_CHILD_OK: &str = "hytte-1588-tzid-due-local-child-reached-the-end";

    /// The same against the real system zone as the viewer, the one
    /// production passes: the answer is the task's own zone's, whatever POSIX
    /// `TZ` the viewer runs under. This re-execs the test binary with that
    /// `TZ`, as `a_due_on_a_transition_resolves_in_local` does, so the
    /// parallel suite's `TZ` is never touched. The `TZID`s resolve against
    /// the host tzdb, which the child inherits through `TZDIR`.
    #[test]
    fn a_resolved_tzid_due_does_not_depend_on_the_viewers_local_zone() {
        const NEW_YORK: &str = "EST5EDT,M3.2.0,M11.1.0";
        const BERLIN: &str = "CET-1CEST,M3.5.0,M10.5.0/3";
        const UTC: &str = "UTC0";
        if tzdb_zones_or_skip(["America/Chicago", "Europe/Berlin"]).is_none() {
            return;
        }
        for (viewer, tzid, at, want) in [
            // The issue's example, then the same due from two other viewers.
            (
                NEW_YORK,
                "America/Chicago",
                "2026-11-01T01:30:00",
                "2026-11-01T06:30:00+00:00",
            ),
            (
                BERLIN,
                "America/Chicago",
                "2026-11-01T01:30:00",
                "2026-11-01T06:30:00+00:00",
            ),
            (
                UTC,
                "America/Chicago",
                "2026-11-01T01:30:00",
                "2026-11-01T06:30:00+00:00",
            ),
            // Chicago's gap, which New York shares at the same wall time.
            (
                NEW_YORK,
                "America/Chicago",
                "2026-03-08T02:30:00",
                "2026-03-08T08:30:00+00:00",
            ),
            (
                BERLIN,
                "America/Chicago",
                "2026-03-08T02:30:00",
                "2026-03-08T08:30:00+00:00",
            ),
            // Berlin's fold and gap, from a viewer with no transition then.
            (
                NEW_YORK,
                "Europe/Berlin",
                "2026-10-25T02:30:00",
                "2026-10-25T00:30:00+00:00",
            ),
            (
                NEW_YORK,
                "Europe/Berlin",
                "2026-03-29T02:30:00",
                "2026-03-29T01:30:00+00:00",
            ),
            // An ordinary day, unchanged.
            (
                NEW_YORK,
                "America/Chicago",
                "2026-07-22T09:00:00",
                "2026-07-22T14:00:00+00:00",
            ),
            (
                BERLIN,
                "America/Chicago",
                "2026-07-22T09:00:00",
                "2026-07-22T14:00:00+00:00",
            ),
            // The `TZID` Evolution writes for the same zone (#1590).
            (
                BERLIN,
                "/freeassociation.sourceforge.net/America/Chicago",
                "2026-11-01T01:30:00",
                "2026-11-01T06:30:00+00:00",
            ),
            (
                BERLIN,
                "/freeassociation.sourceforge.net/America/Chicago",
                "2026-07-22T09:00:00",
                "2026-07-22T14:00:00+00:00",
            ),
        ] {
            let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                    "tasks::tests::tzid_due_local_child",
                ])
                .env("TZ", viewer)
                .env(TZID_CHILD, format!("{tzid} {at} {want}"))
                .output()
                .expect("re-exec the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains(TZID_CHILD_OK),
                "TZ={viewer} TZID={tzid} {at}:\n--- stdout ---\n{stdout}\n--- stderr ---\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn tzid_due_local_child() {
        let Ok(arg) = std::env::var(TZID_CHILD) else {
            return;
        };
        let mut args = arg.split(' ');
        let (Some(tzid), Some(at), Some(want)) = (args.next(), args.next(), args.next()) else {
            panic!("`<tzid> <wall clock> <want>`: {arg}");
        };
        let at: NaiveDateTime = at.parse().expect("a wall clock");
        let (due, all_day) = dpt_to_local(with_tzid(tzid, at), &jiff::tz::TimeZone::system())
            .expect("the due date is kept");
        assert_eq!(
            due.timestamp(),
            want.parse::<jiff::Timestamp>().expect("an instant"),
            "TZID={tzid} {at}"
        );
        assert!(!all_day, "TZID={tzid} {at}");
        println!("{TZID_CHILD_OK}");
    }

    // ── The host tzdb, the one events already read (#1694) ────────────────

    /// The instant libical's event path gives a `DTSTART` at `wall` in the
    /// builtin zone `/freeassociation.sourceforge.net/<zone>`, the `TZID`
    /// Evolution writes: `hytte_ecal`'s expansion, which reads the zone from
    /// the host's zoneinfo. `None` where libical left the `TZID` unresolved
    /// (it then reads the time as floating, in the system zone), which is
    /// told apart by the answer the system zone gives a floating `wall`.
    ///
    /// That answer tells the two apart only where it differs from the zone's
    /// own reading of `wall`. Where the two agree, the event's instant is the
    /// zone's either way, so it is kept: Casablanca is +00 in December under
    /// tzdata 2026f, and the build sandbox's system zone is UTC, so an event
    /// libical resolved there reads exactly what a floating one would. This
    /// used to ask whether the system zone was `zone` itself, which called
    /// that row unresolved and failed the suite on a UTC host (#1703 review).
    fn event_instant(zone: &str, wall: NaiveDateTime) -> Option<jiff::Timestamp> {
        let ical = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//hytte-services-test//\r\n\
             BEGIN:VEVENT\r\nUID:tzdb\r\nDTSTAMP:20260101T000000Z\r\n\
             DTSTART;TZID=/freeassociation.sourceforge.net/{zone}:{}\r\n\
             SUMMARY:s\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            wall.format("%Y%m%dT%H%M%S")
        );
        let window = (
            utc(2026, 1, 1, 0, 0).as_second(),
            utc(2028, 1, 1, 0, 0).as_second(),
        );
        let start = hytte_ecal::expand_ical_for_test(&ical, window.0, window.1)
            .ok()?
            .first()?
            .start_unix;
        let civil = civil_datetime(wall)?;
        let floating = wall_clock_in(&jiff::tz::TimeZone::system(), civil)?;
        let own = wall_clock_in(&jiff::tz::TimeZone::get(zone).ok()?, civil)?;
        if start == floating.as_second() && floating != own {
            return None;
        }
        jiff::Timestamp::from_second(start).ok()
    }

    /// #1694's behaviour change: a `TZID` due reads the host's tzdb, the same
    /// one libical reads an event's `TZID` in, so a task and an event with the
    /// same `TZID` and wall clock land on the same instant. Until #1694 the
    /// task read chrono-tz's bundled tzdb (2025b), and in the zones whose
    /// rules changed after it the two disagreed by an hour: each row below is
    /// one the #1685 spike measured moving (Vancouver's permanent −07,
    /// Casablanca's +00, Havana's dropped 2026 fall-back, Chisinau's EU switch
    /// times, …). Read on a host tzdb older than those changes, both sides
    /// read the old rules and still agree, which is the point.
    #[test]
    fn a_tzid_due_lands_where_an_event_with_that_tzid_does() {
        assert_a_tzid_due_lands_where_its_event_does();
    }

    const EVENT_CHILD: &str = "HYTTE_1694_TZID_DUE_EVENT_CHILD";
    const EVENT_CHILD_OK: &str = "hytte-1694-tzid-due-event-child-reached-the-end";

    /// The same under system zones that read some rows' wall clocks at the
    /// instant the row's own zone does, so libical's answer alone does not
    /// say whether it resolved the `TZID` ([`event_instant`]): UTC, the build
    /// sandbox's zone, where `Africa/Casablanca` and `Africa/El_Aaiun` are +00 in December
    /// under tzdata 2026f (`UTC0` is a POSIX rule that needs no tzdb file,
    /// `UTC` the tzdb's own); London, +00 in winter too; and Denver, −07 in
    /// January like Vancouver's permanent −07. The test above used to fail
    /// there under `TROLLSHELL_REQUIRE_TZDATA=1`, and without it to stop
    /// before the Havana and Chisinau rows (#1703 review), while passing on a
    /// Berlin dev machine. This re-execs the test binary with each `TZ`, as
    /// the tests above do, so the parallel suite's `TZ` is never touched.
    #[test]
    fn a_tzid_due_lands_where_an_event_with_that_tzid_does_under_any_system_zone() {
        if tzdb_zones_or_skip(["UTC", "Europe/London", "America/Denver"]).is_none() {
            return;
        }
        for system in ["UTC0", "UTC", "Europe/London", "America/Denver"] {
            let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                    "tasks::tests::tzid_due_event_child",
                ])
                .env("TZ", system)
                .env(EVENT_CHILD, "1")
                .output()
                .expect("re-exec the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains(EVENT_CHILD_OK),
                "TZ={system}:\n--- stdout ---\n{stdout}\n--- stderr ---\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// The child half of the test above; a no-op outside its child.
    #[test]
    fn tzid_due_event_child() {
        if std::env::var_os(EVENT_CHILD).is_none() {
            return;
        }
        assert_a_tzid_due_lands_where_its_event_does();
        println!("{EVENT_CHILD_OK}");
    }

    /// The body of the two tests above, under whatever system zone the
    /// process has.
    fn assert_a_tzid_due_lands_where_its_event_does() {
        let Some(viewer) = tzdb_zone_or_skip("Asia/Kolkata") else {
            return;
        };
        for (zone, wall) in [
            ("America/Vancouver", naive(2027, 1, 15, 9, 0)),
            ("America/Vancouver", naive(2027, 3, 14, 2, 30)),
            ("America/Edmonton", naive(2027, 1, 15, 9, 0)),
            ("America/Winnipeg", naive(2027, 1, 15, 9, 0)),
            ("America/Inuvik", naive(2027, 1, 15, 9, 0)),
            ("Africa/Casablanca", naive(2026, 12, 15, 9, 0)),
            ("Africa/El_Aaiun", naive(2026, 12, 15, 9, 0)),
            ("America/Havana", naive(2026, 11, 15, 9, 0)),
            ("Europe/Chisinau", naive(2026, 3, 29, 2, 30)),
            ("Europe/Chisinau", naive(2026, 10, 25, 3, 30)),
        ] {
            let Some(own) = tzdb_zone_or_skip(zone) else {
                return;
            };
            let Some(event) = event_instant(zone, wall) else {
                let required =
                    std::env::var_os("TROLLSHELL_REQUIRE_TZDATA").is_some_and(|want| want == "1");
                assert!(
                    !required,
                    "TROLLSHELL_REQUIRE_TZDATA=1, but libical cannot resolve the builtin {zone}"
                );
                eprintln!("skipped: libical cannot resolve the builtin {zone} here");
                return;
            };
            for tzid in [
                zone.to_string(),
                format!("/freeassociation.sourceforge.net/{zone}"),
            ] {
                assert_eq!(
                    due_in(with_tzid(&tzid, wall), &viewer),
                    Some((event, false)),
                    "TZID={tzid} {wall}: the task and the event must name one instant"
                );
            }
            assert_eq!(
                event,
                instant_in(&own, wall),
                "fixture: the event is the host tzdb's reading of {zone} {wall}"
            );
        }
    }

    /// The wall clocks #1490, #1579, #1585, #1588, #1589 and #1594 pinned:
    /// zone, wall clock `[y, m, d, h, mi]` and the UTC instant it names.
    const PINNED_WALLS: [(&str, [i16; 5], [i16; 5]); 28] = [
        // hytte-ecal (#1490/#1579/#1585/#1594): Berlin, New York.
        ("Europe/Berlin", [2026, 10, 25, 2, 0], [2026, 10, 25, 0, 0]),
        (
            "Europe/Berlin",
            [2026, 10, 25, 2, 30],
            [2026, 10, 25, 0, 30],
        ),
        ("Europe/Berlin", [2026, 10, 25, 3, 0], [2026, 10, 25, 2, 0]),
        (
            "Europe/Berlin",
            [2026, 10, 25, 1, 59],
            [2026, 10, 24, 23, 59],
        ),
        ("Europe/Berlin", [2026, 3, 29, 2, 0], [2026, 3, 29, 1, 0]),
        ("Europe/Berlin", [2026, 3, 29, 2, 30], [2026, 3, 29, 1, 30]),
        ("Europe/Berlin", [2026, 3, 29, 3, 0], [2026, 3, 29, 1, 0]),
        ("Europe/Berlin", [2026, 3, 29, 1, 59], [2026, 3, 29, 0, 59]),
        (
            "Europe/Berlin",
            [2026, 1, 15, 11, 30],
            [2026, 1, 15, 10, 30],
        ),
        ("Europe/Berlin", [2026, 7, 22, 11, 30], [2026, 7, 22, 9, 30]),
        ("America/New_York", [2026, 11, 1, 1, 0], [2026, 11, 1, 5, 0]),
        (
            "America/New_York",
            [2026, 11, 1, 1, 30],
            [2026, 11, 1, 5, 30],
        ),
        ("America/New_York", [2026, 11, 1, 2, 0], [2026, 11, 1, 7, 0]),
        ("America/New_York", [2026, 3, 8, 2, 30], [2026, 3, 8, 7, 30]),
        // #1579: a fall-back at 24:00, the day after's 00:00 happens once.
        ("Africa/Cairo", [2026, 10, 30, 0, 0], [2026, 10, 29, 22, 0]),
        (
            "Africa/Cairo",
            [2026, 10, 29, 23, 30],
            [2026, 10, 29, 20, 30],
        ),
        ("America/Santiago", [2026, 4, 5, 0, 0], [2026, 4, 5, 4, 0]),
        (
            "America/Santiago",
            [2026, 4, 4, 23, 30],
            [2026, 4, 5, 2, 30],
        ),
        ("America/Santiago", [2026, 9, 6, 0, 30], [2026, 9, 6, 4, 30]),
        // The 24-hour gap.
        ("Pacific/Apia", [2011, 12, 30, 12, 0], [2011, 12, 30, 22, 0]),
        // #1594's far-east fold.
        (
            "Pacific/Auckland",
            [2026, 4, 5, 2, 30],
            [2026, 4, 4, 13, 30],
        ),
        ("Pacific/Auckland", [2026, 4, 5, 3, 0], [2026, 4, 4, 15, 0]),
        (
            "Pacific/Auckland",
            [2026, 9, 27, 2, 30],
            [2026, 9, 26, 14, 30],
        ),
        // tasks (#1588/#1589): Chicago, Lord Howe's half-hour DST.
        (
            "America/Chicago",
            [2026, 11, 1, 1, 30],
            [2026, 11, 1, 6, 30],
        ),
        ("America/Chicago", [2026, 3, 8, 2, 30], [2026, 3, 8, 8, 30]),
        ("America/Chicago", [2026, 7, 22, 9, 0], [2026, 7, 22, 14, 0]),
        (
            "Australia/Lord_Howe",
            [2026, 4, 5, 1, 45],
            [2026, 4, 4, 14, 45],
        ),
        (
            "Australia/Lord_Howe",
            [2026, 10, 4, 2, 15],
            [2026, 10, 3, 15, 45],
        ),
    ];

    /// The midnights #1554 and #1577 pinned: zone, day `[y, m, d]` and the
    /// UTC instant `[y, m, d, h, mi]` it starts at. `Havana` is [`havana`]'s
    /// POSIX rule.
    const PINNED_MIDNIGHTS: [(&str, [i16; 3], [i16; 5]); 13] = [
        // #1554's midnight gaps: the day starts at the transition.
        ("America/Sao_Paulo", [2018, 11, 4], [2018, 11, 4, 3, 0]),
        ("Havana", [2026, 3, 8], [2026, 3, 8, 5, 0]),
        ("Asia/Beirut", [2026, 3, 29], [2026, 3, 28, 22, 0]),
        ("America/Asuncion", [2024, 10, 6], [2024, 10, 6, 4, 0]),
        ("America/Santiago", [2026, 9, 6], [2026, 9, 6, 4, 0]),
        // The earlier of a doubled midnight.
        ("Havana", [2026, 11, 1], [2026, 11, 1, 4, 0]),
        // #1577: the day after a fall-back at 24:00 starts at its own 00:00.
        ("America/Santiago", [2026, 4, 5], [2026, 4, 5, 4, 0]),
        ("Africa/Cairo", [2026, 10, 30], [2026, 10, 29, 22, 0]),
        ("Asia/Beirut", [2026, 10, 25], [2026, 10, 24, 22, 0]),
        // A skipped day holds nothing: it and the next start at the
        // transition.
        ("Pacific/Apia", [2011, 12, 30], [2011, 12, 30, 10, 0]),
        ("Pacific/Apia", [2011, 12, 31], [2011, 12, 30, 10, 0]),
        // Ordinary days.
        ("America/Santiago", [2026, 6, 10], [2026, 6, 10, 4, 0]),
        ("Europe/Berlin", [2026, 6, 10], [2026, 6, 9, 22, 0]),
    ];

    /// A pinned `[y, m, d, h, mi]` as an instant (UTC) or a wall clock.
    fn pinned_utc([y, m, d, h, mi]: [i16; 5]) -> jiff::Timestamp {
        let narrow = |x: i16| i8::try_from(x).unwrap();
        utc(y, narrow(m), narrow(d), narrow(h), narrow(mi))
    }

    fn pinned_wall([y, m, d, h, mi]: [i16; 5]) -> jiff::civil::DateTime {
        let narrow = |x: i16| i8::try_from(x).unwrap();
        jiff::civil::date(y, narrow(m), narrow(d)).at(narrow(h), narrow(mi), 0, 0)
    }

    /// [`PINNED_WALLS`] and [`PINNED_MIDNIGHTS`] through the production paths
    /// (`wall_clock_in` and `local_midnight`) on the host tzdb's zones: the
    /// #1685 spike's pinned table, kept. Most rows are also pinned on a
    /// hermetic model in `hytte-ecal` or above; here they run on the real
    /// zones.
    #[test]
    fn the_pinned_dst_vectors_hold_on_the_host_tzdb() {
        let zone = |name: &str| {
            if name == "Havana" {
                Some(havana())
            } else {
                tzdb_zone_or_skip(name)
            }
        };
        let mut bad = Vec::new();
        for (name, wall, want) in PINNED_WALLS {
            let Some(tz) = zone(name) else {
                return;
            };
            let (wall, want) = (pinned_wall(wall), pinned_utc(want));
            let got = wall_clock_in(&tz, wall);
            if got != Some(want) {
                bad.push(format!("{name} {wall}: {got:?}, pinned {want}"));
            }
        }
        for (name, [y, m, d], want) in PINNED_MIDNIGHTS {
            let Some(tz) = zone(name) else {
                return;
            };
            let narrow = |x: i16| i8::try_from(x).unwrap();
            let day = jiff::civil::date(y, narrow(m), narrow(d));
            let want = pinned_utc(want);
            let got = crate::calendar::local_midnight(day, &tz).timestamp();
            if got != want {
                bad.push(format!("{name} {day} midnight: {got}, pinned {want}"));
            }
        }
        assert!(
            bad.is_empty(),
            "pinned rows that moved:\n{}",
            bad.join("\n")
        );
    }

    /// The four `icalendar` boundary conversions are exact: a date, a wall
    /// clock to the nanosecond, and an instant to the nanosecond, before and
    /// after the epoch, and the write side (`ical_utc`) undoes the read side.
    #[test]
    fn the_icalendar_boundary_conversions_are_exact() {
        assert_eq!(
            civil_date(chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()),
            Some(jiff::civil::date(2026, 11, 1))
        );
        assert_eq!(
            civil_date(chrono::NaiveDate::from_ymd_opt(10_000, 1, 1).unwrap()),
            None,
            "past jiff's range"
        );
        let wall = chrono::NaiveDate::from_ymd_opt(2026, 3, 29)
            .unwrap()
            .and_hms_nano_opt(2, 30, 15, 123_456_789)
            .unwrap();
        assert_eq!(
            civil_datetime(wall),
            Some(jiff::civil::date(2026, 3, 29).at(2, 30, 15, 123_456_789))
        );
        for (secs, nanos) in [(1_793_500_200, 0), (1_793_500_200, 500), (-1, 999_999_999)] {
            let at = DateTime::<chrono::Utc>::from_timestamp(secs, nanos).unwrap();
            let got = utc_timestamp(at).unwrap();
            assert_eq!(
                (got.as_second(), got.subsec_nanosecond()),
                if secs < 0 && nanos > 0 {
                    (secs + 1, i32::try_from(nanos).unwrap() - 1_000_000_000)
                } else {
                    (secs, i32::try_from(nanos).unwrap())
                },
                "{at}"
            );
            assert_eq!(ical_utc(got), Some(at),);
        }
    }
}

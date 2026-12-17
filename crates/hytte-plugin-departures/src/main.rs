//! `hytte-plugin-departures` — the S-Bahn departures board, out-of-process 🚈
//! (issue #289, migration stage 2 of the #274-approved plugin migration).
//!
//! The **first** built-in widget to move out of the shell: a pure list UI over
//! a fully self-contained fetch loop, with no cross-widget data coupling. It
//! ported the (since retired, #1709) `hytte_services::departures` and
//! `trollshell::widgets::departures` onto the [`hytte_plugin`] TEA runtime — the
//! model below, a visibility-gated poller in [`feed`], and a `ListBox` of rows
//! in [`Board::view`].
//!
//! # The visibility-gated poller — the pattern this plugin exists to prove
//!
//! The native board re-polls **only while the sidebar is open**
//! (`overlays/sidebar.rs`'s `REFRESH_WHILE_OPEN` = 30 s, plus an immediate
//! poll on the open edge). An out-of-process plugin can't see the shell's
//! open-state directly, so #288/PR #294 added the missing signal:
//! [`Input::SlotVisible`] arrives whenever the mount surface shows/hides
//! (and once, seeded, at register).
//!
//! Bridging that host push to the plugin's own I/O task is the reference
//! pattern for every future gated plugin — **`update` → command lane →
//! I/O task**:
//!
//! 1. [`update`](Board::update) folds each `Input::SlotVisible(visible)` and
//!    forwards it **down the command lane** as [`Cmd::SetVisible`] (the
//!    sanctioned outbound path, #280 — `update` is sync and can't do I/O).
//! 2. The [`feed::poll_task`] the [`sources`](Board::sources) spawn owns the
//!    fetch interval and drains that lane. While hidden it **parks** — no
//!    ticks, no HTTP. On a hidden→visible edge it does an **immediate refresh**
//!    (mirroring the native open-edge poll) and then re-polls every
//!    [`feed::REFRESH_WHILE_OPEN`] (30 s) until hidden again.
//!
//! The expensive work (the HTTP fetch) is what parks; per-second re-renders for
//! the live "in N min" / leave-by labels still ride the `Clock` subscription
//! exactly as the native widget's clock tick did (cheap, and needed for the
//! departed-row prune).
//!
//! # Station configuration
//!
//! Ported from the native board's `places.toml` mechanism
//! (`hytte-services::places`): the station + line/direction filter + walk
//! budget come from the **first `[[place]]`** of
//! `~/.config/trollshell/places.toml`, re-read on every fetch so a saved edit
//! is picked up live while the board is open. Without D-Bus this plugin can't
//! run the native Wi-Fi-fingerprint / `GeoClue` place *resolution*, so it always
//! shows that first (home) place — the same provisional-home the native
//! resolver falls back to before its first sensor fix. See [`feed`].
//!
//! # Model / view
//!
//! Rows carry a HAFAS `trip_id` (stable across refreshes) so #236's
//! arm-a-train leave-by nudge can fold in on top later. The transition machine
//! ([`next_state`]) and the leave-by label math ([`lead_label`]) are ported
//! verbatim from the native code and unit-tested here with the same edge cases.

mod feed;

use feed::Row;
use hytte_plugin::proto::{
    Capability, DatasourceError, DatasourceOutcome, Effect, EventKind, Manifest, Mount, Node,
    ProvidedDatasource, StateKey,
};
use hytte_plugin::tokio_stream::wrappers::UnboundedReceiverStream;
use hytte_plugin::{CmdReceiver, CmdSender, Input, MsgStream, Plugin, View};
use tokio::sync::mpsc;

/// Stable plugin id — the host's mount-slot ownership key and audit-log subject.
const PLUGIN_ID: &str = "departures";
/// The `departures` datasource's one scope (#509): the upcoming catchable
/// departures. The provider↔requester JSON payload is an array of
/// [`DepartureJson`], documented as the datasource contract.
const SCOPE_NEXT: &str = "next";
/// The root `ListBox` node id.
const ROOT_ID: &str = "departures-root";

/// How long after a train's actual departure we keep its row before hiding it.
/// Native `DEPARTED_GRACE` (30 s): absorbs clock skew and lets "now" linger a
/// beat rather than vanishing the instant the scheduled second ticks past.
const DEPARTED_GRACE_SECS: i64 = 30;
/// After this much elapses since the last good fetch, a continuing error drops
/// `Stale` → `Err`. (Was the retired native service's
/// `STALE_DROP_AFTER`, 30 min.)
const STALE_DROP_AFTER_SECS: i64 = 30 * 60;
/// How old the board's last good fetch may be before the `departures`
/// datasource refuses to answer from it. The poller refreshes every
/// [`feed::REFRESH_WHILE_OPEN`] (30 s) while the sidebar is open and parks while
/// it is hidden, so a held list ages without bound; four refresh periods
/// (two minutes) tolerates three consecutive missed polls (a slow link, a
/// retry) yet bounds how long a requester can see a delay or cancellation that
/// has since changed. Past it the answer is a failure, never a frozen list. A
/// test pins this to `4 * REFRESH_WHILE_OPEN`.
const DATASOURCE_MAX_AGE_SECS: i64 = 4 * 30;
/// A query that finds the list older than that wakes a fetch (see
/// [`Board::on_query`]); a woken fetch is not repeated within this many seconds,
/// so a chatty consumer gets at most one HTTP round trip per floor, however
/// often it asks.
const KICK_FLOOR_SECS: i64 = 15;
/// A parked query is answered from what is on hand after this long. The host
/// drops an unanswered query at 10 s (`plugins/datasource.rs` `QUERY_TIMEOUT`),
/// and the clock tick that checks this lands once a second, so 8 s leaves
/// slack for the tick and the wire.
const QUERY_DEADLINE_SECS: i64 = 8;
/// Ellipsis/wrap cap on the destination cell. Native `set_max_width_chars(22)`.
const DIRECTION_MAX_CHARS: i32 = 22;

/// Arm-a-train leave-by nudge thresholds (#236), in **seconds of slack**: raise
/// the OSD once as the armed train's slack falls through 3 minutes, once as it
/// hits now/0. Diffed prev→curr each clock tick so each fires exactly once
/// (latching), mirroring the shell OSD's battery-threshold detection.
const LEAVE_SOON_SECS: i64 = 3 * 60;
const LEAVE_NOW_SECS: i64 = 0;

/// The symbolic icon the leave-by nudge asks the shell to show (the shell's
/// own default for the kind — sent explicitly so the intent is on the wire).
const LEAVE_BY_ICON: &str = "appointment-soon-symbolic";

// ── Messages / commands ──────────────────────────────────────────────────────

/// A message from the plugin's own [`feed::poll_task`] I/O source.
#[derive(Debug)]
pub(crate) enum BoardMsg {
    /// One completed fetch (or its error) to fold into [`BoardState`].
    Fetched(Result<Vec<Row>, String>),
    /// The display label of the backend the latest fetch resolved from config
    /// (`BVG`, `VBB`, a custom URL…), for the empty-board text.
    Backend(String),
}

/// A command from [`update`](Board::update) to the [`feed::poll_task`] over the
/// per-session command lane (#280) — the outbound bridge for the visibility
/// gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cmd {
    /// The mount surface became visible (`true`) / hidden (`false`). The task
    /// parks its poller while hidden and does an immediate refresh on the
    /// hidden→visible edge.
    SetVisible(bool),
    /// Fetch once now, even while parked: a datasource query found the held
    /// list stale. The task answers it with a normal `Fetched`.
    Refresh,
}

// ── State ────────────────────────────────────────────────────────────────────

/// The whole board surface — the wire-side mirror of the native
/// `DeparturesState`. `at_unix` timestamps the last good fetch (for the stale
/// drop) and `at_hhmm` is its display time (for the stale footer).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) enum BoardState {
    /// Initial value, before the first fetch returns.
    #[default]
    Loading,
    /// Most recent fetch succeeded.
    Ok {
        at_unix: i64,
        at_hhmm: String,
        items: Vec<Row>,
    },
    /// A previous fetch succeeded and a later one failed; keep showing the
    /// prior list with a "stale" hint, up to [`STALE_DROP_AFTER_SECS`].
    Stale {
        at_unix: i64,
        at_hhmm: String,
        items: Vec<Row>,
        err: String,
    },
    /// No usable data on hand and the latest fetch failed.
    Err { err: String },
}

/// Apply a fetch result to the current state, returning the next one. Pure
/// port of the native `next_state` transition table:
///
/// | previous                                          | result   | next                          |
/// |---------------------------------------------------|----------|-------------------------------|
/// | any                                               | `Ok`     | `Ok { at: now, items }`       |
/// | `Ok`/`Stale`, age `< STALE_DROP_AFTER`            | `Err(e)` | `Stale { .., err: e }`        |
/// | `Stale`, age `>= STALE_DROP_AFTER`                | `Err(e)` | `Err { err: e }`              |
/// | `Loading`/`Err`                                   | `Err(e)` | `Err { err: e }`              |
fn next_state(
    prev: BoardState,
    result: Result<Vec<Row>, String>,
    now_unix: i64,
    now_hhmm: &str,
) -> BoardState {
    match result {
        Ok(items) => BoardState::Ok {
            at_unix: now_unix,
            at_hhmm: now_hhmm.to_owned(),
            items,
        },
        Err(err) => match prev {
            BoardState::Ok {
                at_unix,
                at_hhmm,
                items,
            } => BoardState::Stale {
                at_unix,
                at_hhmm,
                items,
                err,
            },
            BoardState::Stale {
                at_unix,
                at_hhmm,
                items,
                err: _,
            } => {
                if now_unix - at_unix >= STALE_DROP_AFTER_SECS {
                    BoardState::Err { err }
                } else {
                    BoardState::Stale {
                        at_unix,
                        at_hhmm,
                        items,
                        err,
                    }
                }
            }
            BoardState::Loading | BoardState::Err { .. } => BoardState::Err { err },
        },
    }
}

// ── Label math (ported verbatim from the native widget, on unix seconds) ──────

/// Human-readable "minutes from now". Negatives and anything within the next
/// 60 s render as `"now"`; above that, rounds to the nearest minute so
/// `"7 min"` covers `[6m31s, 7m30s]`. Native `relative_label`.
fn relative_label(now_unix: i64, actual_unix: i64) -> String {
    let seconds = actual_unix - now_unix;
    if seconds <= 60 {
        return "now".to_owned();
    }
    let minutes = (seconds + 30) / 60;
    format!("{minutes} min")
}

/// The relative token shown before "· HH:MM". With no walk budget it is the
/// plain departs-in [`relative_label`]. With a positive budget it is a
/// leave-by countdown — whole minutes until you must leave to still catch the
/// train — collapsing to `"now"` at zero. The returned bool is whether the
/// train is already unreachable (negative slack), which the caller renders
/// faded. Native `lead_label`.
fn lead_label(now_unix: i64, actual_unix: i64, walk_minutes: u32) -> (String, bool) {
    if walk_minutes == 0 {
        return (relative_label(now_unix, actual_unix), false);
    }
    // Seconds of slack: how long you can still wait before you must leave.
    let slack = slack_secs(now_unix, actual_unix, walk_minutes);
    let minutes = (slack + 30) / 60;
    let token = if minutes <= 0 {
        "now".to_owned()
    } else {
        format!("{minutes} min")
    };
    (token, slack < 0)
}

/// Seconds of leave-by slack: how long you can still wait before you must leave
/// to catch a train `walk_minutes` from the platform. Negative once you're
/// already too late. Factored out of [`lead_label`] so the arm-a-train tick
/// (#236) computes the crossing on the exact same math the label displays.
fn slack_secs(now_unix: i64, actual_unix: i64, walk_minutes: u32) -> i64 {
    (actual_unix - now_unix) - i64::from(walk_minutes) * 60
}

// ── Arm-a-train leave-by nudge (#236) ────────────────────────────────────────

/// Which leave-by threshold an armed train just crossed — the OSD title differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaveByEvent {
    /// Slack fell through 3 minutes → "Leave soon".
    Soon,
    /// Slack hit now/0 → "Leave now".
    Now,
}

/// Edge-detect a leave-by threshold crossing: fire once as `curr_slack` falls
/// through 3 minutes, once as it falls through now/0. Mirrors the shell OSD's
/// `detect_battery_event` prev/curr latching — a steady state (slack already
/// below a threshold) re-fires nothing, and the more-urgent "now" wins a tick
/// that spans both. A `None` prev (the just-armed baseline) never fires; it only
/// seeds the diff.
fn detect_leave_by_crossing(prev_slack: Option<i64>, curr_slack: i64) -> Option<LeaveByEvent> {
    let prev = prev_slack?;
    if prev > LEAVE_NOW_SECS && curr_slack <= LEAVE_NOW_SECS {
        return Some(LeaveByEvent::Now);
    }
    if prev > LEAVE_SOON_SECS && curr_slack <= LEAVE_SOON_SECS {
        return Some(LeaveByEvent::Soon);
    }
    None
}

/// The bold OSD title for a crossing.
fn leave_by_title(event: LeaveByEvent) -> &'static str {
    match event {
        LeaveByEvent::Now => "Leave now",
        LeaveByEvent::Soon => "Leave soon",
    }
}

/// The OSD body line for an armed row: `"<line> · <direction> · <HH:MM>"`.
fn leave_by_body(r: &Row) -> String {
    format!("{} · {} · {}", r.line, r.direction, r.hhmm)
}

/// Build the shell effect for a leave-by crossing. The plugin computes the
/// display strings (title/body) and the shell just shows them (#236).
fn leave_by_effect(event: LeaveByEvent, body: &str) -> Effect {
    Effect::RaiseOsd {
        title: leave_by_title(event).to_owned(),
        body: body.to_owned(),
        icon: Some(LEAVE_BY_ICON.to_owned()),
    }
}

/// Whether a train counts as already gone — actual departure more than
/// [`DEPARTED_GRACE_SECS`] in the past. Native `departed`.
fn departed(now_unix: i64, actual_unix: i64) -> bool {
    now_unix - actual_unix > DEPARTED_GRACE_SECS
}

/// The delay badge after the time cell: `None` = render nothing; `Some("+5")`
/// = 5 minutes late. Only lateness is surfaced (early trains are silent).
/// Native `delay_string`.
fn delay_string(delay_minutes: i64) -> Option<String> {
    (delay_minutes > 0).then(|| format!("+{delay_minutes}"))
}

/// `HH:MM` sliced out of an RFC 3339 local timestamp
/// (`2026-07-11T15:49:00+02:00`), reusing the shell clock's own local
/// formatting rather than re-deriving a timezone. `--:--` for a short string.
fn hhmm(iso: &str) -> String {
    iso.get(11..16).unwrap_or("--:--").to_owned()
}

/// The wall clock as `(unix seconds, RFC 3339 local)` — the stand-in for the
/// host's `Clock` push before its first one has arrived.
fn wall_clock() -> (i64, String) {
    let now = jiff::ZonedDateTime::now();
    wall_clock_of(&now)
}

/// [`wall_clock`]'s pure half: unix seconds floored, plus the fallback iso.
fn wall_clock_of(now: &jiff::ZonedDateTime) -> (i64, String) {
    (feed::floor_second(now.timestamp()), rfc3339_autosi(now))
}

/// `now` as RFC 3339 with a numeric offset, the fraction spelled the way the
/// host's `ClockState.iso` (the shell's `rfc3339_like_chrono`, which
/// reproduces what chrono's `to_rfc3339()` wrote) spells it: none when
/// zero, else exactly 3, 6 or 9 digits, whichever is the shortest that is
/// exact. jiff's own `%.f` trims trailing zeros instead (`.5` where the host
/// prints `.500`), so the fraction is padded by hand.
fn rfc3339_autosi(now: &jiff::ZonedDateTime) -> String {
    let ns = now.subsec_nanosecond();
    let frac = if ns == 0 {
        String::new()
    } else if ns % 1_000_000 == 0 {
        format!(".{:03}", ns / 1_000_000)
    } else if ns % 1_000 == 0 {
        format!(".{:06}", ns / 1_000)
    } else {
        format!(".{ns:09}")
    };
    format!(
        "{}{frac}{}",
        now.strftime("%Y-%m-%dT%H:%M:%S"),
        now.strftime("%:z")
    )
}

/// The empty-board line, naming the backend the board was configured with
/// (`None` until the first fetch has resolved one).
fn empty_text(backend_label: Option<&str>) -> String {
    match backend_label {
        Some(label) => format!("no matching S-Bahn departures right now ({label})"),
        None => "no matching S-Bahn departures right now".to_owned(),
    }
}

/// Sanitize a line name into a CSS-class-safe token so a stray non-alphanumeric
/// from the API (e.g. `"SEV S9"`) can't trip the host's `add_css_class`
/// assertion. Native `safe_line`.
fn safe_line(line: &str) -> String {
    line.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The error-row text. `feed`'s own `feed::fetch_once`-level errors already
/// carry their actionable framing by the time they land here: a
/// `"can't reach <backend>: …"` prefix for a network fault (#1124 moved that
/// wrapping into `feed`, which is the one place that knows which backend was
/// actually dialled — it used to be hardcoded "BVG" here, unconditionally
/// wrong for a `vbb`/`db`/custom endpoint), or a plain config hint otherwise.
/// The one kind `feed` can't label this way is a `spawn_blocking` join
/// failure (`"join: …"`, the fetch task itself panicked before any backend was
/// resolved) — given a generic reachability wrap here rather than left bare.
fn error_text(err: &str) -> String {
    if let Some(detail) = err.strip_prefix("join:") {
        format!("can't reach the departures backend:{detail}")
    } else {
        err.to_owned()
    }
}

// ── The plugin ───────────────────────────────────────────────────────────────

/// The board's whole state. Rebuilt on every (re)connect; re-derived from the
/// clock snapshot and the poll task's fetches (the design's per-session stance).
struct Board {
    /// Current departures state — the ported transition machine.
    state: BoardState,
    /// Latest clock, unix seconds — drives the leave-by labels + departed prune.
    now_unix: i64,
    /// Latest clock as its RFC 3339 string — sliced to stamp the last-good time
    /// (`at_hhmm`) on a successful fetch, tz-correct without re-deriving one.
    now_iso: String,
    /// Display label of the configured backend, learned from the fetches.
    backend_label: Option<String>,
    /// The command lane to the [`feed::poll_task`]: `update` forwards each
    /// visibility change as a [`Cmd::SetVisible`] here.
    cmd_tx: CmdSender<Cmd>,
    /// The armed train's HAFAS `trip_id` (#236), or `None` when nothing is
    /// armed. Resolved against the **live** row set each clock tick (never a
    /// frozen arm-time copy), so a refresh that moves the trip's time is honored
    /// — the stale-snapshot guard.
    armed: Option<String>,
    /// The armed train's slack (seconds) at the previous clock tick, for the
    /// leave-by threshold latching (fire once per 3-min / now crossing). Seeded
    /// on arm, cleared on disarm; mirrors the OSD battery prev/curr diff.
    armed_prev_slack: Option<i64>,
    /// Datasource queries parked until a fetch lands (coalesced: all of them
    /// ride one fetch).
    pending: Vec<PendingQuery>,
    /// A `Cmd::Refresh` has been sent and no fetch has landed since.
    refresh_inflight: bool,
    /// When the last query-woken fetch was requested, for the per-query floor.
    last_kick_unix: Option<i64>,
}

/// A datasource query waiting on a woken fetch.
#[derive(Debug)]
struct PendingQuery {
    request_id: u64,
    params: String,
    queued_at: i64,
}

impl Plugin for Board {
    type Msg = BoardMsg;
    /// Outbound: the visibility gate rides the command lane (#280), not
    /// `update`'s effect return (which is for *shell* effects — this board asks
    /// nothing of the shell).
    type Cmd = Cmd;

    fn manifest() -> Manifest {
        // SidebarBottom: where the native board anchored. Subscribes to Clock for
        // the per-second leave-by relabel + departed prune, and to SlotVisible
        // (#305) so the host actually pushes the visibility edges that park/resume
        // the poll task (`Input::SlotVisible` below) — the push is opt-in via the
        // manifest now, so a poller MUST subscribe to keep being gated. Requests
        // the `RaiseOsd` cap for arm-a-train's leave-by nudge (#236); no `order`
        // (sole card in the region today).
        let mut m =
            Manifest::new(PLUGIN_ID, Mount::SidebarBottom).with_version(env!("CARGO_PKG_VERSION"));
        m.subscribes = vec![StateKey::Clock, StateKey::SlotVisible];
        // `DatasourceProvider` + `provides` (#509): this board also serves its next
        // departures as the `departures` datasource, so the infobroker can source
        // them through the running plugin rather than duplicating the fetch. Scope
        // `next` = the upcoming catchable departures the card already holds.
        m.capabilities = vec![Capability::RaiseOsd, Capability::DatasourceProvider];
        m.provides = vec![ProvidedDatasource::new(
            PLUGIN_ID,
            vec![SCOPE_NEXT.to_owned()],
        )];
        m
    }

    fn init(cmds: CmdSender<Self::Cmd>) -> Self {
        Self {
            state: BoardState::Loading,
            now_unix: 0,
            now_iso: String::new(),
            backend_label: None,
            cmd_tx: cmds,
            armed: None,
            armed_prev_slack: None,
            pending: Vec::new(),
            refresh_inflight: false,
            last_kick_unix: None,
        }
    }

    fn sources(cmds: CmdReceiver<Self::Cmd>) -> Option<MsgStream<Self::Msg>> {
        // The poll task owns both directions of the board's own I/O: it drains
        // the command lane (visibility) and re-emits each fetch as a
        // `BoardMsg::Fetched` on this stream.
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        tokio::spawn(feed::poll_task(cmds, msg_tx));
        Some(Box::pin(UnboundedReceiverStream::new(msg_rx)))
    }

    fn update(&mut self, input: Input<Self::Msg>) -> Vec<Effect> {
        match input {
            // The clock: drives relative/leave-by labels and the departed prune.
            // `clock` is optional on the wire (a startup snapshot may precede the
            // host's clock pump), so tolerate `None`. On each tick we also
            // re-evaluate the armed train — the one place a leave-by OSD nudge is
            // raised (#236).
            Input::Snapshot(snapshot) => {
                if let Some(clock) = snapshot.clock {
                    self.now_unix = clock.unix;
                    self.now_iso = clock.iso;
                }
                // Queries that outlived their deadline are answered from what
                // is on hand, before the host's own timeout fires.
                let (now_unix, _) = self.clock_or(wall_clock);
                let mut fx = self.expire_pending(now_unix);
                fx.extend(self.tick_armed());
                fx
            }
            // A fetch landed: fold it through the transition machine, stamping
            // the last-good time from the current clock.
            Input::App(BoardMsg::Fetched(result)) => {
                let (now_unix, now_iso) = self.clock_or(wall_clock);
                let now_hhmm = hhmm(&now_iso);
                self.state =
                    next_state(std::mem::take(&mut self.state), result, now_unix, &now_hhmm);
                // Every parked query is answered by this fetch, success or not
                // (a failure answers `stale`/the error through the same path).
                self.refresh_inflight = false;
                let pending = std::mem::take(&mut self.pending);
                pending
                    .into_iter()
                    .map(|q| self.answer_query_at(q.request_id, &q.params, now_unix))
                    .collect()
            }
            Input::App(BoardMsg::Backend(label)) => {
                self.backend_label = Some(label);
                Vec::new()
            }
            // The visibility gate: forward down the command lane so the poll
            // task parks/resumes. A dropped receiver (session tearing down) is
            // fine to ignore.
            Input::SlotVisible(visible) => {
                let _ = self.cmd_tx.send(Cmd::SetVisible(visible));
                Vec::new()
            }
            // A tap on a departure row's arm Button (#236): its id is
            // `arm:<trip_id>`. A click toggles that train armed/disarmed; the
            // nudge itself only ever fires from a clock tick, never from the tap.
            Input::Event { node, kind, .. } => {
                if kind == EventKind::Click
                    && let Some(trip_id) = node.strip_prefix("arm:")
                {
                    self.toggle_arm(trip_id);
                }
                Vec::new()
            }
            // A datasource query (#509): answered from the board's rows when
            // they are fresh; otherwise it wakes one fetch (even while the
            // sidebar is hidden and the poller parked) and is answered when
            // that lands — see `on_query`.
            Input::DatasourceQuery {
                request_id, params, ..
            } => self.on_query(request_id, params),
            // Additive `Input` variants — today `EffectResult`/`DatasourceResult`
            // (this board issues no `RunCommand` and no query of its own), plus any
            // future kind. A wildcard keeps new variants from breaking the build.
            _ => Vec::new(),
        }
    }

    fn view(&self) -> View {
        let children = match &self.state {
            BoardState::Loading => {
                vec![status_text("loading departures…", "ts-departures-loading")]
            }
            BoardState::Err { err } => {
                vec![status_text(&error_text(err), "ts-departures-error")]
            }
            BoardState::Ok { items, .. } | BoardState::Stale { items, .. } => {
                let mut kids = Vec::new();
                if items.is_empty() {
                    kids.push(status_text(
                        &empty_text(self.backend_label.as_deref()),
                        "ts-departures-empty",
                    ));
                } else {
                    // Prune already-departed rows, same as the native clock
                    // tick's per-row `set_visible(false)`, so the open board
                    // doesn't keep showing past trains between fetches.
                    for r in items
                        .iter()
                        .filter(|r| !departed(self.now_unix, r.actual_unix))
                    {
                        kids.push(row_node(r, self.now_unix, self.armed.as_deref()));
                    }
                }
                if let BoardState::Stale { err, at_hhmm, .. } = &self.state {
                    kids.push(status_text(
                        &format!("· stale (last good {at_hhmm} — {err})"),
                        "ts-departures-stale-footer",
                    ));
                }
                kids
            }
        };
        Node::ListBox {
            dense: false,
            id: Some(ROOT_ID.to_owned()),
            classes: vec!["ts-departures".to_owned()],
            children,
        }
        .into()
    }
}

// ── Datasource provider (#509) ───────────────────────────────────────────────

/// One departure row in the `departures` datasource payload — the JSON contract a
/// requester (e.g. the infobroker) decodes. Mirrors the shape the infobroker
/// already used for its own fetch (`line`/`direction`/`hhmm`/`in_minutes`/
/// `delay_minutes`/`cancelled`), so the dedup is a drop-in on the requester side.
#[derive(serde::Serialize)]
struct DepartureJson<'a> {
    line: &'a str,
    direction: &'a str,
    hhmm: &'a str,
    /// Whole minutes from the query instant until departure (`0` = now/imminent).
    in_minutes: i64,
    delay_minutes: i64,
    cancelled: bool,
}

/// The `{"limit": n}` request payload a requester may send. Absent/garbage params
/// fall back to the whole held list.
#[derive(serde::Deserialize, Default)]
struct QueryParams {
    #[serde(default)]
    limit: Option<usize>,
}

impl Board {
    /// The board's clock as `(unix, iso)`: the host's last `Clock` push, or —
    /// before the first one has arrived — `wall()`. Without this a fetch
    /// landing first would stamp `at_unix = 0` / `--:--`, and a later failure
    /// would see a 30-minute-old list and drop straight to `Err`.
    fn clock_or(&self, wall: impl FnOnce() -> (i64, String)) -> (i64, String) {
        if self.now_iso.is_empty() {
            wall()
        } else {
            (self.now_unix, self.now_iso.clone())
        }
    }

    /// Whether the held list is too old (or absent) to answer a query from.
    fn needs_refresh(&self, now_unix: i64) -> bool {
        match &self.state {
            BoardState::Ok { at_unix, .. } | BoardState::Stale { at_unix, .. } => {
                now_unix - at_unix > DATASOURCE_MAX_AGE_SECS
            }
            BoardState::Loading | BoardState::Err { .. } => true,
        }
    }

    /// A datasource query arrives. Fresh data answers at once. Stale or absent
    /// data parks the query and wakes one fetch through the poll task (even
    /// while the sidebar is hidden): all queries parked meanwhile coalesce onto
    /// it, and the answer goes out when it lands
    /// ([`BoardMsg::Fetched`]) or at [`QUERY_DEADLINE_SECS`]. A fetch kicked
    /// less than [`KICK_FLOOR_SECS`] ago is not repeated: the query is answered
    /// from what is on hand (so a chatty consumer cannot turn this into
    /// polling).
    fn on_query(&mut self, request_id: u64, params: String) -> Vec<Effect> {
        let (now_unix, _) = self.clock_or(wall_clock);
        if !self.needs_refresh(now_unix) {
            return vec![self.answer_query_at(request_id, &params, now_unix)];
        }
        if !self.refresh_inflight {
            let floored = self
                .last_kick_unix
                .is_some_and(|t| now_unix - t < KICK_FLOOR_SECS);
            if floored || self.cmd_tx.send(Cmd::Refresh).is_err() {
                return vec![self.answer_query_at(request_id, &params, now_unix)];
            }
            self.refresh_inflight = true;
            self.last_kick_unix = Some(now_unix);
        }
        self.pending.push(PendingQuery {
            request_id,
            params,
            queued_at: now_unix,
        });
        Vec::new()
    }

    /// Answer (from what is on hand) every parked query older than
    /// [`QUERY_DEADLINE_SECS`], so none outlives the host's own timeout.
    ///
    /// Also forgets a woken fetch that has gone unanswered for that long, so a
    /// `Cmd::Refresh` that never produced a `Fetched` cannot leave
    /// `refresh_inflight` stuck (every later query would park, time out, and
    /// bypass the floor).
    ///
    /// A periodic fetch landing while a woken `Refresh` is still queued costs
    /// one redundant fetch: the lane gives the poll task no way to peek or
    /// retract a queued command, and the floor bounds it to one per 15 s.
    fn expire_pending(&mut self, now_unix: i64) -> Vec<Effect> {
        if self.refresh_inflight
            && self
                .last_kick_unix
                .is_some_and(|t| now_unix - t > QUERY_DEADLINE_SECS)
        {
            self.refresh_inflight = false;
        }
        let (expired, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|q| now_unix - q.queued_at >= QUERY_DEADLINE_SECS);
        self.pending = keep;
        expired
            .into_iter()
            .map(|q| self.answer_query_at(q.request_id, &q.params, now_unix))
            .collect()
    }

    /// Answer a `departures` datasource query (#509) from the board's current
    /// rows, as of `now_unix`. Loading/Err surface as a provider-sourced failure
    /// the requester can relay.
    ///
    /// Like the board view, it drops rows that have already departed. It also
    /// refuses to answer from a list older than [`DATASOURCE_MAX_AGE_SECS`]:
    /// the poller parks while the sidebar is hidden, so the held rows can be
    /// hours old, and a requester must never read them as "now".
    fn answer_query_at(&self, request_id: u64, params: &str, now_unix: i64) -> Effect {
        let limit = serde_json::from_str::<QueryParams>(params)
            .unwrap_or_default()
            .limit;
        let outcome = match &self.state {
            BoardState::Ok { at_unix, .. } | BoardState::Stale { at_unix, .. }
                if now_unix - at_unix > DATASOURCE_MAX_AGE_SECS =>
            {
                DatasourceOutcome::Failed {
                    error: DatasourceError::Provider,
                    message: "stale".to_owned(),
                }
            }
            BoardState::Ok { items, .. } | BoardState::Stale { items, .. } => {
                let live = items.iter().filter(|r| !departed(now_unix, r.actual_unix));
                let rows: Vec<DepartureJson> = live
                    .take(limit.unwrap_or(usize::MAX))
                    .map(|r| DepartureJson {
                        line: &r.line,
                        direction: &r.direction,
                        hhmm: &r.hhmm,
                        in_minutes: ((r.actual_unix - now_unix).max(0)) / 60,
                        delay_minutes: r.delay_minutes,
                        cancelled: r.cancelled,
                    })
                    .collect();
                match serde_json::to_string(&rows) {
                    Ok(payload) => DatasourceOutcome::Ready(payload),
                    Err(e) => DatasourceOutcome::Failed {
                        error: DatasourceError::Provider,
                        message: format!("serialize departures: {e}"),
                    },
                }
            }
            BoardState::Loading => DatasourceOutcome::Failed {
                error: DatasourceError::Provider,
                message: "departures not loaded yet".to_owned(),
            },
            BoardState::Err { err } => DatasourceOutcome::Failed {
                error: DatasourceError::Provider,
                message: err.clone(),
            },
        };
        Effect::DatasourceResult {
            request_id,
            outcome,
        }
    }
}

// ── Arm-a-train helpers (#236) ───────────────────────────────────────────────

impl Board {
    /// Toggle the armed train on a row tap. Tapping the already-armed row
    /// disarms it; tapping any other row arms that trip and seeds the slack
    /// baseline from the **live** row (so the first tick diffs against it rather
    /// than firing on arm).
    fn toggle_arm(&mut self, trip_id: &str) {
        if self.armed.as_deref() == Some(trip_id) {
            self.disarm();
            return;
        }
        self.armed = Some(trip_id.to_owned());
        let now = self.now_unix;
        self.armed_prev_slack = self
            .armed_row()
            .map(|r| slack_secs(now, r.actual_unix, r.walk_minutes));
    }

    /// Clear the armed train and its slack baseline.
    fn disarm(&mut self) {
        self.armed = None;
        self.armed_prev_slack = None;
    }

    /// The live row matching the armed `trip_id`, resolved against the **current**
    /// items each call — never a frozen arm-time copy. This is the stale-snapshot
    /// guard: a refresh that moves the trip's time (a delay) is reflected because
    /// we always re-find by id.
    fn armed_row(&self) -> Option<&Row> {
        let armed = self.armed.as_deref()?;
        let items = match &self.state {
            BoardState::Ok { items, .. } | BoardState::Stale { items, .. } => items,
            BoardState::Loading | BoardState::Err { .. } => return None,
        };
        items.iter().find(|r| r.trip_id == armed)
    }

    /// Re-evaluate the armed train each clock tick against the live row set and
    /// raise a leave-by OSD nudge on a threshold crossing. Auto-disarms when the
    /// trip departs or drops out of the row set. Returns the effect(s) for
    /// `update` to hand back to the host (empty when nothing is armed or no
    /// threshold was crossed).
    fn tick_armed(&mut self) -> Vec<Effect> {
        if self.armed.is_none() {
            return Vec::new();
        }
        // Pull everything we need as owned values off the live row before any
        // mutation, so the immutable `armed_row` borrow is released.
        let resolved = self.armed_row().map(|r| {
            (
                slack_secs(self.now_unix, r.actual_unix, r.walk_minutes),
                departed(self.now_unix, r.actual_unix),
                leave_by_body(r),
            )
        });
        let Some((curr_slack, has_departed, body)) = resolved else {
            // The armed trip dropped out of the feed → disarm.
            self.disarm();
            return Vec::new();
        };
        if has_departed {
            self.disarm();
            return Vec::new();
        }
        let event = detect_leave_by_crossing(self.armed_prev_slack, curr_slack);
        self.armed_prev_slack = Some(curr_slack);
        match event {
            Some(ev) => vec![leave_by_effect(ev, &body)],
            None => Vec::new(),
        }
    }
}

/// One status/message line. A wrapping `Text` (not a `Label`) so a long
/// message can't force the sidebar surface wider than 320 px (the pet's #281
/// blow-out); the wrap is bounded by the container.
fn status_text(text: &str, class: &str) -> Node {
    Node::Text {
        id: None,
        text: text.to_owned(),
        max_width_chars: None,
        // Status/error lines always wrap rather than truncate — unlike the
        // destination cell below (`row_node`), a status message shouldn't
        // lose its tail to an ellipsis.
        ellipsize: false,
        classes: vec![class.to_owned()],
        tooltip: None,
    }
}

/// Build one departure row: a `Row` (horizontal) of line badge, destination,
/// the `{token} · HH:MM` time cell, and an optional delay badge, **wrapped in an
/// arm Button** (#236) so a tap arms/disarms this train. Mirrors the native
/// row's structural classes verbatim; the leave-by fade and the cancelled strike
/// ride the same `ts-*` classes. `armed` is the currently-armed `trip_id`, if
/// any — the matching row gains `ts-departure-armed`.
fn row_node(r: &Row, now_unix: i64, armed: Option<&str>) -> Node {
    let mut classes = vec!["ts-departure-row".to_owned()];
    if r.cancelled {
        classes.push("ts-cancelled".to_owned());
    }
    let (token, unreachable) = lead_label(now_unix, r.actual_unix, r.walk_minutes);
    if unreachable {
        classes.push("ts-departure-unreachable".to_owned());
    }
    if armed == Some(r.trip_id.as_str()) {
        classes.push("ts-departure-armed".to_owned());
    }

    let mut children = vec![
        // Line badge — the safe-line class carries its route color.
        Node::Label {
            id: None,
            text: r.line.clone(),
            classes: vec![
                "ts-line-badge".to_owned(),
                format!("ts-line-{}", safe_line(&r.line)),
            ],
            tooltip: None,
        },
        // Destination — wrapping `Text` (capped at 22 chars) so a long name
        // wraps within the sidebar rather than forcing it wider.
        Node::Text {
            id: None,
            text: r.direction.clone(),
            max_width_chars: Some(DIRECTION_MAX_CHARS),
            // Stays `ellipsize: false` (wraps at DIRECTION_MAX_CHARS) rather
            // than the sibling weather plugin's `ellipsize: true` (#299).
            // #297 originally filed the wrap-vs-ellipsize mismatch against
            // this and the weather card, comparing both to the native board;
            // that board is gone (retired in PR #298), so there's nothing
            // left to match against, and no tracking issue for flipping this
            // one — it's an open call, not a scheduled follow-up. (#296,
            // previously cited here, is the PR that ported this plugin in
            // the first place, not an adoption follow-up.)
            ellipsize: false,
            classes: vec!["ts-departure-direction".to_owned()],
            tooltip: None,
        },
        // Time cell: the leave-by / departs-in token plus the local HH:MM.
        Node::Label {
            id: None,
            text: format!("{token} · {}", r.hhmm),
            classes: vec!["ts-departure-time".to_owned()],
            tooltip: None,
        },
    ];
    if let Some(text) = delay_string(r.delay_minutes) {
        children.push(Node::Label {
            id: None,
            text,
            classes: vec!["ts-departure-delay".to_owned()],
            tooltip: None,
        });
    }

    let row = Node::Row {
        spacing: 0,
        id: None,
        classes,
        children,
        tooltip: None,
    };
    // Wrap the row in a Button so it becomes a click target (#236). A `Row` isn't
    // an event target, but a `Button` opts into the `Click` event by vocabulary —
    // no manifest/StateKey change. The id carries the `trip_id` so `update` can
    // resolve the tap back to the armed trip; `ts-departure-arm` flattens the
    // default button chrome back to a plain, full-width list row.
    Node::Button {
        id: format!("arm:{}", r.trip_id),
        classes: vec!["ts-departure-arm".to_owned()],
        child: Box::new(row),
    }
}

fn main() {
    hytte_plugin::run::<Board>();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unix seconds for an RFC 3339 instant — the test analogue of the native
    /// widget's `at(h, m, s)` helper, timezone-pinned so it doesn't shift with
    /// the machine tz.
    fn ts(rfc3339: &str) -> i64 {
        rfc3339
            .parse::<jiff::Timestamp>()
            .expect("valid rfc3339")
            .as_second()
    }

    /// A fixed reference "now": 2030-01-01T16:00:00+01:00.
    fn now() -> i64 {
        ts("2030-01-01T16:00:00+01:00")
    }

    fn sample_row(line: &str, direction: &str, actual: &str, walk_minutes: u32) -> Row {
        Row {
            line: line.to_owned(),
            direction: direction.to_owned(),
            hhmm: hhmm(actual),
            actual_unix: ts(actual),
            delay_minutes: 0,
            cancelled: false,
            trip_id: format!("trip-{line}"),
            walk_minutes,
        }
    }

    fn fresh() -> (Board, CmdReceiver<Cmd>) {
        let (tx, rx) = hytte_plugin::cmd_channel();
        (Board::init(tx), rx)
    }

    /// The fallback `iso` spells the fraction like the host's `to_rfc3339()`:
    /// none, or exactly 3, 6 or 9 digits (jiff alone would print `.5`).
    #[test]
    fn the_fallback_iso_pads_its_fraction_like_the_hosts_rfc3339() {
        let at = |nanos: i32| {
            jiff::Timestamp::new(1_893_512_520, nanos)
                .expect("in range")
                .to_zoned_datetime(jiff::tz::offset(1).to_time_zone())
        };
        assert_eq!(rfc3339_autosi(&at(0)), "2030-01-01T16:42:00+01:00");
        assert_eq!(
            rfc3339_autosi(&at(500_000_000)),
            "2030-01-01T16:42:00.500+01:00"
        );
        assert_eq!(
            rfc3339_autosi(&at(123_450_000)),
            "2030-01-01T16:42:00.123450+01:00"
        );
        assert_eq!(
            rfc3339_autosi(&at(123_456_000)),
            "2030-01-01T16:42:00.123456+01:00"
        );
        assert_eq!(
            rfc3339_autosi(&at(1)),
            "2030-01-01T16:42:00.000000001+01:00"
        );
        // `hhmm` reads the wall clock back out of exactly this string.
        assert_eq!(hhmm(&rfc3339_autosi(&at(500_000_000))), "16:42");
    }

    #[test]
    fn the_wall_clock_floors_a_pre_1970_fraction() {
        let t = jiff::Timestamp::new(-1, 500_000_000).expect("in range"); // 1969-12-31T23:59:59.5Z
        let (unix, iso) = wall_clock_of(&t.to_zoned_datetime(jiff::tz::TimeZone::UTC));
        assert_eq!(unix, -1);
        assert_eq!(iso, "1969-12-31T23:59:59.500+00:00");
    }

    // ── relative_label / lead_label (leave-by) — ported edge cases ────────────

    #[test]
    fn relative_label_within_60s_is_now_and_past_is_now() {
        assert_eq!(
            relative_label(now(), ts("2030-01-01T16:00:30+01:00")),
            "now"
        );
        assert_eq!(
            relative_label(ts("2030-01-01T16:00:30+01:00"), now()),
            "now"
        );
    }

    #[test]
    fn relative_label_rounds_at_the_30s_boundary() {
        // 7m31s rounds up to 8; 7m29s rounds down to 7; 61s is 1 min.
        assert_eq!(
            relative_label(now(), ts("2030-01-01T16:07:31+01:00")),
            "8 min"
        );
        assert_eq!(
            relative_label(now(), ts("2030-01-01T16:07:29+01:00")),
            "7 min"
        );
        assert_eq!(
            relative_label(now(), ts("2030-01-01T16:01:01+01:00")),
            "1 min"
        );
    }

    #[test]
    fn lead_label_zero_walk_is_plain_relative() {
        assert_eq!(
            lead_label(now(), ts("2030-01-01T16:07:00+01:00"), 0),
            ("7 min".to_owned(), false)
        );
        assert_eq!(
            lead_label(now(), ts("2030-01-01T16:00:30+01:00"), 0),
            ("now".to_owned(), false)
        );
    }

    #[test]
    fn lead_label_counts_down_slack_and_flags_unreachable() {
        // 14 min out, 10 min walk → 4 min of slack.
        assert_eq!(
            lead_label(now(), ts("2030-01-01T16:14:00+01:00"), 10),
            ("4 min".to_owned(), false)
        );
        // 11 min out, 10 min walk → 1 min slack.
        assert_eq!(
            lead_label(now(), ts("2030-01-01T16:11:00+01:00"), 10),
            ("1 min".to_owned(), false)
        );
        // Exactly the walk window: leave now, still catchable (not faded).
        assert_eq!(
            lead_label(now(), ts("2030-01-01T16:10:00+01:00"), 10),
            ("now".to_owned(), false)
        );
        // 3 min out, 10 min walk → already missed: "now" + faded.
        assert_eq!(
            lead_label(now(), ts("2030-01-01T16:03:00+01:00"), 10),
            ("now".to_owned(), true)
        );
    }

    // ── departed prune ────────────────────────────────────────────────────────

    #[test]
    fn departed_hides_only_after_grace() {
        let train = ts("2030-01-01T16:00:00+01:00");
        assert!(!departed(ts("2030-01-01T15:59:00+01:00"), train));
        assert!(!departed(ts("2030-01-01T16:00:00+01:00"), train));
        assert!(!departed(ts("2030-01-01T16:00:30+01:00"), train)); // within grace
        assert!(departed(ts("2030-01-01T16:00:31+01:00"), train)); // past it
    }

    // ── delay_string ──────────────────────────────────────────────────────────

    #[test]
    fn delay_string_only_surfaces_lateness() {
        assert_eq!(delay_string(0), None);
        assert_eq!(delay_string(-2), None);
        assert_eq!(delay_string(5), Some("+5".to_owned()));
    }

    // ── hhmm / error_text ─────────────────────────────────────────────────────

    #[test]
    fn hhmm_slices_the_time_and_tolerates_garbage() {
        assert_eq!(hhmm("2026-07-11T15:49:00+02:00"), "15:49");
        assert_eq!(hhmm("short"), "--:--");
        assert_eq!(hhmm(""), "--:--");
    }

    #[test]
    fn error_text_shows_feeds_own_reachability_wrap_unchanged() {
        // `feed::fetch_once` already names the configured backend (#1124) — no
        // double-wrap here, and critically no hardcoded "BVG" for a `vbb`/`db`
        // config.
        assert_eq!(
            error_text("can't reach VBB: http: connection refused"),
            "can't reach VBB: http: connection refused"
        );
        assert_eq!(
            error_text("can't reach DB: decode: bad json"),
            "can't reach DB: decode: bad json"
        );
    }

    #[test]
    fn error_text_shows_config_hints_plainly() {
        let hint = "no departures station configured — set `station` in places.toml";
        assert_eq!(error_text(hint), hint);
    }

    #[test]
    fn error_text_wraps_a_bare_join_failure() {
        // The one kind that never passes through `feed`'s own backend-aware
        // wrap: the fetch task panicked before any backend was resolved.
        assert_eq!(
            error_text("join: task panicked"),
            "can't reach the departures backend: task panicked"
        );
    }

    // ── next_state — ported transition table ─────────────────────────────────

    #[test]
    fn next_state_ok_replaces_anything() {
        let next = next_state(
            BoardState::Err {
                err: "boom".to_owned(),
            },
            Ok(vec![sample_row(
                "S9",
                "Spandau",
                "2030-01-01T16:05:00+01:00",
                0,
            )]),
            now(),
            "16:00",
        );
        match next {
            BoardState::Ok {
                at_unix,
                at_hhmm,
                items,
            } => {
                assert_eq!(at_unix, now());
                assert_eq!(at_hhmm, "16:00");
                assert_eq!(items.len(), 1);
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn next_state_ok_then_err_becomes_stale_and_recovers() {
        let items = vec![sample_row("S9", "Spandau", "2030-01-01T16:05:00+01:00", 0)];
        let ok = BoardState::Ok {
            at_unix: now(),
            at_hhmm: "16:00".to_owned(),
            items: items.clone(),
        };
        // 10 min later, below the drop threshold → Stale, keeping the old list.
        let stale = next_state(ok, Err("net".to_owned()), now() + 10 * 60, "16:10");
        let BoardState::Stale {
            at_hhmm,
            items: kept,
            err,
            ..
        } = &stale
        else {
            panic!("expected Stale, got {stale:?}");
        };
        assert_eq!(at_hhmm, "16:00", "keeps the last-good time");
        assert_eq!(kept.len(), 1);
        assert_eq!(err, "net");
        // A later success recovers to Ok.
        let recovered = next_state(
            stale,
            Ok(vec![sample_row(
                "S46",
                "Königs Wusterhausen",
                "2030-01-01T16:20:00+01:00",
                0,
            )]),
            now() + 15 * 60,
            "16:15",
        );
        assert!(matches!(recovered, BoardState::Ok { .. }));
    }

    #[test]
    fn next_state_stale_drops_to_err_at_the_threshold() {
        let stale = BoardState::Stale {
            at_unix: now(),
            at_hhmm: "16:00".to_owned(),
            items: vec![sample_row("S9", "Spandau", "2030-01-01T16:05:00+01:00", 0)],
            err: "old".to_owned(),
        };
        // Exactly 30 min later — the `>=` comparison must drop.
        let dropped = next_state(stale, Err("still net".to_owned()), now() + 30 * 60, "16:30");
        assert!(matches!(dropped, BoardState::Err { .. }));
    }

    #[test]
    fn next_state_loading_or_err_on_error_stays_err() {
        assert!(matches!(
            next_state(BoardState::Loading, Err("boom".to_owned()), now(), "16:00"),
            BoardState::Err { .. }
        ));
        let next = next_state(
            BoardState::Err {
                err: "old".to_owned(),
            },
            Err("new".to_owned()),
            now(),
            "16:00",
        );
        match next {
            BoardState::Err { err } => assert_eq!(err, "new"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[test]
    fn trip_id_is_preserved_through_a_refresh_fold() {
        // A refresh replaces the list; the new rows keep their HAFAS trip_ids
        // (stable across refreshes — the anchor #236's arm-a-train folds onto).
        let (mut board, _rx) = fresh();
        let first = sample_row("S9", "Spandau", "2030-01-01T16:05:00+01:00", 0);
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![first]))));
        let mut refreshed = sample_row("S9", "Spandau", "2030-01-01T16:08:00+01:00", 0);
        refreshed.trip_id = "trip-stable-across-refresh".to_owned();
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![refreshed]))));
        let BoardState::Ok { items, .. } = &board.state else {
            panic!("expected Ok");
        };
        assert_eq!(items[0].trip_id, "trip-stable-across-refresh");
    }

    // ── The reducer: snapshot, visibility gate ───────────────────────────────

    #[test]
    fn snapshot_updates_the_clock() {
        let (mut board, _rx) = fresh();
        board.update(Input::Snapshot(hytte_plugin::proto::StateSnapshot {
            clock: Some(hytte_plugin::proto::ClockState {
                iso: "2030-01-01T16:00:00+01:00".to_owned(),
                unix: 42,
            }),
        }));
        assert_eq!(board.now_unix, 42);
        assert_eq!(board.now_iso, "2030-01-01T16:00:00+01:00");
    }

    #[test]
    fn visibility_flip_emits_the_gate_command_down_the_lane() {
        let (mut board, mut rx) = fresh();
        let fx = board.update(Input::SlotVisible(true));
        assert!(fx.is_empty(), "the board asks nothing of the shell");
        assert!(matches!(rx.try_recv(), Ok(Cmd::SetVisible(true))));
        board.update(Input::SlotVisible(false));
        assert!(matches!(rx.try_recv(), Ok(Cmd::SetVisible(false))));
    }

    #[test]
    fn manifest_subscribes_clock_and_slot_visible() {
        // The board gates its poll task on visibility, so it MUST subscribe
        // `SlotVisible` — the push is opt-in via the manifest (#305), so without
        // the subscription the host would never send the edges the gate needs.
        let m = Board::manifest();
        assert_eq!(m.mount, Mount::SidebarBottom);
        assert!(
            m.subscribes.contains(&StateKey::Clock),
            "Clock drives the per-second relabel"
        );
        assert!(
            m.subscribes.contains(&StateKey::SlotVisible),
            "SlotVisible opts the board into the visibility push it gates on (#305)"
        );
    }

    // ── view: every state renders the expected tree ──────────────────────────

    fn root_children(board: &Board) -> Vec<Node> {
        let Node::ListBox {
            classes, children, ..
        } = board.view().tree
        else {
            panic!("root is a ListBox");
        };
        assert_eq!(classes, vec!["ts-departures".to_owned()]);
        children
    }

    /// Unwrap the arm Button that now wraps every departure row (#236) → its
    /// inner `Node::Row`. The tap wrapper is transparent to the row-shape asserts.
    fn row_of(node: &Node) -> &Node {
        let Node::Button { child, .. } = node else {
            panic!("a departure row is wrapped in an arm Button");
        };
        child
    }

    /// A clock `Input::Snapshot` at `rfc3339` — the arm-a-train tick trigger.
    fn snapshot_at(rfc3339: &str) -> Input<BoardMsg> {
        Input::Snapshot(hytte_plugin::proto::StateSnapshot {
            clock: Some(hytte_plugin::proto::ClockState {
                iso: rfc3339.to_owned(),
                unix: ts(rfc3339),
            }),
        })
    }

    #[test]
    fn view_loading_is_a_single_status_line() {
        let (board, _rx) = fresh();
        let kids = root_children(&board);
        assert_eq!(kids.len(), 1);
        assert!(matches!(
            &kids[0],
            Node::Text { text, classes, .. }
                if text == "loading departures…" && classes == &["ts-departures-loading"]
        ));
    }

    #[test]
    fn view_no_station_error_is_shown_plainly() {
        let (mut board, _rx) = fresh();
        board.update(Input::App(BoardMsg::Fetched(Err(
            "no departures station configured — set `station` in places.toml".to_owned(),
        ))));
        let kids = root_children(&board);
        assert!(matches!(
            &kids[0],
            Node::Text { text, classes, .. }
                if text.starts_with("no departures station configured")
                    && classes == &["ts-departures-error"]
        ));
    }

    #[test]
    fn view_network_error_names_the_configured_backend_not_bvg() {
        // #1124: a vbb/db config's fetch failure must not read "can't reach
        // BVG" — `feed` already stamped the real backend in.
        let (mut board, _rx) = fresh();
        board.update(Input::App(BoardMsg::Fetched(Err(
            "can't reach VBB: http: connection refused".to_owned(),
        ))));
        let kids = root_children(&board);
        assert!(matches!(
            &kids[0],
            Node::Text { text, classes, .. }
                if text == "can't reach VBB: http: connection refused"
                    && classes == &["ts-departures-error"]
        ));
    }

    #[test]
    fn view_data_renders_rows_and_omits_departed() {
        let (mut board, _rx) = fresh();
        board.now_unix = now();
        board.now_iso = "2030-01-01T16:00:00+01:00".to_owned();
        let mut cancelled = sample_row("S8", "Wildau", "2030-01-01T16:12:00+01:00", 0);
        cancelled.cancelled = true;
        cancelled.delay_minutes = 3;
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![
            sample_row("S9", "Spandau", "2030-01-01T16:05:00+01:00", 0),
            cancelled,
            // Already departed (past the 30 s grace): must be pruned from view.
            sample_row("S46", "Gone", "2030-01-01T15:50:00+01:00", 0),
        ]))));

        let kids = root_children(&board);
        assert_eq!(kids.len(), 2, "the departed row is pruned");

        // First row: badge S9 + destination + time, no delay badge. Each row is
        // wrapped in an arm Button now (#236), so unwrap before shape-asserting.
        let Node::Row {
            classes, children, ..
        } = row_of(&kids[0])
        else {
            panic!("row is a Row");
        };
        assert_eq!(classes, &["ts-departure-row".to_owned()]);
        assert!(matches!(
            &children[0],
            Node::Label { text, classes, .. }
                if text == "S9" && classes.contains(&"ts-line-S9".to_owned())
        ));
        assert!(matches!(
            &children[1],
            Node::Text { text, classes, .. }
                if text == "Spandau" && classes == &["ts-departure-direction"]
        ));
        assert!(matches!(
            &children[2],
            Node::Label { text, classes, .. }
                if text == "5 min · 16:05" && classes == &["ts-departure-time"]
        ));
        assert_eq!(children.len(), 3, "on-time row has no delay badge");

        // Second row: cancelled → ts-cancelled class + a delay badge.
        let Node::Row {
            classes, children, ..
        } = row_of(&kids[1])
        else {
            panic!("row is a Row");
        };
        assert!(classes.contains(&"ts-cancelled".to_owned()));
        assert!(matches!(
            children.last(),
            Some(Node::Label { text, classes, .. })
                if text == "+3" && classes == &["ts-departure-delay"]
        ));
    }

    #[test]
    fn view_unreachable_row_is_faded() {
        let (mut board, _rx) = fresh();
        board.now_unix = now();
        // 3 min out, 10 min walk → unreachable → ts-departure-unreachable.
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![sample_row(
            "S9",
            "Spandau",
            "2030-01-01T16:03:00+01:00",
            10,
        )]))));
        let kids = root_children(&board);
        let Node::Row { classes, .. } = row_of(&kids[0]) else {
            panic!("row is a Row");
        };
        assert!(classes.contains(&"ts-departure-unreachable".to_owned()));
    }

    #[test]
    fn view_empty_items_shows_the_empty_line() {
        let (mut board, _rx) = fresh();
        board.update(Input::App(BoardMsg::Fetched(Ok(Vec::new()))));
        let kids = root_children(&board);
        assert_eq!(kids.len(), 1);
        assert!(matches!(
            &kids[0],
            Node::Text { classes, .. } if classes == &["ts-departures-empty"]
        ));
    }

    #[test]
    fn view_stale_shows_rows_then_a_footer() {
        let (mut board, _rx) = fresh();
        board.now_unix = now();
        board.now_iso = "2030-01-01T16:00:00+01:00".to_owned();
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![sample_row(
            "S9",
            "Spandau",
            "2030-01-01T16:05:00+01:00",
            0,
        )]))));
        // A later failure, within the drop window → Stale (rows + footer).
        board.now_unix = now() + 5 * 60;
        board.update(Input::App(BoardMsg::Fetched(Err("http: down".to_owned()))));
        let kids = root_children(&board);
        assert_eq!(kids.len(), 2, "one row + the stale footer");
        assert!(matches!(row_of(&kids[0]), Node::Row { .. }));
        assert!(matches!(
            &kids[1],
            Node::Text { text, classes, .. }
                if text.contains("stale (last good 16:00") && classes == &["ts-departures-stale-footer"]
        ));
    }

    // ── Arm-a-train leave-by nudge (#236) ─────────────────────────────────────

    #[test]
    fn manifest_declares_raise_osd_capability() {
        // Arm-a-train brokers `Effect::RaiseOsd`, so the manifest must request the
        // matching capability.
        let m = Board::manifest();
        assert!(
            m.capabilities.contains(&Capability::RaiseOsd),
            "the board raises OSD nudges, so it requests the RaiseOsd cap"
        );
    }

    #[test]
    fn manifest_provides_the_departures_datasource() {
        // #509: the board serves its next departures as the `departures` datasource,
        // so it declares `DatasourceProvider` + a matching `provides` entry.
        let m = Board::manifest();
        assert!(m.capabilities.contains(&Capability::DatasourceProvider));
        assert_eq!(m.provides.len(), 1);
        assert_eq!(m.provides[0].id, "departures");
        assert!(m.provides[0].serves_scope("next"));
    }

    #[test]
    fn detect_leave_by_crossing_fires_once_per_threshold() {
        // No baseline (just armed) never fires — it only seeds the diff.
        assert_eq!(detect_leave_by_crossing(None, 500), None);
        // Slack falling through 3 min fires Soon…
        assert_eq!(
            detect_leave_by_crossing(Some(181), 179),
            Some(LeaveByEvent::Soon)
        );
        // …and a steady state already below 3 min re-fires nothing (latched).
        assert_eq!(detect_leave_by_crossing(Some(179), 120), None);
        // Slack hitting now/0 fires Now…
        assert_eq!(
            detect_leave_by_crossing(Some(1), -1),
            Some(LeaveByEvent::Now)
        );
        // …and staying below 0 re-fires nothing.
        assert_eq!(detect_leave_by_crossing(Some(-1), -30), None);
        // A single tick spanning both thresholds fires the more urgent (Now).
        assert_eq!(
            detect_leave_by_crossing(Some(500), -5),
            Some(LeaveByEvent::Now)
        );
    }

    /// Arm the sole trip on the board and return the board for further ticks.
    fn armed_board(actual: &str, walk: u32) -> Board {
        let (mut board, _rx) = fresh();
        board.now_unix = now();
        board.now_iso = "2030-01-01T16:00:00+01:00".to_owned();
        let mut r = sample_row("S9", "Spandau", actual, walk);
        r.trip_id = "trip-armed".to_owned();
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![r]))));
        board.update(Input::event("arm:trip-armed", EventKind::Click));
        board
    }

    #[test]
    fn tap_arms_then_taps_disarms() {
        let mut board = armed_board("2030-01-01T16:14:00+01:00", 10);
        assert_eq!(board.armed.as_deref(), Some("trip-armed"));
        assert!(
            board.armed_prev_slack.is_some(),
            "arming seeds the slack baseline from the live row"
        );
        // A second tap on the same row disarms.
        let fx = board.update(Input::event("arm:trip-armed", EventKind::Click));
        assert!(fx.is_empty(), "toggling asks the shell for nothing");
        assert_eq!(board.armed, None);
        assert_eq!(board.armed_prev_slack, None);
    }

    #[test]
    fn armed_row_gets_the_class() {
        let board = armed_board("2030-01-01T16:14:00+01:00", 10);
        let kids = root_children(&board);
        // The row is wrapped in an arm Button keyed by trip_id; the inner Row
        // carries the armed class.
        let Node::Button { id, child, .. } = &kids[0] else {
            panic!("row is wrapped in an arm Button");
        };
        assert_eq!(id, "arm:trip-armed");
        let Node::Row { classes, .. } = child.as_ref() else {
            panic!("the button child is the Row");
        };
        assert!(classes.contains(&"ts-departure-armed".to_owned()));
    }

    #[test]
    fn armed_resolves_against_live_rows() {
        // Arm a trip, then a refresh MOVES its departure time (a delay lands). The
        // armed lookup must reflect the NEW time — we resolve by trip_id against
        // the live rows each tick, never a frozen arm-time copy (stale-snapshot
        // guard).
        let mut board = armed_board("2030-01-01T16:14:00+01:00", 10);
        let mut moved = sample_row("S9", "Spandau", "2030-01-01T16:19:00+01:00", 10);
        moved.trip_id = "trip-armed".to_owned();
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![moved]))));
        let row = board.armed_row().expect("armed trip still on the board");
        assert_eq!(row.actual_unix, ts("2030-01-01T16:19:00+01:00"));
        assert_eq!(row.hhmm, "16:19");
    }

    #[test]
    fn unarmed_emits_no_effect() {
        let (mut board, _rx) = fresh();
        board.now_unix = now();
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![sample_row(
            "S9",
            "Spandau",
            "2030-01-01T16:03:00+01:00",
            10,
        )]))));
        // A clock tick with nothing armed asks the shell for nothing.
        let fx = board.update(snapshot_at("2030-01-01T16:03:30+01:00"));
        assert!(fx.is_empty());
    }

    #[test]
    fn armed_snapshot_crossing_raises_leave_by_osd() {
        // 16:14 departure, 10 min walk → slack 4 min at arm (16:00). One minute
        // on, slack falls to 3 min → the "leave soon" crossing.
        let mut board = armed_board("2030-01-01T16:14:00+01:00", 10);
        let fx = board.update(snapshot_at("2030-01-01T16:01:00+01:00"));
        assert_eq!(fx.len(), 1, "the 3-min crossing raises one nudge");
        let Effect::RaiseOsd { title, body, icon } = &fx[0] else {
            panic!("expected a RaiseOsd effect, got {:?}", fx[0]);
        };
        assert_eq!(title, "Leave soon");
        assert_eq!(body, "S9 · Spandau · 16:14");
        assert_eq!(icon.as_deref(), Some("appointment-soon-symbolic"));
        // The next tick, still below 3 min, latches — no re-fire.
        let fx2 = board.update(snapshot_at("2030-01-01T16:01:30+01:00"));
        assert!(
            fx2.is_empty(),
            "a steady state below the threshold re-fires nothing"
        );
    }

    #[test]
    fn armed_auto_disarms_when_trip_leaves_the_board() {
        let mut board = armed_board("2030-01-01T16:14:00+01:00", 10);
        assert_eq!(board.armed.as_deref(), Some("trip-armed"));
        // A refresh where the armed trip has dropped off the board entirely.
        board.update(Input::App(BoardMsg::Fetched(Ok(vec![sample_row(
            "S46",
            "Gone",
            "2030-01-01T16:20:00+01:00",
            0,
        )]))));
        // The next tick resolves against the live rows, finds it missing, disarms.
        let fx = board.update(snapshot_at("2030-01-01T16:05:00+01:00"));
        assert!(fx.is_empty());
        assert_eq!(board.armed, None, "a vanished armed trip auto-disarms");
    }

    /// Reference-frame check: unix arithmetic is timezone-free, so `now()` and
    /// the sample instants sit on the same absolute line regardless of the
    /// machine's `Local` (there's no tzdata under `nix build`).
    #[test]
    fn reference_now_precedes_the_sample_departures() {
        assert!(now() < ts("2030-01-01T16:05:00+01:00"));
    }

    // ── datasource staleness, backend label, pre-clock stamping ──────────────

    fn answer(board: &Board, at: i64, params: &str) -> DatasourceOutcome {
        let Effect::DatasourceResult { outcome, .. } = board.answer_query_at(1, params, at) else {
            panic!("a DatasourceResult");
        };
        outcome
    }

    fn ok_board(rows: Vec<Row>, at_unix: i64) -> Board {
        let (mut board, _rx) = fresh();
        board.state = BoardState::Ok {
            at_unix,
            at_hhmm: "16:00".to_owned(),
            items: rows,
        };
        board
    }

    // ── a query wakes one fetch ──────────────────────────────────────────────

    fn query(board: &mut Board, id: u64) -> Vec<Effect> {
        board.update(Input::DatasourceQuery {
            request_id: id,
            datasource: PLUGIN_ID.to_owned(),
            scope: SCOPE_NEXT.to_owned(),
            params: "{}".to_owned(),
        })
    }

    fn outcome_of(fx: &Effect) -> (&u64, &DatasourceOutcome) {
        let Effect::DatasourceResult {
            request_id,
            outcome,
        } = fx
        else {
            panic!("a DatasourceResult");
        };
        (request_id, outcome)
    }

    /// A board with a clock at `now()` whose last good fetch is an hour old.
    fn hour_old_board() -> (Board, CmdReceiver<Cmd>) {
        let (mut board, rx) = fresh();
        board.update(snapshot_at("2030-01-01T16:00:00+01:00"));
        board.state = BoardState::Ok {
            at_unix: now() - 3600,
            at_hhmm: "15:00".to_owned(),
            items: vec![sample_row("S9", "X", "2030-01-01T16:05:00+01:00", 0)],
        };
        (board, rx)
    }

    #[test]
    fn a_stale_query_parks_and_wakes_exactly_one_fetch() {
        let (mut board, mut rx) = hour_old_board();
        assert!(query(&mut board, 1).is_empty(), "parked, not answered");
        assert!(query(&mut board, 2).is_empty(), "coalesced onto the fetch");
        assert!(matches!(rx.try_recv(), Ok(Cmd::Refresh)));
        assert!(rx.try_recv().is_err(), "one fetch for both queries");
    }

    #[test]
    fn the_landing_fetch_answers_every_parked_query() {
        let (mut board, _rx) = hour_old_board();
        query(&mut board, 1);
        query(&mut board, 2);
        let fx = board.update(Input::App(BoardMsg::Fetched(Ok(vec![sample_row(
            "S9",
            "X",
            "2030-01-01T16:05:00+01:00",
            0,
        )]))));
        assert_eq!(fx.len(), 2);
        for (fx, id) in fx.iter().zip([1, 2]) {
            let (rid, outcome) = outcome_of(fx);
            assert_eq!(*rid, id);
            assert!(matches!(outcome, DatasourceOutcome::Ready(_)));
        }
        assert!(board.pending.is_empty() && !board.refresh_inflight);
    }

    #[test]
    fn a_failed_wake_answers_stale() {
        let (mut board, _rx) = hour_old_board();
        query(&mut board, 1);
        let fx = board.update(Input::App(BoardMsg::Fetched(Err("down".to_owned()))));
        let (_, outcome) = outcome_of(&fx[0]);
        assert!(matches!(outcome, DatasourceOutcome::Failed { message, .. } if message == "stale"));
    }

    #[test]
    fn fresh_data_answers_at_once_without_a_fetch() {
        let (mut board, mut rx) = hour_old_board();
        board.state = BoardState::Ok {
            at_unix: now() - 10,
            at_hhmm: "15:59".to_owned(),
            items: vec![sample_row("S9", "X", "2030-01-01T16:05:00+01:00", 0)],
        };
        let fx = query(&mut board, 1);
        assert!(matches!(outcome_of(&fx[0]).1, DatasourceOutcome::Ready(_)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_floor_stops_a_chatty_consumer_from_polling() {
        let (mut board, mut rx) = hour_old_board();
        query(&mut board, 1);
        assert!(matches!(rx.try_recv(), Ok(Cmd::Refresh)));
        board.update(Input::App(BoardMsg::Fetched(Err("down".to_owned()))));
        // Inside the floor: answered on the spot, no second fetch.
        board.update(snapshot_at("2030-01-01T16:00:05+01:00"));
        let fx = query(&mut board, 2);
        assert_eq!(fx.len(), 1, "answered immediately");
        assert!(rx.try_recv().is_err(), "no wake inside the floor");
        // Past the floor: wakes again.
        board.update(snapshot_at("2030-01-01T16:00:16+01:00"));
        assert!(query(&mut board, 3).is_empty());
        assert!(matches!(rx.try_recv(), Ok(Cmd::Refresh)));
    }

    #[test]
    fn a_parked_query_is_answered_before_the_host_times_out() {
        let (mut board, _rx) = hour_old_board();
        query(&mut board, 1);
        let early = board.update(snapshot_at("2030-01-01T16:00:07+01:00"));
        assert!(early.is_empty(), "still inside the deadline");
        let fx = board.update(snapshot_at("2030-01-01T16:00:08+01:00"));
        assert_eq!(fx.len(), 1);
        assert!(matches!(
            outcome_of(&fx[0]).1,
            DatasourceOutcome::Failed { message, .. } if message == "stale"
        ));
        assert!(board.pending.is_empty());
    }

    #[test]
    fn an_unanswered_wake_does_not_stick_the_inflight_flag() {
        let (mut board, mut rx) = hour_old_board();
        query(&mut board, 1);
        assert!(matches!(rx.try_recv(), Ok(Cmd::Refresh)));
        // The refresh is never answered. Past the deadline the query is
        // answered `stale` and the flag clears.
        board.update(snapshot_at("2030-01-01T16:00:09+01:00"));
        assert!(!board.refresh_inflight);
        // Past the floor too, the next query wakes a fresh fetch rather than
        // parking behind a ghost.
        board.update(snapshot_at("2030-01-01T16:00:16+01:00"));
        assert!(query(&mut board, 2).is_empty());
        assert!(matches!(rx.try_recv(), Ok(Cmd::Refresh)));
    }

    #[test]
    fn a_loading_board_wakes_a_fetch_too() {
        let (mut board, mut rx) = fresh();
        board.update(snapshot_at("2030-01-01T16:00:00+01:00"));
        assert!(query(&mut board, 1).is_empty());
        assert!(matches!(rx.try_recv(), Ok(Cmd::Refresh)));
    }

    #[test]
    fn datasource_bound_is_four_refresh_periods() {
        assert_eq!(
            u64::try_from(DATASOURCE_MAX_AGE_SECS).unwrap(),
            4 * feed::REFRESH_WHILE_OPEN.as_secs()
        );
    }

    #[test]
    fn datasource_prunes_departed_rows() {
        let board = ok_board(
            vec![
                sample_row("S9", "Gone", "2030-01-01T15:59:00+01:00", 0),
                sample_row("S46", "Soon", "2030-01-01T16:05:00+01:00", 0),
            ],
            now(),
        );
        let DatasourceOutcome::Ready(json) = answer(&board, now(), "{}") else {
            panic!("ready");
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["line"], "S46");
        assert_eq!(v[0]["in_minutes"], 5);
    }

    #[test]
    fn datasource_limit_applies_after_the_prune() {
        let board = ok_board(
            vec![
                sample_row("S9", "Gone", "2030-01-01T15:59:00+01:00", 0),
                sample_row("S46", "A", "2030-01-01T16:05:00+01:00", 0),
                sample_row("S8", "B", "2030-01-01T16:06:00+01:00", 0),
            ],
            now(),
        );
        let DatasourceOutcome::Ready(json) = answer(&board, now(), r#"{"limit":1}"#) else {
            panic!("ready");
        };
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["line"], "S46");
    }

    #[test]
    fn datasource_refuses_a_board_older_than_the_bound() {
        let rows = vec![sample_row("S9", "X", "2030-01-01T17:30:00+01:00", 0)];
        let board = ok_board(rows, now());
        // Exactly at the bound still answers; one second past fails.
        assert!(matches!(
            answer(&board, now() + DATASOURCE_MAX_AGE_SECS, "{}"),
            DatasourceOutcome::Ready(_)
        ));
        let DatasourceOutcome::Failed { message, .. } =
            answer(&board, now() + DATASOURCE_MAX_AGE_SECS + 1, "{}")
        else {
            panic!("stale must fail");
        };
        assert_eq!(message, "stale");
    }

    #[test]
    fn datasource_refuses_a_stale_state_too() {
        let (mut board, _rx) = fresh();
        board.state = BoardState::Stale {
            at_unix: now(),
            at_hhmm: "16:00".to_owned(),
            items: vec![sample_row("S9", "X", "2030-01-01T17:30:00+01:00", 0)],
            err: "down".to_owned(),
        };
        assert!(matches!(
            answer(&board, now() + 3600, "{}"),
            DatasourceOutcome::Failed { .. }
        ));
    }

    #[test]
    fn empty_text_names_the_configured_backend() {
        assert_eq!(
            empty_text(Some("VBB")),
            "no matching S-Bahn departures right now (VBB)"
        );
        assert!(!empty_text(None).contains('('));
    }

    #[test]
    fn view_empty_text_uses_the_backend_label() {
        let (mut board, _rx) = fresh();
        board.update(Input::App(BoardMsg::Backend("DB".to_owned())));
        board.update(Input::App(BoardMsg::Fetched(Ok(Vec::new()))));
        let kids = root_children(&board);
        let Node::Text { text, .. } = &kids[0] else {
            panic!("a Text");
        };
        assert!(text.contains("(DB)") && !text.contains("BVG"), "{text}");
    }

    #[test]
    fn clock_or_uses_wall_time_only_before_the_first_push() {
        let (mut board, _rx) = fresh();
        assert_eq!(
            board.clock_or(|| (99, "2031-02-03T04:05:06+00:00".to_owned())),
            (99, "2031-02-03T04:05:06+00:00".to_owned())
        );
        board.update(snapshot_at("2030-01-01T16:00:00+01:00"));
        assert_eq!(
            board.clock_or(|| panic!("the host clock wins once pushed")),
            (now(), "2030-01-01T16:00:00+01:00".to_owned())
        );
    }

    #[test]
    fn a_fetch_before_the_first_clock_push_is_stamped_with_real_time() {
        let (mut board, _rx) = fresh();
        board.update(Input::App(BoardMsg::Fetched(Ok(Vec::new()))));
        let BoardState::Ok {
            at_unix, at_hhmm, ..
        } = &board.state
        else {
            panic!("Ok");
        };
        assert!(*at_unix > 1_700_000_000, "a real, non-zero timestamp");
        assert_ne!(at_hhmm, "--:--");
        // A failure right after is Stale, not dropped to Err.
        board.update(Input::App(BoardMsg::Fetched(Err("down".to_owned()))));
        assert!(matches!(board.state, BoardState::Stale { .. }));
    }
}

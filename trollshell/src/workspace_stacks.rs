//! Start and Stop for a workspace stack (#1071 §3.3/§3.4), and the three-state
//! derivation the cards are drawn from.
//!
//! # Why this is not in `panels/workspaces.rs`
//!
//! None of it is GTK. A Start runs on the tokio runtime — it opens niri sockets,
//! calls the user manager and waits out a grace window — and the registry the
//! page's signals live in is thread-local to the GTK main thread, so a
//! transaction cannot read them. It publishes into `starting` instead, a
//! process-global `Mutable` the page binds to, which is the ordinary
//! handles-from-work split (`hytte-reactive`'s module doc) with the handle
//! living here rather than in a service, because in-flight Starts are the
//! shell's own transient state and not a daemon's.
//!
//! # The seam
//!
//! Everything the transactions need from the world is `Ops`, and every
//! *decision* is a pure function over a snapshot (`plan_start`,
//! `stop_plan`, `state_of`, `stray_moves`). That split is what lets
//! #1071 §7's Start and Stop mutations be falsified without a compositor: the
//! pure planners answer "what would this do", and `start`/`stop` over a
//! scripted `Ops` answer "and in what order, and what did it check first".

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hytte::futures_signals::signal::{Mutable, Signal, SignalExt};
use hytte::services::niri::{self, Window, Workspace, WorkspaceAction};
use hytte::services::systemd;

use crate::components::desktop_entry::{self, Launchable};
use crate::config::workspaces::{Layout, Stack, StackApp, Workspaces};
use crate::launch::{self, Launch};

/// How long after the launches a Start keeps reconciling stray windows
/// (#1071 §3.4 step 2). An app that opens its window later than this keeps it
/// wherever niri put it; the card still shows the stack, because the icons come
/// from the workspace's windows.
///
/// `RUN_COMMAND_TIMEOUT`'s class — long enough for a browser's first window,
/// short enough that a Start does not look wedged.
const GRACE: Duration = Duration::from_secs(10);

/// How often the grace window re-reads niri's window list.
const GRACE_TICK: Duration = Duration::from_millis(500);

/// The layout CLI (#1019/#1026). Resolved off `PATH` the way the user's niri
/// binds already assume; absent is one warning, not an error.
const LAYOUT_BIN: &str = "hytte-plugin-niri-layouts";

/// How long a Stop waits between checks for its slice to go down, and how many
/// times. `StopUnit` enqueues a job; see [`wait_for_slice_down`].
const SLICE_STOP_TICK: Duration = Duration::from_millis(200);
const SLICE_STOP_TICKS: u32 = 25;

/// The ceiling on `Starting`.
///
/// `niri-ipc`'s `Socket` has no read timeout and `spawn_blocking` is not
/// cancellable, so a compositor that accepts a request and never answers parks
/// the task **and the card's button with it**, for the life of the shell. This
/// does not rescue the task — nothing can — but it does hand the button back,
/// so the worst case is a Start the user can retry rather than a card that is
/// dead until the shell restarts. Generous: it has to outlast a real Start,
/// which is [`GRACE`] plus however long the apps take to launch.
const STARTING_CEILING: Duration = Duration::from_secs(90);

/// The ceiling on one editor row's own direct start (#1312 review MED-3).
///
/// Shorter than [`STARTING_CEILING`] on purpose: a full Start covers *every*
/// app in the stack, sequentially, plus [`GRACE`]; [`run_app_start`] is one
/// launch plus the same [`GRACE`] window (spent inside its own `reconcile`
/// call), so it needs `GRACE` plus headroom for one `systemd-run`/D-Bus
/// activation, not for a whole stack's worth. Without this, a wedged
/// `Live::launch` (`.output().await` on `systemd-run`, no timeout of its own)
/// or a wedged `Live::activate` (a `oneshot` fed from a `MainContext::invoke`
/// closure that never runs) leaves [`APP_STARTING`] set — and unlike
/// `STARTING`, closing and reopening the Edit form does not clear a
/// process-global `Mutable`, so the row would stay a dead spinner for the
/// life of the shell.
const APP_STARTING_CEILING: Duration = Duration::from_secs(20);

/// The ceiling on an ephemeral card's Save ([`run_save`], #1559).
///
/// A Save holds [`PLAN_AND_NAME`] across three niri round trips (the name
/// check, the `SetName` batch and the read-back) and a file write, and none of
/// those round trips has a read timeout, for [`STARTING_CEILING`]'s reason. A
/// Save that niri never answered would otherwise keep the lock for the life of
/// the shell: every later Start would sit behind it until its own ceiling, and
/// every later Save would show "Saving…" for good. Past this, the Save's future
/// is dropped, its guard with it, and the form is told the Save failed.
///
/// Much shorter than [`STARTING_CEILING`] on purpose. That one has to outlast a
/// whole Start, [`GRACE`] and every app launch included; a Save launches
/// nothing and waits on nothing but those round trips, which take milliseconds
/// on a live compositor. It is also how long every Start and Save queued behind
/// a stuck Save waits, and a Start's own 90 s ceiling runs while it waits: at
/// 20 s, a Start queued behind a stuck Save still has 70 s for its own
/// transaction once the lock comes back. The same value as
/// [`APP_STARTING_CEILING`], which bounds one launch rather than a whole Start.
const SAVE_CEILING: Duration = Duration::from_secs(20);

/// A card's state (#1071 §3.3).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum StackState {
    /// The named workspace exists **and** the slice has running units or the
    /// workspace has at least one window.
    Active,
    /// Neither. The card is greyed, "not on a screen".
    #[default]
    Inactive,
    /// A Start is in flight. The button is disabled and the card says so.
    Starting,
}

/// The names with a Start in flight.
///
/// A process-global `Mutable` rather than a registry handle: it is written from
/// the runtime and read on the GTK thread, which is exactly the direction the
/// registry cannot go. Same shape as `hytte-reactive`'s own `health::TASKS` and
/// `hytte-services`' `logind::SESSION_LOCKED`.
static STARTING: LazyLock<Mutable<BTreeSet<String>>> =
    LazyLock::new(|| Mutable::new(BTreeSet::new()));

/// Signal of the names with a Start in flight.
pub(crate) fn starting() -> impl Signal<Item = BTreeSet<String>> {
    STARTING.signal_cloned()
}

/// Serializes the **plan-and-name** phase of every Start in this process: from
/// the housekeeping's first snapshot to the read-back that shows the name
/// landed ([`start`]'s steps 1–4). An ephemeral card's Save ([`save`]) names a
/// workspace too, and holds it for the whole of its check, write, name and
/// read-back, for at most [`SAVE_CEILING`].
///
/// [`plan_start`] decides from a snapshot, and only a name that has landed makes
/// a workspace unavailable to the next plan. So two Starts of different stacks
/// clicked a moment apart could both read their snapshot before either batch
/// landed, both pick the same free workspace, and the second `SetWorkspaceName`
/// would rename the first stack's workspace (#1559, left open by #1514). Under
/// this lock the second Start's snapshot is read after the first one's name is
/// on its workspace, so the planner sees that workspace as taken.
///
/// [`STARTING`] cannot do this: it stops a second Start of the **same** stack,
/// and keeps the housekeeping off an in-flight stack's name, but says nothing
/// about which workspace either one will take. An autostart run's own Starts
/// never contend for it, since it awaits each in turn; a click during the run
/// does.
///
/// Async rather than `std::sync`, because it is held across the niri round
/// trips. It is released before the launches and the grace window, so a Start
/// waits on another only for a few IPC calls, never for its apps.
static PLAN_AND_NAME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The `"<name>#<index>"` keys with a single-app start in flight (#1312) — the
/// Edit form's own echo of [`STARTING`], scoped to one row rather than the
/// whole stack: a click on the editor's dim icon runs [`run_app_start`]
/// directly, without the rest of a full [`start`], so the card-level marker is
/// the wrong shape for it (it would also disable every *other* row's icon and
/// the whole card's Start/Stop button for the length of one launch).
static APP_STARTING: LazyLock<Mutable<BTreeSet<String>>> =
    LazyLock::new(|| Mutable::new(BTreeSet::new()));

/// Signal of the `"<name>#<index>"` keys with a single-app start in flight.
/// See [`APP_STARTING`].
pub(crate) fn app_starting() -> impl Signal<Item = BTreeSet<String>> {
    APP_STARTING.signal_cloned()
}

/// The key one editor row's in-flight marker is filed under in
/// [`APP_STARTING`] — `name` and `index` together, the same pair
/// [`app_launch`]'s own unit naming is keyed on, since a stack may legitimately
/// list one desktop entry twice.
#[must_use]
pub(crate) fn app_starting_key(name: &str, index: usize) -> String {
    format!("{name}#{index}")
}

/// The stacks with at least one unit up, as of the last poll.
static SLICES_UP: LazyLock<Mutable<BTreeSet<String>>> =
    LazyLock::new(|| Mutable::new(BTreeSet::new()));

/// Signal of the stacks with at least one unit up — the *other* source
/// [`state_of`] derives `Active` from.
pub(crate) fn slices_up() -> impl Signal<Item = BTreeSet<String>> {
    SLICES_UP.signal_cloned()
}

/// How often the shell asks systemd which stacks are up.
///
/// systemd has no signal for "a unit inside this slice went away" short of
/// `Subscribe()` plus a `JobRemoved` filter, and the answer only has to be
/// right within a beat — the *window* half of the derivation is event-driven
/// and covers every ordinary case; this is what catches the two it cannot
/// (units lingering after the last window closed, and the first draw after a
/// shell restart). One `ListUnitsByPatterns` per tick, for every stack at once.
const SLICE_POLL: Duration = Duration::from_secs(3);

/// Start the slice poll. Called once, from `main.rs`.
///
/// A `spawn_supervised` task rather than a `Service` because there is no daemon
/// state to hold: the answer is a systemd query, and the handle it publishes to
/// is the same process-global shape [`STARTING`] uses and for the same reason —
/// it is written from the runtime and read on the GTK thread.
///
/// `main.rs` is its only caller, and `main.rs` is not part of the shadow `[lib]`
/// target (#674/#738) — so inside that target this is an orphan `dead_code`
/// cannot tell from a genuine one, the same situation `scale`'s own
/// `#[allow(dead_code)]` in `lib.rs` documents. Scoped to this one item rather
/// than the module, so anything else here that stops being called still reds.
#[allow(dead_code)]
pub(crate) fn spawn_pollers() {
    hytte::reactive::spawn_supervised("workspace-slices", || async {
        loop {
            match systemd::workspace_slices_up().await {
                Ok(up) => SLICES_UP.set_neq(up),
                Err(e) => tracing::debug!(error = %e, "workspace slice poll failed"),
            }
            tokio::time::sleep(SLICE_POLL).await;
        }
    });
}

/// One card's state, from the two sources #1071 §3.3 derives it from.
///
/// Deriving from windows alone misreads three ordinary cases — mid-Start, every
/// window closed by hand while the units linger, and the first poll after a
/// shell restart — and each one offered a Start that would have hit §3.4's
/// naming hazard.
#[must_use]
pub(crate) fn state_of(
    name: &str,
    workspaces: &[Workspace],
    windows: &[Window],
    slice_up: bool,
    starting: &BTreeSet<String>,
) -> StackState {
    if starting.contains(name) {
        return StackState::Starting;
    }
    let Some(workspace) = named(workspaces, name) else {
        return StackState::Inactive;
    };
    let has_windows = windows.iter().any(|w| w.workspace_id == Some(workspace.id));
    if slice_up || has_windows {
        StackState::Active
    } else {
        StackState::Inactive
    }
}

/// The workspace carrying `name`, matched the way niri matches it — case
/// **insensitively** (`find_workspace_by_name`).
///
/// Using `==` here would let a workspace named `Chat` hide from a stack named
/// `chat` while still occupying the name, so the next Start's `SetWorkspaceName`
/// would silently no-op and the card would sit Inactive with no error.
fn named<'w>(workspaces: &'w [Workspace], name: &str) -> Option<&'w Workspace> {
    workspaces.iter().find(|w| {
        w.name
            .as_ref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    })
}

/// The lingering empty workspaces whose names should be released (#1071 §3.4's
/// housekeeping).
///
/// A stack goes Inactive when its windows are gone, but niri does not remove the
/// workspace immediately — `clean_up_workspaces` skips the active and the
/// trailing one — so the name stays taken. And `SetWorkspaceName` **silently
/// does nothing** when the name is taken, so without this the next Start names
/// nothing, launches onto the focused workspace and leaves the card Inactive
/// with no error anywhere. Releasing the name is what makes Start's "the name is
/// free" precondition true rather than hoped for.
///
/// Only workspaces that are *named after a known stack*, empty, whose slice is
/// down, and that have **no Start in flight**. A workspace the user named by
/// hand is not ours to unname.
///
/// # Why this sweeps every stack, and why `starting` is the guard that makes
/// that safe
///
/// A Start's housekeeping releases the stale name of *every* stack in the file,
/// not only the one being started. That is deliberate — the whole point is that
/// the name a Start is about to claim is free, and a stack whose windows are
/// gone really does have nothing on screen — but it is a **cross-stack side
/// effect of one stack's transaction**.
///
/// The window it can land in is real: a stack is named the moment its batch
/// lands, and its apps take until the grace window to open a window, so in
/// between it looks exactly like a stale name. Another stack's Start beginning
/// in that gap would `UnsetName` the name it just claimed.
///
/// **How narrow that is, precisely** (#1106 re-review): an autostart run is
/// *sequential* — `autostart_all` awaits each `run_start` to completion — so
/// within one run A's mark is always off before B begins. The only real overlap
/// is a **manual click on B while A is still in flight**: a user pressing ▶ on
/// one card during another card's Start, or during an autostart run. Narrow,
/// but the cost is a stack that silently never comes up, so the guard stays.
///
/// The stack this sweep is *for* is excluded by its caller — see
/// [`release_lingering_names`], which is where getting that wrong cost a HIGH.
///
/// A stack that is *finished* and empty (every app failed to launch) is still
/// released by the next Start, and that is the correct derivation — it has
/// nothing on screen.
#[must_use]
pub(crate) fn names_to_release(
    stacks: &BTreeMap<String, Stack>,
    workspaces: &[Workspace],
    windows: &[Window],
    slice_up: &dyn Fn(&str) -> bool,
    starting: &BTreeSet<String>,
) -> Vec<WorkspaceAction> {
    stacks
        .keys()
        .filter(|name| !starting.contains(*name))
        .filter_map(|name| {
            let workspace = named(workspaces, name)?;
            let empty = !windows.iter().any(|w| w.workspace_id == Some(workspace.id));
            (empty && !slice_up(name)).then_some(WorkspaceAction::UnsetName {
                workspace: workspace.id,
            })
        })
        .collect()
}

/// Why a Start could not be planned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StartError {
    /// Something already holds the name — including, before housekeeping has
    /// run, this stack's own lingering empty workspace.
    NameTaken,
    /// No output to start on: niri has reported none.
    NoOutput,
    /// The chosen output has no workspace a Start could take.
    NoFreeWorkspace,
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NameTaken => f.write_str("that name is already on a workspace"),
            Self::NoOutput => f.write_str("niri has reported no outputs"),
            Self::NoFreeWorkspace => f.write_str("no free workspace on that screen"),
        }
    }
}

/// What a Start will do, decided from one snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StartPlan {
    /// The workspace the stack will occupy.
    pub workspace: u64,
    /// The output it is on.
    pub output: String,
    /// `true` when the *current* workspace was empty and got adopted rather
    /// than a new one being taken (#1071 §3.4 step 1, Annika's ruling).
    pub adopted: bool,
    /// The one batch, in order.
    pub batch: Vec<WorkspaceAction>,
}

/// Plan a Start (#1071 §3.4 step 1).
///
/// Annika, 2026-09-10: *"if you start an entire stopped stack a new workspace is
/// in order. If nothing is on the current workspace, adopt current workspace"*.
/// So:
///
/// 1. Pick the output — the stack's, if it is connected; otherwise the focused
///    one. (The card says which, so a stack whose screen is unplugged does not
///    start somewhere surprising in silence.)
/// 2. If the **focused** workspace is on that output, has no windows **and no
///    name**, adopt it. That is also the ephemeral-just-saved case, where the
///    card *is* the current workspace.
/// 3. Otherwise take that output's empty trailing workspace — niri keeps one per
///    output, so a stopped stack gets a genuinely new one.
///
/// The name must be free first: `SetWorkspaceName` silently does nothing when it
/// is taken, so a Start that skipped this check would launch onto whatever was
/// focused and report success.
///
/// # Only an unnamed workspace is ever taken
///
/// Both legs take the same kind of workspace: on the output, empty, and
/// **unnamed**. The name matters as much as the emptiness, because
/// `SetWorkspaceName` on a workspace that already has a name does not fail. It
/// *renames* it. Two ordinary workspaces are empty, focused and named:
///
/// * **Another stack's, mid-Start.** A Start names and focuses its workspace in
///   its first batch, and its apps then take up to [`GRACE`] to open a window.
///   A click on a second card in that gap would have adopted the first stack's
///   workspace and renamed it, so the first stack's own read-back would find its
///   name gone and its apps would open on a workspace carrying someone else's.
///   [`names_to_release`] already keeps a [`STARTING`] stack's name for exactly
///   this window. Adopting it here would undo that guard.
/// * **One the user named by hand.** [`names_to_release`] calls that "not ours
///   to unname", and renaming it is no different.
///
/// So neither is adopted, and the Start takes the trailing spare instead, which
/// is what Annika's "a new workspace is in order" asks for whenever the current
/// workspace is not free.
///
/// # Errors
/// [`StartError`], every variant of which is shown on the card rather than
/// falling through to a launch.
pub(crate) fn plan_start(
    name: &str,
    stack: &Stack,
    workspaces: &[Workspace],
    windows: &[Window],
    order: &[String],
) -> Result<StartPlan, StartError> {
    if named(workspaces, name).is_some() {
        return Err(StartError::NameTaken);
    }
    let focused = workspaces.iter().find(|w| w.is_focused);
    let connected: BTreeSet<&str> = workspaces
        .iter()
        .filter_map(|w| w.output.as_deref())
        .collect();
    let output = stack
        .monitor
        .as_deref()
        .filter(|m| connected.contains(m))
        .or_else(|| focused.and_then(|w| w.output.as_deref()))
        .or_else(|| connected.iter().next().copied())
        .ok_or(StartError::NoOutput)?
        .to_owned();

    let is_empty = |w: &Workspace| !windows.iter().any(|win| win.workspace_id == Some(w.id));
    // What either leg may take: on that output, empty, and unnamed. One
    // predicate, so the adopt leg cannot drift from the fallback again — see
    // "Only an unnamed workspace is ever taken" above.
    let is_free =
        |w: &Workspace| w.output.as_deref() == Some(&output) && w.name.is_none() && is_empty(w);

    // Step 2 — adopt, but ONLY when it really is free. Adopting a workspace
    // with windows on it would drop the stack on top of whatever the user was
    // doing, which is the #1071 §7 mutation for this line; adopting a named one
    // would rename another stack's (or the user's) workspace.
    let adoptable = focused.filter(|w| is_free(w));
    // Step 3 — with nothing to adopt, the trailing empty workspace on that
    // output. Highest `idx`, because that is where niri keeps the spare one.
    let (workspace, adopted) = if let Some(current) = adoptable {
        (current.id, true)
    } else {
        let target = workspaces
            .iter()
            .filter(|w| is_free(w))
            .max_by_key(|w| w.idx)
            .ok_or(StartError::NoFreeWorkspace)?;
        (target.id, false)
    };

    // One batch, in order (#1071 §3.4 step 1): name it, place it among the
    // other named stacks on that screen, then focus it — new windows open on
    // the focused workspace, so the focus has to land last, after anything
    // that moves the workspace around.
    let mut batch = vec![WorkspaceAction::SetName {
        workspace,
        name: name.to_owned(),
    }];
    if let Some(index) = order_index(name, &output, workspace, workspaces, order) {
        batch.push(WorkspaceAction::MoveWorkspaceToIndex { workspace, index });
    }
    batch.push(WorkspaceAction::Focus { workspace });

    Ok(StartPlan {
        workspace,
        output,
        adopted,
        batch,
    })
}

/// Where on its own monitor a starting workspace belongs, from the saved card
/// order (#1071 §3.6).
///
/// > "Among Active ones, `MoveWorkspaceToIndex` (per output) places a started
/// > workspace where its saved order implies among the currently-active named
/// > workspaces on that monitor."
///
/// So the ordering is stated against **peers** — the workspaces on this output
/// that a saved stack currently names — and everything else on the output
/// (niri's unnamed spares, a workspace the user named by hand, the workspaces
/// of every *other* monitor) only contributes its position, never its rank.
/// That is the load-bearing half: niri's index is per output, so a rank counted
/// across the whole session would place the workspace by a number that means
/// nothing on the monitor it is on.
///
/// The index returned is 1-based over the output's list **with this workspace
/// removed**, which is what `MoveWorkspaceToIndex` inserts into.
///
/// `None` when there are no peers to order against — a first stack has no
/// "where among the others", and sending a move then would only shuffle the
/// user's own workspaces for nothing.
///
/// # The peer is picked by rank, never by count
///
/// The first cut counted how many peers ranked ahead of us and then indexed the
/// *position*-sorted list by that count. The two agree only while niri's order
/// already matches the file's, and they stop agreeing the moment anything moves
/// a workspace — a drag, a Start that placed one while a peer was on another
/// screen. With `order = [dev, chat, music]` and niri holding `music` at
/// position 1 and `dev` at position 2, one peer ranks ahead of `chat`, so the
/// count said "after `peers[0]`" — which is `music`, the peer `chat` ranks
/// *ahead* of. So: take the **last peer we rank behind** (max by rank) and go
/// after it, else the **first peer we rank ahead of** (min by rank) and go
/// where it is.
///
/// What this promises when niri's order is already inconsistent with the file
/// is only that the new workspace lands adjacent to the right peer — it does
/// not re-sort the peers that were already out of order. Restoring a whole
/// screen's order is not something a single `MoveWorkspaceToIndex` can do, and
/// #1071 §3.6 does not ask for it.
#[must_use]
pub(crate) fn order_index(
    name: &str,
    output: &str,
    workspace: u64,
    workspaces: &[Workspace],
    order: &[String],
) -> Option<usize> {
    let rank = |n: &str| {
        order
            .iter()
            .position(|saved| saved.eq_ignore_ascii_case(n))
            .unwrap_or(usize::MAX)
    };
    let ours = rank(name);

    // The output's other workspaces, in niri's own order. This is the list the
    // index counts positions in.
    let mut others: Vec<&Workspace> = workspaces
        .iter()
        .filter(|w| w.output.as_deref() == Some(output))
        .filter(|w| w.id != workspace)
        .collect();
    others.sort_by_key(|w| w.idx);

    // The peers, as (1-based position in `others`, rank).
    let peers: Vec<(usize, usize)> = others
        .iter()
        .enumerate()
        .filter_map(|(i, w)| {
            let peer = w.name.as_deref()?;
            let peer_rank = rank(peer);
            (peer_rank != usize::MAX).then_some((i + 1, peer_rank))
        })
        .collect();
    if peers.is_empty() {
        return None;
    }

    // The last peer the saved order puts ahead of us: go straight after it,
    // wherever niri currently has it.
    if let Some((position, _)) = peers
        .iter()
        .filter(|(_, r)| *r < ours)
        .max_by_key(|(_, r)| *r)
    {
        return Some(position + 1);
    }
    // Nothing ranks ahead of us, so we go before the first peer we rank ahead
    // of — i.e. take its place. `min_by_key` rather than `peers.first()`: the
    // peer we belong in front of is the lowest-ranked one, which is not
    // necessarily the leftmost one on screen.
    peers
        .iter()
        .filter(|(_, r)| *r > ours)
        .min_by_key(|(_, r)| *r)
        .map(|(position, _)| *position)
}

/// The one batch that makes niri's column order the stack's order
/// (#1071 §3.4 step 3).
///
/// > "Once every app has a window, read each window's
/// > `layout.pos_in_scrolling_layout` and, in one batch, `FocusWindow { id }` +
/// > `MoveColumnToIndex { index }` (1-based) for each app in stack order, so
/// > the columns end up as listed. A window that never arrived leaves a gap
/// > that the next ones close up."
///
/// # Why the pair, and why one batch
///
/// niri offers no id-addressed column move — `Action::MoveColumnToIndex` takes
/// an index and nothing else and acts on the **focused** column (niri-ipc 26.4,
/// `lib.rs:402`). The `FocusWindow` immediately before it is therefore the
/// target, and "immediately before" only means anything because
/// `niri::send_actions` puts the whole batch on one socket in order. Splitting
/// this into per-app batches would reintroduce exactly the focus race #1071
/// §3.4 exists to close.
///
/// # Which window is which app's
///
/// Greedy, in stack order, over the workspace's windows sorted by their current
/// column: each app takes the leftmost window of its `app_id` that no earlier
/// app has taken. Two entries of the same app therefore get two different
/// windows rather than both naming the first one — and an app with no window at
/// all simply takes no index, so the next app gets the index it would have had
/// (the gap closes up).
///
/// **A floating window is not a candidate at all.** `pos_in_scrolling_layout`
/// is `None` for one (niri-ipc 26.4, `lib.rs:1373`), which is to say it is in
/// no column — so `MoveColumnToIndex` after focusing it would either no-op or
/// move whichever column was last active, and it would consume an index either
/// way, shifting every *tiled* app of the stack one place right. That turns
/// "a missing app leaves a gap the next ones close up" into a silent lie for an
/// app that is present and merely floating.
///
/// Placing in stack order is an insertion sort against niri: after app *n* has
/// been moved to index *n*, indices 1..=*n* hold the first *n* apps, so the
/// next move cannot disturb them.
///
/// # Known limit: two apps of the stack in one niri column
///
/// niri decides column membership, not the shell. Two of the stack's windows
/// stacked in one column (rows 1 and 2 of the same `pos_in_scrolling_layout`)
/// get one `MoveColumnToIndex` each **against the same column**, so the second
/// immediately moves what the first just placed. A freshly Started workspace
/// opens each window in its own column, so this needs an adopted workspace or a
/// niri config that consumes — and the honest fix is not a filter here (which
/// window should lose?) but the phase-4 Edit form, where a stack can say what
/// it wants. Documented rather than half-guarded.
#[must_use]
pub(crate) fn column_order_batch(
    stack: &Stack,
    workspace: u64,
    windows: &[Window],
) -> Vec<WorkspaceAction> {
    let mut here: Vec<&Window> = windows
        .iter()
        .filter(|w| w.workspace_id == Some(workspace))
        .collect();
    // Same key as `panels::workspaces::ordered_app_ids`: 1-based (column, tile),
    // floating windows (`None`) last, then by id so the order is total.
    here.sort_by_key(|w| {
        (
            w.layout
                .pos_in_scrolling_layout
                .unwrap_or((usize::MAX, usize::MAX)),
            w.id,
        )
    });

    let mut taken: BTreeSet<u64> = BTreeSet::new();
    let mut batch = Vec::new();
    let mut index = 1;
    for app in &stack.apps {
        let Some(window) = here.iter().find(|w| {
            !taken.contains(&w.id)
                && w.app_id.as_deref() == Some(app.id.as_str())
                // In no column, so there is no column to move. See the doc.
                && w.layout.pos_in_scrolling_layout.is_some()
        }) else {
            continue;
        };
        taken.insert(window.id);
        batch.push(WorkspaceAction::FocusWindow { window: window.id });
        batch.push(WorkspaceAction::MoveColumnToIndex { index });
        index += 1;
    }
    batch
}

/// The stack's apps with no window on `workspace`, in stack order.
///
/// What the grace window's one warning names (#1071 §3.4 step 4) and what
/// decides whether the layout waited for everything or ran out of patience.
///
/// Count-aware, not membership (#1133): two `Alacritty` entries with only one
/// `Alacritty` window on the workspace report the **second** entry missing,
/// not neither — a plain "is this id present at all" set would read the pair
/// as fully arrived the moment the first window opened.
#[must_use]
pub(crate) fn missing_apps(stack: &Stack, workspace: u64, windows: &[Window]) -> Vec<String> {
    let mut here: BTreeMap<&str, usize> = BTreeMap::new();
    for id in windows
        .iter()
        .filter(|w| w.workspace_id == Some(workspace))
        .filter_map(|w| w.app_id.as_deref())
    {
        *here.entry(id).or_insert(0) += 1;
    }

    let mut claimed: BTreeMap<&str, usize> = BTreeMap::new();
    stack
        .apps
        .iter()
        .filter(|a| {
            let ordinal = claimed.entry(a.id.as_str()).or_insert(0);
            *ordinal += 1;
            *ordinal > here.get(a.id.as_str()).copied().unwrap_or(0)
        })
        .map(|a| a.id.clone())
        .collect()
}

/// How one app of a stack is started (#1071 §3.2, phase 4).
///
/// Three answers, and each is a different *mechanism* rather than a different
/// argv — which is the whole reason this is an enum and not a `Vec<String>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AppStart {
    /// `systemd-run --user` into the stack's own slice. The ordinary case, and
    /// the only one Stop can take down with a single slice stop.
    Unit(Box<Launch>),
    /// The entry says `DBusActivatable=true` **and** its id is a usable D-Bus
    /// name, so it is started by asking that name to activate rather than by
    /// running an `Exec` line (§3.2).
    ///
    /// Carries the desktop id, which is what `gio` needs to find the entry
    /// again. **Not** in the stack's slice — the bus (or systemd, on its behalf)
    /// owns the process, so Stop reaches it through §3.3's per-window walk
    /// instead. See [`Ops::activate`], which also spells out what its `Ok`
    /// actually means.
    Activate { id: String },
    /// Nothing to run. §3.2: *one warning naming it, Start continues with the
    /// rest.*
    Unresolved { id: String, why: Unresolvable },
}

/// Why an app of a stack could not be turned into something to run.
///
/// Carried on [`AppStart::Unresolved`] so the one warning §3.2 asks for can say
/// which of these it was — "nothing to start" and "the program in `TryExec` is
/// not installed" send the user to different fixes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Unresolvable {
    /// The id names no installed desktop entry, and the stack gives no `exec`
    /// override.
    NoEntry,
    /// There is an entry (or an override) but it yields an empty argv — an
    /// `Exec` that was nothing but field codes, or an override of whitespace.
    NoCommand,
    /// The entry's `TryExec` names a program that is not on `PATH`, which is
    /// the entry's own way of saying it is not installed (review LOW 12).
    NotInstalled,
}

impl Unresolvable {
    /// What to tell the user, in the one warning line.
    fn reason(self) -> &'static str {
        match self {
            Self::NoEntry => "no desktop entry and no launch command — set one in Edit",
            Self::NoCommand => {
                "its desktop entry's Exec is empty once the field codes are \
                 stripped — set a launch command in Edit"
            }
            Self::NotInstalled => {
                "its desktop entry's TryExec names a program that is not \
                 installed — install it, or set a launch command in Edit"
            }
        }
    }
}

/// The `Launch` for one app of `name`'s stack, given `argv`.
///
/// Every app goes in the stack's own slice, so Stop is one `StopUnit` on the
/// slice rather than a walk (#1071 §3.3). No `Restart=`: an app the user closed
/// has finished, it is not a supervised service.
#[must_use]
pub(crate) fn app_launch(name: &str, index: usize, app: &StackApp, argv: Vec<String>) -> Launch {
    Launch {
        unit: systemd::workspace_unit_name(name, index),
        description: format!("trollshell workspace {name}: {}", app.id),
        slice: Some(systemd::workspace_slice_name(name)),
        properties: Vec::new(),
        // The display/IPC variables a launched program needs, forwarded from
        // this shell the way a detached `RunCommand` already forwards them
        // (#953 L5): the user manager's `import-environment` does not carry
        // `NIRI_SOCKET` or `DISPLAY`.
        env: forwarded_env(),
        // A stack app is the user's own program; #392's keyring injection is a
        // property of a *plugin* unit.
        secret_env: Vec::new(),
        argv,
    }
}

/// How to start one app of `name`'s stack, given its desktop entry (#1071 §3.2).
///
/// Pure — the entry is handed in, resolved by [`Ops::desktop_entry`] — so the
/// whole of §3.2 is falsifiable without a `$XDG_DATA_DIRS` full of `.desktop`
/// files. The precedence, in order:
///
/// 1. **An `exec` override wins over everything**, including
///    `DBusActivatable=true`. It is the one field in which the user has said, in
///    their own words, how this app is to be started; an override that silently
///    lost to the entry's own activation would be a field that does nothing on
///    exactly the entries whose default behaviour someone wanted to change.
///    It is taken **verbatim** — field codes are *not* stripped from it, because
///    a `%` a user typed is theirs and this is not an `Exec` line.
/// 2. **`TryExec` names a missing program** → [`Unresolvable::NotInstalled`].
///    The entry's own way of saying it is not installed, and GIO refuses to
///    build a `GDesktopAppInfo` for it at all (review LOW 12).
/// 3. `DBusActivatable=true` **and** the id is a usable D-Bus name →
///    [`AppStart::Activate`]. Both halves are required; see below.
/// 4. Otherwise the entry's `Exec`, split and with §3.2's field codes stripped.
///    An `Exec` that strips down to nothing at all is
///    [`AppStart::Unresolved`] — there is no command left to run, and reporting
///    that is better than launching an empty argv.
/// 5. No entry and no override → [`AppStart::Unresolved`].
///
/// # Why `DBusActivatable` alone is not enough (review MEDIUM 7)
///
/// GIO takes its D-Bus path only when the derived app id is a **valid bus
/// name**; otherwise it silently falls through to `launch_uris_with_spawn`,
/// which forks the child into *this shell's own cgroup* — measured, and recorded
/// on [`may_stop`]. So an entry declaring `DBusActivatable=true` under a
/// one-element id like `Alacritty` would not be activated at all: it would be
/// forked under `trollshell.service`, in no slice, dying with the next shell
/// restart and sharing the shell's resource accounting.
///
/// Checking the id here means that entry takes the ordinary launcher into the
/// stack's own slice instead — which is what the user expects and, unlike the
/// fork, is something Stop can take down.
///
/// Note what is **not** here: phase 2's fallback of running the desktop id
/// itself as a command. `id = "org.mozilla.firefox"` is not a program, so that
/// fallback launched nothing while looking like it had launched something
/// (#1106's body, "Known limits"). An id that *is* also a command still works —
/// its entry's `Exec` names it.
#[must_use]
pub(crate) fn app_start(
    name: &str,
    index: usize,
    app: &StackApp,
    entry: Option<&Launchable>,
) -> AppStart {
    let unit = |argv: Vec<String>, why: Unresolvable| {
        if argv.is_empty() {
            AppStart::Unresolved {
                id: app.id.clone(),
                why,
            }
        } else {
            AppStart::Unit(Box::new(app_launch(name, index, app, argv)))
        }
    };

    if let Some(exec) = app.exec.as_deref() {
        return unit(desktop_entry::exec_words(exec), Unresolvable::NoCommand);
    }
    let Some(entry) = entry else {
        return AppStart::Unresolved {
            id: app.id.clone(),
            why: Unresolvable::NoEntry,
        };
    };
    if entry.try_exec_missing {
        return AppStart::Unresolved {
            id: app.id.clone(),
            why: Unresolvable::NotInstalled,
        };
    }
    if entry.dbus_activatable && desktop_entry::is_valid_bus_name(&app.id) {
        return AppStart::Activate { id: app.id.clone() };
    }
    unit(
        desktop_entry::strip_field_codes(&desktop_entry::exec_words(&entry.exec)),
        Unresolvable::NoCommand,
    )
}

/// Start one app of `name`'s stack directly (#1312) — the workspace editor's
/// row icon, rather than the whole [`start`] transaction.
///
/// Resolves the entry exactly the way [`start`]'s own per-app loop does (an
/// `exec` override wins, otherwise [`Ops::desktop_entry`]) and dispatches
/// through [`app_start`], so the [`Launch`] this produces carries the
/// **identical** unit name and slice a full Start would have used for this
/// app: [`app_launch`]'s naming is keyed on `name` and `index` alone, not on
/// which caller reached it, so Stop's slice-wide reap and the card's
/// `slice_up`/window `Active` derivation see this exactly as if the whole
/// stack had been Started.
///
/// # Where the window lands (review HIGH)
///
/// Sending nothing to niri is not "less bookkeeping" — a launched program
/// opens its window on whatever workspace is **focused**, and the Edit
/// drawer's own opening does not change that, so the window would land
/// wherever the user happened to be standing rather than in the stack. Read
/// literally, `state_of`'s window check would then never see it, the row
/// would never light, and a second click would collide with the first
/// launch's still-pinned `--unit=`.
///
/// So this reads the stack's own workspace first — [`named`], the same
/// case-insensitive match [`state_of`]/[`plan_start`] use — and **refuses**
/// with no launch at all when the stack has none: there is nowhere to put the
/// window, and the caller's own row is decoration in that state anyway
/// (`panels::workspace_edit`'s `RowVisual::Decoration`). Once launched, this
/// runs the *same* [`reconcile`] a full Start runs, over a synthetic one-app
/// stack — [`stray_moves`] already does exactly "a new window of this app,
/// wherever it landed, comes home" and costs no focus steal, which is the
/// mechanism `Focus`ing the workspace would otherwise be needed for.
///
/// # Errors
/// [`Ops::workspaces`]'s own error, `"{name} has no workspace to start
/// into"` when the stack is not on one, whatever [`Ops::launch`]/
/// [`Ops::activate`] said, or [`Unresolvable::reason`] when there was nothing
/// to run at all.
pub(crate) async fn run_app_start(
    ops: &impl Ops,
    name: &str,
    index: usize,
    app: &StackApp,
) -> Result<(), String> {
    let workspaces = ops.workspaces().await?;
    let Some(workspace) = named(&workspaces, name).map(|w| w.id) else {
        return Err(format!(
            "{name} has no workspace to start into — start the whole stack first"
        ));
    };

    let entry = match app.exec {
        Some(_) => None,
        None => ops.desktop_entry(&app.id).await,
    };

    // The pre-launch snapshot, the same leg `start` takes before its own
    // per-app loop (#1071 §3.4 step 2): what tells this launch's window from
    // one the user already had open of the same app, elsewhere.
    let before: BTreeSet<u64> = ops.windows().await?.iter().map(|w| w.id).collect();

    let units = match app_start(name, index, app, entry.as_ref()) {
        AppStart::Unit(unit) => {
            let unit_name = unit.unit.clone();
            ops.launch(&unit).await?;
            BTreeSet::from([unit_name])
        }
        // No unit: the bus started it, so it is in nobody's slice — same
        // reasoning as `start`'s own `AppStart::Activate` arm.
        AppStart::Activate { id } => {
            ops.activate(&id).await?;
            BTreeSet::new()
        }
        AppStart::Unresolved { id, why } => return Err(format!("{id}: {}", why.reason())),
    };

    let launched = Launched { before, units };
    // A one-app "stack": `reconcile`/`stray_moves` only need `stack.apps` for
    // their `wanted` set, and this is the whole set for a direct start.
    let one = Stack {
        apps: vec![app.clone()],
        ..Stack::default()
    };
    reconcile(ops, &one, workspace, &launched).await;
    Ok(())
}

/// Display/IPC variables to forward, and their values, for the ones this shell
/// actually has.
///
/// `pub(crate)` since #1305 review MED-4: `crate::companion`'s `Route::Binary`
/// launch reuses this list rather than carrying a second, independently
/// drifting one — the same four names `plugins::effects::FORWARDED_ENV` and
/// `trollshell-control-center`'s own `agents_tab.rs` copy already agree on
/// (that file's doc: "the same four names, not a second list to keep in sync
/// by hand"). `NIRI_SOCKET` matters one hop further than the control center
/// itself: its Agents tab forwards it again into a `trollshell-agent-window`
/// launch, which has nothing to forward if this shell never gave it one.
pub(crate) fn forwarded_env() -> Vec<(String, String)> {
    [
        "WAYLAND_DISPLAY",
        "NIRI_SOCKET",
        "DISPLAY",
        "XDG_RUNTIME_DIR",
    ]
    .into_iter()
    .filter_map(|name| {
        let value = std::env::var(name).ok()?;
        (!value.is_empty()).then(|| (name.to_owned(), value))
    })
    .collect()
}

/// What a Start knows about its own launch, so the grace window can tell its
/// windows from the user's (#1071 §3.4 step 2).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Launched {
    /// Every window id that already existed when the Start began.
    ///
    /// The load-bearing half. `app_id` alone identifies an *application*, not a
    /// launch: a stack listing `org.mozilla.firefox` would otherwise reach out
    /// and take the Firefox window the user already had open on another
    /// workspace — and `MoveWindowToWorkspace` carries focus with it, so the
    /// user gets dragged along too.
    pub before: BTreeSet<u64>,
    /// The units this Start asked systemd to start.
    pub units: BTreeSet<String>,
}

/// Which off-workspace windows are worth asking systemd about.
///
/// The cheap filters, so a grace-window tick resolves a unit for a handful of
/// windows rather than for every window in the session.
fn stray_candidates<'w>(
    workspace: u64,
    windows: &'w [Window],
    launched: &Launched,
) -> Vec<&'w Window> {
    windows
        .iter()
        .filter(|w| w.workspace_id != Some(workspace))
        .filter(|w| !launched.before.contains(&w.id))
        .collect()
}

/// The windows **this Start opened** that landed elsewhere, as the batch that
/// brings them home (#1071 §3.4 step 2).
///
/// Three rules, in order, and the first two are what keep a Start from moving
/// windows that are not its own:
///
/// 1. A window that **already existed** when the Start began is never moved. It
///    is the user's, whatever it happens to be running.
/// 2. A window whose pid belongs to **one of this Start's units** is moved. This
///    is §3.4's pid leg, and it is exact rather than heuristic: the unit name
///    came from [`app_launch`], so there is nothing to guess.
/// 3. Otherwise a *new* window whose `app_id` is in the stack is moved — the
///    fallback for a window that has appeared but whose pid systemd cannot place
///    yet (a unit still activating, a pid niri has not reported). Scoped to
///    windows that appeared **after** the Start began, so its worst case is a
///    window the user opened of the same app inside the same ten seconds rather
///    than every such window they have ever had open.
///
/// A window already on the target workspace produces no action, so a settled
/// Start sends an empty batch and `send_actions` opens no socket.
#[must_use]
pub(crate) fn stray_moves(
    stack: &Stack,
    workspace: u64,
    windows: &[Window],
    launched: &Launched,
    unit_of: &BTreeMap<u64, Option<String>>,
) -> Vec<WorkspaceAction> {
    let wanted: BTreeSet<&str> = stack.apps.iter().map(|a| a.id.as_str()).collect();
    stray_candidates(workspace, windows, launched)
        .into_iter()
        .filter(|w| {
            // Rule 2.
            let ours = unit_of
                .get(&w.id)
                .and_then(Option::as_ref)
                .is_some_and(|unit| launched.units.contains(unit));
            // Rule 3.
            ours || w.app_id.as_deref().is_some_and(|id| wanted.contains(id))
        })
        .map(|w| WorkspaceAction::MoveWindow {
            window: w.id,
            workspace,
        })
        .collect()
}

/// One step of a Stop (#1071 §3.3).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StopStep {
    /// The window's pid belongs to a unit this Stop is **allowed** to stop —
    /// see [`may_stop`].
    StopUnit(String),
    /// No unit at all (a program started from a nested shell inside a
    /// terminal). niri closes it.
    ///
    /// **By id.** `CloseWindow { id: None }` closes the *focused* window, which
    /// during a Stop is very likely not this one — #1071 §7's named mutation.
    Close(u64),
    /// The window's pid resolves to a unit this Stop **must not** stop. The
    /// window is closed through niri instead, and the refused unit is named so
    /// the journal says why.
    CloseInstead { window: u64, refused: String },
}

/// Whether a Stop of the stack `name` may stop the unit `unit`.
///
/// **This is a guard, not a filter.** The epic assumed the unit behind a window
/// on a workspace is always an `app-niri-*.scope`. It is not, and two of the
/// ways it is not are catastrophic:
///
/// * The shell opens links with `gio::AppInfo::launch_default_for_uri`, and glib
///   2.88 creates **no** transient scope for that — the browser it starts is
///   forked into `trollshell.service`'s own cgroup. Without this guard, ⏹ on a
///   workspace holding that window is `StopUnit("trollshell.service")`: the
///   shell stops itself.
/// * niri's own `StartTransientUnit` has a fallback path, and anything that
///   missed its scope resolves to `niri.service` — ⏹ then takes the compositor
///   down, and the session with it.
///
/// So the rule is an **allowlist**, not a denylist: only two shapes pass.
///
/// * `app-*.scope` — the freedesktop convention for a user application started
///   by a launcher, which is what `app-niri-*.scope` is an instance of. These
///   really are "a program on this workspace".
/// * `trollshell-ws-<escaped>-<n>.service` — **this stack's own** units, and no
///   other stack's. The slice stop above should already have taken them; this
///   is the residue of one that outlived its slice job.
///
/// Everything else — the shell's unit, the compositor's, a plugin's, another
/// stack's, a detached `RunCommand`, anything in the user's session slice — is
/// refused, and the window is closed through niri instead. Pure, so the
/// allowlist is unit-testable without a bus.
#[must_use]
pub(crate) fn may_stop(name: &str, unit: &str) -> bool {
    // `strip_suffix` rather than `ends_with`, which clippy reads as a
    // case-insensitive file-extension comparison — systemd unit suffixes are
    // case-sensitive and `.scope` is not a file extension.
    if unit.starts_with("app-") && unit.strip_suffix(".scope").is_some() {
        return true;
    }
    // `parse_workspace_unit` reverses the `\x2d` escape, so this compares the
    // *names* rather than the spellings — and it answers `None` for anything
    // that is not a stack unit at all, including `trollshell-plugin-*` and
    // `trollshell-launch-*`.
    systemd::parse_workspace_unit(unit).is_some_and(|owner| owner == name)
}

/// What remains to be stopped after the slice is down, given each window's unit
/// (`None` = systemd knows no unit for its pid).
///
/// The slice stop comes first and is not in this list: it is one call that takes
/// every app this shell launched. It is a *job enqueue* rather than a
/// synchronous stop, though, so [`stop`] waits for the slice to actually go down
/// before walking — see [`wait_for_slice_down`].
#[must_use]
pub(crate) fn stop_plan(
    name: &str,
    windows: &[&Window],
    units: &BTreeMap<u64, Option<String>>,
) -> Vec<StopStep> {
    windows
        .iter()
        .map(|w| match units.get(&w.id).and_then(Option::as_ref) {
            Some(unit) if may_stop(name, unit) => StopStep::StopUnit(unit.clone()),
            Some(unit) => StopStep::CloseInstead {
                window: w.id,
                refused: unit.clone(),
            },
            None => StopStep::Close(w.id),
        })
        .collect()
}

// ── The world ────────────────────────────────────────────────────────────────

/// Everything a transaction needs from outside this process.
///
/// One trait rather than free calls so #1071 §7's Start and Stop rows can be
/// falsified against a scripted world: the order of the calls, and what was
/// checked before what, is the substance of both transactions and neither is
/// observable from a pure planner alone.
pub(crate) trait Ops {
    /// One batch, one socket, in order (`niri::send_actions`).
    fn send_actions(
        &self,
        actions: Vec<WorkspaceAction>,
    ) -> impl Future<Output = Result<(), String>>;
    fn workspaces(&self) -> impl Future<Output = Result<Vec<Workspace>, String>>;
    fn windows(&self) -> impl Future<Output = Result<Vec<Window>, String>>;
    /// Run one `systemd-run --user` invocation to completion.
    fn launch(&self, launch: &Launch) -> impl Future<Output = Result<(), String>>;
    /// Persist a stack to `workspaces.toml`.
    ///
    /// On the seam rather than called through directly, and that is not a
    /// stylistic choice: [`crate::config::workspaces::save_stack`] resolves its
    /// own path through `xdg::config_layers`, so a transaction test that reached
    /// it would write the **developer's real** `~/.config/trollshell/`. It did,
    /// once, before this moved (#1101 re-review). Behind `Ops` the write is part
    /// of the world like every other side effect here, and a test cannot perform
    /// it by construction rather than by remembering not to.
    fn save_stack(&self, name: &str, stack: &Stack) -> impl Future<Output = Result<(), String>>;
    /// Rewrite one stack's `monitor` in `workspaces.toml`, in place.
    ///
    /// On the seam for the same reason [`Ops::save_stack`] is: the real one
    /// resolves its own path through `xdg::overlay_path`, so a transaction test
    /// that reached it would write the **developer's real** `~/.config`.
    fn set_monitor(&self, name: &str, monitor: &str) -> impl Future<Output = Result<(), String>>;
    /// The installed desktop entry for a stack app's id (#1071 §3.2).
    ///
    /// On the seam for the same reason the two writers are: the real one reads
    /// `$XDG_DATA_DIRS`, so a transaction test that reached it would resolve
    /// against **whatever is installed on the machine running the suite** — and
    /// a table of field codes checked against a Firefox that may or may not be
    /// there is not a test. Behind `Ops` a scripted world states the entries and
    /// §3.2 becomes falsifiable.
    fn desktop_entry(&self, id: &str) -> impl Future<Output = Option<Launchable>>;
    /// Start a `DBusActivatable=true` entry through its own desktop entry
    /// (#1071 §3.2).
    ///
    /// Separate from [`Ops::launch`] because it is a different mechanism, not a
    /// different argv: nothing is forked here, the bus is asked to activate the
    /// application's well-known name and whoever owns that name starts it. The
    /// process therefore does **not** land in this stack's slice, and Stop
    /// reaches it through §3.3's per-window walk like any other window the shell
    /// did not launch.
    fn activate(&self, id: &str) -> impl Future<Output = Result<(), String>>;
    fn unit_for_pid(&self, pid: u32) -> impl Future<Output = Option<String>>;
    fn stop_unit(&self, unit: &str) -> impl Future<Output = Result<(), String>>;
    fn stop_slice(&self, name: &str) -> impl Future<Output = Result<(), String>>;
    fn slice_is_up(&self, name: &str) -> impl Future<Output = bool>;
    /// Wait. Injected so the grace window costs a test nothing.
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()>;
    /// Spawn the layout CLI for `layout` on the focused workspace.
    fn apply_layout(&self, layout: Layout) -> impl Future<Output = Result<(), String>>;
}

/// The real world.
pub(crate) struct Live;

#[allow(
    clippy::unused_async_trait_impl,
    reason = "`Ops` is an async trait: an impl that does no awaiting still has to be `async fn` to match it"
)]
impl Ops for Live {
    async fn send_actions(&self, actions: Vec<WorkspaceAction>) -> Result<(), String> {
        niri::send_actions(actions).await
    }

    async fn workspaces(&self) -> Result<Vec<Workspace>, String> {
        niri::query_workspaces().await
    }

    async fn windows(&self) -> Result<Vec<Window>, String> {
        niri::query_windows().await
    }

    async fn launch(&self, launch: &Launch) -> Result<(), String> {
        let output = launch::command(launch::SYSTEMD_RUN, launch)
            .output()
            .await
            .map_err(|e| format!("spawning systemd-run --user: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "systemd-run --user failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    async fn save_stack(&self, name: &str, stack: &Stack) -> Result<(), String> {
        crate::config::workspaces::save_stack(name, stack).map_err(|e| e.to_string())
    }

    async fn set_monitor(&self, name: &str, monitor: &str) -> Result<(), String> {
        crate::config::workspaces::set_stack_monitor(name, monitor).map_err(|e| e.to_string())
    }

    /// Plain file IO — `glib::KeyFile` over `$XDG_DATA_DIRS`, no `GObject` and no
    /// main-loop affinity — so it runs on the runtime thread the transaction is
    /// already on. See `components::desktop_entry`'s module doc.
    async fn desktop_entry(&self, id: &str) -> Option<Launchable> {
        desktop_entry::launchable(id)
    }

    /// The one call in this file that has to run on the **GTK main thread**.
    ///
    /// `gio::AppInfo` is a `GObject` interface, not `Send`, and its `launch` is
    /// what carries GIO's own D-Bus-activation logic — the desktop id → bus
    /// name → `org.freedesktop.Application.Activate` walk, plus its fallback to
    /// the entry's `Exec` when activation fails. Hand-rolling that over
    /// `hytte-bus` would be a second implementation of someone else's spec for
    /// the sake of staying on this thread.
    ///
    /// So it hops: `MainContext::invoke` is `g_main_context_invoke_full`, which
    /// is documented thread-safe and is the supported way in. The await cannot
    /// deadlock — every caller of this reaches it from a task that was
    /// fire-and-forget `spawn`ed off the main thread, so the main loop is never
    /// itself waiting on the transaction. A dropped sender (no main loop at all,
    /// which is the case in a unit-test binary) resolves to an error rather than
    /// hanging, which is also why nothing in the suite reaches `Live`.
    async fn activate(&self, id: &str) -> Result<(), String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = id.to_owned();
        hytte::gtk::glib::MainContext::default().invoke(move || {
            // The receiver is gone only if the transaction was dropped, which is
            // not this closure's problem — the launch has already happened.
            drop(tx.send(desktop_entry::activate(&id)));
        });
        rx.await
            .map_err(|_| "the GTK main loop never ran the activation".to_owned())?
    }

    async fn unit_for_pid(&self, pid: u32) -> Option<String> {
        systemd::unit_for_pid(pid).await.ok().flatten()
    }

    async fn stop_unit(&self, unit: &str) -> Result<(), String> {
        systemd::stop_unit(unit).await.map_err(|e| e.to_string())
    }

    async fn stop_slice(&self, name: &str) -> Result<(), String> {
        systemd::stop_workspace_slice(name)
            .await
            .map_err(|e| e.to_string())
    }

    async fn slice_is_up(&self, name: &str) -> bool {
        systemd::workspace_slice_is_up(name).await.unwrap_or(false)
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }

    /// Spawn the layout CLI. [`Layout::None`] never reaches here — [`start`]
    /// filters it, so that "`none` skips" is a property of the transaction the
    /// scripted world can see rather than one buried in the live arm where no
    /// test can reach it.
    async fn apply_layout(&self, layout: Layout) -> Result<(), String> {
        let status = tokio::process::Command::new(LAYOUT_BIN)
            .arg("apply")
            .arg(layout.name())
            .status()
            .await
            .map_err(|e| format!("{LAYOUT_BIN} could not be run: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{LAYOUT_BIN} apply {} ({status})", layout.name()))
        }
    }
}

// ── The transactions ─────────────────────────────────────────────────────────

/// Release the lingering names of stacks that have gone Inactive
/// (#1071 §3.4 housekeeping).
///
/// Run before a Start, so the name a Start is about to claim is actually free.
///
/// `name` is the stack this housekeeping is being run *for*, and it is taken
/// out of the in-flight set before the sweep. That is not a nicety:
/// [`spawn_start`] and [`spawn_autostart`] both mark the stack **before** the
/// transaction is scheduled, and [`run_start`] only unmarks it after `start`
/// returns — so without this the guard covers the one name the housekeeping
/// exists to free, `plan_start` answers `NameTaken`, and a stack whose windows
/// the user closed by hand can never be Started again (#1106 re-review R1).
///
/// Everything else in [`STARTING`] stays guarded: see [`names_to_release`].
///
/// # Errors
/// Whatever niri said.
pub(crate) async fn release_lingering_names(
    ops: &impl Ops,
    name: &str,
    stacks: &BTreeMap<String, Stack>,
) -> Result<(), String> {
    let workspaces = ops.workspaces().await?;
    let windows = ops.windows().await?;
    let mut in_flight = STARTING.get_cloned();
    // The stack being started is in flight *by construction* — its own caller
    // put it there. `starting - {self}` is the set this sweep may skip.
    in_flight.remove(name);
    let mut up = BTreeSet::new();
    for name in stacks.keys() {
        if ops.slice_is_up(name).await {
            up.insert(name.clone());
        }
    }
    let actions = names_to_release(
        stacks,
        &workspaces,
        &windows,
        &|name| up.contains(name),
        &in_flight,
    );
    ops.send_actions(actions).await
}

/// Start one stack, as #1071 §3.4's transaction.
///
/// In order, and every step is a precondition for the next. Steps 1–4 run
/// under [`PLAN_AND_NAME`], so no other Start reads a snapshot between this
/// one's plan and its name landing.
///
/// 1. **Housekeeping.** Release any lingering empty workspace's name, so
///    `SetWorkspaceName` below cannot silently no-op.
/// 2. **Plan** against a fresh snapshot: a new workspace, or the current one if
///    it is empty.
/// 3. **One batch**: name it, focus it.
/// 4. **Verify** by reading the workspace list back. `SetWorkspaceName` reports
///    success either way, so this is the only thing that can tell a landed name
///    from a swallowed one — and it happens *before* any app is launched, so a
///    failed naming never drops apps on someone else's workspace.
/// 5. **Launch** every app into the stack's slice.
/// 6. **Reconcile** for [`GRACE`]: a window whose `app_id` belongs to the stack
///    but landed elsewhere is moved home.
/// 7. **Column order** (§3.4 step 3), one batch: the stack's order *is* niri's
///    column order.
/// 8. **Layout** (§3.4 step 4), once, after all of it — and only once every app
///    has a window or the grace window has ended, which is what step 6 waits
///    for. Only when at least one app actually arrived, and only with the
///    stack's workspace re-focused in step 7's own batch: the CLI acts on
///    whatever is focused, and by this point nothing has asserted focus for ten
///    seconds and a launch.
///
/// # Errors
/// The first step that failed, as a line for the card. Steps 7 and 8 are
/// **not** among them: by then the apps are up and the workspace is the user's,
/// so a refused column move or a missing layout binary is a warning about the
/// dressing, not a reason to report the Start as failed.
pub(crate) async fn start(
    ops: &impl Ops,
    name: &str,
    stack: &Stack,
    saved: &Workspaces,
) -> Result<StartPlan, String> {
    let (plan, windows) = {
        let _naming = PLAN_AND_NAME.lock().await;
        plan_and_name(ops, name, stack, saved).await?
    };

    // The pre-launch snapshot is what tells this Start's windows from the
    // user's in step 6 (#1071 §3.4 step 2). Taken from the *same* `windows`
    // read the plan was made from, so nothing that opened between the two can
    // be mistaken for pre-existing.
    let mut launched = Launched {
        before: windows.iter().map(|w| w.id).collect(),
        units: BTreeSet::new(),
    };
    for (index, app) in stack.apps.iter().enumerate() {
        // #1071 §3.2, phase 4. The entry is resolved *per app* rather than once
        // up front so a stack whose every app carries an `exec` override costs
        // no `$XDG_DATA_DIRS` walk at all — `app_start` takes `None` happily,
        // and an override wins over the entry anyway.
        let entry = match app.exec {
            Some(_) => None,
            None => ops.desktop_entry(&app.id).await,
        };
        match app_start(name, index, app, entry.as_ref()) {
            AppStart::Unit(unit) => {
                let unit_name = unit.unit.clone();
                if let Err(e) = ops.launch(&unit).await {
                    tracing::warn!(workspace = name, app = app.id, error = %e, "stack app failed to launch");
                    continue;
                }
                launched.units.insert(unit_name);
            }
            AppStart::Activate { id } => {
                // No unit is recorded: the bus started it, so it is in nobody's
                // slice and `Launched::units` — which exists to tell this
                // Start's windows from the user's — would be claiming one that
                // does not exist. The `before` snapshot still identifies its
                // window as new, which is the leg that matters (§3.4 step 2).
                if let Err(e) = ops.activate(&id).await {
                    tracing::warn!(workspace = name, app = app.id, error = %e, "stack app failed to activate");
                }
            }
            AppStart::Unresolved { id, why } => {
                // §3.2's *"one warning naming it, Start continues with the
                // rest"* — one line, naming the app **and** which of the three
                // reasons it was, since they send the user to different fixes.
                tracing::warn!(
                    workspace = name,
                    app = id,
                    "nothing to start for this app: {}",
                    why.reason()
                );
            }
        }
    }

    reconcile(ops, stack, plan.workspace, &launched).await;

    // Steps 7 and 8 both want a settled picture, and `reconcile` may have left
    // on any of its ticks — so read once here rather than trusting whichever
    // snapshot it happened to stop on.
    let settled = ops.windows().await.unwrap_or_default();
    let missing = missing_apps(stack, plan.workspace, &settled);
    if !missing.is_empty() {
        // #1071 §3.4 step 4's "or the grace window ends, with one warning
        // naming the missing apps". One line, naming them, rather than one per
        // app or none at all.
        tracing::warn!(
            workspace = name,
            missing = missing.join(", "),
            "the grace window ended before every app of the stack had a window"
        );
    }

    // Step 7. Not fatal: the apps are already up, and a stack whose columns
    // are in the wrong order is a cosmetic problem, not a failed Start.
    let mut batch = column_order_batch(stack, plan.workspace, &settled);

    // Step 8. Two preconditions, and neither is cosmetic.
    //
    // * **At least one app arrived, tiled.** `hytte-plugin-niri-layouts apply`
    //   re-proportions the *columns* of a workspace; with none of this stack's
    //   columns present there is nothing of ours to arrange, and running it
    //   anyway is how a Start that launched nothing reaches out and rearranges
    //   a workspace the user owns.
    //
    //   Read the empty batch precisely: since a floating window takes no pair
    //   (`column_order_batch`), an empty batch means "no **tiled** app
    //   arrived", which is not the same as "no app arrived". A stack whose
    //   windows all opened floating has its apps up and gets no layout —
    //   correct, since there is no column to proportion, but it is a different
    //   sentence from the missing-apps warning above and should not be read as
    //   the same one.
    // * **The focus is re-asserted first.** The CLI acts on whatever workspace
    //   is focused when it runs, and the last thing that asserted focus was the
    //   plan batch — `GRACE` (10 s) plus every launch ago. Ten seconds of a
    //   Start visibly doing nothing is exactly when a user switches away. So a
    //   `Focus` rides the **same batch**, last, immediately before the spawn;
    //   and the spawn is conditional on that batch landing, because a focus
    //   that did not land is not a focus.
    //
    // `none` is filtered here rather than inside the live arm, so "a stack with
    // no layout spawns nothing" is a property the scripted world can see
    // (#1071 §7).
    let lays_out = !batch.is_empty() && stack.layout != Layout::None;
    if lays_out {
        batch.push(WorkspaceAction::Focus {
            workspace: plan.workspace,
        });
    }
    match ops.send_actions(batch).await {
        Ok(()) => {
            if lays_out && let Err(e) = ops.apply_layout(stack.layout).await {
                tracing::warn!(workspace = name, error = %e, "layout not applied");
            }
        }
        Err(e) => tracing::warn!(
            workspace = name,
            error = %e,
            "column order not applied; the layout is skipped with it, since its \
             workspace was never focused"
        ),
    }

    Ok(plan)
}

/// [`start`]'s steps 1–4: housekeeping, the plan, its batch and the read-back.
/// Returns the plan with the window snapshot it was made from.
///
/// Its caller holds [`PLAN_AND_NAME`] across all of it.
async fn plan_and_name(
    ops: &impl Ops,
    name: &str,
    stack: &Stack,
    saved: &Workspaces,
) -> Result<(StartPlan, Vec<Window>), String> {
    release_lingering_names(ops, name, &saved.stacks).await?;

    let workspaces = ops.workspaces().await?;
    let windows = ops.windows().await?;
    let plan = plan_start(name, stack, &workspaces, &windows, &saved.names_in_order())
        .map_err(|e| e.to_string())?;

    ops.send_actions(plan.batch.clone()).await?;

    // Step 4. Never skip: a silently-swallowed name looks exactly like a
    // successful one from the action's own reply.
    let after = ops.workspaces().await?;
    if !after
        .iter()
        .any(|w| w.id == plan.workspace && w.name.as_deref() == Some(name))
    {
        return Err(format!(
            "niri did not take the name {name:?} — nothing was launched"
        ));
    }
    Ok((plan, windows))
}

/// The grace window: move home the windows **this Start opened** that landed
/// elsewhere, until every app has one or [`GRACE`] is up (#1071 §3.4 step 2).
///
/// `launched` is what makes "this Start's" mean anything — see [`stray_moves`].
/// A unit is resolved only for the windows the cheap filters leave standing, so
/// a tick costs a D-Bus round trip per genuinely-new off-workspace window rather
/// than one per window in the session.
async fn reconcile(ops: &impl Ops, stack: &Stack, workspace: u64, launched: &Launched) {
    if stack.apps.is_empty() {
        return;
    }
    let ticks = (GRACE.as_millis() / GRACE_TICK.as_millis()).max(1);
    for _ in 0..ticks {
        ops.sleep(GRACE_TICK).await;
        let Ok(windows) = ops.windows().await else {
            continue;
        };
        let mut unit_of = BTreeMap::new();
        for window in stray_candidates(workspace, &windows, launched) {
            let unit = match window.pid {
                Some(pid) if pid >= 0 => ops.unit_for_pid(u32::try_from(pid).unwrap_or(0)).await,
                _ => None,
            };
            unit_of.insert(window.id, unit);
        }
        let moves = stray_moves(stack, workspace, &windows, launched, &unit_of);
        if !moves.is_empty() {
            let _ = ops.send_actions(moves).await;
        }
        // Settled: every app has a window here.
        let here: BTreeSet<&str> = windows
            .iter()
            .filter(|w| w.workspace_id == Some(workspace))
            .filter_map(|w| w.app_id.as_deref())
            .collect();
        if stack.apps.iter().all(|a| here.contains(a.id.as_str())) {
            return;
        }
    }
}

/// Wait for `name`'s slice to actually be down, bounded.
///
/// `StopUnit` is a **job enqueue**, not a synchronous stop. Measured on systemd
/// 260.2: the call returns a job path in ~15 ms and the unit is still
/// `deactivating` at that point. So "the slice is down before the walk" — which
/// is the reasoning the whole per-window pass rests on, and the reason
/// [`may_stop`]'s allowlist only has to consider the *compositor's* units — is
/// not something `stop_slice` gives you on its own.
///
/// Polling [`Ops::slice_is_up`] rather than subscribing to `JobRemoved`: the
/// subscription would need `Manager.Subscribe()` plus a filter for one job path,
/// and this is a handful of ticks on a path the user is already waiting on.
/// Bounded, because a unit that ignores SIGTERM would otherwise park the Stop
/// until systemd's own `TimeoutStopSec` escalation — the walk below is correct
/// either way, it just re-handles a window or two.
async fn wait_for_slice_down(ops: &impl Ops, name: &str) {
    for _ in 0..SLICE_STOP_TICKS {
        if !ops.slice_is_up(name).await {
            return;
        }
        ops.sleep(SLICE_STOP_TICK).await;
    }
    tracing::warn!(
        workspace = name,
        "the stack's slice was still up after {:?}; stopping its windows anyway",
        SLICE_STOP_TICK * SLICE_STOP_TICKS
    );
}

/// Stop one stack (#1071 §3.3).
///
/// The slice first — one call that takes every app this shell launched, SIGTERM
/// then systemd's own escalation, and idempotent (stopping a never-created slice
/// exits 0, measured) — and then a **wait** for it to really be down, because
/// `StopUnit` only enqueues a job ([`wait_for_slice_down`]). Then, for whatever
/// windows are still on the workspace, per window: stop its unit if systemd
/// names one **and this Stop is allowed to stop it** ([`may_stop`]), else close
/// it through niri **by id**.
///
/// Finally the name is released, so the next Start's `SetWorkspaceName` has a
/// free name rather than this workspace's lingering one.
///
/// # Errors
/// Whatever the slice stop or the final batch said. A single window that would
/// not stop is logged, not fatal — the rest still go.
pub(crate) async fn stop(ops: &impl Ops, name: &str) -> Result<(), String> {
    ops.stop_slice(name).await?;
    wait_for_slice_down(ops, name).await;

    let workspaces = ops.workspaces().await?;
    let Some(workspace) = named(&workspaces, name).map(|w| w.id) else {
        return Ok(());
    };
    let windows = ops.windows().await?;
    // Scoped to *this* workspace. The single most dangerous line here: without
    // it the walk below stops or closes every window in the session, which
    // `a_stop_leaves_windows_on_other_workspaces_alone` is the test for.
    let remaining: Vec<&Window> = windows
        .iter()
        .filter(|w| w.workspace_id == Some(workspace))
        .collect();

    let mut units = BTreeMap::new();
    for window in &remaining {
        let unit = match window.pid {
            Some(pid) if pid >= 0 => ops.unit_for_pid(u32::try_from(pid).unwrap_or(0)).await,
            _ => None,
        };
        units.insert(window.id, unit);
    }

    let mut closes = Vec::new();
    for step in stop_plan(name, &remaining, &units) {
        match step {
            StopStep::StopUnit(unit) => {
                if let Err(e) = ops.stop_unit(&unit).await {
                    tracing::warn!(workspace = name, %unit, error = %e, "unit would not stop");
                }
            }
            StopStep::Close(id) => closes.push(WorkspaceAction::CloseWindow { window: id }),
            StopStep::CloseInstead { window, refused } => {
                // Loud on purpose: this is the shell declining to stop
                // something it could have stopped, and the reason is worth
                // having in the journal the first time someone wonders why a
                // window closed instead of its program exiting.
                tracing::warn!(
                    workspace = name,
                    unit = %refused,
                    "not a unit this workspace may stop; closing the window instead"
                );
                closes.push(WorkspaceAction::CloseWindow { window });
            }
        }
    }
    // The close batch and the name release ride one socket, in that order: the
    // name must not be freed before the windows it identifies are dealt with.
    closes.push(WorkspaceAction::UnsetName { workspace });
    ops.send_actions(closes).await
}

/// Run a Start on the runtime, holding the card in [`StackState::Starting`] for
/// its whole life.
///
/// The `Mutable` is cleared on every exit path — including the error one —
/// because a card stuck on `Starting` has a permanently disabled button.
pub(crate) fn spawn_start(name: String, stack: Stack, saved: Workspaces) {
    if !STARTING.lock_mut().insert(name.clone()) {
        // Already in flight; a second click is not a second Start.
        return;
    }
    hytte::reactive::runtime::handle().spawn(async move {
        run_start(&Live, &name, &stack, &saved).await;
    });
}

/// One Start, with the card held in [`StackState::Starting`] for its whole
/// life and released on every exit path.
///
/// Split out of [`spawn_start`] so autostart can `await` Starts **one after
/// another** (#1071 §3.5's "in file order"): spawning them would run every
/// stack's transaction at once, and each one focuses a workspace before it
/// launches, so concurrent Starts would drop each other's apps on each other's
/// screens.
///
/// The caller marks [`STARTING`]; this clears it. Asymmetric on purpose — the
/// mark has to happen *synchronously*, before the task is scheduled, or two
/// clicks in the same frame both pass the check.
async fn run_start(ops: &impl Ops, name: &str, stack: &Stack, saved: &Workspaces) {
    // The ceiling is on the *card*, not on the transaction: a `spawn_blocking`
    // waiting on a niri that will never answer cannot be cancelled, so this
    // releases the button and lets the task finish whenever it does. See
    // `STARTING_CEILING`.
    let outcome = tokio::time::timeout(STARTING_CEILING, start(ops, name, stack, saved)).await;
    // Released before the reporting, so no `?`-shaped edit can ever leave a
    // card disabled for the life of the shell.
    STARTING.lock_mut().remove(name);
    match outcome {
        Ok(Ok(plan)) => tracing::info!(
            workspace = name,
            output = plan.output,
            adopted = plan.adopted,
            "workspace stack started"
        ),
        Ok(Err(e)) => {
            report(name, &format!("{name} did not start: {e}"));
        }
        Err(_) => report(
            name,
            &format!(
                "{name} is still starting after {}s — the compositor did not answer",
                STARTING_CEILING.as_secs()
            ),
        ),
    }
}

// ── Autostart (#1071 §3.5) ───────────────────────────────────────────────────

/// What an autostart run will do, decided from one snapshot.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct AutostartPlan {
    /// The stacks to Start, **in file order** (#1071 §3.5).
    pub start: Vec<String>,
    /// The stacks skipped because the monitor they name is not connected, and
    /// the connector each of them named. One `info!` line each.
    pub skipped: Vec<(String, String)>,
}

/// Which `autostart = true` stacks a session start should run (#1071 §3.5).
///
/// > "at session start — after the niri service reports outputs, only for
/// > stacks whose monitor is connected (or has no monitor) — run §3.4 per stack
/// > in file order."
///
/// File order is [`Workspaces::names_in_order`], the same order the cards are
/// drawn in, so what launches first is what the page shows first.
///
/// A stack whose monitor is **absent** is skipped rather than started on
/// whatever screen happens to be focused. A Start would happily put it there —
/// `plan_start` falls back to the focused output — but a login is not a click:
/// nobody is watching, and a stack that says `monitor = "DP-1"` piling onto the
/// laptop panel every time the dock is unplugged is worse than one that waits.
/// Hot-plug autostart is deliberately out of scope for this phase (#1071 §3.5's
/// "a follow-up if wanted") — but see [`AutostartLatch`] for the *settle*
/// window, which is not hot-plug: it is the initial enumeration, where kanshi
/// and the shell come up together under the same target.
///
/// `done` is the per-stack latch: a stack already handed to a launch this
/// process never appears again.
#[must_use]
pub(crate) fn autostart_plan(
    saved: &Workspaces,
    connected: &BTreeSet<String>,
    done: &BTreeSet<String>,
) -> AutostartPlan {
    let mut plan = AutostartPlan::default();
    for name in saved.names_in_order() {
        let Some(stack) = saved.stacks.get(&name) else {
            continue;
        };
        if !stack.autostart || done.contains(&name) {
            continue;
        }
        match stack.monitor.as_deref() {
            Some(monitor) if !connected.contains(monitor) => {
                plan.skipped.push((name, monitor.to_owned()));
            }
            _ => plan.start.push(name),
        }
    }
    plan
}

/// How long after niri's first non-empty output snapshot a stack whose screen
/// is missing stays eligible (#1071 §3.5, review LOW 7).
///
/// At login `trollshell.service` and `kanshi` come up together under
/// `niri-session.target`, so a kanshi profile that enables `HDMI-A-1` a beat
/// after niri's first `WorkspacesChanged` would otherwise leave that stack
/// "not connected" for the whole session. That is the *initial enumeration*
/// racing the display setup, not hot-plug — §3.5's exclusion is about plugging
/// a screen in later, and this window closes long before anyone could.
const AUTOSTART_SETTLE: Duration = Duration::from_secs(5);

/// Which stacks autostart has already dealt with, and when it first saw a
/// screen (#1071 §3.5).
///
/// **Per stack, not one global flag.** A global latch has to answer "has
/// autostart run?" with one bit, which forces the choice between re-running
/// everything on the next snapshot and giving up on a stack whose screen
/// arrived a moment late. Per stack, both are answerable: a stack that has been
/// launched is done forever (at most once per stack per process, which is what
/// §3.5's "eager, once" asks for), and a stack still waiting for its screen
/// stays eligible until [`AUTOSTART_SETTLE`] is up.
#[derive(Debug, Default)]
pub(crate) struct AutostartLatch {
    /// Stacks already handed to a launch, or given up on. Never revisited.
    done: BTreeSet<String>,
    /// When the first snapshot naming an output arrived, i.e. when the settle
    /// window opened.
    first_seen: Option<std::time::Instant>,
}

/// The autostart decision for one `workspaces()` snapshot.
///
/// `None` means "nothing to launch now": niri has reported no output yet (the
/// first snapshots after a shell start are empty — the event stream publishes
/// before it has anything to publish), or every autostarting stack is already
/// `done`, or the ones that are left are still waiting for their screen inside
/// the settle window.
///
/// The latch is the whole mechanism. `workspaces()` re-fires on every workspace
/// and window change for the life of the session; without it every one of them
/// would launch the autostart set again, so opening a window would start the
/// stacks a second time.
fn autostart_tick(
    latch: &mut AutostartLatch,
    now: std::time::Instant,
    workspaces: &[Workspace],
    saved: &Workspaces,
) -> Option<AutostartPlan> {
    let connected: BTreeSet<String> = workspaces
        .iter()
        .filter_map(|w| w.output.as_deref())
        .map(str::to_owned)
        .collect();
    if connected.is_empty() {
        return None;
    }
    let opened = *latch.first_seen.get_or_insert(now);
    let settled = now.duration_since(opened) >= AUTOSTART_SETTLE;

    let plan = autostart_plan(saved, &connected, &latch.done);

    for (name, monitor) in &plan.skipped {
        if settled {
            // §3.5: "A stack whose monitor is absent at login is skipped with
            // one info line." Emitted at the moment the decision becomes
            // final — one line per stack, since the stack is `done` after it.
            tracing::info!(
                workspace = name,
                monitor = monitor,
                "autostart skipped: the screen this stack names is not connected"
            );
            latch.done.insert(name.clone());
        } else {
            // Still inside the settle window: say so once, at debug, and leave
            // the stack eligible for the next snapshot.
            tracing::debug!(
                workspace = name,
                monitor = monitor,
                "autostart waiting: {monitor} is not connected yet"
            );
        }
    }

    if plan.start.is_empty() {
        return None;
    }
    for name in &plan.start {
        latch.done.insert(name.clone());
    }
    Some(plan)
}

/// Watch `outputs` and run autostart the first time niri reports one
/// (#1071 §3.5).
///
/// `saved` and `launch` are injected rather than reached for, because both are
/// GTK-main-thread things — the config handle lives in the thread-local
/// registry and the launch marks [`STARTING`], which the page binds to — while
/// everything else in this module runs on the tokio runtime. `main.rs` supplies
/// the real two; a test supplies a `Mutable` and a counter, which is how
/// "**once**, not on every outputs change" is falsifiable at all.
///
/// The returned future never completes (a `Mutable`'s signal has no end), so it
/// is spawned on the GTK main context and parks after firing, the same shape
/// `main.rs`' other signal gates have.
///
/// `#[allow(dead_code)]` for [`spawn_pollers`]' reason: `main.rs` is its only
/// caller and `main.rs` is not part of the shadow `[lib]` target (#674/#738),
/// so inside that target this is an orphan `dead_code` cannot tell from a
/// genuine one. Scoped to this item — and, because an allowed item is a
/// reachability root, it is what keeps `autostart_tick`/`autostart_plan` live
/// too.
#[allow(dead_code)]
pub(crate) fn autostart_driver<S>(
    outputs: S,
    saved: impl Fn() -> Workspaces + 'static,
    launch: impl Fn(Vec<(String, Stack)>, Workspaces) + 'static,
) -> impl Future<Output = ()>
where
    S: Signal<Item = Vec<Workspace>> + 'static,
{
    // **Outside** the closure. A latch created per call would be empty on every
    // snapshot, which is the same as having none at all: the stacks would start
    // again every time a window moved.
    //
    // `RefCell` rather than `Cell`: the latch is a set plus an instant now, and
    // the closure is `FnMut` on one thread (the GTK main context), so there is
    // nothing to contend with.
    let latch = RefCell::new(AutostartLatch::default());
    outputs.for_each(move |workspaces| {
        let file = saved();
        let plan = autostart_tick(
            &mut latch.borrow_mut(),
            std::time::Instant::now(),
            &workspaces,
            &file,
        );
        if let Some(plan) = plan {
            let entries: Vec<(String, Stack)> = plan
                .start
                .iter()
                .filter_map(|name| Some((name.clone(), file.stacks.get(name)?.clone())))
                .collect();
            if !entries.is_empty() {
                launch(entries, file);
            }
        }
        std::future::ready(())
    })
}

/// Run `entries`' Starts one after another, in the order given.
///
/// Sequential, not concurrent: see [`run_start`]. Every stack is marked
/// [`STARTING`] **up front**, so the cards show spinners for the whole run
/// rather than lighting up one at a time with the rest offering a ▶ that would
/// interleave a manual Start into the middle of this one.
///
/// `#[allow(dead_code)]` as [`autostart_driver`], and for the same reason.
#[allow(dead_code)]
pub(crate) fn spawn_autostart(entries: Vec<(String, Stack)>, saved: Workspaces) {
    let mut marks = STARTING.lock_mut();
    let queued: Vec<(String, Stack)> = entries
        .into_iter()
        .filter(|(name, _)| marks.insert(name.clone()))
        .collect();
    drop(marks);
    if queued.is_empty() {
        return;
    }
    tracing::info!(
        stacks = queued
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        "autostarting workspace stacks"
    );
    hytte::reactive::runtime::handle().spawn(async move {
        autostart_all(&Live, &queued, &saved).await;
    });
}

/// [`spawn_autostart`]'s transaction half: every Start in order, over one
/// world.
///
/// Separate from the spawning so the ordering is testable against a scripted
/// world. Each stack goes through the same [`run_start`] a clicked Start does —
/// same ceiling, same `Starting` release, same reporting — so one stack that
/// will not start costs its own card and the rest of the login sequence still
/// runs. That is also why nothing here returns a `Result`: there is no caller
/// who could do anything with one.
///
/// # A stack that is already on screen is skipped, not started
///
/// `systemctl --user restart trollshell` mid-session is the documented dev loop
/// (CLAUDE.md: *"restarting `trollshell` during dev reconnects without losing
/// system state"*), and the latch is per **process**, so a restart re-fires the
/// whole autostart set against stacks that are still running. Nothing is
/// double-launched — `plan_start`'s `NameTaken` precondition holds — but the
/// user gets a toast reading *"chat did not start: that name is already on a
/// workspace"* for every autostarting stack, on a routine action, plus a
/// pointless round trip each.
///
/// So the state is derived per stack **at the moment its turn comes**, not once
/// for the batch: an earlier stack's Start changes the world the next one is
/// judged against. [`STARTING`] is deliberately *not* consulted here — every
/// queued stack is in it, put there by [`spawn_autostart`] — and it does not
/// need to be, because that same insert is what already filters out a stack a
/// click has claimed.
pub(crate) async fn autostart_all(ops: &impl Ops, entries: &[(String, Stack)], saved: &Workspaces) {
    for (name, stack) in entries {
        if already_on_screen(ops, name).await {
            tracing::debug!(
                workspace = name,
                "autostart skipped: this stack is already on a screen"
            );
            // The mark `spawn_autostart` made has to come off, or the card sits
            // on a spinner with a disabled button for the life of the shell.
            STARTING.lock_mut().remove(name);
            continue;
        }
        run_start(ops, name, stack, saved).await;
    }
}

/// Whether `name`'s stack is already Active — the same derivation the card
/// draws from ([`state_of`]), read live.
///
/// The empty in-flight set is the load-bearing argument: during an autostart
/// run every queued stack is marked [`STARTING`], so passing the real set would
/// make every stack look `Starting` and skip the whole run. See
/// [`autostart_all`].
async fn already_on_screen(ops: &impl Ops, name: &str) -> bool {
    let Ok(workspaces) = ops.workspaces().await else {
        return false;
    };
    let Ok(windows) = ops.windows().await else {
        return false;
    };
    let slice_up = ops.slice_is_up(name).await;
    state_of(name, &workspaces, &windows, slice_up, &BTreeSet::new()) != StackState::Inactive
}

// ── Moving a stack to another monitor (#1071 §5) ─────────────────────────────

/// Record that `name` now lives on `monitor`, and — when it is **Active** —
/// move its live workspace there too (#1071 §5, the drag between columns).
///
/// `workspace` is `Some(id)` exactly when the stack is Active, i.e. when there
/// is a live niri workspace carrying its name. An Inactive stack has nothing to
/// move: the file is the whole change, and the next Start reads it.
///
/// The file first, then the compositor. If the order were reversed, a write
/// that failed (a read-only overlay, no `XDG_CONFIG_HOME`) would leave the
/// workspace on a screen the file still disagrees with — and the card would
/// snap back to its old column on the next poll, having moved the user's
/// windows for nothing.
///
/// # Errors
/// Whatever the writer or niri said, as a line for the user.
pub(crate) async fn move_to_monitor(
    ops: &impl Ops,
    name: &str,
    monitor: &str,
    workspace: Option<u64>,
) -> Result<(), String> {
    ops.set_monitor(name, monitor).await?;
    let Some(workspace) = workspace else {
        return Ok(());
    };
    ops.send_actions(vec![WorkspaceAction::MoveWorkspaceToMonitor {
        workspace,
        output: monitor.to_owned(),
    }])
    .await
}

/// Run a monitor change on the runtime.
pub(crate) fn spawn_move_to_monitor(name: String, monitor: String, workspace: Option<u64>) {
    hytte::reactive::runtime::handle().spawn(async move {
        match move_to_monitor(&Live, &name, &monitor, workspace).await {
            Ok(()) => tracing::info!(workspace = name, monitor, "workspace stack moved screen"),
            Err(e) => report(&name, &format!("{name} was not moved to {monitor}: {e}")),
        }
    });
}

/// Persist an ephemeral workspace as the stack `name`, and **name the niri
/// workspace in the same breath** (#1071 §3.7).
///
/// §3.7: *"The batch names the niri workspace immediately, so the saved
/// workspace **is** the Active card."* Writing the file alone does not do that —
/// the workspace stays unnamed, so it keeps rendering as an ephemeral card while
/// the new stack renders as a second, Inactive one whose ▶ would launch a second
/// copy of everything. The naming is what collapses the two into one Active
/// card.
///
/// Same precondition as a Start, for the same reason: `SetWorkspaceName`
/// silently does nothing when the name is taken, so the name is verified free
/// **before** the file is written. Getting that order wrong would leave a stack
/// in the file that can never be this workspace.
///
/// All of it runs under [`PLAN_AND_NAME`], the lock a Start's plan-and-name
/// phase holds, from the name check to the read-back (#1559, left open by
/// #1576). The file write is what puts `name`'s Inactive card on the page, so a
/// ▶ on it can start a Start of `name` while this Save's `SetName` is still on
/// its way. Without the lock that Start planned from a niri where the name was
/// still free, took the spare workspace, and sent a batch whose `SetName` niri
/// then ignored but whose `Focus` landed: the user's focus jumped to an empty
/// workspace and the card reported "niri did not take the name". Under it, the
/// Start's snapshot is read after this Save's name is on its workspace, so its
/// plan refuses with [`StartError::NameTaken`] and sends nothing. Neither this
/// function nor anything it calls takes the lock again: `Ops::save_stack` takes
/// only the config file's own write lock. The hold is bounded by
/// [`SAVE_CEILING`], through [`run_save`]: call that, not this, from anything
/// that talks to a real niri.
///
/// # Errors
/// A name niri already holds, a file the writer refused, or a naming that did
/// not land — each as a line for the user.
pub(crate) async fn save(
    ops: &impl Ops,
    workspace: u64,
    name: &str,
    stack: &Stack,
) -> Result<(), String> {
    let _naming = PLAN_AND_NAME.lock().await;
    let workspaces = ops.workspaces().await?;
    if named(&workspaces, name).is_some() {
        return Err(StartError::NameTaken.to_string());
    }
    ops.save_stack(name, stack).await?;

    ops.send_actions(vec![WorkspaceAction::SetName {
        workspace,
        name: name.to_owned(),
    }])
    .await?;

    // Same read-back as a Start's step 4, and for the same reason: the action's
    // reply says nothing about whether the name landed.
    let after = ops.workspaces().await?;
    if after
        .iter()
        .any(|w| w.id == workspace && w.name.as_deref() == Some(name))
    {
        Ok(())
    } else {
        Err(format!(
            "saved, but niri did not take the name {name:?} — the card will show as stopped"
        ))
    }
}

/// [`save`], bounded by [`SAVE_CEILING`].
///
/// Past the ceiling the Save's future is dropped, and its [`PLAN_AND_NAME`]
/// guard with it, so the next Start or Save can run; the `spawn_blocking` niri
/// call it was waiting on cannot be cancelled and finishes, or not, on its own.
/// The error says the stack may already be in the file, because the ceiling can
/// fire after the write and before the naming.
async fn run_save(ops: &impl Ops, workspace: u64, name: &str, stack: &Stack) -> Result<(), String> {
    tokio::time::timeout(SAVE_CEILING, save(ops, workspace, name, stack))
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "niri did not answer within {}s — the stack may already be in the file, \
                 but its workspace was not named",
                SAVE_CEILING.as_secs()
            ))
        })
}

/// Run a Save on the runtime, answering `reply` when it ends.
pub(crate) fn spawn_save(reply: SaveReply, workspace: u64, name: String, stack: Stack) {
    hytte::reactive::runtime::handle().spawn(async move {
        let result = run_save(&Live, workspace, &name, &stack).await;
        if result.is_ok() {
            tracing::info!(workspace = name, apps = stack.apps.len(), "workspace saved");
        }
        finish_save(reply, &name, result);
    });
}

/// How a Save ended, for the form that asked (review MEDIUM 8).
///
/// A Save is the one action on this page whose failure the user must not have to
/// discover from a toast *after* the drawer has gone back to the cards and taken
/// their whole draft with it. The write happens on the runtime, so the result
/// crosses back to the GTK side over the Save's own [`SaveReply`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SaveOutcome {
    /// Which Save this is the answer to — see [`next_save_ticket`].
    pub ticket: u64,
    /// `None` on success; otherwise the line to show the user, inline.
    pub error: Option<String>,
}

/// The ticket source: one number per Save, so a form can tell its own outcome
/// from any other.
static SAVE_TICKETS: AtomicU64 = AtomicU64::new(1);

/// Claim a ticket for a Save that is about to be spawned. [`save_reply`] is
/// the one production caller.
pub(crate) fn next_save_ticket() -> u64 {
    SAVE_TICKETS.fetch_add(1, Ordering::Relaxed)
}

/// Where **one** Save's outcome goes: to the form that started it, and nowhere
/// else (#1576 review, LOW 2).
///
/// This used to be one process-wide `Mutable<Option<SaveOutcome>>` every form
/// bound to and filtered by ticket. A `Mutable`'s signal delivers only its
/// newest value, so two Saves finishing before the GTK loop next ran a form's
/// binding — two drawers saving one name at once — left the first form seeing
/// only the second ticket. It ignored that, and sat on "Saving…" with its Save
/// button disabled until it was closed. A channel per Save cannot lose its one
/// value to another Save's.
pub(crate) struct SaveReply {
    ticket: u64,
    tx: tokio::sync::oneshot::Sender<SaveOutcome>,
}

impl SaveReply {
    /// This Save's ticket.
    pub(crate) fn ticket(&self) -> u64 {
        self.ticket
    }
}

/// Claim a ticket for a Save that is about to be spawned, and the signal its
/// outcome will arrive on.
///
/// The signal reads `None` until the Save ends, then `Some` once, then ends. A
/// Save task that stops without answering — a panic drops its [`SaveReply`] —
/// still arrives, as a failed outcome, so the form is never left waiting on a
/// write nobody is doing.
pub(crate) fn save_reply() -> (SaveReply, impl Signal<Item = Option<SaveOutcome>>) {
    let ticket = next_save_ticket();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let outcome = hytte::futures_signals::signal::from_future(rx).map(move |arrived| {
        arrived.map(|sent| {
            sent.unwrap_or_else(|_| SaveOutcome {
                ticket,
                error: Some("the Save stopped before it finished; see the journal".to_owned()),
            })
        })
    });
    (SaveReply { ticket, tx }, outcome)
}

/// Answer `reply`, and report a failure to the journal and the user as before.
///
/// The toast stays: a form may have been closed, or the drawer retracted, by the
/// time a niri round trip finishes, and the journal is the durable record either
/// way. What is new is that the form can *also* see it.
pub(crate) fn finish_save(reply: SaveReply, name: &str, result: Result<(), String>) {
    let error = match result {
        Ok(()) => None,
        Err(e) => {
            let message = format!("{name} was not saved: {e}");
            report(name, &message);
            Some(message)
        }
    };
    let SaveReply { ticket, tx } = reply;
    // The form may be gone by now; then there is nobody left to tell.
    drop(tx.send(SaveOutcome { ticket, error }));
}

/// Rewrite the card order, on the runtime — the file half of #1071 §3.6's
/// in-column drag (phase 4).
///
/// Not behind [`Ops`], for [`spawn_save_edit`]'s reason: one write, nothing
/// before it and nothing after, so there is no ordering to falsify. The decision
/// is `panels::workspaces::reorder_before` (pure, tested) and the writer is
/// `config::workspaces::set_order_to` (tested against a `tempdir`).
pub(crate) fn spawn_set_order(order: Vec<String>) {
    hytte::reactive::runtime::handle().spawn(async move {
        if let Err(e) = crate::config::workspaces::set_order(&order) {
            report("order", &format!("the workspace order was not saved: {e}"));
        }
    });
}

/// Write the Edit sub-page's form back to `workspaces.toml`, on the runtime
/// (#1071 §5, phase 4).
///
/// Deliberately **not** behind [`Ops`], unlike the two writers beside it, and
/// the difference is not an oversight. `save_stack` and `set_monitor` are on the
/// seam because they are steps *inside* a transaction whose ordering is the
/// thing under test — a Save must write before it names, a monitor drag must
/// write before it moves. This is the whole transaction: one write, nothing
/// before it and nothing after. There is no order to falsify, so the decision
/// (`panels::workspace_edit::plan_save`) is tested pure and the writer
/// (`config::workspaces::save_edit_to`) is tested against a `tempdir`, and
/// nothing in the suite reaches this function — which is what keeps it from ever
/// touching the developer's real `~/.config/trollshell`.
pub(crate) fn spawn_save_edit(
    reply: SaveReply,
    previous: Option<String>,
    name: String,
    stack: Stack,
) {
    hytte::reactive::runtime::handle().spawn(async move {
        let result = crate::config::workspaces::save_edit(previous.as_deref(), &name, &stack)
            .map_err(|e| e.to_string());
        if result.is_ok() {
            tracing::info!(
                workspace = name,
                apps = stack.apps.len(),
                "workspace stack saved"
            );
        }
        finish_save(reply, &name, result);
    });
}

/// Run a Stop on the runtime.
pub(crate) fn spawn_stop(name: String) {
    hytte::reactive::runtime::handle().spawn(async move {
        if let Err(e) = stop(&Live, &name).await {
            report(&name, &format!("{name} did not stop: {e}"));
        }
    });
}

/// Run [`run_app_start`] on the runtime, holding the row in flight for its
/// whole life (#1312) — [`app_starting`], the per-row echo of what
/// [`spawn_start`] does for the whole card with [`STARTING`].
///
/// A second click on the same row while the first is still in flight is not a
/// second start: `insert` answering `false` means the key was already there,
/// same guard [`spawn_start`] uses.
pub(crate) fn spawn_app_start(name: String, index: usize, app: StackApp) {
    let key = app_starting_key(&name, index);
    if !APP_STARTING.lock_mut().insert(key) {
        return;
    }
    hytte::reactive::runtime::handle().spawn(async move {
        run_app_start_bounded(&Live, &name, index, &app).await;
    });
}

/// [`run_app_start`], bounded by [`APP_STARTING_CEILING`] and with
/// [`APP_STARTING`] released on every exit path (#1312 review MED-3) — the
/// per-row echo of what [`run_start`] does for the whole card with
/// [`STARTING_CEILING`]/[`STARTING`].
///
/// Split out of [`spawn_app_start`] (mirroring [`run_start`]/[`spawn_start`])
/// so a test can drive the ceiling itself: `spawn_app_start` reaches the
/// process-wide tokio runtime, which a test cannot observe from the outside,
/// while this is an ordinary `async fn` over an injected [`Ops`].
async fn run_app_start_bounded(ops: &impl Ops, name: &str, index: usize, app: &StackApp) {
    let key = app_starting_key(name, index);
    let outcome =
        tokio::time::timeout(APP_STARTING_CEILING, run_app_start(ops, name, index, app)).await;
    // Released before the reporting, so a wedged launch cannot leave the row
    // spinning for the life of the shell — `run_start`'s own reasoning for
    // clearing `STARTING` before it reports.
    APP_STARTING.lock_mut().remove(&key);
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(e)) => report(name, &format!("{} did not start: {e}", app.id)),
        Err(_) => report(
            name,
            &format!(
                "{} is still starting after {}s — it may have started; check the journal",
                app.id,
                APP_STARTING_CEILING.as_secs()
            ),
        ),
    }
}

/// Surface a failed Start or Stop to the **user**, not only to the journal.
///
/// The transactions build careful messages — `send_actions` names the action
/// niri refused, `plan_start` says which precondition failed — and before this
/// every one of them ended in the journal, where a user who pressed a button and
/// saw nothing happen will not look. `post_local` is the shell's own existing
/// surface for "something you asked for did not work"; it rate-limits identical
/// toasts and is a no-op when the notifications service is not registered, which
/// is why the `tracing::warn!` stays as the durable record.
pub(crate) fn report(name: &str, message: &str) {
    tracing::warn!(workspace = name, "{message}");
    hytte::services::notifications::post_local(
        "Workspaces",
        "Workspaces",
        message,
        hytte::services::notifications::Urgency::Normal,
    );
}

#[cfg(test)]
mod tests;

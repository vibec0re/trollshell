//! Out-of-process widget-plugin **host transport** (frontend B; #35 PR 2, on
//! the #266 wire protocol and the #199 reconciler).
//!
//! The host **listens** on one same-user socket
//! (`$XDG_RUNTIME_DIR/trollshell/plugin.sock`); plugins are systemd user units
//! that dial in and self-identify with `PluginMsg::Register`. Supervision is
//! systemd's job — a crash is just a disconnect. This module is the transport
//! only: it does **not** spawn or supervise plugins (see the spec's topology).
//! *Launching* declared plugins (as transient units via `systemd-run --user`)
//! is `crate::plugin_launcher`'s job since #419 — the transport doesn't care
//! who spawned a connecting plugin.
//!
//! ## Topology & threading
//!
//! The UDS listener and every per-plugin read/write task run on the process-wide
//! tokio runtime (`runtime::handle()`). The reconciler, the effect broker, and
//! the clock pump run on the GTK main thread. The two sides are bridged **only**
//! through `futures_signals::signal::Mutable` (tokio→GTK render mailbox) and a
//! [`tokio::sync::watch`] channel (GTK→tokio clock state) — never a shared
//! `Arc<Mutex>` threaded through widgets.
//!
//! ```text
//! plugin ──Register/Render/Log/Pong──▶ per-conn reader task ──▶ region mailbox (Mutable<Vec<..>>)
//!                                                              ──▶ effect channel (mpsc)
//!                                                              ──▶ tracing / liveness
//! GTK region ◀── region mailbox ── one reconciler per plugin card, maps wire::Node → hytte_ui::Node
//! GTK effect broker ◀── effect channel ── drained in arrival order (non-lossy)
//! GTK reconciler ──on_event──▶ per-conn outbound (mpsc) ──▶ writer task ──▶ plugin (Event)
//! GTK clock pump ──▶ watch ──▶ per-conn snapshot task ──▶ writer task ──▶ plugin (StateSnapshot)
//! GTK sidebar open/close ──▶ watch ──▶ per-conn visibility task ──▶ writer task ──▶ plugin (SlotVisibility)
//! GTK drawer/dialog page selections ──▶ page publisher ──▶ watch ──▶ per-conn page task ──▶ writer task ──▶ plugin (PageVisibility)
//! ```
//!
//! ## Slot visibility (park pollers while hidden) (#288)
//!
//! A migrated poller (e.g. a departures plugin) should idle while its card
//! isn't on screen, the way the shell already gates its built-in pollers. The
//! host pushes a [`HostMsg::SlotVisibility`] on every sidebar open/close and
//! **once at register** (so a reconnecting plugin starts correct) — mirroring the
//! clock pump's `watch` + seed-send shape. Delivery is latest-wins (it's state,
//! not a one-shot event, so no #277 lossiness concern).
//!
//! The push is **opt-in via the manifest**: it goes only to a connection that
//! subscribes `StateKey::SlotVisible` (#305), exactly like the `Clock`
//! snapshot. #294 originally sent it to *every* connection, which crash-looped
//! plugins built against a pre-#294 proto that can't decode the variant — so
//! visibility now obeys the same state-subset rule as every other host→plugin
//! push (see the crate-level compat rule: a new push must be opt-in, never
//! unconditional). A plugin that wants gating declares the subscription
//! (`hytte-plugin-departures` does); one that doesn't (weather/pet/clock-demo)
//! simply never receives the frame.
//!
//! Sidebars are **per-monitor** and a plugin's card mirrors onto every monitor's
//! sidebar region, so `visible` is the **OR across monitors**: `true` while *any*
//! sidebar is open, `false` only once all are closed. The GTK side keeps a
//! per-monitor open flag (`SLOT_VISIBILITY_BY_MONITOR`, fed by
//! `sidebar.rs` via [`set_sidebar_visibility`] / [`forget_sidebar_visibility`] —
//! the latter on monitor hot-unplug, so a disappearing monitor that held the only
//! open sidebar drops `visible` to `false`) and publishes the aggregate only when
//! it actually changes.
//!
//! ## Page visibility (a plugin's own page) (#1427)
//!
//! The sibling push, for the page `Effect::OpenPage(Page::PluginSelf)` opens
//! rather than the mount surface: `HostMsg::PageVisibility` is `true` while the
//! plugin's page is on screen in the drawer or the dialog, on any monitor, and
//! `false` once it shows nowhere. Opt-in on `StateKey::PageVisible` (#305),
//! seeded at register and sent on every edge — the same shape as slot
//! visibility, with two differences.
//!
//! - **One source, every plugin.** The answer differs per plugin, so the channel
//!   carries the *selections* (`pump::PanelSelections`: the drawer's and the
//!   dialog's plugin ids) and each connection's task asks it about its own id.
//!   A selection moving between two other plugins changes nothing for this one,
//!   and the task sends nothing.
//! - **Fed from the handles, not from the writers.** `pump`'s page publisher
//!   subscribes the drawer's selection, the drawer's shown flag and the dialog's
//!   selection on the GTK thread, so every path that closes a page — a chip
//!   re-click, `Esc`, a click outside, another page replacing it, a dialog
//!   dismiss, a hot-unplug — reaches the push through the handle it already
//!   writes. Being a GTK-side loop, it also hands over one settled value per
//!   GTK turn, so a page moving between surfaces in one handler is no edge.
//!
//! The drawer's selection counts only while a drawer is showing its plugin
//! page (`drawer_panel_shown`, set by `modal`): a drawer that switches to a
//! built-in page does not clear the selection, and would otherwise leave the
//! page reading "on screen".
//!
//! ## Mount regions (#274)
//!
//! Each sidebar mount is a **region** holding N plugin cards, not one slot for a
//! single plugin: the region mailbox is a `Mutable<Vec<SlotRender>>`, one entry
//! per connected plugin id, kept sorted by `(manifest.order, plugin_id)`
//! ascending (a manifest `order: Option<i32>`; `None` sorts as `0`, ties break
//! on the stable id). The GTK side mounts **one reconciler per plugin card** in
//! a vertical container, so plugins on the same mount coexist (pet + clock-demo
//! no longer need `Conflicts=`) and each card joins / updates / reorders /
//! leaves without disturbing its siblings.
//!
//! ## Coalescing (latest-wins) — trees only
//!
//! The view bridges coalesce, per the spec's "always accept new view state, no
//! deltas, latest-wins":
//! - The region mailbox is a `Mutable<Vec<SlotRender>>`; a plugin's new frame
//!   overwrites *its own* entry in place (latest-wins per plugin id), and a slow
//!   GTK consumer only ever observes the newest region snapshot (superseded
//!   frames of any plugin are dropped).
//! - The clock bridge is a `watch` channel; a per-conn task reads
//!   `borrow_and_update()` so bursts collapse to the latest `ClockState`.
//!
//! Effects are the exception: they are **one-shot**, so coalescing could drop a
//! click (#277). The reader task strips each frame's effects onto a dedicated
//! `mpsc::unbounded` channel drained on the GTK thread — non-lossy, ordered per
//! connection — instead of letting them ride the latest-wins mailbox. That
//! channel is **global** (one per host, not per region/plugin), so the region
//! change leaves the #277 exactly-once guarantee untouched.
//!
//! ## v1 scope (see the PR body for the full deferred list)
//!
//! - **Mounts:** the three sidebar regions ([`Mount::SidebarLead`] /
//!   [`Mount::SidebarTop`] / [`Mount::SidebarBottom`]) render as sidebar cards —
//!   as do their three mirrors on the **right** sidebar
//!   ([`Mount::SidebarRightLead`] / [`Mount::SidebarRightTop`] /
//!   [`Mount::SidebarRightBottom`], #1158/#1159), which the host treats
//!   identically: same mailbox shape, same reconciler, same `.ts-plugin-card`
//!   class, only a different surface to mount the region on. (P1 routes them; the right
//!   sidebar window, #1160/#1244, mounts the right slots, so a plugin placed
//!   right renders on that surface.)
//!   The three bar regions ([`Mount::BarLeft`] / [`Mount::BarCenter`] /
//!   [`Mount::BarRight`]) render as bar **chips** (#349) — the plugin's `view()`
//!   tree wrapped in a `.ts-plugin-chip` pill in the matching bar group. Both
//!   sides share one reconciler path (`build_region`); a bar region
//!   just lays its cards out horizontally with the chip class. `SidebarLead`
//!   (#301) leads the sidebar — its cards render *above* the built-in
//!   weather/calendar/tasks cards, which `SidebarTop`/`SidebarBottom` (mounted
//!   after them) cannot. A plugin (chip or card) may **also** define an optional
//!   drawer *panel* (#349 PR2): a second `Node` tree carried on the render
//!   frame's `panel` field, parked in the dedicated `PluginHandles::panels`
//!   mailbox and rendered by the per-monitor plugin drawer child
//!   ([`plugin_panel_slot`]); the plugin opens it by emitting
//!   `Effect::OpenPage(Page::PluginSelf)`. A chip/card need not have a panel
//!   (`panel: None`).
//! - **State:** `StateKey::Clock` (the snapshot pump), plus the opt-in
//!   host→plugin pushes gated on their own keys — `StateKey::SlotVisible`
//!   (#288), `StateKey::Accent` (#376), `StateKey::AudioSpectrum` (the
//!   ~20 Hz audio tap, #405; its capture is demand-gated on the subscriber's
//!   card being on-screen since #559), and `StateKey::PageVisible` (the
//!   plugin's own page, #1427).
//! - **Effects:** the **whole** wire vocabulary is brokered — [`Effect::OpenPage`]
//!   (→ the modal drawer, incl. `PluginSelf` → the plugin's own panel, #349 PR2),
//!   [`Effect::RaiseOsd`] (→ the transient OSD nudge, #236), [`Effect::Notify`]
//!   (→ a local notification toast through the shell's own daemon, #406),
//!   [`Effect::RunCommand`] (→ a spawned `argv`, its outcome routed back, #510;
//!   with `detached: true` the program is handed to the systemd user manager as
//!   a host-named `trollshell-launch-…` transient service unit under
//!   `trollshell-launch.slice` instead, never awaited and never timed out, so it
//!   outlives a shell restart — #953),
//!   [`Effect::RequestConsent`] (→ the consent overlay, #487), the two datasource
//!   legs (#509), since #648 [`Effect::Niri`] / [`Effect::Media`] /
//!   [`Effect::Audio`] (→ niri IPC / MPRIS transport on the active player /
//!   the default sink), and since #1045 [`Effect::OpenUri`] (→ the desktop's
//!   default handler for a host-validated `http`/`https`/`file` URI — the narrow
//!   grant a card needs to make a link followable without asking for
//!   `RunCommand`; its outcome routes back like `RunCommand`'s, so a refused
//!   scheme is something the plugin can toast). The broker's match carries no
//!   catch-all, so a *new* effect variant is a compile error there rather than a
//!   silent drop.
//!   Capability **enforcement** is host
//!   policy (#436): an effect whose `Capability` the plugin didn't declare in
//!   its manifest is dropped with a warn in the connection reader
//!   (`enforce_capabilities`) before it ever reaches the broker,
//!   making the manifest's "the host auto-grants from the manifest" model true.
//!   Every brokered effect is now appended to a persisted audit log, and the
//!   `RunCommand` round-trip is brokered too (both #510).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use hytte::adw;
use hytte::futures_signals::signal::{Mutable, Signal};
use hytte::gtk::{glib, prelude::*};
use hytte::prelude::*;
use hytte::reactive::registry;
use hytte::reactive::spawn_supervised_bounded;
use hytte::services::{calendar, clock, logind, mpris, pipewire};
use hytte_plugin_proto::{
    AudioSpectrum, ClockState, Effect, HostMsg, Mount, NowPlaying, UpcomingEvent, wire,
};
use tokio::sync::{mpsc, watch};

mod datasource;
// `pub(crate)`, not plain `mod`, since #1305 review MED-2: `companion`'s
// `Route::Binary` launch reuses `effects::allocate_launch_unit` for its
// unit-name uniquifier rather than forking a second allocator — the first
// cross-module reference into this module.
pub(crate) mod effects;
mod listener;
pub(crate) mod preem_gl;
mod preem_render;
mod pump;
#[cfg(all(test, feature = "system-tests"))]
pub(crate) use pump::set_slot_visible_for_test;
mod region;
mod session;
pub mod settings;
mod shader_map;
mod version;
mod wire_map;

use datasource::DatasourceRouter;

#[cfg(test)]
mod tests;

pub use pump::{
    forget_sidebar_right_visibility, forget_sidebar_visibility, set_sidebar_right_visibility,
    set_sidebar_visibility,
};
pub use region::{
    bar_center_slot, bar_left_slot, bar_right_slot, plugin_panel_slot, set_active_panel,
    sidebar_bottom_slot, sidebar_lead_slot, sidebar_top_slot,
};
// The dialog overlay's half of the panel machinery (#1010): the same body the
// drawer mounts, over the dialog's own selection. `overlays::dialog` is the only
// caller of both — plus `dialog_panel`, which the scope releaser's departure
// hook reads to decide whether the dialog is showing the plugin that just left.
pub use region::{dialog_panel, plugin_dialog_slot, set_dialog_panel};
// `modal`'s half of the page-visibility push (#1427): whether a drawer on any
// monitor is showing its plugin page, written after every drawer transition —
// plus, test-only, the reader `modal`'s GTK test checks that write through.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) use region::drawer_panel_shown;
pub use region::set_drawer_panel_shown;
// The slot-visibility **edge** counter (#1361 review, HIGH-2). Test-only: a
// `watch` receiver coalesces a `true → false → true` flap into one latest-value
// read, so the edge is counted where it is emitted instead.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) use pump::{reset_visibility_edges, visibility_edges};
// The dialog's contribution to the slot-visibility aggregates (#1010 §4), so a
// sidebar plugin whose page is up in the dialog with the sidebar closed is still
// told its slot is visible.
pub use pump::set_dialog_visibility;
// The right sidebar's three region builders (#1158/#1159) plus the "has this
// output anything to show on that side?" signal #1160 hides the surface by.
// `overlays::sidebar` mounts all four since #1160, so P1's scoped
// `allow(unused_imports)` is gone with the intermediate state it named.
pub use region::{
    sidebar_right_bottom_slot, sidebar_right_lead_slot, sidebar_right_non_empty,
    sidebar_right_top_slot,
};

/// Signal that emits `true` while **some** monitor's *left* sidebar is open —
/// the same aggregate the host pushes to left-mounted plugins as
/// [`HostMsg::SlotVisibility`]
/// (#288), surfaced to the binary so it can gate its own pollers on "a sidebar
/// card can see this" (#840).
///
/// **Left only since #1160**, and deliberately: the right sidebar keeps its own
/// aggregate on `PluginHandles::visibility_right_tx`, and
/// `pump::publish_right_visibility` does not touch this mirror. Every consumer
/// of this signal is a *left*-sidebar card — today's only one is the mpris
/// position gate in `main.rs`, whose plugin-side consumer is the audio widget's
/// transport readout — so folding the right side in would park nothing extra and
/// would unpark those pollers whenever an unrelated right-hand card came on
/// screen. A future consumer that wants the other side (or the OR of both)
/// should say so with its own accessor rather than widening this one.
///
/// Sidebar-scoped on purpose: a *bar*-mounted plugin is always visible (see
/// [`Mount::is_bar`](hytte_plugin_proto::Mount::is_bar)), so this would be a
/// constant `true` for one and gate nothing.
pub fn slot_visible_signal() -> impl Signal<Item = bool> + 'static {
    pump::slot_visible_mutable().signal()
}

// ── Live runtime mirror (#423) ───────────────────────────────────────────────
//
// A cross-thread mirror of every *connected* plugin's host-side runtime state,
// so the tokio-side `Control` endpoint (`crate::control`) can overlay
// "connected / rendering" onto the systemd-unit list the control-center already
// shows — without reaching into the GTK-thread-local reconciler registry. The
// per-connection session tasks write it (register → render → teardown); the
// `Control` handler snapshots it via [`plugin_states`].

/// One connected plugin's host-side runtime state. Written by its per-connection
/// session task, read (as a [`PluginState`] snapshot) by the `Control` endpoint.
#[derive(Clone, Debug)]
struct PluginRuntime {
    /// The mount region the plugin registered for (a stable wire name, e.g.
    /// `"SidebarTop"`).
    mount: &'static str,
    /// `true` once the plugin has parked at least one render frame (its card /
    /// chip is live); still `false` for a connection that completed `Register`
    /// but hasn't rendered yet — the "connected, not crashed, not yet drawing"
    /// state the unit list can't see.
    rendering: bool,
    /// When the host last saw activity from this plugin — its `Register`, then
    /// each render frame. [`plugin_states`] reports the age in whole seconds.
    last_seen: Instant,
    /// Effects the containment guards dropped over the connection's life (#435
    /// rate cap + #436 capability enforcement). A nonzero count flags a
    /// misbehaving plugin.
    violations: u32,
    /// The release version the plugin declared in its manifest (#887), already
    /// through [`version::sanitize`] — `None` when it declared none. Lives and
    /// dies with the entry, so a disconnect clears it with everything else.
    version: Option<String>,
}

/// Cross-thread mirror of every connected plugin's [`PluginRuntime`], keyed by
/// plugin id. A `Mutex<BTreeMap>` (not a `futures-signals` `Mutable`) because
/// both ends live on the tokio side and the reader only ever snapshots — the
/// `BTreeMap` yields the snapshot in a stable id order. Host-scoped in
/// [`ListenerCtx`] (mirrors `live_ids`, keeping the per-connection tests
/// isolated from one another); the single production host additionally publishes
/// its store into [`PLUGIN_RUNTIME`] for the `Control` endpoint.
type PluginRuntimeStore = Arc<Mutex<BTreeMap<String, PluginRuntime>>>;

/// The production host's [`PluginRuntimeStore`], published by
/// [`PluginsService::start`] so the tokio-side `Control` handler can read live
/// plugin state without a handle to the host's [`ListenerCtx`]. Set once — there
/// is exactly one host per process. The per-connection tests build their
/// `ListenerCtx` directly (never through `start`) and so never touch this; it
/// stays unset under test and [`plugin_states`] reports empty.
static PLUGIN_RUNTIME: OnceLock<PluginRuntimeStore> = OnceLock::new();

/// A cross-thread snapshot of one connected plugin's runtime state, returned by
/// [`plugin_states`] for the `Control` endpoint's live overlay (#423). Every
/// entry is a currently **connected** plugin; the `Control`/control-center layer
/// maps each onto its `trollshell-plugin-<id>` unit row (a unit that is active
/// but absent from the snapshot started but never connected).
pub struct PluginState {
    /// The plugin id (matches its manifest id / `trollshell-plugin-<id>` unit).
    pub id: String,
    /// The mount region the plugin registered for (wire name, e.g.
    /// `"SidebarTop"`), or `""` when unknown.
    pub mount: String,
    /// Whether the plugin has rendered at least one frame (its card is live).
    pub rendering: bool,
    /// Seconds since the host last saw the plugin (its `Register` or newest
    /// render frame).
    pub last_seen_secs: u64,
    /// Effects dropped by containment (#435/#436) over the connection's life.
    pub violations: u32,
    /// The plugin's self-declared release version (#887), sanitised and capped
    /// by the host; `None` when its manifest declared none.
    pub version: Option<String>,
}

/// Snapshot the connected plugins' host-side runtime state for the `Control`
/// endpoint (#423). Reads the production host's `PLUGIN_RUNTIME` mirror off the
/// tokio side; returns empty before the host publishes it (or under the
/// per-connection tests, which never set it). Presence of an id here is the
/// "connected" signal the control-center overlays onto its unit list.
#[must_use]
pub fn plugin_states() -> Vec<PluginState> {
    let Some(store) = PLUGIN_RUNTIME.get() else {
        return Vec::new();
    };
    let now = Instant::now();
    store
        .lock()
        .expect("plugin runtime store poisoned")
        .iter()
        .map(|(id, rt)| PluginState {
            id: id.clone(),
            mount: rt.mount.to_owned(),
            rendering: rt.rendering,
            last_seen_secs: now.saturating_duration_since(rt.last_seen).as_secs(),
            violations: rt.violations,
            version: rt.version.clone(),
        })
        .collect()
}

/// The stable wire name for a mount region, for the runtime overlay (#423).
///
/// Since #1159 this is [`Mount::wire_name`] and nothing else. It used to carry
/// its own `match` — the proto had no name accessor when #423 needed one — and
/// the names the control-center displays would have drifted from the names the
/// SDK's `HYTTE_PLUGIN_MOUNT` parses the moment either table grew a row alone.
/// Kept as a named function rather than inlined at the two call sites so the
/// reason this is the wire spelling (and not a prettier label) stays written
/// down.
fn mount_name(mount: Mount) -> &'static str {
    mount.wire_name()
}

/// Record a newly-registered connection in the runtime mirror (#423): connected,
/// not yet rendering. Called from the session handshake once the id is claimed.
/// Also keeps the release version its manifest declared (#887) passed through
/// [`version::sanitize`] — the one place untrusted version text enters host
/// state. The entry, version included, is dropped by [`runtime_remove`] at
/// disconnect.
fn runtime_register(store: &PluginRuntimeStore, id: &str, mount: Mount, version: Option<&str>) {
    store.lock().expect("plugin runtime store poisoned").insert(
        id.to_owned(),
        PluginRuntime {
            mount: mount_name(mount),
            rendering: false,
            last_seen: Instant::now(),
            violations: 0,
            version: version::sanitize(version),
        },
    );
}

/// Record a render frame in the runtime mirror (#423): mark the plugin
/// rendering, bump its last-seen, and add the `dropped` effects the containment
/// guards removed this frame to its violation count.
fn runtime_render(store: &PluginRuntimeStore, id: &str, dropped: u32) {
    if let Some(rt) = store
        .lock()
        .expect("plugin runtime store poisoned")
        .get_mut(id)
    {
        rt.rendering = true;
        rt.last_seen = Instant::now();
        rt.violations = rt.violations.saturating_add(dropped);
    }
}

/// Drop a disconnected plugin from the runtime mirror (#423). Called from
/// teardown while the connection still exclusively owns the id (its `IdGuard`
/// hasn't released yet), so a fast-reconnect successor never removes the wrong
/// entry.
fn runtime_remove(store: &PluginRuntimeStore, id: &str) {
    store
        .lock()
        .expect("plugin runtime store poisoned")
        .remove(id);
}

// ── Service ─────────────────────────────────────────────────────────────────

/// The plugin host transport service. Registered in `main.rs` via `App::with`.
pub struct PluginsService;

/// One plugin's rendered card parked in a mount region's coalescing mailbox: the
/// producing plugin's `id` and requested `order` (region sort key), the
/// declarative `tree`, the connection generation token that produced it (see
/// `session::NEXT_GENERATION`), and a handle to send frames **back** to that
/// connection (event round-trip). Effects do **not** ride here — they are
/// one-shot, so they go down the non-lossy effect channel instead (#277). `Clone`
/// so it can ride a `Mutable` signal to the GTK reconcilers.
#[derive(Clone)]
struct SlotRender {
    plugin_id: String,
    order: i32,
    generation: u64,
    tree: wire::Node,
    /// The plugin's optional drawer *panel* tree (#349 PR2), carried alongside
    /// the chip/card `tree` on the same frame. Ignored by the region
    /// reconcilers (they render `tree`); read by the per-monitor plugin drawer
    /// child ([`plugin_panel_slot`]) when this plugin's panel is the active one.
    /// A `SlotRender` parked in the dedicated `panels` mailbox always carries
    /// `Some`.
    panel: Option<wire::Node>,
    /// The connector names this frame's card is **hidden** on (#1050), straight
    /// off the wire's [`PluginMsg::Render::hidden_on`].
    ///
    /// The render list is shared across monitors — one mailbox, one reconciler
    /// per monitor over the same `Vec<SlotRender>` — so this is the one field
    /// each monitor's reconciler reads *differently*: [`region`] hides the card
    /// exactly on the monitors named here, and counts it as absent when deciding
    /// whether that monitor's region collapses. Empty (the default, and what a
    /// pre-#1050 frame decodes to) = shown on every monitor, which is what the
    /// mirroring did unconditionally before.
    ///
    /// [`PluginMsg::Render::hidden_on`]: hytte_plugin_proto::PluginMsg::Render::hidden_on
    hidden_on: Vec<String>,
    /// What the producing connection's manifest asked for, as far as the
    /// *mapping pass* is concerned (#893: whether it may render a
    /// [`wire::Node::Shader`]).
    ///
    /// Carried on the render rather than looked up on the GTK side, because the
    /// manifest lives on the tokio connection task and the mapping runs on the
    /// GTK thread. Stamped once per frame from the same manifest
    /// `enforce_capabilities` reads, so a node capability and an effect
    /// capability cannot disagree about what a plugin declared.
    grants: shader_map::Grants,
    outbound: mpsc::Sender<HostMsg>,
}

/// One effect stripped off a render frame, queued on the non-lossy effect
/// channel for the GTK-side broker. Carries the producing plugin's id for the
/// audit log, and its connection's `outbound` so a **two-way** effect (consent,
/// #487) can route its reply back to the plugin as a [`HostMsg`]; one-way
/// effects ignore it.
struct BrokeredEffect {
    plugin_id: String,
    effect: Effect,
    /// Where the producing plugin is mounted (#1010 §3) — the *source* of the
    /// click, which is what decides which surface its own page opens on: a bar
    /// chip hangs off the bar, so its page belongs in the drawer beneath it; a
    /// sidebar card does not.
    ///
    /// Carried on the effect rather than looked up on the GTK side for the
    /// reason `SlotRender::grants` is: the mount lives on the tokio connection
    /// task (it is the placement `session::mount_mailbox` makes for the
    /// plugin's renders), and the broker runs on the GTK thread. Stamped from
    /// the same value that picks the render's region mailbox, so a chip and its
    /// page cannot disagree about where the plugin is.
    mount: Mount,
    outbound: mpsc::Sender<HostMsg>,
}

/// Registry handles for the plugin host. The nine render mailboxes (three
/// sidebar regions per side since #1158, plus three bar, #349) are written from
/// tokio (a plugin's reader task)
/// and read on the GTK thread (the reconcilers). `clock_tx` is written on the
/// GTK thread (the clock pump) and subscribed from tokio (per-conn snapshot
/// tasks). `effects_rx` is the receive end of the non-lossy effect channel;
/// [`install`] takes it once to drain the broker on the GTK thread
/// (`RefCell<Option<…>>` because the registry is thread-local to that thread and
/// the receiver is single-consumer).
#[doc(hidden)]
pub struct PluginHandles {
    sidebar_lead: Mutable<Vec<SlotRender>>,
    sidebar_top: Mutable<Vec<SlotRender>>,
    sidebar_bottom: Mutable<Vec<SlotRender>>,
    /// The **right** sidebar's three regions (#1158/#1159) — the same shape as
    /// the three above, because the host treats the two families identically.
    /// Written by the reader task from P1 on; read by the right sidebar window
    /// (#1160/#1244), which mounts
    /// [`sidebar_right_lead_slot`](region::sidebar_right_lead_slot) & co.
    sidebar_right_lead: Mutable<Vec<SlotRender>>,
    sidebar_right_top: Mutable<Vec<SlotRender>>,
    sidebar_right_bottom: Mutable<Vec<SlotRender>>,
    bar_left: Mutable<Vec<SlotRender>>,
    bar_center: Mutable<Vec<SlotRender>>,
    bar_right: Mutable<Vec<SlotRender>>,
    /// Every plugin's latest drawer *panel* tree (#349 PR2), coalesced
    /// latest-wins per plugin id and carrying its generation for teardown — the
    /// same shape as a region mailbox, but a **single** list across all mounts
    /// (a plugin has one panel regardless of where its chip/card mounts).
    /// Written by the reader task; read by the per-monitor plugin drawer child.
    /// Routing it through the same `upsert_region`/`clear_region_if_owned` as the
    /// nine regions inherits the #278 generation guard for free.
    panels: Mutable<Vec<SlotRender>>,
    /// The plugin id whose panel is currently shown in a drawer (any monitor),
    /// or `None`. GTK-thread-only: set by [`set_active_panel`] on drawer
    /// open/switch, cleared on close. Combined with `panels`, it drives which
    /// panel tree each per-monitor plugin drawer child renders.
    active_panel_id: Mutable<Option<String>>,
    /// The plugin id whose panel is currently shown in the **dialog overlay**
    /// (#1010 §2.1), or `None`. The dialog's own selection, deliberately *not*
    /// `active_panel_id`: the drawer writes that one from three sites
    /// (`modal.rs`'s open, close and teardown), so a dialog sharing it would be
    /// hijacked by the first and blanked by the other two. GTK-thread-only, set
    /// by [`set_dialog_panel`] on dialog open/swap and cleared on dismiss.
    ///
    /// Read alongside `active_panel_id` — as a **union** — by the two
    /// `pump.rs` sites that ask "is any panel on screen": a plugin whose page is
    /// up only in the dialog must still have its preem repaints pumped.
    dialog_panel_id: Mutable<Option<String>>,
    /// Whether a drawer on **any** monitor is showing its plugin page right now
    /// (#1427). Written by `modal`'s `recompute_gates` through
    /// [`set_drawer_panel_shown`] after every transition that changes what a
    /// drawer shows; starts `false` (no drawer is open at boot).
    ///
    /// The gate on `active_panel_id` that the page-visibility push needs: that
    /// selection names the plugin the drawer's plugin child renders, and it is
    /// **not** cleared when a drawer switches to a built-in page — nor, after
    /// such a switch, when that drawer closes — so on its own it would call a
    /// page "on screen" that nobody can see. [`pump::PanelSelections::new`] is
    /// where the two are combined.
    drawer_panel_shown: Mutable<bool>,
    /// The page selections (#1427), published by `pump`'s GTK-side page
    /// publisher whenever `active_panel_id`, `drawer_panel_shown` or
    /// `dialog_panel_id` settles on a new value, and subscribed from tokio by
    /// each connection that asked for the page push. Starts empty (no page is
    /// on screen at boot).
    page_tx: watch::Sender<pump::PanelSelections>,
    clock_tx: watch::Sender<Option<ClockState>>,
    /// Aggregate slot visibility (OR of every monitor's sidebar open flag),
    /// written on the GTK thread ([`set_sidebar_visibility`]) and subscribed
    /// from tokio (per-conn visibility tasks). Starts `false` (nothing open at
    /// boot). See the module-level "Slot visibility" note (#288).
    visibility_tx: watch::Sender<bool>,
    /// The same aggregate for the **right** sidebar (#1158/#1160). A plugin's
    /// `SlotVisible` follows the aggregate of the sidebar **its own mount is
    /// on** — see `session`'s `visibility_source` — because a right-mounted card
    /// is not on screen just because the left sidebar opened. Written on the GTK
    /// thread ([`set_sidebar_right_visibility`]); starts `false`.
    visibility_right_tx: watch::Sender<bool>,
    /// The desktop accent (`@accent_color`) resolved on the GTK thread and
    /// handed to accent-subscribing plugins (#376). Written by [`install`]
    /// (via `pump::publish_accent`), subscribed from tokio (per-conn accent
    /// tasks). Starts `None` (unresolved) — a plugin then keeps the kit's
    /// hard-coded default until the value lands. Re-published on every
    /// accent/scheme change, not just at startup (#396).
    accent_tx: watch::Sender<Option<[u8; 4]>>,
    /// The latest audio-reactive spectrum off the default sink's monitor (#405),
    /// pumped from `pipewire::audio_spectrum()` on the GTK thread ([`install`]
    /// via `pump::publish_spectrum`) and forwarded to spectrum-subscribing
    /// plugins from tokio (per-conn spectrum tasks). Starts `None` (capture
    /// inactive); the tap only runs while a subscriber's card is on-screen
    /// (#559 — a closed sidebar drops it to inactive; see `session`).
    spectrum_tx: watch::Sender<Option<AudioSpectrum>>,
    /// The upcoming-calendar digest (#484), projected from `calendar::events()`
    /// on the GTK thread ([`install`] via `pump::set_calendar`) and forwarded to
    /// calendar-subscribing plugins from tokio (per-conn calendar tasks). Starts
    /// empty (no events yet).
    calendar_tx: watch::Sender<Vec<UpcomingEvent>>,
    /// The now-playing digest (#528), projected from `mpris::active_player()` on
    /// the GTK thread ([`install`] via `pump::publish_now_playing`) and forwarded
    /// to now-playing-subscribing plugins from tokio. Starts at the empty,
    /// not-playing default.
    now_playing_tx: watch::Sender<NowPlaying>,
    /// The session-locked hint (#484), mirrored from logind's `LockedHint`
    /// (`logind::session_locked()`) on the GTK thread ([`install`] via
    /// `pump::publish_locked`) and forwarded to session-state-subscribing plugins
    /// from tokio. Starts `false` (unlocked).
    locked_tx: watch::Sender<bool>,
    effects_rx: RefCell<Option<mpsc::UnboundedReceiver<BrokeredEffect>>>,
    /// The datasource query router (#509), shared with the tokio session tasks
    /// (which register/unregister providers) so the GTK effect broker can route a
    /// [`Effect::DatasourceQuery`] to a provider and its result back to the
    /// requester. Cloned into [`install`]'s broker loop.
    datasource: DatasourceRouter,
}

/// Clones of the shared handles handed to the tokio listener + per-conn tasks.
#[derive(Clone)]
struct ListenerCtx {
    sidebar_lead: Mutable<Vec<SlotRender>>,
    sidebar_top: Mutable<Vec<SlotRender>>,
    sidebar_bottom: Mutable<Vec<SlotRender>>,
    /// The right sidebar's three regions (#1158/#1159); see
    /// [`PluginHandles::sidebar_right_lead`].
    sidebar_right_lead: Mutable<Vec<SlotRender>>,
    sidebar_right_top: Mutable<Vec<SlotRender>>,
    sidebar_right_bottom: Mutable<Vec<SlotRender>>,
    bar_left: Mutable<Vec<SlotRender>>,
    bar_center: Mutable<Vec<SlotRender>>,
    bar_right: Mutable<Vec<SlotRender>>,
    /// The dedicated panel mailbox (#349 PR2); see [`PluginHandles::panels`].
    panels: Mutable<Vec<SlotRender>>,
    clock_rx: watch::Receiver<Option<ClockState>>,
    visibility_rx: watch::Receiver<bool>,
    /// Subscriber end of [`PluginHandles::visibility_right_tx`] (#1160). A
    /// second receiver rather than a richer value on `visibility_rx`: the
    /// per-connection task reads exactly one of the two, chosen once at register
    /// from the connection's mount, so nothing downstream has to know there are
    /// two sidebars.
    visibility_right_rx: watch::Receiver<bool>,
    /// Subscriber end of [`PluginHandles::page_tx`] (#1427). One channel for
    /// every connection: each subscribed connection's task asks it about its
    /// own id and pushes only when that answer moves.
    page_rx: watch::Receiver<pump::PanelSelections>,
    /// Subscriber end of [`PluginHandles::accent_tx`] (#376).
    accent_rx: watch::Receiver<Option<[u8; 4]>>,
    /// Subscriber end of [`PluginHandles::spectrum_tx`] (#405).
    spectrum_rx: watch::Receiver<Option<AudioSpectrum>>,
    /// Subscriber end of [`PluginHandles::calendar_tx`] (#484).
    calendar_rx: watch::Receiver<Vec<UpcomingEvent>>,
    /// Subscriber end of [`PluginHandles::now_playing_tx`] (#528).
    now_playing_rx: watch::Receiver<NowPlaying>,
    /// Subscriber end of [`PluginHandles::locked_tx`] (#484).
    locked_rx: watch::Receiver<bool>,
    /// This host's set of currently-connected plugin ids (#436). One live
    /// connection per id: a second `Register` for an id already present is
    /// rejected (see `session::IdGuard`), so two connections can't fight over one
    /// region card. An `Arc<Mutex<…>>` because it's shared across the tokio
    /// per-connection tasks and only ever touched briefly (claim/release), never
    /// across an await. Scoped to the host (not process-global) so the
    /// per-connection tests stay isolated from one another.
    live_ids: Arc<Mutex<HashSet<String>>>,
    /// The host's effect rate buckets, keyed by plugin id (#1165). Host-scoped
    /// like `live_ids` and for the same reason, but with the opposite lifetime:
    /// `live_ids` releases an id at teardown, while a bucket deliberately
    /// **outlives** the connection that spent from it, so a crash-looping
    /// plugin can't earn a fresh burst by reconnecting. Swept at every
    /// registration; see [`session::EffectBuckets`].
    effect_buckets: session::EffectBuckets,
    /// Cross-thread mirror of connected plugins' runtime state (#423), written by
    /// the per-connection tasks and snapshotted by the `Control` endpoint via
    /// [`plugin_states`]. Host-scoped like `live_ids`; the production host also
    /// publishes it into [`PLUGIN_RUNTIME`].
    runtime: PluginRuntimeStore,
    effects_tx: mpsc::UnboundedSender<BrokeredEffect>,
    /// The datasource query router (#509); the per-connection session task
    /// registers this connection's provided datasources here at register and
    /// removes them at teardown. Shared (an `Arc<Mutex<…>>` pair inside) with the
    /// GTK effect broker, which does the actual query/result routing.
    datasource: DatasourceRouter,
}

/// Whether the plugin host's handles are in the registry at all.
///
/// The guard `pump::request_preem_repaint_all_when_live` already carries, in
/// the one other shape that needs it: a GTK-thread hook can be driven **without
/// a live host** — `pump_tests` drives the scope releaser directly — and every
/// accessor below `.expect()`s the handles. `overlays::dialog`'s departure path
/// reads that guard for the same reason (#1361 review, LOW).
#[must_use]
pub fn host_is_live() -> bool {
    registry::with(|r| r.get::<PluginHandles>().is_some())
}

/// Install a bare [`PluginHandles`] into the thread-local registry, without
/// booting the real host (no socket listener, no tokio tasks, no process-global
/// `PLUGIN_RUNTIME`) — the `pump_tests::FixtureService` shape, hoisted here so a
/// test **outside** this module can reach it (#1361 review, MEDIUM-1/MEDIUM-3).
///
/// `commands.rs`'s `dialog-close` test and `overlays::dialog`'s teardown tests
/// both need one: every path they drive ends in `set_dialog_panel` /
/// `set_dialog_visibility`, which `.expect()` these handles out of the registry,
/// and `PluginHandles`' fields are private to this module so no caller can build
/// one itself.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) fn install_test_handles() {
    struct TestService;

    impl Service for TestService {
        type Handles = PluginHandles;

        fn start(self, _rt: &tokio::runtime::Handle) -> Self::Handles {
            PluginHandles {
                sidebar_lead: Mutable::new(Vec::new()),
                sidebar_top: Mutable::new(Vec::new()),
                sidebar_bottom: Mutable::new(Vec::new()),
                sidebar_right_lead: Mutable::new(Vec::new()),
                sidebar_right_top: Mutable::new(Vec::new()),
                sidebar_right_bottom: Mutable::new(Vec::new()),
                bar_left: Mutable::new(Vec::new()),
                bar_center: Mutable::new(Vec::new()),
                bar_right: Mutable::new(Vec::new()),
                panels: Mutable::new(Vec::new()),
                active_panel_id: Mutable::new(None),
                drawer_panel_shown: Mutable::new(false),
                dialog_panel_id: Mutable::new(None),
                page_tx: watch::channel(pump::PanelSelections::default()).0,
                clock_tx: watch::channel(None).0,
                visibility_tx: watch::channel(false).0,
                visibility_right_tx: watch::channel(false).0,
                accent_tx: watch::channel(None).0,
                spectrum_tx: watch::channel(None).0,
                calendar_tx: watch::channel(Vec::new()).0,
                now_playing_tx: watch::channel(NowPlaying::default()).0,
                locked_tx: watch::channel(false).0,
                effects_rx: RefCell::new(None),
                datasource: DatasourceRouter::default(),
            }
        }
    }

    registry::install(Box::new(TestService), hytte::reactive::runtime::handle());
}

// The two halves of #1252's click-origin hand-off, reachable from `modal`'s
// drawer tests: a recorded chip click, and the effect broker answering a bar
// plugin's `OpenPage(PluginSelf)`. The drawer those tests observe
// (`ModalPanel`'s `current`/`anchor`) is private to `modal`, so the end-to-end
// test lives there and reaches the broker through here — through
// `broker_effect` itself rather than the drawer opener it calls, so a broker
// that stopped passing that opener is what the test catches.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) use effects::{CLICK_ORIGIN_WINDOW, note_click_origin};

/// Broker `Effect::OpenPage(Page::PluginSelf)` for `plugin_id` mounted at
/// `mount`, exactly as the effect drain in [`install`] does for a live plugin —
/// see the re-export above for why this exists (#1252).
#[cfg(all(test, feature = "system-tests"))]
pub(crate) fn broker_own_page_for_test(plugin_id: &str, mount: Mount) {
    let (tx, _rx) = mpsc::channel::<HostMsg>(1);
    effects::broker_effect(
        plugin_id,
        &Effect::OpenPage(hytte_plugin_proto::Page::PluginSelf),
        mount,
        &tx,
        &DatasourceRouter::default(),
    );
}

impl Service for PluginsService {
    type Handles = PluginHandles;

    fn start(self, _rt: &tokio::runtime::Handle) -> Self::Handles {
        let (clock_tx, clock_rx) = watch::channel(None);
        // Slot visibility seeds `false`: no sidebar is open at boot, and each
        // monitor's `install` re-asserts `false` as it wires up (#288).
        let (visibility_tx, visibility_rx) = watch::channel(false);
        // The right sidebar's own aggregate (#1160), seeded the same way: no
        // sidebar is open at boot, and the right one additionally has nothing
        // mounted on it until a plugin dials in.
        let (visibility_right_tx, visibility_right_rx) = watch::channel(false);
        // The page selections (#1427) seed empty: no drawer or dialog is open at
        // boot, and `install`'s page publisher re-asserts the same as it wires up.
        let (page_tx, page_rx) = watch::channel(pump::PanelSelections::default());
        // Accent seeds `None` (unresolved): `install` resolves `@accent_color`
        // on the GTK thread and publishes it once the display's CSS is up (#376).
        let (accent_tx, accent_rx) = watch::channel(None);
        // Audio spectrum seeds `None` (capture inactive): `install` pumps
        // `pipewire::audio_spectrum()` and the tap only runs once a subscriber
        // flips it on (#405).
        let (spectrum_tx, spectrum_rx) = watch::channel(None);
        // The three #484/#528 domain digests. Calendar seeds empty (no events),
        // now-playing the not-playing default, locked `false` (unlocked); `install`
        // pumps each from its service signal on the GTK thread.
        let (calendar_tx, calendar_rx) = watch::channel(Vec::new());
        let (now_playing_tx, now_playing_rx) = watch::channel(NowPlaying::default());
        let (locked_tx, locked_rx) = watch::channel(false);
        let (effects_tx, effects_rx) = mpsc::unbounded_channel();
        // Live runtime mirror (#423): the per-connection tasks write it, and the
        // tokio-side `Control` handler reads it via `plugin_states`. Publish this
        // (single, production) host's store so `Control` can reach it without a
        // handle to the `ListenerCtx`.
        let runtime: PluginRuntimeStore = Arc::new(Mutex::new(BTreeMap::new()));
        let _ = PLUGIN_RUNTIME.set(runtime.clone());
        // The datasource query router (#509): one per host, shared between the
        // tokio session tasks (provider register/unregister) and the GTK effect
        // broker (query/result routing).
        let datasource = DatasourceRouter::default();
        let handles = PluginHandles {
            sidebar_lead: Mutable::new(Vec::new()),
            sidebar_top: Mutable::new(Vec::new()),
            sidebar_bottom: Mutable::new(Vec::new()),
            sidebar_right_lead: Mutable::new(Vec::new()),
            sidebar_right_top: Mutable::new(Vec::new()),
            sidebar_right_bottom: Mutable::new(Vec::new()),
            bar_left: Mutable::new(Vec::new()),
            bar_center: Mutable::new(Vec::new()),
            bar_right: Mutable::new(Vec::new()),
            panels: Mutable::new(Vec::new()),
            active_panel_id: Mutable::new(None),
            drawer_panel_shown: Mutable::new(false),
            dialog_panel_id: Mutable::new(None),
            page_tx,
            clock_tx,
            visibility_tx,
            visibility_right_tx,
            accent_tx,
            spectrum_tx,
            calendar_tx,
            now_playing_tx,
            locked_tx,
            effects_rx: RefCell::new(Some(effects_rx)),
            datasource: datasource.clone(),
        };
        let ctx = ListenerCtx {
            sidebar_lead: handles.sidebar_lead.clone(),
            sidebar_top: handles.sidebar_top.clone(),
            sidebar_bottom: handles.sidebar_bottom.clone(),
            sidebar_right_lead: handles.sidebar_right_lead.clone(),
            sidebar_right_top: handles.sidebar_right_top.clone(),
            sidebar_right_bottom: handles.sidebar_right_bottom.clone(),
            bar_left: handles.bar_left.clone(),
            bar_center: handles.bar_center.clone(),
            bar_right: handles.bar_right.clone(),
            panels: handles.panels.clone(),
            clock_rx,
            visibility_rx,
            visibility_right_rx,
            page_rx,
            accent_rx,
            spectrum_rx,
            calendar_rx,
            now_playing_rx,
            locked_rx,
            live_ids: Arc::new(Mutex::new(HashSet::new())),
            effect_buckets: session::EffectBuckets::default(),
            runtime,
            effects_tx,
            datasource,
        };
        // Bounded (#1174): every way out of this closure is already reported
        // where it happens, and three of them are designed stand-downs rather
        // than a loop falling out from under itself — `XDG_RUNTIME_DIR` unset,
        // another instance holding the host lock, another instance already
        // listening on the socket (see `listener::listen`, which `warn!`s each
        // with the detail a generic supervisor line could not carry). The
        // remaining path is an `Err` this closure logs itself, right below. A
        // second `warn!` from the supervisor would only restate it.
        spawn_supervised_bounded("plugins", move || {
            let ctx = ctx.clone();
            async move {
                if let Err(e) = listener::listen(&ctx).await {
                    tracing::warn!(error = %e, "plugin host listener stopped");
                }
            }
        });
        handles
    }
}

/// Register the plugin host transport on an `App`.
#[must_use]
pub fn service() -> PluginsService {
    PluginsService
}

// ── GTK-side install: clock pump + effect broker ─────────────────────────────

/// Wire the GTK-main-thread halves of the transport: the clock→wire pump and
/// the (single, global) effect broker per sidebar mount. Call **once** from the
/// `App::run` body after services are registered — the reconcilers themselves
/// mount per-monitor via [`sidebar_lead_slot`] / [`sidebar_top_slot`] /
/// [`sidebar_bottom_slot`].
pub fn install() {
    // The GPU arm of the preem renderer (#893 stage B): register the `Scope`
    // shader pipeline with `hytte-ui` and install the context-failure hook that
    // drops every GL scope back to the CPU kit. Before anything can reconcile a
    // plugin tree, and free — no GL is touched until a surface realizes.
    preem_gl::install();

    // Clock state pump: project the live `clock::now()` into a GTK-free wire
    // `ClockState` and publish it on the watch channel the per-conn snapshot
    // tasks subscribe to. `clock::now()` replays its current value on subscribe,
    // so a plugin that dials in later still gets an initial snapshot.
    glib::MainContext::default().spawn_local(clock::now().for_each(|dt| {
        pump::set_clock(pump::to_clock_state(&dt));
        std::future::ready(())
    }));

    // Desktop accent (#376): resolve libadwaita's `@accent_color` once, now that
    // the display's CSS providers are up, and publish it so accent-subscribing
    // plugins can tint their `preem` widgets' default color to match the shell.
    // A failed resolve leaves `None`, so plugins keep the kit's hard-coded
    // default (no regression).
    pump::publish_accent(pump::resolve_accent_color());

    // Live re-tint (#396, #376 follow-up): re-resolve and re-publish whenever
    // the accent changes, or the light/dark scheme flips (`@accent_color` can
    // resolve to a different RGBA per scheme, so a scheme flip needs the same
    // re-resolve as an accent change). `publish_accent` just re-sends on the
    // existing `watch::Sender`; the per-conn accent tasks (and the SDK on the
    // plugin side) already treat a second `Accent` frame as latest-wins, so
    // nothing else changes. All three signals fire on the GTK main thread, same as
    // this `install()` call, so no thread hop is needed. `connect_notify_local`
    // (rather than a typed `connect_accent_color_notify`) sidesteps the same
    // v1_6-feature gap `resolve_accent_color` already works around.
    let style_manager = adw::StyleManager::default();
    style_manager.connect_notify_local(Some("accent-color"), |_, _| {
        pump::publish_accent(pump::resolve_accent_color());
    });
    style_manager.connect_dark_notify(|_| {
        pump::publish_accent(pump::resolve_accent_color());
    });
    // …and high contrast, which since #885 is not just about the accent:
    // `publish_accent` also drops the shell's memoized semantic role colors
    // (`@success_color`/`@warning_color`/`@error_color`, `preem_render`), and
    // libadwaita's HC stylesheet redefines exactly those. Without this the memo
    // outlives the stylesheet that produced it, so a status widget keeps the
    // pre-HC green for the rest of the session — a *sticky* miss rather than the
    // one-frame kind, which is what makes it worth a third listener.
    style_manager.connect_notify_local(Some("high-contrast"), |_, _| {
        pump::publish_accent(pump::resolve_accent_color());
    });

    // Preem animation (#883, #897) installs **nothing here**, deliberately.
    //
    // What used to sit on this line was one 20 Hz `glib::timeout_add_local` that
    // advanced every shell-side preem renderer (marquee scroll, phosphor decay,
    // needle physics, flip clocks, peak-hold fall) for the life of the process —
    // armed unconditionally, never broken, so a session with no plugins at all
    // still paid 20 timer wakeups a second. Since #897 the animation rides each
    // *mount's* GTK frame clock instead (`pump::Animator`, armed from
    // `region.rs`'s mapping passes), which runs it at the display's refresh
    // while something is moving and costs nothing at all when nothing is — and
    // nothing when the mount is unmapped either. There is no process-wide clock
    // left to install, which is the point.

    // Monitor-independent preem scope release (#921): forget a departed
    // plugin's renderer instances from a subscriber to the render mailboxes
    // themselves, rather than from a region's retain loop or a drawer child's
    // teardown — both of which are per-monitor widgets, while a scope
    // (`Scope::card` / `Scope::panel`, keyed without a connector) is not. With
    // every output unplugged there is no region left to observe the leave, so
    // before this the plugin's instances stayed resident for the session, and
    // an animating one kept the "still animating" predicate — the one every
    // mount's frame clock now parks on (#897) — true forever.
    //
    // Wired here because this is the one install path that
    // runs regardless of how many monitors exist (or whether any do). Not
    // `hytte::reactive::bind`: every `bind*` scopes its subscription to a
    // widget's life, which is precisely the monitor-shaped lifetime being fixed
    // — see [`pump::drive_scope_releaser`] for the full argument.
    pump::install_scope_releaser();

    // Page visibility (#1427): publish the page selections — the drawer's, gated
    // on a drawer actually showing a plugin page, and the dialog's — to the
    // per-conn page tasks whenever they settle on a new value. Subscribed to the
    // handles rather than hooked into their writers, so every close path reaches
    // it; see [`pump::drive_page_selections`]. Monitor-independent for the scope
    // releaser's reason, one line up.
    pump::install_page_publisher();

    // Audio spectrum pump (#405): project the live `pipewire::audio_spectrum()`
    // (a services `AudioSpectrum`, or `None` while the tap is inactive) onto the
    // GTK-free wire `AudioSpectrum` and publish it on the watch channel the
    // per-conn spectrum tasks subscribe to. The signal replays its current value
    // on subscribe, so this is up to date the moment a plugin dials in.
    glib::MainContext::default().spawn_local(pipewire::audio_spectrum().for_each(|spectrum| {
        pump::publish_spectrum(spectrum.map(pump::to_wire_spectrum));
        std::future::ready(())
    }));

    // Upcoming-calendar digest (#484): project the live `calendar::events()`
    // (the full month/upcoming window, sorted ascending) onto the next-5-in-24h
    // wire digest and publish it, capability-gated per-connection in `session`.
    // The signal replays its current value on subscribe, so a plugin dialing in
    // later still gets a seed.
    glib::MainContext::default().spawn_local(calendar::events().for_each(|events| {
        // Whole seconds, as chrono's `timestamp()` gave them (#1696): the
        // clock is past 1970, so jiff's `as_second` is the same floor.
        let now_unix = jiff::Timestamp::now().as_second();
        pump::set_calendar(pump::to_upcoming_events(&events, now_unix));
        std::future::ready(())
    }));

    // Now-playing digest (#528): project the mpris active player onto the
    // title/artist/playing wire digest and publish it.
    glib::MainContext::default().spawn_local(mpris::active_player().for_each(|player| {
        pump::publish_now_playing(pump::to_now_playing(player.as_ref()));
        std::future::ready(())
    }));

    // Session-locked hint (#484): mirror logind's `LockedHint` and publish it, so
    // session-state-subscribing plugins can fire a "first unlock" action or blank
    // sensitive content while locked. `logind::session_locked()` lazily starts its
    // own system-bus subscription; the signal replays its current value here.
    glib::MainContext::default().spawn_local(logind::session_locked().for_each(|locked| {
        pump::publish_locked(locked);
        std::future::ready(())
    }));

    // Focused output (#499 → #517): a plugin-driven drawer-open
    // (`Effect::OpenPage`) and the consent overlay (#487) route onto niri's
    // focused output via the shared `components::focused_output` cache (#496/#440)
    // — the host no longer keeps its own tracker (its base predated #496's merge).
    // `install` is idempotent (every consumer wires it from its own setup path),
    // so calling it here just guarantees the one subscription is up before any
    // plugin effect needs `current()`.
    crate::components::focused_output::install();

    // Effect broker: drain the non-lossy effect channel in arrival order.
    // Effects are one-shot, so — unlike the idempotent trees on the render
    // mailbox — they must never be coalesced away (#277); the reader tasks strip
    // them off each frame and queue them here. Draining on the GTK main thread
    // is exactly once per effect, regardless of how many monitors mirror the
    // tree (the mailbox fan-out never sees effects). Reconcilers render the
    // tree; they never touch effects.
    let (effects_rx, datasource) = registry::with(|r| {
        let handles = r
            .get::<PluginHandles>()
            .expect("plugins::service() not registered");
        (
            handles.effects_rx.borrow_mut().take(),
            handles.datasource.clone(),
        )
    });
    if let Some(mut effects_rx) = effects_rx {
        glib::MainContext::default().spawn_local(async move {
            while let Some(brokered) = effects_rx.recv().await {
                effects::broker_effect(
                    &brokered.plugin_id,
                    &brokered.effect,
                    brokered.mount,
                    &brokered.outbound,
                    &datasource,
                );
            }
        });
    }
}

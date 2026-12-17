//! GTK-side effect broker (#277 / #349 PR2 / #436 / #487).
//!
//! Drained on the GTK main thread from the non-lossy effect channel, this maps
//! one wire [`Effect`] onto a real host command. Capability enforcement happens
//! **upstream** in the connection reader ([`super::session::enforce_capabilities`]),
//! so an effect arriving here is always one the plugin was granted.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hytte::gtk::gio::prelude::CancellableExt;
use hytte::gtk::prelude::*;
use hytte::gtk::{self, gio, glib};
use hytte::services::{mpris, niri, notifications, pipewire, systemd};
use hytte_plugin_proto::{
    AudioAction, Effect, EffectOutcome, HostMsg, MediaAction, Mount, NiriAction, Page,
};
use tokio::sync::mpsc;

use crate::launch::Launch;

use super::datasource::DatasourceRouter;
use super::session::TokenBucket;

/// Map one wire [`Effect`] onto a real host command. Handles [`Effect::OpenPage`]
/// (→ the modal drawer for a built-in page or a bar chip's own page; → the
/// centered dialog overlay for a **sidebar** card's own page, #1010 — which is
/// why the broker takes the producing plugin's [`Mount`]),
/// [`Effect::Niri`] (→ niri's IPC actions), [`Effect::Media`]
/// (→ MPRIS transport on the active player), [`Effect::Audio`] (→ the default
/// sink's volume/mute), [`Effect::RaiseOsd`] (→ the transient OSD nudge, #236),
/// [`Effect::Notify`] (→ a local notification toast, #406), [`Effect::RunCommand`]
/// (→ a spawned `argv`, its outcome routed back as [`HostMsg::EffectResult`], #510 —
/// or, with `detached: true`, a program handed to the systemd user manager so it
/// outlives the shell, #953), [`Effect::RequestConsent`] (→ the interactive consent
/// overlay, #487), the two datasource legs (#509) and [`Effect::OpenUri`] (→ the
/// desktop's default handler for a host-validated `http`/`https`/`file` URI, its
/// outcome routed back like `RunCommand`'s, #1045).
///
/// The match is **exhaustive over the effect vocabulary** — there is no catch-all
/// (#648). The three compositor/media/audio variants were declared, cap-gated and
/// audited as `allowed` while this broker quietly dropped them into a
/// `warn!("unsupported in v1")`, which the plugin author never sees; the way that
/// class of gap stops recurring is for a new [`Effect`] variant to be a compile
/// error here, exactly as it already is in [`effect_kind`] and
/// [`Effect::required_capability`](hytte_plugin_proto::Effect::required_capability).
///
/// Capability enforcement happens
/// **upstream** of here, per connection: [`super::session::enforce_capabilities`]
/// drops any effect whose [`Capability`](hytte_plugin_proto::Capability) the plugin
/// didn't declare before it ever reaches this broker (#436), so an effect arriving
/// here is always one the plugin was granted. Every effect reaching the broker is
/// appended to the persisted audit log ([`record_audit`], #510); the two drop sites
/// in [`super::session`] record the dropped ones.
///
/// `outbound` is the producing connection's host→plugin channel, used by the
/// **two-way** effects to route a reply back to this plugin: the human's decision
/// for [`Effect::RequestConsent`] as a [`HostMsg::ConsentDecision`] (#487), the
/// command outcome for [`Effect::RunCommand`] as a [`HostMsg::EffectResult`] (#510),
/// and the launch-or-refusal verdict for [`Effect::OpenUri`] as the same
/// [`HostMsg::EffectResult`] (#1045). The one-way effects ignore it.
///
/// `datasource` is the host's cross-connection [`DatasourceRouter`] (#509): unlike
/// the two-way effects above (whose reply routes back to the *same* connection via
/// `outbound`), a datasource query routes to a **different** connection (the
/// provider) and its result back again, so the broker hands those two effects to
/// the router rather than answering on `outbound`.
///
/// Pulled out of [`broker_effect`] itself only to keep that function under
/// clippy's line cap; the logic and its rationale live here.
///
/// A detached launch's audit line has to name the unit it started (#953 M1) —
/// that is what makes the line reconcilable against `systemctl --user
/// list-units 'trollshell-launch-*'`. The name isn't final until the host
/// allocates its uniquifier (M2), so it is allocated *here*, before the audit
/// record, and the finished string is handed to the launcher unchanged: the
/// line and the unit systemd actually starts are then the same string by
/// construction, not by two matching `format!` calls.
///
/// `is_valid_plugin_id` is checked here too (#964 item 2), not only later
/// inside `start_detached` — so a plugin id that can't be a unit-name segment
/// never gets a phantom `unit=`/`slice=` logged for a unit that is never
/// actually asked of systemd. Without this, `start_detached`'s own guard
/// still takes the direct-spawn fallback correctly, but the audit line would
/// already have claimed a unit that doesn't exist — the same shape of defect
/// M1 was filed for, just on the rejected-id path (see the second-pass review
/// on #960).
///
/// For a rejected id this returns `None`. [`broker_effect`]'s `RunCommand`
/// match arm still has to hand [`launch_detached`] *some* `String` (its
/// signature isn't `Option`), so it recomputes one via the same call on the
/// `None` arm — but since the review on this PR (#964 M-2), that recomputed
/// name is deliberately named nowhere an operator would read it: not in the
/// audit line (this function already prevented that) and not in the
/// `tracing::info!` line either. `start_detached`'s own `is_valid_plugin_id`
/// guard means it is never asked of systemd regardless.
fn detached_launch_unit_for_audit(plugin_id: &str, effect: &Effect) -> Option<String> {
    match effect {
        Effect::RunCommand { id, detached, .. }
            if *detached && systemd::is_valid_plugin_id(plugin_id) =>
        {
            Some(allocate_launch_unit(plugin_id, *id))
        }
        _ => None,
    }
}

pub(super) fn broker_effect(
    plugin_id: &str,
    effect: &Effect,
    mount: Mount,
    outbound: &mpsc::Sender<HostMsg>,
    datasource: &DatasourceRouter,
) {
    // #1165 item 8: the detached-launch budget, checked FIRST — before the unit
    // name is allocated and before the audit line is written, so a refused
    // launch never names a unit nobody started (the #964 M-2 defect, applied to
    // the new refusal path).
    if over_launch_budget(plugin_id, effect, outbound) {
        return;
    }
    // #953 M1 / #964 item 2: allocated *here*, before the audit record, and
    // handed to the launcher unchanged — see `detached_launch_unit_for_audit`'s
    // doc for why, and for the rejected-id case.
    let mut detached_unit = detached_launch_unit_for_audit(plugin_id, effect);
    // Every effect reaching the broker cleared capability enforcement + the rate
    // cap upstream (`session`), so it is an `Allowed` decision in the persisted
    // audit log (#510); the dropped ones are recorded at their `session` drop sites.
    record_audit(
        plugin_id,
        effect,
        AuditDecision::Allowed,
        detached_unit.as_deref(),
    );
    match effect {
        Effect::OpenPage(page) => {
            // #499/#517: open the drawer on niri's focused output, not an
            // arbitrary one. `preferred = None` let `open_on_focused` pick any
            // mounted drawer; passing the focused connector routes it to the screen
            // the user is on (the consent overlay wants the same routing). Sourced
            // from the shared `components::focused_output` cache (#496/#440).
            //
            // Since #1010 the *plugin's own* page additionally routes on the
            // producing plugin's `mount`: a sidebar card's page opens in the
            // centered dialog overlay, a bar chip's keeps the drawer. Built-in
            // pages are untouched — they hang off the bar and that placement is
            // right.
            //
            // Since #1252 a bar chip's page no longer goes straight to the
            // focused output: `open_own_page_in_drawer` first asks whether one
            // of this plugin's chips was just clicked, and if so opens the page
            // under that chip, on that chip's monitor. Since #1413 the other two
            // surfaces ask the same question: a built-in page a chip opens
            // hangs under that chip too, and a sidebar card's dialog opens on
            // the monitor the card was clicked on. `focused` is what each of
            // them falls back to when no click is behind the page.
            let focused = crate::components::focused_output::current();
            broker_open_page_with(
                plugin_id,
                *page,
                mount,
                focused.as_deref(),
                open_own_page_in_drawer,
                crate::overlays::dialog::open_on_focused,
            );
        }
        Effect::Niri(action) => {
            // #648: the compositor leg, onto niri's existing fire-and-forget IPC
            // commands — the `Effect` → `do_thing` mapping the frontend-B spec
            // sprinted at. Reaching here means the plugin holds
            // `Capability::Niri`. Both actions address niri's own object ids; a
            // plugin that guesses one wrong gets niri's own no-op, so the host
            // does not second-guess the id (it has no cheaper truth than niri).
            tracing::info!(plugin = %plugin_id, ?action, "plugin effect: Niri");
            match *action {
                NiriAction::FocusWorkspace { id } => niri::focus_workspace(id),
                NiriAction::FocusWindow { id } => niri::focus_window(id),
            }
        }
        Effect::Media(action) => {
            // #648: the transport leg. The wire action carries no player — the
            // vocabulary is deliberately player-agnostic — so the host resolves
            // the target, and resolves it the same way the bar chip does.
            // Reaching here means the plugin holds `Capability::Media`.
            broker_media(plugin_id, *action);
        }
        Effect::Audio(action) => {
            // #648: the audio leg, onto the *default sink* (the same target the
            // volume chip drives), never a plugin-named device: the wire action
            // names no sink, and picking one for the plugin would be host policy
            // invented out of nothing. Reaching here means the plugin holds
            // `Capability::Audio`.
            broker_audio(plugin_id, *action);
        }
        Effect::RaiseOsd { title, body, icon } => {
            tracing::info!(plugin = %plugin_id, title = %title, "plugin effect: RaiseOsd");
            crate::overlays::osd::nudge(title, body, icon.as_deref());
        }
        Effect::Notify { summary, body } => {
            // trollshell owns `org.freedesktop.Notifications`, so a plugin toast
            // is injected through the shell's own local-post path (#227) rather
            // than a D-Bus round-trip — same rendering as an external `Notify`
            // (history, DND gating, rate-limiting). Attributed to the plugin id
            // as the app name. `Normal` urgency: a plugin alert is informational,
            // not error-scope, so DND may hold it (see `post_local`'s docs).
            tracing::info!(plugin = %plugin_id, summary = %summary, "plugin effect: Notify");
            notifications::post_local(plugin_id, summary, body, notifications::Urgency::Normal);
        }
        Effect::RequestConsent {
            request_id,
            agent,
            datasource,
            scope,
            detail,
            choices,
        } => {
            // #487 phase 1b: raise the interactive consent overlay on the focused
            // output and route the human's decision back to THIS plugin as
            // `HostMsg::ConsentDecision`. Reaching here means the plugin holds
            // `Capability::Consent` (`enforce_capabilities` drops the effect
            // otherwise), so the `ConsentDecision` reply only ever goes to a
            // connection that can decode it — the #305 opt-in gate, enforced
            // upstream.
            // `choices` (#947 P3) selects the card; the overlay owns what it
            // draws and what silence sends (nothing, on either card since
            // #1542 item 5), so the broker stays a pass-through and learns no
            // policy.
            tracing::info!(plugin = %plugin_id, %agent, %datasource, ?choices, "plugin effect: RequestConsent");
            crate::overlays::consent::request(
                *request_id,
                agent,
                datasource,
                scope,
                detail,
                *choices,
                outbound.clone(),
            );
        }
        Effect::RunCommand { id, argv, detached } => {
            // #510: spawn the granted `argv` on the tokio runtime and route the
            // outcome back to THIS plugin as `HostMsg::EffectResult` keyed by
            // `id`. Reaching here means the plugin holds `Capability::RunCommand`
            // (`enforce_capabilities` drops it otherwise) — the highest-trust cap
            // in the vocabulary, so the host runs exactly what the manifest allows.
            //
            // #953 splits it in two. The attached mode is #510's: run to
            // completion under `RUN_COMMAND_TIMEOUT`, `kill_on_drop`, exit status
            // back. The detached mode bypasses *both* — no `output()`, no
            // timeout, no kill — and hands the program to the systemd user
            // manager so it outlives a `trollshell.service` restart.
            if *detached {
                dispatch_detached_run_command(plugin_id, *id, argv, outbound, detached_unit.take());
            } else {
                tracing::info!(plugin = %plugin_id, id = *id, argc = argv.len(), "plugin effect: RunCommand");
                run_command(plugin_id, *id, argv.clone(), outbound.clone());
            }
        }
        Effect::DatasourceQuery {
            request_id,
            provider,
            scope,
            params,
        } => {
            // #509: host-routed to the providing connection. Reaching here means the
            // plugin holds `Capability::DatasourceQuery` (`enforce_capabilities`
            // drops it otherwise). The router validates a provider is connected +
            // serves the scope, parks the requester keyed by a host correlation, and
            // forwards the query; a missing provider / denied scope / 10 s timeout
            // synthesizes a `Failed` result back to `outbound`, so the requester
            // never hangs.
            tracing::info!(plugin = %plugin_id, %provider, %scope, request_id = *request_id, "plugin effect: DatasourceQuery");
            datasource.route_query(
                plugin_id.to_owned(),
                *request_id,
                provider.clone(),
                scope.clone(),
                params.clone(),
                outbound.clone(),
            );
        }
        Effect::DatasourceResult {
            request_id,
            outcome,
        } => {
            // #509: a provider's answer, keyed by the opaque host correlation the
            // host forwarded (echoed verbatim here, NOT the requester's token).
            // Reaching here means the plugin holds `Capability::DatasourceProvider`.
            // The router maps the correlation back to the parked requester and its
            // original `request_id`; an unknown/expired correlation is dropped, and
            // (#553) so is one echoed by any plugin other than the provider the query
            // was routed to — `plugin_id` is that identity check.
            tracing::info!(plugin = %plugin_id, request_id = *request_id, "plugin effect: DatasourceResult");
            datasource.deliver_result(*request_id, plugin_id.to_owned(), outcome.clone());
        }
        Effect::OpenUri { id, uri } => {
            // #1045: hand the URI to the desktop's default handler, the same
            // call the shell's own screenshot/recording toasts use. Reaching
            // here means the plugin holds `Capability::OpenUri` — a narrower
            // grant than `RunCommand`, which is the whole point of the variant:
            // #963's agents card could show a URL but not open it without
            // asking for arbitrary argv execution.
            //
            // Unlike `RunCommand` this is not offloaded to the tokio runtime:
            // it is a GLib call and must start on the GTK main thread, which is
            // exactly where the broker (and `main.rs`'s own Open actions) are.
            // But nothing here *waits* — the `_async` entry point returns as
            // soon as the request is in flight and answers on a callback, so a
            // plugin-supplied URI can never hold the main loop (the sync
            // sibling does blocking content-type I/O on it). The reply then
            // hops to the runtime as before.
            broker_open_uri(plugin_id, *id, uri, outbound);
        }
    }
}

/// The `Some`/`None` split on [`detached_launch_unit_for_audit`]'s result, for
/// a detached [`Effect::RunCommand`] (#953). Pulled out of [`broker_effect`]
/// itself only to keep that function under clippy's line cap; the logic and
/// its rationale live here (mirrors why [`detached_launch_unit_for_audit`]
/// itself is a separate function).
///
/// `detached_unit` is `Some` exactly when the id is unit-name safe — the
/// audit line and the `--unit=` are guaranteed to be one string on that arm.
/// For a rejected id it is `None`, and the `None` arm below DOES fire (#964
/// M-2 review: it did not before that fix, and a comment here used to claim
/// it couldn't) — [`launch_detached`]'s signature takes an owned `String`,
/// not an `Option`, so *something* has to be recomputed to hand it. That
/// recompute is written rather than an `expect`/panic because a panic here
/// runs on the GTK main thread and would take the whole shell down; the worst
/// it can do, now, is name a unit to nobody at all — not the audit line
/// (already true before the M-2 fix) and, as of that fix, not this tracing
/// line either (`plugins::tests::rejected_plugin_id_records_no_phantom_unit`
/// installs a real `tracing_subscriber` and reads the formatted line back to
/// pin that — see the second-pass #964 review: an earlier version pinned a
/// hand-mirrored capture cell instead, which could drift from the macro it
/// stood in for). `start_detached`'s own `is_valid_plugin_id` guard means the
/// recomputed unit is never asked of systemd regardless.
fn dispatch_detached_run_command(
    plugin_id: &str,
    id: u64,
    argv: &[String],
    outbound: &mpsc::Sender<HostMsg>,
    detached_unit: Option<String>,
) {
    if let Some(unit) = detached_unit {
        tracing::info!(plugin = %plugin_id, id, argc = argv.len(), unit = %unit, "plugin effect: RunCommand (detached launch)");
        launch_detached(plugin_id, id, unit, argv.to_vec(), outbound.clone());
    } else {
        tracing::info!(
            plugin = %plugin_id, id, argc = argv.len(),
            "plugin effect: RunCommand (detached launch; id is not unit-name \
             safe, direct-spawn fallback)",
        );
        launch_detached(
            plugin_id,
            id,
            allocate_launch_unit(plugin_id, id),
            argv.to_vec(),
            outbound.clone(),
        );
    }
}

// ── Media / audio legs (#648) ────────────────────────────────────────────────

/// Send one wire [`MediaAction`] to the MPRIS player the shell currently treats
/// as active (#648).
///
/// The target is [`mpris::active_bus_name`] — a live manual pin if the user made
/// one, else the Playing > Paused > first heuristic — so a plugin's transport
/// action and a click on the bar chip's own buttons always drive the same
/// player. With **no** player tracked there is nothing to address: the action is
/// skipped with a `warn`, never silently. It is a fire-and-forget effect (no
/// `EffectResult` leg in the vocabulary), so the host log is the only signal
/// there is — which is precisely why it has to be a loud one.
fn broker_media(plugin_id: &str, action: MediaAction) {
    let Some(bus) = mpris::active_bus_name() else {
        tracing::warn!(
            plugin = %plugin_id, ?action,
            "plugin effect: Media with no active player; skipped",
        );
        return;
    };
    tracing::info!(plugin = %plugin_id, ?action, player = %bus, "plugin effect: Media");
    match action {
        MediaAction::PlayPause => mpris::play_pause(&bus),
        MediaAction::Next => mpris::next(&bus),
        MediaAction::Previous => mpris::previous(&bus),
    }
}

/// Apply one wire [`AudioAction`] to the default sink (#648). `SetVolume` is
/// bounds-checked through [`clamp_volume`] before it reaches the audio service;
/// `ToggleMute` needs no argument validation.
fn broker_audio(plugin_id: &str, action: AudioAction) {
    match action {
        AudioAction::SetVolume(requested) => {
            let Some(linear) = clamp_volume(requested) else {
                tracing::warn!(
                    plugin = %plugin_id, requested,
                    "plugin effect: Audio SetVolume with a non-finite level; skipped",
                );
                return;
            };
            if !(MIN_VOLUME..=MAX_VOLUME).contains(&requested) {
                tracing::warn!(
                    plugin = %plugin_id, requested, applied = linear,
                    "plugin effect: Audio SetVolume outside the wire-documented range; clamped",
                );
            }
            tracing::info!(plugin = %plugin_id, linear, "plugin effect: Audio SetVolume");
            pipewire::set_volume(linear);
        }
        AudioAction::ToggleMute => {
            tracing::info!(plugin = %plugin_id, "plugin effect: Audio ToggleMute");
            pipewire::toggle_mute();
        }
    }
}

/// The wire-documented bounds of [`AudioAction::SetVolume`] ("`0.0..=1.0`").
const MIN_VOLUME: f64 = 0.0;
/// The top of that range, and the shell's one volume ceiling for a level it
/// *steps* to: `widgets::volume`'s scroll stops here too, rather than at a
/// second copy of the number (a chip that could scroll past what a plugin is
/// allowed to set, and past where the drawer's slider tops out, had no bound
/// at all before).
pub(crate) const MAX_VOLUME: f64 = 1.0;

/// Bounds-check a plugin-requested linear volume (#648). Pure, so the host's
/// policy on a hostile or buggy level is unit-testable without an audio daemon.
///
/// The host is the chokepoint between an arbitrary same-user process and the
/// default sink, and the `f64` off the wire can be anything. The audio service
/// writes it through as a per-channel **linear gain** in the SPA pod without
/// re-checking it, so this is where it gets checked: a level outside the
/// documented `0.0..=1.0` is **clamped** (the plugin asked for "as loud as
/// possible" and gets exactly that, not a 5× blast), and a non-finite one is
/// **rejected** — `NaN`/`inf` has no defensible clamp and nothing sane to send.
fn clamp_volume(requested: f64) -> Option<f64> {
    requested
        .is_finite()
        .then(|| requested.clamp(MIN_VOLUME, MAX_VOLUME))
}

/// Map a wire [`Page`] onto the host's `modal::Page`, reading the runtime Stats
/// layout (#508) for the one page that isn't 1:1. Thin wrapper over the pure
/// [`map_page_for_layout`] so the layout-independent arms stay unit-testable
/// without touching the env.
pub(super) fn map_page(page: Page) -> crate::modal::Page {
    map_page_for_layout(page, crate::panels::stats::stats_layout())
}

/// Pure core of [`map_page`]: map a wire [`Page`] onto the host's `modal::Page`
/// for a given [`crate::panels::stats::StatsLayout`]. The two enums mirror each
/// other 1:1 except `Stats`: the wire protocol only ever had a single `Stats`
/// page, so in the `split` layout (#508, which resurrects #307's five
/// per-resource pages) it lands on the CPU flyout (`StatsCpu`, the primary
/// stats page), the same approximation #307 made; in `combined`/`multicolumn`
/// it's an exact `Stats` match. Written exhaustively so a page added to either
/// side breaks the build here rather than silently mis-routing.
pub(super) fn map_page_for_layout(
    page: Page,
    layout: crate::panels::stats::StatsLayout,
) -> crate::modal::Page {
    use crate::modal::Page as M;
    use crate::panels::stats::StatsLayout;
    match page {
        Page::Media => M::Media,
        Page::Network => M::Network,
        Page::Vpn => M::Vpn,
        Page::Connections => M::Connections,
        Page::Bluetooth => M::Bluetooth,
        Page::Stats => match layout {
            StatsLayout::Split => M::StatsCpu,
            StatsLayout::Combined | StatsLayout::Multicolumn => M::Stats,
        },
        Page::Audio => M::Audio,
        Page::Power => M::Power,
        Page::PowerMenu => M::PowerMenu,
        Page::Notifications => M::Notifications,
        Page::Appearance => M::Appearance,
        Page::Displays => M::Displays,
        Page::Clipboard => M::Clipboard,
        Page::Calendar => M::Calendar,
        Page::Settings => M::Settings,
        // `PluginSelf` (#349 PR2) has no built-in `modal::Page`: it is
        // intercepted by `resolve_open_page` in the broker and routed to the
        // requesting plugin's own panel, so it never reaches `map_page`. The
        // arm documents the split and keeps the match exhaustive over wire
        // `Page` (a page added to either side still breaks the build here).
        Page::PluginSelf => unreachable!(
            "PluginSelf is intercepted by resolve_open_page and never mapped to a modal::Page",
        ),
    }
}

/// The host action a wire [`Effect::OpenPage`] resolves to (#349 PR2). Split out
/// as a **pure** function so the [`Page::PluginSelf`] interception — which has no
/// `modal::Page` counterpart — is unit-testable without GTK, the way [`map_page`]
/// is. The broker ([`broker_effect`]) calls this, then dispatches: a built-in
/// page opens by `modal::Page`; `PluginSelf` opens the requesting plugin's own
/// panel (keyed by the effect's plugin id, which the broker already carries).
pub(super) enum PageAction {
    OpenBuiltin(crate::modal::Page),
    OpenPluginSelf,
}

pub(super) fn resolve_open_page(page: Page) -> PageAction {
    match page {
        Page::PluginSelf => PageAction::OpenPluginSelf,
        other => PageAction::OpenBuiltin(map_page(other)),
    }
}

/// Which shell surface a plugin's **own** page opens on (#1010 §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PageSurface {
    /// The per-monitor drawer that hangs off the bar (`modal.rs`) — the v1
    /// behaviour, kept for bar chips.
    Drawer,
    /// The centered dialog overlay (`crate::overlays::dialog`), on the output
    /// the card was clicked on, else the focused one (#1413).
    Dialog,
}

/// Which surface a plugin's own page opens on. Bar chips hang off the bar, so
/// their page belongs in the drawer beneath it; sidebar cards do not, and a
/// drawer opening top-right for a card the user clicked bottom-left reads as the
/// wrong surface (#1010 — Mara live-verifying #963, twice: *"its very weird the
/// panel opens in the top right after clicking bottom left"*).
///
/// A **total function over [`Mount`]**, matched variant by variant rather than
/// through [`Mount::is_bar`], so a tenth mount is a compile error here and
/// whoever adds it has to decide which surface its pages open on rather than
/// silently inheriting one. Both sidebar families answer `Dialog`: the spec
/// (revision 2, written before #1158 landed) enumerates six mounts, and the
/// three `SidebarRight*` ones it does not name are sidebar cards by every
/// argument it makes for the left three.
pub(super) const fn page_surface(mount: Mount) -> PageSurface {
    match mount {
        Mount::SidebarLead
        | Mount::SidebarTop
        | Mount::SidebarBottom
        | Mount::SidebarRightLead
        | Mount::SidebarRightTop
        | Mount::SidebarRightBottom => PageSurface::Dialog,
        Mount::BarLeft | Mount::BarCenter | Mount::BarRight => PageSurface::Drawer,
    }
}

/// [`broker_effect`]'s `OpenPage` arm, with the two plugin-page openers injected
/// — the seam a hermetic test drives, so the routing rule can be pinned without
/// a drawer, a layer surface or a registry (the [`broker_open_uri_with`] shape,
/// #1045).
///
/// The built-in arm is deliberately *not* injected: it goes to
/// [`open_builtin_page`], whose openers are `modal`'s own and are driven end to
/// end by `modal`'s drawer tests, and which is a no-op with no drawers mounted,
/// which is what a hermetic test thread has.
///
/// The dialog arm takes the plugin's **click origin** here, before the injected
/// opener, so the opener is handed the output the page belongs on rather than
/// asked to find it (#1413): the output the card was clicked on when a click
/// that may place the page is behind it (see [`take_click_origin`]), else
/// `focused` exactly as before. The dialog is centred on whichever output that
/// is, so the output is all a click changes about it.
fn broker_open_page_with(
    plugin_id: &str,
    page: Page,
    mount: Mount,
    focused: Option<&str>,
    open_drawer: impl FnOnce(Option<&str>, &str),
    open_dialog: impl FnOnce(Option<&str>, &str, Mount),
) {
    match resolve_open_page(page) {
        PageAction::OpenBuiltin(target) => {
            tracing::info!(plugin = %plugin_id, ?target, "plugin effect: OpenPage");
            open_builtin_page(focused, plugin_id, target);
        }
        PageAction::OpenPluginSelf => match page_surface(mount) {
            PageSurface::Drawer => {
                tracing::info!(
                    plugin = %plugin_id,
                    ?mount,
                    "plugin effect: OpenPage(PluginSelf) → drawer",
                );
                open_drawer(focused, plugin_id);
            }
            PageSurface::Dialog => {
                let click = take_click_origin(plugin_id, Instant::now());
                let output = page_output(clicked_output(click.as_ref()), focused);
                tracing::info!(
                    plugin = %plugin_id,
                    ?mount,
                    ?output,
                    clicked = click.is_some(),
                    "plugin effect: OpenPage(PluginSelf) → dialog",
                );
                open_dialog(output, plugin_id, mount);
            }
        },
    }
}

// ── Click origin: a page a click opens follows the click (#1252, #1413) ─────

/// How long after a click on one of a plugin's chips the page that plugin opens
/// still counts as *opened from that chip* (#1252).
///
/// The click and the page are two ends of a round trip — the host sends the
/// plugin `HostMsg::Event`, the plugin's `update` answers with
/// `Effect::OpenPage(Page::PluginSelf)` — so the effect cannot carry the chip
/// and the host has to pair the two by time. A live round trip is a few
/// milliseconds; two seconds is generous for a plugin whose `update` is slow
/// and still short enough that a page a plugin opens *on its own schedule* a
/// while later (a timer, a notification) is not mistaken for a click's and
/// dragged under a chip nobody just pressed.
pub(crate) const CLICK_ORIGIN_WINDOW: Duration = Duration::from_secs(2);

/// The chip one plugin was last clicked on, where, and when (#1252).
struct ClickOrigin {
    /// The clicked widget — the exact `gtk::Button` when the host saw the press
    /// land on one, else the plugin's whole card root — held weakly, so a bar
    /// torn down by a hot-plug is not kept alive by a click nobody followed up.
    widget: glib::WeakRef<gtk::Widget>,
    /// The output the click was on, by connector — the clicked region's own,
    /// the value its events already carry as `HostMsg::Event::output` (#1050).
    /// `None` on a monitor GDK reports no connector for (#1413).
    output: Option<String>,
    /// When the click happened.
    at: Instant,
}

/// A click that may place the page it provoked, handed over by
/// [`take_click_origin`] (#1252, #1413).
#[derive(Debug, PartialEq)]
pub(super) struct Click {
    /// The clicked widget, alive and rooted: what a drawer page anchors under.
    pub(super) widget: gtk::Widget,
    /// The output the click was on, by connector: the monitor a page with no
    /// chip to hang off — the sidebar card's dialog — opens on.
    pub(super) output: Option<String>,
}

thread_local! {
    /// The last click origin per plugin id (#1252). Written by every mounted
    /// card's event callback (`region::reconcile_region`), consumed by every
    /// route that places a page on it — the three arms of
    /// [`broker_open_page_with`] (#1413). GTK-main-thread only, like both of
    /// those. One entry per plugin id, overwritten per click and removed when
    /// taken, so it is bounded by the number of plugins that have ever been
    /// clicked and never holds a widget strongly.
    static CLICK_ORIGINS: RefCell<HashMap<String, ClickOrigin>> = RefCell::new(HashMap::new());
}

/// Record that `plugin_id`'s card or chip was clicked on `widget`, on the output
/// named `output`, at `at` (#1252). Called from the card's event callback on
/// every `Click`; the latest click wins.
///
/// Recorded for **every** mount, because the callback that records it is shared
/// by every region: a bar chip's click places the drawer page it opens under
/// that chip, and since #1413 a sidebar card's click places the dialog it opens
/// on that card's output. An unconsumed entry simply ages out of
/// [`CLICK_ORIGIN_WINDOW`].
pub(crate) fn note_click_origin(
    plugin_id: &str,
    widget: &gtk::Widget,
    output: Option<&str>,
    at: Instant,
) {
    CLICK_ORIGINS.with(|origins| {
        origins.borrow_mut().insert(
            plugin_id.to_owned(),
            ClickOrigin {
                widget: widget.downgrade(),
                output: output.map(str::to_owned),
                at,
            },
        );
    });
}

/// Take `plugin_id`'s click origin if a page opened `now` should follow it
/// (#1252): the click is at most [`CLICK_ORIGIN_WINDOW`] old and its widget is
/// still alive **and** rooted in a window — see [`anchors_to_click`].
///
/// Removes the entry whatever the answer, so one click places at most one page:
/// a second `OpenPage` a moment later (a plugin that emits the effect twice, or
/// opens its page again on a timer) takes the unplaced route rather than
/// re-using a chip press that has already been answered.
///
/// The rooted check guards the output as well as the anchor (#1413): a card a
/// hot-plug has torn down since its click names a monitor that may be gone.
pub(super) fn take_click_origin(plugin_id: &str, now: Instant) -> Option<Click> {
    let origin = CLICK_ORIGINS.with(|origins| origins.borrow_mut().remove(plugin_id))?;
    let widget = origin.widget.upgrade();
    let rooted = widget.as_ref().is_some_and(|w| w.root().is_some());
    let widget = anchors_to_click(now.saturating_duration_since(origin.at), rooted)
        .then_some(widget)
        .flatten()?;
    Some(Click {
        widget,
        output: origin.output,
    })
}

/// Whether a page may follow a click that is `age` old and whose widget is
/// (`rooted`) or is not still on a live surface — the pure half of
/// [`take_click_origin`] (#1252).
///
/// Both conditions, not either: a fresh click on a chip whose bar a hot-plug has
/// just torn down has nothing to measure, and a still-mounted chip clicked
/// minutes ago did not cause this page. The window is inclusive, so a round trip
/// of exactly [`CLICK_ORIGIN_WINDOW`] still anchors.
pub(super) fn anchors_to_click(age: Duration, rooted: bool) -> bool {
    rooted && age <= CLICK_ORIGIN_WINDOW
}

/// The output a click placed, if any: `click`'s own, when there is a click and
/// its region knew its connector.
fn clicked_output(click: Option<&Click>) -> Option<&str> {
    click.and_then(|click| click.output.as_deref())
}

/// The output a page opens on (#1413): the one it was clicked on (`clicked`,
/// from [`clicked_output`]), else `focused` — niri's focused output, which is
/// what a page opened from a keybind or on a plugin's own schedule has always
/// used and still does.
///
/// The clicked output wins over the focused one because the click is the
/// fresher fact: niri moves its focus to the output a click lands on, but the
/// shell learns that over IPC, and the plugin round trip that produces the
/// page can beat it — and a compositor that does not move focus on a click at
/// all leaves the focused output on another screen for good.
pub(super) fn page_output<'a>(
    clicked: Option<&'a str>,
    focused: Option<&'a str>,
) -> Option<&'a str> {
    clicked.or(focused)
}

/// The drawer arm of a plugin's own page (#1252), i.e. what
/// [`broker_open_page_with`] runs for a **bar**-mounted plugin's
/// `OpenPage(PluginSelf)`: anchored under the chip that was just clicked when
/// there is one, else the pre-#1252 unanchored open on the focused output.
///
/// Three routes, in order:
///
/// 1. **Anchored** — [`crate::modal::toggle_plugin_under`], the native chip's
///    own toggle, on the drawer of the bar the clicked chip lives in.
/// 2. **Already open** — [`crate::modal::reshow_plugin_if_open`]: the page is
///    up on some drawer and asked for again with no chip click behind it (a
///    button *inside* the page navigating it), so it stays where it is, under
///    the chip it was opened from. Without this the third route re-placed the
///    card flush in the corner (#1252 review, MEDIUM).
/// 3. **Unanchored** — [`crate::modal::open_plugin_on_focused`], exactly the
///    pre-#1252 behaviour: the focused output, flush with the bar's trailing
///    edge. Also where a click lands whose chip is on no drawer's bar any more —
///    on the click's own output, by [`page_output`]'s rule, since #1413.
fn open_own_page_in_drawer(focused: Option<&str>, plugin_id: &str) {
    let click = take_click_origin(plugin_id, Instant::now());
    if let Some(click) = &click
        && crate::modal::toggle_plugin_under(&click.widget, plugin_id)
    {
        tracing::debug!(plugin = %plugin_id, "plugin page anchored under the clicked chip (#1252)");
        return;
    }
    if crate::modal::reshow_plugin_if_open(plugin_id) {
        tracing::debug!(plugin = %plugin_id, "plugin page already open; re-shown in place (#1252)");
        return;
    }
    crate::modal::open_plugin_on_focused(
        page_output(clicked_output(click.as_ref()), focused),
        plugin_id,
    );
}

/// The built-in arm (#1413), i.e. what [`broker_open_page_with`] runs for a
/// plugin's `OpenPage(<built-in page>)` — Audio, the power menu, … — from any
/// mount: under the chip that was just clicked when there is one, the way a
/// native chip's own `modal::toggle(monitor, page, &chip)` opens it, else
/// exactly the pre-#1413 route.
///
/// Two routes, in order:
///
/// 1. **Anchored** — [`crate::modal::toggle_builtin_under`]: the drawer of the
///    bar the clicked chip lives in (not niri's focused output), the card
///    centred under the chip, and a second click on it with the page open
///    retracts. That is a native chip's `toggle`, arm for arm — and
///    [`crate::modal::toggle_plugin_under`]'s, since the two share one body.
///    One consequence worth knowing: a built-in page is shared with its native
///    chip, so with Audio open from the native volume chip a plugin chip asking
///    for Audio closes it, exactly as a second click on the native chip would.
/// 2. **Unanchored** — [`crate::modal::open_on_focused`], the pre-#1413 route:
///    flush with the bar's trailing edge, on the clicked output when a click is
///    behind the page but its widget is on no drawer's bar (a **sidebar** card
///    opening a built-in page — the drawer hangs off the bar, not the card, so
///    there is nothing to centre under, only a monitor to pick), else on niri's
///    focused output. A keybind, a timer or a page's own button has no click
///    origin and lands here exactly as before.
///
/// What this arm deliberately has **no** equivalent of is the plugin arm's
/// "already open → re-show in place" route: a built-in page asked for with no
/// click behind it re-opens through `open_on_focused` as it always has, which
/// is also what the `open-page` keybind does to it.
fn open_builtin_page(focused: Option<&str>, plugin_id: &str, page: crate::modal::Page) {
    let click = take_click_origin(plugin_id, Instant::now());
    if let Some(click) = &click
        && crate::modal::toggle_builtin_under(&click.widget, page)
    {
        tracing::debug!(plugin = %plugin_id, ?page, "built-in page anchored under the clicked chip (#1413)");
        return;
    }
    crate::modal::open_on_focused(page_output(clicked_output(click.as_ref()), focused), page);
}

/// Broker `Effect::OpenPage(page)` for `plugin_id` mounted at `mount`, exactly
/// as the effect drain does for a live plugin — any wire page, built-ins
/// included (#1413). The general twin of `plugins::broker_own_page_for_test`,
/// reachable from `modal`'s drawer tests for the same reason: the drawer they
/// observe is private to `modal`, and going through [`broker_effect`] itself is
/// what pins the broker's own choice of opener rather than a function it might
/// stop calling.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) fn broker_page_for_test(plugin_id: &str, page: Page, mount: Mount) {
    let (tx, _rx) = mpsc::channel::<HostMsg>(1);
    broker_effect(
        plugin_id,
        &Effect::OpenPage(page),
        mount,
        &tx,
        &DatasourceRouter::default(),
    );
}

/// [`broker_page_for_test`] with niri's focused output **named** instead of
/// read from the shared cache (#1416 review, L4): the same `OpenPage` arm with
/// the same real openers, entered one level down at [`broker_open_page_with`]
/// so `focused` can be set.
///
/// On a test thread the cache is `None`, so through [`broker_effect`] the
/// fallback cannot tell "the clicked output" from "the focused output" apart
/// — swapping the two at a call site survived the whole suite. With a focused
/// output that differs from the clicked one, it cannot.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) fn broker_page_focused_for_test(
    plugin_id: &str,
    page: Page,
    mount: Mount,
    focused: Option<&str>,
) {
    broker_open_page_with(
        plugin_id,
        page,
        mount,
        focused,
        open_own_page_in_drawer,
        crate::overlays::dialog::open_on_focused,
    );
}

// ── RunCommand round-trip (#510) ─────────────────────────────────────────────

/// How long a plugin-spawned command may run before it is killed and reported
/// as a failed outcome (#510). Bounds a hung child so the plugin never waits
/// forever on its [`HostMsg::EffectResult`]; matches the hooks runner's bound.
const RUN_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// Cap on captured stdout returned to a plugin (bytes, #510). The proto lets the
/// host truncate [`EffectOutcome::output`]; keep a single reply frame small.
const RUN_COMMAND_MAX_OUTPUT: usize = 4096;

/// Cap on what the host **reads** off each of a plugin-spawned command's pipes
/// before it stops the program (bytes, #1165).
///
/// [`RUN_COMMAND_MAX_OUTPUT`] is the *reply* cap and was, until #1165, the only
/// one: `cmd.output()` buffered the child's entire stdout **and** stderr in
/// memory and the 4 KiB truncation happened afterwards, on the way into the
/// reply frame. So `sh -c 'yes'` — an ordinary shell one-liner, inside a
/// 10-second timeout — grew the shell's heap by whatever a `yes` can write in
/// ten seconds. The plugin was fine; the shell was OOM-killed.
///
/// The two caps bound different things and so are two numbers. The reply cap is
/// what the plugin *sees*; this is what the host is willing to *read* before it
/// concludes nobody will ever use the rest. **64 KiB**, 16× the reply cap, so
/// every command whose output a plugin could plausibly act on still runs to
/// completion and reports a real exit status — only a program streaming past
/// sixteen times what can be returned to it is treated as runaway.
///
/// Past it the child is **killed** rather than drained: the host has stopped
/// reading that pipe, so the program is about to block on a full pipe nobody
/// will empty, and waiting out [`RUN_COMMAND_TIMEOUT`] for that would burn ten
/// seconds of CPU to reach the same answer. The outcome is then
/// `ok: false` with the truncated capture — honest, because the program did not
/// finish and the host never learns an exit status — plus a `warn` naming the
/// budget. Memory is bounded at `2 × (this + 1)` per in-flight `RunCommand`,
/// and the effect rate cap bounds how many of those there can be.
const RUN_COMMAND_MAX_CAPTURE: usize = 64 * 1024;

/// Spawn a plugin-requested `argv` on the tokio runtime and route the
/// [`EffectOutcome`] back to the originating plugin as [`HostMsg::EffectResult`]
/// keyed by `id` (#510). Capability-gated upstream
/// ([`RunCommand`](hytte_plugin_proto::Capability::RunCommand)); this runs only
/// for a granted plugin. The broker itself stays on the GTK main thread, so the
/// actual `spawn` + wait is offloaded to the runtime. Spawn/exec failures are
/// loud (a warn) and still return an `ok: false` outcome — the same "no silent
/// swallow" hygiene as the recorder's spawn path (#523) — so a plugin awaiting a
/// reply never hangs.
fn run_command(plugin_id: &str, id: u64, argv: Vec<String>, outbound: mpsc::Sender<HostMsg>) {
    let plugin_id = plugin_id.to_owned();
    hytte::reactive::runtime::handle().spawn(async move {
        let outcome = execute_command(&plugin_id, id, &argv).await;
        // A one-shot reply we want *delivered* (unlike latest-wins state pushes):
        // `send().await` waits for outbound capacity, and only fails once the
        // connection's writer is gone — at which point the plugin is already
        // leaving, so dropping the reply is correct.
        if outbound
            .send(HostMsg::EffectResult { id, outcome })
            .await
            .is_err()
        {
            tracing::debug!(plugin = %plugin_id, id, "plugin gone before RunCommand result; dropped");
        }
    });
}

/// What [`capture_bounded`] got out of one plugin-spawned command (#1165).
struct Captured {
    /// The program's exit status, or `None` when it blew
    /// [`RUN_COMMAND_MAX_CAPTURE`] and was killed — the host never learns a
    /// status in that case, and saying so is the point of the `Option`.
    status: Option<std::process::ExitStatus>,
    /// stdout, at most `RUN_COMMAND_MAX_CAPTURE + 1` bytes.
    stdout: Vec<u8>,
    /// stderr, same bound. Captured (rather than left to fill its pipe) because
    /// a program that blocks writing stderr never exits, which is the deadlock
    /// `Command::output` exists to avoid.
    stderr: Vec<u8>,
}

/// Spawn `cmd` and read **at most** [`RUN_COMMAND_MAX_CAPTURE`] bytes off each
/// of its pipes, killing it if it produces more (#1165).
///
/// Three things make this not a re-spelling of `Command::output`:
///
/// - each pipe is read through `take(budget + 1)`, so the host's heap is
///   bounded by the budget and not by what the child decides to write (the
///   extra byte is what makes "at the budget" distinguishable from "over it");
/// - both pipes are drained **concurrently**, because a program that fills
///   stderr while the host reads stdout blocks forever on a pipe nobody empties
///   — the deadlock `output()` was avoiding for us;
/// - past the budget the child is **killed** instead of waited on. The host has
///   stopped reading, so the program is about to block on a full pipe; waiting
///   out [`RUN_COMMAND_TIMEOUT`] would spend ten seconds to reach the same
///   answer.
async fn capture_bounded(cmd: &mut tokio::process::Command) -> std::io::Result<Captured> {
    let mut child = cmd.spawn()?;
    // Both are `Stdio::piped()` at every call site (the caller sets them one
    // statement above), so `take()` always yields the handle.
    let out_pipe = child.stdout.take().expect("RunCommand stdout is piped");
    let err_pipe = child.stderr.take().expect("RunCommand stderr is piped");
    // Scoped, so both futures — and with them both read ends — are dropped
    // before the kill/wait below: a still-running child's next write then gets
    // EPIPE as well as the signal.
    let (over, out, err) = {
        let read_out = read_capped(out_pipe, RUN_COMMAND_MAX_CAPTURE);
        let read_err = read_capped(err_pipe, RUN_COMMAND_MAX_CAPTURE);
        tokio::pin!(read_out, read_err);
        let mut out: Option<Vec<u8>> = None;
        let mut err: Option<Vec<u8>> = None;
        let mut over = false;
        // **Not `join!`.** `join!` waits for *both*, and the pipe that is not
        // the runaway never EOFs while the child is alive — so a program that
        // floods stdout and never writes stderr would park here until the
        // 10 s timeout, which is the exact behaviour this function exists to
        // remove. Stopping at the first over-budget pipe is what makes the
        // kill below prompt.
        while !over && (out.is_none() || err.is_none()) {
            tokio::select! {
                read = &mut read_out, if out.is_none() => {
                    let (bytes, cut) = read?;
                    over |= cut;
                    out = Some(bytes);
                }
                read = &mut read_err, if err.is_none() => {
                    let (bytes, cut) = read?;
                    over |= cut;
                    err = Some(bytes);
                }
            }
        }
        (over, out, err)
    };
    let status = if over {
        child.kill().await?;
        None
    } else {
        Some(child.wait().await?)
    };
    Ok(Captured {
        status,
        // `None` only on the over-budget path, where the sibling read was
        // abandoned mid-stream. Its partial bytes are dropped with it: the
        // capture of a program the host is about to kill is a diagnostic, and
        // an honest empty one beats a torn one.
        stdout: out.unwrap_or_default(),
        stderr: err.unwrap_or_default(),
    })
}

/// Read at most `budget` bytes from `src`, returning them and whether the source
/// had more (#1165).
///
/// Owns its reader and its buffer so two of these can be `select!`ed over — a
/// `read_to_end(&mut buf)` borrows the buffer for the future's whole life, which
/// leaves nothing to inspect while it is still running.
///
/// It reads `budget + 1`: the extra byte is what distinguishes "exactly at the
/// budget" (fine) from "over it" (kill), with no second syscall to ask.
async fn read_capped<R>(src: R, budget: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;

    let mut buf = Vec::new();
    let mut capped = src.take(budget as u64 + 1);
    capped.read_to_end(&mut buf).await?;
    let over = buf.len() > budget;
    buf.truncate(budget);
    Ok((buf, over))
}

/// Run one `argv` to completion (bounded by [`RUN_COMMAND_TIMEOUT`], and by
/// [`RUN_COMMAND_MAX_CAPTURE`] per pipe) and map it onto an [`EffectOutcome`].
/// stdin is `/dev/null`; stdout/stderr are captured.
pub(super) async fn execute_command(plugin_id: &str, id: u64, argv: &[String]) -> EffectOutcome {
    let Some((program, tail)) = argv.split_first() else {
        tracing::warn!(plugin = %plugin_id, id, "RunCommand with empty argv; nothing to spawn");
        return EffectOutcome {
            ok: false,
            output: None,
        };
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(tail)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(RUN_COMMAND_TIMEOUT, capture_bounded(&mut cmd)).await {
        Ok(Ok(captured)) => {
            let success = captured.status.is_some_and(|status| status.success());
            match captured.status {
                Some(status) if status.success() => {
                    tracing::info!(plugin = %plugin_id, id, program = %program, "plugin RunCommand finished");
                }
                Some(status) => {
                    tracing::warn!(
                        plugin = %plugin_id, id, status = ?status,
                        // Bounded twice over: `capture_bounded` stopped at the
                        // capture cap, and the journal gets only the reply cap
                        // of it — a 64 KiB `tracing` line is its own problem.
                        stderr = %truncate_on_char_boundary(
                            &String::from_utf8_lossy(&captured.stderr),
                            RUN_COMMAND_MAX_OUTPUT,
                        ),
                        "plugin RunCommand exited non-zero",
                    );
                }
                None => {
                    tracing::warn!(
                        plugin = %plugin_id, id, program = %program,
                        cap = RUN_COMMAND_MAX_CAPTURE,
                        "plugin RunCommand wrote more than the host will read; killed. The \
                         captured prefix is returned and the outcome is a failure — the program \
                         did not finish, so there is no exit status to report. If the cap was \
                         hit on stdout, the reply's stderr may read empty even though the \
                         program wrote some: `capture_bounded` discards whichever pipe was NOT \
                         the one that tripped the cap, on the same 'an honest empty one beats a \
                         torn one' posture as the returned stdout/stderr split",
                    );
                }
            }
            command_outcome(success, &captured.stdout)
        }
        Ok(Err(e)) => {
            tracing::warn!(plugin = %plugin_id, id, program = %program, error = %e, "plugin RunCommand failed to spawn");
            EffectOutcome {
                ok: false,
                output: None,
            }
        }
        Err(_) => {
            tracing::warn!(
                plugin = %plugin_id, id, program = %program,
                timeout_s = RUN_COMMAND_TIMEOUT.as_secs(),
                "plugin RunCommand timed out; killed",
            );
            EffectOutcome {
                ok: false,
                output: None,
            }
        }
    }
}

/// Map a finished command's success flag + captured stdout onto the wire
/// [`EffectOutcome`] (#510). Pure (no process handle) so it is unit-testable:
/// trailing newlines are trimmed, empty stdout collapses to `None`, and output
/// past [`RUN_COMMAND_MAX_OUTPUT`] bytes is truncated on a char boundary.
fn command_outcome(success: bool, stdout: &[u8]) -> EffectOutcome {
    let text = String::from_utf8_lossy(stdout);
    let trimmed = text.trim_end_matches(['\n', '\r']);
    let output = if trimmed.is_empty() {
        None
    } else {
        Some(truncate_on_char_boundary(trimmed, RUN_COMMAND_MAX_OUTPUT))
    };
    EffectOutcome {
        ok: success,
        output,
    }
}

// ── OpenUri (#1045) ──────────────────────────────────────────────────────────
//
// "Open this link" used to mean `Effect::RunCommand`, i.e. arbitrary argv as the
// user, because that was the only effect that could start anything. #963's
// agents card is what made the cost visible: it renders an `agent page https://…`
// row, and turning that row into a button would have cost the plugin the
// highest-trust capability in the vocabulary for a job the desktop already does.
//
// So the host takes the URI instead of a command line. The plugin names a
// destination, the host validates its scheme, and `gio::AppInfo` — the same
// desktop-portal-backed resolution `main.rs`'s screenshot/recording Open
// actions use — resolves the handler. There is no argv anywhere on this path.
//
// One thing differs from `main.rs`, and it is the whole reason the launch is
// asynchronous here: there the URI is a local file the shell just wrote, here
// it is whatever the plugin said. See `open_uri_with`.

/// The URI schemes the host will open for a plugin (#1045).
///
/// Deliberately short. `http`/`https` is the motivating case (#963's agent page)
/// and `file` is the one the shell itself already opens for its own toasts. Every
/// other scheme is refused rather than passed through, so `Capability::OpenUri`
/// means what its name says and cannot be re-aimed at some unrelated protocol
/// handler.
///
/// This is **host policy, not wire vocabulary** — widening it is a change here
/// alone, with no proto bump and no plugin rebuild. (#1045's own triage note
/// raises `mailto:` as the obvious candidate and parks it, to be taken to #947
/// if the allow-list should go wider. Nobody has asked for it yet.)
const ALLOWED_URI_SCHEMES: [&str; 3] = ["http", "https", "file"];

/// Cap on a plugin-supplied URI (bytes, #1045). Far above any real link; it
/// exists so a runaway plugin cannot push a multi-megabyte string (the frame cap
/// is 16 MiB) through a `tracing` line and into the journal.
///
/// **Inclusive**: a URI of exactly this many bytes is opened, one byte more is
/// refused as [`UriRefusal::TooLong`]. Both sides of that boundary are pinned in
/// `check_uri_allows_only_http_https_and_file`, so the comparison cannot drift
/// by one silently.
const MAX_URI_BYTES: usize = 4096;

/// How long the desktop may take to resolve and launch a handler for a
/// plugin-supplied URI before the host gives up on it (#1060). Same constant
/// class as [`RUN_COMMAND_TIMEOUT`]: without a bound, a stuck portal or a
/// D-Bus-activated handler that never completes its `GTask` means `report` is
/// never called, and the boxed [`LaunchDone`] — plus its captured `Sender`
/// clone, several frames up the closure chain — is retained for the life of
/// the process. This is the second pass on #1049's own N1.
const OPEN_URI_TIMEOUT: Duration = Duration::from_secs(10);

/// Why the host refused to open a plugin-supplied URI (#1045). Carried into the
/// [`EffectOutcome::output`] the plugin gets back, so a refusal is something it
/// can toast rather than a click that silently does nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum UriRefusal {
    /// Empty, or whitespace only.
    Empty,
    /// Longer than [`MAX_URI_BYTES`] — which is itself still openable; the cap
    /// is inclusive.
    TooLong(usize),
    /// Contains an ASCII control character (a newline, or — the reason this is
    /// checked at all rather than left to `GLib` — an interior NUL, which cannot
    /// survive the `&str` → C string conversion the launcher does).
    Control,
    /// No RFC 3986 scheme at all (`example.com/x`, `://x`, `1http:x`).
    NoScheme,
    /// A well-formed scheme outside [`ALLOWED_URI_SCHEMES`].
    Scheme(String),
}

impl UriRefusal {
    /// The human-readable reason, returned to the plugin as
    /// [`EffectOutcome::output`] and logged with the refusal.
    fn reason(&self) -> String {
        let allowed = ALLOWED_URI_SCHEMES.join("/");
        match self {
            UriRefusal::Empty => "refused: empty URI".to_owned(),
            UriRefusal::TooLong(len) => {
                format!("refused: URI is {len} B, over the {MAX_URI_BYTES} B cap")
            }
            UriRefusal::Control => "refused: URI contains a control character".to_owned(),
            UriRefusal::NoScheme => {
                format!("refused: no URI scheme ({allowed} only)")
            }
            UriRefusal::Scheme(scheme) => {
                format!("refused: scheme \"{scheme}\" is not openable ({allowed} only)")
            }
        }
    }
}

/// The RFC 3986 scheme of `uri`, or `None` if it has none.
///
/// `scheme = ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` followed by `:`. Written
/// out rather than `uri.split(':').next()` because that would call the `"  https"`
/// in a leading-whitespace string, or the `"1"` in `1http:x`, a scheme — and a
/// permissive parser in front of an allow-list is how an allow-list gets bypassed.
fn uri_scheme(uri: &str) -> Option<&str> {
    let (scheme, _rest) = uri.split_once(':')?;
    let mut chars = scheme.chars();
    if !chars.next()?.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        .then_some(scheme)
}

/// The host's policy on a plugin-supplied URI (#1045): `Ok(scheme)` for one it
/// will open, `Err(refusal)` otherwise.
///
/// Pure, so the whole table — including the cases that would otherwise need a
/// browser to observe — is unit-testable. Scheme comparison is
/// ASCII-case-insensitive because RFC 3986 says schemes are (`HTTPS://x` is the
/// same destination as `https://x`); everything else about the URI is left to
/// the handler, since the host has no better idea than the desktop does what a
/// valid path or query looks like.
pub(super) fn check_uri(uri: &str) -> Result<&str, UriRefusal> {
    if uri.trim().is_empty() {
        return Err(UriRefusal::Empty);
    }
    if uri.len() > MAX_URI_BYTES {
        return Err(UriRefusal::TooLong(uri.len()));
    }
    if uri.chars().any(char::is_control) {
        return Err(UriRefusal::Control);
    }
    let Some(scheme) = uri_scheme(uri) else {
        return Err(UriRefusal::NoScheme);
    };
    if ALLOWED_URI_SCHEMES
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    {
        Ok(scheme)
    } else {
        Err(UriRefusal::Scheme(scheme.to_owned()))
    }
}

/// The verdict sink an [`Effect::OpenUri`] launcher answers on (#1045).
///
/// A launch is **asynchronous**: the launcher returns as soon as the request is
/// in flight and the desktop's answer arrives here, later. `Send` because a
/// test's stub answers from another thread — the production one is called back
/// by `GLib` on the main context it was started from.
pub(super) type LaunchDone = Box<dyn FnOnce(Result<(), String>) + Send + 'static>;

/// What `arm_timer` in [`launch_with_timeout`] hands back: called if `start`'s
/// own callback wins the race, so the timer's source is torn down instead of
/// firing into a no-op [`OPEN_URI_TIMEOUT`] later, still holding the shared
/// `Arc<Mutex<..>>` and the `Cancellable` open for the rest of the window
/// (#1060 review F3). Production wires this to [`glib::SourceId::remove`]; a
/// test's stub can record whether it ran. `Send` for the same reason
/// [`LaunchDone`] is — this closure is captured inside `start`'s own boxed
/// callback, which the same bound applies to.
type TimerCancel = Box<dyn FnOnce() + Send>;

/// Validate a plugin-supplied URI and, if it passes, ask `launch` to open it,
/// handing the [`EffectOutcome`] the plugin gets back to `report` (#1045).
///
/// # Why this reports instead of returning
///
/// It used to be `-> EffectOutcome`, and that signature *encoded* "the verdict
/// is known synchronously" — which on this path means waiting for the launch on
/// the **GTK main thread**. [`broker_effect`] runs inside `mod.rs`'s
/// `spawn_local`, so anything that blocks here blocks every bar, drawer, overlay
/// and every other plugin's rendering. `g_app_info_launch_default_for_uri`'s own
/// documentation says it "does synchronous I/O on the uri to detect the type of
/// the file if required", so a plugin-supplied `file:///mnt/nas/x` on a hung
/// mount is **one effect** away from freezing the shell. (The shell's own
/// screenshot toast makes the same call, but over a path it just wrote to local
/// disk. The call and the thread are the same; the *input* is what differs, and
/// here the input is the plugin's.)
///
/// So the launcher takes a [`LaunchDone`] and nothing on this path waits: the
/// function returns as soon as the request is in flight, and `report` fires from
/// the launcher's own callback. The refusal arm still reports inline — no I/O
/// happens there, by construction, since [`check_uri`] is pure.
///
/// The async `GLib` entry point is also the one that carries **real error
/// information** when the portal puts an application chooser in front of the
/// user (its sync sibling cannot), so the `ok` the plugin is told is the
/// desktop's actual verdict rather than "the request was accepted".
///
/// # Why the launcher is injected
///
/// The same reason [`start_detached_with`]'s program is (#964 item 3): the real
/// one starts a **browser**, so a test that drove the production path would
/// either open one or have to leave the hermetic suite. A test passes a
/// recording stub and fires the callback itself; production passes
/// [`launch_default_for_uri_async`]. Unlike the `#[cfg(test)]`-compiled-out
/// [`launch_detached`], nothing here is skipped under test — the validation, the
/// log lines and the outcome mapping are the same code in both builds, and only
/// the final `GLib` call differs.
///
/// A refusal is logged at **warn** (the plugin asked for something the host will
/// not do) and a launch failure too (no handler registered, portal error); a
/// success is `info`, matching every other brokered effect. Both the refusal
/// and this accepted-for-launch line carry the URI itself (truncated the same
/// way, #1060 review N2) — previously only a refused destination was
/// recoverable from the journal, which is backwards from what a forensic read
/// wants.
pub(super) fn open_uri_with(
    plugin_id: &str,
    id: u64,
    uri: &str,
    launch: impl FnOnce(&str, LaunchDone),
    report: impl FnOnce(EffectOutcome) + Send + 'static,
) {
    let scheme = match check_uri(uri) {
        Ok(scheme) => scheme,
        Err(refusal) => {
            let reason = refusal.reason();
            // The URI is plugin-controlled, so it is logged truncated (a
            // refusal is exactly the case where it might be junk) and never
            // interpolated into the audit line, which carries only the effect
            // kind and the correlation id.
            tracing::warn!(
                plugin = %plugin_id, id,
                uri = %truncate_uri_for_log(uri),
                %reason,
                "plugin effect: OpenUri refused",
            );
            report(EffectOutcome {
                ok: false,
                output: Some(reason),
            });
            return;
        }
    };
    tracing::info!(
        plugin = %plugin_id, id, %scheme,
        uri = %truncate_uri_for_log(uri),
        "plugin effect: OpenUri",
    );
    let plugin_id = plugin_id.to_owned();
    let scheme = scheme.to_owned();
    launch(
        uri,
        Box::new(move |result| {
            let outcome = match result {
                Ok(()) => EffectOutcome {
                    ok: true,
                    output: None,
                },
                Err(e) => {
                    tracing::warn!(
                        plugin = %plugin_id, id, %scheme, error = %e,
                        "plugin effect: OpenUri failed to launch a handler",
                    );
                    EffectOutcome {
                        ok: false,
                        output: Some(format!("launch failed: {e}")),
                    }
                }
            };
            report(outcome);
        }),
    );
}

/// Race a `start`ed launch against a timer `arm_timer` sets up: if `start`'s
/// own callback has not answered `done` by the time `arm_timer`'s trigger
/// fires, the [`gio::Cancellable`] handed to `start` is cancelled and `done` is
/// called here instead, with a "timed out" outcome (#1060, review N1).
///
/// `start` is handed a fresh `Cancellable` up front rather than being asked to
/// make its own, so this function — not the launcher — owns cancelling it: the
/// whole point is that a launcher which never calls back on its own must still
/// get bounded, and it cannot bound itself if it never runs again to do so.
///
/// `arm_timer` is *how* the timer is armed, not *when* it fires — production
/// ([`launch_default_for_uri_async`]) hands it a closure that wires the trigger
/// into a real [`glib::timeout_add_local_once`] at [`OPEN_URI_TIMEOUT`], so the
/// trigger and `start`'s own callback both actually run on the thread this was
/// called from — the GTK main context — making the race an *ordering*
/// question, not a data race between threads. A test hands `arm_timer` a
/// closure that fires the trigger **immediately**, so the whole ordering
/// question — "whichever fires first wins, and reports exactly once" — is
/// exercised synchronously, with no real `GLib` main loop running and nothing
/// to wait on: see the tests below for why that matters for a `MainContext`
/// that is a process-wide singleton every test thread shares.
///
/// Whichever side (the trigger or `start`'s callback) runs first takes `done`
/// out of the shared cell and calls it; the other finds the cell already empty
/// and does nothing. The cell is an `Arc<Mutex<..>>` rather than the simpler
/// `Rc<RefCell<..>>` only because [`LaunchDone`] itself is `Send` (a test's
/// stub is allowed to answer from another thread, see its doc) and a value
/// boxed as `dyn FnOnce + Send` cannot close over a non-`Send` `Rc`.
///
/// The once-guard on the *timer* side (the `take()` inside `arm_timer`'s
/// closure, just below) is not defensive boilerplate: it is the half that
/// matters in production. Every test in this file has the timer win the race
/// by firing `arm_timer`'s trigger before `start` ever runs — but the timer
/// losing is the ~100% real-world order (a launch resolves in milliseconds
/// with the 10 s timer still live behind it), and that guard is the only
/// thing standing between an ordinary successful open and a second `done`
/// call — i.e. a `.take().expect(..)` panic on an already-empty cell, on the
/// GTK main thread, ten seconds after the link opened fine (#1060 review F1;
/// see `a_timer_firing_after_the_callback_already_reported_is_a_no_op`).
///
/// When `start`'s own callback wins instead, `arm_timer`'s trigger is still
/// armed and would otherwise fire into that now-empty cell's no-op branch
/// [`OPEN_URI_TIMEOUT`] later — holding this closure's `Arc<Mutex<..>>` and
/// the `Cancellable` open for the whole window. `arm_timer` returns a
/// [`TimerCancel`] for exactly that: the callback arm calls it before calling
/// `done`, tearing the timer's source down instead of leaving it parked
/// (#1060 review F3; see `the_callback_winning_cancels_the_still_armed_timer`).
/// The once-guard above is kept regardless, as the belt to this teardown's
/// braces.
fn launch_with_timeout(
    arm_timer: impl FnOnce(Box<dyn FnOnce()>) -> TimerCancel,
    start: impl FnOnce(&gio::Cancellable, LaunchDone),
    done: LaunchDone,
) {
    let cancellable = gio::Cancellable::new();
    let done: Arc<Mutex<Option<LaunchDone>>> = Arc::new(Mutex::new(Some(done)));

    let timer_cancellable = cancellable.clone();
    let timer_done = Arc::clone(&done);
    let cancel_timer = arm_timer(Box::new(move || {
        let Some(done) = timer_done.lock().expect("launch-done lock").take() else {
            // `start`'s own callback already reported; nothing to do.
            return;
        };
        timer_cancellable.cancel();
        done(Err("launch timed out".to_owned()));
    }));

    start(
        &cancellable,
        Box::new(move |result| {
            let Some(done) = done.lock().expect("launch-done lock").take() else {
                // The timer already reported (and cancelled us); a late
                // answer arriving after that must not report a second time.
                return;
            };
            // `start` answered first: the timer is still armed and would
            // otherwise fire ten seconds from now into the no-op branch
            // above, holding this closure's `Arc<Mutex<..>>` and the
            // `Cancellable` open for the rest of the window (#1060 review
            // F3) — tear it down rather than let it.
            cancel_timer();
            done(result);
        }),
    );
}

/// Hand `uri` to the desktop's default handler — the production launcher behind
/// [`open_uri_with`] (#1045).
///
/// `gio::AppInfo` over shelling out to `xdg-open`, for the reason
/// `main`'s `open_screenshot` gives: the same desktop-portal-backed
/// resolution with no subprocess of our own. The **`_async`** entry point
/// specifically, because the sync one does blocking content-type I/O on the URI
/// and this one is plugin-supplied — see [`open_uri_with`]. It returns
/// immediately and `GLib` invokes `done` on the main context when the desktop
/// has answered.
///
/// Must be *started* on the GTK main thread (the binding asserts main-context
/// ownership), which is where [`broker_effect`] already is.
///
/// Bounded by [`OPEN_URI_TIMEOUT`] via [`launch_with_timeout`] (#1060): a real
/// [`gio::Cancellable`] is passed in place of the `Cancellable::NONE` this used
/// to launch with, so a stuck portal or a handler that never completes its
/// `GTask` gets cancelled — which makes `GLib` complete it with a `Cancelled`
/// error instead of leaving it, and the boxed closure this call's own trampoline
/// holds, outstanding forever. The `arm_timer` closure below hands back the
/// armed [`glib::SourceId`] as a [`TimerCancel`], so a launch that resolves on
/// its own (the common case) removes the still-live timer source instead of
/// leaving it to fire into a no-op ten seconds later (#1060 review F3).
fn launch_default_for_uri_async(uri: &str, done: LaunchDone) {
    let uri = uri.to_owned();
    launch_with_timeout(
        |fire| {
            let source_id = glib::timeout_add_local_once(OPEN_URI_TIMEOUT, fire);
            Box::new(move || source_id.remove())
        },
        move |cancellable, done| {
            gio::AppInfo::launch_default_for_uri_async(
                &uri,
                gio::AppLaunchContext::NONE,
                Some(cancellable),
                move |result| done(result.map_err(|e| e.to_string())),
            );
        },
        done,
    );
}

/// Broker one [`Effect::OpenUri`] (#1045): validate on this (GTK) thread, start
/// the launch without waiting for it, and route the outcome back to the plugin
/// as [`HostMsg::EffectResult`] keyed by `id` whenever it arrives.
fn broker_open_uri(plugin_id: &str, id: u64, uri: &str, outbound: &mpsc::Sender<HostMsg>) {
    broker_open_uri_with(plugin_id, id, uri, launch_default_for_uri_async, outbound);
}

/// [`broker_open_uri`] with the launcher injected — the seam a test drives, so
/// the hermetic suite never starts a browser (#1045).
fn broker_open_uri_with(
    plugin_id: &str,
    id: u64,
    uri: &str,
    launch: impl FnOnce(&str, LaunchDone),
    outbound: &mpsc::Sender<HostMsg>,
) {
    let plugin = plugin_id.to_owned();
    let outbound = outbound.clone();
    open_uri_with(plugin_id, id, uri, launch, move |outcome| {
        reply_effect_result(&plugin, id, outcome, outbound);
    });
}

/// Send one [`EffectOutcome`] back to the originating plugin as
/// [`HostMsg::EffectResult`], from the **GTK main thread** (#1045).
///
/// [`run_command`] can `send().await` inline because it is already inside a
/// spawned task; the `OpenUri` arm is not (it is on the main thread, either
/// straight from [`broker_effect`] for a refusal or from `GLib`'s launch
/// callback), so the send is what hops to the runtime here. It is a
/// `send().await` and not the consent overlay's
/// `try_send`: this is a one-shot reply a plugin may be waiting on to toast a
/// refusal, so it should wait for outbound capacity rather than be dropped on a
/// momentarily full channel. It only fails once the connection's writer is gone,
/// at which point the plugin is already leaving.
fn reply_effect_result(
    plugin_id: &str,
    id: u64,
    outcome: EffectOutcome,
    outbound: mpsc::Sender<HostMsg>,
) {
    let plugin_id = plugin_id.to_owned();
    hytte::reactive::runtime::handle().spawn(async move {
        if outbound
            .send(HostMsg::EffectResult { id, outcome })
            .await
            .is_err()
        {
            tracing::debug!(plugin = %plugin_id, id, "plugin gone before OpenUri result; dropped");
        }
    });
}

// ── Detached launch (#953) ───────────────────────────────────────────────────
//
// `Effect::RunCommand { detached: true }` is the "launch a terminal that keeps
// running" mode (#947). It shares `Capability::RunCommand` with the attached
// mode above but shares *none* of its machinery, because every piece of that
// machinery is a reason the program would die:
//
// - `execute_command` awaits `cmd.output()`, so the effect task is alive for as
//   long as the program is;
// - `RUN_COMMAND_TIMEOUT` kills anything still running after 10 s;
// - `kill_on_drop(true)` kills it if the task is ever dropped;
// - and the child is a child of *this* process, so it sits in
//   `trollshell.service`'s cgroup and `KillMode=control-group` takes it down on
//   every shell restart.
//
// The detached path therefore does not "re-parent an otherwise identical
// spawn": it never calls `output()`/`wait()`, has no program timeout, sets no
// `kill_on_drop`, and asks the **systemd user manager** to own the process.
//
// ## Why a transient *service*, not `--scope`
//
// `systemd-run --user --scope` looks like the lighter option, but with `--scope`
// systemd-run "runs the command by systemd-run itself as parent process"
// (systemd-run(1)) — it stays in the foreground for the program's whole life.
// Awaiting its exit status would be awaiting the program, which is exactly the
// thing #953 says to bypass, and not awaiting it would mean the host learns
// nothing about whether the launch worked.
//
// Measured on this machine (systemd 260.2), which is what settles it rather than
// the man page:
//
//     systemd-run --user --quiet --collect --scope --unit=x.scope -- sleep 3
//         exit 0 after 3030 ms   (it waited out the program)
//     systemd-run --user --quiet --collect       --unit=x.service -- sleep 3
//         exit 0 after    7 ms   (it returned once the manager took the job)
//
// So a transient *service* has neither problem: its exit status is a launch
// verdict and nothing else, and the program's parent is `systemd --user` — a
// different process tree *and* a different cgroup from `trollshell.service`.
// It is also the exact groove `plugin_launcher.rs` already runs plugins in, and
// it gives the program a name in `systemctl --user`, which is what #953 asked
// for.

// ── Detached-launch budget (#1165 item 8) ────────────────────────────────────
//
// A detached launch has a *visibility* bound (`LAUNCH_SLICE`, so every surviving
// unit lands in one subtree the user can stop with a single command) and had no
// *count* bound at all. `detached_launch` passes no resource limits either — no
// `MemoryMax=`, no `TasksMax=` — so each launch is an unbounded program the
// shell explicitly hands to the user manager and then forgets. Nothing here
// reclaims them: `--collect` retires a unit that *exits*, and a launch that does
// not exit is the case that matters.
//
// The effect rate cap does not stand in for this. It is 8 back-to-back then one
// a second, which is right for drawer-opens and toasts and is three orders of
// magnitude too loose for "start a program that outlives the shell": a plugin
// inside its effect budget can accumulate a process a second, forever, and each
// one survives the restart that would otherwise clear them.

/// Detached launches a plugin may fire back-to-back (#1165 item 8).
///
/// Four covers every real burst: the motivating consumer is #950's agent
/// window, where a user clicking through a few agents at once is four launches
/// in a second and anything beyond that is not a hand on a mouse.
const LAUNCH_BURST: u32 = 4;

/// The sustained detached-launch budget, per minute (#1165 item 8) — stated in
/// minutes because that is the unit it is *argued* in, and converted for the
/// bucket below.
///
/// Deliberately far slower than the effect cap's 1/s. A launched program is the
/// most expensive thing a plugin can ask the host for and the only one the host
/// cannot take back, so the budget is sized for a human's clicking rather than
/// for a render loop.
const LAUNCH_PER_MINUTE: f64 = 4.0;

/// [`LAUNCH_PER_MINUTE`] as the per-second rate [`TokenBucket`] wants.
const LAUNCH_REFILL_PER_SEC: f64 = LAUNCH_PER_MINUTE / 60.0;

thread_local! {
    /// Per-plugin detached-launch buckets (#1165 item 8).
    ///
    /// A `thread_local` rather than a field on the `ListenerCtx`, because
    /// unlike the effect buckets this is only ever touched from the **GTK main
    /// thread**: `broker_effect` is the single place a detached launch can
    /// start, and it runs there by construction. That also gives the hermetic
    /// tests isolation for free — a `#[test]` body runs start-to-finish on one
    /// thread, so no two tests share a table.
    ///
    /// Swept on every launch (retiring the buckets that have refilled, exactly
    /// the ones whose removal changes no decision — see
    /// [`TokenBucket::is_full`]), so it holds only ids that launched something
    /// inside the last budget window. No separate size cap is needed the way
    /// the effect table needs one: a launch *is* an effect, so reaching this at
    /// all is already inside the effect rate cap.
    ///
    /// The **key**, though, is bounded the same way `EffectBuckets`' is (#1165
    /// review round 2): `serve_conn` refuses a `Register` whose id is over
    /// [`MAX_PLUGIN_ID_BYTES`](hytte_plugin_proto::MAX_PLUGIN_ID_BYTES) before
    /// a connection's id can reach either table, so this map's worst case is
    /// as many entries as the effect rate cap allows, each keyed by at most
    /// that many bytes — not the unbounded-key shape a round-1 id cap would
    /// have left it in.
    static LAUNCH_BUDGETS: std::cell::RefCell<std::collections::HashMap<String, TokenBucket>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The effect `id` of a **detached** [`Effect::RunCommand`], or `None` for
/// anything else — including the attached mode, which is bounded by
/// [`RUN_COMMAND_TIMEOUT`] and dies with the shell and so needs no budget of its
/// own.
pub(super) fn detached_launch_id(effect: &Effect) -> Option<u64> {
    match effect {
        Effect::RunCommand {
            id, detached: true, ..
        } => Some(*id),
        _ => None,
    }
}

/// Spend one token from `plugin_id`'s detached-launch budget: `true` to go
/// ahead, `false` to refuse (#1165 item 8).
fn launch_budget_allows(plugin_id: &str, now: std::time::Instant) -> bool {
    LAUNCH_BUDGETS.with_borrow_mut(|budgets| {
        budgets.retain(|_, bucket| !bucket.is_full(now));
        if !budgets.contains_key(plugin_id) {
            budgets.insert(
                plugin_id.to_owned(),
                TokenBucket::new_at(now, LAUNCH_BURST, LAUNCH_REFILL_PER_SEC),
            );
        }
        budgets
            .get_mut(plugin_id)
            .expect("present, or inserted just above")
            .allow(now)
    })
}

/// The detached-launch budget gate (#1165 item 8): `true` when `effect` is a
/// detached launch this plugin may not make right now, in which case the
/// refusal has already been audited, logged and sent back — the caller returns
/// without brokering it.
///
/// Pulled out of [`broker_effect`] only to keep that function under clippy's
/// line cap, the same reason [`dispatch_detached_run_command`] is a separate
/// function; the reasoning lives with the constants above.
///
/// **Spends the token before anything else can reject the launch.** This runs
/// first in `broker_effect`, ahead of `detached_launch_unit_for_audit`'s
/// rejected-id check and `execute_command`'s empty-argv guard, so a plugin
/// that sends four malformed detached launches (an empty argv, say) burns its
/// whole [`LAUNCH_BURST`] on requests that were never going to launch anything.
/// Harmless — a plugin doing that is already misbehaving, and the cost lands
/// only on itself — but worth knowing before "fix the ordering" looks like a
/// free improvement: checking argv/unit-id validity first would need those
/// checks pulled out of `execute_command` and `detached_launch_unit_for_audit`
/// and duplicated here, for a plugin that is malfunctioning either way.
fn over_launch_budget(plugin_id: &str, effect: &Effect, outbound: &mpsc::Sender<HostMsg>) -> bool {
    let Some(id) = detached_launch_id(effect) else {
        return false;
    };
    if launch_budget_allows(plugin_id, std::time::Instant::now()) {
        return false;
    }
    record_audit(plugin_id, effect, AuditDecision::DroppedRateCap, None);
    tracing::warn!(
        plugin = %plugin_id, id,
        burst = LAUNCH_BURST,
        per_minute = LAUNCH_PER_MINUTE,
        "plugin exceeded the host's detached-launch budget; refused",
    );
    refuse_detached_launch(plugin_id, id, outbound);
    true
}

/// Tell the plugin its detached launch was refused (#1165 item 8), as the
/// **same** `ok: false` [`EffectOutcome`] shape a `systemd-run` refusal
/// produces — `launch_outcome(&Err(…))` — so a plugin needs no new arm to
/// handle it, and so a refusal can never be mistaken for a launch.
///
/// `try_send` rather than the `send().await` the success path uses: this runs on
/// the GTK main thread, the frame is a few dozen bytes onto a
/// [`OUTBOUND_CAPACITY`](super::session::OUTBOUND_CAPACITY)-deep queue, and a
/// queue that full means the plugin has stopped reading — in which case the
/// liveness ping is already reaping it and a parked task would only be one more
/// thing waiting on a dead connection.
fn refuse_detached_launch(plugin_id: &str, id: u64, outbound: &mpsc::Sender<HostMsg>) {
    let outcome = launch_outcome(&Err(format!(
        "refused: over the host's detached-launch budget ({LAUNCH_BURST} back-to-back, then \
         {LAUNCH_PER_MINUTE} a minute)"
    )));
    if outbound
        .try_send(HostMsg::EffectResult { id, outcome })
        .is_err()
    {
        tracing::debug!(plugin = %plugin_id, id, "plugin gone or backed up before the launch refusal; dropped");
    }
}

/// Bounds the `systemd-run` **launch call** — the short D-Bus round-trip that
/// asks the user manager to start the transient unit — and *nothing else*
/// (#953). It is emphatically not [`RUN_COMMAND_TIMEOUT`]'s sibling: the
/// launched program is never timed out, because outliving the shell is the
/// point.
///
/// Killing a wedged `systemd-run` is safe for the *unit* — the manager owns
/// anything it already took — but that safety does not extend to the *verdict*
/// (#953 L4). Past this deadline the host cannot tell whether the start job was
/// taken, so it does not guess and does not retry: retrying would be the one
/// action that can produce two copies of the program. The failure is reported as
/// an explicitly UNKNOWN outcome naming the unit
/// ([`LaunchFailure::Unknown`]), which the operator can settle with one
/// `systemctl --user status`. The measured round-trip is ~7 ms, so this is a
/// wedge guard, not a working bound.
///
/// Its only reader is [`start_detached`] — see the `allow(dead_code)` there
/// for why a plain `cargo test -p trollshell` (no `system-tests`) makes that
/// reader itself unreachable, and this constant along with it.
#[cfg_attr(all(test, not(feature = "system-tests")), allow(dead_code))]
const LAUNCH_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The systemd slice every detached launch is placed in (#953, L6). Bounds the
/// units a plugin can accumulate to **one subtree** the user can see and clear:
/// `systemctl --user stop trollshell-launch.slice` stops every launched program
/// at once. systemd derives the parent from the dashes, so this nests as
/// `trollshell.slice/trollshell-launch.slice` and is created on demand.
///
/// A slice binds no lifetime, so the deliberate no-`PartOf=` decision stands —
/// this is a *grouping*, not a dependency. Measured: `--collect` still garbage-
/// collects a unit inside it (a `-- false` launch leaves `LoadState=not-found`
/// and the name is immediately reusable).
///
/// # The slice itself, once empty (#964 item 5)
///
/// Measured (systemd 260.2): once every unit inside it has been collected,
/// `trollshell-launch.slice` stays `loaded active` rather than stopping on its
/// own — a slice with no member processes just sits there; it does not go
/// `failed` and needs no `reset-failed`.
///
/// **Decision: leave it.** An idle slice is a cgroup with zero member
/// processes — the cost is one row in `systemctl --user list-units` and
/// whatever bytes the kernel keeps for an empty cgroup, not a leaked process,
/// fd, or timer. Actively `systemctl --user stop`-ing it once the last unit
/// collects would need the broker to track "is this the last unit in the
/// slice", which is exactly the bookkeeping the manager already owns — and
/// stopping it would undercut the one thing the slice is *for*: a single
/// stable name (`systemctl --user stop trollshell-launch.slice`) that always
/// reaches every currently-running detached launch, launched before or after
/// this moment. If a concrete cost ever turns up, this comment is where to
/// revisit the call.
pub(super) const LAUNCH_SLICE: &str = "trollshell-launch.slice";

/// Why a detached launch took the direct-spawn fallback instead of the systemd
/// user manager (#953, L3). Reported to the plugin, so "no systemd-run" is never
/// claimed for a launch that never consulted systemd-run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FallbackReason {
    /// `systemd-run` could not be executed at all — not on `$PATH`.
    NoSystemdRun,
    /// `systemd-run` ran but could not reach a user manager (no
    /// `$DBUS_SESSION_BUS_ADDRESS`/`$XDG_RUNTIME_DIR`, no user session). It
    /// therefore started nothing, so spawning directly starts the program
    /// exactly once.
    NoUserManager,
    /// The plugin's manifest id is not unit-name safe, so no `--unit=` could be
    /// built for it. systemd-run was never consulted.
    UnsafePluginId,
}

impl FallbackReason {
    /// The phrase shown to the plugin in [`EffectOutcome::output`].
    fn as_str(self) -> &'static str {
        match self {
            FallbackReason::NoSystemdRun => "no systemd-run",
            FallbackReason::NoUserManager => "no systemd user manager",
            FallbackReason::UnsafePluginId => "plugin id is not unit-name safe",
        }
    }
}

/// What a detached launch actually started (#953), so the host can say which of
/// the two paths ran rather than reporting a bare boolean.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LaunchReport {
    /// The normal path: `systemd-run --user` started this transient unit, owned
    /// by the systemd user manager. Survives a `trollshell.service` restart.
    Unit(String),
    /// The fallback path: the program was spawned directly into **its own
    /// process group**, for the stated reason. It still isn't awaited, killed or
    /// timed out, but it is a child of this process, so it only survives what an
    /// orphaned child survives.
    Process { pid: u32, reason: FallbackReason },
}

/// Host-allocated uniquifier for detached unit names (#953, M2). Monotonic for
/// the life of this process; see [`allocate_launch_unit`] for why the pid is in
/// the name too.
static LAUNCH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The transient unit name for one detached launch (#953):
/// `trollshell-launch-<plugin>-<id>-<pid>-<seq>.service`. Pure — the caller
/// supplies both uniquifiers, so the exact name is unit-testable.
///
/// `plugin_id` is guarded by [`systemd::is_valid_plugin_id`] before the name
/// reaches `--unit=` (see [`start_detached`]) and the rest are integers, so a
/// used name is always legal, and bounded well under systemd's 255: 18 + 64
/// (the id cap) + 3 separators + 20 + 7 + 20 + 8 ≈ 140.
///
/// # Why the name is not just `<plugin>-<id>` (M2)
///
/// `id` is the **plugin's** correlation token for [`HostMsg::EffectResult`], and
/// a plugin's counter restarts when the plugin does — a stop/start from the
/// control-center, or a crash plus an SDK redial. The host allocates no id of
/// its own there ([`super::session`] takes `manifest.id` from a fresh
/// connection as-is), so a terminal launched as `id: 1`, a plugin restart, and a
/// second launch as `id: 1` used to collide with the *still-running* first unit
/// — systemd answers `Unit … was already loaded or has a fragment file` and the
/// plugin got `ok: false` for a launch that was only unlucky in its naming.
///
/// So the host contributes the uniqueness the plugin cannot:
///
/// - `seq` — a process-monotonic counter, which settles every collision inside
///   one shell process (the plugin-restart case above);
/// - `pid` — this shell's pid, which settles the case `seq` cannot: detached
///   units *outlive a shell restart* by design, so a fresh shell's `seq` starts
///   at 0 again while last shell's `…-0.service` may still be running.
///
/// The residual is pid reuse while a launched program is still alive, which
/// needs the pid space to wrap; it is not eliminated, and if it ever happens the
/// host reports systemd's refusal honestly rather than starting a second copy.
/// The plugin id and effect id stay in the name so a unit is still traceable
/// back to who asked for it and to its `EffectResult`.
pub(super) fn launch_unit_name(plugin_id: &str, id: u64, pid: u32, seq: u64) -> String {
    format!("trollshell-launch-{plugin_id}-{id}-{pid}-{seq}.service")
}

/// [`launch_unit_name`] with the host's uniquifiers filled in — a fresh, unique
/// name on every call (#953, M2). Not pure (it bumps [`LAUNCH_SEQ`]), which is
/// why the formatting half is kept separate and testable.
///
/// `pub(crate)` since #1305 review MED-2: `crate::companion`'s `Route::Binary`
/// launch calls this too (`allocate_launch_unit("control-center", 0)`), so the
/// control center's own second-click collision (a fixed `--unit=` makes a
/// relaunch while the app is still open a silent no-op — `systemd-run` refuses
/// with "was already loaded") gets the same fix this module already has for
/// the identical plugin-restart case, instead of a second hand-rolled
/// allocator. `"control-center"` is a plain ASCII+hyphen literal this module
/// controls, well inside [`systemd::is_valid_plugin_id`]'s charset — that
/// guard runs on plugin-supplied ids at [`start_detached`], which this caller
/// never goes through, but the literal would pass it regardless.
pub(crate) fn allocate_launch_unit(plugin_id: &str, id: u64) -> String {
    let seq = LAUNCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    launch_unit_name(plugin_id, id, std::process::id(), seq)
}

/// One detached launch (#953) as a [`crate::launch::Launch`].
///
/// The flag vocabulary moved into [`crate::launch`] in #1071 phase 2 — `--user`,
/// `--quiet`, `--collect` and the `--` separator are unconditional over there,
/// and so is #984's argv/environment pairing. What is *about a detached launch*
/// stays here:
///
/// - `--slice=`: [`LAUNCH_SLICE`], so every surviving unit lands in one subtree
///   the user can stop with a single command (#953 L6).
/// - `--unit=`: the caller's [`allocate_launch_unit`] name — #953 wants the
///   program to *show up in `systemctl --user` with a name*.
/// - `--description=`: a human line in `systemctl --user status`.
/// - `--setenv=`: the [`FORWARDED_ENV`] variables the *shell* holds, see below.
///
/// Deliberately **not** passed: no `Restart=` (a launched terminal that exits
/// has finished, it is not a supervised service — unlike a plugin), and no
/// `PartOf=` (the program is the user's, launched on their behalf; binding its
/// lifetime to a target would be host policy invented out of nothing, and the
/// user manager already stops everything at logout).
///
/// # Environment (#953 L5)
///
/// Production relies on the **user manager's** environment: `etc/niri/session.kdl`
/// runs `systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP`
/// at session start, so a transient unit finds the display exactly the way a
/// launcher-started app does. That import is the load-bearing mechanism and
/// nothing here replaces it.
///
/// It is not, however, sufficient. It does not carry `NIRI_SOCKET` (so a
/// launched program cannot drive niri IPC) or `DISPLAY` (so an X11-only app
/// finds no display), and in a hand-started dev loop — `cargo run -p trollshell`
/// inside a nested compositor — the unit inherits the *outer* session's
/// variables rather than the shell's, so a launch lands on the wrong compositor.
/// So `env` (built by [`forwarded_env`] from **this shell's own** environment,
/// and empty for any variable the shell doesn't have) is passed explicitly.
/// `--setenv=` overrides the manager's value for those names only; every other
/// variable still comes from the manager.
pub(super) fn detached_launch(
    plugin_id: &str,
    id: u64,
    unit: &str,
    env: &[(String, String)],
    argv: &[String],
) -> Launch {
    Launch {
        unit: unit.to_owned(),
        description: format!("trollshell plugin launch: {plugin_id} #{id}"),
        slice: Some(LAUNCH_SLICE.to_owned()),
        // Deliberately none: see this function's doc.
        properties: Vec::new(),
        env: env.to_vec(),
        // A detached launch has no secret channel — `RunCommand`'s argv and env
        // are the plugin's own, and #392's keyring injection is a property of a
        // *plugin unit*, not of what a plugin asks the host to run.
        secret_env: Vec::new(),
        argv: argv.to_vec(),
    }
}

/// [`detached_launch`]'s argv, read back off the `Command` that would really
/// run — the shape #953's exact-argv pins assert on.
///
/// Kept as a function of the same five parameters (rather than deleted in
/// favour of the `Launch` literal) so those pins, which live in
/// `plugins/tests.rs`, did not have to move when #1071 phase 2 generalised the
/// builder. It goes through [`crate::launch::command`] like every other launch
/// path, so what it returns is the invocation that actually runs and not a
/// second builder that could drift from it.
#[cfg(test)]
pub(super) fn launch_argv(
    plugin_id: &str,
    id: u64,
    unit: &str,
    env: &[(String, String)],
    argv: &[String],
) -> Vec<String> {
    crate::launch::argv_of(&crate::launch::command(
        crate::launch::SYSTEMD_RUN,
        &detached_launch(plugin_id, id, unit, env, argv),
    ))
}

/// The environment variables a detached launch forwards from the shell's own
/// process when it has them (#953 L5) — see `launch_argv` for why the user
/// manager's import is not enough on its own.
pub(super) const FORWARDED_ENV: [&str; 4] = [
    "WAYLAND_DISPLAY",
    "NIRI_SOCKET",
    "DISPLAY",
    "XDG_RUNTIME_DIR",
];

/// Read [`FORWARDED_ENV`] out of this process's environment, skipping anything
/// unset or empty (so a launch never asserts an empty `DISPLAY=` over the
/// manager's real one) or non-UTF-8 (which `--setenv=` cannot carry). Order
/// follows [`FORWARDED_ENV`] so the argv is deterministic.
///
/// Thin over [`filter_forwarded_env`], which does the actual skip and is the
/// unit-testable half (#964 item 4) — mutating the real process environment in
/// a test needs `std::env::set_var`, which edition 2024 marks `unsafe` (and is
/// process-global besides), so the filter is pulled out pure and fed a fake
/// lookup instead.
fn forwarded_env() -> Vec<(String, String)> {
    filter_forwarded_env(&FORWARDED_ENV, |name| std::env::var(name).ok())
}

/// The empty/unset/non-UTF-8 skip [`forwarded_env`] applies (#953 L5, #964
/// item 4), pulled out as a pure function over an injected `lookup` so it is
/// testable without touching the process environment. `lookup` returns `None`
/// for a name that is unset or not valid UTF-8 (exactly what
/// `std::env::var(name).ok()` already collapses both cases to); `Some("")` is
/// distinct from `None` and is the case this filters out on top.
fn filter_forwarded_env(
    names: &[&str],
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    names
        .iter()
        .filter_map(|name| {
            let value = lookup(name)?;
            (!value.is_empty()).then(|| ((*name).to_owned(), value))
        })
        .collect()
}

/// Why a `systemd-run` launch didn't happen (#953). The distinction is
/// load-bearing, and it is exactly "did this start anything?":
///
/// - [`NothingStarted`](LaunchFailure::NothingStarted) — the helper never ran,
///   or ran and could not reach the manager. Nothing was started, so falling
///   back to a direct spawn starts the program **exactly once**.
/// - [`Refused`](LaunchFailure::Refused) — the manager answered and said no (a
///   taken unit name, a bad property). Retrying by another route could start a
///   **second** copy, so a refusal is reported, never worked around.
/// - [`Unknown`](LaunchFailure::Unknown) — the call timed out, so the host
///   cannot tell which of the two happened (#953 L4). Treated like a refusal:
///   never retried, and the message names the unit so the operator can look.
pub(super) enum LaunchFailure {
    NothingStarted(FallbackReason, String),
    Refused(String),
    Unknown(String),
}

/// Classify a `systemd-run` run that exited non-zero (#953 H1). Pure — takes
/// only what the process reported — so the classification is unit-testable
/// without a host that has no user manager.
///
/// # Why the predicate is on stderr and not the exit status
///
/// Measured on this machine (systemd 260.2): a bus-connect failure and a
/// unit-name collision **both exit `1`**, so the status carries no information
/// to discriminate on and the text is the only signal there is.
///
/// ```text
/// $ env -u XDG_RUNTIME_DIR -u DBUS_SESSION_BUS_ADDRESS systemd-run --user … -- sleep 5
/// Failed to connect to user scope bus via local transport: $DBUS_SESSION_BUS_ADDRESS
/// and $XDG_RUNTIME_DIR not defined (…)                             NOBUS_EXIT=1
/// $ systemd-run --user --unit=<taken>.service … -- sleep 10
/// Failed to start transient service unit: Unit <taken>.service was already
/// loaded or has a fragment file.                                 COLLIDE_EXIT=1
/// ```
///
/// The match is the **family**, `"Failed to connect to"` + `"bus"`, not that one
/// sentence: systemd has worded this several ways across versions (`Failed to
/// connect to bus: No medium found`, `… Connection refused`, and 260's `Failed
/// to connect to user scope bus via local transport: …`), and matching only the
/// literal 260 wording is how the fallback became unreachable in the first
/// place. A bus-connect failure provably started nothing — the helper never got
/// as far as `StartTransientUnit` — so it is `NothingStarted`, and the
/// documented "no systemd user manager" fallback is finally reachable on the
/// shape that actually occurs (a dev box or container with `systemd-run` on
/// `$PATH` and no user session).
pub(super) fn classify_systemd_run_failure(status: &str, stderr: &str) -> LaunchFailure {
    let stderr = stderr.trim();
    if stderr.contains("Failed to connect to") && stderr.contains("bus") {
        return LaunchFailure::NothingStarted(
            FallbackReason::NoUserManager,
            format!("systemd-run --user could not reach a user manager: {stderr}"),
        );
    }
    LaunchFailure::Refused(format!("systemd-run --user failed ({status}): {stderr}"))
}

/// Ask the systemd user manager to start `argv` as the transient unit `unit`
/// (#953). Returns as soon as the manager has taken the start job — the
/// program's own lifetime is never observed here.
///
/// The program to run and the launch-call timeout are parameters (#964 item
/// 3), not the hardcoded `"systemd-run"` / [`LAUNCH_CALL_TIMEOUT`] pair the
/// only production caller ([`start_detached`], via [`start_detached_with`])
/// fixes them at — a test can instead pass a fast stub program and a
/// millisecond-scale timeout to pin the never-retry guarantee on
/// [`LaunchFailure::Unknown`] without a slow real timeout or a real absent
/// user manager.
async fn systemd_run_launch_with(
    plugin_id: &str,
    id: u64,
    unit: &str,
    argv: &[String],
    program: &str,
    timeout: Duration,
) -> Result<(), LaunchFailure> {
    let mut cmd = crate::launch::command(
        program,
        &detached_launch(plugin_id, id, unit, &forwarded_env(), argv),
    );
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Safe *here*, unlike on the launched program: this only bounds the
        // short-lived `systemd-run` helper. The transient unit it has already
        // asked for is the manager's, and is untouched by the helper dying.
        .kill_on_drop(true);
    let output = match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return Err(LaunchFailure::NothingStarted(
                FallbackReason::NoSystemdRun,
                format!("systemd-run could not be run: {e}"),
            ));
        }
        // #953 L4: by this point the manager may already have taken the start
        // job, so the host genuinely does not know whether the program is
        // running. Reporting it as a plain failure would invite the plugin to
        // retry with a fresh id and end up with two copies, so it is reported as
        // an *unknown* outcome naming the unit — the operator can settle it with
        // one `systemctl --user status`, and the host does not guess **or
        // retry** (#964 item 3 pins the no-retry half at the [`start_detached`]
        // call site, one level up, since retrying is a decision the *dispatch*
        // makes, not this helper).
        Err(_) => {
            return Err(LaunchFailure::Unknown(format!(
                "systemd-run --user did not answer within {}s; the launch outcome is \
                 UNKNOWN and was not retried (a retry could start a second copy) — \
                 check `systemctl --user status {unit}`",
                timeout.as_secs(),
            )));
        }
    };
    if output.status.success() {
        return Ok(());
    }
    Err(classify_systemd_run_failure(
        &output.status.to_string(),
        &String::from_utf8_lossy(&output.stderr),
    ))
}

/// Spawn `argv` directly, detached, when the systemd user manager could not
/// start it (#953) — `systemd-run` missing from `$PATH`, no user manager
/// reachable, or a plugin id that cannot be a unit-name segment. Every caller
/// passes the [`FallbackReason`] it observed, and it reaches the plugin: the
/// three cases are materially different and only one of them is "no
/// systemd-run".
///
/// [`process_group(0)`](tokio::process::Command::process_group) puts the child
/// in a **new process group**, so a signal delivered to the shell's group (a
/// `Ctrl-C` in a `cargo run` terminal, say) doesn't reach it. That is the whole
/// detachment `unsafe`-free code can buy: `setsid`/double-fork would need
/// `pre_exec`, and `unsafe_code = "forbid"` is workspace policy. Without a user
/// manager there is no cgroup to escape either, so this is not a lesser version
/// of the systemd path so much as the best available answer where that path
/// doesn't exist — [`LaunchReport::Process`] says so to the plugin.
///
/// The handle is **dropped, never awaited**: no `output()`, no `wait()`, no
/// timeout, and `kill_on_drop` left at its default `false` so dropping it
/// cannot kill the program. Tokio's orphan reaper still collects the exit
/// status on `SIGCHLD`, so nothing ever waits on the child and no zombie
/// accumulates either.
fn spawn_detached(argv: &[String], reason: FallbackReason) -> Result<LaunchReport, String> {
    let Some((program, tail)) = argv.split_first() else {
        return Err("empty argv; nothing to launch".to_owned());
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(tail)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawning {program}: {e}"))?;
    let pid = child.id().ok_or_else(|| {
        format!("spawning {program}: the child was reaped before its pid was read")
    })?;
    drop(child);
    Ok(LaunchReport::Process { pid, reason })
}

/// Start one detached launch into the transient unit `unit` and report what it
/// produced (#953). Tries the systemd user manager first, and falls back to
/// [`spawn_detached`] exactly when **nothing was started** — `systemd-run`
/// missing, or a `systemd-run` that could not reach the manager (#953 H1). A
/// refusal from a manager that *answered*, and a call whose outcome is unknown,
/// are both returned as-is: retrying by another route risks a second copy of the
/// program (see [`LaunchFailure`]).
///
/// Its only production caller is [`launch_detached`], and that call site is
/// itself `#[cfg(not(test))]` (#964 M-3 review — kept out of test builds so
/// `broker_effect`'s own hermetic tests can't reach the real systemd user
/// manager). Its only test caller is the `system-tests`-gated integration
/// suite in `plugins::tests`, which calls this directly. So a plain
/// `cargo test -p trollshell` (`system-tests` off) compiles neither caller —
/// genuinely unreachable in *that one* build, not dead in any other.
#[cfg_attr(all(test, not(feature = "system-tests")), allow(dead_code))]
pub(super) async fn start_detached(
    plugin_id: &str,
    id: u64,
    unit: &str,
    argv: &[String],
) -> Result<LaunchReport, String> {
    start_detached_with(
        plugin_id,
        id,
        unit,
        argv,
        crate::launch::SYSTEMD_RUN,
        LAUNCH_CALL_TIMEOUT,
    )
    .await
}

/// [`start_detached`] with the `systemd-run` program and its launch-call
/// timeout as parameters (#964 item 3) — the same seam as
/// [`systemd_run_launch_with`], threaded one level up so a test can exercise
/// the *dispatch* decision (never retrying a [`LaunchFailure::Unknown`]), not
/// only the bare classifier. Production reaches this only through
/// [`start_detached`], fixed at `"systemd-run"` / [`LAUNCH_CALL_TIMEOUT`].
async fn start_detached_with(
    plugin_id: &str,
    id: u64,
    unit: &str,
    argv: &[String],
    program: &str,
    timeout: Duration,
) -> Result<LaunchReport, String> {
    if argv.is_empty() {
        return Err("empty argv; nothing to launch".to_owned());
    }
    // The plugin id is spliced into a unit name, so it has to clear the same
    // charset guard the declarative launcher applies to ids read from
    // `plugins.json` (#419). A manifest id is plugin-supplied, so an id that
    // can't be a unit-name segment takes the direct-spawn path rather than
    // smuggling a crafted `--unit=` argument past `systemd-run`.
    if !systemd::is_valid_plugin_id(plugin_id) {
        tracing::warn!(
            plugin = %plugin_id, id,
            "detached launch from a plugin id that is not unit-name safe; spawning directly",
        );
        return spawn_detached(argv, FallbackReason::UnsafePluginId);
    }
    match systemd_run_launch_with(plugin_id, id, unit, argv, program, timeout).await {
        Ok(()) => Ok(LaunchReport::Unit(unit.to_owned())),
        Err(LaunchFailure::NothingStarted(reason, msg)) => {
            tracing::warn!(
                plugin = %plugin_id, id, detail = %msg,
                "systemd user manager unavailable; spawning the detached program directly",
            );
            spawn_detached(argv, reason)
        }
        // #964 item 3: never retried. `Unknown` in particular means the manager
        // may already have taken the start job — retrying here is exactly the
        // action that could produce a second copy of the program, so both
        // failure shapes are surfaced to the plugin as-is.
        Err(LaunchFailure::Refused(msg) | LaunchFailure::Unknown(msg)) => Err(msg),
    }
}

/// Map a detached launch's report onto the wire [`EffectOutcome`] (#953). Pure
/// (no process handle), so the reply a plugin sees is unit-testable.
///
/// `ok` is a **launch** verdict, not an exit status — the host never learns the
/// program's exit status, and the proto documents that split. `output` names
/// what was started so the human (and the plugin's own log line) can find it:
/// the unit for `systemctl --user status`, or the pid on the fallback path.
pub(super) fn launch_outcome(report: &Result<LaunchReport, String>) -> EffectOutcome {
    let (ok, text) = match report {
        Ok(LaunchReport::Unit(unit)) => (true, format!("launched unit {unit}")),
        // #953 L3: name the reason the fallback was taken. Claiming "no
        // systemd-run" for a rejected plugin id would be a false diagnosis —
        // systemd-run was there and simply never consulted.
        Ok(LaunchReport::Process { pid, reason }) => (
            true,
            format!(
                "launched pid {pid} ({}; detached process group)",
                reason.as_str(),
            ),
        ),
        Err(e) => (false, format!("launch failed: {e}")),
    };
    EffectOutcome {
        ok,
        output: Some(truncate_on_char_boundary(&text, RUN_COMMAND_MAX_OUTPUT)),
    }
}

/// Launch a plugin-requested `argv` **independently of the shell** and route the
/// launch verdict back as [`HostMsg::EffectResult`] keyed by `id` (#953).
/// Capability-gated upstream like [`run_command`]; the broker stays on the GTK
/// main thread, so the launch is offloaded to the runtime. The spawned task
/// finishes as soon as the launch verdict is known — it does not live as long as
/// the launched program, which is the whole difference from [`run_command`].
///
/// Under `#[cfg(test)]` the real launch below never runs (#964 M-3 review) —
/// only the capture write does. `broker_effect`'s own hermetic tests
/// (`detached_launch_audit_unit_matches_the_dispatched_unit`,
/// `rejected_plugin_id_records_no_phantom_unit`) need nothing past that
/// capture, and letting the real path run made the *default* `cargo test`
/// start a real transient systemd unit (and, without one, a real detached
/// process) as a side effect of every run — the opposite of "hermetic". No
/// test anywhere in `plugins::tests`, gated or not, drives a detached
/// `RunCommand` through `broker_effect`/`launch_detached`; every test that
/// exercises the launch itself calls [`start_detached`]/`start_detached_with`
/// directly instead, so nothing depends on the spawn below actually firing in
/// a test binary.
///
/// **Honest gap (#964 LOW, second-pass review):** because the whole
/// `#[cfg(not(test))]` block below is compiled out under test, the one-line
/// hop `start_detached(&plugin_id, id, &unit, &argv)` — handing *this*
/// function's `unit`/`argv` on to `start_detached` — is not exercised by any
/// test in either direction: swapping `&unit` here for a literal, or `&argv`
/// for an empty slice, compiles and stays green across the whole suite,
/// `system-tests` included (confirmed: MUT-D in the review). What IS covered,
/// on both sides of this gap, is real: the M-1 pair pins `unit` up through
/// `record_audit`/this function's own parameter on one side, and
/// `start_detached_with`'s `unit` through to the real `--unit=` argv on the
/// other — this one hop, joining them, is the only uncovered link, and it
/// would need an injectable spawner on `launch_detached` itself (mirroring
/// `start_detached`'s `program`/`timeout` seam) to close. Not done here:
/// #964 didn't ask for the chain closed end to end, only for the four named
/// mechanisms, and this hop is a straight pass-through with no branch or
/// transformation in it.
///
/// `unit` has to be owned (`String`, not `&str`): the `#[cfg(not(test))]`
/// block moves it into a `'static` future handed to
/// `hytte::reactive::runtime::handle().spawn`. In a `#[cfg(test)]` build that
/// block is compiled out and `unit` is only ever `.clone()`d for the capture
/// below, so clippy's `needless_pass_by_value` fires *only* in that
/// compilation — silenced narrowly rather than changing the signature the
/// real (non-test) caller needs.
#[cfg_attr(test, allow(clippy::needless_pass_by_value))]
fn launch_detached(
    plugin_id: &str,
    id: u64,
    unit: String,
    argv: Vec<String>,
    outbound: mpsc::Sender<HostMsg>,
) {
    // #964 item 1: captured synchronously, before the launch itself is handed
    // to the background runtime — this is the exact `unit` string
    // `broker_effect` decided on, so a test can compare it against the `unit=`
    // its `record_audit` call logged for the same effect without waiting on
    // (or faking) the async launch that follows.
    #[cfg(test)]
    tests::LAST_DETACHED_DISPATCH_UNIT.with(|cell| *cell.borrow_mut() = Some(unit.clone()));

    #[cfg(not(test))]
    {
        let plugin_id = plugin_id.to_owned();
        hytte::reactive::runtime::handle().spawn(async move {
            let report = start_detached(&plugin_id, id, &unit, &argv).await;
            match &report {
                Ok(LaunchReport::Unit(unit)) => {
                    tracing::info!(plugin = %plugin_id, id, unit = %unit, slice = LAUNCH_SLICE, "plugin detached launch started as a transient user unit");
                }
                Ok(LaunchReport::Process { pid, reason }) => {
                    tracing::info!(plugin = %plugin_id, id, pid, reason = reason.as_str(), "plugin detached launch spawned directly");
                }
                Err(e) => {
                    tracing::warn!(plugin = %plugin_id, id, error = %e, "plugin detached launch failed");
                }
            }
            let outcome = launch_outcome(&report);
            if outbound
                .send(HostMsg::EffectResult { id, outcome })
                .await
                .is_err()
            {
                tracing::debug!(plugin = %plugin_id, id, "plugin gone before detached launch result; dropped");
            }
        });
    }
    // In test builds `plugin_id`/`id`/`argv`/`outbound` are otherwise unused
    // past the capture above — see the doc on this function for why the real
    // launch is deliberately skipped rather than gated some other way.
    #[cfg(test)]
    let _ = (plugin_id, id, argv, outbound);
}

/// Truncate `s` to at most `max` bytes without splitting a UTF-8 code point.
///
/// `pub(super)` since #1165: `wire_map` truncates plugin display strings with
/// the same helper, so the node seam and the effect seam cut on one
/// implementation rather than two that could disagree about what a boundary is.
pub(super) fn truncate_on_char_boundary(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Truncate a plugin-supplied URI to at most 256 bytes for a log or the audit
/// trail, the same as [`truncate_on_char_boundary`], but append `…` when it
/// actually cut something off (#1060 review N1). Without this a cut URI reads
/// as a shorter, complete-looking destination the plugin never actually
/// asked for — recoverable in principle (`MAX_URI_BYTES` is 4096, so a
/// truncated record is reachable, not theoretical) but only if the reader
/// knows to distrust it. Not applied to [`truncate_on_char_boundary`] itself:
/// that helper also bounds captured `RunCommand` output
/// ([`RUN_COMMAND_MAX_OUTPUT`]), which has its own exact-length expectations
/// this marker has no business changing.
fn truncate_uri_for_log(uri: &str) -> String {
    const MAX_LOGGED_URI_BYTES: usize = 256;
    let truncated = truncate_on_char_boundary(uri, MAX_LOGGED_URI_BYTES);
    if truncated.len() < uri.len() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

// ── Persisted effect audit log (#510) ────────────────────────────────────────
//
// Every brokered effect — and every one dropped by capability enforcement (#436)
// or the rate cap (#435) — is appended to a bounded, rotating log file under XDG
// state (`$XDG_STATE_HOME/trollshell/effects-audit.log`), so the host's
// allow/deny decisions are reviewable after the fact rather than only visible in
// live `tracing` output. Writes are handed to one dedicated writer thread over a
// **bounded** queue ([`AuditSink`]), so neither the GTK broker thread nor the
// tokio reader threads block on file IO, and a flood cannot grow the queue.
//
// Dropped effects are the one record a plugin can produce at will — a frame of
// ungranted effects costs it nothing — so they go through a per-plugin budget
// and a global one ([`DropBudgets`]) before they are even formatted, and their
// lines may not use the queue slots kept for `allowed` ones
// ([`AUDIT_ALLOWED_RESERVE`]). That is what stops a drop flood from rotating
// the `allowed` records (the ones the audit exists for) out of both files, or
// from crowding one out of the queue.

/// Total-bytes cap per audit file before rotation (#510). Two files are kept —
/// the live `effects-audit.log` and one rotated `effects-audit.log.1` — so the
/// on-disk footprint is bounded to ~2× this at the effect vocabulary's low,
/// rate-capped write volume.
#[cfg(not(test))]
const MAX_AUDIT_BYTES: u64 = 256 * 1024;

/// How many lines the audit writer's queue holds before a new line is counted
/// as lost instead of queued.
///
/// The queue only fills if the writer thread stalls on the disk, because
/// everything that feeds it is already rate-limited: `allowed` records by the
/// effect rate cap, and every drop-related line by [`AUDIT_DROP_GLOBAL_BURST`]
/// / [`AUDIT_DROP_GLOBAL_PER_SEC`]. 1024 lines is about 130 KiB, under one
/// rotation's worth.
#[cfg(not(test))]
const AUDIT_QUEUE_LINES: usize = 1024;

/// How many of [`AUDIT_QUEUE_LINES`] only an `allowed` line may take.
///
/// A drop-related line is queued only while fewer than
/// `AUDIT_QUEUE_LINES - AUDIT_ALLOWED_RESERVE` lines are waiting, so drop
/// lines never hold more than 768 slots and an `allowed` line is lost only
/// when 256 or more `allowed` lines are already waiting for the writer, i.e.
/// when the writer has stalled on the disk. No drop flood can take its slot.
#[cfg(not(test))]
const AUDIT_ALLOWED_RESERVE: usize = 256;

/// How many dropped-effect records one plugin can have written back to back
/// before [`AUDIT_DROP_PER_SEC`] applies.
///
/// This is the "first N" of a flood frame: a frame of 10 000 ungranted effects
/// writes this many lines, and the next line that plugin gets carries the
/// count of the rest. 16 covers a buggy plugin's honest burst (a few clicks on
/// a control whose capability it forgot) line for line.
const AUDIT_DROP_BURST: u32 = 16;

/// Dropped-effect records per second, per plugin, once the burst is spent: one
/// line every ten seconds.
///
/// A drop line is about 110 bytes, so that is about 40 KiB an hour per
/// flooding plugin, and one flooding plugin needs about half a day to push an
/// `allowed` record out of the live file and the rotated `.1` together. Before
/// this budget each dropped effect wrote a line, and one 16 MiB frame of
/// ungranted effects could rotate both files many times over.
///
/// Nothing is lost by the slow rate: every line carries the count of the drops
/// it stands in for, and the warn latches in `session` already name each
/// mistake once in the journal.
const AUDIT_DROP_PER_SEC: f64 = 0.1;

/// How many drop-related lines, across **every** plugin id together, can be
/// written back to back before [`AUDIT_DROP_GLOBAL_PER_SEC`] applies.
///
/// The per-id budget alone is per *name*, and a name costs nothing: any
/// same-uid client can `Register` as `x1`, `x2`, … and each new id came with a
/// fresh [`AUDIT_DROP_BURST`]. Across [`MAX_TRACKED_DROP_AUDITS`] ids that is
/// about 1.8 MB of lines per refill window, which rotates both audit files and
/// takes the `allowed` records with them. This bucket sits in front of the
/// per-id ones, so cycling names buys nothing.
///
/// 64 is four plugins' whole per-id bursts at once, so a few plugins making
/// the same manifest mistake at startup are still written line for line.
const AUDIT_DROP_GLOBAL_BURST: u32 = 64;

/// Drop-related lines per second across every plugin id once
/// [`AUDIT_DROP_GLOBAL_BURST`] is spent: one line every five seconds, which is
/// two plugins each at its own [`AUDIT_DROP_PER_SEC`].
///
/// At about 110 bytes a line that is about 80 KiB an hour whatever the number
/// of ids, so any drop flood needs over six hours to push an `allowed` record
/// out of the live file and the rotated `.1` together.
const AUDIT_DROP_GLOBAL_PER_SEC: f64 = 0.2;

/// How many plugin ids the per-id budgets track at once.
///
/// An entry is kept only while its bucket is partly spent (the same sweep rule
/// as the effect buckets, see [`TokenBucket::is_full`]), so this binds only if
/// that many ids flood at the same time. A drop from a new id beyond it has no
/// per-id budget to count on, so it joins the global count
/// ([`DropBudgets::global_suppressed`]).
const MAX_TRACKED_DROP_AUDITS: usize = 1024;

/// The host's allow/deny decision on one effect, recorded in the audit log
/// (#510). `Allowed` effects reach the broker; the two `Dropped*` decisions are
/// recorded upstream at their drop sites in [`super::session`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AuditDecision {
    /// Cleared capability enforcement + the rate cap; brokered.
    Allowed,
    /// Dropped: the plugin never declared the required capability (#436).
    DroppedUngranted,
    /// Dropped: the plugin exceeded its effect rate cap (#435).
    DroppedRateCap,
}

impl AuditDecision {
    fn as_str(self) -> &'static str {
        match self {
            AuditDecision::Allowed => "allowed",
            AuditDecision::DroppedUngranted => "dropped(ungranted-capability)",
            AuditDecision::DroppedRateCap => "dropped(rate-cap)",
        }
    }
}

/// The short, stable audit name for an effect kind (#510). Exhaustive over the
/// effect vocabulary so a new variant is a compile error here, mirroring
/// [`Effect::required_capability`](hytte_plugin_proto::Effect::required_capability).
///
/// [`Effect::RunCommand`]'s two spawn modes get **two names** (#953). They share
/// one capability, so [`AuditDecision`] can't tell them apart — but they differ
/// in exactly the way an audit reader cares about: a `RunCommand(detached)` line
/// is a program the shell handed to the user manager and will *not* clean up,
/// so it is the one an after-the-fact review has to reconcile against
/// `systemctl --user list-units 'trollshell-launch-*'`.
///
/// `pub(super)` since #1165: the two drop-warn sites in `session` name the
/// kind with it instead of `Debug`-formatting the whole effect, so one
/// vocabulary of kind names serves the audit log and the journal.
pub(super) fn effect_kind(effect: &Effect) -> &'static str {
    match effect {
        Effect::OpenPage(_) => "OpenPage",
        Effect::Niri(_) => "Niri",
        Effect::Media(_) => "Media",
        Effect::Audio(_) => "Audio",
        Effect::RunCommand { detached: true, .. } => "RunCommand(detached)",
        Effect::RunCommand { .. } => "RunCommand",
        Effect::RaiseOsd { .. } => "RaiseOsd",
        Effect::Notify { .. } => "Notify",
        Effect::RequestConsent { .. } => "RequestConsent",
        Effect::DatasourceQuery { .. } => "DatasourceQuery",
        Effect::DatasourceResult { .. } => "DatasourceResult",
        Effect::OpenUri { .. } => "OpenUri",
    }
}

/// Format one audit line (#510): `<rfc3339> plugin=<id> effect=<kind>
/// decision=<decision>`, plus — for the effects that carry one — the
/// correlation `id=`, an `OpenUri`'s destination as `uri=` (#1060), and for a
/// detached launch the `unit=` and `slice=` it started (#953 M1). Pure
/// (timestamp injected) so the format is unit-testable. A dropped record can
/// also end in ` suppressed=<n>`, which [`record_audit`] appends.
///
/// The audit name `RunCommand(detached)` exists so a reviewer can reconcile the
/// log against `systemctl --user list-units 'trollshell-launch-*'` — which the
/// bare four-field line could not support, because ten launches from one plugin
/// produced ten byte-identical lines and the unit name is keyed on exactly the
/// fields the line omitted. `unit=` closes that; `slice=` names the one command
/// that clears whatever is left (`systemctl --user stop trollshell-launch.slice`).
///
/// `uri=` exists for the same forensic reason (#1060 review N2): before it, the
/// audit log's only trace of an `OpenUri` was `decision=allowed` with no
/// destination, for a refused URI exactly as much as an opened one (this line
/// is written in [`broker_effect`] before [`check_uri`] gets a say — that
/// decision only ever means "cleared capability enforcement + the rate cap"),
/// so "which links did this plugin ask to open" was unanswerable from the audit
/// log alone, refused or not.
///
/// Every interpolated value is either host-built or run through
/// [`sanitize_field`] — the plugin id, the unit name, and now the uri all embed
/// plugin-supplied text, so none of them can inject whitespace or a newline and
/// forge a record.
pub(super) fn format_audit_line(
    ts: &str,
    plugin_id: &str,
    kind: &str,
    decision: AuditDecision,
    effect_id: Option<u64>,
    uri: Option<&str>,
    unit: Option<&str>,
) -> String {
    let id = sanitize_field(plugin_id);
    let d = decision.as_str();
    let mut line = format!("{ts} plugin={id} effect={kind} decision={d}");
    if let Some(effect_id) = effect_id {
        let _ = write!(line, " id={effect_id}");
    }
    if let Some(uri) = uri {
        let _ = write!(line, " uri={}", sanitize_field(uri));
    }
    if let Some(unit) = unit {
        let _ = write!(line, " unit={} slice={LAUNCH_SLICE}", sanitize_field(unit));
    }
    line
}

/// Replace control/whitespace characters with `_` so a value can't inject a
/// newline (and thus a forged log record) into the audit file.
fn sanitize_field(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() || c.is_whitespace() {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// A drop-count line: `<rfc3339> plugin=<id> effect=* decision=dropped
/// suppressed=<n>`, or `plugin=*` for the global count. `effect=*` because the
/// `n` drops can be of any kind and for either drop reason.
///
/// A per-id one closes a run at connection teardown ([`flush_drop_audit`]) or
/// when an entry that still owed one is retired
/// ([`DropBudgets::retire_refilled`]). The `plugin=*` one
/// carries the drops [`DropBudgets::global`] refused, whatever their ids.
fn format_drop_summary(ts: &str, plugin_id: Option<&str>, suppressed: u64) -> String {
    let id = plugin_id.map_or_else(|| "*".to_owned(), sanitize_field);
    format!("{ts} plugin={id} effect=* decision=dropped suppressed={suppressed}")
}

/// The line the writer thread adds when lines were lost before reaching the
/// file: `<rfc3339> plugin=* effect=* decision=lost count=<n>`. "Lost" means
/// there was no room in the queue for them ([`AuditSink::offer`]).
fn format_lost_line(ts: &str, count: u64) -> String {
    format!("{ts} plugin=* effect=* decision=lost count={count}")
}

/// Append one effect decision to the persisted audit log (#510). Non-blocking:
/// formats the line and offers it to the writer thread's bounded queue
/// ([`AuditSink`]), which keeps the file IO and rotation off both the GTK
/// broker thread and the tokio reader threads. A no-op if the audit path can't
/// be resolved (no `$HOME`/`$XDG_STATE_HOME`).
///
/// A **dropped** decision goes through the drop budgets first
/// ([`DropBudgets::admit`]). Past them the record is counted, not formatted:
/// the next drop line its plugin gets ends in ` suppressed=<n>`, or, when the
/// global budget refused it, the next `plugin=*` count line carries it. An
/// `allowed` record is never budgeted, and it may use the queue slots no drop
/// line can (`AUDIT_ALLOWED_RESERVE`). It is already behind the effect rate
/// cap, and it is the record the log exists for. It does offer a pending
/// global count to the global budget first ([`DropBudgets::flush_global`]),
/// so that count does not wait for another drop. It runs on the GTK thread,
/// so it never waits for the budgets' lock: while another thread holds it,
/// the offer is skipped ([`try_with_drop_budgets`]).
///
/// `unit` is the transient unit a detached [`Effect::RunCommand`] is about to
/// start (#953 M1) — `None` for every other effect, and for the drop sites,
/// which never reach a launch.
pub(super) fn record_audit(
    plugin_id: &str,
    effect: &Effect,
    decision: AuditDecision,
    unit: Option<&str>,
) {
    record_audit_at(plugin_id, effect, decision, unit, Instant::now());
}

/// [`record_audit`] with the drop budgets' clock injected, so a test can step
/// past a refill without sleeping.
fn record_audit_at(
    plugin_id: &str,
    effect: &Effect,
    decision: AuditDecision,
    unit: Option<&str>,
    now: Instant,
) {
    let (suppressed, priority) = match decision {
        AuditDecision::Allowed => {
            // #1555: a count the global bucket refused is otherwise written
            // only by a later drop line or connection end. Written first, as
            // the drops it counts came before this record.
            //
            // This runs on the GTK thread for every brokered effect, so it
            // never waits for the budgets' lock: the reader threads take it
            // for every drop, back to back in a flood. While the lock is held
            // the offer is skipped, and the count waits for the next audit
            // event that finds it free, the wait it already has while the
            // global bucket is empty.
            if let Some(suppressed) =
                try_with_drop_budgets(|budgets| budgets.flush_global(now)).flatten()
            {
                emit_drop_count(None, suppressed);
            }
            (0, AuditPriority::Allowed)
        }
        AuditDecision::DroppedUngranted | AuditDecision::DroppedRateCap => {
            let mut own = None;
            for line in with_drop_budgets(|budgets| budgets.admit(plugin_id, now)) {
                match line {
                    DropLine::Record { suppressed } => own = Some(suppressed),
                    DropLine::Count { plugin, suppressed } => {
                        emit_drop_count(plugin.as_deref(), suppressed);
                    }
                }
            }
            let Some(suppressed) = own else {
                return;
            };
            (suppressed, AuditPriority::Drop)
        }
    };
    // #964 item 1: in `#[cfg(test)]` builds `audit_sink()` is hard-wired to
    // `None` (see its doc — tests touch no filesystem), which meant the audit
    // line was never even *formatted* under test, let alone inspectable. The
    // line is now built unconditionally and stashed for the test module
    // before the real (production-only) sink decides whether to persist it,
    // so `broker_effect`'s callers can assert on the exact record it produced
    // — in particular, that a detached launch's `unit=` is the same string
    // the launcher was handed (see `tests::LAST_DETACHED_DISPATCH_UNIT`).
    let uri = audit_effect_uri(effect);
    let mut line = format_audit_line(
        &now_rfc3339(),
        plugin_id,
        effect_kind(effect),
        decision,
        audit_effect_id(effect),
        uri.as_deref(),
        unit,
    );
    if suppressed > 0 {
        let _ = write!(line, " suppressed={suppressed}");
    }
    #[cfg(test)]
    tests::LAST_AUDIT_LINE.with(|cell| *cell.borrow_mut() = Some(line.clone()));
    emit_audit_line(line, priority);
}

/// Which share of the writer's queue a line may use ([`AuditSink::offer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuditPriority {
    /// An `allowed` record: the whole queue, the reserve included.
    Allowed,
    /// A drop record or a drop-count line: everything but the reserve.
    Drop,
}

/// Hand one finished line to the writer. The single exit every audit line
/// takes, so the test capture sees exactly what the file would.
fn emit_audit_line(line: String, priority: AuditPriority) {
    #[cfg(test)]
    tests::AUDIT_CAPTURE.with_borrow_mut(|capture| {
        if let Some(lines) = capture.as_mut() {
            lines.push((line.clone(), priority));
        }
    });
    if let Some(sink) = audit_sink() {
        sink.offer(line, priority);
    }
}

/// Hand one drop-count line ([`format_drop_summary`]) to the writer. Every
/// count line goes out here, whichever of the three triggers wrote it (a drop,
/// an `allowed` record, a connection end), so its priority is written once:
/// [`AuditPriority::Drop`], like the drop records it stands for. A count line
/// never takes a queue slot kept for `allowed` lines.
fn emit_drop_count(plugin_id: Option<&str>, suppressed: u64) {
    emit_audit_line(
        format_drop_summary(&now_rfc3339(), plugin_id, suppressed),
        AuditPriority::Drop,
    );
}

/// One plugin's budget for dropped-effect audit lines.
struct DropAudit {
    /// [`AUDIT_DROP_BURST`] lines, refilled at [`AUDIT_DROP_PER_SEC`].
    bucket: TokenBucket,
    /// Drop records refused by `bucket` since the last line that was written.
    suppressed: u64,
    /// Where this entry is filed in [`DropBudgets::by_refill`].
    refill_key: RefillKey,
}

/// A key of [`DropBudgets::by_refill`]: the instant an entry's bucket will
/// have refilled to its full burst, then a serial that keeps two entries
/// refilling at the same instant apart.
type RefillKey = (Instant, u64);

impl DropAudit {
    /// Spend one of `bucket`'s tokens, if it has one, and move the refill
    /// instant with it. `Some((from, to))`: spent, and the entry's key moved
    /// from `from` to `to`, for the caller to refile it under.
    ///
    /// The new instant is the bucket's own ([`TokenBucket::full_at`]), so the
    /// index and the bucket share one copy of the refill arithmetic. In
    /// effect: [`TokenBucket::allow`] adds back the time since its latest call
    /// at [`AUDIT_DROP_PER_SEC`], capped at the burst, then spends one token.
    /// A bucket that had refilled by `now` is left one token short, so it
    /// refills one token's time (ten seconds) after `now`. One that had not
    /// is one token further from full than it was, so its refill moves one
    /// token's time later. A refused call spends nothing, and the refill
    /// stays where it was. A `now` older than the bucket's latest call counts
    /// as that call's instant (see `allow`).
    fn spend(&mut self, now: Instant) -> Option<(RefillKey, RefillKey)> {
        if !self.bucket.allow(now) {
            return None;
        }
        let from = self.refill_key;
        self.refill_key = (self.bucket.full_at(), from.1);
        Some((from, self.refill_key))
    }
}

/// One drop-related line the budgets let through, for the caller to format.
#[derive(Debug, PartialEq, Eq)]
enum DropLine {
    /// The record's own line. `suppressed` is how many of its plugin's earlier
    /// drop records it stands in for (` suppressed=<n>` when non-zero).
    Record {
        /// Earlier drops of this plugin that got no line.
        suppressed: u64,
    },
    /// A [`format_drop_summary`] line: `plugin: None` is the global count.
    Count {
        /// The id the count belongs to, or `None` for `plugin=*`.
        plugin: Option<String>,
        /// How many drop records the line stands for.
        suppressed: u64,
    },
}

/// Every budget a dropped-effect audit line passes: one global bucket in front
/// of one bucket per plugin id.
///
/// Every drop record ends up in exactly one place: in a written line (a record
/// line counts itself plus its `suppressed=`, a count line its `suppressed=`),
/// in its id's pending [`DropAudit::suppressed`], or in
/// [`global_suppressed`](Self::global_suppressed). So the file plus the two
/// pending counters always add up to every drop, and the line count is bounded
/// by the global bucket whatever the number of ids.
struct DropBudgets {
    /// [`AUDIT_DROP_GLOBAL_BURST`] lines, refilled at
    /// [`AUDIT_DROP_GLOBAL_PER_SEC`]. Every drop-related line spends one,
    /// record and count lines alike, whichever plugin it is for.
    global: TokenBucket,
    /// Drop records with no line yet, counted here because the global bucket
    /// refused the line that would have carried them, or because the per-id
    /// table was full. The next line the global bucket admits is a `plugin=*`
    /// count carrying them (and the records that line was for). With no drop
    /// to write, an `allowed` record or a connection end writes them on their
    /// own ([`flush_global`](Self::flush_global)).
    global_suppressed: u64,
    /// The per-id budgets.
    per_id: std::collections::BTreeMap<String, DropAudit>,
    /// `per_id`'s ids, filed by the instant each one's bucket refills
    /// ([`DropAudit::refill_key`]). The entries due to be retired are the
    /// ones at its front ([`retire_refilled`](Self::retire_refilled)).
    by_refill: std::collections::BTreeMap<RefillKey, String>,
    /// The serial the next tracked id is filed under.
    next_serial: u64,
}

impl DropBudgets {
    fn new_at(now: Instant) -> Self {
        Self {
            global: TokenBucket::new_at(now, AUDIT_DROP_GLOBAL_BURST, AUDIT_DROP_GLOBAL_PER_SEC),
            global_suppressed: 0,
            per_id: std::collections::BTreeMap::new(),
            by_refill: std::collections::BTreeMap::new(),
            next_serial: 0,
        }
    }

    /// Decide what one dropped-effect record of `plugin_id` writes: its own
    /// line, a count line in its place, or nothing (it is counted instead).
    /// Also returns the closing count of any per-id entry the sweep retired.
    ///
    /// This is the whole flood bound. A frame of 10 000 ungranted effects
    /// writes [`AUDIT_DROP_BURST`] lines, then one every ten seconds while the
    /// plugin keeps dropping, each carrying the count it stands in for. Every
    /// one of those spends a global token too, so a flood spread over many ids
    /// writes [`AUDIT_DROP_GLOBAL_BURST`] lines, then one every five seconds.
    /// The connection's end writes whatever its id still owes
    /// ([`flush_drop_audit`]). Both `session` drop sites reach this through
    /// [`record_audit`], so neither needs a per-frame counter of its own.
    fn admit(&mut self, plugin_id: &str, now: Instant) -> Vec<DropLine> {
        let mut lines = Vec::new();
        if !self.per_id.contains_key(plugin_id) {
            // A new id is the one moment the table can grow, so it is the
            // moment to retire the entries that have refilled (#1165 item 4's
            // sweep rule).
            for (id, owed) in self.retire_refilled(now) {
                let count = DropLine::Count {
                    plugin: Some(id),
                    suppressed: owed,
                };
                lines.extend(self.through_global(count, owed, now));
            }
            if self.per_id.len() < MAX_TRACKED_DROP_AUDITS {
                self.track(plugin_id, now);
            }
        }
        let Some(audit) = self.per_id.get_mut(plugin_id) else {
            // The table is full: no per-id budget to count on.
            self.global_suppressed = self.global_suppressed.saturating_add(1);
            return lines;
        };
        let Some((from, to)) = audit.spend(now) else {
            audit.suppressed = audit.suppressed.saturating_add(1);
            return lines;
        };
        let earlier = std::mem::take(&mut audit.suppressed);
        // Refile under the new key. `track` filed the entry and every spend
        // refiles it, so the old key is there. Were it ever missing, the
        // entry is filed anyway, under its own id: an entry left out of the
        // index would never be retired.
        let filed = self.by_refill.remove(&from);
        debug_assert!(filed.is_some(), "{plugin_id} is filed under its key");
        self.by_refill
            .insert(to, filed.unwrap_or_else(|| plugin_id.to_owned()));
        let record = DropLine::Record {
            suppressed: earlier,
        };
        lines.extend(self.through_global(record, earlier.saturating_add(1), now));
        lines
    }

    /// Track `plugin_id` with a fresh budget. A fresh bucket is full, so it is
    /// filed as refilled at `now` until its first spend moves it.
    fn track(&mut self, plugin_id: &str, now: Instant) {
        let refill_key = (now, self.next_serial);
        self.next_serial = self.next_serial.wrapping_add(1);
        self.by_refill.insert(refill_key, plugin_id.to_owned());
        self.per_id.insert(
            plugin_id.to_owned(),
            DropAudit {
                bucket: TokenBucket::new_at(now, AUDIT_DROP_BURST, AUDIT_DROP_PER_SEC),
                suppressed: 0,
                refill_key,
            },
        );
    }

    /// Forget every entry whose bucket has refilled by `now`, and return the
    /// id and pending count of each that still owed one, in id order.
    ///
    /// The rule is #1165 item 4's: a full bucket is indistinguishable from a
    /// fresh one (see [`TokenBucket::is_full`]), so forgetting it changes no
    /// decision, while forgetting a partly spent one would hand its owner a
    /// fresh burst. What #1555 changed is how the entries are found. This used
    /// to walk the whole table, under the lock, on every drop from an id the
    /// table does not track: with the table full that is all 1024 entries, on
    /// every drop of the #1529 cycling-ids flood. Now it reads the entries due
    /// by `now` off the front of [`by_refill`](Self::by_refill), so it asks
    /// about the entries it retires and no others, but for the rounding
    /// below.
    ///
    /// The bucket still has the last word. The filed instant is whole
    /// nanoseconds, read off the bucket by [`DropAudit::spend`]
    /// ([`TokenBucket::full_at`]); the bucket's tokens are `f64`, so the two
    /// can disagree by a rounding. An entry filed as due
    /// that its bucket says is not full yet stays where it is filed, and is
    /// asked again at the next sweep. One whose bucket refilled a rounding
    /// before its filed instant is retired at the first sweep after that
    /// instant, as if the drop had come a rounding earlier.
    ///
    /// The counts come back in id order, the order the walk wrote them in, so
    /// when several retire at once, which of them the global bucket admits is
    /// what it was.
    fn retire_refilled(&mut self, now: Instant) -> Vec<(String, u64)> {
        let per_id = &self.per_id;
        let due: Vec<String> = self
            .by_refill
            .extract_if(..=(now, u64::MAX), |_, id| {
                #[cfg(test)]
                tests::RETIRE_ASKED.with(|asked| asked.set(asked.get() + 1));
                per_id.get(id).is_none_or(|audit| audit.bucket.is_full(now))
            })
            .map(|(_, id)| id)
            .collect();
        let mut owed: Vec<(String, u64)> = due
            .into_iter()
            .filter_map(|id| {
                let audit = self.per_id.remove(&id)?;
                (audit.suppressed > 0).then_some((id, audit.suppressed))
            })
            .collect();
        owed.sort_unstable();
        owed
    }

    /// `plugin_id`'s closing count, if it owes one, through the global bucket.
    /// The per-id budget itself is kept, so a reconnect gets no fresh burst.
    ///
    /// An id that owes nothing offers the global count instead
    /// ([`flush_global`](Self::flush_global)), so a closing count the bucket
    /// refused at one connection's end is written at a later one (#1555).
    fn flush(&mut self, plugin_id: &str, now: Instant) -> Option<DropLine> {
        let owed = self
            .per_id
            .get_mut(plugin_id)
            .map_or(0, |audit| std::mem::take(&mut audit.suppressed));
        if owed == 0 {
            return self.flush_global(now).map(|suppressed| DropLine::Count {
                plugin: None,
                suppressed,
            });
        }
        let count = DropLine::Count {
            plugin: Some(plugin_id.to_owned()),
            suppressed: owed,
        };
        self.through_global(count, owed, now)
    }

    /// The global count on its own, for a `plugin=*` line, if one is owed and
    /// the global bucket admits the line.
    ///
    /// This is how the count reaches the file when no drop follows the
    /// refusal: an `allowed` record ([`record_audit`], while the lock is free)
    /// and a connection end that owes nothing ([`flush`](Self::flush)) each
    /// offer it (#1555). It
    /// spends a global token like every other drop-related line, so the bound
    /// is unchanged, and it checks the count first, so neither of those (which
    /// a plugin can cause at will) spends a token while nothing is owed.
    fn flush_global(&mut self, now: Instant) -> Option<u64> {
        if self.global_suppressed == 0 || !self.global.allow(now) {
            return None;
        }
        Some(std::mem::take(&mut self.global_suppressed))
    }

    /// Spend one global token on `line`, which stands for `records` drop
    /// records. Refused: the records join the global count and nothing is
    /// written. Admitted while the global count is owed: the line becomes the
    /// `plugin=*` count, carrying both.
    fn through_global(&mut self, line: DropLine, records: u64, now: Instant) -> Option<DropLine> {
        if !self.global.allow(now) {
            self.global_suppressed = self.global_suppressed.saturating_add(records);
            return None;
        }
        if self.global_suppressed == 0 {
            return Some(line);
        }
        let owed = std::mem::take(&mut self.global_suppressed);
        Some(DropLine::Count {
            plugin: None,
            suppressed: owed.saturating_add(records),
        })
    }
}

/// The process's [`DropBudgets`], reached only through [`with_drop_budgets`]
/// and [`try_with_drop_budgets`].
#[cfg(not(test))]
static DROP_BUDGETS: std::sync::LazyLock<Mutex<DropBudgets>> =
    std::sync::LazyLock::new(|| Mutex::new(DropBudgets::new_at(Instant::now())));

#[cfg(test)]
thread_local! {
    /// Per thread under `cfg(test)`: see [`with_drop_budgets`].
    static DROP_BUDGETS: RefCell<DropBudgets> = RefCell::new(DropBudgets::new_at(Instant::now()));
}

/// Run `f` on the process's [`DropBudgets`], waiting for the lock.
///
/// Process-wide and keyed by id rather than per connection, on the effect
/// buckets' reasoning (#1165 item 4): a plugin that reconnects must not get a
/// fresh burst of lines. Hence the `Mutex`, which four callers take:
///
/// - both drop sites in `session`, through [`record_audit`], on the tokio
///   reader threads;
/// - the broker's launch-budget drop ([`over_launch_budget`]), through
///   [`record_audit`], on the GTK thread;
/// - a connection's end ([`flush_drop_audit`], from `session`'s
///   `DropAuditFlush` guard), on the tokio thread that drops the connection;
/// - an `allowed` record's offer of the global count ([`record_audit`], #1555),
///   on the GTK thread for every brokered effect. That one goes through
///   [`try_with_drop_budgets`] instead and skips the offer while the lock is
///   held, so it never waits.
///
/// The lock is held for arithmetic only: no line is formatted or sent while it
/// is held. A drop from an id the per-id table does not track also retires the
/// entries that have refilled ([`DropBudgets::retire_refilled`]), reading them
/// off the front of an index kept in refill order: a few lookups, plus one per
/// entry it retires, however full the table is. Until #1555 it walked the
/// whole table, all [`MAX_TRACKED_DROP_AUDITS`] entries of it on every drop
/// of the #1529 cycling-ids flood.
///
/// The longest single hold is a sweep that retires the whole table at once:
/// all [`MAX_TRACKED_DROP_AUDITS`] entries due by the same `now`, which a
/// quiet spell after a flood that filled the table produces. That takes
/// about 200 µs (the #1714 review measured 190–210 µs in release, against
/// 73–88 µs for the old walk over the same table). It is bounded by the cap,
/// and rare: an entry is retired once per time it is tracked, so the sweeps
/// that retire it are paid for by the drops that filled the table.
///
/// A poisoned lock is used as is: the state is counters, and
/// [`flush_drop_audit`] runs from a drop guard, where a second panic would
/// abort the process.
///
/// **Per thread under `cfg(test)`**, so parallel tests do not share the global
/// bucket and each can assert exact line counts. Every test that drives the
/// audit runs that work on its own thread (`#[test]`, or `#[tokio::test]`'s
/// current-thread runtime, which runs spawned tasks on the test's thread).
fn with_drop_budgets<R>(f: impl FnOnce(&mut DropBudgets) -> R) -> R {
    #[cfg(not(test))]
    {
        f(&mut DROP_BUDGETS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }
    #[cfg(test)]
    {
        DROP_BUDGETS.with_borrow_mut(f)
    }
}

/// [`with_drop_budgets`] for a caller that must not wait: `None`, without
/// running `f`, while another caller holds the lock.
///
/// For the GTK thread's offer of the global count on every `allowed` record
/// (#1555). The reader threads take the lock for every drop, back to back in
/// a flood, and a caller that waits for it waits behind them: the #1702
/// review measured up to about 10 ms, while each drop from an untracked id
/// still walked the whole per-id table. The offer is opportunistic, so
/// skipping it costs only time: the count waits for the next audit event that
/// finds the lock free and a global token.
///
/// Under `cfg(test)` the budgets are a per-thread `RefCell`, so "held" means
/// borrowed further up this thread's stack.
fn try_with_drop_budgets<R>(f: impl FnOnce(&mut DropBudgets) -> R) -> Option<R> {
    #[cfg(not(test))]
    {
        lock_unless_held(&DROP_BUDGETS).map(|mut budgets| f(&mut budgets))
    }
    #[cfg(test)]
    {
        DROP_BUDGETS.with(|budgets| {
            budgets
                .try_borrow_mut()
                .ok()
                .map(|mut budgets| f(&mut budgets))
        })
    }
}

/// `mutex`'s guard, or `None` while another caller holds it. A poisoned lock
/// is used as is, as in [`with_drop_budgets`].
fn lock_unless_held<T>(mutex: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// Write the closing count of `plugin_id`'s suppressed drop records, if it owes
/// one and the global budget has room (else the count joins the global one).
/// Called when a connection goes away, from a drop guard in `session`, so a
/// flood that ends with its connection still leaves its size in the file.
///
/// A connection whose id owes nothing writes the pending global count
/// instead, if there is one and the budget has room, so a closing count
/// refused at one connection's end reaches the file at a later one (#1555).
pub(super) fn flush_drop_audit(plugin_id: &str) {
    flush_drop_audit_at(plugin_id, Instant::now());
}

/// [`flush_drop_audit`] with the drop budgets' clock injected, so a test can
/// step past a refill without sleeping.
fn flush_drop_audit_at(plugin_id: &str, now: Instant) {
    if let Some(DropLine::Count { plugin, suppressed }) =
        with_drop_budgets(|budgets| budgets.flush(plugin_id, now))
    {
        emit_drop_count(plugin.as_deref(), suppressed);
    }
}

/// `plugin_id`'s current suppressed count, or `None` with no table entry. For
/// the end-to-end tests that a connection's end flushes it.
#[cfg(test)]
pub(super) fn pending_drop_audit(plugin_id: &str) -> Option<u64> {
    with_drop_budgets(|budgets| budgets.per_id.get(plugin_id).map(|audit| audit.suppressed))
}

/// The plugin's own correlation token for the effects that carry one (#953 M1),
/// so an audit line can be tied to the `EffectResult` that answered it — and,
/// for a detached launch, to the unit named on the same line. `None` for the
/// fire-and-forget effects, which have nothing to correlate.
fn audit_effect_id(effect: &Effect) -> Option<u64> {
    match effect {
        // The two effects whose outcome comes back as a `HostMsg::EffectResult`
        // keyed by this token (#953 M1, #1045).
        Effect::RunCommand { id, .. } | Effect::OpenUri { id, .. } => Some(*id),
        _ => None,
    }
}

/// The destination an [`Effect::OpenUri`] asked to open, truncated the same
/// way the tracing lines are and run through [`sanitize_field`] so it can't
/// inject whitespace and forge a fresh audit record (#1060 review N2). `None`
/// for every other effect kind, which has no comparable plugin-supplied
/// destination worth carrying.
///
/// Called from [`record_audit`], whose call site in [`broker_effect`] runs
/// before [`check_uri`] gets a say — so this is populated whether the launch
/// goes on to succeed, fail, or get refused; the audit log's only other
/// per-effect signal (`decision=`) can't tell those apart, and the refusal
/// itself was already answerable from the journal alone before this existed.
fn audit_effect_uri(effect: &Effect) -> Option<String> {
    match effect {
        Effect::OpenUri { uri, .. } => Some(sanitize_field(&truncate_uri_for_log(uri))),
        _ => None,
    }
}

fn now_rfc3339() -> String {
    rfc3339_secs_z(jiff::Timestamp::now())
}

/// `t` as `YYYY-MM-DDTHH:MM:SSZ`: UTC, whole seconds (the fraction is dropped,
/// floored as chrono's `Secs` format did: jiff's own civil conversion floors a
/// pre-1970 instant too) and a literal `Z`. Byte for byte what
/// chrono's `to_rfc3339_opts(SecondsFormat::Secs, true)` wrote into the audit
/// log before #1697.
fn rfc3339_secs_z(t: jiff::Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The producer end of the audit writer's queue.
///
/// **Bounded**, at `capacity` lines (`AUDIT_QUEUE_LINES` in production). It
/// was an unbounded channel, so a flood of drop records queued a line each for
/// as long as the writer lagged. A line with no room is counted in `lost`
/// instead, and the writer reports the count in one line once it has made room
/// ([`run_audit_writer`]).
///
/// The last `reserve` slots (`AUDIT_ALLOWED_RESERVE`) are for `allowed` lines
/// only ([`AuditPriority`]): a drop-related line is queued only while fewer
/// than `capacity - reserve` lines are waiting. So drop lines never hold more
/// than that, and an `allowed` line is lost only when `reserve` or more
/// `allowed` lines are already waiting, i.e. when the writer has stalled.
struct AuditSink {
    tx: std::sync::mpsc::SyncSender<String>,
    capacity: usize,
    reserve: usize,
    /// Lines claimed and not yet taken by the writer. Claimed before the send
    /// and released after the receive, so it is never below what the channel
    /// holds, and a claim under `capacity` always finds room.
    queued: Arc<std::sync::atomic::AtomicUsize>,
    lost: Arc<std::sync::atomic::AtomicU64>,
}

/// The writer's end of [`AuditSink`]'s queue.
struct AuditQueue {
    rx: std::sync::mpsc::Receiver<String>,
    queued: Arc<std::sync::atomic::AtomicUsize>,
}

impl AuditQueue {
    /// The next line, blocking; `None` once every sender is gone.
    fn recv(&self) -> Option<String> {
        let line = self.rx.recv().ok()?;
        self.queued
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        Some(line)
    }
}

impl AuditSink {
    /// A sink with room for `capacity` lines, the last `reserve` of them for
    /// `allowed` lines only, and the queue the writer drains.
    fn new(capacity: usize, reserve: usize) -> (Self, AuditQueue) {
        let (tx, rx) = std::sync::mpsc::sync_channel(capacity);
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = Self {
            tx,
            capacity,
            reserve: reserve.min(capacity),
            queued: Arc::clone(&queued),
            lost: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        (sink, AuditQueue { rx, queued })
    }

    /// Queue `line` without blocking, within `priority`'s share of the queue,
    /// or count it as lost. A gone writer (its thread exited) counts the same
    /// way: the line is not on disk either way.
    fn offer(&self, line: String, priority: AuditPriority) {
        use std::sync::atomic::Ordering;
        let limit = match priority {
            AuditPriority::Allowed => self.capacity,
            AuditPriority::Drop => self.capacity - self.reserve,
        };
        // Claim the slot first: two producers racing for the last slot of a
        // share can't both get it.
        if self.queued.fetch_add(1, Ordering::AcqRel) >= limit {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            self.note_lost();
            return;
        }
        if self.tx.try_send(line).is_err() {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            self.note_lost();
        }
    }

    fn note_lost(&self) {
        self.lost.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The writer thread's whole loop: append each queued line, and after each one
/// write a single [`format_lost_line`] for whatever was lost since the last.
/// Returns when every sender is gone.
///
/// A plain thread blocking on the queue, not a tokio task. The file IO here is
/// blocking `std::fs` (`create_dir_all`, `metadata`, `rename`, `open`, write)
/// per line, which inside a task pinned a runtime worker for as long as a flood
/// lasted.
fn run_audit_writer(queue: &AuditQueue, log: &AuditLog, lost: &std::sync::atomic::AtomicU64) {
    let append = |line: &str| {
        if let Err(e) = log.append(line) {
            tracing::debug!(error = %e, "effect audit write failed");
        }
    };
    while let Some(line) = queue.recv() {
        append(&line);
        let count = lost.swap(0, std::sync::atomic::Ordering::Relaxed);
        if count > 0 {
            append(&format_lost_line(&now_rfc3339(), count));
        }
    }
}

/// The process-wide audit writer sink, initialized once on first use: resolves
/// the log path and starts the writer thread. `None` if the path can't be
/// resolved or the thread can't start (audit then no-ops).
#[cfg(not(test))]
fn audit_sink() -> Option<&'static AuditSink> {
    static SINK: std::sync::OnceLock<Option<AuditSink>> = std::sync::OnceLock::new();
    SINK.get_or_init(spawn_audit_writer).as_ref()
}

/// Hermetic in unit tests: never resolves a real path or spawns a writer, so the
/// per-connection tests that exercise `enforce_capabilities` / `throttle_effects`
/// touch no filesystem. The audit machinery itself is covered directly below
/// ([`AuditLog`] rotation, [`format_audit_line`], [`run_audit_writer`] over a
/// scratch file), and `tests::AUDIT_CAPTURE` sees every line that would have
/// been offered here.
#[cfg(test)]
fn audit_sink() -> Option<&'static AuditSink> {
    None
}

#[cfg(not(test))]
fn spawn_audit_writer() -> Option<AuditSink> {
    let path = audit_log_path()?;
    let path_str = path.display().to_string();
    let (sink, queue) = AuditSink::new(AUDIT_QUEUE_LINES, AUDIT_ALLOWED_RESERVE);
    let lost = Arc::clone(&sink.lost);
    let log = AuditLog {
        path,
        max_bytes: MAX_AUDIT_BYTES,
    };
    let spawned = std::thread::Builder::new()
        .name("effects-audit".into())
        .spawn(move || run_audit_writer(&queue, &log, &lost));
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "could not start the effect audit writer; audit log off");
        return None;
    }
    tracing::info!(path = %path_str, "effect audit log active");
    Some(sink)
}

/// `$XDG_STATE_HOME/trollshell/effects-audit.log`, falling back to
/// `$HOME/.local/state/…` per the XDG base-dir spec. `None` if neither is set.
#[cfg(not(test))]
fn audit_log_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".local/state"))
        })?;
    Some(base.join("trollshell").join("effects-audit.log"))
}

/// Bounded, rotating append-only audit file (#510). On each append, if adding the
/// line would push the live file past `max_bytes`, the live file is rotated to
/// `<path>.1` (replacing any previous rotation) and a fresh file is started —
/// bounding the on-disk footprint to ~2× `max_bytes`.
struct AuditLog {
    path: PathBuf,
    max_bytes: u64,
}

impl AuditLog {
    /// Append `line` (a newline is added), rotating first if needed. Returns the
    /// underlying IO error on failure (the caller logs it).
    fn append(&self, line: &str) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let incoming = u64::try_from(line.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        self.rotate_if_needed(incoming)?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(f, "{line}")?;
        Ok(())
    }

    fn rotate_if_needed(&self, incoming: u64) -> std::io::Result<()> {
        let current = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        if current > 0 && current.saturating_add(incoming) > self.max_bytes {
            std::fs::rename(&self.path, self.rotated_path())?;
        }
        Ok(())
    }

    fn rotated_path(&self) -> PathBuf {
        let mut p = self.path.clone().into_os_string();
        p.push(".1");
        PathBuf::from(p)
    }
}

#[cfg(test)]
mod tests {
    use super::DatasourceRouter;
    use super::{
        AUDIT_DROP_BURST, AUDIT_DROP_GLOBAL_BURST, AuditPriority, AuditSink, DropAudit,
        DropBudgets, DropLine, MAX_TRACKED_DROP_AUDITS, flush_drop_audit, flush_drop_audit_at,
        record_audit_at, run_audit_writer, with_drop_budgets,
    };
    use super::{
        AuditDecision, AuditLog, CLICK_ORIGIN_WINDOW, EffectOutcome, FORWARDED_ENV, LaunchReport,
        MAX_URI_BYTES, MAX_VOLUME, MIN_VOLUME, PageSurface, RUN_COMMAND_MAX_OUTPUT, UriRefusal,
        anchors_to_click, audit_effect_id, audit_effect_uri, broker_effect, broker_open_page_with,
        broker_open_uri_with, check_uri, clamp_volume, command_outcome, effect_kind,
        filter_forwarded_env, format_audit_line, launch_outcome, launch_with_timeout,
        open_uri_with, page_output, page_surface, start_detached_with, truncate_on_char_boundary,
        truncate_uri_for_log,
    };
    use super::{now_rfc3339, rfc3339_secs_z};
    use crate::plugins::session::TokenBucket;
    use hytte_plugin_proto::{
        AudioAction, ConsentChoices, ConsentDecision, Effect, HostMsg, MediaAction, Mount,
        NiriAction, Page,
    };
    use std::cell::{Cell, RefCell};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    /// The mount a test stamps on a brokered effect whose arm does not route on
    /// one (#1010). `BarLeft` deliberately: if an `OpenPage(PluginSelf)` ever
    /// slipped into one of those tests it would take the *drawer* path — a
    /// no-op with no drawers mounted on a test thread — rather than the dialog
    /// one, which would want a layer surface.
    const ANY_MOUNT: Mount = Mount::BarLeft;

    // #964 item 1: test-only capture of what `record_audit` and
    // `launch_detached` were each told, so a test can assert they agree on the
    // unit name without a real audit file or a real (or even completed)
    // launch — see `record_audit`'s and `launch_detached`'s own call sites for
    // the writes. `pub(super)` so the parent module's `#[cfg(test)]` call
    // sites can reach them as `tests::…`.
    //
    // The `tracing::info!` line for a detached `RunCommand` (#964 M-2 review)
    // is deliberately NOT one of these hand-mirrored cells any more — a
    // second-pass review found that a hand-written capture written next to
    // the macro it describes can drift from it (delete both the macro call
    // and its mirror together and the guard goes green on the exact
    // regression it exists to catch). `rejected_plugin_id_records_no_phantom_unit`
    // now installs a real `tracing_subscriber` and reads the actual formatted
    // line back instead.
    thread_local! {
        pub(super) static LAST_AUDIT_LINE: RefCell<Option<String>> = const { RefCell::new(None) };
        pub(super) static LAST_DETACHED_DISPATCH_UNIT: RefCell<Option<String>> =
            const { RefCell::new(None) };
        /// Every line `emit_audit_line` would have offered the writer, with
        /// the priority it was offered at, while a test holds it `Some` (see
        /// [`capture_audit_with_priority`]); `None` collects nothing.
        pub(super) static AUDIT_CAPTURE: RefCell<Option<Vec<(String, AuditPriority)>>> =
            const { RefCell::new(None) };
        /// How many entries `DropBudgets::retire_refilled` has asked its
        /// bucket about on this thread (see [`asked`]).
        pub(super) static RETIRE_ASKED: Cell<u64> = const { Cell::new(0) };
    }

    /// Clear both #964 capture cells. Every test that reads them starts by
    /// calling this, so a prior test that ran on the same worker thread
    /// (thread-locals are per OS thread, and `cargo test` reuses threads across
    /// tests) can never leave a stale value behind.
    fn reset_captures() {
        LAST_AUDIT_LINE.with(|cell| *cell.borrow_mut() = None);
        LAST_DETACHED_DISPATCH_UNIT.with(|cell| *cell.borrow_mut() = None);
    }

    /// Write `script` to `path` and make it executable — via a **short-lived
    /// child process**, never this process's own `std::fs::write` (#964
    /// HIGH-1 review).
    ///
    /// `std::fs::write` + `set_permissions` leaves a *writable* file
    /// descriptor on `path` open in *this* process between the two calls.
    /// Every other test in the same binary that spawns a process
    /// (`tokio::process::Command`, the re-exec'ing launch tests, …) calls
    /// `fork()` before its own `execve` — and `fork()` duplicates the whole
    /// fd table; `CLOEXEC` closes a descriptor at *exec*, not at fork. If a
    /// concurrent fork lands in the window between this test's `write` and
    /// its own `execve` of the SAME stub path, the forked child inherits our
    /// writable fd, and `execve` on a file that is open for writing anywhere
    /// in the process tree fails with `ETXTBSY` ("text file busy") — silently
    /// misdiagnosed downstream as `FallbackReason::NoSystemdRun`, since
    /// that's exactly what a failed `Command::spawn` looks like to
    /// `systemd_run_launch_with`. Measured: 4 such failures in 50 hermetic
    /// `cargo test -p trollshell` runs across the two stub-writing tests in
    /// this file, 0 in 20 runs before the second site existed.
    ///
    /// Doing the write **and** the chmod inside a child (`sh -c 'cat > "$1"
    /// && chmod 755 "$1"'`, `script` piped over the child's stdin so no shell
    /// quoting of its content is needed) means the writable fd on `path`
    /// never exists in *this* process at all — only in the short-lived
    /// child's own fd table, which is irrelevant to what any *other* fork in
    /// this process inherits.
    fn write_test_stub(path: &std::path::Path, script: &str) {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let mut child = Command::new("sh")
            .arg("-c")
            .arg("cat > \"$1\" && chmod 755 \"$1\"")
            .arg("sh") // $0 — conventionally the program name, unused here
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn the stub-writing child");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(script.as_bytes())
            .expect("write the script to the child's stdin");
        let status = child
            .wait()
            .expect("wait for the stub-writing child to exit");
        assert!(status.success(), "writing the test stub failed: {status:?}");
    }

    #[test]
    fn command_outcome_maps_success_and_stdout() {
        // Trailing newline trimmed; success flag preserved.
        assert_eq!(
            command_outcome(true, b"hello\n"),
            EffectOutcome {
                ok: true,
                output: Some("hello".to_owned()),
            },
        );
        // Empty stdout collapses to None, whatever the exit status.
        assert_eq!(
            command_outcome(false, b""),
            EffectOutcome {
                ok: false,
                output: None,
            },
        );
        assert_eq!(
            command_outcome(true, b"\n\n"),
            EffectOutcome {
                ok: true,
                output: None,
            },
        );
        // Non-zero exit with output: ok=false but the stdout still comes back.
        assert_eq!(
            command_outcome(false, b"partial"),
            EffectOutcome {
                ok: false,
                output: Some("partial".to_owned()),
            },
        );
    }

    #[test]
    fn command_outcome_truncates_long_output() {
        let big = vec![b'x'; RUN_COMMAND_MAX_OUTPUT * 2];
        let out = command_outcome(true, &big).output.expect("output present");
        assert_eq!(out.len(), RUN_COMMAND_MAX_OUTPUT);
    }

    #[test]
    fn audit_timestamp_is_utc_whole_seconds_with_a_literal_z() {
        // Pinned against chrono's `to_rfc3339_opts(Secs, true)` as it was
        // before #1697: no fraction, `Z` rather than `+00:00`, floored.
        let ts = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(
            rfc3339_secs_z(ts("2026-07-24T00:00:00Z")),
            "2026-07-24T00:00:00Z"
        );
        assert_eq!(
            rfc3339_secs_z(ts("2026-12-31T23:59:59.999999999Z")),
            "2026-12-31T23:59:59Z"
        );
        assert_eq!(
            rfc3339_secs_z(ts("2026-07-24T02:30:00.5+02:00")),
            "2026-07-24T00:30:00Z"
        );
        // Before 1970 the fraction floors toward the earlier second.
        assert_eq!(
            rfc3339_secs_z(ts("1969-12-31T23:59:59.5Z")),
            "1969-12-31T23:59:59Z"
        );
        let now = now_rfc3339();
        assert_eq!(now.len(), 20, "{now}");
        assert!(now.ends_with('Z'), "{now}");
    }

    #[test]
    fn truncate_on_char_boundary_never_splits_utf8() {
        // "é" is 2 bytes; a max landing mid-char must back up to a boundary.
        let s = "aééé";
        let t = truncate_on_char_boundary(s, 2);
        assert!(s.starts_with(&t));
        assert_eq!(t, "a"); // byte 2 is mid-é, so back up to byte 1
        // A max at/over the length returns the whole string.
        assert_eq!(truncate_on_char_boundary("abc", 10), "abc");
    }

    #[test]
    fn format_audit_line_shape_and_sanitizes_id() {
        assert_eq!(
            format_audit_line(
                "2026-07-24T00:00:00Z",
                "timer",
                "RunCommand",
                AuditDecision::Allowed,
                None,
                None,
                None,
            ),
            "2026-07-24T00:00:00Z plugin=timer effect=RunCommand decision=allowed",
        );
        // A hostile id with whitespace/newline can't forge a second record.
        let line = format_audit_line(
            "T",
            "bad\nid here",
            "Notify",
            AuditDecision::DroppedRateCap,
            None,
            None,
            None,
        );
        assert!(
            !line.contains('\n'),
            "sanitized id must not inject a newline"
        );
        assert_eq!(
            line,
            "T plugin=bad_id_here effect=Notify decision=dropped(rate-cap)"
        );
    }

    /// #648: the host clamps a plugin-requested level into the wire-documented
    /// `0.0..=1.0` and refuses a non-finite one outright, so an arbitrary `f64`
    /// off the socket can never reach the audio graph as-is.
    #[test]
    fn clamp_volume_bounds_the_level_and_rejects_non_finite() {
        // In range: applied verbatim.
        assert_eq!(clamp_volume(0.42), Some(0.42));
        assert_eq!(clamp_volume(MIN_VOLUME), Some(MIN_VOLUME));
        assert_eq!(clamp_volume(MAX_VOLUME), Some(MAX_VOLUME));
        // Out of range: clamped to the nearest bound, not dropped — the plugin
        // asked to go as loud/quiet as possible and gets exactly that.
        assert_eq!(clamp_volume(5.0), Some(MAX_VOLUME));
        assert_eq!(clamp_volume(-2.0), Some(MIN_VOLUME));
        // Non-finite: no defensible clamp, so refused.
        assert_eq!(clamp_volume(f64::NAN), None);
        assert_eq!(clamp_volume(f64::INFINITY), None);
        assert_eq!(clamp_volume(f64::NEG_INFINITY), None);
    }

    #[test]
    fn effect_kind_names_the_variants() {
        assert_eq!(effect_kind(&Effect::OpenPage(Page::Media)), "OpenPage");
        assert_eq!(
            effect_kind(&Effect::Niri(NiriAction::FocusWindow { id: 1 })),
            "Niri"
        );
        assert_eq!(effect_kind(&Effect::Media(MediaAction::PlayPause)), "Media");
        assert_eq!(
            effect_kind(&Effect::Audio(AudioAction::ToggleMute)),
            "Audio"
        );
        assert_eq!(
            effect_kind(&Effect::RunCommand {
                id: 1,
                argv: vec!["true".to_owned()],
                detached: false,
            }),
            "RunCommand",
        );
        // #953: the detached mode is a distinct audit name — same capability,
        // materially different consequence (a program the shell won't reap).
        assert_eq!(
            effect_kind(&Effect::RunCommand {
                id: 1,
                argv: vec!["foot".to_owned()],
                detached: true,
            }),
            "RunCommand(detached)",
        );
        assert_eq!(
            effect_kind(&Effect::Notify {
                summary: String::new(),
                body: String::new(),
            }),
            "Notify",
        );
        assert_eq!(
            effect_kind(&Effect::open_uri(1, "https://example.invalid/")),
            "OpenUri",
        );
    }

    /// #1045: `OpenUri` carries a correlation token like `RunCommand` does, so
    /// its audit line has to name it — that is what ties a logged open to the
    /// `EffectResult` the plugin got back. The fire-and-forget effects still
    /// have nothing to correlate.
    ///
    /// **Falsified** by dropping `Effect::OpenUri` from `audit_effect_id`'s
    /// arm (it has a `_ => None` catch-all, so that compiles): the first
    /// assertion goes red.
    #[test]
    fn an_open_uri_audit_line_carries_its_correlation_id() {
        let line = format_audit_line(
            "2026-09-10T00:00:00Z",
            "agents",
            effect_kind(&Effect::open_uri(9, "https://example.invalid/")),
            AuditDecision::Allowed,
            audit_effect_id(&Effect::open_uri(9, "https://example.invalid/")),
            None,
            None,
        );
        assert_eq!(
            line,
            "2026-09-10T00:00:00Z plugin=agents effect=OpenUri decision=allowed id=9",
        );
        assert_eq!(
            audit_effect_id(&Effect::Notify {
                summary: String::new(),
                body: String::new(),
            }),
            None,
            "a fire-and-forget effect still has nothing to correlate",
        );
    }

    /// #1060 (review N2): the audit record for `OpenUri` carries the
    /// destination, not just the correlation id — before this, `decision=
    /// allowed` was the entire trace an `OpenUri` left in the audit log, for a
    /// refused URI exactly as much as an opened one. Sanitized the same way
    /// the plugin id and unit fields are (`sanitize_field`), because an
    /// audit-line value can't otherwise contain a space or newline without
    /// forging a fresh `key=value` field into the record.
    ///
    /// **Falsified** by dropping the `uri` field from `format_audit_line`, or
    /// by dropping `Effect::OpenUri`'s arm from `audit_effect_uri` (its
    /// `_ => None` catch-all makes that compile).
    #[test]
    fn an_open_uri_audit_line_carries_its_destination() {
        assert_eq!(
            audit_effect_uri(&Effect::open_uri(9, "https://example.invalid/x?y=1")),
            Some("https://example.invalid/x?y=1".to_owned()),
        );
        assert_eq!(
            audit_effect_uri(&Effect::RunCommand {
                id: 1,
                argv: vec!["true".to_owned()],
                detached: false,
            }),
            None,
            "no other effect kind has a comparable destination to record",
        );
        // A uri with an embedded space can't be allowed to inject a second
        // `key=value` field into the audit line.
        assert_eq!(
            audit_effect_uri(&Effect::open_uri(1, "https://x/a b")),
            Some("https://x/a_b".to_owned()),
        );

        let line = format_audit_line(
            "2026-09-10T00:00:00Z",
            "agents",
            "OpenUri",
            AuditDecision::Allowed,
            Some(9),
            audit_effect_uri(&Effect::open_uri(9, "https://example.invalid/x?y=1")).as_deref(),
            None,
        );
        assert_eq!(
            line,
            "2026-09-10T00:00:00Z plugin=agents effect=OpenUri decision=allowed \
             id=9 uri=https://example.invalid/x?y=1",
        );
    }

    #[test]
    fn audit_log_rotates_and_bounds_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("effects-audit.log");
        let log = AuditLog {
            path: path.clone(),
            max_bytes: 200,
        };
        // Each line ~30 bytes; 100 of them far exceed the 200-byte cap, forcing
        // rotation while keeping the live file bounded.
        for i in 0..100 {
            log.append(&format!("2026-07-24T00:00:00Z line number {i}"))
                .expect("append");
        }
        let live = std::fs::metadata(&path).expect("live file").len();
        assert!(
            live <= 260,
            "live file should stay near the cap, was {live}"
        );
        let rotated = log.rotated_path();
        assert!(rotated.exists(), "a rotated .1 file should exist");
        // The most recent line is in the live file, not lost to rotation.
        let last = std::fs::read_to_string(&path).expect("read live");
        assert!(
            last.contains("line number 99"),
            "live file keeps the newest line"
        );
    }

    #[test]
    fn audit_log_creates_missing_parent_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir
            .path()
            .join("state")
            .join("trollshell")
            .join("effects-audit.log");
        let log = AuditLog {
            path: path.clone(),
            max_bytes: 1024,
        };
        log.append("first").expect("append creates parents");
        let contents = std::fs::read_to_string(&path).expect("read");
        assert_eq!(contents, "first\n");
    }

    // ── Dropped effects can't flood the audit log ────────────────────────────

    /// Run `f` with [`AUDIT_CAPTURE`] on, returning its result and every line
    /// the audit path emitted on this thread meanwhile, each with the queue
    /// priority it was offered at.
    fn capture_audit_with_priority<R>(f: impl FnOnce() -> R) -> (R, Vec<(String, AuditPriority)>) {
        AUDIT_CAPTURE.with_borrow_mut(|capture| *capture = Some(Vec::new()));
        let result = f();
        let lines = AUDIT_CAPTURE
            .with_borrow_mut(Option::take)
            .unwrap_or_default();
        (result, lines)
    }

    /// [`capture_audit_with_priority`] without the priorities.
    fn capture_audit<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
        let (result, lines) = capture_audit_with_priority(f);
        (result, lines.into_iter().map(|(line, _)| line).collect())
    }

    /// **The flood frame.** One render frame carrying 10 000 effects the plugin
    /// never declared the capability for wrote 10 000 audit lines — enough, at
    /// 16 MiB a frame, to rotate both audit files many times over and take every
    /// `allowed` record with them. Now it writes [`AUDIT_DROP_BURST`] lines, and
    /// the connection's teardown writes one more carrying the count of the rest.
    ///
    /// The budgets are per thread under `cfg(test)` (`with_drop_budgets`), so
    /// every test here starts with a full global bucket and can count exactly.
    ///
    /// **Falsified** by making `record_audit_at` skip the budgets
    /// (`let suppressed = 0;`): the frame writes 10 000 lines.
    #[test]
    fn a_frame_of_ten_thousand_ungranted_effects_writes_a_bounded_audit() {
        const ID: &str = "audit-flood-frame";
        let effects = vec![Effect::OpenPage(Page::PowerMenu); 10_000];
        let mut warned = crate::plugins::session::EffectWarnLatch::new();
        let (kept, lines) = capture_audit(|| {
            crate::plugins::session::enforce_capabilities(&[], ID, effects, &mut warned)
        });
        assert!(
            kept.is_empty(),
            "every effect was ungranted, so none is kept"
        );
        assert_eq!(
            lines.len(),
            AUDIT_DROP_BURST as usize,
            "the frame writes the budget's burst and no more: {:?}",
            lines.last(),
        );
        assert!(
            lines.iter().all(|line| line.contains(&format!(
                "plugin={ID} effect=OpenPage decision=dropped(ungranted-capability)"
            )) && !line.contains("suppressed=")),
            "the burst lines are ordinary drop records: {lines:?}",
        );

        let ((), closing) = capture_audit(|| flush_drop_audit(ID));
        let suppressed = 10_000 - u64::from(AUDIT_DROP_BURST);
        assert_eq!(
            closing.len(),
            1,
            "teardown writes one closing line: {closing:?}"
        );
        assert!(
            closing[0].ends_with(&format!(
                " plugin={ID} effect=* decision=dropped suppressed={suppressed}"
            )),
            "it carries the count of every drop the burst did not write: {}",
            closing[0],
        );
        let ((), again) = capture_audit(|| flush_drop_audit(ID));
        assert!(
            again.is_empty(),
            "the count is written once, not on every flush"
        );
    }

    /// The count is never lost while the plugin keeps dropping: the next drop
    /// line the budget admits carries ` suppressed=<n>` for the ones before it.
    /// And the budget survives a teardown flush, so a reconnect gets no fresh
    /// burst.
    ///
    /// **Falsified** by dropping the `" suppressed={suppressed}"` append in
    /// `record_audit_at`: the admitted line has no count. Or by removing the
    /// entry in `DropBudgets::flush`: the post-flush record is written.
    #[test]
    fn the_next_admitted_drop_line_carries_the_suppressed_count() {
        const ID: &str = "audit-suppressed-count";
        let effect = Effect::OpenPage(Page::PowerMenu);
        let t0 = Instant::now();
        let ((), lines) = capture_audit(|| {
            for _ in 0..u64::from(AUDIT_DROP_BURST) + 5 {
                record_audit_at(ID, &effect, AuditDecision::DroppedRateCap, None, t0);
            }
        });
        assert_eq!(lines.len(), AUDIT_DROP_BURST as usize);

        // Ten seconds on, one token has come back.
        let ((), lines) = capture_audit(|| {
            record_audit_at(
                ID,
                &effect,
                AuditDecision::DroppedRateCap,
                None,
                t0 + Duration::from_secs(10),
            );
        });
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].ends_with(" effect=OpenPage decision=dropped(rate-cap) suppressed=5"),
            "the admitted line stands in for the five before it: {}",
            lines[0],
        );

        flush_drop_audit(ID);
        assert_eq!(
            with_drop_budgets(|budgets| budgets.admit(ID, t0 + Duration::from_secs(10))),
            [],
            "a teardown flush keeps the spent budget, so a reconnect gets no fresh burst",
        );
    }

    /// How many drop records one captured audit line stands for: a record line
    /// is itself plus its `suppressed=`, a count line (`effect=*`) just its
    /// `suppressed=`.
    fn records_in(line: &str) -> u64 {
        let suppressed = line
            .rsplit_once(" suppressed=")
            .map_or(0, |(_, n)| n.parse().expect("a numeric count"));
        if line.contains(" effect=* ") {
            suppressed
        } else {
            1 + suppressed
        }
    }

    /// **Cycling ids buys nothing.** The per-id budget alone came fresh with
    /// every new name, and names cost nothing: 1000 made-up ids dropping 20
    /// effects each wrote 16 000 lines, about 1.8 MB, enough to rotate both
    /// files and take the `allowed` records with them. The global bucket in
    /// front holds them to [`AUDIT_DROP_GLOBAL_BURST`] lines, and nothing goes
    /// uncounted: the lines plus the two pending counters add up to every drop.
    /// Once the global bucket refills, the next drop line is the `plugin=*`
    /// count that carries what it refused.
    ///
    /// **Falsified** by having `through_global` return `Some(line)` without
    /// spending a token: the flood writes 16 000 lines.
    #[test]
    fn cycling_ids_cannot_write_past_the_global_drop_budget() {
        const IDS: u64 = 1000;
        const PER_ID: u64 = 20;
        let effect = Effect::OpenPage(Page::PowerMenu);
        let t0 = Instant::now();
        let ((), lines) = capture_audit(|| {
            for n in 0..IDS {
                let id = format!("cycle-{n}");
                for _ in 0..PER_ID {
                    record_audit_at(&id, &effect, AuditDecision::DroppedUngranted, None, t0);
                }
            }
        });
        assert_eq!(
            lines.len(),
            AUDIT_DROP_GLOBAL_BURST as usize,
            "a thousand fresh per-id bursts write one global burst",
        );
        let pending = || {
            with_drop_budgets(|budgets| {
                budgets.global_suppressed
                    + budgets
                        .per_id
                        .values()
                        .map(|audit| audit.suppressed)
                        .sum::<u64>()
            })
        };
        let written: u64 = lines.iter().map(|line| records_in(line)).sum();
        assert_eq!(
            written + pending(),
            IDS * PER_ID,
            "every drop is in a line or a pending count",
        );
        let global = with_drop_budgets(|budgets| budgets.global_suppressed);
        assert!(global > 0, "the flood was refused by the global bucket");

        // Ten seconds on: two global tokens and one of `cycle-0`'s own. Its
        // next drop is admitted by both, and becomes the global count line.
        let ((), lines) = capture_audit(|| {
            record_audit_at(
                "cycle-0",
                &effect,
                AuditDecision::DroppedUngranted,
                None,
                t0 + Duration::from_secs(10),
            );
        });
        let carried = global + 1 + (PER_ID - u64::from(AUDIT_DROP_BURST));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!(
                " plugin=* effect=* decision=dropped suppressed={carried}"
            )),
            "the global count, this record and cycle-0's own four: {}",
            lines[0],
        );
        assert_eq!(with_drop_budgets(|budgets| budgets.global_suppressed), 0);
        assert_eq!(
            written + records_in(&lines[0]) + pending(),
            IDS * PER_ID + 1,
            "still every drop accounted for",
        );
    }

    /// `allowed` records are never budgeted: they are what the audit log is
    /// for, and they are already behind the effect rate cap.
    ///
    /// **Falsified** by budgeting every decision in `record_audit_at`: the
    /// count stops at the burst.
    #[test]
    fn allowed_records_are_never_budgeted() {
        let effect = Effect::OpenPage(Page::PowerMenu);
        let now = Instant::now();
        let ((), lines) = capture_audit(|| {
            for _ in 0..100 {
                record_audit_at(
                    "audit-allowed-unbudgeted",
                    &effect,
                    AuditDecision::Allowed,
                    None,
                    now,
                );
            }
        });
        assert_eq!(lines.len(), 100);
        assert!(lines.iter().all(|line| line.ends_with("decision=allowed")));
    }

    /// The table sweep forgets an entry only once its bucket has refilled (a
    /// full bucket changes no decision), and hands back the count of one that
    /// still owed it, so a flood whose connection never tore down cleanly is
    /// still counted.
    ///
    /// **Falsified** by never retiring (both idle entries stay), and by
    /// removing a different entry than the one `by_refill` named
    /// (`per_id.pop_first()` in `DropBudgets::retire_refilled`: the busy
    /// entry goes).
    #[test]
    fn the_drop_audit_sweep_keeps_spent_budgets_and_closes_refilled_ones() {
        let t0 = Instant::now();
        let mut budgets = DropBudgets::new_at(t0);
        // `idle-owing` spends its whole burst and owes seven more: it refills
        // 160 s on. `idle` spends one token and owes nothing.
        for _ in 0..u64::from(AUDIT_DROP_BURST) + 7 {
            budgets.admit("idle-owing", t0);
        }
        budgets.admit("idle", t0);
        // `busy` spends one five seconds before `idle-owing` refills.
        budgets.admit("busy", t0 + Duration::from_secs(155));
        let owed = budgets.retire_refilled(t0 + Duration::from_secs(160));
        assert_eq!(
            tracked(&budgets),
            ["busy"],
            "only the partly-spent entry is kept",
        );
        assert_eq!(owed, [("idle-owing".to_owned(), 7)]);
    }

    // ── #1555 item 4: a refused count still reaches the file ─────────────────

    /// Every drop record on this thread that is not in a written line yet: the
    /// global count plus every per-id one.
    fn pending_drop_records() -> u64 {
        with_drop_budgets(|budgets| {
            budgets.global_suppressed
                + budgets
                    .per_id
                    .values()
                    .map(|audit| audit.suppressed)
                    .sum::<u64>()
        })
    }

    /// How many records the connection in [`refused_closing_count`] ends
    /// owing.
    const REFUSED_OWED: u64 = 4;

    /// Leave this thread's budgets where #1555 item 4 starts. `id` drops
    /// [`REFUSED_OWED`] records past its own burst, other ids spend the rest of
    /// the global bucket, and `id`'s connection then ends with the global
    /// bucket empty. So its closing count is refused, joins the global count,
    /// and nothing is written for it.
    ///
    /// Returns the instant all of that happened at, and how many drop records
    /// the lines written so far stand for.
    ///
    /// The budgets are fresh at that instant. This thread's may not exist
    /// until after `t0` is read, and a bucket made later than `t0` never moves
    /// its clock back to it (`TokenBucket::allow`), so a test stepping ten
    /// seconds from `t0` would find a token's refill a few microseconds short.
    fn refused_closing_count(id: &str) -> (Instant, u64) {
        let effect = Effect::OpenPage(Page::PowerMenu);
        let t0 = Instant::now();
        with_drop_budgets(|budgets| *budgets = DropBudgets::new_at(t0));
        let ((), lines) = capture_audit(|| {
            for _ in 0..u64::from(AUDIT_DROP_BURST) + REFUSED_OWED {
                record_audit_at(id, &effect, AuditDecision::DroppedUngranted, None, t0);
            }
            for n in 0..AUDIT_DROP_GLOBAL_BURST - AUDIT_DROP_BURST {
                let filler = format!("{id}-filler-{n}");
                record_audit_at(&filler, &effect, AuditDecision::DroppedUngranted, None, t0);
            }
        });
        assert_eq!(
            lines.len(),
            AUDIT_DROP_GLOBAL_BURST as usize,
            "the global bucket is spent",
        );
        let ((), closing) = capture_audit(|| flush_drop_audit_at(id, t0));
        assert!(
            closing.is_empty(),
            "the closing count is refused: {closing:?}"
        );
        assert_eq!(
            with_drop_budgets(|budgets| budgets.global_suppressed),
            REFUSED_OWED,
            "and joins the global count",
        );
        (t0, lines.iter().map(|line| records_in(line)).sum())
    }

    /// **The next record.** A closing count the global bucket refused joined
    /// the global count, and only a later *drop* line could carry it out. So a
    /// flood whose connections all ended with the bucket empty left its last
    /// count out of the file for good. Now an `allowed` record offers the
    /// global count to the global bucket first. While the bucket is empty the
    /// count keeps waiting. Once a token has come back it is written, as the
    /// `plugin=*` count, once.
    ///
    /// **Falsified** by removing the `flush_global` call from
    /// `record_audit_at`'s `Allowed` arm: the count is never written. Or by
    /// taking the count in `DropBudgets::flush_global` without spending a
    /// token: it is written one second on, with the bucket still empty.
    #[test]
    fn a_refused_closing_count_is_written_by_the_next_allowed_record() {
        const ID: &str = "audit-refused-then-allowed";
        let (t0, _) = refused_closing_count(ID);
        let effect = Effect::OpenPage(Page::PowerMenu);
        let allowed = |at| {
            capture_audit(|| {
                record_audit_at("audit-clicked", &effect, AuditDecision::Allowed, None, at);
            })
            .1
        };

        // One second on, a fifth of a token: the record, and no count yet.
        let lines = allowed(t0 + Duration::from_secs(1));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(" plugin=audit-clicked effect=OpenPage decision=allowed"),
            "{}",
            lines[0],
        );
        assert_eq!(
            with_drop_budgets(|budgets| budgets.global_suppressed),
            REFUSED_OWED,
            "the count waits for a token",
        );

        // Ten seconds on, two tokens: the count, then the record.
        let lines = allowed(t0 + Duration::from_secs(10));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!(
                " plugin=* effect=* decision=dropped suppressed={REFUSED_OWED}"
            )),
            "the refused closing count reaches the file: {}",
            lines[0],
        );
        assert!(lines[1].ends_with(" decision=allowed"), "{}", lines[1]);
        assert_eq!(pending_drop_records(), 0, "every drop is in the file");

        let lines = allowed(t0 + Duration::from_secs(20));
        assert_eq!(lines.len(), 1, "the count is written once: {lines:?}");
    }

    /// **The next connection end.** The same refused count, with no effect
    /// brokered or dropped afterwards: the next connection to end writes it,
    /// although it owes nothing of its own. Before, a connection end wrote
    /// only its own id's count, so one that owed nothing wrote nothing.
    ///
    /// **Falsified** by returning `None` from `DropBudgets::flush` when the id
    /// owes nothing, as before: the count is never written.
    #[test]
    fn a_refused_closing_count_is_written_at_the_next_connection_end() {
        const ID: &str = "audit-refused-then-teardown";
        let (t0, _) = refused_closing_count(ID);
        let end = |at| capture_audit(|| flush_drop_audit_at("audit-owes-nothing", at)).1;

        let lines = end(t0 + Duration::from_secs(1));
        assert!(lines.is_empty(), "no token yet: {lines:?}");
        assert_eq!(
            with_drop_budgets(|budgets| budgets.global_suppressed),
            REFUSED_OWED,
        );

        let lines = end(t0 + Duration::from_secs(10));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!(
                " plugin=* effect=* decision=dropped suppressed={REFUSED_OWED}"
            )),
            "the refused closing count reaches the file: {}",
            lines[0],
        );
        assert_eq!(pending_drop_records(), 0, "every drop is in the file");

        let lines = end(t0 + Duration::from_secs(20));
        assert!(lines.is_empty(), "the count is written once: {lines:?}");
    }

    /// While nothing is owed, an `allowed` record and a connection end spend
    /// no global token. A plugin can cause either at will, so if they spent
    /// one on an empty count, a plugin could drain the global bucket and the
    /// next drop records of a real mistake would go into a count instead of
    /// their own lines.
    ///
    /// **Falsified** by spending the token before checking the count in
    /// `DropBudgets::flush_global`: the thousand records and ends drain the
    /// bucket, and none of the drops after them gets a line.
    #[test]
    fn nothing_owed_spends_no_global_drop_token() {
        let effect = Effect::OpenPage(Page::PowerMenu);
        let t0 = Instant::now();
        let ((), lines) = capture_audit(|| {
            for n in 0..1000 {
                record_audit_at("audit-busy", &effect, AuditDecision::Allowed, None, t0);
                flush_drop_audit_at(&format!("audit-gone-{n}"), t0);
            }
        });
        assert_eq!(lines.len(), 1000, "only the allowed records are written");

        let ((), lines) = capture_audit(|| {
            for n in 0..AUDIT_DROP_GLOBAL_BURST {
                let id = format!("audit-drop-{n}");
                record_audit_at(&id, &effect, AuditDecision::DroppedUngranted, None, t0);
            }
        });
        assert_eq!(
            lines.len(),
            AUDIT_DROP_GLOBAL_BURST as usize,
            "the whole global burst is still there: {:?}",
            lines.last(),
        );
    }

    /// **The bound holds.** The two new flush points go through the global
    /// bucket like every drop line, so a plugin that interleaves refused drops,
    /// `allowed` records and connection ends gets no more drop-related lines
    /// than the bucket has tokens. Here a thousand of each, ten seconds after a
    /// refused closing count, write exactly the two lines the two refilled
    /// tokens pay for. Nothing goes uncounted, and once tokens have come back
    /// the next record writes the rest, so every drop record reaches the file.
    ///
    /// **Falsified** by taking the count in `DropBudgets::flush_global`
    /// without spending a token: each `allowed` record after a refused drop
    /// writes a count line of its own.
    #[test]
    fn the_new_flush_points_cannot_write_past_the_global_drop_budget() {
        const ID: &str = "audit-refused-then-interleaved";
        const ROUNDS: u64 = 1000;
        let effect = Effect::OpenPage(Page::PowerMenu);
        let (t0, mut written) = refused_closing_count(ID);
        let total = written + REFUSED_OWED + ROUNDS;

        let t1 = t0 + Duration::from_secs(10);
        let ((), lines) = capture_audit(|| {
            for n in 0..ROUNDS {
                let id = format!("{ID}-{n}");
                record_audit_at(&id, &effect, AuditDecision::DroppedUngranted, None, t1);
                record_audit_at(&id, &effect, AuditDecision::Allowed, None, t1);
                flush_drop_audit_at(&id, t1);
            }
        });
        let (allowed, dropped): (Vec<&String>, Vec<&String>) = lines
            .iter()
            .partition(|line| line.ends_with(" decision=allowed"));
        assert_eq!(allowed.len(), 1000, "every allowed record is written");
        assert_eq!(
            dropped.len(),
            2,
            "two tokens, two drop-related lines: {dropped:?}"
        );
        written += dropped.iter().map(|line| records_in(line)).sum::<u64>();
        assert_eq!(
            written + pending_drop_records(),
            total,
            "every drop is in a line or a pending count",
        );

        let ((), lines) = capture_audit(|| {
            record_audit_at(
                ID,
                &effect,
                AuditDecision::Allowed,
                None,
                t1 + Duration::from_secs(10),
            );
        });
        assert_eq!(lines.len(), 2, "the count, then the record: {lines:?}");
        written += records_in(&lines[0]);
        assert_eq!(written, total, "every drop record has reached the file");
        assert_eq!(pending_drop_records(), 0);
    }

    /// A connection end whose id owes `owed` records of its own while a global
    /// count is pending. `DropBudgets::flush` offers the global count on its
    /// own only for an id that owes nothing. An id that owes a count sends it
    /// through `through_global`, which folds the global count into the same
    /// line. So the end writes one `plugin=*` line carrying both, and nothing
    /// is left pending.
    ///
    /// The setup is [`refused_closing_count`]'s, then a second id drops its
    /// whole burst and `owed` more at the same instant. The global bucket is
    /// still empty, so its burst lines are refused into the global count too,
    /// and `owed` is left as its own count. Its connection ends ten seconds
    /// later, with two global tokens back.
    fn closing_count_while_a_global_count_is_pending(owed: u64) {
        const ID: &str = "audit-refused-then-owing";
        const OWING: &str = "audit-owing-at-its-end";
        let effect = Effect::OpenPage(Page::PowerMenu);
        let (t0, _) = refused_closing_count(ID);
        let ((), lines) = capture_audit(|| {
            for _ in 0..u64::from(AUDIT_DROP_BURST) + owed {
                record_audit_at(OWING, &effect, AuditDecision::DroppedUngranted, None, t0);
            }
        });
        assert!(
            lines.is_empty(),
            "the global bucket is still empty: {lines:?}"
        );
        assert_eq!(super::pending_drop_audit(OWING), Some(owed));
        let global = with_drop_budgets(|budgets| budgets.global_suppressed);
        assert_eq!(
            global,
            REFUSED_OWED + u64::from(AUDIT_DROP_BURST),
            "the refused closing count, and the burst lines the empty bucket refused",
        );

        let ((), lines) =
            capture_audit(|| flush_drop_audit_at(OWING, t0 + Duration::from_secs(10)));
        assert_eq!(lines.len(), 1, "one line for both counts: {lines:?}");
        assert!(
            lines[0].ends_with(&format!(
                " plugin=* effect=* decision=dropped suppressed={}",
                global + owed
            )),
            "the global count and the id's own count of {owed}: {}",
            lines[0],
        );
        assert_eq!(pending_drop_records(), 0, "nothing is left pending");
    }

    /// [`closing_count_while_a_global_count_is_pending`] with a count of
    /// several records.
    ///
    /// **Falsified** by `if owed == 0 || self.global_suppressed > 0 {` in
    /// `DropBudgets::flush`, which takes the id's count and then writes only
    /// the global one: the line is four records short.
    #[test]
    fn a_closing_count_owed_while_a_global_count_is_pending_is_written_with_it() {
        closing_count_while_a_global_count_is_pending(REFUSED_OWED);
    }

    /// [`closing_count_while_a_global_count_is_pending`] with a count of one
    /// record, the edge an off-by-one in `DropBudgets::flush` loses.
    ///
    /// **Falsified** by `if owed <= 1 {` in `DropBudgets::flush`, and by
    /// `if owed == 0 || self.global_suppressed > 0 {`: either way the line is
    /// one record short.
    #[test]
    fn a_closing_count_of_one_owed_while_a_global_count_is_pending_is_written_with_it() {
        closing_count_while_a_global_count_is_pending(1);
    }

    /// **Every drop-related line is offered at `AuditPriority::Drop`.** A
    /// count line stands for drop records, so like them it may not take a
    /// queue slot kept for `allowed` lines (`AUDIT_ALLOWED_RESERVE`), whatever
    /// wrote it. Only an `allowed` record is offered at
    /// `AuditPriority::Allowed`. The capture used to keep only the text, so no
    /// test could see a priority.
    ///
    /// From [`refused_closing_count`]'s state, this writes a `plugin=*` count
    /// from each of its three triggers (a drop, an `allowed` record, a
    /// connection end that owes nothing), a drop record, and an `allowed`
    /// record.
    ///
    /// **Falsified** by offering the count line at `AuditPriority::Allowed` in
    /// `emit_drop_count`, or the drop record at `AuditPriority::Allowed` in
    /// `record_audit_at`.
    #[test]
    fn drop_related_lines_are_offered_at_drop_priority() {
        const ID: &str = "audit-priority";
        const FRESH: &str = "audit-priority-fresh";
        let effect = Effect::OpenPage(Page::PowerMenu);
        let (t0, _) = refused_closing_count(ID);
        let drop_at = |at| {
            record_audit_at(FRESH, &effect, AuditDecision::DroppedUngranted, None, at);
        };
        let t1 = t0 + Duration::from_secs(10);
        let t2 = t1 + Duration::from_secs(6);
        let t3 = t2 + Duration::from_secs(6);
        let ((), lines) = capture_audit_with_priority(|| {
            // Two tokens. The first drop line carries the pending count, the
            // second is the drop's own record, and the third drop is refused
            // into the global count.
            drop_at(t1);
            drop_at(t1);
            drop_at(t1);
            // One token: an `allowed` record writes the count, then itself.
            // The next drop is refused into the global count again.
            record_audit_at(
                "audit-priority-clicked",
                &effect,
                AuditDecision::Allowed,
                None,
                t2,
            );
            drop_at(t2);
            // One token: a connection end that owes nothing writes the count.
            flush_drop_audit_at("audit-priority-gone", t3);
        });
        let expected = [
            (
                " plugin=* effect=* decision=dropped suppressed=5",
                AuditPriority::Drop,
            ),
            (
                " plugin=audit-priority-fresh effect=OpenPage decision=dropped(ungranted-capability)",
                AuditPriority::Drop,
            ),
            (
                " plugin=* effect=* decision=dropped suppressed=1",
                AuditPriority::Drop,
            ),
            (
                " plugin=audit-priority-clicked effect=OpenPage decision=allowed",
                AuditPriority::Allowed,
            ),
            (
                " plugin=* effect=* decision=dropped suppressed=1",
                AuditPriority::Drop,
            ),
        ];
        assert_eq!(lines.len(), expected.len(), "{lines:?}");
        for ((line, priority), (tail, want)) in lines.iter().zip(expected) {
            assert!(line.ends_with(tail), "expected `…{tail}`: {line}");
            assert_eq!(*priority, want, "{line}");
        }
    }

    /// **The GTK thread never waits for the drop budgets.** An `allowed`
    /// record offers the global count on the GTK thread for every brokered
    /// effect, and the reader threads take the budgets for every drop, back to
    /// back in a flood. So the offer takes them only if they are free. While they are held it
    /// is skipped: the `allowed` line is written on its own and the count
    /// stays pending, for the next record that finds them free.
    ///
    /// Under `cfg(test)` the budgets are this thread's `RefCell`, so the test
    /// holds them by recording inside `with_drop_budgets`' closure.
    ///
    /// **Falsified** by taking the budgets with `with_drop_budgets` in
    /// `record_audit_at`'s `Allowed` arm: the record waits for them, which on
    /// this thread's `RefCell` is a borrow panic.
    #[test]
    fn an_allowed_record_skips_the_global_count_while_the_drop_budgets_are_held() {
        const ID: &str = "audit-held";
        let effect = Effect::OpenPage(Page::PowerMenu);
        let (t0, _) = refused_closing_count(ID);
        let t1 = t0 + Duration::from_secs(10);
        let allowed = || {
            capture_audit(|| {
                record_audit_at(
                    "audit-held-clicked",
                    &effect,
                    AuditDecision::Allowed,
                    None,
                    t1,
                );
            })
            .1
        };

        let lines = with_drop_budgets(|_held| allowed());
        assert_eq!(lines.len(), 1, "only the record: {lines:?}");
        assert!(lines[0].ends_with(" decision=allowed"), "{}", lines[0]);
        assert_eq!(
            with_drop_budgets(|budgets| budgets.global_suppressed),
            REFUSED_OWED,
            "the count waits, and the token it would have spent is still there",
        );

        let lines = allowed();
        assert_eq!(lines.len(), 2, "the count, then the record: {lines:?}");
        assert!(
            lines[0].ends_with(&format!(
                " plugin=* effect=* decision=dropped suppressed={REFUSED_OWED}"
            )),
            "{}",
            lines[0],
        );
        assert_eq!(pending_drop_records(), 0);
    }

    /// `lock_unless_held`, the production half of `try_with_drop_budgets`
    /// (the `cfg(test)` budgets are a `RefCell`, so the test above never
    /// reaches it): a held lock is skipped, a free one is taken, and a
    /// poisoned one is used as is, as `with_drop_budgets` does.
    ///
    /// **Falsified** by mapping a poisoned lock to `None`: one panic while the
    /// budgets were held would stop every later offer for good.
    #[test]
    fn lock_unless_held_skips_only_a_held_lock() {
        let mutex = std::sync::Mutex::new(0u32);
        {
            let _held = mutex.lock().expect("a fresh lock");
            assert!(
                super::lock_unless_held(&mutex).is_none(),
                "held: skipped, not waited for",
            );
        }
        *super::lock_unless_held(&mutex).expect("free: taken") += 1;
        assert_eq!(*mutex.lock().expect("a healthy lock"), 1);

        let poisoned = std::sync::Arc::new(std::sync::Mutex::new(7u32));
        let holder = std::sync::Arc::clone(&poisoned);
        std::thread::spawn(move || {
            let _guard = holder.lock().expect("a fresh lock");
            panic!("poison the lock on purpose");
        })
        .join()
        .expect_err("the holder panics");
        assert!(poisoned.is_poisoned());
        assert_eq!(
            super::lock_unless_held(&poisoned).map(|guard| *guard),
            Some(7),
            "poisoned: used as is",
        );
    }

    // ── Seeded adversarial schedules (#1702 review) ──────────────────────────

    /// xorshift64*, so a failing schedule is reproducible from its seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// The global bucket's bound over every window of a run: for every pair of
    /// drop-related lines `i <= j`, written at `times[i]` and `times[j]`,
    /// `j - i + 1 <= AUDIT_DROP_GLOBAL_BURST + AUDIT_DROP_GLOBAL_PER_SEC *
    /// (times[j] - times[i])`.
    fn assert_global_drop_window_bound(times: &[Duration], seed: u64) {
        assert_global_drop_window_bound_stale(times, Duration::ZERO, &format!("seed {seed}"));
    }

    /// [`assert_global_drop_window_bound`] for a run whose calls each read the
    /// clock up to `stale` before the call, as `record_audit` does before it
    /// waits for the lock. `times` are the clock's own instants. The bucket
    /// keeps its clock at the latest `now` it was given, which is at most
    /// `stale` behind, so a window of `times` is at most `stale` longer on the
    /// bucket's clock, and may hold `AUDIT_DROP_GLOBAL_PER_SEC * stale` more
    /// lines.
    ///
    /// One pass: `j - i + 1 <= burst + rate * (t_j - t_i) + slack` is
    /// `v_j - v_i + 1 <= burst + slack` with `v_k = k - rate * t_k`, so each
    /// line is held against the smallest `v` before it.
    fn assert_global_drop_window_bound_stale(times: &[Duration], stale: Duration, context: &str) {
        let burst = f64::from(AUDIT_DROP_GLOBAL_BURST);
        let rate = super::AUDIT_DROP_GLOBAL_PER_SEC;
        let slack = rate * stale.as_secs_f64() + 1e-6;
        // The smallest `v` so far, and the line it belongs to.
        let mut lowest = (f64::INFINITY, 0);
        for (j, (count, &end)) in (0u32..).zip(times).enumerate() {
            let v = f64::from(count) - rate * end.as_secs_f64();
            if v < lowest.0 {
                lowest = (v, j);
            }
            let (low, i) = lowest;
            assert!(
                v - low + 1.0 <= burst + slack,
                "{context}: {} drop-related lines in [{:?}, {end:?}], cap {}",
                j - i + 1,
                times[i],
                burst + rate * end.saturating_sub(times[i]).as_secs_f64() + slack,
            );
        }
    }

    /// **Random schedules keep the bound and the count.** Seeded interleavings
    /// of drops (from a few ids, or from more ids than the 1024-entry table
    /// holds), `allowed` records, connection ends and clock steps. After every
    /// step, the drop records in written lines plus the pending counts equal
    /// the drops so far. Over the whole run, no window holds more drop-related
    /// lines than the global bucket pays for, and every drop-related line is
    /// offered at `AuditPriority::Drop`. And ten quiet seconds later, one
    /// `allowed` record writes whatever global count is left.
    ///
    /// The accounting is what the hand-built tests above can miss: it catches
    /// any path that takes a count and writes a different one.
    ///
    /// **Falsified** by `if owed == 0 || self.global_suppressed > 0 {` or
    /// `if owed <= 1 {` in `DropBudgets::flush` (drops go missing from the
    /// accounting), and by taking the count in `DropBudgets::flush_global`
    /// without spending a token (the window bound breaks).
    #[test]
    fn random_drop_schedules_keep_the_global_bound_and_account_for_every_drop() {
        const SEEDS: u64 = 40;
        const STEPS: usize = 6000;
        let effect = Effect::OpenPage(Page::PowerMenu);
        for seed in 1..=SEEDS {
            let t0 = Instant::now();
            with_drop_budgets(|budgets| *budgets = super::DropBudgets::new_at(t0));
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut t = Duration::ZERO;
            let mut drops = 0u64;
            let mut written = 0u64;
            let mut drop_times = Vec::new();
            // Odd seeds stay inside the per-id table, even ones overflow it.
            let id_space = if seed % 2 == 0 { 1500 } else { 40 };
            for _ in 0..STEPS {
                let id = format!("schedule-{}", rng.below(id_space));
                let at = t0 + t;
                let ((), lines) = capture_audit_with_priority(|| match rng.below(10) {
                    0..=4 => {
                        drops += 1;
                        record_audit_at(&id, &effect, AuditDecision::DroppedUngranted, None, at);
                    }
                    5..=6 => record_audit_at(&id, &effect, AuditDecision::Allowed, None, at),
                    7..=8 => flush_drop_audit_at(&id, at),
                    _ => {
                        // Mostly small steps, now and then a refill's worth.
                        t += if rng.below(8) == 0 {
                            Duration::from_millis(rng.below(12_000))
                        } else {
                            Duration::from_millis(rng.below(300))
                        };
                    }
                });
                for (line, priority) in &lines {
                    if line.ends_with(" decision=allowed") {
                        assert_eq!(*priority, AuditPriority::Allowed, "seed {seed}: {line}");
                        continue;
                    }
                    assert_eq!(*priority, AuditPriority::Drop, "seed {seed}: {line}");
                    drop_times.push(t);
                    written += records_in(line);
                }
                assert_eq!(
                    written + pending_drop_records(),
                    drops,
                    "seed {seed}: every drop is in a written line or a pending count",
                );
            }
            assert_global_drop_window_bound(&drop_times, seed);

            t += Duration::from_secs(10);
            let ((), lines) = capture_audit(|| {
                record_audit_at(
                    "schedule-click",
                    &effect,
                    AuditDecision::Allowed,
                    None,
                    t0 + t,
                );
            });
            written += lines
                .iter()
                .filter(|line| !line.ends_with(" decision=allowed"))
                .map(|line| records_in(line))
                .sum::<u64>();
            assert_eq!(
                with_drop_budgets(|budgets| budgets.global_suppressed),
                0,
                "seed {seed}: the next allowed record writes the global count",
            );
            assert_eq!(written + pending_drop_records(), drops, "seed {seed}");
        }
    }

    /// **A reconnect flood keeps the bound.** The #1529 adversary with
    /// connection ends: 1500 fresh ids (more than the 1024-entry table holds),
    /// 50 ms apart, each dropping 20 effects (past its own burst) with an
    /// `allowed` record after every drop, then ending its connection and one
    /// that owes nothing. Over the 75 s run no
    /// window holds more drop-related lines than the global bucket pays for,
    /// so at most 64 + 0.2 × 75 = 79 in all, and every drop is accounted for.
    ///
    /// **Falsified** by taking the count in `DropBudgets::flush_global` without
    /// spending a token: every `allowed` record after a refused drop writes a
    /// count line.
    #[test]
    fn a_reconnect_flood_keeps_the_global_drop_window_bound() {
        const IDS: u64 = 1500;
        const PER_ID: u64 = 20;
        let effect = Effect::OpenPage(Page::PowerMenu);
        let t0 = Instant::now();
        let mut drop_times = Vec::new();
        let mut written = 0u64;
        for n in 0..IDS {
            let t = Duration::from_millis(50 * n);
            let at = t0 + t;
            let id = format!("reconnect-{n}");
            let ((), lines) = capture_audit(|| {
                for _ in 0..PER_ID {
                    record_audit_at(&id, &effect, AuditDecision::DroppedUngranted, None, at);
                    record_audit_at("reconnect-click", &effect, AuditDecision::Allowed, None, at);
                }
                flush_drop_audit_at(&id, at);
                flush_drop_audit_at("reconnect-other", at);
            });
            for line in lines
                .iter()
                .filter(|line| !line.ends_with(" decision=allowed"))
            {
                drop_times.push(t);
                written += records_in(line);
            }
        }
        assert_global_drop_window_bound(&drop_times, 0);
        assert!(
            drop_times.len() <= 79,
            "{} drop-related lines",
            drop_times.len()
        );
        assert_eq!(written + pending_drop_records(), IDS * PER_ID);
    }

    // ── #1555: retiring refilled entries without walking the table ───────────

    /// How many drop records one [`DropLine`] stands for, as [`records_in`]
    /// counts a written line.
    fn records_of(line: &DropLine) -> u64 {
        match line {
            DropLine::Record { suppressed } => suppressed + 1,
            DropLine::Count { suppressed, .. } => *suppressed,
        }
    }

    /// The ids `budgets` tracks, in id order.
    fn tracked(budgets: &DropBudgets) -> Vec<&str> {
        budgets.per_id.keys().map(String::as_str).collect()
    }

    /// `by_refill` files every tracked entry, and nothing else, at the
    /// instant its bucket refills: full a microsecond after it, not full a
    /// microsecond before. (A microsecond either way, because the filed
    /// instant is whole nanoseconds and the bucket's tokens are `f64`.)
    fn assert_filed(budgets: &DropBudgets, context: &str) {
        let tick = Duration::from_micros(1);
        assert_eq!(
            budgets.by_refill.len(),
            budgets.per_id.len(),
            "{context}: one filed key per entry",
        );
        for (id, audit) in &budgets.per_id {
            let (refill, _) = audit.refill_key;
            assert_eq!(
                budgets.by_refill.get(&audit.refill_key),
                Some(id),
                "{context}: {id} is filed under its own key",
            );
            assert!(
                audit.bucket.is_full(refill + tick),
                "{context}: {id}'s bucket has refilled by its filed instant",
            );
            if let Some(before) = refill.checked_sub(tick) {
                assert!(
                    !audit.bucket.is_full(before),
                    "{context}: {id}'s bucket has not refilled before its filed instant",
                );
            }
        }
    }

    /// The entries [`DropBudgets::retire_refilled`] asks about, counted from
    /// here, so a test can see that a sweep reads the index's front and not
    /// the whole table.
    fn asked() -> u64 {
        RETIRE_ASKED.with(Cell::get)
    }

    /// **Retiring follows the refill order, and a spend moves it.** Three
    /// entries that spent one, three and two tokens refill 10, 30 and 20
    /// seconds on. Each is retired at its own instant and not a nanosecond
    /// before. A fourth token spent by `b` at 25 s moves its refill from 30 s
    /// to 40 s. And an entry whose bucket had already refilled refills one
    /// token's time after its next spend.
    ///
    /// **Falsified** by removing a different entry than the one `by_refill`
    /// named (`per_id.pop_first()` in `DropBudgets::retire_refilled`), by
    /// never retiring, by not refiling an entry when it spends a token (its
    /// filed instant stays where it was), and by filing it a token late
    /// (`TokenBucket::full_at` off by one token).
    #[test]
    fn retiring_follows_the_refill_order_and_a_spend_moves_it() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let just_before = |ms: u64| {
            at(ms)
                .checked_sub(Duration::from_nanos(1))
                .expect("a nanosecond after t0 at least")
        };
        let mut budgets = DropBudgets::new_at(t0);
        budgets.admit("a", t0);
        for _ in 0..3 {
            budgets.admit("b", t0);
        }
        for _ in 0..2 {
            budgets.admit("c", t0);
        }
        assert_filed(&budgets, "three entries");

        assert!(budgets.retire_refilled(just_before(10_000)).is_empty());
        assert_eq!(tracked(&budgets), ["a", "b", "c"], "nothing refilled yet");
        assert!(budgets.retire_refilled(at(10_000)).is_empty());
        assert_eq!(tracked(&budgets), ["b", "c"], "a refills first, at 10 s");
        assert!(budgets.retire_refilled(just_before(20_000)).is_empty());
        assert_eq!(tracked(&budgets), ["b", "c"], "c has not refilled yet");
        assert!(budgets.retire_refilled(at(20_000)).is_empty());
        assert_eq!(tracked(&budgets), ["b"], "c refills at 20 s");

        budgets.admit("b", at(25_000));
        assert_filed(&budgets, "b spent a fourth token");
        assert!(budgets.retire_refilled(at(30_000)).is_empty());
        assert_eq!(tracked(&budgets), ["b"], "b's spend moved it past 30 s");
        assert!(budgets.retire_refilled(just_before(40_000)).is_empty());
        assert_eq!(tracked(&budgets), ["b"], "b's refill is now at 40 s");
        assert!(budgets.retire_refilled(at(40_000)).is_empty());
        assert!(budgets.per_id.is_empty() && budgets.by_refill.is_empty());

        // Spent at 100 s, refilled at 110 s, spent again at 500 s: filed for
        // 510 s, not 120 s.
        budgets.admit("a", at(100_000));
        budgets.admit("a", at(500_000));
        assert_filed(&budgets, "a spent again after its refill");
        assert!(budgets.retire_refilled(just_before(510_000)).is_empty());
        assert_eq!(tracked(&budgets), ["a"]);
        assert!(budgets.retire_refilled(at(510_000)).is_empty());
        assert!(budgets.per_id.is_empty() && budgets.by_refill.is_empty());
    }

    /// **Several counts retire in id order.** Entries that owe a count and
    /// refill in the reverse of their id order come back from one sweep in
    /// id order, the order the whole-table walk wrote them in, so which of
    /// them the global bucket admits is what it was.
    ///
    /// **Falsified** by dropping the sort in `DropBudgets::retire_refilled`.
    #[test]
    fn counts_retired_together_come_back_in_id_order() {
        let t0 = Instant::now();
        let mut budgets = DropBudgets::new_at(t0);
        // `z` refills first (160 s), `m` 5 s later, `a` 10 s later; they owe
        // one, two and three records.
        for (n, id) in (0u64..).zip(["z", "m", "a"]) {
            let at = t0 + Duration::from_secs(5 * n);
            for _ in 0..=u64::from(AUDIT_DROP_BURST) + n {
                budgets.admit(id, at);
            }
        }
        let owed = budgets.retire_refilled(t0 + Duration::from_secs(170));
        assert_eq!(
            owed,
            [
                ("a".to_owned(), 3),
                ("m".to_owned(), 2),
                ("z".to_owned(), 1)
            ]
        );
    }

    /// **The bucket has the last word.** `by_refill` only names the entries
    /// that may have refilled; [`TokenBucket::is_full`] decides. Here an
    /// entry's bucket spends a token behind the index's back, which is what a
    /// rounding between the index's nanoseconds and the bucket's `f64`
    /// tokens would look like, made large: filed as due, not yet full. It
    /// stays, so no partly spent budget is ever forgotten, and is retired
    /// once its bucket says it is full.
    ///
    /// **Falsified** by retiring every due entry without asking its bucket
    /// (the `is_full` check in `DropBudgets::retire_refilled`).
    #[test]
    fn the_bucket_has_the_last_word_on_a_due_entry() {
        let t0 = Instant::now();
        let mut budgets = DropBudgets::new_at(t0);
        assert_eq!(
            budgets.admit("due", t0),
            [DropLine::Record { suppressed: 0 }]
        );
        let audit = budgets.per_id.get_mut("due").expect("tracked");
        assert!(audit.bucket.allow(t0), "a second token, not refiled");

        assert!(
            budgets
                .retire_refilled(t0 + Duration::from_secs(10))
                .is_empty()
        );
        assert_eq!(
            tracked(&budgets),
            ["due"],
            "filed as due, still partly spent"
        );
        assert!(
            budgets
                .retire_refilled(t0 + Duration::from_secs(20))
                .is_empty()
        );
        assert!(budgets.per_id.is_empty() && budgets.by_refill.is_empty());
    }

    /// **A cycling-ids flood keeps the table at the cap, and no sweep walks
    /// it.** The #1529 adversary: every drop from a fresh id, 50 µs apart.
    /// The first [`MAX_TRACKED_DROP_AUDITS`] fill the table. Until the first
    /// of them refills (10 s on), the ids after them find no room and join
    /// the global count. From then on each fresh id retires the entry that
    /// refilled, the oldest and only that one, and takes its slot, so the
    /// table stays full. All the while a sweep asks about the entries that
    /// are due and no others, where the whole-table walk asked about all
    /// 1024 on every one of these drops; and every drop is in a line or a
    /// pending count.
    ///
    /// **Falsified** by never retiring (the fresh ids after 10 s find no
    /// room), by removing a different entry than the one `by_refill` named,
    /// by not refiling an entry when it spends a token (every entry stays
    /// due, and every sweep asks about all of them), and by walking the whole
    /// index again (`extract_if(.., …)` in `DropBudgets::retire_refilled`).
    #[test]
    fn a_cycling_ids_flood_keeps_the_drop_table_at_the_cap() {
        const STEP: Duration = Duration::from_micros(50);
        /// Drops in one token's refill: 10 s at 50 µs a drop.
        const REFILL: usize = 200_000;
        const DROPS: usize = REFILL + 2 * MAX_TRACKED_DROP_AUDITS;
        let t0 = Instant::now();
        let mut budgets = DropBudgets::new_at(t0);
        let mut written = 0u64;
        let mut now = t0;
        for n in 0..DROPS {
            let id = format!("flood-{n}");
            let before = asked();
            written += budgets.admit(&id, now).iter().map(records_of).sum::<u64>();
            let asked = asked() - before;

            let generation = n % REFILL;
            let fresh_slot = generation < MAX_TRACKED_DROP_AUDITS;
            assert_eq!(
                budgets.per_id.contains_key(&id),
                fresh_slot,
                "drop {n}: a fresh id is tracked exactly when a slot is free",
            );
            if n >= MAX_TRACKED_DROP_AUDITS {
                assert_eq!(budgets.per_id.len(), MAX_TRACKED_DROP_AUDITS, "drop {n}");
            }
            if n >= REFILL && fresh_slot {
                let oldest = n - REFILL;
                assert!(
                    !budgets.per_id.contains_key(&format!("flood-{oldest}")),
                    "drop {n}: the entry that refilled is retired",
                );
                if oldest + 1 < MAX_TRACKED_DROP_AUDITS {
                    assert!(
                        budgets
                            .per_id
                            .contains_key(&format!("flood-{}", oldest + 1)),
                        "drop {n}: and the next one, a step short of its refill, is not",
                    );
                }
            }
            assert!(
                asked <= 1,
                "drop {n}: the sweep asked about {asked} entries, one is due at most",
            );
            assert!(
                budgets.by_refill.range(..=(now, u64::MAX)).next().is_none(),
                "drop {n}: nothing due is left filed",
            );
            now += STEP;
        }
        assert_filed(&budgets, "after the flood");
        let pending = budgets.global_suppressed
            + budgets
                .per_id
                .values()
                .map(|audit| audit.suppressed)
                .sum::<u64>();
        let drops = u64::try_from(DROPS).expect("a drop count");
        assert_eq!(written + pending, drops, "every drop is accounted for");
    }

    /// The drop path as it was before #1555, for
    /// [`retiring_matches_the_whole_table_walk_on_random_schedules`] to hold
    /// the index to: a drop from an id the table does not track walks the
    /// whole table and forgets every entry whose bucket has refilled, in id
    /// order, each that still owed a count writing it through the global
    /// bucket. It never reads `by_refill` or `refill_key`, which it leaves
    /// stale; the rest of `DropBudgets` it shares, as nothing else changed.
    fn admit_by_walking(budgets: &mut DropBudgets, plugin_id: &str, now: Instant) -> Vec<DropLine> {
        let mut lines = Vec::new();
        if !budgets.per_id.contains_key(plugin_id) {
            let mut owed = Vec::new();
            budgets.per_id.retain(|id, audit| {
                if !audit.bucket.is_full(now) {
                    return true;
                }
                if audit.suppressed > 0 {
                    owed.push((id.clone(), audit.suppressed));
                }
                false
            });
            for (id, suppressed) in owed {
                let count = DropLine::Count {
                    plugin: Some(id),
                    suppressed,
                };
                lines.extend(budgets.through_global(count, suppressed, now));
            }
            if budgets.per_id.len() < MAX_TRACKED_DROP_AUDITS {
                budgets.per_id.insert(
                    plugin_id.to_owned(),
                    DropAudit {
                        bucket: TokenBucket::new_at(
                            now,
                            AUDIT_DROP_BURST,
                            super::AUDIT_DROP_PER_SEC,
                        ),
                        suppressed: 0,
                        refill_key: (now, 0),
                    },
                );
            }
        }
        let Some(audit) = budgets.per_id.get_mut(plugin_id) else {
            budgets.global_suppressed += 1;
            return lines;
        };
        if !audit.bucket.allow(now) {
            audit.suppressed += 1;
            return lines;
        }
        let earlier = std::mem::take(&mut audit.suppressed);
        let record = DropLine::Record {
            suppressed: earlier,
        };
        lines.extend(budgets.through_global(record, earlier + 1, now));
        lines
    }

    /// Every drop record `budgets` holds that is not in a written line yet:
    /// the global count plus every per-id one.
    fn owed_records(budgets: &DropBudgets) -> u64 {
        budgets.global_suppressed
            + budgets
                .per_id
                .values()
                .map(|audit| audit.suppressed)
                .sum::<u64>()
    }

    /// What [`retire_beside_the_walk`] checks after every step: the index and
    /// the walk hold the same global count and the same number of entries,
    /// and the index files one key per entry.
    fn assert_in_step(indexed: &DropBudgets, walked: &DropBudgets, context: &str) {
        assert_eq!(
            indexed.global_suppressed, walked.global_suppressed,
            "{context}: the global count",
        );
        assert_eq!(
            indexed.per_id.len(),
            walked.per_id.len(),
            "{context}: the table's size",
        );
        assert_eq!(
            indexed.by_refill.len(),
            indexed.per_id.len(),
            "{context}: one filed key per entry",
        );
    }

    /// One seeded schedule run against two budgets: one through
    /// `DropBudgets::admit`, one through the whole-table walk it replaced
    /// ([`admit_by_walking`]).
    ///
    /// - **Ids.** Drops come from 4, 40, 1030 or 1500 ids, by `seed`: a few,
    ///   fewer than the 1024-entry table holds, just past it, and well past
    ///   it.
    /// - **Calls.** Drops are mixed with connection ends, global offers and
    ///   clock steps. A step is mostly small. Now and then it is a token's
    ///   refill or a whole burst's, sometimes it is nothing, and rarely it is
    ///   hours.
    /// - **Staleness.** Each call's `now` is up to `stale` older than the
    ///   schedule's clock, drawn afresh per call. That is what a thread sees
    ///   when it reads the clock before it waits for the lock, as
    ///   `record_audit` does.
    ///
    /// Checked after every step: both answer the same lines, hold the same
    /// global count and the same number of entries, and file one key per
    /// entry. After an untracked drop nothing is left filed as due whose
    /// bucket is full. Every 64 steps: the same entries owe the same counts,
    /// every drop is in a line or a pending count, and `by_refill` files
    /// every entry at its bucket's refill instant ([`assert_filed`]). Over
    /// the run: no window holds more drop-related lines than the global
    /// bucket pays for, stretched by `stale`
    /// ([`assert_global_drop_window_bound_stale`]).
    fn retire_beside_the_walk(seed: u64, stale: Duration) {
        const STEPS: usize = 6000;
        // Room before the first `now`, so a stale one is still an `Instant`.
        let t0 = Instant::now() + stale;
        let mut indexed = DropBudgets::new_at(t0);
        let mut walked = DropBudgets::new_at(t0);
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let stale_ns = u64::try_from(stale.as_nanos()).expect("a staleness in u64 nanoseconds");
        let id_space = [4, 40, 1030, 1500][usize::try_from(seed % 4).expect("below 4")];
        let mut t = Duration::ZERO;
        let (mut drops, mut written) = (0u64, 0u64);
        let mut line_times = Vec::new();
        for step in 0..STEPS {
            let id = format!("walk-{}", rng.below(id_space));
            let now = (t0 + t)
                .checked_sub(Duration::from_nanos(rng.below(stale_ns + 1)))
                .expect("t0 leaves room for a stale now");
            let context = format!("seed {seed} step {step} stale {stale:?}");
            // The drop records each written line stands for.
            let lines: Vec<u64> = match rng.below(10) {
                0..=5 => {
                    drops += 1;
                    let untracked = !indexed.per_id.contains_key(&id);
                    let lines = indexed.admit(&id, now);
                    assert_eq!(
                        lines,
                        admit_by_walking(&mut walked, &id, now),
                        "{context}: a drop from {id}",
                    );
                    if untracked {
                        for (_, due) in indexed.by_refill.range(..=(now, u64::MAX)) {
                            assert!(
                                !indexed.per_id[due].bucket.is_full(now),
                                "{context}: {due} is due and full, and still filed",
                            );
                        }
                    }
                    lines.iter().map(records_of).collect()
                }
                6 => {
                    let line = indexed.flush(&id, now);
                    assert_eq!(
                        line,
                        walked.flush(&id, now),
                        "{context}: {id}'s connection ends",
                    );
                    line.iter().map(records_of).collect()
                }
                7 => {
                    let count = indexed.flush_global(now);
                    assert_eq!(
                        count,
                        walked.flush_global(now),
                        "{context}: an allowed record offers the global count",
                    );
                    count.into_iter().collect()
                }
                _ => {
                    t += match rng.below(64) {
                        0 => Duration::from_secs(3600 * (1 + rng.below(6))),
                        1..=4 => Duration::from_millis(rng.below(200_000)),
                        5..=16 => Duration::from_millis(rng.below(12_000)),
                        17..=20 => Duration::ZERO,
                        _ => Duration::from_millis(rng.below(300)),
                    };
                    Vec::new()
                }
            };
            for records in lines {
                written += records;
                line_times.push(t);
            }
            assert_in_step(&indexed, &walked, &context);
            if step % 64 == 0 || step + 1 == STEPS {
                assert!(
                    indexed
                        .per_id
                        .iter()
                        .map(|(id, audit)| (id, audit.suppressed))
                        .eq(walked
                            .per_id
                            .iter()
                            .map(|(id, audit)| (id, audit.suppressed))),
                    "{context}: the same entries, owing the same",
                );
                assert_eq!(
                    written + owed_records(&indexed),
                    drops,
                    "{context}: every drop is in a written line or a pending count",
                );
                assert_filed(&indexed, &context);
            }
        }
        assert_global_drop_window_bound_stale(&line_times, stale, &format!("seed {seed}"));
    }

    /// **The index decides exactly what the walk did.** Twenty-four seeds of
    /// [`retire_beside_the_walk`], every `now` in order. Every call answers
    /// the same lines, and the two hold the same entries owing the same
    /// counts and the same global count, step for step. So retiring off the
    /// index changes nothing the bound or the accounting rest on: the same
    /// lines, at the same moments, in the same order. And `by_refill` files
    /// every entry at its bucket's refill instant throughout.
    ///
    /// **Falsified** by removing a different entry than the one `by_refill`
    /// named (`per_id.pop_first()` in `DropBudgets::retire_refilled`), by
    /// never retiring, and by not refiling an entry when it spends a token
    /// (`assert_filed`). Not by dropping the sort: these schedules do not
    /// retire two owing entries out of id order in one sweep, which
    /// [`counts_retired_together_come_back_in_id_order`] does on purpose.
    #[test]
    fn retiring_matches_the_whole_table_walk_on_random_schedules() {
        for seed in 1..=24 {
            retire_beside_the_walk(seed, Duration::ZERO);
        }
    }

    /// **Out-of-order `now`s change nothing.** `record_audit` reads the clock
    /// before it waits for the budgets' lock, and one id reaches the budgets
    /// both from its reader task and from the GTK thread's launch-budget
    /// drop, so a call can bring a `now` older than one the budgets have
    /// already seen. Here every call's `now` is up to 5 µs, 500 µs or 50 ms
    /// stale ([`retire_beside_the_walk`], twenty-four seeds each). The index
    /// still decides exactly what the walk does and files every entry at its
    /// bucket's refill instant. The global bucket admits no more than its
    /// burst plus its rate over the window, with the window stretched by the
    /// staleness and nothing more.
    ///
    /// Until `TokenBucket::allow` kept its clock at the latest `now`, a stale
    /// `now` moved the clock back. That moved a bucket's refill earlier and
    /// left its entry filed late. At 50 ms stale, 9 of 200 seeds kept an
    /// entry the walk had retired (#1714 review).
    ///
    /// **Falsified** by `self.last = now` in `TokenBucket::allow`.
    #[test]
    fn retiring_matches_the_walk_when_nows_arrive_out_of_order() {
        for stale in [
            Duration::from_micros(5),
            Duration::from_micros(500),
            Duration::from_millis(50),
        ] {
            for seed in 1..=24 {
                retire_beside_the_walk(seed, stale);
            }
        }
    }

    /// **A stale `now` buys the global bucket nothing.** Calls reach the
    /// global drop bucket out of order (see
    /// [`retiring_matches_the_walk_when_nows_arrive_out_of_order`]). Fed one
    /// call every 100 µs for a minute, each with a `now` up to 1 ms older
    /// than the clock, the bucket admits no more than its burst plus a
    /// minute of its rate: 64 + 0.2 × 60 = 76.
    ///
    /// **Falsified** by `self.last = now` in `TokenBucket::allow`. That moves
    /// the bucket's clock back to each stale `now`, so the next call is
    /// credited the same stretch again.
    #[test]
    fn stale_nows_buy_the_global_drop_bucket_no_tokens() {
        const CALLS: u32 = 600_000;
        const EVERY: Duration = Duration::from_micros(100);
        const STALE_NS: u64 = 1_000_000;
        let t0 = Instant::now() + Duration::from_nanos(STALE_NS);
        let mut bucket = TokenBucket::new_at(
            t0,
            AUDIT_DROP_GLOBAL_BURST,
            super::AUDIT_DROP_GLOBAL_PER_SEC,
        );
        let mut rng = Rng(7);
        let mut admitted = 0u32;
        for n in 0..CALLS {
            let now = (t0 + EVERY * n)
                .checked_sub(Duration::from_nanos(rng.below(STALE_NS + 1)))
                .expect("t0 leaves room for a stale now");
            admitted += u32::from(bucket.allow(now));
        }
        // The clock's last reading is the bucket's whole refill.
        let bound = f64::from(AUDIT_DROP_GLOBAL_BURST)
            + super::AUDIT_DROP_GLOBAL_PER_SEC * (EVERY * (CALLS - 1)).as_secs_f64();
        assert!(
            f64::from(admitted) <= bound,
            "{admitted} lines in a minute, bound {bound}",
        );
    }

    /// Nanosecond percentiles of `samples` (sorted in place), as one line.
    fn percentiles(samples: &mut [u64]) -> String {
        samples.sort_unstable();
        // Nearest rank, in thousandths: a sample, never an interpolation.
        let at = |permille: usize| {
            let rank = (samples.len() * permille).div_ceil(1000);
            samples[rank.clamp(1, samples.len()) - 1]
        };
        format!(
            "n {} p50 {} ns, p99 {} ns, p99.9 {} ns, max {} ns",
            samples.len(),
            at(500),
            at(990),
            at(999),
            samples.last().copied().unwrap_or(0),
        )
    }

    /// **How long a drop holds the budgets' lock under the #1529 flood**
    /// (#1555). Not a check: it prints timings, so it is `#[ignore]`d and run
    /// by hand, in release, on an otherwise quiet machine:
    ///
    /// ```text
    /// cargo test --release -p trollshell --lib cycling_ids_flood_lock_hold -- --ignored --nocapture
    /// ```
    ///
    /// The flood is the #1529 adversary: every drop from a fresh plugin id,
    /// back to back, with a clock that moves 50 µs a drop. The first
    /// [`super::MAX_TRACKED_DROP_AUDITS`] fill the per-id table; from then on
    /// every drop is from an id the table does not track, and from ten
    /// seconds in (the first entries' refill) each one also retires the entry
    /// that refilled and takes its slot, so the table stays at the cap. A
    /// second thread meanwhile takes the same lock every 200 µs for a tracked
    /// id, the launch-budget drop on the GTK thread, and its wait is timed
    /// too.
    #[test]
    #[ignore = "a timing, not a check: run by hand in release, see the doc"]
    fn cycling_ids_flood_lock_hold() {
        const DROPS: u32 = 400_000;
        const STEP: Duration = Duration::from_micros(50);
        let ids: Vec<String> = (0..DROPS).map(|n| format!("flood-{n}")).collect();
        let t0 = Instant::now();
        let budgets = std::sync::Mutex::new(super::DropBudgets::new_at(t0));
        let done = std::sync::atomic::AtomicBool::new(false);
        let (mut holds, mut waits, tracked) = std::thread::scope(|scope| {
            let launch = scope.spawn(|| {
                let mut waits = Vec::new();
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_micros(200));
                    let asked = Instant::now();
                    let mut guard = budgets.lock().expect("lock");
                    waits.push(u64::try_from(asked.elapsed().as_nanos()).unwrap_or(u64::MAX));
                    std::hint::black_box(guard.admit("launch-budget", t0));
                }
                waits
            });
            let mut holds = Vec::with_capacity(ids.len());
            let mut now = t0;
            for id in &ids {
                let mut guard = budgets.lock().expect("lock");
                let start = Instant::now();
                let lines = guard.admit(id, now);
                let held = start.elapsed();
                drop(guard);
                std::hint::black_box(lines);
                holds.push(u64::try_from(held.as_nanos()).unwrap_or(u64::MAX));
                now += STEP;
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            let waits = launch.join().expect("the launch thread");
            let tracked = budgets.lock().expect("lock").per_id.len();
            (holds, waits, tracked)
        });
        let mut flood = holds.split_off(super::MAX_TRACKED_DROP_AUDITS);
        println!("table at the end: {tracked} entries");
        println!("fill ({} drops): {}", holds.len(), percentiles(&mut holds));
        println!("flood hold: {}", percentiles(&mut flood));
        println!("launch-budget wait: {}", percentiles(&mut waits));
    }

    /// **The bounded queue.** A line that meets a full queue is counted, not
    /// queued, and the writer reports the count in one `decision=lost` line
    /// right after the next line it drains, when there is room again. Before,
    /// the channel was unbounded and a flood queued a line each in memory for
    /// as long as the writer lagged.
    ///
    /// **Falsified** by making `offer` block or queue unboundedly (the overflow
    /// count stays 0 and all five lines land), or by dropping the writer's
    /// `lost` report (the middle line is missing).
    #[test]
    fn a_full_audit_queue_counts_its_overflow_and_reports_it_once_room_returns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("effects-audit.log");
        let log = AuditLog {
            path: path.clone(),
            max_bytes: 1024 * 1024,
        };
        let (sink, queue) = AuditSink::new(2, 0);
        for line in ["a", "b", "c", "d", "e"] {
            sink.offer(line.to_owned(), AuditPriority::Drop);
        }
        let lost = std::sync::Arc::clone(&sink.lost);
        assert_eq!(lost.load(std::sync::atomic::Ordering::Relaxed), 3);
        // Every sender gone, so the writer drains what was queued and returns.
        drop(sink);
        run_audit_writer(&queue, &log, &lost);

        let contents = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], "a");
        assert!(
            lines[1].ends_with(" plugin=* effect=* decision=lost count=3"),
            "the overflow is reported once, after the first line drained: {lines:?}",
        );
        assert_eq!(lines[2], "b");
        assert_eq!(
            lost.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the reported count is reset",
        );
    }

    /// **The reserve.** Drop lines stop at `capacity - reserve`, so however
    /// many arrive, `allowed` lines still find room: here eight of ten drop
    /// lines are lost and both `allowed` lines are queued. The guarantee is
    /// exactly that much and no more: once `reserve` `allowed` lines are
    /// waiting, the next one is lost too, which takes a writer stalled on the
    /// disk rather than a flood.
    ///
    /// **Falsified** by giving `AuditPriority::Drop` the whole queue in
    /// `offer`: the drop lines fill it and both `allowed` lines are lost.
    #[test]
    fn a_drop_flood_cannot_take_the_queue_slots_kept_for_allowed_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("effects-audit.log");
        let log = AuditLog {
            path: path.clone(),
            max_bytes: 1024 * 1024,
        };
        let (sink, queue) = AuditSink::new(4, 2);
        for n in 0..10 {
            sink.offer(format!("drop {n}"), AuditPriority::Drop);
        }
        sink.offer("allowed 0".to_owned(), AuditPriority::Allowed);
        sink.offer("allowed 1".to_owned(), AuditPriority::Allowed);
        // The queue is full now, with `reserve` allowed lines waiting.
        sink.offer("allowed 2".to_owned(), AuditPriority::Allowed);
        let lost = std::sync::Arc::clone(&sink.lost);
        assert_eq!(lost.load(std::sync::atomic::Ordering::Relaxed), 9);
        drop(sink);
        run_audit_writer(&queue, &log, &lost);

        let contents = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert_eq!(lines[0], "drop 0");
        assert!(lines[1].ends_with(" decision=lost count=9"), "{lines:?}");
        assert_eq!(&lines[2..], ["drop 1", "allowed 0", "allowed 1"]);
    }

    // ── #964: four detached-launch mechanisms PR #960's review found unpinned ──

    /// #964 item 1 (M1's residue): the unit `broker_effect` allocates for a
    /// detached launch is handed to BOTH `record_audit` (as its
    /// `unit=`/`slice=`) and the launcher — nothing before this test enforced
    /// they stay the same string. Captures both synchronously (no need to
    /// await, or fake, the background launch itself: `launch_detached` stashes
    /// its `unit` parameter before it ever calls `.spawn`) and compares.
    ///
    /// Falsifies the exact M1 defect the second-pass review reproduced by
    /// hand: passing `record_audit` a `None`, or a freshly-reallocated name,
    /// instead of the string `launch_detached` actually receives.
    #[test]
    fn detached_launch_audit_unit_matches_the_dispatched_unit() {
        reset_captures();
        let (tx, _rx) = mpsc::channel::<HostMsg>(4);
        let router = DatasourceRouter::default();

        broker_effect(
            "caw",
            &Effect::RunCommand {
                id: 42,
                argv: vec!["true".to_owned()],
                detached: true,
            },
            ANY_MOUNT,
            &tx,
            &router,
        );

        let audit_line = LAST_AUDIT_LINE
            .with(|cell| cell.borrow().clone())
            .expect("a detached RunCommand must record an audit line");
        let dispatched_unit = LAST_DETACHED_DISPATCH_UNIT
            .with(|cell| cell.borrow().clone())
            .expect("a detached RunCommand must reach launch_detached");
        let audit_unit = audit_line
            .split("unit=")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or_else(|| panic!("audit line carries no unit=: {audit_line}"));

        assert_eq!(
            audit_unit, dispatched_unit,
            "the audit unit= must be the exact string the launcher was handed \
             (audit line: {audit_line:?})",
        );
    }

    /// #964 item 1, second hop (M-1 review): the unit `start_detached` is
    /// handed is the unit that reaches `--unit=` in the argv `systemd-run` is
    /// actually invoked with. `detached_launch_audit_unit_matches_the_dispatched_unit`
    /// above pins `record_audit` ⇄ `launch_detached`'s *parameter*; the M1
    /// defect reintroduced one hop lower, inside the argv builder call itself,
    /// left that test green (and green on a CI sandbox with no user manager,
    /// where the gated system-tests suite's behavioural check also can't see
    /// it) — this closes that hop by reading the argv a stub actually received
    /// back off disk, using the same injectable-program seam item 3 already
    /// added, so it stays hermetic.
    #[tokio::test]
    async fn the_dispatched_unit_reaches_the_systemd_run_argv() {
        let dir = tempfile::tempdir().expect("tempdir");
        let argv_file = dir.path().join("argv");
        let stub = dir.path().join("stub.sh");
        write_test_stub(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
                argv_file.display()
            ),
        );

        let unit = "trollshell-launch-ts964-argv-7.service";
        let report = start_detached_with(
            "caw",
            7,
            unit,
            &["true".to_owned()],
            stub.to_str().expect("tempdir path is UTF-8"),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(report, Ok(LaunchReport::Unit(unit.to_owned())));

        let argv = std::fs::read_to_string(&argv_file).expect("the stub recorded its argv");
        assert!(
            argv.lines().any(|a| a == format!("--unit={unit}")),
            "the unit handed to start_detached must be the one systemd-run is \
             asked for: {argv}",
        );
    }

    /// #964 item 2: `is_valid_plugin_id` is now checked before
    /// `allocate_launch_unit` runs for the audit record (see `broker_effect`),
    /// so a plugin id that can't be a unit-name segment never logs a phantom
    /// `unit=`/`slice=` for a unit `start_detached` never actually asks
    /// systemd to create — it takes the direct-spawn fallback instead
    /// (`FallbackReason::UnsafePluginId`).
    ///
    /// #964 MEDIUM-1 review: the tracing half of this used to assert on a
    /// hand-mirrored `TRACING_UNIT` cell written three lines from the
    /// `tracing::info!` call it stood in for — so deleting the macro call
    /// *and* its mirror together (exactly what "simplifying"
    /// `dispatch_detached_run_command` back to one code path would do) left
    /// this test green on the very regression it was filed to catch. It now
    /// installs a real subscriber
    /// ([`hytte_config::test_support::capture`]) and reads the actual
    /// recorded fields back — the same fidelity `LAST_AUDIT_LINE` already had
    /// for the audit line — so deleting the macro call this time takes the
    /// assertion's evidence with it.
    ///
    /// #1256: uses the shared harness rather than a scoped `with_default` of
    /// its own — a subscriber-less sibling test hitting the same callsite
    /// first can otherwise cache it `Interest::never()` process-wide and
    /// leave this capture blind, which is what made it flake 1-3% on main.
    #[test]
    fn rejected_plugin_id_records_no_phantom_unit() {
        reset_captures();
        let (tx, _rx) = mpsc::channel::<HostMsg>(4);
        let router = DatasourceRouter::default();

        let (captured, _guard) = hytte_config::test_support::capture();
        broker_effect(
            "my plugin",
            &Effect::RunCommand {
                id: 1,
                argv: vec!["true".to_owned()],
                detached: true,
            },
            ANY_MOUNT,
            &tx,
            &router,
        );

        let audit_line = LAST_AUDIT_LINE
            .with(|cell| cell.borrow().clone())
            .expect("even a rejected id's effect is still audited");
        assert!(
            !audit_line.contains("unit="),
            "a rejected plugin id must not log a unit for a unit that was \
             never created: {audit_line}",
        );
        assert!(
            !audit_line.contains("slice="),
            "no unit means no slice either: {audit_line}",
        );

        // #964 M-2 review: the audit line was already clean before this fix —
        // what wasn't was the shell's own default-level `tracing::info!` line
        // for the same effect, which named the very unit the audit line
        // withheld (and did so unsanitized, with the id's raw space still in
        // it — not even a legal unit name). Assert the REAL recorded event,
        // not a stand-in for it.
        let events = captured.events();
        assert!(
            !events.is_empty(),
            "sanity: the subscriber must have captured something, or the \
             assertion below would pass vacuously on an empty capture: {events:?}",
        );
        let run_command_line = events
            .iter()
            .find(|e| e.message.contains("RunCommand"))
            .unwrap_or_else(|| panic!("no captured event named RunCommand: {events:?}"));
        assert!(
            !run_command_line.fields.contains_key("unit"),
            "a rejected plugin id must not name a unit in the tracing line \
             either — an operator reading the shell's own log would see a unit \
             `systemctl --user list-units` never has: {run_command_line:?}",
        );
    }

    /// #964 item 3 / #953 L4: a `systemd-run` call that times out must be
    /// reported as `LaunchFailure::Unknown` and never retried — a retry is
    /// exactly the action that could start a second copy of the program,
    /// since the manager may already have taken the first start job. Drives
    /// `start_detached_with` against a stub that sleeps well past a
    /// millisecond-scale test timeout (never a slow real one) and counts its
    /// own invocations, so a reintroduced retry shows up as a second recorded
    /// invocation rather than as a timing flake.
    #[tokio::test]
    async fn detached_launch_timeout_never_retries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let counter = dir.path().join("invocations");
        let stub = dir.path().join("stub.sh");
        write_test_stub(
            &stub,
            &format!(
                "#!/bin/sh\necho invoked >> '{}'\nsleep 3\n",
                counter.display()
            ),
        );

        let unit = "trollshell-launch-ts964-timeout-1.service";
        let report = start_detached_with(
            "caw",
            1,
            unit,
            &["true".to_owned()],
            stub.to_str().expect("tempdir path is UTF-8"),
            Duration::from_millis(300),
        )
        .await;

        let outcome = launch_outcome(&report);
        assert!(
            !outcome.ok,
            "a call that timed out must never be reported as a successful launch",
        );
        let text = outcome
            .output
            .expect("a failed outcome still carries a message");
        assert!(
            text.contains("UNKNOWN"),
            "must name the outcome UNKNOWN, not a plain failure: {text}",
        );
        assert!(text.contains(unit), "must name the unit: {text}");

        // #964 L-1 review: `.expect`, not `.unwrap_or_default()` — a missing
        // file and a file proving a retry are different failures, and
        // collapsing the first into "0 invocations" would print the
        // retry-hazard message for a failure that isn't one.
        //
        // A prior version of this comment claimed the missing-file case was
        // only "the stub killed before its own `echo` landed" and measured
        // 25/25 green as evidence it wouldn't happen — that framing turned
        // out to be wrong, and the second-pass #964 review is the one that
        // found why: the missing-file case observed in practice is
        // `ETXTBSY` on the stub's own `execve` (`write_test_stub`'s doc has
        // the mechanism), not a timing artifact of the sleep/timeout race at
        // all. `write_test_stub` closes that specific hole, but this
        // `.expect` still earns its keep for whatever other way a stub can
        // fail to run — it turns "silently reads as zero retries" into a
        // named panic either way.
        let invocations = std::fs::read_to_string(&counter)
            .expect("the stub must have recorded its invocation before the timeout fired");
        assert_eq!(
            invocations.lines().count(),
            1,
            "a timed-out systemd-run call must be invoked exactly once — a \
             retry could start a second copy of the program: {invocations:?}",
        );
    }

    /// #964 item 4 / #953 L5: an empty (but *set*) env value must never reach
    /// the `--setenv=` argv — an empty `DISPLAY=` would override the user
    /// manager's real one with nothing, which is worse than not forwarding it
    /// at all. `filter_forwarded_env` is `forwarded_env`'s pure half
    /// (production goes through `std::env::var`, which edition 2024 makes
    /// awkward to fake without `unsafe`), so the empty-value skip is
    /// unit-testable via an injected lookup instead of mutating the real
    /// process environment.
    ///
    /// Fed `FORWARDED_ENV` itself (#964 L-2 review), not a hand-written name
    /// list — a prior version used its own three-name array, which had
    /// drifted from `FORWARDED_ENV`'s actual four in both order and
    /// membership, so neither the production list nor `forwarded_env`'s
    /// documented "order follows `FORWARDED_ENV`" claim was actually pinned.
    /// The full expected vector below pins both the skip *and* the order in
    /// one `assert_eq!`; there is deliberately no follow-on call into
    /// `launch_argv` — once `env` is asserted to equal
    /// `[("DISPLAY", ":0"), ("XDG_RUNTIME_DIR", "/run/user/1000")]`, it cannot
    /// contain a `WAYLAND_DISPLAY` entry for `launch_argv` to embed, so
    /// re-deriving an argv from it and asserting the same fact again is a
    /// tautology, not more coverage — `launch_argv`'s own embedding of an
    /// `env` list into `--setenv=` argv entries is pinned directly by
    /// `detached_launch_wraps_the_argv_in_a_systemd_run_service_unit` and
    /// `detached_launch_forwards_only_the_env_the_shell_has` (`tests.rs`).
    #[test]
    fn filter_forwarded_env_skips_empty_and_unset_values_and_preserves_order() {
        let env = filter_forwarded_env(&FORWARDED_ENV, |name| match name {
            "WAYLAND_DISPLAY" => Some(String::new()), // set, but empty — skipped
            "NIRI_SOCKET" => None,                    // unset — skipped
            "DISPLAY" => Some(":0".to_owned()),
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".to_owned()),
            other => panic!("FORWARDED_ENV grew a name this fixture doesn't cover: {other}"),
        });
        assert_eq!(
            env,
            vec![
                ("DISPLAY".to_owned(), ":0".to_owned()),
                ("XDG_RUNTIME_DIR".to_owned(), "/run/user/1000".to_owned()),
            ],
            "must skip the empty/unset names and keep the rest in FORWARDED_ENV's order",
        );
    }

    /// #964 L-3 review (answering the question, not fixing anything):
    /// `filter_forwarded_env` skips only `is_empty()`, so a *whitespace-only*
    /// value (`DISPLAY=" "`, say) is kept and reaches `--setenv=DISPLAY= `.
    /// This matches `forwarded_env`'s documented contract ("skipping anything
    /// unset or empty … or non-UTF-8") and #953 L5's original wording — both
    /// say "empty", not "blank" — so this is deliberate, not an oversight:
    /// trimming would mean guessing what a padded value was supposed to mean
    /// to whatever reads `WAYLAND_DISPLAY`/`DISPLAY`, which is host policy
    /// invented out of nothing for a shape nothing here produces (the shell's
    /// own `std::env::var` never returns padded values for these names).
    #[test]
    fn filter_forwarded_env_forwards_a_whitespace_only_value() {
        let env = filter_forwarded_env(&["DISPLAY"], |_| Some(" ".to_owned()));
        assert_eq!(
            env,
            vec![("DISPLAY".to_owned(), " ".to_owned())],
            "a whitespace-only value is deliberately NOT treated as empty",
        );
    }

    // ── OpenUri (#1045) ──────────────────────────────────────────────────────

    /// Drive [`open_uri_with`] with a launcher that answers **inline**, and hand
    /// back the single [`EffectOutcome`] it reported.
    ///
    /// The reporting seam is what makes the launch non-blocking (review F1), but
    /// most of what is worth asserting about `OpenUri` — the allow-list, the
    /// reason text, which URI the launcher was handed — is about the *verdict*,
    /// not about when it arrives. This collapses the callback back to a value so
    /// those tables stay readable; the timing property has its own test below,
    /// with a launcher that deliberately does not answer inline.
    fn open_uri_reported(
        plugin_id: &str,
        id: u64,
        uri: &str,
        launch: impl FnOnce(&str) -> Result<(), String>,
    ) -> EffectOutcome {
        let (tx, rx) = std::sync::mpsc::channel();
        open_uri_with(
            plugin_id,
            id,
            uri,
            |uri, done| done(launch(uri)),
            move |outcome| {
                tx.send(outcome).expect("the receiver is still alive");
            },
        );
        rx.try_recv()
            .expect("an inline launcher reports its verdict before returning")
    }

    /// The host's scheme allow-list, as a table (#1045).
    ///
    /// This is the whole enforced policy of the effect, and it is pure, so it
    /// is pinned here rather than behind a browser. `Ok` names the scheme the
    /// host recognised (lower- or upper-case, per RFC 3986); every `Err` is a
    /// refusal the plugin gets back as `ok: false`.
    ///
    /// **Falsified** by adding `"mailto"` to `ALLOWED_URI_SCHEMES` — the
    /// `mailto:` row then returns `Ok` and this goes red. (Confirmed by hand;
    /// see the PR's mutation table.)
    #[test]
    fn check_uri_allows_only_http_https_and_file() {
        let allowed = [
            ("https://pr1ma.darkest.space/agents/argus", "https"),
            ("http://localhost:3000/x?y=1#z", "http"),
            ("file:///home/annika/shot.png", "file"),
            // RFC 3986 says a scheme is case-insensitive, so this is the same
            // destination as the first row and is treated as such.
            ("HTTPS://pr1ma.darkest.space/", "HTTPS"),
        ];
        for (uri, scheme) in allowed {
            assert_eq!(check_uri(uri), Ok(scheme), "{uri} must be openable");
        }

        // The refusals, each with the reason the plugin is told.
        assert_eq!(
            check_uri("mailto:annika@hannig.cc"),
            Err(UriRefusal::Scheme("mailto".to_owned())),
            "a mail composer is not what this effect is for (and is #1045's \
             open question, deliberately left refused)",
        );
        assert_eq!(
            check_uri("javascript:alert(1)"),
            Err(UriRefusal::Scheme("javascript".to_owned())),
        );
        assert_eq!(
            check_uri("ssh://box.example/"),
            Err(UriRefusal::Scheme("ssh".to_owned())),
        );
        assert_eq!(
            check_uri("data:text/html,<script>x</script>"),
            Err(UriRefusal::Scheme("data".to_owned())),
        );
        assert_eq!(check_uri(""), Err(UriRefusal::Empty));
        assert_eq!(check_uri("   "), Err(UriRefusal::Empty));
        // No scheme at all: a bare host, and the two shapes a sloppier parser
        // would mis-read as one (`"  https"` and `"1http"` are not schemes).
        assert_eq!(
            check_uri("pr1ma.darkest.space/agents"),
            Err(UriRefusal::NoScheme)
        );
        assert_eq!(
            check_uri("://pr1ma.darkest.space/"),
            Err(UriRefusal::NoScheme)
        );
        assert_eq!(
            check_uri("  https://pr1ma.darkest.space/"),
            Err(UriRefusal::NoScheme)
        );
        assert_eq!(
            check_uri("1http://pr1ma.darkest.space/"),
            Err(UriRefusal::NoScheme)
        );
        // A control character never reaches the launcher: a newline would
        // otherwise ride into the log, and an interior NUL cannot survive the
        // &str -> C string conversion `launch_default_for_uri` does at all.
        assert_eq!(
            check_uri("https://x/\nSet-Cookie: y"),
            Err(UriRefusal::Control)
        );
        assert_eq!(check_uri("https://x/\0y"), Err(UriRefusal::Control));
        // And the length cap, which bites before the 16 MiB frame limit does.
        let long = format!("https://x/{}", "a".repeat(MAX_URI_BYTES));
        assert_eq!(check_uri(&long), Err(UriRefusal::TooLong(long.len())));
        // Both sides of the boundary, because the row above is 10 B over and so
        // is refused under `>` *and* `>=` — the one-byte drift the cap's own
        // comparison could take without any test noticing (review F3).
        let at_cap = format!(
            "https://x/{}",
            "a".repeat(MAX_URI_BYTES - "https://x/".len())
        );
        assert_eq!(at_cap.len(), MAX_URI_BYTES);
        assert_eq!(
            check_uri(&at_cap),
            Ok("https"),
            "the cap is inclusive: exactly {MAX_URI_BYTES} B is still openable",
        );
        let over = format!("{at_cap}a");
        assert_eq!(
            check_uri(&over),
            Err(UriRefusal::TooLong(MAX_URI_BYTES + 1)),
            "…and one byte past it is refused",
        );
    }

    /// #1045: a refused URI never reaches the launcher, and the plugin is told
    /// why — the whole reason the effect carries an `id` and answers with an
    /// `EffectResult` instead of being fire-and-forget.
    ///
    /// **Falsified** by making the refusal path return `ok: true`, or by
    /// dropping the early return so the launcher runs anyway (the recorded
    /// call count then goes to 1).
    #[test]
    fn a_refused_scheme_never_launches_and_reports_not_ok() {
        let seen = RefCell::new(Vec::<String>::new());
        let outcome = open_uri_reported("agents", 5, "mailto:annika@hannig.cc", |uri| {
            seen.borrow_mut().push(uri.to_owned());
            Ok(())
        });
        assert!(!outcome.ok, "a refused scheme is not a success");
        let output = outcome.output.expect("a refusal names its reason");
        assert!(
            output.contains("mailto"),
            "the plugin is told which scheme was refused, so it can toast it: {output}",
        );
        assert!(
            seen.borrow().is_empty(),
            "the launcher must not run for a refused URI",
        );
    }

    /// #1045 / review M7: **no** refusal shape reaches the launcher — not just
    /// the `mailto:` the test above happens to use.
    ///
    /// The early return in `open_uri_with` is one branch, but the eleven other
    /// refusal shapes only ever reach the pure `check_uri` table, so nothing
    /// asserted that a refusal *and* a launch could not both happen for them.
    /// This asserts nothing about the outcomes on purpose: the call count is the
    /// only thing it looks at, so the launcher is the only thing that can
    /// falsify it (the review's M7 — make the refusal path launch anyway while
    /// still reporting `ok: false` — reds this and the test above, and nothing
    /// else).
    #[test]
    fn no_refused_uri_shape_reaches_the_launcher() {
        let calls = Cell::new(0usize);
        let long = format!("https://x/{}", "a".repeat(MAX_URI_BYTES));
        let refused = [
            "mailto:annika@hannig.cc",
            "javascript:alert(1)",
            "ssh://box.example/",
            "data:text/html,<script>x</script>",
            "",
            "   ",
            "pr1ma.darkest.space/agents",
            "://pr1ma.darkest.space/",
            "  https://pr1ma.darkest.space/",
            "1http://pr1ma.darkest.space/",
            "https://x/\nSet-Cookie: y",
            "https://x/\0y",
            long.as_str(),
        ];
        for (i, uri) in refused.into_iter().enumerate() {
            let outcome = open_uri_reported("agents", i as u64, uri, |_| {
                calls.set(calls.get() + 1);
                Ok(())
            });
            assert!(
                !outcome.ok,
                "{uri:?} is a refusal, so the plugin is told so",
            );
        }
        assert_eq!(
            calls.get(),
            0,
            "no refused URI shape may reach the launcher",
        );
    }

    /// #1045 / review F1: a slow launch must not hold the GTK main loop.
    ///
    /// `broker_effect` runs inside `mod.rs`'s `spawn_local` on the GTK main
    /// thread, and `GLib`'s **synchronous** `launch_default_for_uri` "does
    /// synchronous I/O on the uri to detect the type of the file if required" —
    /// so a plugin-supplied `file:///mnt/nas/x` on a hung mount was one effect
    /// away from freezing every bar, drawer, overlay and every other plugin's
    /// rendering. The launcher is asynchronous now, and this is what says so.
    ///
    /// The stub answers after 2 s **from another thread**, so the only way this
    /// call can cost 2 s is if the broker waits for the verdict. Three
    /// assertions, each independently load-bearing: the arm returns in well
    /// under the launch's own latency; a *second* effect brokered while that
    /// launch is still outstanding gets its verdict first (the host kept
    /// working); and the parked verdict still lands afterwards, so
    /// non-blocking did not become fire-and-forget.
    ///
    /// **Falsified** by re-synchronising the seam — making `open_uri_with` wait
    /// for `report` before returning, which is exactly what a `-> EffectOutcome`
    /// signature forces: the elapsed assertion then goes red at ~2 s.
    #[tokio::test]
    async fn a_slow_open_uri_launch_does_not_block_the_broker() {
        reset_captures();
        let (tx, mut rx) = mpsc::channel::<HostMsg>(4);
        let router = DatasourceRouter::default();

        let started = Instant::now();
        broker_open_uri_with(
            "agents",
            11,
            "https://pr1ma.darkest.space/agents/argus",
            |_uri, done| {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    done(Ok(()));
                });
            },
            &tx,
        );
        let returned_in = started.elapsed();
        assert!(
            returned_in < Duration::from_millis(100),
            "the broker must not wait for the launch; it took {returned_in:?}",
        );

        // The main loop is free while that launch is outstanding: the next
        // effect is brokered and answered without waiting on it. (A refused
        // scheme, so this reaches no launcher and starts no browser.)
        broker_effect(
            "agents",
            &Effect::open_uri(12, "ssh://box.example/"),
            ANY_MOUNT,
            &tx,
            &router,
        );
        let first = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("the next effect is answered while the first launch is in flight")
            .expect("the channel is still open");
        match first {
            HostMsg::EffectResult { id, outcome } => {
                assert_eq!(id, 12, "the later effect overtakes the outstanding launch");
                assert!(!outcome.ok, "…and it is the refusal, reported inline");
            }
            other => panic!("expected an EffectResult, got {other:?}"),
        }

        // And the parked verdict still lands once the desktop answers — the
        // half that keeps "non-blocking" from becoming "fire and forget".
        let second = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the launch's own verdict is not dropped")
            .expect("the channel is still open");
        match second {
            HostMsg::EffectResult { id, outcome } => {
                assert_eq!(id, 11, "keyed by the launch's own correlation token");
                assert!(
                    outcome.ok,
                    "the launcher answered Ok, so that is what the plugin is told",
                );
            }
            other => panic!("expected an EffectResult, got {other:?}"),
        }
    }

    /// #1045: an allowed URI is handed to the launcher **verbatim** and its
    /// verdict becomes the plugin's outcome — both arms.
    ///
    /// The launcher is injected for the reason `start_detached_with`'s program
    /// is (#964 item 3): the real one starts a browser, which has no business
    /// happening in `cargo test`.
    ///
    /// **Falsified** by passing the launcher anything but its own `uri`
    /// argument (the first assertion), or by mapping a launch `Err` to
    /// `ok: true` (the second).
    #[test]
    fn an_allowed_uri_reaches_the_launcher_and_its_verdict_is_the_outcome() {
        let seen = RefCell::new(Vec::<String>::new());
        let outcome = open_uri_reported(
            "agents",
            6,
            "https://pr1ma.darkest.space/agents/argus",
            |uri| {
                seen.borrow_mut().push(uri.to_owned());
                Ok(())
            },
        );
        assert_eq!(
            seen.into_inner(),
            vec!["https://pr1ma.darkest.space/agents/argus".to_owned()],
            "the launcher gets the plugin's URI unmodified",
        );
        assert!(outcome.ok, "a successful launch is a successful outcome");
        assert_eq!(outcome.output, None, "…and carries no output to report");

        // The other arm: no handler registered, a portal error, …
        let outcome = open_uri_reported("agents", 7, "file:///home/annika/shot.png", |_| {
            Err("no application is registered as handling this file".to_owned())
        });
        assert!(!outcome.ok, "a failed launch is not a success");
        let output = outcome.output.expect("a failed launch names the error");
        assert!(
            output.contains("no application is registered"),
            "the handler's own error reaches the plugin: {output}",
        );
    }

    /// #1045, end to end through the broker: a refused `OpenUri` is still
    /// audited as an allowed *effect* (it cleared capability enforcement
    /// upstream — the refusal is host policy inside the broker, a different
    /// decision from `dropped(ungranted-capability)`), and the plugin gets its
    /// `EffectResult` back on the connection's own channel.
    ///
    /// Hermetic: a refused scheme is deliberately used, so `broker_effect`
    /// reaches no launcher and no browser starts. (`broker_effect` picks the
    /// production launcher, so an *allowed* URI cannot be driven through this
    /// entry point at all; the allowed path goes through `broker_open_uri_with`
    /// in `a_slow_open_uri_launch_does_not_block_the_broker`, and through the
    /// injected launcher above.)
    ///
    /// **Falsified** by dropping the `reply_effect_result` call from the
    /// `OpenUri` arm: the `recv()` below then times out with the sender still
    /// alive, i.e. the plugin waits forever for a verdict.
    #[tokio::test]
    async fn broker_reports_a_refused_open_uri_back_to_the_plugin() {
        reset_captures();
        let (tx, mut rx) = mpsc::channel::<HostMsg>(4);
        let router = DatasourceRouter::default();

        broker_effect(
            "agents",
            &Effect::open_uri(8, "ssh://box.example/"),
            ANY_MOUNT,
            &tx,
            &router,
        );

        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the plugin must get a verdict, not wait forever")
            .expect("the channel is still open");
        match msg {
            HostMsg::EffectResult { id, outcome } => {
                assert_eq!(id, 8, "keyed by the plugin's own correlation token");
                assert!(!outcome.ok, "a refused scheme reports failure");
                assert!(
                    outcome.output.is_some_and(|o| o.contains("ssh")),
                    "…and names the refused scheme",
                );
            }
            other => panic!("expected an EffectResult, got {other:?}"),
        }

        let audit_line = LAST_AUDIT_LINE
            .with(|cell| cell.borrow().clone())
            .expect("every brokered effect is audited");
        assert!(
            audit_line.contains("effect=OpenUri decision=allowed id=8"),
            "the audit line records the effect the plugin was granted, with its \
             correlation id: {audit_line}",
        );
        assert!(
            audit_line.contains("uri=ssh://box.example/"),
            "the audit line names the destination even for a refused scheme — \
             this line is written before `check_uri` gets a say (#1060 review \
             N2): {audit_line}",
        );
        assert!(
            !audit_line.contains("unit="),
            "no unit is involved in opening a link: {audit_line}",
        );
    }

    /// #1060 (review N2): the "accepted, about to launch" info line names the
    /// destination, not just the scheme — before this it was the one line in
    /// the file that logged a plugin-supplied string without it, and it was
    /// backwards from what forensics wants: a *refused* URI was already
    /// recoverable from the journal, an opened one was not.
    ///
    /// **Falsified** by dropping the `uri` field from the `tracing::info!` call
    /// in `open_uri_with`'s accepted arm.
    ///
    /// #1256: uses the shared [`hytte_config::test_support::capture`] harness
    /// rather than a scoped `with_default` of its own — a subscriber-less
    /// sibling test hitting the same callsite first (`open_uri_reported`,
    /// `a_slow_open_uri_launch_does_not_block_the_broker`) can otherwise cache
    /// it `Interest::never()` process-wide and leave this capture blind,
    /// which is what made it flake 1-3% on main.
    #[test]
    fn an_open_uri_info_line_carries_the_destination() {
        reset_captures();
        let (captured, _guard) = hytte_config::test_support::capture();
        open_uri_with(
            "agents",
            13,
            "https://pr1ma.darkest.space/agents/argus",
            |_uri, done| done(Ok(())),
            |_outcome| {},
        );
        let events = captured.events();
        assert!(
            !events.is_empty(),
            "sanity: the subscriber must have captured something, or the \
             assertion below would pass vacuously on an empty capture: {events:?}",
        );
        let info_line = events
            .iter()
            .find(|e| e.message == "plugin effect: OpenUri")
            .unwrap_or_else(|| panic!("no captured 'plugin effect: OpenUri' event: {events:?}"));
        assert_eq!(
            info_line.fields.get("uri").map(String::as_str),
            Some("https://pr1ma.darkest.space/agents/argus"),
            "the info line names the destination the plugin asked to open: \
             {info_line:?}",
        );
    }

    // ── Launch timeout (#1060, review N1) ─────────────────────────────────────
    //
    // These build a bare `gio::Cancellable`, which is a leaf type with no vfs,
    // socket or module default behind it, so they are not routed through
    // `test_support::gio_ready()` (#1463).
    //
    // [`launch_with_timeout`]'s *ordering* logic (whichever of the timer or
    // `start`'s own callback fires first wins, and the loser is a no-op) is
    // what these two tests pin — not real 10 s wall-clock timing, and
    // deliberately not a real `glib::MainContext`. `glib::timeout_add_local*`
    // acquires the **process-wide default** main context (not a per-thread
    // one), which the default `cargo test` harness runs many tests on
    // concurrently across OS threads — a second test blocked in
    // `MainContext::default().iteration(true)` at the same moment panics any
    // other thread that so much as tries to arm a timer on it ("default main
    // context already acquired by another thread"). So each test hands
    // `launch_with_timeout` an `arm_timer` that fires its trigger
    // **synchronously, immediately** — real enough to exercise the guard's
    // ordering logic (by controlling exactly when the trigger and `start`'s own
    // callback each run relative to one another), with no main loop, no
    // waiting, and no shared global to race on.

    /// #1060 review N1: a launch whose `start` never calls back at all — the
    /// stuck-portal / hung-`GTask` shape the finding names — still gets a
    /// verdict.
    ///
    /// **Falsified** by removing the `arm_timer(...)` call in
    /// [`launch_with_timeout`]: `start` never calls back, nothing else ever
    /// does either, and `rx.try_recv()` below finds nothing rather than the
    /// timeout outcome — non-blocking, so the mutation reds this test
    /// immediately instead of hanging it.
    #[test]
    fn an_outstanding_launch_that_never_calls_back_still_reports() {
        let (tx, rx) = std::sync::mpsc::channel();
        launch_with_timeout(
            |fire| {
                fire();
                // The timer wins this race (see the module comment above), so
                // `start`'s callback below never runs and this cancel handle
                // is never invoked; a no-op suffices.
                Box::new(|| {})
            },
            |_cancellable, _done| {
                // The stuck-portal / hung-`GTask` shape: `done` is simply
                // never called.
            },
            Box::new(move |result| {
                tx.send(result).expect("the receiver is still alive");
            }),
        );
        let result = rx
            .try_recv()
            .expect("a verdict must arrive, not never — the timer is the only thing that can");
        let output = result.expect_err("an unanswered launch times out, it does not succeed");
        assert!(
            output.contains("timed out"),
            "the outcome names why: {output}",
        );
    }

    /// #1060 review N1: a `start` that calls back **after** the timer already
    /// fired must not produce a second report — the timer and the late
    /// callback race, and only the winner gets to call `done`. `arm_timer`
    /// fires before `start` runs at all here, so `start`'s own `done(Ok(()))`
    /// below is unambiguously the "late" side of the race.
    ///
    /// **Falsified** by removing the once-guard in [`launch_with_timeout`] (the
    /// `Option::take` on the shared cell): both the timer and the late
    /// callback then call `done`, and the second `try_recv` below — which
    /// expects to find nothing — finds the late `Ok(())` instead.
    #[test]
    fn a_late_callback_after_the_timer_does_not_report_twice() {
        let (tx, rx) = std::sync::mpsc::channel();
        launch_with_timeout(
            |fire| {
                fire();
                // The timer wins this race too, so this cancel handle is
                // never invoked; a no-op suffices.
                Box::new(|| {})
            },
            |_cancellable, done| {
                // "Late": this only runs after `arm_timer` above has already
                // fired and reported.
                done(Ok(()));
            },
            Box::new(move |result| {
                tx.send(result).expect("the receiver is still alive");
            }),
        );
        let first = rx.try_recv().expect("the timer's own report arrives");
        assert!(
            first.is_err(),
            "the timer reports the timeout; it must win the race, not the late Ok(())",
        );
        assert!(
            rx.try_recv().is_err(),
            "the late callback must not deliver a second report",
        );
    }

    /// #1060 review F1, the **other** order: `start`'s own callback answers
    /// first and the timer fires afterwards. This is the ~100% production
    /// order — a launch that resolves in milliseconds with the 10 s timer
    /// still live behind it — and the timer-side once-guard is the only thing
    /// between it and a second `done` call on an already-answered launch.
    ///
    /// **Falsified** by removing the timer-side once-guard in
    /// [`launch_with_timeout`] (the `Option::take` on the shared cell inside
    /// the `arm_timer` closure): the late timer then unwraps a `None` and
    /// panics — in production, on the GTK main thread, `OPEN_URI_TIMEOUT`
    /// after every *successful* open.
    #[test]
    fn a_timer_firing_after_the_callback_already_reported_is_a_no_op() {
        /// The trigger `arm_timer` is handed, parked instead of fired.
        type Armed = std::rc::Rc<std::cell::RefCell<Option<Box<dyn FnOnce()>>>>;

        let (tx, rx) = std::sync::mpsc::channel();
        let armed = Armed::default();
        let stash = std::rc::Rc::clone(&armed);
        launch_with_timeout(
            move |fire| {
                // Armed, not fired: the real timer is `OPEN_URI_TIMEOUT` out.
                *stash.borrow_mut() = Some(fire);
                // The callback below answers before this test ever fires the
                // trigger, so `launch_with_timeout` cancels it (#1060 review
                // F3, exercised separately below) — this test isn't asserting
                // that, so a no-op cancel handle suffices here.
                Box::new(|| {})
            },
            |_cancellable, done| done(Ok(())),
            Box::new(move |result| {
                tx.send(result).expect("the receiver is still alive");
            }),
        );
        let first = rx.try_recv().expect("the launch's own callback reports");
        assert!(first.is_ok(), "the callback won the race: {first:?}");

        let fire = armed
            .borrow_mut()
            .take()
            .expect("the timer was armed at all");
        fire();
        assert!(
            rx.try_recv().is_err(),
            "the timer fired after the callback already reported; it must be a \
             no-op, not a second report",
        );
    }

    /// #1060 review F3: when `start`'s own callback wins the race, the
    /// timer's source must be torn down rather than left armed to fire into a
    /// no-op `OPEN_URI_TIMEOUT` later, holding a strong `Arc<Mutex<..>>` and
    /// a `Cancellable` open for the whole window. `arm_timer` returns a
    /// `TimerCancel` for exactly this — production wires it to
    /// `glib::SourceId::remove`; this stub records whether it ran.
    ///
    /// The timer's own trigger is never fired in this test at all: the
    /// callback answers synchronously inside `start`, so if
    /// `launch_with_timeout` does not call the returned cancel handle, this
    /// test's flag simply never flips — there is no separate "late timer"
    /// step needed to observe the omission.
    ///
    /// **Falsified** by dropping the `cancel_timer()` call in
    /// [`launch_with_timeout`]'s callback arm.
    #[test]
    fn the_callback_winning_cancels_the_still_armed_timer() {
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        launch_with_timeout(
            move |_fire| {
                // Never fired: `start`'s callback answers first below, so the
                // timer must be cancelled rather than parked for 10 s.
                let cancel_tx = cancel_tx.clone();
                Box::new(move || cancel_tx.send(()).expect("the receiver is still alive"))
            },
            |_cancellable, done| done(Ok(())),
            Box::new(|_result| {}),
        );
        cancel_rx.try_recv().expect(
            "the callback won the race; the timer's still-armed source must be \
             cancelled, not left to fire into a no-op later",
        );
    }

    /// #1060 review N1: a URI longer than the 256-byte logging cap is
    /// recorded with a trailing `…`, so the audit trail and the journal never
    /// state a destination shorter than what the plugin actually supplied
    /// without saying so.
    ///
    /// **Falsified** by dropping the `…` suffix from
    /// [`truncate_uri_for_log`]: the assertion on the long URI fails, since
    /// the returned string would then end in a plain "x" with nothing marking
    /// it as cut.
    #[test]
    fn truncate_uri_for_log_marks_a_cut_uri_but_not_a_short_one() {
        let long = format!("https://example.invalid/{}", "x".repeat(300));
        let truncated = truncate_uri_for_log(&long);
        assert!(
            truncated.len() < long.len(),
            "sanity: the input must actually be long enough to truncate",
        );
        assert!(
            truncated.ends_with('…'),
            "a cut URI must say so, not read as a complete shorter one: {truncated}",
        );

        let short = "https://pr1ma.darkest.space/";
        assert_eq!(
            truncate_uri_for_log(short),
            short,
            "a URI under the cap round-trips unchanged — no marker on what was \
             never cut",
        );
    }

    /// #1140 review, HIGH-1 — the reviewer's test, verbatim in substance.
    ///
    /// Nothing pinned that the broker forwards the effect's **own** `choices`:
    /// hardcoding `ConsentChoices::Grant` here shipped green, and would turn
    /// every hive approval card into the four-button grant. Until #1542 item 5
    /// this told the two cards apart on the channel, through the overlay's
    /// no-output arm: a grant answered `Deny` at once, an approval nothing.
    /// Now neither card answers anything on silence, so the channel cannot
    /// tell them apart, and this reads the card plan the overlay actually
    /// resolved from its test-only record (`consent::take_requested`) instead.
    ///
    /// Falsification, two ends of one wire: replace `*choices` with
    /// `ConsentChoices::Grant` in `broker_effect`'s `RequestConsent` arm, or
    /// `plan(choices)` with `plan(ConsentChoices::Grant)` in
    /// `consent::request` (#1601 review, MED-1), and the record assertion
    /// fails, because the approval effect would have been drawn as the
    /// four-button grant card.
    #[test]
    fn the_broker_passes_the_effects_own_choice_set_through() {
        let router = DatasourceRouter::default();
        let (tx, mut rx) = mpsc::channel::<HostMsg>(4);
        // This thread's record starts empty unless the harness reused it.
        let _ = crate::overlays::consent::take_requested();

        broker_effect(
            "agents",
            &Effect::RequestConsent {
                request_id: 1,
                agent: "choom".to_owned(),
                datasource: String::new(),
                scope: "merge a reviewed config PR".to_owned(),
                detail: "request #7".to_owned(),
                choices: ConsentChoices::Approval,
            },
            ANY_MOUNT,
            &tx,
            &router,
        );
        broker_effect(
            "infobroker",
            &Effect::RequestConsent {
                request_id: 2,
                agent: "claude".to_owned(),
                datasource: "departures".to_owned(),
                scope: "*".to_owned(),
                detail: "next departures".to_owned(),
                choices: ConsentChoices::Grant,
            },
            ANY_MOUNT,
            &tx,
            &router,
        );

        let requested = crate::overlays::consent::take_requested();
        assert_eq!(
            requested,
            vec![
                (1, crate::overlays::consent::plan(ConsentChoices::Approval)),
                (2, crate::overlays::consent::plan(ConsentChoices::Grant)),
            ],
            "the overlay must resolve the card each effect named"
        );
        // With no output to draw on, neither card is answered on the
        // plugin's behalf (§6.5; #1542 item 5 for the grant card), because
        // neither plan's silence rule names a decision.
        for (request_id, plan) in &requested {
            assert_eq!(
                plan.on_silence, None::<ConsentDecision>,
                "request {request_id}"
            );
        }
        let sent = rx.try_recv();
        assert!(
            sent.is_err(),
            "no card may be answered on the plugin's behalf, got {sent:?}"
        );
    }

    // ── The page-routing rule (#1010 §3) ─────────────────────────────────────

    /// [`page_surface`] over **every** mount: the six sidebar ones open a
    /// plugin's own page in the dialog, the three bar ones keep the drawer.
    ///
    /// A table over `Mount::ALL` rather than nine hand-written asserts, so a
    /// tenth mount reaches this test the moment it reaches the enum — the match
    /// in `page_surface` already refuses to compile, and this says what the new
    /// arm has to be *decided* about.
    ///
    /// **Falsification:** route the bar mounts to `Dialog` (the brief's first
    /// break) → the second half reds; route the sidebar ones to `Drawer` → the
    /// first half does.
    #[test]
    fn a_sidebar_card_opens_a_dialog_and_a_bar_chip_the_drawer() {
        for mount in Mount::ALL {
            let expected = if mount.is_bar() {
                PageSurface::Drawer
            } else {
                PageSurface::Dialog
            };
            assert_eq!(
                page_surface(mount),
                expected,
                "{} routed to the wrong surface",
                mount.wire_name(),
            );
        }
        // Spelled out once as literals as well, so the loop's own oracle
        // (`is_bar`) cannot be the thing that is wrong.
        assert_eq!(page_surface(Mount::SidebarLead), PageSurface::Dialog);
        assert_eq!(page_surface(Mount::SidebarRightBottom), PageSurface::Dialog);
        assert_eq!(page_surface(Mount::BarCenter), PageSurface::Drawer);
    }

    /// The broker's `OpenPage(PluginSelf)` arm calls the **dialog** opener for a
    /// sidebar-mounted plugin and the **drawer** opener for a bar-mounted one,
    /// with the focused connector and the plugin id both carried through.
    ///
    /// Drives [`broker_open_page_with`], the injected-opener seam, for
    /// [`broker_open_uri_with`]'s reason: the real openers want a mounted drawer
    /// and a Wayland layer surface, and neither exists on a test thread.
    ///
    /// **Falsification:** swap the two arms in `broker_open_page_with` → both
    /// halves red; drop the `mount` argument and always call the drawer → the
    /// first half reds.
    #[test]
    fn the_broker_routes_plugin_self_by_the_producing_mount() {
        let calls: RefCell<Vec<String>> = RefCell::new(Vec::new());

        broker_open_page_with(
            "agents",
            Page::PluginSelf,
            Mount::SidebarBottom,
            Some("DP-1"),
            |_focused, plugin| calls.borrow_mut().push(format!("drawer:{plugin}")),
            |focused, plugin, mount| {
                calls
                    .borrow_mut()
                    .push(format!("dialog:{plugin}:{focused:?}:{}", mount.wire_name()));
            },
        );
        assert_eq!(
            calls.borrow().as_slice(),
            ["dialog:agents:Some(\"DP-1\"):SidebarBottom".to_owned()],
            "a sidebar card's own page opens in the dialog on the focused output"
        );

        calls.borrow_mut().clear();
        broker_open_page_with(
            "stats",
            Page::PluginSelf,
            Mount::BarRight,
            Some("DP-1"),
            |focused, plugin| {
                calls
                    .borrow_mut()
                    .push(format!("drawer:{plugin}:{focused:?}"));
            },
            |_focused, plugin, _mount| calls.borrow_mut().push(format!("dialog:{plugin}")),
        );
        assert_eq!(
            calls.borrow().as_slice(),
            ["drawer:stats:Some(\"DP-1\")".to_owned()],
            "a bar chip's own page still opens the drawer beneath the bar"
        );
    }

    /// A **built-in** page is untouched by the routing rule, whatever the
    /// producing plugin's mount: it hangs off the bar, and that placement is
    /// right (§1). Neither injected opener is called — the arm goes to
    /// `modal::open_on_focused`, which is a no-op with no drawers mounted.
    ///
    /// **Falsification:** route `OpenBuiltin` through `page_surface` too → one
    /// of the two assertions reds.
    #[test]
    fn a_builtin_page_ignores_the_mount() {
        for mount in [Mount::SidebarLead, Mount::BarLeft] {
            let called = Cell::new(false);
            broker_open_page_with(
                "infobroker",
                Page::Network,
                mount,
                None,
                |_, _| called.set(true),
                |_, _, _| called.set(true),
            );
            assert!(
                !called.get(),
                "{}: a built-in page must not reach either plugin-page opener",
                mount.wire_name(),
            );
        }
    }

    /// The agents plugin's own-window route is a `RunCommand`, **not** an
    /// `OpenPage`, so #1010's rule does not govern it — the pill keeps launching
    /// `trollshell-agent-window` out of process (#950), and its own docs say so:
    /// *"opening a separate GTK window is not `OpenPage(PluginSelf)`, which
    /// names a page inside the shell"*.
    ///
    /// What #1010 *does* reach in that plugin is its in-shell page — the card's
    /// title row and the no-window-binary fallback, both
    /// `Effect::OpenPage(Page::PluginSelf)` from a `Sidebar*` mount — which
    /// lands in the dialog per §5, with no plugin change. That claim belongs to
    /// `the_broker_routes_plugin_self_by_the_producing_mount`, **not** to this
    /// test (#1361 review, LOW): this one pins only that the window route is a
    /// different effect kind and so cannot be swept up by the page rule at all.
    ///
    /// **Falsification:** have `effect_kind` collapse a detached `RunCommand`
    /// into the plain one, or route the window launch through an `OpenPage`
    /// spelling → this reds.
    #[test]
    fn the_agents_window_route_is_not_a_page() {
        let window_launch = Effect::RunCommand {
            id: 3,
            argv: vec![
                "trollshell-agent-window".to_owned(),
                "--agent".to_owned(),
                "argus".to_owned(),
            ],
            detached: true,
        };
        assert_eq!(
            effect_kind(&window_launch),
            "RunCommand(detached)",
            "the per-agent window is launched, not opened as a page — so the #1010 \
             routing rule, which takes a `Page`, has no spelling of it to act on"
        );
        assert_eq!(
            window_launch.required_capability(),
            Some(hytte_plugin_proto::Capability::RunCommand),
            "…and it is gated on a different capability than a page is",
        );
    }

    // ── The click origin (#1252) ────────────────────────────────────────────

    /// [`anchors_to_click`] over both of its inputs: a page hangs off the chip
    /// that was clicked only while the click is at most [`CLICK_ORIGIN_WINDOW`]
    /// old **and** the chip is still rooted in a window — the window inclusive.
    ///
    /// **Falsification:** drop the `age <= CLICK_ORIGIN_WINDOW` term (a page opened
    /// on a timer minutes later lands under an old click) → the two just-past-the-
    /// window rows red; drop `rooted` (a chip a hot-plug tore down gets measured)
    /// → the unrooted rows red; make the window exclusive → the edge row reds.
    #[test]
    fn a_page_anchors_on_a_click_only_while_it_is_recent_and_its_chip_rooted() {
        let window = CLICK_ORIGIN_WINDOW;
        let past = window + Duration::from_millis(1);
        let rows = [
            (Duration::ZERO, true, true),
            (Duration::from_millis(40), true, true),
            (window, true, true),
            (past, true, false),
            (Duration::from_mins(10), true, false),
            (Duration::ZERO, false, false),
            (window, false, false),
            (past, false, false),
        ];
        for (age, rooted, anchors) in rows {
            assert_eq!(
                anchors_to_click(age, rooted),
                anchors,
                "a click {age:?} old on a chip that is{} rooted",
                if rooted { "" } else { " not" },
            );
        }
    }

    /// The window is a round trip plus slack, not a user-visible delay: long
    /// enough for a slow plugin `update`, short enough that a page opened on a
    /// plugin's own schedule is not mistaken for a click's (#1252). Pinned so a
    /// change to it is a decision someone reads the doc of, not a drive-by.
    #[test]
    fn the_click_origin_window_is_two_seconds() {
        assert_eq!(CLICK_ORIGIN_WINDOW, Duration::from_secs(2));
    }

    /// [`page_output`] over both of its inputs (#1413): a page a click placed
    /// opens on the output the click was on, whatever niri reports as focused;
    /// with no such click — none, a stale one, an unrooted one, which
    /// `take_click_origin` has already turned into "none" — or a click whose
    /// region knew no connector, it opens where it always did, on the focused
    /// output.
    ///
    /// **Falsification:** prefer `focused` (`focused.or(clicked)`) → the
    /// "focus still on A" row reds; ignore the click (`focused` alone) → that
    /// row and the "no focus" row red.
    #[test]
    fn a_page_opens_on_the_clicked_output_else_the_focused_one() {
        let rows = [
            (
                Some("B"),
                Some("A"),
                Some("B"),
                "clicked on B, focus still on A",
            ),
            (
                Some("B"),
                Some("B"),
                Some("B"),
                "clicked on B, focus followed",
            ),
            (
                Some("B"),
                None,
                Some("B"),
                "clicked on B, niri reports no focus",
            ),
            (
                None,
                Some("A"),
                Some("A"),
                "no click: a keybind, a timer, a stale click",
            ),
            (
                None,
                None,
                None,
                "nothing known: the opener's own fallback decides",
            ),
        ];
        for (clicked, focused, expected, case) in rows {
            assert_eq!(page_output(clicked, focused), expected, "{case}");
        }
    }
}

/// The #1413 dialog arm through [`broker_open_page_with`], with the plugin's
/// **click origin** real — a recorded click on a rooted widget, taken through
/// the shipped store — which is what needs a display: `take_click_origin`
/// checks the widget is still rooted, and a widget is only rooted in a window.
///
/// The dialog opener stays injected: the real one builds a layer surface, which
/// needs a Wayland compositor (see `overlays::dialog`'s `gtk_tests` doc), and
/// what this arm decides is only *which output it is handed*. What the dialog
/// then does with that output is `overlays::dialog::plan`'s, pinned there.
#[cfg(all(test, feature = "system-tests"))]
mod gtk_tests {
    use super::{CLICK_ORIGIN_WINDOW, broker_open_page_with, note_click_origin};
    use hytte::gtk::{self, prelude::*};
    use hytte_plugin_proto::{Mount, Page};
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    /// Broker a sidebar card's `OpenPage(PluginSelf)` for `plugin_id` with
    /// niri's focused output on `A`, returning the output the dialog opener was
    /// handed. The drawer opener must not be reached at all.
    fn dialog_output_for(plugin_id: &str) -> Option<String> {
        let handed: RefCell<Option<Option<String>>> = RefCell::new(None);
        broker_open_page_with(
            plugin_id,
            Page::PluginSelf,
            Mount::SidebarBottom,
            Some("A"),
            |_, _| panic!("a sidebar card's own page never opens the drawer"),
            |output, id, mount| {
                assert_eq!((id, mount), (plugin_id, Mount::SidebarBottom));
                *handed.borrow_mut() = Some(output.map(str::to_owned));
            },
        );
        handed
            .into_inner()
            .expect("the dialog opener is called exactly once")
    }

    /// A sidebar card clicked on monitor **B** while niri's focus is on **A**
    /// opens its dialog on **B**; with no click that may place it — none, one
    /// older than the window, one on a card a hot-plug has since unrooted,
    /// another plugin's — the dialog opens on the focused output exactly as
    /// before (#1413 acceptance).
    ///
    /// **Falsification:** hand the dialog opener `focused` instead of
    /// `page_output(…)` (remove the hand-off) → the first assertion reds; have
    /// `take_click_origin` ignore the click's age (pass `Duration::ZERO` to
    /// `anchors_to_click`) → the stale assertion reds; drop the `root()` check
    /// → the unrooted assertion reds; key the store by one global slot → the
    /// other-plugin assertion reds.
    #[gtk::test]
    fn a_sidebar_cards_dialog_opens_on_the_monitor_it_was_clicked_on() {
        let window = gtk::Window::new();
        let card = gtk::Button::new();
        window.set_child(Some(&card));
        let card: gtk::Widget = card.upcast();

        note_click_origin("cards", &card, Some("B"), Instant::now());
        assert_eq!(
            dialog_output_for("cards").as_deref(),
            Some("B"),
            "the dialog opens on the monitor the card was clicked on, not the focused one",
        );
        assert_eq!(
            dialog_output_for("cards").as_deref(),
            Some("A"),
            "one click places one page: the next open, with no click behind it, is \
             on the focused output",
        );

        let stale = Instant::now()
            .checked_sub(CLICK_ORIGIN_WINDOW + Duration::from_millis(1))
            .expect("the clock is past the window");
        note_click_origin("cards", &card, Some("B"), stale);
        assert_eq!(
            dialog_output_for("cards").as_deref(),
            Some("A"),
            "a click older than the window did not cause this page",
        );

        let unrooted: gtk::Widget = gtk::Button::new().upcast();
        note_click_origin("cards", &unrooted, Some("B"), Instant::now());
        assert_eq!(
            dialog_output_for("cards").as_deref(),
            Some("A"),
            "a card no longer on any surface names a monitor that may be gone",
        );

        note_click_origin("other-cards", &card, Some("B"), Instant::now());
        assert_eq!(
            dialog_output_for("cards").as_deref(),
            Some("A"),
            "another plugin's click does not place this plugin's page",
        );
        // Spend the other plugin's entry so it cannot leak into a later test.
        assert_eq!(dialog_output_for("other-cards").as_deref(), Some("B"));

        note_click_origin("cards", &card, None, Instant::now());
        assert_eq!(
            dialog_output_for("cards").as_deref(),
            Some("A"),
            "a click on a monitor GDK named no connector for falls back to focus",
        );
        window.destroy();
    }
}

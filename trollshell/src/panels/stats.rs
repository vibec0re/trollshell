//! System stats drawer panel — three runtime-selectable layouts of the same
//! five per-resource cards (CPU / Memory / GPU / Disks / Services), chosen by
//! the `TROLLSHELL_STATS_LAYOUT` env var (read once via [`stats_layout`]):
//!
//! - **`combined`** — all five cards stacked in one page
//!   ([`panel_stats`]); every resource chip opens it. This is the #508 restore
//!   of the pre-#307 shape.
//! - **`multicolumn`** (default) — the same five cards in a 2-column grid
//!   ([`panel_stats_multicolumn`]) under a wider Stats-specific clamp; chips
//!   still open the one `Page::Stats`.
//! - **`split`** — @kaesaecracker's five per-chip single-card pages
//!   ([`panel_stats_cpu`] … [`panel_stats_services`]) restored from #307's
//!   `e78d11e` alongside the combined page; each chip opens its own page.
//!
//! The per-resource cards are the `build_stats_*` builders below; every layout
//! shares them. The option is wired as a nix `programs.trollshell.stats.layout`
//! enum → `TROLLSHELL_STATS_LAYOUT` session var (#508; see the #508 thread for
//! the "first pure-UI-layout knob" philosophy note, and #307/#518 for the
//! split↔combined lineage).
//!
//! #516 adds scroll-to-section precision to the combined and multicolumn
//! layouts: each resource chip stashes a [`StatsSection`] via
//! [`set_scroll_target`] just before it opens/re-shows the drawer, and the
//! drawer — whose one `ScrolledWindow` bounds every page at the screen
//! (`crate::modal`, #1728) — is scrolled so the target card lands at its top.
//! The mechanism is `compute_bounds`-based and container-agnostic, so it works
//! against both the combined page's `gtk::Box` column and the multicolumn
//! `gtk::Grid`. See [`StatsSection`] for how `crate::modal` triggers the
//! (re)scroll.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use hytte::adw::{self, prelude::*};
use hytte::futures_signals::map_ref;
use hytte::futures_signals::signal::{Signal, always};
use hytte::gtk::{self, gio, glib};
use hytte::prelude::*;
use hytte::reactive::health::{self, TaskHealth, TaskState};
use hytte::services::app_usage::{self, ProcSample};
use hytte::services::sensors::{self, CpuFreq, CpuLoad};
use hytte::services::systemd;
use hytte::ui::{GlSurface, MultiSparkline, PixelSurface};
use hytte_preem::{LedMatrix, palette_snapshot};

// The app-id → desktop-entry resolver used to live in this file; #1071 moved it
// to `components/` when the Workspaces page became a second consumer. Imported
// back under its original names so every call site below reads unchanged.
use crate::components::app_meta::{
    AppMeta, MetaCache, fallback_icon, resolve_app_meta, resolve_app_metas,
};
use crate::components::cast;
use crate::components::format::{fmt_bytes, fmt_hz, fmt_rate};
use crate::components::history_row::build_history_row;
use crate::components::layout::{
    DRAWER_MAX_WIDTH, DRAWER_MAX_WIDTH_WIDE, finish_page, finish_page_clamped, fixed_width_label,
    page_box, page_grid, slim_row,
};
use crate::components::markup;
use crate::components::monitor_key::monitor_key;
use crate::components::reactive_list::reactive_list;
use crate::config::core_leds::{self, CoreLeds};
use crate::plugins::preem_gl;

/// One card in the combined Stats page (#516). Named after the resource chip
/// that scrolls to it, in the same top-to-bottom order [`panel_stats`] stacks
/// the cards.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatsSection {
    Cpu,
    Memory,
    Gpu,
    Disks,
    Services,
}

/// Which Stats-drawer layout the shell was launched with (#508). Chosen once at
/// startup by the `TROLLSHELL_STATS_LAYOUT` env var via [`stats_layout`]; the
/// chips, the drawer routing (`crate::modal::build_page`), the centering clamp,
/// and the plugin wire mapping all branch on it. See the module docs for what
/// each layout renders.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatsLayout {
    /// All five cards stacked in one page — today's/pre-#307 shape.
    Combined,
    /// The five cards in a 2-column grid under a wider clamp (default).
    Multicolumn,
    /// Five per-chip single-card pages (#307's split, restored in #508).
    Split,
}

/// Parse a raw `TROLLSHELL_STATS_LAYOUT` value into a [`StatsLayout`].
///
/// `None` (unset) resolves to [`StatsLayout::Multicolumn`] silently — multicolumn
/// is the documented default and, like `TROLLSHELL_RECORD_AUDIO` /
/// `TROLLSHELL_WEATHER_CITY`, an unset override reads as its default rather than
/// a misconfiguration. A present-but-unrecognized value returns `Err(other)` so
/// [`stats_layout`] can warn once and fall back to multicolumn.
fn parse_stats_layout(raw: Option<&str>) -> Result<StatsLayout, &str> {
    match raw {
        None | Some("multicolumn") => Ok(StatsLayout::Multicolumn),
        Some("combined") => Ok(StatsLayout::Combined),
        Some("split") => Ok(StatsLayout::Split),
        Some(other) => Err(other),
    }
}

/// The Stats-drawer layout for this process, read once from
/// `TROLLSHELL_STATS_LAYOUT` and cached (#508). The value is process-constant —
/// a session env var — so it's resolved on first use and reused everywhere
/// (chips, drawer routing, the plugin wire mapping) rather than re-read per
/// click. A present-but-unrecognized value warns once (via the `OnceLock`
/// init running exactly once) and falls back to [`StatsLayout::Multicolumn`].
pub fn stats_layout() -> StatsLayout {
    use std::sync::OnceLock;
    static LAYOUT: OnceLock<StatsLayout> = OnceLock::new();
    *LAYOUT.get_or_init(|| {
        let raw = std::env::var("TROLLSHELL_STATS_LAYOUT").ok();
        match parse_stats_layout(raw.as_deref()) {
            Ok(layout) => layout,
            Err(other) => {
                tracing::warn!(
                    value = %other,
                    "TROLLSHELL_STATS_LAYOUT unrecognized (expected combined/multicolumn/split); \
                     using multicolumn",
                );
                StatsLayout::Multicolumn
            }
        }
    })
}

thread_local! {
    /// The card a resource chip wants the combined Stats page to land on next,
    /// keyed per monitor (#516; per-monitor since #542). Set by
    /// [`set_scroll_target`] synchronously just before the chip calls
    /// `crate::modal::toggle`/`toggle_keep_open`; read (not consumed — a stale
    /// value is harmless, and re-reading lets both the window-map path and the
    /// already-open re-show path apply the same target) by the `"stats.scroll"`
    /// action each built page installs on itself in [`panel_stats`], with the
    /// target monitor's key handed in as the action's parameter. Keying per
    /// monitor keeps one monitor's chip choice from leaking onto another
    /// monitor's page, and lets a keybind/notification open on a monitor whose
    /// chip never ran land at the top rather than inherit a neighbour's section.
    static PENDING_SCROLL: RefCell<HashMap<String, StatsSection>> =
        RefCell::new(HashMap::new());
}

/// Stash which card the next Stats-page open/re-show on `monitor` should scroll
/// to (#516). Called by a resource chip's click handler immediately before it
/// opens or re-shows the combined Stats page; consumed by that monitor's page's
/// own `"stats.scroll"` action (wired in [`panel_stats`]) the next time
/// `crate::modal` triggers it.
pub fn set_scroll_target(monitor: &Monitor, section: StatsSection) {
    PENDING_SCROLL.with(|m| {
        m.borrow_mut().insert(monitor_key(monitor), section);
    });
}

/// Drop every `PENDING_SCROLL` entry whose connector isn't in `connectors`
/// (#1177). Unlike this file's other per-monitor stashes, `PENDING_SCROLL`
/// had no `close_all`/`install` pair to re-key it on a `monitors_changed`
/// hot-plug — a resource chip's [`set_scroll_target`] is the only writer, and
/// a monitor that never clicks a chip again never gets its entry looked at,
/// let alone removed — so one entry accumulated per connector ever seen for
/// the life of the process, including every fallback (`monitor:{ptr}`) key
/// `components::monitor_key` mints for a connector-less output, none of which
/// is ever reused (its module doc). Called from `main.rs`'s `monitors_changed`
/// loop alongside `fullscreen_inhibit::retain_outputs`, with the same
/// currently-live connector list.
pub fn prune_pending_scroll(connectors: &[String]) {
    PENDING_SCROLL.with(|m| {
        m.borrow_mut()
            .retain(|key, _| connectors.iter().any(|c| c == key));
    });
}

/// The combined stats flyout — opened from any of the CPU / memory / disk /
/// GPU / services bar chips when `TROLLSHELL_STATS_LAYOUT=combined`. All five
/// cards stack in one `ts-popup-column`, one click, scroll to see all
/// (pre-#307 shape).
///
/// Five stacked cards are taller than many screens; the drawer, not this page,
/// keeps them from running past it — every page sits in the drawer's one
/// height-capped `ScrolledWindow` since #1728, which retired the Stats-only
/// `"max-height"` cap #701 had put on a scroller of this page's own. What the
/// page still carries is a `"stats"`-prefixed `gio::SimpleActionGroup` with a
/// `"scroll"` action, inserted on the returned page widget by
/// `finish_stats_page`: it re-applies the [`StatsSection`] pending in
/// `PENDING_SCROLL` for the monitor named by its string parameter (#542).
/// Routing that through a widget-local action (rather than a cross-module
/// registry keyed by monitor) is what lets `crate::modal` poke *this specific
/// monitor's* built page instance armed with only the `gtk::Widget` it already
/// gets back from `gtk::Stack::child_by_name` — this page never needs to know
/// which monitor it's on, only what it was handed at activation.
pub fn panel_stats() -> gtk::Widget {
    let column = page_box();
    column.add_css_class("ts-popup-column");
    column.set_spacing(16);

    // One lookup cache for both Top apps lists (#1441): a page build costs
    // one desktop-entry scan, not one per list.
    let (cpu_top_apps, mem_top_apps) =
        build_top_apps_pair(app_usage::top_by_cpu, app_usage::top_by_mem);
    let cpu_card = build_stats_cpu_card(&cpu_top_apps);
    let memory_card = build_stats_memory_card(&mem_top_apps);
    let gpu_card = build_stats_gpu_card();
    let disks_card = build_stats_disks_card();
    let services_card = build_stats_services_card();

    column.append(cpu_card.upcast_ref::<gtk::Widget>());
    column.append(memory_card.upcast_ref::<gtk::Widget>());
    column.append(gpu_card.upcast_ref::<gtk::Widget>());
    column.append(disks_card.upcast_ref::<gtk::Widget>());
    column.append(services_card.upcast_ref::<gtk::Widget>());

    let sections: Vec<(StatsSection, gtk::Widget)> = vec![
        (StatsSection::Cpu, cpu_card.upcast()),
        (StatsSection::Memory, memory_card.upcast()),
        (StatsSection::Gpu, gpu_card.upcast()),
        (StatsSection::Disks, disks_card.upcast()),
        (StatsSection::Services, services_card.upcast()),
    ];

    finish_stats_page(&column, DRAWER_MAX_WIDTH, sections)
}

/// The multicolumn stats flyout (#508) — the same five cards as [`panel_stats`]
/// laid out in a 2-column `page_grid`: CPU | Memory, GPU | Disks, then
/// Services spanning the last row. See `attach_stats_cards` for why that is
/// the arrangement.
/// Opened from the resource chips when `TROLLSHELL_STATS_LAYOUT` is
/// `multicolumn` (default) or unset; the chips still target the single
/// `Page::Stats` (this replaces [`panel_stats`] for that page in multicolumn
/// mode — see `crate::modal::build_page`).
///
/// Uses a wider Stats-specific clamp (`DRAWER_MAX_WIDTH_WIDE`) via
/// `finish_page_clamped` so two side-by-side history graphs each keep a usable
/// width instead of squeezing to ~330px inside the global `DRAWER_MAX_WIDTH`
/// (680) cap — the answer to #508's "the panel got *smaller*" complaint.
///
/// The #516 scroll-to-section deep-links survive: the scroll measures a card
/// against the drawer's scrolled content rather than against its own container
/// (the mechanism is container-agnostic), so a chip click still lands its card
/// at the top of the drawer's `ScrolledWindow`.
pub fn panel_stats_multicolumn() -> gtk::Widget {
    let grid = page_grid();

    // One lookup cache for both Top apps lists (#1441): a page build costs
    // one desktop-entry scan, not one per list.
    let (cpu_top_apps, mem_top_apps) =
        build_top_apps_pair(app_usage::top_by_cpu, app_usage::top_by_mem);
    let cpu_card = build_stats_cpu_card(&cpu_top_apps);
    let memory_card = build_stats_memory_card(&mem_top_apps);
    let gpu_card = build_stats_gpu_card();
    let disks_card = build_stats_disks_card();
    let services_card = build_stats_services_card();

    attach_stats_cards(
        &grid,
        cpu_card.upcast_ref::<gtk::Widget>(),
        memory_card.upcast_ref::<gtk::Widget>(),
        gpu_card.upcast_ref::<gtk::Widget>(),
        disks_card.upcast_ref::<gtk::Widget>(),
        services_card.upcast_ref::<gtk::Widget>(),
    );
    install_gpu_hidden_reflow(
        &grid,
        gpu_card.upcast_ref::<gtk::Widget>(),
        disks_card.upcast_ref::<gtk::Widget>(),
    );

    // Two columns roughly halve the stacked height, so on any normal output
    // this layout never reaches the drawer's screen cap (#1728, the combined
    // page's #701 budget made the drawer's) and never scrolls; the cap is the
    // safety net for a very tall failed-units list or a genuinely small panel.
    let sections: Vec<(StatsSection, gtk::Widget)> = vec![
        (StatsSection::Cpu, cpu_card.upcast()),
        (StatsSection::Memory, memory_card.upcast()),
        (StatsSection::Gpu, gpu_card.upcast()),
        (StatsSection::Disks, disks_card.upcast()),
        (StatsSection::Services, services_card.upcast()),
    ];

    finish_stats_page(&grid, DRAWER_MAX_WIDTH_WIDE, sections)
}

/// Attach the five Stats cards to the multicolumn grid, in the plain
/// two-column flow: `CPU | Memory`, `GPU | Disks`, then Services alone across
/// the last row.
///
/// ## Why the CPU span is gone again (#857)
///
/// #702 gave CPU a two-column span on one premise, recorded in its own comment:
/// CPU was "the one card whose content is a *strip* rather than a stack — the
/// per-core bars — so it's the one that actually wants the page width". That
/// premise died with #861, which replaced the 64-progressbar strip with a
/// single compact LED panel. A card whose widest content is now a ~180 px
/// surface does not want 1080 px, and annikahannig saw the result on glass:
/// "default looks weird now. Too much free space. I guess this can now be
/// regular two column flexbox".
///
/// Un-spanning restores **#582's bar-chip reading order** — CPU, Memory, GPU,
/// Disks, Services, left-to-right then down — which is the order the bar's
/// always-visible resource chips render in (`main.rs`'s resource `group`) and
/// which `stats_section_declaration_order_matches_bar` pins on the enum. #702
/// had traded that order away knowingly ("a deliberate trade annikahannig
/// picked on #702 (option A)"); with the span's reason gone, the trade has
/// nothing left to buy, so the order comes back rather than staying as drift.
/// These are the exact coordinates #582 landed, restored verbatim.
///
/// Services keeps the last row to itself for the reason #582 gave it: the
/// failed-units list can grow tall and has no natural column partner. The grid
/// stays **three** rows either way, so the drawer gets no taller than the
/// spanning layout it replaces.
///
/// Split out from [`panel_stats_multicolumn`] so `stats_grid_tests` can assert
/// the **real** coordinates rather than a copy of them — the shipping builder
/// binds every card to a `sensors::*` signal and so needs a registered
/// `Registry` to run, while five bare widgets need nothing.
fn attach_stats_cards(
    grid: &gtk::Grid,
    cpu: &gtk::Widget,
    memory: &gtk::Widget,
    gpu: &gtk::Widget,
    disks: &gtk::Widget,
    services: &gtk::Widget,
) {
    grid.attach(cpu, 0, 0, 1, 1);
    grid.attach(memory, 1, 0, 1, 1);
    grid.attach(gpu, 0, 1, 1, 1);
    grid.attach(disks, 1, 1, 1, 1);
    grid.attach(services, 0, 2, 2, 1);
}

/// Keep Disks out of column 1 while the GPU card is hidden (#571).
///
/// GPU is the only one of the five cards that self-hides *as a card* — its own
/// bind to `sensors::gpu()`'s presence signal, in [`build_stats_gpu_card`].
/// (Services never hides; only its "Flapping shell tasks" subgroup does, which
/// shrinks the card rather than vacating a cell.) Left at the fixed attach,
/// that self-hide would empty row 1's column 0 and strand Disks in column 1 —
/// and the gap would not collapse, because the grid is column-homogeneous and
/// rows 0 and 2 still occupy column 0. It would simply sit there as a hole.
///
/// **The reflow survives the #857 rearrangement unchanged**, for the reason
/// #702 already recorded: it only ever touches the *column*, never `set_row`.
/// All it requires is that GPU and Disks share a row in columns 0 and 1 —
/// whichever row that happens to be — and they still do (row 1, as under both
/// #582 and #702). What it needs from the *rest* of the grid is that column 0
/// stay occupied in some other row so the column keeps its width, and both
/// rows 0 (CPU) and 2 (Services' span) do that.
///
/// Tracks the GPU card's own `visible` property directly rather than
/// re-deriving the same condition from `sensors::gpu()`, so this can never
/// drift from whatever actually controls the card's presence; applied once
/// immediately for the first render, then kept live via `notify::visible`.
/// Moves the `GtkGridLayoutChild` rather than re-attaching.
fn install_gpu_hidden_reflow(grid: &gtk::Grid, gpu: &gtk::Widget, disks: &gtk::Widget) {
    let disks_layout_child = grid
        .layout_manager()
        .expect("gtk::Grid always installs a GtkGridLayout")
        .layout_child(disks)
        .downcast::<gtk::GridLayoutChild>()
        .expect("a GtkGrid's layout children are GtkGridLayoutChild");
    let reflow_disks_column = move |gpu_visible: bool| {
        disks_layout_child.set_column(i32::from(gpu_visible));
    };
    reflow_disks_column(gpu.is_visible());
    gpu.connect_visible_notify(move |gpu| reflow_disks_column(gpu.is_visible()));
}

/// Finish the combined or multicolumn Stats page around `content` — the
/// combined page's column `gtk::Box` or the multicolumn `gtk::Grid` — and
/// install the `"stats"` actions on the result ([`install_stats_actions`]).
///
/// `content` goes through [`stats_width_pin`] and then the usual page clamp at
/// `max_width`. The page has **no height bound of its own**: since #1728 the
/// drawer bounds every page at the screen, through one `ScrolledWindow` around
/// its whole page stack, which is what retired the `"max-height"` action #701
/// had this page carry.
///
/// `pub(crate)` for `crate::modal`'s display tests, which mount a stand-in
/// Stats page built through this in a real drawer card to pin the #516 deep
/// link end to end; nothing outside this file calls it otherwise.
pub(crate) fn finish_stats_page(
    content: &impl IsA<gtk::Widget>,
    max_width: i32,
    sections: Vec<(StatsSection, gtk::Widget)>,
) -> gtk::Widget {
    let page = finish_page_clamped(&stats_width_pin(content), max_width);
    install_stats_actions(&page, sections);
    page
}

/// Keep the combined and multicolumn Stats pages at the width they have
/// always drawn at — their content's **minimum** width — and do nothing else.
///
/// Until #1728 both pages sat in a `ScrolledWindow` of their own, the one
/// #701's per-monitor cap was pushed into, built with `hscrollbar_policy =
/// Never` and `propagate_natural_width` unset. A scroller built that way
/// reports its child's minimum width as its natural one
/// (`gtk_scrolled_window_measure`, GTK 4.24), so that is the width every Stats
/// layout since (#508, #702, #857) was looked at and tuned at on glass. #1728
/// moved the page's *height* bound into the drawer, whose scroller does
/// propagate the natural width — the width every other page has always drawn
/// at. Dropping this page's scroller outright would therefore have widened
/// both layouts to their content's natural width, as a side effect of a fix
/// about height. This keeps that width exactly; changing it is a decision of
/// its own.
///
/// It must not be able to **scroll**, which is why both policies are `Never`.
/// With the `Automatic` vertical policy it used to have, it would take the
/// height the drawer's scroller hands it and scroll inside that, and the
/// drawer's scroller — the one the screen cap and the #516 deep link act on —
/// would never move: two nested scrollers at the same height. `Never` also
/// passes the content's minimum height through instead of flooring it at a
/// scrollbar's, and `hscrollbar_policy = Never` hands the width down when the
/// page is measured for height, so vertically the page measures exactly what
/// its bare content measures. Nor does it swallow the wheel: a
/// `GtkScrolledWindow` with no visible scrollbar propagates scroll events to
/// its ancestors, i.e. to the drawer.
fn stats_width_pin(content: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(content)
        .build()
}

/// Install the `"stats"`-prefixed `gio::SimpleActionGroup` on `page`, shared by
/// the combined and multicolumn Stats pages (#508/#516/#542). One action,
/// driven by `crate::modal` from `on_page_show` because it depends on *which
/// monitor's* drawer is showing this monitor-agnostically built page:
///
/// - `"scroll"` (string param) — re-apply the [`StatsSection`] pending in
///   [`PENDING_SCROLL`] for the monitor named by the parameter (#542), by
///   scrolling the drawer so that section's card lands at its top
///   ([`apply_scroll`]).
///
/// It had a sibling until #1728: `"max-height"` (int32), which set this page's
/// own `ScrolledWindow` cap to the vertical room the monitor had (#701). The
/// drawer applies that budget to every page itself now, so the action and the
/// page-level cap it fed are gone.
fn install_stats_actions(page: &gtk::Widget, sections: Vec<(StatsSection, gtk::Widget)>) {
    let action_group = gio::SimpleActionGroup::new();

    let wait = TransitionWait::default();
    let scroll_action = gio::SimpleAction::new("scroll", Some(glib::VariantTy::STRING));
    scroll_action.connect_activate(move |_, param| {
        let Some(key) = param.and_then(glib::Variant::str) else {
            return;
        };
        apply_scroll(&sections, key, &wait);
    });
    action_group.add_action(&scroll_action);

    page.insert_action_group("stats", Some(&action_group));
}

/// Wrap a single stats card into a drawer page — #307's split shape, restored
/// alongside the combined/multicolumn pages in #508 and selected by
/// `TROLLSHELL_STATS_LAYOUT=split`. Each per-resource panel is one card in a
/// `ts-popup-column`, so the icon-per-resource flyouts stay visually identical
/// to the cards they share with the other two layouts. No width pin or scroll
/// action: a single card is short and each chip opens its own page. (Like every
/// page, it is still bounded at the screen by the drawer's own scroller,
/// #1728.)
fn single_card_page(card: &gtk::Widget) -> gtk::Widget {
    let column = page_box();
    column.add_css_class("ts-popup-column");
    column.set_spacing(16);
    column.append(card);
    finish_page(&column)
}

/// CPU stats flyout — opened from the CPU bar chip in `split` layout.
pub fn panel_stats_cpu() -> gtk::Widget {
    // One list on this page, so no other list to batch beside it.
    let top_apps = build_top_apps_expander(
        TOP_APPS_CPU_TITLE,
        app_usage::top_by_cpu(),
        always(Vec::new()),
        top_apps_cpu_value,
        MetaCache::default(),
    );
    single_card_page(build_stats_cpu_card(&top_apps).upcast_ref::<gtk::Widget>())
}

/// Memory stats flyout — opened from the memory bar chip in `split` layout.
pub fn panel_stats_memory() -> gtk::Widget {
    // One list on this page, so no other list to batch beside it.
    let top_apps = build_top_apps_expander(
        TOP_APPS_RAM_TITLE,
        app_usage::top_by_mem(),
        always(Vec::new()),
        top_apps_mem_value,
        MetaCache::default(),
    );
    single_card_page(build_stats_memory_card(&top_apps).upcast_ref::<gtk::Widget>())
}

/// GPU stats flyout — opened from the GPU bar chip in `split` layout.
pub fn panel_stats_gpu() -> gtk::Widget {
    single_card_page(build_stats_gpu_card().upcast_ref::<gtk::Widget>())
}

/// Disks stats flyout — opened from the disk bar chip in `split` layout.
pub fn panel_stats_disks() -> gtk::Widget {
    single_card_page(build_stats_disks_card().upcast_ref::<gtk::Widget>())
}

/// Services flyout — opened from the services bar chip in `split` layout.
pub fn panel_stats_services() -> gtk::Widget {
    single_card_page(build_stats_services_card().upcast_ref::<gtk::Widget>())
}

/// Resolve the [`StatsSection`] pending for `key`'s monitor (if any) against
/// `sections` and scroll the drawer so that card's top edge lands at the top of
/// its viewport. Deferred one main-loop idle tick past this call so a
/// just-mapped or just-swapped-to page's layout is settled before
/// `compute_bounds` reads it — the same "allocation isn't ready before
/// map/tick" guarantee `modal.rs`'s own post-map recenter math relies on
/// (#212-family lore). No-ops quietly if nothing is pending for that monitor,
/// the target isn't one of this page's cards, or the page isn't laid out yet
/// (e.g. the drawer was closed again before the idle tick ran).
///
/// A new request supersedes one still waiting on a stack transition
/// ([`TransitionWait`]): the chip clicked last is the card that lands.
fn apply_scroll(sections: &[(StatsSection, gtk::Widget)], key: &str, wait: &TransitionWait) {
    cancel_transition_wait(wait);
    let Some(target) = PENDING_SCROLL.with(|m| m.borrow().get(key).copied()) else {
        return;
    };
    let Some((_, card)) = sections.iter().find(|(section, _)| *section == target) else {
        return;
    };

    // One bounded retry (#542): on a first-ever build-on-swap the page's
    // allocation can still be unsettled on the first idle tick, so
    // `compute_bounds` returns `None` and the scroll silently no-ops. Re-arm one
    // more idle in that case — capped at a single retry so a genuinely off-page
    // target can't spin the main loop forever.
    scroll_card_to_top_when_ready(card.clone(), wait.clone(), 1);
}

/// The one scroll a Stats page may have parked on a page-stack transition
/// (#1728 review, MEDIUM 1): the stack it is waiting on, weakly, and its
/// `notify::transition-running` handler. At most one per page — a newer
/// request disconnects it ([`cancel_transition_wait`]), and the handler
/// disconnects itself the moment it fires, so it is one-shot either way.
type TransitionWait = Rc<RefCell<Option<(glib::WeakRef<gtk::Stack>, glib::SignalHandlerId)>>>;

/// Disconnect the scroll `wait` holds, if any. The borrow ends before the
/// disconnect, so a handler running this on itself cannot re-enter it.
fn cancel_transition_wait(wait: &TransitionWait) {
    let parked = wait.borrow_mut().take();
    if let Some((stack, handler)) = parked
        && let Some(stack) = stack.upgrade()
    {
        stack.disconnect(handler);
    }
}

/// Deferred scroll worker for [`apply_scroll`]: on the next main-loop idle, land
/// `card`'s top edge at the top of the viewport of the scroller that scrolls it
/// ([`card_top_in_scroller`]). If that doesn't resolve yet — the page is not
/// mounted in a scroller, or `compute_bounds` → `None` on an unsettled
/// allocation — re-arm up to `retries` more idles before giving up (#542).
///
/// The scroller is looked up at scroll time rather than captured at build
/// time because since #1728 it is not this page's: it is the drawer's, the
/// one `ScrolledWindow` its whole page stack is mounted in, and the page is
/// built before it is mounted anywhere. Two things follow from that scroller
/// being **shared by every page** (#1728 review):
///
/// * **Only a card on the page the drawer is showing may move it**
///   ([`on_visible_page`], HIGH 1). A Stats page stays built in the stack after
///   the drawer leaves it, and a hidden child keeps its last allocation, so
///   `compute_bounds` still answers its old offset: a scroll that fired for it
///   — from the drawer's map handler, or queued just before a swap away — put
///   whatever page *was* showing 600 px down. Checked when the idle runs, not
///   when it was queued, because the swap can land in between.
/// * **Not while the page stack is mid-transition** (MEDIUM 1). Swapping into
///   Stats in an open drawer runs the stack's 140 ms crossfade with
///   `interpolate_size`, so for its length the stack reports a height between
///   the old page's and this one's, the drawer's adjustment is that short, and
///   the offset clamped to it and was never re-applied. The scroll waits for
///   `transition-running` to go false instead ([`TransitionWait`]), then runs
///   again with the retries it had left.
fn scroll_card_to_top_when_ready(card: gtk::Widget, wait: TransitionWait, retries: u32) {
    glib::idle_add_local_once(move || {
        if !on_visible_page(&card) {
            if retries > 0 {
                scroll_card_to_top_when_ready(card, wait, retries - 1);
            }
            return;
        }
        if let Some(stack) = transitioning_stack(&card) {
            wait_for_transition(&stack, card, &wait, retries);
            return;
        }
        let Some((scrolled, top)) = card_top_in_scroller(&card) else {
            if retries > 0 {
                scroll_card_to_top_when_ready(card, wait, retries - 1);
            }
            return;
        };
        let vadj = scrolled.vadjustment();
        let lower = vadj.lower();
        let upper = (vadj.upper() - vadj.page_size()).max(lower);
        vadj.set_value(f64::from(top).clamp(lower, upper));
    });
}

/// Park the scroll for `card` until `stack`'s transition ends, replacing any
/// scroll already parked — see [`TransitionWait`].
fn wait_for_transition(stack: &gtk::Stack, card: gtk::Widget, wait: &TransitionWait, retries: u32) {
    cancel_transition_wait(wait);
    let wait_in_handler = wait.clone();
    let handler = stack.connect_transition_running_notify(move |stack| {
        if stack.is_transition_running() {
            return;
        }
        cancel_transition_wait(&wait_in_handler);
        scroll_card_to_top_when_ready(card.clone(), wait_in_handler.clone(), retries);
    });
    *wait.borrow_mut() = Some((stack.downgrade(), handler));
}

/// Whether `card` is on the page the drawer is showing: mapped, and on the
/// visible child of every `GtkStack` above it. Mapped alone is not enough —
/// during a stack transition the page being left stays mapped to be drawn.
fn on_visible_page(card: &gtk::Widget) -> bool {
    if !card.is_mapped() {
        return false;
    }
    let mut child = card.clone();
    while let Some(parent) = child.parent() {
        if let Some(stack) = parent.downcast_ref::<gtk::Stack>()
            && stack.visible_child().as_ref() != Some(&child)
        {
            return false;
        }
        child = parent;
    }
    true
}

/// The nearest `GtkStack` above `card` that is mid-transition, if any.
fn transitioning_stack(card: &gtk::Widget) -> Option<gtk::Stack> {
    std::iter::successors(card.parent(), WidgetExt::parent)
        .filter_map(|widget| widget.downcast::<gtk::Stack>().ok())
        .find(gtk::Stack::is_transition_running)
}

/// The nearest ancestor of `card` that can scroll vertically — the drawer's
/// page scroller (#1728) — and `card`'s top edge in that scroller's *content*
/// coordinates, which is the vertical adjustment value that puts the card at
/// the top of the viewport. `None` while there is no such ancestor or `card`'s
/// bounds don't resolve.
///
/// "Can scroll" is a `vscrollbar_policy` other than `Never`, which is what
/// steps over the page's own [`stats_width_pin`]: that is a `ScrolledWindow`
/// too, the nearest one, but it scrolls nothing, and setting its adjustment
/// would move nothing on screen.
///
/// Content coordinates, not the scroller's own: `gtk_scrolled_window_set_child`
/// wraps a non-scrollable child (the drawer's page stack) in a `GtkViewport`,
/// and the adjustment measures that viewport's child. A card's offset within
/// it does not depend on where the drawer is currently scrolled, so the answer
/// is right whatever the scroller was left at. A scroller whose child scrolls
/// itself (a list view) has no such space to measure in, and answers `None`.
fn card_top_in_scroller(card: &gtk::Widget) -> Option<(gtk::ScrolledWindow, f32)> {
    let scrolled = std::iter::successors(card.parent(), WidgetExt::parent)
        .filter_map(|widget| widget.downcast::<gtk::ScrolledWindow>().ok())
        .find(|scrolled| scrolled.vscrollbar_policy() != gtk::PolicyType::Never)?;
    let content = scrolled
        .child()?
        .downcast::<gtk::Viewport>()
        .ok()?
        .child()?;
    let bounds = card.compute_bounds(&content)?;
    Some((scrolled, bounds.y()))
}

/// Wrap a bare full-width widget — a history-sparkline `gtk::Box`, or the
/// per-core LED panel's `gtk::Box` — in a `gtk::ListBoxRow` so it joins an
/// `AdwPreferencesGroup`'s boxed-list in source order with the standard
/// separators. A non-`GtkListBoxRow` child added to a group otherwise renders
/// *below* the boxed-list and out of order (cf. the adw-routing gotcha; the
/// same fix PR #149 used for the per-interface network rows).
fn history_row_wrapper(child: &impl IsA<gtk::Widget>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_hexpand(true);
    row.set_child(Some(child));
    row
}

/// CPU card — live CPU + per-core + processes, CPU history sparkline, and the
/// CPU top-apps expander. Processes (a system-load metric) lives here; this is
/// the one placement Mara didn't pin (flagged in the PR for relocation).
///
/// `top_apps` comes from the page, which builds its two Top apps lists
/// together so they share one lookup cache ([`build_top_apps_pair`]).
fn build_stats_cpu_card(top_apps: &adw::ExpanderRow) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();

    group.add(&build_live_cpu_row());
    group.add(&build_live_per_core_row());
    group.add(&history_row_wrapper(&build_per_core_leds_row()));
    group.add(&build_live_processes_row());
    group.add(&build_expandable_cpu_history_row());
    group.add(&build_expandable_cpu_clock_row());
    group.add(top_apps);

    group
}

/// Memory card — live memory + swap, memory history sparkline, and the RAM
/// top-apps expander. The swap row self-hides when no swap is configured.
///
/// `top_apps` comes from the page, as for [`build_stats_cpu_card`].
fn build_stats_memory_card(top_apps: &adw::ExpanderRow) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();

    group.add(&build_live_memory_row());
    group.add(&build_live_swap_row());
    group.add(&history_row_wrapper(&build_history_memory_row()));
    group.add(top_apps);

    group
}

/// Disks card — the per-mount capacity expander plus a live disk-I/O
/// throughput history row (aggregate read+write rate across physical disks).
fn build_stats_disks_card() -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    group.add(&build_live_disk_expander());
    group.add(&history_row_wrapper(&build_history_disk_io_row()));
    group
}

/// GPU card — live GPU row + usage / VRAM / temp history sparklines. The whole
/// card hides when no GPU is detected (bound to the same `sensors::gpu()`
/// presence signal the live GPU row uses to self-hide); each history row
/// additionally self-hides if its specific metric (load / VRAM / temperature)
/// isn't reported. Intel GPUs are supported as of #150, so this card shows on
/// Arc/iGPU hardware.
fn build_stats_gpu_card() -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();

    // Hide the entire card when no GPU is present.
    bind(
        sensors::gpu().map(|g| g.is_some()),
        &group,
        gtk::prelude::WidgetExt::set_visible,
    );

    group.add(&build_live_gpu_row());
    group.add(&history_row_wrapper(&build_history_gpu_usage_row()));
    group.add(&history_row_wrapper(&build_history_gpu_vram_row()));
    group.add(&history_row_wrapper(&build_history_gpu_temp_row()));

    group
}

/// Fixed natural width (in characters) of a Top-apps row's title label and
/// the expander's own collapsed-summary label — see [`fixed_width_label`]
/// and this module's #1302 fix-round-2 notes.
const TOP_APPS_TITLE_CHARS: i32 = 20;
/// Fixed natural width (in characters) of a Top-apps row's "N processes"
/// subtitle — short by construction, but bounded on the same principle.
const TOP_APPS_SUBTITLE_CHARS: i32 = 14;

/// The CPU list's title.
const TOP_APPS_CPU_TITLE: &str = "Top apps \u{00b7} CPU";
/// The RAM list's title.
const TOP_APPS_RAM_TITLE: &str = "Top apps \u{00b7} RAM";

/// The CPU list's right-hand value: the app's CPU share.
fn top_apps_cpu_value(s: &ProcSample) -> String {
    format!("{:.0}%", s.cpu_frac * 100.0)
}

/// The RAM list's right-hand value: the app's resident memory.
fn top_apps_mem_value(s: &ProcSample) -> String {
    fmt_bytes(s.mem_bytes)
}

/// A page's two "Top apps" lists, CPU and RAM, over **one** [`MetaCache`]
/// (#1441, the #1443 review's L3).
///
/// Each list batches both lists' app ids before it rebuilds (see
/// [`build_top_apps_expander`]'s `also`), into the cache the two share. So
/// whichever list rebuilds first scans once for every unseen id on the page,
/// and the other list's lookups are all hits. A Stats page build costs one
/// desktop-entry scan, not one per list. Each list takes its signal twice,
/// once as its own and once as the other list's `also`, hence the
/// factories.
fn build_top_apps_pair<C, M>(
    cpu: impl Fn() -> C,
    mem: impl Fn() -> M,
) -> (adw::ExpanderRow, adw::ExpanderRow)
where
    C: Signal<Item = Vec<ProcSample>> + 'static,
    M: Signal<Item = Vec<ProcSample>> + 'static,
{
    let meta_cache = MetaCache::default();
    let cpu_list = build_top_apps_expander(
        TOP_APPS_CPU_TITLE,
        cpu(),
        mem(),
        top_apps_cpu_value,
        Rc::clone(&meta_cache),
    );
    let mem_list = build_top_apps_expander(
        TOP_APPS_RAM_TITLE,
        mem(),
        cpu(),
        top_apps_mem_value,
        meta_cache,
    );
    (cpu_list, mem_list)
}

/// A collapsible "Top apps" list (CPU or RAM) bound to an [`app_usage`] signal.
/// `value` formats each row's right-hand value. Mirrors
/// [`build_live_disk_expander`]'s drain-and-rebuild pattern.
///
/// Each row gets a leading icon resolved from the app-id through
/// `components::app_meta` (its desktop entry's `Icon=`). Icons and display
/// names are cached per app-id in `meta_cache`, which the caller owns so a
/// page's two lists can share one ([`build_top_apps_pair`]). Each rebuild
/// resolves the ids of its own list **and** of `also` — the page's other
/// list — in one batch (#1441), so a rebuild that shows an unseen app-id costs
/// one desktop-entry scan for both lists, and a rebuild with none costs none.
/// The rows themselves are rebuilt only when this list changed: an emission
/// where only `also` moved resolves its ids and leaves the rows alone.
/// A single-list page passes an `also` that never has ids. The name field is
/// rendered with markup off so an adversarial scope id can't inject Pango
/// markup (cf. #30).
///
/// The "System" bucket (all non-app-scope PIDs) gets a `computer-symbolic` icon.
///
/// **#1302 fix round 2**: the collapsed summary used to be `AdwExpanderRow`'s
/// own `subtitle` — a hidden, unboundable-width label (see
/// `components::format::truncate_for_row`'s doc for the measured proof that
/// `title-lines`/`subtitle-lines` don't fix this). It's now a
/// [`fixed_width_label`] added as a suffix (the same public extension point
/// `notifications.rs`'s mute switch already uses on this row type) — a
/// visible placement change (the summary now sits beside the chevron rather
/// than below the title) traded for a natural width that genuinely does not
/// depend on the name.
fn build_top_apps_expander(
    title: &str,
    signal: impl Signal<Item = Vec<ProcSample>> + 'static,
    also: impl Signal<Item = Vec<ProcSample>> + 'static,
    value: fn(&ProcSample) -> String,
    meta_cache: MetaCache,
) -> adw::ExpanderRow {
    let expander = adw::ExpanderRow::builder().title(title).build();
    markup::plain_text(&expander);
    expander.set_expanded(false);

    let summary = fixed_width_label(TOP_APPS_TITLE_CHARS);
    summary.add_css_class("dim-label");
    // `fixed_width_label` defaults to `hexpand(true)` + `xalign(0.0)` — right
    // for a title column that should fill the row, wrong for a suffix: two
    // hexpanding children split the header's spare space, leaving the text
    // starting mid-row with a gap before the chevron (measured: title x14,
    // summary x263, chevron x590 in a 620px header — round 3 review). A
    // suffix should hug the chevron instead.
    summary.set_hexpand(false);
    summary.set_xalign(1.0);
    summary.set_halign(gtk::Align::End);
    expander.add_suffix(&summary);

    let rows_track: Rc<RefCell<Vec<gtk::ListBoxRow>>> = Rc::new(RefCell::new(Vec::new()));
    // One-shot guard: collapse the expander the first time rows actually arrive.
    // We must not call set_expanded(false) on every tick — that would fight the
    // user's manual expand/collapse.  The build-time set_expanded(false) above
    // covers the empty-expander case; this guard fires once on first population.
    let collapsed_once: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let rows_for_bind = rows_track.clone();
    let collapsed_once_for_bind = collapsed_once.clone();
    // `summary` is a *different* widget than the closure's own `expander`
    // parameter — the sanctioned capture shape `nix/lint-bind-pins.py`
    // documents (cf. `panels/connections.rs`'s `bind_connections_group`
    // capturing its second `other_expander` widget the same way). `summary`
    // is already owned by `expander`'s widget tree via `add_suffix`, so this
    // clone doesn't change its lifetime.
    let summary_for_bind = summary.clone();
    // Both lists arrive together: `app_usage` publishes them from one
    // `Mutable`, so a tick is one emission here, not two.
    let lists = map_ref! {
        let list = signal,
        let also = also => (list.clone(), also.clone())
    };
    // This list as its rows last showed it — the retained last-applied copy
    // `hytte_ui`'s `SparklineState` keeps (#1414), so an emission where only
    // `also` moved rebuilds nothing. `None` until the first apply, which
    // always rebuilds (an empty list included: the summary's em-dash).
    let applied: RefCell<Option<Vec<ProcSample>>> = RefCell::new(None);
    bind(lists, &expander, move |expander, (list, also)| {
        // #1441: this list's ids and the page's other list's, into the cache
        // the two share — one scan for every unseen id on the page, so the
        // other list's rebuild is all hits. Runs on every emission, `also`'s
        // alone included, so the cache has the other list's ids before that
        // list rebuilds. A statement of its own, so the `RefMut` is gone
        // before any widget is touched (#643/#663/#832).
        resolve_app_metas(
            list.iter().chain(&also).filter_map(|s| s.app_id.as_deref()),
            &mut meta_cache.borrow_mut(),
        );
        // The rows only when this list moved. An emission where only `also`
        // changed has nothing new to show here, and a rebuild would replace
        // every row widget for the same rows. A sample whose `cpu_frac` is
        // NaN never equals itself, so that list rebuilds every time — the
        // safe direction. The `Ref` ends with this statement, before any
        // widget is touched.
        let unchanged = applied.borrow().as_ref() == Some(&list);
        if unchanged {
            return;
        }
        rebuild_top_apps(
            expander,
            &summary_for_bind,
            &rows_for_bind,
            &meta_cache,
            &collapsed_once_for_bind,
            value,
            &list,
        );
        *applied.borrow_mut() = Some(list);
    });

    expander
}

/// One rebuild pass of a "Top apps" expander: tear down whatever the previous
/// pass left in `rows_track`, refresh the collapsed summary, and rebuild one
/// slim row (see [`slim_row`]) per entry of `list`.
///
/// A free function taking its two cells, the one-shot `collapsed_once` guard
/// and the `value` formatter explicitly, mirroring `panels/connections.rs`'s
/// `bind_connections_group`/`rebuild_connections` pair (#828) — the body used
/// to sit inline inside [`build_top_apps_expander`]'s apply closure, where
/// nothing could call it and nothing could reach the cells to observe them.
/// Extracting it changes no behaviour (the closure is now a single forwarding
/// call) and is what lets the colocated `#[gtk::test]` at the bottom of this
/// file drive the cells directly: re-entering through the bound `Mutable`
/// instead would be *deferred* to the next main-context iteration, because
/// `bind` polls its signal from a `glib::MainContext` task, so it could never
/// reproduce the synchronous re-entry this borrow discipline exists for
/// (#674).
///
/// `expander` is fed the `&adw::ExpanderRow` that `bind` hands its apply
/// closure, **not** a strong clone captured from the enclosing scope. The
/// captured-clone form pinned the expander for the life of the binding and so
/// defeated `bind`'s `WeakRef` contract (`hytte-reactive/src/bind.rs:16-22`);
/// #830 recorded it here as a separate bug from #674 (it had to stay put for
/// that PR's byte-identical-extract argument to hold), and #831 fixed it here
/// along with the other eleven sites of the same shape. The colocated
/// `top_apps_binding_does_not_pin_expander` test is the regression guard.
fn rebuild_top_apps(
    expander: &adw::ExpanderRow,
    summary: &gtk::Label,
    rows_track: &Rc<RefCell<Vec<gtk::ListBoxRow>>>,
    meta_cache: &Rc<RefCell<HashMap<String, Option<AppMeta>>>>,
    collapsed_once: &Rc<Cell<bool>>,
    value: fn(&ProcSample) -> String,
    list: &[ProcSample],
) {
    // `take()` ends the borrow before the first `remove()`; a chained
    // `borrow_mut().drain(..)` would hold it for the whole loop, and a
    // re-entrant borrow from a synchronous emission panics fatally through
    // the glib callback (#643).
    for row in rows_track.take() {
        expander.remove(&row);
    }
    // #1441: every app id in `list`, resolved together — one desktop-entry
    // scan for all the ids the cache lacks, where the summary's and each
    // row's own lookups would scan once per unseen id. Those lookups are then
    // all cache hits. `build_top_apps_expander` has already batched these
    // ids with the other list's, so from there this finds nothing to scan;
    // it keeps a rebuild correct on its own. A statement of its own, so the
    // `RefMut` is gone before any widget is touched (#643/#663/#832).
    resolve_app_metas(
        list.iter().filter_map(|s| s.app_id.as_deref()),
        &mut meta_cache.borrow_mut(),
    );
    // Collapsed summary: the heaviest entry's display name, or an em-dash.
    let subtitle = list.first().map_or_else(
        || "\u{2014}".to_string(),
        |s| {
            // Resolve first, format second. An argument-position `RefMut` is a
            // temporary of the whole *enclosing expression*, not of the
            // sub-expression that made it, so inlining this back into the
            // `format!` would leave `meta_cache` borrowed while the
            // caller-supplied `value(s)` runs — #643's spelling 4, at the one
            // site in this function #663 did not rewrite (#832). Latent rather
            // than live (`value` is a capture-free `fn` pointer and both
            // production instantiations are pure formatters), but a `value`
            // that ever reached back into this cell would abort the process
            // through the glib callback rather than fail a render.
            let name = sample_display_name(s, &mut meta_cache.borrow_mut());
            format!("{name} \u{00b7} {}", value(s))
        },
    );
    // #1302 fix round 2: `summary`'s natural width is fixed at construction
    // ([`fixed_width_label`]) regardless of what text lands here — the
    // heaviest app's name can be any length without the expander (and so the
    // drawer) following it. The full (untruncated) summary still goes in the
    // tooltip.
    summary.set_text(&subtitle);
    summary.set_tooltip_text(Some(&subtitle));

    let mut new_rows = Vec::with_capacity(list.len());
    for s in list {
        let slim = slim_row(TOP_APPS_TITLE_CHARS, TOP_APPS_SUBTITLE_CHARS);
        // Resolve first, set second: an argument-position `RefMut` is a
        // temporary of the whole statement, so inlining this would hold
        // `meta_cache` borrowed across `set_text` (#643).
        let title = sample_display_name(s, &mut meta_cache.borrow_mut());
        // `gtk::Label::set_text` never interprets markup (unlike
        // `AdwActionRow::set_title`, which needed `markup::plain_text` —
        // #30/#753 don't apply to a bare `set_text` label). The row's own
        // natural width is fixed by `slim_row`'s title label
        // ([`fixed_width_label`]), independent of `title`'s length (#1302
        // fix round 2); the tooltip still carries the full name.
        slim.title.set_text(&title);
        slim.row.set_tooltip_text(Some(&title));
        if s.procs > 1 {
            slim.subtitle.set_text(&format!("{} processes", s.procs));
            slim.subtitle.set_visible(true);
        }

        // Prefix icon: cached from the app-id, or sensible fallbacks.
        let icon: gio::Icon = if let Some(app_id) = s.app_id.as_deref() {
            // Same statement-temporary rule: bind the lookup so the
            // `RefMut` is gone before the fallback icon is constructed.
            let cached =
                resolve_app_meta(app_id, &mut meta_cache.borrow_mut()).and_then(|m| m.icon);
            cached.unwrap_or_else(fallback_icon)
        } else {
            // System bucket: generic computer icon.
            gio::ThemedIcon::new("computer-symbolic").upcast::<gio::Icon>()
        };
        let img = gtk::Image::from_gicon(&icon);
        img.set_icon_size(gtk::IconSize::Normal);
        img.set_valign(gtk::Align::Center);
        img.add_css_class("icon");
        slim.header.prepend(&img);

        let label = gtk::Label::new(Some(&value(s)));
        label.set_valign(gtk::Align::Center);
        slim.suffixes.append(&label);
        expander.add_row(&slim.row);
        new_rows.push(slim.row);
    }
    *rows_track.borrow_mut() = new_rows;

    // Re-assert collapsed state once on first non-empty population.
    // libadwaita can render the expander open when rows arrive after the
    // initial set_expanded(false) on an empty widget (async row-population
    // race — #131).  We fire exactly once so the user's subsequent
    // manual expand/collapse is never overridden.
    if !collapsed_once.get() && !list.is_empty() {
        expander.set_expanded(false);
        collapsed_once.set(true);
    }
}

/// Human-readable display name for a sample. If an app-id is set, looks up
/// the display name via the `AppMeta` cache (falling back to the raw app-id
/// on a cache miss). Returns `s.name` for the "System" bucket.
fn sample_display_name(
    s: &ProcSample,
    meta_cache: &mut HashMap<String, Option<AppMeta>>,
) -> String {
    s.app_id.as_deref().map_or_else(
        || s.name.clone(),
        |id| resolve_app_meta(id, meta_cache).map_or_else(|| id.to_string(), |m| m.display_name),
    )
}

fn build_live_cpu_row() -> adw::ActionRow {
    let row = adw::ActionRow::builder().title("CPU").build();
    bind(
        sensors::cpu().map(|c| format!("{:.0}%", c.overall * 100.0)),
        &row,
        |r, t| r.set_subtitle(&t),
    );
    let temp_label = gtk::Label::new(None);
    temp_label.set_valign(gtk::Align::Center);
    bind(
        sensors::cpu_temp().map(|t| match t.package_celsius {
            Some(c) => format!("{c:.0} \u{00b0}C"),
            None => String::new(),
        }),
        &temp_label,
        move |label, txt| {
            label.set_text(&txt);
            label.set_visible(!txt.is_empty());
        },
    );
    row.add_suffix(&temp_label);
    row
}

/// Per-core header row: title and live core count only. The LED panel is a
/// *separate* full-width row ([`build_per_core_leds_row`]) rather than this
/// row's suffix, because a suffix cannot be shrunk below its minimum — the
/// original sin behind #702, and the reason the panel stays out of a suffix
/// even though its own minimum is now 0 px.
fn build_live_per_core_row() -> adw::ActionRow {
    let row = adw::ActionRow::builder().title("Per-core").build();
    row.set_activatable(false);
    row.set_selectable(false);
    bind(
        sensors::cpu().map(|c| format!("{} cores", c.per_core.len())),
        &row,
        |r, t| r.set_subtitle(&t),
    );
    row
}

/// The largest on-screen box the per-core LED panel may occupy, in logical px
/// (#857).
///
/// The panel is rasterised at its own small buffer size and blown up by a whole
/// integer factor, so this is a *budget*, not a size: [`core_panel_scale`]
/// picks the biggest factor that still fits inside it. Both bounds earn their
/// keep — the height stops a small-core box from filling the CPU card with
/// lamps, and the width stops a deliberately wide shape (a `…_ROWS=3` strip on
/// a 64-core box is 247 px at 1×) from being scaled past the card and then
/// letterboxed back down, which would resample the fixed dot grid the kit
/// exists to keep whole (#839/#843).
const CORE_PANEL_MAX_W: usize = 280;
/// Height half of [`CORE_PANEL_MAX_W`]'s budget box.
const CORE_PANEL_MAX_H: usize = 104;

/// The integer upscale factor for a `buf_w`×`buf_h` LED-panel buffer: the
/// largest whole factor whose result still fits the
/// [`CORE_PANEL_MAX_W`]×[`CORE_PANEL_MAX_H`] budget, and never less than 1.
///
/// Whole factors only, because `PixelSurface` paints nearest-neighbour: a
/// fractional blow-up would duplicate some lamp rows and not others, and the
/// panel would shimmer as the core count changed. Across the shapes
/// [`core_led_matrix_for`] produces it keeps every machine's panel a comparable
/// on-glass size rather than letting a 4-core box render a postage stamp next
/// to a 64-core box's full panel — with the #857 rectangle default the widths
/// land in a 96–279 px band (1 core → 96, 4 → 245, 8 → 147, 16 → 279, 32 →
/// 252, 64 → 181, 128 → 247) and the heights in a 49–96 px one.
///
/// The heights are shorter than the near-square panel's used to be, and that is
/// the point of the change rather than a side effect: a rectangle is short, and
/// the CPU card was showing "too much free space" as a tall square in a card
/// that no longer needs the page width.
fn core_panel_scale(buf_w: usize, buf_h: usize) -> u32 {
    // An empty buffer has nothing to scale — and `MAX / 1` would otherwise
    // hand back a nonsense factor of 104 for a surface that renders nothing.
    if buf_w == 0 || buf_h == 0 {
        return 1;
    }
    let by_w = CORE_PANEL_MAX_W / buf_w;
    let by_h = CORE_PANEL_MAX_H / buf_h;
    u32::try_from(by_w.min(by_h).max(1)).unwrap_or(1)
}

/// Build the [`LedMatrix`] for `cores` lamps in the configured skin, colour
/// map and fill.
///
/// The shape is the wide-rectangle [`LedMatrix::wide`] unless `rows` pinned a
/// row count, in which case the columns fall out of it — which is where
/// `Fill` starts to matter, since 64 lamps on 3 rows needs 22 columns and
/// leaves the last row two slots short.
///
/// The dressing is a **parameter**, not something this reads: since #869 it is
/// live config ([`crate::config::core_leds`]), which is also what makes the
/// shape choice testable at all — a function that resolved it itself would
/// depend on the ambient environment *and* on which test ran first.
fn core_led_matrix_for(cfg: CoreLeds, cores: usize) -> LedMatrix {
    let base = match cfg.rows {
        Some(rows) => LedMatrix::new(cfg.style, cores.max(1).div_ceil(rows), rows),
        None => LedMatrix::wide(cfg.style, cores),
    };
    base.color(cfg.color).fill(cfg.fill)
}

/// The hover readout for the LED panel.
///
/// The `FlowBox` this replaced put a bare `"42%"` tooltip on each bar, which
/// could say *how* busy a bar was but never *which core* it was — you had to
/// count bars. One panel-wide summary that names the busiest core is strictly
/// more informative in aggregate, at the cost of the per-lamp readout; a
/// pointer-precise per-lamp tooltip would need the inverse of
/// `PixelSurface`'s letterbox transform and is left as a follow-up.
fn core_panel_tooltip(per_core: &[f64]) -> String {
    if per_core.is_empty() {
        return "No per-core data".to_string();
    }
    let sum: f64 = per_core.iter().sum();
    let cores = u64::try_from(per_core.len()).unwrap_or(u64::MAX);
    let avg = sum / cast::u64_to_f64(cores) * 100.0;
    // `partial_cmp` rather than `total_cmp` would have to handle NaN; the
    // fold below simply never adopts a NaN as the new maximum, so a garbage
    // sample can't win the "busiest" title.
    let (busiest, peak) =
        per_core
            .iter()
            .enumerate()
            .fold((0usize, f64::NEG_INFINITY), |(bi, bv), (i, &v)| {
                if v > bv { (i, v) } else { (bi, bv) }
            });
    format!(
        "{} cores \u{00b7} avg {avg:.0}% \u{00b7} max {:.0}% (core {busiest})",
        per_core.len(),
        peak.max(0.0) * 100.0,
    )
}

/// The row container the LED panel sits in.
///
/// The `gtk::Box` carries the row's padding, not the surface: `PixelSurface`
/// computes its letterbox against the widget allocation rather than the CSS
/// content box, so CSS padding set on the surface itself would be painted over.
///
/// Split out from [`build_per_core_leds_row`] so `led_panel_layout_tests` can
/// measure the **real** arrangement rather than a copy of it — that function
/// binds `sensors::cpu()` inline and needs a registered `Registry` to run.
fn core_panel_row() -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    row.add_css_class("ts-cores-row");
    // The *box* centres, and the surface inside it does not expand. Both
    // halves matter, and getting either wrong inflates the CPU card:
    // `GtkBoxLayout`'s opposite-orientation measure hands an **expanding**
    // child all the space it is measuring for, and an aspect-locked
    // height-for-width surface handed 400 px of width answers "then I am 400 px
    // tall". Centring at the box level instead means the box asks its child for
    // a natural 93 px, gets a 93 px height back, and spends the slack on
    // centring — which is what `a_wide_card_cannot_inflate_the_row_height`
    // pins. (Measured: with `hexpand` on the surface, a 400 px card produced a
    // 400 px-tall row.)
    row.set_halign(gtk::Align::Center);
    row.set_hexpand(true);
    row
}

/// The raster surface the LED panel draws into, configured but not yet bound.
///
/// **Never expanding**, for the reason [`core_panel_row`] spells out: an
/// expanding `PixelSurface` is handed the card's whole width at measure time
/// and, being aspect-locked, answers with a matching height. It asks for its
/// natural buffer size and nothing more; [`core_panel_row`] does the centring.
///
/// See [`core_panel_row`] for why this is a separate constructor.
fn core_panel_surface() -> PixelSurface {
    let panel = PixelSurface::new();
    panel.set_halign(gtk::Align::Center);
    panel.set_valign(gtk::Align::Center);
    panel
}

/// The surface the LED panel draws into (#1156) — the only one that draws
/// anything since #1157.
///
/// The same alignment contract as [`core_panel_surface`], for the same two
/// reasons: `GlSurface::measure` also answers `(0, natural, -1, -1)` with an
/// aspect-locked height-for-width natural size, so an expanding one handed the
/// card's whole width would answer with a matching height and inflate the row.
fn core_panel_gl_surface() -> GlSurface {
    let panel = GlSurface::new();
    panel.set_halign(gtk::Align::Center);
    panel.set_valign(gtk::Align::Center);
    panel
}

/// Whether the panel's pipeline can draw — GL, or the broken-widget
/// placeholder once a context has failed or this driver has refused
/// `preem.led_matrix` (#1156, and the placeholder rather than the kit since
/// #1157).
///
/// Asked **once per tick** rather than once at build time, which is what makes
/// the fallback reach this widget at all: the panel is not in the plugin tree,
/// so `preem_gl::install`'s context-failure hook — which rebuilds every plugin
/// chip and asks the reconciler for a re-map — sweeps nothing here. Both of the
/// latches `arm_for` folds in are sticky for the session, so the cost of asking
/// again is one `Vec` scan against a list that is empty on a healthy session,
/// once a second, and the benefit is that a context that dies under a live
/// drawer costs the panel one frame instead of the rest of the session.
fn core_panel_arm() -> preem_gl::Arm {
    preem_gl::arm_for(preem_gl::LED_MATRIX)
}

/// The logical size the panel occupies at `scale` — what the GL arm draws into,
/// and what the placeholder asks for so an empty row keeps the drawn row's
/// footprint (PR #1356 review, H2).
///
/// Read off the same `kit::LedMatrix` and the same [`core_panel_scale`] the GL
/// arm maps from, never spelled again: a hand-written pair would be a second
/// answer to "how big is this panel" and the two would drift the first time the
/// kit's cell pitch moved.
fn core_panel_footprint(matrix: &LedMatrix, scale: u32) -> (u32, u32) {
    let dim = |value: usize| u32::try_from(value).unwrap_or(0).saturating_mul(scale);
    (dim(matrix.width()), dim(matrix.height()))
}

/// The RGBA8 length a `width` x `height` transparent buffer needs, saturating.
///
/// Saturating rather than panicking because this runs inside a `bind` apply
/// closure on the GTK main thread, where an overflow would take the shell's
/// main loop with it — and because a saturated length simply fails
/// `PixelSurface`'s own `rgba_len_ok` and lands back on the 0x0 placeholder,
/// which is the honest degradation rather than a crash.
fn blank_len(width: u32, height: u32) -> usize {
    usize::try_from(width)
        .unwrap_or(0)
        .saturating_mul(usize::try_from(height).unwrap_or(0))
        .saturating_mul(4)
}

/// The row's single child, rebuilt if the arm no longer matches it.
///
/// A `gtk::Box` holding exactly one surface, rather than a `gtk::Stack` of two:
/// the loser would still be measured (a `Stack` measures every page) and the
/// swap happens at most once in a session's life.
///
/// The non-GL child is a [`PixelSurface`] that is never given any pixels — the
/// placeholder, the same empty `PixelSurface` a plugin's preem node degrades to
/// (`preem_render::map_widget`). It stays a real widget rather than an empty
/// row so the tooltip still names every core's load, which is the one thing
/// this panel can still tell the reader with no GPU.
fn core_panel_child(row: &gtk::Box, arm: preem_gl::Arm) -> gtk::Widget {
    let wants_gl = arm == preem_gl::Arm::Gl;
    if let Some(child) = row.first_child() {
        if child.is::<GlSurface>() == wants_gl {
            return child;
        }
        row.remove(&child);
    }
    let fresh: gtk::Widget = if wants_gl {
        core_panel_gl_surface().upcast()
    } else {
        core_panel_surface().upcast()
    };
    row.append(&fresh);
    fresh
}

/// The per-core strip: an LED panel — one lamp per core, each lit to that
/// core's load ("Blinken Lichten", #857).
///
/// # It cannot repeat #702
///
/// The `gtk::FlowBox` of 64 vertical `ProgressBar`s this replaced was the
/// second answer to #702, whose first answer — a single-line `gtk::Box` — had a
/// *minimum* width of `n·8 + (n−1)·4` = **764 px at 64 cores**, because every
/// bar carried a hard `min-width: 8px` CSS floor and 64 floors add up. No
/// container could negotiate that down, and through `page_grid`'s homogeneous
/// columns it doubled the whole drawer's minimum width.
///
/// The panel's minimum width at 64 cores is **0 px**, on any core count, for
/// two independent reasons:
///
/// 1. It is **one widget**, not `n`. There are no per-child floors to add up —
///    the lamps are pixels in a buffer, not widgets in a container.
/// 2. `PixelSurface::measure` returns `(0, natural, -1, -1)`: its minimum is
///    hard-coded to `0` on both axes so CSS/layout can shrink it freely, and
///    its *natural* size (181×49 px at 64 cores in the default rectangle,
///    times [`core_panel_scale`]) is only ever a request. The `ts-cores-row`
///    wrapper carries the row's padding and a `min-height`, deliberately never
///    a `min-width`.
///
/// Under-allocated, the surface letterboxes the buffer down rather than forcing
/// the container wider — so the failure mode is a smaller panel, not a wider
/// drawer.
///
/// # Redraw
///
/// Signal-driven, no animation timer: `sensors::cpu()` ticks once a second and
/// each tick rasterises one frame (~116 µs on VFD at 64 cores, measured
/// `--release`) and swaps the texture. Same-size swaps take
/// `PixelSurface`'s `queue_draw` path rather than `queue_resize`.
///
/// Since #869 the dressing is the **second** input: `core-leds.toml` is live
/// config, so a saved edit re-fires this binding and re-skins the panel with
/// the shell up. `map_ref!` folds the two sources into one signal rather than
/// having the apply closure read a snapshot, so a config change repaints
/// immediately instead of on the next CPU tick.
fn build_per_core_leds_row() -> gtk::Box {
    per_core_leds_row(sensors::cpu(), core_leds::signal())
}

/// [`build_per_core_leds_row`] with its two live inputs handed in.
///
/// The split is #831's shape applied one level out from
/// [`bind_per_core_leds`], and #1040 V3 is why it goes this far: #869 moved
/// the feature's central wiring — the `map_ref!` that folds the config signal
/// in beside the CPU one — into the builder, where both accessors
/// `.expect()` without a registered `Registry` and so nothing could drive it.
/// Dropping `core_leds::signal()` from that fold kills #869's entire payoff
/// (the panel stops re-skinning on a save) and left the suite green;
/// `bind_per_core_leds`' own tests pin the apply closure, not what feeds it.
///
/// What stays unpinned is now the *one* line above: the two accessor calls.
fn per_core_leds_row<C, L>(cpu: C, leds: L) -> gtk::Box
where
    C: Signal<Item = CpuLoad> + 'static,
    L: Signal<Item = CoreLeds> + 'static,
{
    let row = core_panel_row();
    // Seed the row's surface at build time so the drawer never opens onto an
    // empty row (#1156 review, LOW 1). `sensors::cpu()` ticks at 1 Hz, and
    // before #1156 the surface was appended here rather than created inside
    // the apply closure — without this line a cold drawer open could measure a
    // 0 px-tall Blinken Lichten row for up to a second and then jump. The
    // closure still owns the *choice*: `core_panel_child` returns this child
    // untouched when the arm still matches and swaps it when it does not, so
    // the per-tick re-resolve that the fallback depends on is unaffected.
    let _seeded = core_panel_child(&row, core_panel_arm());

    let dressed = map_ref! {
        let cpu = cpu,
        let leds = leds =>
        (cpu.clone(), *leds)
    };
    bind_per_core_leds(&row, dressed);

    row
}

/// Rasterise one LED frame per emission into `panel`, in the dressing the
/// emission carries.
///
/// Split out of [`build_per_core_leds_row`] so this `bind` call site's
/// `WeakRef` contract (#224, `hytte-reactive/src/bind.rs:16-22`) can be driven
/// with a synthetic signal in tests, the same extraction #772 made for its
/// four sites. The builder reads `sensors::cpu()` and
/// [`core_leds::signal`] inline, both of
/// which `.expect()` without a registered `Registry` (#831). This is the
/// successor of #831's `cores_row` site in this file: #857 replaced the
/// `gtk::FlowBox` of per-core `ProgressBar`s with the LED panel, carrying the
/// same untestable inline accessor across.
fn bind_per_core_leds<S>(row: &gtk::Box, signal: S)
where
    S: Signal<Item = (CpuLoad, CoreLeds)> + 'static,
{
    bind(signal, row, move |row, (c, leds): (CpuLoad, CoreLeds)| {
        let levels: Vec<f32> = c
            .per_core
            .iter()
            .map(|&load| cast::f64_to_f32(load))
            .collect();
        let matrix = core_led_matrix_for(leds, levels.len());
        let scale = core_panel_scale(matrix.width(), matrix.height());
        let arm = core_panel_arm();
        let child = core_panel_child(row, arm);
        match arm {
            // The GPU arm (#1156): the same lamps, resolved at the screen's
            // resolution rather than replicated `scale`-wide by the nearest-
            // neighbour upscale. The palette is resolved **here**, in whatever
            // pin scope the shell is in, and handed to the mapping — which is
            // why `led_matrix_surface` takes a snapshot rather than reading
            // one, and why both arms tint identically.
            preem_gl::Arm::Gl => {
                let surface: &GlSurface = child
                    .downcast_ref()
                    .expect("core_panel_child returns a GlSurface on the GL arm");
                let kit = preem_gl::led_matrix_surface(
                    &matrix,
                    &levels,
                    scale,
                    &palette_snapshot(leds.style),
                );
                surface.set_state(
                    preem_gl::LED_MATRIX,
                    kit.width,
                    kit.height,
                    &std::sync::Arc::new(kit.uniforms),
                );
            }
            // No pipeline, so nothing to draw: the broken-widget placeholder,
            // an empty `PixelSurface` (#1157). The kit rasterised here until
            // then — the #857 path — and retiring the shell's CPU renderer
            // means retiring it here too rather than keeping one widget's
            // private second implementation alive. `preem_gl`'s own hook has
            // already written the journal line naming `preem.led_matrix` and
            // the driver's reason; the tooltip below still reports every core's
            // load, so the row keeps saying something.
            //
            // **It keeps the panel's footprint**, which is where it differs
            // from the 0x0 placeholder a plugin's preem node degrades to, and
            // the difference is load-bearing twice (PR #1356 review, H2). A
            // `PixelSurface` given no pixels measures 0x0 on both axes
            // (`pixels.rs`'s `render_nothing`), and this row is `halign:
            // Center` over its child — so a 0x0 placeholder collapses the row
            // to its CSS padding, the card reflows the moment GL dies, and the
            // tooltip that is this widget's whole remaining output has a hover
            // target of *one point* (`graphene_rect_contains_point` is
            // inclusive, so a degenerate rect contains exactly its origin).
            // A fully transparent buffer at the size the GL arm would have
            // drawn fixes both: nothing is painted, the row occupies what it
            // always did, and the hover target is the panel's own area.
            //
            // `set_size_request` would have been the obvious way to ask for
            // that and is the wrong one: it sets a **minimum**, and the row's
            // minimum width being 0 on any core count is the #702
            // non-regression (`the_panel_row_keeps_the_702_geometry`). A
            // buffer sets the **natural** size instead — `PixelSurface::measure`
            // hard-codes its minimum to 0 on both axes — so the footprint comes
            // back without a floor coming with it.
            //
            // The allocation is one zeroed buffer per tick on a box whose GL is
            // broken, and `set_pixels`' own byte-compare settles every tick
            // after the first without uploading anything. That is also why
            // `matrix`/`scale` above stay hoisted out of the two arms rather
            // than moved into the `Gl` one (PR #1356 review, L2): both arms
            // need the geometry now.
            preem_gl::Arm::Placeholder => {
                let surface: &PixelSurface = child
                    .downcast_ref()
                    .expect("core_panel_child returns a PixelSurface off the GL arm");
                let (width, height) = core_panel_footprint(&matrix, scale);
                surface.set_scale(1);
                surface.set_pixels(width, height, &vec![0_u8; blank_len(width, height)]);
            }
        }
        // **On the row, not on the child** (PR #1356 review, H2). GTK's tooltip
        // query walks *up* from the widget the pointer picked, so a tooltip on
        // the row is found from anywhere inside it — including the `.ts-cores-row`
        // padding strip, which belongs to the row and not to the surface — while
        // one armed on the child is found only over the child itself. It also
        // survives `core_panel_child`'s swap, which throws the old widget away.
        row.set_tooltip_text(Some(&core_panel_tooltip(&c.per_core)));
    });
}

fn build_live_memory_row() -> adw::ActionRow {
    let row = adw::ActionRow::builder().title("Memory").build();
    bind(
        sensors::memory().map(|m| {
            if m.total == 0 {
                "—".to_string()
            } else {
                let pct = (cast::u64_to_f64(m.used) / cast::u64_to_f64(m.total)) * 100.0;
                format!("{} / {} ({pct:.0}%)", fmt_bytes(m.used), fmt_bytes(m.total))
            }
        }),
        &row,
        |r, t| r.set_subtitle(&t),
    );

    let bar = gtk::ProgressBar::new();
    bar.add_css_class("ts-stat-progress");
    bar.set_valign(gtk::Align::Center);
    bind(
        sensors::memory().map(|m| {
            if m.total == 0 {
                0.0
            } else {
                let frac = cast::u64_to_f64(m.used) / cast::u64_to_f64(m.total);
                frac.clamp(0.0, 1.0)
            }
        }),
        &bar,
        gtk::ProgressBar::set_fraction,
    );
    row.add_suffix(&bar);

    row
}

fn build_live_swap_row() -> adw::ActionRow {
    let row = adw::ActionRow::builder().title("Swap").build();

    // Hide entirely when no swap is configured.
    bind(
        sensors::memory().map(|m| m.swap_total > 0),
        &row,
        gtk::prelude::WidgetExt::set_visible,
    );

    bind(
        sensors::memory().map(|m| {
            if m.swap_total == 0 {
                String::new()
            } else {
                let pct = (cast::u64_to_f64(m.swap_used) / cast::u64_to_f64(m.swap_total)) * 100.0;
                format!(
                    "{} / {} ({pct:.0}%)",
                    fmt_bytes(m.swap_used),
                    fmt_bytes(m.swap_total)
                )
            }
        }),
        &row,
        |r, t| r.set_subtitle(&t),
    );

    let bar = gtk::ProgressBar::new();
    bar.add_css_class("ts-stat-progress");
    bar.set_valign(gtk::Align::Center);
    bind(
        sensors::memory().map(|m| {
            if m.swap_total == 0 {
                0.0
            } else {
                let frac = cast::u64_to_f64(m.swap_used) / cast::u64_to_f64(m.swap_total);
                frac.clamp(0.0, 1.0)
            }
        }),
        &bar,
        gtk::ProgressBar::set_fraction,
    );
    row.add_suffix(&bar);

    row
}

fn build_live_processes_row() -> adw::ActionRow {
    let row = adw::ActionRow::builder().title("Processes").build();
    let count_label = gtk::Label::new(None);
    count_label.set_valign(gtk::Align::Center);
    bind(
        sensors::process_count().map(|n| format!("{n}")),
        &count_label,
        |label, txt| label.set_text(&txt),
    );
    row.add_suffix(&count_label);
    row
}

/// Fixed natural width (in characters) of the GPU row's title/subtitle — see
/// [`fixed_width_label`] and this module's #1302 fix-round-2 notes. The
/// title is the fixed literal "GPU" and could take any small cap; the
/// subtitle is the driver-reported device name.
const GPU_TITLE_CHARS: i32 = 6;
const GPU_SUBTITLE_CHARS: i32 = 20;

/// The GPU row's static shape — everything [`build_live_gpu_row`] builds
/// except the `bind(sensors::gpu(), …)` calls, which need a registered
/// `sensors` service. Extracted so the colocated `#[gtk::test]` can drive the
/// real production row construction (constants, `slim_row` call, suffix
/// widget) without a registry — the same reasoning
/// `notifications.rs`'s `build_history_app_row_shell` extraction documents
/// (round 3 review, MED: a test that reconstructs its own
/// `fixed_width_label`/`slim_row` call instead of going through the
/// production builder stays green when production regresses).
///
/// Returns the row, the subtitle label (bind target for the device name) and
/// the suffix label (bind target for temp/load).
fn build_gpu_row_shell() -> (gtk::ListBoxRow, gtk::Label, gtk::Label) {
    let slim = slim_row(GPU_TITLE_CHARS, GPU_SUBTITLE_CHARS);
    slim.title.set_text("GPU");

    let suffix = gtk::Label::new(None);
    suffix.set_valign(gtk::Align::Center);
    slim.suffixes.append(&suffix);

    (slim.row, slim.subtitle, suffix)
}

/// **#1302 fix round 2**: rebuilt on [`slim_row`] (via [`build_gpu_row_shell`])
/// rather than `AdwActionRow` — see that function's doc and
/// `components::format::truncate_for_row`'s for why `subtitle_lines(1)` alone
/// didn't bound this row's natural width.
fn build_live_gpu_row() -> gtk::ListBoxRow {
    let (row, subtitle, suffix) = build_gpu_row_shell();

    // Hide when no GPU detected.
    bind(
        sensors::gpu().map(|g| g.is_some()),
        &row,
        gtk::prelude::WidgetExt::set_visible,
    );

    bind(
        sensors::gpu().map(|g| match g {
            Some(state) => state.name.clone(),
            None => String::new(),
        }),
        &subtitle,
        apply_gpu_name_subtitle,
    );

    bind(
        sensors::gpu().map(|g| match g {
            Some(state) => match state.temperature_celsius {
                Some(t) => format!("{t:.0} \u{00b0}C"),
                None => match state.load {
                    Some(l) => format!("{:.0}%", l * 100.0),
                    None => String::new(),
                },
            },
            None => String::new(),
        }),
        &suffix,
        |label, txt| {
            label.set_text(&txt);
            label.set_visible(!txt.is_empty());
        },
    );

    row
}

/// Set the GPU row's subtitle label (and mirroring tooltip) from the device
/// `name`. Extracted out of [`build_live_gpu_row`]'s `bind` closure — a plain
/// `fn` rather than a closure, so the colocated `#[gtk::test]` can drive it
/// directly without a registered `sensors` service (#1302).
///
/// `label`'s own natural width is fixed at construction
/// ([`fixed_width_label`], via [`slim_row`]) regardless of what text lands
/// here — the driver-reported device name can be any length without the row
/// (and so the drawer) following it. `name` is owned rather than `&str`
/// because `bind`'s `apply: Fn(&W, S::Item)` (`hytte-reactive/src/bind.rs:36`)
/// takes the signal's `String` item by value — an inline closure isn't
/// linted for this, but a named `fn` with the same signature is (cf.
/// `overlays/prompt.rs`'s `show_prompt`).
#[allow(clippy::needless_pass_by_value)]
fn apply_gpu_name_subtitle(label: &gtk::Label, name: String) {
    label.set_text(&name);
    label.set_visible(!name.is_empty());
    label.set_tooltip_text(if name.is_empty() { None } else { Some(&name) });
}

/// Fixed natural width (in characters) of a disk-mount row's title/subtitle
/// — see [`fixed_width_label`] and this module's #1302 fix-round-2 notes.
/// The subtitle is never populated (no per-mount subtitle content today) but
/// still gets a cap, on the same principle as [`FAILED_UNIT_SUBTITLE_CHARS`].
///
/// **Round 3 review, HIGH**: 28 was chosen against the mount path's length,
/// not the drawer's budget — with the value suffix (then unbounded) it
/// pinned the Disks page at a permanent 594px against a 618px clamp (up from
/// a pre-#1302 375px for an ordinary mount). The budget is the drawer floor,
/// `scale(360)` (327px at the test font): with [`DISK_VALUE_CHARS`] now also
/// fixed-width, 10 chars is what keeps the page's `#[gtk::test]`-asserted
/// `page_natural_width <= scale(360)` — enough for `/`, `/home`, `/boot/efi`;
/// a longer bind-mount path ellipsises, same as every other capped field.
const DISK_MOUNT_TITLE_CHARS: i32 = 8;
const DISK_MOUNT_SUBTITLE_CHARS: i32 = 20;
/// Fixed natural width (in characters) of a disk-mount row's usage value —
/// round 3 review, HIGH (LOW-3 in the original): the value, not the path, is
/// the field that actually changes per tick (`fmt_bytes`'s output length
/// grows with the number — `45.2 GiB / 100.0 GiB (45%)`, the review's own
/// realistic example, is 26 characters; `fmt_bytes` has no unit above GiB, so
/// even a multi-TB disk stays in the low tens of characters). Right-aligned,
/// non-expanding — a value column, not a title.
const DISK_VALUE_CHARS: i32 = 8;

fn build_live_disk_expander() -> adw::ExpanderRow {
    let expander = adw::ExpanderRow::builder().title("Disk").build();
    bind(
        sensors::disk().map(|d| format!("{} mount(s)", d.mounts.len())),
        &expander,
        |r, t| r.set_subtitle(&t),
    );

    reactive_list(
        &expander,
        sensors::disk().map(|d| d.mounts),
        build_disk_mount_row,
        None::<fn() -> gtk::ListBoxRow>,
    );

    expander
}

/// One row of the disk-mounts list. Extracted from [`build_live_disk_expander`]
/// (byte-identical body, modulo the closure capture becoming a parameter) so
/// the colocated `#[gtk::test]` can build a row directly, the same reasoning
/// [`rebuild_top_apps`] documents for its own extraction.
///
/// **#1302 fix round 2**: rebuilt on [`slim_row`] rather than `AdwActionRow`
/// — see that function's doc and `components::format::truncate_for_row`'s for
/// why `title_lines(1)` alone didn't bound this row's natural width.
fn build_disk_mount_row(m: &sensors::DiskMount) -> gtk::ListBoxRow {
    let slim = slim_row(DISK_MOUNT_TITLE_CHARS, DISK_MOUNT_SUBTITLE_CHARS);
    // `gtk::Label::set_text` never interprets markup — unlike
    // `AdwActionRow::set_title`, which needed `markup::plain_text` (#753)
    // for exactly this kind of free-form text (a mount path, `&` included).
    slim.title.set_text(&m.path);
    // The row's own natural width is fixed by `slim_row`'s title label
    // ([`fixed_width_label`]), independent of the path's length (#1302 fix
    // round 2); the tooltip still carries the full path.
    slim.row.set_tooltip_text(Some(&m.path));
    let frac = if m.total_bytes > 0 {
        cast::u64_to_f64(m.used_bytes) / cast::u64_to_f64(m.total_bytes)
    } else {
        0.0
    };
    let pct = frac * 100.0;
    let usage_text = format!(
        "{} / {} ({pct:.0}%)",
        fmt_bytes(m.used_bytes),
        fmt_bytes(m.total_bytes),
    );
    // The usage string is what actually changes per tick, not the mount
    // path — round 3 review, HIGH (LOW-3 in the original): an unbounded
    // value label let the page keep moving as the byte counts crossed a
    // digit (`1 B / 2 B (50%)` → 511px, `1.1 TiB / 2.1 TiB (53%)` → 616px,
    // same mount). Fixed-width, right-aligned, non-expanding — a value
    // column, not a title — with the full string in a tooltip.
    let label = fixed_width_label(DISK_VALUE_CHARS);
    label.set_text(&usage_text);
    label.set_hexpand(false);
    label.set_xalign(1.0);
    label.set_halign(gtk::Align::End);
    label.set_valign(gtk::Align::Center);
    label.set_tooltip_text(Some(&usage_text));
    slim.suffixes.append(&label);
    let bar = gtk::ProgressBar::new();
    bar.add_css_class("ts-stat-progress");
    bar.set_valign(gtk::Align::Center);
    bar.set_fraction(frac.clamp(0.0, 1.0));
    slim.suffixes.append(&bar);
    slim.row
}

/// Disk I/O throughput history row, mirroring the network traffic row
/// (`crate::panels::network::traffic`): a full-width auto-scaling
/// [`Sparkline`](hytte::ui::Sparkline) of the aggregate `read + write` rate, a `↓ read ↑ write`
/// current-rate line, a `min … · max …` line over the graph window, and a
/// `total ↓ … ↑ …` cumulative-since-boot line.
///
/// Soft defaults (flagged for review, both mirroring the network row):
/// - **aggregate** across physical disks, not per-device;
/// - **one combined series** (read + write summed into the graph), with the
///   read/write split shown in the value labels rather than as two lines.
fn build_history_disk_io_row() -> gtk::Box {
    // Same window the Sparkline keeps (see `build_history_row`), so the min/max
    // labels describe exactly the samples on screen.
    const WINDOW: usize = 60;

    let outer = gtk::Box::new(gtk::Orientation::Vertical, 2);
    outer.set_hexpand(true);

    let (top_row, spark, top_value) = build_history_row("Disk I/O");
    // Throughput has no fixed ceiling — auto-scale to the window max.
    spark.set_domain_max(None);
    // Units live in the detail rows below, so the right-hand slot is redundant
    // (mirrors the network per-interface row).
    top_value.set_visible(false);
    top_row.set_hexpand(true);
    outer.append(&top_row);

    // Current ↓ read ↑ write rate.
    let rate_label = gtk::Label::new(None);
    rate_label.add_css_class("ts-stat-value");
    rate_label.set_xalign(0.0);
    rate_label.set_margin_start(crate::scale::scale(88));
    outer.append(&rate_label);

    // min / max of the combined rate over the graph window.
    let minmax_label = gtk::Label::new(None);
    minmax_label.add_css_class("ts-stat-value");
    minmax_label.set_xalign(0.0);
    minmax_label.set_margin_start(crate::scale::scale(88));
    outer.append(&minmax_label);

    // Cumulative read / write since boot.
    let total_label = gtk::Label::new(None);
    total_label.add_css_class("ts-stat-value");
    total_label.set_xalign(0.0);
    total_label.set_margin_start(crate::scale::scale(88));
    total_label.set_margin_bottom(4);
    outer.append(&total_label);

    // Our own ring of the combined-rate samples, so we can label min/max over
    // the window (the Sparkline doesn't expose its buffer).
    let window: Rc<RefCell<VecDeque<f64>>> = Rc::new(RefCell::new(VecDeque::with_capacity(WINDOW)));

    bind(sensors::disk_io_history(), &outer, move |_, h| {
        spark.set_samples(&h);
    });
    bind(sensors::disk_io(), &outer, move |_, io| {
        let combined = io.read_bps + io.write_bps;
        {
            let mut w = window.borrow_mut();
            if w.len() == WINDOW {
                w.pop_front();
            }
            w.push_back(combined);
        }

        rate_label.set_text(&format!(
            "\u{2193} {} \u{2191} {}",
            fmt_rate(io.read_bps),
            fmt_rate(io.write_bps),
        ));

        let (mut min, mut max) = (f64::INFINITY, 0.0_f64);
        for &v in window.borrow().iter() {
            min = min.min(v);
            max = max.max(v);
        }
        if !min.is_finite() {
            min = 0.0;
        }
        minmax_label.set_text(&format!(
            "min {} \u{00b7} max {}",
            fmt_rate(min),
            fmt_rate(max),
        ));

        total_label.set_text(&format!(
            "total \u{2193} {} \u{2191} {}",
            fmt_bytes(io.total_read_bytes),
            fmt_bytes(io.total_write_bytes),
        ));
    });

    outer
}

fn build_history_cpu_row() -> gtk::Box {
    let (row, spark, value) = build_history_row("CPU");
    spark.set_domain_max(Some(1.0));

    let value_clone = value.clone();
    bind(sensors::cpu(), &row, move |_, c: CpuLoad| {
        value_clone.set_text(&format!("{:.0}%", c.overall * 100.0));
    });
    // History now lives in the sensors service (#231): snapshot the ring into
    // the sparkline rather than pushing per-emit, so it's shared across monitors
    // and survives a lazily-rebuilt page.
    bind(sensors::cpu_history(), &row, move |_, h| {
        spark.set_samples(&h);
    });

    row
}

/// Expandable CPU history row: collapsed shows the overall `Sparkline`;
/// expanded switches to the per-core [`MultiSparkline`] (overall is hidden).
///
/// A [`gtk::Stack`] with `vhomogeneous(false)` and a crossfade transition
/// lets the card grow in height when the user expands. The collapsed page is
/// produced by [`build_history_cpu_row`]; the expanded page inlines the former
/// `build_history_per_core_row` content so both graphs share one row slot.
///
/// Activating the row (clicking) toggles between states. The state lives in
/// the `Stack` itself, so it lasts as long as the page does: each drawer builds
/// its Stats page once (`modal::ensure_page`) and keeps it, so an expanded row
/// is **still expanded** after the drawer closes and reopens. Only a rebuild
/// (`modal::close_all`, on a monitor hot-plug) starts it collapsed again.
///
/// Returns a [`gtk::ListBoxRow`] so it slots into the [`adw::PreferencesGroup`]
/// boxed-list in source order (same routing fix as [`history_row_wrapper`]).
fn build_expandable_cpu_history_row() -> gtk::ListBoxRow {
    // ── Collapsed page: overall CPU sparkline ──────────────────────────────
    let overall_box = build_history_cpu_row();

    // ── Expanded page: per-core MultiSparkline ─────────────────────────────
    // Per-core load is a fraction in 0..=1, so the domain is fixed (same as
    // the overall sparkline) rather than auto-scaled.
    let percore_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    percore_box.add_css_class("ts-history-row");
    percore_box.set_hexpand(true);

    let percore_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let percore_name = gtk::Label::new(Some("Per-core history"));
    percore_name.add_css_class("ts-stat-name");
    percore_name.set_xalign(0.0);
    percore_name.set_hexpand(true);
    percore_header.append(&percore_name);

    let percore_value = gtk::Label::new(None);
    percore_value.add_css_class("ts-stat-value");
    percore_value.set_xalign(1.0);
    percore_header.append(&percore_value);
    percore_box.append(&percore_header);

    let percore_graph = MultiSparkline::new(60);
    percore_graph.set_domain_max(Some(1.0));
    percore_graph.widget().set_hexpand(true);
    percore_box.append(percore_graph.widget());

    // History now lives in the sensors service (#338): snapshot the per-core
    // ring set into the MultiSparkline via `set_frames` rather than pushing a
    // frame per emit, so it's shared across monitors and backfills a lazily
    // (re)built page instantly. The value label still reads the live snapshot.
    let percore_value_c = percore_value.clone();
    bind(sensors::cpu(), &percore_box, move |_, c: CpuLoad| {
        percore_value_c.set_text(&format!(
            "{} cores \u{00b7} {:.0}%",
            c.per_core.len(),
            c.overall * 100.0
        ));
    });
    let percore_graph_c = percore_graph.clone();
    bind(
        sensors::cpu_per_core_history(),
        &percore_box,
        move |_, h| {
            percore_graph_c.set_frames(&h);
        },
    );

    // ── Stack: vhomogeneous(false) so the card grows on expand ───────────
    let stack = gtk::Stack::new();
    stack.set_vhomogeneous(false);
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_hexpand(true);
    stack.add_named(&overall_box, Some("overall"));
    stack.add_named(&percore_box, Some("percore"));
    // Default to collapsed; not persisted across rebuilds.
    stack.set_visible_child_name("overall");

    // ── Chevron: trailing affordance showing collapsed/expanded state ─────
    let chevron = gtk::Image::from_icon_name("pan-end-symbolic");
    chevron.set_valign(gtk::Align::Center);
    chevron.set_icon_size(gtk::IconSize::Normal);

    // ── Outer box: hosts stack + chevron, receives the GestureClick ───────
    // adw::PreferencesGroup's internal GtkListBox does NOT activate plain
    // GtkListBoxRows on click (only its own Adw row types), so we cannot rely
    // on connect_activate.  A GestureClick on the content widget fires directly
    // on pointer release, independent of list activation.
    let outer_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    outer_box.set_hexpand(true);
    outer_box.append(&stack);
    outer_box.append(&chevron);

    let gesture = gtk::GestureClick::new();
    let stack_for_gesture = stack.clone();
    let chevron_for_gesture = chevron.clone();
    gesture.connect_released(move |gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let expanded = stack_for_gesture.visible_child_name().as_deref() == Some("percore");
        if expanded {
            stack_for_gesture.set_visible_child_name("overall");
            chevron_for_gesture.set_icon_name(Some("pan-end-symbolic"));
        } else {
            stack_for_gesture.set_visible_child_name("percore");
            chevron_for_gesture.set_icon_name(Some("pan-down-symbolic"));
        }
    });
    outer_box.add_controller(gesture);

    // ── Row wrapper: NOT activatable (gesture handles click) ──────────────
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_hexpand(true);
    row.set_child(Some(&outer_box));

    row
}

/// Collapsed page for [`build_expandable_cpu_clock_row`]: aggregate CPU clock
/// `Sparkline`. Per #214's locked design, the aggregate is the **maximum**
/// current frequency across cores (`CpuFreq::max_hz`), and the graph is
/// normalized against `max_ceiling_hz` (the highest `cpuinfo_max_freq`) so the
/// axis is a fixed 0→max-clock domain that shows headroom rather than
/// auto-scaling to the live window.
fn build_history_cpu_clock_row() -> gtk::Box {
    let (row, spark, value) = build_history_row("Clock");
    spark.set_domain_max(Some(1.0));

    let value_clone = value.clone();
    bind(sensors::cpu_freq(), &row, move |_, f: CpuFreq| {
        value_clone.set_text(&fmt_hz(f.max_hz));
    });
    // History (the max_ceiling_hz-normalized aggregate clock) is hoisted into
    // the sensors service (#338): snapshot the ring rather than pushing per-emit,
    // so it's shared across monitors and survives a lazily-rebuilt page.
    bind(sensors::cpu_freq_history(), &row, move |_, h| {
        spark.set_samples(&h);
    });

    row
}

/// Expandable CPU-clock history row: collapsed shows the aggregate (max
/// across cores) clock `Sparkline`; expanded switches to the per-core
/// [`MultiSparkline`], each series normalized to the shared `max_ceiling_hz`.
///
/// This is #214, the UI half completing the cpufreq work merged in #241 —
/// same locked design as #210's CPU-usage row (Mara: reusable expand
/// mechanism, new row in the existing CPU card, not a separate card). The
/// Stack/chevron/`GestureClick` toggle here is a deliberate **parallel** of
/// [`build_expandable_cpu_history_row`] rather than a shared helper: the two
/// rows' collapsed/expanded content (sources, normalization, value
/// formatting) differ enough that factoring out just the toggle shell would
/// leave two near-identical stubs calling into it, without shrinking the
/// per-row bind logic that's the actual bulk of each function. If a third
/// expandable metric shows up, that's the point to extract the shared shell.
///
/// Graceful-degrade: when there's no cpufreq governor (VMs, missing
/// `/sys/.../cpufreq`), `sensors::cpu_freq()` publishes an empty `CpuFreq`
/// (`max_ceiling_hz == 0.0`); this row hides entirely rather than showing a
/// flat/meaningless graph, mirroring the GPU card's and swap row's self-hide.
///
/// Returns a [`gtk::ListBoxRow`] so it slots into the [`adw::PreferencesGroup`]
/// boxed-list in source order (same routing fix as [`history_row_wrapper`]).
fn build_expandable_cpu_clock_row() -> gtk::ListBoxRow {
    // ── Collapsed page: aggregate (max) clock sparkline ────────────────────
    let overall_box = build_history_cpu_clock_row();

    // ── Expanded page: per-core MultiSparkline ─────────────────────────────
    // Each core's current frequency normalized against the shared
    // max_ceiling_hz, so the domain stays a fixed 0..=1 (same axis as the
    // collapsed page) rather than auto-scaling.
    let percore_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    percore_box.add_css_class("ts-history-row");
    percore_box.set_hexpand(true);

    let percore_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let percore_name = gtk::Label::new(Some("Per-core clock"));
    percore_name.add_css_class("ts-stat-name");
    percore_name.set_xalign(0.0);
    percore_name.set_hexpand(true);
    percore_header.append(&percore_name);

    let percore_value = gtk::Label::new(None);
    percore_value.add_css_class("ts-stat-value");
    percore_value.set_xalign(1.0);
    percore_header.append(&percore_value);
    percore_box.append(&percore_header);

    let percore_graph = MultiSparkline::new(60);
    percore_graph.set_domain_max(Some(1.0));
    percore_graph.widget().set_hexpand(true);
    percore_box.append(percore_graph.widget());

    // Per-core clock history (each core normalized to the shared
    // max_ceiling_hz) is hoisted into the sensors service (#338): snapshot the
    // ring set via `set_frames` rather than pushing per-emit. The value label
    // still reads the live snapshot.
    let percore_value_c = percore_value.clone();
    bind(sensors::cpu_freq(), &percore_box, move |_, f: CpuFreq| {
        percore_value_c.set_text(&format!(
            "{} cores \u{00b7} {}",
            f.per_core.len(),
            fmt_hz(f.max_hz)
        ));
    });
    let percore_graph_c = percore_graph.clone();
    bind(
        sensors::cpu_freq_per_core_history(),
        &percore_box,
        move |_, h| {
            percore_graph_c.set_frames(&h);
        },
    );

    // ── Stack: vhomogeneous(false) so the card grows on expand ───────────
    let stack = gtk::Stack::new();
    stack.set_vhomogeneous(false);
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_hexpand(true);
    stack.add_named(&overall_box, Some("overall"));
    stack.add_named(&percore_box, Some("percore"));
    // Default to collapsed; not persisted across rebuilds.
    stack.set_visible_child_name("overall");

    // ── Chevron: trailing affordance showing collapsed/expanded state ─────
    let chevron = gtk::Image::from_icon_name("pan-end-symbolic");
    chevron.set_valign(gtk::Align::Center);
    chevron.set_icon_size(gtk::IconSize::Normal);

    // ── Outer box: hosts stack + chevron, receives the GestureClick ───────
    // adw::PreferencesGroup's internal GtkListBox does NOT activate plain
    // GtkListBoxRows on click (only its own Adw row types), so we cannot rely
    // on connect_activate.  A GestureClick on the content widget fires directly
    // on pointer release, independent of list activation.
    let outer_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    outer_box.set_hexpand(true);
    outer_box.append(&stack);
    outer_box.append(&chevron);

    let gesture = gtk::GestureClick::new();
    let stack_for_gesture = stack.clone();
    let chevron_for_gesture = chevron.clone();
    gesture.connect_released(move |gesture, _, _, _| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let expanded = stack_for_gesture.visible_child_name().as_deref() == Some("percore");
        if expanded {
            stack_for_gesture.set_visible_child_name("overall");
            chevron_for_gesture.set_icon_name(Some("pan-end-symbolic"));
        } else {
            stack_for_gesture.set_visible_child_name("percore");
            chevron_for_gesture.set_icon_name(Some("pan-down-symbolic"));
        }
    });
    outer_box.add_controller(gesture);

    // ── Row wrapper: NOT activatable (gesture handles click) ──────────────
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_hexpand(true);
    row.set_child(Some(&outer_box));

    // Graceful-degrade: hide the whole row when no cpufreq governor is
    // present (empty CpuFreq → max_ceiling_hz == 0.0), same convention as the
    // GPU card / swap row self-hides above.
    bind(
        sensors::cpu_freq().map(|f| f.max_ceiling_hz > 0.0),
        &row,
        gtk::prelude::WidgetExt::set_visible,
    );

    row
}

fn build_history_memory_row() -> gtk::Box {
    let (row, spark, value) = build_history_row("Memory");
    spark.set_domain_max(Some(1.0));

    let value_clone = value.clone();
    bind(sensors::memory(), &row, move |_, m| {
        if m.total == 0 {
            value_clone.set_text("\u{2014}");
        } else {
            let frac = (cast::u64_to_f64(m.used) / cast::u64_to_f64(m.total)).clamp(0.0, 1.0);
            value_clone.set_text(&format!("{:.0}%", frac * 100.0));
        }
    });
    bind(sensors::memory_history(), &row, move |_, h| {
        spark.set_samples(&h);
    });

    row
}

fn build_history_gpu_usage_row() -> gtk::Box {
    let (row, spark, value) = build_history_row("GPU usage");
    // Usage is a percentage — fix the scale to 0..=100 % (unlike temp, which
    // auto-scales). We push raw percent (0..=100), so the domain max is 100.
    spark.set_domain_max(Some(100.0));

    // Hide unless GPU is present with a load reading. Intel iGPUs report load
    // without a temperature, so this gate keys off `load` (not temp).
    bind(
        sensors::gpu().map(|g| g.and_then(|s| s.load).is_some()),
        &row,
        gtk::prelude::WidgetExt::set_visible,
    );

    let value_clone = value.clone();
    bind(sensors::gpu(), &row, move |_, g| {
        if let Some(state) = g
            && let Some(l) = state.load
        {
            value_clone.set_text(&format!("{:.0}%", l * 100.0));
        }
    });
    bind(sensors::gpu_load_history(), &row, move |_, h| {
        spark.set_samples(&h);
    });

    row
}

fn build_history_gpu_vram_row() -> gtk::Box {
    let (row, spark, value) = build_history_row("GPU VRAM");
    // VRAM is a percentage of total memory — fix the scale to 0..=100 % like
    // GPU usage (we push raw percent, so the domain max is 100).
    spark.set_domain_max(Some(100.0));

    // Hide unless GPU is present with both used + total VRAM readings (some
    // GPUs report load/temp but not memory).
    bind(
        sensors::gpu().map(|g| {
            g.and_then(|s| s.memory_used_bytes.zip(s.memory_total_bytes))
                .is_some()
        }),
        &row,
        gtk::prelude::WidgetExt::set_visible,
    );

    let value_clone = value.clone();
    bind(sensors::gpu(), &row, move |_, g| {
        if let Some(state) = g
            && let Some((used, total)) = state.memory_used_bytes.zip(state.memory_total_bytes)
            && total > 0
        {
            let pct = (cast::u64_to_f64(used) / cast::u64_to_f64(total) * 100.0).clamp(0.0, 100.0);
            value_clone.set_text(&format!("{pct:.0}%"));
        }
    });
    bind(sensors::gpu_vram_history(), &row, move |_, h| {
        spark.set_samples(&h);
    });

    row
}

fn build_history_gpu_temp_row() -> gtk::Box {
    let (row, spark, value) = build_history_row("GPU temp");
    spark.set_domain_max(None);

    // Hide unless GPU is present with a temperature reading.
    bind(
        sensors::gpu().map(|g| g.and_then(|s| s.temperature_celsius).is_some()),
        &row,
        gtk::prelude::WidgetExt::set_visible,
    );

    let value_clone = value.clone();
    bind(sensors::gpu(), &row, move |_, g| {
        if let Some(state) = g
            && let Some(t) = state.temperature_celsius
        {
            value_clone.set_text(&format!("{t:.0} \u{00b0}C"));
        }
    });
    bind(sensors::gpu_temp_history(), &row, move |_, h| {
        spark.set_samples(&h);
    });

    row
}

/// Services card — two boxed lists of "what on this box is broken", stacked:
/// systemd's failed units ([`build_failed_units_group`]) and the shell's own
/// flapping supervised tasks ([`build_flapping_tasks_group`], #722).
///
/// The flapping list is folded in here rather than given a page — or a
/// control-center tab — of its own because #721's health table is a
/// process-global static *inside the shell*: a control-center view would link,
/// compile, and report zero flapping tasks forever. This card already means
/// "what on this box is broken", and a shell task that keeps panicking belongs
/// next to a systemd unit that keeps failing.
///
/// Both halves are silent while everything is healthy, so on a healthy box this
/// card renders as nothing at all — exactly what the failed-units group did on
/// its own before #722.
fn build_stats_services_card() -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 12);
    card.append(&build_failed_units_group());
    card.append(&build_flapping_tasks_group());
    card
}

/// Fixed natural width (in characters) of a failed-unit row's title/subtitle
/// — see [`fixed_width_label`] and this module's #1302 fix-round-2 notes.
/// Wider than [`TOP_APPS_TITLE_CHARS`] because unit names run long
/// (`dbus-org.freedesktop.resolve1.service`-length is ordinary, per the
/// original triage) — measured at 311px against the `scale(360)` floor, so
/// no narrower than this (round 3 review: already under the floor).
const FAILED_UNIT_TITLE_CHARS: i32 = 30;
const FAILED_UNIT_SUBTITLE_CHARS: i32 = 34;

/// Failed systemd units — the first half of the Services card, flattened per
/// #311: no group description and no `Failed units` expander wrapper (both
/// duplicated the count already shown on the bar chip, and the expander hid the
/// one thing this flyout is opened to see). The failed-unit `ActionRow`s render
/// straight into the group, so the flyout *is* the list, matching the other
/// stats panels' pattern of showing their primary content directly rather than
/// behind a titled row. If every unit recovers while the panel is open, the
/// list just goes empty.
fn build_failed_units_group() -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();

    reactive_list(
        &group,
        systemd::failed_units(),
        build_failed_unit_row,
        None::<fn() -> gtk::ListBoxRow>,
    );

    group
}

/// One row of the failed-units list. Extracted from
/// [`build_failed_units_group`] (byte-identical body, modulo the closure
/// capture becoming a parameter) so the colocated `#[gtk::test]` can build a
/// row directly, the same reasoning [`rebuild_top_apps`] documents for its own
/// extraction.
///
/// **#1302 fix round 2**: rebuilt on [`slim_row`] rather than `AdwActionRow`
/// — see that function's doc and `components::format::truncate_for_row`'s for
/// why `title_lines(1)` alone didn't bound this row's natural width. The
/// description/`sub_state` subtitle is free-form text too (#753's own
/// comment already flagged it), so it gets the same fixed-width treatment as
/// the title rather than being left the one unbounded field on the row.
fn build_failed_unit_row(unit: &systemd::FailedUnit) -> gtk::ListBoxRow {
    let slim = slim_row(FAILED_UNIT_TITLE_CHARS, FAILED_UNIT_SUBTITLE_CHARS);
    // `gtk::Label::set_text` never interprets markup — unlike
    // `AdwActionRow::set_title`/`set_subtitle`, which needed
    // `markup::plain_text` (#753) for exactly this free-form text.
    slim.title.set_text(&unit.name);
    let subtitle = if unit.description.is_empty() {
        &unit.sub_state
    } else {
        &unit.description
    };
    slim.subtitle.set_text(subtitle);
    slim.subtitle.set_visible(true);
    // The row's own natural width is fixed by `slim_row`'s labels
    // ([`fixed_width_label`]), independent of either field's length (#1302
    // fix round 2); the tooltip still carries the full unit name.
    slim.row.set_tooltip_text(Some(&unit.name));

    let pill = gtk::Label::new(Some("failed"));
    pill.set_valign(gtk::Align::Center);
    pill.add_css_class("ts-pill-error");
    slim.suffixes.append(&pill);

    slim.row
}

/// Flapping supervised tasks — the shell's own half of the Services card
/// (#722), bound to the health surface `hytte_reactive::health` publishes
/// (#721). One row per *live* supervisor whose panic streak is non-zero (see
/// [`is_flapping`]).
///
/// Unlike its sibling this group carries a title and hides itself outright
/// while nothing is flapping. An untitled empty group renders as nothing, but a
/// *titled* empty one would leave a permanent header sitting on a healthy card;
/// hiding also keeps the card's own inter-group spacing honest. The title is a
/// literal, so it needs no [`markup::escape`] — an `AdwPreferencesGroup`'s
/// title label is hardcoded `use-markup="True"` with no property to flip.
///
/// `TaskHealth::name` is explicitly non-unique — `sensors` supervises four
/// tasks under one label, `upower` three — so a service with two flapping tasks
/// shows two identically-titled rows, told apart by their numbers. That is
/// deliberate: `TaskId` has no accessor to disambiguate them with, and
/// collapsing them onto the name would report one task's restarts as another's.
///
/// Entries are live, not historical (#721): a task whose supervisor has stopped
/// has no row at all, and nothing here survives a shell restart. This answers
/// "is anything flapping *right now*", which is the question the bar chip that
/// leads here also answers. That stays true of the `Returned` rows
/// `hytte_reactive::health` began keeping in #1174: the supervisor clears the
/// panic streak as it marks a row `Returned`, so a task that flapped and then
/// stopped drops out of [`is_flapping`] here and off the chip together. A
/// history view of stopped tasks would be a different card with a different
/// title, not an extra row under this one.
fn build_flapping_tasks_group() -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Flapping shell tasks")
        .build();

    bind(
        flapping_tasks().map(|tasks| !tasks.is_empty()),
        &group,
        gtk::prelude::WidgetExt::set_visible,
    );

    reactive_list(
        &group,
        flapping_tasks(),
        |task: &TaskHealth| {
            let row = adw::ActionRow::builder().activatable(false).build();
            // Task labels are `&'static str` literals today and the subtitle is
            // generated here, but keeping both literal by construction costs one
            // call and survives a future `name` that interpolates (#753).
            markup::plain_text(&row);
            row.set_title(task.name);
            row.set_subtitle(&flapping_subtitle(
                task.state,
                task.runs,
                task.panics,
                task.consecutive_panics,
                task.backoff,
            ));

            let pill = gtk::Label::new(Some("flapping"));
            pill.set_valign(gtk::Align::Center);
            pill.add_css_class("ts-pill-error");
            row.add_suffix(&pill);

            row
        },
        None::<fn() -> adw::ActionRow>,
    );

    group
}

/// The supervised tasks worth showing, in `health::signal`'s own order (the
/// order supervision started).
///
/// `dedupe_cloned` because the health signal is chatty relative to this view:
/// it emits on *every* supervisor transition, including the start-up burst of
/// one event per service task, and almost none of those change the flapping
/// list. Subscribing twice (visibility + rows) is fine — `signal_cloned` fans
/// out — and keeps each binding reading the filter it actually cares about.
fn flapping_tasks() -> impl Signal<Item = Vec<TaskHealth>> {
    health::signal()
        .map(|tasks| {
            tasks
                .into_iter()
                .filter(|task| is_flapping(task.consecutive_panics))
                .collect::<Vec<_>>()
        })
        .dedupe_cloned()
}

/// Whether a supervised task's panic streak makes it worth surfacing (#722).
///
/// The field is `TaskHealth::consecutive_panics` — panics since the last run
/// that stayed up long enough for the supervisor to call it healthy (30 s by
/// default), so it resets on the very verdict that resets the backoff. Zero
/// means "not flapping *now*" whatever the lifetime `panics` total says, which
/// is the whole reason #721 published both numbers: a task that crashed once an
/// hour ago and has been fine since is not a diagnostic.
///
/// Shared with `crate::widgets::services`, whose chip has to appear on exactly
/// the tasks this group renders: the two predicates drifting apart would leave
/// the group unreachable in `split` layout, where that chip is the only route
/// to this card.
///
/// It keys on the streak alone, and still can after #1174 gave a stopped task a
/// surviving `TaskState::Returned` row, because `hytte_reactive::health` clears
/// the streak on that transition — "panicking now" is false for something that
/// is not running. Reading `state` here too would restate an invariant the
/// publisher already holds, in two places that would then have to agree.
pub(crate) fn is_flapping(consecutive_panics: u32) -> bool {
    consecutive_panics > 0
}

/// The subtitle for one flapping task's row: what it is doing now, how hard it
/// is flapping, and how much of that is recent.
///
/// Takes the fields rather than a `&TaskHealth` so it stays testable —
/// `TaskId`'s inner `u64` is private and it has no constructor, so a
/// `TaskHealth` cannot be built outside `hytte-reactive` at all (#721 kept that
/// API deliberately minimal, and #722 is not the reason to widen it).
///
/// The lifetime total is spelled out only when it differs from the streak;
/// otherwise "3 panics in a row · 3 total" says the same thing twice.
fn flapping_subtitle(
    state: TaskState,
    runs: u32,
    panics: u32,
    consecutive_panics: u32,
    backoff: Duration,
) -> String {
    let mut parts = Vec::with_capacity(4);
    parts.push(match state {
        // `backoff` is the supervisor's live capped-exponential delay (1 s →
        // 30 s) and reads ZERO while a run is actually in flight, so a
        // sub-second value has no countdown worth printing.
        TaskState::Restarting if backoff.as_secs() > 0 => {
            format!("Restarting in {}s", backoff.as_secs())
        }
        TaskState::Restarting => "Restarting".to_owned(),
        TaskState::Running => "Running".to_owned(),
        // Terminal (#1174): the task returned and nothing is supervising it
        // any more. Not reachable through `flapping_tasks` — the supervisor
        // clears the panic streak as it marks a row `Returned`, so the filter
        // drops it — but the arm is not dead code either: it is this
        // function's answer if a caller ever renders a `Returned` row (a
        // stopped-tasks history view would), and writing it out costs one line
        // where the fallback below would silently mislabel one.
        TaskState::Returned => "Returned".to_owned(),
        // `TaskState` is `#[non_exhaustive]`, so a variant added upstream
        // reaches this arm instead of breaking the build. Say nothing rather
        // than guess: the rest of the subtitle — the streak, the total, the run
        // count — is still true and is what the row is read for.
        _ => "Supervised".to_owned(),
    });
    let panic_word = if consecutive_panics == 1 {
        "panic"
    } else {
        "panics"
    };
    parts.push(format!("{consecutive_panics} {panic_word} in a row"));
    if panics > consecutive_panics {
        parts.push(format!("{panics} total"));
    }
    let run_word = if runs == 1 { "run" } else { "runs" };
    parts.push(format!("{runs} {run_word}"));
    parts.join(" \u{00b7} ")
}

#[cfg(test)]
mod tests {
    use super::{
        CORE_PANEL_MAX_H, CORE_PANEL_MAX_W, CoreLeds, Duration, PENDING_SCROLL, StatsLayout,
        StatsSection, TaskState, core_led_matrix_for, core_panel_arm, core_panel_scale,
        core_panel_tooltip, flapping_subtitle, is_flapping, parse_stats_layout,
        prune_pending_scroll,
    };
    use crate::plugins::preem_gl;

    /// **The panel's arm folds in the per-pipeline refusal, not just the
    /// switch** (#1156 review, MEDIUM-3).
    ///
    /// `the_panel_follows_the_renderer_arm` in `pin_tests` drives
    /// `preem_gl::with_no_gl`, which overrides the *session-wide* answer — it
    /// pins the per-tick re-resolve, which is real, but it would stay green if
    /// [`core_panel_arm`] called `preem_gl::arm()` instead of `arm_for`. The
    /// per-pipeline latch is not exercised there, and the fallback is the whole
    /// reason the arm is re-resolved once a second: this widget is not in the
    /// plugin tree, so `preem_gl::install`'s context-failure sweep never
    /// reaches it and a panel that resolved its arm once would simply stay
    /// blank for the session.
    ///
    /// A **plain `#[test]`** rather than a `#[gtk::test]`, deliberately, and
    /// that is why this pins the arm rather than the widget: the refusal latch
    /// is a sticky thread-local, and `gtk4-macros` runs every `#[gtk::test]` in
    /// a binary on one shared GTK main thread — refusing a pipeline there would
    /// poison `the_panel_follows_the_renderer_arm`'s own GL assertion in an
    /// order libtest does not fix. Split this way each half is hermetic: the
    /// arm here, the widget swap there. `arm_for`'s narrowness (a refused
    /// pipeline costs only its own kind the GPU) is pinned by
    /// `preem_gl::tests::a_refused_pipeline_takes_only_its_own_kinds_arm`.
    ///
    /// **Falsified** by making [`core_panel_arm`] call `preem_gl::arm()`, or by
    /// having it answer a constant.
    #[test]
    fn a_refused_pipeline_takes_the_panel_off_the_gl_arm() {
        assert_eq!(
            core_panel_arm(),
            preem_gl::Arm::Gl,
            "the premise: a fresh test thread has refused nothing",
        );

        preem_gl::refuse_for_test(preem_gl::LED_MATRIX, "no GL in this test");

        assert_eq!(
            core_panel_arm(),
            preem_gl::Arm::Placeholder,
            "a driver that will not build `preem.led_matrix` must take the panel to the \
             broken-widget placeholder even while the session-wide answer still says GL",
        );
    }

    /// The [`StatsSection`] declaration order is the panel's canonical
    /// resource order and must agree with the always-visible bar chip order
    /// (`main.rs`'s CPU/Memory/GPU/Disk/Services resource `group`, #571).
    /// Every `sections` vec in this file (and the multicolumn grid
    /// coordinates) is built by hand rather than derived from the enum, so
    /// this can't catch every drift on its own — but a fieldless enum's
    /// implicit discriminants follow declaration order, so pinning them here
    /// is a cheap, GTK-free tripwire against an accidental reshuffle of the
    /// enum itself falling back out of sync with the bar.
    #[test]
    fn stats_section_declaration_order_matches_bar() {
        assert_eq!(StatsSection::Cpu as u8, 0);
        assert_eq!(StatsSection::Memory as u8, 1);
        assert_eq!(StatsSection::Gpu as u8, 2);
        assert_eq!(StatsSection::Disks as u8, 3);
        assert_eq!(StatsSection::Services as u8, 4);
    }

    /// Unset resolves to the documented `multicolumn` default, silently — no
    /// warn (the `stats_layout` accessor only warns on a present-but-unrecognized
    /// value). Matches the repo's `TROLLSHELL_RECORD_AUDIO` / `_WEATHER_CITY`
    /// convention that an unset override reads as its default (#508, #566).
    #[test]
    fn parse_unset_is_multicolumn() {
        assert_eq!(parse_stats_layout(None), Ok(StatsLayout::Multicolumn));
    }

    /// Each recognized token maps to its layout.
    #[test]
    fn parse_known_tokens() {
        assert_eq!(
            parse_stats_layout(Some("combined")),
            Ok(StatsLayout::Combined)
        );
        assert_eq!(
            parse_stats_layout(Some("multicolumn")),
            Ok(StatsLayout::Multicolumn)
        );
        assert_eq!(parse_stats_layout(Some("split")), Ok(StatsLayout::Split));
    }

    /// A present-but-unrecognized value is returned as `Err` so `stats_layout`
    /// can warn once and fall back to multicolumn — case-sensitive, no fuzzy
    /// match.
    #[test]
    fn parse_unknown_is_err() {
        assert_eq!(parse_stats_layout(Some("Combined")), Err("Combined"));
        assert_eq!(parse_stats_layout(Some("grid")), Err("grid"));
        assert_eq!(parse_stats_layout(Some("")), Err(""));
    }

    /// #1177: a [`PENDING_SCROLL`] entry for a connector that's no longer
    /// live is dropped, not accumulated forever. `set_scroll_target` is the
    /// map's only writer and — unlike this file's other per-monitor state —
    /// it had no `close_all`/`install` pair to re-key it on a `monitors_changed`
    /// hot-plug, so a monitor that stashed a scroll target and then vanished
    /// kept its entry for the rest of the process's life.
    ///
    /// Hermetic: bypasses [`set_scroll_target`] (which needs a real `Monitor`)
    /// and pokes [`PENDING_SCROLL`] directly, since [`prune_pending_scroll`]
    /// only ever reads the map's `String` keys.
    ///
    /// **Falsified** by reverting [`prune_pending_scroll`] to a no-op: the
    /// `"DP-2"` entry (stashed as if a now-vanished monitor once clicked a
    /// resource chip) survives, and the second assertion below turns red.
    #[test]
    fn prune_pending_scroll_drops_vanished_connectors() {
        PENDING_SCROLL.with(|m| {
            let mut m = m.borrow_mut();
            m.clear();
            m.insert("DP-1".to_owned(), StatsSection::Cpu);
            m.insert("DP-2".to_owned(), StatsSection::Memory);
        });

        prune_pending_scroll(&["DP-1".to_owned()]);

        PENDING_SCROLL.with(|m| {
            let m = m.borrow();
            assert!(
                m.contains_key("DP-1"),
                "a still-live connector's entry must survive the prune"
            );
            assert!(
                !m.contains_key("DP-2"),
                "a vanished connector's entry must be pruned"
            );
        });
    }

    // ── The per-core LED panel (#857) ────────────────────────────────────────

    /// **The #702 non-regression, stated as a number.** The panel the drawer
    /// actually asks for at 64 cores is 93 × 1 = **93 px** wide, against the
    /// 764 px hard minimum the pre-#702 bar strip had — and unlike that strip
    /// this is a *natural* size, not a floor: `PixelSurface::measure` hard-codes
    /// its minimum to 0.
    ///
    /// Falsified by growing the kit's cell metrics (`CELL`/`GAP`/`PAD`) or by
    /// letting `core_panel_scale` blow the panel past the budget box.
    #[test]
    fn the_panel_is_a_rectangle_at_64_cores() {
        let m = core_led_matrix_for(CoreLeds::default(), 64);
        assert_eq!((m.cols(), m.rows()), (16, 4), "64 cores is a 16x4 panel");
        assert_eq!((m.width(), m.height()), (181, 49));
        assert_eq!(core_panel_scale(m.width(), m.height()), 1);
        assert!(
            m.width() > m.height(),
            "the default shape must be a rectangle, not #861's square"
        );
        assert!(
            m.width() < 764 / 4,
            "the panel must stay a small fraction of #702's 764 px strip"
        );
    }

    /// The rectangle default holds across **every** core count the shell can
    /// meet, not just the 64-thread box that motivated it — this is the table
    /// in the #857 PR body, checked rather than claimed.
    ///
    /// The invariant that matters is `cols > rows`: a pinned `rows = 4` would
    /// satisfy it at 64 and fail it at 4 (a 1×4 column), which is exactly why
    /// the shape is computed rather than configured. One lamp is the only count
    /// with no rectangle available.
    ///
    /// Falsified by pointing [`core_led_matrix_for`]'s `None` arm back at
    /// `LedMatrix::rect` — 4, 16 and 64 cores all go square.
    #[test]
    fn every_core_count_gets_a_rectangle() {
        // (cores, cols, rows) — the shipping table.
        let table = [
            (1usize, 1usize, 1usize),
            (2, 2, 1),
            (4, 4, 1),
            (8, 4, 2),
            (12, 6, 2),
            (16, 8, 2),
            (32, 11, 3),
            (64, 16, 4),
            (128, 22, 6),
        ];
        for (cores, cols, rows) in table {
            let m = core_led_matrix_for(CoreLeds::default(), cores);
            assert_eq!(
                (m.cols(), m.rows()),
                (cols, rows),
                "{cores} cores drifted off the shipping shape"
            );
            assert!(
                m.cols() * m.rows() >= cores,
                "{cores} cores lost a lamp in a {cols}x{rows} panel"
            );
            if cores >= 2 {
                assert!(
                    m.cols() > m.rows(),
                    "{cores} cores: {cols}x{rows} is not wider than it is tall"
                );
                assert!(
                    m.width() > m.height(),
                    "{cores} cores: the {cols}x{rows} buffer is not a rectangle"
                );
            }
        }
    }

    /// A pinned `rows` in `core-leds.toml` still overrides the automatic
    /// shape — including into a shape that is *worse* than the default, which
    /// is the user's call to make. Bounded, though: `config::core_leds::MAX_ROWS` caps
    /// what a pin may ask for, so "worse" cannot become "a frame too big to
    /// allocate" (#1040 F2).
    ///
    /// Falsified by dropping [`core_led_matrix_for`]'s `Some(rows)` arm: the
    /// override silently becomes a no-op and 4 cores stay 4x1.
    #[test]
    fn a_pinned_row_count_beats_the_automatic_shape() {
        let pinned = CoreLeds {
            rows: Some(4),
            ..CoreLeds::default()
        };
        assert_eq!(
            {
                let m = core_led_matrix_for(pinned, 4);
                (m.cols(), m.rows())
            },
            (1, 4),
            "the pinned row count must win, even at 1x4"
        );
        assert_eq!(
            {
                let m = core_led_matrix_for(pinned, 64);
                (m.cols(), m.rows())
            },
            (16, 4)
        );
    }

    /// Whatever the core count and whatever the shape, the *requested* panel
    /// fits the budget box — so no machine can make the CPU card demand a
    /// width or height the drawer has to grow to.
    ///
    /// Falsified by taking the max instead of the min of the two scale bounds,
    /// or by dropping either bound.
    #[test]
    fn every_core_count_fits_the_budget_box() {
        for cores in 1..=512usize {
            for shape in [None, Some(1usize), Some(2), Some(3)] {
                let m = core_led_matrix_for(
                    CoreLeds {
                        rows: shape,
                        ..CoreLeds::default()
                    },
                    cores,
                );
                let scale = usize::try_from(core_panel_scale(m.width(), m.height()))
                    .expect("u32 fits usize");
                assert!(scale >= 1, "{cores}/{shape:?} scaled to nothing");
                // A 1x panel that is *already* wider than the budget is fine —
                // its minimum is still 0 and it letterboxes down. What must
                // never happen is the scale making it worse.
                if scale > 1 {
                    assert!(
                        m.width() * scale <= CORE_PANEL_MAX_W
                            && m.height() * scale <= CORE_PANEL_MAX_H,
                        "{cores} cores / rows {shape:?}: {}x{} at {scale}x escapes the budget",
                        m.width(),
                        m.height()
                    );
                }
            }
        }
    }

    /// The scale never *shrinks* the buffer — a fractional or sub-1 factor
    /// would resample the fixed dot grid, which is the one thing #839/#843 buy
    /// us. A panel too big for the budget stays at 1x and letterboxes instead.
    ///
    /// Falsified by dropping the `.max(1)`.
    #[test]
    fn the_scale_never_shrinks_the_panel() {
        assert_eq!(
            core_panel_scale(1000, 1000),
            1,
            "an oversized panel stays 1x"
        );
        assert_eq!(core_panel_scale(0, 0), 1, "a degenerate buffer stays 1x");
        // The small-machine shapes get the blow-up that keeps them legible.
        assert!(core_panel_scale(16, 16) > 1, "a 1-core panel is blown up");
        assert!(core_panel_scale(30, 30) > 1, "a 4-core panel is blown up");
    }

    /// The hover readout names the core count, the average and the busiest
    /// core — the thing the per-bar `"42%"` tooltip could never say.
    ///
    /// Falsified by folding on `>=` instead of `>` (the busiest index becomes
    /// the last tied core, not the first) or by summing instead of averaging.
    #[test]
    fn the_tooltip_names_the_busiest_core() {
        assert_eq!(core_panel_tooltip(&[]), "No per-core data");
        assert_eq!(
            core_panel_tooltip(&[0.0, 0.5, 1.0, 0.5]),
            "4 cores \u{00b7} avg 50% \u{00b7} max 100% (core 2)"
        );
        assert_eq!(
            core_panel_tooltip(&[0.02]),
            "1 cores \u{00b7} avg 2% \u{00b7} max 2% (core 0)"
        );
        // A garbage sample can't win the "busiest" title or produce a negative
        // reading — the panel is fed straight off /proc and has been wrong
        // before.
        let odd = core_panel_tooltip(&[f64::NAN, 0.3]);
        assert!(odd.contains("(core 1)"), "NaN took the busiest slot: {odd}");
        assert!(
            core_panel_tooltip(&[-1.0]).contains("max 0%"),
            "a negative load reported below zero"
        );
    }

    /// The flapping filter keys on the *streak*, and its boundary is 1, not
    /// some "enough restarts to be worth mentioning" threshold: the supervisor
    /// has already applied that judgement by resetting the streak on any run
    /// that stayed up 30 s. A non-zero streak means the task is panicking now.
    #[test]
    fn only_a_live_panic_streak_counts_as_flapping() {
        assert!(
            !is_flapping(0),
            "a task with no panics since its last healthy run is not flapping, whatever its \
             lifetime total"
        );
        assert!(
            is_flapping(1),
            "one panic since the last healthy run counts"
        );
        assert!(is_flapping(9));
    }

    /// While restarting, the countdown leads — it is the "when does this come
    /// back" the row is opened to answer — and doubles as a severity reading
    /// (the supervisor's delay caps at 30 s).
    #[test]
    fn flapping_subtitle_leads_with_the_backoff_while_restarting() {
        assert_eq!(
            flapping_subtitle(TaskState::Restarting, 7, 5, 3, Duration::from_secs(4)),
            "Restarting in 4s \u{00b7} 3 panics in a row \u{00b7} 5 total \u{00b7} 7 runs"
        );
    }

    /// A run is in flight, so there is no delay to count down — but the streak
    /// is still live (the run has not yet lasted long enough to reset it), which
    /// is precisely why the row is still on screen.
    #[test]
    fn flapping_subtitle_says_running_when_a_run_is_in_flight() {
        assert_eq!(
            flapping_subtitle(TaskState::Running, 12, 11, 3, Duration::ZERO),
            "Running \u{00b7} 3 panics in a row \u{00b7} 11 total \u{00b7} 12 runs"
        );
    }

    /// A sub-second backoff has no whole second to print; say the state and
    /// drop the countdown rather than claiming "Restarting in 0s".
    #[test]
    fn flapping_subtitle_drops_a_sub_second_countdown() {
        assert_eq!(
            flapping_subtitle(TaskState::Restarting, 2, 1, 1, Duration::from_millis(400)),
            "Restarting \u{00b7} 1 panic in a row \u{00b7} 2 runs"
        );
    }

    /// The lifetime total is redundant while every panic is part of the current
    /// streak — the common case for a task that has only ever flapped.
    #[test]
    fn flapping_subtitle_omits_a_total_that_equals_the_streak() {
        assert_eq!(
            flapping_subtitle(TaskState::Running, 4, 3, 3, Duration::ZERO),
            "Running \u{00b7} 3 panics in a row \u{00b7} 4 runs"
        );
    }

    /// `Returned` (#1174) gets its own row text rather than falling out of the
    /// match. No row on *this* card reaches it — the supervisor clears the
    /// panic streak as it marks a row `Returned`, so `flapping_tasks` drops it,
    /// which is the point of
    /// `hytte_reactive::health::tests::a_returned_task_keeps_its_panic_history_but_not_its_streak`
    /// — but the wording is what a stopped-tasks view would print, and pinning
    /// it here is what keeps a future `_ =>` fallback from quietly relabelling
    /// it.
    #[test]
    fn flapping_subtitle_says_returned_for_a_terminated_task() {
        assert_eq!(
            flapping_subtitle(TaskState::Returned, 4, 3, 3, Duration::ZERO),
            "Returned \u{00b7} 3 panics in a row \u{00b7} 4 runs"
        );
    }

    /// Whatever the core count, the rectangular panel has a lamp for every
    /// core and no wholly empty row — the shape contract the CPU card
    /// depends on, checked from the shell side of the boundary too so a kit
    /// change that lost lamps would fail here as well as in `hytte-preem`.
    #[test]
    fn the_panel_has_a_lamp_for_every_core() {
        for cores in 1..=512usize {
            let m = core_led_matrix_for(CoreLeds::default(), cores);
            assert!(
                m.cols() * m.rows() >= cores,
                "{cores} cores lost lamps in a {}x{} panel",
                m.cols(),
                m.rows()
            );
            assert!(
                (m.rows() - 1) * m.cols() < cores,
                "{cores} cores left a spare row in a {}x{} panel",
                m.cols(),
                m.rows()
            );
        }
    }
}

/// The `RefCell`-across-a-GTK-call abort class (#674) for this file.
///
/// ## Why there *is* a production change alongside this test
///
/// Unlike `widgets/workspaces.rs`'s `update_workspaces` or `widgets/tasks.rs`'s
/// `rebuild_list`, this file's rebuild pass used to live **inline inside
/// [`build_top_apps_expander`]'s `bind` apply closure**, with both of its cells
/// created as closure captures. Nothing could call it and nothing could reach
/// the cells. So the body was hoisted into [`rebuild_top_apps`] and the closure
/// became a single forwarding call — a mechanical extract, provable as such:
/// diffing the moved body against `origin/main`'s closure body after
/// normalising one indentation level, the three capture→parameter renames and
/// `for s in &list` → `for s in list` yields **nothing**. The exact command is
/// in the PR that landed this.
///
/// Driving the loop through the bound signal instead would not have worked:
/// `bind` polls its signal from a `glib::MainContext` task, so a
/// `Mutable::set` issued from inside an apply wakes that task for the *next*
/// main-context iteration. The re-entry would be deferred, no borrow would
/// still be live, and the test would pass against the unfixed code too (#828's
/// finding).
///
/// ## Why the probe is `destroy`
///
/// PR #817 (`overlays/notifications.rs`) found that a removed widget's
/// `destroy` can be silently deferred when something outside the cell under
/// test still holds it — its toast cards kept a focusable dismiss button alive
/// past `vbox.remove()`, so `destroy` never fired *inside* the call and the
/// probe had to become `unmap`. Probe choice is per-site and empirical.
///
/// That trap does not apply here, and it was checked rather than assumed: the
/// `adw::ExpanderRow` this test builds is never added to any window, so there
/// is no `GtkRoot` and no focus-widget chain to retain a removed row past
/// `expander.remove()` — `destroy` fires off pure refcounting, as it does for
/// `panels/connections.rs`'s other-users bucket, which uses the same
/// `add_row`/`remove` pair on an `adw::ExpanderRow`. The test asserts this
/// rather than trusting it: `fired_inside == Some(true)` is the anti-vacuity
/// guard, and it is the only reason a probe that never re-enters would be
/// caught instead of shipping a decorative green.
///
/// ## The second cell, `meta_cache`: two of its three sites are NOT covered
///
/// `meta_cache` is a different hazard shape from `rows_track` — short borrows
/// *inside* the loop rather than a take/write-back — and #663 fixed it at two
/// sites (the third is #832's, covered; see the section below). Both of
/// #663's were worked through for a test here and dropped, for reasons
/// specific to each rather than a blanket "looks safe":
///
/// - **`row.set_title(&title)`.** Pre-#663 this was
///   `row.set_title(&sample_display_name(s, &mut meta_cache.borrow_mut()))`,
///   holding the `RefMut` across a real GTK setter. `set_title` on an
///   `AdwPreferencesRow` *does* emit `notify::title` synchronously, so that
///   would be a usable probe **if** the row were a widget a test could attach
///   a handler to beforehand. It isn't: the row is `build`-ed a few lines
///   earlier in the *same* call, never reused across calls (every pass tears
///   the previous rows down and builds fresh ones), and it is not parented to
///   `expander` until after `set_title` has already returned. There is no
///   point at which an external caller can hold that exact widget and arm a
///   probe on it. This is the identical structural wall `widgets/calendar.rs`
///   hit with `on_day_clicked`'s `flash_row_highlight` (see its own note);
///   reaching it would need `rebuild_top_apps` restructured so row
///   construction and row population are separately callable — a production
///   change this work deliberately does not make.
///
/// - **The icon fallback.** Pre-#663 this was
///   `resolve_app_meta(app_id, &mut meta_cache.borrow_mut()).and_then(…).unwrap_or_else(…)`,
///   holding the `RefMut` across `gio::ThemedIcon::new(…)`. That is a plain
///   `GObject` constructor: it emits no signal, invokes no callback, and
///   cannot re-enter anything. Reverting it is unobservable by construction,
///   so a test would be theatre — the same verdict #758 reached for the four
///   revealer `close_all`s.
///
/// Confirmed by measurement, not just by reading: with the `set_title` site
/// reverted to its pre-#663 inlined form, the test below still passes. That is
/// the point — the borrow *is* live across `set_title` (the samples this test
/// feeds have `app_id: None`, but `borrow_mut()` is taken either way), and
/// nothing re-enters it. Uncovered, not accidentally covered.
///
/// ## The third `meta_cache` site — #663 missed it, #832 fixed it, and it *is*
/// covered
///
/// The collapsed-summary expression in [`rebuild_top_apps`] used to be
///
/// ```text
/// format!("{} · {}", sample_display_name(s, &mut meta_cache.borrow_mut()), value(s))
/// ```
///
/// An argument-position `RefMut` is a temporary of the whole enclosing
/// expression, so it was **still alive when `value(s)` was called** — #643's
/// spelling 4, at a site #663 did not rewrite. #830 recorded it here rather
/// than fixing it, because that PR's whole argument rested on the extracted
/// body being byte-identical to the closure it came from; #832 fixed it, and
/// it is now `let`-bound like its two siblings.
///
/// Unlike those two siblings this one **is** falsifiable, and that is the
/// difference worth naming: the call-out is `value`, a *caller-supplied*
/// `fn(&ProcSample) -> String` parameter, so a test can pass its own. It
/// cannot capture (bare `fn` pointer, which is exactly why the production
/// instantiations are safe), so
/// [`top_apps_summary_releases_meta_cache_before_calling_value`] hands the
/// cell over through a thread-local and has the probe report
/// `try_borrow_mut().is_ok()`. Against the argument-position form the first
/// observation is `false`; against the `let`-bound form every observation is
/// `true`. The probe reports rather than panics on purpose — a real
/// `borrow_mut()` there would abort the test binary instead of failing one
/// test, which is the production failure mode but a poor assertion.
///
/// Needs a real display server (`adw::ExpanderRow`/`adw::ActionRow` have to be
/// constructible and actually run GTK's dispose machinery), hence the
/// `system-tests` gate, like the rest of this bug class.
#[cfg(all(test, feature = "system-tests"))]
mod reentrancy_tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::services::app_usage::ProcSample;

    use super::{AppMeta, rebuild_top_apps};

    type Rows = Rc<RefCell<Vec<gtk::ListBoxRow>>>;
    type MetaCache = Rc<RefCell<HashMap<String, Option<AppMeta>>>>;

    thread_local! {
        /// The cell [`probing_value`] inspects, and what it saw on each call.
        /// A thread-local rather than a capture because `value` is a bare
        /// `fn` pointer — see [`probing_value`].
        static PROBE_CACHE: RefCell<Option<MetaCache>> = const { RefCell::new(None) };
        static PROBE_SAW: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
    }

    /// A `value` formatter that reaches back into `meta_cache` — the thing
    /// #832 says the argument-position `RefMut` would have aborted on.
    ///
    /// `value` is `fn(&ProcSample) -> String`, so it cannot capture the cell;
    /// production is safe for exactly that reason. The cell is handed over
    /// through [`PROBE_CACHE`] instead. It *reports*
    /// `try_borrow_mut().is_ok()` rather than taking a real `borrow_mut()`:
    /// the latter is the production failure mode (a `BorrowMutError` panic
    /// unwinding through a glib callback aborts the process) but would take
    /// the whole test binary down instead of failing this one test.
    fn probing_value(s: &ProcSample) -> String {
        PROBE_CACHE.with_borrow(|slot| {
            if let Some(cache) = slot.as_ref() {
                let free = cache.try_borrow_mut().is_ok();
                PROBE_SAW.with_borrow_mut(|seen| seen.push(free));
            }
        });
        format!("{:.0}%", s.cpu_frac * 100.0)
    }

    /// The formatter `build_stats_cpu_card` passes for the "Top apps · CPU"
    /// expander, copied verbatim so the test drives a real production `value`
    /// rather than a stub. Must be a plain `fn` — the parameter is a bare
    /// function pointer, which is exactly why it can't smuggle test state in.
    fn cpu_value(s: &ProcSample) -> String {
        format!("{:.0}%", s.cpu_frac * 100.0)
    }

    /// `count` "System"-bucket samples (`app_id: None`).
    ///
    /// No app-id on purpose: an `app_id: Some(_)` sample sends
    /// `resolve_app_meta` to scan the host's desktop entries, making the test's
    /// result depend on which desktop files the host happens to have
    /// installed. `sample_display_name`/`resolve_app_meta` still take
    /// `meta_cache.borrow_mut()` on the `None` path — the borrow is taken
    /// before the callee looks at `app_id` — so the cell's borrow discipline
    /// is still exercised, it just stays empty.
    ///
    /// The second sample carries `procs: 2`, which is the branch that also
    /// sets a row subtitle.
    fn samples(count: u32) -> Vec<ProcSample> {
        (1..=count)
            .map(|n| ProcSample {
                name: format!("proc{n:03}"),
                app_id: None,
                cpu_frac: f64::from(n) / 100.0,
                mem_bytes: u64::from(n) * 1024,
                procs: n,
            })
            .collect()
    }

    /// The expander, the summary label and the two cells
    /// `build_top_apps_expander` builds, exactly as it builds them, plus the
    /// one-shot collapse guard. No registry, no `App`, no `/proc` poller:
    /// every piece of state `rebuild_top_apps` touches now arrives through
    /// its own parameters.
    fn fresh() -> (
        adw::ExpanderRow,
        gtk::Label,
        Rows,
        MetaCache,
        Rc<Cell<bool>>,
    ) {
        adw::init().expect("libadwaita init");
        (
            adw::ExpanderRow::builder().title("Top apps").build(),
            super::fixed_width_label(super::TOP_APPS_TITLE_CHARS),
            Rc::new(RefCell::new(Vec::new())),
            Rc::new(RefCell::new(HashMap::new())),
            Rc::new(Cell::new(false)),
        )
    }

    /// `rows_track`: `expander.remove(&row)` drops the expander's reference
    /// and the loop-owned `row` binding drops its own at the end of that
    /// iteration — the last strong ref, so `GtkWidget::destroy` fires
    /// **synchronously** from dispose.
    ///
    /// The handler re-enters `rebuild_top_apps` on the same cells. Against the
    /// pre-#663 `for row in rows_track.borrow_mut().drain(..)` the inner call
    /// hits a live `RefMut` and aborts the whole test binary with
    /// `BorrowMutError` rather than failing one test — #663's SIGABRT, the
    /// failure mode #674 exists for. With `take()` the cell is free for the
    /// whole call, so the inner call finds an empty `Vec`.
    ///
    /// `rebuild_top_apps` never diffs by identity — every call unconditionally
    /// tears down whatever the last call left in `rows_track` and rebuilds
    /// fresh from `list` — so passing the *same* samples twice still exercises
    /// the full take/remove/rebuild path.
    #[gtk::test]
    fn rebuild_top_apps_tolerates_a_reentrant_rebuild_from_a_removed_row_destroy() {
        let (expander, summary, rows, meta, collapsed) = fresh();
        let seed = samples(2);
        rebuild_top_apps(
            &expander, &summary, &rows, &meta, &collapsed, cpu_value, &seed,
        );
        assert_eq!(
            rows.borrow().len(),
            2,
            "both samples must be rendered after the seeding call"
        );

        // True only while the outer `rebuild_top_apps` is on the stack, so the
        // handler can record whether it ran inside the call or was deferred.
        let in_outer = Rc::new(Cell::new(false));
        let fired_inside = Rc::new(Cell::new(None::<bool>));

        let row2 = rows.borrow()[1].clone();
        {
            let expander = expander.clone();
            let summary = summary.clone();
            let rows = Rc::clone(&rows);
            let meta = Rc::clone(&meta);
            let collapsed = Rc::clone(&collapsed);
            let seed = seed.clone();
            let in_outer = Rc::clone(&in_outer);
            let fired_inside = Rc::clone(&fired_inside);
            let armed = Cell::new(true);
            row2.connect_destroy(move |_| {
                if !armed.replace(false) {
                    return;
                }
                fired_inside.set(Some(in_outer.get()));
                rebuild_top_apps(
                    &expander, &summary, &rows, &meta, &collapsed, cpu_value, &seed,
                );
            });
        }
        // Drop our clone before the removing pass: while it lives the row has
        // a second strong ref, `remove()` won't dispose it, and `destroy`
        // never fires — the test would pass vacuously.
        drop(row2);

        in_outer.set(true);
        rebuild_top_apps(
            &expander, &summary, &rows, &meta, &collapsed, cpu_value, &seed,
        );
        in_outer.set(false);

        assert_eq!(
            fired_inside.get(),
            Some(true),
            "the removed row's `destroy` must fire synchronously inside `rebuild_top_apps`; \
             `adw::ExpanderRow` holds its rows in an internal list box, so if that keeps one \
             alive past the removal loop — or if GTK ever defers the emission — this test proves \
             nothing about the borrow discipline"
        );
        assert_eq!(
            rows.borrow().len(),
            2,
            "the outer call's write-back must still land: re-entry may not leave the cell holding \
             the inner call's rows or an empty Vec"
        );
    }

    /// #832: the collapsed-summary line must resolve the display name into a
    /// local *before* calling `value`, so `meta_cache` is no longer borrowed
    /// when the caller-supplied formatter runs.
    ///
    /// One sample means [`probing_value`] is called exactly twice — once for
    /// the collapsed summary, once for the row's suffix label — and both must
    /// find the cell free. Against the pre-#832 argument-position form the
    /// *first* observation is `false`, because an argument-position `RefMut`
    /// is a temporary of the whole enclosing `format!`. `saw.len() >= 2` is
    /// the anti-vacuity guard: a probe that never ran would otherwise satisfy
    /// `all()` trivially.
    #[gtk::test]
    fn top_apps_summary_releases_meta_cache_before_calling_value() {
        let (expander, summary, rows, meta, collapsed) = fresh();
        PROBE_SAW.with_borrow_mut(Vec::clear);
        PROBE_CACHE.with_borrow_mut(|slot| *slot = Some(Rc::clone(&meta)));

        rebuild_top_apps(
            &expander,
            &summary,
            &rows,
            &meta,
            &collapsed,
            probing_value,
            &samples(1),
        );

        // Unhook before asserting: a later test in this module driving
        // `cpu_value` must not keep appending to `PROBE_SAW`.
        PROBE_CACHE.with_borrow_mut(|slot| *slot = None);
        let saw = PROBE_SAW.with_borrow(Clone::clone);

        assert!(
            saw.len() >= 2,
            "the probing `value` must have run for both the collapsed summary and the row label; \
             got {} observation(s), so this test proves nothing",
            saw.len()
        );
        assert!(
            saw.iter().all(|&free| free),
            "`meta_cache` must be free whenever `value` runs, but the observations were {saw:?}; \
             a `false` means the summary's `RefMut` was still live across `value(s)` (#832) — in \
             production that is a `BorrowMutError` through a glib callback, i.e. a process abort"
        );
    }
}

/// #1302 fix round 2: the real invariant a fix must pin is at the row/page
/// level, not "growth stops at a cap" — `natural_width(name = 300 chars) ==
/// natural_width(name = 5 chars)`, exactly, for the widget the name actually
/// lands in. Round 1's `title_lines`/`subtitle_lines` didn't do that (measured
/// proof in `components::format::truncate_for_row`'s doc), and neither does
/// `truncate_for_row` alone (bounded, not constant — a 60-char capped title
/// still measures wider than a 5-char one). What actually pins the natural
/// width to a **constant**, independent of content, is
/// `components::layout::fixed_width_label`: `set_width_chars(n)` *and*
/// `set_max_width_chars(n)` at the same `n`, which — because GTK enforces
/// `natural >= minimum` — forces natural width to exactly `n` characters
/// regardless of whether the actual text is 2 characters or 300. Each test
/// below measures a name-carrying widget at 300 characters and at 5, and
/// asserts the two are **equal** — the literal #1302 ask — plus that the
/// tooltip still carries the full, untruncated text.
///
/// Needs a real display server (the rows have to be constructible and
/// actually laid out for `measure` to mean anything), hence the
/// `system-tests` gate, like the rest of this file's GTK tests.
#[cfg(all(test, feature = "system-tests"))]
mod width_tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk;
    use hytte::services::app_usage::ProcSample;
    use hytte::services::sensors::DiskMount;
    use hytte::services::systemd::FailedUnit;

    use super::{
        AppMeta, apply_gpu_name_subtitle, build_disk_mount_row, build_failed_unit_row,
        build_gpu_row_shell, build_top_apps_expander, rebuild_top_apps, single_card_page,
    };

    type Rows = Rc<RefCell<Vec<gtk::ListBoxRow>>>;
    type MetaCache = Rc<RefCell<HashMap<String, Option<AppMeta>>>>;

    /// Standing in for "arbitrarily long".
    const LONG: usize = 300;
    /// The short comparison point #1302 itself names.
    const SHORT: &str = "abcde";

    /// Natural (preferred) width of `w`, per this file's other `.measure(...)`
    /// call sites (e.g. `led_panel_layout_tests`).
    fn natural_width(w: &impl IsA<gtk::Widget>) -> i32 {
        w.measure(gtk::Orientation::Horizontal, -1).1
    }

    /// Run the GTK main loop until it has nothing left to dispatch — needed
    /// after a `Mutable::set` to let `bind`'s apply-loop actually run before
    /// measuring (`bind` polls from a `glib::MainContext` task).
    fn pump() {
        while gtk::glib::MainContext::default().iteration(false) {}
    }

    /// The drawer floor (`modal.rs::build_positioner`'s `scale(360)` minimum
    /// size request) — round 3 review, HIGH: a per-tick page must sit *at*
    /// this, not just at some name-independent constant above it. Asserted
    /// against `single_card_page`'s own output, the same wrapper every
    /// production per-card flyout uses.
    fn assert_at_or_under_the_floor(nat: i32, page: &str) {
        let floor = crate::scale::scale(360);
        assert!(
            nat <= floor,
            "{page} must sit at or under the drawer floor (scale(360) = {floor}px), got {nat}px"
        );
    }

    /// One sample with the given single-token, space-free `name` and no
    /// app-id — mirrors `reentrancy_tests::samples`' `app_id: None` so
    /// `resolve_app_meta` never touches the host's installed desktop files.
    fn proc_sample(name: &str) -> ProcSample {
        ProcSample {
            name: name.to_string(),
            app_id: None,
            cpu_frac: 0.5,
            mem_bytes: 1024,
            procs: 1,
        }
    }

    /// The formatter `build_stats_cpu_card` passes to its "Top apps · CPU"
    /// expander — copied verbatim from `reentrancy_tests::cpu_value` (private
    /// to that module) so this module drives a real production `value` too.
    fn cpu_value(s: &ProcSample) -> String {
        format!("{:.0}%", s.cpu_frac * 100.0)
    }

    /// **The #1302 fix round 2, pinned — at the page, through the real
    /// builder**: round 3 review, MED — the previous version of this test
    /// built its own `fixed_width_label`/`rebuild_top_apps` call instead of
    /// [`build_top_apps_expander`], so reverting production's summary label
    /// to `gtk::Label::new(None)` left it green. This one drives the actual
    /// production entry point (the same one `build_stats_cpu_card`/
    /// `build_stats_memory_card` call) through a `Mutable` signal + a main-
    /// context pump, wrapped in [`single_card_page`] — the same wrapper
    /// `panel_stats_cpu`/`_memory` use — so both the row *and* the collapsed
    /// summary suffix are whatever production actually built.
    ///
    /// Asserts the #1302 invariant (a 300-char name renders the page at the
    /// exact same width as a 5-char one) **and** the round-3 budget rule: the
    /// page must sit at or under the drawer floor, not just at some
    /// name-independent constant above it.
    ///
    /// Falsified two ways: (1) exactly the round-3-reviewer's production
    /// mutation — `let summary = gtk::Label::new(None);` in
    /// [`super::build_top_apps_expander`] instead of
    /// `fixed_width_label(TOP_APPS_TITLE_CHARS)` — which the previous harness
    /// let through as 37 passed; this one reds on the equality assertion
    /// (measured `left: 2484 / right: 252` for the page); (2) dropping
    /// `set_width_chars` from [`super::fixed_width_label`] (keeping
    /// `max_width_chars`): measured `left: 320 / right: 243` — bounded, but
    /// no longer equal.
    #[gtk::test]
    fn top_apps_page_ellipsises_a_long_name_and_sits_at_the_floor() {
        adw::init().expect("libadwaita init");
        let long = "x".repeat(LONG);

        let samples: Mutable<Vec<ProcSample>> = Mutable::new(vec![proc_sample(&long)]);
        let expander = build_top_apps_expander(
            "Top apps \u{00b7} RAM",
            samples.signal_cloned(),
            hytte::futures_signals::signal::always(Vec::new()),
            cpu_value,
            MetaCache::default(),
        );
        pump();
        let page = single_card_page(expander.upcast_ref());
        let nat_long = natural_width(&page);

        samples.set(vec![proc_sample(SHORT)]);
        pump();
        let nat_short = natural_width(&page);

        assert_eq!(
            nat_long, nat_short,
            "a 300-char process name must render the Top-apps page at the exact same width as \
             a 5-char one"
        );
        assert_at_or_under_the_floor(nat_long, "the Top-apps page");
    }

    /// The expander, the summary label and the two cells
    /// `build_top_apps_expander` builds, exactly as `reentrancy_tests::fresh`
    /// does. Used only for the tooltip check below — the width claim lives
    /// entirely in the production-driven test above, per the round 3 review's
    /// MED finding on the previous version of this harness.
    fn fresh_expander() -> (
        adw::ExpanderRow,
        gtk::Label,
        Rows,
        MetaCache,
        Rc<Cell<bool>>,
    ) {
        adw::init().expect("libadwaita init");
        (
            adw::ExpanderRow::builder().title("Top apps").build(),
            super::fixed_width_label(super::TOP_APPS_TITLE_CHARS),
            Rc::new(RefCell::new(Vec::new())),
            Rc::new(RefCell::new(HashMap::new())),
            Rc::new(Cell::new(false)),
        )
    }

    /// The tooltip half of the #1302 fix: unlike the natural-width pinning
    /// (production-driven above), `.set_tooltip_text(...)` is called
    /// identically regardless of how the label was constructed, so driving it
    /// through [`rebuild_top_apps`] directly proves the same thing a
    /// production-driven version would.
    #[gtk::test]
    fn top_apps_row_and_summary_tooltips_carry_the_full_name() {
        let (expander, summary, rows, meta, collapsed) = fresh_expander();
        let long = "x".repeat(LONG);

        rebuild_top_apps(
            &expander,
            &summary,
            &rows,
            &meta,
            &collapsed,
            cpu_value,
            &[proc_sample(&long)],
        );
        let row_long = rows.borrow()[0].clone();

        assert_eq!(
            row_long.tooltip_text().as_deref(),
            Some(long.as_str()),
            "the row's tooltip must carry the full, untruncated name"
        );
        let summary_tooltip = summary
            .tooltip_text()
            .expect("the collapsed summary's tooltip must be set");
        assert!(
            summary_tooltip.contains(&long),
            "the summary's tooltip must carry the full, untruncated text, got \
             {summary_tooltip:?}"
        );
    }

    /// **The #1302 fix round 2, pinned** for the Services card, at the page:
    /// a 300-character failed-unit name must render the page at the exact
    /// same width as a 5-character one, the tooltip must carry the full
    /// name, and the page must sit at or under the drawer floor.
    ///
    /// Wraps [`build_failed_unit_row`] in an `AdwPreferencesGroup` — the same
    /// container [`super::build_failed_units_group`] adds it to — via
    /// [`single_card_page`], so the assertion is about the page a chip
    /// actually opens, not the bare row.
    ///
    /// Falsified by dropping `set_width_chars` from
    /// [`super::fixed_width_label`]: measured `left: 311 / right: 112` at
    /// the page.
    #[gtk::test]
    fn failed_unit_page_ellipsises_a_long_name_and_sits_at_the_floor() {
        adw::init().expect("libadwaita init");
        let long = "x".repeat(LONG);
        let unit = |name: &str| FailedUnit {
            name: name.to_string(),
            description: String::new(),
            sub_state: "failed".to_string(),
        };

        let row_long = build_failed_unit_row(&unit(&long));
        let group_long = adw::PreferencesGroup::new();
        group_long.add(&row_long);
        let page_long = single_card_page(group_long.upcast_ref());
        let nat_long = natural_width(&page_long);

        let row_short = build_failed_unit_row(&unit(SHORT));
        let group_short = adw::PreferencesGroup::new();
        group_short.add(&row_short);
        let page_short = single_card_page(group_short.upcast_ref());
        let nat_short = natural_width(&page_short);

        assert_eq!(
            nat_long, nat_short,
            "a 300-char unit name must render the Services page at the exact same width as a \
             5-char one"
        );
        assert_eq!(row_long.tooltip_text().as_deref(), Some(long.as_str()));
        assert_at_or_under_the_floor(nat_long, "the Services page");
    }

    /// **The #1302 fix round 2, pinned** for the Disks card, at the page: a
    /// 300-character mount path must render the page at the exact same width
    /// as a 5-character one, the tooltip must carry the full path, and the
    /// page must sit at or under the drawer floor even with a *realistic*
    /// (not tiny) usage string in the value suffix — round 3 review, HIGH
    /// (LOW-3 in the original): the value, not the path, is the field that
    /// actually changes per tick, and was still an unbounded `gtk::Label`.
    ///
    /// Wraps [`build_disk_mount_row`] in an `AdwExpanderRow` titled "Disk" —
    /// the same container [`super::build_live_disk_expander`] adds it to —
    /// via [`single_card_page`].
    ///
    /// Falsified by dropping `set_width_chars` from
    /// [`super::fixed_width_label`]: measured `left: 318 / right: 295` at
    /// the page, with the realistic usage string in the value suffix.
    #[gtk::test]
    fn disk_mount_page_ellipsises_a_long_path_and_sits_at_the_floor() {
        adw::init().expect("libadwaita init");
        let long = "x".repeat(LONG);
        // A realistic usage string, not `50 B / 100 B` — the review's own
        // example, and the shape that actually varies tick to tick.
        let mount = |path: &str| DiskMount {
            path: path.to_string(),
            total_bytes: 100 * 1_073_741_824,
            used_bytes: 45 * 1_073_741_824,
            free_bytes: 55 * 1_073_741_824,
            usage: 0.45,
        };

        let row_long = build_disk_mount_row(&mount(&long));
        let expander_long = adw::ExpanderRow::builder().title("Disk").build();
        expander_long.add_row(&row_long);
        let page_long = single_card_page(expander_long.upcast_ref());
        let nat_long = natural_width(&page_long);

        let row_short = build_disk_mount_row(&mount(SHORT));
        let expander_short = adw::ExpanderRow::builder().title("Disk").build();
        expander_short.add_row(&row_short);
        let page_short = single_card_page(expander_short.upcast_ref());
        let nat_short = natural_width(&page_short);

        assert_eq!(
            nat_long, nat_short,
            "a 300-char mount path must render the Disks page at the exact same width as a \
             5-char one, even with a realistic used/total usage string"
        );
        assert_eq!(row_long.tooltip_text().as_deref(), Some(long.as_str()));
        assert_at_or_under_the_floor(nat_long, "the Disks page");
    }

    /// **The #1302 fix round 2, pinned** for the GPU card, at the page, and
    /// through the real builder ([`build_gpu_row_shell`], the registry-free
    /// half of [`super::build_live_gpu_row`] — round 3 review, MED, same
    /// shape as the Top-apps fix above): a 300-character device name must
    /// render the page at the exact same width as a 5-character one, the
    /// tooltip must carry the full name, and the page must sit at or under
    /// the drawer floor.
    ///
    /// Wraps the shell's row in an `AdwPreferencesGroup` — the same container
    /// [`super::build_stats_gpu_card`] adds it to — via [`single_card_page`].
    ///
    /// Falsified by dropping `set_width_chars` from
    /// [`super::fixed_width_label`]: measured `left: 174 / right: 68` at
    /// the page.
    #[gtk::test]
    fn gpu_page_ellipsises_a_long_device_name_and_sits_at_the_floor() {
        adw::init().expect("libadwaita init");
        let long = "x".repeat(LONG);

        let (row_long, subtitle_long, _suffix) = build_gpu_row_shell();
        apply_gpu_name_subtitle(&subtitle_long, long.clone());
        let group_long = adw::PreferencesGroup::new();
        group_long.add(&row_long);
        let page_long = single_card_page(group_long.upcast_ref());
        let nat_long = natural_width(&page_long);

        let (row_short, subtitle_short, _suffix) = build_gpu_row_shell();
        apply_gpu_name_subtitle(&subtitle_short, SHORT.to_string());
        let group_short = adw::PreferencesGroup::new();
        group_short.add(&row_short);
        let page_short = single_card_page(group_short.upcast_ref());
        let nat_short = natural_width(&page_short);

        assert_eq!(
            nat_long, nat_short,
            "a 300-char device name must render the GPU page at the exact same width as a \
             5-char one"
        );
        assert_eq!(subtitle_long.tooltip_text().as_deref(), Some(long.as_str()));
        assert_at_or_under_the_floor(nat_long, "the GPU page");
    }

    /// #1728 took the combined/multicolumn Stats page's height bound away and
    /// gave it to the drawer, and kept [`super::stats_width_pin`] so the page's
    /// width did not move with it: the page measures its content's **minimum**
    /// width as its natural one, as it did inside its old `ScrolledWindow` —
    /// and, vertically, exactly what the bare content measures, so the drawer's
    /// scroller (not this one) is what takes the overflow.
    ///
    /// The content is a wrapping label, so its natural width exceeds its
    /// minimum and its height depends on its width. Built through the
    /// production [`super::finish_stats_page`], the wrapper both Stats layouts
    /// use.
    ///
    /// **Falsified** by dropping the pin from `finish_stats_page` (the width
    /// assertion reds: the page reports the content's natural width), by giving
    /// it `vscrollbar_policy(Automatic)` back (the minimum-height assertion
    /// reds: the page's minimum collapses to a scrollbar's, so it would scroll
    /// inside the drawer instead of the drawer scrolling), and by
    /// `hscrollbar_policy(Automatic)` (the width assertion reds: the minimum
    /// width collapses to a scrollbar's too).
    #[gtk::test]
    fn the_stats_page_keeps_its_width_and_hands_its_height_to_the_drawer() {
        use crate::components::layout::DRAWER_MAX_WIDTH;

        adw::init().expect("libadwaita init");
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let label = gtk::Label::new(Some(&"a stats card's wrapping line ".repeat(10)));
        label.set_wrap(true);
        label.set_max_width_chars(40);
        content.append(&label);
        let page = super::finish_stats_page(&content, DRAWER_MAX_WIDTH, Vec::new());

        let (content_min_w, content_nat_w, _, _) =
            content.measure(gtk::Orientation::Horizontal, -1);
        assert!(
            content_min_w < content_nat_w,
            "test setup: the content's minimum width ({content_min_w}) must sit under its \
             natural one ({content_nat_w})"
        );
        let (page_min_w, page_nat_w, _, _) = page.measure(gtk::Orientation::Horizontal, -1);
        assert_eq!(
            (page_min_w, page_nat_w),
            (content_min_w, content_min_w),
            "the Stats page draws at its content's minimum width, as it did inside its own \
             scroller before #1728"
        );

        let width = content_min_w + (content_nat_w - content_min_w) / 2;
        let (content_min_h, content_nat_h, _, _) =
            content.measure(gtk::Orientation::Vertical, width);
        let (page_min_h, page_nat_h, _, _) = page.measure(gtk::Orientation::Vertical, width);
        assert_eq!(
            page_min_h, content_min_h,
            "the page's minimum height is its content's, so the drawer's scroller is the one \
             that takes the overflow"
        );
        assert_eq!(
            page_nat_h, content_nat_h,
            "the page's natural height is its content's at the width it is given"
        );
    }
}

/// #831 regression coverage for this file's two widget-pinning `bind` call
/// sites, in the shape `panels/connections.rs` established for #772: the apply
/// closure must take the `&W` `bind` hands it rather than a strong clone
/// captured from the enclosing scope, or the binding keeps the widget alive
/// for its own lifetime and defeats #224's `WeakRef` contract
/// (`hytte-reactive/src/bind.rs:16-22`).
///
/// Both sites are now reachable from a test. `build_top_apps_expander` always
/// was — it takes its signal as a parameter, so a `Mutable` stands in for the
/// service. The second one read `sensors::cpu()` inline and needed a
/// registered `Registry`; #831's residual extracted it into
/// [`bind_per_core_leds`], the same production restructure #772 made for its
/// four. (The site #831 originally listed here was `cores_row`, the
/// `gtk::FlowBox` of per-core `ProgressBar`s; #857 replaced it with the LED
/// panel, which inherited the inline accessor unchanged.)
#[cfg(all(test, feature = "system-tests"))]
mod pin_tests {
    use hytte::adw::{self, prelude::*};
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk;
    use hytte::services::app_usage::ProcSample;
    use hytte::services::sensors::CpuLoad;
    use hytte::ui::{GlSurface, PixelSurface};

    use super::{CoreLeds, bind_per_core_leds, build_top_apps_expander, per_core_leds_row};
    use crate::plugins::preem_gl;

    /// Run the GTK main loop until it has nothing left to dispatch.
    fn pump() {
        while gtk::glib::MainContext::default().iteration(false) {}
    }

    fn cpu_value(s: &ProcSample) -> String {
        format!("{:.0}%", s.cpu_frac * 100.0)
    }

    fn four_cores() -> CpuLoad {
        CpuLoad {
            overall: 0.5,
            per_core: vec![0.1, 0.4, 0.8, 1.0],
            core_ids: vec![0, 1, 2, 3],
        }
    }

    /// The panel's binding takes load **and** dressing since #869 (`core-leds.toml`
    /// is live config); these tests stand in for both sources with one `Mutable`.
    fn dressed(cpu: CpuLoad) -> (CpuLoad, CoreLeds) {
        (cpu, CoreLeds::default())
    }

    /// The surface the binding has put inside `row` — a `GlSurface` since
    /// #1157, which is the only thing that draws this panel.
    ///
    /// It was a `PixelSurface` while `preem_gl`'s test arm defaulted to the
    /// CPU kit (#1156). The measurements the callers take are unaffected:
    /// `GlSurface::measure` answers the same aspect-locked natural size from
    /// the state's `width`/`height`, which is still `matrix.width() * scale`,
    /// so a dressing that reshapes the matrix still moves the number.
    fn panel_of(row: &gtk::Box) -> GlSurface {
        row.first_child()
            .expect("the binding puts a surface in the row")
            .downcast()
            .expect("…and since #1157 it is a GlSurface")
    }

    /// Anti-vacuity guard for the per-core pin test below: the binding must
    /// actually apply, or "the widget died" would prove nothing about the
    /// closure. The tooltip is the apply body's last statement, so seeing it
    /// means the whole rasterise-and-upload path ran.
    ///
    /// Bound to the **row** rather than to the surface since #1156: the panel's
    /// renderer is resolved per tick, so the apply closure is what decides
    /// which surface the row holds. See [`core_panel_child`].
    #[gtk::test]
    fn per_core_leds_binding_applies_a_value() {
        adw::init().expect("libadwaita init");
        let row = super::core_panel_row();
        let cpu: Mutable<(CpuLoad, CoreLeds)> = Mutable::new(dressed(CpuLoad::default()));
        bind_per_core_leds(&row, cpu.signal_cloned());
        pump();

        cpu.set(dressed(four_cores()));
        pump();

        // On the **row** since PR #1356's review (H2): a tooltip armed on the
        // surface is only found while the pointer is over the surface itself,
        // which the placeholder arm leaves with no area worth hovering.
        let tooltip = row.tooltip_text().map(|t| t.to_string());
        assert!(
            tooltip.as_deref().is_some_and(|t| t.starts_with("4 cores")),
            "the emitted CpuLoad's four cores must reach the panel's tooltip, got {tooltip:?}"
        );
    }

    /// **The fallback reaches this panel** (#1156, and it is the broken-widget
    /// placeholder rather than the kit since #1157): with GL the row holds a
    /// `GlSurface`, without it an empty `PixelSurface`, and the binding swaps
    /// it live rather than deciding once at build time.
    ///
    /// The live swap is what makes the fallback reach this widget at all — the
    /// panel is not in the plugin tree, so `preem_gl::install`'s
    /// context-failure hook sweeps nothing here and a chip built on GL at
    /// startup would simply stay a `GlSurface` that can never draw. Driven
    /// through `preem_gl::with_no_gl`, a scoped, restoring test seam, because
    /// the two production latches are sticky — one for the process, one for
    /// this shared GTK main thread — and this test has to go *back*.
    ///
    /// **Falsified** by building the surface once in [`per_core_leds_row`] and
    /// ignoring the arm (the second assertion reports a `GlSurface`), or by
    /// resolving the arm once outside the apply closure (the third).
    #[gtk::test]
    fn the_panel_follows_the_renderer_arm() {
        adw::init().expect("libadwaita init");
        let row = super::core_panel_row();
        let cpu: Mutable<(CpuLoad, CoreLeds)> = Mutable::new(dressed(four_cores()));
        bind_per_core_leds(&row, cpu.signal_cloned());
        pump();

        let first = row.first_child().expect("a surface after the first tick");
        assert!(
            first.is::<GlSurface>(),
            "GL is the only arm that draws, so the row holds a GlSurface",
        );

        preem_gl::with_no_gl(|| {
            cpu.set(dressed(CpuLoad {
                overall: 0.9,
                per_core: vec![0.9, 0.2, 0.3, 0.4],
                core_ids: vec![0, 1, 2, 3],
            }));
            pump();
        });
        let swapped = row.first_child().expect("a surface after the no-GL tick");
        assert!(
            swapped.is::<PixelSurface>(),
            "with no pipeline the row must swap its child for the placeholder surface",
        );
        assert_eq!(
            row.first_child().and_then(|c| c.next_sibling()),
            None,
            "…and the row still holds exactly one surface",
        );

        // …and back, because a session that gets GL back on the next tick —
        // which only this test seam can arrange — must draw again rather than
        // stay parked on the placeholder.
        cpu.set(dressed(four_cores()));
        pump();
        assert!(
            row.first_child().is_some_and(|c| c.is::<GlSurface>()),
            "a tick with the pipeline back swaps the GlSurface in again",
        );
    }

    /// The dressing the emission carries is the dressing the panel draws in —
    /// the wiring #869's live reload rests on, and the one thing the tooltip
    /// assertion above cannot see.
    ///
    /// Measured rather than compared pixel-for-pixel because `PixelSurface`
    /// exposes no buffer getter: its *natural* size is the buffer size times
    /// `core_panel_scale`, so a dressing that changes the matrix shape changes
    /// the measurement. Four cores as a 1x4 column is a different shape from
    /// four cores as the automatic wide rectangle.
    ///
    /// Falsified by rasterising `CoreLeds::default()` instead of the emitted
    /// dressing: both measurements then agree and this goes red.
    #[gtk::test]
    fn per_core_leds_binding_follows_the_emitted_dressing() {
        adw::init().expect("libadwaita init");
        let row = super::core_panel_row();
        let src: Mutable<(CpuLoad, CoreLeds)> = Mutable::new(dressed(four_cores()));
        bind_per_core_leds(&row, src.signal_cloned());
        pump();
        let (_, automatic, _, _) = panel_of(&row).measure(gtk::Orientation::Horizontal, -1);

        src.set((
            four_cores(),
            CoreLeds {
                rows: Some(4),
                ..CoreLeds::default()
            },
        ));
        pump();
        let (_, pinned, _, _) = panel_of(&row).measure(gtk::Orientation::Horizontal, -1);

        assert!(
            automatic > 0 && pinned > 0,
            "anti-vacuity: both frames must have reached the surface, got {automatic} and {pinned}"
        );
        assert_ne!(
            automatic, pinned,
            "a pinned row count must reshape the panel: the emitted CoreLeds is what the \
             rasteriser dresses with, so ignoring it (and always using the default) leaves the \
             two measurements identical"
        );
    }

    /// **A config save alone re-skins the panel** — the row's own wiring, not
    /// just the binding under it (#1040 V3, mutation Z5).
    ///
    /// #869's payoff is that `core-leds.toml` is live: save an edit, the panel
    /// re-skins with no restart. The mechanism is the `map_ref!` inside
    /// [`per_core_leds_row`] that folds the config signal in beside the CPU
    /// one — and dropping it (passing `CoreLeds::default()` instead) left the
    /// whole suite green, because `per_core_leds_binding_follows_the_emitted_dressing`
    /// pins [`bind_per_core_leds`], which is downstream of the fold.
    ///
    /// Driven here with the CPU source held **still**: only the dressing
    /// moves, so a panel that re-measures can only have heard the config
    /// signal. Measured rather than compared pixel-for-pixel for the reason
    /// its sibling gives — a surface exposes no buffer getter, but its natural
    /// size follows the matrix shape.
    #[gtk::test]
    fn a_config_change_alone_re_skins_the_row() {
        adw::init().expect("libadwaita init");
        let cpu: Mutable<CpuLoad> = Mutable::new(four_cores());
        let leds: Mutable<CoreLeds> = Mutable::new(CoreLeds::default());
        let row = per_core_leds_row(cpu.signal_cloned(), leds.signal());
        pump();

        let panel = panel_of(&row);
        let (_, automatic, _, _) = panel.measure(gtk::Orientation::Horizontal, -1);

        // Only the dressing moves. The CPU signal is untouched.
        leds.set(CoreLeds {
            rows: Some(4),
            ..CoreLeds::default()
        });
        pump();
        let (_, pinned, _, _) = panel.measure(gtk::Orientation::Horizontal, -1);

        assert!(
            automatic > 0 && pinned > 0,
            "anti-vacuity: both frames must have reached the surface, got {automatic} and {pinned}"
        );
        assert_ne!(
            automatic, pinned,
            "a config save alone must reshape the panel: dropping core_leds::signal() from the \
             row's map_ref! leaves the two measurements identical and #869's live re-skin dead"
        );
    }

    /// Falsified by reintroducing a `panel_for_bind` strong clone in the apply
    /// closure: with it, `drop(panel)` is not the last strong ref and the weak
    /// upgrade still succeeds.
    #[gtk::test]
    fn per_core_leds_binding_does_not_pin_panel() {
        adw::init().expect("libadwaita init");
        let row = super::core_panel_row();
        let weak = row.downgrade();
        let cpu: Mutable<(CpuLoad, CoreLeds)> = Mutable::new(dressed(four_cores()));
        bind_per_core_leds(&row, cpu.signal_cloned());
        pump();

        drop(row);

        assert!(
            weak.upgrade().is_none(),
            "bind_per_core_leds must not pin its row: a strong clone captured by the apply \
             closure (rather than taking the closure's own `&gtk::Box` argument from `bind`) \
             would keep this alive for the life of the binding, defeating #224's WeakRef contract"
        );

        // The binding must release cleanly on the next emission, not panic on
        // a dead weak ref: `bind` upgrades, gets `None`, and breaks its loop.
        cpu.set(dressed(CpuLoad::default()));
        pump();
    }

    /// Falsified by reintroducing the `expander_for_bind` strong clone the
    /// apply closure used to capture: with it, `drop(expander)` is not the
    /// last strong ref and the weak upgrade still succeeds.
    #[gtk::test]
    fn top_apps_binding_does_not_pin_expander() {
        adw::init().expect("libadwaita init");
        let samples: Mutable<Vec<ProcSample>> = Mutable::new(Vec::new());
        let expander = build_top_apps_expander(
            "Top apps",
            samples.signal_cloned(),
            hytte::futures_signals::signal::always(Vec::new()),
            cpu_value,
            crate::components::app_meta::MetaCache::default(),
        );
        let weak = expander.downgrade();
        pump();

        drop(expander);

        assert!(
            weak.upgrade().is_none(),
            "build_top_apps_expander must not pin its expander: a strong clone captured by the \
             apply closure (rather than taking the closure's own `&adw::ExpanderRow` argument \
             from `bind`) would keep this alive for the life of the binding, defeating #224's \
             WeakRef contract"
        );

        // The binding must release cleanly on the next emission, not panic on
        // a dead weak ref: `bind` upgrades, gets `None`, and breaks its loop.
        samples.set(Vec::new());
        pump();
    }
}

/// The per-core LED panel's **layout** contract (#857), which is pure GTK
/// geometry and therefore needs a display server.
///
/// [`build_per_core_leds_row`] itself reads `sensors::cpu()` inline and would
/// need a registered `Registry` to run (its `bind` call is reachable through
/// [`bind_per_core_leds`], which `pin_tests` drives, but the builder is not),
/// so these drive its two constructors — [`core_panel_row`] and
/// [`core_panel_gl_surface`] — directly. That is the point of the split: the
/// arrangement under test is the arrangement that ships, not a copy of it that
/// can drift.
///
/// Two properties, both of which a plain unit test cannot reach because both
/// are answers GTK gives, not arithmetic this file does:
///
/// 1. the row's **minimum width is 0** with a 64-core panel in it — the #702
///    non-regression, measured rather than asserted in prose;
/// 2. an over-wide card cannot inflate the row's **height** request, which an
///    aspect-locked height-for-width raster widget absolutely can do if it is
///    allowed to fill.
///
/// Both were asked twice until #1157 — once of the kit's `PixelSurface` and
/// once of the `GlSurface` (#1156 review, MEDIUM-2) — and are now asked only of
/// the `GlSurface`, because with the CPU renderer retired the row's other
/// possible child is the 0×0 placeholder, of which "minimum width 0" and
/// "cannot inflate a row" are true by having no size at all.
#[cfg(all(test, feature = "system-tests"))]
mod led_panel_layout_tests {
    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::ui::GlSurface;

    use super::{
        CORE_PANEL_MAX_H, blank_len, core_panel_footprint, core_panel_gl_surface, core_panel_row,
        core_panel_scale, core_panel_surface,
    };
    use crate::plugins::preem_gl;

    /// The buffer dimensions a 64-core panel rasterises to under the #857
    /// rectangle default — a 16×4 grid.
    const PANEL_64: (u32, u32) = (181, 49);

    /// A [`GlSurface`] carrying the 64-core panel, driven through the
    /// **production mapping** rather than a hand-set size, and arranged the way
    /// the shipping row arranges it.
    ///
    /// No GL context is needed and none is created: `GlSurface::measure` reads
    /// only the natural size the last `set_state` recorded. What cannot be
    /// tested here is *drawing*, not *measuring*.
    fn gl_panel_64() -> GlSurface {
        let matrix = hytte_preem::LedMatrix::wide(hytte_preem::DisplayStyle::Vfd, 64);
        let levels = vec![0.5_f32; 64];
        let kit = preem_gl::led_matrix_surface(
            &matrix,
            &levels,
            core_panel_scale(matrix.width(), matrix.height()),
            &hytte_preem::palette_snapshot(hytte_preem::DisplayStyle::Vfd),
        );
        let panel = core_panel_gl_surface();
        panel.set_state(
            preem_gl::LED_MATRIX,
            kit.width,
            kit.height,
            &std::sync::Arc::new(kit.uniforms),
        );
        panel
    }

    /// **The placeholder row is still hoverable** (PR #1356 review, H2).
    ///
    /// The whole argument for retiring #857's kit arm on this one widget is
    /// that the row keeps saying something with no GPU — the tooltip naming
    /// every core's load. That mitigation has to exist for the trade to be the
    /// one the PR describes, and as first written it did not: a `PixelSurface`
    /// given no pixels measures 0x0 (`pixels.rs`'s `render_nothing`), this row
    /// is `halign: Center` over its child, and a tooltip armed on a widget with
    /// a degenerate rect has a hover target of exactly one point —
    /// `graphene_rect_contains_point` is inclusive, so the origin picks and
    /// every neighbouring coordinate falls through to the container.
    ///
    /// Driven through the **production** placeholder path — the same
    /// `core_panel_footprint`/`blank_len` pair and the same transparent buffer
    /// the apply closure writes — rather than a hand-set size, so the thing
    /// measured is the thing that ships.
    ///
    /// Two assertions, and they catch different halves. The **area** one is
    /// what a 0x0 placeholder fails, and it would fail even with the tooltip
    /// correctly armed. The **pick** one is what a tooltip armed on the child
    /// alone fails once the child has no area: GTK's tooltip query walks up
    /// from the picked widget, so the assertion is that *something on that
    /// walk* carries the text.
    ///
    /// **Falsified** two ways, both measured: give the placeholder
    /// `set_pixels(0, 0, &[])` back and the area assertion reds at `0x0`; move
    /// the `set_tooltip_text` from the row back onto the child and the pick
    /// assertion reds, because the picked widget is the surface and nothing
    /// above it carries a tooltip.
    #[gtk::test]
    fn the_placeholder_row_keeps_a_hoverable_tooltip() {
        adw::init().expect("libadwaita init");
        let row = core_panel_row();
        let panel = core_panel_surface();
        let matrix = hytte_preem::LedMatrix::wide(hytte_preem::DisplayStyle::Vfd, 64);
        let scale = core_panel_scale(matrix.width(), matrix.height());
        let (width, height) = core_panel_footprint(&matrix, scale);
        panel.set_scale(1);
        panel.set_pixels(width, height, &vec![0_u8; blank_len(width, height)]);
        row.append(&panel);
        row.set_tooltip_text(Some("cpu0 12% | cpu1 40%"));

        let window = gtk::Window::new();
        window.set_default_size(300, 80);
        window.set_child(Some(&row));
        window.present();
        while gtk::glib::MainContext::default().iteration(false) {}

        let (w, h) = (row.width(), row.height());
        assert!(
            w > 0 && h > 0,
            "the placeholder row has no area to hover at all: {w}x{h} — the tooltip is the one \
             thing this panel can still say with no GPU, and a 0x0 row makes it unreachable",
        );
        // 10 px inside the row's own origin rather than its centre: the centre
        // would still pass if the placeholder collapsed and only the row's CSS
        // padding survived, and the claim is about the panel's footprint.
        let hit = window
            .pick(f64::from(w / 2), f64::from(h / 2), gtk::PickFlags::DEFAULT)
            .expect("something under the row");
        assert!(
            std::iter::successors(Some(hit), WidgetExt::parent)
                .any(|widget| widget.tooltip_text().is_some()),
            "nothing on the hover path from inside the row carries the per-core tooltip — the \
             one thing #1157 promised the panel could still say",
        );
    }

    /// **Both #702 assertions against the surface the row actually holds**
    /// (#1156 review, MEDIUM-2; the only one left since #1157).
    ///
    /// Before #1156 both properties were asked only of the `PixelSurface` the
    /// shell has now stopped using, and `docs/live-verify.md`'s item 5 handed
    /// the whole question to a desk on the grounds that this is the first
    /// `GlSurface` laid out inside an `adw` card rather than on a bar. Half of
    /// that is testable here: `GlSurface::measure` answers `(0, natural, -1,
    /// -1)` off `nat_width`/`nat_height` with no context and no draw.
    ///
    /// **Falsified** by giving [`core_panel_gl_surface`] an `hexpand` — the
    /// exact mistake `core_panel_row`'s doc records as having produced a
    /// 400 px-tall row once already — or by dropping its `halign: Center`.
    #[gtk::test]
    fn the_panel_row_keeps_the_702_geometry() {
        adw::init().expect("libadwaita init");
        let row = core_panel_row();
        row.append(&gl_panel_64());

        let (min_w, nat_w, _, _) = row.measure(gtk::Orientation::Horizontal, -1);
        assert_eq!(min_w, 0, "the LED panel row grew a minimum width");
        let want = i32::try_from(PANEL_64.0).expect("the buffer width fits i32");
        assert!(
            nat_w >= want,
            "the row should still want the panel's {want} px, got {nat_w}",
        );

        let budget = i32::try_from(CORE_PANEL_MAX_H).expect("the budget fits i32");
        let (_, nat_h, _, _) = row.measure(gtk::Orientation::Vertical, 400);
        assert!(
            nat_h <= budget,
            "a 400 px-wide card inflated the GL row to {nat_h} px — the #702 regression, which \
             `a_wide_card_cannot_inflate_the_row_height` only ever asked of a PixelSurface",
        );
    }
}

/// The multicolumn grid's arrangement (#857): the two-column flow that replaced
/// #702's spanning CPU card, and the #571 GPU-hidden reflow that has to keep
/// working underneath it.
///
/// Gated on `system-tests` because `gtk::Grid`'s layout children only exist
/// once GTK is initialised. Drives [`attach_stats_cards`] and
/// [`install_gpu_hidden_reflow`] — the real production functions — over five
/// bare `gtk::Label`s, so the shipping coordinates are what gets asserted
/// rather than a second copy of them that can drift.
#[cfg(all(test, feature = "system-tests"))]
mod stats_grid_tests {
    use hytte::adw::{self, prelude::*};
    use hytte::gtk;

    use super::{StatsSection, attach_stats_cards, install_gpu_hidden_reflow};

    /// A grid wired by the shipping attach function, plus the five widgets in
    /// [`StatsSection`] declaration order.
    fn stats_grid() -> (gtk::Grid, [gtk::Widget; 5]) {
        let grid = gtk::Grid::new();
        grid.set_column_homogeneous(true);
        let cards: [gtk::Widget; 5] =
            std::array::from_fn(|i| gtk::Label::new(Some(&i.to_string())).upcast());
        let [cpu, memory, gpu, disks, services] = &cards;
        attach_stats_cards(&grid, cpu, memory, gpu, disks, services);
        (grid, cards)
    }

    /// `(column, row, column_span, row_span)` of `w` in `grid`.
    fn cell(grid: &gtk::Grid, w: &gtk::Widget) -> (i32, i32, i32, i32) {
        let lc = grid
            .layout_manager()
            .expect("gtk::Grid always installs a GtkGridLayout")
            .layout_child(w)
            .downcast::<gtk::GridLayoutChild>()
            .expect("a GtkGrid's layout children are GtkGridLayoutChild");
        (lc.column(), lc.row(), lc.column_span(), lc.row_span())
    }

    /// The columns occupied in `row` by the currently-visible cards.
    fn occupied(grid: &gtk::Grid, cards: &[gtk::Widget; 5], row: i32) -> Vec<i32> {
        let mut cols: Vec<i32> = cards
            .iter()
            .filter(|w| w.is_visible())
            .map(|w| cell(grid, w))
            .filter(|(_, r, _, _)| *r == row)
            .flat_map(|(c, _, span, _)| c..c + span)
            .collect();
        cols.sort_unstable();
        cols
    }

    /// **The #857 ask, pinned.** CPU no longer spans both columns, and the grid
    /// reads left-to-right then down in #582's bar-chip order — CPU, Memory,
    /// GPU, Disks, Services — which is the order the bar's own resource chips
    /// render in and the order `StatsSection` declares.
    ///
    /// Falsified by any one of the five `grid.attach` lines: restoring #702's
    /// `(0, 0, 2, 1)` CPU span breaks the span assertion *and* reshuffles the
    /// reading order to CPU, GPU, Disks, Memory, Services.
    #[gtk::test]
    fn the_grid_is_a_two_column_flow_in_bar_chip_order() {
        adw::init().expect("libadwaita init");
        let (grid, cards) = stats_grid();
        let [cpu, memory, gpu, disks, services] = &cards;

        assert_eq!(cell(&grid, cpu), (0, 0, 1, 1), "CPU must not span (#857)");
        assert_eq!(cell(&grid, memory), (1, 0, 1, 1));
        assert_eq!(cell(&grid, gpu), (0, 1, 1, 1));
        assert_eq!(cell(&grid, disks), (1, 1, 1, 1));
        assert_eq!(
            cell(&grid, services),
            (0, 2, 2, 1),
            "Services keeps the last row to itself (#582)"
        );

        // Reading order is row-major over the cells, and must equal the
        // `StatsSection` declaration order that
        // `stats_section_declaration_order_matches_bar` pins to the bar.
        let sections = [
            StatsSection::Cpu,
            StatsSection::Memory,
            StatsSection::Gpu,
            StatsSection::Disks,
            StatsSection::Services,
        ];
        let mut by_position: Vec<(i32, i32, StatsSection)> = cards
            .iter()
            .zip(sections)
            .map(|(w, s)| {
                let (col, row, _, _) = cell(&grid, w);
                (row, col, s)
            })
            .collect();
        by_position.sort_by_key(|(row, col, _)| (*row, *col));
        let reading_order: Vec<StatsSection> = by_position.into_iter().map(|(_, _, s)| s).collect();
        assert_eq!(
            reading_order,
            sections.to_vec(),
            "the grid must read in bar-chip order"
        );
    }

    /// **The #571 reflow, still intact under #857's arrangement.** With every
    /// card shown, both columns of every row are occupied. When the GPU card
    /// self-hides, Disks moves into the column GPU vacated rather than being
    /// stranded in column 1 with a hole to its left.
    ///
    /// The invariant is stated as *"every row's occupied columns form a
    /// prefix"* rather than as Disks' column number, because that is the thing
    /// the reflow exists to protect: a gap is only a hole when something sits
    /// to the right of it. A trailing empty cell (row 1's column 1, once Disks
    /// has moved left) is not a hole.
    ///
    /// Falsified by deleting either the immediate `reflow_disks_column(...)`
    /// call in [`install_gpu_hidden_reflow`] or its `connect_visible_notify`.
    #[gtk::test]
    fn hiding_the_gpu_card_leaves_no_hole() {
        adw::init().expect("libadwaita init");
        let (grid, cards) = stats_grid();
        let [_, _, gpu, disks, _] = &cards;
        install_gpu_hidden_reflow(&grid, gpu, disks);

        assert_eq!(occupied(&grid, &cards, 0), vec![0, 1], "row 0 full");
        assert_eq!(occupied(&grid, &cards, 1), vec![0, 1], "row 1 full");
        assert_eq!(occupied(&grid, &cards, 2), vec![0, 1], "Services spans");

        gpu.set_visible(false);
        assert_eq!(
            cell(&grid, disks).0,
            0,
            "Disks must reflow into the column GPU vacated"
        );
        for row in 0..=2 {
            let cols = occupied(&grid, &cards, row);
            let prefix: Vec<i32> =
                (0..i32::try_from(cols.len()).expect("at most two columns")).collect();
            assert_eq!(
                cols, prefix,
                "row {row} has a hole with the GPU card hidden"
            );
        }
        // Column 0 stays occupied in the rows either side of the reflowed
        // Disks, which is what keeps the column-homogeneous grid's column 0
        // width meaningful.
        assert!(occupied(&grid, &cards, 0).contains(&0));
        assert!(occupied(&grid, &cards, 2).contains(&0));

        // And it reverses when a GPU appears.
        gpu.set_visible(true);
        assert_eq!(cell(&grid, disks).0, 1, "Disks must return to column 1");
        assert_eq!(occupied(&grid, &cards, 1), vec![0, 1]);
    }
}

/// #1441: what one "Top apps" rebuild costs in desktop-entry scans.
///
/// Needs a display for the same reason [`reentrancy_tests`] does — the rows
/// are real `adw`/`gtk` widgets — hence the `system-tests` gate. Every lookup
/// goes to an installed fixture (`app_meta::test_support`), so no test here
/// reads the host's desktop entries.
#[cfg(all(test, feature = "system-tests"))]
mod top_apps_scan_tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::gtk;
    use hytte::services::app_usage::ProcSample;

    use super::{TOP_APPS_TITLE_CHARS, fixed_width_label, rebuild_top_apps};
    use crate::components::app_meta::test_support::{self, Fixture};

    fn sample(app_id: Option<&str>) -> ProcSample {
        ProcSample {
            name: "proc".to_owned(),
            app_id: app_id.map(str::to_owned),
            cpu_frac: 0.5,
            mem_bytes: 1024,
            procs: 1,
        }
    }

    fn cpu_value(s: &ProcSample) -> String {
        format!("{:.0}%", s.cpu_frac * 100.0)
    }

    /// **One rebuild costs one desktop-entry scan**, however many unseen app
    /// ids the list carries — twelve here, plus the "System" bucket, which
    /// has none — and a rebuild of the same list costs none. The collapsed
    /// summary, the first lookup a rebuild makes, is a hit too.
    ///
    /// Falsified by deleting the `resolve_app_metas` call in
    /// [`rebuild_top_apps`] (the summary's and each row's own lookups scan for
    /// their unseen ids: 12 ≠ 1), and by moving it below the summary (2 ≠ 1).
    #[gtk::test]
    fn a_top_apps_rebuild_resolves_every_app_id_in_one_scan() {
        adw::init().expect("libadwaita init");
        let f = Fixture::new();
        f.program("ts-top-1441");
        f.entry(
            "ts-top-1441-a.desktop",
            "[Desktop Entry]\nType=Application\nName=TS Top A\nExec=ts-top-1441\n",
        );
        let _installed = f.install();

        let expander = adw::ExpanderRow::builder().title("Top apps").build();
        let summary = fixed_width_label(TOP_APPS_TITLE_CHARS);
        let rows: Rc<RefCell<Vec<gtk::ListBoxRow>>> = Rc::new(RefCell::new(Vec::new()));
        let meta = Rc::new(RefCell::new(HashMap::new()));
        let collapsed = Rc::new(Cell::new(false));
        let mut list: Vec<ProcSample> = std::iter::once(sample(Some("ts-top-1441-a")))
            .chain((1..12).map(|n| sample(Some(&format!("no-such-top-app-1441-{n}")))))
            .chain([sample(None)])
            .collect();
        let rebuild = |list: &[ProcSample]| {
            rebuild_top_apps(
                &expander, &summary, &rows, &meta, &collapsed, cpu_value, list,
            );
        };

        rebuild(&list);
        assert_eq!(test_support::scans(), 1, "twelve unseen app ids, one scan");
        assert_eq!(summary.text().as_str(), "TS Top A \u{00b7} 50%");
        assert_eq!(rows.borrow().len(), list.len());

        rebuild(&list);
        assert_eq!(
            test_support::scans(),
            1,
            "a rebuild of the same list scans nothing"
        );

        list.push(sample(Some("ts-top-1441-late")));
        rebuild(&list);
        assert_eq!(test_support::scans(), 2, "one new id, one more scan");
    }

    /// Every label's text under `root`, depth-first.
    fn label_texts(root: &gtk::Widget) -> Vec<String> {
        fn walk(widget: &gtk::Widget, out: &mut Vec<String>) {
            if let Some(label) = widget.downcast_ref::<gtk::Label>() {
                out.push(label.text().to_string());
            }
            let mut child = widget.first_child();
            while let Some(c) = child {
                walk(&c, out);
                child = c.next_sibling();
            }
        }
        let mut out = Vec::new();
        walk(root, &mut out);
        out
    }

    /// **#1443 review L3: a Stats page's two Top apps lists cost one scan
    /// between them.** The CPU list and the RAM list share one cache
    /// ([`build_top_apps_pair`]), and each rebuild batches both lists' ids,
    /// so the first population — six unseen ids apiece, one of them on both
    /// lists — is one scan, however the two rebuilds are ordered. A tick that
    /// brings one new id is one more scan, although both lists rebuild.
    ///
    /// Falsified by giving each list its own cache in [`build_top_apps_pair`]
    /// (2 ≠ 1), and by dropping the other list's ids from
    /// `build_top_apps_expander`'s batch (the RAM-only ids scan a second
    /// time: 2 ≠ 1).
    #[gtk::test]
    fn the_cpu_and_ram_lists_resolve_the_whole_page_in_one_scan() {
        use hytte::futures_signals::signal::Mutable;

        use super::build_top_apps_pair;

        fn pump() {
            while gtk::glib::MainContext::default().iteration(false) {}
        }

        adw::init().expect("libadwaita init");
        let f = Fixture::new();
        f.program("ts-top-1441");
        f.entry(
            "ts-top-1441-a.desktop",
            "[Desktop Entry]\nType=Application\nName=TS Top A\nExec=ts-top-1441\n",
        );
        let _installed = f.install();

        let list = |prefix: &str| -> Vec<ProcSample> {
            std::iter::once(sample(Some("ts-top-1441-a")))
                .chain((1..6).map(|n| sample(Some(&format!("no-such-{prefix}-app-1441-{n}")))))
                .collect()
        };
        let cpu = Mutable::new(list("cpu"));
        let mem = Mutable::new(list("ram"));
        let (cpu_list, mem_list) =
            build_top_apps_pair(|| cpu.signal_cloned(), || mem.signal_cloned());
        pump();
        assert_eq!(
            test_support::scans(),
            1,
            "eleven unseen app ids over two lists, one scan"
        );
        for (expander, raw) in [
            (&cpu_list, "no-such-cpu-app-1441-1"),
            (&mem_list, "no-such-ram-app-1441-1"),
        ] {
            let texts = label_texts(expander.upcast_ref());
            assert!(
                texts.iter().any(|t| t.starts_with("TS Top A")),
                "the resolved app reads its name: {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == raw),
                "an unresolved app reads its raw id: {texts:?}"
            );
        }

        let mut more = list("ram");
        more.push(sample(Some("no-such-ram-app-1441-late")));
        mem.set(more);
        pump();
        assert_eq!(
            test_support::scans(),
            2,
            "one new id, one more scan, although both lists rebuild"
        );
    }

    /// The label under `root` whose text is exactly `text` — a row's title.
    fn label_reading(root: &gtk::Widget, text: &str) -> gtk::Label {
        fn walk(widget: &gtk::Widget, text: &str) -> Option<gtk::Label> {
            if let Some(label) = widget.downcast_ref::<gtk::Label>()
                && label.text() == text
            {
                return Some(label.clone());
            }
            let mut child = widget.first_child();
            while let Some(c) = child {
                if let Some(found) = walk(&c, text) {
                    return Some(found);
                }
                child = c.next_sibling();
            }
            None
        }
        walk(root, text).unwrap_or_else(|| panic!("no label reads {text:?}"))
    }

    /// **An emission where only `also` moved resolves its ids but rebuilds
    /// no rows** (the #1443 fix round). The page's other list changing is
    /// what feeds this list's batch, not a reason to redraw this list: the
    /// new id reaches the shared cache (one scan, and the other list's
    /// rebuild would be a hit), while this list's row widgets stay the very
    /// same objects. A change to this list does rebuild them — the positive
    /// control that shows the identity check can see a rebuild at all.
    ///
    /// Falsified by dropping the "unchanged since the last apply" skip in
    /// `build_top_apps_expander` (the row's label is a new widget).
    #[gtk::test]
    fn a_change_to_the_other_list_alone_resolves_but_rebuilds_no_rows() {
        use hytte::futures_signals::signal::Mutable;

        use super::build_top_apps_expander;
        use crate::components::app_meta::MetaCache;

        fn pump() {
            while gtk::glib::MainContext::default().iteration(false) {}
        }

        adw::init().expect("libadwaita init");
        let f = Fixture::new();
        f.program("ts-top-1441");
        for (id, name) in [("ts-top-1441-a", "TS Top A"), ("ts-top-1441-b", "TS Top B")] {
            f.entry(
                format!("{id}.desktop"),
                &format!("[Desktop Entry]\nType=Application\nName={name}\nExec=ts-top-1441\n"),
            );
        }
        let _installed = f.install();

        let list = Mutable::new(vec![sample(Some("ts-top-1441-a"))]);
        let also = Mutable::new(Vec::<ProcSample>::new());
        let cache = MetaCache::default();
        let expander = build_top_apps_expander(
            "Top apps",
            list.signal_cloned(),
            also.signal_cloned(),
            cpu_value,
            Rc::clone(&cache),
        );
        pump();
        assert_eq!(test_support::scans(), 1);
        let row = label_reading(expander.upcast_ref(), "TS Top A");

        also.set(vec![sample(Some("ts-top-1441-b"))]);
        pump();
        assert_eq!(
            test_support::scans(),
            2,
            "the other list's new id is resolved"
        );
        assert_eq!(
            cache
                .borrow()
                .get("ts-top-1441-b")
                .and_then(Option::as_ref)
                .map(|meta| meta.display_name.clone())
                .as_deref(),
            Some("TS Top B"),
            "the other list's id is in the shared cache"
        );
        assert!(
            label_reading(expander.upcast_ref(), "TS Top A") == row,
            "only `also` moved, so this list's rows are the same widgets"
        );

        list.set(vec![
            sample(Some("ts-top-1441-a")),
            sample(Some("ts-top-1441-b")),
        ]);
        pump();
        assert_eq!(test_support::scans(), 2, "this list's new row is a hit");
        assert!(
            label_reading(expander.upcast_ref(), "TS Top A") != row,
            "this list moved, so its rows are rebuilt"
        );
        label_reading(expander.upcast_ref(), "TS Top B");
    }
}

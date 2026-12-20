use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use hytte::adw;
use hytte::futures_signals::signal::{Mutable, Signal};
use hytte::gtk::{self, gdk, glib, graphene, prelude::*};
use hytte::prelude::*;
use hytte::services::calendar;
use hytte::services::clipboard;
use hytte::services::notifications;
use hytte::ui::{Anchor, Edge, Layer, LayerEdge, LayerShell, layer_window, on_surface_ready};

use crate::components::layout::{DRAWER_MAX_WIDTH_WIDE, EDIT_FORM_WIDTH, fill_page_to_its_cap};
use crate::components::monitor_key::{is_fallback_key, monitor_key};
use crate::components::visibility_gate::GateRegistry;
use crate::scale::scale;

/// Concave flare radius for the drawer's two top corners — where the card
/// sweeps *outward* to meet the bar so it "grows out of the bar" instead of
/// floating below it (#34). The card body is inset by this much from its top
/// (widest) extent, so the page content carries a matching left/right margin.
/// Tunable: bigger = more pronounced flare. Drawn by [`draw_drawer_silhouette`].
/// Kept close to the shell's other corner radii (frame cutout/panels ~10–14)
/// so the drawer junction matches the rest of the UI (#44).
const DRAWER_FLARE_RADIUS: i32 = 12;

/// Convex corner radius for the drawer's two bottom corners.
const DRAWER_CORNER_RADIUS: f64 = 14.0;

/// Chrome between the layer-shell surface edge and the visible `.ts-drawer`
/// card, on the *leading* side of the bar's main axis. Derived from
/// `assets/trollshell/style.css`:
/// - Top/Bottom bars (horizontal axis): `.ts-modal` `padding-left: 20px`
///   plus `.ts-drawer` `margin-left: 0`.
/// - Left/Right bars (vertical axis): `.ts-drawer` `margin-top: 0`
///   (`.ts-modal` has no vertical padding).
///
/// The card centering math must account for this so the *card* — not the
/// transparent surface — lands centered under the trigger chip. Keep these
/// in sync with the stylesheet.
const CARD_CHROME_MAIN_START_HORIZONTAL: i32 = 20;
const CARD_CHROME_MAIN_START_VERTICAL: i32 = 0;

/// Chrome between the surface edge and the card on the *trailing* side of the
/// bar's main axis (the side the drawer hugs):
/// - Horizontal: `.ts-modal` `padding-right: 5px` + `.ts-drawer`
///   `margin-right: 10px` = 15.
/// - Vertical: `.ts-drawer` `margin-bottom: 20px` = 20.
const CARD_CHROME_MAIN_END_HORIZONTAL: i32 = 15;
const CARD_CHROME_MAIN_END_VERTICAL: i32 = 20;

/// Chrome between the surface edge and the visible `.ts-drawer` card along the
/// **vertical** axis, summed over both ends — what a card *height* budget has
/// to hand back to the stylesheet. Derived from
/// `assets/trollshell/style.css`: `.ts-drawer` `margin-top: 0px` +
/// `margin-bottom: 20px`. `.ts-modal` carries no vertical padding (only
/// `padding-left`/`padding-right`), and `.ts-drawer-content`'s
/// [`DRAWER_FLARE_RADIUS`] inset is a start/end margin, so neither adds to the
/// vertical total.
///
/// These are the same two CSS properties whichever edge the bar sits on — for
/// a Top/Bottom bar the vertical axis happens to be the *perpendicular* one
/// (the axis [`BarGeometry::perpendicular_margin`] also eats into), for a
/// Left/Right bar it is the *main* one. See
/// [`BarGeometry::available_card_height`]. Keep in sync with the stylesheet,
/// exactly like the `CARD_CHROME_MAIN_*` constants above.
const CARD_CHROME_VERTICAL: i32 = 20;

/// Floor for [`BarGeometry::available_card_height`], in logical pixels.
///
/// Deliberately *not* run through [`scale`]: the budget it floors is measured
/// in live logical pixels off the monitor, not in design-baseline units, and
/// mixing the two spaces is the exact double-counting mistake #701 was about.
/// Chosen to match the smallest scroller cap the shell ships (`wifi.rs`'s 240),
/// i.e. the smallest viewport anyone has judged usable here.
const MIN_CARD_HEIGHT: i32 = 240;

/// Where the bar sits, so the drawer can anchor to the bar's *actual* edge
/// with a perpendicular margin derived from the bar's real offset + measured
/// thickness — instead of the old hardcoded `Anchor::Top` + `margin.top = 59`
/// (where 59 was a guessed top-bar height that breaks the moment the bar is
/// inset, moved to another edge, or sits under another exclusive surface).
///
/// `thickness` is read live from the (by-open-time mapped) bar window rather
/// than measured once, so CSS-driven height changes and hot-plug rebuilds
/// stay correct.
#[derive(Clone)]
struct BarGeometry {
    /// The bar's screen edge.
    edge: Edge,
    /// The bar's own margin on `edge` (gap between the screen edge and the
    /// bar). Usually 0 for a flush bar.
    offset: i32,
    /// The monitor this drawer is on. Its size is re-read live (via
    /// [`Monitor::size`]) each time the card is positioned — never snapshotted
    /// — so a resolution/mode switch (kanshi profile change) that resizes the
    /// output without a hot-plug doesn't leave the centering clamp stale (#442).
    /// Since #600 it is the *fallback* for [`BarGeometry::main_extent`] rather
    /// than its primary source; the liveness requirement is unchanged.
    monitor: Monitor,
    /// The bar's layer-shell window, measured live at open time for both its
    /// real thickness (the perpendicular axis: height for Top/Bottom, width for
    /// Left/Right) and its main-axis extent (see [`BarGeometry::main_extent`]).
    bar_window: gtk::Window,
}

impl BarGeometry {
    /// Bar thickness along the axis perpendicular to the bar, read from the
    /// live (mapped) bar window.
    fn thickness(&self) -> i32 {
        match self.edge {
            Edge::Top | Edge::Bottom => self.bar_window.height(),
            Edge::Left | Edge::Right => self.bar_window.width(),
        }
    }

    /// Distance from the screen edge the drawer anchors to, out to the
    /// drawer's near edge: the bar's offset plus its measured thickness.
    /// Replaces the literal `59`.
    fn perpendicular_margin(&self) -> i32 {
        self.offset + self.thickness()
    }

    /// Vertical room a drawer card actually has on this monitor, in live
    /// logical pixels: the screen height, less whatever this drawer's geometry
    /// reserves on that axis, less the card's own vertical chrome
    /// ([`CARD_CHROME_VERTICAL`]).
    ///
    /// This is the drawer card's height cap, on every page since #1728 (see
    /// [`apply_card_height_cap`]); #701 derived it, for the Stats page alone. It
    /// used to be a hardcoded 560 design-baseline px pushed through
    /// [`scale`] — a number derived from nothing on the actual screen, so the
    /// drawer scrolled on a 1440-px-tall output with half the screen below the
    /// card sitting empty. Scaling can't rescue such a constant either:
    /// [`scale`] tracks font size and the page *content* rides the very same
    /// factor, so the ratio content-height ÷ cap is font-invariant.
    ///
    /// Which term is reserved depends on the axis the bar runs along, hence
    /// the [`BarGeometry::horizontal`] split:
    ///
    /// * **Top/Bottom bar** — the vertical axis is the *perpendicular* one, so
    ///   [`BarGeometry::perpendicular_margin`] (the bar's offset plus its
    ///   measured thickness) is the reservation. The main-axis margin runs
    ///   left↔right there and is correctly no part of it.
    /// * **Left/Right bar** — the vertical axis is instead the *main* one. The
    ///   bar's own thickness is a *width* reservation and rightly contributes
    ///   nothing, but `main_margin` does: [`BarGeometry::main_layer_edge`]
    ///   resolves to `Bottom` for a vertical bar, so the centering margin
    ///   [`reposition_card`] applies there lifts the card off the screen bottom
    ///   and is a genuine height reservation. This branch used to reserve zero,
    ///   returning a budget too large by exactly that margin (#793 item 2).
    ///
    /// That second case is unreachable while `main.rs`'s `BAR_EDGE` is
    /// `Edge::Top`. It is fixed anyway because the arithmetic's own tests would
    /// otherwise stand as a passing assertion of the wrong number for whoever
    /// first ships a left/right bar — see
    /// `tests::clamp_card_height_reserves_a_vertical_bars_main_margin_not_its_thickness`.
    ///
    /// `main_margin` comes from [`live_main_margin`], the same expression
    /// [`reposition_card`] solves, so the budget and the placement cannot
    /// disagree about it. It reflects the card's allocation from the previous
    /// pass rather than the one this cap is about to produce — the caller runs
    /// before `reposition_card`, and `set_max_content_height` only *queues* a
    /// resize regardless — which is the same converging loop
    /// [`wire_recenter_on_map`]'s post-map recompute already drives. On the
    /// unanchored path (`open_by_key`) it is 0: the card sits flush with the
    /// bar's trailing edge and nothing is reserved.
    ///
    /// The drawer surface itself is fullscreen with `exclusive_zone(-1)` (see
    /// [`build_drawer_window`]), so the monitor's own height is the right
    /// starting point in both cases: no other exclusive zone shrinks it.
    ///
    /// Both terms are read **live** on every call, never snapshotted at
    /// install — the same #442 rule [`BarGeometry::main_extent`] already
    /// follows. A kanshi profile change resizes the output in place without a
    /// hot-plug, and the bar's CSS-driven thickness can change under us too.
    /// That liveness is why the value is *pushed into* the already-built page
    /// on show (see [`apply_card_height_cap`]) instead of being handed to
    /// [`build_page`], which builds once and could only ever capture a stale
    /// number.
    fn available_card_height(&self, main_margin: i32) -> i32 {
        let (_, monitor_height) = self.monitor.size();
        let reserved = if self.horizontal() {
            self.perpendicular_margin()
        } else {
            main_margin
        };
        clamp_card_height(monitor_height, reserved, CARD_CHROME_VERTICAL)
    }

    /// True when the bar runs horizontally (Top/Bottom) so the drawer
    /// positions along the X axis; false for vertical bars (Left/Right).
    fn horizontal(&self) -> bool {
        matches!(self.edge, Edge::Top | Edge::Bottom)
    }

    /// Extent of the strip the drawer centers within, along the bar's *main*
    /// axis: the bar surface's live width (Top/Bottom) or height (Left/Right).
    ///
    /// Deliberately the **bar surface**, not the monitor (#600). The chip
    /// coordinate that drives the centering math comes from [`trigger_center`],
    /// which is a point *inside the bar's own layer surface* — so the extent it
    /// is solved against has to be that same surface's, or the two spaces drift
    /// apart the moment anything reserves an exclusive zone on the bar's
    /// leading main-axis edge. The sidebar does exactly that (it commits
    /// `exclusive_zone = SIDEBAR_WIDTH` while open, see `overlays::sidebar`),
    /// and a bar anchored to *both* main-axis edges gets shifted **and**
    /// narrowed by it — which put the drawer a sidebar's width to the left of
    /// its chip. Reading the bar's live extent self-corrects for any surface
    /// that reserves leading space, without `modal` knowing which one it is.
    ///
    /// Still a **live** read on every call, never a value snapshotted at
    /// install: the bar is anchored to both main-axis edges, so the compositor
    /// reconfigures it on a resolution/mode switch (kanshi profile change)
    /// exactly as it does the monitor — #442's staleness fix survives. Falls
    /// back to the live monitor size when the bar window has no allocation yet
    /// (belt and braces: the bar maps at startup, long before any drawer opens,
    /// which is the same assumption [`BarGeometry::thickness`] already makes).
    ///
    /// Known limitation: the card is laid out from the *screen's* trailing edge
    /// (the drawer surface is fullscreen with `exclusive_zone(-1)`), so this
    /// assumes nothing reserves space on the bar's **trailing** main-axis edge.
    /// Nothing in trollshell does — the bar reserves on its own perpendicular
    /// edge and the sidebar on the left — and Wayland gives a client no way to
    /// learn its surface's absolute position, so the leading/trailing split of
    /// `monitor - bar` is not recoverable. If a trailing-edge reserving surface
    /// ever lands, the card would sit flush with the bar's trailing edge rather
    /// than sliding under it.
    fn main_extent(&self) -> i32 {
        let (mon_w, mon_h) = self.monitor.size();
        let (bar, monitor) = if self.horizontal() {
            (self.bar_window.width(), mon_w)
        } else {
            (self.bar_window.height(), mon_h)
        };
        if bar > 0 { bar } else { monitor }
    }

    /// Chrome between the surface edge and the card on the side the drawer
    /// hugs (where its main-axis margin is anchored).
    fn chrome_main_end(&self) -> i32 {
        if self.horizontal() {
            CARD_CHROME_MAIN_END_HORIZONTAL
        } else {
            CARD_CHROME_MAIN_END_VERTICAL
        }
    }

    /// Chrome between the surface edge and the card on the opposite side.
    fn chrome_main_start(&self) -> i32 {
        if self.horizontal() {
            CARD_CHROME_MAIN_START_HORIZONTAL
        } else {
            CARD_CHROME_MAIN_START_VERTICAL
        }
    }

    /// Layer-shell edge carrying the perpendicular (bar-thickness) margin.
    fn perpendicular_layer_edge(&self) -> LayerEdge {
        match self.edge {
            Edge::Top => LayerEdge::Top,
            Edge::Bottom => LayerEdge::Bottom,
            Edge::Left => LayerEdge::Left,
            Edge::Right => LayerEdge::Right,
        }
    }

    /// Layer-shell edge carrying the main-axis (under-the-chip) margin — the
    /// trailing edge: horizontal bars hug the right, vertical bars the bottom.
    /// The margin is the distance from this edge back to the card.
    fn main_layer_edge(&self) -> LayerEdge {
        if self.horizontal() {
            LayerEdge::Right
        } else {
            LayerEdge::Bottom
        }
    }

    /// Revealer slide direction so the card pulls out of the bar's far edge.
    fn slide(&self) -> gtk::RevealerTransitionType {
        match self.edge {
            Edge::Top => gtk::RevealerTransitionType::SlideDown,
            Edge::Bottom => gtk::RevealerTransitionType::SlideUp,
            Edge::Left => gtk::RevealerTransitionType::SlideRight,
            Edge::Right => gtk::RevealerTransitionType::SlideLeft,
        }
    }

    /// Alignment that pins the card against the bar so it slides out of the
    /// bar's far edge rather than floating mid-surface.
    fn perpendicular_align(&self) -> gtk::Align {
        match self.edge {
            Edge::Top | Edge::Left => gtk::Align::Start,
            Edge::Bottom | Edge::Right => gtk::Align::End,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Page {
    Media,
    Network,
    Vpn,
    Connections,
    Bluetooth,
    /// The combined (and multicolumn) Stats page. Chips open this in the
    /// `combined`/`multicolumn` layouts; `build_page` picks `panel_stats` vs
    /// `panel_stats_multicolumn` off [`crate::panels::stats::stats_layout`].
    Stats,
    /// The five per-resource Stats pages (#307's split, restored in #508
    /// alongside `Stats`). Only reached in the `split` layout: the resource
    /// chips target their own variant instead of `Stats`, and the plugin wire
    /// `Stats` page maps to `StatsCpu`. Inert in the other two layouts.
    StatsCpu,
    StatsMemory,
    StatsGpu,
    StatsDisks,
    StatsServices,
    Audio,
    Power,
    PowerMenu,
    Notifications,
    Appearance,
    Displays,
    Clipboard,
    Calendar,
    /// The read-only workspace-stacks page (#1071 phase 1): one column per
    /// monitor, a card per *named* niri workspace. A unit variant like every
    /// other, deliberately — #1071 §5 settles that the edit sub-page phase 4
    /// adds rides `Active::Plugin`'s keyed shape rather than a
    /// payload-carrying `Page`, so this enum stays `Copy` at its ~60 by-value
    /// call sites.
    Workspaces,
    Settings,
}

impl Page {
    /// Pages whose content is backed by the `netconn` service (the active-
    /// connections list / counters). Used to gate netconn's always-on `ss`
    /// poller on whether one of these is actually visible (#50): the
    /// Connections drill-down page and the Network panel (which shows a
    /// netconn-derived "N sockets" subtitle + live group).
    fn uses_netconn(self) -> bool {
        matches!(self, Self::Connections | Self::Network)
    }

    /// Pages whose content is backed by the `app_usage` service (the
    /// most-expensive-apps top-N CPU/RAM lists). Used to gate `app_usage`'s
    /// always-on `/proc` poller on whether one of these is actually visible
    /// (#50, item 5 of #42). The combined/multicolumn Stats page carries the
    /// CPU and Memory cards' top-apps expanders; in the `split` layout (#508)
    /// those expanders live on the per-resource `StatsCpu` / `StatsMemory`
    /// pages instead. Listing all three keeps the gate correct in every layout
    /// (only the layout's actual pages are ever registered/visible, so the
    /// unused variants never match at runtime).
    fn uses_app_usage(self) -> bool {
        matches!(self, Self::Stats | Self::StatsCpu | Self::StatsMemory)
    }

    /// Pages whose content is backed by the `mpris` service's position
    /// poller (the seek bar's `position_us`, sampled at 4 Hz while a player
    /// is Playing). Used to gate that poller on whether the Media panel is
    /// actually visible (#228): it's the only consumer of `position_us`
    /// (`panels/media.rs`'s position label + seek fraction).
    fn uses_mpris_position(self) -> bool {
        matches!(self, Self::Media)
    }

    /// Pages that draw `upower`'s battery history (#1662): the Power page's
    /// charge and discharge graphs, its only consumer. Used to gate the
    /// history poll, so `UPower`'s `GetHistory` is read only while someone can
    /// see the graphs.
    fn uses_battery_history(self) -> bool {
        matches!(self, Self::Power)
    }

    /// Every drawer page. The single source for reverse lookups
    /// ([`Page::from_stack_name`]); the string mapping still lives only in
    /// [`Page::stack_name`], so a page's token is defined in exactly one place.
    /// `pub(crate)` so a per-page rule elsewhere (`overlays::osd`'s) can be
    /// tested against every page, not a hand-picked few.
    pub(crate) const ALL: [Self; 21] = [
        Self::Media,
        Self::Network,
        Self::Vpn,
        Self::Connections,
        Self::Bluetooth,
        Self::Stats,
        Self::StatsCpu,
        Self::StatsMemory,
        Self::StatsGpu,
        Self::StatsDisks,
        Self::StatsServices,
        Self::Audio,
        Self::Power,
        Self::PowerMenu,
        Self::Notifications,
        Self::Appearance,
        Self::Displays,
        Self::Clipboard,
        Self::Calendar,
        Self::Workspaces,
        Self::Settings,
    ];

    fn stack_name(self) -> &'static str {
        match self {
            Self::Media => "media",
            Self::Network => "network",
            Self::Vpn => "vpn",
            Self::Connections => "connections",
            Self::Bluetooth => "bluetooth",
            Self::Stats => "stats",
            Self::StatsCpu => "stats-cpu",
            Self::StatsMemory => "stats-memory",
            Self::StatsGpu => "stats-gpu",
            Self::StatsDisks => "stats-disks",
            Self::StatsServices => "stats-services",
            Self::Audio => "audio",
            Self::Power => "power",
            Self::PowerMenu => "power-menu",
            Self::Notifications => "notifications",
            Self::Appearance => "appearance",
            Self::Displays => "displays",
            Self::Clipboard => "clipboard",
            Self::Calendar => "calendar",
            Self::Workspaces => "workspaces",
            Self::Settings => "settings",
        }
    }

    /// Reverse of `Page::stack_name`: resolve a `Page` from its stable
    /// stack-name token (e.g. `"power-menu"`). The command surface's
    /// `open-page` `GAction` uses this to turn a niri keybind's string argument
    /// into a `Page`. Returns `None` for an unknown token.
    #[must_use]
    pub fn from_stack_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.stack_name() == name)
    }
}

/// The fixed stack-child name of the per-monitor plugin drawer page (#349 PR2).
/// The `__` prefix keeps it out of the [`Page::stack_name`] keyspace (which
/// `stack_names_are_unique_and_nonempty` guards for `Page` only), so it can never
/// collide with a built-in page token.
const PLUGIN_STACK_CHILD: &str = "__plugin";

/// The fixed stack-child name of the Workspaces **Edit** sub-page (#1071 §5,
/// phase 4). Same `__` prefix, same reason, same shape as
/// [`PLUGIN_STACK_CHILD`]: `Page` is `Copy` with unit variants only at ~60
/// by-value call sites, so a sub-page keyed by *which card* cannot be one.
const WORKSPACE_EDIT_STACK_CHILD: &str = "__workspace-edit";

/// What a drawer is currently showing: a built-in [`Page`], or a plugin's own
/// panel (keyed by plugin id). Keeps `Page` `Copy` and untouched (#349 PR2) — the
/// plugin concept lives only here, not in the 19-variant `Page` enum the shell's
/// ~60 call sites pass by value. A plugin panel drives none of the
/// netconn/stats/media pollers, so those gates match only `Builtin`.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Active {
    Builtin(Page),
    Plugin(String),
    /// The Workspaces page's Edit sub-page, keyed by which card it is editing
    /// (#1071 §5, phase 4) — a stack name, or `#<workspace id>` for an
    /// ephemeral card. Exactly the shape [`Active::Plugin`] already has, and for
    /// exactly the same reason: a payload-carrying `Page` variant would make
    /// `Page` neither `Copy` nor unit-only.
    ///
    /// The key is bookkeeping only: which card's form is on screen is published
    /// by `panels::workspace_edit::open`, because the form needs a whole `Draft`
    /// and not a name (see that module's doc).
    WorkspaceEdit(String),
}

impl Active {
    /// The stack-child name to make visible for this active target: the page's
    /// own token for a built-in, or the single fixed plugin-child name for any
    /// plugin panel (there is one plugin child per drawer; the active selection
    /// picks which plugin's tree it shows — see `plugins::plugin_panel_slot`).
    fn stack_name(&self) -> &str {
        match self {
            Self::Builtin(p) => p.stack_name(),
            Self::Plugin(_) => PLUGIN_STACK_CHILD,
            Self::WorkspaceEdit(_) => WORKSPACE_EDIT_STACK_CHILD,
        }
    }

    /// The built-in page this target shows, if any — `None` for a plugin panel.
    /// Used by the poller gates (which only built-in pages drive) and the
    /// same-page retract compare in [`toggle`].
    fn builtin(&self) -> Option<Page> {
        match self {
            Self::Builtin(p) => Some(*p),
            Self::Plugin(_) | Self::WorkspaceEdit(_) => None,
        }
    }
}

/// Per-monitor drawer handle. Internally owns a single fullscreen layer-shell
/// window (a transparent click-catching background plus the card overlaid on
/// top — one surface, no cross-surface restacking for niri to mishandle, #109)
/// and a `GtkRevealer` that slides the card out of the bar's far edge
/// (direction chosen per `BarGeometry`).
struct ModalPanel {
    window: gtk::Window,
    revealer: gtk::Revealer,
    stack: gtk::Stack,
    /// The one `GtkScrolledWindow` the page `stack` is mounted in (#1728), built
    /// by [`build_page_scroller`]. Its `max_content_height` is this monitor's
    /// live [`BarGeometry::available_card_height`], pushed on every show by
    /// [`apply_card_height_cap`], so no page — built-in, plugin or the
    /// Workspaces Edit sub-page — can grow the card past the screen, and a page
    /// that fits never scrolls.
    scroller: gtk::ScrolledWindow,
    /// The target [`ModalPanel::scroller`]'s current offset belongs to: the one
    /// [`set_stack_active`] last showed, kept across a close (unlike
    /// [`ModalPanel::current`]). That function resets the offset only when a
    /// different target comes in, so re-showing the same page keeps the reader's
    /// place (#1728 review, LOW 2).
    scroll_owner: RefCell<Option<Active>>,
    /// The visible `.ts-drawer` card — a `gtk::Overlay` whose custom-drawn
    /// background paints the concave-flare silhouette (#34) behind the page
    /// content. Measured (post-map) for its real allocated size so the *card*,
    /// not the transparent surface, centers under the trigger chip.
    card: gtk::Overlay,
    /// What the drawer is currently showing (a built-in [`Page`] or a plugin
    /// panel), or `None` when closed (#349 PR2 widened this from `Option<Page>`).
    /// Outside tests, written only through [`set_current`], which also
    /// publishes its built-in half to [`ModalPanel::shown_page`].
    current: RefCell<Option<Active>>,
    /// The `.ts-modal` positioner box overlaid on the fullscreen window. It
    /// carries the chrome padding and is aligned to the bar's perp+trailing
    /// corner; its GTK margins (set per-open) place the card the same distance
    /// from the screen edge the old content-sized drawer surface did — so the
    /// centering math is unchanged, only the margin *sink* moved here from the
    /// window. The `revealer` lives inside it.
    positioner: gtk::Box,
    /// The bar this drawer hangs off — its edge/offset/thickness drive the
    /// drawer's anchoring and perpendicular margin.
    geometry: BarGeometry,
    /// The chip the drawer was opened from, or `None` for the chipless entry
    /// points (`open_by_key` / `open_plugin_by_key`), which anchor the card
    /// flush with the bar's trailing edge. See [`TriggerAnchor`].
    anchor: RefCell<Option<TriggerAnchor>>,
    /// The built-in [`Page`] the drawer is showing — `current`'s
    /// [`Active::builtin`], from `show_panel` until the retract animation
    /// finishes — and `None` while it is closed or showing a plugin's page or
    /// the Workspaces Edit sub-page. Consumers (e.g. `overlays::osd`, which
    /// stays quiet only for the control the drawer itself shows) subscribe
    /// through [`drawer_page_signal`]. The bar/drawer seam itself is painted by
    /// the drawer's cairo silhouette, not by CSS.
    shown_page: Mutable<Option<Page>>,
}

/// What the open drawer's card is centered on: the bar chip that opened it,
/// plus the last main-axis center that chip resolved to.
///
/// Holding the **widget**, not just the number, is what makes the card
/// re-centerable (#612). The center from [`trigger_center`] is a point in the
/// *bar surface's* coordinate space (#600), and that space is not stable while
/// the drawer is open: anything that reserves leading main-axis space — the
/// sidebar's `exclusive_zone`, see `overlays::sidebar` — both shifts and
/// narrows the bar, moving every chip inside it. So the recorded number goes
/// stale on a zone change even though the chip never moved on screen, and only
/// a re-measure against the live bar recovers the truth. Weak so a hot-plug
/// that tears the bar down isn't kept alive by a drawer handle; `center` is the
/// last successful measure, used as the fallback if the chip is gone (a bar
/// teardown takes the drawer with it via `close_all`, so that is close to
/// unreachable — but a stale number still beats none).
struct TriggerAnchor {
    /// The chip, weakly. `None` on upgrade → fall back to `center`.
    widget: glib::WeakRef<gtk::Widget>,
    /// Last main-axis center this chip measured to, in the bar surface's
    /// coordinate space. Refreshed by [`live_center`] on every re-measure.
    center: i32,
}

/// Identifies one global "is a matching drawer page visible on any monitor"
/// gate. Add a variant, an arm in [`GateId::matches`] and an entry in
/// [`GateId::ALL`] to gate another poller; [`recompute_gates`] and the named
/// signal accessors below stay one-line each.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GateId {
    /// [`Page::uses_netconn`] (Connections / Network) — gates the netconn
    /// `ss` poller (#50).
    Netconn,
    /// [`Page::uses_app_usage`] (Stats) — gates the `app_usage` `/proc` poller
    /// (#50, item 5 of #42).
    Stats,
    /// [`Page::uses_mpris_position`] (Media) — gates the mpris per-player
    /// `Position` pollers (#228).
    Media,
    /// [`Page::uses_battery_history`] (Power) — gates `upower`'s history poll
    /// (#1662).
    Power,
}

impl GateId {
    /// Every gate, for [`recompute_gates`] to set.
    const ALL: [Self; 4] = [Self::Netconn, Self::Stats, Self::Media, Self::Power];

    fn matches(self, page: Page) -> bool {
        match self {
            GateId::Netconn => page.uses_netconn(),
            GateId::Stats => page.uses_app_usage(),
            GateId::Media => page.uses_mpris_position(),
            GateId::Power => page.uses_battery_history(),
        }
    }
}

thread_local! {
    /// `Rc<ModalPanel>`, not a bare `ModalPanel` (#643): every entry point below
    /// needs a whole `&ModalPanel` to drive a run of GTK calls
    /// (`set_stack_page` / `show_panel` / `set_reveal_child` / `on_page_show`),
    /// and the only way to do that without holding this cell borrowed across all
    /// of it is to clone a handle out first. `close_all` and `install` are the
    /// `borrow_mut()` counterparties that make a held shared borrow a hazard;
    /// a `BorrowMutError` unwinding through a glib callback aborts the process.
    /// Mirrors `overlays::osd`'s `OSDS`.
    ///
    /// A `BTreeMap` rather than a `HashMap`, on `overlays::dialog`'s (#1361)
    /// and `overlays::notifications`' (#1535) precedent: [`open_on_focused`]
    /// and [`open_plugin_on_focused`] fall back to the **first** drawer when
    /// niri's focused output is unknown, and on two monitors hash order made
    /// that an arbitrary screen, free to differ from one keybind to the next.
    /// Sorted, it is the same connector every time, and the same one the
    /// dialog and the toasts fall back to.
    static PANELS: RefCell<BTreeMap<String, Rc<ModalPanel>>> =
        const { RefCell::new(BTreeMap::new()) };
    /// Per-connector "which built-in page is the drawer showing" state
    /// ([`ModalPanel::shown_page`]), decoupled from `ModalPanel` lifetime so
    /// subscribers (the OSD) can wire up before `install` runs and survive bar
    /// rebuilds on hot-plug.
    static DRAWER_PAGE: RefCell<HashMap<String, Mutable<Option<Page>>>> =
        RefCell::new(HashMap::new());
    /// One [`GateId`] gate per poller-parking consumer, `true` while some
    /// monitor's drawer is currently showing a page matching that gate's
    /// [`GateId::matches`] predicate. Global (not per-monitor) because each
    /// backing service is a single global poller; recomputed by
    /// [`recompute_gates`] on every page show/swap/retract. Was three
    /// hand-rolled `NETCONN_VISIBLE`/`STATS_VISIBLE`/`MEDIA_VISIBLE`
    /// `Mutable`s + one `recompute_*_visible` fn apiece before #443 — see
    /// #228's PR body for the original follow-up note.
    static GATES: GateRegistry<GateId> = GateRegistry::new();
}

/// Recompute every [`GateId`] gate from the live panel set. Called after
/// every transition that changes a panel's `current` page (open, in-place
/// page swap, deep-link switch, retract-finish). Each gate's `set` is a
/// no-op-free notify so we recompute unconditionally and let it dedupe.
///
/// Since #1427 it also tells the plugin host whether any drawer is showing a
/// plugin page — the gate on the drawer's plugin selection that the
/// page-visibility push needs, for the reason [`any_shows_a_plugin_page`]
/// gives. Same call sites, same "after every transition" contract, so the two
/// cannot disagree about what a drawer shows.
fn recompute_gates() {
    let currents: Vec<Option<Active>> = PANELS.with(|panels| {
        panels
            .borrow()
            .values()
            .map(|p| p.current.borrow().clone())
            .collect()
    });
    let pages: Vec<Page> = currents
        .iter()
        .filter_map(|c| c.as_ref().and_then(Active::builtin))
        .collect();
    GATES.with(|gates| {
        for id in GateId::ALL {
            gates.set(id, pages.iter().copied().any(|p| id.matches(p)));
        }
    });
    // Guarded like `overlays::dialog`'s departure path: a drawer test can drive
    // these transitions without the plugin host's handles installed, and the
    // setter `.expect()`s them.
    if crate::plugins::host_is_live() {
        crate::plugins::set_drawer_panel_shown(any_shows_a_plugin_page(
            currents.iter().map(Option::as_ref),
        ));
    }
}

/// Whether any drawer is showing a plugin's page (#1427) — the OR over every
/// monitor's drawer.
///
/// The plugin host needs this *next to* the drawer's plugin selection
/// (`plugins::set_active_panel`), because that selection is not cleared when a
/// drawer switches from a plugin page to a built-in one (the swap arm of
/// [`toggle_panel`], [`switch_active`], a plugin's `OpenPage(<built-in>)`), and
/// a drawer closed after such a switch leaves it set for good:
/// `wire_retract_finish` clears it only when the page it closes is a plugin
/// one. Read alone, the selection would keep telling a plugin its page is on
/// screen after it left. Pure, so the per-monitor OR is testable without a
/// display.
fn any_shows_a_plugin_page<'a>(currents: impl IntoIterator<Item = Option<&'a Active>>) -> bool {
    currents
        .into_iter()
        .any(|current| matches!(current, Some(Active::Plugin(_))))
}

/// Signal that emits `true` while a netconn-backed drawer page
/// (`Page::uses_netconn`: Connections / Network) is visible on any monitor.
/// Wired in `main.rs` to `netconn::set_active` so the always-on `ss` poller
/// parks when those panels are hidden (#50).
pub fn netconn_visible_signal() -> impl Signal<Item = bool> + 'static {
    GATES.with(|gates| gates.mutable(GateId::Netconn)).signal()
}

/// Signal that emits `true` while the Stats drawer page
/// (`Page::uses_app_usage`) is visible on any monitor. Wired in `main.rs` to
/// `app_usage::set_active` so the always-on `/proc` poller parks when that panel
/// is hidden (#50, item 5 of #42).
pub fn stats_visible_signal() -> impl Signal<Item = bool> + 'static {
    GATES.with(|gates| gates.mutable(GateId::Stats)).signal()
}

/// Signal that emits `true` while the Media drawer page
/// (`Page::uses_mpris_position`) is visible on any monitor. Wired in
/// `main.rs` to `mpris::set_active` so the always-on per-player `Position`
/// pollers park when that panel is hidden (#228).
pub fn media_visible_signal() -> impl Signal<Item = bool> + 'static {
    GATES.with(|gates| gates.mutable(GateId::Media)).signal()
}

/// Signal that emits `true` while the Power drawer page
/// (`Page::uses_battery_history`) is visible on any monitor. Wired in
/// `main.rs` to `upower::set_history_active` so `UPower`'s battery history is
/// read only while its graphs are on screen (#1662).
pub fn power_visible_signal() -> impl Signal<Item = bool> + 'static {
    GATES.with(|gates| gates.mutable(GateId::Power)).signal()
}

/// Where each drawer-page gate's answer goes. One callback per gated service
/// poller, so [`install_page_gates`] can be driven in a test with recording
/// sinks while `main` hands it the real service setters.
pub struct PageGateSinks {
    /// `netconn::set_active` — the `ss` poller (#50).
    pub netconn: Box<dyn FnMut(bool)>,
    /// `app_usage::set_active` — the `/proc` walk (#50, item 5 of #42).
    pub app_usage: Box<dyn FnMut(bool)>,
    /// `upower::set_history_active` — the battery history reads (#1662).
    pub battery_history: Box<dyn FnMut(bool)>,
    /// `mpris::set_active` — the per-player `Position` pollers (#228, #840).
    pub mpris: Box<dyn FnMut(bool)>,
}

/// Wire each drawer-page gate signal to its sink, on the GTK main context.
///
/// Each signal is global (true iff a consuming page is visible on *any*
/// monitor) and survives bar rebuilds, so one subscription apiece suffices.
/// The mpris gate is the **OR** of two sources, folded into one value with one
/// writer (`set_active` takes a plain bool, so two subscriptions would clobber
/// each other): the Media drawer page's seek bar (#228) and an open sidebar,
/// where the audio widget plugin renders the position (#840). Park only once
/// every consumer is gone; a third consumer is another arm here, never another
/// subscription. Each sink sees its signal's current value at once.
pub fn install_page_gates(sinks: PageGateSinks) {
    use hytte::futures_signals::map_ref;
    use hytte::futures_signals::signal::SignalExt;

    let PageGateSinks {
        mut netconn,
        mut app_usage,
        mut battery_history,
        mut mpris,
    } = sinks;
    let context = glib::MainContext::default();
    context.spawn_local(netconn_visible_signal().for_each(move |visible| {
        netconn(visible);
        std::future::ready(())
    }));
    context.spawn_local(stats_visible_signal().for_each(move |visible| {
        app_usage(visible);
        std::future::ready(())
    }));
    context.spawn_local(power_visible_signal().for_each(move |visible| {
        battery_history(visible);
        std::future::ready(())
    }));
    context.spawn_local(
        map_ref! {
            let media = media_visible_signal(),
            let sidebar = crate::plugins::slot_visible_signal() =>
            *media || *sidebar
        }
        .dedupe()
        .for_each(move |active| {
            mpris(active);
            std::future::ready(())
        }),
    );
}
fn drawer_page_state(key: &str) -> Mutable<Option<Page>> {
    DRAWER_PAGE.with(|map| {
        map.borrow_mut()
            .entry(key.to_string())
            .or_insert_with(|| Mutable::new(None))
            .clone()
    })
}

/// Record what `panel` shows now — `None` once it has closed — and publish its
/// built-in half to [`ModalPanel::shown_page`]. Every production write of
/// [`ModalPanel::current`] goes through here, so the page the OSD reads cannot
/// fall behind a swap the drawer made in place.
///
/// The `current` borrow ends with its own statement, before `set_neq` wakes
/// any subscriber (#643's rule: nothing that can notify runs under a live
/// borrow). `set_neq`, so a swap between two non-built-in targets — or a
/// re-show of the same page — is no tick at all.
fn set_current(panel: &ModalPanel, active: Option<Active>) {
    let page = active.as_ref().and_then(Active::builtin);
    *panel.current.borrow_mut() = active;
    panel.shown_page.set_neq(page);
}

/// Whether `panel`'s drawer is **open**: showing something *and* revealed.
///
/// `current` alone is not that. `set_reveal_child(false)` starts the ~180 ms
/// retract, and `current` is cleared only when it finishes
/// (`wire_retract_finish`), so for the whole slide-out a closing drawer still
/// names the page it is taking away. [`toggle_panel`] and
/// [`reshow_plugin_if_open`] already read it this way (#1513); this is that
/// rule as the one predicate every "is this drawer open" site uses, so a
/// closing drawer is never swapped into (`switch_active`,
/// `switch_to_workspace_edit`) or re-centred mid-slide
/// (`wire_recenter_on_bar_geometry`).
///
/// [`recompute_gates`] deliberately keeps reading `current`: the page's
/// pollers keep feeding it while it is still sliding out, and the gates
/// settle when `wire_retract_finish` recomputes them.
fn is_open(panel: &ModalPanel) -> bool {
    panel.revealer.reveals_child() && panel.current.borrow().is_some()
}

/// Every mounted drawer, as owned handles with the [`PANELS`] borrow already
/// released. The read half of the #643 sweep for this module: every caller that
/// drives GTK over the panel set takes this snapshot instead of iterating
/// `panels.borrow().values()` across those calls, so no GTK emission can ever
/// find `PANELS` borrowed. Cloning an `Rc` per drawer is a refcount bump.
fn live_panels() -> Vec<Rc<ModalPanel>> {
    PANELS.with(|panels| panels.borrow().values().map(Rc::clone).collect())
}

/// One mounted drawer by connector key, as an owned handle with the [`PANELS`]
/// borrow already released. Single-key counterpart to [`live_panels`].
fn live_panel(key: &str) -> Option<Rc<ModalPanel>> {
    PANELS.with(|panels| panels.borrow().get(key).map(Rc::clone))
}

/// Build the drawer for one monitor and mount it as a layer-shell window.
///
/// `bar` is the bar this drawer hangs off; its `edge` and `offset` (the
/// bar's own margin on that edge) are plumbed through so the drawer anchors
/// to the bar's *actual* edge with a perpendicular margin derived from the
/// bar's real offset + measured thickness. Must be called after the bar is
/// built so the bar window exists to be measured at open time.
pub fn install(monitor: &Monitor, bar: &BarHandle, edge: Edge, offset: i32) {
    let key = monitor_key(monitor);
    let geometry = BarGeometry {
        edge,
        offset,
        monitor: monitor.clone(),
        bar_window: bar.window().clone(),
    };

    // One fullscreen `Layer::Top` surface (#109): an `Overlay` whose MAIN child
    // is a transparent click-catcher box and whose OVERLAY child is the
    // positioner carrying the card. Z-order is handled INSIDE GTK (overlay
    // children paint above the main child), so there's no cross-surface
    // restacking within `Layer::Top` for niri to mishandle — the previous
    // two-surface design (separate catcher + drawer windows) relied on niri
    // honoring present-order restacking within a layer, which it does not, so
    // outside clicks never reached the catcher's gesture.
    let window = build_drawer_window(monitor, &key, &geometry);
    wire_escape(&window, key.clone());

    let revealer = build_revealer(&geometry);
    let stack = build_pages_stack();
    let (card, scroller) = build_drawer_card(&geometry, &stack);
    revealer.set_child(Some(&card));

    // Transparent click-catching background: any press retracts the drawer.
    let catcher_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    catcher_box.add_css_class("ts-modal-catcher");
    catcher_box.set_hexpand(true);
    catcher_box.set_vexpand(true);
    let catcher_gesture = gtk::GestureClick::new();
    catcher_gesture.set_button(0);
    let catcher_key = key.clone();
    catcher_gesture.connect_pressed(move |_, _, _, _| {
        retract_by_key(&catcher_key);
    });
    catcher_box.add_controller(catcher_gesture);

    // Positioner: the `.ts-modal` chrome-bearing box, aligned to the bar's
    // perpendicular + trailing-main corner. Because the overlay is fullscreen,
    // a GTK margin on this box (with the trailing-edge alignment) lands the
    // card the same distance from the screen edge the old layer-shell
    // `set_margin` did — so the centering math is byte-identical (only the
    // margin sink moved window → positioner). Holds the revealer → card.
    let positioner = build_positioner(&geometry);
    positioner.append(&revealer);

    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&catcher_box));
    overlay.add_overlay(&positioner);
    window.set_child(Some(&overlay));

    wire_retract_finish(&revealer, key.clone());
    wire_recenter_on_map(&window, key.clone());
    wire_recenter_on_bar_geometry(&geometry.bar_window, key.clone());

    window.set_visible(false);

    // `insert` returns the previous `ModalPanel` for this key, if any. As a
    // bare statement, `panels.borrow_mut().insert(...);` would drop that
    // returned value as a temporary of the *same* statement as the
    // `borrow_mut()` RefMut — and statement temporaries drop in reverse
    // creation order, so the old `ModalPanel` (and its `gtk::Window`) would
    // be dropped *before* the RefMut, i.e. while `PANELS` is still borrowed
    // (#631). Wrapping in `drop(...)` moves that drop to after `with`
    // returns, once the borrow has already ended. Reachable only if
    // `install` ran twice for one key without an intervening `close_all`,
    // which `main.rs` currently prevents — weakest of the sweep, kept for
    // the same reason as the others.
    drop(PANELS.with(|panels| {
        panels.borrow_mut().insert(
            key.clone(),
            Rc::new(ModalPanel {
                window,
                revealer,
                stack,
                scroller,
                scroll_owner: RefCell::new(None),
                card,
                current: RefCell::new(None),
                positioner,
                geometry,
                anchor: RefCell::new(None),
                shown_page: drawer_page_state(&key),
            }),
        )
    }));
}

/// The single fullscreen drawer surface (#109): anchored to all four screen
/// edges so the inner `Overlay` fills the screen, holding both the transparent
/// click-catcher and the card. Transparent (`.ts-modal-catcher`, not
/// `.ts-modal` — the chrome padding lives on the positioner inside). Ignores
/// other layer-shell exclusive zones (`exclusive_zone(-1)`) so the positioner's
/// perpendicular margin is measured from the true screen edge — the bar's own
/// exclusive reservation would otherwise stack with our margin and push the
/// drawer off the bar. Card positioning is done with GTK margins on the
/// positioner box (set live in `show_panel`), since this surface no longer
/// moves.
fn build_drawer_window(monitor: &Monitor, key: &str, _geometry: &BarGeometry) -> gtk::Window {
    let window = layer_window(monitor)
        .layer(Layer::Top)
        .anchor(Anchor::Top)
        .anchor(Anchor::Bottom)
        .anchor(Anchor::Left)
        .anchor(Anchor::Right)
        .exclusive(false)
        .keyboard_mode(KeyboardMode::OnDemand)
        .namespace(format!("hytte-modal-{key}"))
        .build();
    window.add_css_class("ts-modal-catcher");
    window.set_exclusive_zone(-1);
    window
}

/// Build the `.ts-modal` positioner box overlaid on the fullscreen window.
/// It carries the chrome padding and is aligned to the bar's perpendicular +
/// *trailing*-main corner so a GTK margin places the card the same distance
/// from the screen edge the old content-sized drawer surface did. The main-axis
/// floor (was on the drawer window) lives here now: `AdwClamp` inside each page
/// caps width at 680; the 360 floor keeps sparse pages from collapsing. Scaled
/// with the font (#114) so the floor grows consistently with the cap. The
/// `revealer` is appended into it by the caller.
fn build_positioner(geometry: &BarGeometry) -> gtk::Box {
    let positioner = gtk::Box::new(gtk::Orientation::Vertical, 0);
    positioner.add_css_class("ts-modal");
    let floor = scale(360);
    if geometry.horizontal() {
        // Horizontal bar: hug the trailing (right) main edge, align
        // perpendicularly to the bar's near/far side.
        positioner.set_halign(gtk::Align::End);
        positioner.set_valign(geometry.perpendicular_align());
        positioner.set_size_request(floor, -1);
    } else {
        // Vertical bar: hug the trailing (bottom) main edge.
        positioner.set_valign(gtk::Align::End);
        positioner.set_halign(geometry.perpendicular_align());
        positioner.set_size_request(-1, floor);
    }
    positioner
}

fn wire_escape(window: &gtk::Window, key: String) {
    let key_ctrl = gtk::EventControllerKey::new();
    key_ctrl.connect_key_pressed(move |_, k, _, _| {
        if k == gdk::Key::Escape {
            retract_by_key(&key);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(key_ctrl);
}

/// Revealer pinned against the bar so the card pulls out of the bar's far
/// edge rather than floating mid-surface. Slide direction + alignment match
/// the bar's edge (`SlideDown`/`Start` for a top bar, `SlideUp`/`End` for a
/// bottom bar, and the left/right cases). Size animates on page swaps.
fn build_revealer(geometry: &BarGeometry) -> gtk::Revealer {
    let revealer = gtk::Revealer::new();
    revealer.set_transition_type(geometry.slide());
    revealer.set_transition_duration(180);
    revealer.set_reveal_child(false);
    if geometry.horizontal() {
        revealer.set_valign(geometry.perpendicular_align());
        revealer.set_vexpand(false);
    } else {
        revealer.set_halign(geometry.perpendicular_align());
        revealer.set_hexpand(false);
    }
    revealer
}

/// Build the drawer card: a custom-drawn silhouette that grows out of the bar
/// with a concave flare at its top corners (#34), with the page content
/// overlaid on top. Mounts `stack` inside the card through
/// [`build_page_scroller`] and returns the `gtk::Overlay` (the measured
/// "card") and that scroller.
///
/// The scroller is mounted **here**, not by the caller, so the one function
/// `install` and the display tests both build the card from is also the one
/// that decides the pages sit in a scroller (#1728). Before that the caller
/// appended the stack to the content box directly, with nothing between the
/// page and the screen edge, and a page taller than the monitor — Network
/// with a container fleet's worth of interfaces — ran off the bottom with no
/// way to reach what was below.
///
/// Why custom-draw and not CSS: the flare is a *concave* curve (the corners
/// sweep outward to meet the bar). CSS `border-radius` only rounds corners
/// *inward* (convex), so the shape is painted in cairo here — mirroring the
/// [`crate::overlays::frame`] precedent. The content box is inset by
/// `DRAWER_FLARE_RADIUS` (its start/end margin) so the wings extend beyond it,
/// up to the bar; the overlay is measured from that content so the drawn
/// background tracks the page's natural size.
fn build_drawer_card(
    geometry: &BarGeometry,
    stack: &gtk::Stack,
) -> (gtk::Overlay, gtk::ScrolledWindow) {
    let card = gtk::Overlay::new();
    card.add_css_class("ts-drawer");
    if geometry.horizontal() {
        card.set_valign(geometry.perpendicular_align());
        card.set_vexpand(false);
    } else {
        card.set_halign(geometry.perpendicular_align());
        card.set_hexpand(false);
    }

    // No hexpand/vexpand: a gtk::Overlay always allocates its main child the
    // overlay's full size, so the DrawingArea fills the card regardless —
    // and setting expand here would propagate up and inflate the card past
    // its natural width, shifting it off-centre (#44). The `.ts-drawer-bg`
    // class carries `color: @shell_background` so the draw func can read the
    // fill color via `color()` — fixed to the always-dark shell surface color
    // so the drawer matches the bar regardless of the system theme (#90).
    let bg = gtk::DrawingArea::new();
    bg.add_css_class("ts-drawer-bg");
    bg.set_draw_func(|area, cr: &gtk::cairo::Context, width: i32, height: i32| {
        draw_drawer_silhouette(cr, f64::from(width), f64::from(height), area.color());
    });
    card.set_child(Some(&bg));

    // Repaint when the system light/dark preference flips.  The fill color
    // (`@shell_background`) is fixed and not theme-derived, so this is
    // technically a no-op, but retained as a cheap safety net in case the
    // variable is ever tied back to an Adwaita token.
    let bg_weak = bg.downgrade();
    adw::StyleManager::default().connect_dark_notify(move |_| {
        if let Some(bg) = bg_weak.upgrade() {
            bg.queue_draw();
        }
    });

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("ts-drawer-content");
    content.set_margin_start(DRAWER_FLARE_RADIUS);
    content.set_margin_end(DRAWER_FLARE_RADIUS);
    let scroller = build_page_scroller(stack);
    content.append(&scroller);
    card.add_overlay(&content);
    // Size the overlay (and thus the drawn background) to the content + its
    // flare-inset margins, not the zero-natural-size DrawingArea.
    card.set_measure_overlay(&content, true);

    (card, scroller)
}

/// The `GtkScrolledWindow` every drawer page is shown in (#1728): it bounds
/// the card at the screen, and scrolls only what would otherwise run off it.
///
/// "Bounds" comes from [`apply_card_height_cap`], which sets
/// `max_content_height` to the monitor's live
/// [`BarGeometry::available_card_height`] on every show. Everything else here
/// is about a page that **fits** measuring exactly what it measured when the
/// stack sat in the card bare — #701's "scrolling sucks, UX-wise" rule: the
/// scrollbar appears only where the content used to be unreachable.
///
/// * `vscrollbar_policy = Automatic` is the fix. It decouples the scroller's
///   vertical *minimum* from the page's (GTK floors it at the scrollbar's own
///   minimum instead), so a page taller than the cap is allocated the cap and
///   scrolls, where the bare stack demanded its whole minimum height and the
///   fullscreen surface clipped the rest.
/// * `hscrollbar_policy = Never` passes the page's minimum width straight
///   through, so a page is never squeezed below what it needs — and, as of
///   GTK 4.24 (`gtk_scrolled_window_measure`), it is also what lets the
///   scroller hand its *width* down when it is measured for height. Without
///   it the page would be measured at `for_size = -1`, and a wrapping label
///   would report its height for some other width than the one it gets.
/// * `propagate_natural_width`/`propagate_natural_height` report the page's
///   natural size as the scroller's, so a short page sizes the card exactly as
///   before: without them a `GtkScrolledWindow` reports its child's minimum
///   width and no height at all.
/// * `overlay_scrolling` draws the scrollbar as an indicator over the page
///   rather than a gutter beside it, so a page that grows past the screen does
///   not also jump narrower by a scrollbar's width. GTK's default, stated
///   because it is part of this surface's contract — the sidebar's
///   `build_scroller` (#965) makes the same call.
///
/// The page-level scrollers some pages keep *inside* the card (Wi-Fi's 240,
/// Connections' 480, Notifications', the Workspaces columns and its Edit
/// form) are lists within a card, not page bounds, and are untouched by this.
fn build_page_scroller(stack: &gtk::Stack) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .overlay_scrolling(true)
        .child(stack)
        .build()
}

/// Paint the drawer card silhouette into `cr` for a `w`×`h` allocation: a card
/// flush to the bar along its top edge, its two top corners flaring *outward*
/// (concave, `DRAWER_FLARE_RADIUS`) to meet the bar, and ordinary convex
/// (`DRAWER_CORNER_RADIUS`) bottom corners. Mirrors the cairo approach in
/// [`crate::overlays::frame`].
///
/// `base` is read from the drawing area's `.ts-drawer-bg` CSS `color`, which
/// is `@shell_background` — a fixed dark color that matches the bar and the
/// sidebar (fixes the light-mode regression from #44 where `@window_bg_color`
/// painted the drawer near-white). The fill is a flat `@shell_background`,
/// matching `.ts-sidebar` exactly (#106 — removed the 0.82× top-darkening
/// gradient that made the drawer's top edge read darker than the bar).
fn draw_drawer_silhouette(cr: &gtk::cairo::Context, w: f64, h: f64, base: gdk::RGBA) {
    use std::f64::consts::{FRAC_PI_2, PI};

    let rf = f64::from(DRAWER_FLARE_RADIUS);
    let rc = DRAWER_CORNER_RADIUS;
    // Degenerate allocation (pre-map / collapsed) — nothing sensible to draw.
    if w <= 2.0 * rf || h <= rf + rc {
        return;
    }

    // Outline, clockwise from the top-left wing tip. The top edge runs flush
    // along the bar's bottom; the two top corners curve outward (`arc_negative`)
    // up into the bar; the bottom two are ordinary convex corners (`arc`).
    cr.new_path();
    cr.move_to(0.0, 0.0);
    cr.line_to(w, 0.0);
    cr.arc_negative(w, rf, rf, -FRAC_PI_2, -PI); // top-right concave flare
    cr.line_to(w - rf, h - rc);
    cr.arc(w - rf - rc, h - rc, rc, 0.0, FRAC_PI_2); // bottom-right convex
    cr.line_to(rf + rc, h);
    cr.arc(rf + rc, h - rc, rc, FRAC_PI_2, PI); // bottom-left convex
    cr.line_to(rf, rf);
    cr.arc_negative(0.0, rf, rf, 0.0, -FRAC_PI_2); // top-left concave flare
    cr.close_path();

    // Fill: flat `@shell_background` so the drawer matches the sidebar
    // (`.ts-sidebar`, flat `@shell_background`) and the bar's base color.
    // Previously a vertical gradient darkened the top to 0.82×, making the
    // top edge — flush against the bar — read noticeably darker (#106).
    let base_rgb = [
        f64::from(base.red()),
        f64::from(base.green()),
        f64::from(base.blue()),
    ];
    cr.set_source_rgba(base_rgb[0], base_rgb[1], base_rgb[2], 1.0);
    if let Err(e) = cr.fill_preserve() {
        tracing::warn!(error = %e, "drawer: cairo fill failed");
        return;
    }

    // Faint hairline edge (was `border: 1px solid @borders`): white at 8% alpha.
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.08);
    cr.set_line_width(1.0);
    if let Err(e) = cr.stroke() {
        tracing::warn!(error = %e, "drawer: cairo stroke failed");
    }
}

/// Construct the page widget for `page` — the single registry mapping a `Page`
/// to its panel constructor. The exhaustive `match` (no wildcard arm) is the
/// compile-time guarantee that adding a `Page` variant forces a build arm here,
/// so a new page can never silently skip lazy registration.
///
/// Called by [`ensure_page`] on a page's first activation. Every panel
/// constructor is side-effect-free at build time — `bind*` delivers current
/// signal state on subscribe, and per-page on-show work (clipboard/calendar
/// refresh, notification dismissal) is driven by [`on_page_show`], not
/// construction — so deferring a build to first open loses nothing. This holds
/// for every page, the combined Stats page included: all sparkline history
/// lives in the `sensors` service (the scalar `*_history()` rings plus the per-core
/// `cpu_per_core_history()` / `cpu_freq_per_core_history()`), so a lazily-built
/// page backfills instantly via `Sparkline::set_samples` /
/// `MultiSparkline::set_frames`. The CPU page's clock aggregate and its two
/// per-core `MultiSparkline`s were the last holdout, hoisted in #338 (#336 had
/// already done Memory/Disks/GPU and the overall CPU-load line); `EAGER_PAGES`
/// is now empty, so this function is only ever reached lazily.
fn build_page(page: Page) -> gtk::Widget {
    use crate::panels;
    use crate::panels::stats::StatsLayout;

    match page {
        Page::Media => panels::panel_media(),
        Page::Network => panels::panel_network(),
        Page::Vpn => panels::panel_vpn(),
        Page::Connections => panels::panel_connections(),
        Page::Bluetooth => panels::panel_bluetooth(),
        // The single Stats page renders combined or multicolumn per the runtime
        // layout (#508); `split` never opens `Page::Stats` (chips target the
        // per-resource variants), so combined is the harmless fallback there.
        Page::Stats => match crate::panels::stats::stats_layout() {
            StatsLayout::Multicolumn => panels::panel_stats_multicolumn(),
            StatsLayout::Combined | StatsLayout::Split => panels::panel_stats(),
        },
        Page::StatsCpu => panels::panel_stats_cpu(),
        Page::StatsMemory => panels::panel_stats_memory(),
        Page::StatsGpu => panels::panel_stats_gpu(),
        Page::StatsDisks => panels::panel_stats_disks(),
        Page::StatsServices => panels::panel_stats_services(),
        Page::Audio => panels::panel_audio(),
        Page::Power => panels::panel_power(),
        Page::PowerMenu => panels::panel_power_menu(),
        Page::Notifications => panels::panel_notifications(),
        Page::Appearance => panels::panel_appearance(),
        Page::Displays => panels::panel_displays(),
        Page::Clipboard => panels::panel_clipboard(),
        Page::Calendar => panels::panel_calendar(),
        Page::Workspaces => panels::panel_workspaces(),
        Page::Settings => panels::panel_settings(),
    }
}

/// Ensure `page`'s widget exists in `stack`, building it on first request
/// (the build-on-first-open hook, #231). [`gtk::Stack::child_by_name`] is the
/// source of truth for "is this page built" — no separate `Page`→widget map to
/// leak or dangle across hot-plug, since a lazily-built child dies with its
/// stack (mirroring how the old eager pages array was consumed into the stack
/// and never held elsewhere). Idempotent.
///
/// Must run *before* any `set_visible_child_name` for `page`, or GTK silently
/// no-ops the switch (warns, shows nothing); [`set_stack_page`] is the single
/// choke point that guarantees it.
fn ensure_page(stack: &gtk::Stack, page: Page) {
    if stack.child_by_name(page.stack_name()).is_none() {
        let widget = build_page(page);
        stack.add_named(&widget, Some(page.stack_name()));
    }
}

/// Switch `panel`'s drawer stack to `active` (a built-in [`Page`] or the plugin
/// panel), building a built-in page on first use. The **single choke point**
/// every visibility-changing path routes through
/// ([`open`]/[`toggle`]/[`switch_active`]/[`show_panel_active`]), so no route can
/// reach `set_visible_child_name` for an unbuilt page. The plugin child is added
/// eagerly in [`build_pages_stack`] and always exists, so it needs no
/// build-on-first-open (#349 PR2).
///
/// Also scrolls the drawer back to its top (#1728) — **when the target
/// changes**, and only then. Every page shares the card's one
/// [`ModalPanel::scroller`], so without the reset a page would open at whatever
/// offset the *previous* page was left scrolled to, down a long Network list,
/// say.
///
/// Many routes come through here for the page that is **already** on screen,
/// though, not only the ones that look like a swap: [`show_panel_active`]
/// re-shows it for `open_by_key`/[`open_on_focused`] (a notification click
/// while Notifications is open, the Bluetooth prompt, a keybind), and
/// [`switch_active`]'s in-place deep link does the same. Resetting on every call
/// threw the reader back to the top on all of those (#1728 review, LOW 2), so
/// the reset is keyed on [`ModalPanel::scroll_owner`] — the target the offset
/// belongs to — rather than on the call. The key is the whole [`Active`], not
/// the stack child's name: every plugin's page shares the one
/// [`PLUGIN_STACK_CHILD`], and every card's Edit form the one
/// [`WORKSPACE_EDIT_STACK_CHILD`], so the name alone would carry one plugin's
/// offset into another's page. Reopening a closed drawer on the page it was
/// last showing keeps that page's place too. The Stats deep link (#516) runs
/// after this on every route and lands its own card either way.
fn set_stack_active(panel: &ModalPanel, active: &Active) {
    match active {
        Active::Builtin(page) => ensure_page(&panel.stack, *page),
        // Both non-`Page` children are added eagerly in `build_pages_stack`, so
        // there is nothing to build on first use.
        Active::Plugin(_) | Active::WorkspaceEdit(_) => {}
    }
    panel.stack.set_visible_child_name(active.stack_name());
    let target_changed = panel.scroll_owner.borrow().as_ref() != Some(active);
    if target_changed {
        *panel.scroll_owner.borrow_mut() = Some(active.clone());
        let vadj = panel.scroller.vadjustment();
        vadj.set_value(vadj.lower());
    }
}

/// Thin built-in wrapper over [`set_stack_active`] — the four historical callers
/// that only ever switch to a `Page` (`switch_active`, `toggle`'s swap + open
/// branches, `show_panel`) keep working unchanged.
fn set_stack_page(panel: &ModalPanel, page: Page) {
    set_stack_active(panel, &Active::Builtin(page));
}

/// Per-active side-effects on show: a built-in page runs its [`on_page_show`]
/// hook; a plugin panel publishes the active selection so every per-monitor
/// plugin drawer child reconciles that plugin's tree (#349 PR2).
///
/// Whatever is shown, the card is first bounded to the screen
/// ([`apply_card_height_cap`], #1728). Every route that shows a page — an
/// open ([`show_panel_active`]), an in-place swap or keep-open re-show
/// ([`toggle_panel`]), a deep link ([`show_page_in_place`]), the Edit sub-page
/// ([`switch_to_workspace_edit`]) and a plugin page re-showing itself
/// ([`reshow_plugin_if_open`]) — comes through here, which is why the cap is
/// pushed here rather than from any one page's arm.
fn on_active_show(panel: &ModalPanel, active: &Active) {
    apply_card_height_cap(panel);
    match active {
        Active::Builtin(page) => on_page_show(panel, *page),
        Active::Plugin(id) => crate::plugins::set_active_panel(Some(id)),
        // The form is already seeded — `panels::workspace_edit::open` publishes
        // the whole `Draft` before the switch, because a name alone would not be
        // enough to rebuild the form (that module's doc says why). The one thing
        // left is the width floor, without which the form sizes to its own
        // minimum (#1108, re-aimed at `EDIT_FORM_WIDTH` by #1220).
        Active::WorkspaceEdit(_) => apply_workspace_edit_width_cap(panel),
    }
}

/// `hhomogeneous`/`vhomogeneous` off so the stack reports the *visible* child's
/// natural size — without this, sparse pages (Calendar, `PowerMenu`) render at
/// the size of the largest mounted page (Stats / Audio). With homogeneous
/// sizing off the stack sizes to whichever child is visible, so pages need not
/// all exist for a stable measure — which is exactly what makes lazy building
/// size-neutral: each page still measures to its own natural size on show.
///
/// No page is built eagerly any more: [`EAGER_PAGES`] is empty. Every page —
/// the CPU stats page included, since #338 hoisted its clock aggregate + the two
/// per-core `MultiSparkline` series into the `sensors` service (joining
/// Memory/Disks/GPU + the overall CPU-load line, hoisted in #336) — builds
/// lazily on first activation via [`ensure_page`]/[`set_stack_page`] and
/// backfills instantly via `Sparkline::set_samples` / `MultiSparkline::set_frames`.
/// This drops the startup cost from `19×N` panels (one full set per monitor) to
/// `0` — the stack starts empty and grows a child per page on first open. Nothing
/// is visible until the drawer first opens, which is itself a `set_stack_page`
/// call, so the first-open page is built then.
///
/// [`EAGER_PAGES`] is the single source for which pages skip the lazy path;
/// `tests::eager_pages_is_empty` tripwires it so a future edit can't silently
/// grow this set without revisiting the reasoning above.
const EAGER_PAGES: [Page; 0] = [];

fn build_pages_stack() -> gtk::Stack {
    let stack = new_pages_stack();

    for page in EAGER_PAGES {
        ensure_page(&stack, page);
    }

    // The one eagerly-added child: the per-monitor plugin drawer page (#349
    // PR2). Harmless — it's an empty region until a plugin panel is active, and
    // with `hhomogeneous`/`vhomogeneous` off it contributes zero size while not
    // visible. It is NOT a `Page` (so it sidesteps `build_page`'s exhaustive
    // match), added once under the fixed `PLUGIN_STACK_CHILD` name and never
    // rebuilt. `plugin_panel_slot()` only needs `PluginHandles` registered,
    // which happens at `App::with(plugins::service())` before any monitor build.
    stack.add_named(
        &crate::plugins::plugin_panel_slot(),
        Some(PLUGIN_STACK_CHILD),
    );
    // The second eagerly-added child, on the same terms (#1071 §5, phase 4): an
    // empty region until a card's Edit publishes a draft, contributing zero size
    // while not visible because `hhomogeneous`/`vhomogeneous` are off. Not a
    // `Page`, so it sidesteps `build_page`'s exhaustive match; added once under
    // the fixed name and never rebuilt.
    stack.add_named(
        &crate::panels::workspace_edit::edit_slot(),
        Some(WORKSPACE_EDIT_STACK_CHILD),
    );
    stack
}

/// The empty page stack with [`build_pages_stack`]'s sizing and transition
/// configuration, before any child is added. Split out so the display tests
/// can mount stand-in pages in a stack that sizes the way the real one does —
/// [`build_pages_stack`]'s two eager children need the plugin host and the
/// Workspaces service registered, which a `#[gtk::test]` has no booted `App`
/// to provide.
fn new_pages_stack() -> gtk::Stack {
    let stack = gtk::Stack::new();
    stack.set_vexpand(false);
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(140);
    stack.set_interpolate_size(true);
    stack.set_hhomogeneous(false);
    stack.set_vhomogeneous(false);
    stack
}

/// When the retract animation finishes, hide the drawer surface and clear the
/// open state for downstream subscribers. The click-catcher is part of the same
/// surface now, so hiding the window hides both.
fn wire_retract_finish(revealer: &gtk::Revealer, key: String) {
    revealer.connect_child_revealed_notify(move |r| {
        if r.is_child_revealed() {
            return;
        }
        // Post-#627, `close_all` drains every entry out of `PANELS` before
        // closing any window, so a synchronous `child-revealed` emission
        // during one of those closes now always lands on the `None` branch
        // (this key is already gone). Benign: `close_all`'s own tail performs
        // everything the `Some` arm below would have — `set_visible(false)`
        // on a window that's being dropped anyway, `*current = None`,
        // `shown_page` back to `None`, and (unconditionally)
        // `set_active_panel(None)` — so doing nothing here just skips
        // redundant work, not a missed teardown.
        //
        // The lookup is a `.cloned()` handle rather than a `Ref` held over the
        // body (#643): `set_visible(false)` is a GTK call, and clearing
        // `shown_page` wakes every drawer-page subscriber — `futures-signals`
        // calls `Waker::wake()` synchronously from `notify`. Both are paths a
        // re-entrant `PANELS` borrow could arrive on.
        let panel = PANELS.with(|panels| panels.borrow().get(&key).map(Rc::clone));
        let closed_plugin_panel = panel.is_some_and(|panel| {
            panel.window.set_visible(false);
            let was_plugin = matches!(&*panel.current.borrow(), Some(Active::Plugin(_)));
            set_current(&panel, None);
            was_plugin
        });
        // Clear the plugin-panel selection only when *this* drawer was the one
        // showing a plugin panel. `active_panel_id` is a single global selection
        // shared by every monitor's plugin child, but drawers are per-monitor and
        // can be open at once — clearing unconditionally would blank a plugin
        // panel still open on another monitor when an unrelated drawer closes
        // here (#349 PR2).
        if closed_plugin_panel {
            crate::plugins::set_active_panel(None);
        }
        recompute_gates();
    });
}

/// Close and remove all drawers (called before rebuilding bars on hot-plug).
///
/// Drains `PANELS` into a local `Vec` and drops the borrow *before* calling
/// `gtk::Window::destroy` on each entry, rather than destroying from inside
/// the `borrow_mut()` (#627). `wire_retract_finish`'s `child-revealed`
/// handler takes its own `borrow()` of the same `RefCell`; if `destroy()`
/// ever triggered that signal synchronously, running it under an active
/// `borrow_mut()` would panic, and a panic unwinding through a glib callback
/// aborts the process. Whether `gtk_window_destroy`/`gtk_revealer_unmap` can
/// emit `notify::child-revealed` synchronously is not verified either way —
/// draining first removes the dependency on that question entirely, which is
/// the point: not holding the borrow is free, so there's no need to resolve
/// it first.
///
/// Uses `destroy()`, not `close()` (#632): a drawer the user never opened on
/// this monitor is still unrealized when a hot-plug tears it down, and
/// `gtk_window_close` is a *request* routed through `close-request` that does
/// not drop GTK's internal toplevel reference — `gtk_window_destroy` is the
/// call documented to do that, and unlike `close()` it can't be vetoed by a
/// future `close-request` handler.
pub fn close_all() {
    let panels: Vec<_> = PANELS.with(|panels| {
        std::mem::take(&mut *panels.borrow_mut())
            .into_values()
            .collect()
    });
    for panel in panels {
        panel.window.destroy();
    }
    reset_drawer_page_states();
    // A monitor teardown that held the open plugin panel must clear the
    // selection too, so the v1 "hot-unplug just closes the plugin page with the
    // drawer" default holds (#349 PR2).
    //
    // This clears the *selection*; it is no longer also the thing that releases
    // the panel's preem renderer instances (#903). It cannot be: the destroys
    // above have already aborted every drawer child's render subscription, and a
    // `Mutable::set` here only wakes a task for the next `glib::MainContext`
    // iteration — reached after this function has returned — so nothing is left
    // to receive the `None`, whichever side of the destroys it is broadcast from.
    // `plugins::region`'s panel child now releases its scope from its own
    // `connect_destroy` instead, which is independent of who is subscribed.
    crate::plugins::set_active_panel(None);
    // No panels left → no netconn/stats page visible; park the pollers.
    recompute_gates();
}

/// The [`DRAWER_PAGE`] half of [`close_all`]: every drawer window is gone, so
/// clear each state to `None`, then drop the entries that can never be reused.
///
/// **Clear (#618).** `close_all` closes the windows but used to leave the
/// `Mutable`s alone, so a monitor whose drawer was open when a hot-plug /
/// kanshi profile switch fired kept reading "open" with no drawer attached.
/// That silently poisoned every subscriber for the rest of the session:
/// `overlays::osd` reads the state as "the drawer already shows this control,
/// the OSD would be redundant" and suppressed volume/mic/brightness feedback
/// on that output. The overlay rebuild didn't rescue it:
/// a fresh `OsdView` starts at `None`, but subscribing to a `Mutable` delivers
/// its current value immediately, so the new view was handed the stale page
/// right back. Written with `set_neq` so the monitors that were already closed
/// — every one of them, in the common case — don't emit a redundant tick.
///
/// **Prune.** `DRAWER_PAGE` is keyed per-monitor and deliberately survives a
/// rebuild for connector-named monitors (so a subscriber wired up before the
/// rebuild — the OSD — keeps working after it). But a connector-less
/// monitor's fallback key is the now-defunct `GdkMonitor` pointer: the next
/// rebuild mints a *different* pointer, so that entry can never be looked up
/// again. Left un-pruned it's a pure leak — one stale `Mutable` per hot-plug
/// cycle for every connector-less monitor.
///
/// Clear runs *before* the prune, and that ordering is load-bearing. #618
/// proposed the reverse — prune, then clear the survivors, to save a wake on
/// entries about to be dropped — but in `futures-signals` 0.3.34 that strands
/// subscribers on the stale page permanently:
///
/// * A signal's `MutableSignalState` holds a strong `Arc` to the shared state,
///   but is **not** counted in `senders` — only live `Mutable` handles are.
///   Dropping the *last* sender notifies with `has_changed = false` and then
///   wipes the waker list, while `poll_change` reads
///   `if is_changed() { … } else if senders == 0 { Poll::Ready(None) }` — a
///   permanent end-of-stream.
/// * `close_all`'s `PANELS` drain has already dropped every
///   `ModalPanel::shown_page` before this runs, so pruning an entry straight
///   off the map — #618's rejected ordering, and the shape this function had
///   before #631 — would drop that key's *only remaining* sender while its
///   value was still `Some`, unrecoverably: a `set_neq` loop afterwards can no
///   longer reach an entry already out of the map, and its wakers are gone
///   regardless. Clearing first latches `changed` before the senders reach
///   zero, so the last poll delivers `None` and *then* the stream ends.
///   That's still why clear has to run before prune.
///
/// **#631 changed *where* the last-sender drop happens, not whether clear
/// precedes prune.** The implementation below clones every `Mutable` into a
/// local `states` `Vec` before touching any of them (to get `set_neq` off the
/// borrowed map — see the function's own comment). That clone is a second
/// sender for the rest of the function, so the map's copy is never the last
/// survivor: `retain` dropping a pruned key's map-entry is now an ordinary
/// decrement, and the real last-sender drop happens only when `states` itself
/// goes out of scope at the end of the function — after both the reset and
/// the prune, with no `DRAWER_PAGE` borrow held at all. That's strictly safer
/// than the pre-#631 shape, whose last-sender drop happened *at* the `retain`
/// call, inside the active `borrow_mut()`.
///
/// The fallback keys this prunes can have a live subscriber (any
/// `drawer_page_signal` consumer on an unnamed monitor), so the clear is not
/// hypothetical either.
fn reset_drawer_page_states() {
    // Collect the handles before calling `set_neq` on any of them (#631):
    // `set_neq` notifies via `Waker::wake()`, and holding `DRAWER_PAGE`
    // borrowed across that call is a latent reentrancy hazard if a woken
    // subscriber ever runs synchronously and turns around to call
    // `drawer_page_state`/`drawer_page_signal` — both of which also borrow
    // `DRAWER_PAGE`. `Mutable` is a cheap cloneable handle, so this is just
    // moving where the clone happens, not adding real cost.
    let states: Vec<Mutable<Option<Page>>> =
        DRAWER_PAGE.with(|map| map.borrow().values().cloned().collect());
    for state in &states {
        state.set_neq(None);
    }
    DRAWER_PAGE.with(|map| map.borrow_mut().retain(|key, _| !is_fallback_key(key)));
}

/// Swap every currently-open panel's visible page to `target`. Drawer pages
/// are built once, monitor-agnostically, so an in-page deep-link callback
/// (e.g. a Settings row → Wallpaper) doesn't have a handy `&Monitor`. This
/// helper walks the per-monitor panel set and:
/// - For each **open** panel (`is_open`), swaps the stack child to `target`
///   (crossfade + height) without retracting.
/// - For closed panels, does nothing — we only switch what's actually open. A
///   drawer mid-retract counts as closed: swapping a page into it switched the
///   stack of a drawer that went on closing, so the deep-link was lost.
///
/// If no drawer is open on *any* monitor, the deep-link falls back to
/// **opening** `target` on niri's focused output rather than doing nothing
/// (#799). The v1 behaviour here was a documented no-op — fine while the only
/// caller was [`crate::components::deep_link_row`], a row that by construction
/// lives inside an already-open drawer, but wrong for every monitor-less caller
/// the command surface keeps growing (#219): a silent no-op is indistinguishable
/// from a broken keybind, so it gets reported against the binding rather than
/// against this.
///
/// **Why niri's focused output, and not a "primary" monitor.** The issue framed
/// the choice as primary-vs-pointer-focus; the codebase settles it. GTK4 has no
/// primary monitor to ask for — `gdk_display_get_primary_monitor` did not
/// survive GTK3 — so "primary" would have to be *invented* here, as the first
/// entry of `app.monitors()` or the first key of `PANELS`. Both are arbitrary
/// (the second is only *deterministic*, sorted by connector name) and neither
/// is stable across a hot-plug.
/// niri, by contrast, *tells us* which output is focused, and
/// [`crate::components::focused_output`] is already the shell's single cache of
/// it — the same routing every other monitor-less entry point uses (`commands`'
/// `open-page`/`power-menu` verbs, `plugins::effects`' `Effect::OpenPage`, the
/// OSD and the notification toasts). Pointer focus is the weaker tie-break for
/// this caller: it needs its own GDK tracking, and it disagrees with keyboard
/// focus exactly when the user has parked the mouse on a screen they are *not*
/// working on — the wrong answer for a keybind-driven verb.
///
/// The fallback inherits [`open_on_focused`]'s own degradation: an unknown
/// focused output (niri startup, no focused workspace, or the cache never
/// installed) or one with no drawer mounted still opens *a* mounted drawer, so
/// the deep-link lands somewhere instead of going quiet again. It is a genuine
/// no-op only when no drawer is mounted anywhere — i.e. no bars exist at all.
///
/// A caller that is *leaving* a page inside an open drawer, rather than asking
/// for one, wants no fallback at all: see [`leave_workspace_edit`].
pub fn switch_active(target: Page) {
    if switch_open_drawers(target) {
        return;
    }
    // Nothing was open to jump within → open `target` instead. `open_by_key`
    // recomputes the gates itself once the page is showing, so
    // `switch_open_drawers`' own recompute stays exactly where it was for the
    // common (switched) path rather than moving into a branch.
    let focused = crate::components::focused_output::current();
    open_on_focused(focused.as_deref(), target);
}

/// [`switch_active`] without the #799 fallback: swap every **open** drawer to
/// `target` and recompute the gates; `true` if any drawer was switched.
fn switch_open_drawers(target: Page) -> bool {
    // Snapshot the handles first, then act with no `PANELS` borrow live (#643):
    // `set_stack_page` and `on_page_show` are runs of GTK calls, and holding the
    // shared borrow across them means any synchronous emission that re-enters
    // `PANELS` — `close_all`'s and `install`'s `borrow_mut()` are the
    // counterparties — panics, fatally, from inside a glib callback. Cloning an
    // `Rc` per open drawer is a refcount bump.
    let mut switched = false;
    for panel in live_panels() {
        if is_open(&panel) {
            show_page_in_place(&panel, target);
            switched = true;
        }
    }
    recompute_gates();
    switched
}

/// Swap an open drawer's page to `target` in place: the stack child, the
/// recorded page, and its on-show hook. No reveal and no re-placement — the
/// card stays where it opened.
///
/// Through [`on_active_show`], not straight to [`on_page_show`] as it used to
/// be, so a deep link re-bounds the card for the page it brings in the same as
/// every other route that shows one (#1728).
fn show_page_in_place(panel: &ModalPanel, target: Page) {
    set_stack_page(panel, target);
    set_current(panel, Some(Active::Builtin(target)));
    on_active_show(panel, &Active::Builtin(target));
}

/// Take every open drawer that is showing the Workspaces **Edit** sub-page
/// back to the Workspaces page — the form's Save and Cancel — and open
/// **nothing**.
///
/// They used to call [`switch_active`], whose #799 fallback opens the page on
/// the focused output when no drawer is open. That is right for a keybind and
/// wrong here: Save awaits an asynchronous write before it closes the form, so
/// a user who dismissed the drawer in the meantime had it slide back open on
/// whichever screen niri focused — the drawer they had just closed. A form
/// that is not on screen has nothing to go back from.
///
/// Only drawers showing the form are touched, not every open drawer:
/// [`switch_to_workspace_edit`] puts every open drawer on the form, but one
/// opened since on some other page is not the form's to take back. A drawer
/// mid-retract is left to finish closing (`is_open`).
pub fn leave_workspace_edit() {
    // Snapshot, then act with no `PANELS` borrow live (#643); the `current`
    // borrow ends with the `let`, before any GTK call.
    for panel in live_panels() {
        let editing =
            is_open(&panel) && matches!(&*panel.current.borrow(), Some(Active::WorkspaceEdit(_)));
        if editing {
            show_page_in_place(&panel, Page::Workspaces);
        }
    }
    recompute_gates();
}

/// Switch every open drawer to the Workspaces **Edit** sub-page for the card
/// keyed `key` (#1071 §5, phase 4).
///
/// The `Active`-shaped sibling of [`switch_active`], and it stops where that one
/// keeps going: if no drawer is open there is nothing to do, because this is
/// only ever reached from a button **on** an open drawer. `switch_active`'s
/// fallback of opening the page on the focused monitor would be opening a form
/// seeded by a card nobody is looking at.
///
/// The draft itself is published by `panels::workspace_edit::open` before this
/// is called; `key` is the drawer's own bookkeeping — see `Active::WorkspaceEdit`.
pub fn switch_to_workspace_edit(key: &str) {
    // Snapshot the handles first, then act with no `PANELS` borrow live (#643) —
    // the same discipline `switch_active` documents: these are runs of GTK calls
    // and any synchronous emission that re-enters `PANELS` would panic fatally
    // from inside a glib callback.
    for panel in live_panels() {
        // Open, not merely `current` (#1513's rule, [`is_open`]): a drawer
        // mid-retract still names its page, and a form swapped into it slid
        // shut with the drawer.
        if is_open(&panel) {
            let active = Active::WorkspaceEdit(key.to_owned());
            set_stack_active(&panel, &active);
            // …and the on-show side-effects, which for this `Active` is the width
            // floor (#1108/#1220). **This line is the whole of #1220 in
            // production** (#1225 review, HIGH 2): this function is the only route
            // to `Active::WorkspaceEdit` in the tree, and it switched the stack
            // without it, so `apply_workspace_edit_width_cap` was reachable only
            // from `show_panel_active` — which is never called with this variant.
            // The form therefore sized itself to its own minimum on every real ✎,
            // which is the 418-px screenshot on #1220.
            //
            // `set_stack_active` first, then this, matching `show_panel_active`'s
            // order: the cap resizes the stack child, which has to exist and be
            // the visible one first.
            on_active_show(&panel, &active);
            set_current(&panel, Some(active));
        }
    }
    recompute_gates();
}

/// Begin the retract animation on every open drawer. Used by drawer-content
/// callbacks (e.g. the power-menu action rows) that don't carry a monitor
/// handle but want the drawer to close after their action fires.
pub fn dismiss_all() {
    // Snapshot before revealing (#643): `set_reveal_child(false)` starts the
    // retract, and `wire_retract_finish`'s `child-revealed` handler — which
    // reads `PANELS` itself — is what finishes it.
    for panel in live_panels() {
        panel.revealer.set_reveal_child(false);
    }
}

/// Begin the retract animation. The notify-child-revealed handler finishes
/// the teardown (hiding the single surface, catcher and card together) when it
/// ends.
fn retract_by_key(key: &str) {
    // Bind-then-act (#643): an `if let Some(panel) = panels.borrow().get(key)`
    // keeps the scrutinee's `Ref` alive for the whole then-block, i.e. across
    // `set_reveal_child` — whose completion handler re-reads `PANELS`.
    if let Some(panel) = live_panel(key) {
        panel.revealer.set_reveal_child(false);
    }
}

pub fn open(monitor: &Monitor, page: Page) {
    open_by_key(&monitor_key(monitor), page);
}

/// Open the drawer to `page` on the monitor whose connector is `key`. Shared
/// by [`open`] (the monitor-driven notification/toast path) and the
/// command-surface helpers below. No bar-chip context here, so the drawer
/// anchors flush with the bar's trailing main-axis edge (`anchor` = `None`,
/// main margin = 0). No-op if no drawer is mounted for `key`.
fn open_by_key(key: &str, page: Page) {
    // Resolve to an owned handle first (#643): `show_panel` presents the
    // surface and reveals the card — a long run of GTK calls, plus a
    // `shown_page` publish that wakes subscribers synchronously — none of
    // which may run under a live `PANELS` borrow.
    if let Some(panel) = live_panel(key) {
        *panel.anchor.borrow_mut() = None;
        show_panel(&panel, page);
    }
    recompute_gates();
}

/// Command-surface entry point (no `&Monitor` in hand): open `page` on the
/// `preferred` connector if a drawer is mounted there, else on any mounted
/// drawer. Backs the `open-page` / `power-menu` `GActions` driven by niri
/// keybinds — `preferred` is niri's focused output — and a plugin's
/// `OpenPage(<built-in>)` with no chip to hang the page under, where
/// `preferred` is the output a sidebar card was clicked on, else the focused
/// one (#1413). Falls back to the first mounted drawer by connector name (a
/// sorted `PANELS`, so the same one every time) so an unknown/absent focused
/// output still opens *a* drawer rather than silently no-op'ing. No-op only
/// when no drawers are mounted at all.
pub fn open_on_focused(preferred: Option<&str>, page: Page) {
    let key = PANELS.with(|panels| {
        let panels = panels.borrow();
        preferred
            .filter(|k| panels.contains_key(*k))
            .map(str::to_string)
            .or_else(|| panels.keys().next().cloned())
    });
    if let Some(key) = key {
        open_by_key(&key, page);
    }
}

/// Open the drawer to a plugin's **own** panel on the monitor whose connector is
/// `key` (#349 PR2). The plugin analogue of [`open_by_key`]: no bar-chip context,
/// so the drawer anchors flush with the bar's trailing edge (`anchor` = `None`,
/// main margin = 0). The active selection is published *before*
/// presenting so the per-monitor plugin drawer child reconciles the panel tree as
/// early as possible (risk #1 in the PR: measure-before-show). No-op if no drawer
/// is mounted for `key`.
///
/// Since #1252 this is the **fallback** for a plugin's page, not its usual
/// route: a page a plugin chip's own click produced goes through
/// [`toggle_plugin_under`] instead and lands under that chip, and a page that is
/// already open is re-shown where it is by [`reshow_plugin_if_open`]. What still
/// comes here is a *closed* page with no recent click behind it — a plugin
/// opening its page on its own schedule, or a click whose chip is gone.
fn open_plugin_by_key(key: &str, plugin_id: &str) {
    // Owned handle, no live `PANELS` borrow (#643) — as in [`open_by_key`],
    // plus `set_active_panel`, which publishes into the plugin host.
    if let Some(panel) = live_panel(key) {
        *panel.anchor.borrow_mut() = None;
        // Publish the selection BEFORE presenting so the child reconciles first
        // (`show_panel_active` also publishes it via `on_active_show`; idempotent).
        crate::plugins::set_active_panel(Some(plugin_id));
        show_panel_active(&panel, Active::Plugin(plugin_id.to_owned()));
    }
    recompute_gates();
}

/// Command-surface analogue of [`open_on_focused`] for a plugin's own panel
/// (#349 PR2): open `plugin_id`'s panel on the `preferred` connector if a drawer
/// is mounted there, else on the first mounted drawer by connector name (the
/// same one [`open_on_focused`] picks). Called from the plugin effect broker
/// when a plugin emits `Effect::OpenPage(Page::PluginSelf)`. No-op only when
/// no drawers are mounted at all.
pub fn open_plugin_on_focused(preferred: Option<&str>, plugin_id: &str) {
    let key = PANELS.with(|panels| {
        let panels = panels.borrow();
        preferred
            .filter(|k| panels.contains_key(*k))
            .map(str::to_string)
            .or_else(|| panels.keys().next().cloned())
    });
    if let Some(key) = key {
        open_plugin_by_key(&key, plugin_id);
    }
}

/// Toggle a plugin's **own** page on the drawer hanging off the bar `trigger`
/// sits in, centred under `trigger` — what [`toggle`] does for a native chip,
/// for a plugin chip (#1252).
///
/// A native chip hands itself to [`toggle`]; a plugin chip's click comes back
/// from the plugin as `Effect::OpenPage(Page::PluginSelf)`, which names no chip,
/// so the effect broker used to open the page through [`open_plugin_on_focused`]
/// and the card sat flush with the bar's trailing edge — the right screen corner
/// Annika reported on #1252. The broker now remembers which chip was just
/// clicked (`plugins::effects`' click origin) and hands it here. From that point
/// on it is the native path, the same `toggle_panel` body [`toggle`] runs:
/// `set_anchor` records the chip, and `reposition_card` / `live_center` centre,
/// clamp and re-measure the card off it exactly as they do for a native one.
///
/// **Which drawer.** The one whose bar *is* `trigger`'s root window, not niri's
/// focused output: the chip was clicked on the screen it lives on, which is the
/// screen its page belongs on even when keyboard focus is elsewhere. Matched by
/// window identity rather than by connector name, so a connector-less monitor
/// (whose `monitor_key` is a fallback key no region knows) resolves too.
///
/// Returns `false`, having touched nothing, when `trigger` is on no mounted
/// drawer's bar — unrooted, or torn down by a hot-plug since the click — so the
/// caller can take the unanchored [`open_plugin_on_focused`] route instead.
///
/// **A plugin has one page, so every one of its chips toggles it.** With the
/// page open, a click that reaches a *different* chip of the same plugin closes
/// it, where the native Stats chips keep the drawer open and jump within the
/// page (`toggle_keep_open`, #516). A plugin page has nothing to jump to, and in
/// practice the open drawer's full-screen catcher sits above the bar and takes
/// that click first — it closes the drawer too — so the difference only shows on
/// a compositor that stacks the bar above the drawer.
pub fn toggle_plugin_under(trigger: &gtk::Widget, plugin_id: &str) -> bool {
    toggle_under(trigger, Active::Plugin(plugin_id.to_owned()))
}

/// Toggle a **built-in** `page` on the drawer hanging off the bar `trigger` sits
/// in, centred under `trigger` — [`toggle_plugin_under`] for a plugin chip whose
/// click asks for a built-in page (`Effect::OpenPage(Page::Audio)` and the
/// like) rather than its own (#1413).
///
/// Until #1413 that effect went through [`open_on_focused`], so the page
/// opened on niri's focused output, flush with the bar's trailing edge, even
/// when a chip click caused it. Now it is what a native chip's
/// `toggle(monitor, page, &chip)` does, down to the arm: the same three
/// `toggle_panel` branches (same page → retract, another page → swap in place,
/// closed → anchor on `trigger` and open), on the drawer found the way
/// [`toggle_plugin_under`] finds it — by `trigger`'s root window, so the page
/// opens on the monitor that was clicked.
///
/// The one behavioural difference from [`toggle_plugin_under`] is what "the
/// same target" can be: a plugin page is only ever asked for by that plugin,
/// but a built-in page is shared, so a plugin chip asking for Audio while the
/// native volume chip's Audio is open closes it — as a second click on the
/// native chip would.
///
/// Returns `false`, having touched nothing, when `trigger` is on no mounted
/// drawer's bar (a sidebar card, or a bar torn down since the click), so the
/// caller can take the unanchored route instead.
pub fn toggle_builtin_under(trigger: &gtk::Widget, page: Page) -> bool {
    toggle_under(trigger, Active::Builtin(page))
}

/// The body [`toggle_plugin_under`] and [`toggle_builtin_under`] share: resolve
/// the drawer `trigger`'s bar hangs over, then run a native chip's toggle on it.
fn toggle_under(trigger: &gtk::Widget, active: Active) -> bool {
    let Some(panel) = panel_under(trigger) else {
        return false;
    };
    toggle_panel(&panel, active, trigger, true);
    recompute_gates();
    true
}

/// Re-show `plugin_id`'s page **in place** if a drawer is already showing it,
/// leaving that drawer, its anchor and its monitor exactly as they are; `false`
/// when no drawer is (#1252 review, MEDIUM).
///
/// The case is a page that opens *itself* while open — a button inside the
/// page emitting `OpenPage(PluginSelf)` again, as `hytte-plugin-agents`' roster
/// rows do to switch its detail view. The drawer page's own events record no
/// click origin (only a bar card's do), so without this such an effect took the
/// unanchored [`open_plugin_on_focused`] route: `open_plugin_by_key` clears the
/// anchor and re-places the card, so it jumped from under its chip to the bar's
/// trailing corner — the #1252 symptom, re-introduced by the page's own
/// navigation — and with niri's focus on another output a *second* drawer opened
/// there.
///
/// "Showing" means revealed: a drawer mid-retract (`reveals_child` already
/// `false`, `current` not yet cleared by `wire_retract_finish`) is closing, and
/// a page asked for then is opened afresh rather than resurrected.
pub fn reshow_plugin_if_open(plugin_id: &str) -> bool {
    let target = Active::Plugin(plugin_id.to_owned());
    // Snapshot, then act with no `PANELS` borrow live (#643).
    let Some(panel) = live_panels()
        .into_iter()
        .find(|panel| is_open(panel) && panel.current.borrow().as_ref() == Some(&target))
    else {
        return false;
    };
    on_active_show(&panel, &target);
    true
}

/// The mounted drawer whose bar `trigger` lives in, as an owned handle (#643):
/// the one whose [`BarGeometry::bar_window`] is `trigger`'s root. `None` when
/// `trigger` is unrooted or rooted in any other window.
fn panel_under(trigger: &gtk::Widget) -> Option<Rc<ModalPanel>> {
    let root = trigger.root()?;
    let root: &gtk::Widget = root.upcast_ref();
    live_panels()
        .into_iter()
        .find(|panel| panel.geometry.bar_window.upcast_ref::<gtk::Widget>() == root)
}

/// Toggle the drawer on `monitor` to the given `page`, centering the drawer
/// card under `trigger` along the bar's main axis:
/// - Same page open → start retract.
/// - Different page open → swap stack child in place (crossfade + size);
///   the drawer surface keeps its existing position.
/// - Closed → reposition under `trigger`, present surface, reveal.
pub fn toggle(monitor: &Monitor, page: Page, trigger: &impl IsA<gtk::Widget>) {
    toggle_inner(monitor, page, trigger, true);
}

/// Like [`toggle`], but never retracts when `page` is already the drawer's
/// visible page — it re-runs the on-show hook instead. Used by chips that
/// route into a page shared with other triggers (#516: the five combined-
/// Stats resource chips all pass `Page::Stats`), so a click from a
/// *different* chip while that shared page is already open jumps within it
/// (`on_page_show`'s `Page::Stats` arm re-applies the pending scroll target)
/// rather than closing the drawer. Re-clicking the *same* chip lands here
/// too — it just re-applies the same target, which is a harmless no-op.
pub fn toggle_keep_open(monitor: &Monitor, page: Page, trigger: &impl IsA<gtk::Widget>) {
    toggle_inner(monitor, page, trigger, false);
}

/// Shared implementation behind [`toggle`]/[`toggle_keep_open`]; `retract_on_same`
/// picks which of the two the "page already open" branch takes.
fn toggle_inner(
    monitor: &Monitor,
    page: Page,
    trigger: &impl IsA<gtk::Widget>,
    retract_on_same: bool,
) {
    let key = monitor_key(monitor);
    // Owned handle before any of the three arms run (#643): every one of them
    // drives GTK — `set_reveal_child`, `set_stack_page`, `on_page_show`,
    // `trigger_center`'s measure, `show_panel` — and the `Ref` a
    // `panels.borrow().get(&key)` produces would be live across all of it. This
    // is the busiest entry point in the module (every bar chip lands here), so
    // it is also the one most worth not making conditional on whether GTK
    // happens to emit synchronously today.
    if let Some(panel) = live_panel(&key) {
        toggle_panel(
            &panel,
            Active::Builtin(page),
            trigger.upcast_ref(),
            retract_on_same,
        );
    }
    // Swap/open may have changed which page is visible; the same-page retract
    // branch is recomputed later by `wire_retract_finish`. Idempotent.
    recompute_gates();
}

/// The three arms a chip click takes on one drawer — shared by [`toggle_inner`]
/// (a native chip; `active` is a built-in page) and [`toggle_under`] (a plugin
/// chip; `active` is that plugin's own page, #1252, or the built-in page it
/// asked for, #1413), so the two cannot drift apart on what a second click does
/// or on how the card is placed. The caller has already resolved which drawer
/// and recomputes the gates after.
///
/// - The same target already showing → retract (`retract_on_same`) or re-run
///   its on-show hook in place (`toggle_keep_open`). A plugin page and a
///   built-in page are never the same target, so either showing when the other
///   is asked for falls to the swap arm.
/// - Something else showing → swap the stack child in place; the card keeps
///   the position it opened at.
/// - Closed → anchor on `trigger`, present, reveal.
///
/// "Showing" means revealed, the rule [`reshow_plugin_if_open`] already uses: a
/// drawer **mid-retract** (`reveals_child` already `false`, `current` not yet
/// cleared by `wire_retract_finish`) is closing, so it takes the closed arm —
/// re-anchored on `trigger`, and `set_reveal_child(true)` turns the slide
/// around where it is. Read as open, the same chip clicked within the 180 ms
/// retract was a second, no-op retract, and another chip's page was swapped
/// into a drawer that then finished closing.
fn toggle_panel(panel: &ModalPanel, active: Active, trigger: &gtk::Widget, retract_on_same: bool) {
    let current = if is_open(panel) {
        panel.current.borrow().clone()
    } else {
        None
    };
    match current {
        Some(shown) if shown == active => {
            if retract_on_same {
                panel.revealer.set_reveal_child(false);
            } else {
                on_active_show(panel, &active);
            }
        }
        Some(_) => {
            set_stack_active(panel, &active);
            set_current(panel, Some(active.clone()));
            on_active_show(panel, &active);
        }
        None => {
            // Build + set the visible child first so `measure` reflects the
            // target page's natural size, not whatever was last shown, and so
            // `show_panel_active`'s margin measure below sees the real page. It
            // re-sets it (idempotent).
            set_stack_active(panel, &active);
            // Record the chip, then let `show_panel_active` place the card off
            // it. The placement is best-effort at this point (a pre-map measure
            // can underestimate the card — and a plugin page has not even
            // reconciled yet, its selection is published inside the call below);
            // the window-map handler recomputes from the real allocation once the
            // surface is mapped.
            set_anchor(panel, trigger);
            show_panel_active(panel, active);
        }
    }
}

/// Present the drawer on `page`, positioned off whatever [`ModalPanel::anchor`]
/// currently holds (set by the caller — a chip for [`toggle_inner`], `None` for
/// the chipless entry points, which land the card flush with the bar's trailing
/// main-axis edge).
fn show_panel(panel: &ModalPanel, page: Page) {
    show_panel_active(panel, Active::Builtin(page));
}

/// The generalized present path (#349 PR2): show `active` — a built-in [`Page`]
/// or a plugin panel. Identical to the old `show_panel` except it routes through
/// [`set_stack_active`]/[`on_active_show`], so it needs only `stack_name` +
/// on-show + margins, none of which are `Page`-specific.
fn show_panel_active(panel: &ModalPanel, active: Active) {
    set_stack_active(panel, &active);
    on_active_show(panel, &active);
    set_current(panel, Some(active));

    reposition_card(panel);

    panel.window.set_visible(true);
    panel.window.present();
    panel.revealer.set_reveal_child(true);
}

/// Place the card for the drawer's current [`ModalPanel::anchor`], from live
/// geometry only. The single positioning path: [`show_panel_active`] runs it at
/// open, [`wire_recenter_on_map`] re-runs it once the surface has a real
/// allocation, and [`wire_recenter_on_bar_geometry`] re-runs it whenever the bar
/// surface is reconfigured under an open drawer (#612).
///
/// Both margins sink onto the `positioner` box (the fullscreen surface no longer
/// moves) — because the overlay is fullscreen, a GTK margin on the
/// perpendicular+trailing-aligned positioner is equivalent to the old
/// layer-shell `set_margin` on the content-sized drawer surface.
///
/// * Perpendicular: bar offset + live-measured thickness, replacing the old
///   hardcoded 59. The bar window is mapped by open time.
/// * Main axis: [`main_margin_for_center`] off the anchor's *re-measured*
///   center, or 0 (flush with the bar's trailing edge) with no anchor.
///
/// Nothing here is cached between calls, which is the whole point: every input
/// — bar extent, bar thickness, chip position, card allocation — is re-read, so
/// repeating the call is how a geometry change is absorbed.
fn reposition_card(panel: &ModalPanel) {
    set_widget_margin(
        &panel.positioner,
        panel.geometry.perpendicular_layer_edge(),
        panel.geometry.perpendicular_margin(),
    );
    set_widget_margin(
        &panel.positioner,
        panel.geometry.main_layer_edge(),
        live_main_margin(panel),
    );
}

/// The main-axis margin the card should carry right now: solved from the anchor
/// chip's live center, or 0 when the drawer has no anchor at all (the
/// `open_by_key` path, where the card sits flush with the bar's trailing edge).
///
/// Extracted so [`reposition_card`] and [`apply_card_height_cap`] share one
/// expression (#793 item 2). For a Left/Right bar this margin is applied to
/// `Bottom`, which makes it a height reservation as well as a placement — and a
/// height budget solved from a *different* number than the placement uses is
/// precisely the bug that shows up as a card overflowing the screen.
fn live_main_margin(panel: &ModalPanel) -> i32 {
    live_center(panel).map_or(0, |center| main_margin_for_center(panel, center))
}

/// Record `trigger` as the chip this drawer is centered on. `None` (clearing any
/// previous anchor) if the chip isn't rooted, which preserves the pre-#612
/// behaviour of that case: no center, so the card lands flush with the bar's
/// trailing edge rather than being centered on a made-up coordinate.
fn set_anchor(panel: &ModalPanel, trigger: &gtk::Widget) {
    // Measure before borrowing (#643) — `trigger_center` is a run of GTK calls.
    let anchor = trigger_center(panel, trigger).map(|center| TriggerAnchor {
        widget: trigger.downgrade(),
        center,
    });
    *panel.anchor.borrow_mut() = anchor;
}

/// The anchor chip's main-axis center, **re-measured against the live bar**, or
/// `None` when the drawer has no anchor at all.
///
/// The re-measure is what #612 turns on: [`trigger_center`] returns a
/// bar-surface-relative coordinate, and the bar surface moves and resizes under
/// an open drawer whenever something reserves leading main-axis space (the
/// sidebar's exclusive zone). A chip pinned to the bar's *trailing* end doesn't
/// move on screen when that happens, but its bar-relative center does — so
/// re-solving the old number against the new extent would slide the card off the
/// chip in the opposite direction. Re-measuring both halves in the same pass is
/// the only combination that holds for leading-, center- and trailing-placed
/// chips alike.
///
/// Falls back to the recorded center if the chip is gone or unrooted, and
/// refreshes the record on every successful measure.
fn live_center(panel: &ModalPanel) -> Option<i32> {
    // Copy both halves out before touching GTK (#643): `trigger_center` is a run
    // of GTK calls and the refresh below needs the cell mutably, so neither may
    // run under a borrow taken for the other.
    let (trigger, recorded) = {
        let anchor = panel.anchor.borrow();
        let anchor = anchor.as_ref()?;
        (anchor.widget.upgrade(), anchor.center)
    };
    let measured = trigger.and_then(|widget| trigger_center(panel, &widget));
    if let Some(center) = measured
        && let Some(anchor) = panel.anchor.borrow_mut().as_mut()
    {
        anchor.center = center;
    }
    Some(measured.unwrap_or(recorded))
}

/// Set a GTK margin on `widget` corresponding to a layer-shell [`LayerEdge`].
/// The shell runs LTR, so `Left`→`margin_start` and `Right`→`margin_end`. Used
/// to position the `.ts-modal` positioner within the fullscreen overlay the
/// same way `set_margin` positioned the old content-sized drawer surface.
fn set_widget_margin(widget: &impl IsA<gtk::Widget>, edge: LayerEdge, margin: i32) {
    // `LayerEdge` (gtk4_layer_shell's `Edge`) is `#[non_exhaustive]`, so a
    // wildcard arm is required even though the four screen edges are the only
    // meaningful values. `Right` maps to `margin_end` (LTR) via that wildcard.
    match edge {
        LayerEdge::Top => widget.set_margin_top(margin),
        LayerEdge::Bottom => widget.set_margin_bottom(margin),
        LayerEdge::Left => widget.set_margin_start(margin),
        _ => widget.set_margin_end(margin),
    }
}

/// Recompute the main-axis margin from the *real* card allocation once the
/// surface is mapped. `measure` can return 0 before the surface is realized
/// (per the original centering docstring), flooring the drawer width and
/// shifting the card. `connect_map` fires *before* the first size-allocate,
/// so the recompute is deferred to the next main-loop idle — by then the card
/// has a real allocation (`card.width()`/`card.height()`, which include the
/// card's borders and padding). Fires on every map.
///
/// Re-pushes the card's height cap first ([`apply_card_height_cap`], #1728).
/// The show that preceded the map pushed it from pre-map geometry, and for a
/// Left/Right bar the budget depends on the centering margin, which is only
/// right once the card has a real allocation — so this is the second pass of
/// the converging loop [`BarGeometry::available_card_height`] describes. For a
/// Top/Bottom bar it re-derives the same number, which GTK ignores.
///
/// Also (#516) re-applies any pending Stats-page scroll target here — **when
/// the drawer opened on Stats**, and only then (#1728 review, HIGH 1). A fresh
/// drawer open runs [`on_page_show`] *before* `window.present()` (see
/// [`show_panel_active`]), so that first attempt may fire against an
/// allocation that isn't settled yet; re-triggering it once the window is
/// genuinely mapped guarantees a correct final position regardless — the
/// same settled-frame guarantee the margin recompute below needs. Both
/// triggers land on the same idempotent idle-deferred computation
/// (`panels::stats`'s own `"stats.scroll"` action handler), so firing twice
/// is harmless. Firing it for any *other* page is not: the drawer's scroller is
/// shared by every page since #1728, and the hidden Stats page still answers
/// its old card offset.
fn wire_recenter_on_map(window: &gtk::Window, key: String) {
    window.connect_map(move |_| {
        let key = key.clone();
        glib::idle_add_local_once(move || {
            // Owned handle, no live `PANELS` borrow (#643): `apply_stats_scroll`
            // activates a `GAction`, and `main_margin_for_center` measures the
            // card — both GTK, both under a shared borrow before this.
            let Some(panel) = live_panel(&key) else {
                return;
            };
            // Only while Stats is the page on show (#1728 review, HIGH 1). The
            // Stats page stays built in the stack after the drawer leaves it and
            // its pending section is never consumed, so firing this on every
            // map scrolled the drawer — now shared by every page — to that old
            // offset under whatever page it had just opened.
            let shows_stats =
                matches!(&*panel.current.borrow(), Some(Active::Builtin(Page::Stats)));
            apply_card_height_cap(&panel);
            if shows_stats {
                apply_stats_scroll(&panel);
            }
            reposition_card(&panel);
        });
    });
}

/// Re-place the card when the **bar's** surface geometry changes underneath an
/// already-open drawer (#612, the deferred half of #604).
///
/// The drawer's own surface can't notice: it is anchored to all four screen
/// edges with `exclusive_zone(-1)` precisely so nothing reserving space moves
/// it, so it is never reconfigured. The bar is the surface that *does* move —
/// [`BarGeometry::main_extent`] already leans on that, reading the bar's live
/// extent so the centering math self-corrects for whatever reserves leading
/// space (#600). This is the same observation applied one step earlier: watch
/// that extent for *changes*, not just sample it at open.
///
/// Reachable in practice only through a non-pointer trigger — the drawer's
/// fullscreen click-catcher retracts on any click, so no ordinary pointer path
/// toggles the sidebar with the drawer still up. `commands.rs`'s
/// `toggle-sidebar` `GAction` on a niri keybind is that trigger, and it is why
/// this is wired at all rather than left as a shrug.
///
/// **Deliberately not a sidebar subscription.** #604 avoided a `modal` →
/// sidebar coupling and #612 asked that the fix keep avoiding it; hooking the
/// bar's own `GdkSurface::layout` keeps `modal` ignorant of *which* surface
/// reserved space, exactly as `main_extent` is. Any future leading-edge
/// reserver gets the same treatment for free.
///
/// Mechanics, since the signal choice is load-bearing:
/// * `GdkSurface::layout` is emitted from the frame clock's layout phase, and
///   for a Wayland toplevel the backend's `compute_size` always returns FALSE,
///   so the emission is never skipped — a compositor configure (which is what an
///   exclusive-zone change delivers) always reaches it. `GdkSurface::width` is
///   *not* a notifying property, so `notify::width` would silently never fire.
/// * `GtkNative` connects its own `layout` handler at realize, i.e. before this
///   one, so GTK has already re-allocated the bar by the time we run. The idle
///   deferral is belt-and-braces on top of that (and mirrors
///   [`wire_recenter_on_map`], which needs it for the same settled-frame
///   reason).
/// * The signal also fires for plain relayouts at unchanged size (a clock label
///   growing a digit), so the reported size is diffed and unchanged sizes cost
///   one integer compare.
///
/// The card's height cap is re-derived here too ([`apply_card_height_cap`],
/// #1728): the bar's thickness is one of its inputs, so a bar that changes
/// height under an open drawer would otherwise leave the old cap standing
/// until the next show.
fn wire_recenter_on_bar_geometry(bar_window: &gtk::Window, key: String) {
    // `on_surface_ready` runs on every map, and the bar's layer surface maps
    // exactly once — but latch anyway rather than rely on that, since a second
    // run would stack a second `layout` handler on the same surface.
    let wired = Cell::new(false);
    let last_size = Rc::new(Cell::new((0, 0)));
    on_surface_ready(bar_window, move |surface| {
        if wired.replace(true) {
            return;
        }
        let key = key.clone();
        let last_size = Rc::clone(&last_size);
        surface.connect_layout(move |_, width, height| {
            if last_size.replace((width, height)) == (width, height) {
                return;
            }
            let key = key.clone();
            glib::idle_add_local_once(move || {
                // Owned handle, no live `PANELS` borrow (#643) — `reposition_card`
                // measures the card and the chip.
                let Some(panel) = live_panel(&key) else {
                    return;
                };
                // Read-then-act, no `current` borrow held across the GTK below.
                // A closed drawer needs nothing: the next open positions from
                // scratch off the live geometry anyway. Nor does one
                // **retracting** ([`is_open`]): re-placing it moved the card
                // sideways mid-slide, and a re-open re-places it regardless.
                if is_open(&panel) {
                    apply_card_height_cap(&panel);
                    reposition_card(&panel);
                }
            });
        });
    });
}

/// The trigger chip's center along the bar's *main axis*, **relative to the
/// bar's own layer surface** (the chip's root): X for horizontal (Top/Bottom)
/// bars, Y for vertical (Left/Right) bars. `None` if the chip isn't rooted yet
/// (shouldn't happen for a mapped bar widget).
///
/// This is *not* a screen coordinate, and the two only coincide while the bar
/// surface starts at the screen origin. An exclusive zone on the bar's leading
/// main-axis edge (an open sidebar) shifts the surface, and the doc comment
/// here used to claim "screen coordinates" — which is what hid #600: the
/// margin math solved this bar-relative point against the full monitor width.
/// Whatever consumes this must pair it with [`BarGeometry::main_extent`], the
/// extent of the same surface, never `monitor.size()`.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn trigger_center(panel: &ModalPanel, trigger: &gtk::Widget) -> Option<i32> {
    trigger.root().and_then(|root| {
        let mid = graphene::Point::new(trigger.width() as f32 / 2.0, trigger.height() as f32 / 2.0);
        trigger
            .compute_point(root.upcast_ref::<gtk::Widget>(), &mid)
            .map(|p| {
                if panel.geometry.horizontal() {
                    p.x() as i32
                } else {
                    p.y() as i32
                }
            })
    })
}

/// Main-axis margin (distance from the bar's trailing edge — screen right for
/// horizontal bars, screen top for vertical) so the *visible card* (not the
/// transparent surface) centers under `center` — the chip midpoint from
/// [`trigger_center`], a point in the **bar surface's** coordinate space.
///
/// The card is inset from the trailing surface edge by `chrome_main_end`
/// (`.ts-modal` padding + `.ts-drawer` margin on that side), so the card's
/// trailing edge sits at `main_extent - main_margin - chrome_main_end` and
/// its center at `main_extent - main_margin - chrome_main_end -
/// card_extent/2`. Solving `card_center == center`:
///
/// ```text
/// main_margin = main_extent - center - chrome_main_end - card_extent/2
/// ```
///
/// where `main_extent` is [`BarGeometry::main_extent`] — the bar surface's live
/// main-axis size, i.e. the extent of the very space `center` is measured in.
/// It used to be the monitor's size, which is #600: with an open sidebar
/// reserving 320 px on the left, the bar surface starts at x=320 and a chip at
/// screen x=420 reports `center = 100`, so solving against 1920 instead of 1600
/// landed the card 320 px left of its chip. Both terms are **re-read here**,
/// never snapshotted at install, so a resolution/mode switch (kanshi profile
/// change) that resizes the output without a hot-plug can't leave the clamp
/// stale (#442). `card_extent` is the card's real allocated size on the main
/// axis (its border box; CSS borders + padding included). Clamped to
/// `[0, main_extent - card_footprint]` so the card can't fall off either end —
/// near the trailing/leading edge it collapses to flush.
fn main_margin_for_center(panel: &ModalPanel, center: i32) -> i32 {
    let geometry = &panel.geometry;
    // Live bar-surface extent (monitor size as fallback), not a captured
    // snapshot (#442) — and the bar's, not the monitor's, so it matches the
    // space `center` was measured in (#600).
    let main_extent = geometry.main_extent();

    // Card's real allocated main-axis size once mapped (its border box —
    // CSS borders + padding included). The eager call from `toggle` runs
    // before the surface is allocated, so `width()`/`height()` can be 0;
    // fall back to the card's *natural* measure there. The post-map idle
    // recompute then lands the final position from the real allocation.
    let orientation = if geometry.horizontal() {
        gtk::Orientation::Horizontal
    } else {
        gtk::Orientation::Vertical
    };
    let allocated = if geometry.horizontal() {
        panel.card.width()
    } else {
        panel.card.height()
    };
    let card_extent = if allocated > 0 {
        allocated
    } else {
        let (_, nat, _, _) = panel.card.measure(orientation, -1);
        nat
    };
    // Upper bound is the *wide* Stats clamp (#508), not `DRAWER_MAX_WIDTH`, so
    // the multicolumn Stats page (which `finish_page_clamped`s to
    // `DRAWER_MAX_WIDTH_WIDE`) still centers under its trigger chip instead of
    // being measured as if it were 680 wide. Every other page measures well
    // under 680, so widening the ceiling is a no-op for them — the clamp only
    // ever bites on a pathological over-request, and now that ceiling covers the
    // two pages that legitimately reach past 680 (Stats' multicolumn layout,
    // #508; the Workspaces page's one column per monitor, #1071).
    let card_extent = card_extent.clamp(scale(360), scale(DRAWER_MAX_WIDTH_WIDE));

    clamp_main_margin(
        main_extent,
        center,
        card_extent,
        geometry.chrome_main_start(),
        geometry.chrome_main_end(),
    )
}

/// Pure clamp arithmetic behind [`main_margin_for_center`], split out so the
/// centering math is unit-testable without a GTK surface. Given the live
/// `main_extent` (the bar surface's main-axis size, see
/// [`BarGeometry::main_extent`]), the trigger `center` *in that same space*,
/// the measured `card_extent`, and the leading/trailing chrome, returns the
/// main-axis margin that centers the card under `center`, clamped so the card
/// never falls off either end.
///
/// Isolating this makes both failure modes concrete. #442: for a fixed
/// center/card/chrome, a stale `main_extent` (the old resolution) yields a
/// different margin than the live one — exactly the misplacement a snapshotted
/// size caused after a mode switch. #600: feeding the *monitor's* extent while
/// `center` is bar-surface-relative displaces the card by whatever an open
/// sidebar reserves on the leading edge.
fn clamp_main_margin(
    main_extent: i32,
    center: i32,
    card_extent: i32,
    chrome_start: i32,
    chrome_end: i32,
) -> i32 {
    let card_footprint = card_extent + chrome_start + chrome_end;
    let desired = main_extent - center - chrome_end - card_extent / 2;
    let max = (main_extent - card_footprint).max(0);
    desired.clamp(0, max)
}

/// Pure arithmetic behind [`BarGeometry::available_card_height`] (#701), split
/// out so the budget is unit-testable without a live monitor or a mapped bar
/// surface — the same reason [`clamp_main_margin`] is split out.
///
/// `bar_reserved` is what the drawer's geometry takes off the vertical axis:
/// the bar's offset plus its measured thickness for a Top/Bottom bar, and the
/// card's main-axis centering margin for a Left/Right one — whose
/// [`BarGeometry::main_layer_edge`] is `Bottom`, making that margin a *height*
/// reservation rather than the zero this used to document (#793 item 2).
/// `chrome` is the card's own vertical margin total ([`CARD_CHROME_VERTICAL`]).
///
/// Floors at [`MIN_CARD_HEIGHT`] so degenerate inputs can't yield a nonsense
/// cap. Two of them are reachable: `Monitor::size` reports `(0, 0)` for a
/// monitor GDK hasn't configured yet, and a bar thick enough to swallow the
/// screen would otherwise hand `gtk::ScrolledWindow::set_max_content_height` a
/// zero or negative value (where negative means "no maximum" — the silent
/// opposite of what a shrinking screen should do). Below the floor a cap has
/// stopped being a useful safety net anyway, so this clamps *up*; the
/// fullscreen drawer surface clips whatever still doesn't fit, exactly as it
/// did before. Subtraction is saturating so a pathological `bar_reserved`
/// can't wrap in a debug build.
fn clamp_card_height(monitor_height: i32, bar_reserved: i32, chrome: i32) -> i32 {
    monitor_height
        .saturating_sub(bar_reserved)
        .saturating_sub(chrome)
        .max(MIN_CARD_HEIGHT)
}

/// Signal of the built-in [`Page`] the drawer on `monitor` is showing: `Some`
/// from the moment it opens (or swaps in place to that page) until its retract
/// animation completes, `None` while it is closed — and also while it shows a
/// plugin's own page or the Workspaces Edit sub-page, which are no built-in
/// page. Backed by `DRAWER_PAGE` so callers can subscribe before `install` has
/// run for this monitor — needed because the OSD wires up during synchronous
/// boot, while modal panels are built later inside the `monitors_changed`
/// task.
pub fn drawer_page_signal(monitor: &Monitor) -> impl Signal<Item = Option<Page>> + 'static {
    drawer_page_state(&monitor_key(monitor)).signal()
}

/// Per-page side-effects that should run whenever a page becomes visible
/// (initial open OR cross-fade swap from another page). Add a match arm
/// here when a new page needs an on-show fetch.
fn on_page_show(panel: &ModalPanel, page: Page) {
    match page {
        Page::Clipboard => clipboard::refresh(),
        Page::Calendar => calendar::refresh(),
        // Opening the Notifications drawer = the user has seen them.
        // Dismiss all active toasts (move to history); the bell counter
        // bound to active.len() drops to zero.
        Page::Notifications => notifications::dismiss_all(),
        // #516: (re)land the page on whichever resource chip's card is
        // pending. Fires on every open/swap/re-show of the page — including the
        // "already open" `toggle_keep_open` path, which is exactly the case
        // that needs it (the stack's visible child doesn't change, so nothing
        // else would trigger a rescroll).
        //
        // The card's height cap this scroll lands inside was pushed a moment
        // ago by `on_active_show` (#1728; this arm pushed a Stats-only copy of
        // it before that, #701). What lets the scroll see it is the *defer*,
        // not that ordering (#793 item 3): `set_max_content_height` only
        // queues a resize, so a synchronous scroll would read the pre-cap
        // layout whichever ran first. It is safe because `panels::stats`'s
        // `apply_scroll` defers a full main-loop idle tick
        // (`glib::idle_add_local_once`) plus one bounded retry (#542), by
        // which point the queued resize has been laid out. So: do not delete
        // that idle on the strength of the ordering. The ordering buys nothing
        // on its own, and dropping the defer silently breaks the deep link.
        Page::Stats => apply_stats_scroll(panel),
        // #1108: fill the shared wide clamp rather than shrink to content —
        // re-applied on every show, not only the first build, the same way
        // `on_active_show` re-pushes the card's height cap.
        Page::Workspaces => apply_workspaces_width_cap(panel),
        _ => {}
    }
}

/// Trigger `panel`'s built Stats page to re-apply its own pending scroll
/// target (#516). A no-op if the page was never opened on this monitor yet
/// (not in `panel.stack` — `gtk::Stack::child_by_name` returns `None`, e.g.
/// the drawer just opened straight to a different page).
///
/// Routes through `gtk::Widget::activate_action` on the page widget itself
/// rather than a monitor-keyed registry here: `panels::stats::panel_stats`
/// installs a `"stats"`-prefixed action group carrying a `"scroll"` action on
/// the widget it returns, so this only needs the `gtk::Widget` `crate::panels`
/// already handed back — no need for `modal.rs` to track per-monitor
/// Stats-page state of its own. This monitor's key rides along as the action's
/// string parameter (#542), since `panels::stats` keys its pending-scroll map
/// per monitor. An `Err` here would mean that action group somehow wasn't
/// installed, which shouldn't happen for the real Stats page; logged rather than
/// ignored so a future regression there isn't silent.
fn apply_stats_scroll(panel: &ModalPanel) {
    let Some(widget) = panel.stack.child_by_name(Page::Stats.stack_name()) else {
        return;
    };
    let key = monitor_key(&panel.geometry.monitor);
    if let Err(e) = widget.activate_action("stats.scroll", Some(&key.to_variant())) {
        tracing::debug!(error = %e, "modal: stats scroll action activation failed");
    }
}

/// Bound `panel`'s card to the screen: set its page scroller's
/// `max_content_height` to this monitor's live
/// [`BarGeometry::available_card_height`] (#1728).
///
/// The budget is #701's, which used to have exactly one consumer — the Stats
/// page, through a `"stats.max-height"` action into a `ScrolledWindow` of its
/// own — so every other page, plugin pages included, could grow the card past
/// the bottom of the output with nothing below the edge reachable (Network with
/// a container fleet's interfaces, #1728). It is now the drawer's, applied once
/// to the [`ModalPanel::scroller`] every page sits in, and no page has to know
/// about the screen. A page that fits never reaches the cap, so it never
/// scrolls; one that would run off the screen stops at it and scrolls.
///
/// The number is plain logical pixels and must **not** go through [`scale`].
/// That was the #701 bug in miniature — the old 560 was a design-baseline
/// number that legitimately needed scaling, this one is already measured on
/// the real screen, and scaling it again would double-count the font factor
/// (#787 took the same call for the Stats-only copy).
///
/// Pushed on every show ([`on_active_show`]), and again when the surface maps
/// ([`wire_recenter_on_map`]) and when the bar's geometry changes under an open
/// drawer ([`wire_recenter_on_bar_geometry`]) — never handed to [`build_page`]
/// or cached, because both of its inputs (the monitor's height across a kanshi
/// mode switch, the bar's thickness) can change under a page that was built
/// once.
fn apply_card_height_cap(panel: &ModalPanel) {
    // Only a Left/Right bar's main-axis margin lands on the vertical axis, and
    // `available_card_height` ignores this argument for a Top/Bottom bar — so
    // skip the solve there rather than pay `live_main_margin`'s GTK measure on
    // the one bar edge the shell actually ships (`main.rs`'s `BAR_EDGE`).
    let main_margin = if panel.geometry.horizontal() {
        0
    } else {
        live_main_margin(panel)
    };
    panel
        .scroller
        .set_max_content_height(panel.geometry.available_card_height(main_margin));
}

/// Make the Workspaces page's own `AdwClamp` *fill* its cap (#1108, Annika on
/// the issue 15:01Z: "680 cap sounds fine if used" — the page was shrinking to
/// its content's natural width instead of reaching the ceiling it's already
/// clamped to, so the drawer read noticeably narrower than the Stats multicolumn
/// page even though both share the same `finish_page_clamped` call).
/// [`crate::components::layout::set_page_width`] pushes a **minimum** width
/// request matching the ceiling onto the clamp — the same seam
/// [`build_positioner`] already uses to floor the drawer at its narrow-page
/// minimum — and moves the ceiling with it. Re-applied on every show (not only
/// first build) — a no-op if the page was never opened on this monitor yet,
/// exactly like [`apply_stats_scroll`].
///
/// **Which width** is the page's own ceiling, read straight back off the clamp
/// (#1219, and #1225's review, MEDIUM 3). `panels::workspaces`' binding is the
/// only writer of that ceiling — `workspaces_page_width(columns)` on every model
/// revision, so one monitor asks for the ordinary 680-px drawer and three for
/// Annika's 960 — and this floors the page at whatever it currently says. There
/// is deliberately **no** second copy of the number for this function to read:
/// the cell #1219 first shipped could be (and measurably was) a `MainContext`
/// turn behind on the very first show, because `ensure_page` → `on_page_show` →
/// `present()` is one synchronous call stack and `bind` applies on the next turn.
/// Pushing `DRAWER_MAX_WIDTH_WIDE` here instead would silently undo #1219 on
/// every show, since the floor wins over the page's own narrower request.
///
/// This cap and [`apply_workspace_edit_width_cap`] are no longer the *same*
/// number: since #1220 the Edit form takes [`EDIT_FORM_WIDTH`] whatever the page
/// measures, so ✎ from a 680/732-px page widens the drawer. That is #1108's
/// no-jump contract relaxed on purpose — Annika, #1219, 2026-09-13: *"Slight jump
/// in edit form is ok."*
///
/// Needs no action-group cooperation from `panels::workspaces`:
/// `panels::panel_workspaces` returns the `AdwClamp` itself —
/// `finish_page_clamped`'s `clamp.upcast()`, with nothing wrapped around it —
/// so the widget `ensure_page` stashed in `panel.stack` under
/// `Page::Workspaces.stack_name()` *is* the clamp, and can be resized
/// directly by downcasting it back.
fn apply_workspaces_width_cap(panel: &ModalPanel) {
    let Some(widget) = panel.stack.child_by_name(Page::Workspaces.stack_name()) else {
        return;
    };
    let Ok(clamp) = widget.downcast::<adw::Clamp>() else {
        tracing::debug!("modal: workspaces page child is not an AdwClamp");
        return;
    };
    fill_page_to_its_cap(&clamp);
}

/// The width floor for the Workspaces **Edit** sub-page (#1108 × #1071 phase 4,
/// re-aimed by #1220).
///
/// Without *a* floor the sub-page is sized by whatever its content asks for as a
/// **minimum** — `panels::workspace_edit`'s body scroller is
/// `hscrollbar_policy: Never` with `propagate_natural_width` unset, so it reports
/// its child's minimum as both min and natural — and that minimum is the 418-px
/// form with a ~150-px apps column Annika screenshotted on #1220.
///
/// A separate function rather than a parameter on
/// [`apply_workspaces_width_cap`] because the two children are different shapes.
/// That one's child is `finish_page_clamped`'s `adw::Clamp` directly, so it can
/// be floored at its own ceiling; this one's is
/// `panels::workspace_edit::edit_slot`'s bind container — a `gtk::Box` whose
/// child is rebuilt per selection — so there is no clamp to read a ceiling off,
/// and the request goes on the box that holds it.
///
/// **The width is [`EDIT_FORM_WIDTH`], not the page's** (#1220). #1108 tied the
/// two together so the drawer would not jump on ✎, but #1219 then made the page
/// as narrow as 680 and a 680-px form is the bug. The form inside the slot clamps
/// itself to the same constant, so the two halves still agree; what they no
/// longer agree with is the page behind them, and that jump is accepted (Annika,
/// #1219, 2026-09-13: *"Slight jump in edit form is ok."*).
///
/// Reached through **one** route: [`switch_to_workspace_edit`] — the ✎ button,
/// the only place `Active::WorkspaceEdit` is ever constructed — which calls
/// `on_active_show`, whose `Active::WorkspaceEdit` arm calls this. Worth
/// spelling out because until #1225's review `switch_to_workspace_edit` called
/// `set_stack_active` alone, so in production this cap never ran at all and the
/// form sat at its minimum. [`show_panel_active`] also routes through
/// `on_active_show`, but its own two call sites (`open_plugin_by_key`,
/// `show_panel`) only ever pass `Active::Plugin`/`Active::Builtin`, so it never
/// actually reaches this arm.
fn apply_workspace_edit_width_cap(panel: &ModalPanel) {
    let Some(widget) = panel.stack.child_by_name(WORKSPACE_EDIT_STACK_CHILD) else {
        return;
    };
    widget.set_size_request(scale(EDIT_FORM_WIDTH), -1);
}

#[cfg(test)]
mod tests {
    use super::{
        CARD_CHROME_VERTICAL, DRAWER_PAGE, EAGER_PAGES, MIN_CARD_HEIGHT, Page, Signal,
        clamp_card_height, clamp_main_margin, close_all, drawer_page_state,
        reset_drawer_page_states,
    };
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    /// The battery-history gate (#1662) opens for the Power page and no other,
    /// and `recompute_gates` sets it: it is in [`super::GateId::ALL`].
    ///
    /// **Falsified** by widening `uses_battery_history` (say, to `PowerMenu`)
    /// or by dropping `Power` from `GateId::ALL`.
    #[test]
    fn the_battery_history_gate_is_the_power_page() {
        use super::GateId;
        for page in Page::ALL {
            assert_eq!(
                GateId::Power.matches(page),
                page == Page::Power,
                "{page:?} and the battery-history gate"
            );
        }
        assert!(
            GateId::ALL.contains(&GateId::Power),
            "recompute_gates never sets a gate missing from GateId::ALL"
        );
    }

    // These are pure-logic guards for the lazy drawer-page registry (#231).
    // The two properties that _cannot_ be regressed silently are covered by the
    // compiler, not a test:
    //   * `build_page` is an exhaustive `match Page { … }` with no wildcard, so
    //     adding a `Page` variant fails to compile until it has a build arm —
    //     a new page can never skip lazy registration.
    //   * `set_stack_active` is the only caller of `stack.set_visible_child_name`
    //     and always `ensure_page`s a built-in first (the plugin child is added
    //     eagerly and always exists), so no route reaches an unbuilt page.
    //     `set_stack_page` is a thin built-in wrapper over it (#349 PR2).
    // What's left to guard at runtime is the *stack-name keyspace* that
    // `ensure_page` uses with `gtk::Stack::child_by_name` to decide "already
    // built?". GTK-level idempotence of `ensure_page` needs a display server;
    // the trollshell binary has no `system-tests`/xvfb harness, so that stays
    // build- + live-verify-covered.

    /// Tripwire: growing the enum without updating `ALL` (and consciously
    /// revisiting the lazy registry that keys off `stack_name`) should trip
    /// here. `ALL` backs the `from_stack_name` reverse lookup used by
    /// deep-links and the niri command surface.
    #[test]
    fn all_has_stable_count() {
        // 16 core pages + the 5 per-resource `Stats*` split variants (#508
        // restored #307's split alongside the combined page). The 16th is
        // `Workspaces` (#1071 phase 1).
        assert_eq!(Page::ALL.len(), 21);
    }

    /// #1071 phase 1: adding `Page::Workspaces` must *append* to the page set,
    /// not reshuffle it. `ALL` is the only ordered artifact the drawer has —
    /// `EAGER_PAGES` is empty and `build_pages_stack` adds children in
    /// first-open order — so "the other pages' order is undisturbed" is a
    /// statement about this array and no other.
    ///
    /// Spelled as the pre-#1071 list rather than `ALL.len() - 1` so a reorder
    /// that keeps the count fails here too.
    #[test]
    fn the_pre_existing_pages_keep_their_order() {
        const BEFORE: [Page; 20] = [
            Page::Media,
            Page::Network,
            Page::Vpn,
            Page::Connections,
            Page::Bluetooth,
            Page::Stats,
            Page::StatsCpu,
            Page::StatsMemory,
            Page::StatsGpu,
            Page::StatsDisks,
            Page::StatsServices,
            Page::Audio,
            Page::Power,
            Page::PowerMenu,
            Page::Notifications,
            Page::Appearance,
            Page::Displays,
            Page::Clipboard,
            Page::Calendar,
            Page::Settings,
        ];
        let surviving: Vec<Page> = Page::ALL
            .into_iter()
            .filter(|p| *p != Page::Workspaces)
            .collect();
        assert_eq!(surviving, BEFORE);
        assert!(
            Page::ALL.contains(&Page::Workspaces),
            "the Workspaces page must be in ALL or `from_stack_name` can never \
             resolve its `open-page` token"
        );
    }

    /// Each page's `stack_name` is the key `ensure_page` hands to
    /// `child_by_name`. If two pages shared a token, the lazy path would treat
    /// the second as already built and never construct it. Guard every token is
    /// distinct and non-empty.
    #[test]
    fn stack_names_are_unique_and_nonempty() {
        let mut seen = HashSet::new();
        for page in Page::ALL {
            let name = page.stack_name();
            assert!(!name.is_empty(), "{page:?} has an empty stack name");
            assert!(seen.insert(name), "duplicate stack name {name:?}");
        }
        assert_eq!(seen.len(), Page::ALL.len());
    }

    /// `stack_name` ⇄ `from_stack_name` round-trips for every page, so the
    /// reverse lookup resolves exactly the pages the registry can build and
    /// `ALL` stays consistent with the `stack_name` mapping.
    #[test]
    fn stack_name_round_trips() {
        for page in Page::ALL {
            assert_eq!(Page::from_stack_name(page.stack_name()), Some(page));
        }
    }

    /// An unknown token resolves to `None` — no accidental catch-all that would
    /// map a bad deep-link to some default page.
    #[test]
    fn from_stack_name_rejects_unknown() {
        assert_eq!(Page::from_stack_name("does-not-exist"), None);
    }

    /// #1108 follow-up: with the bar chip gone, the `open-page` command-surface
    /// verb (`commands.rs`'s only lookup for the string it gets off the wire —
    /// `Page::from_stack_name(name)`, feeding `open_focused_page`) is the sole
    /// remaining reachability path to the Workspaces page. `stack_name_round_trips`
    /// above already proves this for every page in `ALL`; this one is spelled out
    /// with the literal `"workspaces"` token so a regression there names this page
    /// specifically, matching the etc/ keybind sample line's argument.
    #[test]
    fn open_page_token_reaches_workspaces() {
        assert_eq!(Page::from_stack_name("workspaces"), Some(Page::Workspaces));
    }

    /// Centering a mid-screen chip: the card's center lands on `center`. With
    /// `chrome_end` inset, the margin is `screen - center - chrome_end -
    /// card/2`, well inside the clamp bounds.
    #[test]
    fn clamp_main_margin_centers_mid_screen() {
        // 1920 wide, chip centered at 960, 680-wide card, 20/15 chrome.
        // desired = 1920 - 960 - 15 - 340 = 605; footprint = 680+20+15 = 715;
        // max = 1920 - 715 = 1205; 605 is within [0, 1205].
        assert_eq!(clamp_main_margin(1920, 960, 680, 20, 15), 605);
    }

    /// The card can't fall off the trailing edge: a chip near the leading
    /// screen edge would want a margin larger than `max`, so it clamps flush.
    #[test]
    fn clamp_main_margin_clamps_to_trailing_edge() {
        // center = 0 → desired = 1920 - 0 - 15 - 340 = 1565, but
        // max = 1920 - 715 = 1205, so it clamps down to 1205.
        assert_eq!(clamp_main_margin(1920, 0, 680, 20, 15), 1205);
    }

    /// The card can't fall off the leading edge: a chip past the trailing edge
    /// would want a negative margin, so it clamps to 0 (flush).
    #[test]
    fn clamp_main_margin_clamps_to_leading_edge() {
        // center = 1920 → desired = 1920 - 1920 - 15 - 340 = -355 → 0.
        assert_eq!(clamp_main_margin(1920, 1920, 680, 20, 15), 0);
    }

    /// The #442 crux: a stale `main_extent` (the pre-mode-switch resolution)
    /// yields a *different* margin than the live one for the same chip and card
    /// — which is exactly the misplacement a size snapshotted at install caused
    /// after a kanshi mode switch. Re-reading it live on every call fixes it;
    /// #600 only changed *which* live surface it is read from (the bar's, which
    /// the compositor reconfigures on a mode switch just like the monitor),
    /// never the liveness itself.
    #[test]
    fn clamp_main_margin_tracks_screen_extent() {
        // Same chip (center = 960) and card (680, chrome 20/15) on two screen
        // widths. The old (1920) and new (2560) resolutions place the card's
        // trailing margin differently — proving the value flows from the live
        // `main_extent`, so a stale one misplaces the card.
        let at_1920 = clamp_main_margin(1920, 960, 680, 20, 15);
        let at_2560 = clamp_main_margin(2560, 960, 680, 20, 15);
        assert_ne!(at_1920, at_2560);
        // +640 wider screen shifts the margin from the trailing edge by +640.
        assert_eq!(at_2560 - at_1920, 640);
    }

    /// #600: with the sidebar open, `center` is measured inside a bar surface
    /// that the 320 px leading exclusive zone has both shifted and narrowed.
    /// Solving against the *bar's* extent keeps the card under the chip's real
    /// screen position; solving against the monitor's (the old behaviour) puts
    /// it a full sidebar width to the left.
    #[test]
    fn clamp_main_margin_accounts_for_leading_reservation() {
        // 1920 monitor, sidebar reserving 320 on the left → the bar surface
        // spans [320, 1920), 1600 wide. A chip at screen x = 960 therefore
        // reports center = 640 from `trigger_center`.
        const MONITOR: i32 = 1920;
        const BAR: i32 = 1600;
        const CHIP_SCREEN_X: i32 = 960;
        const CENTER: i32 = CHIP_SCREEN_X - (MONITOR - BAR);
        // The card is laid out from the *screen's* trailing edge (the drawer
        // surface is fullscreen, `exclusive_zone(-1)`), so a margin `m` puts
        // the card's center here:
        let card_center = |m: i32| MONITOR - m - 15 - 680 / 2;

        assert_eq!(
            card_center(clamp_main_margin(BAR, CENTER, 680, 20, 15)),
            CHIP_SCREEN_X
        );
        // Pre-fix: the monitor's extent against a bar-relative center.
        assert_eq!(
            card_center(clamp_main_margin(MONITOR, CENTER, 680, 20, 15)),
            CHIP_SCREEN_X - 320
        );
    }

    /// The sidebar-*closed* common case must not regress: with nothing
    /// reserving leading space the bar surface spans the whole monitor, so
    /// `main_extent` is the monitor extent and the card centers under the chip
    /// for every position the clamp doesn't bite at.
    #[test]
    fn clamp_main_margin_centers_without_reservation() {
        const MONITOR: i32 = 1920;
        const MAX: i32 = MONITOR - (680 + 20 + 15);
        for center in [400, 640, 960, 1200, 1500] {
            let margin = clamp_main_margin(MONITOR, center, 680, 20, 15);
            assert!(margin > 0 && margin < MAX, "clamp bit at center {center}");
            assert_eq!(MONITOR - margin - 15 - 680 / 2, center);
        }
    }

    /// Screen-space center of the card for a given main-axis margin, at the
    /// 1920 px / 680 px card / 15 px trailing-chrome geometry the two #612 tests
    /// below share. The card is laid out from the *screen's* trailing edge (the
    /// drawer surface is fullscreen with `exclusive_zone(-1)`), so this is what
    /// a margin actually means on screen.
    fn card_center_at(margin: i32) -> i32 {
        1920 - margin - 15 - 680 / 2
    }

    /// #612, the trailing-chip case — the one a "just re-run the math with the
    /// new extent" fix gets wrong.
    ///
    /// The drawer can stay open across a sidebar toggle (only via the
    /// `toggle-sidebar` keybind: the fullscreen click-catcher eats every pointer
    /// path), so the card has to be re-placed. The crux is *which* inputs get
    /// refreshed. A chip pinned near the bar's trailing end does not move on
    /// screen when a 320 px leading zone shifts and narrows the bar — but its
    /// bar-relative center, which is what `trigger_center` reports, drops by
    /// exactly that 320. Re-solving the *recorded* center against the *new*
    /// extent therefore moves a card that should have stayed put; only
    /// re-measuring the chip too (what `live_center` does) holds.
    #[test]
    fn recenter_on_zone_change_remeasures_the_trigger() {
        const MONITOR: i32 = 1920;
        const SIDEBAR: i32 = 320;
        const BAR_OPEN: i32 = MONITOR - SIDEBAR;
        // 420 px in from the screen's right edge, in both sidebar states.
        const CHIP_SCREEN_X: i32 = MONITOR - 420;

        // Sidebar closed: the bar spans the monitor, so bar-relative == screen.
        let before = clamp_main_margin(MONITOR, CHIP_SCREEN_X, 680, 20, 15);
        assert_eq!(card_center_at(before), CHIP_SCREEN_X);

        // Sidebar open: bar surface is [320, 1920), so the unmoved chip now
        // reports a center 320 lower. Same card, same screen position.
        let remeasured = clamp_main_margin(BAR_OPEN, CHIP_SCREEN_X - SIDEBAR, 680, 20, 15);
        assert_eq!(card_center_at(remeasured), CHIP_SCREEN_X);
        assert_eq!(
            remeasured, before,
            "the card must not move when the chip didn't"
        );

        // The half-fix: fresh extent, stale center. Lands 320 px of chip
        // displacement onto the card — here clamped flush, 65 px off the chip.
        let stale = clamp_main_margin(BAR_OPEN, CHIP_SCREEN_X, 680, 20, 15);
        assert_ne!(stale, before);
        assert_ne!(card_center_at(stale), CHIP_SCREEN_X);
    }

    /// #612, the leading-chip case — the one that proves the *extent* still has
    /// to be re-read as well, so the fix is "re-measure both", not "re-measure
    /// the chip instead".
    ///
    /// A chip pinned near the bar's leading end keeps the same bar-relative
    /// center across the zone change (the bar's own layout doesn't move it) but
    /// slides 320 px right on screen with the surface. The card has to follow,
    /// and it is the narrowed extent that carries it there.
    #[test]
    fn recenter_on_zone_change_tracks_the_bar_extent() {
        const MONITOR: i32 = 1920;
        const SIDEBAR: i32 = 320;
        const BAR_OPEN: i32 = MONITOR - SIDEBAR;
        // 400 px in from the bar's leading edge, in both sidebar states.
        const CHIP_BAR_X: i32 = 400;

        let before = clamp_main_margin(MONITOR, CHIP_BAR_X, 680, 20, 15);
        assert_eq!(card_center_at(before), CHIP_BAR_X);

        let after = clamp_main_margin(BAR_OPEN, CHIP_BAR_X, 680, 20, 15);
        assert_eq!(card_center_at(after), CHIP_BAR_X + SIDEBAR);
        assert_eq!(
            after - before,
            -SIDEBAR,
            "the card must follow the chip's new screen position"
        );
    }

    /// The old hardcoded Stats scroll cap (`stats_scrolled(&grid, 560)`),
    /// kept here only as the number the #701 tests measure against. It is not
    /// referenced by any non-test code any more.
    const OLD_STATS_CAP: i32 = 560;

    /// A typical top bar: 0 offset, ~34 logical px thick. The bar's own
    /// `thickness()` is a live measure, so this stands in for it.
    const TOP_BAR: i32 = 34;

    /// #701, the headline case: on a real output the budget is the screen, not
    /// a constant. A 1440-tall panel gives the card ~1386 px — two and a half
    /// times the 560 the page used to clamp itself to, which is why the drawer
    /// scrolled permanently with the bottom half of the screen empty.
    #[test]
    fn clamp_card_height_uses_the_whole_screen() {
        assert_eq!(
            clamp_card_height(1440, TOP_BAR, CARD_CHROME_VERTICAL),
            1440 - TOP_BAR - CARD_CHROME_VERTICAL
        );
        assert!(clamp_card_height(1440, TOP_BAR, CARD_CHROME_VERTICAL) > OLD_STATS_CAP * 2);
    }

    /// Every output the shell plausibly runs on clears the old cap by a wide
    /// margin — including a 768-px netbook panel. That is the bug in one
    /// assertion: no supported screen ever *wanted* 560.
    #[test]
    fn clamp_card_height_beats_the_old_cap_on_every_real_output() {
        for height in [768, 800, 900, 1080, 1200, 1440, 1600, 2160] {
            let budget = clamp_card_height(height, TOP_BAR, CARD_CHROME_VERTICAL);
            assert!(
                budget > OLD_STATS_CAP,
                "{height}px output still capped below the old constant ({budget})"
            );
        }
    }

    /// The #442 liveness crux, restated for the height axis: a stale monitor
    /// height yields a different budget than the live one, so the value has to
    /// be re-read per show (which is what `apply_card_height_cap` does) rather
    /// than captured at `build_page` time. The budget tracks the screen 1:1.
    #[test]
    fn clamp_card_height_tracks_monitor_height() {
        let at_1080 = clamp_card_height(1080, TOP_BAR, CARD_CHROME_VERTICAL);
        let at_1440 = clamp_card_height(1440, TOP_BAR, CARD_CHROME_VERTICAL);
        assert_ne!(at_1080, at_1440);
        assert_eq!(at_1440 - at_1080, 360);
    }

    /// …and the bar's live thickness the same way: a fatter bar (a CSS change,
    /// or a bar inset from the screen edge) gives the card exactly that much
    /// less room.
    #[test]
    fn clamp_card_height_tracks_bar_thickness() {
        let thin = clamp_card_height(1440, 34, CARD_CHROME_VERTICAL);
        let thick = clamp_card_height(1440, 74, CARD_CHROME_VERTICAL);
        assert_eq!(thin - thick, 40);
    }

    /// A Left/Right bar's *thickness* is a width reservation and must never
    /// come off the height — subtracting the perpendicular margin on that axis
    /// too would silently short the budget by a bar's width. What *does* come
    /// off is the card's main-axis centering margin, because
    /// `BarGeometry::main_layer_edge` resolves to `Bottom` for a vertical bar.
    ///
    /// This test previously asserted only the `bar_reserved == 0` case and
    /// described it as the whole rule for a vertical bar, matching the shape
    /// `available_card_height` had. That is the number #793 item 2 objected to:
    /// it passes, and it stands as a green assertion that a left/right bar's
    /// card may use the full screen height — a cap that overflows by the
    /// centering margin for whoever first ships one.
    #[test]
    fn clamp_card_height_reserves_a_vertical_bars_main_margin_not_its_thickness() {
        // Unanchored drawer (the `open_by_key` path): margin 0, so the card
        // really does get the whole screen minus chrome. The one case the old
        // assertion was right about, kept.
        assert_eq!(
            clamp_card_height(1440, 0, CARD_CHROME_VERTICAL),
            1440 - CARD_CHROME_VERTICAL
        );
        // Anchored under a chip partway along the bar: that margin lifts the
        // card off the screen bottom, so it is height the card cannot use.
        let main_margin = 300;
        assert_eq!(
            clamp_card_height(1440, main_margin, CARD_CHROME_VERTICAL),
            1440 - main_margin - CARD_CHROME_VERTICAL
        );
        // Which of the two numbers a vertical bar actually passes is decided in
        // `available_card_height`, and that needs a live monitor plus a mapped
        // bar surface, so it can't be reached from here. This pins the
        // arithmetic it feeds; `clamp_card_height_tracks_bar_thickness` pins
        // the Top/Bottom side of the same choice.
    }

    /// Degenerate input #1: `Monitor::size` reports `(0, 0)` for a monitor GDK
    /// hasn't configured yet. Without the floor this hands
    /// `set_max_content_height` a *negative* value, which GTK reads as "no
    /// maximum" — the silent opposite of a safety net.
    #[test]
    fn clamp_card_height_floors_on_unconfigured_monitor() {
        assert_eq!(
            clamp_card_height(0, TOP_BAR, CARD_CHROME_VERTICAL),
            MIN_CARD_HEIGHT
        );
    }

    /// Degenerate input #2: a bar thick enough to swallow the screen (a tiny
    /// output, or a bar mid-reconfigure reporting a nonsense allocation).
    /// Clamps up to the floor rather than to 0 or below.
    #[test]
    fn clamp_card_height_floors_on_a_screen_swallowing_bar() {
        assert_eq!(
            clamp_card_height(400, 600, CARD_CHROME_VERTICAL),
            MIN_CARD_HEIGHT
        );
        assert_eq!(
            clamp_card_height(240, TOP_BAR, CARD_CHROME_VERTICAL),
            MIN_CARD_HEIGHT
        );
    }

    /// The floor is a floor, never a ceiling, and the result is always a
    /// usable positive cap. Swept across the whole plausible input space plus
    /// both saturating extremes, so no combination can produce a zero, a
    /// negative, or an overflow panic in a debug build.
    ///
    /// The second assertion here used to be `budget == raw.max(MIN_CARD_HEIGHT)`
    /// with `raw` recomputed from the same two `saturating_sub`s — the function
    /// body restated character for character, so it could not fail for any
    /// input (#793 item 4). It is replaced rather than deleted, by properties
    /// that are *consequences* of the implementation instead of a copy of it,
    /// each falsified by a different plausible regression:
    ///
    /// * **Never below the floor** — catches a dropped `.max(MIN_CARD_HEIGHT)`.
    /// * **Never larger than the screen it caps** — the "floor is not a
    ///   ceiling" half. Above the floor the budget must not exceed
    ///   `monitor_height`; a `+` where a `-` belongs fails here and nowhere
    ///   else. Asserted only for `bar_reserved >= 0`: a negative reservation
    ///   would mean the bar handing height *back*, which is not a physically
    ///   meaningful input, and `saturating_sub` legitimately grows the budget
    ///   past the screen for one.
    /// * **Monotone in both arguments** — more screen never yields a smaller
    ///   cap, more reservation never yields a larger one. A swapped
    ///   `saturating_sub` operand order satisfies both assertions above on the
    ///   swept inputs and fails only this one.
    #[test]
    fn clamp_card_height_is_always_a_usable_positive_cap() {
        const HEIGHTS: [i32; 11] = [i32::MIN, -1, 0, 1, 100, 240, 300, 768, 1440, 4320, i32::MAX];
        const RESERVATIONS: [i32; 6] = [i32::MIN, 0, 34, 200, 5000, i32::MAX];

        for height in HEIGHTS {
            for reserved in RESERVATIONS {
                let budget = clamp_card_height(height, reserved, CARD_CHROME_VERTICAL);
                assert!(
                    budget >= MIN_CARD_HEIGHT,
                    "budget {budget} fell below the floor at ({height}, {reserved})"
                );
                assert!(
                    reserved < 0 || budget <= height.max(MIN_CARD_HEIGHT),
                    "budget {budget} exceeds the {height}px screen it is a cap \
                     for, and the floor is not what raised it (reserved {reserved})"
                );
            }
        }

        // Monotone in the screen height. Compares two real outputs against each
        // other rather than either against a recomputed expectation, which is
        // what keeps this independent of the function body.
        for a in HEIGHTS {
            for b in HEIGHTS {
                let (lo, hi) = (a.min(b), a.max(b));
                for reserved in RESERVATIONS {
                    assert!(
                        clamp_card_height(lo, reserved, CARD_CHROME_VERTICAL)
                            <= clamp_card_height(hi, reserved, CARD_CHROME_VERTICAL),
                        "a taller screen ({hi} over {lo}) shrank the cap at \
                         reserved {reserved}"
                    );
                }
            }
        }

        // …and monotone (non-increasing) in what the geometry reserves.
        for a in RESERVATIONS {
            for b in RESERVATIONS {
                let (lo, hi) = (a.min(b), a.max(b));
                for height in HEIGHTS {
                    assert!(
                        clamp_card_height(height, hi, CARD_CHROME_VERTICAL)
                            <= clamp_card_height(height, lo, CARD_CHROME_VERTICAL),
                        "reserving more ({hi} over {lo}) grew the cap at \
                         height {height}"
                    );
                }
            }
        }
    }

    /// #1427: the drawer's half of the page-visibility push is the OR over every
    /// monitor's drawer, and only a *plugin* page counts — a drawer showing a
    /// built-in page, a Workspaces edit form or nothing at all is not showing
    /// the plugin selection, whatever that selection still names.
    ///
    /// **Falsification:** `all` for `any` → the two-monitor row reds; counting
    /// any `Some(_)` → the built-in rows red.
    #[test]
    fn a_plugin_page_is_shown_while_any_drawer_shows_one() {
        use super::{Active, any_shows_a_plugin_page};

        let plugin = Active::Plugin("stats".to_owned());
        let builtin = Active::Builtin(Page::Calendar);
        let edit = Active::WorkspaceEdit("chat".to_owned());

        assert!(!any_shows_a_plugin_page([]), "no drawer at all");
        assert!(!any_shows_a_plugin_page([None, None]), "every drawer shut");
        assert!(
            !any_shows_a_plugin_page([Some(&builtin), Some(&edit)]),
            "a drawer that switched to a built-in page is not showing the plugin's",
        );
        assert!(
            any_shows_a_plugin_page([None, Some(&builtin), Some(&plugin)]),
            "one monitor's drawer showing it is enough",
        );
    }

    /// Tripwire for `build_pages_stack`'s eager set (#231): as of #338 every
    /// Stats page's sparkline history is hoisted into the `sensors` service (the
    /// CPU page's clock aggregate + per-core `MultiSparkline`s were the last
    /// holdout; #336 did Memory/Disks/GPU + the overall CPU-load line), so no
    /// page needs to build eagerly — `EAGER_PAGES` is empty and every page takes
    /// the lazy path. If this fails, a page was silently re-added to
    /// `EAGER_PAGES` without updating the doc comments on
    /// `build_page`/`build_pages_stack` explaining why it can't build lazily.
    #[test]
    fn eager_pages_is_empty() {
        assert_eq!(EAGER_PAGES, [] as [Page; 0]);
    }

    /// #618: after a hot-plug teardown no drawer window exists, so every
    /// surviving `DRAWER_PAGE` state must read `None`. Leaving a connector's
    /// entry latched on a page made `overlays::osd` suppress the volume / mic /
    /// brightness OSD on that output for the rest of the session (it reads the
    /// state as "the drawer already shows this control").
    ///
    /// Drives [`reset_drawer_page_states`] rather than [`close_all`]: the rest
    /// of `close_all` closes GTK windows and reaches into the plugin service
    /// registry (`plugins::set_active_panel` panics if `plugins::service()`
    /// isn't registered), neither of which exists without a display + a booted
    /// `App`. This is the whole `DRAWER_PAGE` half of it, unchanged.
    #[test]
    fn reset_clears_surviving_drawer_page_states() {
        let open = drawer_page_state("DP-1");
        let already_closed = drawer_page_state("HDMI-A-1");
        // A connector-less monitor: keyed by GdkMonitor pointer, so its entry
        // gets pruned — but a subscriber still holds this handle.
        let headless = drawer_page_state("monitor:0x1234");
        open.set(Some(Page::Audio));
        headless.set(Some(Page::Power));

        reset_drawer_page_states();

        assert_eq!(open.get(), None, "connector state stayed latched on a page");
        assert_eq!(already_closed.get(), None);
        assert_eq!(
            headless.get(),
            None,
            "a pruned entry's live handle stayed latched on a page"
        );

        DRAWER_PAGE.with(|map| {
            let map = map.borrow();
            // Connector keys survive the rebuild (subscribers wired up before
            // it must keep working); the unreusable fallback key is pruned.
            assert!(map.contains_key("DP-1"));
            assert!(map.contains_key("HDMI-A-1"));
            assert!(!map.contains_key("monitor:0x1234"));
        });

        // The crux of the OSD chain: a fresh subscriber re-minting this key
        // after the rebuild is handed `None`, not the stale page. (A
        // `Mutable`'s signal re-delivers its current value on subscribe, which
        // is why rebuilding the overlay alone never fixed this.)
        assert_eq!(drawer_page_state("DP-1").get(), None);
    }

    /// Companion to the above, pinning [`close_all`] *itself* rather than the
    /// helper: deleting the `reset_drawer_page_states()` call from `close_all`
    /// would leave the helper-level test green, since the helper would still be
    /// correct in isolation. This is the test that actually fails if the fix is
    /// unwired.
    ///
    /// `close_all` can't run to completion off a booted `App` — it reaches
    /// `plugins::set_active_panel`, which `.expect()`s the plugin service out of
    /// the thread-local registry. That's an ordinary unwinding panic (no profile
    /// sets `panic = "abort"`) raised *after* the `DRAWER_PAGE` reset, and
    /// `PANELS` is empty on a test thread so the drain above it touches no GTK.
    /// Catching it is therefore enough to observe the reset. The caught panic's
    /// message shows up in this test's captured output — that's expected, not a
    /// failure. (No `set_hook` to silence it: the panic hook is process-global
    /// and would race the other tests running in parallel.)
    ///
    /// Degrades gracefully in both directions: if the plugin service ever stops
    /// panicking here, `catch_unwind` simply returns `Ok` and the assert still
    /// holds; if the reset is ever reordered *after* the panicking call, this
    /// fails loudly, which is the point.
    #[test]
    fn close_all_resets_drawer_page_state() {
        // A key of its own, so this can't interact with the helper-level test
        // above when libtest runs both on one thread (`--test-threads=1`), where
        // the `DRAWER_PAGE` thread-local is shared.
        let open = drawer_page_state("DP-9");
        open.set(Some(Page::Audio));

        let _ = std::panic::catch_unwind(close_all);

        assert_eq!(
            open.get(),
            None,
            "close_all left the drawer-page state latched — is it still calling \
             reset_drawer_page_states()?"
        );
    }

    /// A `Waker` whose `wake` re-enters `DRAWER_PAGE` exactly the way a real
    /// subscriber (the OSD) would if woken synchronously: it calls
    /// [`drawer_page_state`], which needs its own `borrow_mut()` of the same
    /// thread-local `RefCell`. Built via `std::task::Wake` rather than a raw
    /// `RawWaker`/`RawWakerVTable` — the workspace forbids `unsafe_code`
    /// project-wide, and `Wake` is the safe, stable way to get a `Waker` from
    /// an `Arc` since Rust 1.68.
    struct ReentrantWaker;

    impl Wake for ReentrantWaker {
        fn wake(self: Arc<Self>) {
            // The key doesn't matter — any key hits the same `DRAWER_PAGE`
            // `RefCell`. What matters is that this runs synchronously, from
            // inside whatever called `Waker::wake`.
            let _ = drawer_page_state("reentrant-probe");
        }
    }

    /// #631, the one site in the sweep with no GTK involved at all: this
    /// function's reentrancy trigger is `futures-signals`' `Waker::wake()`,
    /// called synchronously from `Mutable::set_neq`'s internal `notify` when
    /// a subscriber is registered. That makes it hermetically testable with
    /// nothing but `std::task` — no display, no `App`, no new dependency —
    /// unlike the other eight sites in this sweep, which all need a live GTK
    /// window to prove anything either way.
    ///
    /// This is also the one regression in the sweep that would be silent:
    /// every other test in this module would keep passing while this
    /// function quietly went back to holding `DRAWER_PAGE` borrowed across
    /// `set_neq`, reopening the reentrancy hazard (and, transitively,
    /// weakening the #618 guarantee the surrounding doc comment argues for).
    ///
    /// Mechanics: register `ReentrantWaker` on a fresh signal for one key,
    /// set that key's value so `reset_drawer_page_states`'s own `set_neq`
    /// call is a real change (a no-op `set_neq` never notifies, so this
    /// wouldn't trigger anything), then run the function under
    /// `catch_unwind`. Pre-#631, the outer `borrow_mut()` was still held
    /// when `set_neq` woke `ReentrantWaker` synchronously, and its nested
    /// `drawer_page_state` call hit `BorrowMutError`. Post-#631, `set_neq`
    /// runs with no `DRAWER_PAGE` borrow active at all, so the wake's
    /// re-borrow succeeds.
    ///
    /// Falsified by temporarily reverting `reset_drawer_page_states` to the
    /// pre-#631 shape and rerunning: this doesn't just fail the one
    /// `assert!` — `Mutable`'s internal state uses a `std::sync::Mutex`
    /// alongside the borrow, so the `BorrowMutError` panic unwinds through it
    /// mid-notify and poisons it. `catch_unwind` still catches that first
    /// panic, but the poisoned `Mutable` is still sitting in `DRAWER_PAGE`
    /// afterwards, and when the worker thread later tears down its
    /// thread-locals, dropping it re-panics on the poison — from inside a
    /// destructor, where an escaping panic is fatal. The whole test binary
    /// aborts (`SIGABRT`), not just this test. A stronger falsification than
    /// a clean assertion failure, and the same class of outcome the rest of
    /// this sweep guards against by a different route: an inner panic
    /// escaping through a context that cannot unwind.
    #[test]
    fn reset_drawer_page_states_does_not_reenter_the_borrow() {
        let state = drawer_page_state("reentrant-trigger");
        state.set(Some(Page::Audio));

        let waker = Waker::from(Arc::new(ReentrantWaker));
        let mut cx = Context::from_waker(&waker);
        let mut sig = Box::pin(state.signal());
        // The first poll of a fresh signal always delivers the current value
        // regardless of `changed`, so it takes a second poll (which sees no
        // further change) to actually register the waker for the *next*
        // notify — the one `reset_drawer_page_states`'s `set_neq` will fire.
        loop {
            match sig.as_mut().poll_change(&mut cx) {
                Poll::Ready(Some(_)) => {}
                Poll::Ready(None) => panic!("signal ended before the waker could register"),
                Poll::Pending => break,
            }
        }

        let result = std::panic::catch_unwind(reset_drawer_page_states);

        assert!(
            result.is_ok(),
            "reset_drawer_page_states panicked — a synchronously-woken subscriber \
             re-borrowed DRAWER_PAGE while reset_drawer_page_states was still \
             holding it"
        );
    }
}

/// GTK-level tests for #1108's width-cap mechanism. Split from `mod tests`
/// above (which is plain `#[test]`, no display needed) because these build
/// real `gtk::Widget`s and need `xvfb-run` + `--features system-tests`.
///
/// None of these tests drive a real `Bar`/`BarHandle` through `install` — nothing
/// in this crate's test suite does (see `crates/hytte-ui/src/bar.rs`'s own
/// `BarHandle` test for why: the field is private outside that crate, so
/// only `Bar::new(...).show()` could mint one here, and that needs a whole
/// bar built). A hand-built `ModalPanel` stands in instead: every field
/// these tests' code paths touch (`stack`, `scroller`, `current`, `shown_page`)
/// is real; `geometry`/`window`/`positioner`/`card`/`revealer` are wired to
/// plain, un-parented placeholders that the `Page::Workspaces` arms under test
/// never dereference past what they already tolerate pre-first-map
/// (`reposition_card`'s doc comment covers the same degrade-to-zero case). The
/// #1728 tests at the bottom, which are about the card's real size and
/// scrolling, build theirs from the production card instead (`screen_drawer`).
///
/// Nor do they build the real Workspaces page: `panels::panel_workspaces`
/// pulls `niri`/`config_workspaces`/`workspace_stacks` state out of a
/// registered `Registry`, which `.expect()`s and panics outside a booted
/// `App` — exactly why `panels::workspaces`'s own tests inject signals
/// instead of calling `panel_workspaces` directly. A bare `adw::Clamp`
/// stood in under `Page::Workspaces.stack_name()` is a faithful double: the
/// code under test only ever asks the stack for that name and resizes
/// whatever `AdwClamp` it finds — it doesn't care what's inside.
#[cfg(all(test, feature = "system-tests"))]
mod gtk_tests {
    use super::{
        Active, BarGeometry, ModalPanel, PANELS, Page, drawer_page_state, monitor_key,
        on_page_show, recompute_gates, toggle, toggle_plugin_under,
    };
    use crate::components::layout::{EDIT_FORM_WIDTH, set_page_width, workspaces_page_width};
    use crate::scale::scale;
    use hytte::adw;
    use hytte::gtk::glib;
    use hytte::gtk::{self, prelude::*};
    use hytte::prelude::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    thread_local! {
        static TEST_MONITOR: RefCell<Option<Monitor>> = const { RefCell::new(None) };
    }

    /// A real `Monitor`, captured from a one-shot `App::run` — same pattern
    /// as `widgets::tasks`'s `test_monitor` (see that module's doc comment
    /// for why it's cached rather than re-run per test).
    ///
    /// The app id is this process's own ([`crate::test_support::app_id`]):
    /// with a fixed one, a second test process registering it at the same
    /// moment made `App::run` fail with `NonZeroExit(1)` (#1631).
    fn test_monitor() -> Monitor {
        if let Some(monitor) = TEST_MONITOR.with(|cell| cell.borrow().clone()) {
            return monitor;
        }
        App::new(&crate::test_support::app_id(
            "mov.vibec0re.trollshell.test.modal-workspaces-width",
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

    /// A minimal `ModalPanel` — see the module doc comment for why this
    /// stands in for a real `install`-built one.
    fn harness_panel(monitor: &Monitor) -> Rc<ModalPanel> {
        let key = monitor_key(monitor);
        let stack = gtk::Stack::new();
        let scroller = super::build_page_scroller(&stack);
        Rc::new(ModalPanel {
            window: gtk::Window::new(),
            revealer: gtk::Revealer::new(),
            stack,
            scroller,
            scroll_owner: RefCell::new(None),
            card: gtk::Overlay::new(),
            current: RefCell::new(None),
            positioner: gtk::Box::new(gtk::Orientation::Vertical, 0),
            geometry: BarGeometry {
                edge: Edge::Top,
                offset: 0,
                monitor: monitor.clone(),
                bar_window: gtk::Window::new(),
            },
            anchor: RefCell::new(None),
            shown_page: drawer_page_state(&key),
        })
    }

    /// #1108's core mutation target: `on_page_show`'s `Page::Workspaces` arm
    /// must push a **minimum** width request matching the page's cap onto the
    /// page's own `AdwClamp` on *every* show, not only at first build — filling
    /// the cap instead of shrinking to content. Deleting
    /// `apply_workspaces_width_cap(panel)` from that arm leaves the clamp's width
    /// request at its `adw::Clamp::new()` default (`-1`, meaning "no minimum, size
    /// to content") — red.
    ///
    /// The cap is the clamp's **own** ceiling (#1219, and #1225's review): the
    /// stand-in clamp is given the ceiling `panels::workspaces`' binding would
    /// have set for a three-column page, and the floor has to come back equal to
    /// it. Nothing is published anywhere for this function to read — that
    /// indirection is what could go a `MainContext` turn stale on the first show.
    #[gtk::test]
    fn on_page_show_fills_the_workspaces_clamp_to_the_cap() {
        let monitor = test_monitor();
        let panel = harness_panel(&monitor);
        let clamp = adw::Clamp::new();
        set_page_width(&clamp, workspaces_page_width(3));
        clamp.set_size_request(-1, -1);
        panel
            .stack
            .add_named(&clamp, Some(Page::Workspaces.stack_name()));

        on_page_show(&panel, Page::Workspaces);

        assert_eq!(clamp.width_request(), scale(workspaces_page_width(3)));
    }

    /// #1219: the Workspaces page is floored at **its own ceiling**, whatever
    /// column count its binding put there — so a one-monitor box gets the ordinary
    /// 680-px drawer, not the wide three-column one. All three clamp properties
    /// are asserted, because the floor alone would fight the page's own narrower
    /// ceiling and the ceilings alone would let it shrink to content again.
    ///
    /// And #1220: the Edit sub-page is **not** that number any more. It takes
    /// `EDIT_FORM_WIDTH` at every column count, because following the page put a
    /// 240-px fields column inside a 680-px form and left ~150 px of app list
    /// (Annika's screenshot on #1220). The consequence — ✎ widening the drawer
    /// from a 680/732-px page — is the jump she accepted on #1219.
    ///
    /// **The mutations**: `apply_workspaces_width_cap` pushing
    /// `DRAWER_MAX_WIDTH_WIDE` again instead of reading the clamp reds the one-,
    /// two- and three-column rounds; `apply_workspace_edit_width_cap` going back
    /// to the page's width reds every round but the one where they coincide.
    #[gtk::test]
    fn the_page_fills_its_own_clamp_while_the_edit_form_takes_the_edit_width() {
        let monitor = test_monitor();
        let panel = harness_panel(&monitor);
        let clamp = adw::Clamp::new();
        panel
            .stack
            .add_named(&clamp, Some(Page::Workspaces.stack_name()));
        let slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel
            .stack
            .add_named(&slot, Some(super::WORKSPACE_EDIT_STACK_CHILD));

        for columns in [1usize, 2, 3, 4] {
            let want = scale(workspaces_page_width(columns));
            // What `panels::workspaces`' binding does on a model revision, and the
            // only place this width comes from. The floor is cleared first so the
            // assertion below is about what the cap did, not what this line did.
            set_page_width(&clamp, workspaces_page_width(columns));
            clamp.set_size_request(-1, -1);
            slot.set_size_request(-1, -1);

            on_page_show(&panel, Page::Workspaces);
            super::on_active_show(&panel, &Active::WorkspaceEdit("chat".to_owned()));

            assert_eq!(
                clamp.width_request(),
                want,
                "{columns} columns: the Workspaces page's floor is its own ceiling"
            );
            assert_eq!(
                clamp.maximum_size(),
                want,
                "{columns} columns: the Workspaces page's ceiling, untouched by the cap"
            );
            assert_eq!(
                clamp.tightening_threshold(),
                want,
                "{columns} columns: the ceiling and the threshold must stay equal (#134)"
            );
            assert_eq!(
                slot.width_request(),
                scale(EDIT_FORM_WIDTH),
                "{columns} columns: the Edit sub-page takes its own width, not the \
                 page's — a 680-px form is what #1220 was filed about"
            );
        }
    }

    /// The companion guarantee: every *other* page must keep its natural-width
    /// (shrink-to-content) behaviour untouched — no width-request override at
    /// all. Catches a mutant that force-fills every page rather than gating
    /// on `Page::Workspaces`.
    #[gtk::test]
    fn on_page_show_leaves_other_pages_at_their_natural_width() {
        let monitor = test_monitor();
        let panel = harness_panel(&monitor);
        let clamp = adw::Clamp::new();
        panel
            .stack
            .add_named(&clamp, Some(Page::Settings.stack_name()));

        on_page_show(&panel, Page::Settings);

        assert_eq!(
            clamp.width_request(),
            -1,
            "a page other than Workspaces must not get a width-request override"
        );
    }

    /// #1121 gap D, adopted from the #1113 re-verification: the Edit sub-page
    /// is a **different stack child**, so it needs the same cap or the drawer
    /// jumps narrower the moment the pencil is pressed and back on Save/Cancel
    /// (commit `2ee4e53`). `on_page_show_fills_the_workspaces_clamp_to_the_cap`
    /// above only exercises the `Page` side; nothing covered the `Active` one.
    ///
    /// **The mutation**: dropping `apply_workspace_edit_width_cap(panel)` from
    /// `on_active_show`'s `Active::WorkspaceEdit` arm reds this.
    #[gtk::test]
    fn on_active_show_fills_the_edit_sub_page_to_the_cap() {
        let monitor = test_monitor();
        let panel = harness_panel(&monitor);
        let slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel
            .stack
            .add_named(&slot, Some(super::WORKSPACE_EDIT_STACK_CHILD));

        super::on_active_show(&panel, &Active::WorkspaceEdit("chat".to_owned()));

        assert_eq!(slot.width_request(), scale(EDIT_FORM_WIDTH));
    }

    /// …and the same guarantee **through the route a user actually takes**
    /// (#1225 review, HIGH 2).
    ///
    /// `switch_to_workspace_edit` is the only caller of `Active::WorkspaceEdit`
    /// in the tree — `panels::workspaces`' ✎ button calls it — and until this
    /// round it called `set_stack_active` and nothing else, so
    /// `apply_workspace_edit_width_cap` never ran in production however well the
    /// sibling test above pinned it. The form then sized itself to its own
    /// minimum, which is the 418-px screenshot on #1220: the body scroller is
    /// `hscrollbar_policy: Never` without `propagate_natural_width`, so it reports
    /// its child's minimum as its natural too and nothing widens it.
    ///
    /// Driven through `PANELS` with the drawer open — `current` set *and* the
    /// revealer revealing — because those are gates on that function: it
    /// iterates `live_panels()` and skips any panel whose drawer is not open
    /// ([`super::is_open`]). Measured on the pre-fix code the slot reads `-1`
    /// here.
    ///
    /// **The mutation**: deleting the `on_active_show(&panel, &active)` line from
    /// `switch_to_workspace_edit` reds this and nothing else in the binary.
    #[gtk::test]
    fn the_edit_button_route_applies_the_width_cap() {
        let monitor = test_monitor();
        let key = monitor_key(&monitor);
        let panel = harness_panel(&monitor);
        let slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel
            .stack
            .add_named(&slot, Some(super::WORKSPACE_EDIT_STACK_CHILD));
        // The ✎ button is *on* an open drawer, and `switch_to_workspace_edit`
        // encodes that: a panel showing nothing, or one sliding shut, is left
        // alone.
        *panel.current.borrow_mut() = Some(Active::Builtin(Page::Workspaces));
        panel.revealer.set_reveal_child(true);
        PANELS.with(|panels| {
            panels.borrow_mut().insert(key.clone(), panel.clone());
        });

        super::switch_to_workspace_edit("chat");

        assert_eq!(
            slot.width_request(),
            scale(EDIT_FORM_WIDTH),
            "the ✎ route must floor the Edit sub-page, or the form sizes to its \
             own minimum (#1220)"
        );
        assert_eq!(
            *panel.current.borrow(),
            Some(Active::WorkspaceEdit("chat".to_owned())),
            "…and still switch to it"
        );

        // `PANELS`/`GATES` are process-wide thread-locals shared by every
        // `#[gtk::test]` in this binary.
        PANELS.with(|panels| {
            panels.borrow_mut().remove(&key);
        });
        recompute_gates();
    }

    /// The generic drawer-opening path end to end (#1108 follow-up: the
    /// dedicated workspace-manager bar chip was dropped per Annika's call on
    /// the issue — "the chip can be dropped" — but the page must stay
    /// reachable and the width fill must still hold when it's opened through
    /// the same primitive every remaining chip uses). Calling [`toggle`]
    /// with a plain, chip-less trigger widget must land on `Page::Workspaces`
    /// (not just call *some* toggle) and the page it lands on must carry the
    /// filled-to-cap width request — the same guarantee the old chip-click
    /// test proved, minus the chip: a regression in `toggle`'s own wiring
    /// for this page fails here even if the on-show mechanism above stays
    /// correct in isolation.
    #[gtk::test]
    fn toggle_opens_workspaces_and_fills_the_drawer_to_the_cap() {
        let monitor = test_monitor();
        let key = monitor_key(&monitor);
        let panel = harness_panel(&monitor);
        let stand_in = adw::Clamp::new();
        // The ceiling `panels::workspaces`' binding would have set for a
        // three-column page; the floor under test is read back off it.
        set_page_width(&stand_in, workspaces_page_width(3));
        stand_in.set_size_request(-1, -1);
        panel
            .stack
            .add_named(&stand_in, Some(Page::Workspaces.stack_name()));
        PANELS.with(|panels| {
            panels.borrow_mut().insert(key.clone(), panel.clone());
        });

        // No chip involved — any widget can be a `toggle` trigger (the
        // command-surface / keybind entry points pass no chip at all).
        let trigger = gtk::Button::new();
        toggle(&monitor, Page::Workspaces, &trigger);

        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Builtin(Page::Workspaces)),
            "toggle must open Page::Workspaces"
        );
        let clamp = panel
            .stack
            .child_by_name(Page::Workspaces.stack_name())
            .and_then(|w| w.downcast::<adw::Clamp>().ok())
            .expect("the stand-in clamp is still the visible child");
        assert_eq!(clamp.width_request(), scale(workspaces_page_width(3)));

        // `PANELS`/`GATES`/`DRAWER_PAGE` are process-wide thread-locals
        // shared by every `#[gtk::test]` in this binary (they all run on one
        // thread) — leaving this key behind would leak into whichever test
        // runs next.
        PANELS.with(|panels| {
            panels.borrow_mut().remove(&key);
        });
        recompute_gates();
    }

    /// The battery-history poll's gate (#1662) follows the Power page through
    /// the drawer's own transitions: opened by a chip click it is on, and a
    /// swap to another page in the open drawer turns it off again, before any
    /// retract. Stand-in children under both pages' stack names, as in the
    /// Workspaces tests above, since the real Power page `.expect()`s the
    /// `upower` service.
    ///
    /// **Falsified** by dropping `GateId::Power` from `GateId::ALL` (the first
    /// assertion reds) and by widening `uses_battery_history` to every page
    /// (the second does).
    #[gtk::test]
    fn the_power_page_opens_the_battery_history_gate() {
        let gate = || {
            super::GATES
                .with(|gates| gates.mutable(super::GateId::Power))
                .get()
        };
        let monitor = test_monitor();
        let key = monitor_key(&monitor);
        let panel = harness_panel(&monitor);
        for page in [Page::Power, Page::Audio] {
            panel.stack.add_named(
                &gtk::Box::new(gtk::Orientation::Vertical, 0),
                Some(page.stack_name()),
            );
        }
        PANELS.with(|panels| {
            panels.borrow_mut().insert(key.clone(), panel.clone());
        });
        recompute_gates();
        assert!(!gate(), "no drawer shows the Power page yet");

        let trigger = gtk::Button::new();
        toggle(&monitor, Page::Power, &trigger);
        assert_eq!(*panel.current.borrow(), Some(Active::Builtin(Page::Power)));
        assert!(gate(), "the open Power page reads the battery history");

        toggle(&monitor, Page::Audio, &trigger);
        assert_eq!(*panel.current.borrow(), Some(Active::Builtin(Page::Audio)));
        assert!(!gate(), "a page swapped in over Power stops the reads");

        // Shared thread-locals: leave nothing behind (see the test above).
        *panel.current.borrow_mut() = None;
        panel.window.set_visible(false);
        PANELS.with(|panels| {
            panels.borrow_mut().remove(&key);
        });
        recompute_gates();
    }

    /// Takes the drawers [`the_battery_history_gate_is_the_union_of_every_drawer`]
    /// mounted back out of `PANELS` on drop, so a failing assertion there does
    /// not leave them behind for the next `#[gtk::test]` on this thread (they
    /// all share `PANELS` and `GATES`).
    struct Unmount(Vec<(&'static str, Rc<ModalPanel>)>);

    impl Drop for Unmount {
        fn drop(&mut self) {
            for (key, panel) in &self.0 {
                *panel.current.borrow_mut() = None;
                PANELS.with(|panels| {
                    panels.borrow_mut().remove(*key);
                });
            }
            recompute_gates();
        }
    }

    /// Two drawers: the battery-history gate is the union, so the Power page
    /// open on either monitor keeps the reads going whatever the other shows
    /// (review of #1666). Both orders, so the test does not depend on which
    /// drawer `PANELS` lists first.
    ///
    /// **Falsified** by `recompute_gates` reading one drawer only.
    #[gtk::test]
    fn the_battery_history_gate_is_the_union_of_every_drawer() {
        let gate = || {
            super::GATES
                .with(|gates| gates.mutable(super::GateId::Power))
                .get()
        };
        let monitor = test_monitor();
        let (a, b) = (harness_panel(&monitor), harness_panel(&monitor));
        PANELS.with(|panels| {
            let mut panels = panels.borrow_mut();
            panels.insert("union-a".to_owned(), a.clone());
            panels.insert("union-b".to_owned(), b.clone());
        });
        let _unmount = Unmount(vec![("union-a", a.clone()), ("union-b", b.clone())]);
        for (on_a, on_b) in [(Page::Power, Page::Audio), (Page::Audio, Page::Power)] {
            *a.current.borrow_mut() = Some(Active::Builtin(on_a));
            *b.current.borrow_mut() = Some(Active::Builtin(on_b));
            recompute_gates();
            assert!(
                gate(),
                "Power open on one drawer of two: {on_a:?} / {on_b:?}"
            );
        }
        *a.current.borrow_mut() = None;
        *b.current.borrow_mut() = None;
        recompute_gates();
        assert!(!gate(), "neither drawer shows Power");
    }

    // ── #1667 item 4: the page gates reach their sinks ───────────────────────

    /// What each of [`super::PageGateSinks`]' four callbacks was last told,
    /// `None` until it has been called at all.
    #[derive(Default)]
    struct GateLog {
        netconn: Cell<Option<bool>>,
        app_usage: Cell<Option<bool>>,
        battery_history: Cell<Option<bool>>,
        mpris: Cell<Option<bool>>,
    }

    type Pick = fn(&GateLog) -> &Cell<Option<bool>>;

    /// Run the apply-loops: the sinks are fed by `spawn_local` tasks on the
    /// default main context.
    fn pump() {
        let context = glib::MainContext::default();
        while context.iteration(false) {}
    }

    /// One drawer on `monitor` with a stand-in child for every page the
    /// drive uses, mounted in `PANELS`, plus the page gates installed against a
    /// fresh [`GateLog`]. The [`Unmount`] puts `PANELS` back on drop.
    fn gated_drawer(monitor: &Monitor) -> (Rc<GateLog>, Unmount) {
        // `toggle` finds the drawer by the monitor's own key; leaked once per test.
        let key: &'static str = Box::leak(monitor_key(monitor).into_boxed_str());
        let panel = harness_panel(monitor);
        for page in [
            Page::Connections,
            Page::Stats,
            Page::Media,
            Page::Power,
            Page::Audio,
        ] {
            panel.stack.add_named(
                &gtk::Box::new(gtk::Orientation::Vertical, 0),
                Some(page.stack_name()),
            );
        }
        PANELS.with(|panels| {
            panels.borrow_mut().insert(key.to_owned(), panel.clone());
        });
        let unmount = Unmount(vec![(key, panel)]);
        recompute_gates();
        let log = Rc::new(GateLog::default());
        let sink = |pick: Pick| {
            let log = log.clone();
            Box::new(move |on| pick(&log).set(Some(on))) as Box<dyn FnMut(bool)>
        };
        super::install_page_gates(super::PageGateSinks {
            netconn: sink(|l| &l.netconn),
            app_usage: sink(|l| &l.app_usage),
            battery_history: sink(|l| &l.battery_history),
            mpris: sink(|l| &l.mpris),
        });
        pump();
        (log, unmount)
    }

    /// Open `page` in the drawer, then swap `Audio` in over it: the sink
    /// `pick` names is told `true` and then `false`, and the other three are
    /// never told `true` (their pages are not on screen).
    fn drive_gate(page: Page, pick: Pick, others: [Pick; 3]) {
        let monitor = test_monitor();
        let (log, _unmount) = gated_drawer(&monitor);
        assert_eq!(pick(&log).get(), Some(false), "{page:?}: parked at install");
        let trigger = gtk::Button::new();
        toggle(&monitor, page, &trigger);
        pump();
        assert_eq!(pick(&log).get(), Some(true), "{page:?} reaches its sink");
        for other in others {
            assert_ne!(
                other(&log).get(),
                Some(true),
                "{page:?} opens only its own gate"
            );
        }
        toggle(&monitor, Page::Audio, &trigger);
        pump();
        assert_eq!(
            pick(&log).get(),
            Some(false),
            "{page:?} left parks its sink"
        );
    }

    /// **Falsified** by deleting the `netconn` subscription in
    /// `install_page_gates`.
    #[gtk::test]
    fn the_netconn_gate_reaches_its_sink() {
        drive_gate(
            Page::Connections,
            |l| &l.netconn,
            [|l| &l.app_usage, |l| &l.battery_history, |l| &l.mpris],
        );
    }

    /// **Falsified** by deleting the `app_usage` subscription.
    #[gtk::test]
    fn the_app_usage_gate_reaches_its_sink() {
        drive_gate(
            Page::Stats,
            |l| &l.app_usage,
            [|l| &l.netconn, |l| &l.battery_history, |l| &l.mpris],
        );
    }

    /// **Falsified** by deleting the `battery_history` subscription.
    #[gtk::test]
    fn the_battery_history_gate_reaches_its_sink() {
        drive_gate(
            Page::Power,
            |l| &l.battery_history,
            [|l| &l.netconn, |l| &l.app_usage, |l| &l.mpris],
        );
    }

    /// **Falsified** by deleting the `mpris` subscription (or the media arm of
    /// its OR). The sidebar arm sits behind `plugins::pump`'s private
    /// aggregate and is not reachable from here.
    #[gtk::test]
    fn the_mpris_gate_reaches_its_sink() {
        drive_gate(
            Page::Media,
            |l| &l.mpris,
            [|l| &l.netconn, |l| &l.app_usage, |l| &l.battery_history],
        );
    }

    /// The mpris gate is the OR of the Media page and the sidebar.
    /// **Falsified** by replacing the sidebar arm with `always(false)` or the
    /// `||` with `&&`.
    #[gtk::test]
    fn the_mpris_gate_ors_the_sidebar_with_the_media_page() {
        use crate::plugins::set_slot_visible_for_test as sidebar;
        let monitor = test_monitor();
        let (log, _unmount) = gated_drawer(&monitor);
        let trigger = gtk::Button::new();
        assert_eq!(log.mpris.get(), Some(false), "parked at install");

        sidebar(true);
        pump();
        assert_eq!(log.mpris.get(), Some(true), "sidebar alone opens the gate");
        sidebar(false);
        pump();
        assert_eq!(log.mpris.get(), Some(false), "sidebar closed parks it");

        sidebar(true);
        toggle(&monitor, Page::Media, &trigger);
        pump();
        assert_eq!(log.mpris.get(), Some(true), "both open");
        sidebar(false);
        pump();
        assert_eq!(log.mpris.get(), Some(true), "Media page alone holds it");
        sidebar(true);
        toggle(&monitor, Page::Audio, &trigger);
        pump();
        assert_eq!(log.mpris.get(), Some(true), "sidebar alone holds it");
        sidebar(false);
        pump();
        assert_eq!(log.mpris.get(), Some(false), "both closed");
    }

    // ── #1252: a plugin chip's page opens under the chip ─────────────────────

    /// A [`harness_panel`] mounted in `PANELS` under `key`, with a chip in its
    /// bar and a stand-in plugin page in its stack — one monitor's worth of
    /// drawer for the #1252 tests.
    ///
    /// The chip is the bar window's child, which is all
    /// [`super::panel_under`] matches on: a real bar nests its chips deeper, but
    /// `root()` answers the same window at any depth. The stand-in page is there
    /// because `set_stack_active` names `PLUGIN_STACK_CHILD`, which a real drawer
    /// adds eagerly in `build_pages_stack`.
    fn plugin_drawer(monitor: &Monitor, key: &str) -> (Rc<ModalPanel>, gtk::Button) {
        let panel = harness_panel(monitor);
        panel.stack.add_named(
            &gtk::Box::new(gtk::Orientation::Vertical, 0),
            Some(super::PLUGIN_STACK_CHILD),
        );
        let chip = gtk::Button::new();
        panel.geometry.bar_window.set_child(Some(&chip));
        PANELS.with(|panels| {
            panels.borrow_mut().insert(key.to_owned(), panel.clone());
        });
        (panel, chip)
    }

    /// The widget `panel`'s card is anchored on, if any.
    fn anchored_on(panel: &ModalPanel) -> Option<gtk::Widget> {
        panel
            .anchor
            .borrow()
            .as_ref()
            .and_then(|anchor| anchor.widget.upgrade())
    }

    /// Put `panels` back the way a finished retract leaves them (the harness
    /// wires no `wire_retract_finish`) and take them out of `PANELS`.
    fn drop_plugin_drawers(keys: &[&str], panels: &[&Rc<ModalPanel>]) {
        for panel in panels {
            *panel.current.borrow_mut() = None;
            *panel.anchor.borrow_mut() = None;
            panel.window.set_visible(false);
        }
        PANELS.with(|map| {
            let mut map = map.borrow_mut();
            for key in keys {
                map.remove(*key);
            }
        });
        crate::plugins::set_active_panel(None);
        recompute_gates();
    }

    /// [`toggle_plugin_under`] opens the plugin's page on the drawer hanging
    /// off **the chip's own bar**, anchored on the chip, and a second click on
    /// that chip retracts it — a native chip's toggle, for a plugin chip
    /// (#1252). A chip on no drawer's bar opens nothing and says so.
    ///
    /// Both drawers are opened in turn, each from its own chip, so the drawer
    /// choice cannot pass by `PANELS`' iteration order happening to agree.
    ///
    /// **Falsification:** have `panel_under` return any mounted drawer (the
    /// pre-#1252 "focused, else any" shape) → one of the two rounds reds;
    /// `*panel.anchor.borrow_mut() = None` in place of `set_anchor` (the
    /// `open_plugin_by_key` shape) → the anchor assertion reds; pass
    /// `retract_on_same = false` → the second-click assertion reds.
    #[gtk::test]
    fn a_plugin_page_opens_under_its_chip_on_that_chips_own_drawer() {
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, chip_a) = plugin_drawer(&monitor, "test-1252-a");
        let (b, chip_b) = plugin_drawer(&monitor, "test-1252-b");
        let plugin = Active::Plugin("stats-bar".to_owned());

        for (opened, other, chip) in [(&b, &a, &chip_b), (&a, &b, &chip_a)] {
            assert!(
                toggle_plugin_under(chip.upcast_ref(), "stats-bar"),
                "a chip on a mounted bar resolves to that bar's drawer",
            );
            assert_eq!(*opened.current.borrow(), Some(plugin.clone()));
            assert!(opened.revealer.reveals_child(), "…and the page is revealed");
            assert_eq!(
                anchored_on(opened),
                Some(chip.clone().upcast::<gtk::Widget>()),
                "the card is centred under the chip that was clicked",
            );
            assert_eq!(
                *other.current.borrow(),
                None,
                "the other monitor's drawer stays shut — the page belongs on the \
                 screen that was clicked, whatever has keyboard focus",
            );

            assert!(toggle_plugin_under(chip.upcast_ref(), "stats-bar"));
            assert!(
                !opened.revealer.reveals_child(),
                "a second click on the same chip closes its page, like a native chip",
            );
            // The harness has no `wire_retract_finish`; finish the retract.
            *opened.current.borrow_mut() = None;
        }

        let stray = gtk::Button::new();
        assert!(
            !toggle_plugin_under(stray.upcast_ref(), "stats-bar"),
            "a chip on no drawer's bar resolves to nothing, so the caller falls back",
        );
        assert_eq!(*a.current.borrow(), None);
        assert_eq!(*b.current.borrow(), None);

        drop_plugin_drawers(&["test-1252-a", "test-1252-b"], &[&a, &b]);
    }

    /// #1427: every drawer transition tells the plugin host whether a drawer on
    /// **any** monitor is showing a plugin page, which is what gates the
    /// drawer's selection for the page-visibility push. A built-in page on
    /// another monitor does not clear it; the drawer that showed the plugin's
    /// page switching to a built-in one does — the switch that leaves
    /// `active_panel_id` set, and that a close after it never clears.
    ///
    /// Through the public entry points, so what is pinned is that they reach
    /// `recompute_gates` and that it reaches the host.
    ///
    /// **Falsification:** delete the `set_drawer_panel_shown` call from
    /// `recompute_gates` → the first assertion reds; compute it over the drawer
    /// just transitioned rather than every live one → the second reds.
    #[gtk::test]
    fn the_host_hears_whether_any_drawer_shows_a_plugin_page() {
        use super::toggle_builtin_under;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, chip_a) = plugin_drawer(&monitor, "test-1427-a");
        let (b, chip_b) = plugin_drawer(&monitor, "test-1427-b");
        // A stand-in for the built-in page, so `ensure_page` finds it built and
        // never reaches `panels::workspaces` (which needs the niri service) —
        // `toggle_opens_workspaces_and_fills_the_drawer_to_the_cap`'s shape.
        for panel in [&a, &b] {
            panel
                .stack
                .add_named(&adw::Clamp::new(), Some(Page::Workspaces.stack_name()));
        }

        assert!(toggle_plugin_under(chip_a.upcast_ref(), "stats-1427"));
        assert!(
            crate::plugins::drawer_panel_shown(),
            "a drawer showing a plugin page is reported to the host",
        );

        assert!(toggle_builtin_under(chip_b.upcast_ref(), Page::Workspaces));
        assert!(
            crate::plugins::drawer_panel_shown(),
            "another monitor's built-in page leaves the plugin page on screen",
        );

        // The drawer showing the plugin's page swaps to a built-in one, in place.
        assert!(toggle_builtin_under(chip_a.upcast_ref(), Page::Workspaces));
        assert_eq!(
            *a.current.borrow(),
            Some(Active::Builtin(Page::Workspaces)),
            "precondition: a swap, not a close",
        );
        assert!(
            !crate::plugins::drawer_panel_shown(),
            "no drawer shows a plugin page any more, whatever the selection still names",
        );

        drop_plugin_drawers(&["test-1427-a", "test-1427-b"], &[&a, &b]);
    }

    /// #1427, the chipless paths: every drawer transition that is not a chip
    /// toggle must report the flag too — a plugin opening its own page with no
    /// click behind it (`open_plugin_by_key`), the `open-page` keybind and a
    /// chipless `OpenPage(<built-in>)` (`open_by_key`), and a deep-link switch
    /// (`switch_active`). The test above drives only the chip toggles (#1433
    /// review, LOW 1).
    ///
    /// **Falsification:** delete the `recompute_gates()` at the end of
    /// `open_plugin_by_key` (first assertion reds), `open_by_key` (second) or
    /// `switch_active` (last).
    #[gtk::test]
    fn every_chipless_drawer_path_reports_whether_a_plugin_page_is_shown() {
        use super::{open_on_focused, open_plugin_on_focused, switch_active};

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, _chip) = plugin_drawer(&monitor, "test-1427-r");
        a.stack
            .add_named(&adw::Clamp::new(), Some(Page::Workspaces.stack_name()));

        open_plugin_on_focused(Some("test-1427-r"), "stats-1427-r");
        assert!(
            crate::plugins::drawer_panel_shown(),
            "a plugin opening its own page with no chip behind it",
        );

        open_on_focused(Some("test-1427-r"), Page::Workspaces);
        assert!(
            !crate::plugins::drawer_panel_shown(),
            "the open-page keybind swaps that drawer to a built-in page",
        );

        open_plugin_on_focused(Some("test-1427-r"), "stats-1427-r");
        assert!(
            crate::plugins::drawer_panel_shown(),
            "…and back to the plugin page",
        );

        switch_active(Page::Workspaces);
        assert!(
            !crate::plugins::drawer_panel_shown(),
            "a deep-link switch takes the plugin page off screen",
        );

        drop_plugin_drawers(&["test-1427-r"], &[&a]);
    }

    /// End to end through the **effect broker** (#1252): a click recorded on a
    /// bar plugin's chip, then that plugin's `OpenPage(PluginSelf)`, opens the
    /// page on the chip's drawer under the chip. A click older than the window
    /// does not — the page still opens, flush with the bar's edge as before
    /// #1252, on whichever drawer the unanchored route picks.
    ///
    /// Through `broker_effect` itself, so what is pinned is the broker's own
    /// choice of drawer opener, not a function it might stop calling.
    ///
    /// **Falsification:** hand `broker_open_page_with` the pre-#1252
    /// `crate::modal::open_plugin_on_focused` → the anchored half reds (the page
    /// opens unanchored, possibly on the wrong drawer); have `take_click_origin`
    /// ignore the click's age → the stale half reds.
    #[gtk::test]
    fn a_plugin_chips_click_anchors_the_page_the_broker_opens() {
        use crate::plugins::{CLICK_ORIGIN_WINDOW, broker_own_page_for_test, note_click_origin};
        use hytte_plugin_proto::Mount;
        use std::time::{Duration, Instant};

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, _chip_a) = plugin_drawer(&monitor, "test-1252-broker-a");
        let (b, chip_b) = plugin_drawer(&monitor, "test-1252-broker-b");

        note_click_origin("stats-broker", chip_b.upcast_ref(), None, Instant::now());
        broker_own_page_for_test("stats-broker", Mount::BarRight);
        assert_eq!(
            *b.current.borrow(),
            Some(Active::Plugin("stats-broker".to_owned())),
            "the page opens on the drawer of the bar that was clicked",
        );
        assert_eq!(
            anchored_on(&b),
            Some(chip_b.clone().upcast::<gtk::Widget>()),
            "…under the chip that was clicked",
        );
        assert_eq!(*a.current.borrow(), None);

        // Reset, then a click from well before the window.
        *b.current.borrow_mut() = None;
        *b.anchor.borrow_mut() = None;
        let stale = Instant::now()
            .checked_sub(CLICK_ORIGIN_WINDOW + Duration::from_secs(1))
            .expect("the clock is past the window");
        note_click_origin("stats-broker", chip_b.upcast_ref(), None, stale);
        broker_own_page_for_test("stats-broker", Mount::BarRight);
        let opened: Vec<&Rc<ModalPanel>> = [&a, &b]
            .into_iter()
            .filter(|panel| panel.current.borrow().is_some())
            .collect();
        assert_eq!(opened.len(), 1, "a stale click still opens the page, once");
        assert_eq!(
            anchored_on(opened[0]),
            None,
            "…flush with the bar, not under a chip whose click did not cause it",
        );

        drop_plugin_drawers(&["test-1252-broker-a", "test-1252-broker-b"], &[&a, &b]);
    }

    /// A page already open under its chip that asks for itself again — a
    /// button **inside** the page emitting `OpenPage(PluginSelf)`, as
    /// `hytte-plugin-agents`' roster rows do — stays where it is: open, on the
    /// same drawer, under the same chip (#1252 review, MEDIUM). The drawer page's
    /// own events record no click origin, so before the fix this took the
    /// unanchored route and the card jumped to the bar's trailing corner.
    ///
    /// A second drawer is mounted, with its bar elsewhere, so "stays on the same
    /// drawer" is not satisfied by there being only one: the unanchored route
    /// picks niri's focused output, else any drawer.
    ///
    /// **Falsification:** delete the `reshow_plugin_if_open` early return from
    /// `open_own_page_in_drawer` → the anchor assertion reds (the reviewer's
    /// `left: None, right: Some(GtkButton)` on the first cut of this PR).
    #[gtk::test]
    fn an_in_page_reopen_keeps_the_open_card_under_its_chip() {
        use crate::plugins::broker_own_page_for_test;
        use hytte_plugin_proto::Mount;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, _chip_a) = plugin_drawer(&monitor, "test-1252-keep-a");
        let (b, chip_b) = plugin_drawer(&monitor, "test-1252-keep-b");
        assert!(toggle_plugin_under(chip_b.upcast_ref(), "keep"));

        // The open page re-emits `OpenPage(PluginSelf)`; no chip click behind it.
        broker_own_page_for_test("keep", Mount::BarRight);
        let (b_open, b_anchor) = (b.revealer.reveals_child(), anchored_on(&b));
        let a_current = a.current.borrow().clone();
        drop_plugin_drawers(&["test-1252-keep-a", "test-1252-keep-b"], &[&a, &b]);

        assert!(b_open, "the page stays open");
        assert_eq!(
            b_anchor,
            Some(chip_b.upcast::<gtk::Widget>()),
            "…under its chip, not jumped to the bar's trailing corner",
        );
        assert_eq!(a_current, None, "…and no second drawer opens elsewhere");
    }

    /// …but only a page that is **showing** is re-shown in place. A drawer
    /// mid-retract still has its page in `current` until `wire_retract_finish`
    /// runs; a page asked for then must open again, not be "re-shown" into a
    /// drawer that is sliding shut (#1252 review fix round).
    ///
    /// **Falsification:** drop the `reveals_child()` term from
    /// `reshow_plugin_if_open` → the request is swallowed by the closing drawer
    /// and this reds.
    #[gtk::test]
    fn a_page_asked_for_while_its_drawer_retracts_opens_again() {
        use crate::plugins::broker_own_page_for_test;
        use hytte_plugin_proto::Mount;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (b, chip_b) = plugin_drawer(&test_monitor(), "test-1252-retracting");
        assert!(toggle_plugin_under(chip_b.upcast_ref(), "retracting"));
        // Second click: the retract starts. The harness wires no
        // `wire_retract_finish`, so `current` still names the page — exactly
        // the mid-animation state.
        assert!(toggle_plugin_under(chip_b.upcast_ref(), "retracting"));
        assert!(
            !b.revealer.reveals_child(),
            "premise: the drawer is closing"
        );

        broker_own_page_for_test("retracting", Mount::BarRight);
        let revealed = b.revealer.reveals_child();
        drop_plugin_drawers(&["test-1252-retracting"], &[&b]);
        assert!(
            revealed,
            "a page asked for while its drawer closes opens again"
        );
    }

    /// A chip clicked while its drawer **retracts** reopens it, under that
    /// chip. `toggle_panel` used to read the closing drawer as open on that
    /// chip's page — `current` still names it until `wire_retract_finish`
    /// runs — and retract it a second time, a no-op, so the click was lost.
    /// The harness wires no `wire_retract_finish`, which is exactly that
    /// mid-animation state.
    ///
    /// **Falsification:** drop the `reveals_child()` term from `toggle_panel`'s
    /// read of `current` → the third click retracts again and this reds.
    #[gtk::test]
    fn a_chip_clicked_while_its_drawer_retracts_reopens_it() {
        use super::toggle_builtin_under;

        const KEY: &str = "test-retract-same-chip";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (panel, chip) = builtin_drawer(&test_monitor(), KEY);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };

        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert!(
            !panel.revealer.reveals_child(),
            "premise: the drawer is closing"
        );
        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Builtin(Page::Audio)),
            "premise: …with its page still recorded",
        );

        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert!(
            panel.revealer.reveals_child(),
            "the click reopens the closing drawer"
        );
        assert_eq!(*panel.current.borrow(), Some(Active::Builtin(Page::Audio)));
        assert_eq!(anchored_on(&panel), Some(chip.upcast::<gtk::Widget>()));
    }

    /// **Another** chip clicked while the drawer retracts opens its own page,
    /// revealed and under that chip. `toggle_panel` used to take the in-place
    /// swap arm for it: the stack switched to the new page inside a drawer
    /// that went on closing, so the page never showed.
    ///
    /// Two chips on one bar, so the anchor tells the arms apart too: the swap
    /// keeps the card under the chip it opened from, the closed arm centres it
    /// under the one just clicked.
    ///
    /// **Falsification:** drop the `reveals_child()` term from `toggle_panel`'s
    /// read of `current` → the swap arm runs, the drawer stays shut and this
    /// reds.
    #[gtk::test]
    fn another_chip_clicked_while_the_drawer_retracts_opens_its_page() {
        use super::toggle_builtin_under;

        const KEY: &str = "test-retract-other-chip";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (panel, chip_a) = builtin_drawer(&test_monitor(), KEY);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        // `builtin_drawer` makes its one chip the bar's whole child; put a
        // second one beside it.
        let chip_b = gtk::Button::new();
        let chips = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        panel.geometry.bar_window.set_child(Some(&chips));
        chips.append(&chip_a);
        chips.append(&chip_b);

        assert!(toggle_builtin_under(chip_a.upcast_ref(), Page::Audio));
        assert!(toggle_builtin_under(chip_a.upcast_ref(), Page::Audio));
        assert!(
            !panel.revealer.reveals_child(),
            "premise: the drawer is closing"
        );

        assert!(toggle_plugin_under(chip_b.upcast_ref(), "retract-b"));
        assert!(
            panel.revealer.reveals_child(),
            "the other chip's page opens rather than riding the closing drawer shut",
        );
        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Plugin("retract-b".to_owned()))
        );
        assert_eq!(
            anchored_on(&panel),
            Some(chip_b.upcast::<gtk::Widget>()),
            "…centred under the chip that was clicked",
        );
    }

    /// The click origin is **per plugin id**: plugin A's chip click does not
    /// anchor plugin B's page, even when B opens it within the window (#1252
    /// review, LOW 3a). B's page opens, unanchored.
    ///
    /// **Falsification:** key the origin store by one global slot (`""`) → this
    /// reds (B's page lands under A's chip).
    #[gtk::test]
    fn another_plugins_click_does_not_anchor_this_plugins_page() {
        use crate::plugins::{broker_own_page_for_test, note_click_origin};
        use hytte_plugin_proto::Mount;
        use std::time::Instant;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (b, chip_b) = plugin_drawer(&test_monitor(), "test-1252-other");
        note_click_origin("plugin-a", chip_b.upcast_ref(), None, Instant::now());
        broker_own_page_for_test("plugin-b", Mount::BarRight);
        let (opened, anchor) = (b.current.borrow().clone(), anchored_on(&b));
        drop_plugin_drawers(&["test-1252-other"], &[&b]);

        assert_eq!(opened, Some(Active::Plugin("plugin-b".to_owned())));
        assert_eq!(
            anchor, None,
            "plugin a's click must not anchor plugin b's page"
        );
    }

    /// A recent click whose chip is on **no** drawer's bar — rooted, but in some
    /// other window — still opens the page, by the unanchored route, rather
    /// than nothing (#1252 review, LOW 3b): `toggle_plugin_under`'s `false` is
    /// the broker's cue to fall back, not a no-op.
    ///
    /// **Falsification:** ignore the `false` (`&& (toggle_plugin_under(..) ||
    /// true)`) → nothing opens and this reds.
    #[gtk::test]
    fn a_recent_click_off_every_bar_still_opens_the_page() {
        use crate::plugins::{broker_own_page_for_test, note_click_origin};
        use hytte_plugin_proto::Mount;
        use std::time::Instant;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (b, _chip_b) = plugin_drawer(&test_monitor(), "test-1252-fallback");
        let stray_window = gtk::Window::new();
        let stray = gtk::Button::new();
        stray_window.set_child(Some(&stray));
        note_click_origin("fallback", stray.upcast_ref(), None, Instant::now());
        broker_own_page_for_test("fallback", Mount::BarRight);
        let (opened, anchor) = (b.current.borrow().clone(), anchored_on(&b));
        drop_plugin_drawers(&["test-1252-fallback"], &[&b]);
        stray_window.destroy();

        assert_eq!(
            opened,
            Some(Active::Plugin("fallback".to_owned())),
            "a chip on no drawer's bar falls back to the unanchored open",
        );
        assert_eq!(anchor, None, "…unanchored, as before #1252");
    }

    // ── #1413: a plugin chip's built-in page opens under the chip ────────────

    /// A [`plugin_drawer`] whose stack also carries a stand-in `Page::Audio`
    /// child, so a built-in page can be shown on it without building the real
    /// Audio panel (which wants the pipewire service registered). The same
    /// stand-in shape `toggle_opens_workspaces_and_fills_the_drawer_to_the_cap`
    /// uses: `ensure_page` builds nothing for a name the stack already has.
    fn builtin_drawer(monitor: &Monitor, key: &str) -> (Rc<ModalPanel>, gtk::Button) {
        let (panel, chip) = plugin_drawer(monitor, key);
        panel.stack.add_named(
            &gtk::Box::new(gtk::Orientation::Vertical, 0),
            Some(Page::Audio.stack_name()),
        );
        (panel, chip)
    }

    /// [`drop_plugin_drawers`] when dropped — so a #1413 test that fails
    /// half-way still takes its drawers out of `PANELS`, rather than leaving
    /// them for whichever test runs next on this thread to open its page on
    /// (every `#[gtk::test]` here shares that thread-local).
    struct Mounted {
        keys: &'static [&'static str],
        panels: Vec<Rc<ModalPanel>>,
    }

    impl Drop for Mounted {
        fn drop(&mut self) {
            let panels: Vec<&Rc<ModalPanel>> = self.panels.iter().collect();
            drop_plugin_drawers(self.keys, &panels);
        }
    }

    /// Of `panels`, the ones showing anything, with their anchors.
    fn shown(panels: &[&Rc<ModalPanel>]) -> Vec<(Option<Active>, Option<gtk::Widget>)> {
        panels
            .iter()
            .filter(|panel| panel.current.borrow().is_some())
            .map(|panel| (panel.current.borrow().clone(), anchored_on(panel)))
            .collect()
    }

    /// End to end through the **effect broker** (#1413): a click recorded on a
    /// bar plugin's chip, then that plugin's `OpenPage(Audio)` — a *built-in*
    /// page — opens Audio on the chip's drawer, centred under the chip, the way
    /// the native volume chip's own `toggle(monitor, Page::Audio, &chip)` does;
    /// and a second click on that chip with Audio open closes it, as a second
    /// click on the native chip would (the toggle `toggle_plugin_under` runs
    /// for a plugin's own page, #1252).
    ///
    /// Both drawers are opened in turn, each from its own chip, so the drawer
    /// choice cannot pass by `PANELS`' iteration order happening to agree.
    ///
    /// **Falsification:** have `open_builtin_page` skip the hand-off and call
    /// `modal::open_on_focused` straight away (the pre-#1413 arm) → the anchor
    /// assertion reds, and one of the two rounds opens on the wrong drawer; run
    /// the anchored route through `toggle_panel(…, false)` → the second-click
    /// assertion reds.
    #[gtk::test]
    fn a_plugin_chips_click_opens_a_builtin_page_under_the_chip() {
        use crate::plugins::effects::broker_page_for_test;
        use crate::plugins::note_click_origin;
        use hytte_plugin_proto::{Mount, Page as WirePage};
        use std::time::Instant;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, chip_a) = builtin_drawer(&monitor, "test-1413-builtin-a");
        let (b, chip_b) = builtin_drawer(&monitor, "test-1413-builtin-b");
        let _mounted = Mounted {
            keys: &["test-1413-builtin-a", "test-1413-builtin-b"],
            panels: vec![a.clone(), b.clone()],
        };

        for (opened, other, chip) in [(&b, &a, &chip_b), (&a, &b, &chip_a)] {
            note_click_origin("mixer", chip.upcast_ref(), None, Instant::now());
            broker_page_for_test("mixer", WirePage::Audio, Mount::BarRight);
            assert_eq!(
                *opened.current.borrow(),
                Some(Active::Builtin(Page::Audio)),
                "the built-in page opens on the drawer of the bar that was clicked",
            );
            assert!(opened.revealer.reveals_child(), "…and is revealed");
            assert_eq!(
                anchored_on(opened),
                Some(chip.clone().upcast::<gtk::Widget>()),
                "…centred under the chip that was clicked, like a native chip's page",
            );
            assert_eq!(
                *other.current.borrow(),
                None,
                "the other monitor's drawer stays shut",
            );

            note_click_origin("mixer", chip.upcast_ref(), None, Instant::now());
            broker_page_for_test("mixer", WirePage::Audio, Mount::BarRight);
            assert!(
                !opened.revealer.reveals_child(),
                "a second click on the same chip closes the page, like a native chip",
            );
            // The harness has no `wire_retract_finish`; finish the retract.
            *opened.current.borrow_mut() = None;
            *opened.anchor.borrow_mut() = None;
        }
    }

    /// With no click behind it — a click older than the window, or none at all,
    /// which is what a keybind, a timer or a page's own button looks like —
    /// a plugin's `OpenPage(Audio)` takes exactly the pre-#1413 route: it opens
    /// once, flush with the bar's trailing edge (#1413 acceptance: "keybind and
    /// timer opens keep today's behaviour").
    ///
    /// **Falsification:** have `take_click_origin` ignore the click's age (pass
    /// `Duration::ZERO` to `anchors_to_click`) → the stale half reds, the page
    /// hanging under a chip whose click did not cause it.
    #[gtk::test]
    fn a_builtin_page_with_no_recent_click_opens_as_before() {
        use crate::plugins::effects::broker_page_for_test;
        use crate::plugins::{CLICK_ORIGIN_WINDOW, note_click_origin};
        use hytte_plugin_proto::{Mount, Page as WirePage};
        use std::time::{Duration, Instant};

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, _chip_a) = builtin_drawer(&monitor, "test-1413-stale-a");
        let (b, chip_b) = builtin_drawer(&monitor, "test-1413-stale-b");
        let _mounted = Mounted {
            keys: &["test-1413-stale-a", "test-1413-stale-b"],
            panels: vec![a.clone(), b.clone()],
        };

        let stale = Instant::now()
            .checked_sub(CLICK_ORIGIN_WINDOW + Duration::from_secs(1))
            .expect("the clock is past the window");
        for (why, origin) in [("a stale click", Some(stale)), ("no click at all", None)] {
            if let Some(at) = origin {
                note_click_origin("mixer-late", chip_b.upcast_ref(), None, at);
            }
            broker_page_for_test("mixer-late", WirePage::Audio, Mount::BarRight);
            assert_eq!(
                shown(&[&a, &b]),
                vec![(Some(Active::Builtin(Page::Audio)), None)],
                "{why}: the page opens once, unanchored, as before #1413",
            );
            for panel in [&a, &b] {
                *panel.current.borrow_mut() = None;
                *panel.anchor.borrow_mut() = None;
            }
        }
    }

    /// A **sidebar** card whose click opens a built-in page: the card is on no
    /// drawer's bar, so there is nothing to centre under — but the click still
    /// says which monitor it was on, and the page opens on **that** monitor's
    /// drawer, flush with its bar, rather than on niri's focused output (#1413).
    ///
    /// Run once per drawer, naming each as the clicked output in turn **and the
    /// other one as niri's focused output**, so neither the "any mounted
    /// drawer" fallback nor a focused output that happens to agree can pass it
    /// (#1416 review, L4: through `broker_effect` the test thread's focused
    /// output is `None`, which let the two be swapped unseen).
    ///
    /// **Falsification:** pass `focused` in place of `page_output(…)` in
    /// `open_builtin_page`'s fallback → both rounds open on the focused
    /// drawer; swap `page_output`'s arguments there (the review's E7) → the
    /// same; ignore `toggle_builtin_under`'s `false` (`|| true`) → nothing
    /// opens at all.
    #[gtk::test]
    fn a_sidebar_cards_click_opens_a_builtin_page_on_its_own_monitor() {
        use crate::plugins::effects::broker_page_focused_for_test;
        use crate::plugins::note_click_origin;
        use hytte_plugin_proto::{Mount, Page as WirePage};
        use std::time::Instant;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, _) = builtin_drawer(&monitor, "test-1413-sidebar-a");
        let (b, _) = builtin_drawer(&monitor, "test-1413-sidebar-b");
        let _mounted = Mounted {
            keys: &["test-1413-sidebar-a", "test-1413-sidebar-b"],
            panels: vec![a.clone(), b.clone()],
        };
        // A card in a sidebar: rooted, but in a window no drawer hangs off.
        let sidebar = gtk::Window::new();
        let card = gtk::Button::new();
        sidebar.set_child(Some(&card));

        for (key, focused, opened, other) in [
            ("test-1413-sidebar-b", "test-1413-sidebar-a", &b, &a),
            ("test-1413-sidebar-a", "test-1413-sidebar-b", &a, &b),
        ] {
            note_click_origin("card", card.upcast_ref(), Some(key), Instant::now());
            broker_page_focused_for_test(
                "card",
                WirePage::Audio,
                Mount::SidebarBottom,
                Some(focused),
            );
            assert_eq!(
                *opened.current.borrow(),
                Some(Active::Builtin(Page::Audio)),
                "the page opens on the drawer of the monitor the card was clicked on",
            );
            assert_eq!(
                anchored_on(opened),
                None,
                "…flush: a card is no chip to hang under"
            );
            assert_eq!(*other.current.borrow(), None);
            *opened.current.borrow_mut() = None;
        }
        sidebar.destroy();
    }

    /// #1412's drawer arm, its last route (#1416 review, L4 — the E2 half): a
    /// bar plugin's own page, provoked by a recent click whose widget is on
    /// **no** drawer's bar, opens flush on the drawer of the output the click
    /// was on, not on niri's focused output — the same `page_output` rule as
    /// the built-in arm above. Not reachable from a real bar, where every chip's
    /// window has a drawer; pinned so the two arms cannot drift apart.
    ///
    /// Each drawer is the clicked output in one round and the focused one in
    /// the other, as in the built-in test.
    ///
    /// **Falsification:** revert `open_own_page_in_drawer`'s last route to
    /// `open_plugin_on_focused(focused, …)` (the review's E2) → both rounds
    /// open on the focused drawer.
    #[gtk::test]
    fn a_plugin_page_clicked_off_every_bar_opens_on_the_clicked_monitor() {
        use crate::plugins::effects::broker_page_focused_for_test;
        use crate::plugins::note_click_origin;
        use hytte_plugin_proto::{Mount, Page as WirePage};
        use std::time::Instant;

        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let (a, _) = plugin_drawer(&monitor, "test-1413-offbar-a");
        let (b, _) = plugin_drawer(&monitor, "test-1413-offbar-b");
        let _mounted = Mounted {
            keys: &["test-1413-offbar-a", "test-1413-offbar-b"],
            panels: vec![a.clone(), b.clone()],
        };
        // Rooted, but in a window no drawer hangs off.
        let elsewhere = gtk::Window::new();
        let chip = gtk::Button::new();
        elsewhere.set_child(Some(&chip));

        for (key, focused, opened, other) in [
            ("test-1413-offbar-b", "test-1413-offbar-a", &b, &a),
            ("test-1413-offbar-a", "test-1413-offbar-b", &a, &b),
        ] {
            note_click_origin("offbar", chip.upcast_ref(), Some(key), Instant::now());
            broker_page_focused_for_test(
                "offbar",
                WirePage::PluginSelf,
                Mount::BarRight,
                Some(focused),
            );
            assert_eq!(
                *opened.current.borrow(),
                Some(Active::Plugin("offbar".to_owned())),
                "the page opens on the drawer of the monitor that was clicked",
            );
            assert_eq!(anchored_on(opened), None, "…flush: the chip is on no bar");
            assert_eq!(*other.current.borrow(), None);
            *opened.current.borrow_mut() = None;
            opened.revealer.set_reveal_child(false);
        }
        elsewhere.destroy();
    }

    // ── The page the OSD reads ───────────────────────────────────────────────

    /// The state behind [`super::drawer_page_signal`] follows the page the
    /// drawer shows through every transition that changes it — the open, an
    /// in-place swap to a plugin's page and back, and the retract — so
    /// `overlays::osd` reads the control that is actually on screen and stays
    /// quiet only under that control's own page. Before this the drawer
    /// published one `bool`, `true` for every page alike.
    ///
    /// The retract is a real one: `wire_retract_finish` is wired to the
    /// harness revealer, which is unparented and so never mapped, and an
    /// unmapped revealer completes `set_reveal_child(false)` — emitting
    /// `child-revealed` — inside the call.
    ///
    /// **Falsification:** write `current` directly in `toggle_panel`'s swap arm
    /// (the pre-fix `*panel.current.borrow_mut() = Some(active.clone())`) → the
    /// swap assertions red; the same in `wire_retract_finish` → the closing
    /// assertion reds.
    #[gtk::test]
    fn the_drawer_publishes_the_builtin_page_it_shows() {
        use super::{toggle_builtin_under, wire_retract_finish};

        const KEY: &str = "test-osd-page";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (panel, chip) = builtin_drawer(&test_monitor(), KEY);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        wire_retract_finish(&panel.revealer, KEY.to_owned());
        // Every harness panel shares the test monitor's state, and the other
        // tests here finish their retracts by hand, so it starts wherever the
        // last one left it.
        panel.shown_page.set(None);

        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert_eq!(panel.shown_page.get(), Some(Page::Audio), "the open");

        assert!(toggle_plugin_under(chip.upcast_ref(), "osd-page"));
        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Plugin("osd-page".to_owned())),
            "premise: an in-place swap, not a close",
        );
        assert_eq!(
            panel.shown_page.get(),
            None,
            "a plugin's page is no built-in page — the Audio sliders are gone",
        );

        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert_eq!(
            panel.shown_page.get(),
            Some(Page::Audio),
            "the swap back to a built-in page"
        );

        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert_eq!(
            *panel.current.borrow(),
            None,
            "premise: the retract finished"
        );
        assert_eq!(panel.shown_page.get(), None, "the close");
    }

    // ── A retracting drawer is closed; leaving the Edit form opens nothing ───

    /// [`builtin_drawer`] with a stand-in `Page::Workspaces` child too, so the
    /// Workspaces page can be shown without building the real one (which wants
    /// the niri service registered). An `adw::Clamp`, because that page's
    /// on-show hook floors the clamp it finds there.
    fn workspaces_drawer(key: &str) -> Rc<ModalPanel> {
        let (panel, _chip) = builtin_drawer(&test_monitor(), key);
        panel
            .stack
            .add_named(&adw::Clamp::new(), Some(Page::Workspaces.stack_name()));
        panel
    }

    /// A deep-link fired while the only drawer **retracts** opens its page,
    /// revealed. `switch_active` read the closing drawer as open — its
    /// `current` still names the page until `wire_retract_finish` runs — so it
    /// swapped the page into a drawer that went on closing, counted that as a
    /// switch, and skipped the #799 fallback: the deep-link was lost.
    ///
    /// **Falsification:** put `switch_open_drawers` back on
    /// `panel.current.borrow().is_some()` → the reveal assertion reds.
    #[gtk::test]
    fn a_deep_link_while_the_drawer_retracts_opens_its_page() {
        use super::{switch_active, toggle_builtin_under};

        const KEY: &str = "test-retract-deep-link";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (panel, chip) = builtin_drawer(&test_monitor(), KEY);
        panel
            .stack
            .add_named(&adw::Clamp::new(), Some(Page::Workspaces.stack_name()));
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };

        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
        assert!(
            !panel.revealer.reveals_child(),
            "premise: the drawer is closing"
        );

        switch_active(Page::Workspaces);
        assert!(
            panel.revealer.reveals_child(),
            "the deep-link opens its page instead of riding the closing drawer shut"
        );
        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Builtin(Page::Workspaces))
        );
    }

    /// The ✎ route leaves a drawer that is **retracting** alone, as it leaves a
    /// closed one: the form is not swapped into a drawer sliding shut.
    ///
    /// **Falsification:** put `switch_to_workspace_edit` back on
    /// `panel.current.borrow().is_some()` → `current` becomes the Edit
    /// sub-page and this reds.
    #[gtk::test]
    fn the_edit_button_route_leaves_a_retracting_drawer_alone() {
        const KEY: &str = "test-retract-edit";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = workspaces_drawer(KEY);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        // Mid-retract: the page is still recorded, the reveal already off.
        *panel.current.borrow_mut() = Some(Active::Builtin(Page::Workspaces));
        panel.revealer.set_reveal_child(false);

        super::switch_to_workspace_edit("chat");

        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Builtin(Page::Workspaces)),
            "a closing drawer must not be switched to the Edit form",
        );
    }

    /// Leaving the Workspaces Edit form — its Save, which lands after an
    /// asynchronous write, or its Cancel — opens no drawer. The Save path
    /// called `switch_active`, so a user who dismissed the drawer while the
    /// write was in flight saw its #799 fallback open it again on the focused
    /// output.
    ///
    /// Three phases, each a state a Save can land in: every drawer closed,
    /// the form's drawer still sliding shut, and the form open beside another
    /// drawer showing some other page — which is not the form's to take back.
    ///
    /// **Falsification:** have `leave_workspace_edit` call
    /// `switch_active(Page::Workspaces)` → the first phase reds (a drawer
    /// opens); drop its `WorkspaceEdit` match → the last one does (Audio is
    /// switched too).
    #[gtk::test]
    fn leaving_the_edit_form_opens_no_drawer() {
        use super::leave_workspace_edit;

        const KEYS: &[&str] = &["test-leave-edit-a", "test-leave-edit-b"];
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let a = workspaces_drawer(KEYS[0]);
        let b = workspaces_drawer(KEYS[1]);
        let _mounted = Mounted {
            keys: KEYS,
            panels: vec![a.clone(), b.clone()],
        };
        let edit = Active::WorkspaceEdit("chat".to_owned());

        // 1. Dismissed before the write landed: nothing is open.
        leave_workspace_edit();
        assert!(
            !a.revealer.reveals_child() && !b.revealer.reveals_child(),
            "a Save landing with every drawer closed must not open one"
        );
        assert_eq!(
            (a.current.borrow().clone(), b.current.borrow().clone()),
            (None, None)
        );

        // 2. Dismissed while the write was in flight: still retracting.
        *a.current.borrow_mut() = Some(edit.clone());
        leave_workspace_edit();
        assert!(!a.revealer.reveals_child(), "…nor turn a retract around");
        assert_eq!(*a.current.borrow(), Some(edit.clone()));

        // 3. Open on the form, beside a drawer on another page.
        a.revealer.set_reveal_child(true);
        *b.current.borrow_mut() = Some(Active::Builtin(Page::Audio));
        b.revealer.set_reveal_child(true);
        leave_workspace_edit();
        assert_eq!(
            *a.current.borrow(),
            Some(Active::Builtin(Page::Workspaces)),
            "the form's drawer goes back to the Workspaces page",
        );
        assert!(a.revealer.reveals_child(), "…and stays open");
        assert_eq!(
            *b.current.borrow(),
            Some(Active::Builtin(Page::Audio)),
            "a drawer showing another page is left alone",
        );
    }

    /// With niri's focused output unknown, the keybind fallback opens the
    /// **first drawer by connector name**, the same one every time — not
    /// whichever the hash order yields. Eight drawers inserted in reverse, so a
    /// `HashMap` lands on the right one about one time in eight.
    ///
    /// **Falsification:** make `PANELS` a `HashMap` again → this reds (with
    /// probability ~7/8 per run).
    #[gtk::test]
    fn the_unknown_focus_fallback_is_the_first_connector() {
        use super::open_on_focused;

        const KEYS: &[&str] = &[
            "test-b3-0",
            "test-b3-1",
            "test-b3-2",
            "test-b3-3",
            "test-b3-4",
            "test-b3-5",
            "test-b3-6",
            "test-b3-7",
        ];
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panels: Vec<Rc<ModalPanel>> = KEYS
            .iter()
            .rev()
            .map(|key| builtin_drawer(&test_monitor(), key).0)
            .collect();
        let _mounted = Mounted {
            keys: KEYS,
            panels: panels.clone(),
        };

        open_on_focused(None, Page::Audio);

        let opened: Vec<&str> = KEYS
            .iter()
            .rev()
            .zip(&panels)
            .filter(|(_, panel)| panel.revealer.reveals_child())
            .map(|(key, _)| *key)
            .collect();
        assert_eq!(opened, ["test-b3-0"]);
    }

    /// The Edit form's **Save**, landing after the user dismissed the drawer,
    /// opens nothing — driven through the form's own outcome binding, so the
    /// call site is pinned and not only `leave_workspace_edit`'s contract.
    ///
    /// **Falsification:** put `bind_save_outcome`'s success arm back on
    /// `switch_active(Page::Workspaces)` → the #799 fallback opens the drawer
    /// and this reds.
    #[gtk::test]
    fn a_save_landing_after_the_drawer_closed_opens_nothing() {
        use crate::workspace_stacks::SaveOutcome;
        use hytte::futures_signals::signal::Mutable;

        const KEY: &str = "test-1547-save-site";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = workspaces_drawer(KEY);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let save = gtk::Button::with_label("Save");
        let refusal = gtk::Label::new(None);
        let pending = Rc::new(std::cell::Cell::new(Some(1547)));
        let outcomes: Mutable<Option<SaveOutcome>> = Mutable::new(None);
        crate::panels::workspace_edit::bind_save_outcome_for_test(
            &save,
            outcomes.signal_cloned(),
            &pending,
            &refusal,
        );
        let pump = || while gtk::glib::MainContext::default().iteration(false) {};
        pump();

        outcomes.set(Some(SaveOutcome {
            ticket: 1547,
            error: None,
        }));
        pump();

        assert_eq!(pending.get(), None, "premise: the outcome was taken");
        assert!(
            !panel.revealer.reveals_child(),
            "a Save landing with the drawer dismissed reopened it"
        );
        assert_eq!(*panel.current.borrow(), None);
    }

    // ── #1728: every page is bounded at the screen, and scrolls only past it ──

    /// Height of one row of [`rows_page`].
    const ROW_HEIGHT: i32 = 40;

    /// Drive the GTK main loop until `done()` holds, or `ms` of wall clock has
    /// passed. `iteration(true)` rather than [`pump`]'s spin, because a map, an
    /// allocation or a scroll only lands on a frame-clock tick, which a spin on
    /// `iteration(false)` starves — the same helper, for the same reason, as
    /// `overlays::sidebar`'s `pump_until`.
    fn settle(ms: u64, done: impl Fn() -> bool) {
        let expired = Rc::new(Cell::new(false));
        let flag = expired.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(ms), move || {
            flag.set(true);
        });
        while !expired.get() && !done() {
            glib::MainContext::default().iteration(true);
        }
    }

    /// A page of `rows` fixed-height rows — Network's per-interface list in
    /// #1728's screenshot, about twenty `veth*`/`vb-*` rows — and its last row,
    /// the one nobody could reach.
    fn rows_page(rows: i32) -> (gtk::Box, gtk::Widget) {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for _ in 0..rows {
            let row = gtk::Box::new(gtk::Orientation::Vertical, 0);
            row.set_size_request(-1, ROW_HEIGHT);
            page.append(&row);
        }
        let last = page.last_child().expect("a rows page has rows");
        (page, last)
    }

    /// A drawer whose card is the **production** card —
    /// [`super::build_drawer_card`] around a stack configured by
    /// [`super::new_pages_stack`], inside [`super::build_revealer`] and
    /// [`super::build_positioner`] — hung in a real window and mounted in
    /// `PANELS` under `key`, with `install`'s map-time recompute and retract
    /// handler wired. That is `install`'s tree minus the layer-shell surface and
    /// the click-catcher, neither of which the card's size or its scrolling
    /// depends on. Unlike [`harness_panel`], this one is laid out for real once
    /// it opens. The window is the monitor's size, as the real fullscreen
    /// drawer surface is, so a card that grows on a swap is not held back by a
    /// window sized to the page it opened on.
    ///
    /// `budget` is the screen height the drawer should find room for: the
    /// stand-in bar's `offset` is chosen so the live
    /// [`BarGeometry::available_card_height`] comes out at exactly that
    /// (monitor height − offset − the bar's thickness, 0 px for the never-mapped
    /// default one − [`super::CARD_CHROME_VERTICAL`]), so a test can pick a
    /// budget well under any page it builds whatever height the display has.
    /// Each test asserts the budget back off `available_card_height` itself
    /// rather than trusting this arithmetic. The budget has to fit the display:
    /// `xvfb-run`'s default screen is 640×480, here and in
    /// `checks.system-tests`, and a bigger one would need a negative offset,
    /// i.e. a negative margin on the positioner.
    ///
    /// The page stack is the production one, its 140 ms crossfade and size
    /// interpolation included (#1728 review, MEDIUM 1: a swap test without them
    /// could not see the deep link clamping against a mid-transition height).
    /// Only the revealer's slide is off, so a fresh open is laid out at once.
    fn screen_drawer(key: &str, budget: i32) -> Rc<ModalPanel> {
        screen_drawer_under(key, budget, &gtk::Window::new())
    }

    /// [`screen_drawer`] hanging off `bar_window`, whose live height is part of
    /// the budget — for the test that changes the bar under an open drawer.
    fn screen_drawer_under(key: &str, budget: i32, bar_window: &gtk::Window) -> Rc<ModalPanel> {
        let monitor = test_monitor();
        let (monitor_width, monitor_height) = monitor.size();
        let offset = monitor_height - super::CARD_CHROME_VERTICAL - budget - bar_window.height();
        assert!(
            offset >= 0,
            "test setup: a {budget} px budget does not fit this {monitor_height} px display"
        );
        let geometry = BarGeometry {
            edge: Edge::Top,
            offset,
            monitor,
            bar_window: bar_window.clone(),
        };
        let stack = super::new_pages_stack();
        let (card, scroller) = super::build_drawer_card(&geometry, &stack);
        let revealer = super::build_revealer(&geometry);
        revealer.set_transition_type(gtk::RevealerTransitionType::None);
        revealer.set_child(Some(&card));
        let positioner = super::build_positioner(&geometry);
        positioner.append(&revealer);
        let window = gtk::Window::new();
        window.set_default_size(monitor_width, monitor_height);
        window.set_child(Some(&positioner));
        super::wire_recenter_on_map(&window, key.to_owned());
        super::wire_retract_finish(&revealer, key.to_owned());
        let panel = Rc::new(ModalPanel {
            window,
            revealer,
            stack,
            scroller,
            scroll_owner: RefCell::new(None),
            card,
            current: RefCell::new(None),
            positioner,
            geometry,
            anchor: RefCell::new(None),
            shown_page: drawer_page_state(key),
        });
        PANELS.with(|panels| {
            panels.borrow_mut().insert(key.to_owned(), panel.clone());
        });
        panel
    }

    /// **#1728, the reported bug.** A page much taller than the screen — the
    /// Network page with a container fleet's interfaces — must stop the card at
    /// the screen's budget, and its last row must be reachable by scrolling.
    ///
    /// Before #1728 the drawer mounted its page stack straight into the card,
    /// so the card was as tall as the page and every row below the screen edge
    /// was simply gone: the fullscreen surface clipped it, and nothing scrolled.
    /// Only the Stats page had opted into #701's budget, through a scroller of
    /// its own.
    ///
    /// Asserted on rectangles and a hit test, never on `is_visible()` (#851):
    /// the last row is `visible` whether or not it is on screen.
    ///
    /// **Falsified** by mounting the stack straight into the card again (the
    /// pre-#1728 `content.append(&stack)` in `build_drawer_card`: the card is
    /// 1200 px), by deleting the cap push from `on_active_show` (the card is
    /// laid out uncapped before the map-time push can re-bound it, and comes
    /// out as tall as the window lets it), and by `propagate_natural_height`
    /// off (the card collapses to the scroller's own minimum, short of the
    /// screen) — each reds a card-height assertion.
    #[gtk::test]
    fn a_page_taller_than_the_screen_stops_at_it_and_scrolls_to_its_last_row() {
        const KEY: &str = "test-1728-tall";
        const BUDGET: i32 = 300;
        const ROWS: i32 = 30;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, BUDGET);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        assert_eq!(
            panel.geometry.available_card_height(0),
            BUDGET,
            "test setup: the stand-in bar must leave the card exactly the budget"
        );
        let (page, last) = rows_page(ROWS);
        panel
            .stack
            .add_named(&page, Some(Page::Network.stack_name()));

        super::show_panel(&panel, Page::Network);
        settle(3000, || panel.scroller.height() > 0);

        let scroller = &panel.scroller;
        let viewport = f64::from(scroller.height());
        const {
            assert!(
                ROWS * ROW_HEIGHT > 2 * BUDGET,
                "test setup: the page must be much taller than the budget"
            );
        }
        assert!(
            panel.card.height() <= BUDGET,
            "a {} px page must stop the card at the {BUDGET} px the screen has, not grow it \
             past the screen edge (card is {} px) — #1728",
            ROWS * ROW_HEIGHT,
            panel.card.height()
        );
        assert_eq!(
            panel.card.height(),
            BUDGET,
            "…and it stops *at* the screen, not short of it"
        );

        let centre = |b: &gtk::graphene::Rect| {
            (
                f64::from(b.x()) + f64::from(b.width()) / 2.0,
                f64::from(b.y()) + f64::from(b.height()) / 2.0,
            )
        };
        let hits_last = |(x, y): (f64, f64)| {
            scroller
                .pick(x, y, gtk::PickFlags::DEFAULT)
                .is_some_and(|w| w == last || w.is_ancestor(&last))
        };
        let before = last
            .compute_bounds(scroller)
            .expect("the last row is a descendant of the drawer's scroller");
        assert!(
            f64::from(before.y()) >= viewport && !hits_last(centre(&before)),
            "premise: before scrolling, the last row lies below the {viewport} px viewport \
             (top {})",
            before.y()
        );

        let vadj = scroller.vadjustment();
        // `set_value` clamps to `upper - page_size`: asking for `upper` is
        // asking for the end of the page.
        vadj.set_value(vadj.upper());
        settle(3000, || {
            last.compute_bounds(scroller)
                .is_some_and(|b| f64::from(b.y() + b.height()) <= viewport)
        });
        let after = last
            .compute_bounds(scroller)
            .expect("the last row is still a descendant of the drawer's scroller");
        let (top, bottom) = (f64::from(after.y()), f64::from(after.y() + after.height()));
        assert!(
            top >= 0.0 && bottom <= viewport,
            "scrolled to the end, the last row must lie inside the {viewport} px viewport \
             (top {top}, bottom {bottom}; value {} upper {} page {})",
            vadj.value(),
            vadj.upper(),
            vadj.page_size()
        );
        assert!(
            hits_last(centre(&after)),
            "a click on the scrolled-to last row must land on it"
        );
    }

    /// A page that **fits** measures exactly what it measured before #1728 —
    /// #701's "scrolling sucks, UX-wise" rule: the drawer's scroller only ever
    /// shows up where content used to be unreachable. Before, the stack sat in
    /// the card bare, so the card was the page's natural width plus the flare
    /// inset, and the page's natural height *for the width the card got*.
    ///
    /// The page carries a wrapping label so its height genuinely depends on its
    /// width (and its natural width exceeds its minimum), and a much taller
    /// page sits beside it in the stack, unseen, to show a short page is not
    /// sized by a sibling.
    ///
    /// **Falsified** by `propagate_natural_width(false)` (the width assertion
    /// reds: the card reports the page's minimum width), by
    /// `propagate_natural_height(false)` (the natural-height and the allocation
    /// assertions red: the card collapses to the scroller's own minimum), and
    /// by `hscrollbar_policy(Automatic)` (the allocation assertion reds: the
    /// page is measured for some other width than the one it gets, so the card
    /// is taller than the page needs).
    #[gtk::test]
    fn a_page_that_fits_sizes_the_card_exactly_as_before_and_never_scrolls() {
        const KEY: &str = "test-1728-short";
        const BUDGET: i32 = 440;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, BUDGET);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let (page, _) = rows_page(3);
        let label = gtk::Label::new(Some(&"a wrapping line of text ".repeat(12)));
        label.set_wrap(true);
        label.set_max_width_chars(30);
        page.append(&label);
        let (tall, _) = rows_page(60);
        panel
            .stack
            .add_named(&tall, Some(Page::Network.stack_name()));
        panel
            .stack
            .add_named(&page, Some(Page::Bluetooth.stack_name()));

        super::show_panel(&panel, Page::Bluetooth);
        settle(3000, || panel.scroller.height() > 0 && page.height() > 0);

        let flare = 2 * super::DRAWER_FLARE_RADIUS;
        let (page_min_w, page_nat_w, _, _) = page.measure(gtk::Orientation::Horizontal, -1);
        let (_, card_nat_w, _, _) = panel.card.measure(gtk::Orientation::Horizontal, -1);
        assert!(
            page_min_w < page_nat_w,
            "test setup: the page's natural width ({page_nat_w}) must exceed its minimum \
             ({page_min_w}), or the width assertion cannot tell them apart"
        );
        assert_eq!(
            card_nat_w,
            page_nat_w + flare,
            "the card's natural width is the page's natural width plus the flare inset, as \
             it was with the stack mounted bare"
        );
        let (_, page_nat_h, _, _) = page.measure(gtk::Orientation::Vertical, page_nat_w);
        let (_, card_nat_h, _, _) = panel.card.measure(gtk::Orientation::Vertical, card_nat_w);
        assert_eq!(
            card_nat_h, page_nat_h,
            "the card's natural height is the page's, at the same width"
        );
        assert!(page_nat_h < BUDGET, "test setup: the page fits the budget");

        let (_, needed, _, _) = page.measure(gtk::Orientation::Vertical, page.width());
        assert_eq!(
            panel.card.height(),
            needed,
            "the card is allocated exactly the height the page needs at the width it got \
             ({} px wide)",
            page.width()
        );
        assert_eq!(page.height(), needed, "…and the page all of it");
        let vadj = panel.scroller.vadjustment();
        assert!(
            vadj.upper() <= vadj.page_size(),
            "a page that fits must not scroll (upper {} over page {})",
            vadj.upper(),
            vadj.page_size()
        );
    }

    /// Every route that shows a page pushes the card's height cap — an open,
    /// a keep-open re-show, an in-place swap to a plugin's page, that page
    /// re-showing itself, a deep link, the Workspaces Edit sub-page and the way
    /// back from it. #701 pushed the budget from one arm of `on_page_show`
    /// (`Page::Stats`), so only that page was ever bounded; #1728 moves it to
    /// `on_active_show`, which every one of these routes runs.
    ///
    /// **Falsified** by deleting `apply_card_height_cap(panel)` from
    /// `on_active_show` (the first route reds), and by putting
    /// `show_page_in_place` back on `on_page_show` (the deep-link route reds).
    #[gtk::test]
    fn every_route_that_shows_a_page_bounds_the_card() {
        use super::{
            leave_workspace_edit, reshow_plugin_if_open, switch_active, switch_to_workspace_edit,
            toggle_builtin_under, toggle_panel,
        };

        const KEY: &str = "test-1728-routes";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let (panel, chip) = builtin_drawer(&test_monitor(), KEY);
        panel
            .stack
            .add_named(&adw::Clamp::new(), Some(Page::Workspaces.stack_name()));
        panel.stack.add_named(
            &gtk::Box::new(gtk::Orientation::Vertical, 0),
            Some(super::WORKSPACE_EDIT_STACK_CHILD),
        );
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let budget = panel.geometry.available_card_height(0);
        assert!(budget > 0, "test setup: a real monitor gives a real budget");

        let routes: [(&str, &dyn Fn()); 7] = [
            ("an open", &|| {
                assert!(toggle_builtin_under(chip.upcast_ref(), Page::Audio));
            }),
            ("a keep-open re-show", &|| {
                toggle_panel(
                    &panel,
                    Active::Builtin(Page::Audio),
                    chip.upcast_ref(),
                    false,
                );
            }),
            ("a swap to a plugin's page", &|| {
                assert!(toggle_plugin_under(chip.upcast_ref(), "test-1728"));
            }),
            ("a plugin page re-showing itself", &|| {
                assert!(reshow_plugin_if_open("test-1728"));
            }),
            ("a deep link", &|| switch_active(Page::Workspaces)),
            ("the Edit sub-page", &|| switch_to_workspace_edit("chat")),
            ("leaving the Edit sub-page", &leave_workspace_edit),
        ];
        for (route, show) in routes {
            panel.scroller.set_max_content_height(-1);
            show();
            assert_eq!(
                panel.scroller.max_content_height(),
                budget,
                "{route} must bound the card at the screen"
            );
        }
        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Builtin(Page::Workspaces)),
            "premise: every route above actually ran, ending back on Workspaces"
        );
    }

    /// The drawer's scroller is shared by every page, so a page **becoming**
    /// visible opens at its top — not at whatever offset the previous page was
    /// left scrolled to — while re-showing the page already on screen
    /// (`toggle_keep_open`) leaves the reader where they were.
    ///
    /// **Falsified** by deleting the scroll reset from `set_stack_active`: the
    /// swap assertion reds (the new page opens 400 px down). Moving the reset
    /// into `on_active_show` reds the re-show assertion.
    #[gtk::test]
    fn a_page_opens_at_its_top_and_a_reshow_keeps_its_place() {
        const KEY: &str = "test-1728-offset";
        const BUDGET: i32 = 300;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, BUDGET);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let (network, _) = rows_page(30);
        let (connections, _) = rows_page(30);
        panel
            .stack
            .add_named(&network, Some(Page::Network.stack_name()));
        panel
            .stack
            .add_named(&connections, Some(Page::Connections.stack_name()));
        let vadj = panel.scroller.vadjustment();
        let at = |value: f64| (vadj.value() - value).abs() < 0.5;
        let scroll_to = |value: f64| {
            vadj.set_value(value);
            settle(3000, || at(value));
        };

        super::show_panel(&panel, Page::Network);
        settle(3000, || {
            vadj.page_size() > 0.0 && vadj.upper() > vadj.page_size()
        });
        scroll_to(400.0);
        assert!(at(400.0), "premise: Network scrolled down");

        super::toggle_panel(
            &panel,
            Active::Builtin(Page::Connections),
            panel.window.upcast_ref(),
            true,
        );
        assert!(
            at(vadj.lower()),
            "a page swapped in must open at its top, not {} px down where Network was left",
            vadj.value()
        );

        scroll_to(200.0);
        assert!(at(200.0), "premise: Connections scrolled down");
        super::toggle_panel(
            &panel,
            Active::Builtin(Page::Connections),
            panel.window.upcast_ref(),
            false,
        );
        assert!(
            at(200.0),
            "re-showing the page already on screen must keep the reader's place (now at {})",
            vadj.value()
        );
    }

    /// The #516 Stats deep link still lands its card after #1728 moved the
    /// page's height bound into the drawer: on a fresh open and on a
    /// `toggle_keep_open` re-show of the open page, the chip's section ends up
    /// at the top of the **drawer's** viewport.
    ///
    /// The Stats page here is a stand-in built through the production
    /// `panels::stats::finish_stats_page` — the real cards need the sensors
    /// service — so the `"stats.scroll"` action, the width pin and the idle
    /// defer are all the shipped ones.
    ///
    /// **Falsified** by having the scroll act on the nearest `ScrolledWindow`
    /// ancestor without skipping the page's own non-scrolling width pin (the
    /// pin's adjustment has nowhere to go, so the drawer stays at 0 and Disks
    /// sits 600 px down), and by giving the pin its old `Automatic` vertical
    /// policy back (it takes the overflow itself, so the drawer never has a
    /// range to scroll — the premise reds).
    #[gtk::test]
    fn the_stats_deep_link_scrolls_the_drawer_to_its_card() {
        use crate::components::layout::DRAWER_MAX_WIDTH;
        use crate::panels::stats::{StatsSection, finish_stats_page, set_scroll_target};

        const KEY: &str = "test-1728-stats";
        const BUDGET: i32 = 300;
        const CARD: i32 = 200;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let panel = screen_drawer(KEY, BUDGET);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let sections: Vec<(StatsSection, gtk::Widget)> = [
            StatsSection::Cpu,
            StatsSection::Memory,
            StatsSection::Gpu,
            StatsSection::Disks,
            StatsSection::Services,
        ]
        .into_iter()
        .map(|section| {
            let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
            card.set_size_request(-1, CARD);
            column.append(&card);
            (section, card.upcast())
        })
        .collect();
        let card_of = |wanted: StatsSection| {
            sections
                .iter()
                .find(|(section, _)| *section == wanted)
                .map(|(_, card)| card.clone())
                .expect("every section has a card")
        };
        let (memory, disks) = (card_of(StatsSection::Memory), card_of(StatsSection::Disks));
        let page = finish_stats_page(&column, DRAWER_MAX_WIDTH, sections.clone());
        panel.stack.add_named(&page, Some(Page::Stats.stack_name()));
        let vadj = panel.scroller.vadjustment();
        // Every bound reads 0 before the first layout, so "at the top" holds
        // vacuously until the drawer is allocated — the first cut of this test
        // passed that way with the scroll aimed at the wrong scroller. Landing
        // therefore also requires a laid-out drawer with somewhere to scroll,
        // and the drawer's own adjustment off its top.
        let laid_out = || panel.scroller.height() > 0 && vadj.upper() > vadj.page_size();
        let landed = |card: &gtk::Widget| {
            laid_out()
                && vadj.value() > 0.0
                && card
                    .compute_bounds(&panel.scroller)
                    .is_some_and(|bounds| bounds.y().abs() < 1.0)
        };
        let report = |card: &gtk::Widget| {
            format!(
                "its top is at {:?} in a {} px viewport; drawer value {} upper {} page {}",
                card.compute_bounds(&panel.scroller).map(|b| b.y()),
                panel.scroller.height(),
                vadj.value(),
                vadj.upper(),
                vadj.page_size()
            )
        };

        set_scroll_target(&monitor, StatsSection::Disks);
        super::show_panel(&panel, Page::Stats);
        settle(3000, || landed(&disks));
        assert!(
            laid_out(),
            "premise: the drawer is laid out and the page is taller than it"
        );
        assert!(
            landed(&disks),
            "a fresh open must scroll the drawer so the Disks card lands at the top of its \
             viewport ({})",
            report(&disks)
        );

        set_scroll_target(&monitor, StatsSection::Memory);
        super::toggle_panel(
            &panel,
            Active::Builtin(Page::Stats),
            panel.window.upcast_ref(),
            false,
        );
        settle(3000, || landed(&memory));
        assert!(
            landed(&memory),
            "a keep-open re-show must scroll the drawer so the Memory card lands at the top \
             of its viewport ({})",
            report(&memory)
        );
        crate::panels::stats::prune_pending_scroll(&[]);
    }

    // ── #1728 item 2.5: the Network page's interface card scrolls itself ─────

    /// Height of one stand-in interface row, the ~68 px a real one measures
    /// (`panels::network::traffic`'s `INTERFACES_CARD_FLOOR` doc).
    const INTERFACE_ROW: i32 = 68;

    /// A stand-in card: an `AdwPreferencesGroup` of `rows` non-activatable
    /// `GtkListBoxRow`s `height` px tall — the shape the real per-interface rows
    /// have (`traffic::build_iface_traffic_row`) — and its last row.
    fn group_of(rows: i32, height: i32) -> (adw::PreferencesGroup, gtk::ListBoxRow) {
        use hytte::adw::prelude::PreferencesGroupExt;

        let group = adw::PreferencesGroup::new();
        let mut last = None;
        for _ in 0..rows {
            let row = gtk::ListBoxRow::new();
            row.set_activatable(false);
            row.set_selectable(false);
            row.set_size_request(-1, height);
            group.add(&row);
            last = Some(row);
        }
        (group, last.expect("a stand-in card has rows"))
    }

    /// The Network page as `panels::network::page_layout` lays it out — the
    /// production layout, around stand-in cards, since the real ones
    /// `.expect()` four services — shown in `panel`'s drawer and settled.
    struct NetworkPage {
        page: gtk::Widget,
        left: adw::PreferencesGroup,
        totals: adw::PreferencesGroup,
        last_interface: gtk::ListBoxRow,
        /// The nearest `ScrolledWindow` around the interface card's group: the
        /// card's own, or — with item 2.5 reverted — the drawer's.
        card_scroller: gtk::ScrolledWindow,
    }

    fn network_page(panel: &ModalPanel, left_rows: i32, interface_rows: i32) -> NetworkPage {
        let (left, _) = group_of(left_rows, 50);
        let (totals, _) = group_of(3, 50);
        let (interfaces, last_interface) = group_of(interface_rows, INTERFACE_ROW);
        let page = crate::panels::network::page_layout(&[&left], &totals, &interfaces);
        panel
            .stack
            .add_named(&page, Some(Page::Network.stack_name()));
        let card_scroller = interfaces
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_then(|w| w.downcast::<gtk::ScrolledWindow>().ok())
            .expect("the interface card is inside some scroller");
        super::show_panel(panel, Page::Network);
        settle(3000, || {
            panel.scroller.height() > 0 && card_scroller.height() > 0 && page.height() > 0
        });
        NetworkPage {
            page,
            left,
            totals,
            last_interface,
            card_scroller,
        }
    }

    /// Whether `widget` lies wholly inside `viewport`'s allocation.
    fn inside(widget: &impl IsA<gtk::Widget>, viewport: &gtk::ScrolledWindow) -> bool {
        widget.compute_bounds(viewport).is_some_and(|b| {
            f64::from(b.y()) >= 0.0 && f64::from(b.y() + b.height()) <= f64::from(viewport.height())
        })
    }

    /// **#1728 item 2.5, Mara's ask**: a long interface list scrolls **inside
    /// its own card**. The page stops at the screen without the drawer
    /// scrolling at all — so the left column and the Total/TCP card stay put —
    /// and the card's last row is reached by scrolling the card.
    ///
    /// This also pins the mechanism `traffic::interfaces_card` relies on,
    /// measured rather than assumed: the drawer's `GtkViewport` hands the page
    /// its *minimum* height, not its natural one, when that is under the
    /// viewport, so a page whose minimum the card's scroller has lowered is
    /// allocated exactly the budget.
    ///
    /// **Falsified** by mounting the group bare again (`interfaces_card`
    /// returning `iface_group` itself): the drawer scrolls the whole page and
    /// the first assertion reds.
    #[gtk::test]
    fn a_long_interface_list_scrolls_in_its_own_card_and_the_page_stays_put() {
        const KEY: &str = "test-1728-iface-long";
        const BUDGET: i32 = 400;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, BUDGET);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let net = network_page(&panel, 2, 20);

        let outer = panel.scroller.vadjustment();
        assert!(
            outer.page_size() > 0.0 && outer.upper() <= outer.page_size() + 0.5,
            "the drawer itself must not scroll — the interface card takes the overflow \
             (drawer upper {} over page {})",
            outer.upper(),
            outer.page_size()
        );
        assert_eq!(
            panel.card.height(),
            BUDGET,
            "the page fills the screen budget exactly"
        );
        assert!(
            inside(&net.totals, &panel.scroller) && inside(&net.left, &panel.scroller),
            "the Total/TCP card and the left column stay inside the drawer's viewport"
        );

        assert_ne!(
            net.card_scroller, panel.scroller,
            "premise: the interface card has a scroller of its own"
        );
        let inner = net.card_scroller.vadjustment();
        assert!(
            inner.upper() > inner.page_size(),
            "the interface card's own list scrolls (upper {} over page {})",
            inner.upper(),
            inner.page_size()
        );
        assert!(
            !inside(&net.last_interface, &net.card_scroller),
            "premise: before scrolling, the last interface lies outside the card's viewport"
        );
        inner.set_value(inner.upper());
        settle(3000, || inside(&net.last_interface, &net.card_scroller));
        assert!(
            inside(&net.last_interface, &net.card_scroller),
            "scrolled to its end, the card shows its last interface (bounds {:?} in a {} px \
             viewport)",
            net.last_interface
                .compute_bounds(&net.card_scroller)
                .map(|b| (b.y(), b.height())),
            net.card_scroller.height()
        );
        assert!(
            inside(&net.totals, &panel.scroller),
            "…and scrolling the card moved nothing else"
        );
    }

    /// A short interface list on a page that fits changes nothing: the card
    /// shows no scrollbar, is exactly as tall as its rows, and the page is its
    /// natural height — including when the left column is the taller one, and
    /// when the card is shorter than its own floor.
    ///
    /// **Falsified** by `vexpand(true)` on the card (it stretches down to the
    /// bottom of the taller left column), and by flooring it with the
    /// scroller's `min_content_height` instead of the layout manager (the
    /// one-row card is padded out to the floor).
    #[gtk::test]
    fn a_short_interface_list_keeps_its_card_and_page_at_their_natural_height() {
        const KEY: &str = "test-1728-iface-short";
        const BUDGET: i32 = 440;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, BUDGET);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let net = network_page(&panel, 6, 1);

        let inner = net.card_scroller.vadjustment();
        assert!(
            inner.page_size() > 0.0 && inner.upper() <= inner.page_size() + 0.5,
            "a short list shows no scrollbar (upper {} over page {})",
            inner.upper(),
            inner.page_size()
        );
        let group = net
            .card_scroller
            .child()
            .and_then(|viewport| viewport.downcast::<gtk::Viewport>().ok())
            .and_then(|viewport| viewport.child())
            .expect("the card scroller wraps the group in a viewport");
        let (_, rows_need, _, _) =
            group.measure(gtk::Orientation::Vertical, net.card_scroller.width());
        assert!(
            net.left.height() > rows_need,
            "test setup: the left column must be the taller one"
        );
        assert_eq!(
            net.card_scroller.height(),
            rows_need,
            "the card is exactly as tall as its rows — not stretched to the left column, \
             not padded to a floor"
        );
        let (_, page_need, _, _) = net
            .page
            .measure(gtk::Orientation::Vertical, net.page.width());
        assert_eq!(
            panel.card.height(),
            page_need,
            "the page is its natural height"
        );
        let outer = panel.scroller.vadjustment();
        assert!(
            outer.upper() <= outer.page_size() + 0.5,
            "…and the drawer does not scroll"
        );
    }

    /// Below its floor the interface card stops shrinking and the drawer
    /// scrolls the whole page instead — #1728's generic fallback — rather than
    /// squeezing the list to a sliver under one row.
    ///
    /// **Falsified** by dropping the floor (`interfaces_card` without its
    /// `FlooredHeight`): the card shrinks to its scrollbar's minimum, the page
    /// fits, and both assertions red.
    #[gtk::test]
    fn the_interface_card_stops_at_its_floor_and_the_drawer_scrolls_past_it() {
        const KEY: &str = "test-1728-iface-floor";
        const BUDGET: i32 = 240;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, BUDGET);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let net = network_page(&panel, 2, 20);

        assert!(
            net.card_scroller.height() >= 2 * INTERFACE_ROW,
            "the card keeps at least two interface rows ({} px)",
            net.card_scroller.height()
        );
        let outer = panel.scroller.vadjustment();
        assert!(
            outer.upper() > outer.page_size(),
            "with the card at its floor the page outgrows the screen, and the drawer scrolls \
             it (upper {} over page {})",
            outer.upper(),
            outer.page_size()
        );
    }

    // ── #1728 review round ───────────────────────────────────────────────────

    /// A stand-in Stats page — five 200 px cards, through the production
    /// `panels::stats::finish_stats_page` — mounted in `panel`'s stack under
    /// `Page::Stats`. Returns its Memory and Disks cards (tops at 200 and 600).
    fn stats_stand_in(panel: &ModalPanel) -> (gtk::Widget, gtk::Widget) {
        use crate::components::layout::DRAWER_MAX_WIDTH;
        use crate::panels::stats::{StatsSection, finish_stats_page};

        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let sections: Vec<(StatsSection, gtk::Widget)> = [
            StatsSection::Cpu,
            StatsSection::Memory,
            StatsSection::Gpu,
            StatsSection::Disks,
            StatsSection::Services,
        ]
        .into_iter()
        .map(|section| {
            let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
            card.set_size_request(-1, 200);
            column.append(&card);
            (section, card.upcast())
        })
        .collect();
        let (memory, disks) = (sections[1].1.clone(), sections[3].1.clone());
        let page = finish_stats_page(&column, DRAWER_MAX_WIDTH, sections);
        panel.stack.add_named(&page, Some(Page::Stats.stack_name()));
        (memory, disks)
    }

    /// Whether `card` sits at the top of `panel`'s drawer viewport, with the
    /// drawer laid out, scrollable and scrolled — the non-vacuous "landed" of
    /// [`the_stats_deep_link_scrolls_the_drawer_to_its_card`].
    fn landed(panel: &ModalPanel, card: &gtk::Widget) -> bool {
        let vadj = panel.scroller.vadjustment();
        panel.scroller.height() > 0
            && vadj.upper() > vadj.page_size()
            && vadj.value() > 0.0
            && card
                .compute_bounds(&panel.scroller)
                .is_some_and(|bounds| bounds.y().abs() < 1.0)
    }

    /// **#1728 review, HIGH 1, the reviewer's repro.** Deep-link Stats to
    /// Disks, close the drawer, open a page taller than the screen: it must
    /// open at its top. It opened 600 px down — Disks' offset — because the map
    /// handler re-ran the Stats scroll on every map whatever page was showing,
    /// the pending section is never consumed, and the hidden Stats page still
    /// answers its old card offset against the drawer's now-shared scroller.
    ///
    /// **Falsified** by removing both guards (the map handler's "only while
    /// Stats is shown" and the scroll's `on_visible_page`): the page opens at
    /// 600. Either guard alone keeps this scenario green — the second test
    /// below is the one only `on_visible_page` covers.
    #[gtk::test]
    fn a_page_opened_after_a_stats_deep_link_opens_at_its_top() {
        use crate::panels::stats::{StatsSection, prune_pending_scroll, set_scroll_target};

        const KEY: &str = "test-1728-h1-reopen";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, 300);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let (_, disks) = stats_stand_in(&panel);
        let (network, _) = rows_page(30);
        panel
            .stack
            .add_named(&network, Some(Page::Network.stack_name()));

        set_scroll_target(&test_monitor(), StatsSection::Disks);
        super::show_panel(&panel, Page::Stats);
        settle(3000, || landed(&panel, &disks));
        assert!(landed(&panel, &disks), "premise: the deep link landed");

        super::retract_by_key(KEY);
        settle(3000, || panel.current.borrow().is_none());
        assert!(
            panel.current.borrow().is_none() && !panel.window.is_visible(),
            "premise: the drawer closed"
        );

        super::show_panel(&panel, Page::Network);
        let vadj = panel.scroller.vadjustment();
        settle(3000, || {
            network.height() > 0 && vadj.page_size() > 0.0 && vadj.upper() > vadj.page_size()
        });
        // Let everything the map queued run.
        settle(500, || false);
        let value = vadj.value();
        prune_pending_scroll(&[]);
        assert!(
            network.height() > 0 && vadj.upper() > vadj.page_size(),
            "premise: Network is laid out and taller than the drawer"
        );
        assert!(
            value < 0.5,
            "a page opened after a Stats deep link must open at its top, not at {value} \
             (Disks' old offset is 600)"
        );
    }

    /// HIGH 1's other door: a Stats scroll **queued** (here a keep-open re-show
    /// for Memory) and then overtaken by a swap to another page in the same
    /// main-loop turn must not move the page that is now on show. The guard is
    /// checked when the scroll runs, not when it was queued.
    ///
    /// **Falsified** by dropping `on_visible_page` from the scroll worker: the
    /// queued scroll runs against the hidden Stats page and puts Network at
    /// Memory's 200.
    #[gtk::test]
    fn a_stats_scroll_overtaken_by_a_swap_leaves_the_new_page_alone() {
        use crate::panels::stats::{StatsSection, prune_pending_scroll, set_scroll_target};

        const KEY: &str = "test-1728-h1-swap";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let monitor = test_monitor();
        let panel = screen_drawer(KEY, 300);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let (_, disks) = stats_stand_in(&panel);
        let (network, _) = rows_page(30);
        panel
            .stack
            .add_named(&network, Some(Page::Network.stack_name()));

        set_scroll_target(&monitor, StatsSection::Disks);
        super::show_panel(&panel, Page::Stats);
        settle(3000, || landed(&panel, &disks));
        assert!(landed(&panel, &disks), "premise: the deep link landed");

        set_scroll_target(&monitor, StatsSection::Memory);
        let trigger = panel.window.clone().upcast::<gtk::Widget>();
        super::toggle_panel(&panel, Active::Builtin(Page::Stats), &trigger, false);
        super::toggle_panel(&panel, Active::Builtin(Page::Network), &trigger, true);
        settle(1000, || false);
        let value = panel.scroller.vadjustment().value();
        prune_pending_scroll(&[]);
        assert_eq!(
            *panel.current.borrow(),
            Some(Active::Builtin(Page::Network)),
            "premise: the swap happened"
        );
        assert!(
            value < 0.5,
            "the page swapped in must stay at its top, not at {value} (Memory's offset is 200)"
        );
    }

    /// **#1728 review, MEDIUM 1.** Swapping into Stats in an **open** drawer —
    /// through the production page stack, 140 ms crossfade and size
    /// interpolation included — still lands the deep link. During the
    /// crossfade the stack reports a height between Audio's and Stats', the
    /// drawer's adjustment is that short, and the scroll clamped to it and was
    /// never re-applied (the reviewer's repro ended at 0 with Disks at 600).
    ///
    /// **Falsified** by dropping the wait for `transition-running` from the
    /// scroll worker.
    #[gtk::test]
    fn swapping_into_stats_in_an_open_drawer_lands_the_deep_link() {
        use crate::panels::stats::{StatsSection, prune_pending_scroll, set_scroll_target};

        const KEY: &str = "test-1728-m1-swap";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, 300);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let (_, disks) = stats_stand_in(&panel);
        let (audio, _) = rows_page(2);
        panel
            .stack
            .add_named(&audio, Some(Page::Audio.stack_name()));
        assert!(
            panel.stack.transition_type() == gtk::StackTransitionType::Crossfade
                && panel.stack.interpolates_size(),
            "premise: the production stack configuration"
        );

        super::show_panel(&panel, Page::Audio);
        settle(3000, || audio.height() > 0);

        set_scroll_target(&test_monitor(), StatsSection::Disks);
        let trigger = panel.window.clone().upcast::<gtk::Widget>();
        super::toggle_panel(&panel, Active::Builtin(Page::Stats), &trigger, true);
        settle(3000, || landed(&panel, &disks));
        let vadj = panel.scroller.vadjustment();
        let report = format!(
            "Disks at {:?}; drawer value {} upper {} page {}",
            disks.compute_bounds(&panel.scroller).map(|b| b.y()),
            vadj.value(),
            vadj.upper(),
            vadj.page_size()
        );
        prune_pending_scroll(&[]);
        assert!(
            landed(&panel, &disks),
            "a swap into Stats must land the Disks card at the top of the drawer ({report})"
        );
    }

    /// **#1730.** A scroll parked on the page stack's `transition-running` is
    /// disconnected by a newer request, not left to fire later. The newer
    /// request here has no pending section (it is the case where
    /// `apply_scroll` returns right after its cancel), so nothing else can
    /// replace the parked handler: if the old one survived, it would land the
    /// Disks card when the crossfade ends.
    ///
    /// **Falsified** by dropping `cancel_transition_wait` from the top of
    /// `apply_scroll`: Disks lands after the transition.
    #[gtk::test]
    fn a_newer_stats_request_disconnects_the_scroll_parked_on_a_transition() {
        use crate::panels::stats::{StatsSection, prune_pending_scroll, set_scroll_target};

        const KEY: &str = "test-1730-parked-wait";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, 300);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let (_, disks) = stats_stand_in(&panel);
        let (audio, _) = rows_page(2);
        panel
            .stack
            .add_named(&audio, Some(Page::Audio.stack_name()));
        super::show_panel(&panel, Page::Audio);
        settle(3000, || audio.height() > 0);

        set_scroll_target(&test_monitor(), StatsSection::Disks);
        let trigger = panel.window.clone().upcast::<gtk::Widget>();
        super::toggle_panel(&panel, Active::Builtin(Page::Stats), &trigger, true);
        // Run the idle that queues the scroll; it finds the crossfade running
        // and parks on it.
        // Everything already pending, not a guessed count, so the idles the
        // show queued have all run and parked.
        while glib::MainContext::default().iteration(false) {}
        assert!(
            panel.stack.is_transition_running(),
            "premise: the scroll was queued while the crossfade is still running"
        );

        // A newer request with nothing pending: it can only cancel.
        prune_pending_scroll(&[]);
        super::apply_stats_scroll(&panel);

        settle(3000, || !panel.stack.is_transition_running());
        assert!(
            !panel.stack.is_transition_running(),
            "premise: the crossfade ended"
        );
        settle(500, || false);
        let vadj = panel.scroller.vadjustment();
        assert!(
            vadj.upper() > vadj.page_size() && panel.scroller.height() > 0,
            "premise: Stats is laid out taller than the drawer, so Disks could land"
        );
        assert!(
            !landed(&panel, &disks) && vadj.value() < 0.5,
            "the parked scroll was cancelled by the newer request, so it must not fire when \
             the transition ends (drawer value {})",
            vadj.value()
        );
    }

    /// **#1728 review, LOW 1.** A bar that changes thickness under an open
    /// drawer re-bounds the card: `wire_recenter_on_bar_geometry`'s `is_open`
    /// branch re-pushes the cap from the live geometry.
    ///
    /// **Falsified** by deleting that branch's `apply_card_height_cap` call:
    /// the cap stays at the old budget.
    #[gtk::test]
    fn a_bar_that_grows_under_an_open_drawer_re_bounds_the_card() {
        const KEY: &str = "test-1728-l1-bar";
        const BUDGET: i32 = 300;
        const THIN: i32 = 30;
        const THICK: i32 = 80;
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let bar = gtk::Window::new();
        bar.set_decorated(false);
        let bar_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bar_content.set_size_request(200, THIN);
        bar.set_child(Some(&bar_content));
        bar.present();
        settle(3000, || bar.height() == THIN);
        assert_eq!(bar.height(), THIN, "premise: the stand-in bar mapped");

        let panel = screen_drawer_under(KEY, BUDGET, &bar);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        super::wire_recenter_on_bar_geometry(&bar, KEY.to_owned());
        let (network, _) = rows_page(30);
        panel
            .stack
            .add_named(&network, Some(Page::Network.stack_name()));
        super::show_panel(&panel, Page::Network);
        settle(3000, || panel.scroller.height() > 0);
        assert_eq!(
            panel.scroller.max_content_height(),
            BUDGET,
            "premise: opened at the budget"
        );

        bar_content.set_size_request(200, THICK);
        settle(3000, || {
            bar.height() == THICK && panel.scroller.max_content_height() != BUDGET
        });
        let cap = panel.scroller.max_content_height();
        bar.destroy();
        assert_eq!(
            cap,
            BUDGET - (THICK - THIN),
            "a bar {} px thicker must take that much off the open card's cap",
            THICK - THIN
        );
    }

    /// **#1728 review, LOW 2.** Routes that re-show the page already on screen
    /// — `open_by_key` (a notification click with Notifications open, the
    /// Bluetooth prompt, a keybind) and `switch_active`'s in-place deep link —
    /// keep the reader's place; another target resets it, including another
    /// plugin's page, which shares the one plugin stack child with the first.
    ///
    /// **Falsified** by resetting on every `set_stack_active` call (the
    /// `open_by_key` assertion reds), and by keying the reset on the stack
    /// child's name (the plugin-to-plugin assertion reds).
    #[gtk::test]
    fn re_showing_the_page_on_screen_keeps_the_readers_place() {
        const KEY: &str = "test-1728-l2-place";
        if !crate::plugins::host_is_live() {
            crate::plugins::install_test_handles();
        }
        let panel = screen_drawer(KEY, 300);
        let _mounted = Mounted {
            keys: &[KEY],
            panels: vec![panel.clone()],
        };
        let (network, _) = rows_page(30);
        let (plugin, _) = rows_page(30);
        panel
            .stack
            .add_named(&network, Some(Page::Network.stack_name()));
        panel
            .stack
            .add_named(&plugin, Some(super::PLUGIN_STACK_CHILD));
        let vadj = panel.scroller.vadjustment();
        let at = |value: f64| (vadj.value() - value).abs() < 0.5;
        let scroll_to = |value: f64| {
            vadj.set_value(value);
            settle(3000, || at(value));
        };

        super::show_panel(&panel, Page::Network);
        settle(3000, || {
            vadj.page_size() > 0.0 && vadj.upper() > vadj.page_size()
        });
        scroll_to(400.0);
        assert!(at(400.0), "premise: Network scrolled down");

        super::open_by_key(KEY, Page::Network);
        assert!(
            at(400.0),
            "re-opening the page on screen must keep the place (now {})",
            vadj.value()
        );
        super::switch_active(Page::Network);
        assert!(
            at(400.0),
            "a deep link to the page on screen must keep the place (now {})",
            vadj.value()
        );

        let trigger = panel.window.clone().upcast::<gtk::Widget>();
        super::toggle_panel(&panel, Active::Plugin("a".to_owned()), &trigger, true);
        assert!(at(0.0), "another page opens at its top");
        settle(3000, || {
            plugin.height() > 0 && vadj.upper() > vadj.page_size()
        });
        scroll_to(300.0);
        assert!(at(300.0), "premise: plugin a scrolled down");
        super::toggle_panel(&panel, Active::Plugin("b".to_owned()), &trigger, true);
        assert!(
            at(0.0),
            "another plugin's page opens at its top, though it shares plugin a's stack child \
             (now {})",
            vadj.value()
        );
    }
}

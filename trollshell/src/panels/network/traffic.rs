//! Live column: per-interface byte rates in one group, totals + TCP summary
//! in a second group.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use hytte::adw::{self, prelude::*};
use hytte::futures_signals::signal::Signal;
use hytte::gtk::{self};
use hytte::prelude::*;
use hytte::services::sensors;
use hytte::ui::Sparkline;

use crate::components::format::{fmt_bytes, fmt_rate};
use crate::components::history_row::build_history_row;

/// Number of 1 Hz ticks an interface may stay flatlined before it collapses
/// into the idle bucket. Matches the 60-sample sparkline window: an interface
/// is "active" while it has shown a non-zero combined rate within the last
/// ~60 samples (~60 s), then falls idle. The counter resets on any non-zero
/// rate, so a bursty interface never flaps buckets tick-to-tick (hysteresis).
const GRACE_TICKS: u32 = 60;

/// Which of the two activity buckets a row currently lives in. `Active` rows
/// render inline in the per-interface group; `Idle` rows collapse behind the
/// expander.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bucket {
    Active,
    Idle,
}

/// Sticky activity classification: active while the interface has reported a
/// non-zero combined rate within the grace window.
fn bucket_for(ticks_since_nonzero: u32) -> Bucket {
    if ticks_since_nonzero < GRACE_TICKS {
        Bucket::Active
    } else {
        Bucket::Idle
    }
}

/// Returns `(iface_group, totals_group)` — callers add them in order.
pub(super) fn build_traffic_groups() -> (adw::PreferencesGroup, adw::PreferencesGroup) {
    // ── Per-interface sparkline group ──────────────────────────────────────
    let iface_group = adw::PreferencesGroup::new();
    // #1730: no rows yet, so no card; `bind_iface_rows` shows it with the first.
    iface_group.set_visible(false);

    // Idle interfaces collapse behind this single expander, which is added to
    // / removed from `iface_group` as the idle set becomes non-empty / empty
    // (no empty expander is ever shown). Built once and reparented — never
    // rebuilt — so it keeps its expanded/collapsed state.
    let idle_expander = adw::ExpanderRow::new();

    // Per-interface rows keyed by interface name. We keep widgets across
    // emissions so the Sparkline accumulates history; only the set of
    // keys changes (hot-plug, VPN tunnels coming/going) and which bucket a
    // row sits in (active ↔ idle).
    let cache: Rc<RefCell<HashMap<String, IfaceRow>>> = Rc::new(RefCell::new(HashMap::new()));
    bind_iface_rows(&iface_group, &idle_expander, sensors::network(), &cache);

    // ── Totals + TCP group ─────────────────────────────────────────────────
    let totals_group = adw::PreferencesGroup::new();

    // Totals row: sum across non-loopback interfaces.
    let totals_row = adw::ActionRow::builder().title("Total").build();
    bind(
        sensors::network().map(|net| {
            let (rx, tx) = net
                .interfaces
                .iter()
                .filter(|i| i.name != "lo")
                .fold((0u64, 0u64), |(rx, tx), i| {
                    (rx + i.rx_bytes_total, tx + i.tx_bytes_total)
                });
            format!("\u{2193} {} \u{2191} {}", fmt_bytes(rx), fmt_bytes(tx))
        }),
        &totals_row,
        |row, text| row.set_subtitle(&text),
    );
    totals_group.add(&totals_row);

    let tcp_row = adw::ActionRow::builder().title("TCP").build();
    bind(
        sensors::net_connections().map(|c| {
            format!(
                "{} established, {} listening",
                c.established_total(),
                c.tcp_listen + c.tcp6_listen,
            )
        }),
        &tcp_row,
        |row, text| row.set_subtitle(&text),
    );
    totals_group.add(&tcp_row);

    (iface_group, totals_group)
}

/// How short the per-interface card may be squeezed before the drawer scrolls
/// the whole page instead, in CSS px at the design baseline (through
/// [`crate::scale::scale`]): two interface rows plus the card's padding. A row
/// is about 68 px — the 1.846em sparkline (`assets/hytte-ui/style.css`), the
/// history row's 0.615em padding either side, the 2 px gap and the detail line
/// with its 4 px margin — and `.ts-net-card` pads 0.769em top and bottom, so
/// 2 × 68 + 23 ≈ 160. Below two rows a scrolling list stops reading as a list.
const INTERFACES_CARD_FLOOR: i32 = 160;

/// Mount `iface_group` as the Network page's per-interface card, scrolling its
/// own list instead of growing the page (#1728 item 2.5 — Mara: "make the card
/// itself scroll"). With a container fleet's worth of `veth*`/`vb-*` rows the
/// page would otherwise outgrow the screen, and the drawer's own scroller
/// (`crate::modal`) would scroll the whole page, the left column and the
/// Total/TCP card with it.
///
/// **How it gets the room.** The drawer's page scroller hands a page
/// `max(viewport height, the page's minimum height)` — its `GtkViewport` keeps
/// GTK's default `GTK_SCROLL_MINIMUM` vertical policy — not the page's
/// natural height. This scroller's own minimum is small (its scrollbar's, and
/// [`INTERFACES_CARD_FLOOR`]), so an overflowing page's minimum drops below
/// the drawer's cap and the page is allocated exactly the screen budget. The
/// right column's `GtkBox`, allocated less than it wants, gives every child its
/// minimum and shares the rest out towards their naturals
/// (`gtk_distribute_natural_allocation`); the Total/TCP card's minimum *is* its
/// natural, so this card is the one that takes the shortfall, and scrolls it.
/// A page that fits is allocated its natural height and nothing changes.
///
/// * `vscrollbar_policy = Automatic` is what frees the minimum from the rows;
///   `hscrollbar_policy = Never` with the natural width propagated keeps the
///   card exactly as wide as the group it wraps, and the page with it.
/// * **No `vexpand`.** The shrink above needs none — a box gives an underfed
///   child the remainder without it — and with it, a page that fits would
///   stretch this card down to the bottom of a taller left column.
/// * `.ts-net-card` goes on the **scroller**, not the group: the card's frame
///   (background, border, rounded corners, padding) stays put and the rows
///   scroll inside it, where on the group the frame itself would scroll and be
///   cut off at the viewport's edges. The stylesheet's descendant rules
///   (`.ts-net-card list.boxed-list` flattening the group's own boxed list onto
///   the card, keeping its separators) reach the group through the scroller
///   unchanged.
/// * The floor is a layout manager, [`floored_height::FlooredHeight`], on a
///   bin around the scroller, **not** `min_content_height`:
///   `gtk_scrolled_window_measure` clamps the scroller's *natural* height to
///   that too, so a one-interface card would have been padded out to the
///   floor on a page that fits. The layout manager raises only the minimum,
///   and only up to the card's natural height. Past the floor, the page's
///   minimum exceeds the drawer's budget and the drawer scrolls the whole
///   page — its generic fallback for a page with nothing left to shrink.
pub(super) fn interfaces_card(iface_group: &adw::PreferencesGroup) -> gtk::Widget {
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .child(iface_group)
        .build();
    scroller.add_css_class("ts-net-card");
    let card = adw::Bin::new();
    card.set_child(Some(&scroller));
    card.set_layout_manager(Some(floored_height::FlooredHeight::new(
        crate::scale::scale(INTERFACES_CARD_FLOOR),
    )));
    // #1730: the card follows its group's visibility, which `bind_iface_rows`
    // keeps in step with the group having rows. A GObject property binding holds
    // both ends weakly, so neither widget pins the other.
    iface_group
        .bind_property("visible", &card, "visible")
        .sync_create()
        .build();
    card.upcast()
}

/// A `GtkLayoutManager` that measures and allocates its widget's child exactly
/// as `GtkBinLayout` does, except that the **minimum height** is raised to a
/// floor — but never past the child's natural height. The one thing
/// `gtk_widget_set_size_request` and `min_content_height` cannot express:
/// both raise the natural height along with the minimum (GTK keeps natural ≥
/// minimum), so a child shorter than the floor would be padded out to it. Here
/// a child shorter than the floor keeps its natural height and is simply not
/// shrinkable, and a taller one shrinks no further than the floor. The shape of
/// `widgets::mpris`' `FrozenSize`, the shell's other layout manager.
mod floored_height {
    use hytte::gtk::glib;
    use hytte::gtk::subclass::prelude::ObjectSubclassIsExt;

    mod imp {
        use std::cell::Cell;

        use hytte::gtk::prelude::WidgetExt;
        use hytte::gtk::subclass::prelude::*;
        use hytte::gtk::{self, glib};

        #[derive(Default)]
        pub struct FlooredHeight {
            pub floor: Cell<i32>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for FlooredHeight {
            const NAME: &'static str = "TsNetFlooredHeight";
            type Type = super::FlooredHeight;
            type ParentType = gtk::LayoutManager;
        }

        impl ObjectImpl for FlooredHeight {}

        impl LayoutManagerImpl for FlooredHeight {
            /// `gtk_bin_layout_measure` — the largest of the laid-out
            /// children's requests — then the floor on the vertical minimum,
            /// capped at the natural so the request stays well-formed.
            fn measure(
                &self,
                widget: &gtk::Widget,
                orientation: gtk::Orientation,
                for_size: i32,
            ) -> (i32, i32, i32, i32) {
                let (mut minimum, mut natural) = (0, 0);
                let mut child = widget.first_child();
                while let Some(w) = child {
                    if w.should_layout() {
                        let (child_min, child_nat, _, _) = w.measure(orientation, for_size);
                        minimum = minimum.max(child_min);
                        natural = natural.max(child_nat);
                    }
                    child = w.next_sibling();
                }
                if orientation == gtk::Orientation::Vertical {
                    minimum = minimum.max(self.floor.get().min(natural));
                }
                (minimum, natural, -1, -1)
            }

            /// Pass the allocation through untouched, as `gtk_bin_layout_allocate`
            /// does (`should_layout` guard included).
            fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, baseline: i32) {
                let mut child = widget.first_child();
                while let Some(w) = child {
                    if w.should_layout() {
                        w.allocate(width, height, baseline, None);
                    }
                    child = w.next_sibling();
                }
            }
        }
    }

    glib::wrapper! {
        /// See the module doc.
        pub struct FlooredHeight(ObjectSubclass<imp::FlooredHeight>)
            @extends hytte::gtk::LayoutManager;
    }

    impl FlooredHeight {
        /// A layout manager flooring its widget's minimum height at `floor` px
        /// (or at the child's natural height, if that is less).
        #[must_use]
        pub fn new(floor: i32) -> Self {
            let this: Self = glib::Object::new();
            this.imp().floor.set(floor);
            this
        }
    }
}

/// Diff `signal`'s per-interface rates into the two activity buckets:
/// `iface_group` holds the active rows inline, `idle_expander` collapses the
/// idle ones. Rows persist in `cache` so a `Sparkline` keeps its history
/// across bucket moves.
///
/// Split out of [`build_traffic_groups`] so this `bind` call site's `WeakRef`
/// contract (#224, `hytte-reactive/src/bind.rs:16-22`) can be driven with a
/// synthetic signal in tests, the same extraction #772 made for
/// `bind_device_groups`. The builder reads `sensors::network()` inline, which
/// `.expect()`s without a registered `Registry` (#831).
///
/// `idle_expander` is `bind`'s second-widget carve-out (#772): it is a sibling
/// of the bound `iface_group`, never the group itself, so capturing it
/// strongly is correct rather than a pin — `nix/lint-bind-pins.py`'s header
/// names this exact site.
fn bind_iface_rows<S>(
    iface_group: &adw::PreferencesGroup,
    idle_expander: &adw::ExpanderRow,
    signal: S,
    cache: &Rc<RefCell<HashMap<String, IfaceRow>>>,
) where
    S: Signal<Item = sensors::NetIo> + 'static,
{
    let idle_expander_for_bind = idle_expander.clone();
    let cache_for_bind = cache.clone();
    bind(signal, iface_group, move |iface_group, net| {
        let mut cache_mut = cache_for_bind.borrow_mut();

        // Whether the bucket layout needs rebuilding this tick (a row was
        // added, removed, or crossed the active/idle boundary). When nothing
        // structural changed we only refresh sparkline + rate text and leave
        // the widget tree untouched — no per-tick teardown.
        let mut structure_changed = false;

        // Remove interfaces that disappeared, detaching from their bucket.
        let live: HashSet<&str> = net
            .interfaces
            .iter()
            .map(|i| i.name.as_str())
            .filter(|&n| n != "lo")
            .collect();
        cache_mut.retain(|name, entry| {
            if live.contains(name.as_str()) {
                return true;
            }
            match entry.attached {
                Some(Bucket::Active) => iface_group.remove(&entry.container),
                Some(Bucket::Idle) => idle_expander_for_bind.remove(&entry.container),
                None => {}
            }
            structure_changed = true;
            false
        });

        // Update existing rows; create new ones for unseen names.
        for iface in net.interfaces.iter().filter(|i| i.name != "lo") {
            let combined = iface.rx_rate_bps + iface.tx_rate_bps;
            let value_text = format!(
                "\u{2193} {} \u{2191} {}",
                fmt_rate(iface.rx_rate_bps),
                fmt_rate(iface.tx_rate_bps),
            );
            if let Some(entry) = cache_mut.get_mut(&iface.name) {
                entry.spark.push(combined);
                entry.value.set_text(&value_text);
                // Sticky activity: reset on any traffic, else age toward idle.
                // Strictly `> 0.0` — any positive combined rate counts as
                // activity (the recommended default; a small rate floor is the
                // open knob).
                entry.ticks_since_nonzero = if combined > 0.0 {
                    0
                } else {
                    entry.ticks_since_nonzero.saturating_add(1)
                };
            } else {
                // A brand-new interface is bucketed by its *first* observed
                // rate, not defaulted to active: a flatlined new iface starts
                // idle so the panel is decluttered the instant it opens (no
                // ~60 s soft-start where every container veth shows inline);
                // an active one starts at ticks = 0. It arrives unplaced
                // (attached = None); the relayout below drops it into the
                // right bucket in sorted order.
                let mut entry = build_iface_traffic_row(iface);
                entry.spark.push(combined);
                entry.value.set_text(&value_text);
                entry.ticks_since_nonzero = if combined > 0.0 { 0 } else { GRACE_TICKS };
                cache_mut.insert(iface.name.clone(), entry);
                structure_changed = true;
            }
        }

        // If no row was added/removed, a relayout is still needed when any
        // surviving row crossed the active/idle boundary this tick.
        if !structure_changed {
            structure_changed = cache_mut
                .values()
                .any(|e| e.attached != Some(bucket_for(e.ticks_since_nonzero)));
        }

        if structure_changed {
            relayout(iface_group, &idle_expander_for_bind, &mut cache_mut);
        }

        // #1730: a group with no rows (the idle expander is only ever present
        // alongside a cached row) hides, and `interfaces_card` hides the whole
        // card with it — an empty scroller would otherwise report its
        // scrollbar's own minimum as the card's height.
        iface_group.set_visible(!cache_mut.is_empty());
    });
}

/// Rebuild the two-bucket layout: inline active rows (name-sorted) in `group`,
/// then the idle rows (name-sorted) collapsed behind `expander`, which is only
/// present when at least one interface is idle.
///
/// Rows are **reparented, never rebuilt** — each `IfaceRow` widget persists in
/// the cache, so its `Sparkline` keeps its accumulated history across bucket
/// moves. Only called when membership actually changed (add/remove/boundary
/// crossing), never every tick.
fn relayout(
    group: &adw::PreferencesGroup,
    expander: &adw::ExpanderRow,
    cache: &mut HashMap<String, IfaceRow>,
) {
    // Detach every currently-placed row from its bucket, then the expander
    // itself, so we can re-add in the correct order below.
    for entry in cache.values() {
        match entry.attached {
            Some(Bucket::Active) => group.remove(&entry.container),
            Some(Bucket::Idle) => expander.remove(&entry.container),
            None => {}
        }
    }
    if expander.parent().is_some() {
        group.remove(expander);
    }

    // Name-sorted so display order is stable across emissions.
    let mut names: Vec<String> = cache.keys().cloned().collect();
    names.sort();

    // Inline active rows first, in sorted order.
    let mut idle_count = 0usize;
    for name in &names {
        let Some(entry) = cache.get_mut(name) else {
            continue;
        };
        if bucket_for(entry.ticks_since_nonzero) == Bucket::Active {
            group.add(&entry.container);
            entry.attached = Some(Bucket::Active);
        } else {
            idle_count += 1;
        }
    }

    // No idle interfaces → no expander at all (never an empty one).
    if idle_count == 0 {
        return;
    }

    expander.set_title(&format!(
        "{idle_count} idle interface{}",
        if idle_count == 1 { "" } else { "s" }
    ));
    for name in &names {
        let Some(entry) = cache.get_mut(name) else {
            continue;
        };
        if bucket_for(entry.ticks_since_nonzero) == Bucket::Idle {
            expander.add_row(&entry.container);
            entry.attached = Some(Bucket::Idle);
        }
    }
    // Added last so the idle bucket sorts after the inline active rows.
    group.add(expander);
}

/// Per-interface traffic row holding the widgets the bind updates each
/// `sensors::network()` emission. Stored in the network drawer's
/// interface cache.
///
/// `container` is a `gtk::ListBoxRow` wrapper — adding *that* (rather than a
/// bare `gtk::Box`) to the `AdwPreferencesGroup` makes each interface a member
/// of the group's boxed-list, so the rows pick up the standard card section
/// separators. A non-`GtkListBoxRow` child added to an `AdwPreferencesGroup`
/// instead renders below the boxed-list with no separators — which is why the
/// live interfaces previously had none.
struct IfaceRow {
    container: gtk::ListBoxRow,
    spark: Sparkline,
    value: gtk::Label,
    /// Ticks (1 Hz samples) since this interface last showed a non-zero
    /// combined rate. Drives the sticky active/idle classification via
    /// [`bucket_for`]; a freshly built row starts at 0 (active).
    ticks_since_nonzero: u32,
    /// Which bucket the row is currently parented into, or `None` if it has
    /// not been laid out yet. Lets [`relayout`] detach the row from the right
    /// container and detect real bucket changes without churning the tree.
    attached: Option<Bucket>,
}

fn build_iface_traffic_row(iface: &sensors::NetInterface) -> IfaceRow {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 2);
    outer.set_hexpand(true);

    let (top_row, spark, top_value) = build_history_row(&iface.name);
    // Hide the right-hand label slot — units are shown in the detail row
    // below the graph, so the "B/s" label here is redundant (#83).
    top_value.set_visible(false);
    top_row.set_hexpand(true);
    outer.append(&top_row);

    let detail = gtk::Label::new(None);
    detail.add_css_class("ts-stat-value");
    detail.set_xalign(0.0);
    detail.set_margin_start(88);
    detail.set_margin_bottom(4);
    outer.append(&detail);

    // Wrap in a non-interactive ListBoxRow so the group renders it inside the
    // boxed-list (with separators) rather than as a separator-less child below
    // the list.
    let row = gtk::ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_hexpand(true);
    row.set_child(Some(&outer));

    IfaceRow {
        container: row,
        spark,
        value: detail,
        ticks_since_nonzero: 0,
        attached: None,
    }
}

/// #831 regression coverage for this file's widget-pinning `bind` call site,
/// in the shape `panels/connections.rs` established for #772: the apply
/// closure must take the `&adw::PreferencesGroup` `bind` hands it rather than
/// a strong clone captured from the enclosing scope, or the binding keeps the
/// group alive for its own lifetime and defeats #224's `WeakRef` contract
/// (`hytte-reactive/src/bind.rs:16-22`).
#[cfg(all(test, feature = "system-tests"))]
mod pin_tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use hytte::adw::{self, prelude::*};
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk;
    use hytte::services::sensors::{NetInterface, NetIo};

    use super::{IfaceRow, bind_iface_rows, interfaces_card};

    /// Run the GTK main loop until it has nothing left to dispatch.
    fn pump() {
        while gtk::glib::MainContext::default().iteration(false) {}
    }

    /// One interface carrying traffic, so it lands in the **active** bucket
    /// and the idle expander is never parented into the group.
    fn active(name: &str) -> NetInterface {
        NetInterface {
            name: name.to_owned(),
            rx_bytes_total: 1,
            tx_bytes_total: 1,
            rx_rate_bps: 1.0,
            tx_rate_bps: 1.0,
        }
    }

    /// Anti-vacuity guard for the pin test below: the binding must actually
    /// apply, or "the widget died" would prove nothing about the closure.
    #[gtk::test]
    fn iface_rows_binding_applies_a_value() {
        adw::init().expect("libadwaita init");
        let iface_group = adw::PreferencesGroup::new();
        let idle_expander = adw::ExpanderRow::new();
        let cache: Rc<RefCell<HashMap<String, IfaceRow>>> = Rc::new(RefCell::new(HashMap::new()));
        let net: Mutable<NetIo> = Mutable::new(NetIo::default());
        bind_iface_rows(&iface_group, &idle_expander, net.signal_cloned(), &cache);
        pump();

        // `lo` is filtered out by the apply body, so it doubles as a check
        // that the moved body is the one running.
        net.set(NetIo {
            interfaces: vec![active("lo"), active("eth0")],
        });
        pump();

        assert_eq!(
            cache.borrow().keys().collect::<Vec<_>>(),
            vec!["eth0"],
            "the emitted NetIo's interfaces must reach the group, minus loopback"
        );
        let cached = cache.borrow();
        let row = cached.get("eth0").expect("eth0 cached");
        assert!(
            matches!(row.attached, Some(super::Bucket::Active)),
            "an interface carrying traffic must be laid out into the active bucket"
        );
        assert!(
            row.container.parent().is_some(),
            "relayout must actually parent the row — `cache` is written before it runs"
        );
    }

    /// #1730: with no non-loopback interface the card is hidden and takes no
    /// height (its empty scroller would otherwise report its scrollbar's own
    /// minimum); the first interface shows it, and losing the last hides it.
    ///
    /// **Falsified** by dropping the `set_visible` in `bind_iface_rows`: the
    /// card stays visible and measures the scrollbar's minimum.
    #[gtk::test]
    fn the_interfaces_card_is_hidden_while_the_group_has_no_rows() {
        adw::init().expect("libadwaita init");
        let iface_group = adw::PreferencesGroup::new();
        let idle_expander = adw::ExpanderRow::new();
        let cache: Rc<RefCell<HashMap<String, IfaceRow>>> = Rc::new(RefCell::new(HashMap::new()));
        let net: Mutable<NetIo> = Mutable::new(NetIo::default());
        iface_group.set_visible(false);
        let card = interfaces_card(&iface_group);
        bind_iface_rows(&iface_group, &idle_expander, net.signal_cloned(), &cache);
        pump();

        // Loopback alone is still zero interfaces.
        net.set(NetIo {
            interfaces: vec![active("lo")],
        });
        pump();
        assert!(!card.is_visible(), "no interfaces: the card is hidden");
        let (min, nat, _, _) = card.measure(gtk::Orientation::Vertical, 300);
        assert_eq!((min, nat), (0, 0), "a hidden card takes no height");

        net.set(NetIo {
            interfaces: vec![active("lo"), active("eth0")],
        });
        pump();
        assert!(card.is_visible(), "an interface appeared: the card shows");
        assert!(
            card.measure(gtk::Orientation::Vertical, 300).1 > 0,
            "and takes height"
        );

        net.set(NetIo::default());
        pump();
        assert!(!card.is_visible(), "the last interface left: hidden again");
    }

    /// Falsified by reintroducing the `iface_group_for_bind` strong clone the
    /// apply closure used to capture: with it, `drop(iface_group)` is not the
    /// last strong ref and the weak upgrade still succeeds.
    ///
    /// The `idle_expander` clone the closure *does* keep is the #772 carve-out.
    /// The test drops its own `idle_expander` handle before the group, so the
    /// widget survives only because the apply closure still holds it — which
    /// is exactly the point: a live carve-out clone of a *sibling* widget does
    /// not keep the bind target alive.
    #[gtk::test]
    fn iface_rows_binding_does_not_pin_iface_group() {
        adw::init().expect("libadwaita init");
        let iface_group = adw::PreferencesGroup::new();
        let idle_expander = adw::ExpanderRow::new();
        let weak = iface_group.downgrade();
        let cache: Rc<RefCell<HashMap<String, IfaceRow>>> = Rc::new(RefCell::new(HashMap::new()));
        let net: Mutable<NetIo> = Mutable::new(NetIo {
            interfaces: vec![active("eth0")],
        });
        bind_iface_rows(&iface_group, &idle_expander, net.signal_cloned(), &cache);
        pump();

        // The per-interface rows are children of the group; a GTK child holds
        // no reference to its parent, and the cache is what would otherwise
        // outlive the drop below.
        drop(cache);
        drop(idle_expander);
        drop(iface_group);

        assert!(
            weak.upgrade().is_none(),
            "bind_iface_rows must not pin its iface_group: a strong clone captured by the apply \
             closure (rather than taking the closure's own `&adw::PreferencesGroup` argument from \
             `bind`) would keep this alive for the life of the binding, defeating #224's WeakRef \
             contract"
        );

        // The binding must release cleanly on the next emission, not panic on
        // a dead weak ref: `bind` upgrades, gets `None`, and breaks its loop.
        net.set(NetIo {
            interfaces: vec![active("eth1")],
        });
        pump();
    }
}

/// #1728 item 2.5 moved `.ts-net-card` off the per-interface group and onto
/// the scroller [`interfaces_card`] wraps it in, so the card's frame stays put
/// while its rows scroll. With the shipped stylesheet in effect, a card that
/// has nothing to scroll must measure and **paint** exactly what the old one
/// did — the class on the group, no scroller: the same padding, border and
/// rounded frame, and the group's own boxed list still flattened onto it by
/// `.ts-net-card list.boxed-list`, which now reaches it through the scroller.
/// Compared pixel for pixel, since that flattening is background and shadow
/// only and moves no size.
///
/// Where the sheet cannot be read the test **skips** with a line saying so,
/// unless `TROLLSHELL_REQUIRE_SHELL_CSS=1` turns that into a failure — the
/// `plugins::wire_map` render test's convention, and its reason (crane's
/// source filter keeps no `assets/trollshell/`).
///
/// **Falsified** by leaving the class off the scroller (the new card loses
/// the padding and border), and by scoping the flattening rule to a group
/// that wears the class itself (`preferencesgroup.ts-net-card list.boxed-list`:
/// the new card's list keeps libadwaita's own card around it).
#[cfg(all(test, feature = "system-tests"))]
mod card_style_tests {
    use std::time::{Duration, Instant};

    use hytte::adw::{self, prelude::*};
    use hytte::gtk::{self, gdk};

    use super::interfaces_card;

    /// The library and shell stylesheets, installed on the display for the
    /// life of the value — `plugins::wire_map`'s render-test shape.
    struct Styled(Vec<gtk::CssProvider>);

    impl Styled {
        fn install(shell_css: &str) -> Self {
            let display = gdk::Display::default().expect("a display");
            let library = gtk::CssProvider::new();
            library.load_from_path(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../assets/hytte-ui/style.css"
            ));
            gtk::style_context_add_provider_for_display(
                &display,
                &library,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            let shell = gtk::CssProvider::new();
            shell.load_from_string(shell_css);
            gtk::style_context_add_provider_for_display(
                &display,
                &shell,
                gtk::STYLE_PROVIDER_PRIORITY_USER,
            );
            Self(vec![library, shell])
        }
    }

    impl Drop for Styled {
        fn drop(&mut self) {
            if let Some(display) = gdk::Display::default() {
                for provider in &self.0 {
                    gtk::style_context_remove_provider_for_display(&display, provider);
                }
            }
        }
    }

    /// A header-less group of three fixed-height rows, as the real card is.
    fn group() -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::new();
        for _ in 0..3 {
            let row = gtk::ListBoxRow::new();
            row.set_activatable(false);
            row.set_selectable(false);
            row.set_size_request(200, 40);
            group.add(&row);
        }
        group
    }

    fn size(widget: &impl IsA<gtk::Widget>) -> (i32, i32, i32, i32) {
        let (min_w, nat_w, _, _) = widget.measure(gtk::Orientation::Horizontal, -1);
        let (min_h, nat_h, _, _) = widget.measure(gtk::Orientation::Vertical, nat_w);
        (min_w, nat_w, min_h, nat_h)
    }

    #[gtk::test]
    fn the_scrolling_interface_card_measures_what_the_plain_card_did() {
        let required =
            std::env::var_os("TROLLSHELL_REQUIRE_SHELL_CSS").is_some_and(|want| want == "1");
        let Ok(shell_css) = std::fs::read_to_string(crate::assets::path("style.css")) else {
            assert!(
                !required,
                "TROLLSHELL_REQUIRE_SHELL_CSS=1, but the shell stylesheet is not at {}",
                crate::assets::path("style.css").display(),
            );
            eprintln!(
                "SKIPPED: no shell stylesheet at {} (set TROLLSHELL_DATA_DIR)",
                crate::assets::path("style.css").display(),
            );
            return;
        };
        adw::init().expect("libadwaita init");
        let _styled = Styled::install(&shell_css);

        let bare = group();
        let plain = group();
        plain.add_css_class("ts-net-card");
        let scrolling = interfaces_card(&group());
        let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        column.append(&bare);
        column.append(&plain);
        column.append(&scrolling);
        // A margin all round, so a frame drawn a fraction of a pixel outside
        // its allocation is still inside what gets painted.
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for set in [
            gtk::Widget::set_margin_top,
            gtk::Widget::set_margin_bottom,
            gtk::Widget::set_margin_start,
            gtk::Widget::set_margin_end,
        ] {
            set(column.upcast_ref(), 8);
        }
        root.append(&column);
        let window = gtk::Window::new();
        window.set_decorated(false);
        window.set_child(Some(&root));
        window.present();
        // A fixed settle, as in the `wire_map` render test: the first
        // allocation can land before the style pass that sizes the rows.
        let settled = Instant::now() + Duration::from_millis(500);
        while Instant::now() < settled {
            gtk::glib::MainContext::default().iteration(false);
        }

        let (bare_size, old, new) = (size(&bare), size(&plain), size(&scrolling));
        // Cropped at the widget wearing the class in each — the group, and the
        // scroller inside the floor's bin: `.ts-net-card`'s em padding leaves
        // its frame a fraction of a pixel off the allocation, the same fraction
        // for both.
        let frame = scrolling
            .first_child()
            .expect("the floor's bin holds the card's scroller");
        let painted = paint(&window, &root);
        let (old_px, new_px) = (crop(&painted, &plain, &root), crop(&painted, &frame, &root));
        window.destroy();
        assert!(
            old.3 > bare_size.3,
            "sentinel: the shell stylesheet must be in effect — `.ts-net-card` pads the card \
             (plain {old:?}, bare {bare_size:?})"
        );
        assert_eq!(
            (new.0, new.1, new.3),
            (old.0, old.1, old.3),
            "the scrolling card (class on the scroller) measures the minimum and natural \
             width and the natural height the plain card (class on the group) did \
             (scrolling {new:?}, plain {old:?})"
        );
        assert!(
            new.2 <= old.2,
            "…and only its minimum height may be lower — that is what lets it scroll"
        );
        assert_eq!(
            new_px.0, old_px.0,
            "premise: both cards were painted at the same size"
        );
        let differing = old_px
            .1
            .chunks(4)
            .zip(new_px.1.chunks(4))
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(
            differing, 0,
            "the scrolling card must paint pixel for pixel what the plain card did — the same \
             frame, and the group's list flattened onto it ({differing} pixels differ)"
        );
    }

    /// `root` painted, as its row stride and RGBA bytes.
    fn paint(window: &gtk::Window, root: &gtk::Box) -> (usize, Vec<u8>) {
        let paintable = gtk::WidgetPaintable::new(Some(root));
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, f64::from(root.width()), f64::from(root.height()));
        let node = snapshot.to_node().expect("the cards painted something");
        let texture = window
            .renderer()
            .expect("a realized window has a renderer")
            .render_texture(&node, None);
        let stride = usize::try_from(texture.width()).expect("width") * 4;
        let mut bytes = vec![0_u8; stride * usize::try_from(texture.height()).expect("height")];
        texture.download(&mut bytes, stride);
        (stride, bytes)
    }

    /// `widget`'s rectangle out of `painted` (`root` as painted by [`paint`]),
    /// as `(width, height)` and its RGBA bytes row by row.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn crop(
        (stride, bytes): &(usize, Vec<u8>),
        widget: &impl IsA<gtk::Widget>,
        root: &gtk::Box,
    ) -> ((usize, usize), Vec<u8>) {
        let bounds = widget
            .compute_bounds(root)
            .expect("laid out under the root");
        let (x, y) = (bounds.x().round() as usize, bounds.y().round() as usize);
        let (width, height) = (
            bounds.width().round() as usize,
            bounds.height().round() as usize,
        );
        let mut out = Vec::with_capacity(width * height * 4);
        for row in y..y + height {
            let start = row * stride + x * 4;
            out.extend_from_slice(&bytes[start..start + width * 4]);
        }
        ((width, height), out)
    }
}

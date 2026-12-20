//! Network drawer panel — two-column layout of flat per-card sections
//! (left: Connection + Wi-Fi + Wired cards; right: Total/TCP card — which ends
//! with an "Active connections" drill-down row — plus a per-interface graph
//! card, which scrolls its own list rather than letting the page outgrow the
//! screen, #1728). Backed by `networkd`, `resolved`, `sensors`, `wifi`, and
//! `netconn` services.

mod connection;
mod traffic;
mod wifi;
mod wired;

/// Shared with the bar chip (`widgets/network.rs`) — see
/// `connection::link_status_text`'s doc comment for why.
pub(crate) use connection::link_status_text;

use hytte::adw::{self, prelude::*};
use hytte::gtk;
use hytte::prelude::*;
use hytte::services::netconn;
use hytte::services::wifi as wifi_svc;

use crate::components::deep_link_row::deep_link_row;
use crate::components::layout::{finish_page, page_box, page_grid};

/// Inter-card spacing within a column; matches the grid's 12px row/column
/// spacing so both columns and the page padding read as one uniform rhythm.
const CARD_SPACING: i32 = 12;

/// Build a plain vertical column box that hosts top-level cards directly
/// (no parent `section()` wrapper). Each `AdwPreferencesGroup` added to it
/// renders as its own boxed-list card.
fn card_column() -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, CARD_SPACING);
    column.set_hexpand(true);
    column
}

pub fn panel_network() -> gtk::Widget {
    // Left column: Connection card, then Wi-Fi card, then Wired — each its own
    // top-level card (no parent "Configuration" wrapper).
    let conn = connection::build_connection_group();

    let wifi_group = wifi::build_wifi_group();
    // Hide the Wi-Fi card entirely when no adapter is present (e.g. a
    // desktop machine with no wireless hardware).
    bind(
        wifi_svc::adapter().map(|a| a.is_some()),
        &wifi_group,
        gtk::prelude::WidgetExt::set_visible,
    );

    // Wired (ethernet) card, after Wi-Fi. Hidden entirely when there are no
    // saved ethernet profiles (the common laptop case) so it never shows an
    // empty card.
    let wired_group = wired::build_wired_group();
    bind(
        wifi_svc::wired_profiles().map(|p| !p.is_empty()),
        &wired_group,
        gtk::prelude::WidgetExt::set_visible,
    );

    // Right column: live traffic — Total/TCP card on TOP, per-interface
    // graph card below. Each its own top-level card (no parent "Live"
    // wrapper), and both header-less (no "Traffic" title — rejected earlier).
    let (iface_group, totals_group) = traffic::build_traffic_groups();

    // "Active connections" drill-down now lives as the last row of the
    // Total/TCP card rather than its own separate card below the grid
    // (Mara, #161 item 3: "active connections could go into the total / tcp
    // card"). It opens Page::Connections for the full socket list; the
    // subtitle tracks the live socket / PID counts. `deep_link_row` returns
    // an `AdwActionRow` (a `GtkListBoxRow`), so it joins the card's boxed-list
    // with separators rather than rendering below it.
    let drill = deep_link_row(
        "Active connections",
        None,
        "network-workgroup-symbolic",
        crate::modal::Page::Connections,
    );
    bind(
        netconn::connections().map(|cs| {
            let total = cs.len();
            let with_pid = cs.iter().filter(|c| c.pid.is_some()).count();
            format!("{total} sockets, {with_pid} with PID")
        }),
        &drill,
        |row, txt| row.set_subtitle(&txt),
    );
    totals_group.add(&drill);

    page_layout(
        &[&conn, &wifi_group, &wired_group],
        &totals_group,
        &iface_group,
    )
}

/// Lay the Network page out around its cards: `left_cards` stacked in the left
/// column, `totals` over the per-interface card (`interfaces`, mounted through
/// [`traffic::interfaces_card`]) in the right one, all in the shared two-column
/// grid inside the standard page clamp.
///
/// Every card wears `.ts-net-card`, which makes a whole `PreferencesGroup` one
/// card with its header (title/description/suffix) *inside* the card surface,
/// rather than libadwaita's default floating title above a separately-carded
/// boxed-list — the per-interface card on the scroller it scrolls in, see
/// [`traffic::interfaces_card`].
///
/// Split out of [`panel_network`] so the drawer's display tests can mount this
/// exact layout with stand-in cards: the real ones `.expect()` the networkd,
/// Wi-Fi, netconn and sensors services, which a `#[gtk::test]` has no booted
/// `App` to provide. `pub(crate)` for that reason alone.
pub(crate) fn page_layout(
    left_cards: &[&adw::PreferencesGroup],
    totals: &adw::PreferencesGroup,
    interfaces: &adw::PreferencesGroup,
) -> gtk::Widget {
    let outer = page_box();
    outer.add_css_class("ts-popup-column");
    outer.set_spacing(CARD_SPACING);

    let grid = page_grid();
    // The outer `page_box` already contributes `ts-modal-page` padding; strip
    // the duplicate from the grid so the columns align with the page edge.
    grid.remove_css_class("ts-modal-page");

    let left = card_column();
    for card in left_cards {
        card.add_css_class("ts-net-card");
        left.append(*card);
    }
    grid.attach(&left, 0, 0, 1, 1);

    let right = card_column();
    totals.add_css_class("ts-net-card");
    right.append(totals);
    right.append(&traffic::interfaces_card(interfaces));
    grid.attach(&right, 1, 0, 1, 1);

    outer.append(&grid);

    finish_page(&outer)
}

/// Pill-styled label used for connection states (connected / known) and
/// link operational states. Always vertically centered for use as an
/// `ActionRow` suffix.
pub(super) fn pill_label(text: &str, variant_class: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_valign(gtk::Align::Center);
    label.add_css_class("ts-net-pill");
    label.add_css_class(variant_class);
    label
}

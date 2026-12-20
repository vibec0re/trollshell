//! Live column bottom: Wi-Fi adapter, scan controls, and network list.

use hytte::adw::{self, prelude::*};
use hytte::futures_signals::{map_ref, signal::Signal};
use hytte::gtk::{self};
use hytte::prelude::*;
use hytte::services::wifi;

use super::pill_label;
use crate::components::markup;
use crate::components::reactive_list::reactive_list;

pub(super) fn build_wifi_group() -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title("Wi-Fi").build();

    // Live description bound to (adapter, station, networks).
    let combined = map_ref! {
        let adapter = wifi::adapter(),
        let station = wifi::station(),
        let networks = wifi::networks() => {
            (adapter.clone(), station.clone(), networks.clone())
        }
    };
    bind(combined, &group, |g, (adapter, station, networks)| {
        let text = wifi_description_markup(adapter.as_ref(), station.as_ref(), &networks);
        g.set_description(Some(&text));
    });

    let header = build_wifi_header_suffix();
    group.set_header_suffix(Some(&header));

    // Network list inside a bounded ScrolledWindow. No forced min height
    // (so a short list sizes to its content rather than showing a tall empty
    // block) but a max cap so a long list stays scroll-bounded inside the
    // card. The `.ts-wifi-list` class only rounds the scroll corners now —
    // the distinct background was dropped so the list reads as part of the
    // same card.
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_hscrollbar_policy(gtk::PolicyType::Never);
    scrolled.set_vscrollbar_policy(gtk::PolicyType::Automatic);
    scrolled.set_propagate_natural_height(true);
    // Design-baseline px, routed through `scale()` so the cap tracks font size
    // / text-scaling (#708) — this is an inside-card list scroller, so it's
    // legitimately meant to grow with the font. That's *not* true of the
    // drawer's screen-height cap (the Stats page's alone until #1728, every
    // page's since, `modal.rs`): #787 deliberately pulled that one off `scale()`
    // because it's a live screen-space budget measured off the monitor, and
    // scaling an already-real-pixel number again would double-count the font
    // factor. Pinned alongside `connections.rs`'s and `notifications.rs`'s
    // siblings by `scale::tests::three_scroll_heights_scale_with_factor`.
    scrolled.set_max_content_height(crate::scale::scale(240));
    scrolled.set_hexpand(true);
    scrolled.add_css_class("ts-wifi-list");
    let networks_group = adw::PreferencesGroup::new();
    scrolled.set_child(Some(&networks_group));

    // Fold the scan list into a dedicated collapsible expander so it no longer
    // always fills the Wi-Fi card. The station/status info (header suffix +
    // description) stays inline; only the scanned-network list lives here. The
    // ScrolledWindow is a plain widget (not a GtkListBoxRow), so wrap it in a
    // non-interactive ListBoxRow — otherwise libadwaita renders it BELOW the
    // expander's boxed-list with no separators.
    let networks_expander = adw::ExpanderRow::builder()
        .title("Available networks")
        .build();
    let list_row = gtk::ListBoxRow::new();
    list_row.set_activatable(false);
    list_row.set_selectable(false);
    list_row.set_hexpand(true);
    list_row.set_child(Some(&scrolled));
    networks_expander.add_row(&list_row);
    group.add(&networks_expander);

    // Subtitle tracks the scanned-network count, matching the sibling
    // expanders (All links / DNS) in the Connection card.
    bind(
        wifi::networks().map(|nets| match nets.len() {
            0 => "No networks".to_string(),
            1 => "1 network".to_string(),
            n => format!("{n} networks"),
        }),
        &networks_expander,
        |w, sub| w.set_subtitle(&sub),
    );

    // Power-off greying for the network list (Switch stays sensitive).
    bind(
        wifi::adapter().map(|a| a.is_some_and(|ad| ad.powered)),
        &scrolled,
        gtk::prelude::WidgetExt::set_sensitive,
    );

    reactive_list(
        &networks_group,
        wifi::networks(),
        |net: &wifi::WifiNetwork| build_network_row(net),
        Some(|| {
            adw::ActionRow::builder()
                .title("No networks found")
                .subtitle("Tap Scan to refresh")
                .activatable(false)
                .build()
        }),
    );

    group
}

fn build_wifi_header_suffix() -> gtk::Box {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.set_valign(gtk::Align::Center);

    let power_switch = gtk::Switch::new();
    power_switch.set_valign(gtk::Align::Center);
    bind(
        wifi::adapter().map(|a| a.is_some()),
        &power_switch,
        gtk::prelude::WidgetExt::set_sensitive,
    );
    bind_two_way(
        wifi::adapter().map(|a| a.is_some_and(|ad| ad.powered)),
        &power_switch,
        gtk::Switch::set_active,
        |w| w.connect_active_notify(|sw| wifi::set_powered(sw.is_active())),
    );
    header.append(&power_switch);

    let scan_btn = gtk::Button::with_label("Scan");
    scan_btn.connect_clicked(|_| wifi::scan());
    bind(
        scan_sensitive_signal(wifi::adapter(), wifi::station()),
        &scan_btn,
        gtk::prelude::WidgetExt::set_sensitive,
    );
    header.append(&scan_btn);

    let spinner = gtk::Spinner::new();
    spinner.set_valign(gtk::Align::Center);
    bind(
        wifi::station().map(|s| s.is_some_and(|st| st.scanning)),
        &spinner,
        |w, scanning| {
            w.set_spinning(scanning);
            w.set_visible(scanning);
        },
    );
    header.append(&spinner);

    header
}

/// Whether Scan can be clicked: the radio is on and has a station that is
/// not scanning already. An adapter can be on with no station (AP mode, a
/// deleted netdev, the moments around a power toggle), and a scan then has
/// nothing to scan with (#1659).
fn scan_sensitive(adapter: Option<&wifi::Adapter>, station: Option<&wifi::Station>) -> bool {
    adapter.is_some_and(|a| a.powered) && station.is_some_and(|st| !st.scanning)
}

/// [`scan_sensitive`] over the service's signals: what the Scan button binds.
fn scan_sensitive_signal(
    adapter: impl Signal<Item = Option<wifi::Adapter>>,
    station: impl Signal<Item = Option<wifi::Station>>,
) -> impl Signal<Item = bool> {
    map_ref! {
        let adapter = adapter,
        let station = station => scan_sensitive(adapter.as_ref(), station.as_ref())
    }
}

/// [`wifi_description_text`], escaped for the Wi-Fi group's description.
///
/// `AdwPreferencesGroup`'s description label is hardcoded `use-markup="True"`
/// in libadwaita's template, with no property to turn off (see
/// `components::markup`), and the connected readout leads with the SSID —
/// a name anyone with a radio in range picks. Unescaped, a café's
/// `Tom & Jerry` was a markup parse error that blanked the line saying which
/// network you are on, and a `<span size="xx-large">` SSID re-styled it (#753's
/// rule; the rows below take `plain_text` instead). Split from the text so the
/// readout's wording stays testable as plain text.
fn wifi_description_markup(
    adapter: Option<&wifi::Adapter>,
    station: Option<&wifi::Station>,
    networks: &[wifi::WifiNetwork],
) -> String {
    markup::escape(&wifi_description_text(adapter, station, networks))
}

fn wifi_description_text(
    adapter: Option<&wifi::Adapter>,
    station: Option<&wifi::Station>,
    networks: &[wifi::WifiNetwork],
) -> String {
    let Some(a) = adapter else {
        return "No adapter".to_string();
    };
    if !a.powered {
        return "Disabled".to_string();
    }
    let Some(st) = station else {
        return "Disconnected".to_string();
    };
    match st.state {
        wifi::StationState::Connecting => "Connecting\u{2026}".to_string(),
        wifi::StationState::Roaming => "Roaming".to_string(),
        wifi::StationState::Connected => {
            if let Some(ssid) = &st.connected_ssid {
                if let Some(n) = networks.iter().find(|n| n.connected) {
                    let dbm = connected_readout_dbm(n);
                    format!("{ssid} \u{00b7} {dbm} dBm ({})", dbm_label(dbm))
                } else {
                    ssid.clone()
                }
            } else {
                "Connected".to_string()
            }
        }
        _ => "Disconnected".to_string(),
    }
}

/// The dBm the card's connected readout should name (#874).
///
/// After #871's SSID collapse a merged row's `signal_dbm` is the **max** across
/// the group, which is right for the row itself — it is what the list sorts on,
/// what the signal icon draws and what the subtitle prints, and those three
/// must agree. It is wrong for the description line, which claims to describe
/// *this link*: on a mesh you can be associated at −74 dBm (`ok`) while a
/// −53 dBm radio (`good`) is in range, and the max would report that stranger's
/// strength as this connection's.
///
/// So the readout — and **only** the readout — prefers the associated AP's own
/// signal. `None` (no backend populated it, or an older snapshot) falls back to
/// `signal_dbm`, which is the pre-#871 behaviour and exactly right for a
/// single-AP row where the two coincide anyway.
fn connected_readout_dbm(net: &wifi::WifiNetwork) -> i16 {
    net.active_signal_dbm.unwrap_or(net.signal_dbm)
}

/// Subtitle tail naming how many access points a row collapsed (#871), or an
/// empty string for the single-AP case.
fn ap_count_suffix(ap_count: usize) -> String {
    if ap_count >= 2 {
        format!(" \u{00b7} {ap_count} APs")
    } else {
        String::new()
    }
}

fn dbm_label(dbm: i16) -> &'static str {
    if dbm >= -50 {
        "excellent"
    } else if dbm >= -60 {
        "good"
    } else if dbm >= -75 {
        "ok"
    } else {
        "weak"
    }
}

fn build_network_row(net: &wifi::WifiNetwork) -> adw::ActionRow {
    // #871: a mesh / dual-band SSID collapses into one row, so say how many
    // radios folded in — it distinguishes "far from the only AP" from "far
    // from the nearest of many". Only at >= 2, since it would be noise on the
    // ~90% of rows that are a single AP (and always on the iwd backend, whose
    // rows are per-SSID already). Delete this one binding and the `{ap_count}`
    // it fills to go back to plain rows.
    let ap_count = ap_count_suffix(net.ap_count);
    let row = adw::ActionRow::builder().activatable(true).build();
    // The SSID is whatever any transmitter in radio range advertises: up to 32
    // arbitrary bytes, so `&`, `<` and `>` are all fair game. As Pango markup
    // a `Tom & Jerry` blanked the row and a `<span size="xx-large">` restyled
    // it — markup is never wanted here (#753).
    // It is switched off *before* the text is set: a label parses the markup
    // the moment it is handed, so the other order logs a `Gtk-WARNING` per
    // scan for a hostile SSID (#1564).
    markup::plain_text(&row);
    row.set_title(&net.ssid);
    row.set_subtitle(&format!(
        "{} dBm \u{00b7} {}{ap_count}",
        net.signal_dbm,
        security_label(&net.security)
    ));

    let icon = gtk::Image::from_icon_name(signal_icon(net.signal_dbm));
    row.add_prefix(&icon);

    // Pill suffix (only for connected / known states).
    if net.connected {
        row.add_suffix(&pill_label("Connected", "ts-pill-connected"));
    } else if net.known {
        row.add_suffix(&pill_label("Known", "ts-pill-known"));
    }

    let menu_btn = build_network_row_menu(net);
    row.add_suffix(&menu_btn);

    // Row activation: connect only when not currently connected.
    let connected = net.connected;
    let act_path = net.path.clone();
    row.connect_activated(move |_| {
        if !connected {
            wifi::connect_network(&act_path);
        }
    });

    row
}

/// Per-network "⋮" menu. Every button dismisses the popover through a
/// **weak** handle (#1176): the button is a descendant of the popover it
/// closes (`popover → popover_box → button`), so a strong `popover.clone()`
/// closes a refcount cycle GTK never breaks — and this list is rebuilt on
/// every scan result, so the leak is per network per rescan. Same fix and
/// same reasoning as `panels/bluetooth.rs`'s device menu;
/// `nix/lint-bind-pins.py` now reports the shape.
fn build_network_row_menu(net: &wifi::WifiNetwork) -> gtk::MenuButton {
    let menu_btn = gtk::MenuButton::new();
    menu_btn.set_icon_name("view-more-symbolic");
    menu_btn.set_valign(gtk::Align::Center);
    menu_btn.add_css_class("flat");
    menu_btn.set_tooltip_text(Some("More actions"));

    let popover = gtk::Popover::new();
    let popover_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    popover_box.set_margin_top(4);
    popover_box.set_margin_bottom(4);
    popover_box.set_margin_start(4);
    popover_box.set_margin_end(4);

    let net_path = net.path.clone();
    let known_path_opt = net.known_network_path.clone();

    if net.connected {
        let pop_for_disc = popover.downgrade();
        let disconnect_btn = gtk::Button::with_label("Disconnect");
        disconnect_btn.add_css_class("flat");
        disconnect_btn.add_css_class("destructive-action");
        disconnect_btn.connect_clicked(move |_| {
            wifi::disconnect();
            if let Some(pop) = pop_for_disc.upgrade() {
                pop.popdown();
            }
        });
        popover_box.append(&disconnect_btn);

        if let Some(known_path) = known_path_opt {
            let pop_for_forget = popover.downgrade();
            let forget_btn = gtk::Button::with_label("Forget");
            forget_btn.add_css_class("flat");
            forget_btn.add_css_class("destructive-action");
            forget_btn.connect_clicked(move |_| {
                wifi::forget(&known_path);
                if let Some(pop) = pop_for_forget.upgrade() {
                    pop.popdown();
                }
            });
            popover_box.append(&forget_btn);
        }
    } else {
        let pop_for_conn = popover.downgrade();
        let connect_path = net_path;
        let connect_btn = gtk::Button::with_label("Connect");
        connect_btn.add_css_class("flat");
        connect_btn.connect_clicked(move |_| {
            wifi::connect_network(&connect_path);
            if let Some(pop) = pop_for_conn.upgrade() {
                pop.popdown();
            }
        });
        popover_box.append(&connect_btn);

        if let Some(known_path) = known_path_opt {
            let pop_for_forget = popover.downgrade();
            let forget_btn = gtk::Button::with_label("Forget");
            forget_btn.add_css_class("flat");
            forget_btn.add_css_class("destructive-action");
            forget_btn.connect_clicked(move |_| {
                wifi::forget(&known_path);
                if let Some(pop) = pop_for_forget.upgrade() {
                    pop.popdown();
                }
            });
            popover_box.append(&forget_btn);
        }
    }

    popover.set_child(Some(&popover_box));
    menu_btn.set_popover(Some(&popover));
    menu_btn
}

fn security_label(security: &str) -> &'static str {
    match security {
        "open" => "Open",
        "psk" => "WPA2",
        "8021x" => "802.1x",
        "wep" => "WEP",
        _ => "Secured",
    }
}

fn signal_icon(dbm: i16) -> &'static str {
    if dbm >= -50 {
        "network-wireless-signal-excellent-symbolic"
    } else if dbm >= -60 {
        "network-wireless-signal-good-symbolic"
    } else if dbm >= -75 {
        "network-wireless-signal-ok-symbolic"
    } else {
        "network-wireless-signal-weak-symbolic"
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        ap_count_suffix, scan_sensitive_signal, wifi, wifi_description_markup,
        wifi_description_text,
    };
    use hytte::futures_signals::signal::{Signal, always};
    use std::task::{Context, Poll, Waker};

    #[test]
    fn single_ap_gets_no_badge() {
        assert_eq!(ap_count_suffix(1), "");
    }

    #[test]
    fn zero_is_treated_as_single() {
        // Defensive: no backend produces 0, and it must never render "0 APs".
        assert_eq!(ap_count_suffix(0), "");
    }

    #[test]
    fn merged_row_names_its_ap_count() {
        assert_eq!(ap_count_suffix(2), " \u{00b7} 2 APs");
        assert_eq!(ap_count_suffix(4), " \u{00b7} 4 APs");
    }

    // -- the connected readout names the AP we are on (#874) ------------------

    fn powered_adapter() -> wifi::Adapter {
        wifi::Adapter {
            path: "/adapter/0".to_string(),
            powered: true,
            name: "wlan0".to_string(),
        }
    }

    fn connected_station(ssid: &str) -> wifi::Station {
        wifi::Station {
            path: "/station/0".to_string(),
            state: wifi::StationState::Connected,
            scanning: false,
            connected_network: None,
            connected_ssid: Some(ssid.to_string()),
        }
    }

    /// Scan is clickable only with the radio on and a station that is not
    /// scanning already, as the Scan button's binding sees it (#1659).
    ///
    /// **Falsification:** gate it on `powered && !scanning` alone (the
    /// pre-#1659 binding) and the "on, no station" row fails; drop the
    /// power check and the "off" row does.
    #[test]
    fn scan_needs_the_radio_on_and_an_idle_station() {
        let off = wifi::Adapter {
            powered: false,
            ..powered_adapter()
        };
        let idle = || connected_station("home");
        let scanning = wifi::Station {
            scanning: true,
            ..idle()
        };
        let rows = [
            ("no adapter", None, Some(idle()), false),
            ("off", Some(off), Some(idle()), false),
            ("on, no station", Some(powered_adapter()), None, false),
            (
                "on, scanning",
                Some(powered_adapter()),
                Some(scanning),
                false,
            ),
            ("on, idle", Some(powered_adapter()), Some(idle()), true),
        ];
        let mut cx = Context::from_waker(Waker::noop());
        for (case, adapter, station, expected) in rows {
            let mut sensitive =
                std::pin::pin!(scan_sensitive_signal(always(adapter), always(station)));
            let first = sensitive.as_mut().poll_change(&mut cx);
            assert_eq!(first, Poll::Ready(Some(expected)), "{case}");
        }
    }

    /// A connected row as the NM backend produces it post-#871: `signal_dbm` is
    /// the group max, `active_signal_dbm` the AP we are associated to.
    fn connected_row(
        ssid: &str,
        signal_dbm: i16,
        active_signal_dbm: Option<i16>,
    ) -> wifi::WifiNetwork {
        wifi::WifiNetwork {
            path: "/ap/0".to_string(),
            ssid: ssid.to_string(),
            security: "psk".to_string(),
            known: true,
            connected: true,
            signal_dbm,
            known_network_path: None,
            ap_count: 3,
            active_signal_dbm,
        }
    }

    #[test]
    fn readout_names_the_associated_ap_not_the_group_max() {
        // The reporter's train mesh: on the -74 dBm carriage AP with a -53 dBm
        // one in the group. Reading the max would claim "excellent" over a
        // mediocre link.
        let nets = vec![connected_row("WIFI@DB", -53, Some(-74))];
        let text = wifi_description_text(
            Some(&powered_adapter()),
            Some(&connected_station("WIFI@DB")),
            &nets,
        );
        assert_eq!(text, "WIFI@DB \u{00b7} -74 dBm (ok)");
    }

    #[test]
    fn readout_falls_back_to_the_row_signal_when_no_active_signal_is_known() {
        // `None` is the pre-#874 shape (and any row a backend leaves
        // unpopulated): the readout must stay exactly as it was rather than
        // going blank or zero.
        let nets = vec![connected_row("WIFI@DB", -53, None)];
        let text = wifi_description_text(
            Some(&powered_adapter()),
            Some(&connected_station("WIFI@DB")),
            &nets,
        );
        assert_eq!(text, "WIFI@DB \u{00b7} -53 dBm (good)");
    }

    #[test]
    fn readout_is_unchanged_when_the_associated_ap_is_the_strongest() {
        // The two values coincide — the overwhelmingly common single-AP /
        // strongest-member case must read identically either way.
        let nets = vec![connected_row("FRITZ!Box", -45, Some(-45))];
        let text = wifi_description_text(
            Some(&powered_adapter()),
            Some(&connected_station("FRITZ!Box")),
            &nets,
        );
        assert_eq!(text, "FRITZ!Box \u{00b7} -45 dBm (excellent)");
    }

    /// The group description is markup, so the SSID it leads with must reach
    /// it escaped — and the readout's own wording must reach it unchanged.
    ///
    /// **Falsification:** return `wifi_description_text(..)` unescaped from
    /// `wifi_description_markup` → this reds.
    #[test]
    fn the_description_escapes_a_hostile_ssid() {
        let ssid = "Tom & <b>Jerry</b>";
        let nets = vec![connected_row(ssid, -45, Some(-45))];
        let markup = wifi_description_markup(
            Some(&powered_adapter()),
            Some(&connected_station(ssid)),
            &nets,
        );
        assert_eq!(
            markup,
            "Tom &amp; &lt;b&gt;Jerry&lt;/b&gt; \u{00b7} -45 dBm (excellent)"
        );
    }
}

/// The network rows render the SSID **literally** (#753's rule). Needs a
/// display server to construct the row, hence the `system-tests` gate.
///
/// **Falsification:** delete the `markup::plain_text` call in
/// `build_network_row` → this reds (the `&` blanks the title).
#[cfg(all(test, feature = "system-tests"))]
mod markup_tests {
    use hytte::adw;
    use hytte::gtk;
    use hytte::services::wifi;

    use super::build_network_row;
    use crate::components::markup::test_support::{
        MARKUP_WARNING, assert_shows, child_output, in_child,
    };

    const SSID: &str = "Tom & <span size=\"xx-large\">Jerry</span>";

    #[gtk::test]
    fn a_network_row_shows_a_hostile_ssid_literally() {
        adw::init().expect("libadwaita init");
        let net = wifi::WifiNetwork {
            path: "/ap/0".to_string(),
            ssid: "Tom & <span size=\"xx-large\">Jerry</span>".to_string(),
            security: "psk".to_string(),
            known: false,
            connected: false,
            signal_dbm: -60,
            known_network_path: None,
            ap_count: 1,
            active_signal_dbm: None,
        };
        let row = build_network_row(&net);
        assert_shows(&row, "Tom & <span size=\"xx-large\">Jerry</span>");
    }

    /// The list rebuilds this row on every scan, so a hostile SSID used to
    /// log one `Gtk-WARNING … from markup` per scan (#1564): the row was
    /// built with the title in the builder and `plain_text` afterwards.
    ///
    /// **Falsification:** put `.title(&net.ssid)` back on the builder in
    /// `build_network_row` (and drop the `set_title`) → this reds.
    #[gtk::test]
    fn building_a_network_row_logs_no_markup_warning() {
        if in_child() {
            return;
        }
        let out = child_output("panels::network::wifi::markup_tests::build_network_row_child");
        assert!(
            !out.contains(MARKUP_WARNING),
            "building the row logged a markup warning: {out}"
        );
    }

    /// Child body of [`building_a_network_row_logs_no_markup_warning`]: only
    /// runs when that test re-executes the binary on it.
    #[gtk::test]
    fn build_network_row_child() {
        if !in_child() {
            return;
        }
        adw::init().expect("libadwaita init");
        let net = wifi::WifiNetwork {
            path: "/ap/0".to_string(),
            ssid: SSID.to_string(),
            security: "psk".to_string(),
            known: false,
            connected: false,
            signal_dbm: -60,
            known_network_path: None,
            ap_count: 1,
            active_signal_dbm: None,
        };
        let row = build_network_row(&net);
        // The SSID really reached the title, so a missing warning means
        // something.
        assert_shows(&row, SSID);
    }
}

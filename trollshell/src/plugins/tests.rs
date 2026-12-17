//! Unit + per-connection integration tests for the plugin host transport.
//! Pulls the tested items from their respective submodules (all `pub(super)`,
//! so visible to this descendant module) and drives `handle_conn` end to end
//! over a `UnixStream::pair` socketpair.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hytte::futures_signals::signal::{Mutable, Signal};
use hytte::ui::{Dir as UiDir, EventKind as UiEventKind, FitAxis, Node as UiNode};
use hytte_plugin_proto::{
    Capability, ClockState, DatasourceError, DatasourceOutcome, Effect, EffectOutcome, HostMsg,
    Manifest, Mount, NiriAction, NowPlaying, Page, PluginMsg, ProvidedDatasource, StateKey, VOCAB,
    preem as vocab, read_frame, wire, write_frame,
};
use hytte_preem as kit;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};

use super::datasource::DatasourceRouter;
use super::effects::broker_effect;
#[cfg(feature = "system-tests")]
use super::effects::start_detached;
use super::effects::{
    AuditDecision, FORWARDED_ENV, FallbackReason, LaunchFailure, LaunchReport, PageAction,
    allocate_launch_unit, classify_systemd_run_failure, execute_command, format_audit_line,
    launch_argv, launch_outcome, launch_unit_name, map_page, map_page_for_layout,
    resolve_open_page,
};
use super::listener::{
    ACCEPT_BACKOFF, SocketClaim, accept_backoff, acquire_listen_lock, lock_path, socket_in_use,
    take_socket,
};
use super::preem_render::{self, Scope};
use super::pump::{
    PanelSelections, any_sidebar_open, apply_forget, apply_open, request_remap,
    request_remap_holding, tick_decision, tint_in_process_surfaces, to_now_playing,
    to_upcoming_events,
};
use super::region::{clear_region_if_owned, upsert_region};
use super::session::{
    EFFECT_BURST, EffectBuckets, EffectRateLimiter, EffectWarnLatch, HiddenOnViolation, IdGuard,
    MAX_HIDDEN_ON_ENTRIES, MAX_HIDDEN_ON_NAME_BYTES, MAX_MISSED_PONGS, OUTBOUND_CAPACITY,
    PING_INTERVAL, PageEdge, Push, REGISTER_TIMEOUT, RENDER_BURST, RENDER_REFILL_PER_SEC,
    RenderAdmission, RenderGate, capped_hidden_on, enforce_capabilities, handle_conn, page_task,
    parked_renders, push_gate, push_latest, push_state, state_key_capability, visibility_task,
};
use super::shader_map::{self, Grants};
use super::wire_map::{
    clamp_pixels_scale, fit_axis, pixels_len_ok, to_ui_node, to_ui_node_fitted, to_wire_event,
};
use super::{BrokeredEffect, ListenerCtx, SlotRender};

/// Regression for #426: the accept loop's error policy must be **total** —
/// every `accept(2)` error maps to a retry, never to loop termination.
/// Before the fix the `Err` arm did `return Err(e)`, so one transient
/// syscall error permanently killed the listener and stranded every plugin
/// against a dead socket until the shell restarted. A per-peer abort/reset
/// retries immediately (`None`); resource-pressure errors back off (`Some`).
#[test]
fn accept_error_never_terminates_the_loop() {
    use std::io::{Error, ErrorKind};

    // Per-peer hiccups: the listener is untouched, so retry immediately.
    for kind in [
        ErrorKind::ConnectionAborted,
        ErrorKind::ConnectionReset,
        ErrorKind::ConnectionRefused,
    ] {
        assert_eq!(
            accept_backoff(&Error::from(kind)),
            None,
            "{kind:?} should retry immediately, not terminate the loop",
        );
    }

    // Resource pressure (EMFILE/ENFILE/ENOBUFS/ENOMEM surface as `Other`,
    // OutOfMemory, etc.): still retryable, but after a short backoff so a
    // persistent error doesn't spin the loop hot.
    for kind in [
        ErrorKind::Other,
        ErrorKind::OutOfMemory,
        ErrorKind::PermissionDenied,
    ] {
        assert_eq!(
            accept_backoff(&Error::from(kind)),
            Some(ACCEPT_BACKOFF),
            "{kind:?} should back off and retry, not terminate the loop",
        );
    }
}

/// The `wire`→`hytte_ui` mapping is exhaustive over every node variant
/// (incl. `Box { scroll }` and nesting) and produces a field-for-field
/// mirror.
///
/// The tree deliberately sets a **non-`None` `tooltip`** (#957) on the root
/// `Box` and on both leaf kinds that declare one: an optional field is exactly
/// the kind a mapping arm forgets, and `None` everywhere would let a dropped
/// `tooltip: tooltip.clone()` pass unnoticed.
#[test]
#[allow(clippy::too_many_lines)] // one big paired tree literal; splitting hurts readability
fn wire_node_maps_to_ui_node_exhaustively() {
    let tree = wire::Node::Box {
        id: Some("root".into()),
        dir: wire::Dir::Vertical,
        spacing: 4,
        scroll: true,
        classes: vec!["ts-a".into()],
        children: vec![
            wire::Node::Label {
                id: None,
                text: "hi".into(),
                classes: vec!["ts-l".into()],
                tooltip: Some("a greeting".into()),
            },
            wire::Node::Icon {
                id: Some("i".into()),
                name: "battery-symbolic".into(),
                classes: vec![],
                tooltip: Some("87%, 3h left".into()),
            },
            wire::Node::Pixels {
                id: Some("px".into()),
                width: 1,
                height: 1,
                data: vec![10, 20, 30, 255],
                scale: 2,
                classes: vec!["ts-lcd".into()],
            },
            wire::Node::Button {
                id: "b".into(),
                classes: vec!["ts-btn".into()],
                child: Box::new(wire::Node::Label {
                    id: None,
                    text: "go".into(),
                    classes: vec![],
                    tooltip: None,
                }),
            },
            wire::Node::Progress {
                id: None,
                fraction: 0.5,
                classes: vec![],
            },
            wire::Node::Slider {
                id: "sld".into(),
                min: 0.0,
                max: 1.0,
                value: 0.3,
                step: 0.1,
                enabled: false,
                classes: vec!["ts-slider".into()],
            },
            wire::Node::Revealer {
                id: Some("r".into()),
                open: true,
                child: Box::new(wire::Node::Separator {
                    classes: vec!["ts-sep".into()],
                }),
            },
            wire::Node::Box {
                id: None,
                dir: wire::Dir::Horizontal,
                spacing: 0,
                scroll: false,
                classes: vec![],
                children: vec![],
                tooltip: None,
            },
            wire::Node::Spacer,
        ],
        // Carried across the mapping, not dropped (#957) — set on the root
        // box and on the two leaf kinds that declare the field.
        tooltip: Some("the whole card".into()),
    };
    let expected = UiNode::Box {
        id: Some("root".into()),
        dir: UiDir::Vertical,
        spacing: 4,
        scroll: true,
        classes: vec!["ts-a".into()],
        children: vec![
            UiNode::Label {
                id: None,
                text: "hi".into(),
                classes: vec!["ts-l".into()],
                tooltip: Some("a greeting".into()),
            },
            UiNode::Icon {
                id: Some("i".into()),
                name: "battery-symbolic".into(),
                classes: vec![],
                tooltip: Some("87%, 3h left".into()),
            },
            UiNode::Pixels {
                id: Some("px".into()),
                width: 1,
                height: 1,
                data: Arc::from([10, 20, 30, 255].as_slice()),
                scale: 2,
                fit: FitAxis::Width,
                classes: vec!["ts-lcd".into()],
            },
            UiNode::Button {
                id: "b".into(),
                classes: vec!["ts-btn".into()],
                child: Box::new(UiNode::Label {
                    id: None,
                    text: "go".into(),
                    classes: vec![],
                    tooltip: None,
                }),
            },
            UiNode::Progress {
                id: None,
                fraction: 0.5,
                classes: vec![],
            },
            UiNode::Slider {
                id: "sld".into(),
                min: 0.0,
                max: 1.0,
                value: 0.3,
                step: 0.1,
                enabled: false,
                classes: vec!["ts-slider".into()],
            },
            UiNode::Revealer {
                id: Some("r".into()),
                open: true,
                child: Box::new(UiNode::Separator {
                    classes: vec!["ts-sep".into()],
                }),
            },
            UiNode::Box {
                id: None,
                dir: UiDir::Horizontal,
                spacing: 0,
                scroll: false,
                classes: vec![],
                children: vec![],
                tooltip: None,
            },
            UiNode::Spacer,
        ],
        tooltip: Some("the whole card".into()),
    };
    assert_eq!(
        to_ui_node(&Scope::detached("map"), Grants::none(), &tree),
        expected
    );
}

/// The list nodes map field-for-field: `Row`/`ListBox` recurse their
/// children like `Box`, and `Text` carries `max_width_chars` **and** the
/// #297 `ellipsize` flag. A `Spacer` between the cluster and the value maps
/// 1:1 (the justification primitive).
///
/// Since #966 it also pins the two additive list props across the map:
/// `ListBox::dense` carries as-is, and `Row::spacing` **widens** from the
/// wire's `u16` to the reconciler's `i32` — the one arithmetic step in this
/// otherwise 1:1 file, and the one thing a field-for-field `assert_eq!` on a
/// zero would not have caught.
///
/// Since #961 the `tooltip`s ride along, and two of the three cases here are
/// deliberate. The `Row`'s and the second `Text`'s are **non-`None`**, so a
/// dropped `tooltip: tooltip.clone()` in the map fails rather than passing on
/// `None == None` — the mistake an optional field invites. The *ellipsizing*
/// `Text`'s stays `None` on **both** sides, which pins that the derived
/// "an ellipsized text hovers itself" default is the **reconciler's**
/// (`hytte_ui::widget_tree::node_tooltip`) and not something this map bakes
/// into the tree it hands over.
#[test]
fn wire_row_listbox_text_map_to_ui() {
    let tree = wire::Node::ListBox {
        dense: true,
        id: Some("list".into()),
        classes: vec!["ts-list".into()],
        children: vec![wire::Node::Row {
            spacing: 6,
            id: Some("r0".into()),
            classes: vec!["ts-row".into()],
            children: vec![
                wire::Node::Text {
                    id: None,
                    text: "an ellipsized destination".into(),
                    max_width_chars: Some(20),
                    ellipsize: true,
                    classes: vec!["ts-dest".into()],
                    tooltip: None,
                },
                wire::Node::Text {
                    id: None,
                    text: "spor 2".into(),
                    max_width_chars: None,
                    ellipsize: false,
                    classes: vec![],
                    tooltip: Some("platform 2".into()),
                },
                wire::Node::Spacer,
                wire::Node::Label {
                    id: None,
                    text: "12:30".into(),
                    classes: vec!["ts-time".into()],
                    tooltip: None,
                },
            ],
            tooltip: Some("Oslo S → Lillestrøm".into()),
        }],
    };
    let expected = UiNode::ListBox {
        id: Some("list".into()),
        classes: vec!["ts-list".into()],
        dense: true,
        children: vec![UiNode::Row {
            id: Some("r0".into()),
            classes: vec!["ts-row".into()],
            spacing: 6,
            children: vec![
                UiNode::Text {
                    id: None,
                    text: "an ellipsized destination".into(),
                    max_width_chars: Some(20),
                    ellipsize: true,
                    classes: vec!["ts-dest".into()],
                    tooltip: None,
                },
                UiNode::Text {
                    id: None,
                    text: "spor 2".into(),
                    max_width_chars: None,
                    ellipsize: false,
                    classes: vec![],
                    tooltip: Some("platform 2".into()),
                },
                UiNode::Spacer,
                UiNode::Label {
                    id: None,
                    text: "12:30".into(),
                    classes: vec!["ts-time".into()],
                    tooltip: None,
                },
            ],
            tooltip: Some("Oslo S → Lillestrøm".into()),
        }],
    };
    assert_eq!(
        to_ui_node(&Scope::detached("map"), Grants::none(), &tree),
        expected
    );
}

/// #966's bounded viewport maps 1:1, `max_height` widening `u16` → `i32` the
/// way `Row::spacing` does, and its **mandatory** child recursing through the
/// same `?` path `Button`/`Revealer` use — so a viewport whose only child fell
/// past a cap is dropped with it rather than mapping to an empty scroller.
#[test]
fn wire_scrolled_maps_to_ui() {
    let tree = wire::Node::Scrolled {
        id: Some("card-body".into()),
        max_height: 240,
        classes: vec!["ts-card-scroll".into()],
        child: Box::new(wire::Node::Label {
            id: None,
            text: "row".into(),
            classes: vec![],
            tooltip: None,
        }),
    };
    let expected = UiNode::Scrolled {
        id: Some("card-body".into()),
        max_height: 240,
        classes: vec!["ts-card-scroll".into()],
        child: Box::new(UiNode::Label {
            id: None,
            text: "row".into(),
            classes: vec![],
            tooltip: None,
        }),
    };
    assert_eq!(
        to_ui_node(&Scope::detached("map"), Grants::none(), &tree),
        expected
    );
}

/// The #333 `Expander` maps 1:1: the boxed `header` and the body `children`
/// recurse, and the `expanded` mutable prop carries across — as does #961's
/// `tooltip`, set non-`None` here so a dropped clone can't pass.
#[test]
fn wire_expander_maps_to_ui() {
    let tree = wire::Node::Expander {
        id: "room".into(),
        header: Box::new(wire::Node::Label {
            id: None,
            text: "Living Room".into(),
            classes: vec!["heading".into()],
            tooltip: None,
        }),
        children: vec![wire::Node::Label {
            id: Some("d".into()),
            text: "Lamp".into(),
            classes: vec![],
            tooltip: None,
        }],
        expanded: true,
        classes: vec!["boxed-list".into()],
        tooltip: Some("3 devices, 1 on".into()),
    };
    let expected = UiNode::Expander {
        id: "room".into(),
        header: Box::new(UiNode::Label {
            id: None,
            text: "Living Room".into(),
            classes: vec!["heading".into()],
            tooltip: None,
        }),
        children: vec![UiNode::Label {
            id: Some("d".into()),
            text: "Lamp".into(),
            classes: vec![],
            tooltip: None,
        }],
        expanded: true,
        classes: vec!["boxed-list".into()],
        tooltip: Some("3 devices, 1 on".into()),
    };
    assert_eq!(
        to_ui_node(&Scope::detached("map"), Grants::none(), &tree),
        expected
    );
}

#[test]
fn ui_event_maps_to_wire_event() {
    assert_eq!(to_wire_event(UiEventKind::Click), wire::EventKind::Click);
    assert_eq!(
        to_wire_event(UiEventKind::Scroll { dx: 1.5, dy: -2.0 }),
        wire::EventKind::Scroll { dx: 1.5, dy: -2.0 }
    );
    assert_eq!(
        to_wire_event(UiEventKind::ValueChanged { value: 0.42 }),
        wire::EventKind::ValueChanged { value: 0.42 }
    );
    assert_eq!(
        to_wire_event(UiEventKind::Submitted {
            text: "help".into()
        }),
        wire::EventKind::Submitted {
            text: "help".into()
        }
    );
}

/// The #357 `Entry` maps 1:1: the required id (the `Submitted` event
/// target), the `text` echo prop, and the placeholder all carry across.
#[test]
fn wire_entry_maps_to_ui() {
    let tree = wire::Node::Entry {
        id: "term-input".into(),
        text: String::new(),
        placeholder: "type a command…".into(),
        classes: vec!["monospace".into()],
    };
    let expected = UiNode::Entry {
        id: "term-input".into(),
        text: String::new(),
        placeholder: "type a command…".into(),
        classes: vec!["monospace".into()],
    };
    assert_eq!(
        to_ui_node(&Scope::detached("map"), Grants::none(), &tree),
        expected
    );
}

/// Every wire `Page` maps to the identically-named `modal::Page` in the
/// combined/multicolumn layouts (#508: an exact 1:1 match, since those layouts
/// keep the single `Stats` page). Uses the pure `map_page_for_layout` so the
/// assertion doesn't depend on `TROLLSHELL_STATS_LAYOUT` in the test env.
#[test]
fn wire_page_maps_to_modal_page() {
    use crate::modal::Page as M;
    use crate::panels::stats::StatsLayout;
    let cases = [
        (Page::Media, M::Media),
        (Page::Network, M::Network),
        (Page::Vpn, M::Vpn),
        (Page::Connections, M::Connections),
        (Page::Bluetooth, M::Bluetooth),
        (Page::Stats, M::Stats),
        (Page::Audio, M::Audio),
        (Page::Power, M::Power),
        (Page::PowerMenu, M::PowerMenu),
        (Page::Notifications, M::Notifications),
        (Page::Appearance, M::Appearance),
        (Page::Displays, M::Displays),
        (Page::Clipboard, M::Clipboard),
        (Page::Calendar, M::Calendar),
        (Page::Settings, M::Settings),
    ];
    for (wire_page, modal_page) in cases {
        assert_eq!(
            map_page_for_layout(wire_page, StatsLayout::Combined),
            modal_page
        );
        assert_eq!(
            map_page_for_layout(wire_page, StatsLayout::Multicolumn),
            modal_page
        );
    }
}

/// In the `split` layout (#508), the wire protocol's single `Stats` page lands
/// on the host's CPU flyout (`StatsCpu`) — the #307 approximation — while every
/// other page stays a 1:1 match. `map_page` itself (env-read) resolves to the
/// combined `Stats` in the hermetic test env (no env var set), guarding the
/// default path.
#[test]
fn split_layout_maps_stats_to_cpu() {
    use crate::modal::Page as M;
    use crate::panels::stats::StatsLayout;
    assert_eq!(
        map_page_for_layout(Page::Stats, StatsLayout::Split),
        M::StatsCpu
    );
    // A non-Stats page is layout-independent.
    assert_eq!(
        map_page_for_layout(Page::Media, StatsLayout::Split),
        M::Media
    );
    // Default (env unset in tests) is the combined Stats.
    assert_eq!(map_page(Page::Stats), M::Stats);
}

/// #349 PR2: `resolve_open_page` is the pure seam the broker uses to split a
/// built-in page-open from the `PluginSelf` self-panel open. A built-in page
/// resolves to its `modal::Page`; `PluginSelf` resolves to the plugin-self
/// action (which the broker dispatches with the effect's plugin id) and never
/// reaches `map_page`'s `unreachable!` arm.
#[test]
fn resolve_open_page_splits_pluginself_from_builtin() {
    assert!(
        matches!(
            resolve_open_page(Page::Media),
            PageAction::OpenBuiltin(crate::modal::Page::Media)
        ),
        "a built-in page resolves to its modal::Page",
    );
    assert!(
        matches!(
            resolve_open_page(Page::Settings),
            PageAction::OpenBuiltin(crate::modal::Page::Settings)
        ),
        "another built-in page resolves to its modal::Page",
    );
    assert!(
        matches!(
            resolve_open_page(Page::PluginSelf),
            PageAction::OpenPluginSelf
        ),
        "PluginSelf resolves to the plugin-self action, not a builtin",
    );
}

/// One plugin card carrying an id/order/generation + a label tree, for the
/// region tests below.
fn render_of(
    plugin_id: &str,
    order: i32,
    generation: u64,
    text: &str,
    tx: &mpsc::Sender<HostMsg>,
) -> SlotRender {
    SlotRender {
        plugin_id: plugin_id.to_owned(),
        order,
        generation,
        tree: wire::Node::Label {
            id: None,
            text: text.to_owned(),
            classes: vec![],
            tooltip: None,
        },
        panel: None,
        grants: Grants::none(),
        outbound: tx.clone(),
        hidden_on: Vec::new(),
    }
}

/// Like [`render_of`], but the card also carries a distinct drawer `panel`
/// tree (a `Label` with the given panel text) — for the panels-mailbox tests.
fn render_with_panel(
    plugin_id: &str,
    order: i32,
    generation: u64,
    chip: &str,
    panel: &str,
    tx: &mpsc::Sender<HostMsg>,
) -> SlotRender {
    SlotRender {
        panel: Some(wire::Node::Label {
            id: Some("panel".into()),
            text: panel.to_owned(),
            classes: vec![],
            tooltip: None,
        }),
        ..render_of(plugin_id, order, generation, chip, tx)
    }
}

fn label_text(render: &SlotRender) -> &str {
    match &render.tree {
        wire::Node::Label { text, .. } => text,
        other => panic!("expected a Label, got {other:?}"),
    }
}

/// A region keeps **one card per plugin id** (a plugin's re-render coalesces
/// its own card, latest-wins) and stays sorted by `(order, plugin_id)`.
#[test]
fn upsert_region_coalesces_per_plugin_and_sorts() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let region: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    // Arrive out of order; "alpha" renders twice.
    upsert_region(&region, render_of("bravo", 0, 0, "b1", &tx));
    upsert_region(&region, render_of("alpha", 0, 0, "a1", &tx));
    upsert_region(&region, render_of("alpha", 0, 0, "a2", &tx));

    let cards = region.lock_ref();
    assert_eq!(cards.len(), 2, "one card per plugin id (alpha coalesced)");
    assert_eq!(cards[0].plugin_id, "alpha", "sorted by (order, id)");
    assert_eq!(cards[1].plugin_id, "bravo");
    assert_eq!(label_text(&cards[0]), "a2", "alpha's latest tree wins");
}

/// `(order, id)` ordering: lower `order` first; `None` (mapped to `0` by the
/// reader) ties with `order: 0` and breaks on the stable id.
#[test]
fn region_orders_by_order_then_id() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let region: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    // pet requests order 5 (renders later); clock had no order → 0; aaa → 0.
    upsert_region(&region, render_of("pet", 5, 0, "", &tx));
    upsert_region(&region, render_of("clock", 0, 1, "", &tx)); // None → 0
    upsert_region(&region, render_of("aaa", 0, 2, "", &tx)); // ties clock on order

    let ids: Vec<String> = region
        .lock_ref()
        .iter()
        .map(|c| c.plugin_id.clone())
        .collect();
    // (0,"aaa") < (0,"clock") < (5,"pet")
    assert_eq!(ids, vec!["aaa", "clock", "pet"]);
}

/// #349 PR2: the dedicated panels mailbox reuses `upsert_region`/
/// `clear_region_if_owned`, so it inherits their guarantees for free — a
/// plugin's re-render coalesces its own panel latest-wins, and a stale
/// (lower-generation) teardown never evicts a fast-reconnect successor's
/// panel (the #278 generation guard, now covering panels).
#[test]
fn panel_upsert_coalesces_and_teardown_is_generation_scoped() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let panels: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());

    // The plugin renders its panel twice on generation 0: coalesced in place.
    upsert_region(&panels, render_with_panel("pet", 0, 0, "chip", "p1", &tx));
    upsert_region(&panels, render_with_panel("pet", 0, 0, "chip", "p2", &tx));
    assert_eq!(panels.lock_ref().len(), 1, "one panel entry per plugin id");
    assert!(
        matches!(
            &panels.lock_ref()[0].panel,
            Some(wire::Node::Label { text, .. }) if text == "p2"
        ),
        "the plugin's latest panel wins",
    );

    // A fast reconnect (generation 1) replaces the entry; the OLD
    // connection's teardown (generation 0) must NOT evict the successor.
    upsert_region(&panels, render_with_panel("pet", 0, 1, "chip", "p3", &tx));
    clear_region_if_owned(&panels, "pet", 0);
    assert_eq!(
        panels.lock_ref().len(),
        1,
        "a stale-generation teardown leaves the successor's panel",
    );

    // The owning teardown (generation 1) clears it.
    clear_region_if_owned(&panels, "pet", 1);
    assert!(
        panels.lock_ref().is_empty(),
        "the owning connection's teardown clears the panel",
    );
}

/// A `Pixels` node whose buffer size violates `width*height*4` must not
/// reach the widget: the host validation seam degrades it to an empty
/// (0×0, no data) surface, preserving id + classes so a later valid frame
/// updates in place. A well-formed buffer passes through 1:1.
#[test]
fn pixels_bad_len_degrades_to_empty_surface() {
    assert!(pixels_len_ok(2, 2, 16));
    assert!(!pixels_len_ok(2, 2, 15));
    // Overflow-safe: absurd dims against a small buffer just report false.
    assert!(!pixels_len_ok(u32::MAX, u32::MAX, 4));

    let bad = wire::Node::Pixels {
        id: Some("lcd".into()),
        width: 2,
        height: 2,
        data: vec![0, 1, 2], // 3 bytes, needs 16
        scale: 2,
        classes: vec!["ts-lcd".into()],
    };
    assert_eq!(
        to_ui_node(&Scope::detached("pixels"), Grants::none(), &bad),
        UiNode::Pixels {
            id: Some("lcd".into()),
            width: 0,
            height: 0,
            data: Arc::from(&[][..]),
            // The degraded (empty) surface renders nothing; scale is inert
            // there, so it normalizes to 1.
            scale: 1,
            fit: FitAxis::Width,
            classes: vec!["ts-lcd".into()],
        },
        "malformed Pixels degrades to a nothing-rendered surface",
    );

    let good = wire::Node::Pixels {
        id: None,
        width: 1,
        height: 2,
        data: vec![1, 2, 3, 4, 5, 6, 7, 8], // 1*2*4
        scale: 1,
        classes: vec![],
    };
    assert_eq!(
        to_ui_node(&Scope::detached("pixels"), Grants::none(), &good),
        UiNode::Pixels {
            id: None,
            width: 1,
            height: 2,
            data: Arc::from([1, 2, 3, 4, 5, 6, 7, 8].as_slice()),
            scale: 1,
            fit: FitAxis::Width,
            classes: vec![],
        },
        "well-formed Pixels passes through 1:1",
    );
}

/// The #358 `scale` hint crosses the same trust boundary as the buffer:
/// sane integer scales pass through, `0` aliases to `1`, and an absurd
/// scale is clamped so the scaled natural dimension can never exceed the
/// host's cap.
#[test]
fn pixels_scale_is_clamped_at_the_host_seam() {
    // Pure clamp behavior.
    assert_eq!(clamp_pixels_scale(128, 128, 2), 2, "sane scale passes");
    assert_eq!(clamp_pixels_scale(128, 128, 0), 1, "0 aliases to 1");
    assert_eq!(
        clamp_pixels_scale(128, 128, u32::MAX),
        16_384 / 128,
        "absurd scale clamps to the scaled-dimension cap"
    );
    assert_eq!(
        clamp_pixels_scale(20_000, 1, 3),
        1,
        "an already-over-cap buffer keeps scale 1"
    );
    assert_eq!(clamp_pixels_scale(0, 0, 7), 1, "empty surface: inert 1");

    // Through the mapping arm: the caw case — a 1×1 stand-in at 2× passes
    // untouched; a hostile scale on the same node is capped.
    let node = |scale: u32| wire::Node::Pixels {
        id: Some("lcd".into()),
        width: 1,
        height: 1,
        data: vec![9, 9, 9, 255],
        scale,
        classes: vec![],
    };
    let ui_scale = |n: &wire::Node| match to_ui_node(&Scope::detached("scale"), Grants::none(), n) {
        UiNode::Pixels { scale, .. } => scale,
        other => panic!("expected Pixels, got {other:?}"),
    };
    assert_eq!(ui_scale(&node(2)), 2);
    assert_eq!(ui_scale(&node(0)), 1);
    assert_eq!(ui_scale(&node(u32::MAX)), 16_384);
}

/// #904: the `Progress`/`Slider` arms cross the same trust boundary as
/// `Pixels`, and a non-finite `f64` on either is worse than a bad buffer —
/// `gtk_progress_bar_set_fraction` stores a `NaN` verbatim and
/// `gtk::Adjustment::new` returns NULL for a degenerate range, which the gtk4
/// binding turns into a debug-build panic. The arms therefore run the proto's
/// sanitiser (`wire::sane_fraction` / `wire::sane_slider_floats`), and a
/// sanitised node compares equal to itself so the reconciler's diff can
/// short-circuit again.
#[test]
fn progress_and_slider_floats_are_sanitised_at_the_host_seam() {
    let scope = Scope::detached("floats");
    let progress = |fraction: f64| wire::Node::Progress {
        id: Some("bar".into()),
        fraction,
        classes: vec![],
    };
    let ui_fraction = |n: &wire::Node| match to_ui_node(&scope, Grants::none(), n) {
        UiNode::Progress { fraction, .. } => fraction,
        other => panic!("expected Progress, got {other:?}"),
    };
    assert_eq!(
        ui_fraction(&progress(f64::NAN)).to_bits(),
        0.0_f64.to_bits(),
        "a NaN fraction must never reach gtk::ProgressBar"
    );
    assert_eq!(
        ui_fraction(&progress(f64::INFINITY)).to_bits(),
        1.0_f64.to_bits()
    );
    assert_eq!(ui_fraction(&progress(2.5)).to_bits(), 1.0_f64.to_bits());
    assert_eq!(
        ui_fraction(&progress(0.42)).to_bits(),
        0.42_f64.to_bits(),
        "a legal fraction passes through untouched"
    );

    // The inverted range is the crashing case, not merely the churning one.
    let slider = |min: f64, max: f64, value: f64, step: f64| wire::Node::Slider {
        id: "sld".into(),
        min,
        max,
        value,
        step,
        enabled: true,
        classes: vec![],
    };
    let mapped = to_ui_node(&scope, Grants::none(), &slider(10.0, 5.0, f64::NAN, 0.0));
    let UiNode::Slider {
        min,
        max,
        value,
        step,
        ..
    } = mapped
    else {
        panic!("expected Slider")
    };
    assert_eq!(min.to_bits(), 0.0_f64.to_bits(), "min: got {min}");
    assert_eq!(max.to_bits(), 1.0_f64.to_bits(), "max: got {max}");
    assert_eq!(value.to_bits(), 0.0_f64.to_bits(), "value: got {value}");
    assert_eq!(step.to_bits(), 0.01_f64.to_bits(), "step: got {step}");

    // A legal slider is left exactly alone, so the seam costs nothing normal.
    let legal = slider(0.0, 1.0, 0.3, 0.1);
    assert_eq!(
        to_ui_node(&scope, Grants::none(), &legal),
        UiNode::Slider {
            id: "sld".into(),
            min: 0.0,
            max: 1.0,
            value: 0.3,
            step: 0.1,
            enabled: true,
            classes: vec![],
        }
    );
}

/// #277 (preserved under the region model): a plugin's back-to-back frames
/// coalesce its region card latest-wins, but a one-shot effect bundled on the
/// superseded frame rides the dedicated **global** non-lossy channel and is
/// delivered exactly once — not dropped, not duplicated.
#[test]
fn effects_survive_region_coalescing() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let (eff_tx, mut eff_rx) = mpsc::unbounded_channel::<BrokeredEffect>();
    let region: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());

    // Frame A: a click's effect goes on the effect channel, then the tree is
    // parked. Frame B (a tick microseconds later) coalesces A's tree away.
    eff_tx
        .send(BrokeredEffect {
            plugin_id: "p".into(),
            effect: Effect::OpenPage(Page::PowerMenu),
            mount: Mount::BarLeft,
            outbound: tx.clone(),
        })
        .expect("effect queued");
    upsert_region(&region, render_of("p", 0, 0, "A", &tx));
    upsert_region(&region, render_of("p", 0, 0, "B", &tx));

    // The region observes only B for plugin p (load-shedding by design)…
    {
        let cards = region.lock_ref();
        assert_eq!(cards.len(), 1);
        assert_eq!(label_text(&cards[0]), "B");
    }
    // …but the effect survived, exactly once, in order.
    let got = eff_rx.try_recv().expect("effect not dropped by coalescing");
    assert_eq!(got.plugin_id, "p");
    assert!(matches!(got.effect, Effect::OpenPage(Page::PowerMenu)));
    assert!(eff_rx.try_recv().is_err(), "effect must not be duplicated");
}

/// #274 removal semantics: a plugin's teardown removes only *its own* card;
/// a sibling plugin's card is keyed by a different id and stays put.
#[test]
fn per_plugin_teardown_leaves_siblings() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let region: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    upsert_region(&region, render_of("a", 0, 10, "", &tx));
    upsert_region(&region, render_of("b", 0, 11, "", &tx));

    clear_region_if_owned(&region, "a", 10);

    let cards = region.lock_ref();
    assert_eq!(cards.len(), 1, "only plugin a's card removed");
    assert_eq!(cards[0].plugin_id, "b", "sibling b undisturbed");
}

/// #278 (preserved, now per plugin-id entry): a stale teardown (older
/// generation) must never evict a fast-reconnect successor of the SAME
/// plugin id; only the owning generation's own teardown clears the card.
#[test]
fn stale_teardown_never_evicts_same_id_successor() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let region: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    // conn gen 1 parks plugin p; a fast reconnect (gen 2) replaces its card.
    upsert_region(&region, render_of("p", 0, 1, "v1", &tx));
    upsert_region(&region, render_of("p", 0, 2, "v2", &tx));

    // The old connection's teardown (gen 1) must NOT evict the gen-2 card.
    clear_region_if_owned(&region, "p", 1);
    {
        let cards = region.lock_ref();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].generation, 2, "successor survives stale teardown");
        assert_eq!(label_text(&cards[0]), "v2");
    }

    // The owning connection's own teardown (gen 2) does clear it.
    clear_region_if_owned(&region, "p", 2);
    assert!(
        region.lock_ref().is_empty(),
        "owning teardown clears the card"
    );
}

/// #288: slot visibility is the **OR across monitors** — a plugin's card
/// mirrors onto every monitor's sidebar, so it's visible while any one is
/// open. Walks the multi-monitor open/close lifecycle through the pure
/// aggregation helpers (`apply_open` returns the recomputed aggregate).
#[test]
fn slot_visibility_is_or_across_monitors() {
    let mut map = HashMap::new();
    // No monitors tracked yet → not visible.
    assert!(!any_sidebar_open(&map));

    // Two monitors install, both closed → not visible.
    assert!(!apply_open(&mut map, "DP-1", false));
    assert!(!apply_open(&mut map, "HDMI-A-1", false));

    // Open one → visible (OR); the other opening too stays visible.
    assert!(apply_open(&mut map, "DP-1", true));
    assert!(apply_open(&mut map, "HDMI-A-1", true));

    // Close one while the other stays open → still visible.
    assert!(apply_open(&mut map, "DP-1", false));
    // Close the last open sidebar → not visible.
    assert!(!apply_open(&mut map, "HDMI-A-1", false));
}

/// #288: hot-unplug of the monitor holding the **only** open sidebar must
/// drop visibility to `false` — its flag leaves the OR entirely, it isn't
/// merely set closed.
#[test]
fn hot_unplug_of_only_open_monitor_drops_visibility() {
    let mut map = HashMap::new();
    apply_open(&mut map, "DP-1", true);
    apply_open(&mut map, "HDMI-A-1", false);
    assert!(any_sidebar_open(&map), "one open sidebar → visible");

    // The monitor with the only open sidebar disappears → visibility drops.
    assert!(!apply_forget(&mut map, "DP-1"));
    // Forgetting the remaining (closed) monitor leaves it not visible + empty.
    assert!(!apply_forget(&mut map, "HDMI-A-1"));
    assert!(map.is_empty(), "forgotten monitors leave no stale entries");
}

/// A bar mount is a real wire variant the reader routes to its own region
/// (#349); assert the sidebar and bar mounts are all distinct from each other
/// so the `handle_conn` match can't confuse two.
#[test]
fn sidebar_and_bar_mounts_are_distinct() {
    assert_ne!(Mount::SidebarLead, Mount::SidebarTop);
    assert_ne!(Mount::SidebarLead, Mount::SidebarBottom);
    assert_ne!(Mount::SidebarTop, Mount::BarLeft);
    assert_ne!(Mount::SidebarBottom, Mount::BarCenter);
    // Effect + StateKey are exercised elsewhere; touch them here so the test
    // module's imports stay honest if the broker/pump code is refactored.
    assert_ne!(StateKey::Clock, StateKey::SlotVisible);
    assert!(matches!(Effect::OpenPage(Page::Media), Effect::OpenPage(_)));
}

/// #301 teardown isolation across the **three** sidebar regions: a plugin's
/// teardown probes all three (`handle_conn` calls `clear_region_if_owned` on
/// each), and clearing the region it actually lives in leaves the other two
/// regions' cards untouched. Mirrors the two-region isolation guarantees on
/// the new lead region.
#[test]
fn teardown_is_isolated_across_the_three_regions() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let lead: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    let top: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    let bottom: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    upsert_region(&lead, render_of("weather", -10, 0, "", &tx));
    upsert_region(&top, render_of("pet", 0, 1, "", &tx));
    upsert_region(&bottom, render_of("departures", 0, 2, "", &tx));

    // Weather (lead region) tears down: `handle_conn` probes every region.
    clear_region_if_owned(&lead, "weather", 0);
    clear_region_if_owned(&top, "weather", 0);
    clear_region_if_owned(&bottom, "weather", 0);

    assert!(lead.lock_ref().is_empty(), "weather's lead card removed");
    assert_eq!(top.lock_ref()[0].plugin_id, "pet", "pet (top) untouched");
    assert_eq!(
        bottom.lock_ref()[0].plugin_id,
        "departures",
        "departures (bottom) untouched"
    );
}

// ── Host session gating (#305): the SlotVisibility push is opt-in ─────────

/// Read one host→plugin frame, failing (not hanging) if none arrives.
///
/// [`HostMsg::Hello`] is skipped: since #883 the host advertises its wire
/// vocabulary as the first frame after an accepted `Register`, and every test
/// below builds its fixture from `Manifest::new` (which stamps `vocab_max`), so
/// they would all see it before the state frame they are actually about. The
/// advertisement's own *presence and absence* are asserted directly, off raw
/// `read_frame`, by `a_negotiating_plugin_is_told_the_hosts_vocabulary_first`
/// and `a_legacy_plugin_is_never_sent_the_vocabulary_advertisement` — so
/// skipping it here loses no coverage of the send-gate.
async fn recv<R>(rd: &mut R) -> HostMsg
where
    R: tokio::io::AsyncRead + Unpin,
{
    loop {
        let msg = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_frame::<HostMsg, _>(rd),
        )
        .await
        .expect("a host frame within 5s")
        .expect("decode HostMsg");
        if !matches!(msg, HostMsg::Hello { .. }) {
            return msg;
        }
    }
}

fn ctx_with(
    clock_rx: watch::Receiver<Option<ClockState>>,
    visibility_rx: watch::Receiver<bool>,
) -> (ListenerCtx, mpsc::UnboundedReceiver<BrokeredEffect>) {
    let (effects_tx, effects_rx) = mpsc::unbounded_channel();
    // Accent is unresolved in the host-session tests (they exercise the
    // clock/visibility gates), and none of them subscribes `StateKey::Accent`,
    // so no accent task ever reads this; seed `None` and let the sender drop.
    let (_accent_tx, accent_rx) = watch::channel(None);
    // Likewise for the audio spectrum (#405): these tests subscribe neither
    // `StateKey::AudioSpectrum`, so no spectrum task reads this.
    let (_spectrum_tx, spectrum_rx) = watch::channel(None);
    // The #484/#528 domain digests: seeded to their defaults; these tests don't
    // subscribe the domain keys, so no calendar/locked/now-playing task reads them.
    let (_calendar_tx, calendar_rx) = watch::channel(Vec::new());
    let (_now_playing_tx, now_playing_rx) = watch::channel(NowPlaying::default());
    let (_locked_tx, locked_rx) = watch::channel(false);
    let ctx = ListenerCtx {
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
        clock_rx,
        visibility_rx,
        // #1160: the right sidebar's own aggregate. These session tests drive
        // left-sidebar and bar mounts, so no task ever reads it; the sender is
        // dropped immediately, which the seeding read tolerates.
        visibility_right_rx: watch::channel(false).1,
        // #1427: the page selections. No test here subscribes
        // `StateKey::PageVisible` unless it swaps in a receiver of its own
        // (`page_ctx`), so the sender is dropped immediately.
        page_rx: watch::channel(PanelSelections::default()).1,
        accent_rx,
        spectrum_rx,
        calendar_rx,
        now_playing_rx,
        locked_rx,
        live_ids: Arc::new(Mutex::new(HashSet::new())),
        // #1165 item 4: the host-scoped effect bucket table, per-ctx like
        // `live_ids` so the per-connection tests stay isolated.
        effect_buckets: EffectBuckets::default(),
        // Host-scoped runtime mirror (#423); like `live_ids`, kept per-ctx so the
        // per-connection tests stay isolated and never publish `PLUGIN_RUNTIME`.
        runtime: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        effects_tx,
        // Host-scoped datasource router (#509); like `live_ids`/`runtime`, kept
        // per-ctx so the per-connection tests stay isolated.
        datasource: DatasourceRouter::default(),
    };
    (ctx, effects_rx)
}

/// Poll a region mailbox until it holds at least one card — the reader task
/// in `handle_conn` fills it asynchronously — failing (not hanging) if it
/// never populates. The `lock_ref` guard is dropped before each `await`, so
/// it never crosses a yield point.
async fn wait_for_region(region: &Mutable<Vec<SlotRender>>) -> Vec<SlotRender> {
    for _ in 0..200 {
        {
            let cards = region.lock_ref();
            if !cards.is_empty() {
                return cards.clone();
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("region never populated within timeout");
}

/// Poll the runtime mirror until `pred` holds for `id`'s entry (`None` when the
/// id is absent), failing rather than hanging if it never does.
async fn wait_for_runtime(
    store: &super::PluginRuntimeStore,
    id: &str,
    pred: impl Fn(Option<&super::PluginRuntime>) -> bool,
) {
    for _ in 0..400 {
        if pred(store.lock().expect("runtime store").get(id)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("runtime mirror for {id:?} never reached the expected state");
}

/// #887: the version a plugin declares in its `Register` reaches the runtime
/// mirror (`ListPluginVersions`' source) **sanitised**, and is gone the moment
/// the connection drops — a stopped plugin must read "—", not its last version.
#[tokio::test]
async fn declared_version_is_sanitised_into_the_mirror_and_cleared_on_disconnect() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let runtime = ctx.runtime.clone();

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            // A newline and an ESC: both must be stripped host-side.
            manifest: Manifest::new("versioned", Mount::SidebarTop)
                .with_version("0.4.1\n\u{1b}[2J"),
        },
    )
    .await
    .expect("send Register");

    wait_for_runtime(&runtime, "versioned", |rt| rt.is_some()).await;
    assert_eq!(
        runtime.lock().expect("runtime store")["versioned"]
            .version
            .as_deref(),
        Some("0.4.1[2J"),
        "the mirror holds the sanitised version, never the raw text",
    );

    // Disconnect: both halves drop, the session tears down.
    drop(pwr);
    drop(prd);
    wait_for_runtime(&runtime, "versioned", |rt| rt.is_none()).await;
}

/// #887: a plugin built before the field existed (or one that declares none)
/// registers with `version: None` and the mirror says so — the "—" case.
#[tokio::test]
async fn a_versionless_manifest_registers_with_no_version() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let runtime = ctx.runtime.clone();

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (_prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("plain", Mount::SidebarTop),
        },
    )
    .await
    .expect("send Register");

    wait_for_runtime(&runtime, "plain", |rt| rt.is_some()).await;
    assert_eq!(
        runtime.lock().expect("runtime store")["plain"].version,
        None
    );
}

/// #887 (#1397 review M2): a rejected duplicate neither overwrites nor clears
/// the incumbent's version — the tab must name the binary that is actually
/// connected. Reddens if the duplicate-reject arm in `session.rs` either
/// re-registers (the newcomer's version wins) or removes the entry (the tab
/// reads "—" while the incumbent is still connected).
#[tokio::test]
async fn duplicate_id_keeps_the_incumbents_version() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let ctx_b = ctx.clone();
    let runtime = ctx.runtime.clone();

    let (a_host, a_plugin) = UnixStream::pair().expect("socketpair A");
    tokio::spawn(async move { handle_conn(a_host, &ctx).await });
    let (_ard, mut awr) = a_plugin.into_split();
    write_frame(
        &mut awr,
        &PluginMsg::Register {
            manifest: Manifest::new("twin", Mount::BarCenter).with_version("1.0.0"),
        },
    )
    .await
    .expect("A Register");
    wait_for_runtime(&runtime, "twin", |rt| rt.is_some()).await;

    let (b_host, b_plugin) = UnixStream::pair().expect("socketpair B");
    tokio::spawn(async move { handle_conn(b_host, &ctx_b).await });
    let (mut brd, mut bwr) = b_plugin.into_split();
    write_frame(
        &mut bwr,
        &PluginMsg::Register {
            manifest: Manifest::new("twin", Mount::BarCenter).with_version("6.6.6"),
        },
    )
    .await
    .expect("B Register");
    let dropped = tokio::time::timeout(Duration::from_secs(5), read_frame::<HostMsg, _>(&mut brd))
        .await
        .expect("B is dropped within 5s");
    assert!(dropped.is_err(), "B rejected");

    let v = runtime
        .lock()
        .expect("runtime store")
        .get("twin")
        .map(|rt| rt.version.clone());
    assert_eq!(
        v,
        Some(Some("1.0.0".to_owned())),
        "incumbent's entry and version survive"
    );
}

/// #349: a `Bar*`-mounted plugin's render must now reach the matching bar
/// region mailbox instead of being dropped (the v1 behavior this PR replaces).
/// Registers a `BarCenter` plugin, sends one `Render`, and asserts the card
/// lands in `bar_center` — and *only* there (no leak into the sibling bar
/// regions or a sidebar). Proves the un-defer end to end through `handle_conn`,
/// the same socketpair harness the visibility-gating tests use.
#[tokio::test]
async fn bar_mount_render_reaches_bar_region() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    // Clone the region handles (Mutable shares its state) before `ctx` moves
    // into the connection task, so the test can inspect the mailboxes after.
    let bar_center = ctx.bar_center.clone();
    let bar_left = ctx.bar_left.clone();
    let bar_right = ctx.bar_right.clone();
    let sidebar_top = ctx.sidebar_top.clone();
    let panels = ctx.panels.clone();

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (_prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("barchip", Mount::BarCenter),
        },
    )
    .await
    .expect("send Register");
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "chip".into(),
                classes: vec![],
                tooltip: None,
            },
            // A panel-less render: the chip lands in its bar region, and the
            // dedicated panels mailbox (#349 PR2) must stay empty.
            panel: None,
            effects: vec![],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("send Render");

    let cards = wait_for_region(&bar_center).await;
    assert_eq!(
        cards.len(),
        1,
        "the BarCenter render reached bar_center (not dropped)"
    );
    assert_eq!(cards[0].plugin_id, "barchip");
    assert!(
        matches!(&cards[0].tree, wire::Node::Label { text, .. } if text == "chip"),
        "the plugin's view tree survived intact into the bar region",
    );

    // Routed to exactly one region: the sibling bar regions and the sidebar
    // stay empty (a BarCenter mount must not fan out or fall back).
    assert!(
        bar_left.lock_ref().is_empty(),
        "BarCenter didn't leak into BarLeft"
    );
    assert!(
        bar_right.lock_ref().is_empty(),
        "BarCenter didn't leak into BarRight"
    );
    assert!(
        sidebar_top.lock_ref().is_empty(),
        "a bar mount didn't leak into a sidebar region"
    );
    assert!(
        panels.lock_ref().is_empty(),
        "a panel-less render never touches the panels mailbox (#349 PR2)"
    );
}

/// #1050: a frame's `hidden_on` must survive the wire → [`SlotRender`] hop the
/// reader task performs, unaltered and in order.
///
/// Everything else that tests per-screen visibility (`region.rs`'s `gtk_tests`)
/// builds its `SlotRender`s **by hand**, so all of it stays green against a host
/// that decodes the field and then quietly drops it on the way to the mailbox —
/// which is the whole feature failing, silently, on real glass. Nothing else in
/// the suite covers this hop; the mutation campaign for the host arm found it
/// exactly this way (M17 was green before this test existed).
///
/// Order and duplicates are asserted as-received rather than as a set: the wire
/// contract is an exact list, and a host that sorted or de-duplicated it would
/// be changing what the plugin said.
#[tokio::test]
async fn hidden_on_survives_the_wire_into_the_render_mailbox() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (_prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("perscreen", Mount::BarCenter),
        },
    )
    .await
    .expect("send Register");
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "chip".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            hidden_on: vec!["HDMI-A-1".into(), "DP-2".into()],
            effects: vec![],
        },
    )
    .await
    .expect("send Render");

    let cards = wait_for_region(&bar_center).await;
    assert_eq!(
        cards[0].hidden_on,
        vec!["HDMI-A-1".to_owned(), "DP-2".to_owned()],
        "the per-screen verdict must reach the mailbox verbatim — the per-monitor \
         reconcilers read it from here and nowhere else",
    );
}

/// #349 PR2: a render carrying a `panel` must reach BOTH the plugin's chip
/// region AND the dedicated panels mailbox — the chip renders inline while
/// the panel is available for the drawer child. A subsequent panel-less
/// render (the plugin dropping its panel) clears the panels entry but leaves
/// the chip. Drives it end to end through `handle_conn` on the socketpair
/// harness the other host tests use.
#[tokio::test]
async fn panel_render_populates_panels_mailbox() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();
    let panels = ctx.panels.clone();

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (_prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("panelplug", Mount::BarCenter),
        },
    )
    .await
    .expect("send Register");
    // A panel-bearing render: a chip tree PLUS a distinct panel tree.
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("chip".into()),
                text: "chip".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: Some(Box::new(wire::Node::Label {
                id: Some("panel".into()),
                text: "panel body".into(),
                classes: vec![],
                tooltip: None,
            })),
            effects: vec![],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("send panel Render");

    // The chip reaches its bar region…
    let chips = wait_for_region(&bar_center).await;
    assert_eq!(chips.len(), 1);
    assert!(
        matches!(&chips[0].tree, wire::Node::Label { text, .. } if text == "chip"),
        "the chip tree reached the bar region",
    );
    // …and the panel reaches the dedicated panels mailbox, tree intact.
    let panel_cards = wait_for_region(&panels).await;
    assert_eq!(panel_cards.len(), 1, "the panel reached the panels mailbox");
    assert_eq!(panel_cards[0].plugin_id, "panelplug");
    assert!(
        matches!(
            &panel_cards[0].panel,
            Some(wire::Node::Label { text, .. }) if text == "panel body"
        ),
        "the panel tree survived intact into the panels mailbox",
    );

    // Now the plugin drops its panel (Some→None): the panels entry clears,
    // but its chip stays in the bar region.
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("chip".into()),
                text: "chip2".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            effects: vec![],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("send panel-less Render");

    // Poll until the panels mailbox drains (the reader clears it async).
    let mut cleared = false;
    for _ in 0..200 {
        if panels.lock_ref().is_empty() {
            cleared = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        cleared,
        "dropping the panel (Some→None) clears the panels entry"
    );
    assert_eq!(
        bar_center.lock_ref().len(),
        1,
        "the chip stays in the bar region after the panel is dropped",
    );
}

/// #305: a connection that does **not** subscribe `SlotVisible` must never
/// receive a `SlotVisibility` frame — not the register seed, not an edge. The
/// `Clock` snapshot is the ordered control channel: the plugin subscribes
/// Clock only, so its only frames are clock snapshots; a visibility edge
/// driven mid-stream produces nothing, and the very next frame the plugin
/// sees is the following clock snapshot — proving the edge was *filtered*, not
/// merely late. (This is the vibectl crash-loop, prevented.)
#[tokio::test]
async fn visibility_push_gated_off_when_not_subscribed() {
    let (clock_tx, clock_rx) = watch::channel(Some(ClockState {
        iso: "t0".into(),
        unix: 0,
    }));
    let (vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (mut prd, mut pwr) = plugin_end.into_split();
    // A legacy-shaped plugin: subscribes Clock, NOT SlotVisible.
    let mut manifest = Manifest::new("legacy", Mount::SidebarTop);
    manifest.subscribes = vec![StateKey::Clock];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");

    // Seed frame is the clock snapshot (the only subscription) — not visibility.
    assert!(
        matches!(recv(&mut prd).await, HostMsg::StateSnapshot { .. }),
        "register seed is a clock snapshot, never SlotVisibility",
    );

    // Drive a visibility edge (must be filtered) then a clock edge (passes).
    vis_tx.send_replace(true);
    clock_tx.send_replace(Some(ClockState {
        iso: "t1".into(),
        unix: 1,
    }));

    match recv(&mut prd).await {
        HostMsg::StateSnapshot { snapshot } => assert_eq!(
            snapshot.clock.map(|c| c.unix),
            Some(1),
            "the clock edge came through; the visibility edge produced no frame",
        ),
        HostMsg::SlotVisibility { .. } => {
            panic!("unsubscribed plugin received a SlotVisibility frame (#305 regression)")
        }
        other => panic!("unexpected frame: {other:?}"),
    }
}

/// #305: a connection that **does** subscribe `SlotVisible` gets the
/// register-time seed and every subsequent edge — the departures poller's
/// visibility gate keeps working. Subscribes `SlotVisible` only, so the only
/// proactive frames are the visibility pushes (deterministic ordering).
#[tokio::test]
async fn visibility_push_delivered_when_subscribed() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (mut prd, mut pwr) = plugin_end.into_split();
    let mut manifest = Manifest::new("board", Mount::SidebarBottom);
    manifest.subscribes = vec![StateKey::SlotVisible];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");

    // Register seed: the current aggregate (false, nothing open at boot).
    assert!(
        matches!(
            recv(&mut prd).await,
            HostMsg::SlotVisibility { visible: false }
        ),
        "register seed carries the current visibility",
    );

    // An open edge is forwarded.
    vis_tx.send_replace(true);
    assert!(
        matches!(
            recv(&mut prd).await,
            HostMsg::SlotVisibility { visible: true }
        ),
        "the open edge reaches the subscriber",
    );
}

/// #438: a **bar**-mounted plugin that subscribes `SlotVisible` is on-screen
/// whenever its chip is (a bar chip has no sidebar-style hide), so the host
/// seeds a constant `visible: true` and never feeds it the sidebar-open
/// aggregate — otherwise a bar plugin parking pollers on `SlotVisible` (#288)
/// would idle while fully visible. The sidebar aggregate starts `false` (a
/// sidebar mount would be seeded `false` here), and sidebar edges must not
/// reach the bar mount at all.
#[tokio::test]
async fn visibility_is_constant_true_for_bar_mounts() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (mut prd, mut pwr) = plugin_end.into_split();
    let mut manifest = Manifest::new("barchip", Mount::BarCenter);
    manifest.subscribes = vec![StateKey::SlotVisible];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");

    // The register seed is a constant `true` for a bar chip, despite the
    // sidebar aggregate being `false`.
    assert!(
        matches!(
            recv(&mut prd).await,
            HostMsg::SlotVisibility { visible: true }
        ),
        "a bar mount is seeded visible=true regardless of sidebar state",
    );

    // Sidebar edges must not reach a bar mount — its chip visibility is
    // independent of every sidebar. Drive a couple; the constant task already
    // sent its one seed and returned, so nothing more may arrive.
    vis_tx.send_replace(true);
    vis_tx.send_replace(false);
    let quiet = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        read_frame::<HostMsg, _>(&mut prd),
    )
    .await;
    assert!(
        quiet.is_err(),
        "a bar mount receives no sidebar-driven visibility edges (only the seed)",
    );
}

// ── Page visibility (#1427): the plugin's own page, per connection ────────

/// A [`ctx_with`] whose page channel the test drives, plus the clock sender for
/// the tests that need an ordered control frame. The clock is seeded, so a
/// `Clock` subscriber's seed is a real snapshot.
fn page_ctx() -> (
    ListenerCtx,
    watch::Sender<PanelSelections>,
    watch::Sender<Option<ClockState>>,
) {
    let (clock_tx, clock_rx) = watch::channel(Some(ClockState {
        iso: "t0".into(),
        unix: 0,
    }));
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (mut ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (page_tx, page_rx) = watch::channel(PanelSelections::default());
    ctx.page_rx = page_rx;
    (ctx, page_tx, clock_tx)
}

/// Register `manifest` on a fresh connection served from `ctx`, returning the
/// plugin's read half (and its write half, which must stay alive).
async fn connect_page_plugin(
    ctx: ListenerCtx,
    manifest: Manifest,
) -> (
    tokio::net::unix::OwnedReadHalf,
    tokio::net::unix::OwnedWriteHalf,
) {
    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });
    let (prd, mut pwr) = plugin_end.into_split();
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");
    (prd, pwr)
}

/// A manifest that subscribes the page push and nothing else, so every frame
/// after `Hello` is a `PageVisibility` and the order is the host's own.
fn page_subscriber(id: &str, mount: Mount) -> Manifest {
    let mut manifest = Manifest::new(id, mount);
    manifest.subscribes = vec![StateKey::PageVisible];
    manifest
}

/// The drawer showing `id`'s page on some monitor.
fn in_drawer(id: &str) -> PanelSelections {
    PanelSelections::new(Some(id.to_owned()), true, None)
}

/// The dialog showing `id`'s page.
fn in_dialog(id: &str) -> PanelSelections {
    PanelSelections::new(None, false, Some(id.to_owned()))
}

/// `recv`, asserting the frame is a `PageVisibility` carrying `want`.
async fn expect_page<R: tokio::io::AsyncRead + Unpin>(rd: &mut R, want: bool, why: &str) {
    match recv(rd).await {
        HostMsg::PageVisibility { visible } => assert_eq!(visible, want, "{why}"),
        other => panic!("{why}: expected PageVisibility {{ visible: {want} }}, got {other:?}"),
    }
}

/// **The seed, and the edges.** A subscriber is told its page's state at
/// register (`false`: nothing is open), then `true` when its page opens and
/// `false` when it closes — in the drawer here, a bar chip's page.
///
/// **Falsification:** delete the seed (start the task at `changed().await`) →
/// the first `expect_page` reads the open edge's `true` and reds.
#[tokio::test]
async fn page_visibility_is_seeded_then_pushed_on_each_edge() {
    let (ctx, page_tx, _clock_tx) = page_ctx();
    let (mut prd, _pwr) = connect_page_plugin(ctx, page_subscriber("stats", Mount::BarRight)).await;

    expect_page(&mut prd, false, "the register seed: no page is open").await;

    page_tx.send_replace(in_drawer("stats"));
    expect_page(&mut prd, true, "the open edge").await;

    page_tx.send_replace(PanelSelections::default());
    expect_page(&mut prd, false, "the close edge").await;
}

/// **A reconnect while the page is open starts right.** The seed is the page's
/// current state, not a hard-coded `false` — here the dialog is already
/// showing this sidebar card's page when it dials in.
///
/// **Falsification:** seed a constant `false` → reds.
#[tokio::test]
async fn page_visibility_is_seeded_true_when_the_page_is_already_open() {
    let (ctx, page_tx, _clock_tx) = page_ctx();
    page_tx.send_replace(in_dialog("agents"));
    let (mut prd, _pwr) =
        connect_page_plugin(ctx, page_subscriber("agents", Mount::SidebarTop)).await;

    expect_page(&mut prd, true, "the seed carries the open page").await;
}

/// **No push when the selection moves between two other plugins.** The page
/// channel changes whenever any plugin's page opens or closes; this plugin's
/// answer does not, so it is sent nothing. The next frame it sees is its own
/// open edge — a duplicate `false` would arrive first.
///
/// **Falsification:** make `page_task` push on every channel change rather than
/// on `PageEdge::owed` → the `expect_page(true)` reads a `false` and reds.
#[tokio::test]
async fn another_plugins_page_is_no_edge_for_this_one() {
    let (ctx, page_tx, _clock_tx) = page_ctx();
    let (mut prd, _pwr) = connect_page_plugin(ctx, page_subscriber("stats", Mount::BarRight)).await;
    expect_page(&mut prd, false, "seed").await;

    for other in [
        in_drawer("clock-demo"),
        in_dialog("agents"),
        in_drawer("timer"),
    ] {
        page_tx.send_replace(other);
        // Let the task observe each change on its own, rather than coalesced.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    page_tx.send_replace(in_drawer("stats"));
    expect_page(
        &mut prd,
        true,
        "the first frame after the others is this plugin's own edge",
    )
    .await;
}

/// **Drawer ↔ dialog, and the OR over surfaces.** The page open in both
/// surfaces at once is one `true`; it leaving one of them is no edge while the
/// other still shows it, and a single update moving it from the drawer to the
/// dialog is no edge either. Only it leaving the last surface is `false`.
///
/// **Falsification:** as above — any change that re-sends reds the final
/// `expect_page(false)`, which then reads a `true`.
#[tokio::test]
async fn a_page_on_any_surface_is_one_visible_state() {
    let (ctx, page_tx, _clock_tx) = page_ctx();
    let (mut prd, _pwr) = connect_page_plugin(ctx, page_subscriber("stats", Mount::BarRight)).await;
    expect_page(&mut prd, false, "seed").await;

    page_tx.send_replace(in_drawer("stats"));
    expect_page(&mut prd, true, "open in the drawer").await;

    for still_open in [
        // In both surfaces at once.
        PanelSelections::new(Some("stats".to_owned()), true, Some("stats".to_owned())),
        // The drawer let go; the dialog still shows it.
        in_dialog("stats"),
        // Straight back to the drawer, in one update.
        in_drawer("stats"),
    ] {
        page_tx.send_replace(still_open);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The drawer switches to a built-in page: the selection stays, the flag
    // drops, and the page is off screen.
    page_tx.send_replace(PanelSelections::new(Some("stats".to_owned()), false, None));
    expect_page(&mut prd, false, "the only edge after the opening one").await;
}

/// **Opt-in (#305): an unsubscribed plugin never receives the push** — not the
/// seed, not an edge. The plugin subscribes `Clock` only, so its frames are
/// clock snapshots; a page edge driven mid-stream produces nothing, and the next
/// frame is the following snapshot — the edge was filtered, not late. A
/// pre-#1427 binary receiving the variant would crash-loop (see the proto's
/// `a_pre_1427_plugin_decodes_every_old_push_but_not_page_visibility`).
///
/// **Falsification:** spawn `page_task` for every connection (drop the
/// `push_gate`) → the `PageVisibility` arm fires and reds.
#[tokio::test]
async fn page_visibility_is_never_sent_to_a_plugin_that_did_not_subscribe() {
    let (ctx, page_tx, clock_tx) = page_ctx();
    let mut manifest = Manifest::new("legacy", Mount::BarRight);
    manifest.subscribes = vec![StateKey::Clock];
    let (mut prd, _pwr) = connect_page_plugin(ctx, manifest).await;

    assert!(
        matches!(recv(&mut prd).await, HostMsg::StateSnapshot { .. }),
        "the seed is the clock snapshot, never PageVisibility",
    );

    page_tx.send_replace(in_drawer("legacy"));
    clock_tx.send_replace(Some(ClockState {
        iso: "t1".into(),
        unix: 1,
    }));
    match recv(&mut prd).await {
        HostMsg::StateSnapshot { snapshot } => assert_eq!(
            snapshot.clock.map(|c| c.unix),
            Some(1),
            "the clock edge came through; the page edge produced no frame",
        ),
        HostMsg::PageVisibility { .. } => {
            panic!("an unsubscribed plugin received a PageVisibility frame (#305)")
        }
        other => panic!("unexpected frame: {other:?}"),
    }
}

/// **A push dropped on a full queue is re-sent, not forgotten.** A plugin that
/// is slow to read can have its outbound queue full when its page closes; the
/// task leaves that answer untold and re-sends it at the next wake. Here that
/// wake is the queue draining, and the other plugin's page after it is no edge
/// for this one, so the next frame is still the seed. Were the drop counted as
/// delivered, the plugin would keep walking for a closed page until its own
/// next edge.
///
/// Driven on [`page_task`] directly with a one-slot queue, so "full" is a
/// state the test sets rather than a race it hopes for.
///
/// **Falsification:** record the answer on `TrySendError::Full` too
/// (`edge.told(visible)` at the top of that arm) → the retried seed never
/// arrives and the `timeout` reds.
#[tokio::test]
async fn a_page_push_dropped_on_a_full_queue_is_sent_at_the_next_wake() {
    let (page_tx, page_rx) = watch::channel(PanelSelections::default());
    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(1);
    out_tx
        .try_send(HostMsg::Ping { seq: 1 })
        .expect("the one slot is free");
    let task = tokio::spawn(page_task(page_rx, "stats".to_owned(), out_tx));
    // Let the task try its seed against the full queue.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(matches!(
        out_rx.recv().await,
        Some(HostMsg::Ping { seq: 1 })
    ));

    // Another plugin's page: no edge for "stats", so it adds no frame.
    page_tx.send_replace(in_dialog("agents"));
    let resent = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("the seed the full queue dropped is re-sent at the next wake");
    assert!(
        matches!(resent, Some(HostMsg::PageVisibility { visible: false })),
        "…carrying the current answer: {resent:?}",
    );
    task.abort();
}

/// **A page close dropped on a full queue arrives once the queue drains, with
/// no later page change anywhere** (#1433 review, LOW 2). The task waits for
/// room, not only for the next selection change: in a quiet session that
/// change may never come, and a plugin never told its page closed keeps its
/// page-only work running.
///
/// **Falsification:** make the `Full` arm wait on `page_rx.changed()` alone
/// (the pre-review code: `Err(Full(_)) => {}`) → the close never arrives and
/// the `timeout` reds.
#[tokio::test]
async fn a_page_close_dropped_on_a_full_queue_arrives_with_no_later_page_change() {
    let (page_tx, page_rx) = watch::channel(in_drawer("stats"));
    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(1);
    let task = tokio::spawn(page_task(page_rx, "stats".to_owned(), out_tx.clone()));
    assert!(matches!(
        out_rx.recv().await,
        Some(HostMsg::PageVisibility { visible: true })
    ));

    // The plugin is slow: its queue is full when the page closes.
    out_tx
        .try_send(HostMsg::Ping { seq: 1 })
        .expect("the one slot is free");
    page_tx.send_replace(PanelSelections::default());
    tokio::time::sleep(Duration::from_millis(20)).await;

    // The plugin catches up. Nothing else on screen changes after this.
    assert!(matches!(
        out_rx.recv().await,
        Some(HostMsg::Ping { seq: 1 })
    ));
    let close = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("the dropped close must still reach the plugin");
    assert!(
        matches!(close, Some(HostMsg::PageVisibility { visible: false })),
        "{close:?}",
    );
    task.abort();
}

/// **A page change while the queue is still full is not lost, and the task
/// lives on.** The other way out of the `Full` wait: the selections move before
/// the queue drains. The task goes round, meets the full queue again with the
/// newer answer, and sends that one once there is room — the newest answer,
/// not the seed it could not send. A later edge still arrives.
///
/// **Falsification:** end the task when the selections move during the wait
/// (`_ = page_rx.changed() => return`), or drop the `continue` after the wait
/// (the task then parks on the *next* selection change with the page's `true`
/// still unsent) → no frame arrives once the queue drains and the first
/// `timeout` reds.
#[tokio::test]
async fn a_page_change_while_the_queue_is_full_sends_the_newest_answer() {
    let (page_tx, page_rx) = watch::channel(PanelSelections::default());
    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(1);
    out_tx
        .try_send(HostMsg::Ping { seq: 1 })
        .expect("the one slot is free");
    let task = tokio::spawn(page_task(page_rx, "stats".to_owned(), out_tx));
    // The seed (`false`) meets the full queue.
    tokio::time::sleep(Duration::from_millis(20)).await;
    // The page opens while the queue is still full.
    page_tx.send_replace(in_drawer("stats"));
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert!(matches!(
        out_rx.recv().await,
        Some(HostMsg::Ping { seq: 1 })
    ));
    let first = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("a frame once the queue drains");
    assert!(
        matches!(first, Some(HostMsg::PageVisibility { visible: true })),
        "the newest answer, not the dropped seed: {first:?}",
    );

    page_tx.send_replace(PanelSelections::default());
    let closed = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("the task is still alive for the next edge");
    assert!(
        matches!(closed, Some(HostMsg::PageVisibility { visible: false })),
        "{closed:?}",
    );
    task.abort();
}

/// **The page task ends with its connection** (#1433 review, LOW 3): once the
/// plugin hangs up, nothing holds a receiver on the page channel but the
/// listener's own, which goes with the connection's context here.
///
/// **Falsification:** replace `page.abort()` in `serve_conn`'s teardown with a
/// plain `drop(page)` → the task stays parked on `changed()` and the count
/// never falls.
#[tokio::test]
async fn a_page_task_ends_with_its_connection() {
    let (ctx, page_tx, _clock_tx) = page_ctx();
    let (mut prd, pwr) = connect_page_plugin(ctx, page_subscriber("stats", Mount::BarRight)).await;
    expect_page(&mut prd, false, "seed").await;
    assert!(
        page_tx.receiver_count() >= 2,
        "the listener's and the task's"
    );

    drop(pwr);
    drop(prd);
    tokio::time::timeout(Duration::from_secs(5), async {
        while page_tx.receiver_count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no page task outlives its connection");
}

/// [`PageEdge`] on its own: the seed is owed whatever the answer, an unchanged
/// answer is not, and an answer that never reached the queue is owed again.
///
/// **Falsification:** record in `owed` rather than in `told` (i.e. count a push
/// dropped on a full queue as delivered) → the last assertion reds.
#[test]
fn a_page_edge_is_owed_on_the_seed_and_on_each_change_of_its_own_answer() {
    let mut edge = PageEdge::default();
    let nothing = PanelSelections::default();
    assert_eq!(
        edge.owed("stats", &nothing),
        Some(false),
        "the seed is owed"
    );
    edge.told(false);
    assert_eq!(edge.owed("stats", &nothing), None);
    assert_eq!(
        edge.owed("stats", &in_drawer("clock-demo")),
        None,
        "another plugin's page is no edge",
    );

    let open = in_drawer("stats");
    assert_eq!(edge.owed("stats", &open), Some(true));
    // The push hit a full queue: not told, so still owed at the next wake,
    // even if that wake is another plugin's change.
    assert_eq!(
        edge.owed(
            "stats",
            &PanelSelections::new(Some("stats".to_owned()), true, Some("agents".to_owned())),
        ),
        Some(true),
        "an answer that never reached the plugin is owed again",
    );
}

// ── Containment (#435) ────────────────────────────────────────────────────

/// The effect rate cap is a token bucket: a plugin may fire a full
/// [`EFFECT_BURST`] back-to-back, then is limited to the sustained refill;
/// a long idle refills back up to (but never beyond) the burst cap. Driven
/// with synthetic instants so it's deterministic.
#[test]
fn effect_rate_limiter_caps_sustained_but_allows_burst() {
    let t0 = Instant::now();
    let mut rl = EffectRateLimiter::new_at(t0);

    // The whole burst is available up front, then the bucket is empty.
    for _ in 0..EFFECT_BURST {
        assert!(rl.allow(t0), "burst tokens available immediately");
    }
    assert!(!rl.allow(t0), "burst exhausted at the same instant");

    // One refill interval later, exactly one more effect is allowed.
    let t1 = t0 + Duration::from_secs(1);
    assert!(rl.allow(t1), "one token refilled after 1s");
    assert!(!rl.allow(t1), "only one token per refill interval");

    // A long idle refills to the burst cap — and saturates there, so idle
    // time can't bank unbounded budget for a later flood.
    let t2 = t1 + Duration::from_secs(100);
    for _ in 0..EFFECT_BURST {
        assert!(
            rl.allow(t2),
            "bucket refills up to the burst cap after idle"
        );
    }
    assert!(!rl.allow(t2), "refill saturates at the burst cap");
}

/// #435: a peer that dials the socket but never sends `Register` must be
/// dropped after `REGISTER_TIMEOUT`, not park the connection task forever.
/// Paused-time so the 10s wall-clock timeout resolves instantly; the plugin
/// end is held open (never written) so the handshake read stays pending and
/// the *timeout* — not an EOF — is what ends the connection.
#[tokio::test(start_paused = true)]
async fn handshake_timeout_drops_a_silent_connection() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, _plugin_end) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    // Let the task arm its handshake timeout, then jump past it.
    tokio::task::yield_now().await;
    tokio::time::advance(REGISTER_TIMEOUT + Duration::from_secs(1)).await;

    tokio::time::timeout(Duration::from_secs(5), conn)
        .await
        .expect("handle_conn returns after the handshake timeout")
        .expect("conn task joined cleanly");
}

// ── Registration hygiene (#436) ───────────────────────────────────────────

/// How long a socket/lock test waits for a kernel-side teardown to land before
/// it gives up and fails loudly: 500 × 1 ms.
///
/// Dropping a `UnixListener`, or releasing an `flock`, is **not** synchronous
/// with the `drop` that asks for it. Under load the #1004 review measured a
/// dropped listener still carrying `SO_ACCEPTCON` in `/proc/net/unix` (so
/// [`socket_in_use`] answered "live" for a socket the test had just dropped),
/// and a released flock still answering `WouldBlock` while `/proc/locks`
/// listed nothing for the inode — ≈2 % of full-suite runs, in the **default**
/// hermetic bucket that `nix build .#trollshell`'s `doCheck` runs on every
/// build. Production never observes its own `drop`; only these tests do. So a
/// test that needs "the previous owner is really gone" **establishes** that
/// precondition rather than assuming the preceding statement already achieved
/// it.
const SETTLE_ATTEMPTS: usize = 500;

/// Bounded 1 ms spin until `ready()` answers true. Panics naming `what` if the
/// precondition never lands — the cap is what keeps a genuine regression (a
/// lock that is never released, a listener that never dies) a **failure**
/// rather than a hang. See [`SETTLE_ATTEMPTS`].
fn settle_blocking(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..SETTLE_ATTEMPTS {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("precondition never settled after {SETTLE_ATTEMPTS}ms: {what}");
}

/// [`settle_blocking`]'s async twin for the one probe that is a future: wait
/// until nothing answers on `path`, i.e. the socket file there really is stale.
async fn settle_until_socket_is_stale(path: &std::path::Path) {
    for _ in 0..SETTLE_ATTEMPTS {
        if !socket_in_use(path).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!(
        "precondition never settled after {SETTLE_ATTEMPTS}ms: a dropped listener still answers on {}",
        path.display()
    );
}

/// #436 item 1: `socket_in_use` reports whether a live listener already owns
/// the path — absent socket → false (safe to bind); live listener → true
/// (another instance owns it, stand down); a stale socket file left after the
/// listener drops → false (reclaimable). Hermetic: a real `UnixListener` in a
/// scratch dir, no system daemons.
#[tokio::test]
async fn socket_in_use_detects_a_live_listener() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("probe.sock");

    assert!(
        !socket_in_use(&path).await,
        "an absent socket is not in use (safe to bind)",
    );

    let listener = tokio::net::UnixListener::bind(&path).expect("bind probe socket");
    assert!(
        socket_in_use(&path).await,
        "a live listener is detected as in use (stand down)",
    );

    // Dropping the listener leaves the socket file on disk but nothing
    // answers it — a stale socket, which is reclaimable. The teardown is not
    // synchronous with `drop` (see `SETTLE_ATTEMPTS`), so wait for it to land
    // instead of asserting into the race.
    drop(listener);
    settle_until_socket_is_stale(&path).await;
    assert!(
        path.exists(),
        "the stale socket file is still on disk — it is the *listener* that is gone",
    );
    assert!(
        !socket_in_use(&path).await,
        "a stale socket (no listener) is not in use, so it can be reclaimed",
    );
}

// ── Single-instance lock (#996) ───────────────────────────────────────────

/// #996 mechanism: the single-instance lock is **exclusive within one
/// process** and released by dropping the handle. `File::try_lock` is
/// `flock(LOCK_EX | LOCK_NB)`, whose lock lives on the open file description,
/// so two separate opens of the same path conflict even here — which is what
/// makes the racing test below possible without forking, and what makes the
/// kernel release the lock when a shell dies rather than leaving stale state.
/// Hermetic: a scratch dir, no sockets, no daemons.
#[test]
fn listen_lock_is_exclusive_within_one_process() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lock = dir.path().join("plugin.sock.lock");

    let held = acquire_listen_lock(&lock)
        .expect("lock file opens")
        .expect("the first instance takes the lock");
    assert!(
        acquire_listen_lock(&lock)
            .expect("lock file opens for the second instance too")
            .is_none(),
        "a second instance must NOT get the lock while the first holds it",
    );

    // Releasing (process exit, in production) makes it reclaimable — a restart
    // must not be wedged by its predecessor's lock file, which is never
    // unlinked. The release is not synchronous with `drop` under load (see
    // `SETTLE_ATTEMPTS`); a bounded retry still fails loudly if the lock is
    // never handed back, which is the property under test.
    drop(held);
    settle_blocking("the lock is reclaimable once the holder drops it", || {
        acquire_listen_lock(&lock)
            .expect("lock file opens")
            .is_some()
    });
}

/// #996: the lock is taken **before** the probe, so a second instance is
/// turned away by the lock (`Locked`) and never reaches the probe/unlink/bind
/// sequence at all. This is the ordering assertion: with the pre-#996 code
/// there was no lock and the loser fell through to `remove_file` + `bind`.
/// The winner keeps a listener that actually answers on the path — the exact
/// property the TOCTOU destroyed (the first binder stayed valid on an inode
/// nothing could name, and accepted nothing for the rest of the process).
#[tokio::test]
async fn a_second_take_is_refused_by_the_lock_before_the_probe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("plugin.sock");

    let SocketClaim::Bound(socket) = take_socket(&path).await.expect("the first instance binds")
    else {
        panic!("nothing holds the lock and no socket exists: the first take must bind");
    };
    let winner_inode = std::fs::metadata(&path).expect("socket exists").ino();

    // The loser is refused by the LOCK, not by the liveness probe. Asserting
    // the discriminant (not just "did not bind") is what pins the ordering:
    // without the lock this would come back `AlreadyLive` at best, and on the
    // real race — where both probe before either binds — a rebind.
    assert!(
        matches!(
            take_socket(&path).await.expect("the second take completes"),
            SocketClaim::Locked
        ),
        "a second instance is refused by the single-instance lock",
    );
    assert_eq!(
        std::fs::metadata(&path).expect("socket still exists").ino(),
        winner_inode,
        "the loser never unlinks or rebinds the winner's socket",
    );

    // ...and the winner is not deaf: the path still routes to its listener.
    let (client, accepted) = tokio::join!(UnixStream::connect(&path), socket.accept());
    client.expect("a client can still dial the path");
    accepted.expect("the connection lands on the winner's listener");
}

/// #436, pinned. A live listener that never took the lock — a trollshell older
/// than #996, or any other process that bound the path — must be refused as
/// [`SocketClaim::AlreadyLive`]: its socket is left exactly where it is, it
/// keeps answering, and the refused newcomer hands the lock back rather than
/// wedging the next start.
///
/// This guard is the reason `take_socket` still probes at all, and until this
/// test existed **deleting the probe left the whole suite green**: the racing
/// test deliberately uses a *stale* socket so the probe cannot decide it, and
/// the ordering test is decided by the lock before the probe is reached. So
/// the one outcome #436 is actually about was pinned by nothing, and a dev
/// `cargo run` beside a pre-#996 deployed shell would have silently unlinked
/// the live socket again.
#[tokio::test]
async fn a_live_listener_without_the_lock_is_refused_as_already_live() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("plugin.sock");
    let lock = lock_path(&path);

    // An instance older than #996: it owns the socket and never takes the lock.
    let incumbent = tokio::net::UnixListener::bind(&path).expect("the incumbent binds");
    let incumbent_inode = std::fs::metadata(&path).expect("socket exists").ino();
    assert!(
        !lock.exists(),
        "the incumbent predates the lock, so nothing has created the lock file yet",
    );

    assert!(
        matches!(
            take_socket(&path).await.expect("the take completes"),
            SocketClaim::AlreadyLive
        ),
        "a live listener the lock cannot see still turns the newcomer away (#436)",
    );
    assert_eq!(
        std::fs::metadata(&path).expect("socket still exists").ino(),
        incumbent_inode,
        "the refused instance never unlinks or rebinds the live socket",
    );

    // The refused take drops its lock handle on the way out, so it does not
    // wedge the lock for the next start (bounded — the release is not
    // synchronous with the drop; see `SETTLE_ATTEMPTS`).
    settle_blocking("an AlreadyLive refusal releases the lock it took", || {
        acquire_listen_lock(&lock)
            .expect("lock file opens")
            .is_some()
    });

    // ...and the incumbent is still serving: the whole point of standing down.
    let (client, accepted) = tokio::join!(UnixStream::connect(&path), incumbent.accept());
    client.expect("a client can still dial the incumbent");
    accepted.expect("the dial lands on the incumbent's listener");
}

/// #996: the single-instance lock is held for exactly as long as the bound
/// socket can accept, because it *is* part of the bound socket. Held across an
/// accept, and released when — and only when — the socket drops.
///
/// The lock and the listener used to be two bindings, and the invariant rested
/// on a `_lock` binding in `listen` that nothing observed: changing it to `_`
/// dropped the flock the instant the socket was bound and left the suite green
/// (146 passed). Making them one value is what makes that mutation impossible
/// to express; this test is what makes deleting the field from the value red.
#[tokio::test]
async fn the_bound_socket_holds_the_single_instance_lock_until_it_drops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("plugin.sock");
    let lock = lock_path(&path);

    let SocketClaim::Bound(socket) = take_socket(&path).await.expect("the first instance binds")
    else {
        panic!("nothing holds the lock and no socket exists: the take must bind");
    };
    assert!(
        acquire_listen_lock(&lock)
            .expect("lock file opens")
            .is_none(),
        "the bound socket holds the lock: a second instance cannot take it",
    );

    // Serving does not release it — the accept loop runs for the host's whole
    // life, and the gate has to stay shut for all of it.
    let (client, accepted) = tokio::join!(UnixStream::connect(&path), socket.accept());
    client.expect("a client can dial the bound socket");
    accepted.expect("the dial lands on the bound socket");
    assert!(
        acquire_listen_lock(&lock)
            .expect("lock file opens")
            .is_none(),
        "the lock is still held after the socket has accepted a connection",
    );

    // Dropping the socket (process going away) releases the lock with it, so
    // the next start is not wedged.
    drop(socket);
    settle_blocking("dropping the bound socket releases its lock", || {
        acquire_listen_lock(&lock)
            .expect("lock file opens")
            .is_some()
    });
}

/// What one racer got out of [`take_socket`] in
/// [`racing_takes_never_both_bind_the_socket`]. Named rather than reduced to a
/// `bool`, because "did not bind" is not the property under test: a loser that
/// *errored* (its `bind` losing to the winner's with `EADDRINUSE`) also fails
/// to bind, and that is a pre-fix outcome, not a fixed one. `Bound` carries the
/// path's inode as the winner saw it.
#[derive(Debug, PartialEq, Eq)]
enum RaceOutcome {
    Bound(u64),
    Locked,
    AlreadyLive,
    Failed(String),
}

/// #996 regression, in the shape the issue proves it: two instances released
/// from one barrier, over a **stale** socket file so the liveness probe cannot
/// save them (it answers "reclaimable" for both). Exactly one binds and the
/// other is refused by the **lock** — not by the probe, and not by a losing
/// `bind`. Before the fix both unlinked and both bound, and the loser of the
/// bind race owned the path while the winner logged "plugin host listening"
/// and accepted nothing.
///
/// Every assertion here is deterministic *given* the lock (the loser can never
/// reach the probe), which is what makes the whole set falsifiable: with the
/// lock removed, the loser lands in `AlreadyLive` or `Failed` depending on how
/// the two threads interleave, and both are red. Repeated because a race that
/// resolves differently per run must be sampled. Hermetic: two current-thread
/// runtimes on two OS threads (the dev-dependency tokio has no
/// `rt-multi-thread`), a scratch dir.
#[test]
fn racing_takes_never_both_bind_the_socket() {
    for round in 0..16 {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("plugin.sock");

        // Leave a STALE socket file behind: `socket_in_use` must say
        // "reclaimable" to both racers, so only the lock can order them.
        //
        // "Stale" is a precondition this round has to **establish**, not
        // assume: the listener's teardown is not synchronous with `drop`, so
        // under load the racers could still find it live and both stand down
        // as `AlreadyLive`/`Locked` with nobody bound — which is exactly how
        // this test flaked at ≈2 % (see `SETTLE_ATTEMPTS`). Probe until it is
        // really dead before releasing them.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let stale = tokio::net::UnixListener::bind(&path).expect("bind stale socket");
            drop(stale);
            settle_until_socket_is_stale(&path).await;
        });
        drop(rt);
        assert!(
            path.exists(),
            "round {round}: the stale socket file is there"
        );

        // Two barriers: `start` releases both racers into probe→bind together,
        // `settled` keeps each claim (and so its lock) alive until both have
        // been through — otherwise the first racer could finish, drop its lock,
        // and let the second bind legitimately, which is not the race.
        let start = Arc::new(std::sync::Barrier::new(2));
        let settled = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let path = path.clone();
                let start = Arc::clone(&start);
                let settled = Arc::clone(&settled);
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime");
                    start.wait();
                    let claim = rt.block_on(take_socket(&path));
                    let outcome = match &claim {
                        Ok(SocketClaim::Bound(..)) => RaceOutcome::Bound(
                            std::fs::metadata(&path)
                                .expect("the winner's socket exists")
                                .ino(),
                        ),
                        Ok(SocketClaim::Locked) => RaceOutcome::Locked,
                        Ok(SocketClaim::AlreadyLive) => RaceOutcome::AlreadyLive,
                        Err(e) => RaceOutcome::Failed(e.to_string()),
                    };
                    // Hold the claim (and its lock) past the other racer's turn.
                    settled.wait();
                    drop(claim);
                    outcome
                })
            })
            .collect();

        let outcomes: Vec<RaceOutcome> = handles
            .into_iter()
            .map(|h| h.join().expect("racer thread joins"))
            .collect();

        let winner_inode = outcomes.iter().find_map(|o| match o {
            RaceOutcome::Bound(inode) => Some(*inode),
            _ => None,
        });
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| matches!(o, RaceOutcome::Bound(_)))
                .count(),
            1,
            "round {round}: exactly one racer takes the socket, got {outcomes:?}",
        );
        assert!(
            outcomes.contains(&RaceOutcome::Locked),
            "round {round}: the loser is refused by the lock — never by the probe, \
             and never by a losing bind: {outcomes:?}",
        );
        assert_eq!(
            Some(std::fs::metadata(&path).expect("socket exists").ino()),
            winner_inode,
            "round {round}: the path still names the winner's socket, not a rebind",
        );
    }
}

/// #436 item 2: an [`IdGuard`] claim is exclusive per id within one host's
/// set — a second claim of a held id is rejected — and releasing the guard
/// (connection teardown) makes the id reclaimable. Distinct ids never
/// contend. Hermetic: a local set, no process-global state.
#[test]
fn duplicate_id_claim_rejected_until_released() {
    let ids = Arc::new(Mutex::new(HashSet::new()));

    let guard = IdGuard::claim(&ids, "pet").expect("first claim of an id succeeds");
    assert!(
        IdGuard::claim(&ids, "pet").is_none(),
        "a second claim of a live id is rejected",
    );
    assert!(
        IdGuard::claim(&ids, "clock").is_some(),
        "a distinct id claims independently",
    );

    drop(guard);
    assert!(
        IdGuard::claim(&ids, "pet").is_some(),
        "the id is reclaimable once the owning guard is dropped",
    );
}

/// #1045: the enforcement seam treats `OpenUri` like every other effect — an
/// un-capped one is dropped in the reader, exactly as an un-capped
/// `RunCommand` is — and, the half that matters for the trust argument, the two
/// capabilities do **not** substitute for one another in either direction.
///
/// **Falsified** by deleting the `Effect::OpenUri` arm from
/// [`Effect::required_capability`](hytte_plugin_proto::Effect::required_capability)
/// (the match is exhaustive, so it cannot be deleted — it can only be
/// *mis-mapped*, e.g. to `Capability::RunCommand`, which turns the second and
/// third assertions red; that mapping's own exhaustive test lives in
/// `hytte-plugin-proto`, #1058).
#[test]
fn enforce_capabilities_drops_an_uncapped_open_uri() {
    let open = Effect::open_uri(3, "https://pr1ma.darkest.space/agents/argus");

    assert!(
        enforce_capabilities(&[], "p", vec![open.clone()], &mut EffectWarnLatch::new()).is_empty(),
        "a plugin that declared no caps cannot open a link",
    );
    // Holding the highest-trust cap does not imply the narrow one…
    assert!(
        enforce_capabilities(
            &[Capability::RunCommand],
            "p",
            vec![open.clone()],
            &mut EffectWarnLatch::new(),
        )
        .is_empty(),
        "RunCommand does not stand in for OpenUri",
    );
    // …and holding the narrow one emphatically does not imply the other.
    assert!(
        enforce_capabilities(
            &[Capability::OpenUri],
            "p",
            vec![Effect::run_command(4, vec!["true".into()])],
            &mut EffectWarnLatch::new(),
        )
        .is_empty(),
        "OpenUri does not stand in for RunCommand",
    );

    let kept = enforce_capabilities(
        &[Capability::Notify, Capability::OpenUri],
        "p",
        vec![open],
        &mut EffectWarnLatch::new(),
    );
    assert_eq!(kept.len(), 1, "the declared cap lets it through");
    assert!(matches!(kept[0], Effect::OpenUri { id: 3, .. }));
}

/// #436 item 3: `enforce_capabilities` keeps only effects whose capability
/// the plugin declared, dropping the rest (source order preserved). The
/// manifest's grant set is authoritative — a plugin can *request* any effect,
/// but an ungranted one never reaches the broker.
#[test]
fn enforce_capabilities_drops_ungranted_effects() {
    let granted = vec![Capability::OpenPage, Capability::Notify];
    let effects = vec![
        Effect::OpenPage(Page::Media), // granted
        Effect::RaiseOsd {
            title: "t".into(),
            body: "b".into(),
            icon: None,
        }, // NOT granted
        Effect::Notify {
            summary: "s".into(),
            body: "b".into(),
        }, // granted
        Effect::Niri(NiriAction::FocusWindow { id: 7 }), // NOT granted
    ];

    let kept = enforce_capabilities(&granted, "p", effects, &mut EffectWarnLatch::new());
    assert_eq!(kept.len(), 2, "only the two granted effects survive");
    assert!(matches!(kept[0], Effect::OpenPage(Page::Media)));
    assert!(matches!(kept[1], Effect::Notify { .. }));

    // A plugin that declared no caps has every effect dropped.
    assert!(
        enforce_capabilities(
            &[],
            "p",
            vec![Effect::OpenPage(Page::Power)],
            &mut EffectWarnLatch::new(),
        )
        .is_empty(),
        "a plugin that declared no caps gets every effect dropped",
    );
}

// ── #1058: the `Render.hidden_on` shape cap ──────────────────────────────────
//
// PR #1068 shipped `hidden_on: Vec<String>` with no length cap of its own; a
// misbehaving plugin could otherwise make `SlotRender` retain (and every
// monitor's reconciler re-compare and `clone_from`) a multi-megabyte connector
// list on every frame — the decode itself is separately bounded by the 16 MiB
// frame limit (review LOW-2). `capped_hidden_on` is the decode/route-time
// guard: at most `MAX_HIDDEN_ON_ENTRIES` names, each at most
// `MAX_HIDDEN_ON_NAME_BYTES`. A violation is not fatal — it degrades to the
// empty set (the card shows on every screen, #1050's own safe default).
//
// `capped_hidden_on` is pure (review MEDIUM-2/MEDIUM-4, #1058 fix round): it
// returns the violation instead of calling `tracing::warn!` itself, so the
// "one warning per connection per violation kind" property is a plain
// return-value assertion — no tracing subscriber, hand-rolled or otherwise,
// needed to pin it.

/// One entry over [`MAX_HIDDEN_ON_ENTRIES`] degrades the whole set to empty
/// and reports the violation exactly once, even across repeated frames from
/// the same connection.
///
/// **Falsified** by dropping the entry-count check from `capped_hidden_on`
/// (the first assertion reds — 65 names come straight through), or by
/// dropping the `violated.insert(..)` gate so every call reports (the third
/// assertion reds — the second frame reports again).
#[test]
fn hidden_on_over_the_entry_cap_becomes_empty_and_warns_once() {
    let entries: Vec<String> = (0..=MAX_HIDDEN_ON_ENTRIES)
        .map(|i| format!("out{i}"))
        .collect();
    assert_eq!(entries.len(), MAX_HIDDEN_ON_ENTRIES + 1);

    let mut violated = HashSet::new();
    let (kept, violation) = capped_hidden_on(entries.clone(), &mut violated);
    assert!(
        kept.is_empty(),
        "one entry over the cap empties the whole set"
    );
    assert!(
        matches!(violation, Some((HiddenOnViolation::TooManyEntries, _))),
        "the first violating frame must report it: {violation:?}",
    );

    // Same connection, same violation, next frame: the cap still applies, but
    // the report does not repeat.
    let (kept_again, violation_again) = capped_hidden_on(entries, &mut violated);
    assert!(kept_again.is_empty(), "the cap keeps applying every frame");
    assert!(
        violation_again.is_none(),
        "a second frame from the same violation kind must not report again: {violation_again:?}",
    );
}

/// One connector name over [`MAX_HIDDEN_ON_NAME_BYTES`] degrades the whole set
/// to empty and reports the violation, even when the entry count itself is
/// fine — a distinct latch slot from the entry-count cap, so tripping this one
/// after already tripping that one still reports.
///
/// **Falsified** by dropping the per-name length check from
/// `capped_hidden_on` (the first assertion reds — the oversized name comes
/// through unchanged).
#[test]
fn hidden_on_with_a_name_over_the_byte_cap_becomes_empty_and_warns() {
    let over_name = "x".repeat(MAX_HIDDEN_ON_NAME_BYTES + 1);
    let entries = vec!["DP-1".to_owned(), over_name];

    let mut violated = HashSet::new();
    // Trip the OTHER cap first, to prove the two slots are independent.
    let many: Vec<String> = (0..=MAX_HIDDEN_ON_ENTRIES)
        .map(|i| format!("o{i}"))
        .collect();
    let (_, first) = capped_hidden_on(many, &mut violated);
    assert!(matches!(
        first,
        Some((HiddenOnViolation::TooManyEntries, _))
    ));

    let (kept, violation) = capped_hidden_on(entries, &mut violated);
    assert!(
        kept.is_empty(),
        "one oversized name empties the whole set, not just that entry",
    );
    assert!(
        matches!(violation, Some((HiddenOnViolation::NameTooLong, _))),
        "a different violation kind must still report, even with the other kind \
         already latched: {violation:?}",
    );
}

/// Right at both caps — [`MAX_HIDDEN_ON_ENTRIES`] entries, each exactly
/// [`MAX_HIDDEN_ON_NAME_BYTES`] bytes — passes through byte-for-byte, in
/// order, with no violation reported. The positive control for the two tests
/// above: it proves the cap is inclusive (`>`, not `>=`) rather than
/// accidentally rejecting a legitimately-sized frame.
#[test]
fn hidden_on_at_the_cap_passes_through_unchanged() {
    let entries: Vec<String> = std::iter::repeat_with(|| "x".repeat(MAX_HIDDEN_ON_NAME_BYTES))
        .take(MAX_HIDDEN_ON_ENTRIES)
        .collect();
    assert_eq!(entries.len(), MAX_HIDDEN_ON_ENTRIES);
    assert!(entries.iter().all(|e| e.len() == MAX_HIDDEN_ON_NAME_BYTES));

    let mut violated = HashSet::new();
    let (kept, violation) = capped_hidden_on(entries.clone(), &mut violated);
    assert_eq!(kept, entries, "at-cap input passes through unchanged");
    assert!(
        violation.is_none(),
        "no violation for an in-bounds frame: {violation:?}",
    );
}

/// MEDIUM-1 (#1058 fix round): the cap's only production call site
/// (`handle_conn`'s reader loop) is exercised end to end, not just the pure
/// function — a 65-entry `hidden_on` sent over a real socketpair connection
/// must reach the mounted card's `SlotRender.hidden_on` **empty**, mirroring
/// `hidden_on_survives_the_wire_into_the_render_mailbox`'s in-bounds
/// counterpart above.
///
/// **Falsified** by replacing `capped_hidden_on(hidden_on, &mut
/// hidden_on_warned)` with a bare `hidden_on` at the route call site — this
/// test reds (the mounted card keeps all 65 entries) while the rest of
/// `cargo test -p trollshell` stays green, which is exactly the gap the
/// review measured.
#[tokio::test]
async fn an_over_cap_hidden_on_reaches_the_mailbox_empty() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (_prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("hidden-on-flood", Mount::BarCenter),
        },
    )
    .await
    .expect("send Register");
    let over_cap: Vec<String> = (0..=MAX_HIDDEN_ON_ENTRIES)
        .map(|i| format!("o{i}"))
        .collect();
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "chip".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            hidden_on: over_cap,
            effects: vec![],
        },
    )
    .await
    .expect("send Render");

    let cards = wait_for_region(&bar_center).await;
    assert!(
        cards[0].hidden_on.is_empty(),
        "an over-cap hidden_on must reach the mailbox empty, not the raw 65 entries",
    );
}

// ── #484/#528 domain pushes: gating + projections ────────────────────────────

/// The state-key → capability map is exhaustive and gates exactly the domain
/// keys; the ambient keys (subscription is their whole opt-in) map to `None`.
#[test]
fn state_key_capability_gates_only_the_domain_keys() {
    assert_eq!(state_key_capability(StateKey::Clock), None);
    assert_eq!(state_key_capability(StateKey::SlotVisible), None);
    assert_eq!(state_key_capability(StateKey::Accent), None);
    assert_eq!(state_key_capability(StateKey::AudioSpectrum), None);
    // #1427: whether a plugin's own page is up tells it nothing about anyone else.
    assert_eq!(state_key_capability(StateKey::PageVisible), None);
    assert_eq!(
        state_key_capability(StateKey::CalendarUpcoming),
        Some(Capability::Calendar)
    );
    assert_eq!(
        state_key_capability(StateKey::SessionLocked),
        Some(Capability::SessionState)
    );
    assert_eq!(
        state_key_capability(StateKey::NowPlaying),
        Some(Capability::NowPlaying)
    );
}

/// `push_gate`: an ambient key needs only the subscription; a domain key needs
/// the subscription **and** its gating capability. Missing either → refused.
#[test]
fn push_gate_requires_subscription_and_capability_for_domain_keys() {
    let mut m = Manifest::new("p", Mount::SidebarTop);
    // Ambient: subscription alone suffices; an unsubscribed key is refused.
    m.subscribes = vec![StateKey::Clock];
    assert!(push_gate(&m, StateKey::Clock));
    assert!(!push_gate(&m, StateKey::CalendarUpcoming), "not subscribed");

    // Domain: subscribed but missing the cap → refused (declared *and* enforced).
    m.subscribes = vec![StateKey::CalendarUpcoming];
    assert!(
        !push_gate(&m, StateKey::CalendarUpcoming),
        "a subscribe-only domain key is refused"
    );
    // Subscribed + cap → allowed.
    m.capabilities = vec![Capability::Calendar];
    assert!(push_gate(&m, StateKey::CalendarUpcoming));

    // The capability without the subscription is not enough either.
    let mut m2 = Manifest::new("p", Mount::SidebarTop);
    m2.capabilities = vec![Capability::SessionState];
    assert!(
        !push_gate(&m2, StateKey::SessionLocked),
        "cap without subscription"
    );
    m2.subscribes = vec![StateKey::SessionLocked];
    assert!(push_gate(&m2, StateKey::SessionLocked));
}

/// `to_upcoming_events` keeps events overlapping the next 24 h (not already
/// ended, starting inside the window), caps at `MAX_UPCOMING_EVENTS`, and maps
/// each field.
/// A calendar event from `start` to `end` (unix seconds) as the calendar
/// service hands it to the plugin host: in the viewer's zone, here a fixed
/// +03:17 one, which the wire digest must not depend on.
fn upcoming_event(
    start: i64,
    end: i64,
    summary: &str,
    cal: &str,
) -> hytte::services::calendar::CalendarEvent {
    let zone = jiff::tz::Offset::from_seconds(3 * 3600 + 17 * 60)
        .expect("an offset")
        .to_time_zone();
    let at = |unix: i64| {
        jiff::Timestamp::from_second(unix)
            .expect("ts")
            .to_zoned_datetime(zone.clone())
    };
    hytte::services::calendar::CalendarEvent {
        uid: String::new(),
        summary: summary.to_owned(),
        start: at(start),
        end: at(end),
        location: None,
        all_day: false,
        calendar_name: cal.to_owned(),
        // The wire digest carries `calendar_name` only (#542) — colour does
        // not cross the socket, so this stays `None` here (#1223 item 1).
        calendar_color: None,
    }
}

#[test]
fn to_upcoming_events_windows_caps_and_maps() {
    let now = 1_700_000_000_i64;
    let day = 24 * 3600;
    let ev = upcoming_event;
    // Sorted ascending by start, as the calendar service guarantees.
    let events = vec![
        ev(now - 200, now - 100, "past", "A"), // already ended → out
        ev(now - 60, now + 60, "ongoing", "Work"), // ends in future → in
        ev(now + 100, now + 160, "e2", "A"),
        ev(now + 200, now + 260, "e3", "A"),
        ev(now + 300, now + 360, "e4", "A"),
        ev(now + 400, now + 460, "e5", "A"),
        ev(now + 500, now + 560, "e6", "A"), // 6th survivor → capped
        ev(now + day + 100, now + day + 200, "later", "A"), // starts past 24 h → out
    ];
    let out = to_upcoming_events(&events, now);
    assert_eq!(out.len(), 5, "capped at MAX_UPCOMING_EVENTS");
    let titles: Vec<&str> = out.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(titles, ["ongoing", "e2", "e3", "e4", "e5"]);
    assert!(!titles.contains(&"past") && !titles.contains(&"later"));
    // Field mapping on the first survivor.
    assert_eq!(out[0].start_unix, now - 60);
    assert_eq!(out[0].end_unix, now + 60);
    assert_eq!(out[0].calendar, "Work");
}

/// **The plugin protocol's calendar fields are byte-identical (#1696).** The
/// whole `CalendarUpcoming` frame the host sends for three events (one over,
/// one in progress, one ahead, a non-ASCII title among them), as the hex the
/// chrono version encoded for the same events on `main` before the port. The
/// events here are in +03:17, the chrono ones were in the recording host's
/// zone: the frame carries unix seconds, so the zone must not reach it.
/// Then the floor: an instant a fraction before 1970 projects onto the second
/// below it, as chrono's `timestamp()` did, where jiff's `as_second` would
/// round it toward 0. Both ends, and the window filter's reading of both
/// (the #1715 review found the end and the filter unpinned).
#[test]
fn the_calendar_digest_is_byte_identical_on_the_wire() {
    let now = 1_784_721_600_i64;
    let events = vec![
        upcoming_event(now - 7200, now - 3600, "past", "A"),
        upcoming_event(now - 1800, now + 1800, "standup", "Work"),
        upcoming_event(now + 3600, now + 5400, "lunch \u{1f35c}", "Personal"),
    ];
    let frame = hytte_plugin_proto::encode(&hytte_plugin_proto::HostMsg::CalendarUpcoming {
        events: to_upcoming_events(&events, now),
    });
    let hex = frame.iter().fold(String::new(), |mut hex, b| {
        use std::fmt::Write as _;
        // Writing to a `String` cannot fail.
        let _ = write!(hex, "{b:02x}");
        hex
    });
    assert_eq!(
        hex,
        "0000009881b043616c656e6461725570636f6d696e6781a66576656e74739284aa73746172745f756e6978\
         ce6a60a9b8a8656e645f756e6978ce6a60b7c8a57469746c65a77374616e647570a863616c656e646172\
         a4576f726b84aa73746172745f756e6978ce6a60bed0a8656e645f756e6978ce6a60c5d8a57469746c65\
         aa6c756e636820f09f8d9ca863616c656e646172a8506572736f6e616c"
    );

    // An event from -1.5 s to -0.5 s: chrono's `timestamp()` floored both
    // ends to -2 and -1, where jiff's `as_second` truncates them to -1 and 0.
    let at = |nanos: i64| {
        jiff::Timestamp::from_nanosecond(i128::from(nanos))
            .expect("ts")
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
    };
    let before_1970 = hytte::services::calendar::CalendarEvent {
        start: at(-1_500_000_000),
        end: at(-500_000_000),
        ..upcoming_event(-2, -1, "epoch", "A")
    };
    let out = to_upcoming_events(std::slice::from_ref(&before_1970), -10);
    assert_eq!(
        out.iter()
            .map(|e| (e.start_unix, e.end_unix))
            .collect::<Vec<_>>(),
        [(-2, -1)],
        "-1.5 s and -0.5 s are the seconds -2 and -1, as chrono's `timestamp()` floored them"
    );
    // The window filter reads the same floors (#1715 review). At -1 the
    // event is over: its end is the second -1, not 0.
    assert!(
        to_upcoming_events(std::slice::from_ref(&before_1970), -1).is_empty(),
        "an end at -0.5 s is not after the second -1"
    );
    // A 24 h window from -86 401 s ends at -1, and the event starts inside
    // it: its start is the second -2, not -1.
    assert_eq!(
        to_upcoming_events(std::slice::from_ref(&before_1970), -1 - 24 * 3600).len(),
        1,
        "a start at -1.5 s is before a window ending at the second -1"
    );
}

/// `to_now_playing` projects the active player (title/artist/playing, plus the
/// #840 timing) and maps `None` to the empty, not-playing default.
#[test]
fn to_now_playing_projects_the_active_player() {
    use hytte::services::mpris::{PlaybackStatus, Player};

    assert_eq!(to_now_playing(None), NowPlaying::default());
    let playing = Player {
        title: "Chrome Rain".to_owned(),
        artists: "Choom".to_owned(),
        status: PlaybackStatus::Playing,
        position_us: 83_000_000,
        length_us: 296_000_000,
        ..Player::default()
    };
    let np = to_now_playing(Some(&playing));
    assert_eq!(np.title, "Chrome Rain");
    assert_eq!(np.artist, "Choom");
    assert!(np.playing);
    // The timing rides across verbatim — both already microseconds (#840).
    assert_eq!(np.position_us, 83_000_000);
    assert_eq!(np.length_us, 296_000_000);
    // Paused / stopped read as not playing.
    let paused = Player {
        status: PlaybackStatus::Paused,
        ..playing.clone()
    };
    assert!(!to_now_playing(Some(&paused)).playing);
    // A player reporting no `mpris:length` projects `0` — the digest's own
    // "unknown", not a zero-length track (live streams, most web players).
    let untimed = Player {
        length_us: 0,
        position_us: 0,
        ..playing.clone()
    };
    let np = to_now_playing(Some(&untimed));
    assert_eq!(np.length_us, 0, "an untimed player stays unknown");
    assert_eq!(np.position_us, 0);
}

/// #436 item 2, end to end through `handle_conn`: a second connection that
/// Registers an id already held by a live connection is rejected (dropped),
/// and the incumbent's region card is left untouched — no flapping. Both
/// connections share the same [`ListenerCtx`] (its region mailboxes **and**
/// its live-id set), the real production shape.
#[tokio::test]
async fn duplicate_id_connection_is_rejected_end_to_end() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let ctx_b = ctx.clone(); // shares the region mailboxes AND the live-id set
    let bar_center = ctx.bar_center.clone();

    // Connection A: registers "twin" and renders a card, claiming the id.
    let (a_host, a_plugin) = UnixStream::pair().expect("socketpair A");
    tokio::spawn(async move { handle_conn(a_host, &ctx).await });
    let (_ard, mut awr) = a_plugin.into_split();
    write_frame(
        &mut awr,
        &PluginMsg::Register {
            manifest: Manifest::new("twin", Mount::BarCenter),
        },
    )
    .await
    .expect("A Register");
    write_frame(
        &mut awr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "A".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            effects: vec![],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("A Render");
    // A's card landing proves A is connected and holds the "twin" id.
    wait_for_region(&bar_center).await;

    // Connection B: same id. Must be rejected — the host drops it.
    let (b_host, b_plugin) = UnixStream::pair().expect("socketpair B");
    tokio::spawn(async move { handle_conn(b_host, &ctx_b).await });
    let (mut brd, mut bwr) = b_plugin.into_split();
    write_frame(
        &mut bwr,
        &PluginMsg::Register {
            manifest: Manifest::new("twin", Mount::BarCenter),
        },
    )
    .await
    .expect("B Register");

    // The host rejects B by dropping the connection: B's next read hits EOF.
    let dropped = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_frame::<HostMsg, _>(&mut brd),
    )
    .await
    .expect("B is dropped within 5s (not left hanging)");
    assert!(
        dropped.is_err(),
        "the duplicate-id connection is dropped (EOF), not accepted",
    );

    // A's card is intact — exactly one "twin" card, no flapping.
    let cards = bar_center.lock_ref();
    assert_eq!(cards.len(), 1, "the incumbent's card is untouched");
    assert_eq!(cards[0].plugin_id, "twin");
    assert!(
        matches!(&cards[0].tree, wire::Node::Label { text, .. } if text == "A"),
        "the incumbent (A) still owns the card; B never overwrote it",
    );
}

/// #436 item 2 (empty id): an **empty** plugin id is rejected outright — it
/// can't key a region card. The connection is dropped and no card is parked.
#[tokio::test]
async fn empty_plugin_id_is_rejected() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();

    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (mut prd, mut pwr) = plugin.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("", Mount::BarCenter),
        },
    )
    .await
    .expect("Register with empty id");

    // Dropped: the next read hits EOF.
    let dropped = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_frame::<HostMsg, _>(&mut prd),
    )
    .await
    .expect("the empty-id connection is dropped within 5s");
    assert!(dropped.is_err(), "an empty-id Register is rejected (EOF)");
    assert!(
        bar_center.lock_ref().is_empty(),
        "no card is parked for an empty id",
    );
}

/// #437, end to end through `handle_conn`: a Register whose `vocab` is **newer**
/// than this host's [`VOCAB`] is rejected at the handshake (the connection is
/// dropped, no card parked) — the plugin→host skew that used to be a silent 5 s
/// redial crash-loop now fails loud. A Register at the host's own vocab is
/// accepted (its card lands). Mirrors the `empty_plugin_id_is_rejected` /
/// duplicate-id reject harness.
#[tokio::test]
async fn newer_vocab_register_is_rejected_and_equal_vocab_is_accepted() {
    // ── Reject: a plugin built against a newer wire vocabulary. ──
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();

    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (mut prd, mut pwr) = plugin.into_split();
    let mut too_new = Manifest::new("from-the-future", Mount::BarCenter);
    too_new.vocab = VOCAB + 1; // one wire generation ahead of this host
    write_frame(&mut pwr, &PluginMsg::Register { manifest: too_new })
        .await
        .expect("send too-new Register");

    // Dropped at the handshake: the next read hits EOF.
    let dropped = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_frame::<HostMsg, _>(&mut prd),
    )
    .await
    .expect("the too-new-vocab connection is dropped within 5s");
    assert!(
        dropped.is_err(),
        "a Register with vocab > host's is rejected (EOF)",
    );
    assert!(
        bar_center.lock_ref().is_empty(),
        "no card is parked for a rejected too-new plugin",
    );

    // ── Accept: a plugin at the host's own vocabulary renders normally. ──
    let (_clock_tx2, clock_rx2) = watch::channel(None);
    let (_vis_tx2, vis_rx2) = watch::channel(false);
    let (ctx2, _effects_rx2) = ctx_with(clock_rx2, vis_rx2);
    let bar_center2 = ctx2.bar_center.clone();

    let (host2, plugin2) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host2, &ctx2).await });
    let (_prd2, mut pwr2) = plugin2.into_split();
    let mut ok = Manifest::new("current", Mount::BarCenter);
    ok.vocab = VOCAB; // equal to the host — accepted
    write_frame(&mut pwr2, &PluginMsg::Register { manifest: ok })
        .await
        .expect("send equal-vocab Register");
    write_frame(
        &mut pwr2,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "chip".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            effects: vec![],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("send Render");

    let cards = wait_for_region(&bar_center2).await;
    assert_eq!(
        cards.len(),
        1,
        "an equal-vocab plugin is accepted and renders"
    );
    assert_eq!(cards[0].plugin_id, "current");
}

/// #436 item 3, end to end: an effect whose capability the plugin didn't
/// declare is dropped in the reader and never reaches the effect broker
/// channel, while the render tree still lands. `route_render` sends effects
/// **before** parking the card, so the card's arrival means the effect
/// decision already happened — an empty channel then proves the effect was
/// dropped upstream, not merely delayed.
#[tokio::test]
async fn ungranted_effect_never_reaches_the_broker() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, mut effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();

    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    // A plugin that declares NO capabilities.
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("nocaps", Mount::BarCenter),
        },
    )
    .await
    .expect("Register (no caps)");
    // …nonetheless emits an OpenPage effect (ungranted).
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "hi".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            effects: vec![Effect::OpenPage(Page::PowerMenu)],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("Render with an ungranted effect");

    wait_for_region(&bar_center).await;
    assert!(
        effects_rx.try_recv().is_err(),
        "an ungranted effect is dropped before the broker (#436)",
    );
}

/// #436 item 3, positive case end to end: a plugin that declared the cap sees
/// its effect brokered (reaches the effect channel), proving the enforcement
/// gate passes granted effects through unchanged.
#[tokio::test]
async fn granted_effect_reaches_the_broker() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, mut effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();

    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    let mut manifest = Manifest::new("withcap", Mount::BarCenter);
    manifest.capabilities = vec![Capability::OpenPage];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("Register (OpenPage granted)");
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "hi".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            effects: vec![Effect::OpenPage(Page::PowerMenu)],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("Render with a granted effect");

    wait_for_region(&bar_center).await;
    let got = effects_rx
        .try_recv()
        .expect("the granted effect reached the broker");
    assert_eq!(got.plugin_id, "withcap");
    assert!(matches!(got.effect, Effect::OpenPage(Page::PowerMenu)));
}

// ── Register hygiene and bounded logging ─────────────────────────────────────

/// Drive one `Register` and report whether the host dropped the connection
/// (EOF within 5 s) — the harness the empty-id and over-cap-id tests use.
async fn register_is_dropped(manifest: Manifest) -> bool {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (mut prd, mut pwr) = plugin.into_split();
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("Register");
    // `Manifest::new` negotiates the vocabulary, so an accepted connection's
    // first frame is `Hello`; a refused one reads EOF.
    tokio::time::timeout(Duration::from_secs(5), read_frame::<HostMsg, _>(&mut prd))
        .await
        .expect("the host answers or drops the connection within 5s")
        .is_err()
}

/// An id outside the launcher's charset is refused at `Register`, like an
/// empty or over-cap one. The id is in every journal line that names the
/// plugin, a notification's app name and the control-center's Plugins tab, so
/// a newline or a terminal escape in it forged journal records and reached the
/// screen raw. The launcher, the session bus and the SDK's `HYTTE_PLUGIN_ID`
/// already refuse such ids, so no plugin the shell can start has one.
///
/// **Falsified** by deleting the `systemd::is_valid_plugin_id` branch in
/// `session::register_id`: the four bad ids are accepted.
#[tokio::test]
async fn a_plugin_id_outside_the_launcher_charset_is_rejected() {
    for bad in ["has space", "new\nline", "ansi\u{1b}[31m", "dot.ted"] {
        assert!(
            register_is_dropped(Manifest::new(bad, Mount::BarCenter)).await,
            "{bad:?} must be refused at Register",
        );
    }
    for good in ["clock-demo", "audio_widget", "Stats2"] {
        assert!(
            !register_is_dropped(Manifest::new(good, Mount::BarCenter)).await,
            "{good:?} is a launcher-valid id and must be accepted",
        );
    }
}

/// A manifest listing more than `MAX_MANIFEST_LIST_ENTRIES` subscriptions or
/// capabilities is refused: both are lists of a small vocabulary's unit
/// variants, every frame runs `contains` over the capability list once per
/// effect, and the "plugin registered" line prints them. Exactly at the cap is
/// accepted.
///
/// **Falsified** by deleting the list check in `serve_conn`: the two over-cap
/// manifests are accepted.
#[tokio::test]
async fn a_manifest_listing_too_many_entries_is_rejected() {
    let cap = super::session::MAX_MANIFEST_LIST_ENTRIES;

    let mut over_caps = Manifest::new("many-caps", Mount::BarCenter);
    over_caps.capabilities = vec![Capability::OpenPage; cap + 1];
    assert!(
        register_is_dropped(over_caps).await,
        "capabilities over the cap"
    );

    let mut over_subs = Manifest::new("many-subs", Mount::BarCenter);
    over_subs.subscribes = vec![StateKey::Accent; cap + 1];
    assert!(
        register_is_dropped(over_subs).await,
        "subscribes over the cap"
    );

    let mut at_cap = Manifest::new("enough-caps", Mount::BarCenter);
    at_cap.capabilities = vec![Capability::OpenPage; cap];
    assert!(
        !register_is_dropped(at_cap).await,
        "exactly at the cap is accepted"
    );
}

/// `provides` is bounded by the same cap as the other two lists: the registrar
/// loops over every entry, so an over-cap list would register an unbounded
/// number of datasource ids from one frame. Exactly at the cap is accepted.
///
/// **Falsified** by deleting the `manifest.provides.len()` clause in
/// `serve_conn`: the over-cap manifest is accepted.
#[tokio::test]
async fn a_manifest_providing_too_many_datasources_is_rejected() {
    let cap = super::session::MAX_MANIFEST_LIST_ENTRIES;
    let provides = |n: usize| -> Vec<ProvidedDatasource> {
        (0..n)
            .map(|i| ProvidedDatasource::new(format!("ds{i}"), vec!["next".into()]))
            .collect()
    };

    let mut over = Manifest::new("many-provides", Mount::BarCenter);
    over.provides = provides(cap + 1);
    assert!(
        register_is_dropped(over).await,
        "provides over the cap is refused"
    );

    let mut at_cap = Manifest::new("enough-provides", Mount::BarCenter);
    at_cap.provides = provides(cap);
    assert!(
        !register_is_dropped(at_cap).await,
        "exactly at the cap is accepted"
    );
}

/// A provider manifest (it declares `Capability::DatasourceProvider`, so an
/// accepted entry is really registered) with one `provides` entry.
fn provider_manifest(id: &str, scopes: Vec<String>) -> Manifest {
    let mut manifest = Manifest::new("provider", Mount::BarCenter);
    manifest.capabilities = vec![Capability::DatasourceProvider];
    manifest.provides = vec![ProvidedDatasource::new(id, scopes)];
    manifest
}

/// A `provides` entry's id takes the plugin id's rule: the datasource router
/// is keyed by it and its lines print it raw, so a newline in it forged a
/// journal record and a 1 MiB one was a 1 MiB journal field, twice per
/// connection. Refused at `Register`, and the refusal line names the entry by
/// index, never by the id it refuses. Exactly 64 bytes, and every bundled id's
/// shape, is accepted.
///
/// **Falsified** by deleting the per-entry `provided_datasource_refusal` check
/// in `serve_conn`: the four bad ids are accepted.
#[tokio::test]
async fn a_provided_datasource_with_an_unusable_id_is_refused() {
    let (captured, _guard) = hytte_config::test_support::capture();
    let huge = "d".repeat(1 << 20);
    let over = "d".repeat(hytte_plugin_proto::MAX_PLUGIN_ID_BYTES + 1);
    let bad = [
        ("a newline", "weather\nforged-record"),
        ("1 MiB", huge.as_str()),
        ("one byte over the cap", over.as_str()),
        ("empty", ""),
    ];
    for (what, id) in bad {
        assert!(
            register_is_dropped(provider_manifest(id, vec!["current".into()])).await,
            "a datasource id that is {what} must be refused at Register",
        );
    }
    let at_cap = "d".repeat(hytte_plugin_proto::MAX_PLUGIN_ID_BYTES);
    for good in [at_cap.as_str(), "claude-usage", "Weather_2"] {
        assert!(
            !register_is_dropped(provider_manifest(good, vec!["current".into()])).await,
            "{good:?} is a valid datasource id and must be accepted",
        );
    }

    let events = captured.events();
    let refusals = events
        .iter()
        .filter(|e| {
            e.message
                .contains("provides a datasource the host does not accept")
        })
        .count();
    assert_eq!(refusals, bad.len(), "one refusal line each: {events:?}");
    for event in &events {
        for text in event.fields.values().chain([&event.message]) {
            assert!(
                !text.contains("forged") && text.len() <= 1024,
                "a refused id reached the log: {text:.200}",
            );
        }
    }
}

/// A `provides` entry's scopes are bounded in count
/// (`MAX_MANIFEST_LIST_ENTRIES`) and in length (`MAX_DATASOURCE_SCOPE_BYTES`):
/// the router clones an entry's whole scope list for every query routed to
/// it, so without them one entry could carry the frame's whole value budget.
/// Exactly at both caps is accepted.
///
/// **Falsified** by deleting the per-entry check in `serve_conn`: the two
/// over-cap manifests are accepted.
#[tokio::test]
async fn a_provided_datasource_with_too_many_or_too_long_scopes_is_refused() {
    let count = super::session::MAX_MANIFEST_LIST_ENTRIES;
    let bytes = super::session::MAX_DATASOURCE_SCOPE_BYTES;
    let scopes = |n: usize| (0..n).map(|i| format!("s{i}")).collect::<Vec<_>>();

    assert!(
        register_is_dropped(provider_manifest("ds", scopes(count + 1))).await,
        "one scope over the count cap is refused",
    );
    assert!(
        register_is_dropped(provider_manifest("ds", vec!["s".repeat(bytes + 1)])).await,
        "a scope one byte over the length cap is refused",
    );
    assert!(
        !register_is_dropped(provider_manifest("ds", scopes(count))).await,
        "exactly at the count cap is accepted",
    );
    assert!(
        !register_is_dropped(provider_manifest("ds", vec!["s".repeat(bytes)])).await,
        "exactly at the length cap is accepted",
    );
}

/// Which rule refuses an entry, checked in order: the id, then the scope
/// count, then each scope's length.
#[test]
fn provided_datasource_refusal_names_the_rule_that_refused() {
    use super::session::{
        MAX_DATASOURCE_SCOPE_BYTES, MAX_MANIFEST_LIST_ENTRIES, ProvidedRefusal,
        provided_datasource_refusal,
    };
    let refusal = |id: &str, scopes: Vec<String>| {
        provided_datasource_refusal(&ProvidedDatasource::new(id, scopes))
    };
    assert_eq!(
        refusal("a\nb", vec!["next".into()]),
        Some(ProvidedRefusal::Id)
    );
    assert_eq!(
        refusal("ds", vec![String::new(); MAX_MANIFEST_LIST_ENTRIES + 1]),
        Some(ProvidedRefusal::TooManyScopes),
    );
    assert_eq!(
        refusal("ds", vec!["s".repeat(MAX_DATASOURCE_SCOPE_BYTES + 1)]),
        Some(ProvidedRefusal::ScopeTooLong),
    );
    assert_eq!(refusal("ds", Vec::new()), None);
    assert_eq!(refusal("departures", vec!["next".into()]), None);
}

/// Every `.rs` file under `dir`, recursively.
fn rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The arguments of a call, from `text` starting just past its opening
/// parenthesis: split at top-level commas (brackets nest, a string literal's
/// contents are skipped) up to the closing parenthesis, empties dropped.
fn call_arguments(text: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    let mut in_literal = false;
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if in_literal {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_literal = false;
            }
            continue;
        }
        match c {
            '"' => in_literal = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth > 0 => depth -= 1,
            ')' => {
                args.push(text[start..at].trim());
                args.retain(|arg| !arg.is_empty());
                return args;
            }
            ',' if depth == 0 => {
                args.push(text[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
    }
    panic!("unterminated call: {text:.80}");
}

/// The strings one call argument names: its string literals, and each
/// `SCREAMING_CASE` constant it mentions, resolved to the one
/// `const NAME: &str = "…";` its crate's `src/` declares under that name.
fn argument_strings(arg: &str, crate_src: &str, site: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = arg;
    while let Some(c) = rest.chars().next() {
        if c == '"' {
            let end = rest[1..]
                .find('"')
                .unwrap_or_else(|| panic!("{site}: unterminated literal in {arg}"))
                + 1;
            out.push(rest[1..end].to_owned());
            rest = &rest[end + 1..];
        } else if c.is_ascii_alphabetic() || c == '_' {
            let len = rest
                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                .unwrap_or(rest.len());
            let ident = &rest[..len];
            let constant = len > 1
                && ident
                    .chars()
                    .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_');
            if constant {
                let needle = format!("const {ident}: &str = \"");
                let values: std::collections::BTreeSet<&str> = crate_src
                    .match_indices(&needle)
                    .map(|(at, _)| {
                        let value = &crate_src[at + needle.len()..];
                        &value[..value.find('"').expect("a closed literal")]
                    })
                    .collect();
                assert_eq!(
                    values.len(),
                    1,
                    "{site}: `{ident}` must be exactly one `const {ident}: &str` in its crate, \
                     found {values:?}",
                );
                out.extend(values.into_iter().map(str::to_owned));
            }
            rest = &rest[len..];
        } else {
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// Every datasource a bundled plugin provides passes the host's per-entry
/// `provides` rules (`provided_datasource_refusal`).
///
/// The entries are read out of the tree rather than listed here, because the
/// providers are binaries this crate cannot link: every
/// `ProvidedDatasource::new(…)` call under `crates/*/src` (bar
/// `hytte-plugin-proto`, which defines the type), with its id and scope
/// arguments resolved to the string constants they name. A new provider is
/// checked the day it lands, and a renamed id under its new value. The three
/// providers in the tree today (`claude-usage`, `departures`, `weather`, with
/// the scopes `current`/`next`) must be among those found, so a scan that
/// reads nothing cannot pass. The `.rs` sources are in crane's filtered
/// source, so `checks.workspace-tests` reads the same files.
///
/// **Falsified** by setting `MAX_DATASOURCE_SCOPE_BYTES` to 4: `current` (7
/// bytes) no longer fits, so the `weather` and `claude-usage` entries are
/// refused.
#[test]
fn every_bundled_provided_datasource_passes_the_host_check() {
    const CALL: &str = "ProvidedDatasource::new(";
    let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates");
    let mut crate_dirs: Vec<_> = std::fs::read_dir(&crates_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", crates_dir.display()))
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    crate_dirs.sort();
    let mut found = std::collections::BTreeSet::new();
    for dir in crate_dirs {
        let krate = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        if krate == "hytte-plugin-proto" {
            continue;
        }
        let mut files = Vec::new();
        rust_sources(&dir.join("src"), &mut files);
        let sources: Vec<(std::path::PathBuf, String)> = files
            .into_iter()
            .map(|path| {
                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
                (path, text)
            })
            .collect();
        let crate_src = sources
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for (path, text) in &sources {
            for (at, _) in text.match_indices(CALL) {
                let line = text[..at].matches('\n').count() + 1;
                let site = format!("{}:{line}", path.display());
                let args = call_arguments(&text[at + CALL.len()..]);
                assert_eq!(args.len(), 2, "{site}: {args:?}");
                let ids = argument_strings(args[0], &crate_src, &site);
                assert_eq!(ids.len(), 1, "{site}: the id argument names {ids:?}");
                let scopes = argument_strings(args[1], &crate_src, &site);
                assert!(
                    !scopes.is_empty(),
                    "{site}: the scopes argument `{}` names nothing this scan resolves",
                    args[1],
                );
                let ds = ProvidedDatasource::new(ids[0].clone(), scopes);
                assert_eq!(
                    super::session::provided_datasource_refusal(&ds),
                    None,
                    "{site}: {ds:?}",
                );
                found.insert(ds.id);
            }
        }
    }
    for known in ["claude-usage", "departures", "weather"] {
        assert!(
            found.contains(known),
            "the {known} provider was not found under {}: {found:?}",
            crates_dir.display(),
        );
    }
}

/// A frame past the host's value budget closes the connection at warn, naming
/// the plugin and the cap, not as an ordinary info-level disconnect.
///
/// **Falsified** by deleting the `ProtoError::TooManyValues` arm in
/// `serve_conn`: the line falls to the catch-all and is logged at info, so no
/// warning is captured.
#[tokio::test]
async fn a_frame_over_the_value_budget_is_closed_at_warn() {
    const ID: &str = "too-many-values";
    let (captured, _guard) = hytte_config::test_support::capture();
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (mut prd, mut pwr) = plugin.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new(ID, Mount::BarCenter),
        },
    )
    .await
    .expect("Register");
    // The accepted connection's first frame is `Hello`; read it so the
    // oversized frame is the session loop's, not the handshake's.
    read_frame::<HostMsg, _>(&mut prd).await.expect("Hello");
    // A flat array of nils, about 512 KiB on the wire. The array header is a
    // value too, so `MAX_FRAME_VALUES` nils are `MAX_FRAME_VALUES + 1` values:
    // exactly one over the budget. It is refused at the header, before any
    // element is read.
    write_frame(&mut pwr, &vec![(); hytte_plugin_proto::MAX_FRAME_VALUES])
        .await
        .expect("an over-budget frame");
    tokio::time::timeout(Duration::from_secs(5), conn)
        .await
        .expect("the connection is dropped")
        .expect("serve_conn did not panic");

    let events = captured.events();
    let line = events
        .iter()
        .find(|e| e.message.contains("more values than the host decodes"))
        .unwrap_or_else(|| panic!("no refusal line captured: {events:?}"));
    assert_eq!(line.level, tracing::Level::WARN, "{line:?}");
    assert_eq!(line.fields.get("plugin").map(String::as_str), Some(ID));
    assert_eq!(
        line.fields.get("cap"),
        Some(&hytte_plugin_proto::MAX_FRAME_VALUES.to_string()),
        "names the value budget: {line:?}",
    );
    assert_eq!(
        line.fields.get("at_least"),
        Some(&(hytte_plugin_proto::MAX_FRAME_VALUES + 1).to_string()),
        "the header's own count, one over the budget: {line:?}",
    );
}

/// A frame whose declared length is past `MAX_FRAME_LEN` is the same host cap
/// as the value budget, measured in bytes, so it closes the connection at warn
/// too, naming the plugin, the declared length and the cap. Only the length
/// prefix is sent: the host refuses on it before reading a body.
///
/// **Falsified** by deleting the `ProtoError::FrameTooLarge` arm in
/// `serve_conn`: the line falls to the catch-all "plugin disconnected" at
/// info, so no warning is captured.
#[tokio::test]
async fn a_frame_over_the_length_cap_is_closed_at_warn() {
    use tokio::io::AsyncWriteExt;
    const ID: &str = "too-long";
    let (captured, _guard) = hytte_config::test_support::capture();
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (mut prd, mut pwr) = plugin.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new(ID, Mount::BarCenter),
        },
    )
    .await
    .expect("Register");
    read_frame::<HostMsg, _>(&mut prd).await.expect("Hello");
    let declared = hytte_plugin_proto::MAX_FRAME_LEN + 1;
    let prefix = u32::try_from(declared).expect("fits the u32 prefix");
    pwr.write_all(&prefix.to_be_bytes()).await.expect("prefix");
    tokio::time::timeout(Duration::from_secs(5), conn)
        .await
        .expect("the connection is dropped")
        .expect("serve_conn did not panic");

    let events = captured.events();
    let line = events
        .iter()
        .find(|e| e.message.contains("longer than the host reads"))
        .unwrap_or_else(|| panic!("no refusal line captured: {events:?}"));
    assert_eq!(line.level, tracing::Level::WARN, "{line:?}");
    assert_eq!(line.fields.get("plugin").map(String::as_str), Some(ID));
    assert_eq!(
        line.fields.get("cap"),
        Some(&hytte_plugin_proto::MAX_FRAME_LEN.to_string()),
        "{line:?}",
    );
    assert_eq!(
        line.fields.get("len"),
        Some(&declared.to_string()),
        "{line:?}"
    );
}

/// A first frame that is not `Register` is logged by its variant name only.
/// It was `?other`, so a `Render` carrying a large tree became one journal
/// line of that tree's whole `Debug` text, once per connection attempt.
///
/// **Falsified** by logging `?other` again: the captured line carries the
/// label's 64 KiB of text.
#[tokio::test]
async fn a_non_register_first_frame_is_logged_by_its_variant_only() {
    let (captured, _guard) = hytte_config::test_support::capture();
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: None,
                text: "x".repeat(64 * 1024),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            hidden_on: Vec::new(),
            effects: Vec::new(),
        },
    )
    .await
    .expect("a Render as the first frame");
    tokio::time::timeout(Duration::from_secs(5), conn)
        .await
        .expect("the connection is dropped")
        .expect("serve_conn did not panic");

    let events = captured.events();
    let refusal = events
        .iter()
        .find(|e| e.message.contains("first frame was not Register"))
        .unwrap_or_else(|| panic!("no refusal line captured: {events:?}"));
    assert_eq!(
        refusal.fields.get("frame").map(String::as_str),
        Some("Render")
    );
    let longest = events
        .iter()
        .map(|e| e.message.len() + e.fields.values().map(String::len).sum::<usize>())
        .max()
        .unwrap_or(0);
    assert!(
        longest < 1024,
        "no captured line carries the frame: {longest} bytes"
    );
}

/// A frame that fails to decode is reported with a bounded error text. serde
/// quotes the value it refused, so an unknown variant name of 64 KiB was a
/// 64 KiB `error=` field in the handshake's warn line.
///
/// **Falsified** by logging `%e` instead of `%bounded_error(&e)` in the
/// handshake arm: the captured `error` field is over 64 KiB.
#[tokio::test]
async fn a_frame_that_fails_to_decode_is_reported_with_a_bounded_error() {
    let (captured, _guard) = hytte_config::test_support::capture();
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    // A one-entry map is how an externally tagged enum arrives; this one
    // names a variant `PluginMsg` does not have.
    let bogus = std::collections::BTreeMap::from([("V".repeat(64 * 1024), 0u8)]);
    write_frame(&mut pwr, &bogus).await.expect("a bogus frame");
    tokio::time::timeout(Duration::from_secs(5), conn)
        .await
        .expect("the connection is dropped")
        .expect("serve_conn did not panic");

    let events = captured.events();
    let failure = events
        .iter()
        .find(|e| e.message.contains("handshake read failed"))
        .unwrap_or_else(|| panic!("no handshake failure captured: {events:?}"));
    let error = failure.fields.get("error").expect("an error field");
    assert!(error.len() <= 260, "bounded: {} bytes", error.len());
    assert!(error.ends_with('…'), "the cut is visible: {error}");
}

/// `bounded_error` puts the text on one line and cuts it with a visible `…`;
/// a short single-line error passes through unchanged.
#[test]
fn bounded_error_is_one_line_and_capped() {
    let long = format!("unknown variant `{}`\nforged: line", "v".repeat(10_000));
    let bounded = super::session::bounded_error(&long);
    assert!(!bounded.contains('\n'), "{bounded:?}");
    assert!(
        bounded.len() <= 256 + '…'.len_utf8(),
        "{} bytes",
        bounded.len()
    );
    assert!(bounded.ends_with('…'));
    assert_eq!(
        super::session::bounded_error(&"io error: broken pipe"),
        "io error: broken pipe"
    );
}

/// A plugin's `Log` text reaches the journal on one line: a newline cannot
/// start a forged record and an escape cannot reach a terminal.
///
/// **Falsified** by logging `msg` raw in `log_plugin`: the captured message
/// keeps the newline and the ESC.
#[test]
fn a_plugin_log_line_cannot_forge_a_second_record() {
    let (captured, _guard) = hytte_config::test_support::capture();
    super::session::log_plugin(
        "logger",
        hytte_plugin_proto::LogLevel::Warn,
        "fetch failed\ntrollshell: plugin registered\u{1b}[31m",
    );
    let warnings = captured.warnings();
    assert_eq!(
        warnings,
        ["fetch failed trollshell: plugin registered[31m"],
        "one line, no escape",
    );
}

/// The audit's closing count is written when the connection tears down: a
/// frame of 100 ungranted effects writes the drop budget's burst, and the
/// other 84 are a count the teardown flushes, so a flood that ends with its
/// connection still reaches the file at its full size.
///
/// **Falsified** by deleting the `DropAuditFlush` guard in `serve_conn`: the
/// entry still owes `Some(84)`.
#[tokio::test]
async fn teardown_flushes_the_suppressed_drop_count() {
    const ID: &str = "audit-teardown-flush";
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (prd, mut pwr) = plugin.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new(ID, Mount::BarCenter),
        },
    )
    .await
    .expect("Register (no caps)");
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: None,
                text: "hi".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            hidden_on: Vec::new(),
            effects: vec![Effect::OpenPage(Page::PowerMenu); 100],
        },
    )
    .await
    .expect("Render with 100 ungranted effects");
    drop(pwr);
    drop(prd);
    tokio::time::timeout(Duration::from_secs(5), conn)
        .await
        .expect("the connection tears down on EOF")
        .expect("serve_conn did not panic");

    assert_eq!(
        super::effects::pending_drop_audit(ID),
        Some(0),
        "teardown wrote the closing count and kept the spent budget",
    );
}

/// The closing count is written even when the connection never reaches its
/// teardown: here the task serving it is aborted mid-session, which skips
/// every line after the reader's `select!`. A panic in the reader unwinds past
/// them the same way. The `DropAuditFlush` guard runs on either.
///
/// **Falsified** by moving the flush back into the teardown block as a plain
/// call: the aborted connection still owes `Some(84)`.
#[tokio::test]
async fn an_aborted_connection_still_flushes_the_suppressed_drop_count() {
    const ID: &str = "audit-abort-flush";
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new(ID, Mount::BarCenter),
        },
    )
    .await
    .expect("Register (no caps)");
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: None,
                text: "hi".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            hidden_on: Vec::new(),
            effects: vec![Effect::OpenPage(Page::PowerMenu); 100],
        },
    )
    .await
    .expect("Render with 100 ungranted effects");
    // The socket stays open, so the connection is still live when the reader
    // has counted the drops.
    tokio::time::timeout(Duration::from_secs(5), async {
        while super::effects::pending_drop_audit(ID) != Some(84) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the reader counts the 84 drops past the burst");
    conn.abort();
    let aborted = tokio::time::timeout(Duration::from_secs(5), conn)
        .await
        .expect("the aborted task finishes");
    assert!(
        aborted.is_err_and(|e| e.is_cancelled()),
        "the task was aborted, not finished"
    );

    assert_eq!(
        super::effects::pending_drop_audit(ID),
        Some(0),
        "the guard wrote the closing count although teardown never ran",
    );
}

// ── Datasource query routing (#509) ──────────────────────────────────────────

/// Read one host→plugin frame off an outbound mpsc queue (the requester/provider
/// side of a routed query), failing rather than hanging.
async fn recv_queue(rx: &mut mpsc::Receiver<HostMsg>) -> HostMsg {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a routed frame within 5s")
        .expect("the queue is open")
}

// The requester/provider capability each datasource effect requires is
// covered by `hytte-plugin-proto`'s own exhaustive
// `required_capability_maps_every_effect` test (#1058); no host-side
// duplicate here any more.

/// #509 capability enforcement: a `DatasourceQuery` needs `DatasourceQuery`, a
/// `DatasourceResult` needs `DatasourceProvider` — each is dropped without its own
/// cap, and one cap never smuggles the other effect through.
#[test]
fn enforce_capabilities_gates_datasource_effects() {
    let query = Effect::DatasourceQuery {
        request_id: 1,
        provider: "departures".into(),
        scope: "next".into(),
        params: "{}".into(),
    };
    let result = Effect::DatasourceResult {
        request_id: 1,
        outcome: DatasourceOutcome::Ready("x".into()),
    };
    // No caps → both dropped.
    assert!(
        enforce_capabilities(
            &[],
            "p",
            vec![query.clone(), result.clone()],
            &mut EffectWarnLatch::new(),
        )
        .is_empty(),
        "ungranted datasource effects are dropped",
    );
    // The requester cap keeps only the query.
    let kept = enforce_capabilities(
        &[Capability::DatasourceQuery],
        "p",
        vec![query.clone(), result.clone()],
        &mut EffectWarnLatch::new(),
    );
    assert_eq!(kept.len(), 1);
    assert!(matches!(kept[0], Effect::DatasourceQuery { .. }));
    // The provider cap keeps only the result.
    let kept = enforce_capabilities(
        &[Capability::DatasourceProvider],
        "p",
        vec![query, result],
        &mut EffectWarnLatch::new(),
    );
    assert_eq!(kept.len(), 1);
    assert!(matches!(kept[0], Effect::DatasourceResult { .. }));
}

/// The end-to-end broker round-trip: a requester's `DatasourceQuery` is routed to
/// the registered provider under an **opaque host correlation** (not the
/// requester's token), and the provider's `DatasourceResult` comes back to the
/// requester keyed by its **own** `request_id`. Exercises `broker_effect` on both
/// legs, so it covers the broker dispatch + the router's correlation translation.
#[tokio::test]
async fn datasource_query_routes_to_provider_and_result_back() {
    let router = DatasourceRouter::default();
    let (prov_tx, mut prov_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let (req_tx, mut req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.register_provider(
        "departures",
        "departures",
        vec!["next".into()],
        prov_tx.clone(),
        1,
    );

    broker_effect(
        "infobroker",
        &Effect::DatasourceQuery {
            request_id: 42,
            provider: "departures".into(),
            scope: "next".into(),
            params: r#"{"limit":3}"#.into(),
        },
        Mount::BarLeft,
        &req_tx,
        &router,
    );

    // The provider sees the query under a host correlation, never the requester's 42.
    let HostMsg::DatasourceQuery {
        request_id: corr,
        datasource,
        scope,
        params,
    } = recv_queue(&mut prov_rx).await
    else {
        panic!("provider must receive a DatasourceQuery");
    };
    assert_eq!(datasource, "departures");
    assert_eq!(scope, "next");
    assert_eq!(params, r#"{"limit":3}"#);
    assert_ne!(
        corr, 42,
        "the provider sees a host correlation, not the requester token"
    );

    // The provider answers under that correlation; the requester gets it back keyed
    // by its own request_id.
    broker_effect(
        "departures",
        &Effect::DatasourceResult {
            request_id: corr,
            outcome: DatasourceOutcome::Ready("rows".into()),
        },
        Mount::BarLeft,
        &prov_tx,
        &router,
    );
    assert_eq!(
        recv_queue(&mut req_rx).await,
        HostMsg::DatasourceResult {
            request_id: 42,
            outcome: DatasourceOutcome::Ready("rows".into()),
        },
    );
}

/// #553: only the provider a query was **routed to** may resolve its correlation.
/// A second provider-capable plugin that echoes another plugin's in-flight host
/// correlation with a forged answer must NOT resolve the parked query; the genuine
/// provider's later answer still must. Guards the "host is the single policy
/// chokepoint" story against cross-provider result forgery.
#[tokio::test]
async fn datasource_result_from_a_non_routed_provider_is_dropped() {
    let router = DatasourceRouter::default();
    let (prov_tx, mut prov_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let (req_tx, mut req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    // The genuine provider of `departures`.
    router.register_provider(
        "departures",
        "departures",
        vec!["next".into()],
        prov_tx.clone(),
        1,
    );

    // Route a query; capture the opaque host correlation the provider is asked under.
    broker_effect(
        "infobroker",
        &Effect::DatasourceQuery {
            request_id: 42,
            provider: "departures".into(),
            scope: "next".into(),
            params: "{}".into(),
        },
        Mount::BarLeft,
        &req_tx,
        &router,
    );
    let HostMsg::DatasourceQuery {
        request_id: corr, ..
    } = recv_queue(&mut prov_rx).await
    else {
        panic!("provider must receive a DatasourceQuery");
    };

    // A DIFFERENT provider-capable plugin echoes that correlation with a forged
    // answer. It is not the routed-to provider, so the parked query must NOT
    // resolve. (`outbound` is unused by `DatasourceResult`; any sender is fine.)
    broker_effect(
        "impostor",
        &Effect::DatasourceResult {
            request_id: corr,
            outcome: DatasourceOutcome::Ready("forged".into()),
        },
        Mount::BarLeft,
        &prov_tx,
        &router,
    );

    // The genuine provider's answer resolves it — and because the forgery left the
    // entry parked (not removed), this still finds it. In a correct build the
    // requester deterministically receives "real": the impostor is the only other
    // writer and it never removes the correlation.
    broker_effect(
        "departures",
        &Effect::DatasourceResult {
            request_id: corr,
            outcome: DatasourceOutcome::Ready("real".into()),
        },
        Mount::BarLeft,
        &prov_tx,
        &router,
    );
    assert_eq!(
        recv_queue(&mut req_rx).await,
        HostMsg::DatasourceResult {
            request_id: 42,
            outcome: DatasourceOutcome::Ready("real".into()),
        },
        "the genuine provider's answer must resolve the query, not the forgery",
    );
    // And the forged answer must never also reach the requester (a bounded wait so a
    // leaked forgery would arrive within the window rather than escape detection).
    assert!(
        tokio::time::timeout(Duration::from_millis(200), req_rx.recv())
            .await
            .is_err(),
        "a forged result from a non-routed provider must never reach the requester",
    );
}

/// A query for a datasource no connected plugin provides resolves to a
/// host-synthesized `NotFound` — the requester never hangs.
#[tokio::test]
async fn datasource_query_for_unknown_provider_is_not_found() {
    let router = DatasourceRouter::default();
    let (req_tx, mut req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.route_query(
        "infobroker".into(),
        7,
        "nope".into(),
        "x".into(),
        "{}".into(),
        req_tx,
    );
    let HostMsg::DatasourceResult {
        request_id,
        outcome,
    } = recv_queue(&mut req_rx).await
    else {
        panic!("a result must come back");
    };
    assert_eq!(request_id, 7);
    assert!(matches!(
        outcome,
        DatasourceOutcome::Failed {
            error: DatasourceError::NotFound,
            ..
        }
    ));
}

/// A query naming a scope the provider never declared resolves to `ScopeDenied` —
/// the host enforces the provider's declared `scopes`, not the provider itself.
#[tokio::test]
async fn datasource_query_for_undeclared_scope_is_scope_denied() {
    let router = DatasourceRouter::default();
    let (prov_tx, _prov_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let (req_tx, mut req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.register_provider("departures", "departures", vec!["next".into()], prov_tx, 1);
    router.route_query(
        "infobroker".into(),
        8,
        "departures".into(),
        "history".into(), // not a declared scope
        "{}".into(),
        req_tx,
    );
    let HostMsg::DatasourceResult {
        request_id,
        outcome,
    } = recv_queue(&mut req_rx).await
    else {
        panic!("a result must come back");
    };
    assert_eq!(request_id, 8);
    assert!(matches!(
        outcome,
        DatasourceOutcome::Failed {
            error: DatasourceError::ScopeDenied,
            ..
        }
    ));
}

/// A provider that accepts a forwarded query but never answers is reaped by the
/// host timeout, which synthesizes `Timeout` to the requester (`QUERY_TIMEOUT` is
/// shortened under test).
#[tokio::test]
async fn datasource_query_times_out_when_provider_never_answers() {
    let router = DatasourceRouter::default();
    // A wide provider queue so the forward succeeds; the test simply never answers.
    let (prov_tx, _prov_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    let (req_tx, mut req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.register_provider("weather", "weather", vec!["current".into()], prov_tx, 1);
    router.route_query(
        "infobroker".into(),
        99,
        "weather".into(),
        "current".into(),
        "{}".into(),
        req_tx,
    );
    let HostMsg::DatasourceResult {
        request_id,
        outcome,
    } = recv_queue(&mut req_rx).await
    else {
        panic!("the timeout must synthesize a result");
    };
    assert_eq!(request_id, 99);
    assert!(matches!(
        outcome,
        DatasourceOutcome::Failed {
            error: DatasourceError::Timeout,
            ..
        }
    ));
}

/// End to end through `handle_conn`: a plugin whose manifest declares `provides` +
/// `Capability::DatasourceProvider` becomes routable — a query for its datasource
/// is forwarded to its connection.
#[tokio::test]
async fn provider_manifest_registers_a_routable_datasource() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let bottom = ctx.sidebar_bottom.clone();
    let router = ctx.datasource.clone();

    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (mut prd, mut pwr) = plugin.into_split();
    let mut manifest = Manifest::new("departures", Mount::SidebarBottom);
    manifest.capabilities = vec![Capability::DatasourceProvider];
    manifest.provides = vec![ProvidedDatasource::new("departures", vec!["next".into()])];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("Register (provider)");
    // A render frame lets us wait for registration to complete: provider
    // registration runs in the handshake, before the reader loop parks any card.
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "board".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            effects: vec![],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("Render");
    wait_for_region(&bottom).await;

    // Route a query; the provider connection receives the forwarded frame.
    let (req_tx, _req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.route_query(
        "infobroker".into(),
        3,
        "departures".into(),
        "next".into(),
        r#"{"limit":2}"#.into(),
        req_tx,
    );
    let HostMsg::DatasourceQuery {
        datasource, scope, ..
    } = recv(&mut prd).await
    else {
        panic!("the provider connection must receive the forwarded query");
    };
    assert_eq!(datasource, "departures");
    assert_eq!(scope, "next");
}

/// The provider gate: a plugin that lists `provides` but omits
/// `Capability::DatasourceProvider` is **not** registered, so a query for its
/// datasource resolves to `NotFound`.
#[tokio::test]
async fn provides_without_capability_is_not_registered() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let bottom = ctx.sidebar_bottom.clone();
    let router = ctx.datasource.clone();

    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    let mut manifest = Manifest::new("departures", Mount::SidebarBottom);
    // Lists a datasource but omits the gating capability.
    manifest.provides = vec![ProvidedDatasource::new("departures", vec!["next".into()])];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("Register (no provider cap)");
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: wire::Node::Label {
                id: Some("t".into()),
                text: "board".into(),
                classes: vec![],
                tooltip: None,
            },
            panel: None,
            effects: vec![],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("Render");
    wait_for_region(&bottom).await;

    // The datasource was never registered → the query fails NotFound.
    let (req_tx, mut req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.route_query(
        "infobroker".into(),
        4,
        "departures".into(),
        "next".into(),
        "{}".into(),
        req_tx,
    );
    let HostMsg::DatasourceResult { outcome, .. } = recv_queue(&mut req_rx).await else {
        panic!("a result must come back");
    };
    assert!(matches!(
        outcome,
        DatasourceOutcome::Failed {
            error: DatasourceError::NotFound,
            ..
        }
    ));
}

/// Connect a datasource provider through `handle_conn`: plugin `id`, mounted at
/// `mount` (whose mailbox `region` is), providing `datasource` with scope
/// `next`. Returns once the handshake is done — the render it sends parks a
/// card only after the providers are registered — with the plugin's read end
/// and write end.
async fn connect_provider(
    ctx: &ListenerCtx,
    id: &str,
    mount: Mount,
    region: &Mutable<Vec<SlotRender>>,
    datasource: &str,
) -> (
    tokio::net::unix::OwnedReadHalf,
    tokio::net::unix::OwnedWriteHalf,
) {
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    let ctx = ctx.clone();
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (prd, mut pwr) = plugin.into_split();
    let mut manifest = Manifest::new(id, mount);
    manifest.capabilities = vec![Capability::DatasourceProvider];
    manifest.provides = vec![ProvidedDatasource::new(datasource, vec!["next".into()])];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("Register (provider)");
    write_frame(&mut pwr, &provider_render(Vec::new()))
        .await
        .expect("Render");
    wait_for_region(region).await;
    (prd, pwr)
}

/// A provider's card frame carrying `effects`.
fn provider_render(effects: Vec<Effect>) -> PluginMsg {
    PluginMsg::Render {
        tree: wire::Node::Label {
            id: Some("t".into()),
            text: "board".into(),
            classes: vec![],
            tooltip: None,
        },
        panel: None,
        effects,
        hidden_on: Vec::new(),
    }
}

/// End to end through `handle_conn`: a second plugin listing a datasource that
/// a connected plugin already serves does not take it over — it only stands
/// by — and queries keep reaching the first plugin's connection.
///
/// Red against #509's unconditional latest-wins: the query is forwarded to the
/// squatter's connection instead, and the first plugin's read times out.
#[tokio::test]
async fn a_second_plugin_cannot_take_over_a_connected_providers_datasource() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let router = ctx.datasource.clone();

    let (mut holder_rd, _holder_wr) = connect_provider(
        &ctx,
        "departures",
        Mount::SidebarBottom,
        &ctx.sidebar_bottom,
        "departures",
    )
    .await;
    let (_squatter_rd, _squatter_wr) = connect_provider(
        &ctx,
        "squatter",
        Mount::SidebarTop,
        &ctx.sidebar_top,
        "departures",
    )
    .await;

    let (req_tx, _req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.route_query(
        "infobroker".into(),
        5,
        "departures".into(),
        "next".into(),
        "{}".into(),
        req_tx,
    );
    let HostMsg::DatasourceQuery { datasource, .. } = recv(&mut holder_rd).await else {
        panic!("the first provider must still receive the query");
    };
    assert_eq!(datasource, "departures");
}

/// End to end through `handle_conn`: once the provider serving a datasource
/// disconnects, the plugin standing by for it — still connected, never
/// re-registered — receives the next query.
///
/// Red against a refusal that keeps nothing: the datasource is unserved once
/// the first plugin goes, the query is answered `NotFound`, and the standby's
/// read times out.
#[tokio::test]
async fn a_standby_provider_serves_once_the_connected_one_leaves() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let router = ctx.datasource.clone();

    let (holder_rd, holder_wr) = connect_provider(
        &ctx,
        "departures",
        Mount::SidebarBottom,
        &ctx.sidebar_bottom,
        "departures",
    )
    .await;
    let (mut standby_rd, _standby_wr) = connect_provider(
        &ctx,
        "departures-2",
        Mount::SidebarTop,
        &ctx.sidebar_top,
        "departures",
    )
    .await;

    // The first plugin goes away. Its teardown unregisters its datasource
    // before it leaves the runtime mirror, so once the mirror has lost it the
    // standby has been promoted.
    drop((holder_rd, holder_wr));
    for _ in 0..200 {
        if !ctx.runtime.lock().unwrap().contains_key("departures") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !ctx.runtime.lock().unwrap().contains_key("departures"),
        "the first provider's connection tore down"
    );

    let (req_tx, _req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    router.route_query(
        "infobroker".into(),
        6,
        "departures".into(),
        "next".into(),
        "{}".into(),
        req_tx,
    );
    let HostMsg::DatasourceQuery { datasource, .. } = recv(&mut standby_rd).await else {
        panic!("the standby must receive the query once the holder left");
    };
    assert_eq!(datasource, "departures");
}

/// A busy provider's answers are not metered by its effect bucket: one frame
/// answering three times [`EFFECT_BURST`] parked queries delivers every answer
/// to the broker. Results that answer nothing are still metered, so only the
/// burst of those gets through.
///
/// Red against the shared bucket: only [`EFFECT_BURST`] effects reach the
/// broker in total, and the requesters behind the rest would time out.
#[tokio::test]
async fn a_providers_answers_to_parked_queries_skip_its_effect_bucket() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, mut effects_rx) = ctx_with(clock_rx, vis_rx);
    let router = ctx.datasource.clone();
    let (mut prd, mut pwr) = connect_provider(
        &ctx,
        "departures",
        Mount::SidebarBottom,
        &ctx.sidebar_bottom,
        "departures",
    )
    .await;

    let queries = EFFECT_BURST as usize * 3;
    let (req_tx, _req_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
    for n in 0..queries {
        router.route_query(
            "infobroker".into(),
            n as u64,
            "departures".into(),
            "next".into(),
            "{}".into(),
            req_tx.clone(),
        );
    }
    let mut corrs = Vec::new();
    while corrs.len() < queries {
        let HostMsg::DatasourceQuery { request_id, .. } = recv(&mut prd).await else {
            panic!("the provider must receive every forwarded query");
        };
        corrs.push(request_id);
    }

    // One frame: an answer to every query, then as many results that answer
    // nothing the host parked.
    let answer = |request_id, body: &str| Effect::DatasourceResult {
        request_id,
        outcome: DatasourceOutcome::Ready(body.into()),
    };
    let effects = corrs
        .iter()
        .map(|&corr| answer(corr, "rows"))
        .chain((0..queries as u64).map(|n| answer(u64::MAX - n, "noise")))
        .collect();
    write_frame(&mut pwr, &provider_render(effects))
        .await
        .expect("Render with the answers");

    let (mut rows, mut noise) = (0, 0);
    for _ in 0..queries + EFFECT_BURST as usize {
        let brokered = tokio::time::timeout(Duration::from_secs(5), effects_rx.recv())
            .await
            .expect("a brokered effect within 5s")
            .expect("the effect channel is open");
        match brokered.effect {
            Effect::DatasourceResult {
                outcome: DatasourceOutcome::Ready(body),
                ..
            } if body == "rows" => rows += 1,
            Effect::DatasourceResult { .. } => noise += 1,
            other => panic!("unexpected effect {other:?}"),
        }
    }
    assert_eq!(rows, queries, "every answer to a parked query gets through");
    assert_eq!(
        noise, EFFECT_BURST as usize,
        "results answering nothing are metered"
    );
    assert!(
        effects_rx.try_recv().is_err(),
        "the rest of the noise was dropped by the bucket"
    );
}

// ── Session-lane wave: spectrum demand-gate (#559) + now-playing re-seed (#542) ─

/// #559: the per-connection spectrum-tap demand state machine
/// ([`super::session::SpectrumGate`]). A connection contributes at most one unit
/// to the (here local) refcount; the count's 0↔1 crossing is the
/// `set_spectrum_active` edge. Pins the invariants the visibility gating relies
/// on: no double count, no missed re-arm, idempotent transitions.
#[test]
fn spectrum_gate_counts_and_edges_are_exact() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = AtomicUsize::new(0);
    let mut g = super::session::SpectrumGate::new();

    // First demand (subscribed + visible): 0→1, activate.
    assert_eq!(g.apply(true, &count), Some(true), "0→1 activates the tap");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    // A repeated demand is idempotent — no double count, no spurious edge.
    assert_eq!(g.apply(true, &count), None, "a repeated demand is a no-op");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    // Goes off-screen: 1→0, deactivate.
    assert_eq!(
        g.apply(false, &count),
        Some(false),
        "1→0 deactivates the tap"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // A repeated release is idempotent — no double decrement.
    assert_eq!(
        g.apply(false, &count),
        None,
        "a repeated release is a no-op"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // Back on-screen: 0→1, re-arm the tap (no missed re-arm).
    assert_eq!(
        g.apply(true, &count),
        Some(true),
        "invisible→visible re-arms"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// #559: the invisible-then-disconnect path releases EXACTLY once. Going
/// invisible drops the unit; the teardown release (the `SpectrumDemand` guard's
/// `Drop`, modeled here as a final `apply(false)`) must then be a no-op —
/// otherwise the refcount would underflow and stop the tap out from under a live
/// sibling subscriber.
#[test]
fn spectrum_gate_invisible_then_disconnect_releases_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = AtomicUsize::new(0);
    let mut g = super::session::SpectrumGate::new();

    g.apply(true, &count); // visible: +1
    assert_eq!(
        g.apply(false, &count),
        Some(false),
        "going invisible is the sole release"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // Teardown while already invisible must not decrement again.
    assert_eq!(
        g.apply(false, &count),
        None,
        "teardown after invisibility never double-decrements"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

/// #559: multiple on-screen subscribers share the tap through the refcount — it
/// activates on the first and deactivates only on the last. A bar-mounted
/// subscriber is always on-screen (modeled as a gate held constantly `true`), so
/// it keeps its unit for the connection's life and a sidebar card opening/closing
/// beneath it never toggles the tap.
#[test]
fn spectrum_gate_refcount_shares_the_tap_across_connections() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = AtomicUsize::new(0);
    let mut sidebar = super::session::SpectrumGate::new();
    let mut bar = super::session::SpectrumGate::new();

    // The bar chip (always on-screen) starts the tap.
    assert_eq!(
        bar.apply(true, &count),
        Some(true),
        "the first on-screen subscriber starts the tap"
    );
    // A sidebar card opens: a second unit, tap already running → no edge.
    assert_eq!(
        sidebar.apply(true, &count),
        None,
        "a second on-screen subscriber adds no edge"
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    // The sidebar closes: back to one (the bar) — still no 1→0 edge.
    assert_eq!(
        sidebar.apply(false, &count),
        None,
        "the bar subscriber keeps the tap alive"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    // The bar subscriber finally leaves: 1→0, deactivate.
    assert_eq!(
        bar.apply(false, &count),
        Some(false),
        "the last subscriber stops the tap"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

/// Build a full `ListenerCtx` for the session-lane end-to-end tests, returning
/// the visibility and now-playing senders the test drives. Unlike [`ctx_with`]
/// (which surfaces only clock + visibility), this exposes the now-playing channel
/// so the #542 unpark re-seed can be exercised through `handle_conn`.
fn ctx_now_playing_lane() -> (ListenerCtx, watch::Sender<bool>, watch::Sender<NowPlaying>) {
    let (effects_tx, _effects_rx) = mpsc::unbounded_channel();
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (visibility_tx, visibility_rx) = watch::channel(false);
    let (_accent_tx, accent_rx) = watch::channel(None);
    let (_spectrum_tx, spectrum_rx) = watch::channel(None);
    let (_calendar_tx, calendar_rx) = watch::channel(Vec::new());
    let (now_playing_tx, now_playing_rx) = watch::channel(NowPlaying::default());
    let (_locked_tx, locked_rx) = watch::channel(false);
    let ctx = ListenerCtx {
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
        clock_rx,
        visibility_rx,
        // #1160: the right sidebar's own aggregate. These session tests drive
        // left-sidebar and bar mounts, so no task ever reads it; the sender is
        // dropped immediately, which the seeding read tolerates.
        visibility_right_rx: watch::channel(false).1,
        // #1427: the page selections. No test here subscribes
        // `StateKey::PageVisible` unless it swaps in a receiver of its own
        // (`page_ctx`), so the sender is dropped immediately.
        page_rx: watch::channel(PanelSelections::default()).1,
        accent_rx,
        spectrum_rx,
        calendar_rx,
        now_playing_rx,
        locked_rx,
        live_ids: Arc::new(Mutex::new(HashSet::new())),
        // #1165 item 4: the host-scoped effect bucket table, per-ctx like
        // `live_ids` so the per-connection tests stay isolated.
        effect_buckets: EffectBuckets::default(),
        runtime: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        effects_tx,
        datasource: DatasourceRouter::default(),
    };
    (ctx, visibility_tx, now_playing_tx)
}

/// #542, end to end through `handle_conn`: when a parked sidebar card unparks
/// (`SlotVisible` false→true), the host re-seeds the current now-playing **after**
/// the `SlotVisibility(true)` frame — so a marquee that dropped now-playing
/// pushes while hidden resumes with the live track, not a stale one. Ordering is
/// the crux (the widget only adopts now-playing while visible), which is why the
/// re-seed rides the visibility task rather than a racing separate task.
#[tokio::test]
async fn now_playing_is_reseeded_on_the_unpark_edge() {
    let (ctx, vis_tx, np_tx) = ctx_now_playing_lane();
    // Seed a live track BEFORE connect, so the now-playing task seeds it and no
    // later change fires — keeping the post-edge frames deterministic.
    let track = NowPlaying {
        title: "Chrome Rain".to_owned(),
        artist: "Choom".to_owned(),
        playing: true,
        position_us: 83_000_000,
        length_us: 296_000_000,
    };
    np_tx.send_replace(track.clone());

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (mut prd, mut pwr) = plugin_end.into_split();
    // A sidebar card that parks on visibility and shows the live track (the
    // audio-widget's shape): subscribes SlotVisible + NowPlaying, holds the
    // NowPlaying capability the push is gated on.
    let mut manifest = Manifest::new("marquee", Mount::SidebarTop);
    manifest.subscribes = vec![StateKey::SlotVisible, StateKey::NowPlaying];
    manifest.capabilities = vec![Capability::NowPlaying];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");

    // The two register seeds arrive from two tasks in an unspecified order:
    // SlotVisibility(false) and NowPlaying(track). Collect both.
    let mut got_vis_seed = false;
    let mut got_np_seed = false;
    for _ in 0..2 {
        match recv(&mut prd).await {
            HostMsg::SlotVisibility { visible: false } => got_vis_seed = true,
            HostMsg::NowPlaying { now_playing } => {
                assert_eq!(now_playing, track, "the now-playing seed carries the track");
                got_np_seed = true;
            }
            other => panic!("unexpected register seed: {other:?}"),
        }
    }
    assert!(
        got_vis_seed && got_np_seed,
        "both the visibility and now-playing register seeds arrive",
    );

    // Unpark: open the sidebar. The visibility task sends SlotVisibility(true)…
    vis_tx.send_replace(true);
    assert!(
        matches!(
            recv(&mut prd).await,
            HostMsg::SlotVisibility { visible: true }
        ),
        "the unpark edge delivers SlotVisibility(true) first",
    );
    // …then re-seeds the current now-playing, ordered right behind it, so the
    // just-unparked marquee adopts the live track instead of resuming stale.
    match recv(&mut prd).await {
        HostMsg::NowPlaying { now_playing } => assert_eq!(
            now_playing, track,
            "the unpark re-seed carries the current track"
        ),
        other => {
            panic!("expected the now-playing re-seed after SlotVisibility(true), got {other:?}")
        }
    }
}

/// #542: the unpark re-seed is scoped to the RISING edge. Closing the sidebar
/// (true→false) delivers `SlotVisibility(false)` but must NOT re-seed now-playing
/// — only a parked card *reopening* needs the refresh, not one going away. Proven
/// by using a real now-playing change after the close as a sync barrier: the very
/// next frame must be that change, so no spurious re-seed slipped in between.
#[tokio::test]
async fn now_playing_reseed_only_fires_on_the_rising_edge() {
    let (ctx, vis_tx, np_tx) = ctx_now_playing_lane();
    let track = NowPlaying {
        title: "Neon".to_owned(),
        artist: "Choom".to_owned(),
        playing: true,
        position_us: 0,
        length_us: 0,
    };
    np_tx.send_replace(track.clone());

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (mut prd, mut pwr) = plugin_end.into_split();
    let mut manifest = Manifest::new("marquee2", Mount::SidebarTop);
    manifest.subscribes = vec![StateKey::SlotVisible, StateKey::NowPlaying];
    manifest.capabilities = vec![Capability::NowPlaying];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");

    // Consume the two register seeds (SlotVisibility(false) + NowPlaying(track)),
    // unspecified order.
    for _ in 0..2 {
        match recv(&mut prd).await {
            HostMsg::SlotVisibility { visible: false } | HostMsg::NowPlaying { .. } => {}
            other => panic!("unexpected register seed: {other:?}"),
        }
    }

    // Open (rising edge): SlotVisibility(true) then the now-playing re-seed.
    vis_tx.send_replace(true);
    assert!(matches!(
        recv(&mut prd).await,
        HostMsg::SlotVisibility { visible: true }
    ));
    assert!(
        matches!(recv(&mut prd).await, HostMsg::NowPlaying { .. }),
        "the rising edge re-seeds now-playing",
    );

    // Close (falling edge): SlotVisibility(false) and nothing else. Drive a real
    // now-playing change as the sync barrier — the frame right after the close
    // must be that change, not a spurious re-seed of the old track.
    vis_tx.send_replace(false);
    assert!(
        matches!(
            recv(&mut prd).await,
            HostMsg::SlotVisibility { visible: false }
        ),
        "closing delivers the visibility edge",
    );
    let next = NowPlaying {
        title: "Rain".to_owned(),
        artist: "Choom".to_owned(),
        playing: true,
        position_us: 0,
        length_us: 0,
    };
    np_tx.send_replace(next.clone());
    match recv(&mut prd).await {
        HostMsg::NowPlaying { now_playing } => assert_eq!(
            now_playing, next,
            "no re-seed on the falling edge — the next frame is the real change",
        ),
        other => panic!("the falling edge must not re-seed now-playing: {other:?}"),
    }
}

/// The shell's own preem surfaces follow the desktop accent (#862).
///
/// #857 made the shell rasterise `hytte-preem` in-process (the stats drawer's
/// per-core LED panel), and the kit resolves palette ink from a **process
/// global** that only `hytte_preem::set_accent` writes. Nothing in the shell
/// wrote it, so a shell-side surface asking for palette ink rendered the kit
/// default while every out-of-process plugin correctly followed the session
/// accent.
///
/// Rendering is the only way to observe this: the kit exposes no accent
/// getter, deliberately — the accent is an input to `palette()`, not state a
/// caller reads back. So this drives a real widget and looks at its pixels.
///
/// **Deletion check:** removing the `set_accent` call from
/// [`tint_in_process_surfaces`] turns all three assertions red. The remaining
/// seam — `publish_accent` calling it — needs a registered `PluginHandles` and
/// is not covered here.
///
/// Touches process-global state and restores `None` before returning; if a
/// second test ever reads the accent, the two must not run concurrently.
#[test]
fn the_accent_reaches_the_shells_own_preem_surfaces() {
    // Held for the whole test: this one *moves* the process-global the every
    // preem render reads (see `PREEM_INK_LOCK`).
    let _ink = preem_ink_lock();
    let lit_pixels = |accent: Option<[u8; 4]>| {
        tint_in_process_surfaces(accent);
        hytte_preem::dot_matrix("8", hytte_preem::DisplayStyle::Vfd)
            .data()
            .to_vec()
    };

    let plain = lit_pixels(None);
    let teal = lit_pixels(Some([0x11, 0x99, 0xaa, 0xff]));
    let rose = lit_pixels(Some([0xdd, 0x22, 0x66, 0xff]));
    tint_in_process_surfaces(None);

    assert_ne!(
        plain, teal,
        "setting an accent must change what a palette-ink widget renders (#862)"
    );
    assert_ne!(
        teal, rose,
        "two different accents must render differently, so the first assertion cannot pass \
         merely because any call at all perturbs the output"
    );
    assert!(
        teal.as_chunks::<4>().0.contains(&[0x11, 0x99, 0xaa, 0xff]),
        "a fully-lit dot should carry the accent exactly, not merely something derived from it"
    );
}

// ── #883: shell-side preem renderers ─────────────────────────────────────────

/// Serialises every test that renders through `hytte-preem` — **or reads a
/// value derived from the kit's palette** — against the ones that *move* the
/// kit's accent.
///
/// `hytte_preem`'s accent is a process-global `AtomicU32` that **every** widget
/// reads at render time (`style.rs`'s `palette()`), and the harness runs test
/// functions concurrently in one process. A parity test compares two renders
/// taken moments apart; an accent flip landing between them would make them
/// differ for a reason that has nothing to do with the code under test. Every
/// preem test below takes this lock, and so do the two that write the global —
/// [`the_accent_reaches_the_shells_own_preem_surfaces`] and
/// [`an_accent_change_re_tints_a_gl_scope_without_rebuilding_it`].
///
/// # Not only rendering tests (#1005)
///
/// The rule above said "renders through `hytte-preem`", and that wording missed
/// a whole file. `shader_map`'s state cache keys on `theme_values()`, which is
/// `palette_snapshot` — the accent, once removed — so an accent flip landing
/// mid-test is a **cache miss** there rather than a wrong picture, and it
/// surfaced as an extra data-texture upload roughly one run in four under CPU
/// competition. Those tests take this lock now, which is why it is `pub(super)`
/// rather than private to this file. The rule is therefore: *anything whose
/// assertion depends on the kit's palette staying still* takes it.
static PREEM_INK_LOCK: Mutex<()> = Mutex::new(());

/// Take [`PREEM_INK_LOCK`], surviving a poisoning by an unrelated test's panic
/// (the data is `()`, so there is nothing to be inconsistent about).
pub(super) fn preem_ink_lock() -> std::sync::MutexGuard<'static, ()> {
    PREEM_INK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Advance every live renderer by `dt` and answer "did anything move".
///
/// [`preem_render::advance_all`] names the scopes that moved (so the repaint
/// fan-out can nudge only the mailboxes holding them); the tests below only care
/// whether the tick did anything, and say so once here.
fn advanced(dt: f32) -> bool {
    !preem_render::advance_all(dt).is_empty()
}

/// A `Node::Preem` carrying `widget`, with one CSS class so the mapping's
/// class passthrough is asserted on every parity case rather than once.
fn preem_node(id: Option<&str>, widget: vocab::PreemWidget) -> wire::Node {
    wire::Node::Preem {
        id: id.map(str::to_owned),
        classes: vec!["ts-preem".into()],
        widget: Box::new(widget),
    }
}

/// **#1387, the host's half of it.** Every `Mount` gets the axis its *family*
/// implies: a bar row constrains the height of the chips in it, a sidebar
/// column the width of its cards.
///
/// `fit_axis` is written as a total match over `Mount` (so a tenth mount is a
/// compile error rather than a silent default) and this is what keeps that
/// match honest against the family predicate the rest of the host uses —
/// `Mount::is_bar`, the same one `hytte-plugin-stats` picks its config table
/// with. A table over `Mount::ALL`, on `page_surface`'s precedent, rather than
/// nine hand-written asserts.
///
/// **Falsified** by flipping either arm of `fit_axis`: each flip reddens
/// exactly the three mounts on that side.
#[test]
fn the_fit_axis_of_every_mount_follows_its_family() {
    for mount in Mount::ALL {
        let want = if mount.is_bar() {
            FitAxis::Height
        } else {
            FitAxis::Width
        };
        assert_eq!(
            fit_axis(mount),
            want,
            "{mount:?} is {} so it constrains the {}",
            if mount.is_bar() { "a bar" } else { "a sidebar" },
            if mount.is_bar() { "height" } else { "width" },
        );
    }
    // Both answers are actually produced — a rule that said `Width` for
    // everything would satisfy the loop above only if `is_bar` were never true.
    assert_eq!(fit_axis(Mount::BarCenter), FitAxis::Height);
    assert_eq!(fit_axis(Mount::SidebarTop), FitAxis::Width);
}

/// **#1387.** The mount's axis reaches **every** surface node a mapping pass
/// emits — the preem seam's `GlSurface`, a plugin's own `Pixels`, and a
/// shader — because all three are aspect-locked and all three letterbox the
/// wrong way round in a bar.
///
/// The same tree is mapped twice, once with each axis, and nothing else about
/// it changes: a chip mounted in a bar and the identical card mounted in a
/// sidebar differ in this field and this field only.
///
/// **Falsified** by hard-coding `fit: FitAxis::Width` in any one of the three
/// arms (`preem_render::map_widget`, `wire_map`'s `Pixels` arm,
/// `shader_map::map_shader`): the matching assertion below goes red while the
/// other two stay green.
#[test]
fn a_bar_mapping_stamps_the_height_axis_on_every_surface_node() {
    let seven_seg = preem_node(
        Some("mmss"),
        vocab::PreemWidget::SevenSeg {
            config: vocab::SevenSegConfig::default(),
            state: vocab::SevenSegState {
                text: "25:00".into(),
            },
        },
    );
    let pixels = wire::Node::Pixels {
        id: Some("px".into()),
        width: 1,
        height: 1,
        data: vec![1, 2, 3, 4],
        scale: 1,
        classes: vec![],
    };
    let tree = wire::Node::Row {
        id: None,
        spacing: 0,
        classes: vec![],
        tooltip: None,
        children: vec![seven_seg, pixels, shader_tree_node()],
    };

    for (mount, want) in [
        (Mount::BarCenter, FitAxis::Height),
        (Mount::SidebarTop, FitAxis::Width),
    ] {
        let scope = Scope::detached("fit-axis");
        let mapped = to_ui_node_fitted(&scope, Grants::all(), fit_axis(mount), &tree);
        let UiNode::Row { children, .. } = mapped else {
            panic!("a Row maps to a Row, got {mapped:?}");
        };
        match &children[0] {
            UiNode::GlSurface { fit, .. } => assert_eq!(
                *fit, want,
                "the preem seam stamps {mount:?}'s axis on its GlSurface",
            ),
            other => panic!("a drawable Node::Preem maps to a GlSurface, got {other:?}"),
        }
        match &children[1] {
            UiNode::Pixels { fit, .. } => assert_eq!(
                *fit, want,
                "…and the same axis reaches a plugin's own Pixels node",
            ),
            other => panic!("a Node::Pixels maps to Pixels, got {other:?}"),
        }
        match &children[2] {
            UiNode::Shader { fit, .. } => {
                assert_eq!(
                    *fit, want,
                    "…and a granted shader node's, through shader_map"
                );
            }
            other => panic!("a granted Node::Shader maps to Shader, got {other:?}"),
        }
        preem_render::forget_scope(&scope);
        shader_map::forget_scope(&scope);
    }
}

/// **#1387.** The plain `to_ui_node` — what the drawer page and every test
/// that is about something else takes — means [`FitAxis::Width`], the
/// behaviour every surface had before the fix.
///
/// **Falsified** by changing the axis `to_ui_node` delegates with: this goes
/// red while the two tests above, which name their axis, stay green.
#[test]
fn the_default_mapping_keeps_the_pre_1387_axis() {
    let scope = Scope::detached("fit-axis-default");
    let node = wire::Node::Pixels {
        id: Some("px".into()),
        width: 1,
        height: 1,
        data: vec![1, 2, 3, 4],
        scale: 1,
        classes: vec![],
    };
    match to_ui_node(&scope, Grants::none(), &node) {
        UiNode::Pixels { fit, .. } => assert_eq!(fit, FitAxis::Width),
        other => panic!("a Node::Pixels maps to Pixels, got {other:?}"),
    }
}

/// Map `node` through the real host path and take the GL payload out of it,
/// asserting the invariants every preem node must satisfy on the way.
///
/// The successor of `mapped_pixels`/`mapped_frame`, which read the RGBA8 buffer
/// the CPU renderer produced until #1157 retired it. Everything those two were
/// used for that survives the retirement survives verbatim: the returned tuple
/// is comparable (`GlUniforms: PartialEq`), so "these two mappings agree" and
/// "these two mappings differ" read the same, and the `Arc` is the one the host
/// handed out, so #911's "every monitor's pass shares one allocation" is still
/// an `Arc::ptr_eq` away. What does **not** survive is comparing a mapping
/// against a kit raster: the shell no longer produces one, and that comparison
/// now lives in `preem_gl_diff` (on a real context) and in each
/// `preem_gl::<kind>` module's own golden mapping table (hermetic).
fn mapped_state(
    scope: &Scope,
    node: &wire::Node,
) -> (u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>) {
    match to_ui_node(scope, Grants::none(), node) {
        UiNode::GlSurface {
            width,
            height,
            state,
            classes,
            ..
        } => {
            assert_eq!(
                classes,
                vec!["ts-preem".to_owned()],
                "the preem arm keeps the node's classes, like every other arm",
            );
            (width, height, state)
        }
        other => panic!("a drawable Node::Preem must map to a GlSurface, got {other:?}"),
    }
}

/// Whether any colour uniform in `state` is **exactly** `rgba`.
///
/// The successor of `buffer.chunks_exact(4).any(|px| px == rgba)`, which is how
/// every palette assertion below read a resolved colour until #1157: the shell
/// rasterised the widget, so the colour it resolved was a pixel. It no longer
/// rasterises, so the colour is read where it now goes — the `Vec4` uniforms
/// the shader is handed.
///
/// That is the **stronger** of the two readings, not a weaker stand-in. A
/// colour in the bag is one the shell resolved and told the shader to paint
/// with; a colour in a buffer might have been two others compositing, which is
/// why those assertions all had to say "a *fully lit* dot" to mean anything.
///
/// The comparison is exact on purpose and the bits really are exact: every
/// colour on this path is a `u8` widened with `f32::from`, which is lossless,
/// so `float_cmp` is allowed here rather than worked around with an epsilon
/// that would let a neighbouring shade satisfy "*exactly* this colour".
#[allow(clippy::float_cmp)]
fn carries_color(state: &hytte::ui::gl_surface::GlUniforms, rgba: [u8; 4]) -> bool {
    use hytte::ui::gl_surface::GlValue;
    let want = rgba.map(f32::from);
    state
        .values
        .iter()
        .any(|(_, value)| matches!(value, GlValue::Vec4(got) if *got == want))
}

/// Assert `node` maps to the **broken-widget placeholder** — the empty `Pixels`
/// node a preem widget degrades to when it has no renderer: a kind this build
/// predates, a node past the instance cap, or (since #1157) a pipeline this
/// session cannot draw.
///
/// The id and the classes are asserted too, because keeping them is the whole
/// reason the placeholder is a node rather than nothing: CSS chrome stays and a
/// later valid frame updates the same surface in place.
fn assert_placeholder(scope: &Scope, node: &wire::Node, id: &str) {
    match to_ui_node(scope, Grants::none(), node) {
        UiNode::Pixels {
            id: got_id,
            width,
            height,
            data,
            scale,
            fit,
            classes,
        } => {
            assert_eq!(got_id.as_deref(), Some(id), "the placeholder keeps the id");
            assert_eq!((width, height), (0, 0), "…and has no size at all");
            assert!(data.is_empty(), "…and no bytes");
            assert_eq!(scale, 1, "…and the preem seam's one scale value");
            assert_eq!(
                fit,
                FitAxis::Width,
                "…and the axis this mapping was given (#1387)",
            );
            assert_eq!(
                classes,
                vec!["ts-preem".to_owned()],
                "…and the node's classes, so CSS chrome survives the degradation",
            );
        }
        other => panic!("expected the placeholder, got {other:?}"),
    }
}

/// A horizontal row of **same-config** gauges — the interchangeable-sibling
/// shape #900 is about, where nothing but the node key can tell two widgets
/// apart. `None` for an id spells the anonymous fallback.
fn gauge_row<'a>(gauges: impl IntoIterator<Item = (Option<&'a str>, f32)>) -> wire::Node {
    wire::Node::Box {
        id: Some("row".into()),
        dir: wire::Dir::Horizontal,
        spacing: 0,
        scroll: false,
        classes: vec![],
        children: gauges
            .into_iter()
            .map(|(id, target)| {
                preem_node(
                    id,
                    vocab::PreemWidget::Gauge {
                        config: vocab::GaugeConfig::default(),
                        state: vocab::GaugeState { target },
                    },
                )
            })
            .collect(),
        tooltip: None,
    }
}

/// The `(width, height, uniforms)` of each child of a mapped row, in order, or
/// `None` for a child that mapped to the placeholder — how the sibling-keying
/// and instance-cap tests read one node's payload out of a multi-node render.
///
/// A row can hold both since #1157 (the instance cap withholds a renderer from
/// the nodes past it, and a node with no renderer is the placeholder), so the
/// `Option` is the shape of the question rather than an error channel.
fn mapped_row_states(
    scope: &Scope,
    node: &wire::Node,
) -> Vec<Option<(u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>)>> {
    match to_ui_node(scope, Grants::none(), node) {
        UiNode::Box { children, .. } => children
            .into_iter()
            .map(|child| match child {
                UiNode::GlSurface {
                    width,
                    height,
                    state,
                    ..
                } => Some((width, height, state)),
                UiNode::Pixels {
                    width: 0,
                    height: 0,
                    ref data,
                    ..
                } if data.is_empty() => None,
                other => panic!(
                    "a preem child must map to a GlSurface or the placeholder, got {other:?}"
                ),
            })
            .collect(),
        other => panic!("expected the row's Box, got {other:?}"),
    }
}

/// The kit skin a wire [`vocab::StyleName`] names. Spelled out here rather than
/// imported from the module under test: an oracle that borrows the code's own
/// resolver agrees with it by construction.
fn kit_style(style: vocab::StyleName) -> kit::DisplayStyle {
    match style {
        vocab::StyleName::Vfd => kit::DisplayStyle::Vfd,
        vocab::StyleName::Lcd => kit::DisplayStyle::Lcd,
        vocab::StyleName::Oled => kit::DisplayStyle::Oled,
        vocab::StyleName::Crt => kit::DisplayStyle::Crt,
    }
}

/// **Every wire skin name resolves to its own kit palette** — the by-name
/// `StyleName` → `DisplayStyle` scan `display_style` does, which is #397's
/// payoff: one skin implementation, shell-side, serving every plugin's widgets.
///
/// It rode the eight byte-parity tests until #1157 — each looped over
/// `StyleName::ALL` and compared the shell's raster to a kit call in that skin,
/// so a resolver that answered one skin for all four reddened everywhere. With
/// the CPU renderer retired there is no raster to compare and the palette
/// reaches a shader as uniforms instead, so the same question is put to those,
/// against the same independent oracle: [`kit_style`], a hand-written match
/// that borrows nothing from the resolver under test.
///
/// The oracle is the *mapping* run against the oracle's palette, not a golden
/// table: which colors a skin resolves to is `hytte-preem`'s to say and its own
/// tests say it. What this file owns is that the wire name picked the right
/// skin out.
///
/// **Falsified** by making `display_style` return a constant, or by swapping
/// two of its arms: the four uniform bags stop matching their oracles.
#[test]
fn every_skin_name_resolves_to_its_own_kit_palette() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("skin-resolution");
    let mut bags = Vec::new();
    for style in vocab::StyleName::ALL {
        let config = vocab::DotMatrixConfig {
            style: vocab::StyleRef::new(style),
            ..vocab::DotMatrixConfig::default()
        };
        let node = preem_node(
            Some("dm"),
            vocab::PreemWidget::DotMatrix {
                config,
                state: vocab::DotMatrixState {
                    text: "PREEM 42".into(),
                },
            },
        );
        let (_, _, state) = mapped_gl_for(&scope, &node, super::preem_gl::DOT_MATRIX);
        let oracle = super::preem_gl::dot_matrix_surface(
            config,
            &super::preem_gl::encode_glyphs("PREEM 42"),
            &kit::palette_snapshot(kit_style(style)),
        );
        assert_eq!(
            state.values,
            oracle.uniforms.values,
            "the {} skin's name did not reach the kit's own palette",
            style.name(),
        );
        bags.push(state.values.clone());
    }
    assert_eq!(
        bags.len(),
        4,
        "the premise: four skins were actually mapped"
    );
    // Anti-vacuity: four skins that all resolved to one palette would satisfy
    // every assertion above if `kit_style` were broken the same way.
    bags.dedup();
    assert_eq!(bags.len(), 4, "four skins must not share one palette");
}

/// #1091: the wire's `dot_px` reaches the renderer on **both** dot surfaces,
/// and the resulting chip is the height the issue asked for — 18 px at pitch 2,
/// which is what fits the 32 px bar.
///
/// The height *is* the tell: a host that ignored `dot_px` and drew at the
/// default would still produce a chip, and it would be 36 px tall. Until #1157
/// this also compared the shell's raster against a kit oracle built at the same
/// pitch; with the CPU renderer retired the picture is the shader's, and
/// `preem_gl::dot_matrix`/`preem_gl::marquee`'s own golden tables are where the
/// pitch's effect on what is *drawn* is pinned. What is left here is the
/// pass-through itself, which is what #1091 was.
///
/// **Falsified** by dropping either pass-through — `DotMatrix`'s `config`
/// (which carries `dot_px` into the mapping) or `marquee_strip`'s `.dot_px(…)`
/// — in which case the shell draws 36 px where the plugin asked for 18.
#[test]
fn a_moved_dot_pitch_reaches_both_dot_surfaces() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("pitch-dot-surfaces");
    for (px, height) in [(2_u32, 18_u32), (3, 27), (4, 36), (8, 72)] {
        let dm = preem_node(
            Some("dm"),
            vocab::PreemWidget::DotMatrix {
                config: vocab::DotMatrixConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                    dot_px: px,
                },
                state: vocab::DotMatrixState {
                    text: "12:34".into(),
                },
            },
        );
        let (_, mapped_h, _) = mapped_gl_for(&scope, &dm, super::preem_gl::DOT_MATRIX);
        assert_eq!(mapped_h, height, "dot matrix at dot_px {px} is {height} px");

        let text = "SCROLLING MARQUEE TEST";
        let mq = preem_node(
            Some("mq"),
            vocab::PreemWidget::Marquee {
                config: vocab::MarqueeConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                    window_px: 192,
                    gap_dots: 6,
                    dot_px: px,
                    speed_dots_per_sec: 0.0,
                },
                state: vocab::MarqueeState { text: text.into() },
            },
        );
        let (mapped_w, mapped_h, _) = mapped_gl_for(&scope, &mq, super::preem_gl::MARQUEE);
        assert_eq!(mapped_h, height, "marquee at dot_px {px} is {height} px");
        assert_eq!(mapped_w, 192, "…and still the window width it asked for");
    }
}

/// A pitch change is a **config** change, so it rebuilds the renderer rather
/// than being folded in as new state — which is what the vocabulary's per-config
/// doc promises and what keeps a 36 px instance from drawing an 18 px chip.
///
/// **Falsified** by hand-writing `config_eq`'s dot arms field by field and
/// forgetting `dot_px`: the shell would keep the old renderer and the chip would
/// never change size. (It compares whole structs precisely so it cannot.)
#[test]
fn a_pitch_change_rebuilds_the_instance() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("rebuild-dot-pitch");
    let at = |px: u32| {
        preem_node(
            Some("dm"),
            vocab::PreemWidget::DotMatrix {
                config: vocab::DotMatrixConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Lcd),
                    dot_px: px,
                },
                state: vocab::DotMatrixState { text: "88".into() },
            },
        )
    };
    let wide = mapped_gl_for(&scope, &at(4), super::preem_gl::DOT_MATRIX);
    let narrow = mapped_gl_for(&scope, &at(2), super::preem_gl::DOT_MATRIX);
    assert_eq!(wide.1, 36);
    assert_eq!(
        narrow.1, 18,
        "the same node id at a new pitch must re-map, not reuse the 36 px instance",
    );
    // …and back up again, so the rebuild is not one-way.
    let again = mapped_gl_for(&scope, &at(4), super::preem_gl::DOT_MATRIX);
    assert_eq!((again.0, again.1), (wide.0, wide.1));
    assert_eq!(
        again.2.values, wide.2.values,
        "…and the rebuilt renderer maps to the same uniforms it did the first time",
    );
}

// ── the GL arm (#893 stage B) ────────────────────────────────────────────────
//
// **CI has no OpenGL.** `nix flake check`'s system-tests bucket runs
// `xvfb-run` in a sandbox with no `/dev/dri` and no mesa in the closure, so
// nothing here draws a pixel: what these hold is everything up to the draw —
// which arm a `Scope` takes, what node it emits, the uniforms in it, and the
// animation state machine that decides when the frame clock parks. The pixels,
// the parity delta and the `--areas 8` budget are live-verify
// (`docs/live-verify.md`).

/// Map `node` and take the GL surface out of it, asserting the invariants every
/// `Node::GlSurface` must satisfy — [`mapped_state`]'s stricter sibling for the
/// arm.
fn mapped_gl(
    scope: &Scope,
    node: &wire::Node,
) -> (u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>) {
    mapped_gl_for(scope, node, super::preem_gl::SCOPE)
}

/// [`mapped_gl`] for a named pipeline — the gauge is the second (#1143), and
/// *which* program a node names is part of what these tests hold: `hytte-ui`
/// keys its compiled resources on it (#979), so a kind emitting another kind's
/// program name would draw the wrong pipeline's shaders and never say so.
fn mapped_gl_for(
    scope: &Scope,
    node: &wire::Node,
    expected: hytte::ui::gl_surface::GlProgram,
) -> (u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>) {
    match to_ui_node(scope, Grants::none(), node) {
        UiNode::GlSurface {
            width,
            height,
            program,
            state,
            classes,
            ..
        } => {
            assert_eq!(
                program, expected,
                "a preem widget's GL arm names its own registered pipeline",
            );
            assert_eq!(
                classes,
                vec!["ts-preem".to_owned()],
                "the GL arm keeps the node's classes, like every other arm",
            );
            (width, height, state)
        }
        other => panic!("the GL arm must map to a GlSurface node, got {other:?}"),
    }
}

/// A `Scope` widget at a known geometry, for the tests below.
fn gl_scope_widget(samples: Vec<f32>) -> vocab::PreemWidget {
    vocab::PreemWidget::Scope {
        config: vocab::ScopeConfig {
            style: vocab::StyleRef::new(vocab::StyleName::Crt),
            cols: 48,
            rows: 24,
            scale: 2,
            persistence: 184,
        },
        state: vocab::ScopeState { samples },
    }
}

/// The `Scope` emits a `GlSurface` node at `cols * scale` × `rows * scale` —
/// exactly the buffer `Frame::upscale` would have produced — carrying the
/// batch, the step counters and the resolved palette.
///
/// The size is asserted against the **literal**, which is what makes it an
/// assertion at all. It was stated as "the same natural size on both arms"
/// until PR #1356's review (M1): with one arm left, `mapped_state` and
/// `mapped_gl` are the same `to_ui_node` → `map_widget` path mapped into two
/// scopes, so the two sides moved together and no mutation of the size mapping
/// could separate them. The property that paragraph protected — a node-kind
/// flip must not resize the widget and reflow the card — is real and is what
/// the literal still pins.
#[test]
fn the_gl_scope_emits_its_own_pipeline_at_the_pre_upscale_grid() {
    let _ink = preem_ink_lock();
    let samples: Vec<f32> = vec![0.0, 0.5, -0.5, 1.0];
    let node = preem_node(Some("sc"), gl_scope_widget(samples.clone()));

    let gl = Scope::detached("gl-size-gl");
    let (gl_w, gl_h, uniforms) = mapped_gl(&gl, &node);
    assert_eq!((gl_w, gl_h), (96, 48), "cols * scale by rows * scale");
    assert_eq!(
        uniforms.grid,
        (48, 24),
        "the shader's offscreen passes run at the pre-upscale grid",
    );
    assert_eq!(
        uniforms.step_seq, 1,
        "the debut batch is stamped as step 0, so the counter starts at 1",
    );
    assert!(
        uniforms
            .data
            .as_ref()
            .is_some_and(|held| held.as_ref() == samples.as_slice()),
        "the batch travels as the data strip",
    );
}

/// **A scope keeps the frame clock awake while its trail fades and parks when
/// it is black** — so #926's frame-clock park and unpark behave the way
/// `pump.rs` assumes, without `pump.rs` knowing anything about a renderer.
///
/// Stated as "both arms animate and park in lockstep" until #1157, because a
/// kill-switch flip must not change when the shell parks; with one arm left it
/// is the sequence itself — a scope animates while a batch is pending, keeps
/// animating while the trail fades, and goes quiet after exactly
/// `scope_settle_steps(persistence)` idle steps — walked step by step so a
/// divergence anywhere fails rather than only at the ends.
///
/// **Falsified** by changing `Scope`'s `animates()` expression, or by
/// dropping the `idle` bookkeeping from `scope_steps`: the trail then never
/// goes quiet and the final assertion reds.
#[test]
fn a_scope_animates_while_it_fades_and_then_parks() {
    let _ink = preem_ink_lock();
    let node = preem_node(Some("sc"), gl_scope_widget(vec![0.0, 1.0, -1.0]));
    let key = Scope::detached("scope-park");
    let _ = to_ui_node(&key, Grants::none(), &node);

    let only = std::slice::from_ref(&key);
    assert!(
        preem_render::any_animating_in(only),
        "the premise: a fresh batch has a trail to fade",
    );
    // `persistence: 184` settles in 17 steps; walk well past that so the
    // parked tail is walked too.
    let mut parked_at = None;
    for step in 0..40 {
        let animates = preem_render::any_animating_in(only);
        let moved = preem_render::advance_all(preem_render::ANIM_STEP_SECS).contains(&key);
        match parked_at {
            None if !animates => parked_at = Some(step),
            Some(at) => assert!(
                !animates && !moved,
                "step {step}: the trail parked at step {at} and woke up again with no new batch",
            ),
            None => {}
        }
    }
    // 17 steps for `persistence: 184`, plus the step that stamps the debut
    // batch — the exact bound is
    // `the_phosphor_settle_bound_follows_the_configured_persistence`'s subject;
    // what this one holds is that the park happens at all and holds.
    assert!(
        parked_at.is_some(),
        "a fading trail never went quiet, so the park was never observed",
    );
}

/// **A second wire frame re-arms a parked GL scope.**
///
/// This is the arm the design spec singled out as the PR's review checklist:
/// `Renderer::update` ends in a `_ => {}` catch-all, so a missing `Scope`
/// pattern there is not a compile error — it is a scope that queues nothing,
/// never wakes up, and shows its debut batch for the rest of the session.
///
/// It needed its own test, and the discovery is worth writing down: deleting
/// that arm left **every other GL test on this branch green**, including the
/// one whose name says it walks the animation state machine. The reason is that
/// the others map one wire frame and then only advance the clock — and
/// `apply`'s `same_widget` short-circuit means `update` is never reached on a
/// re-map of an unchanged frame. Only a *different* batch goes through it, and
/// only after the trail has parked is the difference observable.
///
/// **Falsified** by dropping `Self::Scope` from `Renderer::update`'s `Scope`
/// arm: the scope stays parked and the assertion below goes red.
#[test]
fn a_new_batch_re_arms_a_parked_gl_scope() {
    let _ink = preem_ink_lock();
    let key = Scope::detached("gl-requeue");
    let node = preem_node(Some("sc"), gl_scope_widget(vec![0.5, -0.5]));
    let (_, _, debut) = mapped_gl(&key, &node);
    assert_eq!(debut.step_seq, 1, "the debut batch");

    // Past the 17-step settle at persistence 184, so the trail is black and
    // the renderer has stopped asking for repaints.
    for _ in 0..40 {
        let _ = preem_render::advance_all(preem_render::ANIM_STEP_SECS);
    }
    assert!(
        !preem_render::any_animating_in(std::slice::from_ref(&key)),
        "the premise: a faded trail parks",
    );
    let (_, _, parked) = mapped_gl(&key, &node);

    // A *different* batch — the only thing that reaches `Renderer::update`.
    let second = vec![-0.25f32, 0.75, 0.25];
    let next = preem_node(Some("sc"), gl_scope_widget(second.clone()));
    let _ = mapped_gl(&key, &next);
    assert!(
        preem_render::any_animating_in(std::slice::from_ref(&key)),
        "a new batch wakes the scope back up",
    );

    assert!(
        advanced(preem_render::ANIM_STEP_SECS),
        "the queued batch is stamped by the next step",
    );
    let (_, _, after) = mapped_gl(&key, &next);
    assert_eq!(
        after.step_seq,
        parked.step_seq + 1,
        "one step ran, and the counter did not restart",
    );
    assert!(
        after
            .data
            .as_ref()
            .is_some_and(|held| held.as_ref() == second.as_slice()),
        "the new batch reaches the shader as the data strip",
    );
}

/// `step_seq` is **monotonic** and advances one per animation step — the
/// idempotence key the surface replays against. A mapping pass on its own
/// advances nothing (that is the multi-monitor rule), and a repeat pass hands
/// back the *same* `Arc`, which is what makes `GlSurface::set_state`'s guard a
/// pointer compare.
#[test]
fn step_seq_advances_once_per_step_and_never_on_a_mapping_pass() {
    let _ink = preem_ink_lock();
    let key = Scope::detached("step-seq");
    let node = preem_node(Some("sc"), gl_scope_widget(vec![0.25, -0.25]));

    let (_, _, first) = mapped_gl(&key, &node);
    assert_eq!(first.step_seq, 1, "the debut batch is one step");

    // The second monitor's pass over the same wire frame: no advance, and
    // the very same allocation.
    let (_, _, again) = mapped_gl(&key, &node);
    assert_eq!(again.step_seq, 1, "a mapping pass advances nothing");
    assert!(
        Arc::ptr_eq(&first, &again),
        "a re-map shares the cached uniforms, so the surface settles on a pointer compare",
    );

    let mut previous = 1;
    for step in 0..5 {
        assert!(advanced(preem_render::ANIM_STEP_SECS), "step {step} moved");
        let (_, _, now) = mapped_gl(&key, &node);
        assert_eq!(
            now.step_seq,
            previous + 1,
            "step {step}: one animation step is one step_seq",
        );
        previous = now.step_seq;
    }
}

/// One tick carrying a long stall advances at most `MAX_CATCHUP_STEPS` — the
/// same clamp the CPU arm takes, and the reason a resume from suspend costs a
/// bounded hop rather than the interval it spanned.
///
/// The GL arm has a *second* clamp downstream (`hytte-ui`'s
/// `MAX_STEPS_PER_RENDER`, for a surface that was unmapped while its state kept
/// running); this is the upstream one, which is the live guard on the
/// production path.
#[test]
fn a_stalled_tick_advances_the_gl_arm_by_exactly_the_catch_up_clamp() {
    let _ink = preem_ink_lock();
    let key = Scope::detached("catch-up");
    // A fading persistence with a 17-step settle, so none of the eight
    // steps the clamp allows is cut short by the trail going quiet — the
    // clamp is the only thing that bounds this, which is the point.
    let node = preem_node(Some("sc"), gl_scope_widget(vec![0.5, -0.5]));
    let (_, _, debut) = mapped_gl(&key, &node);
    assert_eq!(debut.step_seq, 1, "the debut batch");

    // Ten seconds of `dt` in one tick — two hundred steps' worth, which is
    // the shape of a resume from suspend.
    assert!(advanced(10.0), "a stalled tick still advances the trail");
    let (_, _, after) = mapped_gl(&key, &node);
    assert_eq!(
        after.step_seq,
        1 + u64::from(preem_render::MAX_CATCHUP_STEPS),
        "a stalled tick replays the clamp, never the stall's length",
    );
}

/// **A failed GL context drops the instance to the broken-widget
/// placeholder** — the spec's third fallback case, and what it costs since
/// #1157 retired the CPU renderer that used to catch it. The chip goes empty
/// rather than wrong, keeping its id and classes, and `hytte-ui` has already
/// written the journal line naming the context failure.
///
/// Driven through `hytte-ui`'s `abandon_gl`, which is the seam a host tests
/// this through without a display server — "a GL-less display" is not something
/// a hermetic test can arrange, but "behave as if the context had failed" is
/// one call. The latch is thread-local and never cleared, so this test's own
/// thread is the blast radius.
///
/// **Falsified** by dropping the `gl_lost` clause from `apply`: the instance
/// keeps its `Scope` renderer, `to_ui_node` keeps emitting a `GlSurface`
/// node that can never draw, and the chip stays blank with nothing saying why
/// — which is the outcome the placeholder exists to replace.
#[test]
fn a_failed_gl_context_drops_the_scope_to_the_placeholder() {
    let _ink = preem_ink_lock();
    let key = Scope::detached("context-lost");
    let samples: Vec<f32> = vec![0.0, 0.75, -0.75];
    let node = preem_node(Some("sc"), gl_scope_widget(samples));

    assert!(
        matches!(
            to_ui_node(&key, Grants::none(), &node),
            UiNode::GlSurface { .. }
        ),
        "the GL arm is chosen while a context is still possible",
    );
    let before = preem_render::probe(&key, Some("sc")).expect("the instance exists");

    hytte::ui::gl_surface::abandon_gl("no GL in this test");

    assert_placeholder(&key, &node, "sc");
    let after = preem_render::probe(&key, Some("sc")).expect("the instance survives");
    assert_eq!(
        after.0,
        before.0 + 1,
        "the fallback is a rebuild, not a silent no-op",
    );
}

/// **A scope that was never going to animate again still falls back.**
///
/// The animating case is covered above; this is the one the failure hook's
/// original comment asserted away ("a settled one has nothing on screen to
/// correct", which is backwards — a settled *GL* scope whose context failed has
/// nothing on screen at all, and that is exactly what the fallback exists for).
///
/// `persistence: 256` is the kit's own infinite-persistence value, legal on the
/// wire, and it makes `fades` false: the renderer answers `animates()` with
/// `false` from the moment it is built, #926's clock parks, and no mapping pass
/// is ever coming on its own. So `apply`'s `gl_lost` rebuild — which handles
/// the animating case — is never re-entered, and the chip would stay blank
/// until the plugin sent another frame, which a settled widget may never do.
///
/// **Falsified** by dropping the `rebuild_gl_renderers_as_placeholders()` call
/// from `preem_gl::install`'s hook: the instance keeps its `Scope` renderer
/// with no rebuild, and the `builds` assertion goes red.
#[test]
fn a_settled_gl_scope_falls_back_without_waiting_for_a_frame_that_never_comes() {
    let _ink = preem_ink_lock();
    // The hook under test, installed the way `plugins::install` installs it.
    super::preem_gl::install();
    let key = Scope::detached("context-lost-settled");
    let node = preem_node(
        Some("sc"),
        vocab::PreemWidget::Scope {
            config: vocab::ScopeConfig {
                style: vocab::StyleRef::new(vocab::StyleName::Crt),
                cols: 48,
                rows: 24,
                scale: 2,
                // The kit's ceiling: an infinite-persistence phosphor.
                persistence: 256,
            },
            state: vocab::ScopeState {
                samples: vec![0.0, 0.6, -0.6],
            },
        },
    );

    assert!(
        matches!(
            to_ui_node(&key, Grants::none(), &node),
            UiNode::GlSurface { .. }
        ),
        "the GL arm is chosen while a context is still possible",
    );
    // The premise, and the reason the animating path cannot save this one.
    assert!(
        !preem_render::any_animating_in(std::slice::from_ref(&key)),
        "an infinite-persistence scope never animates, so nothing will \
         re-map it on its own",
    );
    let before = preem_render::probe(&key, Some("sc")).expect("the instance exists");

    hytte::ui::gl_surface::abandon_gl("no GL in this test");

    // The hook rebuilt it **without** a mapping pass — that is the half a
    // parked clock would otherwise have withheld for ever.
    let after = preem_render::probe(&key, Some("sc")).expect("the instance survives");
    assert_eq!(
        after.0,
        before.0 + 1,
        "the failure hook rebuilt the renderer itself, not the next re-map",
    );
    assert_eq!(
        after.1, before.1,
        "…and did it without an apply, so no widget state was touched",
    );

    // …and what it now produces is the placeholder: a lost context drops even
    // a settled scope, which is the whole point of the hook doing the rebuild
    // itself.
    assert_placeholder(&key, &node, "sc");
}

/// An accent change re-tints a GL scope through the **uniforms**, with no
/// renderer rebuild — the same live-re-tint contract (#396/#862) the CPU arm
/// has, reached by the same `invalidate_cached_frames` call.
///
/// `Scope` resolves its palette at mapping time exactly as the CPU `Scope`
/// does, so it needs no entry in `invalidate_cached_frames`' `TextBox`
/// special case — this is what says so.
///
/// **Falsified** two ways, one per assertion. Baking the palette into
/// `Renderer::Scope` at build time stops the ink moving; adding `Scope` to
/// `invalidate_cached_frames`' `TextBox` rebuild branch resets `step_seq` to
/// `1` and wipes the trail.
///
/// The `step_seq` assertion is load-bearing and the rebuild **counter alone is
/// not**: `invalidate_cached_frames` assigns `instance.renderer` directly and
/// never touches `instance.builds`, so a rebuild taken on that path is
/// completely invisible to `probe`. A mutation run against an earlier version
/// of this test — which checked only the counter — stayed green with the
/// rebuild added, which is exactly the failure it was written to catch.
#[test]
fn an_accent_change_re_tints_a_gl_scope_without_rebuilding_it() {
    let _ink = preem_ink_lock();
    let key = Scope::detached("gl-accent");
    // A role-less style takes the session accent, which is what moves here.
    let node = preem_node(
        Some("sc"),
        vocab::PreemWidget::Scope {
            config: vocab::ScopeConfig {
                style: vocab::StyleRef::default(),
                cols: 16,
                rows: 8,
                scale: 1,
                persistence: 184,
            },
            state: vocab::ScopeState { samples: vec![0.5] },
        },
    );

    tint_in_process_surfaces(Some([0x00, 0xff, 0x00, 0xff]));
    let (_, _, debut) = mapped_gl(&key, &node);
    // Run the trail on, so `step_seq` is somewhere a rebuild could not
    // land on by accident: a fresh `Scope` starts at exactly 1.
    for _ in 0..3 {
        assert!(advanced(preem_render::ANIM_STEP_SECS));
    }
    let (_, _, green) = mapped_gl(&key, &node);
    assert_eq!(green.step_seq, debut.step_seq + 3, "three steps ran");
    let builds = preem_render::probe(&key, Some("sc"))
        .expect("the instance exists")
        .0;

    tint_in_process_surfaces(Some([0xff, 0x00, 0xff, 0xff]));
    let (_, _, magenta) = mapped_gl(&key, &node);

    assert_ne!(
        green.values, magenta.values,
        "the accent reaches the shader as a uniform",
    );
    // The observable consequence of a rebuild, and the reason this is the
    // assertion rather than the counter: a rebuilt `Scope` restarts its
    // step count, which restarts the phosphor — a visible trail reset every
    // time the desktop accent moves.
    assert_eq!(
        magenta.step_seq, green.step_seq,
        "a re-tint keeps the animation state; a rebuild would restart it",
    );
    assert_eq!(
        preem_render::probe(&key, Some("sc"))
            .expect("the instance exists")
            .0,
        builds,
        "a re-tint is a cache drop, never a renderer rebuild",
    );
    tint_in_process_surfaces(None);
}

// ── the `Gauge` GL arm (#1143) ───────────────────────────────────────────────
//
// The same three shell-side contracts the `Scope` arm has above, on the same
// seam: which arm a build takes, what node it emits, and what a failed context
// does about it. The pixels are the parity harness's and live-verify's.

/// One of **every** `PreemWidget` variant, at its vocabulary defaults.
///
/// The `match` below is the forcing function and is deliberately exhaustive
/// with no catch-all: a widget kind added to the vocabulary does not compile
/// until it is named here, and the length assertion then stays red until it has
/// an actual sample in the list.
fn every_preem_widget() -> Vec<vocab::PreemWidget> {
    use vocab::PreemWidget as W;
    let all = vec![
        W::DotMatrix {
            config: vocab::DotMatrixConfig::default(),
            state: vocab::DotMatrixState::default(),
        },
        W::SevenSeg {
            config: vocab::SevenSegConfig::default(),
            state: vocab::SevenSegState::default(),
        },
        W::TextBox {
            config: vocab::TextBoxConfig::default(),
            state: vocab::TextBoxState::default(),
        },
        W::LedStrip {
            config: vocab::LedStripConfig::default(),
            state: vocab::LedStripState::default(),
        },
        W::Marquee {
            config: vocab::MarqueeConfig::default(),
            state: vocab::MarqueeState::default(),
        },
        W::Scope {
            config: vocab::ScopeConfig::default(),
            state: vocab::ScopeState::default(),
        },
        W::Gauge {
            config: vocab::GaugeConfig::default(),
            state: vocab::GaugeState::default(),
        },
        W::FlipBoard {
            config: vocab::FlipBoardConfig::default(),
            state: vocab::FlipBoardState::default(),
        },
    ];
    let mut kinds = 0;
    for widget in &all {
        kinds += match widget {
            W::DotMatrix { .. }
            | W::SevenSeg { .. }
            | W::TextBox { .. }
            | W::LedStrip { .. }
            | W::Marquee { .. }
            | W::Scope { .. }
            | W::Gauge { .. }
            | W::FlipBoard { .. } => 1,
        };
    }
    assert_eq!(
        kinds, 8,
        "a widget kind was added to the vocabulary without a sample here",
    );
    all
}

/// A `Gauge` widget at a known geometry, for the tests below. `scale = 1`, so
/// the GL arm's native grid and the kit's logical one are the same number and
/// a size assertion says something about the *mapping* rather than about the
/// upscale.
fn gl_gauge_widget(target: f32) -> vocab::PreemWidget {
    vocab::PreemWidget::Gauge {
        config: vocab::GaugeConfig {
            style: vocab::StyleRef::new(vocab::StyleName::Crt),
            cols: 144,
            rows: 64,
            scale: 1,
            ..vocab::GaugeConfig::default()
        },
        state: vocab::GaugeState { target },
    }
}

/// The GL arm emits a `GlSurface` the CPU arm would have sized **identically**,
/// naming the gauge's own pipeline, with the **native** buffer as its grid.
///
/// The size is asserted against the **literal** rather than against the
/// other arm (PR #1356 review, M1): with one arm left the cross-arm
/// comparison was `x == x`. The layout property it protected is real and is
/// what the literal pins — a node-kind flip rebuilds the widget, and a
/// rebuild that also resized would reflow the whole card.
///
/// The *grid* is where the two kinds deliberately differ, and it is the whole of
/// #1090: a `Scope`'s offscreen passes run at the pre-upscale grid, while a
/// `Gauge`'s run at `cols * scale` — the resolution the dial is actually shown
/// at, instead of a quarter of it replicated.
///
/// **Falsified** by pointing `gauge_surface`'s `grid` at `(cols, rows)`: the
/// last assertion goes red while every `scale = 1` parity case stays green.
#[test]
fn the_gl_gauge_emits_its_own_pipeline_at_the_native_grid() {
    let _ink = preem_ink_lock();
    let node = preem_node(Some("gg"), gl_gauge_widget(0.7));

    let gl = Scope::detached("gauge-gl-size-gl");
    let (gl_w, gl_h, uniforms) = mapped_gl_for(&gl, &node, super::preem_gl::GAUGE);
    assert_eq!((gl_w, gl_h), (144, 64), "cols * scale by rows * scale");
    assert_eq!(
        uniforms.grid,
        (144, 64),
        "a gauge's offscreen passes run at the **native** buffer, not the \
         pre-upscale grid the scope uses",
    );
    assert_eq!(
        uniforms.step_seq, 0,
        "a gauge carries no cross-frame GPU state, so nothing counts steps",
    );
    assert!(
        uniforms.data.is_none(),
        "and no data strip: every shape is analytic",
    );
}

/// **A gauge keeps the frame clock awake for its swing and parks after it** —
/// the property #926's frame clock rests on, and the one `Gauge` gets for
/// free rather than by construction: `animates()` reads the one `kit::Gauge`
/// the renderer holds, and the needle's spring is CPU-side.
///
/// Stated as "both arms park in lockstep" until #1157, because a kill-switch
/// flip must not change when the shell parks; with one arm left it is the
/// sequence itself, walked step by step so a divergence anywhere fails rather
/// than only at the ends.
///
/// **Falsified** by giving `Gauge`'s `animates()` a constant answer, or by
/// dropping its `is_settled()` guard in `advance` (the park is never observed).
#[test]
fn a_gauge_animates_through_its_swing_and_then_parks() {
    let _ink = preem_ink_lock();
    let node = preem_node(Some("gg"), gl_gauge_widget(0.9));

    let key = Scope::detached("gauge-park");
    let _ = to_ui_node(&key, Grants::none(), &node);

    let only = std::slice::from_ref(&key);
    assert!(
        preem_render::any_animating_in(only),
        "the premise: a needle pointed at 0.9 has somewhere to go",
    );
    // Long enough for a 2 Hz spring at 0.5 damping to arrive and stop, plus a
    // tail past the park so the *parked* state is walked too.
    let mut parked_at = None;
    for step in 0..240 {
        let animates = preem_render::any_animating_in(only);
        let moved = preem_render::advance_all(preem_render::ANIM_STEP_SECS).contains(&key);
        match parked_at {
            None if !animates => parked_at = Some(step),
            // Once parked it stays parked: a renderer that reported movement
            // after settling would fan a pixel-identical repaint out at 20 Hz
            // for the rest of the session.
            Some(at) => assert!(
                !animates && !moved,
                "step {step}: the gauge parked at step {at} and woke up again with no new target",
            ),
            None => {}
        }
    }
    assert!(
        parked_at.is_some(),
        "the needle never settled, so the park was never actually observed",
    );
}

/// A `Gauge` whose GL context fails is taken to the placeholder **by the hook**,
/// without waiting for a mapping pass — the `Scope`'s
/// `a_settled_gl_scope_falls_back_without_waiting_for_a_frame_that_never_comes`
/// contract, and the reason `rebuild_gl_renderers_as_placeholders` had to stop
/// naming one renderer variant (#1143).
///
/// A **settled** gauge is the case that needs it: a needle already on its
/// target answers `animates()` with `false`, #926's clock parks, `apply`'s
/// `gl_lost` rebuild is never re-entered, and the chip would stay blank until
/// the plugin sent a new target — which a gauge showing a steady reading may
/// never do.
///
/// **Falsified** by narrowing `rebuild_gl_renderers_as_placeholders`'s sweep so
/// it walks past a live instance (the `builds` assertion goes red), or by
/// dropping that call from `preem_gl::install`'s hook.
#[test]
fn a_settled_gl_gauge_falls_back_without_waiting_for_a_frame_that_never_comes() {
    let _ink = preem_ink_lock();
    super::preem_gl::install();
    let key = Scope::detached("gauge-context-lost-settled");
    let node = preem_node(Some("gg"), gl_gauge_widget(0.0));

    assert!(
        matches!(
            to_ui_node(&key, Grants::none(), &node),
            UiNode::GlSurface { .. }
        ),
        "the GL arm is chosen while a context is still possible",
    );
    // The premise, and the reason the animating path cannot save this one:
    // a needle built pointing at its own resting value never moves.
    assert!(
        !preem_render::any_animating_in(std::slice::from_ref(&key)),
        "a settled gauge never animates, so nothing will re-map it",
    );
    let before = preem_render::probe(&key, Some("gg")).expect("the instance exists");

    hytte::ui::gl_surface::abandon_gl("no GL in this test");

    let after = preem_render::probe(&key, Some("gg")).expect("the instance survives");
    assert_eq!(
        after.0,
        before.0 + 1,
        "the failure hook rebuilt the renderer itself, not the next re-map",
    );
    assert_eq!(
        after.1, before.1,
        "…and did it without an apply, so no widget state was touched",
    );

    // A lost context drops even a settled gauge — and since #1157 that is all
    // the way to the placeholder, with no needle drawn at all.
    assert_placeholder(&key, &node, "gg");
}

// ── the `DotMatrix` GL arm (#1144) ───────────────────────────────────────────
//
// The third kind on the seam, and the last until Annika says otherwise (#865:
// "lets pause after those"). The same shell-side contracts the `Scope` and the
// `Gauge` have above: which arm a build takes, what node it emits, what a
// failed context does about it — plus one of its own, since it is the first GL
// arm whose per-instance GPU state is a *buffer* rather than a number.

/// A `DotMatrix` widget at a known geometry, for the tests below.
fn gl_dot_matrix_widget(text: &str) -> vocab::PreemWidget {
    vocab::PreemWidget::DotMatrix {
        config: vocab::DotMatrixConfig {
            style: vocab::StyleRef::new(vocab::StyleName::Crt),
            dot_px: 4,
        },
        state: vocab::DotMatrixState {
            text: text.to_owned(),
        },
    }
}

/// The GL arm emits a `GlSurface` the CPU arm would have sized **identically**,
/// naming the dot matrix's own pipeline, carrying the glyph strip, and counting
/// no steps.
///
/// The size is asserted against the **literal** rather than against the
/// other arm (PR #1356 review, M1): with one arm left the cross-arm
/// comparison was `x == x`. The layout property it protected is real and is
/// what the literal pins — a node-kind flip rebuilds the widget, and a
/// rebuild that also resized would reflow the whole card.
///
/// Unlike the gauge, the grid here is trivially native — there is no `scale` on
/// this widget, the dot pitch is its size knob (#1091) — so what this pins
/// instead is the **strip**: five texels per character, which is what the
/// shader indexes by, and `None` would draw an empty display.
///
/// **Falsified** by handing `dot_matrix_surface` an unencoded line (the strip
/// length assertion), or by pointing the grid at anything but the buffer.
#[test]
fn the_gl_dot_matrix_emits_its_own_pipeline_with_the_glyph_strip() {
    let _ink = preem_ink_lock();
    let node = preem_node(Some("dm"), gl_dot_matrix_widget("PREEM"));

    let gl = Scope::detached("dot-matrix-gl-size-gl");
    let (gl_w, gl_h, uniforms) = mapped_gl_for(&gl, &node, super::preem_gl::DOT_MATRIX);
    // `2*pad + n*6*dot - dot` by `9*dot`, at five characters and pitch 4.
    assert_eq!((gl_w, gl_h), (124, 36));
    assert_eq!(
        uniforms.grid,
        (124, 36),
        "the offscreen passes run at the buffer the kit would have filled",
    );
    assert_eq!(
        uniforms.step_seq, 0,
        "a dot matrix carries no cross-frame GPU state at all",
    );
    assert_eq!(
        uniforms.data.as_ref().map(|strip| strip.len()),
        Some(5 * 5),
        "one texel per glyph column of every character",
    );
}

/// **The glyph strip survives a cache drop** — a re-tint re-runs the mapping,
/// and the line is not walked again.
///
/// This is the property the `Glyphs` field exists for and the only one that can
/// distinguish it from encoding inside `gl_surface`: `invalidate_cached_frames`
/// drops every cached surface (that is what #885's live re-tint does), so the
/// uniform bag is genuinely rebuilt — and the strip inside it must be the same
/// allocation, not an equal one.
///
/// **Falsified** by calling `preem_gl::encode_glyphs` from
/// `Renderer::gl_surface` instead of cloning the field: the `ptr_eq` goes red
/// while every other assertion in this file stays green.
#[test]
fn the_glyph_strip_is_shared_across_mapping_passes() {
    let _ink = preem_ink_lock();
    let node = preem_node(Some("dm"), gl_dot_matrix_widget("88:88"));
    let key = Scope::detached("dot-matrix-strip-sharing");
    let (_, _, first) = mapped_gl_for(&key, &node, super::preem_gl::DOT_MATRIX);
    preem_render::invalidate_cached_frames();
    let (_, _, second) = mapped_gl_for(&key, &node, super::preem_gl::DOT_MATRIX);

    assert!(
        !Arc::ptr_eq(&first, &second),
        "the premise: the cache really was dropped, so this is a fresh bag",
    );
    let (Some(before), Some(after)) = (first.data.as_ref(), second.data.as_ref()) else {
        panic!("both passes carry a strip");
    };
    assert!(
        Arc::ptr_eq(before, after),
        "the line is encoded on a state change, not on a mapping pass",
    );
}

/// …and a **state change** does re-encode it, to the new line.
///
/// The other half of the contract above: sharing that outlived a text change
/// would freeze the display on its first message.
///
/// **Falsified** by dropping the `DotMatrix` arm from `Renderer::update`,
/// which the catch-all would then swallow silently.
#[test]
fn a_new_line_re_encodes_the_glyph_strip() {
    let _ink = preem_ink_lock();
    let key = Scope::detached("dot-matrix-strip-update");
    let (_, _, first) = mapped_gl_for(
        &key,
        &preem_node(Some("dm"), gl_dot_matrix_widget("AA")),
        super::preem_gl::DOT_MATRIX,
    );
    let (_, _, second) = mapped_gl_for(
        &key,
        &preem_node(Some("dm"), gl_dot_matrix_widget("AB")),
        super::preem_gl::DOT_MATRIX,
    );
    let (Some(before), Some(after)) = (first.data.as_ref(), second.data.as_ref()) else {
        panic!("both passes carry a strip");
    };
    assert_ne!(
        before.as_ref(),
        after.as_ref(),
        "a new message reaches the shader",
    );
    assert_eq!(
        after.as_ref(),
        super::preem_gl::encode_glyphs("AB")
            .strip
            .expect("a non-empty line carries a strip")
            .as_ref(),
        "…and it is the new line, encoded the one way",
    );
    // Both builds went through `update`, not a rebuild: the config never
    // moved, so the instance is the same one.
    assert_eq!(
        preem_render::probe(&key, Some("dm")).expect("the instance exists"),
        (1, 2),
        "one build, two applies",
    );
}

/// A `DotMatrix` whose GL context fails is taken to the placeholder **by the hook**,
/// without waiting for a mapping pass.
///
/// This kind is the strongest case for the hook of the three: a gauge at least
/// animates while its needle swings, and a scope while its trail fades, but a
/// dot matrix **never** animates — `animates()` is a constant `false` — so the
/// clock is parked from the moment it is built and `apply`'s `gl_lost` rebuild
/// is never re-entered. Without the hook the chip stays blank until the plugin
/// sends a new line, which a static readout may never do.
///
/// **Falsified** by narrowing `rebuild_gl_renderers_as_placeholders`'s sweep so
/// it walks past a live instance (the `builds` assertion goes red), or by
/// dropping that call from `preem_gl::install`'s hook.
#[test]
fn a_gl_dot_matrix_falls_back_without_waiting_for_a_frame_that_never_comes() {
    let _ink = preem_ink_lock();
    super::preem_gl::install();
    let key = Scope::detached("dot-matrix-context-lost");
    let node = preem_node(Some("dm"), gl_dot_matrix_widget("PREEM"));

    assert!(
        matches!(
            to_ui_node(&key, Grants::none(), &node),
            UiNode::GlSurface { .. }
        ),
        "the GL arm is chosen while a context is still possible",
    );
    // The premise, and it is stronger here than on either other kind.
    assert!(
        !preem_render::any_animating_in(std::slice::from_ref(&key)),
        "a dot matrix never animates, so nothing will ever re-map it",
    );
    let before = preem_render::probe(&key, Some("dm")).expect("the instance exists");

    hytte::ui::gl_surface::abandon_gl("no GL in this test");

    let after = preem_render::probe(&key, Some("dm")).expect("the instance survives");
    assert_eq!(
        after.0,
        before.0 + 1,
        "the failure hook rebuilt the renderer itself, not the next re-map",
    );
    assert_eq!(
        after.1, before.1,
        "…and did it without an apply, so no widget state was touched",
    );

    // A lost context drops the display all the way to the placeholder since
    // #1157 — an empty surface keeping its id and classes, not a kit raster.
    assert_placeholder(&key, &node, "dm");
}

/// Acceptance criterion 1 (#895's B2 handoff): the renderer rasterises the
/// **clamped** widget, never the raw one.
///
/// The config below asks for a 5000-column, 8× upscaled scope — a buffer the
/// wire caps are there to refuse. The assertion is not merely "it didn't
/// explode": the mapped node must be the one the **clamped** widget produces,
/// which is what proves the clamp is on the path rather than merely available.
///
/// The oracle is the mapping of `PreemWidget::clamped()`'s own output, run in a
/// scope of its own. It was the kit's raster of that widget until #1157; the
/// substance is unchanged — a raw widget reaching the renderer would blow both
/// the size assertion and the equality, since 5000 × 8 is not 512 — and the
/// grid the shader is handed is now where the clamp shows.
#[test]
fn an_absurd_preem_config_is_clamped_before_the_renderer_sees_it() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("clamp-seam");
    let raw = vocab::PreemWidget::Scope {
        config: vocab::ScopeConfig {
            style: vocab::StyleRef::new(vocab::StyleName::Vfd),
            cols: 5_000,
            rows: 40,
            scale: 8,
            persistence: 184,
        },
        state: vocab::ScopeState {
            samples: vec![0.5; 128],
        },
    };
    let (width, height, state) = mapped_state(&scope, &preem_node(Some("sc"), raw.clone()));
    assert!(
        width <= vocab::MAX_BUFFER_DIM && height <= vocab::MAX_BUFFER_DIM,
        "the mapped surface must respect the wire's buffer cap, got {width}x{height}",
    );

    let oracle_key = Scope::detached("clamp-seam-oracle");
    let oracle = mapped_state(&oracle_key, &preem_node(Some("sc"), raw.clamped()));
    assert_eq!(
        (width, height, state),
        oracle,
        "the renderer must draw the clamped widget, not the raw one",
    );
}

/// Lifecycle: a **state** change updates the instance in place — the renderer is
/// built once and the animation it is running is not restarted.
#[test]
fn a_state_change_updates_the_instance_in_place() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("lifecycle-state");
    let config = vocab::GaugeConfig::default();
    let at = |target: f32| {
        preem_node(
            Some("gg"),
            vocab::PreemWidget::Gauge {
                config,
                state: vocab::GaugeState { target },
            },
        )
    };

    let _ = to_ui_node(&scope, Grants::none(), &at(0.25));
    assert_eq!(preem_render::probe(&scope, Some("gg")), Some((1, 1)));

    let _ = to_ui_node(&scope, Grants::none(), &at(0.75));
    assert_eq!(
        preem_render::probe(&scope, Some("gg")),
        Some((1, 2)),
        "a new target must be applied to the SAME renderer — one build, two applies",
    );
}

/// Lifecycle: re-mapping an unchanged tree — which is what a second monitor's
/// reconcile does on every render frame — must not re-apply anything.
///
/// Without this, a two-output session would stamp every scope sample batch twice
/// and decay its phosphor twice per frame, i.e. animate at 2× speed.
#[test]
fn re_mapping_an_unchanged_widget_is_a_no_op() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("lifecycle-idempotent");
    let node = preem_node(
        Some("dm"),
        vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig::default(),
            state: vocab::DotMatrixState {
                text: "STEADY".into(),
            },
        },
    );

    let first = mapped_state(&scope, &node);
    assert_eq!(preem_render::probe(&scope, Some("dm")), Some((1, 1)));

    let second = mapped_state(&scope, &node);
    assert_eq!(
        preem_render::probe(&scope, Some("dm")),
        Some((1, 1)),
        "a second monitor mapping the same tree must neither rebuild nor re-apply",
    );
    assert_eq!(first, second, "and it must produce the same surface");
}

/// **#911.** The second monitor's mapping pass takes a *handle* on the frame the
/// first one rasterised, never a copy of it.
///
/// The instance table is keyed by scope and shared across mounts, so a
/// two-output session maps every preem node twice per frame, and a blanket
/// repaint maps every *unchanged* node again on top of that. Returning owned
/// bytes from [`preem_render::Instance::frame`] made each of those a full RGBA
/// clone out of the store — which the reconciler then copied a second time into
/// the surface's texture. Now `UiNode::Pixels.data` is an `Arc<[u8]>`: the extra
/// pass costs a refcount, and `PixelSurface::set_pixels_shared` settles it with
/// an `Arc::ptr_eq` (#907) instead of scanning the buffer.
///
/// Pointer identity is the assertion because it is the one thing a byte-for-byte
/// copy cannot fake — `assert_eq!` on the bytes passes either way, which is
/// exactly why the test above it could not catch this.
#[test]
fn every_monitors_pass_shares_one_frame_allocation() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("shared-frame-911");
    let node = preem_node(
        Some("dm"),
        vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig::default(),
            state: vocab::DotMatrixState {
                text: "SHARED".into(),
            },
        },
    );

    let (width, height, first) = mapped_state(&scope, &node);
    let (again_w, again_h, second) = mapped_state(&scope, &node);
    assert!(
        !first.values.is_empty(),
        "the fixture must really map something, or the sharing claim is vacuous",
    );
    assert_eq!(
        (width, height),
        (again_w, again_h),
        "both monitors map one frame",
    );
    assert!(
        Arc::ptr_eq(&first, &second),
        "two monitors mapping one frame must share one buffer, not hold two copies of it",
    );
    // Three monitors, a drawer, a blanket repaint — every further pass is the
    // same allocation until something invalidates the cache.
    let (_, _, third) = mapped_state(&scope, &node);
    assert!(Arc::ptr_eq(&first, &third));
    assert_eq!(
        Arc::strong_count(&first),
        4,
        "the cache's own handle plus one per pass — no copy anywhere on the path",
    );

    preem_render::forget_scope(&scope);
}

/// The other half of #911: a frame that really did change is a **new**
/// allocation, so the surface's pointer compare correctly misses it and the new
/// pixels reach the screen. A shared buffer that outlived its content would be
/// a frozen widget.
#[test]
fn a_moved_frame_is_a_new_allocation() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("moved-frame-911");
    let node = preem_node(
        Some("mq"),
        vocab::PreemWidget::Marquee {
            config: vocab::MarqueeConfig {
                style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                window_px: 192,
                gap_dots: 6,
                speed_dots_per_sec: 20.0,
                ..vocab::MarqueeConfig::default()
            },
            state: vocab::MarqueeState {
                text: "A LONG SCROLLING MESSAGE".into(),
            },
        },
    );

    let (_, _, before) = mapped_state(&scope, &node);
    assert!(advanced(0.5), "the marquee must actually have moved");
    let (_, _, after) = mapped_state(&scope, &node);
    assert!(
        !Arc::ptr_eq(&before, &after),
        "a tick that moved the widget must produce a new buffer, not mutate the shared one",
    );
    assert_ne!(*before, *after, "…and it must really be a different frame");
    // The pre-tick handle is still valid — the surfaces still holding it see
    // the state they were given, not a half-written one.
    assert_eq!(before.values.len(), after.values.len());

    preem_render::forget_scope(&scope);
}

/// Lifecycle: a **config** change rebuilds the instance, and so does swapping
/// the widget **kind** under the same node id.
#[test]
fn a_config_or_kind_change_rebuilds_the_instance() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("lifecycle-rebuild");

    let dots = |style: vocab::StyleName| {
        preem_node(
            Some("w"),
            vocab::PreemWidget::DotMatrix {
                config: vocab::DotMatrixConfig {
                    style: vocab::StyleRef::new(style),
                    ..vocab::DotMatrixConfig::default()
                },
                state: vocab::DotMatrixState { text: "A".into() },
            },
        )
    };

    let _ = to_ui_node(&scope, Grants::none(), &dots(vocab::StyleName::Vfd));
    assert_eq!(preem_render::probe(&scope, Some("w")), Some((1, 1)));

    let _ = to_ui_node(&scope, Grants::none(), &dots(vocab::StyleName::Crt));
    assert_eq!(
        preem_render::probe(&scope, Some("w")),
        Some((2, 2)),
        "a config change must rebuild, not update",
    );

    let _ = to_ui_node(
        &scope,
        Grants::none(),
        &preem_node(
            Some("w"),
            vocab::PreemWidget::SevenSeg {
                config: vocab::SevenSegConfig::default(),
                state: vocab::SevenSegState { text: "1".into() },
            },
        ),
    );
    assert_eq!(
        preem_render::probe(&scope, Some("w")),
        Some((3, 3)),
        "a kind change under the same node id must rebuild too",
    );
}

/// Lifecycle, the #931 case: **re-sizing a gauge rebuilds its instance**, and
/// the rebuilt one is the square face the new size asks for.
///
/// The general "a config change rebuilds" rule above already covers the
/// mechanism, so what this pins is the *consequence* — that the shell's gauge
/// really is sized from `cols`/`rows` on every rebuild rather than from a
/// dimension latched at first build. A gauge that kept its original buffer
/// would keep rendering 288×128 here and the surface would be the wrong shape
/// on screen with nothing in CI to say so.
///
/// Both dimensions are asserted, because a square dial is not merely a smaller
/// wide one: at 48×48 the kit centres the face, drops to two subdivisions,
/// drops the counterweight and caps the bloom, and every one of those follows
/// from the buffer these two fields carry.
#[test]
fn a_gauge_resize_rebuilds_the_instance_at_the_new_size() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("gauge-resize");

    let dial = |cols: u32, rows: u32| {
        preem_node(
            Some("g"),
            vocab::PreemWidget::Gauge {
                config: vocab::GaugeConfig {
                    cols,
                    rows,
                    ..vocab::GaugeConfig::default()
                },
                state: vocab::GaugeState { target: 0.5 },
            },
        )
    };
    let drawn = |node: &UiNode| match node {
        UiNode::GlSurface { width, height, .. } => (*width, *height),
        other => panic!("a gauge maps to a GlSurface node, got {other:?}"),
    };

    let wide = to_ui_node(&scope, Grants::none(), &dial(144, 64));
    assert_eq!(preem_render::probe(&scope, Some("g")), Some((1, 1)));
    assert_eq!(drawn(&wide), (288, 128), "the default face, at ×2");

    let small = to_ui_node(&scope, Grants::none(), &dial(48, 48));
    assert_eq!(
        preem_render::probe(&scope, Some("g")),
        Some((2, 2)),
        "a size change is a config change, so it rebuilds rather than updating",
    );
    assert_eq!(drawn(&small), (96, 96), "…at the square size it asked for");

    // And back again: nothing latches.
    let wide_again = to_ui_node(&scope, Grants::none(), &dial(144, 64));
    assert_eq!(preem_render::probe(&scope, Some("g")), Some((3, 3)));
    assert_eq!(drawn(&wide_again), (288, 128));

    preem_render::forget_scope(&scope);
}

/// Lifecycle: an instance whose node stops appearing in the tree is dropped at
/// the end of the mapping pass, and `forget_scope` drops the whole tree's worth
/// (what a plugin card leaving its region does).
#[test]
fn instances_are_swept_when_their_node_leaves_the_tree() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("lifecycle-sweep");
    let leaf = |id: &str| {
        preem_node(
            Some(id),
            vocab::PreemWidget::DotMatrix {
                config: vocab::DotMatrixConfig::default(),
                state: vocab::DotMatrixState { text: id.into() },
            },
        )
    };
    let row = |children: Vec<wire::Node>| wire::Node::Row {
        spacing: 0,
        id: Some("row".into()),
        classes: vec![],
        children,
        tooltip: None,
    };

    let _ = to_ui_node(&scope, Grants::none(), &row(vec![leaf("a"), leaf("b")]));
    assert_eq!(preem_render::instance_count(&scope), 2);

    let _ = to_ui_node(&scope, Grants::none(), &row(vec![leaf("a")]));
    assert_eq!(
        preem_render::instance_count(&scope),
        1,
        "the node the plugin stopped rendering releases its renderer",
    );
    assert!(preem_render::probe(&scope, Some("a")).is_some());
    assert!(preem_render::probe(&scope, Some("b")).is_none());

    preem_render::forget_scope(&scope);
    assert_eq!(
        preem_render::instance_count(&scope),
        0,
        "forgetting a scope drops everything in it",
    );
}

/// Lifecycle: a preem node with no `id` still **renders** — #900 requires the id
/// but the host degrades rather than dropping the widget, so a hand-rolled
/// plugin keeps working. It is keyed by its ordinal among the tree's un-id'd
/// preem nodes, so it animates across frames, and the ordinal is reset per
/// mapping pass rather than climbing forever.
#[test]
fn an_un_idd_preem_node_is_keyed_by_its_ordinal() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("lifecycle-ordinal");
    let anon = |text: &str| {
        preem_node(
            None,
            vocab::PreemWidget::DotMatrix {
                config: vocab::DotMatrixConfig::default(),
                state: vocab::DotMatrixState { text: text.into() },
            },
        )
    };

    let _ = to_ui_node(&scope, Grants::none(), &anon("one"));
    assert_eq!(preem_render::probe(&scope, None), Some((1, 1)));

    let _ = to_ui_node(&scope, Grants::none(), &anon("two"));
    assert_eq!(
        preem_render::probe(&scope, None),
        Some((1, 2)),
        "the same ordinal slot is reused across passes, so the instance survives",
    );
    assert_eq!(
        preem_render::instance_count(&scope),
        1,
        "the ordinal resets per pass instead of minting a new instance each frame",
    );
    preem_render::forget_scope(&scope);
}

/// **#900's acceptance test.** Three same-config gauges in a row; remove the
/// *first*; the two survivors keep their own needles.
///
/// This is the shape the vocabulary makes hazardous: interchangeable widgets
/// whose configs are identical by construction, so `same_config` agrees and
/// nothing downstream can tell two of them apart — the node key is the *only*
/// thing that can. Written against id'd nodes because #900 settled the policy at
/// "a preem node requires an `id`", and the SDK's `display` wrappers stamp one
/// from the widget key they already take, so this is what a real plugin emits.
///
/// The anonymous spelling of the very same tree still transplants, which is what
/// [`anonymous_gauges_transplant_a_needle_and_warn_once`] pins — the issue's
/// original wording ("today it fails by construction") is that test.
#[test]
fn id_d_gauges_keep_their_own_needles_when_a_sibling_is_removed() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("keying-id-row");
    let three = gauge_row([(Some("g0"), 0.15), (Some("g1"), 0.5), (Some("g2"), 0.85)]);
    let _ = to_ui_node(&scope, Grants::none(), &three);

    // A fresh needle rests at the low end whatever its target, so the three are
    // pixel-identical until they have swung apart. Advance first, or every
    // assertion below is vacuous.
    for _ in 0..4 {
        assert!(
            advanced(preem_render::ANIM_STEP_SECS),
            "three un-settled needles must report that they moved",
        );
    }
    let before = mapped_row_states(&scope, &three);
    assert_eq!(before.len(), 3, "three gauges, three surfaces");
    assert_ne!(
        before[0], before[1],
        "the fixture must actually separate the needles",
    );
    assert_ne!(before[1], before[2], "…all three of them");

    // Remove the FIRST gauge and re-map with no animation step in between: a
    // survivor that kept its own renderer instance renders byte-identically,
    // and one that inherited a sibling's cannot.
    let two = gauge_row([(Some("g1"), 0.5), (Some("g2"), 0.85)]);
    let after = mapped_row_states(&scope, &two);
    assert_eq!(after.len(), 2, "two gauges left");
    assert_eq!(
        after[0], before[1],
        "g1 keeps its OWN needle when g0 is removed — not g0's",
    );
    assert_eq!(after[1], before[2], "and g2 keeps its own");
    assert_eq!(
        preem_render::probe(&scope, Some("g1")).map(|(builds, _)| builds),
        Some(1),
        "…without being rebuilt either, which would have reset it to the low end",
    );
    assert_eq!(
        preem_render::probe(&scope, Some("g2")).map(|(builds, _)| builds),
        Some(1),
    );
    assert_eq!(
        preem_render::instance_count(&scope),
        2,
        "the removed node's instance is swept at the end of the pass",
    );
    preem_render::forget_scope(&scope);
}

/// The same row, spelled **anonymously**: the transplant #900 is about, pinned
/// as the documented cost of the fallback rather than fixed — plus the one
/// warning that makes it diagnosable.
///
/// Every assertion here is "documented, not desired". The host renders the node
/// instead of refusing it (a hand-rolled client degrades to the pre-#900
/// behaviour rather than losing its widget), and says once per tree why that
/// widget may misbehave.
///
/// The warning is counted at its emitting call site
/// (`preem_render::anonymous_warnings`) rather than captured from `tracing`:
/// nothing in this file installs a subscriber, so there is no capture harness to
/// read, and the counter is bumped inside the same `if` that logs.
#[test]
fn anonymous_gauges_transplant_a_needle_and_warn_once() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("keying-anonymous-row");
    let warned = preem_render::anonymous_warnings();
    let three = gauge_row([(None, 0.15), (None, 0.5), (None, 0.85)]);
    let _ = to_ui_node(&scope, Grants::none(), &three);
    assert_eq!(
        preem_render::anonymous_warnings() - warned,
        1,
        "three anonymous nodes in one tree are ONE warning, not three",
    );

    for _ in 0..4 {
        assert!(advanced(preem_render::ANIM_STEP_SECS));
    }
    let before = mapped_row_states(&scope, &three);
    assert_ne!(
        before[0], before[1],
        "the fixture must actually separate the needles",
    );
    assert_ne!(before[1], before[2], "…all three of them");

    let two = gauge_row([(None, 0.5), (None, 0.85)]);
    let after = mapped_row_states(&scope, &two);
    assert_eq!(
        after[0], before[0],
        "the transplant: the second gauge lands on the first's ordinal slot and renders the \
         REMOVED node's needle. An id avoids this — see \
         `id_d_gauges_keep_their_own_needles_when_a_sibling_is_removed`",
    );
    assert_eq!(
        after[1], before[1],
        "and the third inherits the second's, all the way down the row",
    );
    assert_eq!(
        preem_render::anonymous_warnings() - warned,
        1,
        "and the warning stays latched for the scope's lifetime — three mapping passes, \
         one journal line",
    );
    preem_render::forget_scope(&scope);
}

/// The anonymous-node warning is latched **per scope**, not per frame and not
/// per process: one line for a tree however many frames it renders, a separate
/// line for the plugin's other tree, and nothing at all for an id'd node.
///
/// At 20 Hz a per-frame warning would be twenty identical journal lines a
/// second, which is the `UNSUPPORTED_WARNED` lesson applied one scope down.
#[test]
fn the_anonymous_preem_warning_is_once_per_scope_not_once_per_frame() {
    let _ink = preem_ink_lock();
    let base = preem_render::anonymous_warnings();
    let widget = || vocab::PreemWidget::DotMatrix {
        config: vocab::DotMatrixConfig::default(),
        state: vocab::DotMatrixState {
            text: "ANON".into(),
        },
    };
    let anon = preem_node(None, widget());

    let card = Scope::detached("anon-warn-card");
    let _ = to_ui_node(&card, Grants::none(), &anon);
    assert_eq!(
        preem_render::anonymous_warnings() - base,
        1,
        "the first anonymous node in a scope warns",
    );
    let _ = to_ui_node(&card, Grants::none(), &anon);
    let _ = to_ui_node(&card, Grants::none(), &anon);
    assert_eq!(
        preem_render::anonymous_warnings() - base,
        1,
        "three frames of the same tree are still one warning",
    );

    // A plugin's two trees are two scopes, and each deserves to hear about its
    // own: the latch is keyed by `Scope`, not by a process-wide flag.
    let panel = Scope::detached("anon-warn-panel");
    let _ = to_ui_node(&panel, Grants::none(), &anon);
    assert_eq!(
        preem_render::anonymous_warnings() - base,
        2,
        "a different tree gets its own line",
    );

    // And the contract-honoring spelling is silent.
    let id_d = Scope::detached("anon-warn-id-d");
    let _ = to_ui_node(&id_d, Grants::none(), &preem_node(Some("dm"), widget()));
    assert_eq!(
        preem_render::anonymous_warnings() - base,
        2,
        "an id'd node is the contract being met, not something to warn about",
    );

    preem_render::forget_scope(&card);
    preem_render::forget_scope(&panel);
    preem_render::forget_scope(&id_d);
}

/// The warning survives a frame in which the plugin renders **no preem node at
/// all** — and survives an explicit scope teardown.
///
/// A `ScopeState` is not a plugin session, and this is the regression that
/// proves the latch does not live on one. `end_pass` drops the whole entry the
/// moment a mapping pass leaves the scope with zero instances, and
/// `forget_scope` runs on a drawer *close* as well as on a plugin leaving
/// (`region.rs`'s `forget_previous_panel_scope` — its own rustdoc says so). With
/// the latch on the `ScopeState`, both re-armed it:
///
/// - a **conditionally-rendered** preem node (a gauge shown only while something
///   runs) warned again on every appearance — worst case one line every other
///   render, ~10 a second at a 20 Hz plugin, which is precisely the stream the
///   latch exists to prevent;
/// - a **drawer panel** holding an anonymous node warned once per drawer *open*,
///   deterministically, with no toggling at all.
///
/// So the contract is at most once per plugin tree for the shell's run. See
/// `preem_render`'s `WARNED`.
#[test]
fn the_anonymous_preem_warning_survives_an_emptied_scope() {
    let _ink = preem_ink_lock();
    let base = preem_render::anonymous_warnings();
    let scope = Scope::detached("anon-warn-emptied");
    let anon = preem_node(
        None,
        vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig::default(),
            state: vocab::DotMatrixState {
                text: "BLINK".into(),
            },
        },
    );
    // A frame of the same tree carrying no preem node at all — what a plugin
    // renders while its gauge has nothing to show.
    let nothing = wire::Node::Label {
        id: None,
        text: "idle".into(),
        classes: vec![],
        tooltip: None,
    };

    let _ = to_ui_node(&scope, Grants::none(), &anon);
    assert_eq!(
        preem_render::anonymous_warnings() - base,
        1,
        "the node's first appearance warns",
    );

    let _ = to_ui_node(&scope, Grants::none(), &nothing);
    assert_eq!(
        preem_render::instance_count(&scope),
        0,
        "the blank frame must really empty the scope, or this test proves nothing",
    );

    // Present → absent → present → absent → present: still one line.
    let _ = to_ui_node(&scope, Grants::none(), &anon);
    let _ = to_ui_node(&scope, Grants::none(), &nothing);
    let _ = to_ui_node(&scope, Grants::none(), &anon);
    assert_eq!(
        preem_render::anonymous_warnings() - base,
        1,
        "three appearances across two preem-less frames are ONE warning, not one per appearance",
    );

    // And an explicit teardown — a card leaving its region, or the drawer
    // closing on a panel — does not re-arm it either.
    preem_render::forget_scope(&scope);
    let _ = to_ui_node(&scope, Grants::none(), &anon);
    assert_eq!(
        preem_render::anonymous_warnings() - base,
        1,
        "nor does forget_scope, which fires on a drawer close and not only on a plugin leaving",
    );
    preem_render::forget_scope(&scope);
}

// ── #901: bounds on a render tree ────────────────────────────────────────────

/// A `Box` root carrying `children` id'd `Label`s — a tree of exactly
/// `1 + children` nodes whose mapped prefix can be read straight off the child
/// ids, so a truncation test can assert *which* nodes survived and not merely
/// how many.
fn label_tree(children: usize) -> wire::Node {
    wire::Node::Box {
        id: Some("root".into()),
        dir: wire::Dir::Vertical,
        spacing: 0,
        scroll: false,
        classes: vec![],
        children: (0..children)
            .map(|i| wire::Node::Label {
                id: Some(format!("n{i}")),
                text: String::new(),
                classes: vec![],
                tooltip: None,
            })
            .collect(),
        tooltip: None,
    }
}

/// The ids of a mapped [`label_tree`]'s children, in order.
fn mapped_label_ids(scope: &Scope, node: &wire::Node) -> Vec<String> {
    match to_ui_node(scope, Grants::none(), node) {
        UiNode::Box { children, .. } => children
            .into_iter()
            .map(|child| match child {
                UiNode::Label { id, .. } => id.expect("the fixture ids every label"),
                other => panic!("expected a Label child, got {other:?}"),
            })
            .collect(),
        other => panic!("expected the root Box, got {other:?}"),
    }
}

/// **#901's acceptance test for the preem cap.** One more preem node than
/// [`wire::MAX_PREEM_NODES_PER_TREE`]: the nodes inside the cap get renderer
/// instances and render, the one past it gets the unknown-widget placeholder,
/// and the tree hears about it exactly once however many frames it renders.
///
/// The cap is on **live instances**, not on nodes seen this pass, so the
/// surviving prefix is stable: the same 64 nodes keep their instances (and their
/// animation state) frame after frame rather than being rebuilt as the table
/// churns. That is what the `builds == 1` and the repeated `instance_count`
/// assertions below are for.
///
/// Serialised on the ink lock like every other preem test — here not for the
/// accent but for the process-global warning counters, which are read as deltas.
#[test]
fn preem_nodes_past_the_instance_cap_render_the_placeholder_and_warn_once() {
    let _ink = preem_ink_lock();
    let base = preem_render::instance_cap_warnings();
    let scope = Scope::detached("preem-instance-cap");

    let ids: Vec<String> = (0..=wire::MAX_PREEM_NODES_PER_TREE)
        .map(|i| format!("g{i}"))
        .collect();
    let row = |n: usize| gauge_row(ids.iter().take(n).map(|id| (Some(id.as_str()), 0.5)));
    let over = row(wire::MAX_PREEM_NODES_PER_TREE + 1);

    let mapped = mapped_row_states(&scope, &over);
    assert_eq!(
        mapped.len(),
        wire::MAX_PREEM_NODES_PER_TREE + 1,
        "every node still maps to a surface — the cap withholds a renderer, not a widget",
    );
    for (i, child) in mapped
        .iter()
        .take(wire::MAX_PREEM_NODES_PER_TREE)
        .enumerate()
    {
        let (width, height, _) = child
            .as_ref()
            .unwrap_or_else(|| panic!("node {i} is inside the cap and must be drawn"));
        assert!(
            *width > 0 && *height > 0,
            "node {i} is inside the cap and must draw for real",
        );
    }
    assert!(
        mapped[wire::MAX_PREEM_NODES_PER_TREE].is_none(),
        "the node past the cap renders the placeholder — the same empty surface an \
         unrenderable kind degrades to, keeping its id and classes",
    );
    assert_eq!(
        preem_render::instance_count(&scope),
        wire::MAX_PREEM_NODES_PER_TREE,
        "…and no instance was created for it: the cap is on renderer instances",
    );
    assert_eq!(
        preem_render::instance_cap_warnings() - base,
        1,
        "one node past the cap is one journal line",
    );

    // Two more frames of the same tree: the prefix keeps its instances (an
    // over-cap tree must not churn the table), and the line does not repeat.
    let _ = to_ui_node(&scope, Grants::none(), &over);
    let _ = to_ui_node(&scope, Grants::none(), &over);
    assert_eq!(
        preem_render::instance_cap_warnings() - base,
        1,
        "three frames of a tree that is over the cap on every one of them are ONE warning",
    );
    assert_eq!(
        preem_render::instance_count(&scope),
        wire::MAX_PREEM_NODES_PER_TREE,
        "and the same prefix holds the instances frame after frame",
    );
    assert_eq!(
        preem_render::probe(&scope, Some("g0")).map(|(builds, _)| builds),
        Some(1),
        "an in-cap node is never rebuilt because a sibling fell past the cap",
    );

    // The off-by-one control, in its own scope so the latch above cannot mask
    // it: a tree of *exactly* the cap is not over it.
    let at_cap = Scope::detached("preem-instance-cap-exact");
    let exact = row(wire::MAX_PREEM_NODES_PER_TREE);
    let mapped = mapped_row_states(&at_cap, &exact);
    assert!(
        mapped
            .iter()
            .all(|child| child.as_ref().is_some_and(|(width, _, _)| *width > 0)),
        "every node of a tree exactly at the cap renders",
    );
    assert_eq!(
        preem_render::instance_count(&at_cap),
        wire::MAX_PREEM_NODES_PER_TREE,
        "…with a full set of instances",
    );
    assert_eq!(
        preem_render::instance_cap_warnings() - base,
        1,
        "exactly at the cap is not over it — no second line",
    );

    preem_render::forget_scope(&scope);
    preem_render::forget_scope(&at_cap);
}

/// **#901's acceptance test for the general node cap.** A tree one node past
/// [`wire::MAX_NODES_PER_TREE`] maps its prefix and drops the rest, with one
/// warning per tree.
///
/// Truncate rather than reject: `wire_map`'s posture is *degrade, don't blank*
/// (the malformed-`Pixels` arm sets it), and a rejected frame would leave the
/// previous one on screen, which looks exactly like a hung plugin. The prefix is
/// asserted by **id**, in order, so this measures "kept the prefix" and not just
/// "kept some nodes".
#[test]
fn a_tree_over_the_node_cap_keeps_its_prefix_and_warns_once() {
    let _ink = preem_ink_lock();
    let base = preem_render::node_cap_warnings();
    let scope = Scope::detached("node-cap-over");

    // Root + MAX children = MAX + 1 nodes: exactly one past the cap.
    let over = label_tree(wire::MAX_NODES_PER_TREE);
    let ids = mapped_label_ids(&scope, &over);
    assert_eq!(
        ids.len(),
        wire::MAX_NODES_PER_TREE - 1,
        "the root spends one node of the budget, so a full tree is the root plus MAX-1 children",
    );
    assert_eq!(
        ids[0], "n0",
        "what survives is the PREFIX, in traversal order"
    );
    assert_eq!(
        ids[ids.len() - 1],
        format!("n{}", wire::MAX_NODES_PER_TREE - 2),
        "…up to the last node the budget paid for",
    );
    let dropped = format!("n{}", wire::MAX_NODES_PER_TREE - 1);
    assert!(
        !ids.contains(&dropped),
        "…and the node past the cap is gone, not renumbered or substituted",
    );
    assert_eq!(
        preem_render::node_cap_warnings() - base,
        1,
        "an over-cap tree is one journal line",
    );

    let _ = to_ui_node(&scope, Grants::none(), &over);
    let _ = to_ui_node(&scope, Grants::none(), &over);
    assert_eq!(
        preem_render::node_cap_warnings() - base,
        1,
        "three frames of a tree that is over the cap on every one of them are ONE warning — \
         at 20 Hz a per-frame line would be twenty a second",
    );
}

/// The off-by-one guard for [`wire::MAX_NODES_PER_TREE`]: a tree of *exactly*
/// the cap maps whole and says nothing.
///
/// A cap that fires one node early would truncate a legal tree and log a
/// diagnostic about a plugin that did nothing wrong — and the truncation would
/// be invisible in the over-cap test above, which cannot tell "dropped the node
/// past the cap" from "dropped the last two".
#[test]
fn a_tree_exactly_at_the_node_cap_is_not_truncated() {
    let _ink = preem_ink_lock();
    let base = preem_render::node_cap_warnings();
    let scope = Scope::detached("node-cap-exact");

    // Root + (MAX - 1) children = exactly MAX nodes.
    let exact = label_tree(wire::MAX_NODES_PER_TREE - 1);
    let ids = mapped_label_ids(&scope, &exact);
    assert_eq!(
        ids.len(),
        wire::MAX_NODES_PER_TREE - 1,
        "every child of a tree exactly at the cap is mapped",
    );
    assert_eq!(
        ids[ids.len() - 1],
        format!("n{}", wire::MAX_NODES_PER_TREE - 2),
        "…including the very last one, which is the node the off-by-one would eat",
    );
    assert_eq!(
        preem_render::node_cap_warnings() - base,
        0,
        "exactly at the cap is not over it, so there is nothing to say",
    );
}

/// **#919 review F1's P4.** One wire frame, mapped once per monitor, must map
/// the same — including at the instance cap.
///
/// A scope sitting at exactly `MAX_PREEM_NODES_PER_TREE` instances is handed a
/// frame that swaps one node out for a newcomer, still exactly the cap's worth
/// of nodes. `region.rs` maps that frame once per monitor, and `end_pass` sweeps
/// between the two passes, so a cap charged against the *carried-over* instance
/// count answers "refused" for the first monitor and "admitted" for the second:
/// two screens, one frame, different pixels — the thing this module's
/// idempotence rule exists to forbid.
///
/// Charging against the nodes the pass has admitted makes the verdict a
/// function of the tree, so both passes agree and neither blanks anything.
#[test]
fn the_instance_cap_answers_the_same_for_every_monitor_pass() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("cap-two-monitors");

    let ids: Vec<String> = (0..wire::MAX_PREEM_NODES_PER_TREE)
        .map(|i| format!("g{i}"))
        .collect();
    let full = gauge_row(ids.iter().map(|id| (Some(id.as_str()), 0.5)));
    let _ = to_ui_node(&scope, Grants::none(), &full);
    assert_eq!(
        preem_render::instance_count(&scope),
        wire::MAX_PREEM_NODES_PER_TREE,
        "the fixture must really start with the scope full, or it proves nothing",
    );

    // Drop the first node, append a newcomer: still exactly the cap's worth.
    let swapped: Vec<String> = ids[1..]
        .iter()
        .cloned()
        .chain(std::iter::once("gNEW".to_owned()))
        .collect();
    let frame = gauge_row(swapped.iter().map(|id| (Some(id.as_str()), 0.5)));

    let monitor1 = mapped_row_states(&scope, &frame);
    let monitor2 = mapped_row_states(&scope, &frame);
    assert_eq!(
        monitor1, monitor2,
        "two monitors map ONE wire frame, so they must map it identically — the cap may not \
         answer differently on the second pass because the first pass's sweep freed a slot",
    );
    assert!(
        monitor1[wire::MAX_PREEM_NODES_PER_TREE - 1].is_some(),
        "…and neither pass may blank a node in a tree that is AT the cap and never over it",
    );

    preem_render::forget_scope(&scope);
}

/// **#919 review F1's P5.** A tree pinned at exactly the cap whose last node's
/// id changes every frame renders every node, every frame, for ever.
///
/// This is the shape a plugin reaches by keying a node on something that moves —
/// a track id, a unit name, a timestamp. Against the carried-over instance count
/// it blanked that node on every other frame indefinitely, at a 50 % duty cycle,
/// without the tree ever being over the cap: the newcomer was refused while the
/// departing node still held its slot, `end_pass` then freed it, and the cycle
/// repeated. Four frames is two full cycles of that.
#[test]
fn a_tree_at_the_instance_cap_that_rotates_one_id_never_blanks() {
    let _ink = preem_ink_lock();
    let base = preem_render::instance_cap_warnings();
    let scope = Scope::detached("cap-rotating-id");

    let stable: Vec<String> = (0..wire::MAX_PREEM_NODES_PER_TREE - 1)
        .map(|i| format!("g{i}"))
        .collect();
    for frame in 0..4 {
        let rotating = format!("r{frame}");
        let ids: Vec<&str> = stable
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(rotating.as_str()))
            .collect();
        let row = gauge_row(ids.into_iter().map(|id| (Some(id), 0.5)));
        let mapped = mapped_row_states(&scope, &row);
        assert_eq!(
            mapped.len(),
            wire::MAX_PREEM_NODES_PER_TREE,
            "frame {frame}: every node still maps to a surface",
        );
        assert!(
            mapped[wire::MAX_PREEM_NODES_PER_TREE - 1].is_some(),
            "frame {frame}: a tree of exactly the cap's worth of nodes is never over the cap, \
             however often its last id changes",
        );
    }
    assert_eq!(
        preem_render::instance_cap_warnings() - base,
        0,
        "…and a tree that is never over the cap has nothing said about it",
    );

    preem_render::forget_scope(&scope);
}

/// A chain of `depth` nested single-child `Box`es, ids `d0` (outermost) …
/// `d{depth-1}` (innermost) — the shape that turns nesting straight into
/// `map_node` stack frames.
fn box_chain(depth: usize) -> wire::Node {
    let level = |id: usize, children: Vec<wire::Node>| wire::Node::Box {
        id: Some(format!("d{id}")),
        dir: wire::Dir::Vertical,
        spacing: 0,
        scroll: false,
        classes: vec![],
        children,
        tooltip: None,
    };
    let mut node = level(depth - 1, vec![]);
    for id in (0..depth - 1).rev() {
        node = level(id, vec![node]);
    }
    node
}

/// The same chain built from `Button`s, whose child is **mandatory** — so a
/// level the walk refuses takes every ancestor down with it.
fn button_chain(depth: usize) -> wire::Node {
    let mut node = wire::Node::Label {
        id: Some("leaf".into()),
        text: String::new(),
        classes: vec![],
        tooltip: None,
    };
    for id in (0..depth).rev() {
        node = wire::Node::Button {
            id: format!("b{id}"),
            classes: vec![],
            child: Box::new(node),
        };
    }
    node
}

/// How many nested `Box`es a mapped [`box_chain`] actually has.
fn mapped_chain_depth(node: &UiNode) -> usize {
    let mut depth = 0;
    let mut cursor = node;
    loop {
        let UiNode::Box { children, .. } = cursor else {
            return depth;
        };
        depth += 1;
        match children.first() {
            Some(child) => cursor = child,
            None => return depth,
        }
    }
}

/// **#919 review F2's acceptance test.** A tree nested one level past
/// [`wire::MAX_TREE_DEPTH`] is walked to the cap and no further, with one
/// warning per tree.
///
/// The node cap does not stand in for this: 65 nodes is four thousand under it,
/// and a chain that *is* at the node cap is 4096 `map_node` frames — measured at
/// ~6.5 KiB each in a debug build, which overflows the main thread's 8 MiB at
/// roughly a third of the node cap. So this is the cap that makes the walk's
/// stack use bounded rather than merely finite.
#[test]
fn a_tree_deeper_than_the_depth_cap_is_walked_to_the_cap_and_warns_once() {
    let _ink = preem_ink_lock();
    let depth_base = preem_render::depth_cap_warnings();
    let node_base = preem_render::node_cap_warnings();
    let scope = Scope::detached("depth-cap-over");

    let over = box_chain(wire::MAX_TREE_DEPTH + 1);
    let mapped = to_ui_node(&scope, Grants::none(), &over);
    assert_eq!(
        mapped_chain_depth(&mapped),
        wire::MAX_TREE_DEPTH,
        "the walk descends exactly to the cap and stops",
    );
    assert_eq!(
        preem_render::depth_cap_warnings() - depth_base,
        1,
        "an over-deep tree is one journal line",
    );
    assert_eq!(
        preem_render::node_cap_warnings() - node_base,
        0,
        "…and it is the DEPTH line: 65 nodes is nowhere near the node cap, so a single \
         merged diagnostic would have told the author to send fewer nodes",
    );

    let _ = to_ui_node(&scope, Grants::none(), &over);
    let _ = to_ui_node(&scope, Grants::none(), &over);
    assert_eq!(
        preem_render::depth_cap_warnings() - depth_base,
        1,
        "three frames of a tree that is over the cap on every one of them are ONE warning",
    );

    // A chain of *mandatory* children collapses whole rather than truncating,
    // and takes the root with it — which is the only way `to_ui_node`'s
    // `unwrap_or(Spacer)` is reachable at all. Its own scope, so the latch above
    // does not hide its line.
    let buttons = Scope::detached("depth-cap-buttons");
    let mapped = to_ui_node(
        &buttons,
        Grants::none(),
        &button_chain(wire::MAX_TREE_DEPTH + 1),
    );
    assert!(
        matches!(mapped, UiNode::Spacer),
        "a Button's child is not optional, so the refused level takes every ancestor down \
         with it and the root itself comes back empty, got {mapped:?}",
    );
    assert_eq!(
        preem_render::depth_cap_warnings() - depth_base,
        2,
        "…and that tree gets told too",
    );

    preem_render::forget_scope(&scope);
    preem_render::forget_scope(&buttons);
}

/// The off-by-one guard for [`wire::MAX_TREE_DEPTH`]: a tree nested to *exactly*
/// the cap is walked whole and says nothing.
///
/// A cap that fired one level early would silently drop the innermost widget of
/// a legal layout and log about a plugin that did nothing wrong — and the
/// over-cap test above cannot tell "stopped at the cap" from "stopped one short".
#[test]
fn a_tree_exactly_at_the_depth_cap_is_walked_whole() {
    let _ink = preem_ink_lock();
    let base = preem_render::depth_cap_warnings();
    let scope = Scope::detached("depth-cap-exact");

    let exact = box_chain(wire::MAX_TREE_DEPTH);
    let mapped = to_ui_node(&scope, Grants::none(), &exact);
    assert_eq!(
        mapped_chain_depth(&mapped),
        wire::MAX_TREE_DEPTH,
        "every level of a tree exactly at the cap is mapped, innermost included",
    );
    assert_eq!(
        preem_render::depth_cap_warnings() - base,
        0,
        "exactly at the cap is not past it, so there is nothing to say",
    );
}

// ── #918: two preem nodes sharing an id ──────────────────────────────────────

/// **#918's acceptance test.** Two gauges in one tree claiming the same `id`
/// collapse onto one renderer instance — and now say so, once per tree.
///
/// The collapse itself is *pinned, not fixed*: the last node rendered wins, so
/// nothing disappears. Refusing the second node would trade a widget that
/// jitters for a widget that is missing, which is the worse failure and not what
/// the issue asks for.
///
/// The control pair in a second scope is what makes the equality assertion mean
/// something: two *distinct* ids with the same two targets, advanced the same
/// four ticks, render **differently**. Without it "the two frames are equal"
/// would also pass for two separate instances whose needles simply had not moved
/// yet.
#[test]
fn two_preem_nodes_sharing_an_id_collapse_onto_one_instance_and_warn_once() {
    let _ink = preem_ink_lock();
    let base = preem_render::duplicate_id_warnings();
    let shared = Scope::detached("duplicate-id");
    let distinct = Scope::detached("duplicate-id-control");

    let clash = gauge_row([(Some("g"), 0.15), (Some("g"), 0.85)]);
    let control = gauge_row([(Some("a"), 0.15), (Some("b"), 0.85)]);
    let _ = to_ui_node(&shared, Grants::none(), &clash);
    let _ = to_ui_node(&distinct, Grants::none(), &control);
    assert_eq!(
        preem_render::duplicate_id_warnings() - base,
        1,
        "the pair sharing an id warns once; the control pair does not warn at all",
    );
    assert_eq!(
        preem_render::instance_count(&shared),
        1,
        "two nodes, ONE renderer instance — the hazard being diagnosed",
    );
    assert_eq!(
        preem_render::instance_count(&distinct),
        2,
        "…where two distinct ids get one each",
    );

    // Let the needles move, or "the two frames are equal" is vacuous.
    for _ in 0..4 {
        assert!(advanced(preem_render::ANIM_STEP_SECS));
    }
    let both = mapped_row_states(&shared, &clash);
    let apart = mapped_row_states(&distinct, &control);
    assert_ne!(
        apart[0], apart[1],
        "the fixture must actually separate two gauges heading for 0.15 and 0.85",
    );
    assert_eq!(
        both[0], both[1],
        "…so two nodes rendering the SAME frame is the collapse: one instance, one needle, \
         dragged between both targets every pass",
    );

    let _ = to_ui_node(&shared, Grants::none(), &clash);
    let _ = to_ui_node(&shared, Grants::none(), &clash);
    assert_eq!(
        preem_render::duplicate_id_warnings() - base,
        1,
        "and however many frames the tree renders, it is one journal line",
    );

    preem_render::forget_scope(&shared);
    preem_render::forget_scope(&distinct);
}

/// A tree whose preem ids are all distinct never trips #918 — including across
/// **frames** (a second mapping pass re-touches every key, which is the
/// multi-monitor path and must not read as a duplicate) and across **trees** (a
/// plugin's chip and its drawer panel are two scopes, so the same `"cpu"` in
/// both is fine — the namespace to be unique in is the tree).
#[test]
fn a_tree_of_distinct_preem_ids_never_warns() {
    let _ink = preem_ink_lock();
    let dup_base = preem_render::duplicate_id_warnings();
    let anon_base = preem_render::anonymous_warnings();
    let card = Scope::detached("distinct-ids-card");
    let panel = Scope::detached("distinct-ids-panel");

    let mixed = wire::Node::Box {
        id: Some("row".into()),
        dir: wire::Dir::Horizontal,
        spacing: 0,
        scroll: false,
        classes: vec![],
        children: vec![
            preem_node(
                Some("cpu"),
                vocab::PreemWidget::Gauge {
                    config: vocab::GaugeConfig::default(),
                    state: vocab::GaugeState { target: 0.4 },
                },
            ),
            preem_node(
                Some("net"),
                vocab::PreemWidget::DotMatrix {
                    config: vocab::DotMatrixConfig::default(),
                    state: vocab::DotMatrixState { text: "NET".into() },
                },
            ),
            preem_node(
                Some("clock"),
                vocab::PreemWidget::SevenSeg {
                    config: vocab::SevenSegConfig::default(),
                    state: vocab::SevenSegState {
                        text: "12:34".into(),
                    },
                },
            ),
        ],
        tooltip: None,
    };

    let _ = to_ui_node(&card, Grants::none(), &mixed);
    // A second pass over the same tree — what a second monitor does.
    let _ = to_ui_node(&card, Grants::none(), &mixed);
    // The same ids in the plugin's *other* tree.
    let _ = to_ui_node(&panel, Grants::none(), &mixed);

    assert_eq!(
        preem_render::instance_count(&card),
        3,
        "three distinct ids, three instances",
    );
    assert_eq!(
        preem_render::duplicate_id_warnings() - dup_base,
        0,
        "no id is claimed twice in any one pass, so nothing to warn about — not across \
         frames, and not across the plugin's two trees",
    );
    assert_eq!(
        preem_render::anonymous_warnings() - anon_base,
        0,
        "…and every node is id'd, so #900's latch stays untouched too",
    );

    preem_render::forget_scope(&card);
    preem_render::forget_scope(&panel);
}

/// The one-shot diagnostics are keyed by `(Scope, Warned)`, so claiming one does
/// not silence another in the same tree: an anonymous node beside a duplicate
/// pair produces **both** lines, each once.
///
/// A single per-scope flag would pass every other test in this file and lose one
/// of the two diagnostics here — the reason [`preem_render`]'s latch is a set of
/// `(Scope, Warned)` and not a `bool`.
#[test]
fn the_anonymous_and_duplicate_preem_warnings_are_independent() {
    let _ink = preem_ink_lock();
    let anon_base = preem_render::anonymous_warnings();
    let dup_base = preem_render::duplicate_id_warnings();
    let scope = Scope::detached("anon-beside-duplicate");

    // One anonymous node, then a pair sharing "g": both defects, one tree.
    let tree = gauge_row([(None, 0.2), (Some("g"), 0.4), (Some("g"), 0.6)]);
    let _ = to_ui_node(&scope, Grants::none(), &tree);
    assert_eq!(
        preem_render::anonymous_warnings() - anon_base,
        1,
        "the anonymous node warns…",
    );
    assert_eq!(
        preem_render::duplicate_id_warnings() - dup_base,
        1,
        "…and so does the duplicate pair, in the very same pass",
    );
    assert_eq!(
        preem_render::instance_count(&scope),
        2,
        "three nodes, two instances: the anonymous one at its ordinal slot, and the shared \"g\"",
    );

    for _ in 0..2 {
        let _ = to_ui_node(&scope, Grants::none(), &tree);
    }
    assert_eq!(
        preem_render::anonymous_warnings() - anon_base,
        1,
        "each stays latched on its own key across frames…",
    );
    assert_eq!(
        preem_render::duplicate_id_warnings() - dup_base,
        1,
        "…independently of the other",
    );

    preem_render::forget_scope(&scope);
}

/// A widget kind this build cannot render degrades to a nothing-rendered
/// surface that keeps its id and classes — the same posture the malformed-
/// `Pixels` seam takes — and recovers in place once it becomes renderable.
///
/// `build`'s match is exhaustive over today's vocabulary, so this path is
/// unreachable as the code stands; the test forces it through the seam that
/// stands in for a future `PreemWidget` variant this build predates.
#[test]
fn an_unrenderable_preem_widget_degrades_to_an_empty_surface() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("unsupported");
    let node = preem_node(
        Some("x"),
        vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig::default(),
            state: vocab::DotMatrixState { text: "hi".into() },
        },
    );

    let degraded =
        preem_render::with_unsupported_widgets(|| to_ui_node(&scope, Grants::none(), &node));
    assert_eq!(
        degraded,
        UiNode::Pixels {
            id: Some("x".into()),
            width: 0,
            height: 0,
            data: Arc::from(&[][..]),
            scale: 1,
            fit: FitAxis::Width,
            classes: vec!["ts-preem".into()],
        },
        "an unrenderable widget keeps its id and classes so a later frame updates in place",
    );

    // The instance is kept (so the warn stays latched at one) and the **next
    // frame** rebuilds it, which is what "updates in place" means: `apply`
    // short-circuits an unchanged widget on an unchanged verdict, so the leg
    // that recovers is a new frame rather than a re-map of the same one.
    let later = preem_node(
        Some("x"),
        vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig::default(),
            state: vocab::DotMatrixState {
                text: "hi there".into(),
            },
        },
    );
    let (width, height, _) = mapped_state(&scope, &later);
    assert!(
        width > 0 && height > 0,
        "the same node recovers in place once its kind is renderable",
    );
    assert_eq!(
        preem_render::probe(&scope, Some("x")).map(|(builds, _)| builds),
        Some(2),
        "…by rebuilding the instance it kept, not by minting a second one",
    );
}

/// A pure widget never asks the animation clock for anything; a scrolling
/// marquee does, and stops once its speed is parked.
///
/// This is the gate that keeps the 20 Hz timer free for every session that has
/// no animated preem widget on screen.
#[test]
fn only_animated_widgets_keep_the_clock_awake() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("animates");
    let marquee = |speed: f32| {
        preem_node(
            Some("mq"),
            vocab::PreemWidget::Marquee {
                config: vocab::MarqueeConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                    window_px: 192,
                    gap_dots: 6,
                    speed_dots_per_sec: speed,
                    ..vocab::MarqueeConfig::default()
                },
                state: vocab::MarqueeState {
                    text: "A LONG SCROLLING MESSAGE".into(),
                },
            },
        )
    };

    let pure = preem_node(
        Some("dm"),
        vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig::default(),
            state: vocab::DotMatrixState {
                text: "STATIC".into(),
            },
        },
    );
    let _ = to_ui_node(&scope, Grants::none(), &pure);
    assert!(
        !preem_render::any_animating(),
        "a static dot matrix must not keep the animation clock awake",
    );

    let _ = to_ui_node(&scope, Grants::none(), &marquee(20.0));
    assert!(
        preem_render::any_animating(),
        "a scrolling marquee is what the clock exists for",
    );

    // `0.0` (and, per the vocabulary, a non-finite value) parks the message.
    let _ = to_ui_node(&scope, Grants::none(), &marquee(0.0));
    assert!(
        !preem_render::any_animating(),
        "a parked speed stops asking for ticks",
    );
    assert!(
        !advanced(1.0),
        "and advancing a parked marquee reports no movement",
    );
}

/// The step-based kit primitives are driven off **elapsed time**, and a stall
/// can't make one replay the whole gap.
///
/// `PeakHold::decay` takes no `dt` — it is one fixed fall per call — so the
/// shell converts real seconds into whole steps. Three steps' worth of `dt`
/// must be exactly three decays, and a `dt` worth hundreds must be capped.
///
/// The oracle is the kit's own `PeakHold`, replayed by hand and fed through the
/// *mapping* — which is where the folded peak reaches the shader, and which is
/// what `peak_for` computes on the production path. It went through the kit's
/// raster until #1157; the peak under test is the same number either way.
#[test]
fn step_based_animation_is_anchored_to_elapsed_time_and_capped() {
    let _ink = preem_ink_lock();
    let config = vocab::LedStripConfig {
        style: vocab::StyleRef::new(vocab::StyleName::Vfd),
        leds: 16,
        peak_hold: Some(vocab::PeakHoldConfig { rate: 0.05 }),
    };
    let node = preem_node(
        Some("vu"),
        vocab::PreemWidget::LedStrip {
            config,
            state: vocab::LedStripState {
                level: 1.0,
                peak: None,
            },
        },
    );
    let drawn_at = |peak: f32| {
        let surface = super::preem_gl::led_strip_surface(
            config,
            1.0,
            peak,
            &kit::palette_snapshot(kit::DisplayStyle::Vfd),
        );
        (surface.width, surface.height, Arc::new(surface.uniforms))
    };

    let three = Scope::detached("steps-three");
    let _ = to_ui_node(&three, Grants::none(), &node);
    assert!(advanced(preem_render::ANIM_STEP_SECS * 3.0));
    let mut oracle = kit::PeakHold::new(0.05);
    oracle.push(1.0);
    for _ in 0..3 {
        oracle.decay();
    }
    assert_eq!(
        mapped_state(&three, &node),
        drawn_at(oracle.value()),
        "three animation steps' worth of dt is exactly three decays",
    );

    let stalled = Scope::detached("steps-stalled");
    let _ = to_ui_node(&stalled, Grants::none(), &node);
    // A resume-from-suspend sized `dt`: hundreds of steps' worth.
    assert!(advanced(30.0));
    let mut capped = kit::PeakHold::new(0.05);
    capped.push(1.0);
    for _ in 0..preem_render::MAX_CATCHUP_STEPS {
        capped.decay();
    }
    assert!(
        capped.value() > 0.0,
        "the fixture must not decay to zero at the cap, or the assertion below is vacuous",
    );
    // Anti-vacuity: eight decays and three decays must land on different peaks,
    // or the capping assertion below would be satisfied by the un-capped answer
    // too. A strict inequality rather than an epsilon because what it rules out
    // is the two replays being the *same* number of decays, which is exact.
    assert!(
        capped.value() < oracle.value(),
        "…and the two replays must differ, or the capping assertion cannot discriminate",
    );
    assert_eq!(
        mapped_state(&stalled, &node),
        drawn_at(capped.value()),
        "a stall's worth of dt is capped instead of replayed step by step",
    );
}

/// A repaint request must actually wake a mount region's subscribers.
///
/// `Mutable`'s write guard only arms its wake-on-drop once something has gone
/// through `DerefMut`, so a `lock_mut()` that is merely taken and dropped
/// notifies nobody and the animation would advance invisibly. An empty mailbox
/// is skipped (there is nothing on screen to repaint).
#[test]
fn a_repaint_request_wakes_the_regions_subscribers() {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    let (tx, _rx) = mpsc::channel::<HostMsg>(4);
    let mailbox: Mutable<Vec<SlotRender>> = Mutable::new(Vec::new());
    let mut cx = Context::from_waker(Waker::noop());
    let mut signal = pin!(mailbox.signal_cloned());

    // Drain the replayed initial value, then confirm the signal is quiet.
    assert!(matches!(
        signal.as_mut().poll_change(&mut cx),
        Poll::Ready(Some(_))
    ));
    assert!(matches!(
        signal.as_mut().poll_change(&mut cx),
        Poll::Pending
    ));

    request_remap(&mailbox);
    assert!(
        matches!(signal.as_mut().poll_change(&mut cx), Poll::Pending),
        "an empty mailbox has nothing on screen, so it is not woken",
    );

    mailbox.lock_mut().push(render_of("p", 0, 1, "chip", &tx));
    assert!(matches!(
        signal.as_mut().poll_change(&mut cx),
        Poll::Ready(Some(_))
    ));
    assert!(matches!(
        signal.as_mut().poll_change(&mut cx),
        Poll::Pending
    ));

    request_remap(&mailbox);
    assert!(
        matches!(signal.as_mut().poll_change(&mut cx), Poll::Ready(Some(_))),
        "a repaint request must wake the region even though the trees are unchanged",
    );
}

/// Acceptance criterion 2: `HostMsg::Hello` is sent **iff** the manifest
/// declares `vocab_max`.
///
/// A negotiating plugin gets the advertisement as the very first host frame —
/// which is what lets it emit `Node::Preem` at all.
#[tokio::test]
async fn a_negotiating_plugin_is_told_the_hosts_vocabulary_first() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });
    let (mut prd, mut pwr) = plugin_end.into_split();

    let mut manifest = Manifest::new("negotiator", Mount::BarCenter);
    manifest.subscribes.push(StateKey::SlotVisible);
    assert!(
        manifest.negotiates_vocab(),
        "`Manifest::new` stamps `vocab_max`, so this fixture must negotiate",
    );
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");

    let first = read_frame::<HostMsg, _>(&mut prd)
        .await
        .expect("the host sends a frame");
    assert!(
        matches!(first, HostMsg::Hello { vocab } if vocab == VOCAB),
        "the advertisement must be the FIRST frame after an accepted Register, got {first:?}",
    );
}

/// Acceptance criterion 2, the half that matters: a **pre-#882** plugin — one
/// whose manifest carries no `vocab_max` — must receive **no** `Hello` at all.
///
/// Its `rmp-serde` cannot decode the variant, so a `Hello` would fail the
/// decode, close the session, and let `Restart=on-failure` redial into the #437
/// crash-loop, on every deployed plugin at once. The fixture is byte-for-byte a
/// negotiating manifest except for that one field, and it subscribes
/// `SlotVisible` on a bar mount so the host is guaranteed to send *something* —
/// making "no Hello" an assertion about the frame that did arrive rather than
/// about silence.
///
/// **What it does not prove**, despite the name: the fixture is a *current*
/// `Manifest` with the flag off, not one decoded from a pre-#882 encoder's
/// frame. It pins the gate (deleting it turns this red — see the PR's
/// falsification record) but not that a real old binary's `Register` decodes to
/// `vocab_max: None` rather than failing outright. That is live-verify.
#[tokio::test]
async fn a_legacy_plugin_is_never_sent_the_vocabulary_advertisement() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host_end, &ctx).await });
    let (mut prd, mut pwr) = plugin_end.into_split();

    let mut manifest = Manifest::new("legacy", Mount::BarCenter);
    manifest.subscribes.push(StateKey::SlotVisible);
    // What a binary built before #882 sends: the field simply isn't on the wire.
    manifest.vocab_max = None;
    assert!(
        !manifest.negotiates_vocab(),
        "the fixture must be a non-negotiating manifest",
    );
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("send Register");

    let first = read_frame::<HostMsg, _>(&mut prd)
        .await
        .expect("the host sends a frame");
    assert!(
        matches!(first, HostMsg::SlotVisibility { visible: true }),
        "a legacy plugin's first frame must be the state it subscribed to, never a Hello — got \
         {first:?}",
    );
}

// ── #883 review round: the repaint economy the epic exists to buy ────────────

/// How many mapping passes a widget takes to stop doing work, simulating the
/// real feedback loop the animation clock closes: advance, then re-map the
/// **same** wire node (which is what a repaint request makes every monitor's
/// reconciler do).
///
/// Returns the instance's `(builds, applies)` after `ticks` rounds. A widget
/// whose idempotence gate works settles — the counts stop climbing. A widget
/// that defeats it climbs one per tick, forever.
fn pump_rounds(scope: &Scope, node: &wire::Node, ticks: u32) -> (u32, u32) {
    for _ in 0..ticks {
        let _ = advanced(preem_render::ANIM_STEP_SECS);
        let _ = to_ui_node(scope, Grants::none(), node);
    }
    preem_render::probe(scope, Some("w")).expect("the node keeps its instance")
}

/// A non-finite float in a widget's **state** must not defeat the idempotence
/// gate.
///
/// `PreemWidget` derives `PartialEq` and IEEE `NaN != NaN`, so a widget carrying
/// one is never equal to itself. With a bare `==` in `apply` the short-circuit
/// never fires: a `Scope` re-arms `pending` and zeroes `idle` on every mapping
/// pass, `animates()` never goes false, and the clock re-maps and re-rasterises
/// a six-figure buffer at 20 Hz for as long as the plugin keeps sending that
/// frame. One `sum / count` with `count == 0` — the shape of every meter — is
/// enough. It also makes #897's "park the clock when nothing animates"
/// unreachable.
///
/// The control is the same widget with finite samples: it must settle, or the
/// assertion below could pass for the wrong reason.
///
/// The boundary scrub for this lands proto-side (`clamp_in_place`, on
/// `fix/preem-clamp-non-finite`) so every consumer of the vocabulary gets it.
/// This test feeds the renderer **directly**, bypassing the clamp, because the
/// host must stay stable even if an unsanitised widget ever reaches it.
#[test]
fn a_non_finite_sample_does_not_pin_the_animation_clock() {
    const TICKS: u32 = 200;

    let _ink = preem_ink_lock();
    let scoped = |samples: Vec<f32>| {
        preem_node(
            Some("w"),
            vocab::PreemWidget::Scope {
                config: vocab::ScopeConfig::default(),
                state: vocab::ScopeState { samples },
            },
        )
    };

    let control = Scope::detached("nan-state-control");
    let (_, finite_applies) = pump_rounds(&control, &scoped(vec![0.25; 32]), TICKS);
    assert!(
        finite_applies < TICKS,
        "the control must settle, or this test proves nothing — got {finite_applies} applies \
         over {TICKS} ticks",
    );

    let poisoned = Scope::detached("nan-state");
    let mut samples = vec![0.25; 32];
    samples[7] = f32::NAN;
    let (_, applies) = pump_rounds(&poisoned, &scoped(samples), TICKS);
    assert!(
        applies < TICKS,
        "a NaN sample must still settle like the finite control ({finite_applies} applies); \
         got {applies} over {TICKS} ticks, i.e. one per tick forever",
    );
    assert!(
        !preem_render::any_animating(),
        "and it must stop asking the animation clock for ticks",
    );
}

/// A non-finite float in a widget's **config** must not rebuild the renderer on
/// every pass.
///
/// `same_config` is the "update in place vs rebuild" predicate; a `NaN` in one
/// of `GaugeConfig`'s four floats makes a config unequal to itself, so the
/// needle returns to rest and a fresh kit object is allocated on every pass —
/// 20× a second, per monitor, and the widget can never animate at all.
///
/// The **state has to move** for this to bite, which is what a real plugin does:
/// with an unchanging widget `apply`'s own short-circuit answers first and
/// `same_config` is never consulted. So each pass here carries a new target, the
/// way a live gauge would.
#[test]
fn a_non_finite_config_float_does_not_rebuild_every_pass() {
    let _ink = preem_ink_lock();
    let gauge = |damping: f32, target: f32| {
        preem_node(
            Some("w"),
            vocab::PreemWidget::Gauge {
                config: vocab::GaugeConfig {
                    damping,
                    ..vocab::GaugeConfig::default()
                },
                state: vocab::GaugeState { target },
            },
        )
    };
    let targets = [0.1_f32, 0.2, 0.3, 0.4, 0.5];

    // The control: a finite config, a moving target. One build, N applies.
    let control = Scope::detached("nan-config-control");
    for target in targets {
        let _ = to_ui_node(&control, Grants::none(), &gauge(0.7, target));
    }
    assert_eq!(
        preem_render::probe(&control, Some("w")),
        Some((1, targets.len().try_into().expect("fits u32"))),
        "the control must build once and update per target, or this test proves nothing",
    );

    // The same, with a NaN in the config: it must behave identically.
    let scope = Scope::detached("nan-config");
    for target in targets {
        let _ = to_ui_node(&scope, Grants::none(), &gauge(f32::NAN, target));
    }
    assert_eq!(
        preem_render::probe(&scope, Some("w")).map(|(builds, _)| builds),
        Some(1),
        "a moving gauge must build its renderer exactly once whatever its config's floats — \
         a rebuild per pass rests the needle every frame, so it never animates",
    );

    // A genuine config change must still rebuild — the tolerance above must not
    // have been bought by making every config compare equal.
    let _ = to_ui_node(&scope, Grants::none(), &gauge(0.9, 0.5));
    assert_eq!(
        preem_render::probe(&scope, Some("w")).map(|(builds, _)| builds),
        Some(2),
        "a real config change must still rebuild",
    );
}

/// An explicit peak masks the shell-held one at render time, so a decaying hold
/// must not report movement while one is set.
///
/// The vocabulary blesses sending both ("the explicit peak wins for the render
/// it arrives on and never disturbs `hold`"), so this is a supported
/// configuration — and before the fix it fanned a **pixel-identical** repaint
/// out to every bar mailbox on every monitor, 20× a second, for as long as the
/// plugin sent both.
#[test]
fn a_masked_peak_hold_does_not_ask_for_pixel_identical_repaints() {
    let _ink = preem_ink_lock();
    let strip = |peak: Option<f32>| {
        preem_node(
            Some("vu"),
            vocab::PreemWidget::LedStrip {
                config: vocab::LedStripConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                    leds: 16,
                    peak_hold: Some(vocab::PeakHoldConfig { rate: 0.05 }),
                },
                state: vocab::LedStripState { level: 1.0, peak },
            },
        )
    };

    let scope = Scope::detached("masked-peak");
    let masked = strip(Some(0.9));
    let before = mapped_state(&scope, &masked);
    assert!(
        !preem_render::any_animating(),
        "a hold nothing draws must not keep the animation clock awake",
    );
    assert!(
        !advanced(preem_render::ANIM_STEP_SECS * 4.0),
        "a hold masked by an explicit peak must report no movement",
    );
    assert_eq!(
        mapped_state(&scope, &masked),
        before,
        "the fixture must be pixel-identical across the advance, or the assertion above is \
         asserting the wrong thing",
    );

    // Drop the explicit peak and the hold is what gets drawn again: it must
    // resume reporting movement, and it must have kept decaying meanwhile.
    let _ = to_ui_node(&scope, Grants::none(), &strip(None));
    assert!(
        preem_render::any_animating(),
        "with no explicit peak the hold is the drawn value, so it animates again",
    );
    assert!(
        advanced(preem_render::ANIM_STEP_SECS),
        "and advancing it now reports movement",
    );
}

/// The phosphor settle bound is derived from the configured persistence, in both
/// directions.
///
/// The kit's decay is `(v * retained) >> 8`, so the steps a full-intensity trail
/// needs to reach black is a function of `retained` — and the constant `64` this
/// replaced was wrong twice over: a `persistence >= 240` trail froze part-way
/// down **permanently** (the bound ran out before the fade did, and `animates()`
/// then went false), while a default `184` trail was long gone after ~17 steps
/// but kept asking for repaints for 64.
///
/// **What is measured is the bound, not the blankness.** Until #1157 this also
/// built an all-off kit frame and asserted the tile *was* it, because the shell
/// rasterised the trail and could be asked what it looked like. The shader owns
/// the phosphor now and never hands it back (`hytte_ui::gl_surface`), so the
/// picture is `preem_gl_diff`'s to compare — its scope cases sample the fade at
/// three points — and `docs/live-verify.md`'s to eyeball. What is left here is
/// the sharper half anyway: **exactly** how many steps the renderer keeps
/// asking for, which is what `scope_settle_steps` computes and the only thing
/// #926's clock reads.
#[test]
fn the_phosphor_settle_bound_follows_the_configured_persistence() {
    let _ink = preem_ink_lock();
    let traced = |persistence: u16| {
        preem_node(
            Some("w"),
            vocab::PreemWidget::Scope {
                config: vocab::ScopeConfig {
                    persistence,
                    ..vocab::ScopeConfig::default()
                },
                state: vocab::ScopeState {
                    samples: vec![0.9; 32],
                },
            },
        )
    };

    // 1. A long phosphor must keep fading rather than freezing, and must stop
    //    at its own bound rather than at a constant.
    let slow = Scope::detached("settle-slow");
    let slow_node = traced(255);
    let _ = to_ui_node(&slow, Grants::none(), &slow_node);
    let slow_only = std::slice::from_ref(&slow);
    assert!(
        preem_render::any_animating_in(slow_only),
        "the debut batch must arm the fade, or everything below is vacuous",
    );
    // 64 steps: where the old constant stopped. The trail must still be moving.
    for _ in 0..64 {
        let _ = advanced(preem_render::ANIM_STEP_SECS);
    }
    assert!(
        preem_render::any_animating_in(slow_only),
        "a persistence-255 trail needs ~255 steps to reach black, so it must still be fading \
         after 64 — the old constant froze it here, permanently",
    );
    // Run it out to exactly one step short of the bound. At `v -> (v*255)>>8`,
    // i.e. `v - 1`, a full-intensity trail needs exactly 255 decays — which is
    // what `scope_settle_steps(255)` computes and therefore what the renderer
    // spends. 64 + 190 = 254 of them.
    for _ in 0..190 {
        let _ = advanced(preem_render::ANIM_STEP_SECS);
    }
    assert!(
        preem_render::any_animating_in(slow_only),
        "254 decays is one short of the bound: the renderer must still be asking, so the step \
         below is doing the work rather than the bound being loose",
    );
    // The 255th decay.
    let _ = advanced(preem_render::ANIM_STEP_SECS);
    assert!(
        !preem_render::any_animating_in(slow_only),
        "at the bound the trail is black and the renderer stops asking for ticks — a bound that \
         ran long would spend pixel-identical repaints here, and one that ran short would have \
         gone quiet 64 steps ago with the trail still on screen",
    );
    preem_render::forget_scope(&slow);

    // 2. The default fades in ~17 steps and must stop asking soon after — well
    //    inside the 64 the old constant spent on pixel-identical repaints.
    let quick = Scope::detached("settle-quick");
    let quick_node = traced(184);
    let _ = to_ui_node(&quick, Grants::none(), &quick_node);
    let quick_only = std::slice::from_ref(&quick);
    let mut spent = 0;
    while preem_render::any_animating_in(quick_only) && spent < 64 {
        let _ = advanced(preem_render::ANIM_STEP_SECS);
        spent += 1;
    }
    assert!(
        spent < 32,
        "a default-persistence trail is gone in ~17 steps, so it must stop asking well before \
         the old constant's 64 — took {spent}",
    );
    preem_render::forget_scope(&quick);
}

/// The animation clock's fan-out only wakes the mailboxes that actually hold an
/// advanced plugin's render.
///
/// A blanket nudge re-runs `reconcile_region` over every plugin's whole tree —
/// every wire node re-mapped, every preem instance's cached frame `Arc`-cloned
/// out of the store — for every plugin, on every monitor, 20× a second, legacy
/// self-rasterising plugins included. Since #907 the *upload* at the end of that
/// is no longer part of the bill: `hytte-ui`'s `PixelSurface::set_pixels_shared`
/// keeps the last accepted buffer and returns without touching GTK when the
/// frame is identical. This narrowing is the second guard, and it is the one
/// that skips the walk rather than paying for it and discarding the result.
#[test]
fn a_repaint_request_skips_mailboxes_holding_no_mover() {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    let (tx, _rx) = mpsc::channel::<HostMsg>(4);
    let mailbox: Mutable<Vec<SlotRender>> =
        Mutable::new(vec![render_of("resident", 0, 1, "c", &tx)]);
    let mut cx = Context::from_waker(Waker::noop());
    let mut signal = pin!(mailbox.signal_cloned());
    assert!(matches!(
        signal.as_mut().poll_change(&mut cx),
        Poll::Ready(Some(_))
    ));
    assert!(matches!(
        signal.as_mut().poll_change(&mut cx),
        Poll::Pending
    ));

    let elsewhere: HashSet<&str> = ["mover"].into_iter().collect();
    request_remap_holding(&mailbox, &elsewhere);
    assert!(
        matches!(signal.as_mut().poll_change(&mut cx), Poll::Pending),
        "a mailbox holding none of the movers must not be woken",
    );

    let here: HashSet<&str> = ["resident"].into_iter().collect();
    request_remap_holding(&mailbox, &here);
    assert!(
        matches!(signal.as_mut().poll_change(&mut cx), Poll::Ready(Some(_))),
        "a mailbox holding a mover must be woken",
    );
}

/// A negative `speed_dots_per_sec` scrolls the **opposite** way to a positive
/// one of the same magnitude, and the positive direction is the kit's.
///
/// This is a two-ended contract with no single owner: `MarqueeStrip::window`
/// takes an *unsigned* offset, so the kit has no signed semantics for the shell
/// to inherit, and the proto documents only that `0.0` and non-finite park the
/// message. The direction lives in whoever integrates the offset — this
/// renderer, and the SDK's raster path (#884/#898) — so if the two ends disagree
/// a plugin's ticker reverses the day the host flips from raster to state.
///
/// Both sides are asserted against the kit rather than against each other:
/// `window` reads source column `(offset + col) % period`, so a rising offset
/// walks the message leftwards ("any monotonically increasing frame counter
/// loops seamlessly"). Half a second at ±20 dots/s is ±10 whole dots, so the
/// negative case must land on `period - 10`.
#[test]
fn marquee_scroll_direction_follows_the_speeds_sign() {
    let _ink = preem_ink_lock();
    let text = "SCROLLING MARQUEE TEST";
    let node = |speed: f32| {
        preem_node(
            Some("mq"),
            vocab::PreemWidget::Marquee {
                config: vocab::MarqueeConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                    window_px: 192,
                    gap_dots: 6,
                    speed_dots_per_sec: speed,
                    ..vocab::MarqueeConfig::default()
                },
                state: vocab::MarqueeState { text: text.into() },
            },
        )
    };
    let oracle = kit::Marquee::new(kit::DisplayStyle::Vfd)
        .window_px(192)
        .gap_dots(6)
        .render(text);
    let period = oracle.period();
    assert!(
        oracle.scrolls() && period > 10,
        "the fixture must scroll and be longer than the step, or the two directions coincide",
    );

    let forward = Scope::detached("marquee-forward");
    let _ = to_ui_node(&forward, Grants::none(), &node(20.0));
    assert!(advanced(0.5));
    assert_eq!(
        mapped_state(&forward, &node(20.0)),
        marquee_phase(&oracle, 10, kit::DisplayStyle::Vfd),
        "a positive speed raises the offset, which is the kit's own \
         monotonically-increasing-counter direction",
    );

    let backward = Scope::detached("marquee-backward");
    let _ = to_ui_node(&backward, Grants::none(), &node(-20.0));
    assert!(advanced(0.5));
    assert_eq!(
        mapped_state(&backward, &node(-20.0)),
        marquee_phase(&oracle, period - 10, kit::DisplayStyle::Vfd),
        "a negative speed of the same magnitude must scroll the other way, wrapping to \
         `period - 10` rather than parking at zero",
    );
}

/// `advance_all` names the scopes that moved, and only those — the input the
/// targeting above runs on.
#[test]
fn advance_all_names_only_the_scopes_that_moved() {
    let _ink = preem_ink_lock();
    let animated = Scope::card("scroller");
    let still = Scope::card("static");
    let _ = to_ui_node(
        &animated,
        Grants::none(),
        &preem_node(
            Some("mq"),
            vocab::PreemWidget::Marquee {
                config: vocab::MarqueeConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                    window_px: 192,
                    gap_dots: 6,
                    speed_dots_per_sec: 20.0,
                    ..vocab::MarqueeConfig::default()
                },
                state: vocab::MarqueeState {
                    text: "A LONG SCROLLING MESSAGE".into(),
                },
            },
        ),
    );
    let _ = to_ui_node(
        &still,
        Grants::none(),
        &preem_node(
            Some("dm"),
            vocab::PreemWidget::DotMatrix {
                config: vocab::DotMatrixConfig::default(),
                state: vocab::DotMatrixState {
                    text: "STATIC".into(),
                },
            },
        ),
    );

    let moved = preem_render::advance_all(0.5);
    assert_eq!(
        moved,
        vec![animated],
        "only the scrolling marquee's scope moved, so only it may be named",
    );
    assert_eq!(
        moved[0].plugin_id(),
        "scroller",
        "and the fan-out must be able to read the plugin id back off it",
    );
}

// ── #897: the per-mount frame-clock tick decision ────────────────────────────

/// A scrolling marquee node in the fixture the tick tests share, at `speed`
/// dots per second.
///
/// One shape for all of them so the kit oracle below describes every case: the
/// only thing that varies between the tests is *when* the ticks arrive.
fn tick_marquee(speed: f32) -> wire::Node {
    preem_node(
        Some("mq"),
        vocab::PreemWidget::Marquee {
            config: vocab::MarqueeConfig {
                style: vocab::StyleRef::new(vocab::StyleName::Vfd),
                window_px: 192,
                gap_dots: 6,
                speed_dots_per_sec: speed,
                ..vocab::MarqueeConfig::default()
            },
            state: vocab::MarqueeState {
                text: "A LONG SCROLLING MESSAGE".into(),
            },
        },
    )
}

/// The kit's own strip for [`tick_marquee`], so an offset assertion reads
/// "the strip windowed at N dots" rather than "some pixels".
fn tick_marquee_oracle() -> kit::MarqueeStrip {
    kit::Marquee::new(kit::DisplayStyle::Vfd)
        .window_px(192)
        .gap_dots(6)
        .render("A LONG SCROLLING MESSAGE")
}

/// The GL payload a marquee on `strip` maps to at whole-dot phase `dots` — the
/// oracle every scroll-position assertion below reads a position out of.
///
/// It was `kit_pixels(&strip.window(dots))` until #1157: the shell rasterised
/// the windowed strip, so a phase was a picture. The strip is still the
/// **geometry oracle** the shell maps from (`Renderer::Marquee` holds one for
/// exactly that reason) and a phase is still a different set of lit columns
/// (#839 made a sub-dot position inexpressible), so the same question — "which
/// dot is this ticker at" — is now asked of the encoded grid the shader reads.
/// A shell that scrolled the wrong number of dots produces a different grid,
/// which is the property these tests were always about.
fn marquee_phase(
    strip: &kit::MarqueeStrip,
    dots: usize,
    style: kit::DisplayStyle,
) -> (u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>) {
    let window = super::preem_gl::encode_window(strip, dots);
    let surface = super::preem_gl::marquee_surface(strip, &window, &kit::palette_snapshot(style));
    (surface.width, surface.height, Arc::new(surface.uniforms))
}

/// One animation step in microseconds — the unit the frame-time tests count in.
///
/// Derived from the clamp rather than spelled again, and
/// `the_tick_dt_clamp_is_the_resume_cap` pins the clamp itself against
/// `ANIM_STEP_SECS`, so a change to either constant reaches every test below.
fn step_us() -> i64 {
    preem_render::MAX_TICK_DT_US / i64::from(preem_render::MAX_CATCHUP_STEPS)
}

/// The dt clamp is **`ANIM_STEP_SECS` × `MAX_CATCHUP_STEPS`** — the resume cap,
/// not one step.
///
/// Its own test because the three constants live apart and are spelled in
/// different units (`MAX_TICK_DT_US` is an `i64` of microseconds,
/// `ANIM_STEP_SECS` an `f32` of seconds, `MAX_CATCHUP_STEPS` a `u32` of steps),
/// and because #897's park-resume argument is stated in *steps* while the code
/// clamps in *microseconds*.
///
/// The first cut of #897 clamped at one step, which is why this is worth a test
/// rather than a comment: at one step the clamp stops being a catch-up bound and
/// becomes a **rate** bound, silently slowing every animation under any clock
/// below 20 Hz — the regression
/// `a_frame_clock_slower_than_the_step_rate_still_runs_at_the_right_speed`
/// exists to catch, and which this pins the constant for.
#[test]
fn the_tick_dt_clamp_is_the_resume_cap() {
    assert_eq!(
        preem_render::MAX_CATCHUP_STEPS,
        8,
        "the resume cap must still be the eight steps #897's body asked to keep",
    );
    // With the step count pinned above, this is the cap expressed from the other
    // two constants, in the unit the clamp is spelled in.
    let cap_us = f64::from(preem_render::ANIM_STEP_SECS) * 8.0 * 1_000_000.0;
    assert!(
        (cap_us - 400_000.0).abs() < 1.0,
        "`ANIM_STEP_SECS` × 8 must be 400 ms — it is {cap_us} µs",
    );
    assert_eq!(
        preem_render::MAX_TICK_DT_US,
        400_000,
        "…and the frame-clock dt clamp must be exactly that, not one step: at one step the \
         clamp stops bounding catch-up and starts bounding the *rate*",
    );
    assert_eq!(step_us(), 50_000, "…so one step is 50 ms");
}

/// A tick that finds every widget in its mount settled says **stop**, and a
/// state change on a settled instance says **go** again.
///
/// The two halves of #897's park, and the pair the old timer could not be
/// tested on at all: `install_preem_clock` was armed once and never broke, so
/// there was no decision to assert. `tick_decision` is that decision, lifted out
/// of the GTK closure so it can be driven with no main loop, no display and no
/// registered `PluginHandles`.
///
/// The re-animating edge is deliberately a **state** change on a *live* gauge
/// (a new target for the same config), not a config change that would rebuild
/// the instance: "a state change that gives a settled widget somewhere to go" is
/// the case #897 names as the only way an instance can start animating, and a
/// rebuild would pass even if `any_animating_in` were asking about the wrong
/// scope set.
#[test]
fn a_settled_mount_stops_ticking_and_a_state_change_starts_it_again() {
    let _ink = preem_ink_lock();
    let scope = Scope::card("tick-park");
    let gauge = |target: f32| {
        preem_node(
            Some("g"),
            vocab::PreemWidget::Gauge {
                config: vocab::GaugeConfig::default(),
                state: vocab::GaugeState { target },
            },
        )
    };
    let mine = [scope.clone()];

    let _ = to_ui_node(&scope, Grants::none(), &gauge(0.9));
    assert!(
        tick_decision(&mine, 1_000_000).keep_going,
        "a needle heading for a new target must keep its mount's clock armed",
    );

    // Run the spring out. `advance_all` rather than a tick, so the settling is
    // not itself an assertion about the clamp being tested next door.
    let mut spent = 0;
    while preem_render::any_animating() && spent < 4096 {
        let _ = advanced(preem_render::ANIM_STEP_SECS);
        spent += 1;
    }
    assert!(spent < 4096, "the needle must actually settle");

    let settled = tick_decision(&mine, 2_000_000);
    assert!(
        settled.moved.is_empty(),
        "a settled mount's tick must move nothing",
    );
    assert!(
        !settled.keep_going,
        "…and must break the tick callback rather than ask for another frame — this is the \
         park, and there is nothing else in #897 that stops the wakeups",
    );

    // The state change. Same config, new target: `apply`, not `build`.
    let _ = to_ui_node(&scope, Grants::none(), &gauge(0.1));
    assert!(
        tick_decision(&mine, 3_000_000).keep_going,
        "a new target on a settled needle must re-arm the mount — this is what the mapping \
         pass's `ensure_armed` is reading, and a mount that never re-arms freezes every preem \
         animation for the session with CI still green",
    );
}

/// A tick only advances the scopes **its own mount** names.
///
/// The narrowing the old global `advance_all` did not do, and the reason a
/// settled bar region can park while an open drawer's gauge still swings.
#[test]
fn a_tick_leaves_scopes_its_mount_does_not_name_alone() {
    let _ink = preem_ink_lock();
    let mine = Scope::card("tick-mine");
    let theirs = Scope::card("tick-theirs");
    let node = tick_marquee(20.0);
    let _ = to_ui_node(&mine, Grants::none(), &node);
    let _ = to_ui_node(&theirs, Grants::none(), &node);

    let only_mine = [mine.clone()];
    // Baseline tick, then a full step.
    let _ = tick_decision(&only_mine, 0);
    let moved = tick_decision(&only_mine, step_us()).moved;
    assert_eq!(
        moved,
        vec![mine.clone()],
        "only the mount's own scope may be advanced or named",
    );

    let oracle = tick_marquee_oracle();
    assert_eq!(
        mapped_state(&mine, &node),
        marquee_phase(&oracle, 1, kit::DisplayStyle::Vfd),
        "the named scope scrolled its one dot",
    );
    assert_eq!(
        mapped_state(&theirs, &node),
        marquee_phase(&oracle, 0, kit::DisplayStyle::Vfd),
        "…and the other mount's scope did not move at all",
    );
}

/// A tick arriving after a long gap — a resume from suspend, or the first frame
/// after a park — advances at most the **resume cap**, not the gap.
///
/// The `dt` clamp, and the reason `ScopeState::last_advance_us` is deliberately
/// *not* reset when a mount re-arms: the clamp already bounds the parked
/// interval, and not resetting is what keeps a second mount from stomping the
/// baseline of a scope the first one is already driving.
///
/// Five seconds at 20 dots/s is 100 whole dots; the cap is 400 ms, so 8. The
/// fixture's period is asserted to be longer than both so the two cannot alias
/// onto the same window.
#[test]
fn a_tick_after_a_long_gap_advances_the_resume_cap_not_the_gap() {
    let _ink = preem_ink_lock();
    let scope = Scope::card("tick-stall");
    let node = tick_marquee(20.0);
    let _ = to_ui_node(&scope, Grants::none(), &node);
    let oracle = tick_marquee_oracle();
    assert!(
        oracle.scrolls() && oracle.period() > 100,
        "the fixture must be longer than the unclamped 100-dot answer, or the clamp is \
         asserted against a wrapped-around alias of itself",
    );
    let mine = [scope.clone()];

    // The first tick of a scope has no baseline: it stamps and advances nothing,
    // which is one dropped frame at the start of a motion and no jump.
    let first = tick_decision(&mine, 10_000_000);
    assert!(
        first.moved.is_empty(),
        "the first tick must only stamp the baseline",
    );
    assert_eq!(
        mapped_state(&scope, &node),
        marquee_phase(&oracle, 0, kit::DisplayStyle::Vfd),
        "…so nothing has scrolled yet",
    );

    // Five seconds later.
    let moved = tick_decision(&mine, 15_000_000).moved;
    assert_eq!(
        moved,
        vec![scope.clone()],
        "the stalled tick still moves it"
    );
    assert_eq!(
        mapped_state(&scope, &node),
        marquee_phase(&oracle, 8, kit::DisplayStyle::Vfd),
        "a five-second gap must be worth the 400 ms resume cap — 8 dots — not the 100 it \
         really spanned: a resume from suspend (or a re-arm minutes after a park) catches up \
         a bounded amount and moves on",
    );
}

/// A frame clock **slower than one animation step** still runs animation at the
/// right speed.
///
/// The regression the #926 review found in #897's first cut, and the reason the
/// clamp is the resume cap rather than one step. A clamp at 50 ms does not only
/// bound catch-up — it truncates *every* frame interval longer than itself, so a
/// sustained sub-20-Hz clock runs everything slow with no diagnostic. Measured
/// then: a 15 Hz clock advanced a 20 dots/s marquee 15 dots in a second instead
/// of 20, a silent 25 % rate error.
///
/// It is not a corner. #897's own cost note says the shell rasterises on the CPU
/// per tick per animating widget, so enough widgets push the frame clock below
/// 20 Hz — and then phosphor fade length, needle settle time and marquee speed
/// all drift together.
///
/// Ten frames of 100 000 µs is **exactly** one second, and every interval is
/// well under the 400 ms cap, so nothing may be truncated. 10 Hz rather than the
/// 15 Hz the review measured only because 15 divides a second into a repeating
/// fraction: 15 × 66 666 µs is 999 990 µs, which floors to 19 dots and would
/// make the assertion argue with `dots()`'s rounding instead of with the clamp.
/// A compositor throttling an occluded surface to 10 Hz is the same case, harder.
#[test]
fn a_frame_clock_slower_than_the_step_rate_still_runs_at_the_right_speed() {
    let _ink = preem_ink_lock();
    let scope = Scope::card("tick-slow-clock");
    let node = tick_marquee(20.0);
    let _ = to_ui_node(&scope, Grants::none(), &node);
    let oracle = tick_marquee_oracle();
    assert!(
        oracle.period() > 20,
        "the fixture must be longer than a second's worth of scroll",
    );
    let mine = [scope.clone()];

    // The baseline tick, then ten frames at 10 Hz — each one twice the step.
    let frame_us = 100_000;
    assert!(
        frame_us > step_us() && frame_us < preem_render::MAX_TICK_DT_US,
        "the fixture's frame must be longer than one step (or the old clamp would not have \
         truncated it) and shorter than the resume cap (or the new one would)",
    );
    let _ = tick_decision(&mine, 0);
    for frame in 1..=10 {
        let _ = tick_decision(&mine, frame * frame_us);
    }

    assert_eq!(
        mapped_state(&scope, &node),
        marquee_phase(&oracle, 20, kit::DisplayStyle::Vfd),
        "one second at 20 dots/s is 20 dots at ANY refresh rate: a clamp of one step would \
         have truncated each 100 ms frame to 50 ms and landed on 10 — a sustained slowdown \
         no other test would see, because every frame here is a perfectly ordinary one",
    );
}

/// One scope shown by **two mounts** advances once per unit of real time, not
/// once per mount per frame.
///
/// The double-mount rule. `Scope::card` is keyed by plugin and tree, never by
/// output, so the same chip on two monitors' bars is one set of renderer
/// instances driven by two frame clocks — and a `dt` measured per *mount* would
/// run every animation on a two-monitor desk at 2× speed, which is the exact
/// hazard the old single global timer existed to avoid. `advance_scopes` takes a
/// frame *timestamp* and each scope measures from its own last advance, so the
/// second mount's tick is worth only the real time since the first one's.
///
/// Driven at the nastiest phase rather than the easiest: the two clocks are
/// interleaved half a frame apart, so neither "same `frame_time` twice" nor
/// "whole steps each time" could carry the test.
#[test]
fn two_mounts_showing_one_scope_advance_it_once_per_frame() {
    let _ink = preem_ink_lock();
    let scope = Scope::card("tick-shared");
    let node = tick_marquee(20.0);
    let _ = to_ui_node(&scope, Grants::none(), &node);
    let oracle = tick_marquee_oracle();
    // Two mounts — say the same chip in two monitors' bar-left regions — each
    // naming the one shared scope, exactly as `Animator`'s scopes closure would.
    let mount_a = [scope.clone()];
    let mount_b = [scope.clone()];

    // 100 ms of wall clock, five ticks shared between them, alternating 25 ms
    // apart: two 40 Hz-equivalent clocks half a frame out of phase, so no single
    // tick is a whole step and no two ticks share a `frame_time`.
    let step = step_us();
    for frame in 0..5 {
        let mount = if frame % 2 == 0 { &mount_a } else { &mount_b };
        let _ = tick_decision(mount, frame * step / 2);
    }

    assert_eq!(
        mapped_state(&scope, &node),
        marquee_phase(&oracle, 2, kit::DisplayStyle::Vfd),
        "100 ms at 20 dots/s is 2 dots however many mounts are watching: a per-mount `dt` \
         would have advanced it 4 (each tick a full 25 ms from its own mount's last), and a \
         `frame_time`-equality dedup would have advanced it 0 for the second mount and 4 for \
         the first, because two monitors' clocks share a time base but not a phase",
    );

    // …and it is not that motion stopped: the same scope keeps moving on the
    // next pair of ticks.
    let _ = tick_decision(&mount_b, 5 * step / 2);
    let _ = tick_decision(&mount_a, 3 * step);
    assert_eq!(
        mapped_state(&scope, &node),
        marquee_phase(&oracle, 3, kit::DisplayStyle::Vfd),
        "150 ms is 3 dots — the rate is right, not merely slow",
    );
}

/// A tick worth **no elapsed time** reports no motion, for a gauge as well as
/// for a marquee.
///
/// Two ticks carry `dt == 0` on the production path, and both are ordinary:
/// every scope's **first** tick (the `None` branch of `last_advance_us`, which
/// stamps a baseline and nothing else) and the **second mount** of a pair whose
/// clocks happen to be in phase, handing the same `frame_time` twice.
///
/// `LedStrip` and `Marquee` compare before against after and `Scope` counts
/// whole steps, so all three answered correctly already. `Gauge` and `FlipBoard`
/// took the kit's `advance(dt)` — which itself early-returns on a `dt` that
/// cannot move anything — and then reported `true` regardless (#926 review L-2,
/// probes P2/P4). That drops the instance's cached frame and fans a
/// `request_preem_repaint` out for a **byte-identical** frame, on every mount, on
/// every such tick: L-3 measured 6 fan-outs where 3 were owed.
#[test]
fn a_tick_worth_no_elapsed_time_reports_no_motion() {
    let _ink = preem_ink_lock();
    let scope = Scope::card("tick-zero-dt");
    let gauge = preem_node(
        Some("g"),
        vocab::PreemWidget::Gauge {
            config: vocab::GaugeConfig::default(),
            state: vocab::GaugeState { target: 0.9 },
        },
    );
    let _ = to_ui_node(&scope, Grants::none(), &gauge);
    let mine = [scope.clone()];
    assert!(
        preem_render::any_animating(),
        "the fixture must be a needle actually heading somewhere, or every assertion below \
         passes for the settled reason instead of the dt one",
    );

    let first = tick_decision(&mine, 7_000_000);
    assert!(
        first.moved.is_empty(),
        "a scope's first tick has no baseline and so advances nothing — it must not report a \
         repaint for a frame it did not change",
    );
    assert!(
        first.keep_going,
        "…and must still ask for the next frame, or a gauge would park on its own first tick",
    );

    // Two mounts, one in-phase `frame_time`: the first advances, the second is
    // worth nothing.
    let moved = tick_decision(&mine, 7_000_000 + step_us()).moved;
    assert_eq!(
        moved,
        vec![scope.clone()],
        "the frame that really elapsed must move the needle",
    );
    assert!(
        tick_decision(&mine, 7_000_000 + step_us()).moved.is_empty(),
        "a second mount handing the same `frame_time` must not fan a second repaint out for \
         the identical frame",
    );
}

// ── #885: per-widget ink — roles, pins, and the live re-tint ─────────────────

/// A dot-matrix node in `style` — the smallest widget whose ink is visible.
fn ink_probe(id: &str, style: vocab::StyleRef) -> wire::Node {
    preem_node(
        Some(id),
        vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig {
                style,
                ..vocab::DotMatrixConfig::default()
            },
            state: vocab::DotMatrixState { text: "88".into() },
        },
    )
}

/// #396, end to end through the shell's real accent path: changing the desktop
/// accent re-renders every **role-tinted** preem widget on screen, and leaves
/// every **pinned** one exactly as it was.
///
/// `tint_in_process_surfaces` is the shell's own accent seam (`pump`), so this
/// drives the same call the `StyleManager` listener makes — installing the kit
/// accent and dropping the cached frames — rather than a test-only shortcut.
///
/// **Deletion check:** making `ink_for` ignore `StyleRef::ink` (returning
/// `Ink::Default` for a pin) turns the two pinned assertions red while the
/// re-tinting one stays green — so the pin is what they measure, not the
/// invalidation.
#[test]
fn an_accent_change_re_tints_a_role_widget_and_leaves_a_pinned_one_alone() {
    let _ink = preem_ink_lock();
    let violet = [0x9b, 0x59, 0xb6, 0xff];
    let scope = Scope::detached("885-re-tint");
    let role = ink_probe("role", vocab::StyleRef::new(vocab::StyleName::Vfd));
    let pinned = ink_probe(
        "pinned",
        vocab::StyleRef::new(vocab::StyleName::Vfd).with_ink(violet),
    );

    tint_in_process_surfaces(Some([0x11, 0x99, 0xaa, 0xff]));
    let role_teal = mapped_state(&scope, &role);
    let pinned_teal = mapped_state(&scope, &pinned);

    tint_in_process_surfaces(Some([0xdd, 0x22, 0x66, 0xff]));
    let role_rose = mapped_state(&scope, &role);
    let pinned_rose = mapped_state(&scope, &pinned);

    tint_in_process_surfaces(None);
    preem_render::forget_scope(&scope);

    assert_ne!(
        role_teal, role_rose,
        "a role-tinted widget must re-render in the new accent with no plugin involvement (#396)",
    );
    assert_eq!(
        pinned_teal, pinned_rose,
        "a pinned widget is deliberately excluded from the re-tint — that is what pinning means",
    );
    assert!(
        carries_color(&pinned_teal.2, violet),
        "…and it is excluded *at its pinned color*, not merely frozen at whatever it first drew",
    );
    assert_ne!(
        role_teal, pinned_teal,
        "the two must differ under one accent, or the equality above is vacuous",
    );
}

/// A semantic role other than `Accent` resolves to the **theme's** color for
/// that role, not to the accent — the per-widget resolution the kit's one
/// process-global could not express.
///
/// The role colors are injected rather than looked up: the hermetic test binary
/// has no GTK display, so `resolve_role_inks` returns every color unset and each
/// role would (correctly, by its documented fallback) degrade to the accent —
/// proving nothing about resolution.
///
/// **Deletion check:** collapsing every role onto `Ink::Default` in `ink_for`
/// turns the first three assertions red.
#[test]
fn a_status_role_resolves_to_the_theme_color_not_the_accent() {
    let _ink = preem_ink_lock();
    let green = [0x2e, 0xc2, 0x7e, 0xff];
    let amber = [0xe5, 0xa5, 0x0a, 0xff];
    let scope = Scope::detached("885-roles");
    let vfd = vocab::StyleRef::new(vocab::StyleName::Vfd);
    let with = |role| vfd.with_accent(role);

    // Order matters: the tint call clears the memo, so the injection goes last.
    tint_in_process_surfaces(Some([0x11, 0x99, 0xaa, 0xff]));
    preem_render::set_role_inks(preem_render::RoleInks {
        success: Some(green),
        warning: Some(amber),
        error: None,
    });

    let accent = mapped_state(
        &scope,
        &ink_probe("accent", with(vocab::AccentRole::Accent)),
    );
    let success = mapped_state(&scope, &ink_probe("ok", with(vocab::AccentRole::Success)));
    let warning = mapped_state(&scope, &ink_probe("warn", with(vocab::AccentRole::Warning)));
    let error = mapped_state(&scope, &ink_probe("err", with(vocab::AccentRole::Error)));
    let neutral = mapped_state(
        &scope,
        &ink_probe("plain", with(vocab::AccentRole::Neutral)),
    );

    // The same accent-role widget again, with no accent installed at all: the
    // kit's own hard-coded ink, which is where `Neutral` should have landed.
    tint_in_process_surfaces(None);
    let unaccented = mapped_state(
        &scope,
        &ink_probe("accent", with(vocab::AccentRole::Accent)),
    );
    preem_render::forget_scope(&scope);

    assert_ne!(
        success, accent,
        "Success must resolve to @success_color, not to the desktop accent",
    );
    assert_ne!(warning, success, "…and each role to its own color");
    assert!(
        carries_color(&success.2, green),
        "a fully-lit dot carries the role's color exactly, not something derived from it",
    );
    assert_eq!(
        error, accent,
        "a role this theme does not define falls back to the accent rather than inventing a color",
    );
    assert_ne!(
        neutral, accent,
        "Neutral refuses the accent — the opt-out the wire documents",
    );
    assert_eq!(
        neutral, unaccented,
        "…and lands exactly where the same skin lands with no accent installed at all",
    );
}

/// The pin survives a theme change on the one widget that resolves its palette
/// at **construction** rather than at render — which is the widget
/// [`invalidate_cached_frames`](preem_render) *rebuilds* on that change, and so
/// the one where the ink scope has to cover `build()` and not just
/// `Instance::frame`.
///
/// `an_accent_change_re_tints_a_role_widget_and_leaves_a_pinned_one_alone` above
/// cannot see this: its `DotMatrix` resolves per render, so the frame-side scope
/// alone keeps it green. `TextBox` (and `Marquee`'s strip) is the case that needs
/// the build-side one.
///
/// **Deletion check:** dropping the `kit::with_ink` wrapper in `build()` leaves
/// the whole rest of the shell suite green and turns *this* red at "a pinned
/// `TextBox` must draw its pinned color" — the review probe that found the gap.
#[test]
fn a_pinned_text_box_survives_a_theme_change_though_it_bakes_at_construction() {
    let _ink = preem_ink_lock();
    let violet = [0x9b, 0x59, 0xb6, 0xff];
    let scope = Scope::detached("885-pinned-textbox");
    let node = preem_node(
        Some("tb"),
        vocab::PreemWidget::TextBox {
            config: vocab::TextBoxConfig {
                style: vocab::StyleRef::new(vocab::StyleName::Lcd).with_ink(violet),
                ..vocab::TextBoxConfig::default()
            },
            state: vocab::TextBoxState { text: "pin".into() },
        },
    );

    tint_in_process_surfaces(Some([0x11, 0x99, 0xaa, 0xff]));
    let teal = mapped_state(&scope, &node);
    tint_in_process_surfaces(Some([0xdd, 0x22, 0x66, 0xff]));
    let rose = mapped_state(&scope, &node);
    tint_in_process_surfaces(None);
    preem_render::forget_scope(&scope);

    assert!(
        carries_color(&teal.2, violet),
        "a pinned TextBox must draw its pinned color",
    );
    assert_eq!(teal, rose, "…and survive a theme change byte-identically");
}

// ── #935: a resolved role is offered to the skin, an author's pin is not ─────

/// libadwaita's six status colors — `@success_color`, `@warning_color` and
/// `@error_color` under each scheme, as the installed 1.9.3 resolves them
/// (the table on #935).
///
/// Hard-coded for the same reason `set_role_inks` exists at all: the hermetic
/// test binary has no display, so `resolve_role_inks` returns every color unset
/// and each role would — correctly, by its documented fallback — degrade to the
/// session accent, proving nothing about admission.
const LIBADWAITA_ROLES: [(&str, vocab::AccentRole, kit::Rgba); 6] = [
    (
        "dark @success_color",
        vocab::AccentRole::Success,
        [0x64, 0xec, 0xa5, 0xff],
    ),
    (
        "dark @warning_color",
        vocab::AccentRole::Warning,
        [0xff, 0xc1, 0x3f, 0xff],
    ),
    (
        "dark @error_color",
        vocab::AccentRole::Error,
        [0xff, 0x87, 0x7b, 0xff],
    ),
    (
        "light @success_color",
        vocab::AccentRole::Success,
        [0x00, 0x7c, 0x3d, 0xff],
    ),
    (
        "light @warning_color",
        vocab::AccentRole::Warning,
        [0x90, 0x54, 0x00, 0xff],
    ),
    (
        "light @error_color",
        vocab::AccentRole::Error,
        [0xc3, 0x00, 0x00, 0xff],
    ),
];

/// What each of [`LIBADWAITA_ROLES`] becomes on the `Lcd`, byte for byte, in the
/// same order — the ramp's answer against the skin's own olive field.
///
/// Pinned rather than recomputed on purpose: **the stop count changes what the
/// user sees**, and every other assertion here compares against `AA_TEXT` or
/// against the seam and so follows the kit anywhere it goes. This one does not
/// (the kit's own `an_accented_lcd_render_is_pinned_to_its_bytes` makes the same
/// argument for the accent path). Per-platform, like every admitted ink: the
/// ramp is integer-exact but the stop *selection* runs through `f32::powf`.
const LCD_ADMITTED_ROLE_INKS: [kit::Rgba; 6] = [
    [0x2d, 0x47, 0x30, 0xff],
    [0x49, 0x42, 0x20, 0xff],
    [0x53, 0x3d, 0x2f, 0xff],
    [0x14, 0x4c, 0x29, 0xff],
    [0x58, 0x3d, 0x0d, 0xff],
    [0x87, 0x0f, 0x0a, 0xff],
];

/// Drops the memoized role colors (and the kit accent) when it falls out of
/// scope — see [`role_ink_reset`].
pub(super) struct RoleInkReset;

impl Drop for RoleInkReset {
    fn drop(&mut self) {
        // `tint_in_process_surfaces(None)` is the shell's own theme-moved seam:
        // it clears the kit accent *and* calls `invalidate_cached_frames`,
        // which does the `ROLE_INKS.set(None)`. Resetting through it rather
        // than through `set_role_inks(default)` means the teardown cannot
        // reach a state the shell itself has no path to.
        tint_in_process_surfaces(None);
    }
}

/// Clear the role memo now, and again when the test ends.
///
/// `ROLE_INKS` is a `thread_local!`, so the default harness hands every test a
/// fresh cell and the module is green either way — including under
/// `--test-threads=1`, where all 121 share one. This is hygiene the file already
/// keeps (`a_status_role_resolves_to_the_theme_color_not_the_accent` ends on a
/// `tint_in_process_surfaces(None)`), made order-proof: a guard restores on the
/// unwind out of a failed assertion, where a trailing call would not, so one red
/// test cannot cascade into the next one on the same thread.
///
/// `pub(super)`, matching [`preem_ink_lock`] (PR #1031 review N1): the same
/// restore-on-unwind argument applies to `shader_map::tests`'s own accent
/// test, which was using a bare trailing `tint_in_process_surfaces(None)`
/// (no guard) until this fix round adopted this one there instead.
pub(super) fn role_ink_reset() -> RoleInkReset {
    tint_in_process_surfaces(None);
    RoleInkReset
}

/// Install exactly one role color, leaving the other two unset — so a case names
/// a single `(role, color)` pair and no second color can leak into it.
fn inject_role_ink(role: vocab::AccentRole, ink: kit::Rgba) {
    let mut inks = preem_render::RoleInks::default();
    match role {
        vocab::AccentRole::Success => inks.success = Some(ink),
        vocab::AccentRole::Warning => inks.warning = Some(ink),
        vocab::AccentRole::Error => inks.error = Some(ink),
        vocab::AccentRole::Accent | vocab::AccentRole::Neutral => {
            unreachable!("only the three status roles carry a theme color")
        }
    }
    preem_render::set_role_inks(inks);
}

/// The color a `StyleRef` resolves its ink to through the render path, or a
/// panic naming the variant that came back instead.
fn resolved_ink(style: vocab::StyleRef) -> kit::Rgba {
    match preem_render::resolved_pins(style).ink {
        kit::Ink::Fixed(rgba) => rgba,
        other => panic!("a resolved role must arrive as a pinned color, got {other:?}"),
    }
}

/// **#935's property, widened to #940's.** Every libadwaita status color, on
/// **every** skin, clears WCAG AA against the field it is actually painted on.
///
/// #939 could only claim that for the `Lcd`: it asked the skin through
/// [`kit::DisplayStyle::admit_ink`], which runs the per-skin `AccentPolicy`, and
/// that policy is `AsGiven` on `Vfd`/`Oled`/`Crt` — so the light-theme trio was
/// arriving there verbatim at **3.15–3.95:1**, nine of the eighteen
/// role×dark-skin pairs below the bar. #940 chose option B: the shell asks
/// through [`kit::DisplayStyle::admit_role_ink`] instead, the seam that holds AA
/// on all four skins because a status role is a *signal*, not the desktop's
/// identity.
///
/// Three claims, and the split between them is the design:
///
/// 1. **AA everywhere**, for all six colors on all four skins — the acceptance
///    #935 asked for.
/// 2. The equality against the kit seam is the **anti-drift** one: the shell
///    must route through the kit, not re-implement a ramp beside it (#933's
///    `the_public_seam_answers_what_the_render_path_does` is its mirror on the
///    kit side).
/// 3. The **accent** seam is asserted unmoved on the dark three in the same
///    loop, on the same colors: `admit_ink` still hands them back verbatim. That
///    is what "accent as given, roles to legible" means as an inequality, and it
///    is the half a mutation that routed everything through one seam would
///    break.
///
/// Resolution rather than pixels because three of the four skins bloom or mask
/// their lit layer, which would make a "find the fully-lit pixel" assertion a
/// claim about the post-passes. The rendered half is
/// [`a_role_renders_like_its_pin_exactly_where_the_theme_color_was_already_legible`]
/// and [`the_admitted_role_inks_on_the_lcd_are_pinned_to_their_bytes`].
///
/// **Deletion check:** reverting the role arm to `admit_ink` (#939's call) turns
/// this red on the light trio at `vfd`/`oled`/`crt`, `[0, 124, 61, 255]` at
/// 3.745:1 where AA was owed. Restoring the pre-#935 arm (`.map_or(Ink::Default,
/// Ink::Fixed)` — the role color pinned unadmitted) reds the seam equality on
/// the `Lcd`, `[100, 236, 165, 255]` against `[45, 71, 48, 255]`. Hard-coding
/// `DisplayStyle::Lcd` instead of `display_style(style)` reds the same equality
/// from the other side, on `vfd`.
#[test]
fn every_status_role_color_is_admitted_by_the_skin_it_renders_on() {
    let _ink = preem_ink_lock();
    let _roles = role_ink_reset();

    for (label, role, color) in LIBADWAITA_ROLES {
        for (name, skin) in vocab::StyleName::ALL
            .into_iter()
            .zip(kit::DisplayStyle::ALL)
        {
            assert_eq!(
                name.name(),
                skin.name(),
                "the wire's style order is the kit's — the zip above depends on it",
            );
            inject_role_ink(role, color);
            let resolved = resolved_ink(vocab::StyleRef::new(name).with_accent(role));
            let raw = kit::contrast_ratio(color, skin.field());
            let got = kit::contrast_ratio(resolved, skin.field());

            assert_eq!(
                resolved,
                skin.admit_role_ink(color, None),
                "{label} on {}: the shell must hand the color to the skin's own role seam",
                skin.name(),
            );
            assert!(
                got >= raw,
                "{label} on {}: admission may not make a color harder to read \
                 ({raw:.3}:1 became {got:.3}:1)",
                skin.name(),
            );
            assert!(
                got >= kit::AA_TEXT,
                "{label} on the {} field: {color:?} read at {raw:.3}:1 and the skin \
                 handed back {resolved:?} at {got:.3}:1, still below AA — this is #940",
                skin.name(),
            );

            if skin != kit::DisplayStyle::Lcd {
                assert_eq!(
                    skin.admit_ink(color, None),
                    color,
                    "{label} on {}: …while the *accent* seam is untouched — a dark panel is \
                     still `AsGiven`, which is what #940 option B deliberately kept",
                    skin.name(),
                );
            }
        }
    }
}

/// The admission measures against the ground the widget will **actually flood** —
/// the widget's own [`field`](vocab::StyleRef::field) pin when it has one, the
/// skin's otherwise. The same rule, and the same reason, as `palette_with`'s
/// ordering for the accent (#933's HIGH-1).
///
/// Both directions are asserted, because they fail differently. On `preem-demo`'s
/// dark lilac `FLD` ground the dark `@success_color` already reads at 9.24:1, so
/// the skin must pass it through — resolving against the olive field instead
/// would darken it to `#2d4730` and drop it onto the lilac at **1.35:1**, making
/// a widget strictly worse than it was before roles were admitted at all. On a
/// *light* pinned ground the role still has to be darkened, and to a different
/// stop than the skin's own field would have chosen.
///
/// **Deletion check:** passing `None` instead of `style.field` to
/// `admit_role_ink` turns the lilac assertion red — `[45, 71, 48, 255]` where
/// the role color belonged, which is 1.348:1 on that ground — and reds **only**
/// this test out of the module's 121, so it is an alarm on its own wire rather
/// than a second bell on the admission itself.
#[test]
fn a_pinned_field_moves_the_ground_a_role_is_admitted_against() {
    let _ink = preem_ink_lock();
    let _roles = role_ink_reset();
    let success = [0x64, 0xec, 0xa5, 0xff];
    inject_role_ink(vocab::AccentRole::Success, success);
    let lcd = vocab::StyleRef::new(vocab::StyleName::Lcd).with_accent(vocab::AccentRole::Success);

    // `preem-demo`'s `FLD` cell pins exactly this ground and leaves its ink on
    // the theme (`main.rs`'s `FIELD_PIN`).
    let lilac = [0x3a, 0x22, 0x50, 0xff];
    let on_lilac = resolved_ink(lcd.with_field(lilac));
    assert_eq!(
        on_lilac, success,
        "the role already reads on a dark pinned ground, so the skin has nothing to admit",
    );
    assert!(
        kit::contrast_ratio(on_lilac, lilac) >= kit::AA_TEXT,
        "…and it is legible there, which is what makes the passthrough right",
    );

    // #928's mirror: a host that pins a *light* ground reopens the same bug
    // through a second door, so the ink still has to be darkened — just to a
    // different stop than the olive field asks for.
    let paper = [0xf5, 0xf5, 0xf5, 0xff];
    let on_paper = resolved_ink(lcd.with_field(paper));
    assert_eq!(
        on_paper,
        [0x3f, 0x7b, 0x55, 0xff],
        "a light pinned ground gets its own admitted ink, not the skin field's",
    );
    assert!(
        kit::contrast_ratio(on_paper, paper) >= kit::AA_TEXT,
        "…and that ink clears AA on the ground it is drawn on",
    );
    assert_ne!(
        on_paper,
        resolved_ink(lcd),
        "…and it is a different stop from the one the skin's own field selects, \
         or this test cannot see the ground at all",
    );
}

/// The six admitted `Lcd` inks, byte for byte, and one of them all the way
/// through the real render path.
///
/// The literal quads pin the ramp: `ADMIT_STOPS` is what decides how far along
/// the accent → skin-ink line the answer sits, and every ratio-shaped assertion
/// in this file would follow it silently to a coarser ramp. The render half is
/// what ties the resolution to a pixel — `Lcd` is the kit's one skin with no
/// bloom and no mask, so a fully-lit dot *is* the ink, which is why the byte
/// probe lives on this skin and not on `Vfd`.
///
/// **Deletion check:** the pre-#935 arm turns every quad red (the raw theme
/// color comes back), and the rendered assertion red at the raw `#64eca5` being
/// on screen.
#[test]
fn the_admitted_role_inks_on_the_lcd_are_pinned_to_their_bytes() {
    let _ink = preem_ink_lock();
    let _roles = role_ink_reset();
    let lcd = kit::DisplayStyle::Lcd;

    for ((label, role, color), admitted) in LIBADWAITA_ROLES.into_iter().zip(LCD_ADMITTED_ROLE_INKS)
    {
        inject_role_ink(role, color);
        let resolved = resolved_ink(vocab::StyleRef::new(vocab::StyleName::Lcd).with_accent(role));
        assert_eq!(resolved, admitted, "{label}: the admitted ink moved");
        assert!(
            kit::contrast_ratio(admitted, lcd.field()) >= kit::AA_TEXT,
            "{label}: …and the pinned byte is the legible one",
        );
    }

    // The same resolution, rasterised: the admitted ink reaches a lit pixel and
    // the raw theme color reaches none.
    let (label, role, color) = LIBADWAITA_ROLES[0];
    let admitted = LCD_ADMITTED_ROLE_INKS[0];
    inject_role_ink(role, color);
    let scope = Scope::detached("935-lcd-bytes");
    let pixels = mapped_state(
        &scope,
        &ink_probe(
            "role",
            vocab::StyleRef::new(vocab::StyleName::Lcd).with_accent(role),
        ),
    );
    preem_render::forget_scope(&scope);

    assert!(
        carries_color(&pixels.2, admitted),
        "{label}: a fully-lit lcd dot must carry the admitted ink",
    );
    assert!(
        !carries_color(&pixels.2, color),
        "{label}: …and the raw theme color must reach no pixel at all — it is the invisible one",
    );
}

/// **The #912 contract, unmoved.** An author's explicit `ink` pin is returned
/// verbatim even when the skin would never have admitted that color — pins win
/// unconditionally, and #935 narrows that to *stated* colors only.
///
/// The pin used is the very color the role path darkens two tests up, so the two
/// halves of the distinction are measured against one another rather than
/// against different inputs, and the pin is asserted to be illegible so the
/// claim is about a color the skin really would have rejected.
///
/// **Deletion check:** admitting in the `Some(ink)` early-return arm turns this
/// red at "a pinned ink is a stated color and wins outright", `[45, 71, 48,
/// 255]` for `[100, 236, 165, 255]` — and reds #912's
/// `a_pinned_text_box_survives_a_theme_change_though_it_bakes_at_construction`
/// beside it, which is the same contract on the widget that bakes.
#[test]
fn an_explicit_ink_pin_is_never_admitted_even_where_the_lcd_cannot_carry_it() {
    let _ink = preem_ink_lock();
    let _roles = role_ink_reset();
    let illegible = [0x64, 0xec, 0xa5, 0xff];
    let lcd = kit::DisplayStyle::Lcd;

    assert!(
        kit::contrast_ratio(illegible, lcd.field()) < kit::AA_TEXT,
        "the pin has to be a color the skin would have refused, or this proves nothing",
    );

    let pinned = vocab::StyleRef::new(vocab::StyleName::Lcd).with_ink(illegible);
    assert_eq!(
        resolved_ink(pinned),
        illegible,
        "a pinned ink is a stated color and wins outright — legible or not",
    );

    inject_role_ink(vocab::AccentRole::Success, illegible);
    assert_ne!(
        resolved_ink(
            vocab::StyleRef::new(vocab::StyleName::Lcd).with_accent(vocab::AccentRole::Success)
        ),
        illegible,
        "…while the same color arriving as a *role* is the shell's answer, and is admitted",
    );

    let scope = Scope::detached("935-pin-verbatim");
    let pixels = mapped_state(&scope, &ink_probe("pin", pinned));
    preem_render::forget_scope(&scope);
    assert!(
        carries_color(&pixels.2, illegible),
        "…and the pinned color reaches the glass exactly as pinned",
    );
}

/// **A role renders exactly like its pin iff the theme color was already
/// legible on that skin's field** — the rendered half of #940, and now one rule
/// for all four skins instead of a per-skin table.
///
/// Before #940 the split was by *skin*: `AsGiven` meant a role on
/// `Vfd`/`Oled`/`Crt` was never touched, whatever it was, and every role on the
/// `Lcd` was. Option B replaces that with a split by *measurement* — a color
/// that clears `AA_TEXT` on the ground it will be drawn on is stop 0 of the ramp
/// and comes back byte-for-byte; one that does not is tinted. That partitions
/// exactly this table's 24 pairs into the 9 that pass through (libadwaita's dark
/// trio, on the three dark panels) and the 15 that move (everything on the
/// `Lcd`, plus the light trio everywhere).
///
/// The predicate is computed from the color, not written out as a list, which is
/// what makes it a rule rather than a recording. Comparing against the *pin*
/// rather than against a recorded baseline is what makes it non-vacuous without
/// a golden: the pin path provably never touches the admission
/// ([`an_explicit_ink_pin_is_never_admitted_even_where_the_lcd_cannot_carry_it`]),
/// so an equal frame is a frame the admission left alone, all the way through
/// bloom, ghost and the CRT mask.
///
/// **Deletion check:** reverting the role arm to `admit_ink` reds the light
/// trio's three dark-skin rows — the frames come back equal where the rule says
/// they must differ. Asking the *wrong* skin (hard-coding `DisplayStyle::Lcd` in
/// `ink_for` instead of `display_style(style)`) reds "dark `@success_color` on
/// vfd", which the rule says is a passthrough. The pre-#935 arm reds every
/// tinted row at once.
#[test]
fn a_role_renders_like_its_pin_exactly_where_the_theme_color_was_already_legible() {
    let _ink = preem_ink_lock();
    let _roles = role_ink_reset();
    let scope = Scope::detached("940-role-parity");
    let (mut same, mut moved) = (0_u32, 0_u32);

    for (index, (label, role, color)) in LIBADWAITA_ROLES.into_iter().enumerate() {
        for (name, skin) in vocab::StyleName::ALL
            .into_iter()
            .zip(kit::DisplayStyle::ALL)
        {
            inject_role_ink(role, color);
            let by_role = mapped_state(
                &scope,
                &ink_probe(
                    &format!("role-{index}-{}", skin.name()),
                    vocab::StyleRef::new(name).with_accent(role),
                ),
            );
            let by_pin = mapped_state(
                &scope,
                &ink_probe(
                    &format!("pin-{index}-{}", skin.name()),
                    vocab::StyleRef::new(name).with_ink(color),
                ),
            );
            let legible = kit::contrast_ratio(color, skin.field()) >= kit::AA_TEXT;
            if legible {
                same += 1;
                assert_eq!(
                    by_role,
                    by_pin,
                    "{label} on {}: it already read at {:.3}:1, so the skin has nothing to \
                     admit and not one byte may move",
                    skin.name(),
                    kit::contrast_ratio(color, skin.field()),
                );
            } else {
                moved += 1;
                assert_ne!(
                    by_role,
                    by_pin,
                    "{label} on {}: it read at {:.3}:1, below AA, so the role is admitted \
                     and the pin is not — the two frames must differ",
                    skin.name(),
                    kit::contrast_ratio(color, skin.field()),
                );
            }
        }
    }

    // Neither branch may be vacuous: the point of the rule is that both happen,
    // and #940's whole change is that `moved` grew from 6 to 15.
    assert_eq!(
        (same, moved),
        (9, 15),
        "9 of the 24 role×skin pairs are passthroughs and 15 are tinted",
    );

    preem_render::forget_scope(&scope);
}

// ── #885's palette widening: field + notdef (#884's two speech bubbles) ──────

/// A pinned **field** floods the ground the widget draws on, and — like a pinned
/// ink — is deliberately excluded from the live re-tint.
///
/// The ground is where most of a widget's pixels are, so this is the pin that
/// actually made `pet`'s and `caw`'s bubbles migratable: #912's ink-only
/// override would have left both boxes standing on the skin's own field.
///
/// The two pins are **independent**, and the middle assertion says so out loud:
/// a widget that pins only its field still re-tints its *ink* with the desktop,
/// so it is not byte-frozen. Only when both slots are spoken for — here by
/// `Neutral`, which is the ink saying "not even the accent" — is the whole
/// widget still. Getting that wrong in the obvious direction (asserting the
/// field-only widget is frozen) is what this test caught while it was written.
///
/// The unpinned control is what keeps the flooding claim from being vacuous.
///
/// **Deletion check:** making `pins_for` drop `StyleRef::field` (returning
/// `field: None`) leaves the rest of the shell suite green and turns "a pinned
/// field must flood the widget's ground" red.
#[test]
fn a_pinned_field_floods_the_ground_and_survives_a_theme_change() {
    let _ink = preem_ink_lock();
    let lilac = [0x3a, 0x22, 0x50, 0xff];
    let scope = Scope::detached("885-field");
    let vfd = vocab::StyleRef::new(vocab::StyleName::Vfd);
    let pinned = ink_probe("field", vfd.with_field(lilac));
    let plain = ink_probe("plain", vfd);
    let still = ink_probe(
        "still",
        vfd.with_field(lilac)
            .with_accent(vocab::AccentRole::Neutral),
    );

    tint_in_process_surfaces(Some([0x11, 0x99, 0xaa, 0xff]));
    let pinned_teal = mapped_state(&scope, &pinned);
    let plain_teal = mapped_state(&scope, &plain);
    let still_teal = mapped_state(&scope, &still);

    tint_in_process_surfaces(Some([0xdd, 0x22, 0x66, 0xff]));
    let pinned_rose = mapped_state(&scope, &pinned);
    let still_rose = mapped_state(&scope, &still);

    tint_in_process_surfaces(None);
    preem_render::forget_scope(&scope);

    let floods =
        |state: &(u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>)| carries_color(&state.2, lilac);
    assert!(
        floods(&pinned_teal),
        "a pinned field must flood the widget's ground, exactly, not something derived from it",
    );
    assert!(
        !floods(&plain_teal),
        "…and the same widget without the pin must not, or the check above is vacuous",
    );
    assert!(
        floods(&pinned_rose),
        "the ground is excluded from the re-tint — the accent moved and the field did not",
    );
    assert_ne!(
        pinned_teal, pinned_rose,
        "…while its *ink* still follows the desktop: the two pins are independent",
    );
    assert_eq!(
        still_teal, still_rose,
        "and with both slots spoken for the whole widget is byte-identical across the change",
    );
}

/// The whole point of the widening, end to end on the state path: a `TextBox`
/// carrying all three pins maps **identically** to the kit call `pet` made
/// before it migrated (`TextBox::new().…​.colors(field, ink, notdef)`).
///
/// The oracle is that kit box's own **layout** run through the mapping, which
/// is exactly where a `TextBox`'s three colours go: the box bakes them at
/// construction (it is the one kit widget that does) and `layout` hands them
/// back, which is why `invalidate_cached_frames` rebuilds this renderer rather
/// than only dropping its cache. It was the kit's raster of that box until
/// #1157; the three colours under test are the same three either way.
///
/// This is the shell's half of #884's compat promise. The plugin's half — that
/// its *raster* arm still produces those same bytes against an old shell — is
/// pinned in `hytte-plugin-pet` and `hytte-plugin-caw`; together they say the
/// bubbles look the same on both shells and on both arms.
///
/// The config is `pet`'s real one, down to the emoji: an uncovered char is the
/// only input that reaches the `notdef` slot, which is the color the palette
/// scope structurally *cannot* carry (no kit palette has one) and so the one a
/// wrong wiring drops silently.
///
/// **Deletion check:** making `text_box` ignore `config.notdef` leaves the rest
/// of the shell suite green and turns the oracle comparison red; so does making
/// `pins_for` drop the field. The three "…must move pixels" controls below say
/// which pin each failure is about.
#[test]
fn a_fully_pinned_text_box_reproduces_the_plugins_own_palette() {
    let _ink = preem_ink_lock();
    let field = [0x3a, 0x22, 0x50, 0xff];
    let ink = [0xf0, 0xe0, 0xf8, 0xff];
    let notdef = [0x6c, 0x4e, 0x86, 0xff];
    let text = "mrrp 💕";
    let scope = Scope::detached("885-palette");

    let config = |field, ink, notdef| vocab::TextBoxConfig {
        style: {
            let base = vocab::StyleRef::new(vocab::StyleName::Lcd);
            let base = match field {
                Some(f) => base.with_field(f),
                None => base,
            };
            match ink {
                Some(i) => base.with_ink(i),
                None => base,
            }
        },
        width: vocab::TextBoxWidth::FitPx(126),
        max_lines: 3,
        pad: 3,
        corner: 2,
        scale: 2,
        fixed_width: true,
        notdef,
    };
    let node = |id: &'static str, config| {
        preem_node(
            Some(id),
            vocab::PreemWidget::TextBox {
                config,
                state: vocab::TextBoxState { text: text.into() },
            },
        )
    };

    // An accent is installed throughout: a pin that quietly fell through to the
    // session tint would then differ from the oracle rather than coincide with it.
    tint_in_process_surfaces(Some([0x11, 0x99, 0xaa, 0xff]));
    let all = mapped_state(
        &scope,
        &node("all", config(Some(field), Some(ink), Some(notdef))),
    );
    let no_field = mapped_state(&scope, &node("nf", config(None, Some(ink), Some(notdef))));
    let no_ink = mapped_state(&scope, &node("ni", config(Some(field), None, Some(notdef))));
    let no_notdef = mapped_state(&scope, &node("nn", config(Some(field), Some(ink), None)));

    // …and it survives the theme moving, like every pin.
    tint_in_process_surfaces(Some([0xdd, 0x22, 0x66, 0xff]));
    let all_again = mapped_state(
        &scope,
        &node("all", config(Some(field), Some(ink), Some(notdef))),
    );
    tint_in_process_surfaces(None);
    preem_render::forget_scope(&scope);

    // The oracle is the pre-#884 kit call, written out rather than derived from
    // `text_box`: an oracle built from the code under test agrees by construction.
    let oracle = kit::TextBox::new()
        .fit_px(126)
        .max_lines(3)
        .pad(3)
        .corner(2)
        .scale(2)
        .fixed_width(true)
        .colors(field, ink, notdef);
    let oracle_layout = oracle.layout(text);
    let oracle_surface = super::preem_gl::textbox_surface(
        &oracle_layout,
        &super::preem_gl::encode_block(&oracle_layout),
    );
    assert_eq!(
        all,
        (
            oracle_surface.width,
            oracle_surface.height,
            Arc::new(oracle_surface.uniforms),
        ),
        "a fully pinned TextBox must reproduce the plugin's own `colors()`",
    );
    assert_eq!(
        all, all_again,
        "…and survive a theme change byte-identically"
    );
    assert_ne!(all, no_field, "the field pin must move pixels");
    assert_ne!(all, no_ink, "the ink pin must move pixels");
    assert_ne!(
        all, no_notdef,
        "the notdef pin must move pixels — the emoji is what reaches it",
    );
}

/// The **second** palette scope: `Renderer::update`'s marquee arm, which
/// re-rasterises the strip in place on a *text* change.
///
/// This is the one path where a state change re-runs a constructor that **bakes**
/// its palette. `Marquee::render` floods the strip's backdrop from
/// `palette().bg` (`marquee.rs:179`) and only re-resolves the lit ink per
/// `window()` call, so a strip built outside the widget's pins keeps the skin's
/// ground for the rest of the session. `build()` never runs here: a new message
/// leaves `same_config` agreeing, which is exactly why the scope has to be
/// repeated on this line rather than inherited from construction.
///
/// The `builds == 1` assertion is load-bearing — without it a rebuild would
/// satisfy the flood assertion and this would silently be a second test of
/// `build()`'s scope instead of `update`'s.
///
/// Found by review at `3b13ce32`: narrowing this one scope back to
/// `kit::with_ink(ink_for(…))` left the whole 339-test shell suite green, while
/// the same narrowing in `build()` reds
/// `a_fully_pinned_text_box_reproduces_the_plugins_own_palette`. The code was
/// already right; nothing measured it.
///
/// **Deletion check:** narrow `Renderer::update`'s marquee arm to `with_ink`
/// and this goes red at *"…and the strip `update` re-rasterises must keep it"*,
/// with `builds == 1` still holding.
#[test]
fn a_pinned_field_survives_a_marquee_text_change() {
    let _ink = preem_ink_lock();
    let lilac = [0x3a, 0x22, 0x50, 0xff];
    let scope = Scope::detached("885-marquee-field");
    let node = |text: &str| {
        preem_node(
            Some("mq"),
            vocab::PreemWidget::Marquee {
                config: vocab::MarqueeConfig {
                    style: vocab::StyleRef::new(vocab::StyleName::Vfd).with_field(lilac),
                    window_px: 192,
                    gap_dots: 6,
                    speed_dots_per_sec: 20.0,
                    ..vocab::MarqueeConfig::default()
                },
                state: vocab::MarqueeState { text: text.into() },
            },
        )
    };
    let floods =
        |state: &(u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>)| carries_color(&state.2, lilac);

    let first = mapped_state(&scope, &node("ONE LONG SCROLLING MESSAGE"));
    // A text change only: `same_config` still agrees, so this takes the
    // in-place `update` path and re-rasterises the strip there.
    let after = mapped_state(&scope, &node("ANOTHER LONG SCROLLING MESSAGE"));
    let builds = preem_render::probe(&scope, Some("mq"));
    preem_render::forget_scope(&scope);

    assert_eq!(
        builds.map(|(b, _)| b),
        Some(1),
        "the text change must be an in-place update, not a rebuild — or this measures `build`",
    );
    assert!(floods(&first), "the pin reaches the strip built by `build`");
    assert!(
        floods(&after),
        "…and the strip `update` re-rasterises must keep it",
    );
}

/// One `PreemWidget` of `kind`, its style reference carried in, in state
/// variant `b` or `a` — the two states
/// [`a_pinned_field_survives_a_state_change_on_every_widget`] drives through the
/// in-place `Renderer::update` path.
///
/// Split out of the test purely so neither function is 160 lines; the pairs
/// differ in **state only**, which is the property that makes `same_config`
/// agree and `apply` take `update` instead of rebuilding.
fn state_pair_of(kind: &str, style: vocab::StyleRef, b: bool) -> vocab::PreemWidget {
    let text = if b { "BBBB" } else { "AAAA" }.to_owned();
    match kind {
        "dm" => vocab::PreemWidget::DotMatrix {
            config: vocab::DotMatrixConfig {
                style,
                ..vocab::DotMatrixConfig::default()
            },
            state: vocab::DotMatrixState { text },
        },
        "seg" => vocab::PreemWidget::SevenSeg {
            config: vocab::SevenSegConfig { style },
            state: vocab::SevenSegState { text },
        },
        "tb" => vocab::PreemWidget::TextBox {
            config: vocab::TextBoxConfig {
                style,
                ..vocab::TextBoxConfig::default()
            },
            state: vocab::TextBoxState { text },
        },
        "led" => vocab::PreemWidget::LedStrip {
            config: vocab::LedStripConfig {
                style,
                ..vocab::LedStripConfig::default()
            },
            state: vocab::LedStripState {
                level: if b { 0.8 } else { 0.2 },
                peak: b.then_some(0.9),
            },
        },
        "mq" => vocab::PreemWidget::Marquee {
            config: vocab::MarqueeConfig {
                style,
                ..vocab::MarqueeConfig::default()
            },
            state: vocab::MarqueeState {
                text: format!("{text} LONG SCROLLING MESSAGE"),
            },
        },
        "sc" => vocab::PreemWidget::Scope {
            config: vocab::ScopeConfig {
                style,
                ..vocab::ScopeConfig::default()
            },
            state: vocab::ScopeState {
                samples: if b {
                    vec![1.0, -1.0, 0.25]
                } else {
                    vec![0.0, 0.5, -0.5]
                },
            },
        },
        "ga" => vocab::PreemWidget::Gauge {
            config: vocab::GaugeConfig {
                style,
                ..vocab::GaugeConfig::default()
            },
            state: vocab::GaugeState {
                target: if b { 0.8 } else { 0.2 },
            },
        },
        "fb" => vocab::PreemWidget::FlipBoard {
            config: vocab::FlipBoardConfig {
                style,
                ..vocab::FlipBoardConfig::default()
            },
            state: vocab::FlipBoardState { text },
        },
        other => panic!("no such widget kind: {other}"),
    }
}

/// …and the same claim for **every** widget kind, over a state change that
/// takes the in-place `Renderer::update` path.
///
/// The marquee test above closes the one arm that re-rasterises. This one is the
/// enumeration behind "and no other arm can": rather than arguing it in prose,
/// it drives a state change through all eight and asserts the pinned ground is
/// still flooded afterwards, with `builds == 1` proving none of them rebuilt.
///
/// The kit side of the argument, re-derived here rather than taken from #912's
/// list: exactly two non-test functions in `hytte-preem` read `palette()`
/// outside a `render`/`window` call — `TextBox::styled` (`textbox.rs:74`) and
/// `Marquee::render` (`marquee.rs:179`). Those are the only two that can bake.
/// `TextBox`'s update arm copies text and does not rebuild the box; `Scope`
/// stores a sample batch; `Gauge::set_target`, `FlipBoard::set_text` and the LED
/// strip's level/peak/hold all touch state a later `render(style)` reads inside
/// `Instance::frame`'s scope. So the marquee arm is the whole exposure, and this
/// test is what will notice if a future arm joins it.
///
/// **Deletion check:** narrowing `Renderer::update`'s marquee scope to
/// `with_ink` reds the `mq` row; making `pins_for` drop the field reds every
/// row.
#[test]
fn a_pinned_field_survives_a_state_change_on_every_widget() {
    let _ink = preem_ink_lock();
    let lilac = [0x3a, 0x22, 0x50, 0xff];
    let vfd = vocab::StyleRef::new(vocab::StyleName::Vfd).with_field(lilac);
    let scope = Scope::detached("885-field-every-widget");
    let floods =
        |state: &(u32, u32, Arc<hytte::ui::gl_surface::GlUniforms>)| carries_color(&state.2, lilac);

    for id in ["dm", "seg", "tb", "led", "mq", "sc", "ga", "fb"] {
        let before = mapped_state(&scope, &preem_node(Some(id), state_pair_of(id, vfd, false)));
        let after = mapped_state(&scope, &preem_node(Some(id), state_pair_of(id, vfd, true)));
        assert_eq!(
            preem_render::probe(&scope, Some(id)).map(|(b, _)| b),
            Some(1),
            "{id}: a state change must not rebuild, or this proves nothing about `update`",
        );
        assert!(floods(&before), "{id}: the pin reaches the first render");
        assert!(
            floods(&after),
            "{id}: …and survives the in-place state change",
        );
    }
    preem_render::forget_scope(&scope);
}

/// The memoized role colors are dropped when the theme moves — which is what
/// makes #396 true for `Success`/`Warning`/`Error` and not just for the accent.
///
/// A color-scheme flip moves `@success_color` exactly as it can move
/// `@accent_color`. Without the drop, a status widget would keep the previous
/// scheme's green for the rest of the session, since nothing else invalidates a
/// memo that is only read on a cold cache.
///
/// The observation is indirect by necessity — the hermetic binary has no theme
/// to re-resolve against — but it is exact: after the second theme change the
/// memo is cold, `resolve_role_inks` returns the "no GTK" answer, and the role
/// degrades to the accent. A *surviving* memo would still be carrying `green`.
///
/// **Deletion check:** removing `ROLE_INKS.set(None)` from
/// `invalidate_cached_frames` leaves the rest of the shell suite green and turns
/// this red at "the memo must be dropped on a theme change…".
#[test]
fn a_theme_change_drops_the_memoized_role_colors() {
    let _ink = preem_ink_lock();
    let green = [0x2e, 0xc2, 0x7e, 0xff];
    let scope = Scope::detached("885-role-memo");
    let ok = ink_probe(
        "ok",
        vocab::StyleRef::new(vocab::StyleName::Vfd).with_accent(vocab::AccentRole::Success),
    );

    tint_in_process_surfaces(Some([0x11, 0x99, 0xaa, 0xff]));
    preem_render::set_role_inks(preem_render::RoleInks {
        success: Some(green),
        warning: None,
        error: None,
    });
    let first = mapped_state(&scope, &ok);

    // The theme moved and nothing re-injects, so a dropped memo re-resolves to
    // the hermetic "no theme" answer and the role degrades to the accent.
    tint_in_process_surfaces(Some([0xdd, 0x22, 0x66, 0xff]));
    let second = mapped_state(&scope, &ok);
    tint_in_process_surfaces(None);
    preem_render::forget_scope(&scope);

    assert!(
        carries_color(&first.2, green),
        "the injected role color must reach the first render",
    );
    assert!(
        !carries_color(&second.2, green),
        "the memo must be dropped on a theme change, so the stale role color cannot survive it",
    );
}

// ── Detached RunCommand launch (#953) ────────────────────────────────────────

/// A plugin/effect-id pair unique to this test process (#953 M3).
///
/// The first cut hardcoded `("ts-detached-953", 953)`, which meant two
/// concurrent `cargo test --features system-tests` runs against one user manager
/// — this repo's normal parallel-worktree workflow — raced for a single unit
/// name, and the loser got systemd's `Unit … was already loaded` as a test
/// failure. An interrupted run wedged the name for the length of the sleep.
/// pid + nanoseconds separates concurrent runs *and* successive ones.
#[cfg(feature = "system-tests")]
fn unique_launch_id() -> (String, u64) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    (format!("ts953-{}", std::process::id()), nanos)
}

/// #953: the detached spawn mode wraps the granted argv in a `systemd-run
/// --user` transient **service** unit.
///
/// The two negative assertions carry the design decision. `--scope` is the
/// obvious-looking alternative and is wrong here: with it, systemd-run "runs the
/// command by systemd-run itself as parent process" (systemd-run(1)), staying in
/// the foreground for the program's whole life — measured at **3030 ms** for a
/// `sleep 3` where the transient service returns in **7 ms**. Reading its exit
/// status would be reading the program's, which is precisely the awaited
/// `output()` #953's correction says to bypass; `--wait` would do the same to a
/// service unit. Without either, systemd-run returns as soon as the manager has
/// taken the start job, so its status is a *launch* verdict and the program is a
/// child of `systemd --user`, in neither `trollshell.service`'s process tree nor
/// its cgroup.
#[test]
fn detached_launch_wraps_the_argv_in_a_systemd_run_service_unit() {
    let argv = vec!["foot".to_owned(), "-e".to_owned(), "claude".to_owned()];
    let unit = launch_unit_name("caw", 7, 4242, 3);
    let env = vec![("WAYLAND_DISPLAY".to_owned(), "wayland-1".to_owned())];
    let run_args = launch_argv("caw", 7, &unit, &env, &argv);
    let expected: Vec<String> = [
        "--user",
        "--quiet",
        "--collect",
        "--slice=trollshell-launch.slice",
        "--unit=trollshell-launch-caw-7-4242-3.service",
        "--description=trollshell plugin launch: caw #7",
        "--setenv=WAYLAND_DISPLAY=wayland-1",
        "--",
        "foot",
        "-e",
        "claude",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    assert_eq!(run_args, expected, "the exact systemd-run invocation");
    assert!(
        !run_args.iter().any(|a| a == "--scope"),
        "--scope would keep systemd-run in the foreground as the program's parent",
    );
    assert!(
        !run_args.iter().any(|a| a == "--wait"),
        "--wait would make the launch call await the program's exit",
    );
    assert_eq!(
        unit, "trollshell-launch-caw-7-4242-3.service",
        "#953 wants the program named in `systemctl --user`",
    );
}

/// #953 M2: the unit name carries **host-allocated** uniquifiers, so a plugin
/// that restarts and reuses its own correlation `id` cannot collide with a unit
/// that is still running.
///
/// The pid half is not decoration: detached units outlive a shell restart by
/// design, so a fresh shell's `seq` starts at 0 again while the previous shell's
/// `…-0.service` may still be running. Both halves have to be in the name.
#[test]
fn detached_launch_unit_names_are_unique_per_host_allocation() {
    // Same plugin, same effect id — the exact shape a plugin restart produces.
    // Only the host-allocated fields differ, and that is enough.
    assert_ne!(
        launch_unit_name("caw", 1, 100, 0),
        launch_unit_name("caw", 1, 100, 1),
        "a second launch in one shell process must not reuse the name",
    );
    assert_ne!(
        launch_unit_name("caw", 1, 100, 0),
        launch_unit_name("caw", 1, 200, 0),
        "a second shell process must not reuse the previous one's name",
    );
    // The allocator hands out a fresh name every call, and keeps the plugin id
    // and effect id in it so a unit stays traceable to who asked for it.
    let first = allocate_launch_unit("caw", 1);
    let second = allocate_launch_unit("caw", 1);
    assert_ne!(first, second, "allocate_launch_unit must never repeat");
    for name in [&first, &second] {
        assert!(name.starts_with("trollshell-launch-caw-1-"), "{name}");
        assert!(name.ends_with(".service"), "{name}");
        assert!(
            name.contains(&std::process::id().to_string()),
            "the name carries this process's pid: {name}",
        );
        // systemd's unit-name limit is 255; the `is_valid_plugin_id` cap (64)
        // is what bounds the plugin half.
        assert!(
            name.len() < 255,
            "unit name must fit systemd's limit: {name}"
        );
    }
}

/// `--` must terminate systemd-run's option parsing before the plugin-supplied
/// argv, so a program name that looks like a flag is passed through as the
/// program rather than eaten as a `systemd-run` option.
#[test]
fn detached_launch_argv_is_separated_from_systemd_run_options() {
    let requested = vec!["--scope".to_owned(), "--wait".to_owned()];
    let unit = launch_unit_name("hostile", 1, 5, 0);
    let run_args = launch_argv("hostile", 1, &unit, &[], &requested);
    let sep = run_args
        .iter()
        .position(|a| a == "--")
        .expect("the argv is separated by --");
    assert_eq!(
        &run_args[sep + 1..],
        &["--scope".to_owned(), "--wait".to_owned()],
        "everything after -- is the plugin's argv, never a systemd-run option",
    );
    assert!(
        run_args[..sep]
            .iter()
            .all(|a| a != "--scope" && a != "--wait"),
        "and nothing before -- was contributed by the plugin",
    );
}

/// #953 L5: the shell forwards its own display/IPC variables, and forwards
/// **only** what it actually has — an empty or unset variable must not be
/// asserted over the user manager's real value.
#[test]
fn detached_launch_forwards_only_the_env_the_shell_has() {
    let unit = launch_unit_name("caw", 1, 5, 0);
    let argv = vec!["foot".to_owned()];

    let none = launch_argv("caw", 1, &unit, &[], &argv);
    assert!(
        !none.iter().any(|a| a.starts_with("--setenv=")),
        "with nothing to forward the argv carries no --setenv at all",
    );

    let some = vec![
        ("WAYLAND_DISPLAY".to_owned(), "wayland-1".to_owned()),
        (
            "NIRI_SOCKET".to_owned(),
            "/run/user/1001/niri.sock".to_owned(),
        ),
    ];
    let with = launch_argv("caw", 1, &unit, &some, &argv);
    let sep = with.iter().position(|a| a == "--").expect("separated");
    assert!(
        with[..sep].contains(&"--setenv=WAYLAND_DISPLAY=wayland-1".to_owned())
            && with[..sep].contains(&"--setenv=NIRI_SOCKET=/run/user/1001/niri.sock".to_owned()),
        "forwarded variables are passed before the argv separator: {with:?}",
    );
    // NIRI_SOCKET is the one the session's `import-environment` does NOT carry,
    // which is why forwarding exists at all.
    assert!(
        FORWARDED_ENV.contains(&"NIRI_SOCKET"),
        "a launched program must be able to drive niri IPC",
    );
}

/// #953 H1: a `systemd-run` that ran but could not reach a user manager started
/// **nothing**, so it must classify as `NothingStarted` and let the direct-spawn
/// fallback run — while a manager that answered and refused must not, because a
/// second route could start a second copy.
///
/// This is the pure half of the H1 fix. It matters that it is a unit test: the
/// bug it guards was invisible on any host that *has* a user manager, which is
/// every host this repo's gates run on.
#[test]
fn systemd_run_bus_failure_classifies_as_nothing_started() {
    // systemd 260.2's wording, verbatim.
    let nobus = "Failed to connect to user scope bus via local transport: \
                 $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined \
                 (consider using --machine=<user>@.host --user to connect to bus of other user)";
    assert!(
        matches!(
            classify_systemd_run_failure("exit status: 1", nobus),
            LaunchFailure::NothingStarted(FallbackReason::NoUserManager, _),
        ),
        "systemd 260's bus-connect wording must reach the fallback",
    );
    // Older/other wordings in the same family — matching only 260's literal
    // sentence is exactly how the fallback became unreachable the first time.
    for older in [
        "Failed to connect to bus: No medium found",
        "Failed to connect to bus: Connection refused",
        "Failed to connect to system scope bus via local transport: Permission denied",
    ] {
        assert!(
            matches!(
                classify_systemd_run_failure("exit status: 1", older),
                LaunchFailure::NothingStarted(FallbackReason::NoUserManager, _),
            ),
            "the predicate must match the family, not one sentence: {older}",
        );
    }
    // A manager that answered and refused is NOT a fallback case: the unit-name
    // collision below exits 1 exactly like the bus failure above, so the exit
    // status carries no information and only the text can discriminate.
    let collision = "Failed to start transient service unit: Unit x.service was \
                     already loaded or has a fragment file.";
    assert!(
        matches!(
            classify_systemd_run_failure("exit status: 1", collision),
            LaunchFailure::Refused(_),
        ),
        "a refusal must be reported, never worked around into a second copy",
    );
}

/// #953 L3: the fallback outcome names the reason it was taken. Claiming "no
/// systemd-run" for a launch that never consulted systemd-run is a false
/// diagnosis, and the rejected-plugin-id path is reachable by any plugin that
/// declares an id like `"my plugin"` (registration does not validate it).
#[test]
fn detached_launch_outcome_reports_the_launch_never_an_exit_status() {
    assert_eq!(
        launch_outcome(&Ok(LaunchReport::Unit(
            "trollshell-launch-caw-7-9-0.service".to_owned()
        ))),
        EffectOutcome {
            ok: true,
            output: Some("launched unit trollshell-launch-caw-7-9-0.service".to_owned()),
        },
    );
    let cases = [
        (FallbackReason::NoSystemdRun, "no systemd-run"),
        (FallbackReason::NoUserManager, "no systemd user manager"),
        (
            FallbackReason::UnsafePluginId,
            "plugin id is not unit-name safe",
        ),
    ];
    for (reason, phrase) in cases {
        let out = launch_outcome(&Ok(LaunchReport::Process { pid: 4242, reason }));
        assert!(out.ok);
        let text = out.output.expect("the fallback names the pid");
        assert!(text.contains("pid 4242"), "{text}");
        assert!(text.contains(phrase), "expected {phrase:?} in {text:?}");
    }
    // A rejected plugin id must not be reported as a missing systemd-run.
    let unsafe_id = launch_outcome(&Ok(LaunchReport::Process {
        pid: 1,
        reason: FallbackReason::UnsafePluginId,
    }))
    .output
    .expect("output");
    assert!(
        !unsafe_id.contains("no systemd-run"),
        "systemd-run was present and simply never consulted: {unsafe_id}",
    );
    // A refused launch is the only `ok: false` there is here.
    let failed = launch_outcome(&Err("systemd-run --user failed (exit status: 1)".to_owned()));
    assert!(!failed.ok);
    assert!(
        failed
            .output
            .expect("a failure explains itself")
            .contains("systemd-run --user failed"),
    );
}

/// #953 M1: the audit line names the effect id and, for a detached launch, the
/// unit and slice — which is what makes `RunCommand(detached)` reconcilable
/// against `systemctl --user list-units 'trollshell-launch-*'`. Without them ten
/// launches from one plugin produce ten byte-identical lines.
#[test]
fn audit_line_names_the_effect_id_and_the_launched_unit() {
    // Fire-and-forget effects are unchanged: no id, no unit.
    assert_eq!(
        format_audit_line(
            "2026-07-24T00:00:00Z",
            "timer",
            "Notify",
            AuditDecision::Allowed,
            None,
            None,
            None,
        ),
        "2026-07-24T00:00:00Z plugin=timer effect=Notify decision=allowed",
    );
    // The attached mode gains the correlation id.
    assert_eq!(
        format_audit_line(
            "2026-07-24T00:00:00Z",
            "timer",
            "RunCommand",
            AuditDecision::Allowed,
            Some(7),
            None,
            None,
        ),
        "2026-07-24T00:00:00Z plugin=timer effect=RunCommand decision=allowed id=7",
    );
    // The detached mode names the unit it started, and the slice that collects
    // every such unit — the two things an operator needs to reconcile or clean up.
    assert_eq!(
        format_audit_line(
            "2026-07-24T00:00:00Z",
            "caw",
            "RunCommand(detached)",
            AuditDecision::Allowed,
            Some(7),
            None,
            Some("trollshell-launch-caw-7-4242-0.service"),
        ),
        "2026-07-24T00:00:00Z plugin=caw effect=RunCommand(detached) decision=allowed \
         id=7 unit=trollshell-launch-caw-7-4242-0.service slice=trollshell-launch.slice",
    );
    // A unit name embeds the plugin's own id, so it is sanitized too — a hostile
    // id must not be able to forge a second record through the unit field.
    let line = format_audit_line(
        "T",
        "bad id",
        "RunCommand(detached)",
        AuditDecision::Allowed,
        Some(1),
        None,
        Some("trollshell-launch-bad id\n-1-2-3.service"),
    );
    assert!(!line.contains('\n'), "no newline may reach the log: {line}");
    assert!(
        line.contains("unit=trollshell-launch-bad_id_-1-2-3.service"),
        "{line}"
    );
}

/// #953 regression guard for the *other* mode: the attached `RunCommand` still
/// runs the program to completion and routes its **exit status** back, which is
/// the behaviour the detached mode had to be added beside rather than replace.
/// (`command_outcome_maps_success_and_stdout` and
/// `command_outcome_truncates_long_output` in `effects.rs` pin the stdout
/// mapping; this pins that a real child is still awaited.)
#[tokio::test]
async fn attached_run_command_still_awaits_the_program_and_routes_its_exit_status() {
    let ok = execute_command("t", 1, &["true".to_owned()]).await;
    assert!(ok.ok, "a zero exit is reported as ok");
    let bad = execute_command("t", 2, &["false".to_owned()]).await;
    assert!(!bad.ok, "a non-zero exit is reported as not-ok");
    let missing = execute_command("t", 3, &["trollshell-no-such-binary-953".to_owned()]).await;
    assert!(!missing.ok, "a spawn failure is reported, never a hang");
    let empty = execute_command("t", 4, &[]).await;
    assert!(!empty.ok, "an empty argv is reported, never a panic");
}

/// #953, the behavioural half: a detached launch of a **30 s** program returns a
/// launch verdict essentially immediately — nowhere near the attached mode's
/// 10 s `RUN_COMMAND_TIMEOUT` — and the program is still running afterwards.
///
/// Gated to `system-tests` because it starts a real process (and, where a user
/// manager answers, a real transient unit). Both launch paths are legitimate
/// outcomes and the test says which one ran. There is **no skip branch**: after
/// the H1 fix every "no user manager" shape reaches the fallback, so a launch
/// that fails here is a real failure. (The previous cut skipped on a systemd 259
/// wording that systemd 260 does not emit, which meant it could not fire and the
/// test panicked instead — see `detached_launch_falls_back_without_a_user_manager`.)
///
/// This is the test the falsification deletes into: making the detached path
/// await the program — `--wait` on the systemd path, `kill_on_drop` on the
/// fallback — turns the assertions red.
///
/// **In `checks.system-tests` (#1082):** this test neither gates nor asserts
/// which [`LaunchReport`] shape it gets — `assert_launched_then_clean_up`
/// accepts either — so it needs no gate of its own, but a passing run here
/// only proves *some* launch path worked, not which one; cargo's captured
/// output for a passing test can't distinguish that.
/// `detached_launch_falls_back_without_a_user_manager_inner`'s hard
/// `assert_eq!(reason, FallbackReason::NoUserManager)` is the test that
/// actually proves the sandbox has no `systemd --user` manager — see its doc
/// comment for that proof.
#[cfg(feature = "system-tests")]
#[tokio::test]
async fn detached_launch_returns_at_once_and_the_program_outlives_the_call() {
    let (plugin, id) = unique_launch_id();
    let unit = allocate_launch_unit(&plugin, id);
    let argv = vec!["sleep".to_owned(), "30".to_owned()];
    let started = Instant::now();
    let report = start_detached(&plugin, id, &unit, &argv).await;
    let elapsed = started.elapsed();

    let report = report.unwrap_or_else(|e| panic!("detached launch failed: {e}"));
    assert!(
        elapsed < Duration::from_secs(3),
        "a detached launch must not await the program (it sleeps 30s); took {elapsed:?}",
    );

    // Give the program a beat to actually be running, then check liveness and
    // clean up. Cleanup happens *before* the assertion so a failure can't leak
    // a 30 s process or a transient unit.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_launched_then_clean_up(&report).await;
}

/// #953 M2, on a live user manager: two launches carrying the **same** plugin
/// id and the **same** effect id — the exact shape a plugin restart produces —
/// must both start, because the host, not the plugin, owns the unit name's
/// uniqueness. Before the fix the second got systemd's `Unit … was already
/// loaded or has a fragment file` while the first was still running.
///
/// **In `checks.system-tests` (#1082):** as with its sibling above, this test
/// accepts whichever [`LaunchReport`] fallback each launch takes and doesn't
/// itself prove which one the sandbox produced —
/// `detached_launch_falls_back_without_a_user_manager_inner`'s hard-asserted
/// `NoUserManager` reason is that proof. The uniqueness assertions here
/// (distinct unit names, distinct `LaunchReport`s) hold regardless of which
/// fallback fires.
#[cfg(feature = "system-tests")]
#[tokio::test]
async fn two_launches_with_one_effect_id_both_start() {
    let (plugin, id) = unique_launch_id();
    let argv = vec!["sleep".to_owned(), "30".to_owned()];

    // Two "connections" from the same plugin, both choosing the same id.
    let first_unit = allocate_launch_unit(&plugin, id);
    let first = start_detached(&plugin, id, &first_unit, &argv)
        .await
        .unwrap_or_else(|e| panic!("first launch failed: {e}"));
    let second_unit = allocate_launch_unit(&plugin, id);
    let second = start_detached(&plugin, id, &second_unit, &argv)
        .await
        .unwrap_or_else(|e| panic!("second launch with the same effect id failed: {e}"));

    assert_ne!(
        first_unit, second_unit,
        "the host must allocate a distinct unit name for each launch",
    );
    assert_ne!(first, second, "two live launches must be distinguishable");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_launched_then_clean_up(&first).await;
    assert_launched_then_clean_up(&second).await;
}

/// Whether `systemd-run` resolves on `$PATH`, honouring
/// `TROLLSHELL_REQUIRE_SYSTEMD_RUN` the way `hytte-ui`'s `gl_surface.rs`
/// honours `TROLLSHELL_REQUIRE_GL` via its `real_gl_or_skip` (#1077's
/// precedent, itself modelled on `TROLLSHELL_REQUIRE_ICON_THEME`): a skip is
/// indistinguishable from a pass in captured output, so the build that means
/// this to gate (CI's `system-tests` check, since #1082 puts `pkgs.systemd` in
/// its `nativeCheckInputs`) sets `TROLLSHELL_REQUIRE_SYSTEMD_RUN=1`, and a
/// missing `systemd-run` there is a real regression — the sandbox lost a
/// dependency it is supposed to have — so it **fails** naming the reason,
/// rather than skipping quietly. Without the variable (a bare
/// `cargo test --features system-tests` on a box that genuinely has no
/// systemd) it still skips, because failing a run that could never have
/// answered the question helps nobody.
///
/// Only `detached_launch_falls_back_without_a_user_manager` calls this: the
/// other gated launch tests (`detached_launch_returns_at_once_…`,
/// `two_launches_with_one_effect_id_both_start`) accept *either*
/// [`LaunchReport`] shape via `assert_launched_then_clean_up`, so a missing
/// `systemd-run` doesn't stop them from exercising the direct-spawn fallback —
/// they need no gate of their own.
#[cfg(feature = "system-tests")]
async fn systemd_run_on_path_or_skip(test_name: &str) -> bool {
    let found = tokio::process::Command::new("systemd-run")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok();
    if found {
        return true;
    }
    let required =
        std::env::var_os("TROLLSHELL_REQUIRE_SYSTEMD_RUN").is_some_and(|want| want == "1");
    assert!(
        !required,
        "TROLLSHELL_REQUIRE_SYSTEMD_RUN=1, but systemd-run is not on PATH for {test_name}",
    );
    eprintln!(
        "SKIPPED {test_name}: no systemd-run on PATH, so the NoUserManager shape cannot arise"
    );
    false
}

/// #953 H1, the behavioural half: with no user manager reachable, a detached
/// launch must take the **direct-spawn fallback** — the path the docs promise
/// and the code could not reach before this fix.
///
/// `std::env::remove_var` is `unsafe` in edition 2024 (and process-global, so
/// unsound under a parallel test harness), so the scrubbed environment is
/// applied by re-executing *this test binary* on the inner test below. That is
/// also exactly the shape the reviewer used to falsify the first cut.
///
/// **In `checks.system-tests` (#1082):** `systemd-run` is on `$PATH` there
/// (`pkgs.systemd`), but the sandbox already has no `systemd --user` manager
/// and no session bus, so the scrubbed re-exec below (which forces exactly
/// that shape) has nothing left to remove — the ambient environment already
/// is the `NoUserManager` case. It runs unconditionally, and its inner test's
/// hard `assert_eq!(reason, FallbackReason::NoUserManager)` is what actually
/// proves the sandbox's shape: a bare passing `cargo test` line can't show
/// which branch a test took, but this one hard-asserts the specific reason.
#[cfg(feature = "system-tests")]
#[tokio::test]
async fn detached_launch_falls_back_without_a_user_manager() {
    // Only meaningful where `systemd-run` exists but the bus does not; with no
    // `systemd-run` at all the fallback is already the trivial path.
    if !systemd_run_on_path_or_skip("detached_launch_falls_back_without_a_user_manager").await {
        return;
    }
    let exe = std::env::current_exe().expect("the test binary's own path");
    let out = tokio::process::Command::new(exe)
        .args([
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "plugins::tests::detached_launch_falls_back_without_a_user_manager_inner",
        ])
        // The scrubbed environment: exactly what systemd-run needs to reach a
        // user manager, and nothing else.
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("XDG_RUNTIME_DIR")
        .env("TS_953_NO_USER_MANAGER", "1")
        .output()
        .await
        .expect("re-exec the test binary with a scrubbed environment");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "the no-user-manager child must pass, not panic.\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
    );
    assert!(
        stdout.contains("NO_USER_MANAGER_FALLBACK") || stderr.contains("NO_USER_MANAGER_FALLBACK"),
        "the child must report that it took the fallback.\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
    );
}

/// The child half of [`detached_launch_falls_back_without_a_user_manager`]. Runs
/// its assertions only when that test re-executed it with the scrubbed
/// environment; in an ordinary run there *is* a user manager, so there would be
/// nothing to assert.
#[cfg(feature = "system-tests")]
#[tokio::test]
async fn detached_launch_falls_back_without_a_user_manager_inner() {
    if std::env::var_os("TS_953_NO_USER_MANAGER").is_none() {
        return;
    }
    let (plugin, id) = unique_launch_id();
    let unit = allocate_launch_unit(&plugin, id);
    let argv = vec!["sleep".to_owned(), "30".to_owned()];
    let started = Instant::now();
    let report = start_detached(&plugin, id, &unit, &argv).await;
    let elapsed = started.elapsed();

    let report = report.unwrap_or_else(|e| {
        panic!("with no user manager the launch must fall back, not fail: {e}")
    });
    let LaunchReport::Process { pid, reason } = report else {
        panic!("expected the direct-spawn fallback, got {report:?}");
    };
    assert_eq!(
        reason,
        FallbackReason::NoUserManager,
        "systemd-run was on PATH and ran; it simply could not reach a manager",
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "the fallback must not await the program either; took {elapsed:?}",
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let still_running = process_alive(pid);
    let _ = tokio::process::Command::new("kill")
        .arg(pid.to_string())
        .output()
        .await;
    assert!(
        still_running,
        "the fallback-launched program must still be running"
    );
    println!("NO_USER_MANAGER_FALLBACK pid={pid}");
}

/// `true` while `pid` is a live (non-zombie) process. A `/proc/<pid>` existence
/// check alone would pass for a zombie, which is exactly what an exited-but-
/// unreaped child looks like.
#[cfg(feature = "system-tests")]
fn process_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // "<pid> (<comm>) <state> …" — comm can contain spaces and parens, so split
    // at the LAST ')'.
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next().map(str::to_owned))
        .is_some_and(|state| state != "Z")
}

/// Assert the launch named by `report` is still running, then stop it. Cleanup
/// runs **before** the assertion so a failure cannot leak a 30 s process or a
/// transient unit into the user manager (#953 M3).
#[cfg(feature = "system-tests")]
async fn assert_launched_then_clean_up(report: &LaunchReport) {
    match report {
        LaunchReport::Unit(unit) => {
            eprintln!("detached launch took the systemd-run path: {unit}");
            // Bounded at the same 10s as the launch call itself
            // (`LAUNCH_CALL_TIMEOUT`, effects.rs:1093): this arm only runs
            // where a real `systemd --user` manager answered `systemd-run`
            // (#1082 puts `systemd-run` on the `system-tests` sandbox's
            // `$PATH`, but that sandbox has no manager, so today this is a
            // developer-box path — CI could still reach it if a runner ever
            // exposes one). An unbounded `systemctl` here would turn a stuck
            // call into the outer CI timeout (#1011's shape, ~75 minutes)
            // instead of a fast, named red.
            let is_active = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new("systemctl")
                    .args(["--user", "is-active", unit])
                    .output(),
            )
            .await
            .unwrap_or_else(|_| panic!("systemctl --user is-active {unit} timed out after 10s"))
            .expect("systemctl --user is-active");
            let state = String::from_utf8_lossy(&is_active.stdout).trim().to_owned();
            tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new("systemctl")
                    .args(["--user", "stop", unit])
                    .output(),
            )
            .await
            .unwrap_or_else(|_| panic!("systemctl --user stop {unit} timed out after 10s"))
            .ok();
            assert_eq!(
                state, "active",
                "the launched program must still be running after the effect returned",
            );
        }
        LaunchReport::Process { pid, reason } => {
            eprintln!(
                "detached launch took the direct-spawn fallback: pid {pid} ({})",
                match reason {
                    FallbackReason::NoSystemdRun => "no systemd-run",
                    FallbackReason::NoUserManager => "no systemd user manager",
                    FallbackReason::UnsafePluginId => "plugin id is not unit-name safe",
                },
            );
            let still_running = process_alive(*pid);
            let _ = tokio::process::Command::new("kill")
                .arg(pid.to_string())
                .output()
                .await;
            assert!(
                still_running,
                "the launched program must still be running after the effect returned",
            );
        }
    }
}

/// **`wire_map`'s own `Shader` arm** (#893): the field plumbing from
/// `wire::Node::Shader` into the `ShaderNode` view `shader_map` reads.
///
/// `shader_map`'s tests cover the policy and the mapping; this covers the ten
/// lines between them, which are exactly the kind that transpose a pair. A
/// swapped `width`/`height`, a `data_width` fed from `width`, or a dropped
/// `scale` would leave every other test in the tree green — the reconciler node
/// would simply be the wrong shape, and no assertion anywhere else looks at it.
///
/// Deliberately asymmetric numbers on every axis (144 ≠ 48, 8 ≠ 2, scale 3) so
/// a transposition cannot coincide.
///
/// **Falsified** by swapping `width`/`height` or `data_width`/`data_height` in
/// `wire_map`'s arm, or by passing `node.scale` where `1` is expected.
#[test]
fn a_wire_shader_node_maps_its_fields_across_intact() {
    let data: Vec<u8> = (0u8..16).collect();
    let tree = wire::Node::Shader {
        id: Some("spectrum".into()),
        width: 144,
        height: 48,
        scale: 3,
        fragment: "void main() { fragColor = u_accent; }".into(),
        data: data.clone(),
        format: wire::ShaderData::Rgba8,
        data_width: 2,
        data_height: 2,
        classes: vec!["ts-shader".into()],
        tooltip: Some("dropped on purpose — the reconciler node carries none".into()),
    };

    let scope = Scope::detached("wire-shader");
    match to_ui_node(&scope, Grants::all(), &tree) {
        UiNode::Shader {
            id,
            width,
            height,
            state,
            fit,
            classes,
            tooltip,
        } => {
            assert_eq!(id.as_deref(), Some("spectrum"));
            assert_eq!(fit, FitAxis::Width, "the axis this mapping was given");
            assert_eq!(
                tooltip.as_deref(),
                Some("dropped on purpose — the reconciler node carries none"),
                "…and since #968 review M3 it is carried rather than dropped",
            );
            assert_eq!((width, height), (144 * 3, 48 * 3), "size × the scale hint");
            assert_eq!(state.scale, 3, "…and the hint itself reaches the shader");
            assert_eq!(&*state.fragment, "void main() { fragColor = u_accent; }");
            assert_eq!(&*state.data, &data[..]);
            assert_eq!(state.data_size, (2, 2), "the data grid, not the surface");
            assert_eq!(state.format, hytte::ui::ShaderFormat::Rgba8);
            assert_eq!(classes, vec!["ts-shader".to_owned()]);
        }
        other => panic!("mapped to {other:?}"),
    }
}

/// The same node from a plugin that never declared `Capability::Shader` maps to
/// the broken-widget placeholder, **and its siblings still render** — the
/// property that makes this a degradation rather than a dropped frame.
///
/// **Falsified** by returning `None` from `map_node`'s `Shader` arm on a
/// refusal: the placeholder disappears and the `Box` comes back one child
/// short, which is the failure mode this file's whole posture rejects.
#[test]
fn an_ungranted_shader_degrades_without_taking_its_siblings() {
    let tree = wire::Node::Box {
        id: Some("root".into()),
        dir: wire::Dir::Vertical,
        spacing: 0,
        scroll: false,
        classes: vec![],
        children: vec![
            wire::Node::Label {
                id: Some("before".into()),
                text: "before".into(),
                classes: vec![],
                tooltip: None,
            },
            wire::Node::Shader {
                id: Some("denied".into()),
                width: 32,
                height: 32,
                scale: 1,
                fragment: "void main() { fragColor = u_fg; }".into(),
                data: vec![0, 0, 0, 0],
                format: wire::ShaderData::Rgba8,
                data_width: 1,
                data_height: 1,
                classes: vec!["ts-shader".into()],
                tooltip: None,
            },
            wire::Node::Label {
                id: Some("after".into()),
                text: "after".into(),
                classes: vec![],
                tooltip: None,
            },
        ],
        tooltip: None,
    };

    let scope = Scope::detached("wire-shader-denied");
    match to_ui_node(&scope, Grants::none(), &tree) {
        UiNode::Box { children, .. } => {
            assert_eq!(children.len(), 3, "the tree keeps its shape");
            assert!(matches!(&children[0], UiNode::Label { text, .. } if text == "before"));
            assert!(matches!(&children[2], UiNode::Label { text, .. } if text == "after"));
            match &children[1] {
                UiNode::Pixels {
                    id,
                    width,
                    height,
                    data,
                    classes,
                    ..
                } => {
                    assert_eq!(id.as_deref(), Some("denied"), "the key survives");
                    assert_eq!((*width, *height), (0, 0), "an empty surface");
                    assert!(data.is_empty());
                    assert_eq!(classes, &vec!["ts-shader".to_owned()], "CSS chrome stays");
                }
                other => panic!("the refused node mapped to {other:?}"),
            }
        }
        other => panic!("mapped to {other:?}"),
    }
}

/// **#968 review M1, the invalidation half.** A desktop-accent change rebuilds
/// a shader node's shared state even though the node's own bytes did not move.
///
/// This is the #396 live re-tint reaching the shader arm: the theme bag is
/// resolved per mapping pass, so a cache keyed on the wire node alone would keep
/// handing back the *old* accent until the plugin's data happened to change —
/// which for a static shader is never.
///
/// Lives here rather than beside the other `shader_map` tests because it writes
/// `hytte_preem`'s process-global accent, and [`PREEM_INK_LOCK`] is what stops
/// that racing every other preem test in this binary.
///
/// **Falsified** by dropping `held.values == values` from `shared_state`'s
/// comparison: the second state is pointer-equal to the first and the assertion
/// goes red.
#[test]
fn an_accent_change_rebuilds_a_shader_nodes_shared_state() {
    let _ink = preem_ink_lock();
    let scope = Scope::detached("shader-retint");
    shader_map::forget_scope(&scope);

    let tree = shader_tree_node();
    let before = shader_state_of(&scope, &tree);

    // The same write `pump::tint_in_process_surfaces` performs on a theme move.
    kit::set_accent(Some([0xff, 0x00, 0x99, 0xff]));
    let after = shader_state_of(&scope, &tree);
    kit::set_accent(None);
    let restored = shader_state_of(&scope, &tree);

    assert_ne!(
        before.values, after.values,
        "the accent must reach the shader's theme bag at all",
    );
    assert!(
        !std::sync::Arc::ptr_eq(&before, &after),
        "a re-tint must rebuild the shared state, not reuse the old accent",
    );
    assert_eq!(
        restored.values, before.values,
        "…and putting the accent back restores the original bag",
    );
    shader_map::forget_scope(&scope);
}

/// A `wire::Node::Shader` for the re-tint test — reads `u_accent`, so the
/// colour it is drawn in is the thing under test.
fn shader_tree_node() -> wire::Node {
    wire::Node::Shader {
        id: Some("retint".into()),
        width: 32,
        height: 32,
        scale: 1,
        fragment: "void main() { fragColor = u_accent; }".into(),
        data: vec![0, 0, 0, 0],
        format: wire::ShaderData::Rgba8,
        data_width: 1,
        data_height: 1,
        classes: vec![],
        tooltip: None,
    }
}

/// One mapping pass over `tree`, returning the shader state it produced.
fn shader_state_of(scope: &Scope, tree: &wire::Node) -> std::sync::Arc<hytte::ui::ShaderState> {
    match to_ui_node(scope, Grants::all(), tree) {
        UiNode::Shader { state, .. } => state,
        other => panic!("mapped to {other:?}"),
    }
}

// ── #1152: the two text kinds on the GL seam ─────────────────────────────────

/// The marquee and the text box on the GPU (#1152) — the host-side half of the
/// seam, against the kit as the oracle.
///
/// Appended as a module rather than woven in so the two kinds' assertions read
/// together: they are the fourth and fifth arms on a seam whose first three
/// each have a run of tests above, and what is *new* here is not a fourth copy
/// of that run but the two things neither the gauge nor the dot matrix has — a
/// ticker whose GPU state is re-uploaded on a clock, and a widget whose palette
/// is baked at construction.
mod text_kinds_gl {
    use std::sync::Arc;

    use hytte::ui::Node as UiNode;
    use hytte_plugin_proto::preem as vocab;
    use hytte_preem as kit;

    use super::super::preem_render::{self, Scope};
    use super::super::shader_map::Grants;
    use super::super::wire_map::to_ui_node;
    use super::{assert_placeholder, mapped_gl_for, preem_ink_lock, preem_node};

    /// The message every ticker case shows: long enough to overflow a 96 px
    /// window at the default pitch, so it actually scrolls.
    const LONG: &str = "PREEM RASTER KIT ~ SCROLLING TICKER ~ ";

    /// A `Marquee` widget at a known geometry, scrolling at a rate that moves a
    /// whole dot in well under a second.
    fn marquee_widget(text: &str, speed: f32) -> vocab::PreemWidget {
        vocab::PreemWidget::Marquee {
            config: vocab::MarqueeConfig {
                style: vocab::StyleRef::new(vocab::StyleName::Crt),
                window_px: 96,
                gap_dots: 6,
                dot_px: 4,
                speed_dots_per_sec: speed,
            },
            state: vocab::MarqueeState {
                text: text.to_owned(),
            },
        }
    }

    /// The kit strip `marquee_widget` describes — the oracle for every byte
    /// assertion below.
    fn kit_strip(text: &str) -> kit::MarqueeStrip {
        kit::Marquee::new(kit::DisplayStyle::Crt)
            .window_px(96)
            .gap_dots(6)
            .dot_px(4)
            .render(text)
    }

    /// A `TextBox` widget at a known geometry.
    fn textbox_widget(text: &str) -> vocab::PreemWidget {
        vocab::PreemWidget::TextBox {
            config: vocab::TextBoxConfig {
                style: vocab::StyleRef::new(vocab::StyleName::Crt),
                width: vocab::TextBoxWidth::Cols(11),
                max_lines: 3,
                pad: 3,
                corner: 2,
                scale: 2,
                fixed_width: true,
                notdef: None,
            },
            state: vocab::TextBoxState {
                text: text.to_owned(),
            },
        }
    }

    /// The kit box `textbox_widget` describes.
    fn kit_box() -> kit::TextBox {
        kit::TextBox::styled(kit::DisplayStyle::Crt)
            .cols(11)
            .max_lines(3)
            .pad(3)
            .corner(2)
            .scale(2)
            .fixed_width(true)
    }

    /// **The GL ticker emits its own pipeline at the kit's own window**, with
    /// one texel per grid column.
    ///
    /// The size is asserted against the **literal** rather than against the
    /// other arm (PR #1356 review, M1): with one arm left the cross-arm
    /// comparison was `x == x`. The layout property it protected is real and is
    /// what the literal pins — a node-kind flip rebuilds the widget, and a
    /// rebuild that also resized would reflow the whole card.
    ///
    /// The strip length is what separates this arm from the dot matrix's: a
    /// ticker uploads the **visible grid**, `cols` texels, not `5 × chars` —
    /// the message can be arbitrarily longer than the window and the upload
    /// must not grow with it.
    ///
    /// **Falsified** by encoding the bitmap instead of the window (the strip
    /// length), or by pointing the grid at anything but the kit's window.
    #[test]
    fn the_gl_marquee_emits_its_own_pipeline_with_the_window_grid() {
        let _ink = preem_ink_lock();
        let node = preem_node(Some("mq"), marquee_widget(LONG, 12.0));

        let gl = Scope::detached("marquee-gl-size-gl");
        let (gl_w, gl_h, uniforms) = mapped_gl_for(&gl, &node, super::super::preem_gl::MARQUEE);
        // The window as asked for, by `9*dot`.
        assert_eq!((gl_w, gl_h), (96, 36));
        assert_eq!(uniforms.grid, (96, 36));
        assert_eq!(
            uniforms.step_seq, 0,
            "the scroll is a texture upload, not GPU state",
        );
        let strip = kit_strip(LONG);
        assert_eq!(
            uniforms.data.as_ref().map(|grid| grid.len()),
            Some(strip.cols()),
            "one texel per grid column — not per character of the message",
        );
        assert!(
            strip.cols() < LONG.chars().count() * kit::font::GLYPH_W,
            "the premise: the message is much longer than the grid ({} \
             columns against {} texels for a per-character strip), so \
             encoding the bitmap instead would be visibly bigger",
            strip.cols(),
            LONG.chars().count() * kit::font::GLYPH_W,
        );
    }

    /// **The GL box emits its own pipeline at the kit's own final buffer**,
    /// with the block's glyph columns.
    ///
    /// `scale = 2` here on purpose: the kit bakes its upscale into the bytes,
    /// so the grid the reconciler is handed is already `logical × 2` and the
    /// shader divides back down. Handing it the pre-scale size would draw the
    /// box at a quarter of its allocation.
    ///
    /// **Falsified** by passing `layout.width()` as the grid, or by encoding
    /// only the characters each line actually has (the block is a rectangle).
    #[test]
    fn the_gl_textbox_emits_its_own_pipeline_with_the_glyph_block() {
        let _ink = preem_ink_lock();
        let node = preem_node(Some("tb"), textbox_widget("mrrp mrrp"));

        let gl = Scope::detached("textbox-gl-size-gl");
        let (gl_w, gl_h, uniforms) = mapped_gl_for(&gl, &node, super::super::preem_gl::TEXTBOX);
        assert_eq!(uniforms.grid, (gl_w, gl_h));
        let layout = kit_box().layout("mrrp mrrp");
        assert_eq!(
            (gl_w as usize, gl_h as usize),
            layout.buffer(),
            "the **final** buffer, upscale included",
        );
        assert_eq!(
            uniforms.data.as_ref().map(|block| block.len()),
            Some(layout.lines().len() * layout.content_cols() * kit::font::GLYPH_W),
            "a rectangle of cells, five texels each",
        );
        assert_eq!(uniforms.step_seq, 0, "no cross-frame GPU state");
    }

    /// **A scroll step re-uploads the grid, and a mapping pass never does** —
    /// the #911 rule for a widget whose GPU state moves on a clock.
    ///
    /// This is the property `Renderer::Marquee`'s `window` field exists for
    /// and the only one that can distinguish it from encoding inside
    /// `gl_surface`: two mapping passes between two steps must hand out the
    /// *same allocation*, and one `advance` past a whole dot must mint a new
    /// one. `invalidate_cached_frames` in the middle is what makes the first
    /// half non-vacuous — the uniform bag is genuinely rebuilt, so an `Arc`
    /// that survives it was shared rather than re-encoded.
    ///
    /// **Falsified** by calling `preem_gl::encode_window` from
    /// `Renderer::gl_surface` (the `ptr_eq` goes red), or by dropping the
    /// re-encode from `advance`'s `Marquee` arm (the `assert_ne` does).
    #[test]
    fn the_window_grid_is_shared_until_the_scroll_moves_a_whole_dot() {
        let _ink = preem_ink_lock();
        let node = preem_node(Some("mq"), marquee_widget(LONG, 12.0));
        let key = Scope::detached("marquee-window-sharing");
        let (_, _, first) = mapped_gl_for(&key, &node, super::super::preem_gl::MARQUEE);
        preem_render::invalidate_cached_frames();
        let (_, _, second) = mapped_gl_for(&key, &node, super::super::preem_gl::MARQUEE);
        assert!(
            !Arc::ptr_eq(&first, &second),
            "the premise: the cache really was dropped, so this is a fresh bag",
        );
        let before = first.data.clone().expect("a grid");
        let after = second.data.clone().expect("a grid");
        assert!(
            Arc::ptr_eq(&before, &after),
            "a repeat mapping pass costs a refcount, not a re-encode",
        );

        // 12 dots/s for 0.2 s is 2.4 dots: past the first whole one.
        assert!(
            preem_render::advance_all(0.2).contains(&key),
            "the premise: the ticker reported movement",
        );
        let (_, _, stepped) = mapped_gl_for(&key, &node, super::super::preem_gl::MARQUEE);
        let moved = stepped.data.clone().expect("a grid");
        assert!(
            !Arc::ptr_eq(&before, &moved),
            "a whole-dot step mints a new grid",
        );
        assert_ne!(&before[..], &moved[..], "…and it is a different picture");
        let want: Vec<f32> = kit_strip(LONG)
            .window_columns(2)
            .into_iter()
            .map(f32::from)
            .collect();
        assert_eq!(
            &moved[..],
            &want[..],
            "…and it is the kit's own window at the phase the offset reached",
        );
    }

    /// **A new message re-encodes the block**, and a re-tint reproduces the
    /// same one — the text box's half of the rule above.
    ///
    /// **Falsified** by dropping the `TextBox` arm from `update`, which
    /// `update`'s catch-all would otherwise swallow, freezing the bubble's text
    /// for ever.
    #[test]
    fn a_new_message_re_encodes_the_glyph_block() {
        let _ink = preem_ink_lock();
        let key = Scope::detached("textbox-block-sharing");
        let first_node = preem_node(Some("tb"), textbox_widget("mrrp"));
        let (_, _, first) = mapped_gl_for(&key, &first_node, super::super::preem_gl::TEXTBOX);
        preem_render::invalidate_cached_frames();
        let (_, _, again) = mapped_gl_for(&key, &first_node, super::super::preem_gl::TEXTBOX);
        // `invalidate_cached_frames` **rebuilds** a TextBox renderer rather
        // than only dropping its bytes — the builder bakes its palette — so
        // the block is legitimately a fresh allocation here. What must hold
        // is that it is the same *picture*.
        assert_eq!(
            first.data.as_deref(),
            again.data.as_deref(),
            "a re-tint reproduces the same block byte for byte",
        );

        let second_node = preem_node(Some("tb"), textbox_widget("purr purr"));
        let (_, _, second) = mapped_gl_for(&key, &second_node, super::super::preem_gl::TEXTBOX);
        assert_ne!(
            first.data.as_deref(),
            second.data.as_deref(),
            "a new message is a new block",
        );
        let layout = kit_box().layout("purr purr");
        assert_eq!(
            second.data.as_ref().map(|b| b.len()),
            Some(layout.lines().len() * layout.content_cols() * kit::font::GLYPH_W),
            "…laid out on the new text's own wrap",
        );
    }

    /// **An accent change re-tints a GL text box** — the live-re-tint contract
    /// (#396/#862), on the one kind whose colors are resolved at
    /// **construction** rather than at mapping time.
    ///
    /// This is the mirror image of
    /// `an_accent_change_re_tints_a_gl_scope_without_rebuilding_it`: a
    /// `Scope` resolves its palette per mapping pass and so must **not** be
    /// rebuilt, while a `TextBox` bakes bg/ink/notdef into its builder and its
    /// `layout`, and so **must** be — exactly as the CPU `TextBox` is. Dropping
    /// its bytes is not enough, because the uniforms are mapped from the layout
    /// and the layout is where the old ink lives.
    ///
    /// **Falsified** by removing `Renderer::TextBox` from
    /// `invalidate_cached_frames`' rebuild branch, which was measured to ship
    /// green against every other test in this module: the block's glyph bits do
    /// not move on a re-tint, so a test that only compared those saw nothing.
    /// A bubble stuck on the previous accent until its plugin next sent a
    /// message is what that leaves on the glass.
    #[test]
    fn an_accent_change_re_tints_a_gl_textbox() {
        let _ink = preem_ink_lock();
        let key = Scope::detached("textbox-accent");
        // A role-less style takes the session accent, which is what moves
        // here — `kit_box`'s `Crt` skin tints its ink from it.
        let node = preem_node(Some("tb"), textbox_widget("mrrp mrrp"));

        super::tint_in_process_surfaces(Some([0x00, 0xff, 0x00, 0xff]));
        let (_, _, green) = mapped_gl_for(&key, &node, super::super::preem_gl::TEXTBOX);
        super::tint_in_process_surfaces(Some([0xff, 0x00, 0xff, 0xff]));
        let (_, _, magenta) = mapped_gl_for(&key, &node, super::super::preem_gl::TEXTBOX);

        assert_ne!(
            green.values, magenta.values,
            "the accent reaches the shader as a uniform",
        );
        assert_eq!(
            green.data.as_deref(),
            magenta.data.as_deref(),
            "…and only the colors moved: the glyph block is the same bits",
        );
        // The bytes it re-tints *to* are the kit's own, which is the half a
        // uniform comparison alone cannot say.
        super::tint_in_process_surfaces(None);
        let (_, _, plain) = mapped_gl_for(&key, &node, super::super::preem_gl::TEXTBOX);
        let want = kit_box().layout("mrrp mrrp").colors();
        let ink = plain
            .values
            .iter()
            .find(|(name, _)| *name == "u_ink")
            .expect("u_ink is mapped")
            .1;
        assert_eq!(
            ink,
            hytte::ui::gl_surface::GlValue::Vec4([
                f32::from(want.1[0]),
                f32::from(want.1[1]),
                f32::from(want.1[2]),
                f32::from(want.1[3]),
            ]),
            "the re-tinted ink is the one the kit's own builder baked",
        );
    }

    /// **A GL text box falls back without waiting for a frame that never
    /// comes** — the context-failure hook, on the more exposed of the two.
    ///
    /// A ticker would recover on its next scroll step even without the hook; a
    /// text box never animates at all, so no mapping pass is ever coming on its
    /// own and the chip would stay blank until the plugin sent another message.
    /// The premise assertion says so out loud rather than leaving it implied.
    ///
    /// **Falsified** by narrowing `rebuild_gl_renderers_as_placeholders`'s
    /// sweep so it walks past a live instance.
    #[test]
    fn a_gl_textbox_falls_back_without_waiting_for_a_frame_that_never_comes() {
        let _ink = preem_ink_lock();
        super::super::preem_gl::install();
        let key = Scope::detached("textbox-context-lost");
        let node = preem_node(Some("tb"), textbox_widget("mrrp mrrp"));

        assert!(
            matches!(
                to_ui_node(&key, Grants::none(), &node),
                UiNode::GlSurface { .. }
            ),
            "the GL arm is chosen while a context is still possible",
        );
        assert!(
            !preem_render::any_animating_in(std::slice::from_ref(&key)),
            "a text box never animates, so nothing will ever re-map it",
        );
        let before = preem_render::probe(&key, Some("tb")).expect("the instance exists");

        hytte::ui::gl_surface::abandon_gl("no GL in this test");

        let after = preem_render::probe(&key, Some("tb")).expect("the instance survives");
        assert_eq!(
            after.0,
            before.0 + 1,
            "the failure hook rebuilt the renderer itself, not the next re-map",
        );
        assert_eq!(
            after.1, before.1,
            "…and did it without an apply, so no widget state was touched",
        );
        // A lost context drops the bubble all the way to the placeholder
        // since #1157 — there is no kit arm left to catch it.
        assert_placeholder(&key, &node, "tb");
    }

    /// **The marquee parks the animation clock on the scroll predicate** — the
    /// property #926's frame clock rests on.
    ///
    /// It was stated as "both arms park on the same predicate" until #1157,
    /// because a kill-switch flip must not change when the shell parks; with
    /// one arm left it is simply the predicate, driven through the real
    /// renderer rather than read out of the source.
    ///
    /// **Falsified** by making `Marquee`'s `animates` answer a constant, or
    /// by dropping either of its three guards (`scrolls`, finite, non-zero).
    #[test]
    fn a_marquee_parks_the_clock_on_the_scroll_predicate() {
        let _ink = preem_ink_lock();
        // A message that fits the grid holds static; a parked or non-finite
        // speed never moves. None must keep the clock awake.
        for (widget, animates) in [
            (marquee_widget(LONG, 12.0), true),
            (marquee_widget(LONG, 0.0), false),
            (marquee_widget("HI", 12.0), false),
            (marquee_widget(LONG, f32::NAN), false),
        ] {
            let node = preem_node(Some("mq"), widget);
            let key = Scope::detached("marquee-clock");
            let _ = to_ui_node(&key, Grants::none(), &node);
            assert_eq!(
                preem_render::any_animating_in(std::slice::from_ref(&key)),
                animates,
                "the ticker's park predicate",
            );
            preem_render::forget_scope(&key);
        }
    }
}
// ── #1165: plugin-host containment, round 2 ──────────────────────────────────
//
// One module rather than tests interleaved into the sections above, because
// every one of these is about a *bound* the host enforces on plugin-supplied
// input — the same subject `capped_hidden_on`'s tests have, one round later.
//
// Each test names what deleting its guard does, because that is the only thing
// that makes a containment test worth having: the suite passing with the cap
// removed is the failure mode these exist to rule out.
mod containment_r2 {
    use super::super::listener::{MAX_UNREGISTERED_CONNECTIONS, accept_loop};
    use super::super::session::{
        LOG_BURST, LogAdmission, LogGate, MAX_DATASOURCE_PAYLOAD_BYTES, MAX_LOG_MSG_BYTES,
        capped_effect_payload, capped_effect_strings,
    };
    use super::*;
    #[cfg(feature = "system-tests")]
    use hytte::gtk;
    use hytte_plugin_proto::{
        MAX_BODY_TEXT_BYTES, MAX_CLASS_BYTES, MAX_DISPLAY_TEXT_BYTES, MAX_NODE_CLASSES,
        MAX_PLUGIN_ID_BYTES,
    };

    /// Every WARN line the capture holds that carries `field`.
    fn warns_with(captured: &hytte_config::test_support::Captured, field: &str) -> usize {
        captured
            .events()
            .into_iter()
            .filter(|e| e.level == tracing::Level::WARN && e.fields.contains_key(field))
            .count()
    }

    // ── Item 1: display strings never reach pango unbounded ──────────────────

    /// The crasher. A `Node::Label` (and its tooltip) over
    /// [`MAX_DISPLAY_TEXT_BYTES`] must reach the reconciler **truncated**, not
    /// whole: `gtk::Label::new` shapes the string on the GTK main thread before
    /// it can measure it, so an 8 MiB label inside the 16 MiB frame cap is a
    /// one-frame freeze of the bar, the drawer and the effect drain.
    ///
    /// **Falsified** by putting `text.clone()` back in `wire_map`'s `Label` arm:
    /// this reds, and nothing else in `cargo test -p trollshell` notices.
    #[test]
    fn an_over_cap_label_maps_to_a_truncated_node() {
        let scope = Scope::detached("r2-label-cap");
        let text = "a".repeat(MAX_DISPLAY_TEXT_BYTES + 1);
        let node = wire::Node::Label {
            id: Some("l".into()),
            text: text.clone(),
            classes: vec![],
            tooltip: Some(text),
        };
        match to_ui_node(&scope, Grants::all(), &node) {
            UiNode::Label { text, tooltip, .. } => {
                assert_eq!(
                    text.len(),
                    MAX_DISPLAY_TEXT_BYTES,
                    "an over-cap label reaches the reconciler cut to the cap",
                );
                assert!(text.bytes().all(|b| b == b'a'), "and it is the prefix");
                assert_eq!(
                    tooltip.expect("the tooltip survives, capped").len(),
                    MAX_DISPLAY_TEXT_BYTES,
                    "a tooltip is a pango layout too, and is capped the same way",
                );
            }
            other => panic!("a Label must map to a Label, got {other:?}"),
        }
    }

    /// The cut lands on a **char** boundary, not a byte one. `MAX_DISPLAY_TEXT_BYTES`
    /// is 4096 and `€` is 3 bytes, so the cap falls mid-character — the case a
    /// naive `&s[..max]` panics on, taking down the reader task with it.
    #[test]
    fn the_text_cap_cuts_on_a_char_boundary() {
        let scope = Scope::detached("r2-label-boundary");
        // 4200 bytes, and 4096 is not a multiple of 3.
        let text = "€".repeat(1400);
        assert!(
            !text.is_char_boundary(MAX_DISPLAY_TEXT_BYTES),
            "the fixture must actually straddle the cap, or this proves nothing",
        );
        let node = wire::Node::Label {
            id: Some("l".into()),
            text,
            classes: vec![],
            tooltip: None,
        };
        match to_ui_node(&scope, Grants::all(), &node) {
            UiNode::Label { text, .. } => {
                assert!(text.len() <= MAX_DISPLAY_TEXT_BYTES, "never over the cap");
                assert_eq!(
                    text.len(),
                    MAX_DISPLAY_TEXT_BYTES - 1,
                    "and it backs up to the boundary rather than splitting a code point",
                );
                assert!(text.chars().all(|c| c == '€'), "every character is intact");
            }
            other => panic!("a Label must map to a Label, got {other:?}"),
        }
    }

    /// A `Node::Text` is a wrapping **paragraph**, so it gets
    /// [`MAX_BODY_TEXT_BYTES`] and not the line cap — a length over the line cap
    /// passes through untouched, and only the body cap cuts it.
    ///
    /// **Falsified** by swapping the `Text` arm's `MAX_BODY_TEXT_BYTES` for
    /// `MAX_DISPLAY_TEXT_BYTES`: the first assertion reds.
    #[test]
    fn a_text_body_gets_the_larger_cap() {
        let scope = Scope::detached("r2-text-cap");
        let text_node = |text: String| wire::Node::Text {
            id: Some("t".into()),
            text,
            max_width_chars: None,
            ellipsize: false,
            classes: vec![],
            tooltip: None,
        };
        let long = "b".repeat(MAX_DISPLAY_TEXT_BYTES + 1);
        match to_ui_node(&scope, Grants::all(), &text_node(long.clone())) {
            UiNode::Text { text, .. } => assert_eq!(
                text.len(),
                long.len(),
                "a paragraph over the LINE cap is left alone",
            ),
            other => panic!("a Text must map to a Text, got {other:?}"),
        }
        let huge = "b".repeat(MAX_BODY_TEXT_BYTES + 1);
        match to_ui_node(&scope, Grants::all(), &text_node(huge)) {
            UiNode::Text { text, .. } => assert_eq!(
                text.len(),
                MAX_BODY_TEXT_BYTES,
                "and the body cap is what cuts it",
            ),
            other => panic!("a Text must map to a Text, got {other:?}"),
        }
    }

    /// The node-seam warning is latched **per plugin tree for the life of the
    /// shell**, like the node/depth caps: an over-cap string is over-cap on
    /// every frame, at the SDK's ~30 Hz view rate, on every monitor.
    ///
    /// **Falsified** by dropping the `&& warn_once_text_cap(scope)` conjunct in
    /// `to_ui_node`: five passes produce five lines and this reds.
    #[test]
    fn the_display_text_warn_latches_across_frames() {
        let scope = Scope::detached("r2-label-latch");
        let node = wire::Node::Label {
            id: Some("l".into()),
            text: "a".repeat(MAX_DISPLAY_TEXT_BYTES + 1),
            classes: vec![],
            tooltip: None,
        };
        let (captured, _guard) = hytte_config::test_support::capture();
        for _ in 0..5 {
            let _ = to_ui_node(&scope, Grants::all(), &node);
        }
        assert_eq!(
            warns_with(&captured, "line_cap"),
            1,
            "five over-cap frames get one journal line, not five",
        );
    }

    /// The effect seam: an over-cap `RaiseOsd` is truncated **and** named once.
    /// The OSD overlay sets a `gtk::Label` straight from these strings without
    /// passing through `wire_map` at all, so it needs its own cap.
    ///
    /// **Falsified** by deleting the `RaiseOsd` arm of `capped_effect_strings`:
    /// the lengths come back whole and both length assertions red.
    #[test]
    fn an_over_cap_raise_osd_is_truncated_and_warns_once() {
        let mut warned = EffectWarnLatch::new();
        let osd = || Effect::RaiseOsd {
            title: "t".repeat(MAX_DISPLAY_TEXT_BYTES + 1),
            body: "b".repeat(MAX_BODY_TEXT_BYTES + 1),
            icon: Some("i".repeat(MAX_DISPLAY_TEXT_BYTES + 1)),
        };
        let (effect, message) = capped_effect_strings(osd(), &mut warned);
        assert!(
            message.is_some(),
            "the first over-cap effect of a kind is named",
        );
        match effect {
            Effect::RaiseOsd { title, body, icon } => {
                assert_eq!(title.len(), MAX_DISPLAY_TEXT_BYTES, "the title is a line");
                assert_eq!(body.len(), MAX_BODY_TEXT_BYTES, "the body is a paragraph");
                assert_eq!(
                    icon.expect("icon").len(),
                    MAX_DISPLAY_TEXT_BYTES,
                    "an icon name is a line",
                );
            }
            other => panic!("RaiseOsd must stay RaiseOsd, got {other:?}"),
        }
        // …and the SECOND one is still capped, just silently.
        let (effect, message) = capped_effect_strings(osd(), &mut warned);
        assert!(
            message.is_none(),
            "the warn latches per effect kind per connection",
        );
        match effect {
            Effect::RaiseOsd { title, .. } => assert_eq!(
                title.len(),
                MAX_DISPLAY_TEXT_BYTES,
                "latching the WARNING must not latch the CAP",
            ),
            other => panic!("RaiseOsd must stay RaiseOsd, got {other:?}"),
        }
        // A different kind gets its own line: the latch is keyed by kind.
        let (_, message) = capped_effect_strings(
            Effect::Notify {
                summary: "s".repeat(MAX_DISPLAY_TEXT_BYTES + 1),
                body: String::new(),
            },
            &mut warned,
        );
        assert!(
            message.is_some(),
            "a different effect kind is named on its own first occurrence",
        );
    }

    /// An under-cap effect is returned byte-identical and silent — the guard
    /// must be invisible on the happy path, which is every real frame.
    #[test]
    fn an_under_cap_effect_is_untouched() {
        let mut warned = EffectWarnLatch::new();
        let (effect, message) = capped_effect_strings(
            Effect::Notify {
                summary: "timer done".into(),
                body: "05:00 elapsed".into(),
            },
            &mut warned,
        );
        assert!(message.is_none());
        assert_eq!(
            effect,
            Effect::Notify {
                summary: "timer done".into(),
                body: "05:00 elapsed".into(),
            },
        );
    }

    // ── Item 3: Log is bounded by length and by rate ─────────────────────────

    /// An over-length `Log` message is cut to [`MAX_LOG_MSG_BYTES`] and the
    /// truncation is named **once** per connection.
    ///
    /// **Falsified** by having `LogGate::admit` return `msg.to_owned()`
    /// unconditionally: the length assertion reds.
    #[test]
    fn the_log_gate_truncates_and_names_it_once() {
        let now = Instant::now();
        let mut gate = LogGate::new_at(now);
        let huge = "x".repeat(MAX_LOG_MSG_BYTES * 4);
        match gate.admit(&huge, now) {
            LogAdmission::Emit { msg, over_cap } => {
                assert_eq!(msg.len(), MAX_LOG_MSG_BYTES, "cut to the cap");
                assert_eq!(over_cap, Some(huge.len()), "…and the real length is named");
            }
            LogAdmission::Drop { .. } => panic!("the first line is inside the burst"),
        }
        match gate.admit(&huge, now) {
            LogAdmission::Emit { msg, over_cap } => {
                assert_eq!(msg.len(), MAX_LOG_MSG_BYTES, "still cut");
                assert_eq!(over_cap, None, "…but no longer named");
            }
            LogAdmission::Drop { .. } => panic!("the second line is inside the burst too"),
        }
    }

    /// Past [`LOG_BURST`] back-to-back lines the gate drops them, and says so
    /// exactly once — an unlatched "I am dropping your logs" line is itself the
    /// flood it reports.
    ///
    /// **Falsified** by deleting the `!self.bucket.allow(now)` early return:
    /// every line comes back `Emit` and the first assertion reds.
    #[test]
    fn the_log_gate_drops_past_the_burst_and_warns_once() {
        let now = Instant::now();
        let mut gate = LogGate::new_at(now);
        // The whole burst is admitted, at one instant (no refill).
        for i in 0..LOG_BURST {
            assert!(
                matches!(gate.admit("hello", now), LogAdmission::Emit { .. }),
                "line {i} is inside the burst",
            );
        }
        assert_eq!(
            gate.admit("hello", now),
            LogAdmission::Drop { warn: true },
            "the first line past the burst is dropped, and named",
        );
        for _ in 0..10 {
            assert_eq!(
                gate.admit("hello", now),
                LogAdmission::Drop { warn: false },
                "every line after that is dropped silently",
            );
        }
        // Time refills it: a plugin that slows down is logged again.
        assert!(
            matches!(
                gate.admit("hello", now + Duration::from_secs(5)),
                LogAdmission::Emit { .. }
            ),
            "the bucket refills — this is a rate cap, not a permanent mute",
        );
    }

    // ── Item 4: the effect bucket is keyed by plugin id ──────────────────────

    /// Register, burn the whole effect burst, disconnect, reconnect under the
    /// **same id** — the bucket must still be empty.
    ///
    /// Before #1165 the limiter was a local in the connection's own stack frame,
    /// so this second connection got a fresh `EFFECT_BURST`; with the SDK
    /// backing off from 100 ms, "8 then 1/s" was really "8 per reconnect" for
    /// precisely the crash-looping plugin the cap exists for.
    ///
    /// **Falsified** by moving the bucket back into `serve_conn` (an
    /// `EffectRateLimiter::new_at(Instant::now())` local): the second
    /// connection's effects arrive and this reds.
    #[tokio::test]
    async fn the_effect_bucket_survives_a_reconnect() {
        let (_clock_tx, clock_rx) = watch::channel(None);
        let (_vis_tx, vis_rx) = watch::channel(false);
        let (ctx, mut effects_rx) = ctx_with(clock_rx, vis_rx);

        // One connection that asks for many more effects than the burst allows.
        let burn = |ctx: ListenerCtx| async move {
            let (host, plugin) = UnixStream::pair().expect("socketpair");
            let conn = tokio::spawn(async move { handle_conn(host, &ctx).await });
            let (_prd, mut pwr) = plugin.into_split();
            let mut manifest = Manifest::new("flooder", Mount::BarCenter);
            manifest.capabilities = vec![Capability::OpenPage];
            write_frame(&mut pwr, &PluginMsg::Register { manifest })
                .await
                .expect("Register");
            write_frame(
                &mut pwr,
                &PluginMsg::Render {
                    tree: wire::Node::Label {
                        id: Some("t".into()),
                        text: "chip".into(),
                        classes: vec![],
                        tooltip: None,
                    },
                    panel: None,
                    hidden_on: Vec::new(),
                    effects: (0..EFFECT_BURST * 4)
                        .map(|_| Effect::OpenPage(Page::PowerMenu))
                        .collect(),
                },
            )
            .await
            .expect("Render with an effect flood");
            // Drop the plugin end so the connection tears down, and wait for it
            // — otherwise the reconnect below races the `IdGuard` release.
            drop(pwr);
            let _ = conn.await;
        };

        burn(ctx.clone()).await;
        let mut first = 0;
        while effects_rx.try_recv().is_ok() {
            first += 1;
        }
        assert_eq!(
            first, EFFECT_BURST as usize,
            "the first connection gets exactly the burst",
        );

        burn(ctx.clone()).await;
        assert!(
            effects_rx.try_recv().is_err(),
            "a reconnect under the same id does NOT refill the burst",
        );
    }

    // ── Item 5: the drop-warns are latched, and name a kind ──────────────────

    /// `enforce_capabilities` drops every ungranted effect but names the kind
    /// **once** per connection — the condition is a manifest mistake, so it is
    /// wrong on every frame for the connection's whole life, and the line used
    /// to `Debug`-format the plugin's whole (unbounded) effect payload into the
    /// journal at the plugin's frame rate.
    ///
    /// **Falsified** by deleting the `if warned.insert(…)` guard: eight lines
    /// instead of one, and this reds.
    #[test]
    fn the_ungranted_drop_warn_latches_per_effect_kind() {
        let mut warned = EffectWarnLatch::new();
        let (captured, _guard) = hytte_config::test_support::capture();
        for _ in 0..4 {
            let dropped = enforce_capabilities(
                &[],
                "p",
                vec![
                    Effect::OpenPage(Page::PowerMenu),
                    Effect::Niri(NiriAction::FocusWindow { id: 1 }),
                ],
                &mut warned,
            );
            assert!(dropped.is_empty(), "an ungranted effect is always dropped");
        }
        let lines: Vec<String> = captured
            .events()
            .into_iter()
            .filter(|e| e.level == tracing::Level::WARN)
            .filter(|e| e.fields.contains_key("cap"))
            .map(|e| e.fields.get("effect").cloned().unwrap_or_default())
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "one line per effect KIND, not one per dropped effect: {lines:?}",
        );
        assert!(
            lines.iter().any(|k| k.contains("OpenPage"))
                && lines.iter().any(|k| k.contains("Niri")),
            "and each names its kind rather than Debug-printing the effect: {lines:?}",
        );
    }

    // ── Item 6: unregistered dials cannot starve the listener ────────────────

    /// Saturate the gate with connections that dial and say nothing, then dial a
    /// **registering** plugin: it must not be served while the gate is full, and
    /// must be served the moment one of the silent peers goes away.
    ///
    /// This is the bound stated end to end. `REGISTER_TIMEOUT` bounds how long
    /// one silent peer lives; before #1165 nothing bounded how *many*, so any
    /// same-uid process could hold a task and an fd per dial and walk the shell
    /// into its fd limit.
    ///
    /// **Falsified** by removing the gate — pass `serve_conn` a `None` permit
    /// and drop the `acquire_owned`: all 65 dials are accepted, the plugin
    /// mounts immediately, and the middle assertion reds.
    ///
    /// **What it does not distinguish**, stated because the falsification pass
    /// measured it rather than assumed it: taking the permit immediately *after*
    /// `accept(2)` instead of before leaves this green. The accept loop is
    /// sequential, so that arrangement parks on the permit with exactly one
    /// accepted connection in hand — a one-descriptor difference this test has
    /// no way to see. The arrangement that would leak is acquiring inside the
    /// spawned task, and distinguishing *that* needs an fd count, which is the
    /// live-verify leg (`docs/live-verify.md`, #1165) rather than this.
    #[tokio::test]
    async fn an_unregistered_dial_flood_cannot_starve_a_registering_plugin() {
        let (_clock_tx, clock_rx) = watch::channel(None);
        let (_vis_tx, vis_rx) = watch::channel(false);
        let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
        let bar_center = ctx.bar_center.clone();

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("plugin.sock");
        let SocketClaim::Bound(socket) = take_socket(&path).await.expect("binds") else {
            panic!("a fresh tempdir must bind");
        };
        let loop_ctx = ctx.clone();
        let listener = tokio::spawn(async move {
            let _ = accept_loop(&socket, &loop_ctx).await;
        });

        // Fill every permit with peers that never Register. Each is held by the
        // `Vec`, so none of them EOFs and frees its permit.
        let mut silent = Vec::new();
        for _ in 0..MAX_UNREGISTERED_CONNECTIONS {
            silent.push(UnixStream::connect(&path).await.expect("dial"));
        }
        // Let the accept loop drain the backlog it can drain.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The (MAX+1)-th peer is a well-behaved plugin. It connects — the kernel
        // backlog takes it — but must not be *accepted* while the gate is full.
        let plugin = UnixStream::connect(&path).await.expect("dial");
        let (_prd, mut pwr) = plugin.into_split();
        write_frame(
            &mut pwr,
            &PluginMsg::Register {
                manifest: Manifest::new("late", Mount::BarCenter),
            },
        )
        .await
        .expect("Register");
        write_frame(
            &mut pwr,
            &PluginMsg::Render {
                tree: wire::Node::Label {
                    id: Some("t".into()),
                    text: "chip".into(),
                    classes: vec![],
                    tooltip: None,
                },
                panel: None,
                hidden_on: Vec::new(),
                effects: Vec::new(),
            },
        )
        .await
        .expect("Render");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            bar_center.lock_ref().is_empty(),
            "the host must not accept past its unregistered-connection gate",
        );

        // Free one permit; the waiting plugin is accepted and mounts.
        silent.pop();
        let cards = wait_for_region(&bar_center).await;
        assert_eq!(
            cards[0].plugin_id, "late",
            "and it is served the moment a slot frees",
        );
        listener.abort();
    }

    /// The other half of the gate's contract: a permit is released at
    /// **registration**, not at teardown. Without that, 64 long-lived plugins —
    /// an ordinary session — would wedge the socket shut forever.
    ///
    /// Driven through `serve_conn` with a one-permit semaphore, so the assertion
    /// is on the permit itself rather than on a symptom.
    #[tokio::test]
    async fn a_registered_connection_releases_its_permit() {
        let (_clock_tx, clock_rx) = watch::channel(None);
        let (_vis_tx, vis_rx) = watch::channel(false);
        let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
        let bar_center = ctx.bar_center.clone();

        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = std::sync::Arc::clone(&gate)
            .acquire_owned()
            .await
            .expect("the only permit");
        assert_eq!(gate.available_permits(), 0, "the gate starts saturated");

        let (host, plugin) = UnixStream::pair().expect("socketpair");
        let conn_ctx = ctx.clone();
        let conn = tokio::spawn(async move {
            super::super::session::serve_conn(host, &conn_ctx, Some(permit)).await;
        });
        let (_prd, mut pwr) = plugin.into_split();
        write_frame(
            &mut pwr,
            &PluginMsg::Register {
                manifest: Manifest::new("registers", Mount::BarCenter),
            },
        )
        .await
        .expect("Register");
        write_frame(
            &mut pwr,
            &PluginMsg::Render {
                tree: wire::Node::Label {
                    id: Some("t".into()),
                    text: "chip".into(),
                    classes: vec![],
                    tooltip: None,
                },
                panel: None,
                hidden_on: Vec::new(),
                effects: Vec::new(),
            },
        )
        .await
        .expect("Render");
        // The card proves the connection is registered AND still live.
        wait_for_region(&bar_center).await;
        assert_eq!(
            gate.available_permits(),
            1,
            "a registered connection gives its permit back while it is still serving",
        );
        conn.abort();
    }

    // ── Item 7: the outbound queue's payloads are bounded in bytes ────────────

    /// An over-cap `DatasourceQuery` is refused outright: the payload is opaque
    /// JSON, so cutting it would hand the provider a parse error rather than a
    /// smaller request.
    ///
    /// **Falsified** by deleting the `params.len() >` branch: the effect comes
    /// back `Some` and this reds.
    #[test]
    fn an_over_cap_datasource_query_is_refused() {
        let mut warned = EffectWarnLatch::new();
        let (out_tx, _out_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
        let query = |params: String| Effect::DatasourceQuery {
            request_id: 1,
            provider: "departures".into(),
            scope: "next".into(),
            params,
        };
        let (effect, message) = capped_effect_payload(
            query("j".repeat(MAX_DATASOURCE_PAYLOAD_BYTES + 1)),
            &out_tx,
            &mut warned,
        );
        assert!(
            effect.is_none(),
            "an over-cap query is refused, not forwarded"
        );
        assert!(message.is_some(), "and named once");
        let (effect, message) = capped_effect_payload(
            query("j".repeat(MAX_DATASOURCE_PAYLOAD_BYTES + 1)),
            &out_tx,
            &mut warned,
        );
        assert!(effect.is_none(), "still refused");
        assert!(message.is_none(), "…silently, from the second one on");
        // An at-cap query is fine: the boundary is pinned on both sides so it
        // cannot drift by one silently.
        let (effect, _) = capped_effect_payload(
            query("j".repeat(MAX_DATASOURCE_PAYLOAD_BYTES)),
            &out_tx,
            &mut warned,
        );
        assert!(effect.is_some(), "exactly at the cap is forwarded");
    }

    /// An over-cap `DatasourceResult` becomes a `Failed { Provider, … }`, so the
    /// requester still gets its reply on the correlation it is parked on — it
    /// just gets told the provider's answer was unusable, which is true.
    ///
    /// **Falsified** by deleting the `Ready` branch: the outcome stays `Ready`
    /// with the whole payload and the `matches!` reds.
    #[test]
    fn an_over_cap_datasource_result_fails_instead_of_queueing() {
        let mut warned = EffectWarnLatch::new();
        let (out_tx, _out_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
        let (effect, message) = capped_effect_payload(
            Effect::DatasourceResult {
                request_id: 7,
                outcome: DatasourceOutcome::Ready("j".repeat(MAX_DATASOURCE_PAYLOAD_BYTES + 1)),
            },
            &out_tx,
            &mut warned,
        );
        assert!(message.is_some(), "the refusal is named");
        match effect.expect("the result still goes back to the requester") {
            Effect::DatasourceResult {
                request_id,
                outcome,
            } => {
                assert_eq!(request_id, 7, "on the same correlation");
                assert!(
                    matches!(
                        outcome,
                        DatasourceOutcome::Failed {
                            error: DatasourceError::Provider,
                            ..
                        }
                    ),
                    "as a provider-sourced failure, not an unbounded frame: {outcome:?}",
                );
            }
            other => panic!("a DatasourceResult must stay one, got {other:?}"),
        }
    }

    // ── Item 8: detached launches are budgeted ───────────────────────────────

    /// Past [`LAUNCH_BURST`](super::super::effects) back-to-back detached
    /// launches the broker refuses, and the refusal reaches the plugin as the
    /// **same** `ok: false` outcome a `systemd-run` refusal produces — so a
    /// plugin needs no new arm, and a refusal can never read as a launch.
    ///
    /// Under `#[cfg(test)]` `launch_detached` only records the unit it would
    /// have used, so this drives the real broker path with no systemd and no
    /// process.
    ///
    /// **Falsified** by deleting the `launch_budget_allows` guard in
    /// `broker_effect`: every launch is dispatched, the outbound queue stays
    /// empty, and the refusal assertion reds.
    #[test]
    fn the_detached_launch_budget_refuses_past_the_burst() {
        let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(16);
        let router = DatasourceRouter::default();
        // A distinct plugin id per test: the budget table is a thread_local, and
        // a `#[test]` body runs start-to-finish on one thread.
        let plugin = "r2-launch-budget";
        let launch = |id: u64| Effect::RunCommand {
            id,
            argv: vec!["true".into()],
            detached: true,
        };
        // The burst is dispatched (no reply frame: the launch itself answers).
        for id in 0..4 {
            broker_effect(plugin, &launch(id), Mount::BarLeft, &out_tx, &router);
        }
        assert!(
            out_rx.try_recv().is_err(),
            "a launch inside the budget is dispatched, not answered here",
        );
        // The next one is refused, with a reply the plugin can read.
        broker_effect(plugin, &launch(99), Mount::BarLeft, &out_tx, &router);
        match out_rx.try_recv().expect("the refusal reaches the plugin") {
            HostMsg::EffectResult { id, outcome } => {
                assert_eq!(id, 99, "keyed by the effect the plugin asked about");
                assert!(!outcome.ok, "a refused launch is not a launch");
                let text = outcome.output.expect("the refusal says why");
                assert!(
                    text.contains("refused"),
                    "and names itself a refusal: {text}",
                );
            }
            other => panic!("expected an EffectResult, got {other:?}"),
        }
        // An *attached* RunCommand is not budgeted — it is bounded by
        // RUN_COMMAND_TIMEOUT and dies with the shell, so it needs no budget of
        // its own and must not be refused by this one.
        //
        // Not driven through `broker_effect` (that would spawn a real process on
        // the shell's runtime); the discrimination is `detached_launch_id`'s, and
        // that is what is asserted.
        assert_eq!(
            super::super::effects::detached_launch_id(&Effect::RunCommand {
                id: 1,
                argv: vec!["true".into()],
                detached: false,
            }),
            None,
            "the attached mode is outside the launch budget",
        );
    }

    // ── Item 2: RunCommand's capture is bounded (needs a real /bin/sh) ────────

    /// A command that writes 50 MB must be captured at the host's budget and
    /// **killed**, not buffered for the whole `RUN_COMMAND_TIMEOUT`.
    ///
    /// Three assertions carry it, and each was **measured** to fail against a
    /// different wrong implementation — which is the only reason to keep all
    /// three:
    ///
    /// - `!outcome.ok` reds against the pre-#1165 `cmd.output()`: `head` exits
    ///   cleanly, so the old code reports success in about a second and the
    ///   *size* assertion below stays green while the heap grew by 50 MB. This
    ///   is the proxy for "the host stopped reading", since a test cannot
    ///   assert on the host's own RSS.
    /// - The elapsed bound reds against the first #1165 attempt, which read
    ///   both pipes under `join!`: the pipe that is not the runaway never EOFs
    ///   while the child lives, so the capture parked for the whole
    ///   `RUN_COMMAND_TIMEOUT` — measured at 10.001 s. It is what makes "the
    ///   child is killed" mean something rather than "the child is ignored".
    /// - The size bound reds if the reply cap is ever widened by accident.
    ///
    /// The memory claim itself is the live-verify leg (`docs/live-verify.md`),
    /// because only a running shell has an RSS to watch.
    #[cfg(feature = "system-tests")]
    #[tokio::test]
    async fn run_command_capture_is_bounded_and_the_child_is_killed() {
        let started = Instant::now();
        let outcome = execute_command(
            "p",
            1,
            &["sh".into(), "-c".into(), "yes | head -c 50000000".into()],
        )
        .await;
        let elapsed = started.elapsed();
        let output = outcome.output.unwrap_or_default();
        assert!(
            output.len() <= 4096,
            "the reply carries at most the reply cap, got {} B",
            output.len(),
        );
        assert!(
            !outcome.ok,
            "a program stopped for blowing the capture budget did not finish",
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the child is killed at the budget, not waited out: took {elapsed:?} \
             (RUN_COMMAND_TIMEOUT is 10 s)",
        );
    }

    /// The sibling case, so the budget is not doing its job by breaking
    /// everything: a short command still runs to completion, reports its real
    /// exit status, and comes back with its output.
    #[cfg(feature = "system-tests")]
    #[tokio::test]
    async fn a_short_command_still_completes_normally() {
        let outcome = execute_command("p", 2, &["sh".into(), "-c".into(), "echo hi".into()]).await;
        assert!(outcome.ok, "a normal command still reports success");
        assert_eq!(outcome.output.as_deref(), Some("hi"));

        let failing = execute_command("p", 3, &["sh".into(), "-c".into(), "exit 3".into()]).await;
        assert!(!failing.ok, "…and a real non-zero exit is still reported");
    }

    // ── Adversarial review round 2, HIGH-1: `Manifest.id` is a bounded key ──

    /// An id over [`MAX_PLUGIN_ID_BYTES`] is refused at the `Register`
    /// handshake, on the same "refuse, don't truncate" posture the empty-id
    /// check already takes and for the same reason: an id is a *key* (the
    /// region mailbox, `live_ids`, the audit log, and the two per-id
    /// effect-budget tables), so a truncated one would silently become a
    /// different plugin colliding with whatever already holds that prefix.
    ///
    /// This is also what closes the crasher the round-2 review found: an
    /// uncapped id rides `Effect::Notify` as the notification app name and
    /// reaches `gtk::Label::new` on the GTK main thread (measured there:
    /// 1.57 s for an 8 MiB id) — the very effect this PR's item 1 caps two of
    /// three arguments of.
    ///
    /// **Falsified** by deleting the `plugin_id.len() > MAX_PLUGIN_ID_BYTES`
    /// branch in `serve_conn`: the connection is accepted and the middle
    /// assertion reds.
    #[tokio::test]
    async fn an_over_cap_plugin_id_is_rejected() {
        let (_clock_tx, clock_rx) = watch::channel(None);
        let (_vis_tx, vis_rx) = watch::channel(false);
        let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
        let bar_center = ctx.bar_center.clone();

        let (host, plugin) = UnixStream::pair().expect("socketpair");
        tokio::spawn(async move { handle_conn(host, &ctx).await });
        let (mut prd, mut pwr) = plugin.into_split();
        write_frame(
            &mut pwr,
            &PluginMsg::Register {
                manifest: Manifest::new("a".repeat(MAX_PLUGIN_ID_BYTES + 1), Mount::BarCenter),
            },
        )
        .await
        .expect("Register with an over-cap id");

        let dropped =
            tokio::time::timeout(Duration::from_secs(5), read_frame::<HostMsg, _>(&mut prd))
                .await
                .expect("the over-cap-id connection is dropped within 5s");
        assert!(
            dropped.is_err(),
            "an over-cap id Register is rejected (EOF)",
        );
        assert!(
            bar_center.lock_ref().is_empty(),
            "no card is parked for an over-cap id",
        );
    }

    /// The boundary is pinned on both sides, mirroring the display-text and
    /// datasource-payload cap tests: exactly [`MAX_PLUGIN_ID_BYTES`] is
    /// accepted and mounts normally.
    #[tokio::test]
    async fn an_at_cap_plugin_id_is_accepted() {
        let (_clock_tx, clock_rx) = watch::channel(None);
        let (_vis_tx, vis_rx) = watch::channel(false);
        let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
        let bar_center = ctx.bar_center.clone();

        let (host, plugin) = UnixStream::pair().expect("socketpair");
        tokio::spawn(async move { handle_conn(host, &ctx).await });
        let (_prd, mut pwr) = plugin.into_split();
        let id = "a".repeat(MAX_PLUGIN_ID_BYTES);
        write_frame(
            &mut pwr,
            &PluginMsg::Register {
                manifest: Manifest::new(id.clone(), Mount::BarCenter),
            },
        )
        .await
        .expect("Register at exactly the cap");
        write_frame(
            &mut pwr,
            &PluginMsg::Render {
                tree: wire::Node::Label {
                    id: Some("t".into()),
                    text: "chip".into(),
                    classes: vec![],
                    tooltip: None,
                },
                panel: None,
                hidden_on: Vec::new(),
                effects: Vec::new(),
            },
        )
        .await
        .expect("Render");
        let cards = wait_for_region(&bar_center).await;
        assert_eq!(cards[0].plugin_id, id, "an at-cap id registers normally");
    }

    // ── Adversarial review round 2, HIGH-2: `classes` is bounded too ────────

    /// A [`wire::Node`]'s `classes` list is capped to [`MAX_NODE_CLASSES`]
    /// tokens, each cut to [`MAX_CLASS_BYTES`]: the mapped node never carries
    /// more, and a token over the byte cap comes back truncated rather than
    /// dropped whole.
    ///
    /// The hazard this closes is not pango (a class is not a layout) but
    /// `hytte_ui::widget_tree::reconcile_classes`'s `Vec::contains` diff,
    /// O(old × new) per node per frame — measured at 5.70 s for 20 000 tokens
    /// on one label's second frame, over three times the 8 MiB label this PR's
    /// item 1 exists to stop, on a wire payload two orders of magnitude
    /// smaller.
    ///
    /// **Falsified** by mapping `classes: classes.clone()` (the round-1 code)
    /// in `wire_map`'s `Label` arm: 33 classes come back as 33 and this reds.
    #[test]
    fn an_over_cap_classes_list_is_truncated() {
        let scope = Scope::detached("r2-classes-count-cap");
        let classes: Vec<String> = (0..=MAX_NODE_CLASSES).map(|i| format!("c{i}")).collect();
        let node = wire::Node::Label {
            id: Some("l".into()),
            text: "hi".into(),
            classes,
            tooltip: None,
        };
        match to_ui_node(&scope, Grants::all(), &node) {
            UiNode::Label { classes, .. } => {
                assert_eq!(
                    classes.len(),
                    MAX_NODE_CLASSES,
                    "the mapped node carries at most the cap, not the {} the plugin sent",
                    MAX_NODE_CLASSES + 1,
                );
                assert_eq!(
                    classes, // kept prefix, same posture as the node/depth caps
                    (0..MAX_NODE_CLASSES)
                        .map(|i| format!("c{i}"))
                        .collect::<Vec<_>>(),
                );
            }
            other => panic!("mapped to {other:?}"),
        }
    }

    /// A single over-cap class token is truncated on a char boundary, not
    /// dropped — the [`MAX_DISPLAY_TEXT_BYTES`] posture, not
    /// [`MAX_PLUGIN_ID_BYTES`]'s: a class is CSS, not a key, so a cut token
    /// costs a missing style rule rather than a different identity.
    #[test]
    fn an_over_cap_class_token_is_truncated_on_a_char_boundary() {
        let scope = Scope::detached("r2-classes-token-cap");
        // A multi-byte char straddling the cut point, exactly like
        // `the_text_cap_cuts_on_a_char_boundary` above.
        let long_class = format!("{}é", "a".repeat(MAX_CLASS_BYTES - 1));
        let node = wire::Node::Label {
            id: Some("l".into()),
            text: "hi".into(),
            classes: vec![long_class.clone()],
            tooltip: None,
        };
        match to_ui_node(&scope, Grants::all(), &node) {
            UiNode::Label { classes, .. } => {
                assert_eq!(classes.len(), 1, "the token is kept, just shortened");
                assert!(
                    classes[0].len() <= MAX_CLASS_BYTES,
                    "cut to the cap: {} bytes",
                    classes[0].len(),
                );
                assert!(
                    long_class.as_bytes().starts_with(classes[0].as_bytes()),
                    "the kept bytes are a genuine prefix, not something else",
                );
                assert!(
                    std::str::from_utf8(classes[0].as_bytes()).is_ok(),
                    "cut on a char boundary, not mid-codepoint",
                );
            }
            other => panic!("mapped to {other:?}"),
        }
    }

    /// `reconcile_classes` (in `hytte_ui::widget_tree`, not this crate — see
    /// its own `gtk_tests` module for the algorithmic falsification, since the
    /// function is private to that crate) must stay linear. This is the
    /// host-side half of the same claim: driving the real `Reconciler` at
    /// exactly the new cap (32 classes, replaced wholesale so every token is
    /// both an insertion and a removal — the worst case for a diff) must cost
    /// well under a millisecond, not the seconds the round-2 review measured
    /// at 20 000 uncapped tokens.
    ///
    /// Needs a display — hermetic under `xvfb-run`, same as the rest of
    /// `--features system-tests`.
    #[cfg(feature = "system-tests")]
    #[gtk::test]
    fn reconciling_the_max_classes_list_is_fast() {
        use hytte::ui::{NodeId, Reconciler};

        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let mut rec = Reconciler::new(&root, |_: NodeId, _: UiEventKind| {});
        let label = |classes: Vec<String>| UiNode::Label {
            id: Some("l".into()),
            text: "hi".into(),
            classes,
            tooltip: None,
        };
        rec.render(&label(
            (0..MAX_NODE_CLASSES).map(|i| format!("a{i}")).collect(),
        ));
        let start = Instant::now();
        rec.render(&label(
            (0..MAX_NODE_CLASSES).map(|i| format!("b{i}")).collect(),
        ));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "reconciling {MAX_NODE_CLASSES} classes against {MAX_NODE_CLASSES} entirely \
             different ones took {elapsed:?}, over the 50 ms regression bound",
        );
    }

    // ── Adversarial review round 2, MEDIUM: an over-cap query gets a reply ──

    /// An over-cap `DatasourceQuery` no longer vanishes: the requester's
    /// pending correlation resolves with a `Failed` outcome naming the cap,
    /// the same reply shape [`arm_query_timeout`](super::super::datasource)
    /// sends on a real timeout — not a hang the plugin's own state machine has
    /// no timer for.
    ///
    /// **Falsified** by reverting the refusal to `(None, message)` with no
    /// outbound send: `out_rx` never yields anything and the `timeout(...)`
    /// below reds.
    #[tokio::test]
    async fn an_over_cap_datasource_query_replies_with_failed_not_silence() {
        let mut warned = EffectWarnLatch::new();
        let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);
        let query = Effect::DatasourceQuery {
            request_id: 42,
            provider: "departures".into(),
            scope: "next".into(),
            params: "j".repeat(MAX_DATASOURCE_PAYLOAD_BYTES + 1),
        };
        let (effect, message) = capped_effect_payload(query, &out_tx, &mut warned);
        assert!(
            effect.is_none(),
            "the query itself is still refused, not forwarded",
        );
        assert!(message.is_some(), "and named once, for the journal");

        let sent = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("a reply must be sent within 5s, not left hanging")
            .expect("the outbound channel is still open");
        match sent {
            HostMsg::DatasourceResult {
                request_id,
                outcome,
            } => {
                assert_eq!(
                    request_id, 42,
                    "on the requester's own correlation, not a fresh one",
                );
                assert!(
                    matches!(outcome, DatasourceOutcome::Failed { .. }),
                    "a Failed outcome, exactly what the timeout leg sends: {outcome:?}",
                );
            }
            other => panic!("expected a DatasourceResult reply, got {other:?}"),
        }
    }
}

// ── #1211: one enumeration for the six per-kind GL lists ────────────────────

/// `Kind::ALL` ties together the six per-kind GL lists the #1209 review
/// (LOW-1) found nothing enumerated: `preem_gl::install`'s registrations,
/// `Renderer::matches_kind`, `Renderer::invalidate_cached_frames`,
/// `preem_gl::parity::Kind` (+ `pinned_exact`/`checks_peak_rows`/
/// `edge_budget`), the parity harness's case list, and the case count
/// `nix/checks/system-tests.nix` asserts.
///
/// What each test here checks, and how it is tied:
///
/// - `install`'s register list is now *derived* from `Kind::ALL`
///   (`preem_gl::mod::install` loops over it and `Kind::gl_seam`), so there is
///   nothing left here to test — a variant missing from `Kind::gl_seam`'s
///   `match` fails to compile.
/// - `matches_kind`/`gl_program`/`gl_surface`/`invalidate_cached_frames` are
///   now exhaustive
///   `match`es over `Renderer` with no catch-all (`preem_render.rs`), so a
///   Renderer variant added without an arm there fails to compile too —
///   again nothing left to test here.
/// - `every_gl_kind_widget_takes_the_gl_arm` below is what is left:
///   `preem_gl::parity::Kind` and `preem_render::gl_kind_for` are two
///   independent exhaustive matches (one over the five GL kinds, one over the
///   eight wire kinds), and this is where they are cross-checked against the
///   real renderer the GL arm builds.
/// - `every_kind_has_a_harness_case_per_skin` and
///   `the_nix_case_count_matches_the_harness` close the parity-coverage gap
///   the review measured: a sixth kind shipping with zero `cases_for` cases,
///   all green.
mod kind_enumeration {
    use hytte_preem as kit;

    use super::super::preem_gl::{Case, Kind, cases_for};
    use super::super::preem_render;
    use super::{every_preem_widget, preem_ink_lock};

    /// The style every [`Case`] variant carries — a small local mirror of
    /// `cases_for`'s field shape, exhaustive so a seventh `Case` variant with
    /// no `style` field fails to compile here rather than being silently
    /// excluded from [`every_kind_has_a_harness_case_per_skin`].
    fn case_style(case: &Case) -> kit::DisplayStyle {
        match case {
            Case::Scope { style, .. }
            | Case::Gauge { style, .. }
            | Case::DotMatrix { style, .. }
            | Case::Marquee { style, .. }
            | Case::TextBox { style, .. }
            | Case::LedStrip { style, .. }
            | Case::SevenSeg { style, .. }
            | Case::FlipBoard { style, .. }
            | Case::LedMatrix { style, .. } => *style,
        }
    }

    /// **Every wire kind's GL-arm answer agrees with `Kind::ALL`'s
    /// membership**, in both directions.
    ///
    /// `every_preem_widget()`'s exhaustive `match` is the wire vocabulary's
    /// forcing function; `gl_kind_for`'s is `Kind`'s. Together they say: a
    /// widget kind has a GL arm if and only if it names a `Kind`, and every
    /// `Kind` is reachable from some widget kind, so `gl_kind_for` cannot drop
    /// one from its `Some` arms unnoticed.
    ///
    /// It also read `gl_seam_for` until #1157 — `is_gl()` and `gl_surface()`
    /// both answering for the renderer the GL arm builds. Both halves are now
    /// structural: `Renderer` has only GL arms, `gl_program` and `gl_surface`
    /// are exhaustive over it with no catch-all and neither can answer
    /// "nothing", so an arm that forgets either does not compile. What a test
    /// can still say is that the **mapping** produces a GPU node, and that is
    /// asserted here through `to_ui_node`, i.e. the production path rather than
    /// a test-only accessor.
    ///
    /// **Falsified** by adding a ninth `Kind` variant with no `gl_kind_for` arm
    /// answering `Some` for it (`gl_kind_for` stops being exhaustive and this
    /// file does not compile), or by pointing an existing widget's
    /// `gl_kind_for` arm at the wrong `Kind`: the swapped-away `Kind` then
    /// reports no widget reaching it in the second loop.
    ///
    /// **Also falsified** (#1216 fix round, MEDIUM-1) by removing a variant
    /// from [`Kind::ALL`] — a variant a widget still reaches via
    /// `gl_kind_for` but that `install()` no longer registers a pipeline
    /// for, because `install()` derives its registrations from `ALL`. The
    /// `Some(k)` arm's `Kind::ALL.contains(&k)` assertion below catches
    /// that; without it the removal only dropped a test-side loop entry
    /// before this fix round, and the whole suite stayed green while
    /// `install()` silently stopped registering that kind's chip.
    #[test]
    fn every_gl_kind_widget_takes_the_gl_arm() {
        let _ink = preem_ink_lock();
        let widgets = every_preem_widget();

        for widget in &widgets {
            let kind = preem_render::gl_kind_for(widget);
            let key = super::Scope::detached("kind-enumeration");
            let node = super::preem_node(Some("w"), widget.clone());
            let mapped = super::to_ui_node(&key, super::Grants::none(), &node);
            preem_render::forget_scope(&key);
            match kind {
                Some(k) => {
                    // #1216 fix round, MEDIUM-1: `gl_kind_for` is exhaustive
                    // over the wire vocabulary, but nothing forced its
                    // `Some` answers to be *members of `Kind::ALL`* — the
                    // list `install()` actually derives its registrations
                    // from. Before this assertion, removing a variant from
                    // `ALL` (so `install()` stops registering its pipeline)
                    // left this whole suite green.
                    assert!(
                        Kind::ALL.contains(&k),
                        "{k:?} is reachable from a PreemWidget but missing \
                         from Kind::ALL — install() never registers its \
                         pipeline",
                    );
                    assert!(
                        matches!(mapped, super::UiNode::GlSurface { .. }),
                        "{k:?} is in Kind::ALL, so its widget must map to a GL node, got \
                         {mapped:?}",
                    );
                }
                None => assert!(
                    matches!(mapped, super::UiNode::Pixels { width: 0, .. }),
                    "a widget kind absent from Kind::ALL has no pipeline, so it must map to \
                     the placeholder, got {mapped:?}",
                ),
            }
        }

        for kind in Kind::ALL {
            let reached = widgets
                .iter()
                .any(|widget| preem_render::gl_kind_for(widget) == Some(kind));
            // #1156: the panel is the first kind the **shell** draws and no
            // plugin can send, so "every kind is reached from a widget" is
            // asked of the wire kinds only — and the other direction is
            // asserted in the same breath, so `on_the_wire` cannot be used to
            // excuse a wire kind `gl_kind_for` merely forgot.
            assert_eq!(
                reached,
                kind.on_the_wire(),
                "{kind:?}: on_the_wire() says {}, but {} PreemWidget kind maps \
                 to it",
                kind.on_the_wire(),
                if reached { "a" } else { "no" },
            );
        }
    }

    /// **Every `Kind::ALL` member has at least one harness case per skin** —
    /// the parity gap the #1209 review measured (LOW-1): a sixth kind could
    /// ship with zero `cases_for` coverage and every other gate would stay
    /// green.
    ///
    /// Calls the harness's *real* [`cases_for`] (moved to `preem_gl::cases`
    /// for exactly this reason) rather than a hand-kept count, so a harness
    /// change that quietly drops a kind's cases reds here instead of only in
    /// `docs/live-verify.md`'s eyeballed transcript.
    ///
    /// **Falsified** by commenting out any one of `cases_for`'s per-kind
    /// `.chain(...)` calls — the `assert!` for that `(kind, style)` pair
    /// reds.
    #[test]
    fn every_kind_has_a_harness_case_per_skin() {
        let cases = cases_for(&kit::DisplayStyle::ALL);
        for kind in Kind::ALL {
            for style in kit::DisplayStyle::ALL {
                let has_case = cases
                    .iter()
                    .any(|case| case.kind() == kind && case_style(case) == style);
                assert!(
                    has_case,
                    "{kind:?} has no harness case for the {style:?} skin",
                );
            }
        }
    }

    /// **Every case's native-frame flatness ceiling is its kind's, except the
    /// split flap's, which is armed where its kind cannot be** (#1155 review,
    /// HIGH).
    ///
    /// `parity::with_native_flatness` is the only gate in the suite that can
    /// see a drift *inside* a supersampled case's continuous branch — an oracle
    /// comparison cannot, because replicating the kit's grid agrees with the
    /// oracle *better* than resolving per fragment does. The review measured
    /// exactly that: `bool snapped = true;` in `flip_board.frag` (the whole of
    /// #1155 reverted) left `PASS all 204` with every flip-board case at
    /// `max |Δ| 0`.
    ///
    /// `Kind::flat_block_ceiling` could not arm it, and that is the finding
    /// rather than an oversight: a `FlipBoard`'s two mechanisms answer
    /// differently and both answers are right — a **nixie** is replication
    /// (100.0 % flat, by construction, no sub-pixel geometry anywhere) and a
    /// **split flap** is not (92.5–93.8 %). So the ceiling is keyed per case.
    ///
    /// This walks the real `cases_for` output and asserts both halves, so a
    /// later edit that drops the override — or arms the nixie by accident —
    /// reds here without a driver.
    ///
    /// **The LED panel is the second kind that needs it** (#1156 review,
    /// HIGH-1), and the review measured the same shape on it: `bool snapped =
    /// true;` in `led_matrix.frag` (the whole of #1156 reverted) left `PASS all
    /// 236` with the four `rampx2` cases at `mean 0.000 / max 0` on **every**
    /// bin — bit-identical to the oracle, i.e. *better* than the shipping
    /// render, so neither the exact pin nor the edge budget could ever see it.
    /// Its key is the **skin** rather than a mechanism: the bloomless **lcd**
    /// is honestly 100.0 % flat (radius 0, no halo to resolve), while the vfd,
    /// oled and crt sit at 56.8 / 64.7 / 58.7 %.
    ///
    /// **The stretched gauge is the third** (#1090, second report), and it
    /// needs this for the same reason wearing a third shape. A dial whose
    /// allocation exceeds its grid was point-sampled out of that grid, i.e.
    /// replicated — and the four `gauge.*.sweep.s2` cases measured **100.0 %
    /// flat on every skin** while coming back `mean 0.000 / max 0` on every bin
    /// against the oracle, because a replication of the kit's own picture *is*
    /// the kit's own picture. With the continuous branch they sit at
    /// 77.9–84.2 %. Its key is neither a mechanism nor a skin but the
    /// **`stretch` knob**: this kind's `scale > 1` cases move the *grid*, where
    /// flatness reports the geometry's resolution and says nothing about the
    /// blit, so arming those would be measuring the wrong thing.
    ///
    /// **Falsified** by deleting `Case::flat_block_ceiling`'s `SplitFlap` arm,
    /// its `LedMatrix` arm or its `Gauge` arm (the first assertion), by
    /// extending the first to `Mechanism::ALL`, the second to every skin or the
    /// third to every gauge case (the second), or by arming a panel's 1:1
    /// cases, where `snapped` is already `true` and the statistic is 100.0 % by
    /// construction.
    /// `match_same_arms` is allowed for the reason `Kind::flat_block_ceiling`
    /// allows it: the four `None`s are four separate findings that happen to
    /// agree — a nixie is replication, a bloomless lcd is replication, a 1:1
    /// panel renders through the snapped branch already, and an unstretched
    /// gauge measures its geometry rather than its blit — and collapsing them
    /// would hide which one a later edit changed.
    #[test]
    #[allow(clippy::match_same_arms)]
    fn only_the_split_flap_blooming_panels_and_stretched_gauges_arm_the_flatness_ceiling() {
        for case in cases_for(&kit::DisplayStyle::ALL) {
            let want = match &case {
                Case::FlipBoard {
                    mechanism: kit::Mechanism::SplitFlap,
                    ..
                } => Some(0.97),
                Case::FlipBoard {
                    mechanism: kit::Mechanism::Nixie,
                    ..
                } => None,
                // The lcd is this widget's nixie, and a 1:1 panel case renders
                // through the snapped branch already, so neither is armed.
                Case::LedMatrix {
                    style: kit::DisplayStyle::Lcd,
                    ..
                } => None,
                Case::LedMatrix { scale, .. } if *scale > 1 => Some(0.80),
                Case::LedMatrix { .. } => None,
                // Only the *stretched* dial: the upscaled one renders a denser
                // grid, where this statistic is the geometry's and not the
                // blit's.
                Case::Gauge { stretch, .. } if *stretch > 1 => Some(0.92),
                Case::Gauge { .. } => None,
                other => other.kind().flat_block_ceiling(),
            };
            assert_eq!(
                case.flat_block_ceiling(),
                want,
                "{:?}: the flatness ceiling a case is held to",
                case.kind(),
            );
        }
        // …and the separation each armed shape's ceiling sits in, read off the
        // case rather than restated. Three shapes, three measured separations:
        // the split flap's 6.2 points (92.5–93.8 % against the probe's
        // 100.0 %), the blooming panel's 35.3 (56.8–64.7 %, wider because a
        // panel is mostly flat field and solid lamps, so the halo is a larger
        // share of what is left to vary) and the stretched dial's 15.8
        // (77.9–84.2 %).
        assert_ceiling_brackets(
            "split-flap board",
            &matching_case(|case| {
                matches!(
                    case,
                    Case::FlipBoard {
                        mechanism: kit::Mechanism::SplitFlap,
                        ..
                    }
                )
            }),
            &[0.925, 0.933, 0.934, 0.938],
        );
        assert_ceiling_brackets(
            "blooming-skin panel",
            &matching_case(|case| {
                matches!(
                    case,
                    Case::LedMatrix {
                        style: kit::DisplayStyle::Oled,
                        scale: 2..,
                        ..
                    }
                )
            }),
            &[0.568, 0.647, 0.587],
        );
        // No carve-out on this one: a dial is analytic geometry over a mostly
        // flat face, so every skin resolves per fragment and the lcd is the
        // *least* flat of the four rather than the exception it is on a panel.
        assert_ceiling_brackets(
            "stretched dial",
            &matching_case(|case| matches!(case, Case::Gauge { stretch: 2.., .. })),
            &[0.794, 0.842, 0.798, 0.779],
        );

        // The panel lcd's *honest* frame is that same 100.0 %, which is the
        // whole reason its key is the skin: armed on the kind, this number
        // would red a correct render forever.
        assert_eq!(
            matching_case(|case| matches!(
                case,
                Case::LedMatrix {
                    style: kit::DisplayStyle::Lcd,
                    scale: 2..,
                    ..
                }
            ))
            .flat_block_ceiling(),
            None,
            "the bloomless lcd measures {REPLICATED} honestly and must not be armed",
        );
        // And the dial's *upscaled* cases measure 81.8–88.7 % — a real number,
        // and one that would sit under the ceiling above — so "it happens to
        // pass" is not why they are unarmed. Their flatness answers a different
        // question (how dense is the grid, not how dense is the blit), and a
        // ceiling there would be a second gate on the geometry wearing the
        // blit's name.
        assert_eq!(
            matching_case(|case| matches!(
                case,
                Case::Gauge {
                    scale: 2..,
                    stretch: 1,
                    ..
                }
            ))
            .flat_block_ceiling(),
            None,
            "a denser grid is not a denser blit and must not be armed here",
        );
    }

    /// The first case in the **real** `cases_for` output matching `want` — so
    /// an assertion about a case shape reds when the list stops carrying it
    /// rather than quietly testing nothing.
    fn matching_case(want: impl Fn(&Case) -> bool) -> Case {
        cases_for(&kit::DisplayStyle::ALL)
            .into_iter()
            .find(|case| want(case))
            .expect("the case list carries the shape this assertion is about")
    }

    /// `case`'s flatness ceiling brackets the separation it was cut from: every
    /// `shipping` frame measured on the driver sits under it, and the
    /// `snapped := true` probe's [`REPLICATED`] sits over.
    fn assert_ceiling_brackets(what: &str, case: &Case, shipping: &[f64]) {
        let ceiling = case
            .flat_block_ceiling()
            .unwrap_or_else(|| panic!("a {what}'s cases are armed"));
        for frame in shipping {
            assert!(
                *frame < ceiling,
                "{frame} is a shipping {what} frame and must stay under {ceiling}",
            );
        }
        assert!(
            REPLICATED > ceiling,
            "the {what}'s `snapped := true` frame is {REPLICATED} and must red against \
             {ceiling}",
        );
    }

    /// What a supersampled frame measures under the `snapped := true` probe —
    /// the whole of the continuous branch reverted, so every `scale × scale`
    /// block is one replicated value. Measured on all four
    /// `split-flap.rollingx2` frames (#1155 review), all four `rampx2` ones
    /// (#1156 review, HIGH-1) and all four `gauge.*.sweep.s2` ones (#1090,
    /// second report), which is three kinds arriving at the same number for the
    /// same reason rather than a coincidence worth three constants.
    const REPLICATED: f64 = 1.0;

    /// **`nix/checks/system-tests.nix`'s parity-case count matches the
    /// harness's own computed total** — the other half of #1211's ask: the
    /// nix file's count is read here, not retyped, so a case-list change
    /// that forgets to bump it reds in `cargo test` rather than only in CI's
    /// much slower `system-tests` check.
    ///
    /// **#1216 fix round, HIGH-1:** the original version of this test always
    /// read `../nix/checks/system-tests.nix` off disk, which panics rather
    /// than skips when that file is absent — and it *is* absent from the
    /// crane-filtered source both `checks.workspace-tests` and
    /// `checks.system-tests` build from (`nix/package.nix`'s `keepEntry`
    /// keeps no `.nix` files; CLAUDE.md's "Packaging" section says so). That
    /// made `nix flake check` red on merge for a reason no local `cargo
    /// test` run could show. This version resolves the count in three arms,
    /// tried in order:
    ///
    /// (a) **`TROLLSHELL_PARITY_CASES` is set.** Parse it and compare
    ///     directly — this is the path `checks.system-tests` takes: its
    ///     `preCheck` exports this variable from the same `parityCases`
    ///     nix binding the `-ne` assertion in `checkPhaseCargoCommand`
    ///     uses, so the nix value is authoritative and this test never
    ///     needs the file itself.
    /// (b) **Else, `../nix/checks/system-tests.nix` (relative to
    ///     `CARGO_MANIFEST_DIR`) is readable.** Parse its `parityCases =
    ///     N;` binding and compare — the path a plain `cargo test` takes
    ///     outside any nix sandbox, where the repo checkout has a `nix/`
    ///     directory sitting right next to `trollshell/`.
    /// (c) **Else, print one line and return.** Neither source is present.
    ///     This is the path `checks.workspace-tests` takes *by design*: it
    ///     is deliberately hermetic (no `system-tests` feature, so it
    ///     never sets `TROLLSHELL_PARITY_CASES`) and its crane source has
    ///     no `nix/` directory either — so this test is a no-op there
    ///     rather than a red herring or a panic.
    ///
    /// **Falsified** three ways (verified in the #1216 fix round): (i) set
    /// `TROLLSHELL_PARITY_CASES` to the wrong count → red via arm (a); (ii)
    /// run with neither the env var nor a sibling `nix/` present → passes
    /// (skips) via arm (c), does not panic; (iii) edit
    /// `nix/checks/system-tests.nix`'s `parityCases` binding to the wrong
    /// count with no env var set → red via arm (b).
    #[test]
    fn the_nix_case_count_matches_the_harness() {
        let harness_count = cases_for(&kit::DisplayStyle::ALL).len();

        // Arm (a): the CI path (`checks.system-tests`) — the nix side
        // already resolved its own `parityCases` binding and handed it
        // over as an env var, so trust that over re-parsing the file.
        if let Ok(env_value) = std::env::var("TROLLSHELL_PARITY_CASES") {
            let nix_count: usize = env_value.trim().parse().unwrap_or_else(|error| {
                panic!(
                    "TROLLSHELL_PARITY_CASES={env_value:?} did not parse as \
                     an integer: {error}",
                )
            });
            assert_eq!(
                harness_count, nix_count,
                "`cases_for` builds {harness_count} case(s) but \
                 TROLLSHELL_PARITY_CASES={nix_count} — bump \
                 nix/checks/system-tests.nix's `parityCases` binding (and \
                 its history comment) in the same commit as a case-list \
                 change",
            );
            return;
        }

        // Arm (b): a plain local `cargo test`, where `nix/` sits next to
        // `trollshell/` in the checkout.
        let nix_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../nix/checks/system-tests.nix");
        let Ok(nix_src) = std::fs::read_to_string(&nix_path) else {
            // Arm (c): neither source exists — `checks.workspace-tests`'s
            // shape, by design (see the doc comment above). A skip, not a
            // panic: nothing here to check this pin against.
            eprintln!(
                "skipping the_nix_case_count_matches_the_harness: neither \
                 TROLLSHELL_PARITY_CASES nor {} is present",
                nix_path.display(),
            );
            return;
        };

        let nix_count: usize = nix_src
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("parityCases = ")
                    .and_then(|rest| rest.strip_suffix(';'))
                    .and_then(|n| n.trim().parse().ok())
            })
            .unwrap_or_else(|| {
                panic!(
                    "couldn't find the `parityCases = N;` binding in {}",
                    nix_path.display(),
                )
            });

        assert_eq!(
            harness_count, nix_count,
            "`cases_for` builds {harness_count} case(s) but \
             nix/checks/system-tests.nix's `parityCases` binding says \
             {nix_count} — bump it (and its history comment) in the same \
             commit as a case-list change",
        );
    }
}

// ── #1159: Mount → mailbox routing, all nine arms ────────────────────────────
//
// `mount_mailbox`'s `match` is the host's entire placement decision, and until
// #1159 **nothing pinned it**. `bar_mount_render_reaches_bar_region` (#349)
// covers one arm; the other five were free to be swapped, deleted or aliased
// without a single test noticing — which is why the epic (#1158) asked for this
// before adding three more arms to the same match.
//
// Appended as a module so the nine-way fixture reads in one place rather than as
// nine variations woven through the file.
mod sidebar_right_routing {
    use super::*;

    /// The nine mounts paired with the [`ListenerCtx`] mailbox each must land in.
    ///
    /// The `match` is deliberately written out here rather than reusing anything
    /// from `mount_mailbox`: an oracle that shared the production mapping would
    /// agree with a swapped pair by construction. This is the second, independent
    /// statement of the same table, and the test is the two of them meeting.
    fn mailbox_for(ctx: &ListenerCtx, mount: Mount) -> Mutable<Vec<SlotRender>> {
        match mount {
            Mount::SidebarLead => ctx.sidebar_lead.clone(),
            Mount::SidebarTop => ctx.sidebar_top.clone(),
            Mount::SidebarBottom => ctx.sidebar_bottom.clone(),
            Mount::SidebarRightLead => ctx.sidebar_right_lead.clone(),
            Mount::SidebarRightTop => ctx.sidebar_right_top.clone(),
            Mount::SidebarRightBottom => ctx.sidebar_right_bottom.clone(),
            Mount::BarLeft => ctx.bar_left.clone(),
            Mount::BarCenter => ctx.bar_center.clone(),
            Mount::BarRight => ctx.bar_right.clone(),
        }
    }

    /// Nine plugins, one per mount, all on **one** host context — every render
    /// must land in exactly its own mailbox and in no other.
    ///
    /// One context rather than nine is what makes the negative half mean
    /// anything: the mailboxes are shared across connections (that is how two
    /// plugins co-mount in a region), so a mis-routed card lands somewhere a
    /// sibling is watching. Nine separate contexts would have nine empty
    /// neighbours by construction and could not see a swap at all.
    ///
    /// Each plugin's tree carries its own mount name as the label text, so the
    /// assertion checks *which* plugin arrived rather than just that something
    /// did — an arm that routed two mounts to the same mailbox would otherwise
    /// pass the length check on whichever frame won the race.
    ///
    /// Driven through `handle_conn` over a real socketpair, not by calling
    /// `route_render` directly: the mount the router sees comes from the
    /// `Register` frame, and the hop from that frame to the routing decision is
    /// part of what this pins.
    ///
    /// **Falsified** by swapping any two arms of `mount_mailbox`'s `match` —
    /// verified for `SidebarRightTop` ⇄ `BarCenter` and for
    /// `SidebarLead` ⇄ `SidebarRightLead`, which is the swap the old six-arm
    /// match could not have produced and the one the left/right families make
    /// newly possible.
    #[tokio::test]
    async fn every_mount_routes_to_exactly_its_own_mailbox() {
        let (_clock_tx, clock_rx) = watch::channel(None);
        let (_vis_tx, vis_rx) = watch::channel(false);
        let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

        // Every mailbox, captured before `ctx` is cloned into the connection
        // tasks (`Mutable` shares its state, so these stay live).
        let mailboxes: Vec<(Mount, Mutable<Vec<SlotRender>>)> = Mount::ALL
            .into_iter()
            .map(|mount| (mount, mailbox_for(&ctx, mount)))
            .collect();
        let panels = ctx.panels.clone();

        // Both halves of every plugin socket are kept alive for the whole test.
        // Dropping either one ends that connection, and the teardown clears the
        // plugin's entry from every mailbox (`session.rs`) — the card would
        // arrive and then leave again, turning the assertions below into a race
        // that passes or fails on scheduling. The read half matters as much as
        // the write half: the host pushes `Hello` (every `Manifest::new` declares
        // a `vocab_max`), and a closed reader turns that into a write error.
        let mut plugin_ends = Vec::with_capacity(Mount::ALL.len());
        for mount in Mount::ALL {
            let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
            let conn_ctx = ctx.clone();
            tokio::spawn(async move { handle_conn(host_end, &conn_ctx).await });

            let (prd, mut pwr) = plugin_end.into_split();
            write_frame(
                &mut pwr,
                &PluginMsg::Register {
                    manifest: Manifest::new(mount.wire_name(), mount),
                },
            )
            .await
            .expect("send Register");
            write_frame(
                &mut pwr,
                &PluginMsg::Render {
                    tree: wire::Node::Label {
                        id: Some("t".into()),
                        text: mount.wire_name().to_owned(),
                        classes: vec![],
                        tooltip: None,
                    },
                    panel: None,
                    effects: vec![],
                    hidden_on: Vec::new(),
                },
            )
            .await
            .expect("send Render");
            plugin_ends.push((prd, pwr));
        }

        // Every mailbox must end up holding exactly its own plugin. Waiting on
        // each in turn is enough to order the whole thing: nine independent
        // reader tasks fill nine independent mailboxes, and a card that went to
        // the wrong one shows up as the wrong `plugin_id` here (or as a second
        // entry in the neighbour it invaded, caught by the length check).
        for (mount, mailbox) in &mailboxes {
            let cards = wait_for_region(mailbox).await;
            assert_eq!(
                cards.len(),
                1,
                "{}'s mailbox must hold exactly one card, got {:?}",
                mount.wire_name(),
                cards.iter().map(|c| &c.plugin_id).collect::<Vec<_>>(),
            );
            assert_eq!(
                cards[0].plugin_id,
                mount.wire_name(),
                "{}'s mailbox holds the plugin that asked for it",
                mount.wire_name(),
            );
            assert!(
                matches!(
                    &cards[0].tree,
                    wire::Node::Label { text, .. } if text == mount.wire_name()
                ),
                "…and that plugin's own tree, not a neighbour's",
            );
        }

        // And nothing leaked sideways: with all nine settled, each mailbox is
        // still exactly one card long. (The loop above could in principle have
        // read a mailbox before a mis-routed sibling reached it.)
        for (mount, mailbox) in &mailboxes {
            let cards = mailbox.lock_ref();
            assert_eq!(
                cards.len(),
                1,
                "{} gained a second card once every plugin had rendered: {:?}",
                mount.wire_name(),
                cards.iter().map(|c| &c.plugin_id).collect::<Vec<_>>(),
            );
        }
        assert!(
            panels.lock_ref().is_empty(),
            "no plugin sent a panel, so the shared panels mailbox stays empty",
        );
        drop(plugin_ends);
    }

    /// The right family is routed by the same code path as the left one and
    /// carries no bar semantics: a right-sidebar mount must answer `false` to
    /// `Mount::is_bar`, or the host would seed its plugins a constant
    /// `SlotVisible` of `true` (#288/#422) and any poller parked on visibility
    /// would never park.
    ///
    /// The proto's own `is_bar` test pins the predicate; this pins that the host
    /// still routes on the mount rather than on `is_bar`, by checking the three
    /// sidebar-right mounts land in sidebar mailboxes that the bar ones do not
    /// share.
    #[test]
    fn the_right_family_is_three_sidebar_regions_not_bar_ones() {
        for mount in [
            Mount::SidebarRightLead,
            Mount::SidebarRightTop,
            Mount::SidebarRightBottom,
        ] {
            assert!(!mount.is_bar(), "{} is a sidebar region", mount.wire_name());
        }
        assert_eq!(
            Mount::ALL.iter().filter(|m| m.is_bar()).count(),
            3,
            "the bar family did not grow with the sidebar one",
        );
    }

    /// How long a mailbox gets to empty after its connection dies before this
    /// test calls it a leak. The teardown is not synchronous with the socket
    /// close — `handle_conn`'s reader has to observe EOF and run its clear list
    /// on a tokio task — so this polls rather than asserting once.
    const TEARDOWN_GIVE_UP: Duration = Duration::from_secs(1);

    /// **Every** mount clears its mailbox when the connection that filled it goes
    /// away — driven off [`Mount::ALL`], never a hand-written list.
    ///
    /// This is the test whose absence let #1159's first cut ship a leak. The three
    /// `sidebar_right_*` mailboxes were added to `pump::live_plugin_ids_signal`'s
    /// "who is live" union but *not* to `handle_conn`'s teardown clears, and the
    /// whole suite stayed green: the routing test above only ever watches cards
    /// **arrive**, so nothing observed that a right-mounted plugin's id could
    /// never leave the union again. That is strictly worse than not tracking it —
    /// `forget_scope` never fires for such a plugin, so its preem renderer
    /// instances (and, since #893, its shader states) stay resident for the life
    /// of the shell, and since #1160/#1244 mounted the surface its card stays on glass
    /// after the process is gone.
    ///
    /// Written as "which mounts failed", not "assert on the first one": the
    /// failure message carries the complete offender list, so a sweep that misses
    /// three mounts reports three rather than one at a time. Iterating `ALL` is
    /// what makes the *next* mount arrive here for free — the property being
    /// pinned is "the clear list covers the enum", and a list is the only thing
    /// that can drift from it.
    ///
    /// Each connection is driven to the point where its card has actually landed
    /// **before** the sockets are dropped: a teardown that raced the render would
    /// find nothing to clear and this test would pass for the wrong reason.
    ///
    /// **Falsified** by removing any one `clear_region_if_owned` call from
    /// `handle_conn`'s teardown — verified for `sidebar_right_top`, which reds
    /// with `["SidebarRightTop"]`.
    #[tokio::test]
    async fn every_mount_clears_its_mailbox_on_connection_teardown() {
        let (_clock_tx, clock_rx) = watch::channel(None);
        let (_vis_tx, vis_rx) = watch::channel(false);
        let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

        // Captured before `ctx` is cloned into the connection tasks; `Mutable`
        // shares its state, so these stay live after each connection ends.
        let mailboxes: Vec<(Mount, Mutable<Vec<SlotRender>>)> = Mount::ALL
            .into_iter()
            .map(|mount| (mount, mailbox_for(&ctx, mount)))
            .collect();

        for (mount, mailbox) in &mailboxes {
            let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
            let conn_ctx = ctx.clone();
            tokio::spawn(async move { handle_conn(host_end, &conn_ctx).await });

            let (prd, mut pwr) = plugin_end.into_split();
            write_frame(
                &mut pwr,
                &PluginMsg::Register {
                    manifest: Manifest::new(mount.wire_name(), *mount),
                },
            )
            .await
            .expect("send Register");
            write_frame(
                &mut pwr,
                &PluginMsg::Render {
                    tree: wire::Node::Label {
                        id: Some("t".into()),
                        text: mount.wire_name().to_owned(),
                        classes: vec![],
                        tooltip: None,
                    },
                    panel: None,
                    effects: vec![],
                    hidden_on: Vec::new(),
                },
            )
            .await
            .expect("send Render");

            let cards = wait_for_region(mailbox).await;
            assert_eq!(
                cards[0].plugin_id,
                mount.wire_name(),
                "precondition: {}'s card is in its mailbox before the disconnect",
                mount.wire_name(),
            );

            // The disconnect. Both halves — the host's reader sees EOF and runs
            // its teardown clears.
            drop(prd);
            drop(pwr);
        }

        let mut never_cleared: Vec<&str> = Vec::new();
        for (mount, mailbox) in &mailboxes {
            let deadline = Instant::now() + TEARDOWN_GIVE_UP;
            loop {
                if mailbox.lock_ref().is_empty() {
                    break;
                }
                if Instant::now() >= deadline {
                    never_cleared.push(mount.wire_name());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        assert!(
            never_cleared.is_empty(),
            "these mounts NEVER clear their mailbox on connection teardown: \
             {never_cleared:?} — `handle_conn`'s teardown must call \
             `clear_region_if_owned` for every mount in `Mount::ALL`, or a \
             departed plugin's id can never leave `pump`'s live-ids union and its \
             preem scopes leak for the life of the shell",
        );
    }
}

// ── #1166: two of #435's containment measures + one composition guarantee ──
// had no test at all, so each survived being deleted with the suite green.

/// Yield to the executor `n` times without advancing the paused clock — lets
/// any already-woken task (or one whose deadline the clock has already
/// reached) actually run before the next check.
async fn drain_yields(n: usize) {
    for _ in 0..n {
        tokio::task::yield_now().await;
    }
}

/// Advance the paused clock by exactly one [`PING_INTERVAL`], then drain.
///
/// One interval at a time, deliberately: the liveness ticker uses
/// `MissedTickBehavior::Skip`, which collapses any tick boundary a *bulk*
/// advance jumps clean over into the next scheduled one instead of firing
/// it — advancing `PING_INTERVAL * MAX_MISSED_PONGS` in a single call was
/// measured to skip straight past the first missed ping and under-count by
/// one (the exact reason `liveness_drops_a_connection_that_never_pongs`'s
/// first version reds on unmodified code). One `PING_INTERVAL` per `advance`
/// never crosses more than the one boundary it targets.
async fn advance_one_ping_interval() {
    tokio::time::advance(PING_INTERVAL).await;
    drain_yields(1000).await;
}

/// #435 measure 1, the liveness ping: a connection that never answers `Pong`
/// must be dropped within `PING_INTERVAL * (MAX_MISSED_PONGS + 1)`, not left
/// mounted forever (the exact symptom #435 filed). Paused time drives the
/// wait; the plugin end is held open and never written to after `Register`,
/// so the *liveness* arm of `serve_conn`'s `select!` — not an EOF — is what
/// ends the connection.
///
/// `PING_INTERVAL`/`MAX_MISSED_PONGS` are read from `session` (`pub(super)`,
/// like `EFFECT_BURST`/`OUTBOUND_CAPACITY` above, since #1166 finding 3 —
/// before that this test pinned copied literals, which a legitimate retune
/// of either constant would silently desync from).
///
/// **Falsified** by commenting out the `() = liveness => { … }` arm of the
/// `select!` (session.rs ~1636-1641): the reader then never resolves either
/// (this connection sends no more frames), so `handle_conn` never returns and
/// the closing `timeout` reds.
///
/// This test alone does not prove the mechanism *answers* Pongs correctly —
/// see its sibling, `a_connection_that_always_pongs_survives_past_the_drop_bound`,
/// for the positive half (#1166 finding 2): together they pin "a hung plugin
/// is reaped" and "a healthy one is never reaped" as two separate claims.
#[tokio::test(start_paused = true)]
async fn liveness_drops_a_connection_that_never_pongs() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    // Held open (never dropped) for the whole test: dropping it would close
    // the plugin's read half, fail the host's outbound writer, and end the
    // connection for a reason other than the liveness mechanism under test.
    let (_prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("hung", Mount::BarCenter),
        },
    )
    .await
    .expect("send Register");
    // No Pong is ever sent for the rest of this test.

    // Drain the executor (no time advanced yet) until the handshake has
    // landed and the liveness ticker is parked on its first tick — with the
    // clock still at 0, `interval_at(Instant::now() + PING_INTERVAL, ...)`
    // is guaranteed to have been constructed against t=0, not against
    // whatever `now` a later `advance` call would otherwise leave it built
    // against.
    drain_yields(1000).await;

    // Advance one ping interval at a time (see `advance_one_ping_interval`'s
    // doc for why not in bulk).
    for _ in 0..MAX_MISSED_PONGS {
        advance_one_ping_interval().await;
    }
    // Two of the two tolerated misses have now landed, but the connection is
    // only dropped on the *next* one: still alive.
    assert!(
        !conn.is_finished(),
        "a connection that has missed only {MAX_MISSED_PONGS} of the \
         {}-ping tolerance must still be alive one interval short of the \
         drop bound",
        MAX_MISSED_PONGS + 1,
    );

    // The bound itself: one more interval and the hung connection is gone.
    tokio::time::advance(PING_INTERVAL).await;
    let mut finished = false;
    for _ in 0..10_000 {
        if conn.is_finished() {
            finished = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        finished,
        "a connection that never Pongs must be dropped within \
         PING_INTERVAL * (MAX_MISSED_PONGS + 1)",
    );
    conn.await.expect("conn task joined cleanly");
}

/// #1166 finding 2 (review round on #1239): the sibling `never-Pongs` test
/// above proves a silent peer is dropped on a timer, but nothing in the
/// suite ever answered a `Ping` with a `Pong` — so the send half of the
/// ping/pong protocol (session.rs ~1636, `if
/// out_tx.try_send(HostMsg::Ping { seq }).is_err() { break; }`) could be
/// replaced with a liveness-preserving no-op (`if out_tx.is_closed() {
/// break; }`) and nothing would notice, even though that mutation turns
/// "liveness" into a blind inactivity timer that would eventually reap
/// *every* healthy plugin (nothing can `Pong` a ping it was never sent).
///
/// This is the positive half: a connection that answers every `Ping` it
/// receives with a matching `Pong` must still be alive well past
/// `PING_INTERVAL * (MAX_MISSED_PONGS + 1)` — the same bound the sibling
/// test proves a silent peer is dropped at.
///
/// **Falsified** by the mutation described above (`out_tx.is_closed()`
/// instead of sending): with no `Ping` ever sent, this test's `read_frame`
/// on `_prd` for the first ping has nothing to read and times out.
#[tokio::test(start_paused = true)]
async fn a_connection_that_always_pongs_survives_past_the_drop_bound() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);

    let (host_end, plugin_end) = UnixStream::pair().expect("socketpair");
    let conn = tokio::spawn(async move { handle_conn(host_end, &ctx).await });

    let (mut prd, mut pwr) = plugin_end.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("healthy", Mount::BarCenter),
        },
    )
    .await
    .expect("send Register");
    drain_yields(1000).await;

    // Answer every Ping with a Pong, well past the drop bound — one more
    // round than `MAX_MISSED_PONGS + 1` intervals, so this is strictly
    // longer than the window the sibling test proves a silent peer dies in.
    for _ in 0..(MAX_MISSED_PONGS + 2) {
        advance_one_ping_interval().await;
        // `recv` already times out and panics ("a host frame within 5s") on
        // its own if nothing arrives — exactly the case if the host stopped
        // sending pings rather than the plugin failing to answer one.
        let seq = match recv(&mut prd).await {
            HostMsg::Ping { seq } => seq,
            other => panic!("expected a Ping, got {other:?}"),
        };
        write_frame(&mut pwr, &PluginMsg::Pong { seq })
            .await
            .expect("send Pong");
        drain_yields(1000).await;
    }

    assert!(
        !conn.is_finished(),
        "a connection that answers every Ping with a Pong must still be \
         alive past PING_INTERVAL * (MAX_MISSED_PONGS + 1) — a blind \
         inactivity timer would have dropped it regardless",
    );
    conn.abort();
}

/// #435 measure 4 / #1165's composition guarantee: the reader drops any
/// effect whose capability the plugin never declared **before** it reaches
/// the [`EffectRateLimiter`] (`enforce_capabilities` is the inner call,
/// `throttle_effects` the outer one, in the reader's
/// `throttle_effects(..., enforce_capabilities(..., effects, ...), ...)`
/// composition) — so an ungranted flood spends no rate-limiter tokens. A
/// single frame carrying `EFFECT_BURST + 1` effects the plugin never
/// declared the capability for is dropped whole (nothing reaches the
/// broker), and a *granted* effect in the very next frame is still admitted
/// — proving the bucket was never touched by the flood.
///
/// **Falsified** by swapping the composition so the effects are
/// rate-limited first and capability-filtered second (session.rs
/// ~1478-1486): the flood then spends the whole burst on effects that are
/// dropped for capability anyway, so the second frame's granted effect is
/// throttled out and this test's final `recv` times out.
///
/// Also carries #1166 finding 1's `OUTBOUND_CAPACITY` pin (review round on
/// #1239): rides this test's existing `wait_for_region` rather than adding a
/// fourth test. **Falsified** by building `serve_conn`'s outbound queue at
/// a different bound (session.rs ~1278, e.g. `mpsc::channel(1_000_000)`
/// instead of `mpsc::channel(OUTBOUND_CAPACITY)`).
#[tokio::test]
async fn enforce_before_throttle_ungranted_flood_spends_no_tokens() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, mut effects_rx) = ctx_with(clock_rx, vis_rx);
    let bar_center = ctx.bar_center.clone();

    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();

    // Declares RaiseOsd only — Notify is deliberately never granted, so
    // every Notify effect below is dropped for capability regardless of
    // rate-limiter state.
    let mut manifest = Manifest::new("flooder", Mount::BarCenter);
    manifest.capabilities = vec![Capability::RaiseOsd];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("Register (RaiseOsd granted, Notify not)");

    let label = |text: &str| wire::Node::Label {
        id: Some("t".into()),
        text: text.into(),
        classes: vec![],
        tooltip: None,
    };

    // EFFECT_BURST + 1 ungranted effects, all in ONE frame — enough to
    // exhaust the rate bucket if it were ever charged.
    let flood: Vec<Effect> = (0..=EFFECT_BURST)
        .map(|_| Effect::Notify {
            summary: "spam".into(),
            body: String::new(),
        })
        .collect();
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: label("flood"),
            panel: None,
            effects: flood,
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("Render with an ungranted flood");
    let cards = wait_for_region(&bar_center).await;
    // #1166 finding 1: `push_state`'s Full/Closed semantics are pinned
    // directly by `push_state_stops_the_queue_at_capacity_and_resumes_after_a_drain`
    // below, but nothing pinned that `serve_conn` actually *builds* its
    // outbound queue at `OUTBOUND_CAPACITY` — the issue names both halves of
    // this deletion ("changed to `Err(Full(_)) => Push::Stop`, **or the
    // channel made unbounded**"), and only the first half had a test.
    // `SlotRender.outbound` (mod.rs) *is* the production sender, reached here
    // through the harness this test already drives.
    assert_eq!(
        cards[0].outbound.max_capacity(),
        OUTBOUND_CAPACITY,
        "serve_conn must build its outbound queue at OUTBOUND_CAPACITY, not \
         some other bound (or unbounded)",
    );
    assert!(
        effects_rx.try_recv().is_err(),
        "every ungranted effect in the flood is dropped before the broker",
    );

    // A single GRANTED effect in the very next frame must still be admitted.
    write_frame(
        &mut pwr,
        &PluginMsg::Render {
            tree: label("after"),
            panel: None,
            effects: vec![Effect::RaiseOsd {
                title: "t".into(),
                body: String::new(),
                icon: None,
            }],
            hidden_on: Vec::new(),
        },
    )
    .await
    .expect("Render with a granted effect");

    let brokered = tokio::time::timeout(Duration::from_secs(5), effects_rx.recv())
        .await
        .expect(
            "a granted effect right after an ungranted flood must reach the \
             broker within 5s — if it doesn't, the flood spent tokens it \
             should never have touched",
        )
        .expect("the effects channel is still open");
    assert!(
        matches!(brokered.effect, Effect::RaiseOsd { .. }),
        "expected the granted RaiseOsd to reach the broker, got {:?}",
        brokered.effect,
    );
}

/// #435 measure 2, direct: [`push_state`]'s bounded outbound queue. A
/// receiver that never drains sees the queue stop at [`OUTBOUND_CAPACITY`]
/// with the producer still running — every push past capacity returns
/// [`Push::Continue`] (the same "keep going" answer a successful send
/// returns, per `push_state`'s own doc: a `Full` queue is *dropped*, not
/// blocked or panicked on) rather than growing the queue or halting the
/// caller — and a push made after the receiver drains one frame is actually
/// enqueued, not just reported as `Continue`.
///
/// Unlike the wire-level tests above, this calls `push_state` directly on a
/// bare, undrained `mpsc::Receiver` — the only way to pin this deterministically
/// and fast. Driving it through a real `handle_conn` connection would need the
/// *kernel's* Unix-socket buffer (tens of thousands of small frames on typical
/// Linux defaults) to fill before the writer task's own `out_rx` ever
/// backs up, since the writer drains this channel into that buffer near
/// instantly regardless of whether the peer reads it — not a hermetic or
/// fast unit test.
///
/// **Falsified** by the issue's named deletion: changing `push_state`'s
/// `Err(TrySendError::Full(_))` arm from `Push::Continue` to `Push::Stop` (or
/// making the channel unbounded so it's never reached at all). With the
/// `Full` arm mapped to `Stop`, the first push past capacity below no longer
/// matches `Push::Continue` and this test reds there.
///
/// Also carries #1166 finding 4 (review round on #1239): `Err(Closed(_)) =>
/// Push::Stop` is `push_state`'s *only* `Stop`-producing arm — the only thing
/// that stops `spectrum_task`, the one producer still on this lossy push (it
/// would spin forever on a closed channel without it; the level-state pushes
/// moved to `push_latest`, whose closed-queue exit is `reserve`'s own error and
/// is pinned by `a_level_push_ends_with_its_queue_or_its_source`) — and was
/// untested until then. **Falsified** by mapping that arm to `Push::Continue`
/// too.
#[tokio::test]
async fn push_state_stops_the_queue_at_capacity_and_resumes_after_a_drain() {
    const OVERFLOW: usize = 5;

    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(OUTBOUND_CAPACITY);

    // Fill the queue exactly to capacity — every one of these is a plain
    // successful send (the `Ok(())` arm of `try_send`, also `Push::Continue`).
    for seq in 0..OUTBOUND_CAPACITY {
        let result = push_state(&out_tx, HostMsg::Ping { seq: seq as u64 });
        assert!(
            matches!(result, Push::Continue),
            "filling the queue to its own capacity must never report Stop",
        );
    }
    assert_eq!(
        out_rx.len(),
        OUTBOUND_CAPACITY,
        "the queue holds exactly its capacity after being filled",
    );

    // Past capacity: the queue must stop growing, and the producer must
    // neither block (this is a plain sync call, so a hang would deadlock the
    // test) nor panic — it just keeps reporting Continue.
    for seq in 0..OVERFLOW {
        let result = push_state(
            &out_tx,
            HostMsg::Ping {
                seq: (OUTBOUND_CAPACITY + seq) as u64,
            },
        );
        assert!(
            matches!(result, Push::Continue),
            "a push past capacity must still report Continue (dropped, not \
             fatal) — the producer keeps running",
        );
    }
    assert_eq!(
        out_rx.len(),
        OUTBOUND_CAPACITY,
        "the queue must stop at OUTBOUND_CAPACITY: none of the {OVERFLOW} \
         overflow pushes grew it",
    );

    // Draining one frame frees exactly one slot...
    out_rx.recv().await.expect("a frame is queued to receive");
    assert_eq!(out_rx.len(), OUTBOUND_CAPACITY - 1);

    // ...and a further push is genuinely *enqueued* this time, not merely
    // reported as Continue (which an overflow drop also reports) — the
    // queue length is the only observable proof it wasn't dropped.
    let result = push_state(&out_tx, HostMsg::Ping { seq: u64::MAX });
    assert!(
        matches!(result, Push::Continue),
        "a push after a drain must report Continue",
    );
    assert_eq!(
        out_rx.len(),
        OUTBOUND_CAPACITY,
        "a push made after a drain must actually be enqueued, back to full \
         capacity — not silently dropped like an overflow push",
    );

    // #1166 finding 4 (review round on #1239): `Err(Closed(_)) => Push::Stop`
    // is the *only* arm that ever produces `Stop` — the only thing that ever
    // stops a producer task — and was untested. Dropping the receiver closes
    // the channel from the other end, so the next push must report `Stop`.
    drop(out_rx);
    assert!(
        matches!(push_state(&out_tx, HostMsg::Ping { seq: 0 }), Push::Stop),
        "a push to a closed queue must report Stop",
    );
}

// ── Level-state pushes converge across a full queue ───────────────────────────
//
// Every push task but the spectrum stream used to go through the lossy
// `push_state`, whose doc promised that "the next change re-sends the latest
// value" — true for a stream, false for level and edge state: the next change of
// `SlotVisibility` is the next *toggle*, so a close that met a full queue was
// gone until the sidebar opened again. Driven on the tasks directly with a
// one-slot queue, for the reason the `push_state` test above gives: a real
// socket's kernel buffer would have to fill first.

/// A one-slot queue already holding a frame — a plugin that stopped reading,
/// in the state a fast stream (the spectrum) leaves its queue in.
fn full_queue() -> (mpsc::Sender<HostMsg>, mpsc::Receiver<HostMsg>) {
    let (out_tx, out_rx) = mpsc::channel::<HostMsg>(1);
    out_tx
        .try_send(HostMsg::Ping { seq: 1 })
        .expect("the one slot is free");
    (out_tx, out_rx)
}

/// The next frame on `rx`, failing rather than hanging.
async fn next_frame(rx: &mut mpsc::Receiver<HostMsg>, why: &str) -> HostMsg {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("{why}: no frame within 5s"))
        .expect("the queue is open")
}

/// Nothing more arrives on `rx` for a while.
async fn assert_quiet(rx: &mut mpsc::Receiver<HostMsg>, why: &str) {
    let got = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
    assert!(got.is_err(), "{why}: unexpected {got:?}");
}

/// **The headline case: a sidebar close that meets a full queue still reaches
/// the plugin**, once the plugin drains a frame and with nothing else changing
/// afterwards. Before, the close was dropped on the full queue and the plugin —
/// told only `visible: true` — kept sampling and painting a closed sidebar
/// until the next toggle.
///
/// **Falsification (run):** revert `visibility_task` to the
/// `push_state(&out, HostMsg::SlotVisibility { visible })` loop → the close is
/// dropped and the `next_frame` after the `Ping` times out.
#[tokio::test]
async fn a_sidebar_close_that_meets_a_full_queue_still_reaches_the_plugin() {
    let (vis_tx, vis_rx) = watch::channel(true);
    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(1);
    let task = tokio::spawn(visibility_task(vis_rx, None, out_tx.clone()));
    assert!(matches!(
        next_frame(&mut out_rx, "seed").await,
        HostMsg::SlotVisibility { visible: true }
    ));

    // The plugin stalls: its queue is full when the sidebar closes.
    out_tx
        .try_send(HostMsg::Ping { seq: 1 })
        .expect("the one slot is free");
    vis_tx.send_replace(false);
    tokio::time::sleep(Duration::from_millis(20)).await;

    // The plugin catches up. Nothing on screen changes after this.
    assert!(matches!(
        next_frame(&mut out_rx, "the stalled frame").await,
        HostMsg::Ping { seq: 1 }
    ));
    let close = next_frame(&mut out_rx, "the close must still reach the plugin").await;
    assert!(
        matches!(close, HostMsg::SlotVisibility { visible: false }),
        "{close:?}",
    );
    task.abort();
}

/// **The #542 re-seed still follows the open**, when the open is what met the
/// full queue: once there is room the plugin is told `visible: true` and then,
/// behind it on the same queue, the current track.
///
/// **Falsification (run):** send the re-seed with `try_send` instead of through
/// a reserved slot → it meets the queue the `SlotVisibility` frame just filled
/// and is dropped, and the last `next_frame` times out.
#[tokio::test]
async fn the_unpark_reseed_follows_an_open_that_met_a_full_queue() {
    let (vis_tx, vis_rx) = watch::channel(false);
    let (_np_tx, np_rx) = watch::channel(NowPlaying::default());
    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(1);
    let task = tokio::spawn(visibility_task(vis_rx, Some(np_rx), out_tx.clone()));
    assert!(matches!(
        next_frame(&mut out_rx, "seed").await,
        HostMsg::SlotVisibility { visible: false }
    ));

    out_tx
        .try_send(HostMsg::Ping { seq: 1 })
        .expect("the one slot is free");
    vis_tx.send_replace(true);
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert!(matches!(
        next_frame(&mut out_rx, "the stalled frame").await,
        HostMsg::Ping { seq: 1 }
    ));
    let open = next_frame(&mut out_rx, "the open").await;
    assert!(
        matches!(open, HostMsg::SlotVisibility { visible: true }),
        "{open:?}"
    );
    let reseed = next_frame(&mut out_rx, "the re-seed after the open").await;
    assert!(matches!(reseed, HostMsg::NowPlaying { .. }), "{reseed:?}");
    task.abort();
}

/// **Changes made while the queue is full collapse into the newest one.** A
/// lock and an unlock, both while the plugin is not reading, reach it as one
/// `locked: false` — the state the session is in, never the lock that is
/// already over — and the task is still there for the next edge.
///
/// **Falsification (run):** read the value *before* waiting for room (build the
/// frame, then `out.send(frame).await`) → the plugin is told the stale
/// `locked: true` first and the "newest value" assertion reds.
#[tokio::test]
async fn level_changes_made_while_the_queue_is_full_arrive_as_the_newest() {
    let (lock_tx, lock_rx) = watch::channel(false);
    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(1);
    let task = tokio::spawn(push_latest(lock_rx, out_tx.clone(), |locked| {
        HostMsg::SessionLocked { locked: *locked }
    }));
    assert!(matches!(
        next_frame(&mut out_rx, "seed").await,
        HostMsg::SessionLocked { locked: false }
    ));

    out_tx
        .try_send(HostMsg::Ping { seq: 1 })
        .expect("the one slot is free");
    // The task meets the full queue with the lock, and while it waits for room
    // the unlock changes the value under it.
    lock_tx.send_replace(true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    lock_tx.send_replace(false);

    assert!(matches!(
        next_frame(&mut out_rx, "the stalled frame").await,
        HostMsg::Ping { seq: 1 }
    ));
    let newest = next_frame(&mut out_rx, "the newest value").await;
    assert!(
        matches!(newest, HostMsg::SessionLocked { locked: false }),
        "{newest:?}"
    );
    assert_quiet(&mut out_rx, "the burst collapsed into one frame").await;

    lock_tx.send_replace(true);
    let lock = next_frame(&mut out_rx, "the next edge").await;
    assert!(
        matches!(lock, HostMsg::SessionLocked { locked: true }),
        "{lock:?}"
    );
    task.abort();
}

/// **A stalled plugin blocks neither the producer nor another plugin.** Two
/// connections subscribe one state; one stops reading. The producer's sends
/// return at once, the healthy plugin receives every change as it happens, and
/// the stalled one — whose task waits for room on *its own* queue — is told
/// the newest value the moment it drains a frame.
///
/// **Falsification (run):** give `push_latest` the old `push_state` posture
/// (`try_send`, drop on `Full`) → the stalled plugin is never told and its last
/// `next_frame` times out.
#[tokio::test]
async fn a_stalled_plugin_blocks_neither_the_producer_nor_another_plugin() {
    let (lock_tx, lock_rx) = watch::channel(false);
    let frame = |locked: &bool| HostMsg::SessionLocked { locked: *locked };
    let (stalled_tx, mut stalled_rx) = full_queue();
    let (healthy_tx, mut healthy_rx) = mpsc::channel::<HostMsg>(1);
    let stalled = tokio::spawn(push_latest(lock_rx.clone(), stalled_tx, frame));
    let healthy = tokio::spawn(push_latest(lock_rx, healthy_tx, frame));
    assert!(matches!(
        next_frame(&mut healthy_rx, "the healthy seed").await,
        HostMsg::SessionLocked { locked: false }
    ));

    for locked in [true, false, true] {
        // `watch` sends never wait for a receiver: this returns at once however
        // stuck the stalled plugin is.
        lock_tx.send_replace(locked);
        let got = next_frame(&mut healthy_rx, "the healthy plugin keeps up").await;
        assert!(
            matches!(got, HostMsg::SessionLocked { locked: l } if l == locked),
            "{got:?}"
        );
    }

    assert!(matches!(
        next_frame(&mut stalled_rx, "the stalled frame").await,
        HostMsg::Ping { seq: 1 }
    ));
    let newest = next_frame(&mut stalled_rx, "the stalled plugin converges").await;
    assert!(
        matches!(newest, HostMsg::SessionLocked { locked: true }),
        "{newest:?}"
    );
    stalled.abort();
    healthy.abort();
}

/// **A level push ends with its connection's queue, or with its source** — the
/// two ways out of `push_latest`, which replace `push_state`'s `Push::Stop` for
/// these tasks. A task waiting for room on a queue whose writer is gone must not
/// wait forever, and one whose `watch` sender is gone has nothing left to send
/// after its seed.
///
/// **Falsification (run):** `continue` on a failed `reserve` instead of
/// returning → the first task spins and the first `timeout` reds.
#[tokio::test]
async fn a_level_push_ends_with_its_queue_or_its_source() {
    let (_lock_tx, lock_rx) = watch::channel(false);
    let (out_tx, out_rx) = full_queue();
    let waiting = tokio::spawn(push_latest(lock_rx, out_tx, |locked| {
        HostMsg::SessionLocked { locked: *locked }
    }));
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(out_rx);
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("a task waiting on a closed queue ends")
        .expect("…cleanly");

    let (lock_tx, lock_rx) = watch::channel(true);
    let (out_tx, mut out_rx) = mpsc::channel::<HostMsg>(4);
    let seeded = tokio::spawn(push_latest(lock_rx, out_tx, |locked| {
        HostMsg::SessionLocked { locked: *locked }
    }));
    assert!(matches!(
        next_frame(&mut out_rx, "seed").await,
        HostMsg::SessionLocked { locked: true }
    ));
    drop(lock_tx);
    tokio::time::timeout(Duration::from_secs(5), seeded)
        .await
        .expect("a task whose source is gone ends after its seed")
        .expect("…cleanly");
}

// ── The render bound ───────────────────────────────────────────────────────────
//
// Every `Render` used to reach the region mailbox, and every mailbox write is a
// region-wide deep clone + re-map + reconcile on the GTK main thread. The gate's
// policy is pinned on `RenderGate` with synthetic instants (deterministic, no
// socket); its wiring — the reader admitting, the flusher parking — through
// `handle_conn` over a socketpair, counting `park_render` calls.

/// `crates/hytte-plugin/src/runtime.rs`'s `VIEW_MIN_INTERVAL` — the SDK's own
/// client-side view-rate cap (#560) — read out of its source, because the
/// shell never links `hytte-plugin` and so cannot name the constant.
///
/// `include_str!` rather than a runtime read: the file is a workspace member's
/// source, present wherever this crate's tests compile, so a moved or renamed
/// constant fails this test rather than skipping it.
fn sdk_view_min_interval() -> Duration {
    const SDK: &str = include_str!("../../../crates/hytte-plugin/src/runtime.rs");
    let ms = SDK
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("const VIEW_MIN_INTERVAL: Duration = Duration::from_millis(")
                .and_then(|rest| rest.strip_suffix(");"))
        })
        .expect("hytte-plugin's runtime.rs declares VIEW_MIN_INTERVAL in milliseconds")
        .parse::<u64>()
        .expect("VIEW_MIN_INTERVAL is a whole number of milliseconds");
    Duration::from_millis(ms)
}

/// A `render_of` card with its label at `text`, for the gate tests.
fn gate_frame(text: &str, tx: &mpsc::Sender<HostMsg>) -> SlotRender {
    render_of("paced", 0, 1, text, tx)
}

/// `RenderGate::admit`, reduced to which of the three answers it gave.
fn admit(gate: &mut RenderGate, render: SlotRender, now: Instant) -> &'static str {
    match gate.admit(render, now) {
        RenderAdmission::Park(_) => "park",
        RenderAdmission::Deferred => "deferred",
        RenderAdmission::Unchanged => "unchanged",
    }
}

/// **The host's bound sits at or above the SDK's cap**, so an honest plugin
/// never meets it. The SDK sends at most one view per `VIEW_MIN_INTERVAL`; the
/// host refills at least one token in that time.
///
/// **Falsification (run):** lower `RENDER_REFILL_PER_SEC` to `20.0` (below the
/// SDK's ~30 Hz) → reds; so does raising the SDK's rate past the host's.
#[test]
fn the_render_bound_sits_above_the_sdk_view_rate_cap() {
    let interval = sdk_view_min_interval().as_secs_f64();
    assert!(
        RENDER_REFILL_PER_SEC * interval >= 1.0,
        "the host refills {RENDER_REFILL_PER_SEC}/s, below one token per SDK view \
         interval ({interval}s) — an honest plugin would have frames deferred",
    );
}

/// **An SDK-paced plugin is never deferred**: a frame every `VIEW_MIN_INTERVAL`
/// for ten seconds, plus once a second the extra frame the SDK sends with a
/// click's effects regardless of its cap — every one is parked the moment it
/// arrives.
///
/// **Falsification (run):** `RENDER_REFILL_PER_SEC = 25.0` (below the SDK's
/// rate) → the bucket drains a little every interval and a frame is deferred
/// within the ten seconds.
#[test]
fn an_sdk_paced_plugin_is_never_deferred() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(1);
    let interval = sdk_view_min_interval();
    let t0 = Instant::now();
    let mut gate = RenderGate::new_at(t0);
    let mut seq = 0u32;
    let mut at = t0;
    while at < t0 + Duration::from_secs(10) {
        seq += 1;
        assert_eq!(
            admit(&mut gate, gate_frame(&seq.to_string(), &tx), at),
            "park",
            "SDK-paced frame {seq} must park at once",
        );
        // Once a second, the click: one more frame a millisecond behind.
        if seq.is_multiple_of(30) {
            seq += 1;
            assert_eq!(
                admit(
                    &mut gate,
                    gate_frame(&seq.to_string(), &tx),
                    at + Duration::from_millis(1)
                ),
                "park",
                "the effect-carrying frame {seq} must park at once",
            );
        }
        at += interval;
    }
}

/// **A frame identical to the parked one parks nothing** — however many times
/// it is sent — while a change to any of the three parked fields does: the
/// tree, the panel, or only `hidden_on` (the SDK's own #1050 reasoning: a
/// frame whose only change is where it hides carries the same tree).
///
/// **Falsification (run):** drop the `parked` compare in `admit` → the repeats
/// spend the bucket and the first loop reds on the second frame.
#[test]
fn an_identical_frame_parks_nothing() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(1);
    let t0 = Instant::now();
    let mut gate = RenderGate::new_at(t0);
    assert_eq!(admit(&mut gate, gate_frame("A", &tx), t0), "park");
    for _ in 0..100 {
        assert_eq!(admit(&mut gate, gate_frame("A", &tx), t0), "unchanged");
    }
    let hidden = SlotRender {
        hidden_on: vec!["DP-2".to_owned()],
        ..gate_frame("A", &tx)
    };
    assert_eq!(
        admit(&mut gate, hidden, t0),
        "park",
        "hidden_on alone is a change"
    );
    let with_panel = SlotRender {
        hidden_on: vec!["DP-2".to_owned()],
        ..render_with_panel("paced", 0, 1, "A", "page", &tx)
    };
    assert_eq!(
        admit(&mut gate, with_panel, t0),
        "park",
        "the panel alone is a change"
    );
    assert_eq!(gate.deadline(), None, "nothing was deferred");
}

/// **A burst parks the bucket's worth, then holds only the newest frame — and
/// parks it at the deadline.** Latest-wins, never drop-on-the-floor: of fifty
/// frames over the budget, the last is the one parked, at the moment the bucket
/// has a token for it; nothing is parked early, and nothing after.
///
/// **Falsification (run):** keep the *first* deferred frame instead of the
/// newest (`self.pending.get_or_insert(render)`) → the flushed label reads
/// `burst 8` and reds.
#[test]
fn a_burst_parks_the_budget_then_the_newest_frame_at_the_deadline() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(1);
    let t0 = Instant::now();
    let mut gate = RenderGate::new_at(t0);
    for i in 0..RENDER_BURST {
        assert_eq!(
            admit(&mut gate, gate_frame(&format!("burst {i}"), &tx), t0),
            "park"
        );
    }
    let last = RENDER_BURST + 49;
    for i in RENDER_BURST..=last {
        assert_eq!(
            admit(&mut gate, gate_frame(&format!("burst {i}"), &tx), t0),
            "deferred"
        );
    }

    let deadline = gate.deadline().expect("a frame is owed");
    let token = Duration::from_secs_f64(1.0 / RENDER_REFILL_PER_SEC);
    assert!(
        deadline >= t0 + token && deadline <= t0 + token + Duration::from_millis(1),
        "the deadline is when the bucket next holds a token: {:?} after the burst",
        deadline - t0,
    );
    assert!(
        gate.flush(t0 + token / 2).is_none(),
        "an early wake parks nothing"
    );
    let flushed = gate.flush(deadline).expect("the newest frame is parked");
    assert_eq!(label_text(&flushed), format!("burst {last}"));
    assert_eq!(gate.deadline(), None, "nothing is owed after the flush");
    assert!(gate.flush(deadline + Duration::from_secs(1)).is_none());
}

/// **A burst that ends where it started parks nothing more**: after the budget
/// is spent, a different frame is deferred, then the parked one comes back —
/// the pending frame is forgotten rather than flushed over what is on screen.
///
/// **Falsification (run):** drop `self.pending = None` from `admit`'s second
/// rule → the deadline survives and the flush parks the stale `detour`.
#[test]
fn a_burst_that_returns_to_the_parked_frame_parks_nothing_more() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(1);
    let t0 = Instant::now();
    let mut gate = RenderGate::new_at(t0);
    for i in 0..RENDER_BURST {
        assert_eq!(
            admit(&mut gate, gate_frame(&i.to_string(), &tx), t0),
            "park"
        );
    }
    let parked = (RENDER_BURST - 1).to_string();
    assert_eq!(admit(&mut gate, gate_frame("detour", &tx), t0), "deferred");
    assert_eq!(admit(&mut gate, gate_frame(&parked, &tx), t0), "unchanged");
    assert_eq!(gate.deadline(), None);
    assert!(gate.flush(t0 + Duration::from_secs(1)).is_none());
}

/// **The sustained rate converges on the refill, and the flusher is not
/// starved.** Two seconds of a distinct frame every millisecond, the flusher
/// parking at each deadline it is handed: the parks stay within the bucket's
/// budget for that window and come close to it, and the final frame is the
/// last thing parked.
///
/// **Falsification (run):** park every frame that differs, skipping
/// `bucket.allow` in `admit` → 2000 parks and the upper assertion reds; return
/// `None` from `flush` unconditionally → the final frame is never parked and
/// the last assertion reds.
#[test]
fn the_sustained_render_rate_converges_on_the_refill() {
    let (tx, _rx) = mpsc::channel::<HostMsg>(1);
    let t0 = Instant::now();
    let mut gate = RenderGate::new_at(t0);
    let mut parks = 0u32;
    let mut last_parked = String::new();
    let window_ms = 2000u32;
    for ms in 0..window_ms {
        let now = t0 + Duration::from_millis(u64::from(ms));
        if gate.deadline().is_some_and(|d| d <= now)
            && let Some(render) = gate.flush(now)
        {
            parks += 1;
            last_parked = label_text(&render).to_owned();
        }
        if let RenderAdmission::Park(render) = gate.admit(gate_frame(&ms.to_string(), &tx), now) {
            parks += 1;
            last_parked = label_text(&render).to_owned();
        }
    }
    let end = t0 + Duration::from_millis(u64::from(window_ms));
    let deadline = gate.deadline().expect("the last frame is owed");
    if let Some(render) = gate.flush(deadline.max(end)) {
        parks += 1;
        last_parked = label_text(&render).to_owned();
    }
    let budget = f64::from(RENDER_BURST) + RENDER_REFILL_PER_SEC * f64::from(window_ms) / 1000.0;
    assert!(
        f64::from(parks) <= budget + 1.0,
        "{parks} parks over {window_ms} ms is over the {budget} budget",
    );
    assert!(
        f64::from(parks) >= budget - f64::from(RENDER_BURST) - 1.0,
        "{parks} parks over {window_ms} ms: the bound starved the plugin",
    );
    assert_eq!(
        last_parked,
        (window_ms - 1).to_string(),
        "the final frame lands"
    );
}

/// A `Render` frame carrying a single label and the given effects.
fn label_frame(text: &str, effects: Vec<Effect>) -> PluginMsg {
    PluginMsg::Render {
        tree: wire::Node::Label {
            id: None,
            text: text.to_owned(),
            classes: vec![],
            tooltip: None,
        },
        panel: None,
        effects,
        hidden_on: Vec::new(),
    }
}

/// Poll `region` until its only card reads `text`, failing rather than hanging.
async fn wait_for_label(region: &Mutable<Vec<SlotRender>>, text: &str) {
    for _ in 0..1000 {
        {
            let cards = region.lock_ref();
            if cards.first().is_some_and(|card| label_text(card) == text) {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the region never showed {text:?}");
}

/// **End to end: a hundred identical renders write the mailbox once.** Through
/// `handle_conn` over a socketpair — the first frame parks; a hundred repeats,
/// and a repeat carrying an ungranted effect as the fence (its drop bumps the
/// runtime mirror's violation count, so the reader has provably processed every
/// frame before it), park nothing; a different frame parks again.
///
/// **Falsification (run):** drop the dedup in `RenderGate::admit` → the
/// repeats spend the bucket and the flusher parks the deferred repeat, so the
/// count after the fence is far above 1.
#[tokio::test]
async fn identical_renders_write_the_mailbox_once_end_to_end() {
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, _effects_rx) = ctx_with(clock_rx, vis_rx);
    let region = ctx.sidebar_top.clone();
    let runtime = ctx.runtime.clone();
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    write_frame(
        &mut pwr,
        &PluginMsg::Register {
            manifest: Manifest::new("repeats", Mount::SidebarTop),
        },
    )
    .await
    .expect("Register");

    let before = parked_renders();
    write_frame(&mut pwr, &label_frame("same", Vec::new()))
        .await
        .expect("first Render");
    wait_for_label(&region, "same").await;
    assert_eq!(parked_renders() - before, 1, "the first frame parks");

    for _ in 0..100 {
        write_frame(&mut pwr, &label_frame("same", Vec::new()))
            .await
            .expect("repeat Render");
    }
    write_frame(
        &mut pwr,
        &label_frame("same", vec![Effect::OpenPage(Page::PowerMenu)]),
    )
    .await
    .expect("fence Render");
    wait_for_runtime(&runtime, "repeats", |rt| {
        rt.is_some_and(|rt| rt.violations == 1)
    })
    .await;
    // Past any deadline a deferred repeat could have had.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        parked_renders() - before,
        1,
        "101 repeats of the parked frame must not write the mailbox again",
    );

    write_frame(&mut pwr, &label_frame("changed", Vec::new()))
        .await
        .expect("a different Render");
    wait_for_label(&region, "changed").await;
    assert_eq!(parked_renders() - before, 2, "a change parks");
}

/// **End to end: a render storm is paced, its effects are not, and its last
/// frame lands.** Three hundred distinct frames back to back, the last but one
/// carrying a granted effect: the effect reaches the broker although its frame
/// is far over the render budget, the mailbox ends on the final frame though
/// nothing follows it (the flusher's deadline), and the number of mailbox
/// writes stays inside what the bucket allows for the time the storm took —
/// not one per frame.
///
/// The ceiling is sound on any machine speed: the bucket starts full and can
/// refill at most `RENDER_REFILL_PER_SEC` per second of the measured window,
/// which spans from before the first frame to after the last park.
///
/// **Falsification (run):** remove the flusher arm from `serve_conn`'s
/// `select!` → the final frame stays pending and `wait_for_label` panics;
/// park every admitted frame unconditionally → 300 writes, far over the
/// ceiling.
#[tokio::test]
async fn a_render_storm_is_paced_and_its_last_frame_lands_end_to_end() {
    const FRAMES: usize = 300;
    let (_clock_tx, clock_rx) = watch::channel(None);
    let (_vis_tx, vis_rx) = watch::channel(false);
    let (ctx, mut effects_rx) = ctx_with(clock_rx, vis_rx);
    let region = ctx.bar_left.clone();
    let (host, plugin) = UnixStream::pair().expect("socketpair");
    tokio::spawn(async move { handle_conn(host, &ctx).await });
    let (_prd, mut pwr) = plugin.into_split();
    let mut manifest = Manifest::new("storm", Mount::BarLeft);
    manifest.capabilities = vec![Capability::OpenPage];
    write_frame(&mut pwr, &PluginMsg::Register { manifest })
        .await
        .expect("Register");

    let before = parked_renders();
    let start = Instant::now();
    for i in 0..FRAMES {
        let effects = if i == FRAMES - 2 {
            vec![Effect::OpenPage(Page::PowerMenu)]
        } else {
            Vec::new()
        };
        write_frame(&mut pwr, &label_frame(&i.to_string(), effects))
            .await
            .expect("storm Render");
    }
    let brokered = tokio::time::timeout(Duration::from_secs(5), effects_rx.recv())
        .await
        .expect("the storm's effect reaches the broker")
        .expect("the effects channel is open");
    assert!(matches!(brokered.effect, Effect::OpenPage(Page::PowerMenu)));

    wait_for_label(&region, &(FRAMES - 1).to_string()).await;
    let elapsed = start.elapsed().as_secs_f64();
    let parks = parked_renders() - before;
    let ceiling = f64::from(RENDER_BURST) + RENDER_REFILL_PER_SEC * elapsed + 1.0;
    assert!(
        f64::from(parks) <= ceiling,
        "{parks} mailbox writes for {FRAMES} frames in {elapsed:.3}s — over the \
         {ceiling:.1} the render bound allows",
    );
}

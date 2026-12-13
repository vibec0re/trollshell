//! Hermetic protocol tests: round-trips, the proto exact-match rule, the
//! framing errors, and the forward/backward schema-compat guarantees. No
//! sockets, no display — pure encode/decode.

use hytte_plugin_proto::{
    AudioAction, Capability, ClockState, ConsentChoices, ConsentDecision, DEFAULT_SLIDER_MAX,
    DEFAULT_SLIDER_MIN, DEFAULT_SLIDER_STEP_FRACTION, DatasourceError, DatasourceOutcome, Dir,
    Effect, EffectOutcome, EventKind, HOMOGENEOUS_CLASS, HostMsg, LedStripConfig, LedStripState,
    LogLevel, MAX_FRAME_DEPTH, MAX_FRAME_LEN, MAX_FRAME_VALUES, MAX_MULTI_SPARKLINE_POINTS,
    MAX_MULTI_SPARKLINE_SERIES, MAX_SHADER_DATA_BYTES, MAX_SHADER_SOURCE_BYTES,
    MAX_SPARKLINE_SAMPLES, MULTI_SPARKLINE_VOCAB, Manifest, MediaAction, Mount, NiriAction, Node,
    NodeId, OPEN_URI_VOCAB, PAGE_VISIBLE_VOCAB, PROTO_VERSION, Page, PluginMsg, PreemWidget,
    ProtoError, ProvidedDatasource, SCROLLED_VOCAB, SHADER_VOCAB, SIDEBAR_RIGHT_VOCAB,
    SPARKLINE_VOCAB, ShaderData, SliderFloats, StateKey, StateSnapshot, VOCAB, VOCAB_UNCONDITIONAL,
    decode, decode_body, encode, encode_body, multi_sparkline_keep, sane_fraction,
    sane_slider_floats, sane_sparkline_max, sane_sparkline_sample,
};

// ── Fixtures ─────────────────────────────────────────────────────────────────

fn sample_manifest() -> Manifest {
    Manifest {
        id: "vibectl".into(),
        proto: PROTO_VERSION,
        vocab: VOCAB_UNCONDITIONAL,
        vocab_max: Some(VOCAB),
        subscribes: vec![StateKey::Clock],
        capabilities: vec![Capability::OpenPage, Capability::RunCommand],
        mount: Mount::SidebarTop,
        order: None,
        provides: Vec::new(),
        version: None,
        settings: Vec::new(),
    }
}

fn sample_tree() -> Node {
    Node::Box {
        id: Some("root".into()),
        dir: Dir::Vertical,
        spacing: 6,
        scroll: true,
        classes: vec!["ts-card".into()],
        children: vec![
            Node::Label {
                id: None,
                text: "hi".into(),
                classes: vec![],
                tooltip: None,
            },
            Node::ListBox {
                dense: false,
                id: Some("list".into()),
                classes: vec!["ts-list".into()],
                children: vec![Node::Row {
                    spacing: 0,
                    id: Some("row-0".into()),
                    classes: vec!["ts-row".into()],
                    children: vec![
                        // Ellipsizing destination + a Spacer + the value: the
                        // real departures/weather row shape (#295/#296).
                        Node::Text {
                            id: None,
                            text: "a long ellipsized destination name".into(),
                            max_width_chars: Some(24),
                            ellipsize: true,
                            classes: vec!["ts-dest".into()],
                            tooltip: None,
                        },
                        Node::Spacer,
                        Node::Text {
                            id: Some("plat".into()),
                            text: "spor 2".into(),
                            max_width_chars: None,
                            ellipsize: false,
                            classes: vec![],
                            tooltip: None,
                        },
                    ],
                    tooltip: None,
                }],
            },
            Node::Icon {
                id: Some("ico".into()),
                name: "weather-clear-symbolic".into(),
                classes: vec!["ts-icon".into()],
                tooltip: None,
            },
            Node::Pixels {
                id: Some("lcd".into()),
                width: 2,
                height: 2,
                data: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
                scale: 2,
                classes: vec!["ts-lcd".into()],
            },
            Node::Button {
                id: "go".into(),
                classes: vec!["ts-btn".into()],
                child: Box::new(Node::Label {
                    id: None,
                    text: "Go".into(),
                    classes: vec![],
                    tooltip: None,
                }),
            },
            Node::Progress {
                id: None,
                fraction: 0.42,
                classes: vec![],
            },
            Node::Slider {
                id: "brightness".into(),
                min: 0.0,
                max: 1.0,
                value: 0.7,
                step: 0.05,
                enabled: true,
                classes: vec!["ts-slider".into()],
            },
            Node::Revealer {
                id: None,
                open: false,
                child: Box::new(Node::Separator { classes: vec![] }),
            },
            Node::Separator {
                classes: vec!["ts-sep".into()],
            },
            Node::Entry {
                id: "term-input".into(),
                text: String::new(),
                placeholder: "type a command…".into(),
                classes: vec!["monospace".into()],
            },
        ],
        tooltip: None,
    }
}

fn sample_effects() -> Vec<Effect> {
    vec![
        Effect::OpenPage(Page::Media),
        Effect::Niri(NiriAction::FocusWorkspace { id: 3 }),
        Effect::Niri(NiriAction::FocusWindow { id: 99 }),
        Effect::Media(MediaAction::PlayPause),
        Effect::Audio(AudioAction::SetVolume(0.5)),
        Effect::Audio(AudioAction::ToggleMute),
        Effect::RunCommand {
            id: 7,
            argv: vec!["vibectl".into(), "status".into()],
            detached: false,
        },
        Effect::RaiseOsd {
            title: "Leave now".into(),
            body: "S9 · Spandau · 16:05".into(),
            icon: Some("appointment-soon-symbolic".into()),
        },
        Effect::Notify {
            summary: "Timer done".into(),
            body: "25:00 timer finished".into(),
        },
        Effect::DatasourceQuery {
            request_id: 3,
            provider: "departures".into(),
            scope: "next".into(),
            params: r#"{"limit":5}"#.into(),
        },
        Effect::DatasourceResult {
            request_id: 91,
            outcome: DatasourceOutcome::Ready(r#"[{"line":"S9"}]"#.into()),
        },
        Effect::DatasourceResult {
            request_id: 92,
            outcome: DatasourceOutcome::Failed {
                error: DatasourceError::Provider,
                message: "fetch failed".into(),
            },
        },
    ]
}

fn round_trip_plugin(msg: &PluginMsg) {
    let back: PluginMsg = decode(&encode(msg)).expect("decode PluginMsg");
    assert_eq!(*msg, back);
}

fn round_trip_host(msg: &HostMsg) {
    let back: HostMsg = decode(&encode(msg)).expect("decode HostMsg");
    assert_eq!(*msg, back);
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

// ── Round-trips ──────────────────────────────────────────────────────────────

#[test]
fn plugin_msgs_round_trip() {
    round_trip_plugin(&PluginMsg::Register {
        manifest: sample_manifest(),
    });
    round_trip_plugin(&PluginMsg::Render {
        tree: sample_tree(),
        panel: None,
        effects: sample_effects(),
        hidden_on: Vec::new(),
    });
    // A panel-bearing render is in the standard round-trip set too (#349 PR2).
    round_trip_plugin(&PluginMsg::Render {
        tree: sample_tree(),
        panel: Some(Box::new(sample_tree())),
        effects: sample_effects(),
        hidden_on: Vec::new(),
    });
    round_trip_plugin(&PluginMsg::Log {
        level: LogLevel::Warn,
        msg: "heads up".into(),
    });
    round_trip_plugin(&PluginMsg::Pong { seq: 42 });
}

#[test]
fn host_msgs_round_trip() {
    round_trip_host(&HostMsg::StateSnapshot {
        snapshot: StateSnapshot {
            clock: Some(ClockState {
                iso: "2026-07-11T15:49:00+02:00".into(),
                unix: 1_752_248_940,
            }),
        },
    });
    round_trip_host(&HostMsg::Event {
        node: "go".into(),
        kind: EventKind::Click,
        output: None,
    });
    round_trip_host(&HostMsg::Event {
        node: "scroller".into(),
        kind: EventKind::Scroll { dx: 0.0, dy: -1.5 },
        output: None,
    });
    round_trip_host(&HostMsg::Event {
        node: "brightness".into(),
        kind: EventKind::ValueChanged { value: 0.62 },
        output: None,
    });
    round_trip_host(&HostMsg::EffectResult {
        id: 7,
        outcome: EffectOutcome {
            ok: true,
            output: Some("running".into()),
        },
    });
    round_trip_host(&HostMsg::SlotVisibility { visible: true });
    round_trip_host(&HostMsg::SlotVisibility { visible: false });
    round_trip_host(&HostMsg::DatasourceQuery {
        request_id: 5,
        datasource: "departures".into(),
        scope: "next".into(),
        params: r#"{"limit":3}"#.into(),
    });
    round_trip_host(&HostMsg::DatasourceResult {
        request_id: 5,
        outcome: DatasourceOutcome::Ready(r#"[{"line":"S9"}]"#.into()),
    });
    round_trip_host(&HostMsg::Ping { seq: 1 });
    round_trip_host(&HostMsg::Shutdown);
}

#[test]
fn full_node_tree_round_trips() {
    let tree = sample_tree();
    let back: Node = decode(&encode(&tree)).expect("decode Node");
    assert_eq!(tree, back);
}

// ── Spacer + Text ellipsize (#297) ───────────────────────────────────────────

#[test]
fn spacer_round_trips() {
    let node = Node::Spacer;
    let back: Node = decode(&encode(&node)).expect("decode Spacer");
    assert_eq!(node, back);
}

#[test]
fn spacer_is_name_tagged() {
    // `Spacer` is a fieldless (unit) variant, so external tagging emits it as the
    // bare variant *name* — the name is what keeps appending a variant additive
    // (older code skips an unknown tag). Prove the name rides the wire.
    let body = encode_body(&Node::Spacer);
    assert!(contains(&body, b"Spacer"), "variant name 'Spacer' present");
}

#[test]
fn expander_round_trips() {
    // The #333 collapsible-row variant: nested header + body children + the
    // `expanded` mutable prop must all survive a MessagePack round-trip.
    for expanded in [true, false] {
        let node = Node::Expander {
            id: "living-room".into(),
            header: Box::new(Node::Label {
                id: None,
                text: "Living Room".into(),
                classes: vec!["heading".into()],
                tooltip: None,
            }),
            children: vec![Node::Row {
                spacing: 0,
                id: Some("lamp".into()),
                classes: vec![],
                children: vec![Node::Label {
                    id: None,
                    text: "Lamp".into(),
                    classes: vec![],
                    tooltip: None,
                }],
                tooltip: None,
            }],
            expanded,
            classes: vec!["boxed-list".into()],
            tooltip: None,
        };
        let back: Node = decode(&encode(&node)).expect("decode Expander");
        assert_eq!(node, back, "expanded={expanded} round-trips");
    }
}

#[test]
fn expander_is_name_tagged() {
    // Appended name-tagged variant → the name rides the wire (what keeps older
    // code skipping it, and keeps PROTO_VERSION at 1).
    let body = encode_body(&Node::Expander {
        id: "e".into(),
        header: Box::new(Node::Spacer),
        children: vec![],
        expanded: false,
        classes: vec![],
        tooltip: None,
    });
    assert!(
        contains(&body, b"Expander"),
        "variant name 'Expander' present"
    );
}

#[test]
fn text_ellipsize_round_trips() {
    for ellipsize in [true, false] {
        let node = Node::Text {
            id: Some("dest".into()),
            text: "long destination".into(),
            max_width_chars: Some(22),
            ellipsize,
            classes: vec!["ts-dest".into()],
            tooltip: None,
        };
        let back: Node = decode(&encode(&node)).expect("decode Text");
        assert_eq!(node, back, "ellipsize={ellipsize} round-trips");
    }
}

#[test]
fn text_without_ellipsize_decodes_old_frame_compat() {
    // A `Text` frame built before #297 has no `ellipsize` key. The current
    // decoder must still accept it, defaulting `ellipsize` to `false`
    // (`#[serde(default)]` + named-map encoding) — the backward-compat guarantee
    // that keeps already-deployed plugins (departures/weather) rendering. Modeled
    // as an externally-tagged enum mirroring the pre-#297 field set, so it
    // serializes as `{"Text": { id, text, classes }}` exactly like an old plugin.
    #[derive(serde::Serialize)]
    enum NodeOld {
        Text {
            id: Option<String>,
            text: String,
            classes: Vec<String>,
        },
    }

    let old = NodeOld::Text {
        id: Some("dest".into()),
        text: "an old destination".into(),
        classes: vec!["ts-dest".into()],
    };
    let body = encode_body(&old);
    assert!(
        !contains(&body, b"ellipsize"),
        "an old frame carries no ellipsize key"
    );
    let decoded: Node = decode_body(&body).expect("decode pre-#297 Text frame");
    assert_eq!(
        decoded,
        Node::Text {
            id: Some("dest".into()),
            text: "an old destination".into(),
            // Both #274's `max_width_chars` and #297's `ellipsize` default when
            // absent from an old frame.
            max_width_chars: None,
            ellipsize: false,
            classes: vec!["ts-dest".into()],
            tooltip: None,
        },
        "absent ellipsize (and max_width_chars) default",
    );
}

// ── `tooltip` on Box / Label / Icon (#957), Row / Text / Expander (#961) ─────
//
// An **optional field**, not a new variant, so by the crate root's compat rules
// it keeps both `PROTO_VERSION` and `VOCAB`. These tests are the concrete
// evidence for that claim, in both directions. (`Shader`, the seventh carrier,
// has its own round-trip below — its ten fields don't fit this table.)

#[test]
fn tooltip_round_trips_on_every_variant_that_carries_it() {
    for tooltip in [None, Some("Claude bridge · subscription".to_owned())] {
        let nodes = [
            Node::Box {
                id: Some("chip".into()),
                dir: Dir::Horizontal,
                spacing: 4,
                scroll: false,
                classes: vec![],
                children: vec![],
                tooltip: tooltip.clone(),
            },
            Node::Label {
                id: None,
                text: "sub".into(),
                classes: vec![],
                tooltip: tooltip.clone(),
            },
            Node::Icon {
                id: None,
                name: "claude-symbolic".into(),
                classes: vec![],
                tooltip: tooltip.clone(),
            },
            // #961's three.
            Node::Row {
                id: Some("argus".into()),
                classes: vec![],
                spacing: 6,
                children: vec![],
                tooltip: tooltip.clone(),
            },
            Node::Text {
                id: None,
                text: "a destination too long for the row".into(),
                max_width_chars: Some(22),
                ellipsize: true,
                classes: vec![],
                tooltip: tooltip.clone(),
            },
            Node::Expander {
                id: "hive".into(),
                header: std::boxed::Box::new(Node::Spacer),
                children: vec![],
                expanded: false,
                classes: vec![],
                tooltip: tooltip.clone(),
            },
        ];
        for node in nodes {
            let back: Node = decode(&encode(&node)).expect("decode tooltip node");
            assert_eq!(node, back, "tooltip={tooltip:?} round-trips");
        }
    }
}

/// #961's three carry the same `skip_serializing_if`, so a tree that sets none
/// of them encodes exactly the bytes it did before the fields existed — which
/// is what leaves every already-committed golden fixture byte-identical.
///
/// **Falsified** by dropping `skip_serializing_if` from `Node::Row::tooltip`:
/// this goes red on the first assertion, and `golden::golden_bytes_are_pinned`
/// goes red on `plugin_render_v1` (which carries a `Row`).
#[test]
fn a_none_tooltip_never_reaches_the_wire_on_the_961_three() {
    let unset = [
        Node::Row {
            id: None,
            classes: vec![],
            spacing: 0,
            children: vec![],
            tooltip: None,
        },
        Node::Text {
            id: None,
            text: "spor 2".into(),
            max_width_chars: None,
            ellipsize: false,
            classes: vec![],
            tooltip: None,
        },
        Node::Expander {
            id: "hive".into(),
            header: std::boxed::Box::new(Node::Spacer),
            children: vec![],
            expanded: false,
            classes: vec![],
            tooltip: None,
        },
    ];
    for node in unset {
        assert!(
            !contains(&encode_body(&node), b"tooltip"),
            "an unset tooltip costs no bytes: {node:?}"
        );
    }

    let set = Node::Row {
        id: None,
        classes: vec![],
        spacing: 0,
        children: vec![],
        tooltip: Some("argus · idle".into()),
    };
    assert!(
        contains(&encode_body(&set), b"tooltip"),
        "…but a set one is named on the wire (named-map encoding)"
    );
}

/// Backward (#961): a plugin built before the field emits a `Row` with no
/// `tooltip` key. `#[serde(default)]` must read that as "no tooltip" rather
/// than failing the frame — this is what keeps every already-deployed plugin
/// binary rendering against a new shell.
#[test]
fn a_pre_961_row_frame_still_decodes() {
    #[derive(serde::Serialize)]
    enum NodeOld {
        Row {
            id: Option<String>,
            classes: Vec<String>,
            spacing: u16,
            children: Vec<Node>,
        },
    }

    let body = encode_body(&NodeOld::Row {
        id: Some("argus".into()),
        classes: vec!["ts-row".into()],
        spacing: 6,
        children: vec![],
    });
    assert!(!contains(&body, b"tooltip"), "an old frame carries no key");
    let decoded: Node = decode_body(&body).expect("decode pre-#961 Row frame");
    assert_eq!(
        decoded,
        Node::Row {
            id: Some("argus".into()),
            classes: vec!["ts-row".into()],
            spacing: 6,
            children: vec![],
            tooltip: None,
        },
        "an absent tooltip defaults to none",
    );
}

/// Forward (#961) — the #437 direction. A plugin rebuilt on the new SDK sets a
/// row tooltip and talks to a shell that predates the field: the old decoder
/// skips the unknown **key** and renders the row exactly as before, where an
/// unknown **variant** would have killed the frame and crash-looped the
/// session. That is the whole argument for "no `VOCAB` bump".
#[test]
fn an_older_host_skips_a_row_tooltip_it_has_never_heard_of() {
    #[derive(serde::Deserialize, PartialEq, Debug)]
    enum NodeOld {
        Row {
            id: Option<String>,
            classes: Vec<String>,
            spacing: u16,
            children: Vec<Node>,
        },
    }

    let body = encode_body(&Node::Row {
        id: Some("argus".into()),
        classes: vec![],
        spacing: 6,
        children: vec![],
        tooltip: Some("argus · 3 running, 1 failed".into()),
    });
    assert!(contains(&body, b"tooltip"), "the new frame does carry it");
    let old: NodeOld = decode_body(&body).expect("a pre-#961 host still decodes the frame");
    assert_eq!(
        old,
        NodeOld::Row {
            id: Some("argus".into()),
            classes: vec![],
            spacing: 6,
            children: vec![],
        },
    );
}

#[test]
fn a_none_tooltip_never_reaches_the_wire() {
    // `skip_serializing_if = "Option::is_none"` is what keeps every already-
    // committed golden fixture byte-identical across #957: a tree that sets no
    // tooltip encodes exactly as it did before the field existed. Losing the
    // attribute would silently move `tests/fixtures/plugin_render_v1.hex`.
    let node = Node::Label {
        id: None,
        text: "sub".into(),
        classes: vec![],
        tooltip: None,
    };
    assert!(
        !contains(&encode_body(&node), b"tooltip"),
        "an unset tooltip costs no bytes"
    );
    let node = Node::Label {
        id: None,
        text: "sub".into(),
        classes: vec![],
        tooltip: Some("Claude bridge".into()),
    };
    assert!(
        contains(&encode_body(&node), b"tooltip"),
        "…but a set one is named on the wire (named-map encoding)"
    );
}

#[test]
fn a_pre_tooltip_frame_still_decodes() {
    // Backward: a plugin built before #957 emits `{"Label": { id, text, classes }}`
    // with no `tooltip` key at all. `#[serde(default)]` must accept it as
    // "no tooltip" rather than failing the frame — this is what keeps every
    // already-deployed plugin binary rendering against a new shell.
    #[derive(serde::Serialize)]
    enum NodeOld {
        Label {
            id: Option<String>,
            text: String,
            classes: Vec<String>,
        },
    }

    let body = encode_body(&NodeOld::Label {
        id: Some("mode".into()),
        text: "sub".into(),
        classes: vec!["dim-label".into()],
    });
    assert!(!contains(&body, b"tooltip"), "an old frame carries no key");
    let decoded: Node = decode_body(&body).expect("decode pre-#957 Label frame");
    assert_eq!(
        decoded,
        Node::Label {
            id: Some("mode".into()),
            text: "sub".into(),
            classes: vec!["dim-label".into()],
            tooltip: None,
        },
        "an absent tooltip defaults to none",
    );
}

#[test]
fn an_older_host_skips_a_tooltip_it_has_never_heard_of() {
    // Forward — the direction that matters for #437. A plugin rebuilt on the new
    // SDK sets a tooltip and talks to a shell that predates the field. Because
    // the encoding is a name-keyed map with no `deny_unknown_fields`, the old
    // decoder *skips* the key and renders the chip exactly as it did before,
    // rather than failing the whole frame. That is why this is an additive
    // change and needs no `VOCAB` bump: an unknown **field** is skipped where an
    // unknown **variant** would kill the decode and crash-loop the session.
    #[derive(serde::Deserialize, PartialEq, Debug)]
    enum NodeOld {
        Label {
            id: Option<String>,
            text: String,
            classes: Vec<String>,
        },
    }

    let body = encode_body(&Node::Label {
        id: Some("mode".into()),
        text: "sub".into(),
        classes: vec![],
        tooltip: Some("Claude bridge · subscription · 18 served, 0 failed".into()),
    });
    assert!(contains(&body, b"tooltip"), "the new frame does carry it");
    let old: NodeOld = decode_body(&body).expect("a pre-#957 host still decodes the frame");
    assert_eq!(
        old,
        NodeOld::Label {
            id: Some("mode".into()),
            text: "sub".into(),
            classes: vec![],
        },
    );
}

// ── List-card layout: Row::spacing, ListBox::dense, Node::Scrolled (#966) ────
//
// Two compat classes in one issue, and the tests are separated along that seam:
// `spacing`/`dense` are **optional fields** (same class as `tooltip` above — no
// `PROTO_VERSION`, no `VOCAB`), while `Scrolled` is an **appended variant** and
// so bumps `VOCAB` and rides the `Hello` negotiation.

fn spaced_row(spacing: u16) -> Node {
    Node::Row {
        id: Some("argus".into()),
        classes: vec!["ts-row".into()],
        spacing,
        children: vec![],
        tooltip: None,
    }
}

fn dense_list(dense: bool) -> Node {
    Node::ListBox {
        id: Some("agents".into()),
        classes: vec!["boxed-list".into()],
        dense,
        children: vec![spaced_row(6)],
    }
}

#[test]
fn row_spacing_and_list_dense_round_trip() {
    for spacing in [0_u16, 6, u16::MAX] {
        let node = spaced_row(spacing);
        let back: Node = decode(&encode(&node)).expect("decode spaced row");
        assert_eq!(node, back, "spacing={spacing} round-trips");
    }
    for dense in [false, true] {
        let node = dense_list(dense);
        let back: Node = decode(&encode(&node)).expect("decode dense list");
        assert_eq!(node, back, "dense={dense} round-trips");
    }
}

#[test]
fn a_default_spacing_or_dense_never_reaches_the_wire() {
    // `skip_serializing_if = "is_default"` is what keeps every already-committed
    // golden fixture byte-identical across #966: a tree that asks for neither
    // encodes exactly as it did before the fields existed. Losing either
    // attribute would silently move `tests/fixtures/plugin_render_v1.hex`.
    assert!(
        !contains(&encode_body(&spaced_row(0)), b"spacing"),
        "a zero row spacing costs no bytes",
    );
    assert!(
        contains(&encode_body(&spaced_row(6)), b"spacing"),
        "…but a set one is named on the wire (named-map encoding)",
    );
    assert!(
        !contains(&encode_body(&dense_list(false)), b"dense"),
        "a non-dense list costs no bytes",
    );
    assert!(
        contains(&encode_body(&dense_list(true)), b"dense"),
        "…but a dense one is named on the wire",
    );
}

#[test]
fn a_pre_966_row_and_list_frame_still_decodes() {
    // Backward: a plugin built before #966 emits `{"Row": { id, classes,
    // children }}` with no `spacing` key at all (and the same for `dense`).
    // `#[serde(default)]` must accept that as the old layout rather than failing
    // the frame — this is what keeps every already-deployed plugin binary
    // rendering against a new shell.
    #[derive(serde::Serialize)]
    enum NodeOld {
        Row {
            id: Option<String>,
            classes: Vec<String>,
            children: Vec<NodeOld>,
        },
        ListBox {
            id: Option<String>,
            classes: Vec<String>,
            children: Vec<NodeOld>,
        },
    }

    let body = encode_body(&NodeOld::ListBox {
        id: Some("agents".into()),
        classes: vec!["boxed-list".into()],
        children: vec![NodeOld::Row {
            id: Some("argus".into()),
            classes: vec!["ts-row".into()],
            children: vec![],
        }],
    });
    assert!(!contains(&body, b"spacing"), "an old frame carries no key");
    assert!(!contains(&body, b"dense"), "an old frame carries no key");
    let decoded: Node = decode_body(&body).expect("decode pre-#966 list frame");
    assert_eq!(
        decoded,
        Node::ListBox {
            id: Some("agents".into()),
            classes: vec!["boxed-list".into()],
            dense: false,
            children: vec![Node::Row {
                id: Some("argus".into()),
                classes: vec!["ts-row".into()],
                spacing: 0,
                children: vec![],
                tooltip: None,
            }],
        },
        "absent keys default to the pre-#966 layout",
    );
}

#[test]
fn an_older_host_skips_the_list_props_it_has_never_heard_of() {
    // Forward — the direction that matters for #437. A plugin rebuilt on the new
    // SDK asks for spacing and a dense list against a shell that predates both
    // fields. The named-map encoding has no `deny_unknown_fields`, so the old
    // decoder *skips* the keys and lays the card out exactly as it did before,
    // rather than failing the whole frame. That is what puts these two on the
    // additive side and `Scrolled` on the other: an unknown **field** is skipped
    // where an unknown **variant** kills the decode and crash-loops the session.
    #[derive(serde::Deserialize, PartialEq, Debug)]
    enum NodeOld {
        Row {
            id: Option<String>,
            classes: Vec<String>,
            children: Vec<NodeOld>,
        },
    }

    let body = encode_body(&spaced_row(6));
    assert!(contains(&body, b"spacing"), "the new frame does carry it");
    let old: NodeOld = decode_body(&body).expect("a pre-#966 host still decodes the frame");
    assert_eq!(
        old,
        NodeOld::Row {
            id: Some("argus".into()),
            classes: vec!["ts-row".into()],
            children: vec![],
        },
    );
}

#[test]
fn scrolled_round_trips_with_its_child() {
    for max_height in [0_u16, 240, u16::MAX] {
        let node = Node::Scrolled {
            id: Some("hive-body".into()),
            max_height,
            classes: vec!["ts-card-scroll".into()],
            child: Box::new(dense_list(true)),
        };
        let back: Node = decode(&encode(&node)).expect("decode viewport");
        assert_eq!(node, back, "max_height={max_height} round-trips");
    }
}

#[test]
fn the_clamp_recurses_through_a_viewport() {
    // `Scrolled` shares the mandatory-single-child clamp arm with
    // `Button`/`Revealer`. Falsified by dropping it from that arm: a `NaN`
    // fraction inside a bounded card then reaches the host unsanitised, and only
    // this assertion notices (the round-trip above passes either way, since
    // `clamp_in_place` is not on the encode path).
    let node = Node::Scrolled {
        id: None,
        max_height: 240,
        classes: vec![],
        child: Box::new(Node::Progress {
            id: Some("p".into()),
            fraction: f64::NAN,
            classes: vec![],
        }),
    }
    .clamped();
    assert_node_floats_are_sane(&node);
}

// ── Sparkline node (#1252) ───────────────────────────────────────────────────

fn sparkline(values: Vec<f32>, max: Option<f32>) -> Node {
    Node::Sparkline {
        id: Some("cpu-history".into()),
        values,
        max,
        classes: vec!["ts-cpu".into()],
    }
}

#[test]
fn sparkline_round_trips_with_and_without_a_fixed_top() {
    for max in [None, Some(1.0_f32), Some(100.0)] {
        let node = sparkline(vec![0.0, 0.25, 0.5, 1.0], max);
        let back: Node = decode(&encode(&node)).expect("decode Sparkline");
        assert_eq!(node, back, "max={max:?} round-trips");
    }
    // An empty line is a legal node — a ring before its first sample.
    let empty = sparkline(Vec::new(), None);
    assert_eq!(empty, decode::<Node>(&encode(&empty)).expect("decode"));
}

/// `max: None` stays off the wire (`skip_serializing_if`), and a frame without
/// the key decodes to `None` — so an auto-scaled line costs no bytes for the
/// field and a hand-rolled client may omit it.
#[test]
fn a_sparkline_without_a_fixed_top_carries_no_max_key() {
    // A hand-rolled client's node that simply never names `max`.
    #[derive(serde::Serialize)]
    enum Hand {
        Sparkline {
            id: Option<String>,
            values: Vec<f32>,
            classes: Vec<String>,
        },
    }

    let auto = encode_body(&sparkline(vec![1.0], None));
    assert!(contains(&auto, b"Sparkline"), "tagged by variant name");
    assert!(contains(&auto, b"values"));
    assert!(!contains(&auto, b"max"), "None is kept off the wire");
    let fixed = encode_body(&sparkline(vec![1.0], Some(1.0)));
    assert!(contains(&fixed, b"max"), "Some rides as a named key");

    // …and the absent key decodes to `None`, not a decode error.
    let hand = encode_body(&Hand::Sparkline {
        id: None,
        values: vec![0.5],
        classes: vec![],
    });
    assert_eq!(
        decode_body::<Node>(&hand).expect("a frame without `max` decodes"),
        Node::Sparkline {
            id: None,
            values: vec![0.5],
            max: None,
            classes: vec![],
        },
    );
}

/// Why the variant is **negotiated** rather than emitted on sight: a pre-#1252
/// host's decoder has no `Sparkline` arm and fails the whole frame on it —
/// #437's reconnect loop, which the `Hello` gate is what prevents.
#[test]
fn an_older_host_cannot_decode_a_sparkline() {
    #[derive(serde::Deserialize, Debug)]
    #[allow(dead_code)]
    enum NodeOld {
        Label {
            id: Option<String>,
            text: String,
            classes: Vec<String>,
        },
    }
    let err = decode_body::<NodeOld>(&encode_body(&sparkline(vec![0.1], Some(1.0))))
        .expect_err("a pre-#1252 host cannot decode the appended variant");
    assert!(
        matches!(err, ProtoError::Decode(_)),
        "the frame fails to decode: {err:?}",
    );
}

/// The two sanitisers, row by row against their docs — each value the drawing
/// code cannot draw is mapped to the one it would have drawn anyway, and every
/// value it can draw is left alone.
#[test]
fn the_sparkline_sanitisers_follow_the_drawing_code() {
    assert_eq!(sane_sparkline_sample(f32::NAN).to_bits(), 0.0_f32.to_bits());
    assert_eq!(
        sane_sparkline_sample(f32::INFINITY).to_bits(),
        f32::MAX.to_bits()
    );
    assert_eq!(
        sane_sparkline_sample(f32::NEG_INFINITY).to_bits(),
        (-f32::MAX).to_bits()
    );
    for finite in [0.0_f32, -0.0, 0.42, -3.0, 1e30, f32::MIN_POSITIVE] {
        assert_eq!(
            sane_sparkline_sample(finite).to_bits(),
            finite.to_bits(),
            "a finite sample passes through: {finite}",
        );
    }

    // Everything `draw_sparkline` would auto-scale on anyway is `None`.
    for auto in [
        None,
        Some(0.0_f32),
        Some(-1.0),
        Some(f32::NAN),
        Some(f32::NEG_INFINITY),
    ] {
        assert_eq!(sane_sparkline_max(auto), None, "{auto:?} auto-scales");
    }
    assert_eq!(sane_sparkline_max(Some(f32::INFINITY)), Some(f32::MAX));
    assert_eq!(sane_sparkline_max(Some(1.0)), Some(1.0));
    assert_eq!(sane_sparkline_max(Some(100.0)), Some(100.0));
}

/// The clamp keeps the **newest** `MAX_SPARKLINE_SAMPLES` (the ones at the
/// end), sanitises every survivor, and is a fixpoint — a clamped line compares
/// equal to itself, which is the dedup property the SDK's `view != last_view`
/// gate needs.
///
/// **Falsified** by `values.truncate(MAX_SPARKLINE_SAMPLES)` in place of the
/// `drain(..excess)` (the head assertion reds — the oldest samples survive), or
/// by dropping the `Sparkline` arm from `clamp_in_place` (the `NaN` survives).
#[test]
fn the_clamp_keeps_the_newest_samples_and_sanitises_them() {
    let total = MAX_SPARKLINE_SAMPLES + 10;
    #[allow(clippy::cast_precision_loss)]
    let mut values: Vec<f32> = (0..total).map(|i| i as f32).collect();
    values[total - 1] = f32::NAN;
    values[total - 2] = f32::INFINITY;
    let clamped = sparkline(values, Some(f32::NAN)).clamped();

    let Node::Sparkline { values, max, .. } = &clamped else {
        panic!("still a sparkline: {clamped:?}");
    };
    assert_eq!(values.len(), MAX_SPARKLINE_SAMPLES);
    assert_eq!(
        values[0].to_bits(),
        10.0_f32.to_bits(),
        "the ten OLDEST samples were dropped"
    );
    assert_eq!(
        values[MAX_SPARKLINE_SAMPLES - 2].to_bits(),
        f32::MAX.to_bits()
    );
    assert_eq!(
        values[MAX_SPARKLINE_SAMPLES - 1].to_bits(),
        0.0_f32.to_bits()
    );
    assert_eq!(*max, None, "a NaN top auto-scales");
    assert_node_floats_are_sane(&clamped);
    assert_eq!(clamped.clone().clamped(), clamped, "fixpoint");
}

/// A sparkline nested in a list card is reached by the same recursion as every
/// other leaf — the container arms need nothing new.
#[test]
fn the_clamp_reaches_a_sparkline_inside_a_card() {
    let card = Node::ListBox {
        id: None,
        classes: vec!["boxed-list".into()],
        dense: false,
        children: vec![Node::Row {
            id: None,
            classes: vec![],
            spacing: 8,
            children: vec![sparkline(vec![f32::NAN, 0.5], None)],
            tooltip: None,
        }],
    }
    .clamped();
    assert_node_floats_are_sane(&card);
    assert_eq!(card.clone().clamped(), card);
}

// ── MultiSparkline node (#1419) ──────────────────────────────────────────────

fn multi(series: Vec<Vec<f32>>, max: Option<f32>) -> Node {
    Node::MultiSparkline {
        id: Some("per-core-load".into()),
        series,
        max,
        classes: vec!["ts-cores".into()],
    }
}

/// `count` series of `len` samples each, series `s` sample `i` holding
/// `s * 10_000 + i` — so a survivor can be told apart by its value, both which
/// series it came from and which end of the window it is.
fn numbered_series(count: usize, len: usize) -> Vec<Vec<f32>> {
    #[allow(clippy::cast_precision_loss)]
    (0..count)
        .map(|s| (0..len).map(|i| (s * 10_000 + i) as f32).collect())
        .collect()
}

#[test]
fn multi_sparkline_round_trips_with_and_without_a_fixed_top() {
    for max in [None, Some(1.0_f32), Some(100.0)] {
        let node = multi(vec![vec![0.0, 0.25], vec![0.5, 1.0]], max);
        let back: Node = decode(&encode(&node)).expect("decode MultiSparkline");
        assert_eq!(node, back, "max={max:?} round-trips");
    }
    // No series at all, and a series with an empty window, are legal nodes —
    // a graph before its first sample, and a core that has not reported yet.
    for series in [Vec::new(), vec![Vec::new(), vec![0.5]]] {
        let node = multi(series, None);
        assert_eq!(node, decode::<Node>(&encode(&node)).expect("decode"));
    }
}

/// `max: None` stays off the wire (`skip_serializing_if`), and a frame without
/// the key decodes to `None` — the `Sparkline` shape, restated for this
/// variant because each carries its own attribute.
///
/// **Falsified** by dropping `skip_serializing_if` from the variant's `max`
/// (the key rides as `nil`), or `#[serde(default)]` (the hand frame fails).
#[test]
fn a_multi_sparkline_without_a_fixed_top_carries_no_max_key() {
    #[derive(serde::Serialize)]
    enum Hand {
        MultiSparkline {
            id: Option<String>,
            series: Vec<Vec<f32>>,
            classes: Vec<String>,
        },
    }

    let auto = encode_body(&multi(vec![vec![1.0]], None));
    assert!(contains(&auto, b"MultiSparkline"), "tagged by variant name");
    assert!(contains(&auto, b"series"));
    assert!(!contains(&auto, b"max"), "None is kept off the wire");
    let fixed = encode_body(&multi(vec![vec![1.0]], Some(1.0)));
    assert!(contains(&fixed, b"max"), "Some rides as a named key");

    let hand = encode_body(&Hand::MultiSparkline {
        id: None,
        series: vec![vec![0.5], vec![0.25]],
        classes: vec![],
    });
    assert_eq!(
        decode_body::<Node>(&hand).expect("a frame without `max` decodes"),
        Node::MultiSparkline {
            id: None,
            series: vec![vec![0.5], vec![0.25]],
            max: None,
            classes: vec![],
        },
    );
}

/// Why the variant is **negotiated**: a shell on generation 7 or 8 — one that
/// decodes `Sparkline` perfectly well — has no `MultiSparkline` arm and fails
/// the whole frame on it, #437's reconnect loop. The old decoder here knows
/// `Sparkline`, and decoding one through it first is what shows the refusal is
/// about this variant, not about a decoder that knows nothing.
///
/// **Falsified** by adding a `MultiSparkline` arm to `NodeOld` (the second
/// decode succeeds).
#[test]
fn an_older_host_cannot_decode_a_multi_sparkline() {
    #[derive(serde::Deserialize, Debug)]
    #[allow(dead_code)]
    enum NodeOld {
        Label {
            id: Option<String>,
            text: String,
            classes: Vec<String>,
        },
        Sparkline {
            id: Option<String>,
            values: Vec<f32>,
            #[serde(default)]
            max: Option<f32>,
            classes: Vec<String>,
        },
    }
    decode_body::<NodeOld>(&encode_body(&sparkline(vec![0.1], Some(1.0))))
        .expect("precondition: the old decoder is a generation-7 one, and reads a Sparkline");
    let err = decode_body::<NodeOld>(&encode_body(&multi(vec![vec![0.1]], Some(1.0))))
        .expect_err("a pre-#1419 host cannot decode the appended variant");
    assert!(
        matches!(err, ProtoError::Decode(_)),
        "the frame fails to decode: {err:?}",
    );
}

/// The float arm: every sample of every series goes through
/// `sane_sparkline_sample` and the top through `sane_sparkline_max` — the
/// `Sparkline` mapping, one series at a time.
///
/// **Falsified** by dropping the per-sample loop from the `MultiSparkline` arm
/// of `clamp_in_place` (the `NaN` survives), or the `max` line (the `NaN` top
/// survives).
#[test]
fn the_multi_sparkline_clamp_sanitises_every_sample_and_the_top() {
    let clamped = multi(
        vec![
            vec![0.5, f32::NAN],
            vec![f32::INFINITY, -1.0, f32::NEG_INFINITY],
        ],
        Some(f32::NAN),
    )
    .clamped();
    let Node::MultiSparkline { series, max, .. } = &clamped else {
        panic!("still a multi-sparkline: {clamped:?}");
    };
    let bits = |line: &[f32]| line.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
    assert_eq!(
        bits(&series[0]),
        bits(&[0.5, 0.0]),
        "a NaN is the bottom rail"
    );
    assert_eq!(
        bits(&series[1]),
        bits(&[f32::MAX, -1.0, -f32::MAX]),
        "the infinities saturate, a finite negative is left alone",
    );
    assert_eq!(*max, None, "a NaN top auto-scales");
    assert_node_floats_are_sane(&clamped);

    let top = |max| match multi(vec![vec![1.0]], max).clamped() {
        Node::MultiSparkline { max, .. } => max,
        other => panic!("{other:?}"),
    };
    assert_eq!(top(Some(f32::INFINITY)), Some(f32::MAX));
    assert_eq!(top(Some(0.0)), None);
    assert_eq!(top(Some(-2.0)), None);
    assert_eq!(top(Some(100.0)), Some(100.0));
}

/// The series cap drops the **last** series — the order is the hue order, so
/// the survivors keep their colours — and leaves the survivors whole.
///
/// **Falsified** by dropping `series.truncate(..)` (259 series survive), or by
/// draining from the front (the first survivor is series 3, not series 0).
#[test]
fn the_multi_sparkline_clamp_drops_the_series_past_the_cap() {
    let clamped = multi(numbered_series(MAX_MULTI_SPARKLINE_SERIES + 3, 2), None).clamped();
    let Node::MultiSparkline { series, .. } = &clamped else {
        panic!("{clamped:?}");
    };
    assert_eq!(series.len(), MAX_MULTI_SPARKLINE_SERIES);
    assert_eq!(series[0], vec![0.0, 1.0], "series 0 survives, whole");
    #[allow(clippy::cast_precision_loss)]
    let last = ((MAX_MULTI_SPARKLINE_SERIES - 1) * 10_000) as f32;
    assert_eq!(
        series[MAX_MULTI_SPARKLINE_SERIES - 1],
        vec![last, last + 1.0],
        "and the last survivor is the last series under the cap",
    );
    assert_node_floats_are_sane(&clamped);
}

/// Each series keeps its **newest** `MAX_SPARKLINE_SAMPLES` — the single
/// line's cap and its keep-the-newest rule, per series — when the graph is
/// under the point cap, and a short series beside a long one is untouched.
///
/// **Falsified** by `line.truncate(keep)` in place of `line.drain(..excess)`
/// (the oldest samples survive).
#[test]
fn the_multi_sparkline_clamp_keeps_each_series_newest_samples() {
    let mut series = numbered_series(2, MAX_SPARKLINE_SAMPLES + 10);
    series.push(vec![7.0, 8.0]);
    let clamped = multi(series, None).clamped();
    let Node::MultiSparkline { series, .. } = &clamped else {
        panic!("{clamped:?}");
    };
    assert_eq!(series.len(), 3);
    for (s, line) in series.iter().take(2).enumerate() {
        assert_eq!(line.len(), MAX_SPARKLINE_SAMPLES);
        #[allow(clippy::cast_precision_loss)]
        let base = (s * 10_000) as f32;
        assert_eq!(
            line[0].to_bits(),
            (base + 10.0).to_bits(),
            "series {s}: the ten OLDEST went"
        );
    }
    assert_eq!(series[2], vec![7.0, 8.0], "a short series is left whole");
}

/// Past the point cap every survivor longer than one common ceiling is
/// trimmed to its newest samples at that ceiling — for these rows, whose
/// lines are all at least that long, `MAX_MULTI_SPARKLINE_POINTS / series` —
/// so the lines keep a common time span; and exactly at the cap nothing is
/// cut.
///
/// **Falsified** by `<` in place of `<=` in `multi_sparkline_keep`'s early
/// return (the uneven graph exactly at the cap has its full line cut — the
/// same boundary mutant, then `>=` for `>`, that the first version of this
/// test, with only even full lines at the boundary, let survive), or by
/// trimming only the longest series (the uneven case past the cap keeps a
/// 700-sample line whole).
#[test]
fn the_point_cap_trims_every_series_evenly() {
    // Exactly at the cap: 64 full lines.
    assert_eq!(
        64 * MAX_SPARKLINE_SAMPLES,
        MAX_MULTI_SPARKLINE_POINTS,
        "precondition: 64 full series are exactly the point cap",
    );
    assert_eq!(
        multi_sparkline_keep(&numbered_series(64, MAX_SPARKLINE_SAMPLES)),
        MAX_SPARKLINE_SAMPLES,
        "at the cap is not past it",
    );
    // …and exactly at the cap with UNEVEN lines: one full line and 64 of 1008
    // samples is 65 536 on the nose, so nothing is cut — treating "at" as
    // "past" would cut the full line. (This row was added when a `>=` mutant
    // survived 64 full lines alone, #1438.)
    let mut at_cap = numbered_series(1, MAX_SPARKLINE_SAMPLES);
    at_cap.extend(numbered_series(64, 1008));
    assert_eq!(
        at_cap.iter().map(Vec::len).sum::<usize>(),
        MAX_MULTI_SPARKLINE_POINTS,
        "precondition: exactly the point cap",
    );
    assert_eq!(multi_sparkline_keep(&at_cap), MAX_SPARKLINE_SAMPLES);
    let Node::MultiSparkline { series, .. } = multi(at_cap.clone(), None).clamped() else {
        unreachable!()
    };
    assert_eq!(series, at_cap, "a graph exactly at the cap is left whole");

    // One series past it: 65 full lines keep 65 536 / 65 = 1008 each.
    let keep = MAX_MULTI_SPARKLINE_POINTS / 65;
    assert_eq!(
        multi_sparkline_keep(&numbered_series(65, MAX_SPARKLINE_SAMPLES)),
        keep
    );
    let clamped = multi(numbered_series(65, MAX_SPARKLINE_SAMPLES), None).clamped();
    let Node::MultiSparkline { series, .. } = &clamped else {
        panic!("{clamped:?}");
    };
    assert!(series.iter().all(|line| line.len() == keep), "an even cut");
    #[allow(clippy::cast_precision_loss)]
    let dropped = (MAX_SPARKLINE_SAMPLES - keep) as f32;
    assert_eq!(
        series[0][0].to_bits(),
        dropped.to_bits(),
        "the oldest samples went"
    );
    assert_eq!(series[0].last().copied(), Some(1023.0), "the newest stayed");
    assert_node_floats_are_sane(&clamped);

    // Uneven: one full line and 99 of 700 samples is 70 324 > 65 536, so every
    // line keeps 655 — the 700-sample ones are cut too, not only the long one.
    let mut uneven = numbered_series(1, MAX_SPARKLINE_SAMPLES);
    uneven.extend(numbered_series(99, 700));
    let keep = MAX_MULTI_SPARKLINE_POINTS / 100;
    assert_eq!(multi_sparkline_keep(&uneven), keep);
    let Node::MultiSparkline { series, .. } = multi(uneven, None).clamped() else {
        unreachable!()
    };
    assert!(series.iter().all(|line| line.len() == keep), "{keep} each");

    // At the series cap, the point cap's share is what every line keeps.
    let full = numbered_series(MAX_MULTI_SPARKLINE_SERIES + 1, MAX_SPARKLINE_SAMPLES);
    assert_eq!(
        multi_sparkline_keep(&full),
        MAX_MULTI_SPARKLINE_POINTS / MAX_MULTI_SPARKLINE_SERIES,
        "the dropped series count toward nothing",
    );
}

/// A series longer than the per-series cap counts toward the point cap **at**
/// the per-series cap, not at its raw length (#1438 review): two 40 000-sample
/// lines are 2 048 drawn samples, nowhere near the point cap, so each keeps
/// its newest `MAX_SPARKLINE_SAMPLES` and never more.
///
/// **Falsified** by summing raw lengths in `multi_sparkline_keep` (the keep
/// becomes 65 536 / 2 = 32 768, and each series leaves the clamp 32× over the
/// per-series cap).
#[test]
fn an_over_long_series_counts_at_the_per_series_cap() {
    let long = numbered_series(2, 40_000);
    assert_eq!(multi_sparkline_keep(&long), MAX_SPARKLINE_SAMPLES);
    let clamped = multi(long, None).clamped();
    let Node::MultiSparkline { series, .. } = &clamped else {
        panic!("{clamped:?}");
    };
    assert!(
        series.iter().all(|l| l.len() == MAX_SPARKLINE_SAMPLES),
        "each keeps its newest {MAX_SPARKLINE_SAMPLES}",
    );
    assert_node_floats_are_sane(&clamped);
}

/// Empty and short series do not starve full ones (#1438 review LOW 4, the
/// two cases it measured): the point cut is the largest common ceiling that
/// fits, so a series counts for the samples it actually draws, not as a full
/// line.
///
/// - 65 full lines beside 191 empty ones keep 1 008 each — what 65 full lines
///   alone keep — not the 256 a division by all 256 series gave.
/// - 64 full lines plus one one-sample series keep 1 023 each — one sample
///   less, the least the cap allows (64 × 1 024 + 1 is one over) — not the
///   1 008 a division by 65 non-empty series would still give.
///
/// **Falsified** by dividing the point cap by the survivor count (the first
/// case keeps 256), or by the non-empty survivor count (the second keeps
/// 1 008).
#[test]
fn empty_and_short_series_do_not_starve_full_ones() {
    let mut sparse = numbered_series(65, MAX_SPARKLINE_SAMPLES);
    sparse.extend(std::iter::repeat_n(Vec::new(), 191));
    assert_eq!(sparse.len(), MAX_MULTI_SPARKLINE_SERIES, "precondition");
    assert_eq!(multi_sparkline_keep(&sparse), 1008);
    let Node::MultiSparkline { series, .. } = multi(sparse, None).clamped() else {
        unreachable!()
    };
    assert!(series[..65].iter().all(|l| l.len() == 1008), "full lines");
    assert!(
        series[65..].iter().all(Vec::is_empty),
        "empty ones stay empty"
    );
    assert!(series.iter().map(Vec::len).sum::<usize>() <= MAX_MULTI_SPARKLINE_POINTS);

    let mut one_more = numbered_series(64, MAX_SPARKLINE_SAMPLES);
    one_more.push(vec![42.0]);
    assert_eq!(multi_sparkline_keep(&one_more), MAX_SPARKLINE_SAMPLES - 1);
    let Node::MultiSparkline { series, .. } = multi(one_more, None).clamped() else {
        unreachable!()
    };
    assert!(
        series[..64]
            .iter()
            .all(|l| l.len() == MAX_SPARKLINE_SAMPLES - 1),
        "each full line loses one sample, its oldest",
    );
    assert_eq!(series[64], vec![42.0], "the short series is kept whole");
    assert_eq!(
        series.iter().map(Vec::len).sum::<usize>(),
        MAX_MULTI_SPARKLINE_POINTS - 63,
        "64 × 1 023 + 1",
    );
}

/// `multi_sparkline_keep` answers the **largest** ceiling that fits, over a
/// table of shapes: its drawn total fits the point cap, and one sample more a
/// line would not (or it is already the per-series cap).
///
/// **Falsified** by an off-by-one in the search (`fits` one short, `over`
/// returned, or a strict `<` that rejects an exact fit — the 128-line row),
/// or by any divisor-based answer on the uneven rows.
#[test]
fn multi_sparkline_keep_is_the_largest_ceiling_that_fits() {
    let drawn = |series: &[Vec<f32>], k: usize| -> usize {
        series
            .iter()
            .take(MAX_MULTI_SPARKLINE_SERIES)
            .map(|s| s.len().min(k))
            .sum()
    };
    let mut shapes: Vec<Vec<Vec<f32>>> = vec![
        Vec::new(),
        numbered_series(64, MAX_SPARKLINE_SAMPLES),
        numbered_series(65, MAX_SPARKLINE_SAMPLES),
        numbered_series(MAX_MULTI_SPARKLINE_SERIES, MAX_SPARKLINE_SAMPLES),
        numbered_series(300, 2_000),
    ];
    // Uneven: lengths 0, 7, 14, … across 256 series.
    shapes.push(
        (0..MAX_MULTI_SPARKLINE_SERIES)
            .map(|s| vec![0.5; (s * 7) % 1_500])
            .collect(),
    );
    // Half full, half 300 samples.
    let mut half = numbered_series(100, MAX_SPARKLINE_SAMPLES);
    half.extend(numbered_series(100, 300));
    shapes.push(half);
    // A ceiling whose total lands **exactly** on the cap inside the search
    // (128 × 512 = 65 536): it fits, so it is the answer, not 511. The rows
    // above only meet the cap exactly at the search's starting bound, which
    // is how a strict `<` in the search first survived this test (#1438).
    let exact = numbered_series(128, MAX_SPARKLINE_SAMPLES);
    assert_eq!(multi_sparkline_keep(&exact), 512, "an exact fit is a fit");
    shapes.push(exact);

    for series in &shapes {
        let k = multi_sparkline_keep(series);
        assert!(k <= MAX_SPARKLINE_SAMPLES, "never past the per-series cap");
        assert!(
            k >= MAX_MULTI_SPARKLINE_POINTS / MAX_MULTI_SPARKLINE_SERIES,
            "never below the series cap's share"
        );
        assert!(drawn(series, k) <= MAX_MULTI_SPARKLINE_POINTS, "fits");
        assert!(
            k == MAX_SPARKLINE_SAMPLES || drawn(series, k + 1) > MAX_MULTI_SPARKLINE_POINTS,
            "the largest that fits: k = {k} for {} series",
            series.len(),
        );
    }
}

/// The clamp is a fixpoint on a trimmed graph (the SDK's pass and the host's
/// must agree), and a legal graph comes through it bit-identical.
#[test]
fn the_multi_sparkline_clamp_is_a_fixpoint_and_leaves_a_legal_graph_alone() {
    let trimmed = multi(numbered_series(300, MAX_SPARKLINE_SAMPLES + 1), Some(1.0)).clamped();
    assert_eq!(trimmed.clone().clamped(), trimmed, "fixpoint");

    let legal = multi(vec![vec![0.0, -0.0, 0.5], vec![1e30, 0.25]], Some(2.0));
    let clamped = legal.clone().clamped();
    assert_eq!(node_float_bits(&clamped), node_float_bits(&legal));
    assert_eq!(clamped, legal);
}

/// The largest graph that survives the caps still fits a frame with room to
/// spare — the spec's "about 320 KiB", measured rather than asserted in prose.
#[test]
fn the_largest_multi_sparkline_fits_a_frame() {
    let biggest = multi(
        numbered_series(
            MAX_MULTI_SPARKLINE_SERIES,
            MAX_MULTI_SPARKLINE_POINTS / MAX_MULTI_SPARKLINE_SERIES,
        ),
        Some(f32::MAX),
    );
    assert_eq!(biggest.clone().clamped(), biggest, "already at every cap");
    let len = encode_body(&biggest).len();
    assert!(
        len < 400 * 1024,
        "{len} B — the caps were sized for ~320 KiB"
    );
    assert!(
        len < MAX_FRAME_LEN / 32,
        "{len} B against {MAX_FRAME_LEN} B"
    );
}

/// A graph nested in a list card is reached by the same recursion as every
/// other leaf.
#[test]
fn the_clamp_reaches_a_multi_sparkline_inside_a_card() {
    let card = Node::ListBox {
        id: None,
        classes: vec!["boxed-list".into()],
        dense: false,
        children: vec![Node::Expander {
            id: "cpu".into(),
            expanded: true,
            header: Box::new(sparkline(vec![0.5], Some(1.0))),
            children: vec![multi(vec![vec![f32::NAN, 0.5]], None)],
            classes: vec![],
            tooltip: None,
        }],
    }
    .clamped();
    assert_node_floats_are_sane(&card);
    assert_eq!(card.clone().clamped(), card);
}

// ── Homogeneous boxes (#1252) ────────────────────────────────────────────────

/// The homogeneous switch is a **class**, so it rides the wire as nothing but
/// one more string in `classes`: a box carrying it round-trips, and a decoder
/// that knows only the pre-#1252 `Box` fields — and refuses any other key —
/// still decodes it. That is the "additive, no `VOCAB` bump, fixtures
/// byte-identical" claim, stated against a decoder rather than asserted.
///
/// The literal is pinned too: host and plugin must spell it identically, and a
/// test derived from the constant cannot see the constant change (#1026).
///
/// **Falsified** by carrying the switch as a `homogeneous` field instead (the
/// strict old decoder refuses the unknown key).
#[test]
fn the_homogeneous_switch_is_a_class_and_adds_no_key() {
    #[derive(serde::Deserialize, Debug)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    enum NodeOld {
        Box {
            id: Option<String>,
            dir: Dir,
            spacing: i32,
            scroll: bool,
            classes: Vec<String>,
            children: Vec<serde::de::IgnoredAny>,
        },
    }

    assert_eq!(HOMOGENEOUS_CLASS, "hytte-homogeneous");
    let columns = Node::Box {
        id: Some("stats-panel".into()),
        dir: Dir::Horizontal,
        spacing: 12,
        scroll: false,
        classes: vec![HOMOGENEOUS_CLASS.into()],
        children: vec![],
        tooltip: None,
    };
    let body = encode_body(&columns);
    assert_eq!(decode_body::<Node>(&body).expect("round-trips"), columns);
    assert!(contains(&body, HOMOGENEOUS_CLASS.as_bytes()));
    let old = decode_body::<NodeOld>(&body).expect("a pre-#1252 decoder sees no new key");
    assert!(
        matches!(&old, NodeOld::Box { classes, .. } if classes == &[HOMOGENEOUS_CLASS.to_owned()]),
        "{old:?}",
    );
}

// ── Slider node + ValueChanged event (#315) ──────────────────────────────────

#[test]
fn slider_node_round_trips() {
    let node = Node::Slider {
        id: "brightness".into(),
        min: 0.0,
        max: 1.0,
        value: 0.42,
        step: 0.05,
        // Exercise the non-default so the field is proven to round-trip.
        enabled: false,
        classes: vec!["ts-slider".into(), "osd".into()],
    };
    let back: Node = decode(&encode(&node)).expect("decode Slider");
    assert_eq!(node, back);
}

#[test]
fn slider_is_name_tagged_and_additive() {
    // `Slider` is a brand-new, externally-tagged variant, so it rides the wire
    // as its bare variant *name* — the property that makes appending it additive
    // (`PROTO_VERSION` stays 1): an older decoder skips an unknown tag rather
    // than mis-decoding an existing variant, and every pre-#315 frame (which
    // can't carry a `Slider`) decodes byte-for-byte unchanged.
    let body = encode_body(&Node::Slider {
        id: "vol".into(),
        min: 0.0,
        max: 100.0,
        value: 30.0,
        step: 1.0,
        enabled: true,
        classes: vec![],
    });
    assert!(contains(&body, b"Slider"), "variant name 'Slider' present");
}

#[test]
fn slider_without_enabled_decodes_old_frame_compat() {
    // A `Slider` frame built before the `enabled` field (an older plugin SDK)
    // carries no `enabled` key. The current decoder must still accept it,
    // defaulting `enabled` to `true` (`#[serde(default)]` + named-map encoding) —
    // so an already-deployed plugin's slider stays interactive, never silently
    // greyed. Modeled as an externally-tagged enum mirroring the pre-field set,
    // so it serializes as `{"Slider": { id, min, max, value, step, classes }}`
    // exactly like an old plugin, and `PROTO_VERSION` stays 1.
    #[derive(serde::Serialize)]
    enum NodeOld {
        Slider {
            id: String,
            min: f64,
            max: f64,
            value: f64,
            step: f64,
            classes: Vec<String>,
        },
    }

    let old = NodeOld::Slider {
        id: "brightness".into(),
        min: 0.0,
        max: 100.0,
        value: 60.0,
        step: 5.0,
        classes: vec!["ts-slider".into()],
    };
    let body = encode_body(&old);
    assert!(
        !contains(&body, b"enabled"),
        "an old frame carries no enabled key"
    );
    let decoded: Node = decode_body(&body).expect("decode pre-enabled Slider frame");
    assert_eq!(
        decoded,
        Node::Slider {
            id: "brightness".into(),
            min: 0.0,
            max: 100.0,
            value: 60.0,
            step: 5.0,
            // Absent `enabled` defaults to an interactive slider.
            enabled: true,
            classes: vec!["ts-slider".into()],
        },
        "absent enabled defaults to true (interactive)",
    );
}

// ── Entry node + Submitted event (#357) ──────────────────────────────────────

#[test]
fn entry_node_round_trips() {
    let node = Node::Entry {
        id: "term-input".into(),
        text: "ls -la".into(),
        placeholder: "type a command…".into(),
        classes: vec!["monospace".into()],
    };
    let back: Node = decode(&encode(&node)).expect("decode Entry");
    assert_eq!(node, back);
}

#[test]
fn entry_is_name_tagged_and_additive() {
    // `Entry` is a brand-new, externally-tagged variant, so it rides the wire
    // as its bare variant *name* — the property that makes appending it additive
    // (`PROTO_VERSION` stays 1): an older decoder skips an unknown tag rather
    // than mis-decoding an existing variant, and every pre-#357 frame (which
    // can't carry an `Entry`) decodes byte-for-byte unchanged.
    assert_eq!(
        PROTO_VERSION, 1,
        "appending a variant must not bump the proto"
    );
    let body = encode_body(&Node::Entry {
        id: "in".into(),
        text: String::new(),
        placeholder: String::new(),
        classes: vec![],
    });
    assert!(contains(&body, b"Entry"), "variant name 'Entry' present");
}

#[test]
fn submitted_event_round_trips() {
    // The paired host→plugin event. Like `ValueChanged` (#315), it is opt-in
    // *by vocabulary* (#305): the host only addresses an `Event` at a node the
    // plugin itself rendered, and a plugin built against a pre-#357 proto can't
    // emit a `Node::Entry` — so it can never be the target of a `Submitted` and
    // never has to decode the unknown variant. On the wire it is just another
    // name-tagged `EventKind` variant carrying its `text`.
    let msg = HostMsg::Event {
        node: "term-input".into(),
        kind: EventKind::Submitted {
            text: "caw --help".into(),
        },
        output: None,
    };
    let back: HostMsg = decode(&encode(&msg)).expect("decode Submitted event");
    assert_eq!(msg, back);
    assert!(
        contains(
            &encode_body(&EventKind::Submitted { text: "x".into() }),
            b"Submitted"
        ),
        "variant name 'Submitted' rides the wire (appending it is additive)",
    );
}

#[test]
fn value_changed_event_round_trips() {
    // The paired host→plugin event. It only reaches a plugin that rendered a
    // `Slider` (the structural opt-in of #305/#315), but on the wire it is just
    // another name-tagged `EventKind` variant carrying its `value`.
    let msg = HostMsg::Event {
        node: "brightness".into(),
        kind: EventKind::ValueChanged { value: 0.375 },
        output: None,
    };
    let back: HostMsg = decode(&encode(&msg)).expect("decode ValueChanged event");
    assert_eq!(msg, back);
    assert!(
        contains(
            &encode_body(&EventKind::ValueChanged { value: 0.5 }),
            b"ValueChanged"
        ),
        "variant name 'ValueChanged' rides the wire (appending it is additive)",
    );
}

// ── RaiseOsd effect (#236) ───────────────────────────────────────────────────

#[test]
fn raise_osd_is_name_tagged_and_additive() {
    // `RaiseOsd` is a brand-new, externally-tagged `Effect` variant, so it rides
    // the wire as its bare variant *name* — the property that makes appending it
    // additive: an older decoder skips an unknown tag rather than mis-decoding an
    // existing variant, and every pre-#236 frame (which can't carry a `RaiseOsd`)
    // decodes byte-for-byte unchanged. So `PROTO_VERSION` stays put.
    assert_eq!(
        PROTO_VERSION, 1,
        "appending a variant must not bump the proto"
    );

    let body = encode_body(&Effect::RaiseOsd {
        title: "Leave now".into(),
        body: "S9 · Spandau · 16:05".into(),
        icon: Some("appointment-soon-symbolic".into()),
    });
    assert!(
        contains(&body, b"RaiseOsd"),
        "variant name 'RaiseOsd' present"
    );

    // Round-trips both the named-icon and the host-default (`None`) icon path.
    for icon in [Some("appointment-soon-symbolic".to_owned()), None] {
        let effect = Effect::RaiseOsd {
            title: "Leave soon".into(),
            body: "S9 · Spandau · 16:05".into(),
            icon,
        };
        let back: Effect = decode(&encode(&effect)).expect("decode RaiseOsd");
        assert_eq!(effect, back);
    }
}

// ── Notify effect (#406) ─────────────────────────────────────────────────────

#[test]
fn notify_is_name_tagged_and_additive() {
    // `Notify` is a brand-new, externally-tagged `Effect` variant, so it rides
    // the wire as its bare variant *name* — the property that makes appending it
    // additive: an older decoder skips an unknown tag rather than mis-decoding an
    // existing variant, and every pre-#406 frame (which can't carry a `Notify`)
    // decodes byte-for-byte unchanged. So `PROTO_VERSION` stays put.
    assert_eq!(
        PROTO_VERSION, 1,
        "appending a variant must not bump the proto"
    );

    let body = encode_body(&Effect::Notify {
        summary: "Timer done".into(),
        body: "25:00 timer finished".into(),
    });
    assert!(contains(&body, b"Notify"), "variant name 'Notify' present");

    let effect = Effect::Notify {
        summary: "Timer done".into(),
        body: "Your 5:00 break is up".into(),
    };
    let back: Effect = decode(&encode(&effect)).expect("decode Notify");
    assert_eq!(effect, back);
}

#[test]
fn notify_capability_is_name_tagged() {
    // The paired manifest capability (#406) that gates the effect. Like every
    // other `Capability` it rides the wire as its bare variant name, so a
    // manifest requesting it round-trips and appending it is additive.
    let mut m = sample_manifest();
    m.capabilities = vec![Capability::Notify];
    let back: Manifest = decode(&encode(&m)).expect("decode manifest with Notify cap");
    assert_eq!(m, back);
    assert!(
        contains(&encode_body(&Capability::Notify), b"Notify"),
        "capability name 'Notify' rides the wire",
    );
}

// ── Consent (#487 phase 1b) ──────────────────────────────────────────────────

#[test]
fn request_consent_effect_is_name_tagged_and_additive() {
    // `RequestConsent` is a brand-new, externally-tagged `Effect` variant, so it
    // rides the wire as its bare variant *name* — the property that makes
    // appending it additive: an older decoder skips an unknown tag rather than
    // mis-decoding an existing variant, and every pre-1b frame decodes byte-for-
    // byte unchanged. So `PROTO_VERSION` stays put.
    assert_eq!(
        PROTO_VERSION, 1,
        "appending a variant must not bump the proto"
    );

    let effect = Effect::RequestConsent {
        request_id: 42,
        agent: "claude".into(),
        datasource: "departures".into(),
        scope: "*".into(),
        detail: "next S-Bahn departures".into(),
        choices: ConsentChoices::Grant,
    };
    let body = encode_body(&effect);
    assert!(
        contains(&body, b"RequestConsent"),
        "variant name 'RequestConsent' present"
    );
    let back: Effect = decode(&encode(&effect)).expect("decode RequestConsent");
    assert_eq!(effect, back);
}

/// #947 P3's appended field, on the [`Effect::RunCommand`] `detached`
/// precedent: `#[serde(default, skip_serializing_if = …)]`, so the four-button
/// frame is **byte-identical** to the one a pre-#947 plugin emitted and the
/// two-button one is the only frame that carries the key at all.
///
/// This is what makes the addition additive without a
/// [`VOCAB`](hytte_plugin_proto::VOCAB) bump (the crate root: "a defaulted
/// *field* is not a variant"): an older host skips an unknown **key** in a
/// named map, where it would fail the whole body on an unknown **variant tag**.
///
/// Falsification: drop the `skip_serializing_if` and the first assertion goes
/// red — and so does `golden.rs`'s committed `effect_*` fixture, which is the
/// same claim pinned in bytes.
#[test]
fn the_consent_choice_set_is_an_additive_skipped_field() {
    let grant = Effect::RequestConsent {
        request_id: 42,
        agent: "claude".into(),
        datasource: "departures".into(),
        scope: "*".into(),
        detail: "next S-Bahn departures".into(),
        choices: ConsentChoices::Grant,
    };
    let grant_body = encode_body(&grant);
    assert!(
        !contains(&grant_body, b"choices"),
        "the default choice set must not reach the wire at all"
    );

    let approval = Effect::RequestConsent {
        request_id: 42,
        agent: "trollshell-choom".into(),
        datasource: String::new(),
        scope: "merge a reviewed config PR".into(),
        detail: "PR 12: bump the meta flake".into(),
        choices: ConsentChoices::Approval,
    };
    let approval_body = encode_body(&approval);
    assert!(
        contains(&approval_body, b"choices") && contains(&approval_body, b"Approval"),
        "the two-button card names itself on the wire"
    );
    let back: Effect = decode(&encode(&approval)).expect("decode the approval card");
    assert_eq!(approval, back);

    // And the direction that matters for an older *plugin* meeting a newer
    // host's echo, or a newer host meeting an older plugin's frame: a body with
    // no `choices` key decodes to the four-button card, never to a failure.
    assert_eq!(
        decode::<Effect>(&encode(&grant)).expect("a keyless body decodes"),
        grant,
    );
    assert_eq!(
        PROTO_VERSION, 1,
        "appending a defaulted field must not bump the proto"
    );
}

#[test]
fn consent_capability_is_name_tagged() {
    // The paired manifest capability (#487) that gates the effect *and* is the
    // #305 opt-in for the `ConsentDecision` push. Like every other `Capability`
    // it rides the wire as its bare variant name, so a manifest requesting it
    // round-trips and appending it is additive.
    let mut m = sample_manifest();
    m.capabilities = vec![Capability::Consent];
    let back: Manifest = decode(&encode(&m)).expect("decode manifest with Consent cap");
    assert_eq!(m, back);
    assert!(
        contains(&encode_body(&Capability::Consent), b"Consent"),
        "capability name 'Consent' rides the wire",
    );
}

#[test]
fn consent_decision_push_round_trips_every_variant() {
    // The paired host→plugin push (#487): a `HostMsg::ConsentDecision` carrying
    // each of the four decisions round-trips, and both the variant name and the
    // decision names ride the wire (name-tagged → appending is additive).
    assert!(
        contains(
            &encode_body(&HostMsg::ConsentDecision {
                request_id: 1,
                decision: ConsentDecision::Deny,
            }),
            b"ConsentDecision"
        ),
        "variant name 'ConsentDecision' rides the wire",
    );
    for (decision, name) in [
        (ConsentDecision::AllowOnce, b"AllowOnce".as_slice()),
        (ConsentDecision::AllowSession, b"AllowSession"),
        (ConsentDecision::AllowAlways, b"AllowAlways"),
        (ConsentDecision::Deny, b"Deny"),
    ] {
        let msg = HostMsg::ConsentDecision {
            request_id: 7,
            decision,
        };
        let back: HostMsg = decode(&encode(&msg)).expect("decode ConsentDecision");
        assert_eq!(msg, back, "{decision:?} round-trips");
        assert!(
            contains(&encode_body(&decision), name),
            "decision name rides the wire",
        );
    }
}

// ── Datasource protocol (#509) ───────────────────────────────────────────────

#[test]
fn datasource_effects_are_name_tagged_and_additive() {
    // The two new `Effect` variants ride the wire as their bare variant *names*,
    // so appending them is additive and `PROTO_VERSION` stays 1.
    assert_eq!(
        PROTO_VERSION, 1,
        "appending a variant must not bump the proto"
    );

    let query = Effect::DatasourceQuery {
        request_id: 1,
        provider: "departures".into(),
        scope: "next".into(),
        params: r#"{"limit":5}"#.into(),
    };
    assert!(
        contains(&encode_body(&query), b"DatasourceQuery"),
        "variant name 'DatasourceQuery' rides the wire",
    );
    assert_eq!(
        query,
        decode::<Effect>(&encode(&query)).expect("decode DatasourceQuery"),
    );

    let result = Effect::DatasourceResult {
        request_id: 1,
        outcome: DatasourceOutcome::Ready("payload".into()),
    };
    assert!(contains(&encode_body(&result), b"DatasourceResult"));
    assert_eq!(
        result,
        decode::<Effect>(&encode(&result)).expect("decode DatasourceResult"),
    );
}

#[test]
fn datasource_outcome_round_trips_every_shape() {
    // The success payload and each host-/provider-sourced error kind survive the
    // round-trip, and the error names ride the wire (name-tagged → additive).
    let cases = [
        DatasourceOutcome::Ready(r#"{"ok":true}"#.into()),
        DatasourceOutcome::Failed {
            error: DatasourceError::NotFound,
            message: "no provider".into(),
        },
        DatasourceOutcome::Failed {
            error: DatasourceError::ScopeDenied,
            message: "scope not served".into(),
        },
        DatasourceOutcome::Failed {
            error: DatasourceError::Timeout,
            message: "no answer".into(),
        },
        DatasourceOutcome::Failed {
            error: DatasourceError::Provider,
            message: "upstream failed".into(),
        },
    ];
    for outcome in cases {
        let msg = HostMsg::DatasourceResult {
            request_id: 7,
            outcome: outcome.clone(),
        };
        assert_eq!(
            msg,
            decode::<HostMsg>(&encode(&msg)).expect("decode DatasourceResult"),
            "{outcome:?} round-trips",
        );
    }
    for name in [
        b"NotFound".as_slice(),
        b"ScopeDenied",
        b"Timeout",
        b"Provider",
    ] {
        let outcome = DatasourceOutcome::Failed {
            error: match name {
                b"NotFound" => DatasourceError::NotFound,
                b"ScopeDenied" => DatasourceError::ScopeDenied,
                b"Timeout" => DatasourceError::Timeout,
                _ => DatasourceError::Provider,
            },
            message: String::new(),
        };
        assert!(
            contains(&encode_body(&outcome), name),
            "error name rides the wire",
        );
    }
}

#[test]
fn datasource_capabilities_and_provides_are_additive() {
    // The two new caps ride the wire as bare names, and the `provides` field is an
    // additive, skip-when-empty manifest field: a non-provider manifest is
    // byte-identical to a pre-#509 one, and a provider's round-trips.
    for cap in [Capability::DatasourceQuery, Capability::DatasourceProvider] {
        let mut m = sample_manifest();
        m.capabilities = vec![cap];
        assert_eq!(m, decode::<Manifest>(&encode(&m)).expect("decode cap"));
    }

    // A non-provider's `provides` is empty and skipped on the wire → byte-identical
    // to a pre-#509 manifest that never had the field.
    let plain = sample_manifest();
    assert_eq!(
        plain.provides,
        [] as [hytte_plugin_proto::ProvidedDatasource; 0]
    );
    assert!(
        !contains(&encode_body(&plain), b"provides"),
        "an empty `provides` is skipped on the wire",
    );

    // A provider's manifest round-trips carrying its provided datasources + cap.
    let mut provider = sample_manifest();
    provider.capabilities = vec![Capability::DatasourceProvider];
    provider.provides = vec![
        ProvidedDatasource::new("departures", vec!["next".into()]),
        ProvidedDatasource::new("weather", vec!["current".into()]),
    ];
    let back: Manifest = decode(&encode(&provider)).expect("decode provider manifest");
    assert_eq!(provider, back);
    assert!(back.provides[0].serves_scope("next"));
    assert!(!back.provides[0].serves_scope("nope"));
}

// ── Plugin panel + PluginSelf page (#349 PR2) ────────────────────────────────

#[test]
fn page_pluginself_round_trips_and_is_name_tagged() {
    // `PluginSelf` is a brand-new, externally-tagged `Page` variant, so it rides
    // the wire as its bare variant *name* — the property that makes appending it
    // additive: an older decoder skips an unknown tag rather than mis-decoding an
    // existing variant, so `PROTO_VERSION` stays 1.
    assert_eq!(
        PROTO_VERSION, 1,
        "appending a variant must not bump the proto"
    );

    let effect = Effect::OpenPage(Page::PluginSelf);
    let back: Effect = decode(&encode(&effect)).expect("decode OpenPage(PluginSelf)");
    assert_eq!(effect, back);

    let body = encode_body(&effect);
    assert!(
        contains(&body, b"PluginSelf"),
        "variant name 'PluginSelf' rides the wire",
    );
}

#[test]
fn render_with_panel_round_trips() {
    // A `Render` carrying a distinct `panel` tree (a second, independent `Node`)
    // survives the round-trip alongside its chip tree and effects.
    let msg = PluginMsg::Render {
        tree: sample_tree(),
        panel: Some(Box::new(Node::Label {
            id: Some("panel-lbl".into()),
            text: "panel body".into(),
            classes: vec![],
            tooltip: None,
        })),
        effects: vec![Effect::OpenPage(Page::PluginSelf)],
        hidden_on: Vec::new(),
    };
    let back: PluginMsg = decode(&encode(&msg)).expect("decode panel-bearing Render");
    assert_eq!(msg, back);
}

#[test]
fn render_without_panel_stays_off_the_wire() {
    // `panel: None` must NOT put a `panel` key on the wire
    // (`skip_serializing_if = "Option::is_none"`), so a panel-less frame is
    // byte-identical to a pre-PR2 frame and `PROTO_VERSION` stays 1.
    let msg = PluginMsg::Render {
        tree: sample_tree(),
        panel: None,
        effects: vec![],
        hidden_on: Vec::new(),
    };
    let body = encode_body(&msg);
    assert!(
        !contains(&body, b"panel"),
        "an absent panel carries no panel key",
    );
}

#[test]
fn render_without_panel_decodes_old_frame_compat() {
    // A `Render` frame built before PR2 has no `panel` key. The current decoder
    // must still accept it, defaulting `panel` to `None` (`#[serde(default)]` +
    // named-map encoding) — the backward-compat guarantee that keeps an
    // already-deployed panel-less plugin rendering. Modeled as an
    // externally-tagged enum mirroring the pre-PR2 field set, so it serializes as
    // `{"Render": { tree, effects }}` exactly like an old plugin.
    #[derive(serde::Serialize)]
    enum PluginMsgOld {
        Render { tree: Node, effects: Vec<Effect> },
    }

    let old = PluginMsgOld::Render {
        tree: sample_tree(),
        effects: vec![Effect::OpenPage(Page::Media)],
    };
    let body = encode_body(&old);
    assert!(
        !contains(&body, b"panel"),
        "an old frame carries no panel key",
    );
    let decoded: PluginMsg = decode_body(&body).expect("decode pre-PR2 Render frame");
    assert_eq!(
        decoded,
        PluginMsg::Render {
            tree: sample_tree(),
            // Absent `panel` defaults to None (no plugin panel).
            panel: None,
            effects: vec![Effect::OpenPage(Page::Media)],
            hidden_on: Vec::new(),
        },
        "absent panel defaults to None",
    );
}

// ── Per-screen visibility: Render.hidden_on / Event.output (#1050) ───────────

#[test]
fn render_with_hidden_on_round_trips() {
    // A `Render` naming the outputs its card is hidden on survives the
    // round-trip with the list intact, order included — the host compares
    // connector names exactly, so a re-ordering or de-duplicating encoder would
    // be a wire change, not a cosmetic one.
    let msg = PluginMsg::Render {
        tree: sample_tree(),
        panel: None,
        effects: vec![],
        hidden_on: vec!["DP-2".into(), "HDMI-A-1".into(), "eDP-1".into()],
    };
    let back: PluginMsg = decode(&encode(&msg)).expect("decode hidden_on-bearing Render");
    assert_eq!(msg, back);

    let body = encode_body(&msg);
    assert!(
        contains(&body, b"hidden_on") && contains(&body, b"HDMI-A-1"),
        "the field name and every connector ride the wire",
    );
}

#[test]
fn render_without_hidden_on_stays_off_the_wire() {
    // An empty `hidden_on` must NOT put a `hidden_on` key on the wire
    // (`skip_serializing_if = "Vec::is_empty"`), which is the whole compat
    // argument: a frame that does not use the field is byte-identical to a
    // pre-#1050 one, so `PROTO_VERSION` stays 1 and `VOCAB` does not move.
    // `golden_bytes_are_pinned` proves the same thing against ten committed
    // fixtures; this proves the *mechanism*.
    let msg = PluginMsg::Render {
        tree: sample_tree(),
        panel: None,
        effects: vec![],
        hidden_on: Vec::new(),
    };
    let body = encode_body(&msg);
    assert!(
        !contains(&body, b"hidden_on"),
        "an empty hidden_on carries no hidden_on key",
    );
}

#[test]
fn render_without_hidden_on_decodes_old_frame_compat() {
    // A `Render` frame built before #1050 has no `hidden_on` key. The current
    // decoder must still accept it, defaulting to the empty list — i.e. "hidden
    // nowhere", which is exactly the pre-#1050 mirror-onto-every-monitor
    // behaviour. Modeled as an externally-tagged enum mirroring the pre-#1050
    // field set, so it serializes as `{"Render": { tree, panel, effects }}`
    // exactly like an already-deployed plugin.
    #[derive(serde::Serialize)]
    enum PluginMsgOld {
        Render {
            tree: Node,
            #[serde(skip_serializing_if = "Option::is_none")]
            panel: Option<Node>,
            effects: Vec<Effect>,
        },
    }

    let old = PluginMsgOld::Render {
        tree: sample_tree(),
        panel: None,
        effects: vec![Effect::OpenPage(Page::Media)],
    };
    let body = encode_body(&old);
    assert!(
        !contains(&body, b"hidden_on"),
        "an old frame carries no hidden_on key",
    );
    let decoded: PluginMsg = decode_body(&body).expect("decode pre-#1050 Render frame");
    assert_eq!(
        decoded,
        PluginMsg::Render {
            tree: sample_tree(),
            panel: None,
            effects: vec![Effect::OpenPage(Page::Media)],
            // Absent `hidden_on` defaults to "hidden on no output".
            hidden_on: Vec::new(),
        },
        "absent hidden_on defaults to the empty list",
    );
}

#[test]
fn an_older_plugin_skips_hidden_on_rather_than_failing() {
    // The mirror of the test above, and the half that actually justifies "no
    // `VOCAB` bump": a plugin built *before* #1050 must survive receiving a
    // frame that carries the new key. An unknown *field* in a named map is
    // skipped by `rmp-serde`; an unknown *variant tag* would fail the whole
    // body. That asymmetry is the rule cited in the crate root, so it is pinned
    // here rather than asserted in prose.
    //
    // (`hidden_on` is plugin → host, so the peer that meets an unexpected key is
    // an older *host*; the decoder is the same one either way. The mirror enum
    // stands in for that host's `PluginMsg`.)
    #[derive(serde::Deserialize, Debug, PartialEq)]
    enum PluginMsgOld {
        Render {
            tree: Node,
            #[serde(default)]
            panel: Option<Node>,
            effects: Vec<Effect>,
        },
    }

    let new = PluginMsg::Render {
        tree: sample_tree(),
        panel: None,
        effects: vec![],
        hidden_on: vec!["DP-2".into()],
    };
    let body = encode_body(&new);
    assert!(
        contains(&body, b"hidden_on"),
        "precondition: the frame really does carry the new key",
    );
    let old: PluginMsgOld =
        decode_body(&body).expect("a pre-#1050 host skips the unknown hidden_on key");
    let PluginMsgOld::Render { tree, .. } = old;
    assert_eq!(
        tree,
        sample_tree(),
        "and still decodes the rest of the frame it does understand",
    );
}

#[test]
fn event_with_output_round_trips() {
    // The host→plugin half: the connector of the monitor whose copy of the card
    // produced the interaction, across all four event kinds — `output` is
    // orthogonal to `kind`, and nothing may special-case one of them.
    for kind in [
        EventKind::Click,
        EventKind::Scroll { dx: 0.0, dy: -1.5 },
        EventKind::ValueChanged { value: 0.62 },
        EventKind::Submitted {
            text: "caw --help".into(),
        },
    ] {
        let msg = HostMsg::Event {
            node: "chip".into(),
            kind,
            output: Some("DP-2".into()),
        };
        let back: HostMsg = decode(&encode(&msg)).expect("decode output-bearing Event");
        assert_eq!(back, msg);
    }
}

#[test]
fn event_without_output_stays_off_the_wire() {
    // `output: None` must NOT put an `output` key on the wire, so an
    // unattributable event (the drawer panel, which has no monitor in scope) is
    // byte-identical to a pre-#1050 `Event`.
    let msg = HostMsg::Event {
        node: "chip".into(),
        kind: EventKind::Click,
        output: None,
    };
    let body = encode_body(&msg);
    assert!(
        !contains(&body, b"output"),
        "an absent output carries no output key",
    );
}

#[test]
fn event_without_output_decodes_old_frame_compat() {
    // An `Event` frame built before #1050 has no `output` key; the current
    // decoder defaults it to `None` ("the host could not attribute this to a
    // screen"), which is what every pre-#1050 event effectively was.
    #[derive(serde::Serialize)]
    enum HostMsgOld {
        Event { node: NodeId, kind: EventKind },
    }

    let body = encode_body(&HostMsgOld::Event {
        node: "chip".into(),
        kind: EventKind::Click,
    });
    assert!(
        !contains(&body, b"output"),
        "an old frame carries no output key",
    );
    let decoded: HostMsg = decode_body(&body).expect("decode pre-#1050 Event frame");
    assert_eq!(
        decoded,
        HostMsg::Event {
            node: "chip".into(),
            kind: EventKind::Click,
            output: None,
        },
        "absent output defaults to None",
    );
}

#[test]
fn an_older_plugin_skips_event_output_rather_than_failing() {
    // The #305 question for a host→plugin addition: does an old plugin survive
    // receiving it? For a *field* the answer is yes by construction — it is
    // skipped, not decoded — which is why this needs no `StateKey`/`Capability`
    // send-gate the way an appended `HostMsg` **variant** does. Pinned, because
    // that argument is the entire reason this shipped as a field.
    #[derive(serde::Deserialize, Debug, PartialEq)]
    enum HostMsgOld {
        Event { node: NodeId, kind: EventKind },
    }

    let body = encode_body(&HostMsg::Event {
        node: "chip".into(),
        kind: EventKind::Click,
        output: Some("DP-2".into()),
    });
    assert!(
        contains(&body, b"output"),
        "precondition: the frame really does carry the new key",
    );
    let old: HostMsgOld =
        decode_body(&body).expect("a pre-#1050 plugin skips the unknown output key");
    assert_eq!(
        old,
        HostMsgOld::Event {
            node: "chip".into(),
            kind: EventKind::Click,
        },
        "and still decodes the rest of the frame it does understand",
    );
}

#[test]
fn the_per_screen_fields_bump_no_vocabulary_generation() {
    // #1050 adds two defaulted **fields**, not variants. The crate root's rule
    // ("appending a wire variant ⇒ bump `VOCAB`") therefore does not fire, and
    // the counter must not have moved for them. Pinned as an equality against
    // the newest *variant* generation (`MULTI_SPARKLINE_VOCAB`, #1419) rather
    // than a bare literal: a later PR that legitimately appends a variant bumps
    // both together and this stays green, while a reflexive `VOCAB += 1` for a
    // field addition — the mistake this test exists to catch — turns it red.
    // The pin moved here from `OPEN_URI_VOCAB` when #1158 appended the next
    // variant, as that const's own doc said it would, on from
    // `SIDEBAR_RIGHT_VOCAB` when #1252 appended the one after, on from
    // `SPARKLINE_VOCAB` with #1427, and on from `PAGE_VISIBLE_VOCAB` with #1419.
    assert_eq!(
        VOCAB, MULTI_SPARKLINE_VOCAB,
        "#1050's fields must not have advanced VOCAB past the newest appended variant",
    );
    assert_eq!(
        PROTO_VERSION, 1,
        "…nor PROTO_VERSION: a defaulted field is additive",
    );
}

// ── Pixels node ──────────────────────────────────────────────────────────────

#[test]
fn pixels_node_round_trips() {
    // Exercise a non-default `scale` so the #358 field is proven to round-trip.
    let node = Node::Pixels {
        id: Some("lcd".into()),
        width: 4,
        height: 2,
        data: (0u8..32).collect(), // 4*2*4
        scale: 3,
        classes: vec!["ts-lcd".into()],
    };
    let back: Node = decode(&encode(&node)).expect("decode Pixels");
    assert_eq!(node, back);
}

#[test]
fn pixels_data_is_one_binary_blob() {
    // Baseline: a bare `Vec<u8>` WITHOUT serde_bytes serializes as a per-byte
    // int array (~2× for bytes >= 0x80) — the bloat serde_bytes exists to avoid.
    #[derive(serde::Serialize)]
    struct NaiveArray {
        data: Vec<u8>,
    }

    // Bytes >= 0x80 cost 2 bytes each as a MessagePack int array but 1 byte each
    // as a `bin` blob, so all-0xFF is the worst case for a bare `Vec<u8>`.
    let data = vec![0xFFu8; 1024];
    let naive = encode_body(&NaiveArray { data: data.clone() });

    // The real node routes `data` through serde_bytes → one MessagePack `bin`.
    let node = Node::Pixels {
        id: None,
        width: 16,
        height: 16,
        data: data.clone(),
        scale: 1,
        classes: vec![],
    };
    let body = encode_body(&node);

    assert!(
        body.len() < data.len() + 128,
        "Pixels body carries the buffer as one compact blob ({} B for a {} B buffer)",
        body.len(),
        data.len(),
    );
    assert!(
        naive.len() > body.len() * 3 / 2,
        "the int-array encoding ({} B) is far larger than the serde_bytes blob ({} B)",
        naive.len(),
        body.len(),
    );
}

#[test]
fn pixels_with_mismatched_len_still_round_trips() {
    // The proto layer is deliberately permissive: it does NOT enforce the
    // `width*height*4` invariant, so one malformed node decodes cleanly and can
    // never drop the whole connection. Enforcement lives at the host trust
    // boundary (`to_ui_node`), which degrades to rendering nothing + a warning.
    let node = Node::Pixels {
        id: None,
        width: 10,
        height: 10,
        data: vec![0, 1, 2], // 3 bytes, not 400
        scale: 1,
        classes: vec![],
    };
    let back: Node = decode(&encode(&node)).expect("permissive decode of a bad-size Pixels");
    assert_eq!(node, back);
}

#[test]
fn pixels_without_scale_decodes_old_frame_compat() {
    // A `Pixels` frame built before #358 has no `scale` key. The current
    // decoder must still accept it, defaulting `scale` to `1`
    // (`#[serde(default = …)]` + named-map encoding) — the backward-compat
    // guarantee that keeps an already-deployed plugin's LCD at its pre-#358
    // 1× size. Modeled as an externally-tagged enum mirroring the pre-#358
    // field set, so it serializes as `{"Pixels": { id, width, height, data,
    // classes }}` exactly like an old plugin, and `PROTO_VERSION` stays 1.
    #[derive(serde::Serialize)]
    enum NodeOld {
        Pixels {
            id: Option<String>,
            width: u32,
            height: u32,
            #[serde(with = "serde_bytes")]
            data: Vec<u8>,
            classes: Vec<String>,
        },
    }

    let old = NodeOld::Pixels {
        id: Some("lcd".into()),
        width: 1,
        height: 1,
        data: vec![10, 20, 30, 255],
        classes: vec!["ts-lcd".into()],
    };
    let body = encode_body(&old);
    assert!(
        !contains(&body, b"scale"),
        "an old frame carries no scale key"
    );
    let decoded: Node = decode_body(&body).expect("decode pre-#358 Pixels frame");
    assert_eq!(
        decoded,
        Node::Pixels {
            id: Some("lcd".into()),
            width: 1,
            height: 1,
            data: vec![10, 20, 30, 255],
            // Absent `scale` defaults to the buffer's natural 1× size.
            scale: 1,
            classes: vec!["ts-lcd".into()],
        },
        "absent scale defaults to 1",
    );
}

#[test]
fn pixels_with_scale_is_skipped_by_an_old_decoder_forward_compat() {
    // The reverse direction the issue flags explicitly: a NEW plugin frame
    // carrying the `scale` key hits an OLD host built before #358. The old
    // decoder must *skip* the unknown field (named-map encoding + serde's
    // default ignore-unknown-fields) rather than erroring and killing the
    // session — so `scale` can ship without gating emission on the Register
    // handshake. Modeled with a pre-#358 replica of the variant deriving
    // `Deserialize`, fed the real current encoding.
    #[derive(Debug, PartialEq, serde::Deserialize)]
    enum NodeOld {
        Pixels {
            id: Option<String>,
            width: u32,
            height: u32,
            #[serde(with = "serde_bytes")]
            data: Vec<u8>,
            classes: Vec<String>,
        },
    }

    let new = Node::Pixels {
        id: Some("lcd".into()),
        width: 1,
        height: 1,
        data: vec![10, 20, 30, 255],
        scale: 2,
        classes: vec!["ts-lcd".into()],
    };
    let body = encode_body(&new);
    assert!(contains(&body, b"scale"), "the new frame carries scale");
    let decoded: NodeOld = decode_body(&body).expect("old decoder skips the unknown scale field");
    assert_eq!(
        decoded,
        NodeOld::Pixels {
            id: Some("lcd".into()),
            width: 1,
            height: 1,
            data: vec![10, 20, 30, 255],
            classes: vec!["ts-lcd".into()],
        },
        "an old host renders the same buffer at its 1× default",
    );
}

// ── Proto exact-match rule ───────────────────────────────────────────────────

#[test]
fn register_proto_exact_match() {
    assert!(sample_manifest().check_proto().is_ok());

    let mut skewed = sample_manifest();
    skewed.proto = PROTO_VERSION + 1;
    assert!(matches!(
        skewed.check_proto(),
        Err(ProtoError::ProtoMismatch { ours, theirs })
            if ours == PROTO_VERSION && theirs == PROTO_VERSION + 1
    ));
}

// ── Framing errors ───────────────────────────────────────────────────────────

#[test]
fn truncated_frame_is_rejected() {
    let frame = encode(&PluginMsg::Pong { seq: 9 });
    let short = &frame[..frame.len() - 1];
    assert!(matches!(
        decode::<PluginMsg>(short),
        Err(ProtoError::FrameTruncated { .. })
    ));

    // Too short to even hold the length prefix.
    assert!(matches!(
        decode::<PluginMsg>(&[0u8, 1u8]),
        Err(ProtoError::FrameTruncated { .. })
    ));
}

#[test]
fn oversized_frame_is_rejected() {
    let declared = u32::try_from(MAX_FRAME_LEN + 1).expect("fits u32");
    let mut frame = declared.to_be_bytes().to_vec();
    frame.extend_from_slice(&[0u8, 0u8]);
    assert!(matches!(
        decode::<PluginMsg>(&frame),
        Err(ProtoError::FrameTooLarge { len }) if len == MAX_FRAME_LEN + 1
    ));
}

// ── Decode cost: the walk before serde ───────────────────────────────────────

std::thread_local! {
    /// Whether [`Tripwire`]'s deserialiser ran on this thread.
    static SERDE_RAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A decode target whose deserialiser records that it ran and then refuses,
/// so it allocates nothing. It is how these tests tell "refused before serde"
/// from "refused by serde".
struct Tripwire;

impl<'de> serde::Deserialize<'de> for Tripwire {
    fn deserialize<D: serde::Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        SERDE_RAN.with(|ran| ran.set(true));
        Err(serde::de::Error::custom("tripwire: serde ran"))
    }
}

/// `decode_body::<Tripwire>(body)`'s error, and whether serde ran to get it.
fn tripwire(body: &[u8]) -> (ProtoError, bool) {
    SERDE_RAN.with(|ran| ran.set(false));
    let Err(err) = decode_body::<Tripwire>(body) else {
        unreachable!("a Tripwire never decodes");
    };
    (err, SERDE_RAN.with(std::cell::Cell::get))
}

/// Frame `body` with its length prefix.
fn framed(body: &[u8]) -> Vec<u8> {
    let mut frame = u32::try_from(body.len())
        .expect("fits u32")
        .to_be_bytes()
        .to_vec();
    frame.extend_from_slice(body);
    frame
}

/// A `Render` body built by hand, so a test never holds the nodes it sends:
/// its tree is a `ListBox` whose `children` header declares `declared`
/// elements and is followed by the bytes `children`.
fn render_of(children: &[u8], declared: u32) -> Vec<u8> {
    fn key(out: &mut Vec<u8>, name: &str) {
        out.push(0xa0 | u8::try_from(name.len()).expect("a fixstr"));
        out.extend_from_slice(name.as_bytes());
    }
    let mut body = vec![0x81];
    key(&mut body, "Render");
    body.push(0x82);
    key(&mut body, "tree");
    body.push(0x81);
    key(&mut body, "ListBox");
    body.push(0x83);
    key(&mut body, "id");
    body.push(0xc0);
    key(&mut body, "classes");
    body.push(0x90);
    key(&mut body, "children");
    body.push(0xdd);
    body.extend_from_slice(&declared.to_be_bytes());
    body.extend_from_slice(children);
    key(&mut body, "effects");
    body.push(0x90);
    body
}

/// A 16 MiB `Render` of spacers, the cheapest node there is, is refused before
/// serde sees it. Before `MAX_FRAME_VALUES`, the index-encoded flood decoded
/// to 16.7 M nodes and 2.3 GiB resident, and the name-encoded one to 2.4 M
/// nodes and 330 MiB.
///
/// **Falsified** by removing the walk from `decode_body`: serde then runs on
/// the flood, which the tripwire reports before anything decodes it for real.
#[test]
fn a_spacer_flood_is_refused_before_serde_runs() {
    // The control: the tripwire is live, so its silence below means something.
    let (err, ran) = tripwire(&encode_body(&PluginMsg::Pong { seq: 1 }));
    assert!(ran && matches!(err, ProtoError::Decode(_)), "{err:?}");

    // `0x0d` really is a whole node: `rmp-serde` decodes a unit variant from
    // its index, and 13 is `Spacer`'s.
    let three: PluginMsg = decode_body(&render_of(&[0x0d; 3], 3)).expect("three spacers");
    assert!(
        matches!(&three, PluginMsg::Render { tree: Node::ListBox { children, .. }, .. }
            if children == &[Node::Spacer, Node::Spacer, Node::Spacer]),
        "{three:?}",
    );

    let named = encode_body(&Node::Spacer);
    assert_eq!(named.len(), 7, "a spacer by name is seven bytes");
    for (spacer, how) in [(&[0x0d_u8][..], "by index"), (&named[..], "by name")] {
        let count = (MAX_FRAME_LEN - render_of(&[], 0).len()) / spacer.len();
        let body = render_of(&spacer.repeat(count), u32::try_from(count).expect("fits"));
        assert!(body.len() <= MAX_FRAME_LEN, "{how}: {} B", body.len());
        let (err, ran) = tripwire(&body);
        assert!(!ran, "serde ran on a spacer flood {how}: {err:?}");
        assert!(
            matches!(err, ProtoError::TooManyValues { at_least } if at_least > count),
            "{how}: {err:?}",
        );
        assert!(
            matches!(
                decode::<PluginMsg>(&framed(&body)),
                Err(ProtoError::TooManyValues { .. })
            ),
            "{how}",
        );
    }
    assert!(
        ProtoError::TooManyValues {
            at_least: MAX_FRAME_VALUES + 1
        }
        .to_string()
        .contains("MAX_FRAME_VALUES"),
        "the refusal names the cap",
    );
}

/// A `children` header declaring `u32::MAX` nodes, with three behind it, is
/// refused at the header as a decode error, before serde reserves room for
/// any of them.
#[test]
fn a_lying_length_header_is_refused_before_serde_runs() {
    let body = render_of(&[0x0d; 3], u32::MAX);
    let (err, ran) = tripwire(&body);
    assert!(!ran, "serde ran on a lying header: {err:?}");
    assert!(
        matches!(
            err,
            ProtoError::Decode(rmp_serde::decode::Error::LengthMismatch(u32::MAX))
        ),
        "{err:?}",
    );
    assert!(matches!(
        decode::<PluginMsg>(&framed(&body)),
        Err(ProtoError::Decode(_))
    ));
}

/// Every truncation of a real render body is refused as a decode error
/// without serde running, so a short body costs no allocation either.
#[test]
fn a_truncated_body_is_refused_before_serde_runs() {
    let body = encode_body(&PluginMsg::Render {
        tree: sample_tree(),
        panel: Some(Box::new(sample_tree())),
        hidden_on: vec!["DP-2".into()],
        effects: vec![Effect::OpenPage(Page::PluginSelf)],
    });
    for end in 0..body.len() {
        let (err, ran) = tripwire(&body[..end]);
        assert!(
            !ran && matches!(err, ProtoError::Decode(_)),
            "{end} of {} B: {err:?}",
            body.len(),
        );
    }
}

/// A chain of buttons nested past `MAX_FRAME_DEPTH`, which `rmp-serde`'s own
/// limit would still have admitted, is refused before serde recurses into
/// it. A chain at the host's own `MAX_TREE_DEPTH` still decodes.
#[test]
fn deep_nesting_is_refused_before_serde_runs() {
    let chain = |levels: usize| {
        (0..levels).fold(Node::Spacer, |child, _| Node::Button {
            id: "b".into(),
            classes: Vec::new(),
            child: Box::new(child),
        })
    };
    let render = |tree| PluginMsg::Render {
        tree,
        panel: None,
        hidden_on: Vec::new(),
        effects: Vec::new(),
    };
    // A button nests two levels and its (empty) `classes` array a third, and
    // the envelope adds two: 126 buttons reach level 255, and 127 reach 257.
    let inside = render(chain((MAX_FRAME_DEPTH - 4) / 2));
    assert_eq!(decode::<PluginMsg>(&encode(&inside)).ok(), Some(inside));
    let deep = encode_body(&render(chain((MAX_FRAME_DEPTH - 2) / 2)));
    let (err, ran) = tripwire(&deep);
    assert!(!ran, "serde ran on an over-deep body: {err:?}");
    assert!(
        matches!(
            err,
            ProtoError::Decode(rmp_serde::decode::Error::DepthLimitExceeded)
        ),
        "{err:?}",
    );
    assert!(
        rmp_serde::from_slice::<PluginMsg>(&deep).is_ok(),
        "rmp-serde alone admits it"
    );

    let legal = render(chain(hytte_plugin_proto::wire::MAX_TREE_DEPTH - 1));
    assert_eq!(decode::<PluginMsg>(&encode(&legal)).ok(), Some(legal));
}

// ── Schema-compat guarantees ─────────────────────────────────────────────────

#[test]
fn named_map_encoding_is_pinned() {
    // `to_vec_named` must keep field names on the wire (a switch to positional
    // `to_vec` would drop them and break unknown-field skipping).
    let body = encode_body(&sample_manifest());
    assert!(contains(&body, b"proto"), "field name 'proto' present");
    assert!(
        contains(&body, b"subscribes"),
        "field name 'subscribes' present"
    );
    assert!(contains(&body, b"mount"), "field name 'mount' present");
}

#[test]
fn forward_compat_extra_field_is_skipped() {
    // A future proto adds a field; an older decoder must ignore it (relies on
    // named-map encoding + no `deny_unknown_fields`).
    #[derive(serde::Serialize)]
    struct ManifestPlus {
        id: String,
        proto: u16,
        subscribes: Vec<StateKey>,
        capabilities: Vec<Capability>,
        mount: Mount,
        extra_future_field: u32,
    }

    let future = ManifestPlus {
        id: "vibectl".into(),
        proto: PROTO_VERSION,
        subscribes: vec![StateKey::Clock],
        capabilities: vec![Capability::OpenPage, Capability::RunCommand],
        mount: Mount::SidebarTop,
        extra_future_field: 1234,
    };

    let decoded: Manifest = decode_body(&encode_body(&future)).expect("skip extra field");
    // Its map also predates `vocab` and `vocab_max`, so those default to
    // generation 0 and "does not negotiate" respectively.
    assert_eq!(
        decoded,
        Manifest {
            vocab: 0,
            vocab_max: None,
            ..sample_manifest()
        }
    );
}

#[test]
fn manifest_without_order_decodes_old_plugin_compat() {
    // An older plugin (built before `order` existed) sends a Register whose
    // manifest map has NO `order` key. The current host must still decode it,
    // defaulting `order` to `None` (relies on `#[serde(default)]` + named-map
    // encoding). This is the backward-compat guarantee for the migration.
    #[derive(serde::Serialize)]
    struct ManifestNoOrder {
        id: String,
        proto: u16,
        subscribes: Vec<StateKey>,
        capabilities: Vec<Capability>,
        mount: Mount,
    }

    let old = ManifestNoOrder {
        id: "vibectl".into(),
        proto: PROTO_VERSION,
        subscribes: vec![StateKey::Clock],
        capabilities: vec![Capability::OpenPage, Capability::RunCommand],
        mount: Mount::SidebarTop,
    };

    let body = encode_body(&old);
    // A field-less-`order` manifest must NOT put `order` on the wire (so old and
    // new field-less frames are byte-identical): `skip_serializing_if` on `None`
    // guarantees the same for a modern `order: None` manifest.
    assert!(
        !contains(&body, b"order"),
        "absent order stays off the wire"
    );
    let decoded: Manifest = decode_body(&body).expect("decode old field-less manifest");
    // The same old map also predates `vocab` and `vocab_max`, which default to
    // generation 0 and "does not negotiate".
    assert_eq!(
        decoded,
        Manifest {
            vocab: 0,
            vocab_max: None,
            ..sample_manifest()
        },
        "order defaults to None, vocab to generation 0, vocab_max to non-negotiating",
    );
    assert_eq!(decoded.order, None);
}

#[test]
fn manifest_with_order_round_trips() {
    let m = Manifest::new("departures", Mount::SidebarTop).with_order(-5);
    assert_eq!(m.order, Some(-5));
    let body = encode_body(&m);
    assert!(contains(&body, b"order"), "a set order rides the wire");
    let back: Manifest = decode_body(&body).expect("decode manifest with order");
    assert_eq!(back, m);
}

#[test]
fn manifest_with_version_round_trips() {
    // #887: the builder sets the display version and it rides the wire intact.
    let m = Manifest::new("stats", Mount::BarRight).with_version("0.4.1");
    assert_eq!(m.version.as_deref(), Some("0.4.1"));
    let body = encode_body(&m);
    assert!(contains(&body, b"version"), "a set version rides the wire");
    let back: Manifest = decode_body(&body).expect("decode manifest with version");
    assert_eq!(back, m);
}

#[test]
fn manifest_without_version_decodes_old_plugin_compat() {
    // #887: a plugin built before `version` existed sends a manifest map with NO
    // `version` key. The current host must still decode it — `#[serde(default)]`
    // turns the absent key into `None`, which the control-center shows as "—".
    #[derive(serde::Serialize)]
    struct ManifestNoVersion {
        id: String,
        proto: u16,
        vocab: u16,
        vocab_max: Option<u16>,
        subscribes: Vec<StateKey>,
        capabilities: Vec<Capability>,
        mount: Mount,
    }

    let old = ManifestNoVersion {
        id: "vibectl".into(),
        proto: PROTO_VERSION,
        vocab: VOCAB_UNCONDITIONAL,
        vocab_max: Some(VOCAB),
        subscribes: vec![StateKey::Clock],
        capabilities: vec![Capability::OpenPage, Capability::RunCommand],
        mount: Mount::SidebarTop,
    };
    let decoded: Manifest =
        decode_body(&encode_body(&old)).expect("decode a pre-#887 version-less manifest");
    assert_eq!(
        decoded,
        sample_manifest(),
        "absent version defaults to None"
    );
    assert_eq!(decoded.version, None);

    // And the other direction: a modern `version: None` manifest keeps the key
    // off the wire, so it is byte-identical to that pre-#887 frame.
    assert!(
        !contains(&encode_body(&sample_manifest()), b"version"),
        "an unset version stays off the wire",
    );
    assert_eq!(encode_body(&sample_manifest()), encode_body(&old));
}

#[test]
fn an_older_decoder_ignores_the_version_key() {
    // #887: an older host's `Manifest` has no `version` field. A newer plugin's
    // manifest that declares one must still decode there — the unknown key is
    // skipped (named-map encoding, no `deny_unknown_fields`), which is why this
    // is a field and not a VOCAB bump.
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct PreVersionManifest {
        id: String,
        proto: u16,
        #[serde(default)]
        vocab: u16,
        #[serde(default)]
        vocab_max: Option<u16>,
        subscribes: Vec<StateKey>,
        capabilities: Vec<Capability>,
        mount: Mount,
    }

    let newer = sample_manifest().with_version("9.9.9");
    let old: PreVersionManifest =
        decode_body(&encode_body(&newer)).expect("an older decoder skips `version`");
    assert_eq!(old.id, "vibectl");
    assert_eq!(old.mount, Mount::SidebarTop);
}

#[test]
fn manifest_without_vocab_decodes_to_generation_zero() {
    // #437: an older plugin (built before the `vocab` counter existed) sends a
    // Register whose manifest map has NO `vocab` key. The current host must still
    // decode it, defaulting `vocab` to `0` (relies on `#[serde(default)]` +
    // named-map encoding). Generation 0 is what those plugins always pass at.
    #[derive(serde::Serialize)]
    struct ManifestNoVocab {
        id: String,
        proto: u16,
        subscribes: Vec<StateKey>,
        capabilities: Vec<Capability>,
        mount: Mount,
    }

    let old = ManifestNoVocab {
        id: "vibectl".into(),
        proto: PROTO_VERSION,
        subscribes: vec![StateKey::Clock],
        capabilities: vec![Capability::OpenPage, Capability::RunCommand],
        mount: Mount::SidebarTop,
    };

    let body = encode_body(&old);
    assert!(
        !contains(&body, b"vocab"),
        "an old manifest carries no vocab key",
    );
    let decoded: Manifest = decode_body(&body).expect("decode a pre-vocab manifest");
    assert_eq!(decoded.vocab, 0, "absent vocab defaults to generation 0");
    // Generation 0 always clears the host's check (any host's VOCAB >= 0).
    decoded
        .check_vocab()
        .expect("a generation-0 (pre-vocab) plugin always passes check_vocab");
}

#[test]
fn manifest_vocab_is_stamped_and_rides_the_wire() {
    // `Manifest::new` stamps the vocabulary generations automatically, like
    // `proto` — a plugin author never sets them. Unlike `order`/`provides`,
    // `vocab` carries no `skip_serializing_if`, so it is always on the wire (a
    // host can always read the generation a plugin declares). A non-zero value
    // round-trips intact.
    //
    // Since #882 the stamped `vocab` is `VOCAB_UNCONDITIONAL`, **not** `VOCAB`:
    // it is the generation the plugin may emit with no host advertisement, and
    // it is what an older host exact-checks. The census `VOCAB` goes in
    // `vocab_max`, which is the negotiated ceiling — see `VOCAB_UNCONDITIONAL`'s
    // docs for why collapsing the two would make every rebuilt plugin fail an
    // older shell's `check_vocab` instead of degrading to `Node::Pixels`.
    let m = Manifest::new("caw", Mount::SidebarTop);
    assert_eq!(
        m.vocab, VOCAB_UNCONDITIONAL,
        "new() stamps the unconditional generation"
    );
    assert_eq!(
        m.vocab_max,
        Some(VOCAB),
        "new() stamps the negotiated ceiling"
    );
    assert!(
        contains(&encode_body(&m), b"vocab"),
        "vocab is always serialized (no skip_serializing_if)",
    );

    let mut newer = Manifest::new("future-plugin", Mount::SidebarTop);
    newer.vocab = 7;
    let back: Manifest = decode_body(&encode_body(&newer)).expect("decode a newer-vocab manifest");
    assert_eq!(back.vocab, 7, "a non-zero vocab round-trips");
}

#[test]
fn check_vocab_rejects_newer_and_accepts_same_or_older() {
    // #437: a plugin at the host's own vocabulary (or older, incl. the pre-vocab
    // generation 0) passes; one built against a *newer* vocabulary is refused with
    // a self-explanatory error naming both generations.
    let mut m = Manifest::new("p", Mount::SidebarTop);
    m.vocab = VOCAB;
    m.check_vocab().expect("same vocab is accepted");
    m.vocab = 0;
    m.check_vocab().expect("older (generation 0) is accepted");

    m.vocab = VOCAB + 1;
    let err = m.check_vocab().expect_err("a newer vocab is rejected");
    assert!(
        matches!(err, ProtoError::VocabTooNew { ours, theirs } if ours == VOCAB && theirs == VOCAB + 1),
    );
    let msg = err.to_string();
    assert!(
        msg.contains("newer") && msg.contains("update the shell"),
        "the error is self-explanatory: {msg}",
    );
}

#[test]
fn every_mount_round_trips_incl_sidebar_lead() {
    // Every `Mount` variant survives a manifest round-trip, incl. the additive
    // `SidebarLead` (#301) and the right family (#1158). `Mount` is an
    // externally-tagged unit enum, so each variant rides the wire as its bare
    // name — appending one leaves every other variant's encoding untouched
    // (PROTO_VERSION stays 1).
    //
    // Driven off `Mount::ALL` rather than a hand-listed array: a variant added to
    // the enum and to `ALL` is covered here the day it lands, and one added to
    // the enum alone is caught by `every_mount_variant_names_itself_and_is_listed`.
    for mount in Mount::ALL {
        let m = Manifest::new("weather", mount);
        let back: Manifest = decode_body(&encode_body(&m)).expect("decode manifest");
        assert_eq!(back.mount, mount, "{mount:?} round-trips");
    }
    // The #301 variant rides the wire as its bare, name-tagged variant — the
    // property that makes appending it additive (older decoders skip an unknown
    // tag rather than mis-decoding an existing one).
    let body = encode_body(&Manifest::new("weather", Mount::SidebarLead));
    assert!(
        contains(&body, b"SidebarLead"),
        "the variant name 'SidebarLead' rides the wire"
    );
}

/// The six mounts that predate #1158 must decode **from their committed spelling**
/// unchanged — the compat claim the epic's "the wire grows three variants rather
/// than a `side` field" decision rests on, stated as bytes rather than as a
/// round-trip (a round-trip re-encodes with the same table it decodes with, so it
/// cannot see a renamed tag).
///
/// The names are literals here on purpose, not `wire_name()` output: reading them
/// from the table under test would make this test agree with any rename, which is
/// precisely the break it exists to catch. `tests/golden.rs` pins the same claim
/// for whole frames; this is the per-variant version, cheap enough to cover all
/// six.
///
/// **Falsified** by renaming any of the six variants (that name no longer decodes)
/// or by switching `Mount` to internal/adjacent tagging (none of them do).
#[test]
fn the_six_pre_1158_mount_names_still_decode() {
    for (name, want) in [
        ("SidebarLead", Mount::SidebarLead),
        ("SidebarTop", Mount::SidebarTop),
        ("SidebarBottom", Mount::SidebarBottom),
        ("BarLeft", Mount::BarLeft),
        ("BarCenter", Mount::BarCenter),
        ("BarRight", Mount::BarRight),
    ] {
        let got: Mount = decode_body(&encode_body(&name)).expect(
            "an externally-tagged unit \
             variant is encoded as its bare name, so a plain string decodes as one",
        );
        assert_eq!(got, want, "the committed spelling {name:?} still decodes");
    }
}

/// Every [`Mount`]'s **integer index** decodes to the variant it decoded to
/// before, frozen as a literal table (#1159 review, finding 3).
///
/// rmp-serde encodes a unit variant as its *name*, so nothing in this workspace
/// ever puts an index on the wire — but the **decoder** accepts a bare integer
/// too, which makes declaration order part of the accepted vocabulary of a crate
/// the root doc advertises as a language-neutral schema anchor. #1159's first cut
/// inserted the three `SidebarRight*` variants mid-enum, and the review measured
/// the consequence: indices 3/4/5 stopped decoding as `BarLeft`/`BarCenter`/
/// `BarRight` (their meaning on every release since #349) and started decoding as
/// the three new sidebar-right mounts. A non-Rust client sending indices would
/// have had three mounts silently re-pointed at the other sidebar.
///
/// The expected variants are **literals**, deliberately not `Mount::ALL[i]`:
/// reading the table under test would make this agree with any future
/// reordering, which is the whole break it exists to catch. `ALL`'s order is a
/// separate, order-free thing (see its doc) and is not the index table.
///
/// **Falsified** by moving any variant within the enum — the row for its old
/// index reds naming both spellings.
#[test]
fn the_mount_integer_indices_are_frozen() {
    for (index, want) in [
        (0_u32, Mount::SidebarLead),
        (1, Mount::SidebarTop),
        (2, Mount::SidebarBottom),
        (3, Mount::BarLeft),
        (4, Mount::BarCenter),
        (5, Mount::BarRight),
        (6, Mount::SidebarRightLead),
        (7, Mount::SidebarRightTop),
        (8, Mount::SidebarRightBottom),
    ] {
        let got: Mount = decode_body(&encode_body(&index))
            .expect("rmp-serde decodes a unit variant from its integer index too");
        assert_eq!(
            got, want,
            "Mount index {index} must still decode as {want:?} — this enum is \
             append-only, because its indices are wire-visible",
        );
    }
    let past_the_end: Result<Mount, _> = decode_body(&encode_body(&9_u32));
    assert!(
        past_the_end.is_err(),
        "index 9 is past the end of a nine-variant enum and must not decode: \
         {past_the_end:?}",
    );
}

/// The three new mounts round-trip, ride the wire as their bare names, and are
/// **not** bar regions (`is_bar` must keep answering `false` for a sidebar, or the
/// host would report a constant `SlotVisible` of `true` for a right-sidebar card
/// and its poller would never park — #288/#422).
#[test]
fn the_sidebar_right_mounts_round_trip_and_are_not_bar_regions() {
    for (mount, name) in [
        (Mount::SidebarRightLead, "SidebarRightLead"),
        (Mount::SidebarRightTop, "SidebarRightTop"),
        (Mount::SidebarRightBottom, "SidebarRightBottom"),
    ] {
        let body = encode_body(&Manifest::new("weather", mount));
        assert!(
            contains(&body, name.as_bytes()),
            "the variant name {name:?} rides the wire"
        );
        let back: Manifest = decode_body(&body).expect("decode manifest");
        assert_eq!(back.mount, mount, "{name} round-trips");
        assert!(
            !mount.is_bar(),
            "{name} is a sidebar region, so `is_bar` must stay false",
        );
    }
}

/// Every variant in [`Mount::ALL`] names itself, parses back from that name, and
/// puts exactly that name on the wire — so the three tables that have to agree
/// (the enum, `wire_name`/`from_wire_name`, and serde's external tag) cannot drift
/// apart.
///
/// The `match` is what makes this a guard rather than a tautology: it is
/// exhaustive over `Mount`, so a variant appended to the enum and forgotten in
/// `ALL` fails to *compile* here, and the length assertion catches the reverse.
/// The expected name is a literal in each arm, never `wire_name()`'s own output.
///
/// **Falsified** by dropping a row from `Mount::ALL` (the length assertion reds),
/// by returning the wrong string from one `wire_name` arm (the equality reds), or
/// by making `from_wire_name` case-insensitive (nothing here reds — which is why
/// `an_unknown_mount_name_does_not_parse` covers that direction separately).
#[test]
fn every_mount_variant_names_itself_and_is_listed() {
    assert_eq!(
        Mount::ALL.len(),
        9,
        "three sidebar regions per side plus three bar regions",
    );
    for mount in Mount::ALL {
        let expected = match mount {
            Mount::SidebarLead => "SidebarLead",
            Mount::SidebarTop => "SidebarTop",
            Mount::SidebarBottom => "SidebarBottom",
            Mount::SidebarRightLead => "SidebarRightLead",
            Mount::SidebarRightTop => "SidebarRightTop",
            Mount::SidebarRightBottom => "SidebarRightBottom",
            Mount::BarLeft => "BarLeft",
            Mount::BarCenter => "BarCenter",
            Mount::BarRight => "BarRight",
        };
        assert_eq!(mount.wire_name(), expected, "{mount:?} names itself");
        assert_eq!(
            Mount::from_wire_name(expected),
            Some(mount),
            "…and parses back from that name",
        );
        assert!(
            contains(
                &encode_body(&Manifest::new("p", mount)),
                expected.as_bytes()
            ),
            "…and serde tags the frame with exactly that name",
        );
    }
    let mut names: Vec<&str> = Mount::ALL.iter().map(|m| m.wire_name()).collect();
    names.sort_unstable();
    let count = names.len();
    names.dedup();
    assert_eq!(names.len(), count, "no two mounts share a wire name");
}

/// A name outside the vocabulary is **not** a mount — neither for the SDK's
/// launch-time parser (which must refuse rather than silently keep the manifest's
/// mount, #1159) nor for the decoder (an unknown tag fails the whole frame, which
/// is what makes "an old host cannot misplace a new card" true).
///
/// The case variants are deliberate: `from_wire_name` is exact-matched, so
/// `"sidebarrightlead"` must be `None`. A lenient parser here would accept a
/// launch value the *wire* cannot carry.
#[test]
fn an_unknown_mount_name_does_not_parse() {
    /// A `Register` body whose `mount` is an arbitrary string — how a host one
    /// release behind would see a mount from the future.
    #[derive(serde::Serialize)]
    struct ManifestWithRawMount<'a> {
        id: &'a str,
        proto: u16,
        subscribes: Vec<StateKey>,
        capabilities: Vec<Capability>,
        mount: &'a str,
    }

    for bad in [
        "",
        " ",
        "SidebarRight",
        "sidebarrightlead",
        "SIDEBARRIGHTLEAD",
        "SidebarRightLead ",
        "SidebarRightMiddle",
        "BarTop",
        "Sidebar::RightLead",
    ] {
        assert_eq!(
            Mount::from_wire_name(bad),
            None,
            "{bad:?} is not a mount name",
        );
    }

    // And the decoder agrees: a `Register` naming a mount this build does not
    // know fails to decode at all, rather than defaulting to one.
    let body = encode_body(&ManifestWithRawMount {
        id: "from-the-future",
        proto: PROTO_VERSION,
        subscribes: Vec::new(),
        capabilities: Vec::new(),
        mount: "SidebarDiagonal",
    });
    let err = decode_body::<Manifest>(&body)
        .expect_err("a mount name this build has never heard of must not decode");
    assert!(
        matches!(err, ProtoError::Decode(_)),
        "…as a decode error, the loud failure #1158 chose over a silent misplace: {err:?}",
    );
}

#[test]
fn state_key_subscription_round_trips_incl_slot_visible() {
    // The subscription set round-trips, incl. the additive `SlotVisible` (#305).
    // `StateKey` is an externally-tagged unit enum, so each key rides the wire as
    // its bare name — appending `SlotVisible` is additive (PROTO_VERSION stays 1).
    let mut m = Manifest::new("departures", Mount::SidebarBottom);
    m.subscribes = vec![StateKey::Clock, StateKey::SlotVisible];
    let body = encode_body(&m);
    assert!(
        contains(&body, b"SlotVisible"),
        "the key name 'SlotVisible' rides the wire"
    );
    let back: Manifest = decode_body(&body).expect("decode manifest with subscriptions");
    assert_eq!(
        back.subscribes,
        vec![StateKey::Clock, StateKey::SlotVisible]
    );
}

#[test]
fn backward_compat_missing_optional_field_defaults() {
    // An old payload predating a `#[serde(default)]` field (here: an empty
    // snapshot map) still decodes, defaulting the absent field.
    let empty = std::collections::BTreeMap::<String, i32>::new();
    let snapshot: StateSnapshot = decode_body(&encode_body(&empty)).expect("default missing field");
    assert_eq!(snapshot, StateSnapshot { clock: None });
}

// ── Float sanitisation (#904) ────────────────────────────────────────────────
//
// `Node` derives `PartialEq`, and both ends of the wire use that derive as
// their "did anything change?" test — so a `NaN` in a `Progress`/`Slider` float
// made a tree unequal to an identical copy of itself and spun both render-dedup
// loops forever. `Node::clamp_in_place` closes that; the mapping on its rustdoc
// is contract, and the tests below pin every row of it plus the four
// invariants: (a) finite and in range, (b) equal to itself, (c) a fixpoint,
// (d) valid input untouched.

/// A poison of the same class as `poison`, as an `f32` — for the preem child,
/// whose floats are `f32`. Spelled out rather than cast so the tests stay clear
/// of a lossy `f64 as f32`.
fn f32_poison(poison: f64) -> f32 {
    if poison.is_nan() {
        f32::NAN
    } else if poison.is_sign_positive() {
        f32::INFINITY
    } else {
        f32::NEG_INFINITY
    }
}

fn poisoned_progress(id: &str, poison: f64) -> Node {
    Node::Progress {
        id: Some(id.into()),
        fraction: poison,
        classes: vec![],
    }
}

fn poisoned_slider(id: &str, poison: f64) -> Node {
    Node::Slider {
        id: id.into(),
        min: poison,
        max: poison,
        value: poison,
        step: poison,
        enabled: true,
        classes: vec![],
    }
}

fn poisoned_led_strip(poison: f64) -> PreemWidget {
    let level = f32_poison(poison);
    PreemWidget::LedStrip {
        config: LedStripConfig::default(),
        state: LedStripState {
            level,
            peak: Some(level),
        },
    }
}

/// `inner` wrapped in every container the walker has to recurse through,
/// labelled — so a forgotten arm names itself instead of hiding behind a
/// sibling that happened to be visited.
fn containers_burying(inner: Node) -> Vec<(&'static str, Node)> {
    vec![
        ("bare", inner.clone()),
        (
            "box",
            Node::Box {
                id: None,
                dir: Dir::Vertical,
                spacing: 0,
                scroll: false,
                classes: vec![],
                children: vec![inner.clone()],
                tooltip: None,
            },
        ),
        (
            "row",
            Node::Row {
                spacing: 0,
                id: None,
                classes: vec![],
                children: vec![inner.clone()],
                tooltip: None,
            },
        ),
        (
            "list-box",
            Node::ListBox {
                dense: false,
                id: None,
                classes: vec![],
                children: vec![inner.clone()],
            },
        ),
        (
            "button",
            Node::Button {
                id: "btn".into(),
                classes: vec![],
                child: Box::new(inner.clone()),
            },
        ),
        (
            "revealer",
            Node::Revealer {
                id: None,
                open: true,
                child: Box::new(inner.clone()),
            },
        ),
        (
            "expander-header",
            Node::Expander {
                id: "exp".into(),
                header: Box::new(inner.clone()),
                children: vec![],
                expanded: true,
                classes: vec![],
                tooltip: None,
            },
        ),
        (
            "expander-child",
            Node::Expander {
                id: "exp".into(),
                header: Box::new(Node::Spacer),
                children: vec![inner],
                expanded: true,
                classes: vec![],
                tooltip: None,
            },
        ),
    ]
}

/// A tree carrying `poison` in **every** float it has — a `Progress` and a
/// `Slider` under each container, a poisoned preem child, and the float-less,
/// child-less variants for good measure. Every non-float field is legal, so a
/// failure below can only be about floats.
fn tree_with_every_float_poisoned(poison: f64) -> Node {
    let mut children: Vec<Node> = containers_burying(poisoned_progress("prog", poison))
        .into_iter()
        .chain(containers_burying(poisoned_slider("slide", poison)))
        .map(|(_, node)| node)
        .collect();
    children.push(Node::Preem {
        id: Some("led".into()),
        classes: vec![],
        widget: Box::new(poisoned_led_strip(poison)),
    });
    // The float-less, child-less variants, so the walker's inert arms are
    // exercised by every test below rather than only by the ones looking for
    // them.
    children.extend([
        Node::Label {
            id: None,
            text: "hi".into(),
            classes: vec![],
            tooltip: None,
        },
        Node::Text {
            id: None,
            text: "hi".into(),
            max_width_chars: None,
            ellipsize: false,
            classes: vec![],
            tooltip: None,
        },
        Node::Icon {
            id: None,
            name: "weather-clear-symbolic".into(),
            classes: vec![],
            tooltip: None,
        },
        Node::Pixels {
            id: None,
            width: 1,
            height: 1,
            data: vec![0, 0, 0, 0],
            scale: 1,
            classes: vec![],
        },
        Node::Separator { classes: vec![] },
        Node::Spacer,
        Node::Entry {
            id: "entry".into(),
            text: String::new(),
            placeholder: String::new(),
            classes: vec![],
        },
    ]);
    Node::Box {
        id: Some("root".into()),
        dir: Dir::Vertical,
        spacing: 6,
        scroll: false,
        classes: vec![],
        children,
        tooltip: None,
    }
}

/// Exact float equality by bit pattern — stricter than `==` (which would let a
/// `-0.0` → `0.0` rewrite pass) and lint-clean, unlike a bare float compare.
#[track_caller]
fn assert_f64_bits(got: f64, want: f64, what: &str) {
    assert_eq!(
        got.to_bits(),
        want.to_bits(),
        "{what}: got {got}, want {want}"
    );
}

#[track_caller]
fn assert_finite_in(value: f64, lo: f64, hi: f64, what: &str) {
    assert!(value.is_finite(), "{what} is not finite: {value}");
    assert!(
        value >= lo && value <= hi,
        "{what} = {value}, want {lo}..={hi}"
    );
}

/// Invariant (a) for the `f64`s this vocabulary owns: recurse the tree and
/// check every `Progress`/`Slider` float against its documented bounds. A
/// `Preem` child's `f32`s have their own invariant, their own mapping and their
/// own tests (`tests/preem.rs`); the delegation to them is pinned separately
/// below.
#[track_caller]
fn assert_node_floats_are_sane(node: &Node) {
    match node {
        Node::Progress { fraction, .. } => assert_finite_in(*fraction, 0.0, 1.0, "fraction"),
        Node::Slider {
            min,
            max,
            value,
            step,
            ..
        } => {
            assert!(min.is_finite() && max.is_finite(), "range {min}..={max}");
            assert!(max > min, "degenerate range {min}..={max}");
            assert!(
                (max - min).is_finite(),
                "range span overflows: {min}..={max}"
            );
            assert_finite_in(*value, *min, *max, "value");
            assert!(
                step.is_finite() && *step > 0.0,
                "step is not finite and positive: {step}"
            );
            assert!(
                *step <= max - min,
                "step {step} is wider than the span {}",
                max - min
            );
        }
        Node::Sparkline { values, max, .. } => {
            assert!(
                values.len() <= MAX_SPARKLINE_SAMPLES,
                "{} samples survived the clamp",
                values.len()
            );
            for v in values {
                assert!(v.is_finite(), "a non-finite sample survived: {v}");
            }
            if let Some(m) = max {
                assert!(m.is_finite() && *m > 0.0, "an unusable top survived: {m}");
            }
        }
        Node::MultiSparkline { series, max, .. } => {
            assert!(
                series.len() <= MAX_MULTI_SPARKLINE_SERIES,
                "{} series survived the clamp",
                series.len()
            );
            let points: usize = series.iter().map(Vec::len).sum();
            assert!(
                points <= MAX_MULTI_SPARKLINE_POINTS,
                "{points} samples survived the clamp"
            );
            for line in series {
                assert!(
                    line.len() <= MAX_SPARKLINE_SAMPLES,
                    "a {}-sample series survived the clamp",
                    line.len()
                );
                for v in line {
                    assert!(v.is_finite(), "a non-finite sample survived: {v}");
                }
            }
            if let Some(m) = max {
                assert!(m.is_finite() && *m > 0.0, "an unusable top survived: {m}");
            }
        }
        Node::Box { children, .. }
        | Node::Row { children, .. }
        | Node::ListBox { children, .. } => {
            for child in children {
                assert_node_floats_are_sane(child);
            }
        }
        Node::Button { child, .. }
        | Node::Revealer { child, .. }
        | Node::Scrolled { child, .. } => {
            assert_node_floats_are_sane(child);
        }
        Node::Expander {
            header, children, ..
        } => {
            assert_node_floats_are_sane(header);
            for child in children {
                assert_node_floats_are_sane(child);
            }
        }
        Node::Label { .. }
        | Node::Text { .. }
        | Node::Icon { .. }
        | Node::Pixels { .. }
        | Node::Separator { .. }
        | Node::Spacer
        | Node::Entry { .. }
        | Node::Shader { .. }
        | Node::Preem { .. } => {}
    }
}

/// Every `f64` in a tree, as bit patterns, in walk order — for the identity
/// check below, which wants *exact* comparison rather than `==`.
fn node_float_bits(node: &Node) -> Vec<u64> {
    match node {
        Node::Progress { fraction, .. } => vec![fraction.to_bits()],
        Node::Slider {
            min,
            max,
            value,
            step,
            ..
        } => vec![
            min.to_bits(),
            max.to_bits(),
            value.to_bits(),
            step.to_bits(),
        ],
        // `f32`s, widened bit-for-bit (`From<u32> for u64`) so a `NaN`'s
        // payload survives into the identity comparison.
        Node::Sparkline { values, max, .. } => values
            .iter()
            .chain(max)
            .map(|v| u64::from(v.to_bits()))
            .collect(),
        Node::MultiSparkline { series, max, .. } => series
            .iter()
            .flatten()
            .chain(max)
            .map(|v| u64::from(v.to_bits()))
            .collect(),
        Node::Box { children, .. }
        | Node::Row { children, .. }
        | Node::ListBox { children, .. } => children.iter().flat_map(node_float_bits).collect(),
        Node::Button { child, .. }
        | Node::Revealer { child, .. }
        | Node::Scrolled { child, .. } => node_float_bits(child),
        Node::Expander {
            header, children, ..
        } => node_float_bits(header)
            .into_iter()
            .chain(children.iter().flat_map(node_float_bits))
            .collect(),
        Node::Label { .. }
        | Node::Text { .. }
        | Node::Icon { .. }
        | Node::Pixels { .. }
        | Node::Separator { .. }
        | Node::Spacer
        | Node::Entry { .. }
        | Node::Shader { .. }
        | Node::Preem { .. } => Vec::new(),
    }
}

/// The probe is real: an **unclamped** tree carrying a `NaN` is not equal to
/// itself, which is exactly the defect the clamp exists to close. Without this,
/// a clamp that silently did nothing could still pass the equality tests below
/// on a tree that never carried a `NaN`.
#[test]
fn an_unclamped_nan_node_is_not_equal_to_itself() {
    let tree = tree_with_every_float_poisoned(f64::NAN);
    assert_ne!(
        tree.clone(),
        tree,
        "the poison probe reached no float at all"
    );
    let progress = poisoned_progress("prog", f64::NAN);
    assert_ne!(
        progress.clone(),
        progress,
        "Progress carries no NaN — the probe missed its field"
    );
    let slider = poisoned_slider("slide", f64::NAN);
    assert_ne!(
        slider.clone(),
        slider,
        "Slider carries no NaN — the probe missed its fields"
    );
}

/// Invariant (a): after clamping, every float of every node is finite and
/// inside its bounds — even when the input carried a `NaN` or an infinity in
/// *every* float field it has.
#[test]
fn poisoned_node_floats_are_finite_and_in_range_after_clamping() {
    for poison in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_node_floats_are_sane(&tree_with_every_float_poisoned(poison).clamped());
    }
}

/// The walk is total: a poisoned node buried in **any** container comes back
/// sanitised, so a forgotten recursion arm fails here (naming the container)
/// rather than passing because a sibling happened to be visited.
#[test]
fn the_clamp_reaches_a_node_buried_in_every_container() {
    for poison in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for inner in [
            poisoned_progress("prog", poison),
            poisoned_slider("slide", poison),
        ] {
            for (label, node) in containers_burying(inner.clone()) {
                let clamped = node.clone().clamped();
                assert_eq!(
                    clamped.clone(),
                    node.clamped(),
                    "a poisoned node under a {label} is not equal to itself after clamping"
                );
                assert_node_floats_are_sane(&clamped);
            }
        }
    }
}

/// Invariant (b): a clamped tree compares equal to itself, however poisoned the
/// input was. This is the property both ends' render dedup rests on — the SDK's
/// `view != last_view` and the host reconciler's node diff.
#[test]
fn a_clamped_node_compares_equal_to_itself() {
    for poison in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let tree = tree_with_every_float_poisoned(poison);
        assert_eq!(
            tree.clone().clamped(),
            tree.clamped(),
            "a clamped tree does not compare equal to itself"
        );
    }
}

/// Invariant (c): clamping is a **fixpoint**, so a host that clamps a tree the
/// SDK already clamped must not see it move — or the equality gates would fire
/// on the second pass instead of the first.
#[test]
fn clamping_a_node_is_a_fixpoint_even_when_poisoned() {
    for poison in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let once = tree_with_every_float_poisoned(poison).clamped();
        assert_eq!(
            once.clone().clamped(),
            once,
            "clamping twice is not the same as clamping once"
        );
    }
}

/// Invariant (d): the sanitiser must not perturb valid input. Bit-exact, which
/// is stricter than `==` — the latter would let a `-0.0` → `0.0` rewrite
/// through.
#[test]
fn clamping_a_legal_node_is_bit_identical() {
    let tree = sample_tree();
    let clamped = tree.clone().clamped();
    assert_eq!(
        node_float_bits(&clamped),
        node_float_bits(&tree),
        "a legal tree's floats moved"
    );
    assert_eq!(clamped, tree, "a legal tree was mutated by clamped()");
    // …and a legal preem child, whose floats this walker delegates rather than
    // owns (`tests/preem.rs` pins the bit-identity of those).
    let preem = Node::Preem {
        id: Some("led".into()),
        classes: vec![],
        widget: Box::new(PreemWidget::LedStrip {
            config: LedStripConfig::default(),
            state: LedStripState {
                level: 0.5,
                peak: Some(0.75),
            },
        }),
    };
    assert_eq!(
        preem.clone().clamped(),
        preem,
        "a legal preem child was mutated"
    );
}

/// The `Progress::fraction` row of the mapping table: `±inf` saturates exactly
/// as `GtkProgressBar`'s own `CLAMP` does (`gtkprogressbar.c:781`), a finite
/// out-of-range fraction clamps the same way, and `NaN` — the one input that
/// `CLAMP` passes straight through, leaving GTK to multiply it into an `int`
/// allocation — takes the empty bar.
#[test]
fn non_finite_progress_fractions_map_to_their_documented_replacements() {
    assert_f64_bits(sane_fraction(f64::NAN), 0.0, "NaN fraction");
    assert_f64_bits(sane_fraction(f64::INFINITY), 1.0, "+inf fraction");
    assert_f64_bits(sane_fraction(f64::NEG_INFINITY), 0.0, "-inf fraction");
    assert_f64_bits(sane_fraction(2.5), 1.0, "over-range fraction");
    assert_f64_bits(sane_fraction(-2.5), 0.0, "under-range fraction");
    assert_f64_bits(sane_fraction(0.42), 0.42, "a legal fraction");
    // …and through the node seam, not only the free function.
    let Node::Progress { fraction, .. } = poisoned_progress("prog", f64::NAN).clamped() else {
        panic!("clamping changed the variant")
    };
    assert_f64_bits(fraction, 0.0, "NaN fraction through Node::clamped");
}

/// The `Slider::value` and `Slider::step` rows, against a legal **non-default**
/// scale so a row that quietly fell back to the unit range would fail here
/// rather than pass by coincidence.
#[test]
fn non_finite_slider_floats_map_to_their_documented_replacements() {
    let (min, max) = (-20.0_f64, 40.0_f64);
    let span = max - min;
    for (poison, want) in [
        (f64::NAN, min),
        (f64::INFINITY, max),
        (f64::NEG_INFINITY, min),
    ] {
        let sane = sane_slider_floats(min, max, poison, 1.0);
        assert_f64_bits(sane.min, min, "min beside a poisoned value");
        assert_f64_bits(sane.max, max, "max beside a poisoned value");
        assert_f64_bits(sane.value, want, "value");
        assert_f64_bits(sane.step, 1.0, "step beside a poisoned value");
    }
    // A finite out-of-range value clamps to the end — parity with
    // `gtk_adjustment_sanitize_value` (`gtkadjustment.c:365`-`:372`).
    assert_f64_bits(
        sane_slider_floats(min, max, 100.0, 1.0).value,
        max,
        "over-range value",
    );
    assert_f64_bits(
        sane_slider_floats(min, max, -100.0, 1.0).value,
        min,
        "under-range value",
    );
    // Every unusable step takes the documented fraction of the span — the
    // non-finite ones GTK refuses, and the non-positive ones it accepts but
    // which leave the arrow keys dead (`0.0`) or inverted (`< 0.0`).
    let want_step = span * DEFAULT_SLIDER_STEP_FRACTION;
    for bad in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        -1.0,
        -1e300,
    ] {
        assert_f64_bits(
            sane_slider_floats(min, max, 0.0, bad).step,
            want_step,
            "fallback step",
        );
    }
    // …a legal one is untouched, and one wider than the span caps to it.
    assert_f64_bits(
        sane_slider_floats(min, max, 0.0, 2.5).step,
        2.5,
        "a legal step",
    );
    assert_f64_bits(
        sane_slider_floats(min, max, 0.0, 1e9).step,
        span,
        "an over-wide step",
    );
    // …and through the node seam, not only the free function.
    let Node::Slider {
        min: got_min,
        max: got_max,
        value,
        step,
        ..
    } = poisoned_slider("slide", f64::NAN).clamped()
    else {
        panic!("clamping changed the variant")
    };
    assert_f64_bits(got_min, DEFAULT_SLIDER_MIN, "min through Node::clamped");
    assert_f64_bits(got_max, DEFAULT_SLIDER_MAX, "max through Node::clamped");
    assert_f64_bits(value, DEFAULT_SLIDER_MIN, "value through Node::clamped");
    assert_f64_bits(
        step,
        (DEFAULT_SLIDER_MAX - DEFAULT_SLIDER_MIN) * DEFAULT_SLIDER_STEP_FRACTION,
        "step through Node::clamped",
    );
}

/// The `Slider::min`/`max` row: every degenerate shape falls back to the unit
/// scale, **both ends as a unit**, and an inverted range is never silently
/// swapped.
#[test]
fn a_degenerate_slider_range_falls_back_to_the_unit_scale() {
    let degenerate = [
        ("NaN min", f64::NAN, 1.0),
        ("NaN max", 0.0, f64::NAN),
        ("+inf max", 0.0, f64::INFINITY),
        ("-inf min", f64::NEG_INFINITY, 1.0),
        ("both infinite", f64::NEG_INFINITY, f64::INFINITY),
        ("inverted", 10.0, 5.0),
        ("empty", 5.0, 5.0),
        ("overflowing span", -f64::MAX, f64::MAX),
    ];
    for (what, min, max) in degenerate {
        let sane = sane_slider_floats(min, max, 0.7, 0.05);
        assert_f64_bits(sane.min, DEFAULT_SLIDER_MIN, &format!("{what}: min"));
        assert_f64_bits(sane.max, DEFAULT_SLIDER_MAX, &format!("{what}: max"));
        // The range is replaced as a unit; the value and the step survive here
        // only because both are legal against the fallback scale.
        assert_f64_bits(sane.value, 0.7, &format!("{what}: value"));
        assert_f64_bits(sane.step, 0.05, &format!("{what}: step"));
    }
    // Never swapped: `10.0..=5.0` does not become `5.0..=10.0`, so a plugin's
    // transposed arguments cannot turn into a working-but-backwards slider.
    let inverted = sane_slider_floats(10.0, 5.0, 7.0, 1.0);
    assert_f64_bits(inverted.min, DEFAULT_SLIDER_MIN, "an inverted range's min");
    assert_f64_bits(inverted.max, DEFAULT_SLIDER_MAX, "an inverted range's max");
    assert_f64_bits(
        inverted.value,
        DEFAULT_SLIDER_MAX,
        "a value above the fallback scale clamps to its top",
    );
    // A legal range — including a negative one — is left exactly alone.
    assert_eq!(
        sane_slider_floats(-20.0, 40.0, 0.0, 1.0),
        SliderFloats {
            min: -20.0,
            max: 40.0,
            value: 0.0,
            step: 1.0,
        },
        "a legal range moved"
    );
}

/// The `step` bound holds for every combination, including the subnormal spans
/// where one percent of the span underflows to zero.
#[test]
fn a_sanitised_step_is_always_positive_finite_and_within_the_span() {
    let ranges = [
        (0.0, 1.0),
        (-20.0, 40.0),
        (f64::NAN, 1.0),
        (10.0, 5.0),
        (0.0, f64::MIN_POSITIVE),
        // The smallest subnormal span: `span * 0.01` rounds to zero here.
        (0.0, f64::from_bits(1)),
        (-f64::MAX, f64::MAX),
    ];
    let steps = [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -1.0,
        1e300,
        f64::MIN_POSITIVE,
        0.5,
    ];
    for (min, max) in ranges {
        for step in steps {
            let sane = sane_slider_floats(min, max, 0.0, step);
            assert!(
                sane.step.is_finite() && sane.step > 0.0,
                "{min}..={max} step {step} gave a non-positive/non-finite {}",
                sane.step
            );
            assert!(
                sane.step <= sane.max - sane.min,
                "{min}..={max} step {step} gave {} beyond the span {}",
                sane.step,
                sane.max - sane.min
            );
        }
    }
}

/// The `Preem` arm delegates rather than reimplements: the node clamp's answer
/// for a preem child is **exactly** `PreemWidget::clamped`'s, so the two
/// mappings cannot drift.
#[test]
fn the_node_clamp_delegates_a_preem_child_to_the_widget_clamp() {
    for poison in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let widget = poisoned_led_strip(poison);
        let node = Node::Preem {
            id: Some("led".into()),
            classes: vec![],
            widget: Box::new(widget.clone()),
        };
        let Node::Preem {
            widget: clamped, ..
        } = node.clamped()
        else {
            panic!("clamping changed the variant")
        };
        assert_eq!(
            *clamped,
            widget.clamped(),
            "the node clamp is not the widget clamp"
        );
    }
}

/// Wire compatibility: sanitisation happens **after** decode, never inside
/// serde. `NaN` and `±inf` are legal `MessagePack` floats, so a poisoned frame
/// must still decode — and decode must hand the poison through untouched, or
/// the decoder would be silently rewriting the wire.
#[test]
fn a_poisoned_node_round_trips_unsanitised_and_the_clamp_fixes_it_after_decode() {
    let tree = Node::Box {
        id: None,
        dir: Dir::Horizontal,
        spacing: 0,
        scroll: false,
        classes: vec![],
        children: vec![
            poisoned_progress("prog", f64::NAN),
            poisoned_slider("slide", f64::INFINITY),
        ],
        tooltip: None,
    };
    let frame = PluginMsg::Render {
        tree,
        panel: None,
        effects: vec![],
        hidden_on: Vec::new(),
    };
    let back: PluginMsg = decode(&encode(&frame)).expect("a poisoned frame still decodes");
    let PluginMsg::Render { tree: decoded, .. } = back else {
        panic!("not a Render")
    };
    let Node::Box { children, .. } = &decoded else {
        panic!("not a Box")
    };
    let Node::Progress { fraction, .. } = &children[0] else {
        panic!("not a Progress")
    };
    assert!(
        fraction.is_nan(),
        "decode must not sanitise — that is the clamp's job, after decode"
    );
    let Node::Slider { min, .. } = &children[1] else {
        panic!("not a Slider")
    };
    assert!(
        min.is_infinite(),
        "decode must not sanitise — that is the clamp's job, after decode"
    );
    // …and the clamp, applied after decode, is what makes it harmless.
    assert_node_floats_are_sane(&decoded.clamped());
}

// ── RunCommand detached spawn mode (#953) ────────────────────────────────────

#[test]
fn run_command_detached_is_additive_and_off_the_wire_when_false() {
    // The attached form must serialize to the *exact same bytes* it did before
    // #953 existed: `detached` carries `skip_serializing_if`, so a `false` never
    // reaches the wire. That is what keeps `tests/fixtures/plugin_render_v1.hex`
    // byte-identical across this change — the golden suite is the second half of
    // the proof, and it only stays green because of the assertion below.
    #[derive(serde::Serialize)]
    enum EffectOld {
        RunCommand { id: u64, argv: Vec<String> },
    }

    let old = EffectOld::RunCommand {
        id: 7,
        argv: vec!["vibectl".into(), "status".into()],
    };
    let new = Effect::run_command(7, vec!["vibectl".into(), "status".into()]);
    assert_eq!(
        encode_body(&new),
        encode_body(&old),
        "a non-detached RunCommand must encode exactly like a pre-#953 one",
    );
    assert!(
        !contains(&encode_body(&new), b"detached"),
        "detached: false must not appear on the wire",
    );

    // And an old frame — one with no `detached` key at all — still decodes,
    // defaulting to the attached mode (the pre-#953 behaviour).
    let decoded: Effect = decode_body(&encode_body(&old)).expect("decode pre-#953 RunCommand");
    assert_eq!(
        decoded,
        Effect::RunCommand {
            id: 7,
            argv: vec!["vibectl".into(), "status".into()],
            detached: false,
        },
    );
}

#[test]
fn run_command_detached_round_trips_and_is_name_tagged() {
    // The detached form *does* put the key on the wire (that is the whole
    // point), stays name-tagged, and round-trips.
    let effect = Effect::launch(11, vec!["foot".into(), "-e".into(), "claude".into()]);
    assert_eq!(
        effect,
        Effect::RunCommand {
            id: 11,
            argv: vec!["foot".into(), "-e".into(), "claude".into()],
            detached: true,
        },
        "Effect::launch is the detached constructor",
    );
    let body = encode_body(&effect);
    assert!(
        contains(&body, b"RunCommand"),
        "externally tagged by variant name",
    );
    assert!(
        contains(&body, b"detached"),
        "detached: true is carried on the wire",
    );
    let decoded: Effect = decode_body(&body).expect("decode detached RunCommand");
    assert_eq!(decoded, effect);

    // The `EffectResult` reply shape is unchanged — a detached launch reuses it,
    // with `ok` meaning "the launch succeeded" (see the proto docs).
    round_trip_host(&HostMsg::EffectResult {
        id: 11,
        outcome: EffectOutcome {
            ok: true,
            output: Some("launched unit trollshell-launch-caw-11.service".into()),
        },
    });
}

// ── #893: the shader widget ──────────────────────────────────────────────────

/// A `Shader` node round-trips through the wire with every field intact, in
/// both of the shapes that differ on it: a tooltipped `R32f` strip at `scale: 2`
/// and a bare `Rgba8` texel at `scale: 1`.
///
/// The `data` blob is what this really pins. It rides as one `MessagePack`
/// `bin` (`serde_bytes`), not a per-byte integer array — the same encoding
/// `Pixels` uses, and the reason a megabyte of data costs a megabyte on the
/// wire rather than three.
///
/// **Falsified** by dropping `#[serde(with = "serde_bytes")]` from `data`: the
/// `bin` marker assertion goes red (and the frame roughly triples).
#[test]
fn shader_nodes_round_trip_with_their_data_as_one_bin_blob() {
    let strip = Node::Shader {
        id: Some("spectrum".into()),
        width: 144,
        height: 48,
        scale: 2,
        fragment: "void main() { fragColor = vec4(texture(u_data, v_uv).r); }\n".into(),
        data: 0.25f32
            .to_le_bytes()
            .into_iter()
            .chain((-0.5f32).to_le_bytes())
            .collect(),
        format: ShaderData::R32f,
        data_width: 2,
        data_height: 1,
        classes: vec!["ts-shader".into()],
        tooltip: Some("audio spectrum".into()),
    };
    let body = encode_body(&strip);
    assert!(contains(&body, b"Shader"), "externally tagged by name");
    assert!(contains(&body, b"R32f"), "the format rides by variant name");
    // `bin 8` (0xc4) with an 8-byte payload: the blob is one binary field, not
    // an array of eight integers.
    assert!(
        body.windows(2).any(|w| w == [0xc4, 0x08]),
        "data is a MessagePack bin blob",
    );
    assert_eq!(decode_body::<Node>(&body).expect("decode"), strip);

    let texel = Node::Shader {
        id: None,
        width: 32,
        height: 32,
        scale: 1,
        fragment: "void main() { fragColor = u_accent; }\n".into(),
        data: vec![0x10, 0x20, 0x30, 0xff],
        format: ShaderData::Rgba8,
        data_width: 1,
        data_height: 1,
        classes: vec![],
        tooltip: None,
    };
    let body = encode_body(&texel);
    assert!(
        !contains(&body, b"tooltip"),
        "a None tooltip stays off the wire (skip_serializing_if)",
    );
    assert_eq!(decode_body::<Node>(&body).expect("decode"), texel);
}

/// `scale` is a `#[serde(default = …)]` field on `Shader` exactly as it is on
/// `Pixels`, so a client that omits the key — a hand-rolled one in another
/// language, which is the whole point of a schema-anchored proto — decodes to
/// `1` rather than failing the frame.
///
/// Modeled with a replica of the variant minus `scale`, the same shape
/// `pixels_without_scale_decodes_old_frame_compat` uses.
///
/// **Falsified** by removing `#[serde(default = "pixels_scale_default")]` from
/// `Shader::scale`: the decode becomes a missing-field error.
#[test]
fn a_shader_frame_without_scale_decodes_to_one() {
    #[derive(serde::Serialize)]
    enum NodeNoScale {
        Shader {
            id: Option<String>,
            width: u32,
            height: u32,
            fragment: String,
            #[serde(with = "serde_bytes")]
            data: Vec<u8>,
            format: ShaderData,
            data_width: u32,
            data_height: u32,
            classes: Vec<String>,
        },
    }

    let body = encode_body(&NodeNoScale::Shader {
        id: None,
        width: 8,
        height: 8,
        fragment: "void main() { fragColor = u_fg; }\n".into(),
        data: vec![0x80],
        format: ShaderData::R8,
        data_width: 1,
        data_height: 1,
        classes: vec![],
    });
    assert!(
        !contains(&body, b"scale"),
        "the replica frame carries no scale key",
    );
    match decode_body::<Node>(&body).expect("decode a scale-less Shader") {
        Node::Shader { scale, .. } => assert_eq!(scale, 1, "absent scale means 1×"),
        other => panic!("decoded to {other:?}"),
    }
}

/// `ShaderData::bytes_per_texel` and the `data_len_ok` invariant it feeds — the
/// `Shader` analogue of `Pixels`'s `len == w * h * 4`, and the check that stops
/// the host handing GL a buffer shorter than the region it names.
///
/// **Falsified** by swapping the `checked_mul`s for plain `*`: the last case
/// wraps to a tiny product and a one-byte buffer satisfies the widest grid the
/// wire can express.
#[test]
fn shader_data_lengths_are_checked_in_wide_arithmetic() {
    assert_eq!(ShaderData::R8.bytes_per_texel(), 1);
    assert_eq!(ShaderData::Rgba8.bytes_per_texel(), 4);
    assert_eq!(ShaderData::R32f.bytes_per_texel(), 4);

    assert!(ShaderData::R8.data_len_ok(4, 2, 8));
    assert!(!ShaderData::R8.data_len_ok(4, 2, 7));
    assert!(!ShaderData::R8.data_len_ok(4, 2, 9));
    assert!(ShaderData::Rgba8.data_len_ok(4, 2, 32));
    assert!(ShaderData::R32f.data_len_ok(16, 1, 64));
    assert!(
        ShaderData::R8.data_len_ok(0, 0, 0),
        "an empty grid is consistent, if not drawable",
    );
    assert!(
        !ShaderData::R8.data_len_ok(u32::MAX, u32::MAX, 1),
        "a wrapped product must not validate a one-byte buffer",
    );
}

/// The two hygiene caps keep the numbers #893 settled, and the data cap stays
/// under `MAX_FRAME_LEN` so the frame limit is not silently standing in for it.
///
/// Numbers in a test rather than only in a doc line because both are quoted in
/// the `Node::Shader` contract, in the SDK builder's refusal and in the host's
/// placeholder path — three places that have to agree.
#[test]
fn the_shader_hygiene_caps_keep_their_settled_numbers() {
    assert_eq!(MAX_SHADER_SOURCE_BYTES, 16 * 1024, "16 KiB of source");
    assert_eq!(MAX_SHADER_DATA_BYTES, 4 * 1024 * 1024, "4 MiB of data");
    const {
        assert!(
            MAX_SHADER_DATA_BYTES < MAX_FRAME_LEN,
            "the data cap must bite before the frame limit does",
        );
    }
}

/// #893's generation is **3**, it bumps the census `VOCAB`, and it leaves
/// `VOCAB_UNCONDITIONAL` alone — #882's rule, applied a second time.
///
/// That pairing is the whole compat story: a plugin rebuilt on this SDK still
/// stamps generation 1 and so still clears a pre-#893 host's `check_vocab`,
/// while `negotiated_vocab` only reaches `SHADER_VOCAB` against a host that
/// advertised it in `Hello`.
///
/// **Falsified** by bumping `VOCAB_UNCONDITIONAL` to 3 as well (the third
/// assertion goes red, and with it every older shell's acceptance of a rebuilt
/// plugin), or by leaving `VOCAB` at 2 (the second).
#[test]
fn the_shader_generation_bumps_the_census_only() {
    assert_eq!(SHADER_VOCAB, 3, "#893 is generation 3");
    // `>=`, not `==`: #966's viewport is generation 4, so the shader generation
    // is no longer the newest. That the census reaches the *newest* variant is
    // pinned by `the_viewport_generation_bumps_the_census_only` below, which is
    // where the next appended variant moves the equality to.
    const {
        assert!(
            VOCAB >= SHADER_VOCAB,
            "the census must still cover the shader generation",
        );
    }
    assert_eq!(
        VOCAB_UNCONDITIONAL, 1,
        "a negotiated variant does not move the unconditional ceiling",
    );

    let m = Manifest::new("shader-plugin", Mount::SidebarTop);
    // `>=` for the same reason as above: a host advertising today's census
    // negotiates generation 4, which still unlocks shaders.
    assert!(
        m.negotiated_vocab(VOCAB) >= SHADER_VOCAB,
        "a host advertising the census negotiates the shader generation",
    );
    assert_eq!(
        m.negotiated_vocab(SHADER_VOCAB),
        SHADER_VOCAB,
        "…and a host advertising exactly generation 3 negotiates exactly it",
    );
    assert!(
        m.negotiated_vocab(VOCAB_UNCONDITIONAL) < SHADER_VOCAB,
        "a host that advertises nothing does not",
    );
    // The generation before this one: a shell on #882's vocabulary speaks preem
    // and not shaders, and the arithmetic says so with no special case.
    assert!(
        m.negotiated_vocab(2) < SHADER_VOCAB,
        "a #882-era host negotiates below the shader generation",
    );
}

/// #966's generation is **4**, it bumps the census `VOCAB`, and it leaves
/// `VOCAB_UNCONDITIONAL` alone — #882's rule, applied a third time.
///
/// **Falsified** by bumping `VOCAB_UNCONDITIONAL` to 4 as well (the third
/// assertion goes red, and with it every older shell's acceptance of a rebuilt
/// plugin), or by leaving `VOCAB` at 3 (the second).
#[test]
fn the_viewport_generation_bumps_the_census_only() {
    assert_eq!(SCROLLED_VOCAB, 4, "#966 is generation 4");
    // `>=`, not `==`: #1045's open-a-link intent is generation 5, so the
    // "newest variant" pin this test used to carry now lives on
    // `the_open_uri_generation_bumps_the_census_only` — appending the variant
    // after that one moves it again.
    const {
        assert!(
            VOCAB >= SCROLLED_VOCAB,
            "the census must still cover the viewport generation",
        );
    }
    assert_eq!(
        VOCAB_UNCONDITIONAL, 1,
        "a negotiated variant does not move the unconditional ceiling",
    );

    let m = Manifest::new("agents", Mount::SidebarTop);
    // `>=` for the same reason as above: a host advertising today's census
    // negotiates generation 5, which still unlocks viewports.
    assert!(
        m.negotiated_vocab(VOCAB) >= SCROLLED_VOCAB,
        "a host advertising the census negotiates the viewport generation",
    );
    assert_eq!(
        m.negotiated_vocab(SCROLLED_VOCAB),
        SCROLLED_VOCAB,
        "…and a host advertising exactly generation 4 negotiates exactly it",
    );
    assert!(
        m.negotiated_vocab(VOCAB_UNCONDITIONAL) < SCROLLED_VOCAB,
        "a host that advertises nothing does not",
    );
    // The generation before this one: a shell on #893's vocabulary speaks
    // shaders and not viewports, and the arithmetic says so with no special case.
    assert!(
        m.negotiated_vocab(SHADER_VOCAB) < SCROLLED_VOCAB,
        "a #893-era host negotiates below the viewport generation",
    );
    // …and a plugin rebuilt on this SDK still clears a pre-#966 host's check,
    // which is the whole reason the variant is negotiated rather than declared
    // unconditional.
    assert_eq!(
        m.vocab, VOCAB_UNCONDITIONAL,
        "the stamped generation an old host exact-checks did not move",
    );
}

/// `Capability::Shader` is an ordinary externally-tagged capability: it rides
/// the wire as its bare name and round-trips like the thirteen before it, and
/// declaring it does not change the generation the manifest stamps.
#[test]
fn the_shader_capability_is_an_ordinary_manifest_capability() {
    let mut m = Manifest::new("shader-plugin", Mount::SidebarTop);
    m.capabilities = vec![Capability::Shader];
    let body = encode_body(&m);
    assert!(contains(&body, b"Shader"), "tagged by variant name");
    let back: Manifest = decode_body(&body).expect("decode");
    assert_eq!(back.capabilities, vec![Capability::Shader]);
    assert_eq!(
        back.vocab, VOCAB_UNCONDITIONAL,
        "declaring the cap does not move the stamped generation",
    );
    back.check_vocab().expect("still clears a same-vocab host");
}

// ── OpenUri effect + capability (#1045) ──────────────────────────────────────

#[test]
fn open_uri_round_trips_and_is_name_tagged() {
    let effect = Effect::open_uri(14, "https://pr1ma.darkest.space/agents/argus");
    assert_eq!(
        effect,
        Effect::OpenUri {
            id: 14,
            uri: "https://pr1ma.darkest.space/agents/argus".into(),
        },
        "Effect::open_uri is the constructor for the variant",
    );
    let body = encode_body(&effect);
    assert!(
        contains(&body, b"OpenUri"),
        "externally tagged by variant name",
    );
    assert!(contains(&body, b"uri"), "the destination is a named field");
    let decoded: Effect = decode_body(&body).expect("decode OpenUri");
    assert_eq!(decoded, effect);
}

/// The direction that decides the `VOCAB` question (#1045).
///
/// An unknown **field** is skipped — that is why `Node::Row`'s `tooltip` and
/// `RunCommand`'s `detached` needed no bump (see the tests above). An unknown
/// **variant** is not: `rmp-serde` fails the whole body, which on a live socket
/// is a dropped frame and, with an SDK that redials, the #437 crash-loop. This
/// pins that difference rather than asserting it in a doc comment.
///
/// **Falsified** by giving `Effect` a `#[serde(other)]` catch-all: the first
/// assertion would then decode instead of erroring.
#[test]
fn an_older_host_cannot_decode_an_open_uri_at_all() {
    // The pre-#1045 effect vocabulary, as an older host's decoder sees it. Only
    // the variants this test needs — an unknown *variant* is rejected on the
    // tag, so the rest of the set makes no difference to the outcome.
    #[derive(serde::Deserialize, PartialEq, Debug)]
    enum EffectOld {
        Notify { summary: String, body: String },
    }

    let body = encode_body(&Effect::open_uri(1, "https://example.invalid/"));
    let err = decode_body::<EffectOld>(&body)
        .expect_err("a pre-#1045 host cannot decode an appended variant");
    assert!(
        matches!(err, ProtoError::Decode(_)),
        "the whole frame fails to decode; it is not skipped: {err:?}",
    );

    // The control: an effect that existed before #1045 still decodes on that
    // same old decoder, so the failure above is about the new *variant* and not
    // about the mirror enum being wrong.
    let old_body = encode_body(&Effect::Notify {
        summary: "Timer done".into(),
        body: "25:00 timer finished".into(),
    });
    let old: EffectOld = decode_body(&old_body).expect("a pre-#1045 effect still decodes");
    assert_eq!(
        old,
        EffectOld::Notify {
            summary: "Timer done".into(),
            body: "25:00 timer finished".into(),
        },
    );
}

/// #1045's generation is **5**, it bumps the census `VOCAB`, and it leaves
/// `VOCAB_UNCONDITIONAL` alone — the same outcome as #882/#893/#966, reached by
/// a different argument.
///
/// The three before it are safe because the plugin waits for a `Hello`. This one
/// is safe **for a plugin that declares the capability it emits**: the host only
/// brokers an effect whose gating cap the manifest named, and
/// `Capability::OpenUri` is itself undecodable on a pre-#1045 host, so that
/// plugin never gets past `Register` — pinned by
/// `an_older_host_cannot_decode_an_open_uri_capability` below. That condition is
/// a plugin-authoring property and nothing enforces it; the residual (an
/// undeclared emit registers fine on an old host and then crash-loops on the
/// first render frame) is pinned by
/// `an_undeclared_open_uri_still_registers_on_an_old_host` and argued on
/// `OPEN_URI_VOCAB`. Bumping the unconditional ceiling would catch that one
/// authoring bug at the cost of a handshake refusal for every plugin rebuilt on
/// this SDK that never opens a link — the trade #882/#893/#966 each declined.
///
/// The "newest variant" pin has since moved on to `SIDEBAR_RIGHT_VOCAB` (#1158)
/// — the migration this paragraph predicted, kept here as
/// `OPEN_URI_VOCAB <= VOCAB` (the census never shrinks past a shipped
/// generation) while `the_sidebar_right_generation_bumps_the_census_only` holds
/// the equality against the current newest.
///
/// **Falsified** by bumping `VOCAB_UNCONDITIONAL` to 5 as well (the third
/// assertion goes red, and with it every older shell's acceptance of a rebuilt
/// plugin), or by lowering `VOCAB` below 5 (the second).
#[test]
fn the_open_uri_generation_bumps_the_census_only() {
    assert_eq!(OPEN_URI_VOCAB, 5, "#1045 is generation 5");
    const {
        assert!(
            OPEN_URI_VOCAB <= VOCAB,
            "the census counts it, and never un-counts a shipped generation",
        );
    }
    assert_eq!(
        VOCAB_UNCONDITIONAL, 1,
        "an appended variant does not move the unconditional ceiling",
    );

    let m = Manifest::new("agents", Mount::SidebarTop);
    assert_eq!(
        m.vocab, VOCAB_UNCONDITIONAL,
        "the stamped generation an old host exact-checks did not move",
    );
    m.check_vocab()
        .expect("a plugin rebuilt on this SDK still clears a same-vocab host");
    // The generation before this one: a #966-era shell speaks viewports and not
    // this, and the arithmetic says so with no special case.
    assert!(
        m.negotiated_vocab(SCROLLED_VOCAB) < OPEN_URI_VOCAB,
        "a #966-era host negotiates below the open-a-link generation",
    );
    assert!(
        m.negotiated_vocab(VOCAB) >= OPEN_URI_VOCAB,
        "…and a host advertising the census negotiates at least it",
    );
}

/// #1158's right-sidebar mounts are generation 6, and — like the four before it
/// — they bump the **census only**.
///
/// The reason differs from all four, and that is the whole point of the const's
/// doc: #882/#893/#966 are safe because the plugin waits for a `Hello`, #1045
/// because its gating capability is itself undecodable on an old host. A `Mount`
/// can do neither. It rides inside the `Register` frame that *carries*
/// `Manifest::vocab`, so a pre-#1158 host fails `rmp-serde` on the frame and
/// drops the connection before `check_vocab` is ever reached — the handshake
/// refusal the counter exists to produce is structurally unreachable here, which
/// is exactly why bumping the unconditional ceiling would buy nothing and cost
/// every rebuilt plugin its acceptance by an older shell.
///
/// The last assertion states that unreachability as a fact rather than prose: a
/// manifest on a right mount still stamps the generation an old host accepts, so
/// `check_vocab` is not what stops it — the decode is.
///
/// **Falsified** by bumping `VOCAB_UNCONDITIONAL` to 6 (the third assertion reds,
/// and with it every older shell's acceptance of a rebuilt plugin), or by leaving
/// `VOCAB` at 5 while `SIDEBAR_RIGHT_VOCAB` is 6 (the second).
#[test]
fn the_sidebar_right_generation_bumps_the_census_only() {
    assert_eq!(SIDEBAR_RIGHT_VOCAB, 6, "#1158 is generation 6");
    // `<=`, not `==` since #1252: the "census reaches the newest variant" pin
    // moved on to `the_sparkline_generation_bumps_the_census_only`.
    const {
        assert!(
            SIDEBAR_RIGHT_VOCAB <= VOCAB,
            "the census counts it, and never un-counts a shipped generation",
        );
    }
    assert_eq!(
        VOCAB_UNCONDITIONAL, 1,
        "an appended variant does not move the unconditional ceiling",
    );

    let m = Manifest::new("clock-demo", Mount::SidebarRightTop);
    assert_eq!(
        m.vocab, VOCAB_UNCONDITIONAL,
        "a right-mounted plugin stamps the same generation every other plugin does",
    );
    m.check_vocab()
        .expect("and clears a same-vocab host's check like any other");
    assert!(
        m.vocab < SIDEBAR_RIGHT_VOCAB,
        "so the handshake counter is NOT what keeps this mount away from an \
         older host — the `Register` decode is (see the const's doc)",
    );
}

/// #1252's trend line is generation **7**, it bumps the census, and it leaves
/// `VOCAB_UNCONDITIONAL` alone — the `Hello`-negotiated rule #882/#893/#966
/// set, applied a fourth time.
///
/// Its predecessor is the first one that is *not* `Hello`-negotiated (#1158's
/// mounts), so this is also where "a shell on the previous generation
/// negotiates below this one" is checked against a census-only generation:
/// a generation-6 shell advertises 6 in its `Hello`, and the arithmetic keeps
/// the variant away from it with no special case.
///
/// **Falsified** by bumping `VOCAB_UNCONDITIONAL` to 7 (the third assertion
/// reds, and with it every older shell's acceptance of a rebuilt plugin), or by
/// leaving `VOCAB` at 6 (the second), or by `SPARKLINE_VOCAB = 6` (the
/// generation-6 assertion).
#[test]
fn the_sparkline_generation_bumps_the_census_only() {
    assert_eq!(SPARKLINE_VOCAB, 7, "#1252 is generation 7");
    // `<=`, not `==` since #1427: the "census reaches the newest variant" pin
    // moved on to `the_page_visible_generation_bumps_the_census_only`.
    const {
        assert!(
            SPARKLINE_VOCAB <= VOCAB,
            "the census counts it, and never un-counts a shipped generation",
        );
    }
    assert_eq!(
        VOCAB_UNCONDITIONAL, 1,
        "a negotiated variant does not move the unconditional ceiling",
    );

    let m = Manifest::new("stats", Mount::BarRight);
    assert_eq!(
        m.vocab, VOCAB_UNCONDITIONAL,
        "the stamped generation an old host exact-checks did not move",
    );
    m.check_vocab()
        .expect("a plugin rebuilt on this SDK still clears a same-vocab host");
    assert!(
        m.negotiated_vocab(VOCAB) >= SPARKLINE_VOCAB,
        "a host advertising today's census negotiates the trend line",
    );
    assert_eq!(
        m.negotiated_vocab(SPARKLINE_VOCAB),
        SPARKLINE_VOCAB,
        "…and so does a generation-7 shell, which advertises exactly it",
    );
    assert!(
        m.negotiated_vocab(SIDEBAR_RIGHT_VOCAB) < SPARKLINE_VOCAB,
        "a generation-6 shell negotiates below it, so the plugin falls back",
    );
    assert!(
        m.negotiated_vocab(SCROLLED_VOCAB) < SPARKLINE_VOCAB,
        "…as does a #966-era one",
    );
    assert!(
        m.negotiated_vocab(VOCAB_UNCONDITIONAL) < SPARKLINE_VOCAB,
        "and a host that advertises nothing",
    );
}

/// #1427's page-visibility push is generation **8**, it bumps the census, and it
/// leaves `VOCAB_UNCONDITIONAL` alone — #1158's argument, applied to a
/// [`StateKey`] rather than a [`Mount`].
///
/// The last assertion is that argument as a fact: a manifest subscribing
/// `PageVisible` still stamps the generation an old host accepts, so
/// `check_vocab` is not what keeps the key away from a pre-#1427 host — the
/// `Register` decode is (pinned by
/// `an_older_host_cannot_decode_a_page_visible_subscription` below).
///
/// **Falsified** by bumping `VOCAB_UNCONDITIONAL` to 8 (the third assertion
/// reds, and with it every older shell's acceptance of a rebuilt plugin), by
/// leaving `VOCAB` at 7 (the second), or by `PAGE_VISIBLE_VOCAB = 7` (the
/// first).
#[test]
fn the_page_visible_generation_bumps_the_census_only() {
    assert_eq!(PAGE_VISIBLE_VOCAB, 8, "#1427 is generation 8");
    // `<=`, not `==` since #1419: the "census reaches the newest variant" pin
    // moved on to `the_multi_sparkline_generation_bumps_the_census_only`.
    const {
        assert!(
            PAGE_VISIBLE_VOCAB <= VOCAB,
            "the census counts it, and never un-counts a shipped generation",
        );
    }
    assert_eq!(
        VOCAB_UNCONDITIONAL, 1,
        "an appended variant does not move the unconditional ceiling",
    );

    let mut m = Manifest::new("stats", Mount::BarRight);
    m.subscribes = vec![StateKey::PageVisible];
    assert_eq!(
        m.vocab, VOCAB_UNCONDITIONAL,
        "a plugin that subscribes stamps the same generation every other plugin does",
    );
    m.check_vocab()
        .expect("…and clears a same-vocab host's check like any other");
    assert!(
        m.vocab < PAGE_VISIBLE_VOCAB,
        "so the handshake counter is NOT what keeps this key away from an \
         older host — the `Register` decode is (see the const's doc)",
    );
}

/// #1419's multi-series graph is generation **9**, it bumps the census, and it
/// leaves `VOCAB_UNCONDITIONAL` alone — the `Hello`-negotiated rule
/// #882/#893/#966/#1252 set, applied a fifth time.
///
/// Its predecessor (#1427's push) is census-only, so — as for #1252 over
/// #1158 — a shell on the previous generation advertises 8 and the arithmetic
/// keeps the variant away from it with no special case. The single-line
/// generation is checked too: a generation-7 shell draws a `Sparkline` and
/// must still negotiate below this one.
///
/// **Falsified** by bumping `VOCAB_UNCONDITIONAL` to 9 (the third assertion
/// reds, and with it every older shell's acceptance of a rebuilt plugin), by
/// leaving `VOCAB` at 8 (the second), or by `MULTI_SPARKLINE_VOCAB = 8` (the
/// first, and the generation-8 assertion).
#[test]
fn the_multi_sparkline_generation_bumps_the_census_only() {
    assert_eq!(MULTI_SPARKLINE_VOCAB, 9, "#1419 is generation 9");
    assert_eq!(
        VOCAB, MULTI_SPARKLINE_VOCAB,
        "the census reaches the newest appended variant",
    );
    assert_eq!(
        VOCAB_UNCONDITIONAL, 1,
        "a negotiated variant does not move the unconditional ceiling",
    );

    let m = Manifest::new("stats", Mount::BarRight);
    assert_eq!(
        m.vocab, VOCAB_UNCONDITIONAL,
        "the stamped generation an old host exact-checks did not move",
    );
    m.check_vocab()
        .expect("a plugin rebuilt on this SDK still clears a same-vocab host");
    assert_eq!(
        m.negotiated_vocab(VOCAB),
        MULTI_SPARKLINE_VOCAB,
        "a host advertising today's census negotiates the multi-series graph",
    );
    assert!(
        m.negotiated_vocab(PAGE_VISIBLE_VOCAB) < MULTI_SPARKLINE_VOCAB,
        "a generation-8 shell negotiates below it, so the plugin falls back",
    );
    assert!(
        m.negotiated_vocab(SPARKLINE_VOCAB) < MULTI_SPARKLINE_VOCAB,
        "…as does a generation-7 shell, which draws one line and not several",
    );
    assert!(
        m.negotiated_vocab(VOCAB_UNCONDITIONAL) < MULTI_SPARKLINE_VOCAB,
        "and a host that advertises nothing",
    );
}

/// The `HostMsg` set as a **pre-#1427** plugin decodes it: every variant up to
/// and including `Hello`, and not `PageVisibility`. Only the names matter
/// (external tagging is by name), so the bodies are catch-alls.
#[derive(Debug, serde::Deserialize)]
#[allow(dead_code)]
enum HostMsgPre1427 {
    StateSnapshot(serde::de::IgnoredAny),
    Event(serde::de::IgnoredAny),
    EffectResult(serde::de::IgnoredAny),
    SlotVisibility(serde::de::IgnoredAny),
    Accent(serde::de::IgnoredAny),
    AudioSpectrum(serde::de::IgnoredAny),
    ConsentDecision(serde::de::IgnoredAny),
    CalendarUpcoming(serde::de::IgnoredAny),
    SessionLocked(serde::de::IgnoredAny),
    NowPlaying(serde::de::IgnoredAny),
    DatasourceQuery(serde::de::IgnoredAny),
    DatasourceResult(serde::de::IgnoredAny),
    Ping(serde::de::IgnoredAny),
    Shutdown,
    Hello(serde::de::IgnoredAny),
}

/// The #305 half of #1427's compat story, pinned rather than asserted in prose.
///
/// A plugin built before #1427 keeps decoding every frame the host sent it
/// before — appending `PageVisibility` moved none of them — and **cannot**
/// decode `PageVisibility` itself: its `rmp-serde` fails the whole frame, which
/// with a redialling SDK is the #437 crash-loop. So the host's subscribe gate is
/// load-bearing, not a nicety: an unsubscribed connection must never be sent
/// this variant (the host side of that is pinned in `trollshell`'s
/// `plugins::tests`).
///
/// **Falsified** by adding `PageVisibility` to [`HostMsgPre1427`] — the second
/// half then decodes and reds, which is what shows the test measures the old
/// decoder and not the new one.
#[test]
fn a_pre_1427_plugin_decodes_every_old_push_but_not_page_visibility() {
    let old_frames = [
        HostMsg::SlotVisibility { visible: true },
        HostMsg::SessionLocked { locked: false },
        HostMsg::Ping { seq: 3 },
        HostMsg::Shutdown,
        HostMsg::Hello { vocab: VOCAB },
    ];
    for msg in &old_frames {
        decode_body::<HostMsgPre1427>(&encode_body(msg))
            .unwrap_or_else(|e| panic!("a pre-#1427 plugin still decodes {msg:?}: {e}"));
    }

    for visible in [true, false] {
        let body = encode_body(&HostMsg::PageVisibility { visible });
        assert!(
            contains(&body, b"PageVisibility"),
            "precondition: the variant is tagged by its name",
        );
        let err = decode_body::<HostMsgPre1427>(&body)
            .expect_err("an unknown variant tag must fail the whole frame");
        assert!(
            matches!(err, ProtoError::Decode(_)),
            "…as a decode error, the thing the subscribe gate exists to avoid: {err:?}",
        );
    }
}

/// The plugin → host half: a manifest that **subscribes** `PageVisible` cannot
/// register with a pre-#1427 host, and one that does not is byte-for-byte a
/// manifest that host has always accepted.
///
/// The first half is the cost [`StateKey::PageVisible`]'s doc names, and the
/// reason the SDK does not auto-declare the key: an older shell fails to decode
/// the `Register` frame and drops the connection. The second half is why that
/// cost is opt-in — appending the variant moved nothing for a plugin that never
/// names it.
///
/// **Falsified** by adding `PageVisible` to the old key list below (the first
/// half then decodes and reds).
#[test]
fn an_older_host_cannot_decode_a_page_visible_subscription() {
    /// `StateKey` as a pre-#1427 host decodes it.
    #[derive(Debug, PartialEq, serde::Deserialize)]
    enum StateKeyPre1427 {
        Clock,
        SlotVisible,
        Accent,
        AudioSpectrum,
        CalendarUpcoming,
        SessionLocked,
        NowPlaying,
    }
    /// The slice of a `Register` manifest this test reads; every other key is
    /// skipped, as a named-map decode does.
    #[derive(Debug, serde::Deserialize)]
    struct ManifestPre1427 {
        subscribes: Vec<StateKeyPre1427>,
    }

    let mut subscribing = Manifest::new("stats", Mount::BarRight);
    subscribing.subscribes = vec![StateKey::SlotVisible, StateKey::PageVisible];
    let err = decode_body::<ManifestPre1427>(&encode_body(&subscribing))
        .expect_err("a pre-#1427 host cannot decode a PageVisible subscription");
    assert!(
        matches!(err, ProtoError::Decode(_)),
        "…and says so with a decode error, not a misread key: {err:?}",
    );

    let mut plain = Manifest::new("stats", Mount::BarRight);
    plain.subscribes = vec![StateKey::SlotVisible];
    let old = decode_body::<ManifestPre1427>(&encode_body(&plain))
        .expect("a manifest that does not name the new key decodes on an old host");
    assert_eq!(old.subscribes, vec![StateKeyPre1427::SlotVisible]);
}

/// A **new** decoder still reads what an older peer sends: a pre-#1427 plugin's
/// manifest (no `PageVisible` anywhere) and a pre-#1427 host's frames decode on
/// this build unchanged. The committed-bytes form of the same claim is
/// `tests/golden.rs`, whose `host_msgs_v1` / `manifest_full_v1` fixtures predate
/// the variant; this is the per-key form, in the same file as the other half.
#[test]
fn a_new_decoder_reads_pre_1427_frames() {
    /// What a pre-#1427 plugin encodes for its subscriptions: the same names,
    /// minus the new one.
    #[derive(serde::Serialize)]
    enum StateKeyPre1427 {
        Clock,
        SlotVisible,
    }
    #[derive(serde::Serialize)]
    struct ManifestPre1427 {
        id: &'static str,
        proto: u16,
        vocab: u16,
        subscribes: Vec<StateKeyPre1427>,
        capabilities: Vec<Capability>,
        mount: Mount,
    }

    let body = encode_body(&ManifestPre1427 {
        id: "departures",
        proto: PROTO_VERSION,
        vocab: VOCAB_UNCONDITIONAL,
        subscribes: vec![StateKeyPre1427::Clock, StateKeyPre1427::SlotVisible],
        capabilities: vec![Capability::OpenPage],
        mount: Mount::SidebarBottom,
    });
    let m: Manifest = decode_body(&body).expect("a pre-#1427 manifest decodes on this build");
    assert_eq!(m.subscribes, vec![StateKey::Clock, StateKey::SlotVisible]);
    assert!(!m.subscribes.contains(&StateKey::PageVisible));
}

/// `Capability::OpenUri` parses out of a manifest like the fourteen before it —
/// an ordinary externally-tagged capability, tagged by its bare name, that does
/// not move the generation the manifest stamps.
#[test]
fn the_open_uri_capability_is_an_ordinary_manifest_capability() {
    let mut m = Manifest::new("agents", Mount::SidebarTop);
    m.capabilities = vec![Capability::Notify, Capability::OpenUri];
    let body = encode_body(&m);
    assert!(contains(&body, b"OpenUri"), "tagged by variant name");
    let back: Manifest = decode_body(&body).expect("decode a manifest declaring OpenUri");
    assert_eq!(
        back.capabilities,
        vec![Capability::Notify, Capability::OpenUri],
        "the declared caps round-trip in order",
    );
    assert_eq!(
        back.vocab, VOCAB_UNCONDITIONAL,
        "declaring the cap does not move the stamped generation",
    );
    back.check_vocab().expect("still clears a same-vocab host");
}

/// The other half of the census-only argument (#1045): the capability a plugin
/// must declare to emit `OpenUri` at all is *itself* a variant a pre-#1045 host
/// cannot decode, so the whole `Register` frame fails there — the connection is
/// refused at the handshake, before any render frame carrying the effect could
/// be sent. That is why the effect can be emitted unprompted without moving
/// `VOCAB_UNCONDITIONAL`.
#[test]
fn an_older_host_cannot_decode_an_open_uri_capability() {
    // A pre-#1045 host's capability vocabulary, as its decoder sees it.
    #[derive(serde::Deserialize, PartialEq, Debug)]
    enum CapabilityOld {
        Notify,
    }
    #[derive(serde::Deserialize, PartialEq, Debug)]
    struct ManifestOld {
        capabilities: Vec<CapabilityOld>,
    }

    let mut m = Manifest::new("agents", Mount::SidebarTop);
    m.capabilities = vec![Capability::Notify, Capability::OpenUri];
    let err = decode_body::<ManifestOld>(&encode_body(&m))
        .expect_err("a pre-#1045 host cannot decode the appended capability");
    assert!(
        matches!(err, ProtoError::Decode(_)),
        "the Register frame fails to decode: {err:?}",
    );

    // Control: the same manifest without the new cap decodes on that same old
    // decoder, so the failure above is the capability and not the mirror struct.
    m.capabilities = vec![Capability::Notify];
    let old: ManifestOld =
        decode_body(&encode_body(&m)).expect("a manifest without the new cap still decodes");
    assert_eq!(old.capabilities, vec![CapabilityOld::Notify]);
}

/// The **residual** the census-only argument leaves behind (#1045, review F2).
///
/// The argument for leaving `VOCAB_UNCONDITIONAL` at 1 is that a plugin emitting
/// `OpenUri` must have declared `Capability::OpenUri`, and that capability is
/// what a pre-#1045 host chokes on at `Register`. That is an authoring property,
/// not a wire property: nothing SDK-side gates which effects an author emits
/// (`hytte-plugin`'s crate docs say so in as many words). So the residual is a
/// plugin that emits the effect and *forgets* the capability — and this pins
/// what happens to it, as a fact rather than as prose, so the next author
/// appending an `Effect` variant inherits the true statement and not an absolute
/// one.
///
/// Both halves matter: the `Register` **succeeds** on the old host (so the
/// plugin mounts and looks healthy) and the render frame **fails** (so it
/// crash-loops on the first click that emits one) — the #437 hazard exactly.
///
/// **Falsified** by giving `Effect` a `#[serde(other)]` catch-all (the second
/// half stops erroring), or by anything that made the manifest itself
/// undecodable without the cap (the first half stops decoding, which would mean
/// the residual had closed and this test should be deleted along with the
/// paragraph on `OPEN_URI_VOCAB`).
#[test]
fn an_undeclared_open_uri_still_registers_on_an_old_host() {
    // A pre-#1045 host's decoders, for the two frames that matter.
    #[derive(serde::Deserialize, PartialEq, Debug)]
    enum CapabilityOld {
        Notify,
    }
    #[derive(serde::Deserialize, PartialEq, Debug)]
    struct ManifestOld {
        id: String,
        capabilities: Vec<CapabilityOld>,
        #[serde(default)]
        vocab: u16,
    }
    #[derive(serde::Deserialize, PartialEq, Debug)]
    enum EffectOld {
        Notify { summary: String, body: String },
    }

    // The authoring mistake: the effect is emitted, the capability is not
    // declared.
    let mut manifest = Manifest::new("agents", Mount::SidebarTop);
    manifest.capabilities = vec![Capability::Notify];

    // Half one — the handshake goes through. The manifest carries no unknown
    // variant, and it still stamps the unconditional generation, so the old
    // host's `check_vocab` is cleared too: nothing warns, nothing is refused.
    let old: ManifestOld = decode_body(&encode_body(&manifest))
        .expect("a manifest that never names the new cap decodes on a pre-#1045 host");
    assert_eq!(old.capabilities, vec![CapabilityOld::Notify]);
    assert_eq!(
        old.vocab, VOCAB_UNCONDITIONAL,
        "…and stamps a generation that old host accepts",
    );
    assert!(
        old.vocab < OPEN_URI_VOCAB,
        "which is exactly why the handshake does not catch this",
    );

    // Half two — and then the first render frame carrying the effect does not
    // decode at all. On a live socket that is a dropped frame, and with a
    // redialing SDK it is the #437 crash-loop.
    let effect = Effect::open_uri(1, "https://pr1ma.darkest.space/agents/argus");
    let err = decode_body::<EffectOld>(&encode_body(&effect))
        .expect_err("the render frame's effect is undecodable on that same old host");
    assert!(
        matches!(err, ProtoError::Decode(_)),
        "the whole body fails; an unknown variant is not skipped: {err:?}",
    );

    // The control: the identical render frame *without* the new effect decodes
    // fine on that decoder, so half two is about the appended variant and not
    // about the mirror enum being wrong.
    let benign = Effect::Notify {
        summary: "Timer done".into(),
        body: "25:00 timer finished".into(),
    };
    let decoded: EffectOld = decode_body(&encode_body(&benign))
        .expect("a pre-#1045 effect in the same frame position still decodes");
    assert_eq!(
        decoded,
        EffectOld::Notify {
            summary: "Timer done".into(),
            body: "25:00 timer finished".into(),
        },
        "…and decodes to the same thing, so the mirror enum is right",
    );
}

/// `Capability` is **one variant away from a `MessagePack` width crossing**
/// (#1045, review F4).
///
/// `rmp-serde` encodes a 15-element `Vec` with a one-byte `fixarray` header
/// (`0x9f`); the 16th element crosses to `array16` (`dc 00 10`), which is three
/// bytes. So appending capability number 16 shifts **every byte after the
/// capability array** in `manifest_full_v1` and `plugin_register_v1` — the two
/// golden fixtures that carry a full capability list.
///
/// That is not a compat break (both encodings decode), but it does end the
/// property that made #882/#893/#966/#1045's fixture diffs auditable at a
/// glance: "every pre-existing byte keeps its position". Whoever appends the
/// 16th capability should expect a fixture diff that looks alarming and is not,
/// and should say so in the PR — this test is where that fact is parked, and it
/// goes red in the same commit that needs to read it.
/// The list is kept honest by an **exhaustive match**, not by a count: append a
/// variant to `Capability` and this stops compiling, which is the point — the
/// author lands in the docs above before they regenerate a fixture.
#[test]
fn the_capability_list_is_one_variant_from_an_array16_header() {
    let all = [
        Capability::OpenPage,
        Capability::Niri,
        Capability::Media,
        Capability::Audio,
        Capability::RunCommand,
        Capability::RaiseOsd,
        Capability::Notify,
        Capability::Consent,
        Capability::Calendar,
        Capability::SessionState,
        Capability::NowPlaying,
        Capability::DatasourceQuery,
        Capability::DatasourceProvider,
        Capability::Shader,
        Capability::OpenUri,
    ];
    for cap in all {
        // No wildcard arm on purpose: a 16th variant makes this non-exhaustive
        // and the test fails to compile until the array above is extended too.
        match cap {
            Capability::OpenPage
            | Capability::Niri
            | Capability::Media
            | Capability::Audio
            | Capability::RunCommand
            | Capability::RaiseOsd
            | Capability::Notify
            | Capability::Consent
            | Capability::Calendar
            | Capability::SessionState
            | Capability::NowPlaying
            | Capability::DatasourceQuery
            | Capability::DatasourceProvider
            | Capability::Shader
            | Capability::OpenUri => {}
        }
    }
    assert_eq!(all.len(), 15, "fifteen capabilities today");

    // The array header is the first byte of the encoded `Vec`, so this reads the
    // width directly rather than searching for a byte pattern that could occur
    // anywhere in a payload.
    let caps = encode_body(&all.to_vec());
    assert_eq!(
        caps[0], 0x9f,
        "15 elements still fit MessagePack's one-byte fixarray header",
    );

    // …and the crossing this test exists to warn about, demonstrated rather
    // than asserted in prose: one more element and the header is three bytes.
    let mut sixteen = all.to_vec();
    sixteen.push(Capability::OpenUri);
    let wider = encode_body(&sixteen);
    assert_eq!(
        &wider[..3],
        &[0xdc, 0x00, 0x10],
        "the 16th element crosses to array16, shifting every byte after it",
    );
}

/// The pre-#947 shape of the variant, as an older host's decoder sees it —
/// five fields, no `choices`.
///
/// A hand-mirror rather than a version of the real type, because the point is
/// to decode *today's* bytes with *yesterday's* struct, and cargo cannot link
/// two versions of this crate.
#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
enum OldEffect {
    RequestConsent {
        request_id: u64,
        agent: String,
        datasource: String,
        scope: String,
        detail: String,
    },
}

/// #1140's review, LOW-4. The **reverse** compat direction, which is the
/// load-bearing safety argument for skipping the `VOCAB` bump and which
/// `the_consent_choice_set_is_an_additive_skipped_field` only asserts forwards.
///
/// A newer plugin asking an older host for the approval card must degrade to
/// "wrong label, right outcome" — the host skips the key it has never heard of
/// and draws the four-button card, whose timeout denies. If it instead *failed*
/// the body, the frame would die, the SDK would redial, and #437's near-silent
/// crash-loop would be back for every approval prompt.
///
/// Falsification: put `#[serde(deny_unknown_fields)]` on `OldEffect`'s variant
/// — which is what a future hardening of the real type would amount to — and
/// the `expect` fails.
#[test]
fn an_old_host_skips_the_new_choices_key_instead_of_failing() {
    let body = encode_body(&Effect::RequestConsent {
        request_id: 7,
        agent: "trollshell-choom".into(),
        datasource: String::new(),
        scope: "merge a reviewed config PR".into(),
        detail: "request #7".into(),
        choices: ConsentChoices::Approval,
    });
    assert!(
        contains(&body, b"choices"),
        "the two-button card does put the key on the wire"
    );

    let old: OldEffect = rmp_serde::from_slice(&body)
        .expect("an older host must skip the unknown `choices` key, not fail the body");
    assert_eq!(
        old,
        OldEffect::RequestConsent {
            request_id: 7,
            agent: "trollshell-choom".to_owned(),
            datasource: String::new(),
            scope: "merge a reviewed config PR".to_owned(),
            detail: "request #7".to_owned(),
        },
        "and every field it does know decodes unchanged"
    );
}

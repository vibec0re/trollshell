//! The reducer, driven with no host and no hive.
//!
//! `Plugin` has no transport surface, so every one of these builds a model
//! with [`hytte_plugin::cmd_channel`] — the shape that crate's own docs name
//! for exactly this — folds inputs into it, and reads back the effects it
//! returned plus the frames it queued on the command lane.
//!
//! The command lane is where the interesting assertions live: a click's
//! *visible* result is a re-render, but its *consequential* result is the JSON
//! line that reaches `host.sock`, so these pin the bytes.

use hytte_config::subsystem::Subsystem as _;
use hytte_plugin::proto::{Effect, EffectOutcome, EventKind, Page};
use hytte_plugin::{CmdReceiver, Input, Plugin, cmd_channel};
use hytte_plugin_agents::Agents;
use hytte_plugin_agents::config::AgentsConfig;
use hytte_plugin_agents::hive::client::HiveError;
use hytte_plugin_agents::hive::wire::{AgentStatusRow, Request, Response, Scope, VersionMismatch};
use hytte_plugin_agents::model::{Hive, Status};
use hytte_plugin_agents::plugin::card_of;
use hytte_plugin_agents::poll::{Cmd, Msg};
use hytte_plugin_agents::window::Probe;

// ── harness ──────────────────────────────────────────────────────────────────

fn model() -> (Agents, CmdReceiver<Cmd>) {
    let (tx, rx) = cmd_channel();
    (Agents::with_cmds(tx), rx)
}

/// Decode a `tests/fixtures/*.json` line into the roster it carries — the
/// same bytes `fake_socket.rs` puts through the real client, so the reducer
/// and the wire tests cannot drift apart.
fn roster(fixture: &str) -> Vec<AgentStatusRow> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    let body = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing fixture {} ({e})", path.display()));
    let resp: Response = serde_json::from_str(body.trim()).expect("the fixture decodes");
    resp.agent_statuses.expect("the fixture carries a roster")
}

fn status(rows: Vec<AgentStatusRow>) -> Input<Msg> {
    Input::App(Msg::Status(Ok(rows)))
}

/// A click the host could not attribute to a screen — `output: None`, which
/// is what the drawer panel sends and what every event carried before #1050.
/// The card reads no `output`, so this is the whole surface these tests need.
fn click(id: &str) -> Input<Msg> {
    Input::event(id, EventKind::Click)
}

/// Every frame queued on the command lane so far, as the JSON lines they will
/// become on the socket.
fn lines(rx: &mut CmdReceiver<Cmd>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        if let Cmd::Send(req) = cmd {
            out.push(serde_json::to_string(&req).expect("a Request serializes"));
        }
    }
    out
}

/// Every command queued, including the visibility ones.
fn cmds(rx: &mut CmdReceiver<Cmd>) -> Vec<Cmd> {
    let mut out = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        out.push(cmd);
    }
    out
}

// ── folding a poll ───────────────────────────────────────────────────────────

#[test]
fn a_poll_becomes_a_roster_and_a_failure_becomes_one_parked_row() {
    let (mut m, _rx) = model();
    assert_eq!(m.hive, Hive::Connecting);

    m.update(status(roster("agent_status_grouped.json")));
    assert_eq!(m.hive.agents().len(), 3);
    assert_eq!(m.hive.agents()[0].name.as_str(), "trollshell-choom");

    m.update(Input::App(Msg::Status(Err(HiveError::Unreachable {
        reason: "no socket — hive-c0re is not running".to_owned(),
    }))));
    assert_eq!(
        m.hive,
        Hive::Unreachable {
            reason: "no socket — hive-c0re is not running".to_owned()
        }
    );
    assert!(m.hive.agents().is_empty());
}

/// A version mismatch gets its **own** state, not the generic unreachable one:
/// "the hive is down" and "I refuse to read this hive" are different things
/// for an operator to see.
#[test]
fn a_version_mismatch_gets_its_own_state() {
    let (mut m, _rx) = model();
    m.update(Input::App(Msg::Status(Err(HiveError::Version(
        VersionMismatch {
            theirs: 99,
            ours: 1,
        },
    )))));
    assert_eq!(
        m.hive,
        Hive::Incompatible(VersionMismatch {
            theirs: 99,
            ours: 1
        })
    );
}

/// A hive that **answered** — with `ok: false`, or with a line this build
/// cannot parse — is up, and must not be labelled unreachable. The two send
/// the operator to different places: one is a `systemctl` problem, the other
/// is not.
///
/// Falsification: fold `Refused`/`Protocol` back into the `Err(e)` catch-all
/// and the first two assertions go red.
#[test]
fn a_reachable_hive_that_refuses_is_not_labelled_unreachable() {
    let (mut m, _rx) = model();

    m.update(Input::App(Msg::Status(Err(HiveError::Refused {
        reason: "agent \"ghost\" is not managed by this hive".to_owned(),
    }))));
    assert_eq!(
        m.hive,
        Hive::Error {
            reason: "agent \"ghost\" is not managed by this hive".to_owned()
        }
    );

    m.update(Input::App(Msg::Status(Err(HiveError::Protocol {
        reason: "unparseable answer: expected value".to_owned(),
    }))));
    assert!(
        matches!(m.hive, Hive::Error { .. }),
        "an unusable answer is still a reachable hive: {:?}",
        m.hive
    );

    // …and the genuinely unreachable case keeps its own state.
    m.update(Input::App(Msg::Status(Err(HiveError::Unreachable {
        reason: "no socket — hive-c0re is not running".to_owned(),
    }))));
    assert!(matches!(m.hive, Hive::Unreachable { .. }), "{:?}", m.hive);
}

/// A row whose name hyperhive's own `Ident` would refuse never becomes a row —
/// every button on it would address the daemon with a name it rejects at
/// deserialize time, so the row would render live controls that cannot work.
///
/// Falsification: widen `AgentName::parse` back to spec §11.2's
/// `[A-Za-z0-9_-]` and this goes red.
#[test]
fn a_row_named_outside_hyperhives_ident_charset_is_dropped() {
    let (mut m, _rx) = model();
    m.update(status(vec![
        row("good-agent", false, false),
        row("Agent_9", false, false),
        row("SHOUTING", false, false),
    ]));
    let names: Vec<&str> = m.hive.agents().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["good-agent"],
        "only names hyperhive's Ident accepts may render"
    );
}

/// §11 rule two: a name that fails the whitelist never becomes a row, and the
/// legitimate rows around it survive.
///
/// Falsification: drop the `AgentName::parse` guard in `fold_status` and the
/// roster grows to two, putting `../etc/passwd` into a node id.
#[test]
fn a_row_whose_name_fails_the_whitelist_is_dropped_not_rendered() {
    let (mut m, _rx) = model();
    let rows = roster("agent_status_bad_name.json");
    assert_eq!(rows.len(), 2, "the fixture carries one good and one bad");
    m.update(status(rows));
    let agents = m.hive.agents();
    assert_eq!(agents.len(), 1, "the illegal name must not become a row");
    assert_eq!(agents[0].name.as_str(), "good");
}

/// The §6.2 precedence fixture, folded end to end: five agents, five states,
/// in the hive's own order.
#[test]
fn the_precedence_fixture_renders_one_state_per_row() {
    let (mut m, _rx) = model();
    m.update(status(roster("agent_status_precedence.json")));
    let got: Vec<(&str, Status)> = m
        .hive
        .agents()
        .iter()
        .map(|a| (a.name.as_str(), a.status()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("wedged", Status::Failed),
            ("locked-out", Status::NeedsLogin),
            ("parked", Status::Paused),
            ("off", Status::Stopped),
            ("busy", Status::Running),
        ]
    );
    // The harness text is the running row's second line, verbatim.
    assert_eq!(m.hive.agents()[4].status_line(), "running the P1 gate");
    // …and the badge is orthogonal: `off` is stopped AND needs an update.
    assert!(m.hive.agents()[3].needs_update());
}

// ── the pause button ─────────────────────────────────────────────────────────

/// A click on `pause:<name>` emits exactly one `SetPaused` with the flipped
/// bool, and the row flips optimistically while it is in flight.
#[test]
fn a_pause_click_emits_one_set_paused_with_the_flipped_bool() {
    let (mut m, mut rx) = model();
    m.update(status(roster("agent_status_grouped.json")));

    // `trollshell-choom` is running and unpaused → the click asks to pause.
    let fx = m.update(click("pause:trollshell-choom"));
    assert!(fx.is_empty(), "pause is a command, not a shell effect");
    assert_eq!(
        lines(&mut rx),
        vec![r#"{"cmd":"set_paused","name":"trollshell-choom","paused":true}"#.to_owned()]
    );
    assert!(
        m.hive.agent(&name("trollshell-choom")).unwrap().paused(),
        "the row flips optimistically"
    );

    // `nixos-choom` is already paused → the click asks to resume.
    m.update(click("pause:nixos-choom"));
    assert_eq!(
        lines(&mut rx),
        vec![r#"{"cmd":"set_paused","name":"nixos-choom","paused":false}"#.to_owned()]
    );
}

/// The optimistic flip lasts exactly until the next poll answers — **whatever
/// it says**. A write the hive refused must not leave a lie on screen.
///
/// Falsification: make `fold_status` preserve `pending_paused` when the poll
/// disagrees, and the second half of this test fails with the row still
/// claiming "paused" over a hive that says otherwise.
#[test]
fn an_optimistic_flip_is_cleared_by_the_next_poll_even_when_it_disagrees() {
    let (mut m, mut rx) = model();
    m.update(status(roster("agent_status_grouped.json")));
    m.update(click("pause:trollshell-choom"));
    let _ = lines(&mut rx);
    assert!(m.hive.agent(&name("trollshell-choom")).unwrap().paused());

    // The hive answers with the SAME roster — i.e. the write did not land.
    m.update(status(roster("agent_status_grouped.json")));
    assert!(
        !m.hive.agent(&name("trollshell-choom")).unwrap().paused(),
        "the row must reconcile to the hive, not to the click"
    );
}

/// A click on an agent the roster does not carry is inert — no frame, no
/// panic. (The id came back over a socket; it is not trusted.)
#[test]
fn a_click_on_an_unknown_or_illegal_agent_sends_nothing() {
    let (mut m, mut rx) = model();
    m.update(status(roster("agent_status_grouped.json")));
    for id in [
        "pause:ghost",
        "pause:../etc/passwd",
        "pause:has space",
        "start:ghost-but-illegal!",
        "nonsense",
        "",
    ] {
        m.update(click(id));
    }
    assert!(lines(&mut rx).is_empty());
}

// ── the card row ─────────────────────────────────────────────────────────────

/// **The row's click target is `row:`, and nothing else.**
///
/// Annika's spec was "click on agent opens agent page in trollshell-webview",
/// which #950 built and #1282 item 2 finally wired to the pill. This test used
/// to assert the row answered to *nothing*; what survives that change is the
/// half that was always the point — the spellings that came before it still
/// route nowhere, so a stale host, a stale golden, or a half-finished rename
/// cannot quietly reach the reducer. The old `chat:` prefix is the one that
/// used to.
///
/// Falsification: re-add a `chat:`/`details:` arm (even a no-op one) and the
/// loop reds; drop `AgentName::parse`'s guard on the `ids::ROW` arm and the
/// bare-name case starts routing.
#[test]
fn only_the_row_prefix_routes_a_row_click() {
    let (mut m, mut rx) = model();
    m.set_window_probe(Probe::fixed(true));
    m.update(status(roster("agent_status_grouped.json")));

    for retired in ["chat:stray", "details:stray", "stray", "row-stray"] {
        assert_eq!(
            m.update(click(retired)),
            vec![],
            "{retired} must route nowhere"
        );
    }
    assert_eq!(m.selected, None, "and must not select anything");
    assert!(lines(&mut rx).is_empty(), "nor ask the hive anything");

    // …while the id the card actually renders does route.
    assert!(
        matches!(
            m.update(click("row:stray")).as_slice(),
            [Effect::RunCommand { .. }]
        ),
        "the pill's own id opens the window (#1282 item 2)"
    );
}

/// **The pen is gone** ([#1282](https://github.com/vibec0re/trollshell/issues/1282)
/// item 3, Annika's 👍 on 2026-09-18): an `edit:` click — stale host, stale
/// golden, a half-reverted rename — reaches the reducer and does nothing at
/// all, on both desktops. It used to open the companion window on its
/// settings tab, with this plugin's own drawer page as the fallback when the
/// window was not on `PATH`; both routes, and the id that reached them, are
/// retired together — the window's settings tab is reached from inside the
/// window now, not from a second button, and the panel roster's own way of
/// reaching the drawer page moved to `select:` (see
/// `the_panel_roster_still_picks_an_agent_without_the_pen` below).
///
/// Falsification: put the `ids::EDIT` arm back (pointing at either the window
/// or `open_detail`) and either half reds.
#[test]
fn a_stale_edit_click_opens_nothing_on_either_desktop() {
    for installed in [true, false] {
        let (mut m, mut rx) = model();
        m.set_window_probe(Probe::fixed(installed));
        m.update(status(roster("agent_status_grouped.json")));

        assert_eq!(
            m.update(click("edit:stray")),
            vec![],
            "window installed: {installed}"
        );
        assert_eq!(
            m.selected, None,
            "a stale edit click must not select an agent either: window installed: {installed}"
        );
        assert!(
            lines(&mut rx).is_empty(),
            "and it must ask the hive nothing: window installed: {installed}"
        );
    }
}

/// The panel roster still picks an agent — through `select:`, its own id
/// since #1282 item 3 — and it goes straight to this plugin's own page,
/// unconditionally, whether or not the companion window is installed. Before
/// item 3 this id was `edit:` and tried the window first; it no longer does,
/// on either desktop, because that window-first attempt was the pen's alone.
///
/// Falsification: point the `ids::SELECT` arm at `open_window` first (the
/// pen's old shape) and the `installed: true` half reds with a `RunCommand`
/// instead of `OpenPage`; drop the arm and both halves red.
#[test]
fn the_panel_roster_still_picks_an_agent_without_the_pen() {
    for installed in [true, false] {
        let (mut m, mut rx) = model();
        m.set_window_probe(Probe::fixed(installed));
        m.update(status(roster("agent_status_grouped.json")));

        let fx = m.update(click("select:stray"));
        assert_eq!(
            fx,
            vec![Effect::OpenPage(Page::PluginSelf)],
            "window installed: {installed}"
        );
        assert_eq!(
            m.selected
                .as_ref()
                .map(hytte_plugin_agents::model::AgentName::as_str),
            Some("stray"),
            "window installed: {installed}"
        );
        assert!(
            lines(&mut rx).is_empty(),
            "opening a page is not a hive request: window installed: {installed}"
        );
    }
}

/// The card's lifecycle button sends the hive's **own** `Start`/`Stop` verbs,
/// scoped to one agent — not `SetPaused`.
///
/// The two are different verbs on `host.sock`, and Annika's mock names
/// `[startstop]`. `SetPaused` is unchanged and still reachable, from the drawer
/// page's pause control.
///
/// This pins the **frames**, not which button a row draws: it clicks the ids
/// directly, so `lifecycle_affordance`'s state→verb choice is deliberately not
/// falsified here — `view.rs`'s
/// `a_card_row_is_two_lines_with_exactly_the_mocks_two_buttons` is where that
/// lives, and it does red on it (verified). Splitting it that way is the point:
/// the view decides which verb is offered, the reducer decides what the verb
/// sends, and a mutation to either has exactly one home.
///
/// Falsification: point either arm at `SetPaused`, or widen the scope past one
/// agent, and both frames red.
#[test]
fn the_lifecycle_button_starts_a_stopped_agent_and_stops_a_running_one() {
    let (mut m, mut rx) = model();
    // `stray` is the fixture's stopped row; `trollshell-choom` is running.
    m.update(status(roster("agent_status_grouped.json")));

    m.update(click("start:stray"));
    m.update(click("stop:trollshell-choom"));
    assert_eq!(
        lines(&mut rx),
        vec![
            serde_json::to_string(&Request::Start {
                scope: Scope::agent(&name("stray"))
            })
            .expect("serializes"),
            serde_json::to_string(&Request::Stop {
                scope: Scope::agent(&name("trollshell-choom")),
                graceful: true,
            })
            .expect("serializes"),
        ]
    );
}

/// `agents-back` — the panel's "all agents" button — clears the selection.
///
/// It is the only way out of an agent page, and since #963's review it is also
/// what rescues a selection the roster cannot resolve (a hive that went down
/// with an agent page open), so it needs coverage of its own rather than
/// riding along inside another test's tail.
///
/// The selection is seeded with a `select:` click — the panel roster's own
/// id since #1282 item 3 retired the pen, which used to carry it — rather
/// than reaching into the `pub` field directly, so this also stands as a
/// second witness that `ids::SELECT` selects.
///
/// Falsification: drop the `node == view::BACK_ID` arm from `click` and this
/// goes red.
#[test]
fn the_all_agents_button_clears_the_selection() {
    let (mut m, mut rx) = model();
    m.update(status(roster("agent_status_grouped.json")));
    m.update(click("select:stray"));
    assert!(m.selected.is_some());

    let fx = m.update(click("agents-back"));
    assert_eq!(fx, vec![], "going back opens nothing; it is already open");
    assert_eq!(m.selected, None);
    assert!(lines(&mut rx).is_empty(), "and asks the hive nothing");
}

/// The card's title row is the one thing that jumps to the drawer, and it lands
/// on the **hive overview**, not on whatever agent was last selected.
///
/// The selection is seeded with a `select:` click, for the reason given at
/// `the_all_agents_button_clears_the_selection` above.
///
/// Falsification: drop the `view::OVERVIEW_ID` arm from `click` and this goes
/// red.
#[test]
fn the_title_row_button_opens_the_drawer_at_the_hive_overview() {
    let (mut m, mut rx) = model();
    m.update(status(roster("agent_status_grouped.json")));
    m.update(click("select:stray"));
    assert!(m.selected.is_some());

    let fx = m.update(click("agents-overview"));
    assert_eq!(fx, vec![Effect::OpenPage(Page::PluginSelf)]);
    assert_eq!(m.selected, None, "the overview is not an agent's page");
    assert!(lines(&mut rx).is_empty());
}

/// A selection whose agent leaves the roster falls back to the overview rather
/// than pinning a page to something that no longer exists.
///
/// The selection is seeded with a `select:` click, for the reason given at
/// `the_all_agents_button_clears_the_selection` above.
#[test]
fn a_selection_that_vanishes_falls_back_to_the_overview() {
    let (mut m, _rx) = model();
    m.update(status(roster("agent_status_grouped.json")));
    m.update(click("select:stray"));
    assert!(m.selected.is_some());

    m.update(status(roster("agent_status_precedence.json")));
    assert_eq!(m.selected, None);
}

// ── the panel's start / stop ─────────────────────────────────────────────────

/// Spec §11 rule one, through the reducer: the frames a panel click produces
/// scope exactly one agent.
#[test]
fn the_panel_start_and_stop_scope_exactly_one_agent() {
    let (mut m, mut rx) = model();
    m.update(status(roster("agent_status_grouped.json")));

    m.update(click("start:stray"));
    m.update(click("stop:stray"));
    assert_eq!(
        lines(&mut rx),
        vec![
            r#"{"cmd":"start","scope":{"agent_names":["stray"]}}"#.to_owned(),
            r#"{"cmd":"stop","scope":{"agent_names":["stray"]},"graceful":true}"#.to_owned(),
        ]
    );
}

// ── §8's edge-triggered Notify ───────────────────────────────────────────────

fn row(name: &str, failed: bool, needs_login: bool) -> AgentStatusRow {
    AgentStatusRow {
        name: name.to_owned(),
        running: !failed,
        failed,
        needs_login,
        ..AgentStatusRow::default()
    }
}

/// Two identical polls raise **one** toast, not two — §8's "edge only, never a
/// level: a hive with one wedged agent must not toast every 5 s".
///
/// Falsification: replace the `prev_alarms` diff with a level check
/// (`if now.failed { … }`) and the second poll starts toasting too.
#[test]
fn notify_fires_on_the_edge_and_two_identical_polls_toast_once() {
    let (mut m, _rx) = model();

    // First sighting: healthy, and no toast (nothing has transitioned).
    assert!(m.update(status(vec![row("a", false, false)])).is_empty());

    // The edge.
    let fx = m.update(status(vec![row("a", true, false)]));
    assert_eq!(fx.len(), 1, "one toast on the edge");
    match &fx[0] {
        Effect::Notify { summary, body } => {
            assert!(summary.contains('a'), "{summary}");
            assert!(summary.contains("failed"), "{summary}");
            assert!(!body.is_empty());
        }
        other => panic!("expected Notify, got {other:?}"),
    }

    // The level. Same flags, three more polls, zero toasts.
    for _ in 0..3 {
        assert!(
            m.update(status(vec![row("a", true, false)])).is_empty(),
            "a steady failed agent must not re-toast"
        );
    }

    // Recovering and failing again is a NEW edge, so it toasts again.
    assert!(m.update(status(vec![row("a", false, false)])).is_empty());
    assert_eq!(m.update(status(vec![row("a", true, false)])).len(), 1);
}

/// `needs_login` is its own edge, with its own wording — and both flags
/// flipping at once raise both toasts.
#[test]
fn needs_login_is_its_own_edge_and_both_can_fire_together() {
    let (mut m, _rx) = model();
    m.update(status(vec![row("a", false, false)]));

    let fx = m.update(status(vec![row("a", false, true)]));
    assert_eq!(fx.len(), 1);
    match &fx[0] {
        Effect::Notify { summary, .. } => assert!(summary.contains("needs login"), "{summary}"),
        other => panic!("expected Notify, got {other:?}"),
    }

    m.update(status(vec![row("a", false, false)]));
    let both = m.update(status(vec![row("a", true, true)]));
    assert_eq!(both.len(), 2, "two independent edges, two toasts");
}

/// A first sighting is not a transition — otherwise every reconnect would
/// toast the whole roster, which is the louder bug (§8's edge rule).
#[test]
fn a_first_sighting_of_an_already_failed_agent_is_silent() {
    let (mut m, _rx) = model();
    assert!(
        m.update(status(vec![row("a", true, true)])).is_empty(),
        "a wedged agent seen for the first time must not toast"
    );
}

/// The toast names the agent by its **display label** when one is configured,
/// because that is what the row shows.
#[test]
fn the_toast_uses_the_configured_display_label() {
    let (mut m, _rx) = model();
    m.update(Input::App(Msg::Config(Box::new(toml_config(
        "[display.a]\nlabel = \"choom\"\n",
    )))));
    m.update(status(vec![row("a", false, false)]));
    let fx = m.update(status(vec![row("a", true, false)]));
    match &fx[0] {
        Effect::Notify { summary, .. } => assert!(summary.starts_with("choom"), "{summary}"),
        other => panic!("expected Notify, got {other:?}"),
    }
}

fn toml_config(body: &str) -> hytte_plugin_agents::config::AgentsConfig {
    hytte_config::subsystem::assemble::<hytte_plugin_agents::config::AgentsFile>(&[(
        std::path::PathBuf::from("overlay.toml"),
        body.to_owned(),
    )])
    .expect("the test config assembles")
    .config
    .parsed()
    .0
}

// ── group expanders ──────────────────────────────────────────────────────────

/// A group's expander is **plugin-driven**: the host never self-toggles, so
/// the model is the single source of truth for what is open
/// (`crates/hytte-plugin-proto/src/wire.rs:365-405`). Clicking the header
/// flips it, and the flip survives the next poll — otherwise a group the
/// operator collapsed would spring open every two seconds.
///
/// Falsification: drop the `ids::GROUP` arm from `click` and the first
/// assertion goes red; clear `expanded` in `fold_status` and the last one does.
#[test]
fn a_group_header_click_toggles_it_and_the_choice_survives_a_poll() {
    let (mut m, mut rx) = model();
    m.update(Input::App(Msg::Config(Box::new(toml_config(
        "[display.trollshell-choom]\nproject = \"viberoot\"\n[display.nixos-choom]\nproject = \"nixos\"\n",
    )))));
    m.update(status(roster("agent_status_grouped.json")));

    // A group with a running agent defaults open; one click collapses it.
    m.update(click("group:viberoot"));
    assert_eq!(m.expanded.get("viberoot"), Some(&false));
    assert!(
        lines(&mut rx).is_empty(),
        "a header click asks the hive nothing"
    );

    // And it stays collapsed across polls.
    m.update(status(roster("agent_status_grouped.json")));
    assert_eq!(
        m.expanded.get("viberoot"),
        Some(&false),
        "a collapsed group must not spring open on the next poll"
    );

    // Clicking again re-opens it.
    m.update(click("group:viberoot"));
    assert_eq!(m.expanded.get("viberoot"), Some(&true));
}

// ── a refused write ──────────────────────────────────────────────────────────

/// A write the swarm refused raises **exactly one** toast, naming what was
/// attempted and carrying the daemon's own reason.
///
/// Without it the operator sees a pause button that flips, snaps back on the
/// next poll, and explains nothing — which on the two failures most likely in
/// practice (a permission problem, or a swarm with no such agent) reads as a
/// broken button rather than as a refusal.
///
/// Falsification: drop the `Msg::WriteRefused` send from `poll.rs`'s `Err`
/// arm, or the `Input::App(Msg::WriteRefused)` arm from `update`, and this
/// goes red.
#[test]
fn a_refused_write_raises_exactly_one_explaining_toast() {
    let (mut m, _rx) = model();
    m.update(status(roster("agent_status_grouped.json")));

    let fx = m.update(Input::App(Msg::WriteRefused {
        request: Request::SetPaused {
            name: "trollshell-choom".to_owned(),
            paused: true,
        },
        reason: "agent \"trollshell-choom\" is not managed by this hive".to_owned(),
    }));
    assert_eq!(fx.len(), 1, "one refusal, one toast");
    match &fx[0] {
        Effect::Notify { summary, body } => {
            assert!(summary.starts_with("swarm refused:"), "{summary}");
            assert!(
                summary.contains("pause"),
                "the toast must name the attempt: {summary}"
            );
            assert!(summary.contains("trollshell-choom"), "{summary}");
            assert!(
                body.contains("not managed"),
                "the hive's own words carry the why: {body}"
            );
        }
        other => panic!("expected Notify, got {other:?}"),
    }
}

/// The toast phrases each verb the way the row does — including `resume` for
/// an un-pause, and the configured **display label** rather than the hive's
/// raw name, so it matches the row the operator just clicked.
#[test]
fn the_refusal_toast_phrases_the_verb_and_uses_the_display_label() {
    let (mut m, _rx) = model();
    m.update(Input::App(Msg::Config(Box::new(toml_config(
        "[display.trollshell-choom]\nlabel = \"choom\"\n",
    )))));
    m.update(status(roster("agent_status_grouped.json")));

    let cases = [
        (
            Request::SetPaused {
                name: "trollshell-choom".to_owned(),
                paused: false,
            },
            "resume choom",
        ),
        (
            Request::Start {
                scope: Scope::agent(&name("trollshell-choom")),
            },
            "start choom",
        ),
        (
            Request::Stop {
                scope: Scope::agent(&name("trollshell-choom")),
                graceful: true,
            },
            "stop choom",
        ),
        (
            Request::Restart {
                name: "trollshell-choom".to_owned(),
            },
            "restart choom",
        ),
    ];
    for (request, want) in cases {
        let fx = m.update(Input::App(Msg::WriteRefused {
            request,
            reason: "nope".to_owned(),
        }));
        match &fx[0] {
            Effect::Notify { summary, .. } => {
                assert!(summary.contains(want), "expected {want:?} in {summary:?}");
            }
            other => panic!("expected Notify, got {other:?}"),
        }
    }
}

// ── visibility ───────────────────────────────────────────────────────────────

/// The visibility push is forwarded down the lane so the poll task can park —
/// the #305 gate that makes `StateKey::SlotVisible` worth subscribing.
///
/// Falsification: drop the `Input::SlotVisible` arm and the poller never
/// parks (and never wakes on open).
#[test]
fn the_visibility_edge_reaches_the_poll_task() {
    let (mut m, mut rx) = model();
    m.update(Input::SlotVisible(true));
    m.update(Input::SlotVisible(false));
    assert_eq!(
        cmds(&mut rx),
        vec![Cmd::SetVisible(true), Cmd::SetVisible(false)]
    );
}

/// The manifest is the plugin's whole trust declaration, so it is pinned:
/// `OpenPage` + `Notify` + `OpenUri` + `RunCommand` and nothing else.
/// `RunCommand` arrived with P2's companion window (#950) and is the
/// highest-trust capability in the vocabulary, which is why the one argv this
/// plugin can build is a constant binary plus a re-parsed `AgentName`
/// (`window::argv`). There is no `Consent`: the swarm has no approval queue.
#[test]
fn the_manifest_declares_exactly_four_capabilities_and_no_secrets() {
    use hytte_plugin::proto::{Capability, Mount, StateKey};
    let m = Agents::manifest();
    assert_eq!(m.id, "agents");
    assert_eq!(m.mount, Mount::SidebarTop);
    assert_eq!(
        m.capabilities,
        vec![
            Capability::OpenPage,
            Capability::Notify,
            Capability::OpenUri,
            Capability::RunCommand,
        ]
    );
    // Nothing that reads the operator's own data, and no consent prompt: the
    // swarm has no approval queue.
    for denied in [
        Capability::Calendar,
        Capability::SessionState,
        Capability::NowPlaying,
        Capability::DatasourceProvider,
    ] {
        assert!(!m.capabilities.contains(&denied), "{denied:?}");
    }
    assert_eq!(
        m.subscribes,
        vec![StateKey::Clock, StateKey::SlotVisible],
        "SlotVisible is the #305 gate for the park; Clock drives the panel ages"
    );
    assert!(m.provides.is_empty(), "this plugin serves no datasource");
}

// ── the agent-page button: the companion window (#950), the browser behind it
//    (#1045) ──────────────────────────────────────────────────────────────────

/// The manifest grants the capability the agent-page click's effect
/// **requires** — asked of the one table that decides it, not restated as a
/// list, and asked on **both** desktops, because since #950 the click emits a
/// different effect depending on whether the companion window is installed.
///
/// `Effect::required_capability` (`hytte-plugin-proto/src/effect.rs`) is the
/// single mapping both enforcement points consult: the host's
/// `session::enforce_capabilities` and, since #1058, the SDK's own
/// `drop_ungranted_effects` (`hytte-plugin/src/runtime.rs`), whose predicate is
/// literally `granted.contains(&effect.required_capability())` — which is what
/// this asserts, over this plugin's real manifest and a real emitted effect.
///
/// So the assertion is about a **consequence**, not about a spelling: with the
/// capability declared the effect survives to the wire; without it the SDK
/// drops it before framing (#1084) and the click silently does nothing on a
/// current host, while on a host older than #1045 `Register` still decodes and
/// the first frame carrying the effect does not — the #437 crash-loop.
///
/// Mutation (verified red): delete `Capability::OpenUri` **or**
/// `Capability::RunCommand` from `manifest()` and one of the two rounds here
/// goes red, along with the manifest test above.
#[test]
fn the_manifest_grants_what_the_agent_page_click_emits() {
    for installed in [true, false] {
        let (mut m, _rx) = model();
        m.set_window_probe(Probe::fixed(installed));
        m.update(status(roster("agent_status_grouped.json")));

        let fx = m.update(click("open:trollshell-choom"));
        let [effect] = fx.as_slice() else {
            panic!("a click emits exactly one effect, got {fx:?} (window installed: {installed})");
        };
        let required = effect
            .required_capability()
            .expect("both routes are gated effects");

        let granted = Agents::manifest().capabilities;
        assert!(
            granted.contains(&required),
            "the SDK drops an effect whose capability the manifest omits (#1058): \
             {effect:?} needs {required:?}, manifest grants {granted:?}"
        );
    }
}

/// With the companion window installed, the agent-page click launches **it**,
/// detached, for that agent — not the browser.
///
/// Annika on #947, 2026-09-11 07:16Z: the agent page opens in "a dedicated,
/// shell-controlled webview, not the browser — the point is that we control it
/// so it can be integrated". So the effect is a detached `RunCommand` (#953)
/// naming the window binary and the agent, and **nothing else**: the URL is not
/// carried, because the window reads `host.sock` itself and would be wrong to
/// trust a string that made a round trip through the host.
///
/// Falsification: swap the argv order, emit `--tab agent` (the window's
/// default, which #950 spells by omission), or drop `detached: true` — each
/// reds on the exact effect.
#[test]
fn the_agent_page_click_launches_the_companion_window() {
    let (mut m, mut rx) = model();
    m.set_window_probe(Probe::fixed(true));
    m.update(status(roster("agent_status_grouped.json")));

    let fx = m.update(click("open:trollshell-choom"));
    assert_eq!(
        fx,
        vec![Effect::RunCommand {
            id: 0,
            argv: vec![
                "trollshell-agent-window".to_owned(),
                "--agent".to_owned(),
                "trollshell-choom".to_owned(),
            ],
            detached: true,
        }]
    );
    assert!(
        lines(&mut rx).is_empty(),
        "opening a window is not a hive request"
    );
    assert_eq!(m.selected, None, "and it neither selects nor opens a page");
}

/// #1306: the card's Open-all click is **one** detached launch of the
/// window's own fan-out mode — no agent named, and no second launch however
/// many agents are running.
///
/// The count is the assertion that matters. N launches from here would race
/// the workspace focus that puts the windows together (which is why the
/// deciding moved into the binary at all, Annika on #1306 2026-09-14), and
/// would hit the host's four-per-burst detached-launch budget (#1165 item 8)
/// on a hive with five running agents.
///
/// Falsification (verified red): emit one launch per running agent and this
/// reds with **three** effects naming three agents; append an agent's name to
/// the argv, or drop `detached: true`, and it reds on the exact effect.
#[test]
fn the_open_all_click_is_exactly_one_detached_fan_out_launch() {
    let (mut m, mut rx) = model();
    m.set_window_probe(Probe::fixed(true));
    // **Three** running agents, and one paused: the roster that makes the
    // count assertion below mean something. A single-running-agent roster
    // would let the per-agent design pass on length alone.
    let running = |name: &str| AgentStatusRow {
        name: name.to_owned(),
        running: true,
        ..AgentStatusRow::default()
    };
    m.update(status(vec![
        running("argus"),
        running("bosun"),
        AgentStatusRow {
            paused: true,
            ..running("parked")
        },
        running("cinder"),
    ]));

    let fx = m.update(click("agents-open-all"));
    assert_eq!(
        fx,
        vec![Effect::RunCommand {
            id: 0,
            argv: vec![
                "trollshell-agent-window".to_owned(),
                "--open-all".to_owned(),
            ],
            detached: true,
        }]
    );
    assert!(
        lines(&mut rx).is_empty(),
        "the fan-out asks the hive nothing — the launched binary does"
    );
    assert_eq!(m.selected, None, "and it neither selects nor opens a page");
}

/// The two conditions the button is drawn under are re-asked on the click,
/// because the click arrives up to one poll after the render that offered it.
///
/// Falsification: drop either guard from `open_all_windows` and the matching
/// case emits a launch — a launch into a desktop with no window binary (which
/// cannot report the failure: `systemd-run` answers `ok: true` regardless), or
/// one that opens nothing at all.
#[test]
fn the_open_all_click_launches_nothing_when_there_is_nothing_to_open() {
    // No companion window on this desktop.
    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(false));
    m.update(status(roster("agent_status_precedence.json")));
    assert_eq!(m.update(click("agents-open-all")), Vec::new());

    // …and, with the window installed, a roster where nothing is running.
    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(true));
    m.update(status(vec![AgentStatusRow {
        name: "stray".to_owned(),
        ..AgentStatusRow::default()
    }]));
    assert_eq!(m.update(click("agents-open-all")), Vec::new());

    // …and a hive that never answered at all.
    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(true));
    assert_eq!(m.update(click("agents-open-all")), Vec::new());
}

/// The rendered button and the reducer's guard agree — the card never offers
/// a click the reducer will drop, and never hides one it would honour.
///
/// Asserted as an **equivalence over the four desktops**, not as two separate
/// happy paths: the two halves live in different modules (`view::card` and
/// `Agents::open_all_windows`) and share only `Hive::any_wants_terminal`, so
/// the way they drift is one of them growing a condition the other lacks.
///
/// Falsification: add any extra condition to either side and one row reds.
#[test]
fn the_open_all_button_is_drawn_exactly_when_the_click_would_launch() {
    for installed in [false, true] {
        for running in [false, true] {
            let (mut m, _rx) = model();
            m.set_window_probe(Probe::fixed(installed));
            m.update(status(vec![AgentStatusRow {
                name: "stray".to_owned(),
                running,
                ..AgentStatusRow::default()
            }]));

            let drawn = button_ids(&card_of(&m))
                .iter()
                .any(|id| id == "agents-open-all");
            let launches = !m.update(click("agents-open-all")).is_empty();
            assert_eq!(
                drawn, launches,
                "installed={installed} running={running}: the button and the guard disagree"
            );
            assert_eq!(drawn, installed && running);
        }
    }
}

/// In swarm mode the companion window, which reads `host.sock`, is never
/// offered: no open-all button, and neither a row click nor the open-all click
/// launches anything, however installed the window is.
///
/// Falsification: drop the swarm guard from `Agents::window_usable` and the
/// button is drawn and the clicks launch.
#[test]
fn swarm_mode_never_offers_the_companion_window() {
    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(true));
    m.update(Input::App(Msg::Config(Box::new(AgentsConfig {
        swarm: Some("swarm.example".to_owned()),
        ..AgentsConfig::default()
    }))));
    m.update(status(
        ["iris", "argus"]
            .map(|name| AgentStatusRow {
                name: name.to_owned(),
                running: true,
                ..AgentStatusRow::default()
            })
            .to_vec(),
    ));
    assert!(
        !button_ids(&card_of(&m))
            .iter()
            .any(|id| id == "agents-open-all"),
        "the open-all button is drawn"
    );
    for id in ["row:iris", "agents-open-all"] {
        let fx = m.update(click(id));
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::RunCommand { .. })),
            "{id}: {fx:?}"
        );
    }
}

/// Without the window, the click keeps P1's route: **exactly one** `OpenUri`,
/// carrying that row's own URL, and asks the hive nothing.
///
/// This is the fallback #950 asks for by name — "so a plugin without the window
/// still opens the browser" — and it is why the window is resolved on `PATH`
/// *before* the effect is chosen rather than after the host answers: a detached
/// launch reports only that the launch succeeded, and on the `systemd-run` path
/// a binary that does not exist still produces `ok: true`
/// (`trollshell/src/plugins/effects.rs`), so an `EffectResult`-driven fallback
/// would never fire.
///
/// The URL is the fixture's, read back out of the model — not a string the
/// node id carried. Falsification: have `open_agent_page` parse a URL out of
/// `node` instead of looking the agent up and the assertion still passes for
/// this id but the vanished-agent sibling below goes red.
#[test]
fn without_the_window_the_agent_page_click_opens_one_uri_with_the_rows_own_url() {
    let (mut m, mut rx) = model();
    m.set_window_probe(Probe::fixed(false));
    m.update(status(roster("agent_status_grouped.json")));

    let fx = m.update(click("open:trollshell-choom"));
    assert_eq!(
        fx,
        vec![Effect::OpenUri {
            id: 0,
            uri: "https://hive.local/agent/trollshell-choom/".to_owned(),
        }]
    );
    assert!(
        lines(&mut rx).is_empty(),
        "following a link is not a hive request"
    );
    assert_eq!(m.selected, None, "and it neither selects nor opens a page");
}

/// Two clicks take **distinct** correlation tokens — on either desktop, and
/// out of the *same* counter when the two routes are mixed.
///
/// `EffectResult`'s own docs call the reply-bearing effects one shared id space
/// and say to allocate from a single counter (#1060): two effects in flight on
/// the same id cannot be told apart by the host's audit or by the plugin's own
/// result arm. Since #950 that is no longer hypothetical — `RunCommand` and
/// `OpenUri` are both live in this plugin — so the mixed round is the one that
/// would catch a per-kind counter.
///
/// Falsification: make `take_effect_id` return a constant, reset it per click,
/// or give `open_window` a counter of its own, and one of the rounds reds.
#[test]
fn clicks_take_distinct_correlation_ids_across_both_routes() {
    for installed in [true, false] {
        let (mut m, _rx) = model();
        m.set_window_probe(Probe::fixed(installed));
        m.update(status(roster("agent_status_grouped.json")));

        let ids: Vec<u64> = ["open:trollshell-choom", "open:nixos-choom"]
            .into_iter()
            .map(|node| match m.update(click(node)).as_slice() {
                [Effect::OpenUri { id, .. } | Effect::RunCommand { id, .. }] => *id,
                other => panic!("expected one reply-bearing effect, got {other:?}"),
            })
            .collect();
        assert_eq!(ids, vec![0, 1], "window installed: {installed}");
    }

    // The mixed case: a window launch and a browser open out of one model.
    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(true));
    m.update(status(roster("agent_status_grouped.json")));
    let launch = match m.update(click("open:trollshell-choom")).as_slice() {
        [Effect::RunCommand { id, .. }] => *id,
        other => panic!("expected a launch, got {other:?}"),
    };
    m.set_window_probe(Probe::fixed(false));
    let opened = match m.update(click("open:nixos-choom")).as_slice() {
        [Effect::OpenUri { id, .. }] => *id,
        other => panic!("expected an open, got {other:?}"),
    };
    assert_ne!(
        launch, opened,
        "one id space, not one counter per effect kind (#1060)"
    );
}

/// A click whose agent the model no longer holds — or whose name is illegal —
/// opens **nothing**, on either desktop.
///
/// This is what makes "the destination comes from the model, never from the id"
/// a testable property rather than a comment: the id is well-formed and the
/// prefix matches, and the only reason nothing is emitted is that there is no
/// agent behind it. The window route is held to the same rule even though it
/// carries no URL — a window for an agent this roster does not have is a window
/// with nothing to show.
///
/// Falsification: carry the URL on the node id (`open:<url>`) and emit it
/// verbatim, or drop `open_window`'s `self.hive.agent(name).is_none()` guard,
/// and this goes red.
#[test]
fn a_click_on_a_vanished_or_illegal_agent_opens_nothing() {
    for installed in [true, false] {
        let (mut m, mut rx) = model();
        m.set_window_probe(Probe::fixed(installed));
        m.update(status(roster("agent_status_grouped.json")));

        assert_eq!(m.update(click("open:ghost")), vec![], "no such agent");
        assert_eq!(
            m.update(click("open:not a name")),
            vec![],
            "the name fails the §11 whitelist before anything else happens"
        );
        assert!(lines(&mut rx).is_empty(), "window installed: {installed}");
    }

    // …and an agent the hive reports with no `url` at all: nothing to open in
    // the browser. The window route does not need one, so it still launches.
    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(false));
    m.update(status(vec![AgentStatusRow {
        name: "trollshell-choom".to_owned(),
        running: true,
        ..AgentStatusRow::default()
    }]));
    assert_eq!(m.update(click("open:trollshell-choom")), vec![]);

    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(true));
    m.update(status(vec![AgentStatusRow {
        name: "trollshell-choom".to_owned(),
        running: true,
        ..AgentStatusRow::default()
    }]));
    assert!(
        matches!(
            m.update(click("open:trollshell-choom")).as_slice(),
            [Effect::RunCommand { .. }]
        ),
        "the window resolves the URL from host.sock itself, so a row without \
         one is still openable there"
    );
}

// ── #1282 item 2: the row itself opens the window ────────────────────────────

/// **A click on the pill takes the same route as the `agent page` link**, on
/// both desktops (#1282 item 2, @kaesaecracker: "open agent term on agent click
/// in sidebar").
///
/// Asserted as *identity with the link's effect* rather than as a second copy
/// of the expected argv: the ask is "the same thing the link does", so the
/// assertion is the comparison, and a change to the launch that touched only
/// one of the two arms could not pass it. The ids differ because each click
/// takes its own token, so they are compared with the id held constant.
///
/// Falsification (run this round, red): point the `ids::ROW` arm at
/// `open_detail` and the effect kind reds; give it `window::Tab::Settings` and
/// `the_agent_page_click_launches_the_companion_window`'s literal argv pin
/// reds (the identity assertion here cannot see it — both arms move together);
/// delete the arm and the row click emits nothing.
#[test]
fn the_row_click_opens_the_same_window_as_the_agent_page_link() {
    // Window installed: both are the same detached launch.
    let (mut m, mut rx) = model();
    m.set_window_probe(Probe::fixed(true));
    m.update(status(roster("agent_status_grouped.json")));

    let from_link = m.update(click("open:trollshell-choom"));
    let from_row = m.update(click("row:trollshell-choom"));
    assert!(
        matches!(from_row.as_slice(), [Effect::RunCommand { .. }]),
        "{from_row:?}"
    );
    assert_eq!(
        strip_ids(&from_link),
        strip_ids(&from_row),
        "the row must not be a second route: {from_link:?} vs {from_row:?}"
    );
    assert!(
        lines(&mut rx).is_empty(),
        "opening a window is not a hive request"
    );
    assert_eq!(
        m.selected, None,
        "and the row does not open the drawer page behind it"
    );

    // No window: both are the same browser open, with the row's own URL.
    let (mut m, _rx) = model();
    m.set_window_probe(Probe::fixed(false));
    m.update(status(roster("agent_status_grouped.json")));
    let from_link = m.update(click("open:stray"));
    let from_row = m.update(click("row:stray"));
    assert_eq!(
        from_row,
        vec![Effect::OpenUri {
            id: 1,
            uri: "https://hive.local/agent/stray/".to_owned(),
        }]
    );
    assert_eq!(strip_ids(&from_link), strip_ids(&from_row));
}

/// A row click on an agent the model no longer holds — or on an illegal name —
/// opens **nothing**, exactly like the link's arm.
///
/// The row is a new id travelling back through the host, so it gets the same
/// re-parse-and-look-up treatment as every other arm; this is what says so.
///
/// Falsification: have the `ids::ROW` arm trust `rest` instead of
/// `AgentName::parse` and the illegal case reds.
#[test]
fn a_row_click_on_a_vanished_or_illegal_agent_opens_nothing() {
    for installed in [true, false] {
        let (mut m, mut rx) = model();
        m.set_window_probe(Probe::fixed(installed));
        m.update(status(roster("agent_status_grouped.json")));
        assert_eq!(m.update(click("row:ghost")), vec![], "no such agent");
        assert_eq!(m.update(click("row:not a name")), vec![], "illegal name");
        assert!(lines(&mut rx).is_empty(), "window installed: {installed}");
    }
}

/// Effects with their correlation tokens zeroed, so two clicks' *payloads* can
/// be compared without the ids — which are distinct by design.
fn strip_ids(effects: &[Effect]) -> Vec<Effect> {
    effects
        .iter()
        .map(|e| match e.clone() {
            Effect::RunCommand { argv, detached, .. } => Effect::RunCommand {
                id: 0,
                argv,
                detached,
            },
            Effect::OpenUri { uri, .. } => Effect::OpenUri { id: 0, uri },
            other => other,
        })
        .collect()
}

/// A refused open **says so**; a successful one says nothing — and the same
/// arm covers a refused window launch, which is why its summary names neither
/// a link nor a window.
///
/// `EffectOutcome::output` exists for exactly this (`hytte-plugin`'s
/// `Input::EffectResult` docs: "so a plugin can toast it instead of leaving a
/// click that silently does nothing"). Two reply-bearing effects are live here
/// since #950 and there is still no correlation table: both mean "the thing you
/// clicked did not appear", and the host's own sentence is the useful half.
///
/// Falsification: drop the `!outcome.ok` guard and the success half reds; drop
/// the arm entirely and both refusal halves do.
#[test]
fn a_refused_open_or_launch_toasts_its_reason_and_a_successful_one_is_silent() {
    let (mut m, _rx) = model();

    let refused = m.update(Input::EffectResult {
        id: 0,
        outcome: EffectOutcome {
            ok: false,
            output: Some("refused scheme: ftp".to_owned()),
        },
    });
    assert_eq!(
        refused,
        vec![Effect::Notify {
            summary: "couldn't open that".to_owned(),
            body: "refused scheme: ftp".to_owned(),
        }]
    );

    // The same arm, a launch's own failure sentence (#953's `launch_outcome`).
    let launch_failed = m.update(Input::EffectResult {
        id: 1,
        outcome: EffectOutcome {
            ok: false,
            output: Some(
                "launch failed: spawning trollshell-agent-window: No such file or directory"
                    .to_owned(),
            ),
        },
    });
    assert_eq!(
        launch_failed,
        vec![Effect::Notify {
            summary: "couldn't open that".to_owned(),
            body: "launch failed: spawning trollshell-agent-window: No such file or directory"
                .to_owned(),
        }]
    );

    assert_eq!(
        m.update(Input::EffectResult {
            id: 2,
            outcome: EffectOutcome {
                ok: true,
                output: None,
            },
        }),
        vec![],
        "the window (or the browser) appearing is the feedback; a toast on top of it is noise"
    );
}

fn name(s: &str) -> hytte_plugin_agents::model::AgentName {
    hytte_plugin_agents::model::AgentName::parse(s).expect("a legal test name")
}

/// Every `Button` id in the rendered card, in render order.
///
/// The reducer suite usually asserts on effects and command frames; this
/// exists for the assertions whose symptom is a *missing* affordance.
fn button_ids(node: &hytte_plugin::proto::Node) -> Vec<String> {
    use hytte_plugin::proto::Node;

    fn walk(node: &Node, out: &mut Vec<String>) {
        if let Node::Button { id, .. } = node {
            out.push(id.clone());
        }
        match node {
            Node::Box { children, .. }
            | Node::Row { children, .. }
            | Node::ListBox { children, .. } => {
                for c in children {
                    walk(c, out);
                }
            }
            Node::Expander {
                header, children, ..
            } => {
                walk(header, out);
                for c in children {
                    walk(c, out);
                }
            }
            Node::Button { child, .. } | Node::Scrolled { child, .. } => walk(child, out),
            _ => {}
        }
    }

    let mut out = Vec::new();
    walk(node, &mut out);
    out
}

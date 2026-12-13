//! The poll loop itself, driven against a real socket and a real config file.
//!
//! `tests/reducer.rs` covers the model and `tests/fake_socket.rs` covers one
//! round trip; neither ever executes [`poll_task_with`]. That left four
//! load-bearing behaviours (five, with the refusal send) untested — and a mechanism with no test that goes
//! red when it is deleted is exactly what spec §12 forbids:
//!
//! | mechanism | what it buys | test here |
//! | --- | --- | --- |
//! | the `Gate`'s visibility guard | §5.4's parking — the entire sidebar-closed power story | [`the_poll_parks_while_the_sidebar_is_closed_and_wakes_on_open`] |
//! | the seed poll before the loop | a card that is not "connecting…" until the sidebar is first opened | [`the_seed_poll_runs_before_any_visibility_edge`] |
//! | `ConfigSource::changed` | `agents.toml` live-reload — the `places` behaviour §9 promises | [`an_agents_toml_edit_is_picked_up_on_the_next_poll`] |
//! | `*urls_done = true` | one `Urls` round trip per session, not one per poll | [`urls_is_fetched_once_per_session_not_once_per_poll`] |
//! | the `Msg::WriteRefused` send | a refused write reaching the operator at all | [`a_refused_write_reaches_the_reducer_and_still_re_polls`] |
//!
//! Every one of these uses `#[tokio::test(start_paused = true)]`: the cadence
//! is the thing under test, so the virtual clock is what makes "ten cadences
//! went by and the socket was untouched" a statement about the loop rather
//! than about how long the test slept.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hytte_config::test_support::{Captured, capture};
use hytte_plugin::cmd_channel;
use hytte_plugin_agents::config::AgentsConfig;
use hytte_plugin_agents::hive::HiveError;
use hytte_plugin_agents::hive::wire::Request;
use hytte_plugin_agents::poll::{
    Cmd, ConfigSource, Msg, SwarmEnv, poll_task_with, poll_task_with_swarm,
};
use tokio::sync::mpsc;

mod fake;
use fake::{FakeHive, fixture, replies};

/// Point a config at the fake's socket, on a one-second cadence so the paused
/// clock can step through several of them.
fn cfg_for(hive: &FakeHive) -> AgentsConfig {
    AgentsConfig {
        socket: hive.path().display().to_string(),
        poll_seconds: 1,
        ..AgentsConfig::default()
    }
}

/// Let every spawned task run to its next await point. One `yield_now` is not
/// always enough: the loop hops through `select!` → request → `send`, and each
/// hop is its own scheduling point.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// `msg_rx.recv()` with a deadline — **never a bare `.await`**.
///
/// A test that waits forever for a message a deleted mechanism no longer
/// sends does not go red, it hangs: on CI that is a job timeout with no
/// failing test name, and locally it is a reviewer's lunch break. That is the
/// same defect the review caught in the request-timeout test, and it applies
/// to every wait in this file — deleting the seed poll, measured, starves
/// three of these tests at once. Under `start_paused` the virtual clock
/// auto-advances whenever every task is idle, so a genuinely stuck loop trips
/// this in milliseconds of wall time.
async fn recv_soon(rx: &mut mpsc::UnboundedReceiver<Msg>, what: &str) -> Msg {
    tokio::time::timeout(Duration::from_mins(1), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|| panic!("the poll task dropped its sender before {what}"))
}

/// The next message that is **not** a tick's incidental traffic.
///
/// A tick has emitted more than one message since #947 P3 put `Pending` on it,
/// and the one-shot `Urls` was always there — so "the next message is the one I
/// am asserting on" stopped being true, and a wait written that way now reads
/// whichever of a tick's messages happened to be at the head of the queue.
/// These tests are about *when the poller talks to the socket* and *what it
/// says about a write*, not about the order within a tick, so they skip the two
/// carriers and assert on the rest.
///
/// Deliberately **not** a blanket drain: `Status`, `Config` and `WriteRefused`
/// all come back, so a test still fails loudly when the wrong one arrives
/// rather than waiting out its deadline.
async fn recv_status_lane(rx: &mut mpsc::UnboundedReceiver<Msg>, what: &str) -> Msg {
    loop {
        match recv_soon(rx, what).await {
            Msg::Pending(_) | Msg::Urls(_) => {}
            other => return other,
        }
    }
}

/// **§5.4's parking.** While the sidebar is hidden the loop makes no round
/// trips at all; opening it polls immediately and resumes the cadence.
///
/// This is the mechanism the PR's own "one tension worth a decision" section
/// is *about*, and the one the sidebar-closed power story rests on entirely.
/// `reducer.rs`'s `the_visibility_edge_reaches_the_poll_task` only proves the
/// `Cmd` leaves the reducer; it says nothing about the task on the other end.
///
/// Falsification: drop the `, if open` guard from the `interval.tick()` arm
/// in `hytte_plugin::poll::Gate::next` — the loop has been the SDK's since
/// #1168 — and the "a parked poll makes no round trips" assertion goes red.
/// (It reds `hytte_plugin::poll`'s own parking tests too; this one is what
/// proves *this* plugin is actually wired to that gate.)
#[tokio::test(start_paused = true)]
async fn the_poll_parks_while_the_sidebar_is_closed_and_wakes_on_open() {
    let hive = FakeHive::serve(replies(&[(
        "agent_status",
        &fixture("agent_status_grouped.json"),
    )]));
    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(Vec::new()),
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    assert!(matches!(
        recv_status_lane(&mut msg_rx, "a poll answer").await,
        Msg::Status(Ok(_))
    ));
    // Settle before the baseline: a successful poll is followed by the
    // one-shot `Urls` fetch, which lands *after* the `Msg::Status` this just
    // received. Counting before it completes would credit it to the park.
    settle().await;
    let after_seed = hive.seen().len();
    assert!(after_seed >= 1, "the seed poll happened");

    // Closed: ten cadences go by and the socket is untouched.
    for _ in 0..10 {
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
    }
    assert_eq!(
        hive.seen().len(),
        after_seed,
        "a parked poll must make no round trips"
    );

    // Open: an immediate poll…
    tx.send(Cmd::SetVisible(true)).expect("the lane is open");
    assert!(matches!(
        recv_status_lane(&mut msg_rx, "a poll answer").await,
        Msg::Status(Ok(_))
    ));
    settle().await;
    let after_open = hive.seen().len();
    assert!(after_open > after_seed, "opening polls immediately");

    // …then the cadence resumes.
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
    }
    assert!(
        hive.seen().len() > after_open,
        "the cadence must resume while visible"
    );

    // And closing parks it again.
    tx.send(Cmd::SetVisible(false)).expect("the lane is open");
    settle().await;
    let after_close = hive.seen().len();
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
    }
    assert_eq!(
        hive.seen().len(),
        after_close,
        "closing must park the poll again"
    );
    task.abort();
}

/// **The seed poll.** One round trip at task start, regardless of visibility —
/// so the card shows a roster on first open instead of "connecting…".
///
/// The `SlotVisible` the runtime seeds at register is whatever the sidebar
/// happens to be, usually closed, so without this the parking above would
/// mean the plugin never talks to the hive until someone opens the sidebar.
///
/// Falsification: delete the `poll_once` call before the loop in `poll.rs`
/// and this fails — **named and fast**, on `recv_soon`'s deadline rather than
/// by hanging. (Measured: it also reds the parking and reload tests, since a
/// missing seed starves their first `Msg::Status` too.)
#[tokio::test(start_paused = true)]
async fn the_seed_poll_runs_before_any_visibility_edge() {
    let hive = FakeHive::serve(replies(&[(
        "agent_status",
        &fixture("agent_status_grouped.json"),
    )]));
    let (_tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(Vec::new()),
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    // No `SetVisible` was ever sent, so this can only be the seed poll.
    match recv_soon(&mut msg_rx, "the seed poll, with the sidebar closed").await {
        Msg::Status(Ok(rows)) => assert_eq!(rows.len(), 3),
        other => panic!("expected a seeded roster, got {other:?}"),
    }
    // Settle so the rest of the seed tick lands: the status answer is sent
    // before the tick's remaining round trips finish, so reading `seen()` here
    // without settling would be a race that happens to pass.
    settle().await;
    assert_eq!(
        hive.seen(),
        vec![
            r#"{"cmd":"agent_status"}"#.to_owned(),
            // #947 P3 rides the same tick, in this order — the roster first, so
            // a dead hive costs one failed connect and not two.
            r#"{"cmd":"pending"}"#.to_owned(),
            r#"{"cmd":"urls"}"#.to_owned(),
        ],
        "the seed tick is one round of each read verb, and nothing else"
    );
    task.abort();
}

/// **`agents.toml` live-reload.** An edit to a watched layer is picked up on
/// the next poll and re-published to the reducer — the `places` behaviour §9
/// promises, without a plugin restart.
///
/// Falsification: make `ConfigSource::changed` return `false` unconditionally
/// and the second `Msg::Config` never arrives, failing on the timeout below.
#[tokio::test(start_paused = true)]
async fn an_agents_toml_edit_is_picked_up_on_the_next_poll() {
    let hive = FakeHive::serve(replies(&[(
        "agent_status",
        &fixture("agent_status_grouped.json"),
    )]));
    let layer_dir = tempfile::tempdir().expect("a tempdir");
    let layer: PathBuf = layer_dir.path().join("agents.toml");

    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(vec![layer.clone()]),
    ));

    // The seed config is the one that was injected.
    match recv_soon(&mut msg_rx, "the seed config").await {
        Msg::Config(cfg) => assert!(cfg.display.is_empty()),
        other => panic!("expected the seed config, got {other:?}"),
    }
    assert!(matches!(
        recv_status_lane(&mut msg_rx, "a poll answer").await,
        Msg::Status(Ok(_))
    ));

    // The operator edits the file while the sidebar is open.
    tx.send(Cmd::SetVisible(true)).expect("the lane is open");
    assert!(matches!(
        recv_status_lane(&mut msg_rx, "a poll answer").await,
        Msg::Status(Ok(_))
    ));
    std::fs::write(
        &layer,
        "[display.trollshell-choom]\nlabel = \"choom\"\nproject = \"viberoot\"\n",
    )
    .expect("write the overlay");

    // The next tick notices.
    let reloaded = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            tokio::time::advance(Duration::from_secs(1)).await;
            settle().await;
            // Drain the whole tick looking for the reload, rather than
            // inspecting only its first message: a tick emits a status and
            // (since #947 P3) an approval queue, and a leftover one of those
            // would otherwise be the message that got looked at while the
            // `Msg::Config` behind it was thrown away by the drain.
            while let Ok(msg) = msg_rx.try_recv() {
                if let Msg::Config(cfg) = msg {
                    return cfg;
                }
            }
        }
    })
    .await
    .expect("an edited layer must be re-read");

    assert_eq!(reloaded.label_for("trollshell-choom"), "choom");
    assert_eq!(reloaded.project_for("trollshell-choom"), Some("viberoot"));
    task.abort();
}

/// **A live reload keeps the file's socket past a bad display value** (#1451)
/// — the per-key rule pinned on the path that actually ships, not only on
/// `config.rs`'s own `assemble` seam: `ConfigSource::read` is what a running
/// plugin re-reads `agents.toml` through.
///
/// The edited file points the socket at the fake hive and carries one
/// wrong-typed `label`. Whole-file, that `label` failed the layer and the
/// reload published the built-in default instead — `/run/hyperhive/host.sock`,
/// the 2 s cadence, no decorations — so the rows silently went looking for a
/// different hive. Per key, it costs that one label.
///
/// Falsification: point `ConfigSource::read` back at a whole-file reader (give
/// `AgentsFile::validate` an error whenever `parsed` rejects anything) and the
/// socket assertion reds.
#[tokio::test(start_paused = true)]
async fn a_reload_with_a_bad_display_value_keeps_the_files_socket() {
    let hive = FakeHive::serve(replies(&[(
        "agent_status",
        &fixture("agent_status_grouped.json"),
    )]));
    let socket = hive.path().display().to_string();
    let layer_dir = tempfile::tempdir().expect("a tempdir");
    let layer: PathBuf = layer_dir.path().join("agents.toml");

    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(vec![layer.clone()]),
    ));
    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    tx.send(Cmd::SetVisible(true)).expect("the lane is open");
    assert!(matches!(
        recv_status_lane(&mut msg_rx, "a poll answer").await,
        Msg::Status(Ok(_))
    ));

    std::fs::write(
        &layer,
        format!(
            "socket = {}\npoll_seconds = 1\n\
             [display.trollshell-choom]\nlabel = 5\nproject = \"viberoot\"\n\
             [display.argus]\nlabel = \"Argus\"\n",
            toml::Value::from(socket.as_str())
        ),
    )
    .expect("write the overlay");

    let reloaded = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            tokio::time::advance(Duration::from_secs(1)).await;
            settle().await;
            while let Ok(msg) = msg_rx.try_recv() {
                if let Msg::Config(cfg) = msg {
                    return cfg;
                }
            }
        }
    })
    .await
    .expect("an edited layer must be re-read");

    assert_eq!(reloaded.socket, socket, "the file's socket survives");
    assert_eq!(reloaded.poll_seconds, 1, "…and so does its cadence");
    assert_eq!(
        reloaded.project_for("trollshell-choom"),
        Some("viberoot"),
        "the bad label's own entry keeps its good key"
    );
    assert_eq!(
        reloaded.label_for("trollshell-choom"),
        "trollshell-choom",
        "the bad label falls back to the hive's name"
    );
    assert_eq!(
        reloaded.label_for("argus"),
        "Argus",
        "another agent's entry applies"
    );
    task.abort();
}

/// Drive ticks until a `Msg::Config` shows up, or `None` if none does in `secs`.
async fn next_config(rx: &mut mpsc::UnboundedReceiver<Msg>, secs: u64) -> Option<AgentsConfig> {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            tokio::time::advance(Duration::from_secs(1)).await;
            settle().await;
            while let Ok(msg) = rx.try_recv() {
                if let Msg::Config(cfg) = msg {
                    return *cfg;
                }
            }
        }
    })
    .await
    .ok()
}

/// **A live reload of a corrupt `agents.toml` keeps the config in use**
/// (review of `main`, LOW) — a whole-file failure (not TOML) still reaches
/// `ConfigSource::read`'s `Err`, and used to publish the built-in default:
/// default socket, default cadence, `[display]` wiped, rows "no socket" until
/// the file was fixed. Now the running config stays, and fixing the file applies.
///
/// Falsification: make `ConfigSource::read` return `Some(AgentsConfig::default())`
/// on `Err` and the corrupt-step assertion reds.
#[tokio::test(start_paused = true)]
async fn a_corrupt_reload_keeps_the_running_config_until_the_file_is_fixed() {
    let hive = FakeHive::serve(replies(&[(
        "agent_status",
        &fixture("agent_status_grouped.json"),
    )]));
    let socket = hive.path().display().to_string();
    let good = |label: &str, secs: u64| {
        format!(
            "socket = {}\npoll_seconds = {secs}\n[display.argus]\nlabel = \"{label}\"\n",
            toml::Value::from(socket.as_str())
        )
    };
    let layer_dir = tempfile::tempdir().expect("a tempdir");
    let layer: PathBuf = layer_dir.path().join("agents.toml");

    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(vec![layer.clone()]),
    ));
    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    tx.send(Cmd::SetVisible(true)).expect("the lane is open");

    // A good file is picked up.
    write_at(&layer, &good("Argus", 3), 1_000);
    let running = next_config(&mut msg_rx, 30)
        .await
        .expect("the file applies");
    assert_eq!(running.socket, socket);
    assert_eq!(running.poll_seconds, 3);
    assert_eq!(running.label_for("argus"), "Argus");

    // Corrupt it: nothing is published (least of all the default).
    write_at(&layer, "socket = [unterminated\n", 2_000);
    assert!(
        next_config(&mut msg_rx, 30).await.is_none(),
        "a corrupt file must not publish a config"
    );

    // Fix it: the new values apply.
    write_at(&layer, &good("Argus II", 5), 3_000);
    let fixed = next_config(&mut msg_rx, 30).await.expect("the fix applies");
    assert_eq!(fixed.socket, socket);
    assert_eq!(fixed.poll_seconds, 5);
    assert_eq!(fixed.label_for("argus"), "Argus II");
    task.abort();
}

/// How many times the journal named `trollshell-choom`'s bad `label`.
fn label_lines(log: &Captured) -> usize {
    log.warnings()
        .iter()
        .filter(|w| w.contains("display.*.label = trollshell-choom: 5 is not valid"))
        .count()
}

/// Write `body` to `path` and set its mtime explicitly, so two edits can never
/// share an mtime granule and read as one.
fn write_at(path: &Path, body: &str, secs: u64) {
    std::fs::write(path, body).expect("write");
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open")
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .expect("set mtime");
}

/// **A live reload names a rejected key once per edit, not once per tick**
/// (#1457 review, MEDIUM 1) — the journal half of #1451 on the reload path.
///
/// `a_reload_with_a_bad_display_value_keeps_the_files_socket` pins the
/// reload's *values*; this pins that the rejection is *said*, and said once.
/// Twelve ticks after one edit give exactly one line (the reload only
/// re-reads when a stamp moved), and a second edit gives a second line — the
/// control that makes the first count a statement about ticks rather than a
/// capture that saw nothing.
///
/// Falsification (verified red): make `ConfigSource::read` silent
/// (`load_from` + `parsed().0`, no line) or whole-file (the built-in default
/// on any rejection) and the count is 0; make `ConfigSource::changed` always
/// `true` and it is one per tick.
#[tokio::test(start_paused = true)]
async fn a_live_reload_reports_a_bad_key_once_per_edit_not_once_per_tick() {
    let (log, _guard) = capture();
    let hive = FakeHive::serve(replies(&[(
        "agent_status",
        &fixture("agent_status_grouped.json"),
    )]));
    let socket = hive.path().display().to_string();
    let dir = tempfile::tempdir().expect("tempdir");
    let layer = dir.path().join("agents.toml");
    let body = format!(
        "socket = {}\npoll_seconds = 1\n[display.trollshell-choom]\nlabel = 5\n",
        toml::Value::from(socket.as_str())
    );

    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<Msg>();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        AgentsConfig {
            socket: socket.clone(),
            poll_seconds: 1,
            ..AgentsConfig::default()
        },
        ConfigSource::over(vec![layer.clone()]),
    ));
    tx.send(Cmd::SetVisible(true)).expect("the lane is open");
    settle().await;

    write_at(&layer, &body, 1_000_000);
    for _ in 0..12 {
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        while msg_rx.try_recv().is_ok() {}
    }
    assert_eq!(
        label_lines(&log),
        1,
        "one line for one edit across 12 ticks: {:?}",
        log.warnings()
    );
    assert!(
        !hive.seen().is_empty(),
        "the file's socket is the one polled"
    );

    // Control: a second edit (a new mtime) is a second line.
    write_at(&layer, &body, 1_000_001);
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        while msg_rx.try_recv().is_ok() {}
    }
    assert_eq!(label_lines(&log), 2, "{:?}", log.warnings());
    task.abort();
}

/// **A refused write reaches the reducer.** The hive answers `ok: false` to a
/// `set_paused`; the task must turn that into a `Msg::WriteRefused` carrying
/// the daemon's own words, and must still re-poll so the row un-sticks.
///
/// `reducer.rs` covers the other half — `Msg::WriteRefused` → exactly one
/// `Effect::Notify` — by feeding the message directly, which means it does
/// **not** cover the send. Measured: deleting the `msg_tx.send` in `poll.rs`
/// leaves the whole suite green without this test.
///
/// Falsification: delete that send and this fails on `recv_soon`'s deadline.
#[tokio::test(start_paused = true)]
async fn a_refused_write_reaches_the_reducer_and_still_re_polls() {
    let hive = FakeHive::serve(replies(&[
        ("agent_status", &fixture("agent_status_grouped.json")),
        ("set_paused", &fixture("error.json")),
    ]));
    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(Vec::new()),
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    assert!(matches!(
        recv_status_lane(&mut msg_rx, "a poll answer").await,
        Msg::Status(Ok(_))
    ));
    settle().await;

    tx.send(Cmd::Send(Request::SetPaused {
        name: "trollshell-choom".to_owned(),
        paused: true,
    }))
    .expect("the lane is open");

    match recv_status_lane(&mut msg_rx, "the refusal").await {
        Msg::WriteRefused { request, reason } => {
            assert_eq!(
                request,
                Request::SetPaused {
                    name: "trollshell-choom".to_owned(),
                    paused: true,
                },
                "the refusal must carry the frame that was refused"
            );
            assert!(
                reason.contains("ghost"),
                "the hive's own words, not a stand-in: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }

    // …and the roster is re-read regardless, which is what un-sticks the row's
    // optimistic flip.
    assert!(matches!(
        recv_status_lane(&mut msg_rx, "the reconciling poll").await,
        Msg::Status(Ok(_))
    ));
    task.abort();
}

/// **The `urls_done` latch.** `Urls` is asked once per session, not once per
/// poll — it backs a link that changes about never, and a per-poll round trip
/// would double this plugin's socket traffic for nothing.
///
/// Falsification: never set `*urls_done = true` in `poll_once` and the
/// `urls == 1` assertion goes red (it climbs with the poll count).
#[tokio::test(start_paused = true)]
async fn urls_is_fetched_once_per_session_not_once_per_poll() {
    let hive = FakeHive::serve(replies(&[
        ("agent_status", &fixture("agent_status_grouped.json")),
        ("urls", &fixture("urls.json")),
    ]));
    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(Vec::new()),
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    tx.send(Cmd::SetVisible(true)).expect("the lane is open");

    // Several cadences worth of polls.
    for _ in 0..8 {
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
    }
    while msg_rx.try_recv().is_ok() {}

    let seen = hive.seen();
    let statuses = seen
        .iter()
        .filter(|l| l.contains(r#""cmd":"agent_status""#))
        .count();
    let urls = seen
        .iter()
        .filter(|l| l.contains(r#""cmd":"urls""#))
        .count();
    assert!(statuses > 2, "several polls happened: {statuses}");
    assert_eq!(urls, 1, "Urls must be asked exactly once per session");
    task.abort();
}

/// **#1140's review, LOW-2.** A hive that is down costs **one** failed connect
/// per tick, not three.
///
/// The ordering's stated reason — `AgentStatus` first, `Pending` and `Urls`
/// skipped when it fails — was unpinned: replacing the `if !ok { return; }`
/// with `if false` left the suite green, and a down hive would then burn three
/// connect attempts every tick for as long as the sidebar is open.
///
/// Falsification: delete that early return and `seen()` grows past one, or —
/// since the fake is not even bound here — a `Msg::Pending` arrives where none
/// should.
#[tokio::test(start_paused = true)]
async fn a_failed_status_skips_the_rest_of_the_tick() {
    // A path with no socket behind it: every connect fails.
    let dir = tempfile::tempdir().expect("a tempdir");
    let cfg = AgentsConfig {
        socket: dir.path().join("absent.sock").display().to_string(),
        poll_seconds: 1,
        ..AgentsConfig::default()
    };
    let (_tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg,
        ConfigSource::over(Vec::new()),
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    match recv_soon(&mut msg_rx, "the seed poll's failure").await {
        Msg::Status(Err(_)) => {}
        other => panic!("expected a failed status, got {other:?}"),
    }

    // Nothing else from that tick: no `Pending`, no `Urls`.
    settle().await;
    assert!(
        msg_rx.try_recv().is_err(),
        "a failed status must end the tick — no `Pending`, no `Urls`"
    );
    task.abort();
}

/// The refusal lane (#1140's review, LOW-3): `Pending` answering `ok: false`
/// reaches the reducer as `Msg::Pending(Err(…))` rather than being swallowed,
/// so the badges it can no longer vouch for are dropped.
///
/// Falsification: go back to logging the error and dropping it, and the
/// `Msg::Pending(Err(_))` never arrives — this fails on `recv_soon`'s deadline.
#[tokio::test(start_paused = true)]
async fn a_refused_pending_reaches_the_reducer() {
    let hive = FakeHive::serve(replies(&[
        ("agent_status", &fixture("agent_status_grouped.json")),
        ("pending", &fixture("error.json")),
    ]));
    let (_tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg_for(&hive),
        ConfigSource::over(Vec::new()),
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    assert!(matches!(
        recv_soon(&mut msg_rx, "a poll answer").await,
        Msg::Status(Ok(_))
    ));
    match recv_soon(&mut msg_rx, "the refused approval queue").await {
        Msg::Pending(Err(e)) => assert!(e.to_string().contains("ghost"), "{e}"),
        other => panic!("expected a refused queue, got {other:?}"),
    }
    task.abort();
}

/// `swarm` set must route the poll to the swarm and refuse a write, never dial
/// `host.sock`. The two lines that do it (the `poll_once` branch and the `Send`
/// guard) are only reached through the task, so the seam tests of
/// `swarm::fetch_status` do not cover them.
///
/// It runs on a normal runtime, not `start_paused`: the poll does a real
/// `spawn_blocking` and a real child process. With no usable `swarmctl` (absent,
/// or present and refusing a plain-http origin) the seed poll is a `Refused`
/// either way, never the fake hive's roster.
#[tokio::test]
async fn swarm_mode_never_dials_host_sock_and_refuses_writes() {
    let hive = FakeHive::serve(replies(&[(
        "agent_status",
        &fixture("agent_status_grouped.json"),
    )]));
    let cfg = AgentsConfig {
        socket: hive.path().display().to_string(),
        swarm: Some("http://127.0.0.1:1".to_owned()),
        poll_seconds: 3600,
        ..AgentsConfig::default()
    };
    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with(
        rx,
        msg_tx,
        cfg,
        ConfigSource::over(Vec::new()),
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    match recv_soon(&mut msg_rx, "the seed poll").await {
        Msg::Status(Err(HiveError::Refused { .. })) => {}
        other => panic!("the seed poll must go to the swarm, got {other:?}"),
    }
    tx.send(Cmd::Send(Request::SetPaused {
        name: "iris".to_owned(),
        paused: true,
    }))
    .expect("the lane is open");
    match recv_soon(&mut msg_rx, "the refusal").await {
        Msg::WriteRefused { reason, .. } => {
            assert!(reason.contains("names no hive"), "{reason}");
        }
        other => panic!("expected the swarm-mode refusal, got {other:?}"),
    }
    assert!(
        hive.seen().is_empty(),
        "swarm mode dialled host.sock: {:?}",
        hive.seen()
    );
    task.abort();
}

/// A gateway on loopback that answers every request 401, and how many it got.
fn gateway_that_refuses_every_token() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let origin = format!("http://{}", listener.local_addr().expect("addr"));
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = std::sync::Arc::clone(&count);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (mut head, mut buf) = (Vec::new(), [0u8; 1024]);
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 401 X\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        }
    });
    (origin, count)
}

/// A stand-in `swarmctl`: logs its arguments, hands out `a`, then `b` for every
/// ask after the first or a `--refresh`.
fn fake_swarmctl(dir: &Path) -> (String, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let calls = dir.join("calls");
    let seen = dir.join("seen");
    let bin = dir.join("swarmctl");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\necho \"$*\" >> {calls}\ncase \"$*\" in *--refresh*) echo b;; *)\n  if [ -f {seen} ]; then echo b; else touch {seen}; echo a; fi;; esac\n",
            calls = calls.display(),
            seen = seen.display()
        ),
    )
    .expect("script");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    (bin.display().to_string(), calls)
}

/// A gateway that refuses a freshly minted token costs one refresh, not one per
/// poll: the task carries the refused token from one poll to the next.
///
/// Falsification: build a fresh `RefusedToken` per poll in `poll_once` and the
/// second poll asks the gateway and swarmctl again.
#[tokio::test]
async fn a_login_the_gateway_refuses_is_not_refreshed_every_poll() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (bin, calls) = fake_swarmctl(dir.path());
    let (origin, requests) = gateway_that_refuses_every_token();
    let cfg = AgentsConfig {
        swarm: Some(origin.clone()),
        poll_seconds: 3600,
        ..AgentsConfig::default()
    };
    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with_swarm(
        rx,
        msg_tx,
        cfg,
        ConfigSource::over(Vec::new()),
        SwarmEnv { bin, ca_file: None },
    ));

    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    for tick in ["the seed poll", "the second poll"] {
        if tick == "the second poll" {
            // The sidebar opens: the task polls again.
            tx.send(Cmd::SetVisible(true)).expect("the lane is open");
        }
        match recv_soon(&mut msg_rx, tick).await {
            Msg::Status(Err(HiveError::Refused { reason })) => {
                assert!(reason.contains("swarmctl login"), "{tick}: {reason}");
            }
            other => panic!("{tick}: expected the login refusal, got {other:?}"),
        }
    }
    task.abort();

    let asked = std::fs::read_to_string(&calls).expect("swarmctl was run");
    let want = format!("--swarm {origin} token");
    assert_eq!(
        asked.lines().collect::<Vec<_>>(),
        [want.as_str(), &format!("{want} --refresh"), want.as_str()],
        "two polls: ask, refresh, then ask again and stop"
    );
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the second poll does not ask the gateway again"
    );
}

/// The swarm's CA reaches the fetch: an unusable file is a refusal that names
/// it, before `swarmctl` is run at all.
///
/// Falsification: have `poll_once` drop `SwarmEnv::ca_file` and the poll runs
/// the fake `swarmctl` and fails on the unreachable gateway instead.
#[tokio::test]
async fn the_swarm_ca_from_the_environment_reaches_the_poll() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (bin, calls) = fake_swarmctl(dir.path());
    let cfg = AgentsConfig {
        swarm: Some("https://127.0.0.1:1".to_owned()),
        poll_seconds: 3600,
        ..AgentsConfig::default()
    };
    let (_tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with_swarm(
        rx,
        msg_tx,
        cfg,
        ConfigSource::over(Vec::new()),
        SwarmEnv {
            bin,
            ca_file: Some("/nonexistent/swarm-ca.pem".to_owned()),
        },
    ));
    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    match recv_soon(&mut msg_rx, "the seed poll").await {
        Msg::Status(Err(HiveError::Refused { reason })) => {
            assert!(reason.contains("SWARMCTL_CA_FILE"), "{reason}");
        }
        other => panic!("expected the CA refusal, got {other:?}"),
    }
    assert!(!calls.exists(), "swarmctl ran for a swarm we cannot verify");
    task.abort();
}

/// What a test swarm gateway saw: `METHOD path body` for each request.
type GatewayLog = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A swarm gateway on loopback. The n-th `GET` answers `rosters[n]` (the last
/// one for every later `GET`), a `PUT` answers `[]`; with `refuse_after_first`
/// every request after the first is a 401.
fn swarm_gateway(rosters: Vec<&'static str>, refuse_after_first: bool) -> (String, GatewayLog) {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let origin = format!("http://{}", listener.local_addr().expect("addr"));
    let seen: GatewayLog = std::sync::Arc::default();
    let log = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        let (mut gets, mut total) = (0usize, 0usize);
        for mut stream in listener.incoming().flatten() {
            let (mut raw, mut buf) = (Vec::new(), [0u8; 1024]);
            let split = loop {
                if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break raw.len(),
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                }
            };
            let head = String::from_utf8_lossy(&raw[..split]).into_owned();
            let want = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .and_then(|n| n.trim().parse().ok())
                })
                .unwrap_or(0usize);
            while raw.len() < split + want {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                }
            }
            let line = head.lines().next().unwrap_or_default();
            let (method, rest) = line.split_once(' ').unwrap_or_default();
            let path = rest.split(' ').next().unwrap_or_default();
            let body = String::from_utf8_lossy(&raw[split..]).into_owned();
            log.lock()
                .expect("log")
                .push(format!("{method} {path} {body}"));
            let (status, answer) = if refuse_after_first && total > 0 {
                (401, "")
            } else if method == "GET" {
                let at = gets.min(rosters.len() - 1);
                gets += 1;
                (200, rosters[at])
            } else {
                (200, "[]")
            };
            total += 1;
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{answer}",
                    answer.len()
                )
                .as_bytes(),
            );
        }
    });
    (origin, seen)
}

/// One roster row for `iris` on `hive`.
fn iris(hive: &str, running: bool, wanted: &str, extra: &str) -> &'static str {
    Box::leak(
        format!(
            r#"[{{"name":"iris","hive":"{hive}","freshness":"fresh","snapshot":{{"running":{running}}},"wanted":"{wanted}"{extra}}}]"#
        )
        .into_boxed_str(),
    )
}

/// The `PUT`s a gateway saw.
fn puts(log: &GatewayLog) -> Vec<String> {
    log.lock()
        .expect("log")
        .iter()
        .filter(|l| l.starts_with("PUT "))
        .cloned()
        .collect()
}

/// Start the task against `origin` in swarm mode with `bin` as swarmctl:
/// the command lane, the message feed (the seed config and roster consumed) and
/// the task.
async fn swarm_task(
    origin: String,
    bin: String,
) -> (
    hytte_plugin::CmdSender<Cmd>,
    mpsc::UnboundedReceiver<Msg>,
    tokio::task::JoinHandle<()>,
) {
    let cfg = AgentsConfig {
        swarm: Some(origin),
        poll_seconds: 3600,
        ..AgentsConfig::default()
    };
    let (tx, rx) = cmd_channel();
    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(poll_task_with_swarm(
        rx,
        msg_tx,
        cfg,
        ConfigSource::over(Vec::new()),
        SwarmEnv { bin, ca_file: None },
    ));
    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed config").await,
        Msg::Config(_)
    ));
    assert!(matches!(
        recv_soon(&mut msg_rx, "the seed roster").await,
        Msg::Status(Ok(_))
    ));
    (tx, msg_rx, task)
}

fn pause(paused: bool) -> Request {
    Request::SetPaused {
        name: "iris".to_owned(),
        paused,
    }
}

/// In swarm mode a stop, a start and a pause are declarations to the swarm:
/// `PUT /api/hives/{hive}/agents/{agent}/state` with the state, on the hive the
/// latest roster named for the agent, and the roster is read again after each.
///
/// Falsification: send them to `host.sock` (the fake hive sees them), or drop
/// the hive lookup, and the gateway's log differs.
#[tokio::test]
async fn swarm_mode_declares_start_stop_and_pause_to_the_swarm() {
    use hytte_plugin_agents::hive::wire::Scope;
    use hytte_plugin_agents::model::AgentName;
    let dir = tempfile::tempdir().expect("tempdir");
    let (bin, _calls) = fake_swarmctl(dir.path());
    let (origin, seen) = swarm_gateway(
        vec![
            iris("pr1ma", true, "up", ""),
            iris("pr1ma", false, "offline", ""),
            iris("pr1ma", true, "up", ""),
            iris("pr1ma", true, "paused", ""),
            iris("pr1ma", true, "up", ""),
        ],
        false,
    );
    let hive = FakeHive::serve(replies(&[]));
    let (tx, mut msg_rx, task) = swarm_task(origin, bin).await;
    let name = AgentName::parse("iris").expect("legal");
    for request in [
        Request::Stop {
            scope: Scope::agent(&name),
            graceful: true,
        },
        Request::Start {
            scope: Scope::agent(&name),
        },
        pause(true),
        pause(false),
    ] {
        tx.send(Cmd::Send(request)).expect("the lane is open");
        assert!(
            matches!(
                recv_soon(&mut msg_rx, "the re-poll").await,
                Msg::Status(Ok(_))
            ),
            "a write is followed by a roster read, and no refusal"
        );
    }
    assert_eq!(
        puts(&seen),
        [
            r#"PUT /api/hives/pr1ma/agents/iris/state {"state":"offline"}"#,
            r#"PUT /api/hives/pr1ma/agents/iris/state {"state":"up"}"#,
            r#"PUT /api/hives/pr1ma/agents/iris/state {"state":"paused"}"#,
            r#"PUT /api/hives/pr1ma/agents/iris/state {"state":"up"}"#,
        ]
    );
    assert!(hive.seen().is_empty(), "host.sock was dialled");
    task.abort();
}

/// What the swarm cannot do, or would do wrongly, is refused with a reason and
/// nothing is declared.
#[tokio::test]
async fn swarm_mode_refuses_what_the_swarm_cannot_do_or_would_get_wrong() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (bin, _calls) = fake_swarmctl(dir.path());
    let parked = r#","paused_usage_limit":{"resets_at":1}"#;
    for (roster, request, want) in [
        (
            iris("pr1ma", true, "up", ""),
            Request::Restart {
                name: "iris".to_owned(),
            },
            "no restart",
        ),
        (
            iris("pr1ma", true, "up", ""),
            Request::SetPaused {
                name: "stranger".to_owned(),
                paused: true,
            },
            "names no hive for stranger",
        ),
        // The swarm's `paused` is a running agent: pausing a stopped one would
        // start it.
        (
            iris("pr1ma", false, "offline", ""),
            pause(true),
            "pausing would start it",
        ),
        // Nothing to change.
        (
            iris("pr1ma", true, "paused", ""),
            pause(true),
            "already wants iris paused",
        ),
        (
            iris("pr1ma", true, "up", parked),
            pause(false),
            "usage limit",
        ),
    ] {
        let (origin, seen) = swarm_gateway(vec![roster], false);
        let (tx, mut msg_rx, task) = swarm_task(origin, bin.clone()).await;
        tx.send(Cmd::Send(request)).expect("the lane is open");
        match recv_soon(&mut msg_rx, "the refusal").await {
            Msg::WriteRefused { reason, .. } => assert!(reason.contains(want), "{want}: {reason}"),
            other => panic!("{want}: expected a refusal, got {other:?}"),
        }
        assert!(
            matches!(
                recv_soon(&mut msg_rx, "the re-poll").await,
                Msg::Status(Ok(_))
            ),
            "{want}: the row is re-read so an optimistic flip un-sticks"
        );
        assert!(puts(&seen).is_empty(), "{want}: declared {:?}", puts(&seen));
        task.abort();
    }
}

/// A resume of a stopped agent is let through: for one still deploying it is the
/// only way to start it.
#[tokio::test]
async fn a_resume_of_a_stopped_agent_is_declared() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (bin, _calls) = fake_swarmctl(dir.path());
    let (origin, seen) = swarm_gateway(vec![iris("pr1ma", false, "paused", "")], false);
    let (tx, mut msg_rx, task) = swarm_task(origin, bin).await;
    tx.send(Cmd::Send(pause(false))).expect("the lane is open");
    assert!(matches!(
        recv_soon(&mut msg_rx, "the re-poll").await,
        Msg::Status(Ok(_))
    ));
    assert_eq!(
        puts(&seen),
        [r#"PUT /api/hives/pr1ma/agents/iris/state {"state":"up"}"#]
    );
    task.abort();
}

/// The hive a write names is the one the latest roster gave, not the first.
#[tokio::test]
async fn a_write_names_the_hive_the_latest_roster_gives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (bin, _calls) = fake_swarmctl(dir.path());
    let (origin, seen) = swarm_gateway(
        vec![
            iris("pr1ma", true, "up", ""),
            iris("beta", true, "paused", ""),
        ],
        false,
    );
    let (tx, mut msg_rx, task) = swarm_task(origin, bin).await;
    for paused in [true, false] {
        tx.send(Cmd::Send(pause(paused))).expect("the lane is open");
        assert!(matches!(
            recv_soon(&mut msg_rx, "the re-poll").await,
            Msg::Status(Ok(_))
        ));
    }
    assert_eq!(
        puts(&seen),
        [
            r#"PUT /api/hives/pr1ma/agents/iris/state {"state":"paused"}"#,
            r#"PUT /api/hives/beta/agents/iris/state {"state":"up"}"#,
        ]
    );
    task.abort();
}

/// A write whose token the gateway refuses even fresh latches it for the next
/// poll: the latch is the task's, shared by reads and writes.
///
/// Falsification: give the write its own `RefusedToken` and the re-poll pays
/// another GET and another `--refresh`.
#[tokio::test]
async fn a_write_401_latches_for_the_poll() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (bin, calls) = fake_swarmctl(dir.path());
    let (origin, seen) = swarm_gateway(vec![iris("pr1ma", true, "up", "")], true);
    let (tx, mut msg_rx, task) = swarm_task(origin, bin).await;
    tx.send(Cmd::Send(pause(true))).expect("the lane is open");
    match recv_soon(&mut msg_rx, "the refusal").await {
        Msg::WriteRefused { reason, .. } => {
            assert!(reason.contains("swarmctl login"), "{reason}");
        }
        other => panic!("expected the login refusal, got {other:?}"),
    }
    assert!(matches!(
        recv_soon(&mut msg_rx, "the re-poll").await,
        Msg::Status(Err(HiveError::Refused { .. }))
    ));
    let log = seen.lock().expect("log").clone();
    assert_eq!(
        log.len(),
        3,
        "seed GET, PUT, PUT after the refresh; the re-poll sends nothing: {log:?}"
    );
    let asked = std::fs::read_to_string(&calls).expect("calls");
    assert_eq!(asked.matches("--refresh").count(), 1, "{asked}");
    task.abort();
}

//! Layer-shell **consent prompt** overlay (#487 phase 1b).
//!
//! Unlike the other overlays in this family, this one isn't driven by a service
//! signal — it is raised on demand by the plugin effect broker
//! ([`crate::plugins`]) when a plugin emits `Effect::RequestConsent` (the
//! motivating consumer is the `infobroker` data broker asking a human to approve
//! a local AI agent's data request). [`request`] shows a centered, focus-grabbing
//! card on niri's focused output — *"⟨agent⟩ wants: ⟨scope⟩ from ⟨datasource⟩"* —
//! and routes the choice back to the requesting plugin as
//! `HostMsg::ConsentDecision` over its outbound channel.
//!
//! # Two cards, and silence sends nothing on either (#947 P3, #1542)
//!
//! The effect carries a [`ConsentChoices`], and this module is the only place
//! that turns it into widgets:
//!
//! | [`ConsentChoices`] | buttons | 60 s / `Esc` / no output | keyboard default |
//! | --- | --- | --- | --- |
//! | `Grant` (default) | Allow once / This session / Always / Deny | **nothing is sent** | none |
//! | `Approval` | **Approve / Deny** | **nothing is sent** | none |
//!
//! `Grant`'s buttons are #487's, down to the byte: `GRANT_CARD` is the same
//! four labels in the same order with the same style classes, and
//! `golden_card_*` pins that.
//!
//! `Approval` (spec §6.5) is for a one-shot decision on a queued item — a
//! hyperhive approval — where "This session" and "Always" would name a standing
//! grant the requester cannot honour.
//!
//! **Silence decides nothing**, on either card. A `Deny` is a durable answer
//! on both requesters' far sides — the hive resolves the approval, and the
//! infobroker persists a standing refusal to `grants.toml` — and "nobody was at
//! the screen" is not evidence for either. So only a click on **Deny** sends
//! `Deny`. A prompt that times out, is dismissed with `Esc`, or has no output
//! to be drawn on sends no decision at all, and the requester's own deadline
//! answers for it: the agents plugin keeps the approval pending and re-raises
//! on demand, and the infobroker's park timeout answers the agent with a
//! transient, retryable refusal and persists nothing. That was the approval
//! card's rule from the start (#947 P3); the grant card denied on silence until
//! #1542 item 5 (Annika, 2026-10-27, from #1489's owner question 2). See
//! [`ConsentChoices::unanswered`], which is where the rule lives so both ends
//! read it from one place.
//!
//! **Neither card focuses a button** when it opens (Annika on #1601,
//! 2026-12-16: "none, so you have to click"). The surface takes the keyboard
//! exclusively, so a stray `Return` or `Space` must not be able to answer it
//! either way — on the grant card, #487's default (`Always`) let one grant an
//! agent permanent access. `Esc` dismisses either card, sending nothing, and
//! the buttons stay focusable, so `Tab` reaches them for a keyboard user who
//! means to answer ("I'd prefer to tab to the button"). See
//! [`keyboard_default`].
//!
//! **Bounded (60 s).** Every prompt tears down after `PROMPT_TIMEOUT`, so a
//! wedged UI never leaves a card on screen; that teardown sends nothing (the
//! table above). Every prompt resolves **exactly once** — the first of a
//! button click, `Esc`, or the timeout wins and cancels the rest. A card taken
//! off the screen unresolved — superseded by a newer request, closed by a
//! hot-plug — sends **nothing** either: its requester falls back to its own
//! deadline, and no decision is made for a card nobody can see.
//!
//! **Focused output.** [`install`] registers each monitor by connector;
//! [`request`] picks the monitor for niri's focused output via the shared
//! [`crate::components::focused_output`] cache (#496/#440/#517), falling back to
//! any mounted one.
//!
//! CSS hooks (`ts-`-prefixed, matching the prompt overlay's shape):
//! - window root: `.ts-consent`
//! - inner card: `.ts-consent-root`
//! - title: `.ts-consent-title`
//! - subtitle (⟨agent⟩ wants …): `.ts-consent-subtitle`
//! - detail line: `.ts-consent-detail`

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use crate::components::focused_output;

use hytte::gtk::{self, gdk, glib, prelude::*};
use hytte::prelude::*;
use hytte::ui::{Layer, layer_window};
use hytte_plugin_proto::{CONSENT_PROMPT_TIMEOUT_SECS, ConsentChoices, ConsentDecision, HostMsg};
use tokio::sync::mpsc;

/// How long a prompt stays up unanswered before it tears itself down (#487).
///
/// Read from the **proto**, not spelled here, since #1140: a requester
/// receives nothing when this fires and must run its own deadline, so the
/// number is one both processes read rather than two that happen to agree
/// today ([`CONSENT_PROMPT_TIMEOUT_SECS`]).
///
/// What the teardown *sends* is [`ConsentChoices::unanswered`]'s call, not this
/// constant's: nothing at all, on either card (#1542 item 5 made that true of
/// the grant card too).
const PROMPT_TIMEOUT: Duration = Duration::from_secs(CONSENT_PROMPT_TIMEOUT_SECS);

/// The timeout [`request`] arms: [`PROMPT_TIMEOUT`], except under `gtk_tests`,
/// which shortens it so the real timer path — the one a superseded card's late
/// resolution runs — is driven rather than stood in for. Compiled out of every
/// shipped build.
fn prompt_timeout() -> Duration {
    #[cfg(all(test, feature = "system-tests"))]
    {
        if let Some(timeout) = gtk_tests::TIMEOUT.get() {
            return timeout;
        }
    }
    PROMPT_TIMEOUT
}

/// One button on a consent card: the label the human reads, the decision a
/// click sends, and the style class that colours it.
///
/// A table rather than four hand-built widgets, because the *card* is the thing
/// two choice sets disagree about and a table is the thing a test can compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    /// The button's label.
    pub(crate) label: &'static str,
    /// What a click on it routes back to the requesting plugin.
    pub(crate) decision: ConsentDecision,
    /// A libadwaita style class, or `""` for a plain button.
    pub(crate) class: &'static str,
}

/// #487's four-button grant card, in its original order and styling.
///
/// Order is left-to-right as appended, and `Deny` leads deliberately: it sits
/// furthest from the pointer's resting place on the affirmative end.
const GRANT_CARD: &[Choice] = &[
    Choice {
        label: "Deny",
        decision: ConsentDecision::Deny,
        class: "destructive-action",
    },
    Choice {
        label: "Allow once",
        decision: ConsentDecision::AllowOnce,
        class: "",
    },
    Choice {
        label: "This session",
        decision: ConsentDecision::AllowSession,
        class: "",
    },
    Choice {
        label: "Always",
        decision: ConsentDecision::AllowAlways,
        class: "suggested-action",
    },
];

/// The #947 P3 two-button card: **Approve / Deny**, same rhythm as the grant
/// card (destructive first, affirmative last, one suggested action).
///
/// `Approve` sends [`ConsentDecision::AllowOnce`] — the one variant that means
/// "this request and no future one", which is exactly what spec §6.5 wants and
/// the only affirmative that does not imply a standing grant the requester
/// would have to invent a policy for. A requester that maps *every* `Allow*` to
/// its one-shot action (as the agents plugin does) therefore reads the same
/// answer from either card.
const APPROVAL_CARD: &[Choice] = &[
    Choice {
        label: "Deny",
        decision: ConsentDecision::Deny,
        class: "destructive-action",
    },
    Choice {
        label: "Approve",
        decision: ConsentDecision::AllowOnce,
        class: "suggested-action",
    },
];

/// The buttons a choice set draws, left to right.
pub(crate) const fn card(choices: ConsentChoices) -> &'static [Choice] {
    match choices {
        ConsentChoices::Grant => GRANT_CARD,
        ConsentChoices::Approval => APPROVAL_CARD,
    }
}

/// Everything [`request`] needs to know about *which* card it is drawing,
/// resolved once, up front.
///
/// This type exists to make one class of regression unrepresentable rather than
/// merely tested. Before it, three separate call sites inside `request` — the
/// no-monitor fallback, `Esc`, and the 60 s timer — each decided for themselves
/// what an unanswered prompt sends, and each could be independently changed to
/// `ConsentDecision::Deny` with the whole suite green (#1140's review, HIGH-1).
/// That is the §6.5 regression in one line, three times over: a durable deny of
/// a queued hive config-merge that nobody looked at.
///
/// Now `on_silence` is computed **once** from [`ConsentChoices::unanswered`] and
/// the three sites read this field. `request`'s body consequently names no
/// [`ConsentDecision`] variant at all, which
/// `request_never_names_a_decision_of_its_own` asserts over this file's own
/// source — crude, on the `nix/lint-bind-pins.py` precedent, and the only thing
/// that reaches the two sites living inside the widget half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardPlan {
    /// The buttons, left to right.
    pub(crate) buttons: &'static [Choice],
    /// Which of them takes the keyboard focus, if any.
    pub(crate) focus: Option<usize>,
    /// The card's bold first line.
    pub(crate) title: &'static str,
    /// What a prompt nobody answered sends — `None` means *nothing at all*.
    pub(crate) on_silence: Option<ConsentDecision>,
}

/// Resolve the whole card from the requester's choice set.
pub(crate) fn plan(choices: ConsentChoices) -> CardPlan {
    CardPlan {
        buttons: card(choices),
        focus: keyboard_default(choices),
        title: title_for(choices),
        on_silence: choices.unanswered(),
    }
}

/// Which button (as an index into [`card`]) takes the keyboard focus when the
/// prompt appears, if any: **none**, on either card (Annika on #1601,
/// 2026-12-16: "none, so you have to click").
///
/// The surface holds the keyboard exclusively, so any default would let a
/// stray `Return` or `Space` from another window answer the card. Every button
/// on both cards is consequential: the approval card's two merge a config
/// change or resolve the request negatively, and on the grant card the old
/// default, `Always`, granted an agent permanent access. `Esc` dismisses
/// either card and sends nothing.
///
/// No default is not no keyboard: the buttons stay focusable, so `Tab` and
/// `Shift+Tab` reach them for a keyboard user who means to answer (Annika, the
/// same comment: "I'd prefer to tab to the button"). Nothing here or in
/// [`request`] may make them unfocusable.
///
/// Kept, with [`CardPlan::focus`], although it answers `None` throughout: the
/// goldens pin its answer per card, and a card that ever wants a default has
/// one place to name it.
pub(crate) const fn keyboard_default(choices: ConsentChoices) -> Option<usize> {
    match choices {
        ConsentChoices::Grant | ConsentChoices::Approval => None,
    }
}

/// The card's bold first line.
pub(crate) const fn title_for(choices: ConsentChoices) -> &'static str {
    match choices {
        ConsentChoices::Grant => "Consent request",
        ConsentChoices::Approval => "Approval request",
    }
}

/// The primary ask, computed by the plugin and assembled here.
///
/// `"⟨agent⟩ wants: ⟨scope⟩ from ⟨datasource⟩"` is #487's sentence and stays
/// exactly that whenever a datasource is named. A requester with no datasource
/// to name — an approval is about an item, not a data source — leaves the field
/// empty and gets the sentence without its trailing clause, rather than a
/// dangling `from `.
pub(crate) fn ask_line(agent: &str, datasource: &str, scope: &str) -> String {
    if datasource.is_empty() {
        format!("{agent} wants: {scope}")
    } else {
        format!("{agent} wants: {scope} from {datasource}")
    }
}

thread_local! {
    /// The single live consent window, if any. A fresh [`request`] replaces it
    /// (the superseded one's requester falls back to the broker's own timeout).
    /// Emptied by whichever takes the card down: [`close_all`], the supersede
    /// step in [`request`], the card's own resolution (a click, `Esc`, the
    /// timeout), or its window leaving the screen any other way — so [`is_up`]
    /// answers for what is on screen.
    static CONSENT_WINDOW: RefCell<Option<gtk::Window>> = const { RefCell::new(None) };

    /// Mounted monitors keyed by `Monitor.connector()`, so [`request`] can build
    /// the prompt on niri's focused output. Re-keyed on each hot-plug via
    /// [`close_all`] + [`install`].
    static MONITORS: RefCell<BTreeMap<String, Monitor>> =
        const { RefCell::new(BTreeMap::new()) };
}

#[cfg(test)]
thread_local! {
    /// Every `(request_id, plan)` [`request`] resolved on this thread, oldest
    /// first: the [`CardPlan`] it went on to draw, recorded **after** `plan`
    /// is built, not the `choices` argument it was handed. Test builds only.
    ///
    /// `plugins::effects`' pass-through test reads it. Since #1542 item 5 the
    /// channel cannot tell the two cards apart (neither sends anything on
    /// silence, so with no output to draw on both answer nothing), and this
    /// record is what still can. Recording the plan rather than the argument
    /// is the point: a `request` that ignored its `choices` — built the card
    /// from `ConsentChoices::default()`, say, which is the four-button grant
    /// card — would record the plan it actually drew (#1601 review, MED-1).
    static REQUESTED: RefCell<Vec<(u64, CardPlan)>> = const { RefCell::new(Vec::new()) };
}

/// Drain what [`request`] has recorded on this thread (see `REQUESTED`).
#[cfg(test)]
pub(crate) fn take_requested() -> Vec<(u64, CardPlan)> {
    REQUESTED.with(RefCell::take)
}

/// Register `monitor` as a candidate output for consent prompts. Called per
/// monitor from `main.rs`'s `monitors_changed` loop. The focused-output *tracker*
/// lives in the shared [`crate::components::focused_output`] cache (#496/#440/#517),
/// so this only maintains the connector→`Monitor` map [`request`] resolves against.
pub fn install(monitor: &Monitor) {
    // No `.filter(|c| !c.is_empty())` needed here any more (#1177):
    // `Monitor::connector()` itself folds `Some("")` to `None` since #1180
    // item 6, so this `let-else` already can't see the empty string.
    let Some(connector) = monitor.connector() else {
        tracing::warn!(
            description = ?monitor.description(),
            "consent::install: monitor has no connector name; skipping"
        );
        return;
    };
    // Tail-expression `insert` + an outer `drop`, for uniformity with the other
    // three `install` sites in this sweep (#643). **The weakest one:** the
    // displaced value is a `Monitor`, whose drop is a `GdkMonitor` refcount
    // decrement — that emits nothing, so unlike `sidebar`/`frame`/`osd` there is
    // no plausible re-entrant path even in principle. Converted anyway so the
    // shape is consistent and nobody has to re-derive which of the four were
    // "the real ones"; the cost is one `drop(…)`.
    drop(MONITORS.with(|m| m.borrow_mut().insert(connector, monitor.clone())));
}

/// Whether a consent card is on screen right now.
///
/// Read by `overlays::dialog`: this surface is `Layer::Overlay` +
/// `KeyboardMode::Exclusive` and the plugin dialog is too, and within one layer
/// wlroots/niri stack by **surface creation order** — so a dialog raised after
/// this card would sit above it, eat every click through its full-surface
/// catcher and take the keyboard. A plugin holding `Consent` + `OpenPage` could
/// otherwise cover the card asking about that very plugin (#1361 review,
/// HIGH-1). The dialog refuses to raise while this answers `true`.
#[must_use]
pub fn is_up() -> bool {
    CONSENT_WINDOW.with(|w| w.borrow().is_some())
}

/// Close any live prompt and forget the mounted monitors before a hot-plug
/// rebuild — only the per-monitor map and the window are torn down (the
/// focused-output tracker is the host's), so the re-install re-keys cleanly,
/// mirroring `overlays::osd::close_all`.
pub fn close_all() {
    // Bind the taken window before acting on it: the `if let` scrutinee's
    // `RefMut` temporary stays alive for the whole then-block (Rust 2024
    // only changed when it drops relative to an `else` branch, not this),
    // so a GTK call made directly inside the `if let` would hold the borrow
    // across it (#631) — a latent reentrancy hazard if `close()` ever
    // emits synchronously.
    let taken = CONSENT_WINDOW.with(|w| w.borrow_mut().take());
    if let Some(window) = taken {
        window.close();
    }
    MONITORS.with(|m| m.borrow_mut().clear());
}

/// Raise a consent prompt on the focused output and route the human's choice back
/// to the requesting plugin over `outbound` as
/// [`HostMsg::ConsentDecision`],
/// keyed by `request_id` (#487 phase 1b). GTK-main-thread only (the effect broker
/// runs there).
///
/// `choices` picks the card — see the module docs' table. If no output is
/// mounted there is nowhere to ask, and the fallback follows the same rule the
/// timeout does ([`ConsentChoices::unanswered`]): nothing is sent, on either
/// card, and the requester's own deadline answers for it — the infobroker's
/// park timeout with a transient refusal, the agents plugin by keeping the
/// approval pending.
// One cohesive overlay-construction function (card + buttons + Esc + the
// bounded-resolve wiring); the length is the widget count, not branching — like
// `osd::build_osd_view`, splitting it would scatter the paired setup for no gain.
#[allow(clippy::too_many_lines)]
pub fn request(
    request_id: u64,
    agent: &str,
    datasource: &str,
    scope: &str,
    detail: &str,
    choices: ConsentChoices,
    outbound: mpsc::Sender<HostMsg>,
) {
    // Take any plugin dialog down FIRST (#1361 review, HIGH-1). Both surfaces
    // are `Layer::Overlay` + `KeyboardMode::Exclusive`, and within a layer
    // wlroots/niri stack by surface creation order — so a dialog already up
    // would sit above the card built below it, swallow every press through its
    // full-surface catcher and keep the keyboard. `overlays::dialog::may_raise`
    // is the other half of the rule (a dialog refuses to raise while a card is
    // up); this is the half that covers the opposite arrival order. A no-op when
    // no dialog is up.
    crate::overlays::dialog::yield_to_shell_prompt("consent card");

    // Supersede any prompt already up (rare — one knock is typically in
    // flight). Bind-then-act, same as `close_all` above (#631): a GTK call
    // inside the `if let` would otherwise hold the scrutinee's `RefMut`
    // across it.
    let superseded = CONSENT_WINDOW.with(|w| w.borrow_mut().take());
    if let Some(window) = superseded {
        window.close();
    }

    // The one place this function decides anything about the card. Every site
    // below reads `plan`; none names a decision of its own.
    let plan = plan(choices);
    #[cfg(test)]
    REQUESTED.with(|r| r.borrow_mut().push((request_id, plan)));

    let Some(monitor) = focused_monitor() else {
        // No output to prompt on — which is silence of the most literal kind,
        // so it follows the same rule the timeout does: a decision nobody
        // made is not a decision (spec §6.5, #1542 item 5), so nothing is
        // sent on either card and the requester's own deadline answers. The
        // `Some` arm is kept for a future card whose silence rule says
        // otherwise; no card's does today.
        match plan.on_silence {
            Some(decision) => {
                tracing::warn!(request_id, %agent, ?decision, "consent prompt: no monitor to show on; sending the card's silence answer");
                let _ = outbound.try_send(HostMsg::ConsentDecision {
                    request_id,
                    decision,
                });
            }
            None => {
                tracing::warn!(
                    request_id,
                    %agent,
                    "consent prompt: no monitor to show on; leaving the request unanswered"
                );
            }
        }
        return;
    };

    let window = layer_window(&monitor)
        .layer(Layer::Overlay)
        .exclusive(false)
        .keyboard_mode(KeyboardMode::Exclusive)
        .namespace("hytte-consent")
        .build();
    window.add_css_class("ts-consent");
    // Extra room so the card's drop-shadow isn't clipped by the surface edge.
    window.set_size_request(480, 300);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.add_css_class("ts-consent-root");
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let title = gtk::Label::new(Some(plan.title));
    title.add_css_class("ts-consent-title");
    title.set_xalign(0.0);
    root.append(&title);

    // The primary ask, computed by the plugin: "⟨agent⟩ wants: ⟨scope⟩ from ⟨datasource⟩".
    let ask = gtk::Label::new(Some(&ask_line(agent, datasource, scope)));
    ask.add_css_class("ts-consent-subtitle");
    ask.set_xalign(0.0);
    ask.set_wrap(true);
    root.append(&ask);

    if !detail.is_empty() {
        let detail_label = gtk::Label::new(Some(detail));
        detail_label.add_css_class("ts-consent-detail");
        detail_label.set_xalign(0.0);
        detail_label.set_wrap(true);
        root.append(&detail_label);
    }

    // ── Resolve-exactly-once machinery ────────────────────────────────────────
    //
    // A click, Esc, or the timeout all race to resolve; the first wins, closes
    // the window, and cancels the timer. `done` is the guard.
    //
    // `resolve` takes an `Option`: `Some(d)` sends `d` back to the plugin,
    // `None` tears the card down **silently**. A click is always the first;
    // `Esc` and the timeout are the second on both cards (the module docs'
    // silence rule) — and routing both through one closure is what keeps
    // "exactly once" a single guard rather than two that could both fire.
    let done: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let timeout: Rc<Cell<Option<glib::SourceId>>> = Rc::new(Cell::new(None));

    let resolve = {
        let done = done.clone();
        let timeout = timeout.clone();
        let window = window.clone();
        // Owned: the closure outlives this call (it is held by three GTK
        // handlers), so the borrowed `agent` cannot ride into it.
        let agent = agent.to_owned();
        move |decision: Option<ConsentDecision>| {
            if done.replace(true) {
                return; // already resolved by an earlier click / Esc / timeout
            }
            if let Some(id) = timeout.take() {
                id.remove();
            }
            // Route the answer back to the requesting plugin. A full/closed queue
            // (the plugin is being reaped) just drops it — the broker times out.
            if let Some(decision) = decision {
                let _ = outbound.try_send(HostMsg::ConsentDecision {
                    request_id,
                    decision,
                });
            } else {
                tracing::debug!(
                    request_id,
                    %agent,
                    "consent prompt dismissed unanswered; the requester keeps the request"
                );
            }
            // Give up the slot, or `is_up` goes on answering `true` for a card
            // nobody can see — and `overlays::dialog::may_raise` refuses every
            // sidebar plugin's page for the rest of the session, until the next
            // consent request or a hot-plug happens to take it. Only if the
            // slot still holds *this* card: a superseding `request` has already
            // taken this window out and put its own in, and releasing that one
            // would let a dialog cover a live card (#1361 review, HIGH-1).
            // Bind-then-act (#631): the borrow ends before `close` runs.
            let released = CONSENT_WINDOW.with(|w| w.borrow_mut().take_if(|live| *live == window));
            drop(released);
            window.close();
        }
    };

    // ── Buttons: whichever card `choices` named ───────────────────────────────
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    buttons.set_margin_top(6);

    let widgets: Vec<gtk::Button> = plan
        .buttons
        .iter()
        .map(|choice| {
            let btn = gtk::Button::with_label(choice.label);
            if !choice.class.is_empty() {
                btn.add_css_class(choice.class);
            }
            let resolve = resolve.clone();
            let decision = choice.decision;
            btn.connect_clicked(move |_| resolve(Some(decision)));
            buttons.append(&btn);
            btn
        })
        .collect();
    root.append(&buttons);

    window.set_child(Some(&root));

    // ── Esc → whatever "unanswered" means for this card ───────────────────────
    let key_ctrl = gtk::EventControllerKey::new();
    {
        let resolve = resolve.clone();
        key_ctrl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                resolve(plan.on_silence);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    window.add_controller(key_ctrl);

    // ── Bounded: 60 s of silence tears the card down ──────────────────────────
    {
        let resolve = resolve.clone();
        let id = glib::timeout_add_local_once(prompt_timeout(), move || {
            resolve(plan.on_silence);
        });
        timeout.set(Some(id));
    }

    // ── Leaving the screen unresolved ends the card too ───────────────────────
    //
    // A superseding `request` and `close_all` close this window without
    // resolving it. The timer used to stay armed through both and resolve the
    // card 60 s after it went up: for a grant that sent `Deny` — which the
    // infobroker *persists* — for a card nobody could still see, ahead of the
    // broker's own park timeout, whose transient deny is what
    // `CONSENT_WINDOW`'s doc promises a superseded requester. Now a card is
    // over the moment it leaves the screen, by whatever route: `done` latches
    // so nothing more is sent, the timer is disarmed, and the slot is released
    // if it is still this card's (the compositor closing the surface on its
    // own would otherwise strand it). `resolve`'s own `close` lands here after
    // it has done all three — a no-op. The `prompt` overlay's teardown idiom.
    //
    // Since #1542 item 5 a late timer would send nothing anyway (no card's
    // silence sends a decision), so for decisions this is the second of two
    // guards; for the slot and the timer it is still the only one.
    {
        let done = done.clone();
        let timeout = timeout.clone();
        window.connect_unmap(move |window| {
            done.set(true);
            if let Some(id) = timeout.take() {
                id.remove();
            }
            // Every `close` that unmaps this window releases its own borrow of
            // the slot first (#631), so this one cannot collide with it.
            let released = CONSENT_WINDOW.with(|w| w.borrow_mut().take_if(|live| live == window));
            drop(released);
        });
    }

    window.set_visible(true);
    window.present();
    // Focus explicitly nothing, on either card — `keyboard_default` answers
    // `None` for both (Annika on #1601). The `set_focus(None)` is not
    // redundant: GTK focuses the first focusable child of a freshly-presented
    // window on its own, which on either card would be `Deny`. It only clears
    // the focus; `Tab` still reaches every button. The `Some` arm is kept for
    // a card that ever names a default; none does today.
    match plan.focus.and_then(|i| widgets.get(i)) {
        Some(btn) => {
            btn.grab_focus();
        }
        // Disambiguated: `GtkWindowExt` and `RootExt` both carry `set_focus`
        // and both are in the prelude. `GtkWindowExt`'s is the one that also
        // updates the window's own focus bookkeeping.
        None => gtk::prelude::GtkWindowExt::set_focus(&window, None::<&gtk::Widget>),
    }

    CONSENT_WINDOW.with(|w| *w.borrow_mut() = Some(window));
}

/// The output an overlay lands on: the focused one when it is mounted, else the
/// **first connector in sort order**. That is the unknown-focus fallback the
/// drawer (`modal`), the dialog and the toasts already share (#1547 B3, #1565),
/// so a keybind page, a consent card and a volume OSD all land on one output.
/// The `BTreeMap` is what makes "first" mean something (a `HashMap`'s order is
/// per-process random), and taking that type keeps a hash-ordered map from
/// being passed in. `overlays::osd` shares this.
pub(crate) fn output_for<'m, V>(
    outputs: &'m BTreeMap<String, V>,
    focused: Option<&str>,
) -> Option<&'m V> {
    focused
        .and_then(|name| outputs.get(name))
        .or_else(|| outputs.first_key_value().map(|(_, v)| v))
}

/// The `Monitor` for niri's focused output, or the first mounted one as a fallback
/// (niri startup / a just-vanished output), or `None` if none are mounted.
fn focused_monitor() -> Option<Monitor> {
    let focused = focused_output::current();
    MONITORS.with(|m| output_for(&m.borrow(), focused.as_deref()).cloned())
}
/// A card as one line per button, `label|decision|class`, plus the keyboard
/// default and the silence rule — the artifact the goldens compare.
///
/// A rendering of the *table* rather than of the widgets: [`request`] builds
/// the buttons by a straight `map` over [`card`] with no per-variant branch
/// left in it, so the table is the whole of what "which card" means. (The
/// widget half wants a display server and a mounted `Monitor` to exist at all,
/// so only `gtk_tests`, under `xvfb-run`, raises it — for the slot, not the
/// card's contents.)
#[cfg(test)]
fn render_card(choices: ConsentChoices) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for choice in card(choices) {
        let _ = writeln!(
            out,
            "{}|{:?}|{}",
            choice.label, choice.decision, choice.class
        );
    }
    let _ = writeln!(
        out,
        "keyboard_default={}",
        keyboard_default(choices).map_or_else(|| "none".to_owned(), |i| i.to_string())
    );
    let _ = writeln!(out, "unanswered={:?}", choices.unanswered());
    out
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        ConsentChoices, ConsentDecision, HostMsg, ask_line, card, keyboard_default, output_for,
        plan, render_card, request,
    };
    use std::collections::BTreeMap;
    use tokio::sync::mpsc;

    /// Connectors in an order a sorted map must not echo. Eight names, so a
    /// hash-ordered map would pick `DP-1` one time in eight, not one in two.
    const SCRAMBLED: [&str; 8] = [
        "HDMI-A-2", "eDP-1", "DP-3", "HDMI-A-1", "DP-2", "DVI-D-1", "DP-1", "VGA-1",
    ];

    /// #1565: with niri's focus unknown (startup, a vanished output) the card
    /// lands on the first sorted connector, every time, like the drawer.
    ///
    /// **Falsification:** `first_key_value` → `last_key_value` in `output_for`
    /// reds this. Reverting the map to a `HashMap` does not compile:
    /// `output_for` takes a `BTreeMap`.
    #[test]
    fn the_unknown_focus_fallback_is_the_first_connector_every_time() {
        for rotation in 0..SCRAMBLED.len() {
            let mut order = SCRAMBLED.to_vec();
            order.rotate_left(rotation);
            let map: BTreeMap<String, &str> = order.iter().map(|c| ((*c).to_owned(), *c)).collect();
            assert_eq!(output_for(&map, None), Some(&"DP-1"));
            assert_eq!(
                output_for(&map, Some("DP-9")),
                Some(&"DP-1"),
                "a focused output with no mounted monitor falls back too"
            );
            assert_eq!(output_for(&map, Some("eDP-1")), Some(&"eDP-1"));
        }
        assert_eq!(output_for(&BTreeMap::<String, u8>::new(), None), None);
    }

    /// #1140 review, HIGH-1 — the reviewer's test, verbatim in substance.
    ///
    /// The no-monitor arm is the one branch of [`request`] that returns before a
    /// single GTK call, so it is reachable from a plain `#[test]` with no
    /// display, no compositor and no mounted `Monitor` — which makes it the one
    /// place the *runtime* silence rule can be pinned hermetically. With
    /// `MONITORS` empty (its state in any test thread) every call takes it.
    ///
    /// Falsification: make that arm deny unconditionally — the exact mutation
    /// the review shipped green — and both halves fail. For the approval, the
    /// hive would hear `Deny { id }`; for the grant, the infobroker would
    /// persist a standing refusal for an agent whose card was never drawn
    /// (#1542: a session with every output gone, say a closed lid).
    #[test]
    fn the_no_monitor_arm_follows_the_silence_rule() {
        let (tx, mut rx) = mpsc::channel::<HostMsg>(4);
        request(1, "a", "", "s", "d", ConsentChoices::Grant, tx.clone());
        assert!(
            rx.try_recv().is_err(),
            "a grant with no output must answer nothing: the infobroker persists a Deny (#1542)"
        );

        request(2, "a", "", "s", "d", ConsentChoices::Approval, tx);
        assert!(
            rx.try_recv().is_err(),
            "an approval with no output must answer nothing (§6.5)"
        );
    }

    /// The structural half of HIGH-1, on the `nix/lint-bind-pins.py` precedent:
    /// a source scan, because the `Esc` and 60 s-timeout call sites live inside
    /// the widget half and no hermetic test can reach them.
    ///
    /// After the [`CardPlan`](super::CardPlan) refactor, `request` decides
    /// nothing for itself — every silence path reads `plan.on_silence`. So the
    /// invariant that is actually checkable is *`request` names no
    /// `ConsentDecision` variant at all*, and each of the three mutations the
    /// review shipped green (`consent.rs:278`, `:408`, `:420`, all of the form
    /// "resolve `Some(ConsentDecision::Deny)` here instead") reintroduces one.
    ///
    /// `HostMsg::ConsentDecision { … }` is a *struct variant of another enum*
    /// and contains no `ConsentDecision::`, so the needle is unambiguous.
    ///
    /// Its limit, stated rather than papered over: a mutation that reaches the
    /// same wrong outcome without naming a variant (say, hardcoding
    /// `ConsentChoices::Grant` into the `plan(…)` call) is invisible here.
    /// `the_no_monitor_arm_follows_the_silence_rule` used to catch that one,
    /// while a grant card's silence still sent `Deny`; since #1542 item 5
    /// neither card's does, so it is `plugins::effects`'
    /// `the_broker_passes_the_effects_own_choice_set_through` that catches
    /// it now, by reading the [`CardPlan`](super::CardPlan) `request` actually
    /// resolved from `REQUESTED` (#1601 review, MED-1).
    #[test]
    fn request_never_names_a_decision_of_its_own() {
        let body = request_fn_body();
        assert!(
            !body.contains("ConsentDecision::"),
            "`request` must route every decision through `plan`, but its body names one directly:\n{body}"
        );
        // …and the scan is only worth anything if it is actually looking at the
        // function. Mutation-test the scanner itself: the body must contain the
        // three reads it is asserting *about*.
        assert_eq!(
            body.matches("plan.on_silence").count(),
            3,
            "the no-monitor arm, `Esc` and the timeout each read the plan; found:\n{body}"
        );
    }

    /// `request`'s body, brace-matched out of this file's own source.
    ///
    /// Brace matching rather than a regex, for `lint-bind-pins.py`'s reason:
    /// the body contains closures, nested blocks and `match` arms, none of
    /// which a line-oriented pattern survives.
    fn request_fn_body() -> String {
        let src = include_str!("consent.rs");
        let start = src
            .find("pub fn request(")
            .expect("this file defines `pub fn request`");
        let open = start + src[start..].find('{').expect("`request` has a body") + 1;
        let mut depth = 1usize;
        for (i, ch) in src[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return src[open..open + i].to_owned();
                    }
                }
                _ => {}
            }
        }
        panic!("`request`'s body is unbalanced");
    }

    /// The plan is the single resolution point, so it must agree with the four
    /// accessors it is built from — otherwise the golden pins a table the
    /// widgets no longer read.
    #[test]
    fn the_plan_is_exactly_the_tables_it_resolves() {
        for choices in [ConsentChoices::Grant, ConsentChoices::Approval] {
            let p = plan(choices);
            assert_eq!(p.buttons, card(choices), "{choices:?}");
            assert_eq!(p.focus, keyboard_default(choices), "{choices:?}");
            assert_eq!(p.on_silence, choices.unanswered(), "{choices:?}");
        }
    }

    /// #487's card, pinned literally. #947 P3 made the buttons table-driven and
    /// added a second card; this is the assertion that the first one's buttons
    /// did not move by so much as a label, an order, a style class or a
    /// decision.
    ///
    /// The last two lines are where it now differs from #487, and both are
    /// deliberate: `unanswered=None` since #1542 item 5 (an unanswered grant
    /// card used to send `Some(Deny)`, which the infobroker persisted as a
    /// standing refusal), and `keyboard_default=none` since Annika's answer on
    /// #1601, 2026-12-16 (it used to be `3`, `Always`, so a stray `Return`
    /// granted an agent permanent access).
    ///
    /// Falsification: swap two labels, drop `destructive-action`, or re-order
    /// the table, and this goes red with a diff naming the row; give the grant
    /// card its `Some(Deny)` silence rule back and the last line does; give it
    /// `Always` as its keyboard default back and the line above it does.
    #[test]
    fn golden_card_grant_keeps_487s_buttons() {
        assert_eq!(
            render_card(ConsentChoices::Grant),
            "\
Deny|Deny|destructive-action
Allow once|AllowOnce|
This session|AllowSession|
Always|AllowAlways|suggested-action
keyboard_default=none
unanswered=None
"
        );
    }

    /// The #947 P3 card. Two buttons, `Approve` last and suggested, no keyboard
    /// default, and — the load-bearing line — **no** decision on silence.
    ///
    /// Falsification: give `ConsentChoices::Approval` a
    /// `Some(ConsentDecision::Deny)` silence rule (the "just deny it like the
    /// other card" regression) and the last line goes red; label it "Allow"
    /// and the second row does.
    #[test]
    fn golden_card_approval_is_two_buttons_and_answers_nothing_on_silence() {
        assert_eq!(
            render_card(ConsentChoices::Approval),
            "\
Deny|Deny|destructive-action
Approve|AllowOnce|suggested-action
keyboard_default=none
unanswered=None
"
        );
    }

    /// Every affirmative on either card is an `Allow*`, and every card offers
    /// exactly one `Deny` — the property a requester's decision mapping rests
    /// on (spec §6.5 maps *any* `Allow*` to one approve).
    #[test]
    fn every_card_has_exactly_one_deny_and_the_rest_are_allows() {
        for choices in [ConsentChoices::Grant, ConsentChoices::Approval] {
            let denies = card(choices)
                .iter()
                .filter(|c| c.decision == ConsentDecision::Deny)
                .count();
            assert_eq!(denies, 1, "{choices:?}");
            assert!(
                card(choices).len() >= 2,
                "{choices:?} must offer a yes and a no"
            );
        }
    }

    /// Neither card's silence rule may be routed around from the keyboard, so
    /// no button on either holds the default focus (Annika on #1601,
    /// 2026-12-16): a stray `Return` must answer nothing. The widget half is
    /// pinned under a display by `gtk_tests`'
    /// `no_card_opens_focused_and_tab_reaches_its_buttons`.
    ///
    /// Falsification: give the grant card `Always` (`Some(GRANT_CARD.len() -
    /// 1)`) back as its default and this reds on the grant row.
    #[test]
    fn no_card_focuses_a_button() {
        for choices in [ConsentChoices::Grant, ConsentChoices::Approval] {
            assert_eq!(keyboard_default(choices), None, "{choices:?}");
            assert_eq!(plan(choices).focus, None, "{choices:?}");
        }
    }

    /// #487's sentence, unchanged whenever a datasource is named.
    #[test]
    fn the_ask_line_keeps_487s_sentence() {
        assert_eq!(
            ask_line("claude", "departures", "next"),
            "claude wants: next from departures"
        );
    }

    /// A requester with no datasource to name gets the sentence without a
    /// dangling `from ` — the approval case, where the ask is about an item.
    #[test]
    fn an_empty_datasource_drops_the_trailing_clause() {
        assert_eq!(
            ask_line("trollshell-choom", "", "merge a reviewed config PR"),
            "trollshell-choom wants: merge a reviewed config PR"
        );
    }
}

/// The real [`request`], end to end, under a display server: a card resolved
/// by a click, `Esc` or its timer must give up [`CONSENT_WINDOW`], or [`is_up`]
/// answers `true` for the rest of the session and `overlays::dialog::may_raise`
/// refuses every sidebar plugin's page.
///
/// `layer_window` builds under `xvfb-run` (X11 has no layer shell, so the
/// surface is an ordinary toplevel; `overlays::notifications`' tests rely on the
/// same), and the `Monitor` comes from a one-shot `App::run`, as there. The
/// timer is the real one, shortened through [`TIMEOUT`]: a superseded card's
/// late resolution can only be reached through it, because closing a window
/// disposes its buttons and controllers along with their handlers.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) mod gtk_tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;

    use super::{CONSENT_WINDOW, MONITORS, close_all, is_up, request};
    use crate::overlays::{dialog, prompt};
    use hytte::gtk::glib::translate::IntoGlib;
    use hytte::gtk::{self, gdk, glib, prelude::*};
    use hytte::prelude::*;
    use hytte_plugin_proto::{ConsentChoices, ConsentDecision, HostMsg};
    use tokio::sync::mpsc;

    thread_local! {
        static TEST_MONITOR: RefCell<Option<Monitor>> = const { RefCell::new(None) };

        /// When `Some`, the timeout the next [`request`] arms instead of the
        /// 60 s one (`super::prompt_timeout`). Reset by [`Mounted`]'s drop.
        pub(super) static TIMEOUT: Cell<Option<Duration>> = const { Cell::new(None) };
    }

    /// A card timeout short enough to wait out in a test.
    const SHORT: Duration = Duration::from_millis(20);

    /// Run the main loop for `span` — long enough for every [`SHORT`] timer
    /// armed before the call to have fired, since glib dispatches expired
    /// timers in deadline order.
    fn run_for(span: Duration) {
        let elapsed = Rc::new(Cell::new(false));
        let flag = elapsed.clone();
        glib::timeout_add_local_once(span, move || flag.set(true));
        let ctx = glib::MainContext::default();
        while !elapsed.get() {
            ctx.iteration(true);
        }
    }

    /// A real `Monitor`, captured once from a one-shot `App::run` and cached —
    /// `overlays::notifications`' `test_monitor`, for the same reasons (every
    /// `#[gtk::test]` in a binary shares one thread, and `App::run` has
    /// process-global side effects worth paying once). `pub(crate)` so
    /// `overlays::prompt`'s tests take the same one rather than a sixth copy.
    pub(crate) fn test_monitor() -> Monitor {
        if let Some(monitor) = TEST_MONITOR.with(|cell| cell.borrow().clone()) {
            return monitor;
        }
        App::new(&crate::test_support::app_id(
            "mov.vibec0re.trollshell.test.shell-prompt-slots",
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

    /// Mounts the test monitor for [`request`] and tears every card and the
    /// map down on drop — failing assertion included, so no other
    /// `#[gtk::test]` on this shared thread inherits a mounted output (the
    /// no-monitor test in `tests` relies on an empty map, though on its own
    /// thread).
    ///
    /// Seeds `MONITORS` directly rather than through `install`, which skips a
    /// monitor with no connector name — what an X11 output may well report.
    struct Mounted;

    impl Mounted {
        fn new() -> Self {
            let monitor = test_monitor();
            MONITORS.with(|m| m.borrow_mut().insert("TEST-1".to_owned(), monitor));
            Self
        }
    }

    impl Drop for Mounted {
        fn drop(&mut self) {
            close_all();
            TIMEOUT.set(None);
        }
    }

    fn raise(
        request_id: u64,
        choices: ConsentChoices,
        outbound: &mpsc::Sender<HostMsg>,
    ) -> gtk::Window {
        request(
            request_id,
            "claude",
            "departures",
            "next",
            "",
            choices,
            outbound.clone(),
        );
        CONSENT_WINDOW
            .with(|w| w.borrow().clone())
            .expect("request must have put its card in the slot")
    }

    /// The card's button labelled `label`.
    fn button(window: &gtk::Window, label: &str) -> gtk::Button {
        let mut stack: Vec<gtk::Widget> = vec![window.clone().upcast()];
        while let Some(w) = stack.pop() {
            if let Some(btn) = w.downcast_ref::<gtk::Button>()
                && btn.label().as_deref() == Some(label)
            {
                return btn.clone();
            }
            let mut child = w.first_child();
            while let Some(c) = child {
                child = c.next_sibling();
                stack.push(c);
            }
        }
        panic!("no {label:?} button on the card");
    }

    /// Press `key` on the card, through its own key controller. Answers what
    /// the controller did with it: `true` if it stopped the key, `false` if it
    /// let it on to the window's own bindings.
    fn press(window: &gtk::Window, key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
        let controller = window
            .observe_controllers()
            .into_iter()
            .filter_map(Result::ok)
            .find_map(|c| c.downcast::<gtk::EventControllerKey>().ok())
            .expect("the card has a key controller");
        controller.emit_by_name::<bool>("key-pressed", &[&key.into_glib(), &0u32, &modifiers])
    }

    /// Press `Esc` on the card, through its own key controller.
    fn escape(window: &gtk::Window) {
        assert!(
            press(window, gdk::Key::Escape, gdk::ModifierType::empty()),
            "the card's controller stops `Esc`"
        );
    }

    /// The window's focus widget, as `gtk_window_get_focus` reports it.
    /// Disambiguated: `GtkWindowExt` and `RootExt` both carry `focus`.
    fn focus_of(window: &gtk::Window) -> Option<gtk::Widget> {
        gtk::prelude::GtkWindowExt::focus(window)
    }

    /// The label of the button holding `window`'s focus — `None` when the
    /// focus is on nothing or on something that is not a button.
    fn focused_button(window: &gtk::Window) -> Option<String> {
        focus_of(window)?
            .downcast::<gtk::Button>()
            .ok()?
            .label()
            .map(Into::into)
    }

    fn a_dialog_may_raise() -> bool {
        dialog::may_raise(is_up(), prompt::is_up())
    }

    /// **The reported bug.** Falsified by deleting `resolve`'s slot release:
    /// `is_up()` stays `true` after the click and every assertion after the
    /// first reds.
    #[gtk::test]
    fn a_clicked_card_releases_its_slot() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);
        let window = raise(1, ConsentChoices::Grant, &tx);
        assert!(is_up());
        assert!(
            !a_dialog_may_raise(),
            "sanity: a live card refuses a dialog"
        );

        button(&window, "Allow once").emit_clicked();

        assert!(!is_up(), "an answered card must give up the slot");
        assert!(
            a_dialog_may_raise(),
            "a plugin dialog must be raisable once the card is answered"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(HostMsg::ConsentDecision {
                request_id: 1,
                decision: ConsentDecision::AllowOnce,
            })
        ));
    }

    /// The timer's resolution releases the slot too — the commonest way a
    /// card ends, since an unanswered card is the expected case — and, for a
    /// grant card, sends nothing (#1542 item 5): the infobroker would persist
    /// a `Deny` as a standing refusal, so 60 s with nobody at the screen must
    /// leave the requester to its own park deadline and its transient answer.
    ///
    /// Falsification: give `ConsentChoices::Grant` its `Some(Deny)` silence
    /// rule back and the last assertion reds with the timer's `Deny`.
    #[gtk::test]
    fn a_timed_out_card_releases_its_slot_and_sends_nothing() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);
        TIMEOUT.set(Some(SHORT));
        let _card = raise(1, ConsentChoices::Grant, &tx);
        assert!(is_up());

        run_for(SHORT * 10);

        assert!(!is_up(), "a timed-out card must give up the slot");
        assert!(a_dialog_may_raise());
        let sent = rx.try_recv();
        assert!(
            sent.is_err(),
            "a timed-out grant card must send nothing (#1542), got {sent:?}"
        );
    }

    /// `Esc` — the same `resolve(plan.on_silence)` call the timer makes —
    /// releases the slot on both cards and sends nothing on either: an `Esc`
    /// is a dismissal, not a refusal (#1542 item 5 for the grant card, §6.5
    /// for the approval card).
    ///
    /// Falsification: give `ConsentChoices::Grant` its `Some(Deny)` silence
    /// rule back and the first card's assertion reds.
    #[gtk::test]
    fn an_unanswered_card_releases_its_slot() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);

        let grant = raise(1, ConsentChoices::Grant, &tx);
        escape(&grant);
        assert!(!is_up());
        assert!(a_dialog_may_raise());
        let sent = rx.try_recv();
        assert!(
            sent.is_err(),
            "an Esc on a grant card must send nothing (#1542), got {sent:?}"
        );

        let approval = raise(2, ConsentChoices::Approval, &tx);
        escape(&approval);
        assert!(!is_up());
        assert!(a_dialog_may_raise());
        assert!(
            rx.try_recv().is_err(),
            "an unanswered approval sends nothing"
        );
    }

    /// The control for the two tests above: with silence sending nothing, a
    /// click on **Deny** is the one way a grant card refuses, and it still
    /// does — the decision the infobroker persists as a standing no.
    ///
    /// Falsification: the over-correction — have `resolve` drop every `Deny`,
    /// so that no card can ever refuse — and this reds (nothing arrives).
    #[gtk::test]
    fn a_deny_click_still_denies() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);
        let card = raise(1, ConsentChoices::Grant, &tx);

        button(&card, "Deny").emit_clicked();

        assert!(!is_up());
        assert!(matches!(
            rx.try_recv(),
            Ok(HostMsg::ConsentDecision {
                request_id: 1,
                decision: ConsentDecision::Deny,
            })
        ));
    }

    /// A superseded card is over when the newer one replaces it: its timer
    /// must neither send a late decision for the old request — a grant's
    /// `Deny`, which the infobroker persists, for a card nobody could still
    /// see — nor release the slot the replacement now holds, or a dialog could
    /// be raised over a live card (#1361 review, HIGH-1).
    ///
    /// Two guards hold the first half since #1542 item 5: the `connect_unmap`
    /// teardown disarms the timer, and the grant card's silence rule sends
    /// nothing even if it fires. So this goes red only when **both** regress —
    /// delete the teardown *and* give `ConsentChoices::Grant` its `Some(Deny)`
    /// back, and the late `Deny` arrives; either mutation alone stays green.
    #[gtk::test]
    fn a_superseded_card_sends_nothing_and_keeps_the_live_cards_slot() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);
        TIMEOUT.set(Some(SHORT));
        let first = raise(1, ConsentChoices::Grant, &tx);
        TIMEOUT.set(None); // the replacement keeps the real 60 s
        let second = raise(2, ConsentChoices::Grant, &tx);
        assert_ne!(first, second);

        run_for(SHORT * 10);

        assert!(
            rx.try_recv().is_err(),
            "a superseded card's timer must not send a late decision"
        );
        assert!(is_up(), "the live card's slot must survive the old one");
        assert_eq!(CONSENT_WINDOW.with(|w| w.borrow().clone()), Some(second));
        assert!(!a_dialog_may_raise());
    }

    /// A hot-plug's `close_all` ends the card the same way: nothing sent
    /// later, nothing left in the slot.
    #[gtk::test]
    fn a_hot_plug_ends_the_card_without_a_decision() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);
        TIMEOUT.set(Some(SHORT));
        let _card = raise(1, ConsentChoices::Grant, &tx);

        close_all();
        run_for(SHORT * 10);

        assert!(!is_up());
        assert!(
            rx.try_recv().is_err(),
            "the hot-plug must not send a late Deny"
        );
    }

    /// A card whose window is closed out from under it — by the compositor, or
    /// anything but this module — releases the slot then and there, rather
    /// than 60 s later or never.
    ///
    /// Falsified by deleting the `take_if` in the `connect_unmap` teardown.
    #[gtk::test]
    fn a_card_closed_out_from_under_it_releases_its_slot() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);
        TIMEOUT.set(Some(SHORT));
        let card = raise(1, ConsentChoices::Grant, &tx);

        card.close();

        assert!(!is_up(), "the slot must not outlive the window");
        assert!(a_dialog_may_raise());
        run_for(SHORT * 10);
        assert!(
            rx.try_recv().is_err(),
            "nothing is decided for a card nobody saw out"
        );
    }

    /// Annika's answer on #1601 (2026-12-16), both halves, on both cards.
    /// "None, so you have to click": a card opens with **no** focus widget, so
    /// a stray `Return` or `Space` has nothing to activate. "I'd prefer to tab
    /// to the button": the buttons stay focusable, and GTK's own `Tab`
    /// binding lands on one.
    ///
    /// `Tab` is driven the way GTK drives it: `GtkWindow` binds `Tab` and
    /// `Shift+Tab` to its `move-focus` keybinding signal, emitted here with
    /// the direction each key carries. That the card's own key controller lets
    /// both keys through to those bindings — it stops `Esc` and nothing else
    /// — is the other half, asserted through the controller itself. Each
    /// direction starts from a freshly raised card, which is the state a
    /// keyboard user meets.
    ///
    /// Measured under `xvfb-run`, from nothing focused: `Tab` lands on the
    /// leftmost button, `Deny`, on both cards; `Shift+Tab` on the rightmost,
    /// the card's affirmative end (`Always` on the grant card, `Approve` on
    /// the approval card).
    ///
    /// Falsification: give the grant card `Always` back as its keyboard
    /// default and the grant card's first assertion reds with `"Always"`;
    /// delete the `set_focus(None)` arm in `request` and GTK's own initial
    /// focus leaves `Deny` focused on both cards; make the buttons
    /// `set_focusable(false)` and the `Tab` half reds; have the key controller
    /// stop every key rather than only `Esc` and the controller half does.
    #[gtk::test]
    fn no_card_opens_focused_and_tab_reaches_its_buttons() {
        let _mounted = Mounted::new();
        let (tx, mut rx) = mpsc::channel(4);
        let mut id = 0;
        for (choices, forward, backward) in [
            (ConsentChoices::Grant, "Deny", "Always"),
            (ConsentChoices::Approval, "Deny", "Approve"),
        ] {
            for (direction, lands_on) in [
                (gtk::DirectionType::TabForward, forward),
                (gtk::DirectionType::TabBackward, backward),
            ] {
                id += 1;
                let card = raise(id, choices, &tx);
                run_for(SHORT * 10);

                assert!(
                    focus_of(&card).is_none(),
                    "{choices:?}: the card must open with nothing focused, found {:?} (button {:?})",
                    focus_of(&card).map(|w| w.type_().name()),
                    focused_button(&card),
                );

                for (key, modifiers) in [
                    (gdk::Key::Tab, gdk::ModifierType::empty()),
                    (gdk::Key::ISO_Left_Tab, gdk::ModifierType::SHIFT_MASK),
                ] {
                    assert!(
                        !press(&card, key, modifiers),
                        "{choices:?}: the card's controller must let {:?} through to the window's bindings",
                        key.name(),
                    );
                }
                assert!(is_up(), "{choices:?}: a Tab press must not end the card");

                card.emit_move_focus(direction);
                run_for(SHORT * 10);
                assert_eq!(
                    focused_button(&card).as_deref(),
                    Some(lands_on),
                    "{choices:?}: {direction:?} from nothing focused must land on a button"
                );

                escape(&card);
                assert!(!is_up(), "{choices:?}: Esc gives the slot back");
            }
        }
        let sent = rx.try_recv();
        assert!(
            sent.is_err(),
            "focus moves and an Esc decide nothing, got {sent:?}"
        );
    }
}

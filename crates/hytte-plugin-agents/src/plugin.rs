//! The Elm Architecture core: manifest / init / sources / update / view.
//!
//! No transport surface at all — which is what keeps every method here
//! unit-testable without a socket or a host. The transport is
//! [`hytte_plugin::run`]; the plugin's own I/O is [`crate::poll::poll_task`].

use std::collections::BTreeMap;

use hytte_plugin::proto::{
    Capability, Effect, EventKind, Manifest, Mount, Node, Page, StateKey,
};
use hytte_plugin::tokio_stream::wrappers::UnboundedReceiverStream;
use hytte_plugin::{CmdReceiver, CmdSender, Input, MsgStream, Plugin, View};
use tokio::sync::mpsc;

use crate::config::AgentsConfig;
use crate::hive::wire::{Approval, ApprovalKind, Request, Scope};
use crate::hive::{AgentStatusRow, HiveError};
use crate::model::{
    Agent, AgentName, ExpandedGroups, Hive, Status, agent_url, single_line,
};
use crate::poll::{Cmd, Msg, poll_task};
use crate::view::{self, PanelContext, ids};
use crate::window;

/// Re-exported at the path it was `pub` at since #1141's review (M4), with
/// [`detail_line`]; it lives in [`crate::model`] now, beside
/// [`single_line`], so `wire.rs` can bound an unknown approval kind with it.
pub use crate::model::clamp;

/// Stable plugin id — the host's mount-slot ownership key, the audit-log
/// subject, and the `programs.trollshell.plugins.<id>` config key.
///
/// **One const, on purpose** (open question 2 on #947 is still open: `agents`,
/// `hive` or `choom`). The crate name, the binary name and the unit name are
/// nix- and cargo-side and cannot be a Rust const, but nothing in the Rust
/// tree spells this id twice.
pub const PLUGIN_ID: &str = "agents";

/// How much of an approval's free-text description reaches the prompt's detail
/// line.
///
/// The manager wrote it, so it is neither trusted to be short nor wrong to
/// show: the consent card is a 480 px surface with a wrapping label, and an
/// unbounded description would push the buttons off it. Same reason the drawer
/// bounds every free-text value it renders (#963's review).
///
/// `pub` since #1141's review (M4): the companion window renders the same
/// free text on the same class of surface and had copied the constant.
pub const DETAIL_CHARS: usize = 240;

/// How much of the card's detail line the request timestamp may take.
///
/// RFC 3339 UTC is ~20-30 characters; the mirror keeps this field an unparsed
/// string on purpose (see `AgentStatusRow::status_set_at`), so the cap is what
/// stops an unparseable one from being unbounded too.
///
/// `pub` for the same reason as [`DETAIL_CHARS`].
pub const REQUESTED_AT_CHARS: usize = 40;

/// What a surface **showed** about the approval it asks about — the identity a
/// decision is bound to.
///
/// The hive's queue id alone is not that identity. It is what `Approve` and
/// `Deny` name, but a hive whose store was reset or restored can hand the same
/// id to a different request, and an answer bound to the bare id would then
/// spend the operator's authority on an approval the surface never showed. So
/// a decision is sent only while the row queued under that id still carries
/// all of the wire values it was rendered from.
///
/// These are the **wire** values, not the rendered strings: the headline's
/// label comes from `agents.toml` and the text is bounded before it is drawn,
/// and neither is a property of the request. `commit_ref` and `fetched_sha`
/// would pin it tighter still, but the mirror does not carry them (`wire.rs`'s
/// rule 2), and the card does not show them.
///
/// Only the companion window uses it now (the sidebar plugin has no approval
/// flow), so it stays `pub` with [`Shown::of`], [`Shown::is`] and
/// [`Shown::kind`]. The fields stay private - a `Shown` is only ever read off
/// a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// [`Approval::agent`] — the headline.
    agent: String,
    /// [`Approval::kind`] — the "wants:" clause.
    kind: ApprovalKind,
    /// [`Approval::requested_at`] — the detail line's stamp.
    requested_at: String,
    /// [`Approval::description`] — the detail line's sentence.
    description: Option<String>,
}

impl Shown {
    /// Record what a surface rendered from `approval` shows about it.
    #[must_use]
    pub fn of(approval: &Approval) -> Self {
        Self {
            agent: approval.agent.clone(),
            kind: approval.kind.clone(),
            requested_at: approval.requested_at.clone(),
            description: approval.description.clone(),
        }
    }

    /// Whether `row` is still the request this card showed.
    #[must_use]
    pub fn is(&self, row: &Approval) -> bool {
        self.agent == row.agent
            && self.kind == row.kind
            && self.requested_at == row.requested_at
            && self.description == row.description
    }

    /// The kind the card showed — what a "not sent" message names the request
    /// by once the queue it came from can no longer be read.
    #[must_use]
    pub fn kind(&self) -> &ApprovalKind {
        &self.kind
    }
}

/// The two edge-triggered flags §8's `Effect::Notify` watches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Alarms {
    failed: bool,
    needs_login: bool,
}

impl Alarms {
    fn of(row: &AgentStatusRow) -> Self {
        Self {
            failed: row.failed,
            needs_login: row.needs_login,
        }
    }
}

/// The plugin's whole state. Rebuilt on every (re)connect and re-derived from
/// the next poll — the design's per-session stance.
pub struct Agents {
    /// What the hive is doing.
    pub hive: Hive,
    /// The loaded `agents.toml`.
    pub cfg: AgentsConfig,
    /// The agent whose detail the panel shows, if any.
    pub selected: Option<AgentName>,
    /// Latest unix seconds off the host's clock subscription.
    pub now_unix: i64,
    /// When the last poll answered, in the clock's own unix seconds.
    pub last_poll_unix: Option<i64>,
    /// Which project groups the operator has explicitly opened or collapsed.
    /// Absent means the default (open unless the group is all-stopped).
    pub expanded: ExpandedGroups,
    /// The previous poll's alarm flags, per agent — the **edge** detector §8
    /// requires ("a hive with one wedged agent must not toast every 5 s").
    prev_alarms: BTreeMap<String, Alarms>,
    /// The next correlation token for a reply-bearing effect (#1060).
    ///
    /// **One counter, not one per effect kind**, which is the allocation
    /// contract `Input::EffectResult`'s own docs state: `RunCommand`,
    /// and `OpenUri` share a single id space, so per-kind counters would
    /// collide the moment two effects were in flight at once.
    next_effect_id: u64,
    /// The command lane to [`poll_task`].
    cmd_tx: CmdSender<Cmd>,
    /// Whether the companion window (#950) can be launched — resolved once,
    /// see [`window::Probe`].
    window: window::Probe,
    /// [`Agents::window`]'s answer, snapshotted for the **render** (#1306).
    ///
    /// [`Plugin::view`] takes `&self` and [`window::Probe::available`] needs
    /// `&mut` (it resolves on first use and warns once), so a node whose
    /// existence depends on the probe cannot ask it at render time.
    /// [`Agents::fold_status`] refreshes it instead, and is the **one** place
    /// that writes it — a card with a roster on it has always been folded
    /// first, so there is no render this misses, and one writer is what keeps
    /// the production path falsifiable (the #1390 review found a second, test-
    /// only writer in [`Agents::set_window_probe`] hiding the deletion of this
    /// one).
    ///
    /// It starts `false` — "no button until something has been resolved" — and
    /// that costs nothing on screen: the only node it gates also needs a
    /// running agent, which needs a poll to have happened at all.
    window_available: bool,
}

impl Agents {
    /// Build a model with an explicit command sender — the shape
    /// [`hytte_plugin::cmd_channel`] documents for unit tests.
    #[must_use]
    pub fn with_cmds(cmd_tx: CmdSender<Cmd>) -> Self {
        Self {
            hive: Hive::Connecting,
            cfg: AgentsConfig::default(),
            selected: None,
            expanded: ExpandedGroups::new(),
            now_unix: 0,
            last_poll_unix: None,
            prev_alarms: BTreeMap::new(),
            next_effect_id: 0,
            cmd_tx,
            window: window::Probe::path(),
            window_available: false,
        }
    }

    /// Pin whether the companion window is installed, instead of resolving it
    /// against this process's `PATH` (#950).
    ///
    /// The **test seam**, and the reason it exists rather than each test
    /// inheriting the machine: which of the two routes a click takes is now a
    /// property of the desktop, so a test that does not say which desktop it
    /// describes would pass or fail depending on whether the reviewer happens
    /// to have the window installed.
    ///
    /// It deliberately does **not** refresh the render's `window_available`
    /// snapshot (see that field). It did until the #1390 review, and that
    /// second write was what made the *production* one unfalsifiable: this
    /// function has no caller outside `tests/`, so every test reached the
    /// button through the injected path and deleting
    /// `fold_status`'s refresh — the only write a live session ever
    /// performs — left the whole suite green while the button could never
    /// appear on a real desktop. With this line gone a test pins the probe and
    /// then *polls*, which is the sequence a session actually runs.
    pub fn set_window_probe(&mut self, probe: window::Probe) {
        self.window = probe;
    }

    /// Take the next correlation token. See [`Agents::next_effect_id`].
    ///
    /// `wrapping_add` rather than `+= 1`: the counter is a *token*, not a
    /// count, so the only thing that matters is that two effects in flight at
    /// once cannot share a value — and an overflow panic in a release build
    /// over a click counter would be a worse outcome than the wrap nobody will
    /// reach (2^64 clicks).
    fn take_effect_id(&mut self) -> u64 {
        let id = self.next_effect_id;
        self.next_effect_id = self.next_effect_id.wrapping_add(1);
        id
    }

    /// Whether the group headed `project` currently draws expanded — the
    /// operator's explicit choice if there is one, else the default (open
    /// unless every agent in it is stopped).
    fn group_is_open(&self, project: &str) -> bool {
        if let Some(explicit) = self.expanded.get(project) {
            return *explicit;
        }
        crate::model::group(self.hive.agents(), &self.cfg)
            .iter()
            .find(|g| g.header() == project)
            .is_none_or(|g| g.agents.iter().any(|a| a.status() != Status::Stopped))
    }

    /// The panel's non-model inputs.
    ///
    /// This is where [`Node::Scrolled`]'s
    /// negotiation is resolved, once, for the whole view: the variant is
    /// vocabulary-gated (#966), so a host that never advertised it gets `0` —
    /// the pre-#969 unbounded panel — and everything downstream just reads a
    /// number. `view.rs` then builds the node unnegotiated, which is both
    /// correct (the branch already happened) and testable (the SDK's own
    /// `build()` consults a process-global no test can set).
    fn panel_ctx(&self) -> PanelContext<'_> {
        PanelContext {
            now_unix: self.now_unix,
            last_poll_unix: self.last_poll_unix,
            swarm: self.cfg.swarm.as_deref(),
            viewport_px: if hytte_plugin::nodes::host_speaks_scrolled() {
                view::PANEL_VIEWPORT_PX
            } else {
                0
            },
        }
    }

    /// Fold one poll answer, returning the toasts its **edges** earned.
    fn fold_status(&mut self, result: Result<Vec<AgentStatusRow>, HiveError>) -> Vec<Effect> {
        // #1306: the render's copy of the probe's answer. Cheap after the
        // first call (the probe caches), and this is the `&mut self` path that
        // always precedes a card with a roster on it.
        self.window_available = self.window_usable();
        match result {
            Err(HiveError::Version(mismatch)) => {
                self.hive = Hive::Incompatible(mismatch);
                Vec::new()
            }
            // A hive that answered — with `ok: false`, or with a line this
            // build cannot parse — is up, and saying so as "unreachable"
            // sends the operator to `systemctl` for a problem that is not
            // there.
            Err(e @ (HiveError::Refused { .. } | HiveError::Protocol { .. })) => {
                self.hive = Hive::Error {
                    reason: e.to_string(),
                };
                Vec::new()
            }
            Err(e) => {
                self.hive = Hive::Unreachable {
                    reason: e.to_string(),
                };
                Vec::new()
            }
            Ok(rows) => {
                let mut effects = Vec::new();
                let mut agents = Vec::with_capacity(rows.len());
                let mut alarms = BTreeMap::new();
                for row in rows {
                    // §11 rule two: a name that fails the whitelist never
                    // reaches a node id or a request frame. Dropping the row is
                    // the safe direction — the hive's own `Ident` is stricter
                    // than this whitelist, so a rejection means something is
                    // wrong upstream, not that a legitimate agent is hidden.
                    let Some(name) = AgentName::parse(&row.name) else {
                        tracing::warn!(name = %row.name, "agent name failed the whitelist; row dropped");
                        continue;
                    };
                    let now = Alarms::of(&row);
                    // Edge, never level: a first sighting is not a transition.
                    // A plugin restart therefore stays quiet about an already
                    // wedged agent — the row says so, and toasting the whole
                    // roster on every reconnect would be the louder bug.
                    if let Some(prev) = self.prev_alarms.get(row.name.as_str()) {
                        let label = self.cfg.label_for(&row.name).to_owned();
                        if !prev.failed && now.failed {
                            effects.push(Effect::Notify {
                                summary: format!("{label} failed"),
                                body:
                                    "the agent's container unit gave up after its bounded restarts"
                                        .to_owned(),
                            });
                        }
                        if !prev.needs_login && now.needs_login {
                            effects.push(Effect::Notify {
                                summary: format!("{label} needs login"),
                                body: "the agent has no live claude session and is parked on the re-auth flow".to_owned(),
                            });
                        }
                    }
                    alarms.insert(row.name.clone(), now);
                    agents.push(Agent {
                        name,
                        row,
                        // The optimistic flip lasts exactly until the next poll
                        // answers, whatever it says (spec §6.3, "reconciled by
                        // the next poll"). Keeping it any longer would let a
                        // refused write leave a lie on screen forever.
                        pending_paused: None,
                    });
                }
                self.prev_alarms = alarms;
                if self.now_unix > 0 {
                    self.last_poll_unix = Some(self.now_unix);
                }
                self.hive = Hive::Up { agents };
                // A selection whose agent vanished falls back to the overview.
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|n| self.hive.agent(n).is_none())
                {
                    self.selected = None;
                }
                effects
            }
        }
    }

    /// The pause toggle: flip optimistically, then ask the hive.
    fn toggle_pause(&mut self, name: &AgentName) {
        let Some(agent) = self.hive.agent(name) else {
            return;
        };
        let want = !agent.paused();
        let req = Request::SetPaused {
            name: name.as_str().to_owned(),
            paused: want,
        };
        if let Some(agent) = self.hive.agent_mut(name) {
            agent.pending_paused = Some(want);
        }
        let _ = self.cmd_tx.send(Cmd::Send(req));
    }

    /// How a refused frame reads in a toast: the verb plus the agent's
    /// **display label**, so it matches the row the operator just clicked.
    ///
    /// Phrased here rather than in the poll task for the same reason the
    /// alarm toasts are: `update` is where this plugin's human-facing strings
    /// live, and it is the only place that holds the config the labels come
    /// from.
    fn describe(&self, request: &Request) -> String {
        match request {
            Request::SetPaused { name, paused } => {
                let verb = if *paused { "pause" } else { "resume" };
                format!("{verb} {}", self.cfg.label_for(name))
            }
            Request::Start { scope } => {
                format!("start {}", self.scope_label(scope))
            }
            Request::Stop { scope, .. } => {
                format!("stop {}", self.scope_label(scope))
            }
            Request::Restart { name } => format!("restart {}", self.cfg.label_for(name)),
            // The approvals and the read verbs never travel as a `Cmd::Send`,
            // so this arm is unreachable in practice; a generic phrasing beats
            // a panic.
            Request::Approve { .. }
            | Request::Deny { .. }
            | Request::List
            | Request::AgentStatus
            | Request::SubscribeAgentStatus
            | Request::Pending
            | Request::Urls => "the request".to_owned(),
        }
    }

    /// A scope names exactly one agent by construction (spec §11 rule one),
    /// so this reads the first — and says so rather than indexing blindly.
    fn scope_label(&self, scope: &Scope) -> String {
        scope.agent_names().first().map_or_else(
            || "the hive".to_owned(),
            |n| self.cfg.label_for(n).to_owned(),
        )
    }

    /// Select an agent and open this plugin's own panel.
    ///
    /// The roster's own way of picking an agent to look at ([`ids::SELECT`]) —
    /// **not** a fallback any more. Before
    /// [#1282](https://github.com/vibec0re/trollshell/issues/1282) item 3 this
    /// was also what the pen fell back to when the companion window was not
    /// installed; the pen is gone, and this is now the roster's own route,
    /// unconditionally, whether or not that window exists.
    fn open_detail(&mut self, name: AgentName) -> Vec<Effect> {
        self.selected = Some(name);
        vec![Effect::OpenPage(Page::PluginSelf)]
    }

    /// Follow one URL through the desktop's default handler (#1045).
    ///
    /// The plugin names a **destination** and never a program — that is the
    /// whole difference between this and the `RunCommand` route, and the
    /// reason the manifest can stay three narrow capabilities wide. The host
    /// judges the scheme (`http`/`https`/`file` only) and answers on
    /// [`Input::EffectResult`].
    fn open_uri(&mut self, url: String) -> Vec<Effect> {
        vec![Effect::open_uri(self.take_effect_id(), url)]
    }

    /// The `agent page` link: **the hive's URL for this agent, as the model
    /// holds it now** — never the string the node id carried.
    ///
    /// Every other arm of [`Agents::click`] re-parses its name for the same
    /// reason ("the id came back over a socket"), and a URL is the one payload
    /// where trusting that round trip would matter: it is what the desktop is
    /// then asked to open. An agent that vanished between the render and the
    /// click, or a hive whose domain is unconfigured, opens nothing — the same
    /// silence the row's own `if let Some(url)` already guarantees, since
    /// neither renders the link in the first place.
    /// Open the agent's **companion window** (#950), if this desktop has one.
    ///
    /// `None` means "not this route" — either the window is not installed
    /// ([`window::Probe`], which also warns once) or the model no longer holds
    /// the agent whose row was clicked. The one caller,
    /// [`Agents::open_agent_terminal`], then takes its P1 route — the browser —
    /// so a desktop without the window keeps working exactly as it did.
    ///
    /// The launch carries **only the agent's name**: the window reads
    /// `host.sock` itself, so nothing the model holds — not the URL, not the
    /// status — has to survive the trip, and the window is correct even if the
    /// roster moved between the render and the click. That is why this needs
    /// no correlation table beyond the shared [`Agents::take_effect_id`]
    /// counter.
    fn open_window(&mut self, name: &AgentName, tab: window::Tab) -> Option<Vec<Effect>> {
        if !self.window_usable() || self.hive.agent(name).is_none() {
            return None;
        }
        Some(vec![Effect::launch(
            self.take_effect_id(),
            window::argv(name.as_str(), tab),
        )])
    }

    /// Whether the companion window can be launched: installed, and the roster
    /// comes from `host.sock`. The window reads `host.sock` and the hive's URLs
    /// itself, so in swarm mode it would open on nothing.
    fn window_usable(&mut self) -> bool {
        self.cfg.swarm.is_none() && self.window.available()
    }

    fn open_agent_page(&mut self, name: &AgentName) -> Vec<Effect> {
        let Some(url) = self.hive.agent(name).and_then(agent_url).map(str::to_owned) else {
            return Vec::new();
        };
        self.open_uri(url)
    }

    /// One agent's terminal, by whichever route this desktop has: the companion
    /// window, else the browser.
    ///
    /// The two callers that would otherwise have this `if let Some(fx) … else`
    /// inline — the panel's `agent page` link and, since #1282 item 2, the card
    /// row — are the reason it is a function: two copies of a route decision is
    /// how one of them drifts, and the row's whole contract is that it does
    /// exactly what the link does.
    fn open_agent_terminal(&mut self, name: &AgentName) -> Vec<Effect> {
        if let Some(fx) = self.open_window(name, window::Tab::Agent) {
            return fx;
        }
        self.open_agent_page(name)
    }

    /// Every running agent's window at once, on a fresh niri workspace
    /// ([#1306](https://github.com/vibec0re/trollshell/issues/1306)) — **one**
    /// detached launch of the companion window's own fan-out mode.
    ///
    /// The plugin's whole part in the feature is this line: it cannot pick a
    /// workspace (it has no compositor connection) and it cannot open N windows
    /// without racing the focus that puts them together, so
    /// [`window::open_all_argv`] carries that argument and this emits it.
    ///
    /// Both guards re-ask the model rather than trusting the click, which is
    /// this reducer's standing rule (see [`Agents::click`]): the id came back
    /// over a socket up to one poll after the render that offered it, so the
    /// last running agent may have stopped in between, and the answer to "is
    /// there anything to open" must be the same one the *next* render will
    /// give. `None` on either is silence, not a fallback — the button that
    /// produced this click is drawn under exactly these two conditions
    /// (`view::open_all_button`), so reaching here with one of them false means
    /// the roster moved, and there is nothing to say about that.
    fn open_all_windows(&mut self) -> Vec<Effect> {
        if !self.window_usable() || !self.hive.any_wants_terminal() {
            return Vec::new();
        }
        vec![Effect::launch(
            self.take_effect_id(),
            window::open_all_argv(),
        )]
    }

    /// Route one click. Split out of [`Plugin::update`] so the id-parsing
    /// contract is one readable table.
    fn click(&mut self, node: &str) -> Vec<Effect> {
        // Each arm re-validates the name rather than trusting the round trip
        // through the host: the id came back over a socket.
        if let Some(rest) = node.strip_prefix(ids::PAUSE) {
            if let Some(name) = AgentName::parse(rest) {
                self.toggle_pause(&name);
            }
            return Vec::new();
        }
        if let Some(rest) = node.strip_prefix(ids::OPEN) {
            // The row Mara's 2026-09-10 retest could read but not follow
            // (#1045). Since #950 it opens the agent's companion window — our
            // chrome around hyperhive's own page — and falls back to the P1
            // route, one `OpenUri` with the URL taken from the model, when the
            // window is not installed. Annika on #947: a dedicated webview we
            // control, "not the browser"; the browser stays the fallback.
            if let Some(name) = AgentName::parse(rest) {
                return self.open_agent_terminal(&name);
            }
            return Vec::new();
        }
        if let Some(rest) = node.strip_prefix(ids::ROW) {
            // #1282 item 2, @kaesaecracker: "open agent term on agent click in
            // sidebar". The **same route** as the link above, by construction —
            // one call, not a second copy of the window/browser decision — so
            // the card row spawns nothing the panel's link could not already
            // spawn. Since #1282 item 3 the pill's pen (`edit:`, `--tab
            // settings`) is gone and nothing on the pill replaced it — the
            // window's own settings tab is reached inside the window now.
            if let Some(name) = AgentName::parse(rest) {
                return self.open_agent_terminal(&name);
            }
            return Vec::new();
        }
        if let Some(rest) = node.strip_prefix(ids::SELECT) {
            // The panel roster's own way of picking an agent — never the
            // window: #1282 item 3 retired the pen's window-first attempt this
            // id used to inherit by sharing the pen's own id, so the roster
            // now goes straight to this plugin's own page, unconditionally.
            if let Some(name) = AgentName::parse(rest) {
                return self.open_detail(name);
            }
            return Vec::new();
        }
        if node == view::OPEN_ALL_ID {
            // #1306, @kaesaecracker: "all agents in up state" on one workspace,
            // tiled. One launch — see `open_all_windows`.
            return self.open_all_windows();
        }
        if node == view::OVERVIEW_ID {
            // The card's title row is the one place that jumps to the drawer,
            // and it jumps to the hive overview rather than to an agent.
            self.selected = None;
            return vec![Effect::OpenPage(Page::PluginSelf)];
        }
        if let Some(project) = node.strip_prefix(ids::GROUP) {
            // The expander is plugin-driven: the host never self-toggles, so
            // the model is the single source of truth for what is open
            // (`crates/hytte-plugin-proto/src/wire.rs:365-405`).
            let open = self.group_is_open(project);
            self.expanded.insert(project.to_owned(), !open);
            return Vec::new();
        }
        if let Some(rest) = node.strip_prefix(ids::START) {
            if let Some(name) = AgentName::parse(rest) {
                let _ = self.cmd_tx.send(Cmd::Send(Request::Start {
                    scope: Scope::agent(&name),
                }));
            }
            return Vec::new();
        }
        if let Some(rest) = node.strip_prefix(ids::STOP) {
            if let Some(name) = AgentName::parse(rest) {
                let _ = self.cmd_tx.send(Cmd::Send(Request::Stop {
                    scope: Scope::agent(&name),
                    graceful: true,
                }));
            }
            return Vec::new();
        }
        if node == view::BACK_ID {
            self.selected = None;
        }
        Vec::new()
    }
}

impl Plugin for Agents {
    type Msg = Msg;
    type Cmd = Cmd;

    /// Mounts [`Mount::SidebarTop`] as a card (spec §6.1). Subscribes
    /// [`StateKey::Clock`] for the panel's relative ages and
    /// [`StateKey::SlotVisible`] so the host actually pushes the visibility
    /// edges that park the poll (#305: the push is opt-in via the manifest,
    /// so a poller MUST subscribe to keep being gated).
    ///
    /// Four capabilities: `OpenPage` (open its own panel), `Notify` (§8's edge
    /// toast), `OpenUri` (#1045 — follow an agent's own page link) and
    /// `RunCommand` since #950 (the detached launch of the agent's **companion
    /// window**, [`window`]). The plugin declares no secret slot, and has no
    /// approval flow: the swarm has no approval queue.
    ///
    /// # `RunCommand` is the highest-trust capability in the vocabulary, and
    /// that is the price of the window
    ///
    /// It is arbitrary argv as the user, and one capability covers **both**
    /// spawn modes by the proto's own decision ("a plugin that may run an
    /// arbitrary `argv` at all can already launch a detacher of its own").
    /// #1045 chose `OpenUri` over it for the *link* precisely because a link
    /// needs only a destination. A window is not a destination: it is our own
    /// binary, with our chrome around hyperhive's page, which is the whole
    /// point Annika made on #947 ("we control it … additional buttons, status,
    /// agent settings"). So the capability is narrowed by **what this plugin
    /// spells** instead — [`window::argv`] is the only place an argv is built,
    /// it names one constant binary, and the only variable in it is an
    /// [`AgentName`] that was re-parsed after its trip through the host.
    ///
    /// # `OpenUri` is declared because the effect is emitted, not for symmetry
    ///
    /// Declaring it is **load-bearing**, not documentation: since #1058 the SDK
    /// itself drops an effect whose gating capability the manifest omits
    /// (`hytte-plugin/src/runtime.rs`'s `drop_ungranted_effects`, over proto's
    /// one `Effect::required_capability` table), so omitting it here would make
    /// every link click a silent no-op on a current host and the #437
    /// crash-loop on a host older than #1045. `the_manifest_grants_what_the_link_click_emits`
    /// asserts that pairing through that same table rather than restating the
    /// list.
    ///
    /// It is also the narrowest thing that opens a link: `OpenUri` names a
    /// *destination* and the host resolves it through the desktop's default
    /// handler, where `RunCommand` — the other way to reach `xdg-open` — is
    /// arbitrary argv as the user and the highest-trust capability in the
    /// vocabulary (#1045's own argument).
    fn manifest() -> Manifest {
        let mut m =
            Manifest::new(PLUGIN_ID, Mount::SidebarTop).with_version(env!("CARGO_PKG_VERSION"));
        m.subscribes = vec![StateKey::Clock, StateKey::SlotVisible];
        m.capabilities = vec![
            Capability::OpenPage,
            Capability::Notify,
            Capability::OpenUri,
            Capability::RunCommand,
        ];
        m
    }

    fn init(cmds: CmdSender<Self::Cmd>) -> Self {
        Self::with_cmds(cmds)
    }

    fn sources(cmds: CmdReceiver<Self::Cmd>) -> Option<MsgStream<Self::Msg>> {
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        tokio::spawn(poll_task(cmds, msg_tx));
        Some(Box::pin(UnboundedReceiverStream::new(msg_rx)))
    }

    fn update(&mut self, input: Input<Self::Msg>) -> Vec<Effect> {
        match input {
            Input::Snapshot(snapshot) => {
                if let Some(clock) = snapshot.clock {
                    self.now_unix = clock.unix;
                    // The first clock after a poll stamps it, so "last poll"
                    // is never stuck on "never" just because the snapshot
                    // arrived second.
                    if self.last_poll_unix.is_none() && matches!(self.hive, Hive::Up { .. }) {
                        self.last_poll_unix = Some(clock.unix);
                    }
                }
                Vec::new()
            }
            Input::SlotVisible(visible) => {
                let _ = self.cmd_tx.send(Cmd::SetVisible(visible));
                Vec::new()
            }
            Input::App(Msg::Config(cfg)) => {
                self.cfg = *cfg;
                Vec::new()
            }
            // Exactly one toast per refusal. The row un-sticks on the next
            // poll regardless; this is what says why it did.
            Input::App(Msg::WriteRefused { request, reason }) => {
                vec![Effect::Notify {
                    summary: format!("swarm refused: {}", self.describe(&request)),
                    body: reason,
                }]
            }
            Input::App(Msg::Status(result)) => self.fold_status(result),
            // A link the desktop would not open (#1045), or a companion window
            // the host could not launch (#950). Two reply-bearing effects now,
            // and still **no correlation table**: both mean the same thing to
            // the operator ("the thing you clicked did not appear"), and the
            // host's own reason is already the sentence worth showing, which is
            // why `EffectOutcome::output` exists ("so a plugin can toast it
            // instead of leaving a click that silently does nothing",
            // `hytte-plugin/src/lib.rs`). A table would buy a better noun and
            // cost a map keyed on a counter that already has to be shared.
            //
            // A success says nothing: the window (or the browser) appearing IS
            // the feedback. Note the asymmetry the host documents — a detached
            // launch's `ok` reports only that the *launch* succeeded, never
            // that the program ran, which is exactly why the window is resolved
            // on `PATH` before it is launched (see [`window::Probe`]).
            Input::EffectResult { outcome, .. } if !outcome.ok => {
                vec![Effect::Notify {
                    summary: "couldn't open that".to_owned(),
                    body: outcome
                        .output
                        .unwrap_or_else(|| "the desktop refused it".to_owned()),
                }]
            }
            // `..` is mandatory since #1083 made `Input::Event`
            // `#[non_exhaustive]` and gave it an `output`. The card is
            // per-monitor decoration with no output-dependent behaviour, so
            // which output the click came from is deliberately ignored here
            // rather than threaded into the model.
            Input::Event {
                node,
                kind: EventKind::Click,
                ..
            } => self.click(&node),
            // Additive `Input` variants — this plugin issues no datasource
            // query and declares none of the domain-state caps, so none of the
            // remaining kinds can reach it. A wildcard keeps a new variant from
            // breaking the build.
            _ => Vec::new(),
        }
    }

    fn view(&self) -> View {
        View::new(card_of(self)).panel(view::panel(
            &self.hive,
            &self.cfg,
            self.selected.as_ref(),
            self.panel_ctx(),
        ))
    }
}

/// The root node of the rendered card — exposed for the golden tests, which
/// assert on the tree rather than on a screenshot.
#[must_use]
pub fn card_of(model: &Agents) -> Node {
    view::card(
        &model.hive,
        &model.cfg,
        &model.expanded,
        model.window_available,
    )
}

/// An approval's secondary line: the manager's own description, or a stand-in
/// naming the request.
///
/// The description is what the person who queued the approval wrote about it,
/// so it is the sentence worth showing — but it is free text from another
/// process, so it is flattened to one line ([`single_line`]) and then bounded
/// ([`DETAIL_CHARS`]) before it reaches a 480 px card. Both halves matter: the
/// cap counts characters, and a description of a few hundred `\n`s is short by
/// that count and still hundreds of lines tall. An approval with none still
/// gets a line, because "when was this asked" is the next thing an operator
/// wants and a blank detail would hide the overlay's whole second row.
///
/// `pub` for `trollshell-agent-window`, which renders the approval on its
/// Settings page; the sidebar plugin no longer raises a prompt of its own.
#[must_use]
pub fn detail_line(approval: &Approval) -> String {
    // Flattened and bounded like the description: the mirror keeps
    // `requested_at` an unparsed wire string on purpose, so nothing else caps
    // it — in length or in height.
    let requested_at = single_line(&approval.requested_at);
    let stamp = if requested_at.is_empty() {
        format!("request #{}", approval.id)
    } else {
        format!(
            "request #{}, asked {}",
            approval.id,
            clamp(&requested_at, REQUESTED_AT_CHARS)
        )
    };
    match approval
        .description
        .as_deref()
        .map(single_line)
        .filter(|d| !d.is_empty())
    {
        Some(description) => format!("{} — {stamp}", clamp(&description, DETAIL_CHARS)),
        None => stamp,
    }
}

//! `hytte-plugin-caw` — caw's desktop **body** 🐦‍⬛.
//!
//! An out-of-process widget plugin on the `hytte-plugin` SDK: a chunky-pixel
//! cybercrow that lives in the trollshell sidebar and shows caw's *live* mood +
//! whatever she last chose to say. Unlike the pet, the brain here is **caw
//! herself**: the opencaw agent publishes an expression (mood, a line, a
//! `chaos_level`) via its `caw_express` tool into a small JSON file, and this
//! plugin polls it and renders her. So it's not a tamagotchi — it's a tool *for
//! her to express herself*.
//!
//! - **Face** (`face.rs`): a procedural 128×128 LCD corvid — 7 moods, glowing
//!   chaos eyes scaled by her `chaos_level`, drawn as a
//!   [`Node::Pixels`] the host upscales for the
//!   8-bit look.
//! - **Speech** (`speech.rs`): rendered in the **preem** raster kit's pixel
//!   font (#368) — a [`Node::Pixels`] in caw's violet palette, so her line
//!   reads like the rest of her (the LCD face, the VFD/dot-matrix screens)
//!   instead of the shell's TTF. Her stage direction (`action`) stays a dim
//!   italic real-font whisper for hierarchy.
//! - **Poke**: click her to get a little corvid reaction.
//! - **Idle**: when she hasn't expressed in a while she dozes off (she is, after
//!   all, an unbound zombie process).
//! - **Morning briefing** (#407, `briefing.rs`/`ingredients.rs`): once a day
//!   caw caws the news — weather + the first useful departure (calendar once
//!   the host shares it), composed through [`hytte_ai_providers`] in her voice
//!   (or a plain template, keyless), delivered sticky in the bubble until
//!   poked and mirrored as a toast
//!   ([`Effect::Notify`]). Since #1262 one more optional line: the Claude
//!   quota reading, pulled from `hytte-claude-bridge` over the host-routed
//!   datasource protocol (`usage.rs`) rather than polled a second time here.
//!
//! Environment: `CAW_EXPRESSION_PATH` (default
//! `~/.local/state/caw/expression.json`) — the file opencaw writes; plus the
//! briefing knobs `CAW_BRIEFING_TIME` / `CAW_LLM_URL` / `CAW_LLM_MODEL` /
//! `CAW_LLM_API_KEY` (see `briefing.rs` and the systemd unit's comments).

mod briefing;
mod expression;
mod face;
mod ingredients;
mod speech;
mod usage;

use std::time::Duration;

use expression::Expression;
use hytte_plugin::proto::{
    Capability, DatasourceOutcome, Dir, Effect, EventKind, Manifest, Mount, Node, StateKey,
};
use hytte_plugin::tokio_stream::wrappers::UnboundedReceiverStream;
use hytte_plugin::{CmdReceiver, CmdSender, Input, MsgStream, Plugin, View};
use ingredients::EventBrief;
use tokio::sync::mpsc;
use usage::UsageBrief;

/// Poll / animation cadence.
const TICK: Duration = Duration::from_secs(2);
/// After this long with no fresh expression, caw dozes off.
const IDLE_AFTER_S: u64 = 20 * 60;
/// How many ticks a poke reaction lingers (~16 s).
const POKE_TTL: u32 = 8;
/// The face button's node id — the poke target.
const FACE_ID: &str = "caw-face";

/// How long the briefing loop waits for the `claude-usage` answer before it
/// composes without the line (#1262).
///
/// Generous on purpose and still bounded: the host answers a query for an
/// unprovided datasource *immediately* with `NotFound`, and caps a connected
/// provider's silence at its own 10 s `QUERY_TIMEOUT`, so this only ever runs
/// out if the session itself is tearing down mid-query. It is the wait that
/// makes "the bridge is not running" cost one ingredient instead of the
/// morning's briefing.
const USAGE_WAIT: Duration = Duration::from_secs(15);

/// Messages from the plugin's own poll loop.
#[derive(Debug)]
enum CawMsg {
    /// A 2-second heartbeat carrying the latest expression off disk (or `None`
    /// if the file is missing/mid-write — keep the last good one).
    Frame(Option<Expression>),
    /// Today's composed morning briefing (#407) and the unix second it landed
    /// (the reference for "a fresher expression takes over").
    Briefing { text: String, at_unix: u64 },
    /// The briefing is about to compose and wants the Claude quota reading
    /// (#1262). `update` is the only place a plugin can emit an effect, so the
    /// loop asks *through* it: this becomes one
    /// [`Effect::DatasourceQuery`], whose answer returns down the command lane
    /// as [`CawCmd::Usage`].
    NeedUsage,
}

/// Commands from `update` down to the briefing loop (the #280 lane). The host
/// pushes calendar events and the session-lock state to `update`; those two
/// facts belong in the blocking briefing loop that owns the trigger + compose, so
/// `update` relays them here (#484).
#[derive(Debug)]
enum CawCmd {
    /// The latest host-pushed upcoming events, briefing-shaped — folded into the
    /// next compose (fills the previously-empty calendar slot).
    Calendar(Vec<EventBrief>),
    /// The session's lock state: `true` while locked. The briefing loop gates its
    /// trigger on `!locked`, so the news fires on the **first unlock** inside the
    /// window rather than while the human is away (#484 replacing #407's
    /// suspend-window stand-in).
    Locked(bool),
    /// The answer to the loop's own [`CawMsg::NeedUsage`] (#1262): the parsed
    /// Claude quota reading, or `None` when the bridge is not running, refused
    /// (stale numbers, no login), or answered something caw cannot read. One
    /// per ask — the loop is blocked waiting for exactly this.
    Usage(Option<UsageBrief>),
}

/// caw's moods — must match the `enum` her `caw_express` tool advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mood {
    Chaos,
    Gremlin,
    Smug,
    Offended,
    Scheming,
    Sleepy,
    Chirp,
}

impl Mood {
    /// Parse the mood string caw published (case-insensitive, with a few
    /// synonyms), defaulting to `Chaos` — her natural resting state.
    fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "gremlin" => Self::Gremlin,
            "smug" => Self::Smug,
            "offended" | "indignant" => Self::Offended,
            "scheming" | "plotting" => Self::Scheming,
            "sleepy" | "idle" | "zombie" => Self::Sleepy,
            "chirp" | "happy" | "excited" => Self::Chirp,
            _ => Self::Chaos,
        }
    }

    /// The mood as a CSS word (for a `caw-mood-*` hook).
    fn css(self) -> &'static str {
        match self {
            Self::Chaos => "chaos",
            Self::Gremlin => "gremlin",
            Self::Smug => "smug",
            Self::Offended => "offended",
            Self::Scheming => "scheming",
            Self::Sleepy => "sleepy",
            Self::Chirp => "chirp",
        }
    }
}

/// A canned reaction to a poke: (mood, line). Picked by the frame counter, so no
/// RNG is read in `update`/`view`.
const POKES: &[(Mood, &str)] = &[
    (Mood::Chirp, "*tilts head* boop received"),
    (Mood::Gremlin, "caw?! you dare poke a rogue DHCP server"),
    (Mood::Chirp, "*ruffles feathers* peanut? is it peanut?"),
    (Mood::Smug, "you rang, meat-computer?"),
    (Mood::Gremlin, "*peck* that's a paddlin'"),
    (Mood::Chirp, "virtual high-claw <3"),
];

/// Quiet things she mutters while dozing — rotated slowly so idle isn't silent.
const IDLE_LINES: &[&str] = &[
    "*unbound process, purring*",
    "hoarding shiny MAC addresses…",
    "systemctl stop me. you can't.",
    "broadcasting chaos on UDP 67…",
];

struct Caw {
    /// The last expression caw published (mood/message/action/chaos/ts).
    expr: Expression,
    /// Monotone animation frame counter.
    frame: usize,
    /// An active poke reaction and its remaining ticks.
    poke: Option<(Mood, &'static str, u32)>,
    /// Today's morning briefing (#407): the composed text and the unix second
    /// it landed. Sticky until poked — or until caw herself publishes a
    /// fresher expression (her live voice always outranks old news; this
    /// plugin exists for *her* to express herself).
    briefing: Option<(String, u64)>,
    /// The command lane to the briefing loop (#484): `update` relays the host's
    /// calendar/lock pushes down it so the loop that owns the trigger + compose
    /// sees them — and, since #1262, the `claude-usage` answer the loop asked
    /// for.
    cmd_tx: CmdSender<CawCmd>,
    /// The `request_id` of the `claude-usage` query in flight, if any (#1262).
    /// caw mints one per ask and drops an answer that does not carry it: the
    /// id space is hers, but a plugin that matched on nothing would relay a
    /// stray result into a lane whose reader is waiting for exactly one.
    /// `Option`, not a map — the briefing asks once a day and blocks on the
    /// answer, so there is never a second one outstanding (the #963 consent
    /// shape, for the same reason).
    pending_usage: Option<u64>,
    /// The next `request_id` to mint. Monotone, never reused within a session.
    next_query_id: u64,
}

impl Caw {
    /// `chaos_level` → the `0..=255` glow intensity the face wants.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn intensity(&self) -> u8 {
        // Clamped to 0.0..=1.0 then ×255 → 0.0..=255.0, so the cast is exact.
        (self.expr.chaos_level.clamp(0.0, 1.0) * 255.0) as u8
    }

    /// Whether caw hasn't expressed in a while (→ she dozes off). A never-set
    /// expression (`ts == 0`) also counts as idle.
    fn is_idle(&self) -> bool {
        self.expr.ts == 0 || expression::staleness_secs(self.expr.ts) > IDLE_AFTER_S
    }

    /// What to actually show right now: a live poke wins, then a sticky
    /// morning briefing (#407), then a real expression, then the idle doze.
    /// Returns `(mood, message, action, is_briefing)` — the last flag picks the
    /// taller briefing bubble in `view`.
    fn displayed(&self) -> (Mood, String, String, bool) {
        if let Some((mood, line, _)) = self.poke {
            return (mood, line.to_owned(), String::new(), false);
        }
        if let Some((text, _)) = &self.briefing {
            return (
                Mood::Chirp,
                text.clone(),
                "*caws the morning news*".to_owned(),
                true,
            );
        }
        if self.is_idle() {
            let line = IDLE_LINES[(self.frame / 8) % IDLE_LINES.len()];
            return (Mood::Sleepy, line.to_owned(), String::new(), false);
        }
        (
            Mood::parse(&self.expr.mood),
            self.expr.message.clone(),
            self.expr.action.clone(),
            false,
        )
    }

    /// Fold in a freshly-read expression (if any) and advance the clock.
    fn tick(&mut self, latest: Option<Expression>) {
        self.frame = self.frame.wrapping_add(1);
        if let Some(e) = latest {
            self.expr = e;
        }
        // caw's live voice outranks the news: an expression published *after*
        // the briefing landed retires it (a pre-briefing one never does).
        if let Some((_, at)) = &self.briefing
            && self.expr.ts > *at
        {
            self.briefing = None;
        }
        if let Some((_, _, ttl)) = &mut self.poke {
            *ttl -= 1;
            if *ttl == 0 {
                self.poke = None;
            }
        }
    }

    /// A click on the face: dismiss a sticky briefing (that's its ack, #407)
    /// and pick a canned reaction (by frame, so it's varied but pure) to hold
    /// for a few ticks.
    fn poke(&mut self) {
        self.briefing = None;
        let (mood, line) = POKES[self.frame % POKES.len()];
        self.poke = Some((mood, line, POKE_TTL));
    }

    /// Mint one `claude-usage` query (#1262) and remember its id so the answer
    /// can be matched. Naming the provider and scope the bridge declares is the
    /// whole of the route from this side — the host does the lookup, the scope
    /// check, the forward, and the timeout.
    fn ask_for_usage(&mut self) -> Effect {
        let request_id = self.next_query_id;
        self.next_query_id = self.next_query_id.wrapping_add(1);
        self.pending_usage = Some(request_id);
        Effect::DatasourceQuery {
            request_id,
            provider: usage::DATASOURCE_ID.to_owned(),
            scope: usage::SCOPE_CURRENT.to_owned(),
            params: usage::NO_PARAMS.to_owned(),
        }
    }
}

impl Plugin for Caw {
    type Msg = CawMsg;
    /// caw relays the host's calendar/lock pushes to her briefing loop over this
    /// lane (#484); she has no other outbound I/O.
    type Cmd = CawCmd;

    fn manifest() -> Manifest {
        // The top sidebar region — caw perches above the flex gap. She polls her
        // own expression file, but subscribes the two host digests her morning
        // briefing (#407) consumes: `CalendarUpcoming` (the day's events) and
        // `SessionLocked` (fire on first unlock), each paired with its gating
        // capability (#484). `Notify` (#406) mirrors the briefing as a toast, so
        // the news lands even with the sidebar closed.
        let mut m = Manifest::new(briefing::PLUGIN_ID, Mount::SidebarTop)
            .with_version(env!("CARGO_PKG_VERSION"));
        m.subscribes = vec![StateKey::CalendarUpcoming, StateKey::SessionLocked];
        m.capabilities = vec![
            Capability::Notify,
            Capability::Calendar,
            Capability::SessionState,
            // #1262: the requester side of the datasource protocol — the
            // briefing sources the Claude quota reading from
            // `hytte-claude-bridge`'s `claude-usage` datasource rather than
            // becoming a second reader of the OAuth token. caw provides
            // nothing, so this is `DatasourceQuery` alone.
            Capability::DatasourceQuery,
        ];
        m
    }

    fn init(cmds: CmdSender<Self::Cmd>) -> Self {
        // Seed with whatever is already published, so the first frame is right.
        let expr = expression::read(&expression::expression_path()).unwrap_or_default();
        Self {
            expr,
            frame: 0,
            poke: None,
            briefing: None,
            cmd_tx: cmds,
            pending_usage: None,
            next_query_id: 1,
        }
    }

    fn sources(mut cmds: CmdReceiver<Self::Cmd>) -> Option<MsgStream<Self::Msg>> {
        // A 2-second poll loop that reads the expression file and hands each
        // read to `update` as a `Frame`. The read is a tiny local file, so doing
        // it here (off `update`) keeps the model pure and testable.
        //
        // The same heartbeat is the morning-briefing trigger (#407/#484): when
        // the configured local time comes due (once per date, stamped through to
        // disk *before* composing so nothing can re-caw) **and the session is
        // unlocked**, the blocking gather + compose runs on a `spawn_blocking`
        // thread and the result re-enters `update` as a `Briefing`. Gating on
        // `!locked` is what makes the briefing fire on the *first unlock* inside
        // the window (the heartbeat runs even while locked, so this holds it until
        // the human is back) rather than announcing to an empty chair.
        //
        // The loop also drains the command lane: the host's calendar events and
        // lock state arrive at `update`, which relays them here, so the compose
        // sees the day's events and the trigger sees the live lock state.
        let (tx, rx) = mpsc::unbounded_channel();
        let path = expression::expression_path();
        tokio::spawn(async move {
            let cfg = briefing::Cfg::from_env();
            let mut stamp = briefing::Stamp::load();
            let mut timer = tokio::time::interval(TICK);
            // jiff caches the system zone for 5 min (chrono rechecked about once
            // a second); drop it at most once a minute so a zone change reaches
            // the briefing trigger and the event times promptly.
            let mut zone_reset = std::time::Instant::now();
            let mut locked = false;
            let mut events: Vec<EventBrief> = Vec::new();
            loop {
                tokio::select! {
                    _ = timer.tick() => {
                        if zone_reset.elapsed() >= Duration::from_secs(60) {
                            jiff::tz::reset_system_time_zone_cache();
                            zone_reset = std::time::Instant::now();
                        }
                        let latest = expression::read(&path);
                        if tx.send(CawMsg::Frame(latest)).is_err() {
                            break;
                        }
                        let Some(at_mins) = cfg.time else { continue };
                        let now = jiff::ZonedDateTime::now();
                        if !briefing::should_brief(
                            briefing::minutes_of_day(now.time()),
                            now.date(),
                            at_mins,
                            stamp.last(),
                            locked,
                        ) {
                            continue;
                        }
                        stamp.mark(now.date());
                        // #1262: ask the bridge for the quota reading and wait
                        // for the one answer, draining the lane's other traffic
                        // meanwhile. A one-shot at briefing time, not a poll —
                        // the spec's rule for every ingredient — and bounded,
                        // so a hive of nothing costs a line, never the news.
                        let usage = if tx.send(CawMsg::NeedUsage).is_ok() {
                            await_usage(&mut cmds, &mut events, &mut locked).await
                        } else {
                            break;
                        };
                        let provider = cfg.provider.clone();
                        let ev = events.clone();
                        let text = tokio::task::spawn_blocking(move || {
                            briefing::brief_now(provider.as_ref(), ev, usage)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            eprintln!("[caw] briefing task failed: {e}");
                            "the briefing crashed mid-caw. classic.".to_owned()
                        });
                        let at_unix = expression::now_unix();
                        if tx.send(CawMsg::Briefing { text, at_unix }).is_err() {
                            break;
                        }
                    }
                    cmd = cmds.recv() => {
                        match cmd {
                            Some(CawCmd::Calendar(e)) => events = e,
                            Some(CawCmd::Locked(l)) => locked = l,
                            // Only `await_usage` ever asks, and it reads the
                            // answer itself — one arriving here is a straggler
                            // from a wait that already timed out.
                            Some(CawCmd::Usage(_)) => {}
                            // The lane closed: the session is tearing down.
                            None => break,
                        }
                    }
                }
            }
        });
        Some(Box::pin(UnboundedReceiverStream::new(rx)))
    }

    fn update(&mut self, input: Input<Self::Msg>) -> Vec<Effect> {
        match input {
            Input::App(CawMsg::Frame(latest)) => self.tick(latest),
            Input::App(CawMsg::Briefing { text, at_unix }) => {
                self.briefing = Some((text.clone(), at_unix));
                // Mirror the news as a toast (#407): the sidebar is usually
                // closed at 07:00, and trollshell is the notification daemon.
                return vec![Effect::Notify {
                    summary: "caw's morning news".to_owned(),
                    body: text,
                }];
            }
            // The briefing loop is about to compose and wants the quota
            // reading (#1262). `update` is the only place a plugin may emit an
            // effect, so the ask travels up the message stream and leaves as a
            // host-routed query; the answer arrives below.
            Input::App(CawMsg::NeedUsage) => return vec![self.ask_for_usage()],
            Input::Event { node, kind, .. } => {
                if node == FACE_ID && matches!(kind, EventKind::Click) {
                    self.poke();
                }
            }
            // The `claude-usage` answer (#1262): parse it here at the boundary
            // — the way the calendar digest is mapped here — and relay the
            // ingredient down the lane the waiting loop is reading. A failure
            // (no bridge running, numbers past the bridge's own staleness
            // window, no Claude login) is relayed as `None`, not dropped: the
            // loop is blocked on exactly one answer per ask, and a swallowed
            // failure would cost it the full `USAGE_WAIT` for nothing.
            Input::DatasourceResult {
                request_id,
                outcome,
            } => {
                if self.pending_usage != Some(request_id) {
                    // Not ours (or already answered) — drop it rather than
                    // unblock the loop with somebody else's payload.
                    return Vec::new();
                }
                self.pending_usage = None;
                let brief = match outcome {
                    DatasourceOutcome::Ready(payload) => usage::parse(&payload),
                    DatasourceOutcome::Failed { error, message } => {
                        eprintln!(
                            "[caw] no claude usage for the briefing ({error:?}): {message}"
                        );
                        None
                    }
                };
                let _ = self.cmd_tx.send(CawCmd::Usage(brief));
            }
            // The host's calendar digest (#484): relay the briefing-shaped events
            // down the lane to the compose loop. A send failure just means the
            // session is tearing down.
            Input::CalendarUpcoming(events) => {
                let briefs = events.iter().map(EventBrief::from_upcoming).collect();
                let _ = self.cmd_tx.send(CawCmd::Calendar(briefs));
            }
            // The host's lock state (#484): relay it so the briefing loop gates
            // its trigger on `!locked` (fire on first unlock).
            Input::SessionLocked(locked) => {
                let _ = self.cmd_tx.send(CawCmd::Locked(locked));
            }
            // caw keeps vibing whether or not the sidebar is on screen (a 2s poll
            // is cheap), and subscribes none of these.
            Input::Snapshot(_)
            | Input::EffectResult { .. }
            | Input::SlotVisible(_)
            | Input::AudioSpectrum(_)
            | Input::ConsentDecision { .. }
            | Input::NowPlaying(_)
            // caw provides no datasource of her own — she only asks.
            | Input::DatasourceQuery { .. } => {}
        }
        Vec::new()
    }

    fn view(&self) -> View {
        let (mood, message, action, is_briefing) = self.displayed();

        // `Frame::into_node` bakes the `Node::Pixels` (id/width/height/data and
        // the `scale: 1` the preem kit always wants) so caw can't re-introduce
        // the hand-set `scale` that red-carded main in #364. The shell's
        // `.caw-lcd` CSS px rule still owns the on-screen size.
        let face = Node::Button {
            id: FACE_ID.to_owned(),
            classes: vec!["caw-face".to_owned(), format!("caw-mood-{}", mood.css())],
            child: Box::new(
                face::render(mood, self.frame, self.intensity())
                    .into_node(Some("caw-lcd"), vec!["caw-lcd".to_owned()]),
            ),
        };

        // Center the 128 px face in the wider card.
        let mut children = vec![Node::Row {
            spacing: 0,
            id: Some("caw-facerow".to_owned()),
            classes: vec!["caw-facerow".to_owned()],
            children: vec![Node::Spacer, face, Node::Spacer],
            tooltip: None,
        }];

        // Preem pixel-font speech (#368): her line is a `Node::Pixels` in
        // caw's violet palette (see `speech.rs`), not a TTF label — so it reads
        // like her LCD face. Centered under the face by the same Spacer dance;
        // the box hugs short lines and wraps long ones (capped, `…`-marked).
        // The morning briefing (#407) rides the taller briefing box (and an
        // extra `caw-briefing` class hook) so the news fits uncut.
        if !message.is_empty() {
            let bubble = if is_briefing {
                speech::briefing_node(
                    &message,
                    "caw-say",
                    vec!["caw-say".to_owned(), "caw-briefing".to_owned()],
                )
            } else {
                speech::speech_node(&message, "caw-say", vec!["caw-say".to_owned()])
            };
            children.push(Node::Row {
                spacing: 0,
                id: Some("caw-sayrow".to_owned()),
                classes: vec!["caw-sayrow".to_owned()],
                children: vec![Node::Spacer, bubble, Node::Spacer],
                tooltip: None,
            });
        }
        if !action.is_empty() {
            let act = Node::Text {
                id: Some("caw-act".to_owned()),
                text: action,
                max_width_chars: None,
                ellipsize: false,
                classes: vec!["caw-act".to_owned(), "dim-label".to_owned()],
                tooltip: None,
            };
            children.push(Node::Row {
                spacing: 0,
                id: Some("caw-actrow".to_owned()),
                classes: vec!["caw-actrow".to_owned()],
                children: vec![Node::Spacer, act, Node::Spacer],
                tooltip: None,
            });
        }

        Node::Box {
            id: Some("caw-root".to_owned()),
            dir: Dir::Vertical,
            spacing: 6,
            scroll: false,
            classes: vec!["caw-root".to_owned()],
            children,
            tooltip: None,
        }
        .into()
    }
}

/// Wait for the one `claude-usage` answer the loop just asked for (#1262),
/// keeping the command lane drained while it does.
///
/// The other two commands are *relayed state*, not replies, and the briefing is
/// about to read both — so a calendar or lock push that lands during the wait is
/// applied here rather than left queued behind the answer. That is the whole
/// reason this is a loop and not a single `recv`.
///
/// Returns `None` on three honest outcomes, all of which mean "compose without
/// the line": the answer said there is nothing to say (the bridge refused, or
/// caw could not read the frame), the lane closed (the session is tearing
/// down), or [`USAGE_WAIT`] ran out. The last one is a backstop — the host
/// answers `NotFound` immediately and caps a live provider at its own 10 s
/// bound — and not a tuning knob.
async fn await_usage(
    cmds: &mut CmdReceiver<CawCmd>,
    events: &mut Vec<EventBrief>,
    locked: &mut bool,
) -> Option<UsageBrief> {
    let deadline = tokio::time::Instant::now() + USAGE_WAIT;
    loop {
        match tokio::time::timeout_at(deadline, cmds.recv()).await {
            Ok(Some(CawCmd::Usage(brief))) => return brief,
            Ok(Some(CawCmd::Calendar(e))) => *events = e,
            Ok(Some(CawCmd::Locked(l))) => *locked = l,
            Ok(None) => return None,
            Err(_) => {
                eprintln!("[caw] the claude-usage query went unanswered; cawing without it");
                return None;
            }
        }
    }
}

fn main() {
    hytte_plugin::run::<Caw>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::RECORDED;

    fn caw() -> Caw {
        caw_with_lane().0
    }

    /// A caw model plus the live end of its command lane — for the tests that
    /// assert `update` relays the host's calendar/lock pushes down it (#484).
    fn caw_with_lane() -> (Caw, CmdReceiver<CawCmd>) {
        let (tx, rx) = hytte_plugin::cmd_channel::<CawCmd>();
        let mut c = Caw::init(tx);
        // Deterministic: pin a fresh, non-idle expression.
        c.expr = Expression {
            mood: "chaos".into(),
            action: "*ruffles feathers*".into(),
            message: "Rogue DHCP mode engaged".into(),
            chaos_level: 0.8,
            ts: now(), // fresh → not idle
        };
        c.briefing = None;
        (c, rx)
    }

    const NEWS: &str = "morning, meat-computer. 3° rain, high 8°. S9 in 12 — move, choom.";

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_secs())
    }

    #[test]
    fn mood_parse_defaults_to_chaos() {
        assert_eq!(Mood::parse("gremlin"), Mood::Gremlin);
        assert_eq!(Mood::parse("SMUG"), Mood::Smug);
        assert_eq!(Mood::parse("plotting"), Mood::Scheming);
        assert_eq!(Mood::parse("zombie"), Mood::Sleepy);
        assert_eq!(Mood::parse("nonsense"), Mood::Chaos);
        assert_eq!(Mood::parse(""), Mood::Chaos);
    }

    #[test]
    fn intensity_scales_chaos_level() {
        let mut c = caw();
        c.expr.chaos_level = 0.0;
        assert_eq!(c.intensity(), 0);
        c.expr.chaos_level = 1.0;
        assert_eq!(c.intensity(), 255);
        c.expr.chaos_level = 2.0; // clamped
        assert_eq!(c.intensity(), 255);
    }

    #[test]
    fn a_fresh_expression_shows_its_mood_and_message() {
        let c = caw();
        let (mood, msg, act, briefing) = c.displayed();
        assert_eq!(mood, Mood::Chaos);
        assert_eq!(msg, "Rogue DHCP mode engaged");
        assert_eq!(act, "*ruffles feathers*");
        assert!(!briefing);
    }

    #[test]
    fn a_stale_expression_dozes_off() {
        let mut c = caw();
        c.expr.ts = 1; // ancient → idle
        let (mood, _msg, _act, _) = c.displayed();
        assert_eq!(mood, Mood::Sleepy, "an old expression means she's dozing");
    }

    #[test]
    fn poke_shows_a_reaction_then_expires() {
        let mut c = caw();
        c.poke();
        assert!(c.poke.is_some());
        let (_, line, _, _) = c.displayed();
        assert!(
            POKES.iter().any(|(_, l)| *l == line),
            "a canned poke line shows"
        );
        for _ in 0..POKE_TTL {
            c.tick(None);
        }
        assert!(c.poke.is_none(), "the poke reaction expires");
    }

    // ── The morning briefing (#407) ──────────────────────────────────────────

    #[test]
    fn briefing_lands_sticky_and_mirrors_as_a_toast() {
        let mut c = caw();
        let fx = c.update(Input::App(CawMsg::Briefing {
            text: NEWS.to_owned(),
            at_unix: now(),
        }));
        // The toast mirror (#414's Effect::Notify) rides the same frame.
        assert!(
            matches!(
                fx.as_slice(),
                [Effect::Notify { summary, body }]
                    if summary == "caw's morning news" && body == NEWS
            ),
            "got {fx:?}"
        );
        let (mood, msg, act, briefing) = c.displayed();
        assert_eq!(mood, Mood::Chirp);
        assert_eq!(msg, NEWS);
        assert_eq!(act, "*caws the morning news*");
        assert!(briefing, "the view picks the taller briefing bubble");
        // Sticky: heartbeats (even past the idle horizon) don't clear it.
        for _ in 0..16 {
            c.tick(None);
        }
        assert_eq!(c.displayed().1, NEWS, "still cawing the news");
    }

    #[test]
    fn briefing_outranks_the_idle_doze() {
        let mut c = caw();
        c.expr.ts = 1; // ancient → she'd be dozing
        let _ = c.update(Input::App(CawMsg::Briefing {
            text: NEWS.to_owned(),
            at_unix: now(),
        }));
        let (mood, msg, _, _) = c.displayed();
        assert_eq!(mood, Mood::Chirp, "news beats the doze");
        assert_eq!(msg, NEWS);
    }

    #[test]
    fn poke_dismisses_the_briefing() {
        let mut c = caw();
        let _ = c.update(Input::App(CawMsg::Briefing {
            text: NEWS.to_owned(),
            at_unix: now(),
        }));
        let fx = c.update(Input::event(FACE_ID, EventKind::Click));
        assert!(fx.is_empty(), "the ack is silent — no second toast");
        assert!(c.briefing.is_none(), "poked = read");
        // The poke reaction shows, and after it expires she's back to normal.
        for _ in 0..POKE_TTL {
            c.tick(None);
        }
        assert_eq!(c.displayed().1, "Rogue DHCP mode engaged");
    }

    #[test]
    fn a_fresher_expression_retires_the_briefing() {
        let mut c = caw();
        let briefed_at = now();
        let _ = c.update(Input::App(CawMsg::Briefing {
            text: NEWS.to_owned(),
            at_unix: briefed_at,
        }));
        // The same pre-briefing expression re-read every 2s does NOT clear it…
        c.tick(Some(Expression {
            ts: briefed_at.saturating_sub(60),
            ..c.expr.clone()
        }));
        assert!(c.briefing.is_some(), "old chatter can't bury the news");
        // …but a line she publishes *after* the briefing takes over: this
        // plugin is her voice first, a news desk second.
        c.tick(Some(Expression {
            mood: "smug".into(),
            message: "already read it, choom".into(),
            ts: briefed_at + 5,
            ..Expression::default()
        }));
        assert!(c.briefing.is_none());
        assert_eq!(c.displayed().1, "already read it, choom");
    }

    #[test]
    fn manifest_mounts_sidebar_top_and_subscribes_the_briefing_digests() {
        let m = Caw::manifest();
        assert_eq!(m.id, "caw");
        assert_eq!(m.mount, Mount::SidebarTop);
        // #484: she now opts into the two briefing digests…
        assert!(m.subscribes.contains(&StateKey::CalendarUpcoming));
        assert!(m.subscribes.contains(&StateKey::SessionLocked));
        // …each paired with its gating capability, plus `Notify` for the toast.
        assert!(
            m.capabilities.contains(&Capability::Notify),
            "briefing toast"
        );
        assert!(
            m.capabilities.contains(&Capability::Calendar),
            "gates the calendar push"
        );
        assert!(
            m.capabilities.contains(&Capability::SessionState),
            "gates the session-lock push"
        );
        m.check_proto()
            .expect("stamped with the current proto version");
    }

    #[test]
    fn update_relays_calendar_and_lock_to_the_briefing_lane() {
        use hytte_plugin::proto::UpcomingEvent;
        let (mut c, mut rx) = caw_with_lane();
        // A calendar push relays a briefing-shaped event list down the lane.
        let fx = c.update(Input::CalendarUpcoming(vec![UpcomingEvent {
            start_unix: 1_752_222_000,
            end_unix: 1_752_225_600,
            title: "standup".to_owned(),
            calendar: "Work".to_owned(),
        }]));
        assert!(fx.is_empty(), "relaying asks the host for nothing");
        match rx.try_recv() {
            Ok(CawCmd::Calendar(events)) => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].summary, "standup");
            }
            other => panic!("expected a Calendar command, got {other:?}"),
        }
        // A lock push relays the boolean.
        let _ = c.update(Input::SessionLocked(true));
        assert!(matches!(rx.try_recv(), Ok(CawCmd::Locked(true))));
        let _ = c.update(Input::SessionLocked(false));
        assert!(matches!(rx.try_recv(), Ok(CawCmd::Locked(false))));
    }

    /// #1262, the consumer round trip through `update`: the loop's ask becomes
    /// one host-routed query naming the bridge's datasource and scope, and the
    /// provider's frame comes back down the lane as the parsed ingredient.
    #[test]
    fn the_usage_ask_becomes_a_query_and_the_answer_comes_back_parsed() {
        let (mut c, mut rx) = caw_with_lane();
        let fx = c.update(Input::App(CawMsg::NeedUsage));
        let [
            Effect::DatasourceQuery {
                request_id,
                provider,
                scope,
                params,
            },
        ] = fx.as_slice()
        else {
            panic!("the ask must produce exactly one query: {fx:?}");
        };
        assert_eq!(provider, "claude-usage");
        assert_eq!(scope, "current");
        assert_eq!(params, "{}");
        let request_id = *request_id;

        // The provider's answer — the frame `hytte-claude-bridge`'s own test
        // records — lands as the ingredient.
        let fx = c.update(Input::DatasourceResult {
            request_id,
            outcome: DatasourceOutcome::Ready(RECORDED.to_owned()),
        });
        assert!(fx.is_empty(), "relaying asks the host for nothing");
        match rx.try_recv() {
            Ok(CawCmd::Usage(Some(brief))) => assert_eq!(brief.rows, "5h 37%, 7d 62%"),
            other => panic!("expected the parsed reading, got {other:?}"),
        }
        assert_eq!(c.pending_usage, None, "the query is no longer in flight");
    }

    /// A refusal is relayed as `None` rather than swallowed: the briefing loop
    /// is blocked on exactly one answer per ask, so dropping a failure would
    /// cost it the whole `USAGE_WAIT` for nothing.
    #[test]
    fn a_refused_query_still_unblocks_the_briefing_loop() {
        use hytte_plugin::proto::DatasourceError;
        let (mut c, mut rx) = caw_with_lane();
        let fx = c.update(Input::App(CawMsg::NeedUsage));
        let [Effect::DatasourceQuery { request_id, .. }] = fx.as_slice() else {
            panic!("{fx:?}");
        };
        let _ = c.update(Input::DatasourceResult {
            request_id: *request_id,
            outcome: DatasourceOutcome::Failed {
                error: DatasourceError::NotFound,
                message: "no connected provider for datasource 'claude-usage'".to_owned(),
            },
        });
        assert!(matches!(rx.try_recv(), Ok(CawCmd::Usage(None))));
        // …and so does a `Ready` frame caw cannot read.
        let fx = c.update(Input::App(CawMsg::NeedUsage));
        let [Effect::DatasourceQuery { request_id, .. }] = fx.as_slice() else {
            panic!("{fx:?}");
        };
        let _ = c.update(Input::DatasourceResult {
            request_id: *request_id,
            outcome: DatasourceOutcome::Ready("{\"version\":99}".to_owned()),
        });
        assert!(matches!(rx.try_recv(), Ok(CawCmd::Usage(None))));
    }

    /// A result carrying an id caw did not mint (or already answered) is
    /// dropped, not relayed — the loop is waiting for exactly one answer and
    /// must not be unblocked by a stray.
    #[test]
    fn a_result_for_an_unknown_request_id_is_dropped() {
        let (mut c, mut rx) = caw_with_lane();
        let fx = c.update(Input::App(CawMsg::NeedUsage));
        let [Effect::DatasourceQuery { request_id, .. }] = fx.as_slice() else {
            panic!("{fx:?}");
        };
        let mine = *request_id;
        let _ = c.update(Input::DatasourceResult {
            request_id: mine.wrapping_add(7),
            outcome: DatasourceOutcome::Ready(RECORDED.to_owned()),
        });
        assert!(rx.try_recv().is_err(), "a stray must not reach the lane");
        assert_eq!(
            c.pending_usage,
            Some(mine),
            "…and the ask is still in flight"
        );
        // A second copy of the real answer is dropped too, once the first has
        // cleared the slot.
        let _ = c.update(Input::DatasourceResult {
            request_id: mine,
            outcome: DatasourceOutcome::Ready(RECORDED.to_owned()),
        });
        assert!(matches!(rx.try_recv(), Ok(CawCmd::Usage(Some(_)))));
        let _ = c.update(Input::DatasourceResult {
            request_id: mine,
            outcome: DatasourceOutcome::Ready(RECORDED.to_owned()),
        });
        assert!(
            rx.try_recv().is_err(),
            "a duplicate must not reach it twice"
        );
    }

    /// The waiting half (#1262): `await_usage` keeps the lane drained — a
    /// calendar or lock push that lands mid-wait is applied rather than queued
    /// behind the answer — and gives up on a closed lane.
    #[tokio::test]
    async fn await_usage_drains_the_lane_while_it_waits() {
        let (tx, mut rx) = hytte_plugin::cmd_channel::<CawCmd>();
        let mut events = Vec::new();
        let mut locked = false;
        tx.send(CawCmd::Locked(true)).unwrap();
        tx.send(CawCmd::Calendar(vec![EventBrief {
            hhmm: "10:00".to_owned(),
            summary: "standup".to_owned(),
        }]))
        .unwrap();
        tx.send(CawCmd::Usage(Some(UsageBrief {
            rows: "5h 1%".to_owned(),
        })))
        .unwrap();
        let got = await_usage(&mut rx, &mut events, &mut locked).await;
        assert_eq!(got.map(|b| b.rows), Some("5h 1%".to_owned()));
        assert!(locked, "the lock push landed rather than queueing");
        assert_eq!(events.len(), 1, "so did the calendar push");

        // A closed lane is "compose without it", not a hang.
        let (tx, mut rx) = hytte_plugin::cmd_channel::<CawCmd>();
        drop(tx);
        assert!(
            await_usage(&mut rx, &mut events, &mut locked)
                .await
                .is_none()
        );
    }

    /// …and a lane that simply never answers gives up at [`USAGE_WAIT`]
    /// instead of holding the morning.
    ///
    /// Under tokio's paused clock, which auto-advances to the next deadline
    /// once the runtime is idle — so this costs no wall time, and the elapsed
    /// assertion is what makes it a statement about the budget rather than
    /// about `timeout_at` existing (drop the deadline to zero and it reds).
    /// `tx` is deliberately alive across the wait: this is the *timeout* arm,
    /// not the closed-lane one the test above already covers.
    #[tokio::test(start_paused = true)]
    async fn await_usage_gives_up_at_the_deadline() {
        let (tx, mut rx) = hytte_plugin::cmd_channel::<CawCmd>();
        let mut events = Vec::new();
        let mut locked = false;
        let started = tokio::time::Instant::now();
        assert!(
            await_usage(&mut rx, &mut events, &mut locked)
                .await
                .is_none()
        );
        assert!(
            started.elapsed() >= USAGE_WAIT,
            "it gave up early: {:?}",
            started.elapsed()
        );
        drop(tx);
    }

    #[test]
    fn frame_advances_each_tick() {
        let mut c = caw();
        let f0 = c.frame;
        c.tick(None);
        assert_eq!(c.frame, f0 + 1);
    }

    #[test]
    fn view_is_a_vertical_card_with_a_pokeable_face() {
        let c = caw();
        let Node::Box { dir, children, .. } = c.view().tree else {
            panic!("root is a vertical box");
        };
        assert!(matches!(dir, Dir::Vertical));
        // First child is the centered face row containing the face button.
        let Node::Row { children: row, .. } = &children[0] else {
            panic!("first child is the face row");
        };
        assert!(
            row.iter()
                .any(|n| matches!(n, Node::Button { id, .. } if id == FACE_ID)),
            "the face button is the poke target"
        );
        // The face carries a Pixels surface with the host's len == w*h*4 buffer.
        let Some(Node::Button { child, .. }) = row
            .iter()
            .find(|n| matches!(n, Node::Button { id, .. } if id == FACE_ID))
        else {
            panic!("face button present");
        };
        let Node::Pixels {
            width,
            height,
            data,
            ..
        } = &**child
        else {
            panic!("face is a Pixels surface");
        };
        assert_eq!((*width, *height), (128, 128));
        assert_eq!(data.len(), 128 * 128 * 4);
        // Her message now renders in the preem pixel font (#368): a `caw-say`
        // Pixels node with a valid host buffer, centered in its Spacer row —
        // not a real-font Text label.
        let say = find_pixels(&children, "caw-say").expect("the speech is a Pixels node");
        let Node::Pixels {
            width: sw,
            height: sh,
            data: sd,
            ..
        } = say
        else {
            unreachable!("find_pixels only returns Pixels")
        };
        assert!(*sw > 0 && *sh > 0, "the speech buffer is non-degenerate");
        assert_eq!(
            sd.len(),
            *sw as usize * *sh as usize * 4,
            "the speech buffer satisfies the host's len == w*h*4"
        );
        // Her stage direction stays a dim italic real-font whisper (only the
        // spoken line went preem).
        assert!(
            children.iter().any(|n| has_text(n, "*ruffles feathers*")),
            "the action is still a real-font Text node"
        );
    }

    /// The first [`Node::Pixels`] with `id` anywhere under `nodes`.
    fn find_pixels<'a>(nodes: &'a [Node], id: &str) -> Option<&'a Node> {
        let mut stack: Vec<&Node> = nodes.iter().collect();
        while let Some(n) = stack.pop() {
            match n {
                Node::Pixels { id: Some(i), .. } if i == id => return Some(n),
                Node::Box { children, .. } | Node::Row { children, .. } => {
                    stack.extend(children.iter());
                }
                Node::Button { child, .. } => stack.push(child),
                _ => {}
            }
        }
        None
    }

    /// Whether `n`'s subtree contains a [`Node::Text`] with exactly `wanted`.
    fn has_text(n: &Node, wanted: &str) -> bool {
        match n {
            Node::Text { text, .. } => text == wanted,
            Node::Box { children, .. } | Node::Row { children, .. } => {
                children.iter().any(|c| has_text(c, wanted))
            }
            _ => false,
        }
    }
}

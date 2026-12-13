//! `hytte-plugin-agents` — hyperhive agents as trollshell sidebar rows
//! (issue #947, phase P1; spec
//! `docs/superpowers/specs/2026-09-07-agentic-desktop-design.md`).
//!
//! One **pill** per hyperhive agent, two lines and nothing else —
//! `[icon] [Name] [Model]` with `[start|stop]` on the right, over the
//! harness's own status line — grouped by multi-repo project, plus a drawer
//! page carrying the same pill for one agent, its flags, its link, and the
//! hive overview with the full roster. The swarm is the backend; trollshell is
//! a client, and the swarm stays the single source of truth for agent state
//! (the system-daemon-as-state-store rule,
//! `docs/superpowers/specs/2026-04-24-hytte-trollshell-design.md:95`).
//!
//! # The spec rows this deviates from, and why (§6.1 / §6.4)
//!
//! **The card is Annika's, not §6.1's.** She respecified it on
//! [#963](https://github.com/vibec0re/trollshell/pull/963) on 2026-09-11 after
//! @kaesaecracker's second round of live screenshots — *"the view still looks
//! very cluttered … Maybe we should try one card / pill per agent … deployed…
//! parent… agent page — too much information to display! Let's keep this slick
//! two lines"* — and her mock is now the contract. `view.rs`'s module doc
//! carries it verbatim along with the table of what each removed thing became.
//! Three consequences worth naming here:
//!
//! | spec row | what ships | why |
//! | --- | --- | --- |
//! | §6.1's row is `(icon) name (status) (pause) (chevron)` + details in place | `[icon] [Name] [Model]` + `[start\|stop]`, status glyph on line 2, no chevron and no unfold | her mock; the unfolded detail was the drawer page, until #1282 item 3 retired its only door |
//! | §6.1's row click opens something | the row is **not** a click target at all | her click target is #950's `WebView`, which does not exist yet; opening the drawer instead would train the wrong surface |
//! | §6.4's page is "the selected agent's **full** detail" | the same pill, the flags, the agent's link — no `deployed` / `parent` / `status set` | the three rows she named; `model` survives as line 1's chip with the full id on its hover |
//!
//! **The v1 destination is [#950](https://github.com/vibec0re/trollshell/issues/950),
//! and it is not in this crate.** Annika settled it on #947 (2026-09-11
//! 07:43Z): the agent's companion window — a `WebKitGTK` view in a window the
//! shell owns, one per agent, with chrome that reads `host.sock` directly — is
//! the single surface for an agent. The **row click** opens it on the agent
//! page; the window's own settings tab is reached inside it. This crate's
//! drawer page was the placeholder for that settings tab, reached from the
//! pill's **edit button**, until #950 shipped the window; since
//! [#1282](https://github.com/vibec0re/trollshell/issues/1282) item 3 retired
//! that button, the drawer page is no longer a Settings placeholder for
//! anything — its one remaining door is the panel roster's own name button
//! (`select:`), which goes straight to it, unconditionally, rather than
//! trying the window first the way the pen did.
//!
//! [#1010](https://github.com/vibec0re/trollshell/issues/1010) shipped the
//! host's routing rule for the destination that *is* still `OpenPage`: this
//! crate's **in-shell page** (the title row's hive overview) opens in the
//! centered dialog rather than the drawer, because this card is
//! `Mount::Sidebar*` — with no change here, since the host routes on the mount
//! it already knew. What #1010 does **not** govern is the #950 `RunCommand`
//! route above: a separate GTK window is not a page.
//!
//! # What it links, and what it does not
//!
//! An out-of-process [`hytte_plugin`] widget in the `hytte-plugin-infobroker`
//! shape (spec §5.1): the poll task starts from
//! [`Plugin::sources`](hytte_plugin::Plugin::sources) and dies with the
//! session. It links **no hyperhive crate** — this workspace has no git
//! dependencies (#757) and hyperhive publishes no client crate yet (#948), so
//! [`hive::wire`] mirrors the protocol in-tree. It links no `hytte-services`,
//! no `hytte-ui`, no GTK. It adds **no shell-side surface at all**: no
//! `Control` D-Bus method, no service, no module.
//!
//! # Scope: the swarm's roster
//!
//! The roster comes from the swarm `agents.toml` names ([`swarm`]), as the
//! operator's own SSO login. The `host.sock` poll is gone (#1466): with `swarm`
//! blank the card and the panel say to set it. Forge, matrix and NATS are
//! swarm-level concerns it never touches; agent create and destroy are out
//! entirely (spec §3, §5.6). [`hive`] stays because the companion window links
//! its client and wire types.
//!
//! # What P1 is, and what it is not
//!
//! P1 is the row: the wire mirror ([`hive`]), the poll ([`poll`]), the status
//! precedence and the grouping ([`model`]), the tree ([`view`]), the reducer
//! ([`plugin`]) and `agents.toml` ([`config`]). Deliberately **not** P1:
//!
//! - **attach / the chat companion** (spec §7) — phase P2, and it needs #953's
//!   detached `RunCommand`. Annika's v1 puts the agent's page in the
//!   `trollshell-webview` companion ([#950](https://github.com/vibec0re/trollshell/issues/950))
//!   instead, on the **row click**; until that exists the row answers to
//!   nothing and the two buttons are the whole interaction. The `agent page`
//!   link on the drawer page opens the same URL in the browser through
//!   [`Effect::OpenUri`](hytte_plugin::proto::Effect::OpenUri)
//!   ([#1045](https://github.com/vibec0re/trollshell/issues/1045)), which is
//!   the fallback once the `WebView` is there and the only way to follow it
//!   until then.
//! - **triggers** (§6.6) and the **control-center Agents tab** (§10).
//!
//! # Approvals
//!
//! There are none. The swarm has no approval queue, so the P3 consent prompts and
//! badges went with `host.sock` (#1466); `Capability::Consent` is no longer
//! declared.
//!
//! # Testing without a hive
//!
//! The reducer, the render-tree goldens and the poll task run with no hive at
//! all: the poll task is driven with no `swarm` (one refusal per poll, no I/O) or
//! against a loopback gateway and a fake `swarmctl`.

pub mod config;
pub mod hive;
pub mod model;
pub mod plugin;
pub mod poll;
pub mod swarm;
pub mod view;
pub mod window;

pub use plugin::{Agents, PLUGIN_ID};

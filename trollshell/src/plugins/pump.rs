//! GTK-side state publishers: the clock / accent / audio-spectrum projections
//! [`super::install`] wires into `watch` channels, plus the slot-visibility
//! (#288) aggregation fed from `sidebar.rs` and the page selections (#1427)
//! read off the drawer's and the dialog's handles. Each `publish_*` writes a
//! [`super::PluginHandles`] `watch::Sender`; the per-conn tasks in
//! [`super::session`] subscribe the matching receiver.
//!
//! Since #883 this module also owns the **preem animation driver** — since #897
//! one GTK frame-clock tick callback per *mount*, which advances the preem
//! renderers that mount is showing and asks the affected reconcilers to repaint.
//! See [`Animator`].

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use hytte::futures_signals::map_ref;
use hytte::futures_signals::signal::{Mutable, Signal, SignalExt};
use hytte::gtk::{self, glib, prelude::*};
use hytte::reactive::registry;
use hytte::services::calendar::CalendarEvent;
use hytte::services::mpris::{PlaybackStatus, Player};
use hytte::services::pipewire;
use hytte_plugin_proto::{
    AudioSpectrum, ClockState, MAX_UPCOMING_EVENTS, Mount, NowPlaying, UpcomingEvent,
};

use tokio::sync::watch;

use super::preem_render::{self, Role, Scope};
use super::{PluginHandles, SlotRender};

/// The upcoming-calendar digest window (#484): events starting within the next
/// 24 h. Paired with the [`MAX_UPCOMING_EVENTS`] cap, this is the "briefing-shaped
/// slice" the host projects off the full calendar service.
const CALENDAR_WINDOW_SECS: i64 = 24 * 3600;

/// Publish the latest clock state to the per-conn snapshot tasks.
pub(super) fn set_clock(cs: ClockState) {
    registry::with(|r| {
        r.get::<PluginHandles>()
            .expect("plugins::service() not registered")
            .clock_tx
            .send_replace(Some(cs));
    });
}

/// Tint the shell's **own** in-process `hytte-preem` surfaces to the desktop
/// accent (#862).
///
/// Out-of-process plugins learn the accent from [`publish_accent`]'s watch
/// channel and apply it inside their own process. Since #857 the shell
/// rasterises preem surfaces too — the stats drawer's per-core LED panel — and
/// those live in *this* process, where the kit reads a process-global set by
/// `hytte_preem::set_accent`. Nothing was setting it, so a shell-side surface
/// asking for palette ink got the kit default instead of the session accent.
///
/// A separate function from [`publish_accent`] only so it is reachable from a
/// test without a registered `PluginHandles` — the same reason
/// [`super::wire_map::pixels_len_ok`] and friends are split out.
///
/// `hytte_preem::Rgba` **is** `[u8; 4]`, so the quad crosses unconverted; the
/// kit forces alpha opaque on its own (a preem frame is a screen).
pub(super) fn tint_in_process_surfaces(accent: Option<[u8; 4]>) {
    hytte_preem::set_accent(accent);
    // The shell's *plugin* preem surfaces (#883) cache their rasterised bytes,
    // and those were produced under the old ink — drop them so the next mapping
    // pass re-renders in the new accent. Registry-free, like the call above, so
    // the same test covers both halves of the re-tint.
    preem_render::invalidate_cached_frames();
}

/// Publish the resolved desktop accent to the per-conn accent tasks (#376) and
/// to the shell's own preem surfaces (#862).
pub(super) fn publish_accent(accent: Option<[u8; 4]>) {
    // Before the channel send, so an in-process surface redrawn by a plugin
    // waking on the accent push already sees the new ink.
    tint_in_process_surfaces(accent);
    registry::with(|r| {
        r.get::<PluginHandles>()
            .expect("plugins::service() not registered")
            .accent_tx
            .send_replace(accent);
    });
    // A shell-rendered preem widget has no plugin to wake it: the re-tint only
    // reaches the screen once its reconciler re-maps the tree (#883). Every
    // cached frame was dropped, so this is the one path that wants the whole
    // fan-out rather than the animation clock's per-scope targeting.
    request_preem_repaint_all();
}

/// Publish the latest audio spectrum to the per-conn spectrum tasks (#405).
pub(super) fn publish_spectrum(spectrum: Option<AudioSpectrum>) {
    registry::with(|r| {
        r.get::<PluginHandles>()
            .expect("plugins::service() not registered")
            .spectrum_tx
            .send_replace(spectrum);
    });
}

/// Project a services [`pipewire::AudioSpectrum`] onto the GTK-free plugin-proto
/// [`AudioSpectrum`] the wire carries (field-for-field, #405).
pub(super) fn to_wire_spectrum(s: pipewire::AudioSpectrum) -> AudioSpectrum {
    AudioSpectrum {
        peak: s.peak,
        bins: s.bins,
    }
}

/// Publish the upcoming-calendar digest to the per-conn calendar tasks (#484).
/// Skips a redundant re-send (the calendar signal re-emits its full window every
/// refresh even when the briefing slice is unchanged) so subscribers don't
/// re-render on identical data.
pub(super) fn set_calendar(events: Vec<UpcomingEvent>) {
    registry::with(|r| {
        r.get::<PluginHandles>()
            .expect("plugins::service() not registered")
            .calendar_tx
            .send_if_modified(|current| {
                if *current == events {
                    false
                } else {
                    *current = events;
                    true
                }
            });
    });
}

/// Publish the now-playing digest to the per-conn now-playing tasks (#528).
/// Latest-wins; skips a redundant re-send so a metadata poll that produced the
/// same title/artist/playing doesn't wake subscribers.
pub(super) fn publish_now_playing(now_playing: NowPlaying) {
    registry::with(|r| {
        r.get::<PluginHandles>()
            .expect("plugins::service() not registered")
            .now_playing_tx
            .send_if_modified(|current| {
                if *current == now_playing {
                    false
                } else {
                    *current = now_playing;
                    true
                }
            });
    });
}

/// Publish the session-locked hint to the per-conn locked tasks (#484). Skips a
/// redundant re-send (mirrors [`publish_visibility`]).
pub(super) fn publish_locked(locked: bool) {
    registry::with(|r| {
        r.get::<PluginHandles>()
            .expect("plugins::service() not registered")
            .locked_tx
            .send_if_modified(|current| {
                if *current == locked {
                    false
                } else {
                    *current = locked;
                    true
                }
            });
    });
}

/// Project the calendar service's [`CalendarEvent`]s onto the GTK-free wire
/// [`UpcomingEvent`] digest (#484): the events overlapping the next
/// [`CALENDAR_WINDOW_SECS`] (not already ended, starting within the window),
/// capped at [`MAX_UPCOMING_EVENTS`]. The calendar signal is sorted ascending by
/// start, so taking the first survivors of the filter yields the *next* events.
/// Pure, so the windowing/cap is unit-testable without the calendar service.
///
/// The unix seconds are floored, as chrono's `timestamp()` gave them while
/// [`CalendarEvent`] held chrono's `DateTime<Local>` (#1696), so the wire
/// digest is byte for byte what it was:
/// `plugins/tests.rs`' `the_calendar_digest_is_byte_identical_on_the_wire`.
pub(super) fn to_upcoming_events(events: &[CalendarEvent], now_unix: i64) -> Vec<UpcomingEvent> {
    let window_end = now_unix.saturating_add(CALENDAR_WINDOW_SECS);
    events
        .iter()
        .filter(|e| {
            let start = floor_second(e.start.timestamp());
            let end = floor_second(e.end.timestamp());
            // Not already over, and it starts inside the window.
            end > now_unix && start < window_end
        })
        .take(MAX_UPCOMING_EVENTS)
        .map(|e| UpcomingEvent {
            start_unix: floor_second(e.start.timestamp()),
            end_unix: floor_second(e.end.timestamp()),
            title: e.summary.clone(),
            calendar: e.calendar_name.clone(),
        })
        .collect()
}

/// Project the mpris active [`Player`] onto the GTK-free wire [`NowPlaying`]
/// digest (#528): title/artist off its metadata, `playing` iff the player is
/// actually playing (paused/stopped/absent all read as not playing), plus the
/// track timing (#840) — `position_us` as the position poller last sampled it
/// and `length_us` off `mpris:length`, both already microseconds on the service
/// side and both `0` when unknown, which is exactly the digest's own "unknown"
/// encoding. `None` (no active player) is the empty, not-playing default. Pure.
pub(super) fn to_now_playing(player: Option<&Player>) -> NowPlaying {
    player.map_or_else(NowPlaying::default, |p| NowPlaying {
        title: p.title.clone(),
        artist: p.artists.clone(),
        playing: p.status == PlaybackStatus::Playing,
        position_us: p.position_us,
        length_us: p.length_us,
    })
}

/// Resolve libadwaita's `@accent_color` to an opaque RGBA byte quad on the GTK
/// thread (#376). Mirrors what the CSS already does for the sparkline
/// (`.hytte-sparkline { color: @accent_color; }` — the class moved out of the
/// shell's `ts-*` namespace into the library's in #1180 item 7, since
/// `hytte-ui` is what stamps it), but materialized in Rust so the value can be
/// handed to out-of-process plugins that can't read GTK themselves.
///
/// libadwaita registers `@accent_color` as a display-scope named color, so a
/// throwaway, unrealized widget resolves it. The style-context color lookup is
/// deprecated in GTK4, but the pinned libadwaita is on the `v1_4` feature and
/// `StyleManager::accent_color_rgba` needs `v1_6` — so this scoped-`allow`s the
/// deprecation rather than bumping the whole adw feature surface (which would
/// also risk the sandboxed `nix build` link). `None` when the color isn't
/// defined yet (e.g. providers not loaded), so the caller falls back to the
/// kit's hard-coded default.
pub(super) fn resolve_accent_color() -> Option<[u8; 4]> {
    let probe = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    #[allow(deprecated)]
    let rgba = probe.style_context().lookup_color("accent_color")?;
    Some(rgba_to_bytes(&rgba))
}

/// A `gdk::RGBA` (channels in `0.0..=1.0`) as an opaque `[r, g, b, 0xff]` byte
/// quad — the layout `preem` and [`HostMsg::Accent`](hytte_plugin_proto::HostMsg::Accent)
/// carry. Alpha is forced opaque: preem frames are screens and the accent is used
/// as an opaque ink.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn rgba_to_bytes(rgba: &gtk::gdk::RGBA) -> [u8; 4] {
    // Each channel is clamped to 0.0..=1.0 then ×255 → 0.0..=255.0 and rounded,
    // so the cast is exact (mirrors `hytte-plugin-caw`'s `intensity`).
    let chan = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        chan(rgba.red()),
        chan(rgba.green()),
        chan(rgba.blue()),
        0xff,
    ]
}

/// Project `clock::now()`'s system-zone time into the GTK-/jiff-free wire
/// [`ClockState`].
///
/// Both fields are spelled exactly as they were when the clock was chrono's
/// `DateTime<Local>` (#1695): `iso` as its `to_rfc3339()` (see
/// [`rfc3339_like_chrono`]) and `unix` as its `timestamp()`, floored.
pub(super) fn to_clock_state(dt: &jiff::ZonedDateTime) -> ClockState {
    ClockState {
        iso: rfc3339_like_chrono(dt),
        unix: floor_second(dt.timestamp()),
    }
}

/// Whole unix seconds, floored as chrono's `timestamp()` did: a fraction
/// before 1970 counts toward the second below it, where jiff's `as_second()`
/// would round it toward 0.
fn floor_second(t: jiff::Timestamp) -> i64 {
    t.as_second() - i64::from(t.subsec_nanosecond() < 0)
}

/// `dt` as RFC 3339, byte for byte what chrono's `to_rfc3339()` wrote for
/// [`ClockState::iso`], a plugin-protocol string (#1695):
///
/// - the fraction is absent when zero, else exactly 3, 6 or 9 digits, the
///   shortest that is exact (`.500`, `.123450`, `.000000001`). jiff's own
///   `%.f` trims trailing zeros instead (`.5`). The departures plugin's
///   fallback `iso` pads the same way since #1693.
/// - the offset is always numeric `±HH:MM` (`+00:00`, never `Z`), with any
///   seconds rounded to the nearest minute as chrono does, where jiff's
///   `%:z` would print them (`-00:44:30` for Monrovia's 1972 clocks).
fn rfc3339_like_chrono(dt: &jiff::ZonedDateTime) -> String {
    let ns = dt.subsec_nanosecond();
    let frac = if ns == 0 {
        String::new()
    } else if ns % 1_000_000 == 0 {
        format!(".{:03}", ns / 1_000_000)
    } else if ns % 1_000 == 0 {
        format!(".{:06}", ns / 1_000)
    } else {
        format!(".{ns:09}")
    };
    let offset = dt.offset().seconds();
    let sign = if offset < 0 { '-' } else { '+' };
    // chrono's `OffsetFormat` at minute precision: round half away from
    // zero, and never up to 24:00.
    let minutes = ((offset.abs() + 30) / 60).min(24 * 60 - 1);
    // The year as chrono writes it: four digits, signed past that. jiff's
    // `%Y` counts the sign in its width (`-999` for the year -999).
    let y = dt.year();
    let year = if (0..=9999).contains(&y) {
        format!("{y:04}")
    } else {
        format!("{y:+05}")
    };
    format!(
        "{year}{}{frac}{sign}{:02}:{:02}",
        dt.strftime("-%m-%dT%H:%M:%S"),
        minutes / 60,
        minutes % 60
    )
}

// ── Preem animation, on the frame clock (#883, #897) ─────────────────────────

/// What one tick of a mount's animation decided: the scopes that moved (so the
/// caller can nudge the mailboxes holding them) and whether the tick callback
/// should stay armed.
///
/// A plain struct rather than a `glib::ControlFlow` so the decision is
/// **GTK-free** and testable without a main loop — which is the whole reason
/// #897 could be built at all, given #883 shipped its timer untested for exactly
/// the opposite reason.
pub(super) struct Tick {
    /// The scopes whose renderers advanced this frame — [`request_preem_repaint`]'s input.
    pub(super) moved: Vec<Scope>,
    /// Whether anything in this mount still has animation left to run.
    pub(super) keep_going: bool,
}

/// One mount's tick, with no GTK and no registry in sight: advance `scopes` to
/// `frame_time_us` and answer whether to stay armed.
///
/// Split out of [`Animator::tick`] so `plugins::tests` can drive the *decision*
/// — the dt clamp, the double-mount rule, the settle → break edge, the
/// state-change → animate-again edge — hermetically, with no display and no
/// `PluginHandles` registered. The effect the decision authorises
/// ([`request_preem_repaint`]) needs both, and stays outside.
pub(super) fn tick_decision(scopes: &[Scope], frame_time_us: i64) -> Tick {
    let moved = preem_render::advance_scopes(scopes, frame_time_us);
    Tick {
        moved,
        // Asked *after* the advance, so the tick that settles the last widget is
        // also the one that breaks: a settled renderer's `animates()` is already
        // false by the time this reads it, and nothing is left to re-check.
        keep_going: preem_render::any_animating_in(scopes),
    }
}

/// The animation driver for one **mount** — a mount region's container box, or a
/// drawer panel child (#897).
///
/// ## One tick callback per mount, not per instance
///
/// A `gtk::Widget` tick callback runs at its surface's refresh rate and stops
/// the frame clock's `begin_updating` when it returns `Break`. That is two
/// properties this wants and a timer cannot have: animation phase-locked to
/// compositor frames instead of beating against them at a fixed 20 Hz, and a
/// park with no timer to break out of.
///
/// ## Visibility is *this* code's job, not GTK's
///
/// GTK gates tick-callback delivery on **realized**, not on mapped:
/// `gtk_widget_add_tick_callback` calls `gdk_frame_clock_begin_updating` under
/// `if (priv->realized …)`, `gtk_widget_real_unrealize` is what disconnects, and
/// `gtk_widget_unmap` touches neither — nor does `gtk_widget_set_child_visible`,
/// which is all a `GtkRevealer` does to its child.
///
/// The first cut of #897 assumed the opposite and the #926 review measured the
/// cost. The sidebar is a layer surface presented **once for the process
/// lifetime** (`overlays/sidebar.rs` — the toggle goes through the revealer,
/// never through `set_visible`/`present`), so a "closed" sidebar's region is
/// `mapped = false, realized = true` and kept ticking at the full display
/// refresh: measured 30 deliveries per 500 ms either way. A marquee's
/// `Renderer::animates` is config-driven and so **never settles**, which means
/// one scrolling card in a closed sidebar cost 60–144 wakeups a second per
/// monitor against #883's 20 process-wide — a regression in one of the exact
/// cases this issue exists to fix.
///
/// So the mapped check is written out here, in the tick closure, on the widget
/// GTK hands back. Four of the five hiding mechanisms below then stop for a
/// reason this module owns (the `is_mapped` break, or — since #1068's
/// MEDIUM-1 — the scopes closure filtering a hidden card out of the set even
/// while its region stays mapped) and the fifth stops for GTK's:
///
/// | hidden how | what GTK does | ticks? |
/// |---|---|---|
/// | drawer closed (`modal.rs` hides the **toplevel**) | unmap, no unrealize | no — the `is_mapped` break |
/// | sidebar closed (a `GtkRevealer`'s `child_visible`) | unmap only | no — the `is_mapped` break |
/// | whole region empty (every card's `root.set_visible(false)`, so `container.set_visible(false)` too) | unmap only | no — the `is_mapped` break, and the scope set is empty anyway |
/// | one card hidden here (#1042's empty-tree rule, or #1050's `hidden_on`) next to a still-shown sibling | container stays **mapped** | no — `region.rs`'s scopes closure filters on `card.root.get_visible()` (#1068 review, MEDIUM-1), so a hidden card's scope drops out of the set even though the region it sits in is genuinely still up and the `is_mapped` gate above does not fire |
/// | output unplugged (window destroyed) | `destroy_tick_callbacks` | no — GTK removes the callback |
///
/// The break is paired with a `connect_map` re-arm on each mount (`region.rs`),
/// because nothing else re-arms a mount on becoming visible: a sidebar opening
/// is not by itself a mapping pass.
///
/// It is per mount rather than per renderer instance for two reasons. Every
/// instance in a mount repaints *together* anyway — the repaint unit is the
/// render mailbox, and [`request_preem_repaint`] nudges a whole region — so N
/// callbacks would decide N times what one decides once. And the shell has no
/// handle from a preem node back to its `PixelSurface`: `hytte-ui`'s
/// `reconcile_single` is the only place the concrete surface is touched
/// (`update_in_place` downcasts and calls `set_pixels_shared`), and it keeps no node
/// id → widget map. Per-instance registration would need a new `hytte-ui` API
/// for no gain.
///
/// ## What that changes about hidden widgets
///
/// The old timer advanced every instance in the process and let the repaint
/// fan-out do the gating, so an animating widget in a hidden sidebar kept
/// running and was *settled* when the sidebar reopened. Now a hidden mount does
/// not tick, so its widgets resume where they were rather than where they would
/// have got to. That is the trade #897 asks for in as many words — "a hidden
/// drawer's instances cost nothing because an unmapped widget has no ticking
/// clock" — and the resume is a bounded hop rather than the whole hidden
/// interval, because `preem_render::MAX_TICK_DT_US` caps the first tick back at
/// eight steps.
///
/// The repaint side keeps every gate it had: the per-scope targeting in
/// [`request_preem_repaint`], the sidebar-visibility aggregate (#288), and the
/// active-panel check. What it does **not** have is any dedup across mounts: a
/// `Gauge` or `FlipBoard` advanced by two mounts in one frame fans out twice, so
/// two monitors showing one animating gauge cost two mailbox nudges per frame,
/// not one. That is the cost #897 signed up for, bounded by #896's per-scope
/// targeting, #907's `set_pixels_shared` compare and eventually #893's GL
/// backend.
///
/// ## Ownership
///
/// The tick closure captures an `Rc<Animator>` and **no widget**: GTK hands the
/// widget back as the closure's first argument, and this one does not even need
/// it. The `scopes` closure must reach only *down* the tree (a region's card
/// list, a panel child's shown-scope cell) — capturing the mount itself would
/// pin it against its own teardown, the defect #903/#909 fixed on both mounts
/// and `nix/lint-bind-pins.py` guards on the `bind` side.
///
/// The returned `TickCallbackId` is deliberately dropped. `gtk4::TickCallbackId`
/// has no `Drop` (it exists only so a caller can `remove()` early), the callback
/// is removed by the `Break` this driver returns when it settles, and by GTK
/// itself when the widget is disposed. Keeping the id would mean an
/// `Rc<RefCell<Option<_>>>` whose only reader is the code that already knows,
/// from [`armed`](Self::armed), whether a callback is out there.
pub(super) struct Animator {
    /// The scopes this mount is showing *now* — re-read every tick and every
    /// arm, never cached, because a region's card list and a panel child's
    /// selection both change under it.
    scopes: Box<dyn Fn() -> Vec<Scope>>,
    /// Whether a tick callback is currently installed. Cleared by the tick that
    /// returns `Break` — settled, or unmapped — so the next mapping pass (or
    /// `map`) sees "not armed" and re-arms.
    armed: Cell<bool>,
    /// How many times GTK has actually delivered a tick to this mount.
    ///
    /// The only way to observe the *real* `GdkFrameClock` half of this design,
    /// which is otherwise the one line no hermetic test can reach. Counted at
    /// the very top of the closure, before the mapped gate, so "hidden but still
    /// ticking" — the #926 review's M-1 — is visible as a number rather than
    /// inferred from an animation that happens not to have moved.
    #[cfg(all(test, feature = "system-tests"))]
    ticks: Cell<u32>,
}

impl Animator {
    /// A driver for the mount whose current scopes are `scopes()`.
    ///
    /// Constructing one arms nothing: a mount with nothing animating must cost
    /// no frame-clock wakeups at all, which is the park. [`ensure_armed`] from
    /// the mapping pass is the only thing that starts a callback.
    ///
    /// [`ensure_armed`]: Self::ensure_armed
    pub(super) fn new(scopes: impl Fn() -> Vec<Scope> + 'static) -> Rc<Self> {
        let animator = Rc::new(Self {
            scopes: Box::new(scopes),
            armed: Cell::new(false),
            #[cfg(all(test, feature = "system-tests"))]
            ticks: Cell::new(0),
        });
        #[cfg(all(test, feature = "system-tests"))]
        ANIMATORS.with_borrow_mut(|live| live.push(Rc::downgrade(&animator)));
        animator
    }

    /// Arm a tick callback on `widget` if this mount has something to animate
    /// and none is armed. Idempotent, and cheap enough to call from every
    /// mapping pass — which is exactly where it *is* called.
    ///
    /// There are **two** re-arm points, and both are needed:
    ///
    /// - the **mapping pass**, because it is the only place an instance can
    ///   start animating — a new instance, or a state change that gives a
    ///   settled widget somewhere to go (`preem_render::map_widget` applies
    ///   state there). Every path that can start motion runs one: a plugin's
    ///   render, a card joining a region, a panel going active, even the accent
    ///   re-tint's blanket nudge;
    /// - **`map`**, because the tick below breaks on an unmapped mount and a
    ///   sidebar opening is not by itself a mapping pass. Without it, a mount
    ///   that went quiet while hidden would stay quiet after it reappeared.
    pub(super) fn ensure_armed(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>) {
        if self.armed.get() {
            return;
        }
        if !preem_render::any_animating_in(&(self.scopes)()) {
            return;
        }
        self.armed.set(true);
        #[cfg(all(test, feature = "system-tests"))]
        ARMS.with(|arms| arms.set(arms.get() + 1));
        let driver = Rc::clone(self);
        // Dropped on purpose — see the type docs. `_id` rather than `_` so the
        // callback is not removed before it is ever installed.
        let _id = widget.as_ref().add_tick_callback(move |widget, clock| {
            #[cfg(all(test, feature = "system-tests"))]
            driver.ticks.set(driver.ticks.get() + 1);
            // The visibility gate GTK does not apply for us — see the type docs.
            // `widget` is the one GTK hands back, never a captured clone, so
            // this reads the live mapped state without pinning the mount.
            if !widget.is_mapped() {
                driver.armed.set(false);
                return glib::ControlFlow::Break;
            }
            let tick = driver.tick(clock.frame_time());
            if !tick.moved.is_empty() {
                request_preem_repaint(&tick.moved);
            }
            if tick.keep_going {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    /// Arm from `widget`'s `map` signal as well as from the mapping pass, and
    /// answer the `SignalHandlerId` to nobody — the handler lives as long as the
    /// widget, which is exactly its useful life.
    ///
    /// Captures the driver and **no widget**: the handler is given its own
    /// widget back, the same contract the tick closure keeps.
    pub(super) fn arm_on_map(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>) {
        let driver = Rc::clone(self);
        widget.as_ref().connect_map(move |widget| {
            driver.ensure_armed(widget);
        });
    }

    /// One tick of this mount's animation at `frame_time_us`, plus the arm
    /// bookkeeping: a tick that finds nothing left to animate clears
    /// [`armed`](Self::armed) on its way to telling the caller to `Break`.
    ///
    /// Separate from the closure in [`ensure_armed`](Self::ensure_armed) so
    /// `gtk_tests` can drive
    /// the real driver — its scopes, its arm flag, its break edge — at chosen
    /// frame times, instead of waiting on a real frame clock to fire inside a
    /// `#[gtk::test]`.
    pub(super) fn tick(&self, frame_time_us: i64) -> Tick {
        let tick = tick_decision(&(self.scopes)(), frame_time_us);
        if !tick.keep_going {
            self.armed.set(false);
        }
        tick
    }

    /// Whether a tick callback is installed right now — the parked/awake bit
    /// `gtk_tests` asserts on.
    #[cfg(all(test, feature = "system-tests"))]
    pub(super) fn is_armed(&self) -> bool {
        self.armed.get()
    }

    /// Ticks GTK has delivered since the last [`reset_ticks`](Self::reset_ticks).
    #[cfg(all(test, feature = "system-tests"))]
    pub(super) fn ticks(&self) -> u32 {
        self.ticks.get()
    }

    /// Start a fresh counting window for [`ticks`](Self::ticks).
    #[cfg(all(test, feature = "system-tests"))]
    pub(super) fn reset_ticks(&self) {
        self.ticks.set(0);
    }
}

#[cfg(all(test, feature = "system-tests"))]
thread_local! {
    /// How many tick callbacks [`Animator::ensure_armed`] has actually
    /// installed, process-wide on the GTK thread.
    ///
    /// The seam that makes "it re-armed" and "it never disarmed" tell apart:
    /// both leave a mount animating, and only the count says which happened.
    /// A counter rather than a captured callback because the thing under test is
    /// how *often* a callback is created, and `#[gtk::test]` shares one thread
    /// across the whole suite (`gtk::test_synced`), so a test resets it first.
    static ARMS: Cell<u32> = const { Cell::new(0) };

    /// Every [`Animator`] built on this thread, weakly — so a test can reach the
    /// driver a real `build_region` / `build_panel_child` created inside itself
    /// and drive its ticks, rather than asserting against a replica of it.
    static ANIMATORS: RefCell<Vec<std::rc::Weak<Animator>>> = const { RefCell::new(Vec::new()) };
}

/// Forget every recorded arm and every recorded [`Animator`] — a `#[gtk::test]`
/// preamble, since `gtk::test_synced` runs the whole suite on one thread and
/// these are thread-locals.
#[cfg(all(test, feature = "system-tests"))]
pub(super) fn reset_animation_probes() {
    ARMS.with(|arms| arms.set(0));
    ANIMATORS.with_borrow_mut(Vec::clear);
}

/// How many tick callbacks have been armed since [`reset_animation_probes`].
#[cfg(all(test, feature = "system-tests"))]
pub(super) fn animation_arms() -> u32 {
    ARMS.with(Cell::get)
}

/// The [`Animator`]s built since [`reset_animation_probes`] that are still
/// alive — a mount torn down in the meantime drops out rather than lingering.
#[cfg(all(test, feature = "system-tests"))]
pub(super) fn live_animators() -> Vec<Rc<Animator>> {
    ANIMATORS.with_borrow(|live| live.iter().filter_map(std::rc::Weak::upgrade).collect())
}

// ── Monitor-independent preem scope release (#921) ───────────────────────────

/// The number of render mailboxes a plugin id can appear in: the nine mount
/// regions (`sidebar_{lead,top,bottom}`, their `sidebar_right_*` mirrors since
/// #1158, and `bar_{left,center,right}`) plus the single shared `panels` list.
///
/// A fixed-size array rather than a slice so *changing the count* is a compile
/// error at every call site. On its own that is **not** enough to stop a union
/// that silently stops covering a mailbox — which would look exactly like the
/// defect this module is fixing, and is M4's failure mode: an eleventh
/// `Mutable<Vec<SlotRender>>` field on [`PluginHandles`] leaves this const, the
/// destructuring below and every `handles.<field>` compiling untouched. The
/// guard that actually holds is the **exhaustive** `PluginHandles` pattern in
/// [`install_scope_releaser`] (every field named, no `..`), which turns a new
/// field into a compile error there and forces a decision about it. #1158's three
/// new mailboxes are what it caught first, exactly as designed — the right
/// sidebar's cards animate preem widgets like any other, so leaving them out of
/// this union would have leaked a departed plugin's renderer instances.
///
/// What the destructure *cannot* do is force that decision to be **correct**: it
/// fires at the pattern, and nothing downstream of it checked that the field
/// actually reached [`live_plugin_ids_signal`]'s array. #1159's review measured
/// that gap — dropping all three right mailboxes back out of the union left both
/// test buckets green (821 and 402 passed). `pump_tests`'
/// `every_render_mailbox_slot_contributes_to_the_live_ids_union` closes it by
/// walking all `RENDER_MAILBOXES` slots, so the field-to-slot hop is pinned too.
pub(super) const RENDER_MAILBOXES: usize = 10;

/// The set of plugin ids **any** render mailbox currently holds.
///
/// This is the host's answer to "which plugins are still here", and it is the
/// one [`drive_scope_releaser`] watches. A connection's teardown clears its
/// entry from all ten mailboxes (`handle_conn`'s teardown, `session.rs`), so an
/// id leaving this union is exactly "the plugin left" — the same event
/// `region::reconcile_region`'s retain loop reacts to, read from a place that
/// does not need a region (or a monitor, or any widget) to exist.
///
/// **Membership only.** Each mailbox is projected to its ids through
/// [`ReadOnlyMutable::signal_ref`](hytte::futures_signals::signal::ReadOnlyMutable::signal_ref)
/// — no `signal_cloned` of the `Vec<SlotRender>`, which would deep-clone every
/// plugin's whole `wire::Node` tree — and the union is `dedupe_cloned`d. That
/// matters because these mailboxes are *deliberately* re-emitted with unchanged
/// contents up to 20 times a second: [`request_remap`] nudges them to drive the
/// preem animation clock's repaints.
///
/// The dedupe stops the **subscriber's body**, not the projection, and it is
/// worth being precise about what still runs per nudge: the nudged mailbox's
/// `signal_ref` (one `String` clone per plugin in it) plus `map_ref!`'s
/// combine, which builds a fresh `HashSet<String>` cloning every id in **all
/// ten** mailboxes before `dedupe_cloned` compares it against the last one
/// and drops it. Measured at seven mailboxes (test profile, so an upper bound):
/// **6.5 µs** per nudge for the realistic shape — 10 ids in one mailbox, the
/// rest empty — which at a worst-case 140 nudges/s is 0.91 ms/s, ~0.09 % of a
/// core. #1158 added three mailboxes without re-measuring, and the number above
/// is left as it was taken: the per-nudge cost is dominated by the ids actually
/// present (which did not change) rather than by the count of empty mailboxes
/// the combine walks, so three more empties move it by a rounding error, not by
/// 3/7. Negligible either way, but linear in total plugin count × nudge rate
/// rather than free. What the dedupe buys is that the *release* pass — the set
/// difference and the `forget_scope` calls — never runs on a nudge, only on a
/// real membership change.
pub(super) fn live_plugin_ids_signal(
    mailboxes: [Mutable<Vec<SlotRender>>; RENDER_MAILBOXES],
) -> impl Signal<Item = HashSet<String>> {
    // The array's *order* is arbitrary — this is a union, and membership does not
    // care — so #1158's three go on the tail rather than beside their left-hand
    // twins, which keeps the index-based call sites in `pump_tests.rs` valid.
    let [
        lead,
        top,
        bottom,
        left,
        center,
        right,
        panels,
        r_lead,
        r_top,
        r_bottom,
    ] = mailboxes;
    map_ref! {
        let lead = mailbox_ids(&lead),
        let top = mailbox_ids(&top),
        let bottom = mailbox_ids(&bottom),
        let left = mailbox_ids(&left),
        let center = mailbox_ids(&center),
        let right = mailbox_ids(&right),
        let panels = mailbox_ids(&panels),
        let r_lead = mailbox_ids(&r_lead),
        let r_top = mailbox_ids(&r_top),
        let r_bottom = mailbox_ids(&r_bottom) => {
            let mut live: HashSet<String> = HashSet::new();
            for ids in [
                lead, top, bottom, left, center, right, panels, r_lead, r_top, r_bottom,
            ] {
                live.extend(ids.iter().cloned());
            }
            live
        }
    }
    .dedupe_cloned()
}

/// One mailbox's plugin ids — the cheap projection [`live_plugin_ids_signal`]
/// unions, taken under the mailbox's own read lock so the render trees are
/// never cloned.
///
/// `use<>` because the returned signal owns its `ReadOnlyMutable` handle and
/// borrows nothing: without it, edition 2024's capture rules would tie the
/// `impl Signal` to `mailbox`'s lifetime and the `'static` subscription above
/// could not be built from a local.
fn mailbox_ids(mailbox: &Mutable<Vec<SlotRender>>) -> impl Signal<Item = Vec<String>> + use<> {
    mailbox
        .read_only()
        .signal_ref(|list| list.iter().map(|r| r.plugin_id.clone()).collect())
}

/// Forget a departed plugin's preem renderer instances — **both** of its scopes,
/// from a subscriber that exists whether or not any monitor does (#921).
///
/// ## Why this is not the regions' job
///
/// Before this, a card scope was released only by
/// [`region::reconcile_region`](super::region)'s retain loop and a panel scope
/// only by a drawer child's teardown — both of which are *per monitor widgets*.
/// Scope lifetime is not: `Scope::card(plugin_id)` and `Scope::panel(plugin_id)`
/// are keyed without a connector precisely because every monitor's copy of a
/// card (and every monitor's drawer child) shares one set of renderer instances.
/// So with **zero** live regions — a `monitors_changed` carrying an empty list,
/// which is a docked laptop's lid closing or every output unplugged — nothing
/// observed the leave and the instances stayed resident for the session. The
/// #920 review measured it (probe P2): `instance_count == 1` after the plugin
/// left, and a region rebuilt afterwards never had that card, so its retain loop
/// does not reclaim it either. Until #920 the corner was masked by the region
/// self-pin (#909) — a stranded-but-still-subscribed region released the scope
/// by accident; unpinning the region is what exposed it.
///
/// It matters beyond the memory: a leaked *animating* scope answers "still
/// animating" forever, and since #897 that predicate
/// ([`preem_render::any_animating_in`]) is what decides whether a mount's frame
/// clock parks. A leak in a scope a mount still names would keep that mount
/// requesting frames with nothing on screen to show for them — the standing
/// wakeup #897 exists to remove.
///
/// ## Why it is a hand-written apply-loop and not `hytte::reactive::bind`
///
/// `bind` is the house helper for GTK-thread subscriptions and
/// `region::build_region` uses it — but every `bind*` takes a **widget** and
/// scopes the subscription to that widget's life. Anchoring *this* subscriber to
/// a widget would re-introduce the exact monitor-shaped lifetime it exists to
/// fix: the last bar torn down would take the releaser with it, on the very
/// emission it is there to catch. So it is a plain `spawn_local` for the process
/// lifetime, the same shape as the six other publishers `super::install` wires
/// up (clock, spectrum, calendar, now-playing, locked, effect broker), and it
/// holds no widget at all — nothing for a `WeakRef` to guard.
///
/// The consequence worth stating out loud: being outside `bind` puts this site
/// outside `nix/lint-bind-pins.py`'s reach (it finds its work by scanning
/// `bind*(` call sites, `nix/lint-bind-pins.py:211`), so a green `0 pin(s)` says
/// nothing about this function in either direction. What answers the pin
/// question here instead is that the loop captures no widget in the first place,
/// and `region::gtk_tests`'
/// `a_plugin_leaving_with_no_live_region_still_releases_its_card_scope` drives
/// the whole path with every region already destroyed.
///
/// ## Not a double-release
///
/// While a region *is* alive both this loop and that region's retain loop
/// forget the same `Scope::card`. [`preem_render::forget_scope`] is a
/// `HashMap::remove`, so the second is a miss — asserted, not assumed, by
/// `the_releaser_and_a_live_regions_retain_loop_may_both_release_one_scope`.
///
/// The panel half is *not* symmetric with the card half, which is why it is
/// spelled differently below: `region` refcounts panel scopes across monitors,
/// so releasing one has to drop that count with it. Hence
/// [`region::forget_departed_panel_scope`](super::region::forget_departed_panel_scope)
/// rather than a bare `forget_scope`.
pub(super) async fn drive_scope_releaser(live: impl Signal<Item = HashSet<String>>) {
    // What the previous emission said was here. Starts empty rather than seeded
    // from the first emission, so the first emission — which lands at install
    // time, before any plugin has dialled in — can only *add*.
    let mut resident: HashSet<String> = HashSet::new();
    let mut live = std::pin::pin!(live);
    while let Some(next) = std::future::poll_fn(|cx| live.as_mut().poll_change(cx)).await {
        for gone in resident.difference(&next) {
            // Both of the plugin's trees. A plugin that never opened its panel
            // has no `Scope::panel` instances, and forgetting a scope that holds
            // none is a `HashMap` miss — cheaper than asking first.
            preem_render::forget_scope(&Scope::card(gone));
            // …and the shader states keyed under the same card scope (#893).
            // **This line is the one #968's second review found missing**, and
            // it leaked in exactly the corner #920/#921 exist to cover: the
            // region retain loops are monitor-shaped, so with no monitor alive
            // — a docked lid closing, every output unplugged — this releaser is
            // the *only* thing that runs. Measured on the state it was missing
            // from: 1000 plugins joining and departing held 1000 scopes and
            // 4 MB of buffers for the life of the shell, and at the wire caps
            // that is 4 MiB + 16 KiB per shader node id per departed plugin.
            // The panel half was already covered, via
            // `forget_departed_panel_scope` below; the card half was not.
            super::shader_map::forget_scope(&Scope::card(gone));
            // The panel scope goes through `region`, not straight to
            // `preem_render`: releasing it has to drop the per-monitor refcount
            // entry `region` keeps for it as well, or the store and the count
            // become two sources of truth with only one writer maintaining both
            // (#921 review MEDIUM-2). Still an unconditional release — see
            // `forget_departed_panel_scope` for why it must not be gated on the
            // refcount.
            super::region::forget_departed_panel_scope(&Scope::panel(gone));
            // …and, since #1361's review (LOW), the **surface** showing that
            // plugin's page. A dialog whose plugin disconnects renders blank
            // (`render_active_panel`'s `None` arm) but keeps `dialog_panel_id`
            // and `DIALOG_MOUNT` set, so every plugin in that sidebar family
            // goes on being told `SlotVisible = true` until a human dismisses an
            // empty card. The drawer has no equivalent leak: its `SlotVisible`
            // contribution is the sidebar's open flag, not its selection.
            //
            // Reached from here rather than from a teardown hook in `session`
            // for this loop's own reason: the authoritative departure lives on a
            // tokio task, and this is the GTK-thread side of it.
            crate::overlays::dialog::close_for_departed(gone);
        }
        resident = next;
    }
}

/// Subscribe [`drive_scope_releaser`] to the production mailboxes. Called once
/// from [`super::install`], on the GTK main thread — the same install path the
/// preem animation used to arm its timer from, and the `animates` predicate a
/// leaked animating scope corrupts is still the one [`Animator`] parks on.
///
/// The authoritative "plugin left" site is the connection teardown in
/// `handle_conn` (`session.rs`), which runs on a **tokio** task — `preem_render`'s
/// `STORE` is a GTK-thread `thread_local!`, so it cannot forget anything from
/// there. Riding the render mailboxes instead is the marshalling: the teardown
/// already writes them (that is how the regions learn), and this loop reads them
/// where the store lives.
pub(super) fn install_scope_releaser() {
    let live = registry::with(|r| {
        // Destructured **exhaustively** — every field named, no `..` — on
        // purpose, and this is the load-bearing half of the "the union covers
        // every mailbox" claim (see [`RENDER_MAILBOXES`], which does not by
        // itself provide it). A new `Mutable<Vec<SlotRender>>` field on
        // `PluginHandles` is a compile error *here*, so whoever adds a mount
        // has to decide whether its plugins are covered rather than silently
        // finding out they are not — which is M4's failure mode, and #921's
        // defect all over again. The non-mailbox fields are bound to `_` for
        // the same reason a wildcard is refused: adding one should also land
        // here, briefly.
        let PluginHandles {
            sidebar_lead,
            sidebar_top,
            sidebar_bottom,
            sidebar_right_lead,
            sidebar_right_top,
            sidebar_right_bottom,
            bar_left,
            bar_center,
            bar_right,
            panels,
            active_panel_id: _,
            drawer_panel_shown: _,
            dialog_panel_id: _,
            page_tx: _,
            clock_tx: _,
            visibility_tx: _,
            visibility_right_tx: _,
            accent_tx: _,
            spectrum_tx: _,
            calendar_tx: _,
            now_playing_tx: _,
            locked_tx: _,
            effects_rx: _,
            datasource: _,
        } = r
            .get::<PluginHandles>()
            .expect("plugins::service() not registered");
        live_plugin_ids_signal([
            sidebar_lead.clone(),
            sidebar_top.clone(),
            sidebar_bottom.clone(),
            bar_left.clone(),
            bar_center.clone(),
            bar_right.clone(),
            panels.clone(),
            // #1158's three, on the tail — see `live_plugin_ids_signal`'s
            // destructure for why the order is free.
            sidebar_right_lead.clone(),
            sidebar_right_top.clone(),
            sidebar_right_bottom.clone(),
        ])
    });
    glib::MainContext::default().spawn_local(drive_scope_releaser(live));
}

/// Ask the mount reconcilers holding one of `moved`'s scopes to re-map their
/// current trees, which is how an advanced preem renderer reaches the screen.
///
/// A render mailbox is a `Mutable<Vec<SlotRender>>` and the regions subscribe to
/// it, so nudging it re-runs `reconcile_region` over the *same* trees —
/// `to_ui_node` then rasterises the preem nodes from their advanced instances.
///
/// ## Why this is per-scope and not a blanket nudge
///
/// A nudge is not free downstream, and it is not free for the *other* plugins in
/// the region either. `Reconciler::render` has no descriptor-equality
/// short-circuit, so every `Pixels` node in a re-mapped mailbox reaches
/// `hytte-ui`'s `PixelSurface::set_pixels_shared` on every nudge. Since #907
/// the setter compares against the last accepted frame and skips the
/// `glib::Bytes` + `gdk::MemoryTexture` + `queue_draw` when the frame is
/// unchanged; since #927 that compare is an `Arc::ptr_eq` for a shared preem
/// frame rather than a byte-for-byte scan, but the guard is still per-surface
/// and per-call — it does not stop the call from happening, only its GTK cost
/// when nothing moved. This per-scope targeting is the guard that stops the
/// call from happening at all: without it, nudging every bar mailbox because
/// *something somewhere* animated would still walk every `Pixels` node of
/// every plugin chip on every monitor, every frame, legacy self-rasterising
/// plugins included, and run the setter's compare on each — a pointer check
/// for a shared preem frame now rather than a full byte scan, but still a
/// call and a comparison that this targeting skips entirely. Since #897 that
/// fan-out runs at the display's refresh rather than at 20 Hz, so the
/// targeting matters *more*, not less.
///
/// [`preem_render::advance_scopes`] therefore names the scopes that moved, and a
/// mailbox is nudged only when it actually carries one of their plugins.
/// Visibility still gates on top of that: a sidebar region only while some
/// monitor's sidebar is open (#288's aggregate), the panel mailbox only when the
/// moved panel belongs to the plugin whose panel is on screen.
///
/// The remaining over-repaint is within a region: a nudge re-maps every card in
/// the mailbox, not just the mover's. Splitting that needs a per-plugin mailbox
/// or a descriptor diff in `hytte-ui`, neither of which is this PR.
fn request_preem_repaint(moved: &[Scope]) {
    if moved.is_empty() {
        return;
    }
    let cards: HashSet<&str> = moved
        .iter()
        .filter(|scope| scope.role() == Role::Card)
        .map(Scope::plugin_id)
        .collect();
    let sidebar_visible = slot_visible_mutable().get();
    registry::with(|r| {
        let handles = r
            .get::<PluginHandles>()
            .expect("plugins::service() not registered");
        if !cards.is_empty() {
            for mailbox in [&handles.bar_left, &handles.bar_center, &handles.bar_right] {
                request_remap_holding(mailbox, &cards);
            }
            if sidebar_visible {
                for mailbox in [
                    &handles.sidebar_lead,
                    &handles.sidebar_top,
                    &handles.sidebar_bottom,
                ] {
                    request_remap_holding(mailbox, &cards);
                }
            }
        }
        // The panel mailbox carries every plugin's panel tree but only the
        // on-screen selections are painted, so a moved panel scope for any other
        // plugin would repaint nothing. Read the selections out and drop their
        // guards before taking the mailbox's write lock.
        //
        // **The union of both selections** since #1010: the drawer's
        // (`active_panel_id`) and the dialog overlay's (`dialog_panel_id`). They
        // are independent handles and can name two different plugins at once, so
        // reading only the drawer's would leave a panel that is on screen *only*
        // in the dialog — the ordinary case, since a sidebar card's page opens
        // there and the drawer is then closed — with its preem animations frozen.
        let on_screen = panel_selections(handles);
        if !on_screen.is_empty()
            && moved
                .iter()
                .any(|scope| scope.role() == Role::Panel && on_screen.shows(scope.plugin_id()))
        {
            request_remap(&handles.panels);
        }
    });
}

/// [`request_preem_repaint_all`], deferred and guarded — the *failure* path.
///
/// Two differences from the accent path, both forced by where this is called
/// from (`preem_gl`'s context-failure hook):
///
/// * **Guarded**, because a context can fail before or without a live host —
///   and in a hermetic test, where there are no mailboxes to re-map and the
///   `expect` below would be a panic rather than a diagnosis.
/// * **Deferred to idle**, because the caller is inside a `GtkGLArea`
///   `realize`/`render` handler. Re-mapping a widget tree from there would
///   reconcile widgets — creating and destroying them — in the middle of GTK
///   rendering one.
pub(super) fn request_preem_repaint_all_when_live() {
    #[cfg(test)]
    REPAINT_REQUESTS.with(|c| c.set(c.get() + 1));
    let live = registry::with(|r| r.get::<PluginHandles>().is_some());
    if !live {
        return;
    }
    glib::idle_add_local_once(request_preem_repaint_all);
}

#[cfg(test)]
thread_local! {
    /// Times [`request_preem_repaint_all_when_live`] has been called on this
    /// thread (#1253; PR #1243 review, NEW LOW B).
    ///
    /// This is the **shared callee** two `preem_gl` hooks call for the
    /// re-map — the pre-existing context-failure hook and #1232's
    /// build-refusal hook (`on_build_refused`) — so counting calls here pins
    /// the nudge for both at once, without needing a call-site-shaped seam
    /// for a hook that has two call sites (the PR's own objection to pinning
    /// just one of them). It counts the *call*, not the mailbox write the
    /// deferred `glib::idle_add_local_once` performs: what a deletion here
    /// removes is the request, and a hermetic test has no main loop pumping
    /// the idle queue to observe the write anyway.
    static REPAINT_REQUESTS: Cell<u32> = const { Cell::new(0) };
}

/// How many times [`request_preem_repaint_all_when_live`] has been called on
/// this thread. `#[cfg(test)]` only — nothing shipped reads it.
#[cfg(test)]
pub(super) fn repaint_requests() -> u32 {
    REPAINT_REQUESTS.with(Cell::get)
}

/// Re-map every mount mailbox, whoever is in it — the accent path.
///
/// A skin change re-tints *every* shell-rendered preem surface at once
/// ([`tint_in_process_surfaces`] drops all the cached frames), so there is no
/// subset to narrow to and the per-scope targeting above would only cost a
/// comparison. Rare (an accent or color-scheme change), unlike an animation tick.
fn request_preem_repaint_all() {
    let sidebar_visible = slot_visible_mutable().get();
    registry::with(|r| {
        let handles = r
            .get::<PluginHandles>()
            .expect("plugins::service() not registered");
        for mailbox in [&handles.bar_left, &handles.bar_center, &handles.bar_right] {
            request_remap(mailbox);
        }
        if sidebar_visible {
            for mailbox in [
                &handles.sidebar_lead,
                &handles.sidebar_top,
                &handles.sidebar_bottom,
            ] {
                request_remap(mailbox);
            }
        }
        // The union of the drawer's and the dialog's selections (#1010), for
        // [`request_preem_repaint`]'s reason: a re-tint has to reach a panel
        // that is on screen only in the dialog.
        if !panel_selections(handles).is_empty() {
            request_remap(&handles.panels);
        }
    });
}

/// Which plugins' panel trees are on screen right now: the drawer's selection,
/// the dialog overlay's, or both (#1010 §2.1).
///
/// A pair of `Option`s rather than a `HashSet`, because this is read on **every
/// animation tick** — i.e. every preem frame — and a set would allocate a table
/// plus up to two `String`s there for a membership test over at most two
/// entries (#1361 review, LOW). The pre-#1010 code cloned one `Option<String>`;
/// this clones two and allocates nothing else.
///
/// Since #1427 it is also the value the page-visibility push is computed from:
/// [`install_page_publisher`] sends it to every connection, and each one asks
/// [`shows`](Self::shows) of its own id. That is why it is `pub(super)` and
/// comparable — the per-connection task keeps no notion of "on screen" of its
/// own, so it cannot drift from the repaint path's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PanelSelections {
    drawer: Option<String>,
    dialog: Option<String>,
}

impl PanelSelections {
    /// The selections from the three handles' values: the drawer's
    /// `active_panel_id`, whether a drawer is showing its plugin page at all
    /// (`drawer_panel_shown`), and the dialog's `dialog_panel_id`.
    ///
    /// The drawer's selection counts **only while `drawer_shown`** (#1427).
    /// `active_panel_id` names the plugin the drawer's plugin child renders, and
    /// a drawer that switches from that child to a built-in page — a keybind's
    /// `open-page`, a plugin's `OpenPage(<built-in>)` — leaves it set; a close
    /// after that switch leaves it set for good, since `modal`'s retract only
    /// clears it when the page it closes is a plugin one. Read bare, it would
    /// keep a page "on screen" that nobody can see. The dialog needs no such
    /// gate: every way it goes down clears its selection.
    pub(super) fn new(drawer: Option<String>, drawer_shown: bool, dialog: Option<String>) -> Self {
        Self {
            drawer: drawer.filter(|_| drawer_shown),
            dialog,
        }
    }

    /// Nothing is on screen — neither surface has a plugin selected.
    fn is_empty(&self) -> bool {
        self.drawer.is_none() && self.dialog.is_none()
    }

    /// Whether `plugin_id`'s panel is the one on screen in either surface —
    /// the drawer **or** the dialog, which between them cover every monitor
    /// (each selection is one process-wide value, and `modal` sets the drawer's
    /// shown flag while a drawer on *any* monitor shows a plugin page).
    pub(super) fn shows(&self, plugin_id: &str) -> bool {
        self.drawer.as_deref() == Some(plugin_id) || self.dialog.as_deref() == Some(plugin_id)
    }
}

/// Read the panel selections at once.
///
/// The one place the handles are read together, so the callers above cannot
/// drift into disagreeing about what "a panel is showing" means — and since
/// #1427 [`page_selections_signal`] builds the same value through the same
/// [`PanelSelections::new`]. Returns owned ids with every guard already dropped
/// — every caller goes on to take the `panels` mailbox's write lock, and holding
/// a `Mutable`'s read guard across that is the deadlock shape [`request_remap`]
/// documents.
fn panel_selections(handles: &PluginHandles) -> PanelSelections {
    let drawer_shown = handles.drawer_panel_shown.get();
    // Not cloned when it cannot count — this runs on every animation tick.
    let drawer = if drawer_shown {
        handles.active_panel_id.lock_ref().clone()
    } else {
        None
    };
    let dialog = handles.dialog_panel_id.lock_ref().clone();
    PanelSelections::new(drawer, drawer_shown, dialog)
}

// ── Page visibility (#1427): the plugin's own page, on the wire ──────────────

/// The three handles [`panel_selections`] reads, as one signal: a change to
/// any of them re-emits the combined [`PanelSelections`].
///
/// The returned signal borrows nothing (`+ use<>`: `signal_cloned` hands back an
/// owned, `Arc`-backed signal), so it outlives the registry borrow it is built
/// in.
pub(super) fn page_selections_signal(
    active_panel_id: &Mutable<Option<String>>,
    drawer_panel_shown: &Mutable<bool>,
    dialog_panel_id: &Mutable<Option<String>>,
) -> impl Signal<Item = PanelSelections> + use<> {
    map_ref! {
        let drawer = active_panel_id.signal_cloned(),
        let shown = drawer_panel_shown.signal(),
        let dialog = dialog_panel_id.signal_cloned() =>
        PanelSelections::new(drawer.clone(), *shown, dialog.clone())
    }
}

/// Hand every selection the GTK side settles on to `publish`, for the life of
/// the process.
///
/// **The single seam for every close path.** The drawer's selection is written
/// from `modal`'s open, swap, retract and teardown paths, its shown flag from
/// `modal`'s `recompute_gates` after each of them, and the dialog's selection
/// from every way the dialog goes up or down (`overlays::dialog`'s one
/// `publish_dismissal`). Subscribing to the handles themselves, rather than
/// hooking each writer, means a close path added later reaches the push
/// without anyone remembering to wire it.
///
/// **A GTK-side loop, so one GTK turn is one value.** A handler that clears the
/// drawer and fills the dialog in one go (or the reverse) writes twice before
/// this loop is polled again, and the signal hands over only the settled
/// result. A task on the tokio side subscribing the `Mutable`s directly could
/// be woken between the two writes and tell a plugin whose page never left the
/// screen that it had.
///
/// Generic over `publish` so a test can record every value the loop emits;
/// [`install_page_publisher`] passes [`publish_page_selections`].
pub(super) async fn drive_page_selections(
    selections: impl Signal<Item = PanelSelections>,
    mut publish: impl FnMut(PanelSelections),
) {
    let mut selections = std::pin::pin!(selections);
    while let Some(next) = std::future::poll_fn(|cx| selections.as_mut().poll_change(cx)).await {
        publish(next);
    }
}

/// Put `next` on the page channel if it differs from what is there — so a
/// re-selection of the same plugin (the dialog's same-plugin re-open, a drawer
/// re-show) wakes no connection. Returns whether it sent.
pub(super) fn publish_page_selections(
    tx: &watch::Sender<PanelSelections>,
    next: PanelSelections,
) -> bool {
    tx.send_if_modified(|current| {
        if *current == next {
            false
        } else {
            *current = next;
            true
        }
    })
}

/// Subscribe [`drive_page_selections`] to the production handles. Called once
/// from [`super::install`], on the GTK main thread — a plain `spawn_local` for
/// the process lifetime, like [`install_scope_releaser`] and for the same
/// reason: it holds no widget, and anchoring it to one would give it a
/// monitor-shaped lifetime.
pub(super) fn install_page_publisher() {
    let (selections, tx) = registry::with(|r| {
        let handles = r
            .get::<PluginHandles>()
            .expect("plugins::service() not registered");
        (
            page_selections_signal(
                &handles.active_panel_id,
                &handles.drawer_panel_shown,
                &handles.dialog_panel_id,
            ),
            handles.page_tx.clone(),
        )
    });
    glib::MainContext::default().spawn_local(drive_page_selections(selections, move |next| {
        publish_page_selections(&tx, next);
    }));
}

/// [`request_remap`], but only if `mailbox` actually holds a render for one of
/// `movers` — the plugins whose renderer instances just advanced.
pub(super) fn request_remap_holding(mailbox: &Mutable<Vec<SlotRender>>, movers: &HashSet<&str>) {
    let holds = {
        let list = mailbox.lock_ref();
        list.iter()
            .any(|render| movers.contains(render.plugin_id.as_str()))
    };
    if !holds {
        return;
    }
    let mut guard = mailbox.lock_mut();
    let _ = guard.as_mut_slice();
}

/// Notify a render mailbox's subscribers without changing its contents.
///
/// `Mutable`'s write guard only arms its wake-on-drop once something goes
/// through `DerefMut`, so the deliberately-inert `as_mut_slice` below is what
/// turns this into a repaint request rather than a silent no-op. The read probe
/// runs in its own statement so its guard is released before the write lock is
/// taken (holding both would deadlock the `RwLock`).
pub(super) fn request_remap(mailbox: &Mutable<Vec<SlotRender>>) {
    let empty = mailbox.lock_ref().is_empty();
    if empty {
        return;
    }
    let mut guard = mailbox.lock_mut();
    let _ = guard.as_mut_slice();
}

// ── Slot visibility (#288): OR of every monitor's sidebar open flag ───────────

thread_local! {
    /// GTK-thread-only per-monitor **left** sidebar open flag, keyed by
    /// connector. The OR across its values is the `visible` bool pushed to every
    /// connected plugin mounted on the left sidebar: a plugin's card mirrors onto
    /// **every** monitor's sidebar region, so it is "visible" while any one
    /// sidebar is open. Fed by `sidebar.rs` through [`set_sidebar_visibility`]
    /// (open/close) and [`forget_sidebar_visibility`] (hot-unplug).
    static SLOT_VISIBILITY_BY_MONITOR: RefCell<HashMap<String, bool>> =
        RefCell::new(HashMap::new());

    /// The same map for the **right** sidebar (#1158/#1160, closing the #1221
    /// review's LOW 5). Deliberately a second map rather than a side-qualified
    /// key in the one above: the two aggregates are consumed separately (a
    /// right-mounted plugin's `SlotVisible` follows *this* one), and a shared map
    /// would have to be filtered at every read anyway.
    ///
    /// Why a second aggregate at all: a plugin is told its card is on screen so
    /// it can park pollers while it is not. A card mounted on the right sidebar
    /// is not on screen because the *left* one opened, and before #1160 it was
    /// told it was — the left aggregate was the only one there was.
    static SLOT_VISIBILITY_RIGHT_BY_MONITOR: RefCell<HashMap<String, bool>> =
        RefCell::new(HashMap::new());

    /// Where the plugin whose page is up in the **dialog overlay** is mounted
    /// (#1010 §4), or `None` while no dialog is open.
    ///
    /// The dialog's contribution to the two slot-visibility aggregates. Without
    /// it a sidebar plugin whose page the user opened — which *closes* nothing
    /// but is routinely looked at with the sidebar shut — would be told its slot
    /// is invisible and park the very poller feeding the page on screen.
    ///
    /// A `Mount` rather than a bare `bool` so the contribution lands on the side
    /// the plugin actually mounts on: the two aggregates have been separate since
    /// #1160 precisely so a right-mounted card is not told it is visible because
    /// the *left* sidebar opened, and a global dialog flag would re-open that
    /// hole from the other end. A bar mount cannot appear here (the routing rule
    /// sends a bar chip's page to the drawer), and if one ever did it would
    /// contribute to neither side — which is correct: a bar chip is always
    /// visible anyway and its `SlotVisible` is a constant `true`.
    static DIALOG_MOUNT: Cell<Option<Mount>> = const { Cell::new(None) };

    /// The same aggregate as a GTK-side `Mutable`, so the *binary* can gate its
    /// own pollers on plugin-card visibility the way a plugin gates its own
    /// (#840). The wire push travels by `watch` to the tokio per-conn tasks;
    /// this mirror travels by signal to `main.rs`, which needs the value as an
    /// `impl Signal` to fold into the mpris position gate. Written only by
    /// [`publish_visibility`], so the two can't disagree.
    static SLOT_VISIBLE: Mutable<bool> = Mutable::new(false);
}

/// The slot-visibility aggregate as an owned [`Mutable`] — `true` while any
/// monitor's sidebar is open. Owned (not an `impl Signal` accessor) for the
/// reason [`crate::components::visibility_gate::GateRegistry::mutable`] spells
/// out: a `&self`-free `'static` signal is what the wiring site needs.
pub(super) fn slot_visible_mutable() -> Mutable<bool> {
    SLOT_VISIBLE.with(Clone::clone)
}

/// Test seam: set what [`slot_visible_mutable`] reads, as [`publish_visibility`]
/// would, without a registered `PluginHandles`. Lets `modal`'s gate tests
/// drive the sidebar arm of the mpris gate (#1667 item 4).
#[cfg(all(test, feature = "system-tests"))]
pub(crate) fn set_slot_visible_for_test(visible: bool) {
    slot_visible_mutable().set(visible);
}

/// A plugin's card is visible iff **any** monitor's sidebar is open — the card
/// mirrors onto every monitor's sidebar region, so one open sidebar shows it.
/// (An empty map — no monitors tracked yet — is not visible.)
pub(super) fn any_sidebar_open(open_by_monitor: &HashMap<String, bool>) -> bool {
    open_by_monitor.values().any(|&open| open)
}

/// Record `monitor_key`'s open flag in `map`, returning the new OR-aggregate.
/// Pure so the hot-plug aggregation is unit-testable without the registry.
pub(super) fn apply_open(map: &mut HashMap<String, bool>, monitor_key: &str, open: bool) -> bool {
    map.insert(monitor_key.to_owned(), open);
    any_sidebar_open(map)
}

/// Drop `monitor_key` from `map` (hot-unplug), returning the new OR-aggregate —
/// so a disappearing monitor that held the only open sidebar flips it to `false`.
/// Pure, for the same reason as [`apply_open`].
pub(super) fn apply_forget(map: &mut HashMap<String, bool>, monitor_key: &str) -> bool {
    map.remove(monitor_key);
    any_sidebar_open(map)
}

/// Record a monitor's sidebar open-state and, if the OR-aggregate changed, push
/// the new [`HostMsg::SlotVisibility`](hytte_plugin_proto::HostMsg::SlotVisibility)
/// to every connected plugin. Called from `sidebar.rs` on each open/close edge.
/// GTK-thread-only.
pub fn set_sidebar_visibility(monitor_key: &str, open: bool) {
    let visible =
        SLOT_VISIBILITY_BY_MONITOR.with(|m| apply_open(&mut m.borrow_mut(), monitor_key, open));
    publish_visibility(visible || dialog_feeds_left(dialog_mount()));
}

/// Forget a monitor's sidebar on hot-unplug and push the recomputed aggregate.
/// The disappearing monitor's flag leaves the OR, so if it held the only open
/// sidebar `visible` correctly drops to `false`. GTK-thread-only.
pub fn forget_sidebar_visibility(monitor_key: &str) {
    let visible =
        SLOT_VISIBILITY_BY_MONITOR.with(|m| apply_forget(&mut m.borrow_mut(), monitor_key));
    publish_visibility(visible || dialog_feeds_left(dialog_mount()));
}

/// [`set_sidebar_visibility`] for the **right** sidebar (#1160). Same
/// aggregation, its own map and its own watch channel, so only right-mounted
/// plugins see this edge. GTK-thread-only.
pub fn set_sidebar_right_visibility(monitor_key: &str, open: bool) {
    let visible = SLOT_VISIBILITY_RIGHT_BY_MONITOR
        .with(|m| apply_open(&mut m.borrow_mut(), monitor_key, open));
    publish_right_visibility(visible || dialog_feeds_right(dialog_mount()));
}

/// [`forget_sidebar_visibility`] for the **right** sidebar (#1160).
/// GTK-thread-only.
pub fn forget_sidebar_right_visibility(monitor_key: &str) {
    let visible =
        SLOT_VISIBILITY_RIGHT_BY_MONITOR.with(|m| apply_forget(&mut m.borrow_mut(), monitor_key));
    publish_right_visibility(visible || dialog_feeds_right(dialog_mount()));
}

/// Record which plugin (by its mount) has its page up in the dialog overlay, and
/// republish both slot-visibility aggregates (#1010 §4). `None` on dismiss.
/// GTK-thread-only, like the four sidebar entry points above.
///
/// One more contributor to the same OR, not a second notion of visibility: a
/// plugin still sees one bool with the same edges it saw before, plus `true`
/// while its own page is up in the dialog. Per-plugin scoping would be a
/// different feature and is deliberately not proposed (spec §4 / §9).
///
/// Both sides are republished on every call, not just the one the mount names,
/// so a dialog *closing* lowers whichever aggregate it had been holding up
/// without the caller having to remember which side that was. The publishers
/// dedupe (`send_if_changed`), so the untouched side costs nothing.
pub fn set_dialog_visibility(mount: Option<Mount>) {
    DIALOG_MOUNT.with(|m| m.set(mount));
    let left = SLOT_VISIBILITY_BY_MONITOR.with(|m| any_sidebar_open(&m.borrow()));
    publish_visibility(left || dialog_feeds_left(mount));
    let right = SLOT_VISIBILITY_RIGHT_BY_MONITOR.with(|m| any_sidebar_open(&m.borrow()));
    publish_right_visibility(right || dialog_feeds_right(mount));
}

/// The mount of the plugin whose page is up in the dialog overlay, if any.
fn dialog_mount() -> Option<Mount> {
    DIALOG_MOUNT.with(Cell::get)
}

/// Whether a dialog showing a plugin mounted at `dialog` makes the **left**
/// sidebar's aggregate visible. Pure, so the nine-mount table is testable
/// without a registry.
pub(super) fn dialog_feeds_left(dialog: Option<Mount>) -> bool {
    matches!(
        dialog,
        Some(Mount::SidebarLead | Mount::SidebarTop | Mount::SidebarBottom)
    )
}

/// [`dialog_feeds_left`] for the **right** sidebar's aggregate (#1160's split:
/// a left-mounted card is not on screen because a right-mounted one's page is).
pub(super) fn dialog_feeds_right(dialog: Option<Mount>) -> bool {
    matches!(
        dialog,
        Some(Mount::SidebarRightLead | Mount::SidebarRightTop | Mount::SidebarRightBottom)
    )
}

/// Push `visible` on the watch channel, but only when it differs from the last
/// published value (`send_if_modified`) — so redundant open/close churn on one
/// monitor while another stays open doesn't wake the per-conn tasks. Latest-wins
/// is fine either way (it's state, not a one-shot event).
///
/// Also updates the [`SLOT_VISIBLE`] GTK-side mirror, on the same
/// only-when-changed rule and from this one place, so the binary's own gate
/// (#840) can never disagree with what the plugins were told.
fn publish_visibility(visible: bool) {
    let mirror = slot_visible_mutable();
    if mirror.get() != visible {
        mirror.set(visible);
    }
    registry::with(|r| {
        send_if_changed(
            &r.get::<PluginHandles>()
                .expect("plugins::service() not registered")
                .visibility_tx,
            visible,
        );
    });
}

/// [`publish_visibility`] for the **right** sidebar's aggregate (#1160).
///
/// Deliberately does **not** touch [`SLOT_VISIBLE`]: that mirror exists so the
/// *binary* can gate its own pollers on plugin-card visibility (#840), and every
/// consumer of it — `main.rs`'s mpris position gate — is a left-sidebar card.
/// Folding the right side into it would park nothing extra and unpark the
/// left's pollers whenever an unrelated right-hand card came on screen.
fn publish_right_visibility(visible: bool) {
    registry::with(|r| {
        send_if_changed(
            &r.get::<PluginHandles>()
                .expect("plugins::service() not registered")
                .visibility_right_tx,
            visible,
        );
    });
}

/// Publish on a watch channel only when the value actually changes, so
/// redundant open/close churn on one monitor while another stays open doesn't
/// wake the per-conn tasks. Shared by both sides' publishers so they cannot
/// drift apart.
fn send_if_changed(tx: &watch::Sender<bool>, visible: bool) {
    let changed = tx.send_if_modified(|current| {
        if *current == visible {
            false
        } else {
            *current = visible;
            true
        }
    });
    #[cfg(test)]
    if changed {
        VISIBILITY_EDGES.with(|c| c.set(c.get() + 1));
    }
    #[cfg(not(test))]
    let _ = changed;
}

#[cfg(test)]
thread_local! {
    /// How many times a slot-visibility aggregate actually **changed** on this
    /// thread (#1361 review, HIGH-2).
    ///
    /// Counted where the change is emitted, because a `watch` **receiver cannot
    /// see a flap**: `borrow_and_update` is latest-value, and a
    /// `true → false → true` sequence between two polls coalesces into one
    /// `has_changed()` reading `true`. That is exactly the class commit 2 fixed
    /// — a rebuild that published the dismissal on its way — so the tests that
    /// existed for §4 could not have caught it by construction. This counter can:
    /// the rule is that a re-open publishes **zero** edges and a real dismissal
    /// publishes **one**.
    static VISIBILITY_EDGES: Cell<u32> = const { Cell::new(0) };
}

/// How many slot-visibility edges have been published on this thread.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) fn visibility_edges() -> u32 {
    VISIBILITY_EDGES.with(Cell::get)
}

/// Zero the edge counter before a test's own sequence.
#[cfg(all(test, feature = "system-tests"))]
pub(crate) fn reset_visibility_edges() {
    VISIBILITY_EDGES.with(|c| c.set(0));
}

// ── #906 item 1: `request_preem_repaint` end-to-end, not just its predicate ──

/// Colocated with this module (via `#[path]`, so the file sits beside
/// `pump.rs` as `pump_tests.rs` rather than under a `pump/` subdirectory —
/// the default resolution for a `mod` declared from a non-`mod.rs` file)
/// rather than folded into `super::tests`: [`request_preem_repaint`] is
/// private to this module, and `super::tests` is a different builder's lane
/// while #906 is split across two PRs.
#[cfg(test)]
#[path = "pump_tests.rs"]
mod pump_tests;

/// [`to_clock_state`]'s two fields against literal bytes (#1695): `iso` is a
/// plugin-protocol string, so it must read exactly as chrono's `to_rfc3339()`
/// wrote it.
#[cfg(test)]
mod clock_state_tests {
    use super::*;

    /// 2026-07-11T13:49:00Z.
    const UNIX: i64 = 1_783_777_740;

    const CEST: i32 = 2 * 3600;

    /// `unix` plus `nanos`, on a clock `offset` seconds east of UTC.
    fn zoned(unix: i64, nanos: i32, offset: i32) -> jiff::ZonedDateTime {
        jiff::Timestamp::new(unix, nanos)
            .expect("in range")
            .to_zoned_datetime(
                jiff::tz::Offset::from_seconds(offset)
                    .expect("a valid offset")
                    .to_time_zone(),
            )
    }

    fn iso(nanos: i32, offset: i32) -> String {
        to_clock_state(&zoned(UNIX, nanos, offset)).iso
    }

    /// The fraction is absent at zero, else the shortest of 3, 6 or 9 digits
    /// that is exact. jiff alone writes the trimmed form (`.1`, `.12`,
    /// `.123456`), which a plugin comparing strings would see change.
    #[test]
    fn iso_pads_the_fraction_to_3_6_or_9_digits_like_chrono() {
        for (written, nanos, expected) in [
            ("0", 0, "2026-07-11T15:49:00+02:00"),
            (".1", 100_000_000, "2026-07-11T15:49:00.100+02:00"),
            (".12", 120_000_000, "2026-07-11T15:49:00.120+02:00"),
            (".120", 120_000_000, "2026-07-11T15:49:00.120+02:00"),
            (".123", 123_000_000, "2026-07-11T15:49:00.123+02:00"),
            (".1234", 123_400_000, "2026-07-11T15:49:00.123400+02:00"),
            (".123456", 123_456_000, "2026-07-11T15:49:00.123456+02:00"),
            (
                ".123456000",
                123_456_000,
                "2026-07-11T15:49:00.123456+02:00",
            ),
            (
                ".1234567",
                123_456_700,
                "2026-07-11T15:49:00.123456700+02:00",
            ),
            (
                ".123456789",
                123_456_789,
                "2026-07-11T15:49:00.123456789+02:00",
            ),
            (".000000001", 1, "2026-07-11T15:49:00.000000001+02:00"),
            // Leading zeros, at each width.
            (".012", 12_000_000, "2026-07-11T15:49:00.012+02:00"),
            (".000012", 12_000, "2026-07-11T15:49:00.000012+02:00"),
            (".000000012", 12, "2026-07-11T15:49:00.000000012+02:00"),
        ] {
            assert_eq!(iso(nanos, CEST), expected, "fraction {written}");
        }
    }

    /// The offset is always `±HH:MM`: UTC is `+00:00`, never `Z`; a negative
    /// or a quarter-hour offset keeps its sign and minutes; and the wall clock
    /// is the zone's.
    #[test]
    fn iso_writes_the_offset_as_signed_hours_and_minutes() {
        assert_eq!(iso(0, 0), "2026-07-11T13:49:00+00:00");
        // Newfoundland, standard time.
        let newfoundland = -(3 * 3600 + 30 * 60);
        assert_eq!(iso(0, newfoundland), "2026-07-11T10:19:00-03:30");
        assert_eq!(
            iso(500_000_000, newfoundland),
            "2026-07-11T10:19:00.500-03:30"
        );
        // Nepal.
        assert_eq!(iso(0, 5 * 3600 + 45 * 60), "2026-07-11T19:34:00+05:45");
        // The extremes, a date either side.
        assert_eq!(iso(0, 14 * 3600), "2026-07-12T03:49:00+14:00");
        assert_eq!(iso(0, -12 * 3600), "2026-07-11T01:49:00-12:00");
    }

    /// An offset with seconds is rounded to the minute in the label, as chrono
    /// did, while the wall clock keeps the exact offset: at Monrovia's old
    /// −00:44:30 the clock reads 13:04:30 and the offset −00:45. A negative
    /// offset that rounds to zero keeps its sign, as chrono's did.
    #[test]
    fn iso_rounds_an_offset_with_seconds_to_the_minute() {
        assert_eq!(iso(0, -(44 * 60 + 30)), "2026-07-11T13:04:30-00:45");
        assert_eq!(iso(0, 29), "2026-07-11T13:49:29+00:00");
        assert_eq!(iso(0, 30), "2026-07-11T13:49:30+00:01");
        assert_eq!(iso(0, -29), "2026-07-11T13:48:31-00:00");
    }

    #[test]
    fn unix_is_whole_seconds_floored() {
        assert_eq!(to_clock_state(&zoned(UNIX, 999_999_999, CEST)).unix, UNIX);
        // 1969-12-31T23:59:59.5Z: floored to −1, where jiff's `as_second()`
        // alone says 0.
        let state = to_clock_state(&zoned(-1, 500_000_000, 0));
        assert_eq!(state.unix, -1);
        assert_eq!(state.iso, "1969-12-31T23:59:59.500+00:00");
    }

    /// The edges the tables above leave out, against literal bytes:
    /// chrono's own `to_rfc3339()` and `timestamp()` for each instant,
    /// printed by one last run of the differential that held a grid of
    /// instants, offsets and fractions to them until #1698. The leap day and
    /// the epoch, each read from a zone west of it (the date before); the
    /// year 0 (`0000`) and the year −1 west of it (`-0001`, four digits and a
    /// sign, where jiff's `%Y` writes `-001`); a year of −998 (`-0998`);
    /// rounding either side of each edge (−00:44:29 is `-00:44`, ±00:00:30
    /// and ±00:00:31 are `±00:01`, +05:30:29 is `+05:30`); and an offset
    /// that rounds to 24:00, which is held at `±23:59` as chrono's was.
    #[test]
    fn iso_and_unix_at_the_edges_match_the_chrono_bytes() {
        for ((unix, nanos, offset), (iso, unix_out)) in [
            (
                (951_782_400, 0, 0),
                ("2000-02-29T00:00:00+00:00", 951_782_400),
            ),
            (
                (951_782_400, 0, -3600),
                ("2000-02-28T23:00:00-01:00", 951_782_400),
            ),
            ((0, 0, 0), ("1970-01-01T00:00:00+00:00", 0)),
            ((0, 0, -1800), ("1969-12-31T23:30:00-00:30", 0)),
            (
                (-1, 999_999_999, 0),
                ("1969-12-31T23:59:59.999999999+00:00", -1),
            ),
            (
                (-1, 1, 3600),
                ("1970-01-01T00:59:59.000000001+01:00", -1),
            ),
            (
                (-62_167_219_200, 0, 0),
                ("0000-01-01T00:00:00+00:00", -62_167_219_200),
            ),
            (
                (-62_167_219_200, 0, -3600),
                ("-0001-12-31T23:00:00-01:00", -62_167_219_200),
            ),
            (
                (-62_167_219_200, 123_456_789, 19_829),
                ("0000-01-01T05:30:29.123456789+05:30", -62_167_219_200),
            ),
            (
                (-93_660_000_000, 0, 0),
                ("-0998-01-13T05:20:00+00:00", -93_660_000_000),
            ),
            (
                (-93_660_000_000, 500_000_000, -86_399),
                ("-0998-01-12T05:20:01.500-23:59", -93_660_000_000),
            ),
            ((UNIX, 0, -2669), ("2026-07-11T13:04:31-00:44", UNIX)),
            ((UNIX, 0, -31), ("2026-07-11T13:48:29-00:01", UNIX)),
            ((UNIX, 0, -30), ("2026-07-11T13:48:30-00:01", UNIX)),
            ((UNIX, 0, 31), ("2026-07-11T13:49:31+00:01", UNIX)),
            ((UNIX, 0, 19_829), ("2026-07-11T19:19:29+05:30", UNIX)),
            ((UNIX, 0, 86_370), ("2026-07-12T13:48:30+23:59", UNIX)),
            ((UNIX, 0, 86_399), ("2026-07-12T13:48:59+23:59", UNIX)),
            ((UNIX, 0, -86_370), ("2026-07-10T13:49:30-23:59", UNIX)),
            ((UNIX, 0, -86_399), ("2026-07-10T13:49:01-23:59", UNIX)),
            (
                (UNIX, 999_999_999, -86_399),
                ("2026-07-10T13:49:01.999999999-23:59", UNIX),
            ),
            (
                (UNIX, 1_000, 86_399),
                ("2026-07-12T13:48:59.000001+23:59", UNIX),
            ),
        ] {
            let state = to_clock_state(&zoned(unix, nanos, offset));
            assert_eq!(
                (state.iso.as_str(), state.unix),
                (iso, unix_out),
                "unix {unix}, nanos {nanos}, offset {offset}"
            );
        }
    }
}

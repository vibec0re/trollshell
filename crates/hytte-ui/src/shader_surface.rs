//! `ShaderSurface` — a `gtk::GLArea` subclass that runs a **plugin-supplied**
//! fragment shader over a **plugin-supplied** data buffer, for the reconciler's
//! [`Node::Shader`](crate::widget_tree::Node::Shader) (#893).
//!
//! # How it differs from [`GlSurface`](crate::gl_surface)
//!
//! `GlSurface` draws a pipeline the *host* registered: several passes of
//! `&'static str` GLSL over a ping-pong accumulator, named by a
//! [`GlProgram`](crate::gl_surface::GlProgram) key. Everything about it is known
//! at compile time except the uniforms.
//!
//! This one is the opposite. There is exactly **one** pass, it writes straight
//! to the screen, it carries no accumulator and no auxiliary textures — and its
//! fragment source arrives at runtime, as a `String` off a socket. That is the
//! whole reason it is a second widget rather than a mode of the first: the
//! pipeline vocabulary next door is `Copy` and `'static` by design, and making
//! it own runtime strings would push an allocation and a lifetime into the arm
//! that draws the shell's own chips sixty times a second.
//!
//! # Compile once, upload per frame
//!
//! The issue's own framing, and the property everything here is arranged
//! around: **the source is compiled once and the program is kept; a frame is a
//! data upload.** The cache is keyed by a hash of the assembled source (header +
//! preamble + body) and holds the source itself alongside, so the hash is the
//! fast path and the string compare closes the collision — see
//! `ProgramCache::ensure`. It lives on the *instance* and dies with it: a
//! process-wide cache would have to outlive the GL context that linked its
//! programs, and program objects are not portable across share groups the way a
//! `&'static str` key is.
//!
//! A source that fails to compile is remembered as failed, by the same key, so
//! a broken shader costs **one** compile and one journal line for as long as the
//! plugin keeps sending it — not one per frame. A *changed* source recompiles,
//! synchronously, inside the render callback: there is no window in which the
//! widget is "compiling", so nothing has to hold a previous frame across one.
//!
//! Both of those bounds are per **source**, and each remembers the last
//! `WARNED_SOURCES`/`FAILED_SOURCES` of them — the same number, fed in the
//! same order, so a source that leaves one leaves the other. A one-entry latch
//! let two broken sources alternating write a line every frame (#968's second
//! review) and — until #1180 item 2, which is the same defect one field over —
//! recompile every frame too. The case neither bounds is a plugin that
//! *generates* its body wrongly, producing a fresh key every frame: that writes
//! a line and pays a compile per frame, by construction, and no cache keyed on
//! the source can help it. Stated rather than left as "one line for as long as
//! it keeps sending it", which stopped being the whole truth when the latch
//! grew a bound.
//!
//! # When it repaints
//!
//! On state change, and only on state change — see the
//! [`Node::Shader`](crate::widget_tree::Node::Shader) contract. There is no tick
//! callback here on purpose: a self-driving frame clock would run arbitrary
//! plugin-supplied GPU code at the compositor's rate for as long as the widget
//! is mapped, whether or not anything moved. `u_time` is sampled when a render
//! happens, so a plugin that wants motion pushes data on a timer and gets both.
//!
//! Two things about that clock, both consequences rather than choices, and both
//! stated because a shader author can see them: it **wraps hourly**
//! (`TIME_WRAP_SECS` — an `f32` of unwrapped seconds loses a quarter-second of
//! resolution after a month of uptime), and it **restarts on unmap/remap**,
//! because `origin` is dropped with the GL objects in `unrealize` and a remap is
//! genuinely a new first frame.
//!
//! # Colour: premultiplied, because GTK's is
//!
//! The single pass draws under `Blend::Replace`, which is
//! `glDisable(GL_BLEND)` — the shader's `fragColor` lands verbatim in GTK's own
//! framebuffer, and GSK imports that texture as `GDK_MEMORY_DEFAULT`, i.e.
//! **premultiplied**. So the contract asks a plugin for premultiplied output
//! (`vec4(rgb * a, a)`), and that is a fact about the pipeline rather than a
//! preference: the shell never sees the colour to convert it, and adding a
//! second pass to premultiply would cost a full-surface texture round trip to
//! undo something the author can do in one multiply.
//!
//! Unverified here, and stated as such: this sandbox has no GL, so the claim is
//! read off GDK's memory format rather than off a screenshot.
//! `docs/live-verify.md` carries the check that settles it.
//!
//! # Trust
//!
//! The source is untrusted input in the ordinary sense — it comes off the wire —
//! but **not** in the security sense, and #893 settled that explicitly: the
//! plugin socket is `0600` in a `0700` directory under `$XDG_RUNTIME_DIR`, so
//! anything that can send one of these already runs as the user. There is no
//! validator here, because there is none to have (naga cannot parse GLSL ES at
//! all). What this module does is *hygiene*: it refuses nothing and validates
//! nothing, and the host — `trollshell`'s `plugins::shader_map` — applies the
//! capability check and the two size caps before a node ever reaches here.
//! A shader that hangs the GPU takes the whole shell with it, which is the same
//! trust the plugin's own native code already has.
//!
//! # Teardown
//!
//! Exactly `GlSurface`'s: the same `GtkGLArea` parent and the same
//! `unrealize` (make the context current, drop every GL object, retire the
//! context in `hytte-gl`, then hand back to GTK), so the same reading of GTK
//! 4.22.4's source applies — a realized area is never finalized, the context
//! is current inside the override only because it calls `make_current`
//! (which can fail), and once `parent_unrealize` runs the context may be
//! destroyed and its address reused. The citations live in
//! [`gl_surface`](crate::gl_surface)'s module docs, under "Teardown, as GTK's
//! source has it" (#1562), and are not repeated here, so a GTK bump has one
//! place to re-check.
//!
//! # Sizing
//!
//! Measured exactly like [`PixelSurface`](crate::PixelSurface) and
//! `GlSurface`: the node's `width`/`height` are the natural size, the minimum
//! is `0` on both axes so CSS can scale it, the height is aspect-locked for the
//! width it is offered, and the draw is letterboxed into the largest
//! natural-aspect rect that fits — through the very same
//! [`fit_rect`](crate::gl_surface) the other two use, so a shader chip and a
//! raster chip of the same shape pad identically instead of one distorting.

use std::cell::{Cell, RefCell};
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;
use std::time::Instant;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use hytte_gl as hgl;

use crate::gl_surface::{GLSL_HEADER, GlValue, abandon_gl, fit_rect};

/// The vertex stage: one attribute-less full-viewport triangle. A plugin never
/// supplies this — the wire contract is fragment-only.
const SHADER_VERT: &str = include_str!("shader_fullscreen.vert");

/// The interface declarations spliced between `GLSL_HEADER` and a plugin's
/// fragment body, and **the versioned half of the contract** documented on
/// [`Node::Shader`](crate::widget_tree::Node::Shader).
///
/// Declared here rather than left to the plugin for two reasons. A body that had
/// to spell out its own `uniform`s would drift from what the host actually sets,
/// silently, one name at a time; and `nix/lint-glsl.py` can splice *this exact
/// text* ahead of a tree-owned `.frag` and compile it, which is what makes the
/// bundled demo's shader a CI-checked artifact rather than a string nobody reads
/// until it is on glass.
///
/// A raw string so the GLSL reads as GLSL — and so the lint's regex has no
/// escapes to undo. Keep it that way.
///
/// Every name here is set on every draw, so a body may read any of them; a body
/// that *re-declares* one is a duplicate-declaration compile error, which is the
/// loud failure rather than a quiet override.
pub const SHADER_PREAMBLE: &str = r"
in vec2 v_uv;
out vec4 fragColor;

uniform float u_time;
uniform vec2 u_resolution;
uniform float u_scale;
uniform sampler2D u_data;
uniform vec2 u_data_size;

uniform vec4 u_bg;
uniform vec4 u_fg;
uniform vec4 u_accent;
uniform vec4 u_success;
uniform vec4 u_warning;
uniform vec4 u_error;
";

/// How the host reads a shader widget's data buffer into `u_data`.
///
/// The `hytte-ui` mirror of `hytte_plugin_proto::wire::ShaderData` — this crate
/// links no proto, so the host maps one onto the other in `wire_map`, which is
/// where every other wire ⇄ reconciler projection lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShaderFormat {
    /// One byte per texel, read in `.r` as `0.0..=1.0`.
    R8,
    /// Four bytes per texel, `[R, G, B, A]`, straight alpha, each `0.0..=1.0`.
    Rgba8,
    /// One little-endian `f32` per texel, read in `.r` verbatim.
    R32f,
}

impl ShaderFormat {
    /// Bytes per texel in the CPU-side buffer.
    #[must_use]
    pub const fn bytes_per_texel(self) -> usize {
        match self {
            Self::R8 => 1,
            Self::Rgba8 | Self::R32f => 4,
        }
    }

    fn as_gl(self) -> hytte_gl::Format {
        match self {
            Self::R8 => hytte_gl::Format::R8,
            Self::Rgba8 => hytte_gl::Format::Rgba8,
            Self::R32f => hytte_gl::Format::R32f,
        }
    }
}

/// Everything one shader render needs: the source, the data, and the host's
/// theme bag.
///
/// Plain data with a derived `PartialEq`, because the reconciler dedups on it —
/// see [`ShaderSurface::set_state`]. The two big fields are `Arc`s so mapping
/// one frame onto a second monitor costs a refcount and settles on a pointer
/// compare.
#[derive(Clone, Debug, PartialEq)]
pub struct ShaderState {
    /// The plugin's fragment **body**, without `#version` and without the
    /// interface declarations — [`SHADER_PREAMBLE`] supplies those.
    pub fragment: Arc<str>,
    /// The data buffer, `data_size.0 * data_size.1 * format.bytes_per_texel()`
    /// bytes. The host validates that before it gets here; a buffer that is
    /// short anyway is zero-padded rather than read past.
    pub data: Arc<[u8]>,
    /// How to read [`data`](Self::data).
    pub format: ShaderFormat,
    /// The data grid, `(width, height)` in texels. Published as `u_data_size`.
    pub data_size: (u32, u32),
    /// The node's integer upscale hint, published as `u_scale`. Never `0` — the
    /// host maps the wire's `0`-means-`1` alias before it gets here.
    pub scale: u32,
    /// The theme colours, applied on every draw. `&'static str` names because
    /// they are the contract's fixed set (`u_bg`, `u_fg`, `u_accent`, the three
    /// status roles); a name the program does not declare resolves to location
    /// `-1`, which GL ignores.
    pub values: Vec<(&'static str, GlValue)>,
}

/// The cache key for one assembled program: a 64-bit hash of the header, the
/// preamble and the body, in that order.
///
/// The header and the preamble are hashed in — not just the body — because they
/// are *part of the source*: a build that changed the dialect or added a uniform
/// while a plugin kept sending the same body must recompile, and keying on the
/// body alone would silently keep the old program for the life of the widget.
fn source_key(fragment: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    GLSL_HEADER.hash(&mut hasher);
    SHADER_PREAMBLE.hash(&mut hasher);
    fragment.hash(&mut hasher);
    hasher.finish()
}

/// The cache key for one refused data-texture allocation: a 64-bit hash of
/// the grid's `(width, height, format)` (#1023 item 1).
///
/// Sibling of [`source_key`], for the same reason: `warned_data` moved from
/// a bare `Cell<bool>` to a [`WarnLatch`] keyed by this, so a **second,
/// differently shaped** refused grid earns its own journal line instead of
/// being silenced by the first — exactly the bug `warned_compile`'s own doc
/// already names, sixteen lines above where `warned_data` is declared
/// (#1020 review, MEDIUM 1).
fn data_key(width: u32, height: u32, format: ShaderFormat) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    width.hash(&mut hasher);
    height.hash(&mut hasher);
    format.hash(&mut hasher);
    hasher.finish()
}

/// The line a driver-refused data upload writes to the journal (#1023 item
/// 4).
///
/// Says the surface **keeps whatever it last successfully drew**, not that
/// it "draws nothing" (#1020's own shipped wording, and #1020's review LOW
/// 3): the early return below happens *before* `narrow_to_fit_rect`, the
/// only thing that clears — GTK does not clear for us — so after one good
/// frame a refused upload leaves that frame's picture on screen, frozen,
/// rather than an empty rect.
///
/// This picks *reword* over *clear before returning*, the two remedies the
/// review named, for two reasons. First, the previous frame's pixels are not
/// wrong — only the *update* failed — so clearing would trade a stale-but-
/// correct picture for a flash of nothing on every refused frame, worse for
/// a plugin that sends one bad grid in twenty than for one that sends
/// nothing but bad grids. Second, it is the arm-for-arm consistent choice:
/// the compile-failure and `Ok(None)` arms above this one in `draw` already
/// keep the last frame (true before this PR too, just undocumented), and
/// clearing only the data-upload arm would make one of three sibling
/// failure arms behave differently from the other two for no reason a
/// plugin author could discover from the code.
const DATA_UPLOAD_REFUSED: &str = "a plugin shader's data texture could not be allocated; this \
    frame is skipped and the surface keeps whatever it last successfully drew (nothing, before \
    the first successful frame) until the plugin sends a grid this driver will take (further \
    occurrences of this exact shape are silenced)";

/// The line a failed GL-object allocation writes to the journal.
///
/// Same reasoning as [`DATA_UPLOAD_REFUSED`] (PR #1031 review L2): this arm
/// also returns before `narrow_to_fit_rect`, so it must not claim the widget
/// "draws nothing" either — #1020 shipped it that way, next to the very
/// message this fixes.
const RESOURCES_ALLOCATION_REFUSED: &str = "a plugin shader surface could not allocate its GL \
    objects; the surface keeps whatever it last successfully drew (nothing, before the first \
    successful frame) (further occurrences are silenced)";

/// The line a failed compile writes to the journal.
///
/// Same reasoning as [`DATA_UPLOAD_REFUSED`] (PR #1031 review L2).
const COMPILE_FAILURE_REFUSED: &str = "a plugin's shader did not compile; the surface keeps \
    whatever it last successfully drew (nothing, before the first successful frame) — further \
    frames carrying this same source are silenced; run with RUST_LOG=hytte_ui=debug for the \
    full driver log";

/// The key `draw`'s data-upload arm claims `warned_data` with, over the
/// state the call site actually reads.
///
/// Hoisted out of the call site (PR #1031 review M2) so the composition
/// "`draw` feeds `ShaderState` into `data_key` with the right clamp, not a
/// constant" is itself covered by a test — [`data_key`]'s own
/// three-field test and [`WarnLatch::claim`]'s own keying test each cover
/// half of this in isolation, and neither pins that `draw` calls either of
/// them correctly.
fn data_upload_key(state: &ShaderState) -> u64 {
    data_key(
        state.data_size.0.max(1),
        state.data_size.1.max(1),
        state.format,
    )
}

/// Claim `latch` for `state`'s shape (via [`data_upload_key`]) and log
/// [`DATA_UPLOAD_REFUSED`] once — the whole reporting half of a refused data
/// upload, in one function a test can drive with no GL context (PR #1031
/// review M2).
///
/// **Its only production caller is `imp::upload_data`'s own refusal arm, and
/// it neither takes a `Result` nor returns a "skip" flag any more** (PR
/// #1031 review H1). Both were degrees of freedom at `draw`'s call site, and
/// the second-pass review measured what they cost: re-swallowing the error
/// there — #1020's shipped silence, restored in one line — left `cargo
/// test`, the `system-tests` bucket and `clippy -D warnings` all green,
/// because the only test that observes that line needs a live driver and so
/// runs nowhere. The seam was removed rather than tested: `upload_data`
/// takes the latch, reports for itself, and hands back the texture to sample
/// — `None` when there is none — which turns round 2's L2 (#968 review L7)
/// from a `return` a caller can drop into a `let … else` whose `else` arm
/// must diverge, so that exact one-line mistake no longer compiles.
///
/// **That was a property of this spelling, not of the type — and the first
/// cut at saying so named the wrong counterexample** (PR #1031 third-pass
/// review LOW 3, corrected by the PR #1048 fix round, MEDIUM 1). The
/// original text here claimed `if upload_data(…).is_none() { }` still
/// compiles and reinstates L7. Measured: it does not reach a green
/// pipeline at all — `cargo clippy -p hytte-ui --all-targets --features
/// system-tests -- -D warnings` rejects it outright
/// (`clippy::needless_ifs`, an empty `if` branch), so that spelling is
/// already caught by the gate this repository runs on every PR. The
/// genuinely silent spelling is shorter: `let _ = upload_data(…);` compiles
/// clean under both `cargo test` and that same clippy invocation, and
/// reinstates L7 exactly as described — the frame draws with `u_data_size`
/// describing a grid that was never bound, forever, because the shape is
/// never advanced so the refusal repeats every frame.
///
/// **Why either drop spelling used to compile at all:** `draw`'s call site
/// destructures `data: &mut hgl::Texture` out of `Resources` and passes it
/// into this function; the `let Some(data) = upload_data(…) else { … }`
/// there only *shadowed* that outer binding with the return value. Drop the
/// `let … else` — via either spelling — and the outer `data` argument is
/// still in scope, so `data.bind_unit(&gl, 0)` keeps compiling against the
/// **previous** texture while `set_uniforms` publishes `u_data_size` for
/// the **new** shape.
///
/// **Fixed at the call site, not here** (PR #1048 fix round, MEDIUM 1(b)):
/// `draw` binds this function's return value as `sampled`, a name the
/// outer scope has no binding for, rather than reusing `data`. Both drop
/// spellings — `if upload_data(…).is_none() { }` and `let _ =
/// upload_data(…);` — now fail with `error[E0425]: cannot find value
/// `sampled` in this scope`, because neither one produces a `sampled` to
/// draw with. The `let … else` shape at the call site was always the
/// contract; renaming the binding is what finally makes dropping it a
/// compile error instead of an unenforced convention. See `draw`'s call
/// site (the `let Some(sampled) = upload_data(…) else { … }` line) for
/// where that lives now.
///
/// `hgl::Error` is plain data a test can construct by hand; only *producing*
/// a genuine refusal — `hgl::Texture::new` really turning a grid down — needs
/// real GL.
fn warn_on_data_upload_failure(
    latch: &RefCell<WarnLatch>,
    state: &ShaderState,
    error: &hgl::Error,
) {
    if latch.borrow_mut().claim(data_upload_key(state)) {
        tracing::warn!(
            %error,
            data_width = state.data_size.0,
            data_height = state.data_size.1,
            "{}",
            DATA_UPLOAD_REFUSED
        );
    }
}

/// The whole refusal arm of `upload_data`'s reallocation: latch-and-log via
/// [`warn_on_data_upload_failure`], plus the *state* half neither that
/// function nor its own test touches — pulled out so the retry contract
/// #977 exists for is observable with no GL context (PR #1031 third-pass
/// review LOW 2). See `refusing_a_data_grid_does_not_advance_its_shape` for
/// the test that drives this directly.
///
/// `data_shape` is threaded through and never written: that omission **is**
/// the contract this pins. Advancing it here is the pre-#977 bug, restored
/// verbatim — `upload_data`'s own comment at its call site explains why: a
/// `Texture::new` that now fails honestly must leave the shape where it
/// was, so the next frame retries the same allocation instead of sampling a
/// texture with no storage behind it.
///
/// **`_data_shape` takes a shared reference, not `&mut`** (PR #1048 fix
/// round, LOW 2): unlike `gl_surface`'s `refuse_data_strip` (whose
/// `data_len` genuinely has to be `&mut` — it is the one place that zeros
/// it), this function never writes `data_shape` at all, so the "does not
/// advance" property does not have to rest on a test noticing a stray
/// write — it is compiler-enforced. Advancing it here (the pre-#977 bug
/// this function exists to keep from coming back) is now a compile error
/// (E0594, "cannot assign to `*_data_shape`, which is behind a `&`
/// reference"), not a red test.
fn refuse_data_grid(
    _data_shape: &(u32, u32, ShaderFormat),
    data_source: &mut Option<Arc<[u8]>>,
    warned: &RefCell<WarnLatch>,
    state: &ShaderState,
    error: &hgl::Error,
) {
    *data_source = None;
    warn_on_data_upload_failure(warned, state, error);
}

/// The compiled-program cache: **one** program, keyed by its source.
///
/// Generic over the program type so the reuse rule can be tested for real
/// against a counting builder rather than restated by a parallel probe — CI has
/// no GL, and "the same source does not recompile" is exactly the kind of claim
/// a parallel probe agrees with by construction.
#[derive(Debug)]
struct ProgramCache<P> {
    /// The linked program, its key, and the source it was linked from. The
    /// source is kept so the hash is a fast path rather than the whole answer.
    held: Option<(u64, Arc<str>, P)>,
    /// The keys **and sources** of the last [`FAILED_SOURCES`] sources that
    /// failed to build, oldest first. A repeat of any of them is refused
    /// without touching the driver, so a broken shader costs one compile
    /// rather than one per frame.
    ///
    /// **A `VecDeque`, not an `Option`** (#1180 item 2). One slot bounded the
    /// compiles only while at most one broken source was in play: two of them
    /// alternating — a plugin cycling two views, or one whose body carries a
    /// counter that flips — each evicted the other, so *every frame*
    /// recompiled inside the render callback. Measured at 10 compiles for 10
    /// alternating frames, which is the exact shape [`WARNED_SOURCES`] was
    /// already grown from one slot to fix for the *log* (#968 second review);
    /// the same defect was still live one field over, for the driver.
    ///
    /// The source rides along for the same reason it does in `held`: a hash is a
    /// fast path, not the whole answer. Keyed on the hash alone, a *different*
    /// source that happened to collide with a latched-failed key would be
    /// refused without ever reaching the driver and without a journal line — a
    /// silently blank widget for a shader that compiles fine. 64-bit `SipHash`
    /// over two sources in one widget's lifetime makes that astronomically
    /// unlikely, which is why it is a one-word guard rather than a redesign, but
    /// "unlikely" is not what the doc above claims.
    failed: std::collections::VecDeque<(u64, Arc<str>)>,
}

impl<P> Default for ProgramCache<P> {
    fn default() -> Self {
        Self {
            held: None,
            failed: std::collections::VecDeque::new(),
        }
    }
}

/// How many distinct failed sources a [`ProgramCache`] refuses without asking
/// the driver.
///
/// Deliberately the same number as [`WARNED_SOURCES`], and deliberately fed
/// in the same order: a source evicted from one is evicted from the other, so
/// "a recompile is reported" stays true — a key that leaves this latch and is
/// therefore handed back to the driver has also left the journal latch and
/// gets its line. Two different bounds would let a source be silently
/// recompiled forever, or reported without being retried.
///
/// Not unbounded, for [`WARNED_SOURCES`]' reason: a plugin that *generates* a
/// broken body produces a fresh key every frame, and remembering them all
/// would be a leak keyed by the plugin's own bug. Such a plugin recompiles
/// per frame by construction, which no source-keyed cache can help.
const FAILED_SOURCES: usize = WARNED_SOURCES;

/// One surface's GL objects: not built yet, built, or **refused by this
/// context and not to be asked again under it** (PR #1199 review, MEDIUM 2).
///
/// Shipped, `draw` held `Option<Resources>` and latched only the *warning*:
/// on `Err` the slot stayed `None` behind a one-shot `warned_resources` bool,
/// so every subsequent frame called `Resources::build` again — the exact
/// shape #1180 item 2 removed one field over, still live here. Cheaper per
/// frame than a five-pair recompile (two 1×1 textures and a VAO), but the
/// round's rule is *latch the failure, not the warning*, and #1180 item 4
/// widened the way in: before it, `Resources::build` could only fail through
/// `Texture::new`; now `VertexArray::new(gl)?` can fail too.
///
/// **The refusal is cleared by construction, not by remembering to clear
/// it.** `unrealize` replaces the whole slot — it already had to, for the GL
/// objects — so a context recreate un-latches the refusal with the same line
/// that drops the textures. That is the property `gl_surface`'s
/// [`RefusedBuilds`](crate::gl_surface) had to be *taught* in this same
/// round: its latch sat beside the resources rather than inside them, and so
/// outlived every context that ever refused.
///
/// There is no key, unlike [`ProgramCache`]'s `failed`: a plugin controls the
/// *source*, and two broken sources alternating is a real shape. Nothing a
/// plugin sends changes what `Resources::build` asks for — two 1×1 textures
/// and a VAO, always — so "this context refused the allocation" is one bit
/// with nothing to distinguish.
///
/// Generic over the resource type for [`ProgramCache`]'s reason: the reuse
/// and refusal rules are then testable against a counting builder with no GL
/// context at all, which is the only environment CI's hermetic bucket has.
#[derive(Debug)]
enum ResourceSlot<R> {
    /// Nothing built yet under the current context — the state a fresh
    /// surface and a freshly re-realised one are both in.
    Unbuilt,
    /// Built, and reused by every frame until the context goes.
    Built(R),
    /// The driver refused the allocation under this context. Asked once, then
    /// never again until `unrealize` replaces the slot.
    Refused,
}

impl<R> Default for ResourceSlot<R> {
    /// Hand-written rather than derived: `#[derive(Default)]` would demand
    /// `R: Default`, which no GL object can be.
    fn default() -> Self {
        Self::Unbuilt
    }
}

impl<R> ResourceSlot<R> {
    /// The resources for this context, building them with `build` if this is
    /// the first ask since the slot was (re)created.
    ///
    /// - `Ok(Some(resources))` — reused, or freshly built.
    /// - `Ok(None)` — **this context already refused**; nothing to draw and
    ///   nothing to say (the caller said it the first time).
    /// - `Err(error)` — it failed now. The caller writes one line; the slot is
    ///   already latched, so the next frame takes the `Ok(None)` arm.
    ///
    /// Taking the builder rather than exposing the variants is what removes
    /// the shipped bug's spelling: a caller cannot re-enter the allocation
    /// without first replacing the slot, and replacing the slot is what
    /// `unrealize` does. The same discipline `upload_data`'s
    /// return-the-texture signature encodes for its own skip.
    fn ensure<E>(&mut self, build: impl FnOnce() -> Result<R, E>) -> Result<Option<&mut R>, E> {
        if matches!(self, Self::Unbuilt) {
            match build() {
                Ok(resources) => *self = Self::Built(resources),
                Err(error) => {
                    // Latched **before** the caller is told, so a handler that
                    // re-enters `draw` finds the refusal already standing.
                    *self = Self::Refused;
                    return Err(error);
                }
            }
        }
        Ok(match self {
            Self::Built(resources) => Some(resources),
            // `Unbuilt` is unreachable here — the block above either built or
            // returned — and spelling it out beside `Refused` costs nothing
            // and tells no lie, which `unreachable!()` would have to.
            Self::Unbuilt | Self::Refused => None,
        })
    }
}

impl<P> ProgramCache<P> {
    /// The program for `fragment`, building it with `build` if this is a source
    /// the cache has not linked.
    ///
    /// - `Ok(Some(program))` — reused, or freshly built.
    /// - `Ok(None)` — **this exact source already failed**; nothing to draw and
    ///   nothing to say (the caller said it the first time).
    /// - `Err(Failure { error, key })` — it failed now. The caller logs it
    ///   against `key` and draws nothing; the source is latched, so the next
    ///   frame carrying it takes the `Ok(None)` arm.
    ///
    /// The `key` in the failure is what makes the caller's journal latch
    /// **per source** rather than per surface: a plugin that ships a broken
    /// shader, fixes it, then breaks it differently gets a line for each break.
    fn ensure<E>(
        &mut self,
        fragment: &Arc<str>,
        build: impl FnOnce(&str) -> Result<P, E>,
    ) -> Result<Option<&P>, Failure<E>> {
        let key = source_key(fragment);
        let same = |held_key: &u64, source: &Arc<str>| {
            // `Arc::ptr_eq` first because the shell's per-node state cache hands
            // the same allocation back on a re-map, then the hash, then the
            // bytes — cheapest test first, and the last one is what makes a hash
            // collision a slow path rather than a wrong picture.
            *held_key == key && (Arc::ptr_eq(source, fragment) || **source == **fragment)
        };
        if self
            .held
            .as_ref()
            .is_some_and(|(held_key, source, _)| same(held_key, source))
        {
            return Ok(self.held.as_ref().map(|(_, _, program)| program));
        }
        if self
            .failed
            .iter()
            .any(|(failed_key, source)| same(failed_key, source))
        {
            return Ok(None);
        }
        // A new source: drop the old program *before* building, so a widget
        // whose plugin rewrites its shader does not hold two at once.
        self.held = None;
        match build(fragment) {
            Ok(program) => {
                // **A good build does not forget the bad ones** (#1180 item
                // 2). It used to clear the whole latch, which is what made a
                // plugin alternating a working view with a broken one
                // recompile the broken one every time it came back. Compiling
                // the same assembled source in the same context is
                // deterministic, so a remembered refusal can only fail the
                // same way; [`FAILED_SOURCES`] eviction is what gives one a
                // second chance, and it applies to the journal latch at the
                // same moment.
                let held = self.held.insert((key, Arc::clone(fragment), program));
                Ok(Some(&held.2))
            }
            Err(error) => {
                if self.failed.len() >= FAILED_SOURCES {
                    self.failed.pop_front();
                }
                self.failed.push_back((key, Arc::clone(fragment)));
                Err(Failure { error, key })
            }
        }
    }
}

/// A build failure, carrying the source key it failed under so the caller can
/// latch its journal line **per source**.
#[derive(Debug, PartialEq, Eq)]
struct Failure<E> {
    /// What the builder said.
    error: E,
    /// [`source_key`] of the source that failed.
    key: u64,
}

/// How many distinct failed sources a [`WarnLatch`] remembers.
///
/// Small and fixed. The latch is a *bound on the log*, and a one-entry MRU is
/// not one: two broken sources alternating each evict the other, so every frame
/// writes a line (#968 second review, M2 residual — measured at 10 lines for 10
/// alternating frames). Eight covers alternation and any realistic hand-written
/// set of broken shaders, in 64 bytes.
///
/// It is deliberately **not** unbounded. A plugin that *generates* its body
/// wrongly — a counter in a comment is enough — produces a fresh key every
/// frame, and remembering them all would be a slow leak keyed by the plugin's
/// own bug. Such a plugin writes a line per frame either way, because it also
/// forces a recompile per frame by construction; the FIFO keeps the memory
/// bounded and the diagnostic honest about what it is seeing.
const WARNED_SOURCES: usize = 8;

/// A journal latch over the last [`WARNED_SOURCES`] failed source keys.
///
/// A bare `bool` was the bug (#968 review M2): set on the first compile failure
/// and never cleared, it silenced the *second* distinct broken shader entirely —
/// the driver was asked, the widget went empty, and nothing was ever logged
/// again. Since `ProgramCache` retries a **changed** source by design, that
/// sequence (break, fix, break differently) is inside the contract rather than
/// exotic, and the diagnostic it swallows is the one the whole
/// "broken shader → placeholder + one warning" story rests on.
///
/// A one-entry MRU was the *second* bug, in the other direction: it bounded the
/// log only while at most one broken source was in play. A bounded FIFO closes
/// both — one line per distinct broken source, with alternation staying quiet.
#[derive(Debug, Default)]
struct WarnLatch {
    /// The keys already reported, oldest first. At most [`WARNED_SOURCES`].
    said: std::collections::VecDeque<u64>,
}

impl WarnLatch {
    /// Whether to write a line for `key`: `true` the first time this key is
    /// seen, `false` for every repeat of a key still remembered.
    ///
    /// A key evicted by [`WARNED_SOURCES`] can be reported a second time. That
    /// is the cost of the bound, and it is the right way round: over-reporting a
    /// shader that has been broken, replaced eight times over and broken again
    /// the same way is a journal line; under-reporting is a blank widget nobody
    /// is told about.
    fn claim(&mut self, key: u64) -> bool {
        if self.said.contains(&key) {
            return false;
        }
        if self.said.len() == WARNED_SOURCES {
            self.said.pop_front();
        }
        self.said.push_back(key);
        true
    }
}

/// The first line of a driver info log, trimmed — what goes in the journal.
///
/// Info logs are multi-line and driver-specific; the first line carries the
/// error and the rest is usually the same message re-stated with a source
/// extract. One line keeps a broken shader a journal *line* rather than a
/// journal *page*, and the full log is one `RUST_LOG=debug` away.
fn first_line(log: &str) -> &str {
    log.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(no driver diagnostic)")
}

mod imp {
    use super::{
        Arc, COMPILE_FAILURE_REFUSED, Cell, Failure, Instant, ProgramCache,
        RESOURCES_ALLOCATION_REFUSED, RefCell, ResourceSlot, SHADER_PREAMBLE, SHADER_VERT,
        ShaderState, WarnLatch, abandon_gl, first_line, fit_rect, gdk, glib, refuse_data_grid,
        source_key, would_upload, wrapped_seconds,
    };
    use crate::gl_surface::{GLSL_HEADER, GlValue, create_area_context, retire_context};
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use hytte_gl as hgl;

    /// The GL objects one surface owns, all created against its own context.
    struct Resources {
        programs: ProgramCache<hgl::Program>,
        /// The data texture, sized to the last uploaded grid (at least 1×1, so a
        /// shader never samples an unbound unit).
        data: hgl::Texture,
        /// The grid and format `data` was allocated for.
        data_shape: (u32, u32, super::ShaderFormat),
        /// Set when `data` holds exactly this allocation, so a re-render with
        /// the same `Arc` re-uploads nothing.
        data_source: Option<Arc<[u8]>>,
        vao: hgl::VertexArray,
    }

    #[derive(Default)]
    pub struct ShaderSurface {
        state: RefCell<Option<Arc<ShaderState>>>,
        /// Natural (logical) size in pixels, honored by `measure`.
        nat_width: Cell<i32>,
        nat_height: Cell<i32>,
        /// Which axis the mount constrains (#1387). `Default`-derived
        /// [`FitAxis::Width`](crate::FitAxis::Width) is height-for-width — what
        /// this widget measured unconditionally before — so a surface nobody
        /// sets it on is unchanged.
        fit: Cell<crate::FitAxis>,
        /// GL objects, built on the first render that has a context — and the
        /// **latch** for a context that refused to allocate them, which is
        /// why this is a [`ResourceSlot`] rather than an `Option` (PR #1199
        /// review, MEDIUM 2). `unrealize` replaces the whole slot, so the
        /// refusal ends with the context that made it, by construction.
        resources: RefCell<ResourceSlot<Resources>>,
        /// When this surface first drew, for `u_time`. Set on the first render
        /// rather than at construction: a widget built during a bar rebuild and
        /// mapped a second later would otherwise open mid-animation.
        origin: Cell<Option<Instant>>,
        /// Journal latch for a compile failure, **keyed by source** so a broken
        /// shader costs one line per distinct broken source rather than one per
        /// frame — and so a *second*, different broken source is not silently
        /// swallowed. (`ProgramCache` stops the *compile* repeating; this stops
        /// the *log*.) See [`WarnLatch`].
        warned_compile: RefCell<WarnLatch>,
        /// Journal latch for "the **data texture** could not be allocated"
        /// (#977) — a driver refusing the grid the plugin asked for. **Keyed
        /// by `(width, height, format)`** via [`data_key`](super::data_key) (#1023 item 1),
        /// the same shape as `warned_compile` sixteen lines above — not a
        /// bare `Cell<bool>` for the same reason: a plugin that sends a
        /// driver-refused grid, then a good one, then a **different**
        /// driver-refused grid must get a line for the second refusal too,
        /// not permanent silence after the first (#1020 review, MEDIUM 1 —
        /// this field shipped as a bare bool and was exactly that bug).
        ///
        /// A separate latch from `warned_compile`, not merged into it: it is
        /// a different failure with a different fix (reshape the buffer) from
        /// both the build failure above and the compile failure below, and a
        /// shared latch would let whichever fired first swallow the others.
        /// Before #977, a refused allocation returned `false` from
        /// `upload_data` and the frame was skipped in silence — every frame,
        /// for the life of the surface, with a black rect on screen and not one
        /// journal line anywhere in the process.
        warned_data: RefCell<WarnLatch>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ShaderSurface {
        const NAME: &'static str = "HytteShaderSurface";
        type Type = super::ShaderSurface;
        type ParentType = gtk::GLArea;
    }

    impl ObjectImpl for ShaderSurface {}

    impl WidgetImpl for ShaderSurface {
        /// Exactly like `PixelSurface` and `GlSurface`: height-for-width by
        /// default, width-for-height when the host has said this surface's
        /// mount constrains the height instead
        /// ([`FitAxis::Height`](crate::FitAxis::Height), #1387).
        fn request_mode(&self) -> gtk::SizeRequestMode {
            self.fit.get().request_mode()
        }

        /// The aspect ratio as a size request, minimum `0` on both axes —
        /// which dimension is handed down and which is derived is
        /// [`FitAxis`](crate::FitAxis)'s answer, shared with the other two
        /// surfaces.
        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let natural = self.fit.get().natural(
                orientation,
                for_size,
                self.nat_width.get(),
                self.nat_height.get(),
            );
            (0, natural, -1, -1)
        }

        /// Realize through GTK, then find out whether it actually got a context
        /// — the same one place `GlSurface` can ask, for the same reason.
        fn realize(&self) {
            self.parent_realize();
            let obj = self.obj();
            if let Some(error) = obj.error() {
                abandon_gl(&error.to_string());
            } else if obj.context().is_none() {
                abandon_gl("GtkGLArea realized without a GdkGLContext");
            }
        }

        /// Drop every GL object **before** handing back to GTK, with the context
        /// explicitly made current first — the handles' `Drop` calls
        /// `glDelete*`, and GTK's own `unrealize` runs after this body.
        ///
        /// Replacing the whole [`ResourceSlot`] is also what un-latches a
        /// refused allocation (PR #1199 review, MEDIUM 2) and, with it, the
        /// compiled-program cache's own `failed` deque: both live *inside* the
        /// resources, so a context recreate clears them with the same line
        /// that drops the textures, rather than by anyone remembering to.
        ///
        /// **`warned_compile` has to be cleared alongside it** (PR #1199
        /// review, NIT 2), and this is the one latch here that is not cleared
        /// by construction. It sits on the widget while the `failed` deque it
        /// shadows sits inside `Resources`, so they were on opposite sides of
        /// the context boundary: after a re-realise a still-broken body was
        /// recompiled once — correctly, it is a new context — and **not
        /// reported**, which contradicts
        /// [`FAILED_SOURCES`](super::FAILED_SOURCES)'s stated invariant that a
        /// key which is retried is also re-reported. One line's worth of
        /// silence, and the exact mirror of the `gl_surface` latch MEDIUM 1
        /// is about.
        fn unrealize(&self) {
            let obj = self.obj();
            if obj.error().is_none() && obj.context().is_some() {
                obj.make_current();
            }
            self.resources.replace(ResourceSlot::Unbuilt);
            self.warned_compile.borrow_mut().said.clear();
            self.origin.set(None);
            // Last, with every handle of ours already gone — `GlSurface`'s
            // reason (#1562; its module docs' teardown section).
            retire_context(obj.upcast_ref());
            self.parent_unrealize();
        }
    }

    impl GLAreaImpl for ShaderSurface {
        /// `GlSurface`'s: GTK's own context creation, minus the reference
        /// gtk4-rs's default leaks per realization — see
        /// [`create_area_context`].
        fn create_context(&self) -> Option<gdk::GLContext> {
            create_area_context(self.obj().upcast_ref())
        }

        fn render(&self, _context: &gdk::GLContext) -> glib::Propagation {
            self.draw();
            glib::Propagation::Stop
        }
    }

    impl ShaderSurface {
        /// Adopt new state, returning `(needs_render, needs_resize)`.
        ///
        /// The dedup is the reconciler's contract, identical to `GlSurface`'s:
        /// `to_ui_node` re-maps every node in a mailbox whenever anything in it
        /// moves, so an unchanged surface must cost nothing at all.
        pub(super) fn set_state(
            &self,
            width: u32,
            height: u32,
            state: &Arc<ShaderState>,
        ) -> (bool, bool) {
            let unchanged = self
                .state
                .borrow()
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(held, state) || **held == **state);
            let w = i32::try_from(width).unwrap_or(i32::MAX);
            let h = i32::try_from(height).unwrap_or(i32::MAX);
            let resized = (self.nat_width.get(), self.nat_height.get()) != (w, h);
            if unchanged && !resized {
                return (false, false);
            }
            self.state.replace(Some(Arc::clone(state)));
            self.nat_width.set(w);
            self.nat_height.set(h);
            (true, resized)
        }

        /// Set which axis the mount constrains (#1387), returning whether it
        /// changed — so the caller only queues a resize for a real change, the
        /// dedup rule `set_state` above follows for the state itself.
        pub(super) fn set_fit_axis(&self, fit: crate::FitAxis) -> bool {
            self.fit.replace(fit) != fit
        }

        /// The whole render: ensure the program, upload the data, draw one
        /// triangle into the letterboxed fit rect.
        fn draw(&self) {
            let state = self.state.borrow().clone();
            let Some(state) = state else { return };
            let Ok(gl) = hgl::Gl::current() else {
                abandon_gl("the GL entry points could not be resolved");
                return;
            };
            // GTK renders its own scene into this same context and nothing
            // promises what it leaves set — same discipline as `GlSurface`.
            hgl::reset_fixed_function_state(&gl);

            let mut held = self.resources.borrow_mut();
            // **The refusal is latched, not its warning** (PR #1199 review,
            // MEDIUM 2). This used to be an `Option` plus a one-shot
            // `warned_resources` bool: the bool silenced the line and nothing
            // else, so a context that would not allocate two 1×1 textures and
            // a VAO was asked for them again on every single frame, for the
            // life of the surface. [`ResourceSlot::ensure`] is what makes
            // re-entering the allocation unspellable without first replacing
            // the slot — which is exactly what `unrealize` does, and the only
            // thing that should.
            //
            // The journal line rides the `Err` arm rather than a separate
            // latch, so the two cannot disagree about how often a refusal is
            // reported: once per refusal, which is once per realisation.
            //
            // Disjoint field borrows: `ensure` needs the cache mutably while the
            // program it returns is still live, and the draw below needs the
            // texture and the VAO at the same time. Destructuring is what makes
            // those three borrows provably separate.
            let built = match held.ensure(|| Resources::build(&gl)) {
                Ok(built) => built,
                Err(error) => {
                    tracing::warn!(%error, "{}", RESOURCES_ALLOCATION_REFUSED);
                    return;
                }
            };
            let Some(Resources {
                programs,
                data,
                data_shape,
                data_source,
                vao,
            }) = built
            else {
                return;
            };

            // Compile once, keep the program: the whole point of the widget.
            // A failure keeps whatever this surface last successfully drew
            // (nothing, before the first successful frame) and says so once
            // — on that first frame the host has already put the node's id
            // and classes on screen, so what is left looks like the
            // broken-widget placeholder even though this is a different
            // mechanism from it.
            let program = match programs.ensure(&state.fragment, |body| {
                // One `debug!` per **actual compile**, carrying the source key
                // (#968 review L4): `docs/live-verify.md`'s "the same source
                // does not recompile" check asks an operator to watch
                // `RUST_LOG=hytte_ui=debug` for repeated compile activity, and
                // before this there was nothing to see — only failures logged,
                // so the check observed an absence that was unconditional.
                // Now a silent log *is* the evidence, and a source that really
                // did change prints exactly one line with a new hash.
                tracing::debug!(
                    source_key = source_key(body),
                    bytes = body.len(),
                    "compiling a plugin shader"
                );
                hgl::Program::compile(
                    &gl,
                    GLSL_HEADER,
                    SHADER_VERT,
                    &format!("{SHADER_PREAMBLE}{body}"),
                )
            }) {
                Ok(Some(program)) => program,
                Ok(None) => return,
                Err(Failure { error, key }) => {
                    let detail = match &error {
                        hgl::Error::Compile { log, .. } | hgl::Error::Link { log } => {
                            first_line(log).to_owned()
                        }
                        other => other.to_string(),
                    };
                    // Latched by **source**, not by surface: a plugin that
                    // breaks, fixes, then breaks differently gets a line for
                    // each break rather than one for the first and silence
                    // thereafter (#968 review M2).
                    if self.warned_compile.borrow_mut().claim(key) {
                        tracing::warn!(
                            driver = %detail,
                            source_key = key,
                            "{}",
                            COMPILE_FAILURE_REFUSED
                        );
                    }
                    tracing::debug!(%error, source_key = key, "plugin shader compile failure, in full");
                    return;
                }
            };

            // A failed reallocation leaves the *previous* texture bound, whose
            // grid is no longer the one `state.data_size` describes — so the
            // frame is skipped rather than drawn with `u_data_size` lying about
            // what `u_data` holds (#968 review L7). The next frame retries.
            //
            // …and it says so once (#977). A grid the driver will not allocate
            // used to be indistinguishable, from outside the process, from a
            // shader that draws black: no error, no line, every frame, for the
            // life of the surface.
            //
            // The latch goes *in* and the texture to sample comes back, so
            // this arm has no `Result` to swallow (PR #1031 review H1/L2).
            //
            // **There *is* something to bind on a refusal — this outer
            // `data: &mut hgl::Texture` argument** (PR #1048 fix round,
            // LOW 3/MEDIUM 1): dropping the `let … else` below does not
            // leave nothing to draw with, it leaves *this* texture, stale
            // and mismatched with `state`'s shape. That is why the value
            // below binds as `sampled`, a name this scope has no other
            // binding for, rather than reusing `data` — dropping the
            // `let … else` (by any spelling) then fails to compile instead
            // of silently drawing the old texture. See
            // `warn_on_data_upload_failure`'s doc (MEDIUM 1) for the two
            // spellings that used to get past this before the rename.
            let Some(sampled) = upload_data(
                &gl,
                data,
                data_shape,
                data_source,
                &state,
                &self.warned_data,
            ) else {
                return;
            };

            let Some(viewport) = self.narrow_to_fit_rect(&gl) else {
                return;
            };
            program.bind(&gl);
            self.set_uniforms(&gl, program, &state, viewport);
            sampled.bind_unit(&gl, 0);
            program.set_int(&gl, "u_data", 0);
            // `Replace` is `glDisable(GL_BLEND)`: the shader's `fragColor` is
            // written verbatim into GTK's framebuffer, which GSK imports as
            // **premultiplied**. That is why the contract asks a plugin for
            // premultiplied output — see the `Node::Shader` docs (#968 review
            // M4). The blend mode is not the place to fix it: the shell never
            // sees the colour, the shader writes it.
            hgl::set_blend(&gl, hgl::Blend::Replace);
            vao.bind(&gl);
            hgl::draw_fullscreen(&gl);
        }

        /// Attach GTK's framebuffer, clear the whole allocation, then narrow the
        /// viewport to the letterboxed fit rect — returning that rect's size, or
        /// `None` when there is nothing to draw into.
        ///
        /// The clear covers the **whole** allocation before the narrowing, so
        /// the letterbox padding is transparent rather than whatever the last
        /// frame left there; GTK does not clear for us.
        fn narrow_to_fit_rect(&self, gl: &hgl::Gl) -> Option<(u32, u32)> {
            let obj = self.obj();
            // GTK renders into its own FBO so GSK can import the result, so
            // "the default framebuffer" is emphatically not 0. `attach_buffers`
            // is the documented way back to it.
            obj.attach_buffers();
            let scale = obj.scale_factor().max(1);
            let alloc_w = obj.width().saturating_mul(scale);
            let alloc_h = obj.height().saturating_mul(scale);
            hgl::viewport(
                gl,
                0,
                0,
                u32::try_from(alloc_w).unwrap_or(0),
                u32::try_from(alloc_h).unwrap_or(0),
            );
            hgl::set_blend(gl, hgl::Blend::Replace);
            hgl::clear(gl, [0.0, 0.0, 0.0, 0.0]);
            let (rect_x, rect_y, rect_w, rect_h) = fit_rect(
                alloc_w,
                alloc_h,
                u32::try_from(self.nat_width.get()).unwrap_or(0),
                u32::try_from(self.nat_height.get()).unwrap_or(0),
            );
            if rect_w == 0 || rect_h == 0 {
                return None;
            }
            hgl::viewport(gl, rect_x, rect_y, rect_w, rect_h);
            Some((rect_w, rect_h))
        }

        /// Publish the contract's uniforms: the four the surface owns, then the
        /// host's theme bag.
        ///
        /// A name the program does not declare resolves to location `-1`, which
        /// GL ignores — so a body that reads three of the thirteen costs nothing
        /// for the other ten.
        fn set_uniforms(
            &self,
            gl: &hgl::Gl,
            program: &hgl::Program,
            state: &ShaderState,
            viewport: (u32, u32),
        ) {
            let origin = self.origin.get().unwrap_or_else(|| {
                let now = Instant::now();
                self.origin.set(Some(now));
                now
            });
            program.set_float(gl, "u_time", wrapped_seconds(origin.elapsed()));
            program.set_vec2(gl, "u_resolution", [f32_of(viewport.0), f32_of(viewport.1)]);
            program.set_float(gl, "u_scale", f32_of(state.scale.max(1)));
            program.set_vec2(
                gl,
                "u_data_size",
                [f32_of(state.data_size.0), f32_of(state.data_size.1)],
            );
            for (name, value) in &state.values {
                match *value {
                    GlValue::Int(v) => program.set_int(gl, name, v),
                    GlValue::Float(v) => program.set_float(gl, name, v),
                    GlValue::Ivec2(v) => program.set_ivec2(gl, name, v),
                    GlValue::Vec4(v) => program.set_vec4(gl, name, v),
                }
            }
        }
    }

    /// A small unsigned count as an `f32`, for the `vec2`/`float` uniforms the
    /// contract publishes. Every value that reaches this is a pixel count or a
    /// texel count, both far inside `f32`'s exact-integer range.
    #[allow(clippy::cast_precision_loss)]
    fn f32_of(value: u32) -> f32 {
        value as f32
    }

    #[cfg(all(test, feature = "system-tests"))]
    thread_local! {
        /// How many times [`Resources::build`] has asked the driver, on this
        /// thread — the seam
        /// `a_refused_resource_build_is_asked_once_per_realisation` reads
        /// (PR #1199 review, MEDIUM 2), mirroring `gl_surface`'s
        /// `BUILD_ATTEMPTS` and existing for the same reason: an allocation
        /// that did not happen leaves no GL object and raises no
        /// `glGetError`, so its absence has no other trace.
        static BUILD_ATTEMPTS: Cell<u32> = const { Cell::new(0) };

        /// Makes the next [`Resources::build`] report the refusal that cannot
        /// be arranged against a working driver.
        ///
        /// `Resources::build` asks for two 1×1 textures and a vertex array;
        /// no driver refuses that, which is precisely why the shipped
        /// per-frame retry never showed up anywhere. The injected error is
        /// the one #1180 item 4 newly made reachable —
        /// [`hgl::Error::Name`], what `VertexArray::new` returns when
        /// `glGenVertexArrays` leaves the reserved name `0` — so the arm
        /// under test is entered exactly as a real refusal would enter it.
        /// Compiled **only** into the gated test build.
        static REFUSE_BUILD: Cell<bool> = const { Cell::new(false) };
    }

    impl Resources {
        fn build(gl: &hgl::Gl) -> Result<Self, hgl::Error> {
            #[cfg(all(test, feature = "system-tests"))]
            {
                BUILD_ATTEMPTS.with(|attempts| attempts.set(attempts.get() + 1));
                if REFUSE_BUILD.get() {
                    return Err(hgl::Error::Name {
                        object: "vertex array",
                    });
                }
            }
            Ok(Self {
                programs: ProgramCache::default(),
                data: hgl::Texture::new(gl, hgl::Format::R8, 1, 1)?,
                data_shape: (1, 1, super::ShaderFormat::R8),
                data_source: None,
                vao: hgl::VertexArray::new(gl)?,
            })
        }
    }

    /// Re-allocate the data texture if the grid or the format moved, then
    /// re-upload if this is not the allocation we already hold.
    ///
    /// A free function over the three fields it touches rather than a method on
    /// `Resources`, so the compiled program borrowed out of the same struct
    /// stays live across it — see the destructuring in `draw`.
    ///
    /// Returns **the texture to sample**, or `None` if the driver refused the
    /// (re)allocation and this frame must be skipped — in which case the
    /// refusal has already been latched and logged, once per shape, through
    /// [`super::refuse_data_grid`] (#977, #1023 item 1).
    ///
    /// **Handing the texture back rather than an `Ok`/`Err` is the point**
    /// (PR #1031 review H1/L2): the caller cannot draw without the return
    /// value, so it cannot forget the skip, and taking `warned` as a
    /// parameter leaves it no error to swallow. Both of those were one-line
    /// mutations at `draw`'s call site that the entire gate stack passed,
    /// because that line needs a live driver to reach.
    fn upload_data<'t>(
        gl: &hgl::Gl,
        data: &'t mut hgl::Texture,
        data_shape: &mut (u32, u32, super::ShaderFormat),
        data_source: &mut Option<Arc<[u8]>>,
        state: &ShaderState,
        warned: &RefCell<WarnLatch>,
    ) -> Option<&'t hgl::Texture> {
        let (w, h) = (state.data_size.0.max(1), state.data_size.1.max(1));
        let shape = (w, h, state.format);
        if *data_shape != shape {
            let texture = match hgl::Texture::new(gl, state.format.as_gl(), w, h) {
                Ok(texture) => texture,
                Err(error) => {
                    // **The frame is skipped, not drawn.** The old texture is
                    // still bound and still holds the *old* grid, while
                    // `set_uniforms` would publish `u_data_size` from the new
                    // `state` — one frame sampled against a size that does not
                    // describe what is bound (#968 review L7). Nothing is left
                    // inconsistent: the shape is not advanced, so the next
                    // frame retries the allocation.
                    //
                    // Before #977 this arm was unreachable for the case that
                    // matters: `Texture::new` never asked the driver, so a
                    // `glTexStorage2D` that failed with `GL_INVALID_VALUE`
                    // still returned `Ok` and the shape *was* advanced, onto a
                    // texture with no storage. Now it fails honestly, the
                    // retry is real, and the caller writes one line.
                    //
                    // **Still uncovered on the GL side, stated rather than
                    // implied.** Reaching it needs a live context that refuses
                    // an allocation, and CI has no GL at all — the same honest
                    // gap #954 recorded for `fresh_last_drawn`'s call site.
                    // What *is* covered is the extent decision itself
                    // (`hytte-gl`'s `checked_extent` tests), the host-side
                    // refusal that stops most such grids ever arriving
                    // (`shader_map`'s per-axis cap), and this function's dedup
                    // (`would_upload`'s own test). What *is* structural since
                    // PR #1031 review H1 is that the caller cannot ignore
                    // this: it gets `None`, not an `Err` it may drop, and it
                    // needs the texture this returns in order to draw at all.
                    // `data_shape` (`&mut`) coerces to the `&` this callee
                    // takes: `refuse_data_grid` cannot write it, so it is
                    // compiler-checked to leave it untouched (PR #1048 fix
                    // round, LOW 2).
                    refuse_data_grid(data_shape, data_source, warned, state, &error);
                    return None;
                }
            };
            *data = texture;
            *data_shape = shape;
            *data_source = None;
        }
        // The re-upload dedup, and the reason `shader_map` caches its
        // `Arc<ShaderState>` per node (#968 review M1): with a fresh `Arc` every
        // mapping pass this could never fire, and the whole data texture went to
        // the GPU on every render even when the bytes had not moved.
        if !would_upload(data_source.as_ref(), &state.data) {
            return Some(data);
        }
        match state.format {
            super::ShaderFormat::R8 | super::ShaderFormat::Rgba8 => {
                data.upload_u8(gl, &state.data);
            }
            super::ShaderFormat::R32f => {
                // The wire carries little-endian bytes (stated in the contract,
                // so a big-endian plugin means the same thing); GL wants native
                // floats. One decode per upload, and only on an upload that
                // actually happens.
                let floats: Vec<f32> = state
                    .data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                data.upload_f32(gl, &floats);
            }
        }
        *data_source = Some(Arc::clone(&state.data));
        Some(data)
    }

    // ── #1180 item 9: a realised widget, so `draw` actually runs ────────────
    //
    // Nested inside `mod imp` (like `gl_surface`'s own GL tests) so it can
    // call the private `draw` and read `resources`/`warned_compile` directly.
    // Everything else in this file drives the pieces — `ProgramCache` against
    // a counting builder, the latches, the pure folds — and *nothing* had ever
    // executed `draw` at all: the widget that runs plugin-supplied GLSL had
    // never compiled a shader, uploaded a buffer or issued a draw call
    // anywhere but on Annika's laptop.
    #[cfg(all(test, feature = "system-tests"))]
    mod tests {
        use super::{Arc, BUILD_ATTEMPTS, REFUSE_BUILD, ResourceSlot, ShaderState, hgl};
        use crate::gl_surface::GlValue;
        use crate::shader_surface::{ShaderFormat, ShaderSurface};
        use gtk::prelude::*;
        use gtk::subclass::prelude::ObjectSubclassIsExt;

        /// A realised [`ShaderSurface`] in a presented window, its own
        /// context current, or a skip naming why — the twin of
        /// `gl_surface::imp::tests::realised_surface_or_skip`, and honouring
        /// `TROLLSHELL_REQUIRE_GL` the same way.
        fn realised_surface_or_skip(
            test_name: &str,
        ) -> Option<(gtk::Window, ShaderSurface, hgl::Gl)> {
            let window = gtk::Window::new();
            let surface = ShaderSurface::new();
            window.set_default_size(64, 32);
            window.set_child(Some(&surface));
            window.present();
            for _ in 0..1000 {
                if surface.is_realized() && surface.width() > 0 {
                    break;
                }
                if !gtk::glib::MainContext::default().iteration(false) {
                    break;
                }
            }

            let why = if let Some(error) = surface.error() {
                format!("the ShaderSurface could not create a context: {error}")
            } else if !surface.is_realized() || surface.width() <= 0 {
                format!(
                    "the surface never realised with an allocation (realized={}, width={})",
                    surface.is_realized(),
                    surface.width()
                )
            } else {
                surface.make_current();
                match hgl::Gl::current() {
                    Ok(gl) => return Some((window, surface, gl)),
                    Err(error) => format!("GDK made a context current, but {error}"),
                }
            };

            window.destroy();
            let required =
                std::env::var_os("TROLLSHELL_REQUIRE_GL").is_some_and(|want| want == "1");
            assert!(
                !required,
                "TROLLSHELL_REQUIRE_GL=1, but no realised shader surface is available for \
                 {test_name}: {why}"
            );
            eprintln!("SKIPPED {test_name}: {why}");
            None
        }

        /// A state carrying `body` over a 2×2 `R8` buffer.
        fn state_with(body: &str) -> Arc<ShaderState> {
            Arc::new(ShaderState {
                fragment: Arc::from(body),
                data: Arc::from(&[0u8, 64, 128, 255][..]),
                format: ShaderFormat::R8,
                data_size: (2, 2),
                scale: 1,
                values: vec![
                    ("u_fg", GlValue::Vec4([1.0, 1.0, 1.0, 1.0])),
                    ("u_bg", GlValue::Vec4([0.0, 0.0, 0.0, 1.0])),
                ],
            })
        }

        /// **#1562, through `ShaderSurface`'s own `unrealize`** — the twin of
        /// `gl_surface`'s
        /// `a_handle_that_outlives_its_context_never_matches_the_next_one`,
        /// over the same shared check, since this widget's `unrealize` has to
        /// retire its context on its own.
        ///
        /// **Falsified** by deleting the `retire_context` call from this
        /// widget's `unrealize`: the retire assertion reds on the first
        /// round, on any driver.
        #[gtk::test]
        fn an_outlived_handle_never_deletes_under_the_next_context() {
            const NAME: &str = "an_outlived_handle_never_deletes_under_the_next_context";
            let surface = ShaderSurface::new();
            let Some(reused) =
                crate::gl_surface::assert_an_outlived_handle_never_deletes_under_a_reused_address(
                    surface.upcast_ref(),
                    NAME,
                )
            else {
                return;
            };
            eprintln!(
                "{NAME}: the driver {} the first context's address",
                if reused { "reused" } else { "never reused" },
            );
        }

        /// **#1562 review, finding 1**, for this widget's own `unrealize`:
        /// it must delete the surface's GL objects **before** it retires the
        /// context, or every handle in `resources` would carry an identity
        /// that no longer matches, and leak. The twin of `gl_surface`'s
        /// `unrealize_deletes_its_own_objects_before_the_retire`, since this
        /// `unrealize` is a separate body. Observed from a plain `GtkGLArea`'s
        /// context, which shares textures with the surface's.
        ///
        /// **Falsified** by moving `retire_context` above
        /// `self.resources.replace(ResourceSlot::Unbuilt)` in `unrealize`:
        /// the deletion assertion fails.
        #[gtk::test]
        fn unrealize_deletes_its_own_objects_before_the_retire() {
            const BODY: &str = "void main() { fragColor = texture(u_data, v_uv).rrrr; }";
            let Some((window, surface, gl)) =
                realised_surface_or_skip("unrealize_deletes_its_own_objects_before_the_retire")
            else {
                return;
            };
            surface.set_state(8, 4, &state_with(BODY));
            surface.make_current();
            surface.imp().draw();
            let name = match &*surface.imp().resources.borrow() {
                ResourceSlot::Built(resources) => resources.data.name_for_test(),
                _ => panic!("the premise: a realised surface builds its GL objects"),
            };

            let observer_window = gtk::Window::new();
            let observer = gtk::GLArea::new();
            observer.set_allowed_apis(gtk::gdk::GLAPI::GLES);
            observer_window.set_child(Some(&observer));
            gtk::prelude::WidgetExt::realize(&observer_window);
            observer.realize();
            assert!(observer.error().is_none(), "an observer context");
            observer.make_current();
            assert!(
                hgl::is_texture_for_test(&gl, name),
                "the premise: the surface's data texture {name} is shared, so visible here",
            );

            window.set_child(None::<&gtk::Widget>);
            assert!(!surface.is_realized(), "unparenting must unrealize");
            observer.make_current();
            assert!(
                !hgl::is_texture_for_test(&gl, name),
                "unrealize leaked the surface's own data texture {name}, which is \
                 share-group-wide and so outlives the context: the retire ran before the deletes",
            );
            window.destroy();
            observer_window.destroy();
        }

        /// **#1180 item 9.** The widget that runs untrusted GLSL compiles it,
        /// uploads the plugin's buffer and draws — on a real driver, through
        /// the real `draw`.
        ///
        /// The assertion is the driver's own verdict: after a complete render
        /// [`hgl::Gl::take_error`] must be empty. That is what covers the
        /// interface contract this module publishes — every uniform in
        /// `SHADER_PREAMBLE` set on a program that declares only some of
        /// them, the data texture bound to unit 0, the letterboxed viewport —
        /// none of which any other test in this file can reach, and each of
        /// which fails by drawing black rather than by failing.
        ///
        /// It also pins the compile-once rule *against a driver* rather than
        /// against a counting stand-in: the second render of an unchanged
        /// source must not raise a new line or rebuild anything.
        ///
        /// **Falsified, and measured rather than assumed** (llvmpipe, this
        /// crate's own `system-tests` env): deleting `program.bind(&gl)` from
        /// `draw` — so the preamble's uniforms are set with no program of
        /// ours in use — turns `take_error` into `Some(1282)`,
        /// `GL_INVALID_OPERATION`, and this test red.
        ///
        /// What `take_error` deliberately does **not** catch is a uniform
        /// this module simply stops setting: GL ignores a write to a location
        /// the program does not declare, and a name that never arrives is
        /// silently zero. That is why the compile and the `u_time` origin
        /// are asserted separately rather than folded into "no error" — and
        /// why `SHADER_PREAMBLE`'s own contract test (`the_preamble_declares_
        /// every_contract_name`) exists next door.
        #[gtk::test]
        fn a_realised_shader_surface_compiles_uploads_and_draws() {
            const BODY: &str = "
                void main() {
                    float v = texture(u_data, v_uv).r;
                    fragColor = mix(u_bg, u_fg, v) * (u_time >= 0.0 ? 1.0 : 0.0);
                }";

            let Some((window, surface, gl)) =
                realised_surface_or_skip("a_realised_shader_surface_compiles_uploads_and_draws")
            else {
                return;
            };

            surface.set_state(8, 4, &state_with(BODY));
            let _ = gl.take_error();
            surface.imp().draw();

            assert!(
                matches!(*surface.imp().resources.borrow(), ResourceSlot::Built(_)),
                "a realised surface must have built its GL objects",
            );
            assert!(
                surface.imp().warned_compile.borrow().said.is_empty(),
                "a body that compiles must write no compile-failure line",
            );
            assert!(
                surface.imp().origin.get().is_some(),
                "…and must have stamped its u_time origin, which only a real draw does",
            );
            assert_eq!(
                gl.take_error(),
                None,
                "a complete render over a real driver must raise no GL error",
            );

            // The same source again: no recompile, no new line, still clean.
            surface.imp().draw();
            assert!(surface.imp().warned_compile.borrow().said.is_empty());
            assert_eq!(gl.take_error(), None, "a repeat render is just as clean");

            window.destroy();
        }

        /// **#1180 item 9, the other half.** A body the driver refuses is
        /// refused *here*, not on the laptop: one journal line, one compile,
        /// and the widget keeps drawing nothing rather than taking the shell
        /// down.
        ///
        /// This is the path #893's whole trust story rests on — a plugin ships
        /// GLSL nobody validated, because there is no validator to have — and
        /// until now no test had ever handed a broken body to a driver.
        ///
        /// The tail of this test is **PR #1199 review, NIT 2**: a re-realise
        /// puts the body back in front of a new driver — a new context, so a
        /// retry is right — and the journal must say so again.
        /// `warned_compile` lives on the widget while the `failed` deque it
        /// shadows lives inside `Resources`, so before NIT 2 they sat on
        /// opposite sides of the context boundary and the second compile was
        /// silent, contradicting [`FAILED_SOURCES`](super::FAILED_SOURCES)'s
        /// "a key that is retried is also re-reported".
        ///
        /// **Falsified** by making `ProgramCache::ensure` return the held
        /// program regardless: the compile failure is never latched and the
        /// first assertion goes red. The tail is falsified by deleting the
        /// `warned_compile` clear from `unrealize`: the final count stays 1.
        #[gtk::test]
        fn a_realised_shader_surface_refuses_a_broken_body_once() {
            const BROKEN: &str = "void main() { fragColor = not_a_thing; }";

            let Some((window, surface, gl)) =
                realised_surface_or_skip("a_realised_shader_surface_refuses_a_broken_body_once")
            else {
                return;
            };

            surface.set_state(8, 4, &state_with(BROKEN));
            let _ = gl.take_error();
            surface.imp().draw();

            assert_eq!(
                surface.imp().warned_compile.borrow().said.len(),
                1,
                "a body the driver will not compile is reported once",
            );
            surface.imp().draw();
            surface.imp().draw();
            assert_eq!(
                surface.imp().warned_compile.borrow().said.len(),
                1,
                "…and only once, however many frames carry it",
            );
            assert_eq!(
                gl.take_error(),
                None,
                "a refused compile must leave no GL error queued for the next caller to trip on",
            );

            // **NIT 2.** Out of the window and back in: a new context, so the
            // body is offered to it again — and the retry has to be reported,
            // or the journal claims a compile happened once when it happened
            // twice.
            window.set_child(None::<&gtk::Widget>);
            assert!(
                surface.imp().warned_compile.borrow().said.is_empty(),
                "unrealize must clear the compile-failure journal latch alongside the cache it \
                 shadows (PR #1199 review, NIT 2)",
            );
            window.set_child(Some(&surface));
            for _ in 0..1000 {
                if surface.is_realized() && surface.width() > 0 {
                    break;
                }
                if !gtk::glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            assert!(
                surface.is_realized() && surface.error().is_none(),
                "the surface must come back with a context of its own",
            );
            surface.make_current();
            surface.imp().draw();
            assert_eq!(
                surface.imp().warned_compile.borrow().said.len(),
                1,
                "a body recompiled against a fresh context is reported against it too — a key \
                 that is retried is also re-reported (PR #1199 review, NIT 2)",
            );

            window.destroy();
        }

        /// **PR #1199 review, MEDIUM 2.** A context that refuses to allocate
        /// the surface's GL objects is asked **once per realisation**, not
        /// once per frame — and the refusal ends with the context.
        ///
        /// This is `draw`'s own call site, not the mechanism: the mechanism
        /// (`ResourceSlot::ensure`) has a hermetic test against a counting
        /// builder in this file's outer `mod tests`, and the bug this pins
        /// lived *here* — an `Option` slot plus a one-shot `warned_resources`
        /// bool, which silenced the line and left `Resources::build` running
        /// on every frame for the life of the surface.
        ///
        /// The refusal is injected ([`REFUSE_BUILD`]) because it cannot be
        /// provoked: no driver refuses two 1×1 textures and a vertex array,
        /// which is exactly why the shipped retry loop was invisible. The
        /// error injected is the one #1180 item 4 newly made reachable
        /// (`VertexArray::new`'s [`hgl::Error::Name`]), so the arm under test
        /// is the arm a real refusal takes.
        ///
        /// [`REFUSE_BUILD`] is cleared **before** the first assertion, not
        /// after: `#[gtk::test]` bodies share a thread, so a panic while the
        /// flag is set would refuse every sibling's allocation too.
        ///
        /// **Falsified** by reverting the slot to an `Option` plus a one-shot
        /// bool (the shipped shape): the first count reads 3, one per `draw`.
        /// Deleting the `ResourceSlot::Unbuilt` reset from `unrealize` reds
        /// the second count instead, at 1.
        #[gtk::test]
        fn a_refused_resource_build_is_asked_once_per_realisation() {
            const BODY: &str = "
                void main() {
                    fragColor = mix(u_bg, u_fg, texture(u_data, v_uv).r);
                }";

            let Some((window, surface, _gl)) =
                realised_surface_or_skip("a_refused_resource_build_is_asked_once_per_realisation")
            else {
                return;
            };

            surface.set_state(8, 4, &state_with(BODY));

            BUILD_ATTEMPTS.set(0);
            REFUSE_BUILD.set(true);
            surface.imp().draw();
            surface.imp().draw();
            surface.imp().draw();
            let refused_asks = BUILD_ATTEMPTS.get();
            let latched = matches!(*surface.imp().resources.borrow(), ResourceSlot::Refused);
            REFUSE_BUILD.set(false);

            assert_eq!(
                refused_asks, 1,
                "a context that refused the allocation must be asked once, not once per frame \
                 (PR #1199 review, MEDIUM 2)",
            );
            assert!(
                latched,
                "…because the refusal itself is latched in the slot, not just its warning",
            );

            // Out of the window and back in: `unrealize` replaces the slot, so
            // the refusal ends with the context that made it — by
            // construction, which is the whole reason the latch lives here.
            window.set_child(None::<&gtk::Widget>);
            assert!(
                matches!(*surface.imp().resources.borrow(), ResourceSlot::Unbuilt),
                "unrealize must leave a slot with nothing latched in it",
            );
            window.set_child(Some(&surface));
            for _ in 0..1000 {
                if surface.is_realized() && surface.width() > 0 {
                    break;
                }
                if !gtk::glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            assert!(
                surface.is_realized() && surface.error().is_none(),
                "the surface must come back with a context of its own",
            );
            surface.make_current();
            surface.imp().draw();

            assert_eq!(
                BUILD_ATTEMPTS.get(),
                2,
                "a fresh context is a fresh question: the allocation must be offered to it",
            );
            assert!(
                matches!(*surface.imp().resources.borrow(), ResourceSlot::Built(_)),
                "…and this one has no reason to refuse it",
            );

            window.destroy();
        }
    }
}

/// Whether the data texture must be re-uploaded for `incoming`.
///
/// **Public as a test seam**, and only for that: `trollshell`'s `shader_map`
/// drives this exact function over real `map_shader` output to count uploads
/// hermetically, which is the property #968 review M1 is about and which no
/// probe written beside it could establish (a parallel copy of a caching rule
/// agrees with itself by construction). Nothing in a shell calls it.
///
/// Identity, not equality: the reconciler's contract is that a node mapped onto
/// a second monitor, or re-mapped because a sibling moved, hands back the
/// **same** allocation (`shader_map` caches it per node). So a pointer compare
/// is the whole test, and a `false` here is a whole data texture that does not
/// cross the bus.
///
/// A free function so the rule is testable without a GL context — CI has none,
/// and "the same buffer uploads once" is exactly the claim a probe written
/// beside the real code would agree with by construction.
#[must_use]
pub fn would_upload(held: Option<&Arc<[u8]>>, incoming: &Arc<[u8]>) -> bool {
    !held.is_some_and(|held| Arc::ptr_eq(held, incoming))
}

/// The period `u_time` wraps on, in seconds. One hour.
///
/// **This is a resolution fix, not a taste one** (#968 review L6). `u_time` is
/// an `f32`, and `f32`'s ulp grows with magnitude: at 2.6e6 s (~30 days of
/// uptime) it is **0.25 s**, and at ~97 days it is a full second — so a shader
/// animating on `fract(u_time * 0.25)` would visibly judder, then freeze, on a
/// shell that had simply been up a while. Unwrapped seconds are a value whose
/// precision decays with how long the desktop has been running, which is the
/// worst possible failure mode: invisible in every test and every fresh
/// session.
///
/// An hour keeps the ulp at 0.06 ms — three orders of magnitude finer than a
/// frame — and is a round number a shader author can build against: any period
/// that divides 3600 (a second, a minute, four seconds, ten minutes) is
/// continuous across the wrap. A shader with a period that does *not* divide it
/// jumps once an hour; that is the documented cost, stated in the contract, and
/// it is a far smaller one than degrading forever.
///
/// **Nothing can lint that rule**, and the bundled reference shader broke it on
/// its first outing — `crates/hytte-plugin-preem-demo/shaders/spectrum.frag`
/// used `sin(u_time * 0.6)` (period 10.47 s), which stepped the ink colour in
/// one frame at every wrap. It now uses `2π/9` and says why, because the demo is
/// what a plugin author copies. If this constant ever moves, that file is the
/// one to re-check.
const TIME_WRAP_SECS: f64 = 3600.0;

/// Seconds since this surface's first frame, wrapped to [`TIME_WRAP_SECS`].
///
/// Extracted so the wrap is testable: everything else about `u_time` needs a GL
/// context, and "the value stays precise after a month of uptime" is not
/// something a running shell tells you until it is far too late.
#[allow(clippy::cast_possible_truncation)]
fn wrapped_seconds(elapsed: std::time::Duration) -> f32 {
    // `rem_euclid` rather than `%` so the result is never negative for any
    // input, including the zero-length first frame.
    (elapsed.as_secs_f64().rem_euclid(TIME_WRAP_SECS)) as f32
}

glib::wrapper! {
    /// A `gtk::GLArea` running a plugin-supplied fragment shader. See the
    /// [module docs](self).
    pub struct ShaderSurface(ObjectSubclass<imp::ShaderSurface>)
        @extends gtk::GLArea, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ShaderSurface {
    /// Build an empty surface (draws nothing until
    /// [`set_state`](Self::set_state)).
    ///
    /// `auto_render` is off — it renders when its state moves, not on every
    /// frame the compositor asks for — and the allowed API is pinned to
    /// **GLES**, so the dialect a plugin writes against is decided here rather
    /// than negotiated per driver. Depth and stencil are off: nothing a shader
    /// widget draws is three-dimensional.
    #[must_use]
    pub fn new() -> Self {
        let surface: Self = glib::Object::new();
        surface.set_auto_render(false);
        surface.set_has_depth_buffer(false);
        surface.set_has_stencil_buffer(false);
        surface.set_allowed_apis(gdk::GLAPI::GLES);
        surface
    }

    /// Point the surface at `state`, at a natural size of `width`×`height`
    /// logical pixels.
    ///
    /// A call carrying an equal state is a **no-op**: no render queued, no
    /// resize, nothing touched. The fast path is `Arc::ptr_eq`, which is what a
    /// node mapped onto a second monitor hits.
    pub fn set_state(&self, width: u32, height: u32, state: &Arc<ShaderState>) {
        let (render, resize) = self.imp().set_state(width, height, state);
        if resize {
            self.queue_resize();
        }
        if render {
            self.queue_render();
        }
    }

    /// Set which axis the surface is fitted on (#1387): the one the mount
    /// constrains, from which the other is derived.
    ///
    /// [`FitAxis::Width`](crate::FitAxis::Width) — the default — is
    /// height-for-width, what a sidebar card or a drawer page wants;
    /// [`FitAxis::Height`](crate::FitAxis::Height) is width-for-height, what a
    /// **bar** chip wants. The draw (which letterboxes either way) and the
    /// zero minimum are untouched. Queues a resize only on a real change.
    pub fn set_fit_axis(&self, fit: crate::FitAxis) {
        if self.imp().set_fit_axis(fit) {
            self.queue_resize();
        }
    }

    /// Whether this surface's own context failed to be created.
    #[must_use]
    pub fn has_error(&self) -> bool {
        self.error().is_some()
    }
}

impl Default for ShaderSurface {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Arc, COMPILE_FAILURE_REFUSED, DATA_UPLOAD_REFUSED, ProgramCache,
        RESOURCES_ALLOCATION_REFUSED, RefCell, ResourceSlot, SHADER_PREAMBLE, SHADER_VERT,
        ShaderFormat, ShaderState, TIME_WRAP_SECS, WARNED_SOURCES, WarnLatch, data_key, first_line,
        hgl, refuse_data_grid, source_key, warn_on_data_upload_failure, would_upload,
        wrapped_seconds,
    };

    /// **PR #1199 review, MEDIUM 2.** A refused allocation is asked for
    /// **once**, and the refusal is cleared by replacing the slot — which is
    /// the one thing `unrealize` does.
    ///
    /// The mechanism half of `a_refused_resource_build_is_asked_once_per_
    /// realisation` (which drives the real `draw` against a real context).
    /// [`ResourceSlot`] is generic for [`ProgramCache`]'s reason, so this
    /// drives **the shipped `ensure`** with no GL at all rather than a probe
    /// that agrees with itself.
    ///
    /// **Falsified** by making the `Err` arm leave the slot `Unbuilt` (the
    /// shipped shape, where only a `warned_resources` bool moved): the first
    /// count reads 10.
    #[test]
    fn a_refused_resource_slot_is_built_once_and_cleared_by_replacement() {
        let asks = std::cell::Cell::new(0_u32);
        let refuse = || {
            asks.set(asks.get() + 1);
            Err::<u32, &'static str>("the driver did not name a new vertex array")
        };

        let mut slot: ResourceSlot<u32> = ResourceSlot::default();
        assert!(
            slot.ensure(refuse).is_err(),
            "the first ask reports the refusal, so the caller can write its one line",
        );
        for _ in 0..9 {
            assert!(
                matches!(slot.ensure(refuse), Ok(None)),
                "…and every later frame is told there is nothing to draw, silently",
            );
        }
        assert_eq!(
            asks.get(),
            1,
            "a refused allocation must be asked for once, not once per frame \
             (PR #1199 review, MEDIUM 2)",
        );

        // What `unrealize` does: the whole slot goes, so the refusal goes with
        // the context that made it. No `clear` to forget to call.
        slot = ResourceSlot::default();
        let built = slot
            .ensure(|| {
                asks.set(asks.get() + 1);
                Ok::<u32, &'static str>(7)
            })
            .expect("a context with no reason to refuse builds");
        assert_eq!(built.copied(), Some(7), "a fresh slot builds");
        assert_eq!(asks.get(), 2, "…having asked exactly once more");

        // And a built slot is never rebuilt: the builder below would panic.
        let reused = slot
            .ensure(|| -> Result<u32, &'static str> {
                panic!("a built slot must never call its builder again")
            })
            .expect("nothing was asked");
        assert_eq!(reused.copied(), Some(7), "the same resources, every frame");
        assert_eq!(asks.get(), 2, "…and no further asks");
    }

    /// A counting builder, standing in for `hgl::Program::compile`. The cache is
    /// generic precisely so this drives **the shipped `ensure`**, not a
    /// re-statement of it — CI has no GL, and a parallel probe of a caching rule
    /// agrees with itself by construction.
    #[derive(Default)]
    struct Builder {
        builds: std::cell::Cell<u32>,
        fail: std::cell::Cell<bool>,
    }

    impl Builder {
        fn build(&self, _source: &str) -> Result<u32, &'static str> {
            self.builds.set(self.builds.get() + 1);
            if self.fail.get() {
                Err("ERROR: 0:3: 'fragColor' : undeclared identifier")
            } else {
                Ok(self.builds.get())
            }
        }
    }

    /// **The compile-once rule** (#893's headline claim): the same source is
    /// compiled once however many frames arrive, whether it comes back in the
    /// same allocation or an equal one.
    ///
    /// **Falsified** by deleting the `held` comparison in
    /// [`ProgramCache::ensure`] (or making it always `false`): the builder count
    /// rises with every frame and the first assertion goes red.
    #[test]
    fn the_same_source_is_compiled_once() {
        let builder = Builder::default();
        let mut cache: ProgramCache<u32> = ProgramCache::default();
        let source: Arc<str> = Arc::from("void main() { fragColor = u_fg; }");

        for _ in 0..8 {
            let program = cache
                .ensure(&source, |s| builder.build(s))
                .expect("compiles")
                .copied();
            assert_eq!(program, Some(1), "the same program, every frame");
        }
        assert_eq!(builder.builds.get(), 1, "one compile for eight frames");

        // A *different allocation* carrying the same text is still the same
        // source — which is the case a plugin that rebuilds its view every tick
        // actually produces.
        let equal: Arc<str> = Arc::from("void main() { fragColor = u_fg; }");
        assert!(!Arc::ptr_eq(&source, &equal), "distinct allocations");
        let program = cache
            .ensure(&equal, |s| builder.build(s))
            .expect("compiles")
            .copied();
        assert_eq!(program, Some(1));
        assert_eq!(builder.builds.get(), 1, "equal text does not recompile");
    }

    /// A changed source **does** recompile — the other half of the rule, and the
    /// half a cache that never invalidated would still pass the first test with.
    ///
    /// **Falsified** by keying the cache on nothing (returning the held program
    /// unconditionally): the second `assert_eq` sees the stale program.
    #[test]
    fn a_changed_source_recompiles() {
        let builder = Builder::default();
        let mut cache: ProgramCache<u32> = ProgramCache::default();

        let first: Arc<str> = Arc::from("void main() { fragColor = u_fg; }");
        let second: Arc<str> = Arc::from("void main() { fragColor = u_accent; }");

        assert_eq!(
            cache.ensure(&first, |s| builder.build(s)).unwrap().copied(),
            Some(1)
        );
        assert_eq!(
            cache
                .ensure(&second, |s| builder.build(s))
                .unwrap()
                .copied(),
            Some(2),
            "a new source links a new program"
        );
        assert_eq!(builder.builds.get(), 2);
        // …and going back recompiles too: the cache holds one program, not a
        // map. Stated rather than left implicit, because a reader could
        // reasonably expect an LRU here and there isn't one.
        assert_eq!(
            cache.ensure(&first, |s| builder.build(s)).unwrap().copied(),
            Some(3),
        );
    }

    /// A source that failed to compile is **not** retried, so a broken shader
    /// costs one compile for as long as the plugin keeps sending it — and a
    /// plugin that then fixes it recovers on the next frame.
    ///
    /// **Falsified** by dropping the `failed` latch: the builder count rises
    /// with every frame of a broken shader.
    #[test]
    fn a_failed_source_is_not_retried_but_a_fixed_one_recovers() {
        let builder = Builder::default();
        builder.fail.set(true);
        let mut cache: ProgramCache<u32> = ProgramCache::default();
        let broken: Arc<str> = Arc::from("void main() { fragColour = u_fg; }");

        assert!(
            cache.ensure(&broken, |s| builder.build(s)).is_err(),
            "the first frame reports the failure",
        );
        for _ in 0..8 {
            assert_eq!(
                cache.ensure(&broken, |s| builder.build(s)),
                Ok(None),
                "afterwards it is a known-bad source, silently",
            );
        }
        assert_eq!(builder.builds.get(), 1, "one compile for nine frames");

        builder.fail.set(false);
        let fixed: Arc<str> = Arc::from("void main() { fragColor = u_fg; }");
        assert_eq!(
            cache.ensure(&fixed, |s| builder.build(s)).unwrap().copied(),
            Some(2),
            "a corrected source compiles",
        );
    }

    /// The cache key covers the **assembled** source, not just the plugin's
    /// body: a build that changes the header or the preamble must invalidate
    /// every program, and a key over the body alone silently would not.
    ///
    /// It cannot assert "the header changed ⇒ the key changed" directly (the
    /// header is a `const`), so it asserts the property that makes that true:
    /// the key is a function of all three, and two bodies that differ get
    /// different keys.
    ///
    /// **Falsified** by hashing only `fragment` in [`source_key`]: the first
    /// assertion still passes, so the second — which pins that the header text
    /// is *in* the hashed material — is the one that goes red.
    #[test]
    fn the_cache_key_covers_the_assembled_source() {
        assert_ne!(source_key("a"), source_key("b"), "bodies key apart");
        assert_eq!(source_key("a"), source_key("a"), "and are deterministic");

        // The same material, hashed the same way, by hand: if `source_key`
        // stopped folding the header and the preamble in, this diverges.
        let by_hand = {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            crate::gl_surface::GLSL_HEADER.hash(&mut hasher);
            SHADER_PREAMBLE.hash(&mut hasher);
            "a".hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(source_key("a"), by_hand, "header + preamble + body");
    }

    /// The preamble is the versioned contract, so the names it declares are
    /// asserted rather than left to a doc comment three files away: the host
    /// sets every one of them on every draw, and a plugin's body reads them.
    ///
    /// **Falsified** by deleting any uniform line from [`SHADER_PREAMBLE`].
    #[test]
    fn the_preamble_declares_every_contract_name() {
        for name in [
            "in vec2 v_uv;",
            "out vec4 fragColor;",
            "uniform float u_time;",
            "uniform vec2 u_resolution;",
            "uniform float u_scale;",
            "uniform sampler2D u_data;",
            "uniform vec2 u_data_size;",
            "uniform vec4 u_bg;",
            "uniform vec4 u_fg;",
            "uniform vec4 u_accent;",
            "uniform vec4 u_success;",
            "uniform vec4 u_warning;",
            "uniform vec4 u_error;",
        ] {
            assert!(
                SHADER_PREAMBLE.contains(name),
                "the preamble must declare `{name}`",
            );
        }
        // No `#version` here — the header carries it, and two would not compile.
        assert!(!SHADER_PREAMBLE.contains("#version"));
        assert!(
            !SHADER_VERT.contains("#version"),
            "the vertex stage takes the same header",
        );
    }

    /// The texel widths the host sizes a buffer with, and the mapping onto
    /// `hytte-gl`'s formats. Wrong here and a data upload reads the wrong
    /// number of bytes.
    #[test]
    fn formats_carry_their_texel_width() {
        assert_eq!(ShaderFormat::R8.bytes_per_texel(), 1);
        assert_eq!(ShaderFormat::Rgba8.bytes_per_texel(), 4);
        assert_eq!(ShaderFormat::R32f.bytes_per_texel(), 4);
        assert_eq!(ShaderFormat::R8.as_gl(), hytte_gl::Format::R8);
        assert_eq!(ShaderFormat::Rgba8.as_gl(), hytte_gl::Format::Rgba8);
        assert_eq!(ShaderFormat::R32f.as_gl(), hytte_gl::Format::R32f);
    }

    /// The journal line takes the driver's first *non-empty* line, and says
    /// something rather than nothing for a driver that returns an empty log.
    #[test]
    fn the_driver_diagnostic_is_one_line() {
        assert_eq!(
            first_line("ERROR: 0:3: 'x' : undeclared\nERROR: 1 compilation error.\n"),
            "ERROR: 0:3: 'x' : undeclared",
        );
        assert_eq!(first_line("\n\n  padded  \nsecond\n"), "padded");
        assert_eq!(first_line(""), "(no driver diagnostic)");
        assert_eq!(first_line("   \n "), "(no driver diagnostic)");
    }

    // ── #968 review fixes ────────────────────────────────────────────────────

    /// A journal line for `source`, if the shipped composition would write one.
    ///
    /// Drives `ProgramCache::ensure` **and** `WarnLatch::claim` exactly the way
    /// `draw` does — the latch is asked only on the `Err` arm, never for a
    /// source that compiled. Written as a helper because the previous version of
    /// this test called `claim()` for a *good* source to stand in for the fixed
    /// shader in between, which the shell never does; its final assertion then
    /// pinned behaviour production cannot reach (#968 second review).
    fn compile_and_maybe_warn(
        cache: &mut ProgramCache<u32>,
        latch: &mut WarnLatch,
        builder: &Builder,
        source: &str,
        broken: bool,
    ) -> bool {
        let source: Arc<str> = Arc::from(source);
        builder.fail.set(broken);
        match cache.ensure(&source, |s| builder.build(s)) {
            Ok(_) => false,
            Err(failure) => latch.claim(failure.key),
        }
    }

    /// **M2.** The journal latch is keyed by **source**, so a plugin that ships
    /// a broken shader, fixes it, then breaks it *differently* gets a line for
    /// each break — driven through the shipped composition rather than by
    /// poking `claim` directly.
    ///
    /// The bug this replaces was a `Cell<bool>` set on the first failure and
    /// never cleared: the second distinct broken source was compiled, failed,
    /// blanked the widget — and logged nothing, ever again. That sequence is
    /// inside the design's own contract ("a *changed* source recompiles"), and
    /// the diagnostic it swallowed is the one the whole
    /// "broken shader → placeholder + one warning" story rests on.
    ///
    /// **A → good B → A stays silent**, and that is the stated rule rather than
    /// an accident: a successful compile never reaches the latch, so A is still
    /// remembered when it comes back. It was already reported — and since
    /// #1180 item 2 it is not recompiled either, because a good build no
    /// longer clears `failed` (it used to, which is precisely what made the
    /// alternating case pay a compile per frame).
    ///
    /// **Falsified** by making [`WarnLatch::claim`] a one-way bool (`if
    /// !self.said.is_empty() { return false }`): the "SECOND broken source"
    /// assertion goes red, which is exactly the shipped-bug behaviour.
    #[test]
    fn the_compile_warning_latch_is_per_source_not_per_surface() {
        const A: &str = "void main() { fragColourA = u_fg; }";
        const B: &str = "void main() { fragColor = u_fg; }";
        const C: &str = "void main() { fragColourC = u_fg; }";

        let builder = Builder::default();
        let mut cache: ProgramCache<u32> = ProgramCache::default();
        let mut latch = WarnLatch::default();

        assert!(
            compile_and_maybe_warn(&mut cache, &mut latch, &builder, A, true),
            "the first broken source is reported",
        );
        for _ in 0..8 {
            assert!(
                !compile_and_maybe_warn(&mut cache, &mut latch, &builder, A, true),
                "…and then goes quiet while it persists",
            );
        }
        assert!(
            !compile_and_maybe_warn(&mut cache, &mut latch, &builder, B, false),
            "a source that compiles writes no failure line at all",
        );
        assert!(
            compile_and_maybe_warn(&mut cache, &mut latch, &builder, C, true),
            "a SECOND broken source must be reported, not swallowed",
        );
        assert!(
            !compile_and_maybe_warn(&mut cache, &mut latch, &builder, C, true),
            "…once",
        );
        assert!(
            !compile_and_maybe_warn(&mut cache, &mut latch, &builder, A, true),
            "and A, already reported, stays quiet when it comes back",
        );
    }

    /// **M2 residual (#968 second review), and #1180 item 2.** Two broken
    /// sources **alternating** cost two journal lines *and two compiles* in
    /// total, not one of each per frame.
    ///
    /// A one-entry MRU bounded the log only while at most one broken source was
    /// in play: alternation evicted the other key every frame, so every frame
    /// wrote a line — measured at 10 for 10 frames. The bound is what the latch
    /// is *for*, so it has to hold under the case a one-slot cache breaks on.
    ///
    /// The **compile** count is #1180's one-line addition, and it failed on
    /// the day it was written: #968 fixed the log's one-slot latch and left
    /// `ProgramCache::failed` a one-slot `Option`, so the same alternation
    /// that used to write 10 lines still handed the driver 10 compiles,
    /// synchronously, inside the render callback. Both numbers now come from
    /// the same bound ([`FAILED_SOURCES`] is [`WARNED_SOURCES`]).
    ///
    /// **Falsified** by shrinking [`WARNED_SOURCES`] to `1`: the line count is
    /// 10 and so is the compile count.
    #[test]
    fn two_broken_sources_alternating_cost_two_lines_and_two_compiles() {
        const A: &str = "void main() { fragColourA = u_fg; }";
        const B: &str = "void main() { fragColourB = u_fg; }";

        let builder = Builder::default();
        let mut cache: ProgramCache<u32> = ProgramCache::default();
        let mut latch = WarnLatch::default();

        let mut lines = 0_u32;
        for frame in 0..10 {
            let source = if frame % 2 == 0 { A } else { B };
            if compile_and_maybe_warn(&mut cache, &mut latch, &builder, source, true) {
                lines += 1;
            }
        }
        assert_eq!(lines, 2, "two distinct broken sources, two lines");
        assert_eq!(
            builder.builds.get(),
            2,
            "…and two compiles: a source the cache knows is broken must not be handed back to \
             the driver just because another broken source arrived in between (#1180 item 2)",
        );

        // The bound holds, and it is the right way round: `WARNED_SOURCES` more
        // distinct broken sources evict A, so A is reported a *second* time
        // rather than blanking the widget in silence.
        for n in 0..WARNED_SOURCES {
            let source = format!("void main() {{ fragColour{n} = u_fg; }}");
            if compile_and_maybe_warn(&mut cache, &mut latch, &builder, &source, true) {
                lines += 1;
            }
        }
        assert_eq!(
            lines as usize,
            2 + WARNED_SOURCES,
            "each new distinct broken source is reported once",
        );
        assert!(
            compile_and_maybe_warn(&mut cache, &mut latch, &builder, A, true),
            "A was evicted by the bound, so it is reported again rather than \
             silently blanking the widget",
        );
    }

    /// **L2.** A source whose hash collides with a latched-**failed** key is
    /// still handed to the driver: `failed` closes the collision with a byte
    /// compare, exactly as `held` does.
    ///
    /// Before this, `failed: Option<u64>` refused a colliding source without
    /// ever compiling it and without a journal line — a silently blank widget
    /// for a shader that is fine. Astronomically unlikely with 64-bit `SipHash`
    /// over two sources in one widget's lifetime, which is why it is a one-word
    /// guard; but the module docs claimed the guard already existed.
    ///
    /// The collision is *simulated* rather than found (finding one is the point
    /// of a cryptographic hash): the cache is put into the exact state a
    /// collision would produce — a `failed` entry whose key equals the incoming
    /// key but whose source does not — and the shipped comparison is asked.
    ///
    /// **Falsified** by comparing only the key in `ensure`'s `failed` arm: the
    /// good source comes back `Ok(None)` with `builds == 0`.
    #[test]
    fn a_failed_key_collision_still_reaches_the_driver() {
        let builder = Builder::default();
        let mut cache: ProgramCache<u32> = ProgramCache::default();
        let good: Arc<str> = Arc::from("void main() { fragColor = u_fg; }");

        // The state a collision would leave: same key, different source.
        cache
            .failed
            .push_back((source_key(&good), Arc::from("a different source")));

        assert_eq!(
            cache.ensure(&good, |s| builder.build(s)).unwrap().copied(),
            Some(1),
            "a source that merely collides with a failed key must still compile",
        );
        assert_eq!(builder.builds.get(), 1, "the driver was actually asked");
    }

    /// **L7.** `would_upload` is identity, not equality: the same allocation
    /// uploads once however many renders arrive, and a *different* allocation
    /// with the same bytes uploads again.
    ///
    /// The second half is not a wart — it is what makes the rule cheap and
    /// sound. Comparing 4 MiB per render to avoid an upload would cost more than
    /// the upload; the reconciler's contract is that an unchanged node hands
    /// back the same `Arc`, which `shader_map`'s per-node cache now actually
    /// honours (#968 review M1).
    ///
    /// **Falsified** by making `would_upload` return `true` unconditionally: the
    /// counting probe below rises with every frame.
    #[test]
    fn the_same_buffer_uploads_once_however_many_renders_arrive() {
        let shared: Arc<[u8]> = Arc::from(&[1u8, 2, 3, 4][..]);
        let mut held: Option<Arc<[u8]>> = None;
        let mut uploads = 0_u32;

        // Twenty renders of one unchanged frame — two monitors at 10 Hz.
        for _ in 0..20 {
            if would_upload(held.as_ref(), &shared) {
                uploads += 1;
                held = Some(Arc::clone(&shared));
            }
        }
        assert_eq!(uploads, 1, "one upload for twenty renders");

        // A genuinely new frame uploads.
        let next: Arc<[u8]> = Arc::from(&[9u8, 9, 9, 9][..]);
        assert!(would_upload(held.as_ref(), &next));

        // Equal bytes in a distinct allocation upload too, and that is the
        // documented trade rather than a defect.
        let equal: Arc<[u8]> = Arc::from(&[1u8, 2, 3, 4][..]);
        assert!(!Arc::ptr_eq(&shared, &equal));
        assert!(would_upload(Some(&shared), &equal));
    }

    /// The wrap period as an `f32`, for the range assertion below. `3600.0` is
    /// exactly representable, so the cast is lossless — but the lint cannot know
    /// that from a `const`, and burying an `allow` inside the assertion would
    /// hide it from a reader.
    #[allow(clippy::cast_possible_truncation)]
    fn wrap_secs_f32() -> f32 {
        TIME_WRAP_SECS as f32
    }

    /// **L6.** `u_time` wraps hourly, so its `f32` resolution does not decay
    /// with the shell's uptime.
    ///
    /// Unwrapped, `origin.elapsed()` as an `f32` has a 0.25 s ulp after a month
    /// and a 1 s ulp after three — a shader animating on it would judder, then
    /// freeze, on a desktop that had simply been left running. That is a defect
    /// no test and no fresh session can see, which is why the wrap is a constant
    /// with a test rather than a comment.
    ///
    /// **Falsified** by dropping the `rem_euclid`: the month-long case comes
    /// back 2.6e6 and the resolution assertion goes red.
    #[test]
    fn u_time_wraps_hourly_and_keeps_its_resolution() {
        use std::time::Duration;

        assert!((wrapped_seconds(Duration::ZERO) - 0.0).abs() < f32::EPSILON);
        assert!((wrapped_seconds(Duration::from_millis(1500)) - 1.5).abs() < 1e-6);

        // One month of uptime: the value stays inside the hour…
        let month = Duration::from_hours(30 * 24);
        let t = wrapped_seconds(month);
        assert!(
            (0.0..wrap_secs_f32()).contains(&t),
            "wrapped into the period, got {t}",
        );
        // …and a millisecond later is still a *different* number, which is the
        // whole point. Unwrapped, 2.6e6 s has an ulp of 0.25 s and this fails.
        let later = wrapped_seconds(month + Duration::from_millis(1));
        assert_ne!(
            t.to_bits(),
            later.to_bits(),
            "a millisecond must still move u_time after a month of uptime",
        );

        // Exactly on the boundary the clock restarts, continuously for any
        // period that divides the wrap — which is what the contract promises.
        let hour = Duration::from_secs_f64(TIME_WRAP_SECS);
        assert!(wrapped_seconds(hour).abs() < 1e-3);
        assert!((wrapped_seconds(hour + Duration::from_millis(250)) - 0.25).abs() < 1e-3);
    }

    // ── #1023 item 1: the data-upload latch is keyed, not a bare bool ───────

    /// `data_key` really does key on every field it claims to — a collision
    /// between two distinct shapes would silently reunite two latches that
    /// should stay independent.
    ///
    /// **Falsified** by hashing only `width` (or only `height`, or dropping
    /// `format`) in [`data_key`]: one of the `assert_ne!`s below goes red.
    #[test]
    fn data_key_distinguishes_width_height_and_format() {
        let base = data_key(64, 64, ShaderFormat::R8);
        assert_ne!(
            base,
            data_key(65, 64, ShaderFormat::R8),
            "width must matter"
        );
        assert_ne!(
            base,
            data_key(64, 65, ShaderFormat::R8),
            "height must matter"
        );
        assert_ne!(
            base,
            data_key(64, 64, ShaderFormat::Rgba8),
            "format must matter",
        );
        assert_eq!(
            base,
            data_key(64, 64, ShaderFormat::R8),
            "and it is deterministic",
        );
    }

    /// **#1023 item 1 / #1020 review MEDIUM 1.** The data-upload journal
    /// latch is keyed by shape, so a **second, differently shaped** refused
    /// grid gets its own line instead of being swallowed by the first.
    ///
    /// Driven directly against [`WarnLatch::claim`] with [`data_key`]-shaped
    /// keys — the same seam `the_compile_warning_latch_is_per_source_not_per_surface`
    /// drives for `warned_compile` — because reaching the real call site
    /// needs a GL context this crate's hermetic suite does not have; what is
    /// under test here is the keying, which is exactly what the shipped bug
    /// got wrong.
    ///
    /// **Falsified** by reverting `warned_data` to a bare `Cell<bool>` (i.e.
    /// asking this test to drive `Cell<bool>::replace(true)` instead of
    /// `WarnLatch::claim`): the "a second, DIFFERENT refused shape" assertion
    /// goes red — that is the #1020-shipped behaviour this fixes.
    #[test]
    fn a_second_differently_shaped_refused_grid_still_gets_its_own_line() {
        let mut latch = WarnLatch::default();

        let a = data_key(64, 64, ShaderFormat::R8);
        let b = data_key(128, 1, ShaderFormat::Rgba8);

        assert!(latch.claim(a), "the first refused shape is reported");
        for _ in 0..8 {
            assert!(!latch.claim(a), "…and then goes quiet while it persists");
        }
        assert!(
            latch.claim(b),
            "a second, DIFFERENT refused shape must be reported, not swallowed \
             (#1023 item 1; shipped as #1020's MEDIUM 1)",
        );
        assert!(!latch.claim(b), "…once");
        assert!(!latch.claim(a), "and a, already reported, stays quiet");
    }

    // ── #1023 item 4: the refusal message describes what actually happens ──

    /// The data-refusal message says the surface **keeps its last frame**,
    /// not that it "draws nothing" — #1020's shipped wording, and #1020's
    /// review LOW 3: the early return in `draw` happens before
    /// `narrow_to_fit_rect`, the only thing that clears, so a refused upload
    /// after at least one good frame leaves that frame on screen rather than
    /// going blank.
    ///
    /// **Falsified** by reverting the message to #1020's "the widget draws
    /// nothing until the plugin sends a grid this driver will take".
    #[test]
    fn the_data_refusal_message_says_the_last_frame_stays_not_that_nothing_draws() {
        assert!(
            DATA_UPLOAD_REFUSED.contains("keeps whatever it last successfully drew"),
            "message must say the widget's last frame stays up: {DATA_UPLOAD_REFUSED:?}",
        );
        assert!(
            !DATA_UPLOAD_REFUSED.contains("draws nothing"),
            "must not claim the widget goes blank when the last frame is still showing: \
             {DATA_UPLOAD_REFUSED:?}",
        );
    }

    /// **PR #1031 review L2.** `draw`'s other two early-return arms —
    /// resources-allocation failure and compile failure — return before
    /// `narrow_to_fit_rect` exactly like the data-upload arm does, so
    /// [`DATA_UPLOAD_REFUSED`]'s own reasoning for not claiming "draws
    /// nothing" applies to them too. #1020 shipped both of them still
    /// saying it, twenty-five and sixty lines from the site item 4 actually
    /// fixed.
    ///
    /// **Falsified** by reverting either
    /// [`RESOURCES_ALLOCATION_REFUSED`] or [`COMPILE_FAILURE_REFUSED`] to
    /// #1020's wording ("… it draws nothing …" / "… the widget draws
    /// nothing …").
    #[test]
    fn none_of_draws_three_early_return_messages_claim_the_widget_draws_nothing() {
        for msg in [
            DATA_UPLOAD_REFUSED,
            RESOURCES_ALLOCATION_REFUSED,
            COMPILE_FAILURE_REFUSED,
        ] {
            assert!(
                !msg.contains("draws nothing"),
                "none of draw()'s early-return arms may claim the widget draws nothing — \
                 narrow_to_fit_rect (the only thing that clears) is never reached from any of \
                 them (#1023 item 4; PR #1031 review L2): {msg:?}",
            );
            assert!(
                msg.contains("keeps whatever it last successfully drew"),
                "…and each should say what actually happens instead: {msg:?}",
            );
        }
    }

    // ── PR #1031 review M2: the key/warn composition, not just its halves ──

    /// Count the `tracing` events this module emits while `emit` runs.
    ///
    /// A local twin of `gl_surface::tests::counting_events` /
    /// `shader_map::tests::counting_events` — see either's longer doc for
    /// why `tracing_core`'s per-callsite, process-wide `Interest` cache
    /// makes this necessary at all.
    ///
    /// **The warm-up is unconditional, not conditional on today's test
    /// roster** (PR #1031 review M1). It is true *right now* that nothing
    /// else in this crate's suite reaches `hytte_ui::shader_surface`'s
    /// `tracing::warn!` callsites — `draw` is their only production caller
    /// and no test drives it, since this file has no `imp::tests`. That is
    /// exactly the argument `gl_surface`'s twin made one round ago, and the
    /// same round invalidated it by adding a `#[gtk::test]` that drives
    /// `draw` on any machine with a driver: a subscriber-less first hit
    /// caches `Interest::never()` for the callsite process-wide and blanks
    /// the count here with `left: 0, right: 2` (#991/#1014/#1022). The
    /// warm-up costs three lines and one silent `warn!`, and it makes the
    /// helper correct regardless of what the next test in this file does.
    fn counting_events(emit: impl FnOnce()) -> u32 {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicU32, Ordering};

        const TARGET: &str = "hytte_ui::shader_surface";
        struct Counting(StdArc<AtomicU32>);
        impl tracing::Subscriber for Counting {
            fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
                meta.target().starts_with(TARGET)
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::Id {
                tracing::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::Id, _: &tracing::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                if event.metadata().target().starts_with(TARGET) {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
            fn enter(&self, _: &tracing::Id) {}
            fn exit(&self, _: &tracing::Id) {}
        }

        // Warm-up: register this module's `warn!` callsites while no
        // subscriber is installed, so the `Dispatch::new` below rebuilds
        // their `Interest` against the counting one. See this function's doc.
        warn_on_data_upload_failure(
            &RefCell::new(WarnLatch::default()),
            &state_with_data_size((0, 0)),
            &hgl::Error::TextureSize {
                size: (0, 0),
                limit: 0,
            },
        );

        let count = StdArc::new(AtomicU32::new(0));
        tracing::subscriber::with_default(Counting(StdArc::clone(&count)), emit);
        count.load(Ordering::Relaxed)
    }

    /// A minimal well-formed `ShaderState` for the composition test below.
    fn state_with_data_size(data_size: (u32, u32)) -> ShaderState {
        ShaderState {
            fragment: Arc::from("void main() {}"),
            data: Arc::from(&[0u8; 4][..]),
            format: ShaderFormat::R8,
            data_size,
            scale: 1,
            values: Vec::new(),
        }
    }

    /// **PR #1031 review M2.** The refusal reaches `warned_data` and a real
    /// journal line through [`warn_on_data_upload_failure`] — the exact
    /// function `draw`'s data-upload arm calls, keyed by
    /// [`data_upload_key`]'s translation of the real `ShaderState` the site
    /// reads, not a constant and not `data_key`/`WarnLatch` exercised in
    /// isolation by this file's other two tests.
    ///
    /// `hgl::Error` is constructed by hand rather than through a real
    /// `Texture::new` refusal — the driver-refusal case itself still needs
    /// real GL, but everything downstream of it, which is what item 1
    /// actually fixed, does not, and this test needs no feature gate and no
    /// display to run. Since the second fix round (review H1) this *is* the
    /// whole reporting half: `upload_data` calls this and returns `None`, so
    /// there is no `Result` and no skip-flag left at `draw`'s call site for
    /// a one-line mutation to drop.
    ///
    /// **Falsified** by replacing [`data_upload_key`]'s body with a
    /// constant (PR #1031 review's own mutation, translated to this now-
    /// hoisted site — the original was `let key = 0_u64;` inline at the old
    /// call site): the "a different shape must cost its own line" count
    /// drops from 2 to 1. Also red on emptying this function's body.
    #[test]
    fn a_data_upload_failure_reaches_the_widgets_own_latch_and_journal_line() {
        let latch = RefCell::new(WarnLatch::default());
        let base = state_with_data_size((100_000, 1));
        let different = state_with_data_size((100_001, 1));
        let err = || hgl::Error::TextureSize {
            size: (100_000, 1),
            limit: 4096,
        };

        let emitted = counting_events(|| {
            warn_on_data_upload_failure(&latch, &base, &err());
            // A repeat of the SAME shape must not re-warn…
            warn_on_data_upload_failure(&latch, &base, &err());
            // …while a DIFFERENT one still earns its own line.
            warn_on_data_upload_failure(&latch, &different, &err());
        });
        assert_eq!(
            emitted, 2,
            "a repeated refusal of the same shape must cost one journal line; a DIFFERENT \
             refused shape must cost its own (#1023 item 1; PR #1031 review M2 — this drives \
             the composition upload_data actually calls, not data_key/WarnLatch in isolation)",
        );
        assert_eq!(
            latch.borrow().said.len(),
            2,
            "…and both shapes are latched, keyed by data_upload_key, so a later repeat of \
             either stays quiet",
        );
    }

    /// **PR #1031 third-pass review LOW 2(b) (#1046).** The refusal arm's
    /// *state* half, pinned with no GL context: on a refused reallocation
    /// the shape must **not** advance, or the next frame skips the retry
    /// and samples a texture with no storage behind it — the pre-#977 bug,
    /// restored verbatim (`upload_data`'s own comment at its call site
    /// explains why).
    ///
    /// **The shape assertion below is now a belt-and-braces check, not the
    /// only line of defence** (PR #1048 fix round, LOW 2): since
    /// [`refuse_data_grid`] takes `_data_shape` by `&`, not `&mut`, adding
    /// `*data_shape = shape;` to it (the very assignment the `Ok` arm makes
    /// two lines below the refusal in `upload_data`) no longer compiles at
    /// all — `error[E0594]`, caught before `cargo test` ever runs, not
    /// merely by it. What this test still exercises live is
    /// `data_source.is_none()`, which the type system does not pin: nothing
    /// stops `refuse_data_grid` from writing `Some(..)` back into
    /// `data_source`, so that half remains a real, falsifiable assertion.
    #[test]
    fn refusing_a_data_grid_does_not_advance_its_shape() {
        let data_shape = (4_u32, 4_u32, ShaderFormat::R8);
        let mut data_source: Option<Arc<[u8]>> = Some(Arc::from(&[0u8; 4][..]));
        let warned = RefCell::new(WarnLatch::default());
        let state = state_with_data_size((8, 8));
        let error = hgl::Error::TextureSize {
            size: (8, 8),
            limit: 4096,
        };

        refuse_data_grid(&data_shape, &mut data_source, &warned, &state, &error);

        assert_eq!(
            data_shape,
            (4, 4, ShaderFormat::R8),
            "a refused reallocation must not advance the shape — the next frame has to retry \
             the same allocation, not sample a texture with no storage behind it (pre-#977 bug); \
             compiler-enforced since PR #1048, so this assertion cannot go red without the \
             function's own signature changing back to `&mut`",
        );
        assert!(
            data_source.is_none(),
            "the source must still be forgotten so a later successful upload is not skipped as \
             an unchanged repeat",
        );
    }
}

// ── #1387: the size request (needs a display, not a GL context) ──────────────

#[cfg(all(test, feature = "system-tests"))]
mod gtk_tests {
    use super::{ShaderFormat, ShaderState, ShaderSurface};
    use crate::FitAxis;
    use gtk::prelude::*;
    use std::sync::Arc;

    /// A surface at 188×70 — the same readout geometry #1387 is about, here as
    /// a plugin-supplied shader node rather than a preem one. Never realized,
    /// so no `GdkGLContext` is created: `measure`/`request_mode` are the
    /// widget's own vfuncs and run on any display.
    fn wide_surface() -> ShaderSurface {
        let s = ShaderSurface::new();
        let state = Arc::new(ShaderState {
            fragment: Arc::from("void main() { fragColor = vec4(1.0); }"),
            data: Arc::from(&[0u8; 4][..]),
            format: ShaderFormat::Rgba8,
            data_size: (1, 1),
            scale: 1,
            values: Vec::new(),
        });
        s.set_state(188, 70, &state);
        s
    }

    /// The #1387 fix through the widget: fitted on its **height** — a bar chip
    /// — it asks for the width it is going to draw, not the one it would
    /// letterbox that drawing inside.
    #[gtk::test]
    fn a_height_fitted_surface_measures_width_for_height() {
        let s = wide_surface();
        s.set_fit_axis(FitAxis::Height);
        assert_eq!(s.request_mode(), gtk::SizeRequestMode::WidthForHeight);
        let (min_w, nat_w, _, _) = s.measure(gtk::Orientation::Horizontal, 28);
        assert_eq!(nat_w, 75, "a 188×70 surface 28 px tall is 75 px wide");
        assert_ne!(nat_w, 188, "…and not the whole natural width (#1387)");
        assert_eq!(min_w, 0);
        assert_eq!(s.measure(gtk::Orientation::Vertical, -1).1, 70);
        assert_eq!(s.measure(gtk::Orientation::Vertical, 188).1, 70);
    }

    /// The default is unchanged, and the flip is reversible.
    #[gtk::test]
    fn the_default_fit_axis_is_the_pre_1387_behaviour() {
        let s = wide_surface();
        assert_eq!(s.request_mode(), gtk::SizeRequestMode::HeightForWidth);
        assert_eq!(s.measure(gtk::Orientation::Horizontal, 28).1, 188);
        assert_eq!(s.measure(gtk::Orientation::Vertical, 188).1, 70);
        s.set_fit_axis(FitAxis::Height);
        assert_eq!(s.measure(gtk::Orientation::Horizontal, 28).1, 75);
        s.set_fit_axis(FitAxis::Width);
        assert_eq!(s.request_mode(), gtk::SizeRequestMode::HeightForWidth);
        assert_eq!(s.measure(gtk::Orientation::Horizontal, 28).1, 188);
    }
}

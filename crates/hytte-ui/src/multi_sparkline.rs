//! Multi-series time-series visualization (GNOME-System-Monitor-style).
//! Owns N fixed-capacity ring buffers of `f64` samples and renders each
//! as its own anti-aliased smooth (Catmull-Rom) curve via cairo, one
//! evenly-spread HSL hue per series. The sibling of
//! [`Sparkline`](crate::Sparkline): same ring buffer + cairo draw shape, but
//! N smoothed curves instead of one.
//!
//! Unlike `Sparkline` (whose single line resolves through the widget's GTK4
//! theme color), the per-series colors are **generated** — `hue = i / count`
//! around the full circle at a fixed saturation/lightness tuned for a dark
//! UI — so the palette scales to any series count (8, 16, 32+ cores) without
//! repeating, matching GNOME System Monitor's per-core hue spread. A caller
//! whose series are things with an identity of their own (the Power drawer's
//! batteries, #1667) can name each series' colour instead, with
//! [`MultiSparkline::set_series_colors`], so a series keeps its colour
//! whatever its position.
//!
//! A series can carry **gaps**, as [`Sparkline`](crate::Sparkline) can
//! (#1667): [`MultiSparkline::set_series_with_gaps`] takes `Option<f64>`s, a
//! `None` breaks that series' curve, and each unbroken run is smoothed on its
//! own, with a lone sample between two gaps drawn as a dot. The plain setters
//! never store a gap, `NaN` included, so a caller that never asked for one
//! draws exactly as before.
//!
//! Used by `trollshell`'s stats page CPU card for the per-core history graph,
//! and by the plugin reconciler's `Node::MultiSparkline` (#1419), so a plugin
//! page draws the same graph; designed to be reusable for any future
//! multi-series history surface.
//!
//! # Example
//!
//! ```ignore
//! let g = MultiSparkline::new(60);
//! g.set_domain_max(Some(1.0));   // fractions in 0..=1 (per-core load)
//! container.append(g.widget());
//!
//! // Each tick, push one snapshot — one value per series:
//! g.push_frame(&cpu_load.per_core);
//! ```

use gtk::prelude::*;
use gtk::{cairo, gdk};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use crate::sparkline::{DOT_RADIUS, LINE_WIDTH, has_gap, runs};

/// Saturation of the generated per-series hues (`0.0..=1.0`). Tuned vivid but
/// not neon so lines stay legible on a dark background.
const SERIES_SATURATION: f64 = 0.65;
/// Lightness of the generated per-series hues (`0.0..=1.0`). Mid-bright so the
/// colors read clearly over a dark UI without washing out.
const SERIES_LIGHTNESS: f64 = 0.6;
/// Stroke alpha. Slightly translucent so overlapping core lines remain
/// distinguishable where they cross.
const STROKE_ALPHA: f64 = 0.85;

/// A multi-series sparkline widget (one generated hue per series). Cheap to
/// clone (refcounted internals); see the module docs for the model.
#[derive(Clone)]
pub struct MultiSparkline {
    inner: gtk::DrawingArea,
    /// One ring buffer per series. The outer length is the series count; it is
    /// reset (cleared and re-sized) whenever a pushed frame's width changes, so
    /// a changing core count is handled gracefully. `None` is a gap, which only
    /// [`Self::set_series_with_gaps`] ever stores.
    series: Rc<RefCell<Vec<VecDeque<Option<f64>>>>>,
    capacity: usize,
    domain_max: Rc<Cell<Option<f64>>>,
    /// The colours [`Self::set_series_colors`] named, by series index. A
    /// series past the end of the list (every series, by default) draws in its
    /// generated hue.
    colors: Rc<RefCell<Vec<gdk::RGBA>>>,
}

impl MultiSparkline {
    /// Build a multi-series sparkline that retains the most recent `capacity`
    /// frames per series. `capacity` MUST be > 0 (panics otherwise — caller
    /// error).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "MultiSparkline capacity must be > 0");

        let inner = gtk::DrawingArea::new();
        // `hytte-`, not `ts-` (#1177, the #1180 item 7 precedent `sparkline.rs`
        // set for its own `hytte-sparkline`). The widget is built here, in the
        // library, so the library's own stylesheet has to be able to give it
        // a default — a bare `GtkDrawingArea`'s minimum height is 0, and this
        // one carries no theme color of its own (the per-series colors are
        // generated in Rust), but it still needs *some* height default or a
        // second shell built on `hytte` gets a collapsed strip. It used to be
        // stamped `ts-multi-sparkline`, a name only `trollshell`'s stylesheet
        // defines, which is a namespace `hytte-ui` does not own.
        inner.add_css_class("hytte-multi-sparkline");

        let series: Rc<RefCell<Vec<VecDeque<Option<f64>>>>> = Rc::new(RefCell::new(Vec::new()));
        let domain_max: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));
        let colors: Rc<RefCell<Vec<gdk::RGBA>>> = Rc::default();

        let series_for_draw = series.clone();
        let domain_max_for_draw = domain_max.clone();
        let colors_for_draw = colors.clone();
        inner.set_draw_func(move |_area, cr, width, height| {
            let series: Vec<Vec<Option<f64>>> = series_for_draw
                .borrow()
                .iter()
                .map(|ring| ring.iter().copied().collect())
                .collect();
            draw(
                cr,
                &series,
                width,
                height,
                domain_max_for_draw.get(),
                &colors_for_draw.borrow(),
            );
        });

        Self {
            inner,
            series,
            capacity,
            domain_max,
            colors,
        }
    }

    /// The underlying widget. Cheap clone (GTK refcount).
    #[must_use]
    pub fn widget(&self) -> &gtk::DrawingArea {
        &self.inner
    }

    /// How many frames each series' ring keeps: the `capacity` it was built
    /// with.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Push one frame: one sample per series, in series order. Drops the oldest
    /// frame per series once at capacity, and queues a redraw.
    ///
    /// If `frame.len()` differs from the current series count (e.g. the first
    /// real frame after construction, or a CPU hot-plug changing the core
    /// count), the buffers are reset to the new width and history restarts.
    pub fn push_frame(&self, frame: &[f64]) {
        {
            let mut series = self.series.borrow_mut();
            if series.len() != frame.len() {
                series.clear();
                series.resize_with(frame.len(), || VecDeque::with_capacity(self.capacity));
            }
            for (buf, &sample) in series.iter_mut().zip(frame.iter()) {
                if buf.len() == self.capacity {
                    buf.pop_front();
                }
                buf.push_back(Some(sample));
            }
        }
        self.inner.queue_draw();
    }

    /// Replace every series' ring with `frames` (one ring per series, oldest
    /// first, most recent last), keeping at most `capacity` trailing samples per
    /// series. The multi-series twin of [`Sparkline::set_samples`]: for when the
    /// history is owned elsewhere — the sensors service (#338) republishes the
    /// whole per-core window as a snapshot each tick, so a lazily-built per-core
    /// row backfills instantly instead of opening to empty/short graphs. Queues
    /// a redraw.
    ///
    /// The series count is taken from `frames.len()` — a differing width just
    /// re-seeds to the new width (matching [`push_frame`]'s hot-plug reset).
    ///
    /// [`Sparkline::set_samples`]: crate::Sparkline::set_samples
    /// [`push_frame`]: Self::push_frame
    pub fn set_frames(&self, frames: &[VecDeque<f64>]) {
        {
            let mut series = self.series.borrow_mut();
            series.clear();
            for frame in frames {
                let skip = frame.len().saturating_sub(self.capacity);
                series.push(frame.iter().skip(skip).copied().map(Some).collect());
            }
        }
        self.inner.queue_draw();
    }

    /// [`set_frames`](Self::set_frames) over plain slices: replace every
    /// series' ring with `series` (one window per series, oldest first),
    /// keeping at most `capacity` trailing samples per series, and queue a
    /// redraw.
    ///
    /// The form a caller holding `Vec<Vec<f64>>` wants — the plugin reconciler
    /// (#1419) holds the wire's windows that way, and `set_frames` would make
    /// it copy each one into a `VecDeque` only to have it copied again here.
    /// It also **reuses** the rings it already has: a graph re-pointed at a
    /// same-width snapshot every second clears and refills its buffers in
    /// place rather than reallocating one per series, and a ring still grows
    /// only to what it is handed, never to `capacity` up front. A differing
    /// width re-seeds to the new width, as `set_frames` does.
    pub fn set_series<S: AsRef<[f64]>>(&self, series: &[S]) {
        {
            let mut rings = self.series.borrow_mut();
            rings.resize_with(series.len(), VecDeque::new);
            for (ring, window) in rings.iter_mut().zip(series) {
                let window = window.as_ref();
                let skip = window.len().saturating_sub(self.capacity);
                ring.clear();
                ring.extend(window[skip..].iter().copied().map(Some));
            }
        }
        self.inner.queue_draw();
    }

    /// [`set_series`](Self::set_series) for series with **gaps** (#1667):
    /// replace every series' ring with `series` (one window per series, oldest
    /// first), keeping at most `capacity` trailing samples per series, and
    /// queue a redraw. A `None` keeps its slot on the time axis and breaks that
    /// series' curve there; see the module docs.
    ///
    /// Series of one length share one time axis, so a series that starts later
    /// than another (its data does) is one that opens with `None`s, not a
    /// shorter window: a shorter window is stretched across the whole width.
    pub fn set_series_with_gaps<S: AsRef<[Option<f64>]>>(&self, series: &[S]) {
        {
            let mut rings = self.series.borrow_mut();
            rings.resize_with(series.len(), VecDeque::new);
            for (ring, window) in rings.iter_mut().zip(series) {
                let window = window.as_ref();
                let skip = window.len().saturating_sub(self.capacity);
                ring.clear();
                ring.extend(&window[skip..]);
            }
        }
        self.inner.queue_draw();
    }

    /// Draw series `i` in `colors[i]` rather than its generated hue, and queue
    /// a redraw. A series past the end of `colors` keeps its generated hue, so
    /// an empty list (the default) is the widget's own palette. Only the
    /// colour's red, green and blue are read: every series strokes at the
    /// widget's own alpha.
    ///
    /// For series that stand for things rather than positions (#1667): the
    /// Power drawer keys each battery's colour by the battery, so a battery
    /// draws in one colour in both of its graphs, and in a legend beside them,
    /// whatever its position in either.
    pub fn set_series_colors(&self, colors: &[gdk::RGBA]) {
        colors.clone_into(&mut self.colors.borrow_mut());
        self.inner.queue_draw();
    }

    /// The colours [`set_series_colors`](Self::set_series_colors) named last:
    /// what a caller drawing a legend for the graph reads back.
    #[must_use]
    pub fn series_colors(&self) -> Vec<gdk::RGBA> {
        self.colors.borrow().clone()
    }

    /// Every series' ring as the draw function reads it, oldest first: `None`
    /// is a gap (see the module docs), and only
    /// [`set_series_with_gaps`](Self::set_series_with_gaps) stores one.
    #[must_use]
    pub fn series(&self) -> Vec<Vec<Option<f64>>> {
        self.series
            .borrow()
            .iter()
            .map(|ring| ring.iter().copied().collect())
            .collect()
    }

    /// Set a fixed domain max (e.g. `Some(1.0)` for 0..=1 fractions).
    /// `None` enables auto-scaling to the max sample across all series.
    pub fn set_domain_max(&self, max: Option<f64>) {
        self.domain_max.set(max);
        self.inner.queue_draw();
    }

    /// Drop all series and samples. Triggers a redraw.
    pub fn clear(&self) {
        self.series.borrow_mut().clear();
        self.inner.queue_draw();
    }
}

/// Read-back for this crate's own tests: the rings and the domain exactly as
/// the draw function will read them. `widget_tree`'s reconciler tests (#1419)
/// assert through these that a re-render reached the **widget** and not just
/// the reconciler's bookkeeping of it — `Sparkline`'s hook, for the
/// multi-series widget. Test-only (and only in the display-server bucket those
/// tests live in), so no public API grows.
#[cfg(all(test, feature = "system-tests"))]
impl MultiSparkline {
    /// The rings of a graph with no gap. Panics on a gap, which only
    /// [`Self::set_series_with_gaps`] can store: read that one with
    /// [`Self::series`].
    pub(crate) fn series_for_test(&self) -> Vec<Vec<f64>> {
        self.series
            .borrow()
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|s| s.expect("gapless rings: read gapped ones with series()"))
                    .collect()
            })
            .collect()
    }

    pub(crate) fn domain_max_for_test(&self) -> Option<f64> {
        self.domain_max.get()
    }
}

// ── The curves, as data ───────────────────────────────────────────────────────

/// One cairo call [`MultiSparkline`]'s draw function makes, in order: what
/// [`multi_sparkline_ops`] builds and [`paint`] replays. Colours are named by
/// series index and resolved at replay ([`stroke_color`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Op {
    NewPath,
    MoveTo(f64, f64),
    /// A cubic bezier: two control points, then the end point.
    CurveTo((f64, f64), (f64, f64), (f64, f64)),
    /// Stroke the path in series `n`'s colour.
    Stroke(usize),
    /// A dot of [`DOT_RADIUS`] in series `series`' colour: a lone sample
    /// between two gaps.
    Dot {
        x: f64,
        y: f64,
        series: usize,
    },
}

/// The whole drawing of `series` in a `width` × `height` area, as data: a
/// pure function a test runs without a display.
///
/// Each series is projected onto the plot box (sample `i` of `n` at
/// `x = i·w/(n−1)`, gaps keeping their slots), split into the runs
/// [`runs`] finds, and each run smoothed with a
/// Catmull-Rom spline whose neighbours clamp at **the run's** ends, then
/// stroked. For a gapless series that is the one curve the widget drew before
/// gaps existed (#1667 pins that against a transcription of the old code). A
/// lone sample with a gap on both sides is an [`Op::Dot`]; a gapless series of
/// one sample keeps its old drawing (a `move_to` that strokes nothing).
#[allow(clippy::many_single_char_names)]
pub(crate) fn multi_sparkline_ops<S: AsRef<[Option<f64>]>>(
    series: &[S],
    width: i32,
    height: i32,
    domain_max: Option<f64>,
) -> Vec<Op> {
    let mut ops = Vec::new();
    if width <= 0 || height <= 0 || series.is_empty() {
        return ops;
    }

    let w = f64::from(width);
    let h = f64::from(height);

    let denom = match domain_max {
        Some(m) if m > 0.0 => m,
        _ => series
            .iter()
            .flat_map(|s| s.as_ref().iter().flatten().copied())
            .fold(0.0_f64, f64::max)
            .max(f64::EPSILON),
    };

    for (idx, samples) in series.iter().enumerate() {
        let samples = samples.as_ref();
        let runs = runs(samples);
        if runs.is_empty() {
            continue;
        }
        let n = crate::cast::usize_to_f64(samples.len());
        let step_x = if n <= 1.0 { 0.0 } else { w / (n - 1.0) };

        // Project samples to pixel coordinates inside the plot box. Both axes
        // are already bounded: x ∈ [0, w] (i·step_x) and y ∈ [0, h] (norm
        // clamped to 0..=1), so every *data* point sits inside [0,w]×[0,h].
        let points: Vec<Option<(f64, f64)>> = samples
            .iter()
            .enumerate()
            .map(|(i, sample)| {
                sample.map(|sample| {
                    let x = crate::cast::usize_to_f64(i) * step_x;
                    let norm = (sample / denom).clamp(0.0, 1.0);
                    let y = h - norm * h;
                    (x, y)
                })
            })
            .collect();
        let gapped = has_gap(&runs, samples.len());

        for run in runs {
            // Every slot of a run has a value, so this is total on `run`.
            let at = |i: usize| points[i].unwrap_or_default();
            if gapped && run.len() == 1 {
                let (x, y) = at(run.start);
                ops.push(Op::Dot { x, y, series: idx });
                continue;
            }
            // Smooth the top edge with a Catmull-Rom spline expressed as cubic
            // beziers (GNOME-System-Monitor look). A lone point (or empty
            // series) can't form a segment: the single `move_to` strokes
            // nothing, matching the prior 1-sample render.
            ops.push(Op::NewPath);
            ops.push(Op::MoveTo(at(run.start).0, at(run.start).1));
            for i in run.start..run.end - 1 {
                // Neighbours clamp to the run's endpoints at its boundaries
                // (p0=p1 for the first segment, p3=p2 for the last) — standard
                // Catmull-Rom edges, so a curve never reaches across a gap.
                let p0 = at(i.saturating_sub(1).max(run.start));
                let p1 = at(i);
                let p2 = at(i + 1);
                let p3 = at((i + 2).min(run.end - 1));
                let (c1, c2) = catmull_rom_control_points(p0, p1, p2, p3, w, h);
                ops.push(Op::CurveTo(c1, c2, p2));
            }
            ops.push(Op::Stroke(idx));
        }
    }
    ops
}

// ── Drawing ───────────────────────────────────────────────────────────────────

/// Series `index`'s stroke colour, as `(r, g, b)`: the colour
/// [`MultiSparkline::set_series_colors`] named for it, else its generated hue
/// among `count` series.
fn stroke_color(index: usize, count: usize, colors: &[gdk::RGBA]) -> (f64, f64, f64) {
    colors.get(index).map_or_else(
        || series_color(index, count),
        |c| {
            (
                f64::from(c.red()),
                f64::from(c.green()),
                f64::from(c.blue()),
            )
        },
    )
}

/// What the widget's draw function does: draw `series` in a `width` ×
/// `height` area on `cr`, series `i` in `colors[i]` where that is named. A
/// display-free test paints it into an image and compares the pixels with
/// the old draw function's.
fn draw(
    cr: &cairo::Context,
    series: &[Vec<Option<f64>>],
    width: i32,
    height: i32,
    domain_max: Option<f64>,
    colors: &[gdk::RGBA],
) {
    let ops = multi_sparkline_ops(series, width, height, domain_max);
    if !ops.is_empty() {
        paint(cr, &ops, series.len(), colors);
    }
}

/// Replay `ops` on `cr`, for a graph of `count` series whose named colours
/// are `colors`.
#[allow(clippy::many_single_char_names)]
fn paint(cr: &cairo::Context, ops: &[Op], count: usize, colors: &[gdk::RGBA]) {
    cr.set_antialias(cairo::Antialias::Default);
    cr.set_line_width(LINE_WIDTH);
    for op in ops {
        match *op {
            Op::NewPath => cr.new_path(),
            Op::MoveTo(x, y) => cr.move_to(x, y),
            Op::CurveTo(c1, c2, end) => cr.curve_to(c1.0, c1.1, c2.0, c2.1, end.0, end.1),
            Op::Stroke(series) => {
                let (r, g, b) = stroke_color(series, count, colors);
                cr.set_source_rgba(r, g, b, STROKE_ALPHA);
                let _ = cr.stroke();
            }
            Op::Dot { x, y, series } => {
                cr.new_path();
                cr.arc(x, y, DOT_RADIUS, 0.0, std::f64::consts::TAU);
                let (r, g, b) = stroke_color(series, count, colors);
                cr.set_source_rgba(r, g, b, STROKE_ALPHA);
                let _ = cr.fill();
            }
        }
    }
}

/// Catmull-Rom → cubic-bezier control points for the segment `p1`→`p2`, given
/// its neighbours `p0` and `p3` (clamp `p0=p1` / `p3=p2` at the curve ends).
///
/// Returns the two bezier control points
/// `C1 = p1 + (p2 - p0)/6` and `C2 = p2 - (p3 - p1)/6`, each **clamped into the
/// plot box** `[0,w]×[0,h]`. Catmull-Rom can overshoot on sharp peaks; clamping
/// only the control points (never the data points) holds the smoothed curve
/// tight against the top edge and baseline without a visible bulge, while
/// keeping it smooth.
#[allow(clippy::many_single_char_names)]
fn catmull_rom_control_points(
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    w: f64,
    h: f64,
) -> ((f64, f64), (f64, f64)) {
    let c1 = (
        (p2.0 - p0.0).mul_add(1.0 / 6.0, p1.0).clamp(0.0, w),
        (p2.1 - p0.1).mul_add(1.0 / 6.0, p1.1).clamp(0.0, h),
    );
    let c2 = (
        (p3.0 - p1.0).mul_add(-1.0 / 6.0, p2.0).clamp(0.0, w),
        (p3.1 - p1.1).mul_add(-1.0 / 6.0, p2.1).clamp(0.0, h),
    );
    (c1, c2)
}

// ── Color palette ─────────────────────────────────────────────────────────────

/// Color for series `index` of `count`, as evenly-spread `(r, g, b)` in
/// `0.0..=1.0`. Hue cycles the full circle (`index / count`) at a fixed
/// saturation/lightness, so the palette never repeats regardless of count.
fn series_color(index: usize, count: usize) -> (f64, f64, f64) {
    let hue = crate::cast::usize_to_f64(index) / crate::cast::usize_to_f64(count.max(1));
    hsl_to_rgb(hue, SERIES_SATURATION, SERIES_LIGHTNESS)
}

/// Convert HSL (`h, s, l` each in `0.0..=1.0`, `h` wrapping) to RGB
/// (`0.0..=1.0`). Standard CSS-style HSL conversion.
#[allow(clippy::many_single_char_names)]
fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (f64, f64, f64) {
    if s <= 0.0 {
        return (l, l, l);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0f64.mul_add(l, -q);
    let r = hue_to_channel(p, q, h + 1.0 / 3.0);
    let g = hue_to_channel(p, q, h);
    let b = hue_to_channel(p, q, h - 1.0 / 3.0);
    (r, g, b)
}

/// One RGB channel from the HSL helper pair `(p, q)` at hue offset `t`.
fn hue_to_channel(p: f64, q: f64, t: f64) -> f64 {
    let t = t.rem_euclid(1.0);
    if t < 1.0 / 6.0 {
        (q - p).mul_add(6.0 * t, p)
    } else if t < 1.0 / 2.0 {
        q
    } else if t < 2.0 / 3.0 {
        (q - p).mul_add((2.0 / 3.0 - t) * 6.0, p)
    } else {
        p
    }
}

// ── Pure-logic tests (hermetic — no GTK) ────────────────────────────────────────

#[cfg(test)]
mod color_tests {
    use super::{hsl_to_rgb, series_color};

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn hsl_zero_saturation_is_gray() {
        let (r, g, b) = hsl_to_rgb(0.42, 0.0, 0.3);
        assert!(approx(r, 0.3) && approx(g, 0.3) && approx(b, 0.3));
    }

    #[test]
    fn hsl_pure_red_at_hue_zero() {
        // h=0, s=1, l=0.5 → pure red (1, 0, 0).
        let (r, g, b) = hsl_to_rgb(0.0, 1.0, 0.5);
        assert!(approx(r, 1.0) && approx(g, 0.0) && approx(b, 0.0));
    }

    #[test]
    fn hsl_channels_in_unit_range() {
        for i in 0..32 {
            let h = f64::from(i) / 32.0;
            let (r, g, b) = hsl_to_rgb(h, 0.65, 0.6);
            for c in [r, g, b] {
                assert!(
                    (0.0..=1.0).contains(&c),
                    "channel {c} out of range at h={h}"
                );
            }
        }
    }

    fn colors_eq(lhs: (f64, f64, f64), rhs: (f64, f64, f64)) -> bool {
        approx(lhs.0, rhs.0) && approx(lhs.1, rhs.1) && approx(lhs.2, rhs.2)
    }

    #[test]
    fn series_color_spreads_and_does_not_repeat() {
        // 16 cores: every hue is distinct (no Adwaita-8 repeat).
        let colors: Vec<(f64, f64, f64)> = (0..16).map(|i| series_color(i, 16)).collect();
        for i in 0..colors.len() {
            for j in (i + 1)..colors.len() {
                assert!(
                    !colors_eq(colors[i], colors[j]),
                    "series {i} and {j} share a color"
                );
            }
        }
    }

    #[test]
    fn series_color_handles_zero_count() {
        // Defensive: count==0 must not divide by zero.
        let (r, g, b) = series_color(0, 0);
        for c in [r, g, b] {
            assert!(c.is_finite());
        }
    }
}

#[cfg(test)]
mod curve_tests {
    use super::catmull_rom_control_points;

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn flat_line_control_points_stay_flat() {
        // Evenly spaced points all at the same height → both control points
        // keep that exact y (a flat segment smooths to a flat curve).
        let y = 5.0;
        let (c1, c2) =
            catmull_rom_control_points((0.0, y), (1.0, y), (2.0, y), (3.0, y), 100.0, 10.0);
        assert!(approx(c1.1, y), "c1.y drifted: {}", c1.1);
        assert!(approx(c2.1, y), "c2.y drifted: {}", c2.1);
    }

    #[test]
    fn control_points_clamped_into_box() {
        let w = 100.0;
        let h = 10.0;
        // Raw C1.y = p1.y + (p2.y - p0.y)/6 = 0.5 + (0 - 10)/6 ≈ -1.17 → clamp 0.
        let (c1, _c2) =
            catmull_rom_control_points((0.0, 10.0), (1.0, 0.5), (2.0, 0.0), (3.0, 0.0), w, h);
        assert!((0.0..=h).contains(&c1.1), "c1.y not clamped: {}", c1.1);
        assert!(approx(c1.1, 0.0), "c1.y should clamp to 0: {}", c1.1);

        // Raw C2.y = p2.y - (p3.y - p1.y)/6 = 9.5 - (0 - 10)/6 ≈ 11.17 → clamp h.
        let (_c1, c2) =
            catmull_rom_control_points((0.0, 10.0), (1.0, 10.0), (2.0, 9.5), (3.0, 0.0), w, h);
        assert!((0.0..=h).contains(&c2.1), "c2.y not clamped: {}", c2.1);
        assert!(approx(c2.1, h), "c2.y should clamp to h: {}", c2.1);
    }

    #[test]
    fn control_points_always_inside_box() {
        // Sweep a grid of inputs: control points never leave the plot box.
        let w = 60.0;
        let h = 24.0;
        for a in 0..5 {
            for b in 0..5 {
                let p0 = (0.0, f64::from(a) * h / 4.0);
                let p1 = (15.0, f64::from(b) * h / 4.0);
                let p2 = (30.0, f64::from((a + b) % 5) * h / 4.0);
                let p3 = (45.0, f64::from((a * b) % 5) * h / 4.0);
                let (c1, c2) = catmull_rom_control_points(p0, p1, p2, p3, w, h);
                for (cx, cy) in [c1, c2] {
                    assert!((0.0..=w).contains(&cx), "x {cx} outside [0,{w}]");
                    assert!((0.0..=h).contains(&cy), "y {cy} outside [0,{h}]");
                }
            }
        }
    }

    #[test]
    fn boundary_neighbour_clamp_is_finite() {
        // First-segment boundary uses p0=p1; result stays finite and in-box.
        let (c1, c2) = catmull_rom_control_points(
            (0.0, 3.0),
            (0.0, 3.0),
            (10.0, 7.0),
            (20.0, 2.0),
            100.0,
            10.0,
        );
        for (cx, cy) in [c1, c2] {
            assert!(cx.is_finite() && cy.is_finite());
        }
    }
}

/// The curves as data (#1667), without a display: gaps, named colours, and
/// the no-regression pin.
#[cfg(test)]
mod path_tests {
    use super::{
        Op, STROKE_ALPHA, catmull_rom_control_points, draw, multi_sparkline_ops, series_color,
        stroke_color,
    };
    use crate::sparkline::path_tests::{domains, gapless_inputs, pixel, pixels, same, sizes};
    use gtk::{cairo, gdk};

    /// The widget's drawing before gaps existed, transcribed from
    /// `draw_multi_sparkline` as it stood on `origin/main` (02ba0bf4) with each
    /// cairo call recorded instead of made. The oracle the no-regression test
    /// holds [`multi_sparkline_ops`] to.
    #[allow(clippy::many_single_char_names)]
    fn before_gaps(
        series: &[Vec<f64>],
        width: i32,
        height: i32,
        domain_max: Option<f64>,
    ) -> Vec<Op> {
        let mut ops = Vec::new();
        if width <= 0 || height <= 0 || series.is_empty() {
            return ops;
        }
        let w = f64::from(width);
        let h = f64::from(height);
        let denom = match domain_max {
            Some(m) if m > 0.0 => m,
            _ => series
                .iter()
                .flat_map(|s| s.iter().copied())
                .fold(0.0_f64, f64::max)
                .max(f64::EPSILON),
        };
        for (idx, samples) in series.iter().enumerate() {
            if samples.is_empty() {
                continue;
            }
            let n = crate::cast::usize_to_f64(samples.len());
            let step_x = if n <= 1.0 { 0.0 } else { w / (n - 1.0) };
            let points: Vec<(f64, f64)> = samples
                .iter()
                .enumerate()
                .map(|(i, sample)| {
                    let x = crate::cast::usize_to_f64(i) * step_x;
                    let norm = (*sample / denom).clamp(0.0, 1.0);
                    let y = h - norm * h;
                    (x, y)
                })
                .collect();
            ops.push(Op::NewPath);
            ops.push(Op::MoveTo(points[0].0, points[0].1));
            for i in 0..points.len() - 1 {
                let p0 = points[i.saturating_sub(1)];
                let p1 = points[i];
                let p2 = points[i + 1];
                let p3 = points[(i + 2).min(points.len() - 1)];
                let (c1, c2) = catmull_rom_control_points(p0, p1, p2, p3, w, h);
                ops.push(Op::CurveTo(c1, c2, p2));
            }
            ops.push(Op::Stroke(idx));
        }
        ops
    }

    fn some(series: &[Vec<f64>]) -> Vec<Vec<Option<f64>>> {
        series
            .iter()
            .map(|s| s.iter().copied().map(Some).collect())
            .collect()
    }

    /// **No regression (#1667).** Gapless series draw exactly what the widget
    /// drew before gaps existed: the same cairo calls, bit for bit, for the
    /// Stats page's per-core graph, the plugin reconciler's
    /// `Node::MultiSparkline` and every odd input either can hand it — one
    /// series or several, of equal or different lengths, empty ones among
    /// them, `NaN`s and infinities. And with no colour named, each series
    /// strokes in its generated hue, as before.
    ///
    /// **Falsified** by clamping a curve's neighbours anywhere but the ends of
    /// the series (no gap, so no run end), or by drawing a one-sample series
    /// as a dot.
    #[test]
    fn gapless_series_draw_exactly_as_before_gaps() {
        let inputs = gapless_inputs();
        let mut graphs: Vec<Vec<Vec<f64>>> = vec![vec![]];
        graphs.extend(inputs.iter().map(|one| vec![one.clone()]));
        graphs.push(inputs.clone());
        graphs.push(vec![vec![0.2, 0.4, 0.6], vec![], vec![0.9, 0.1]]);
        for graph in &graphs {
            for domain in domains() {
                for (w, h) in sizes() {
                    let now = multi_sparkline_ops(&some(graph), w, h, domain);
                    let then = before_gaps(graph, w, h, domain);
                    assert!(
                        same(&now, &then),
                        "{graph:?} at {w}×{h}, domain {domain:?}:\n now  {now:?}\n then {then:?}"
                    );
                }
            }
        }
        for count in [1, 2, 3, 16] {
            for index in 0..count {
                assert_eq!(stroke_color(index, count, &[]), series_color(index, count));
            }
        }
    }

    /// A gap breaks a series' curve into one stroked path per run, each
    /// smoothed only over its own samples (a run's end is a curve end: its
    /// outer neighbour is itself), and a lone sample between gaps is a dot in
    /// that series' colour.
    ///
    /// **Falsified** by the splitter joining across a gap (one path, with a
    /// curve segment through the gap's slot), or by clamping a run's
    /// neighbours at the series' ends instead of the run's (the second run's
    /// first control point is then bent by a slot that has no value).
    #[test]
    fn a_gap_breaks_the_curve_into_runs() {
        let ops = multi_sparkline_ops(
            &[vec![
                Some(1.0),
                Some(1.0),
                None,
                Some(1.0),
                Some(0.0),
                None,
                Some(0.0),
            ]],
            60,
            10,
            Some(1.0),
        );
        let shape: Vec<&str> = ops
            .iter()
            .map(|op| match op {
                Op::NewPath => "new",
                Op::MoveTo(..) => "move",
                Op::CurveTo(..) => "curve",
                Op::Stroke(0) => "stroke",
                Op::Stroke(_) => "stroke another series",
                Op::Dot { series: 0, .. } => "dot",
                Op::Dot { .. } => "dot of another series",
            })
            .collect();
        assert_eq!(
            shape,
            [
                "new", "move", "curve", "stroke", "new", "move", "curve", "stroke", "dot"
            ],
            "{ops:?}"
        );
        assert_eq!(ops[1], Op::MoveTo(0.0, 0.0));
        assert_eq!(ops[5], Op::MoveTo(30.0, 0.0));
        assert_eq!(
            ops[8],
            Op::Dot {
                x: 60.0,
                y: 10.0,
                series: 0
            }
        );
        // Each run is one segment, so both of its ends are curve ends: p0 = p1
        // and p3 = p2.
        for (curve, from, to) in [
            (ops[2], (0.0, 0.0), (10.0, 0.0)),
            (ops[6], (30.0, 0.0), (40.0, 10.0)),
        ] {
            let (c1, c2) = catmull_rom_control_points(from, from, to, to, 60.0, 10.0);
            assert_eq!(curve, Op::CurveTo(c1, c2, to));
        }
    }

    /// Several series with gaps in different places: each breaks at its own,
    /// keeps its index for its colour, and a series of gaps alone draws
    /// nothing while the others still do.
    #[test]
    fn each_series_breaks_at_its_own_gaps() {
        let ops = multi_sparkline_ops(
            &[
                vec![None, None, Some(1.0), Some(1.0)],
                vec![None, None, None, None],
                vec![Some(1.0), Some(1.0), None, None],
            ],
            30,
            10,
            Some(1.0),
        );
        let strokes: Vec<usize> = ops
            .iter()
            .filter_map(|op| match op {
                Op::Stroke(series) => Some(*series),
                _ => None,
            })
            .collect();
        assert_eq!(strokes, vec![0, 2]);
        let moves: Vec<(f64, f64)> = ops
            .iter()
            .filter_map(|op| match op {
                Op::MoveTo(x, y) => Some((*x, *y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            moves,
            vec![(20.0, 0.0), (0.0, 0.0)],
            "each line in its own slots"
        );
    }

    /// A named colour is the series' colour, whatever its index; a series past
    /// the named list keeps its generated hue; alpha is the widget's.
    #[test]
    fn a_named_colour_replaces_the_generated_hue() {
        let named = [gdk::RGBA::new(0.25, 0.5, 0.75, 0.1)];
        assert_eq!(stroke_color(0, 2, &named), (0.25, 0.5, 0.75));
        assert_eq!(stroke_color(1, 2, &named), series_color(1, 2));
    }

    // ── The replay, in pixels ───────────────────────────────────────────────

    /// `draw_multi_sparkline` as it stood on `origin/main` (02ba0bf4),
    /// verbatim but for the ring type: the cairo calls themselves, which
    /// [`before_gaps`] only records. The oracle the paint test holds the
    /// replay to.
    #[allow(clippy::many_single_char_names)]
    fn draw_before_gaps(
        cr: &cairo::Context,
        width: i32,
        height: i32,
        series: &[Vec<f64>],
        domain_max: Option<f64>,
    ) {
        if width <= 0 || height <= 0 || series.is_empty() {
            return;
        }
        cr.set_antialias(cairo::Antialias::Default);
        let w = f64::from(width);
        let h = f64::from(height);
        let count = series.len();
        let denom = match domain_max {
            Some(m) if m > 0.0 => m,
            _ => series
                .iter()
                .flat_map(|s| s.iter().copied())
                .fold(0.0_f64, f64::max)
                .max(f64::EPSILON),
        };
        cr.set_line_width(1.5);
        for (idx, samples) in series.iter().enumerate() {
            if samples.is_empty() {
                continue;
            }
            let n = crate::cast::usize_to_f64(samples.len());
            let step_x = if n <= 1.0 { 0.0 } else { w / (n - 1.0) };
            let points: Vec<(f64, f64)> = samples
                .iter()
                .enumerate()
                .map(|(i, sample)| {
                    let x = crate::cast::usize_to_f64(i) * step_x;
                    let norm = (*sample / denom).clamp(0.0, 1.0);
                    let y = h - norm * h;
                    (x, y)
                })
                .collect();
            cr.new_path();
            cr.move_to(points[0].0, points[0].1);
            for i in 0..points.len() - 1 {
                let p0 = points[i.saturating_sub(1)];
                let p1 = points[i];
                let p2 = points[i + 1];
                let p3 = points[(i + 2).min(points.len() - 1)];
                let (c1, c2) = catmull_rom_control_points(p0, p1, p2, p3, w, h);
                cr.curve_to(c1.0, c1.1, c2.0, c2.1, p2.0, p2.1);
            }
            let (r, g, b) = series_color(idx, count);
            cr.set_source_rgba(r, g, b, STROKE_ALPHA);
            let _ = cr.stroke();
        }
    }

    /// **The replay paints what the old code painted (#1720 review, LOW-1).**
    /// [`gapless_series_draws_exactly_as_before_gaps`] pins the cairo calls
    /// as data; this pins `paint`, which turns them back into calls, by the
    /// pixels: every gapless graph, painted by the widget's `draw` with no
    /// colour named and by the old draw function, gives the same bytes.
    ///
    /// **Falsified** by a replay that drops the `stroke`, or strokes in any
    /// colour but the generated hue when none is named.
    #[test]
    fn paint_draws_exactly_what_the_old_code_drew() {
        let inputs = gapless_inputs();
        let mut graphs: Vec<Vec<Vec<f64>>> = vec![vec![]];
        graphs.extend(inputs.iter().map(|one| vec![one.clone()]));
        graphs.push(inputs.clone());
        graphs.push(vec![vec![0.2, 0.4, 0.6], vec![], vec![0.9, 0.1]]);
        let mut drawn = 0;
        for graph in &graphs {
            for domain in domains() {
                for (w, h) in sizes() {
                    let now = pixels(|cr| draw(cr, &some(graph), w, h, domain, &[]));
                    let then = pixels(|cr| draw_before_gaps(cr, w, h, graph, domain));
                    assert!(
                        now == then,
                        "{graph:?} at {w}×{h}, domain {domain:?}: the pixels differ"
                    );
                    drawn += usize::from(now.0.iter().any(|&byte| byte != 0));
                }
            }
        }
        assert!(drawn > 100, "the comparison painted something: {drawn}");
    }

    /// A named colour is what the series is painted in: a flat line at half
    /// height (y = 10.5 of 21, so the 1.5 px stroke covers row 10 whole) in
    /// pure blue, at the widget's stroke alpha. The generated hue for one
    /// series is a red.
    ///
    /// **Falsified** by a replay that ignores the named colours (the pixel is
    /// red), or drops the stroke (it is empty).
    #[test]
    fn a_named_colour_is_the_colour_painted() {
        let blue = [gdk::RGBA::new(0.0, 0.0, 1.0, 1.0)];
        let flat = [vec![Some(0.5), Some(0.5), Some(0.5)]];
        let painted = pixels(|cr| draw(cr, &flat, 60, 21, Some(1.0), &blue));
        let [r, g, b, a] = pixel(&painted, 30, 10);
        assert_eq!((r, g), (0, 0), "no red or green: {:?}", [r, g, b, a]);
        assert_eq!(b, a, "fully blue: {:?}", [r, g, b, a]);
        let want = (STROKE_ALPHA * 255.0).round();
        assert!(
            (f64::from(a) - want).abs() <= 1.0,
            "at the stroke alpha: {:?}",
            [r, g, b, a]
        );
    }
}

// These call gtk::init() / build widgets, so they need a display server —
// gated into the `system-tests` bucket rather than run by default.
//
// `#[gtk::test]` (not a manual `gtk::init()` OnceLock) runs every test on one
// shared GTK main thread, so these run serially but correctly under the
// default multithreaded `cargo test` harness — mirrors widget_tree.rs's
// gtk_tests. A hand-rolled OnceLock only initializes GTK on whichever thread
// happens to run first; libtest's worker pool dispatches other tests to
// different OS threads, and gtk4-rs panics ("GTK may only be used from the
// main thread") the moment one of those touches a widget.
#[cfg(all(test, feature = "system-tests"))]
mod widget_tests {
    use super::*;

    #[gtk::test]
    fn push_frame_caps_each_series_at_capacity() {
        let g = MultiSparkline::new(3);
        for i in 0..5 {
            g.push_frame(&[f64::from(i), f64::from(i) * 10.0]);
        }
        assert_eq!(
            g.series_for_test(),
            vec![vec![2.0, 3.0, 4.0], vec![20.0, 30.0, 40.0]]
        );
    }

    #[gtk::test]
    fn changing_width_resets_series() {
        let g = MultiSparkline::new(10);
        g.push_frame(&[1.0, 2.0]);
        g.push_frame(&[3.0, 4.0]);
        // Core count changes 2 → 4: buffers reset, history restarts.
        g.push_frame(&[5.0, 6.0, 7.0, 8.0]);
        let series = g.series.borrow();
        assert_eq!(series.len(), 4);
        // Each new series holds exactly the one post-reset frame.
        for buf in series.iter() {
            assert_eq!(buf.len(), 1);
        }
    }

    #[gtk::test]
    fn empty_frame_is_noop_shape() {
        let g = MultiSparkline::new(5);
        g.push_frame(&[]);
        assert!(g.series.borrow().is_empty());
    }

    #[gtk::test]
    fn set_frames_seeds_all_series_keeping_trailing_capacity() {
        let g = MultiSparkline::new(3);
        // Two series, each longer than capacity → keep only the most recent 3.
        let s0: VecDeque<f64> = (0..5).map(f64::from).collect();
        let s1: VecDeque<f64> = (10..15).map(f64::from).collect();
        g.set_frames(&[s0, s1]);
        assert_eq!(
            g.series_for_test(),
            vec![vec![2.0, 3.0, 4.0], vec![12.0, 13.0, 14.0]]
        );
    }

    #[gtk::test]
    fn set_frames_replaces_and_reseeds_width() {
        let g = MultiSparkline::new(10);
        g.push_frame(&[1.0, 2.0]);
        // A snapshot with a different series count replaces (not appends): the
        // core count shrinks 2 → 1 and the ring holds exactly the snapshot.
        let only: VecDeque<f64> = [7.0, 8.0].into_iter().collect();
        g.set_frames(&[only]);
        assert_eq!(g.series_for_test(), vec![vec![7.0, 8.0]]);
    }

    /// The slice form (#1419) keeps each series' trailing `capacity`, replaces
    /// rather than appends, and re-seeds to a new width — `set_frames`'
    /// contract over `&[Vec<f64>]`.
    ///
    /// **Falsified** by dropping the `skip` (the oldest two survive), or by
    /// resizing only when the snapshot is wider (a narrower one leaves the old
    /// second series behind).
    #[gtk::test]
    fn set_series_keeps_trailing_capacity_and_reseeds_width() {
        let g = MultiSparkline::new(3);
        g.set_series(&[vec![0.0, 1.0, 2.0, 3.0, 4.0], vec![9.0]]);
        assert_eq!(g.series_for_test(), vec![vec![2.0, 3.0, 4.0], vec![9.0]]);
        g.set_series(&[vec![7.0, 8.0]]);
        assert_eq!(g.series_for_test(), vec![vec![7.0, 8.0]], "2 → 1 series");
        g.set_series(&[vec![1.0], vec![2.0], vec![3.0]]);
        assert_eq!(
            g.series_for_test(),
            vec![vec![1.0], vec![2.0], vec![3.0]],
            "1 → 3 series",
        );
        g.set_series::<Vec<f64>>(&[]);
        assert!(g.series_for_test().is_empty());
    }

    /// A ring grows only to what it is handed — the capacity is a bound, not
    /// an allocation — so a reconciled graph built at the wire's 1024-sample
    /// cap costs what it carries (`Sparkline`'s #1414 LOW 8, for this widget).
    ///
    /// **Falsified** by `resize_with(.., || VecDeque::with_capacity(self.capacity))`.
    #[gtk::test]
    fn set_series_allocates_lazily() {
        let g = MultiSparkline::new(1024);
        g.set_series(&[vec![1.0, 2.0, 3.0], vec![4.0]]);
        for ring in g.series.borrow().iter() {
            assert!(
                ring.capacity() < 1024,
                "a short series does not reserve the whole capacity ({})",
                ring.capacity(),
            );
        }
    }

    /// The gapped setter keeps each series' trailing `capacity`, replaces
    /// rather than appends, re-seeds to a new width and stores the gaps where
    /// they were; the plain setters never store one, a `NaN` included.
    ///
    /// **Falsified** by mapping a `NaN` to a gap in `set_series`, `set_frames`
    /// or `push_frame`.
    #[gtk::test]
    fn set_series_with_gaps_keeps_trailing_capacity_and_its_gaps() {
        let g = MultiSparkline::new(3);
        g.set_series_with_gaps(&[
            vec![Some(0.0), None, Some(2.0), None, Some(4.0)],
            vec![None],
        ]);
        assert_eq!(
            g.series(),
            vec![vec![Some(2.0), None, Some(4.0)], vec![None]]
        );
        g.set_series_with_gaps(&[vec![None, Some(1.0)]]);
        assert_eq!(g.series(), vec![vec![None, Some(1.0)]], "2 → 1");

        g.set_series(&[vec![f64::NAN, 1.0]]);
        g.push_frame(&[f64::NAN]);
        g.set_frames(&[[f64::NAN].into_iter().collect()]);
        g.push_frame(&[f64::NAN]);
        assert!(
            g.series().iter().flatten().all(Option::is_some),
            "a NaN is a value, not a gap: {:?}",
            g.series()
        );
    }

    /// Named colours round-trip, and an empty list is the generated palette.
    #[gtk::test]
    fn set_series_colors_round_trips() {
        let g = MultiSparkline::new(3);
        assert!(
            g.series_colors().is_empty(),
            "the generated hues by default"
        );
        let named = [gdk::RGBA::new(0.2, 0.5, 0.9, 1.0), gdk::RGBA::BLACK];
        g.set_series_colors(&named);
        assert_eq!(g.series_colors(), named);
        g.set_series_colors(&[]);
        assert!(g.series_colors().is_empty());
    }

    #[gtk::test]
    fn set_frames_empty_clears() {
        let g = MultiSparkline::new(5);
        g.push_frame(&[1.0, 2.0]);
        g.set_frames(&[]);
        assert!(g.series.borrow().is_empty());
    }

    #[gtk::test]
    fn clear_empties() {
        let g = MultiSparkline::new(10);
        g.push_frame(&[1.0, 2.0]);
        g.clear();
        assert!(g.series.borrow().is_empty());
    }

    #[gtk::test]
    fn set_domain_max_round_trips() {
        let g = MultiSparkline::new(5);
        g.set_domain_max(Some(1.0));
        assert_eq!(g.domain_max.get(), Some(1.0));
        g.set_domain_max(None);
        assert_eq!(g.domain_max.get(), None);
    }

    /// **#1177**, the #1180 item 7 precedent `sparkline.rs`'s
    /// `the_sparkline_wears_the_library_class_not_the_shells` set for
    /// `Sparkline`. The widget wears the library's own namespace, so the
    /// library's stylesheet is what styles it.
    ///
    /// The negative half is the load-bearing one: it is what fails if the old
    /// class is re-added "for compatibility", which would put the library
    /// back in a namespace (`ts-*`) it does not own.
    ///
    /// **Falsified** by restoring `add_css_class("ts-multi-sparkline")`.
    #[gtk::test]
    fn the_multi_sparkline_wears_the_library_class_not_the_shells() {
        let g = MultiSparkline::new(8);
        assert!(
            g.widget().has_css_class("hytte-multi-sparkline"),
            "the library styles its own widget through its own namespace",
        );
        assert!(
            !g.widget().has_css_class("ts-multi-sparkline"),
            "and not through a shell's: `ts-*` is trollshell's stylesheet, which a second \
             shell built on hytte does not load",
        );
    }
}

//! Minimal time-series visualization. Owns a fixed-capacity ring
//! buffer of `f64` samples and renders them as a single-stroke line
//! plus 15%-alpha fill via cairo. Color resolves through the widget's
//! GTK4 theme color: the library stylesheet's
//! `.hytte-sparkline { color: @accent_color; }` is the default, and a shell
//! overrides it from its own user stylesheet.
//!
//! Used by `trollshell`'s stats page History group; designed to be
//! reusable for any future per-metric history surface.
//!
//! # Gaps
//!
//! A sample can also be **no value** (#1667): [`Sparkline::set_samples_with_gaps`]
//! takes `Option<f64>`s, and a `None` keeps its slot on the time axis but
//! breaks the line there. Each unbroken run is stroked and filled on its own,
//! and a lone sample with a gap on both sides is drawn as a dot, since a
//! one-point line strokes nothing. The gap is its own channel, not a value:
//! every `f64` handed to [`Sparkline::push`] or [`Sparkline::set_samples`],
//! `NaN` included, draws exactly as it did before gaps existed, so no caller
//! that never asked for a gap can get one. The splitter (`runs`) and the
//! whole drawing as data (`sparkline_ops`) are pure functions, tested without
//! a display.
//!
//! # Example
//!
//! ```ignore
//! let s = Sparkline::new(60);
//! s.set_domain_max(Some(1.0));   // fraction in 0..=1
//! container.append(s.widget());
//!
//! // Each tick:
//! s.push(current_load);
//! ```

use gtk::prelude::*;
use gtk::{cairo, gdk};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

/// The stroke width of every line [`Sparkline`] and
/// [`MultiSparkline`](crate::MultiSparkline) draw, in pixels.
pub(crate) const LINE_WIDTH: f64 = 1.5;

/// The radius of the dot that stands for a lone sample between two gaps, in
/// pixels: twice the line's width across, so it reads as a point.
pub(crate) const DOT_RADIUS: f64 = LINE_WIDTH;

/// The fill's alpha, as a fraction of the line colour's.
const FILL_ALPHA: f64 = 0.15;

/// A single-series sparkline widget. Cheap to clone (refcounted internals);
/// see the module docs for the ring-buffer / cairo model.
#[derive(Clone)]
pub struct Sparkline {
    inner: gtk::DrawingArea,
    /// The ring, oldest first. `None` is a gap (see the module docs); only
    /// [`Self::set_samples_with_gaps`] ever stores one.
    samples: Rc<RefCell<VecDeque<Option<f64>>>>,
    capacity: usize,
    domain_max: Rc<Cell<Option<f64>>>,
}

impl Sparkline {
    /// Build a sparkline that retains the most recent `capacity` samples.
    /// `capacity` MUST be > 0 (panics otherwise — caller error).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "Sparkline capacity must be > 0");

        let inner = gtk::DrawingArea::new();
        // `hytte-`, not `ts-` (#1180 item 7). This class is the library's, so
        // it is styled by the library's own stylesheet
        // (`assets/hytte-ui/style.css`) and a second shell built on `hytte`
        // gets a sparkline that paints. It used to be stamped `ts-sparkline`,
        // a name only `trollshell`'s stylesheet defines — so anyone else's
        // sparkline drew in the inherited text colour at the drawing area's
        // zero minimum height, and the library could not fix it without
        // reaching into a namespace it does not own.
        inner.add_css_class("hytte-sparkline");

        // Empty, not `with_capacity(capacity)`: the ring grows to what it is
        // actually handed, and `push`/`set_samples` already bound it at
        // `capacity`. An eager allocation cost every widget its whole capacity
        // up front — for the plugin reconciler's sparklines, built at a 1024
        // sample capacity, 8 KiB apiece whatever they carried, so a 4096-node
        // tree of empty lines was 32 MiB per monitor from a ~160 KB frame
        // (#1414 review, LOW 8).
        let samples: Rc<RefCell<VecDeque<Option<f64>>>> = Rc::new(RefCell::new(VecDeque::new()));
        let domain_max: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));

        let samples_for_draw = samples.clone();
        let domain_max_for_draw = domain_max.clone();
        inner.set_draw_func(move |area, cr, width, height| {
            let samples: Vec<Option<f64>> = samples_for_draw.borrow().iter().copied().collect();
            draw(
                cr,
                &samples,
                width,
                height,
                domain_max_for_draw.get(),
                &area.color(),
            );
        });

        Self {
            inner,
            samples,
            capacity,
            domain_max,
        }
    }

    /// The underlying widget. Cheap clone (GTK refcount).
    #[must_use]
    pub fn widget(&self) -> &gtk::DrawingArea {
        &self.inner
    }

    /// How many samples the ring keeps: the `capacity` it was built with.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The ring as the draw function reads it, oldest first: `None` is a gap
    /// (see the module docs), and only
    /// [`set_samples_with_gaps`](Self::set_samples_with_gaps) stores one.
    #[must_use]
    pub fn samples(&self) -> Vec<Option<f64>> {
        self.samples.borrow().iter().copied().collect()
    }

    /// Push one sample. Drops the oldest if at capacity. Queues a redraw.
    pub fn push(&self, sample: f64) {
        {
            let mut s = self.samples.borrow_mut();
            if s.len() == self.capacity {
                s.pop_front();
            }
            s.push_back(Some(sample));
        }
        self.inner.queue_draw();
    }

    /// Replace the ring with `samples` (oldest first, most recent last),
    /// keeping at most `capacity` of the trailing samples. For when the history
    /// is owned elsewhere — the sensors service (#231) pushes the whole window
    /// as a snapshot each tick instead of one sample at a time, so the buffer
    /// can outlive any one widget (a lazily-built page opens pre-populated).
    pub fn set_samples(&self, samples: &VecDeque<f64>) {
        {
            let mut s = self.samples.borrow_mut();
            s.clear();
            let skip = samples.len().saturating_sub(self.capacity);
            s.extend(samples.iter().skip(skip).copied().map(Some));
        }
        self.inner.queue_draw();
    }

    /// [`set_samples`](Self::set_samples) for a series with **gaps**
    /// (#1667): replace the ring with `samples`, oldest first, keeping at most
    /// `capacity` of the trailing ones, and queue a redraw. A `None` keeps its
    /// slot on the time axis and breaks the line there; see the module docs.
    ///
    /// The ring auto-scales over the samples that have a value, and a series
    /// with no value at all draws nothing.
    pub fn set_samples_with_gaps(&self, samples: &[Option<f64>]) {
        {
            let mut s = self.samples.borrow_mut();
            s.clear();
            let skip = samples.len().saturating_sub(self.capacity);
            s.extend(&samples[skip..]);
        }
        self.inner.queue_draw();
    }

    /// Set a fixed domain max (e.g. `Some(1.0)` for 0..=1 fractions).
    /// `None` enables auto-scaling to the max sample currently in the
    /// ring.
    pub fn set_domain_max(&self, max: Option<f64>) {
        self.domain_max.set(max);
        self.inner.queue_draw();
    }

    /// Drop all samples. Triggers a redraw.
    pub fn clear(&self) {
        self.samples.borrow_mut().clear();
        self.inner.queue_draw();
    }
}

/// Read-back for this crate's own tests: the ring and the domain exactly as the
/// draw function will read them. `widget_tree`'s reconciler tests (#1252) assert
/// through these that a re-render reached the **widget** and not just the
/// reconciler's bookkeeping of it. Test-only (and only in the display-server
/// bucket those tests live in), so no public API grows.
#[cfg(all(test, feature = "system-tests"))]
impl Sparkline {
    /// The ring of a line with no gap. Panics on a gap, which only
    /// [`Self::set_samples_with_gaps`] can store: read that one with
    /// [`Self::samples`].
    pub(crate) fn samples_for_test(&self) -> Vec<f64> {
        self.samples
            .borrow()
            .iter()
            .map(|s| s.expect("a gapless ring: read a gapped one with samples()"))
            .collect()
    }

    pub(crate) fn domain_max_for_test(&self) -> Option<f64> {
        self.domain_max.get()
    }
}

// ── The path, as data ─────────────────────────────────────────────────────────

/// The maximal runs of consecutive samples that have a value, in order: where
/// a line is drawn unbroken. A gapless series is the one run `0..len`; a
/// series of gaps alone has none.
///
/// Shared with [`MultiSparkline`](crate::MultiSparkline), so both widgets
/// break a line at exactly the same samples.
pub(crate) fn runs(samples: &[Option<f64>]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, sample) in samples.iter().enumerate() {
        match (sample.is_some(), start) {
            (true, None) => start = Some(i),
            (false, Some(from)) => {
                out.push(from..i);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        out.push(from..samples.len());
    }
    out
}

/// Whether `runs` of a `len`-sample series leave a gap anywhere: anything but
/// the one run `0..len`.
pub(crate) fn has_gap(runs: &[Range<usize>], len: usize) -> bool {
    !matches!(runs, [only] if *only == (0..len))
}

/// One cairo call [`Sparkline`]'s draw function makes, in order: what
/// [`sparkline_ops`] builds and [`paint`] replays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Op {
    NewPath,
    MoveTo(f64, f64),
    LineTo(f64, f64),
    /// Stroke the path in the line colour, at [`LINE_WIDTH`], keeping it for
    /// the fill.
    StrokePreserve,
    ClosePath,
    /// Fill the path in the line colour at [`FILL_ALPHA`].
    Fill,
    /// A dot of [`DOT_RADIUS`] in the line colour: a lone sample between two
    /// gaps.
    Dot(f64, f64),
}

/// The whole drawing of `samples` in a `width` × `height` area, as data: a
/// pure function a test runs without a display.
///
/// Each run of [`runs`] is one path: stroked, then closed down to the bottom
/// edge and filled. The fill closes at `width` for a run that reaches the
/// newest sample and at `0` for one that starts at the oldest, which for a
/// gapless series is exactly the one path the widget drew before gaps existed
/// (#1667 pins that against a transcription of the old code). A run inside the
/// series closes at its own ends. A lone sample with a gap on both sides is a
/// [`Op::Dot`]; a gapless series of one sample keeps its old drawing.
///
/// `samples` keep their slots: sample `i` of `n` is at `x = i·w/(n−1)` whether
/// its neighbours have values or not. The vertical scale is `domain_max` when
/// it is positive, else the largest sample with a value.
#[allow(clippy::many_single_char_names)]
pub(crate) fn sparkline_ops(
    samples: &[Option<f64>],
    width: i32,
    height: i32,
    domain_max: Option<f64>,
) -> Vec<Op> {
    let runs = runs(samples);
    let mut ops = Vec::new();
    if width <= 0 || height <= 0 || runs.is_empty() {
        return ops;
    }

    let w = f64::from(width);
    let h = f64::from(height);

    let denom = match domain_max {
        Some(m) if m > 0.0 => m,
        _ => samples
            .iter()
            .flatten()
            .copied()
            .fold(0.0_f64, f64::max)
            .max(f64::EPSILON),
    };

    let count = crate::cast::usize_to_f64(samples.len());
    let step_x = if count <= 1.0 { 0.0 } else { w / (count - 1.0) };
    let x_of = |i: usize| crate::cast::usize_to_f64(i) * step_x;
    let y_of = |sample: f64| {
        let norm = (sample / denom).clamp(0.0, 1.0);
        h - norm * h
    };

    let gapped = has_gap(&runs, samples.len());
    for run in runs {
        if gapped && run.len() == 1 {
            if let Some(sample) = samples[run.start] {
                ops.push(Op::Dot(x_of(run.start), y_of(sample)));
            }
            continue;
        }
        ops.push(Op::NewPath);
        for (i, sample) in run.clone().zip(samples[run.clone()].iter().flatten()) {
            let (x, y) = (x_of(i), y_of(*sample));
            ops.push(if i == run.start {
                Op::MoveTo(x, y)
            } else {
                Op::LineTo(x, y)
            });
        }
        ops.push(Op::StrokePreserve);
        // Close the path along the bottom edge for the fill.
        let right = if run.end == samples.len() {
            w
        } else {
            x_of(run.end - 1)
        };
        let left = if run.start == 0 { 0.0 } else { x_of(run.start) };
        ops.push(Op::LineTo(right, h));
        ops.push(Op::LineTo(left, h));
        ops.push(Op::ClosePath);
        ops.push(Op::Fill);
    }
    ops
}

// ── Drawing ───────────────────────────────────────────────────────────────────

/// What the widget's draw function does: draw `samples` in a `width` ×
/// `height` area on `cr`, in `color`. A display-free test paints it into an
/// image and compares the pixels with the old draw function's.
fn draw(
    cr: &cairo::Context,
    samples: &[Option<f64>],
    width: i32,
    height: i32,
    domain_max: Option<f64>,
    color: &gdk::RGBA,
) {
    let ops = sparkline_ops(samples, width, height, domain_max);
    if !ops.is_empty() {
        paint(cr, &ops, color);
    }
}

/// Replay `ops` on `cr` in `color`, resolved from the widget's theme colour —
/// driven by `.hytte-sparkline { color: @accent_color; }` in CSS.
#[allow(clippy::many_single_char_names)]
fn paint(cr: &cairo::Context, ops: &[Op], color: &gdk::RGBA) {
    cr.set_antialias(cairo::Antialias::Default);
    let r = f64::from(color.red());
    let g = f64::from(color.green());
    let b = f64::from(color.blue());
    let a = f64::from(color.alpha());
    for op in ops {
        match *op {
            Op::NewPath => cr.new_path(),
            Op::MoveTo(x, y) => cr.move_to(x, y),
            Op::LineTo(x, y) => cr.line_to(x, y),
            Op::StrokePreserve => {
                cr.set_source_rgba(r, g, b, a);
                cr.set_line_width(LINE_WIDTH);
                let _ = cr.stroke_preserve();
            }
            Op::ClosePath => cr.close_path(),
            Op::Fill => {
                cr.set_source_rgba(r, g, b, a * FILL_ALPHA);
                let _ = cr.fill();
            }
            Op::Dot(x, y) => {
                cr.new_path();
                cr.arc(x, y, DOT_RADIUS, 0.0, std::f64::consts::TAU);
                cr.set_source_rgba(r, g, b, a);
                let _ = cr.fill();
            }
        }
    }
}

/// The splitter and the drawing as data (#1667), without a display.
#[cfg(test)]
pub(crate) mod path_tests {
    use super::{Op, draw, runs, sparkline_ops};
    use gtk::{cairo, gdk};

    /// [`Op`]s compared **bitwise**, so a `NaN` coordinate (which `==` calls
    /// unequal to itself) compares equal to the same `NaN`.
    pub(crate) fn same<T: std::fmt::Debug>(a: &[T], b: &[T]) -> bool {
        format!("{a:?}") == format!("{b:?}")
    }

    /// The widget's drawing before gaps existed, transcribed from
    /// `draw_sparkline` as it stood on `origin/main` (02ba0bf4) with each
    /// cairo call recorded instead of made. The oracle the no-regression test
    /// holds [`sparkline_ops`] to.
    #[allow(clippy::many_single_char_names)]
    fn before_gaps(samples: &[f64], width: i32, height: i32, domain_max: Option<f64>) -> Vec<Op> {
        let mut ops = Vec::new();
        if width <= 0 || height <= 0 || samples.is_empty() {
            return ops;
        }
        let w = f64::from(width);
        let h = f64::from(height);
        let denom = match domain_max {
            Some(m) if m > 0.0 => m,
            _ => samples
                .iter()
                .copied()
                .fold(0.0_f64, f64::max)
                .max(f64::EPSILON),
        };
        let count = crate::cast::usize_to_f64(samples.len());
        let step_x = if count <= 1.0 { 0.0 } else { w / (count - 1.0) };
        ops.push(Op::NewPath);
        for (i, sample) in samples.iter().enumerate() {
            let x = crate::cast::usize_to_f64(i) * step_x;
            let norm = (*sample / denom).clamp(0.0, 1.0);
            let y = h - norm * h;
            if i == 0 {
                ops.push(Op::MoveTo(x, y));
            } else {
                ops.push(Op::LineTo(x, y));
            }
        }
        ops.push(Op::StrokePreserve);
        ops.push(Op::LineTo(w, h));
        ops.push(Op::LineTo(0.0, h));
        ops.push(Op::ClosePath);
        ops.push(Op::Fill);
        ops
    }

    /// Every gapless input the Stats page, the network rows, the Power drawer
    /// and the plugin reconciler can hand the widget, including the ones only
    /// a buggy caller would: an empty ring, one sample, a `NaN` (which a
    /// non-wire caller can still push), infinities, negatives, every kind of
    /// domain, and an area with no size.
    pub(crate) fn gapless_inputs() -> Vec<Vec<f64>> {
        vec![
            vec![],
            vec![0.5],
            vec![0.0, 1.0],
            vec![0.1, 0.5, 0.9, 0.3, 0.7, 0.2, 0.8],
            (0..96).map(|i| f64::from(i % 17) * 3.7).collect(),
            vec![0.0; 12],
            vec![f64::NAN, 0.5, 0.25],
            vec![0.5, f64::NAN, f64::INFINITY, -3.0, f64::NEG_INFINITY],
            vec![f64::NAN],
            vec![-1.0, -2.0],
            vec![1e300, 2e300, 0.0],
        ]
    }

    pub(crate) fn domains() -> [Option<f64>; 6] {
        [
            None,
            Some(1.0),
            Some(100.0),
            Some(0.0),
            Some(-5.0),
            Some(f64::NAN),
        ]
    }

    pub(crate) fn sizes() -> [(i32, i32); 5] {
        [(120, 24), (97, 31), (1, 1), (0, 24), (120, -1)]
    }

    /// **No regression (#1667).** A series with no gap draws exactly what the
    /// widget drew before gaps existed: the same cairo calls with bit-identical
    /// coordinates, for every caller's kind of input. So the Stats page, the
    /// network rows and the plugin reconciler's `Node::Sparkline` render as
    /// they did.
    ///
    /// **Falsified** by closing the fill at the run's own last sample instead
    /// of at the area's width, or by drawing a one-sample series as a dot.
    #[test]
    fn a_gapless_series_draws_exactly_as_before_gaps() {
        for samples in gapless_inputs() {
            let as_options: Vec<Option<f64>> = samples.iter().copied().map(Some).collect();
            for domain in domains() {
                for (w, h) in sizes() {
                    let now = sparkline_ops(&as_options, w, h, domain);
                    let then = before_gaps(&samples, w, h, domain);
                    assert!(
                        same(&now, &then),
                        "{samples:?} at {w}×{h}, domain {domain:?}:\n now  {now:?}\n then {then:?}"
                    );
                }
            }
        }
    }

    // ── The splitter ────────────────────────────────────────────────────────

    /// **Falsified** by never ending a run at a gap (the splitter joins across
    /// it): every case with an interior gap goes red.
    // A list of one run is what the splitter answers for a series with no
    // interior gap, so a one-range `vec!` is the expected value, not a typo
    // for a `Vec` of the range's indices.
    #[allow(clippy::single_range_in_vec_init)]
    #[test]
    fn the_splitter_breaks_at_every_gap() {
        let (n, v) = (None, Some(1.0));
        assert_eq!(runs(&[v, v, v]), vec![0..3], "no gap: one run");
        assert_eq!(runs(&[n, v, v]), vec![1..3], "a gap at the start");
        assert_eq!(runs(&[v, n, v, v]), vec![0..1, 2..4], "a gap in the middle");
        assert_eq!(runs(&[v, v, n]), vec![0..2], "a gap at the end");
        assert_eq!(
            runs(&[v, n, n, n, v]),
            vec![0..1, 4..5],
            "consecutive gaps are one break"
        );
        assert_eq!(
            runs(&[n, n, n]),
            Vec::<std::ops::Range<usize>>::new(),
            "all gaps"
        );
        assert_eq!(runs(&[]), Vec::<std::ops::Range<usize>>::new());
        assert_eq!(runs(&[n, v, n]), vec![1..2], "a single point between gaps");
        assert_eq!(
            runs(&[Some(f64::NAN), n, Some(0.0)]),
            vec![0..1, 2..3],
            "a NaN is a value, not a gap"
        );
    }

    /// A gap breaks the path: each run is its own stroked, filled path, a
    /// sample keeps its slot on the time axis, and each fill closes at its
    /// own run's ends.
    ///
    /// **Falsified** by the splitter joining across the gap (one path from
    /// x 0 to x 60), or by laying the samples out without their gaps' slots.
    #[test]
    fn a_gap_in_the_middle_draws_two_paths() {
        let samples = [Some(0.0), Some(1.0), None, Some(1.0), Some(0.0)];
        let ops = sparkline_ops(&samples, 60, 10, Some(1.0));
        assert_eq!(
            ops,
            vec![
                Op::NewPath,
                Op::MoveTo(0.0, 10.0),
                Op::LineTo(15.0, 0.0),
                Op::StrokePreserve,
                Op::LineTo(15.0, 10.0),
                Op::LineTo(0.0, 10.0),
                Op::ClosePath,
                Op::Fill,
                Op::NewPath,
                Op::MoveTo(45.0, 0.0),
                Op::LineTo(60.0, 10.0),
                Op::StrokePreserve,
                Op::LineTo(60.0, 10.0),
                Op::LineTo(45.0, 10.0),
                Op::ClosePath,
                Op::Fill,
            ]
        );
    }

    /// Gaps at either end leave the line where it is on the time axis: a
    /// leading gap starts the line late, a trailing one ends it early.
    #[test]
    fn gaps_at_the_ends_keep_the_line_in_its_slots() {
        let leading = sparkline_ops(&[None, None, Some(1.0), Some(1.0)], 30, 10, Some(1.0));
        assert_eq!(leading[1], Op::MoveTo(20.0, 0.0), "{leading:?}");
        assert_eq!(leading[2], Op::LineTo(30.0, 0.0), "{leading:?}");
        let trailing = sparkline_ops(&[Some(1.0), Some(1.0), None, None], 30, 10, Some(1.0));
        assert_eq!(trailing[1], Op::MoveTo(0.0, 0.0), "{trailing:?}");
        assert_eq!(trailing[2], Op::LineTo(10.0, 0.0), "{trailing:?}");
        assert_eq!(
            trailing[4],
            Op::LineTo(10.0, 10.0),
            "the fill closes at the run"
        );
    }

    /// A lone sample between gaps strokes nothing as a line, so it is a dot;
    /// a series of gaps alone draws nothing; the scale ignores the gaps.
    #[test]
    fn a_lone_sample_is_a_dot_and_all_gaps_draw_nothing() {
        assert_eq!(
            sparkline_ops(&[None, Some(2.0), None, Some(4.0), Some(4.0)], 40, 10, None),
            vec![
                Op::Dot(10.0, 5.0),
                Op::NewPath,
                Op::MoveTo(30.0, 0.0),
                Op::LineTo(40.0, 0.0),
                Op::StrokePreserve,
                Op::LineTo(40.0, 10.0),
                Op::LineTo(30.0, 10.0),
                Op::ClosePath,
                Op::Fill,
            ]
        );
        assert!(sparkline_ops(&[None, None], 40, 10, None).is_empty());
        assert!(sparkline_ops(&[], 40, 10, None).is_empty());
    }

    // ── The replay, in pixels ───────────────────────────────────────────────

    /// The image surface every paint test draws on: larger than every area
    /// in [`sizes`], so nothing is clipped.
    const SURFACE: (i32, i32) = (130, 40);

    /// What `draw` paints on a fresh, transparent [`SURFACE`]: its ARGB32
    /// bytes (one native-endian, premultiplied `u32` per pixel) and the row
    /// stride.
    pub(crate) fn pixels(draw: impl FnOnce(&cairo::Context)) -> (Vec<u8>, usize) {
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, SURFACE.0, SURFACE.1)
            .expect("an image surface");
        {
            let cr = cairo::Context::new(&surface).expect("a cairo context");
            draw(&cr);
        }
        surface.flush();
        let stride = usize::try_from(surface.stride()).expect("a positive stride");
        let bytes = surface.data().expect("the surface's bytes").to_vec();
        (bytes, stride)
    }

    /// The premultiplied `[r, g, b, a]` of the pixel in column `col` and row
    /// `row` of [`pixels`]' bytes.
    pub(crate) fn pixel((bytes, stride): &(Vec<u8>, usize), col: usize, row: usize) -> [u8; 4] {
        let at = row * stride + col * 4;
        let argb = u32::from_ne_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
        let [alpha, red, green, blue] = argb.to_be_bytes();
        [red, green, blue, alpha]
    }

    /// `draw_sparkline` as it stood on `origin/main` (02ba0bf4), verbatim but
    /// for the colour, which it read from the widget: the cairo calls
    /// themselves, which [`before_gaps`] only records. The oracle the paint
    /// test holds the replay to.
    #[allow(clippy::many_single_char_names)]
    fn draw_before_gaps(
        cr: &cairo::Context,
        width: i32,
        height: i32,
        samples: &[f64],
        domain_max: Option<f64>,
        color: &gdk::RGBA,
    ) {
        if width <= 0 || height <= 0 || samples.is_empty() {
            return;
        }
        cr.set_antialias(cairo::Antialias::Default);
        let w = f64::from(width);
        let h = f64::from(height);
        let denom = match domain_max {
            Some(m) if m > 0.0 => m,
            _ => samples
                .iter()
                .copied()
                .fold(0.0_f64, f64::max)
                .max(f64::EPSILON),
        };
        let count = crate::cast::usize_to_f64(samples.len());
        let step_x = if count <= 1.0 { 0.0 } else { w / (count - 1.0) };
        let r = f64::from(color.red());
        let g = f64::from(color.green());
        let b = f64::from(color.blue());
        let a = f64::from(color.alpha());
        cr.new_path();
        for (i, sample) in samples.iter().enumerate() {
            let x = crate::cast::usize_to_f64(i) * step_x;
            let norm = (*sample / denom).clamp(0.0, 1.0);
            let y = h - norm * h;
            if i == 0 {
                cr.move_to(x, y);
            } else {
                cr.line_to(x, y);
            }
        }
        cr.set_source_rgba(r, g, b, a);
        cr.set_line_width(1.5);
        let _ = cr.stroke_preserve();
        cr.line_to(w, h);
        cr.line_to(0.0, h);
        cr.close_path();
        cr.set_source_rgba(r, g, b, a * 0.15);
        let _ = cr.fill();
    }

    /// **The replay paints what the old code painted (#1720 review, LOW-1).**
    /// [`a_gapless_series_draws_exactly_as_before_gaps`] pins the cairo calls
    /// as data; this pins `paint`, which turns them back into calls, by the
    /// pixels: every gapless input, painted by the widget's `draw` and by the
    /// old draw function, gives the same bytes.
    ///
    /// **Falsified** by a replay that drops the stroke (`stroke_preserve`),
    /// the fill, or the line width.
    #[test]
    fn paint_draws_exactly_what_the_old_code_drew() {
        let color = gdk::RGBA::new(0.2, 0.6, 0.9, 1.0);
        let mut drawn = 0;
        for samples in gapless_inputs() {
            let as_options: Vec<Option<f64>> = samples.iter().copied().map(Some).collect();
            for domain in domains() {
                for (w, h) in sizes() {
                    let now = pixels(|cr| draw(cr, &as_options, w, h, domain, &color));
                    let then = pixels(|cr| draw_before_gaps(cr, w, h, &samples, domain, &color));
                    assert!(
                        now == then,
                        "{samples:?} at {w}×{h}, domain {domain:?}: the pixels differ"
                    );
                    drawn += usize::from(now.0.iter().any(|&byte| byte != 0));
                }
            }
        }
        assert!(drawn > 100, "the comparison painted something: {drawn}");
    }

    /// A lone sample between gaps is a dot in the line colour, centred on its
    /// slot: here pixel (20, 5), whose centre is the dot's.
    ///
    /// **Falsified** by a replay that paints the dot in any other colour, or
    /// not at all.
    #[test]
    fn a_dot_paints_in_the_line_colour() {
        let blue = gdk::RGBA::new(0.0, 0.0, 1.0, 1.0);
        let painted = pixels(|cr| draw(cr, &[None, Some(0.5), None], 41, 11, Some(1.0), &blue));
        assert_eq!(pixel(&painted, 20, 5), [0, 0, 255, 255], "r, g, b, a");
        assert_eq!(pixel(&painted, 30, 5), [0, 0, 0, 0], "nothing beside it");
    }
}

// These build GTK widgets, so they need a display server — gated into the
// `system-tests` bucket rather than run by default. `#[gtk::test]` runs them
// on GTK's single main thread (a plain `#[test]` lands on a libtest worker
// thread and trips "GTK may only be used from the main thread", and can't
// coexist with the other `#[gtk::test]`s in this crate).
#[cfg(all(test, feature = "system-tests"))]
mod tests {
    use super::*;

    /// **#1180 item 7.** The widget wears the library's own namespace, so the
    /// library's stylesheet is what styles it.
    ///
    /// A `ts-` class stamped by `hytte-ui` is a class `hytte-ui` cannot style:
    /// `assets/hytte-ui/style.css` owns `hytte-*` and `ts-*` belongs to
    /// whichever shell is on top — so every consumer that is not `trollshell`
    /// got a sparkline with no colour and no height, and the library had no
    /// way to give it one.
    ///
    /// The negative half is the load-bearing one: it is what fails if the old
    /// class is re-added "for compatibility", which would put the library back
    /// in a namespace it does not own.
    ///
    /// **Falsified** by restoring `add_css_class("ts-sparkline")`.
    #[gtk::test]
    fn the_sparkline_wears_the_library_class_not_the_shells() {
        let s = Sparkline::new(8);
        assert!(
            s.widget().has_css_class("hytte-sparkline"),
            "the library styles its own widget through its own namespace",
        );
        assert!(
            !s.widget().has_css_class("ts-sparkline"),
            "and not through a shell's: `ts-*` is trollshell's stylesheet, which a second \
             shell built on hytte does not load",
        );
    }

    /// A fresh sparkline holds no ring memory until it is handed samples, and
    /// then only what it holds — the capacity is a bound, not an allocation.
    ///
    /// **Falsified** by `VecDeque::with_capacity(capacity)` in `new`.
    #[gtk::test]
    fn the_ring_is_allocated_lazily() {
        let s = Sparkline::new(1024);
        assert_eq!(s.samples.borrow().capacity(), 0, "nothing up front");
        s.set_samples(&[1.0, 2.0, 3.0].into_iter().collect());
        assert!(
            s.samples.borrow().capacity() < 1024,
            "a 3-sample line does not reserve the whole capacity",
        );
    }

    #[gtk::test]
    fn push_caps_at_capacity() {
        let s = Sparkline::new(3);
        for i in 0..5 {
            s.push(f64::from(i));
        }
        let v = s.samples_for_test();
        assert_eq!(v.len(), 3);
        assert_eq!(v, vec![2.0, 3.0, 4.0]);
    }

    #[gtk::test]
    fn set_samples_keeps_trailing_capacity() {
        let s = Sparkline::new(3);
        // A snapshot larger than capacity keeps only the most recent 3.
        let snap: VecDeque<f64> = (0..5).map(f64::from).collect();
        s.set_samples(&snap);
        assert_eq!(s.samples_for_test(), vec![2.0, 3.0, 4.0]);
        // Replaces (not appends): a shorter snapshot shrinks the ring.
        let short: VecDeque<f64> = [9.0].into_iter().collect();
        s.set_samples(&short);
        assert_eq!(s.samples_for_test(), vec![9.0]);
    }

    /// The gapped setter keeps the trailing `capacity` too, replaces rather
    /// than appends, and stores the gaps where they were; the plain setters
    /// never store one, a `NaN` included.
    ///
    /// **Falsified** by mapping a `NaN` to a gap in `set_samples` or `push`.
    #[gtk::test]
    fn set_samples_with_gaps_keeps_trailing_capacity_and_its_gaps() {
        let s = Sparkline::new(3);
        s.set_samples_with_gaps(&[Some(0.0), None, Some(2.0), None, Some(4.0)]);
        assert_eq!(s.samples(), vec![Some(2.0), None, Some(4.0)]);
        s.set_samples_with_gaps(&[None]);
        assert_eq!(s.samples(), vec![None]);

        s.set_samples(&[f64::NAN, 1.0].into_iter().collect());
        s.push(f64::NAN);
        assert!(
            s.samples().iter().all(Option::is_some),
            "a NaN is a value, not a gap: {:?}",
            s.samples()
        );
    }

    #[gtk::test]
    fn clear_empties() {
        let s = Sparkline::new(10);
        s.push(1.0);
        s.push(2.0);
        s.clear();
        assert!(s.samples.borrow().is_empty());
    }

    #[gtk::test]
    fn set_domain_max_round_trips() {
        let s = Sparkline::new(5);
        s.set_domain_max(Some(2.0));
        assert_eq!(s.domain_max.get(), Some(2.0));
        s.set_domain_max(None);
        assert_eq!(s.domain_max.get(), None);
    }
}

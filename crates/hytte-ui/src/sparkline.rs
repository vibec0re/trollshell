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

use gtk::cairo;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

/// A single-series sparkline widget. Cheap to clone (refcounted internals);
/// see the module docs for the ring-buffer / cairo model.
#[derive(Clone)]
pub struct Sparkline {
    inner: gtk::DrawingArea,
    samples: Rc<RefCell<VecDeque<f64>>>,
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
        let samples: Rc<RefCell<VecDeque<f64>>> = Rc::new(RefCell::new(VecDeque::new()));
        let domain_max: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));

        let samples_for_draw = samples.clone();
        let domain_max_for_draw = domain_max.clone();
        inner.set_draw_func(move |area, cr, width, height| {
            let samples = samples_for_draw.borrow();
            let dmax = domain_max_for_draw.get();
            draw_sparkline(area, cr, width, height, &samples, dmax);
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

    /// Push one sample. Drops the oldest if at capacity. Queues a redraw.
    pub fn push(&self, sample: f64) {
        {
            let mut s = self.samples.borrow_mut();
            if s.len() == self.capacity {
                s.pop_front();
            }
            s.push_back(sample);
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
            s.extend(samples.iter().skip(skip).copied());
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
    pub(crate) fn samples_for_test(&self) -> Vec<f64> {
        self.samples.borrow().iter().copied().collect()
    }

    pub(crate) fn domain_max_for_test(&self) -> Option<f64> {
        self.domain_max.get()
    }
}

// ── Drawing ───────────────────────────────────────────────────────────────────

#[allow(clippy::many_single_char_names)]
fn draw_sparkline(
    area: &gtk::DrawingArea,
    cr: &cairo::Context,
    width: i32,
    height: i32,
    samples: &VecDeque<f64>,
    domain_max: Option<f64>,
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

    // Resolve theme color via widget.color() — driven by
    // `.hytte-sparkline { color: @accent_color; }` in CSS.
    let color = area.color();
    let r = f64::from(color.red());
    let g = f64::from(color.green());
    let b = f64::from(color.blue());
    let a = f64::from(color.alpha());

    // Build path through samples.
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
    // Stroke the line.
    cr.set_source_rgba(r, g, b, a);
    cr.set_line_width(1.5);
    let _ = cr.stroke_preserve();

    // Close path along the bottom edge for the fill.
    cr.line_to(w, h);
    cr.line_to(0.0, h);
    cr.close_path();
    cr.set_source_rgba(r, g, b, a * 0.15);
    let _ = cr.fill();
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
        let v: Vec<f64> = s.samples.borrow().iter().copied().collect();
        assert_eq!(v.len(), 3);
        assert_eq!(v, vec![2.0, 3.0, 4.0]);
    }

    #[gtk::test]
    fn set_samples_keeps_trailing_capacity() {
        let s = Sparkline::new(3);
        // A snapshot larger than capacity keeps only the most recent 3.
        let snap: VecDeque<f64> = (0..5).map(f64::from).collect();
        s.set_samples(&snap);
        let v: Vec<f64> = s.samples.borrow().iter().copied().collect();
        assert_eq!(v, vec![2.0, 3.0, 4.0]);
        // Replaces (not appends): a shorter snapshot shrinks the ring.
        let short: VecDeque<f64> = [9.0].into_iter().collect();
        s.set_samples(&short);
        let v: Vec<f64> = s.samples.borrow().iter().copied().collect();
        assert_eq!(v, vec![9.0]);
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

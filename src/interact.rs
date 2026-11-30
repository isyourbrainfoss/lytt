// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in interaction timings. With `LYTT_TRACE` and `LYTT_BENCH` both unset,
//! nothing is formatted and no frame-clock handler is connected.
//!
//! A traced action prints two lines:
//! `trace: <label>-handler <ms>` is the time until the handler returns.
//! `trace: <label> <ms>` is the time until the next frame is painted
//! (`GdkFrameClock::after-paint`, once).

use gtk::glib;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

pub fn enabled() -> bool {
    std::env::var_os("LYTT_TRACE").is_some() || std::env::var_os("LYTT_BENCH").is_some()
}

pub fn bench() -> bool {
    std::env::var_os("LYTT_BENCH").is_some()
}

/// Prints the handler time on drop, and the paint time from `after-paint`.
///
/// The paint callback is armed in [`start`](FrameTrace::start), before the
/// handler returns, so a fill scheduled afterwards runs after that line is
/// printed. Call [`cancel`](FrameTrace::cancel) to drop it without printing.
/// That is how an empty cover-art poll stays silent.
pub struct FrameTrace {
    label: &'static str,
    start: Instant,
    /// Shared with the paint callback. [`cancel`](FrameTrace::cancel) clears it.
    live: Rc<Cell<bool>>,
    /// `false` when the window had no frame clock and the paint line is
    /// printed from [`Drop`] instead.
    armed: bool,
}

impl FrameTrace {
    pub fn start(win: &impl IsA<gtk::Window>, label: &'static str) -> Self {
        let live = Rc::new(Cell::new(enabled()));
        let start = Instant::now();
        let armed = if live.get() {
            arm_after_paint(&win.clone().upcast(), label, start, live.clone())
        } else {
            false
        };
        Self {
            label,
            start,
            live,
            armed,
        }
    }

    pub fn cancel(self) {
        self.live.set(false);
    }
}

impl Drop for FrameTrace {
    fn drop(&mut self) {
        if !self.live.get() {
            return;
        }
        let handler = self.start.elapsed().as_millis();
        eprintln!("trace: {}-handler {handler}", self.label);
        if !self.armed {
            eprintln!("trace: {} {}", self.label, handler);
        }
    }
}

fn arm_after_paint(
    win: &gtk::Window,
    label: &'static str,
    start: Instant,
    live: Rc<Cell<bool>>,
) -> bool {
    let Some(clock) = win.frame_clock() else {
        return false;
    };
    let win = win.clone();
    let id_slot: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::new(RefCell::new(None));
    let slot = id_slot.clone();
    let id = clock.connect_after_paint(move |_| {
        if let Some(id) = slot.borrow_mut().take() {
            if let Some(clock) = win.frame_clock() {
                clock.disconnect(id);
            }
        }
        if live.get() {
            eprintln!("trace: {label} {}", start.elapsed().as_millis());
        }
    });
    *id_slot.borrow_mut() = Some(id);
    true
}

/// Run `f` once, after the next frame is painted.
///
/// A fill scheduled here does not land in the frame the caller just queued.
/// With no frame clock, `f` runs immediately.
pub fn after_next_paint(widget: &impl IsA<gtk::Widget>, f: impl FnOnce() + 'static) {
    let widget = widget.clone().upcast::<gtk::Widget>();
    let Some(clock) = widget.frame_clock() else {
        f();
        return;
    };
    let id_slot: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::new(RefCell::new(None));
    let slot = id_slot.clone();
    let widget = widget.clone();
    let f = Rc::new(RefCell::new(Some(f)));
    let id = clock.connect_after_paint(move |_| {
        if let Some(id) = slot.borrow_mut().take() {
            if let Some(clock) = widget.frame_clock() {
                clock.disconnect(id);
            }
        }
        if let Some(f) = f.borrow_mut().take() {
            f();
        }
    });
    *id_slot.borrow_mut() = Some(id);
}

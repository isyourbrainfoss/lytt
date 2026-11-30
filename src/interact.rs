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
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

pub fn enabled() -> bool {
    std::env::var_os("LYTT_TRACE").is_some() || std::env::var_os("LYTT_BENCH").is_some()
}

pub fn bench() -> bool {
    std::env::var_os("LYTT_BENCH").is_some()
}

/// Prints the handler time on drop, then waits for one painted frame.
///
/// Call [`cancel`](FrameTrace::cancel) to drop it without printing. That is
/// how an empty cover-art poll stays silent.
pub struct FrameTrace {
    win: gtk::Window,
    label: &'static str,
    start: Instant,
    on: bool,
}

impl FrameTrace {
    pub fn start(win: &impl IsA<gtk::Window>, label: &'static str) -> Self {
        Self {
            win: win.clone().upcast(),
            label,
            start: Instant::now(),
            on: enabled(),
        }
    }

    pub fn cancel(mut self) {
        self.on = false;
    }
}

impl Drop for FrameTrace {
    fn drop(&mut self) {
        if !self.on {
            return;
        }
        self.on = false;
        let handler = self.start.elapsed().as_millis();
        eprintln!("trace: {}-handler {handler}", self.label);
        arm_after_paint(&self.win, self.label, self.start);
    }
}

fn arm_after_paint(win: &gtk::Window, label: &'static str, start: Instant) {
    let Some(clock) = win.frame_clock() else {
        eprintln!("trace: {label} {}", start.elapsed().as_millis());
        return;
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
        eprintln!("trace: {label} {}", start.elapsed().as_millis());
    });
    *id_slot.borrow_mut() = Some(id);
}

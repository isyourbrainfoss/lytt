// SPDX-License-Identifier: GPL-3.0-or-later
//! Cheap startup timings. With `LYTT_STARTUP_TRACE` unset, [`Trace::mark`]
//! returns without formatting a line.

use std::time::Instant;

#[derive(Clone)]
pub struct Trace {
    start: Instant,
    enabled: bool,
}

impl Trace {
    pub fn start() -> Self {
        let enabled = std::env::var_os("LYTT_STARTUP_TRACE").is_some();
        let trace = Self {
            start: Instant::now(),
            enabled,
        };
        trace.mark("main");
        trace
    }

    pub fn mark(&self, phase: &str) {
        if self.enabled {
            let ms = self.start.elapsed().as_millis();
            eprintln!("lytt: startup {phase} {ms}");
        }
    }
}

pub fn exit_after_first_frame() -> bool {
    std::env::var_os("LYTT_EXIT_AFTER_FIRST_FRAME").is_some()
}

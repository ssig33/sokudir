//! With `SOKUDIR_PERF=1`, prints how long things take to stderr.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::time::Instant;

static START: OnceLock<Option<Instant>> = OnceLock::new();
static FIRST: AtomicU8 = AtomicU8::new(0);

pub fn start() {
    let on = std::env::var_os("SOKUDIR_PERF").is_some();
    let _ = START.set(on.then(Instant::now));
}

pub struct Span(Option<(&'static str, Instant)>);

pub fn span(name: &'static str) -> Span {
    Span(START.get().copied().flatten().map(|_| (name, Instant::now())))
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((name, start)) = self.0 {
            eprintln!("perf: {name} {:?}", start.elapsed());
        }
    }
}

/// Reports the time since startup at the first frame, and at the first one with a full listing.
pub fn first_frame(complete: bool) {
    let Some(start) = START.get().copied().flatten() else { return };
    let stage = if complete { 2 } else { 1 };
    if FIRST.fetch_max(stage, Relaxed) < stage {
        eprintln!(
            "perf: startup to {} {:?}",
            if complete { "complete listing" } else { "first frame" },
            start.elapsed()
        );
    }
}

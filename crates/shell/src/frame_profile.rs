//! Optional CPU wall-clock measurements of a window redraw. Reading or
//! resetting these counters never requests a frame.
use std::time::Duration;

use apace_paint::PaintStats;
use web_time::Instant;

/// One resolve attempt. A recorded callback need not result in a present.
#[derive(Debug, Clone, Copy)]
pub struct FrameSample {
    /// First draw after completing surface resume.
    pub resume: bool,
    /// Time inside document resolution.
    pub resolve: Duration,
    /// Time from the start of resolve to the end of render or the skip decision.
    pub total: Duration,
    /// Absent when hidden, blocked on resources or the backend skipped drawing.
    pub recording: Option<RecordingSample>,
}

#[derive(Debug, Clone, Copy)]
pub struct RecordingSample {
    /// CPU time inside the renderer's drawing callback.
    pub paint: Duration,
    /// Time from callback completion to render return. May include encoding,
    /// submission or waiting. This does not establish GPU or display completion.
    pub backend_tail: Duration,
    pub stats: PaintStats,
}

/// Disabled by default. Stores only the latest attempt, with no frame history.
#[derive(Default)]
pub struct FrameProfile {
    enabled: bool,
    latest: Option<FrameSample>,
}

impl FrameProfile {
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.clear();
    }

    pub fn latest(&self) -> Option<FrameSample> {
        self.latest
    }

    pub fn clear(&mut self) {
        self.latest = None;
    }

    pub(crate) fn begin(&mut self, resume: bool) -> Option<FrameTimer> {
        self.clear();
        self.enabled.then(|| FrameTimer {
            resume,
            start: Instant::now(),
            resolve: Duration::ZERO,
            paint: None,
        })
    }

    pub(crate) fn finish(&mut self, timer: Option<FrameTimer>, stats: PaintStats) {
        if let Some(timer) = timer {
            let end = Instant::now();
            self.latest = Some(FrameSample {
                resume: timer.resume,
                resolve: timer.resolve,
                total: end.duration_since(timer.start),
                recording: timer.paint.map(|(start, stop)| RecordingSample {
                    paint: stop.duration_since(start),
                    backend_tail: end.duration_since(stop),
                    stats,
                }),
            });
        }
    }
}

pub(crate) struct FrameTimer {
    resume: bool,
    start: Instant,
    resolve: Duration,
    paint: Option<(Instant, Instant)>,
}

impl FrameTimer {
    pub(crate) fn resolved(&mut self) {
        self.resolve = self.start.elapsed();
    }

    pub(crate) fn record(timer: &mut Option<Self>, paint: impl FnOnce()) {
        if let Some(timer) = timer {
            let start = Instant::now();
            paint();
            timer.paint = Some((start, Instant::now()));
        } else {
            paint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_attempts_and_resets_never_report_stale_draws() {
        let mut profile = FrameProfile::default();
        let mut calls = 0;
        let stats = PaintStats {
            visited: 11,
            ..Default::default()
        };
        let mut off = profile.begin(false);
        FrameTimer::record(&mut off, || calls += 1);
        profile.finish(off, stats);
        assert!(profile.latest().is_none());
        profile.set_enabled(true);
        let mut on = profile.begin(true);
        on.as_mut().unwrap().resolved();
        FrameTimer::record(&mut on, || calls += 1);
        profile.finish(on, stats);
        let sample = profile.latest().unwrap();
        let draw = sample.recording.unwrap();
        assert!(sample.resume);
        assert_eq!(draw.stats, stats);
        assert!(sample.total >= sample.resolve + draw.paint + draw.backend_tail);
        let skipped = profile.begin(false);
        profile.finish(skipped, stats);
        assert!(profile.latest().unwrap().recording.is_none());
        profile.set_enabled(false);
        assert!(profile.latest().is_none());
        assert_eq!(calls, 2);
    }
}

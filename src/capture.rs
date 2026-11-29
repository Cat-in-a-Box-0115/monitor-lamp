// Downsampled screen frames drive the shared colour sampler and lamp stream.

use crate::lamp::Lamp;
use crate::platform::capture::Capture;
use detent::capture_run::{CaptureRuns, Run};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FRAME: Duration = Duration::from_millis(33);

pub(crate) enum Sample {
    Color([f64; 3]),
    /// Nearly black screen: keep the last colour
    Dark,
    /// Nothing changed on screen since the last frame
    Same,
}

/// Dominant colour of a BGRA image at full intensity, favouring vivid, bright pixels
pub(crate) fn dominant(px: &[u8], width: usize, height: usize, stride: usize) -> Sample {
    let (mut r, mut g, mut b, mut w) = (0.0, 0.0, 0.0, 0.0);
    for row in 0..height {
        for p in px[row * stride..row * stride + width * 4].chunks_exact(4) {
            let (pb, pg, pr) = (p[0] as f64, p[1] as f64, p[2] as f64);
            let max = pr.max(pg).max(pb);
            let min = pr.min(pg).min(pb);
            let sat = if max > 0.0 { (max - min) / max } else { 0.0 };
            let wt = 0.03 + sat * sat * (max / 255.0);
            r += pr * wt;
            g += pg * wt;
            b += pb * wt;
            w += wt;
        }
    }
    if w == 0.0 {
        return Sample::Dark;
    }
    let (r, g, b) = (r / w, g / w, b / w);
    let peak = r.max(g).max(b);
    if peak < 10.0 {
        return Sample::Dark;
    }
    let k = 255.0 / peak; // full intensity; the brightness slider sets the level
    Sample::Color([r * k, g * k, b * k])
}

pub struct ScreenSync {
    runs: CaptureRuns,
    /// 0 = instant … 10 = ambient
    pub smoothing: AtomicU32,
}

pub struct Frame {
    pub rgb: u32,
    pub rate: u32,
}

impl ScreenSync {
    pub fn new(smoothing: u32) -> Arc<Self> {
        Arc::new(ScreenSync { runs: CaptureRuns::default(), smoothing: AtomicU32::new(smoothing) })
    }

    pub fn running(&self) -> bool {
        self.runs.active()
    }

    pub fn stop(&self) {
        self.runs.stop();
    }

    /// `on_frame` gets the current colour about 10 times a second, for the preview.
    /// `dry_run` skips sending to the lamp (for testing).
    pub fn is_current(&self, run: &Run) -> bool {
        self.runs.is_current(run)
    }

    pub fn start(
        self: &Arc<Self>,
        lamp: Arc<Lamp>,
        dry_run: bool,
        on_frame: impl Fn(Run, Frame) + Send + 'static,
        on_error: impl FnOnce(Run, String) + Send + 'static,
    ) {
        let Some(run) = self.runs.start() else { return };
        let me = self.clone();
        std::thread::spawn(move || {
            let report = |error| {
                if run.active() {
                    run.cancel();
                    on_error(run.clone(), error);
                }
            };
            let mut source = match Capture::new() {
                Ok(source) => source,
                Err(error) => return report(error),
            };
            // Without screen changes the smoothing still has to settle, so keep
            // stepping towards the last captured colour.
            let mut target: Option<[f64; 3]> = None;
            let mut ema: Option<[f64; 3]> = None;
            let mut last: Option<u32> = None;
            let (mut sent, mut rate_at, mut shown_at) = (0u32, Instant::now(), Instant::now());
            let mut rate = 0;
            while run.active() {
                let t0 = Instant::now();
                match source.sample() {
                    Ok(Sample::Color(c)) => target = Some(c),
                    Ok(Sample::Dark | Sample::Same) => {}
                    Err(error) => return report(error),
                }
                if let Some(c) = target {
                    let s = me.smoothing.load(Ordering::Relaxed).min(10);
                    let a = 1.0 - s as f64 / 12.0; // 1 = instant, lower = more smoothing between frames
                    let e = match ema {
                        Some(e) => [e[0] + (c[0] - e[0]) * a, e[1] + (c[1] - e[1]) * a, e[2] + (c[2] - e[2]) * a],
                        None => c,
                    };
                    ema = Some(e);
                    let rgb = ((e[0].round() as u32) << 16) | ((e[1].round() as u32) << 8) | e[2].round() as u32;
                    let diff = last.map_or(999, |l| {
                        let d = |sh: u32| ((rgb >> sh & 255) as i32 - (l >> sh & 255) as i32).unsigned_abs();
                        d(16) + d(8) + d(0)
                    });
                    if diff >= 4 {
                        if !dry_run {
                            lamp.stream_for(&run, rgb, if s == 0 { 0 } else { 30 + s * 20 });
                        }
                        last = Some(rgb);
                        sent += 1;
                    }
                    if shown_at.elapsed() >= Duration::from_millis(100) {
                        shown_at = Instant::now();
                        on_frame(run.clone(), Frame { rgb, rate });
                    }
                }
                if rate_at.elapsed() >= Duration::from_secs(1) {
                    rate = (sent as f64 / rate_at.elapsed().as_secs_f64()).round() as u32;
                    sent = 0;
                    rate_at = Instant::now();
                }
                std::thread::sleep(FRAME.saturating_sub(t0.elapsed()));
            }
        });
    }
}

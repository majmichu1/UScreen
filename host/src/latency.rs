//! End-to-end latency measurement.
//!
//! Every access unit leaving the encoder gets a sequence number and a host
//! timestamp. The tablet echoes the sequence number back over the existing
//! input WebSocket once the frame has actually been rendered, so the round trip
//! is measured entirely on the host's clock — no clock synchronisation between
//! the two machines, which is what makes naive "timestamp in the stream"
//! approaches useless.
//!
//! The host measures encoder output to acknowledgement, including callback delivery
//! on Android and the return trip. The helper reports capture→FIFO separately.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::info;

/// How many in-flight frames to remember. At 60 fps this is ~4s of history,
/// far more than any sane round trip, and bounded so a tablet that stops
/// reporting cannot grow this without limit.
const MAX_TRACKED: usize = 256;

/// Samples kept for the percentile report. One report covers ~5s.
const MAX_SAMPLES: usize = 1024;

#[derive(Default)]
struct Inner {
    /// (seq, time the access unit left the encoder), oldest first.
    sent: VecDeque<(u32, Instant)>,
    /// Round-trip latencies in microseconds, for the current report window.
    samples: Vec<u32>,
    /// Arrival to Android render callback delivery, reported by the tablet.
    decode_samples: Vec<u32>,
    /// Frames that were sent but whose acknowledgement never arrived before
    /// they aged out — a direct sign of frames being dropped downstream.
    lost: u64,
    /// Gaps between display acknowledgements include idle time. A long
    /// IDR wait can leave a gap even when every delivered frame is fast.
    last_ack: Option<Instant>,
    max_ack_gap: std::time::Duration,
    last_report: Option<Instant>,
    encoded_history: VecDeque<(Instant, u32)>,
}

#[derive(Clone, Default)]
pub struct LatencyTracker {
    inner: Arc<Mutex<Inner>>,
}

impl LatencyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// An access unit just left the encoder.
    pub fn on_encoded(&self, seq: u32) {
        let Ok(mut g) = self.inner.lock() else { return };
        let now = Instant::now();
        g.last_report.get_or_insert(now);
        if g.encoded_history.len() == MAX_SAMPLES {
            g.encoded_history.pop_front();
        }
        g.encoded_history.push_back((now, seq));
        g.sent.push_back((seq, now));
        while g.sent.len() > MAX_TRACKED {
            g.sent.pop_front();
            g.lost += 1;
        }
    }

    pub fn mark_pause(&self, id: u64) {
        let Ok(g) = self.inner.lock() else { return };
        let now = Instant::now();
        let age = |t: Instant| now.duration_since(t).as_millis();
        let history = &g.encoded_history;
        let recent = |t: Instant| now.duration_since(t) <= Duration::from_secs(8);
        let frames = history.iter().rev().take_while(|(t, _)| recent(*t)).count();
        let max_gap_ms = history
            .iter()
            .zip(history.iter().skip(1))
            .rev()
            .take_while(|(_, (t, _))| recent(*t))
            .map(|((a, _), (b, _))| (*b - *a).as_millis())
            .max();
        let latest = history.back().map(|(t, seq)| (age(*t), *seq));
        drop(g);
        info!("Pause {id} host receipt: last 8s encoder output frames={frames} max_gap_ms={max_gap_ms:?} latest(age_ms,seq)={latest:?}.");
    }

    /// The tablet reports that this frame is on screen.
    pub fn on_rendered(&self, seq: u32, decode_us: i64) {
        let Ok(mut g) = self.inner.lock() else { return };
        // Everything queued before this frame is now known to be behind it;
        // drop it so the deque tracks only genuinely in-flight frames.
        let Some(pos) = g.sent.iter().position(|(s, _)| *s == seq) else {
            return;
        };
        let (_, at) = g.sent[pos];
        let now = Instant::now();
        if let Some(last) = g.last_ack.replace(now) {
            g.max_ack_gap = g.max_ack_gap.max(now.duration_since(last));
        }
        let micros = now.duration_since(at).as_micros().min(u32::MAX as u128) as u32;
        g.sent.drain(..=pos);
        if g.samples.len() < MAX_SAMPLES {
            g.samples.push(micros);
            if decode_us > 0 {
                g.decode_samples
                    .push((decode_us as u128).min(u32::MAX as u128) as u32);
            }
        }
    }

    /// Log percentiles if the report window has elapsed. Cheap to call often.
    pub fn maybe_report(&self) {
        let Ok(mut g) = self.inner.lock() else { return };
        let Some(last) = g.last_report else { return };
        if last.elapsed().as_secs() < 5 {
            return;
        }
        g.last_report = Some(Instant::now());

        if g.samples.is_empty() {
            // Silence here means the tablet never acknowledged anything, which
            // is itself worth saying out loud.
            if g.lost > 0 {
                info!(
                    "Latency: no frames acknowledged by the tablet ({} aged out)",
                    g.lost
                );
                g.lost = 0;
            }
            return;
        }

        let mut s = std::mem::take(&mut g.samples);
        let mut d = std::mem::take(&mut g.decode_samples);
        let lost = std::mem::take(&mut g.lost);
        let max_gap = std::mem::take(&mut g.max_ack_gap);
        let inflight = g.sent.len();
        drop(g);

        s.sort_unstable();
        let pct = |v: &[u32], p: f64| -> f64 {
            let idx = ((v.len() as f64 - 1.0) * p).round() as usize;
            v[idx] as f64 / 1000.0
        };
        let total_p50 = pct(&s, 0.50);
        info!(
            "Latency encode→ack: p50 {:.1}ms  p95 {:.1}ms  max {:.1}ms  ({} samples, {} in flight, {} aged out)  max ACK gap {:.1}ms",
            total_p50,
            pct(&s, 0.95),
            pct(&s, 1.0),
            s.len(),
            inflight,
            lost,
            max_gap.as_secs_f64() * 1000.0
        );

        if !d.is_empty() {
            d.sort_unstable();
            let decode_p50 = pct(&d, 0.50);
            info!(
                "  tablet arrival→callback p50 {:.1}ms  p95 {:.1}ms",
                decode_p50,
                pct(&d, 0.95)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledged_frames_remain_in_the_bounded_pause_history() {
        let tracker = LatencyTracker::new();
        for seq in 0..(MAX_SAMPLES as u32 + 1) {
            tracker.on_encoded(seq);
        }
        tracker.on_rendered(MAX_SAMPLES as u32, 10);
        let history = tracker.inner.lock().unwrap();
        assert!(history.sent.is_empty());
        assert_eq!(history.encoded_history.len(), MAX_SAMPLES);
        assert_eq!(history.encoded_history.front().unwrap().1, 1);
    }
}

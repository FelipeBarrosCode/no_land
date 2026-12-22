// SPDX-License-Identifier: GPL-3.0-only
//! Measure provider delivery at the consumer boundary, not NIC utilization.
//! Overlapping streams share one clock. Retransmitted bytes count as traffic.
use super::*;

#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct Metrics {
    pub first_byte_us: Option<u64>,
    pub last_byte_us: Option<u64>,
    pub delivered_bytes: u64,
    pub delivery_span_us: u64,
    pub stream_active_us: u64,
    pub stream_worker_us: u64,
    pub stream_idle_us: u64,
    pub post_delivery_us: u64,
    pub packs_started: u64,
    pub packs_decoded: u64,
    pub packs_assembled: u64,
    pub max_stream_us: u64,
    pub max_assembly_tail_us: u64,
    pub peak_window_bytes_per_second: u64,
    pub stream_restarts: u64,
    #[serde(rename = "initial_download_limit")]
    pub initial_limit: usize,
    #[serde(rename = "adaptive_download_limit")]
    pub current_limit: usize,
    #[serde(rename = "download_limit_reductions")]
    pub reductions: u64,
    #[serde(rename = "download_limit_increases")]
    pub increases: u64,
}

#[derive(Default)]
struct Activity {
    last: Option<Instant>,
    active: u64,
    wall: u64,
    workers: u64,
    idle: u64,
    started: u64,
}

impl Activity {
    fn sample(&mut self, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            if self.active != 0 {
                let us = now.duration_since(last).as_micros() as u64;
                self.wall += us;
                self.workers += us * self.active;
            } else {
                self.idle += now.duration_since(last).as_micros() as u64;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Delivery {
    activity: std::sync::Mutex<Activity>,
    start: std::sync::OnceLock<Instant>,
    first: AtomicU64,
    last: AtomicU64,
    bytes: AtomicU64,
    restarts: AtomicU64,
    decoded: AtomicU64,
}

impl Delivery {
    pub fn start(&self, first_part: bool) {
        self.start.get_or_init(Instant::now);
        let mut activity = self.activity.lock().unwrap();
        activity.sample(Instant::now());
        activity.active += 1;
        activity.started += u64::from(first_part);
    }
    pub fn stop(&self) {
        let mut activity = self.activity.lock().unwrap();
        activity.sample(Instant::now());
        activity.active -= 1;
    }
    pub fn restart(&self) {
        self.restarts.fetch_add(1, Ordering::Relaxed);
    }
    pub fn decoded(&self) {
        self.decoded.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        // Reserve zero for "no delivery", even on coarse platform clocks.
        let stamp = elapsed_us(*self.start.get_or_init(Instant::now)).saturating_add(1);
        self.first
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |prev| {
                (prev == 0 || stamp < prev).then_some(stamp)
            })
            .ok();
        self.last.fetch_max(stamp, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub fn snapshot(&self, metrics: &mut Metrics) {
        let mut activity = self.activity.lock().unwrap();
        // Idle excludes the trailing validation/commit period, even when a
        // progress callback samples it several times after the last stream.
        if activity.active != 0 {
            activity.sample(Instant::now());
        }
        metrics.packs_started = activity.started;
        metrics.packs_decoded = self.decoded.load(Ordering::Relaxed);
        metrics.stream_idle_us = activity.idle;
        metrics.stream_active_us = activity.wall;
        metrics.stream_worker_us = activity.workers;
        metrics.first_byte_us = self.first.load(Ordering::Relaxed).checked_sub(1);
        metrics.last_byte_us = self.last.load(Ordering::Relaxed).checked_sub(1);
        if let (Some(start), Some(last)) = (self.start.get(), metrics.last_byte_us) {
            metrics.post_delivery_us = elapsed_us(*start).saturating_sub(last);
        }
        metrics.delivery_span_us = metrics
            .last_byte_us
            .unwrap_or_default()
            .saturating_sub(metrics.first_byte_us.unwrap_or_default());
        metrics.delivered_bytes = self.bytes.load(Ordering::Relaxed);
        metrics.stream_restarts = self.restarts.load(Ordering::Relaxed);
    }
}

pub(super) struct Window(noland_state_core::transfer_clock::BandwidthWindow);

impl Window {
    pub fn new(ceiling: usize) -> Self {
        Self(noland_state_core::transfer_clock::BandwidthWindow::new(
            ceiling,
        ))
    }

    pub fn update(&mut self, now: Instant, metrics: &mut Metrics, pressure: bool) -> usize {
        metrics.initial_limit = self.0.ceiling();
        metrics.current_limit = self.0.update(
            now,
            metrics.delivered_bytes,
            metrics.stream_restarts,
            pressure,
        );
        metrics.peak_window_bytes_per_second = self.0.peak;
        metrics.increases = self.0.increases;
        metrics.reductions = self.0.reductions;
        metrics.current_limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlapping_streams_count_wall_time_once_and_exclude_idle_gaps() {
        let mut activity = Activity::default();
        let now = Instant::now();
        for (time, active) in [(0, 1), (5, 2), (8, 1), (10, 0), (30, 1), (32, 0)] {
            activity.sample(now + Duration::from_micros(time));
            activity.active = active;
        }
        assert_eq!((activity.wall, activity.workers), (12, 15));
    }

    #[test]
    fn retries_reduce_admission_then_probe_recovers_only_with_gain() {
        let mut window = Window::new(4);
        let mut metrics = Metrics::default();
        let start = Instant::now();
        for (second, bytes, limit) in [
            (0, 1, 4),
            (5, 100, 3),
            (10, 100, 3),
            (15, 100, 4),
            (20, 101, 3),
            (30, 200, 4),
            (35, 120, 4),
            (40, 120, 4),
        ] {
            metrics.delivered_bytes += bytes;
            metrics.stream_restarts = if second == 0 { 0 } else { 2 };
            assert_eq!(
                window.update(start + Duration::from_secs(second), &mut metrics, false),
                limit
            );
        }
        assert_eq!((metrics.reductions, metrics.increases), (2, 2));
    }
}

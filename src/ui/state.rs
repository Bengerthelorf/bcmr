use std::time::{Duration, Instant};

pub struct WorkerState {
    pub file_name: String,
    pub file_size: u64,
    pub progress: u64,
    pub active: bool,
    last_bytes: u64,
    pub speed: f64,
    pub skipped: u64,
    pub verifying: bool,
    last_activity: Instant,
}

impl WorkerState {
    pub fn new() -> Self {
        Self {
            file_name: String::new(),
            file_size: 0,
            progress: 0,
            active: false,
            last_bytes: 0,
            speed: 0.0,
            skipped: 0,
            verifying: false,
            last_activity: Instant::now(),
        }
    }

    fn calculate_speed(&mut self, sample: &SpeedSample) {
        let transferred = self.progress.saturating_sub(self.skipped);
        self.speed = sample.apply(
            self.speed,
            transferred.saturating_sub(self.last_bytes),
            &mut self.last_activity,
        );
        self.last_bytes = transferred;
    }
}

pub(super) const STALL: Duration = Duration::from_secs(2);

struct SpeedSample {
    now: Instant,
    elapsed: f64,
    gain: f64,
}

impl SpeedSample {
    fn apply(&self, previous: f64, delta: u64, last_activity: &mut Instant) -> f64 {
        if delta > 0 {
            *last_activity = self.now;
        } else if self.now.saturating_duration_since(*last_activity) >= STALL {
            return 0.0;
        }
        let rate = delta as f64 / (1_048_576.0 * self.elapsed);
        previous + (rate - previous) * self.gain
    }
}

pub struct ProgressData {
    pub total_bytes: u64,
    pub current_bytes: u64,
    pub skipped_bytes: u64,
    pub current_file: String,
    pub current_file_size: u64,
    pub current_file_progress: u64,

    pub start_time: Instant,
    pub last_update: Instant,
    last_transferred: u64,
    sample_weight: f64,
    pub last_speed: f64,
    last_activity: Instant,

    pub operation_type: String,
    pub items_total: Option<usize>,
    pub items_processed: usize,
    pub scanning: bool,
    pub files_found: u64,
    pub files_only: bool,
    pub workers: Vec<WorkerState>,
    pub parallel_total: usize,
    pub verify_mode: bool,
    pub verifying: usize,
    pub reflink_count: u64,
    pub reflink_bytes: u64,
    pub renamed_bytes: u64,
    pub renames: usize,
}

impl ProgressData {
    pub fn new(total_bytes: u64) -> Self {
        let now = Instant::now();
        Self {
            total_bytes,
            current_bytes: 0,
            skipped_bytes: 0,
            current_file: String::new(),
            current_file_size: 0,
            current_file_progress: 0,

            start_time: now,
            last_update: now,
            last_transferred: 0,
            sample_weight: 0.0,
            last_speed: 0.0,
            last_activity: now,

            operation_type: String::new(),
            items_total: None,
            items_processed: 0,
            scanning: false,
            files_found: 0,
            files_only: true,
            workers: Vec::new(),
            parallel_total: 0,
            verify_mode: false,
            verifying: 0,
            reflink_count: 0,
            reflink_bytes: 0,
            renamed_bytes: 0,
            renames: 0,
        }
    }

    pub fn init_workers(&mut self, count: usize) {
        self.parallel_total = count;
        self.workers = (0..count).map(|_| WorkerState::new()).collect();
    }

    pub fn active_worker_count(&self) -> usize {
        self.workers.iter().filter(|w| w.active).count()
    }

    pub fn start_worker(&mut self, name: &str, size: u64) -> usize {
        let slot = self
            .workers
            .iter()
            .position(|worker| !worker.active)
            .unwrap_or_else(|| {
                self.workers.push(WorkerState::new());
                self.workers.len() - 1
            });
        self.parallel_total = self.workers.len();
        self.update_worker(slot, name, size, 0);
        slot
    }

    pub fn update_worker(&mut self, slot: usize, file_name: &str, file_size: u64, progress: u64) {
        let Some(w) = self.workers.get_mut(slot) else {
            return;
        };
        if !w.active || w.file_name != file_name || progress < w.progress {
            w.last_bytes = 0;
            w.last_activity = Instant::now();
            w.skipped = 0;
            w.verifying = false;
            w.speed = 0.0;
        }
        if w.file_name != file_name {
            file_name.clone_into(&mut w.file_name);
        }
        w.file_size = file_size;
        w.progress = progress.min(file_size);
        w.active = true;
    }

    pub fn advance_worker(&mut self, slot: usize, delta: u64, skipped: bool) {
        self.current_bytes = self.current_bytes.saturating_add(delta);
        if skipped {
            self.skipped_bytes = self.skipped_bytes.saturating_add(delta);
        }
        if let Some(worker) = self.workers.get_mut(slot).filter(|worker| worker.active) {
            worker.progress = worker.progress.saturating_add(delta).min(worker.file_size);
            if skipped {
                worker.skipped = worker.skipped.saturating_add(delta).min(worker.progress);
            }
            let name = worker.file_name.rsplit('/').next().unwrap_or_default();
            if self.current_file != name {
                name.clone_into(&mut self.current_file);
            }
            self.current_file_size = worker.file_size;
            self.current_file_progress = worker.progress;
        }
    }

    pub fn verify_download(&mut self, slot: usize, name: &str, size: u64) {
        self.update_worker(slot, name, size, size);
        if let Some(worker) = self.workers.get_mut(slot) {
            worker.last_bytes = size;
            worker.speed = 0.0;
            worker.verifying = true;
            self.set_file(name.rsplit('/').next().unwrap_or(name), size, size);
        }
    }

    pub fn is_verifying(&self) -> bool {
        self.verifying > 0
            || self
                .workers
                .iter()
                .any(|worker| worker.active && worker.verifying)
    }

    pub fn finish_worker(&mut self, slot: usize) {
        let Some(w) = self.workers.get_mut(slot) else {
            return;
        };
        w.active = false;
        w.file_name.clear();
        w.progress = 0;
        w.file_size = 0;
        w.speed = 0.0;
        w.last_bytes = 0;
    }

    pub fn calculate_speed(&mut self) -> f64 {
        self.sample_speed(Instant::now())
    }

    fn sample_speed(&mut self, now: Instant) -> f64 {
        let elapsed = now
            .saturating_duration_since(self.last_update)
            .as_secs_f64();
        if elapsed < 0.05 {
            return self.last_speed;
        }
        let transferred = self.transferred();
        let delta = transferred.saturating_sub(self.last_transferred);
        if now.saturating_duration_since(self.last_activity) >= STALL {
            self.sample_weight = 0.0;
        }
        let decay = (-elapsed / 0.8).exp();
        self.sample_weight = self.sample_weight * decay + (1.0 - decay);
        let sample = SpeedSample {
            now,
            elapsed,
            gain: (1.0 - decay) / self.sample_weight,
        };
        self.last_speed = sample.apply(self.last_speed, delta, &mut self.last_activity);
        for worker in self.workers.iter_mut().filter(|worker| worker.active) {
            worker.calculate_speed(&sample);
        }
        if self.last_speed == 0.0 {
            self.sample_weight = 0.0;
        }
        self.last_update = now;
        self.last_transferred = transferred;
        self.last_speed
    }

    pub fn set_file(&mut self, name: &str, size: u64, progress: u64) {
        if self.current_file != name {
            name.clone_into(&mut self.current_file);
        }
        self.current_file_size = size;
        self.current_file_progress = progress.min(size);
    }

    pub fn inc_skipped(&mut self, delta: u64) {
        self.current_bytes = self.current_bytes.saturating_add(delta);
        self.skipped_bytes = self.skipped_bytes.saturating_add(delta);
        self.current_file_progress = self
            .current_file_progress
            .saturating_add(delta)
            .min(self.current_file_size);
    }

    pub fn transferred(&self) -> u64 {
        if self.operation_type == "Removing" {
            return 0;
        }
        self.current_bytes
            .saturating_sub(self.skipped_bytes)
            .saturating_sub(self.reflink_bytes)
            .saturating_sub(self.renamed_bytes)
    }

    pub fn label(&self) -> &str {
        if self.operation_type.is_empty() {
            "Preparing"
        } else {
            &self.operation_type
        }
    }

    pub fn finalizing(&self) -> bool {
        !self.scanning
            && self.total_bytes > 0
            && self.current_bytes >= self.total_bytes
            && self.operation_type != "Removing"
    }

    pub fn percent(&self) -> f64 {
        if self.scanning {
            return 0.0;
        }
        if self.total_bytes > 0 && self.operation_type != "Removing" {
            return (self.current_bytes as f64 / self.total_bytes as f64 * 100.0).min(100.0);
        }
        match self.items_total {
            Some(0) => 100.0,
            Some(total) => (self.items_processed as f64 / total as f64 * 100.0).min(100.0),
            None => 0.0,
        }
    }

    pub fn estimate_eta(&self) -> Option<Duration> {
        if self.scanning || self.finalizing() {
            return None;
        }
        if self.operation_type == "Removing" || self.total_bytes == 0 && self.items_total.is_some()
        {
            let total = self.items_total?;
            if self.items_processed >= total {
                return Some(Duration::ZERO);
            }
            if self.items_processed == 0 {
                return None;
            }
            let seconds = (total - self.items_processed) as f64 * self.elapsed().as_secs_f64()
                / self.items_processed as f64;
            return Some(Duration::from_secs(seconds.ceil() as u64));
        }
        if self.total_bytes == 0 || self.current_bytes >= self.total_bytes {
            return Some(Duration::from_secs(0));
        }
        if self.last_speed <= 0.0 {
            return None;
        }
        let remaining_bytes = self.total_bytes.saturating_sub(self.current_bytes) as f64;
        let bytes_per_sec = self.last_speed * 1024.0 * 1024.0;
        if bytes_per_sec <= 0.0 {
            return None;
        }
        let secs = (remaining_bytes / bytes_per_sec).ceil() as u64;
        Some(Duration::from_secs(secs))
    }

    pub fn elapsed(&self) -> Duration {
        self.start_time.elapsed()
    }

    pub fn average_bytes_per_sec(&self) -> Option<f64> {
        let secs = self.elapsed().as_secs_f64();
        if secs <= 0.0 {
            return None;
        }
        Some(self.transferred() as f64 / secs)
    }

    pub fn stopped_summary_line(&self) -> String {
        self.summary(false)
    }

    pub fn done_summary_line(&self) -> String {
        self.summary(true)
    }

    fn summary(&self, success: bool) -> String {
        use crate::ui::utils::{format_bytes, format_elapsed};
        let outcome = if success { "Done" } else { "Stopped" };
        let mut parts = vec![format!(
            "{outcome}: {} in {}",
            format_bytes(self.current_bytes as f64),
            format_elapsed(self.elapsed())
        )];
        if let Some(total) = self.items_total {
            let noun = if total == 1 { "item" } else { "items" };
            if total == self.items_processed {
                parts.push(format!("{total} {noun}"));
            } else {
                parts.push(format!("{}/{total} {noun}", self.items_processed));
            }
        }
        if self.transferred() != 0 {
            let avg = self.average_bytes_per_sec().unwrap_or_default();
            parts.push(format!("avg {}/s", format_bytes(avg)));
        }
        if self.skipped_bytes > 0 {
            parts.push(format!(
                "skipped {}",
                format_bytes(self.skipped_bytes as f64)
            ));
        }
        if self.reflink_count > 0 {
            parts.push(format!("reflinked {}", self.reflink_count));
        }
        if self.renames > 0 {
            parts.push(format!(
                "renamed {}",
                format_bytes(self.renamed_bytes as f64)
            ));
        }
        if success && self.verify_mode && self.items_total != Some(0) {
            parts.push("verified".to_string());
        }
        parts.join(" | ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_progress_data_new() {
        let pd = ProgressData::new(1000);
        assert_eq!(pd.total_bytes, 1000);
        assert_eq!(pd.current_bytes, 0);
        assert_eq!(pd.skipped_bytes, 0);
    }

    #[test]
    fn test_inc_skipped() {
        let mut pd = ProgressData::new(1000);
        pd.inc_skipped(100);
        assert_eq!(pd.current_bytes, 100);
        assert_eq!(pd.skipped_bytes, 100);
        pd.inc_skipped(200);
        assert_eq!(pd.current_bytes, 300);
        assert_eq!(pd.skipped_bytes, 300);
    }

    #[test]
    fn test_estimate_eta_complete() {
        let pd = ProgressData::new(0);
        assert_eq!(pd.estimate_eta(), Some(Duration::from_secs(0)));
    }

    #[test]
    fn test_estimate_eta_no_speed() {
        let pd = ProgressData::new(1000);
        assert_eq!(pd.estimate_eta(), None);
    }

    #[test]
    fn test_estimate_eta_with_speed() {
        let mut pd = ProgressData::new(1024 * 1024 * 100);
        pd.current_bytes = 1024 * 1024 * 50;
        pd.last_speed = 10.0;
        let eta = pd.estimate_eta().unwrap();
        assert_eq!(eta.as_secs(), 5);
    }

    #[test]
    fn test_init_workers() {
        let mut pd = ProgressData::new(1000);
        pd.init_workers(4);
        assert_eq!(pd.workers.len(), 4);
        assert_eq!(pd.parallel_total, 4);
        assert_eq!(pd.active_worker_count(), 0);
    }

    #[test]
    fn test_update_and_finish_worker() {
        let mut pd = ProgressData::new(1000);
        pd.init_workers(2);

        pd.update_worker(0, "file.txt", 500, 100);
        assert_eq!(pd.active_worker_count(), 1);
        assert_eq!(pd.workers[0].file_name, "file.txt");
        assert_eq!(pd.workers[0].progress, 100);

        pd.finish_worker(0);
        assert_eq!(pd.active_worker_count(), 0);
        assert!(pd.workers[0].file_name.is_empty());
    }

    #[test]
    fn worker_rates_share_a_clock_and_exclude_skips() {
        let mut data = ProgressData::new(100 * 1_048_576);
        let start = data.start_time;
        data.init_workers(2);
        data.update_worker(0, "camera/one.mov", 10 * 1_048_576, 0);
        data.update_worker(1, "camera/two.mov", 10 * 1_048_576, 0);
        data.advance_worker(0, 1_048_576, false);
        data.advance_worker(1, 1_048_576, true);
        assert_eq!(data.sample_speed(start + Duration::from_secs(1)), 1.0);
        assert_eq!(data.workers[0].speed, 1.0);
        assert_eq!(data.workers[1].speed, 0.0);
        data.advance_worker(1, 1_048_576, false);
        data.sample_speed(start + Duration::from_millis(1200));
        let total: f64 = data.workers.iter().map(|worker| worker.speed).sum();
        assert!((data.last_speed - total).abs() < 0.0001);
        assert_eq!(data.current_file, "two.mov");
        assert_eq!(data.current_file_progress, 2 * 1_048_576);
        assert_eq!(data.sample_speed(start + Duration::from_secs(4)), 0.0);
        assert_eq!(data.estimate_eta(), None);
        assert!(data.workers.iter().all(|worker| worker.speed == 0.0));
        data.finish_worker(0);
        let reused = data.start_worker("camera/three.mov", 5 * 1_048_576);
        assert_eq!(reused, 0);
        data.advance_worker(reused, 1_048_576, false);
        assert_eq!(data.sample_speed(start + Duration::from_millis(4500)), 2.0);
        assert_eq!(data.workers[reused].speed, 2.0);
    }

    #[test]
    fn test_done_summary_omits_skipped_when_zero() {
        let mut pd = ProgressData::new(1024);
        pd.current_bytes = 1024;
        let line = pd.done_summary_line();
        assert!(line.starts_with("Done:"), "got: {line}");
        assert!(line.contains("avg"), "got: {line}");
        assert!(!line.contains("skipped"), "got: {line}");
    }

    #[test]
    fn test_done_summary_includes_skipped_when_nonzero() {
        let mut pd = ProgressData::new(1024 * 1024 * 100);
        pd.inc_skipped(1024 * 1024 * 30);
        let line = pd.done_summary_line();
        assert!(line.contains("skipped"), "got: {line}");
        assert!(
            line.contains("30"),
            "expected skipped MiB count, got: {line}"
        );
    }

    #[test]
    fn test_done_summary_appends_reflinked_when_count_nonzero() {
        let mut pd = ProgressData::new(1024);
        pd.current_bytes = 1024;
        let plain = pd.done_summary_line();
        assert!(!plain.contains("reflinked"), "got: {plain}");
        pd.reflink_count = 3;
        let with = pd.done_summary_line();
        assert!(with.contains("reflinked 3"), "got: {with}");
    }

    #[test]
    fn test_done_summary_appends_verified_when_set() {
        let mut pd = ProgressData::new(1024);
        pd.current_bytes = 1024;
        let plain = pd.done_summary_line();
        assert!(!plain.contains("verified"), "got: {plain}");
        pd.verify_mode = true;
        let with = pd.done_summary_line();
        assert!(with.contains("verified"), "got: {with}");
    }
}

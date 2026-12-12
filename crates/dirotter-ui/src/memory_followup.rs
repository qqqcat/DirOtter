use super::{format_bytes, translate_ui, Lang, MEMORY_STATUS_REFRESH_MS};
use dirotter_platform::SystemMemoryReleaseReport;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(300);
const CHECKPOINTS: [u64; 3] = [15, 60, 300];
const INTERVAL: Duration = Duration::from_millis(MEMORY_STATUS_REFRESH_MS);

pub(super) struct MemoryFollowup {
    pub report: SystemMemoryReleaseReport,
    started: Instant,
    latest: Option<(Duration, u64)>,
    samples: [Option<(Duration, u64)>; 3],
}

impl MemoryFollowup {
    pub fn new(report: SystemMemoryReleaseReport, started: Instant) -> Self {
        Self {
            report,
            started,
            latest: None,
            samples: [None; 3],
        }
    }

    pub fn sample(&mut self, now: Instant, available: u64) {
        let elapsed = now.saturating_duration_since(self.started);
        // Use the existing refresh cadence. Never present a post-sleep reading as a scheduled sample.
        if elapsed < INTERVAL
            || elapsed > WINDOW + INTERVAL * 2
            || self
                .latest
                .is_some_and(|(previous, _)| previous >= WINDOW || elapsed < previous + INTERVAL)
        {
            return;
        }
        self.latest = Some((elapsed, available));
        for (slot, seconds) in self.samples.iter_mut().zip(CHECKPOINTS) {
            let due = Duration::from_secs(seconds);
            if slot.is_none() && elapsed >= due && elapsed <= due + INTERVAL * 2 {
                *slot = self.latest;
            }
        }
    }

    pub fn checkpoints(&self) -> impl Iterator<Item = (u64, String)> + '_ {
        self.samples.iter().flatten().map(|(elapsed, available)| {
            (
                elapsed.as_secs(),
                signed_change(self.report.before_available_phys_bytes, *available),
            )
        })
    }

    pub fn append_hint(&self, lang: Lang, hint: &mut String) {
        let Some((elapsed, available)) = self.latest else {
            return;
        };
        let net = signed_change(self.report.before_available_phys_bytes, available);
        // A drop in available RAM corresponds to a rise in system-wide usage.
        let usage = signed_change(available, self.report.after_available_phys_bytes);
        hint.push_str(&format!(
            "\n{} s · {} {}\n{} {}",
            elapsed.as_secs(),
            translate_ui(lang, "可用内存较释放前", "Available RAM vs. before release"),
            net,
            translate_ui(
                lang,
                "释放后系统内存用量变化",
                "Change in system RAM use since release"
            ),
            usage,
        ));
    }
}

pub(super) fn signed_change(before: u64, after: u64) -> String {
    let sign = match after.cmp(&before) {
        std::cmp::Ordering::Less => "−",
        std::cmp::Ordering::Greater => "+",
        std::cmp::Ordering::Equal => "",
    };
    format!("{sign}{}", format_bytes(before.abs_diff(after)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn followup(now: Instant) -> MemoryFollowup {
        MemoryFollowup::new(
            SystemMemoryReleaseReport {
                before_working_set_bytes: None,
                after_working_set_bytes: None,
                before_available_phys_bytes: 2048,
                after_available_phys_bytes: 4096,
                before_memory_load_percent: 75,
                after_memory_load_percent: 50,
                trimmed_current_process: true,
                trimmed_process_count: 1,
                scanned_process_count: 2,
                trimmed_system_file_cache: false,
            },
            now,
        )
    }

    #[test]
    fn followup_distinguishes_rebound_from_net_gain_and_freezes_final_sample() {
        let start = Instant::now();
        let mut release = followup(start);
        release.sample(start, 12);
        assert!(release.latest.is_none());
        release.sample(start + INTERVAL, 3072);
        let mut hint = String::new();
        release.append_hint(Lang::Zh, &mut hint);
        assert!(hint.contains("可用内存较释放前 +1.0 KB"));
        assert!(hint.contains("释放后系统内存用量变化 +1.0 KB"));
        release.sample(start + WINDOW, 5120);
        release.sample(start + WINDOW + INTERVAL, 0);
        hint.clear();
        release.append_hint(Lang::En, &mut hint);
        assert!(hint.contains("300 s · Available RAM vs. before release +3.0 KB"));
        assert!(hint.contains("Change in system RAM use since release −1.0 KB"));
        let mut fresh = followup(start);
        fresh.sample(start + WINDOW * 2, 0);
        assert!(fresh.latest.is_none());
    }

    #[test]
    fn checkpoints_keep_the_first_on_time_sample_and_skip_missed_intervals() {
        let start = Instant::now();
        let mut release = followup(start);
        for (s, n) in [(16, 4096), (18, 0), (75, 3000), (301, 1024), (320, 0)] {
            release.sample(start + Duration::from_secs(s), n);
        }
        assert_eq!(
            release.checkpoints().collect::<Vec<_>>(),
            [(16, "+2.0 KB".to_owned()), (301, "−1.0 KB".to_owned())]
        );
    }

    #[test]
    fn memory_followup_translates_final_hint_in_every_locale() {
        let start = Instant::now();
        let mut release = followup(start);
        release.sample(start + WINDOW, 1024);
        for &lang in crate::supported_languages() {
            let mut hint = String::new();
            release.append_hint(lang, &mut hint);
            assert!(hint.contains("−1.0 KB") && hint.contains("+3.0 KB"));
            if lang != Lang::En {
                assert!(
                    !hint.contains("Available RAM vs. before release"),
                    "{lang:?}"
                );
                assert!(
                    !hint.contains("Change in system RAM use since release"),
                    "{lang:?}"
                );
            }
        }
    }
}

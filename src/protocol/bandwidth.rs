//! Conservative quality selection from completed RFB update observations.
//!
//! `elapsed` covers receiving and decoding a payload, not server idle time or
//! waiting for a UI credit. It is a responsiveness signal, not a measurement of
//! link capacity. Only substantial Tight updates provide evidence that changing
//! the JPEG hint might help; small damage, CopyRect, and fallback encodings do
//! not. Settings remain hints which the server is free to ignore.
use std::{
    fmt,
    str::FromStr,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QualityMode {
    #[default]
    Auto,
    High,
    Balanced,
    Low,
    Lossless,
}

impl QualityMode {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::High,
        Self::Balanced,
        Self::Low,
        Self::Lossless,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::High => "High",
            Self::Balanced => "Balanced",
            Self::Low => "Low bandwidth",
            Self::Lossless => "Lossless",
        }
    }
}

impl fmt::Display for QualityMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::High => "high",
            Self::Balanced => "balanced",
            Self::Low => "low",
            Self::Lossless => "lossless",
        })
    }
}

impl FromStr for QualityMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "high" => Ok(Self::High),
            "balanced" => Ok(Self::Balanced),
            "low" => Ok(Self::Low),
            "lossless" => Ok(Self::Lossless),
            _ => Err("expected auto, high, balanced, low, or lossless".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QualitySettings {
    /// Tight's coarse JPEG hint (0..=9), or no JPEG permission for lossless.
    pub jpeg_quality: Option<u8>,
    pub compression: u8,
}

const JPEG_QUALITIES: [u8; 3] = [2, 6, 8];
const MIN_SAMPLE_BYTES: u64 = 16 * 1024;
const MIN_COMPRESSED_SAMPLE_BYTES: u64 = 1024;
const MIN_SAMPLE_PIXELS: u64 = 64 * 1024;
const SLOW_UPDATE: Duration = Duration::from_millis(150);
const FAST_UPDATE: Duration = Duration::from_millis(50);
const DOWNGRADE_INTERVAL: Duration = Duration::from_secs(1);
const UPGRADE_INTERVAL: Duration = Duration::from_secs(3);
const IDLE_RESET: Duration = Duration::from_secs(2);

/// Bounded per-connection state. Two slow samples can lower quality after a
/// one-second cooldown; recovery requires eight fast samples and three seconds.
/// The broad neutral band and slower recovery avoid oscillation near a cutoff.
pub struct BandwidthController {
    mode: QualityMode,
    level: usize,
    slow_samples: u8,
    fast_samples: u8,
    last_change: Option<Instant>,
    last_sample: Option<Instant>,
}

impl BandwidthController {
    pub fn new(mode: QualityMode) -> Self {
        let mut controller = Self {
            mode: QualityMode::Auto,
            level: 1,
            slow_samples: 0,
            fast_samples: 0,
            last_change: None,
            last_sample: None,
        };
        controller.set_mode(mode);
        controller
    }

    pub fn mode(&self) -> QualityMode {
        self.mode
    }

    pub fn settings(&self) -> QualitySettings {
        QualitySettings {
            jpeg_quality: (self.mode != QualityMode::Lossless)
                .then_some(JPEG_QUALITIES[self.level]),
            // Keep server zlib effort modest and stable while varying JPEG.
            compression: 2,
        }
    }

    /// Reset adaptation, starting Auto at Balanced. Returns whether wire
    /// settings changed, independently of whether the displayed mode changed.
    pub fn set_mode(&mut self, mode: QualityMode) -> bool {
        let before = self.settings();
        self.mode = mode;
        self.level = match mode {
            QualityMode::Low => 0,
            QualityMode::High => 2,
            _ => 1,
        };
        self.clear_streaks();
        self.last_change = None;
        self.last_sample = None;
        self.settings() != before
    }

    pub fn observe(
        &mut self,
        bytes: u64,
        tight_pixels: u64,
        elapsed: Duration,
        uses_tight: bool,
        now: Instant,
    ) -> bool {
        if self.mode != QualityMode::Auto {
            return false;
        }
        // Quality reduction can itself shrink a substantial frame below the
        // ordinary byte floor. Retain that frame as recovery evidence without
        // treating a cheap Fill or tiny changed region as a fast-link probe.
        let substantial = bytes >= MIN_SAMPLE_BYTES
            || (bytes >= MIN_COMPRESSED_SAMPLE_BYTES && tight_pixels >= MIN_SAMPLE_PIXELS);
        if !uses_tight || elapsed.is_zero() {
            self.clear_streaks();
            self.last_sample = None;
            return false;
        }
        if !substantial {
            // Small Tight damage is neutral. Keep the last qualifying time,
            // so a stream of tiny updates cannot keep stale evidence alive.
            return false;
        }
        if let Some(previous) = self.last_sample {
            let Some(gap) = now.checked_duration_since(previous) else {
                self.clear_streaks();
                return false;
            };
            // A genuinely slow transfer is not idle time. Subtract the current
            // payload span before deciding whether earlier evidence is stale.
            if gap.saturating_sub(elapsed) > IDLE_RESET {
                self.clear_streaks();
            }
        }
        self.last_sample = Some(now);
        let since_change = now.saturating_duration_since(*self.last_change.get_or_insert(now));

        if elapsed > SLOW_UPDATE {
            self.fast_samples = 0;
            self.slow_samples = self.slow_samples.saturating_add(1).min(2);
            if self.slow_samples == 2 && since_change >= DOWNGRADE_INTERVAL && self.level > 0 {
                self.level -= 1;
            } else {
                return false;
            }
        } else if elapsed < FAST_UPDATE {
            self.slow_samples = 0;
            self.fast_samples = self.fast_samples.saturating_add(1).min(8);
            if self.fast_samples == 8 && since_change >= UPGRADE_INTERVAL && self.level < 2 {
                self.level += 1;
            } else {
                return false;
            }
        } else {
            self.clear_streaks();
            return false;
        }

        self.last_change = Some(now);
        self.clear_streaks();
        true
    }

    fn clear_streaks(&mut self) {
        self.slow_samples = 0;
        self.fast_samples = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: u64 = 64 * 1024;

    fn sample(
        controller: &mut BandwidthController,
        start: Instant,
        at_ms: u64,
        cost_ms: u64,
    ) -> bool {
        controller.observe(
            PAYLOAD,
            0,
            Duration::from_millis(cost_ms),
            true,
            start + Duration::from_millis(at_ms),
        )
    }

    #[test]
    fn modes_round_trip_and_select_explicit_wire_settings() {
        for (mode, quality) in [
            (QualityMode::Auto, Some(6)),
            (QualityMode::High, Some(8)),
            (QualityMode::Balanced, Some(6)),
            (QualityMode::Low, Some(2)),
            (QualityMode::Lossless, None),
        ] {
            assert_eq!(mode.to_string().parse::<QualityMode>().unwrap(), mode);
            let controller = BandwidthController::new(mode);
            assert_eq!(controller.mode(), mode);
            assert_eq!(controller.settings().jpeg_quality, quality);
            assert_eq!(controller.settings().compression, 2);
        }
        assert_eq!(QualityMode::default(), QualityMode::Auto);
        assert!("unknown".parse::<QualityMode>().is_err());
    }

    #[test]
    fn sustained_slow_updates_downgrade_after_cooldown() {
        let start = Instant::now();
        let mut controller = BandwidthController::new(QualityMode::Auto);
        assert!(!sample(&mut controller, start, 0, 200));
        assert!(!sample(&mut controller, start, 200, 200));
        assert!(!sample(&mut controller, start, 999, 200));
        assert!(sample(&mut controller, start, 1000, 200));
        assert_eq!(controller.settings().jpeg_quality, Some(2));
        for at_ms in (1200..10_000).step_by(200) {
            assert!(!sample(&mut controller, start, at_ms, 200));
        }
        assert_eq!(controller.settings().jpeg_quality, Some(2));
    }

    #[test]
    fn recovery_requires_sustained_fast_evidence_and_slower_cooldown() {
        let start = Instant::now();
        let mut controller = BandwidthController::new(QualityMode::Auto);
        sample(&mut controller, start, 0, 200);
        assert!(sample(&mut controller, start, 1000, 200));
        for at_ms in (1100..=1800).step_by(100) {
            assert!(!sample(&mut controller, start, at_ms, 20));
        }
        assert!(!sample(&mut controller, start, 3000, 20));
        assert!(!sample(&mut controller, start, 3999, 20));
        assert!(sample(&mut controller, start, 4000, 20));
        assert_eq!(controller.settings().jpeg_quality, Some(6));
        for at_ms in (4100..7000).step_by(100) {
            assert!(!sample(&mut controller, start, at_ms, 20));
        }
        assert!(sample(&mut controller, start, 7000, 20));
        assert_eq!(controller.settings().jpeg_quality, Some(8));
        for at_ms in (7100..15_000).step_by(100) {
            assert!(!sample(&mut controller, start, at_ms, 20));
        }
    }

    #[test]
    fn alternating_or_neutral_samples_do_not_oscillate() {
        let start = Instant::now();
        let mut controller = BandwidthController::new(QualityMode::Auto);
        for (index, cost_ms) in [200, 20, 200, 100, 200, 150, 200, 50]
            .into_iter()
            .cycle()
            .take(80)
            .enumerate()
        {
            assert!(!sample(&mut controller, start, index as u64 * 200, cost_ms));
        }
        assert_eq!(controller.settings().jpeg_quality, Some(6));
    }

    #[test]
    fn small_fallback_and_zero_duration_samples_cannot_drive_adaptation() {
        let start = Instant::now();
        for (bytes, elapsed, uses_tight) in [
            (0, Duration::from_secs(30), true),
            (16 * 1024 - 1, Duration::from_secs(30), true),
            (PAYLOAD, Duration::from_secs(30), false),
            (PAYLOAD, Duration::ZERO, true),
        ] {
            let mut controller = BandwidthController::new(QualityMode::Auto);
            sample(&mut controller, start, 0, 200);
            for index in 1..20 {
                assert!(!controller.observe(
                    bytes,
                    0,
                    elapsed,
                    uses_tight,
                    start + Duration::from_secs(index)
                ));
            }
            // The old slow sample cannot combine with this new one.
            assert!(!sample(&mut controller, start, 20_000, 200));
            assert_eq!(controller.settings().jpeg_quality, Some(6));
        }
    }

    #[test]
    fn compressed_large_updates_recover_after_quality_reduces_their_wire_size() {
        let start = Instant::now();
        let mut controller = BandwidthController::new(QualityMode::Auto);
        assert!(!controller.observe(31_081, 512 * 288, Duration::from_millis(200), true, start));
        assert!(controller.observe(
            31_081,
            512 * 288,
            Duration::from_millis(200),
            true,
            start + Duration::from_secs(1)
        ));
        assert_eq!(controller.settings().jpeg_quality, Some(2));

        // These same-sized images became smaller than 16 KiB at low quality.
        // They must still provide fast observations when the link recovers.
        for (index, at_ms) in [1200, 1600, 2000, 2400, 2800, 3200, 3600, 4000]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                controller.observe(
                    11_782,
                    512 * 288,
                    Duration::from_millis(20),
                    true,
                    start + Duration::from_millis(at_ms)
                ),
                index == 7
            );
        }
        assert_eq!(controller.settings().jpeg_quality, Some(6));
    }

    #[test]
    fn compact_samples_require_both_substantial_pixels_and_payload() {
        let start = Instant::now();
        for (bytes, pixels, uses_tight) in [
            (4, 1920 * 1080, true), // Tight Fill of an entire desktop.
            (1023, 64 * 1024, true),
            (1024, 64 * 1024 - 1, true),
            (11_782, 32 * 32, true),    // Small damaged region.
            (11_782, 512 * 288, false), // CopyRect or fallback.
        ] {
            let mut controller = BandwidthController::new(QualityMode::Auto);
            sample(&mut controller, start, 0, 200);
            assert!(sample(&mut controller, start, 1000, 200));
            for index in 0..20 {
                assert!(!controller.observe(
                    bytes,
                    pixels,
                    Duration::from_millis(20),
                    uses_tight,
                    start + Duration::from_millis(1500 + index * 500)
                ));
            }
            assert_eq!(controller.settings().jpeg_quality, Some(2));
        }

        // Both minimums are inclusive.
        let mut controller = BandwidthController::new(QualityMode::Auto);
        for index in 0..8 {
            assert_eq!(
                controller.observe(
                    1024,
                    64 * 1024,
                    Duration::from_millis(20),
                    true,
                    start + Duration::from_millis(index * 500)
                ),
                index == 7
            );
        }
        assert_eq!(controller.settings().jpeg_quality, Some(8));
    }

    #[test]
    fn small_tight_updates_are_neutral_without_refreshing_the_evidence_age() {
        let start = Instant::now();
        let tiny = |controller: &mut BandwidthController, at_ms| {
            assert!(!controller.observe(
                480,
                640 * 12,
                Duration::from_millis(8),
                true,
                start + Duration::from_millis(at_ms)
            ));
        };

        let mut controller = BandwidthController::new(QualityMode::Auto);
        assert!(!sample(&mut controller, start, 0, 190));
        tiny(&mut controller, 220);
        tiny(&mut controller, 780);
        assert!(sample(&mut controller, start, 1100, 190));
        assert_eq!(controller.settings().jpeg_quality, Some(2));

        // A steady trickle of tiny updates must not keep old pressure alive.
        let mut controller = BandwidthController::new(QualityMode::Auto);
        assert!(!sample(&mut controller, start, 0, 190));
        for at_ms in (100..=2600).step_by(100) {
            tiny(&mut controller, at_ms);
        }
        assert!(!sample(&mut controller, start, 3000, 190));
        assert_eq!(controller.settings().jpeg_quality, Some(6));
        tiny(&mut controller, 3060);
        assert!(sample(&mut controller, start, 3250, 190));
        assert_eq!(controller.settings().jpeg_quality, Some(2));
    }

    #[test]
    fn idle_time_discards_stale_evidence_without_counting_as_transfer_time() {
        let start = Instant::now();
        let mut controller = BandwidthController::new(QualityMode::Auto);
        sample(&mut controller, start, 0, 200);
        assert!(!sample(&mut controller, start, 10_000, 200));
        assert!(sample(&mut controller, start, 10_200, 200));

        let mut controller = BandwidthController::new(QualityMode::Auto);
        for at_ms in (0..700).step_by(100) {
            assert!(!sample(&mut controller, start, at_ms, 20));
        }
        assert!(!sample(&mut controller, start, 10_000, 20));
        assert_eq!(controller.settings().jpeg_quality, Some(6));
    }

    #[test]
    fn very_slow_transfers_are_not_mistaken_for_idle_gaps() {
        let start = Instant::now();
        let mut controller = BandwidthController::new(QualityMode::Auto);
        assert!(!sample(&mut controller, start, 0, 5000));
        assert!(sample(&mut controller, start, 5000, 5000));
        assert_eq!(controller.settings().jpeg_quality, Some(2));
    }

    #[test]
    fn fixed_modes_and_new_sessions_do_not_inherit_adaptive_history() {
        let start = Instant::now();
        let mut controller = BandwidthController::new(QualityMode::Auto);
        sample(&mut controller, start, 0, 200);
        assert!(sample(&mut controller, start, 1000, 200));
        assert!(!controller.set_mode(QualityMode::Low));
        assert_eq!(controller.mode(), QualityMode::Low);
        for mode in [
            QualityMode::High,
            QualityMode::Balanced,
            QualityMode::Low,
            QualityMode::Lossless,
        ] {
            controller.set_mode(mode);
            let settings = controller.settings();
            for index in 0..40 {
                assert!(!sample(
                    &mut controller,
                    start,
                    index * 1000,
                    if index < 20 { 200 } else { 20 }
                ));
            }
            assert_eq!(controller.settings(), settings);
        }
        assert!(controller.set_mode(QualityMode::Auto));
        assert_eq!(controller.settings().jpeg_quality, Some(6));
        assert!(!sample(&mut controller, start, 40_000, 200));
        assert!(!sample(&mut controller, start, 40_200, 200));
        assert_eq!(
            BandwidthController::new(QualityMode::Auto).settings(),
            controller.settings()
        );
    }
}

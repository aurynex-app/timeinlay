//! 照合済みの入力時刻の差から、新しい操作と計測の中断を判定する。

use std::time::Instant;

use crate::tracking::MAX_OBSERVATION_GAP_MS;

/// 無操作時間を設定していない場合の秒数。
pub const DEFAULT_IDLE_THRESHOLD_SECONDS: u32 = 5;

/// 32ビットの入力tickで扱える正方向の差を超えない最大秒数。
pub const MAX_IDLE_THRESHOLD_SECONDS: u32 = (i32::MAX as u32) / 1_000;

/// 同じ対象と照合したUTCミリ秒、最後の入力tick、取得時と照合時の入力経過を持つ。
#[derive(Clone, Copy)]
pub struct InputSample {
    pub at_utc_ms: i64,
    pub tick: u32,
    /// OSから最終入力を取得した時点の経過ミリ秒。
    pub sampled_age_ms: u32,
    /// 対象と入力を照合した時点まで進めた経過ミリ秒。
    pub age_ms: u32,
}

/// OSで入力経過を取得してから照合が済むまでの時間だけを加え、逆行や桁あふれを拒否する。
pub fn input_age_at_confirmation(
    age_ms: u32,
    sampled_at: Instant,
    confirmed_at: Instant,
) -> Option<u32> {
    let elapsed = confirmed_at.checked_duration_since(sampled_at)?;
    age_ms.checked_add(u32::try_from(elapsed.as_millis()).ok()?)
}

/// 現在の観測を渡す前の区間の中断と、観測・操作を渡してよいかを表す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputDecision {
    pub reset: bool,
    /// 同じ対象を確認し続けた場合に使える、無操作閾値に達したUTCミリ秒。
    pub idle_cutoff_utc_ms: Option<i64>,
    /// 取得後に閾値を越えた可能性がある場合の、途中保存を進めてよい上限時刻。
    pub checkpoint_limit_utc_ms: Option<i64>,
    pub observe: bool,
    pub fresh: bool,
    pub idle: bool,
}

/// 比較対象と、無操作または入力時刻の逆行で休止しているかを保持する。
#[derive(Clone, Copy)]
struct PreviousSample {
    sample: InputSample,
    sampled_at_utc_ms: i64,
    paused: bool,
}

/// 同じ前面と対象で続けて確認できた入力だけを比較する。
#[derive(Clone, Copy)]
pub struct InputGate {
    idle_threshold_ms: u32,
    previous: Option<PreviousSample>,
}

impl Default for InputGate {
    /// 無操作時間の初期値を使い、最初の入力確認を待つ。
    fn default() -> Self {
        Self {
            idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_SECONDS * 1_000,
            previous: None,
        }
    }
}

impl InputGate {
    /// 保存済みの無操作秒数を、入力tickと比較できる範囲でミリ秒へ変換する。
    pub fn with_idle_threshold_seconds(seconds: u32) -> Option<Self> {
        (1..=MAX_IDLE_THRESHOLD_SECONDS)
            .contains(&seconds)
            .then(|| Self {
                idle_threshold_ms: seconds * 1_000,
                previous: None,
            })
    }

    /// 確認した時刻と入力を比較し、空白の補完や古い操作による開始を防ぐ。
    pub fn confirm(&mut self, sample: InputSample) -> InputDecision {
        self.confirm_with_activity(sample, false)
    }

    /// 同じ前面で処理の継続を確認できる間だけ無操作による終了を保留する。
    /// 処理中でも新規開始や中断後の再開には実際の入力を必要とする。
    pub fn confirm_with_activity(&mut self, sample: InputSample, ongoing: bool) -> InputDecision {
        let Some(sampled_at_utc_ms) = sample
            .age_ms
            .checked_sub(sample.sampled_age_ms)
            .and_then(|elapsed_ms| sample.at_utc_ms.checked_sub(i64::from(elapsed_ms)))
        else {
            self.reset();
            return InputDecision {
                reset: true,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms: None,
                observe: false,
                fresh: false,
                idle: false,
            };
        };
        let idle = !ongoing && sample.sampled_age_ms >= self.idle_threshold_ms;
        let threshold_at_utc_ms = sample
            .age_ms
            .checked_sub(self.idle_threshold_ms)
            .filter(|_| !ongoing)
            .and_then(|excess_ms| sample.at_utc_ms.checked_sub(i64::from(excess_ms)));
        let checkpoint_limit_utc_ms = if idle { None } else { threshold_at_utc_ms };
        let current = PreviousSample {
            sample,
            sampled_at_utc_ms,
            paused: idle,
        };
        let Some(previous) = self.previous else {
            self.previous = Some(current);
            return InputDecision {
                reset: false,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms,
                observe: true,
                fresh: false,
                idle,
            };
        };

        let input_delta_ms = sample.tick.wrapping_sub(previous.sample.tick);
        if input_delta_ms > i32::MAX as u32 {
            // 逆行した値を基準にすると、元の値へ戻っただけで新しい操作になる。
            self.previous = Some(PreviousSample {
                paused: true,
                ..previous
            });
            return InputDecision {
                reset: !previous.paused,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms: None,
                observe: false,
                fresh: false,
                idle: false,
            };
        }

        self.previous = Some(current);
        let elapsed_ms = sample.at_utc_ms.saturating_sub(previous.sample.at_utc_ms);
        if !(0..=MAX_OBSERVATION_GAP_MS).contains(&elapsed_ms) {
            return InputDecision {
                reset: true,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms,
                observe: true,
                fresh: false,
                idle,
            };
        }

        // 二つの最終入力の間に別の操作があり得るため、実際に取得した経過でだけ無操作を確定する。
        let reset = !previous.paused && idle;
        let idle_cutoff_utc_ms = threshold_at_utc_ms
            .filter(|end| reset && (previous.sampled_at_utc_ms..=sampled_at_utc_ms).contains(end));
        InputDecision {
            reset,
            idle_cutoff_utc_ms,
            checkpoint_limit_utc_ms,
            observe: !idle,
            fresh: sample.age_ms < self.idle_threshold_ms
                && input_delta_ms > 0
                && i64::from(sample.age_ms) < elapsed_ms,
            idle,
        }
    }

    /// 前面・対象が変わった場合や照合が途切れた場合に、以前の入力確認を破棄する。
    pub fn reset(&mut self) {
        self.previous = None;
    }
}

#[cfg(test)]
mod tests {
    //! 確認間隔の境界と、次の確認後の入力でだけ再開できることを検証する。

    use super::*;

    /// 照合前の経過だけを入力経過に加え、逆行と桁あふれは標本として扱わない。
    #[test]
    fn advances_input_age_only_from_the_acquisition_instant() {
        let sampled = Instant::now();
        let confirmed = sampled + std::time::Duration::from_millis(73);
        assert_eq!(input_age_at_confirmation(22, sampled, confirmed), Some(95));
        assert_eq!(input_age_at_confirmation(22, confirmed, sampled), None);
        assert_eq!(
            input_age_at_confirmation(u32::MAX, sampled, confirmed),
            None
        );
    }

    /// 確認が途切れた場合は新しい基準を置き、そこから後の入力だけを採用する。
    #[test]
    fn requires_new_input_after_an_observation_gap() {
        let mut gate = InputGate::default();
        let baseline = gate.confirm(InputSample {
            at_utc_ms: 1_000,
            tick: 100,
            sampled_age_ms: 0,
            age_ms: 0,
        });
        assert_eq!(
            baseline,
            InputDecision {
                reset: false,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms: None,
                observe: true,
                fresh: false,
                idle: false,
            }
        );

        let after_gap = gate.confirm(InputSample {
            at_utc_ms: 3_501,
            tick: 2_601,
            sampled_age_ms: 0,
            age_ms: 0,
        });
        assert_eq!(
            after_gap,
            InputDecision {
                reset: true,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms: None,
                observe: true,
                fresh: false,
                idle: false,
            }
        );

        let after_input = gate.confirm(InputSample {
            at_utc_ms: 4_001,
            tick: 3_091,
            sampled_age_ms: 10,
            age_ms: 10,
        });
        assert_eq!(
            after_input,
            InputDecision {
                reset: false,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms: None,
                observe: true,
                fresh: true,
                idle: false,
            }
        );
    }

    /// 照合の間で新しい入力が続いたときは、最後の入力同士の差で無操作と判断しない。
    #[test]
    fn input_bursts_between_samples_do_not_prove_inactivity() {
        let mut gate = InputGate::default();
        for (at, tick) in [
            (3_500, 3_250),
            (5_500, 3_250),
            (8_000, 3_250),
            (8_600, 8_450),
        ] {
            // 8,200ミリ秒の入力もあったが、8,600ミリ秒の照会は最後の入力だけを返す。
            let age_ms = at - tick;
            let decision = gate.confirm(InputSample {
                at_utc_ms: i64::from(at),
                tick,
                sampled_age_ms: age_ms,
                age_ms,
            });
            assert!(!decision.reset);
            assert!(!decision.idle);
            assert_eq!(decision.idle_cutoff_utc_ms, None);
            assert_eq!(decision.fresh, at == 8_600);
        }
    }

    /// 取得後にだけ閾値を越えた標本は、無操作を実際に取得するまで途中保存の上限にだけ使う。
    #[test]
    fn holds_the_checkpoint_until_inactivity_is_sampled() {
        let mut gate = InputGate::default();
        gate.confirm(InputSample {
            at_utc_ms: 6_000,
            tick: 1_400,
            sampled_age_ms: 4_600,
            age_ms: 4_600,
        });
        let waiting = gate.confirm(InputSample {
            at_utc_ms: 6_500,
            tick: 1_400,
            sampled_age_ms: 4_900,
            age_ms: 5_100,
        });
        assert_eq!(
            waiting,
            InputDecision {
                reset: false,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms: Some(6_400),
                observe: true,
                fresh: false,
                idle: false,
            }
        );
        let idle = gate.confirm(InputSample {
            at_utc_ms: 6_600,
            tick: 1_400,
            sampled_age_ms: 5_150,
            age_ms: 5_200,
        });
        assert_eq!(
            idle,
            InputDecision {
                reset: true,
                idle_cutoff_utc_ms: Some(6_400),
                checkpoint_limit_utc_ms: None,
                observe: false,
                fresh: false,
                idle: true,
            }
        );
        let active = gate.confirm(InputSample {
            at_utc_ms: 6_850,
            tick: 6_800,
            sampled_age_ms: 20,
            age_ms: 50,
        });
        assert!(active.fresh);
        assert!(!active.reset);
    }

    /// 取得時点より照合時点の経過が小さい場合は標本を破棄し、新しい確認を待つ。
    #[test]
    fn discards_inconsistent_input_age() {
        let mut gate = InputGate::default();
        let mut sample = InputSample {
            at_utc_ms: 1_000,
            tick: 950,
            sampled_age_ms: 40,
            age_ms: 50,
        };
        gate.confirm(sample);
        sample.at_utc_ms = 1_500;
        sample.sampled_age_ms = 51;
        let invalid = gate.confirm(sample);
        assert!(invalid.reset);
        assert!(!invalid.observe);

        sample.sampled_age_ms = 40;
        sample.tick = 1_450;
        assert!(!gate.confirm(sample).fresh);
    }
}

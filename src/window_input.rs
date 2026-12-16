//! OSで確認した前面と最終入力を、照会前後の比較に使う。

use std::time::Instant;

use timeinlay_prototype::input_activity::{InputSample, input_age_at_confirmation};

/// 前面を識別する世代と、セッション入力の時刻・経過ミリ秒を取得した時点。
#[derive(Clone, Copy)]
pub(super) struct WindowInput {
    pub(super) window_id: usize,
    pub(super) generation: u64,
    pub(super) tick: u32,
    pub(super) age_ms: u32,
    pub(super) sampled_at: Instant,
}

impl WindowInput {
    /// 入力時刻が進んでも、ウィンドウとOS通知の世代が同じなら照会を継続できる。
    pub(super) fn same_window(&self, other: &Self) -> bool {
        self.window_id == other.window_id && self.generation == other.generation
    }

    /// 入力を取得した時点の経過を残し、UTCとの比較には照合時点までの経過を使う。
    pub(super) fn confirmed_input(
        self,
        at_utc_ms: i64,
        confirmed_at: Instant,
    ) -> Option<InputSample> {
        Some(InputSample {
            at_utc_ms,
            tick: self.tick,
            sampled_age_ms: self.age_ms,
            age_ms: input_age_at_confirmation(self.age_ms, self.sampled_at, confirmed_at)?,
        })
    }
}

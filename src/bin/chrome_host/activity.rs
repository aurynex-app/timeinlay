//! 照会前後の前面・セッションを照合し、新しい操作が確認できた時刻から試験区間を記録する。

use std::time::Instant;

use timeinlay_prototype::input_activity::{InputDecision, InputGate};
#[cfg(any(windows, target_os = "macos"))]
use timeinlay_prototype::recording_status::CatalogRecorderHealth;
use timeinlay_prototype::storage::GoogleDocument;
#[cfg(any(windows, target_os = "macos"))]
use timeinlay_prototype::target_rules::RuleObservation;
use timeinlay_prototype::tracking::{Observation, Tracker};

pub(super) use super::window_input::WindowInput;

/// 操作を比較できる、前面ウィンドウと状態通知の世代、および確認済み文書。
#[derive(PartialEq, Eq)]
struct Context {
    window_id: usize,
    os_generation: u64,
    document: GoogleDocument,
}

/// Chromeの前面・文書の組ごとに、入力待ちと計測開始の世代を管理する。
#[derive(Default)]
pub(super) struct WindowActivity {
    context: Option<Context>,
    gate: InputGate,
    generation: u64,
}

impl WindowActivity {
    /// 案件に保存された無操作時間を使用し、新しい入力確認を待つ。
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn with_idle_threshold_seconds(seconds: u32) -> Option<Self> {
        Some(Self {
            gate: InputGate::with_idle_threshold_seconds(seconds)?,
            ..Self::default()
        })
    }

    /// 前面の照会が継続し、登録文書と新しい操作がそろった結果を計測処理へ渡す。
    pub(super) fn confirm(
        &mut self,
        tracker: &mut Tracker,
        at_utc_ms: i64,
        confirmed_at: Instant,
        before: Option<WindowInput>,
        after: Option<WindowInput>,
        observation: Observation,
    ) -> rusqlite::Result<()> {
        let Observation::GoogleDocument(document) = &observation else {
            return self.invalidate(tracker);
        };
        if !tracker.is_registered(&observation) {
            return self.invalidate(tracker);
        }
        let Some((changed, input)) =
            self.confirm_input(at_utc_ms, confirmed_at, before, after, document)
        else {
            return self.invalidate(tracker);
        };
        if changed || input.reset {
            // 空白を延長せず、最後に保存できた時刻で閉じてから新しい操作を待つ。
            tracker.disconnect()?;
            self.generation += 1;
            tracker.update_session(at_utc_ms, self.generation, false, false)?;
        }
        if input.observe && input.checkpoint_limit_utc_ms.is_none() {
            tracker.observe(at_utc_ms, self.generation, &observation)?;
            if input.fresh {
                tracker.activity(at_utc_ms, self.generation)?;
            }
        }
        Ok(())
    }

    /// 同じウィンドウと文書で確認した操作を、その時点の案件ルールへ照合する。
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn confirm_catalog(
        &mut self,
        tracker: &mut Tracker,
        at_utc_ms: i64,
        confirmed_at: Instant,
        before: Option<WindowInput>,
        after: Option<WindowInput>,
        observation: Observation,
    ) -> rusqlite::Result<CatalogRecorderHealth> {
        let Observation::GoogleDocument(document) = observation else {
            self.invalidate(tracker)?;
            return Ok(
                if matches!(observation, Observation::Outside)
                    && before
                        .zip(after)
                        .is_some_and(|(before, after)| before.same_window(&after))
                {
                    CatalogRecorderHealth::Outside
                } else {
                    CatalogRecorderHealth::Healthy
                },
            );
        };
        let Some((changed, mut input)) =
            self.confirm_input(at_utc_ms, confirmed_at, before, after, &document)
        else {
            self.invalidate(tracker)?;
            return Ok(CatalogRecorderHealth::Healthy);
        };
        input.reset |= changed;
        tracker.observe_catalog_sample(at_utc_ms, RuleObservation::GoogleDocument(&document), input)
    }

    /// 照会前後の前面を照合し、同じ文書だけで以前の入力を比較する。
    fn confirm_input(
        &mut self,
        at_utc_ms: i64,
        confirmed_at: Instant,
        before: Option<WindowInput>,
        after: Option<WindowInput>,
        document: &GoogleDocument,
    ) -> Option<(bool, InputDecision)> {
        let before =
            before.filter(|before| after.is_some_and(|after| before.same_window(&after)))?;
        let sample = before.confirmed_input(at_utc_ms, confirmed_at)?;
        let changed = !self.context.as_ref().is_some_and(|context| {
            context.window_id == before.window_id
                && context.os_generation == before.generation
                && &context.document == document
        });
        if changed {
            self.gate.reset();
            self.context = Some(Context {
                window_id: before.window_id,
                os_generation: before.generation,
                document: document.clone(),
            });
        }
        let input = self.gate.confirm(sample);
        Some((changed, input))
    }

    /// 前面切替、ロック、スリープ、照会断で操作の比較を捨て、区間を最後の途中保存で閉じる。
    pub(super) fn invalidate(&mut self, tracker: &mut Tracker) -> rusqlite::Result<()> {
        tracker.disconnect()?;
        self.clear_input();
        Ok(())
    }

    /// 保存の復旧後も、失敗するより前の文書や操作を持ち越さない。
    pub(super) fn clear_input(&mut self) {
        self.context = None;
        self.gate.reset();
    }
}

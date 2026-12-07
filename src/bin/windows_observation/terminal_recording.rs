//! 実機で照合できた試験用ペインの結果を、固定時刻と操作で共通計測・SQLiteにつなぐ。

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use timeinlay_prototype::input_activity::{InputGate, InputSample};
use timeinlay_prototype::storage::{Entry, Storage, Target};
use timeinlay_prototype::tracking::{Observation, Tracker};

use super::terminal_pipe::LocationCode;

const SAVE_ERROR: &str = "Windows Terminalの試験記録を保存できませんでした。";

/// 試験専用DBに証拠がそろった区間だけを確定し、切り替えのたびに確認を取り直す。
pub(super) struct TrialRecording {
    tracker: Tracker,
    database: PathBuf,
    generation: u64,
}

impl TrialRecording {
    /// 試験用の新しいDBを開き、最初の区間も対象の確認と操作がそろうまで待つ。
    pub(super) fn new(directory: &Path, [a, b]: [&Path; 2]) -> Result<Self, &'static str> {
        let database = directory.join("recording.sqlite3");
        let storage = Storage::open(&database).map_err(|_| SAVE_ERROR)?;
        let mut trial = Self {
            tracker: Tracker::new(storage, a.to_path_buf(), b.to_path_buf()),
            database,
            generation: 0,
        };
        trial.invalidate(0)?;
        Ok(trial)
    }

    /// 照合できた作業場所を渡す。作業ディレクトリだけ不明なら、未分類として操作を待つ。
    pub(super) fn confirm(
        &mut self,
        at_utc_ms: i64,
        location: LocationCode,
        trial_activity: bool,
    ) -> Result<(), &'static str> {
        let observation = match location {
            LocationCode::A => Observation::Resolved(Target::A),
            LocationCode::B => Observation::Resolved(Target::B),
            LocationCode::Outside => Observation::Outside,
            LocationCode::Unknown => Observation::Resolved(Target::Unclassified),
        };
        self.tracker
            .observe(at_utc_ms, self.generation, &observation)
            .map_err(|_| SAVE_ERROR)?;
        if trial_activity && matches!(observation, Observation::Resolved(_)) {
            self.tracker
                .activity(at_utc_ms, self.generation)
                .map_err(|_| SAVE_ERROR)?;
        }
        Ok(())
    }

    /// 切替や観測断の後は前回の途中保存で確定し、次の区間用に確認を破棄する。
    pub(super) fn invalidate(&mut self, at_utc_ms: i64) -> Result<(), &'static str> {
        self.tracker.disconnect().map_err(|_| SAVE_ERROR)?;
        self.generation += 1;
        self.tracker
            .update_session(at_utc_ms, self.generation, false, false)
            .map_err(|_| SAVE_ERROR)
    }

    /// DBを読み取り専用で照合し、途中保存・重複・対象外の記録が残っていれば失敗にする。
    pub(super) fn verify(self, expected: &[(Target, i64, i64)]) -> Result<(), &'static str> {
        let Self {
            tracker, database, ..
        } = self;
        drop(tracker);
        let error = "試験DBの確定記録または途中保存が期待結果と一致しませんでした。";
        let entries = Storage::list(&database).map_err(|_| error)?;
        let checkpoints: i64 =
            Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|connection| {
                    connection.query_row("SELECT COUNT(*) FROM active_checkpoint", [], |row| {
                        row.get(0)
                    })
                })
                .map_err(|_| error)?;
        if checkpoints != 0
            || entries.len() != expected.len()
            || entries.windows(2).any(|pair| pair[0].id == pair[1].id)
            || !entries.iter().zip(expected).all(|(entry, range)| {
                (
                    &entry.target,
                    entry.started_at_utc_ms,
                    entry.ended_at_utc_ms,
                ) == (&range.0, range.1, range.2)
            })
        {
            return Err(error);
        }
        std::fs::remove_file(database).map_err(|_| "試験用のDBを後片付けできませんでした。")
    }
}

/// 試験用シェルの照合後に得た入力時刻を共通の計測に渡す。
pub(super) struct LiveRecording {
    recording: TrialRecording,
    input_gate: InputGate,
    last_location: Option<LocationCode>,
}

impl LiveRecording {
    /// 試験用のDBを開き、最初の確認まで入力時刻の比較を始めない。
    pub(super) fn new(directory: &Path, fixtures: [&Path; 2]) -> Result<Self, &'static str> {
        Ok(Self {
            recording: TrialRecording::new(directory, fixtures)?,
            input_gate: InputGate::default(),
            last_location: None,
        })
    }

    /// 対象と入力を照合し、その時点以降の区間にだけ操作を適用する。
    pub(super) fn confirm(
        &mut self,
        at_utc_ms: i64,
        input_tick: u32,
        input_age_ms: u32,
        location: LocationCode,
    ) -> Result<(), &'static str> {
        let mut input_gate = self.input_gate;
        if self.last_location != Some(location) {
            if self.last_location.is_some() {
                self.recording.invalidate(at_utc_ms)?;
            }
            input_gate.reset();
        }
        let decision = input_gate.confirm(InputSample {
            at_utc_ms,
            tick: input_tick,
            sampled_age_ms: input_age_ms,
            age_ms: input_age_ms,
        });
        if decision.reset {
            self.recording.invalidate(at_utc_ms)?;
        }
        if decision.observe {
            self.recording
                .confirm(at_utc_ms, location, decision.fresh)?;
        }
        self.input_gate = input_gate;
        self.last_location = Some(location);
        Ok(())
    }

    /// 前面や照合が失われた時点で、最後の途中保存までを確定する。
    pub(super) fn unavailable(&mut self, at_utc_ms: i64) -> Result<(), &'static str> {
        self.input_gate.reset();
        if self.last_location.take().is_some() {
            self.recording.invalidate(at_utc_ms)?;
        }
        Ok(())
    }

    /// 終了時に最後の確認まで確定し、確定記録を読み出して試験用DBを削除する。
    pub(super) fn finish(mut self) -> Result<Vec<Entry>, &'static str> {
        self.recording
            .tracker
            .disconnect()
            .map_err(|_| SAVE_ERROR)?;
        let TrialRecording {
            tracker, database, ..
        } = self.recording;
        drop(tracker);
        let entries = Storage::list(&database).map_err(|_| SAVE_ERROR)?;
        std::fs::remove_file(database).map_err(|_| "試験用のDBを後片付けできませんでした。")?;
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    //! 固定時刻・入力で、試験用の入力確認が保存する区間だけを検証する。

    use super::*;

    /// 確定行を、試験で照合する対象と時刻の組へ変換する。
    fn ranges(entries: &[Entry]) -> Vec<(Target, i64, i64)> {
        entries
            .iter()
            .map(|entry| {
                (
                    entry.target.clone(),
                    entry.started_at_utc_ms,
                    entry.ended_at_utc_ms,
                )
            })
            .collect()
    }

    /// 初回・復帰直後には開始せず、新しい操作の後に確認できた時刻まで保存する。
    #[test]
    fn starts_after_fresh_input_and_drops_the_unobserved_tail()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let a = directory.path().join("A");
        let b = directory.path().join("B");
        let mut live = LiveRecording::new(directory.path(), [&a, &b])?;
        for (at, tick, age) in [
            (1_000, 100, 50),
            (1_500, 100, 550),
            (2_000, 1_100, 50),
            (3_100, 1_100, 1_150),
        ] {
            live.confirm(at, tick, age, LocationCode::A)?;
        }
        live.unavailable(3_700)?;
        for (at, tick, age) in [
            (4_000, 3_100, 50),
            (4_600, 3_123, 630), // 遅れて観測された入力時刻も、復帰時の確認より前。
            (5_000, 4_100, 50),
            (6_100, 4_100, 1_150),
        ] {
            live.confirm(at, tick, age, LocationCode::A)?;
        }
        let entries = live.finish()?;
        assert_eq!(
            ranges(&entries),
            [(Target::A, 2_000, 3_100), (Target::A, 5_000, 6_100)]
        );
        assert_ne!(entries[0].id, entries[1].id);
        assert!(!directory.path().join("recording.sqlite3").exists());
        Ok(())
    }

    /// 無操作を確認した場合だけ区間を閉じ、照会間で操作が続いた場合は同じIDを保つ。
    #[test]
    fn stops_at_checkpoints_before_idle_and_resumes_with_a_new_id()
    -> Result<(), Box<dyn std::error::Error>> {
        for explicitly_idle in [true, false] {
            let directory = tempfile::tempdir()?;
            let a = directory.path().join("A");
            let b = directory.path().join("B");
            let mut live = LiveRecording::new(directory.path(), [&a, &b])?;
            for (at, tick, age) in [
                (1_000, 100, 50),
                (2_000, 1_100, 50),
                (3_100, 1_100, 1_150),
                (5_100, 1_100, 3_150),
                (6_600, 1_100, 4_650),
            ] {
                live.confirm(at, tick, age, LocationCode::A)?;
            }
            if explicitly_idle {
                live.confirm(7_100, 1_100, 5_150, LocationCode::A)?;
                live.confirm(7_400, 1_100, 5_450, LocationCode::A)?;
            }
            live.confirm(7_600, 6_700, 50, LocationCode::A)?;
            live.confirm(8_700, 6_700, 1_150, LocationCode::A)?;
            let entries = live.finish()?;
            if explicitly_idle {
                assert_eq!(
                    ranges(&entries),
                    [(Target::A, 2_000, 6_600), (Target::A, 7_600, 8_700)]
                );
                assert_ne!(entries[0].id, entries[1].id);
            } else {
                // 6,900と7,550に入力し、照会には7,550の操作だけが返る。
                assert_eq!(ranges(&entries), [(Target::A, 2_000, 8_700)]);
            }
        }
        Ok(())
    }

    /// 新しい対象は現在の入力を引き継がず、入力時刻の周回と逆行を区別する。
    #[test]
    fn handles_tick_wrap_without_treating_regression_or_target_changes_as_input()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let a = directory.path().join("A");
        let b = directory.path().join("B");
        let mut live = LiveRecording::new(directory.path(), [&a, &b])?;
        for (at, tick, age, location) in [
            (1_000, u32::MAX - 15, 50, LocationCode::A),
            (2_000, 984, 50, LocationCode::A),
            (3_100, 984, 1_150, LocationCode::A),
            (3_200, 884, 50, LocationCode::A),
            (3_500, 984, 50, LocationCode::A),
            (4_000, 2_984, 50, LocationCode::B),
            (4_500, 2_984, 550, LocationCode::B),
            (5_000, 3_984, 50, LocationCode::B),
            (6_100, 3_984, 1_150, LocationCode::B),
        ] {
            live.confirm(at, tick, age, location)?;
        }
        let entries = live.finish()?;
        assert_eq!(
            ranges(&entries),
            [(Target::A, 2_000, 3_100), (Target::B, 5_000, 6_100)]
        );
        assert_ne!(entries[0].id, entries[1].id);
        Ok(())
    }
}

//! 確認された前面の対象から、自動計測区間を順番に開閉する。

use std::path::PathBuf;

use crate::input_activity::InputDecision;
use crate::recording_status::CatalogRecorderHealth;
use crate::recordings::{
    CatalogRecording, RecordingSource, RecordingTarget, TerminalSessionKey, UnassignedReason,
};
use crate::storage::{GoogleDocument, Storage, Target};
use crate::target_rules::{RuleObservation, RuleResolution, resolve};

/// 観測間の時間差がこのミリ秒数を超えたときは、前回の確認より先を計上しない。
pub const MAX_OBSERVATION_GAP_MS: i64 = 2_500;

/// 連携先から受け取った前面対象の確認結果を表す。
pub enum Observation {
    /// 登録済みのローカルファイルと照合するための、確認済みパス。
    File(PathBuf),
    /// VS Code のチャットに対応する、単一のローカル作業フォルダー。
    Workspace(PathBuf),
    /// 登録済みのGoogle文書と照合するための、確認済みのサービス種別と文書ID。
    GoogleDocument(GoogleDocument),
    /// ローカルの連携先で対象または未分類まで確認できた結果。パスを照合せず採用する。
    Resolved(Target),
    /// 前面にある対象は確認できたが、登録対象には該当しない。
    Outside,
    /// 前面を確認できない、または確認に必要な連携が途切れた。
    Unavailable,
}

/// 復帰後だけ有効な対象・操作の確認を、それぞれの受信時刻とともに保持する。
#[derive(Default)]
struct ResumeEvidence {
    target: Option<(TrackedTarget, i64)>,
    activity_at_utc_ms: Option<i64>,
}

/// 試験で対象A・Bとして扱う登録情報を保持する。
enum RegisteredTargets {
    Files { a: PathBuf, b: PathBuf },
    GoogleDocuments([GoogleDocument; 2]),
}

/// 区間が開いた時点で決まった対象と記録先を保持する。
#[derive(Clone, PartialEq, Eq)]
enum TrackedTarget {
    Trial(Target),
    Catalog(CatalogTarget),
}

/// 自動区間の対象と、作業場所が不明なときにだけ使う同一セッションの識別子。
#[derive(Clone, PartialEq, Eq)]
struct CatalogTarget {
    target: RecordingTarget,
    terminal_session: Option<TerminalSessionKey>,
}

/// 試験データまたは案件DBに対して同じ区間の保存操作を提供する。
enum RecordingBackend {
    Trial {
        storage: Storage,
        registered: RegisteredTargets,
    },
    Catalog(CatalogRecording),
}

impl RecordingBackend {
    /// 対象と所属を固定して途中保存を開始し、別の計測元が使用中の場合は待機する。
    fn try_begin(&mut self, target: &TrackedTarget, at_utc_ms: i64) -> rusqlite::Result<bool> {
        match (self, target) {
            (Self::Trial { storage, .. }, TrackedTarget::Trial(target)) => {
                storage.begin(target, at_utc_ms).map(|()| true)
            }
            (Self::Catalog(storage), TrackedTarget::Catalog(target)) => {
                storage.try_begin(&target.target, at_utc_ms, target.terminal_session.as_ref())
            }
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    /// 同じ区間を最後に観測できた時刻まで進める。
    fn checkpoint(&mut self, at_utc_ms: i64) -> rusqlite::Result<()> {
        match self {
            Self::Trial { storage, .. } => storage.checkpoint(at_utc_ms),
            Self::Catalog(storage) => storage.checkpoint(at_utc_ms),
        }
    }

    /// 観測できた終了時刻または最後の途中保存で区間を確定する。
    fn finish(&mut self, at_utc_ms: Option<i64>) -> rusqlite::Result<()> {
        match (self, at_utc_ms) {
            (Self::Trial { storage, .. }, Some(at)) => storage.finish(at),
            (Self::Catalog(storage), Some(at)) => storage.finish(at),
            (Self::Trial { storage, .. }, None) => storage.finish_at_checkpoint(),
            (Self::Catalog(storage), None) => storage.finish_at_checkpoint(),
        }
    }
}

/// 保存失敗時に固定する復旧処理。翌回の起動には引き継がない。
enum CatalogRecovery {
    AtCheckpoint,
    AtObservedEnd(i64),
    CheckBegin {
        target: CatalogTarget,
        at_utc_ms: i64,
    },
}

/// 確認された前面対象の区間を一つずつ開閉し、途中保存を通じて確定する。
pub struct Tracker {
    backend: RecordingBackend,
    active: Option<(TrackedTarget, i64)>,
    catalog_confirmation: Option<(CatalogTarget, i64)>,
    catalog_recovery: Option<CatalogRecovery>,
    generation: u64,
    suspended: bool,
    resume: Option<ResumeEvidence>,
}

impl Tracker {
    /// 開いたDBと、登録済みの2件のローカルフルパスで初期化する。
    pub fn new(storage: Storage, file_a: PathBuf, file_b: PathBuf) -> Self {
        Self::with_backend(RecordingBackend::Trial {
            storage,
            registered: RegisteredTargets::Files {
                a: file_a,
                b: file_b,
            },
        })
    }

    /// 開いたDBと、登録済みの2件のGoogle文書でChrome試験用の計測を初期化する。
    pub fn new_with_google_documents(storage: Storage, documents: [GoogleDocument; 2]) -> Self {
        Self::with_backend(RecordingBackend::Trial {
            storage,
            registered: RegisteredTargets::GoogleDocuments(documents),
        })
    }

    /// 案件DBの保存と、前面対象の再判定を同じ計測処理で管理する。
    pub fn new_catalog(storage: CatalogRecording) -> Self {
        Self::with_backend(RecordingBackend::Catalog(storage))
    }

    /// この接続の書き込みが成功し、対象の自動区間を現在も保持しているかを返す。
    pub fn has_active_catalog_interval(&self) -> bool {
        self.catalog_recovery.is_none()
            && matches!(self.active, Some((TrackedTarget::Catalog(_), _)))
    }

    /// 案件DBを使う計測の開始後にアプリから終了が要求されたかを確認する。
    pub fn catalog_shutdown_requested(&self) -> rusqlite::Result<bool> {
        match &self.backend {
            RecordingBackend::Catalog(storage) => storage.app_shutdown_requested(),
            RecordingBackend::Trial { .. } => Ok(false),
        }
    }

    /// 確認できた時刻を延ばさず、書き込みが復旧した場合だけ区間と以前の確認を解消する。
    pub fn recover_catalog_recording(&mut self) -> rusqlite::Result<()> {
        let RecordingBackend::Catalog(storage) = &mut self.backend else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        match self
            .catalog_recovery
            .get_or_insert(CatalogRecovery::AtCheckpoint)
        {
            CatalogRecovery::AtCheckpoint => storage.recover_at_checkpoint()?,
            CatalogRecovery::AtObservedEnd(end_at) => storage.finish(*end_at)?,
            CatalogRecovery::CheckBegin { target, at_utc_ms } => {
                storage.check_begin(
                    &target.target,
                    *at_utc_ms,
                    target.terminal_session.as_ref(),
                )?;
            }
        }
        self.active = None;
        self.catalog_recovery = None;
        self.clear_observation_evidence();
        Ok(())
    }

    /// 指定の記録先で、計測区間とセッションの初期状態を作る。
    fn with_backend(backend: RecordingBackend) -> Self {
        Self {
            backend,
            active: None,
            catalog_confirmation: None,
            catalog_recovery: None,
            generation: 0,
            suspended: false,
            resume: None,
        }
    }

    /// 新しい世代のセッション状態で区間を閉じ、以前の対象・操作の確認を無効化する。
    pub fn update_session(
        &mut self,
        at_utc_ms: i64,
        generation: u64,
        locked: bool,
        sleeping: bool,
    ) -> rusqlite::Result<()> {
        if generation <= self.generation {
            return Ok(());
        }
        self.stop(at_utc_ms)?;
        self.generation = generation;
        self.suspended = locked || sleeping;
        self.resume = Some(ResumeEvidence::default());
        Ok(())
    }

    /// 現在の世代で確認した操作を保持し、対象と揃った時点で再開する。
    pub fn activity(&mut self, at_utc_ms: i64, generation: u64) -> rusqlite::Result<()> {
        if self.accepts(generation)
            && let Some(evidence) = &mut self.resume
        {
            evidence.activity_at_utc_ms = Some(at_utc_ms);
            self.resume_if_confirmed(at_utc_ms)?;
        }
        Ok(())
    }

    /// 確認結果を受けたUTC時刻で区間を更新し、必要な書き込みを先に済ませる。
    pub fn observe(
        &mut self,
        at_utc_ms: i64,
        generation: u64,
        observation: &Observation,
    ) -> rusqlite::Result<()> {
        if !self.accepts(generation) {
            return Ok(());
        }
        self.close_after_gap(at_utc_ms)?;

        let RecordingBackend::Trial { registered, .. } = &self.backend else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        if matches!(observation, Observation::Unavailable) {
            return self.disconnect();
        }
        let next = trial_target(registered, observation).map(TrackedTarget::Trial);

        if let Some(evidence) = &mut self.resume {
            if let Some(target) = next {
                evidence.target = Some((target, at_utc_ms));
                return self.resume_if_confirmed(at_utc_ms);
            }
            // 対象外が確認された場合は、以前の対象・操作を次の確認に使わない。
            *evidence = ResumeEvidence::default();
            return Ok(());
        }

        self.update_interval(at_utc_ms, next)
    }

    /// 確認済みの対象を現在のルールに照合し、同じ判定が続いた後の新しい操作から計測する。
    pub fn observe_catalog(
        &mut self,
        at_utc_ms: i64,
        observation: RuleObservation<'_>,
        fresh_activity: bool,
    ) -> rusqlite::Result<()> {
        self.observe_catalog_sample(
            at_utc_ms,
            observation,
            InputDecision {
                reset: false,
                idle_cutoff_utc_ms: None,
                checkpoint_limit_utc_ms: None,
                observe: true,
                fresh: fresh_activity,
                idle: false,
            },
        )
        .map(|_| ())
    }

    /// 入力と対象判定で計測を更新し、前面の対象外と無操作の状態も返す。
    pub fn observe_catalog_sample(
        &mut self,
        at_utc_ms: i64,
        observation: RuleObservation<'_>,
        input: InputDecision,
    ) -> rusqlite::Result<CatalogRecorderHealth> {
        self.observe_catalog_terminal_sample(at_utc_ms, observation, input, None)
    }

    /// 照合済みの同じ入力欄で発生した操作について、確認の間に取得した入力時刻も開始候補にする。
    pub fn observe_catalog_input(
        &mut self,
        at_utc_ms: i64,
        observation: RuleObservation<'_>,
        input: InputDecision,
        input_at_utc_ms: i64,
    ) -> rusqlite::Result<CatalogRecorderHealth> {
        self.apply_catalog_sample(at_utc_ms, observation, input, None, Some(input_at_utc_ms))
    }

    /// ターミナルの対象を照合し、作業フォルダーが不明な場合だけ確認済みのセッションを記録する。
    pub fn observe_catalog_terminal_sample(
        &mut self,
        at_utc_ms: i64,
        observation: RuleObservation<'_>,
        input: InputDecision,
        terminal_session: Option<&TerminalSessionKey>,
    ) -> rusqlite::Result<CatalogRecorderHealth> {
        self.apply_catalog_sample(at_utc_ms, observation, input, terminal_session, None)
    }

    /// 対象と操作の継続を照合し、区間開始と途中保存を同じ判定結果で直列に行う。
    fn apply_catalog_sample(
        &mut self,
        at_utc_ms: i64,
        observation: RuleObservation<'_>,
        input: InputDecision,
        terminal_session: Option<&TerminalSessionKey>,
        input_at_utc_ms: Option<i64>,
    ) -> rusqlite::Result<CatalogRecorderHealth> {
        self.ensure_catalog_ready()?;
        if input.reset && input.idle_cutoff_utc_ms.is_none() {
            self.disconnect()?;
        }
        let RecordingBackend::Catalog(storage) = &self.backend else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        let resolution = match observation {
            RuleObservation::Outside => RuleResolution::Outside,
            RuleObservation::Unavailable => RuleResolution::Unavailable,
            _ => {
                let snapshot = storage
                    .snapshot()
                    .inspect_err(|_| self.pause_catalog(None))?;
                resolve(&snapshot.projects, &snapshot.rules, observation)
            }
        };
        if matches!(
            resolution,
            RuleResolution::Outside | RuleResolution::Disabled
        ) {
            self.disconnect()?;
            return Ok(CatalogRecorderHealth::Outside);
        }
        let Some(target) = catalog_target(observation, resolution) else {
            self.disconnect()?;
            return Ok(CatalogRecorderHealth::Healthy);
        };
        let status = if input.idle {
            CatalogRecorderHealth::Idle
        } else {
            CatalogRecorderHealth::Healthy
        };
        if !input.observe && !input.idle {
            return Ok(status);
        }
        let target = CatalogTarget {
            target,
            terminal_session: if matches!(observation, RuleObservation::TerminalDirectoryUnknown) {
                terminal_session.cloned()
            } else {
                None
            },
        };

        let continued = self
            .catalog_confirmation
            .as_ref()
            .is_some_and(|(last, confirmed_at)| {
                last == &target
                    && (0..=MAX_OBSERVATION_GAP_MS)
                        .contains(&at_utc_ms.saturating_sub(*confirmed_at))
            });
        if continued {
            if let Some(idle_end) = input.idle_cutoff_utc_ms {
                // 同じ対象を観測し続けた場合だけ、最後の途中保存と今回の確認の間で確定する。
                let end_at = self.active.as_ref().and_then(|(_, last_seen_at)| {
                    (*last_seen_at..=at_utc_ms)
                        .contains(&idle_end)
                        .then_some(idle_end)
                });
                self.finish_active(end_at)?;
            }
            // 照合中に閾値を過ぎた場合は、入力を取り直すまで猶予の終わりを越えて保存しない。
            let checkpoint_at = input.checkpoint_limit_utc_ms.unwrap_or(at_utc_ms);
            if input.observe
                && (input.fresh
                    || self
                        .active
                        .as_ref()
                        .is_some_and(|(_, last_seen_at)| checkpoint_at >= *last_seen_at))
            {
                let observed = TrackedTarget::Catalog(target.clone());
                // 直前に同じ対象を確認した後の入力だけを使い、未確認の空白は加算しない。
                let start = input_at_utc_ms.filter(|&at| {
                    self.active.is_none()
                        && input.fresh
                        && at < checkpoint_at
                        && self
                            .catalog_confirmation
                            .as_ref()
                            .is_some_and(|(_, previous)| at > *previous)
                });
                if let Some(start) = start {
                    self.update_interval(start, Some(observed.clone()))?;
                }
                // 別の計測元が使用中の場合は、次の新しい操作まで開始を再試行しない。
                if start.is_none() || self.active.is_some() {
                    self.update_interval(checkpoint_at, Some(observed))?;
                }
            }
        } else {
            self.disconnect()?;
        }
        self.catalog_confirmation = Some((target, at_utc_ms));
        Ok(status)
    }

    /// 状態を変更できるのは、停止中でない現在の世代の通知だけとする。
    fn accepts(&self, generation: u64) -> bool {
        !self.suspended && self.catalog_recovery.is_none() && generation == self.generation
    }

    /// 対象と操作の確認が揃った時刻から、新しい区間を開始する。
    fn resume_if_confirmed(&mut self, at_utc_ms: i64) -> rusqlite::Result<()> {
        if let Some(ResumeEvidence {
            target: Some((target, seen_at_utc_ms)),
            activity_at_utc_ms: Some(activity_at_utc_ms),
        }) = &self.resume
            && at_utc_ms.saturating_sub(*seen_at_utc_ms) <= MAX_OBSERVATION_GAP_MS
            && at_utc_ms.saturating_sub(*activity_at_utc_ms) <= MAX_OBSERVATION_GAP_MS
        {
            self.update_interval(at_utc_ms, Some(target.clone()))?;
            self.resume = None;
        }
        Ok(())
    }

    /// 現在対象と次の対象を比較し、確定・途中保存・開始を直列に行う。
    fn update_interval(
        &mut self,
        at_utc_ms: i64,
        next: Option<TrackedTarget>,
    ) -> rusqlite::Result<()> {
        if let Some((current, last_seen_at_utc_ms)) = &mut self.active {
            if next.as_ref() == Some(current) {
                if let Err(error) = self.backend.checkpoint(at_utc_ms) {
                    self.pause_catalog(Some(at_utc_ms));
                    return Err(error);
                }
                *last_seen_at_utc_ms = at_utc_ms;
                return Ok(());
            }
            self.finish_active(Some(at_utc_ms))?;
        }

        if let Some(target) = next {
            match self.backend.try_begin(&target, at_utc_ms) {
                Ok(true) => self.active = Some((target, at_utc_ms)),
                Ok(false) => {}
                Err(error) => {
                    if let TrackedTarget::Catalog(target) = target {
                        self.catalog_recovery =
                            Some(CatalogRecovery::CheckBegin { target, at_utc_ms });
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// 明示終了では、連携が継続している範囲を終了通知の受信時刻まで確定する。
    pub fn stop(&mut self, at_utc_ms: i64) -> rusqlite::Result<()> {
        self.ensure_catalog_ready()?;
        self.close_after_gap(at_utc_ms)?;
        self.finish_active(Some(at_utc_ms))
    }

    /// 接続が途切れたときは最後に保存した時刻より先を計上しない。
    pub fn disconnect(&mut self) -> rusqlite::Result<()> {
        self.ensure_catalog_ready()?;
        let result = self.finish_active(None);
        if result.is_ok() || matches!(self.backend, RecordingBackend::Trial { .. }) {
            self.clear_observation_evidence();
        }
        result
    }

    /// 復旧が済むまでは、失敗した処理を別の時刻や観測で置き換えない。
    fn ensure_catalog_ready(&self) -> rusqlite::Result<()> {
        if self.catalog_recovery.is_some() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    }

    /// 現在の区間を確定し、失敗時は次の再試行のために元の終了条件を残す。
    fn finish_active(&mut self, at_utc_ms: Option<i64>) -> rusqlite::Result<()> {
        if self.active.is_some() {
            self.backend
                .finish(at_utc_ms)
                .inspect_err(|_| self.pause_catalog(at_utc_ms))?;
            self.active = None;
        }
        Ok(())
    }

    /// 終了時刻に連続した有効な観測がある案件区間だけ、その時刻を復旧に使う。
    fn pause_catalog(&mut self, at_utc_ms: Option<i64>) {
        if !matches!(self.backend, RecordingBackend::Catalog(_)) || self.catalog_recovery.is_some()
        {
            return;
        }
        let intended_end = at_utc_ms.filter(|at| {
            self.active.as_ref().is_some_and(|(_, last_seen)| {
                at.checked_sub(*last_seen)
                    .is_some_and(|gap| (0..=MAX_OBSERVATION_GAP_MS).contains(&gap))
            })
        });
        self.catalog_recovery = Some(intended_end.map_or(
            CatalogRecovery::AtCheckpoint,
            CatalogRecovery::AtObservedEnd,
        ));
    }

    /// 新しい対象と操作で再開できるよう、以前の確認を破棄する。
    fn clear_observation_evidence(&mut self) {
        self.catalog_confirmation = None;
        if let Some(evidence) = &mut self.resume {
            *evidence = ResumeEvidence::default();
        }
    }

    /// 連携が長く途切れた後の観測は、前の区間から切り離す。
    fn close_after_gap(&mut self, at_utc_ms: i64) -> rusqlite::Result<()> {
        if let Some((_, last_seen_at)) = &self.active
            && at_utc_ms.saturating_sub(*last_seen_at) > MAX_OBSERVATION_GAP_MS
        {
            self.disconnect()?;
        }
        Ok(())
    }

    /// 観測が現在の試験で登録された対象AまたはBを指すことを確認する。
    pub fn is_registered(&self, observation: &Observation) -> bool {
        matches!(&self.backend, RecordingBackend::Trial { registered, .. }
            if trial_target(registered, observation).is_some_and(|target| target != Target::Unclassified))
    }
}

/// 登録時と同じ表記または文書の種別＋IDを持つ試験対象だけを採用する。
fn trial_target(registered: &RegisteredTargets, observation: &Observation) -> Option<Target> {
    match (registered, observation) {
        (RegisteredTargets::Files { a, .. }, Observation::File(path))
            if path.as_os_str() == a.as_os_str() =>
        {
            Some(Target::A)
        }
        (RegisteredTargets::Files { b, .. }, Observation::File(path))
            if path.as_os_str() == b.as_os_str() =>
        {
            Some(Target::B)
        }
        (
            RegisteredTargets::Files { .. },
            Observation::Resolved(target @ (Target::A | Target::B | Target::Unclassified)),
        ) => Some(target.clone()),
        (RegisteredTargets::GoogleDocuments(documents), Observation::GoogleDocument(document))
            if documents.contains(document) =>
        {
            Some(Target::GoogleDocument(document.clone()))
        }
        _ => None,
    }
}

/// 今の判定を区間に保存できる情報へ変換し、対象外・無効・観測不能を計測から除く。
fn catalog_target(
    observation: RuleObservation<'_>,
    resolution: RuleResolution,
) -> Option<RecordingTarget> {
    let (project_id, unassigned_reason) = match resolution {
        RuleResolution::Project(id) => (Some(id), None),
        RuleResolution::Unclassified => {
            let reason = if matches!(observation, RuleObservation::TerminalDirectoryUnknown) {
                UnassignedReason::UnconfirmedDirectory
            } else {
                UnassignedReason::ConflictingRules
            };
            (None, Some(reason))
        }
        RuleResolution::Disabled | RuleResolution::Outside | RuleResolution::Unavailable => {
            return None;
        }
    };
    let (source, key) = match observation {
        RuleObservation::VscodeFile(path) | RuleObservation::VscodeWorkspace(path) => {
            (RecordingSource::Vscode, Some(path.to_str()?.to_owned()))
        }
        RuleObservation::TerminalDirectory(path) => {
            (RecordingSource::Terminal, Some(path.to_str()?.to_owned()))
        }
        RuleObservation::TerminalDirectoryUnknown => (RecordingSource::Terminal, None),
        RuleObservation::GoogleDocument(document) => (
            RecordingSource::Chrome,
            Some(format!(
                "{}:{}",
                document.service().as_str(),
                document.document_id()
            )),
        ),
        RuleObservation::Outside | RuleObservation::Unavailable => return None,
    };
    Some(RecordingTarget {
        source,
        key,
        project_id,
        unassigned_reason,
    })
}

#[cfg(test)]
mod tests {
    //! 架空の観測と独立した一時DBで、保存される区間を検証する。

    use rusqlite::Connection;

    use super::*;
    use crate::input_activity::{InputGate, InputSample};

    /// 入力を含めず、作業場所だけ確認できなかったTerminalの観測を渡す。
    fn confirm_terminal(
        tracker: &mut Tracker,
        at_utc_ms: i64,
        fresh: bool,
    ) -> rusqlite::Result<()> {
        tracker.observe_catalog(at_utc_ms, RuleObservation::TerminalDirectoryUnknown, fresh)
    }

    /// 無操作を取得時点で確認した場合は閾値で区切り、再開後に観測不能なら延長しない。
    #[test]
    fn catalog_splits_a_verified_idle_gap_without_backfilling()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let mut gate = InputGate::with_idle_threshold_seconds(2).ok_or("試験の閾値が不正です。")?;
        let terminal = RuleObservation::TerminalDirectoryUnknown;
        for (at_utc_ms, tick, age_ms, observation) in [
            (1_000, 1_000, 0, terminal),
            (1_500, 1_500, 0, terminal),
            (3_000, 1_500, 1_500, terminal),
            (3_600, 1_500, 2_100, terminal),
            (4_000, 3_950, 50, terminal),
            (5_100, 3_950, 1_150, terminal),
            (6_000, 3_950, 2_050, RuleObservation::Unavailable),
        ] {
            let input = gate.confirm(InputSample {
                at_utc_ms,
                tick,
                sampled_age_ms: age_ms,
                age_ms,
            });
            tracker.observe_catalog_sample(at_utc_ms, observation, input)?;
        }

        let entries = CatalogRecording::list(&db)?;
        let intervals: Vec<_> = entries
            .iter()
            .map(|entry| (entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(intervals, [(1_500, 3_500), (4_000, 5_100)]);
        assert_ne!(entries[0].id, entries[1].id);
        Ok(())
    }

    /// 照合中に無操作の閾値を過ぎても、閾値前の操作を含む入力が後から見えれば同じIDを保つ。
    #[test]
    fn catalog_preserves_the_interval_when_input_resumes_between_samples()
    -> Result<(), Box<dyn std::error::Error>> {
        for resumes in [false, true] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("catalog.sqlite3");
            let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
            let mut gate = InputGate::default();
            let target = RuleObservation::TerminalDirectoryUnknown;
            for (at_utc_ms, tick, sampled_age_ms, age_ms) in [
                (1_000, 950, 50, 50),
                (1_500, 1_400, 100, 100),
                (3_500, 1_400, 2_100, 2_100),
                (5_500, 1_400, 4_100, 4_100),
                (6_500, 1_400, 4_900, 5_100),
            ] {
                let input = gate.confirm(InputSample {
                    at_utc_ms,
                    tick,
                    sampled_age_ms,
                    age_ms,
                });
                tracker.observe_catalog_sample(at_utc_ms, target, input)?;
            }
            let connection = Connection::open(&db)?;
            let (id, saved_at): (i64, i64) = connection.query_row(
                "SELECT id, last_saved_at_utc_ms FROM recording_checkpoint",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(saved_at, 6_400);

            // 再開する場合は6,350と6,600に操作し、最新の6,600だけを照会で受け取る。
            let (tick, age_ms, expected_end) = if resumes {
                (6_600, 400, 7_000)
            } else {
                (1_400, 5_600, 6_400)
            };
            let input = gate.confirm(InputSample {
                at_utc_ms: 7_000,
                tick,
                sampled_age_ms: age_ms,
                age_ms,
            });
            tracker.observe_catalog_sample(7_000, target, input)?;
            tracker.disconnect()?;
            let records = CatalogRecording::list(&db)?;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].id, id);
            assert_eq!(records[0].started_at_utc_ms, 1_500);
            assert_eq!(records[0].ended_at_utc_ms, expected_end);
        }
        Ok(())
    }

    /// 無操作の確定に失敗すると、稼働中は閾値で再試行し、再起動では途中保存まで復旧する。
    #[test]
    fn catalog_recovers_the_idle_boundary_only_in_the_running_process()
    -> Result<(), Box<dyn std::error::Error>> {
        for restart in [false, true] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("catalog.sqlite3");
            let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
            let connection = Connection::open(&db)?;
            let mut gate = InputGate::default();

            for (at_utc_ms, tick, age_ms) in [
                (1_000, 1_000, 0),
                (1_500, 1_500, 0),
                (3_500, 1_500, 2_000),
                (6_000, 1_500, 4_500),
            ] {
                let input = gate.confirm(InputSample {
                    at_utc_ms,
                    tick,
                    sampled_age_ms: age_ms,
                    age_ms,
                });
                tracker.observe_catalog_sample(
                    at_utc_ms,
                    RuleObservation::TerminalDirectoryUnknown,
                    input,
                )?;
            }
            connection.execute_batch(
                "CREATE TRIGGER fail_idle_finish BEFORE INSERT ON recording_entry
                 BEGIN SELECT RAISE(ABORT, '試験用の無操作区間の確定失敗'); END;",
            )?;
            let id: i64 =
                connection
                    .query_row("SELECT id FROM recording_checkpoint", [], |row| row.get(0))?;
            let input = gate.confirm(InputSample {
                at_utc_ms: 6_700,
                tick: 1_500,
                sampled_age_ms: 5_200,
                age_ms: 5_200,
            });
            assert!(
                tracker
                    .observe_catalog_sample(6_700, RuleObservation::TerminalDirectoryUnknown, input)
                    .is_err()
            );
            assert!(CatalogRecording::list(&db)?.is_empty());

            connection.execute_batch("DROP TRIGGER fail_idle_finish;")?;
            let expected_end = if restart {
                drop(tracker);
                drop(CatalogRecording::open(&db)?);
                6_000
            } else {
                tracker.recover_catalog_recording()?;
                6_500
            };
            let entries = CatalogRecording::list(&db)?;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, id);
            assert_eq!(entries[0].ended_at_utc_ms, expected_end);
        }
        Ok(())
    }

    /// 他ソースの使用権を待つ間は観測を延長せず、解放後の新しい操作で区間を開始する。
    #[test]
    fn catalog_tracker_waits_and_reconfirms_when_another_source_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let (mut vscode, _) = CatalogRecording::open_with_status(&db)?;
        let path = if cfg!(windows) {
            r"C:\TimeInlay-test\A.txt"
        } else {
            "/tmp/TimeInlay-test/A.txt"
        };
        let target = RecordingTarget {
            source: RecordingSource::Vscode,
            key: Some(path.to_owned()),
            project_id: None,
            unassigned_reason: Some(UnassignedReason::ConflictingRules),
        };
        vscode.begin(&target, 1_000)?;
        vscode.checkpoint(2_500)?;
        let (terminal, _) =
            CatalogRecording::open_with_status_for_source(&db, RecordingSource::Terminal)?;
        let mut tracker = Tracker::new_catalog(terminal);
        confirm_terminal(&mut tracker, 2_700, false)?;
        confirm_terminal(&mut tracker, 2_900, true)?;
        assert!(tracker.active.is_none());
        assert!(tracker.catalog_recovery.is_none());
        vscode.finish_at_checkpoint()?;

        confirm_terminal(&mut tracker, 3_000, false)?;
        assert!(tracker.active.is_none());
        confirm_terminal(&mut tracker, 3_200, true)?;
        confirm_terminal(&mut tracker, 4_400, false)?;
        tracker.disconnect()?;
        let records = CatalogRecording::list(&db)?;
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].ended_at_utc_ms, 2_500);
        assert_eq!(records[1].target.source, RecordingSource::Terminal);
        assert_eq!(
            (records[1].started_at_utc_ms, records[1].ended_at_utc_ms),
            (3_200, 4_400)
        );
        Ok(())
    }

    /// 失敗した途中保存の時刻を、後続の観測や失敗した再試行で延ばさずに確定する。
    #[test]
    fn catalog_recovery_keeps_checkpoint_id_and_fixed_end() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let connection = Connection::open(&db)?;

        confirm_terminal(&mut tracker, 1_000, false)?;
        confirm_terminal(&mut tracker, 1_200, true)?;
        confirm_terminal(&mut tracker, 2_100, false)?;
        let id: i64 =
            connection.query_row("SELECT id FROM recording_checkpoint", [], |row| row.get(0))?;
        connection.execute_batch(
            "CREATE TRIGGER fail_checkpoint AFTER UPDATE ON recording_checkpoint
             BEGIN SELECT RAISE(FAIL, '試験用の途中保存失敗'); END;
             CREATE TRIGGER fail_delete AFTER DELETE ON recording_checkpoint
             BEGIN SELECT RAISE(FAIL, '試験用の削除失敗'); END;",
        )?;
        assert!(confirm_terminal(&mut tracker, 3_200, true).is_err());
        assert!(tracker.recover_catalog_recording().is_err());
        assert!(confirm_terminal(&mut tracker, 4_000, true).is_err());
        assert!(tracker.stop(4_800).is_err());
        assert!(tracker.disconnect().is_err());
        assert!(tracker.recover_catalog_recording().is_err());
        assert!(CatalogRecording::list(&db)?.is_empty());
        let saved: (i64, i64) = connection.query_row(
            "SELECT id, last_saved_at_utc_ms FROM recording_checkpoint",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(saved, (id, 2_100));

        connection.execute_batch("DROP TRIGGER fail_checkpoint; DROP TRIGGER fail_delete;")?;
        tracker.recover_catalog_recording()?;
        tracker.recover_catalog_recording()?;
        let entries = CatalogRecording::list(&db)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (
                entries[0].id,
                entries[0].started_at_utc_ms,
                entries[0].ended_at_utc_ms
            ),
            (id, 1_200, 3_200)
        );

        confirm_terminal(&mut tracker, 5_000, true)?;
        confirm_terminal(&mut tracker, 5_500, false)?;
        assert!(tracker.active.is_none());
        confirm_terminal(&mut tracker, 6_000, true)?;
        confirm_terminal(&mut tracker, 7_000, false)?;
        tracker.disconnect()?;
        let entries = CatalogRecording::list(&db)?;
        assert_eq!(entries.len(), 2);
        assert!(entries[1].id > id);
        assert_eq!(
            (entries[1].started_at_utc_ms, entries[1].ended_at_utc_ms),
            (6_000, 7_000)
        );
        Ok(())
    }

    /// 確認が途切れた場合と有効な終了通知を、それぞれの終了時刻で再試行する。
    #[test]
    fn catalog_recovery_uses_only_trusted_finish_time() -> Result<(), Box<dyn std::error::Error>> {
        for (requested, expected) in [
            (None, 2_500),
            (Some(3_200), 3_200),
            (Some(6_500), 2_500),
            (Some(2_300), 2_500),
        ] {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("catalog.sqlite3");
            let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
            let connection = Connection::open(&db)?;
            confirm_terminal(&mut tracker, 1_000, false)?;
            confirm_terminal(&mut tracker, 1_200, true)?;
            confirm_terminal(&mut tracker, 2_500, false)?;
            connection.execute_batch(
                "CREATE TRIGGER fail_finish BEFORE INSERT ON recording_entry
                 BEGIN SELECT RAISE(ABORT, '試験用の確定失敗'); END;",
            )?;
            let result = match requested {
                Some(at) => tracker.stop(at),
                None => tracker.disconnect(),
            };
            assert!(result.is_err());
            assert!(tracker.recover_catalog_recording().is_err());
            connection.execute_batch("DROP TRIGGER fail_finish;")?;
            tracker.recover_catalog_recording()?;
            let entries = CatalogRecording::list(&db)?;
            assert_eq!(entries.len(), 1);
            assert_eq!(
                (
                    entries[0].id,
                    entries[0].started_at_utc_ms,
                    entries[0].ended_at_utc_ms
                ),
                (1, 1_200, expected)
            );
        }
        Ok(())
    }

    /// プロセスを終了した場合は、失敗した観測時刻を次回の計測に引き継がない。
    #[test]
    fn catalog_restart_uses_only_durable_checkpoint() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let connection = Connection::open(&db)?;
        confirm_terminal(&mut tracker, 1_000, false)?;
        confirm_terminal(&mut tracker, 1_200, true)?;
        confirm_terminal(&mut tracker, 2_400, false)?;
        connection.execute_batch(
            "CREATE TRIGGER fail_checkpoint AFTER UPDATE ON recording_checkpoint
             BEGIN SELECT RAISE(FAIL, '試験用の途中保存失敗'); END;",
        )?;
        assert!(confirm_terminal(&mut tracker, 3_100, false).is_err());
        drop(tracker);
        let recorder = CatalogRecording::open(&db)?;
        let entries = CatalogRecording::list(&db)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (
                entries[0].id,
                entries[0].started_at_utc_ms,
                entries[0].ended_at_utc_ms
            ),
            (1, 1_200, 2_400)
        );
        drop(recorder);
        drop(CatalogRecording::open(&db)?);
        assert_eq!(CatalogRecording::list(&db)?, entries);
        Ok(())
    }

    /// 開始時の書き込みが直るまで待ち、検証だけでは途中保存とID発行を残さない。
    #[test]
    fn catalog_recovery_checks_failed_begin_without_persisting_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let connection = Connection::open(&db)?;
        connection.execute_batch(
            "CREATE TRIGGER fail_begin AFTER INSERT ON recording_checkpoint
             BEGIN SELECT RAISE(FAIL, '試験用の開始失敗'); END;",
        )?;
        confirm_terminal(&mut tracker, 1_000, false)?;
        assert!(confirm_terminal(&mut tracker, 1_200, true).is_err());
        assert!(tracker.recover_catalog_recording().is_err());
        let checkpoint_exists = || {
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM recording_checkpoint)",
                [],
                |row| row.get::<_, bool>(0),
            )
        };
        assert!(!checkpoint_exists()?);
        connection.execute_batch("DROP TRIGGER fail_begin;")?;
        tracker.recover_catalog_recording()?;
        assert!(!checkpoint_exists()?);
        assert!(CatalogRecording::list(&db)?.is_empty());
        confirm_terminal(&mut tracker, 2_000, true)?;
        assert!(!checkpoint_exists()?);
        confirm_terminal(&mut tracker, 2_430, true)?;
        assert!(checkpoint_exists()?);

        connection.execute_batch(
            "CREATE TRIGGER fail_checkpoint BEFORE UPDATE ON recording_checkpoint
             BEGIN SELECT RAISE(ABORT, '試験用の途中保存失敗'); END;",
        )?;
        assert!(confirm_terminal(&mut tracker, 3_200, false).is_err());
        tracker.recover_catalog_recording()?;
        assert!(!checkpoint_exists()?);
        assert!(CatalogRecording::list(&db)?.is_empty());
        Ok(())
    }

    /// 活動区間の開始に失敗していない場合でも、復旧には書き込み用トランザクションを必要とする。
    #[cfg(windows)]
    #[test]
    fn inactive_recovery_requires_write_access() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let (storage, _) = CatalogRecording::open_with_status(&db)?;
        let mut tracker = Tracker::new_catalog(storage);
        let connection = Connection::open(&db)?;
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        let error = tracker
            .recover_catalog_recording()
            .expect_err("試験用の書き込み競合を検出する");
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        connection.execute_batch("ROLLBACK;")?;
        tracker.recover_catalog_recording()?;
        Ok(())
    }

    /// ディレクトリだけ不明な区間を未分類として確定し、観測断と既知の対象外は計上しない。
    #[test]
    fn records_unclassified_until_the_last_confirmed_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("test.sqlite3");
        let mut tracker = Tracker::new(
            Storage::open(&db)?,
            dir.path().join("A.txt"),
            dir.path().join("B.txt"),
        );
        let unclassified = Observation::Resolved(Target::Unclassified);

        tracker.update_session(1_000, 1, false, false)?;
        tracker.observe(1_100, 1, &unclassified)?;
        assert!(tracker.active.is_none());
        tracker.activity(1_500, 1)?;
        tracker.observe(2_500, 1, &unclassified)?;
        tracker.observe(3_000, 1, &Observation::Unavailable)?;
        tracker.observe(4_000, 1, &Observation::Outside)?;
        tracker.stop(5_000)?;

        let entries = Storage::list(&db)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].target, Target::Unclassified);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (1_500, 2_500)
        );
        Ok(())
    }

    /// 登録A→B→対象外だけを操作し、区間とIDが別々に確定することを検証する。
    #[test]
    fn records_only_registered_files_in_separate_intervals()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("test.sqlite3");
        let file_a = dir.path().join("A.txt");
        let file_b = dir.path().join("B.txt");
        let mut tracker = Tracker::new(Storage::open(&db)?, file_a.clone(), file_b.clone());

        tracker.observe(1_000, 0, &Observation::Unavailable)?;
        tracker.observe(3_000, 0, &Observation::File(file_a))?;
        assert!(Storage::list(&db)?.is_empty());
        tracker.observe(4_000, 0, &Observation::File(file_b))?;
        tracker.observe(5_000, 0, &Observation::File(dir.path().join("b.txt")))?;
        tracker.observe(6_000, 0, &Observation::Outside)?;
        tracker.stop(7_000)?;

        let entries = Storage::list(&db)?;
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].id, entries[1].id);
        assert_eq!(entries[0].target, Target::A);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (3_000, 4_000)
        );
        assert_eq!(entries[1].target, Target::B);
        assert_eq!(
            (entries[1].started_at_utc_ms, entries[1].ended_at_utc_ms),
            (4_000, 5_000)
        );
        Ok(())
    }

    /// 同じファイルでも観測の空白をまたがず、切断後は最終確認までしか残さない。
    #[test]
    fn does_not_fill_observation_gaps() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("test.sqlite3");
        let file_a = dir.path().join("A.txt");
        let observed = Observation::File(file_a.clone());
        let mut tracker = Tracker::new(Storage::open(&db)?, file_a, dir.path().join("B.txt"));

        tracker.observe(1_000, 0, &observed)?;
        tracker.observe(2_000, 0, &observed)?;
        tracker.observe(5_000, 0, &observed)?;
        tracker.observe(6_000, 0, &observed)?;
        tracker.disconnect()?;

        let entries = Storage::list(&db)?;
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (1_000, 2_000)
        );
        assert_eq!(
            (entries[1].started_at_utc_ms, entries[1].ended_at_utc_ms),
            (5_000, 6_000)
        );
        Ok(())
    }

    /// ロック中・スリープ中の操作と古い通知を捨て、復帰後の操作まで開始を待つ。
    #[test]
    fn resumes_only_after_both_suspensions_clear_and_fresh_activity_arrives()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("test.sqlite3");
        let a = dir.path().join("A.txt");
        let b = dir.path().join("B.txt");
        let mut tracker = Tracker::new(Storage::open(&db)?, a.clone(), b.clone());
        let file_a = Observation::File(a);
        let file_b = Observation::File(b);

        tracker.observe(1_000, 0, &file_a)?;
        tracker.observe(2_000, 0, &file_a)?;
        tracker.update_session(2_500, 1, true, false)?;
        tracker.update_session(3_000, 2, true, true)?;
        tracker.update_session(4_000, 3, false, true)?;
        tracker.update_session(4_100, 3, false, false)?;
        tracker.observe(4_200, 3, &file_a)?;
        tracker.activity(4_300, 3)?;
        assert!(tracker.active.is_none());
        tracker.update_session(5_000, 4, false, false)?;
        tracker.observe(5_400, 0, &file_a)?;
        tracker.activity(5_600, 3)?;
        tracker.observe(6_000, 4, &file_b)?;
        tracker.observe(7_000, 4, &file_b)?;
        assert!(tracker.active.is_none());
        tracker.activity(7_500, 4)?;
        tracker.update_session(8_000, 2, true, true)?;
        tracker.observe(8_200, 3, &file_a)?;
        tracker.stop(9_000)?;

        let entries = Storage::list(&db)?;
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].id, entries[1].id);
        assert_eq!(
            (
                &entries[0].target,
                entries[0].started_at_utc_ms,
                entries[0].ended_at_utc_ms
            ),
            (&Target::A, 1_000, 2_500)
        );
        assert_eq!(
            (
                &entries[1].target,
                entries[1].started_at_utc_ms,
                entries[1].ended_at_utc_ms
            ),
            (&Target::B, 7_500, 9_000)
        );
        Ok(())
    }

    /// 操作が先でも対象確認まで待ち、途切れや古くなった確認を次の区間に流用しない。
    #[test]
    fn does_not_reuse_evidence_after_an_observation_gap() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("test.sqlite3");
        let a = dir.path().join("A.txt");
        let mut tracker = Tracker::new(Storage::open(&db)?, a.clone(), dir.path().join("B.txt"));
        let file_a = Observation::File(a);

        tracker.observe(1_000, 0, &file_a)?;
        tracker.observe(2_000, 0, &file_a)?;
        tracker.update_session(5_000, 1, true, false)?;
        tracker.update_session(5_500, 2, false, false)?;
        tracker.observe(6_000, 2, &file_a)?;
        tracker.activity(8_600, 2)?;
        assert!(tracker.active.is_none());
        tracker.observe(8_700, 2, &Observation::Unavailable)?;
        tracker.observe(8_800, 2, &file_a)?;
        assert!(tracker.active.is_none());
        tracker.observe(8_900, 2, &Observation::Outside)?;
        tracker.activity(9_000, 2)?;
        assert!(tracker.active.is_none());
        tracker.observe(9_100, 2, &file_a)?;
        tracker.stop(10_200)?;

        let entries = Storage::list(&db)?;
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (1_000, 2_000)
        );
        assert_eq!(
            (entries[1].started_at_utc_ms, entries[1].ended_at_utc_ms),
            (9_100, 10_200)
        );
        Ok(())
    }
}

//! 確認済みのChromeとの接続から、既存の案件DBへ文書の作業時間を保存する。

use std::env;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use timeinlay_prototype::recording_control::desktop_waiting;
use timeinlay_prototype::recording_status::{CatalogRecorderHealth, CatalogStatusPublisher};
use timeinlay_prototype::recordings::{CatalogRecording, RecordingSource};
use timeinlay_prototype::report_preferences::read_idle_threshold_seconds;
use timeinlay_prototype::tracking::{Observation, Tracker};

use super::activity::{WindowActivity, WindowInput};
use super::protocol::{self, Request, Response};
use super::{
    ChromeObserver, Incoming, REPLY_TIMEOUT, SAMPLE_INTERVAL, observation_for, utc_millis,
};

const STORAGE_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const DESKTOP_WAIT_LIMIT: Duration = Duration::from_secs(25);
const STORAGE_ERROR: &str = "記録を保存できないため、Chromeの案件計測を停止しました。";
const CATALOG_ERROR: &str = "TimeInlayの案件データベースを確認できませんでした。";
const START_ERROR: &str = "Chromeの案件計測を開始できませんでした。TimeInlayを起動し、保存先と計測状態を確認してください。";
const LINK_ERROR: &str = "Chrome拡張との案件計測の通信を確認できませんでした。";

/// 計測を閉じる契機を、停止の応答を返せる終了と連携断とで区別する。
enum End {
    Stop,
    Disconnected,
    LinkError(&'static str),
}

impl End {
    /// 制御通知だけを終了契機として採用する。照会の応答では計測を止めない。
    fn from_message(message: &Incoming) -> Option<Self> {
        match message {
            Incoming::Browser(Response::Stop {}) => Some(Self::Stop),
            Incoming::BrowserClosed => Some(Self::Disconnected),
            Incoming::InvalidMessage | Incoming::Browser(Response::StartCatalog { .. }) => {
                Some(Self::LinkError(LINK_ERROR))
            }
            _ => None,
        }
    }

    /// 停止を要求された場合は状態を解除し、連携が途切れた場合は終了理由を残す。
    fn health(&self) -> CatalogRecorderHealth {
        match self {
            Self::Stop => CatalogRecorderHealth::Disconnected,
            Self::Disconnected | Self::LinkError(_) => CatalogRecorderHealth::ConnectionLost,
        }
    }

    /// 確定後または記録開始前の停止を、案件計測の終了として応答する。
    fn reply(self, output: &mut impl Write) -> Result<(), &'static str> {
        match self {
            Self::Stop => protocol::write_request(output, &Request::CatalogStopped {})
                .map_err(|_| "Chromeに案件計測の終了を通知できませんでした。"),
            Self::Disconnected => Ok(()),
            Self::LinkError(error) => Err(error),
        }
    }
}

/// 一回の照会に失敗した要因を保持し、保存異常だけは接続を維持して再試行する。
enum RoundError {
    Storage,
    Connection(&'static str),
}

impl From<rusqlite::Error> for RoundError {
    /// SQLiteの失敗はパスや文書IDを含めず、計測を休止する要因として扱う。
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

/// 案件DBの使用権と入力の照合、明示状態の通知を一つの接続で管理する。
struct CatalogSession {
    tracker: Tracker,
    activity: WindowActivity,
    publisher: CatalogStatusPublisher,
    started: Instant,
    started_at_utc_ms: i64,
    recovering: bool,
    changes: Arc<AtomicU64>,
}

/// 最初のOS確認と、文書・入力の確認を失効させる通知の世代を一緒に持つ。
struct CatalogSample {
    before: Option<WindowInput>,
    deadline: Instant,
    generation: u64,
}

impl CatalogSession {
    /// 既存の案件DBへ接続し、起動時に保存された無操作時間を取り込む。
    fn new(path: &Path, changes: Arc<AtomicU64>) -> Result<Self, &'static str> {
        let seconds = read_idle_threshold_seconds(path)?;
        let activity = WindowActivity::with_idle_threshold_seconds(seconds).ok_or(START_ERROR)?;
        let started_at_utc_ms = utc_millis()?;
        let started = Instant::now();
        let (recording, publisher) =
            CatalogRecording::open_connected_source(path, RecordingSource::Chrome).map_err(
                |error| {
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) {
                        "すでに別の接続が案件を計測しています。"
                    } else {
                        START_ERROR
                    }
                },
            )?;
        Ok(Self {
            tracker: Tracker::new_catalog(recording),
            activity,
            publisher,
            started,
            started_at_utc_ms,
            recovering: false,
            changes,
        })
    }

    /// 固定時刻の調整を避け、最初のUTCと単調時計から照会の時刻を求める。
    fn observed_at(&self, confirmed: Instant) -> i64 {
        let elapsed_ms =
            i64::try_from(confirmed.duration_since(self.started).as_millis()).unwrap_or(i64::MAX);
        self.started_at_utc_ms.saturating_add(elapsed_ms)
    }

    /// OSで明示された停止を優先し、それ以外は照会の状態を記録する。
    fn publish_observation(
        &mut self,
        observer: &ChromeObserver,
        fallback: Option<CatalogRecorderHealth>,
    ) -> Result<(), RoundError> {
        let health = observer.stopped_health().map_err(RoundError::Connection)?;
        if let Some(health) = health.or(fallback) {
            self.publisher.publish(health);
        }
        Ok(())
    }

    /// 照会前後で同じChrome前面を確かめ、期限と照会番号が一致した応答だけを採用する。
    fn round(
        &mut self,
        observer: &mut ChromeObserver,
        responses: &Receiver<Incoming>,
        output: &mut impl Write,
        sequence: u64,
    ) -> Result<Option<End>, RoundError> {
        if self.tracker.catalog_shutdown_requested()? {
            return Ok(Some(End::Stop));
        }
        let requested = Instant::now();
        let deadline = requested + REPLY_TIMEOUT;
        let next = requested + SAMPLE_INTERVAL;
        let generation = self.changes.load(Ordering::Acquire);
        let before = observer.sample().map_err(RoundError::Connection)?;
        let sample = CatalogSample {
            before,
            deadline,
            generation,
        };
        if before.is_none() {
            self.activity.invalidate(&mut self.tracker)?;
            self.publish_observation(observer, None)?;
        }
        if protocol::write_request(output, &Request::Sample { sequence }).is_err() {
            return Ok(Some(End::Disconnected));
        }
        let mut pending = true;
        loop {
            let current_deadline = if pending { deadline } else { next };
            let incoming =
                responses.recv_timeout(current_deadline.saturating_duration_since(Instant::now()));
            let message = match incoming {
                Ok(message) => message,
                Err(RecvTimeoutError::Disconnected) => return Ok(Some(End::Disconnected)),
                Err(RecvTimeoutError::Timeout) if pending => {
                    self.activity.invalidate(&mut self.tracker)?;
                    self.publish_observation(
                        observer,
                        Some(CatalogRecorderHealth::ConnectionError),
                    )?;
                    pending = false;
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => return Ok(None),
            };
            if let Some(end) = End::from_message(&message) {
                return Ok(Some(end));
            }
            // キューに通知が続く場合も、次のラウンドと終了要求を長時間待たせない。
            if Instant::now() >= next {
                self.activity.invalidate(&mut self.tracker)?;
                return Ok(None);
            }
            match message {
                Incoming::WindowChanged | Incoming::Browser(Response::Invalidated {}) => {
                    self.activity.invalidate(&mut self.tracker)?;
                    self.publish_observation(observer, None)?;
                    pending = false;
                }
                Incoming::Browser(response) if pending && Instant::now() < deadline => {
                    if let Some(observation) =
                        observation_for(response, sequence).map_err(RoundError::Connection)?
                    {
                        if self.tracker.catalog_shutdown_requested()? {
                            return Ok(Some(End::Stop));
                        }
                        if let Some(end) = self.confirm(observer, &sample, observation)? {
                            return Ok(Some(end));
                        }
                        pending = false;
                    }
                }
                Incoming::Browser(_) if pending => {
                    self.activity.invalidate(&mut self.tracker)?;
                    self.publish_observation(
                        observer,
                        Some(CatalogRecorderHealth::ConnectionError),
                    )?;
                    pending = false;
                }
                _ => {}
            }
        }
    }

    /// 照会前に確認できた入力だけを使い、照会中の前面切替や入力で開始しない。
    fn confirm(
        &mut self,
        observer: &mut ChromeObserver,
        sample: &CatalogSample,
        observation: Observation,
    ) -> Result<Option<End>, RoundError> {
        let after = if sample.before.is_some() {
            observer.sample().map_err(RoundError::Connection)?
        } else {
            None
        };
        if self.tracker.catalog_shutdown_requested()? {
            return Ok(Some(End::Stop));
        }
        let health = self.confirm_observation(sample, after, observation)?;
        self.publish_observation(observer, Some(health))?;
        Ok(None)
    }

    /// 後段の照会中に境界通知を受けた場合は、旧対象の途中保存を延ばす前に閉じる。
    fn confirm_observation(
        &mut self,
        sample: &CatalogSample,
        after: Option<WindowInput>,
        observation: Observation,
    ) -> rusqlite::Result<CatalogRecorderHealth> {
        let confirmed = Instant::now();
        if self.changes.load(Ordering::Acquire) != sample.generation {
            self.activity.invalidate(&mut self.tracker)?;
            return Ok(CatalogRecorderHealth::Healthy);
        }
        if confirmed >= sample.deadline {
            self.activity.invalidate(&mut self.tracker)?;
            return Ok(CatalogRecorderHealth::ConnectionError);
        }
        let at_utc_ms = self.observed_at(confirmed);
        // 文書の観測不能は届いた応答なので、通信異常ではなく次の照合を待つ。
        self.activity.confirm_catalog(
            &mut self.tracker,
            at_utc_ms,
            confirmed,
            sample.before,
            after,
            observation,
        )
    }

    /// 保存エラーの間は新しい観測を送らず、停止通知または保存の復旧を待つ。
    fn wait_for_recovery(
        &mut self,
        observer: &ChromeObserver,
        responses: &Receiver<Incoming>,
    ) -> Option<End> {
        self.recovering = true;
        self.publisher.publish(CatalogRecorderHealth::StorageError);
        loop {
            if let Some(end) = receive_stop(responses, STORAGE_RETRY_INTERVAL) {
                return Some(end);
            }
            if let Err(error) = observer.stopped_health() {
                return Some(End::LinkError(error));
            }
            if matches!(self.tracker.catalog_shutdown_requested(), Ok(true)) {
                return Some(End::Stop);
            }
            if self.tracker.recover_catalog_recording().is_err() {
                continue;
            }
            self.activity.clear_input();
            self.recovering = false;
            if let Some(end) = receive_stop(responses, Duration::ZERO) {
                return Some(end);
            }
            let health = match observer.stopped_health() {
                Ok(health) => health.unwrap_or(CatalogRecorderHealth::Healthy),
                Err(error) => return Some(End::LinkError(error)),
            };
            match self.tracker.catalog_shutdown_requested() {
                Ok(true) => return Some(End::Stop),
                Ok(false) => {}
                Err(_) => {
                    self.recovering = true;
                    continue;
                }
            }
            self.publisher.publish_recovered(health);
            return None;
        }
    }

    /// 確認できた区間だけを確定し、使用権を解放してから停止の成功を通知する。
    fn finish(mut self, end: End, output: &mut impl Write) -> Result<(), &'static str> {
        if !self.recovering && self.tracker.disconnect().is_err() {
            self.recovering = true;
            self.publisher.publish(CatalogRecorderHealth::StorageError);
        }
        if self.recovering && self.tracker.recover_catalog_recording().is_err() {
            return Err(STORAGE_ERROR);
        }
        self.publisher.publish_recovered(end.health());
        drop(self.tracker);
        end.reply(output)
    }
}

/// Chromeのプロセスを照合した後にのみ、案件計測を開始する。
pub(super) fn record(
    observer: &mut ChromeObserver,
    responses: &Receiver<Incoming>,
    output: &mut impl Write,
    wait_for_desktop: bool,
    changes: Arc<AtomicU64>,
) -> Result<(), &'static str> {
    let local_app_data = catalog_directory().ok_or(CATALOG_ERROR)?;
    if wait_for_desktop {
        let path = catalog_path(&local_app_data)?;
        let deadline = Instant::now() + DESKTOP_WAIT_LIMIT;
        let end = await_desktop(&path, responses, deadline, || {
            observer.stopped_health().map(|_| ())
        })?;
        if let Some(end) = end {
            return end.reply(output);
        }
    }
    let path = existing_catalog_path(&local_app_data)?;
    let mut session = CatalogSession::new(&path, changes)?;
    if protocol::write_request(output, &Request::CatalogReady {}).is_err() {
        return session.finish(End::Disconnected, output);
    }
    for sequence in 2.. {
        let end = match session.round(observer, responses, output, sequence) {
            Ok(end) => end,
            Err(RoundError::Connection(error)) => Some(End::LinkError(error)),
            Err(RoundError::Storage) => session.wait_for_recovery(observer, responses),
        };
        if let Some(end) = end {
            return session.finish(end, output);
        }
    }
    session.finish(End::Stop, output)
}

/// 起動時に本体が未稼働の場合だけ、案件DBを開かずに停止と本体の起動を待つ。
fn await_desktop(
    database: &Path,
    responses: &Receiver<Incoming>,
    deadline: Instant,
    mut check_link: impl FnMut() -> Result<(), &'static str>,
) -> Result<Option<End>, &'static str> {
    const WAIT_ERROR: &str = "TimeInlay本体の起動を確認できませんでした。本体を起動してください。";
    loop {
        if let Some(end) = receive_stop(responses, Duration::ZERO) {
            return Ok(Some(end));
        }
        check_link()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(WAIT_ERROR);
        }
        if !desktop_waiting(database).map_err(|_| WAIT_ERROR)? {
            return Ok(None);
        }
        if let Some(end) = receive_stop(responses, remaining.min(SAMPLE_INTERVAL)) {
            return Ok(Some(end));
        }
    }
}

/// 実行しているOSのTauriアプリデータ格納先を指定する。
fn catalog_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    return env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    env::home_dir().map(|home| home.join("Library/Application Support"))
}

/// アプリの既定保存先の案件DBだけを待機と計測の候補にする。
fn catalog_path(local_app_data: &Path) -> Result<PathBuf, &'static str> {
    if !local_app_data.is_absolute() {
        return Err(CATALOG_ERROR);
    }
    Ok(local_app_data
        .join("com.timeinlay.report")
        .join("timeinlay.sqlite3"))
}

/// 本体が接続を受け付けたあとも、未作成のDBへは計測を書き込まない。
fn existing_catalog_path(local_app_data: &Path) -> Result<PathBuf, &'static str> {
    let path = catalog_path(local_app_data)?;
    if !path.is_file() {
        return Err(CATALOG_ERROR);
    }
    Ok(path)
}

/// 保存中に届いた応答を捨て、待ち時間内の停止・通信断だけを受け取る。
fn receive_stop(responses: &Receiver<Incoming>, timeout: Duration) -> Option<End> {
    let deadline = Instant::now() + timeout;
    // 受信枠と読取スレッドで待機している通知を確認する。
    let mut queued = 9;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if queued == 0 {
                return None;
            }
            queued -= 1;
        }
        match responses.recv_timeout(remaining) {
            Ok(message) => {
                if let Some(end) = End::from_message(&message) {
                    return Some(end);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Some(End::Disconnected),
            Err(RecvTimeoutError::Timeout) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    //! 架空の文書と前面の時刻だけを使い、隔離した案件DBに保存した結果を検証する。

    use timeinlay_prototype::projects::{
        ProjectCatalog, ProjectInput, ProjectStatus, RuleInput, RuleTarget,
    };
    use timeinlay_prototype::recording_status::{
        CatalogRecordingStatus, read_catalog_recording_snapshot,
    };
    use timeinlay_prototype::report_preferences::save_application_settings;
    use timeinlay_prototype::storage::{GoogleDocument, GoogleDocumentService};

    use super::*;

    /// アプリの既定保存先が未作成なら何も作らず、候補のベースは絶対パスに限る。
    #[test]
    fn opens_only_existing_application_catalog() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        assert_eq!(existing_catalog_path(directory.path()), Err(CATALOG_ERROR));
        assert_eq!(
            existing_catalog_path(Path::new("relative")),
            Err(CATALOG_ERROR)
        );
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);
        let data_path = directory.path().join("com.timeinlay.report");
        std::fs::create_dir(&data_path)?;
        let database = data_path.join("timeinlay.sqlite3");
        drop(ProjectCatalog::open(&database)?);
        assert_eq!(existing_catalog_path(directory.path())?, database);
        Ok(())
    }

    /// 本体未起動でDBを作成せず、期限と拡張からの停止で待機を打ち切る。
    #[test]
    fn desktop_wait_respects_timeout_and_stop_without_catalog()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = catalog_path(directory.path())?;
        let (sender, responses) = std::sync::mpsc::sync_channel(1);
        let delayed = await_desktop(
            &database,
            &responses,
            Instant::now() + Duration::from_millis(10),
            || Ok(()),
        );
        assert!(delayed.is_err());
        sender.send(Incoming::Browser(Response::Stop {}))?;
        let stopped = await_desktop(
            &database,
            &responses,
            Instant::now() + Duration::from_secs(1),
            || Ok(()),
        )?;
        assert!(matches!(stopped, Some(End::Stop)));
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);
        Ok(())
    }

    /// 同じNative Messaging接続の待機中に、本体が公開した使用権を確認する。
    #[test]
    fn desktop_wait_observes_a_later_desktop() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("未作成.sqlite3");
        let (_sender, responses) = std::sync::mpsc::sync_channel(1);
        let mut checks = 0;
        let mut lease = None;
        let ready = await_desktop(
            &database,
            &responses,
            Instant::now() + Duration::from_secs(3),
            || {
                checks += 1;
                if checks == 2 {
                    lease = Some(timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)
                        .map_err(|_| "試験用の本体を公開できませんでした。")?);
                }
                Ok(())
            },
        )?;
        assert!(ready.is_none());
        assert_eq!(checks, 2);
        assert!(lease.is_some());
        assert!(!database.exists());
        Ok(())
    }

    /// 文書種別、同じ前面での新しい入力、案件に保存した無操作時間を確認する。
    #[test]
    fn stores_only_confirmed_matching_google_documents() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("test.sqlite3");
        let mut catalog = ProjectCatalog::open(&database)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "試験用の案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        let a = GoogleDocument::new(GoogleDocumentService::Sheets, "Trial_Case_One")
            .ok_or("試験用の文書を作成できませんでした。")?;
        let b = GoogleDocument::new(GoogleDocumentService::Slides, "Trial_Case_One")
            .ok_or("試験用の文書を作成できませんでした。")?;
        let outside = GoogleDocument::new(GoogleDocumentService::Docs, "Trial_Case_One")
            .ok_or("試験用の文書を作成できませんでした。")?;
        for document in [&a, &b] {
            catalog.save_rule(RuleInput {
                id: None,
                project_id: project.id,
                target: RuleTarget::GoogleDocument {
                    service: document.service(),
                    document_id: document.document_id().to_owned(),
                },
            })?;
        }
        save_application_settings(&database, "UTC", Some(2))?;
        drop(catalog);
        let _desktop =
            timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)?;
        let mut session = CatalogSession::new(&database, Arc::new(AtomicU64::new(0)))?;
        let status = read_catalog_recording_snapshot(&database)?;
        assert_eq!(
            status.for_source(Some(RecordingSource::Chrome)),
            CatalogRecordingStatus::Waiting
        );
        assert_eq!(
            status.for_source(Some(RecordingSource::Vscode)),
            CatalogRecordingStatus::NotConnected
        );
        assert!(CatalogRecording::open_with_status(&database).is_ok());

        for (at, first_generation, second_generation, first_input, second_input, document) in [
            (1_000, 1, 1, 950, 950, &a),
            (1_500, 1, 1, 1_450, 1_450, &a),
            (2_500, 1, 1, 1_450, 1_450, &a),
            (3_500, 1, 1, 1_450, 1_450, &a),
            (3_600, 1, 1, 3_580, 3_580, &outside),
            (4_100, 1, 1, 4_080, 4_080, &outside),
            (4_500, 1, 1, 4_450, 4_450, &b),
            (5_000, 1, 2, 4_980, 4_990, &b),
            (5_500, 2, 2, 5_450, 5_450, &b),
            (6_000, 2, 2, 5_450, 5_970, &b),
            (6_500, 2, 2, 5_970, 5_970, &b),
            (7_000, 2, 2, 6_970, 6_970, &b),
            (8_100, 2, 2, 6_970, 6_970, &b),
        ] {
            let confirmed_at = Instant::now();
            let before = window(at, confirmed_at, first_generation, first_input);
            let after = window(at, confirmed_at, second_generation, second_input);
            session.activity.confirm_catalog(
                &mut session.tracker,
                at,
                confirmed_at,
                before,
                after,
                Observation::GoogleDocument(document.clone()),
            )?;
        }
        let confirmed_at = Instant::now();
        let sample = window(8_500, confirmed_at, 2, 8_490);
        session.activity.confirm_catalog(
            &mut session.tracker,
            8_500,
            confirmed_at,
            sample,
            sample,
            Observation::Outside,
        )?;
        let mut stop_reply = Vec::new();
        session.finish(End::Stop, &mut stop_reply)?;
        assert_eq!(&stop_reply[4..], br#"{"kind":"catalog_stopped"}"#);

        let records = CatalogRecording::list(&database)?;
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|record| record.target.project_id == Some(project.id)
                    && record.target.source == RecordingSource::Chrome)
        );
        assert_ne!(records[0].id, records[1].id);
        let ranges: Vec<_> = records
            .iter()
            .map(|record| {
                (
                    record.target.key.as_deref(),
                    record.started_at_utc_ms,
                    record.ended_at_utc_ms,
                )
            })
            .collect();
        assert_eq!(
            ranges,
            [
                (Some("sheets:Trial_Case_One"), 1_500, 3_450),
                (Some("slides:Trial_Case_One"), 7_000, 8_100),
            ]
        );
        Ok(())
    }

    /// 前面と入力の確認を、試験の固定時刻と通知世代から作る。
    fn window(at: i64, sampled_at: Instant, generation: u64, tick: u32) -> Option<WindowInput> {
        Some(WindowInput {
            window_id: 1,
            generation,
            tick,
            age_ms: at as u32 - tick,
            sampled_at,
        })
    }

    /// 照会不能の応答で待機へ戻り、期限を過ぎた応答では通信異常を保つ。
    #[test]
    fn distinguishes_an_unavailable_tab_from_a_late_response()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("catalog.sqlite3");
        drop(ProjectCatalog::open(&database)?);
        let _desktop =
            timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)?;
        let mut session = CatalogSession::new(&database, Arc::new(AtomicU64::new(0)))?;
        let requested = Instant::now();
        let input = window(1_000, Instant::now(), 1, 950);
        let sample = CatalogSample {
            before: input,
            deadline: requested + Duration::from_secs(30),
            generation: 0,
        };
        session
            .publisher
            .publish(CatalogRecorderHealth::ConnectionError);
        let health = session.confirm_observation(&sample, input, Observation::Unavailable)?;
        session.publisher.publish(health);
        assert_eq!(
            read_catalog_recording_snapshot(&database)?.for_source(Some(RecordingSource::Chrome)),
            CatalogRecordingStatus::Waiting
        );

        let expired = CatalogSample {
            deadline: requested,
            ..sample
        };
        let health = session.confirm_observation(&expired, input, Observation::Unavailable)?;
        assert_eq!(health, CatalogRecorderHealth::ConnectionError);
        assert!(CatalogRecording::list(&database)?.is_empty());
        Ok(())
    }

    /// 同じChrome窓で後段のOS照会中にタブが変わった場合は、直前の保存時刻までで閉じる。
    #[test]
    fn tab_change_during_os_confirmation_keeps_the_previous_checkpoint()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("catalog.sqlite3");
        let mut catalog = ProjectCatalog::open(&database)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "架空の案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        let document = GoogleDocument::new(GoogleDocumentService::Docs, "Window_Change")
            .ok_or("試験用の文書を作成できませんでした。")?;
        catalog.save_rule(RuleInput {
            id: None,
            project_id: project.id,
            target: RuleTarget::GoogleDocument {
                service: document.service(),
                document_id: document.document_id().to_owned(),
            },
        })?;
        drop(catalog);
        let _desktop =
            timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)?;
        let changes = Arc::new(AtomicU64::new(0));
        let mut session = CatalogSession::new(&database, Arc::clone(&changes))?;
        let observation = || Observation::GoogleDocument(document.clone());
        for (at, tick) in [(1_000, 950), (1_500, 1_450), (2_500, 2_450)] {
            let confirmed_at = Instant::now();
            let sample = window(at, confirmed_at, 1, tick);
            session.activity.confirm_catalog(
                &mut session.tracker,
                at,
                confirmed_at,
                sample,
                sample,
                observation(),
            )?;
        }
        let requested = Instant::now();
        let before = window(3_000, requested, 1, 2_950);
        let sample = CatalogSample {
            before,
            deadline: requested + REPLY_TIMEOUT,
            generation: changes.load(Ordering::Acquire),
        };
        session.started_at_utc_ms = 3_000;
        // 受信キューの空きに関係なく、読取側では既に切替を確認している。
        Incoming::Browser(Response::Invalidated {}).invalidate_observation(&changes);
        session.confirm_observation(&sample, before, observation())?;

        let records = CatalogRecording::list(&database)?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].started_at_utc_ms, 1_500);
        assert_eq!(records[0].ended_at_utc_ms, 2_500);
        Ok(())
    }

    /// 停止時に確定が失敗すれば、成功応答を送らず途中保存と保存異常を残す。
    #[test]
    fn failing_exit_never_reports_catalog_stopped() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("test.sqlite3");
        drop(ProjectCatalog::open(&database)?);
        let _desktop =
            timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)?;
        let mut session = CatalogSession::new(&database, Arc::new(AtomicU64::new(0)))?;
        let connection = rusqlite::Connection::open(&database)?;
        connection.execute_batch(
            "INSERT INTO recording_checkpoint (source, target_key, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms)
             VALUES ('chrome', 'docs:Trial_Failure', 'conflicting_rules', 3000, 4500);
             CREATE TRIGGER fail_finish BEFORE INSERT ON recording_entry
             BEGIN SELECT RAISE(ABORT, '試験用の確定失敗'); END;",
        )?;
        session.recovering = true;
        session
            .publisher
            .publish(CatalogRecorderHealth::StorageError);
        let mut output = Vec::new();
        assert_eq!(session.finish(End::Stop, &mut output), Err(STORAGE_ERROR));
        assert!(output.is_empty());
        assert!(CatalogRecording::list(&database)?.is_empty());
        assert_eq!(
            read_catalog_recording_snapshot(&database)?.for_source(Some(RecordingSource::Chrome)),
            CatalogRecordingStatus::StorageError
        );
        Ok(())
    }
}

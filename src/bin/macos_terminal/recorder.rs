//! macOSの観測ヘルパーを管理し、設定を適用して標準Terminalの区間を案件DBへ保存する。

use std::env;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use timeinlay_prototype::input_activity::{InputGate, InputSample};
use timeinlay_prototype::recording_status::{
    CatalogRecorderHealth as Health, CatalogStatusPublisher, report_recording_configuration,
};
use timeinlay_prototype::recordings::{CatalogRecording, RecordingSource, TerminalSessionKey};
use timeinlay_prototype::report_preferences::read_idle_threshold_seconds;
use timeinlay_prototype::target_rules::{RuleObservation, validate_local_path};
use timeinlay_prototype::tracking::Tracker;

use super::protocol::{self, Event};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_millis(450);
const RETRY_INTERVAL: Duration = Duration::from_millis(500);
const START_ERROR: &str = "標準Terminalの案件計測を開始できませんでした。";
const OBSERVATION_ERROR: &str = "標準Terminalとの連携が途切れました。";
const SAVE_ERROR: &str = "作業記録を確定できませんでした。保存先を確認してください。";
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(number: i32, handler: extern "C" fn(i32)) -> usize;
}

/// 端末からの終了要求ではI/Oを行わず、計測ループが確定してから終了する。
extern "C" fn request_stop(_number: i32) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

/// macOSのSIGINTとSIGTERMで接続を閉じる前に、最後の途中保存を確定できるようにする。
fn install_stop_handler() -> Result<(), &'static str> {
    // SAFETY: macOSのsignal ABIを使い、ハンドラーではアトミックなフラグだけを変更する。
    let registered = unsafe { [signal(2, request_stop), signal(15, request_stop)] };
    if registered.contains(&usize::MAX) {
        return Err(START_ERROR);
    }
    std::thread::Builder::new()
        .spawn(|| {
            let mut byte = [0];
            if io::stdin()
                .lock()
                .read(&mut byte)
                .is_ok_and(|count| count > 0)
            {
                STOP_REQUESTED.store(true, Ordering::Relaxed);
            }
        })
        .map_err(|_| START_ERROR)?;
    Ok(())
}

/// 観測プロセス、シーケンス付きの照会を送る側と、サイズ制限付きの読み取りを保持する。
struct Observer {
    child: Child,
    input: ChildStdin,
    events: Receiver<io::Result<ReceivedEvent>>,
    revision: Arc<AtomicU64>,
}

/// 受信時刻と通知の世代を保持し、保存待ちの間の経過や切替を標本に含めない。
struct ReceivedEvent {
    event: Event,
    at: Instant,
    revision: u64,
}

impl ReceivedEvent {
    /// 切替通知は、キューへの送信が待たされる場合も先に旧標本を失効させる。
    fn new(event: Event, at: Instant, revision: &AtomicU64) -> Self {
        let revision = if matches!(event, Event::Changed {}) {
            revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
        } else {
            revision.load(Ordering::Acquire)
        };
        Self {
            event,
            at,
            revision,
        }
    }
}

impl Observer {
    /// 同一フォルダーの専用ヘルパー以外は起動せず、OS観測は親子間のパイプに閉じる。
    fn start(helper: &Path) -> Result<Self, &'static str> {
        let mut child = Command::new(helper)
            .arg("--catalog-stream")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| START_ERROR)?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            terminate(&mut child);
            return Err(START_ERROR);
        };
        let (sender, events) = mpsc::sync_channel(8);
        let revision = Arc::new(AtomicU64::new(0));
        let notifications = Arc::clone(&revision);
        if std::thread::Builder::new()
            .spawn(move || {
                let mut output = BufReader::new(output);
                loop {
                    match protocol::read_event(&mut output) {
                        Ok(Some(event)) => {
                            let event = ReceivedEvent::new(event, Instant::now(), &notifications);
                            if sender.send(Ok(event)).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {
                            notifications.fetch_add(1, Ordering::AcqRel);
                            break;
                        }
                        Err(error) => {
                            notifications.fetch_add(1, Ordering::AcqRel);
                            let _ = sender.send(Err(error));
                            break;
                        }
                    }
                }
            })
            .is_err()
        {
            terminate(&mut child);
            return Err(START_ERROR);
        }
        Ok(Self {
            child,
            input,
            events,
            revision,
        })
    }

    /// 同じ照会の期限内の応答と失効通知だけを取り出す。
    fn receive(
        &self,
        sequence: Option<u64>,
        deadline: Instant,
    ) -> Result<Option<ReceivedEvent>, Fault> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            match self.events.recv_timeout(remaining) {
                Ok(Ok(event)) if event.event.sequence().is_none() => return Ok(Some(event)),
                Ok(Ok(event)) if event.event.sequence() == sequence && event.at < deadline => {
                    return Ok(Some(event));
                }
                Ok(Ok(_)) => {}
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Err(Fault::Connection),
            }
        }
    }
}

impl Drop for Observer {
    /// 計測の終了後はヘルパーと監視も終了させる。
    fn drop(&mut self) {
        terminate(&mut self.child);
    }
}

/// 子プロセスを終了して回収する。観測結果はエラー文に含めない。
fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// 保存と連携の障害を分け、保存だけは同じ状態を再試行する。
enum Fault {
    Connection,
    Storage,
}

impl From<rusqlite::Error> for Fault {
    /// SQLiteの内部情報は出力せず、保存の復旧を待つ。
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

/// 前面観測の世代と入力の比較から、再確認できた区間だけを共通計測器へ渡す。
struct Recording {
    tracker: Tracker,
    publisher: CatalogStatusPublisher,
    generation: Option<u64>,
    gate: InputGate,
    started: Instant,
    started_at_utc_ms: i64,
    recovering: bool,
}

impl Recording {
    /// 観測断で区間の確定と入力基準の破棄を行う。
    fn invalidate(&mut self) -> rusqlite::Result<()> {
        self.tracker.disconnect()?;
        self.generation = None;
        self.gate.reset();
        Ok(())
    }

    /// 計測の起点と単調時計から観測の受信時刻を得る。
    fn observed_at(&self, received_at: Instant) -> i64 {
        let elapsed_ms =
            i64::try_from(received_at.duration_since(self.started).as_millis()).unwrap_or(i64::MAX);
        self.started_at_utc_ms.saturating_add(elapsed_ms)
    }

    /// 計測対象と新しい入力だけを使い、ロックや権限不足は計測とは別の状態で示す。
    fn apply(&mut self, event: Option<Event>, at_utc_ms: i64) -> rusqlite::Result<()> {
        let confirmed = matches!(&event, Some(Event::Sample { .. }));
        let health = match event {
            Some(Event::Sample {
                generation,
                tick,
                age_ms,
                directory,
                session_key,
                ..
            }) => {
                if self.generation != Some(generation) {
                    self.invalidate()?;
                    self.generation = Some(generation);
                }
                let decision = self.gate.confirm(InputSample {
                    at_utc_ms,
                    tick,
                    sampled_age_ms: age_ms,
                    age_ms,
                });
                let observation = match directory
                    .as_deref()
                    .filter(|path| validate_local_path(path))
                {
                    Some(path) => RuleObservation::TerminalDirectory(Path::new(path)),
                    None => RuleObservation::TerminalDirectoryUnknown,
                };
                let session = session_key.as_deref().and_then(TerminalSessionKey::parse);
                self.tracker.observe_catalog_terminal_sample(
                    at_utc_ms,
                    observation,
                    decision,
                    session.as_ref(),
                )?
            }
            Some(Event::Changed {}) => return self.invalidate(),
            Some(Event::Outside { .. }) => Health::Healthy,
            Some(Event::Locked { .. }) => Health::Locked,
            Some(Event::Sleeping { .. }) => Health::Sleeping,
            Some(Event::PermissionDenied { .. }) => Health::PermissionDenied,
            Some(Event::Unavailable { .. }) | None => Health::ConnectionError,
        };
        if !confirmed {
            self.invalidate()?;
        }
        self.publisher.publish(health);
        Ok(())
    }

    /// アプリまたは端末からの停止を確認し、次の照会や区間更新へ進む前に終了する。
    fn stop_requested(&self) -> rusqlite::Result<bool> {
        if STOP_REQUESTED.load(Ordering::Relaxed) {
            return Ok(true);
        }
        self.tracker.catalog_shutdown_requested()
    }

    /// 停止確認の間に切替通知が来た標本は採用せず、採用時刻も受信時点に固定する。
    fn apply_received(
        &mut self,
        received: Option<ReceivedEvent>,
        revision: &AtomicU64,
    ) -> rusqlite::Result<()> {
        let Some(received) = received else {
            return self.apply(None, self.observed_at(Instant::now()));
        };
        let at_utc_ms = self.observed_at(received.at);
        if revision.load(Ordering::Acquire) != received.revision {
            self.invalidate()
        } else {
            self.apply(Some(received.event), at_utc_ms)
        }
    }

    /// 現在の前面を一回照会し、ポーリング間に届く切替も確定処理へ反映する。
    fn sample(&mut self, observer: &mut Observer, sequence: u64) -> Result<bool, Fault> {
        if self.stop_requested()? {
            return Ok(false);
        }
        let requested = Instant::now();
        protocol::write_request(&mut observer.input, sequence).map_err(|_| Fault::Connection)?;
        let event = observer.receive(Some(sequence), requested + REPLY_TIMEOUT)?;
        if self.stop_requested()? {
            return Ok(false);
        }
        self.apply_received(event, &observer.revision)?;
        while let Some(change) = observer.receive(None, requested + SAMPLE_INTERVAL)? {
            self.apply_received(Some(change), &observer.revision)?;
        }
        Ok(true)
    }

    /// 保存が直るまでは結果を更新せず、停止要求や接続断を待ちながら同じ処理だけを再実行する。
    fn recover(&mut self, observer: &Observer) -> Result<bool, Fault> {
        self.recovering = true;
        self.publisher.publish(Health::StorageError);
        loop {
            let until = Instant::now() + RETRY_INTERVAL;
            while observer.receive(None, until)?.is_some() {}
            if matches!(self.stop_requested(), Ok(true)) {
                return Ok(false);
            }
            if self.tracker.recover_catalog_recording().is_err() {
                continue;
            }
            self.generation = None;
            self.gate.reset();
            match self.stop_requested() {
                Ok(true) => return Ok(false),
                Ok(false) => {
                    self.recovering = false;
                    self.publisher.publish_recovered(Health::Healthy);
                    return Ok(true);
                }
                Err(_) => {}
            }
        }
    }

    /// 途中保存を確定してから状態を通知し、以後は書き込み権を保持しない。
    fn finish(mut self, failed_connection: bool) -> Result<(), &'static str> {
        if !self.recovering && self.tracker.disconnect().is_err() {
            self.recovering = true;
            self.publisher.publish(Health::StorageError);
        }
        if self.recovering && self.tracker.recover_catalog_recording().is_err() {
            return Err(SAVE_ERROR);
        }
        let health = if failed_connection {
            Health::ConnectionLost
        } else {
            Health::Disconnected
        };
        self.publisher.publish_recovered(health);
        if failed_connection {
            Err(OBSERVATION_ERROR)
        } else {
            Ok(())
        }
    }
}

/// 既存DBと、配布したヘルパーを使う明示的な起動だけを実行する。
pub(super) fn run() -> Result<(), &'static str> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let [mode, database] = arguments.as_slice() else {
        return Err("実行方法 timeinlay-macos-terminal --catalog <既存の案件DBの絶対パス>");
    };
    let path = Path::new(database);
    if mode != "--catalog"
        || !path.is_absolute()
        || !fs::metadata(path).is_ok_and(|data| data.is_file())
    {
        return Err("既存の案件DBを絶対パスで指定してください。");
    }
    install_stop_handler()?;
    let seconds = read_idle_threshold_seconds(path)?;
    let gate = InputGate::with_idle_threshold_seconds(seconds).ok_or(START_ERROR)?;
    let helper = observer_path()?;
    let mut observer = Observer::start(&helper).inspect_err(|_| {
        let _ =
            report_recording_configuration(path, RecordingSource::Terminal, Health::NotConfigured);
    })?;
    let started_at_utc_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| i64::try_from(time.as_millis()).ok())
        .ok_or(START_ERROR)?;
    // DB接続と開始メッセージの出力より前に、UTCと経過時間の基準をそろえる。
    let started = Instant::now();
    let (storage, publisher) = open_recording(path)?;
    let mut output = io::stdout().lock();
    writeln!(output, "標準Terminalの案件計測を開始しました。")
        .and_then(|()| output.flush())
        .map_err(|_| START_ERROR)?;
    drop(output);
    let mut recording = Recording {
        tracker: Tracker::new_catalog(storage),
        publisher,
        generation: None,
        gate,
        started,
        started_at_utc_ms,
        recovering: false,
    };
    for sequence in 1_u64.. {
        let result = match recording.sample(&mut observer, sequence) {
            Err(Fault::Storage) => recording.recover(&observer),
            other => other,
        };
        match result {
            Ok(true) => {}
            Ok(false) => return recording.finish(false),
            Err(_) => {
                let requested = matches!(recording.stop_requested(), Ok(true));
                return recording.finish(!requested);
            }
        }
    }
    recording.finish(false)
}

/// 本体の再起動時に、前の接続が使用権を手放すまでだけ短く待つ。
fn open_recording(path: &Path) -> Result<(CatalogRecording, CatalogStatusPublisher), &'static str> {
    let deadline = Instant::now() + Duration::from_millis(1_500);
    loop {
        match CatalogRecording::open_connected_source(path, RecordingSource::Terminal) {
            Ok(recording) => return Ok(recording),
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline
                    && !STOP_REQUESTED.load(Ordering::Relaxed) =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                return Err(
                    "案件DBに接続できませんでした。保存先と標準Terminalの接続状態を確認してください。",
                );
            }
        }
    }
}

/// この実行ファイルと同じフォルダーの観測ヘルパーを指定する。
fn observer_path() -> Result<PathBuf, &'static str> {
    let executable = env::current_exe().map_err(|_| START_ERROR)?;
    let directory = executable.parent().ok_or(START_ERROR)?;
    Ok(directory.join("timeinlay-terminal-macos-observer"))
}

#[cfg(test)]
mod tests {
    //! OSの実際の操作や権限を変えず、確認済み標本と保存の境界を検証する。

    use timeinlay_prototype::projects::ProjectCatalog;
    use timeinlay_prototype::recording_status::{
        CatalogRecordingStatus, read_catalog_recording_snapshot,
    };
    use timeinlay_prototype::recordings::UnassignedReason;

    use super::*;

    /// 場所だけが不明なら未分類で確定し、ロックの解除と古い操作では再開しない。
    #[test]
    fn records_unknown_directory_only_after_confirmed_fresh_input()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("timeinlay.sqlite3");
        drop(ProjectCatalog::open(&database)?);
        let (storage, publisher) =
            CatalogRecording::open_with_status_for_source(&database, RecordingSource::Terminal)?;
        let mut recording = Recording {
            tracker: Tracker::new_catalog(storage),
            publisher,
            generation: None,
            gate: InputGate::default(),
            started: Instant::now(),
            started_at_utc_ms: 1_000,
            recovering: false,
        };
        for (sequence, generation, at, tick) in [
            (1, 7, 1_000, 950),
            (2, 7, 1_500, 1_490),
            (3, 7, 2_500, 1_490),
        ] {
            recording.apply(
                Some(Event::Sample {
                    sequence,
                    generation,
                    tick,
                    age_ms: at as u32 - tick,
                    directory: None,
                    session_key: Some("5ad37c860b394ca18cf3a6c6437b671b".to_owned()),
                }),
                at,
            )?;
        }
        recording.apply(Some(Event::Locked { sequence: 4 }), 2_700)?;
        assert_eq!(
            read_catalog_recording_snapshot(&database)?.for_source(Some(RecordingSource::Terminal)),
            CatalogRecordingStatus::Locked
        );
        for (sequence, generation, at, tick) in [
            (5, 8, 3_000, 2_900),
            (6, 8, 3_500, 2_900),
            (7, 8, 4_000, 3_980),
            (8, 8, 5_000, 3_980),
        ] {
            recording.apply(
                Some(Event::Sample {
                    sequence,
                    generation,
                    tick,
                    age_ms: at as u32 - tick,
                    directory: None,
                    session_key: Some("5ad37c860b394ca18cf3a6c6437b671b".to_owned()),
                }),
                at,
            )?;
        }
        recording.apply(Some(Event::Unavailable { sequence: 9 }), 5_400)?;
        recording.finish(false)?;
        let records = CatalogRecording::list(&database)?;
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|entry| entry.target.source == RecordingSource::Terminal
                    && entry.target.key.is_none()
                    && entry.target.unassigned_reason
                        == Some(UnassignedReason::UnconfirmedDirectory))
        );
        let unassigned = CatalogRecording::unassigned_history(&database, None)?.records;
        assert!(unassigned[0].terminal_session.is_some());
        assert_eq!(
            unassigned[0].terminal_session,
            unassigned[1].terminal_session
        );
        assert_eq!(
            (records[0].started_at_utc_ms, records[0].ended_at_utc_ms),
            (1_500, 2_500)
        );
        assert_eq!(
            (records[1].started_at_utc_ms, records[1].ended_at_utc_ms),
            (4_000, 5_000)
        );
        Ok(())
    }

    /// 返信を受けた後に切替通知が来ても、最後に採用した受信時刻を越えて保存しない。
    #[test]
    fn discards_a_received_sample_if_a_change_arrives_before_saving()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("timeinlay.sqlite3");
        drop(ProjectCatalog::open(&database)?);
        let (storage, publisher) =
            CatalogRecording::open_with_status_for_source(&database, RecordingSource::Terminal)?;
        let started = Instant::now();
        let mut recording = Recording {
            tracker: Tracker::new_catalog(storage),
            publisher,
            generation: None,
            gate: InputGate::default(),
            started,
            started_at_utc_ms: 0,
            recovering: false,
        };
        let revision = AtomicU64::new(0);
        let received_sample = |sequence, at_ms: u32, tick| {
            ReceivedEvent::new(
                Event::Sample {
                    sequence,
                    generation: 1,
                    tick,
                    age_ms: at_ms - tick,
                    directory: None,
                    session_key: None,
                },
                started + Duration::from_millis(u64::from(at_ms)),
                &revision,
            )
        };
        for (sequence, at_ms, tick) in [(1, 1_000, 950), (2, 1_500, 1_490), (3, 2_500, 1_490)] {
            recording.apply_received(Some(received_sample(sequence, at_ms, tick)), &revision)?;
        }
        let delayed = received_sample(4, 3_100, 1_490);
        let changed = ReceivedEvent::new(
            Event::Changed {},
            started + Duration::from_millis(3_200),
            &revision,
        );
        recording.apply_received(Some(delayed), &revision)?;
        recording.apply_received(Some(changed), &revision)?;
        recording.finish(false)?;
        let records = CatalogRecording::list(&database)?;
        assert_eq!(records.len(), 1);
        assert_eq!(
            (records[0].started_at_utc_ms, records[0].ended_at_utc_ms),
            (1_500, 2_500)
        );
        Ok(())
    }
}

//! 接続されたWindows PowerShellの前面ペインと作業場所を照合し、案件計測へ渡す。

use std::io::{self, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use timeinlay_prototype::input_activity::{InputGate, InputSample};
use timeinlay_prototype::recording_status::{CatalogRecorderHealth, CatalogStatusPublisher};
use timeinlay_prototype::recordings::{CatalogRecording, RecordingSource, TerminalSessionKey};
use timeinlay_prototype::report_preferences::read_idle_threshold_seconds;
use timeinlay_prototype::target_rules::{RuleObservation, validate_local_path};
use timeinlay_prototype::tracking::Tracker;
use timeinlay_prototype::windows_lifecycle::{LifecycleMonitor, LifecycleSnapshot};
use timeinlay_prototype::windows_session::{SessionInput, last_input};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW};

use super::terminal_pairing::{
    FocusedPane, PairingWindow, focused_pane, powershell_path, write_result,
};
use super::terminal_pipe::{CatalogLocation, CatalogReply, CatalogRequest, TerminalPipe};
use super::terminal_tabs::{FocusSubscription, TerminalTabs};

const MAX_CLIENTS: usize = 8;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_millis(1_000);
const POLL_INTERVAL: Duration = Duration::from_millis(30);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const STORAGE_ERROR: &str = "保存できないためWindows Terminalの案件計測を停止しました。";
const CONNECTION_ERROR: &str = "Windows Terminalの前面やセッションを監視できなくなりました。";

/// 接続済みのシェルに対する未応答の照会を保持し、期限を過ぎた応答を使わない。
struct Shell {
    id: u64,
    pipe: TerminalPipe,
    pending: Option<(String, CatalogRequest)>,
}

impl Shell {
    /// 前回の期限切れ応答を破棄し、シェルが応答可能なら新しい照会を送る。
    fn request(&mut self, kind: CatalogRequest) -> Result<Option<String>, &'static str> {
        if let Some((previous, previous_kind)) = &self.pending {
            if self
                .pipe
                .read_catalog_sample(previous, *previous_kind)?
                .is_none()
            {
                return Ok(None);
            }
            self.pending = None;
        }
        let challenge = self.pipe.begin_catalog_sample(kind)?;
        self.pending = Some((challenge.clone(), kind));
        Ok(Some(challenge))
    }

    /// 今回送った照会の完了だけを見て、受信した応答を保留から外す。
    fn reply(
        &mut self,
        challenge: &str,
        request: CatalogRequest,
    ) -> Result<Option<CatalogReply>, &'static str> {
        let received = self.pipe.read_catalog_sample(challenge, request)?;
        if received.is_some() {
            self.pending = None;
        }
        Ok(received)
    }
}

/// 最初の待受けと、利用者が明示的に接続した複数のシェルを保持する。
struct Shells {
    name: String,
    listener: Option<TerminalPipe>,
    clients: Vec<Shell>,
    setup_executable: PathBuf,
    next_id: u64,
}

impl Shells {
    /// 起動ごとに異なる接続先を作る。接続元はWindows標準のPowerShellに限定する。
    fn new() -> Result<Self, &'static str> {
        let name = TerminalPipe::catalog_name()?;
        let listener = TerminalPipe::catalog_listener(&name, true, MAX_CLIENTS as u32)?;
        Ok(Self {
            name,
            listener: Some(listener),
            clients: Vec::new(),
            setup_executable: powershell_path()?,
            next_id: 1,
        })
    }

    /// 切断されたシェルを除き、同じ接続先にさらにシェルを接続できるようにする。
    fn poll(&mut self) -> Result<(), &'static str> {
        self.clients
            .retain(|client| client.pipe.live_peer_is_current());
        if self.clients.len() >= MAX_CLIENTS {
            return Ok(());
        }
        let mut listener = match self.listener.take() {
            Some(listener) => listener,
            None => TerminalPipe::catalog_listener(
                &self.name,
                self.clients.is_empty(),
                MAX_CLIENTS as u32,
            )?,
        };
        match listener.poll_connection(&self.setup_executable) {
            Ok(false) => self.listener = Some(listener),
            Ok(true) => {
                let id = self.next_id;
                self.next_id += 1;
                self.clients.push(Shell {
                    id,
                    pipe: listener,
                    pending: None,
                });
            }
            Err(_) => {}
        }
        Ok(())
    }
}

/// 現在の前面ウィンドウ、選択タブ、入力ペインと通知世代を同じ観測として保持する。
#[derive(PartialEq, Eq)]
struct FocusContext {
    pane: FocusedPane,
    tab: Vec<i32>,
    epoch: u64,
}

impl FocusContext {
    /// 入力先と選択タブを取得し、前面や世代の変化を挟んでいないことを確かめる。
    fn capture(
        tabs: &TerminalTabs,
        focus: &FocusSubscription<'_>,
        foreground: &impl Fn() -> Option<PairingWindow>,
    ) -> Option<Self> {
        let epoch = focus.epoch()?;
        let pane = focused_pane(tabs, foreground)?;
        let window = pane.window();
        let tab = tabs.selected_runtime_id(window.handle, window.process_id)?;
        if focus.epoch() != Some(epoch) || foreground() != Some(window) {
            return None;
        }
        Some(Self { pane, tab, epoch })
    }
}

/// 照会時の入力先と一致した応答だけを計測に渡す。
struct Sample {
    focus: FocusContext,
    shell_id: u64,
    session_key: TerminalSessionKey,
    location: CatalogLocation,
    input: SessionInput,
    confirmed_at: Instant,
}

impl Sample {
    /// 短い中断を挟んで同じ入力先に戻った場合も照会前の標本を採用しない。
    fn matches_lifecycle(&self, requested: LifecycleSnapshot, current: LifecycleSnapshot) -> bool {
        requested == current
            && !current.locked
            && !current.sleeping
            && self.focus.pane.window().generation == current.generation
    }
}

/// 一回の照会の途中で確認したPowerShellからの応答を保持する。
struct PendingProof {
    client_index: usize,
    challenge: String,
    title: String,
    reply: Option<CatalogReply>,
}

/// 現在の入力先に対応するシェルだけを採用し、遅れた応答は次回も使わない。
fn observe(
    tabs: &TerminalTabs,
    focus: &FocusSubscription<'_>,
    foreground: &impl Fn() -> Option<PairingWindow>,
    shells: &mut Shells,
    previous: Option<&Sample>,
) -> Option<Sample> {
    let context = FocusContext::capture(tabs, focus, foreground)?;
    let (shell_id, expected_key) =
        if let Some(previous) = previous.filter(|old| old.focus == context) {
            (previous.shell_id, previous.session_key.clone())
        } else {
            let (id, reply) = query_shells(
                tabs,
                focus,
                foreground,
                &context,
                shells,
                None,
                CatalogRequest::Pair,
            )?;
            (id, reply.session_key)
        };
    let (id, reply) = query_shells(
        tabs,
        focus,
        foreground,
        &context,
        shells,
        Some(shell_id),
        CatalogRequest::Location,
    )?;
    let location = confirm_local_directory(reply.location);
    if matches!(location, CatalogLocation::Unavailable)
        || reply.session_key != expected_key
        || FocusContext::capture(tabs, focus, foreground).as_ref() != Some(&context)
        || !shells
            .clients
            .iter()
            .any(|shell| shell.id == id && shell.pipe.peer_is_current())
    {
        return None;
    }
    let input = last_input()?;
    let confirmed_at = Instant::now();
    Some(Sample {
        focus: context,
        shell_id: id,
        session_key: reply.session_key,
        location,
        input,
        confirmed_at,
    })
}

/// 応答したシェルが現在の入力先に照会値を反映したことを確かめる。
fn query_shells(
    tabs: &TerminalTabs,
    focus: &FocusSubscription<'_>,
    foreground: &impl Fn() -> Option<PairingWindow>,
    context: &FocusContext,
    shells: &mut Shells,
    preferred: Option<u64>,
    request: CatalogRequest,
) -> Option<(u64, CatalogReply)> {
    let window = context.pane.window();
    if focus.epoch() != Some(context.epoch) || foreground() != Some(window) {
        return None;
    }
    let mut proofs = Vec::new();
    for (index, shell) in shells.clients.iter_mut().enumerate() {
        if preferred.is_some_and(|id| id != shell.id) {
            continue;
        }
        match shell.request(request) {
            Ok(Some(challenge)) => proofs.push(PendingProof {
                client_index: index,
                title: format!("TimeInlay-{challenge}"),
                challenge,
                reply: None,
            }),
            Ok(None) => {}
            Err(_) => shell.pipe.disconnect(),
        }
    }
    let deadline = Instant::now() + REPLY_TIMEOUT;
    while !proofs.is_empty()
        && Instant::now() < deadline
        && focus.epoch() == Some(context.epoch)
        && foreground() == Some(window)
    {
        for proof in &mut proofs {
            let shell = &mut shells.clients[proof.client_index];
            if proof.reply.is_none() {
                match shell.reply(&proof.challenge, request) {
                    Ok(Some(reply)) => proof.reply = Some(reply),
                    Ok(None) => continue,
                    Err(_) => {
                        shell.pipe.disconnect();
                        continue;
                    }
                }
            }
            if !tabs.focused_pane_matches_challenge(window.handle, window.process_id, &proof.title)
            {
                continue;
            }
            if FocusContext::capture(tabs, focus, foreground).as_ref() != Some(context)
                || !shell.pipe.peer_is_current()
                || Instant::now() >= deadline
            {
                return None;
            }
            return Some((shell.id, proof.reply.take()?));
        }
        proofs.retain(|proof| {
            shells.clients[proof.client_index]
                .pipe
                .live_peer_is_current()
        });
        thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
    None
}

/// ドライブと実際のディレクトリをWindowsで確認し、正規表記だけを案件判定に渡す。
fn confirm_local_directory(location: CatalogLocation) -> CatalogLocation {
    let CatalogLocation::Directory(path) = location else {
        return location;
    };
    let trusted = (|| {
        let root = path.ancestors().last()?.to_str()?;
        let mut wide = root.encode_utf16().chain([0]).collect::<Vec<_>>();
        if !fixed_drive(&wide) {
            return None;
        }
        let ancestors = path.ancestors().collect::<Vec<_>>();
        for component in ancestors.into_iter().rev() {
            let info = std::fs::symlink_metadata(component).ok()?;
            if !info.is_dir() || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
        }
        let resolved = std::fs::canonicalize(&path).ok()?;
        let normal = resolved.to_str()?.strip_prefix(r"\\?\")?;
        if !validate_local_path(normal) || !resolved.is_dir() {
            return None;
        }
        let root = Path::new(normal).ancestors().last()?.to_str()?;
        wide.clear();
        wide.extend(root.encode_utf16().chain([0]));
        fixed_drive(&wide).then(|| PathBuf::from(normal))
    })();
    trusted.map_or(CatalogLocation::Unavailable, CatalogLocation::Directory)
}

/// ローカル固定ドライブだけを対象にし、ネットワークや名前の別解釈へ進まない。
fn fixed_drive(root: &[u16]) -> bool {
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: 呼び出し元からUTF-16で終端されたルートを渡す。
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

/// 確認済みの対象・入力と、保存エラー中に計測を止める状態を保持する。
struct Recording {
    tracker: Tracker,
    health: CatalogStatusPublisher,
    gate: InputGate,
    previous: Option<Sample>,
    retry_at: Option<Instant>,
    started: Instant,
    started_utc_ms: i64,
}

impl Recording {
    /// 既存の案件DBを開き、保存済みの無操作しきい値を使う。
    fn new(database: &Path) -> Result<Self, &'static str> {
        if !database.is_absolute() || !database.is_file() {
            return Err("既存の案件DBの絶対パスを指定してください。");
        }
        let gate = InputGate::with_idle_threshold_seconds(read_idle_threshold_seconds(database)?)
            .ok_or("案件計測の無操作時間を確認できませんでした。")?;
        let started_utc_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|time| i64::try_from(time.as_millis()).ok())
            .ok_or("計測開始時刻を取得できませんでした。")?;
        // 接続待ちがあっても、UTC換算の二つの基準時刻は同じ時点で取得する。
        let started = Instant::now();
        let deadline = started + Duration::from_millis(1_500);
        let (recording, health) = loop {
            match CatalogRecording::open_connected_source(database, RecordingSource::Terminal) {
                Ok(recording) => break recording,
                Err(error)
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(100))
                }
                Err(_) => {
                    return Err(
                        "Windows Terminalの案件計測を開始できませんでした。案件DBと連携状態を確認してください。",
                    );
                }
            }
        };
        Ok(Self {
            tracker: Tracker::new_catalog(recording),
            health,
            gate,
            previous: None,
            retry_at: None,
            started,
            started_utc_ms,
        })
    }

    /// 照合時刻を単調時計で換算し、対象やOS通知の世代が変わったら入力を確認し直す。
    fn accept(&mut self, sample: Option<Sample>) -> rusqlite::Result<CatalogRecorderHealth> {
        let Some(sample) = sample else {
            if self.previous.take().is_some() {
                self.gate.reset();
                self.tracker.disconnect()?;
            }
            return Ok(CatalogRecorderHealth::Healthy);
        };
        let at_utc_ms = self.started_utc_ms.saturating_add(
            i64::try_from(sample.confirmed_at.duration_since(self.started).as_millis())
                .unwrap_or(i64::MAX),
        );
        if self.previous.as_ref().is_some_and(|old| {
            old.focus != sample.focus
                || old.shell_id != sample.shell_id
                || old.session_key != sample.session_key
                || old.location != sample.location
        }) {
            self.tracker.disconnect()?;
            self.gate.reset();
        }
        let input = self.gate.confirm(InputSample {
            at_utc_ms,
            tick: sample.input.tick,
            sampled_age_ms: sample.input.age_ms,
            age_ms: sample.input.age_ms,
        });
        let target = match &sample.location {
            CatalogLocation::Directory(path) => RuleObservation::TerminalDirectory(path),
            CatalogLocation::Unknown => RuleObservation::TerminalDirectoryUnknown,
            CatalogLocation::Unavailable | CatalogLocation::Paired => RuleObservation::Unavailable,
        };
        let health = self.tracker.observe_catalog_terminal_sample(
            at_utc_ms,
            target,
            input,
            Some(&sample.session_key),
        )?;
        self.previous = Some(sample);
        Ok(health)
    }

    /// 保存エラーが起きた時点から照会を止め、最後の確定を同じIDで再試行する。
    fn pause_for_storage(&mut self) {
        self.previous = None;
        self.gate.reset();
        self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
        self.health.publish(CatalogRecorderHealth::StorageError);
    }

    /// エラーを直せるまでは対象の照会を行わず、復旧後も新しい対象確認と入力を待つ。
    fn recovering(&mut self, state: CatalogRecorderHealth) -> bool {
        let Some(retry_at) = self.retry_at else {
            return false;
        };
        if Instant::now() < retry_at {
            return true;
        }
        if self.tracker.recover_catalog_recording().is_err() {
            self.pause_for_storage();
            return true;
        }
        self.retry_at = None;
        self.health.publish_recovered(state);
        false
    }

    /// 計測を確定し、保存できない場合は終了を成功扱いにしない。
    fn finish(&mut self, state: CatalogRecorderHealth) -> Result<(), &'static str> {
        if self.retry_at.is_some() || self.tracker.disconnect().is_err() {
            self.pause_for_storage();
            self.tracker
                .recover_catalog_recording()
                .map_err(|_| STORAGE_ERROR)?;
        }
        self.health.publish_recovered(state);
        Ok(())
    }
}

/// 取得した直近のOS状態から、計測が停止中の場合の表示を決める。
fn lifecycle_health(state: LifecycleSnapshot) -> CatalogRecorderHealth {
    if state.sleeping {
        CatalogRecorderHealth::Sleeping
    } else if state.locked {
        CatalogRecorderHealth::Locked
    } else {
        CatalogRecorderHealth::Healthy
    }
}

/// 案件DBの停止要求またはこの制御ウィンドウのEnterを受けるまで、接続元を照合する。
pub(super) fn run(
    database: &Path,
    monitor: &LifecycleMonitor,
    foreground: impl Fn() -> Option<PairingWindow>,
) -> Result<(), &'static str> {
    let tabs = TerminalTabs::new().ok_or(CONNECTION_ERROR)?;
    let focus = tabs.watch_focus().ok_or(CONNECTION_ERROR)?;
    let mut shells = Shells::new()?;
    let mut recording = Recording::new(database)?;
    write_result(&shells.name)?;
    write_result(
        "接続するPowerShellで接続スクリプトにこの接続名を指定してください。終了するにはこのウィンドウでEnterを押します。",
    )?;
    let (notify_stop, stop) = mpsc::channel();
    thread::Builder::new()
        .spawn(move || {
            let mut byte = [0];
            if io::stdin()
                .lock()
                .read(&mut byte)
                .is_ok_and(|count| count > 0)
            {
                let _ = notify_stop.send(());
            }
        })
        .map_err(|_| CONNECTION_ERROR)?;
    let result = loop {
        let next_sample = Instant::now() + SAMPLE_INTERVAL;
        if stop.try_recv().is_ok() {
            break Ok(());
        }
        match recording.tracker.catalog_shutdown_requested() {
            Ok(true) => break Ok(()),
            Ok(false) => {}
            Err(_) if recording.retry_at.is_none() => recording.pause_for_storage(),
            Err(_) => {}
        }
        let Some(state) = monitor.snapshot() else {
            break Err(CONNECTION_ERROR);
        };
        let health = lifecycle_health(state);
        if !recording.recovering(health) {
            if let Err(error) = shells.poll() {
                break Err(error);
            }
            let sample = if health == CatalogRecorderHealth::Healthy && !shells.clients.is_empty() {
                let previous = recording.previous.as_ref();
                observe(&tabs, &focus, &foreground, &mut shells, previous)
            } else {
                None
            };
            if stop.try_recv().is_ok() {
                break Ok(());
            }
            match recording.tracker.catalog_shutdown_requested() {
                Ok(true) => break Ok(()),
                Ok(false) => {
                    let sample = sample.filter(|sample| {
                        focus.epoch() == Some(sample.focus.epoch)
                            && foreground() == Some(sample.focus.pane.window())
                    });
                    // 照会と停止確認の後でOS状態を再取得し、その間の切替も採用前に反映する。
                    let Some(current) = monitor.snapshot() else {
                        break Err(CONNECTION_ERROR);
                    };
                    let sample = sample.filter(|sample| sample.matches_lifecycle(state, current));
                    let health = lifecycle_health(current);
                    match recording.accept(sample) {
                        Err(_) => recording.pause_for_storage(),
                        Ok(observed) if health == CatalogRecorderHealth::Healthy => {
                            recording.health.publish(observed)
                        }
                        Ok(_) => recording.health.publish(health),
                    }
                }
                Err(_) => recording.pause_for_storage(),
            }
        }
        let remaining = next_sample.saturating_duration_since(Instant::now());
        match stop.recv_timeout(remaining) {
            Ok(()) => break Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(remaining),
        }
    };
    recording.finish(if result.is_ok() {
        CatalogRecorderHealth::Disconnected
    } else {
        CatalogRecorderHealth::ConnectionLost
    })?;
    result?;
    write_result("Windows Terminalの案件計測を終了しました。")
}

#[cfg(test)]
mod tests {
    //! 固定時刻の入力で、ペイン切替と未分類の確定結果を読み直す。

    use timeinlay_prototype::projects::{
        ProjectCatalog, ProjectInput, ProjectStatus, RuleInput, RuleTarget,
    };

    use super::*;

    /// 同じ計測元のロックで接続を待っても、記録に使うUTC時刻はずれない。
    #[test]
    fn catalog_connection_wait_preserves_utc_anchor() -> Result<(), Box<dyn std::error::Error>> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("fixture.sqlite3");
        drop(ProjectCatalog::open(&database)?);
        let _desktop =
            timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)?;
        let (blocker, _status) =
            CatalogRecording::open_connected_source(&database, RecordingSource::Terminal)?;

        let before = Instant::now();
        let recording = thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(350));
                drop(blocker);
            });
            Recording::new(&database)
        })?;
        assert!(before.elapsed() >= Duration::from_millis(300));
        let projected_utc_ms =
            recording.started_utc_ms + i64::try_from(recording.started.elapsed().as_millis())?;
        let current_utc_ms =
            i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        assert!(projected_utc_ms.abs_diff(current_utc_ms) <= 100);
        Ok(())
    }

    /// 照合済みペインと入力を、試験用の時刻で作成する。
    fn sample(
        start: Instant,
        at_ms: u64,
        pane: i32,
        generation: u64,
        location: CatalogLocation,
    ) -> Option<Sample> {
        Some(Sample {
            focus: FocusContext {
                pane: FocusedPane::fixture(pane, generation),
                tab: vec![pane],
                epoch: u64::from(pane as u32),
            },
            shell_id: u64::from(pane as u32),
            session_key: TerminalSessionKey::from_bytes(u128::from(pane as u32).to_be_bytes()),
            location,
            input: SessionInput {
                tick: (at_ms - 50) as u32,
                age_ms: 50,
                sampled_at: start + Duration::from_millis(at_ms),
            },
            confirmed_at: start + Duration::from_millis(at_ms),
        })
    }

    /// 同じフォルダーでも別ペインでは確認し直し、観測不能中の時間を含めない。
    #[test]
    fn records_current_pane_and_distinguishes_unknown_location()
    -> Result<(), Box<dyn std::error::Error>> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("fixture.sqlite3");
        let mut catalog = ProjectCatalog::open(&database)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "架空の案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        let folder = r"C:\TimeInlayFixture";
        catalog.save_rule(RuleInput {
            id: None,
            project_id: project.id,
            target: RuleTarget::TerminalFolder {
                path: folder.to_owned(),
            },
        })?;
        drop(catalog);
        let _desktop =
            timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)?;
        let mut recording = Recording::new(&database)?;
        recording.started_utc_ms = 0;
        for (pane, range) in [(1, [1_000, 1_500, 2_650]), (2, [2_800, 3_300, 4_450])] {
            for at in range {
                recording.accept(sample(
                    recording.started,
                    at,
                    pane,
                    0,
                    CatalogLocation::Directory(PathBuf::from(folder)),
                ))?;
            }
        }
        recording.accept(None)?;
        for at in [5_000, 5_500, 6_650] {
            recording.accept(sample(
                recording.started,
                at,
                3,
                0,
                CatalogLocation::Directory(PathBuf::from(r"C:\OutsideFixture")),
            ))?;
        }
        for at in [7_000, 7_500, 8_650] {
            recording.accept(sample(
                recording.started,
                at,
                3,
                0,
                CatalogLocation::Unknown,
            ))?;
        }
        recording.finish(CatalogRecorderHealth::Disconnected)?;
        drop(recording);
        let records = CatalogRecording::list(&database)?;
        let newest_first = CatalogRecording::history(&database, None)?.records;
        assert!(newest_first[1].terminal_session.is_none());
        assert!(newest_first[2].terminal_session.is_none());
        assert_eq!(
            newest_first[0].terminal_session,
            Some(TerminalSessionKey::from_bytes(3_u128.to_be_bytes()))
        );
        let ranges: Vec<_> = records
            .iter()
            .map(|record| {
                (
                    record.target.source,
                    record.target.project_id,
                    record.target.key.as_deref(),
                    record.started_at_utc_ms,
                    record.ended_at_utc_ms,
                )
            })
            .collect();
        assert_eq!(
            ranges,
            [
                (
                    RecordingSource::Terminal,
                    Some(project.id),
                    Some(folder),
                    1_500,
                    2_650
                ),
                (
                    RecordingSource::Terminal,
                    Some(project.id),
                    Some(folder),
                    3_300,
                    4_450
                ),
                (RecordingSource::Terminal, None, None, 7_500, 8_650),
            ]
        );
        Ok(())
    }

    /// 解除後に同じペインが見えても、照会中の標本を捨てて次の操作から別区間を開始する。
    #[test]
    fn short_lifecycle_interruptions_close_the_previous_interval()
    -> Result<(), Box<dyn std::error::Error>> {
        let temporary = tempfile::tempdir()?;
        let database = temporary.path().join("fixture.sqlite3");
        drop(ProjectCatalog::open(&database)?);
        let _desktop =
            timeinlay_prototype::recording_control::DesktopRecordingConnection::publish(&database)?;
        let mut recording = Recording::new(&database)?;
        recording.started_utc_ms = 0;
        let before = LifecycleSnapshot::default();
        let resumed = LifecycleSnapshot {
            generation: 2,
            ..before
        };
        for at in [1_000, 1_500, 2_650] {
            let observed = sample(
                recording.started,
                at,
                1,
                before.generation,
                CatalogLocation::Unknown,
            );
            recording.accept(observed.filter(|value| value.matches_lifecycle(before, before)))?;
        }
        let stale = sample(
            recording.started,
            2_900,
            1,
            before.generation,
            CatalogLocation::Unknown,
        );
        let accepted = stale.filter(|value| value.matches_lifecycle(before, resumed));
        assert!(accepted.is_none());
        recording.accept(accepted)?;
        for at in [3_000, 3_500, 4_650] {
            let observed = sample(
                recording.started,
                at,
                1,
                resumed.generation,
                CatalogLocation::Unknown,
            );
            recording.accept(observed.filter(|value| value.matches_lifecycle(resumed, resumed)))?;
        }
        // ラウンドの切れ目でだけ世代が進んだ場合も、直前の区間を継続しない。
        for at in [5_000, 5_500, 6_650] {
            recording.accept(sample(
                recording.started,
                at,
                1,
                4,
                CatalogLocation::Unknown,
            ))?;
        }
        recording.finish(CatalogRecorderHealth::Disconnected)?;
        drop(recording);
        let records = CatalogRecording::list(&database)?;
        let ranges: Vec<_> = records
            .iter()
            .map(|record| (record.started_at_utc_ms, record.ended_at_utc_ms))
            .collect();
        assert_eq!(ranges, [(1_500, 2_650), (3_500, 4_650), (5_500, 6_650)]);
        Ok(())
    }
}

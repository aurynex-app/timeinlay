//! macOS版VS Codeの対象照会を前面・入力の確認で挟み、ファイルまたはCodexの作業フォルダーを記録する。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use timeinlay_prototype::input_activity::InputGate;
use timeinlay_prototype::recording_status::{CatalogRecorderHealth, CatalogStatusPublisher};
use timeinlay_prototype::recordings::CatalogRecording;
use timeinlay_prototype::report_preferences::read_idle_threshold_seconds;
use timeinlay_prototype::target_rules::{RuleObservation, validate_local_path};
use timeinlay_prototype::tracking::Tracker;

use crate::macos_observer::{CodexSurface, MacObserver};
use crate::window_input::WindowInput;
use crate::{notify_desktop_wait, read_message, utc_millis, verify_catalog_file};

const PERIOD: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_millis(350);
const RECOVERY_PERIOD: Duration = Duration::from_millis(500);
const STORAGE_ERROR: &str = "保存できないため計測を停止しました。";
const LINK_ERROR: &str = "VS Codeとの案件計測の通信を確認できませんでした。";

/// VS Codeが返す対象確認に、現在の照会番号以外の文書情報は含めない。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
    File { sequence: u64, path: PathBuf },
    Workspace { sequence: u64, path: PathBuf },
    Outside { sequence: u64 },
    Unavailable { sequence: u64 },
    EditorChanged {},
    Stop,
}

impl Response {
    /// 前面の入力面と一致する種類に限り、別名を除いた通常ファイルまたはフォルダーを返す。
    fn confirmed_path(self, codex: bool) -> Option<PathBuf> {
        let candidate = match self {
            Self::File { path, .. } if !codex => path,
            Self::Workspace { path, .. } if codex => path,
            _ => return None,
        };
        candidate
            .to_str()
            .filter(|path| validate_local_path(path))?;
        let physical = fs::canonicalize(&candidate).ok()?;
        if physical.as_os_str() != candidate.as_os_str() {
            return None;
        }
        let valid = if codex {
            physical.is_dir()
        } else {
            physical.is_file()
        };
        valid.then_some(physical)
    }
}

/// タブまたはOSの状態変化で、照会中の対象を失効させる。
enum Event {
    Response(Response),
    Changed,
    Closed,
    Invalid,
}

/// 明示終了では確定完了を伝え、切断時は連携状態に理由を残す。
enum End {
    Stop,
    AppShutdown,
    Disconnected,
    Connection(&'static str),
}

impl End {
    /// 制御イベント以外の通知は、稼働中の対象照会へ渡す。
    fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::Response(Response::Stop) => Some(Self::Stop),
            Event::Closed => Some(Self::Disconnected),
            Event::Invalid => Some(Self::Connection(LINK_ERROR)),
            _ => None,
        }
    }

    /// 保存が完了した後に参照できる連携状態を返す。
    fn health(&self) -> CatalogRecorderHealth {
        match self {
            Self::Stop | Self::AppShutdown => CatalogRecorderHealth::Disconnected,
            Self::Disconnected | Self::Connection(_) => CatalogRecorderHealth::ConnectionLost,
        }
    }
}

/// 各照会を止めるべき失敗と、保存を再試行できる失敗を区別する。
enum Failure {
    Connection(&'static str),
    Storage,
}

impl From<rusqlite::Error> for Failure {
    /// SQLiteの失敗では新たな区間を作らず、最後の途中保存から復旧する。
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

/// 入力と、その時点でSwiftが同じ窓のCodexと確認した情報を対にする。
#[derive(Clone, Copy)]
struct Foreground {
    input: WindowInput,
    codex: Option<CodexSurface>,
}

impl Foreground {
    fn sample(observer: &mut MacObserver, allow_codex: bool) -> Result<Option<Self>, Failure> {
        let Some(input) = observer.sample().map_err(Failure::Connection)? else {
            return Ok(None);
        };
        let codex = observer.codex();
        // 未対応の拡張に新しい照会を送らず、背面のファイルにも計上しない。
        Ok((allow_codex || codex.is_none()).then_some(Self { input, codex }))
    }

    /// 同じ入力面と世代で照合できた特徴だけを残す。入力時刻は照会前の標本を使う。
    fn confirmed_with(self, after: Self) -> Option<Self> {
        if !self.input.same_window(&after.input) {
            return None;
        }
        let codex = match (self.codex, after.codex) {
            (None, None) => None,
            (Some(before), Some(after)) => Some(CodexSurface {
                prompt: before.prompt && after.prompt,
                generating: before.generating && after.generating,
            }),
            _ => return None,
        };
        Some(Self {
            input: self.input,
            codex,
        })
    }
}

/// 拡張には確認済みの状態名だけを送り、作業フォルダーや指示の内容は含めない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodexStatus {
    Inactive,
    Unconfirmed,
    Ready,
    Recording,
    Generating,
}

impl CodexStatus {
    fn confirmed(health: CatalogRecorderHealth, active: bool, generating: bool) -> Self {
        match health {
            CatalogRecorderHealth::Outside => Self::Inactive,
            CatalogRecorderHealth::Idle => Self::Ready,
            CatalogRecorderHealth::Healthy if !active => Self::Ready,
            CatalogRecorderHealth::Healthy if generating => Self::Generating,
            CatalogRecorderHealth::Healthy => Self::Recording,
            _ => Self::Unconfirmed,
        }
    }

    fn send(self, output: &mut impl Write) -> Result<(), Failure> {
        let state = match self {
            Self::Inactive => "inactive",
            Self::Unconfirmed => "unconfirmed",
            Self::Ready => "ready",
            Self::Recording => "recording",
            Self::Generating => "generating",
        };
        writeln!(output, r#"{{"kind":"codex_status","state":"{state}"}}"#)
            .and_then(|()| output.flush())
            .map_err(|_| Failure::Connection(LINK_ERROR))
    }
}

/// 現在確認しているウィンドウ・対象と、操作を再確認するための基準を保持する。
struct Session {
    tracker: Tracker,
    publisher: CatalogStatusPublisher,
    editor_revision: Arc<AtomicU64>,
    confirmed: Option<(Foreground, PathBuf)>,
    allow_codex: bool,
    notify_codex: bool,
    input: InputGate,
    epoch: Instant,
    started_at: i64,
    recovering: bool,
}

impl Session {
    /// 既存の案件DBへ、同じウィンドウの重複を防ぐ使用権を取得して接続する。
    fn new(
        database: &Path,
        window_key: &str,
        editor_revision: Arc<AtomicU64>,
    ) -> Result<Self, &'static str> {
        let input = InputGate::with_idle_threshold_seconds(read_idle_threshold_seconds(database)?)
            .ok_or("無操作時間の設定を確認できませんでした。")?;
        let started_at = utc_millis()?;
        let epoch = Instant::now();
        let (recording, publisher) =
            CatalogRecording::open_connected_vscode_window(database, window_key)
                .map_err(
                    |_| "案件計測に接続できませんでした。TimeInlayを起動し、保存先と計測状態を確認してください。",
                )?;
        let allow_codex = std::env::var_os("TIMEINLAY_VSCODE_CODEX").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        Ok(Self {
            tracker: Tracker::new_catalog(recording),
            publisher,
            editor_revision,
            confirmed: None,
            allow_codex,
            notify_codex: allow_codex
                && std::env::var_os("TIMEINLAY_VSCODE_CODEX_STATUS").as_deref()
                    == Some(std::ffi::OsStr::new("1")),
            input,
            epoch,
            started_at,
            recovering: false,
        })
    }

    /// 一件ずつ照会し、期限や選択をまたいだ応答を次の確認に使わない。
    fn round(
        &mut self,
        observer: &mut MacObserver,
        events: &Receiver<Event>,
        output: &mut impl Write,
        sequence: u64,
    ) -> Result<Option<End>, Failure> {
        if self.tracker.catalog_shutdown_requested()? {
            return Ok(Some(End::AppShutdown));
        }
        let requested = Instant::now();
        let deadline = requested + REPLY_TIMEOUT;
        let next_round = requested + PERIOD;
        let revision = observer.revision();
        let editor_revision = self.editor_revision.load(Ordering::Acquire);
        let before = Foreground::sample(observer, self.allow_codex)?;
        if before.is_none() {
            self.invalidate()?;
            let health = observer
                .stopped_health()
                .map_err(Failure::Connection)?
                .unwrap_or(CatalogRecorderHealth::Healthy);
            if health != CatalogRecorderHealth::VscodeWindowUnconfirmed {
                self.publisher.publish(health);
            }
        }
        let codex = before.is_some_and(|sample| sample.codex.is_some());
        let kind = if codex { "codex_workspace" } else { "sample" };
        if writeln!(output, r#"{{"kind":"{kind}","sequence":{sequence}}}"#)
            .and_then(|()| output.flush())
            .is_err()
        {
            return Ok(Some(End::Disconnected));
        }
        let mut pending = true;
        let mut status = self.notify_codex.then_some(if codex {
            CodexStatus::Unconfirmed
        } else {
            CodexStatus::Inactive
        });
        loop {
            if !pending && let Some(state) = status.take() {
                state.send(output)?;
            }
            let wait_until = if pending { deadline } else { next_round };
            let wait = wait_until.saturating_duration_since(Instant::now());
            let event = match events.recv_timeout(wait) {
                Ok(event) => event,
                Err(RecvTimeoutError::Disconnected) => return Ok(Some(End::Disconnected)),
                Err(RecvTimeoutError::Timeout) if pending => {
                    self.invalidate()?;
                    self.publish_health(
                        observer,
                        CatalogRecorderHealth::ConnectionError,
                        false,
                        false,
                    )?;
                    pending = false;
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => return Ok(None),
            };
            if let Some(end) = End::from_event(&event) {
                return Ok(Some(end));
            }
            if Instant::now() >= next_round {
                self.invalidate()?;
                return Ok(None);
            }
            match event {
                Event::Changed | Event::Response(Response::EditorChanged {}) => {
                    self.invalidate()?;
                    pending = false;
                }
                Event::Response(
                    response @ (Response::File {
                        sequence: reply, ..
                    }
                    | Response::Workspace {
                        sequence: reply, ..
                    }),
                ) if pending && reply == sequence => {
                    let path = (before.is_some() && Instant::now() < deadline)
                        .then(|| response.confirmed_path(codex))
                        .flatten();
                    let after = if before.is_some() && Instant::now() < deadline {
                        Foreground::sample(observer, self.allow_codex)?
                    } else {
                        None
                    };
                    // OSの照合中に届いたエディターやセッションの変更は、採用前に失効させる。
                    match events.try_recv() {
                        Ok(event) => {
                            if let Some(end) = End::from_event(&event) {
                                return Ok(Some(end));
                            }
                            self.invalidate()?;
                            pending = false;
                            continue;
                        }
                        Err(TryRecvError::Disconnected) => return Ok(Some(End::Disconnected)),
                        Err(TryRecvError::Empty) => {}
                    }
                    if self.tracker.catalog_shutdown_requested()? {
                        return Ok(Some(End::AppShutdown));
                    }
                    let now = Instant::now();
                    let confirmed = before
                        .zip(after)
                        .and_then(|(before, after)| before.confirmed_with(after))
                        .filter(|_| {
                            now < deadline
                                && observer.revision() == revision
                                && self.editor_revision.load(Ordering::Acquire) == editor_revision
                        });
                    let health = if let Some((sample, path)) = confirmed.zip(path) {
                        let health = self.confirm(sample, path, now)?;
                        if let Some(surface) = sample.codex {
                            status = self.notify_codex.then_some(CodexStatus::confirmed(
                                health,
                                self.tracker.has_active_catalog_interval(),
                                surface.generating,
                            ));
                        }
                        health
                    } else {
                        self.invalidate()?;
                        CatalogRecorderHealth::Healthy
                    };
                    self.publish_health(observer, health, true, confirmed.is_some())?;
                    pending = false;
                }
                Event::Response(
                    Response::Outside { sequence: reply }
                    | Response::Unavailable { sequence: reply },
                ) if pending && reply == sequence => {
                    self.invalidate()?;
                    let outside = matches!(event, Event::Response(Response::Outside { .. }));
                    let after = if outside || before.is_some() {
                        Foreground::sample(observer, self.allow_codex)?
                    } else {
                        None
                    };
                    let window_confirmed = Instant::now() < deadline
                        && observer.revision() == revision
                        && self.editor_revision.load(Ordering::Acquire) == editor_revision
                        && before
                            .zip(after)
                            .is_some_and(|(prior, now)| prior.confirmed_with(now).is_some());
                    let health = if window_confirmed && outside {
                        status = self.notify_codex.then_some(CodexStatus::Inactive);
                        CatalogRecorderHealth::Outside
                    } else if window_confirmed && codex {
                        CatalogRecorderHealth::ConnectionError
                    } else {
                        CatalogRecorderHealth::Healthy
                    };
                    self.publish_health(observer, health, false, window_confirmed)?;
                    pending = false;
                }
                _ => {}
            }
        }
    }

    /// OSの停止理由を優先し、前面の同じマーカーを確認した応答だけで保留中の案内を解除する。
    fn publish_health(
        &mut self,
        observer: &MacObserver,
        fallback: CatalogRecorderHealth,
        target_reported: bool,
        window_confirmed: bool,
    ) -> Result<(), Failure> {
        let health = observer
            .stopped_health()
            .map_err(Failure::Connection)?
            .filter(|health| {
                target_reported || *health != CatalogRecorderHealth::VscodeWindowUnconfirmed
            });
        if let Some(health) = health {
            self.publisher.publish(health);
        } else if window_confirmed {
            self.publisher.publish_confirmed_vscode_window(fallback);
        } else {
            self.publisher.publish(fallback);
        }
        Ok(())
    }

    /// 前回と同じ窓・対象を確認した後の操作でだけ開始する。生成待ちは既存の区間を延長できる。
    fn confirm(
        &mut self,
        sample: Foreground,
        path: PathBuf,
        confirmed: Instant,
    ) -> rusqlite::Result<CatalogRecorderHealth> {
        let elapsed =
            i64::try_from(confirmed.duration_since(self.epoch).as_millis()).unwrap_or(i64::MAX);
        let at_utc_ms = self.started_at.saturating_add(elapsed);
        let Some(input) = sample.input.confirmed_input(at_utc_ms, confirmed) else {
            self.invalidate()?;
            return Ok(CatalogRecorderHealth::Healthy);
        };
        if !self.confirmed.as_ref().is_some_and(|(prior, target)| {
            prior.confirmed_with(sample).is_some() && target == &path
        }) {
            self.invalidate()?;
        }
        let observation = if sample.codex.is_some() {
            RuleObservation::VscodeWorkspace(&path)
        } else {
            RuleObservation::VscodeFile(&path)
        };
        let generating = sample.codex.is_some_and(|surface| surface.generating);
        let decision = self.input.confirm_with_activity(input, generating);
        let prompt = sample.codex.is_some_and(|surface| surface.prompt)
            && self
                .confirmed
                .as_ref()
                .is_some_and(|(previous, _)| previous.codex.is_some_and(|surface| surface.prompt));
        let health = if prompt
            && decision.fresh
            && let Some(at) = at_utc_ms.checked_sub(i64::from(input.age_ms))
        {
            self.tracker
                .observe_catalog_input(at_utc_ms, observation, decision, at)?
        } else {
            self.tracker
                .observe_catalog_sample(at_utc_ms, observation, decision)?
        };
        self.confirmed = Some((sample, path));
        Ok(health)
    }

    /// 最後に保存した時刻までで区間を閉じ、新たな前面と入力の確認を待つ。
    fn invalidate(&mut self) -> rusqlite::Result<()> {
        self.confirmed = None;
        self.input.reset();
        self.tracker.disconnect()
    }

    /// 保存が回復するまで入力を破棄し、停止要求は回復中でも受け取る。
    fn recover(&mut self, observer: &MacObserver, events: &Receiver<Event>) -> Option<End> {
        self.recovering = true;
        self.publisher.publish(CatalogRecorderHealth::StorageError);
        let mut retry = Instant::now() + RECOVERY_PERIOD;
        loop {
            let event = events.recv_timeout(retry.saturating_duration_since(Instant::now()));
            match event {
                Ok(event) => {
                    if let Some(end) = End::from_event(&event) {
                        return Some(end);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Some(End::Disconnected),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() < retry {
                continue;
            }
            if let Err(error) = observer.check_connection() {
                return Some(End::Connection(error));
            }
            if matches!(self.tracker.catalog_shutdown_requested(), Ok(true)) {
                return Some(End::AppShutdown);
            }
            if self.tracker.recover_catalog_recording().is_ok() {
                self.confirmed = None;
                self.input.reset();
                self.recovering = false;
                self.publisher
                    .publish_recovered(CatalogRecorderHealth::Healthy);
                return None;
            }
            retry = Instant::now() + RECOVERY_PERIOD;
        }
    }

    /// 区間が確定してDBを解放できてから、アプリ終了に伴う停止を通知する。
    fn finish(mut self, end: End, output: &mut impl Write) -> Result<(), &'static str> {
        if !self.recovering && self.invalidate().is_err() {
            self.recovering = true;
            self.publisher.publish(CatalogRecorderHealth::StorageError);
        }
        if self.recovering {
            self.tracker
                .recover_catalog_recording()
                .map_err(|_| STORAGE_ERROR)?;
        }
        self.publisher.publish_recovered(end.health());
        drop(self.tracker);
        match end {
            End::AppShutdown => writeln!(output, r#"{{"kind":"app_shutdown"}}"#)
                .and_then(|()| output.flush())
                .map_err(|_| LINK_ERROR),
            End::Connection(error) => Err(error),
            _ => Ok(()),
        }
    }
}

/// エディターの境界を保存前に検知できるよう、通知のキューが空く前に世代を進める。
fn send_extension_event(sender: &SyncSender<Event>, revision: &AtomicU64, event: Event) -> bool {
    if matches!(
        event,
        Event::Response(Response::EditorChanged {} | Response::Stop)
            | Event::Closed
            | Event::Invalid
    ) {
        revision.fetch_add(1, Ordering::AcqRel);
    }
    let finished = matches!(event, Event::Closed | Event::Invalid);
    sender.send(event).is_ok() && !finished
}

/// 前面観測の起動元が確認できてからだけ、保存済みの案件DBへの接続を開始する。
pub(super) fn record(
    database: &Path,
    app_pid: u32,
    window_key: &str,
    wait_for_desktop: bool,
) -> Result<(), &'static str> {
    let (sender, events) = mpsc::sync_channel(8);
    let changes = sender.clone();
    let mut observer =
        MacObserver::new(app_pid, ("com.microsoft.VSCode", window_key), move || {
            let _ = changes.try_send(Event::Changed);
        })?;
    observer.require_catalog_safety()?;
    if notify_desktop_wait(database, wait_for_desktop)? {
        return Ok(());
    }
    verify_catalog_file(database)?;
    let editor_revision = Arc::new(AtomicU64::new(0));
    let mut session = Session::new(database, window_key, Arc::clone(&editor_revision))?;
    std::thread::Builder::new()
        .spawn(move || {
            let mut input = io::stdin().lock();
            let mut line = Vec::new();
            loop {
                let event = match read_message(&mut input, &mut line) {
                    Ok(Some(response)) => Event::Response(response),
                    Ok(None) => Event::Closed,
                    Err(_) => Event::Invalid,
                };
                if !send_extension_event(&sender, &editor_revision, event) {
                    break;
                }
            }
        })
        .map_err(|_| LINK_ERROR)?;
    let mut output = io::stdout().lock();
    for sequence in 1..=9_007_199_254_740_991u64 {
        let end = match session.round(&mut observer, &events, &mut output, sequence) {
            Ok(end) => end,
            Err(Failure::Connection(error)) => Some(End::Connection(error)),
            Err(Failure::Storage) => session.recover(&observer, &events),
        };
        if let Some(end) = end {
            return session.finish(end, &mut output);
        }
    }
    session.finish(End::Stop, &mut output)
}

#[cfg(test)]
mod tests {
    //! 架空の前面・操作と一時DBで、入力面の切替、計測の継続、通知の順序を確認する。

    use super::*;
    use timeinlay_prototype::projects::{
        ProjectCatalog, ProjectInput, ProjectStatus, RuleInput, RuleTarget,
    };
    use timeinlay_prototype::recording_control::DesktopRecordingConnection;
    use timeinlay_prototype::recordings::RecordingSource;

    #[test]
    fn accepts_only_the_requested_surface_and_physical_path() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().canonicalize()?;
        let text = folder.join("example.txt");
        fs::write(&text, "")?;
        let alias = folder.join("alias");
        std::os::unix::fs::symlink(&folder, &alias)?;
        let reply = |kind: &str, path: &Path| {
            serde_json::from_value::<Response>(serde_json::json!({
                "kind": kind, "sequence": 1, "path": path
            }))
            .unwrap()
        };
        assert_eq!(
            reply("file", &text).confirmed_path(false).as_ref(),
            Some(&text)
        );
        assert_eq!(
            reply("workspace", &folder).confirmed_path(true).as_ref(),
            Some(&folder)
        );
        assert!(reply("file", &text).confirmed_path(true).is_none());
        assert!(reply("workspace", &folder).confirmed_path(false).is_none());
        assert!(reply("file", &folder).confirmed_path(false).is_none());
        assert!(reply("workspace", &text).confirmed_path(true).is_none());
        assert!(reply("workspace", &alias).confirmed_path(true).is_none());
        assert!(
            reply("workspace", Path::new("relative"))
                .confirmed_path(true)
                .is_none()
        );
        assert!(
            serde_json::from_str::<Response>(
                r#"{"kind":"workspace","sequence":1,"path":"/example","prompt":"unexpected"}"#
            )
            .is_err()
        );
        Ok(())
    }

    /// テスト用のプロジェクトと本体の接続を作り、実際の作業記録とは分離する。
    fn trial(
        folder: &Path,
    ) -> Result<(DesktopRecordingConnection, Session), Box<dyn std::error::Error>> {
        let database = folder.join("trial.sqlite3");
        let mut catalog = ProjectCatalog::open(&database)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "テスト".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        catalog.save_rule(RuleInput {
            id: None,
            project_id: project.id,
            target: RuleTarget::VscodeFolder {
                path: folder.to_str().unwrap().to_owned(),
            },
        })?;
        let desktop = DesktopRecordingConnection::publish(&database)?;
        let mut session = Session::new(&database, &"1".repeat(32), Arc::new(AtomicU64::new(0)))?;
        session.started_at = 0;
        Ok((desktop, session))
    }

    fn chat(epoch: Instant, at: u32, tick: u32, prompt: bool, generating: bool) -> Foreground {
        Foreground {
            input: WindowInput {
                window_id: 1,
                generation: 0,
                tick,
                age_ms: at - tick,
                sampled_at: epoch + Duration::from_millis(u64::from(at)),
            },
            codex: Some(CodexSurface { prompt, generating }),
        }
    }

    #[test]
    fn unsent_input_starts_at_the_first_confirmed_keystroke_and_ends_at_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().canonicalize()?;
        let (_desktop, mut session) = trial(&folder)?;
        for at in (1_000..=7_000).step_by(500) {
            let tick = if at == 1_000 { 900 } else { 1_120 };
            let sample = chat(session.epoch, at, tick, true, false);
            session.confirm(sample, folder.clone(), sample.input.sampled_at)?;
        }
        assert!(!session.tracker.has_active_catalog_interval());
        let records = CatalogRecording::list(&folder.join("trial.sqlite3"))?;
        assert_eq!(records.len(), 1);
        let entry = &records[0];
        assert_eq!(entry.target.source, RecordingSource::Vscode);
        assert!(entry.target.project_id.is_some());
        assert_eq!(entry.target.key.as_deref(), folder.to_str());
        assert_eq!(
            (entry.started_at_utc_ms, entry.ended_at_utc_ms),
            (1_120, 6_120)
        );
        Ok(())
    }

    #[test]
    fn generating_extends_only_an_active_workspace_confirmed_before_and_after()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().canonicalize()?;
        let (_desktop, mut session) = trial(&folder)?;
        for at in (1_000..=13_000).step_by(500) {
            let tick = if at < 2_000 { 500 } else { 2_000 };
            let mut before = chat(session.epoch, at, tick, at <= 2_000, at != 2_000);
            let mut after = before;
            if at == 10_000 {
                // 応答中に生成が止まった場合、最後の途中保存を超えて延長しない。
                after.codex.as_mut().unwrap().generating = false;
            }
            if at >= 10_500 {
                before.input.generation = 1;
                after.input.generation = 1;
            }
            let sample = before.confirmed_with(after).unwrap();
            let health = session.confirm(sample, folder.clone(), sample.input.sampled_at)?;
            let active = session.tracker.has_active_catalog_interval();
            assert_eq!(active, (2_000..10_000).contains(&at));
            let status = CodexStatus::confirmed(health, active, sample.codex.unwrap().generating);
            assert_eq!(
                status,
                match at {
                    2_000 => CodexStatus::Recording,
                    2_500..=9_500 => CodexStatus::Generating,
                    _ => CodexStatus::Ready,
                }
            );
        }
        let records = CatalogRecording::list(&folder.join("trial.sqlite3"))?;
        assert_eq!(records.len(), 1);
        assert_eq!(
            (records[0].started_at_utc_ms, records[0].ended_at_utc_ms),
            (2_000, 9_500)
        );
        Ok(())
    }

    #[test]
    fn rejects_window_frame_or_editor_changes_and_sends_only_status() {
        let before = chat(Instant::now(), 1_000, 900, true, true);
        let mut other = before;
        other.input.window_id += 1;
        assert!(before.confirmed_with(other).is_none());
        other = before;
        other.input.generation += 1;
        assert!(before.confirmed_with(other).is_none());
        other = before;
        other.codex = None;
        assert!(before.confirmed_with(other).is_none());
        assert!(other.confirmed_with(before).is_none());
        assert!(other.confirmed_with(other).is_some());
        let mut out = Vec::new();
        assert!(CodexStatus::Generating.send(&mut out).is_ok());
        assert_eq!(
            out,
            b"{\"kind\":\"codex_status\",\"state\":\"generating\"}\n"
        );
    }

    /// 照会応答がキューを占めていても、後に読み取った切替通知を先に失効判定へ反映する。
    #[test]
    fn editor_change_invalidates_the_reply_before_the_queue_drains() {
        let (sender, events) = mpsc::sync_channel(1);
        let revision = AtomicU64::new(0);
        assert!(send_extension_event(
            &sender,
            &revision,
            Event::Response(Response::Outside { sequence: 1 })
        ));
        let observed_revision = revision.load(Ordering::Acquire);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                send_extension_event(
                    &sender,
                    &revision,
                    Event::Response(Response::EditorChanged {}),
                )
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while revision.load(Ordering::Acquire) == observed_revision && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            let latest_before_drain = revision.load(Ordering::Acquire);
            let first = events.recv_timeout(Duration::from_secs(2));
            let second = events.recv_timeout(Duration::from_secs(2));
            assert!(reader.join().expect("試験の通知スレッドが失敗しました。"));
            assert_eq!(observed_revision, 0);
            assert_eq!(latest_before_drain, 1);
            assert!(matches!(
                first,
                Ok(Event::Response(Response::Outside { sequence: 1 }))
            ));
            assert!(matches!(
                second,
                Ok(Event::Response(Response::EditorChanged {}))
            ));
        });
    }
}

//! Windowsの前面確認と、対応するVS Codeの確認応答を直列に照合する。

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use timeinlay_prototype::input_activity::{InputGate, InputSample, input_age_at_confirmation};
use timeinlay_prototype::recording_status::{CatalogRecorderHealth, CatalogStatusPublisher};
use timeinlay_prototype::target_rules::RuleObservation;
use timeinlay_prototype::tracking::{MAX_OBSERVATION_GAP_MS, Observation, Tracker};
use timeinlay_prototype::windows_lifecycle::{LifecycleMonitor, LifecycleSnapshot};

use crate::windows_foreground::{ForegroundGate, VscodeSurface};
use crate::windows_paths::{self, TrialPaths};
use crate::{read_message, utc_millis};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_millis(350);
const STORAGE_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const SAVE_ERROR: &str = "保存できないため計測を停止しました。";
const LIFECYCLE_ERROR: &str = "Windows のロック・スリープ状態を確認できなくなりました。";

/// 拡張から届く照会番号付きの確認結果、対象切替、終了通知。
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

/// 一回の照会で得られる、対象確認、時間切れ、終了のいずれか。
enum Reply {
    Confirmed(Observation),
    TimedOut,
    Interrupted,
    ConnectionLost,
    Stop,
}

/// 終了時に利用者へ伝える通信と保存のエラーを区別する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingFailure {
    Connection(&'static str),
    Storage(&'static str),
}

impl RecordingFailure {
    /// 計測の使用権を解放する前に公開する終了理由を返す。
    fn health(self) -> CatalogRecorderHealth {
        match self {
            Self::Connection(_) => CatalogRecorderHealth::ConnectionLost,
            Self::Storage(_) => CatalogRecorderHealth::StorageError,
        }
    }

    /// 呼び出し元へ返す日本語のエラーメッセージを得る。
    fn message(self) -> &'static str {
        match self {
            Self::Connection(message) | Self::Storage(message) => message,
        }
    }
}

impl From<rusqlite::Error> for RecordingFailure {
    /// 計測中のSQLiteエラーは、通信状態に関係なく保存失敗として扱う。
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage(SAVE_ERROR)
    }
}

type Received = Result<Option<Response>, &'static str>;
type RecordingResult = Result<CatalogRecorderHealth, RecordingFailure>;

/// 計測を再開できない終了理由。確定処理に失敗しても、この要求を取り消さない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingEnd {
    Stop,
    AppShutdown,
    ConnectionLost,
    ConnectionError(&'static str),
}

impl RecordingEnd {
    /// 成功した終了の状態か、利用者に知らせる元の通信エラーを返す。
    fn result(self) -> RecordingResult {
        match self {
            Self::Stop | Self::AppShutdown => Ok(CatalogRecorderHealth::Disconnected),
            Self::ConnectionLost => Ok(CatalogRecorderHealth::ConnectionLost),
            Self::ConnectionError(message) => Err(RecordingFailure::Connection(message)),
        }
    }

    /// 保存に成功した場合に公開できる終了理由を返す。
    fn health(self) -> CatalogRecorderHealth {
        self.result().unwrap_or_else(RecordingFailure::health)
    }
}

/// 保存待ちの後に照会を再開するか、残った復旧の有無とともに終了するかを表す。
enum RecoveryOutcome {
    Resumed,
    Exit { end: RecordingEnd, recovered: bool },
}

/// 計測側の待機を解除する、拡張の応答または Windows の状態通知。
enum Incoming {
    Editor(Received),
    LifecycleChanged,
}

/// 照会の有効性を判定するため、前面ウィンドウとOS通知の世代を組み合わせる。
#[derive(Clone, Copy, PartialEq, Eq)]
struct WindowContext {
    window_id: usize,
    os_generation: u64,
    focus_generation: u64,
    codex: bool,
}

/// OS 側で照合できた前面と、対応する最後の入力時刻を保持する。
#[derive(Clone, Copy)]
struct EligibleSample {
    context: WindowContext,
    prompt: bool,
    generating: bool,
    same_codex_frame: bool,
    input_tick: u32,
    input_age_ms: u32,
    input_sampled_at: Instant,
}

impl EligibleSample {
    /// 連続した照会の間だけ、同じチャット内の一度の入力先移動を許す。
    /// 照会中のフォーカス変更や、別の画面を経由した復帰は別途棄却する。
    fn continues(self, previous: WindowContext) -> bool {
        if !self.context.codex {
            return self.context == previous;
        }
        self.same_codex_frame
            && previous.codex
            && self.context.window_id == previous.window_id
            && self.context.os_generation == previous.os_generation
            && matches!(
                self.context
                    .focus_generation
                    .checked_sub(previous.focus_generation),
                Some(0 | 1)
            )
    }

    /// 一つの照会を挟む二つの観測では、入力先の変更を一度も許さない。
    fn confirms(self, before: Self) -> bool {
        self.context == before.context && (!before.context.codex || self.same_codex_frame)
    }
}

/// 前面を確認できた時点の入力、または同じエディターでマーカーだけを確認できなかった結果。
#[derive(Clone, Copy)]
enum VscodeForeground {
    Confirmed(EligibleSample),
    UnconfirmedMarker(WindowContext),
}

impl VscodeForeground {
    /// 入力先の種類を識別できたときだけ、対応する照会を選ぶ。
    fn is_codex(self) -> bool {
        match self {
            Self::Confirmed(sample) => sample.context.codex,
            Self::UnconfirmedMarker(context) => context.codex,
        }
    }

    /// マーカーまで照合できた場合に限り、計測に使える観測を返す。
    fn confirmed_sample(self) -> Option<EligibleSample> {
        match self {
            Self::Confirmed(sample) => Some(sample),
            Self::UnconfirmedMarker(_) => None,
        }
    }
}

/// 拡張に伝える状態。計測中の表示はこの接続の保存を確認できた場合だけに限る。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodexStatus {
    Inactive,
    Unconfirmed,
    Ready,
    Recording,
    Generating,
}

impl CodexStatus {
    /// 前後の入力先、対象の照合結果と保存状態から、今のチャットの状態を判定する。
    fn confirmed(
        before: Option<EligibleSample>,
        after: Option<EligibleSample>,
        health: CatalogRecorderHealth,
        active: bool,
    ) -> Self {
        let Some((before, after)) = before
            .zip(after)
            .filter(|(before, after)| before.context.codex && after.confirms(*before))
        else {
            return Self::Unconfirmed;
        };
        match health {
            CatalogRecorderHealth::Outside => Self::Inactive,
            CatalogRecorderHealth::Idle => Self::Ready,
            CatalogRecorderHealth::Healthy if !active => Self::Ready,
            CatalogRecorderHealth::Healthy if before.generating && after.generating => {
                Self::Generating
            }
            CatalogRecorderHealth::Healthy => Self::Recording,
            _ => Self::Unconfirmed,
        }
    }

    /// 入力文字、パス、ウィンドウ名を含めず、固定の状態名だけを拡張に送る。
    fn send(self, output: &mut impl Write) -> Result<(), RecordingFailure> {
        let state = match self {
            Self::Inactive => "inactive",
            Self::Unconfirmed => "unconfirmed",
            Self::Ready => "ready",
            Self::Recording => "recording",
            Self::Generating => "generating",
        };
        writeln!(output, r#"{{"kind":"codex_status","state":"{state}"}}"#)
            .and_then(|()| output.flush())
            .map_err(|_| RecordingFailure::Connection("VS Code に計測状態を通知できませんでした。"))
    }
}

/// 照合に成功したウィンドウと時刻、操作を判断するための前回入力を保持する。
struct ConfirmedWindow {
    context: WindowContext,
    at_utc_ms: i64,
    input_tick: u32,
}

/// 前面を照合し直すたびに、新しい対象確認と操作を待つ世代へ切り替える。
#[derive(Default)]
struct WindowSession {
    generation: u64,
    last: Option<ConfirmedWindow>,
}

impl WindowSession {
    /// 照会の前後で同じ前面を確認した場合だけ、現在の対象と操作を計測側へ渡す。
    fn confirm(
        &mut self,
        tracker: &mut Tracker,
        at_utc_ms: i64,
        before: Option<EligibleSample>,
        after: Option<EligibleSample>,
        observation: Observation,
    ) -> rusqlite::Result<()> {
        let Some(after) =
            after.filter(|after| before.is_some_and(|before| before.context == after.context))
        else {
            return self.invalidate(tracker);
        };
        if matches!(observation, Observation::Unavailable) {
            return self.invalidate(tracker);
        }

        let continued = self.last.as_ref().filter(|last| {
            last.context == after.context
                && at_utc_ms.saturating_sub(last.at_utc_ms) <= MAX_OBSERVATION_GAP_MS
        });
        let (new_activity, input_tick) = if let Some(last) = continued {
            // 32ビットの周回は許し、逆行した値は新しい操作とみなさない。
            let advanced = matches!(
                after.input_tick.wrapping_sub(last.input_tick),
                1..=0x7fff_ffff
            );
            (
                advanced,
                if advanced {
                    after.input_tick
                } else {
                    last.input_tick
                },
            )
        } else {
            self.invalidate(tracker)?;
            self.generation += 1;
            tracker.update_session(at_utc_ms, self.generation, false, false)?;
            (false, after.input_tick)
        };

        tracker.observe(at_utc_ms, self.generation, &observation)?;
        if new_activity && tracker.is_registered(&observation) {
            tracker.activity(at_utc_ms, self.generation)?;
        }
        self.last = Some(ConfirmedWindow {
            context: after.context,
            at_utc_ms,
            input_tick,
        });
        Ok(())
    }

    /// 信頼できた最後の時刻までで区間を確定し、以後は対象と操作を取り直す。
    fn invalidate(&mut self, tracker: &mut Tracker) -> rusqlite::Result<()> {
        tracker.disconnect()?;
        self.last = None;
        Ok(())
    }
}

/// 案件計測の前面と入力の比較を保持し、対象と案件の判定は共通計測へ委ねる。
#[derive(Default)]
struct CatalogSession {
    window: Option<WindowContext>,
    input: InputGate,
}

impl CatalogSession {
    /// 計測を開始する時点の無操作時間を取り込み、対象の確認を待つ。
    fn with_idle_threshold_seconds(idle_threshold_seconds: u32) -> Result<Self, &'static str> {
        let input = InputGate::with_idle_threshold_seconds(idle_threshold_seconds)
            .ok_or("無操作時間の設定を確認できませんでした。設定を見直してください。")?;
        Ok(Self {
            window: None,
            input,
        })
    }

    /// 照会前の入力と照会前後の前面がそろった観測だけを、案件計測に渡す。
    fn confirm(
        &mut self,
        tracker: &mut Tracker,
        at_utc_ms: i64,
        confirmed_at: Instant,
        before: Option<EligibleSample>,
        after: Option<EligibleSample>,
        observation: Observation,
    ) -> rusqlite::Result<Option<CatalogRecorderHealth>> {
        let Some(before) =
            before.filter(|before| after.is_some_and(|after| after.confirms(*before)))
        else {
            self.invalidate(tracker)?;
            return Ok(None);
        };
        let rule_observation = match &observation {
            Observation::File(path) if !before.context.codex => RuleObservation::VscodeFile(path),
            Observation::Workspace(path) if before.context.codex => {
                RuleObservation::VscodeWorkspace(path)
            }
            Observation::Outside => RuleObservation::Outside,
            _ => {
                self.invalidate(tracker)?;
                return Ok(None);
            }
        };
        if !self
            .window
            .is_some_and(|previous| before.continues(previous))
        {
            self.invalidate(tracker)?;
        }
        // 送信前に同じ指示欄を照合し続けた場合だけ、操作時刻を開始候補にする。
        let prompt = self.window == Some(before.context)
            && before.context.codex
            && before.prompt
            && after.is_some_and(|sample| sample.prompt);
        self.window = Some(before.context);
        // 直前の対象確認より前の操作を開始に使わず、入力取得後の経過だけを加える。
        let Some(age_ms) =
            input_age_at_confirmation(before.input_age_ms, before.input_sampled_at, confirmed_at)
        else {
            self.invalidate(tracker)?;
            return Ok(None);
        };
        // 生成の開始・終了をまたぐ照会では無操作時間を通常どおり判定する。
        let generating = before.context.codex
            && before.generating
            && after.is_some_and(|sample| sample.generating);
        let input = self.input.confirm_with_activity(
            InputSample {
                at_utc_ms,
                tick: before.input_tick,
                age_ms,
                sampled_age_ms: before.input_age_ms,
            },
            generating,
        );
        if prompt
            && input.fresh
            && let Some(input_at) = at_utc_ms.checked_sub(i64::from(age_ms))
        {
            tracker
                .observe_catalog_input(at_utc_ms, rule_observation, input, input_at)
                .map(Some)
        } else {
            tracker
                .observe_catalog_sample(at_utc_ms, rule_observation, input)
                .map(Some)
        }
    }

    /// 空白を補完せずに区間を閉じ、復帰後は入力と作業対象を取り直す。
    fn invalidate(&mut self, tracker: &mut Tracker) -> rusqlite::Result<()> {
        tracker.disconnect()?;
        self.reset_confirmation();
        Ok(())
    }

    /// 設定された無操作時間を維持し、前面と入力の確認結果だけを破棄する。
    fn reset_confirmation(&mut self) {
        self.window = None;
        self.input.reset();
    }
}

/// 同じ照会手順で、試験対象または確認済みの案件対象を計測する。
enum Recording<'a> {
    Trial {
        paths: &'a TrialPaths,
        session: WindowSession,
    },
    Catalog {
        session: CatalogSession,
        publisher: CatalogStatusPublisher,
        notify_codex: bool,
    },
}

impl Recording<'_> {
    /// 応答のファイルを、試験の登録対象または案件に使う通常のローカルパスとして照合する。
    fn confirm_path(&self, observation: Observation) -> Observation {
        match self {
            Self::Trial { paths, .. } => paths.confirm(observation),
            Self::Catalog { .. } => windows_paths::confirm_catalog(observation),
        }
    }

    /// 現在の計測に照会前後の確認結果を渡す。
    fn confirm(
        &mut self,
        tracker: &mut Tracker,
        at_utc_ms: i64,
        confirmed_at: Instant,
        before: Option<EligibleSample>,
        after: Option<EligibleSample>,
        observation: Observation,
    ) -> rusqlite::Result<Option<CatalogRecorderHealth>> {
        match self {
            Self::Trial { session, .. } => {
                session.confirm(tracker, at_utc_ms, before, after, observation)?;
                Ok(None)
            }
            Self::Catalog { session, .. } => {
                session.confirm(tracker, at_utc_ms, confirmed_at, before, after, observation)
            }
        }
    }

    /// 通知や応答の途絶で、現在の前面と入力の確認を破棄する。
    fn invalidate(&mut self, tracker: &mut Tracker) -> rusqlite::Result<()> {
        match self {
            Self::Trial { session, .. } => session.invalidate(tracker),
            Self::Catalog { session, .. } => session.invalidate(tracker),
        }
    }

    /// 案件計測の場合だけ、保存DBとは別の場所に連携状態を公開する。
    fn publish(&mut self, health: CatalogRecorderHealth) {
        if let Self::Catalog { publisher, .. } = self {
            publisher.publish(health);
        }
    }

    /// 保存成功後の状態を反映し、次の照会では新しい前面・操作の確認から始める。
    fn publish_recovered(&mut self, health: CatalogRecorderHealth) {
        if let Self::Catalog {
            session, publisher, ..
        } = self
        {
            session.reset_confirmation();
            publisher.publish_recovered(health);
        }
    }

    /// OSで確認済みの停止状態と、照会で得られた接続状態を反映する。
    fn publish_observation(
        &mut self,
        lifecycle: &LifecycleMonitor,
        connection: Option<CatalogRecorderHealth>,
        window_confirmed: bool,
    ) {
        if let Self::Catalog { publisher, .. } = self
            && let Some(snapshot) = lifecycle.snapshot()
        {
            if let Some(health) = stopped_health(snapshot) {
                publisher.publish(health);
            } else if let Some(health) = connection {
                if window_confirmed {
                    publisher.publish_confirmed_vscode_window(health);
                } else {
                    publisher.publish(health);
                }
            }
        }
    }
}

/// OS通知による停止を区別する。両方の通知を受けた場合はスリープを優先する。
fn stopped_health(snapshot: LifecycleSnapshot) -> Option<CatalogRecorderHealth> {
    if snapshot.sleeping {
        Some(CatalogRecorderHealth::Sleeping)
    } else if snapshot.locked {
        Some(CatalogRecorderHealth::Locked)
    } else {
        None
    }
}

/// 前面の同じウィンドウを前後で照合できた場合だけ、その接続状態を返す。
fn confirmed_connection_health(
    before: Option<EligibleSample>,
    after: Option<EligibleSample>,
    observation: &Observation,
) -> Option<CatalogRecorderHealth> {
    let foreground_confirmed = before
        .zip(after)
        .is_some_and(|(before, after)| after.confirms(before));
    foreground_confirmed.then_some(if matches!(observation, Observation::Unavailable) {
        CatalogRecorderHealth::ConnectionError
    } else {
        CatalogRecorderHealth::Healthy
    })
}

/// 拡張の前面ファイル応答と、同じ前面・世代で前後とも確認したマーカー欠落を照合する。
fn window_marker_unconfirmed(
    before: Option<VscodeForeground>,
    after: Option<VscodeForeground>,
    window_focused: bool,
) -> bool {
    window_focused
        && matches!(
            before.zip(after),
            Some((VscodeForeground::UnconfirmedMarker(before), VscodeForeground::UnconfirmedMarker(after)))
                if before == after
        )
}

/// 拡張への照会とOS状態の確認を、試作DBを所有する一つのスレッドで実行する。
pub(crate) fn record(
    tracker: &mut Tracker,
    gate: &ForegroundGate,
    paths: &TrialPaths,
) -> Result<(), &'static str> {
    record_observations(
        tracker,
        gate,
        Recording::Trial {
            paths,
            session: WindowSession::default(),
        },
    )
}

/// VS Codeの前面で確認したファイルを、案件ルールと起動時の無操作時間に従って計測する。
pub(crate) fn record_catalog(
    tracker: &mut Tracker,
    gate: &ForegroundGate,
    idle_threshold_seconds: u32,
    publisher: CatalogStatusPublisher,
) -> Result<(), &'static str> {
    let session = CatalogSession::with_idle_threshold_seconds(idle_threshold_seconds)?;
    let notify_codex = std::env::var_os("TIMEINLAY_VSCODE_CODEX_STATUS").as_deref()
        == Some(std::ffi::OsStr::new("1"));
    record_observations(
        tracker,
        gate,
        Recording::Catalog {
            session,
            publisher,
            notify_codex,
        },
    )
}

/// 試作と案件計測で、照会番号、時間切れ、状態通知の処理を共有する。
fn record_observations(
    tracker: &mut Tracker,
    gate: &ForegroundGate,
    mut recording: Recording<'_>,
) -> Result<(), &'static str> {
    let result = observe(tracker, gate, &mut recording);
    let health = match result {
        Ok(health) => health,
        Err(error) => error.health(),
    };
    recording.publish(health);
    result.map(|_| ()).map_err(RecordingFailure::message)
}

/// 接続中の照会を実行し、最後の終了理由を分類したまま呼び出し元へ渡す。
fn observe(
    tracker: &mut Tracker,
    gate: &ForegroundGate,
    recording: &mut Recording<'_>,
) -> RecordingResult {
    let (sender, events) = mpsc::sync_channel(1);
    let lifecycle_sender = sender.clone();
    let lifecycle = LifecycleMonitor::start(move |_| {
        // 応答で満杯でも、新しい世代は次のネイティブ照合で検出できる。
        let _ = lifecycle_sender.try_send(Incoming::LifecycleChanged);
    })
    .map_err(RecordingFailure::Connection)?;
    start_reader(sender);
    let mut output = io::stdout().lock();
    for sequence in 1_u64.. {
        match observe_once(
            tracker,
            gate,
            recording,
            &lifecycle,
            &events,
            &mut output,
            sequence,
        ) {
            Ok(None) => {}
            Ok(Some(end)) => return finish(tracker, recording, &mut output, end, false),
            Err(RecordingFailure::Connection(error)) => {
                return finish(
                    tracker,
                    recording,
                    &mut output,
                    RecordingEnd::ConnectionError(error),
                    false,
                );
            }
            Err(RecordingFailure::Storage(_)) if matches!(recording, Recording::Catalog { .. }) => {
                recording.publish(CatalogRecorderHealth::StorageError);
                match recover_while_connected(tracker, recording, &lifecycle, &events) {
                    RecoveryOutcome::Resumed => {}
                    RecoveryOutcome::Exit { end, recovered } => {
                        // 直前の復旧で確定できた場合は、終了時に同じ復旧を繰り返さない。
                        if recovered {
                            recording.publish_recovered(end.health());
                        }
                        return finish(tracker, recording, &mut output, end, !recovered);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(CatalogRecorderHealth::Disconnected)
}

/// 照会を一回実行し、終了要求を処理中の保存失敗と混同しないように返す。
fn observe_once(
    tracker: &mut Tracker,
    gate: &ForegroundGate,
    recording: &mut Recording<'_>,
    lifecycle: &LifecycleMonitor,
    events: &Receiver<Incoming>,
    output: &mut impl Write,
    sequence: u64,
) -> Result<Option<RecordingEnd>, RecordingFailure> {
    let started = Instant::now();
    let initial_focus = gate.foreground_focus_generation();
    if app_shutdown_requested(tracker)? {
        return Ok(Some(RecordingEnd::AppShutdown));
    }
    let before = eligible_foreground(gate, lifecycle).map_err(RecordingFailure::Connection)?;
    let before_sample = before.and_then(VscodeForeground::confirmed_sample);
    if before_sample.is_none() {
        recording.invalidate(tracker)?;
        recording.publish_observation(lifecycle, None, false);
    }
    let codex = before.is_some_and(VscodeForeground::is_codex);
    let mut status = if codex {
        CodexStatus::Unconfirmed
    } else {
        CodexStatus::Inactive
    };
    let kind = if codex { "codex_workspace" } else { "sample" };
    writeln!(output, r#"{{"kind":"{kind}","sequence":{sequence}}}"#)
        .and_then(|()| output.flush())
        .map_err(|_| RecordingFailure::Connection("VS Codeに対象を照会できませんでした。"))?;

    match wait_for_reply(events, Some(sequence), REPLY_TIMEOUT)
        .map_err(RecordingFailure::Connection)?
    {
        Reply::Confirmed(observation) => {
            let window_focused = matches!(
                &observation,
                Observation::File(_) | Observation::Workspace(_)
            );
            let observation = if before_sample.is_some() {
                recording.confirm_path(observation)
            } else {
                Observation::Unavailable
            };
            // 最後の照合中や保存直前に通知が来ても、区間をその後まで延ばさない。
            let observed_at = utc_millis().map_err(RecordingFailure::Connection)?;
            let confirmed_at = Instant::now();
            let mut after = if before_sample.is_some() || (before.is_some() && window_focused) {
                eligible_foreground(gate, lifecycle).map_err(RecordingFailure::Connection)?
            } else {
                None
            };
            if started.elapsed() <= SAMPLE_INTERVAL {
                if app_shutdown_requested(tracker)? {
                    return Ok(Some(RecordingEnd::AppShutdown));
                }
                // 前後の照合をまたいで到着した切替や終了を、保存より先に処理する。
                if matches!(recording, Recording::Catalog { .. })
                    && let Some(end) = discard_after_queued_event(events, &mut after)
                {
                    return Ok(Some(end));
                }
                let after_sample = after.and_then(VscodeForeground::confirmed_sample);
                let connection =
                    confirmed_connection_health(before_sample, after_sample, &observation);
                let health = recording.confirm(
                    tracker,
                    observed_at,
                    confirmed_at,
                    before_sample,
                    after_sample,
                    observation,
                )?;
                let health = health.or(connection).unwrap_or_else(|| {
                    if window_marker_unconfirmed(before, after, window_focused) {
                        CatalogRecorderHealth::VscodeWindowUnconfirmed
                    } else {
                        CatalogRecorderHealth::Healthy
                    }
                });
                recording.publish_observation(lifecycle, Some(health), connection.is_some());
                if codex {
                    status = CodexStatus::confirmed(
                        before_sample,
                        after_sample,
                        health,
                        tracker.has_active_catalog_interval(),
                    );
                }
            } else {
                recording.invalidate(tracker)?;
                recording.publish_observation(
                    lifecycle,
                    Some(CatalogRecorderHealth::Healthy),
                    false,
                );
            }
        }
        Reply::TimedOut => {
            recording.invalidate(tracker)?;
            recording.publish_observation(
                lifecycle,
                Some(CatalogRecorderHealth::ConnectionError),
                false,
            );
        }
        Reply::Interrupted => {
            recording.invalidate(tracker)?;
            recording.publish_observation(lifecycle, None, false);
        }
        Reply::Stop => return Ok(Some(RecordingEnd::Stop)),
        Reply::ConnectionLost => return Ok(Some(RecordingEnd::ConnectionLost)),
    }

    if matches!(
        recording,
        Recording::Catalog {
            notify_codex: true,
            ..
        }
    ) {
        status.send(output)?;
    }

    match wait_for_next_sample(events, started, initial_focus, || {
        gate.foreground_focus_generation()
    })
    .map_err(RecordingFailure::Connection)?
    {
        Reply::Stop => return Ok(Some(RecordingEnd::Stop)),
        Reply::ConnectionLost => return Ok(Some(RecordingEnd::ConnectionLost)),
        Reply::Interrupted => {
            recording.invalidate(tracker)?;
            recording.publish_observation(lifecycle, None, false);
        }
        _ => {}
    }
    Ok(None)
}

/// チャット欄に移動したら通常の照会周期を待たずに対象を確認し、短い指示の入力に備える。
/// フォーカス変更自体は操作として渡さず、終了・切替通知も通常どおり優先する。
fn wait_for_next_sample(
    events: &Receiver<Incoming>,
    started: Instant,
    initial_focus: Option<u64>,
    current_focus: impl Fn() -> Option<u64>,
) -> Result<Reply, &'static str> {
    const FOCUS_CHECK: Duration = Duration::from_millis(50);
    loop {
        let remaining = SAMPLE_INTERVAL.saturating_sub(started.elapsed());
        let wait = if initial_focus.is_some() {
            remaining.min(FOCUS_CHECK)
        } else {
            remaining
        };
        match wait_for_reply(events, None, wait)? {
            Reply::TimedOut if wait < remaining && current_focus() == initial_focus => {}
            reply => return Ok(reply),
        }
    }
}

/// 照会を止めたまま保存だけを再試行し、復旧直後に終了要求とOS状態を確認する。
fn recover_while_connected(
    tracker: &mut Tracker,
    recording: &mut Recording<'_>,
    lifecycle: &LifecycleMonitor,
    events: &Receiver<Incoming>,
) -> RecoveryOutcome {
    loop {
        let end = wait_for_storage_retry(events, STORAGE_RETRY_INTERVAL).or_else(|| {
            lifecycle
                .snapshot()
                .is_none()
                .then_some(RecordingEnd::ConnectionError(LIFECYCLE_ERROR))
        });
        if let Some(end) = end {
            return RecoveryOutcome::Exit {
                end,
                recovered: false,
            };
        }
        if matches!(app_shutdown_requested(tracker), Ok(true)) {
            return RecoveryOutcome::Exit {
                end: RecordingEnd::AppShutdown,
                recovered: false,
            };
        }
        if tracker.recover_catalog_recording().is_err() {
            continue;
        }
        let shutdown = app_shutdown_requested(tracker);
        if let Some(end) = queued_recovery_end(events) {
            return RecoveryOutcome::Exit {
                end,
                recovered: true,
            };
        }
        match shutdown {
            Ok(true) => {
                return RecoveryOutcome::Exit {
                    end: RecordingEnd::AppShutdown,
                    recovered: true,
                };
            }
            Err(_) => continue,
            Ok(false) => {}
        }
        let Some(snapshot) = lifecycle.snapshot() else {
            return RecoveryOutcome::Exit {
                end: RecordingEnd::ConnectionError(LIFECYCLE_ERROR),
                recovered: true,
            };
        };
        recording
            .publish_recovered(stopped_health(snapshot).unwrap_or(CatalogRecorderHealth::Healthy));
        return RecoveryOutcome::Resumed;
    }
}

/// 再試行時刻まで以前の応答と切替通知を読み流し、終了だけを早く検出する。
fn wait_for_storage_retry(events: &Receiver<Incoming>, duration: Duration) -> Option<RecordingEnd> {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match events.recv_timeout(remaining) {
            Ok(incoming) => {
                if let Some(end) = recovery_end(incoming) {
                    return Some(end);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Some(RecordingEnd::ConnectionLost),
            Err(RecvTimeoutError::Timeout) => return None,
        }
    }
}

/// DB処理中に受信した終了を確認してから、新しい照会を許可する。
fn queued_recovery_end(events: &Receiver<Incoming>) -> Option<RecordingEnd> {
    // 受信枠と読み取りスレッドの送信待ちを確認し、通知が連続しても待ち続けない。
    for _ in 0..2 {
        match events.try_recv() {
            Ok(incoming) => {
                if let Some(end) = recovery_end(incoming) {
                    return Some(end);
                }
            }
            Err(TryRecvError::Disconnected) => return Some(RecordingEnd::ConnectionLost),
            Err(TryRecvError::Empty) => return None,
        }
    }
    None
}

/// 照会中に届いた通知で、後側の前面確認とマーカーの案内をともに無効にする。
fn discard_after_queued_event(
    events: &Receiver<Incoming>,
    after: &mut Option<VscodeForeground>,
) -> Option<RecordingEnd> {
    match events.try_recv() {
        Ok(incoming) => {
            *after = None;
            recovery_end(incoming)
        }
        Err(TryRecvError::Disconnected) => Some(RecordingEnd::ConnectionLost),
        Err(TryRecvError::Empty) => None,
    }
}

/// 保存待ちの間は終了に関わる通知だけを採用し、対象確認を持ち越さない。
fn recovery_end(incoming: Incoming) -> Option<RecordingEnd> {
    match incoming {
        Incoming::Editor(Ok(Some(Response::Stop))) => Some(RecordingEnd::Stop),
        Incoming::Editor(Ok(None)) => Some(RecordingEnd::ConnectionLost),
        Incoming::Editor(Err(error)) => Some(RecordingEnd::ConnectionError(error)),
        _ => None,
    }
}

/// セッションと前面の照合中にOS通知が入った場合、観測全体を無効とする。
fn eligible_foreground(
    gate: &ForegroundGate,
    lifecycle: &LifecycleMonitor,
) -> Result<Option<VscodeForeground>, &'static str> {
    let before = lifecycle.snapshot().ok_or(LIFECYCLE_ERROR)?;
    if before.locked || before.sleeping {
        return Ok(None);
    }
    let foreground = gate.sample();
    let unconfirmed = gate.unconfirmed_window();
    if foreground.is_none() && unconfirmed.is_none() {
        return Ok(None);
    }
    let after = lifecycle.snapshot().ok_or(LIFECYCLE_ERROR)?;
    if before != after {
        return Ok(None);
    }
    let context = |window_id, focus_generation, codex| WindowContext {
        window_id,
        os_generation: after.generation,
        focus_generation,
        codex,
    };
    Ok(if let Some(foreground) = foreground {
        Some(VscodeForeground::Confirmed(EligibleSample {
            context: context(
                foreground.window_id,
                foreground.focus_generation,
                matches!(foreground.surface, VscodeSurface::Codex { .. }),
            ),
            prompt: matches!(
                foreground.surface,
                VscodeSurface::Codex { prompt: true, .. }
            ),
            generating: matches!(
                foreground.surface,
                VscodeSurface::Codex {
                    generating: true,
                    ..
                }
            ),
            same_codex_frame: matches!(
                foreground.surface,
                VscodeSurface::Codex {
                    same_frame: true,
                    ..
                }
            ),
            input_tick: foreground.input_tick,
            input_age_ms: foreground.input_age_ms,
            input_sampled_at: foreground.input_sampled_at,
        }))
    } else {
        unconfirmed.map(|(window_id, focus_generation, codex)| {
            VscodeForeground::UnconfirmedMarker(context(window_id, focus_generation, codex))
        })
    })
}

/// 標準入力を専用スレッドで読み、照会の時間切れや終了を計測側で扱えるようにする。
fn start_reader(sender: SyncSender<Incoming>) {
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut line = Vec::new();
        loop {
            let next = read_message(&mut input, &mut line);
            let end = !matches!(next, Ok(Some(_)));
            if sender.send(Incoming::Editor(next)).is_err() || end {
                break;
            }
        }
    });
}

/// OSやエディターの切替で待機を打ち切り、現在の照会番号に対応する応答だけを採用する。
fn wait_for_reply(
    receiver: &Receiver<Incoming>,
    expected: Option<u64>,
    duration: Duration,
) -> Result<Reply, &'static str> {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Reply::TimedOut);
        }
        let response = match receiver.recv_timeout(remaining) {
            Ok(Incoming::LifecycleChanged) => return Ok(Reply::Interrupted),
            Ok(Incoming::Editor(Ok(Some(response)))) => response,
            Ok(Incoming::Editor(Ok(None))) | Err(RecvTimeoutError::Disconnected) => {
                return Ok(Reply::ConnectionLost);
            }
            Err(RecvTimeoutError::Timeout) => return Ok(Reply::TimedOut),
            Ok(Incoming::Editor(Err(error))) => return Err(error),
        };
        let (sequence, observation) = match response {
            Response::Stop => return Ok(Reply::Stop),
            Response::EditorChanged {} => return Ok(Reply::Interrupted),
            Response::File { sequence, path } if path.is_absolute() => {
                (sequence, Observation::File(path))
            }
            Response::Workspace { sequence, path } if path.is_absolute() => {
                (sequence, Observation::Workspace(path))
            }
            Response::File { sequence, .. }
            | Response::Workspace { sequence, .. }
            | Response::Unavailable { sequence } => (sequence, Observation::Unavailable),
            Response::Outside { sequence } => (sequence, Observation::Outside),
        };
        if expected == Some(sequence) {
            return Ok(if Instant::now() < deadline {
                Reply::Confirmed(observation)
            } else {
                Reply::TimedOut
            });
        }
    }
}

/// 終了要求は確認できたときだけ採用し、DBを読めない間は保存異常として扱う。
fn app_shutdown_requested(tracker: &Tracker) -> Result<bool, RecordingFailure> {
    tracker
        .catalog_shutdown_requested()
        .map_err(|_| RecordingFailure::Storage("アプリからの終了要求を確認できませんでした。"))
}

/// 終了を取り消さずに区間を確定し、必要なら固定した保存を一度だけ再試行する。
fn finish(
    tracker: &mut Tracker,
    recording: &mut Recording<'_>,
    output: &mut impl Write,
    end: RecordingEnd,
    recovery_pending: bool,
) -> RecordingResult {
    if recovery_pending {
        tracker.recover_catalog_recording()?;
        recording.publish_recovered(end.health());
    } else if let Err(error) = tracker.disconnect() {
        if !matches!(recording, Recording::Catalog { .. })
            || !matches!(end, RecordingEnd::Stop | RecordingEnd::AppShutdown)
        {
            return Err(error.into());
        }
        recording.publish(CatalogRecorderHealth::StorageError);
        tracker.recover_catalog_recording()?;
        recording.publish_recovered(end.health());
    }
    if end == RecordingEnd::AppShutdown {
        let _ = writeln!(output, r#"{{"kind":"app_shutdown"}}"#).and_then(|()| output.flush());
    }
    end.result()
}

#[cfg(test)]
mod tests {
    //! 架空のOS確認と拡張通知で、最後に確認できた区間だけが残ることを検証する。

    use std::path::Path;

    use super::*;
    use timeinlay_prototype::projects::{
        CatalogError, ProjectCatalog, ProjectInput, ProjectStatus, RuleInput, RuleTarget,
    };
    use timeinlay_prototype::recording_status::{
        CatalogRecordingStatus, read_catalog_recording_status,
    };
    use timeinlay_prototype::recordings::CatalogRecording;
    use timeinlay_prototype::report_preferences::{
        read_idle_threshold_seconds, save_application_settings,
    };
    use timeinlay_prototype::storage::{Storage, Target};

    /// 固定の前面・世代・入力時刻を使う試験の観測を組み立てる。
    fn sample(window_id: usize, os_generation: u64, input_tick: u32) -> EligibleSample {
        EligibleSample {
            context: WindowContext {
                window_id,
                os_generation,
                focus_generation: 0,
                codex: false,
            },
            prompt: false,
            generating: false,
            same_codex_frame: false,
            input_tick,
            input_age_ms: 0,
            input_sampled_at: Instant::now(),
        }
    }

    /// 試験用DBに架空のファイルと、それを計測できる案件を登録する。
    fn register_trial_file(db: &Path, path: &str) -> Result<i64, CatalogError> {
        register_trial_target(
            db,
            RuleTarget::VscodeFile {
                path: path.to_owned(),
            },
        )
    }

    /// 架空のプロジェクトに指定された計測対象を一つ登録する。
    fn register_trial_target(db: &Path, target: RuleTarget) -> Result<i64, CatalogError> {
        let mut catalog = ProjectCatalog::open(db)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "架空案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        catalog.save_rule(RuleInput {
            id: None,
            project_id: project.id,
            target,
        })?;
        Ok(project.id)
    }

    /// 送信や生成がなくても、照合後の指示入力から最終操作の5秒後まで同じ区間に記録する。
    #[test]
    fn unsent_codex_prompt_records_input_and_stops_when_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = r"C:\TimeInlay-fake";
        let project = register_trial_target(&db, RuleTarget::VscodeFolder { path: path.into() })?;
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let mut session = CatalogSession::default();
        for at in (1_000..=15_000u32).step_by(500) {
            let tick = match at {
                1_000 => 950, // 初回の確認より前の操作は開始に使わない。
                1_500..=4_000 => 1_120,
                4_500..=7_000 => 4_170,
                _ => 7_240,
            };
            let mut observed = sample(1, 0, tick);
            observed.context.codex = true;
            observed.same_codex_frame = true;
            observed.prompt = true;
            observed.input_age_ms = at - tick;
            let health = session.confirm(
                &mut tracker,
                i64::from(at),
                observed.input_sampled_at,
                Some(observed),
                Some(observed),
                Observation::Workspace(path.into()),
            )?;
            if at < 12_500 {
                assert_eq!(health, Some(CatalogRecorderHealth::Healthy));
                assert_eq!(tracker.has_active_catalog_interval(), at >= 1_500);
                assert!(CatalogRecording::list(&db)?.is_empty());
            } else {
                assert_eq!(health, Some(CatalogRecorderHealth::Idle));
                assert!(!tracker.has_active_catalog_interval());
            }
        }
        let entries = CatalogRecording::list(&db)?;
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.target.project_id, Some(project));
        assert_eq!(entry.target.key.as_deref(), Some(path));
        assert_eq!(
            (entry.started_at_utc_ms, entry.ended_at_utc_ms),
            (1_120, 12_240)
        );
        Ok(())
    }

    /// 実際の区間を保持するときだけ計測中を通知し、入力・フォルダーの情報を含めない。
    #[test]
    fn codex_feedback_needs_a_confirmed_and_saved_interval()
    -> Result<(), Box<dyn std::error::Error>> {
        use CatalogRecorderHealth as Health;
        let mut prompt = sample(1, 0, 100);
        prompt.context.codex = true;
        prompt.same_codex_frame = true;
        prompt.prompt = true;
        let mut busy = prompt;
        busy.generating = true;
        let mut other = busy;
        other.context.os_generation += 1;
        for (before, after, health, active, expected) in [
            (prompt, Some(prompt), Health::Healthy, true, "recording"),
            (prompt, Some(prompt), Health::Healthy, false, "ready"),
            (prompt, Some(prompt), Health::Outside, false, "inactive"),
            (prompt, Some(prompt), Health::Idle, false, "ready"),
            (busy, Some(busy), Health::Healthy, true, "generating"),
            (busy, Some(busy), Health::Healthy, false, "ready"),
            (busy, Some(prompt), Health::Healthy, true, "recording"),
            (busy, None, Health::Healthy, true, "unconfirmed"),
            (busy, Some(other), Health::Healthy, true, "unconfirmed"),
            (
                busy,
                Some(busy),
                Health::ConnectionError,
                false,
                "unconfirmed",
            ),
            (busy, Some(busy), Health::StorageError, true, "unconfirmed"),
        ] {
            let mut out = Vec::new();
            CodexStatus::confirmed(Some(before), after, health, active)
                .send(&mut out)
                .map_err(RecordingFailure::message)?;
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&out)?,
                serde_json::json!({"kind": "codex_status", "state": expected})
            );
        }
        Ok(())
    }

    /// 入力欄への移動で待機を打ち切り、移動がない場合は中断や終了の通知を取りこぼさない。
    #[test]
    fn focus_change_requests_a_new_sample_without_starting_an_interval() -> Result<(), &'static str>
    {
        let (sender, receiver) = mpsc::channel();
        let checked = std::cell::Cell::new(false);
        assert!(matches!(
            wait_for_next_sample(&receiver, Instant::now(), Some(7), || {
                checked.set(true);
                Some(8)
            })?,
            Reply::TimedOut
        ));
        assert!(checked.get());
        sender
            .send(Incoming::LifecycleChanged)
            .map_err(|_| "試験通知を送れません。")?;
        assert!(matches!(
            wait_for_next_sample(&receiver, Instant::now(), Some(7), || Some(8))?,
            Reply::Interrupted
        ));
        sender
            .send(Incoming::Editor(Ok(Some(Response::Stop))))
            .map_err(|_| "終了通知を送れません。")?;
        assert!(matches!(
            wait_for_next_sample(&receiver, Instant::now(), None, || None)?,
            Reply::Stop
        ));
        Ok(())
    }

    /// 指示を一度だけ貼り付けた後に別画面へ移っても、最後に確認した時刻までを残す。
    #[test]
    fn brief_prompt_uses_only_input_after_the_last_confirmation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = r"C:\TimeInlay-fake";
        register_trial_target(&db, RuleTarget::VscodeFolder { path: path.into() })?;
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let mut session = CatalogSession::default();
        for (at, tick, generation) in [
            (1_000u32, 500, 0),
            (1_500, 1_050, 0),
            (2_000, 1_050, 0),
            (2_250, 1_050, 0),
            (2_750, 2_600, 1),
            (3_250, 2_600, 1),
        ] {
            let mut observed = sample(1, generation, tick);
            observed.context.codex = true;
            observed.same_codex_frame = true;
            observed.prompt = true;
            observed.input_age_ms = at - tick;
            session.confirm(
                &mut tracker,
                i64::from(at),
                observed.input_sampled_at,
                Some(observed),
                Some(observed),
                Observation::Workspace(path.into()),
            )?;
        }
        session.invalidate(&mut tracker)?;
        let entries = CatalogRecording::list(&db)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (1_050, 2_250)
        );
        Ok(())
    }

    /// 入力後に生成が始まれば5秒を超えても継続し、終了後の放置や復帰前の操作は計上しない。
    #[test]
    fn codex_wait_only_extends_an_active_confirmed_workspace()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = r"C:\TimeInlay-fake";
        let project = register_trial_target(&db, RuleTarget::VscodeFolder { path: path.into() })?;
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let mut session = CatalogSession::default();
        for at in (1_000..=18_000u32).step_by(500) {
            let tick = match at {
                ..=1_500 => 500,
                2_000..=10_500 => 2_000,
                11_000..=13_500 => 11_000,
                _ => 14_000,
            };
            let mut before = sample(1, u64::from(at >= 11_000), tick);
            before.context.codex = true;
            // 送信後、同じチャットの入力欄から文書にフォーカスが移る。
            before.context.focus_generation = u64::from(at >= 2_500);
            before.same_codex_frame = at > 1_000;
            before.prompt = at <= 2_000;
            before.input_age_ms = at - tick;
            before.generating = !matches!(at, 2_000 | 10_500);
            let mut after = before;
            after.same_codex_frame = true;
            if at == 10_000 {
                // 照会の片側だけで生成を確認しても無操作の例外にしない。
                after.generating = false;
            }
            if at == 15_500 {
                // 同じウィンドウで編集領域に移動した場合も区間を切る。
                after.context.codex = false;
            }
            let health = session.confirm(
                &mut tracker,
                i64::from(at),
                before.input_sampled_at,
                Some(before),
                Some(after),
                Observation::Workspace(path.into()),
            )?;
            if at == 10_000 {
                assert_eq!(health, Some(CatalogRecorderHealth::Idle));
            }
            if at == 15_500 {
                assert_eq!(health, None);
            }
        }
        session.invalidate(&mut tracker)?;
        let entries = CatalogRecording::list(&db)?;
        assert!(
            entries
                .iter()
                .all(|entry| entry.target.project_id == Some(project)
                    && entry.target.key.as_deref() == Some(path))
        );
        let mut intervals = entries
            .iter()
            .map(|entry| (entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect::<Vec<_>>();
        intervals.sort_unstable();
        assert_eq!(intervals, [(2_000, 9_500), (14_000, 15_000)]);
        Ok(())
    }

    /// 連続照会の間でも、別のフレーム、複数回の移動、OS世代の変更を許さない。
    #[test]
    fn only_one_move_within_the_same_chat_can_retain_input() {
        let mut current = sample(1, 2, 100);
        current.context.codex = true;
        let previous = current.context;
        let before = current;
        assert!(!current.confirms(before));
        current.context.focus_generation += 1;
        assert!(!current.continues(previous));
        current.same_codex_frame = true;
        assert!(current.continues(previous));
        assert!(!current.confirms(before));
        for invalid in [
            WindowContext {
                window_id: 2,
                ..previous
            },
            WindowContext {
                os_generation: 3,
                ..previous
            },
            WindowContext {
                codex: false,
                ..previous
            },
        ] {
            assert!(!current.continues(invalid));
        }
        current.context.focus_generation += 1;
        assert!(!current.continues(previous));
    }

    /// 背面のファイルや、編集領域で受け取った作業フォルダーには計上しない。
    #[test]
    fn catalog_rejects_replies_for_another_surface() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = r"C:\TimeInlay-fake";
        register_trial_target(&db, RuleTarget::VscodeFolder { path: path.into() })?;
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let mut session = CatalogSession::default();
        for codex in [false, true] {
            let mut observed = sample(1, 0, 1_000);
            observed.context.codex = codex;
            observed.same_codex_frame = codex;
            let reply = if codex {
                Observation::File(Path::new(path).join("README.md"))
            } else {
                Observation::Workspace(path.into())
            };
            assert_eq!(
                session.confirm(
                    &mut tracker,
                    1_000,
                    observed.input_sampled_at,
                    Some(observed),
                    Some(observed),
                    reply
                )?,
                None
            );
        }
        assert!(CatalogRecording::list(&db)?.is_empty());
        Ok(())
    }

    /// 直前の照会中に発生した入力を採用せず、確認後の入力から案件区間を開始する。
    #[test]
    fn catalog_requires_input_after_the_previous_confirmation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = r"C:\TimeInlay-fake\A.txt";
        let project_id = register_trial_file(&db, path)?;

        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let mut session = CatalogSession::default();
        let epoch = Instant::now();
        for (at, elapsed_ms, before_tick, before_age_ms, after_tick, after_generation) in [
            (1_000, 100, 10_900, 0, 10_950, 0),
            (1_500, 200, 10_950, 350, 11_400, 0), // 前回の照会中に発生した入力。
            (2_000, 50, 11_950, 0, 11_975, 0),    // 前回の確認後に発生した新しい入力。
            (2_500, 50, 11_975, 475, 11_975, 0),
            (3_000, 50, 11_975, 975, 11_975, 0),
            (3_500, 50, 13_450, 0, 13_470, 1), // 照会中にOSの状態が変わる。
        ] {
            let mut before = sample(1, 0, before_tick);
            before.input_age_ms = before_age_ms;
            let confirmed = epoch + Duration::from_millis(at as u64);
            before.input_sampled_at = confirmed - Duration::from_millis(elapsed_ms);
            session.confirm(
                &mut tracker,
                at,
                confirmed,
                Some(before),
                Some(sample(1, after_generation, after_tick)),
                Observation::File(path.into()),
            )?;
        }
        session.invalidate(&mut tracker)?;

        let entries = CatalogRecording::list(&db)?;
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.target.project_id, Some(project_id));
        assert_eq!(entry.target.key.as_deref(), Some(path));
        assert_eq!(
            (entry.started_at_utc_ms, entry.ended_at_utc_ms),
            (2_000, 3_000)
        );
        Ok(())
    }

    /// 同じウィンドウでも、照会中に入力先が変わったら前の区間を延ばさない。
    #[test]
    fn catalog_discards_replies_crossing_an_editor_focus_change()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = r"C:\TimeInlay-fake\A.txt";
        register_trial_file(&db, path)?;
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);
        let mut session = CatalogSession::default();
        for (at, tick, before_focus, after_focus) in [
            (1_000, 1_000, 0, 0),
            (1_500, 1_500, 0, 0),
            (2_000, 2_000, 0, 0),
            (2_500, 2_500, 0, 0),
            (3_000, 3_000, 0, 2),
            (3_500, 3_000, 2, 2),
            (4_000, 3_000, 2, 2),
            (4_500, 4_500, 2, 2),
            (5_000, 5_000, 2, 2),
            (5_500, 5_500, 2, 2),
        ] {
            let mut before = sample(1, 0, tick);
            before.context.focus_generation = before_focus;
            before.input_age_ms = (at - i64::from(tick)) as u32;
            let mut after = before;
            after.context.focus_generation = after_focus;
            session.confirm(
                &mut tracker,
                at,
                before.input_sampled_at,
                Some(before),
                Some(after),
                Observation::File(path.into()),
            )?;
        }
        session.invalidate(&mut tracker)?;
        let ranges: Vec<_> = CatalogRecording::list(&db)?
            .into_iter()
            .map(|entry| (entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(ranges, [(1_500, 2_500), (4_500, 5_500)]);
        Ok(())
    }

    /// 入力取得時に無操作を確認してから、起動時の閾値で区間を閉じ、次の操作で再開する。
    #[test]
    fn catalog_uses_the_idle_preference_from_recording_start()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = r"C:\TimeInlay-fake\A.txt";
        register_trial_file(&db, path)?;
        save_application_settings(&db, "Asia/Tokyo", Some(2))?;
        let mut session =
            CatalogSession::with_idle_threshold_seconds(read_idle_threshold_seconds(&db)?)?;
        let mut tracker = Tracker::new_catalog(CatalogRecording::open(&db)?);

        let epoch = Instant::now();
        for (at, tick, elapsed_ms) in [
            (1_000, 1_000, 0),
            (1_500, 1_500, 0),
            (2_000, 1_500, 25),
            (2_500, 1_500, 110),
            (3_000, 1_500, 170),
            (3_450, 1_500, 70),
            (3_600, 1_500, 130),
            (4_000, 1_500, 220),
            (4_500, 4_500, 0),
            (5_000, 4_500, 15),
            (5_500, 5_500, 0),
            (6_000, 5_500, 200),
            (6_500, 5_500, 135),
        ] {
            let confirmed = epoch + Duration::from_millis(at as u64);
            let sampled_at = confirmed - Duration::from_millis(u64::from(elapsed_ms));
            let observed = EligibleSample {
                input_age_ms: at as u32 - tick - elapsed_ms,
                input_sampled_at: sampled_at,
                ..sample(1, 0, tick)
            };
            let observed_status = session.confirm(
                &mut tracker,
                at,
                confirmed,
                Some(observed),
                Some(observed),
                Observation::File(path.into()),
            )?;
            match at {
                2_500 => {
                    save_application_settings(&db, "Asia/Tokyo", Some(5))?;
                }
                3_600 => {
                    // 入力取得後に閾値を越えただけでは、区間終了は未確認のまま。
                    assert_eq!(observed_status, Some(CatalogRecorderHealth::Healthy));
                    assert!(CatalogRecording::list(&db)?.is_empty());
                }
                4_000 => assert_eq!(observed_status, Some(CatalogRecorderHealth::Idle)),
                _ => {}
            }
        }
        let outside = sample(1, 0, 7_000);
        assert_eq!(
            session.confirm(
                &mut tracker,
                7_000,
                outside.input_sampled_at,
                Some(outside),
                Some(outside),
                Observation::Outside
            )?,
            Some(CatalogRecorderHealth::Outside)
        );
        session.invalidate(&mut tracker)?;

        let intervals: Vec<_> = CatalogRecording::list(&db)?
            .into_iter()
            .map(|entry| (entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(intervals, [(1_500, 3_500), (4_500, 6_500)]);
        assert_eq!(read_idle_threshold_seconds(&db)?, 5);
        Ok(())
    }

    /// アプリからの終了は確定に成功してから通知し、失敗時の途中保存を残す。
    #[test]
    fn app_shutdown_signals_only_after_finalizing_the_checkpoint()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("catalog.sqlite3");
        let path = Path::new(r"C:\TimeInlay-fake\A.txt");
        register_trial_file(&db, path.to_str().ok_or("試験のパスが正しくありません。")?)?;
        let (storage, publisher) = CatalogRecording::open_with_status(&db)?;
        let mut tracker = Tracker::new_catalog(storage);
        let mut recording = Recording::Catalog {
            session: CatalogSession::default(),
            publisher,
            notify_codex: false,
        };
        tracker.observe_catalog(1_000, RuleObservation::VscodeFile(path), false)?;
        tracker.observe_catalog(1_500, RuleObservation::VscodeFile(path), true)?;
        tracker.observe_catalog(2_500, RuleObservation::VscodeFile(path), false)?;
        let mut output = Vec::new();
        assert!(!app_shutdown_requested(&tracker).map_err(RecordingFailure::message)?);

        let connection = rusqlite::Connection::open(&db)?;
        connection.execute_batch(
            "UPDATE recording_control SET stop_generation = stop_generation + 1 WHERE slot = 1;
             CREATE TRIGGER fail_finish BEFORE INSERT ON recording_entry
             BEGIN SELECT RAISE(ABORT, '試験用の書き込み失敗'); END;",
        )?;
        assert!(app_shutdown_requested(&tracker).map_err(RecordingFailure::message)?);
        assert_eq!(
            finish(
                &mut tracker,
                &mut recording,
                &mut output,
                RecordingEnd::AppShutdown,
                false,
            ),
            Err(RecordingFailure::Storage(SAVE_ERROR))
        );
        assert_eq!(
            finish(
                &mut tracker,
                &mut recording,
                &mut output,
                RecordingEnd::ConnectionError("試験の通信異常"),
                true,
            ),
            Err(RecordingFailure::Storage(SAVE_ERROR))
        );
        assert!(output.is_empty());
        assert!(CatalogRecording::list(&db)?.is_empty());
        assert_eq!(
            read_catalog_recording_status(&db)?,
            CatalogRecordingStatus::StorageError
        );
        connection.execute_batch("DROP TRIGGER fail_finish;")?;
        assert_eq!(
            finish(
                &mut tracker,
                &mut recording,
                &mut output,
                RecordingEnd::AppShutdown,
                true,
            ),
            Ok(CatalogRecorderHealth::Disconnected)
        );
        assert_eq!(output, b"{\"kind\":\"app_shutdown\"}\n");
        drop(tracker);
        assert_eq!(
            read_catalog_recording_status(&db)?,
            CatalogRecordingStatus::NotConnected
        );

        let entries = CatalogRecording::list(&db)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (1_500, 2_500)
        );
        Ok(())
    }

    /// 保存の再試行前後で古い対象応答を捨て、待機中に届いた終了や異常だけを処理する。
    #[test]
    fn recovery_drain_discards_old_observations_and_preserves_end() -> Result<(), &'static str> {
        let (sender, receiver) = mpsc::channel();
        for incoming in [
            Incoming::LifecycleChanged,
            Incoming::Editor(Ok(Some(Response::Outside { sequence: 7 }))),
            Incoming::Editor(Ok(Some(Response::EditorChanged {}))),
            Incoming::Editor(Ok(Some(Response::Stop))),
        ] {
            sender
                .send(incoming)
                .map_err(|_| "試験通知を送れません。")?;
        }
        assert_eq!(
            wait_for_storage_retry(&receiver, STORAGE_RETRY_INTERVAL),
            Some(RecordingEnd::Stop)
        );
        sender
            .send(Incoming::Editor(Ok(Some(Response::Unavailable {
                sequence: 7,
            }))))
            .map_err(|_| "試験応答を送れません。")?;
        sender
            .send(Incoming::Editor(Err("試験の通信異常")))
            .map_err(|_| "試験通知を送れません。")?;
        assert_eq!(
            queued_recovery_end(&receiver),
            Some(RecordingEnd::ConnectionError("試験の通信異常"))
        );
        drop(sender);
        assert_eq!(
            queued_recovery_end(&receiver),
            Some(RecordingEnd::ConnectionLost)
        );
        Ok(())
    }

    /// 対象外や背面の応答と、照合済みの前面で対象確認ができない応答は区別する。
    #[test]
    fn confirmed_connection_requires_matching_foreground_for_unavailable() {
        let current = Some(sample(1, 2, 10));
        let changed = Some(sample(1, 3, 10));
        assert_eq!(
            confirmed_connection_health(current, current, &Observation::Unavailable),
            Some(CatalogRecorderHealth::ConnectionError)
        );
        assert_eq!(
            confirmed_connection_health(current, current, &Observation::Outside),
            Some(CatalogRecorderHealth::Healthy)
        );
        for (before, after, observation) in [
            (None, None, Observation::Unavailable),
            (current, changed, Observation::Unavailable),
            (current, changed, Observation::Outside),
        ] {
            assert_eq!(
                confirmed_connection_health(before, after, &observation),
                None
            );
        }
    }

    /// 照会後の切替や別のウィンドウのマーカー欠落を、接続中の案内として残さない。
    #[test]
    fn marker_warning_requires_the_same_current_foreground_before_and_after()
    -> Result<(), Box<dyn std::error::Error>> {
        let current = sample(1, 2, 10);
        let missing = Some(VscodeForeground::UnconfirmedMarker(current.context));
        assert!(window_marker_unconfirmed(missing, missing, true));
        assert!(!window_marker_unconfirmed(missing, missing, false));
        assert!(!window_marker_unconfirmed(
            Some(VscodeForeground::Confirmed(current)),
            missing,
            true,
        ));
        for context in [
            sample(2, 2, 10).context,
            sample(1, 3, 10).context,
            WindowContext {
                focus_generation: current.context.focus_generation + 1,
                ..current.context
            },
        ] {
            assert!(!window_marker_unconfirmed(
                missing,
                Some(VscodeForeground::UnconfirmedMarker(context)),
                true,
            ));
        }

        let (sender, receiver) = mpsc::channel();
        for incoming in [
            Incoming::Editor(Ok(Some(Response::EditorChanged {}))),
            Incoming::LifecycleChanged,
        ] {
            let mut after = missing;
            sender
                .send(incoming)
                .map_err(|_| "試験通知を送れません。")?;
            assert_eq!(discard_after_queued_event(&receiver, &mut after), None);
            assert!(!window_marker_unconfirmed(missing, after, true));
        }
        sender
            .send(Incoming::Editor(Ok(Some(Response::Stop))))
            .map_err(|_| "試験の終了通知を送れません。")?;
        let mut after = missing;
        assert_eq!(
            discard_after_queued_event(&receiver, &mut after),
            Some(RecordingEnd::Stop)
        );
        Ok(())
    }

    /// 実際の通知でロックとスリープの両方を確認したときは、スリープとして公開する。
    #[test]
    fn lifecycle_health_prefers_sleeping_over_locked() {
        let mut state = LifecycleSnapshot::default();
        assert_eq!(stopped_health(state), None);
        state.locked = true;
        assert_eq!(stopped_health(state), Some(CatalogRecorderHealth::Locked));
        state.sleeping = true;
        assert_eq!(stopped_health(state), Some(CatalogRecorderHealth::Sleeping));
    }

    /// 明示的な終了要求と、応答を受け取る前にパイプが閉じた場合を区別する。
    #[test]
    fn closed_pipe_is_distinct_from_requested_stop() -> Result<(), &'static str> {
        let (sender, receiver) = mpsc::channel();
        sender
            .send(Incoming::Editor(Ok(None)))
            .map_err(|_| "試験通知を送れません。")?;
        assert!(matches!(
            wait_for_reply(&receiver, Some(1), REPLY_TIMEOUT)?,
            Reply::ConnectionLost
        ));
        Ok(())
    }

    /// 切替通知は照会の有無に関わらず中断し、切替前の番号を次の照会に使わない。
    #[test]
    fn ignores_responses_for_other_requests() -> Result<(), Box<dyn std::error::Error>> {
        let (sender, receiver) = mpsc::channel();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("B.txt");
        for event in [
            Incoming::Editor(Ok(Some(Response::EditorChanged {}))),
            Incoming::Editor(Ok(Some(Response::File {
                sequence: 1,
                path: dir.path().join("A.txt"),
            }))),
            Incoming::Editor(Ok(Some(Response::Outside { sequence: 3 }))),
            Incoming::Editor(Ok(Some(Response::File {
                sequence: 2,
                path: path.clone(),
            }))),
            Incoming::Editor(Ok(Some(Response::EditorChanged {}))),
            Incoming::LifecycleChanged,
            Incoming::Editor(Ok(Some(Response::Stop))),
        ] {
            sender.send(event).map_err(|_| "試験通知を送れません。")?;
        }
        assert!(matches!(
            wait_for_reply(&receiver, Some(1), REPLY_TIMEOUT)?,
            Reply::Interrupted
        ));
        assert!(matches!(
            wait_for_reply(&receiver, Some(2), REPLY_TIMEOUT)?,
            Reply::Confirmed(Observation::File(value)) if value == path
        ));
        assert!(matches!(
            wait_for_reply(&receiver, None, REPLY_TIMEOUT)?,
            Reply::Interrupted
        ));
        assert!(matches!(
            wait_for_reply(&receiver, Some(3), REPLY_TIMEOUT)?,
            Reply::Interrupted
        ));
        assert!(matches!(
            wait_for_reply(&receiver, Some(4), REPLY_TIMEOUT)?,
            Reply::Stop
        ));
        Ok(())
    }

    /// 切替通知は種別だけを受理し、切替前の照会番号や対象パスを受け取らない。
    #[test]
    fn editor_change_contains_only_its_kind() -> Result<(), Box<dyn std::error::Error>> {
        let valid = serde_json::from_str::<Response>(r#"{"kind":"editor_changed"}"#)?;
        assert!(matches!(valid, Response::EditorChanged {}));
        for invalid in [
            r#"{"kind":"editor_changed","sequence":1}"#,
            r#"{"kind":"editor_changed","path":"A.txt"}"#,
        ] {
            assert!(serde_json::from_str::<Response>(invalid).is_err());
        }
        Ok(())
    }

    /// 同じウィンドウ内で対象外を経由してAに戻っても、新しい操作まで区間を再開しない。
    #[test]
    fn same_window_editor_switch_closes_interval_until_fresh_activity()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("trial.sqlite3");
        let file = dir.path().join("A.txt");
        let mut tracker = Tracker::new(Storage::open(&db)?, file.clone(), dir.path().join("B.txt"));
        let mut session = WindowSession::default();

        for (at, tick) in [(1_000, 10), (1_500, 20), (2_000, 20), (2_500, 20)] {
            let sample = Some(sample(1, 0, tick));
            session.confirm(
                &mut tracker,
                at,
                sample,
                sample,
                Observation::File(file.clone()),
            )?;
        }
        // 照会と照会の間でA → 対象外 → Aと移動し、ウィンドウの値は変わらない。
        let (sender, receiver) = mpsc::channel();
        for _ in 0..2 {
            sender
                .send(Incoming::Editor(Ok(Some(Response::EditorChanged {}))))
                .map_err(|_| "試験通知を送れません。")?;
        }
        for _ in 0..2 {
            assert!(matches!(
                wait_for_reply(&receiver, None, REPLY_TIMEOUT)?,
                Reply::Interrupted
            ));
            session.invalidate(&mut tracker)?;
        }
        for (at, tick) in [
            (3_000, 30),
            (3_500, 30),
            (4_000, 40),
            (4_500, 40),
            (5_000, 40),
        ] {
            let sample = Some(sample(1, 0, tick));
            session.confirm(
                &mut tracker,
                at,
                sample,
                sample,
                Observation::File(file.clone()),
            )?;
        }
        session.invalidate(&mut tracker)?;

        let entries = Storage::list(&db)?;
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].id, entries[1].id);
        let ranges: Vec<_> = entries
            .into_iter()
            .map(|entry| (entry.target, entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(
            ranges,
            [(Target::A, 1_500, 2_500), (Target::A, 4_000, 5_000)]
        );
        Ok(())
    }

    /// 前面の消失と確認の途絶を埋めず、入力が実際に進むまで同じ対象も再開しない。
    #[test]
    fn saves_only_confirmed_windows_with_fresh_activity() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("test.sqlite3");
        let a = dir.path().join("A.txt");
        let b = dir.path().join("B.txt");
        let mut tracker = Tracker::new(Storage::open(&db)?, a.clone(), b.clone());
        let mut session = WindowSession::default();

        for (at, window_id, tick, path) in
            [(1_000, 1, 10, &a), (2_000, 1, 20, &a), (3_000, 1, 20, &a)]
        {
            let sample = Some(sample(window_id, 0, tick));
            session.confirm(
                &mut tracker,
                at,
                sample,
                sample,
                Observation::File(path.clone()),
            )?;
        }
        session.confirm(
            &mut tracker,
            3_500,
            Some(sample(1, 0, 20)),
            Some(sample(2, 0, 30)),
            Observation::File(a),
        )?;
        for (at, tick) in [
            (5_000, 100),
            (5_500, 99),
            (6_000, 100),
            (6_500, 110),
            (7_600, 110),
            (10_500, 120),
            (11_000, 120),
        ] {
            let sample = Some(sample(2, 0, tick));
            session.confirm(
                &mut tracker,
                at,
                sample,
                sample,
                Observation::File(b.clone()),
            )?;
        }
        session.invalidate(&mut tracker)?;

        let entries = Storage::list(&db)?;
        let ranges: Vec<_> = entries
            .into_iter()
            .map(|entry| (entry.target, entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(
            ranges,
            [(Target::A, 2_000, 3_000), (Target::B, 6_500, 7_600)]
        );
        Ok(())
    }

    /// 停止と復帰が同じウィンドウで起きても、確認済み時刻を越えて区間をつなげない。
    #[test]
    fn rejects_confirmation_crossing_lifecycle_notification()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("trial.sqlite3");
        let file = dir.path().join("A.txt");
        let mut tracker = Tracker::new(Storage::open(&db)?, file.clone(), dir.path().join("B.txt"));
        let mut session = WindowSession::default();

        for (at, before_gen, after_gen, tick) in [
            (1_000, 0, 0, 10),
            (2_000, 0, 0, 20),
            (3_100, 0, 0, 20),
            (3_600, 0, 2, 30), // 照会中のロックと解除で、古い応答を捨てる。
            (5_000, 2, 2, 30), // 解除操作による値を、次の入力との比較の起点にする。
            (6_000, 2, 2, 30),
            (6_500, 2, 2, 35),
            (8_000, 2, 2, 35),
            (9_000, 4, 4, 40), // 別の前面へ移って同じウィンドウに戻っても区間を閉じる。
            (10_000, 4, 4, 40),
            (11_000, 4, 4, 40),
        ] {
            session.confirm(
                &mut tracker,
                at,
                Some(sample(1, before_gen, tick)),
                Some(sample(1, after_gen, tick)),
                Observation::File(file.clone()),
            )?;
        }
        session.invalidate(&mut tracker)?;
        let entries = Storage::list(&db)?;
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].id, entries[1].id);
        let ranges: Vec<_> = entries
            .iter()
            .map(|entry| (entry.started_at_utc_ms, entry.ended_at_utc_ms))
            .collect();
        assert_eq!(ranges, [(2_000, 3_100), (6_500, 8_000)]);
        Ok(())
    }
}

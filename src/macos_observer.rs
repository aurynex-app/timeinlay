//! SwiftのmacOS観測へ照会し、返信を起動元と世代で照合する。

use std::env;
use std::io::BufReader;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use timeinlay_prototype::recording_status::CatalogRecorderHealth;

pub(super) use super::observer_protocol::CodexSurface;
use super::observer_protocol::{Blocked, Event, MacInputSample, read_event, write_request};
use super::window_input::WindowInput;

const OBSERVER_NAME: &str = "timeinlay-chrome-macos-observer";
const START_TIMEOUT: Duration = Duration::from_secs(2);
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(100);
const LOST_OBSERVER: &str = "macOSの観測ヘルパーとの接続が切れました。";
const LOST_PARENT: &str = "計測の起動元プロセスを確認できませんでした。";
const CLOCK_UPTIME_RAW: u32 = 8;

unsafe extern "C" {
    fn getppid() -> i32;
    fn clock_gettime_nsec_np(clock_id: u32) -> u64;
}

/// 観測するアプリのバンドルIDと、拡張が窓単位の照合に使う識別子を保持する。
pub(super) struct ObservedApplication<'key> {
    bundle: &'static str,
    window_key: Option<&'key str>,
}

impl From<&'static str> for ObservedApplication<'_> {
    /// アプリ単位で照合するChromeの起動引数を維持する。
    fn from(bundle: &'static str) -> Self {
        Self {
            bundle,
            window_key: None,
        }
    }
}

impl<'key> From<(&'static str, &'key str)> for ObservedApplication<'key> {
    /// VS Codeでは拡張と同じウィンドウ識別子を観測に渡す。
    fn from((bundle, window_key): (&'static str, &'key str)) -> Self {
        Self {
            bundle,
            window_key: Some(window_key),
        }
    }
}

/// ホストの起動元、確認対象のアプリと、同梱の観測ヘルパーへの接続を保持する。
pub(super) struct MacObserver {
    helper: Child,
    input: ChildStdin,
    replies: Receiver<(u64, Option<MacInputSample>, Option<Blocked>)>,
    reader: Option<JoinHandle<()>>,
    app_pid: u32,
    parent_pid: u32,
    catalog: bool,
    allow_codex: bool,
    codex: Option<CodexSurface>,
    health: Option<CatalogRecorderHealth>,
    revision: Arc<AtomicU64>,
    disconnected: Arc<AtomicBool>,
    sequence: u64,
}

impl MacObserver {
    /// 実行ファイルと同じフォルダーのヘルパーを、起動元とアプリを照合できる状態で起動する。
    pub(super) fn new<'key>(
        app_pid: u32,
        target: impl Into<ObservedApplication<'key>>,
        mut on_change: impl FnMut() + Send + 'static,
    ) -> Result<Self, &'static str> {
        let target = target.into();
        if target.window_key.is_some_and(|key| {
            key.len() != 32
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return Err("VS Codeの計測ウィンドウの識別子が正しくありません。");
        }
        let parent_pid = caller_pid().ok_or(LOST_PARENT)?;
        let executable = env::current_exe()
            .map_err(|_| "計測用の実行ファイルの場所を確認できませんでした。")?
            .with_file_name(OBSERVER_NAME);
        let allow_codex = target.window_key.is_some()
            && target.bundle == "com.microsoft.VSCode"
            && env::var_os("TIMEINLAY_VSCODE_CODEX").as_deref() == Some(std::ffi::OsStr::new("1"));
        let mut helper = Command::new(executable)
            .env("TIMEINLAY_VSCODE_CODEX", if allow_codex { "1" } else { "0" })
            .arg(app_pid.to_string())
            .arg(target.bundle)
            .arg(parent_pid.to_string())
            .args(target.window_key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "macOSの観測ヘルパーを起動できませんでした。観測用実行ファイルをビルドしてください。")?;

        let connection = (|| {
            let input = helper.stdin.take().ok_or(LOST_OBSERVER)?;
            let output = helper.stdout.take().ok_or(LOST_OBSERVER)?;
            let (sender, replies) = mpsc::sync_channel(4);
            let (ready, initialized) = mpsc::sync_channel(1);
            let revision = Arc::new(AtomicU64::new(0));
            let received_revision = Arc::clone(&revision);
            let disconnected = Arc::new(AtomicBool::new(false));
            let reader_disconnected = Arc::clone(&disconnected);
            let reader = thread::Builder::new()
                .name("timeinlay-chrome-macos-observer".to_owned())
                .spawn(move || {
                    let mut ready = Some(ready);
                    let mut output = BufReader::new(output);
                    while let Ok(Some(event)) = read_event(&mut output) {
                        match event {
                            Event::Ready => {
                                let Some(ready) = ready.take() else { break };
                                let _ = ready.try_send(());
                            }
                            Event::Changed => {
                                received_revision.fetch_add(1, Ordering::SeqCst);
                                on_change();
                            }
                            Event::Reply {
                                sequence,
                                observation,
                                blocked,
                            } => {
                                // 受信が遅れた場合は応答を捨て、次のOS照会で確認し直す。
                                let _ = sender.try_send((sequence, observation, blocked));
                            }
                        }
                    }
                    drop(sender);
                    reader_disconnected.store(true, Ordering::SeqCst);
                    received_revision.fetch_add(1, Ordering::SeqCst);
                    on_change();
                })
                .map_err(|_| "macOSの観測応答を読む処理を開始できませんでした。")?;
            initialized
                .recv_timeout(START_TIMEOUT)
                .map_err(|_| LOST_OBSERVER)?;
            Ok((input, replies, revision, disconnected, reader))
        })();

        match connection {
            Ok((input, replies, revision, disconnected, reader)) => Ok(Self {
                helper,
                input,
                replies,
                reader: Some(reader),
                app_pid,
                parent_pid,
                catalog: false,
                allow_codex,
                codex: None,
                health: None,
                revision,
                disconnected,
                sequence: 0,
            }),
            Err(error) => {
                let _ = helper.kill();
                let _ = helper.wait();
                Err(error)
            }
        }
    }

    /// 案件の記録には、試作観測に加えて画面ロックと操作先の照合を要求する。
    pub(super) fn require_catalog_safety(&mut self) -> Result<(), &'static str> {
        self.check_connection()?;
        self.catalog = true;
        Ok(())
    }

    /// 観測プロセスが切断された場合は、以後の照会や保存を継続しない。
    pub(super) fn check_connection(&self) -> Result<(), &'static str> {
        if caller_pid() != Some(self.parent_pid) {
            return Err(LOST_PARENT);
        }
        if self.disconnected.load(Ordering::SeqCst) {
            return Err(LOST_OBSERVER);
        }
        Ok(())
    }

    /// 期限内に確認できたOSの停止理由のみを現在の状態として返す。
    pub(super) fn stopped_health(&self) -> Result<Option<CatalogRecorderHealth>, &'static str> {
        self.check_connection()?;
        Ok(self.health)
    }

    /// 読み取りスレッドで受け取った前面や接続の変更を、照会全体の前後で比較できるようにする。
    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// 直前に受理した標本だけに属する状態。次の照会が始まると破棄する。
    pub(super) fn codex(&self) -> Option<CodexSurface> {
        self.codex
    }

    /// 現在の照会番号、起動元、通知世代を満たすOS観測だけを採用する。
    pub(super) fn sample(&mut self) -> Result<Option<WindowInput>, &'static str> {
        self.codex = None;
        self.check_connection()?;
        self.health = None;
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let revision = self.revision();
        let requested_uptime_ms = uptime_ms();
        self.sequence += 1;
        write_request(&mut self.input, self.sequence, self.catalog).map_err(|_| LOST_OBSERVER)?;

        while Instant::now() < deadline {
            match self
                .replies
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok((sequence, observation, blocked)) if sequence == self.sequence => {
                    self.check_connection()?;
                    if Instant::now() >= deadline || self.revision() != revision {
                        return Ok(None);
                    }
                    self.health = blocked.map(|blocked| match blocked {
                        Blocked::Locked => CatalogRecorderHealth::Locked,
                        Blocked::Sleeping => CatalogRecorderHealth::Sleeping,
                        Blocked::PermissionDenied => CatalogRecorderHealth::PermissionDenied,
                        Blocked::VscodeWindowUnconfirmed => {
                            CatalogRecorderHealth::VscodeWindowUnconfirmed
                        }
                        Blocked::Unconfirmed => CatalogRecorderHealth::ConnectionError,
                    });
                    let received_uptime_ms = uptime_ms();
                    let received_at = Instant::now();
                    let Some(sample) = observation.filter(|s| s.window_id == self.app_pid as usize)
                    else {
                        return Ok(None);
                    };
                    let input = sample.into_window_input(
                        requested_uptime_ms,
                        received_uptime_ms,
                        received_at,
                    );
                    if input.is_some() {
                        self.codex = sample.codex;
                    }
                    // Chrome や従来の接続で Codex を通常の操作として扱わない。
                    if self.codex().is_some() && !(self.allow_codex && self.catalog) {
                        self.codex = None;
                        return Ok(None);
                    }
                    return Ok(input);
                }
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => return Err(LOST_OBSERVER),
            }
        }
        Ok(None)
    }
}

/// SwiftのDispatchTimeと同じ、スリープを除くシステムの経過時間をミリ秒で取得する。
fn uptime_ms() -> u64 {
    // SAFETY: Darwinが公開する時計IDを指定する。ポインターや書き込み先は使わない。
    let nanos = unsafe { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) };
    nanos / 1_000_000
}

impl Drop for MacObserver {
    /// 試験終了時に同梱ヘルパーと応答を読むスレッドを終了する。
    fn drop(&mut self) {
        let _ = self.helper.kill();
        let _ = self.helper.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// 直接起動した親PIDを取得し、親を失ったプロセスを除く。
pub(super) fn caller_pid() -> Option<u32> {
    // SAFETY: getppidに渡すバッファーや他プロセスへの書き込みはない。
    let parent = unsafe { getppid() };
    (parent > 1).then_some(parent as u32)
}

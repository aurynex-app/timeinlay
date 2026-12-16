//! 利用者が選んだ計測元のローカル連携と、OSごとの設定を補助する。

#[cfg(windows)]
#[path = "terminal_profile.rs"]
mod terminal_profile;

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
#[cfg(any(windows, target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Manager};

const HOST_NAME: &str = "jp.timeinlay.chrome_trial";
const REGISTER_ERROR: &str = "Chromeの計測ホストを登録できませんでした。保存先を確認してください。";
const TERMINAL_START_ERROR: &str =
    "ターミナル連携を起動できませんでした。計測ツールの保存先を確認してください。";
const TERMINAL_PREF_ERROR: &str = "ターミナル連携の設定を確認・保存できませんでした。";
const TERMINAL_RESET_ERROR: &str =
    "ターミナル連携の設定をリセットできませんでした。保存先のアクセス権限を確認してください。";
const TERMINAL_STOP_ERROR: &str =
    "ターミナル連携の停止を確認できませんでした。最後の記録の保存状況を確認してください。";
const TERMINAL_WAIT: Duration = Duration::from_secs(3);
const TERMINAL_RETRY_MAX: Duration = Duration::from_secs(30);
const TERMINAL_STABLE_FOR: Duration = Duration::from_secs(30);

/// 各計測元の起動に必要なファイルと、Chromeのローカル登録の有無を表す。
#[derive(Serialize)]
pub(crate) struct RecordingSetup {
    vscode_available: bool,
    terminal_available: bool,
    chrome_available: bool,
    chrome_registered: Option<bool>,
    terminal_script_diagnosis: Option<TerminalScriptDiagnosis>,
    #[serde(flatten)]
    terminal: TerminalSetup,
}

/// ターミナルだけの設定と接続準備を保持し、未確認の設定を無効化済みと区別する。
#[derive(Default, Serialize)]
struct TerminalSetup {
    terminal_enabled: Option<bool>,
    terminal_reconnecting: bool,
    terminal_profile_registered: Option<bool>,
    terminal_command: Option<String>,
}

/// Windows PowerShellで配布スクリプトを実行できるかを設定変更なしで確認した結果。
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum TerminalScriptDiagnosis {
    #[cfg(windows)]
    Ready,
    #[cfg(windows)]
    Restricted,
    #[cfg(windows)]
    Rejected,
    #[cfg(windows)]
    Unavailable,
}

/// アプリから起動したターミナル連携と、接続手順に使うセッション名を保持する。
#[derive(Default)]
pub(crate) struct TerminalRecorder {
    state: Mutex<TerminalState>,
    #[cfg(any(windows, target_os = "macos"))]
    monitoring: AtomicBool,
    #[cfg(any(windows, target_os = "macos"))]
    stopped: AtomicBool,
}

/// 新しい起動も停止も同じロックで扱い、一つの連携だけを保持する。
#[derive(Default)]
struct TerminalState {
    process: Option<TerminalProcess>,
    retry: TerminalRetry,
}

/// 連続する早期終了だけ待機を伸ばし、安定した稼働の後は初回の待機に戻す。
#[derive(Default)]
struct TerminalRetry {
    not_before: Option<Instant>,
    started: Option<Instant>,
    failures: u32,
}

impl TerminalRetry {
    /// 次の起動が許される時刻を、失敗の間隔と上限から定める。
    fn record_failure(&mut self, now: Instant) {
        if self
            .started
            .take()
            .is_some_and(|started| now.saturating_duration_since(started) >= TERMINAL_STABLE_FOR)
        {
            self.failures = 0;
        }
        let delay = Duration::from_secs(1 << self.failures.min(5)).min(TERMINAL_RETRY_MAX);
        self.not_before = now.checked_add(delay);
        self.failures = self.failures.saturating_add(1);
    }

    /// 起動成功は連続故障の計数を直ちに戻さず、安定時間の測定を始める。
    fn record_start(&mut self, now: Instant) {
        self.started = Some(now);
        self.not_before = None;
    }

    /// 失敗したツールを短い間隔で続けて起動しない。
    fn ready(&self, now: Instant) -> bool {
        self.not_before.is_none_or(|deadline| now >= deadline)
    }
}

/// 同じアプリ内でターミナル連携を重ねて起動しないための子プロセス情報。
struct TerminalProcess {
    child: Child,
    command: Option<String>,
    stopping: bool,
}

/// DBと同じアプリ領域で、再起動後も有効な利用者の明示選択を区別する。
struct TerminalPreference {
    file: PathBuf,
}

impl TerminalPreference {
    /// 設定は案件DBの名前ごとに持ち、DBのない状態から保存先を作らない。
    fn for_database(database: &Path) -> io::Result<Self> {
        let mut name = database
            .file_name()
            .ok_or(ErrorKind::InvalidInput)?
            .to_os_string();
        name.push(".terminal-enabled");
        Ok(Self {
            file: database.with_file_name(name),
        })
    }

    /// 記憶した有効化の世代を読み、壊れた設定や別形式では自動接続しない。
    fn read(&self) -> io::Result<Option<String>> {
        let file = match File::open(&self.file) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut token = String::new();
        file.take(33).read_to_string(&mut token)?;
        if token.len() != 32 || !token.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Some(token))
    }

    /// 無効化後に再度有効にしても、以前に許可したペインへ同じ世代を発行しない。
    fn new_token(&self) -> io::Result<String> {
        let directory = self.file.parent().ok_or(ErrorKind::InvalidInput)?;
        let temporary = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(32)
            .tempfile_in(directory)?;
        temporary
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or_else(|| ErrorKind::InvalidData.into())
    }

    /// 明示選択を、読み手から途中の内容が見えない形で保存する。
    fn remember(&self, token: &str) -> io::Result<()> {
        replace_terminal_file(&self.file, token.as_bytes())
    }

    /// ターミナル連携だけを無効にし、以前の接続名を後から再発行しない。
    fn forget(&self) -> io::Result<()> {
        remove_terminal_file(&self.file)
    }

    /// 現在の起動で発行した一時パイプ名の受け渡し先を求める。
    #[cfg(windows)]
    fn endpoint(&self) -> PathBuf {
        let mut path = self.file.clone().into_os_string();
        path.push(".endpoint");
        path.into()
    }
}

/// 切替や設定の読取が重なっても、完全な一世代分だけを読み手へ公開する。
fn replace_terminal_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(())
}

/// 明示解除を繰り返した場合も設定が無効であることを保つ。
fn remove_terminal_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// 同梱の実行ファイルを検出し、現在の利用者のChrome登録を読み取る。
#[tauri::command]
pub(crate) async fn get_recording_setup(app: AppHandle) -> Result<RecordingSetup, &'static str> {
    tauri::async_runtime::spawn_blocking(move || {
        let terminal = terminal_executable(&app);
        let chrome_observer = !cfg!(target_os = "macos")
            || companion_path(&app, "timeinlay-chrome-macos-observer").is_some();
        #[cfg(windows)]
        let terminal_script_diagnosis = Some(terminal.as_deref().map_or(
            TerminalScriptDiagnosis::Unavailable,
            terminal_profile::diagnose_script,
        ));
        #[cfg(not(windows))]
        let terminal_script_diagnosis = None;
        Ok(RecordingSetup {
            vscode_available: chrome_observer
                && companion_path(&app, "timeinlay-prototype").is_some(),
            terminal_available: terminal.is_some(),
            chrome_available: chrome_observer
                && companion_path(&app, "timeinlay-chrome-host").is_some(),
            chrome_registered: registration::manifest_path(&app)
                .and_then(|path| path.map_or(Ok(false), |path| manifest_matches(&app, &path)))
                .ok(),
            terminal_script_diagnosis,
            terminal: read_terminal_setup(&app, terminal.as_deref()).unwrap_or_default(),
        })
    })
    .await
    .map_err(|_| "計測元の準備状況を確認できませんでした。")?
}

/// 画面からパスやURLを受け取らず、設定画面の表示と同梱ファイルの選択だけを許可する。
fn macos_setup_command(
    action: &str,
    locate: impl FnOnce(&str) -> Option<PathBuf>,
) -> Result<Command, &'static str> {
    let mut command = Command::new("/usr/bin/open");
    let name = match action {
        "accessibility" => {
            command.arg(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            );
            return Ok(command);
        }
        "shared_observer" => "timeinlay-chrome-macos-observer",
        "terminal_observer" => "timeinlay-terminal-macos-observer",
        "vscode_tool" => "timeinlay-prototype",
        _ => return Err("指定された設定操作には対応していません。"),
    };
    let path = locate(name)
        .ok_or("計測ツールが見つかりません。TimeInlayのインストール先を確認してください。")?;
    command.arg("-R").arg(path);
    Ok(command)
}

/// macOSのアクセシビリティ設定を開くか、対象のツールをFinderで選択する。
#[tauri::command]
pub(crate) async fn open_macos_setup(app: AppHandle, action: String) -> Result<(), &'static str> {
    if !cfg!(target_os = "macos") {
        return Err("この設定操作はmacOSでのみ利用できます。");
    }
    const ERROR: &str = "システム設定またはFinderを開けませんでした。";
    tauri::async_runtime::spawn_blocking(move || {
        let mut command = macos_setup_command(&action, |name| companion_path(&app, name))?;
        let status = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| ERROR)?;
        status.success().then_some(()).ok_or(ERROR)
    })
    .await
    .map_err(|_| ERROR)?
}

/// ターミナルの設定や子プロセスを読めない場合も、他の計測元の準備状況は返せるようにする。
fn read_terminal_setup(app: &AppHandle, _executable: Option<&Path>) -> Option<TerminalSetup> {
    let database = crate::projects::catalog_path(app).ok()?;
    let preference = TerminalPreference::for_database(&database).ok()?;
    let terminal = app.state::<TerminalRecorder>();
    let mut state = terminal.state.lock().ok()?;
    let token = preference.read().ok()?;
    let enabled = token.is_some();
    #[cfg(windows)]
    let terminal_profile_registered = match (_executable, token.as_deref()) {
        (Some(executable), Some(token)) => terminal_profile::registration_path(app)
            .and_then(|path| {
                terminal_profile::expected(executable, &preference.endpoint(), token)
                    .and_then(|expected| terminal_profile::is_registered(&path, &expected))
            })
            .ok(),
        _ => Some(false),
    };
    #[cfg(not(windows))]
    let terminal_profile_registered = None;
    reap_terminal(&mut state).ok()?;
    let running = state.process.as_ref().filter(|process| !process.stopping);
    Some(TerminalSetup {
        terminal_enabled: Some(enabled),
        terminal_reconnecting: enabled && running.is_none(),
        terminal_profile_registered,
        terminal_command: running
            .filter(|_| enabled)
            .and_then(|process| process.command.clone()),
    })
}

/// 現在の案件DBを使うターミナル連携を起動し、必要なシェル接続の手順を返す。
#[tauri::command]
pub(crate) async fn start_terminal_recorder(
    app: AppHandle,
) -> Result<Option<String>, &'static str> {
    tauri::async_runtime::spawn_blocking(move || ensure_terminal_running(&app, true))
        .await
        .map_err(|_| TERMINAL_START_ERROR)?
}

/// 利用者の有効化を解除し、他の計測元を維持してターミナルの記録だけを確定する。
#[tauri::command]
pub(crate) async fn stop_terminal_recorder(
    app: AppHandle,
) -> Result<Option<&'static str>, &'static str> {
    tauri::async_runtime::spawn_blocking(move || {
        let database = crate::projects::catalog_path(&app)?;
        let terminal = app.state::<TerminalRecorder>();
        let mut state = terminal.state.lock().map_err(|_| TERMINAL_STOP_ERROR)?;
        let preference =
            TerminalPreference::for_database(&database).map_err(|_| TERMINAL_PREF_ERROR)?;
        // 先に参加資格を取り消し、専用プロファイルの状態が不明でも計測を停止できるようにする。
        preference.forget().map_err(|_| TERMINAL_RESET_ERROR)?;
        state.retry = TerminalRetry::default();
        let stopped = stop_terminal_child(&mut state.process);
        #[cfg(windows)]
        let warning = terminal_profile::remove(&app, &preference);
        #[cfg(not(windows))]
        let warning = None;
        stopped?;
        Ok(warning)
    })
    .await
    .map_err(|_| TERMINAL_STOP_ERROR)?
}

/// 通常起動とログイン起動で、以前の明示選択がある場合だけ連携を用意する。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn resume_terminal_recorder(app: &AppHandle) {
    let state = app.state::<TerminalRecorder>();
    if state.monitoring.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    if std::thread::Builder::new()
        .spawn(move || {
            let state = app.state::<TerminalRecorder>();
            while !state.stopped.load(Ordering::Acquire) {
                if crate::residency::accepts_recording(&app) {
                    let _ = ensure_terminal_running(&app, false);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .is_err()
    {
        state.monitoring.store(false, Ordering::Release);
        eprintln!("ターミナル連携の監視を開始できませんでした。");
    }
}

/// 本体の終了が確定したときに、再接続を監視するスレッドも終了させる。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn stop_terminal_supervisor(app: &AppHandle) {
    app.state::<TerminalRecorder>()
        .stopped
        .store(true, Ordering::Release);
}

/// GUI操作と再起動時の復帰を同じロックで直列化し、実行中の子プロセスを再利用する。
fn ensure_terminal_running(
    app: &AppHandle,
    explicit: bool,
) -> Result<Option<String>, &'static str> {
    let terminal = app.state::<TerminalRecorder>();
    let mut state = terminal.state.lock().map_err(|_| TERMINAL_START_ERROR)?;
    #[cfg(any(windows, target_os = "macos"))]
    if terminal.stopped.load(Ordering::Acquire) || !crate::residency::accepts_recording(app) {
        return if explicit {
            Err(TERMINAL_START_ERROR)
        } else {
            Ok(None)
        };
    }
    reap_terminal(&mut state).map_err(|_| TERMINAL_START_ERROR)?;
    if !explicit && (state.process.is_some() || !state.retry.ready(Instant::now())) {
        return Ok(None);
    }
    let result = configure_terminal(app, explicit, &mut state);
    if !explicit && let Err(error) = result {
        state.retry.record_failure(Instant::now());
        eprintln!("{error}");
    }
    result
}

/// 保存済みの参加資格を使い、明示的に起動する場合だけ選択や専用プロファイルを保存する。
fn configure_terminal(
    app: &AppHandle,
    explicit: bool,
    state: &mut TerminalState,
) -> Result<Option<String>, &'static str> {
    let database = crate::projects::catalog_path(app)?;
    let preference =
        TerminalPreference::for_database(&database).map_err(|_| TERMINAL_PREF_ERROR)?;
    let saved = preference.read().map_err(|_| TERMINAL_PREF_ERROR)?;
    if saved.is_none() && !explicit {
        return Ok(None);
    }
    if !database.is_file() {
        return Err("プロジェクト・計測対象を登録してから、ターミナル連携を起動してください。");
    }
    let token = match &saved {
        Some(token) => token.clone(),
        None => preference.new_token().map_err(|_| TERMINAL_PREF_ERROR)?,
    };
    let executable = terminal_executable(app).ok_or(TERMINAL_START_ERROR)?;
    if let Some(process) = state.process.as_ref() {
        if process.stopping {
            return Err(TERMINAL_STOP_ERROR);
        }
        #[cfg(windows)]
        if explicit {
            terminal_profile::install(app, &executable, &preference, &token)?;
        }
        return Ok(process.command.clone());
    }
    let argument = if cfg!(windows) {
        "--terminal-catalog"
    } else {
        "--catalog"
    };
    let mut child =
        spawn_terminal(&executable, argument, &database).map_err(|_| TERMINAL_START_ERROR)?;
    let preparation = (|| {
        if saved.is_none() {
            preference
                .remember(&token)
                .map_err(|_| TERMINAL_PREF_ERROR)?;
        }
        let command = terminal_shell_command(&mut child, &executable, &preference, &token)
            .map_err(|_| TERMINAL_START_ERROR)?;
        #[cfg(windows)]
        if explicit {
            terminal_profile::install(app, &executable, &preference, &token)?;
        }
        Ok(command)
    })();
    let command = match preparation {
        Ok(command) => command,
        Err(error) => {
            state.process = Some(TerminalProcess {
                child,
                command: None,
                stopping: false,
            });
            let _ = stop_terminal_child(&mut state.process);
            if saved.is_none() {
                preference.forget().map_err(|_| TERMINAL_PREF_ERROR)?;
                #[cfg(windows)]
                remove_terminal_file(&preference.endpoint()).map_err(|_| TERMINAL_PREF_ERROR)?;
            }
            return Err(error);
        }
    };
    state.process = Some(TerminalProcess {
        child,
        command: command.clone(),
        stopping: false,
    });
    state.retry.record_start(Instant::now());
    Ok(command)
}

/// 終了済みの子だけを回収し、新しい起動ができる状態に戻す。
fn reap_terminal(state: &mut TerminalState) -> io::Result<()> {
    if let Some(process) = state.process.as_mut()
        && process.child.try_wait()?.is_some()
    {
        if !process.stopping {
            state.retry.record_failure(Instant::now());
        }
        state.process = None;
    }
    Ok(())
}

/// 途中保存の確定を子に任せ、終了コードを期限まで確認する。
fn stop_terminal_child(state: &mut Option<TerminalProcess>) -> Result<(), &'static str> {
    let Some(process) = state.as_mut() else {
        return Ok(());
    };
    process.stopping = true;
    if let Some(mut input) = process.child.stdin.take() {
        let _ = input.write_all(b"\n");
    }
    let deadline = Instant::now() + TERMINAL_WAIT;
    loop {
        if let Some(exit) = process.child.try_wait().map_err(|_| TERMINAL_STOP_ERROR)? {
            *state = None;
            return if exit.success() {
                Ok(())
            } else {
                Err(TERMINAL_STOP_ERROR)
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TERMINAL_STOP_ERROR);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

/// ターミナル連携は、同じ場所に必要なシェルスクリプトまたは観測ヘルパーがある場合だけ使う。
fn terminal_executable(app: &AppHandle) -> Option<PathBuf> {
    let (tool, companion) = if cfg!(windows) {
        ("timeinlay-windows-observation", "connect-catalog.ps1")
    } else if cfg!(target_os = "macos") {
        (
            "timeinlay-macos-terminal",
            "timeinlay-terminal-macos-observer",
        )
    } else {
        return None;
    };
    let path = companion_path(app, tool)?;
    path.with_file_name(companion).is_file().then_some(path)
}

/// 利用者が選んだときだけ、観測ヘルパーから標準ターミナルへの許可を求める。
#[tauri::command]
pub(crate) async fn request_terminal_automation(app: AppHandle) -> Result<(), &'static str> {
    if !cfg!(target_os = "macos") {
        return Err("この環境ではターミナルへのオートメーションを設定できません。");
    }
    const ERROR: &str = "ターミナルへのオートメーションを確認できませんでした。";
    tauri::async_runtime::spawn_blocking(move || {
        use std::sync::atomic::{AtomicBool, Ordering};

        static PROMPT_OPEN: AtomicBool = AtomicBool::new(false);
        let executable = terminal_executable(&app)
            .ok_or(ERROR)?
            .with_file_name("timeinlay-terminal-macos-observer");
        if PROMPT_OPEN.swap(true, Ordering::AcqRel) {
            return Err("macOSの許可の確認がすでに開いています。");
        }
        let status = Command::new(executable)
            .arg("--request-automation")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        PROMPT_OPEN.store(false, Ordering::Release);
        match status.ok().and_then(|status| status.code()) {
            Some(0) => Ok(()),
            Some(2) => {
                Err("標準ターミナルを起動してから、オートメーションの許可を確認してください。")
            }
            Some(3) => Err(
                "システム設定の「オートメーション」で、標準ターミナルへの許可を確認してください。",
            ),
            _ => Err(ERROR),
        }
    })
    .await
    .map_err(|_| ERROR)?
}

/// GUIからの起動時は標準入出力を分離し、Windowsではコンソールを開かない。
fn spawn_terminal(executable: &Path, argument: &str, database: &Path) -> std::io::Result<Child> {
    let mut command = Command::new(executable);
    command
        .arg(argument)
        .arg(database)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn()
}

/// Windowsでは子プロセスが発行した接続名だけを取り出し、PowerShellの明示操作を案内する。
#[cfg(windows)]
fn terminal_shell_command(
    child: &mut Child,
    executable: &Path,
    preference: &TerminalPreference,
    token: &str,
) -> std::io::Result<Option<String>> {
    let script = executable.with_file_name("connect-catalog.ps1");
    let script = script
        .to_str()
        .filter(|_| script.is_file())
        .ok_or(io::ErrorKind::NotFound)?;
    let pipe = terminal_ready_line(child, |line| {
        line.strip_prefix("TimeInlayCatalog-").is_some_and(|token| {
            token.len() == 32
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    })?;
    let endpoint = preference.endpoint();
    let endpoint_text = endpoint.to_str().ok_or(io::ErrorKind::InvalidData)?;
    replace_terminal_file(&endpoint, format!("{token}\n{pipe}").as_bytes())?;
    Ok(Some(format!(
        "& '{}' -ReconnectFile '{}' -PairingToken '{token}'",
        script.replace('\'', "''"),
        endpoint_text.replace('\'', "''"),
    )))
}

/// macOSでは既定のTerminalを直接照合するため、シェルへの追加コマンドを返さない。
#[cfg(not(windows))]
fn terminal_shell_command(
    child: &mut Child,
    _executable: &Path,
    _preference: &TerminalPreference,
    _token: &str,
) -> std::io::Result<Option<String>> {
    terminal_ready_line(child, |line| {
        line == "標準Terminalの案件計測を開始しました。"
    })?;
    Ok(None)
}

/// 連携の使用権を取得した通知を確認してから、利用者に起動成功を返す。
fn terminal_ready_line(child: &mut Child, expected: fn(&str) -> bool) -> io::Result<String> {
    use std::io::BufRead;

    let stdout = child.stdout.take().ok_or(ErrorKind::NotConnected)?;
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new().spawn(move || {
        let mut reader = io::BufReader::new(stdout);
        let mut line = String::new();
        if reader.by_ref().take(256).read_line(&mut line).is_ok()
            && let Some(line) = line.strip_suffix('\n')
        {
            let line = line.trim_end_matches('\r');
            if expected(line) {
                let _ = sender.send(line.to_owned());
            }
        }
        drop(sender);
        let _ = io::copy(&mut reader, &mut io::sink());
    })?;
    receiver
        .recv_timeout(TERMINAL_WAIT)
        .map_err(|_| ErrorKind::TimedOut.into())
}

/// 明示された拡張だけに、現在のインストール先のホストへの接続を許可する。
#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn register_chrome_host(
    app: AppHandle,
    extension_id: String,
) -> Result<(), &'static str> {
    let origin = extension_origin(&extension_id).ok_or("Chrome拡張機能のIDを確認してください。")?;
    tauri::async_runtime::spawn_blocking(move || {
        use std::io::Write;

        let host = companion_path(&app, "timeinlay-chrome-host").ok_or(
            "Chromeの計測ホストが見つかりません。TimeInlayのインストール先を確認してください。",
        )?;
        let manifest = registration::destination(&app).map_err(|_| REGISTER_ERROR)?;
        let directory = manifest.parent().ok_or(REGISTER_ERROR)?;
        std::fs::create_dir_all(directory).map_err(|_| REGISTER_ERROR)?;
        let bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "name": HOST_NAME,
            "description": "TimeInlayのChrome プロジェクト計測ホスト",
            "path": host.to_str().ok_or(REGISTER_ERROR)?,
            "type": "stdio",
            "allowed_origins": [origin],
        }))
        .map_err(|_| REGISTER_ERROR)?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(directory).map_err(|_| REGISTER_ERROR)?;
        temporary.write_all(&bytes).map_err(|_| REGISTER_ERROR)?;
        temporary.persist(&manifest).map_err(|_| REGISTER_ERROR)?;
        registration::set(&manifest).map_err(|_| REGISTER_ERROR)?;
        Ok(())
    })
    .await
    .map_err(|_| REGISTER_ERROR)?
}

/// 利用者が入力したIDがChrome拡張の形式を満たす場合だけ、単一のオリジンを組み立てる。
fn extension_origin(id: &str) -> Option<String> {
    let id = id.trim();
    (id.len() == 32 && id.bytes().all(|byte| (b'a'..=b'p').contains(&byte)))
        .then(|| format!("chrome-extension://{id}/"))
}

/// アプリと同じ場所、または配布物のリソースにある専用実行ファイルだけを使う。
pub(crate) fn companion_path(app: &AppHandle, name: &str) -> Option<PathBuf> {
    let executable = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let application = std::env::current_exe().ok()?.with_file_name(&executable);
    if application.is_file() {
        return Some(application);
    }
    let bundled = app.path().resource_dir().ok()?.join("bin").join(executable);
    bundled.is_file().then_some(bundled)
}

/// 登録済みマニフェストが現在のホストと単一の拡張IDを参照する場合だけ設定済みとする。
fn manifest_matches(app: &AppHandle, path: &Path) -> std::io::Result<bool> {
    use std::io::{ErrorKind, Read};

    let Some(host) = companion_path(app, "timeinlay-chrome-host") else {
        return Ok(false);
    };
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(8 * 1024).read_to_end(&mut bytes)?;
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(false);
    };
    let origins = value
        .get("allowed_origins")
        .and_then(serde_json::Value::as_array);
    let one_origin = matches!(origins.map(Vec::as_slice), Some([origin])
        if origin.as_str().is_some_and(|origin| origin.strip_prefix("chrome-extension://")
            .and_then(|rest| rest.strip_suffix('/')).and_then(extension_origin).as_deref() == Some(origin)));
    Ok(
        value.get("name").and_then(serde_json::Value::as_str) == Some(HOST_NAME)
            && value.get("type").and_then(serde_json::Value::as_str) == Some("stdio")
            && value
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(Path::new)
                == Some(host.as_path())
            && one_origin,
    )
}

#[cfg(windows)]
mod registration {
    //! 現在の利用者のChrome用キーだけを参照・更新する。

    use super::*;
    use std::io;
    use winreg::{
        RegKey,
        enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, KEY_WRITE},
    };

    const KEY: &str = r"SOFTWARE\Google\Chrome\NativeMessagingHosts\jp.timeinlay.chrome_trial";

    /// Chromeが優先する順に、現在の利用者の2つのレジストリビューを照会する。
    pub(super) fn manifest_path(_app: &AppHandle) -> io::Result<Option<PathBuf>> {
        use std::ffi::OsString;
        let user = RegKey::predef(HKEY_CURRENT_USER);
        for view in [KEY_WOW64_32KEY, KEY_WOW64_64KEY] {
            match user
                .open_subkey_with_flags(KEY, KEY_READ | view)
                .and_then(|key| key.get_value::<OsString, _>(""))
            {
                Ok(path) => return Ok(Some(path.into())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// マニフェストをアプリのローカルデータ内に保存する。
    pub(super) fn destination(app: &AppHandle) -> io::Result<PathBuf> {
        let directory = app.path().app_local_data_dir().map_err(io::Error::other)?;
        Ok(directory
            .join("native-messaging")
            .join(format!("{HOST_NAME}.json")))
    }

    /// Chromeが先に参照するビューの、TimeInlay用キーの既定値を設定する。
    pub(super) fn set(path: &Path) -> io::Result<()> {
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = user.create_subkey_with_flags(KEY, KEY_WRITE | KEY_WOW64_32KEY)?;
        key.set_value("", &path.as_os_str())
    }
}

#[cfg(target_os = "macos")]
mod registration {
    //! Google Chromeの既定の利用者プロファイルに、専用マニフェストだけを作る。

    use super::*;
    use std::io;

    /// マニフェストの有無を照会する。ディレクトリを作らない。
    pub(super) fn manifest_path(app: &AppHandle) -> io::Result<Option<PathBuf>> {
        destination(app).map(Some)
    }

    /// 現在の利用者のGoogle Chrome用の既定の登録場所を求める。
    pub(super) fn destination(app: &AppHandle) -> io::Result<PathBuf> {
        let home = app.path().home_dir().map_err(io::Error::other)?;
        Ok(home
            .join("Library/Application Support/Google/Chrome/NativeMessagingHosts")
            .join(format!("{HOST_NAME}.json")))
    }

    /// マニフェストの保存だけで登録が完了する。
    pub(super) fn set(_path: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod registration {
    //! 対応外の環境ではChromeの登録状態を変更しない。

    use super::*;
    use std::io;

    /// 登録状態が確認できない環境であることを返す。
    pub(super) fn manifest_path(_app: &AppHandle) -> io::Result<Option<PathBuf>> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// マニフェストの保存先を提供しない。
    pub(super) fn destination(_app: &AppHandle) -> io::Result<PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// 未対応の環境での変更操作を拒否する。
    pub(super) fn set(_path: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    //! ローカル連携の設定操作と許可される対象を確認する。

    use super::*;

    /// 設定画面には固定URLだけを渡し、同梱ツールは実行せずにFinderで選択する。
    #[test]
    fn macos_setup_opens_accessibility_or_reveals_the_selected_tool() {
        let command = macos_setup_command("accessibility", |_| unreachable!()).unwrap();
        assert_eq!(command.get_program(), "/usr/bin/open");
        assert!(
            command.get_args().eq([
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            ])
        );
        for (action, name) in [
            ("shared_observer", "timeinlay-chrome-macos-observer"),
            ("terminal_observer", "timeinlay-terminal-macos-observer"),
            ("vscode_tool", "timeinlay-prototype"),
        ] {
            let folder = Path::new("/Applications/TimeInlay Test.app/Contents/MacOS");
            let command = macos_setup_command(action, |tool| Some(folder.join(tool))).unwrap();
            assert_eq!(command.get_program(), "/usr/bin/open");
            assert!(
                command
                    .get_args()
                    .eq(["-R", folder.join(name).to_str().unwrap()])
            );
            assert!(macos_setup_command(action, |_| None).is_err());
        }
    }

    /// 画面からの任意のパス、URL、オプションはファイル検索に渡さない。
    #[test]
    fn macos_setup_rejects_unknown_actions() {
        for action in [
            "",
            "/Applications/Other.app",
            "https://example.com",
            "-a",
            "../vscode_tool",
        ] {
            assert!(macos_setup_command(action, |_| unreachable!()).is_err());
        }
    }

    /// 短時間の再終了で待機が伸び、30秒稼働した次の故障や利用者の解除では初期化する。
    #[test]
    fn backs_off_repeated_early_exit_and_resets_after_stable_run() {
        let now = Instant::now();
        let mut retry = TerminalRetry::default();
        assert!(retry.ready(now));
        for delay in [1, 2, 4, 8, 16, 30, 30] {
            retry.record_start(now);
            retry.record_failure(now);
            assert!(!retry.ready(now + Duration::from_millis(delay * 1000 - 1)));
            assert!(retry.ready(now + Duration::from_secs(delay)));
        }
        retry.record_start(now);
        let stable_end = now + TERMINAL_STABLE_FOR;
        retry.record_failure(stable_end);
        assert!(!retry.ready(stable_end));
        assert!(retry.ready(stable_end + Duration::from_secs(1)));
        retry = TerminalRetry::default();
        assert!(retry.ready(stable_end));
    }

    /// 登録値から別の拡張やワイルドカードが許可されないよう、IDだけを受け取る。
    #[test]
    fn allows_only_one_exact_extension_origin() {
        let id = "abcdefghijklmnopabcdefghijklmnop";
        assert_eq!(
            extension_origin(id),
            Some(format!("chrome-extension://{id}/"))
        );
        for invalid in [
            "*",
            "chrome-extension://abc/",
            "abcdefghijklmnopabcdefghijklmnop/",
            "ABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP",
        ] {
            assert_eq!(extension_origin(invalid), None);
        }
    }

    /// 初期状態は設定なしとし、無効化からの有効化には新しい世代を発行する。
    #[test]
    fn remembers_explicit_terminal_enablement_per_catalog() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("timeinlay.sqlite3");
        let preference = TerminalPreference::for_database(&database)?;
        assert_eq!(preference.read()?, None);
        assert_eq!(fs::read_dir(directory.path())?.count(), 0);
        let first = preference.new_token()?;
        preference.remember(&first)?;
        let reopened = TerminalPreference::for_database(&database)?;
        assert_eq!(reopened.read()?.as_deref(), Some(first.as_str()));
        let other = TerminalPreference::for_database(&directory.path().join("another.sqlite3"))?;
        assert_eq!(other.read()?, None);
        assert!(!database.exists());
        reopened.forget()?;
        reopened.forget()?;
        assert_eq!(reopened.read()?, None);
        let second = reopened.new_token()?;
        assert_ne!(first, second);
        reopened.remember(&second)?;
        assert_eq!(preference.read()?, Some(second));
        Ok(())
    }

    /// 壊れた設定からは自動起動せず、明示的なリセット後に新しい参加資格を保存できる。
    #[test]
    fn resets_invalid_terminal_enablement() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let preference =
            TerminalPreference::for_database(&directory.path().join("timeinlay.sqlite3"))?;
        for invalid in ["true", "../elsewhere", "000000000000000000000000000000000"] {
            fs::write(&preference.file, invalid)?;
            assert_eq!(
                preference.read().unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        preference.forget()?;
        assert_eq!(preference.read()?, None);
        let replacement = preference.new_token()?;
        preference.remember(&replacement)?;
        assert_eq!(preference.read()?, Some(replacement));
        Ok(())
    }
}

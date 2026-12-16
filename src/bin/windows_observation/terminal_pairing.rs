//! 試験専用の分割ペインを起動し、現在の入力先とそのシェル応答が対応するかを確かめる。

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use timeinlay_prototype::storage::Target;
use windows_sys::Win32::Foundation::HWND;

use super::terminal_live::{self, TrialPane};
use super::terminal_pipe::{LocationCode, TerminalPipe};
use super::terminal_recording::TrialRecording;
use super::terminal_tabs::TerminalTabs;

const FOCUS_WAIT: Duration = Duration::from_secs(3);
const PROOF_WAIT: Duration = Duration::from_secs(1);
const CLEANUP_WAIT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(30);
const FOCUS_ERROR: &str = "試験用 Windows Terminal の入力ペインを確認できませんでした。";
const CHECKPOINT_OFFSET_MS: i64 = 1_100;

/// 前面を維持していたことの確認に使う、ウィンドウと監視世代。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PairingWindow {
    pub(super) handle: HWND,
    pub(super) process_id: u32,
    pub(super) generation: u64,
}

/// 入力ペインを観測した前面と比較用識別子。試験の実行中だけ保持する。
#[derive(PartialEq, Eq)]
pub(super) struct FocusedPane {
    window: PairingWindow,
    id: Vec<i32>,
}

impl FocusedPane {
    /// 固定時刻の保存試験で異なるペインとOS通知の世代を区別する。
    #[cfg(test)]
    pub(super) fn fixture(id: i32, generation: u64) -> Self {
        Self {
            window: PairingWindow {
                handle: std::ptr::null_mut(),
                process_id: 1,
                generation,
            },
            id: vec![id],
        }
    }

    /// 照合したウィンドウを返し、選択タブや照会値の確認にも同じ前面を使う。
    pub(super) fn window(&self) -> PairingWindow {
        self.window
    }

    /// 前面の世代が変わった後も、事前に照合した同じウィンドウとペインかを確認する。
    pub(super) fn is_same_control(&self, other: &Self) -> bool {
        self.window.handle == other.window.handle
            && self.window.process_id == other.window.process_id
            && self.id == other.id
    }
}

/// 試験用シェルの起動方法と、検証する範囲を指定する。
#[derive(Clone, Copy)]
pub(super) enum TerminalTrialMode {
    Pairing,
    Recording,
    Prompt,
    Live(Duration),
}

/// 架空フォルダーで、前面の照合、背面応答の棄却、切り替え、切断を順に試す。
pub(super) fn run(
    script: &Path,
    mode: TerminalTrialMode,
    foreground: impl Fn() -> Option<PairingWindow>,
) -> Result<(), &'static str> {
    let script = std::path::absolute(script)
        .ok()
        .filter(|path| path.is_file())
        .ok_or("Windows Terminal の試験用スクリプトを開けませんでした。")?;
    let trial = tempfile::Builder::new()
        .prefix("timeinlay-terminal-")
        .tempdir()
        .map_err(|_| "試験用の一時フォルダーを作成できませんでした。")?;
    let a = trial.path().join("A");
    let b = trial.path().join("B");
    let outside = trial.path().join("C");
    let result = run_trial(&script, [&a, &b, &outside], mode, &foreground);
    let cleanup = remove_fixtures([&a, &b, &outside]).and_then(|()| {
        trial
            .close()
            .map_err(|_| "試験用フォルダーを後片付けできませんでした。")
    });
    result.and(cleanup)
}

/// 試験用フォルダーを開いた2つのシェルに接続し、応答と入力先を照合する。
fn run_trial(
    script: &Path,
    [a, b, outside]: [&Path; 3],
    mode: TerminalTrialMode,
    foreground: &impl Fn() -> Option<PairingWindow>,
) -> Result<(), &'static str> {
    let verify_recording = matches!(mode, TerminalTrialMode::Recording);
    let powershell = powershell_path()?;
    // Windows Terminalはセミコロンをコマンドの区切りとして扱う。
    if [script, a, b, outside, &powershell]
        .iter()
        .any(|path| path.to_string_lossy().contains(';'))
    {
        return Err("試験用のスクリプトとフォルダーには、セミコロンのないパスを使ってください。");
    }
    let tabs = TerminalTabs::new().ok_or("Windows Terminal の観測を開始できませんでした。")?;
    for path in [a, b] {
        std::fs::create_dir(path).map_err(|_| "試験用フォルダーを作成できませんでした。")?;
    }
    let mut left = TerminalPipe::new()?;
    let mut right = TerminalPipe::new()?;
    let mut extra = if verify_recording {
        std::fs::create_dir(outside).map_err(|_| "試験用フォルダーを作成できませんでした。")?;
        Some([TerminalPipe::new()?, TerminalPipe::new()?])
    } else {
        None
    };
    let directory = a
        .parent()
        .ok_or("試験用フォルダーを確認できませんでした。")?;
    let mut recording = verify_recording
        .then(|| TrialRecording::new(directory, [a, b]))
        .transpose()?;
    let window_name = format!("TimeInlay-{}", left.name());
    let mut launch = Command::new("wt.exe");
    launch.args(["-w", &window_name, "new-tab"]);
    add_shell(&mut launch, &powershell, script, [a, b], a, &left, mode);
    launch.args([";", "split-pane", "-V"]);
    add_shell(&mut launch, &powershell, script, [a, b], b, &right, mode);
    launch.args([";", "move-focus", "first"]);
    if let Some([known_outside, unknown]) = &extra {
        launch.args([";", "new-tab"]);
        add_shell(
            &mut launch,
            &powershell,
            script,
            [a, b],
            outside,
            known_outside,
            mode,
        );
        launch.args([";", "split-pane", "-V"]);
        add_shell(
            &mut launch,
            &powershell,
            script,
            [a, b],
            outside,
            unknown,
            mode,
        );
        launch.args([
            "-TrialUnknownLocation",
            ";",
            "move-focus",
            "first",
            ";",
            "focus-tab",
            "-t",
            "0",
        ]);
    }
    start_terminal(&mut launch)?;
    left.connect(&powershell)?;
    right.connect(&powershell)?;
    if let Some(pipes) = &mut extra {
        for pipe in pipes {
            pipe.connect(&powershell)?;
        }
    }

    let first = wait_for_pane(&tabs, foreground, None)?;
    if prove(&tabs, foreground, &first, &mut left)? != Some(LocationCode::A) {
        return Err("左ペインの作業場所を試験用フォルダーAとして照合できませんでした。");
    }
    write_result("左ペインの作業場所を試験用フォルダーAとして確認しました。")?;
    if let Some(recording) = &mut recording {
        record_interval(recording, 1_000, LocationCode::A, || {
            prove(&tabs, foreground, &first, &mut left)
        })?;
    }

    if prove(&tabs, foreground, &first, &mut right)?.is_some() {
        return Err("入力先と異なるペインの応答を採用しました。");
    }
    write_result("入力先と異なるペインの応答を棄却しました。")?;
    if let Some(recording) = &mut recording {
        recording.invalidate(3_700)?;
    }

    if !left.peer_is_current() || !right.peer_is_current() {
        return Err("試験用シェルとの接続が終了しました。");
    }
    start_terminal(Command::new("wt.exe").args(["-w", &window_name, "move-focus", "right"]))?;
    let second = wait_for_pane(&tabs, foreground, Some(&first))?;
    if prove(&tabs, foreground, &second, &mut right)? != Some(LocationCode::B) {
        return Err("右ペインの作業場所を試験用フォルダーBとして照合できませんでした。");
    }
    write_result("右ペインの作業場所を試験用フォルダーBとして確認しました。")?;

    if let TerminalTrialMode::Live(duration) = mode {
        return terminal_live::run(
            &tabs,
            foreground,
            [
                TrialPane {
                    control: first,
                    pipe: &mut left,
                },
                TrialPane {
                    control: second,
                    pipe: &mut right,
                },
            ],
            directory,
            [a, b],
            duration,
        );
    }

    if let (Some(mut recording), Some(mut extra)) = (recording, extra) {
        record_interval(&mut recording, 4_000, LocationCode::B, || {
            prove(&tabs, foreground, &second, &mut right)
        })?;
        recording.invalidate(6_700)?;
        verify_other_locations(
            &tabs,
            foreground,
            &second,
            &window_name,
            &mut extra,
            &mut recording,
        )?;
        recording.verify(&[
            (Target::A, 1_000, 2_100),
            (Target::B, 4_000, 5_100),
            (Target::Unclassified, 10_500, 11_600),
        ])?;
        return write_result(
            "試験用SQLiteにA・B・未分類が各1件あり、終了時刻と途中保存0件を確認しました（試験用の時刻・操作）。",
        );
    }

    right.disconnect();
    if right.request().is_ok() {
        return Err("切断後に試験用シェルの応答を採用しました。");
    }
    if matches!(mode, TerminalTrialMode::Prompt) {
        write_result("対話型PowerShellの入力待ち中に作業場所を照合しました。")?;
    }
    write_result("シェルの切断後は作業場所が取得不能になりました。")
}

/// 実機を再照合できた場合にだけ、固定した試験時刻まで途中保存を進める。
fn record_interval(
    recording: &mut TrialRecording,
    start_utc_ms: i64,
    location: LocationCode,
    confirm_again: impl FnOnce() -> Result<Option<LocationCode>, &'static str>,
) -> Result<(), &'static str> {
    recording.confirm(start_utc_ms, location, true)?;
    let checkpoint_utc_ms = start_utc_ms + CHECKPOINT_OFFSET_MS;
    let confirmed = confirm_again();
    if confirmed != Ok(Some(location)) {
        recording.invalidate(checkpoint_utc_ms)?;
        return Err(confirmed.err().unwrap_or(FOCUS_ERROR));
    }
    recording.confirm(checkpoint_utc_ms, location, false)
}

/// 対象外を計測せず、作業場所だけが不明な入力先を未分類として試す。
fn verify_other_locations(
    tabs: &TerminalTabs,
    foreground: &impl Fn() -> Option<PairingWindow>,
    previous: &FocusedPane,
    window_name: &str,
    [outside, unknown]: &mut [TerminalPipe; 2],
    recording: &mut TrialRecording,
) -> Result<(), &'static str> {
    start_terminal(Command::new("wt.exe").args(["-w", window_name, "focus-tab", "-t", "1"]))?;
    let pane = wait_for_pane(tabs, foreground, Some(previous))?;
    if prove(tabs, foreground, &pane, outside)? != Some(LocationCode::Outside) {
        return Err("既知の試験対象外ディレクトリを確認できませんでした。");
    }
    record_interval(recording, 7_000, LocationCode::Outside, || {
        prove(tabs, foreground, &pane, outside)
    })?;
    recording.invalidate(9_700)?;

    start_terminal(Command::new("wt.exe").args(["-w", window_name, "move-focus", "right"]))?;
    let pane = wait_for_pane(tabs, foreground, Some(&pane))?;
    if prove(tabs, foreground, &pane, unknown)? != Some(LocationCode::Unknown) {
        return Err("入力先は確認済みで作業場所だけが不明なケースを確認できませんでした。");
    }
    recording.confirm(10_000, LocationCode::Unknown, false)?;
    if prove(tabs, foreground, &pane, unknown)? != Some(LocationCode::Unknown) {
        return Err("入力先の作業場所を再確認できませんでした。");
    }
    record_interval(recording, 10_500, LocationCode::Unknown, || {
        prove(tabs, foreground, &pane, unknown)
    })?;
    unknown.disconnect();
    if unknown.request().is_ok() {
        return Err("切断後に試験用シェルの応答を採用しました。");
    }
    recording.invalidate(13_400)
}

/// パイプ切断後にシェルが終了する時間を取り、作った空のフォルダーだけを削除する。
fn remove_fixtures(fixtures: [&Path; 3]) -> Result<(), &'static str> {
    let deadline = Instant::now() + CLEANUP_WAIT;
    loop {
        let mut removed = true;
        for path in fixtures {
            if let Err(error) = std::fs::remove_dir(path) {
                removed &= error.kind() == io::ErrorKind::NotFound;
            }
        }
        if removed {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("試験用フォルダーを後片付けできませんでした。");
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Windows標準の試験用PowerShellの絶対パスを取得する。
pub(super) fn powershell_path() -> Result<PathBuf, &'static str> {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .map(|root| root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .ok_or("Windows PowerShell の実行ファイルを確認できませんでした。")
}

/// 独立した診断用PowerShellを開く引数を追加する。通常のプロファイルは読み込まない。
fn add_shell(
    command: &mut Command,
    powershell: &Path,
    script: &Path,
    [a, b]: [&Path; 2],
    initial: &Path,
    pipe: &TerminalPipe,
    mode: TerminalTrialMode,
) {
    let interactive = matches!(mode, TerminalTrialMode::Prompt | TerminalTrialMode::Live(_));
    command
        .args(["--title", "TimeInlay", "--useApplicationTitle", "-d"])
        .arg(initial)
        .arg(powershell)
        .args(["-NoLogo", "-NoProfile"])
        .arg(if interactive {
            "-NoExit"
        } else {
            "-NonInteractive"
        })
        .arg("-File")
        .arg(script)
        .arg("-PipeName")
        .arg(pipe.name())
        .arg("-FixtureA")
        .arg(a)
        .arg("-FixtureB")
        .arg(b);
    if interactive {
        command.arg("-TrialPrompt");
    }
}

/// 名前を指定した試験ウィンドウにだけTerminalの操作を渡す。
fn start_terminal(command: &mut Command) -> Result<(), &'static str> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|_| "Windows Terminal の試験ウィンドウを起動または操作できませんでした。")
}

/// 試験ウィンドウの前面とペインのフォーカスが照会前後で一致した場合だけ返す。
pub(super) fn focused_pane(
    tabs: &TerminalTabs,
    foreground: &impl Fn() -> Option<PairingWindow>,
) -> Option<FocusedPane> {
    let window = foreground()?;
    let id = tabs.focused_pane_runtime_id(window.handle, window.process_id)?;
    (foreground() == Some(window)).then_some(FocusedPane { window, id })
}

/// 初回の入力先か、同じウィンドウ内で新たな入力先を取得するまで一定時間だけ待つ。
fn wait_for_pane(
    tabs: &TerminalTabs,
    foreground: &impl Fn() -> Option<PairingWindow>,
    previous: Option<&FocusedPane>,
) -> Result<FocusedPane, &'static str> {
    let deadline = Instant::now() + FOCUS_WAIT;
    while Instant::now() < deadline {
        if let Some(candidate) = focused_pane(tabs, foreground).filter(|candidate| {
            previous.is_none_or(|last| candidate.window == last.window && candidate.id != last.id)
        }) {
            return Ok(candidate);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err(FOCUS_ERROR)
}

/// パイプ応答と、その要求値が現在の入力先に反映されたことの両方を照合する。
fn prove(
    tabs: &TerminalTabs,
    foreground: &impl Fn() -> Option<PairingWindow>,
    expected: &FocusedPane,
    pipe: &mut TerminalPipe,
) -> Result<Option<LocationCode>, &'static str> {
    if focused_pane(tabs, foreground).as_ref() != Some(expected) {
        return Err(FOCUS_ERROR);
    }
    let response = pipe.request()?;
    confirm_response(tabs, foreground, expected, pipe, response)
}

/// 応答したシェルと現在の入力ペインが対応し、途中で観測を失っていないことを照合する。
pub(super) fn confirm_response(
    tabs: &TerminalTabs,
    foreground: &impl Fn() -> Option<PairingWindow>,
    expected: &FocusedPane,
    pipe: &TerminalPipe,
    (nonce, location): (String, LocationCode),
) -> Result<Option<LocationCode>, &'static str> {
    let challenge = format!("TimeInlay-{nonce}");
    let deadline = Instant::now() + PROOF_WAIT;
    while Instant::now() < deadline {
        if !pipe.peer_is_current() || focused_pane(tabs, foreground).as_ref() != Some(expected) {
            return Err(FOCUS_ERROR);
        }
        if tabs.focused_pane_matches_challenge(
            expected.window.handle,
            expected.window.process_id,
            &challenge,
        ) && pipe.peer_is_current()
            && focused_pane(tabs, foreground).as_ref() == Some(expected)
            && Instant::now() < deadline
        {
            return Ok(Some(location));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Ok(None)
}

/// 照合結果の区分だけを表示し、試験用の値や識別子は出力しない。
pub(super) fn write_result(message: &str) -> Result<(), &'static str> {
    writeln!(io::stdout().lock(), "{message}")
        .map_err(|_| "観測結果を標準出力に書き込めませんでした。")
}

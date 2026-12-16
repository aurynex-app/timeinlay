//! VS Code拡張から観測結果を受け取り、試験・案件の計測と確定済み記録の表示を提供する。

#[cfg(target_os = "macos")]
mod macos_observer;
#[cfg(target_os = "macos")]
mod macos_recording;
#[cfg(target_os = "macos")]
#[path = "macos_observer_protocol.rs"]
mod observer_protocol;
#[cfg(target_os = "macos")]
mod window_input;
#[cfg(windows)]
mod windows_foreground;
#[cfg(windows)]
mod windows_paths;
#[cfg(windows)]
mod windows_recording;

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, de::DeserializeOwned};
#[cfg(any(windows, target_os = "macos"))]
use timeinlay_prototype::recording_control::desktop_waiting;
use timeinlay_prototype::recordings::{CatalogRecording, RecordingSource};
#[cfg(windows)]
use timeinlay_prototype::report_preferences::read_idle_threshold_seconds;
use timeinlay_prototype::storage::Storage;
use timeinlay_prototype::tracking::{Observation, Tracker};

const MAX_MESSAGE_BYTES: u64 = 256 * 1024;

/// 試作用の標準入力で受け付ける、対象・セッション・操作の確認結果を表す。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    File {
        path: PathBuf,
        #[serde(default)]
        generation: u64,
    },
    Outside {
        #[serde(default)]
        generation: u64,
    },
    Unavailable {
        #[serde(default)]
        generation: u64,
    },
    Session {
        generation: u64,
        locked: bool,
        sleeping: bool,
    },
    Activity {
        generation: u64,
    },
    Stop,
}

/// CLIを実行し、利用者向けのエラーだけを標準エラーへ出す。
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "{message}");
            ExitCode::FAILURE
        }
    }
}

/// 計測と参照を別コマンドとし、試作用の絶対パスを検証する。
fn run() -> Result<(), &'static str> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [command, database, a, b] if command == "record" => {
            with_trial_database(database, a, b, |tracker| {
                record(tracker, io::stdin().lock())
            })
        }
        #[cfg(windows)]
        [command, database, a, b, pid] if command == "record-windows" => {
            let pid = vscode_process_id(pid)?;
            let foreground = windows_foreground::ForegroundGate::new(pid)?;
            let paths = windows_paths::TrialPaths::new(a, b)?;
            with_trial_database(database, a, b, |tracker| {
                windows_recording::record(tracker, &foreground, &paths)
            })
        }
        #[cfg(windows)]
        [command, database, pid, window_key, options @ ..]
            if command == "record-catalog-windows" =>
        {
            let database = Path::new(database);
            let wait = wait_for_desktop_option(database, options)?;
            let window_key = window_key
                .to_str()
                .filter(|key| windows_foreground::valid_window_key(key))
                .ok_or("VS Codeの計測ウィンドウの識別子が正しくありません。")?;
            let gate = windows_foreground::ForegroundGate::new(vscode_process_id(pid)?)?;
            if notify_desktop_wait(database, wait)? {
                return Ok(());
            }
            verify_catalog_file(database)?;
            let idle_threshold_seconds = read_idle_threshold_seconds(database)?;
            let allow_codex =
                env::var_os("TIMEINLAY_VSCODE_CODEX").as_deref() == Some(std::ffi::OsStr::new("1"));
            let gate = gate.with_editor_focus(window_key, allow_codex)?;
            let (storage, status) =
                CatalogRecording::open_connected_vscode_window(database, window_key)
                    .map_err(|_| "案件計測に接続できませんでした。TimeInlayを起動し、保存先と計測状態を確認してください。")?;
            windows_recording::record_catalog(
                &mut Tracker::new_catalog(storage),
                &gate,
                idle_threshold_seconds,
                status,
            )
        }
        #[cfg(target_os = "macos")]
        [command, database, pid, window_key, options @ ..] if command == "record-catalog-macos" => {
            let database = Path::new(database);
            let wait = wait_for_desktop_option(database, options)?;
            let window_key = window_key
                .to_str()
                .ok_or("VS Codeの計測ウィンドウの識別子が正しくありません。")?;
            macos_recording::record(database, vscode_process_id(pid)?, window_key, wait)
        }
        [command, database] if command == "list" => list(Path::new(database)),
        [command, database] if command == "list-catalog-records" => {
            list_catalog(Path::new(database))
        }
        _ => Err(
            "使い方\n  時間を計測: timeinlay-prototype record <試作用DBの絶対パス> <Aの絶対パス> <Bの絶対パス>\n  試作記録を表示: timeinlay-prototype list <試作用DBのパス>\n  案件の確定済み記録を表示: timeinlay-prototype list-catalog-records <案件DBのパス>",
        ),
    }
}

#[cfg(any(windows, target_os = "macos"))]
const INVALID_CATALOG_PATH: &str = "案件・計測対象を登録したSQLiteの絶対パスを指定してください。";

/// 通常起動の引数を維持し、自動起動の場合だけ本体未起動の通知を要求できるようにする。
#[cfg(any(windows, target_os = "macos"))]
fn wait_for_desktop_option(
    database: &Path,
    options: &[std::ffi::OsString],
) -> Result<bool, &'static str> {
    if !database.is_absolute() || database.file_name().is_none() {
        return Err(INVALID_CATALOG_PATH);
    }
    match options {
        [] => Ok(false),
        [option] if option == "--wait-for-desktop" => Ok(true),
        _ => Err("案件計測の起動オプションを確認してください。"),
    }
}

/// 本体が未起動と判明した場合だけ、DBを開く前に拡張の再試行を促す。
#[cfg(any(windows, target_os = "macos"))]
fn notify_desktop_wait(database: &Path, wait: bool) -> Result<bool, &'static str> {
    const ERROR: &str = "TimeInlay本体の起動状態を確認できませんでした。";
    if !wait || !desktop_waiting(database).map_err(|_| ERROR)? {
        return Ok(false);
    }
    let mut output = io::stdout().lock();
    writeln!(output, r#"{{"kind":"desktop_unavailable"}}"#)
        .and_then(|()| output.flush())
        .map_err(|_| "VS Codeへ本体の待機状態を通知できませんでした。")?;
    Ok(true)
}

/// 本体への接続を試みる前に、既存の通常ファイルを指す案件の保存先か確認する。
#[cfg(any(windows, target_os = "macos"))]
fn verify_catalog_file(database: &Path) -> Result<(), &'static str> {
    fs::symlink_metadata(database)
        .is_ok_and(|metadata| metadata.is_file())
        .then_some(())
        .ok_or(INVALID_CATALOG_PATH)
}

/// VS CodeのPIDをOSで照合するための数値へ変換する。
#[cfg(any(windows, target_os = "macos"))]
fn vscode_process_id(value: &OsStr) -> Result<u32, &'static str> {
    value
        .to_str()
        .and_then(|value| value.parse().ok())
        .filter(|pid| *pid != 0)
        .ok_or("VS CodeのプロセスIDが正しくありません。")
}

/// 案件DBを読み取り専用で開き、確定した区間の所属と時刻だけを表示する。
fn list_catalog(database: &Path) -> Result<(), &'static str> {
    let entries = CatalogRecording::list(database)
        .map_err(|_| "案件の確定済み記録を読み取れませんでした。")?;
    let mut output = io::stdout().lock();
    let write_error = |_| "案件の確定済み記録を表示できませんでした。";
    writeln!(
        output,
        "記録ID\t案件ID\t計測元\t開始UTCミリ秒\t終了UTCミリ秒"
    )
    .map_err(write_error)?;
    for entry in entries {
        let project = entry
            .target
            .project_id
            .map_or_else(|| "未分類".to_owned(), |id| id.to_string());
        let source = match entry.target.source {
            RecordingSource::Vscode => "VS Code",
            RecordingSource::Terminal => "ターミナル",
            RecordingSource::Chrome => "Chrome",
            RecordingSource::Manual => "手動入力",
        };
        writeln!(
            output,
            "{}\t{project}\t{source}\t{}\t{}",
            entry.id, entry.started_at_utc_ms, entry.ended_at_utc_ms
        )
        .map_err(write_error)?;
    }
    Ok(())
}

/// 二つの試験ファイルと専用DBを確認し、計測中だけDBの使用権を保持する。
fn with_trial_database(
    database: &OsStr,
    a: &OsStr,
    b: &OsStr,
    measure: impl FnOnce(&mut Tracker) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let database = Path::new(database);
    let a = PathBuf::from(a);
    let b = PathBuf::from(b);
    if !database.is_absolute() || !a.is_absolute() || !b.is_absolute() || a == b {
        return Err("試作用のDBと、互いに異なる試験ファイルA・Bの絶対パスを指定してください。");
    }
    if !a.is_file() || !b.is_file() {
        return Err("試験ファイルA・Bを確認できませんでした。");
    }
    if database.parent() != a.parent() || a.parent() != b.parent() || database == a || database == b
    {
        return Err("試験ファイルA・BとDBは、同じ試作用フォルダー内に指定してください。");
    }
    if fs::symlink_metadata(database).is_ok_and(|metadata| !metadata.is_file()) {
        return Err("試作用DBに通常のファイルを指定してください。");
    }
    let _recording_lock = acquire_recording_lock(database)?;
    let storage = Storage::open(database).map_err(|_| "試作用DBを開けませんでした。")?;
    measure(&mut Tracker::new(storage, a, b))
}

/// 稼働中の計測を別のプロセスが復旧しないよう、DB を開く前に使用権を確保する。
fn acquire_recording_lock(database: &Path) -> Result<File, &'static str> {
    let mut lock_path = database.as_os_str().to_owned();
    lock_path.push(".lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|_| "試作用DBのロックファイルを開けませんでした。")?;
    // プロセスの終了で OS がロックを解放する。競合時も同じファイルを使うため削除しない。
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err("試作用DBは別の計測プロセスが使用中です。"),
        Err(TryLockError::Error(_)) => Err("試作用DBを計測用にロックできませんでした。"),
    }
}

/// パイプの順序で受け取った確認結果を、同じスレッドで1件ずつ処理する。
fn record(tracker: &mut Tracker, mut input: impl BufRead) -> Result<(), &'static str> {
    let save_error = |_| "保存できないため計測を停止しました。";
    let mut line = Vec::new();
    loop {
        let message: Message = match read_message(&mut input, &mut line) {
            Ok(Some(message)) => message,
            Ok(None) => return tracker.disconnect().map_err(save_error),
            Err(error) => {
                tracker.disconnect().map_err(save_error)?;
                return Err(error);
            }
        };
        let at_utc_ms = utc_millis()?;
        match message {
            Message::File { path, generation } if path.is_absolute() => {
                tracker.observe(at_utc_ms, generation, &Observation::File(path))
            }
            Message::File { generation, .. } | Message::Unavailable { generation } => {
                tracker.observe(at_utc_ms, generation, &Observation::Unavailable)
            }
            Message::Outside { generation } => {
                tracker.observe(at_utc_ms, generation, &Observation::Outside)
            }
            Message::Session {
                generation,
                locked,
                sleeping,
            } => tracker.update_session(at_utc_ms, generation, locked, sleeping),
            Message::Activity { generation } => tracker.activity(at_utc_ms, generation),
            Message::Stop => return tracker.stop(at_utc_ms).map_err(save_error),
        }
        .map_err(save_error)?;
    }
}

/// 上限を超える行と改行されていない通知を拒否し、型の合うJSON通知を1件読む。
fn read_message<T: DeserializeOwned>(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
) -> Result<Option<T>, &'static str> {
    line.clear();
    let bytes_read = input
        .take(MAX_MESSAGE_BYTES + 1)
        .read_until(b'\n', line)
        .map_err(|_| "VS Codeから計測通知を受け取れませんでした。")?;
    if bytes_read == 0 {
        return Ok(None);
    }
    if bytes_read as u64 > MAX_MESSAGE_BYTES || !line.ends_with(b"\n") {
        return Err("VS Codeから不完全な計測通知を受け取りました。");
    }
    serde_json::from_slice(line)
        .map(Some)
        .map_err(|_| "VS Codeから不正な計測通知を受け取りました。")
}

/// 計測通知の受信時刻をUTCのUnix時刻（ミリ秒）で取得する。
fn utc_millis() -> Result<i64, &'static str> {
    let error = "計測時刻を取得できませんでした。";
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| error)?;
    i64::try_from(elapsed.as_millis()).map_err(|_| error)
}

/// 読み取り専用で確定済み区間を表示する。試験対象の実パスは表示しない。
fn list(database: &Path) -> Result<(), &'static str> {
    let entries = Storage::list(database).map_err(|_| "確定済み記録を読み取れませんでした。")?;
    let mut output = io::stdout().lock();
    let write_error = |_| "確定済み記録を表示できませんでした。";
    writeln!(
        output,
        "ID\t試験対象\t開始（UTC Unixミリ秒）\t終了（UTC Unixミリ秒）"
    )
    .map_err(write_error)?;
    for entry in entries {
        writeln!(
            output,
            "{}\t{}\t{}\t{}",
            entry.id,
            entry.target.label(),
            entry.started_at_utc_ms,
            entry.ended_at_utc_ms
        )
        .map_err(write_error)?;
    }
    output.flush().map_err(write_error)
}

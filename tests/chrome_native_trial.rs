//! 実際の試験用ホストと標準入出力で通信し、一時 SQLite に確定した記録を検証する。

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BINARY: &str = env!("CARGO_BIN_EXE_timeinlay-chrome-host");
const ORIGIN: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// 試験用ホストの子プロセスと、期限つきで応答を受けるための読み取り処理を保持する。
struct NativeHost {
    child: Child,
    frames: Receiver<io::Result<Option<Value>>>,
    reader: Option<JoinHandle<()>>,
}

impl NativeHost {
    /// 子プロセスの一時ファイルをこの試験のフォルダー内に作らせ、フレームの読み取りを開始する。
    fn spawn(temporary_directory: &Path) -> Self {
        let child = Command::new(BINARY)
            .arg(ORIGIN)
            .arg("--observation-fixture")
            .env("TMP", temporary_directory)
            .env("TEMP", temporary_directory)
            .env("TMPDIR", temporary_directory)
            .env("LOCALAPPDATA", temporary_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("Chrome試験用ホストを起動できませんでした。");
        let (sender, frames) = mpsc::channel();
        let mut host = Self {
            child,
            frames,
            reader: None,
        };
        let mut output = host
            .child
            .stdout
            .take()
            .expect("標準出力を開けませんでした。");
        host.reader = Some(thread::spawn(move || {
            loop {
                let frame = read_frame(&mut output);
                let finished = !matches!(&frame, Ok(Some(_)));
                if sender.send(frame).is_err() || finished {
                    break;
                }
            }
        }));
        host
    }

    /// ホストから次の応答またはストリームの終了を期限つきで受け取る。
    fn receive(&self) -> Option<Value> {
        self.frames
            .recv_timeout(READ_TIMEOUT)
            .expect("Chrome試験用ホストから応答を受け取れませんでした。")
            .expect("ホストの応答を読み取れませんでした。")
    }

    /// 指定した照会番号が次の要求として届くことを確認する。
    fn expect_sample(&self, sequence: u64) {
        assert_eq!(
            self.receive(),
            Some(json!({"kind": "sample", "sequence": sequence}))
        );
    }

    /// JSON をネイティブバイト順の長さで囲んでホストへ送る。
    fn send(&mut self, message: Value) {
        let body = serde_json::to_vec(&message).expect("試験応答を JSON に変換できませんでした。");
        let length = u32::try_from(body.len()).expect("試験応答が長すぎます。");
        let mut frame = length.to_ne_bytes().to_vec();
        frame.extend_from_slice(&body);
        self.write(&frame);
    }

    /// 標準入力へ試験用フレームを送り、ホストへ直ちに渡す。
    fn write(&mut self, bytes: &[u8]) {
        let input = self
            .child
            .stdin
            .as_mut()
            .expect("標準入力を開けませんでした。");
        input
            .write_all(bytes)
            .expect("試験応答を送信できませんでした。");
        input
            .flush()
            .expect("試験応答の送信を完了できませんでした。");
    }

    /// 終了を待ち、応答を閉じても終了しない場合は試験を失敗させる。
    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + READ_TIMEOUT;
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .expect("終了状態を確認できませんでした。")
            {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "Chrome試験用ホストが終了しませんでした。"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for NativeHost {
    /// 検証に失敗しても、子プロセスとフレームの読み取り処理を終了して回収する。
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// フレームの境界での終了を区別し、サイズ制限内の JSON 応答を読み込む。
fn read_frame(input: &mut impl Read) -> io::Result<Option<Value>> {
    let mut header = [0; 4];
    match input.read_exact(&mut header[..1]) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    input.read_exact(&mut header[1..])?;
    let length = u32::from_ne_bytes(header) as usize;
    if !(1..=4096).contains(&length) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = [0; 4096];
    input.read_exact(&mut body[..length])?;
    serde_json::from_slice(&body[..length])
        .map(Some)
        .map_err(io::Error::other)
}

/// 架空のスプレッドシートの確認応答を作る。
fn sheet(sequence: u64, id: &str) -> Value {
    json!({"kind": "document", "sequence": sequence, "service": "sheets", "document_id": id})
}

/// 照会を継続した文書 A と B だけが一度ずつ確定し、切替前の遅延応答を無視する。
#[test]
fn records_one_interval_per_document_and_ignores_stale_replies() {
    let directory = tempfile::tempdir().expect("試験用フォルダーを作成できませんでした。");
    let mut host = NativeHost::spawn(directory.path());

    for sequence in 1..=4 {
        host.expect_sample(sequence);
        host.send(sheet(sequence, "TimeInlay_Trial_Sheet_A"));
    }

    host.expect_sample(5);
    host.send(json!({"kind": "invalidated"}));
    host.send(sheet(5, "TimeInlay_Trial_Sheet_A"));
    for sequence in 6..=9 {
        host.expect_sample(sequence);
        host.send(sheet(5, "TimeInlay_Trial_Sheet_A"));
        host.send(sheet(sequence, "TimeInlay_Trial_Sheet_B"));
    }

    host.expect_sample(10);
    host.send(sheet(10, "TimeInlay_Trial_Unregistered"));
    host.expect_sample(11);
    host.send(json!({"kind": "unavailable", "sequence": 11}));
    host.send(json!({"kind": "stop"}));

    assert_eq!(
        host.receive(),
        Some(json!({"kind": "result", "a_records": 1, "b_records": 1}))
    );
    assert_eq!(host.receive(), None);
    assert!(host.wait_for_exit().success());
}

/// 最大サイズを超えるフレームを、本文を待たずに拒否する。
#[test]
fn rejects_oversized_frame_before_reading_its_body() {
    let directory = tempfile::tempdir().expect("試験用フォルダーを作成できませんでした。");
    let mut host = NativeHost::spawn(directory.path());
    host.expect_sample(1);
    host.write(&4097u32.to_ne_bytes());

    assert_eq!(host.receive(), None);
    assert!(!host.wait_for_exit().success());
}

/// 固定観測では既存の案件DBがあっても、診断の開始応答から案件計測へ移らない。
#[test]
fn fixture_never_opens_the_application_catalog() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let app_data = directory.path().join("com.timeinlay.report");
    std::fs::create_dir(&app_data)?;
    let database = app_data.join("timeinlay.sqlite3");
    drop(timeinlay_prototype::projects::ProjectCatalog::open(
        &database,
    )?);
    let before = std::fs::read(&database)?;
    let mut host = NativeHost::spawn(directory.path());
    host.expect_sample(1);
    host.send(json!({"kind": "start_catalog"}));
    assert_eq!(host.receive(), None);
    assert!(!host.wait_for_exit().success());
    assert_eq!(std::fs::read(&database)?, before);
    assert_eq!(std::fs::read_dir(&app_data)?.count(), 1);
    Ok(())
}

/// Windowsで実操作を記録する通常起動では、Chrome以外が用意した標準入出力を拒否する。
#[cfg(windows)]
#[test]
fn live_host_rejects_stdio_from_a_different_process() {
    let result = Command::new(BINARY)
        .arg(ORIGIN)
        .arg("--parent-window=0")
        .stdin(Stdio::piped())
        .output()
        .expect("Chrome試験用ホストを起動できませんでした。");
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
}

//! 実際の試作実行ファイルを強制終了し、同じ一時 DB で復旧を検証する。

use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

const BINARY: &str = env!("CARGO_BIN_EXE_timeinlay-prototype");

/// DB にコミットされた途中保存の ID と時刻を保持する。
struct Checkpoint {
    id: i64,
    started_at_utc_ms: i64,
    last_saved_at_utc_ms: i64,
}

/// 試験途中の失敗でも、起動した計測プロセスを終了して回収する。
struct Recorder(Child);

impl Drop for Recorder {
    /// 子プロセスが残っていれば終了し、一時 DB を閉じるのを待つ。
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 同じ試験対象と DB を使って計測を起動するコマンドを作る。
fn record_command(db: &Path, a: &Path, b: &Path) -> Command {
    let mut command = Command::new(BINARY);
    command.arg("record").arg(db).arg(a).arg(b);
    command
}

/// 計測側を書き換えず、途中保存がコミットされた後の値だけを取得する。
fn checkpoint(db: &Path) -> rusqlite::Result<Option<Checkpoint>> {
    if !db.exists() {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let schema: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if schema == 0 {
        return Ok(None);
    }
    connection
        .query_row(
            "SELECT id, started_at_utc_ms, last_saved_at_utc_ms FROM active_checkpoint",
            [],
            |row| {
                Ok(Checkpoint {
                    id: row.get(0)?,
                    started_at_utc_ms: row.get(1)?,
                    last_saved_at_utc_ms: row.get(2)?,
                })
            },
        )
        .optional()
}

/// 架空ファイルの確認を送り、1 秒以上の途中保存を実際に読めるまで待つ。
fn wait_for_checkpoint(
    recorder: &mut Recorder,
    db: &Path,
    file: &Path,
) -> Result<Checkpoint, Box<dyn Error>> {
    let input = recorder
        .0
        .stdin
        .as_mut()
        .ok_or_else(|| io::Error::other("試作プロセスの標準入力が開いていません。"))?;
    let message = serde_json::json!({"kind": "file", "path": file});
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(saved) = checkpoint(db)?
            && saved.last_saved_at_utc_ms - saved.started_at_utc_ms >= 1_000
        {
            return Ok(saved);
        }
        writeln!(input, "{message}")?;
        thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "試験区間の途中保存が見つかりません。",
    )
    .into())
}

/// 実行ファイルの読み取り専用コマンドで確定記録だけを取得する。
fn list(db: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let output = Command::new(BINARY).arg("list").arg(db).output()?;
    assert!(
        output.status.success(),
        "確定記録を一覧表示できませんでした。{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .skip(1)
        .map(str::to_owned)
        .collect())
}

/// 計測中の DB を再取得させず、強制終了後は同じ ID と最後の保存値で一度だけ復旧する。
#[test]
fn recovers_a_killed_process_checkpoint_once() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let a = directory.path().join("A.txt");
    let b = directory.path().join("B.txt");
    let db = directory.path().join("trial.sqlite3");
    fs::write(&a, "")?;
    fs::write(&b, "")?;

    let mut recorder = Recorder(record_command(&db, &a, &b).stdin(Stdio::piped()).spawn()?);
    let saved = wait_for_checkpoint(&mut recorder, &db, &a)?;
    assert!(list(&db)?.is_empty(), "途中保存が一覧に見えています。");

    let duplicate = record_command(&db, &a, &b).output()?;
    assert!(
        !duplicate.status.success(),
        "別のプロセスが稼働中の DB を開きました。"
    );
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("別の計測プロセスが使用中"));
    assert!(list(&db)?.is_empty(), "稼働中の計測区間が確定されました。");

    // 標準入力を開いたまま終了させ、通信切断時の通常確定を実行させない。
    recorder.0.kill()?;
    assert!(!recorder.0.wait()?.success());
    let saved_at_exit =
        checkpoint(&db)?.ok_or_else(|| io::Error::other("強制終了後の途中保存がありません。"))?;
    assert_eq!(saved_at_exit.id, saved.id);
    assert_eq!(saved_at_exit.started_at_utc_ms, saved.started_at_utc_ms);
    assert!(saved_at_exit.last_saved_at_utc_ms >= saved.last_saved_at_utc_ms);
    assert!(list(&db)?.is_empty(), "参照操作が途中保存を確定しました。");

    let expected = format!(
        "{}\tA\t{}\t{}",
        saved_at_exit.id, saved_at_exit.started_at_utc_ms, saved_at_exit.last_saved_at_utc_ms
    );
    for _ in 0..2 {
        let output = record_command(&db, &a, &b).output()?;
        assert!(
            output.status.success(),
            "同じ試験 DB で再起動できませんでした。{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(list(&db)?.as_slice(), std::slice::from_ref(&expected));
        assert!(checkpoint(&db)?.is_none(), "復旧後に途中保存が残りました。");
    }
    Ok(())
}

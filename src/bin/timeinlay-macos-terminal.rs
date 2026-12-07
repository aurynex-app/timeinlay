//! macOS標準Terminalの前面作業を個人の案件DBに記録する。

#[cfg(any(target_os = "macos", test))]
#[path = "macos_terminal/protocol.rs"]
mod protocol;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(all(test, not(target_os = "macos")), allow(dead_code))]
#[path = "macos_terminal/recorder.rs"]
mod recorder;

use std::process::ExitCode;

/// 利用者が指定した既存案件DBで、対応OSの計測を開始する。
fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    let result = recorder::run();
    #[cfg(not(target_os = "macos"))]
    let result: Result<(), &'static str> =
        Err("この端末ではmacOS標準Terminalの案件計測を開始できません。");

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

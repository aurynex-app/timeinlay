//! Windowsのセッションが操作可能かを確認し、入力内容を取得せず最後の操作時刻だけを読む。

use std::ptr::{addr_of, null_mut};
use std::time::Instant;

use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_UNLOCK,
    WTSActive, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// 現在のセッションで最後の入力が届いたtickと、取得時点の入力経過・単調時刻。
pub struct SessionInput {
    pub tick: u32,
    pub age_ms: u32,
    pub sampled_at: Instant,
}

/// プロセスが所属するWindowsセッションを照会する。
pub fn process_session_id(process_id: u32) -> Option<u32> {
    let mut session_id = 0;
    // SAFETY: セッションIDを書き込める領域を渡す。
    let success = unsafe { ProcessIdToSessionId(process_id, &mut session_id) };
    (success != 0).then_some(session_id)
}

/// 現在のセッションが指定のセッションに一致し、アクティブかつロック解除済みかを確認する。
pub fn is_active_unlocked_session(session_id: u32) -> bool {
    let mut buffer = null_mut();
    let mut length = 0;
    // SAFETY: ローカルの現在セッションに限定し、戻り値用の領域を渡す。
    let success = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut length,
        )
    };
    if success == 0 || buffer.is_null() {
        return false;
    }
    let info = buffer.cast::<WTSINFOEXW>();
    let allowed = length as usize >= size_of::<WTSINFOEXW>()
        // SAFETY: Windowsが返した領域のサイズとレベルを確認し、必要な数値だけを読む。
        && unsafe {
            if addr_of!((*info).Level).read_unaligned() != 1 {
                false
            } else {
                let data = addr_of!((*info).Data.WTSInfoExLevel1);
                addr_of!((*data).SessionId).read_unaligned() == session_id
                    && addr_of!((*data).SessionState).read_unaligned() == WTSActive
                    && addr_of!((*data).SessionFlags).read_unaligned() as u32
                        == WTS_SESSIONSTATE_UNLOCK
            }
        };
    // SAFETY: 成功したWTSQuerySessionInformationWから渡された領域を一度だけ解放する。
    unsafe { WTSFreeMemory(buffer.cast()) };
    allowed
}

/// セッションの最終入力と経過を取得し、起動後tickの周回を考慮して値を検証する。
pub fn last_input() -> Option<SessionInput> {
    let mut input = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: サイズを指定した書き込み領域を渡し、入力のtickだけを取得する。
    if unsafe { GetLastInputInfo(&mut input) } == 0 {
        return None;
    }
    // SAFETY: 起動後のtickを取得する。OSの状態は変更しない。
    let current = unsafe { GetTickCount64() };
    let sampled_at = Instant::now();
    let age_ms = (current as u32).wrapping_sub(input.dwTime);
    (u64::from(input.dwTime) <= current && age_ms <= i32::MAX as u32).then_some(SessionInput {
        tick: input.dwTime,
        age_ms,
        sampled_at,
    })
}

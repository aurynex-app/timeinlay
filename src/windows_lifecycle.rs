//! Windowsの前面切替、セッション、電源を専用スレッドで監視し、計測側に状態の変化だけを渡す。

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, ProcessIdToSessionId, WTSRegisterSessionNotification,
    WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_SYSTEM_FOREGROUND,
    GetMessageW, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostMessageW,
    PostQuitMessage, RegisterClassW, UnregisterClassW, WINEVENT_OUTOFCONTEXT, WM_CLOSE,
    WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_OVERLAPPED, WTS_SESSION_LOCK,
    WTS_SESSION_UNLOCK,
};
use windows_sys::core::{PCWSTR, w};

const WINDOW_CLASS: PCWSTR = w!("TimeInlayWindowsLifecycle");

/// 現在のWindowsセッションで受信した、計測対象の再確認が必要な通知。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleSignal {
    ForegroundChanged,
    Lock,
    Unlock,
    Suspend,
    ResumeAutomatic,
    ResumeUser,
}

/// 通知で確認した停止状態と、通知のたびに更新される世代。起動時の実状態は別途照会する。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LifecycleSnapshot {
    pub generation: u64,
    pub locked: bool,
    pub sleeping: bool,
}

impl LifecycleSnapshot {
    /// 通知ごとに以前の確認を無効にし、ロックとスリープを独立に更新する。
    fn update(&mut self, signal: LifecycleSignal) -> Option<()> {
        self.generation = self.generation.checked_add(1)?;
        match signal {
            LifecycleSignal::ForegroundChanged => {}
            LifecycleSignal::Lock => self.locked = true,
            LifecycleSignal::Unlock => self.locked = false,
            LifecycleSignal::Suspend => self.sleeping = true,
            LifecycleSignal::ResumeAutomatic | LifecycleSignal::ResumeUser => {
                self.sleeping = false;
            }
        }
        Some(())
    }
}

/// 観測スレッドと計測スレッドが共有する、停止時に無効となる状態。
type SharedSnapshot = Arc<Mutex<Option<LifecycleSnapshot>>>;

/// Windows通知を受信するスレッドを所有し、計測側から状態を参照できるようにする。
pub struct LifecycleMonitor {
    snapshot: SharedSnapshot,
    window: usize,
    worker: Option<JoinHandle<()>>,
}

impl LifecycleMonitor {
    /// 通知の登録完了を待ってから監視を返す。コールバックは専用スレッド上で短時間に処理する。
    pub fn start(
        on_signal: impl FnMut(LifecycleSignal) + Send + 'static,
    ) -> Result<Self, &'static str> {
        let snapshot = Arc::new(Mutex::new(Some(LifecycleSnapshot::default())));
        let receiver_snapshot = Arc::clone(&snapshot);
        let (ready, registered) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("timeinlay-windows-lifecycle".to_owned())
            .spawn(move || observe(receiver_snapshot, Box::new(on_signal), ready))
            .map_err(|_| "Windowsの状態を監視するスレッドを起動できませんでした。")?;
        match registered.recv() {
            Ok(Ok(window)) => Ok(Self {
                snapshot,
                window,
                worker: Some(worker),
            }),
            result => {
                let _ = worker.join();
                match result {
                    Ok(Err(message)) => Err(message),
                    _ => Err("Windowsの状態監視を開始できませんでした。"),
                }
            }
        }
    }

    /// 監視が有効なときだけ、現在の通知世代と停止状態を返す。
    pub fn snapshot(&self) -> Option<LifecycleSnapshot> {
        self.snapshot.lock().ok().and_then(|state| *state)
    }
}

impl Drop for LifecycleMonitor {
    /// 監視を無効にし、通知用ウィンドウを作成したスレッドで終了させる。
    fn drop(&mut self) {
        {
            let mut current = self
                .snapshot
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if current.take().is_some() {
                // SAFETY: 監視状態を無効にするまでウィンドウは破棄されない。ポストは待機しない。
                unsafe { PostMessageW(self.window as HWND, WM_CLOSE, 0, 0) };
            }
        }
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

/// ウィンドウが所有するWin32の登録と、破棄前に無効化する監視状態。
struct ReceiverWindow {
    handle: HWND,
    instance: HINSTANCE,
    session_registered: bool,
    foreground_hook: HWINEVENTHOOK,
    snapshot: SharedSnapshot,
}

impl ReceiverWindow {
    /// 電源通知用の非表示ウィンドウを作り、セッションと前面切替の通知を登録する。
    fn create(snapshot: SharedSnapshot) -> Result<Self, &'static str> {
        // SAFETY: NULLを指定し、現在の実行ファイルのモジュールハンドルを取得する。
        let instance = unsafe { GetModuleHandleW(null()) };
        if instance.is_null() {
            return Err("Windowsの状態監視に必要なモジュールを取得できませんでした。");
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(receive_message),
            hInstance: instance,
            lpszClassName: WINDOW_CLASS,
            ..WNDCLASSW::default()
        };
        // SAFETY: 静的なクラス名と有効なウィンドウプロシージャーを渡す。
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err("Windowsの状態監視用ウィンドウのクラスを登録できませんでした。");
        }
        let mut receiver = Self {
            handle: null_mut(),
            instance,
            session_registered: false,
            foreground_hook: null_mut(),
            snapshot,
        };
        // SAFETY: 登録済みのクラスから、親を持たない非表示ウィンドウを作る。
        receiver.handle = unsafe {
            CreateWindowExW(
                0,
                WINDOW_CLASS,
                null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if receiver.handle.is_null() {
            return Err("Windowsの状態監視用ウィンドウを作成できませんでした。");
        }
        // SAFETY: 作成済みのウィンドウを、現在のセッションの通知だけに登録する。
        receiver.session_registered =
            unsafe { WTSRegisterSessionNotification(receiver.handle, NOTIFY_FOR_THIS_SESSION) }
                != 0;
        if !receiver.session_registered {
            return Err("Windowsのロック通知を登録できませんでした。");
        }
        // SAFETY: 現在のデスクトップの前面切替だけを、受信スレッドのメッセージループへ届ける。
        receiver.foreground_hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(receive_foreground_change),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if receiver.foreground_hook.is_null() {
            return Err("Windowsの前面切替通知を登録できませんでした。");
        }
        Ok(receiver)
    }
}

impl Drop for ReceiverWindow {
    /// 状態を無効にしてから、同じスレッドで通知の登録とウィンドウを解除する。
    fn drop(&mut self) {
        self.snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        // SAFETY: 成功した登録だけを解除し、作成元のスレッドで破棄する。
        unsafe {
            if !self.foreground_hook.is_null() {
                UnhookWinEvent(self.foreground_hook);
            }
            if self.session_registered {
                WTSUnRegisterSessionNotification(self.handle);
            }
            if !self.handle.is_null() {
                DestroyWindow(self.handle);
            }
            UnregisterClassW(WINDOW_CLASS, self.instance);
        }
    }
}

/// 受信スレッドでのみ使う、現在のセッションIDと通知の届け先。
struct ReceiverState {
    session_id: u32,
    snapshot: SharedSnapshot,
    on_signal: RefCell<Box<dyn FnMut(LifecycleSignal) + Send>>,
}

thread_local! {
    static RECEIVER: RefCell<Option<ReceiverState>> = const { RefCell::new(None) };
}

/// 通知ウィンドウを作り、停止するまでWindowsのメッセージを受信する。
fn observe(
    snapshot: SharedSnapshot,
    on_signal: Box<dyn FnMut(LifecycleSignal) + Send>,
    ready: mpsc::SyncSender<Result<usize, &'static str>>,
) {
    let mut session_id = 0;
    // SAFETY: 現在のプロセスだけを照会し、セッションIDを書き込める領域を渡す。
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) } == 0 {
        let _ = ready.send(Err("Windowsの現在のセッションを確認できませんでした。"));
        return;
    }
    RECEIVER.replace(Some(ReceiverState {
        session_id,
        snapshot: Arc::clone(&snapshot),
        on_signal: RefCell::new(on_signal),
    }));
    let window = match ReceiverWindow::create(Arc::clone(&snapshot)) {
        Ok(window) => window,
        Err(message) => {
            let _ = ready.send(Err(message));
            return;
        }
    };
    if ready.send(Ok(window.handle as usize)).is_err() {
        return;
    }
    let mut message = MSG::default();
    // SAFETY: 書き込み可能なMSGを指定し、作成元のスレッドのメッセージだけを取得する。
    while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
        if !snapshot.lock().is_ok_and(|state| state.is_some()) {
            break;
        }
        // SAFETY: GetMessageWが成功したメッセージをウィンドウプロシージャーへ渡す。
        unsafe { DispatchMessageW(&message) };
    }
}

/// 自セッションのロック通知とシステムの電源通知を受信し、停止時はループを終了する。
unsafe extern "system" fn receive_message(
    window: HWND,
    message: u32,
    parameter: WPARAM,
    data: LPARAM,
) -> LRESULT {
    let signal = match (message, parameter as u32) {
        (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK) => LifecycleSignal::Lock,
        (WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK) => LifecycleSignal::Unlock,
        (WM_POWERBROADCAST, PBT_APMSUSPEND) => LifecycleSignal::Suspend,
        (WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC) => LifecycleSignal::ResumeAutomatic,
        (WM_POWERBROADCAST, PBT_APMRESUMESUSPEND) => LifecycleSignal::ResumeUser,
        (WM_CLOSE, _) => {
            // SAFETY: このウィンドウを所有するスレッドに終了を通知する。
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        // SAFETY: 観測と無関係なメッセージはWin32の標準処理に渡す。
        _ => return unsafe { DefWindowProcW(window, message, parameter, data) },
    };
    RECEIVER.with_borrow(|state| {
        if let Some(state) = state
            && (message != WM_WTSSESSION_CHANGE || u32::try_from(data) == Ok(state.session_id))
        {
            publish(state, signal);
        }
    });
    (message == WM_POWERBROADCAST) as LRESULT
}

/// 前面が変わった事実だけを通知し、ウィンドウやイベントの付帯情報を取り込まない。
unsafe extern "system" fn receive_foreground_change(
    _hook: HWINEVENTHOOK,
    event: u32,
    _window: HWND,
    _object_id: i32,
    _child_id: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        RECEIVER.with_borrow(|state| {
            if let Some(state) = state {
                publish(state, LifecycleSignal::ForegroundChanged);
            }
        });
    }
}

/// 世代と状態を先に公開し、共有ロックを解放してから受信側へ通知する。
fn publish(receiver: &ReceiverState, signal: LifecycleSignal) {
    if let Ok(mut snapshot) = receiver.snapshot.lock()
        && let Some(state) = snapshot.as_mut()
        && state.update(signal).is_some()
    {
        drop(snapshot);
        if let Ok(mut on_signal) = receiver.on_signal.try_borrow_mut()
            && catch_unwind(AssertUnwindSafe(|| on_signal(signal))).is_ok()
        {
            return;
        }
    }
    receiver
        .snapshot
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    // SAFETY: 受信側が処理できなくなったため、所有スレッドに監視終了を通知する。
    unsafe { PostQuitMessage(1) };
}

#[cfg(test)]
mod tests {
    //! OSのメッセージを発生させず、停止状態の独立性と確認の無効化を確認する。

    use super::{LifecycleSignal, LifecycleSnapshot};

    /// 自動復帰はロックを解除せず、アップデートのたびに古い世代を無効にする。
    #[test]
    fn resume_keeps_lock_until_unlock() {
        let mut state = LifecycleSnapshot::default();
        assert!(state.update(LifecycleSignal::Lock).is_some());
        assert!(state.update(LifecycleSignal::Suspend).is_some());
        assert!(state.update(LifecycleSignal::ResumeAutomatic).is_some());
        assert_eq!(
            state,
            LifecycleSnapshot {
                generation: 3,
                locked: true,
                sleeping: false
            }
        );
        assert!(state.update(LifecycleSignal::Unlock).is_some());
        assert_eq!(
            state,
            LifecycleSnapshot {
                generation: 4,
                locked: false,
                sleeping: false
            }
        );
    }

    /// スリープの受信前でも復帰通知があれば、通知前の照合結果を使い続けない。
    #[test]
    fn resume_without_suspend_advances_generation() {
        let mut state = LifecycleSnapshot::default();
        assert!(state.update(LifecycleSignal::ResumeAutomatic).is_some());
        assert!(state.update(LifecycleSignal::ResumeUser).is_some());
        assert_eq!(
            state,
            LifecycleSnapshot {
                generation: 2,
                locked: false,
                sleeping: false
            }
        );
    }

    /// 停止中の前面切替は、ロックとスリープを解除せずに古い対象確認だけを無効にする。
    #[test]
    fn foreground_change_preserves_both_blockers() {
        let mut state = LifecycleSnapshot::default();
        assert!(state.update(LifecycleSignal::Lock).is_some());
        assert!(state.update(LifecycleSignal::Suspend).is_some());
        assert!(state.update(LifecycleSignal::ForegroundChanged).is_some());
        assert_eq!(
            state,
            LifecycleSnapshot {
                generation: 3,
                locked: true,
                sleeping: true
            }
        );
    }
}

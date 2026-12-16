//! Windowsの前面、ブラウザーの操作欄へのフォーカス移動、入力時刻を接続元のChromeに絞って確認する。

use std::io;
use std::marker::PhantomData;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use timeinlay_prototype::recording_status::CatalogRecorderHealth;
use timeinlay_prototype::windows_lifecycle::{LifecycleMonitor, LifecycleSnapshot};
use timeinlay_prototype::windows_session::{
    is_active_unlocked_session, last_input, process_session_id,
};
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    AutomationElementMode_Full, CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationElement, IUIAutomationFocusChangedEventHandler,
    IUIAutomationFocusChangedEventHandler_Impl, IUIAutomationTreeWalker, TreeScope_Element,
    UIA_CONTROLTYPE_ID, UIA_ClassNamePropertyId, UIA_ControlTypePropertyId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_NativeWindowHandlePropertyId,
    UIA_ProcessIdPropertyId, UIA_TabItemControlTypeId,
};
use windows_core::{BSTR, Ref};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, PeekNamedPipe};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId,
};

use super::activity::WindowInput;

const PIPE_ERROR: &str = "Chromeとの名前付きパイプ接続を確認できませんでした。";
const CONTROL_FOCUS_WATCH_ERROR: &str = "Chromeの操作欄のフォーカス監視を開始できませんでした。";
const CONTROL_ANCESTOR_LIMIT: usize = 16;
const CONTROL_LOOKUP_TIMEOUT_MS: u32 = 50;

/// WindowsとUI Automationからの観測失効を同じ計測接続に通知する。
type ChangeCallback = dyn Fn() + Send + Sync;

/// Chromeのプロセスとセッションを保持し、Windowsの前面・ロック・電源通知を監視する。
pub(super) struct ChromeWindows {
    process: OwnedHandle,
    process_id: u32,
    session_id: u32,
    lifecycle: LifecycleMonitor,
    browser_controls: BrowserControlFocus,
}

impl ChromeWindows {
    /// 標準入力を読み始める前に、両方のパイプの接続先を照合して監視を開始する。
    pub(super) fn new(on_change: impl Fn() + Send + Sync + 'static) -> Result<Self, &'static str> {
        let input = io::stdin();
        let output = io::stdout();
        let input_handle = input.as_raw_handle();
        let output_handle = output.as_raw_handle();
        let process_id = paired_pipe_server(input_handle, output_handle)
            .filter(|&id| id != std::process::id())
            .ok_or(PIPE_ERROR)?;
        // SAFETY: 実行ファイルの名前と生存状態を確認するための権限だけでプロセスを開く。
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                process_id,
            )
        };
        if handle.is_null() {
            return Err("Chromeのブラウザープロセスを開けませんでした。");
        }
        // SAFETY: OpenProcessが返した成功時のハンドルを一度だけ所有する。
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        if !input_pipe_connected(input_handle) {
            return Err(PIPE_ERROR);
        }
        let session_id = process_session_id(std::process::id())
            .filter(|&session_id| Some(session_id) == process_session_id(process_id))
            .ok_or("同じWindowsセッションのChrome接続を確認できませんでした。")?;
        if !is_chrome_process(&process) || !process_is_alive(&process) {
            return Err("Chromeのブラウザープロセスを確認できませんでした。");
        }
        let on_change: Arc<ChangeCallback> = Arc::new(on_change);
        let browser_controls = BrowserControlFocus::start(process_id, Arc::clone(&on_change))
            .map_err(|_| CONTROL_FOCUS_WATCH_ERROR)?;
        let lifecycle = LifecycleMonitor::start(move |_| on_change())?;
        Ok(Self {
            process,
            process_id,
            session_id,
            lifecycle,
            browser_controls,
        })
    }

    /// 入力時刻の前後でブラウザープロセス、前面ウィンドウ、セッション、通知世代を照合する。
    pub(super) fn sample(&self) -> Result<Option<WindowInput>, &'static str> {
        let before = self.snapshot()?;
        if before.locked || before.sleeping || !self.process_and_session_active() {
            return Ok(None);
        }
        let Some(window_id) = foreground_for(self.process_id) else {
            return Ok(None);
        };
        let Some(input) = last_input() else {
            return Ok(None);
        };
        if !self.process_and_session_active()
            || foreground_for(self.process_id) != Some(window_id)
            || self.snapshot()? != before
        {
            return Ok(None);
        }
        Ok(Some(WindowInput {
            window_id,
            generation: before.generation,
            tick: input.tick,
            age_ms: input.age_ms,
            sampled_at: input.sampled_at,
        }))
    }

    /// 前面・電源とブラウザーの操作欄への移動から照会の世代を得る。
    fn snapshot(&self) -> Result<LifecycleSnapshot, &'static str> {
        let mut state = self
            .lifecycle
            .snapshot()
            .ok_or("Windowsの前面と電源の監視が終了しました。")?;
        state.generation = state
            .generation
            .checked_add(self.browser_controls.generation.load(Ordering::Acquire))
            .filter(|generation| *generation < u64::MAX)
            .ok_or("Chromeのフォーカス監視の通知回数が上限に達しました。")?;
        Ok(state)
    }

    /// 案件計測へ、Windowsで確認したスリープとロックだけを通知する。
    pub(super) fn stopped_health(&self) -> Result<Option<CatalogRecorderHealth>, &'static str> {
        let state = self.snapshot()?;
        Ok(if state.sleeping {
            Some(CatalogRecorderHealth::Sleeping)
        } else if state.locked {
            Some(CatalogRecorderHealth::Locked)
        } else {
            None
        })
    }

    /// ブラウザープロセスが生存し、同じセッションが操作可能かを確認する。
    fn process_and_session_active(&self) -> bool {
        process_is_alive(&self.process) && is_active_unlocked_session(self.session_id)
    }
}

/// ウィンドウを持たない計測スレッドで、Chromeの操作欄のフォーカス通知を購読する。
struct BrowserControlFocus {
    automation: IUIAutomation2,
    handler: IUIAutomationFocusChangedEventHandler,
    generation: Arc<AtomicU64>,
    _apartment: ComApartment,
}

impl BrowserControlFocus {
    /// 固定の識別情報をキャッシュし、タブと検索欄の候補に使う祖先の照会を準備する。
    fn start(process_id: u32, on_change: Arc<ChangeCallback>) -> windows_core::Result<Self> {
        let process_id = i32::try_from(process_id)
            .map_err(|_| windows_core::Error::from_hresult(E_INVALIDARG))?;
        // SAFETY: 計測スレッドにはウィンドウがなく、COMはこのスレッドで初期化・解除する。
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        let apartment = ComApartment(PhantomData);
        let generation = Arc::new(AtomicU64::new(0));
        let notifications = ControlFocusNotifications {
            process_id,
            generation: Arc::clone(&generation),
            on_change,
        };
        // SAFETY: COMを初期化済み。識別に必要なプロパティだけを指定する。
        let (automation, handler) = unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            automation.SetAutoSetFocus(false)?;
            automation.SetConnectionTimeout(CONTROL_LOOKUP_TIMEOUT_MS)?;
            automation.SetTransactionTimeout(CONTROL_LOOKUP_TIMEOUT_MS)?;
            let ancestor_cache = automation.CreateCacheRequest()?;
            ancestor_cache.SetTreeScope(TreeScope_Element)?;
            ancestor_cache.SetTreeFilter(&automation.RawViewCondition()?)?;
            ancestor_cache.AddProperty(UIA_ProcessIdPropertyId)?;
            ancestor_cache.AddProperty(UIA_ClassNamePropertyId)?;
            ancestor_cache.AddProperty(UIA_ControlTypePropertyId)?;
            ancestor_cache.AddProperty(UIA_NativeWindowHandlePropertyId)?;
            let handler: IUIAutomationFocusChangedEventHandler = BrowserControlEvents {
                notifications,
                walker: automation.RawViewWalker()?,
                ancestor_cache,
            }
            .into();
            let cache = automation.CreateCacheRequest()?;
            cache.SetTreeScope(TreeScope_Element)?;
            cache.SetAutomationElementMode(AutomationElementMode_Full)?;
            cache.AddProperty(UIA_ProcessIdPropertyId)?;
            cache.AddProperty(UIA_ClassNamePropertyId)?;
            cache.AddProperty(UIA_ControlTypePropertyId)?;
            automation.AddFocusChangedEventHandler(&cache, &handler)?;
            (automation, handler)
        };
        Ok(Self {
            automation,
            handler,
            generation,
            _apartment: apartment,
        })
    }
}

impl Drop for BrowserControlFocus {
    /// 購読を開始したスレッドで解除し、後からCOMを終了する。
    fn drop(&mut self) {
        // SAFETY: COMが有効な元のスレッドで、登録時と同じハンドラーを渡す。
        let _ = unsafe {
            self.automation
                .RemoveFocusChangedEventHandler(&self.handler)
        };
    }
}

/// このスレッド内で成功したCOM初期化を所有する。
struct ComApartment(PhantomData<Rc<()>>);

impl Drop for ComApartment {
    /// 全てのUI Automation参照を解放した後で、同じスレッドのCOMを終了する。
    fn drop(&mut self) {
        // SAFETY: COM初期化の成功と対応し、他スレッドへ移動しない。
        unsafe { CoUninitialize() };
    }
}

/// 確認済みの操作欄への移動を、現在の照会世代と計測スレッドに伝える。
struct ControlFocusNotifications {
    process_id: i32,
    generation: Arc<AtomicU64>,
    on_change: Arc<ChangeCallback>,
}

impl ControlFocusNotifications {
    /// 同じChromeの操作欄に移ったか、タブが文書内か判定できない場合に照会を失効させる。
    fn focus_changed(
        &self,
        process_id: i32,
        class_name: impl FnOnce() -> Option<BSTR>,
        native_control: impl FnOnce(UIA_CONTROLTYPE_ID, &str) -> Option<bool>,
    ) {
        if process_id != self.process_id {
            return;
        }
        let should_invalidate = class_name().is_some_and(|name| {
            if name == "Tab" {
                native_control(UIA_TabItemControlTypeId, "TabStrip") != Some(false)
            } else if name == "Textfield" {
                native_control(UIA_EditControlTypeId, "FindBarView") == Some(true)
            } else {
                name == "OmniboxViewViews"
            }
        });
        if !should_invalidate {
            return;
        }
        let _ = self
            .generation
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
                generation.checked_add(1)
            });
        (self.on_change)();
    }
}

/// 通知元の固定メタデータと、操作欄候補の祖先からブラウザー自身の操作欄を見分ける。
#[windows_core::implement(IUIAutomationFocusChangedEventHandler)]
struct BrowserControlEvents {
    notifications: ControlFocusNotifications,
    walker: IUIAutomationTreeWalker,
    ancestor_cache: IUIAutomationCacheRequest,
}

impl BrowserControlEvents {
    /// 指定した操作欄のクラスをトップレベルの窓に照合し、文書内の同名要素を除外する。
    fn is_native_control(
        &self,
        sender: &IUIAutomationElement,
        process_id: i32,
        control_type: UIA_CONTROLTYPE_ID,
        ancestor_class: &str,
    ) -> Option<bool> {
        // SAFETY: 通知元そのものから祖先をたどり、操作欄の識別に登録したプロパティだけを読む。
        unsafe {
            if sender.CachedControlType().ok() != Some(control_type) {
                return Some(false);
            }
            let deadline =
                Instant::now() + Duration::from_millis(u64::from(CONTROL_LOOKUP_TIMEOUT_MS));
            let mut ancestor = sender.clone();
            let mut in_browser_control = false;
            for _ in 0..CONTROL_ANCESTOR_LIMIT {
                if Instant::now() >= deadline {
                    return None;
                }
                let parent = self
                    .walker
                    .GetParentElementBuildCache(&ancestor, &self.ancestor_cache)
                    .ok()?;
                if Instant::now() >= deadline {
                    return None;
                }
                if parent.CachedProcessId().ok()? != process_id
                    || parent.CachedControlType().ok()? == UIA_DocumentControlTypeId
                {
                    return Some(false);
                }
                in_browser_control |= parent.CachedClassName().ok()? == ancestor_class;
                let window = parent.CachedNativeWindowHandle().ok()?;
                if !window.0.is_null() {
                    let root = GetAncestor(window.0, GA_ROOT);
                    return (!root.is_null()).then_some(in_browser_control && root == window.0);
                }
                ancestor = parent;
            }
        }
        None
    }
}

impl IUIAutomationFocusChangedEventHandler_Impl for BrowserControlEvents_Impl {
    /// キャッシュのPIDとクラスから候補を選び、タブと検索欄の候補で祖先を確認する。
    fn HandleFocusChangedEvent(
        &self,
        sender: Ref<'_, IUIAutomationElement>,
    ) -> windows_core::Result<()> {
        let Some(sender) = sender.as_ref() else {
            return Ok(());
        };
        // SAFETY: PIDとクラスは登録時に指定したキャッシュに含まれる。
        unsafe {
            if let Ok(process_id) = sender.CachedProcessId() {
                self.notifications.focus_changed(
                    process_id,
                    || sender.CachedClassName().ok(),
                    |control_type, ancestor_class| {
                        self.is_native_control(sender, process_id, control_type, ancestor_class)
                    },
                );
            }
        }
        Ok(())
    }
}

/// 両方のパイプを同じプロセスが作成したことをWindowsの照会結果で確認する。
fn paired_pipe_server(input: HANDLE, output: HANDLE) -> Option<u32> {
    if input == output {
        return None;
    }
    let process_id = pipe_server_process_id(input)?;
    (pipe_server_process_id(output) == Some(process_id)).then_some(process_id)
}

/// Chromeと互換のパイプ端点から、カーネルが保持するサーバーPIDを取得する。
fn pipe_server_process_id(pipe: HANDLE) -> Option<u32> {
    if pipe.is_null() || pipe == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut process_id = 0;
    // SAFETY: 借りているハンドルを閉じず、PIDを書き込める領域だけを渡す。
    let queried = unsafe { GetNamedPipeServerProcessId(pipe, &mut process_id) };
    (queried != 0 && process_id != 0).then_some(process_id)
}

/// PIDの照会だけでは切断を区別できないため、初回の読み取り前に接続を確かめる。
fn input_pipe_connected(pipe: HANDLE) -> bool {
    // SAFETY: 入力の読み取りスレッドを起動する前に、データを消費せずに接続だけを確認する。
    unsafe { PeekNamedPipe(pipe, null_mut(), 0, null_mut(), null_mut(), null_mut()) != 0 }
}

/// 保持するプロセスハンドルを待ち時間0で照会し、終了したプロセスを除く。
fn process_is_alive(process: &OwnedHandle) -> bool {
    // SAFETY: Windowsから取得したプロセスハンドルを待ち時間0で照会する。
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

/// 照会した実行ファイル名がchrome.exeかを確認し、絶対パスは保持しない。
fn is_chrome_process(process: &OwnedHandle) -> bool {
    let mut image = vec![0_u16; 32_768];
    let mut length = image.len() as u32;
    // SAFETY: 所有しているハンドルと、指定した長さの書き込み領域を渡す。
    let queried = unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, image.as_mut_ptr(), &mut length)
    };
    queried != 0
        && image
            .get(..length as usize)
            .and_then(|path| path.rsplit(|unit| *unit == u16::from(b'\\')).next())
            .and_then(|name| String::from_utf16(name).ok())
            .is_some_and(|name| name.eq_ignore_ascii_case("chrome.exe"))
}

/// 前面ウィンドウを対象ブラウザーが所有する場合だけ、そのウィンドウの値を返す。
fn foreground_for(process_id: u32) -> Option<usize> {
    // SAFETY: 取得したHWNDはWin32の照会にだけ使用し、ポインターとして参照しない。
    let window = unsafe { GetForegroundWindow() };
    if window.is_null() {
        return None;
    }
    let mut owner = 0;
    // SAFETY: HWNDと、プロセスIDを書き込める領域を渡す。
    let thread = unsafe { GetWindowThreadProcessId(window, &mut owner) };
    (thread != 0 && owner == process_id).then_some(window as usize)
}

#[cfg(test)]
mod tests {
    //! 試験パイプでの接続照会と、フォーカス通知を失効させる条件を検証する。

    use std::ptr::null;
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_READ_DATA,
        FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS};

    use super::*;

    /// 接続先PIDを持つサーバーと、Chromeがホストへ継承する通常のクライアント端を作る。
    fn named_pipe(direction: u32, access: u32) -> (OwnedHandle, OwnedHandle) {
        static NEXT_PIPE: AtomicU32 = AtomicU32::new(0);
        let pipe_name = format!(
            r"\\.\pipe\timeinlay-test-chrome-{}-{}",
            std::process::id(),
            NEXT_PIPE.fetch_add(1, Ordering::Relaxed)
        );
        let name: Vec<_> = pipe_name.encode_utf16().chain([0]).collect();
        // SAFETY: 有効なパイプ名を指定し、ローカルの試験用インスタンスを1つ作る。
        let server = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                direction | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                0,
                0,
                null(),
            )
        };
        assert_ne!(
            server, INVALID_HANDLE_VALUE,
            "試験用のパイプを作れませんでした。"
        );
        // SAFETY: CreateNamedPipeWが返した成功時のハンドルを一度だけ所有する。
        let server = unsafe { OwnedHandle::from_raw_handle(server) };
        // SAFETY: 作成した試験用パイプのクライアント端を、指定された読み書き権限で開く。
        let client = unsafe {
            CreateFileW(
                name.as_ptr(),
                access | SYNCHRONIZE,
                0,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        assert_ne!(
            client, INVALID_HANDLE_VALUE,
            "試験用のパイプを開けませんでした。"
        );
        // SAFETY: CreateFileWが返した成功時のハンドルを一度だけ所有する。
        (server, unsafe { OwnedHandle::from_raw_handle(client) })
    }

    /// 読み取り専用・書き込み専用の別々のクライアント端から同じサーバーPIDを取得する。
    #[test]
    fn pairs_chrome_pipe_client_ends() {
        let (input_server, input) = named_pipe(PIPE_ACCESS_OUTBOUND, FILE_READ_DATA);
        let (_output_server, output) = named_pipe(PIPE_ACCESS_INBOUND, FILE_WRITE_DATA);
        let input = input.as_raw_handle();
        let output = output.as_raw_handle();
        assert_eq!(paired_pipe_server(input, output), Some(std::process::id()));
        assert_eq!(paired_pipe_server(input, input), None);
        assert_eq!(paired_pipe_server(input, INVALID_HANDLE_VALUE), None);
        assert!(input_pipe_connected(input));
        drop(input_server);
        assert!(!input_pipe_connected(input));
    }

    /// 接続したChrome自身の操作欄で照会を失効させ、文書内の同名要素は維持する。
    #[test]
    fn invalidates_only_for_the_connected_chrome_controls() {
        let notifications = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&notifications);
        let events = ControlFocusNotifications {
            process_id: 200,
            generation: Arc::new(AtomicU64::new(0)),
            on_change: Arc::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            }),
        };

        events.focus_changed(
            201,
            || panic!("別プロセスの要素を照会しました。"),
            |_, _| panic!("別プロセスの祖先を照会しました。"),
        );
        events.focus_changed(
            200,
            || None,
            |_, _| panic!("不明な要素の祖先を照会しました。"),
        );
        for class_name in ["RootWebArea", "Button"] {
            events.focus_changed(
                200,
                || Some(BSTR::from(class_name)),
                |_, _| panic!("候補外の要素の祖先を照会しました。"),
            );
        }
        events.focus_changed(200, || Some(BSTR::from("Tab")), |_, _| Some(false));
        for document_or_unconfirmed in [Some(false), None] {
            events.focus_changed(
                200,
                || Some(BSTR::from("Textfield")),
                |control_type, ancestor_class| {
                    assert_eq!(control_type, UIA_EditControlTypeId);
                    assert_eq!(ancestor_class, "FindBarView");
                    document_or_unconfirmed
                },
            );
        }
        assert_eq!(events.generation.load(Ordering::Relaxed), 0);
        assert_eq!(notifications.load(Ordering::Relaxed), 0);

        events.focus_changed(
            200,
            || Some(BSTR::from("OmniboxViewViews")),
            |_, _| panic!("アドレスバーの祖先を照会しました。"),
        );
        assert_eq!(events.generation.load(Ordering::Relaxed), 1);
        assert_eq!(notifications.load(Ordering::Relaxed), 1);

        events.focus_changed(
            200,
            || Some(BSTR::from("Tab")),
            |control_type, ancestor_class| {
                assert_eq!(control_type, UIA_TabItemControlTypeId);
                assert_eq!(ancestor_class, "TabStrip");
                Some(true)
            },
        );
        assert_eq!(events.generation.load(Ordering::Relaxed), 2);
        assert_eq!(notifications.load(Ordering::Relaxed), 2);

        events.focus_changed(200, || Some(BSTR::from("Tab")), |_, _| None);
        assert_eq!(events.generation.load(Ordering::Relaxed), 3);
        assert_eq!(notifications.load(Ordering::Relaxed), 3);

        events.focus_changed(200, || Some(BSTR::from("Textfield")), |_, _| Some(true));
        assert_eq!(events.generation.load(Ordering::Relaxed), 4);
        assert_eq!(notifications.load(Ordering::Relaxed), 4);
    }
}

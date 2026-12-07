//! Windowsで前面ウィンドウと入力時刻を確認し、計測へ観測結果だけを渡す。

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::from_mut;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use timeinlay_prototype::windows_session::{
    is_active_unlocked_session, last_input, process_session_id,
};
use windows::Win32::Foundation::HWND as AutomationHwnd;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationCondition,
    IUIAutomationElement, IUIAutomationFocusChangedEventHandler,
    IUIAutomationFocusChangedEventHandler_Impl, IUIAutomationTreeWalker, TreeScope_Descendants,
    UIA_AutomationIdPropertyId, UIA_EditControlTypeId,
};
use windows::core::BSTR;
use windows_core::Ref;
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, SetLastError, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetForegroundWindow, GetWindow, GetWindowThreadProcessId,
    IsWindowVisible,
};

const WINDOW_MARKER_PREFIX: &str = "timeinlay.timeinlay-prototype.catalog-window.";
const EDITOR_AREA: &str = "workbench.parts.editor";
const STATUS_BAR: &str = "workbench.parts.statusbar";
const WEB_AREA: &str = "RootWebArea";
const PROVIDER_TIMEOUT_MS: u32 = 100;
const FOCUS_BUDGET: Duration = Duration::from_millis(150);
const MAX_ANCESTORS: usize = 32;

/// 対象の同一性と操作の変化を調べるための、前面ウィンドウとセッションの入力時刻。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ForegroundSample {
    pub(crate) window_id: usize,
    pub(crate) focus_generation: u64,
    pub(crate) input_tick: u32,
    pub(crate) input_age_ms: u32,
    pub(crate) input_sampled_at: Instant,
}

/// 開いているVS Codeの候補プロセスを保持し、現在のデスクトップから観測する。
pub(crate) struct ForegroundGate {
    process: OwnedHandle,
    process_id: u32,
    session_id: u32,
    editor: Option<EditorFocus>,
}

impl ForegroundGate {
    /// 対象プロセスを確認し、終了後にPIDが再利用されても別のプロセスを採用しない。
    pub(crate) fn new(expected_pid: u32) -> Result<Self, &'static str> {
        let session_id = process_session_id(std::process::id())
            .filter(|session| Some(*session) == process_session_id(expected_pid))
            .ok_or("同じWindowsセッションのVS Codeプロセスを確認できませんでした。")?;
        // SAFETY: 読み取りと生存確認に必要な権限だけで対象プロセスを開く。
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                expected_pid,
            )
        };
        if handle.is_null() {
            return Err("VS Codeのプロセスを確認できませんでした。");
        }
        // SAFETY: 成功したOpenProcessのハンドルを一度だけ所有する。
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        if !is_code_candidate(&process) {
            return Err("対象プロセスをVS Codeとして確認できませんでした。");
        }
        Ok(Self {
            process,
            process_id: expected_pid,
            session_id,
            editor: None,
        })
    }

    /// 製品の接続では、拡張を起動したウィンドウとエディターの入力先まで照合する。
    pub(crate) fn with_editor_focus(mut self, key: &str) -> Result<Self, &'static str> {
        let focus = EditorFocus::new(key)
            .ok_or("WindowsのVS Codeの入力先を確認する準備ができませんでした。")?;
        self.editor = Some(focus);
        Ok(self)
    }

    /// セッションと前面を照合する。観測不能、背面、候補が複数のときは結果を返さない。
    pub(crate) fn sample(&self) -> Option<ForegroundSample> {
        if let Some(editor) = &self.editor {
            editor.unconfirmed_window.set(None);
        }
        // SAFETY: 取得したHWNDはWin32の照合にだけ用い、ポインターとして参照しない。
        let window = unsafe { GetForegroundWindow() };
        if window.is_null()
            || window_process_id(window) != Some(self.process_id)
            || !self.process_is_alive()
            || !is_active_unlocked_session(self.session_id)
        {
            return None;
        }
        let focus_generation = if let Some(editor) = &self.editor {
            editor.confirm(window, self.process_id)?
        } else {
            if !is_only_visible_window(window, self.process_id) {
                return None;
            }
            0
        };
        let input = last_input()?;
        // SAFETY: 照合中の前面切替を検知するため、取得した値を再確認する。
        if unsafe { GetForegroundWindow() } != window
            || window_process_id(window) != Some(self.process_id)
            || !self.process_is_alive()
            || !is_active_unlocked_session(self.session_id)
            || self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.generation() != focus_generation)
        {
            return None;
        }
        if let Some(editor) = &self.editor {
            editor.bound_window.set(Some(window as usize));
        }
        Some(ForegroundSample {
            window_id: window as usize,
            focus_generation,
            input_tick: input.tick,
            input_age_ms: input.age_ms,
            input_sampled_at: input.sampled_at,
        })
    }

    /// 直前に拡張の表示項目だけを照合できなかった前面と、確認時点のフォーカス世代。
    pub(crate) fn unconfirmed_window(&self) -> Option<(usize, u64)> {
        self.editor.as_ref()?.unconfirmed_window.get()
    }

    /// 対象プロセスの終了を待たずに確認できた場合だけ生存と判定する。
    fn process_is_alive(&self) -> bool {
        // SAFETY: 所有しているプロセスハンドルを、待ち時間0で照会する。
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }
}

/// 計測元ウィンドウのマーカーに、端末内で作った32桁の小文字16進数だけを許す。
pub(crate) fn valid_window_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|value| matches!(value, b'0'..=b'9' | b'a'..=b'f'))
}

/// このスレッドで初期化したCOMを、UI Automationの参照を解放した後で閉じる。
struct ComApartment(PhantomData<Rc<()>>);

impl Drop for ComApartment {
    /// COMを初期化した同じスレッドで終了する。
    fn drop(&mut self) {
        // SAFETY: 初期化に成功したスレッドにだけこの値を作り、別スレッドへ移動しない。
        unsafe { CoUninitialize() };
    }
}

/// フォーカスの変更を、要素のデータを参照せずに世代の更新だけで通知する。
#[windows::core::implement(IUIAutomationFocusChangedEventHandler)]
struct FocusEvents(Arc<AtomicU64>);

impl IUIAutomationFocusChangedEventHandler_Impl for FocusEvents_Impl {
    /// 同じウィンドウに戻った場合にも、以前のエディター照会を失効させる。
    fn HandleFocusChangedEvent(
        &self,
        _: Ref<'_, IUIAutomationElement>,
    ) -> windows::core::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// UI Automationで拡張のウィンドウとMonaco入力面を照合し、直前の要素を一件だけ保持する。
struct EditorFocus {
    automation: IUIAutomation2,
    walker: IUIAutomationTreeWalker,
    marker: IUIAutomationCondition,
    handler: IUIAutomationFocusChangedEventHandler,
    epoch: Arc<AtomicU64>,
    previous: RefCell<Option<IUIAutomationElement>>,
    bound_window: Cell<Option<usize>>,
    unconfirmed_window: Cell<Option<(usize, u64)>>,
    _apartment: ComApartment,
}

impl EditorFocus {
    /// マーカーの一致条件とフォーカス変更の購読を、読み取り専用のCOMクライアントに設定する。
    fn new(key: &str) -> Option<Self> {
        if !valid_window_key(key) {
            return None;
        }
        // SAFETY: 専用CLIの計測スレッドを初期化し、以下の参照は別スレッドへ移さない。
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .ok()?;
        let apartment = ComApartment(PhantomData);
        let epoch = Arc::new(AtomicU64::new(0));
        let handler: IUIAutomationFocusChangedEventHandler = FocusEvents(Arc::clone(&epoch)).into();
        // SAFETY: 同じスレッドでCOMを初期化済み。検索条件以外の要素の内容は要求しない。
        let (automation, walker, marker) = unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            automation.SetAutoSetFocus(false).ok()?;
            automation.SetConnectionTimeout(PROVIDER_TIMEOUT_MS).ok()?;
            automation.SetTransactionTimeout(PROVIDER_TIMEOUT_MS).ok()?;
            let walker = automation.RawViewWalker().ok()?;
            let id = VARIANT::from(BSTR::from(format!("{WINDOW_MARKER_PREFIX}{key}")));
            let marker = automation
                .CreatePropertyCondition(UIA_AutomationIdPropertyId, &id)
                .ok()?;
            automation
                .AddFocusChangedEventHandler(None::<&IUIAutomationCacheRequest>, &handler)
                .ok()?;
            (automation, walker, marker)
        };
        Some(Self {
            automation,
            walker,
            marker,
            handler,
            epoch,
            previous: RefCell::new(None),
            bound_window: Cell::new(None),
            unconfirmed_window: Cell::new(None),
            _apartment: apartment,
        })
    }

    /// 照会や入力の途中のフォーカス変更を、現在の世代と比較する。
    fn generation(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// 同じウィンドウ内の通常のファイルエディターと、拡張が表示した一意のマーカーを確認する。
    fn confirm(&self, window: HWND, process: u32) -> Option<u64> {
        let process = i32::try_from(process).ok()?;
        let generation = self.generation();
        let start = Instant::now();
        // SAFETY: COMを初期化したスレッドで、焦点と構造を示すメタデータだけを読む。
        let focused = unsafe {
            let root = self
                .automation
                .ElementFromHandle(AutomationHwnd(window))
                .ok()?;
            let focused = self.automation.GetFocusedElement().ok()?;
            if root.CurrentProcessId().ok()? != process || !editor_metadata(&focused, process)? {
                return None;
            }
            let workbench = self.workbench(&focused, &root, process, start)?;
            let markers = workbench
                .FindAll(TreeScope_Descendants, &self.marker)
                .ok()?;
            let visible = markers.Length().ok()? == 1
                && markers.GetElement(0).ok().is_some_and(|marker| {
                    self.confirm_status_bar(&marker, &workbench, process, start)
                        .is_some()
                });
            self.confirm_keyboard_focus(&focused, start)?;
            if !visible {
                let window_id = window as usize;
                if self
                    .bound_window
                    .get()
                    .is_none_or(|bound| bound == window_id)
                    && self.generation() == generation
                    && start.elapsed() <= FOCUS_BUDGET
                    && GetForegroundWindow() == window
                {
                    self.unconfirmed_window.set(Some((window_id, generation)));
                }
                return None;
            }
            focused
        };
        if self.generation() != generation || start.elapsed() > FOCUS_BUDGET {
            return None;
        }
        let mut previous = self.previous.borrow_mut();
        // SAFETY: 保持する前回の要素と今回の要素は、同じCOMクライアントが取得した参照。
        let changed = match previous.as_ref() {
            Some(previous) => !unsafe { self.automation.CompareElements(previous, &focused) }
                .ok()?
                .as_bool(),
            None => false,
        };
        *previous = Some(focused);
        if changed {
            let next = generation.checked_add(1)?;
            self.epoch
                .compare_exchange(generation, next, Ordering::SeqCst, Ordering::SeqCst)
                .ok()?;
            return (start.elapsed() <= FOCUS_BUDGET).then_some(next);
        }
        (self.generation() == generation && start.elapsed() <= FOCUS_BUDGET).then_some(generation)
    }

    /// フォーカス要素が指定のウィンドウの編集領域に属する場合だけ、その作業画面を返す。
    fn workbench(
        &self,
        focused: &IUIAutomationElement,
        root: &IUIAutomationElement,
        process: i32,
        start: Instant,
    ) -> Option<IUIAutomationElement> {
        let mut element = focused.clone();
        let mut in_editor = false;
        let mut workbench = None;
        for _ in 0..MAX_ANCESTORS {
            if start.elapsed() > FOCUS_BUDGET {
                return None;
            }
            // SAFETY: 同じCOMクライアントの祖先を辿り、固定の自動化識別子だけを比較する。
            unsafe {
                if element.CurrentProcessId().ok()? != process {
                    return None;
                }
                if self
                    .automation
                    .CompareElements(&element, root)
                    .ok()?
                    .as_bool()
                {
                    return workbench;
                }
                let id = element.CurrentAutomationId().ok()?;
                if id == EDITOR_AREA {
                    if in_editor
                        || workbench.is_some()
                        || element.CurrentIsOffscreen().ok()?.as_bool()
                    {
                        return None;
                    }
                    in_editor = true;
                } else if id == WEB_AREA {
                    if !in_editor || workbench.is_some() {
                        return None;
                    }
                    workbench = Some(element.clone());
                }
                element = self.walker.GetParentElement(&element).ok()?;
            }
        }
        None
    }

    /// 照合用の識別子が同じ作業画面の可視のステータスバー内にあることを確かめる。
    fn confirm_status_bar(
        &self,
        marker: &IUIAutomationElement,
        workbench: &IUIAutomationElement,
        process: i32,
        start: Instant,
    ) -> Option<()> {
        let mut element = marker.clone();
        let mut in_status_bar = false;
        for _ in 0..MAX_ANCESTORS {
            if start.elapsed() > FOCUS_BUDGET {
                return None;
            }
            // SAFETY: 固定の識別子と表示状態を比較し、表示文字列や値を取得しない。
            unsafe {
                if element.CurrentProcessId().ok()? != process
                    || element.CurrentIsOffscreen().ok()?.as_bool()
                {
                    return None;
                }
                if self
                    .automation
                    .CompareElements(&element, workbench)
                    .ok()?
                    .as_bool()
                {
                    return in_status_bar.then_some(());
                }
                let id = element.CurrentAutomationId().ok()?;
                if id == STATUS_BAR {
                    in_status_bar = true;
                } else if id == WEB_AREA {
                    return None;
                }
                element = self.walker.GetParentElement(&element).ok()?;
            }
        }
        None
    }

    /// マーカーの検索中にフォーカスが別の要素に変わっていないことを確認する。
    fn confirm_keyboard_focus(&self, editor: &IUIAutomationElement, start: Instant) -> Option<()> {
        if start.elapsed() > FOCUS_BUDGET {
            return None;
        }
        // SAFETY: 現在の入力先の同一性だけを問い合わせる。
        unsafe {
            let focused = self.automation.GetFocusedElement().ok()?;
            (self
                .automation
                .CompareElements(editor, &focused)
                .ok()?
                .as_bool()
                && focused.CurrentHasKeyboardFocus().ok()?.as_bool())
            .then_some(())
        }
    }
}

impl Drop for EditorFocus {
    /// COMを終了するより先に、登録したフォーカスの購読を解除する。
    fn drop(&mut self) {
        // SAFETY: 同じCOMクライアントに登録したハンドラーだけを解除する。
        let _ = unsafe {
            self.automation
                .RemoveFocusChangedEventHandler(&self.handler)
        };
    }
}

/// VS Codeの入力面の型・クラス・複数行属性だけを読み、本文・名前・値は参照しない。
fn editor_metadata(element: &IUIAutomationElement, process: i32) -> Option<bool> {
    // SAFETY: COMクライアントが取得したフォーカス要素から、型とフォーカスの情報だけを取得する。
    unsafe {
        if element.CurrentProcessId().ok()? != process
            || element.CurrentControlType().ok()? != UIA_EditControlTypeId
            || !element.CurrentHasKeyboardFocus().ok()?.as_bool()
            || element.CurrentIsOffscreen().ok()?.as_bool()
            || element.CurrentAriaRole().ok()? != "textbox"
        {
            return Some(false);
        }
        let classes = element.CurrentClassName().ok()?;
        let properties = element.CurrentAriaProperties().ok()?;
        Some(is_monaco_input(
            &classes.to_string(),
            &properties.to_string(),
        ))
    }
}

/// Monacoの従来エディターとEditContextを、単行入力や統合ターミナルと区別する。
fn is_monaco_input(classes: &str, properties: &str) -> bool {
    classes
        .split_ascii_whitespace()
        .any(|class| matches!(class, "inputarea" | "native-edit-context"))
        && properties
            .split(';')
            .any(|property| property == "multiline=true")
}

/// 実行ファイル名を試験用の候補確認にのみ使い、パスや名称を保持しない。
fn is_code_candidate(process: &OwnedHandle) -> bool {
    let mut executable = vec![0_u16; 32_768];
    let mut length = executable.len() as u32;
    // SAFETY: 所有するハンドルと、指定した長さのUTF-16書き込み領域を渡す。
    let success = unsafe {
        QueryFullProcessImageNameW(
            process.as_raw_handle(),
            0,
            executable.as_mut_ptr(),
            &mut length,
        )
    };
    if success == 0 {
        return false;
    }
    let Some(basename) = executable
        .get(..length as usize)
        .and_then(|path| path.rsplit(|unit| *unit == u16::from(b'\\')).next())
        .and_then(|name| String::from_utf16(name).ok())
    else {
        return false;
    };
    basename.eq_ignore_ascii_case("Code.exe")
        || basename.eq_ignore_ascii_case("Code - Insiders.exe")
}

/// ウィンドウを所有するプロセスを取得し、消滅などによる照会失敗を区別する。
fn window_process_id(window: HWND) -> Option<u32> {
    let mut process_id = 0;
    // SAFETY: HWNDを参照せずWin32へ渡し、プロセスIDを書き込める領域を指定する。
    let thread_id = unsafe { GetWindowThreadProcessId(window, &mut process_id) };
    (thread_id != 0 && process_id != 0).then_some(process_id)
}

/// ウィンドウ列挙中に、前面の対象と別の候補がないか照合する。
struct WindowSearch {
    foreground: HWND,
    process_id: u32,
    found_foreground: bool,
}

/// 表示中かつ所有者のない対象ウィンドウが、前面の1件だけであることを確かめる。
fn is_only_visible_window(foreground: HWND, process_id: u32) -> bool {
    let mut search = WindowSearch {
        foreground,
        process_id,
        found_foreground: false,
    };
    // SAFETY: EnumWindowsは同期的に呼び出すので、その間だけ状態を参照できる。
    let complete = unsafe { EnumWindows(Some(visit_window), from_mut(&mut search) as LPARAM) };
    complete != 0 && search.found_foreground
}

/// 候補が前面と異なる場合やその所有者を確認できない場合は、列挙を中断する。
unsafe extern "system" fn visit_window(window: HWND, data: LPARAM) -> i32 {
    // SAFETY: 呼び出し元のEnumWindowsが有効なWindowSearchを同期的に渡す。
    let search = unsafe { &mut *(data as *mut WindowSearch) };
    // SAFETY: 列挙が渡したウィンドウをWin32の照会にだけ用いる。
    if window_process_id(window) != Some(search.process_id)
        || unsafe { IsWindowVisible(window) } == 0
    {
        return 1;
    }
    // SAFETY: 所有者が存在しない場合と照会に失敗した場合を区別する。
    let owner = unsafe {
        SetLastError(0);
        GetWindow(window, GW_OWNER)
    };
    if !owner.is_null() {
        return 1;
    }
    // SAFETY: 直前のGetWindowが設定したスレッドのエラー値を読み取る。
    if unsafe { GetLastError() } != 0 || window != search.foreground {
        return 0;
    }
    search.found_foreground = true;
    1
}

#[cfg(test)]
mod tests {
    //! 照合に用いるウィンドウ識別子と、エディターへ限定する属性を検証する。

    use super::*;

    /// 固定形式のマーカー以外をUI Automationの条件に使用しないことを確認する。
    #[test]
    fn validates_opaque_window_keys() {
        assert!(valid_window_key("0123456789abcdef0123456789abcdef"));
        for invalid in [
            "",
            "x123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcdeF",
        ] {
            assert!(!valid_window_key(invalid));
        }
    }

    /// Monacoの両入力方式だけを受け付け、単行入力やターミナルのテキストを除外する。
    #[test]
    fn requires_a_multiline_monaco_input() {
        assert!(is_monaco_input(
            "inputarea mouse-cursor-text",
            "required=false;multiline=true;editable=true"
        ));
        assert!(is_monaco_input("native-edit-context", "multiline=true"));
        assert!(!is_monaco_input("xterm-helper-textarea", "multiline=true"));
        assert!(!is_monaco_input("alternate-inputarea", "multiline=true"));
        assert!(!is_monaco_input(
            "inputarea",
            "multiline=false;description=multiline=true"
        ));
        assert!(!is_monaco_input("search-input", "multiline=false"));
    }
}

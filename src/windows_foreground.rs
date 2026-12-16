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
    TreeScope_Element, UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId,
    UIA_ControlTypePropertyId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_NamePropertyId,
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
const ACTIVE_FRAME: &str = "active-frame";
const PROVIDER_TIMEOUT_MS: u32 = 100;
const FOCUS_BUDGET: Duration = Duration::from_millis(150);

/// 前面の操作場所、指示欄のフォーカス、生成状態、直前と同じCodexフレームかを表す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VscodeSurface {
    Editor,
    Codex {
        prompt: bool,
        generating: bool,
        same_frame: bool,
    },
}

/// 対象の同一性と操作の変化を調べるための、前面ウィンドウとセッションの入力時刻。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ForegroundSample {
    pub(crate) window_id: usize,
    pub(crate) focus_generation: u64,
    pub(crate) surface: VscodeSurface,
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

    /// 接続元のウィンドウと入力先を照合し、対応する拡張との接続だけCodexも区別する。
    pub(crate) fn with_editor_focus(
        mut self,
        key: &str,
        allow_codex: bool,
    ) -> Result<Self, &'static str> {
        let focus = EditorFocus::new(key, allow_codex)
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
        let (confirmed, surface) = if let Some(editor) = &self.editor {
            // 同じ Code.exe に属する別の窓では、他の接続のチャットやマーカーを探索しない。
            if editor
                .bound_window
                .get()
                .is_some_and(|bound| bound != window as usize)
            {
                return None;
            }
            let (focus, surface) = editor.confirm_with_retry(window, self.process_id)?;
            (Some(focus), surface)
        } else {
            if !is_only_visible_window(window, self.process_id) {
                return None;
            }
            (None, VscodeSurface::Editor)
        };
        let focus_generation = confirmed.as_ref().map_or(0, |focus| focus.generation);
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
            editor.previous.replace(confirmed);
            editor.bound_window.set(Some(window as usize));
        }
        Some(ForegroundSample {
            window_id: window as usize,
            focus_generation,
            surface,
            input_tick: input.tick,
            input_age_ms: input.age_ms,
            input_sampled_at: input.sampled_at,
        })
    }

    /// 直前に拡張の表示項目だけを照合できなかった前面と、確認時点のフォーカス世代。
    pub(crate) fn unconfirmed_window(&self) -> Option<(usize, u64, bool)> {
        self.editor.as_ref()?.unconfirmed_window.get()
    }

    /// 前面の VS Code で Codex に対応した接続だけ、次の入力先変更を待てるようにする。
    pub(crate) fn foreground_focus_generation(&self) -> Option<u64> {
        let editor = self.editor.as_ref()?;
        editor.codex.as_ref()?;
        // SAFETY: 前面の HWND は所有プロセスの照合にだけ使用する。
        let window = unsafe { GetForegroundWindow() };
        (editor
            .bound_window
            .get()
            .is_none_or(|bound| bound == window as usize)
            && window_process_id(window) == Some(self.process_id))
        .then(|| editor.generation())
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

/// UI Automation側で固定のラベルだけを比較し、名前や入力値を取得しないための条件。
struct CodexConditions {
    frame: IUIAutomationCondition,
    stop_button: IUIAutomationCondition,
}

impl CodexConditions {
    /// 対応する拡張との接続時だけ、Codexの文書と生成停止ボタンの照合条件を作る。
    fn new(automation: &IUIAutomation2) -> Option<Self> {
        // SAFETY: 同じCOMクライアントで、要素の型と固定ラベルの一致条件だけを作る。
        unsafe {
            let frame = automation
                .CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(BSTR::from("Codex")))
                .ok()?;
            let button = automation
                .CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &VARIANT::from(UIA_ButtonControlTypeId.0),
                )
                .ok()?;
            let stop_ja = automation
                .CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(BSTR::from("停止")))
                .ok()?;
            let stop_en = automation
                .CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(BSTR::from("Stop")))
                .ok()?;
            let stop = automation.CreateOrCondition(&stop_ja, &stop_en).ok()?;
            let stop_button = automation.CreateAndCondition(&button, &stop).ok()?;
            Some(Self { frame, stop_button })
        }
    }

    /// 入力先を含むフレーム自身がCodexの文書であることを確認する。
    fn confirm_frame(&self, element: &IUIAutomationElement) -> Option<()> {
        // SAFETY: 検索範囲を対象要素自身に限定し、子要素の一致を採用しない。
        unsafe {
            if element.CurrentControlType().ok()? != UIA_DocumentControlTypeId
                || !element.CurrentIsEnabled().ok()?.as_bool()
            {
                return None;
            }
            element.FindFirst(TreeScope_Element, &self.frame).ok()?;
        }
        Some(())
    }

    /// 入力先のフレーム内だけで、可視かつ有効な生成停止ボタンを照合する。
    fn generating(&self, frame: &IUIAutomationElement, process: i32) -> Option<bool> {
        // SAFETY: 固定条件に合うボタンのプロセスと表示状態、クラスだけを照会する。
        unsafe {
            let buttons = frame
                .FindAll(TreeScope_Descendants, &self.stop_button)
                .ok()?;
            let mut found = false;
            for index in 0..buttons.Length().ok()? {
                let button = buttons.GetElement(index).ok()?;
                if button.CurrentProcessId().ok()? != process
                    || !is_composer_stop(
                        &button.CurrentClassName().ok()?.to_string(),
                        button.CurrentIsEnabled().ok()?.as_bool(),
                        button.CurrentIsOffscreen().ok()?.as_bool(),
                    )
                {
                    continue;
                }
                if found {
                    return Some(false);
                }
                found = true;
            }
            Some(found)
        }
    }
}

/// 停止ボタンのうち、現在使える入力欄のボタンだけを生成中の根拠とする。
fn is_composer_stop(classes: &str, enabled: bool, offscreen: bool) -> bool {
    enabled && !offscreen && has_class(classes, "size-token-button-composer")
}

/// 入力先から外へ辿ったとき、エディターまたはCodexのどの構造まで確認できたかを示す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusPath {
    EditorInput,
    EditorArea,
    WebContent,
    InnerDocument,
    CodexFrame,
    WebviewDocument,
    Webview,
    Overlay,
    Workbench,
}

impl FocusPath {
    /// 拡張側がCodexに未対応なら、従来どおりMonaco以外は照合を開始しない。
    fn start(monaco: bool, allow_codex: bool) -> Option<Self> {
        match (monaco, allow_codex) {
            (true, _) => Some(Self::EditorInput),
            (false, true) => Some(Self::WebContent),
            (false, false) => None,
        }
    }

    /// 固定の階層数には依存せず、異なる入力面や余分な文書を跨いだ場合は除外する。
    fn ancestor(self, id: &str, classes: &str) -> Option<Self> {
        match (self, id) {
            (Self::EditorInput, EDITOR_AREA) => Some(Self::EditorArea),
            (Self::WebContent, WEB_AREA) => Some(Self::InnerDocument),
            (Self::WebContent | Self::InnerDocument, ACTIVE_FRAME) => Some(Self::CodexFrame),
            (Self::CodexFrame, WEB_AREA) => Some(Self::WebviewDocument),
            (Self::EditorArea | Self::Overlay, WEB_AREA) => Some(Self::Workbench),
            (_, EDITOR_AREA | ACTIVE_FRAME | WEB_AREA) => None,
            (Self::WebviewDocument, _) if has_class(classes, "webview") => Some(Self::Webview),
            (Self::Webview, _) if has_class(classes, "webview-overlay-content") => {
                Some(Self::Overlay)
            }
            _ => Some(self),
        }
    }
}

/// クラス名の部分一致で別の操作部品を採用しないよう、空白区切りの名前を比較する。
fn has_class(classes: &str, expected: &str) -> bool {
    classes
        .split_ascii_whitespace()
        .any(|class| class == expected)
}

/// 前面と入力の照合が完了した時点の要素、Codexフレーム、フォーカス世代を一組で保持する。
struct ConfirmedFocus {
    element: IUIAutomationElement,
    frame: Option<IUIAutomationElement>,
    generation: u64,
}

/// 同じCodexフレーム内で通知済みの移動だけ二重加算を避け、複数の通知はそのまま残す。
fn confirmed_generation(
    previous: u64,
    current: u64,
    changed: bool,
    same_frame: bool,
) -> Option<u64> {
    if changed && !(same_frame && current > previous) {
        current.checked_add(1)
    } else {
        Some(current)
    }
}

/// UI Automationで拡張のウィンドウと入力面を照合し、直前の確認結果を一件だけ保持する。
struct EditorFocus {
    automation: IUIAutomation2,
    walker: IUIAutomationTreeWalker,
    status_bar: IUIAutomationCondition,
    marker: IUIAutomationCondition,
    codex: Option<CodexConditions>,
    handler: IUIAutomationFocusChangedEventHandler,
    epoch: Arc<AtomicU64>,
    previous: RefCell<Option<ConfirmedFocus>>,
    bound_window: Cell<Option<usize>>,
    unconfirmed_window: Cell<Option<(usize, u64, bool)>>,
    _apartment: ComApartment,
}

impl EditorFocus {
    /// マーカーの一致条件とフォーカス変更の購読を、読み取り専用のCOMクライアントに設定する。
    fn new(key: &str, allow_codex: bool) -> Option<Self> {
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
        let (automation, walker, status_bar, marker, codex) = unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            automation.SetAutoSetFocus(false).ok()?;
            automation.SetConnectionTimeout(PROVIDER_TIMEOUT_MS).ok()?;
            automation.SetTransactionTimeout(PROVIDER_TIMEOUT_MS).ok()?;
            let walker = automation.RawViewWalker().ok()?;
            let status_bar = automation
                .CreatePropertyCondition(
                    UIA_AutomationIdPropertyId,
                    &VARIANT::from(BSTR::from(STATUS_BAR)),
                )
                .ok()?;
            let id = VARIANT::from(BSTR::from(format!("{WINDOW_MARKER_PREFIX}{key}")));
            let marker = automation
                .CreatePropertyCondition(UIA_AutomationIdPropertyId, &id)
                .ok()?;
            let codex = if allow_codex {
                Some(CodexConditions::new(&automation)?)
            } else {
                None
            };
            automation
                .AddFocusChangedEventHandler(None::<&IUIAutomationCacheRequest>, &handler)
                .ok()?;
            (automation, walker, status_bar, marker, codex)
        };
        Some(Self {
            automation,
            walker,
            status_bar,
            marker,
            codex,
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

    /// プロバイダーの応答が遅れた場合だけ、同じ照会内で入力先から一度取り直す。
    /// ウィンドウ・フォーカスの変更や対象外の即時判定では再試行しない。
    fn confirm_with_retry(
        &self,
        window: HWND,
        process: u32,
    ) -> Option<(ConfirmedFocus, VscodeSurface)> {
        let generation = self.generation();
        let start = Instant::now();
        let result = self.confirm(window, process);
        if result.is_some() || self.codex.is_none()
            || !retry_slow_confirmation(start.elapsed(), generation, self.generation())
            // SAFETY: 取得した前面ハンドルを直前のウィンドウと比較するだけで参照しない。
            || unsafe { GetForegroundWindow() } != window
            || window_process_id(window) != Some(process)
        {
            return result;
        }
        self.unconfirmed_window.set(None);
        let confirmed = self.confirm(window, process)?;
        (confirmed.0.generation == generation).then_some(confirmed)
    }

    /// 同じウィンドウ内の入力面と拡張が表示した一意のマーカーを確認する。
    fn confirm(&self, window: HWND, process: u32) -> Option<(ConfirmedFocus, VscodeSurface)> {
        let process = i32::try_from(process).ok()?;
        let generation = self.generation();
        let start = Instant::now();
        // SAFETY: COMを初期化したスレッドで、焦点と構造を示すメタデータだけを読む。
        let (focused, frame, prompt, generating) = unsafe {
            let root = self
                .automation
                .ElementFromHandle(AutomationHwnd(window))
                .ok()?;
            let focused = self.automation.GetFocusedElement().ok()?;
            if root.CurrentProcessId().ok()? != process
                || focused.CurrentProcessId().ok()? != process
                || !focused.CurrentHasKeyboardFocus().ok()?.as_bool()
                || focused.CurrentIsOffscreen().ok()?.as_bool()
            {
                return None;
            }
            let (workbench, frame) = self.workbench(&focused, &root, process, start)?;
            // 画面全体でマーカーを全件検索すると長い会話や差分表示も走査してしまう。
            // ステータスバーを先に特定し、その内部で一意性と所属ウィンドウを確認する。
            let visible = workbench
                .FindFirst(TreeScope_Descendants, &self.status_bar)
                .and_then(|bar| bar.FindAll(TreeScope_Descendants, &self.marker))
                .ok()
                .is_some_and(|markers| {
                    markers.Length().ok() == Some(1)
                        && markers.GetElement(0).ok().is_some_and(|marker| {
                            self.confirm_status_bar(&marker, &workbench, process, start)
                                .is_some()
                        })
                });
            let (prompt, generating) = match &frame {
                Some(frame) if visible && start.elapsed() <= FOCUS_BUDGET => {
                    let prompt = focused.CurrentControlType().ok()? == UIA_EditControlTypeId
                        && focused.CurrentIsEnabled().ok()?.as_bool()
                        && has_class(&focused.CurrentClassName().ok()?.to_string(), "ProseMirror");
                    // ボタンがない場合と、検索が時間切れで完了しなかった場合を区別する。
                    (prompt, self.codex.as_ref()?.generating(frame, process)?)
                }
                _ => (false, false),
            };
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
                    self.unconfirmed_window
                        .set(Some((window_id, generation, frame.is_some())));
                }
                return None;
            }
            (focused, frame, prompt, generating)
        };
        if self.generation() != generation || start.elapsed() > FOCUS_BUDGET {
            return None;
        }
        // 再描画で消えた入力要素と比較できないとき、次の照合では参照を取り直す。
        // ここで失敗した観測は無効であり、前の区間は継続しない。
        let previous = self.previous.take();
        let mut same_frame = false;
        let mut next = generation;
        if let Some(previous) = previous.as_ref() {
            // SAFETY: 同一COMクライアントで取得した入力要素同士、フレーム同士だけを比較する。
            let changed = unsafe {
                if let (Some(before), Some(now)) = (&previous.frame, &frame) {
                    same_frame = self.automation.CompareElements(before, now).ok()?.as_bool();
                }
                !self
                    .automation
                    .CompareElements(&previous.element, &focused)
                    .ok()?
                    .as_bool()
            };
            next = confirmed_generation(previous.generation, generation, changed, same_frame)?;
        }
        if next != generation {
            self.epoch
                .compare_exchange(generation, next, Ordering::SeqCst, Ordering::SeqCst)
                .ok()?;
        }
        if self.generation() != next || start.elapsed() > FOCUS_BUDGET {
            return None;
        }
        let surface = if frame.is_some() {
            VscodeSurface::Codex {
                prompt,
                generating,
                same_frame,
            }
        } else {
            VscodeSurface::Editor
        };
        Some((
            ConfirmedFocus {
                element: focused,
                frame,
                generation: next,
            },
            surface,
        ))
    }

    /// 照合時間内に入力先から指定のウィンドウまで辿れた場合だけ、作業画面と該当するCodexフレームを返す。
    fn workbench(
        &self,
        focused: &IUIAutomationElement,
        root: &IUIAutomationElement,
        process: i32,
        start: Instant,
    ) -> Option<(IUIAutomationElement, Option<IUIAutomationElement>)> {
        let mut element = focused.clone();
        let mut path = FocusPath::start(editor_metadata(focused)?, self.codex.is_some())?;
        let mut workbench = None;
        let mut frame = None;
        while start.elapsed() <= FOCUS_BUDGET {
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
                    return Some((workbench?, frame));
                }
                let id = element.CurrentAutomationId().ok()?.to_string();
                let classes = if matches!(path, FocusPath::WebviewDocument | FocusPath::Webview) {
                    element.CurrentClassName().ok()?.to_string()
                } else {
                    String::new()
                };
                let next = path.ancestor(&id, &classes)?;
                if next != path {
                    if element.CurrentIsOffscreen().ok()?.as_bool() {
                        return None;
                    }
                    match next {
                        FocusPath::CodexFrame => {
                            self.codex.as_ref()?.confirm_frame(&element)?;
                            frame = Some(element.clone());
                        }
                        FocusPath::Workbench => workbench = Some(element.clone()),
                        _ => {}
                    }
                    path = next;
                }
                element = self.walker.GetParentElement(&element).ok()?;
            }
        }
        None
    }

    /// 照合時間内に、識別子から可視のステータスバーを経て同じ作業画面まで辿る。
    fn confirm_status_bar(
        &self,
        marker: &IUIAutomationElement,
        workbench: &IUIAutomationElement,
        process: i32,
        start: Instant,
    ) -> Option<()> {
        let mut element = marker.clone();
        let mut in_status_bar = false;
        while start.elapsed() <= FOCUS_BUDGET {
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

/// 通常のUIA照合に失敗し、プロバイダーの時間制限に達したときだけ再取得を許す。
fn retry_slow_confirmation(elapsed: Duration, initial: u64, current: u64) -> bool {
    initial == current
        && elapsed >= Duration::from_millis(u64::from(PROVIDER_TIMEOUT_MS))
        && elapsed <= FOCUS_BUDGET + Duration::from_millis(u64::from(PROVIDER_TIMEOUT_MS))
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
fn editor_metadata(element: &IUIAutomationElement) -> Option<bool> {
    // SAFETY: COMクライアントが取得したフォーカス要素から、型とフォーカスの情報だけを取得する。
    unsafe {
        if element.CurrentControlType().ok()? != UIA_EditControlTypeId
            || element.CurrentAriaRole().ok()? != "textbox"
        {
            return Some(false);
        }
        if !is_monaco_class(&element.CurrentClassName().ok()?.to_string()) {
            return Some(false);
        }
        Some(is_multiline(
            &element.CurrentAriaProperties().ok()?.to_string(),
        ))
    }
}

/// Monacoの従来エディターとEditContextに限り、複数行属性の取得を許す。
fn is_monaco_class(classes: &str) -> bool {
    classes
        .split_ascii_whitespace()
        .any(|class| matches!(class, "inputarea" | "native-edit-context"))
}

/// 単行入力や他の属性中の部分一致を除外する。
fn is_multiline(properties: &str) -> bool {
    properties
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

    /// 遅い照合だけ再取得し、別の入力先への切替や長い観測不能を引き継がない。
    #[test]
    fn retries_only_slow_checks_with_unchanged_focus() {
        assert!(!retry_slow_confirmation(Duration::from_millis(20), 8, 8));
        assert!(retry_slow_confirmation(Duration::from_millis(106), 8, 8));
        assert!(retry_slow_confirmation(Duration::from_millis(173), 8, 8));
        assert!(!retry_slow_confirmation(Duration::from_millis(106), 8, 9));
        assert!(!retry_slow_confirmation(Duration::from_millis(500), 8, 8));
    }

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
        let is_monaco_input =
            |classes: &str, properties: &str| is_monaco_class(classes) && is_multiline(properties);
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

    /// 階層数が変わっても、同じ入力先の祖先だけで作業画面まで辿れるかを調べる。
    fn reaches_workbench(monaco: bool, allow_codex: bool, ancestors: &[(&str, &str)]) -> bool {
        FocusPath::start(monaco, allow_codex).and_then(|first| {
            ancestors
                .iter()
                .try_fold(first, |path, (id, classes)| path.ancestor(id, classes))
        }) == Some(FocusPath::Workbench)
    }

    /// 拡張が対応しているときだけ、入力欄と生成中の文書の両方からCodexに辿れる。
    #[test]
    fn accepts_codex_only_with_supported_connection_and_complete_webview() {
        let ancestors = [
            ("", ""),
            (WEB_AREA, ""),
            (ACTIVE_FRAME, ""),
            ("", ""),
            (WEB_AREA, ""),
            ("", "webview ready"),
            ("", "visible webview-overlay-content"),
            ("", "monaco-workbench"),
            (WEB_AREA, ""),
        ];
        assert!(reaches_workbench(false, true, &ancestors));
        assert!(reaches_workbench(false, true, &ancestors[2..]));
        assert!(!reaches_workbench(false, false, &ancestors));
        assert!(!reaches_workbench(true, true, &ancestors));
        for missing in [2, 4, 5, 6, 8] {
            let mut incomplete = ancestors.to_vec();
            incomplete.remove(missing);
            assert!(!reaches_workbench(false, true, &incomplete));
        }
    }

    /// エディターと通常のサイドバー、別のWebview、入れ子の文書を混同しない。
    #[test]
    fn rejects_unrelated_surfaces_and_nested_documents() {
        let editor = [(EDITOR_AREA, ""), (WEB_AREA, "")];
        let sidebar = [("workbench.parts.sidebar", ""), (WEB_AREA, "")];
        for allow_codex in [true, false] {
            assert!(reaches_workbench(true, allow_codex, &editor));
            assert!(!reaches_workbench(false, allow_codex, &editor));
            assert!(!reaches_workbench(true, allow_codex, &sidebar));
            assert!(!reaches_workbench(false, allow_codex, &sidebar));
        }
        let mut webview = [
            (WEB_AREA, ""),
            (ACTIVE_FRAME, ""),
            (WEB_AREA, ""),
            ("", "webview-other"),
            ("", "webview-overlay-content"),
            (WEB_AREA, ""),
        ];
        assert!(!reaches_workbench(false, true, &webview));
        webview[3].1 = "webview";
        webview[0].0 = ACTIVE_FRAME;
        assert!(!reaches_workbench(false, true, &webview));
    }

    /// 色やクラスの順序に左右されず、無効化済みや非表示の停止ボタンを除く。
    #[test]
    fn only_a_visible_enabled_composer_button_indicates_generation() {
        let classes = "button size-token-button-composer visible";
        assert!(is_composer_stop(classes, true, false));
        assert!(is_composer_stop(
            "size-token-button-composer dark",
            true,
            false
        ));
        assert!(!is_composer_stop(classes, false, false));
        assert!(!is_composer_stop(classes, true, true));
        assert!(!is_composer_stop(
            "size-token-button-composer-other",
            true,
            false
        ));
    }

    /// 同一フレームの送信時に通知と入力先変更が重なっても、移動を一度だけ数える。
    #[test]
    fn keeps_each_focus_event_and_only_deduplicates_in_the_same_codex_frame() {
        assert_eq!(confirmed_generation(3, 4, true, true), Some(4));
        assert_eq!(confirmed_generation(3, 6, true, true), Some(6));
        assert_eq!(confirmed_generation(3, 3, true, true), Some(4));
        assert_eq!(confirmed_generation(3, 4, true, false), Some(5));
        assert_eq!(confirmed_generation(3, 3, true, false), Some(4));
        assert_eq!(confirmed_generation(3, 5, false, true), Some(5));
        assert_eq!(confirmed_generation(3, 3, false, false), Some(3));
        assert_eq!(confirmed_generation(u64::MAX, u64::MAX, true, true), None);
    }
}

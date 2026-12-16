//! 前面の Windows Terminal で選択中のタブと入力フォーカスのあるペインを UI Automation で照合する。

use std::marker::PhantomData;
use std::ptr::{NonNull, from_mut};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayGetVartype,
};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationCondition,
    IUIAutomationElement, IUIAutomationFocusChangedEventHandler,
    IUIAutomationFocusChangedEventHandler_Impl, IUIAutomationSelectionItemPattern,
    TreeScope_Descendants, TreeScope_Element, UIA_ControlTypePropertyId, UIA_HelpTextPropertyId,
    UIA_IsOffscreenPropertyId, UIA_ProcessIdPropertyId, UIA_SelectionItemIsSelectedPropertyId,
    UIA_SelectionItemPatternId, UIA_TabItemControlTypeId, UIA_TextControlTypeId,
};
use windows::core::BSTR;
use windows_core::Ref;

const PROVIDER_TIMEOUT_MS: u32 = 200;
const MAX_RUNTIME_ID_COMPONENTS: i32 = 256;
const MAX_ANCESTORS: usize = 32;
const FOCUS_QUERY_BUDGET: Duration = Duration::from_millis(400);

/// ウィンドウを持たない診断スレッド上で、UI Automation のクライアントと照会条件を保持する。
pub(super) struct TerminalTabs {
    automation: IUIAutomation2,
    tab_items: IUIAutomationCondition,
    tab_properties: IUIAutomationCacheRequest,
    // COM インターフェースを解放した後、同じスレッドで COM を終了する。
    _apartment: ComApartment,
}

impl TerminalTabs {
    /// COM を初期化し、タブの種類・表示・選択状態を取得する条件を作る。
    pub(super) fn new() -> Option<Self> {
        // SAFETY: この診断スレッドはウィンドウを所有せず、COM の解放も同じスレッドで行う。
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .ok()?;
        let apartment = ComApartment(PhantomData);
        // SAFETY: このスレッドで COM が有効。既定の UI Automation クライアントに読み取り条件を設定する。
        let (automation, tab_items, tab_properties) = unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            automation.SetAutoSetFocus(false).ok()?;
            automation.SetConnectionTimeout(PROVIDER_TIMEOUT_MS).ok()?;
            automation.SetTransactionTimeout(PROVIDER_TIMEOUT_MS).ok()?;
            let tab_items = automation
                .CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &VARIANT::from(UIA_TabItemControlTypeId.0),
                )
                .ok()?;
            let tab_properties = automation.CreateCacheRequest().ok()?;
            tab_properties.SetTreeScope(TreeScope_Element).ok()?;
            tab_properties.AddProperty(UIA_ProcessIdPropertyId).ok()?;
            tab_properties.AddProperty(UIA_IsOffscreenPropertyId).ok()?;
            tab_properties
                .AddProperty(UIA_SelectionItemIsSelectedPropertyId)
                .ok()?;
            tab_properties.AddPattern(UIA_SelectionItemPatternId).ok()?;
            (automation, tab_items, tab_properties)
        };
        Some(Self {
            automation,
            tab_items,
            tab_properties,
            _apartment: apartment,
        })
    }

    /// 入力フォーカスの変更を監視し、イベントの送信元や付帯情報を取得せず世代だけを更新する。
    pub(super) fn watch_focus(&self) -> Option<FocusSubscription<'_>> {
        let epoch = Arc::new(AtomicU64::new(0));
        let handler: IUIAutomationFocusChangedEventHandler = FocusEvents(Arc::clone(&epoch)).into();
        // SAFETY: 初期化済みの COM スレッドで登録し、要素のプロパティをキャッシュしない。
        unsafe {
            self.automation
                .AddFocusChangedEventHandler(None::<&IUIAutomationCacheRequest>, &handler)
        }
        .ok()?;
        Some(FocusSubscription {
            tabs: self,
            handler,
            epoch,
        })
    }

    /// 指定したプロセスのウィンドウから、可視で選択中のタブを一意に取得できた場合だけ返す。
    pub(super) fn selected_runtime_id(
        &self,
        window: windows_sys::Win32::Foundation::HWND,
        process_id: u32,
    ) -> Option<Vec<i32>> {
        let process_id = i32::try_from(process_id).ok()?;
        // SAFETY: COM を初期化したスレッドで、呼び出し元が照合したウィンドウのメタデータだけを読む。
        unsafe {
            let root = self.automation.ElementFromHandle(HWND(window)).ok()?;
            if root.CurrentProcessId().ok()? != process_id {
                return None;
            }
            let tabs = root
                .FindAllBuildCache(TreeScope_Descendants, &self.tab_items, &self.tab_properties)
                .ok()?;
            let mut selected = None;
            for index in 0..tabs.Length().ok()? {
                let tab = tabs.GetElement(index).ok()?;
                if tab.CachedProcessId().ok()? != process_id {
                    return None;
                }
                if tab.CachedIsOffscreen().ok()?.as_bool() {
                    continue;
                }
                let selection: IUIAutomationSelectionItemPattern =
                    tab.GetCachedPatternAs(UIA_SelectionItemPatternId).ok()?;
                if selection.CachedIsSelected().ok()?.as_bool() && selected.replace(tab).is_some() {
                    return None;
                }
            }
            RuntimeIdArray::from_element(&selected?)?.copy_values()
        }
    }

    /// 前面候補のウィンドウで、可視の端末ペインそのものに入力フォーカスがある場合だけ識別子を返す。
    pub(super) fn focused_pane_runtime_id(
        &self,
        window: windows_sys::Win32::Foundation::HWND,
        process_id: u32,
    ) -> Option<Vec<i32>> {
        self.query_focused_pane(window, process_id, None)
    }

    /// 試験シェルへ送った今回限りの照合値が、フォーカス中のペインに反映されたかを確認する。
    pub(super) fn focused_pane_matches_challenge(
        &self,
        window: windows_sys::Win32::Foundation::HWND,
        process_id: u32,
        challenge_title: &str,
    ) -> bool {
        self.query_focused_pane(window, process_id, Some(challenge_title))
            .is_some()
    }

    /// 対象ウィンドウとフォーカスを照合し、試験時はペインの今回の応答も確認する。
    fn query_focused_pane(
        &self,
        window: windows_sys::Win32::Foundation::HWND,
        process_id: u32,
        challenge_title: Option<&str>,
    ) -> Option<Vec<i32>> {
        let process_id = i32::try_from(process_id).ok()?;
        let started = Instant::now();
        // SAFETY: COM を初期化したスレッドで、フォーカスの状態と UI の構造を照会する。
        unsafe {
            let root = self.automation.ElementFromHandle(HWND(window)).ok()?;
            let focused = self.automation.GetFocusedElement().ok()?;
            if root.CurrentProcessId().ok()? != process_id
                || focused.CurrentProcessId().ok()? != process_id
                || focused.CurrentControlType().ok()? != UIA_TextControlTypeId
                || focused.CurrentClassName().ok()? != "TermControl"
                || !focused.CurrentHasKeyboardFocus().ok()?.as_bool()
                || focused.CurrentIsOffscreen().ok()?.as_bool()
            {
                return None;
            }
            self.confirm_window_ancestor(&focused, &root, process_id, started)?;
            let id = RuntimeIdArray::from_element(&focused)?.copy_values()?;
            if let Some(challenge_title) = challenge_title {
                self.confirm_challenge(&focused, challenge_title)?;
            }
            let rechecked = self.automation.GetFocusedElement().ok()?;
            (self
                .automation
                .CompareElements(&focused, &rechecked)
                .ok()?
                .as_bool()
                && rechecked.CurrentHasKeyboardFocus().ok()?.as_bool()
                && !rechecked.CurrentIsOffscreen().ok()?.as_bool()
                && started.elapsed() <= FOCUS_QUERY_BUDGET)
                .then_some(id)
        }
    }

    /// TermControl のヘルプテキストに反映された現在のタイトルを、試験値との一致条件だけで照会する。
    fn confirm_challenge(
        &self,
        focused: &IUIAutomationElement,
        challenge_title: &str,
    ) -> Option<()> {
        if challenge_title.is_empty() || challenge_title.contains('\0') {
            return None;
        }
        // SAFETY: 同じ COM スレッドで、照合値を使った条件検索を対象要素1件に限定する。
        unsafe {
            let expected = VARIANT::from(BSTR::from(challenge_title));
            let condition = self
                .automation
                .CreatePropertyCondition(UIA_HelpTextPropertyId, &expected)
                .ok()?;
            let matches = focused.FindAll(TreeScope_Element, &condition).ok()?;
            if matches.Length().ok()? != 1 {
                return None;
            }
            let found = matches.GetElement(0).ok()?;
            self.automation
                .CompareElements(focused, &found)
                .ok()?
                .as_bool()
                .then_some(())
        }
    }

    /// 同じプロセスの祖先だけを調べ、対象のウィンドウ配下であることを確かめる。
    fn confirm_window_ancestor(
        &self,
        focused: &IUIAutomationElement,
        root: &IUIAutomationElement,
        process_id: i32,
        started: Instant,
    ) -> Option<()> {
        // SAFETY: COM を初期化したスレッドで UI の親要素を読み、識別子と所有プロセスだけを比較する。
        unsafe {
            let walker = self.automation.RawViewWalker().ok()?;
            let mut element = focused.clone();
            for _ in 0..MAX_ANCESTORS {
                if started.elapsed() > FOCUS_QUERY_BUDGET {
                    return None;
                }
                element = walker.GetParentElement(&element).ok()?;
                if element.CurrentProcessId().ok()? != process_id {
                    return None;
                }
                if self
                    .automation
                    .CompareElements(&element, root)
                    .ok()?
                    .as_bool()
                {
                    return Some(());
                }
            }
            None
        }
    }
}

/// フォーカス通知の購読を、UI Automation が初期化されているスレッドに保持する。
pub(super) struct FocusSubscription<'a> {
    tabs: &'a TerminalTabs,
    handler: IUIAutomationFocusChangedEventHandler,
    epoch: Arc<AtomicU64>,
}

impl FocusSubscription<'_> {
    /// 受信したフォーカス変更の世代を読み、上限に達した場合は観測不能とする。
    pub(super) fn epoch(&self) -> Option<u64> {
        let epoch = self.epoch.load(Ordering::SeqCst);
        (epoch != u64::MAX).then_some(epoch)
    }
}

impl Drop for FocusSubscription<'_> {
    /// 初期化と登録を行ったスレッドで購読を解除する。遅れて届く通知の寿命は COM が管理する。
    fn drop(&mut self) {
        // SAFETY: 借用中の TerminalTabs と、登録に用いた同じハンドラーを渡す。
        let _ = unsafe {
            self.tabs
                .automation
                .RemoveFocusChangedEventHandler(&self.handler)
        };
    }
}

/// 別スレッドから届く通知を、共有された世代番号だけに変換する。
#[windows_core::implement(IUIAutomationFocusChangedEventHandler)]
struct FocusEvents(Arc<AtomicU64>);

impl IUIAutomationFocusChangedEventHandler_Impl for FocusEvents_Impl {
    /// 通知元の要素を参照せず、世代を進める。上限に達した後は上限を保持する。
    fn HandleFocusChangedEvent(
        &self,
        _sender: Ref<'_, IUIAutomationElement>,
    ) -> windows_core::Result<()> {
        let _ = self
            .0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |epoch| {
                epoch.checked_add(1)
            });
        Ok(())
    }
}

/// 成功した COM 初期化を同じスレッドで一度だけ解除する。
struct ComApartment(PhantomData<Rc<()>>);

impl Drop for ComApartment {
    /// 成功値が S_FALSE の場合も、対応する COM 初期化を解除する。
    fn drop(&mut self) {
        // SAFETY: 生成時に同じスレッドで初期化に成功し、この型を別スレッドには移せない。
        unsafe { CoUninitialize() };
    }
}

/// UI Automation が返したランタイム識別子の配列を所有する。
struct RuntimeIdArray(NonNull<SAFEARRAY>);

impl RuntimeIdArray {
    /// UI 要素の比較用識別子を取得し、配列の所有権を受け取る。
    fn from_element(element: &IUIAutomationElement) -> Option<Self> {
        // SAFETY: COM を初期化したスレッドで生存中の UI 要素を照会し、返された配列を一度だけ所有する。
        NonNull::new(unsafe { element.GetRuntimeId().ok()? }).map(Self)
    }

    /// Windows の整数配列を、比較にだけ使う Rust の値へコピーする。
    fn copy_values(&self) -> Option<Vec<i32>> {
        let array = self.0.as_ptr();
        // SAFETY: 所有する配列の型・次元・添字を検証し、要素と同じ型の書き込み領域を渡す。
        unsafe {
            if SafeArrayGetDim(array) != 1 || SafeArrayGetVartype(array).ok()? != VT_I4 {
                return None;
            }
            let first = SafeArrayGetLBound(array, 1).ok()?;
            let last = SafeArrayGetUBound(array, 1).ok()?;
            let count = last.checked_sub(first)?.checked_add(1)?;
            if !(1..=MAX_RUNTIME_ID_COMPONENTS).contains(&count) {
                return None;
            }
            (first..=last)
                .map(|index| {
                    let mut value = 0_i32;
                    SafeArrayGetElement(array, &index, from_mut(&mut value).cast()).ok()?;
                    Some(value)
                })
                .collect()
        }
    }
}

impl Drop for RuntimeIdArray {
    /// 取得した配列を COM の API で解放する。
    fn drop(&mut self) {
        // SAFETY: COM から所有権を受け取った配列で、他に解放する箇所はない。
        let _ = unsafe { SafeArrayDestroy(self.0.as_ptr()) };
    }
}

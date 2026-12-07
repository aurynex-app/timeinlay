/** Chromeの文書診断と、明示操作または起動設定で選んだ計測をつなぐ。 */

import { parseGoogleDocumentUrl } from "./google-document.js";
import { NativeRecording, type NativeRecordingState, type RecordingMode } from "./native-recording.js";
import { DocumentObserver, readFocusedDocument, type DiagnosticStatus } from "./observation.js";

const labels: Record<DiagnosticStatus, { badge: string; title: string }> = {
  confirmed: { badge: "確認", title: "選択中のGoogle文書を確認しました" },
  same: { badge: "同じ", title: "直前に確認した文書と同じです" },
  changed: { badge: "別", title: "別のGoogle文書に切り替わりました" },
  outside: { badge: "対象外", title: "選択中のページは対象のGoogle文書ではありません" },
  unavailable: { badge: "不明", title: "前面のタブまたは文書を確認できません" },
};

const nativeLabels: Record<RecordingMode, Record<Exclude<
  NativeRecordingState["kind"], "result" | "canceled" | "stopped"
>, string>> = {
  trial: {
    permissionPending: "ネイティブ試行の許可を確認しています",
    permissionDenied: "試行の権限が許可されませんでした。再試行するにはクリックしてください",
    reloading: "許可を反映し、ネイティブ試行を開始します",
    waiting: "試行ホストの応答を待っています。クリックで終了",
    running: "検証用シートの試行中。クリックで確定して終了",
    stopping: "試行の確定結果を待っています",
    disconnected: "試行の接続が終了しました。再試行するにはクリックしてください",
  },
  catalog: {
    permissionPending: "プロジェクト計測の許可を確認しています",
    permissionDenied: "プロジェクト計測の権限が許可されませんでした。再試行は右クリックから",
    reloading: "許可を反映し、プロジェクト計測を開始します",
    waiting: "プロジェクト計測ホストの応答を待っています。終了は右クリックから",
    running: "プロジェクト計測に接続しました。終了は右クリックから",
    stopping: "プロジェクト計測の確定を待っています",
    disconnected: "プロジェクト計測の接続が終了しました。再試行は右クリックから",
  },
};
const catalogMenuId = "toggle-catalog-recording";
const startupMenuId = "start-catalog-recording-at-startup";
const startupPref = "startCatalogAtStartup";
const pendingPermissionStart = "pendingNativePermissionStart";
const pendingPermissionLifetimeMs = 30_000;

let diagnosticTitle = "選択中のタブを確認しています";
let nativeTitle = "クリックでネイティブ試行を開始";

/** 文書の照合とネイティブホストの状態を、固定文言と件数だけでツールバーに表示する。 */
function updateTitle(): Promise<void> {
  return chrome.action.setTitle({ title: `TimeInlay 文書診断：${diagnosticTitle}。 ${nativeTitle}` });
}

/** ツールバーには固定の診断文言だけを表示する。 */
async function showStatus(status: DiagnosticStatus): Promise<void> {
  const { badge, title } = labels[status];
  diagnosticTitle = title;
  await updateTitle();
  await chrome.action.setBadgeText({ text: badge });
}

/** ホストの接続状態と確定結果を日本語で伝える。 */
function showNativeState(mode: RecordingMode, state: NativeRecordingState): void {
  switch (state.kind) {
    case "result":
      nativeTitle = `試行結果：シートA ${state.aRecords}件、シートB ${state.bRecords}件。クリックで再試行`;
      break;
    case "canceled":
      nativeTitle = "プロジェクト計測の開始を取り消しました。開始は右クリックから";
      break;
    case "stopped":
      nativeTitle = "プロジェクト計測を終了しました。開始は右クリックから";
      break;
    default:
      nativeTitle = nativeLabels[mode][state.kind];
  }
  void updateTitle().catch(() => {});
}

const observer = new DocumentObserver(
  (windowId, selected, sameDocumentLoad) => readFocusedDocument({
    focusedWindow: () => chrome.windows.getLastFocused(),
    activeTabs: (id) => chrome.tabs.query({ active: true, windowId: id }),
    pageHasFocus: async (tabId) =>
      await chrome.tabs.sendMessage(tabId, "read-document-focus", { frameId: 0 }) === true,
  }, windowId, selected, sameDocumentLoad),
  showStatus,
  () => nativeRecording.invalidate(),
);

const nativeRecording = new NativeRecording(
  chrome.permissions, chrome.runtime, (deliver) => observer.sample(deliver), showNativeState, reloadAfterPermission,
);

/** 計測ホストを用意できるOSを判定し、試験版だけがある環境を含めない。 */
async function supportsCatalog(): Promise<boolean> {
  const { os } = await chrome.runtime.getPlatformInfo();
  return os === "win" || os === "mac";
}

/** 許可後に接続APIがまだないときだけ、明示された計測区分を新しいワーカーへ渡す。 */
async function reloadAfterPermission(mode: RecordingMode): Promise<void> {
  await chrome.storage.local.set({ [pendingPermissionStart]: { mode, requestedAtMs: Date.now() } });
  try {
    chrome.runtime.reload();
  } catch (error) {
    await chrome.storage.local.remove(pendingPermissionStart);
    throw error;
  }
}

/** 再読み込み用の開始要求を先に消費して、古い要求や権限の再要求を防ぐ。 */
async function resumeAfterPermission(): Promise<void> {
  const values = await chrome.storage.local.get(pendingPermissionStart);
  const pending: unknown = values[pendingPermissionStart];
  if (pending === undefined) {
    return;
  }
  await chrome.storage.local.remove(pendingPermissionStart);
  if (typeof pending !== "object" || pending === null || !("mode" in pending) ||
      !("requestedAtMs" in pending) || typeof pending.requestedAtMs !== "number" ||
      !Number.isSafeInteger(pending.requestedAtMs)) {
    return;
  }
  const ageMs = Date.now() - pending.requestedAtMs;
  if (ageMs >= 0 && ageMs < pendingPermissionLifetimeMs &&
      (pending.mode === "trial" || (pending.mode === "catalog" && await supportsCatalog()))) {
    await nativeRecording.resumeAfterPermission(pending.mode);
  }
}

/** Chromeのこのプロファイルで明示的に有効にした起動設定だけを採用する。 */
async function startupEnabled(): Promise<boolean> {
  const values = await chrome.storage.local.get(startupPref);
  return values[startupPref] === true;
}

/** 右クリックメニューから選ばれた起動設定を端末内に保存する。 */
async function saveStartup(enabled: boolean): Promise<void> {
  try {
    await chrome.storage.local.set({ [startupPref]: enabled });
  } catch {
    nativeTitle = "起動時のプロジェクト計測設定を保存できませんでした";
    void updateTitle().catch(() => {});
    await chrome.contextMenus.update(startupMenuId, { checked: await startupEnabled() });
    return;
  }
  await chrome.contextMenus.update(startupMenuId, { checked: enabled });
}

/** 利用できる環境でだけ、手動計測と起動時の設定をChromeのメニューに追加する。 */
async function installCatalogMenu(): Promise<void> {
  if (!await supportsCatalog()) {
    return;
  }
  chrome.contextMenus.create({
    id: catalogMenuId,
    title: "プロジェクト計測を切り替える",
    contexts: ["action"],
  }, () => { void chrome.runtime.lastError; });
  chrome.contextMenus.create({
    id: startupMenuId,
    title: "起動時にプロジェクト計測を開始",
    type: "checkbox",
    checked: await startupEnabled(),
    contexts: ["action"],
  }, () => { void chrome.runtime.lastError; });
}

/** Chromeの起動イベントごとに、対応OSと保存済み設定を確認して一度だけ接続する。 */
async function startAtStartup(): Promise<void> {
  await resumePendingPermission;
  if (await supportsCatalog() && await startupEnabled()) {
    await nativeRecording.startCatalogAtStartup();
  }
}

chrome.runtime.onInstalled.addListener(() => {
  void installCatalogMenu().catch(() => {});
});
chrome.runtime.onStartup.addListener(() => {
  void startAtStartup().catch(() => {});
});
chrome.contextMenus.onClicked.addListener(({ menuItemId, checked }) => {
  if (menuItemId === catalogMenuId) {
    void nativeRecording.toggle("catalog").then((stopped) => {
      if (stopped) {
        return saveStartup(false);
      }
    }).catch(() => {});
  } else if (menuItemId === startupMenuId) {
    void saveStartup(checked === true).catch(() => {});
  }
});
chrome.action.onClicked.addListener(() => { void nativeRecording.toggle("trial"); });
chrome.runtime.onMessage.addListener((message: unknown, { id, tab, frameId, url, documentLifecycle }) => {
  if (message === "document-focus-changed" && id === chrome.runtime.id && frameId === 0 &&
      tab?.active && tab.id !== undefined && tab.id >= 0 && tab.windowId >= 0 &&
      (documentLifecycle === undefined || documentLifecycle === "active") &&
      url !== undefined && parseGoogleDocumentUrl(url)) {
    void observer.pageFocusChanged(tab.windowId, tab.id);
  }
});
chrome.windows.onFocusChanged.addListener((windowId) => { void observer.focusChanged(windowId); });
chrome.tabs.onActivated.addListener(({ windowId, tabId }) => { void observer.tabActivated(windowId, tabId); });
chrome.tabs.onUpdated.addListener((tabId, change, tab) => {
  if (tab.active && (Object.hasOwn(change, "url") || change.status !== undefined)) {
    void observer.tabUpdated(tab.windowId, tabId, change.status === "loading", change.url);
  }
});
chrome.tabs.onRemoved.addListener((tabId, { windowId }) => { void observer.tabRemoved(tabId, windowId); });
chrome.tabs.onDetached.addListener((tabId, { oldWindowId }) => { void observer.tabRemoved(tabId, oldWindowId); });
chrome.tabs.onAttached.addListener((_tabId, { newWindowId }) => { void observer.refresh(newWindowId); });
chrome.tabs.onReplaced.addListener((_addedTabId, removedTabId) => { void observer.tabRemoved(removedTabId); });

// 展開した拡張機能の再読み込みでもワーカーが起動し、利用者が承認した要求だけを一度処理する。
const resumePendingPermission = resumeAfterPermission().catch(() => {});
void observer.refresh();

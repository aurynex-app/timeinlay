/** Chromeの前面ウィンドウ、選択タブ、文書内のフォーカスを照合する。 */

import { isSameGoogleDocument, parseGoogleDocumentUrl, type GoogleDocument } from "./google-document.js";

/** 前面の確認に使うChromeウィンドウの属性。 */
type BrowserWindow = Pick<chrome.windows.Window, "id" | "focused" | "type" | "state" | "incognito">;

/** 選択状態とページの読み込み完了を確認するための属性。 */
type BrowserTab = Pick<chrome.tabs.Tab, "id" | "windowId" | "active" | "status" | "url" | "pendingUrl">;

/** 前面ウィンドウ、選択タブ、そのページのフォーカスを照会する。 */
type Browser = {
  focusedWindow(): Promise<BrowserWindow>;
  activeTabs(windowId: number): Promise<BrowserTab[]>;
  pageHasFocus(tabId: number): Promise<boolean>;
};

/** URLを確認できた対象外と、文書を確認できない状態を区別する。 */
export type Observation =
  | { kind: "document"; document: GoogleDocument }
  | { kind: "outside" }
  | { kind: "unavailable" };

/** タブを再照会するためのIDと、読み込み済みページの識別結果。 */
type Selection = {
  tabId: number;
  observation: Exclude<Observation, { kind: "unavailable" }>;
};

/** URLの変更で確認済みの文書内に留まることが判明したタブの読み込み。 */
type SameDocumentLoad = { windowId: number; tabId: number; url: string };

/** 照合に成功したウィンドウ、タブ、文書の識別結果をChrome内の変更通知との照合に使う。 */
type ConfirmedSelection = (windowId: number, selection: Selection) => void;

/** バッジに渡す、文書IDを含まない診断結果。 */
export type DiagnosticStatus = "confirmed" | "same" | "changed" | "outside" | "unavailable";

/** 前面にある通常ウィンドウのIDだけを採用する。 */
function focusedWindowId(window: BrowserWindow): number | undefined {
  if (!window.focused || window.type !== "normal" || window.state === "minimized" || window.incognito) {
    return undefined;
  }
  return window.id !== undefined && window.id >= 0 ? window.id : undefined;
}

/** 確定URLを参照できるタブを識別し、文書内の移動だけは読み込み中も許す。 */
function selectedPage(tabs: BrowserTab[], windowId: number, sameDocumentLoad?: SameDocumentLoad): Selection | undefined {
  const [tab] = tabs;
  if (
    tabs.length !== 1 || tab.id === undefined || tab.id < 0 || tab.windowId !== windowId || !tab.active ||
    tab.pendingUrl !== undefined || !tab.url
  ) {
    return undefined;
  }
  if (tab.status !== "complete" && !(tab.status === "loading" && sameDocumentLoad?.windowId === windowId &&
    sameDocumentLoad.tabId === tab.id && sameDocumentLoad.url === tab.url)) {
    return undefined;
  }
  const document = parseGoogleDocumentUrl(tab.url);
  return { tabId: tab.id, observation: document ? { kind: "document", document } : { kind: "outside" } };
}

/** 前後のタブ照会で同じ対象を確認できた場合に採用する。 */
function isSameSelection(first: Selection, second: Selection): boolean {
  if (first.tabId !== second.tabId) {
    return false;
  }
  if (first.observation.kind === "document" && second.observation.kind === "document") {
    return isSameGoogleDocument(first.observation.document, second.observation.document);
  }
  return first.observation.kind === "outside" && second.observation.kind === "outside";
}

/** 選択タブを二度照会し、ブラウザーの操作欄にフォーカスがある間は文書を採用しない。 */
export async function readFocusedDocument(
  browser: Browser,
  expectedWindowId?: number,
  selected?: ConfirmedSelection,
  sameDocumentLoad?: SameDocumentLoad,
): Promise<Observation> {
  if (expectedWindowId !== undefined && expectedWindowId < 0) {
    return { kind: "unavailable" };
  }
  const windowId = focusedWindowId(await browser.focusedWindow());
  if (windowId === undefined || (expectedWindowId !== undefined && expectedWindowId !== windowId)) {
    return { kind: "unavailable" };
  }
  const first = selectedPage(await browser.activeTabs(windowId), windowId, sameDocumentLoad);
  if (!first) {
    return { kind: "unavailable" };
  }
  const pageFocused = first.observation.kind !== "document" ||
    await browser.pageHasFocus(first.tabId).catch(() => false);
  const second = selectedPage(await browser.activeTabs(windowId), windowId, sameDocumentLoad);
  if (
    !second || !isSameSelection(first, second) ||
    windowId !== focusedWindowId(await browser.focusedWindow())
  ) {
    return { kind: "unavailable" };
  }
  selected?.(windowId, second);
  return pageFocused ? second.observation : { kind: "unavailable" };
}

/** タブやフォーカスの変更で古い照会を失効させ、診断表示を直列化する。 */
export class DocumentObserver {
  private revision = 0;
  private boundaryRevision = 0;
  private pending?: Promise<void>;
  private expectedWindowId?: number;
  private confirmedWindowId?: number;
  private selectedTabId?: number;
  private confirmedDocument?: GoogleDocument;
  private sameDocumentLoad?: SameDocumentLoad;
  private previous?: GoogleDocument;

  /** Chromeの参照と、識別子を受け取らない表示・切替通知の処理を保持する。 */
  constructor(
    private readonly read: (
      expectedWindowId?: number, selected?: ConfirmedSelection, sameDocumentLoad?: SameDocumentLoad,
    ) => Promise<Observation>,
    private readonly show: (status: DiagnosticStatus) => Promise<void>,
    private readonly notifyBoundary?: () => void,
  ) {}

  /** 前面を失ったら以前の照合を破棄し、次は実際の前面ウィンドウを照会する。 */
  focusChanged(windowId: number): Promise<void> {
    const lost = windowId < 0;
    const boundary = lost || this.foregroundWindowId !== windowId;
    this.expectedWindowId = lost ? undefined : windowId;
    if (boundary) {
      this.confirmedWindowId = undefined;
      this.selectedTabId = undefined;
      this.confirmedDocument = undefined;
    }
    if (lost) {
      this.previous = undefined;
    }
    return this.scheduleRefresh(boundary);
  }

  /** 前面ウィンドウで別タブが選ばれたら、元のタブに戻る場合も切替を通知する。 */
  tabActivated(windowId: number, tabId: number): Promise<void> {
    const foreground = this.foregroundWindowId;
    if (foreground === undefined) {
      return this.scheduleRefresh(true, windowId);
    }
    if (foreground !== windowId) {
      return this.refresh(windowId);
    }
    const boundary = this.selectedTabId !== tabId;
    if (boundary) {
      this.confirmedDocument = undefined;
    }
    this.selectedTabId = tabId;
    return this.scheduleRefresh(boundary, windowId);
  }

  /** 文書ページとブラウザーの操作欄の間を移ったら、同じタブでも照会をやり直す。 */
  pageFocusChanged(windowId: number, tabId: number): Promise<void> {
    if (this.selectedTabId !== undefined && this.selectedTabId !== tabId) {
      return this.pending ?? Promise.resolve();
    }
    return this.scheduleRefresh(true, windowId);
  }

  /** 文書内のURL変更を再照会し、別文書や変更先が不明な読み込みで照合を失効させる。 */
  tabUpdated(windowId: number, tabId: number, loading: boolean, url?: string): Promise<void> {
    const sameSelection = this.foregroundWindowId === windowId && this.selectedTabId === tabId;
    if (sameSelection) {
      this.sameDocumentLoad = undefined;
      if (this.confirmedDocument && url !== undefined) {
        const document = parseGoogleDocumentUrl(url);
        if (!document || !isSameGoogleDocument(this.confirmedDocument, document)) {
          return this.scheduleRefresh(true, windowId);
        }
        if (loading) {
          this.sameDocumentLoad = { windowId, tabId, url };
        }
        return this.scheduleRefresh(false, windowId);
      }
    }
    return this.scheduleRefresh(loading && (this.selectedTabId === undefined || this.selectedTabId === tabId), windowId);
  }

  /** 照合済みの選択タブが閉じられた、移動した、または置き換わった場合は切替を通知する。 */
  tabRemoved(tabId: number, windowId?: number): Promise<void> {
    const boundary = this.selectedTabId === tabId &&
      (windowId === undefined || this.foregroundWindowId === windowId);
    if (boundary) {
      this.selectedTabId = undefined;
      this.confirmedDocument = undefined;
    }
    return this.scheduleRefresh(boundary, windowId);
  }

  /** 進行中の照会を失効させ、最新の状態の照会を予約する。 */
  refresh(windowId?: number): Promise<void> {
    return this.scheduleRefresh(false, windowId);
  }

  /** 今の選択を照会し、イベントで失効していない結果だけを同じ処理内で応答に渡す。 */
  async sample(deliver: (observation: Observation) => void): Promise<void> {
    const boundaryRevision = this.boundaryRevision;
    let revision = this.revision;
    let observation = await this.observe(revision);
    if (boundaryRevision === this.boundaryRevision && revision !== this.revision) {
      revision = this.revision;
      observation = await this.observe(revision);
    }
    deliver(boundaryRevision === this.boundaryRevision && revision === this.revision
      ? observation
      : { kind: "unavailable" });
  }

  /** フォーカス通知を優先し、未通知の場合に限り前回の照会先を利用する。 */
  private get foregroundWindowId(): number | undefined {
    return this.expectedWindowId ?? this.confirmedWindowId;
  }

  /** 前面の状態を変える通知だけを伝え、文書内の変更も進行中の読み取りに反映する。 */
  private scheduleRefresh(boundary: boolean, windowId?: number): Promise<void> {
    const foreground = this.foregroundWindowId;
    if (windowId !== undefined && foreground !== undefined && windowId !== foreground) {
      return this.pending ?? Promise.resolve();
    }
    this.revision += 1;
    if (boundary) {
      this.sameDocumentLoad = undefined;
      this.boundaryRevision += 1;
      if (windowId === undefined || windowId === foreground) {
        this.notifyBoundary?.();
      }
    }
    this.pending ??= this.update();
    return this.pending;
  }

  /** Chromeを照会し、状態が変わっていなければ通知と照合するためのタブ情報を更新する。 */
  private async observe(revision: number): Promise<Observation> {
    try {
      return await this.read(this.expectedWindowId, (windowId, { tabId, observation }) => {
        if (revision === this.revision) {
          this.confirmedWindowId = windowId;
          this.selectedTabId = tabId;
          this.confirmedDocument = observation.kind === "document" ? observation.document : undefined;
        }
      }, this.sameDocumentLoad);
    } catch {
      return { kind: "unavailable" };
    }
  }

  /** 最新の照会結果だけを表示に渡し、観測が途切れた時点で文書の比較をリセットする。 */
  private async update(): Promise<void> {
    await Promise.resolve();
    let revision: number;
    do {
      revision = this.revision;
      const observation = await this.observe(revision);
      if (revision !== this.revision) {
        continue;
      }
      const status = this.diagnosticStatus(observation);
      this.previous = observation.kind === "document" ? observation.document : undefined;
      try {
        await this.show(status);
      } catch {
        this.previous = undefined;
      }
    } while (revision !== this.revision);
    this.pending = undefined;
  }

  /** 連続して確認できた文書の種別とIDから診断表示を選ぶ。 */
  private diagnosticStatus(observation: Observation): DiagnosticStatus {
    if (observation.kind !== "document") {
      return observation.kind;
    }
    if (!this.previous) {
      return "confirmed";
    }
    return isSameGoogleDocument(this.previous, observation.document) ? "same" : "changed";
  }
}

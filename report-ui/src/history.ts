/** 確定済みと削除済みの記録を表示し、編集・変更履歴・削除の操作を扱う。 */

import { element, showStatus } from "./controls.js";
import { invoke, isDuration, isRecord } from "./ipc.js";
import { describeValues } from "./recording-display.js";
import { RecordingEditor } from "./recording-editor.js";
import {
  isDisplayTime, isHistoryTimeZone, isInputTime, isManualTarget, isOrigin, isRecordingId, isRevision, isSource, isUnassignedReason,
  originLabels, reasonLabels, sourceLabels, type ManualTarget, type RecordingOrigin, type RecordingSource,
  type UnassignedReason,
} from "./recording-model.js";
import { RecordingRevisions } from "./recording-revisions.js";

/** 正確な開始時刻とIDをIPCから受け取った表記のまま返すページ位置。 */
export interface HistoryCursor {
  readonly started_at_utc_ms: string;
  readonly id: string;
}

/** 同じ現地時刻が二度現れるときに、保存済み時刻が指す側。 */
export type LocalTimeOccurrence = "earlier" | "later";

/** 画面に描画し編集に渡す、確定済みの記録1件。 */
export interface HistoryRow {
  readonly id: string;
  readonly project_id: string | null;
  readonly project_name: string | null;
  readonly target: string | null;
  readonly source: RecordingSource;
  readonly origin: RecordingOrigin;
  readonly revision: string;
  readonly manual_target: ManualTarget | null;
  readonly unassigned_reason: UnassignedReason | null;
  readonly started_at: string;
  readonly ended_at: string;
  readonly started_at_input: string;
  readonly ended_at_input: string;
  readonly start_occurrence: LocalTimeOccurrence | null;
  readonly end_occurrence: LocalTimeOccurrence | null;
  readonly duration: string;
  readonly deleted_at: string | null;
  readonly is_edited: boolean;
}

/** 記録の状態変更。完全削除は確認ダイアログからだけ要求する。 */
type StatusChange = { kind: "delete" | "restore" } | { kind: "purge"; confirmed: true };

const statusMessages = {
  delete: { active: "記録を削除しています。", success: "記録を削除済みに移動しました。", failed: "記録を削除できませんでした。" },
  restore: { active: "記録を復元しています。", success: "記録を復元しました。", failed: "記録を復元できませんでした。" },
  purge: { active: "記録を完全削除しています。", success: "記録を完全削除しました。", failed: "記録を完全削除できませんでした。" },
};

const outdatedMessages = new Set([
  "記録が別の操作で更新されました。履歴を開き直してください。",
  "指定した記録が見つかりません。",
  "削除済みの記録は、復元してから操作してください。",
  "削除済み一覧にある記録を指定してください。",
]);

/** 確定済みの記録と、続きがある場合にのみ返るカーソル。 */
export interface HistoryPage {
  readonly rows: readonly HistoryRow[];
  readonly next: HistoryCursor | null;
  readonly time_zone: string;
}

/** 文字列のミリ秒とIDを、JavaScriptの数値に変換せずに検査する。 */
function isCursor(value: unknown): value is HistoryCursor {
  return isRecord(value) && isRecordingId(value.id)
    && typeof value.started_at_utc_ms === "string" && /^(?:0|-?[1-9]\d{0,18})$/.test(value.started_at_utc_ms);
}

/** 日時の出現順を、保存済みUTCから確定できる場合だけ受け付ける。 */
function isOccurrence(value: unknown): value is LocalTimeOccurrence | null {
  return value === null || value === "earlier" || value === "later";
}

/** 保存済みの記録の必須値と表示上の分類を確認する。 */
function isHistoryRow(value: unknown): value is HistoryRow {
  return isRecord(value) && isRecordingId(value.id)
    && (value.project_id === null || isRecordingId(value.project_id))
    && (typeof value.project_name === "string" || value.project_name === null)
    && (typeof value.target === "string" || value.target === null)
    && isSource(value.source) && isUnassignedReason(value.unassigned_reason)
    && isOrigin(value.origin) && isRevision(value.revision)
    && (value.manual_target === null || isManualTarget(value.manual_target))
    && (value.deleted_at === null || isDisplayTime(value.deleted_at)) && typeof value.is_edited === "boolean"
    && isInputTime(value.started_at_input) && isInputTime(value.ended_at_input)
    && isOccurrence(value.start_occurrence) && isOccurrence(value.end_occurrence)
    && isDisplayTime(value.started_at) && isDisplayTime(value.ended_at) && isDuration(value.duration);
}

/** 一覧を更新する前に、ページ全体の形式と次の位置を検査する。 */
export function isHistoryPage(value: unknown, deleted: boolean): value is HistoryPage {
  return isRecord(value) && isHistoryTimeZone(value.time_zone) && Array.isArray(value.rows)
    && value.rows.length <= 50 && value.rows.every((row: unknown) => isHistoryRow(row) && (row.deleted_at !== null) === deleted)
    && (value.next === null || (value.rows.length > 0 && isCursor(value.next)));
}

/** 行の操作を、開始時刻で識別できるボタンにする。 */
function rowAction(row: HistoryRow, label: string, className: string, action: () => void): HTMLButtonElement {
  const button = document.createElement("button");
  button.type = "button";
  button.className = `secondary ${className}`;
  button.textContent = label;
  button.setAttribute("aria-label", `${row.started_at} の記録の${label}`);
  button.addEventListener("click", action);
  return button;
}

/** 記録の実際の対象、または指定・観測の状態を表示する。 */
export function targetLabel(row: HistoryRow): string {
  return row.target ?? (row.origin === "manual" ? "指定なし" : "対象不明");
}

/** 1件の対象・開始終了・計測元をキーボードから読み取れる記録行にする。 */
export function historyItem(row: HistoryRow, buttons: readonly HTMLButtonElement[] = []): HTMLLIElement {
  const item = document.createElement("li");
  item.className = "panel history-record";
  item.dataset.recordId = row.id;
  item.tabIndex = -1;
  const subject: [string, string][] = [
    ["プロジェクト", row.project_name ?? "未分類"],
    ["対象", targetLabel(row)],
  ];
  if (row.unassigned_reason !== null) {
    subject.push(["未分類の理由", reasonLabels[row.unassigned_reason]]);
  }
  const time: [string, string][] = [["開始", row.started_at], ["終了", row.ended_at], ["時間", row.duration]];
  if (row.deleted_at !== null) {
    time.push(["削除時刻", row.deleted_at]);
  }
  const origin = row.is_edited ? `${originLabels[row.origin]} · 修正済み` : originLabels[row.origin];
  item.append(
    describeValues("history-subject", subject),
    describeValues("history-time", time),
    describeValues("history-source", [["計測元", sourceLabels[row.source]], ["由来", origin]]),
  );
  if (buttons.length > 0) {
    const actions = document.createElement("div");
    actions.className = "row-actions history-row-actions";
    const feedback = document.createElement("p");
    feedback.className = "status history-row-status";
    feedback.setAttribute("role", "status");
    actions.append(feedback, ...buttons);
    item.append(actions);
  }
  return item;
}

/** 一覧と続きの位置を保持し、同時に複数の更新が走らないようにする。 */
export class HistoryView {
  private readonly view = document.getElementById("history-view");
  private readonly rows = document.getElementById("history-rows");
  private readonly empty = document.getElementById("history-empty");
  private readonly status = document.getElementById("history-status");
  private readonly pageStatus = document.getElementById("history-page-status");
  private readonly refresh = document.getElementById("refresh-history");
  private readonly more = document.getElementById("more-history");
  private readonly add = document.getElementById("new-recording");
  private readonly timeZoneLabel = element("history-time-zone", HTMLParagraphElement);
  private readonly saveStatus = element("recording-save-status", HTMLParagraphElement);
  private readonly currentMode = element("show-current-recordings", HTMLButtonElement);
  private readonly deletedMode = element("show-deleted-recordings", HTMLButtonElement);
  private readonly purgeDialog = element("purge-recording-dialog", HTMLDialogElement);
  private readonly purgeDetails = element("purge-recording-details", HTMLDivElement);
  private readonly purgeStatus = element("purge-recording-status", HTMLParagraphElement);
  private readonly purgeCancel = element("cancel-purge-recording", HTMLButtonElement);
  private readonly purgeConfirm = element("confirm-purge-recording", HTMLButtonElement);
  private readonly editor = new RecordingEditor((id) => void this.refreshSaved(id));
  private readonly revisions = new RecordingRevisions();
  private next: HistoryCursor | null = null;
  private loaded = false;
  private deleted = false;
  private changing = false;
  private purgeRow?: HistoryRow;
  private request?: Promise<void>;
  private version = 0;
  private timeZone?: string;
  private checkedGeneration?: string;
  private displayedGeneration?: string;

  /** 一覧の操作と、完全削除の明示的な確認を登録する。 */
  constructor() {
    this.refresh?.addEventListener("click", () => {
      if (!this.changing) {
        void this.fetch(null);
      }
    });
    this.add?.addEventListener("click", () => this.openEditor());
    this.more?.addEventListener("click", () => {
      if (this.next && !this.changing) {
        void this.fetch(this.next);
      }
    });
    this.currentMode.addEventListener("click", () => this.selectMode(false));
    this.deletedMode.addEventListener("click", () => this.selectMode(true));
    this.purgeCancel.addEventListener("click", () => this.purgeDialog.close());
    this.purgeConfirm.addEventListener("click", () => {
      if (this.purgeRow && this.purgeDialog.open) {
        void this.changeStatus(this.purgeRow, { kind: "purge", confirmed: true });
      }
    });
    this.purgeDialog.addEventListener("cancel", (event) => {
      if (this.changing) {
        event.preventDefault();
      }
    });
    this.purgeDialog.addEventListener("close", () => {
      if (!this.purgeDialog.open) {
        this.purgeRow = undefined;
      }
    });
  }

  /** 画面に戻ったときは、保存済みのタイムゾーンと記録を読み直す。 */
  load(settingsPending?: Promise<void>): Promise<void> {
    const version = ++this.version;
    const previous = this.request;
    this.timeZone = undefined;
    if (!settingsPending && !previous) {
      return this.fetch(null, true);
    }
    return this.trackRequest(Promise.all([settingsPending, previous]).then(async () => {
      if (this.version === version && this.view?.hidden === false) {
        await this.readPage(null, true, false);
      }
    }));
  }

  /** 確定済み記録を検知し、編集や確認を妨げない時点で表示中のページを読み直す。 */
  recordingsChecked(generation: string): void {
    this.checkedGeneration = generation;
    if (this.loaded && this.displayedGeneration !== generation && this.view?.hidden === false
      && !this.deleted && !this.request && !this.changing && !this.view.querySelector("dialog[open]")) {
      void this.fetch(null, true, true);
    }
  }

  /** 振り分けが確定したら通常一覧の古い案件表示を破棄する。 */
  invalidateAssignments(): void {
    if (this.deleted) {
      return;
    }
    this.version += 1;
    this.loaded = false;
    this.next = null;
    if (this.rows) {
      this.rows.replaceChildren();
      this.rows.hidden = true;
    }
    if (this.empty) {
      this.empty.hidden = true;
    }
    if (this.more) {
      this.more.hidden = true;
    }
    if (this.status) {
      showStatus(this.status, "");
    }
    if (this.pageStatus) {
      showStatus(this.pageStatus, "");
    }
    if (this.view?.hidden === false) {
      void this.load();
    }
  }

  /** 一覧を切り替え、古いページの行や続きの位置を新しい一覧に引き継がない。 */
  private selectMode(deleted: boolean): void {
    if (this.deleted === deleted || this.request || this.changing) {
      return;
    }
    this.deleted = deleted;
    this.loaded = false;
    this.timeZone = undefined;
    this.next = null;
    this.currentMode.setAttribute("aria-pressed", String(!deleted));
    this.deletedMode.setAttribute("aria-pressed", String(deleted));
    showStatus(this.saveStatus, "");
    if (this.add) {
      this.add.hidden = deleted;
    }
    if (this.rows) {
      this.rows.replaceChildren();
      this.rows.hidden = true;
      this.rows.setAttribute("aria-label", deleted ? "削除済みの記録" : "確定済みの記録");
    }
    if (this.empty) {
      this.empty.textContent = deleted ? "削除済みの記録はありません。" : "確定済みの記録はありません。";
      this.empty.hidden = true;
    }
    if (this.more) {
      this.more.hidden = true;
    }
    void this.fetch(null);
  }

  /** 新しい編集では前の保存通知を消してからフォームを開く。 */
  private openEditor(row?: HistoryRow): void {
    if (this.deleted || this.changing || !this.timeZone) {
      return;
    }
    showStatus(this.saveStatus, "");
    this.editor.open(row, this.timeZone);
  }

  /** 保存後は進行中の取得が終わった時点で、確定済みの先頭ページを再取得する。 */
  private async refreshSaved(id: string): Promise<void> {
    showStatus(this.saveStatus, "記録を保存しました。");
    const previousFocus = document.activeElement;
    if (this.request) {
      await this.request;
    }
    await this.fetch(null);
    const saved = this.rows?.querySelector<HTMLLIElement>(`[data-record-id="${id}"]`);
    this.restoreFocus(previousFocus, saved ?? this.add);
  }

  /** 同じ操作の続きである場合にだけ、入れ替わった行からフォーカスを戻す。 */
  private restoreFocus(previousFocus: Element | null, next: HTMLElement | null): void {
    if (this.view?.hidden === false && (document.activeElement === previousFocus
      || (document.activeElement === document.body && !previousFocus?.isConnected))) {
      next?.focus();
    }
  }

  /** 削除済みの対象・期間・案件を示して、完全削除する記録の確認を求める。 */
  private openPurge(row: HistoryRow): void {
    if (!this.deleted || row.deleted_at === null || this.request || this.changing || this.purgeDialog.open) {
      return;
    }
    this.purgeRow = row;
    this.purgeDetails.replaceChildren(describeValues("revision-values", [
      ["プロジェクト", row.project_name ?? "未分類"], ["対象", targetLabel(row)],
      ["開始時刻", row.started_at], ["終了時刻", row.ended_at], ["削除時刻", row.deleted_at],
    ]));
    showStatus(this.purgeStatus, "");
    this.updateControls();
    this.purgeDialog.showModal();
    this.purgeCancel.focus();
  }

  /** 保存したリビジョンと状態を照合し、状態変更の確定後にだけ一覧から移す。 */
  private async changeStatus(row: HistoryRow, action: StatusChange): Promise<void> {
    if (this.request || this.changing || (row.deleted_at !== null) !== this.deleted
      || (action.kind !== "delete") !== this.deleted
      || (action.kind === "purge" && (!this.purgeDialog.open || this.purgeRow !== row))) {
      return;
    }
    const purging = action.kind === "purge";
    const rowStatus = this.rows?.querySelector<HTMLParagraphElement>(
      `[data-record-id="${row.id}"] .history-row-status`,
    );
    const status = purging ? this.purgeStatus : rowStatus ?? this.saveStatus;
    const messages = statusMessages[action.kind];
    this.changing = true;
    this.updateControls();
    showStatus(this.saveStatus, "");
    showStatus(status, messages.active);
    try {
      const result = await invoke("change_recording_status", {
        input: { id: row.id, expected_revision: row.revision, action },
      });
      if (result !== null) {
        throw new Error("記録の状態変更を確認できませんでした。");
      }
      if (purging) {
        this.purgeDialog.close();
      }
      const previousFocus = document.activeElement;
      this.rows?.querySelector(`[data-record-id="${row.id}"]`)?.remove();
      showStatus(this.saveStatus, messages.success);
      await this.fetch(null);
      this.restoreFocus(previousFocus, this.deleted ? this.deletedMode : this.currentMode);
    } catch (error) {
      const outdated = typeof error === "string" && outdatedMessages.has(error);
      if (purging && outdated) {
        this.purgeRow = undefined;
      }
      const retry = outdated
        ? purging ? "閉じてから「更新」で最新の一覧を確認してください。" : "「更新」で最新の一覧を確認してください。"
        : "もう一度お試しください。";
      showStatus(status, messages.failed + retry, true);
    } finally {
      this.changing = false;
      this.updateControls();
      if (purging && this.purgeDialog.open) {
        this.purgeCancel.focus();
      }
    }
  }

  /** 現在の状態で行える記録操作を表示する。 */
  private renderRow(row: HistoryRow): HTMLLIElement {
    const audit = rowAction(row, "変更履歴", "view-recording-revisions", () => {
      if (!this.changing && this.timeZone) {
        void this.revisions.open(row);
      }
    });
    if (row.deleted_at === null) {
      return historyItem(row, [
        rowAction(row, "編集", "edit-recording", () => this.openEditor(row)),
        audit,
        rowAction(row, "削除", "delete-recording recording-status-action",
          () => void this.changeStatus(row, { kind: "delete" })),
      ]);
    }
    return historyItem(row, [
      audit,
      rowAction(row, "復元", "restore-recording recording-status-action",
        () => void this.changeStatus(row, { kind: "restore" })),
      rowAction(row, "完全削除", "purge-recording recording-status-action", () => this.openPurge(row)),
    ]);
  }

  /** 同時に届いた要求は同じ取得の終了を待つ。 */
  private fetch(before: HistoryCursor | null, retainPages = false, automatic = false): Promise<void> {
    return this.request ?? this.trackRequest(this.readPage(before, retainPages, automatic));
  }

  /** 設定の確定待ちも含め、現在の読み取りだけが操作を再開できるようにする。 */
  private trackRequest(read: Promise<void>): Promise<void> {
    const request = read.finally(() => {
      if (this.request === request) {
        this.request = undefined;
        this.updateControls();
      }
    });
    this.request = request;
    this.updateControls();
    return request;
  }

  /** 一覧を変更する前に、ページと次の照会位置の形式を確認する。 */
  private async requestPage(before: HistoryCursor | null): Promise<HistoryPage> {
    const page = await invoke("get_history", { before, deleted: this.deleted });
    if (!isHistoryPage(page, this.deleted) || (before !== null
      && page.next?.id === before.id && page.next.started_at_utc_ms === before.started_at_utc_ms)) {
      throw new Error("記録の形式を確認できませんでした。");
    }
    return page;
  }

  /** 確定したページだけを反映し、読み込み失敗時は直前までの一覧を保持する。 */
  private async readPage(before: HistoryCursor | null, retainPages: boolean, automatic: boolean): Promise<void> {
    const status = before === null ? this.status : this.pageStatus;
    const { rows, empty, more } = this;
    if (!rows || !empty || !status || !more) {
      return;
    }
    const version = this.version;
    const generation = this.checkedGeneration;
    const retainedCount = retainPages ? rows.childElementCount : 0;
    if (!automatic) {
      showStatus(status, "記録を読み込んでいます。");
      if (before === null && this.pageStatus) {
        showStatus(this.pageStatus, "");
      }
    }
    try {
      const page = await this.requestPage(before);
      const records = [...page.rows];
      let next = page.next;
      while (next && records.length < retainedCount) {
        const continuation = await this.requestPage(next);
        if (continuation.time_zone !== page.time_zone) {
          throw new Error("表示のタイムゾーンが変わりました。");
        }
        records.push(...continuation.rows);
        next = continuation.next;
      }
      if (version !== this.version || (automatic && (this.view?.hidden || this.view?.querySelector("dialog[open]")))) {
        return;
      }
      if (before !== null && page.time_zone !== this.timeZone) {
        showStatus(status, "表示のタイムゾーンが変わりました。「更新」で最初から読み込んでください。", true);
        return;
      }
      const items = records.map((row) => this.renderRow(row));
      const moveFocus = before !== null && this.view?.hidden === false && document.activeElement === more;
      const active = document.activeElement;
      const focusedId = active?.closest("[data-record-id]")?.getAttribute("data-record-id");
      const focusedAction = active instanceof HTMLButtonElement ? active.className : undefined;
      if (before === null) {
        rows.replaceChildren(...items);
        this.timeZone = page.time_zone;
        this.timeZoneLabel.textContent = `時刻のタイムゾーン ${page.time_zone}`;
        this.displayedGeneration = generation;
        if (focusedId && this.view?.hidden === false && document.activeElement === document.body) {
          const row = items.find((item) => item.dataset.recordId === focusedId);
          const action = row && Array.from(row.querySelectorAll("button")).find((button) => button.className === focusedAction);
          (action ?? row ?? this.refresh)?.focus();
        }
      } else {
        rows.append(...items);
      }
      this.loaded = true;
      this.next = next;
      rows.hidden = rows.childElementCount === 0;
      empty.hidden = !rows.hidden;
      more.hidden = next === null;
      if (this.status && (before === null || this.status.dataset.state !== "error")) {
        showStatus(this.status, rows.hidden ? "" : `${rows.childElementCount}件を表示しています。`);
      }
      if (before !== null) {
        status.textContent = items.length === 0 ? "続きの記録はありません。" : `${items.length}件を追加しました。`;
      }
      if (moveFocus) {
        const focusTarget = items[0] ?? rows.querySelector("li:last-child");
        focusTarget?.focus();
      }
    } catch {
      if (version !== this.version) {
        return;
      }
      status.dataset.state = "error";
      status.textContent = before === null
        ? "記録を読み込めませんでした。「更新」で再試行してください。"
        : "続きの記録を読み込めませんでした。「さらに表示」で再試行してください。";
    }
  }

  /** 一覧と状態変更を同時に実行せず、完全削除の操作中はダイアログを維持する。 */
  private updateControls(): void {
    const pending = String(this.request !== undefined || this.changing);
    const timeActionsUnavailable = this.changing || !this.timeZone;
    for (const button of [this.refresh, this.more, this.currentMode, this.deletedMode]) {
      button?.setAttribute("aria-disabled", pending);
    }
    if (this.add instanceof HTMLButtonElement) {
      this.add.disabled = timeActionsUnavailable;
    }
    this.rows?.setAttribute("aria-busy", String(this.request !== undefined));
    this.rows?.querySelectorAll<HTMLButtonElement>(".edit-recording, .view-recording-revisions").forEach((button) => {
      button.disabled = timeActionsUnavailable;
    });
    this.rows?.querySelectorAll(".recording-status-action").forEach((button) => {
      button.setAttribute("aria-disabled", pending);
    });
    this.purgeCancel.disabled = this.changing;
    this.purgeConfirm.disabled = this.changing || this.purgeRow === undefined;
  }
}

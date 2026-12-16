/** 未分類の区間を対象ごとに表示し、選んだ区間を一つの案件へまとめて振り分ける。 */

import { loadCatalog } from "./catalog-model.js";
import { element, showStatus } from "./controls.js";
import { isHistoryPage, targetLabel, type HistoryCursor, type HistoryPage, type HistoryRow } from "./history.js";
import { invoke, isRecord } from "./ipc.js";
import { describeValues } from "./recording-display.js";
import { isRecordingId, originLabels, reasonLabels, sourceLabels } from "./recording-model.js";

/** 対象の一致を判断するための、Rustで確認済みのキーを持つ未分類記録。 */
interface UnassignedRow extends HistoryRow {
  readonly target_key: string | null;
  readonly terminal_session_key: string | null;
}

/** 区間はそのまま保持し、同じ対象を表示するときだけまとめる。 */
interface Candidate {
  readonly key: string;
  readonly kind: "target" | "terminal_session" | "single";
  readonly rows: UnassignedRow[];
}

const outdatedErrors = new Set([
  "プロジェクトが割り当て済みの記録があります。未分類の一覧を開き直してください。",
  "記録が別の操作で更新されました。履歴を開き直してください。",
  "指定した記録が見つかりません。",
  "削除済みの記録は、復元してから操作してください。",
]);

/** 確定した未分類だけを受け取り、キー不明の区間もそのまま残す。 */
function isUnassignedPage(value: unknown): value is Omit<HistoryPage, "rows"> & { rows: readonly UnassignedRow[] } {
  return isHistoryPage(value, false) && value.rows.every((row) =>
    isRecord(row) && row.project_id === null
    && (row.target_key === null || (typeof row.target_key === "string" && row.target_key.length > 0))
    && (row.terminal_session_key === null
      || (row.source === "terminal" && row.target_key === null
        && typeof row.terminal_session_key === "string" && /^[0-9a-f]{32}$/.test(row.terminal_session_key))));
}

/** 計測元と対象キーの両方が一致する区間を、初出順にまとめる。 */
function groupRows(records: readonly UnassignedRow[]): Candidate[] {
  const groups = new Map<string, Candidate>();
  for (const row of records) {
    const kind = row.target_key !== null ? "target" : row.terminal_session_key !== null ? "terminal_session" : "single";
    const key = JSON.stringify([kind, row.source, row.target_key ?? row.terminal_session_key ?? row.id]);
    const group = groups.get(key);
    if (group) {
      group.rows.push(row);
    } else {
      groups.set(key, { key, kind, rows: [row] });
    }
  }
  return [...groups.values()];
}

/** 未分類のページと、利用者が確認した各区間のリビジョンを管理する。 */
export class UnassignedView {
  private readonly view = element("unassigned-view", HTMLElement);
  private readonly timeZoneLabel = element("unassigned-time-zone", HTMLParagraphElement);
  private readonly form = element("unassigned-form", HTMLFormElement);
  private readonly project = element("unassigned-project", HTMLSelectElement);
  private readonly submit = element("assign-unassigned", HTMLButtonElement);
  private readonly refresh = element("refresh-unassigned", HTMLButtonElement);
  private readonly more = element("more-unassigned", HTMLButtonElement);
  private readonly empty = element("unassigned-empty", HTMLParagraphElement);
  private readonly list = element("unassigned-groups", HTMLUListElement);
  private readonly status = element("unassigned-status", HTMLParagraphElement);
  private readonly pageStatus = element("unassigned-page-status", HTMLParagraphElement);
  private readonly selectionStatus = element("unassigned-selection-status", HTMLParagraphElement);
  private readonly assignmentStatus = element("unassigned-assignment-status", HTMLParagraphElement);
  private readonly projectStatus = element("unassigned-project-status", HTMLParagraphElement);
  private readonly retryProjects = element("retry-unassigned-projects", HTMLButtonElement);
  private readonly selected = new Map<string, string>();
  private readonly intervalChecks = new Map<string, HTMLInputElement>();
  private readonly groupChecks = new Map<HTMLInputElement, readonly UnassignedRow[]>();
  private readonly details = new Map<string, HTMLDetailsElement>();
  private records: readonly UnassignedRow[] = [];
  private next: HistoryCursor | null = null;
  private loaded = false;
  private pageRequest?: Promise<void>;
  private projectsReady = false;
  private projectsLoading = false;
  private assignment?: Promise<void>;
  private timeZone?: string;

  /** 更新と振り分けを行う操作を登録する。 */
  constructor(private readonly onAssigned: () => void) {
    this.refresh.addEventListener("click", () => void this.load());
    this.more.addEventListener("click", () => {
      if (this.next && !this.assignment) {
        void this.readPage(this.next);
      }
    });
    this.project.addEventListener("change", () => this.updateControls());
    this.retryProjects.addEventListener("click", () => void this.loadProjects());
    this.form.addEventListener("submit", (event) => {
      event.preventDefault();
      if (this.canAssign()) {
        this.assignment = Promise.resolve().then(() => this.assign()).finally(() => {
          this.assignment = undefined;
          this.updateControls();
        });
        this.updateControls();
      }
    });
  }

  /** 未分類を開くたび、先頭ページと登録済みの案件を最新の値で表示する。 */
  async load(settingsPending?: Promise<void>): Promise<void> {
    let pending = this.assignment ?? this.pageRequest;
    while (pending) {
      if (!settingsPending) {
        return;
      }
      await pending;
      pending = this.assignment ?? this.pageRequest;
    }
    await this.readPage(null, settingsPending);
    if (this.records.length !== 0) {
      await this.loadProjects();
    }
  }

  /** ページ取得を直列化し、設定待ちの間も古い時刻の一覧からの振り分けを防ぐ。 */
  private readPage(before: HistoryCursor | null, settingsPending?: Promise<void>): Promise<void> {
    if (!this.pageRequest) {
      this.pageRequest = Promise.resolve().then(() => this.fetchPage(before, settingsPending)).finally(() => {
        this.pageRequest = undefined;
        this.updateControls();
      });
      this.updateControls();
    }
    return this.pageRequest;
  }

  /** 成功したページだけを表示し、更新で変わった区間は選び直せるようにする。 */
  private async fetchPage(before: HistoryCursor | null, settingsPending?: Promise<void>): Promise<void> {
    const feedback = before === null ? this.status : this.pageStatus;
    showStatus(feedback, "未分類の記録を読み込んでいます。");
    if (before === null) {
      showStatus(this.pageStatus, "");
    }
    try {
      if (settingsPending) {
        await settingsPending;
      }
      const page = await invoke("get_unassigned_history", { before });
      if (!isUnassignedPage(page) || (before !== null
        && page.next?.id === before.id && page.next.started_at_utc_ms === before.started_at_utc_ms)) {
        throw new Error("未分類の記録の形式を確認できませんでした。");
      }
      if (before !== null && page.time_zone !== this.timeZone) {
        showStatus(feedback, "表示のタイムゾーンが変わりました。「更新」で最初から読み込んでください。", true);
        return;
      }
      this.timeZone = page.time_zone;
      this.timeZoneLabel.textContent = `時刻のタイムゾーン ${page.time_zone}`;
      const oldIds = new Set(before === null ? [] : this.records.map(({ id }) => id));
      const incoming = page.rows.filter(({ id }) => !oldIds.has(id));
      const moveFocus = before !== null && document.activeElement === this.more && !this.view.hidden;
      this.records = before === null ? incoming : [...this.records, ...incoming];
      this.next = page.next;
      this.loaded = true;
      this.reconcileSelections();
      this.render();
      showStatus(this.status, this.records.length === 0 ? "" : `${this.records.length}件を表示しています。`);
      if (before !== null) {
        showStatus(this.pageStatus, incoming.length === 0 ? "続きの記録はありません。" : `${incoming.length}件を追加しました。`);
      }
      if (moveFocus) {
        const first = incoming[0] && this.intervalChecks.get(incoming[0].id);
        const parent = first?.closest("details");
        const focus = parent && !parent.open ? parent.querySelector("summary") : first;
        (focus ?? this.refresh).focus();
      }
    } catch {
      showStatus(feedback, before === null
        ? "未分類の記録を読み込めませんでした。「更新」で再試行してください。"
        : "続きの記録を読み込めませんでした。「さらに表示」で再試行してください。", true);
    }
  }

  /** 一覧の更新後も、直前に選んでいた案件が登録済みなら選択を保持する。 */
  private async loadProjects(): Promise<void> {
    if (this.projectsLoading || this.assignment) {
      return;
    }
    this.projectsLoading = true;
    this.retryProjects.hidden = true;
    this.updateControls();
    showStatus(this.projectStatus, "プロジェクトを読み込んでいます。");
    try {
      const { projects } = await loadCatalog();
      const previous = this.project.value;
      const choices = projects.map(({ id, name }) => new Option(name, String(id)));
      this.project.replaceChildren(new Option("プロジェクトを選択", ""), ...choices);
      this.project.value = choices.some(({ value }) => value === previous) ? previous : "";
      this.projectsReady = choices.length > 0;
      showStatus(this.projectStatus, this.projectsReady ? "" : "振り分け先がありません。「プロジェクト・計測対象」でプロジェクトを作成してください。");
    } catch {
      showStatus(this.projectStatus, "プロジェクトを読み込めませんでした。再読み込みしてください。", true);
      this.retryProjects.hidden = false;
      this.projectsReady = false;
    } finally {
      this.projectsLoading = false;
      this.updateControls();
    }
  }

  /** 確認済みの選択と案件を送り、成功するまで一覧と選択を変えない。 */
  private async assign(): Promise<void> {
    const projectId = this.project.value;
    const records = [...this.selected].map(([id, expected_revision]) => ({ id, expected_revision }));
    const previousFocus = document.activeElement;
    showStatus(this.assignmentStatus, "記録を振り分けています。");
    try {
      const result = await invoke("assign_unassigned_recordings", { input: { project_id: projectId, records } });
      if (result !== null) {
        throw new Error("振り分けの結果を確認できませんでした。");
      }
      const assigned = new Set(records.map(({ id }) => id));
      this.records = this.records.filter(({ id }) => !assigned.has(id));
      this.selected.clear();
      this.onAssigned();
      this.render();
      showStatus(this.assignmentStatus, `${records.length}件をプロジェクトに振り分けました。`);
      await this.readPage(null);
      if (previousFocus === this.submit && !this.view.hidden && document.activeElement === document.body) {
        this.refresh.focus();
      }
    } catch (error) {
      const message = typeof error === "string" && outdatedErrors.has(error)
        ? "選択した記録が更新されました。「更新」で確認してから選び直してください。"
        : "記録を振り分けられませんでした。選択を確認して再試行してください。";
      showStatus(this.assignmentStatus, message, true);
    }
  }

  /** ページ更新で確認できなかった選択や、更新された区間の選択を外す。 */
  private reconcileSelections(): void {
    const current = new Map(this.records.map(({ id, revision }) => [id, revision]));
    for (const [id, revision] of this.selected) {
      if (current.get(id) !== revision) {
        this.selected.delete(id);
      }
    }
  }

  /** 対象の展開状態を引き継ぎ、表示と選択を確認済みの区間に合わせる。 */
  private render(): void {
    const opened = new Set([...this.details].filter(([, item]) => item.open).map(([key]) => key));
    const active = document.activeElement;
    const focusedRow = this.list.contains(active) ? active?.closest("[data-record-id]")?.getAttribute("data-record-id") : null;
    this.details.clear();
    this.intervalChecks.clear();
    this.groupChecks.clear();
    this.list.replaceChildren(...groupRows(this.records).map((group) => this.renderGroup(group, opened.has(group.key))));
    const hasRecords = this.records.length !== 0;
    this.list.hidden = !hasRecords;
    this.form.hidden = !hasRecords;
    this.empty.hidden = !this.loaded || hasRecords || this.next !== null;
    this.more.hidden = this.next === null;
    this.updateControls();
    if (focusedRow && !this.view.hidden && document.activeElement === document.body) {
      (this.intervalChecks.get(focusedRow) ?? this.refresh).focus();
    }
  }

  /** 同じ対象か確認済みターミナルセッションだけを、区間ごと確認できる候補にする。 */
  private renderGroup(group: Candidate, open: boolean): HTMLLIElement {
    const [first] = group.rows;
    if (group.kind === "single" || (group.kind === "terminal_session" && group.rows.length < 2)) {
      return this.renderInterval(first, false);
    }
    const item = document.createElement("li");
    item.className = "panel unassigned-candidate";
    const details = document.createElement("details");
    details.className = "unassigned-group";
    details.open = open;
    this.details.set(group.key, details);
    const summary = document.createElement("summary");
    const title = document.createElement("span");
    title.className = "unassigned-target";
    title.textContent = group.kind === "terminal_session" ? "同じターミナルセッションの候補" : targetLabel(first);
    const meta = document.createElement("span");
    meta.className = "subtle";
    meta.textContent = `${sourceLabels[first.source]} · 表示中 ${group.rows.length}件`;
    summary.append(title, meta);
    const intervals = document.createElement("ul");
    intervals.className = "unassigned-intervals";
    intervals.setAttribute("role", "list");
    intervals.append(...group.rows.map((row) => this.renderInterval(row, true)));
    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    checkbox.className = "unassigned-group-checkbox";
    const label = document.createElement("label");
    label.className = "checkbox-field";
    label.append(checkbox, "この対象の表示中の記録を選択");
    this.groupChecks.set(checkbox, group.rows);
    checkbox.addEventListener("change", () => this.selectRecords(group.rows, checkbox.checked));
    details.append(summary, label, intervals);
    item.append(details);
    return item;
  }

  /** 区間を結合せず、各記録の時刻・由来・未分類の理由を表示する。 */
  private renderInterval(row: UnassignedRow, grouped: boolean): HTMLLIElement {
    const item = document.createElement("li");
    item.className = grouped ? "unassigned-interval" : "panel unassigned-interval";
    item.dataset.recordId = row.id;
    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    checkbox.className = "unassigned-record-checkbox";
    checkbox.setAttribute("aria-label", `${row.started_at} 開始の記録を選択`);
    const label = document.createElement("label");
    label.className = "checkbox-field";
    label.append(checkbox, "選択");
    const fields: [string, string][] = grouped ? [] : [
      ["対象", targetLabel(row)], ["計測元", sourceLabels[row.source]],
    ];
    fields.push(["開始", row.started_at], ["終了", row.ended_at], ["時間", row.duration],
      ["由来", originLabels[row.origin]], ["未分類の理由", row.unassigned_reason ? reasonLabels[row.unassigned_reason] : "理由不明"]);
    item.append(label, describeValues("unassigned-values", fields));
    this.intervalChecks.set(row.id, checkbox);
    checkbox.addEventListener("change", () => this.selectRecords([row], checkbox.checked));
    return item;
  }

  /** 今表示している区間のリビジョンを、個別または同じ対象の単位で記憶する。 */
  private selectRecords(records: readonly UnassignedRow[], selected: boolean): void {
    if (this.assignment) {
      return;
    }
    for (const row of records) {
      if (selected) {
        this.selected.set(row.id, row.revision);
      } else {
        this.selected.delete(row.id);
      }
    }
    this.updateControls();
  }

  /** 案件が選ばれ、現在の区間が取得中または保存中でないことを確認する。 */
  private canAssign(): boolean {
    return !this.assignment && !this.pageRequest && !this.projectsLoading && this.projectsReady
      && this.selected.size > 0 && isRecordingId(this.project.value);
  }

  /** 部分選択を表示し、保存の多重実行を防ぐ。 */
  private updateControls(): void {
    const busy = this.pageRequest !== undefined || this.assignment !== undefined;
    this.list.setAttribute("aria-busy", String(busy));
    this.refresh.setAttribute("aria-disabled", String(busy));
    this.more.setAttribute("aria-disabled", String(busy));
    this.submit.setAttribute("aria-disabled", String(!this.canAssign()));
    this.project.disabled = this.assignment !== undefined || this.projectsLoading || !this.projectsReady;
    this.retryProjects.disabled = this.assignment !== undefined || this.projectsLoading;
    const selection = `選択 ${this.selected.size}件`;
    if (this.selectionStatus.textContent !== selection) {
      this.selectionStatus.textContent = selection;
    }
    for (const [id, checkbox] of this.intervalChecks) {
      checkbox.checked = this.selected.has(id);
      checkbox.disabled = this.assignment !== undefined;
    }
    for (const [checkbox, rows] of this.groupChecks) {
      const count = rows.filter(({ id }) => this.selected.has(id)).length;
      checkbox.checked = count === rows.length;
      checkbox.indeterminate = count > 0 && count < rows.length;
      checkbox.disabled = this.assignment !== undefined;
    }
  }
}

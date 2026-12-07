/** 確定済み区間の集計条件を管理し、表示中と同じ集計結果をCSVに保存する。 */

import { element, showFieldError, showStatus } from "./controls.js";
import { invoke, isDuration, isRecord } from "./ipc.js";
import { isRecordingId } from "./recording-model.js";
import { ReportDetailsView } from "./report-details.js";

/** 集計する現地の日付範囲と、選ばれた案件のID。 */
interface ReportInput {
  from_date: string;
  through_date: string;
  time_zone: string;
  project_ids: string[];
}

/** Rustで整形済みの、確定記録だけを用いた集計結果。 */
interface Report {
  readonly from_date: string;
  readonly through_date: string;
  readonly time_zone: string;
  readonly projects: readonly { name: string; time: string }[];
  readonly days: readonly { date: string; actual_time: string }[];
  readonly actual_time: string;
  readonly unassigned_count: number;
}

/** 利用可能な案件と、保存されている集計タイムゾーン。 */
interface ReportOptions {
  readonly time_zone: string;
  readonly projects: readonly { id: string; name: string }[];
}

/** 表示した結果のIDと、それを得たときの条件を対応させる。 */
interface ConfirmedReport {
  readonly id: string;
  readonly key: string;
  readonly timeZone: string;
  readonly visit: number;
}

const invalidStart = "集計の開始日を正しく指定してください。";
const invalidEnd = "集計の終了日を正しく指定してください。";
const reversedDates = "集計の終了日は開始日以降に指定してください。";
const invalidZone = "集計タイムゾーンを正しく指定してください。";
const outdatedProjects = "選択したプロジェクトが見つかりません。";
const staleCsv = "表示中の集計を更新してからCSVを保存してください。";
const existingCsv = "同じ名前のファイルがあります。別の名前を選んでください。";
const updatePrompt = "条件を適用するには「集計を更新」を選択してください。";

/** 端末の初期値を取得できない環境ではUTCを使う。 */
export function systemTimeZone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
  } catch {
    return "UTC";
  }
}

/** 指定のタイムゾーンの暦日を、日付入力欄に設定できる形式で取得する。 */
function todayInZone(timeZone: string): string {
  const now = new Date();
  try {
    const parts = new Intl.DateTimeFormat("en", {
      calendar: "gregory", numberingSystem: "latn", timeZone, year: "numeric", month: "2-digit", day: "2-digit",
    }).formatToParts(now);
    const byPart = new Map(parts.map(({ type, value }) => [type, value]));
    const date = `${byPart.get("year")}-${byPart.get("month")}-${byPart.get("day")}`;
    if (isDate(date)) {
      return date;
    }
  } catch {
    // この環境にタイムゾーンの定義がない場合も、初期日付はUTCから選べる。
  }
  return now.toISOString().slice(0, 10);
}

/** 日付として扱うIPCの表記を検査する。 */
function isDate(value: unknown): value is string {
  return typeof value === "string" && /^\d{4}-\d{2}-\d{2}$/.test(value);
}

/** 案件IDと表示名を、選択肢に加える前に検査する。 */
function isReportOptions(value: unknown): value is ReportOptions {
  return isRecord(value) && typeof value.time_zone === "string" && value.time_zone.length > 0
    && Array.isArray(value.projects) && value.projects.every((project: unknown) =>
      isRecord(project) && isRecordingId(project.id) && typeof project.name === "string");
}

/** 表示値とCSVで使うIDを、描画前にまとめて検査する。 */
function isReportResponse(value: unknown): value is { id: string; report: Report } {
  if (!isRecord(value) || typeof value.id !== "string" || value.id.length === 0 || !isRecord(value.report)) {
    return false;
  }
  const report = value.report;
  return isDate(report.from_date) && isDate(report.through_date)
    && typeof report.time_zone === "string" && report.time_zone.length > 0 && isDuration(report.actual_time)
    && typeof report.unassigned_count === "number" && Number.isSafeInteger(report.unassigned_count) && report.unassigned_count >= 0
    && Array.isArray(report.projects) && report.projects.every((row: unknown) =>
      isRecord(row) && typeof row.name === "string" && isDuration(row.time))
    && Array.isArray(report.days) && report.days.every((row: unknown) =>
      isRecord(row) && isDate(row.date) && isDuration(row.actual_time));
}

/** 条件はIDの表示順に関係なく照合する。 */
function reportKey(input: ReportInput): string {
  return JSON.stringify([input.from_date, input.through_date, input.time_zone, [...input.project_ids].sort()]);
}

/** 対象の名前と整形済みの時間を、表の一行にする。 */
function reportRow(label: string, time: string): HTMLTableRowElement {
  const row = document.createElement("tr");
  const heading = document.createElement("th");
  heading.scope = "row";
  heading.textContent = label;
  const duration = document.createElement("td");
  duration.textContent = time;
  row.append(heading, duration);
  return row;
}

/** 集計条件、表示済みの結果と、その結果を保存できる状態を管理する。 */
export class ReportView {
  private readonly view = element("report-view", HTMLElement);
  private readonly form = element("report-filters", HTMLFormElement);
  private readonly fields = element("report-filter-fields", HTMLFieldSetElement);
  private readonly from = element("report-from-date", HTMLInputElement);
  private readonly through = element("report-through-date", HTMLInputElement);
  private readonly zone = element("report-time-zone", HTMLInputElement);
  private readonly fromError = element("report-from-error", HTMLParagraphElement);
  private readonly throughError = element("report-through-error", HTMLParagraphElement);
  private readonly zoneError = element("report-zone-error", HTMLParagraphElement);
  private readonly projects = element("report-projects", HTMLDivElement);
  private readonly noProjects = element("no-report-projects", HTMLParagraphElement);
  private readonly update = element("update-report", HTMLButtonElement);
  private readonly retry = element("retry-report-options", HTMLButtonElement);
  private readonly save = element("save-csv", HTMLButtonElement);
  private readonly status = element("status", HTMLParagraphElement);
  private readonly saveStatus = element("report-csv-status", HTMLParagraphElement);
  private readonly content = element("report-content", HTMLDivElement);
  private readonly stale = element("report-stale", HTMLParagraphElement);
  private readonly dateRange = element("date-range", HTMLElement);
  private readonly resultZone = element("time-zone", HTMLElement);
  private readonly actualTime = element("actual-time", HTMLParagraphElement);
  private readonly unassigned = element("unassigned-count", HTMLParagraphElement);
  private readonly projectRows = element("project-rows", HTMLTableSectionElement);
  private readonly projectTable = element("report-project-table", HTMLTableElement);
  private readonly noProjectTotals = element("report-no-project-totals", HTMLParagraphElement);
  private readonly dailyRows = element("daily-rows", HTMLTableSectionElement);
  private readonly details = new ReportDetailsView();
  private readonly checks = new Map<string, HTMLInputElement>();
  private initialized = false;
  private optionsReady = false;
  private visit = 0;
  private savedZone = "";
  private appliedInput?: ReportInput;
  private confirmed?: ConfirmedReport;
  private outdated = true;
  private operation?: "options" | "report" | "apply" | "csv";
  private pending?: Promise<void>;
  private settingsSaving = false;
  private checkedGeneration?: string;
  private displayedGeneration?: string;

  /** 入力を変更した時点で保存可否を更新し、集計の適用はフォームの送信で行う。 */
  constructor() {
    this.form.addEventListener("submit", (event) => {
      event.preventDefault();
      if (!this.operation && !this.settingsSaving && this.optionsReady) {
        void this.run("apply", () => this.requestReport(this.visit, this.input(), true));
      }
    });
    this.retry.addEventListener("click", () => void this.load());
    this.save.addEventListener("click", () => void this.saveCsv());
    for (const [field, error] of this.timeFields()) {
      field.addEventListener("input", () => showFieldError(field, error));
    }
    this.form.addEventListener("input", () => this.draftChanged());
    this.form.addEventListener("change", () => this.draftChanged());
  }

  /** 設定画面が開く前に、直前に開始された集計処理の終了を待つ。 */
  async waitForPending(): Promise<void> {
    await this.pending;
  }

  /** 利用者が適用した集計条件からタイムゾーンを保存している場合、その終了を待てるようにする。 */
  pendingTimeZoneSave(): Promise<void> | undefined {
    return this.operation === "apply" ? this.pending?.catch(() => undefined) : undefined;
  }

  /** 確定済みの変更だけを、現在適用済みの条件で表示中の集計へ反映する。 */
  recordingsChecked(generation: string): void {
    const changed = this.checkedGeneration !== generation;
    this.checkedGeneration = generation;
    if (changed && !this.view.hidden) {
      this.updateControls();
    }
    const input = this.appliedInput;
    if (this.view.hidden || !this.optionsReady || this.operation || this.settingsSaving
      || !input || (!this.outdated && this.displayedGeneration === generation)) {
      return;
    }
    void this.run("report", () => this.requestReport(this.visit, input, false, true));
  }

  /** 集計の明示更新と設定の保存を直列化し、確定したタイムゾーンを集計に反映する。 */
  async saveSettings<T extends { readonly time_zone: string }>(save: () => Promise<T>): Promise<T> {
    this.settingsSaving = true;
    this.updateControls();
    try {
      await this.waitForPending();
      const saved = await save();
      this.applySavedZone(saved.time_zone);
      return saved;
    } finally {
      this.settingsSaving = false;
      this.updateControls();
    }
  }

  /** 案件と日付の入力を保持し、保存されたタイムゾーンで次の集計を準備する。 */
  private applySavedZone(timeZone: string): void {
    this.visit += 1;
    const keepZoneDraft = this.initialized && this.zone.value !== this.savedZone;
    this.savedZone = timeZone;
    if (this.initialized && !keepZoneDraft) {
      this.zone.value = timeZone;
      showFieldError(this.zone, this.zoneError);
    }
    if (this.appliedInput) {
      this.appliedInput = { ...this.appliedInput, time_zone: timeZone };
    }
    this.outdated = true;
    showStatus(this.saveStatus, "");
    this.updateControls();
    if (!this.view.hidden) {
      void this.load();
    }
  }

  /** 開くたびに条件を読み、入力中の下書きがあれば適用済みの条件で更新する。 */
  async load(): Promise<void> {
    const visit = ++this.visit;
    this.updateControls();
    while (this.pending) {
      await this.pending;
    }
    if (this.visit !== visit || this.view.hidden) {
      return;
    }
    await this.run("options", async () => {
      const keepDraft = this.initialized
        && (!this.appliedInput || reportKey(this.appliedInput) !== reportKey(this.input()));
      const keepZone = this.initialized && this.zone.value !== this.savedZone;
      this.retry.hidden = true;
      showStatus(this.status, "集計条件を読み込んでいます。");
      showStatus(this.saveStatus, "");
      try {
        const options = await invoke("get_report_options", { initial_time_zone: systemTimeZone() });
        if (this.visit !== visit || this.view.hidden) {
          return;
        }
        if (!isReportOptions(options)) {
          throw new Error("集計条件の形式を確認できませんでした。");
        }
        if (!this.initialized) {
          const today = todayInZone(options.time_zone);
          this.from.value = `${today.slice(0, 8)}01`;
          this.through.value = today;
        }
        if (!keepZone) {
          this.zone.value = options.time_zone;
        }
        this.savedZone = options.time_zone;
        this.renderChoices(options.projects);
        this.initialized = true;
        this.optionsReady = true;
        const input = keepDraft ? this.appliedInput : this.input();
        if (keepDraft) {
          showStatus(this.status, updatePrompt);
        }
        if (input) {
          this.operation = "report";
          this.updateControls();
          await this.requestReport(visit, input, false, keepDraft);
        }
      } catch {
        if (this.visit === visit) {
          this.optionsReady = false;
          this.retry.hidden = false;
          showStatus(this.status, "集計条件を読み込めませんでした。再読み込みしてください。", true);
        }
      }
    });
  }

  /** 再表示で案件一覧を更新し、既存の選択をIDで保持する。 */
  private renderChoices(projects: ReportOptions["projects"]): void {
    const allSelected = [...this.checks.values()].every((checkbox) => checkbox.checked);
    const selected = new Set([...this.checks].filter(([, checkbox]) => checkbox.checked).map(([id]) => id));
    this.checks.clear();
    const choices = document.createDocumentFragment();
    for (const { id, name } of projects) {
      const checkbox = document.createElement("input");
      checkbox.type = "checkbox";
      checkbox.value = id;
      checkbox.dataset.projectId = id;
      checkbox.checked = allSelected || selected.has(id);
      this.checks.set(id, checkbox);
      const label = document.createElement("label");
      label.className = "checkbox-field";
      label.append(checkbox, name);
      choices.append(label);
    }
    this.projects.replaceChildren(choices);
    this.noProjects.hidden = projects.length !== 0;
  }

  /** 入力欄の値と、選ばれた案件のIDだけを集計に渡す。 */
  private input(): ReportInput {
    return {
      from_date: this.from.value,
      through_date: this.through.value,
      time_zone: this.zone.value.trim(),
      project_ids: [...this.checks].filter(([, checkbox]) => checkbox.checked).map(([id]) => id),
    };
  }

  /** 日付の範囲と必須条件を検査して、不備のある項目に示す。 */
  private validate(input: ReportInput): boolean {
    for (const [field, error] of this.timeFields()) {
      showFieldError(field, error);
    }
    if (!isDate(input.from_date)) {
      showFieldError(this.from, this.fromError, invalidStart);
      return false;
    }
    if (!isDate(input.through_date) || input.through_date < input.from_date) {
      showFieldError(this.through, this.throughError, isDate(input.through_date) ? reversedDates : invalidEnd);
      return false;
    }
    if (input.time_zone === "") {
      showFieldError(this.zone, this.zoneError, invalidZone);
      return false;
    }
    return true;
  }

  /** 適用する条件で集計し、自動更新では入力欄と入力エラーを保持する。 */
  private async requestReport(visit: number, input: ReportInput, persistTimeZone: boolean, automatic = false): Promise<void> {
    const generation = this.checkedGeneration;
    const key = reportKey(input);
    if (!automatic) {
      showStatus(this.status, "");
      showStatus(this.saveStatus, "");
      if (!this.validate(input)) {
        return;
      }
      showStatus(this.status, "保存済みの記録を集計しています。");
    }
    this.outdated = true;
    this.updateControls();
    try {
      const result = await invoke("get_report", { input, persist_time_zone: persistTimeZone });
      if (this.visit !== visit || (automatic && this.view.hidden)) {
        return;
      }
      if (!isReportResponse(result)
        || result.report.from_date !== input.from_date || result.report.through_date !== input.through_date) {
        throw new Error("集計結果の形式を確認できませんでした。");
      }
      const matches = reportKey(this.input()) === key;
      const timeZone = result.report.time_zone;
      if (persistTimeZone) {
        this.savedZone = timeZone;
      }
      if (!automatic && matches) {
        this.zone.value = timeZone;
      }
      this.appliedInput = { ...input, time_zone: timeZone };
      this.confirmed = { id: result.id, key: reportKey(this.appliedInput), timeZone, visit };
      this.displayedGeneration = generation;
      this.outdated = generation !== this.checkedGeneration;
      this.renderReport(result.report);
      if (!automatic || matches) {
        showStatus(this.status, this.confirmed.key === reportKey(this.input()) ? "" : updatePrompt);
      }
    } catch (error) {
      if (this.visit !== visit || (automatic && this.view.hidden)) {
        return;
      }
      if (reportKey(this.input()) === key) {
        this.reportError(error);
      } else if (!automatic) {
        showStatus(this.status, updatePrompt);
      }
    }
  }

  /** 集計上の入力エラーを対応する項目に伝える。 */
  private reportError(error: unknown): void {
    showStatus(this.status, "");
    switch (error) {
      case invalidStart:
        showFieldError(this.from, this.fromError, invalidStart);
        break;
      case invalidEnd:
      case reversedDates:
        showFieldError(this.through, this.throughError, error);
        break;
      case invalidZone:
        showFieldError(this.zone, this.zoneError, invalidZone);
        break;
      case outdatedProjects:
        this.retry.hidden = false;
        showStatus(this.status, "選択したプロジェクトが見つかりません。集計条件を再読み込みしてください。", true);
        break;
      default:
        showStatus(this.status, "集計できませんでした。条件を確認して再試行してください。", true);
    }
  }

  /** 集計結果を整形し直さず、未分類の件数は工数とは別に表示する。 */
  private renderReport(report: Report): void {
    this.dateRange.textContent = `${report.from_date} 〜 ${report.through_date}`;
    this.resultZone.textContent = report.time_zone;
    this.actualTime.textContent = report.actual_time;
    this.unassigned.textContent = `${report.unassigned_count}件`;
    const projects = document.createDocumentFragment();
    for (const { name, time } of report.projects) {
      projects.append(reportRow(name, time));
    }
    this.projectRows.replaceChildren(projects);
    this.projectTable.hidden = report.projects.length === 0;
    this.noProjectTotals.hidden = !this.projectTable.hidden;
    const days = document.createDocumentFragment();
    for (const { date, actual_time } of report.days) {
      days.append(reportRow(date, actual_time));
    }
    this.dailyRows.replaceChildren(days);
    this.content.hidden = false;
  }

  /** 現在の条件と一致した集計IDだけを保存に渡し、選択の取消と失敗を表示する。 */
  private async saveCsv(): Promise<void> {
    const report = this.confirmed;
    if (!report || this.operation || this.settingsSaving || !this.matchesReport()) {
      return;
    }
    await this.run("csv", async () => {
      showStatus(this.saveStatus, "CSVの保存先を選択してください。");
      try {
        const result = await invoke("save_csv", { id: report.id });
        if (typeof result !== "boolean") {
          throw new Error("CSVの保存結果を確認できませんでした。");
        }
        showStatus(this.saveStatus, result ? "CSVを保存しました。" : "CSVの保存を取り消しました。");
      } catch (error) {
        if (error === staleCsv) {
          this.outdated = true;
        }
        const message = error === staleCsv || error === existingCsv
          ? error : "CSVを保存できませんでした。保存先とファイル名を確認して再試行してください。";
        showStatus(this.saveStatus, message, true);
      }
    });
  }

  /** 保存や集計の途中に次の処理を重ねないようにする。 */
  private run(operation: "options" | "report" | "apply" | "csv", action: () => Promise<void>): Promise<void> {
    this.operation = operation;
    this.updateControls();
    this.pending = action().finally(() => {
      this.operation = undefined;
      this.pending = undefined;
      this.updateControls();
    });
    return this.pending;
  }

  /** 現在のフォームと表示した結果が、同じ訪問中の同じ条件かを確認する。 */
  private matchesReport(): boolean {
    return this.hasCurrentReport() && this.confirmed?.key === reportKey(this.input());
  }

  /** 適用済み条件の結果が、現在の表示と確定記録の世代に対応しているかを確認する。 */
  private hasCurrentReport(): boolean {
    return this.optionsReady && !this.outdated && this.confirmed?.visit === this.visit
      && this.displayedGeneration === this.checkedGeneration;
  }

  /** 適用されていない入力を保持し、表示している以前の結果と区別する。 */
  private draftChanged(): void {
    showStatus(this.saveStatus, "");
    if (!this.operation && this.optionsReady) {
      showStatus(this.status, this.matchesReport() ? "" : updatePrompt);
    }
    this.updateControls();
  }

  /** 読み込み開始と条件変更の時点で、古い結果のCSV保存を無効にする。 */
  private updateControls(): void {
    const matches = this.matchesReport();
    this.fields.disabled = !this.initialized || this.operation === "options" || this.operation === "csv";
    this.update.disabled = !this.optionsReady || this.operation !== undefined || this.settingsSaving;
    this.retry.disabled = this.operation !== undefined;
    this.save.disabled = !matches || this.operation !== undefined || this.settingsSaving;
    this.stale.hidden = !this.confirmed || matches;
    this.stale.textContent = this.hasCurrentReport()
      ? "入力中の条件はまだ適用されていません。適用済みの条件で表示しています。"
      : "前回の集計結果を表示しています。";
    this.details.update(this.hasCurrentReport() && !this.view.hidden ? this.confirmed : undefined);
  }

  /** 日付とタイムゾーンの各入力欄とエラーの表示先を返す。 */
  private timeFields(): [HTMLInputElement, HTMLParagraphElement][] {
    return [[this.from, this.fromError], [this.through, this.throughError], [this.zone, this.zoneError]];
  }
}

/** 手動記録の追加と確定記録の編集を、設定のタイムゾーンと保存済みのリビジョンで行う。 */

import { isGoogleService, loadCatalog } from "./catalog-model.js";
import { element, showFieldError, showStatus } from "./controls.js";
import type { HistoryRow, LocalTimeOccurrence } from "./history.js";
import { invoke, isRecord } from "./ipc.js";
import { formatInputMinute, isRecordingId, isValidLocalInputMinute, type ManualTarget } from "./recording-model.js";

const startRequired = "開始時刻を日付と時刻で入力してください。";
const endRequired = "終了時刻を日付と時刻で入力してください。";
const startAmbiguous = "開始時刻が時差の切り替えで二通りになります。先に現れる時刻か後に現れる時刻を選択してください。";
const endAmbiguous = "終了時刻が時差の切り替えで二通りになります。先に現れる時刻か後に現れる時刻を選択してください。";
const endAfterStart = "終了時刻は開始時刻より後にしてください。";
const staleRecord = "記録が別の操作で更新されました。履歴を開き直してください。";

/** 開いた編集フォームが参照する記録と非同期処理の状態を保持する。 */
interface EditSession {
  row?: HistoryRow;
  timeZone: string;
  initialStart: string;
  initialEnd: string;
  orderCheck: number;
  endBeforeStart: boolean;
  projectsReady: boolean;
  loadingProjects: boolean;
  saving: boolean;
}

/** 同じ現地時刻が二度現れるときにだけ表示する選択欄。 */
interface OccurrenceField {
  readonly container: HTMLElement;
  readonly select: HTMLSelectElement;
  readonly error: HTMLParagraphElement;
}

/** 日時入力欄に対応する時差の選択欄を取得する。 */
function occurrenceField(endpoint: "start" | "end"): OccurrenceField {
  const stem = `recording-${endpoint}-occurrence`;
  return {
    container: element(`${stem}-field`, HTMLElement),
    select: element(stem, HTMLSelectElement),
    error: element(`${stem}-error`, HTMLParagraphElement),
  };
}

/** 端点が保存済みの現地時刻に戻ったときは、その出現順を選択欄に復元する。 */
function resetOccurrence(field: OccurrenceField, occurrence?: LocalTimeOccurrence | null): void {
  field.container.hidden = !occurrence;
  field.select.value = occurrence ?? "";
  showFieldError(field.select, field.error);
}

/** 保存先で二度現れると分かった時刻の選択を求める。 */
function requireOccurrence(field: OccurrenceField, message: string): void {
  field.container.hidden = false;
  showFieldError(field.select, field.error, message);
}

/** 保存済みの現地時刻を分まで表示し、日付コントロールが扱えない年はテキスト欄にする。 */
function setTime(input: HTMLInputElement, value: string): string {
  const minute = formatInputMinute(value);
  input.type = "datetime-local";
  input.value = minute;
  if (minute && input.value === "") {
    input.type = "text";
    input.value = minute;
  }
  return input.value;
}

/** 入力を保持するモーダルフォームと、確定後に一覧を更新する処理を管理する。 */
export class RecordingEditor {
  private session?: EditSession;
  private readonly dialog = element("recording-dialog", HTMLDialogElement);
  private readonly heading = element("recording-form-heading", HTMLHeadingElement);
  private readonly timeZone = element("recording-form-time-zone", HTMLParagraphElement);
  private readonly form = element("recording-form", HTMLFormElement);
  private readonly fields = element("recording-fields", HTMLFieldSetElement);
  private readonly start = element("recording-started-at", HTMLInputElement);
  private readonly end = element("recording-ended-at", HTMLInputElement);
  private readonly startError = element("recording-start-error", HTMLParagraphElement);
  private readonly endError = element("recording-end-error", HTMLParagraphElement);
  private readonly startOccurrence = occurrenceField("start");
  private readonly endOccurrence = occurrenceField("end");
  private readonly project = element("recording-project", HTMLSelectElement);
  private readonly projectError = element("recording-project-error", HTMLParagraphElement);
  private readonly retryProjects = element("retry-recording-projects", HTMLButtonElement);
  private readonly observedTarget = element("recording-observed-target", HTMLDivElement);
  private readonly observedValue = element("recording-observed-value", HTMLParagraphElement);
  private readonly targetFields = element("recording-target-fields", HTMLDivElement);
  private readonly targetKind = element("recording-target-kind", HTMLSelectElement);
  private readonly pathFields = element("recording-path-fields", HTMLDivElement);
  private readonly path = element("recording-target-path", HTMLInputElement);
  private readonly pathError = element("recording-path-error", HTMLParagraphElement);
  private readonly documentFields = element("recording-document-fields", HTMLDivElement);
  private readonly service = element("recording-target-service", HTMLSelectElement);
  private readonly documentId = element("recording-document-id", HTMLInputElement);
  private readonly documentError = element("recording-document-error", HTMLParagraphElement);
  private readonly status = element("recording-form-status", HTMLParagraphElement);
  private readonly cancel = element("cancel-recording", HTMLButtonElement);
  private readonly saveButton = element("save-recording", HTMLButtonElement);

  /** 入力フォームの操作を登録し、保存中は重複送信やキャンセルを防ぐ。 */
  constructor(private readonly onSaved: (id: string) => void) {
    this.form.addEventListener("submit", (event) => {
      event.preventDefault();
      void this.save();
    });
    this.cancel.addEventListener("click", () => this.dialog.close());
    this.dialog.addEventListener("cancel", (event) => {
      if (this.session?.saving) {
        event.preventDefault();
      }
    });
    this.dialog.addEventListener("close", () => {
      if (!this.dialog.open) {
        this.session = undefined;
      }
    });
    this.retryProjects.addEventListener("click", () => {
      if (this.session) {
        void this.loadProjects(this.session);
      }
    });
    this.targetKind.addEventListener("change", () => this.showTargetFields());
    this.start.addEventListener("input", () => {
      const session = this.session;
      resetOccurrence(this.startOccurrence, session?.initialStart === this.start.value ? session.row?.start_occurrence : null);
      if (session && !session.row && this.end.value === "" && !this.end.validity.badInput
        && isValidLocalInputMinute(this.start.value)) {
        this.end.value = this.start.value;
        resetOccurrence(this.endOccurrence);
        showFieldError(this.end, this.endError);
      }
    });
    this.end.addEventListener("input", () => {
      const session = this.session;
      resetOccurrence(this.endOccurrence, session?.initialEnd === this.end.value ? session.row?.end_occurrence : null);
    });
    for (const [input, error] of this.errors()) {
      input.addEventListener("input", () => showFieldError(input, error));
    }
    for (const input of [this.start, this.end, this.startOccurrence.select, this.endOccurrence.select]) {
      input.addEventListener("input", () => void this.checkManualOrder());
    }
  }

  /** 新規または既存の値を開き、最新の案件の選択肢を取得する。 */
  open(row: HistoryRow | undefined, timeZone: string): void {
    if (this.dialog.open) {
      return;
    }
    this.heading.textContent = row ? "記録を編集" : "手動記録を追加";
    this.timeZone.textContent = `入力する時刻のタイムゾーン ${timeZone}`;
    resetOccurrence(this.startOccurrence, row?.start_occurrence);
    resetOccurrence(this.endOccurrence, row?.end_occurrence);
    const session: EditSession = {
      row,
      timeZone,
      initialStart: setTime(this.start, row?.started_at_input ?? ""),
      initialEnd: setTime(this.end, row?.ended_at_input ?? ""),
      orderCheck: 0, endBeforeStart: false,
      projectsReady: false, loadingProjects: false, saving: false,
    };
    this.session = session;
    const target = row?.manual_target;
    const auto = row?.origin === "auto";
    this.observedTarget.hidden = !auto;
    this.observedValue.textContent = row?.target ?? "対象不明";
    this.targetFields.hidden = auto;
    this.targetKind.value = target?.kind ?? "";
    this.path.value = target && target.kind !== "google_document" ? target.path : "";
    this.documentId.value = target?.kind === "google_document" ? target.document_id : "";
    this.service.value = target?.kind === "google_document" ? target.service : "docs";
    this.project.replaceChildren(new Option("未分類", ""));
    this.showTargetFields();
    for (const [input, error] of this.errors()) {
      showFieldError(input, error);
    }
    this.updateControls(session);
    this.dialog.showModal();
    void this.loadProjects(session);
  }

  /** 元の案件を選び、読み込みに失敗した場合もほかの入力は保持する。 */
  private async loadProjects(session: EditSession): Promise<void> {
    if (session.loadingProjects || session.saving) {
      return;
    }
    session.loadingProjects = true;
    this.retryProjects.hidden = true;
    this.updateControls(session);
    showStatus(this.status, "プロジェクトを読み込んでいます。");
    try {
      const { projects } = await loadCatalog();
      if (this.session !== session || !this.dialog.open) {
        return;
      }
      const selected = session.row?.project_id ?? "";
      this.project.replaceChildren(new Option("未分類", ""),
        ...projects.map(({ id, name }) => new Option(name, String(id))));
      if (selected && !projects.some(({ id }) => String(id) === selected)) {
        this.project.add(new Option(session.row?.project_name ?? `プロジェクト ${selected}`, selected));
      }
      this.project.value = selected;
      session.projectsReady = true;
      showStatus(this.status, "");
    } catch {
      if (this.session === session && this.dialog.open) {
        showStatus(this.status, "プロジェクトを読み込めませんでした。再読み込みしてください。", true);
        this.retryProjects.hidden = false;
      }
    } finally {
      session.loadingProjects = false;
      if (this.session === session && this.dialog.open) {
        this.updateControls(session);
      }
    }
  }

  /** 手動対象の種類に応じてパスまたは文書の入力を表示する。 */
  private showTargetFields(): void {
    const kind = this.targetKind.value;
    this.pathFields.hidden = kind !== "vscode_file" && kind !== "terminal_folder";
    this.documentFields.hidden = kind !== "google_document";
    showFieldError(this.path, this.pathError);
    showFieldError(this.documentId, this.documentError);
  }

  /** 対象を選んだときだけ識別子を確認し、手入力の文字列はそのまま使う。 */
  private readTarget(): ManualTarget | null | undefined {
    const kind = this.targetKind.value;
    if (kind === "") {
      return null;
    }
    if (kind === "google_document" && isGoogleService(this.service.value)) {
      if (this.documentId.value.trim() === "") {
        showFieldError(this.documentId, this.documentError, "文書 ID を入力してください。");
        return undefined;
      }
      return { kind, service: this.service.value, document_id: this.documentId.value };
    }
    if (kind === "vscode_file" || kind === "terminal_folder") {
      if (this.path.value === "") {
        showFieldError(this.path, this.pathError, "絶対パスを入力してください。");
        return undefined;
      }
      return { kind, path: this.path.value };
    }
    showStatus(this.status, "対象の種類またはサービスを選択してください。", true);
    return undefined;
  }

  /** 新規追加では終了が実時刻で開始より前と分かった時点で保存を止める。 */
  private async checkManualOrder(): Promise<void> {
    const session = this.session;
    if (!session || session.row || session.saving) {
      return;
    }
    const check = ++session.orderCheck;
    if (session.endBeforeStart) {
      session.endBeforeStart = false;
      showFieldError(this.end, this.endError);
      this.updateControls(session);
    }
    const startedAt = this.start.value;
    const endedAt = this.end.value;
    if (!isValidLocalInputMinute(startedAt) || !isValidLocalInputMinute(endedAt)) {
      return;
    }
    const earlier = await invoke("check_manual_recording_order", {
      input: {
        time_zone: session.timeZone, started_at: startedAt, ended_at: endedAt,
        start_occurrence: this.startOccurrence.select.value || null,
        end_occurrence: this.endOccurrence.select.value || null,
      },
    }).catch(() => null);
    if (earlier !== true || this.session !== session || session.orderCheck !== check
      || session.saving || !this.dialog.open) {
      return;
    }
    session.endBeforeStart = true;
    showFieldError(this.end, this.endError, endAfterStart, false);
    this.updateControls(session);
  }

  /** 入力を検査し、保存が確定した場合だけダイアログを閉じる。 */
  private async save(): Promise<void> {
    const session = this.session;
    if (!session?.projectsReady || session.saving || session.endBeforeStart || !this.dialog.open) {
      return;
    }
    const { row } = session;
    const startedAt = this.start.value;
    const endedAt = this.end.value;
    for (const [input, error] of this.errors()) {
      showFieldError(input, error);
    }
    showStatus(this.status, "");
    if (!isValidLocalInputMinute(startedAt)) {
      showFieldError(this.start, this.startError, startRequired);
      return;
    }
    if (!isValidLocalInputMinute(endedAt)) {
      showFieldError(this.end, this.endError, endRequired);
      return;
    }
    // 表示した分に変更がなければ、保存済みの秒とミリ秒を引き継ぐ。
    const start = !row || startedAt !== session.initialStart ? startedAt : null;
    const end = !row || endedAt !== session.initialEnd ? endedAt : null;
    const startOccurrence = this.startOccurrence.container.hidden ? null : this.startOccurrence.select.value;
    const endOccurrence = this.endOccurrence.container.hidden ? null : this.endOccurrence.select.value;
    if (startOccurrence === "") {
      requireOccurrence(this.startOccurrence, startAmbiguous);
      return;
    }
    if (endOccurrence === "") {
      requireOccurrence(this.endOccurrence, endAmbiguous);
      return;
    }
    const target = row?.origin === "auto" ? null : this.readTarget();
    if (target === undefined) {
      return;
    }
    const fields = {
      time_zone: session.timeZone, project_id: this.project.value || null,
      ...(startOccurrence && (start !== null || startOccurrence !== row?.start_occurrence) ? { start_occurrence: startOccurrence } : {}),
      ...(endOccurrence && (end !== null || endOccurrence !== row?.end_occurrence) ? { end_occurrence: endOccurrence } : {}),
    };
    const input = row ? {
      ...fields, kind: "edit", id: row.id, expected_revision: row.revision,
      started_at: start, ended_at: end,
      target: row.origin === "auto" ? { kind: "keep" } : { kind: "replace", target },
    } : { ...fields, kind: "create_manual", started_at: startedAt, ended_at: endedAt, target };
    session.saving = true;
    this.updateControls(session);
    showStatus(this.status, "記録を保存しています。");
    try {
      const saved = await invoke("save_recording", { input });
      if (!isRecord(saved) || !isRecordingId(saved.id) || (row && saved.id !== row.id)) {
        throw new Error("記録の保存結果を確認できませんでした。");
      }
      this.dialog.close();
      this.onSaved(saved.id);
    } catch (error) {
      session.saving = false;
      this.updateControls(session);
      this.showSaveError(error);
    }
  }

  /** 判定済みのエラーだけを対応項目に結び付け、未知の応答を画面に出さない。 */
  private showSaveError(error: unknown): void {
    showStatus(this.status, "");
    switch (error) {
      case startAmbiguous:
        requireOccurrence(this.startOccurrence, error);
        break;
      case endAmbiguous:
        requireOccurrence(this.endOccurrence, error);
        break;
      case startRequired:
      case "開始時刻が時差の切り替えで存在しません。別の時刻を入力してください。":
        showFieldError(this.start, this.startError, error);
        break;
      case endRequired:
      case "終了時刻が時差の切り替えで存在しません。別の時刻を入力してください。":
      case endAfterStart:
      case "終了は開始より後の時刻にしてください。":
      case "自動記録は1秒以上の区間にしてください。":
        showFieldError(this.end, this.endError, error);
        break;
      case "プロジェクトIDが正しくありません。":
      case "指定したプロジェクトが見つかりません。":
        showFieldError(this.project, this.projectError, error);
        break;
      case "対象のローカル絶対パスまたはGoogle文書IDを確認してください。":
        if (this.targetKind.value === "google_document") {
          showFieldError(this.documentId, this.documentError, "Google文書のIDを確認してください。");
        } else {
          showFieldError(this.path, this.pathError, "絶対パスを確認してください。");
        }
        break;
      case staleRecord:
      case "指定した記録が見つかりません。":
      case "削除済みの記録は、復元してから操作してください。":
        showStatus(this.status, `${error} フォームを閉じて、一覧の「更新」で最新の記録を確認してください。`, true);
        break;
      case "表示に使うタイムゾーンが変更されました。フォームを開き直してください。":
        showStatus(this.status, error, true);
        break;
      default:
        showStatus(this.status, "記録を保存できませんでした。入力を確認して再試行してください。", true);
    }
  }

  /** 案件確認前と保存中のフォーム操作を制御する。 */
  private updateControls(session: EditSession): void {
    this.form.setAttribute("aria-busy", String(session.saving));
    this.fields.disabled = session.saving;
    this.project.disabled = !session.projectsReady;
    this.cancel.disabled = session.saving;
    this.saveButton.disabled = !session.projectsReady || session.saving || session.endBeforeStart;
  }

  /** 項目と、項目に対応する入力エラーの表示先を返す。 */
  private errors(): [HTMLInputElement | HTMLSelectElement, HTMLElement][] {
    return [[this.start, this.startError], [this.end, this.endError],
      [this.startOccurrence.select, this.startOccurrence.error], [this.endOccurrence.select, this.endOccurrence.error],
      [this.project, this.projectError],
      [this.path, this.pathError], [this.documentId, this.documentError]];
  }
}

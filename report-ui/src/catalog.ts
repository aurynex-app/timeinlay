/** 案件と対象ルールのフォームを管理し、保存が確認された一覧を表示する。 */

import {
  isGoogleService, isProject, isProjectStatus, isTargetKind, isTargetRule, loadCatalog,
  projectStatusLabel, serviceLabels, targetKindLabels,
  type Catalog, type Project, type Target, type TargetRule,
} from "./catalog-model.js";
import { element, showFieldError, showStatus } from "./controls.js";
import { invoke } from "./ipc.js";

const missingProjectName = "プロジェクト名を入力してください。";
const invalidTargetPath = "対象のローカル絶対パスを入力してください。";
const vscodePathIsFolder = "入力したパスはフォルダーです。「VS Code のフォルダー」を選んでください。";
const vscodePathIsFile = "入力したパスはファイルです。「VS Code のファイル」を選んでください。";
const invalidDocumentId = "Google文書のIDが正しくありません。";

/** 保存済みの対象と、Rustで比較に使う同順位の照合値。 */
type DisplayRule = TargetRule & Readonly<{ same_rank_key: string }>;

/** プロジェクト・計測対象画面で表示する、同順位の照合値を含む保存済み一覧。 */
type DisplayCatalog = Omit<Catalog, "rules"> & Readonly<{ rules: readonly DisplayRule[] }>;

/** 既存のルール項目と、行の照合に必要なIPCの追加項目を検査する。 */
function isDisplayRule(value: unknown): value is DisplayRule {
  return isTargetRule(value) && "same_rank_key" in value
    && typeof value.same_rank_key === "string" && value.same_rank_key !== "";
}

/** 保存結果のIDで置き換え、新しい項目だけを一覧の末尾に加える。 */
function upsert<T extends { id: number }>(items: readonly T[], saved: T): readonly T[] {
  return items.some((item) => item.id === saved.id)
    ? items.map((item) => item.id === saved.id ? saved : item)
    : [...items, saved];
}

/** 対象の識別子を、保存されているパスまたは文書IDから直接表示する。 */
function targetValue(target: Target): string {
  return target.kind === "google_document" ? target.document_id : target.path;
}

/** 対象一覧に、種類またはGoogleサービスの表示名を返す。 */
function targetLabel(target: Target): string {
  return target.kind === "google_document" ? serviceLabels[target.service] : targetKindLabels[target.kind];
}

/** 保存済み一覧、編集中の選択、フォームの送信状態を保持する。 */
export class CatalogView {
  private catalog?: DisplayCatalog;
  private projectId?: number;
  private targetId?: number;
  private removal?: TargetRule;
  private loading = false;
  private busy = false;

  private readonly content = element("catalog-content", HTMLDivElement);
  private readonly loadPanel = element("catalog-load", HTMLDivElement);
  private readonly loadStatus = element("catalog-status", HTMLParagraphElement);
  private readonly retry = element("retry-catalog", HTMLButtonElement);
  private readonly projects = {
    list: element("catalog-projects", HTMLUListElement),
    empty: element("no-projects", HTMLParagraphElement),
    add: element("new-project", HTMLButtonElement),
    form: element("project-form", HTMLFormElement),
    fields: element("project-fields", HTMLFieldSetElement),
    heading: element("project-form-heading", HTMLHeadingElement),
    name: element("project-name", HTMLInputElement),
    nameError: element("project-name-error", HTMLParagraphElement),
    state: element("project-state", HTMLSelectElement),
    tracking: element("project-tracking", HTMLInputElement),
    status: element("project-status", HTMLParagraphElement),
  };
  private readonly targets = {
    panel: element("target-panel", HTMLElement),
    list: element("catalog-targets", HTMLUListElement),
    empty: element("no-targets", HTMLParagraphElement),
    add: element("new-target", HTMLButtonElement),
    form: element("target-form", HTMLFormElement),
    fields: element("target-fields", HTMLFieldSetElement),
    heading: element("target-form-heading", HTMLHeadingElement),
    kind: element("target-kind", HTMLSelectElement),
    kindHint: element("target-kind-hint", HTMLParagraphElement),
    kindError: element("target-kind-error", HTMLParagraphElement),
    pathFields: element("target-path-fields", HTMLDivElement),
    pathLabel: element("target-path-label", HTMLLabelElement),
    path: element("target-path", HTMLInputElement),
    pathError: element("target-path-error", HTMLParagraphElement),
    documentFields: element("target-document-fields", HTMLDivElement),
    service: element("target-service", HTMLSelectElement),
    document: element("target-document", HTMLInputElement),
    documentError: element("target-document-error", HTMLParagraphElement),
    cancel: element("cancel-target", HTMLButtonElement),
    formStatus: element("target-form-status", HTMLParagraphElement),
    status: element("target-status", HTMLParagraphElement),
  };
  private readonly confirmation = {
    dialog: element("remove-target-dialog", HTMLDialogElement),
    value: element("remove-target-value", HTMLParagraphElement),
    cancel: element("cancel-remove-target", HTMLButtonElement),
    remove: element("confirm-remove-target", HTMLButtonElement),
  };

  /** 既存の画面要素に、フォーム、選択、削除確認の操作を登録する。 */
  constructor() {
    this.retry.addEventListener("click", () => void this.load());
    this.projects.add.addEventListener("click", () => {
      if (this.projectId !== undefined) {
        this.selectProject();
      }
      this.projects.name.focus();
    });
    this.projects.form.addEventListener("submit", (event) => {
      event.preventDefault();
      void this.saveProject();
    });
    this.projects.name.addEventListener("input", () => showFieldError(this.projects.name, this.projects.nameError));
    this.targets.add.addEventListener("click", () => this.editTarget());
    this.targets.cancel.addEventListener("click", () => this.closeTargetForm());
    this.targets.kind.addEventListener("change", () => this.renderTargetFields());
    this.targets.path.addEventListener("input", () => {
      showFieldError(this.targets.kind, this.targets.kindError);
      showFieldError(this.targets.path, this.targets.pathError);
    });
    this.targets.document.addEventListener("input", () =>
      showFieldError(this.targets.document, this.targets.documentError));
    this.targets.form.addEventListener("submit", (event) => {
      event.preventDefault();
      void this.saveTarget();
    });
    this.confirmation.cancel.addEventListener("click", () => this.confirmation.dialog.close());
    this.confirmation.remove.addEventListener("click", () => void this.removeTarget());
    this.confirmation.dialog.addEventListener("close", () => {
      if (!this.confirmation.dialog.open) {
        this.removal = undefined;
      }
    });
  }

  /** プロジェクト・計測対象画面を初めて開いたときに保存済みの一覧を取得する。 */
  async load(): Promise<void> {
    if (this.catalog || this.loading) {
      return;
    }
    this.loading = true;
    this.retry.hidden = true;
    showStatus(this.loadStatus, "プロジェクトと計測対象を読み込んでいます。");
    try {
      const result = await loadCatalog();
      if (!result.rules.every(isDisplayRule)) {
        throw new Error("計測対象の照合情報を確認できませんでした。");
      }
      this.catalog = { projects: result.projects, rules: result.rules };
      this.selectProject(result.projects[0]);
      this.loadPanel.hidden = true;
      this.content.hidden = false;
    } catch {
      showStatus(this.loadStatus, "プロジェクトと計測対象を読み込めませんでした。", true);
      this.retry.hidden = false;
    } finally {
      this.loading = false;
    }
  }

  /** 案件の切り替え時に、その案件の保存済みの設定と対象を表示する。 */
  private selectProject(project?: Project): void {
    this.projectId = project?.id;
    this.fillProject(project);
    showStatus(this.projects.status, "");
    showStatus(this.targets.status, "");
    this.closeTargetForm(false);
    this.renderProjects();
    this.renderTargets();
  }

  /** 案件の確認済みの値を表示し、新規案件には進行中と計測オンを選ぶ。 */
  private fillProject(project?: Project): void {
    this.projects.name.value = project?.name ?? "";
    this.projects.state.value = project?.status ?? "ongoing";
    this.projects.tracking.checked = project?.tracking_enabled ?? true;
    this.projects.heading.textContent = project ? "プロジェクトの設定" : "プロジェクトを作成";
    showFieldError(this.projects.name, this.projects.nameError);
  }

  /** 名前、進行状態、自動計測の設定を含む案件一覧を描画する。 */
  private renderProjects(): void {
    const projects = this.catalog?.projects ?? [];
    this.projects.empty.hidden = projects.length !== 0;
    this.projects.list.replaceChildren();
    for (const project of projects) {
      const row = document.createElement("li");
      const button = document.createElement("button");
      button.type = "button";
      button.className = "project-choice";
      if (project.id === this.projectId) {
        button.setAttribute("aria-current", "true");
      }
      const name = document.createElement("span");
      name.className = "project-choice-name";
      name.textContent = project.name;
      const state = document.createElement("span");
      state.className = "subtle";
      const tracking = project.tracking_enabled ? "自動計測オン" : "自動計測オフ";
      state.textContent = `${projectStatusLabel(project.status)} · ${tracking}`;
      button.append(name, state);
      button.addEventListener("click", () => {
        if (project.id !== this.projectId) {
          this.selectProject(project);
        }
        this.projects.name.focus();
      });
      row.append(button);
      this.projects.list.append(row);
    }
  }

  /** 入力を変更せずに保持し、IPCで確認できた案件だけを一覧に反映する。 */
  private async saveProject(): Promise<void> {
    const catalog = this.catalog;
    const id = this.projectId;
    if (!catalog || this.busy) {
      return;
    }
    const name = this.projects.name.value;
    const status = this.projects.state.value;
    if (name.trim() === "") {
      showFieldError(this.projects.name, this.projects.nameError, missingProjectName);
      return;
    }
    if (!isProjectStatus(status)) {
      showStatus(this.projects.status, "プロジェクトの状態を選択してください。", true);
      this.projects.state.focus();
      return;
    }
    const input = { ...(id === undefined ? {} : { id }), name, status, tracking_enabled: this.projects.tracking.checked };
    const saved = await this.write(
      this.projects.status, "プロジェクトを保存しています。", "プロジェクトを保存できませんでした。もう一度お試しください。",
      async () => {
        const result = await invoke("save_project", { input });
        if (!isProject(result) || (id !== undefined && result.id !== id)) {
          throw new Error("プロジェクトの保存結果を確認できませんでした。");
        }
        this.catalog = { ...catalog, projects: upsert(catalog.projects, result) };
        this.projectId = result.id;
        this.fillProject(result);
        this.renderProjects();
        this.renderTargets();
        showStatus(this.projects.status, "プロジェクトを保存しました。");
      },
      (error) => {
        if (error !== missingProjectName) {
          return false;
        }
        showFieldError(this.projects.name, this.projects.nameError, missingProjectName);
        return true;
      },
    );
    if (saved) {
      this.projects.name.focus();
    }
  }

  /** 選択した案件の保存済みの対象と、各対象の操作を表示する。 */
  private renderTargets(): void {
    this.targets.panel.hidden = this.projectId === undefined;
    const allRules = this.catalog?.rules ?? [];
    const rules = allRules.filter((rule) => rule.project_id === this.projectId);
    const otherProjectKeys = new Set(
      allRules.filter((rule) => rule.project_id !== this.projectId).map((rule) => rule.same_rank_key),
    );
    this.targets.empty.hidden = rules.length !== 0;
    this.targets.list.replaceChildren();
    for (const rule of rules) {
      const row = document.createElement("li");
      row.className = "target-row";
      const details = document.createElement("div");
      const kind = document.createElement("p");
      kind.className = "subtle";
      kind.textContent = targetLabel(rule.target);
      const value = document.createElement("p");
      value.className = "target-value";
      value.textContent = targetValue(rule.target);
      details.append(kind, value);
      const actions = document.createElement("div");
      actions.className = "row-actions";
      const edit = document.createElement("button");
      edit.type = "button";
      edit.className = "secondary";
      edit.textContent = "編集";
      edit.setAttribute("aria-label", `「${value.textContent}」を編集`);
      edit.addEventListener("click", () => this.editTarget(rule));
      const remove = document.createElement("button");
      remove.type = "button";
      remove.className = "secondary";
      remove.textContent = "削除";
      remove.setAttribute("aria-label", `「${value.textContent}」を削除`);
      remove.addEventListener("click", () => {
        this.removal = rule;
        this.confirmation.value.textContent = targetValue(rule.target);
        this.confirmation.dialog.showModal();
      });
      if (otherProjectKeys.has(rule.same_rank_key)) {
        const hint = document.createElement("p");
        hint.className = "subtle";
        hint.id = `target-conflict-${rule.id}`;
        hint.textContent = "同じ対象が別のプロジェクトにも登録されています。「編集」または「削除」で見直せます。";
        details.append(hint);
        edit.setAttribute("aria-describedby", hint.id);
        remove.setAttribute("aria-describedby", hint.id);
      }
      actions.append(edit, remove);
      row.append(details, actions);
      this.targets.list.append(row);
    }
  }

  /** 追加または編集のフォームを開き、別の対象を選んだ場合だけ入力を初期化する。 */
  private editTarget(rule?: TargetRule): void {
    if (this.targets.form.hidden || this.targetId !== rule?.id) {
      const target = rule?.target;
      this.targetId = rule?.id;
      this.targets.heading.textContent = rule ? "計測対象を編集" : "計測対象を追加";
      this.targets.kind.value = target?.kind ?? "vscode_file";
      this.targets.path.value = target && target.kind !== "google_document" ? target.path : "";
      this.targets.service.value = target?.kind === "google_document" ? target.service : "docs";
      this.targets.document.value = target?.kind === "google_document" ? target.document_id : "";
      showStatus(this.targets.formStatus, "");
      this.renderTargetFields();
    }
    showStatus(this.targets.status, "");
    this.targets.form.hidden = false;
    this.targets.kind.focus();
  }

  /** 対象の種類に合わせて入力欄を切り替え、VS Codeでは計測する範囲を案内する。 */
  private renderTargetFields(): void {
    const kind = this.targets.kind.value;
    const google = kind === "google_document";
    this.targets.kindHint.hidden = kind !== "vscode_file" && kind !== "vscode_folder";
    this.targets.kindHint.textContent = kind === "vscode_file"
      ? "指定した1ファイルだけを計測します。まとめて計測するには「VS Code のフォルダー」を選びます。"
      : "このフォルダーとサブフォルダーにあるファイルを計測します。";
    this.targets.pathLabel.textContent = kind === "vscode_file" ? "ファイルの絶対パス" : "フォルダーの絶対パス";
    this.targets.pathFields.hidden = google;
    this.targets.path.required = !google;
    this.targets.documentFields.hidden = !google;
    this.targets.document.required = google;
    showFieldError(this.targets.kind, this.targets.kindError);
    showFieldError(this.targets.path, this.targets.pathError);
    showFieldError(this.targets.document, this.targets.documentError);
  }

  /** 編集フォームを閉じ、利用者が操作を続ける場合は追加ボタンへ戻す。 */
  private closeTargetForm(restoreFocus = true): void {
    this.targetId = undefined;
    this.targets.form.hidden = true;
    if (restoreFocus) {
      this.targets.add.focus();
    }
  }

  /** 画面の入力を検査して、選んだ種類に必要な値だけを取り出す。 */
  private targetInput(): Target | undefined {
    const { kind, path, pathError, document, documentError, service, formStatus } = this.targets;
    if (!isTargetKind(kind.value)) {
      showStatus(formStatus, "対象の種類を選択してください。", true);
      kind.focus();
      return undefined;
    }
    if (kind.value !== "google_document") {
      if (path.value === "") {
        showFieldError(path, pathError, "絶対パスを入力してください。");
        return undefined;
      }
      return { kind: kind.value, path: path.value };
    }
    if (!isGoogleService(service.value)) {
      showStatus(formStatus, "Google文書のサービスを選択してください。", true);
      service.focus();
      return undefined;
    }
    if (document.value.trim() === "") {
      showFieldError(document, documentError, "文書 ID を入力してください。");
      return undefined;
    }
    return { kind: kind.value, service: service.value, document_id: document.value };
  }

  /** 保存を依頼し、確定した対象ルールだけを案件の一覧へ反映する。 */
  private async saveTarget(): Promise<void> {
    const catalog = this.catalog;
    const projectId = this.projectId;
    const id = this.targetId;
    if (!catalog || projectId === undefined || this.busy) {
      return;
    }
    const target = this.targetInput();
    if (!target) {
      return;
    }
    const input = { ...(id === undefined ? {} : { id }), project_id: projectId, target };
    const saved = await this.write(
      this.targets.formStatus, "計測対象を保存しています。",
      "計測対象を保存できませんでした。入力内容を確認して再試行してください。",
      async () => {
        const result = await invoke("save_target_rule", { input });
        if (!isDisplayRule(result) || result.project_id !== projectId || (id !== undefined && result.id !== id)) {
          throw new Error("計測対象の保存結果を確認できませんでした。");
        }
        this.catalog = { ...catalog, rules: upsert(catalog.rules, result) };
        this.renderTargets();
        showStatus(this.targets.status, "計測対象を保存しました。");
      },
      (error) => {
        const { kind, kindError, path, pathError, document, documentError } = this.targets;
        if ((target.kind === "vscode_file" && error === vscodePathIsFolder)
          || (target.kind === "vscode_folder" && error === vscodePathIsFile)) {
          showFieldError(kind, kindError, error);
          return true;
        }
        if (target.kind !== "google_document" && error === invalidTargetPath) {
          showFieldError(path, pathError, invalidTargetPath);
          return true;
        }
        if (target.kind === "google_document" && error === invalidDocumentId) {
          showFieldError(document, documentError, invalidDocumentId);
          return true;
        }
        return false;
      },
    );
    if (saved) {
      this.closeTargetForm();
    }
  }

  /** 確認された削除を依頼し、IPCが完了した場合にだけ一覧から取り除く。 */
  private async removeTarget(): Promise<void> {
    const catalog = this.catalog;
    const rule = this.removal;
    if (!catalog || !rule || this.busy || rule.project_id !== this.projectId) {
      return;
    }
    this.confirmation.dialog.close();
    const removed = await this.write(
      this.targets.status, "計測対象を削除しています。",
      "計測対象を削除できませんでした。もう一度お試しください。",
      async () => {
        await invoke("remove_target_rule", { id: rule.id });
        this.catalog = { ...catalog, rules: catalog.rules.filter(({ id }) => id !== rule.id) };
        this.renderTargets();
        showStatus(this.targets.status, "計測対象を削除しました。");
      },
    );
    if (removed && this.targetId === rule.id) {
      this.closeTargetForm(false);
    }
    this.targets.add.focus();
  }

  /** 同時更新を防ぎ、エラー時もフォームを開いたまま再操作できるようにする。 */
  private async write(
    status: HTMLElement,
    progress: string,
    failure: string,
    action: () => Promise<void>,
    showInputError?: (error: unknown) => boolean,
  ): Promise<boolean> {
    this.setBusy(true);
    showStatus(status, progress);
    let error: unknown;
    try {
      await action();
      return true;
    } catch (cause) {
      error = cause;
    } finally {
      this.setBusy(false);
    }
    if (showInputError?.(error)) {
      showStatus(status, "");
    } else {
      showStatus(status, failure, true);
    }
    return false;
  }

  /** 保存中のフォーム操作と案件・対象の切り替えを一時停止する。 */
  private setBusy(busy: boolean): void {
    this.busy = busy;
    this.projects.fields.disabled = busy;
    this.projects.add.disabled = busy;
    this.targets.fields.disabled = busy;
    this.targets.add.disabled = busy;
    this.content.querySelectorAll<HTMLButtonElement>(".catalog-list button").forEach((button) => {
      button.disabled = busy;
    });
  }
}

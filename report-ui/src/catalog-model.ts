/** 案件と計測対象のIPC形式を検査し、種類と状態の表示名を定義する。 */

import { invoke, isRecord } from "./ipc.js";

const projectStatusLabels = { ongoing: "進行中", finished: "終了" } as const;

/** 案件の進行状態。自動計測の設定は別の項目として保持する。 */
export type ProjectStatus = keyof typeof projectStatusLabels;

/** 保存済みの案件と、独立した進行状態および自動計測の設定。 */
export type Project = Readonly<{
  id: number;
  name: string;
  status: ProjectStatus;
  tracking_enabled: boolean;
}>;

export const targetKindLabels = {
  vscode_file: "VS Code のファイル",
  vscode_folder: "VS Code のフォルダー",
  terminal_folder: "ターミナルの作業フォルダー",
  google_document: "Chrome の Google 文書",
} as const;

export const serviceLabels = {
  docs: "Google ドキュメント",
  sheets: "Google スプレッドシート",
  slides: "Google スライド",
} as const;

/** 計測元と一致方法を表す登録対象の種類。 */
export type TargetKind = keyof typeof targetKindLabels;

/** Chromeで扱うGoogle文書のサービスを表す。 */
export type GoogleService = keyof typeof serviceLabels;

/** ローカルのパス、またはサービスと文書IDで照合する対象。 */
export type Target =
  | Readonly<{ kind: Exclude<TargetKind, "google_document">; path: string }>
  | Readonly<{ kind: "google_document"; service: GoogleService; document_id: string }>;

/** 一つの対象を割り当てる保存済みの案件ルール。 */
export type TargetRule = Readonly<{ id: number; project_id: number; target: Target }>;

/** IPCが一度に返す保存済みの案件および対象ルールの一覧。 */
export type Catalog = Readonly<{ projects: readonly Project[]; rules: readonly TargetRule[] }>;

/** 利用者に表示する案件の進行状態を返す。 */
export function projectStatusLabel(status: ProjectStatus): string {
  return projectStatusLabels[status];
}

/** 進行状態が画面と保存で扱う値かを検査する。 */
export function isProjectStatus(value: unknown): value is ProjectStatus {
  return typeof value === "string" && Object.hasOwn(projectStatusLabels, value);
}

/** 選択された計測対象の種類を検査する。 */
export function isTargetKind(value: unknown): value is TargetKind {
  return typeof value === "string" && Object.hasOwn(targetKindLabels, value);
}

/** 選択されたGoogleサービスを検査する。 */
export function isGoogleService(value: unknown): value is GoogleService {
  return typeof value === "string" && Object.hasOwn(serviceLabels, value);
}

/** IPCで桁落ちのない正の整数IDだけを受け取る。 */
function isId(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0;
}

/** 保存された案件の応答を描画前に検査する。 */
export function isProject(value: unknown): value is Project {
  return isRecord(value) && isId(value.id) && typeof value.name === "string"
    && isProjectStatus(value.status) && typeof value.tracking_enabled === "boolean";
}

/** 対象の種類に応じて、パスまたはサービスと文書IDの形を検査する。 */
export function isTarget(value: unknown): value is Target {
  if (!isRecord(value) || !isTargetKind(value.kind)) {
    return false;
  }
  return value.kind === "google_document"
    ? isGoogleService(value.service) && typeof value.document_id === "string"
    : typeof value.path === "string";
}

/** 保存された対象ルールの応答を描画前に検査する。 */
export function isTargetRule(value: unknown): value is TargetRule {
  return isRecord(value) && isId(value.id) && isId(value.project_id) && isTarget(value.target);
}

/** 値の形と、各ルールの所属案件を確認してから一覧を採用する。 */
export function isCatalog(value: unknown): value is Catalog {
  if (!isRecord(value) || !Array.isArray(value.projects) || !Array.isArray(value.rules)
    || !value.projects.every(isProject) || !value.rules.every(isTargetRule)) {
    return false;
  }
  const projectIds = new Set(value.projects.map((project: Project) => project.id));
  return value.rules.every((rule: TargetRule) => projectIds.has(rule.project_id));
}

/** 保存された案件と計測対象の一覧を検査したうえで返す。 */
export async function loadCatalog(): Promise<Catalog> {
  const value = await invoke("get_catalog");
  if (!isCatalog(value)) {
    throw new Error("保存済みの一覧を確認できませんでした。");
  }
  return value;
}

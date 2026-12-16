/** 保存済み記録の識別子と、設定したタイムゾーンで表す時刻の形式を検査する。 */

import { isTarget, type Target } from "./catalog-model.js";
import { isRecord } from "./ipc.js";

export const originLabels = { auto: "自動", manual: "手動" } as const;
export const sourceLabels = { vscode: "VS Code", chrome: "Chrome", terminal: "ターミナル", manual: "手動入力" } as const;
export const reasonLabels = {
  conflicting_rules: "対象ルールの競合",
  unconfirmed_directory: "作業フォルダーの確認不能",
  manually_unassigned: "プロジェクトを指定していない",
} as const;
export const revisionLabels = { create: "追加", edit: "編集", delete: "削除", restore: "復元" } as const;

/** 編集後も保持する記録の由来。 */
export type RecordingOrigin = keyof typeof originLabels;

/** 記録に紐づく計測元と未分類理由のコード。 */
export type RecordingSource = keyof typeof sourceLabels;

/** 確定済み記録が未分類になった理由。 */
export type UnassignedReason = keyof typeof reasonLabels;

/** 手動記録で指定できる個別の対象。 */
export type ManualTarget = Target & { kind: "vscode_file" | "terminal_folder" | "google_document" };

/** 変更履歴に保存された、一時点の記録の値。 */
export interface RecordingSnapshot {
  readonly started_at: string;
  readonly ended_at: string;
  readonly project_id: string | null;
  readonly target: string | null;
  readonly origin: RecordingOrigin;
  readonly source: RecordingSource;
  readonly unassigned_reason: UnassignedReason | null;
  readonly deleted_at: string | null;
}

/** 記録の変更時刻と、編集または作成の前後の値。 */
export interface RecordingRevision {
  readonly kind: keyof typeof revisionLabels;
  readonly changed_at: string;
  readonly before: RecordingSnapshot | null;
  readonly after: RecordingSnapshot;
}

/** 正のSQLite識別子の表記を保ったまま検査する。 */
export function isRecordingId(value: unknown): value is string {
  return typeof value === "string" && /^[1-9]\d{0,18}$/.test(value);
}

/** 初回の0と、記録の更新で増えるリビジョンを検査する。 */
export function isRevision(value: unknown): value is string {
  return value === "0" || isRecordingId(value);
}

/** 記録の由来の表示名が用意されていることを確認する。 */
export function isOrigin(value: unknown): value is RecordingOrigin {
  return typeof value === "string" && Object.hasOwn(originLabels, value);
}

/** 記録の計測元の表示名が用意されていることを確認する。 */
export function isSource(value: unknown): value is RecordingSource {
  return typeof value === "string" && Object.hasOwn(sourceLabels, value);
}

/** 未分類の理由または理由のない状態を検査する。 */
export function isUnassignedReason(value: unknown): value is UnassignedReason | null {
  return value === null || (typeof value === "string" && Object.hasOwn(reasonLabels, value));
}

/** 登録ルールと共通の表現から、手動記録に使う対象だけを確認する。 */
export function isManualTarget(value: unknown): value is ManualTarget {
  return isTarget(value) && value.kind !== "vscode_folder";
}

/** 記録一覧と変更履歴が返すIANAタイムゾーン名を検査する。 */
export function isHistoryTimeZone(value: unknown): value is string {
  return typeof value === "string" && /^[A-Za-z0-9_+-]+(?:\/[A-Za-z0-9_+-]+)*$/.test(value);
}

/** 整形済みの現地時刻を、監査用のミリ秒と表示用のUTCオフセットも含めて検査する。 */
export function isDisplayTime(value: unknown): value is string {
  return typeof value === "string"
    && /^(?:[+-]\d{4,6}|\d{4})-\d{2}-\d{2} (?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d{1,3})? [+-](?:[01]\d|2[0-3]):[0-5]\d(?::[0-5]\d)?$/.test(value);
}

const inputTime = /^(([+-]?\d{4,6})-(\d{2})-(\d{2})T([01]\d|2[0-3]):([0-5]\d))(?::[0-5]\d(?:\.\d{1,3})?)?$/;

/** フォームが扱う、オフセットのない現地時刻の表記を確認する。 */
export function isInputTime(value: unknown): value is string {
  return typeof value === "string" && inputTime.test(value);
}

/** 編集欄に表示するため、保存済みの現地時刻から分までの表記を取り出す。 */
export function formatInputMinute(value: string): string {
  return inputTime.exec(value)?.[1] ?? "";
}

/** 分までの入力形式と暦上の日付を、ブラウザーのタイムゾーンに依存せず確認する。 */
export function isValidLocalInputMinute(value: string): boolean {
  const match = inputTime.exec(value);
  if (!match || match[1] !== value) {
    return false;
  }
  const [, , year, month, day, hour, minute] = match;
  const date = new Date(0);
  date.setUTCFullYear(Number(year), Number(month) - 1, Number(day));
  date.setUTCHours(Number(hour), Number(minute));
  return date.getUTCFullYear() === Number(year)
    && date.getUTCMonth() === Number(month) - 1
    && date.getUTCDate() === Number(day);
}

/** 変更前後の値を、表示の前に一式検査する。 */
function isSnapshot(value: unknown): value is RecordingSnapshot {
  return isRecord(value) && isDisplayTime(value.started_at) && isDisplayTime(value.ended_at)
    && (value.project_id === null || isRecordingId(value.project_id))
    && (value.target === null || typeof value.target === "string") && isOrigin(value.origin)
    && isSource(value.source) && isUnassignedReason(value.unassigned_reason)
    && (value.deleted_at === null || isDisplayTime(value.deleted_at));
}

/** 変更履歴の配列を表示する前に、各時点と変更前後を検査する。 */
export function isRevisionPage(value: unknown): value is { rows: RecordingRevision[]; time_zone: string } {
  return isRecord(value) && isHistoryTimeZone(value.time_zone) && Array.isArray(value.rows) && value.rows.every((row: unknown) =>
    isRecord(row) && typeof row.kind === "string" && Object.hasOwn(revisionLabels, row.kind)
    && isDisplayTime(row.changed_at) && (row.before === null || isSnapshot(row.before)) && isSnapshot(row.after));
}

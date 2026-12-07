/** 記録の変更履歴を読み出し、前後の値を編集フォームから独立したダイアログに表示する。 */

import { loadCatalog } from "./catalog-model.js";
import { element, showStatus } from "./controls.js";
import type { HistoryRow } from "./history.js";
import { invoke } from "./ipc.js";
import { describeValues } from "./recording-display.js";
import {
  isRevisionPage, originLabels, reasonLabels, revisionLabels, sourceLabels, type RecordingSnapshot,
} from "./recording-model.js";

/** 変更の一時点を、案件名と設定したタイムゾーンの時刻を含む一覧にする。 */
function describeSnapshot(
  headingText: string,
  snapshot: RecordingSnapshot | null,
  projects: ReadonlyMap<string, string>,
): HTMLElement {
  const section = document.createElement("section");
  const heading = document.createElement("h4");
  heading.textContent = headingText;
  section.append(heading);
  if (!snapshot) {
    const note = document.createElement("p");
    note.className = "subtle";
    note.textContent = "記録の追加";
    section.append(note);
    return section;
  }
  const { project_id: id, target, source, origin, unassigned_reason: reason, deleted_at: deletedAt } = snapshot;
  const fields: [string, string][] = [
    ["開始", snapshot.started_at], ["終了", snapshot.ended_at],
    ["プロジェクト", id === null ? "未分類" : projects.get(id) ?? `プロジェクト ${id}`],
    ["対象", target ?? "指定なし"], ["計測元", sourceLabels[source]], ["由来", originLabels[origin]],
    ["状態", deletedAt === null ? "確定済み" : "削除済み"],
  ];
  if (deletedAt !== null) {
    fields.push(["削除時刻", deletedAt]);
  }
  if (reason !== null) {
    fields.push(["未分類の理由", reasonLabels[reason]]);
  }
  section.append(describeValues("revision-values", fields));
  return section;
}

/** ダイアログを閉じたり別記録を開いたりした後は、以前の応答を表示しない。 */
export class RecordingRevisions {
  private request = 0;
  private readonly dialog = element("recording-revisions-dialog", HTMLDialogElement);
  private readonly status = element("recording-revisions-status", HTMLParagraphElement);
  private readonly timeZone = element("recording-revisions-time-zone", HTMLParagraphElement);
  private readonly list = element("recording-revisions-list", HTMLOListElement);
  private readonly close = element("close-recording-revisions", HTMLButtonElement);

  /** キーボードとボタンの両方で変更履歴を閉じられるようにする。 */
  constructor() {
    this.close.addEventListener("click", () => this.dialog.close());
  }

  /** 今開いた記録の変更前後を取得し、案件を名前またはIDで表示する。 */
  async open(row: HistoryRow): Promise<void> {
    if (this.dialog.open) {
      return;
    }
    const request = ++this.request;
    this.list.replaceChildren();
    this.timeZone.textContent = "";
    this.list.setAttribute("aria-busy", "true");
    showStatus(this.status, "変更履歴を読み込んでいます。");
    this.dialog.showModal();
    try {
      const page = await invoke("get_recording_revisions", { id: row.id });
      if (!this.dialog.open || this.request !== request) {
        return;
      }
      if (!isRevisionPage(page)) {
        throw new Error("記録の変更履歴を確認できませんでした。");
      }
      this.timeZone.textContent = `時刻のタイムゾーン ${page.time_zone}`;
      const hasProjects = page.rows.some(({ before, after }) =>
        (before !== null && before.project_id !== null) || after.project_id !== null);
      const catalog = hasProjects ? await loadCatalog().catch(() => undefined) : undefined;
      if (!this.dialog.open || this.request !== request) {
        return;
      }
      const projects = new Map(catalog?.projects.map(({ id, name }) => [String(id), name]) ?? []);
      if (row.project_id && row.project_name && !projects.has(row.project_id)) {
        projects.set(row.project_id, row.project_name);
      }
      for (const revision of page.rows) {
        const item = document.createElement("li");
        const heading = document.createElement("h3");
        heading.textContent = `${revision.changed_at} · ${revisionLabels[revision.kind]}`;
        const values = document.createElement("div");
        values.className = "revision-pair";
        values.append(describeSnapshot("変更前", revision.before, projects), describeSnapshot("変更後", revision.after, projects));
        item.append(heading, values);
        this.list.append(item);
      }
      showStatus(this.status, page.rows.length === 0 ? "変更履歴はありません。" : "");
    } catch {
      if (this.dialog.open && this.request === request) {
        showStatus(this.status, "変更履歴を読み込めませんでした。閉じてからもう一度お試しください。", true);
      }
    } finally {
      if (this.dialog.open && this.request === request) {
        this.list.setAttribute("aria-busy", "false");
      }
    }
  }
}

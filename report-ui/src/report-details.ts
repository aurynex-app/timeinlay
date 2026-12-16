/** 適用済みの集計から、その期間内にある確定区間をページ単位で表示する。 */

import { element, showStatus } from "./controls.js";
import { historyItem, isHistoryPage, type HistoryCursor } from "./history.js";
import { invoke } from "./ipc.js";

/** 現在の集計結果と、その明細を表示するタイムゾーン。 */
interface DetailsReport {
  readonly id: string;
  readonly timeZone: string;
}

/** 再集計や画面遷移で失効した明細応答を破棄し、最新のページだけを表示する。 */
export class ReportDetailsView {
  private readonly view = element("report-view", HTMLElement);
  private readonly details = element("report-interval-details", HTMLDetailsElement);
  private readonly status = element("report-interval-status", HTMLParagraphElement);
  private readonly rows = element("report-interval-rows", HTMLOListElement);
  private readonly more = element("report-interval-more", HTMLButtonElement);
  private readonly retry = element("report-interval-retry", HTMLButtonElement);
  private report?: DetailsReport;
  private next: HistoryCursor | null = null;
  private loaded = false;
  private pending = false;

  /** 最初に展開したときだけ先頭から取得し、続きと失敗時の再試行を登録する。 */
  constructor() {
    this.details.addEventListener("toggle", () => this.loadFirstPage());
    this.more.addEventListener("click", () => {
      if (this.next) {
        void this.read(this.next);
      }
    });
    this.retry.addEventListener("click", () => void this.read(this.next));
  }

  /** 現在の集計に対応する明細へ切り替え、過去のページを混ぜない。 */
  update(report?: DetailsReport): void {
    if (this.report?.id === report?.id) {
      return;
    }
    this.report = report;
    this.next = null;
    this.loaded = false;
    this.pending = false;
    this.rows.replaceChildren();
    this.more.hidden = true;
    this.more.disabled = false;
    this.retry.hidden = true;
    showStatus(this.status, report ? "" : "現在の条件で集計を更新すると、区間明細を確認できます。");
    this.loadFirstPage();
  }

  /** 展開中の集計だけを取得する。 */
  private loadFirstPage(): void {
    if (this.details.open && !this.loaded && this.retry.hidden) {
      void this.read(null);
    }
  }

  /** 照会中に条件が変わった場合は、古い応答を表示へ反映しない。 */
  private async read(before: HistoryCursor | null): Promise<void> {
    const report = this.report;
    if (!report || this.pending || this.view.hidden) {
      return;
    }
    this.pending = true;
    this.more.disabled = true;
    this.retry.hidden = true;
    showStatus(this.status, "区間明細を読み込んでいます。");
    try {
      const page = await invoke("get_report_details", { id: report.id, before });
      if (this.report !== report || this.view.hidden) {
        return;
      }
      if (page === null) {
        this.rows.replaceChildren();
        this.next = null;
        this.loaded = true;
        this.more.hidden = true;
        showStatus(this.status, "確定記録が更新されました。「集計を更新」で明細を確認してください。", true);
        return;
      }
      if (!isHistoryPage(page, false) || page.time_zone !== report.timeZone
        || (before && page.next?.id === before.id && page.next.started_at_utc_ms === before.started_at_utc_ms)) {
        throw new Error("区間明細の形式を確認できませんでした。");
      }
      const items = page.rows.map((row) => historyItem(row));
      const focusMore = document.activeElement === this.more;
      if (before === null) {
        this.rows.replaceChildren(...items);
      } else {
        this.rows.append(...items);
      }
      this.loaded = true;
      this.next = page.next;
      this.more.hidden = this.next === null;
      showStatus(this.status, this.rows.childElementCount === 0
        ? "選択した期間とプロジェクトに該当する区間はありません。"
        : `${this.rows.childElementCount}件を表示しています。`);
      if (focusMore) {
        items[0]?.focus();
      }
    } catch {
      if (this.report === report && !this.view.hidden) {
        this.retry.hidden = false;
        showStatus(this.status, "区間明細を読み込めませんでした。再試行してください。", true);
      }
    } finally {
      if (this.report === report) {
        this.pending = false;
        this.more.disabled = false;
      }
    }
  }
}

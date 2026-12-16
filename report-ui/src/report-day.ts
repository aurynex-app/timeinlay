/** 選択日の重複を除いた時間帯を、24時間の目盛りと時刻順の一覧で表示する。 */

import { clockPosition, hasActivity, isWorkingDay, needsOffsets, type DailyTotal, type WorkingInterval } from "./calendar-model.js";
import { element, showStatus } from "./controls.js";
import { invoke } from "./ipc.js";

/** 表示中の確定集計を特定し、異なるタイムゾーンの応答を混ぜない。 */
export interface DayReport {
  readonly id: string;
  readonly timeZone: string;
}

const pageSize = 50;

/** 同じ時刻が二度現れる日には開始と終了の時差も併記する。 */
function timeLabel(clock: string, offset: string, showOffset: boolean): HTMLSpanElement {
  const label = document.createElement("span");
  label.textContent = clock;
  if (showOffset) {
    const zone = document.createElement("small");
    zone.textContent = `UTC${offset}`;
    label.append(zone);
  }
  return label;
}

/** 特定の集計IDと日付の組み合わせに対する最新の応答だけを表示する。 */
export class ReportDayDialog {
  private readonly dialog = element("daily-dialog", HTMLDialogElement);
  private readonly title = element("daily-dialog-title", HTMLHeadingElement);
  private readonly total = element("daily-total", HTMLParagraphElement);
  private readonly zone = element("daily-zone", HTMLSpanElement);
  private readonly status = element("daily-status", HTMLParagraphElement);
  private readonly retry = element("daily-retry", HTMLButtonElement);
  private readonly details = element("daily-details", HTMLDivElement);
  private readonly timeline = element("daily-timeline", HTMLDivElement);
  private readonly count = element("daily-interval-count", HTMLTableCellElement);
  private readonly rows = element("daily-interval-rows", HTMLTableSectionElement);
  private readonly more = element("daily-more", HTMLButtonElement);
  private request = 0;
  private date = "";
  private intervals: readonly WorkingInterval[] = [];

  /** ダイアログを閉じた後の応答を破棄し、長い一覧は必要な分だけ展開する。 */
  constructor() {
    element("daily-dialog-close", HTMLButtonElement).addEventListener("click", () => this.dialog.close());
    this.more.addEventListener("click", () => this.appendPage());
    this.dialog.addEventListener("close", () => {
      if (!this.dialog.open) {
        this.reset();
      }
    });
  }

  /** 自動更新で日付ボタンが作り直された場合も、閉じたら同じ日へ戻す。 */
  onReturn(restore: (date: string) => void): void {
    this.dialog.addEventListener("close", () => {
      if (!this.dialog.open) {
        restore(this.date);
      }
    });
  }

  /** 日別の集計値は直ちに表示し、時間帯は選択した日だけ取得する。 */
  open(report: DayReport, day: DailyTotal, label: string): void {
    this.date = day.date;
    this.title.textContent = label;
    this.dialog.showModal();
    this.dialog.scrollTop = 0;
    void this.read(report, day);
  }

  /** 記録の変更時に以前の時間帯を消し、更新後も選択日が稼働日なら再取得する。 */
  update(report: DayReport | undefined, days: ReadonlyMap<string, DailyTotal>): void {
    if (!this.dialog.open) {
      return;
    }
    const day = days.get(this.date);
    if (!report) {
      this.reset();
      this.total.textContent = "—";
      showStatus(this.status, "集計を更新すると、この日の時間帯を確認できます。");
    } else if (!day || !hasActivity(day)) {
      this.dialog.close();
    } else {
      void this.read(report, day);
    }
  }

  /** 遅れて届く読み取りを無効にし、前の集計の明細と再試行を残さない。 */
  private reset(): void {
    this.request++;
    this.retry.hidden = true;
    this.retry.onclick = null;
    this.details.hidden = true;
    this.intervals = [];
    this.rows.replaceChildren();
  }

  /** 日付と集計結果を照合し、失効と一時的な取得失敗を区別する。 */
  private async read(report: DayReport, day: DailyTotal): Promise<void> {
    this.reset();
    const request = this.request;
    this.total.textContent = day.actual_time;
    this.zone.textContent = report.timeZone;
    showStatus(this.status, "稼働時間帯を読み込んでいます。");
    try {
      const result = await invoke("get_report_day", { id: report.id, date: day.date });
      if (request !== this.request || !this.dialog.open) {
        return;
      }
      if (result === null) {
        showStatus(this.status, "記録が更新されました。画面を閉じて「集計を更新」を押してください。", true);
        return;
      }
      if (!isWorkingDay(result, day, report.timeZone)) {
        throw new Error("稼働時間帯を確認できませんでした。");
      }
      this.intervals = result.intervals;
      this.count.textContent = `稼働時間帯（${this.intervals.length}件）`;
      this.timeline.hidden = needsOffsets(this.intervals);
      if (!this.timeline.hidden) {
        this.drawTimeline();
      }
      this.appendPage();
      this.details.hidden = false;
      showStatus(this.status, "");
    } catch {
      if (request === this.request && this.dialog.open) {
        showStatus(this.status, "稼働時間帯を読み込めませんでした。再試行してください。", true);
        this.retry.hidden = false;
        this.retry.onclick = () => void this.read(report, day);
      }
    }
  }

  /** 現地の0時から24時までの目盛りに、短時間の稼働も見えるように描く。 */
  private drawTimeline(): void {
    const svg = document.getElementById("daily-blocks");
    if (!(svg instanceof SVGSVGElement)) {
      throw new Error("時間帯の表示先を確認できませんでした。");
    }
    const blocks = document.createDocumentFragment();
    for (const { start, end } of this.intervals) {
      const left = clockPosition(start);
      const block = document.createElementNS("http://www.w3.org/2000/svg", "rect");
      block.setAttribute("x", String(left));
      block.setAttribute("width", String(Math.max(1, clockPosition(end) - left)));
      block.setAttribute("height", "1");
      blocks.append(block);
    }
    svg.replaceChildren(blocks);
  }

  /** 確定した開始・終了・実作業時間を時刻順に追加し、続きをキーボードでも読めるようにする。 */
  private appendPage(): void {
    const start = this.rows.childElementCount;
    const next = this.intervals.slice(start, start + pageSize);
    const focus = document.activeElement === this.more;
    for (const interval of next) {
      const row = this.rows.insertRow();
      const range = row.insertCell();
      range.className = "daily-range";
      range.append(timeLabel(interval.start, interval.start_offset, this.timeline.hidden),
        " 〜 ", timeLabel(interval.end, interval.end_offset, this.timeline.hidden));
      row.insertCell().textContent = interval.duration;
    }
    this.more.hidden = this.rows.childElementCount >= this.intervals.length;
    if (focus) {
      const first = this.rows.rows[start];
      first.tabIndex = -1;
      first.focus();
    }
  }
}

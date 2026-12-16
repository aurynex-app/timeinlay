/** 集計期間に含まれる月を切り替え、稼働日の実作業時間と時間帯を表示する。 */

import { hasActivity, monthGrid, type DailyTotal } from "./calendar-model.js";
import { element } from "./controls.js";
import { ReportDayDialog, type DayReport } from "./report-day.js";

const weekdays = ["日", "月", "火", "水", "木", "金", "土"];

/** 日付が属する月を、年をまたぐ期間でも判別できる表記にする。 */
function monthLabel(month: string): string {
  return `${month.slice(0, 4)}年${Number(month.slice(5))}月`;
}

/** 期間中の稼働と未稼働を区別し、期間外の日付には時間を補わない。 */
export class ReportCalendar {
  private readonly rows = element("daily-rows", HTMLTableSectionElement);
  private readonly month = element("daily-month", HTMLSelectElement);
  private readonly previous = element("daily-prev", HTMLButtonElement);
  private readonly next = element("daily-next", HTMLButtonElement);
  private readonly count = element("daily-count", HTMLSpanElement);
  private readonly outside = element("daily-outside", HTMLSpanElement);
  private readonly hint = element("daily-hint", HTMLParagraphElement);
  private readonly dialog = new ReportDayDialog();
  private readonly days = new Map<string, DailyTotal>();
  private range = "";
  private report?: DayReport;

  /** 月の移動だけでは集計条件やCSVの対象を変えない。 */
  constructor() {
    this.month.addEventListener("change", () => this.showMonth());
    this.previous.addEventListener("click", () => this.move(-1));
    this.next.addEventListener("click", () => this.move(1));
    this.dialog.onReturn((date) => {
      this.rows.querySelector<HTMLButtonElement>(`button[data-date="${date}"]`)?.focus({ preventScroll: true });
    });
  }

  /** 初回と期間変更時は終了月を表示し、自動更新では閲覧中の月を維持する。 */
  render(days: readonly DailyTotal[], from: string, through: string): void {
    const range = `${from}/${through}`;
    const changed = range !== this.range;
    this.days.clear();
    const options = document.createDocumentFragment();
    let lastMonth = "";
    for (const day of days) {
      this.days.set(day.date, day);
      const month = day.date.slice(0, 7);
      if (changed && lastMonth !== month) {
        options.append(new Option(monthLabel(month), month));
        lastMonth = month;
      }
    }
    if (changed) {
      this.range = range;
      this.month.replaceChildren(options);
      this.month.value = through.slice(0, 7);
      this.month.disabled = this.month.length <= 1;
    }
    this.showMonth();
  }

  /** 古い集計の照会を止め、更新が完了したら開いている日の内容も同期する。 */
  update(report?: DayReport): void {
    if (this.report === report) {
      return;
    }
    this.report = report;
    this.rows.querySelectorAll<HTMLButtonElement>(".has-activity").forEach((button) => {
      button.disabled = !report;
    });
    this.dialog.update(report, this.days);
  }

  /** 選択可能な月が残っている方向へ一月だけ移動する。 */
  private move(step: number): void {
    const index = this.month.selectedIndex + step;
    if (index >= 0 && index < this.month.length) {
      this.month.selectedIndex = index;
      this.showMonth();
    }
  }

  /** 表示月の最大6週だけを描画し、未選択でも各日の時間を読めるようにする。 */
  private showMonth(): void {
    this.previous.disabled = this.month.selectedIndex <= 0;
    this.next.disabled = this.month.selectedIndex >= this.month.length - 1;
    let active = 0;
    let outside = false;
    const body = document.createDocumentFragment();
    const cells = monthGrid(this.month.value);
    for (let start = 0; start < cells.length; start += 7) {
      const week = document.createElement("tr");
      cells.slice(start, start + 7).forEach((date, weekday) => {
        const cell = week.insertCell();
        if (!date) {
          return;
        }
        const day = this.days.get(date);
        const number = String(Number(date.slice(8)));
        const label = `${monthLabel(date.slice(0, 7))}${number}日（${weekdays[weekday]}）`;
        if (!day) {
          outside = true;
          cell.className = "daily-excluded";
          cell.textContent = number;
          cell.setAttribute("aria-label", `${label} 集計期間外`);
          return;
        }
        if (hasActivity(day)) {
          active++;
        }
        cell.append(this.dayButton(day, number, label));
      });
      body.append(week);
    }
    this.rows.replaceChildren(body);
    this.count.textContent = `稼働 ${active}日`;
    this.outside.hidden = !outside;
    this.hint.textContent = active === 0
      ? "この月の集計期間内に稼働日はありません。"
      : "稼働日を選ぶと、作業した時間帯を確認できます。";
  }

  /** 未稼働日はボタンを無効にし、稼働日には詳細の表示先と読み上げ用の説明を付ける。 */
  private dayButton(day: DailyTotal, number: string, label: string): HTMLButtonElement {
    const button = document.createElement("button");
    const active = hasActivity(day);
    button.type = "button";
    button.dataset.date = day.date;
    button.className = active ? "has-activity" : "daily-off";
    button.disabled = !active || !this.report;
    button.setAttribute("aria-label", `${label} ${day.actual_time} ${active ? "稼働時間帯を表示" : "稼働なし"}`);
    const date = document.createElement("span");
    date.textContent = number;
    const duration = document.createElement("span");
    duration.textContent = day.actual_time;
    button.append(date, duration);
    if (active) {
      button.setAttribute("aria-haspopup", "dialog");
      button.setAttribute("aria-controls", "daily-dialog");
      button.addEventListener("click", () => {
        if (this.report) {
          this.dialog.open(this.report, day, label);
        }
      });
    }
    return button;
  }
}

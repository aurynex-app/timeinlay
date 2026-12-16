/** 集計済みの暦日を月ごとに整理し、選択した日の時間帯の応答を検証する。 */

import { isDuration, isRecord } from "./ipc.js";

/** 集計画面と同じ条件で重複を除いた、現地の暦日ごとの表示値。 */
export interface DailyTotal {
  readonly date: string;
  readonly actual_time: string;
}

/** 手動記録と自動記録の重なりを除き、その日に収まるよう切り取った時間帯。 */
export interface WorkingInterval {
  readonly start: string;
  readonly end: string;
  readonly start_offset: string;
  readonly end_offset: string;
  readonly duration: string;
}

/** 日別集計の照会結果。時刻はすべて集計タイムゾーンの現地時刻。 */
interface WorkingDay extends DailyTotal {
  readonly time_zone: string;
  readonly intervals: WorkingInterval[];
}

/** 端末のタイムゾーンによる日付のずれを避け、日曜始まりの週単位で表示枠を返す。 */
export function monthGrid(month: string): (string | null)[] {
  const first = new Date(`${month}-01T00:00:00Z`);
  const leading = first.getUTCDay();
  first.setUTCMonth(first.getUTCMonth() + 1, 0);
  const count = first.getUTCDate();
  const cells = Math.ceil((leading + count) / 7) * 7;
  return Array.from({ length: cells }, (_, index) => {
    const day = index - leading + 1;
    return day < 1 || day > count ? null : `${month}-${String(day).padStart(2, "0")}`;
  });
}

/** 日別の表示時間が0秒なら、クリックできない未稼働日として扱う。 */
export function hasActivity(day: DailyTotal): boolean {
  return day.actual_time !== "00:00:00";
}

/** 日付の取り違えや異なる集計結果の混入を防ぎ、日末だけ24時の表記を許可する。 */
export function isWorkingDay(value: unknown, day: DailyTotal, zone: string): value is WorkingDay {
  const clock = /^(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d$/;
  const offset = /^[+-](?:[01]\d|2[0-3]):[0-5]\d(?::[0-5]\d)?$/;
  return isRecord(value) && value.date === day.date && value.time_zone === zone
    && value.actual_time === day.actual_time && Array.isArray(value.intervals)
    && (!hasActivity(day) || value.intervals.length > 0)
    && value.intervals.every((row: unknown) =>
      isRecord(row) && typeof row.start === "string" && clock.test(row.start)
      && typeof row.end === "string" && (clock.test(row.end) || row.end === "24:00:00")
      && typeof row.start_offset === "string" && offset.test(row.start_offset)
      && typeof row.end_offset === "string" && offset.test(row.end_offset) && isDuration(row.duration));
}

/** 現地時刻を24時間の目盛りに配置するための位置に変換する。集計値の算出には使わない。 */
export function clockPosition(time: string): number {
  const [hour, minute, second] = time.split(":").map(Number);
  return (hour * 60 + minute) * 60 + second;
}

/** 時差の切り替わりで時刻が戻る場合は、同じ目盛りに重ねず各行にUTC時差を示す。 */
export function needsOffsets(intervals: readonly WorkingInterval[]): boolean {
  const offset = intervals[0]?.start_offset;
  return intervals.some((row) => row.start_offset !== offset || row.end_offset !== offset || row.start > row.end);
}

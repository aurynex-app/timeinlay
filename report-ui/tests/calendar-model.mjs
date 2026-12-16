/** 月の配置、未稼働の判定と日別詳細の読み取りを固定の架空データで検証する。 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { clockPosition, hasActivity, isWorkingDay, monthGrid, needsOffsets } from "../dist/calendar-model.js";

const total = { date: "2026-02-01", actual_time: "00:04:00" };
const period = {
  start: "00:00:00", end: "00:04:00", duration: "00:04:00", start_offset: "+09:00", end_offset: "+09:00",
};
const day = { ...total, time_zone: "Asia/Tokyo", intervals: [period] };

test("日曜始まりの4週・5週・6週と、うるう日を正しく配置する", () => {
  const february = monthGrid("2026-02");
  assert.equal(february.length, 28);
  assert.equal(february[0], "2026-02-01");
  assert.equal(february.at(-1), "2026-02-28");
  const leap = monthGrid("2024-02");
  assert.equal(leap.length, 35);
  assert.equal(leap[4], "2024-02-01");
  assert.equal(leap[32], "2024-02-29");
  const august = monthGrid("2026-08");
  assert.equal(august.length, 42);
  assert.equal(august[6], "2026-08-01");
  assert.equal(august[36], "2026-08-31");
  assert.equal(august.filter(Boolean).length, 31);
});

test("0秒だけを未稼働にし、1秒と24時間超は稼働日にする", () => {
  assert.equal(hasActivity({ ...total, actual_time: "00:00:00" }), false);
  assert.equal(hasActivity({ ...total, actual_time: "00:00:01" }), true);
  assert.equal(hasActivity({ ...total, actual_time: "24:59:59" }), true);
});

test("選択日、タイムゾーン、実作業時間が異なる応答や時刻の不備を検出する", () => {
  assert.ok(isWorkingDay(day, total, day.time_zone));
  for (const invalid of [
    null, { ...day, date: "2026-02-02" }, { ...day, time_zone: "UTC" }, { ...day, actual_time: "00:00:10" },
    { ...day, intervals: [] }, { ...day, intervals: [{ ...period, start: "24:00:00" }] },
    { ...day, intervals: [{ ...period, end: "24:00:01" }] }, { ...day, intervals: [{ ...period, start_offset: "不明" }] },
  ]) {
    assert.equal(isWorkingDay(invalid, total, day.time_zone), false);
  }
});

test("日末は24時として扱い、時差が切り替わる日は時差表示を付ける", () => {
  const midnight = { ...period, start: "23:56:00", end: "24:00:00" };
  assert.ok(isWorkingDay({ ...day, intervals: [midnight] }, total, day.time_zone));
  assert.equal(clockPosition(midnight.end), 86400);
  assert.equal(clockPosition("12:01:02"), 43262);
  assert.equal(needsOffsets([period, midnight]), false);
  assert.equal(needsOffsets([{ ...period, start: "01:40:00", end: "01:10:00",
    start_offset: "-04:00", end_offset: "-05:00" }]), true);
  assert.equal(needsOffsets([period, { ...midnight, start_offset: "+10:00", end_offset: "+10:00" }]), true);
});

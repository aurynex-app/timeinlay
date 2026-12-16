//! 確定済みの記録を読み取り、画面とCSVが共有する集計値を作る。

use std::collections::HashMap;

use chrono::{DateTime, LocalResult, NaiveDate, Offset, TimeZone, Utc};
use chrono_tz::{GapInfo, Tz};
use serde::Serialize;

const DAY_BOUNDARY_ERROR: &str = "指定したタイムゾーンの日付境界を決定できませんでした。";

/// 集計する案件を識別し、画面とCSVに表示する名前を保持する。
pub struct Project {
    pub id: i64,
    pub name: String,
}

/// 案件に割り当て済みの確定記録を表す。両端はUTCのUnixミリ秒。
pub struct WorkEntry {
    pub project_id: i64,
    pub started_at_utc_ms: i64,
    pub ended_at_utc_ms: i64,
}

/// 画面とCSVが同じ文字列を使うための確定集計結果。
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub from_date: String,
    pub through_date: String,
    pub time_zone: String,
    pub projects: Vec<ProjectTotal>,
    pub days: Vec<DayTotal>,
    pub actual_time: String,
    pub unassigned_count: u64,
}

/// 一つの案件の確定記録を足し合わせた時間。
#[derive(Clone, Debug, Serialize)]
pub struct ProjectTotal {
    pub name: String,
    pub time: String,
}

/// 一つの暦日で重複を除いた実作業時間。
#[derive(Clone, Debug, Serialize)]
pub struct DayTotal {
    pub date: String,
    pub actual_time: String,
}

/// 選択した一日の重複を除いた実作業時間と、実際に作業した時間帯。
#[derive(Debug, Serialize)]
pub struct ReportDay {
    pub date: String,
    pub time_zone: &'static str,
    pub actual_time: String,
    pub intervals: Vec<WorkPeriod>,
}

/// 表示用の現地時刻と、時刻が巻き戻る日でも開始・終了を区別できるUTCオフセット。
#[derive(Debug, Serialize)]
pub struct WorkPeriod {
    pub start: String,
    pub end: String,
    pub duration: String,
    pub start_offset: String,
    pub end_offset: String,
}

/// 開始を含み終了を含まない、UTCのUnixミリ秒の区間。
#[derive(Clone, Copy, Serialize)]
struct Interval {
    start: i64,
    end: i64,
}

impl Interval {
    /// 二つの区間の重なりを返す。接しているだけの場合は空とする。
    fn intersect(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        (start < end).then_some(Self { start, end })
    }

    /// 集計対象期間に収まる区間の長さをミリ秒で返す。
    fn duration_ms(self) -> i64 {
        self.end - self.start
    }

    /// 半開区間の終端には直前の時差を使い、翌日の午前0時は当日の24時とする。
    fn display(self, timezone: Tz) -> Result<WorkPeriod, &'static str> {
        let start = DateTime::<Utc>::from_timestamp_millis(self.start)
            .ok_or(DAY_BOUNDARY_ERROR)?
            .with_timezone(&timezone);
        let last = DateTime::<Utc>::from_timestamp_millis(self.end - 1)
            .ok_or(DAY_BOUNDARY_ERROR)?
            .with_timezone(&timezone);
        let end = last
            .naive_local()
            .checked_add_signed(chrono::Duration::milliseconds(1))
            .ok_or(DAY_BOUNDARY_ERROR)?;
        Ok(WorkPeriod {
            start: start.format("%H:%M:%S").to_string(),
            end: if end.date() > last.date_naive() {
                "24:00:00".to_owned()
            } else {
                end.format("%H:%M:%S").to_string()
            },
            duration: format_duration(self.duration_ms() / 1000),
            start_offset: start.offset().fix().to_string(),
            end_offset: last.offset().fix().to_string(),
        })
    }
}

/// 集計対象の暦日や実作業時間をUTCへ写した、時刻順で重複のない半開区間。
#[derive(Clone)]
pub(crate) struct ReportRanges(Vec<Interval>);

impl ReportRanges {
    /// SQLが範囲検索に使うUTCミリ秒の両端を返す。実在しない日のみ選んだ場合は空。
    pub(crate) fn bounds(&self) -> Option<(i64, i64)> {
        Some((self.0.first()?.start, self.0.last()?.end))
    }

    /// 飛び飛びの範囲だけをSQLの追加絞り込み用に渡す。
    pub(crate) fn disjoint_json(&self) -> serde_json::Result<Option<String>> {
        (self.0.len() > 1)
            .then(|| serde_json::to_string(&self.0))
            .transpose()
    }

    /// 一つの記録と重なる部分をUTC順で返し、選択外の日に戻った時間を除く。
    fn clip(&self, interval: Interval) -> impl Iterator<Item = Interval> + '_ {
        let first = self.0.partition_point(|span| span.end <= interval.start);
        self.0[first..]
            .iter()
            .take_while(move |span| span.start < interval.end)
            .filter_map(move |span| span.intersect(interval))
    }

    /// 既に重複を除いた実作業区間から指定日の部分だけを抜き出し、時刻順で返す。
    pub(crate) fn day_details(
        &self,
        date: NaiveDate,
        timezone: Tz,
    ) -> Result<ReportDay, &'static str> {
        let day = ReportPeriod::new(date, date.succ_opt().ok_or(DAY_BOUNDARY_ERROR)?, timezone)?;
        let mut total_ms = 0;
        let mut intervals = Vec::new();
        for &range in &day.ranges.0 {
            for span in self.clip(range) {
                total_ms += span.duration_ms();
                intervals.push(span.display(timezone)?);
            }
        }
        Ok(ReportDay {
            date: date.to_string(),
            time_zone: timezone.name(),
            actual_time: format_duration(total_ms / 1000),
            intervals,
        })
    }
}

/// UTC順の区間が、選択した暦日の何番目に当たるかを保持する。
struct DaySegment {
    day_index: usize,
    span: Interval,
}

/// 暦日、日ごとの区間、出力の対象期間を同じUTC境界から計算する。
pub(crate) struct ReportPeriod {
    days: Vec<NaiveDate>,
    segments: Vec<DaySegment>,
    ranges: ReportRanges,
    timezone: Tz,
}

impl ReportPeriod {
    /// 選択した暦日を、日付の飛びと暦日をまたぐ時刻の巻き戻しも含めてUTCの区間へ変換する。
    pub(crate) fn new(
        first_day: NaiveDate,
        end_day_exclusive: NaiveDate,
        timezone: Tz,
    ) -> Result<Self, &'static str> {
        if first_day >= end_day_exclusive {
            return Err("集計期間の終了日は開始日より後に指定してください。");
        }
        let mut days = Vec::new();
        let mut starts = Vec::new();
        let mut repeated = Vec::new();
        let mut day = first_day;
        loop {
            let midnight = day
                .and_hms_opt(0, 0, 0)
                .ok_or("集計日の午前0時を指定できませんでした。")?;
            match timezone.from_local_datetime(&midnight) {
                LocalResult::Single(time) => starts.push(time.timestamp_millis()),
                LocalResult::Ambiguous(early, late) => {
                    let early_ms = early.timestamp_millis();
                    let late_ms = late.timestamp_millis();
                    starts.push(early_ms);
                    repeated.push(offset_change_ms(early_ms, late_ms, timezone)?);
                    repeated.push(late_ms);
                }
                LocalResult::None => {
                    let time = GapInfo::new(&midnight, &timezone)
                        .and_then(|gap| gap.end)
                        .ok_or(DAY_BOUNDARY_ERROR)?;
                    starts.push(time.timestamp_millis());
                }
            }
            if day == end_day_exclusive {
                break;
            }
            days.push(day);
            day = day.succ_opt().ok_or("集計日を進められませんでした。")?;
        }

        let segments = if repeated.is_empty() {
            consecutive_days(&starts)?
        } else {
            starts.extend(repeated);
            repeated_days(starts, &days, timezone)?
        };
        let ranges = ReportRanges(merge_sorted_intervals(
            segments.iter().map(|segment| segment.span),
        ));
        Ok(Self {
            days,
            segments,
            ranges,
            timezone,
        })
    }

    /// 集計とSQLiteの照会で共用するUTCの範囲を返す。
    pub(crate) fn ranges(&self) -> &ReportRanges {
        &self.ranges
    }
}

/// 真夜中が二度現れるUTC区間内で、後のオフセットが始まる時刻を二分探索する。
fn offset_change_ms(mut start: i64, mut end: i64, timezone: Tz) -> Result<i64, &'static str> {
    let offset = |at| -> Result<_, &'static str> {
        let time = DateTime::<Utc>::from_timestamp_millis(at).ok_or(DAY_BOUNDARY_ERROR)?;
        Ok(time.with_timezone(&timezone).offset().fix())
    };
    let before = offset(start)?;
    while end - start > 1 {
        let middle = start + (end - start) / 2;
        if offset(middle)? == before {
            start = middle;
        } else {
            end = middle;
        }
    }
    Ok(end)
}

/// 真夜中が繰り返されない通常の範囲では、連続する二つの境界からその日の区間を得る。
fn consecutive_days(starts: &[i64]) -> Result<Vec<DaySegment>, &'static str> {
    let mut segments = Vec::new();
    for (day_index, bounds) in starts.windows(2).enumerate() {
        let (start, end) = (bounds[0], bounds[1]);
        if start > end {
            return Err(DAY_BOUNDARY_ERROR);
        }
        if start < end {
            segments.push(DaySegment {
                day_index,
                span: Interval { start, end },
            });
        }
    }
    Ok(segments)
}

/// 真夜中と巻き戻し時刻で切り分け、各区間をその開始時点の実際の暦日に割り当てる。
fn repeated_days(
    mut boundaries: Vec<i64>,
    days: &[NaiveDate],
    timezone: Tz,
) -> Result<Vec<DaySegment>, &'static str> {
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut segments = Vec::new();
    for bounds in boundaries.windows(2) {
        let (start, end) = (bounds[0], bounds[1]);
        let time = DateTime::<Utc>::from_timestamp_millis(start).ok_or(DAY_BOUNDARY_ERROR)?;
        let date = time
            .naive_utc()
            .checked_add_offset(timezone.offset_from_utc_datetime(&time.naive_utc()).fix())
            .ok_or(DAY_BOUNDARY_ERROR)?
            .date();
        if let Ok(day_index) = days.binary_search(&date) {
            segments.push(DaySegment {
                day_index,
                span: Interval { start, end },
            });
        }
    }
    Ok(segments)
}

/// 選択期間と案件の確定記録をUTCミリ秒で計算し、表示する合計を秒単位にする。
pub fn summarize(
    entries: &[WorkEntry],
    projects: &[Project],
    first_day: NaiveDate,
    end_day_exclusive: NaiveDate,
    timezone: Tz,
) -> Result<Report, &'static str> {
    let period = ReportPeriod::new(first_day, end_day_exclusive, timezone)?;
    summarize_period(entries, projects, &period).map(|(report, _)| report)
}

/// 期間・案件別・日別を集計し、選択日の照会用に同じ実作業区間を返す。
pub(crate) fn summarize_period(
    entries: &[WorkEntry],
    projects: &[Project],
    period: &ReportPeriod,
) -> Result<(Report, ReportRanges), &'static str> {
    let mut project_indexes = HashMap::new();
    for (index, project) in projects.iter().enumerate() {
        if project_indexes.insert(project.id, index).is_some() {
            return Err("同じプロジェクトが複数選択されています。");
        }
    }

    let mut project_duration_ms = vec![0_i64; projects.len()];
    let mut intervals = Vec::new();
    for entry in entries {
        let Some(&index) = project_indexes.get(&entry.project_id) else {
            continue;
        };
        let interval = Interval {
            start: entry.started_at_utc_ms,
            end: entry.ended_at_utc_ms,
        };
        if interval.start >= interval.end {
            return Err("終了が開始より後になっていない確定記録があります。");
        }
        for clipped in period.ranges.clip(interval) {
            project_duration_ms[index] = project_duration_ms[index]
                .checked_add(clipped.duration_ms())
                .ok_or("プロジェクトの合計時間が集計可能な範囲を超えました。")?;
            intervals.push(clipped);
        }
    }

    let union = merge_intervals(intervals);
    let total_ms: i64 = union.iter().map(|span| span.duration_ms()).sum();
    let days = daily_totals(&union, period);
    let report = Report {
        from_date: period.days[0].to_string(),
        through_date: period.days.last().ok_or(DAY_BOUNDARY_ERROR)?.to_string(),
        time_zone: period.timezone.name().to_owned(),
        projects: projects
            .iter()
            .zip(project_duration_ms)
            .map(|(project, duration_ms)| ProjectTotal {
                name: project.name.clone(),
                time: format_duration(duration_ms / 1000),
            })
            .collect(),
        days,
        actual_time: format_duration(total_ms / 1000),
        unassigned_count: 0,
    };
    Ok((report, ReportRanges(union)))
}

/// 重なり合う区間と隙間なく続く区間をまとめ、時間の和集合を求める。
fn merge_intervals(mut intervals: Vec<Interval>) -> Vec<Interval> {
    intervals.sort_unstable_by_key(|span| span.start);
    merge_sorted_intervals(intervals)
}

/// 時刻順の区間を前から結合し、空白だけを区切りとして残す。
fn merge_sorted_intervals(intervals: impl IntoIterator<Item = Interval>) -> Vec<Interval> {
    let mut union: Vec<Interval> = Vec::new();
    for span in intervals {
        if let Some(last) = union.last_mut()
            && span.start <= last.end
        {
            last.end = last.end.max(span.end);
        } else {
            union.push(span);
        }
    }
    union
}

/// UTC順のまま重複除外済みの時間を集計し、同じ日に戻った時間も元の日へ加算する。
fn daily_totals(mut remaining: &[Interval], period: &ReportPeriod) -> Vec<DayTotal> {
    let mut durations = vec![0_i64; period.days.len()];
    for segment in &period.segments {
        let day = segment.span;
        durations[segment.day_index] += remaining
            .iter()
            .take_while(|span| span.start < day.end)
            .filter_map(|span| span.intersect(day))
            .map(Interval::duration_ms)
            .sum::<i64>();
        remaining = &remaining[remaining.partition_point(|span| span.end <= day.end)..];
    }
    period
        .days
        .iter()
        .zip(durations)
        .map(|(day, duration_ms)| DayTotal {
            date: day.to_string(),
            actual_time: format_duration(duration_ms / 1000),
        })
        .collect()
}

/// 秒を丸めず、24時間より長い時間もそのまま表示する。
pub(crate) fn format_duration(seconds: i64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds % 3_600 / 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    //! 案件別の加算、実作業時間、暦日境界を固定のUTC区間で検証する。

    use chrono::DateTime;

    use super::*;

    /// 固定のUTC時刻を使い、集計対象の確定記録を組み立てる。
    fn entry(project_id: i64, from: &str, to: &str) -> WorkEntry {
        WorkEntry {
            project_id,
            started_at_utc_ms: from
                .parse::<DateTime<chrono::Utc>>()
                .unwrap()
                .timestamp_millis(),
            ended_at_utc_ms: to
                .parse::<DateTime<chrono::Utc>>()
                .unwrap()
                .timestamp_millis(),
        }
    }

    /// 試験用の暦日を作る。
    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    /// 日またぎと重複を分けて計算し、未選択の案件を除外する。
    #[test]
    fn splits_local_midnight_and_counts_overlap_once() -> Result<(), &'static str> {
        let projects = [
            Project {
                id: 1,
                name: "A".into(),
            },
            Project {
                id: 2,
                name: "B".into(),
            },
        ];
        let entries = [
            entry(2, "2026-01-16T15:01:00Z", "2026-01-16T15:03:00Z"),
            entry(3, "2026-01-16T15:04:00Z", "2026-01-16T15:30:00Z"),
            entry(1, "2026-01-16T14:58:00Z", "2026-01-16T15:04:00Z"),
        ];
        let report = summarize(
            &entries,
            &projects,
            date(2026, 1, 16),
            date(2026, 1, 18),
            chrono_tz::Asia::Tokyo,
        )?;
        assert_eq!(report.projects[0].time, "00:06:00");
        assert_eq!(report.projects[1].time, "00:02:00");
        assert_eq!(report.actual_time, "00:06:00");
        assert_eq!(report.days[0].date, "2026-01-16");
        assert_eq!(report.days[0].actual_time, "00:02:00");
        assert_eq!(report.days[1].date, "2026-01-17");
        assert_eq!(report.days[1].actual_time, "00:04:00");
        Ok(())
    }

    /// 25時間の夏時間切替日を選び、境界外を切り詰めて時間の空白を除外する。
    #[test]
    fn clips_to_a_25_hour_dst_day() -> Result<(), &'static str> {
        let project = Project {
            id: 1,
            name: "A".into(),
        };
        let entries = [
            entry(1, "2026-11-01T03:00:00Z", "2026-11-01T04:00:00Z"),
            entry(1, "2026-11-01T03:59:00Z", "2026-11-02T03:59:59Z"),
            entry(1, "2026-11-02T04:00:00Z", "2026-11-02T06:00:00Z"),
            entry(1, "2026-11-02T05:00:00Z", "2026-11-02T06:00:00Z"),
        ];
        let report = summarize(
            &entries,
            &[project],
            date(2026, 11, 1),
            date(2026, 11, 2),
            chrono_tz::America::New_York,
        )?;
        assert_eq!(report.actual_time, "24:59:59");
        assert_eq!(report.days[0].actual_time, "24:59:59");
        assert_eq!(report.projects[0].time, "24:59:59");
        Ok(())
    }

    /// 夏時間終了で現地時刻が逆行しても、実際の経過時間と前後のオフセットを表示する。
    #[test]
    fn shows_offsets_when_a_work_period_crosses_the_repeated_hour() -> Result<(), &'static str> {
        let day = date(2026, 11, 1);
        let zone = chrono_tz::America::New_York;
        let period = ReportPeriod::new(day, date(2026, 11, 2), zone)?;
        let (report, actual) = summarize_period(
            &[entry(1, "2026-11-01T05:45:00Z", "2026-11-01T06:15:00Z")],
            &[Project {
                id: 1,
                name: "A".into(),
            }],
            &period,
        )?;
        let details = actual.day_details(day, zone)?;
        assert_eq!(details.actual_time, report.days[0].actual_time);
        assert_eq!(details.intervals.len(), 1);
        let interval = &details.intervals[0];
        assert_eq!(interval.start, "01:45:00");
        assert_eq!(interval.start_offset, "-04:00");
        assert_eq!(interval.end, "01:15:00");
        assert_eq!(interval.end_offset, "-05:00");
        assert_eq!(interval.duration, "00:30:00");
        Ok(())
    }

    /// 午前0時が飛ぶ日を含む期間は、時差変更の前後を正しい暦日に配分する。
    #[test]
    fn splits_at_the_first_real_instant_when_midnight_is_skipped() -> Result<(), &'static str> {
        let report = summarize(
            &[entry(1, "2018-11-04T02:58:00Z", "2018-11-04T03:04:00Z")],
            &[Project {
                id: 1,
                name: "案件A".into(),
            }],
            date(2018, 11, 3),
            date(2018, 11, 5),
            chrono_tz::America::Sao_Paulo,
        )?;
        assert_eq!(report.actual_time, "00:06:00");
        assert_eq!(report.projects[0].time, "00:06:00");
        assert_eq!(report.days[0].actual_time, "00:02:00");
        assert_eq!(report.days[1].actual_time, "00:04:00");
        Ok(())
    }
}

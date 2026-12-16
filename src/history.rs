//! 確定済み区間と変更履歴を画面に渡し、編集・振り分け・削除・復元の入力を検証する。

use std::path::Path;

use chrono::{DateTime, FixedOffset, LocalResult, NaiveDateTime, Offset, TimeDelta, TimeZone};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::projects::RuleTarget;
use crate::recordings::{
    CatalogRecording, HistoryCursor, HistoryPage, HistoryRecord, RecordingAssignment,
    RecordingEntry, RecordingLifecycleAction, RecordingOrigin, RecordingRequest,
    RecordingRevisionKind, RecordingSource, RecordingTargetEdit, RecordingValues, UnassignedReason,
    assign_unassigned, change_entry_status, read_entry_for_edit, revisions, save_entry,
};
use crate::report::format_duration;
use crate::report_catalog::{ReportDetailsScope, parse_report_time_zone};
use crate::report_preferences::read_saved_report_time_zone;
use crate::storage::GoogleDocumentService;

const READ_ERROR: &str = "確定済みの記録を読み取れませんでした。もう一度お試しください。";
const CURSOR_ERROR: &str =
    "記録一覧の位置を確認できませんでした。最新の記録から読み直してください。";
const ID_ERROR: &str = "記録IDが正しくありません。";
const REVISION_ERROR: &str = "変更履歴の位置を確認できませんでした。記録を読み直してください。";
const START_TIME_ERRORS: [&str; 3] = [
    "開始時刻を日付と時刻で入力してください。",
    "開始時刻が時差の切り替えで二通りになります。先に現れる時刻か後に現れる時刻を選択してください。",
    "開始時刻が時差の切り替えで存在しません。別の時刻を入力してください。",
];
const END_TIME_ERRORS: [&str; 3] = [
    "終了時刻を日付と時刻で入力してください。",
    "終了時刻が時差の切り替えで二通りになります。先に現れる時刻か後に現れる時刻を選択してください。",
    "終了時刻が時差の切り替えで存在しません。別の時刻を入力してください。",
];
const RANGE_ERROR: &str = "終了時刻は開始時刻より後にしてください。";
const ZONE_CHANGED_ERROR: &str =
    "表示に使うタイムゾーンが変更されました。フォームを開き直してください。";
const PROJECT_ERROR: &str = "プロジェクトIDが正しくありません。";
const DISPLAY_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";
const AUDIT_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.3f";
const INPUT_TIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.3f";

/// 手動追加で入力中の現地時刻と、必要なときに選んだ時刻の出現順を受け取る。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualRecordingRange {
    time_zone: String,
    started_at: String,
    ended_at: String,
    start_occurrence: Option<LocalTimeOccurrence>,
    end_occurrence: Option<LocalTimeOccurrence>,
}

/// DBを開かずに、設定のタイムゾーンで終了が開始より前か判定する。
pub fn manual_recording_ends_before_start(
    input: ManualRecordingRange,
) -> Result<bool, &'static str> {
    let zone = parse_report_time_zone(&input.time_zone)?;
    let start = parse_local_input(
        &input.started_at,
        zone,
        input.start_occurrence,
        START_TIME_ERRORS,
    )?;
    let end = parse_local_input(&input.ended_at, zone, input.end_occurrence, END_TIME_ERRORS)?;
    Ok(end < start)
}

/// UTCミリ秒と記録IDを精度の落ちない文字列で画面との間に渡す。
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryPosition {
    started_at_utc_ms: String,
    id: String,
}

/// 確定済み記録を画面が一行で表示するための値。
#[derive(Serialize)]
pub struct HistoryRow {
    id: String,
    project_id: Option<String>,
    project_name: Option<String>,
    target: Option<String>,
    target_key: Option<String>,
    terminal_session_key: Option<String>,
    source: RecordingSource,
    origin: RecordingOrigin,
    revision: String,
    is_edited: bool,
    deleted_at: Option<String>,
    unassigned_reason: Option<UnassignedReason>,
    started_at: String,
    ended_at: String,
    started_at_input: String,
    ended_at_input: String,
    start_occurrence: Option<LocalTimeOccurrence>,
    end_occurrence: Option<LocalTimeOccurrence>,
    duration: String,
    manual_target: Option<RuleTarget>,
}

/// 保存済みのタイムゾーンで整形した記録と、次のページを照会できる最終位置。
#[derive(Serialize)]
pub struct HistoryView {
    rows: Vec<HistoryRow>,
    next: Option<HistoryPosition>,
    time_zone: &'static str,
}

/// 保存済みのゾーンで入力した記録。時刻と出現順の両方を省略した端点は元のUTC値を保持する。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryEdit {
    CreateManual {
        time_zone: String,
        started_at: String,
        ended_at: String,
        start_occurrence: Option<LocalTimeOccurrence>,
        end_occurrence: Option<LocalTimeOccurrence>,
        project_id: Option<String>,
        target: Option<RuleTarget>,
    },
    Edit {
        id: String,
        expected_revision: String,
        time_zone: String,
        started_at: Option<String>,
        ended_at: Option<String>,
        start_occurrence: Option<LocalTimeOccurrence>,
        end_occurrence: Option<LocalTimeOccurrence>,
        project_id: Option<String>,
        target: HistoryTargetEdit,
    },
}

/// 保存設定の時差により同じ現地時刻が二度現れるときの選択。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalTimeOccurrence {
    Earlier,
    Later,
}

/// 保存した対象を保持するか、手動記録の対象を指定し直すかを表す。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryTargetEdit {
    Keep {},
    Replace { target: Option<RuleTarget> },
}

/// 画面で表示した記録と編集版に対する、削除または復元の指示。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryLifecycleChange {
    id: String,
    expected_revision: String,
    action: HistoryLifecycleAction,
}

/// 未分類で選んだ区間と、割り当て先の案件IDを受け取る。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryAssignment {
    project_id: String,
    records: Vec<HistoryAssignmentRecord>,
}

/// 振り分ける一件を、一覧で受け取ったIDと編集版で指定する。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryAssignmentRecord {
    id: String,
    expected_revision: String,
}

/// 記録を削除済みへ移す、復元する、または明示確認を受けて完全削除する。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum HistoryLifecycleAction {
    Delete {},
    Restore {},
    Purge { confirmed: bool },
}

/// 保存が確定した記録のIDを返す。
#[derive(Serialize)]
pub struct SavedHistoryRecord {
    id: String,
}

/// 一件の記録を変更した時刻と、その前後に保存されていた値。
#[derive(Serialize)]
struct HistoryRevisionRow {
    kind: RecordingRevisionKind,
    changed_at: String,
    before: Option<HistoryRevisionValue>,
    after: HistoryRevisionValue,
}

/// 変更前後の時刻・所属・対象をミリ秒の精度で確認できる表示値。
#[derive(Serialize)]
struct HistoryRevisionValue {
    started_at: String,
    ended_at: String,
    project_id: Option<String>,
    target: Option<String>,
    source: RecordingSource,
    origin: RecordingOrigin,
    unassigned_reason: Option<UnassignedReason>,
    deleted_at: Option<String>,
}

/// 指定の記録について保管した変更履歴の一覧。
#[derive(Serialize)]
pub struct HistoryRevisions {
    rows: Vec<HistoryRevisionRow>,
    time_zone: &'static str,
}

/// 通常一覧または削除済みの、確定記録を1ページ取得する。
pub fn read_history(
    path: &Path,
    before: Option<HistoryPosition>,
    deleted: bool,
) -> Result<HistoryView, &'static str> {
    let before = before.map(parse_position).transpose()?;
    let page = if deleted {
        CatalogRecording::deleted_history(path, before)
    } else {
        CatalogRecording::history(path, before)
    }
    .map_err(|_| READ_ERROR)?;
    display_page(page, read_saved_report_time_zone(path)?)
}

/// 案件への割り当てを待っている、未削除の確定記録を1ページ取得する。
pub fn read_unassigned_history(
    path: &Path,
    before: Option<HistoryPosition>,
) -> Result<HistoryView, &'static str> {
    let before = before.map(parse_position).transpose()?;
    let page = CatalogRecording::unassigned_history(path, before).map_err(|_| READ_ERROR)?;
    display_page(page, read_saved_report_time_zone(path)?)
}

/// 集計した世代と同じ確定記録を取得し、選択期間にはみ出した部分は表示から除く。
pub fn read_report_history(
    path: &Path,
    before: Option<HistoryPosition>,
    scope: &ReportDetailsScope,
) -> Result<Option<HistoryView>, &'static str> {
    let before = before.map(parse_position).transpose()?;
    let page = CatalogRecording::report_history(
        path,
        before,
        &scope.ranges,
        &scope.project_ids,
        &scope.generation,
    )
    .map_err(|_| READ_ERROR)?;
    page.map(|mut page| {
        if let Some((start, end)) = scope.ranges.bounds() {
            for record in &mut page.records {
                record.entry.started_at_utc_ms = record.entry.started_at_utc_ms.max(start);
                record.entry.ended_at_utc_ms = record.entry.ended_at_utc_ms.min(end);
            }
        }
        display_page(page, scope.time_zone)
    })
    .transpose()
}

/// 読み取った確定記録と続きの位置を既存の一覧形式へ変換する。
fn display_page(page: HistoryPage, time_zone: Tz) -> Result<HistoryView, &'static str> {
    let rows = page
        .records
        .into_iter()
        .map(|record| display_record(record, time_zone))
        .collect::<Result<_, _>>()?;
    let next = page.next.map(|position| HistoryPosition {
        started_at_utc_ms: position.started_at_utc_ms.to_string(),
        id: position.id.to_string(),
    });
    Ok(HistoryView {
        rows,
        next,
        time_zone: time_zone.name(),
    })
}

/// 画面から返ったページ位置を検証して、データベースの整数値へ戻す。
fn parse_position(position: HistoryPosition) -> Result<HistoryCursor, &'static str> {
    let started_at_utc_ms = parse_integer(&position.started_at_utc_ms)
        .filter(|at| DateTime::from_timestamp_millis(*at).is_some())
        .ok_or(CURSOR_ERROR)?;
    let id = parse_integer(&position.id)
        .filter(|id| *id > 0)
        .ok_or(CURSOR_ERROR)?;
    Ok(HistoryCursor {
        started_at_utc_ms,
        id,
    })
}

/// 画面の値を検証し、記録と変更履歴の保存が確定した後にIDを返す。
pub fn save_history(
    path: &Path,
    input: HistoryEdit,
    changed_at_utc_ms: i64,
) -> Result<SavedHistoryRecord, &'static str> {
    let zone = read_saved_report_time_zone(path)?;
    let request = match input {
        HistoryEdit::CreateManual {
            time_zone,
            started_at,
            ended_at,
            start_occurrence,
            end_occurrence,
            project_id,
            target,
        } => {
            require_display_zone(&time_zone, zone)?;
            RecordingRequest::CreateManual {
                values: recording_values(
                    parse_local_input(&started_at, zone, start_occurrence, START_TIME_ERRORS)?,
                    parse_local_input(&ended_at, zone, end_occurrence, END_TIME_ERRORS)?,
                    project_id.as_deref(),
                )?,
                target,
            }
        }
        HistoryEdit::Edit {
            id,
            expected_revision,
            time_zone,
            started_at,
            ended_at,
            start_occurrence,
            end_occurrence,
            project_id,
            target,
        } => {
            require_display_zone(&time_zone, zone)?;
            let id = parse_recording_id(&id)?;
            let expected_revision = parse_revision(&expected_revision)?;
            let previous = read_entry_for_edit(path, id, expected_revision)
                .map_err(|error| error.message())?;
            let start = edit_time(
                previous.started_at_utc_ms,
                started_at.as_deref(),
                zone,
                start_occurrence,
                START_TIME_ERRORS,
            )?;
            let end = edit_time(
                previous.ended_at_utc_ms,
                ended_at.as_deref(),
                zone,
                end_occurrence,
                END_TIME_ERRORS,
            )?;
            RecordingRequest::Edit {
                id,
                expected_revision,
                values: recording_values(start, end, project_id.as_deref())?,
                target: match target {
                    HistoryTargetEdit::Keep {} => RecordingTargetEdit::Keep,
                    HistoryTargetEdit::Replace { target } => RecordingTargetEdit::Replace(target),
                },
            }
        }
    };
    let entry = save_entry(path, request, changed_at_utc_ms).map_err(|error| error.message())?;
    Ok(SavedHistoryRecord {
        id: entry.id.to_string(),
    })
}

/// 一覧で表示した版と完全削除の確認状態を渡し、操作の確定結果を返す。
pub fn change_history_status(
    path: &Path,
    input: HistoryLifecycleChange,
    changed_at_utc_ms: i64,
) -> Result<(), &'static str> {
    let action = match input.action {
        HistoryLifecycleAction::Delete {} => RecordingLifecycleAction::Delete,
        HistoryLifecycleAction::Restore {} => RecordingLifecycleAction::Restore,
        HistoryLifecycleAction::Purge { confirmed } => {
            RecordingLifecycleAction::Purge { confirmed }
        }
    };
    change_entry_status(
        path,
        parse_recording_id(&input.id)?,
        parse_revision(&input.expected_revision)?,
        action,
        changed_at_utc_ms,
    )
    .map_err(|error| error.message())
}

/// 選んだ区間の振り分けを、各区間の変更履歴とともに確定する。
pub fn assign_history_records(
    path: &Path,
    input: HistoryAssignment,
    changed_at_utc_ms: i64,
) -> Result<(), &'static str> {
    let project_id = parse_project_id(&input.project_id)?;
    let assignments = input
        .records
        .into_iter()
        .map(|record| {
            Ok(RecordingAssignment {
                id: parse_recording_id(&record.id)?,
                expected_revision: parse_revision(&record.expected_revision)?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    assign_unassigned(path, &assignments, project_id, changed_at_utc_ms)
        .map_err(|error| error.message())
}

/// 指定した確定記録の監査履歴を、元の時刻の精度を保った表示値にする。
pub fn read_history_revisions(path: &Path, id: &str) -> Result<HistoryRevisions, &'static str> {
    let id = parse_recording_id(id)?;
    let time_zone = read_saved_report_time_zone(path)?;
    let rows = revisions(path, id)
        .map_err(|error| error.message())?
        .into_iter()
        .map(|revision| {
            Ok(HistoryRevisionRow {
                kind: revision.kind,
                changed_at: display_time(revision.changed_at_utc_ms, time_zone, AUDIT_TIME_FORMAT)?,
                before: revision
                    .before
                    .map(|entry| display_revision_value(entry, time_zone))
                    .transpose()?,
                after: display_revision_value(revision.after, time_zone)?,
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(HistoryRevisions {
        rows,
        time_zone: time_zone.name(),
    })
}

/// 記録IDを精度を保ったまま正の整数へ戻す。
fn parse_recording_id(value: &str) -> Result<i64, &'static str> {
    parse_integer(value).filter(|id| *id > 0).ok_or(ID_ERROR)
}

/// 画面が受け取った非負の編集版を、DBの整数へ戻す。
fn parse_revision(value: &str) -> Result<i64, &'static str> {
    parse_integer(value)
        .filter(|revision| *revision >= 0)
        .ok_or(REVISION_ERROR)
}

/// 案件IDを精度を保ったまま正の整数へ戻す。
fn parse_project_id(value: &str) -> Result<i64, &'static str> {
    parse_integer(value)
        .filter(|id| *id > 0)
        .ok_or(PROJECT_ERROR)
}

/// 画面の数字を正規の十進数表記で受け付ける。
fn parse_integer(value: &str) -> Option<i64> {
    value
        .parse::<i64>()
        .ok()
        .filter(|number| number.to_string() == value)
}

/// 表示中に設定が変わったときは、入力済みの時刻を別のゾーンで保存しない。
fn require_display_zone(displayed: &str, saved: Tz) -> Result<(), &'static str> {
    if displayed != saved.name() {
        return Err(ZONE_CHANGED_ERROR);
    }
    Ok(())
}

/// UTCで前後関係を確認し、開始・終了と案件を保存時に使う型へ変換する。
fn recording_values(
    started_at_utc_ms: i64,
    ended_at_utc_ms: i64,
    project_id: Option<&str>,
) -> Result<RecordingValues, &'static str> {
    if ended_at_utc_ms <= started_at_utc_ms {
        return Err(RANGE_ERROR);
    }
    let project_id = project_id.map(parse_project_id).transpose()?;
    Ok(RecordingValues {
        started_at_utc_ms,
        ended_at_utc_ms,
        project_id,
    })
}

/// 秒省略やミリ秒付きの現地時刻を検証し、時差が二通りなら選択された時刻を使う。
fn parse_local_input(
    value: &str,
    time_zone: Tz,
    occurrence: Option<LocalTimeOccurrence>,
    errors: [&'static str; 3],
) -> Result<i64, &'static str> {
    // 日時入力欄では5桁以上の正の年にも符号が付かないため、Chronoの年表記に合わせる。
    let extended_year = value
        .split_once('-')
        .is_some_and(|(year, _)| year.len() > 4 && year.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| format!("+{value}"));
    let value = extended_year.as_deref().unwrap_or(value);
    let local = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M"))
        .map_err(|_| errors[0])?;
    let nanos = local.and_utc().timestamp_subsec_nanos();
    if nanos >= 1_000_000_000 || nanos % 1_000_000 != 0 {
        return Err(errors[0]);
    }
    resolve_local_input(local, time_zone, occurrence, errors)
}

/// 出現順だけを変更する場合は、保存済みの現地時刻とミリ秒をそのまま使う。
fn edit_time(
    original_utc_ms: i64,
    input: Option<&str>,
    time_zone: Tz,
    occurrence: Option<LocalTimeOccurrence>,
    errors: [&'static str; 3],
) -> Result<i64, &'static str> {
    if let Some(value) = input {
        return parse_local_input(value, time_zone, occurrence, errors);
    }
    if occurrence.is_some() {
        let (local, _) = local_time(original_utc_ms, time_zone)?;
        return resolve_local_input(local, time_zone, occurrence, errors);
    }
    Ok(original_utc_ms)
}

/// 現地時刻の候補を列挙し、欠ける時刻や出現順が未指定の時刻を拒否する。
fn resolve_local_input(
    local: NaiveDateTime,
    time_zone: Tz,
    occurrence: Option<LocalTimeOccurrence>,
    errors: [&'static str; 3],
) -> Result<i64, &'static str> {
    match time_zone.from_local_datetime(&local) {
        LocalResult::Single(timestamp) => Ok(timestamp.timestamp_millis()),
        LocalResult::Ambiguous(earlier, later) => match occurrence {
            Some(LocalTimeOccurrence::Earlier) => Ok(earlier.timestamp_millis()),
            Some(LocalTimeOccurrence::Later) => Ok(later.timestamp_millis()),
            None => Err(errors[1]),
        },
        LocalResult::None => Err(errors[2]),
    }
}

/// 保存時の案件IDに対応する名前と、区間の実際の差から求めた時間を表示する。
fn display_record(record: HistoryRecord, time_zone: Tz) -> Result<HistoryRow, &'static str> {
    let entry = record.entry;
    if entry.target.project_id.is_some() && record.project_name.is_none() {
        return Err(READ_ERROR);
    }
    let duration_ms = entry
        .ended_at_utc_ms
        .checked_sub(entry.started_at_utc_ms)
        .filter(|duration| *duration > 0)
        .ok_or(READ_ERROR)?;
    let manual_target = editable_target(&entry)?;
    let target_key = entry
        .target
        .key
        .clone()
        .map(|key| group_target_key(entry.target.source, key));
    let (started_at_input, start_occurrence) = input_time(entry.started_at_utc_ms, time_zone)?;
    let (ended_at_input, end_occurrence) = input_time(entry.ended_at_utc_ms, time_zone)?;
    Ok(HistoryRow {
        id: entry.id.to_string(),
        project_id: entry.target.project_id.map(|id| id.to_string()),
        project_name: record.project_name,
        target: display_target(entry.target.source, entry.target.key)?,
        target_key,
        terminal_session_key: record
            .terminal_session
            .map(|session| session.as_str().to_owned()),
        source: entry.target.source,
        origin: entry.origin,
        revision: entry.revision.to_string(),
        is_edited: entry.is_edited,
        deleted_at: entry
            .deleted_at_utc_ms
            .map(|at| display_time(at, time_zone, DISPLAY_TIME_FORMAT))
            .transpose()?,
        unassigned_reason: entry.target.unassigned_reason,
        started_at: display_time(entry.started_at_utc_ms, time_zone, DISPLAY_TIME_FORMAT)?,
        ended_at: display_time(entry.ended_at_utc_ms, time_zone, DISPLAY_TIME_FORMAT)?,
        started_at_input,
        ended_at_input,
        start_occurrence,
        end_occurrence,
        duration: format_duration(duration_ms / 1_000),
        manual_target,
    })
}

/// 保存済みのキーを使い、Windowsのローカルパスでは同じドライブの表記をそろえる。
fn group_target_key(source: RecordingSource, mut key: String) -> String {
    if cfg!(windows)
        && matches!(source, RecordingSource::Vscode | RecordingSource::Terminal)
        && crate::target_rules::validate_local_path(&key)
    {
        key[..1].make_ascii_uppercase();
    }
    key
}

/// 手動記録の対象を、変更フォームで編集できる型に戻す。
fn editable_target(entry: &RecordingEntry) -> Result<Option<RuleTarget>, &'static str> {
    let Some(key) = entry
        .target
        .key
        .as_ref()
        .filter(|_| entry.origin == RecordingOrigin::Manual)
    else {
        return Ok(None);
    };
    let target = match entry.target.source {
        RecordingSource::Vscode => RuleTarget::VscodeFile { path: key.clone() },
        RecordingSource::Terminal => RuleTarget::TerminalFolder { path: key.clone() },
        RecordingSource::Chrome => {
            let (service, id) = key.split_once(':').ok_or(READ_ERROR)?;
            RuleTarget::GoogleDocument {
                service: GoogleDocumentService::from_code(service).ok_or(READ_ERROR)?,
                document_id: id.to_owned(),
            }
        }
        RecordingSource::Manual => return Err(READ_ERROR),
    };
    Ok(Some(target))
}

/// 監査で確認する時刻、所属、削除状態を操作前後で共通の形式に整える。
fn display_revision_value(
    entry: RecordingEntry,
    time_zone: Tz,
) -> Result<HistoryRevisionValue, &'static str> {
    Ok(HistoryRevisionValue {
        started_at: display_time(entry.started_at_utc_ms, time_zone, AUDIT_TIME_FORMAT)?,
        ended_at: display_time(entry.ended_at_utc_ms, time_zone, AUDIT_TIME_FORMAT)?,
        project_id: entry.target.project_id.map(|id| id.to_string()),
        target: display_target(entry.target.source, entry.target.key)?,
        source: entry.target.source,
        origin: entry.origin,
        unassigned_reason: entry.target.unassigned_reason,
        deleted_at: entry
            .deleted_at_utc_ms
            .map(|at| display_time(at, time_zone, AUDIT_TIME_FORMAT))
            .transpose()?,
    })
}

/// ローカルパスまたは、保存した種別とIDから作るGoogle文書の表示名を返す。
fn display_target(
    source: RecordingSource,
    key: Option<String>,
) -> Result<Option<String>, &'static str> {
    if source != RecordingSource::Chrome {
        return Ok(key);
    }
    let (service, id) = key
        .as_deref()
        .and_then(|key| key.split_once(':'))
        .ok_or(READ_ERROR)?;
    let label = match service {
        "docs" => "Google ドキュメント",
        "sheets" => "Google スプレッドシート",
        "slides" => "Google スライド",
        _ => return Err(READ_ERROR),
    };
    Ok(Some(format!("{label} · {id}")))
}

/// 時差の切り替えで同じ現地時刻が現れても、表示のオフセットで区別できるようにする。
fn display_time(at_utc_ms: i64, zone: Tz, format: &str) -> Result<String, &'static str> {
    let (local, offset) = local_time(at_utc_ms, zone)?;
    Ok(format!("{} {offset}", local.format(format)))
}

/// 日時の入力欄に使う現地時刻と、保存されたUTC時刻が何回目に当たるかを返す。
fn input_time(
    at_utc_ms: i64,
    zone: Tz,
) -> Result<(String, Option<LocalTimeOccurrence>), &'static str> {
    let (local, _) = local_time(at_utc_ms, zone)?;
    let occurrence = match zone.from_local_datetime(&local) {
        LocalResult::Ambiguous(earlier, _) if earlier.timestamp_millis() == at_utc_ms => {
            Some(LocalTimeOccurrence::Earlier)
        }
        LocalResult::Ambiguous(_, later) if later.timestamp_millis() == at_utc_ms => {
            Some(LocalTimeOccurrence::Later)
        }
        LocalResult::Single(_) => None,
        _ => return Err(READ_ERROR),
    };
    Ok((local.format(INPUT_TIME_FORMAT).to_string(), occurrence))
}

/// UTCの保存値を現地時刻に変換し、表現できる日付範囲を超える場合は表示しない。
fn local_time(at_utc_ms: i64, zone: Tz) -> Result<(NaiveDateTime, FixedOffset), &'static str> {
    let timestamp = DateTime::from_timestamp_millis(at_utc_ms).ok_or(READ_ERROR)?;
    let offset = timestamp.with_timezone(&zone).offset().fix();
    let local = timestamp
        .naive_utc()
        .checked_add_signed(TimeDelta::seconds(i64::from(offset.local_minus_utc())))
        .ok_or(READ_ERROR)?;
    Ok((local, offset))
}

#[cfg(test)]
mod tests {
    //! 大きな記録IDと長い区間を、表示に変換しても混同しないことを確認する。

    use super::*;
    use crate::recordings::{RecordingEntry, RecordingTarget};

    /// 24時間を越える時間と、秒未満を含む確定区間のUTC時刻を確認する。
    #[test]
    fn shows_duration_from_the_saved_interval() -> Result<(), &'static str> {
        let row = display_record(
            HistoryRecord {
                entry: RecordingEntry {
                    id: 9_007_199_254_740_993,
                    origin: RecordingOrigin::Auto,
                    revision: 0,
                    is_edited: false,
                    deleted_at_utc_ms: None,
                    target: RecordingTarget {
                        source: RecordingSource::Chrome,
                        key: Some("sheets:Example_ID".to_owned()),
                        project_id: None,
                        unassigned_reason: Some(UnassignedReason::ConflictingRules),
                    },
                    started_at_utc_ms: 999,
                    ended_at_utc_ms: 90_062_000,
                },
                project_name: None,
                terminal_session: None,
            },
            chrono_tz::Asia::Tokyo,
        )?;
        assert_eq!(row.id, "9007199254740993");
        assert_eq!(row.started_at, "1970-01-01 09:00:00 +09:00");
        assert_eq!(row.ended_at, "1970-01-02 10:01:02 +09:00");
        assert_eq!(row.started_at_input, "1970-01-01T09:00:00.999");
        assert_eq!(row.duration, "25:01:01");
        assert_eq!(
            row.target.as_deref(),
            Some("Google スプレッドシート · Example_ID")
        );
        assert_eq!(row.target_key.as_deref(), Some("sheets:Example_ID"));
        assert_eq!(
            row.unassigned_reason,
            Some(UnassignedReason::ConflictingRules)
        );
        Ok(())
    }

    /// Windowsのドライブ文字だけをそろえ、名前の大小の差を維持する。
    #[test]
    fn groups_local_targets_without_folding_file_names() {
        let key = r"c:\試験\Work.txt";
        let expected = if cfg!(windows) {
            r"C:\試験\Work.txt"
        } else {
            key
        };
        assert_eq!(
            group_target_key(RecordingSource::Vscode, key.to_owned()),
            expected
        );
    }

    /// 秒を省略した入力も保存し、編集時のUTCミリ秒を保持する。
    #[test]
    fn preserves_utc_milliseconds_from_the_form() {
        let parse =
            |value| parse_local_input(value, chrono_tz::Asia::Tokyo, None, START_TIME_ERRORS);
        assert_eq!(parse("1970-01-01T09:01"), Ok(60_000));
        assert_eq!(parse("1970-01-01T09:00:01"), Ok(1_000));
        assert_eq!(parse("1970-01-01T09:00:01.234"), Ok(1_234));
        assert_eq!(parse("1970-01-01T09:00:01.2345"), Err(START_TIME_ERRORS[0]));
        assert_eq!(parse("1970-01-01T09:00:01Z"), Err(START_TIME_ERRORS[0]));
        assert_eq!(parse("1970-01-01T09:00:60"), Err(START_TIME_ERRORS[0]));
        assert_eq!(parse("10000-01-01T09:00"), Ok(253_402_300_800_000));
    }

    /// 夏時間で同じ時刻が二つある場合と、時刻が飛んで存在しない場合を区別する。
    #[test]
    fn requires_an_explicit_occurrence_for_an_ambiguous_local_time() {
        let zone = chrono_tz::America::New_York;
        assert_eq!(
            parse_local_input("2024-11-03T01:30", zone, None, START_TIME_ERRORS),
            Err(START_TIME_ERRORS[1])
        );
        assert_eq!(
            parse_local_input(
                "2024-03-10T02:30",
                zone,
                Some(LocalTimeOccurrence::Later),
                END_TIME_ERRORS,
            ),
            Err(END_TIME_ERRORS[2])
        );
    }

    /// 同じ現地時刻で先・後を選んだ区間は、時差の分だけ離れたUTCの区間になる。
    #[test]
    fn saves_an_interval_between_two_occurrences_of_the_same_local_time()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::report_preferences::save_report_time_zone;
        use serde_json::json;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        save_report_time_zone(&path, "America/New_York")?;
        let mut input = json!({
            "kind": "create_manual",
            "time_zone": "America/New_York",
            "started_at": "2024-11-03T01:30:14.789",
            "ended_at": "2024-11-03T01:30:14.789",
            "start_occurrence": "later",
            "end_occurrence": "earlier",
        });
        assert_eq!(
            save_history(&path, serde_json::from_value(input.clone())?, 0).err(),
            Some(RANGE_ERROR)
        );
        input["start_occurrence"] = json!("earlier");
        input["end_occurrence"] = json!("later");
        save_history(&path, serde_json::from_value(input)?, 0)?;
        let entries = CatalogRecording::list(&path)?;
        assert_eq!(entries.len(), 1);
        let start = DateTime::parse_from_rfc3339("2024-11-03T05:30:14.789Z")?.timestamp_millis();
        let end = DateTime::parse_from_rfc3339("2024-11-03T06:30:14.789Z")?.timestamp_millis();
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (start, end)
        );
        assert_eq!(entries[0].origin, RecordingOrigin::Manual);
        Ok(())
    }

    /// 同じ現地時刻の出現順だけを変更し、編集していない端点と両端のミリ秒を保持する。
    #[test]
    fn changes_only_the_occurrence_of_a_saved_local_time() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::report_preferences::save_report_time_zone;
        use serde_json::json;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        save_report_time_zone(&path, "America/New_York")?;
        let saved = save_history(
            &path,
            serde_json::from_value(json!({
                "kind": "create_manual",
                "time_zone": "America/New_York",
                "started_at": "2024-11-03T01:10:14.789",
                "ended_at": "2024-11-03T01:30:20.456",
                "start_occurrence": "earlier",
                "end_occurrence": "later",
            }))?,
            0,
        )?;
        let original = read_history(&path, None, false)?;
        let row = &original.rows[0];
        assert_eq!(row.start_occurrence, Some(LocalTimeOccurrence::Earlier));
        assert_eq!(row.end_occurrence, Some(LocalTimeOccurrence::Later));

        let mut request = json!({
            "kind": "edit", "id": saved.id, "expected_revision": row.revision,
            "time_zone": "America/New_York", "started_at": null, "ended_at": null,
            "start_occurrence": "later", "target": { "kind": "keep" }
        });
        save_history(&path, serde_json::from_value(request.clone())?, 1_000)?;
        let updated = read_history(&path, None, false)?;
        let current = &updated.rows[0];
        assert_eq!(current.started_at_input, row.started_at_input);
        assert_eq!(current.ended_at_input, row.ended_at_input);
        assert_eq!(current.start_occurrence, Some(LocalTimeOccurrence::Later));
        assert_eq!(current.end_occurrence, Some(LocalTimeOccurrence::Later));
        let entries = CatalogRecording::list(&path)?;
        assert_eq!(
            entries[0].started_at_utc_ms,
            DateTime::parse_from_rfc3339("2024-11-03T06:10:14.789Z")?.timestamp_millis(),
        );
        assert_eq!(
            entries[0].ended_at_utc_ms,
            DateTime::parse_from_rfc3339("2024-11-03T06:30:20.456Z")?.timestamp_millis(),
        );
        request["expected_revision"] = json!(current.revision);
        request["start_occurrence"] = serde_json::Value::Null;
        request["end_occurrence"] = json!("earlier");
        assert_eq!(
            save_history(&path, serde_json::from_value(request)?, 2_000).err(),
            Some(RANGE_ERROR),
        );
        Ok(())
    }

    /// 集計と同じ半開期間・案件の確定行だけを、元の時刻とIDでページングする。
    #[test]
    fn reports_paginated_intervals_for_the_same_confirmed_generation()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::projects::{ProjectCatalog, ProjectInput, ProjectStatus};
        use crate::report_catalog::{ReportInput, generate_catalog_report_with_details};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let mut project = |name: &str| {
            catalog.save_project(ProjectInput {
                id: None,
                name: name.to_owned(),
                status: ProjectStatus::Finished,
                tracking_enabled: false,
            })
        };
        let a = project("架空のA")?.id;
        let b = project("架空のB")?.id;
        let c = project("架空のC")?.id;
        drop(catalog);
        let start = DateTime::parse_from_rfc3339("2024-11-03T04:00:00Z")?.timestamp_millis();
        let end = DateTime::parse_from_rfc3339("2024-11-04T05:00:00Z")?.timestamp_millis();
        let manual = |project_id, from, to| {
            save_entry(
                &path,
                RecordingRequest::CreateManual {
                    values: RecordingValues {
                        started_at_utc_ms: from,
                        ended_at_utc_ms: to,
                        project_id,
                    },
                    target: None,
                },
                to,
            )
        };
        let first = manual(Some(a), start - 1_000, start + 1_500)?;
        let last = manual(Some(b), end - 2_500, end + 1_000)?;
        let tied: Vec<_> = (0..50)
            .map(|_| manual(Some(a), start + 50_000, start + 60_000))
            .collect::<Result<_, _>>()?;
        manual(Some(a), start - 10_000, start)?;
        manual(Some(b), end, end + 10_000)?;
        manual(Some(c), start, end)?;
        manual(None, start, end)?;
        let deleted = manual(Some(a), start, end)?;
        change_entry_status(
            &path,
            deleted.id,
            deleted.revision,
            RecordingLifecycleAction::Delete,
            end,
        )?;
        let input = ReportInput {
            from_date: "2024-11-03".to_owned(),
            through_date: "2024-11-03".to_owned(),
            time_zone: "America/New_York".to_owned(),
            project_ids: vec![a.to_string(), b.to_string()],
        };
        let (report, scope) = generate_catalog_report_with_details(&path, &input)?;
        assert_eq!(report.unassigned_count, 1);
        let mut recorder = CatalogRecording::open(&path)?;
        recorder.begin(
            &RecordingTarget {
                source: RecordingSource::Chrome,
                key: Some("docs:Example_A".into()),
                project_id: Some(a),
                unassigned_reason: None,
            },
            start + 70_000,
        )?;
        recorder.checkpoint(start + 72_000)?;
        let page = read_report_history(&path, None, &scope)?.ok_or("集計世代が見つかりません。")?;
        assert_eq!(page.rows.len(), 50);
        assert_eq!(page.time_zone, "America/New_York");
        assert_eq!(page.rows[0].id, last.id.to_string());
        assert_eq!(page.rows[0].ended_at, "2024-11-04 00:00:00 -05:00");
        let before = page.next.ok_or("区間明細の続きがありません。")?;
        assert_eq!(before.id, tied[1].id.to_string());
        let next = read_report_history(&path, Some(before), &scope)?
            .ok_or("区間明細の続きがありません。")?;
        assert_eq!(next.rows.len(), 2);
        assert_eq!(next.rows[0].id, tied[0].id.to_string());
        assert_eq!(next.rows[1].id, first.id.to_string());
        assert_eq!(next.rows[1].started_at, "2024-11-03 00:00:00 -04:00");
        assert_eq!(next.rows[1].duration, "00:00:01");
        assert!(next.next.is_none());
        assert!(CatalogRecording::list(&path)?.contains(&first));
        recorder.finish_at_checkpoint()?;
        assert!(read_report_history(&path, None, &scope)?.is_none());
        Ok(())
    }

    /// 変更していない夏時間境界の両端は、画面上の順序にかかわらず元のUTC値を保持する。
    #[test]
    fn preserves_an_existing_interval_across_a_repeated_hour()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::projects::{ProjectCatalog, ProjectInput, ProjectStatus};
        use crate::report_preferences::save_report_time_zone;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "架空案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        drop(catalog);
        save_report_time_zone(&path, "America/New_York")?;
        let start = DateTime::parse_from_rfc3339("2024-11-03T05:30:14.789Z")?.timestamp_millis();
        let end = DateTime::parse_from_rfc3339("2024-11-03T06:15:20.456Z")?.timestamp_millis();
        let mut recording = CatalogRecording::open(&path)?;
        recording.begin(
            &RecordingTarget {
                source: RecordingSource::Terminal,
                key: None,
                project_id: None,
                unassigned_reason: Some(UnassignedReason::UnconfirmedDirectory),
            },
            start,
        )?;
        recording.checkpoint(end)?;
        recording.finish_at_checkpoint()?;
        drop(recording);

        let page = read_unassigned_history(&path, None)?;
        assert_eq!(page.time_zone, "America/New_York");
        let row = page
            .rows
            .first()
            .ok_or("試験記録を確認できませんでした。")?;
        assert_eq!(row.started_at, "2024-11-03 01:30:14 -04:00");
        assert_eq!(row.ended_at, "2024-11-03 01:15:20 -05:00");
        assert_eq!(row.started_at_input, "2024-11-03T01:30:14.789");
        assert_eq!(row.ended_at_input, "2024-11-03T01:15:20.456");
        let id = row.id.clone();
        let saved = save_history(
            &path,
            HistoryEdit::Edit {
                id: id.clone(),
                expected_revision: row.revision.clone(),
                time_zone: page.time_zone.to_owned(),
                started_at: None,
                ended_at: None,
                start_occurrence: None,
                end_occurrence: None,
                project_id: Some(project.id.to_string()),
                target: HistoryTargetEdit::Keep {},
            },
            end + 1_000,
        )?;
        assert_eq!(saved.id, id);
        let entries = CatalogRecording::list(&path)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (start, end)
        );
        assert_eq!(entries[0].origin, RecordingOrigin::Auto);
        assert_eq!(entries[0].target.source, RecordingSource::Terminal);
        assert_eq!(entries[0].target.project_id, Some(project.id));
        let changes = read_history_revisions(&path, &id)?;
        assert_eq!(changes.time_zone, "America/New_York");
        let change = changes
            .rows
            .first()
            .ok_or("試験記録の変更履歴を確認できませんでした。")?;
        assert_eq!(change.changed_at, "2024-11-03 01:15:21.456 -05:00");
        assert_eq!(change.after.started_at, "2024-11-03 01:30:14.789 -04:00");
        assert_eq!(change.after.ended_at, "2024-11-03 01:15:20.456 -05:00");

        let new_end = DateTime::parse_from_rfc3339("2024-11-03T06:25:20.457Z")?.timestamp_millis();
        save_history(
            &path,
            HistoryEdit::Edit {
                id: id.clone(),
                expected_revision: entries[0].revision.to_string(),
                time_zone: "America/New_York".to_owned(),
                started_at: None,
                ended_at: Some("2024-11-03T01:25:20.457".to_owned()),
                start_occurrence: None,
                end_occurrence: Some(LocalTimeOccurrence::Later),
                project_id: Some(project.id.to_string()),
                target: HistoryTargetEdit::Keep {},
            },
            end + 2_000,
        )?;
        let entries = CatalogRecording::list(&path)?;
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (start, new_end)
        );

        save_report_time_zone(&path, "Asia/Tokyo")?;
        assert_eq!(
            save_history(
                &path,
                HistoryEdit::Edit {
                    id,
                    expected_revision: entries[0].revision.to_string(),
                    time_zone: "America/New_York".to_owned(),
                    started_at: None,
                    ended_at: None,
                    start_occurrence: None,
                    end_occurrence: None,
                    project_id: None,
                    target: HistoryTargetEdit::Keep {},
                },
                end + 3_000,
            )
            .err(),
            Some(ZONE_CHANGED_ERROR)
        );
        assert_eq!(CatalogRecording::list(&path)?, entries);
        Ok(())
    }

    /// 新規記録は保存設定を使い、削除後も表示する時刻だけを設定に合わせる。
    #[test]
    fn creates_and_lists_deleted_records_in_the_saved_zone()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::report_preferences::save_report_time_zone;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        assert!(read_history(&path, None, false)?.rows.is_empty());
        assert!(!path.exists());
        save_report_time_zone(&path, "Asia/Tokyo")?;
        let saved = save_history(
            &path,
            HistoryEdit::CreateManual {
                time_zone: "Asia/Tokyo".to_owned(),
                started_at: "1970-01-01T09:00:00.125".to_owned(),
                ended_at: "1970-01-01T09:00:01.250".to_owned(),
                start_occurrence: None,
                end_occurrence: None,
                project_id: None,
                target: None,
            },
            2_000,
        )?;
        let rows = read_history(&path, None, false)?.rows;
        let row = rows.first().ok_or("試験記録を確認できませんでした。")?;
        assert_eq!(row.started_at, "1970-01-01 09:00:00 +09:00");
        assert_eq!(row.ended_at_input, "1970-01-01T09:00:01.250");
        change_history_status(
            &path,
            HistoryLifecycleChange {
                id: saved.id,
                expected_revision: row.revision.clone(),
                action: HistoryLifecycleAction::Delete {},
            },
            3_000,
        )?;
        let page = read_history(&path, None, true)?;
        assert_eq!(page.time_zone, "Asia/Tokyo");
        let deleted = page
            .rows
            .first()
            .ok_or("試験記録を確認できませんでした。")?;
        assert_eq!(
            deleted.deleted_at.as_deref(),
            Some("1970-01-01 09:00:03 +09:00")
        );
        assert_eq!(deleted.origin, RecordingOrigin::Manual);
        assert!(read_history(&path, None, false)?.rows.is_empty());
        Ok(())
    }

    /// 完全削除の入力では確認値を必須とし、画面から指定された値をそのまま受け取る。
    #[test]
    fn parses_only_explicit_purge_confirmation() -> Result<(), serde_json::Error> {
        let input: HistoryLifecycleChange = serde_json::from_str(
            r#"{"id":"1","expected_revision":"2","action":{"kind":"purge","confirmed":true}}"#,
        )?;
        assert!(matches!(
            input.action,
            HistoryLifecycleAction::Purge { confirmed: true }
        ));
        for action in [
            r#"{"kind":"purge"}"#,
            r#"{"kind":"purge","confirmed":"true"}"#,
        ] {
            let request = format!(r#"{{"id":"1","expected_revision":"2","action":{action}}}"#);
            assert!(serde_json::from_str::<HistoryLifecycleChange>(&request).is_err());
        }
        Ok(())
    }

    /// ページ位置を丸めずに復元し、不正な表記は一覧の先頭として扱わない。
    #[test]
    fn parses_only_canonical_positions() -> Result<(), &'static str> {
        assert_eq!(
            parse_position(HistoryPosition {
                started_at_utc_ms: "0".to_owned(),
                id: "9007199254740993".to_owned(),
            })?,
            HistoryCursor {
                started_at_utc_ms: 0,
                id: 9_007_199_254_740_993
            }
        );
        for (started_at, id) in [
            ("0", "0"),
            ("0", "01"),
            ("+1", "1"),
            ("9223372036854775807", "1"),
        ] {
            assert_eq!(
                parse_position(HistoryPosition {
                    started_at_utc_ms: started_at.to_owned(),
                    id: id.to_owned(),
                }),
                Err(CURSOR_ERROR)
            );
        }
        Ok(())
    }
}

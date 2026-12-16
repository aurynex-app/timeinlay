//! 画面と共通の集計結果を、期間の要約CSVとして保存する。

use std::borrow::Cow;
use std::io::{ErrorKind, Write};
use std::path::Path;

use crate::report::Report;

/// 保存先と同じフォルダーに CSV を準備し、既存ファイルを上書きせずに保存する。
pub fn export_csv_new(path: &Path, report: &Report) -> Result<(), &'static str> {
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .ok_or("CSV の保存先フォルダーを選んでください。")?;
    let save_error = "CSV を保存できませんでした。保存先と空き容量を確認してください。";
    let mut temporary = tempfile::NamedTempFile::new_in(folder).map_err(|_| save_error)?;
    write_csv(temporary.as_file_mut(), report).map_err(|_| save_error)?;
    temporary.as_file().sync_all().map_err(|_| save_error)?;
    temporary.persist_noclobber(path).map_err(|error| {
        if error.error.kind() == ErrorKind::AlreadyExists {
            "同じ名前のファイルがあります。別の名前を選んでください。"
        } else {
            save_error
        }
    })?;
    Ok(())
}

/// 画面と同じ表示値から、案件別工数と実作業時間の期間要約だけを書く。
fn write_csv(mut output: impl Write, report: &Report) -> csv::Result<()> {
    // 表計算ソフトで直接開いたときに、見出しや案件名をUTF-8で読み取れるようにする。
    output.write_all(b"\xEF\xBB\xBF")?;
    let mut writer = csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(output);
    writer.write_record([
        "開始日",
        "終了日",
        "タイムゾーン",
        "集計区分",
        "案件",
        "時間",
    ])?;
    for project in &report.projects {
        let name = text_cell(&project.name);
        writer.write_record([
            &report.from_date,
            &report.through_date,
            &report.time_zone,
            "案件別工数",
            name.as_ref(),
            &project.time,
        ])?;
    }
    writer.write_record([
        &report.from_date,
        &report.through_date,
        &report.time_zone,
        "実作業時間",
        "",
        &report.actual_time,
    ])?;
    writer.flush()?;
    Ok(())
}

/// 案件名の先頭が数式と解釈され得るときは、テキストとして扱う接頭辞を加える。
fn text_cell(name: &str) -> Cow<'_, str> {
    if matches!(name.chars().next(), Some('\t' | '\r' | '\n'))
        || matches!(
            name.trim_start().chars().next(),
            Some('=' | '+' | '-' | '@' | '＝' | '＋' | '－' | '＠')
        )
    {
        Cow::Owned(format!("'{name}"))
    } else {
        Cow::Borrowed(name)
    }
}

#[cfg(test)]
mod tests {
    //! CSVの文字列セルの扱いを、架空の案件名で確認する。

    use crate::report_fixture::generate_fixture_report;

    use super::*;

    /// 数式のような名前や引用符・改行を含む名前が1つの文字列セルになることを確認する。
    #[test]
    fn export_keeps_a_formula_like_project_name_in_one_cell()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut report = generate_fixture_report()?;
        report.projects[0].name = "  =1+1,\"試験\"\n次の行".to_owned();
        let mut bytes = Vec::new();
        write_csv(&mut bytes, &report)?;
        let mut reader = csv::Reader::from_reader(bytes.as_slice());
        let first = reader.records().next().ok_or("案件の行がありません。")??;
        assert_eq!(first.get(4), Some("'  =1+1,\"試験\"\n次の行"));
        Ok(())
    }
}

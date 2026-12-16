//! 架空の前面観測を案件DBに流し、設定変更と確定済み記録を照合する。

use std::path::{MAIN_SEPARATOR, Path};
use std::process::Command;

use timeinlay_prototype::projects::{
    ProjectCatalog, ProjectInput, ProjectStatus, RuleInput, RuleTarget,
};
use timeinlay_prototype::recordings::{CatalogRecording, RecordingOrigin, RecordingSource};
use timeinlay_prototype::target_rules::RuleObservation;
use timeinlay_prototype::tracking::Tracker;

/// 同じファイルの所属が変わっても、以前の確定記録と観測の空白を変更しない。
#[test]
fn saves_the_assignment_of_each_confirmed_interval() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("timeinlay.sqlite3");
    let mut catalog = ProjectCatalog::open(&path)?;
    let parent = directory
        .path()
        .to_str()
        .ok_or("試験用フォルダーのパスを取得できませんでした。")?;
    let file = format!("{parent}{MAIN_SEPARATOR}catalog-only-A.txt");
    let first = catalog.save_project(ProjectInput {
        id: None,
        name: "親フォルダー".to_owned(),
        status: ProjectStatus::Ongoing,
        tracking_enabled: true,
    })?;
    let second = catalog.save_project(ProjectInput {
        id: None,
        name: "ファイルだけ".to_owned(),
        status: ProjectStatus::Finished,
        tracking_enabled: false,
    })?;
    catalog.save_rule(RuleInput {
        id: None,
        project_id: first.id,
        target: RuleTarget::VscodeFolder {
            path: parent.to_owned(),
        },
    })?;

    let sample = RuleObservation::VscodeFile(Path::new(&file));
    let mut tracker = Tracker::new_catalog(CatalogRecording::open(&path)?);
    tracker.observe_catalog(1_000, sample, true)?;
    tracker.observe_catalog(1_500, sample, true)?;
    tracker.observe_catalog(2_600, sample, false)?;
    assert!(CatalogRecording::list(&path)?.is_empty());

    let exact = catalog.save_rule(RuleInput {
        id: None,
        project_id: second.id,
        target: RuleTarget::VscodeFile { path: file.clone() },
    })?;
    tracker.observe_catalog(3_000, sample, true)?;
    tracker.observe_catalog(3_500, sample, true)?;
    assert_eq!(CatalogRecording::list(&path)?.len(), 1);
    catalog.save_project(ProjectInput {
        id: Some(second.id),
        name: second.name,
        status: ProjectStatus::Finished,
        tracking_enabled: true,
    })?;
    tracker.observe_catalog(4_000, sample, true)?;
    tracker.observe_catalog(4_500, sample, false)?;
    tracker.observe_catalog(5_000, sample, true)?;
    tracker.observe_catalog(6_200, sample, false)?;
    catalog.remove_rule(exact.id)?;
    tracker.observe_catalog(6_600, sample, true)?;
    tracker.disconnect()?;
    drop(tracker);

    let entries = CatalogRecording::list(&path)?;
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0].id, entries[1].id);
    assert_eq!(
        entries
            .iter()
            .map(|entry| (
                entry.target.project_id,
                entry.started_at_utc_ms,
                entry.ended_at_utc_ms,
            ))
            .collect::<Vec<_>>(),
        [
            (Some(first.id), 1_500, 2_600),
            (Some(second.id), 5_000, 6_200),
        ]
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry.target.source == RecordingSource::Vscode
                && entry.target.key.as_deref() == Some(&file)
                && entry.target.unassigned_reason.is_none())
    );

    let listed = Command::new(env!("CARGO_BIN_EXE_timeinlay-prototype"))
        .arg("list-catalog-records")
        .arg(&path)
        .output()?;
    assert!(listed.status.success());
    let output = String::from_utf8(listed.stdout)?;
    assert!(output.contains(&format!("\t{}\tVS Code\t1500\t2600", first.id)));
    assert!(output.contains(&format!("\t{}\tVS Code\t5000\t6200", second.id)));
    assert!(!output.contains("catalog-only-A.txt"));
    Ok(())
}

/// 同じプロジェクトの作業フォルダーからファイルに移ると、各絶対パスで別区間を保存する。
#[test]
fn records_vscode_workspace_and_file_as_separate_intervals()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("timeinlay.sqlite3");
    let folder = directory.path().join("作業");
    let file = folder.join("a.txt");
    std::fs::create_dir(&folder)?;
    std::fs::write(&file, [])?;
    let mut catalog = ProjectCatalog::open(&path)?;
    let project = catalog.save_project(ProjectInput {
        id: None,
        name: "作業フォルダー".to_owned(),
        status: ProjectStatus::Ongoing,
        tracking_enabled: true,
    })?;
    catalog.save_rule(RuleInput {
        id: None,
        project_id: project.id,
        target: RuleTarget::VscodeFolder {
            path: folder
                .to_str()
                .ok_or("試験用フォルダーのパスを取得できませんでした。")?
                .to_owned(),
        },
    })?;

    let mut tracker = Tracker::new_catalog(CatalogRecording::open(&path)?);
    let workspace = RuleObservation::VscodeWorkspace(&folder);
    let editor = RuleObservation::VscodeFile(&file);
    for (time, observation, fresh) in [
        (1_000, workspace, false),
        (1_500, workspace, true),
        (2_600, workspace, false),
        (3_000, editor, true),
        (3_500, editor, false),
        (4_000, editor, true),
        (5_200, editor, false),
        (5_600, RuleObservation::Unavailable, false),
    ] {
        tracker.observe_catalog(time, observation, fresh)?;
    }
    let entries = CatalogRecording::list(&path)?;
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0].id, entries[1].id);
    for (entry, key, start, end) in [
        (&entries[0], &folder, 1_500, 2_600),
        (&entries[1], &file, 4_000, 5_200),
    ] {
        assert_eq!(entry.origin, RecordingOrigin::Auto);
        assert_eq!(entry.target.project_id, Some(project.id));
        assert_eq!(entry.target.source, RecordingSource::Vscode);
        assert_eq!(entry.target.key.as_deref(), key.to_str());
        assert_eq!(entry.started_at_utc_ms, start);
        assert_eq!(entry.ended_at_utc_ms, end);
    }
    Ok(())
}

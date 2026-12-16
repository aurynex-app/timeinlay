//! OS連携が確認した作業対象と登録ルールを照合し、前面作業の計測先を判定する。

use std::ffi::OsStr;
use std::path::{MAIN_SEPARATOR, Path};

use crate::projects::{Project, RuleTarget, TargetRule};
use crate::storage::GoogleDocument;

const PATH_SEPARATOR: u8 = MAIN_SEPARATOR as u8;

/// OSが確認した作業対象と、対象または観測の確度を表す。
#[derive(Clone, Copy, Debug)]
pub enum RuleObservation<'a> {
    VscodeFile(&'a Path),
    /// 前面の VS Code で確認した作業フォルダーの絶対パス。
    VscodeWorkspace(&'a Path),
    TerminalDirectory(&'a Path),
    GoogleDocument(&'a GoogleDocument),
    TerminalDirectoryUnknown,
    Outside,
    Unavailable,
}

/// 照合した案件IDか、自動計測を開始するかどうかの根拠を表す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleResolution {
    Project(i64),
    Disabled,
    Unclassified,
    Outside,
    Unavailable,
}

/// 完全一致をフォルダーより優先し、フォルダー間は階層の深さで順位を決める。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchRank {
    Folder(usize),
    Exact,
}

/// 前面作業に合う最上位ルールを選び、案件が決まった時点で計測設定を適用する。
pub fn resolve(
    projects: &[Project],
    rules: &[TargetRule],
    observation: RuleObservation<'_>,
) -> RuleResolution {
    match observation {
        RuleObservation::Outside => return RuleResolution::Outside,
        RuleObservation::Unavailable => return RuleResolution::Unavailable,
        RuleObservation::TerminalDirectoryUnknown => return RuleResolution::Unclassified,
        RuleObservation::VscodeFile(path)
        | RuleObservation::VscodeWorkspace(path)
        | RuleObservation::TerminalDirectory(path)
            if !is_native_path(path.as_os_str()) =>
        {
            return RuleResolution::Unavailable;
        }
        _ => {}
    }

    let mut best = None;
    let mut ambiguous = false;
    for rule in rules {
        let Some(rank) = match_rank(observation, &rule.target) else {
            continue;
        };
        match best {
            Some((best_rank, _)) if rank < best_rank => {}
            Some((best_rank, project_id)) if rank == best_rank => {
                ambiguous |= rule.project_id != project_id;
            }
            _ => {
                best = Some((rank, rule.project_id));
                ambiguous = false;
            }
        }
    }

    let Some((_, project_id)) = best else {
        return RuleResolution::Outside;
    };
    if ambiguous {
        return RuleResolution::Unclassified;
    }
    match projects.iter().find(|project| project.id == project_id) {
        Some(project) if project.tracking_enabled => RuleResolution::Project(project_id),
        Some(_) => RuleResolution::Disabled,
        None => RuleResolution::Unavailable,
    }
}

/// ソースの種類が一致し、確認済みのパスまたは文書IDが合うルールにだけ順位を付ける。
fn match_rank(observation: RuleObservation<'_>, target: &RuleTarget) -> Option<MatchRank> {
    match (observation, target) {
        (RuleObservation::VscodeFile(observed), RuleTarget::VscodeFile { path })
            if same_native_path(observed.as_os_str(), OsStr::new(path)) =>
        {
            Some(MatchRank::Exact)
        }
        (RuleObservation::VscodeFile(observed), RuleTarget::VscodeFolder { path })
            if !same_native_path(observed.as_os_str(), OsStr::new(path)) =>
        {
            folder_rank(path, observed)
        }
        (RuleObservation::VscodeWorkspace(observed), RuleTarget::VscodeFolder { path })
        | (RuleObservation::TerminalDirectory(observed), RuleTarget::TerminalFolder { path }) => {
            folder_rank(path, observed)
        }
        (
            RuleObservation::GoogleDocument(observed),
            RuleTarget::GoogleDocument {
                service,
                document_id,
            },
        ) if observed.service() == *service && observed.document_id() == document_id => {
            Some(MatchRank::Exact)
        }
        _ => None,
    }
}

/// 確認済みのパスを比較し、Windowsのドライブ文字の大小だけは同じルートとして扱う。
fn same_native_path(left: &OsStr, right: &OsStr) -> bool {
    native_path_identity(left) == native_path_identity(right)
}

/// 対応するドライブ文字と残りのパスを分け、名前の表記はそのまま保つ。
fn native_path_identity(path: &OsStr) -> (Option<u8>, &[u8]) {
    let bytes = path.as_encoded_bytes();
    if cfg!(windows)
        && let Some(tail) = after_root(bytes)
    {
        return (Some(bytes[0].to_ascii_uppercase()), tail);
    }
    (None, bytes)
}

/// 同じ対象に同じ優先順位で一致する登録ルールを、画面で照合するための値を返す。
pub fn same_rank_target_key(target: &RuleTarget) -> String {
    let (kind, path) = match target {
        RuleTarget::VscodeFile { path } => ("vscode_file", path),
        RuleTarget::VscodeFolder { path } => ("vscode_folder", path),
        RuleTarget::TerminalFolder { path } => ("terminal_folder", path),
        RuleTarget::GoogleDocument {
            service,
            document_id,
        } => {
            return format!("google_document:{}:{document_id}", service.as_str());
        }
    };
    match native_path_identity(OsStr::new(path)).0 {
        Some(drive) => format!("{kind}:{}{}", char::from(drive), &path[1..]),
        None => format!("{kind}:{path}"),
    }
}

/// フォルダーの各要素を、確認した対象の先頭から厳密に比較する。
fn folder_rank(folder: &str, observed: &Path) -> Option<MatchRank> {
    let folder = OsStr::new(folder);
    if !is_native_path(folder) {
        return None;
    }
    let mut target_parts = path_components(observed.as_os_str());
    let mut depth = 0;
    for component in path_components(folder) {
        let target_component = target_parts.next()?;
        if !same_path_component(component, target_component, depth) {
            return None;
        }
        depth += 1;
    }
    Some(MatchRank::Folder(depth))
}

/// Windowsの先頭のドライブだけを同じルートとして扱い、名前は元の表記で比較する。
fn same_path_component(left: &[u8], right: &[u8], depth: usize) -> bool {
    if cfg!(windows) && depth == 0 {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// 確認済みのパスを要素に分け、ドライブ文字と名前の元の表記を保持する。
fn path_components(path: &OsStr) -> impl Iterator<Item = &[u8]> {
    path.as_encoded_bytes()
        .split(|&byte| byte == PATH_SEPARATOR)
        .filter(|part| !part.is_empty())
}

/// 登録に使うローカルの絶対パスの表記を確認する。実ファイルの同一性はOS連携で照合する。
pub fn validate_local_path(path: &str) -> bool {
    is_native_path(OsStr::new(path))
}

/// OSの正規化で読み替えられる表記を除き、確認済みの要素として比較できるかを調べる。
fn is_native_path(path: &OsStr) -> bool {
    let Some(tail) = after_root(path.as_encoded_bytes()) else {
        return false;
    };
    tail.is_empty()
        || tail
            .split(|&byte| byte == PATH_SEPARATOR)
            .all(valid_component)
}

/// 通常のローカルドライブのルートに続く部分を取り出す。
#[cfg(windows)]
fn after_root(path: &[u8]) -> Option<&[u8]> {
    let [drive, b':', b'\\', tail @ ..] = path else {
        return None;
    };
    drive.is_ascii_alphabetic().then_some(tail)
}

/// POSIXのルートに続く部分を取り出す。
#[cfg(not(windows))]
fn after_root(path: &[u8]) -> Option<&[u8]> {
    path.strip_prefix(b"/")
}

/// Windowsが別のパスやデバイスとして解釈しない通常の名前だけを受け付ける。
#[cfg(windows)]
fn valid_component(component: &[u8]) -> bool {
    if component.is_empty()
        || matches!(component.last(), Some(b' ' | b'.'))
        || component.iter().any(|&byte| {
            byte < 32 || matches!(byte, b'<' | b'>' | b':' | b'"' | b'/' | b'|' | b'?' | b'*')
        })
    {
        return false;
    }
    let Some(stem) = component.split(|&byte| byte == b'.').next() else {
        return false;
    };
    !is_windows_device_name(stem.trim_ascii_end())
}

/// 拡張子が付いた場合もWindowsが予約するDOSデバイス名を判別する。
#[cfg(windows)]
fn is_windows_device_name(stem: &[u8]) -> bool {
    const DEVICES: [&[u8]; 6] = [b"CON", b"PRN", b"AUX", b"NUL", b"CONIN$", b"CONOUT$"];
    if DEVICES.iter().any(|name| stem.eq_ignore_ascii_case(name)) {
        return true;
    }
    let Some((prefix, suffix)) = stem.split_at_checked(3) else {
        return false;
    };
    (prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT"))
        && matches!(
            suffix,
            [b'1'..=b'9'] | b"\xc2\xb9" | b"\xc2\xb2" | b"\xc2\xb3"
        )
}

/// POSIXで空欄、NUL、現在と親を表す名前を除く。
#[cfg(not(windows))]
fn valid_component(component: &[u8]) -> bool {
    !matches!(component, b"" | b"." | b"..") && !component.contains(&0)
}

#[cfg(test)]
mod tests {
    //! 登録と照合で、対象の種類や表記の違いと優先順位が保たれることを確認する。

    use std::path::PathBuf;

    use crate::projects::ProjectStatus;
    use crate::storage::GoogleDocumentService;

    use super::*;

    /// 試験用の階層を実行OSの絶対パスとして組み立てる。
    fn local_path(parts: &[&str]) -> String {
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        let mut path = PathBuf::from(root);
        path.extend(parts);
        path.into_os_string()
            .into_string()
            .expect("試験用パスを組み立てられませんでした。")
    }

    /// 計測可否と終了状態を独立に指定できる案件を用意する。
    fn project(id: i64, status: ProjectStatus, tracking_enabled: bool) -> Project {
        Project {
            id,
            name: format!("架空案件{id}"),
            status,
            tracking_enabled,
        }
    }

    /// 試験用の対象を指定の案件に結び付ける。
    fn rule(id: i64, project_id: i64, target: RuleTarget) -> TargetRule {
        TargetRule {
            id,
            project_id,
            target,
        }
    }

    /// 別の種類、フォルダーの親子、Google文書の種別とIDの違いで案内を誤表示しない。
    #[test]
    fn same_rank_key_requires_the_same_kind_and_identity() {
        let parent = local_path(&["Parent"]);
        let child = local_path(&["Parent", "Child"]);
        let folder = RuleTarget::VscodeFolder {
            path: parent.clone(),
        };
        for other in [
            RuleTarget::VscodeFolder { path: child },
            RuleTarget::VscodeFile {
                path: parent.clone(),
            },
            RuleTarget::TerminalFolder { path: parent },
        ] {
            assert_ne!(same_rank_target_key(&folder), same_rank_target_key(&other));
        }

        let original = RuleTarget::GoogleDocument {
            service: GoogleDocumentService::Docs,
            document_id: "Example_ID".to_owned(),
        };
        for (service, document_id) in [
            (GoogleDocumentService::Sheets, "Example_ID"),
            (GoogleDocumentService::Docs, "example_id"),
        ] {
            assert_ne!(
                same_rank_target_key(&original),
                same_rank_target_key(&RuleTarget::GoogleDocument {
                    service,
                    document_id: document_id.to_owned(),
                }),
            );
        }
    }

    /// Windowsではドライブ文字の大小だけを同じ優先順位のパスとして照合する。
    #[cfg(windows)]
    #[test]
    fn same_rank_key_follows_native_drive_letter_comparison() {
        let make_rules: [fn(String) -> RuleTarget; 3] = [
            |path: String| RuleTarget::VscodeFile { path },
            |path: String| RuleTarget::VscodeFolder { path },
            |path: String| RuleTarget::TerminalFolder { path },
        ];
        for make_rule in make_rules {
            let original = same_rank_target_key(&make_rule(r"C:\Example\Name".to_owned()));
            assert_eq!(
                original,
                same_rank_target_key(&make_rule(r"c:\Example\Name".to_owned()))
            );
            assert_ne!(
                original,
                same_rank_target_key(&make_rule(r"C:\Example\name".to_owned()))
            );
            assert_ne!(
                original,
                same_rank_target_key(&make_rule(r"D:\Example\Name".to_owned()))
            );
        }
    }

    /// 一番深いフォルダーを優先し、完全一致の案件がオフなら次順位へ進まない。
    #[test]
    fn prioritizes_exact_matches_and_applies_only_the_winners_setting() {
        let projects = [
            project(1, ProjectStatus::Ongoing, true),
            project(2, ProjectStatus::Finished, true),
            project(3, ProjectStatus::Ongoing, false),
        ];
        let file = local_path(&["作業", "内側", "a.txt"]);
        let rules = [
            rule(
                1,
                2,
                RuleTarget::VscodeFolder {
                    path: local_path(&["作業", "内側"]),
                },
            ),
            rule(
                2,
                1,
                RuleTarget::VscodeFolder {
                    path: local_path(&["作業"]),
                },
            ),
            rule(3, 3, RuleTarget::VscodeFile { path: file.clone() }),
        ];
        let observation = RuleObservation::VscodeFile(Path::new(&file));
        assert_eq!(
            resolve(&projects, &rules[..2], observation),
            RuleResolution::Project(2)
        );
        assert_eq!(
            resolve(&projects, &rules, observation),
            RuleResolution::Disabled
        );
    }

    /// 作業フォルダーは VS Code のフォルダーだけに照合し、同じ場所と親のうち最深を選ぶ。
    #[test]
    fn resolves_vscode_workspaces_only_against_registered_folders() {
        let mut projects = [
            project(1, ProjectStatus::Ongoing, true),
            project(2, ProjectStatus::Ongoing, true),
        ];
        let path = local_path(&["作業", "内側"]);
        let folder = RuleTarget::VscodeFolder { path: path.clone() };
        let rules = [
            rule(1, 1, RuleTarget::VscodeFile { path: path.clone() }),
            rule(2, 1, RuleTarget::TerminalFolder { path: path.clone() }),
            rule(
                3,
                1,
                RuleTarget::VscodeFolder {
                    path: local_path(&["作業"]),
                },
            ),
            rule(4, 2, folder.clone()),
            rule(5, 1, folder),
        ];
        let workspace = RuleObservation::VscodeWorkspace(Path::new(&path));
        for (count, expected) in [
            (2, RuleResolution::Outside),
            (3, RuleResolution::Project(1)),
            (4, RuleResolution::Project(2)),
            (5, RuleResolution::Unclassified),
        ] {
            assert_eq!(resolve(&projects, &rules[..count], workspace), expected);
        }
        projects[1].tracking_enabled = false;
        assert_eq!(
            resolve(&projects, &rules[..4], workspace),
            RuleResolution::Disabled
        );
        assert_eq!(
            resolve(
                &projects,
                &rules[3..4],
                RuleObservation::VscodeFile(Path::new(&path))
            ),
            RuleResolution::Outside
        );
        assert_eq!(
            resolve(
                &projects,
                &rules,
                RuleObservation::VscodeWorkspace(Path::new("内側"))
            ),
            RuleResolution::Unavailable
        );
    }

    /// 同じ順位でも案件が一つなら判定でき、別案件に割れると未分類になる。
    #[test]
    fn classifies_same_rank_per_project_and_resets_conflict_at_a_higher_rank() {
        let projects = [
            project(1, ProjectStatus::Ongoing, true),
            project(2, ProjectStatus::Finished, false),
        ];
        let parent = local_path(&["作業"]);
        let file = local_path(&["作業", "a.txt"]);
        let rules = [
            rule(
                1,
                1,
                RuleTarget::VscodeFolder {
                    path: parent.clone(),
                },
            ),
            rule(
                2,
                1,
                RuleTarget::VscodeFolder {
                    path: parent.clone(),
                },
            ),
            rule(3, 2, RuleTarget::VscodeFolder { path: parent }),
            rule(4, 1, RuleTarget::VscodeFile { path: file.clone() }),
        ];
        let observation = RuleObservation::VscodeFile(Path::new(&file));
        assert_eq!(
            resolve(&projects, &rules[..2], observation),
            RuleResolution::Project(1)
        );
        assert_eq!(
            resolve(&projects, &rules[..3], observation),
            RuleResolution::Unclassified
        );
        assert_eq!(
            resolve(&projects, &rules, observation),
            RuleResolution::Project(1)
        );
    }

    /// 名前の共通部分や大文字と小文字だけでは、同じフォルダーとして扱わない。
    #[test]
    fn compares_native_spelling_and_complete_folder_components() {
        let projects = [project(1, ProjectStatus::Ongoing, true)];
        let rules = [rule(
            1,
            1,
            RuleTarget::VscodeFolder {
                path: local_path(&["work"]),
            },
        )];
        for parts in [["work-old", "a.txt"], ["Work", "a.txt"]] {
            let file = local_path(&parts);
            let observation = RuleObservation::VscodeFile(Path::new(&file));
            assert_eq!(
                resolve(&projects, &rules, observation),
                RuleResolution::Outside
            );
        }
        let alias = format!(
            "{}{MAIN_SEPARATOR}..{MAIN_SEPARATOR}a.txt",
            local_path(&["work"])
        );
        let observation = RuleObservation::VscodeFile(Path::new(&alias));
        assert_eq!(
            resolve(&projects, &rules, observation),
            RuleResolution::Unavailable
        );
    }

    /// ターミナルの同じフォルダーを見つけ、別ソースと観測不能を区別する。
    #[test]
    fn distinguishes_terminal_directory_unknown_and_unavailable() {
        let projects = [project(1, ProjectStatus::Ongoing, true)];
        let directory = local_path(&["作業"]);
        let rules = [rule(
            1,
            1,
            RuleTarget::TerminalFolder {
                path: directory.clone(),
            },
        )];
        let cases = [
            (
                RuleObservation::TerminalDirectory(Path::new(&directory)),
                RuleResolution::Project(1),
            ),
            (
                RuleObservation::VscodeFile(Path::new(&directory)),
                RuleResolution::Outside,
            ),
            (
                RuleObservation::TerminalDirectoryUnknown,
                RuleResolution::Unclassified,
            ),
            (RuleObservation::Outside, RuleResolution::Outside),
            (RuleObservation::Unavailable, RuleResolution::Unavailable),
        ];
        for (observation, expected) in cases {
            assert_eq!(resolve(&projects, &rules, observation), expected);
        }
    }

    /// Google文書は種別とIDの元の表記が両方一致した場合だけ採用する。
    #[test]
    fn compares_google_document_service_and_exact_id() {
        let projects = [project(1, ProjectStatus::Ongoing, true)];
        let rules = [rule(
            1,
            1,
            RuleTarget::GoogleDocument {
                service: GoogleDocumentService::Docs,
                document_id: "Example_ID".to_owned(),
            },
        )];
        let cases = [
            (
                GoogleDocumentService::Docs,
                "Example_ID",
                RuleResolution::Project(1),
            ),
            (
                GoogleDocumentService::Docs,
                "example_ID",
                RuleResolution::Outside,
            ),
            (
                GoogleDocumentService::Sheets,
                "Example_ID",
                RuleResolution::Outside,
            ),
        ];
        for (service, id, expected) in cases {
            let document =
                GoogleDocument::new(service, id).expect("架空の文書を作成できませんでした。");
            assert_eq!(
                resolve(
                    &projects,
                    &rules,
                    RuleObservation::GoogleDocument(&document)
                ),
                expected
            );
        }
    }

    /// Windowsでドライブ文字の大小だけを許し、別ドライブや名前の大小で対象を混同しない。
    #[cfg(windows)]
    #[test]
    fn matches_only_the_drive_letter_case() {
        let projects = [project(1, ProjectStatus::Ongoing, true)];
        let rules = [
            rule(
                1,
                1,
                RuleTarget::VscodeFile {
                    path: r"c:\work\A.txt".to_owned(),
                },
            ),
            rule(
                2,
                1,
                RuleTarget::TerminalFolder {
                    path: r"c:\work".to_owned(),
                },
            ),
        ];
        for (sample, expected) in [
            (
                RuleObservation::VscodeFile(Path::new(r"C:\work\A.txt")),
                RuleResolution::Project(1),
            ),
            (
                RuleObservation::TerminalDirectory(Path::new(r"C:\work\folder")),
                RuleResolution::Project(1),
            ),
            (
                RuleObservation::VscodeFile(Path::new(r"D:\work\A.txt")),
                RuleResolution::Outside,
            ),
            (
                RuleObservation::VscodeFile(Path::new(r"C:\work\a.txt")),
                RuleResolution::Outside,
            ),
        ] {
            assert_eq!(resolve(&projects, &rules, sample), expected);
        }
    }

    /// Windowsで通常のドライブ付き表記を受け付け、名前空間や正規化に依存する表記を拒否する。
    #[cfg(windows)]
    #[test]
    fn validates_windows_drive_paths() {
        for path in [
            r"C:\",
            r"c:\作業\日本語.txt",
            r"D:\two words\.keep",
            r"D:\COM10.txt",
        ] {
            assert!(validate_local_path(path), "{path:?}");
        }
        for path in [
            r"C:相対",
            r"\work",
            r"\\server\share",
            r"\\?\C:\work",
            r"\\.\C:\work",
            r"C:/work",
            r"C:\work/again",
            r"C:\work\\again",
            r"C:\work\",
            r"C:\.\work",
            r"C:\work\..\outside",
            r"C:\space ",
            r"C:\dot.",
            r"C:\file:stream",
            r"C:\work\NUL.txt",
            r"C:\COM¹.data",
            "C:\\NUL\0.txt",
        ] {
            assert!(!validate_local_path(path), "{path:?}");
        }
    }

    /// POSIXで単一ルート下の名前を受け付け、点要素や重複区切りを拒否する。
    #[cfg(not(windows))]
    #[test]
    fn validates_posix_absolute_paths() {
        for path in ["/", "/作業/日本語.txt", "/two words/.keep"] {
            assert!(validate_local_path(path), "{path:?}");
        }
        for path in [
            "relative",
            "C:\\work",
            "//share/work",
            "/work/",
            "/work//again",
            "/./home",
            "/work/../outside",
            "/work/\0",
        ] {
            assert!(!validate_local_path(path), "{path:?}");
        }
    }
}

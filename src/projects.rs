//! 案件と対象ルールを保存し、その時点の設定を端末内のSQLiteから取得する。

use std::fmt;
use std::path::Path;

use rusqlite::{Connection, Error, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::local_path;
use crate::onboarding::{SETUP_SCHEMA_VERSION, migrate_setup_state};
use crate::storage::{GoogleDocument, GoogleDocumentService};
use crate::target_rules::validate_local_path;

pub(crate) const APPLICATION_ID: i64 = 0x5449_4c43;
pub(crate) const RECORDING_VIEW_SCHEMA_VERSION: i64 = 9;
pub(crate) const SCHEMA_VERSION: i64 = RECORDING_VIEW_SCHEMA_VERSION;
const INITIAL_MIGRATION: &str = include_str!("../migrations/catalog/001_initial.sql");
const AUTO_RECORDING_MIGRATION: &str = include_str!("../migrations/catalog/002_auto_recording.sql");
const RECORDING_EDITS_MIGRATION: &str =
    include_str!("../migrations/catalog/003_recording_edits.sql");
const RECORDING_DELETION_MIGRATION: &str =
    include_str!("../migrations/catalog/004_recording_deletion.sql");
const REPORT_PREFERENCE_MIGRATION: &str =
    include_str!("../migrations/catalog/005_report_preference.sql");
const TRACKING_PREFERENCE_MIGRATION: &str =
    include_str!("../migrations/catalog/006_tracking_preference.sql");
const RECORDING_CONTROL_MIGRATION: &str =
    include_str!("../migrations/catalog/007_recording_control.sql");
const RECORDING_VIEW_MIGRATION: &str = include_str!("../migrations/catalog/009_recording_view.sql");

/// 案件の進行状態を表す。自動計測の可否は各案件が別に保持する。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Ongoing,
    Finished,
}

impl ProjectStatus {
    /// 保存時に使用する進行状態のコードを返す。
    fn as_str(self) -> &'static str {
        match self {
            Self::Ongoing => "ongoing",
            Self::Finished => "finished",
        }
    }

    /// SQLiteのコードから進行状態を復元する。
    fn from_code(code: &str) -> rusqlite::Result<Self> {
        match code {
            "ongoing" => Ok(Self::Ongoing),
            "finished" => Ok(Self::Finished),
            _ => Err(Error::InvalidQuery),
        }
    }
}

/// 保存した案件の表示名と、独立して設定できる進行状態・自動計測の可否。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub status: ProjectStatus,
    pub tracking_enabled: bool,
}

/// IDを省略すると新規作成し、指定した場合は既存の案件を更新する。
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInput {
    pub id: Option<i64>,
    pub name: String,
    pub status: ProjectStatus,
    pub tracking_enabled: bool,
}

/// 計測元ごとに、案件と照合するために保持するパスまたはGoogle文書の識別子。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuleTarget {
    VscodeFile {
        path: String,
    },
    VscodeFolder {
        path: String,
    },
    TerminalFolder {
        path: String,
    },
    GoogleDocument {
        #[serde(with = "google_service_json")]
        service: GoogleDocumentService,
        document_id: String,
    },
}

/// 照会と編集で同じIDを使用する、案件に登録済みの対象ルール。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TargetRule {
    pub id: i64,
    pub project_id: i64,
    pub target: RuleTarget,
}

/// IDを省略すると対象ルールを追加し、指定した場合は同じIDで更新する。
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    pub id: Option<i64>,
    pub project_id: i64,
    pub target: RuleTarget,
}

/// 同じ読み取り時点に存在する案件と対象ルールの一覧。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct CatalogSnapshot {
    pub projects: Vec<Project>,
    pub rules: Vec<TargetRule>,
}

/// 入力・参照先・保存の失敗を、利用者に表示できる区分で伝える。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogError {
    EmptyProjectName,
    InvalidProjectId,
    InvalidRuleId,
    MissingProject,
    MissingRule,
    InvalidLocalPath,
    VscodePathIsFolder,
    VscodePathIsFile,
    InvalidGoogleDocumentId,
    OtherDatabase,
    UnsupportedVersion,
    Database,
}

impl CatalogError {
    /// SQLiteの生エラーや入力値を含まない、定型の日本語を返す。
    pub fn message(&self) -> &'static str {
        match self {
            Self::EmptyProjectName => "プロジェクト名を入力してください。",
            Self::InvalidProjectId => "プロジェクトIDが正しくありません。",
            Self::InvalidRuleId => "対象ルールのIDが正しくありません。",
            Self::MissingProject => "指定したプロジェクトが見つかりません。",
            Self::MissingRule => "指定した対象ルールが見つかりません。",
            Self::InvalidLocalPath => "対象のローカル絶対パスを入力してください。",
            Self::VscodePathIsFolder => {
                "入力したパスはフォルダーです。「VS Code のフォルダー」を選んでください。"
            }
            Self::VscodePathIsFile => {
                "入力したパスはファイルです。「VS Code のファイル」を選んでください。"
            }
            Self::InvalidGoogleDocumentId => "Google文書のIDが正しくありません。",
            Self::OtherDatabase => {
                "プロジェクトと対象ルール用のデータベースを確認できませんでした。"
            }
            Self::UnsupportedVersion => "このバージョンのプロジェクトデータベースは開けません。",
            Self::Database => "プロジェクトと対象ルールのデータベースを操作できませんでした。",
        }
    }
}

impl fmt::Display for CatalogError {
    /// 診断用の文字列にも利用者へ表示する定型の日本語を使用する。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for CatalogError {}

impl From<Error> for CatalogError {
    /// SQLiteの失敗をSQLや入力の内容を含まない保存エラーに変換する。
    fn from(_: Error) -> Self {
        Self::Database
    }
}

/// 既存の試験記録から分離した案件カタログを所有する。
pub struct ProjectCatalog {
    connection: Connection,
}

impl ProjectCatalog {
    /// カタログを開き、空のDBは初期化し、既存のカタログは対応する版から移行する。
    pub fn open(path: &Path) -> Result<Self, CatalogError> {
        Self::open_connection(Connection::open(path)?, true)
    }

    /// 登録済みの案件DBを開き、見つからない保存先や空のファイルは初期化しない。
    pub(crate) fn open_existing(path: &Path) -> Result<Self, CatalogError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Self::open_connection(Connection::open_with_flags(path, flags)?, false)
    }

    /// 案件DBの識別子を確認し、同じトランザクションで必要な移行を行う。
    fn open_connection(mut connection: Connection, initialize: bool) -> Result<Self, CatalogError> {
        connection.pragma_update(None, "foreign_keys", true)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (application_id, version) = schema_identity(&transaction)?;
        match (application_id, version) {
            (APPLICATION_ID, 1..=SCHEMA_VERSION) => {}
            (APPLICATION_ID, _) => return Err(CatalogError::UnsupportedVersion),
            (0, 0) if initialize => {
                let has_schema: bool = transaction.query_row(
                    "SELECT EXISTS (SELECT 1 FROM sqlite_schema)",
                    [],
                    |row| row.get(0),
                )?;
                if has_schema {
                    return Err(CatalogError::OtherDatabase);
                }
                transaction.execute_batch(INITIAL_MIGRATION)?;
                transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
            }
            _ => return Err(CatalogError::OtherDatabase),
        }
        if version < 2 {
            transaction.execute_batch(AUTO_RECORDING_MIGRATION)?;
        }
        if version < 3 {
            transaction.execute_batch(RECORDING_EDITS_MIGRATION)?;
        }
        if version < 4 {
            transaction.execute_batch(RECORDING_DELETION_MIGRATION)?;
        }
        if version < 5 {
            transaction.execute_batch(REPORT_PREFERENCE_MIGRATION)?;
        }
        if version < 6 {
            transaction.execute_batch(TRACKING_PREFERENCE_MIGRATION)?;
        }
        if version < 7 {
            transaction.execute_batch(RECORDING_CONTROL_MIGRATION)?;
        }
        if version < SETUP_SCHEMA_VERSION {
            migrate_setup_state(&transaction, version)?;
        }
        if version < RECORDING_VIEW_SCHEMA_VERSION {
            transaction.execute_batch(RECORDING_VIEW_MIGRATION)?;
        }
        if version < SCHEMA_VERSION {
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        transaction.commit()?;
        Ok(Self { connection })
    }

    /// カタログと記録を同じ接続で読むために、初期化済みの接続を渡す。
    pub(crate) fn into_connection(self) -> Connection {
        self.connection
    }

    /// 両方の一覧を一つの読み取りトランザクションからID順で返す。
    pub fn snapshot(&self) -> Result<CatalogSnapshot, CatalogError> {
        Ok(read_snapshot(&self.connection)?)
    }

    /// 案件を保存し、確定した値を返す。終了状態と計測可否は独立して保存する。
    pub fn save_project(&mut self, input: ProjectInput) -> Result<Project, CatalogError> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(CatalogError::EmptyProjectName);
        }
        if input.id.is_some_and(|id| id <= 0) {
            return Err(CatalogError::InvalidProjectId);
        }

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status = input.status.as_str();
        let id = match input.id {
            Some(id) => transaction
                .query_row(
                    "UPDATE project SET name = ?1, status = ?2, tracking_enabled = ?3
                     WHERE id = ?4 RETURNING id",
                    params![name, status, input.tracking_enabled, id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(CatalogError::MissingProject)?,
            None => transaction.query_row(
                "INSERT INTO project (name, status, tracking_enabled) VALUES (?1, ?2, ?3)
                 RETURNING id",
                params![name, status, input.tracking_enabled],
                |row| row.get(0),
            )?,
        };
        transaction.commit()?;
        Ok(Project {
            id,
            name: name.to_owned(),
            status: input.status,
            tracking_enabled: input.tracking_enabled,
        })
    }

    /// 参照先と対象を検証してルールを保存する。実体を確認できたVS Codeのパスは種類も照合する。
    pub fn save_rule(&mut self, input: RuleInput) -> Result<TargetRule, CatalogError> {
        if input.id.is_some_and(|id| id <= 0) {
            return Err(CatalogError::InvalidRuleId);
        }
        if input.project_id <= 0 {
            return Err(CatalogError::InvalidProjectId);
        }
        let (kind, local_path, service, document_id) = match &input.target {
            RuleTarget::VscodeFile { path } => ("vscode_file", Some(path.as_str()), None, None),
            RuleTarget::VscodeFolder { path } => ("vscode_folder", Some(path.as_str()), None, None),
            RuleTarget::TerminalFolder { path } => {
                ("terminal_folder", Some(path.as_str()), None, None)
            }
            RuleTarget::GoogleDocument {
                service,
                document_id,
            } => {
                if GoogleDocument::new(*service, document_id.as_str()).is_none() {
                    return Err(CatalogError::InvalidGoogleDocumentId);
                }
                (
                    "google_document",
                    None,
                    Some(service.as_str()),
                    Some(document_id.as_str()),
                )
            }
        };
        if local_path.is_some_and(|path| !validate_local_path(path)) {
            return Err(CatalogError::InvalidLocalPath);
        }
        // 未作成または確認できないパスは従来どおり登録できる。
        match &input.target {
            RuleTarget::VscodeFile { path }
                if local_path::file_type(Path::new(path)).is_some_and(|kind| kind.is_dir()) =>
            {
                return Err(CatalogError::VscodePathIsFolder);
            }
            RuleTarget::VscodeFolder { path }
                if local_path::file_type(Path::new(path)).is_some_and(|kind| kind.is_file()) =>
            {
                return Err(CatalogError::VscodePathIsFile);
            }
            _ => {}
        }

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project_exists = transaction.query_row(
            "SELECT EXISTS (SELECT 1 FROM project WHERE id = ?1)",
            [input.project_id],
            |row| row.get::<_, bool>(0),
        )?;
        if !project_exists {
            return Err(CatalogError::MissingProject);
        }
        let id = match input.id {
            Some(id) => transaction
                .query_row(
                    "UPDATE target_rule SET project_id = ?1, kind = ?2, local_path = ?3,
                         google_service = ?4, google_document_id = ?5
                     WHERE id = ?6 RETURNING id",
                    params![input.project_id, kind, local_path, service, document_id, id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(CatalogError::MissingRule)?,
            None => transaction.query_row(
                "INSERT INTO target_rule (project_id, kind, local_path, google_service, google_document_id)
                 VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
                params![input.project_id, kind, local_path, service, document_id],
                |row| row.get(0),
            )?,
        };
        transaction.commit()?;
        Ok(TargetRule {
            id,
            project_id: input.project_id,
            target: input.target,
        })
    }

    /// 対象ルールを1件削除し、参照先の案件は保存したままにする。
    pub fn remove_rule(&mut self, id: i64) -> Result<(), CatalogError> {
        if id <= 0 {
            return Err(CatalogError::InvalidRuleId);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = transaction.execute("DELETE FROM target_rule WHERE id = ?1", [id])?;
        if deleted != 1 {
            return Err(CatalogError::MissingRule);
        }
        transaction.commit()?;
        Ok(())
    }
}

/// SQLiteの種別と版を、現在のトランザクションで参照する。
pub(crate) fn schema_identity(connection: &Connection) -> rusqlite::Result<(i64, i64)> {
    let application_id = connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok((application_id, version))
}

/// 案件と対象ルールの一覧を、一つの読み取り時点からID順で復元する。
pub(crate) fn read_snapshot(connection: &Connection) -> rusqlite::Result<CatalogSnapshot> {
    let transaction = connection.unchecked_transaction()?;
    let projects = transaction
        .prepare("SELECT id, name, status, tracking_enabled FROM project ORDER BY id")?
        .query_map([], read_project)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let rules = transaction
        .prepare(
            "SELECT id, project_id, kind, local_path, google_service, google_document_id
             FROM target_rule ORDER BY id",
        )?
        .query_map([], read_rule)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    transaction.commit()?;
    Ok(CatalogSnapshot { projects, rules })
}

/// 一覧の案件行から、保存された進行状態と計測可否を復元する。
fn read_project(row: &Row<'_>) -> rusqlite::Result<Project> {
    let code: String = row.get(2)?;
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        status: ProjectStatus::from_code(&code)?,
        tracking_enabled: row.get(3)?,
    })
}

/// 一覧の対象ルール行から種別とその識別子を復元する。
fn read_rule(row: &Row<'_>) -> rusqlite::Result<TargetRule> {
    let kind: String = row.get(2)?;
    let target = match kind.as_str() {
        "vscode_file" => RuleTarget::VscodeFile { path: row.get(3)? },
        "vscode_folder" => RuleTarget::VscodeFolder { path: row.get(3)? },
        "terminal_folder" => RuleTarget::TerminalFolder { path: row.get(3)? },
        "google_document" => {
            let code: String = row.get(4)?;
            RuleTarget::GoogleDocument {
                service: GoogleDocumentService::from_code(&code).ok_or(Error::InvalidQuery)?,
                document_id: row.get(5)?,
            }
        }
        _ => return Err(Error::InvalidQuery),
    };
    Ok(TargetRule {
        id: row.get(0)?,
        project_id: row.get(1)?,
        target,
    })
}

mod google_service_json {
    //! 共通の文書サービスコードを文字列としてJSONに入出力する。

    use serde::{Deserialize, Deserializer, Serializer, de};

    use crate::storage::GoogleDocumentService;

    /// 共通の型をブラウザー連携と同じサービスコードで出力する。
    pub(super) fn serialize<S>(
        service: &GoogleDocumentService,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(service.as_str())
    }

    /// JSONにあるサービスコードを検証し、共通の文書サービス型に戻す。
    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<GoogleDocumentService, D::Error>
    where
        D: Deserializer<'de>,
    {
        let code = String::deserialize(deserializer)?;
        GoogleDocumentService::from_code(&code)
            .ok_or_else(|| de::Error::custom("Google文書の種類が正しくありません。"))
    }
}

#[cfg(test)]
mod tests {
    //! 試験専用のDBで、案件・ルールの再読込と変更の原子性を確認する。

    use serde_json::json;

    use super::*;

    #[cfg(windows)]
    const FILE_PATH: &str = r"C:\TimeInlay Fixture\作業.txt";
    #[cfg(not(windows))]
    const FILE_PATH: &str = "/tmp/TimeInlay Fixture/作業.txt";
    #[cfg(windows)]
    const FOLDER_PATH: &str = r"C:\TimeInlay Fixture";
    #[cfg(not(windows))]
    const FOLDER_PATH: &str = "/tmp/TimeInlay Fixture";

    /// 任意の進行状態と計測可否で、保存に渡す試験案件を作る。
    fn project_input(name: &str, status: ProjectStatus, enabled: bool) -> ProjectInput {
        ProjectInput {
            id: None,
            name: name.to_owned(),
            status,
            tracking_enabled: enabled,
        }
    }

    /// シートの試験IDを使った対象を作る。
    fn spreadsheet(id: &str) -> RuleTarget {
        RuleTarget::GoogleDocument {
            service: GoogleDocumentService::Sheets,
            document_id: id.to_owned(),
        }
    }

    /// 全種類の対象を保存し、別案件との競合も保持したまま再起動できることを確認する。
    #[test]
    fn round_trips_projects_and_rules_across_reopen() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;

        let a = catalog.save_project(project_input(
            " 案件A\u{3000}",
            ProjectStatus::Ongoing,
            true,
        ))?;
        let b = catalog.save_project(project_input("案件B", ProjectStatus::Ongoing, false))?;
        let updated_a = catalog.save_project(ProjectInput {
            id: Some(a.id),
            ..project_input(" 案件Aの終了 ", ProjectStatus::Finished, true)
        })?;
        assert_eq!(updated_a.id, a.id);
        assert_eq!(updated_a.name, "案件Aの終了");
        assert_eq!(updated_a.status, ProjectStatus::Finished);
        assert!(updated_a.tracking_enabled);
        assert_eq!(b.status, ProjectStatus::Ongoing);
        assert!(!b.tracking_enabled);

        let rules = [
            (
                a.id,
                RuleTarget::VscodeFile {
                    path: FILE_PATH.to_owned(),
                },
            ),
            (
                a.id,
                RuleTarget::VscodeFolder {
                    path: FOLDER_PATH.to_owned(),
                },
            ),
            (
                a.id,
                RuleTarget::TerminalFolder {
                    path: FOLDER_PATH.to_owned(),
                },
            ),
            (a.id, spreadsheet("CaseSensitive_A")),
            (b.id, spreadsheet("CaseSensitive_A")),
        ];
        let mut saved_rules = rules
            .into_iter()
            .map(|(project_id, target)| {
                catalog.save_rule(RuleInput {
                    id: None,
                    project_id,
                    target,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let changed = catalog.save_rule(RuleInput {
            id: Some(saved_rules[3].id),
            project_id: a.id,
            target: spreadsheet("caseSensitive_A"),
        })?;
        assert_eq!(changed.id, saved_rules[3].id);
        saved_rules[3] = changed;

        drop(catalog);
        let mut catalog = ProjectCatalog::open(&path)?;
        let snapshot = catalog.snapshot()?;
        assert_eq!(snapshot.projects, [updated_a, b]);
        assert_eq!(snapshot.rules, saved_rules);
        let removed = saved_rules.remove(1);
        catalog.remove_rule(removed.id)?;
        assert_eq!(
            catalog.remove_rule(removed.id),
            Err(CatalogError::MissingRule)
        );
        assert_eq!(catalog.snapshot()?.rules, saved_rules);
        assert_eq!(catalog.snapshot()?.projects, snapshot.projects);
        Ok(())
    }

    /// 空の名前、不正なIDとパス、存在しない参照先を拒否して既存の設定を保持する。
    #[test]
    fn rejects_invalid_input_without_changing_existing_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let a = catalog.save_project(project_input("案件A", ProjectStatus::Ongoing, true))?;
        let initial = catalog.snapshot()?;
        assert_eq!(
            catalog.save_project(project_input("\u{3000} \n", ProjectStatus::Ongoing, false)),
            Err(CatalogError::EmptyProjectName)
        );
        assert_eq!(
            catalog.save_project(ProjectInput {
                id: Some(0),
                ..project_input("案件B", ProjectStatus::Ongoing, false)
            }),
            Err(CatalogError::InvalidProjectId)
        );
        assert_eq!(
            catalog.save_project(ProjectInput {
                id: Some(a.id + 1),
                ..project_input("案件B", ProjectStatus::Ongoing, false)
            }),
            Err(CatalogError::MissingProject)
        );

        let cases = [
            (
                None,
                a.id,
                spreadsheet("https://docs.google.com/"),
                CatalogError::InvalidGoogleDocumentId,
            ),
            (
                None,
                a.id,
                RuleTarget::VscodeFile {
                    path: "relative.txt".to_owned(),
                },
                CatalogError::InvalidLocalPath,
            ),
            (
                None,
                -1,
                spreadsheet("Trial_A"),
                CatalogError::InvalidProjectId,
            ),
            (
                None,
                a.id + 1,
                spreadsheet("Trial_A"),
                CatalogError::MissingProject,
            ),
            (
                Some(0),
                a.id,
                spreadsheet("Trial_A"),
                CatalogError::InvalidRuleId,
            ),
            (
                Some(1),
                a.id,
                spreadsheet("Trial_A"),
                CatalogError::MissingRule,
            ),
        ];
        for (id, project_id, target, expected) in cases {
            assert_eq!(
                catalog.save_rule(RuleInput {
                    id,
                    project_id,
                    target
                }),
                Err(expected)
            );
        }
        assert_eq!(catalog.remove_rule(-1), Err(CatalogError::InvalidRuleId));
        assert_eq!(catalog.snapshot()?, initial);
        Ok(())
    }

    /// 実在するVS Codeのファイルとフォルダーを取り違えた追加・編集で保存内容を変えない。
    #[test]
    fn rejects_mismatched_vscode_path_kinds_on_save() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut catalog = ProjectCatalog::open(&directory.path().join("catalog.sqlite3"))?;
        let project = catalog.save_project(project_input("試験", ProjectStatus::Ongoing, true))?;
        let folder = directory.path().to_str().unwrap().to_owned();
        let file = directory.path().join("拡張子なし");
        std::fs::write(&file, [])?;
        let file = file.to_str().unwrap().to_owned();
        let input = |id, target| RuleInput {
            id,
            project_id: project.id,
            target,
        };
        assert_eq!(
            catalog.save_rule(input(
                None,
                RuleTarget::VscodeFile {
                    path: folder.clone()
                }
            )),
            Err(CatalogError::VscodePathIsFolder)
        );
        let rule = catalog.save_rule(input(None, RuleTarget::VscodeFolder { path: folder }))?;
        assert_eq!(
            catalog.save_rule(input(
                Some(rule.id),
                RuleTarget::VscodeFolder { path: file.clone() }
            )),
            Err(CatalogError::VscodePathIsFile)
        );
        assert_eq!(catalog.snapshot()?.rules, [rule]);
        catalog.save_rule(input(None, RuleTarget::VscodeFile { path: file }))?;
        Ok(())
    }

    /// 未作成のパスを登録でき、後から実体の種類が変わっても既存ルールを読み込める。
    #[test]
    fn loads_existing_vscode_rule_after_path_kind_changes() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("catalog.sqlite3");
        let mut catalog = ProjectCatalog::open(&database)?;
        let project = catalog.save_project(project_input("試験", ProjectStatus::Ongoing, true))?;
        let future = directory.path().join("今後の作業");
        let rule = catalog.save_rule(RuleInput {
            id: None,
            project_id: project.id,
            target: RuleTarget::VscodeFile {
                path: future.to_str().unwrap().to_owned(),
            },
        })?;
        drop(catalog);
        std::fs::create_dir(future)?;
        let reopened = ProjectCatalog::open(&database)?;
        assert_eq!(reopened.snapshot()?.rules, [rule]);
        Ok(())
    }

    /// 変更途中でSQLiteが失敗したときは、そのルールと案件を両方元に戻す。
    #[test]
    fn rolls_back_rule_updates_and_deletes_after_storage_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let a = catalog.save_project(project_input("案件A", ProjectStatus::Ongoing, true))?;
        let rule = catalog.save_rule(RuleInput {
            id: None,
            project_id: a.id,
            target: spreadsheet("Trial_A"),
        })?;
        let initial = catalog.snapshot()?;
        catalog.connection.execute_batch(
            "CREATE TEMP TRIGGER reject_update AFTER UPDATE ON target_rule
             BEGIN
                UPDATE project SET name = '試験エラー';
                SELECT RAISE(FAIL, '試験中の保存エラー');
             END;
             CREATE TEMP TRIGGER reject_delete AFTER DELETE ON target_rule
             BEGIN
                UPDATE project SET name = '試験エラー';
                SELECT RAISE(FAIL, '試験中の削除エラー');
             END;",
        )?;

        assert_eq!(
            catalog.save_rule(RuleInput {
                id: Some(rule.id),
                project_id: a.id,
                target: spreadsheet("Trial_B"),
            }),
            Err(CatalogError::Database)
        );
        assert_eq!(catalog.snapshot()?, initial);
        assert_eq!(catalog.remove_rule(rule.id), Err(CatalogError::Database));
        assert_eq!(catalog.snapshot()?, initial);
        Ok(())
    }

    /// 別のDBや未対応版のデータを、カタログとして変更しないことを確認する。
    #[test]
    fn leaves_unrelated_databases_and_newer_versions_intact()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("other.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TABLE unrelated (data TEXT); INSERT INTO unrelated VALUES ('既存のデータ');",
        )?;
        drop(connection);
        let original = std::fs::read(&path)?;
        assert_eq!(
            ProjectCatalog::open(&path).err(),
            Some(CatalogError::OtherDatabase)
        );
        assert_eq!(std::fs::read(&path)?, original);

        let future = directory.path().join("future.sqlite3");
        let catalog = ProjectCatalog::open(&future)?;
        catalog
            .connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
        drop(catalog);
        let original = std::fs::read(&future)?;
        assert_eq!(
            ProjectCatalog::open(&future).err(),
            Some(CatalogError::UnsupportedVersion)
        );
        assert_eq!(std::fs::read(&future)?, original);
        Ok(())
    }

    /// Tauriに渡す文書の種別と案件の進行状態が既定のJSON表記で往復する。
    #[test]
    fn preserves_the_json_contract() -> Result<(), serde_json::Error> {
        let input = serde_json::from_value::<RuleInput>(json!({
            "project_id": 2,
            "target": {"kind": "google_document", "service": "sheets", "document_id": "Trial_A"},
        }))?;
        assert_eq!(input.id, None);
        assert_eq!(input.target, spreadsheet("Trial_A"));
        assert_eq!(
            serde_json::to_value(TargetRule {
                id: 8,
                project_id: input.project_id,
                target: input.target
            })?,
            json!({"id":8,"project_id":2,"target":{"kind":"google_document","service":"sheets","document_id":"Trial_A"}})
        );
        assert_eq!(
            serde_json::to_value(ProjectStatus::Finished)?,
            json!("finished")
        );
        Ok(())
    }
}

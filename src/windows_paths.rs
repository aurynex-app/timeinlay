//! Windowsのローカルファイルを物理パスで照合し、確認した表記だけを計測へ渡す。

use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use timeinlay_prototype::local_path;
use timeinlay_prototype::target_rules::validate_local_path;
use timeinlay_prototype::tracking::Observation;

/// 登録された試験ファイルと、試験開始時に確認できた親フォルダーを保持する。
pub(crate) struct TrialPaths {
    registered: [PathBuf; 2],
    parent: PathBuf,
    canonical_parent: PathBuf,
    drive: u8,
}

impl TrialPaths {
    /// Windowsの固定ドライブ上に、別々の通常ファイルとして登録対象があることを確認する。
    pub(crate) fn new(a: &OsStr, b: &OsStr) -> Result<Self, &'static str> {
        let a = Path::new(a);
        let b = Path::new(b);
        let drive = ordinary_drive(a)
            .filter(|drive| ordinary_drive(b) == Some(*drive))
            .ok_or("同じローカルドライブに試験ファイルを用意してください。")?;
        let parent = a
            .parent()
            .filter(|parent| b.parent().map(Path::as_os_str) == Some(parent.as_os_str()))
            .ok_or("同じフォルダーに試験ファイルを用意してください。")?;
        let canonical_parent =
            verified_parent(parent, drive).ok_or("試験用フォルダーを確認できませんでした。")?;
        let canonical_a =
            verified_file(a, &canonical_parent).ok_or("試験ファイルAを確認できませんでした。")?;
        let canonical_b =
            verified_file(b, &canonical_parent).ok_or("試験ファイルBを確認できませんでした。")?;
        if canonical_a.as_os_str() == canonical_b.as_os_str() {
            return Err("試験ファイルAとBには別々のファイルパスを指定してください。");
        }

        Ok(Self {
            registered: [a.to_path_buf(), b.to_path_buf()],
            parent: parent.to_path_buf(),
            canonical_parent,
            drive,
        })
    }

    /// 同じ親の名前候補をOSで照合し、一意に確認できた登録パスだけを共通計測に渡す。
    pub(crate) fn confirm(&self, observation: Observation) -> Observation {
        let Observation::File(candidate) = observation else {
            return observation;
        };
        if ordinary_drive(&candidate) != Some(self.drive)
            || candidate.parent().map(Path::as_os_str) != Some(self.parent.as_os_str())
        {
            return Observation::Outside;
        }
        let Some(name) = candidate.file_name() else {
            return Observation::Outside;
        };
        let mut registered = self.registered.iter().filter(|path| {
            path.file_name()
                .is_some_and(|basename| basename.eq_ignore_ascii_case(name))
        });
        let Some(first) = registered.next() else {
            return Observation::Outside;
        };

        let Some(parent) = verified_parent(&self.parent, self.drive) else {
            return Observation::Unavailable;
        };
        if parent.as_os_str() != self.canonical_parent.as_os_str() {
            return Observation::Unavailable;
        }
        let Some(canonical) = verified_file(&candidate, &parent) else {
            return Observation::Unavailable;
        };
        let mut matched = None;
        for path in std::iter::once(first).chain(registered) {
            // 元の登録パスが消えた場合は、別名からの追跡や推測を行わない。
            let Some(confirmed) = verified_file(path, &parent) else {
                return Observation::Unavailable;
            };
            if confirmed.as_os_str() == canonical.as_os_str() && matched.replace(path).is_some() {
                return Observation::Unavailable;
            }
        }
        matched.map_or(Observation::Outside, |path| Observation::File(path.clone()))
    }
}

/// プロジェクト判定に使うローカルパスを、応答で指定された種類で照合する。
pub(crate) fn confirm_catalog(observation: Observation) -> Observation {
    match observation {
        Observation::File(path) => confirmed_path(&path, |candidate, drive| {
            let parent = verified_parent(candidate.parent()?, drive)?;
            verified_file(candidate, &parent)
        })
        .map_or(Observation::Unavailable, Observation::File),
        Observation::Workspace(path) => confirmed_path(&path, verified_parent)
            .map_or(Observation::Unavailable, Observation::Workspace),
        other => other,
    }
}

/// 固定ドライブ上の物理パスを照合し、ドライブ以降の表記も一致した場合だけ採用する。
fn confirmed_path(
    candidate: &Path,
    verify: impl FnOnce(&Path, u8) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let spelling = candidate
        .to_str()
        .filter(|path| validate_local_path(path))?;
    let drive = ordinary_drive(candidate)?;
    let physical = verify(candidate, drive)?;
    let path = physical.to_str()?.strip_prefix(r"\\?\")?;
    // VS CodeのURIが変換したドライブ文字は、固定ドライブと同じDOSボリュームを確認してからOS表記にそろえる。
    (spelling.get(3..)? == path.get(3..)?).then(|| PathBuf::from(path))
}

/// 通常のドライブ付き絶対パスからドライブ文字を得る。共有やデバイスのパスは候補外とする。
fn ordinary_drive(path: &Path) -> Option<u8> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    // components()は点要素や重複した区切りを省略するため、元の表記も照合する。
    let mut reconstructed = PathBuf::from(prefix.as_os_str());
    reconstructed.push(r"\");
    for component in components {
        match component {
            Component::Normal(part) if ordinary_name(part) => reconstructed.push(part),
            _ => return None,
        }
    }
    (reconstructed.as_os_str() == path.as_os_str()).then_some(drive)
}

/// ドライブ以外のコロンやNUL、Windowsが読み替える末尾文字を名前に許可しない。
fn ordinary_name(name: &OsStr) -> bool {
    let mut last = None;
    for unit in name.encode_wide() {
        if unit == 0 || unit == u16::from(b':') {
            return false;
        }
        last = Some(unit);
    }
    last.is_some_and(|unit| unit != u16::from(b' ') && unit != u16::from(b'.'))
}

/// 固定ドライブ上の親フォルダーを、途中の再解析ポイントを通らずに確認する。
fn verified_parent(parent: &Path, drive: u8) -> Option<PathBuf> {
    if !local_path::file_type(parent)?.is_dir() {
        return None;
    }
    let canonical = fs::canonicalize(parent).ok()?;
    let Some(Component::Prefix(prefix)) = canonical.components().next() else {
        return None;
    };
    (prefix.kind() == Prefix::VerbatimDisk(drive)).then_some(canonical)
}

/// ファイルの本文を開かず、通常ファイルの現在の物理パスだけを確認する。
fn verified_file(path: &Path, parent: &Path) -> Option<PathBuf> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    let canonical = fs::canonicalize(path).ok()?;
    (canonical.parent().map(Path::as_os_str) == Some(parent.as_os_str())).then_some(canonical)
}

#[cfg(test)]
mod tests {
    //! 実際のWindowsファイルシステムに架空ファイルを作り、登録結果を照合する。

    use super::*;

    /// 作業フォルダーは実在する通常のディレクトリだけを採用する。
    #[test]
    fn workspace_requires_a_verified_directory() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let physical = fs::canonicalize(dir.path())?;
        let root = physical
            .to_str()
            .and_then(|p| p.strip_prefix(r"\\?\"))
            .ok_or("試験フォルダーを確認できませんでした。")?;
        let folder = Path::new(root).join("Project");
        fs::create_dir(&folder)?;
        let file = folder.join("README.md");
        fs::write(&file, "")?;
        assert!(matches!(
            confirm_catalog(Observation::Workspace(folder.clone())),
            Observation::Workspace(path) if path == folder
        ));
        for invalid in [
            file,
            folder.with_file_name("project"),
            folder.join("Missing"),
            PathBuf::from(r"\\server\share\Project"),
        ] {
            assert!(matches!(
                confirm_catalog(Observation::Workspace(invalid)),
                Observation::Unavailable
            ));
        }
        Ok(())
    }

    /// OSが確認したドライブ表記を使い、ファイル名の表記と実在を厳密に照合する。
    #[test]
    fn catalog_uses_the_verified_dos_volume_and_exact_file_spelling()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let physical = fs::canonicalize(dir.path())?;
        let parent = physical
            .to_str()
            .and_then(|path| path.strip_prefix(r"\\?\"))
            .ok_or("試験フォルダーのローカルパスを確認できませんでした。")?;
        let file = Path::new(parent).join("ExactCase.txt");
        fs::write(&file, "")?;
        let file_text = file
            .to_str()
            .ok_or("試験ファイルのパスを確認できませんでした。")?;
        let mut lower_drive = file_text.to_owned();
        lower_drive
            .get_mut(..1)
            .ok_or("試験ドライブを確認できませんでした。")?
            .make_ascii_lowercase();
        assert!(matches!(
            confirm_catalog(Observation::File(lower_drive.into())),
            Observation::File(confirmed) if confirmed.as_os_str() == file.as_os_str()
        ));

        for candidate in [
            file.with_file_name("exactcase.txt"),
            format!(r"{parent}\.\ExactCase.txt").into(),
            file.with_file_name("Unconfirmed.txt"),
            PathBuf::from(parent),
        ] {
            assert!(matches!(
                confirm_catalog(Observation::File(candidate)),
                Observation::Unavailable
            ));
        }
        Ok(())
    }

    /// 標準の試験用ファイルを作り、照合器と元の登録パスを返す。
    fn fixtures(
        parent: &Path,
    ) -> Result<(TrialPaths, PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let a = parent.join("A.txt");
        let b = parent.join("B.txt");
        fs::write(&a, "")?;
        fs::write(&b, "")?;
        Ok((TrialPaths::new(a.as_os_str(), b.as_os_str())?, a, b))
    }

    /// 大小文字だけが異なる名前は、Windowsが実際に同じ物理パスとして開けた場合だけ一致する。
    #[test]
    fn requires_native_confirmation_for_ascii_case_variants()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (paths, a, _) = fixtures(dir.path())?;
        let variant = dir.path().join("a.TXT");
        assert!(
            matches!(paths.confirm(Observation::File(a.clone())), Observation::File(p) if p == a)
        );
        let observed = paths.confirm(Observation::File(variant.clone()));
        if fs::canonicalize(&variant).is_ok_and(|actual| {
            fs::canonicalize(&a)
                .is_ok_and(|registered| actual.as_os_str() == registered.as_os_str())
        }) {
            assert!(matches!(observed, Observation::File(p) if p == a));
            assert!(TrialPaths::new(a.as_os_str(), variant.as_os_str()).is_err());
        } else {
            assert!(!matches!(observed, Observation::File(_)));
            eprintln!(
                "この試験フォルダーでは、大小文字違いのパスを同じファイルとして確認できませんでした。"
            );
        }
        Ok(())
    }

    /// 類似名、別階層、隣のフォルダー、別ドライブの表記は試験対象に含めない。
    #[test]
    fn rejects_similar_paths_outside_registered_location() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("trial");
        fs::create_dir(&parent)?;
        let (paths, _, _) = fixtures(&parent)?;
        let sibling = dir.path().join("trial-other");
        let child = parent.join("child");
        fs::create_dir(&sibling)?;
        fs::create_dir(&child)?;
        let candidates = [
            parent.join("A-copy.txt"),
            sibling.join("A.txt"),
            child.join("A.txt"),
        ];
        for candidate in candidates {
            fs::write(&candidate, "")?;
            assert!(matches!(
                paths.confirm(Observation::File(candidate)),
                Observation::Outside
            ));
        }
        for suffix in [r"\.\A.txt", r"\A.txt\.", "/A.txt"] {
            let mut alias = parent.as_os_str().to_os_string();
            alias.push(suffix);
            assert!(matches!(
                paths.confirm(Observation::File(alias.into())),
                Observation::Outside
            ));
        }
        let other_drive = if paths.drive == b'Z' {
            r"Y:\trial\A.txt"
        } else {
            r"Z:\trial\A.txt"
        };
        assert!(matches!(
            paths.confirm(Observation::File(other_drive.into())),
            Observation::Outside
        ));
        Ok(())
    }

    /// 改名後の元パスは確認不能にし、新しい名前やハードリンク名へ計測を移さない。
    #[test]
    fn does_not_track_renames_or_hard_link_names() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (paths, a, _) = fixtures(dir.path())?;
        let link = dir.path().join("A-link.txt");
        fs::hard_link(&a, &link)?;
        assert!(matches!(
            paths.confirm(Observation::File(link)),
            Observation::Outside
        ));

        let renamed = dir.path().join("renamed.txt");
        fs::rename(&a, &renamed)?;
        assert!(matches!(
            paths.confirm(Observation::File(a)),
            Observation::Unavailable
        ));
        assert!(matches!(
            paths.confirm(Observation::File(renamed)),
            Observation::Outside
        ));
        Ok(())
    }
}

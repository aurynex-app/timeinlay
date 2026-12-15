//! 実体を確認できるローカルパスに限り、ファイルとフォルダーの種類を返す。

use std::fs;
use std::path::Path;

/// 存在しないパスやアクセスできないパスは種類を確定しない。
#[cfg(not(windows))]
pub fn file_type(path: &Path) -> Option<fs::FileType> {
    path.metadata().ok().map(|metadata| metadata.file_type())
}

/// Windowsの固定ドライブをルートから確認し、途中と末尾の再解析ポイントを辿らない。
#[cfg(windows)]
pub fn file_type(path: &Path) -> Option<fs::FileType> {
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};

    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW};
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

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
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: Win32が要求する末尾の区切りと終端のNULを付けたドライブのルートを渡す。
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return None;
    }
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        let metadata = fs::symlink_metadata(ancestor).ok()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
        if ancestor == path {
            return Some(metadata.file_type());
        }
        if !metadata.is_dir() {
            return None;
        }
    }
    None
}

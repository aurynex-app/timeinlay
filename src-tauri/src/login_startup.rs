//! 利用者が選択した場合にだけ、現在の実行ファイルをユーザーのログイン時起動へ登録する。

use tauri::AppHandle;

#[cfg(any(windows, target_os = "macos"))]
use std::{io, sync::Mutex};

#[cfg(any(windows, target_os = "macos"))]
pub(crate) const STARTUP_ARG: &str = "--login-startup";

#[cfg(any(windows, target_os = "macos"))]
const READ_ERROR: &str = "ログイン時起動の登録を確認できませんでした。";
#[cfg(any(windows, target_os = "macos"))]
const SAVE_ERROR: &str = "ログイン時起動の設定を変更できませんでした。もう一度お試しください。";
#[cfg(any(windows, target_os = "macos"))]
const CONFIRM_ERROR: &str = "ログイン時起動の設定を変更した結果を確認できませんでした。";

#[cfg(any(windows, target_os = "macos"))]
static LOGIN_STARTUP_LOCK: Mutex<()> = Mutex::new(());

/// 現在の実行ファイルを指定するOSの登録を確認する。非対応のOSでは値を返さない。
#[tauri::command]
pub(crate) async fn get_login_startup(app: AppHandle) -> Result<Option<bool>, &'static str> {
    #[cfg(any(windows, target_os = "macos"))]
    return tauri::async_runtime::spawn_blocking(move || {
        let _guard = LOGIN_STARTUP_LOCK.lock().map_err(|_| READ_ERROR)?;
        platform::is_registered(&app.config().identifier)
            .map(Some)
            .map_err(|_| READ_ERROR)
    })
    .await
    .map_err(|_| READ_ERROR)?;

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = app;
        Ok(None)
    }
}

/// 明示された変更をOSに反映し、読み直した登録が希望どおりの場合にだけ成功を返す。
#[tauri::command]
pub(crate) async fn set_login_startup(app: AppHandle, enabled: bool) -> Result<bool, &'static str> {
    #[cfg(any(windows, target_os = "macos"))]
    return tauri::async_runtime::spawn_blocking(move || {
        let _guard = LOGIN_STARTUP_LOCK.lock().map_err(|_| SAVE_ERROR)?;
        let identifier = &app.config().identifier;
        platform::set_registration(identifier, enabled).map_err(|_| SAVE_ERROR)?;
        let registered = platform::is_registered(identifier).map_err(|_| CONFIRM_ERROR)?;
        if registered == enabled {
            Ok(registered)
        } else {
            Err(CONFIRM_ERROR)
        }
    })
    .await
    .map_err(|_| CONFIRM_ERROR)?;

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (app, enabled);
        Err("この環境ではログイン時起動を設定できません。")
    }
}

/// まだ登録していない利用者について、保存先や項目が見つからない結果を許容する。
#[cfg(any(windows, target_os = "macos"))]
fn optional_registration<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
mod platform {
    //! Windowsで現在の利用者のRunキーにアプリ識別子の値だけを管理する。

    use std::env;
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ};
    use winreg::types::FromRegValue;

    use super::{STARTUP_ARG, optional_registration};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const MAX_COMMAND_LINE_UNITS: usize = 260;

    /// 空白を含むパスでも同じ実行ファイルが選ばれる形でRunのコマンド行を作る。
    fn command_line(executable: &Path) -> io::Result<OsString> {
        let path = executable.as_os_str();
        if !executable.is_absolute() || path.encode_wide().any(|ch| matches!(ch, 0 | 34)) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let mut command = OsString::from("\"");
        command.push(path);
        command.push("\" ");
        command.push(STARTUP_ARG);
        if command.encode_wide().count() > MAX_COMMAND_LINE_UNITS {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok(command)
    }

    /// 登録を照会し、以前の配置や他の引数を指す値は現在の登録として扱わない。
    pub(super) fn is_registered(identifier: &str) -> io::Result<bool> {
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let Some(run) =
            optional_registration(user.open_subkey_with_flags(RUN_KEY, KEY_QUERY_VALUE))?
        else {
            return Ok(false);
        };
        let Some(value) = optional_registration(run.get_raw_value(identifier))? else {
            return Ok(false);
        };
        if value.vtype != REG_SZ {
            return Ok(false);
        }
        let registered = OsString::from_reg_value(&value)?;
        Ok(registered == command_line(&env::current_exe()?)?)
    }

    /// 有効化では現在の実行ファイルを登録し、無効化では同じ識別子の値を取り除く。
    pub(super) fn set_registration(identifier: &str, enabled: bool) -> io::Result<()> {
        let user = RegKey::predef(HKEY_CURRENT_USER);
        if enabled {
            let command = command_line(&env::current_exe()?)?;
            let (run, _) = user.create_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?;
            run.set_value(identifier, &command)?;
        } else if let Some(run) =
            optional_registration(user.open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE))?
        {
            optional_registration(run.delete_value(identifier))?;
        }
        Ok(())
    }

    /// 空白や日本語を含むパスを引用し、Runキーの長さ上限を超えた登録は拒否する。
    #[test]
    fn command_line_preserves_path_and_enforces_length() -> io::Result<()> {
        let executable = Path::new(r"C:\試験 フォルダー\TimeInlay.exe");
        assert_eq!(
            command_line(executable)?,
            r#""C:\試験 フォルダー\TimeInlay.exe" --login-startup"#,
        );
        let long = format!(r"C:\{}\TimeInlay.exe", "a".repeat(MAX_COMMAND_LINE_UNITS));
        assert_eq!(
            command_line(Path::new(&long)).map_err(|error| error.kind()),
            Err(io::ErrorKind::InvalidInput),
        );
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    //! macOSの利用者のLaunchAgentsに、次のGUIログインで一度起動する設定を保存する。

    use std::env;
    use std::fs::{self, File};
    use std::io;
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Serialize};

    use super::{STARTUP_ARG, optional_registration};

    /// launchdへ渡す実行ファイルと引数を別々の値として保持する。
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "PascalCase", deny_unknown_fields)]
    struct LaunchAgent {
        label: String,
        program_arguments: [String; 2],
        run_at_load: bool,
        limit_load_to_session_type: String,
    }

    impl LaunchAgent {
        /// 現在の実行ファイルをGUIログインごとに一度起動する内容を作る。
        fn new(identifier: &str, executable: &Path) -> io::Result<Self> {
            let executable = executable
                .to_str()
                .filter(|_| executable.is_absolute())
                .ok_or(io::Error::from(io::ErrorKind::InvalidInput))?;
            Ok(Self {
                label: identifier.to_owned(),
                program_arguments: [executable.to_owned(), STARTUP_ARG.to_owned()],
                run_at_load: true,
                limit_load_to_session_type: "Aqua".to_owned(),
            })
        }

        /// 書き込みが途中で失敗した場合も、以前のplistまたは未登録の状態を維持する。
        fn save(&self, path: &Path) -> io::Result<()> {
            let directory = path
                .parent()
                .ok_or(io::Error::from(io::ErrorKind::InvalidInput))?;
            fs::create_dir_all(directory)?;
            let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
            plist::to_writer_xml(temporary.as_file_mut(), self).map_err(io::Error::other)?;
            temporary.as_file().sync_all()?;
            temporary.persist(path).map_err(|error| error.error)?;
            Ok(())
        }
    }

    /// 現在の利用者が管理する、アプリ識別子固有のplistのパスを返す。
    fn registration_path(identifier: &str) -> io::Result<PathBuf> {
        let home = env::home_dir()
            .filter(|path| path.is_absolute())
            .ok_or(io::Error::from(io::ErrorKind::NotFound))?;
        Ok(home
            .join("Library/LaunchAgents")
            .join(format!("{identifier}.plist")))
    }

    /// 登録を照会し、以前の配置や異なる引数を指定するplistを区別する。
    pub(super) fn is_registered(identifier: &str) -> io::Result<bool> {
        let Some(file) = optional_registration(File::open(registration_path(identifier)?))? else {
            return Ok(false);
        };
        let registered: LaunchAgent = plist::from_reader(file).map_err(io::Error::other)?;
        Ok(registered == LaunchAgent::new(identifier, &env::current_exe()?)?)
    }

    /// 指定した識別子のplistを追加または削除する。現在のセッションでは起動しない。
    pub(super) fn set_registration(identifier: &str, enabled: bool) -> io::Result<()> {
        let path = registration_path(identifier)?;
        if enabled {
            LaunchAgent::new(identifier, &env::current_exe()?)?.save(&path)?;
        } else {
            optional_registration(fs::remove_file(path))?;
        }
        Ok(())
    }

    /// XMLの記号を含むパスと独立した引数を、利用者の設定に触れずに確認する。
    #[test]
    fn launch_agent_preserves_program_arguments() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("app.example.timeinlay.plist");
        let executable = Path::new("/Applications/試験 & 開発 <確認>.app/Contents/MacOS/TimeInlay");
        let registered = LaunchAgent::new("app.example.timeinlay", executable)?;
        registered.save(&path)?;
        let actual: LaunchAgent = plist::from_file(path)?;
        assert_eq!(actual, registered);
        assert_eq!(actual.program_arguments[0], executable.to_string_lossy());
        assert_eq!(actual.program_arguments[1], "--login-startup");
        Ok(())
    }
}

//! 利用者が有効にしたWindows Terminal用プロファイルを、専用のJSON断片だけで管理する。

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use super::{
    TerminalPreference, TerminalScriptDiagnosis, remove_terminal_file, replace_terminal_file,
};

const PROFILE_NAME: &str = "TimeInlay PowerShell";
const PROFILE_GUID: &str = "{e969326a-c206-4f45-858d-285cabeb0dab}";
const FILE_NAME: &str = "timeinlay-powershell.json";
const MAX_FRAGMENT_BYTES: u64 = 16 * 1024;
const PROFILE_ERROR: &str =
    "Windows TerminalのTimeInlay PowerShellプロファイルを変更できませんでした。";
const CLEANUP_WARNING: &str = "ターミナル連携を無効にしました。専用プロファイルまたは接続ファイルの片付けを確認できませんでした。";

/// 開くシェルと、そのペインを現在の有効化世代へ参加させる初回実行だけを定義する。
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TerminalProfileFragment {
    profiles: [TerminalProfile; 1],
}

/// 他のプロファイルに影響せず、既定の入力ペイン照合に使うタイトル更新を許す。
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TerminalProfile {
    name: String,
    guid: String,
    commandline: String,
    #[serde(rename = "suppressApplicationTitle")]
    suppress_application_title: bool,
    elevate: bool,
}

/// Windows Terminalが現在の利用者向け断片を探す場所に、アプリ専用のパスを求める。
pub(super) fn registration_path(app: &AppHandle) -> io::Result<PathBuf> {
    let local = app.path().local_data_dir().map_err(io::Error::other)?;
    fragment_path(&local, &app.config().identifier)
}

/// アプリ識別子をディレクトリ名一つとして扱い、他の利用者設定を対象にしない。
fn fragment_path(local: &Path, identifier: &str) -> io::Result<PathBuf> {
    if !local.is_absolute()
        || identifier.is_empty()
        || identifier.starts_with('.')
        || identifier.ends_with('.')
        || !identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
    {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(local
        .join(r"Microsoft\Windows Terminal\Fragments")
        .join(identifier)
        .join(FILE_NAME))
}

/// 計測アダプターが照合するWindows標準PowerShellと、同梱の参加スクリプトを使う。
pub(super) fn expected(
    executable: &Path,
    endpoint: &Path,
    token: &str,
) -> io::Result<TerminalProfileFragment> {
    profile(
        &windows_powershell()?,
        &executable.with_file_name("connect-catalog.ps1"),
        endpoint,
        token,
    )
}

/// ペインの観測が照合するWindows標準PowerShellのパスだけを使う。
fn windows_powershell() -> io::Result<PathBuf> {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .map(|root| root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .ok_or_else(|| ErrorKind::NotFound.into())
}

/// 利用者のプロファイルやポリシーを変更せず、配布スクリプトの短い診断だけを実行する。
pub(super) fn diagnose_script(executable: &Path) -> TerminalScriptDiagnosis {
    use TerminalScriptDiagnosis::{Ready, Rejected, Restricted, Unavailable};

    let Ok(powershell) = windows_powershell() else {
        return Unavailable;
    };
    let script = executable.with_file_name("connect-catalog.ps1");
    let Some(script) = script.to_str().filter(|_| script.is_file()) else {
        return Unavailable;
    };
    let command = format!(
        "if ((Microsoft.PowerShell.Security\\Get-ExecutionPolicy) -eq 'Restricted') {{ [Console]::WriteLine('TimeInlayTerminalRestricted'); exit 0 }}; & '{}' -PolicyProbe",
        script.replace('\'', "''"),
    );
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(mut child) = Command::new(powershell)
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", &command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Unavailable;
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Unavailable;
            }
        }
    }
    let mut output = String::new();
    let Some(stdout) = child.stdout.take() else {
        return Unavailable;
    };
    if stdout.take(128).read_to_string(&mut output).is_err() {
        return Unavailable;
    }
    match output.trim_end_matches(['\r', '\n']) {
        "TimeInlayTerminalProbeReady" => Ready,
        "TimeInlayTerminalRestricted" => Restricted,
        _ => Rejected,
    }
}

/// 参加スクリプトを初回だけ実行し、その後も通常どおり操作できるペインを作る。
fn profile(
    powershell: &Path,
    script: &Path,
    endpoint: &Path,
    token: &str,
) -> io::Result<TerminalProfileFragment> {
    let [powershell, script, endpoint] = [powershell, script, endpoint].map(|path| {
        path.to_str().filter(|text| {
            // Terminalが環境変数を展開する前提で、実行ファイルと引数が別の値に展開されるパスを拒む。
            path.is_absolute()
                && !text.contains(['%', '"', '\0', '\r', '\n'])
                && !text.ends_with('\\')
        })
    });
    let (Some(powershell), Some(script), Some(endpoint)) = (powershell, script, endpoint) else {
        return Err(ErrorKind::InvalidInput.into());
    };
    if token.len() != 32 || !token.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let commandline = format!(
        "\"{powershell}\" -NoExit -File \"{script}\" -ReconnectFile \"{endpoint}\" -PairingToken {token} -ProfileStartup"
    );
    if commandline.len() > (MAX_FRAGMENT_BYTES / 2) as usize {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(TerminalProfileFragment {
        profiles: [TerminalProfile {
            name: PROFILE_NAME.to_owned(),
            guid: PROFILE_GUID.to_owned(),
            commandline,
            suppress_application_title: false,
            elevate: false,
        }],
    })
}

/// 過去に作った断片も識別し、無関係な同名ファイルを更新・削除しない。
fn load(path: &Path) -> io::Result<Option<TerminalProfileFragment>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file() || metadata.len() > MAX_FRAGMENT_BYTES {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FRAGMENT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    let fragment: TerminalProfileFragment = serde_json::from_slice(&bytes)?;
    let [profile] = &fragment.profiles;
    if (bytes.len() as u64) > MAX_FRAGMENT_BYTES
        || profile.guid != PROFILE_GUID
        || profile.name != PROFILE_NAME
    {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(Some(fragment))
}

/// 保存済みプロファイルが直接この版と同じ有効化世代を参照していることを確認する。
pub(super) fn is_registered(path: &Path, expected: &TerminalProfileFragment) -> io::Result<bool> {
    Ok(load(path)?.as_ref() == Some(expected))
}

/// 明示操作されたときだけWindows Terminalへアプリ専用の追加プロファイルを公開する。
pub(super) fn install(
    app: &AppHandle,
    executable: &Path,
    preference: &TerminalPreference,
    token: &str,
) -> Result<(), &'static str> {
    let path = registration_path(app).map_err(|_| PROFILE_ERROR)?;
    let fragment =
        expected(executable, &preference.endpoint(), token).map_err(|_| PROFILE_ERROR)?;
    install_at(&path, &fragment).map_err(|_| PROFILE_ERROR)
}

/// 正しい名前空間にUTF-8のJSONを一括で公開し、書きかけの断片を読ませない。
fn install_at(path: &Path, expected: &TerminalProfileFragment) -> io::Result<()> {
    let current = load(path)?;
    if current.as_ref() == Some(expected) {
        return Ok(());
    }
    let data = serde_json::to_vec_pretty(expected)?;
    let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    replace_terminal_file(path, &data)
}

/// 参加資格を取り消した後、所有を確認できるプロファイルと接続ファイルだけを片付ける。
pub(super) fn remove(app: &AppHandle, preference: &TerminalPreference) -> Option<&'static str> {
    let fragment = registration_path(app).and_then(|path| remove_owned_fragment(&path));
    let endpoint = remove_terminal_file(&preference.endpoint());
    (fragment.is_err() || endpoint.is_err()).then_some(CLEANUP_WARNING)
}

/// 壊れたファイルや別用途のプロファイルは所有を確認できないため、そのまま保存する。
fn remove_owned_fragment(path: &Path) -> io::Result<()> {
    if load(path)?.is_some() {
        remove_terminal_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! 一時フォルダーの断片だけで参加コマンド、登録状態、解除を検証する。

    use super::*;

    const TOKEN: &str = "7298bd0538ba4efda1c8c8cc21964a55";

    /// 空白や日本語を含むパスも別の引数として扱い、既定や他のプロファイルは含めない。
    #[test]
    fn serializes_only_the_dedicated_powershell_profile() -> io::Result<()> {
        let fragment = profile(
            Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            Path::new(r"C:\TimeInlay のテスト\connect-catalog.ps1"),
            Path::new(r"C:\アプリ データ\timeinlay.sqlite3.terminal-enabled.endpoint"),
            TOKEN,
        )?;
        let value = serde_json::to_value(fragment)?;
        let profiles = &value["profiles"];
        assert_eq!(profiles.as_array().unwrap().len(), 1);
        assert_eq!(profiles[0]["name"], PROFILE_NAME);
        assert_eq!(profiles[0]["guid"], PROFILE_GUID);
        assert_eq!(
            profiles[0]["commandline"].as_str(),
            Some(concat!(
                r#""C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe" -NoExit -File "C:\TimeInlay のテスト\connect-catalog.ps1" "#,
                r#"-ReconnectFile "C:\アプリ データ\timeinlay.sqlite3.terminal-enabled.endpoint" -PairingToken 7298bd0538ba4efda1c8c8cc21964a55 -ProfileStartup"#,
            ))
        );
        assert_eq!(profiles[0]["suppressApplicationTitle"], false);
        assert_eq!(profiles[0]["elevate"], false);
        assert!(value.get("defaultProfile").is_none());
        Ok(())
    }

    /// 登録・解除を一時領域で完結し、同名の異なる設定からは操作を拒む。
    #[test]
    fn adds_and_removes_only_its_own_fragment() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let local = directory.path();
        let preference = TerminalPreference::for_database(&local.join("timeinlay.sqlite3"))?;
        preference.remember(TOKEN)?;
        let fragment = profile(
            &local.join("powershell.exe"),
            &local.join("connect-catalog.ps1"),
            &preference.endpoint(),
            TOKEN,
        )?;
        let path = fragment_path(local, "com.timeinlay.fragment-test")?;
        assert_eq!(path, local.join(r"Microsoft\Windows Terminal\Fragments\com.timeinlay.fragment-test\timeinlay-powershell.json"));
        assert!(!is_registered(&path, &fragment)?);
        assert!(!path.parent().unwrap().exists());
        assert!(fragment_path(local, "../other").is_err());
        install_at(&path, &fragment)?;
        assert!(is_registered(&path, &fragment)?);
        let neighboring = path.with_file_name("another.json");
        fs::write(&neighboring, b"neighbor")?;
        preference.forget()?;
        remove_owned_fragment(&path)?;
        assert!(!path.exists());
        assert_eq!(preference.read()?, None);
        assert_eq!(fs::read(&neighboring)?, b"neighbor");

        for other in [
            b"{\"profiles\":[{\"name\":\"Other\"}]}".as_slice(),
            b"{\"profiles\":[",
        ] {
            preference.remember(TOKEN)?;
            fs::write(&path, other)?;
            assert!(install_at(&path, &fragment).is_err());
            preference.forget()?;
            assert!(remove_owned_fragment(&path).is_err());
            assert_eq!(preference.read()?, None);
            assert_eq!(fs::read(&path)?, other);
        }
        Ok(())
    }
}

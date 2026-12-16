# 現在のPowerShellの作業場所を、指定された試験フォルダーと照合する。
# シェルの現在値だけを扱い、Windows Terminalの選択タブや前面作業の確定は行わない。
param(
    [string] $FixtureA,
    [string] $FixtureB,
    [switch] $CodeOnly
)

<# 固定ドライブ上の絶対パスを検証し、各階層が既存の通常ディレクトリである場合だけ返す。 #>
function Confirm-TrialDirectory {
    param([string] $Path)

    if ($Path -cnotmatch '^[A-Za-z]:\\') {
        return
    }

    try {
        $fullPath = [System.IO.Path]::GetFullPath($Path)
        if (-not [string]::Equals($Path, $fullPath, [System.StringComparison]::Ordinal)) {
            return
        }

        $root = [System.IO.Path]::GetPathRoot($fullPath)
        $drive = [System.IO.DriveInfo]::new($root)
        $name = [System.IO.Path]::GetFileName($fullPath)
        if ($drive.DriveType -ne [System.IO.DriveType]::Fixed -or -not $name -or $name.Contains('~')) {
            return
        }

        $directory = $root
        foreach ($part in $fullPath.Substring($root.Length).Split('\')) {
            $directory = [System.IO.Path]::Combine($directory, $part)
            $attributes = [System.IO.File]::GetAttributes($directory)
            if (-not ($attributes -band [System.IO.FileAttributes]::Directory) -or
                ($attributes -band [System.IO.FileAttributes]::ReparsePoint)) {
                return
            }
        }

        return $fullPath
    } catch {
        return
    }
}

$directoryA = Confirm-TrialDirectory $FixtureA
$directoryB = Confirm-TrialDirectory $FixtureB
if (-not $directoryA -or -not $directoryB -or
    -not [string]::Equals([System.IO.Path]::GetDirectoryName($directoryA),
        [System.IO.Path]::GetDirectoryName($directoryB), [System.StringComparison]::Ordinal) -or
    [string]::Equals($directoryA, $directoryB, [System.StringComparison]::OrdinalIgnoreCase)) {
    if (-not $CodeOnly) {
        Write-Output '試験フォルダーAとBには、固定ドライブの同じ親フォルダーにある異なる既存ディレクトリを絶対パスで指定してください。'
    }
    return
}

$locationCode = 'u'
try {
    $location = Microsoft.PowerShell.Management\Get-Location -ErrorAction Stop
    if ($location.Provider.Name -ceq 'FileSystem') {
        $path = $location.ProviderPath
        if ([string]::Equals($path, $directoryA, [System.StringComparison]::Ordinal)) {
            $locationCode = 'a'
        } elseif ([string]::Equals($path, $directoryB, [System.StringComparison]::Ordinal)) {
            $locationCode = 'b'
        } elseif ($path -cmatch '^(?:[A-Za-z]:\\|\\\\[^\\]+\\[^\\]+)') {
            $locationCode = 'o'
        }
    }
} catch {
    # 作業場所の取得時に発生したエラーは、パスを出力せず不明として扱う。
}

if ($CodeOnly) {
    Write-Output $locationCode
    return
}

$locationStatus = switch ($locationCode) {
    'a' { '試験フォルダーA' }
    'b' { '試験フォルダーB' }
    'o' { '既知の試験対象外ディレクトリ' }
    default { '作業ディレクトリ不明' }
}

$sessionId = [guid]::Empty
$terminalMarker = 'なし'
if ([guid]::TryParseExact($env:WT_SESSION, 'D', [ref] $sessionId) -and $sessionId -ne [guid]::Empty) {
    $terminalMarker = 'あり'
}
Write-Output "作業場所の診断: $locationStatus / Windows Terminalのセッション識別子候補: $terminalMarker"

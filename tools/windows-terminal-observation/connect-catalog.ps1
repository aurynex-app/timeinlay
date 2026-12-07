# 明示操作で現在のWindows PowerShellを案件計測につなぎ、入力待ちの作業場所だけを返す。
[CmdletBinding(DefaultParameterSetName = 'Connect')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Connect')]
    [string] $PipeName,
    [Parameter(Mandatory, ParameterSetName = 'Reconnect')]
    [string] $ReconnectFile,
    [Parameter(Mandatory, ParameterSetName = 'Reconnect')]
    [string] $PairingToken,
    [Parameter(ParameterSetName = 'Reconnect')]
    [switch] $ProfileStartup,
    [Parameter(Mandatory, ParameterSetName = 'Disconnect')]
    [switch] $Disconnect,
    [Parameter(Mandatory, ParameterSetName = 'PolicyProbe')]
    [switch] $PolicyProbe
)

# 実行可否の確認は連携状態や端末設定に触れる前に終える。
if ($PolicyProbe) {
    [Console]::WriteLine('TimeInlayTerminalProbeReady')
    return
}

<# 変更したタイトルが残っているときだけ、シェル側の元のタイトルに戻す。 #>
function Restore-TimeInlayTitle {
    param($State)
    if ($null -ne $State.Marker -and [Console]::Title -ceq $State.Marker) {
        [Console]::Title = $State.OriginalTitle
    }
    $State.Marker = $null
}

<# 現在のランスペースから、今回の照会値と作業場所だけを固定長UTF-8応答にする。 #>
function New-TimeInlayLocation {
    param($State)
    $kind = [char]$State.Request[0]
    $nonce = [Text.Encoding]::ASCII.GetString($State.Request, 1, 32)
    if ($kind -cnotin @('f', 'l') -or $nonce -cnotmatch '\A[0-9a-f]{32}\z') {
        throw '案件計測の照会を確認できませんでした。'
    }
    $marker = 'TimeInlay-' + $nonce
    if ($null -eq $State.Marker -or [Console]::Title -cne $State.Marker) {
        $State.OriginalTitle = [Console]::Title
    }
    [Console]::Title = $marker
    $State.Marker = $marker

    $response = [byte[]]::new(8259)
    [Array]::Copy($State.Request, 1, $response, 0, 32)
    [Array]::Copy($State.SessionKey, 0, $response, 8227, 32)
    if ($kind -ceq 'f') {
        $response[32] = [byte][char]'f'
        return ,$response
    }
    $response[32] = [byte][char]'n'
    try {
        $location = Microsoft.PowerShell.Management\Get-Location -ErrorAction Stop
        if ($location.Provider.Name -cne 'FileSystem') {
            $response[32] = [byte][char]'u'
        } elseif ($location.ProviderPath -cmatch '\A[A-Za-z]:\\') {
            $path = [Text.UTF8Encoding]::new($false, $true).GetBytes($location.ProviderPath)
            if ($path.Length -le 8192) {
                $response[32] = [byte][char]'p'
                $response[33] = [byte]($path.Length -band 255)
                $response[34] = [byte]($path.Length -shr 8)
                [Array]::Copy($path, 0, $response, 35, $path.Length)
            }
        }
    } catch {
        # 取得に失敗しても、場所や下位エラーの内容を画面や通信へ出さない。
    }
    return ,$response
}

<# 設定の原子的な交換を妨げず、固定長の通知しか受け取らない。 #>
function Read-TimeInlayMarker {
    param([string] $Path, [int] $Limit)
    $file = $null
    try {
        $share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
        $file = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, $share)
        $bytes = [byte[]]::new($Limit + 1)
        $length = 0
        while ($length -lt $bytes.Length) {
            $count = $file.Read($bytes, $length, $bytes.Length - $length)
            if ($count -eq 0) { break }
            $length += $count
        }
        if ($length -le $Limit) {
            return [Text.Encoding]::ASCII.GetString($bytes, 0, $length)
        }
    } catch [IO.FileNotFoundException] {
    } catch [IO.DirectoryNotFoundException] {
    } finally {
        if ($null -ne $file) { $file.Dispose() }
    }
}

<# 有効化が続く間だけ、現在の起動の接続名を使う。本体が未起動なら接続名の公開を待つ。 #>
function Get-TimeInlayEndpoint {
    param($State)
    $token = & $State.ReadMarker $State.PreferenceFile 32
    if ($token -cne $State.PairingToken) {
        $State.Active = $false
        return
    }
    $text = & $State.ReadMarker $State.ReconnectFile 82
    if ($text -cmatch '\A([0-9A-Za-z]{32})\n(TimeInlayCatalog-[0-9a-f]{32})\z' -and
        $Matches[1] -ceq $State.PairingToken) {
        return $Matches[2]
    }
}

<# パイプの一時切断はランスペースの参加と分けて扱い、古い要求やタイトルを破棄する。 #>
function Reset-TimeInlayPipe {
    param($State)
    if ($null -ne $State.Pipe) {
        $State.Pipe.Dispose()
    }
    $State.Pipe = $null
    $State.Connect = $null
    $State.ConnectedName = $null
    $State.Read = $null
    $State.Write = $null
    $State.Offset = 0
    try {
        & $State.RestoreTitle $State
    } catch {}
}

<# Windowsの現在のログオンセッションから、リモート名を使わず接続を始める。 #>
function New-TimeInlayPipe {
    param([string] $Name)
    [IO.Pipes.NamedPipeClientStream]::new('.', $Name, [IO.Pipes.PipeDirection]::InOut,
        [IO.Pipes.PipeOptions]::Asynchronous, [Security.Principal.TokenImpersonationLevel]::Identification)
}

<# 接続を閉じた後、登録した購読とイベントジョブだけを解除する。 #>
function Close-TimeInlayCatalog {
    param($State)
    $State.Active = $false
    & $State.ResetPipe $State
    if ($null -ne $State.Job) {
        $subscribers = Microsoft.PowerShell.Utility\Get-EventSubscriber -SourceIdentifier 'PowerShell.OnIdle' -ErrorAction SilentlyContinue
        foreach ($subscriber in $subscribers) {
            if ($null -ne $subscriber.Action -and $subscriber.Action.InstanceId -eq $State.Job.InstanceId) {
                Microsoft.PowerShell.Utility\Unregister-Event -SubscriptionId $subscriber.SubscriptionId -ErrorAction SilentlyContinue
            }
        }
        Microsoft.PowerShell.Core\Remove-Job -Job $State.Job -Force -ErrorAction SilentlyContinue
    }
}

$existing = Get-Variable -Name 'TimeInlayCatalogShell' -Scope Global -ErrorAction SilentlyContinue
if ($null -ne $existing -and $null -ne $existing.Value) {
    if (-not $Disconnect -and $existing.Value.Active) {
        Write-Output 'このPowerShellはすでに案件計測に接続しています。切り替えるには-Disconnectを実行します。'
        return
    }
    Close-TimeInlayCatalog $existing.Value
    Remove-Variable -Name 'TimeInlayCatalogShell' -Scope Global -ErrorAction SilentlyContinue
}
if ($Disconnect) {
    Write-Output 'このPowerShellの案件計測接続を解除しました。'
    return
}

$sessionId = [guid]::Empty
$reconnect = $PSCmdlet.ParameterSetName -ceq 'Reconnect'
if (($reconnect -and ($ReconnectFile -cnotmatch '\A[A-Za-z]:\\.*\.terminal-enabled\.endpoint\z' -or
            $PairingToken -cnotmatch '\A[0-9A-Za-z]{32}\z')) -or
    (-not $reconnect -and $PipeName -cnotmatch '\ATimeInlayCatalog-[0-9a-f]{32}\z') -or
    -not [guid]::TryParseExact($env:WT_SESSION, 'D', [ref] $sessionId) -or
    $sessionId -eq [guid]::Empty -or $PSVersionTable.PSEdition -cne 'Desktop' -or
    $Host.Name -cne 'ConsoleHost') {
    Write-Output 'Windows TerminalのWindows PowerShellでターミナル連携を有効にしてください。'
    return
}
if ($ProfileStartup -and -not (Get-Module -Name PSReadLine)) {
    Microsoft.PowerShell.Core\Import-Module -Name PSReadLine -ErrorAction SilentlyContinue
}
if (-not (Get-Module -Name PSReadLine)) {
    Write-Output 'ターミナル連携にはPSReadLineが必要です。'
    return
}

$state = $null
try {
    $request = [byte[]]::new(33)
    $preferenceFile = $null
    if ($reconnect) {
        $preferenceFile = $ReconnectFile.Substring(0, $ReconnectFile.Length - '.endpoint'.Length)
    }
    $state = [pscustomobject]@{
        Active = $true
        Pipe = $null
        Connect = $null
        ConnectedName = $null
        ReconnectFile = $ReconnectFile
        PreferenceFile = $preferenceFile
        PairingToken = $PairingToken
        LastEndpointRead = -1000L
        Request = $request
        SessionKey = [Text.Encoding]::ASCII.GetBytes([guid]::NewGuid().ToString('N'))
        Reply = ${function:New-TimeInlayLocation}
        RestoreTitle = ${function:Restore-TimeInlayTitle}
        ReadMarker = ${function:Read-TimeInlayMarker}
        ReadEndpoint = ${function:Get-TimeInlayEndpoint}
        ResetPipe = ${function:Reset-TimeInlayPipe}
        NewPipe = ${function:New-TimeInlayPipe}
        Marker = $null
        OriginalTitle = $null
        Offset = 0
        Read = $null
        Write = $null
        Job = $null
    }
    if ($reconnect) {
        $PipeName = & $state.ReadEndpoint $state
    }
    if (-not $state.Active) {
        throw '明示したターミナル連携が無効です。'
    }
    if (-not [string]::IsNullOrEmpty($PipeName)) {
        $state.Pipe = & $state.NewPipe $PipeName
        if ($reconnect) {
            $state.ConnectedName = $PipeName
            $state.Connect = $state.Pipe.ConnectAsync(1000)
        } else {
            $state.Pipe.Connect(4000)
            $state.Read = $state.Pipe.ReadAsync($request, 0, $request.Length)
        }
    }
    $action = {
        $ErrorActionPreference = 'Stop'
        $state = $script:timeInlayCatalogPromptState
        if ($null -eq $state -or -not $state.Active) {
            return
        }
        try {
            if (-not [string]::IsNullOrEmpty($state.ReconnectFile)) {
                $now = [Diagnostics.Stopwatch]::GetTimestamp()
                if ($now - $state.LastEndpointRead -ge [Diagnostics.Stopwatch]::Frequency) {
                    $state.LastEndpointRead = $now
                    $endpoint = & $state.ReadEndpoint $state
                    if (-not $state.Active) {
                        & $state.ResetPipe $state
                        Microsoft.PowerShell.Utility\Unregister-Event -SubscriptionId $eventSubscriber.SubscriptionId -ErrorAction SilentlyContinue
                        return
                    }
                    if ($state.ConnectedName -cne $endpoint) {
                        & $state.ResetPipe $state
                        if (-not [string]::IsNullOrEmpty($endpoint)) {
                            $state.Pipe = & $state.NewPipe $endpoint
                            $state.ConnectedName = $endpoint
                            $state.Connect = $state.Pipe.ConnectAsync(1000)
                        }
                    }
                }
                if ($null -eq $state.Pipe) { return }
                if ($null -ne $state.Connect) {
                    if (-not $state.Connect.IsCompleted) { return }
                    $null = $state.Connect.GetAwaiter().GetResult()
                    $state.Connect = $null
                    $state.Read = $state.Pipe.ReadAsync($state.Request, 0, $state.Request.Length)
                }
            }
            if ($null -ne $state.Write) {
                if (-not $state.Write.IsCompleted) {
                    return
                }
                $null = $state.Write.GetAwaiter().GetResult()
                $state.Write = $null
            }
            while ($state.Read.IsCompleted) {
                $count = $state.Read.GetAwaiter().GetResult()
                if ($count -eq 0) {
                    throw '案件計測との接続が終了しました。'
                }
                $state.Offset += $count
                if ($state.Offset -eq $state.Request.Length) {
                    $reply = & $state.Reply $state
                    $state.Write = $state.Pipe.WriteAsync($reply, 0, $reply.Length)
                    $state.Offset = 0
                }
                $state.Read = $state.Pipe.ReadAsync(
                    $state.Request, $state.Offset, $state.Request.Length - $state.Offset)
                if ($null -ne $state.Write) {
                    return
                }
            }
        } catch {
            & $state.ResetPipe $state
            if ([string]::IsNullOrEmpty($state.ReconnectFile)) {
                $state.Active = $false
                Microsoft.PowerShell.Utility\Unregister-Event -SubscriptionId $eventSubscriber.SubscriptionId -ErrorAction SilentlyContinue
            }
        }
    }
    # PSReadLineの入力待ち通知で完了済みI/Oだけを処理し、通常のプロンプトを維持する。
    $state.Job = Microsoft.PowerShell.Utility\Register-EngineEvent -SourceIdentifier 'PowerShell.OnIdle' -Action $action -ErrorAction Stop
    & $state.Job.Module {
        param($connection)
        $script:timeInlayCatalogPromptState = $connection
    } $state
    Set-Variable -Scope Global -Name 'TimeInlayCatalogShell' -Value $state -ErrorAction Stop
    Write-Output 'このPowerShellの案件計測への参加を有効にしました。解除するには同じスクリプトを-Disconnectで実行します。'
} catch {
    if ($null -ne $state) {
        Close-TimeInlayCatalog $state
    }
    Write-Output '案件計測に接続できませんでした。接続名とTimeInlayの起動を確認してください。'
}

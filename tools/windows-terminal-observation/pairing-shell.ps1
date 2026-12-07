# 試験用PowerShellの現在位置を照合し、名前付きパイプで場所の区分だけを返す。
# Windows Terminalで明示的に起動した試験プロセスの中で実行する。
param(
    [string] $PipeName,
    [string] $FixtureA,
    [string] $FixtureB,
    [switch] $TrialUnknownLocation,
    [switch] $TrialPrompt
)

<# このランスペースの場所を調べ、検証済みの照会値と区分だけを固定長の応答にする。 #>
function New-TrialReply {
    param([byte[]] $NonceBytes, [string] $LocationProbe, [string] $FixtureA, [string] $FixtureB)

    $nonce = [Text.Encoding]::ASCII.GetString($NonceBytes)
    if ($nonce -cnotmatch '\A[0-9a-f]{32}\z') {
        throw '試験用の照会を確認できませんでした。'
    }

    [Console]::Title = 'TimeInlay-' + $nonce
    $status = & $LocationProbe -FixtureA $FixtureA -FixtureB $FixtureB -CodeOnly
    if ($status -cnotin @('a', 'b', 'o', 'u')) {
        throw '試験フォルダーを確認できませんでした。'
    }

    $reply = [byte[]]::new(33)
    [Array]::Copy($NonceBytes, $reply, $NonceBytes.Length)
    $reply[32] = [byte][char]$status
    return ,$reply
}

<# 入力待ちの同じランスペースで、受信済みの試験照会だけに応答する購読を開始する。 #>
function Start-TrialPrompt {
    param([IO.Pipes.NamedPipeClientStream] $Pipe, [string] $LocationProbe, [string] $FixtureA, [string] $FixtureB)

    $nonceBytes = [byte[]]::new(32)
    $state = [pscustomobject]@{
        Pipe = $Pipe
        NonceBytes = $nonceBytes
        ReplyBuilder = ${function:New-TrialReply}
        LocationProbe = $LocationProbe
        FixtureA = $FixtureA
        FixtureB = $FixtureB
        Offset = 0
        Read = $Pipe.ReadAsync($nonceBytes, 0, $nonceBytes.Length)
        Write = $null
    }
    $onIdle = {
        $ErrorActionPreference = 'Stop'
        $state = $script:timeInlayPromptState
        if ($null -eq $state) {
            return
        }
        try {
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
                    if ($state.Offset -ne 0) {
                        throw '照会の途中で接続が終了しました。'
                    }
                    $state.Pipe.Dispose()
                    [Environment]::Exit(0)
                }

                $state.Offset += $count
                if ($state.Offset -eq $state.NonceBytes.Length) {
                    $reply = & $state.ReplyBuilder $state.NonceBytes $state.LocationProbe $state.FixtureA $state.FixtureB
                    $state.Write = $state.Pipe.WriteAsync($reply, 0, $reply.Length)
                    $state.Offset = 0
                    $state.Read = $state.Pipe.ReadAsync($state.NonceBytes, 0, $state.NonceBytes.Length)
                    return
                }

                $state.Read = $state.Pipe.ReadAsync(
                    $state.NonceBytes, $state.Offset, $state.NonceBytes.Length - $state.Offset)
            }
        } catch {
            $state.Pipe.Dispose()
            [Console]::Error.WriteLine('試験用PowerShellとの照会を続けられませんでした。')
            [Environment]::Exit(1)
        }
    }

    # PSReadLineが入力を待っている間に発生するOnIdleで、完了済みのパイプI/Oだけを処理する。
    $job = Microsoft.PowerShell.Utility\Register-EngineEvent -SourceIdentifier PowerShell.OnIdle -Action $onIdle
    # Windows PowerShellはActionを専用モジュールで実行するため、接続状態もその内部に置く。
    & $job.Module {
        param($state)
        $script:timeInlayPromptState = $state
    } $state
}

$ErrorActionPreference = 'Stop'
$sessionId = [guid]::Empty
if ($PipeName -cnotmatch '\ATimeInlayPipe-[0-9a-f]{32}\z' -or
    -not [guid]::TryParseExact($env:WT_SESSION, 'D', [ref] $sessionId) -or
    $sessionId -eq [guid]::Empty) {
    [Console]::Error.WriteLine('試験用Windows Terminalの接続先を確認できませんでした。')
    exit 1
}

$locationProbe = Join-Path $PSScriptRoot 'location.ps1'
$pipe = $null
$promptOwnsPipe = $false
try {
    if ($TrialUnknownLocation) {
        Microsoft.PowerShell.Management\Set-Location -LiteralPath 'HKCU:\'
    }
    $pipeOptions = [IO.Pipes.PipeOptions]::None
    if ($TrialPrompt) {
        # プロファイルに触れず、この試験シェル内の入力履歴ファイルだけを無効にする。
        Microsoft.PowerShell.Core\Import-Module PSReadLine -Global
        $historyPath = Join-Path $FixtureA "timeinlay-$([guid]::NewGuid().ToString('N')).history"
        PSReadLine\Set-PSReadLineOption -HistorySaveStyle SaveNothing -HistorySavePath $historyPath
        $pipeOptions = [IO.Pipes.PipeOptions]::Asynchronous
    }
    $pipe = [IO.Pipes.NamedPipeClientStream]::new('.', $PipeName, [IO.Pipes.PipeDirection]::InOut,
        $pipeOptions, [Security.Principal.TokenImpersonationLevel]::Identification)
    $pipe.Connect(4000)
    if ($TrialPrompt) {
        Start-TrialPrompt $pipe $locationProbe $FixtureA $FixtureB
        $promptOwnsPipe = $true
        return
    }
    $nonceBytes = [byte[]]::new(32)
    while ($true) {
        $offset = 0
        while ($offset -lt $nonceBytes.Length) {
            $count = $pipe.Read($nonceBytes, $offset, $nonceBytes.Length - $offset)
            if ($count -eq 0) {
                if ($offset -eq 0) {
                    return
                }
                throw '照会の途中で接続が終了しました。'
            }
            $offset += $count
        }

        $reply = New-TrialReply $nonceBytes $locationProbe $FixtureA $FixtureB
        $pipe.Write($reply, 0, $reply.Length)
    }
} catch {
    [Console]::Error.WriteLine('試験用PowerShellとの照会を続けられませんでした。')
    exit 1
} finally {
    if ($null -ne $pipe -and -not $promptOwnsPipe) {
        $pipe.Dispose()
    }
}

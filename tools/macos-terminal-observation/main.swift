// macOS標準Terminalの選択タブを照合し、明示操作時だけオートメーションを要求する。

import Darwin
import Foundation

/// 照合できなかった理由を、識別子やパスを含まない表示にする。
private enum ProbeFailure: Error {
    case invalidArguments
    case terminalNotInFront
    case permissionUnavailable
    case terminalUnavailable
    case shellUnavailable
    case otherTab
    case directoryUnavailable

    /// 失敗した条件に応じた試験結果を返す。
    var message: String {
        switch self {
        case .invalidArguments:
            return "異なる既存フォルダーA・Bを絶対パスで指定してください。\n\(usage)"
        case .terminalNotInFront:
            return "前面アプリが標準Terminalではありません。"
        case .permissionUnavailable:
            return "標準Terminalの自動操作の許可を確認できませんでした。"
        case .terminalUnavailable:
            return "標準Terminalの選択タブを確認できませんでした。"
        case .shellUnavailable:
            return "この試験を起動したシェルのTTYを確認できませんでした。"
        case .otherTab:
            return "選択タブが、この試験を起動したシェルの端末と一致しませんでした。"
        case .directoryUnavailable:
            return "選択タブとシェルの端末は一致しましたが、作業フォルダーを確認できませんでした。"
        }
    }
}

private let usage = """
実行方法 timeinlay-terminal-probe [--fixtures <Aの絶対パス> <Bの絶対パス>]
許可要求 timeinlay-terminal-probe --request-automation
"""

/// 指定時だけ試験フォルダーを解決する。引数なしの場合はTTYの照合だけを行う。
private func parseFixtures(_ arguments: [String]) throws -> TerminalFixtures? {
    if arguments.isEmpty {
        return nil
    }
    guard arguments.count == 3, arguments[0] == "--fixtures",
          let fixtures = TerminalFixtures(a: arguments[1], b: arguments[2]) else {
        throw ProbeFailure.invalidArguments
    }
    return fixtures
}

/// 選択タブのTTYを取得し、対象の切替や権限不足を曖昧な成功にしない。
private func readSelectedTTY(from terminal: FrontTerminal) throws -> String {
    switch terminal.selectedTTY() {
    case .confirmed(let tty):
        return tty
    case .permissionUnavailable:
        throw ProbeFailure.permissionUnavailable
    case .unavailable:
        throw ProbeFailure.terminalUnavailable
    }
}

/// 同じ前面タブと起動元の端末を前後で照合し、合格した場合だけ作業場所の区分を返す。
private func runProbe(_ arguments: [String]) throws -> String {
    let fixtures = try parseFixtures(arguments)
    let terminal: FrontTerminal
    switch FrontTerminalProbe.inspect() {
    case .terminal(let application):
        terminal = application
    case .otherApplication:
        throw ProbeFailure.terminalNotInFront
    case .unavailable:
        throw ProbeFailure.terminalUnavailable
    }
    guard let shellTTY = TerminalShell.currentTTY() else {
        throw ProbeFailure.shellUnavailable
    }
    guard try readSelectedTTY(from: terminal) == shellTTY else {
        throw ProbeFailure.otherTab
    }

    let directory = fixtures.map { TerminalShell.currentDirectory(in: $0) }
    guard try readSelectedTTY(from: terminal) == shellTTY else {
        throw ProbeFailure.otherTab
    }
    guard TerminalShell.currentTTY() == shellTTY else {
        throw ProbeFailure.shellUnavailable
    }

    let matched = "選択タブとシェルの端末が一致しました。"
    switch directory {
    case .none:
        return matched
    case .some(.a):
        return matched + " 作業フォルダーはAです。"
    case .some(.b):
        return matched + " 作業フォルダーはBです。"
    case .some(.outside):
        return matched + " 作業フォルダーは試験対象外です。"
    case .some(.unavailable):
        throw ProbeFailure.directoryUnavailable
    }
}

let arguments = Array(CommandLine.arguments.dropFirst())
if arguments == ["--catalog-stream"] {
    exit(runCatalogStream())
} else if arguments == ["--request-automation"] {
    exit(TerminalAutomationResult.request().rawValue)
} else if arguments == ["--help"] {
    print(usage)
} else {
    do {
        print(try runProbe(arguments))
    } catch let failure as ProbeFailure {
        print(failure.message)
        exit(EXIT_FAILURE)
    } catch {
        print("標準Terminalの診断を続けられませんでした。")
        exit(EXIT_FAILURE)
    }
}

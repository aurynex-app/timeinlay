// macOSの観測候補を現地で調べるために、信号の受信時刻と入力の経過だけを表示する。

import AppKit
import CoreFoundation
import Darwin
import Dispatch
import Foundation

/// 現在の前面アプリを、試験に必要な三つの状態に絞って返す。
private func foregroundLabel() -> String {
    guard let identifier = NSWorkspace.shared.frontmostApplication?.bundleIdentifier else {
        return "確認不能"
    }
    return identifier == "com.microsoft.VSCode" ? "VS Code" : "対象外"
}

/// 診断用の一行を表示する。通知の内容、アプリ名、PID、入力文字は読み出さない。
private func writeSample(_ label: String) {
    let now = Date()
    let age = timeinlayInputAgeSeconds()
    let inputAge = age.isFinite && age >= 0
        ? String(format: "%.3f秒", age)
        : "取得不可"
    let formatter = ISO8601DateFormatter()
    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    let line = "\(formatter.string(from: now))\t\(label)\t前面=\(foregroundLabel())\tセッションの最終操作から=\(inputAge)\n"
    FileHandle.standardOutput.write(Data(line.utf8))
}

/// 非公開の通知名を使う実機調査用の受け口。受信結果は候補として表示する。
private final class ScreenHints: NSObject {
    /// ロック候補の受信時刻を表示する。
    @objc func onLock(_ notification: Notification) {
        writeSample("画面ロック候補通知")
    }

    /// 解除候補の受信時刻を表示する。
    @objc func onUnlock(_ notification: Notification) {
        writeSample("画面ロック解除候補通知")
    }
}

/// 通知の受信と1秒ごとの観測を実行し、終了時に監視を解除する。
private func runProbe() {
    let workspaceCenter = NSWorkspace.shared.notificationCenter
    let workspaceEvents: [(Notification.Name, String)] = [
        (NSWorkspace.didActivateApplicationNotification, "前面アプリの切替通知"),
        (NSWorkspace.willSleepNotification, "システムのスリープ通知"),
        (NSWorkspace.didWakeNotification, "システムの復帰通知"),
        (NSWorkspace.screensDidSleepNotification, "ディスプレイのスリープ通知"),
        (NSWorkspace.screensDidWakeNotification, "ディスプレイの復帰通知"),
        (NSWorkspace.sessionDidResignActiveNotification, "ユーザーセッションの非アクティブ通知"),
        (NSWorkspace.sessionDidBecomeActiveNotification, "ユーザーセッションのアクティブ通知"),
    ]
    let observers = workspaceEvents.map { name, label in
        workspaceCenter.addObserver(forName: name, object: nil, queue: .main) { _ in
            writeSample(label)
        }
    }

    // OSの公開契約に含まれない候補。観測のみ行い、計測の開始・停止には使わない。
    let distributedCenter = DistributedNotificationCenter.default()
    let screenHints = ScreenHints()
    distributedCenter.addObserver(
        screenHints,
        selector: #selector(ScreenHints.onLock(_:)),
        name: Notification.Name("com.apple.screenIsLocked"),
        object: nil,
        suspensionBehavior: .deliverImmediately
    )
    distributedCenter.addObserver(
        screenHints,
        selector: #selector(ScreenHints.onUnlock(_:)),
        name: Notification.Name("com.apple.screenIsUnlocked"),
        object: nil,
        suspensionBehavior: .deliverImmediately
    )

    let timer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in
        writeSample("定期観測")
    }
    let stopSources = [SIGINT, SIGTERM].map { stopSignal in
        _ = signal(stopSignal, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: stopSignal, queue: .main)
        source.setEventHandler { CFRunLoopStop(CFRunLoopGetMain()) }
        source.resume()
        return source
    }
    defer {
        stopSources.forEach { $0.cancel() }
        timer.invalidate()
        distributedCenter.removeObserver(screenHints)
        observers.forEach { workspaceCenter.removeObserver($0) }
    }

    writeSample("観測開始")
    CFRunLoopRun()
    writeSample("観測終了")
}

runProbe()

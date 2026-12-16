// 対話セッションと画面ロックの情報だけを、macOSの計測ヘルパーで共通に確認する。

import CoreFoundation
import CoreGraphics
import Darwin
import Foundation
import IOKit

/// 現在のユーザーが画面を操作できるか、観測できなかった場合と区別する。
enum ConsoleSessionState: Equatable {
    case unlocked
    case locked
    case unavailable

    private static let screenLockKey = "CGSSessionScreenIsLocked"

    /// WindowServerが返すセッションが、現在のユーザーのログイン済みコンソールか調べる。
    static func currentConsole() -> [String: Any]? {
        guard let session = CGSessionCopyCurrentDictionary() as? [String: Any],
              session[kCGSessionOnConsoleKey] as? Bool == true,
              session[kCGSessionLoginDoneKey] as? Bool == true,
              session[kCGSessionUserIDKey] as? UInt32 == getuid()
        else { return nil }
        return session
    }

    /// 解除はOSの現在値で確かめ、通知の欠落や到着順に依存させない。
    static func read(_ session: [String: Any]) -> Self {
        if let screenLocked = session[screenLockKey] as? Bool {
            return screenLocked ? .locked : .unlocked
        }
        return readConsoleLock()
    }

    /// WindowServerで項目が省略されたときだけ、同じユーザーのIOKitコンソール状態を照合する。
    private static func readConsoleLock() -> Self {
        let root = IORegistryGetRootEntry(0)
        guard root != 0 else { return .unavailable }
        defer { IOObjectRelease(root) }
        // 入力の前後に繰り返す確認なので、レジストリ全体の展開を避けて必要な項目だけ取得する。
        guard let users = IORegistryEntryCreateCFProperty(
            root, "IOConsoleUsers" as CFString, nil, 0
        )?.takeRetainedValue() as? [[String: Any]]
        else { return .unavailable }
        let consoleUsers = users.filter { $0["kCGSSessionOnConsoleKey"] as? Bool == true }
        guard consoleUsers.count == 1, let console = consoleUsers.first,
              console["kCGSSessionUserIDKey"] as? UInt32 == getuid(),
              console["kCGSessionLoginDoneKey"] as? Bool == true
        else { return .unavailable }
        let sessionLocked = console[screenLockKey] as? Bool
        let consoleLocked = IORegistryEntryCreateCFProperty(
            root, "IOConsoleLocked" as CFString, nil, 0
        )?.takeRetainedValue() as? Bool
        if sessionLocked == true || consoleLocked == true { return .locked }
        // IOKitはロック予約中にもfalseを返す。遷移中は解除したと判断しない。
        if let deadline = console["CGSSessionScreenLockedTime"], (deadline as? NSNumber)?.uint64Value != 0 {
            return .unavailable
        }
        return sessionLocked == false || consoleLocked == false ? .unlocked : .unavailable
    }

    /// ロック通知の種別だけをメインキューへ渡し、切替前の照会を破棄できるようにする。
    static func observeLockChanges(_ changed: @escaping @Sendable () -> Void) -> [NSObjectProtocol] {
        let center = DistributedNotificationCenter.default()
        return ["com.apple.screenIsLocked", "com.apple.screenIsUnlocked"].map { name in
            center.addObserver(forName: Notification.Name(name), object: nil, queue: .main) { _ in
                changed()
            }
        }
    }

    /// 観測ヘルパーを止めるときに、ロック通知の登録も解除する。
    static func removeLockObservers(_ observers: [NSObjectProtocol]) {
        let center = DistributedNotificationCenter.default()
        observers.forEach { center.removeObserver($0) }
    }
}

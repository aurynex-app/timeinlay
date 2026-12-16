// macOSの前面TerminalにPIDで読み取り専用のApple Eventを送り、選択タブのTTYだけを確認する。

import AppKit
import CoreServices
import Darwin
import Foundation

// macOS 10.14より前をビルドの最低対象にする場合、SDKヘッダーからこの2定数が隠れる。
private let doNotPromptForUserConsent: AESendMode = 0x0002_0000
private let wouldRequireUserConsent: OSStatus = -1744
private let terminalReadEventClass = AEEventClass(kAECoreSuite)
private let terminalReadEventID = AEEventID(kAEGetData)

/// 明示操作によるTerminalの許可要求を、テキストを出さず終了コードで返す。
enum TerminalAutomationResult: Int32 {
    case granted = 0
    case terminalNotRunning = 2
    case denied = 3

    /// 既に起動している標準Terminalだけに、選択タブの読み取りに使う許可を要求する。
    static func request() -> Self {
        guard #available(macOS 10.14, *) else {
            return .denied
        }
        let applications = NSRunningApplication.runningApplications(withBundleIdentifier: FrontTerminal.bundleIdentifier)
        guard let application = applications.first(where: {
            $0.processIdentifier > 1 && $0.isFinishedLaunching && !$0.isTerminated
        }) else {
            return .terminalNotRunning
        }
        guard let launched = application.launchDate else {
            return .denied
        }
        let target = NSAppleEventDescriptor(processIdentifier: application.processIdentifier)
        guard readPermission(for: target, askUser: true) == noErr else {
            return .denied
        }
        guard let running = NSRunningApplication(processIdentifier: application.processIdentifier),
              !running.isTerminated, running.isEqual(application), running.launchDate == launched
        else {
            return .terminalNotRunning
        }
        return .granted
    }
}

/// 前面アプリの状態と、選択タブを読み取れたかを表す。TTYは照合にだけ使う。
enum TerminalTabReading {
    case confirmed(String)
    case permissionUnavailable
    case unavailable
}

/// 前面アプリが標準Terminalである場合にだけ、その実行中のインスタンスを返す。
enum FrontTerminalProbe {
    case terminal(FrontTerminal)
    case otherApplication
    case unavailable

    /// 現在の前面アプリを取得し、標準Terminalの実行中インスタンスを保持する。
    static func inspect() -> Self {
        guard let application = NSWorkspace.shared.frontmostApplication else {
            return .unavailable
        }
        guard let identifier = application.bundleIdentifier else {
            return .unavailable
        }
        guard identifier == FrontTerminal.bundleIdentifier else {
            return .otherApplication
        }
        guard application.processIdentifier > 0, application.isFinishedLaunching, !application.isTerminated else {
            return .unavailable
        }
        return .terminal(FrontTerminal(application: application))
    }
}

/// 前面であることを確認した標準Terminalのインスタンス。照会の前後で同じインスタンスかを確認する。
struct FrontTerminal {
    fileprivate static let bundleIdentifier = "com.apple.Terminal"
    fileprivate let application: NSRunningApplication

    /// PIDの再利用を区別するため、起動した時刻も照合に使う。
    var identity: TerminalInstance? {
        guard let launched = application.launchDate else { return nil }
        return TerminalInstance(pid: application.processIdentifier, launched: launched)
    }

    /// 現在前面のTerminalの選択タブから、照合用のPTY識別子だけを読み取る。
    func selectedTTY(timeoutTicks: Int32 = 30) -> TerminalTabReading {
        guard #available(macOS 10.14, *),
              stillForeground(),
              let terms = TerminalTerms(application: application),
              let selectedTab = property(terms.selectedTab, of: frontWindow()),
              let tty = property(terms.tty, of: selectedTab)
        else {
            return .unavailable
        }
        return readTTY(tty, timeoutTicks: timeoutTicks)
    }

    /// 同じプロセスが引き続き前面にあるか確認し、PIDの再利用による取り違えを防ぐ。
    private func stillForeground() -> Bool {
        guard !application.isTerminated, let foreground = NSWorkspace.shared.frontmostApplication else {
            return false
        }
        return foreground.isEqual(application) && foreground.launchDate == application.launchDate
    }

    /// 既存の自動操作権限だけで、PIDを宛先とする短い読み取り要求を送る。
    @available(macOS 10.14, *)
    private func readTTY(_ tty: NSAppleEventDescriptor, timeoutTicks: Int32) -> TerminalTabReading {
        let target = NSAppleEventDescriptor(processIdentifier: application.processIdentifier)
        guard let permission = readPermission(for: target, askUser: false), stillForeground() else {
            return .unavailable
        }
        guard permission == noErr else {
            return readFailure(permission)
        }

        let request = NSAppleEventDescriptor(
            eventClass: terminalReadEventClass,
            eventID: terminalReadEventID,
            targetDescriptor: target,
            returnID: AEReturnID(kAutoGenerateReturnID),
            transactionID: AETransactionID(kAnyTransactionID)
        )
        request.setParam(tty, forKeyword: AEKeyword(keyDirectObject))
        guard let event = request.aeDesc else {
            return .unavailable
        }
        // 1 tickは1/60秒。権限が確認後に変わった場合も許可ダイアログを出さない。
        let mode = AESendMode(kAEWaitReply) | AESendMode(kAENeverInteract)
            | AESendMode(kAEDontRecord) | doNotPromptForUserConsent
        var reply = AppleEvent()
        let status = withExtendedLifetime(request) {
            AESendMessage(event, &reply, mode, Int(timeoutTicks))
        }
        guard status == noErr else {
            AEDisposeDesc(&reply)
            return readFailure(status)
        }
        let response = NSAppleEventDescriptor(aeDescNoCopy: &reply)
        guard stillForeground() else {
            return .unavailable
        }
        if let responseError = response.paramDescriptor(forKeyword: AEKeyword(keyErrorNumber))?.int32Value,
           responseError != noErr {
            return readFailure(responseError)
        }
        guard let value = response.paramDescriptor(forKeyword: AEKeyword(keyDirectObject))?.stringValue,
              TerminalShell.isTTYName(value)
        else {
            return .unavailable
        }
        return .confirmed(value)
    }
}

/// 本番の読み取りと同じイベントを照会し、許可要求は明示操作からだけ行う。
@available(macOS 10.14, *)
private func readPermission(for target: NSAppleEventDescriptor, askUser: Bool) -> OSStatus? {
    guard let address = target.aeDesc else {
        return nil
    }
    return withExtendedLifetime(target) {
        AEDeterminePermissionToAutomateTarget(address, terminalReadEventClass, terminalReadEventID, askUser)
    }
}

/// 別の起動で再利用されたPIDを区別する、観測内だけの実行インスタンス。
struct TerminalInstance: Equatable, Sendable {
    let pid: pid_t
    let launched: Date
}

/// 実行中のTerminalの辞書から、読み取る二つのプロパティのコードを取得する。
private struct TerminalTerms {
    let selectedTab: OSType
    let tty: OSType

    /// インストール済みの辞書だけから取得し、対応する語がない場合は照会を止める。
    init?(application: NSRunningApplication) {
        guard let root = application.bundleURL,
              let bundle = Bundle(url: root),
              let fileName = bundle.object(forInfoDictionaryKey: "OSAScriptingDefinition") as? String,
              !fileName.contains("/"), !fileName.contains("\\"),
              let url = bundle.url(
                  forResource: fileName.hasSuffix(".sdef") ? String(fileName.dropLast(5)) : fileName,
                  withExtension: "sdef"
              ),
              let dictionary = try? XMLDocument(contentsOf: url, options: [.nodeLoadExternalEntitiesNever]),
              let selectedTab = Self.code(in: dictionary, className: "window", propertyName: "selected tab"),
              let tty = Self.code(in: dictionary, className: "tab", propertyName: "tty"),
              selectedTab != tty
        else {
            return nil
        }
        self.selectedTab = selectedTab
        self.tty = tty
    }

    /// 辞書に定義された4バイトのコードを、Apple EventのプロパティIDに変換する。
    private static func code(in dictionary: XMLDocument, className: String, propertyName: String) -> OSType? {
        let suffix = "/property[@name='\(propertyName)']/@code"
        let path = "//class[@name='\(className)']\(suffix) | //class-extension[@extends='\(className)']\(suffix)"
        guard let values = try? dictionary.nodes(forXPath: path),
              values.count == 1,
              let bytes = values.first?.stringValue?.utf8,
              bytes.count == 4, bytes.allSatisfy({ (32...126).contains($0) })
        else {
            return nil
        }
        return bytes.reduce(0) { ($0 << 8) | OSType($1) }
    }
}

/// 標準スイートの先頭ウィンドウを、対象を取得せずに表す。
private func frontWindow() -> NSAppleEventDescriptor? {
    objectSpecifier(
        desired: OSType(cWindow),
        container: .null(),
        form: OSType(formAbsolutePosition),
        keyData: NSAppleEventDescriptor(int32: 1)
    )
}

/// 指定したオブジェクト内のプロパティをApple Eventの読み取り対象として表す。
private func property(_ code: OSType, of container: NSAppleEventDescriptor?) -> NSAppleEventDescriptor? {
    guard let container else {
        return nil
    }
    return objectSpecifier(
        desired: OSType(cProperty),
        container: container,
        form: OSType(formPropertyID),
        keyData: NSAppleEventDescriptor(typeCode: code)
    )
}

/// オブジェクト指定子の4項目を組み立てる。
private func objectSpecifier(
    desired: OSType,
    container: NSAppleEventDescriptor,
    form: OSType,
    keyData: NSAppleEventDescriptor
) -> NSAppleEventDescriptor? {
    let record = NSAppleEventDescriptor.record()
    record.setDescriptor(NSAppleEventDescriptor(typeCode: desired), forKeyword: AEKeyword(keyAEDesiredClass))
    record.setDescriptor(container, forKeyword: AEKeyword(keyAEContainer))
    record.setDescriptor(NSAppleEventDescriptor(enumCode: form), forKeyword: AEKeyword(keyAEKeyForm))
    record.setDescriptor(keyData, forKeyword: AEKeyword(keyAEKeyData))
    return record.coerce(toDescriptorType: DescType(typeObjectSpecifier))
}

/// OSの失敗コードを、権限が確認できない場合とその他の観測不能に分ける。
private func readFailure(_ status: OSStatus) -> TerminalTabReading {
    status == OSStatus(errAEEventNotPermitted) || status == wouldRequireUserConsent
        ? .permissionUnavailable
        : .unavailable
}


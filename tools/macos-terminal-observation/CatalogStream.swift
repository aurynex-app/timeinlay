// 案件計測に必要な前面、入力時刻、確認済み作業ディレクトリだけを非公開のパイプへ送る。

import AppKit
import ApplicationServices
import CoreFoundation
import CoreGraphics
import CryptoKit
import Darwin
import Dispatch
import Foundation

/// Rustから受け取る番号付きの照会。
private struct CatalogRequest: Decodable {
    let sequence: UInt64
}

/// 照会を失効させる通知または観測不能になった理由。
private struct CatalogStatusReply: Encodable {
    let kind: String
    let sequence: UInt64?
}

/// 確認した入力の時間と、リポジトリではなくローカル案件DBで照合するディレクトリ。
private struct CatalogSampleReply: Encodable {
    let kind = "sample"
    let sequence: UInt64
    let generation: UInt64
    let tick: UInt32
    let age_ms: UInt32
    let directory: String?
    let session_key: String?
}

/// 同じTerminalインスタンスとTTYで継続するセッションを、PIDの再利用と区別する。
private struct CatalogSessionIdentity: Equatable, Sendable {
    let applicationPID: pid_t
    let applicationLaunched: Date
    let tty: String
    let leaderPID: UInt32
    let leaderStartSeconds: UInt64
    let leaderStartMicroseconds: UInt64

    /// OSの起動単位で区切り、TTY・PID・時刻を含まない32桁の候補キーを計算する。
    @available(macOS 10.15, *)
    func candidateKey(bootSession: UUID) -> String {
        let scope = SymmetricKey(data: Data(bootSession.uuidString.utf8))
        let fields = [
            "TimeInlay.Terminal.Session", String(getuid()), tty,
            String(applicationPID), String(applicationLaunched.timeIntervalSinceReferenceDate.bitPattern),
            String(leaderPID), String(leaderStartSeconds), String(leaderStartMicroseconds),
        ]
        let identity = Data(fields.joined(separator: "\u{0}").utf8)
        return HMAC<SHA256>.authenticationCode(for: identity, using: scope)
            .prefix(16).map { String(format: "%02x", $0) }.joined()
    }

    /// 同じ起動中の観測ヘルパーが共有する識別子を取得する。取得不能なときは候補を作らない。
    static func currentBootSession() -> UUID? {
        var bytes = [CChar](repeating: 0, count: 37)
        var length = bytes.count
        let result = bytes.withUnsafeMutableBytes { buffer in
            sysctlbyname("kern.bootsessionuuid", buffer.baseAddress, &length, nil, 0)
        }
        guard result == 0, length == bytes.count, bytes.last == 0 else { return nil }
        let text = bytes.withUnsafeBufferPointer { buffer in
            buffer.baseAddress.flatMap { String(validatingUTF8: $0) }
        }
        return text.flatMap { UUID(uuidString: $0) }
    }
}

/// セッションや前面を証明できなかった理由。作業場所だけが不明な状況は標本に含める。
private enum CatalogBlocker: String, Sendable {
    case outside
    case unavailable
    case locked
    case sleeping
    case permissionDenied = "permission_denied"
}

/// 同じ選択タブ内の同じ前面作業かを、過去の通知からのPID再利用も含めて比較する。
private struct CatalogContext: Equatable, Sendable {
    let application: TerminalInstance
    let tty: String
    let group: UInt32
    let pid: UInt32
    let startSeconds: UInt64
    let startMicroseconds: UInt64
    let directory: [UInt8]?
    let session: CatalogSessionIdentity?

    /// 選択されたTTYに属する前面プロセスと、そのプロセスから確認できた場所を読み取る。
    static func inspect(application: TerminalInstance, tty: String) -> Self? {
        var info = TimeInlayTerminalProcess()
        var path = [CChar](repeating: 0, count: Int(PATH_MAX))
        let result = tty.withCString { terminal in
            path.withUnsafeMutableBufferPointer { buffer -> Int32 in
                guard let address = buffer.baseAddress else { return 0 }
                return timeinlayTerminalDirectory(terminal, &info, address, buffer.count)
            }
        }
        let recorderGroup = getpgid(getppid())
        guard (result == 1 || result == 2), recorderGroup > 0,
              info.group != UInt32(recorderGroup)
        else { return nil }
        let bytes = result == 2 ? path.withUnsafeBufferPointer { buffer -> [UInt8]? in
            guard let address = buffer.baseAddress, let text = String(validatingUTF8: address) else { return nil }
            return Array(text.utf8)
        } : nil
        let session = info.session_pid > 0 && info.session_start_seconds > 0 ? CatalogSessionIdentity(
            applicationPID: application.pid, applicationLaunched: application.launched,
            tty: tty, leaderPID: info.session_pid, leaderStartSeconds: info.session_start_seconds,
            leaderStartMicroseconds: info.session_start_microseconds
        ) : nil
        return Self(
            application: application, tty: tty, group: info.group, pid: info.pid,
            startSeconds: info.start_seconds, startMicroseconds: info.start_microseconds,
            directory: bytes, session: session
        )
    }
}

/// 入力内容に触れず、最後に入力があったときの単調時計上のミリ秒値を保持する。
private struct CatalogInput: Sendable {
    let count: UInt32
    let lastInputMs: UInt64

    /// 入力イベント件数が途中で変わらなかった場合だけ、経過から入力時刻を求める。
    static func read() -> Self? {
        let count = timeinlayInputEventCount()
        let before = DispatchTime.now().uptimeNanoseconds
        let age = timeinlayInputAgeSeconds()
        let after = DispatchTime.now().uptimeNanoseconds
        guard count == timeinlayInputEventCount(), age.isFinite, age >= 0,
              after >= before, after - before <= 10_000_000,
              let ageNs = UInt64(exactly: (age * 1_000_000_000).rounded(.up)), ageNs <= before
        else { return nil }
        return Self(count: count, lastInputMs: (before - ageNs) / 1_000_000)
    }
}

/// 前面作業の同一性を確認した標本と、区間を止める根拠を区別する。
private enum CatalogRead: Sendable {
    case sample(CatalogContext, CatalogInput)
    case blocked(CatalogBlocker)
}

/// ライフサイクルと入出力はメインキューに置き、遅いApple Eventの照会は別のキューで行う。
private final class TerminalCatalogStream: @unchecked Sendable {
    private static let maxRequestBytes = 128
    private static let maxReplyBytes = 4096
    private var observers: [NSObjectProtocol] = []
    private var focusObserver: AXObserver?
    private var focusedInstance: TerminalInstance?
    private var generation: UInt64 = 0
    private var context: CatalogContext?
    private let bootSession = CatalogSessionIdentity.currentBootSession()
    private var baseline: CatalogInput?
    private var bufferedLine = Data()
    private var lastSequence: UInt64 = 0
    private var pending = false
    private var systemSleeping = false
    private var displaysSleeping = false
    private var inactiveSession = false
    private var stopped = false
    private var exitCode = EXIT_SUCCESS

    /// セッションが画面ロックやスリープに入った時点で、照会結果を採用できないようにする。
    func run() -> Int32 {
        let center = NSWorkspace.shared.notificationCenter
        for name in [
            NSWorkspace.didActivateApplicationNotification, NSWorkspace.didDeactivateApplicationNotification,
            NSWorkspace.activeSpaceDidChangeNotification, NSWorkspace.willSleepNotification,
            NSWorkspace.didWakeNotification, NSWorkspace.screensDidSleepNotification,
            NSWorkspace.screensDidWakeNotification, NSWorkspace.sessionDidResignActiveNotification,
            NSWorkspace.sessionDidBecomeActiveNotification
        ] {
            observers.append(center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                self?.lifecycleChanged(name)
            })
        }
        let lockObservers = ConsoleSessionState.observeLockChanges { [weak self] in
            self?.invalidate()
        }
        let source = DispatchSource.makeReadSource(fileDescriptor: STDIN_FILENO, queue: .main)
        source.setEventHandler { [weak self] in self?.readRequests() }
        source.resume()
        defer {
            source.cancel()
            removeFocusObserver()
            observers.forEach { center.removeObserver($0) }
            ConsoleSessionState.removeLockObservers(lockObservers)
        }
        CFRunLoopRun()
        return exitCode
    }

    /// 前面、操作可能性が変わった場合は、以前の選択タブと入力を使用しない。
    private func lifecycleChanged(_ name: Notification.Name) {
        switch name {
        case NSWorkspace.willSleepNotification: systemSleeping = true
        case NSWorkspace.didWakeNotification: systemSleeping = false
        case NSWorkspace.screensDidSleepNotification: displaysSleeping = true
        case NSWorkspace.screensDidWakeNotification: displaysSleeping = false
        case NSWorkspace.sessionDidResignActiveNotification: inactiveSession = true
        case NSWorkspace.sessionDidBecomeActiveNotification: inactiveSession = false
        default: break
        }
        invalidate()
    }

    /// 以前の観測を無効化し、Rust側の区間を最後に保存した時刻で閉じられるようにする。
    private func invalidate() {
        generation &+= 1
        context = nil
        baseline = nil
        send(CatalogStatusReply(kind: "changed", sequence: nil))
    }

    /// 画面ロックが明示的に解除されている対話セッションでだけ標本を取得する。
    private static func consoleBlocker() -> CatalogBlocker? {
        guard let session = ConsoleSessionState.currentConsole() else { return .unavailable }
        let display = CGMainDisplayID()
        guard display != 0 else { return .unavailable }
        if CGDisplayIsAsleep(display) != 0 { return .sleeping }
        switch ConsoleSessionState.read(session) {
        case .unlocked: return nil
        case .locked: return .locked
        case .unavailable: return .unavailable
        }
    }

    /// AXで取得した焦点の変化を、その間に完了したApple Eventより優先する。
    private func prepareFocusObserver(_ instance: TerminalInstance) -> Bool {
        if focusedInstance == instance && focusObserver != nil { return true }
        removeFocusObserver()
        let application = AXUIElementCreateApplication(instance.pid)
        var observer: AXObserver?
        let reference = Unmanaged.passUnretained(self).toOpaque()
        guard AXObserverCreate(instance.pid, { _, _, _, context in
            if let context {
                Unmanaged<TerminalCatalogStream>.fromOpaque(context).takeUnretainedValue().invalidate()
            }
        }, &observer) == .success, let observer,
              AXObserverAddNotification(observer, application, kAXFocusedWindowChangedNotification as CFString, reference) == .success,
              AXObserverAddNotification(observer, application, kAXFocusedUIElementChangedNotification as CFString, reference) == .success
        else { return false }
        CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .defaultMode)
        focusObserver = observer
        focusedInstance = instance
        return true
    }

    /// 対象の起動インスタンスが変わったら、古い通知の受信を解除する。
    private func removeFocusObserver() {
        if let focusObserver {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(focusObserver), .defaultMode)
        }
        focusObserver = nil
        focusedInstance = nil
    }

    /// 焦点の要素だけを取得し、タイトル、値、テキストを取得しない。
    private static func element(_ attribute: String, of element: AXUIElement) -> AXUIElement? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success,
              let value, CFGetTypeID(value) == AXUIElementGetTypeID()
        else { return nil }
        return unsafeBitCast(value, to: AXUIElement.self)
    }

    /// 設定画面や検索欄への入力を拾わないよう、Terminal本体のテキスト領域にフォーカスを限定する。
    private static func focus(for instance: TerminalInstance) -> (window: AXUIElement, textArea: AXUIElement)? {
        let system = AXUIElementCreateSystemWide()
        _ = AXUIElementSetMessagingTimeout(system, 0.03)
        guard let app = element(kAXFocusedApplicationAttribute, of: system) else { return nil }
        var pid: pid_t = 0
        _ = AXUIElementSetMessagingTimeout(app, 0.03)
        guard AXUIElementGetPid(app, &pid) == .success, pid == instance.pid,
              let window = element(kAXFocusedWindowAttribute, of: app),
              let focused = element(kAXFocusedUIElementAttribute, of: app)
        else { return nil }
        _ = AXUIElementSetMessagingTimeout(focused, 0.03)
        var role: CFTypeRef?
        guard AXUIElementCopyAttributeValue(focused, kAXRoleAttribute as CFString, &role) == .success,
              (role as? String) == kAXTextAreaRole,
              let containingWindow = element(kAXWindowAttribute, of: focused), CFEqual(containingWindow, window)
        else { return nil }
        return (window, focused)
    }

    /// 選択TTY、前面プロセス、入力を前後で照合し、場所だけが分からない場合を分けて返す。
    private static func inspect(_ instance: TerminalInstance) -> CatalogRead {
        if let blocker = consoleBlocker() { return .blocked(blocker) }
        guard case .terminal(let terminal) = FrontTerminalProbe.inspect(), terminal.identity == instance,
              let beforeFocus = focus(for: instance)
        else { return .blocked(.unavailable) }
        let selectedTTY: String
        switch terminal.selectedTTY(timeoutTicks: 12) {
        case .confirmed(let tty): selectedTTY = tty
        case .permissionUnavailable: return .blocked(.permissionDenied)
        case .unavailable: return .blocked(.unavailable)
        }
        guard let context = CatalogContext.inspect(application: instance, tty: selectedTTY),
              let input = CatalogInput.read()
        else { return .blocked(.unavailable) }
        switch terminal.selectedTTY(timeoutTicks: 12) {
        case .confirmed(let tty) where tty == selectedTTY: break
        case .permissionUnavailable: return .blocked(.permissionDenied)
        default: return .blocked(.unavailable)
        }
        guard CatalogContext.inspect(application: instance, tty: selectedTTY) == context,
              let afterFocus = focus(for: instance), CFEqual(beforeFocus.window, afterFocus.window),
              CFEqual(beforeFocus.textArea, afterFocus.textArea),
              case .terminal(let current) = FrontTerminalProbe.inspect(), current.identity == instance
        else { return .blocked(.unavailable) }
        if let blocker = consoleBlocker() { return .blocked(blocker) }
        return .sample(context, input)
    }

    /// 起動中の長い照会を積み重ねず、現在のセッションと計測元を確認してから一つだけ実行する。
    private func request(_ sequence: UInt64) {
        if systemSleeping || displaysSleeping { reply(sequence, .sleeping); return }
        if inactiveSession { reply(sequence, .unavailable); return }
        if let blocker = Self.consoleBlocker() { reply(sequence, blocker); return }
        guard case .terminal(let terminal) = FrontTerminalProbe.inspect(), let instance = terminal.identity else {
            if case .otherApplication = FrontTerminalProbe.inspect() { reply(sequence, .outside) }
            else { reply(sequence, .unavailable) }
            return
        }
        guard AXIsProcessTrusted() else { reply(sequence, .permissionDenied); return }
        guard !pending, prepareFocusObserver(instance) else { reply(sequence, .unavailable); return }
        pending = true
        let observedGeneration = generation
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let result = autoreleasepool { Self.inspect(instance) }
            DispatchQueue.main.async { [weak self] in self?.complete(sequence, observedGeneration, result) }
        }
    }

    /// 同じ観測世代の確定結果だけを送り、件数が変わらない限り入力tickを安定させる。
    private func complete(_ sequence: UInt64, _ observedGeneration: UInt64, _ result: CatalogRead) {
        pending = false
        guard !stopped else { return }
        guard generation == observedGeneration, sequence == lastSequence else { reply(sequence, .unavailable); return }
        switch result {
        case .blocked(let blocker): reply(sequence, blocker)
        case .sample(let context, let input):
            if let blocker = Self.consoleBlocker() { reply(sequence, blocker); return }
            if self.context != context {
                self.context = context
                baseline = nil
                generation &+= 1
            }
            if let baseline {
                let delta = input.count &- baseline.count
                if delta > UInt32(Int32.max) || (delta != 0 && input.lastInputMs < baseline.lastInputMs) {
                    invalidate()
                    reply(sequence, .unavailable)
                    return
                }
                if delta != 0 { self.baseline = input }
            } else {
                baseline = input
            }
            let nowMs = DispatchTime.now().uptimeNanoseconds / 1_000_000
            guard let baseline, nowMs >= baseline.lastInputMs else { reply(sequence, .unavailable); return }
            send(CatalogSampleReply(
                sequence: sequence, generation: generation, tick: UInt32(truncatingIfNeeded: baseline.lastInputMs),
                age_ms: UInt32(clamping: nowMs - baseline.lastInputMs),
                directory: context.directory.flatMap { String(bytes: $0, encoding: .utf8) },
                session_key: context.directory == nil ? sessionKey(context) : nil
            ))
        }
    }

    /// 観測ヘルパーが再起動しても、確認できた同じ稼働中セッションに同じ候補キーを返す。
    private func sessionKey(_ context: CatalogContext) -> String? {
        guard #available(macOS 10.15, *), let identity = context.session, let bootSession else { return nil }
        return identity.candidateKey(bootSession: bootSession)
    }

    /// 前面を確かめられなかった場合は、復帰後の操作を再確認する。
    private func reply(_ sequence: UInt64, _ kind: CatalogBlocker) {
        context = nil
        baseline = nil
        send(CatalogStatusReply(kind: kind.rawValue, sequence: sequence))
    }

    /// 入力は固定長ずつ読み、長過ぎる行や不正な番号を送った接続を終了する。
    private func readRequests() {
        var bytes = [UInt8](repeating: 0, count: Self.maxRequestBytes)
        let count = bytes.withUnsafeMutableBytes { Darwin.read(STDIN_FILENO, $0.baseAddress, $0.count) }
        if count == 0 { stop(bufferedLine.isEmpty ? EXIT_SUCCESS : EXIT_FAILURE); return }
        if count < 0 {
            if errno != EINTR && errno != EAGAIN { stop(EXIT_FAILURE) }
            return
        }
        for byte in bytes.prefix(count) {
            if byte == 10 {
                guard let fields = try? JSONSerialization.jsonObject(with: bufferedLine) as? [String: Any],
                      fields.count == 1, fields["sequence"] != nil,
                      let request = try? JSONDecoder().decode(CatalogRequest.self, from: bufferedLine),
                      request.sequence > lastSequence
                else { stop(EXIT_FAILURE); return }
                bufferedLine.removeAll(keepingCapacity: true)
                lastSequence = request.sequence
                self.request(request.sequence)
            } else if bufferedLine.count < Self.maxRequestBytes {
                bufferedLine.append(byte)
            } else {
                stop(EXIT_FAILURE)
                return
            }
        }
    }

    /// プロトコルだけを出力し、保持しているプライバシー情報をエラー表示に付けない。
    private func send(_ response: some Encodable) {
        guard !stopped else { return }
        guard var frame = try? JSONEncoder().encode(response), frame.count < Self.maxReplyBytes else {
            stop(EXIT_FAILURE)
            return
        }
        frame.append(10)
        let size = frame.withUnsafeBytes { Darwin.write(STDOUT_FILENO, $0.baseAddress, $0.count) }
        if size != frame.count { stop(EXIT_FAILURE) }
    }

    /// パイプが閉じた後は監視を外し、これ以降の観測を送らない。
    private func stop(_ code: Int32) {
        stopped = true
        exitCode = code
        CFRunLoopStop(CFRunLoopGetMain())
    }
}

/// 診断の出力形式と分け、非公開の案件ストリームだけを起動する。
func runCatalogStream() -> Int32 {
    for descriptor in [STDIN_FILENO, STDOUT_FILENO] {
        var info = stat()
        guard fstat(descriptor, &info) == 0, info.st_mode & mode_t(S_IFMT) == mode_t(S_IFIFO)
        else { return EXIT_FAILURE }
        let flags = fcntl(descriptor, F_GETFL)
        guard flags >= 0, fcntl(descriptor, F_SETFL, flags | O_NONBLOCK) == 0 else { return EXIT_FAILURE }
    }
    return withExtendedLifetime(TerminalCatalogStream()) { $0.run() }
}

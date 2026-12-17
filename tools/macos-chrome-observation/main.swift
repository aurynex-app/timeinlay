// macOSで確認した前面と操作の有無だけを、計測プロセスへ返す。

import AppKit
import ApplicationServices
import CoreFoundation
import CoreGraphics
import Darwin
import Dispatch
import Foundation

/// ホストが指定した照会番号を、同じ応答に返す。
private struct SampleRequest: Decodable {
    let sequence: UInt64
    let catalog: Bool?
}

/// 照会前後で比較する世代と入力時刻を、ホストの固定形式で送る。
private struct SampleResponse: Encodable {
    let kind = "sample"
    let sequence: UInt64
    let window_id: UInt32
    let generation: UInt64
    let tick: UInt32
    let age_ms: UInt32
    let sampled_at_uptime_ms: UInt64
    let codex: CodexSurface?
}

/// VS Code に返す前面の種類と生成状態。ユーザーが入力した内容は取得しない。
private struct CodexSurface: Encodable {
    let prompt: Bool
    let generating: Bool
}

/// 同じチャット内の入力欄とボタンの移動を、別の入力先への切り替えと区別する。
private struct CodexFocus {
    let document: AXUIElement
    let prompt: Bool
}

/// 照合できなかった要求と、進行中の照会を失効させる変更通知を表す。
private struct StatusResponse: Encodable {
    let kind: String
    let sequence: UInt64?
    var blocked: String? = nil
}

/// 同じ前面ウィンドウとエディターが観測の前後で続いているか比較する。
private struct Focus {
    let window: AXUIElement
    let editor: AXUIElement?
    let windowMarker: AXUIElement?
    var codex: CodexFocus? = nil
    var statusBar: AXUIElement? = nil

    /// 読み取りの前後で、窓・入力面・照合用の要素がすべて同じか確認する。
    func matches(_ other: Self) -> Bool {
        guard CFEqual(window, other.window) else {
            return false
        }
        if let editor, let otherEditor = other.editor,
           let windowMarker, let otherMarker = other.windowMarker {
            if let codex, let otherCodex = other.codex {
                return CFEqual(codex.document, otherCodex.document) && CFEqual(windowMarker, otherMarker)
            }
            guard codex == nil && other.codex == nil else { return false }
            return CFEqual(editor, otherEditor) && CFEqual(windowMarker, otherMarker)
        }
        return editor == nil && other.editor == nil && windowMarker == nil && other.windowMarker == nil
    }
}

/// イベント件数が同じ間は、最終入力時刻のミリ秒値を固定する。
private struct InputBaseline {
    private static let nanosecondsPerMillisecond: UInt64 = 1_000_000
    let count: UInt32
    let lastInputMs: UInt64

    /// 入力カウンターと時計で、サンプリング中に入力が変わっていないことを確認する。
    static func read() -> (input: Self, nowMs: UInt64)? {
        let count = timeinlayInputEventCount()
        let before = DispatchTime.now().uptimeNanoseconds
        let age = timeinlayInputAgeSeconds()
        let after = DispatchTime.now().uptimeNanoseconds
        let confirmedCount = timeinlayInputEventCount()
        guard count == confirmedCount, age.isFinite, age >= 0, after >= before,
              after - before <= 10_000_000,
              let ageNs = UInt64(exactly: (age * 1_000_000_000).rounded(.up)),
              ageNs <= before
        else {
            return nil
        }
        let input = Self(count: count, lastInputMs: (before - ageNs) / nanosecondsPerMillisecond)
        return (input, after / nanosecondsPerMillisecond)
    }
}

/// 起動時のアプリとセッション状態を保持し、通知とパイプをメインキューに直列化する。
private final class ForegroundObservation: @unchecked Sendable {
    static let vscodeBundleIdentifier = "com.microsoft.VSCode"
    private static let maxRequestBytes = 256
    private static let workbenchPartPrefix = "workbench.parts."
    private static let editorIdentifier = "workbench.parts.editor"
    private static let statusBarIdentifier = "workbench.parts.statusbar"
    private static let windowMarkerPrefix = "timeinlay.timeinlay-prototype.catalog-window."
    private static let workbenchContainers: Set<String> = ["AXWebArea", "AXGroup", "AXLayoutArea", "AXSplitGroup", "AXScrollArea", "AXGenericElement"]
    private static let focusBudgetMs = 40
    // VS Code の入力面から AXWebArea まで 25 階層以上、作業画面の照合に 100 要素以上を使う場合がある。
    // 分割表示の余地を持たせつつ、探索時間と識別子の一意性の確認は維持する。
    private static let maxFocusAncestors = 48
    private static let maxSearchElements = 256

    private let application: NSRunningApplication
    private let bundle: String
    private let launchDate: Date
    private let markerIdentifier: String?
    private let supportsCodex: Bool
    private let systemAccessibility = AXUIElementCreateSystemWide()
    private var focusObserver: AXObserver?
    private var previousFocus: Focus?
    private var windowMarkerUnconfirmed = false
    private var generation: UInt64 = 0
    private var systemSleeping = false
    private var displaysSleeping = false
    private var inactiveSession = false
    private var baseline: InputBaseline?
    private var bufferedLine = Data()
    private var exitCode = EXIT_SUCCESS
    private var stopped = false

    /// PIDだけで別プロセスを採用しないよう、起動時にアプリの実行インスタンスを取得する。
    init?(pid: pid_t, bundle: String, windowKey: String?) {
        guard let application = NSRunningApplication(processIdentifier: pid),
              application.bundleIdentifier == bundle,
              let launchDate = application.launchDate, !application.isTerminated
        else {
            return nil
        }
        if let windowKey {
            guard bundle == Self.vscodeBundleIdentifier, windowKey.utf8.count == 32,
                  windowKey.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) })
            else {
                return nil
            }
        }
        self.application = application
        self.bundle = bundle
        self.launchDate = launchDate
        self.markerIdentifier = windowKey.map { Self.windowMarkerPrefix + $0 }
        self.supportsCodex = windowKey != nil && ProcessInfo.processInfo.environment["TIMEINLAY_VSCODE_CODEX"] == "1"
    }

    /// 公開のライフサイクル通知と照会の受信を、標準入力が閉じるまで監視する。
    func run() -> Int32 {
        _ = AXUIElementSetMessagingTimeout(systemAccessibility, 0.02)
        let center = NSWorkspace.shared.notificationCenter
        let events: [Notification.Name] = [
            NSWorkspace.didActivateApplicationNotification,
            NSWorkspace.didDeactivateApplicationNotification,
            NSWorkspace.activeSpaceDidChangeNotification,
            NSWorkspace.willSleepNotification,
            NSWorkspace.didWakeNotification,
            NSWorkspace.screensDidSleepNotification,
            NSWorkspace.screensDidWakeNotification,
            NSWorkspace.sessionDidResignActiveNotification,
            NSWorkspace.sessionDidBecomeActiveNotification,
        ]
        let observers = events.map { name in
            center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                self?.lifecycleChanged(name)
            }
        }
        let lockObservers = ConsoleSessionState.observeLockChanges { [weak self] in
            self?.invalidate()
        }
        let source = DispatchSource.makeReadSource(fileDescriptor: STDIN_FILENO, queue: .main)
        source.setEventHandler { [weak self] in self?.readRequests() }
        source.resume()
        defer {
            source.cancel()
            if let focusObserver {
                CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(focusObserver), .defaultMode)
            }
            observers.forEach { center.removeObserver($0) }
            ConsoleSessionState.removeLockObservers(lockObservers)
        }
        send(StatusResponse(kind: "ready", sequence: nil))
        if stopped {
            return exitCode
        }
        CFRunLoopRun()
        return exitCode
    }

    /// 通知の種別だけを使い、前面や操作可能性が変わった時点で照合の基準を破棄する。
    private func lifecycleChanged(_ name: Notification.Name) {
        switch name {
        case NSWorkspace.willSleepNotification:
            systemSleeping = true
        case NSWorkspace.didWakeNotification:
            systemSleeping = false
        case NSWorkspace.screensDidSleepNotification:
            displaysSleeping = true
        case NSWorkspace.screensDidWakeNotification:
            displaysSleeping = false
        case NSWorkspace.sessionDidResignActiveNotification:
            inactiveSession = true
        case NSWorkspace.sessionDidBecomeActiveNotification:
            inactiveSession = false
        default:
            break
        }
        invalidate()
    }

    /// 前の照会を失効させ、ホストが最後の確認時刻で記録を閉じられるようにする。
    private func invalidate() {
        generation &+= 1
        baseline = nil
        previousFocus = nil
        send(StatusResponse(kind: "changed", sequence: nil))
    }

    /// 自分のコンソールと起動時のアプリを照合し、案件では解除済みの確認も要求する。
    private func canObserve(catalog: Bool) -> Bool {
        guard !systemSleeping, !displaysSleeping, !inactiveSession,
              !application.isTerminated, application.isFinishedLaunching,
              let session = ConsoleSessionState.currentConsole(),
              let foreground = NSWorkspace.shared.frontmostApplication,
              foreground.processIdentifier == application.processIdentifier,
              foreground.bundleIdentifier == bundle,
              foreground.launchDate == launchDate, foreground.isEqual(application)
        else {
            return false
        }
        let display = CGMainDisplayID()
        guard display != 0, CGDisplayIsAsleep(display) == 0 else {
            return false
        }
        return !catalog || (ConsoleSessionState.read(session) == .unlocked && AXIsProcessTrusted())
    }

    /// 最後の入力を取得できない原因のうち、確認できたものだけを通知する。
    private func blockedState(catalog: Bool) -> String? {
        guard catalog else {
            return nil
        }
        let display = CGMainDisplayID()
        if systemSleeping || displaysSleeping || (display != 0 && CGDisplayIsAsleep(display) != 0) {
            return "sleeping"
        }
        let session = ConsoleSessionState.currentConsole().map(ConsoleSessionState.read) ?? .unavailable
        if session == .locked {
            return "locked"
        }
        if !AXIsProcessTrusted() {
            return "permission_denied"
        }
        guard session == .unlocked, !inactiveSession, display != 0 else {
            return "unconfirmed"
        }
        return windowMarkerUnconfirmed && canObserve(catalog: true) ? "vscode_window_unconfirmed" : nil
    }

    /// 入力先の切替通知を受け、照会の途中でもフォーカスと最後の入力の確認を失効させる。
    private func prepareFocusObserver() -> Bool {
        if focusObserver != nil {
            return true
        }
        let appAccessibility = AXUIElementCreateApplication(application.processIdentifier)
        var observer: AXObserver?
        let reference = Unmanaged.passUnretained(self).toOpaque()
        guard AXObserverCreate(application.processIdentifier, { _, element, notification, context in
            if let context {
                let observer = Unmanaged<ForegroundObservation>.fromOpaque(context).takeUnretainedValue()
                if notification as String == kAXFocusedUIElementChangedNotification,
                   let previous = observer.previousFocus, previous.codex != nil,
                   observer.canObserve(catalog: true), let current = observer.currentFocus(),
                   let focused = current.editor, CFEqual(element, focused), previous.matches(current) {
                    return
                }
                observer.invalidate()
            }
        }, &observer) == .success, let observer,
            AXObserverAddNotification(observer, appAccessibility, kAXFocusedWindowChangedNotification as CFString, reference) == .success,
            AXObserverAddNotification(observer, appAccessibility, kAXFocusedUIElementChangedNotification as CFString, reference) == .success
        else {
            return false
        }
        CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .defaultMode)
        focusObserver = observer
        return true
    }

    /// AXから識別に必要な要素だけを取得し、値・タイトル・本文を参照しない。
    private func element(_ attribute: CFString, of element: AXUIElement) -> AXUIElement? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute, &value) == .success,
              let value, CFGetTypeID(value) == AXUIElementGetTypeID()
        else {
            return nil
        }
        return unsafeBitCast(value, to: AXUIElement.self)
    }

    /// 現在の入力先が目的のアプリか確認し、VS Codeでは接続した窓の編集領域まで照合する。
    private func currentFocus() -> Focus? {
        guard let focusedApp = element(kAXFocusedApplicationAttribute as CFString, of: systemAccessibility) else {
            return nil
        }
        var pid: pid_t = 0
        guard AXUIElementGetPid(focusedApp, &pid) == .success, pid == application.processIdentifier,
              let window = element(kAXFocusedWindowAttribute as CFString, of: focusedApp)
        else {
            return nil
        }
        if bundle == Self.vscodeBundleIdentifier {
            return vscodeFocus(app: focusedApp, window: window)
        }
        return Focus(window: window, editor: nil, windowMarker: nil)
    }

    /// 前面窓と実エディターを、同じ作業画面のステータスバーにある拡張の識別子で照合する。
    private func vscodeFocus(app: AXUIElement, window: AXUIElement) -> Focus? {
        let deadline = DispatchTime.now() + .milliseconds(Self.focusBudgetMs)
        guard let markerIdentifier,
              let editor = element(kAXFocusedUIElementAttribute as CFString, of: app),
              let editorWindow = element(kAXWindowAttribute as CFString, of: editor),
              CFEqual(editorWindow, window)
        else {
            return nil
        }
        let workbench: AXUIElement
        let codex: CodexFocus?
        if isCodeEditor(editor) {
            guard let root = editorWorkbench(for: editor, deadline: deadline) else { return nil }
            workbench = root
            codex = nil
        } else {
            guard supportsCodex, let chat = codexWorkbench(for: editor, deadline: deadline) else { return nil }
            workbench = chat.root
            codex = chat.focus
        }
        let statusBar = confirmedStatusBar(in: workbench, chat: codex, deadline: deadline)
            ?? find(identifier: Self.statusBarIdentifier, in: workbench, deadline: deadline)
        let marker = statusBar.flatMap { find(identifier: markerIdentifier, in: $0, deadline: deadline) }
        let markerWindow = marker.flatMap { element(kAXWindowAttribute as CFString, of: $0) }
        guard let currentEditor = element(kAXFocusedUIElementAttribute as CFString, of: app),
              CFEqual(currentEditor, editor),
              let currentWindow = element(kAXFocusedWindowAttribute as CFString, of: app),
              CFEqual(currentWindow, window),
              DispatchTime.now() < deadline
        else {
            return nil
        }
        guard let marker else {
            windowMarkerUnconfirmed = true
            return nil
        }
        guard let markerWindow, CFEqual(markerWindow, window)
        else {
            return nil
        }
        return Focus(window: window, editor: editor, windowMarker: marker, codex: codex, statusBar: statusBar)
    }

    /// 生成待ちの間は毎回作業画面全体を探索せず、同じ文書のステータスバーから
    /// 今の作業画面まで親をたどり直す。窓固有の識別子は毎回その中で再照合する。
    private func confirmedStatusBar(
        in workbench: AXUIElement, chat: CodexFocus?, deadline: DispatchTime
    ) -> AXUIElement? {
        guard let chat, let previous = previousFocus,
              let previousChat = previous.codex, CFEqual(chat.document, previousChat.document),
              let bar = previous.statusBar, structure(of: bar)?.identifier == Self.statusBarIdentifier
        else { return nil }
        var node = bar
        for _ in 0..<Self.maxFocusAncestors {
            guard DispatchTime.now() < deadline,
                  let parent = element(kAXParentAttribute as CFString, of: node) else { return nil }
            if CFEqual(parent, workbench) { return bar }
            guard let info = structure(of: parent), Self.workbenchContainers.contains(info.role),
                  info.role != "AXWebArea", !info.identifier.hasPrefix(Self.workbenchPartPrefix) else { return nil }
            node = parent
        }
        return nil
    }

    /// Monacoの二種類の入力面を、Electronが公開する固定DOMクラスで判別する。
    private func isCodeEditor(_ element: AXUIElement) -> Bool {
        let classes = domClasses(element)
        return classes.contains("inputarea") || classes.contains("native-edit-context")
    }

    private func domClasses(_ node: AXUIElement) -> [String] {
        var values: CFTypeRef?
        guard AXUIElementCopyAttributeValue(node, "AXDOMClassList" as CFString, &values) == .success else { return [] }
        return values as? [String] ?? []
    }

    /// 固定のフレーム名と専用ボタンのラベルにだけ使用する。入力値や文書タイトルは照会しない。
    private func hasLabel(_ node: AXUIElement, _ labels: String...) -> Bool {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(node, kAXDescriptionAttribute as CFString, &value) == .success,
              let label = value as? String else { return false }
        return labels.contains(label)
    }

    /// 内側の Web 文書、Codex のフレーム、VS Code の Webview、作業画面を順に照合する。
    private func codexWorkbench(
        for focused: AXUIElement, deadline: DispatchTime
    ) -> (root: AXUIElement, focus: CodexFocus)? {
        enum Step { case content, frame, webviewDocument, webview, overlay, workbench }
        var step = Step.content
        var current = focused
        var document: AXUIElement?
        var prompt = false
        for depth in 0..<Self.maxFocusAncestors {
            guard DispatchTime.now() < deadline, let node = structure(of: current) else { return nil }
            if depth == 0 {
                prompt = (node.role == "AXTextArea" || node.role == "AXTextField")
                    && domClasses(focused).contains("ProseMirror")
            }
            if node.identifier == "active-frame" {
                guard step == .frame, node.role == "AXGroup", hasLabel(current, "Codex") else { return nil }
                step = .webviewDocument
            } else if node.role == "AXWebArea" {
                switch step {
                case .content:
                    document = current
                    step = .frame
                case .webviewDocument:
                    step = .webview
                case .workbench:
                    guard let document else { return nil }
                    return (current, CodexFocus(document: document, prompt: prompt))
                default:
                    return nil
                }
            } else if step == .webview, domClasses(current).contains("webview") {
                step = .overlay
            } else if step == .overlay, domClasses(current).contains("webview-overlay-content") {
                step = .workbench
            }
            guard let parent = element(kAXParentAttribute as CFString, of: current) else { return nil }
            current = parent
        }
        return nil
    }

    /// メッセージ履歴が長くても、文書末尾の入力欄側から件数と時間を制限して探索する。
    private func generating(in document: AXUIElement, window: AXUIElement) -> Bool {
        let deadline = DispatchTime.now() + .milliseconds(15)
        var stack = [document]
        let children = kAXChildrenAttribute as CFString
        for _ in 0..<Self.maxSearchElements {
            guard DispatchTime.now() < deadline, let node = stack.popLast() else { return false }
            guard let info = structure(of: node) else { continue }
            if info.role == "AXButton" {
                guard domClasses(node).contains("size-token-button-composer"),
                      hasLabel(node, "Stop", "停止"),
                      let owner = element(kAXWindowAttribute as CFString, of: node), CFEqual(owner, window)
                else { continue }
                var attrs: CFArray?
                guard AXUIElementCopyMultipleAttributeValues(
                    node, [kAXEnabledAttribute, "AXHidden"] as CFArray, [], &attrs
                ) == .success, let flags = attrs as? [Bool], flags == [true, false],
                      DispatchTime.now() < deadline else { return false }
                return true
            }
            if !CFEqual(node, document) && (info.role == "AXWebArea" || info.role == "AXStaticText"
                || info.role == "AXTextArea" || info.role == "AXTextField") { continue }
            var count = 0
            guard AXUIElementGetAttributeValueCount(node, children, &count) == .success, count > 0 else { continue }
            let limit = min(count, 32, Self.maxSearchElements - stack.count)
            var values: CFArray?
            guard limit > 0, AXUIElementCopyAttributeValues(node, children, count - limit, limit, &values) == .success,
                  let nodes = values as? [AXUIElement] else { continue }
            stack.append(contentsOf: nodes)
        }
        return false
    }

    /// フォーカスした入力面から、VS Codeのエディター領域を含む作業画面までたどる。
    private func editorWorkbench(for editor: AXUIElement, deadline: DispatchTime) -> AXUIElement? {
        var current = editor
        var inEditor = false
        for _ in 0..<Self.maxFocusAncestors {
            guard DispatchTime.now() < deadline, let structure = structure(of: current) else {
                return nil
            }
            if structure.role == "AXWebArea" {
                return inEditor ? current : nil
            }
            if structure.identifier.hasPrefix(Self.workbenchPartPrefix) {
                guard !inEditor, structure.identifier == Self.editorIdentifier else {
                    return nil
                }
                inEditor = true
            }
            guard let parent = element(kAXParentAttribute as CFString, of: current) else {
                return nil
            }
            current = parent
        }
        return nil
    }

    /// 役割とDOM識別子だけを一度に取得し、表示名や入力値は要求しない。
    private func structure(of element: AXUIElement) -> (role: String, identifier: String)? {
        var attributes: CFArray?
        guard AXUIElementCopyMultipleAttributeValues(
            element, [kAXRoleAttribute, "AXDOMIdentifier"] as CFArray, [], &attributes
        ) == .success,
              let values = attributes as? [Any], values.count == 2, let role = values[0] as? String
        else {
            return nil
        }
        return (role, values[1] as? String ?? "")
    }

    /// 作業画面の構造要素から識別子を探し、別のパネル・Web領域・項目の中はたどらない。
    private func find(identifier: String, in root: AXUIElement, deadline: DispatchTime) -> AXUIElement? {
        var nodes = [root]
        var index = 0
        var match: AXUIElement?
        while index < nodes.count {
            guard DispatchTime.now() < deadline, let structure = structure(of: nodes[index]) else {
                return nil
            }
            let node = nodes[index]
            index += 1
            if structure.identifier == identifier {
                guard match == nil else {
                    return nil
                }
                match = node
                continue
            }
            if index != 1 && (structure.identifier.hasPrefix(Self.workbenchPartPrefix)
                || structure.identifier.hasPrefix(Self.windowMarkerPrefix)
                || structure.role == "AXWebArea" || !Self.workbenchContainers.contains(structure.role)) {
                continue
            }
            var count = 0
            let attribute = kAXChildrenAttribute as CFString
            switch AXUIElementGetAttributeValueCount(node, attribute, &count) {
            case .noValue, .attributeUnsupported:
                continue
            case .success:
                break
            default:
                return nil
            }
            if count == 0 {
                continue
            }
            var values: CFArray?
            guard count > 0, count <= Self.maxSearchElements - nodes.count,
                  DispatchTime.now() < deadline,
                  AXUIElementCopyAttributeValues(node, attribute, 0, count, &values) == .success,
                  let children = values as? [AXUIElement], children.count == count
            else {
                return nil
            }
            nodes.append(contentsOf: children)
        }
        return DispatchTime.now() < deadline ? match : nil
    }

    /// 操作時刻の前後で観測条件を照合し、生のイベントや操作内容を含まない応答を返す。
    private func sample(_ sequence: UInt64, catalog: Bool) {
        windowMarkerUnconfirmed = false
        let observedGeneration = generation
        let before = catalog && canObserve(catalog: true) && prepareFocusObserver() ? currentFocus() : nil
        let codex = before.flatMap { focus in
            focus.codex.map { chat in
                CodexSurface(prompt: chat.prompt, generating: generating(in: chat.document, window: focus.window))
            }
        }
        guard (!catalog || before != nil), canObserve(catalog: catalog),
              let (input, nowMs) = InputBaseline.read(), canObserve(catalog: catalog),
              !catalog || (before.flatMap { previous in currentFocus().map { previous.matches($0) } } == true),
              !catalog || bundle != Self.vscodeBundleIdentifier || canObserve(catalog: true),
              observedGeneration == generation
        else {
            baseline = nil
            previousFocus = nil
            send(StatusResponse(kind: "unavailable", sequence: sequence, blocked: blockedState(catalog: catalog)))
            return
        }
        if let before, let previousFocus, !previousFocus.matches(before) {
            invalidate()
            send(StatusResponse(kind: "unavailable", sequence: sequence))
            return
        }
        previousFocus = before
        if let baseline {
            let delta = input.count &- baseline.count
            if delta > UInt32(Int32.max) || (delta != 0 && input.lastInputMs < baseline.lastInputMs) {
                invalidate()
                send(StatusResponse(kind: "unavailable", sequence: sequence))
                return
            }
            if delta != 0 {
                self.baseline = input
            }
        } else {
            baseline = input
        }
        guard let baseline, nowMs >= baseline.lastInputMs,
              let ageMs = UInt32(exactly: nowMs - baseline.lastInputMs) else {
            send(StatusResponse(kind: "unavailable", sequence: sequence))
            return
        }
        send(SampleResponse(
            sequence: sequence,
            window_id: UInt32(application.processIdentifier),
            generation: observedGeneration,
            tick: UInt32(truncatingIfNeeded: baseline.lastInputMs),
            age_ms: ageMs,
            sampled_at_uptime_ms: nowMs,
            codex: codex
        ))
    }

    /// 一度に固定長だけ読み取り、長すぎる要求や不正なJSONで通信を終了する。
    private func readRequests() {
        var bytes = [UInt8](repeating: 0, count: Self.maxRequestBytes)
        let count = bytes.withUnsafeMutableBytes { buffer in
            Darwin.read(STDIN_FILENO, buffer.baseAddress, buffer.count)
        }
        if count <= 0 {
            if count == 0 || (errno != EINTR && errno != EAGAIN) {
                stop(failed: count != 0 || !bufferedLine.isEmpty)
            }
            return
        }
        for byte in bytes[..<count] {
            if byte == 0x0A {
                guard let request = try? JSONDecoder().decode(SampleRequest.self, from: bufferedLine),
                      request.sequence > 0
                else {
                    stop(failed: true)
                    return
                }
                bufferedLine.removeAll(keepingCapacity: true)
                sample(request.sequence, catalog: request.catalog == true)
                if stopped {
                    return
                }
            } else {
                guard bufferedLine.count < Self.maxRequestBytes - 1 else {
                    stop(failed: true)
                    return
                }
                bufferedLine.append(byte)
            }
        }
    }

    /// 固定形式のJSONを一行送信し、ホストが読み取れない場合は観測を終了する。
    private func send<T: Encodable>(_ response: T) {
        guard !stopped else {
            return
        }
        guard var data = try? JSONEncoder().encode(response) else {
            stop(failed: true)
            return
        }
        data.append(0x0A)
        let written = data.withUnsafeBytes { buffer in
            Darwin.write(STDOUT_FILENO, buffer.baseAddress, buffer.count)
        }
        if written != data.count {
            stop(failed: true)
        }
    }

    /// 監視を止め、標準出力に診断文や入力データを混ぜずに終了する。
    private func stop(failed: Bool) {
        stopped = true
        exitCode = failed ? EXIT_FAILURE : EXIT_SUCCESS
        CFRunLoopStop(CFRunLoopGetMain())
    }
}

/// パイプの遅延で通知処理が止まらないよう、標準入出力をノンブロッキングにする。
private func setNonblocking(_ fd: Int32) -> Bool {
    let flags = fcntl(fd, F_GETFL)
    return flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0
}

/// 計測プロセスを起動したアプリ自身か、その子プロセスの観測だけを受け付ける。
private func belongsToApplication(_ parent: pid_t, _ app: pid_t) -> Bool {
    var pid = parent
    for _ in 0..<8 {
        if pid == app {
            return true
        }
        if pid <= 1 {
            return false
        }
        pid = timeinlayParentPID(pid)
    }
    return false
}

guard (4...5).contains(CommandLine.arguments.count),
      let pid = pid_t(CommandLine.arguments[1]), pid > 1,
      let parent = pid_t(CommandLine.arguments[3]), parent > 1,
      parent == timeinlayParentPID(getppid()), belongsToApplication(parent, pid),
      ["com.google.Chrome", ForegroundObservation.vscodeBundleIdentifier].contains(CommandLine.arguments[2]),
      let observer = ForegroundObservation(
          pid: pid, bundle: CommandLine.arguments[2], windowKey: CommandLine.arguments.dropFirst(4).first
      ),
      setNonblocking(STDIN_FILENO), setNonblocking(STDOUT_FILENO)
else {
    exit(EXIT_FAILURE)
}

exit(observer.run())

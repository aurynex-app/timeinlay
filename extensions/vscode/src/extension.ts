/** VS Codeで確認したローカルファイル、Codexの作業フォルダーとウィンドウの状態を計測プロセスに通知する。 */
import { execFile, spawn, type ChildProcessByStdio } from "node:child_process";
import { randomBytes } from "node:crypto";
import { constants } from "node:fs";
import { access, lstat, mkdtemp, open, stat, writeFile } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { basename, dirname, isAbsolute, join, normalize, parse } from "node:path";
import type { Readable, Writable } from "node:stream";
import { setTimeout as delay } from "node:timers/promises";
import * as vscode from "vscode";

/** 1回の試作で使う架空ファイルと一時データベースのパスを保持する。 */
interface Fixtures {
  readonly a: string;
  readonly b: string;
  readonly outside: string;
  readonly database: string;
}

/** 対象外と、対象を特定できない状態を区別する。 */
type NoTarget = { kind: "outside" } | { kind: "unavailable" };

/** 通常のファイル照会には前面のファイルだけを返す。 */
type Observation = { kind: "file"; path: string } | NoTarget;

/** OS側でCodexを確認した専用の照会に限り、開いているフォルダーを返す。 */
type CodexObservation = { kind: "workspace"; path: string } | NoTarget;

/** 旧来の試験用計測と、アプリの登録済み案件を使う計測の区別。 */
type RecordingOptions =
  | { kind: "prototype"; fixtures: Fixtures }
  | { kind: "catalog"; database: string; onConnected?: () => void };

/** 起動元に応じて記憶済みの実行ファイルを使い、自動接続の待機だけを取り消せるようにする。 */
interface RecordingStart {
  readonly useRememberedExecutable?: boolean;
  readonly startupSignal?: AbortSignal;
}

/** サイドバーに表示する、このウィンドウのプロジェクト計測の接続状態。 */
type CatalogState = "stopped" | "connecting" | "connected" | "stopping";

/** 最初の照会が届くまでは接続済みと表示しない。 */
const connectionLabels = {
  stopped: ["未接続", "パネルで「接続する」を押してください。"],
  connecting: ["接続中", "TimeInlay 本体を起動してお待ちください。"],
  connected: ["接続済み", "このウィンドウで登録した対象を操作すると計測します。"],
  stopping: ["切断中", "記録を確定しています。"],
};

/** このウィンドウの計測プロセスが確認した停止理由だけを案内する。 */
const observationLabels = {
  outside: ["対象外", "登録先のフォルダーとプロジェクトの自動計測設定を確認してください。"],
  idle: ["操作待ち", "計測対象を操作すると計測を再開します。"],
  locked: ["ロック中", "ロック解除後に計測対象を操作してください。"],
  sleeping: ["スリープ中", "復帰後に計測対象を操作してください。"],
  vscode_window_unconfirmed: ["表示を確認", "ステータスバーと TimeInlay の項目を表示してください。"],
  connection_error: ["確認待ち", "ローカルファイルを開いて操作してください。Codex では登録したフォルダーを1つだけ開いてください。"],
  storage_error: ["保存エラー", "TimeInlay 本体で保存状態を確認してください。"],
  permission_denied: ["権限を確認", process.platform === "darwin"
    ? "接続済みですが、アクセシビリティの許可がないため計測を停止しています。\nシステム設定の「アクセシビリティ」で Visual Studio Code をオンにし、登録したファイルに戻って操作してください。"
    : "TimeInlay 本体で連携手順を確認してください。"],
  not_configured: ["未設定", "TimeInlay 本体で計測対象を登録してください。"],
  connection_lost: ["接続エラー", "TimeInlay 本体を確認してから再接続してください。"],
};

/** 状態の通知がないときは実際に計測中かどうかを推測しない。 */
type CatalogHint = keyof typeof observationLabels | "connected";

/** 計測ツールの照合結果と、次に利用者が行う操作を示す。 */
const codexLabels = {
  recording: ["Codex 計測中", "指示の入力中も計測しています。送信しなくても記録に残ります。"],
  generating: ["生成待ちを計測中", "このチャットを前面にしている間、生成待ちの時間を加算します。"],
  ready: ["Codex 操作待ち", "このウィンドウの Codex チャットで入力やスクロールをすると計測を開始します。"],
  unconfirmed: ["Codex 確認待ち", "登録したフォルダーを1つだけ開き、下部に TimeInlay を表示して Codex の入力欄をクリックしてください。"],
};
const statusLabels = { ...connectionLabels, ...observationLabels, ...codexLabels };
const codexStatusTimeoutMs = 2_500;

/** このウィンドウの照合後に通知される表示状態。inactive で通常の接続表示に戻す。 */
type CodexStatus = keyof typeof codexLabels | "inactive";

/** 計測側から届く対象照会、本体未起動、確定済み終了の通知。 */
type RecorderMessage = { kind: "sample" | "codex_workspace"; sequence: number }
  | { kind: "codex_status"; state: CodexStatus }
  | { kind: "app_shutdown" }
  | { kind: "desktop_unavailable" };

const recordingLabels = { prototype: "試作計測", catalog: "プロジェクトの計測" };
const MAX_SAMPLE_REQUEST_BYTES = 256;
const catalogExecutableKey = "catalogExecutable";
const startupWaitMs = 25_000;
const startupPollMs = 1_000;

let activeSession: RecordingSession | undefined;
let starting: RecordingOptions["kind"] | undefined;
let deactivating = false;
let automaticStart: AbortController | undefined;
let catalogWindowKey: string | undefined;
let windowMarker: vscode.StatusBarItem | undefined;

/** 計測プロセスと起動処理の状態から、サイドバーの案内と操作を切り替える。 */
function refreshCatalogView(): void {
  const session = activeSession?.options.kind === "catalog" ? activeSession : undefined;
  const connecting = starting === "catalog" || automaticStart?.signal.aborted === false;
  const state = session?.catalogState ?? (connecting ? "connecting" : "stopped");
  const hint = state === "connected" ? session?.displayHint ?? "connected" : state;
  if (windowMarker) {
    const [label, detail] = statusLabels[hint];
    windowMarker.text = `$(clock) TimeInlay ${label}`;
    windowMarker.tooltip = `${detail}\nクリックして接続パネルを開きます。`;
  }
  void vscode.commands.executeCommand("setContext", "timeinlay.catalogHint", hint);
  void vscode.commands.executeCommand("setContext", "timeinlay.catalogState", state);
}

/** 本体と同じ上限でウィンドウ別の状態名だけを読む。未通知なら接続の事実だけを示す。 */
async function readCatalogHint(database: string): Promise<CatalogHint> {
  const path = `${database}.recording.vscode-window-${windowKey()}.status`;
  try {
    const info = await lstat(path);
    if (!info.isFile() || info.size > 32) {
      return "connected";
    }
    const file = await open(path, "r");
    try {
      const { buffer, bytesRead } = await file.read(Buffer.alloc(33));
      const marker = buffer.toString("utf8", 0, bytesRead);
      if (Object.hasOwn(observationLabels, marker)) {
        return marker as CatalogHint;
      }
    } finally {
      await file.close();
    }
  } catch {
    // 状態の通知がなくても照会への応答と計測は続ける。
  }
  return "connected";
}

/** Rustから届いた行を検証し、既知の通知だけを受け付ける。 */
function readRecorderMessage(line: Buffer): RecorderMessage | undefined {
  let request: unknown;
  try {
    request = JSON.parse(line.toString("utf8"));
  } catch {
    return undefined;
  }
  if (typeof request !== "object" || request === null || !("kind" in request)) {
    return undefined;
  }
  if (request.kind === "app_shutdown" && Object.keys(request).length === 1) {
    return { kind: "app_shutdown" };
  }
  if (request.kind === "desktop_unavailable" && Object.keys(request).length === 1) {
    return { kind: "desktop_unavailable" };
  }
  if (request.kind === "codex_status" && Object.keys(request).length === 2 && "state" in request) {
    const state = request.state;
    if (state === "recording" || state === "generating" || state === "ready"
      || state === "inactive" || state === "unconfirmed") {
      return { kind: "codex_status", state };
    }
  }
  if (
    (request.kind !== "sample" && request.kind !== "codex_workspace") ||
    !("sequence" in request) ||
    typeof request.sequence !== "number" ||
    !Number.isSafeInteger(request.sequence) ||
    request.sequence < 1 ||
    Object.keys(request).length !== 2
  ) {
    return undefined;
  }
  return { kind: request.kind, sequence: request.sequence };
}

/** Windowsで照合に回す候補を、同じ試験フォルダー内の英数字名の表記違いに絞る。 */
function isWindowsFixtureCandidate(observed: string, registered: string): boolean {
  const folder = dirname(observed);
  const name = basename(observed);
  return folder === dirname(registered)
    && observed === join(folder, name)
    && /^[A-Za-z0-9.]+$/.test(name)
    && name.toLowerCase() === basename(registered).toLowerCase();
}

/** ドライブまたは共有名まで指定されたWindowsの絶対パスだけを扱う。 */
function isWindowsAbsolutePath(path: string): boolean {
  return isAbsolute(path) && parse(path).root.length > 1;
}

/** リモート接続やブラウザーで実行中のウィンドウを除外する。 */
function isLocalDesktop(): boolean {
  return vscode.env.uiKind === vscode.UIKind.Desktop && vscode.env.remoteName === undefined;
}

/** 登録ルールと同じ表記の絶対パスだけを渡し、Windows の共有・デバイスパスを除く。 */
function isCodexFolderPath(path: string): boolean {
  if (normalize(path) !== path) return false;
  if (process.platform === "darwin") {
    return isAbsolute(path) && !path.includes("\0") && (path === "/" || !path.endsWith("/"));
  }
  return process.platform === "win32" && /^[A-Za-z]:\\/.test(path) && !/[<>:"|?*\x00-\x1f]/.test(path.slice(3));
}

/** 前面のCodexに対応するフォルダーが一意のときだけ、本文や背面エディターを調べずに返す。 */
function codexWorkspace(): CodexObservation {
  if (vscode.workspace.getConfiguration("timeinlay").get("trackCodex") !== true) {
    return { kind: "outside" };
  }
  if (!isLocalDesktop() || !vscode.window.state.focused || !vscode.extensions.getExtension("openai.chatgpt")?.isActive) {
    return { kind: "unavailable" };
  }
  const folders = vscode.workspace.workspaceFolders;
  const uri = folders?.length === 1 ? folders[0].uri : undefined;
  if (uri?.scheme !== "file" || uri.authority !== "") {
    return { kind: "unavailable" };
  }
  const path = uri.fsPath;
  if (!isCodexFolderPath(path)) {
    return { kind: "unavailable" };
  }
  return { kind: "workspace", path };
}

/** 同じ拡張ウィンドウで再接続しても変わらない照合値を作る。外部データは含めない。 */
function windowKey(): string {
  catalogWindowKey ??= randomBytes(16).toString("hex");
  return catalogWindowKey;
}

/** 未接続でも接続パネルを開けるようにし、計測時は同じ識別子でウィンドウを照合する。 */
function createWindowMarker(key: string): vscode.StatusBarItem {
  const item = vscode.window.createStatusBarItem(`catalog-window.${key}`, vscode.StatusBarAlignment.Left);
  item.name = "TimeInlay のプロジェクト計測";
  item.command = "timeinlay.recording.focus";
  return item;
}

/** 計測プロセス1つを管理し、観測の通知と終了を順に行う。 */
class RecordingSession {
  readonly spawned: Promise<boolean>;
  private readonly child: ChildProcessByStdio<Writable, Readable, null>
    | ChildProcessByStdio<Writable, null, null>;
  private readonly exited: Promise<boolean>;
  private hint: CatalogHint = "connected";
  private codexStatus: CodexStatus = "inactive";
  private codexTimer?: NodeJS.Timeout;
  private codexWorkspaceUntil = 0;
  private requestLine = Buffer.alloc(0);
  private listeners: vscode.Disposable[] = [];
  private timer?: NodeJS.Timeout;
  private failed = false;
  private backpressure = false;
  private closed = false;
  private stopping = false;
  private applicationShutdown = false;
  private desktopUnavailable = false;
  private sampled = false;

  /** 計測モードに応じたDBと対象を渡し、シェルを介さずに計測プロセスを起動する。 */
  constructor(executable: string, readonly options: RecordingOptions, private readonly automatic: boolean) {
    const args = options.kind === "catalog"
      ? [process.platform === "darwin" ? "record-catalog-macos" : "record-catalog-windows", options.database]
      : [process.platform === "win32" ? "record-windows" : "record",
        options.fixtures.database, options.fixtures.a, options.fixtures.b];
    const pullMode = process.platform === "win32" || options.kind === "catalog";
    if (pullMode) {
      args.push(String(process.ppid));
    }
    if (options.kind === "catalog") {
      args.push(windowKey());
    }
    if (automatic) {
      args.push("--wait-for-desktop");
    }
    this.child = pullMode
      ? spawn(executable, args, {
        stdio: ["pipe", "pipe", "ignore"],
        windowsHide: true,
        // 専用照会に応答できることを通知し、計測の許可は照会ごとに設定から判定する。
        ...(options.kind === "catalog" ? { env: {
          ...process.env, TIMEINLAY_VSCODE_CODEX: "1", TIMEINLAY_VSCODE_CODEX_STATUS: "1",
        } } : {}),
      })
      : spawn(executable, args, { stdio: ["pipe", "ignore", "ignore"], windowsHide: true });
    this.spawned = new Promise<boolean>((resolve) => {
      this.child.once("spawn", () => resolve(true));
      this.child.on("error", () => {
        this.failed = true;
        this.clearCodexStatus();
        resolve(false);
      });
    });
    this.child.stdin.on("error", () => {
      if (this.applicationShutdown || this.desktopUnavailable) {
        return;
      }
      if (this.child.stdout) {
        this.failConnection();
      } else {
        this.failed = true;
        this.stopObserving();
      }
    });
    this.exited = new Promise<boolean>((resolve) => {
      this.child.once("close", (code) => {
        this.closed = true;
        this.stopObserving();
        if (activeSession === this) {
          activeSession = undefined;
          refreshCatalogView();
        }
        if (this.applicationShutdown && code === 0 && !this.failed) {
          void vscode.window.showInformationMessage("TimeInlayの終了に伴い、プロジェクトの計測を終了しました。");
        } else if ((!this.stopping || this.applicationShutdown)
          && !(this.desktopUnavailable && code === 0 && !this.failed)) {
          const label = recordingLabels[this.options.kind];
          const message = this.options.kind === "catalog" && !this.sampled
            ? "TimeInlay に接続できませんでした。本体を起動し、時計アイコンから「接続する」を押してください。"
            : this.backpressure
              ? `${label}への通知が滞ったため停止しました。実行ファイルと空き容量を確認してください。`
              : `${label}との接続が終了しました。実行ファイルと空き容量を確認してください。`;
          void vscode.window.showErrorMessage(message);
        }
        resolve(code === 0 && !this.failed);
      });
    });
    if (this.child.stdout) {
      this.child.stdout.on("data", (chunk: Buffer) => this.receiveSampleRequests(chunk));
      this.child.stdout.on("error", () => this.failConnection());
      this.child.stdout.once("close", () => {
        if (!this.stopping && !this.desktopUnavailable) {
          this.failConnection();
        }
      });
    }
  }

  /** 接続前の本体未起動を通知して正常終了したプロセスだけを再試行する。 */
  async shouldRetryAtStartup(): Promise<boolean> {
    return await this.exited && this.desktopUnavailable && !this.stopping;
  }

  /** 計測プロセスから最初の照会を受け取った時点で接続済みとする。 */
  get catalogState(): CatalogState {
    if (this.stopping) {
      return "stopping";
    }
    return this.sampled ? "connected" : "connecting";
  }

  /** 保存異常や切断を優先し、最新の通知と矛盾しない場合だけ Codex の状態を表示する。 */
  get displayHint(): CatalogHint | keyof typeof codexLabels {
    if (this.hint === "storage_error") return this.hint;
    if (this.failed) return "connection_lost";
    if (this.codexStatus !== "inactive" &&
      (this.hint === "connected"
        || (this.codexStatus === "ready" && this.hint === "idle")
        || (this.codexStatus === "unconfirmed" && this.hint === "connection_error"))) {
      return this.codexStatus;
    }
    return this.hint;
  }

  /** 対象変更や通知の途絶で、以前の作業フォルダーへの通知を無効にする。 */
  private clearCodexStatus(): void {
    this.codexWorkspaceUntil = 0;
    clearTimeout(this.codexTimer);
    this.codexTimer = undefined;
    if (this.codexStatus !== "inactive") {
      this.codexStatus = "inactive";
      if (activeSession === this) refreshCatalogView();
    }
  }

  /** 前面の同じウィンドウの通知だけを表示し、状態が同じ間は期限だけを延長する。 */
  private receiveCodexStatus(state: CodexStatus): void {
    if (state === "inactive" || activeSession !== this || !this.sampled || this.closed || this.failed
      || !vscode.window.state.focused || !isLocalDesktop()
      || vscode.workspace.getConfiguration("timeinlay").get("trackCodex") !== true
      || (state !== "unconfirmed" && (performance.now() >= this.codexWorkspaceUntil
        || codexWorkspace().kind !== "workspace"))) {
      this.clearCodexStatus();
      return;
    }
    if (state === "unconfirmed") this.codexWorkspaceUntil = 0;
    clearTimeout(this.codexTimer);
    this.codexTimer = setTimeout(() => this.clearCodexStatus(), codexStatusTimeoutMs);
    if (state !== this.codexStatus) {
      this.codexStatus = state;
      refreshCatalogView();
    }
  }

  /** 計測の応答とは独立に状態を読み、終了済みセッションの通知で表示を戻さない。 */
  private async updateHint(database: string): Promise<void> {
    const hint = await readCatalogHint(database);
    if (activeSession !== this || this.stopping || this.failed) {
      return;
    }
    if (hint !== this.hint) {
      this.hint = hint;
      if (hint !== "connected" && this.displayHint === hint) this.clearCodexStatus();
      refreshCatalogView();
    }
    this.timer = setTimeout(() => void this.updateHint(database), 750);
  }

  /** 照会型の計測では切り替えを即時通知し、旧来の試作では状態そのものを送る。 */
  observe(): void {
    if (this.closed || this.stopping || this.failed || this.desktopUnavailable) {
      return;
    }
    if (this.child.stdout) {
      this.watchEditorChanges();
      return;
    }
    this.listeners = [
      vscode.window.onDidChangeActiveTextEditor(() => this.publish()),
      vscode.window.onDidChangeWindowState(() => this.publish()),
      vscode.window.tabGroups.onDidChangeTabs(() => this.publish()),
    ];
    this.timer = setInterval(() => this.publish(), 1000);
    this.publish();
  }

  /** 表示対象、フォーカス、Codexの計測条件の変更を対象情報なしで通知する。 */
  private watchEditorChanges(): void {
    let previousGroup = vscode.window.tabGroups.activeTabGroup;
    let previousTab = previousGroup.activeTab;
    let previousEditor = vscode.window.activeTextEditor;
    let previousFocus = vscode.window.state.focused;

    /** 同じタブの編集状態などの更新を除き、現在の照会が使えなくなったことを知らせる。 */
    const notifyChange = (): void => {
      const group = vscode.window.tabGroups.activeTabGroup;
      const tab = group.activeTab;
      const editor = vscode.window.activeTextEditor;
      const focused = vscode.window.state.focused;
      if (group === previousGroup && tab === previousTab && editor === previousEditor && focused === previousFocus) {
        return;
      }
      const focusChanged = focused !== previousFocus;
      previousGroup = group;
      previousTab = tab;
      previousEditor = editor;
      previousFocus = focused;
      // 前面を再照合中の Codex が背面のファイルだけを切り替えても、生成待ちを中断しない。
      // 実際の入力先変更は OS 側でも監視し、次の通常照会からファイルの切替通知に戻す。
      if (!focusChanged && focused && performance.now() < this.codexWorkspaceUntil) return;
      this.clearCodexStatus();
      this.send({ kind: "editor_changed" });
    };

    this.listeners = [
      vscode.window.onDidChangeActiveTextEditor(notifyChange),
      vscode.window.onDidChangeWindowState(notifyChange),
      vscode.window.tabGroups.onDidChangeTabs(notifyChange),
      vscode.window.tabGroups.onDidChangeTabGroups(notifyChange),
    ];
    if (this.options.kind === "catalog") {
      this.listeners.push(
        vscode.workspace.onDidChangeWorkspaceFolders(() => {
          this.clearCodexStatus();
          this.send({ kind: "editor_changed" });
        }),
        vscode.workspace.onDidChangeConfiguration((event) => {
          if (event.affectsConfiguration("timeinlay.trackCodex")) {
            this.clearCodexStatus();
            this.send({ kind: "editor_changed" });
          }
        }),
      );
    }
  }

  /** 最後に終了を1回だけ通知し、計測プロセスが閉じるまで待つ。 */
  stop(): Promise<boolean> {
    if (!this.closed && !this.stopping) {
      this.stopping = true;
      refreshCatalogView();
      this.stopObserving();
      if (!this.child.stdin.destroyed && !this.child.stdin.writableEnded) {
        this.child.stdin.end('{"kind":"stop"}\n');
      }
    }
    return this.exited;
  }

  /** 定期通知とエディターの監視を解除する。 */
  private stopObserving(): void {
    clearInterval(this.timer);
    this.clearCodexStatus();
    for (const listener of this.listeners) {
      listener.dispose();
    }
    this.listeners = [];
    this.requestLine = Buffer.alloc(0);
  }

  /** 不正な要求やパイプの途絶があれば、最後の途中保存から再開できる状態で停止する。 */
  private failConnection(backpressure = false): void {
    if (this.closed || this.failed) {
      return;
    }
    this.failed = true;
    this.backpressure = backpressure;
    this.stopObserving();
    this.child.kill();
  }

  /** 計測プロセスの通知を上限付きで読み、接続前の本体待ちと計測後の終了を区別する。 */
  private receiveSampleRequests(chunk: Buffer): void {
    let offset = 0;
    while (offset < chunk.length && !this.stopping && !this.failed) {
      const newline = chunk.indexOf(0x0a, offset);
      const end = newline === -1 ? chunk.length : newline;
      if (this.requestLine.length + end - offset > MAX_SAMPLE_REQUEST_BYTES) {
        this.failConnection();
        return;
      }
      this.requestLine = Buffer.concat([this.requestLine, chunk.subarray(offset, end)]);
      if (newline === -1) {
        return;
      }
      const message = readRecorderMessage(this.requestLine);
      this.requestLine = Buffer.alloc(0);
      if (!message || this.desktopUnavailable || (message.kind !== "sample" && this.options.kind !== "catalog")) {
        this.failConnection();
        return;
      }
      if (message.kind === "app_shutdown") {
        this.applicationShutdown = true;
        this.stopping = true;
        refreshCatalogView();
        this.stopObserving();
        return;
      }
      if (message.kind === "codex_status") {
        this.receiveCodexStatus(message.state);
      } else if (message.kind === "desktop_unavailable") {
        if (!this.automatic || this.sampled) {
          this.failConnection();
          return;
        }
        this.desktopUnavailable = true;
        this.stopObserving();
      } else {
        if (!this.sampled) {
          this.sampled = true;
          if (this.options.kind === "catalog") {
            this.options.onConnected?.();
            refreshCatalogView();
            void this.updateHint(this.options.database);
          }
        }
        if (message.kind === "codex_workspace") {
          const workspace = codexWorkspace();
          if (workspace.kind === "workspace") {
            this.codexWorkspaceUntil = performance.now() + codexStatusTimeoutMs;
          } else {
            this.resetCodexWorkspace();
          }
          this.send({ ...workspace, sequence: message.sequence });
        } else {
          this.resetCodexWorkspace();
          this.publish(message.sequence);
        }
      }
      offset = newline + 1;
    }
  }

  /** 通常照会や照合不能時には背面変更の除外を止め、確認待ちの案内は次の通知まで維持する。 */
  private resetCodexWorkspace(): void {
    this.codexWorkspaceUntil = 0;
    if (this.codexStatus !== "unconfirmed") this.clearCodexStatus();
  }

  /** 現在の観測を改行区切りのJSONで送る。確認要求への応答には連番を返す。 */
  private publish(sequence?: number): void {
    const observation = this.observation();
    this.send(sequence === undefined ? observation : { ...observation, sequence });
  }

  /** 観測または切り替えを同じパイプに順に送り、送信できない場合は接続を止める。 */
  private send(message: Observation | ((Observation | CodexObservation) & { sequence: number })
    | { kind: "editor_changed" }): void {
    if (this.closed || this.stopping || this.failed || this.desktopUnavailable || !this.child.stdin.writable) {
      return;
    }
    if (!this.child.stdin.write(`${JSON.stringify(message)}\n`)) {
      this.failConnection(true);
    }
  }

  /** 前面ウィンドウで照合できたローカルファイルを、計測モードに応じて報告する。 */
  private observation(): Observation {
    if (!vscode.window.state.focused) {
      return this.child.stdout ? { kind: "unavailable" } : { kind: "outside" };
    }
    const input = vscode.window.tabGroups.activeTabGroup.activeTab?.input;
    if (input instanceof vscode.TabInputTerminal) {
      return { kind: "outside" };
    }
    const uri = vscode.window.activeTextEditor?.document.uri;
    if (uri?.scheme !== "file" || uri.authority !== "") {
      return { kind: "unavailable" };
    }
    if (this.child.stdout && (
      !(input instanceof vscode.TabInputText) || input.uri.toString() !== uri.toString()
    )) {
      return { kind: "unavailable" };
    }
    const path = uri.fsPath;
    if (this.options.kind === "catalog") {
      return isLocalAbsolutePath(path) ? { kind: "file", path } : { kind: "unavailable" };
    }
    const { a, b } = this.options.fixtures;
    const matched = path === a || path === b;
    const windowsCandidate = this.child.stdout !== null
      && (isWindowsFixtureCandidate(path, a) || isWindowsFixtureCandidate(path, b));
    if (matched || windowsCandidate) {
      return { kind: "file", path };
    }
    return { kind: "outside" };
  }
}

/** 他の作業に触れないよう、新しい一時ディレクトリに空の試験ファイルを作る。 */
async function createFixtures(): Promise<Fixtures> {
  const directory = await mkdtemp(join(tmpdir(), "timeinlay-"));
  const a = vscode.Uri.file(join(directory, "A.txt")).fsPath;
  const b = vscode.Uri.file(join(directory, "B.txt")).fsPath;
  const outside = vscode.Uri.file(join(directory, "C.txt")).fsPath;
  const database = vscode.Uri.file(join(directory, "timeinlay.sqlite3")).fsPath;
  await Promise.all([writeFile(a, ""), writeFile(b, ""), writeFile(outside, "")]);
  return { a, b, outside, database };
}

/** Windowsではルートまで含め、対象OSに合った絶対パスを受け付ける。 */
function isLocalAbsolutePath(path: string): boolean {
  return process.platform === "win32" ? isWindowsAbsolutePath(path) : isAbsolute(path);
}

/** 対応OSで案件画面が使うアプリデータの場所を求める。 */
function catalogDatabasePath(): string | undefined {
  const localData = process.platform === "darwin"
    ? join(homedir(), "Library", "Application Support")
    : process.env.LOCALAPPDATA;
  return localData && isLocalAbsolutePath(localData)
    ? join(localData, "com.timeinlay.report", "timeinlay.sqlite3")
    : undefined;
}

/** 明示的に選択するか、既に記憶した実行ファイルで指定の計測を始める。 */
async function startRecording(
  kind: RecordingOptions["kind"], context: vscode.ExtensionContext, start: RecordingStart = {},
): Promise<boolean> {
  const { startupSignal } = start;
  const automatic = startupSignal !== undefined;
  if (deactivating || startupSignal?.aborted) {
    return false;
  }
  const label = recordingLabels[kind];
  if (activeSession || starting) {
    const current = recordingLabels[activeSession?.options.kind ?? starting ?? kind];
    if (!automatic) {
      void vscode.window.showInformationMessage(`${current}の起動中、または接続中です。`);
    }
    return false;
  }
  if (kind === "catalog" && process.platform !== "win32" && process.platform !== "darwin") {
    if (!automatic) {
      void vscode.window.showWarningMessage("プロジェクトの計測はWindowsまたはmacOSのローカルVS Codeで開始してください。");
    }
    return false;
  }
  if (!isLocalDesktop()) {
    if (!automatic) {
      void vscode.window.showWarningMessage(`ローカルの VS Code ウィンドウで${label}を開始してください。`);
    }
    return false;
  }
  const database = kind === "catalog" ? catalogDatabasePath() : undefined;
  if (kind === "catalog" && database === undefined) {
    if (!automatic) {
      void vscode.window.showErrorMessage("プロジェクトの保存先を確認できませんでした。アプリのデータフォルダーを確認してください。");
    }
    return false;
  }
  starting = kind;
  refreshCatalogView();
  try {
    const remembered = automatic || start.useRememberedExecutable
      ? await rememberedExecutable(context) : undefined;
    const executable = automatic ? remembered : remembered ?? await selectExecutable(kind);
    if (!executable || deactivating || startupSignal?.aborted) {
      return false;
    }
    // 実行ファイルを取り違えても、その選択を次回の自動接続に残さない。
    const onConnected = automatic || remembered ? undefined : () => {
      void Promise.resolve(context.globalState.update(catalogExecutableKey, executable)).catch(() => {
        void vscode.window.showWarningMessage("自動起動に使う実行ファイルを記憶できませんでした。");
      });
    };
    const options: RecordingOptions = database === undefined
      ? { kind: "prototype", fixtures: await createFixtures() }
      : { kind: "catalog", database, onConnected };
    if (deactivating) {
      return false;
    }
    const session = new RecordingSession(executable, options, automatic);
    activeSession = session;
    if (await session.spawned && activeSession === session && !deactivating) {
      session.observe();
      if (kind === "prototype") {
        void vscode.window.showInformationMessage("試作実行ファイルを起動しました。「試験ファイルを開く」で試験を進めてください。");
      }
    }
    return automatic ? session.shouldRetryAtStartup() : false;
  } catch {
    if (!automatic) {
      const message = kind === "prototype"
        ? "試作計測を開始できませんでした。一時フォルダーと実行ファイルを確認してください。"
        : "プロジェクトの計測を開始できませんでした。プロジェクトの保存先と実行ファイルを確認してください。";
      void vscode.window.showErrorMessage(message);
    }
    return false;
  } finally {
    starting = undefined;
    refreshCatalogView();
  }
}

/** 自動起動の有効期間だけ、本体を待つと確認できた接続をやり直す。 */
async function startCatalogAtStartup(context: vscode.ExtensionContext): Promise<void> {
  const controller = new AbortController();
  automaticStart = controller;
  refreshCatalogView();
  const { signal } = controller;
  const deadline = performance.now() + startupWaitMs;
  try {
    while (!signal.aborted && performance.now() < deadline) {
      if (!await startRecording("catalog", context, { startupSignal: signal })) {
        return;
      }
      const remaining = deadline - performance.now();
      if (remaining > 0 && !signal.aborted) {
        await delay(Math.min(startupPollMs, remaining), undefined, { signal });
      }
    }
    if (!signal.aborted) {
      void vscode.window.showWarningMessage("TimeInlay 本体を起動してから、時計アイコンの「接続する」を押してください。");
    }
  } catch {
    // 停止や拡張終了による待機の取消後は再接続しない。
  } finally {
    if (automaticStart === controller) {
      automaticStart = undefined;
      refreshCatalogView();
    }
  }
}

/** 権限不足のときに利用者が押したリンクから設定画面を開く。許可は利用者が変更する。 */
function openMacAccessibility(): void {
  if (activeSession?.catalogState !== "connected" || activeSession.displayHint !== "permission_denied") {
    return;
  }
  execFile("/usr/bin/open", ["x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"], (error) => {
    if (error) {
      void vscode.window.showErrorMessage("システム設定を開けませんでした。「プライバシーとセキュリティ」→「アクセシビリティ」で Visual Studio Code をオンにしてください。");
    }
  });
}

/** アプリ本体から VS Code 用の計測ツールだけを取り出す。 */
function macCatalogTool(app: string): string {
  return join(app, "Contents", "MacOS", "timeinlay-prototype");
}

/** ディレクトリや実行権限のないファイルを候補や自動接続に使わない。 */
async function canRunMacTool(path: string): Promise<boolean> {
  try {
    if (!(await stat(path)).isFile()) {
      return false;
    }
    await access(path, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/** 標準のインストール先を候補にし、選択されたアプリだけに接続する。 */
async function selectMacCatalogTool(): Promise<string | undefined> {
  const choices: (vscode.QuickPickItem & { executable?: string })[] = [];
  for (const directory of ["/Applications", join(homedir(), "Applications")]) {
    const app = join(directory, "TimeInlay.app");
    const executable = macCatalogTool(app);
    if (await canRunMacTool(executable)) {
      choices.push({ label: "TimeInlay.app", description: app, executable });
    }
  }
  let executable: string | undefined;
  if (choices.length) {
    choices.push({ label: "別の場所から選ぶ…" });
    const choice = await vscode.window.showQuickPick(choices, {
      placeHolder: "起動している TimeInlay.app を選んで接続",
    });
    if (!choice) {
      return undefined;
    }
    executable = choice.executable;
  }
  if (!executable) {
    const files = await vscode.window.showOpenDialog({
      defaultUri: vscode.Uri.file("/Applications"),
      title: "TimeInlay.app または開発用の timeinlay-prototype を選択",
      openLabel: "TimeInlay に接続",
      canSelectMany: false,
      canSelectFiles: true,
      canSelectFolders: true,
    });
    const file = files?.[0];
    if (!file) {
      return undefined;
    }
    if (file.scheme !== "file" || file.authority !== "" || !isAbsolute(file.fsPath)) {
      void vscode.window.showWarningMessage("この Mac にある TimeInlay.app を選択してください。");
      return undefined;
    }
    executable = basename(file.fsPath).toLowerCase().endsWith(".app") ? macCatalogTool(file.fsPath) : file.fsPath;
  }
  if (basename(executable) !== "timeinlay-prototype" || !await canRunMacTool(executable)) {
    void vscode.window.showWarningMessage("計測ツールを実行できません。TimeInlay.app または開発用の timeinlay-prototype を選び直してください。");
    return undefined;
  }
  return executable;
}

/** 利用者が選択した端末内の実行ファイルだけを計測に渡す。 */
async function selectExecutable(kind: RecordingOptions["kind"]): Promise<string | undefined> {
  if (kind === "catalog" && process.platform === "darwin") {
    return selectMacCatalogTool();
  }
  const executableLabel = kind === "prototype" ? "試作実行ファイル" : "計測実行ファイル";
  let defaultUri: vscode.Uri | undefined;
  const local = process.env.LOCALAPPDATA;
  if (kind === "catalog" && process.platform === "win32" && local && isLocalAbsolutePath(local)) {
    const installed = join(local, "TimeInlay", "timeinlay-prototype.exe");
    try {
      if ((await stat(installed)).isFile()) {
        defaultUri = vscode.Uri.file(installed);
      }
    } catch {
      // 標準以外のインストール先でも手動で選択できるようにする。
    }
  }
  const files = await vscode.window.showOpenDialog({
    defaultUri,
    title: kind === "catalog" && process.platform === "win32"
      ? "TimeInlay の計測ツール timeinlay-prototype.exe を選択" : `TimeInlay の${executableLabel}を選択`,
    openLabel: `${executableLabel}を選択`,
    canSelectMany: false,
    canSelectFolders: false,
    canSelectFiles: true,
  });
  const executable = files?.[0];
  if (!executable) {
    return undefined;
  }
  if (executable.scheme !== "file" || executable.authority !== "" || !isAbsolute(executable.fsPath)) {
    void vscode.window.showWarningMessage(`端末内の${executableLabel}を選択してください。`);
    return undefined;
  }
  return executable.fsPath;
}

/** 以前に選択したローカルの実行ファイルが引き続き使えるか確かめる。 */
async function rememberedExecutable(context: vscode.ExtensionContext): Promise<string | undefined> {
  const executable = context.globalState.get<unknown>(catalogExecutableKey);
  if (typeof executable !== "string" || !isLocalAbsolutePath(executable)) {
    return undefined;
  }
  if (process.platform === "darwin") {
    return await canRunMacTool(executable) ? executable : undefined;
  }
  try {
    await access(executable);
    return executable;
  } catch {
    return undefined;
  }
}

/** 選ばれた試験ファイル1件をアクティブエディターで開く。 */
async function openFixture(): Promise<void> {
  const session = activeSession;
  if (!session || session.options.kind !== "prototype") {
    void vscode.window.showInformationMessage("先に「試作計測を開始」を実行してください。");
    return;
  }
  const { fixtures } = session.options;
  try {
    const selected = await vscode.window.showQuickPick([
      { label: "A（登録済み）", path: fixtures.a },
      { label: "B（登録済み）", path: fixtures.b },
      { label: "C（対象外）", path: fixtures.outside },
    ], { placeHolder: "開く試験ファイルを選択" });
    if (selected && activeSession === session) {
      await vscode.window.showTextDocument(vscode.Uri.file(selected.path), { preview: false });
    }
  } catch {
    void vscode.window.showErrorMessage("試験ファイルを開けませんでした。");
  }
}

/** 指定の計測を確定して終了し、試作の場合だけ確認用の一時DBの場所を表示する。 */
async function stopRecording(kind: RecordingOptions["kind"]): Promise<void> {
  const session = activeSession;
  const label = recordingLabels[kind];
  if (kind === "catalog" && automaticStart) {
    automaticStart.abort();
    refreshCatalogView();
    if (!session) {
      void vscode.window.showInformationMessage("プロジェクト計測の自動起動の待機を終了しました。");
      return;
    }
  }
  if (!session || session.options.kind !== kind) {
    void vscode.window.showInformationMessage(`起動中の${label}はありません。`);
    return;
  }
  if (await session.stop()) {
    const message = session.options.kind === "prototype"
      ? `試作計測を終了しました。試験DB：${session.options.fixtures.database}`
      : "このウィンドウの接続を解除しました。時計アイコンから再接続できます。";
    void vscode.window.showInformationMessage(message);
  } else {
    void vscode.window.showErrorMessage(`${label}を正常に終了できませんでした。`);
  }
}

/** 接続パネルから端末単位の設定を変更する。開いているフォルダーの設定には書き込まない。 */
async function setRecordingOption(option: "autoStart" | "trackCodex", enabled: boolean): Promise<void> {
  try {
    await vscode.workspace.getConfiguration("timeinlay")
      .update(option, enabled, vscode.ConfigurationTarget.Global);
  } catch {
    const label = option === "autoStart" ? "自動接続" : "Codex の計測設定";
    void vscode.window.showErrorMessage(`${label}を変更できませんでした。VS Code の設定で TimeInlay を確認してください。`);
  }
}

/** 試験とプロジェクト計測のコマンドを登録し、サイドバーの状態を表示する。 */
export function activate(context: vscode.ExtensionContext): void {
  deactivating = false;
  if ((process.platform === "win32" || process.platform === "darwin") && isLocalDesktop()) {
    windowMarker = createWindowMarker(windowKey());
    context.subscriptions.push(
      windowMarker,
      vscode.commands.registerCommand("timeinlay.enableCodex", () => setRecordingOption("trackCodex", true)),
      vscode.commands.registerCommand("timeinlay.disableCodex", () => setRecordingOption("trackCodex", false)),
    );
    if (process.platform === "darwin") {
      context.subscriptions.push(vscode.commands.registerCommand("timeinlay.openMacAccessibility", openMacAccessibility));
    }
  }
  context.subscriptions.push(
    vscode.commands.registerCommand("timeinlay.enableAutoStart", () => setRecordingOption("autoStart", true)),
    vscode.commands.registerCommand("timeinlay.disableAutoStart", () => setRecordingOption("autoStart", false)),
    vscode.commands.registerCommand("timeinlay.startPrototype", () => startRecording("prototype", context)),
    vscode.commands.registerCommand("timeinlay.openFixture", openFixture),
    vscode.commands.registerCommand("timeinlay.stopPrototype", () => stopRecording("prototype")),
    vscode.commands.registerCommand("timeinlay.startCatalogRecording", () => {
      automaticStart?.abort();
      return startRecording("catalog", context);
    }),
    vscode.commands.registerCommand("timeinlay.startCatalogFromView", () => {
      automaticStart?.abort();
      return startRecording("catalog", context, { useRememberedExecutable: true });
    }),
    vscode.commands.registerCommand("timeinlay.stopCatalogRecording", () => stopRecording("catalog")),
    vscode.window.registerTreeDataProvider<never>("timeinlay.recording", {
      getChildren: () => [],
      getTreeItem: (item) => item,
    }),
  );
  refreshCatalogView();
  windowMarker?.show();
  if (vscode.workspace.getConfiguration("timeinlay").get("autoStart", false)) {
    void startCatalogAtStartup(context);
  }
}

/** 拡張を停止する際は、新しいプロセスを開かず実行中の計測を終了する。 */
export async function deactivate(): Promise<void> {
  deactivating = true;
  automaticStart?.abort();
  await activeSession?.stop();
  windowMarker = undefined;
}

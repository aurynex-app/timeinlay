/** VS Codeで確認したローカルファイルとウィンドウの状態を計測プロセスに通知する。 */
import { spawn, type ChildProcessByStdio } from "node:child_process";
import { randomBytes } from "node:crypto";
import { access, mkdtemp, writeFile } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { basename, dirname, isAbsolute, join, parse } from "node:path";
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

/** 確認できたファイルのパスか、対象が確認できない理由だけを送る。 */
type Observation =
  | { kind: "file"; path: string }
  | { kind: "outside" }
  | { kind: "unavailable" };

/** 旧来の試験用計測と、アプリの登録済み案件を使う計測の区別。 */
type RecordingOptions =
  | { kind: "prototype"; fixtures: Fixtures }
  | { kind: "catalog"; database: string };

/** 起動元に応じて記憶済みの実行ファイルを使い、自動接続の待機だけを取り消せるようにする。 */
interface RecordingStart {
  readonly useRememberedExecutable?: boolean;
  readonly startupSignal?: AbortSignal;
}

/** サイドバーに表示する、このウィンドウのプロジェクト計測の接続状態。 */
type CatalogState = "stopped" | "connecting" | "connected" | "stopping";

/** 計測側から届く対象照会、本体未起動、確定済み終了の通知。 */
type RecorderMessage = { kind: "sample"; sequence: number }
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

/** 計測プロセスと起動処理の状態から、サイドバーの案内と操作を切り替える。 */
function refreshCatalogView(): void {
  const session = activeSession?.options.kind === "catalog" ? activeSession : undefined;
  const connecting = starting === "catalog" || automaticStart?.signal.aborted === false;
  const state = session?.catalogState ?? (connecting ? "connecting" : "stopped");
  void vscode.commands.executeCommand("setContext", "timeinlay.catalogState", state);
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
  if (
    request.kind !== "sample" ||
    !("sequence" in request) ||
    typeof request.sequence !== "number" ||
    !Number.isSafeInteger(request.sequence) ||
    request.sequence < 1 ||
    Object.keys(request).length !== 2
  ) {
    return undefined;
  }
  return { kind: "sample", sequence: request.sequence };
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

/** 同じ拡張ウィンドウで再接続しても変わらない照合値を作る。外部データは含めない。 */
function windowKey(): string {
  catalogWindowKey ??= randomBytes(16).toString("hex");
  return catalogWindowKey;
}

/** 停止操作を持つステータス項目を、そのウィンドウの照合に使う。 */
function createWindowMarker(key: string): vscode.StatusBarItem {
  const item = vscode.window.createStatusBarItem(`catalog-window.${key}`, vscode.StatusBarAlignment.Left);
  item.name = "TimeInlay のプロジェクト計測";
  item.text = "$(clock) TimeInlay";
  item.tooltip = "TimeInlay のプロジェクト計測を終了する";
  item.command = "timeinlay.stopCatalogRecording";
  return item;
}

/** 計測プロセス1つを管理し、観測の通知と終了を順に行う。 */
class RecordingSession {
  readonly spawned: Promise<boolean>;
  private readonly child: ChildProcessByStdio<Writable, Readable, null>
    | ChildProcessByStdio<Writable, null, null>;
  private readonly exited: Promise<boolean>;
  private readonly windowMarker?: vscode.StatusBarItem;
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
      const key = windowKey();
      this.windowMarker = createWindowMarker(key);
      args.push(key);
    }
    if (automatic) {
      args.push("--wait-for-desktop");
    }
    try {
      this.child = pullMode
        ? spawn(executable, args, {
          stdio: ["pipe", "pipe", "ignore"],
          windowsHide: true,
        })
        : spawn(executable, args, {
          stdio: ["pipe", "ignore", "ignore"],
          windowsHide: true,
        });
    } catch (error) {
      this.windowMarker?.dispose();
      throw error;
    }
    this.spawned = new Promise<boolean>((resolve) => {
      this.child.once("spawn", () => resolve(true));
      this.child.on("error", () => {
        this.failed = true;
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
        this.windowMarker?.dispose();
        if (activeSession === this) {
          activeSession = undefined;
          refreshCatalogView();
        }
        if (this.applicationShutdown && code === 0 && !this.failed) {
          void vscode.window.showInformationMessage("TimeInlayの終了に伴い、プロジェクトの計測を終了しました。");
        } else if ((!this.stopping || this.applicationShutdown)
          && !(this.desktopUnavailable && code === 0 && !this.failed)) {
          const label = recordingLabels[this.options.kind];
          const message = this.backpressure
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

  /** 表示対象やフォーカスが変わった時だけ、対象情報を含まない通知を送る。 */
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
      previousGroup = group;
      previousTab = tab;
      previousEditor = editor;
      previousFocus = focused;
      this.send({ kind: "editor_changed" });
    };

    this.listeners = [
      vscode.window.onDidChangeActiveTextEditor(notifyChange),
      vscode.window.onDidChangeWindowState(notifyChange),
      vscode.window.tabGroups.onDidChangeTabs(notifyChange),
      vscode.window.tabGroups.onDidChangeTabGroups(notifyChange),
    ];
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
      if (message.kind === "desktop_unavailable") {
        if (!this.automatic || this.sampled) {
          this.failConnection();
          return;
        }
        this.desktopUnavailable = true;
        this.stopObserving();
      } else {
        if (!this.sampled) {
          this.windowMarker?.show();
          this.sampled = true;
          if (this.options.kind === "catalog") {
            refreshCatalogView();
          }
        }
        this.publish(message.sequence);
      }
      offset = newline + 1;
    }
  }

  /** 現在の観測を改行区切りのJSONで送る。確認要求への応答には連番を返す。 */
  private publish(sequence?: number): void {
    const observation = this.observation();
    this.send(sequence === undefined ? observation : { ...observation, sequence });
  }

  /** 観測または切り替えを同じパイプに順に送り、送信できない場合は接続を止める。 */
  private send(message: Observation | (Observation & { sequence: number }) | { kind: "editor_changed" }): void {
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
  if (vscode.env.uiKind !== vscode.UIKind.Desktop || vscode.env.remoteName !== undefined) {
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
    const options: RecordingOptions = database === undefined
      ? { kind: "prototype", fixtures: await createFixtures() }
      : { kind: "catalog", database };
    if (deactivating) {
      return false;
    }
    const session = new RecordingSession(executable, options, automatic);
    activeSession = session;
    if (await session.spawned && activeSession === session && !deactivating) {
      session.observe();
      if (!automatic) {
        const message = kind === "prototype"
          ? "試作実行ファイルを起動しました。「試験ファイルを開く」で試験を進めてください。"
          : "プロジェクトの計測プロセスを起動しました。「プロジェクトの計測を終了」で停止できます。";
        void vscode.window.showInformationMessage(message);
        if (kind === "catalog" && !remembered) {
          await Promise.resolve(context.globalState.update(catalogExecutableKey, executable)).catch(() => {
            void vscode.window.showWarningMessage("自動起動に使う実行ファイルを記憶できませんでした。");
          });
        }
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
      void vscode.window.showWarningMessage("TimeInlay本体の起動を確認できませんでした。本体を起動してからプロジェクト計測を開始してください。");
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

/** 利用者が選択した端末内の実行ファイルだけを計測に渡す。 */
async function selectExecutable(kind: RecordingOptions["kind"]): Promise<string | undefined> {
  const executableLabel = kind === "prototype" ? "試作実行ファイル" : "計測実行ファイル";
  const files = await vscode.window.showOpenDialog({
    title: `TimeInlay の${executableLabel}を選択`,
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
      : "プロジェクトの計測を終了しました。";
    void vscode.window.showInformationMessage(message);
  } else {
    void vscode.window.showErrorMessage(`${label}を正常に終了できませんでした。`);
  }
}

/** 試験とプロジェクト計測のコマンドを登録し、サイドバーの状態を表示する。 */
export function activate(context: vscode.ExtensionContext): void {
  deactivating = false;
  context.subscriptions.push(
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
  if (vscode.workspace.getConfiguration("timeinlay").get("autoStart", false)) {
    void startCatalogAtStartup(context);
  }
}

/** 拡張を停止する際は、新しいプロセスを開かず実行中の計測を終了する。 */
export async function deactivate(): Promise<void> {
  deactivating = true;
  automaticStart?.abort();
  await activeSession?.stop();
}

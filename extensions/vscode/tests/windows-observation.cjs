/** Windows・macOS向けの接続と対象通知を、VS Codeのイベントと子プロセスの標準入出力で検証する。 */
const assert = require("node:assert/strict");
const { EventEmitter } = require("node:events");
const { constants, readFileSync } = require("node:fs");
const { createRequire } = require("node:module");
const { dirname, join, resolve, posix, win32 } = require("node:path");
const { PassThrough, Writable } = require("node:stream");
const { test } = require("node:test");
const { compileFunction } = require("node:vm");

/** ファイルのURIを、試験で必要なプロパティだけで表す。 */
function fileUri(path) {
  return { scheme: "file", authority: "", fsPath: path, toString: () => `file://${path}` };
}

/** VS Codeが通常のテキストファイルに割り当てるタブ入力を模す。 */
class TabInputText {
  /** エディターと照合するURIを保持する。 */
  constructor(uri) {
    this.uri = uri;
  }
}

/** ファイルとは扱いが異なるターミナルのタブ入力を模す。 */
class TabInputTerminal {}

/** 実行時のVS CodeとIPCだけを差し替えて、コンパイル済み拡張を読み込む。 */
function loadExtension(replacements, extensionProcess = process) {
  const filename = join(__dirname, "..", "out", "extension.js");
  const requireFromExtension = createRequire(filename);
  const extension = { exports: {} };
  const run = compileFunction(readFileSync(filename, "utf8"),
    ["exports", "require", "module", "__filename", "__dirname", "process"], { filename });
  const vscode = replacements.vscode;
  vscode.window.registerTreeDataProvider ??= () => ({ dispose() {} });
  vscode.window.createStatusBarItem ??= () => ({ show() {}, dispose() {} });
  vscode.workspace ??= { getConfiguration: () => ({ get: () => false }) };
  vscode.workspace.onDidChangeConfiguration ??= () => ({ dispose() {} });
  vscode.workspace.onDidChangeWorkspaceFolders ??= () => ({ dispose() {} });
  const modules = {
    ...replacements,
    vscode: {
      StatusBarAlignment: { Left: 1 },
      ...vscode,
      commands: { executeCommand: async () => undefined, ...vscode.commands },
    },
  };
  run(extension.exports, (name) => modules[name] ?? requireFromExtension(name),
    extension, filename, dirname(filename), extensionProcess);
  return extension.exports;
}

test("サイドバーで接続を終了してから保存済みの実行ファイルで再開できる", async () => {
  const executable = "C:\\TimeInlay\\timeinlay-prototype.exe";
  const commands = new Map();
  const globalState = new Map();
  const children = [];
  const settings = [];
  const marker = { show() {}, dispose() {} };
  const statusPaths = [];
  let completeRead;
  let state;
  let selections = 0;
  let missingExecutable = false;
  const extension = loadExtension({
    vscode: {
      commands: {
        registerCommand(id, handler) {
          commands.set(id, handler);
          return { dispose: () => commands.delete(id) };
        },
        async executeCommand(command, key, value) {
          assert.equal(command, "setContext");
          if (key === "timeinlay.catalogHint") return;
          assert.equal(key, "timeinlay.catalogState");
          state = value;
        },
      },
      env: { uiKind: 1 },
      UIKind: { Desktop: 1 },
      ConfigurationTarget: { Global: 1 },
      workspace: {
        getConfiguration: (section) => ({
          get: () => false,
          update: async (...args) => settings.push([section, ...args]),
        }),
      },
      Uri: { file: fileUri },
      StatusBarAlignment: { Left: 1 },
      window: {
        state: { focused: false },
        tabGroups: {
          activeTabGroup: {},
          onDidChangeTabs: () => ({ dispose() {} }),
          onDidChangeTabGroups: () => ({ dispose() {} }),
        },
        onDidChangeActiveTextEditor: () => ({ dispose() {} }),
        onDidChangeWindowState: () => ({ dispose() {} }),
        createStatusBarItem: () => marker,
        async showOpenDialog(options) {
          assert.equal(options.defaultUri.fsPath, "C:\\Local\\TimeInlay\\timeinlay-prototype.exe");
          selections += 1;
          return [fileUri(executable)];
        },
        showInformationMessage: async () => undefined,
        showErrorMessage: (message) => assert.fail(message),
      },
    },
    "node:path": win32,
    "node:fs/promises": {
      lstat: async () => ({ isFile: () => true, size: 7 }),
      /** 別ウィンドウや無効な状態を表示せず、切断前の遅延通知も破棄するかを確認する。 */
      async open(path, mode) {
        statusPaths.push([path, mode]);
        return {
          async read(buffer) {
            const status = await new Promise((resolve) => { completeRead = resolve; });
            return { buffer, bytesRead: buffer.write(status) };
          },
          async close() {},
        };
      },
      async stat(path) {
        assert.equal(path, "C:\\Local\\TimeInlay\\timeinlay-prototype.exe");
        return { isFile: () => true };
      },
      async access(path) {
        assert.equal(path, executable);
        if (missingExecutable) {
          throw new Error("試験用の実行ファイルが見つかりません。");
        }
      },
    },
    "node:child_process": {
      spawn(path, args) {
        assert.equal(path, executable);
        assert.equal(args[0], "record-catalog-windows");
        assert.equal(args.includes("--wait-for-desktop"), false);
        const child = new EventEmitter();
        child.key = args[3];
        child.stdout = new PassThrough();
        child.stdin = new Writable({
          write(_chunk, _encoding, done) { done(); },
          final(done) {
            done();
            queueMicrotask(() => child.emit("close", 0));
          },
        });
        children.push(child);
        queueMicrotask(() => child.emit("spawn"));
        return child;
      },
    },
  }, { platform: "win32", ppid: 456, env: { LOCALAPPDATA: "C:\\Local" } });
  extension.activate({
    subscriptions: [],
    globalState: { get: (key) => globalState.get(key), update: async (key, value) => globalState.set(key, value) },
  });
  const start = commands.get("timeinlay.startCatalogFromView");
  const stop = commands.get("timeinlay.stopCatalogRecording");
  assert.equal(state, "stopped");
  assert.equal(marker.text, "$(clock) TimeInlay 未接続");
  assert.equal(marker.command, "timeinlay.recording.focus");
  for (let attempt = 0; attempt < 3; attempt += 1) {
    missingExecutable = attempt === 2;
    await start();
    assert.equal(state, "connecting");
    assert.equal(selections, missingExecutable ? 2 : 1);
    children.at(-1).stdout.write('{"kind":"sample","sequence":1}\n');
    assert.equal(state, "connected");
    assert.equal(marker.text, "$(clock) TimeInlay 接続済み");
    assert.equal(marker.command, "timeinlay.recording.focus");
    await new Promise(setImmediate);
    const key = children.at(-1).key;
    assert.deepEqual(statusPaths.at(-1), [
      `C:\\Local\\com.timeinlay.report\\timeinlay.sqlite3.recording.vscode-window-${key}.status`, "r",
    ]);
    if (attempt === 0) {
      completeRead("outside");
      await new Promise(setImmediate);
      assert.equal(marker.text, "$(clock) TimeInlay 対象外");
      await commands.get("timeinlay.enableAutoStart")();
      await commands.get("timeinlay.disableAutoStart")();
      assert.deepEqual(settings, [["timeinlay", "autoStart", true, 1], ["timeinlay", "autoStart", false, 1]]);
      assert.equal(state, "connected");
    } else if (attempt === 1) {
      completeRead("outside\n");
      await new Promise(setImmediate);
      assert.equal(marker.text, "$(clock) TimeInlay 接続済み");
    }
    const stopped = stop();
    assert.equal(state, "stopping");
    await stopped;
    if (attempt === 2) {
      completeRead("idle");
      await new Promise(setImmediate);
    }
    assert.equal(state, "stopped");
    assert.equal(marker.text, "$(clock) TimeInlay 未接続");
  }
  await extension.deactivate();
});

test("Windowsで対象・フォーカスの変化を即時に通知し、現在の対象だけを照会に返す", {
  skip: process.platform !== "win32",
}, async () => {
  const commands = new Map();
  const events = new EventEmitter();
  const subscriptions = [];
  const sent = [];
  const child = new EventEmitter();
  const fixtureFolder = resolve("target", "fixture-windows-observation");
  const executable = fileUri(resolve("target", "debug", "timeinlay-prototype.exe"));

  child.stdout = new PassThrough();
  child.stdin = new Writable({
    /** Rustの行単位の受信と同様に、改行終端の通知を読む。 */
    write(chunk, _encoding, done) {
      const lines = chunk.toString("utf8").split("\n");
      assert.equal(lines.pop(), "");
      sent.push(...lines.map((line) => JSON.parse(line)));
      done();
    },
    /** 終了通知を消費してから子プロセスの終了を通知する。 */
    final(done) {
      done();
      queueMicrotask(() => child.emit("close", 0));
    },
  });
  child.kill = () => child.emit("close", 1);

  /** 同じ方法で解除できるVS Codeのイベントを登録する。 */
  function on(event) {
    return (listener) => {
      events.on(event, listener);
      return { dispose: () => events.off(event, listener) };
    };
  }

  const group = { activeTab: undefined, tabs: [], isActive: true, viewColumn: 1 };
  let selectedFixture = 0;
  const window = {
    state: { focused: true, active: true },
    activeTextEditor: undefined,
    onDidChangeActiveTextEditor: on("editor"),
    onDidChangeWindowState: on("focus"),
    tabGroups: {
      activeTabGroup: group,
      all: [group],
      onDidChangeTabs: on("tabs"),
      onDidChangeTabGroups: on("groups"),
    },
    showOpenDialog: async () => [executable],
    showQuickPick: async (fixtures) => fixtures[selectedFixture],
    showTextDocument: async (uri) => {
      const oldTab = group.activeTab;
      let tab = group.tabs.find((candidate) => candidate.input.uri.fsPath === uri.fsPath);
      const opened = [];
      if (!tab) {
        tab = {
          input: new TabInputText(uri), group, label: "試験ファイル", isActive: false,
          isDirty: false, isPreview: false, isPinned: false,
        };
        group.tabs.push(tab);
        opened.push(tab);
      }
      if (oldTab) {
        oldTab.isActive = false;
      }
      tab.isActive = true;
      group.activeTab = tab;
      window.activeTextEditor = { document: { uri } };
      events.emit("editor", window.activeTextEditor);
      events.emit("tabs", { changed: oldTab ? [oldTab] : [], opened, closed: [] });
      return window.activeTextEditor;
    },
    showInformationMessage: async () => undefined,
    showErrorMessage: (message) => assert.fail(message),
  };

  const extension = loadExtension({
    vscode: {
      commands: {
        registerCommand(id, handler) {
          commands.set(id, handler);
          return { dispose: () => commands.delete(id) };
        },
      },
      env: { uiKind: 1, remoteName: undefined },
      UIKind: { Desktop: 1 },
      Uri: { file: fileUri },
      TabInputText,
      TabInputTerminal,
      window,
    },
    "node:fs/promises": {
      mkdtemp: async () => fixtureFolder,
      writeFile: async () => undefined,
    },
    "node:child_process": {
      /** 試作CLIの起動引数を確認し、試験用の標準入出力を渡す。 */
      spawn(command, args, options) {
        assert.equal(command, executable.fsPath);
        assert.equal(options.env, undefined);
        assert.deepEqual(args, ["record-windows", join(fixtureFolder, "timeinlay.sqlite3"),
          join(fixtureFolder, "A.txt"), join(fixtureFolder, "B.txt"), String(process.ppid)]);
        queueMicrotask(() => child.emit("spawn"));
        return child;
      },
    },
  });

  /** 拡張の通常のファイル選択コマンドを通して対象を切り替える。 */
  async function openFixture(index) {
    selectedFixture = index;
    await commands.get("timeinlay.openFixture")();
  }

  /** 指定したフォーカス状態を通知し、同じ値の通知も再生できるようにする。 */
  function focus(focused) {
    window.state = { focused, active: focused };
    events.emit("focus", window.state);
  }

  /** 直前までの通知だけを取り出し、次の操作と区別する。 */
  function takeMessages() {
    return sent.splice(0);
  }

  const changed = { kind: "editor_changed" };
  const remembered = new Map();
  extension.activate({ subscriptions, globalState: { update: async (...entry) => remembered.set(...entry) } });
  try {
    await commands.get("timeinlay.startPrototype")();
    assert.deepEqual(takeMessages(), []);

    await openFixture(0);
    assert.deepEqual(takeMessages(), [changed]);

    child.stdout.write('{"kind":"sample",');
    assert.deepEqual(takeMessages(), []);
    child.stdout.write('"sequence":1}\n');
    assert.deepEqual(takeMessages(), [{ kind: "file", path: join(fixtureFolder, "A.txt"), sequence: 1 }]);

    group.activeTab.isDirty = true;
    group.activeTab.label = "変更を表示";
    events.emit("tabs", { changed: [group.activeTab], opened: [], closed: [] });
    focus(true);
    assert.deepEqual(takeMessages(), []);

    const registeredTab = group.activeTab;
    await openFixture(2);
    await openFixture(0);
    assert.equal(group.activeTab, registeredTab);
    assert.deepEqual(takeMessages(), [changed, changed]);

    const terminalTab = { ...registeredTab, input: new TabInputTerminal() };
    group.activeTab = terminalTab;
    events.emit("tabs", { changed: [registeredTab], opened: [terminalTab], closed: [] });
    child.stdout.write('{"kind":"sample","sequence":2}\n');
    group.activeTab = registeredTab;
    events.emit("tabs", { changed: [registeredTab], opened: [], closed: [terminalTab] });
    assert.deepEqual(takeMessages(), [changed, { kind: "outside", sequence: 2 }, changed]);

    await openFixture(2);
    child.stdout.write('{"kind":"sample","sequence":3}\n');
    assert.deepEqual(takeMessages(), [changed, { kind: "outside", sequence: 3 }]);

    focus(false);
    focus(false);
    child.stdout.write('{"kind":"sample","sequence":4}\n');
    focus(true);
    assert.deepEqual(takeMessages(), [changed, { kind: "unavailable", sequence: 4 }, changed]);

    await commands.get("timeinlay.stopPrototype")();
    assert.deepEqual(takeMessages(), [{ kind: "stop" }]);
    focus(false);
    events.emit("editor", undefined);
    events.emit("tabs", { changed: [], opened: [], closed: [group.activeTab] });
    child.stdout.write('{"kind":"sample","sequence":5}\n');
    assert.deepEqual(takeMessages(), []);
    assert.deepEqual(events.eventNames(), []);
  } finally {
    await extension.deactivate();
    for (const subscription of subscriptions) {
      subscription.dispose();
    }
  }
});

test("案件の計測は確認した対象を渡し、アプリ側からの確定済み終了を受け付ける", async () => {
  const commands = new Map();
  const events = new EventEmitter();
  const sent = [];
  const notices = [];
  const subscriptions = [];
  const statusItems = [];
  const fakeProcess = { platform: "win32", ppid: 456, env: { LOCALAPPDATA: "C:\\TimeInlay Trial\\Local" } };
  const remembered = new Map();
  const database = win32.join(fakeProcess.env.LOCALAPPDATA, "com.timeinlay.report", "timeinlay.sqlite3");
  const executable = fileUri("C:\\TimeInlay Trial\\timeinlay-prototype.exe");
  const local = fileUri("C:\\TimeInlay Trial\\案件\\記録.ts");
  const matchedEditor = { document: { uri: local, getText: () => assert.fail("文書本文を取得しました。") } };
  const group = { activeTab: { input: new TabInputText(local) } };
  Object.defineProperty(group.activeTab, "label", { get: () => assert.fail("タブのラベルを取得しました。") });
  const child = new EventEmitter();
  child.stdout = new PassThrough();
  child.stdin = new Writable({
    /** サンプル応答と停止要求を照合する。 */
    write(chunk, _encoding, done) {
      sent.push(JSON.parse(chunk.toString("utf8")));
      done();
    },
    /** 停止要求の処理後に、ネイティブプロセスの終了を返す。 */
    final(done) {
      done();
      queueMicrotask(() => child.emit("close", 0));
    },
  });
  child.kill = () => child.emit("close", 1);

  /** 購読の設定と解除を、試験用イベントに対応させる。 */
  function on(event) {
    return (listener) => {
      events.on(event, listener);
      return { dispose: () => events.off(event, listener) };
    };
  }

  let finishPicker;
  let pickerCount = 0;
  const window = {
    state: { focused: true },
    activeTextEditor: matchedEditor,
    onDidChangeActiveTextEditor: on("editor"),
    onDidChangeWindowState: on("focus"),
    tabGroups: { activeTabGroup: group, onDidChangeTabs: on("tabs"), onDidChangeTabGroups: on("groups") },
    createStatusBarItem(id, alignment) {
      assert.equal(alignment, 1);
      assert.match(id, /^catalog-window\.[a-f0-9]{32}$/);
      const item = {
        id,
        shown: false,
        disposed: false,
        show() { this.shown = true; },
        dispose() { this.disposed = true; },
      };
      statusItems.push(item);
      return item;
    },
    showOpenDialog: () => {
      pickerCount += 1;
      return new Promise((done) => { finishPicker = done; });
    },
    showQuickPick: () => assert.fail("案件の計測で試験ファイルを表示しました。"),
    showInformationMessage: (message) => { notices.push(message); },
    showErrorMessage: (message) => assert.fail(message),
  };
  const extension = loadExtension({
    vscode: {
      commands: {
        registerCommand(id, handler) {
          commands.set(id, handler);
          return { dispose: () => commands.delete(id) };
        },
      },
      env: { uiKind: 1, remoteName: undefined },
      UIKind: { Desktop: 1 },
      StatusBarAlignment: { Left: 1 },
      TabInputText,
      TabInputTerminal,
      window,
    },
    "node:path": win32,
    "node:fs/promises": {
      mkdtemp: () => assert.fail("案件の計測で試験用ディレクトリを作りました。"),
      writeFile: () => assert.fail("案件の計測で試験ファイルを書きました。"),
    },
    "node:child_process": {
      /** 実在のDBには接続せず、プロセスに渡す引数と標準入出力を検査する。 */
      spawn(command, args, options) {
        assert.equal(command, executable.fsPath);
        assert.equal(statusItems.length, 1);
        const [item] = statusItems;
        assert.deepEqual(args, ["record-catalog-windows", database, "456", item.id.split(".")[1]]);
        assert.equal(item.command, "timeinlay.recording.focus");
        assert.equal(item.text, "$(clock) TimeInlay 接続中");
        assert.deepEqual(options, {
          stdio: ["pipe", "pipe", "ignore"], windowsHide: true,
          env: { ...fakeProcess.env, TIMEINLAY_VSCODE_CODEX: "1", TIMEINLAY_VSCODE_CODEX_STATUS: "1" },
        });
        assert.equal(fakeProcess.env.TIMEINLAY_VSCODE_CODEX, undefined);
        assert.equal(fakeProcess.env.TIMEINLAY_VSCODE_CODEX_STATUS, undefined);
        queueMicrotask(() => child.emit("spawn"));
        return child;
      },
    },
  }, fakeProcess);

  /** 対象の現在状態をネイティブの確認要求と同じ形式で照会する。 */
  function sample(sequence) {
    child.stdout.write(JSON.stringify({ kind: "sample", sequence }) + "\n");
  }

  extension.activate({ subscriptions, globalState: { update: async (...entry) => remembered.set(...entry) } });
  try {
    const starting = commands.get("timeinlay.startCatalogRecording")();
    await commands.get("timeinlay.startPrototype")();
    assert.equal(pickerCount, 1);
    finishPicker([executable]);
    await starting;
    assert.equal(statusItems[0].shown, true);
    assert.equal(remembered.size, 0);
    await commands.get("timeinlay.openFixture")();
    await commands.get("timeinlay.stopPrototype")();
    assert.deepEqual(sent, []);

    sample(1);
    assert.equal(statusItems[0].shown, true);
    assert.deepEqual([...remembered.values()], [executable.fsPath]);
    window.activeTextEditor = { document: { uri: fileUri("C:\\TimeInlay Trial\\背面.ts") } };
    sample(2);
    const remote = { ...local, authority: "example" };
    window.activeTextEditor = { document: { uri: remote } };
    group.activeTab = { input: new TabInputText(remote) };
    sample(3);
    const unqualified = fileUri("\\相対ルート.ts");
    window.activeTextEditor = { document: { uri: unqualified } };
    group.activeTab = { input: new TabInputText(unqualified) };
    sample(4);
    group.activeTab = { input: new TabInputTerminal() };
    sample(5);
    window.state.focused = false;
    events.emit("focus", window.state);
    sample(6);

    const outputClosed = new Promise((done) => child.stdout.once("close", done));
    child.stdout.write('{"kind":"app_');
    child.stdout.end('shutdown"}\n');
    await outputClosed;
    child.emit("close", 0);
    assert.equal(statusItems[0].disposed, false);
    assert.equal(statusItems[0].text, "$(clock) TimeInlay 未接続");
    assert.deepEqual(sent, [
      { kind: "file", path: local.fsPath, sequence: 1 },
      { kind: "unavailable", sequence: 2 },
      { kind: "unavailable", sequence: 3 },
      { kind: "unavailable", sequence: 4 },
      { kind: "outside", sequence: 5 },
      { kind: "editor_changed" },
      { kind: "unavailable", sequence: 6 },
    ]);
    assert.deepEqual(events.eventNames(), []);
    assert.ok(notices.every((notice) => !notice.includes("TimeInlay Trial")));
    assert.equal(notices.at(-1), "TimeInlayの終了に伴い、プロジェクトの計測を終了しました。");
    await commands.get("timeinlay.stopCatalogRecording")();
    assert.equal(notices.at(-1), "起動中のプロジェクトの計測はありません。");
  } finally {
    await extension.deactivate();
    for (const subscription of subscriptions) {
      subscription.dispose();
    }
  }
});

/** 実際のユーザー設定やフォルダーに触れず、Codexの照会元とVS Codeの状態を切り替える。 */
async function openCodexTest(t, platform = "win32", prototype = false) {
  const commands = new Map();
  const events = new EventEmitter();
  const sent = [];
  const errors = [];
  const marker = { show() {}, dispose() {} };
  const hints = [];
  const health = { name: "" };
  const settingsCalls = [];
  const env = { uiKind: 1 };
  const extensions = { codex: { isActive: true },
    /** Codexの有効状態だけを照会し、拡張を強制的に起動しない。 */
    getExtension(id) {
      assert.equal(id, "openai.chatgpt");
      return this.codex;
    },
  };
  const folder = { uri: fileUri(platform === "darwin" ? "/開発/試験 プロジェクト" : "c:\\開発\\試験プロジェクト") };
  const child = new EventEmitter();
  child.stdout = new PassThrough();
  child.stdin = new Writable({
    /** 子プロセスへ渡したデータだけを保管する。 */
    write(chunk, _encoding, done) { sent.push(JSON.parse(chunk.toString("utf8"))); done(); },
    /** 期待どおりに終了要求を受信したときだけ正常終了する。 */
    final(done) { done(); queueMicrotask(() => child.emit("close", 0)); },
  });
  child.kill = () => child.emit("close", 1);

  /** 登録した通知を発生させ、終了後の購読解除も検証できるようにする。 */
  function watch(name) {
    return (listener) => {
      events.on(name, listener);
      return { dispose: () => events.off(name, listener) };
    };
  }

  const workspace = {
    workspaceFolders: [folder],
    trackCodex: false,
    onDidChangeWorkspaceFolders: watch("folders"),
    onDidChangeConfiguration: watch("configuration"),
    /** パネルで変更した端末設定を次の照会から反映する。 */
    getConfiguration(section) {
      assert.equal(section, "timeinlay");
      return {
        get: (key, fallback) => key === "trackCodex" ? workspace.trackCodex : fallback,
        update: async (key, value, target) => {
          assert.equal(key, "trackCodex");
          assert.equal(target, 1);
          workspace.trackCodex = value;
          events.emit("configuration", { affectsConfiguration: (name) => name === "timeinlay.trackCodex" });
        },
      };
    },
  };
  const window = {
    state: { focused: true },
    createStatusBarItem: () => marker,
    activeTextEditor: { get document() { assert.fail("背面の文書を参照しました。"); } },
    tabGroups: { activeTabGroup: {}, onDidChangeTabs: watch("tabs"), onDidChangeTabGroups: watch("groups") },
    onDidChangeActiveTextEditor: watch("editor"),
    onDidChangeWindowState: watch("focus"),
    showOpenDialog: async () => [fileUri(platform === "win32" ? "C:\\Trial\\test.exe" : "/tmp/timeinlay-prototype")],
    showInformationMessage: async () => undefined,
    showErrorMessage: (message) => errors.push(message),
  };
  const extension = loadExtension({
    vscode: {
      commands: {
        /** 接続パネルのボタンから実行するコマンドを登録する。 */
        registerCommand(id, handler) {
          commands.set(id, handler);
          return { dispose: () => commands.delete(id) };
        },
        /** 時計パネルの表示状態を記録し、対象変更の通知とは区別する。 */
        async executeCommand(command, key, value) {
          assert.equal(command, "setContext");
          if (key === "timeinlay.catalogHint") hints.push(value);
        },
      },
      env, workspace, window, extensions, TabInputText, TabInputTerminal,
      UIKind: { Desktop: 1 }, ConfigurationTarget: { Global: 1 }, Uri: { file: fileUri },
    },
    "node:path": platform === "win32" ? win32 : posix,
    "node:os": { homedir: () => "/tmp/home", tmpdir: () => "C:\\Trial" },
    "node:fs/promises": {
      stat: async (path) => ({ isFile: () => platform === "win32" || path === "/tmp/timeinlay-prototype" }),
      access: async (path) => assert.equal(path, "/tmp/timeinlay-prototype"),
      lstat: async () => ({ isFile: () => !!health.name, size: health.name.length }),
      open: async () => ({
        read: async (buffer) => ({ buffer, bytesRead: buffer.write(health.name) }), close: async () => undefined,
      }),
      mkdtemp: async () => "C:\\Trial\\fixture", writeFile: async () => undefined,
    },
    "node:child_process": {
      /** システム設定を開かずに、利用者が押したリンクの呼び出しを確認する。 */
      execFile(file, args, callback) {
        settingsCalls.push({ file, args, callback });
      },
      /** 両OSともプロジェクト計測だけがCodexの照会と状態通知を受け入れる。 */
      spawn(_command, _args, options) {
        const flag = prototype ? undefined : "1";
        assert.equal(options.env?.TIMEINLAY_VSCODE_CODEX_STATUS, flag);
        assert.equal(options.env?.TIMEINLAY_VSCODE_CODEX, flag);
        queueMicrotask(() => child.emit("spawn"));
        return child;
      },
    },
  }, { platform, ppid: 456, env: { LOCALAPPDATA: "C:\\Trial" } });
  const subscriptions = [];
  extension.activate({ subscriptions, globalState: { update: async () => undefined } });
  t.after(async () => {
    await extension.deactivate();
    for (const subscription of subscriptions) subscription.dispose();
    assert.deepEqual(events.eventNames(), []);
  });
  await commands.get(prototype ? "timeinlay.startPrototype" : "timeinlay.startCatalogRecording")();
  return { child, sent, commands, env, window, workspace, extensions, folder, events, errors, marker, hints, health, settingsCalls };
}

/** 同じ照会・状態通知の手順を、各OSのパスと子プロセスで検証する。 */
function testCodexOnDesktop(name, run) {
  for (const platform of ["win32", "darwin"]) {
    test(name + " (" + platform + ")", async (t) => run(await openCodexTest(t, platform), platform));
  }
}

test("時計パネルでMac・WindowsともにCodexの計測を端末ごとに選択でき、初期設定はオフ", () => {
  const { viewsWelcome, configuration } = require("../package.json").contributes;
  const setting = configuration.properties["timeinlay.trackCodex"];
  assert.equal(setting.default, false);
  assert.equal(setting.scope, "machine");
  for (const [command, condition] of [["enableCodex", "!"], ["disableCodex", ""]]) {
    const guide = viewsWelcome.find((item) => item.contents.includes("(command:timeinlay." + command + ")"));
    assert.equal(guide.view, "timeinlay.recording");
    assert.equal(guide.when, "(isWindows || isMac) && " + condition + "config.timeinlay.trackCodex");
  }
});

testCodexOnDesktop("Codexの計測・生成待ち・操作待ち・確認待ちをネイティブの通知で表示する", (session) => {
  const { child, sent, workspace, events, marker, hints, errors } = session;
  workspace.trackCodex = true;
  const manifest = JSON.parse(readFileSync(join(__dirname, "..", "package.json"), "utf8"));
  child.stdout.write('{"kind":"codex_status","state":"recording"}\n');
  assert.equal(hints.at(-1), "connecting");
  child.stdout.write('{"kind":"codex_workspace","sequence":1}\n{"kind":"codex_status","state":"re');
  assert.equal(hints.at(-1), "connected");
  child.stdout.write('ady"}\n');
  assert.equal(hints.at(-1), "ready");
  for (const [state, label] of [
    ["ready", "Codex 操作待ち"], ["recording", "Codex 計測中"],
    ["generating", "生成待ちを計測中"], ["unconfirmed", "Codex 確認待ち"],
  ]) {
    const line = JSON.stringify({ kind: "codex_status", state }) + "\n";
    child.stdout.write(line);
    assert.equal(hints.at(-1), state);
    assert.equal(marker.text, "$(clock) TimeInlay " + label);
    assert.ok(manifest.contributes.viewsWelcome.some(
      (item) => item.when === "timeinlay.catalogHint == " + state && item.contents.includes(label),
    ));
    const count = hints.length;
    child.stdout.write(line);
    events.emit("editor");
    events.emit("tabs");
    assert.equal(hints.length, count);
  }
  child.stdout.write('{"kind":"codex_status","state":"inactive"}\n');
  assert.equal(marker.text, "$(clock) TimeInlay 接続済み");
  assert.deepEqual(sent, [{ kind: "workspace", path: workspace.workspaceFolders[0].uri.fsPath, sequence: 1 }]);
  assert.deepEqual(errors, []);
});

testCodexOnDesktop("前面で確認済みのCodexに限り、背面のファイル切替で生成を中断しない", async (session) => {
  const { child, sent, workspace, window, events, marker, hints, commands } = session;
  workspace.trackCodex = true;
  const status = '{"kind":"codex_status","state":"generating"}\n';
  const request = '{"kind":"codex_workspace","sequence":1}\n';
  child.stdout.write(request + status);
  sent.length = 0;
  window.activeTextEditor = undefined;
  events.emit("editor");
  window.tabGroups.activeTabGroup.activeTab = {};
  events.emit("tabs");
  window.tabGroups.activeTabGroup = {};
  events.emit("groups");
  assert.deepEqual(sent, []);
  assert.equal(hints.at(-1), "generating");
  window.state.focused = false;
  events.emit("focus");
  assert.deepEqual(sent.splice(0), [{ kind: "editor_changed" }]);
  assert.equal(hints.at(-1), "connected");
  child.stdout.write(status);
  assert.equal(hints.at(-1), "connected");
  window.state.focused = true;
  events.emit("focus");
  child.stdout.write(status);
  assert.deepEqual(sent.splice(0), [{ kind: "editor_changed" }]);
  assert.equal(hints.at(-1), "connected");
  child.stdout.write(request + status);
  events.emit("folders");
  child.stdout.write(status);
  assert.equal(sent.at(-1).kind, "editor_changed");
  assert.equal(hints.at(-1), "connected");
  child.stdout.write(request + status);
  await commands.get("timeinlay.disableCodex")();
  child.stdout.write(status);
  assert.equal(sent.at(-1).kind, "editor_changed");
  assert.equal(marker.text, "$(clock) TimeInlay 接続済み");
  await commands.get("timeinlay.enableCodex")();
  child.stdout.write(request + status);
  child.stdout.write('{"kind":"sample","sequence":2}\n');
  assert.equal(hints.at(-1), "connected");
  sent.length = 0;
  window.tabGroups.activeTabGroup.activeTab = {};
  events.emit("tabs");
  assert.deepEqual(sent, [{ kind: "editor_changed" }]);
  child.stdout.write(request + status);
  const stopped = commands.get("timeinlay.stopCatalogRecording")();
  assert.equal(hints.at(-1), "stopping");
  await stopped;
  assert.equal(hints.at(-1), "stopped");
});

test("Codexの状態と背面変更の除外は2.5秒で期限切れになり、遅延通知で復活しない", async (t) => {
  const { child, sent, workspace, window, events, hints } = await openCodexTest(t);
  workspace.trackCodex = true;
  const status = '{"kind":"codex_status","state":"recording"}\n';
  child.stdout.write('{"kind":"codex_workspace","sequence":1}\n' + status);
  assert.equal(hints.at(-1), "recording");
  await new Promise((done) => setTimeout(done, 2_600));
  assert.equal(hints.at(-1), "connected");
  child.stdout.write(status);
  assert.equal(hints.at(-1), "connected");
  window.tabGroups.activeTabGroup = {};
  events.emit("groups");
  assert.equal(sent.at(-1).kind, "editor_changed");
});

test("Macの権限不足は接続中の時計とパネルで案内し、操作したときだけ設定を開く", async (t) => {
  const { child, commands, window, marker, hints, health, settingsCalls, errors } = await openCodexTest(t, "darwin");
  const guide = require("../package.json").contributes.viewsWelcome.find(
    (item) => item.view === "timeinlay.recording" && item.when === "isMac && timeinlay.catalogHint == permission_denied",
  );
  const command = "timeinlay.openMacAccessibility";
  assert.ok(guide.contents.includes(`(command:${command})`));
  const open = commands.get(command);
  open();
  window.state.focused = false;
  health.name = "permission_denied";
  child.stdout.write('{"kind":"sample","sequence":1}\n');
  await new Promise(setImmediate);
  assert.equal(hints.at(-1), "permission_denied");
  assert.equal(marker.text, "$(clock) TimeInlay 権限を確認");
  for (const text of [marker.tooltip, guide.contents]) {
    assert.match(text, /接続済み/);
    assert.match(text, /アクセシビリティ/);
    assert.match(text, /Visual Studio Code.*オン/);
    assert.match(text, /登録したファイル.*操作/);
  }
  assert.equal(settingsCalls.length, 0);
  open("https://example.com/");
  assert.equal(settingsCalls.length, 1);
  const [{ file, args, callback }] = settingsCalls;
  assert.equal(file, "/usr/bin/open");
  assert.deepEqual(args, ["x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"]);
  callback(new Error("open failed"));
  assert.match(errors[0], /プライバシーとセキュリティ.*アクセシビリティ/);
  await commands.get("timeinlay.stopCatalogRecording")();
  open();
  assert.equal(settingsCalls.length, 1);
});

test("WindowsではMacのアクセシビリティ操作を登録しない", async (t) => {
  const { commands } = await openCodexTest(t, "win32");
  assert.equal(commands.has("timeinlay.openMacAccessibility"), false);
});

testCodexOnDesktop("Codexの状態通知より保存異常を優先する", async (session) => {
  const { child, workspace, marker, hints, health } = session;
  workspace.trackCodex = true;
  health.name = "storage_error";
  const message = '{"kind":"codex_workspace","sequence":1}\n{"kind":"codex_status","state":"recording"}\n';
  child.stdout.write(message);
  await new Promise(setImmediate);
  assert.equal(hints.at(-1), "storage_error");
  child.stdout.write(message);
  assert.equal(marker.text, "$(clock) TimeInlay 保存エラー");
});

test("不正なCodex状態通知や非対応の接続では表示も応答もせずに接続を閉じる", async (t) => {
  for (const [platform, prototype, fields] of [
    ["darwin", false, { state: "recording", path: "/tmp" }], ["win32", true, { state: "ready" }],
    ["win32", false, {}], ["win32", false, { state: "unknown" }], ["win32", false, { state: null }],
    ["win32", false, { state: "recording", path: "C:\\Trial" }], ["win32", false, { state: ["ready"] }],
    ["win32", false, { state: "toString" }], ["win32", false, { state: "inactive", sequence: 1 }],
  ]) {
    const { child, sent, errors, hints } = await openCodexTest(t, platform, prototype);
    child.stdout.write(JSON.stringify({ kind: "codex_status", ...fields }) + "\n");
    assert.deepEqual(sent, []);
    assert.equal(errors.length, 1);
    assert.equal(hints.at(-1), "stopped");
  }
});

testCodexOnDesktop("Codexは設定オンのときだけ単一フォルダーを返し、変更は再接続なしで失効させる", async (session, platform) => {
  const { child, sent, commands, workspace, folder, events, errors } = session;
  child.stdout.write('{"kind":"codex_workspace","sequ');
  assert.deepEqual(sent, []);
  child.stdout.write('ence":1}\n');
  assert.deepEqual(sent.splice(0), [{ kind: "outside", sequence: 1 }]);
  await commands.get("timeinlay.enableCodex")();
  events.emit("configuration", { affectsConfiguration: (name) => name === "timeinlay.autoStart" });
  child.stdout.write('{"kind":"codex_workspace","sequence":2}\n');
  const second = { uri: fileUri(platform === "darwin" ? "/tmp/別のフォルダー:案件" : "D:\\Trial\\Other") };
  workspace.workspaceFolders = [second];
  events.emit("folders");
  child.stdout.write('{"kind":"codex_workspace","sequence":3}\n');
  await commands.get("timeinlay.disableCodex")();
  child.stdout.write('{"kind":"codex_workspace","sequence":4}\n');
  assert.deepEqual(sent, [
    { kind: "editor_changed" }, { kind: "workspace", path: folder.uri.fsPath, sequence: 2 },
    { kind: "editor_changed" }, { kind: "workspace", path: second.uri.fsPath, sequence: 3 },
    { kind: "editor_changed" }, { kind: "outside", sequence: 4 },
  ]);
  assert.deepEqual(errors, []);
});

testCodexOnDesktop("Codexを確認できないときは背面エディターや別のフォルダーを代用しない", (session, platform) => {
  const { child, env, window, workspace, extensions, folder, sent, errors } = session;
  workspace.trackCodex = true;
  let sequence = 0;
  /** 応答に識別できなかった作業の情報が含まれないことを確認する。 */
  function unavailable() {
    child.stdout.write(JSON.stringify({ kind: "codex_workspace", sequence: ++sequence }) + "\n");
    assert.deepEqual(sent.splice(0), [{ kind: "unavailable", sequence }]);
  }
  window.state.focused = false;
  unavailable();
  window.state.focused = true;
  env.remoteName = "ssh-remote";
  unavailable();
  env.remoteName = undefined;
  env.uiKind = 2;
  unavailable();
  env.uiKind = 1;
  extensions.codex = undefined;
  unavailable();
  extensions.codex = { isActive: false };
  unavailable();
  extensions.codex.isActive = true;
  for (const folders of [undefined, [], [folder, { uri: fileUri("D:\\Trial") }],
    [{ uri: { ...folder.uri, scheme: "vscode-remote" } }], [{ uri: { ...folder.uri, authority: "example" } }]]) {
    workspace.workspaceFolders = folders;
    unavailable();
  }
  const invalidPaths = platform === "darwin"
    ? ["", "trial", "C:\\trial", "//host/trial", "/tmp//trial", "/tmp/../trial", "/tmp/./trial", "/tmp/trial/", "/tmp/trial\0"]
    : ["", "trial", "\\trial", "C:trial", "\\\\server\\trial", "\\\\?\\C:\\trial",
      "C:\\trial\\..\\other", "C:\\trial\0", "C:\\trial:stream"];
  for (const path of invalidPaths) {
    workspace.workspaceFolders = [{ uri: fileUri(path) }];
    unavailable();
  }
  assert.deepEqual(errors, []);
});

test("不正なCodex照会と試作への専用照会では何も送信せず接続を閉じる", async (t) => {
  for (const [platform, prototype, request] of [
    ["darwin", false, { sequence: 1, path: "/tmp" }], ["win32", true, { sequence: 1 }],
    ["win32", false, {}], ["win32", false, { sequence: "1" }], ["win32", false, { sequence: 0 }],
    ["win32", false, { sequence: 1.5 }], ["win32", false, { sequence: Number.MAX_SAFE_INTEGER + 1 }],
    ["win32", false, { sequence: 1, path: "C:\\Trial" }],
  ]) {
    const { child, workspace, sent, errors } = await openCodexTest(t, platform, prototype);
    workspace.trackCodex = true;
    child.stdout.write(JSON.stringify({ kind: "codex_workspace", ...request }) + "\n");
    assert.deepEqual(sent, []);
    assert.equal(errors.length, 1);
  }
});

const systemApp = "/Applications/TimeInlay.app";
const userApp = "/Users/timeinlay-test/Applications/TimeInlay.app";
const catalogTool = (app) => posix.join(app, "Contents", "MacOS", "timeinlay-prototype");

test("未接続の案内はMacではアプリ本体、Windowsでは実行ファイルを示す", () => {
  const { viewsWelcome } = require("../package.json").contributes;
  const guide = (os) => viewsWelcome.filter(({ view, when }) =>
    view === "timeinlay.recording" && when === `timeinlay.catalogState == stopped && ${os}`
  ).map(({ contents }) => contents).join("\n");
  assert.match(guide("isMac"), /TimeInlay\.app/);
  assert.doesNotMatch(guide("isMac"), /Contents\/MacOS|timeinlay-prototype|初回は/);
  assert.match(guide("isWindows"), /timeinlay-prototype\.exe/);
});

/** Macにインストールしたアプリと選択操作を模し、起動したツールと保存先を記録する。 */
async function macCatalogPicker(t, files, remembered) {
  const commands = new Map();
  const state = new Map();
  if (remembered) state.set("catalogExecutable", remembered);
  const picks = [];
  const dialogs = [];
  const warnings = [];
  const children = [];
  const watch = () => ({ dispose() {} });
  const window = {
    state: { focused: false },
    tabGroups: { activeTabGroup: {}, onDidChangeTabs: watch, onDidChangeTabGroups: watch },
    onDidChangeActiveTextEditor: watch,
    onDidChangeWindowState: watch,
    async showQuickPick(items) {
      picks.push(items);
      return items[window.choice];
    },
    async showOpenDialog(options) {
      dialogs.push(options);
      return window.file && [fileUri(window.file)];
    },
    showWarningMessage: (message) => warnings.push(message),
    showErrorMessage: (message) => assert.fail(message),
    showInformationMessage: async () => undefined,
  };
  const extension = loadExtension({
    vscode: {
      commands: { registerCommand: (id, handler) => commands.set(id, handler) },
      env: { uiKind: 1 }, UIKind: { Desktop: 1 }, Uri: { file: fileUri }, window,
      workspace: { getConfiguration: () => ({ get: (key) => key === "autoStart" }) },
    },
    "node:os": { homedir: () => "/Users/timeinlay-test" },
    "node:path": posix,
    "node:fs/promises": {
      async stat(path) {
        if (!files.has(path)) throw new Error("ファイルなし");
        return { isFile: () => files.get(path) !== "directory" };
      },
      async access(path, mode) {
        if (mode === constants.X_OK && files.get(path) === "denied") throw new Error("実行権限なし");
      },
    },
    "node:child_process": {
      spawn(path, args) {
        const child = new EventEmitter();
        child.stdout = new PassThrough();
        child.stdin = new PassThrough();
        child.stdin.once("finish", () => child.emit("close", 0));
        children.push({ path, args, child });
        queueMicrotask(() => child.emit("spawn"));
        return child;
      },
    },
  }, { platform: "darwin", ppid: 456, env: {} });
  extension.activate({
    subscriptions: [],
    globalState: { get: (key) => state.get(key), update: async (key, value) => state.set(key, value) },
  });
  t.after(() => extension.deactivate());
  await new Promise(setImmediate);
  assert.equal(children.length, 0);
  assert.equal(picks.length, 0);
  assert.equal(dialogs.length, 0);
  return {
    window, picks, dialogs, warnings, children, state,
    start: commands.get("timeinlay.startCatalogFromView"),
    choose: commands.get("timeinlay.startCatalogRecording"),
    stop: commands.get("timeinlay.stopCatalogRecording"),
  };
}

test("Macでは選択したアプリの計測ツールだけを接続成功後に記憶し、別のアプリを選び直せる", async (t) => {
  const files = new Map([[catalogTool(systemApp), "file"], [catalogTool(userApp), "file"]]);
  const picker = await macCatalogPicker(t, files);
  picker.window.choice = 0;
  await picker.start();
  assert.deepEqual(picker.picks[0].map(({ label, description }) => [label, description]), [
    ["TimeInlay.app", systemApp], ["TimeInlay.app", userApp], ["別の場所から選ぶ…", undefined],
  ]);
  assert.equal(picker.dialogs.length, 0);
  assert.equal(picker.children[0].path, catalogTool(systemApp));
  assert.equal(picker.children[0].args[0], "record-catalog-macos");
  assert.equal(picker.state.size, 0);
  picker.children[0].child.stdout.write('{"kind":"sample","sequence":1}\n');
  assert.equal(picker.state.get("catalogExecutable"), catalogTool(systemApp));
  await picker.stop();

  picker.window.choice = 1;
  await picker.start();
  assert.equal(picker.picks.length, 1);
  assert.equal(picker.children[1].path, catalogTool(systemApp));
  await picker.stop();
  await picker.choose();
  assert.equal(picker.picks.length, 2);
  assert.equal(picker.children[2].path, catalogTool(userApp));
});

test("Macで候補の選択を取り消すと起動せず、別の場所にあるTimeInlay.appも直接選べる", async (t) => {
  const other = "/Volumes/External Drive/TimeInlay.app";
  const picker = await macCatalogPicker(t, new Map([[catalogTool(userApp), "file"], [catalogTool(other), "file"]]));
  await picker.start();
  assert.equal(picker.picks[0][0].description, userApp);
  assert.equal(picker.dialogs.length, 0);
  assert.equal(picker.children.length, 0);
  assert.equal(picker.state.size, 0);

  picker.window.choice = 1;
  picker.window.file = other;
  await picker.start();
  assert.equal(picker.dialogs.length, 1);
  assert.equal(picker.dialogs[0].canSelectFiles, true);
  assert.equal(picker.children[0].path, catalogTool(other));
});

test("Macで実行できる候補がなければ手動選択に進み、キャンセルや不正な選択では起動しない", async (t) => {
  const standalone = "/tmp/timeinlay-prototype";
  const files = new Map([
    [catalogTool(systemApp), "denied"], [catalogTool(userApp), "directory"], [standalone, "file"],
    ["/tmp/other", "file"], ["timeinlay-prototype", "file"],
  ]);
  const picker = await macCatalogPicker(t, files, catalogTool(systemApp));
  await picker.start();
  assert.equal(picker.picks.length, 0);
  assert.equal(picker.dialogs.length, 1);
  assert.equal(picker.warnings.length, 0);
  assert.equal(picker.children.length, 0);
  for (const file of [systemApp, "/tmp/other", "timeinlay-prototype"]) {
    const count = picker.warnings.length;
    picker.window.file = file;
    await picker.start();
    assert.equal(picker.warnings.length, count + 1);
    assert.equal(picker.children.length, 0);
  }

  picker.window.file = standalone;
  await picker.start();
  assert.equal(picker.children[0].path, standalone);
});

test("macOSの自動起動は本体未起動の場合だけ再試行し、終了と明示停止で打ち切る", async () => {
  const home = "/Users/timeinlay-test";
  const executable = "/tmp/timeinlay-test/timeinlay-prototype";
  const database = posix.join(home, "Library", "Application Support", "com.timeinlay.report", "timeinlay.sqlite3");
  const path = posix.join(home, "trial.ts");
  const uri = fileUri(path);
  const notices = [];
  const sent = [];
  const events = new EventEmitter();
  const opened = [];
  const retries = [];
  const errors = [];
  const statusItems = [];
  const commands = new Map();
  let enabled = false;
  /** 前面変化に必要な購読だけを模す。 */
  function watch(event) {
    return (listener) => {
      events.on(event, listener);
      return { dispose: () => events.off(event, listener) };
    };
  }
  const modules = {
    vscode: {
      commands: {
        registerCommand(id, handler) {
          commands.set(id, handler);
          return { dispose: () => commands.delete(id) };
        },
      },
      workspace: { getConfiguration: () => ({ get: () => enabled }) },
      env: { uiKind: 1, remoteName: undefined },
      UIKind: { Desktop: 1 },
      StatusBarAlignment: { Left: 1 },
      TabInputText,
      TabInputTerminal,
      window: {
        state: { focused: true },
        activeTextEditor: { document: { uri } },
        createStatusBarItem(id, alignment) {
          assert.equal(alignment, 1);
          assert.match(id, /^catalog-window\.[a-f0-9]{32}$/);
          const item = {
            id,
            shown: false,
            disposed: false,
            show() { this.shown = true; },
            dispose() { this.disposed = true; },
          };
          statusItems.push(item);
          return item;
        },
        tabGroups: {
          activeTabGroup: { activeTab: { input: new TabInputText(uri) } },
          onDidChangeTabs: watch("tab"), onDidChangeTabGroups: watch("group"),
        },
        onDidChangeActiveTextEditor: watch("editor"), onDidChangeWindowState: watch("window"),
        showOpenDialog: () => assert.fail("自動起動で実行ファイル選択を開きました。"),
        showInformationMessage: (message) => notices.push(message),
        showErrorMessage: (message) => errors.push(message),
      },
    },
    "node:os": { homedir: () => home },
    "node:path": posix,
    "node:fs/promises": {
      stat: async (candidate) => ({ isFile: () => candidate === executable }),
      access: async (candidate, mode) => {
        assert.equal(candidate, executable);
        assert.equal(mode, constants.X_OK);
      },
    },
    "node:timers/promises": {
      /** 再試行の時刻と取り消しを、実際に待たずに進める。 */
      setTimeout(ms, _value, { signal }) {
        assert.ok(ms > 0 && ms <= 1_000);
        return new Promise((resolve, reject) => {
          retries.push({ resolve, signal });
          signal.addEventListener("abort", () => reject(new Error("試験中の待機終了")), { once: true });
        });
      },
    },
    "node:child_process": {
      /** macOSの本番コマンドだけを、固定の案件DBの位置で開始する。 */
      spawn(command, args, options) {
        assert.equal(command, executable);
        const marker = statusItems.findLast((item) => item.id === `catalog-window.${args[3]}`);
        assert.ok(marker);
        assert.deepEqual(args, ["record-catalog-macos", database, "456", marker.id.split(".")[1], "--wait-for-desktop"]);
        assert.deepEqual(options.stdio, ["pipe", "pipe", "ignore"]);
        assert.deepEqual(options.env, { TIMEINLAY_VSCODE_CODEX: "1", TIMEINLAY_VSCODE_CODEX_STATUS: "1" });
        const child = new EventEmitter();
        child.marker = marker;
        child.stdout = new PassThrough();
        child.stdin = new Writable({
          /** 本物のプロセスへ送らず、照会の応答だけを確認する。 */
          write(chunk, _encoding, done) { sent.push(JSON.parse(chunk.toString("utf8"))); done(); },
        });
        opened.push(child);
        queueMicrotask(() => child.emit("spawn"));
        return child;
      },
    },
  };
  const extension = loadExtension(modules, { platform: "darwin", ppid: 456, env: {} });
  const context = { subscriptions: [], globalState: { get: () => executable } };
  extension.activate(context);
  assert.equal(commands.has("timeinlay.enableCodex"), true);
  assert.equal(commands.has("timeinlay.disableCodex"), true);
  assert.equal(opened.length, 0);
  await extension.deactivate();

  enabled = true;
  extension.activate(context);
  await new Promise(setImmediate);
  assert.equal(opened.length, 1);
  assert.deepEqual(notices, []);
  opened[0].stdout.write('{"kind":"desktop_unavailable"}\n');
  opened[0].emit("close", 0);
  await new Promise(setImmediate);
  assert.equal(opened.length, 1);
  assert.equal(opened[0].marker.shown, true);
  assert.equal(opened[0].marker.disposed, false);
  assert.equal(opened[0].marker.text, "$(clock) TimeInlay 接続中");
  assert.equal(retries.length, 1);
  assert.deepEqual(errors, []);
  retries[0].resolve();
  await new Promise(setImmediate);
  assert.equal(opened.length, 2);
  const child = opened[1];
  assert.equal(child.marker.id, opened[0].marker.id);
  assert.equal(child.marker.shown, true);
  child.stdout.write('{"kind":"sample","sequence":1}\n');
  assert.equal(child.marker.shown, true);
  assert.deepEqual(sent, [{ kind: "file", sequence: 1, path }]);
  child.stdout.write('{"kind":"app_shutdown"}\n');
  child.emit("close", 0);
  await new Promise(setImmediate);
  assert.equal(child.marker.disposed, false);
  assert.equal(child.marker.text, "$(clock) TimeInlay 未接続");
  assert.equal(opened.length, 2);
  assert.equal(retries.length, 1);
  assert.equal(notices.at(-1), "TimeInlayの終了に伴い、プロジェクトの計測を終了しました。");
  await extension.deactivate();

  extension.activate(context);
  await new Promise(setImmediate);
  opened[2].stdout.write('{"kind":"desktop_unavailable"}\n');
  opened[2].emit("close", 0);
  await new Promise(setImmediate);
  assert.equal(retries.length, 2);
  await commands.get("timeinlay.stopCatalogRecording")();
  assert.equal(retries[1].signal.aborted, true);
  retries[1].resolve();
  await new Promise(setImmediate);
  assert.equal(opened.length, 3);
  await extension.deactivate();

  extension.activate(context);
  await new Promise(setImmediate);
  opened[3].emit("close", 1);
  await new Promise(setImmediate);
  assert.equal(errors.length, 1);
  assert.equal(retries.length, 2);
  await extension.deactivate();

  const secondWindow = loadExtension(modules, { platform: "darwin", ppid: 456, env: {} });
  extension.activate(context);
  secondWindow.activate({ ...context, subscriptions: [] });
  await new Promise(setImmediate);
  const connections = opened.slice(4);
  assert.equal(connections.length, 2);
  assert.notEqual(connections[0].marker.id, connections[1].marker.id);
  for (const connection of connections) {
    connection.stdout.write('{"kind":"app_shutdown"}\n');
    connection.emit("close", 0);
  }
  await secondWindow.deactivate();
  await extension.deactivate();
});

/** Windows向けの対象通知を、VS Codeのイベントと子プロセスの標準入出力で検証する。 */
const assert = require("node:assert/strict");
const { EventEmitter } = require("node:events");
const { readFileSync } = require("node:fs");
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
  const modules = {
    ...replacements,
    vscode: {
      workspace: { getConfiguration: () => ({ get: () => false }) },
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
      spawn(command, args) {
        assert.equal(command, executable.fsPath);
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
        assert.deepEqual(options, { stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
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
    "node:fs/promises": { access: async (candidate) => assert.equal(candidate, executable) },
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

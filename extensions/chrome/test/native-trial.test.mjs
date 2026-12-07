/** 診断と案件計測の接続、文書IDの送信境界と終了時の状態を検証する。 */

import assert from "node:assert/strict";
import test from "node:test";
import { parseGoogleDocumentUrl } from "../out/google-document.js";
import { NativeRecording } from "../out/native-recording.js";

/** リスナーを登録し、試行にイベントを届ける。 */
function event() {
  const listeners = [];
  return {
    addListener: (listener) => { listeners.push(listener); },
    fire: (...args) => { listeners.forEach((listener) => { listener(...args); }); },
  };
}

/** ホストへの送信とタブ照会を、実際のネイティブ接続を使わずに検証する。 */
function nativeFixture(granted = true) {
  const sent = [];
  const connected = [];
  const requested = [];
  const checked = [];
  const shown = [];
  const reads = [];
  const port = {
    onMessage: event(),
    onDisconnect: event(),
    postMessage: (message) => { sent.push(message); },
    disconnect: () => { port.onDisconnect.fire(); },
  };

  const permissions = {
    request: async (permissions) => { requested.push(permissions); return granted; },
    contains: async (permissions) => { checked.push(permissions); return granted; },
  };
  const runtime = { connectNative: (name) => { connected.push(name); return port; } };
  const recording = new NativeRecording(
    permissions,
    runtime,
    async (deliver) => { reads.push(deliver); },
    (_mode, state) => { shown.push(state); },
    async () => { assert.fail("接続APIが使えるときに拡張を再読み込みしました。"); },
  );
  return { recording, port, permissions, runtime, sent, connected, requested, checked, shown, reads };
}

/** 同じ設定を持つ別のワーカーを作り、接続APIの有無と再読み込みを検証する。 */
function workerFixture(local, bound) {
  const fixture = nativeFixture();
  const reloads = [];
  const worker = {
    permissions: fixture.permissions,
    runtime: {
      id: "timeinlay-extension",
      connectNative: bound ? fixture.runtime.connectNative : undefined,
      reload: () => { reloads.push({ ...local }); },
      onInstalled: event(),
      onMessage: event(),
      onStartup: event(),
      getPlatformInfo: async () => ({ os: "win" }),
    },
    storage: { local: {
      get: async (key) => ({ [key]: local[key] }),
      set: async (values) => { Object.assign(local, values); },
      remove: async (key) => { delete local[key]; },
    } },
    action: { onClicked: event(), setTitle: async () => {}, setBadgeText: async () => {} },
    contextMenus: { onClicked: event(), create: () => {} },
    windows: { onFocusChanged: event(), getLastFocused: async () => ({ focused: false }) },
    tabs: { ...Object.fromEntries([
      "onActivated", "onUpdated", "onRemoved", "onDetached", "onAttached", "onReplaced",
    ].map((name) => [name, event()])) },
  };
  return { ...fixture, worker, reloads };
}

test("許可直後に接続APIがなければ選択した案件を一度だけ再読み込み後に開始する", async () => {
  const local = { startCatalogAtStartup: true };
  const first = workerFixture(local, false);
  globalThis.chrome = first.worker;
  try {
    await import("../out/background.js?worker=before-permission-refresh");
    first.worker.contextMenus.onClicked.fire({ menuItemId: "toggle-catalog-recording" });
    first.worker.action.onClicked.fire();
    await new Promise(setImmediate);
    assert.deepEqual(first.requested, [{ permissions: ["nativeMessaging"] }]);
    assert.deepEqual(first.connected, []);
    assert.equal(first.reloads.length, 1);
    assert.equal(first.reloads[0].pendingNativePermissionStart.mode, "catalog");

    const fresh = workerFixture(local, true);
    globalThis.chrome = fresh.worker;
    await import("../out/background.js?worker=after-permission-refresh");
    fresh.worker.runtime.onStartup.fire();
    await new Promise(setImmediate);
    fresh.port.onMessage.fire({ kind: "sample", sequence: 1 });
    assert.deepEqual(fresh.sent, [{ kind: "start_catalog" }]);
    assert.equal(fresh.connected.length, 1);
    assert.deepEqual(fresh.requested, []);
    assert.deepEqual(fresh.reloads, []);
    assert.deepEqual(local, { startCatalogAtStartup: true });
  } finally {
    delete globalThis.chrome;
  }
});

test("再読み込み後も接続APIがなければ引継ぎを消費して再読み込みを繰り返さない", async () => {
  const local = { pendingNativePermissionStart: { mode: "trial", requestedAtMs: Date.now() } };
  const fresh = workerFixture(local, false);
  globalThis.chrome = fresh.worker;
  try {
    await import("../out/background.js?worker=still-unbound");
    await new Promise(setImmediate);
    assert.deepEqual(fresh.checked, [{ permissions: ["nativeMessaging"] }]);
    assert.deepEqual(fresh.requested, []);
    assert.deepEqual(fresh.connected, []);
    assert.deepEqual(fresh.reloads, []);
    assert.deepEqual(local, {});
  } finally {
    delete globalThis.chrome;
  }
});

test("最上位の文書ページがフォーカスを失ったときはホストに文書IDを渡さない", async () => {
  const { worker, port, sent } = workerFixture({}, true);
  const url = "https://docs.google.com/document/d/Trial_Focus/edit";
  const tab = { id: 13, windowId: 7, active: true, status: "complete", url };
  const sender = { id: worker.runtime.id, frameId: 0, tab, url, documentLifecycle: "active" };
  let focused = true;
  worker.windows.getLastFocused = async () => ({ id: tab.windowId, focused: true, type: "normal" });
  worker.tabs.query = async () => [tab];
  worker.tabs.sendMessage = async (tabId, message, target) => {
    assert.equal(tabId, tab.id);
    assert.equal(message, "read-document-focus");
    assert.deepEqual(target, { frameId: 0 });
    return focused;
  };
  globalThis.chrome = worker;
  try {
    await import("../out/background.js?worker=document-focus");
    worker.contextMenus.onClicked.fire({ menuItemId: "toggle-catalog-recording" });
    await new Promise(setImmediate);
    port.onMessage.fire({ kind: "sample", sequence: 1 });
    port.onMessage.fire({ kind: "catalog_ready" });
    port.onMessage.fire({ kind: "sample", sequence: 2 });
    await new Promise(setImmediate);
    assert.deepEqual(sent, [
      { kind: "start_catalog" },
      { kind: "document", sequence: 2, service: "docs", document_id: "Trial_Focus" },
    ]);

    focused = false;
    worker.runtime.onMessage.fire("document-focus-changed", { ...sender, frameId: 1 });
    assert.equal(sent.length, 2);
    worker.runtime.onMessage.fire("document-focus-changed", sender);
    port.onMessage.fire({ kind: "sample", sequence: 3 });
    await new Promise(setImmediate);
    assert.deepEqual(sent.slice(2), [{ kind: "invalidated" }, { kind: "unavailable", sequence: 3 }]);
  } finally {
    delete globalThis.chrome;
  }
});

test("自動起動は付与済みの権限だけで案件に接続し、別の許可や再接続を要求しない", async () => {
  const unavailable = nativeFixture(false);
  await unavailable.recording.startCatalogAtStartup();
  assert.deepEqual(unavailable.checked, [{ permissions: ["nativeMessaging"] }]);
  assert.deepEqual(unavailable.requested, []);
  assert.deepEqual(unavailable.connected, []);

  const { recording, port, sent, connected, checked, requested } = nativeFixture();
  await Promise.all([recording.startCatalogAtStartup(), recording.startCatalogAtStartup()]);
  assert.deepEqual(checked, [{ permissions: ["nativeMessaging"] }]);
  assert.deepEqual(connected, ["jp.timeinlay.chrome_trial"]);
  assert.deepEqual(requested, []);
  port.onMessage.fire({ kind: "sample", sequence: 1 });
  port.onMessage.fire({ kind: "catalog_ready" });
  assert.equal(await recording.toggle("catalog"), true);
  assert.deepEqual(sent, [{ kind: "start_catalog", wait_for_desktop: true }, { kind: "stop" }]);
  port.onMessage.fire({ kind: "catalog_stopped" });
  port.onDisconnect.fire();
  assert.equal(connected.length, 1);
});

test("起動待ちの手動停止に、計測を開始せず終了の応答を受け付ける", async () => {
  const { recording, port, sent, shown, connected, reads } = nativeFixture();
  await recording.startCatalogAtStartup();
  port.onMessage.fire({ kind: "sample", sequence: 1 });
  assert.equal(await recording.toggle("catalog"), true);
  port.onMessage.fire({ kind: "catalog_stopped" });
  port.onDisconnect.fire();
  assert.deepEqual(sent, [{ kind: "start_catalog", wait_for_desktop: true }, { kind: "stop" }]);
  assert.equal(shown.at(-1)?.kind, "stopped");
  assert.equal(connected.length, 1);
  assert.equal(reads.length, 0);
});

test("ツールバー操作前や権限を拒否された場合はネイティブ接続を開始しない", async () => {
  const { recording, sent, connected, requested, shown } = nativeFixture(false);
  recording.invalidate();
  assert.deepEqual(requested, []);
  assert.deepEqual(connected, []);
  await recording.toggle("trial");
  assert.deepEqual(requested, [{ permissions: ["nativeMessaging"] }]);
  assert.deepEqual(connected, []);
  assert.deepEqual(sent, []);
  assert.deepEqual(shown.map(({ kind }) => kind), ["permissionPending", "permissionDenied"]);
});

test("照会番号を検証し、検証用シートのIDだけをホストへ返す", async () => {
  const { recording, port, sent, connected, reads } = nativeFixture();
  await recording.toggle("trial");
  assert.deepEqual(connected, ["jp.timeinlay.chrome_trial"]);
  for (const message of [
    null,
    { kind: "sample", sequence: 0 },
    { kind: "sample", sequence: -2 },
    { kind: "sample", sequence: 0.5 },
    { kind: "sample", sequence: Number.MAX_SAFE_INTEGER + 1 },
    { kind: "sample", sequence: 1, other: "extra" },
    { kind: "result", a_records: 2, b_records: -1 },
    { kind: "catalog_ready" },
    { kind: "catalog_stopped" },
  ]) {
    port.onMessage.fire(message);
  }
  assert.equal(reads.length, 0);
  assert.deepEqual(sent, []);

  port.onMessage.fire({ kind: "sample", sequence: 1 });
  reads.shift()({
    kind: "document",
    document: { service: "sheets", documentId: "TimeInlay_Trial_Sheet_A" },
  });
  port.onMessage.fire({ kind: "sample", sequence: 2 });
  reads.shift()({ kind: "document", document: { service: "sheets", documentId: "OutsideExample" } });
  port.onMessage.fire({ kind: "sample", sequence: 3 });
  reads.shift()({ kind: "unavailable" });
  assert.deepEqual(sent, [
    { kind: "document", sequence: 1, service: "sheets", document_id: "TimeInlay_Trial_Sheet_A" },
    { kind: "outside", sequence: 2 },
    { kind: "unavailable", sequence: 3 },
  ]);
});

test("停止中は照会に応答せず、ホスト終了後も結果を表示する", async () => {
  const { recording, port, sent, reads, shown } = nativeFixture();
  await recording.toggle("trial");
  port.onMessage.fire({ kind: "sample", sequence: 5 });
  recording.invalidate();
  await recording.toggle("trial");
  reads.shift()({ kind: "unavailable" });
  recording.invalidate();
  port.onMessage.fire({ kind: "sample", sequence: 6 });
  assert.equal(reads.length, 0);
  assert.deepEqual(sent, [{ kind: "invalidated" }, { kind: "stop" }]);
  port.onMessage.fire({ kind: "result", a_records: 2, b_records: 1 });
  port.onDisconnect.fire();
  assert.deepEqual(shown.at(-1), { kind: "result", aRecords: 2, bRecords: 1 });
});

test("途中切断されたポートに遅れた照会結果を送らない", async () => {
  const { recording, port, sent, reads, shown } = nativeFixture();
  await recording.toggle("trial");
  port.onMessage.fire({ kind: "sample", sequence: 7 });
  port.onDisconnect.fire();
  reads.shift()({ kind: "unavailable" });
  recording.invalidate();
  assert.deepEqual(sent, []);
  assert.deepEqual(shown.at(-1), { kind: "disconnected" });
});

test("案件の開始要求に未対応のホストへ文書情報を送らない", async () => {
  const { recording, port, sent, reads, shown } = nativeFixture();
  await recording.toggle("catalog");
  for (const message of [
    { kind: "catalog_ready" },
    { kind: "sample", sequence: 2 },
    { kind: "sample", sequence: 1 },
    { kind: "sample", sequence: 1 },
    { kind: "catalog_ready", extra: true },
    { kind: "sample", sequence: 2 },
    { kind: "result", a_records: 0, b_records: 0 },
    { kind: "catalog_stopped" },
  ]) {
    port.onMessage.fire(message);
  }
  assert.equal(reads.length, 0);
  assert.deepEqual(sent, [{ kind: "start_catalog" }]);
  port.onDisconnect.fire();
  assert.deepEqual(shown.at(-1), { kind: "disconnected" });
});

test("案件ホストとの合意後は新しい照会に種別とIDだけを返す", async () => {
  const { recording, port, sent, reads, shown } = nativeFixture();
  await recording.toggle("catalog");
  port.onMessage.fire({ kind: "sample", sequence: 1 });
  port.onMessage.fire({ kind: "catalog_ready" });
  assert.deepEqual(shown.at(-1), { kind: "running" });

  port.onMessage.fire({ kind: "sample", sequence: 2 });
  port.onMessage.fire({ kind: "sample", sequence: 3 });
  const stale = reads.shift();
  stale({ kind: "document", document: { service: "docs", documentId: "Old_Doc" } });
  for (const [sequence, path, id] of [
    [3, "document", "Doc_A-1"],
    [4, "spreadsheets", "Sheet_b-2"],
    [5, "presentation", "Slide_C-3"],
  ]) {
    if (sequence !== 3) {
      port.onMessage.fire({ kind: "sample", sequence });
    }
    const document = parseGoogleDocumentUrl(`https://docs.google.com/${path}/d/${id}/edit?secret=1#gid=7`);
    assert.ok(document);
    reads.shift()({ kind: "document", document });
  }
  port.onMessage.fire({ kind: "sample", sequence: 5 });
  port.onMessage.fire({ kind: "sample", sequence: 4 });
  assert.equal(reads.length, 0);
  port.onMessage.fire({ kind: "sample", sequence: 6 });
  reads.shift()({ kind: "document", document: { service: "docs", documentId: "A".repeat(4096) } });
  port.onMessage.fire({ kind: "sample", sequence: 7 });
  reads.shift()({ kind: "document", document: { service: "docs", documentId: "A".repeat(4097) } });
  port.onMessage.fire({ kind: "sample", sequence: 8 });
  reads.shift()({ kind: "outside" });
  assert.deepEqual(sent, [
    { kind: "start_catalog" },
    { kind: "document", sequence: 3, service: "docs", document_id: "Doc_A-1" },
    { kind: "document", sequence: 4, service: "sheets", document_id: "Sheet_b-2" },
    { kind: "document", sequence: 5, service: "slides", document_id: "Slide_C-3" },
    { kind: "document", sequence: 6, service: "docs", document_id: "A".repeat(4096) },
    { kind: "unavailable", sequence: 7 },
    { kind: "outside", sequence: 8 },
  ]);
});

test("権限確認と接続を区分間で重ねず、停止後は有効な確定通知だけを表示する", async () => {
  let grant;
  const permission = new Promise((resolve) => { grant = resolve; });
  const { recording, port, sent, connected, requested, reads, shown } = nativeFixture(permission);
  const start = recording.toggle("catalog");
  await recording.toggle("trial");
  grant(true);
  await start;
  port.onMessage.fire({ kind: "sample", sequence: 1 });
  port.onMessage.fire({ kind: "catalog_ready" });
  port.onMessage.fire({ kind: "sample", sequence: 2 });
  await recording.toggle("trial");
  recording.invalidate();
  await recording.toggle("catalog");
  reads.shift()({ kind: "document", document: { service: "slides", documentId: "Late_Slide" } });
  port.onMessage.fire({ kind: "sample", sequence: 3 });
  port.onMessage.fire({ kind: "catalog_stopped", extra: true });
  assert.deepEqual(shown.at(-1), { kind: "stopping" });
  port.onMessage.fire({ kind: "catalog_stopped" });
  port.onDisconnect.fire();
  assert.deepEqual(shown.at(-1), { kind: "stopped" });
  assert.deepEqual(requested, [{ permissions: ["nativeMessaging"] }]);
  assert.deepEqual(connected, ["jp.timeinlay.chrome_trial"]);
  assert.deepEqual(sent, [{ kind: "start_catalog" }, { kind: "invalidated" }, { kind: "stop" }]);
  assert.equal(reads.length, 0);
});

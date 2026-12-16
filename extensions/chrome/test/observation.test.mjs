/** 選択タブの照合と古い非同期照会の棄却を検証する。 */

import assert from "node:assert/strict";
import test from "node:test";
import { DocumentObserver, readFocusedDocument } from "../out/observation.js";

const windowId = 7;
const exampleUrl = "https://docs.google.com/spreadsheets/d/TestA/edit#gid=1";
const focused = { id: windowId, focused: true, type: "normal", incognito: false };
const active = { id: 11, windowId, active: true, status: "complete", url: exampleUrl };
const sheetA = { kind: "document", document: { service: "sheets", documentId: "TestA" } };
const sheetB = { kind: "document", document: { service: "sheets", documentId: "TestB" } };
const unavailable = { kind: "unavailable" };

/** 照会順にウィンドウとタブを返し、文書ページのフォーカスも模擬する。 */
function browser(windows = [focused, focused], selections = [[active], [active]], pageFocused = true) {
  return {
    focusedWindow: async () => {
      assert.ok(windows.length);
      return windows.shift();
    },
    activeTabs: async (id) => {
      assert.equal(id, windowId);
      assert.ok(selections.length);
      return selections.shift();
    },
    pageHasFocus: async (tabId) => {
      assert.equal(tabId, active.id);
      return pageFocused;
    },
  };
}

/** 照会が戻る順序をテスト側で制御する。 */
function deferred() {
  let resolve;
  const promise = new Promise((complete) => { resolve = complete; });
  return { promise, resolve };
}

test("前面ウィンドウで同じ文書を二度確認する。シートだけの切替は許す", async () => {
  const second = { ...active, url: exampleUrl.replace("#gid=1", "#gid=2") };
  assert.deepEqual(await readFocusedDocument(browser(undefined, [[active], [second]])), sheetA);
});

test("URLを参照できた対象外と、URLが伏せられた状態を区別する", async () => {
  const outside = { ...active, url: "https://docs.google.com/document/" };
  assert.deepEqual(await readFocusedDocument(browser(undefined, [[outside], [outside]])), { kind: "outside" });
  assert.deepEqual(await readFocusedDocument(browser(undefined, [[{ ...active, url: undefined }]])), unavailable);
});

test("フォーカスの喪失や移動があれば文書を採用しない", async () => {
  assert.deepEqual(await readFocusedDocument(browser([], []), -1), unavailable);
  assert.deepEqual(await readFocusedDocument(browser([focused], []), 42), unavailable);
  assert.deepEqual(await readFocusedDocument(browser([{ ...focused, type: "popup" }], [])), unavailable);
  assert.deepEqual(await readFocusedDocument(browser([focused, { ...focused, focused: false }])), unavailable);
  assert.deepEqual(await readFocusedDocument(browser([focused, { ...focused, id: 42 }])), unavailable);
});

test("選択タブを維持したままアドレスバーへ移った場合や、ページの応答がない場合は文書を渡さない", async () => {
  assert.deepEqual(await readFocusedDocument(browser(undefined, undefined, false)), unavailable);
  const withoutContentScript = browser();
  withoutContentScript.pageHasFocus = async () => { throw new Error("ページからの応答がありません。"); };
  assert.deepEqual(await readFocusedDocument(withoutContentScript), unavailable);
});

test("読み込み中や別ウィンドウのタブ、再照会で変わった選択は採用しない", async () => {
  const invalidSelections = [
    [],
    [active, { ...active, id: 12 }],
    [{ ...active, windowId: 42 }],
    [{ ...active, active: false }],
    [{ ...active, status: "loading" }],
    [{ ...active, pendingUrl: "https://docs.google.com/document/" }],
  ];
  for (const tabs of invalidSelections) {
    assert.deepEqual(await readFocusedDocument(browser(undefined, [tabs])), unavailable);
  }
  assert.deepEqual(await readFocusedDocument(browser(undefined, [[active], [{ ...active, id: 12 }]])), unavailable);
  const newDocument = { ...active, url: exampleUrl.replace("TestA", "TestB") };
  assert.deepEqual(await readFocusedDocument(browser(undefined, [[active], [newDocument]])), unavailable);
});

test("文書の変更と確認不能を区別し、確認不能の後は新たに照合する", async () => {
  const results = [sheetA, sheetA, sheetB, unavailable, sheetB, { kind: "outside" }];
  const shown = [];
  const observer = new DocumentObserver(async () => results.shift(), async (status) => { shown.push(status); });
  while (results.length) {
    await observer.refresh();
  }
  assert.deepEqual(shown, ["confirmed", "same", "changed", "unavailable", "confirmed", "outside"]);
});

test("タブ切替前の照会が遅れて返っても結果に反映しない", async () => {
  const delayed = deferred();
  const started = deferred();
  const shown = [];
  const results = [Promise.resolve(sheetA), delayed.promise, Promise.resolve(sheetB)];
  const observer = new DocumentObserver(async () => {
    const result = results.shift();
    if (result === delayed.promise) {
      started.resolve();
    }
    return result;
  }, async (status) => { shown.push(status); });

  await observer.focusChanged(windowId);
  const pending = observer.refresh(windowId);
  await started.promise;
  assert.equal(observer.refresh(windowId), pending);
  delayed.resolve(sheetA);
  await pending;
  assert.deepEqual(shown, ["confirmed", "changed"]);
});

test("一瞬フォーカスを失った場合も確認し直し、背面ウィンドウのイベントを無視する", async () => {
  const shown = [];
  const observedWindows = [];
  const observer = new DocumentObserver(async (id) => {
    observedWindows.push(id);
    return sheetA;
  }, async (status) => { shown.push(status); });

  await observer.focusChanged(windowId);
  await observer.refresh(42);
  void observer.focusChanged(-1);
  await observer.focusChanged(windowId);
  assert.deepEqual(observedWindows, [windowId, windowId]);
  assert.deepEqual(shown, ["confirmed", "confirmed"]);
});

test("前面に戻った通知が届かない場合も実際の前面と選択タブを照合し直す", async () => {
  let current = focused;
  let boundaries = 0;
  const observer = new DocumentObserver(
    (id, selected) => readFocusedDocument(browser([current, current]), id, selected),
    async () => {},
    () => { boundaries += 1; },
  );
  const observations = [];
  const sample = () => observer.sample((observation) => { observations.push(observation); });
  await observer.refresh();
  current = { ...focused, focused: false };
  await observer.focusChanged(-1);
  await sample();
  current = focused;
  await sample();

  assert.equal(boundaries, 1);
  assert.deepEqual(observations, [unavailable, sheetA]);
});

test("ネイティブ照会の途中で別タブに移って戻っても古い文書を渡さない", async () => {
  const delayed = deferred();
  let block = false;
  let boundaries = 0;
  const observations = [];
  const observer = new DocumentObserver(async (_id, selected) => {
    if (block) {
      block = false;
      await delayed.promise;
    }
    selected(windowId, { tabId: active.id, observation: sheetA });
    return sheetA;
  }, async () => {}, () => { boundaries += 1; });

  await observer.refresh();
  block = true;
  const pending = observer.sample((observation) => { observations.push(observation); });
  void observer.tabActivated(windowId, active.id + 1);
  await observer.tabActivated(windowId, active.id);
  delayed.resolve();
  await pending;

  assert.equal(boundaries, 2);
  assert.deepEqual(observations, [unavailable]);
});

test("アドレスバーから同じ文書へ戻っても、以前のフォーカス照会は採用しない", async () => {
  const delayed = deferred();
  const started = deferred();
  const observations = [];
  let probe;
  let pageFocused = true;
  let boundaries = 0;
  const observer = new DocumentObserver(
    (id, selected) => {
      const source = browser(undefined, undefined, pageFocused);
      if (probe) {
        source.pageHasFocus = probe;
        probe = undefined;
      }
      return readFocusedDocument(source, id, selected);
    },
    async () => {},
    () => { boundaries += 1; },
  );
  const sample = () => observer.sample((observation) => { observations.push(observation); });
  await observer.refresh();

  probe = () => {
    started.resolve();
    return delayed.promise;
  };
  const pending = sample();
  await started.promise;
  await observer.pageFocusChanged(windowId + 1, active.id);
  await observer.pageFocusChanged(windowId, active.id + 1);
  assert.equal(boundaries, 0);

  pageFocused = false;
  await observer.pageFocusChanged(windowId, active.id);
  await sample();
  pageFocused = true;
  await observer.pageFocusChanged(windowId, active.id);
  delayed.resolve(true);
  await pending;
  assert.equal(boundaries, 2);
  assert.deepEqual(observations, [unavailable, unavailable]);

  await sample();
  assert.deepEqual(observations.at(-1), sheetA);
});

test("文書内のURL変更は照会を再試行する。背面の変更は境界として通知しない", async () => {
  const delayed = deferred();
  let block = false;
  let boundaries = 0;
  let reads = 0;
  const observations = [];
  const observer = new DocumentObserver(async (_id, selected) => {
    reads += 1;
    if (block) {
      block = false;
      await delayed.promise;
    }
    selected(windowId, { tabId: active.id, observation: sheetA });
    return sheetA;
  }, async () => {}, () => { boundaries += 1; });

  await observer.refresh();
  block = true;
  const pending = observer.sample((observation) => { observations.push(observation); });
  await observer.tabActivated(windowId + 1, 15);
  await observer.tabUpdated(windowId + 1, active.id + 1, true);
  assert.equal(reads, 2);

  await observer.tabUpdated(windowId, active.id, false, exampleUrl.replace("#gid=1", "#gid=2"));
  delayed.resolve();
  await pending;
  assert.equal(reads, 4);
  assert.deepEqual(observations, [sheetA]);
  assert.equal(boundaries, 0);
  await observer.tabUpdated(windowId, active.id, true);
  assert.equal(boundaries, 1);
});

test("文書内のURL変更と同時に届く読み込み中の通知では区間を閉じない", async () => {
  let tab = active;
  let boundaries = 0;
  const observer = new DocumentObserver(
    (id, selected, sameDocumentLoad) =>
      readFocusedDocument(browser(undefined, [[tab], [tab]]), id, selected, sameDocumentLoad),
    async () => {},
    () => { boundaries += 1; },
  );
  const observations = [];
  const sample = () => observer.sample((observation) => { observations.push(observation); });
  await observer.refresh();

  const url = exampleUrl.replace("#gid=1", "#gid=2");
  tab = { ...active, status: "loading", url };
  await observer.tabUpdated(windowId, active.id, true, url);
  await sample();
  assert.equal(boundaries, 0);

  const changed = exampleUrl.replace("TestA", "TestB");
  tab = { ...tab, pendingUrl: changed };
  await sample();
  tab = { ...tab, pendingUrl: undefined, url: changed };
  await sample();
  assert.deepEqual(observations, [sheetA, unavailable, unavailable]);

  tab = { ...active, url };
  await observer.tabUpdated(windowId, active.id, false);
  tab = { ...tab, status: "loading" };
  await observer.tabUpdated(windowId, active.id, true);
  await sample();
  assert.equal(boundaries, 1);
  assert.deepEqual(observations.at(-1), unavailable);
});

test("選択タブのURLだけで A→B→A と切り替わっても古い照会を失効させる", async () => {
  const delayed = deferred();
  let block = false;
  let boundaries = 0;
  const observations = [];
  const observer = new DocumentObserver(async (_id, selected) => {
    if (block) {
      block = false;
      await delayed.promise;
    }
    selected(windowId, { tabId: active.id, observation: sheetA });
    return sheetA;
  }, async () => {}, () => { boundaries += 1; });
  await observer.refresh();
  const sample = () => observer.sample((observation) => { observations.push(observation); });
  block = true;
  const pending = sample();

  const otherDocument = exampleUrl.replace("TestA", "TestB");
  await observer.tabUpdated(windowId + 1, active.id + 1, false, otherDocument);
  await observer.tabUpdated(windowId, active.id + 1, false, otherDocument);
  assert.equal(boundaries, 0);
  void observer.tabUpdated(windowId, active.id, false, otherDocument);
  await observer.tabUpdated(windowId, active.id, false, exampleUrl);
  delayed.resolve();
  await pending;
  assert.equal(boundaries, 1);
  assert.deepEqual(observations, [unavailable]);
  await sample();
  assert.deepEqual(observations, [unavailable, sheetA]);
  await observer.tabUpdated(windowId, active.id, false, "https://docs.google.com/spreadsheets/");
  assert.equal(boundaries, 2);
});

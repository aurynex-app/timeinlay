/** 文書のフォーカスだけがコンテンツスクリプトから返ることを確認する。 */

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { runInNewContext } from "node:vm";

test("ページの真偽だけを返し、実際のフォーカス切替だけを通知する", async () => {
  const source = await readFile(new URL("../out/document-focus.js", import.meta.url), "utf8");
  const handlers = new Map();
  const notifications = [];
  let focused = true;
  let receive;
  runInNewContext(source, {
    chrome: {
      runtime: {
        onMessage: { addListener: (listener) => { receive = listener; } },
        sendMessage: async (message) => { notifications.push(message); },
      },
    },
    document: { hasFocus: () => focused },
    window: { addEventListener: (type, handler) => handlers.set(type, handler) },
  });
  const replies = [];
  receive("read-document-focus", {}, (reply) => { replies.push(reply); });

  handlers.get("blur")({ isTrusted: false });
  handlers.get("focus")({ isTrusted: true });
  assert.deepEqual(notifications, []);

  focused = false;
  handlers.get("blur")({ isTrusted: true });
  receive("read-document-focus", {}, (reply) => { replies.push(reply); });
  assert.deepEqual(replies, [true, false]);
  assert.deepEqual(notifications, ["document-focus-changed"]);

  focused = true;
  handlers.get("focus")({ isTrusted: true });
  assert.deepEqual(notifications, ["document-focus-changed", "document-focus-changed"]);
});

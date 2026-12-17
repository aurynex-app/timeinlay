import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { normalPackages, renderNotices } from "./third-party-notices.mjs";

function fixture(t, name, files, version = "1.0.0") {
  const dir = mkdtempSync(join(tmpdir(), "timeinlay-notices-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  for (const [path, contents] of Object.entries(files)) {
    mkdirSync(dirname(join(dir, path)), { recursive: true });
    writeFileSync(join(dir, path), contents);
  }
  return { name, version, license: "MIT", manifest_path: join(dir, "Cargo.toml") };
}

test("Cargo の通常依存のみを版ごとに照合し、アプリ本体と重複を除く", () => {
  const source = "registry+https://github.com/rust-lang/crates.io-index";
  const packages = [
    { name: "timeinlay-report", version: "0.1.0", source: null },
    { name: "build-only", version: "1.0.0", source },
    { name: "example", version: "1.0.0", source },
    { name: "example", version: "2.0.0", source },
  ];
  const tree = "timeinlay-report v0.1.0 (C:\\src)\r\nexample v1.0.0\r\nexample v2.0.0\r\nexample v1.0.0 (*)\r\n";
  assert.deepEqual(normalPackages({ packages }, tree), packages.slice(2));
  assert.throws(() => normalPackages({ packages }, "unknown v1.0.0"), /unknown/);
});

test("複数の原文・著作権表示・サブディレクトリを残し、同じ本文をまとめる", t => {
  const a = fixture(t, "a", { "LICENSE-MIT": "shared\r\n", "LICENSE-APACHE": "apache", NOTICE: "notice" });
  const b = fixture(t, "b", { LICENCE: "shared", "data/COPYRIGHT": "copyright", "src/copying.rs": "code" });
  const text = renderNotices("test", [b, a, a]);
  assert.equal(text, renderNotices("test", [a, b]));
  assert.equal(text.match(/shared/g).length, 1);
  assert.match(text, /apache[\s\S]*notice[\s\S]*copyright/);
  assert.match(text, /data\/COPYRIGHT/);
  assert.doesNotMatch(text, /copying\.rs|timeinlay-notices-/);
});

test("原文の欠落、空ファイル、未確認版をまとめて報告する", t => {
  const packages = [
    fixture(t, "missing", { "LICENSE.spdx": "metadata", NOTICE: "extra" }),
    fixture(t, "empty", { LICENSE: "" }),
    fixture(t, "webview2-com-sys", {}),
  ];
  assert.throws(() => renderNotices("test", packages), /empty 1\.0\.0[\s\S]*missing 1\.0\.0[\s\S]*webview2-com-sys/);
});

test("AND で指定された原文が片方しかない場合は配布を止める", t => {
  const pkg = fixture(t, "brotli", { "LICENSE.MIT": "MIT" }, "8.0.4");
  pkg.license = "BSD-3-Clause AND MIT";
  assert.throws(() => renderNotices("test", [pkg]), /BSD-3-Clause AND MIT/);
});

test("Rust ラッパーと同梱するライブラリの表示を区別する", t => {
  const sqlite = fixture(t, "libsqlite3-sys", {
    LICENSE: "wrapper",
    "sqlite3/sqlite3.h": '** The author disclaims copyright to this source code.\n******\n#define SQLITE_VERSION "3.0.0"',
  });
  const webview = fixture(t, "webview2-com-sys", {}, "0.38.2");
  const text = renderNotices("test", [sqlite, webview]);
  assert.match(text, /SQLite 3\.0\.0/);
  assert.match(text, /disclaims copyright/);
  assert.match(text, /Bill Avery/);
  assert.match(text, /Microsoft Corporation/);
});

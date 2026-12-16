/** Google Workspaceの編集URLから文書を識別する境界を検証する。 */

import assert from "node:assert/strict";
import test from "node:test";
import { isSameGoogleDocument, parseGoogleDocumentUrl } from "../out/google-document.js";

test("Docs・Sheets・Slidesの編集URLからサービス種別と文書IDを得る", () => {
  const servicePaths = [
    ["document", "docs"],
    ["spreadsheets", "sheets"],
    ["presentation", "slides"],
  ];

  for (const [servicePath, service] of servicePaths) {
    assert.deepEqual(
      parseGoogleDocumentUrl(`https://docs.google.com/${servicePath}/d/AbC_0-1/edit`),
      { service, documentId: "AbC_0-1" },
    );
  }
});

test("アカウント指定や文書内の移動では識別子を変えない", () => {
  const cases = [
    ["document", "?authuser=1#heading=h.example", "?authuser=0#heading=h.another"],
    ["spreadsheets", "?gid=7#gid=7&range=A1%3AB2", "#gid=91&range=C5"],
    ["presentation", "#slide=id.one", "#slide=id.two"],
  ];

  for (const [servicePath, firstSuffix, secondSuffix] of cases) {
    const editorUrl = `https://docs.google.com/${servicePath}/d/Example/edit`;
    const document = parseGoogleDocumentUrl(editorUrl);
    assert.ok(document);
    assert.deepEqual(parseGoogleDocumentUrl(editorUrl + firstSuffix), document);
    assert.deepEqual(parseGoogleDocumentUrl(editorUrl + secondSuffix), document);
  }
});

test("文書IDの大文字・小文字やサービス種別の違いで別文書と判定する", () => {
  const docs = { service: "docs", documentId: "AbC" };
  assert.ok(isSameGoogleDocument(docs, { ...docs }));
  assert.equal(isSameGoogleDocument(docs, { ...docs, documentId: "abc" }), false);
  assert.equal(isSameGoogleDocument(docs, { ...docs, service: "sheets" }), false);
});

test("対象外の配信元と編集URLの別表記を除外する", () => {
  const urls = [
    "http://docs.google.com/document/d/AbC/edit",
    "https://docs.google.com.example.test/document/d/AbC/edit",
    "https://example.test/?next=https://docs.google.com/document/d/AbC/edit",
    "https://docs.google.com@other.test/document/d/AbC/edit",
    "https://other.test@docs.google.com/document/d/AbC/edit",
    "https://docs.google.com:443/document/d/AbC/edit",
    "https://docs.google.com:8443/document/d/AbC/edit",
    "https://DOCS.GOOGLE.COM/document/d/AbC/edit",
    "https://docs.google.com./document/d/AbC/edit",
    "https://docs.google.com/document/d/./AbC/edit",
    "https://docs.google.com/spreadsheets/../document/d/AbC/edit",
    "https://docs.google.com/spreadsheets/%2E%2E/document/d/AbC/edit",
    "https://docs.google.com/document/d/AbC\\edit",
    " https://docs.google.com/document/d/AbC/edit",
    "https://docs.google.com/document/d/AbC/edit\n",
  ];

  for (const url of urls) {
    assert.equal(parseGoogleDocumentUrl(url), undefined, url);
  }
});

test("編集ページ以外のパスと不正な文書IDを除外する", () => {
  const paths = [
    "/document/",
    "/document/create",
    "/document/u/0/d/AbC/edit",
    "/document/d/AbC",
    "/document/d/AbC/editor",
    "/document/d/AbC/edit/extra",
    "/document/d/AbC/preview",
    "/document/d/AbC/export?format=pdf",
    "/spreadsheets/d/e/Published/pubhtml",
    "/presentation/d/e/Published/embed",
    "/document/d//edit",
    "/document/d/%41bC/edit",
    "/document/d/Ab%2FC/edit",
    "/document/d/資料/edit",
    "/forms/d/AbC/edit",
    "/document/d/Other/#https://docs.google.com/document/d/AbC/edit",
  ];

  for (const path of paths) {
    assert.equal(parseGoogleDocumentUrl(`https://docs.google.com${path}`), undefined, path);
  }
});

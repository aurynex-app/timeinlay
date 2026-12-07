/** Google Workspaceの編集URLから計測に必要な文書の識別子を取り出す。 */

/** 文書をサービス種別と大文字・小文字を保持したIDで識別する。 */
export type GoogleDocument = {
  service: "docs" | "sheets" | "slides";
  documentId: string;
};

const googleEditorUrl = /^https:\/\/docs\.google\.com\/([a-z]+)\/d\/([A-Za-z0-9_-]+)\/edit(?=[?#]|$)/;

/** 正規化前の編集URLを照合し、クエリやフラグメントを除いた識別子を返す。 */
export function parseGoogleDocumentUrl(url: string): GoogleDocument | undefined {
  const match = googleEditorUrl.exec(url);
  if (!match) {
    return undefined;
  }

  const [, servicePath, documentId] = match;
  switch (servicePath) {
    case "document":
      return { service: "docs", documentId };
    case "spreadsheets":
      return { service: "sheets", documentId };
    case "presentation":
      return { service: "slides", documentId };
    default:
      return undefined;
  }
}

/** サービス種別と文書IDの両方が一致する場合だけ同じ文書と判定する。 */
export function isSameGoogleDocument(left: GoogleDocument, right: GoogleDocument): boolean {
  return left.service === right.service && left.documentId === right.documentId;
}

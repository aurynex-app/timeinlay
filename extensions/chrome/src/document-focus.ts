/** Google文書のページ内にフォーカスがあるかだけを確認する。 */

let lastDocumentFocus = document.hasFocus();

/** 本物のページフォーカスが変わったときに、進行中の照会を失効させる。 */
function notifyDocumentFocus(event: FocusEvent): void {
  if (!event.isTrusted) {
    return;
  }
  const focused = document.hasFocus();
  if (lastDocumentFocus !== focused) {
    lastDocumentFocus = focused;
    void chrome.runtime.sendMessage("document-focus-changed").catch(() => {});
  }
}

window.addEventListener("focus", notifyDocumentFocus);
window.addEventListener("blur", notifyDocumentFocus);

chrome.runtime.onMessage.addListener((message: unknown, _sender, reply) => {
  if (message === "read-document-focus") {
    lastDocumentFocus = document.hasFocus();
    reply(lastDocumentFocus);
  }
});

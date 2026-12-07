/** 画面で共通の要素検査と、入力・処理結果の通知を扱う。 */

/** 画面に必要なフォーム要素の種類を検査して取得する。 */
export function element<T extends HTMLElement>(id: string, type: { new (): T }): T {
  const node = document.getElementById(id);
  if (!(node instanceof type)) {
    throw new Error("画面を初期化できませんでした。");
  }
  return node;
}

/** 処理結果を表示し、失敗時はエラーとして伝える。 */
export function showStatus(status: HTMLElement, message: string, failed = false): void {
  status.textContent = message;
  if (failed) {
    status.dataset.state = "error";
  } else {
    status.removeAttribute("data-state");
  }
}

/** 入力エラーを項目に結び付け、入力中の検証を除き該当項目へ移動する。 */
export function showFieldError(
  input: HTMLInputElement | HTMLSelectElement,
  error: HTMLElement,
  message = "",
  focus = true,
): void {
  error.textContent = message;
  error.hidden = message === "";
  if (message) {
    input.setAttribute("aria-invalid", "true");
    if (focus) {
      input.focus();
    }
  } else {
    input.removeAttribute("aria-invalid");
  }
}

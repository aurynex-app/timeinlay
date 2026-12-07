/** 初回設定の案内と、利用者が選んだ完了操作を扱う。 */

import { element, showStatus } from "./controls.js";

/** 初回設定から既存画面へ移動し、明示的な完了を保存する操作。 */
interface OnboardingActions {
  openCatalog(): void;
  openSettings(): void;
  openHistory(): void;
  complete(): Promise<void>;
}

/** 各設定画面への導線を提供し、利用者の完了操作を保存する。 */
export class OnboardingView {
  private readonly view = element("setup-view", HTMLElement);
  private readonly completion = element("complete-setup", HTMLButtonElement);
  private readonly completionStatus = element("setup-complete-status", HTMLParagraphElement);
  private completing = false;

  /** 既存画面への移動と、この画面からの明示操作を結び付ける。 */
  constructor(private readonly actions: OnboardingActions) {
    element("setup-open-catalog", HTMLButtonElement).addEventListener("click", () => actions.openCatalog());
    element("setup-open-settings", HTMLButtonElement).addEventListener("click", () => actions.openSettings());
    element("setup-open-history", HTMLButtonElement).addEventListener("click", () => actions.openHistory());
    this.completion.addEventListener("click", () => void this.finish());
  }

  /** 接続状態にかかわらず、完了の保存結果を通知する。 */
  private async finish(): Promise<void> {
    if (this.completing || this.view.hidden) {
      return;
    }
    const hadFocus = document.activeElement === this.completion;
    this.completing = true;
    this.completion.disabled = true;
    showStatus(this.completionStatus, "初回設定の完了を保存しています。");
    try {
      await this.actions.complete();
      showStatus(this.completionStatus, "初回設定を完了しました。");
    } catch {
      showStatus(this.completionStatus, "初回設定の完了を保存できませんでした。もう一度お試しください。", true);
    } finally {
      this.completing = false;
      this.completion.disabled = false;
      if (hadFocus && !this.view.hidden && document.activeElement === document.body) {
        this.completion.focus();
      }
    }
  }
}

/** ログイン時の起動をOSに照会し、明示操作で登録または解除を行う。 */

import { element, showStatus } from "./controls.js";
import { invoke } from "./ipc.js";

/** 登録の有無と、利用できない環境を区別して受け取る。 */
async function readRegistration(): Promise<boolean | null> {
  const value = await invoke("get_login_startup");
  if (value === null || typeof value === "boolean") {
    return value;
  }
  throw new Error("ログイン時起動の登録状態を確認できませんでした。");
}

/** OSで確認された状態と、処理中の照会または更新を保持する。 */
export class LoginStartupView {
  private readonly settings = element("settings-view", HTMLElement);
  private readonly section = element("login-startup", HTMLElement);
  private readonly state = element("login-startup-state", HTMLParagraphElement);
  private readonly toggle = element("toggle-login-startup", HTMLButtonElement);
  private readonly refresh = element("refresh-login-startup", HTMLButtonElement);
  private readonly status = element("login-startup-status", HTMLParagraphElement);
  private registration?: boolean | null;
  private pending?: Promise<void>;
  private visit = 0;

  /** 登録変更と状態の再照会を、それぞれ専用のボタンに結び付ける。 */
  constructor() {
    this.toggle.addEventListener("click", () => void this.change());
    this.refresh.addEventListener("click", () => void this.load());
  }

  /** 設定を開き直したときや更新ボタンを押したときに、OSの現在値を照会する。 */
  async load(): Promise<void> {
    const visit = ++this.visit;
    while (this.pending) {
      await this.pending;
    }
    if (this.visit !== visit || this.settings.hidden) {
      return;
    }
    await this.run(async () => {
      showStatus(this.status, "登録状態を確認しています。");
      try {
        const state = await readRegistration();
        if (this.visit === visit && !this.settings.hidden) {
          this.registration = state;
          showStatus(this.status, "");
        }
      } catch {
        if (this.visit === visit && !this.settings.hidden) {
          this.registration = undefined;
          showStatus(this.status, "登録状態を確認できませんでした。「登録状態を更新」で再試行してください。", true);
        }
      }
    });
  }

  /** 現在の登録状態と逆の操作を依頼し、失敗時はOSの状態を読み直す。 */
  private async change(): Promise<void> {
    if (this.pending || this.settings.hidden || typeof this.registration !== "boolean") {
      return;
    }
    const enabled = !this.registration;
    await this.run(async () => {
      showStatus(this.status, enabled ? "ログイン時の起動を登録しています。" : "起動の登録を解除しています。");
      try {
        const state = await invoke("set_login_startup", { enabled });
        if (typeof state !== "boolean") {
          throw new Error("ログイン時起動の変更結果を確認できませんでした。");
        }
        this.registration = state;
        if (state === enabled) {
          showStatus(this.status, enabled ? "ログイン時の起動を登録しました。" : "起動の登録を解除しました。");
        } else {
          showStatus(this.status, "登録状態を変更できませんでした。現在の登録状態を確認してください。", true);
        }
      } catch {
        try {
          this.registration = await readRegistration();
          showStatus(this.status, "変更結果を確認できませんでした。現在の登録状態を確認してください。", true);
        } catch {
          this.registration = undefined;
          showStatus(this.status, "登録状態を確認できませんでした。「登録状態を更新」で再試行してください。", true);
        }
      }
    });
  }

  /** 読み取りと変更を重ねず、処理後は操作していたボタンか更新ボタンへ戻す。 */
  private run(action: () => Promise<void>): Promise<void> {
    const focus = document.activeElement;
    this.pending = Promise.resolve().then(action).finally(() => {
      this.pending = undefined;
      this.render();
      if (!this.settings.hidden && document.activeElement === document.body
        && (focus === this.toggle || focus === this.refresh)) {
        (focus === this.toggle && !this.toggle.hidden ? this.toggle : this.refresh).focus();
      }
    });
    this.render();
    return this.pending;
  }

  /** 確認できた状態だけを表示し、変更できる場合に操作を提示する。 */
  private render(): void {
    const busy = this.pending !== undefined;
    const stateLabels = {
      registered: "登録済み", unregistered: "未登録", unsupported: "利用できません",
      checking: "確認中", unavailable: "確認できません",
    };
    const state = this.registration === true ? "registered"
      : this.registration === false ? "unregistered"
      : this.registration === null ? "unsupported"
      : busy ? "checking" : "unavailable";
    if (this.state.textContent !== stateLabels[state]) {
      this.state.textContent = stateLabels[state];
    }
    this.toggle.hidden = typeof this.registration !== "boolean";
    this.toggle.disabled = busy || this.toggle.hidden;
    this.toggle.textContent = this.registration === true ? "登録を解除" : "登録する";
    this.refresh.disabled = busy;
    this.section.setAttribute("aria-busy", String(busy));
  }
}

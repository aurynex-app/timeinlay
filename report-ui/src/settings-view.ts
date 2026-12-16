/** 保存済みの集計タイムゾーンと、自動計測で使う無操作のしきい値を編集する。 */

import { element, showFieldError, showStatus } from "./controls.js";
import { invoke, isRecord } from "./ipc.js";
import { LoginStartupView } from "./login-startup.js";
import { systemTimeZone, type ReportView } from "./report-view.js";

/** 端末の保存設定と、現在の計測元で変更できる無操作のしきい値。 */
interface ApplicationSettings {
  readonly time_zone: string;
  readonly idle_threshold_seconds: number | null;
}

const maxIdleSeconds = 2_147_483;
const invalidZone = "集計タイムゾーンを正しく指定してください。";
const invalidIdle = "無操作の閾値は1秒以上2,147,483秒以下で指定してください。";

/** 秒で指定するしきい値の範囲と整数条件を検査する。 */
function isIdleThreshold(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 1 && value <= maxIdleSeconds;
}

/** IPCが返した保存済みの値を、画面に適用する前に検査する。 */
function isApplicationSettings(value: unknown): value is ApplicationSettings {
  return isRecord(value) && typeof value.time_zone === "string" && value.time_zone.length > 0
    && (value.idle_threshold_seconds === null || isIdleThreshold(value.idle_threshold_seconds));
}

/** 保存の確定と別に設定フォームの編集中の値を保持する。 */
export class SettingsView {
  private readonly view = element("settings-view", HTMLElement);
  private readonly form = element("application-settings-form", HTMLFormElement);
  private readonly fields = element("settings-fields", HTMLFieldSetElement);
  private readonly zone = element("settings-time-zone", HTMLInputElement);
  private readonly zoneError = element("settings-zone-error", HTMLParagraphElement);
  private readonly idleSection = element("settings-windows-idle", HTMLElement);
  private readonly idle = element("settings-idle-threshold", HTMLInputElement);
  private readonly idleError = element("settings-idle-error", HTMLParagraphElement);
  private readonly refresh = element("refresh-settings", HTMLButtonElement);
  private readonly save = element("save-settings", HTMLButtonElement);
  private readonly status = element("settings-status", HTMLParagraphElement);
  private readonly startup = new LoginStartupView();
  private saved?: ApplicationSettings;
  private pending?: Promise<void>;
  private visit = 0;

  /** 入力、更新、保存の操作を登録する。 */
  constructor(private readonly report: ReportView) {
    this.form.addEventListener("submit", (event) => {
      event.preventDefault();
      void this.submit();
    });
    this.refresh.addEventListener("click", () => void this.load());
    this.zone.addEventListener("input", () => showFieldError(this.zone, this.zoneError));
    this.idle.addEventListener("input", () => showFieldError(this.idle, this.idleError));
  }

  /** 設定の操作が進行中なら、記録画面が保存済みの値を読む前にその終了を待てるようにする。 */
  pendingOperation(): Promise<void> | undefined {
    return this.pending?.catch(() => undefined);
  }

  /** 設定を開き直したときは、保存済みの最新値を読み込む。 */
  async load(): Promise<void> {
    if (this.view.hidden) {
      return;
    }
    void this.startup.load();
    const visit = ++this.visit;
    while (this.pending) {
      await this.pending.catch(() => undefined);
    }
    if (this.visit !== visit || this.view.hidden) {
      return;
    }
    try {
      await this.run(async () => {
        showStatus(this.status, "設定を読み込んでいます。");
        await this.report.waitForPending();
        const settings = await invoke("get_application_settings", { initial_time_zone: systemTimeZone() });
        if (this.visit !== visit || this.view.hidden) {
          return;
        }
        if (!isApplicationSettings(settings)) {
          throw new Error("保存済みの設定を確認できませんでした。");
        }
        this.applySettings(settings, true);
        showStatus(this.status, "");
      });
    } catch {
      if (this.visit === visit) {
        showStatus(this.status, "設定を読み込めませんでした。「更新」で再試行してください。", true);
      }
    }
  }

  /** 未保存の編集を必要に応じて保ち、対応している入力だけを表示する。 */
  private applySettings(settings: ApplicationSettings, keepDraft: boolean): void {
    const previous = this.saved;
    if (!keepDraft || !previous || this.zone.value === previous.time_zone) {
      this.zone.value = settings.time_zone;
      showFieldError(this.zone, this.zoneError);
    }
    const seconds = settings.idle_threshold_seconds;
    if (seconds === null || !keepDraft || previous?.idle_threshold_seconds == null
      || this.idle.value === String(previous.idle_threshold_seconds)) {
      this.idle.value = seconds === null ? "" : String(seconds);
      showFieldError(this.idle, this.idleError);
    }
    this.idleSection.hidden = seconds === null;
    this.idle.required = seconds !== null;
    this.saved = settings;
  }

  /** 入力を検査し、確定した設定を返した場合だけフォームと集計へ反映する。 */
  private async submit(): Promise<void> {
    if (this.pending || !this.saved) {
      return;
    }
    const timeZone = this.zone.value.trim();
    const idle = this.saved.idle_threshold_seconds === null ? null : this.idle.valueAsNumber;
    showFieldError(this.zone, this.zoneError);
    showFieldError(this.idle, this.idleError);
    showStatus(this.status, "");
    if (timeZone === "") {
      showFieldError(this.zone, this.zoneError, invalidZone);
      return;
    }
    if (idle !== null && !isIdleThreshold(idle)) {
      showFieldError(this.idle, this.idleError, invalidIdle);
      return;
    }
    try {
      await this.run(async () => {
        showStatus(this.status, "設定を保存しています。");
        const saved = await this.report.saveSettings(async () => {
          const value = await invoke("save_application_settings", {
            input: { time_zone: timeZone, idle_threshold_seconds: idle },
          });
          if (!isApplicationSettings(value)) {
            throw new Error("設定の保存結果を確認できませんでした。");
          }
          return value;
        });
        this.applySettings(saved, false);
        showStatus(this.status, "設定を保存しました。");
      });
    } catch (error) {
      showStatus(this.status, "");
      if (error === invalidZone) {
        showFieldError(this.zone, this.zoneError, invalidZone);
      } else if (error === invalidIdle && idle !== null) {
        showFieldError(this.idle, this.idleError, invalidIdle);
      } else {
        showStatus(this.status, "設定を保存できませんでした。入力を確認して再試行してください。", true);
      }
    }
  }

  /** 処理中は重複した要求を防ぎ、完了後にフォームの操作を戻す。 */
  private run(action: () => Promise<void>): Promise<void> {
    this.pending = Promise.resolve().then(action).finally(() => {
      this.pending = undefined;
      this.updateControls();
    });
    this.updateControls();
    return this.pending;
  }

  /** 保存済みの設定が確認できたときに、入力と保存を有効にする。 */
  private updateControls(): void {
    const busy = this.pending !== undefined;
    this.fields.disabled = busy || this.saved === undefined;
    this.save.disabled = this.fields.disabled;
    this.refresh.disabled = busy;
    this.form.setAttribute("aria-busy", String(busy));
  }
}

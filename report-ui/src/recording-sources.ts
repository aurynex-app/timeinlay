/** 初回設定と設定画面で共通の計測元を案内し、接続状態と準備状況を照会する。 */

import { element, showStatus } from "./controls.js";
import { invoke, isRecord } from "./ipc.js";
import { recordingStatusLabel } from "./recording-status.js";

/** Tauriが返す、計測元の案内を出し分けるための実行環境。 */
export type RecordingPlatform = "windows" | "macos" | "other";

const sources = ["vscode", "chrome", "terminal"] as const;
const setupChanges = new EventTarget();
const terminalDiagnoses = ["ready", "restricted", "rejected", "unavailable"] as const;
type TerminalScriptDiagnosis = typeof terminalDiagnoses[number];

/** 個別に接続や計測の状態を確認できる計測元。 */
type RecordingSource = typeof sources[number];
type MacSetupAction = "accessibility" | "shared_observer" | "terminal_observer" | "vscode_tool";

/** アプリに準備された連携ツールとシェルの接続手順。 */
interface RecordingSetup {
  vscode_available: boolean;
  chrome_available: boolean;
  terminal_available: boolean;
  chrome_registered: boolean | null;
  terminal_enabled: boolean | null;
  terminal_reconnecting: boolean;
  terminal_profile_registered: boolean | null;
  terminal_script_diagnosis: TerminalScriptDiagnosis | null;
  terminal_command: string | null;
}

/** 共通テンプレートから用途に対応する要素を取り出す。 */
function sourceElement<T extends HTMLElement>(
  content: DocumentFragment, name: string, type: { new (): T },
): T {
  const node = content.querySelector(`[data-${name}]`);
  if (!(node instanceof type)) {
    throw new Error("計測元の表示を初期化できませんでした。");
  }
  return node;
}

/** 照会に失敗した場合も既存の計測状態を表示できるよう、準備状況を個別に検証する。 */
function parseSetup(value: unknown): RecordingSetup | undefined {
  if (!isRecord(value)) {
    return undefined;
  }
  const {
    vscode_available, chrome_available, terminal_available, chrome_registered,
    terminal_enabled, terminal_reconnecting, terminal_profile_registered, terminal_script_diagnosis, terminal_command,
  } = value;
  const terminalScriptDiagnosis = terminal_script_diagnosis === null ? null
    : terminalDiagnoses.find((diagnosis) => diagnosis === terminal_script_diagnosis);
  if (typeof vscode_available !== "boolean" || typeof chrome_available !== "boolean"
    || typeof terminal_available !== "boolean" || (chrome_registered !== null && typeof chrome_registered !== "boolean")
    || (terminal_enabled !== null && typeof terminal_enabled !== "boolean")
    || typeof terminal_reconnecting !== "boolean"
    || (terminal_command !== null && typeof terminal_command !== "string")
    || terminalScriptDiagnosis === undefined
    || (terminal_profile_registered !== null && typeof terminal_profile_registered !== "boolean")) {
    return undefined;
  }
  return {
    vscode_available, chrome_available, terminal_available, chrome_registered,
    terminal_enabled, terminal_reconnecting, terminal_profile_registered,
    terminal_script_diagnosis: terminalScriptDiagnosis, terminal_command,
  };
}

/** 利用者に提示できる操作エラーと、IPC固有の失敗に使う案内を選ぶ。 */
function operationError(error: unknown, fallback: string): string {
  return typeof error === "string" && error.length > 0 ? error : fallback;
}

/** 画面ごとに計測元を表示し、設定操作と確認を完了した画面にだけ応答を反映する。 */
export class RecordingSourcesView {
  private readonly list: HTMLUListElement;
  private readonly unavailable: HTMLParagraphElement;
  private readonly statuses: Record<RecordingSource, HTMLParagraphElement>;
  private readonly controls: HTMLDivElement;
  private readonly refreshButton: HTMLButtonElement;
  private readonly terminal: HTMLHeadingElement;
  private readonly platformGuides: NodeListOf<HTMLElement>;
  private readonly terminalPreferenceStatus: HTMLParagraphElement;
  private readonly terminalProfileStatus: HTMLParagraphElement;
  private readonly terminalScriptStatus: HTMLParagraphElement;
  private readonly chromeId: HTMLInputElement;
  private readonly registerButton: HTMLButtonElement;
  private readonly chromeMessage: HTMLParagraphElement;
  private readonly terminalButton: HTMLButtonElement;
  private readonly terminalPermission: HTMLButtonElement;
  private readonly terminalMessage: HTMLParagraphElement;
  private readonly terminalCommandRow: HTMLLabelElement;
  private readonly terminalCommand: HTMLInputElement;
  private platform?: RecordingPlatform;
  private setup?: RecordingSetup;
  private visit = 0;
  private request?: Promise<unknown>;
  private chromePending = false;
  private terminalPending = false;
  private permissionPending = false;

  /** 共通の案内を配置し、この画面で実行する設定操作を登録する。 */
  constructor(container: HTMLElement, private readonly screen: HTMLElement) {
    const template = element("recording-sources-template", HTMLTemplateElement);
    const content = document.importNode(template.content, true);
    this.list = sourceElement(content, "source-list", HTMLUListElement);
    this.unavailable = sourceElement(content, "source-unavailable", HTMLParagraphElement);
    this.statuses = {
      vscode: sourceElement(content, "vscode-status", HTMLParagraphElement),
      chrome: sourceElement(content, "chrome-status", HTMLParagraphElement),
      terminal: sourceElement(content, "terminal-status", HTMLParagraphElement),
    };
    this.controls = sourceElement(content, "source-controls", HTMLDivElement);
    this.refreshButton = sourceElement(content, "refresh-recording-sources", HTMLButtonElement);
    this.terminal = sourceElement(content, "terminal-source", HTMLHeadingElement);
    this.platformGuides = content.querySelectorAll<HTMLElement>("[data-platform]");
    this.prepareMacGuides(content);
    this.terminalPreferenceStatus = sourceElement(content, "terminal-preference-status", HTMLParagraphElement);
    this.terminalProfileStatus = sourceElement(content, "terminal-profile-status", HTMLParagraphElement);
    this.terminalScriptStatus = sourceElement(content, "terminal-script-status", HTMLParagraphElement);
    const chromeForm = sourceElement(content, "chrome-registration", HTMLFormElement);
    this.chromeId = sourceElement(content, "chrome-id", HTMLInputElement);
    this.registerButton = sourceElement(content, "register-chrome", HTMLButtonElement);
    this.chromeMessage = sourceElement(content, "chrome-message", HTMLParagraphElement);
    this.terminalButton = sourceElement(content, "start-terminal", HTMLButtonElement);
    this.terminalPermission = sourceElement(content, "terminal-permission", HTMLButtonElement);
    this.terminalMessage = sourceElement(content, "terminal-message", HTMLParagraphElement);
    this.terminalCommandRow = sourceElement(content, "terminal-command-row", HTMLLabelElement);
    this.terminalCommand = sourceElement(content, "terminal-command", HTMLInputElement);
    container.replaceChildren(content);
    this.refreshButton.addEventListener("click", () => void this.refresh());
    chromeForm.addEventListener("submit", (event) => {
      event.preventDefault();
      void this.registerChrome();
    });
    this.terminalButton.addEventListener("click", () => void this.toggleTerminal());
    this.terminalPermission.addEventListener("click", () => void this.requestTerminalPermission());
    setupChanges.addEventListener("change", () => void this.refresh());
  }

  /** VS Code 経由の観測は macOS が Visual Studio Code 本体の許可を判定する。 */
  private prepareMacGuides(content: DocumentFragment): void {
    this.bindMacAction(
      sourceElement(content, "vscode-accessibility", HTMLButtonElement),
      sourceElement(content, "vscode-mac-message", HTMLParagraphElement),
      "accessibility",
    );
    const template = element("mac-permission-template", HTMLTemplateElement);
    content.querySelectorAll<HTMLElement>("[data-mac-permission]").forEach((panel) => {
      const observer = panel.dataset.macPermission;
      if (observer !== "shared_observer" && observer !== "terminal_observer") {
        throw new Error("アクセス許可の案内を初期化できませんでした。");
      }
      const guide = document.importNode(template.content, true);
      const message = sourceElement(guide, "mac-message", HTMLParagraphElement);
      this.bindMacAction(sourceElement(guide, "open-accessibility", HTMLButtonElement), message, "accessibility");
      this.bindMacAction(sourceElement(guide, "show-observer", HTMLButtonElement), message, observer);
      panel.append(guide);
    });
    this.bindMacAction(
      sourceElement(content, "show-vscode-tool", HTMLButtonElement),
      sourceElement(content, "vscode-tool-message", HTMLParagraphElement),
      "vscode_tool",
    );
  }

  /** 設定や Finder を開くだけで、許可の変更は利用者がシステム設定で行う。 */
  private bindMacAction(button: HTMLButtonElement, message: HTMLParagraphElement, action: MacSetupAction): void {
    button.addEventListener("click", async () => {
      if (this.platform !== "macos" || this.screen.hidden || button.disabled) {
        return;
      }
      button.disabled = true;
      showStatus(message, "");
      try {
        await invoke("open_macos_setup", { action });
      } catch (error) {
        showStatus(message, operationError(error, "システム設定または Finder を開けませんでした。"), true);
      } finally {
        button.disabled = false;
      }
    });
  }

  /** 現在のOSに対応する手順に切り替え、3件の状態を読み直す。 */
  async load(platform: RecordingPlatform | undefined): Promise<void> {
    this.platform = platform;
    const supported = platform === "windows" || platform === "macos";
    this.list.hidden = !supported;
    this.controls.hidden = !supported;
    this.unavailable.hidden = supported;
    this.platformGuides.forEach((guide) => {
      guide.hidden = guide.dataset.platform !== platform;
    });
    this.terminalPreferenceStatus.hidden = true;
    this.terminalProfileStatus.hidden = true;
    this.terminalScriptStatus.hidden = true;
    if (supported) {
      this.terminal.textContent = platform === "windows" ? "Windows Terminal・PowerShell" : "macOS 標準ターミナル";
      await this.refresh();
      return;
    }
    this.visit += 1;
    showStatus(this.unavailable, platform === "other"
      ? "この環境では計測元を利用できません。記録画面で手動記録を追加できます。"
      : "この環境の計測元を確認できませんでした。");
  }

  /** 計測状態と準備状況を並行して照会し、最後に表示された画面だけを更新する。 */
  private async refresh(): Promise<void> {
    if (this.screen.hidden || (this.platform !== "windows" && this.platform !== "macos")) {
      return;
    }
    const visit = ++this.visit;
    const hadFocus = document.activeElement === this.refreshButton;
    this.refreshButton.disabled = true;
    for (const source of sources) {
      showStatus(this.statuses[source], "確認中");
    }
    while (this.request) {
      await this.request;
    }
    if (visit !== this.visit || this.screen.hidden) {
      return;
    }
    const setupRequest = invoke("get_recording_setup").then(parseSetup, () => undefined);
    const request = Promise.all(sources.map((source) => this.readStatus(source, setupRequest, visit)));
    this.request = request;
    try {
      await request;
      if (visit === this.visit && !this.screen.hidden) {
        this.setup = (await setupRequest) ?? this.setup;
        this.renderControls();
      }
    } finally {
      this.request = undefined;
      if (visit === this.visit) {
        this.refreshButton.disabled = false;
        if (hadFocus && !this.screen.hidden && document.activeElement === document.body) {
          this.refreshButton.focus();
        }
      }
    }
  }

  /** 既存の計測状態を優先し、未接続時に不足している設定を案内する。 */
  private async readStatus(
    source: RecordingSource, setupRequest: Promise<RecordingSetup | undefined>, visit: number,
  ): Promise<void> {
    const [status, setup] = await Promise.all([
      invoke("get_recording_status", { source }).then((value) => ({ value, failed: false }), () => ({ value: undefined, failed: true })),
      setupRequest,
    ]);
    if (visit === this.visit && !this.screen.hidden) {
      const kind = isRecord(status.value) ? status.value.kind : undefined;
      let label = recordingStatusLabel(status.value);
      let failed = status.failed;
      if (source === "vscode" && kind === "permission_denied" && this.platform === "macos") {
        label = "計測停止中。「アクセシビリティ」で Visual Studio Code の許可を確認してください。";
        failed = true;
      }
      if (kind === "not_connected" && setup) {
        if (!setup[`${source}_available`]) {
          label = "計測ツールが見つかりません";
        } else if (source === "chrome" && setup.chrome_registered === false) {
          label = "計測ホスト未登録";
        } else if (source === "chrome" && setup.chrome_registered === null) {
          label = "計測ホストの登録状況を確認できません";
          failed = true;
        } else if (source === "terminal" && setup.terminal_enabled === null) {
          label = "連携設定を確認できません";
          failed = true;
        } else if (source === "terminal" && setup.terminal_enabled === false) {
          label = "連携オフ";
        }
      }
      if (source === "terminal" && setup?.terminal_reconnecting
        && (kind === "not_connected" || kind === "connection_error")) {
        label = "連携の再接続待ち";
      }
      showStatus(this.statuses[source], label, failed);
    }
  }

  /** 利用できるボタンと、起動中のターミナルの接続コマンドを表示する。 */
  private renderControls(): void {
    this.registerButton.disabled = this.chromePending || !this.setup?.chrome_available;
    const enablement = this.setup?.terminal_enabled;
    this.terminalButton.disabled = this.terminalPending || !this.setup
      || (!this.setup.terminal_available && enablement === false);
    this.terminalButton.textContent = enablement === null ? "ターミナル連携の設定をリセット"
      : enablement ? "ターミナル連携を無効にする" : "ターミナル連携を有効にする";
    this.terminalPermission.disabled = this.permissionPending || !this.setup?.terminal_available;
    this.terminalCommand.value = this.setup?.terminal_command ?? "";
    this.terminalCommandRow.hidden = this.terminalCommand.value === "";
    this.terminalPreferenceStatus.hidden = enablement !== null;
    if (!this.terminalPreferenceStatus.hidden) {
      showStatus(this.terminalPreferenceStatus,
        "ターミナル連携の設定を読み取れません。リセットしてから連携を有効にし直してください。", true);
    }
    this.terminalProfileStatus.hidden = this.platform !== "windows" || enablement !== true;
    const diagnosis = this.setup?.terminal_script_diagnosis;
    this.terminalScriptStatus.hidden = this.platform !== "windows" || !this.setup?.terminal_available
      || diagnosis == null || diagnosis === "ready";
    if (!this.terminalScriptStatus.hidden) {
      const diagnosisMessage = diagnosis === "restricted"
        ? "Windows PowerShell の実行ポリシーが Restricted のため、接続スクリプトを実行できません。"
        : diagnosis === "rejected"
          ? "Windows PowerShell が接続スクリプトを実行できませんでした。実行ポリシーや署名の設定を確認してください。"
          : "Windows PowerShell の接続スクリプトを診断できませんでした。「更新」で再試行できます。";
      showStatus(this.terminalScriptStatus, diagnosisMessage, true);
    }
    if (!this.terminalProfileStatus.hidden) {
      const registered = this.setup?.terminal_profile_registered === true;
      showStatus(this.terminalProfileStatus, registered
        ? "TimeInlay PowerShell プロファイルを登録済みです。"
        : "専用プロファイルを確認できません。連携を有効にし直すと、登録をやり直せます。", !registered);
    }
  }

  /** 利用者が指定した拡張の登録を行い、設定結果と接続状態を更新する。 */
  private async registerChrome(): Promise<void> {
    if (this.registerButton.disabled) {
      return;
    }
    this.chromePending = true;
    this.renderControls();
    try {
      await invoke("register_chrome_host", { extension_id: this.chromeId.value.trim() });
      showStatus(this.chromeMessage, "計測ホストを登録しました。Chrome からプロジェクト計測を開始できます。");
      setupChanges.dispatchEvent(new Event("change"));
    } catch (error) {
      showStatus(this.chromeMessage, operationError(error, "Chrome の計測ホストを登録できませんでした。"), true);
    } finally {
      this.chromePending = false;
      this.renderControls();
    }
  }

  /** ターミナル連携の選択を保存し、プラットフォームに応じた次の操作を案内する。 */
  private async toggleTerminal(): Promise<void> {
    if (this.terminalButton.disabled || !this.setup) {
      return;
    }
    const resetting = this.setup.terminal_enabled === null;
    const stopping = this.setup.terminal_enabled !== false;
    this.terminalPending = true;
    this.renderControls();
    try {
      const command = await invoke(stopping ? "stop_terminal_recorder" : "start_terminal_recorder");
      if (!stopping && this.platform === "windows" && (typeof command !== "string" || command.length === 0)) {
        throw new Error("接続コマンドを確認できませんでした。");
      }
      this.setup = {
        ...this.setup,
        terminal_enabled: !stopping,
        terminal_reconnecting: false,
        terminal_profile_registered: this.platform === "windows" ? !stopping : null,
        terminal_command: !stopping && typeof command === "string" ? command : null,
      };
      this.renderControls();
      const cleanupWarning = stopping && typeof command === "string";
      showStatus(this.terminalMessage, cleanupWarning ? command : resetting
        ? "ターミナル連携の設定をリセットしました。必要に応じて連携を有効にしてください。" : stopping
        ? "ターミナル連携を無効にしました。" : this.platform === "windows"
          ? "新しいペインは TimeInlay PowerShell で開けます。開いているペインには接続コマンドを使います。"
          : "ターミナル連携を有効にしました。計測状態を確認してください。", cleanupWarning);
    } catch (error) {
      showStatus(this.terminalMessage, operationError(error, "ターミナル連携の設定を変更できませんでした。"), true);
    } finally {
      this.terminalPending = false;
      this.renderControls();
      setupChanges.dispatchEvent(new Event("change"));
    }
  }

  /** macOSの許可を明示的に求め、現在の設定状況を表示する。 */
  private async requestTerminalPermission(): Promise<void> {
    if (this.terminalPermission.disabled) {
      return;
    }
    this.permissionPending = true;
    this.renderControls();
    try {
      await invoke("request_terminal_automation");
      showStatus(this.terminalMessage, "標準ターミナルへのオートメーションが許可されています。");
      setupChanges.dispatchEvent(new Event("change"));
    } catch (error) {
      showStatus(this.terminalMessage, operationError(error, "オートメーションの許可を確認できませんでした。"), true);
    } finally {
      this.permissionPending = false;
      this.renderControls();
    }
  }
}

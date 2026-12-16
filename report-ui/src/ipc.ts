/** Tauriのコマンドと未検証の応答を受け取る境界をまとめる。 */

/** ローカル画面から呼び出すTauriのコマンド名。 */
type Command =
  | "get_setup_state"
  | "complete_setup"
  | "get_history"
  | "get_recording_status"
  | "get_recording_generation"
  | "get_recording_setup"
  | "open_macos_setup"
  | "register_chrome_host"
  | "start_terminal_recorder"
  | "stop_terminal_recorder"
  | "request_terminal_automation"
  | "check_manual_recording_order"
  | "save_recording"
  | "get_recording_revisions"
  | "change_recording_status"
  | "get_unassigned_history"
  | "assign_unassigned_recordings"
  | "get_report_options"
  | "get_report"
  | "get_report_day"
  | "get_report_details"
  | "save_csv"
  | "get_application_settings"
  | "save_application_settings"
  | "get_login_startup"
  | "set_login_startup"
  | "get_catalog"
  | "save_project"
  | "save_target_rule"
  | "remove_target_rule";

declare global {
  /** Tauriが読み込んだローカル画面から呼べるコマンドの境界。 */
  interface Window {
    readonly __TAURI__?: {
      readonly core: {
        invoke(command: Command, args?: Record<string, unknown>): Promise<unknown>;
      };
    };
  }
}

/** Tauriのコマンドを実行し、各画面が確認するための応答を返す。 */
export async function invoke(command: Command, args?: Record<string, unknown>): Promise<unknown> {
  const core = window.__TAURI__?.core;
  if (!core) {
    throw new Error("アプリとの接続を確認できませんでした。");
  }
  return core.invoke(command, args);
}

/** IPCの値からフィールドを検査できるオブジェクトを判定する。 */
export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** 秒まで整形された時間表示の形式を検査する。 */
export function isDuration(value: unknown): value is string {
  return typeof value === "string" && /^\d{2,}:[0-5]\d:[0-5]\d$/.test(value);
}

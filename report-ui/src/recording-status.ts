/** 計測状態と途中保存時点の経過時間を、記録画面を表示している間だけ照会する。 */

import { element } from "./controls.js";
import { invoke, isDuration, isRecord } from "./ipc.js";

const pollIntervalMs = 1_000;
const labels = {
  checking: "確認中",
  recording: "計測中",
  waiting: "待機中",
  outside: "対象外",
  idle: "無操作",
  not_connected: "未接続",
  locked: "画面ロック中",
  sleeping: "スリープ中",
  connection_error: "接続エラー",
  permission_denied: "権限の確認が必要です",
  vscode_window_unconfirmed: "VS Codeのウィンドウを照合できません。ステータスバーとTimeInlay項目を表示してください。",
  not_configured: "未設定",
  storage_error: "保存できないため計測を停止しました。",
  recovery_pending: "復旧待ち",
  unavailable: "状態を確認できません",
  unsupported: "この環境では利用できません",
};

/** 照会前の状態と、キャッシュに保存されている計測状態。 */
type RecordingStatus =
  | { kind: "recording"; elapsed: string }
  | { kind: Exclude<keyof typeof labels, "recording"> };

/** 未検証のIPC応答から、表示できる状態と経過時間だけを取り出す。 */
function parseStatus(value: unknown): RecordingStatus {
  if (isRecord(value)) {
    switch (value.kind) {
      case "recording":
        if (isDuration(value.elapsed)) {
          return { kind: "recording", elapsed: value.elapsed };
        }
        break;
      case "waiting":
      case "outside":
      case "idle":
      case "not_connected":
      case "locked":
      case "sleeping":
      case "connection_error":
      case "permission_denied":
      case "vscode_window_unconfirmed":
      case "not_configured":
      case "storage_error":
      case "recovery_pending":
      case "unavailable":
      case "unsupported":
        return { kind: value.kind };
    }
  }
  return { kind: "unavailable" };
}

/** 開始案内に表示する、経過時間を含まない計測状態の名称を返す。 */
export function recordingStatusLabel(value: unknown): string {
  return labels[parseStatus(value).kind];
}

/** 画面切替時に古い照会を失効させ、同時に一件だけポーリングする。 */
export class RecordingStatusView {
  private readonly screen = element("history-view", HTMLElement);
  private readonly report = element("report-view", HTMLElement);
  private readonly state = element("recording-status-state", HTMLParagraphElement);
  private readonly timerOutput = element("recording-status-timer", HTMLDListElement);
  private readonly elapsed = element("recording-status-elapsed", HTMLElement);
  private generation = 0;
  private visible = false;
  private pending = false;
  private timer?: number;

  /** ウィンドウの表示が変わったときにも、ポーリングを止めたり再開したりする。 */
  constructor(private readonly onRecordingsChecked: (generation: string) => void) {
    document.addEventListener("visibilitychange", () => this.updateVisibility());
  }

  /** 記録画面に入ったときは照会を始め、離れたときは次回の照会を取り消す。 */
  updateVisibility(): void {
    const visible = this.isVisible();
    if (visible === this.visible) {
      return;
    }
    this.visible = visible;
    this.generation += 1;
    window.clearTimeout(this.timer);
    this.timer = undefined;
    if (visible) {
      this.render({ kind: "checking" });
      void this.poll();
    }
  }

  /** 記録か集計を表示している間だけ、確定済み記録の変化を照会する。 */
  private isVisible(): boolean {
    return (!this.screen.hidden || !this.report.hidden) && document.visibilityState === "visible";
  }

  /** 応答が戻ってから次の照会を予約し、表示を離れる前の応答は破棄する。 */
  private async poll(): Promise<void> {
    if (this.pending || !this.visible || !this.isVisible()) {
      return;
    }
    const generation = this.generation;
    this.pending = true;
    let status: RecordingStatus | undefined;
    let recordings: unknown;
    try {
      const [checked, latest] = await Promise.allSettled([
        this.screen.hidden ? Promise.resolve(undefined) : invoke("get_recording_status"),
        invoke("get_recording_generation"),
      ]);
      status = checked.status === "fulfilled" ? parseStatus(checked.value) : { kind: "unavailable" };
      recordings = latest.status === "fulfilled" ? latest.value : undefined;
    } finally {
      this.pending = false;
    }
    if (!this.visible || !this.isVisible()) {
      return;
    }
    if (generation !== this.generation) {
      void this.poll();
      return;
    }
    if (status && !this.screen.hidden) {
      this.render(status);
    }
    if (typeof recordings === "string" && /^(?:empty|(?:legacy|generation):[0-9]+)$/.test(recordings)) {
      this.onRecordingsChecked(recordings);
    }
    this.timer = window.setTimeout(() => {
      if (generation === this.generation) {
        this.timer = undefined;
        void this.poll();
      }
    }, pollIntervalMs);
  }

  /** 状態が変わったときだけ通知し、経過時間は通知領域の外で更新する。 */
  private render(status: RecordingStatus): void {
    const label = labels[status.kind];
    if (this.state.textContent !== label) {
      this.state.textContent = label;
    }
    this.timerOutput.hidden = status.kind !== "recording";
    const elapsed = status.kind === "recording" ? status.elapsed : "";
    if (this.elapsed.textContent !== elapsed) {
      this.elapsed.textContent = elapsed;
    }
  }
}

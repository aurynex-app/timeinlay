/** 診断と案件計測の接続を一つに保ち、案件ホストとの合意後に限り実文書の識別子を送る。 */

import type { GoogleDocument } from "./google-document.js";
import type { Observation } from "./observation.js";

const hostName = "jp.timeinlay.chrome_trial";
const fixtureIds = new Set(["TimeInlay_Trial_Sheet_A", "TimeInlay_Trial_Sheet_B"]);
const maxDocumentIdBytes = 4096;
const nativePermission: chrome.permissions.Permissions = { permissions: ["nativeMessaging"] };

/** ツールバーの操作に対応する診断と案件計測の区分。 */
export type RecordingMode = "trial" | "catalog";

/** ツールバーに表示する接続状態と、終了時に受信した確定結果。 */
export type NativeRecordingState =
  | { kind: "permissionPending" | "permissionDenied" | "reloading" | "waiting" | "running" | "stopping" | "disconnected" }
  | { kind: "canceled" | "stopped" }
  | { kind: "result"; aRecords: number; bRecords: number };

/** ホストから届く照会要求、案件計測の応答と試行結果。 */
type HostMessage =
  | { kind: "sample"; sequence: number }
  | { kind: "catalog_ready" }
  | { kind: "catalog_stopped" }
  | { kind: "result"; aRecords: number; bRecords: number };

/** ネイティブホストに送る選択文書の識別結果と制御通知。 */
type NativeMessage =
  | { kind: "document"; sequence: number; service: GoogleDocument["service"]; document_id: string }
  | { kind: "outside" | "unavailable"; sequence: number }
  | { kind: "start_catalog"; wait_for_desktop?: true }
  | { kind: "invalidated" | "stop" };

/** ポートと計測区分を保持し、要求した案件計測の応答と最新の照会番号を確認する。 */
type Connection = {
  port: chrome.runtime.Port;
  mode: RecordingMode;
  waitForDesktop: boolean;
  phase: "waiting" | "running" | "stopping" | "result";
  catalogHandshake?: "requested" | "ready";
  lastSequence?: number;
};

/** 件数と照会番号に使える、桁落ちしない非負整数だけを許可する。 */
function isCount(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

/** ネイティブホストからのJSONを検証し、文字列や未知の項目を表示処理へ渡さない。 */
function parseHostMessage(value: unknown): HostMessage | undefined {
  if (typeof value !== "object" || value === null || !("kind" in value)) {
    return undefined;
  }
  const fieldCount = Object.keys(value).length;
  if (value.kind === "sample" && fieldCount === 2 &&
      "sequence" in value && isCount(value.sequence) && value.sequence > 0) {
    return { kind: "sample", sequence: value.sequence };
  }
  if (value.kind === "result" && fieldCount === 3 &&
      "a_records" in value && isCount(value.a_records) && "b_records" in value && isCount(value.b_records)) {
    return { kind: "result", aRecords: value.a_records, bRecords: value.b_records };
  }
  if (value.kind === "catalog_ready" && fieldCount === 1) {
    return { kind: value.kind };
  }
  if (value.kind === "catalog_stopped" && fieldCount === 1) {
    return { kind: value.kind };
  }
  return undefined;
}

/** 診断は架空のシートに限定し、案件計測にも種別と長さ制限内のIDだけを渡す。 */
function sampleReply(mode: RecordingMode, sequence: number, observation: Observation): NativeMessage {
  if (observation.kind !== "document") {
    return { kind: observation.kind, sequence };
  }
  const { document } = observation;
  if (mode === "trial" && (document.service !== "sheets" || !fixtureIds.has(document.documentId))) {
    return { kind: "outside", sequence };
  }
  if (document.documentId.length > maxDocumentIdBytes) {
    return { kind: "unavailable", sequence };
  }
  return { kind: "document", sequence, service: document.service, document_id: document.documentId };
}

/** ツールバーで選んだ計測区分に限り接続し、状態を確認した一つのポートだけに応答する。 */
export class NativeRecording {
  private connection?: Connection;
  private permissionPending = false;

  /** 権限、通信、前面の照会、固定文言の表示に必要な操作を保持する。 */
  constructor(
    private readonly permissions: Pick<typeof chrome.permissions, "contains" | "request">,
    private readonly runtime: Partial<Pick<typeof chrome.runtime, "connectNative">> & Pick<typeof chrome.runtime, "lastError">,
    private readonly sample: (deliver: (observation: Observation) => void) => Promise<void>,
    private readonly show: (mode: RecordingMode, state: NativeRecordingState) => void,
    private readonly reloadAfterPermission: (mode: RecordingMode) => Promise<void>,
  ) {}

  /** 明示操作で接続し、停止を受け付けた場合は起動設定の呼び出し元へ知らせる。 */
  async toggle(mode: RecordingMode): Promise<boolean> {
    const current = this.connection;
    if (current) {
      if (current.mode === mode && (current.phase === "waiting" || current.phase === "running")) {
        this.stop(current);
        return true;
      }
      return false;
    }
    if (this.permissionPending) {
      return false;
    }
    this.permissionPending = true;
    let reloading = false;
    try {
      const requested = this.permissions.request(nativePermission);
      this.show(mode, { kind: "permissionPending" });
      if (!await requested) {
        this.show(mode, { kind: "permissionDenied" });
        return false;
      }
      if (typeof this.runtime.connectNative === "function") {
        this.connect(mode);
      } else {
        this.show(mode, { kind: "reloading" });
        await this.reloadAfterPermission(mode);
        reloading = true;
      }
    } catch {
      this.show(mode, { kind: "disconnected" });
    } finally {
      this.permissionPending = reloading;
    }
    return false;
  }

  /** Chrome起動時は既にある権限だけを使い、利用者への確認なしに一度だけ接続する。 */
  startCatalogAtStartup(): Promise<void> {
    return this.startGranted("catalog", true);
  }

  /** 再読み込みの前に利用者が選んだ計測だけを、付与済みの権限で引き継ぐ。 */
  resumeAfterPermission(mode: RecordingMode): Promise<void> {
    return this.startGranted(mode, false);
  }

  /** 権限の再確認と接続をまとめ、同じワーカーで開始要求を重ねない。 */
  private async startGranted(mode: RecordingMode, waitForDesktop: boolean): Promise<void> {
    if (this.connection || this.permissionPending) {
      return;
    }
    this.permissionPending = true;
    try {
      if (await this.permissions.contains(nativePermission)) {
        this.connect(mode, waitForDesktop);
      }
    } catch {
      this.show(mode, { kind: "disconnected" });
    } finally {
      this.permissionPending = false;
    }
  }

  /** 許可済みの呼び出しに、計測区分ごとのハンドシェイクを割り当てる。 */
  private connect(mode: RecordingMode, waitForDesktop = false): void {
    if (typeof this.runtime.connectNative !== "function") {
      this.show(mode, { kind: "disconnected" });
      return;
    }
    const port = this.runtime.connectNative(hostName);
    const connection: Connection = { port, mode, waitForDesktop, phase: "waiting" };
    this.connection = connection;
    port.onMessage.addListener((value: unknown) => { this.receive(connection, value); });
    port.onDisconnect.addListener(() => {
      // Chromeのエラー詳細を画面やログに出さない。
      void this.runtime.lastError;
      this.disconnected(connection);
    });
    this.show(mode, { kind: "waiting" });
  }

  /** 計測中のホストに選択や読み込みの境界だけを伝える。 */
  invalidate(): void {
    const current = this.connection;
    if (current?.phase === "running") {
      this.post(current, { kind: "invalidated" });
    }
  }

  /** 案件開始の要求前なら切断し、開始要求後はホストに確定を依頼する。 */
  private stop(connection: Connection): void {
    if (connection.mode === "catalog" && connection.catalogHandshake === undefined) {
      connection.phase = "result";
      this.show("catalog", { kind: "canceled" });
      connection.port.disconnect();
      this.disconnected(connection);
      return;
    }
    connection.phase = "stopping";
    this.show(connection.mode, { kind: "stopping" });
    this.post(connection, { kind: "stop" });
  }

  /** 接続中の区分に応じて確定結果と照会を処理し、停止後の照会結果を破棄する。 */
  private receive(connection: Connection, value: unknown): void {
    const message = parseHostMessage(value);
    if (this.connection !== connection || connection.phase === "result" || !message) {
      return;
    }
    if (message.kind === "result") {
      if (connection.mode === "trial") {
        connection.phase = "result";
        this.show("trial", message);
      }
      return;
    }
    if (message.kind === "catalog_ready") {
      if (connection.catalogHandshake === "requested") {
        connection.catalogHandshake = "ready";
        if (connection.phase === "waiting") {
          connection.phase = "running";
          this.show("catalog", { kind: "running" });
        }
      }
      return;
    }
    if (message.kind === "catalog_stopped") {
      if (connection.catalogHandshake === "ready" ||
          (connection.catalogHandshake === "requested" && connection.phase === "stopping")) {
        connection.phase = "result";
        this.show("catalog", { kind: "stopped" });
      }
      return;
    }
    if (connection.phase === "stopping") {
      return;
    }
    if (connection.mode === "catalog") {
      this.catalogSample(connection, message.sequence);
    } else {
      if (connection.phase === "waiting") {
        connection.phase = "running";
        this.show("trial", { kind: "running" });
      }
      this.replyToSample(connection, message.sequence);
    }
  }

  /** 最初の照会には開始要求だけを返し、合意後の新しい照会だけで文書を確認する。 */
  private catalogSample(connection: Connection, sequence: number): void {
    if (connection.catalogHandshake === undefined && sequence === 1) {
      connection.catalogHandshake = "requested";
      connection.lastSequence = sequence;
      this.post(connection, connection.waitForDesktop
        ? { kind: "start_catalog", wait_for_desktop: true }
        : { kind: "start_catalog" });
      return;
    }
    if (connection.catalogHandshake === "ready" && connection.lastSequence !== undefined &&
        sequence > connection.lastSequence) {
      connection.lastSequence = sequence;
      this.replyToSample(connection, sequence);
    }
  }

  /** ポート・状態・照会番号が現在の要求と一致するときだけ識別結果を返す。 */
  private replyToSample(connection: Connection, sequence: number): void {
    void this.sample((observation) => {
      if (this.connection === connection && connection.phase === "running" &&
          (connection.mode === "trial" || sequence === connection.lastSequence)) {
        this.post(connection, sampleReply(connection.mode, sequence, observation));
      }
    });
  }

  /** 送信エラーでポートが切れた場合は、以後の送信を止める。 */
  private post(connection: Connection, message: NativeMessage): void {
    try {
      connection.port.postMessage(message);
    } catch {
      this.disconnected(connection);
      connection.port.disconnect();
    }
  }

  /** 現在の接続を終了し、受信済みの結果はツールバーに残す。 */
  private disconnected(connection: Connection): void {
    if (this.connection !== connection) {
      return;
    }
    this.connection = undefined;
    if (connection.phase !== "result") {
      this.show(connection.mode, { kind: "disconnected" });
    }
  }
}

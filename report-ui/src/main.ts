/** 保存済みの初回設定から起動先を選び、各画面を切り替える。 */

import { CatalogView } from "./catalog.js";
import { element, showStatus } from "./controls.js";
import { HistoryView } from "./history.js";
import { invoke, isRecord } from "./ipc.js";
import { OnboardingView } from "./onboarding.js";
import { type RecordingPlatform, RecordingSourcesView } from "./recording-sources.js";
import { RecordingStatusView } from "./recording-status.js";
import { ReportView, systemTimeZone } from "./report-view.js";
import { SettingsView } from "./settings-view.js";
import { UnassignedView } from "./unassigned.js";

/** 初回設定の完了状態と、計測元の案内に使用できるOSを取り出す。 */
function readSetupState(value: unknown): { completed: boolean; platform: RecordingPlatform } {
  if (!isRecord(value) || typeof value.setup_completed !== "boolean"
    || typeof value.windows_vscode_supported !== "boolean") {
    throw new Error("初回設定の状態を確認できませんでした。");
  }
  const platform = value.platform;
  const fallbackPlatform = value.windows_vscode_supported ? "windows" : "other";
  return {
    completed: value.setup_completed,
    platform: platform === "windows" || platform === "macos" || platform === "other"
      ? platform
      : fallbackPlatform,
  };
}

/** 起動先を読み取り、操作で選んだ画面と見出しへ移動する。 */
function setupNavigation(
  history: HistoryView, catalog: CatalogView, unassigned: UnassignedView, report: ReportView, settings: SettingsView,
): void {
  const navigation = element("app-navigation", HTMLElement);
  const setupButton = element("show-setup", HTMLButtonElement);
  const startupStatus = element("startup-status", HTMLParagraphElement);
  const retryStartup = element("retry-startup", HTMLButtonElement);
  const recordingStatus = new RecordingStatusView((generation) => {
    history.recordingsChecked(generation);
    report.recordingsChecked(generation);
  });
  const setupSources = new RecordingSourcesView(
    element("setup-recording-sources", HTMLElement), element("setup-view", HTMLElement),
  );
  const settingsSources = new RecordingSourcesView(
    element("settings-recording-sources", HTMLElement), element("settings-view", HTMLElement),
  );
  const settingsSourcesHeading = element("settings-recording-sources-heading", HTMLHeadingElement);
  let currentScreen: string | undefined;
  let platform: RecordingPlatform | undefined;
  let setupCompleted = false;
  new OnboardingView({
    openCatalog: () => showScreen("catalog"),
    openSettings: () => showScreen("settings"),
    openHistory: () => showScreen("history"),
    complete: async () => {
      const state = readSetupState(await invoke("complete_setup", { initial_time_zone: systemTimeZone() }));
      if (!state.completed) {
        throw new Error("初回設定の完了を確認できませんでした。");
      }
      applySetupState(state);
      if (currentScreen === "setup") {
        showScreen("history");
      }
    },
  });
  const screens = [
    { name: "setup", load: () => setupSources.load(platform) },
    { name: "history", load: () => history.load(pendingTimeZone()) },
    { name: "unassigned", load: () => unassigned.load(pendingTimeZone()) },
    { name: "report", load: () => report.load() },
    { name: "catalog", load: () => catalog.load() },
    {
      name: "settings",
      load: () => {
        void settingsSources.load(platform);
        return settings.load();
      },
    },
  ].map((screen) => ({
    ...screen,
    button: element(`show-${screen.name}`, HTMLButtonElement),
    view: element(`${screen.name}-view`, HTMLElement),
  }));

  /** 記録の時刻を読む前に、設定または集計から進行中のタイムゾーン保存があれば待つ。 */
  function pendingTimeZone(): Promise<void> | undefined {
    const setting = settings.pendingOperation();
    const reportSave = report.pendingTimeZoneSave();
    if (setting && reportSave) {
      return Promise.all([setting, reportSave]).then(() => undefined);
    }
    return setting ?? reportSave;
  }

  /** 選んだ画面を表示し、指定があれば移動先の項目にフォーカスする。 */
  function showScreen(name: string, focusTarget?: HTMLElement): void {
    const next = screens.find((screen) => screen.name === name);
    if (!next || name === currentScreen) {
      return;
    }
    currentScreen = name;
    for (const { name: candidate, button, view } of screens) {
      const selected = candidate === name;
      view.hidden = !selected;
      if (selected) {
        button.setAttribute("aria-current", "page");
      } else {
        button.removeAttribute("aria-current");
      }
    }
    recordingStatus.updateVisibility();
    const heading = next.view.querySelector("h1");
    if (heading) {
      document.title = `${heading.textContent} | TimeInlay`;
    }
    (focusTarget ?? heading)?.focus();
    void next.load();
  }

  /** 確認済みの完了は以後の照会で戻さず、再試行の案内を閉じる。 */
  function applySetupState(state: ReturnType<typeof readSetupState>): void {
    setupCompleted ||= state.completed;
    if (platform !== state.platform) {
      platform = state.platform;
      if (currentScreen === "settings") {
        void settingsSources.load(platform);
      }
    }
    setupButton.hidden = setupCompleted;
    startupStatus.hidden = true;
    retryStartup.hidden = true;
  }

  /** 起動先を確認する。確認が失敗した場合も、各画面と再試行へ移動できるようにする。 */
  async function loadStartup(): Promise<void> {
    retryStartup.disabled = true;
    startupStatus.hidden = false;
    showStatus(startupStatus, "初回設定の状態を確認しています。");
    try {
      applySetupState(readSetupState(await invoke("get_setup_state")));
    } catch {
      if (!setupCompleted) {
        setupButton.hidden = false;
        retryStartup.hidden = false;
        showStatus(startupStatus, "初回設定の状態を確認できませんでした。", true);
      }
    } finally {
      retryStartup.disabled = false;
      navigation.hidden = false;
    }

    if (!currentScreen || (currentScreen === "setup" && setupCompleted)) {
      showScreen(setupCompleted ? "history" : "setup");
    } else if (currentScreen === "setup") {
      void setupSources.load(platform);
    }
  }

  for (const screen of screens) {
    screen.button.addEventListener("click", () => showScreen(screen.name));
  }
  element("show-recording-source-settings", HTMLButtonElement).addEventListener(
    "click", () => showScreen("settings", settingsSourcesHeading),
  );
  retryStartup.addEventListener("click", () => void loadStartup());
  void loadStartup();
}

const history = new HistoryView();
const unassigned = new UnassignedView(() => history.invalidateAssignments());
const report = new ReportView();
setupNavigation(history, new CatalogView(), unassigned, report, new SettingsView(report));

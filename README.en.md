# TimeInlay

[日本語](README.md) · **English** · [Changelog](CHANGELOG.md#english)

[![MIT License](https://img.shields.io/badge/License-MIT-146153)](LICENSE)
[![macOS and Windows 11](https://img.shields.io/badge/Platform-macOS%20%7C%20Windows%2011-365f86)](#install-the-desktop-app)
[![Rust 1.89 or later](https://img.shields.io/badge/Rust-1.89%2B-a24520)](#build-from-source)
[![Tauri v2](https://img.shields.io/badge/Tauri-v2-117281)](#build-from-source)

TimeInlay is an open-source desktop app for **macOS and Windows 11** that tracks time by project as you work in VS Code, Chrome, or a terminal.

Add your website folder to a project called *Website*, then connect VS Code. When you edit a file in that folder, TimeInlay logs the time under *Website* without a manual timer. You can include work in Google Docs, Sheets, Slides, and a terminal in the same project.

Your [records stay on your device](#privacy-and-data-storage). No TimeInlay account or server is required. TimeInlay is available under the [MIT License](LICENSE).

**The app and extensions currently use Japanese.** This guide includes the Japanese labels you'll see on screen alongside the English instructions.

![TimeInlay's November calendar showing 106 hours, 45 minutes, and 31 seconds of work across 22 days](assets/screenshots/monthly-report.png)

In **集計** (Reports), select a green day to [see when you worked](#review-totals-and-export-a-csv). All screenshots use fictional data.

| Where are you starting? | Next step |
|---|---|
| I downloaded a v0.1.4 extension | [Build the desktop app](#build-from-source). Both extensions need it. |
| I cloned the repository | [Build the app and extensions](#build-from-source) |
| I have a DMG or Windows installer | [Install the desktop app](#install-the-desktop-app) |
| I just opened TimeInlay | [Create a project and choose what to track](#create-a-project-and-choose-what-to-track) |
| I added a file, folder, or document | Connect [VS Code](#vs-code), [Chrome](#chrome), or [a terminal](#terminal). On a Mac, [set up permissions](#macos-permissions) first. |
| I use Codex in VS Code | [Track prompt writing and time spent waiting for a response](#codex-in-vs-code) |
| I'm connected but my total hasn't changed | [Check your first entry](#check-your-first-entry) or [troubleshoot tracking](#troubleshooting) |
| I want to review my hours | [Edit entries and export a CSV](#entries-and-csv-export) |
| I want to start automatically or quit | [Manage startup and tracking](#settings-and-quitting) |
| I want to help with the project | [Report an issue or contribute](#contributing) |

## Build from source

**Version 0.1.4 includes the source code and the VS Code and Chrome extensions.** Build the desktop app locally. Use **`release-app`** if you already have the extensions or only use a terminal. Use **`release`** to build the app and both extensions together. If you already built the app, [skip to installation](#install-the-desktop-app).

- **Both platforms** require Rust 1.89 or later, Cargo, Node.js 22 or later, npm, and the [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/). SQLite is bundled.
- **macOS** requires the Xcode Command Line Tools, including `make`, `xcrun`, and the Swift compiler.
- **Windows 11** requires the MSVC Build Tools. Run the commands in a **Developer Command Prompt** so that `nmake` is available.

Download and extract the [v0.1.4 source ZIP](https://github.com/aurynex-app/timeinlay/archive/f1cc24bf9c1a7dfc45e4ca996665bb7eab271a90.zip) to match the extensions. To work with the latest code, clone the repository instead.

```sh
git clone https://github.com/aurynex-app/timeinlay.git
cd timeinlay
```

Run the command for your platform in the folder containing `Makefile.mac` and `Makefile.windows`.

| Goal | macOS | Windows 11 |
|---|---|---|
| Build the app and both extensions | `make -f Makefile.mac release` | `nmake /f Makefile.windows release` |
| Build only the desktop app | `make -f Makefile.mac release-app` | `nmake /f Makefile.windows release-app` |
| Build both extensions | `make -f Makefile.mac release-extensions` | `nmake /f Makefile.windows release-extensions` |
| Run the app in development | `make -f Makefile.mac report` | `nmake /f Makefile.windows report` |

The desktop packages are under `target/<rust-target>/release/bundle/`. Use the `host` value from `rustc -vV` for `<rust-target>`. On Apple silicon, for example, the app is at `target/aarch64-apple-darwin/release/bundle/macos/TimeInlay.app`.

| Package | Where to find it |
|---|---|
| macOS app and disk image | `macos/TimeInlay.app` and `dmg/` inside the bundle directory |
| Windows installer | `nsis/` inside the bundle directory |
| VS Code extension | `target/release-extensions/TimeInlay-VSCode-<version>.vsix` |
| Chrome extension | `target/release-extensions/TimeInlay-Chrome-<version>.zip` |

By default, local macOS builds use an ad hoc signature and skip notarization. Local Windows builds are unsigned. See the [development guide](DEVELOPMENT.md) and [platform test coverage](DEVELOPMENT.md#実装と確認の範囲) (both in Japanese).

## Install the desktop app

You need the desktop app for all three integrations. VS Code also needs the `.vsix` file, and Chrome needs the `.zip` file. The app includes the terminal tools.

### macOS

1. If TimeInlay is running, choose **TimeInlayを終了** (Quit TimeInlay) from its menu bar icon before replacing it.
2. Open the DMG, drag `TimeInlay.app` into **Applications**, then eject the DMG. If you have the `.app` file already, copy it directly into **Applications**.
3. Open **TimeInlay** from Applications in Finder. You can also use Spotlight next time.

### Windows 11

1. Run the TimeInlay setup `.exe` and follow the installer. The default location is `%LOCALAPPDATA%\TimeInlay`.
2. Open **TimeInlay** from the Start menu.

## Create a project and choose what to track

On first launch, click **初回設定を完了** (Finish setup) to open **記録** (Records). Leave TimeInlay running while you work. You can close its window.

A **project** groups your time. A **target** is a file, folder, or document whose time belongs to that project. You can add multiple targets to one project.

1. Open **プロジェクト・計測対象** (Projects and targets) and click **新規プロジェクト** (New project).
2. Enter a name such as *Website* in **プロジェクト名**. Keep **自動計測を有効にする** (Enable automatic tracking) checked and click **プロジェクトを保存** (Save project).
3. Click **対象を追加** (Add target). Use the table below to choose **対象の種類** (Target type) and enter the matching path or ID.
4. Click **対象を保存** (Save target). Check that the item appears under **計測対象** (Targets).

| What to track | Target type in TimeInlay | What to enter |
|---|---|---|
| A VS Code folder and its subfolders | **VS Code のフォルダー** | Absolute path to the folder |
| One file in VS Code | **VS Code のファイル** | Absolute path including the filename |
| A Google document in Chrome | **Chrome の Google 文書** | Google service and [document ID](#chrome) |
| Terminal work | **ターミナルの作業フォルダー** | Absolute path to the working directory |

For example, use `/Users/taro/work/site` on macOS or `C:\work\site` on Windows. Replace the example with the full path on your computer.

> **Tracking a whole folder in VS Code?** The form defaults to a single file. Switch to **VS Code のフォルダー** before saving.

<details>
<summary>View a screenshot of three targets in the Website project</summary>

![The Website project (サイト制作) with automatic tracking enabled for a VS Code folder, a terminal working directory, and a Google spreadsheet](assets/screenshots/projects.png)

</details>

On macOS, set up the permissions below. On Windows, go straight to [VS Code](#vs-code), [Chrome](#chrome), or [Terminal](#terminal).

## macOS permissions

### For VS Code

1. Open **System Settings → Privacy & Security → Accessibility**. To open it from TimeInlay, go to **設定** (Settings) → **計測元** (Tracking sources) → **VS Code の連携手順** (VS Code setup) and click **アクセシビリティを開く** (Open Accessibility).
2. Turn on **Visual Studio Code**. If it isn't listed, click **+** and choose **Visual Studio Code** from Applications. This permission applies to the entire VS Code app. Review [Apple's guidance on Accessibility access](https://support.apple.com/guide/mac-help/mh43185/mac) and grant it only if you trust the app.
3. If you're already connected, return to a file in your registered folder. Wait about a second, click inside the editor, and work for a few seconds.

macOS checks the permission for Visual Studio Code because it launches the tracking helper. Even if you previously added `timeinlay-chrome-macos-observer`, check the **Visual Studio Code** switch.

### For Chrome and Terminal

Repeat these steps for each integration you plan to use.

1. In TimeInlay, open **初回設定** (Initial setup) or **設定 → 計測元** (Settings → Tracking sources). Expand the integration's **連携手順** (Setup instructions).
2. Click **1. アクセシビリティを開く** (Open Accessibility). Leave System Settings open and return to TimeInlay.
3. Click **2. 許可するファイルを Finder で表示** (Show the file in Finder). Finder opens with the correct helper selected.
4. Drag the selected file into the Accessibility list and turn it on. If it's already listed, make sure its switch is on.

<details>
<summary>If you can't drag the file into the list</summary>

Click **+** in **System Settings → Privacy & Security → Accessibility**. Press **Command + Shift + G** and enter `/Applications/TimeInlay.app/Contents/MacOS/` if you used the default installation location. Add the helper for your integration.

| Integration | File |
|---|---|
| Chrome | `timeinlay-chrome-macos-observer` |
| Apple's Terminal app | `timeinlay-terminal-macos-observer` |

</details>

## VS Code

Use the desktop version of VS Code 1.100 or later with local files and folders. On macOS, [grant Accessibility access to Visual Studio Code](#for-vs-code) first.

1. In VS Code, open **Extensions → … → Install from VSIX…** and select `TimeInlay-VSCode-<version>.vsix`. If you built it yourself, look in `target/release-extensions/`. Skip this step if the extension is installed.
2. Click the clock icon in the Activity Bar or **TimeInlay** in the status bar. Click **接続する** (Connect).
3. If prompted, choose the app or executable below. If the panel already says **接続済み** (Connected), you're ready to [check your first entry](#check-your-first-entry).
   - **macOS** — Select **TimeInlay.app** from the suggestions. If it's elsewhere, choose **別の場所から選ぶ…** (Choose another location). If the file picker opens directly, select `TimeInlay.app` itself.
   - **Windows 11** — Choose `timeinlay-prototype.exe` in the installation folder. The default path is `%LOCALAPPDATA%\TimeInlay\timeinlay-prototype.exe`.

Connect each VS Code window you work in. TimeInlay remembers your selection after a successful connection. To change it, disconnect and click **計測ツールを選び直す** (Choose tracking tool again).

### Codex in VS Code

**Codex tracking is off by default**, even when VS Code is connected. On macOS, both the TimeInlay app and its VS Code extension must be **version 0.1.4 or later**. After upgrading, save your work, restart both apps, and reconnect.

1. Open a single local folder in VS Code. It must be a [registered VS Code folder](#create-a-project-and-choose-what-to-track) or one of its subfolders. Enable automatic tracking for that project.
2. Open the official Codex extension (`openai.chatgpt`) in that window. In TimeInlay's clock panel, click **Codex の計測をオンにする** (Enable Codex tracking).
3. Click the Codex prompt box and start typing. TimeInlay counts the time you spend composing a prompt, even before you send it. It doesn't save prompt or response text in your work records.
4. After sending, keep the same chat in the foreground. Check **TimeInlay** in the VS Code status bar.

| Status bar label | What it means |
|---|---|
| **Codex 確認待ち** | TimeInlay is waiting to identify the chat. Open just one registered folder and click the prompt box. |
| **Codex 操作待ち** | TimeInlay is waiting for input. Click the prompt box and start typing. |
| **Codex 計測中** | TimeInlay is counting time spent interacting with Codex. |
| **生成待ちを計測中** | TimeInlay is counting time while Codex generates a response. The usual idle timeout is suspended while that chat stays in the foreground. |

Switching to another app or locking the screen stops Codex tracking. The usual idle timeout applies again when generation finishes. The standalone Codex app, other chat tools, multi-root workspaces, and remote sessions are outside the scope of this integration.

Finalized entries appear under **記録** (Records) with **VS Code** as the source. You can [add missed time manually](#add-or-edit-an-entry). To turn off Codex tracking on this computer, click **Codex の計測をオフにする** in the clock panel.

## Chrome

TimeInlay supports the editing pages of Google Docs, Sheets, and Slides in regular Chrome windows. It uses two different IDs.

| ID | Where to find it | Where to enter it |
|---|---|---|
| Document ID | In the document URL, between `/d/` and `/edit`. For `/d/abc123/edit`, copy `abc123`. | When [adding a target](#create-a-project-and-choose-what-to-track), select **Chrome の Google 文書**, choose the Google service, and fill in **文書 ID**. |
| Extension ID | On `chrome://extensions`, under **TimeInlay 文書診断** after loading the extension. | In TimeInlay, go to **設定 → 計測元 → Chrome の連携手順** (Settings → Tracking sources → Chrome setup) and fill in **Chrome 拡張機能の ID**. |

1. Extract `TimeInlay-Chrome-<version>.zip`. If you built it yourself, the ZIP is in `target/release-extensions/`.
2. Open `chrome://extensions`, turn on **Developer mode**, click **Load unpacked**, and select the extracted folder containing `manifest.json`.
3. On macOS, [grant the Chrome helper Accessibility access](#for-chrome-and-terminal). In TimeInlay's Chrome setup, enter the **extension ID** and click **計測ホストを登録** (Register tracking host).
4. Pin **TimeInlay 文書診断** to the Chrome toolbar. **Right-click** its icon and choose **プロジェクト計測を切り替える** (Toggle project tracking). When prompted, allow communication with native applications.
5. Reload the registered document's tab, work inside the document, then [check your first entry](#check-your-first-entry).

Tracking pauses when you move to the address bar or the browser's Find box. Interact with the document again to resume. Reload open document tabs after updating the extension. Incognito windows aren't supported.

## Terminal

Open **設定 → 計測元 → ターミナルの連携手順** (Settings → Tracking sources → Terminal setup) and click **ターミナル連携を有効にする** (Enable terminal integration). TimeInlay remembers the setting between launches.

- **macOS** — [Grant the Terminal helper Accessibility access](#for-chrome-and-terminal) and open Apple's Terminal app. Return to TimeInlay, click **オートメーションの許可を確認** (Check Automation permission), and approve the request.
- **Windows 11** — Open a new tab or pane in Windows Terminal using the **TimeInlay PowerShell** profile. If the profile is missing, save your work, close all Windows Terminal windows, and reopen Windows Terminal.

Change to your registered working directory, work in the active tab or pane, then [check your first entry](#check-your-first-entry).

<details>
<summary>Connect an existing PowerShell pane in Windows Terminal</summary>

In a pane that uses PSReadLine, run the command shown under **PowerShell で実行するコマンド** (Command to run in PowerShell). The setup screen shows whether scripts can run. You can connect up to eight panes. Run the same script with `-Disconnect` to disconnect an individual pane. Connected panes that stay open reconnect when you restart TimeInlay.

</details>

## Check your first entry

**接続済み** (Connected) means the extension can communicate with TimeInlay. Tracking starts when you interact with a registered target in the foreground and the required permissions are in place.

1. In VS Code, for example, open a file in your registered folder. Wait about a second, click inside the editor, and work for a few seconds.
2. Leave that window in front and stop interacting with it for about six seconds. With the default settings, TimeInlay finalizes the entry after five seconds of inactivity.
3. In TimeInlay, open **記録 → 確定済み** (Records → Finalized). Look for the project name, source, and duration.

<details>
<summary>View a screenshot of the running timer and finalized entries</summary>

![Records showing elapsed time at the last checkpoint above finalized entries from VS Code, Chrome, and Terminal](assets/screenshots/records.png)

</details>

Even with multiple integrations connected, automatic tracking counts only one foreground target at a time. Locking the screen or putting the computer to sleep stops tracking. After you return, tracking resumes on your next interaction.

## Troubleshooting

Open **記録 → 計測元の設定** (Records → Tracking source settings) to see the status and setup steps for each integration. After making changes, click **計測状態を更新** (Refresh tracking status).

| Symptom or label | What to check |
|---|---|
| No clock icon in VS Code | Open Extensions in a local desktop window and check that TimeInlay is enabled. You can also connect from **TimeInlay** in the status bar. |
| File editing counts but Codex time doesn't | Check [Codex tracking](#codex-in-vs-code). Open one registered folder in the window, then type in the Codex prompt box. |
| VS Code still shows old instructions after an update | Save your work. In that window, press **F1** and run `Developer: Reload Window`. On macOS, **Command + Shift + P** also opens the Command Palette. |
| **未接続** (Disconnected) or **接続エラー** (Connection error) | Start TimeInlay first and reconnect in the window you want to use. In VS Code, use **計測ツールを選び直す** to change the app or executable. |
| VS Code shows **権限を確認** (Check permissions) or **接続済み・計測停止中** (Connected, tracking paused) | On macOS, check [Accessibility for Visual Studio Code](#for-vs-code). If the status doesn't change, save your work, quit VS Code, reopen it, and reconnect. |
| Chrome or Terminal shows **権限を確認** | On macOS, check [which helper you added to Accessibility](#for-chrome-and-terminal). |
| **未設定** (Not configured) or **対象外** (Outside the target) | In **プロジェクト・計測対象**, check the target type, path or document ID, and the project's automatic tracking setting. |
| **表示を確認** (Check visibility) | In VS Code, show the status bar under **View → Appearance**. Right-click the bar and enable **TimeInlay のプロジェクト計測**. In Zen Mode, turn off `zenMode.hideStatusBar`. |
| **待機中** (Waiting), **操作待ち** (Waiting for input), or **無操作** (Idle) | Bring the registered file or document to the foreground and interact inside the editor or document. |
| Tracking is active but the list is empty | The top of **記録** shows elapsed time as of the last checkpoint. Stop interacting briefly, then look under **確定済み**. |
| The terminal settings can't be read | Under **設定 → 計測元**, click **ターミナル連携の設定をリセット** (Reset terminal integration settings), then enable the integration again. |
| A target belongs to multiple projects | An exact file match takes priority over a folder. For overlapping folders, the deepest match wins. For ties, check **未分類** (Unassigned) and review your targets. |

If you move the desktop app, update the VS Code tracking tool, Chrome native host, Windows Terminal profile, and login startup settings you use.

<details>
<summary>Save errors and 復旧待ち (Recovery pending)</summary>

If a save fails, tracking stops. Check the available disk space. The tracking helper retries automatically while it's running. After an unexpected exit, TimeInlay tries to recover the entry up to the last saved checkpoint the next time you open the app.

If TimeInlay can't finalize a record on exit, select **終了を取り消す** (Cancel quit) to return to the app. If you choose **途中データを残して終了** (Quit and keep partial data), time beyond the last saved checkpoint can't be recovered.

</details>

## Entries and CSV export

### Add or edit an entry

**記録** (Records) shows the newest entries first, 50 at a time. Click **さらに表示** (Show more) to load older entries.

- **Add time** with **手動記録を追加** (Add manual entry). Enter the start and end times and click **記録を保存** (Save entry). The project and target are optional. If you leave the project blank, the entry goes to **未分類** (Unassigned). Manual entries can overlap automatic ones.
- **Correct an entry** with **編集** (Edit). You can change the times and project. For manual entries, you can also change the target. **変更履歴** (Change history) shows the previous and new values and when they changed.
- **Recover an entry** after clicking **削除** (Delete) by opening **削除済み** (Deleted) and choosing **復元** (Restore). Confirming **完全削除** (Delete permanently) removes both the entry and its change history. **You can't undo permanent deletion.**

### Assign entries to a project

Open **未分類** (Unassigned) to see why TimeInlay couldn't identify a project. Expand a group, select the entries, choose a project, and click **振り分ける** (Assign). Selecting the whole group selects only the entries currently loaded.

If the working directory is unknown, TimeInlay groups entries only when it can confirm they came from the same terminal session. Assigning a project preserves the original times, target, and whether you recorded the entry manually or automatically.

Changing a target rule affects future tracking. To correct finalized entries, use **編集** or **未分類**.

### Review totals and export a CSV

1. Open **集計** (Reports), choose the start date, end date, and projects, then click **集計を更新** (Update report). The range includes the end date.
2. In **日別の実作業時間** (Daily time worked), select a green day to see when you worked. Changing the calendar month leaves the report period unchanged. Open **区間明細** (Interval details) to inspect the underlying entries.
3. Click **CSVを保存** (Save CSV) and choose a new filename. The CSV uses UTF-8 with a byte order mark (BOM) and includes time per project and total time worked.

<details>
<summary>View the daily timeline for November 26</summary>

![A timeline and a list of start and end times for five work sessions totaling 6 hours, 27 minutes, and 50 seconds on November 26](assets/screenshots/daily-timeline.png)

</details>

Suppose you worked on Project A from 10:00 to 10:30 and Project B from 10:15 to 10:45. Each project gets **30 minutes**. Total time worked is **45 minutes** because the overlapping 15 minutes count once. Unassigned entries are excluded from both totals.

<details>
<summary>Calendar colors, CSV labels, and time zones</summary>

- For a report spanning multiple months, the calendar opens on the month containing the end date. Use the arrows or the month and year selectors to navigate. Gray days have no work recorded. Dates shown as numbers only are outside the report period.
- Interval details load 50 entries at a time. In the CSV, **案件別工数** means time per project and **実作業時間** means total time worked.
- TimeInlay starts with your device's time zone and uses the same zone for entering times, change history, unassigned entries, reports, and CSV exports. When daylight saving time makes a local time occur twice, choose the earlier or later occurrence. If the time doesn't exist, enter another time.

</details>

## Settings and quitting

| Goal | What to do |
|---|---|
| Reopen the window | Click the TimeInlay icon in the macOS menu bar or Windows notification area and choose **画面を開く** (Open window). |
| Quit and stop tracking | Choose **TimeInlayを終了** (Quit TimeInlay) from the same menu. Closing the window leaves TimeInlay running in the background. |
| Start at login | Open **設定 → ログイン時に起動** (Settings → Start at login) and click **登録する** (Register). The app starts in the background at your next login. Click **登録を解除** (Unregister) to turn this off. |
| Reconnect VS Code automatically | After connecting once, enable **次回起動時の自動接続** (Connect automatically on next launch) in the clock panel. Use **接続を解除** (Disconnect) to end the current connection. |
| Reconnect Chrome automatically | Right-click the extension icon and select **起動時にプロジェクト計測を開始** (Start project tracking on launch). |
| Change the idle timeout | In **設定**, change **無操作のしきい値（秒）** (Idle threshold in seconds), click **設定を保存** (Save settings), and reconnect your integrations. |
| Change the time zone | In **設定**, save a time zone such as `Asia/Tokyo`. Applying a time zone in **集計** updates the same setting. |

Starting the app at login and reconnecting each extension are separate settings. During automatic connection, VS Code and Chrome wait up to 25 seconds for the app to start.

## Privacy and data storage

TimeInlay stores your settings and work records in a local SQLite database. It doesn't automatically send tracking data off your device. TimeInlay doesn't encrypt the database itself. On a shared computer, check who can access its folder.

| OS | Default database location |
|---|---|
| macOS | `~/Library/Application Support/com.timeinlay.report/timeinlay.sqlite3` |
| Windows 11 | `%LOCALAPPDATA%\com.timeinlay.report\timeinlay.sqlite3` |

| Source | What an entry can identify |
|---|---|
| VS Code | The absolute path to the file, including its name, even if you registered a whole folder |
| Codex in VS Code | The absolute path to the workspace folder |
| Chrome | The Google service and document ID |
| Terminal | The absolute path to the working directory, or a session identifier if the directory is unknown |

**Work records exclude** what you type, file and document contents, Codex prompts and responses, and terminal commands and output.

To match foreground activity to a target, TimeInlay may briefly inspect paths outside your registered folders. While VS Code is connected, it can check which input has focus and whether the Codex stop button is present to distinguish chat from editing. These checks can run even with Codex tracking off. In that case, the extension doesn't pass the Codex folder to the helper or count Codex time.

**Before sharing a CSV**, check the project names. Exports include those names, the reporting period, the time zone, and totals. They omit file paths and individual intervals.

See [Privacy and data handling](PRIVACY.md) (in Japanese) for permissions, local settings, and how to stop tracking or remove records.

### Limitations

TimeInlay has no built-in device sync, backup, migration, or CSV import. It supports Codex in VS Code on macOS and Windows 11. Windows 10 and earlier, other editors, Microsoft 365, desktop Office apps, and CLIP STUDIO PAINT are outside the supported scope.

## Contributing

Bug reports, feature requests, and documentation fixes are welcome. Use [GitHub Issues](https://github.com/aurynex-app/timeinlay/issues) for non-sensitive feedback. For a bug, include your OS, app and extension versions, steps to reproduce, and what you expected and observed. Use sample data. Keep real paths, document IDs, work records, credentials, and raw logs out of public posts.

**Report suspected vulnerabilities privately.** Follow the [security policy](SECURITY.md) (in Japanese). If GitHub offers [Report a vulnerability](https://docs.github.com/en/code-security/how-tos/report-and-fix-vulnerabilities/report-privately), use it. Otherwise, open an issue asking only for a private contact and wait before sharing details.

To contribute code, fork the repository, create a branch, and run the relevant checks from the repository root. Install `rustfmt` and Clippy for Rust checks.

| Checks | macOS | Windows 11 |
|---|---|---|
| Tracking and extensions | `make -f Makefile.mac check` | `nmake /f Makefile.windows check` |
| Desktop UI and Tauri | `make -f Makefile.mac report-check` | `nmake /f Makefile.windows report-check` |

Development and installed builds share the same database for your user account. Quit the running app before switching builds and use a test project for manual checks.

In your pull request, explain the change, how you tested it, and which environments you couldn't test. See the [contributing guide](CONTRIBUTING.md) and [test instructions](DEVELOPMENT.md#自動テストを実行する) (both in Japanese).

## License

Copyright (c) 2026 aurynex-app

The [MIT License](LICENSE) covers TimeInlay's original code, documentation, app icons (PNG and ICO), and the VS Code extension's clock icon (SVG). Include the copyright notice and license text when redistributing them.

Dependencies and the Windows installer template have their own licenses. See [third-party licenses and distribution notes](DEVELOPMENT.md#第三者のライセンスと配布時の確認事項) (in Japanese).

# TimeInlay changelog

[日本語](#日本語) · [English](#english)

## 日本語

### 未リリース

現在の[ビルドバージョン](src-tauri/tauri.conf.json)は `0.1.4` です。

- **macOS 対応** — Windows 11 に加えて、Mac でも VS Code、Chrome の Google ドキュメント・スプレッドシート・スライド、標準のターミナルで作業時間を記録できます。[Mac の権限設定](README.md#mac-の権限設定)を確認してください。
- **VS Code 内の Codex** — Mac でも指示の入力時間と、同じチャットを前面にしたまま応答を待つ時間を計測できるようになりました。初期設定はオフです。Mac では本体と TimeInlay の VS Code 拡張を両方とも `0.1.4` 以上に更新し、[時計パネルで計測をオンにします](README.md#codex-の入力と生成待ちを計測する)。
- **使い方ガイド** — [英語版 README](README.en.md) を追加しました。[日本語版](README.md)と英語版の両方に、プロジェクト設定、記録一覧、月間カレンダー、日別の作業時間帯の画面例を掲載しました。

## English

### Unreleased

The current [build version](src-tauri/tauri.conf.json) is `0.1.4`.

- **macOS support** — TimeInlay now tracks work on macOS as well as Windows 11. On a Mac, you can track VS Code, Google Docs, Sheets, and Slides in Chrome, and Apple's Terminal app. See [macOS permissions](README.en.md#macos-permissions).
- **Codex in VS Code** — On macOS, you can now count time spent writing prompts and waiting for a response while the same chat stays in the foreground. Tracking is off by default. On a Mac, update both the desktop app and the TimeInlay extension to `0.1.4` or later, then [enable tracking in the clock panel](README.en.md#codex-in-vs-code).
- **User guides** — Added an [English README](README.en.md). Both the English and [Japanese](README.md) guides now show project setup, recorded entries, the monthly calendar, and a daily timeline using sample data.

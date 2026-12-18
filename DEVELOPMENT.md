# TimeInlay 開発ガイド

[利用者向けのインストールと操作手順](README.md)に戻る

本体を起動するには **`report`**、VS Code 拡張を試すには **`debug`**、インストーラーと拡張をまとめて作るには **`release`** を使います。

- [開発環境を準備する](#開発環境を準備する)
- [本体と拡張を起動する](#本体と拡張を起動する)
- [配布物を作成する](#配布物を作成する)
- [自動テストを実行する](#自動テストを実行する)
- [VS Code で計測を試す](#vs-code-で計測を試す)
- [ロックと復帰を調べる](#ロックと復帰を調べる)
- [ターミナルを診断する](#ターミナルを診断する)
- [Chrome を診断する](#chrome-を診断する)
- [技術構成と検証状況](#技術構成と検証状況)

## 開発環境を準備する

リポジトリ直下の [Makefile.mac](Makefile.mac) と [Makefile.windows](Makefile.windows) に各処理をまとめています。以下のコマンドは、指定がなければこのディレクトリで実行します。

| 用途 | 必要なもの |
|---|---|
| 共通 | Rust 1.89 以上、Cargo、Node.js と npm。配布物を作る場合は Node.js 22 以上 |
| 本体 | [Tauri v2 の開発環境](https://v2.tauri.app/start/prerequisites/)。SQLite は Rust の依存関係に同梱 |
| macOS | Xcode Command Line Tools（`make`、`xcrun`、Swift コンパイラーを含む） |
| Windows 11 | MSVC Build Tools の Developer Command Prompt で `nmake` を実行 |
| VS Code 拡張の動作確認 | デスクトップ版 VS Code 1.100 以上と `code`（Windows は `code.cmd`） |
| 静的検査 | Rust の `rustfmt` と `clippy` |

Windows の Developer PowerShell でユーザーフォルダーの日本語が文字化けするときは、Developer Command Prompt で同じコマンドを実行してください。

## 本体と拡張を起動する

| 操作 | macOS | Windows 11 |
|---|---|---|
| アプリを起動 | `make -f Makefile.mac report` | `nmake /f Makefile.windows report` |
| アプリをビルド | `make -f Makefile.mac report-build` | `nmake /f Makefile.windows report-build` |
| 画面の型・静的検査 | `make -f Makefile.mac report-check` | `nmake /f Makefile.windows report-check` |
| 計測ツールと VS Code 拡張をビルド | `make -f Makefile.mac build` | `nmake /f Makefile.windows build` |
| ビルド後に開発用 VS Code を起動 | `make -f Makefile.mac debug` | `nmake /f Makefile.windows debug` |

`report` は画面の依存関係の取得、TypeScript と計測ツールのビルド、本体の起動までを行います。初回は「初回設定」、設定済みなら「記録」が開きます。

**開発版と配布版は同じユーザーの保存先を共有します。** 既に本体が起動中なら、常駐メニューの「TimeInlayを終了」を選んでから切り替えます。ウィンドウを閉じるだけでは常駐が続きます。

`debug` は `target/` 内に試験用の VS Code プロファイルを作成します。Mac で `code` が Cursor などを指す場合は、次のように VS Code の実行ファイルを指定します。

```sh
make -f Makefile.mac debug CODE='"/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"'
```

## 配布物を作成する

| 成果物 | macOS | Windows 11 |
|---|---|---|
| 本体と両拡張 | `make -f Makefile.mac release` | `nmake /f Makefile.windows release` |
| 本体のみ | `make -f Makefile.mac release-app` | `nmake /f Makefile.windows release-app` |
| 拡張のみ | `make -f Makefile.mac release-extensions` | `nmake /f Makefile.windows release-extensions` |

### 保存先

本体と同梱する計測ツールは、ビルドした OS と CPU 向けです。`rustc -vV` の `host` 欄が下表の `<Rustターゲット>` に入ります。バージョンは [tauri.conf.json](src-tauri/tauri.conf.json) の `version` を使います。

| 成果物 | 保存先 |
|---|---|
| macOS アプリ | `target/<Rustターゲット>/release/bundle/macos/TimeInlay.app` |
| macOS ディスクイメージ | `target/<Rustターゲット>/release/bundle/dmg/` |
| Windows 11 のユーザー別 NSIS インストーラー | `target/<Rustターゲット>/release/bundle/nsis/` |
| VS Code 拡張 | `target/release-extensions/TimeInlay-VSCode-<バージョン>.vsix` |
| Chrome 拡張 | `target/release-extensions/TimeInlay-Chrome-<バージョン>.zip` |

[配布スクリプト](tools/release/build.mjs)は、macOS で本体をビルドしてから、アプリを梱包する段階で計測ツールを追加します。Cargo が作る `build/timeinlay-prototype` ディレクトリと同名の実行ファイルの衝突を避けるためです。

[macOS の設定](src-tauri/tauri.release-macos.json)上の最低バージョンは 11.0 です。サポート範囲は実機で確認します。[Tauriの同梱バイナリ](https://v2.tauri.app/develop/sidecar/)

### 第三者のライセンスと配布時の確認事項

`release` は [TimeInlay の MIT ライセンス](LICENSE)を本体と両拡張に同梱します。本体と計測ツールの Rust 依存関係は、対象 OS・CPU と 2 つの `Cargo.lock` に合わせて[配布用の権利表示を生成](tools/release/third-party-notices.mjs)します。

| 配布物 | ライセンスの場所 |
|---|---|
| macOS | `TimeInlay.app/Contents/Resources/licenses/` |
| Windows | インストール先の `licenses` フォルダー |
| VS Code | VSIX 内の `extension/LICENSE.txt` |
| Chrome | ZIP 内の `LICENSE.txt` |

本体には `TimeInlay-MIT.txt` と `THIRD_PARTY_NOTICES.txt` が入ります。Windows 版には [NSIS テンプレート](src-tauri/windows/installer.nsi)の[著作権表示とライセンス](src-tauri/windows/LICENSE-TAURI-MIT)も `TAURI-NSIS-MIT.txt` として同梱します。

- 依存関係の更新時は、生成された `target/release-sidecars/THIRD_PARTY_NOTICES.txt` のバージョン、出典、許諾文を確認してください。原文がパッケージに含まれない場合は、[補足のライセンスと出典](tools/release/licenses/README.md)と生成処理を確認します。
- MPL 2.0 の依存ライブラリには、その版のソースを入手できる URL を掲載しています。ライブラリ自体に変更を加えた場合は、変更後のソースの提供方法も確認してください。[Mozilla の配布に関する FAQ](https://www.mozilla.org/en-US/MPL/2.0/FAQ/)
- 拡張機能や画面に外部のコード、フォント、画像などを新たに同梱するときは、個別に利用条件と必要な権利表示を確認してください。macOS 版の外部配布前には [objc2 の Apple SDK に関する注記](tools/release/licenses/objc2.txt)も確認してください。

### 署名と公開

- ローカルでは macOS はアドホック署名、Windows は署名なしで作成します。
- v0.1.4 では本体のソースコードを公開し、GitHub Releases に VS Code の VSIX と Chrome の ZIP を添付します。リリース本文に、対象のソースと各 OS の `release-app` の手順を日英で記載します。ローカル用の DMG や EXE は添付しません。
- 今後、本体の配布物を公開するときは macOS の Developer ID 署名と公証、Windows のコード署名を行う方針です。`TIMEINLAY_SIGNING_CONFIG` に [Tauriの署名設定](https://v2.tauri.app/reference/config/#bundleconfig)を含む追加設定ファイルを指定します。
- Windows で署名を指定すると、今回生成した NSIS インストーラーの埋め込み署名を Authenticode で検証します。有効な署名を確認した場合のみ成功します。
- macOS の公証はビルド後、DMG を公開する前に別途行います。
- 公開前に、ソースと配布物に実際の作業記録、認証情報、署名用の秘密鍵、開発者のホームディレクトリ名が残っていないことを確認します。配布ビルドでは Rust が埋め込むソースパスの一部を `/build/` 以下の表記に置き換えます。

導入方法は [README](README.md)、拡張の配布形式は [VS CodeのVSIX導入](https://code.visualstudio.com/docs/configure/extensions/extension-marketplace#_install-from-a-vsix) · [Chromeの展開済み拡張導入](https://developer.chrome.com/docs/extensions/get-started/tutorial/hello-world#load-unpacked) を参照してください。

## 自動テストを実行する

| 範囲 | macOS | Windows 11 |
|---|---|---|
| フォーマット・静的検査・テスト | `make -f Makefile.mac check` | `nmake /f Makefile.windows check` |
| 画面の型・静的検査 | `make -f Makefile.mac report-check` | `nmake /f Makefile.windows report-check` |
| 画面のカレンダー | `npm --prefix report-ui test` | `npm.cmd --prefix report-ui test` |
| 配布用の権利表示の生成 | `node --test tools/release/third-party-notices.test.mjs` | `node --test tools/release/third-party-notices.test.mjs` |

`check` は Rust のフォーマット検査・Clippy・テストと、両拡張の型検査とテストを行います。VS Code 拡張では Mac のアプリ選択も検証します。Windows 固有の実機テストは Windows で実行します。

画面と Tauri 側は `report-check` で別に検査します。初めてカレンダーのテストを実行するときは、先に `report-check` または `report-build` を実行し、画面の依存パッケージをインストールしてください。

| 確認したい動作 | 個別のテスト |
|---|---|
| ロック・スリープからの復帰を含む Rust のテスト | `cargo test --locked` |
| 強制終了時の途中保存と復旧 | `cargo test --locked --test process_recovery` |
| 計測元とプロジェクトの連携 | `cargo test --locked --test catalog_recording` |
| 対象ルールの判定 | `cargo test --locked --lib target_rules` |
| 記録の一覧・編集・削除・復元・振り分け | `cargo test --locked --lib recordings` |
| 設定の保存 | `cargo test --locked --lib report_preferences` |
| 無操作の判定 | `cargo test --locked --lib input_activity` |
| 集計と CSV | `cargo test --locked --lib report` |
| Windows の試作用パス照合 | `cargo test --locked windows_paths::tests` |
| VS Code 拡張の接続先選択と切り替え通知 | `npm --prefix extensions/vscode test` |

**復旧試験**では専用の DB と子プロセスを使い、強制終了前の最終保存時刻までの区間が元の ID で一度だけ確定することを確認します。

`cargo test --locked --lib report` で、日をまたぐAの6分にBの2分が重なる例を再現できます。日別の実作業時間は初日 `00:02:00`、翌日 `00:04:00` で、期間合計 `00:06:00` とプロジェクト別工数をCSVと照合します。

## VS Code で計測を試す

### 一時ファイル A・B を使う試験

`debug` で開発用ウィンドウを 1 つだけ開きます。観測にはウィンドウのフォーカスとアクティブエディターを使います。試験中は統合ターミナルなどのパネルを閉じておきます。

1. 開発用 VS Code のコマンドパレットで `TimeInlay: 試作計測を開始` を実行し、`target/debug/timeinlay-prototype`（Windows は `timeinlay-prototype.exe`）を選びます。試験ファイルとDBは端末の一時フォルダーに新規作成されます。
2. `TimeInlay: 試験ファイルを開く` で A を選び、表示から1秒ほど待ってからファイルを一度クリックし、前面のまま2秒ほど待ちます。Bでも同じ操作を行い、最後に C（対象外）を開いて1秒ほど待ちます。
3. `TimeInlay: 試作計測を終了` を実行し、通知された DB のパスを次のコマンドに入れます。

```sh
cargo run --locked -- list "<通知に表示されたDBのパス>"
```

**期待結果**は A と B が別 ID で各 1 行、C が 0 行です。試験用の SQLite には識別子と時刻を保存します。

- DB に隣接する `.lock` で同じ試験用 DB の二重計測を防ぎます。プロセスの終了時に使用権が解放され、`list` では計測中も確定済みの記録を参照できます。
- Windowsの試作では、同じ試験フォルダー内にあるファイル名の大文字・小文字違いを照合候補にし、Windowsが返した正規化済みパスで同一性を確認します。別名や別フォルダーへの移動には追随しません。
- Windowsではタブやフォーカスが変わると、その時点の照会を打ち切ります。同じタブにすぐ戻った場合も、次の対象確認と新しい入力から別の区間を始めます。

### 本体に登録したプロジェクトを使う試験

1. `report` で本体を起動します。「プロジェクト・計測対象」で試験用ファイルの絶対パスか親フォルダーを登録し、自動計測をオンにします。
2. 別のターミナルで `debug` を実行します。macOS では「アクセシビリティ」で Visual Studio Code を許可します。VS Code から起動した観測ツールの `AXIsProcessTrusted()` は、macOS が許可先と判定した `com.microsoft.VSCode` の状態を返します。
3. 開発用 VS Code で `TimeInlay: プロジェクトの計測を開始` を実行し、`target/debug/timeinlay-prototype`（Windows は拡張子 `.exe`）を選びます。Mac でインストール済みのアプリが候補に出たときは「別の場所から選ぶ…」から開発用のファイルを指定します。
4. 登録したファイルを前面にし、1 秒ほど待ってからエディター内でカーソルを何度か移動します。5 秒ほど操作してから `TimeInlay: プロジェクトの計測を終了` を実行し、本体の「記録」で計測元が VS Code の確定記録を確認します。

Mac の動作確認では、ファイルを開いたまま VS Code のサイドバーにフォーカスを移し、エディターを離れた後の時間が加算されないことも確認します。次にエディターへ戻り、入力を再開して別の区間が記録されるか確認してください。

「接続済み」のまま記録が作られないときは、[観測ツール](tools/macos-chrome-observation/main.swift) のエディターから `AXWebArea` までの深さとステータスバーの探索範囲を調べます。VS Code 1.150.0 の試験では 25 階層、作業画面の探索に 116 要素が必要でした。次に、画面ロックの確認を含む 1 回の照会が [Rust 側の応答期限](src/macos_observer.rs) に収まるかを確認します。診断には要素の件数や処理時間を使い、文書の内容や入力文字は記録しません。

`list-catalog-records` はプロジェクト用 DB を読み取り専用で開き、確定した記録 ID、プロジェクト ID、計測元、開始・終了時刻（UTC ミリ秒）を表示します。

macOS のターミナルで実行する場合

```sh
./target/debug/timeinlay-prototype list-catalog-records "$HOME/Library/Application Support/com.timeinlay.report/timeinlay.sqlite3"
```

Windows PowerShell で実行する場合

```powershell
.\target\debug\timeinlay-prototype.exe list-catalog-records (Join-Path $env:LOCALAPPDATA 'com.timeinlay.report\timeinlay.sqlite3')
```

### VS Code 内の Codex を使う試験

Mac の配布版は本体と TimeInlay 拡張の両方に 0.1.4 以上を使います。旧版から更新したら両アプリを再起動します。開発時は上のプロジェクト計測に接続し、[Codex の計測手順](README.md#codex-の入力と生成待ちを計測する)に沿って次の点を確認します。

1. 試験用に登録したローカルフォルダーを 1 つだけ開き、初期設定の `timeinlay.trackCodex` がオフのままでは Codex の操作が記録されないことを確認します。
2. 時計パネルで計測をオンにします。Codex の入力欄で新しく操作すると、送信前でもステータスバーが「Codex 計測中」になり、前面で生成中は「生成待ちを計測中」になります。生成中は通常の無操作時間を超えても区間が続くことを確認します。
3. 別アプリへ切り替えた時点で計測が止まり、元の区間が VS Code の作業として確定することを確認します。対象は作業フォルダーです。背面のファイル、指示や回答の本文が対象に含まれないことも確認します。
4. 再接続せずに計測をオフにし、登録ファイルの編集は引き続き計測できることを確認します。複数フォルダー、リモート接続、別のチャット、Codex 単独版は Codex の計測対象外です。

### フォーカスと対象の判定

- 複数ウィンドウでは各ウィンドウから計測に接続します。ステータスバーの TimeInlay 項目と操作中のエディターまたは Codex が前面の同じウィンドウにある場合に計測します。
- Windowsでは確認できた固定ドライブの通常ファイルを扱い、ドライブ文字の大小だけを同じものとして比較します。[VS Codeのファイルパス仕様](https://code.visualstudio.com/api/references/vscode-api#Uri)
- 対象の確認が途切れた場合は最後に確認できた時刻で閉じます。前面の Codex で生成を待っている間を除き、同じ対象で無操作を確認した場合は、最終操作から無操作の閾値（初期値5秒）までを計測します。確定済みの所属と対象は、プロジェクトやルールを編集しても更新しません。
- VS Codeの設定で `timeinlay.autoStart` を有効にすると、次のVS Code起動時に保存済みの計測ツールで接続を試みます。

前面のエディターで TimeInlay の項目を照合できないと、計測状態にステータスバーの案内が出ます。TimeInlayへ画面を切り替えても確認できます。

VS Codeの「表示」→「外観」でステータスバーを表示し、バーの右クリックメニューで「TimeInlay のプロジェクト計測」を表示してください。Zenモードでも使う場合は `zenMode.hideStatusBar` をオフにします。項目を照合できると案内が消え、その後の新しい操作から計測を再開します。 [VS Codeのレイアウト設定](https://code.visualstudio.com/docs/configure/custom-layout)

## ロックと復帰を調べる

| 操作 | macOS | Windows 11 |
|---|---|---|
| ローカルの GUI セッションで観測 | `make -f Makefile.mac observe` | `nmake /f Makefile.windows observe` |
| 観測ツールのビルドのみ | `make -f Makefile.mac observe-build` | `nmake /f Makefile.windows observe-build` |

1. 試験用 VS Code を前面にして画面をロックし、解除します。
2. 5 秒ほど操作せずに待ち、エディターで 1 回操作してログを確認します。
3. `Ctrl+C` で終了します。Windows で定期観測を 3 回で終える場合は `nmake /f Makefile.windows observe "OBSERVE_ARGS=--samples 3"` を使います。

macOS では通知の受信時刻、前面が VS Code かどうか、最終入力からの経過秒数が表示されます。Windows では前面アプリの区分、最終入力からの経過と、前面切替、ロック・解除、スリープ・復帰の通知が表示されます。

前面やロック解除を確認できないときや応答が途切れたときは、最後に確認できた時点で区間を閉じます。Windows では前面・セッション・電源の通知で照会中の対象を無効にし、ロックとスリープの両方が解除された後に対象と新しい入力を取り直します。

### 常駐とログイン時の起動

`report-build` で本体を作成し、起動中の本体を終了します。次のコマンドで、ログイン時の起動設定を変更せずにバックグラウンド起動を試せます。

| macOS | Windows 11 |
|---|---|
| `./target/debug/timeinlay-report --login-startup` | `.\target\debug\timeinlay-report.exe --login-startup` |

常駐中にTimeInlayを通常どおり開くと、既に起動している画面が再表示されます。

登録先はWindowsでは現在の利用者のRunキー、macOSでは利用者のLaunchAgentsです。実行ファイルを移動した場合は、新しい場所のTimeInlayを開いて登録できます。[WindowsのRunキー](https://learn.microsoft.com/windows/win32/setupapi/run-and-runonce-registry-keys) · [macOSのLaunchAgents](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html)

計測プロセスが画面ロック、スリープ、計測元との連携異常を検出すると、それぞれの状態を表示します。保存に失敗したときは「保存できないため計測を停止しました。」と表示します。

計測プロセスが動作中なら保存を自動で再試行し、停止時に確定できなかった区間を元のIDで保存します。保存が復旧した後は、対象と新しい操作を確認してから次の区間を計測します。

計測プロセスが異常終了して途中保存が残った場合、TimeInlayの次回起動時に、最後に保存できた時刻までを元のIDで確定します。

## ターミナルを診断する

### macOS の標準ターミナル

標準Terminalを前面にし、リポジトリ直下で `make -f Makefile.mac observe-terminal` を実行します。Terminalの選択タブと、試験プロセスを起動したシェルの端末が一致するかを表示します。Apple Eventsの許可を確認できない場合は診断を終了します。このコマンドから許可は要求しません。

作業場所も照合する場合は、`make -f Makefile.mac observe-terminal-build` でビルドし、空の試験用フォルダーA・B・Cを用意します。標準TerminalでA、B、Cに順に移動し、各フォルダーで次を実行すると、端末が一致した場合にA・B・対象外の区分を表示します。

```sh
"<リポジトリの絶対パス>/target/macos/timeinlay-terminal-probe" --fixtures '<試験フォルダーAの絶対パス>' '<試験フォルダーBの絶対パス>'
```

### Windows Terminal のタブと入力ペイン

Developer Command Prompt で `nmake /f Makefile.windows observe-terminal` を起動します。別ウィンドウの Windows Terminal を前面にし、試験用タブを左右に分割します。各ペインに順にフォーカスを移して 2 秒ほど待ちます。観測は約 1 秒間隔です。

| 操作・条件 | 期待する表示 |
|---|---|
| 同じタブでペインを切り替える | `Terminal選択タブ=変化なし` と `Terminal入力ペイン=切替` |
| 別のタブに切り替える | タブが `切替`、ペインが `初回確認` |
| 背面に移る | `対象外` |
| 要素を取得できない | `取得不可` |

PowerShellタブで作業場所を診断するには、そのタブでリポジトリ内のスクリプトを実行します。`-FixtureA` と `-FixtureB` には、同じ固定ドライブの同じ親フォルダーに作った、実在する空の試験用フォルダーの絶対パスを指定します。移動後は同じコマンドを実行します。

```powershell
& '<リポジトリの絶対パス>\tools\windows-terminal-observation\location.ps1' -FixtureA '<試験フォルダーAの絶対パス>' -FixtureB '<試験フォルダーBの絶対パス>'
```

診断には、選択タブと入力ペインの変化、実行したPowerShellの作業場所の区分が表示されます。試験フォルダーへの一致はパス表記の完全一致で判定します。

### Windows の対話セッションで照合する

入力ペインとシェルの照合を試すには、Windowsの対話セッションで `nmake /f Makefile.windows verify-terminal-pairing` を実行します。同じ初期タイトルの2ペインを持つ試験ウィンドウが開き、架空の作業フォルダーA・Bで確認して終了します。試験中はこのウィンドウを前面にしておきます。

照会のたびに試験ペインのタイトルが変わり、診断にはA・Bの照合、入力先以外の応答の棄却、切断後の取得不能が表示されます。この試験は、コマンドが作成したPowerShellセッションを対象にしています。

`nmake /f Makefile.windows verify-terminal-recording` は、専用の2タブにある各ペインを実際に照合し、固定した試験時刻・操作で共通の計測処理を検証します。試験用SQLiteにはA・Bと、入力先が確認できて作業ディレクトリだけが不明な `未分類` が各1件残ります。

既知の対象外フォルダーは0件、切断時の終了は最後の確認まで、途中保存は0件であることを照合します。試験後に一時DBとフォルダーを削除します。

`nmake /f Makefile.windows verify-terminal-prompt` は、対話型のWindows PowerShellを試験ウィンドウに起動します。このウィンドウが前面のまま、自動試験が終わるまで待ちます。

プロンプトの待機イベントで、そのシェルの現在位置を照会します。試験中のPowerShell履歴は専用の設定でファイルに保存しません。

### 実際に入力して確定区間を確認する

実入力での計測を試すには `nmake /f Makefile.windows record-terminal-trial` を実行します。試験の準備が終わってから25秒間、次の手順で確認します。

1. 試験ウィンドウが開いたら、右ペインの入力待ちで3秒ほど待ち、ペイン内をクリックするか、矢印キーでカーソルを動かします。さらに2秒以上そのペインを前面に保ちます。
2. 6秒ほど操作せずに待ってから、同じペインで新しく操作します。左ペインに切り替える場合は、切り替え後1秒ほど待ってから操作します。
3. 終了時に試験区間のID・対象・秒数を確認します。無操作だけの回では0件です。試験用の無操作閾値は5秒で、前面や照合が途切れた場合は最後に確認できた時刻までで閉じます。一時DBは結果を表示した後に削除します。

### 登録済みのプロジェクトで試す

1. 「プロジェクト・計測対象」で試験用の作業フォルダーを自動計測がオンのプロジェクトに登録します。「設定」→「計測元」で「ターミナル連携を有効にする」を選びます。選択は次回起動にも引き継がれます。
2. Mac では標準ターミナルを開き、「オートメーションの許可を確認」を押します。「アクセシビリティ」で `target/debug/timeinlay-terminal-macos-observer` を許可します。Windows では Windows Terminal の「TimeInlay PowerShell」プロファイルで新規タブを開きます。
3. 試験用のフォルダーを開いた前面タブ・ペインで操作し、「記録」で区間を確認します。明示終了はTimeInlayの常駐メニューから行えます。

Windowsで専用プロファイルが一覧に出ない場合は、Windows Terminalを開き直します。設定画面にPowerShellスクリプトの実行可否が表示されます。実行が許可される環境で最大8ペインが接続できます。

観測プロセスが途切れたときは本体で自動復旧を試み、連続する失敗では待ち時間を最大30秒まで延ばします。

参加済みの Windows PowerShell ペインは本体の再起動時に再接続します。参加したペインだけを解除するには、参加に使ったスクリプトに `-Disconnect` を渡します。[Windows Terminal のプロファイル追加](https://learn.microsoft.com/en-us/windows/terminal/json-fragment-extensions)

## Chrome を診断する

### 文書の切り替えを確認する

| 操作 | macOS | Windows 11 |
| --- | --- | --- |
| 診断用拡張のビルド | `make -f Makefile.mac chrome-build` | `nmake /f Makefile.windows chrome-build` |
| 型と文書識別のテスト | `make -f Makefile.mac chrome-check` | `nmake /f Makefile.windows chrome-check` |

1. ビルド後、試験用Chromeプロファイルの `chrome://extensions` で「デベロッパー モード」を有効にし、「パッケージ化されていない拡張機能を読み込む」から `extensions/chrome/out` を選びます。ツールバーに「TimeInlay 文書診断」を固定します。
2. `https://docs.google.com/spreadsheets/d/文書ID/edit` 形式の試験用スプレッドシートで、同じファイル内の別シートに移ります。続いて、読み込み済みの別スプレッドシートのタブを選びます。診断結果が「同じ」「別」の順になることを確認します。読み込み中やフォーカスの中断を検出した場合は「不明」になり、照合をやり直します。
3. `docs.google.com` の文書一覧などを選ぶと「対象外」、URLを参照できないタブや他のアプリに移ると「不明」になります。Docs・Sheets・Slidesの標準の編集URLを対象とし、診断表示には文書IDやURLを含めません。

Chromeから遷移開始の通知が届かない場合、切替先のURLが確定するまで直前の表示が残ることがあります。

### 試験用ホストと SQLite を確認する

| 操作 | macOS | Windows 11 |
| --- | --- | --- |
| 拡張と試験ホストのビルド | `make -f Makefile.mac chrome-record-build` | `nmake /f Makefile.windows chrome-record-build` |
| ホストとSQLiteの自動テスト | `make -f Makefile.mac chrome-record-check` | `nmake /f Makefile.windows chrome-record-check` |
| Chrome用のホストマニフェストを生成 | `make -f Makefile.mac chrome-host-manifest CHROME_EXTENSION_ID=<拡張ID>` | `nmake /f Makefile.windows chrome-host-manifest CHROME_EXTENSION_ID=<拡張ID>` |

`chrome-record-check` は、架空のスプレッドシートA・Bを使ってRustホストの標準入出力とSQLite保存を照合します。固定時刻・入力を使うテストでは、文書の切替、無操作、照会中のOS状態変化、復帰後の新しい操作を検証します。

Windowsでは、Chromeと同じアクセス権で開いた試験用パイプから接続元を確認できることも検証します。

`<拡張ID>` は試験用 Chrome に読み込んだ拡張の ID で置き換えます。生成先は `target/chrome-trial/jp.timeinlay.chrome_trial.json` です。

- macOS では試験用 Chrome のデータディレクトリ直下の `NativeMessagingHosts/` に配置します。
- Windows では `HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\jp.timeinlay.chrome_trial` の既定値にマニフェストの絶対パスを指定します。[ChromeのNative Messaging登録手順](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging#native-messaging-host-location)

拡張のアイコンをクリックし、ネイティブアプリとの通信を許可すると試験が始まります。25秒経過するか、もう一度クリックすると終了し、試験用SQLiteのA・Bの確定件数をツールバーで確認できます。

対象はローカルの模擬ページで使う Sheets の文書ID `TimeInlay_Trial_Sheet_A` と `TimeInlay_Trial_Sheet_B` だけです。正常終了時に一時DBを削除します。

### 登録した Google 文書で計測する

1. TimeInlayの「プロジェクト・計測対象」で、試験用のGoogleドキュメント、スプレッドシート、またはスライドの文書IDを登録し、プロジェクトの自動計測をオンにします。
2. `make -f Makefile.mac chrome-record-build` または `nmake /f Makefile.windows chrome-record-build` でビルドし、開発用Chromeで `extensions/chrome/out` を読み込みます。TimeInlayの「設定」→「計測元」に拡張IDを入力し、「計測ホストを登録」を選びます。登録は現在の利用者に対して行います。
3. Chromeのツールバーで「TimeInlay 文書診断」を右クリックし、「プロジェクト計測を切り替える」を選びます。登録した試験用の文書を前面で開いて操作し、TimeInlayの「記録」でChromeの区間を確認します。Chrome起動時にも接続する場合は同じ右クリックメニューの「起動時にプロジェクト計測を開始」を選びます。

macOS では `target/debug/timeinlay-chrome-macos-observer` のアクセシビリティ許可を確認します。VS CodeとChromeで起動時の接続を有効にした場合は、TimeInlay本体の起動を最大25秒待ちます。手動で開始する場合は、先にTimeInlay本体を起動します。

VS Code・Chrome・ターミナルは同時に待機できます。前面の対象を確認し、新しい操作を検出した連携だけが区間を記録します。Chromeが対象として送る情報はGoogle文書の種別と文書IDです。

Chromeでは選択中の文書ページにフォーカスがある間だけ計測します。アドレスバー、タブバー、ページ内検索欄（`Ctrl+F`／`⌘F`）などへ移ると区間を閉じ、文書へ戻った後の新しい操作から再開します。拡張の更新や初回許可で拡張が再読み込みされた場合は、開いている文書タブも再読み込みしてください。

### OS ごとの観測条件

Windowsでは、接続元のChromeと前面ウィンドウを照合し、登録文書を確認してからの新しい操作で計測を開始します。5秒の無操作、別アプリへの移動、ロック・スリープ、連携断を検出すると最後の途中保存で区間を閉じます。

解除・復帰後は文書を確認し直し、その後の新しい操作を待ちます。[Win32の前面ウィンドウ取得](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getforegroundwindow) · [Win32の最終入力時刻](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getlastinputinfo)

macOSでは、`chrome-record-build` でRustホストと同じフォルダーにSwift観測ヘルパーをビルドします。ヘルパーは、ホストを起動したGoogle Chromeが前面にあり、アクセシビリティで同じアプリのフォーカスを確認した場合だけ入力時刻と入力件数を照会します。

プロジェクト計測ではセッションがロック解除済みと確認できることも条件です。セッション辞書にロック状態がない場合は、同じユーザーのIOKitコンソール状態を確認します。どちらからも解除を確認できない場合は計測を待機します。ロックと解除、スリープと復帰は実機で確認が必要です。[Quartzのセッション情報](https://developer.apple.com/documentation/coregraphics/window-server-session-properties) · [IOKitのコンソール状態](https://github.com/apple-oss-distributions/xnu/blob/main/iokit/IOKitKeysPrivate.h)

## 技術構成と検証状況

| 層 | 役割 |
|---|---|
| Tauri／TypeScript | デスクトップUI |
| Swift | macOS固有の観測。前面アプリ・ロック・スリープ・操作の有無を通知 |
| Windows 11 向けアダプター（Rust） | Windows固有の前面・ロック・スリープ・操作の有無を共通処理に通知 |
| VS Code・Chrome拡張／対応ターミナル連携 | 作業対象の識別と変更の通知 |
| Rust | 計測状態、プロジェクトの判定ルール、集計・CSV、保存処理 |
| SQLite | 端末内の設定、確定記録、途中保存、変更履歴 |

macOS版とWindows 11版は画面・計測ルール・集計を共通化します。各端末の記録は独立し、端末間同期やデータ移行は行いません。

### 実装と確認の範囲

| 範囲 | 状況 |
|---|---|
| 実装済み | VS Code・Chrome・対応ターミナルの自動計測、プロジェクトと記録の管理、集計・CSV 出力 |
| Windows 11 x64 で確認済み | 導入からアンインストール、3 種の計測元の前面計測、常駐、VS Code と Windows Terminal でロック・解除、VS Code でロックを伴う S3 からの復帰と再入力による別区間の開始 |
| 条件付きで確認済み | Windows の実サインイン時の自動起動は試験用ビルド、ロックを伴わない S3 の停止・復帰は模擬通知で確認 |
| macOS で確認済み | Apple Silicon でアプリと DMG の作成、インストール後の画面表示、VS Code 拡張の読み込み |
| 実機確認が残る項目 | Windows でロックを伴わない S3 および S0 の停止・復帰、別の物理ディスクでの照合、macOS の各計測元の動作やロック・スリープからの復帰を含む受け入れ試験 |

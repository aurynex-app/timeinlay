# TimeInlay

登録したファイルや文書の作業時間を自動で記録する個人向けデスクトップアプリです。初版はmacOSとWindows 11の両方を対象としています。作業のたびにタイマーを開始・停止したり、タスク名を入力したりする必要はありません。プロジェクトごとの工数も集計できます。

> VS Code、Chrome、対応ターミナルの自動計測と、プロジェクト・記録の管理、集計・CSV出力を実装しています。Windows 11 x64では導入からアンインストールまで、3つの計測元の前面計測と常駐動作を確認しました。VS CodeとWindows Terminalの計測中に実際のロック・解除を確認し、VS Codeではロックを伴うS3からの復帰も確認しました。実サインイン時の自動起動も試験用ビルドで確認しました。Windowsでロックを伴わないS3およびS0での停止・復帰、別物理ディスクの照合と、macOSの実機受入が残っています。

## 初版の予定機能

| 計測元 | 計測対象 |
|---|---|
| VS Code | 選択したローカルファイル、登録フォルダー配下のアクティブファイル。Windows 11では、設定をオンにすると登録フォルダーでのCodexチャットも対象 |
| ターミナル | macOS標準ターミナル、Windows 11のWindows TerminalとWindows PowerShell。前面の入力先と確認済み作業ディレクトリを使い、作業だけを確認できた場合は未分類 |
| Chrome | 選択中のタブで開いている登録済みGoogleドキュメント・スプレッドシート・スライド |

- 対象は複数登録できますが、自動計測するのは前面で条件を満たす対象1件だけです。背面の処理は同時に自動計測しません。無操作が設定時間に達したときや、端末のロック・スリープ時は計測を止めます。
- プロジェクトを確定できなかった一部の記録は「未分類」に残り、後から振り分けられます。記録の手動追加・修正もでき、修正前後を確認できます。
- 期間とプロジェクトを選ぶと、各記録を加算した「プロジェクト別工数」と、時間帯の重なりを一度だけ数えた「実作業時間」を確認できます。たとえば A が10:00〜10:30、B が10:15〜10:45なら、プロジェクト別は各30分、実作業時間は45分です。集計の要約をCSVに出力できます。

端末内のSQLiteに保存し、このアプリ自体のアカウントやサーバーは不要です。キー入力の内容、ファイルや文書の本文、ターミナルのコマンド・出力は収集しません。計測データを自動送信せず、CSVにファイルのパスや区間明細を含めません。

Windows 10以前、その他のエディタ・CLI、Microsoft 365／ローカルOffice、クリスタは初版の対象外です。端末間同期、アプリのバックアップ・移行、CSV取り込み機能も初版には含めません。

## 開発者向け

### 技術構成

| 層 | 役割 |
|---|---|
| Tauri／TypeScript | デスクトップUI |
| Swift | macOS固有の観測。前面アプリ・ロック・スリープ・操作の有無を通知 |
| Windows 11向けアダプター（Rustを想定） | Windows固有の前面・ロック・スリープ・操作の有無を共通処理に通知 |
| VS Code・Chrome拡張／対応ターミナル連携 | 作業対象の識別と変更の通知 |
| Rust | 計測状態、プロジェクトの判定ルール、集計・CSV、保存処理 |
| SQLite | 端末内の設定、確定記録、途中保存、変更履歴 |

### 最初の着手範囲

1. 架空のファイルA・Bを登録し、VS CodeでA → B → 対象外の順に切り替えて区間を確認する。
2. AとBの別々の区間だけがSQLiteに残ることを確認する。次にロック・強制終了からの復旧、日またぎと重複を含む集計・CSVを検証する。
3. 同じ最小ケースをWindows 11でも検証し、ターミナル、Chrome連携に進む。両OSで主要機能と配布物を検証してから初版を公開する。

### セットアップ・起動・テスト

試作には Rust 1.89 以上（`rustfmt` と `clippy` を含む）、Node.js／npm、デスクトップ版 VS Code 1.100 以上が必要です。macOS は Command Line Tools と `code` コマンドが使えるターミナル、Windows 11 は MSVC Build Tools の Developer Command Prompt を使います。Developer PowerShell で日本語を含むユーザーフォルダーのパスが文字化けしたときも、Developer Command Prompt から同じコマンドを実行できます。

リポジトリ直下で対象OSのコマンドを実行します。

| 操作 | macOS | Windows 11 |
|---|---|---|
| ビルドして開発用 VS Code を起動 | `make -f Makefile.mac debug` | `nmake /f Makefile.windows debug` |
| ビルドだけ | `make -f Makefile.mac build` | `nmake /f Makefile.windows build` |
| フォーマット・静的検査・テスト | `make -f Makefile.mac check` | `nmake /f Makefile.windows check` |

1. 開発用 VS Code のコマンドパレットで `TimeInlay: 試作計測を開始` を実行し、`target/debug/timeinlay-prototype`（Windows は `timeinlay-prototype.exe`）を選びます。試験ファイルとDBは端末の一時フォルダーに新規作成されます。
2. `TimeInlay: 試験ファイルを開く` で A を選び、表示から1秒ほど待ってからファイルを一度クリックし、前面のまま2秒ほど待ちます。Bでも同じ操作を行い、最後に C（対象外）を開いて1秒ほど待ちます。
3. `TimeInlay: 試作計測を終了` を実行し、通知に表示されたDBのパスを控えます。ターミナルで `cargo run --locked -- list "<通知に表示されたDBのパス>"` を実行し、A と B が別IDで各1行だけ表示されることを確認します。

観測には開発用 VS Code ウィンドウのフォーカスとアクティブエディターを使います。Windows 11 の `debug` は `target/` 内に試験専用プロファイルを使います。開発用ウィンドウを1つだけ開いて試してください。前面やロック解除済みのセッションを確認できない場合や、応答が途切れた場合は、最後に確認できた時刻までで区間を閉じます。初回と再開時は対象確認と新しい入力を待ちます。

試験中は統合ターミナルなどのパネルを開かず、試験ファイルだけを使ってください。SQLite には試験ファイルの識別子と時刻を保存します。

Windowsの試作では、同じ試験フォルダー内にあるファイル名の大文字・小文字違いを照合候補にし、Windowsが返した正規化済みパスで同一性を確認します。別名や別フォルダーへの移動には追随しません。パス照合だけを試すには `cargo test --locked windows_paths::tests` を実行します。

Windowsではタブやフォーカスが変わると、その時点の照会を打ち切ります。同じタブにすぐ戻った場合も、次の対象確認と新しい入力から別の区間を始めます。拡張の切り替え通知は `npm.cmd --prefix extensions/vscode run test:windows` で検証できます。

Rustの復帰判定は `cargo test --locked` の固定時刻テストで確認できます。Windowsでは前面切替、セッション、電源の通知で照会中の対象を無効にし、最後に確認できた時刻までで区間を閉じます。前面を再確認でき、ロックとスリープがどちらも解除された後に、現在の対象と新しい入力を取り直します。配布版で前面切替、実際のロック・解除、ロックを伴うS3からの復帰と、新しい入力による別区間での再開を確認しました。ロックを伴わないS3での停止・復帰は模擬通知で照合しました。

強制終了からの復旧だけを確認する場合は `cargo test --locked --test process_recovery` を実行します。試験専用のDBと子プロセスを使い、強制終了前の最後の保存時刻と同じIDで一度だけ確定することを検証します。計測にはDBに隣接する `.lock` ファイルを使い、同じDBで別の計測プロセスを同時に起動するとエラーになります。計測プロセスの終了で使用権は解放され、`list` は計測中でも確定済みの記録を参照できます。

Macで観測候補を調べるには、ローカルのGUIセッションのターミナルで `make -f Makefile.mac observe` を実行します。表示されるのは通知の受信時刻、前面がVS Codeかどうか、ログインセッションの最終入力からの経過秒数です。画面をロックして解除したら、5秒ほど何もせず待ち、開いていた試験用VS Codeで一度操作します。ログを見比べ、`Ctrl+C` で終了します。ビルドだけなら `make -f Makefile.mac observe-build` を使います。

Windows 11では、ローカルでサインインした状態のDeveloper Command Promptで `nmake /f Makefile.windows observe` を実行します。前面切替、現在のセッションのロック・解除、システムのスリープ・復帰の通知と、前面アプリの区分、セッションの最終入力からの経過を表示します。試験用VS Codeを前面にして画面をロック・解除し、5秒ほど待ってから対象を操作すると、通知と経過の変化を照合できます。終了は `Ctrl+C`、ビルドのみは `nmake /f Makefile.windows observe-build` です。定期観測を3回で終える場合は `nmake /f Makefile.windows observe "OBSERVE_ARGS=--samples 3"` を使います。

### macOS標準Terminalの選択タブと作業場所の診断

標準Terminalを前面にし、リポジトリ直下で `make -f Makefile.mac observe-terminal` を実行します。Terminalの選択タブと、試験プロセスを起動したシェルの端末が一致するかを表示します。Apple Eventsの許可を確認できない場合は診断を終了します。このコマンドから許可は要求しません。

作業場所も照合する場合は、`make -f Makefile.mac observe-terminal-build` でビルドし、空の試験用フォルダーA・B・Cを用意します。標準TerminalでA、B、Cに順に移動し、各フォルダーで次を実行すると、端末が一致した場合にA・B・対象外の区分を表示します。

```sh
"<リポジトリの絶対パス>/target/macos/timeinlay-terminal-probe" --fixtures '<試験フォルダーAの絶対パス>' '<試験フォルダーBの絶対パス>'
```

### Windows Terminalの選択タブ・入力ペインとPowerShellの作業場所の診断

`nmake /f Makefile.windows observe-terminal` を起動し、別ウィンドウのWindows Terminalを前面にします。試験用タブを左右に分割して各ペインへ順に入力フォーカスを移し、そのまま2秒ほど待ちます。同じタブ内の移動では `Terminal選択タブ=変化なし` と `Terminal入力ペイン=切替`、別タブに切り替えるとタブが `切替`、そこで確認できたペインが `初回確認` になります。Windows Terminalが背面になると `対象外`、要素を確認できない場合は `取得不可` です。観測は約1秒間隔です。

PowerShellタブで作業場所を診断するには、そのタブでリポジトリ内のスクリプトを実行します。`-FixtureA` と `-FixtureB` には、同じ固定ドライブの同じ親フォルダーに作った、実在する空の試験用フォルダーの絶対パスを指定します。移動後は同じコマンドを実行します。

```powershell
& '<リポジトリの絶対パス>\tools\windows-terminal-observation\location.ps1' -FixtureA '<試験フォルダーAの絶対パス>' -FixtureB '<試験フォルダーBの絶対パス>'
```

診断には、選択タブと入力ペインの変化、実行したPowerShellの作業場所の区分が表示されます。試験フォルダーへの一致はパス表記の完全一致で判定します。

入力ペインとシェルの照合を試すには、Windowsの対話セッションで `nmake /f Makefile.windows verify-terminal-pairing` を実行します。同じ初期タイトルの2ペインを持つ試験ウィンドウが開き、架空の作業フォルダーA・Bで確認して終了します。試験中はこのウィンドウを前面にしておきます。照会のたびに試験ペインのタイトルが変わり、診断にはA・Bの照合、入力先以外の応答の棄却、切断後の取得不能が表示されます。この試験は、コマンドが作成したPowerShellセッションを対象にしています。

`nmake /f Makefile.windows verify-terminal-recording` は、専用の2タブにある各ペインを実際に照合し、固定した試験時刻・操作で共通の計測処理を検証します。試験用SQLiteにはA・Bと、入力先が確認できて作業ディレクトリだけが不明な `未分類` が各1件残ります。既知の対象外フォルダーは0件、切断時の終了は最後の確認まで、途中保存は0件であることを照合します。試験後に一時DBとフォルダーを削除します。

`nmake /f Makefile.windows verify-terminal-prompt` は、対話型のWindows PowerShellを試験ウィンドウに起動します。このウィンドウが前面のまま、自動試験が終わるまで待ちます。プロンプトの待機イベントで、そのシェルの現在位置を照会します。試験中のPowerShell履歴は専用の設定でファイルに保存しません。

実入力での計測を試すには `nmake /f Makefile.windows record-terminal-trial` を実行します。試験の準備が終わってから25秒間、次の手順で確認します。

1. 試験ウィンドウが開いたら、右ペインの入力待ちで3秒ほど待ち、ペイン内をクリックするか、矢印キーでカーソルを動かします。さらに2秒以上そのペインを前面に保ちます。
2. 6秒ほど操作せずに待ってから、同じペインで新しく操作します。左ペインに切り替える場合は、切り替え後1秒ほど待ってから操作します。
3. 終了時に試験区間のID・対象・秒数を確認します。無操作だけの回では0件です。試験用の無操作閾値は5秒で、前面や照合が途切れた場合は最後に確認できた時刻までで閉じます。一時DBは結果を表示した後に削除します。

### Chromeの選択タブとGoogle文書の診断

| 操作 | macOS | Windows 11 |
| --- | --- | --- |
| 診断用拡張のビルド | `make -f Makefile.mac chrome-build` | `nmake /f Makefile.windows chrome-build` |
| 型と文書識別のテスト | `make -f Makefile.mac chrome-check` | `nmake /f Makefile.windows chrome-check` |

1. ビルド後、試験用Chromeプロファイルの `chrome://extensions` で「デベロッパー モード」を有効にし、「パッケージ化されていない拡張機能を読み込む」から `extensions/chrome/out` を選びます。ツールバーに「TimeInlay 文書診断」を固定します。
2. `https://docs.google.com/spreadsheets/d/文書ID/edit` 形式の試験用スプレッドシートで、同じファイル内の別シートに移ります。続いて、読み込み済みの別スプレッドシートのタブを選びます。診断結果が「同じ」「別」の順になることを確認します。読み込み中やフォーカスの中断を検出した場合は「不明」になり、照合をやり直します。
3. `docs.google.com` の文書一覧などを選ぶと「対象外」、URLを参照できないタブや他のアプリに移ると「不明」になります。Docs・Sheets・Slidesの標準の編集URLを対象とし、診断表示には文書IDやURLを含めません。

Chromeから遷移開始の通知が届かない場合、切替先のURLが確定するまで直前の表示が残ることがあります。

### Chrome拡張とSQLiteの記録試験

`chrome-record-check` は、架空のスプレッドシートA・Bを使ってRustホストの標準入出力とSQLite保存を照合します。固定時刻・入力を使うテストでは、文書の切替、無操作、照会中のOS状態変化、復帰後の新しい操作を検証します。Windowsでは、Chromeと同じアクセス権で開いた試験用パイプから接続元を確認できることも検証します。

| 操作 | macOS | Windows 11 |
| --- | --- | --- |
| 拡張と試験ホストのビルド | `make -f Makefile.mac chrome-record-build` | `nmake /f Makefile.windows chrome-record-build` |
| ホストとSQLiteの自動テスト | `make -f Makefile.mac chrome-record-check` | `nmake /f Makefile.windows chrome-record-check` |
| Chrome用のホストマニフェストを生成 | `make -f Makefile.mac chrome-host-manifest CHROME_EXTENSION_ID=<拡張ID>` | `nmake /f Makefile.windows chrome-host-manifest CHROME_EXTENSION_ID=<拡張ID>` |

試験用Chromeで拡張を読み込み、拡張IDを生成コマンドに指定します。生成先は `target/chrome-trial/jp.timeinlay.chrome_trial.json` です。Chromeと接続するには、生成後にマニフェストを登録します。macOSでは試験用Chromeのデータディレクトリ直下にある `NativeMessagingHosts/` に配置できます。Windowsでは `HKCU\SOFTWARE\Google\Chrome\NativeMessagingHosts\jp.timeinlay.chrome_trial` の既定値にマニフェストの絶対パスを指定します。[ChromeのNative Messaging登録手順](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging#native-messaging-host-location)

拡張のアイコンをクリックし、ネイティブアプリとの通信を許可すると試験が始まります。25秒経過するか、もう一度クリックすると終了し、試験用SQLiteのA・Bの確定件数をツールバーで確認できます。対象はローカルの模擬ページで使う Sheets の文書ID `TimeInlay_Trial_Sheet_A` と `TimeInlay_Trial_Sheet_B` だけです。正常終了時に一時DBを削除します。

Windowsでは、接続元のChromeと前面ウィンドウを照合し、登録文書を確認してからの新しい操作で計測を開始します。5秒の無操作、別アプリへの移動、ロック・スリープ、連携断を検出すると最後の途中保存で区間を閉じます。解除・復帰後は文書を確認し直し、その後の新しい操作を待ちます。[Win32の前面ウィンドウ取得](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getforegroundwindow) · [Win32の最終入力時刻](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getlastinputinfo)

macOSでは、`chrome-record-build` でRustホストと同じフォルダーにSwift観測ヘルパーをビルドします。ヘルパーは、ホストを起動したGoogle Chromeが前面にあり、アクセシビリティで同じアプリのフォーカスを確認した場合だけ入力時刻と入力件数を照会します。プロジェクト計測ではセッションがロック解除済みと確認できることも条件です。セッション辞書にロック状態がない場合は、同じユーザーのIOKitコンソール状態を確認します。どちらからも解除を確認できない場合は計測を待機します。ロックと解除、スリープと復帰は実機で確認が必要です。[Quartzのセッション情報](https://developer.apple.com/documentation/coregraphics/window-server-session-properties) · [IOKitのコンソール状態](https://github.com/apple-oss-distributions/xnu/blob/main/iokit/IOKitKeysPrivate.h)

### 保存済み記録の集計とCSV出力

| 操作 | macOS | Windows 11 |
|---|---|---|
| アプリを起動 | `make -f Makefile.mac report` | `nmake /f Makefile.windows report` |
| アプリをビルド | `make -f Makefile.mac report-build` | `nmake /f Makefile.windows report-build` |
| 画面の型・静的検査 | `make -f Makefile.mac report-check` | `nmake /f Makefile.windows report-check` |

起動には [Tauri v2の開発環境](https://v2.tauri.app/start/prerequisites/) が必要です。

1. 「集計」で開始日・終了日とプロジェクトを選び、「集計を更新」を押します。終了日当日を含みます。初回のタイムゾーンには端末の設定を使い、適用したタイムゾーンは次回も引き継がれます。
2. 「日別の実作業時間」のカレンダーに、選択したプロジェクトの重複を除いた時間が表示されます。緑の稼働日を選ぶと、その日の開始・終了時刻と時間帯ごとの実作業時間を確認できます。未稼働日は灰色、集計期間外の日は日付だけの表示です。
3. 複数月を集計すると、最初に終了日を含む月が表示されます。左右の矢印か年月の一覧で月を移動できます。月を移動しても、集計期間やCSVの対象は変わりません。
4. プロジェクト別工数と期間内の未分類件数も確認できます。「区間明細」を開くと、適用された条件に該当する元の確定区間を50件ずつ確認できます。未分類は実作業時間とプロジェクト別工数から除外されます。
5. 「CSVを保存」で未使用のファイル名を選びます。BOM付きUTF-8のCSVに、表示中のプロジェクト別工数と期間の実作業時間が出力されます。CSVの集計区分は「案件別工数」と「実作業時間」です。

`cargo test --locked --lib report` で、日をまたぐAの6分にBの2分が重なる例を再現できます。日別の実作業時間は初日 `00:02:00`、翌日 `00:04:00` で、期間合計 `00:06:00` とプロジェクト別工数をCSVと照合します。

### 初回設定

初めてアプリを開くと「初回設定」が表示されます。「プロジェクト・計測対象」で最初に記録したいファイルやフォルダーを登録できます。「設定」では集計タイムゾーン、ログイン時起動、無操作の閾値を確認できます。

両OSで、VS Code・Chrome・ターミナルの連携手順と状態を確認できます。「初回設定を完了」を選ぶと、未設定の集計タイムゾーンに端末の値を保存して「記録」を開きます。次回も「記録」から始まります。

以前の版ですでにプロジェクト・記録・設定を保存していた場合も「記録」から始まります。

### プロジェクトと計測対象の登録

`make -f Makefile.mac report` または `nmake /f Makefile.windows report` でアプリを起動し、「プロジェクト・計測対象」を開きます。

1. 試験用のプロジェクトを新規作成します。「進行中／終了済み」と「自動計測」をそれぞれ設定して保存します。
2. プロジェクトを選び、VS Codeのファイル・フォルダー、ターミナルの作業フォルダー、またはGoogle文書のルールを登録します。パスは利用中のOSの絶対パス、Google文書はサービス種別と文書IDを入力します。
3. アプリを起動し直し、登録したプロジェクトとルールを確認します。プロジェクトとルールはアプリのローカルデータフォルダーにある `timeinlay.sqlite3` に保存します。

複数のプロジェクトに同順位で同じ対象を登録した場合は、一覧で競合を確認できます。「編集」や「削除」から対象を見直せます。ルール判定のテストは `cargo test --locked --lib target_rules` で実行できます。

### 登録ルールを使うVS Code計測

配布版では次の手順で接続します。

1. TimeInlayの「プロジェクト・計測対象」で自動計測をオンにします。フォルダー内のファイルをまとめて計測する場合は「VS Code のフォルダー」、1ファイルだけの場合は「VS Code のファイル」で登録します。
2. VS Code左側の時計アイコンか下部の「TimeInlay」をクリックし、パネルの「接続する」を押します。初回はWindowsではインストール先の `timeinlay-prototype.exe`、macOSでは `TimeInlay.app/Contents/MacOS/timeinlay-prototype` を選びます。次回からは保存済みの実行ファイルを使います。
3. 「接続済み」と表示されたら、登録したファイルを開いてエディター内で操作します。下部に「対象外」と表示されたら、登録先のパス、種類、自動計測設定を確認します。「操作待ち」ならエディターで操作を再開します。実際の計測状態は本体の「記録」で確認できます。
4. 次回起動時の自動接続はパネルで切り替えられます。今のウィンドウの接続を終了するときは「接続を解除」を押します。

**Windows 11でCodexの生成待ちも含める場合**

1. 「VS Code のフォルダー」で登録したフォルダーか、その配下のフォルダーを1つだけVS Codeで開きます。ファイルだけの登録、複数の作業フォルダー、リモート接続は対象外です。
2. 時計パネルで「Codex の計測をオンにする」を押します。初期設定はオフです。
3. 同じウィンドウのCodexチャットで指示を書きます。送信前の入力や貼り付けも計測対象です。指示を送信せずに入力をやめても、最後の操作から設定時間（初期値5秒）が経過すると記録が確定します。
   生成中の「停止」ボタンを前面のチャットで確認できる間は、無操作の設定時間を過ぎても計測が続きます。生成後は通常の無操作設定が適用されます。
4. 別アプリへの切り替えやロック、観測の中断で計測が止まります。戻ったらチャットで操作を再開してください。確定した時間は「記録」と「集計」で確認できます。

プロジェクトは開いたフォルダーの絶対パスで判定します。履歴の計測元はVS Codeです。チャットの入力内容や回答は取得・保存しません。

画面下部の TimeInlay で現在の状態を確認できます。「接続済み」は拡張と計測ツールの接続が完了したことを示します。

| 表示 | 状態 |
|---|---|
| Codex 操作待ち | 対象の確認が済み、次の操作を待っています。チャットで入力やスクロールをしてください。 |
| Codex 計測中 | 指示入力などの作業時間を記録しています。 |
| 生成待ちを計測中 | チャットを前面にしている間、生成待ちも計測します。 |
| Codex 確認待ち | 登録したフォルダーを1つだけ開き、同じウィンドウのチャット欄をクリックしてください。 |
| 対象外 | 現在のフォルダーが登録先と一致するか、プロジェクトの自動計測がオンかを確認してください。 |

開発用のVS Codeでは、次の手順で確認します。

1. 「プロジェクト・計測対象」で試験用ファイルの絶対パスまたは親フォルダーを登録し、プロジェクトの自動計測をオンにします。
2. TimeInlayを起動した状態で、`make -f Makefile.mac debug` または `nmake /f Makefile.windows debug` から開発用VS Codeを起動します。「TimeInlay: プロジェクトの計測を開始」を実行し、`target/debug/timeinlay-prototype`（Windowsでは拡張子 `.exe`）を選びます。macOSではアクセシビリティで計測ツールを許可してから、試験ファイルを前面にして新しい操作を行います。
3. 「TimeInlay: プロジェクトの計測を終了」を実行し、TimeInlayの「記録」を確認します。Windowsでは次のコマンドでも、確定した記録ID、プロジェクトID、計測元、開始と終了のUTCミリ秒を確認できます。

   ```powershell
   .\target\debug\timeinlay-prototype.exe list-catalog-records (Join-Path $env:LOCALAPPDATA 'com.timeinlay.report\timeinlay.sqlite3')
   ```

複数ウィンドウでは各ウィンドウから計測に接続します。ステータスバーの TimeInlay 項目と入力フォーカスのあるエディターが前面の同じウィンドウにある場合に計測します。Windowsでは確認できた固定ドライブの通常ファイルを扱い、ドライブ文字の大小だけを同じものとして比較します。対象の確認が途切れた場合は最後に確認できた時刻で閉じます。同じ対象で無操作を確認した場合は、最終操作から無操作の閾値（初期値5秒）までを計測します。確定済みの所属と対象は、プロジェクトやルールを編集しても更新しません。[VS Codeのファイルパス仕様](https://code.visualstudio.com/api/references/vscode-api#Uri)

前面のエディターで TimeInlay の項目を照合できないと、計測状態にステータスバーの案内が出ます。TimeInlayへ画面を切り替えても確認できます。VS Codeの「表示」→「外観」でステータスバーを表示し、バーの右クリックメニューで「TimeInlay のプロジェクト計測」を表示してください。Zenモードでも使う場合は `zenMode.hideStatusBar` をオフにします。項目を照合できると案内が消え、その後の新しい操作から計測を再開します。 [VS Codeのレイアウト設定](https://code.visualstudio.com/docs/configure/custom-layout)

VS Codeの設定で `timeinlay.autoStart` を有効にすると、次のVS Code起動時に保存済みの計測ツールで接続を試みます。再現テストは `cargo test --locked --test catalog_recording` です。

### 登録ルールを使うChrome計測

1. TimeInlayの「プロジェクト・計測対象」で、試験用のGoogleドキュメント、スプレッドシート、またはスライドの文書IDを登録し、プロジェクトの自動計測をオンにします。
2. `make -f Makefile.mac chrome-record-build` または `nmake /f Makefile.windows chrome-record-build` でビルドし、開発用Chromeで `extensions/chrome/out` を読み込みます。TimeInlayの「設定」→「計測元」に拡張IDを入力し、「計測ホストを登録」を選びます。登録は現在の利用者に対して行います。
3. Chromeのツールバーで「TimeInlay 文書診断」を右クリックし、「プロジェクト計測を切り替える」を選びます。登録した試験用の文書を前面で開いて操作し、TimeInlayの「記録」でChromeの区間を確認します。Chrome起動時にも接続する場合は同じ右クリックメニューの「起動時にプロジェクト計測を開始」を選びます。

VS CodeとChromeで起動時の接続を有効にした場合は、TimeInlay本体の起動を最大25秒待ちます。手動で開始する場合は、先にTimeInlay本体を起動します。

VS Code・Chrome・ターミナルは同時に待機できます。前面の対象を確認し、新しい操作を検出した連携だけが区間を記録します。Chromeが対象として送る情報はGoogle文書の種別と文書IDです。

Chromeでは選択中の文書ページにフォーカスがある間だけ計測します。アドレスバー、タブバー、ページ内検索欄（`Ctrl+F`／`⌘F`）などへ移ると区間を閉じ、文書へ戻った後の新しい操作から再開します。拡張の更新や初回許可で拡張が再読み込みされた場合は、開いている文書タブも再読み込みしてください。

### 登録ルールを使うターミナル計測

1. 「プロジェクト・計測対象」で試験用の作業フォルダーを自動計測がオンのプロジェクトに登録します。「設定」→「計測元」で「ターミナル連携を有効にする」を選びます。選択は次回起動にも引き継がれます。
2. Windowsでは、Windows Terminal の「TimeInlay PowerShell」プロファイルで新しいタブや分割ペインを開くと自動で参加します。開いている Windows PowerShell ペイン（PSReadLine使用）は、画面に表示されたコマンドで参加できます。ペイン単位の解除には同じスクリプトを `-Disconnect` 引数で実行します。参加済みで開いたままのペインは、本体の再起動時に再接続します。macOSでは標準ターミナルを開き、計測元の「オートメーションの許可を確認」を選びます。「アクセシビリティ」には `timeinlay-terminal-macos-observer` を追加します。[Windows Terminal のプロファイル追加](https://learn.microsoft.com/en-us/windows/terminal/json-fragment-extensions)
3. 試験用のフォルダーを開いた前面タブ・ペインで操作し、「記録」で区間を確認します。明示終了はTimeInlayの常駐メニューから行えます。

Windowsで専用プロファイルが一覧に出ない場合は、Windows Terminalを開き直します。設定画面にPowerShellスクリプトの実行可否が表示されます。実行が許可される環境で最大8ペインが接続できます。観測プロセスが途切れたときは本体で自動復旧を試み、連続する失敗では待ち時間を最大30秒まで延ばします。

有効化設定を読み取れない場合、計測元の「ターミナル連携の設定をリセット」で解除し、必要に応じて有効化し直します。

### 記録の表示・編集・削除

初回設定を完了してから `make -f Makefile.mac report` または `nmake /f Makefile.windows report` で起動すると、最初に「記録」が開きます。プロジェクト用のDBに確定済みの区間がある場合は、新しい順に50件ずつ確認できます。「さらに表示」で古い区間を追加表示できます。表示中の記録・集計は自動区間が確定すると更新されます。編集中の入力や未適用の集計条件は引き継ぎます。

「手動記録を追加」では、設定した集計タイムゾーンで開始・終了を入力します。履歴・未分類・変更履歴も同じタイムゾーンで表示します。夏時間の切り替えで同じ時刻が二度現れる場合は、先に現れる時刻か、後に現れる時刻かを選びます。存在しない時刻を入力した場合は別の時刻を指定してください。プロジェクトと対象は任意で、プロジェクトを省略すると未分類になります。自動記録と重なる時間も保存できます。

「編集」では時刻とプロジェクトを変更でき、手動記録は対象も変更できます。自動記録の対象と自動・手動の区分は保存済みの値を引き継ぎます。「変更履歴」で変更前後の値と操作時刻を確認できます。対象ルールの編集によって既存の区間の所属が変わることはありません。

一覧で「削除」を押した記録は「削除済み」に移ります。「復元」で削除直前の内容を確定済みの一覧に戻せます。削除と復元は「変更履歴」でも確認できます。削除済みの一覧で対象と時刻を確認して「完全削除」を確定すると、その記録と変更履歴が取り除かれます。

### 未分類の振り分け

「未分類」には、プロジェクトが割り当てられていない確定記録が理由付きで表示されます。同じ対象のグループを開くと、元の区間を個別に確認できます。グループ単位で選択すると、読み込み済みの区間が選ばれます。作業フォルダーが不明な区間は、同一ターミナルセッションを確認できた場合にだけ候補としてまとめます。macOSでは、同じTerminalセッションが残っている間は、TimeInlayを起動し直しても同じ候補になります。新方式の候補キーは更新後に記録した区間から有効です。

1件または複数件を選択し、割り当て先のプロジェクトを指定して「振り分ける」を押します。記録の区間と対象、元の自動・手動の区分は保存済みの値を引き継ぎます。「記録」の「変更履歴」で振り分け前後を確認できます。

一覧と編集・削除・復元・振り分けは `cargo test --locked --lib recordings` で再現できます。

### 設定

「設定」の「計測元」で、各連携の設定・状態を確認できます。「計測状態を更新」で確認し直せます。「記録」の「計測元の設定」からもこの項目を開けます。

「設定」で、集計とCSVに使うタイムゾーンを `Asia/Tokyo` などのIANA名で指定して保存できます。「集計」で適用したタイムゾーンも、同じ設定に保存されます。

無操作とみなすまでの秒数の初期値は5秒です。各連携は接続時に設定を読み込みます。変更を反映するには、使用中の計測元を起動し直します。

設定の保存と無操作判定は `cargo test --locked --lib report_preferences` と `cargo test --locked --lib input_activity` で再現できます。

### 常駐・再表示・終了

メインウィンドウを閉じると、TimeInlayは常駐します。再表示するには、Windows 11の通知領域またはmacOSのメニューバーにあるTimeInlayアイコンのメニューで「画面を開く」を選びます。

「記録」画面と常駐メニューで、同じプロジェクト用のDBの自動計測の状態を確認できます。「計測中」は途中保存がある状態で、「記録」画面には最後の途中保存までの経過時間が出ます。前面の作業を照合できた場合、ルールの対象外なら「対象外」、計測に必要な操作が途切れたら「無操作」です。次の照合を待つ間は「待機中」、終了後は「未接続」です。プロセスが停止して途中保存が残っている場合は「復旧待ち」と表示されます。

計測プロセスが画面ロック、スリープ、計測元との連携異常を検出すると、それぞれの状態を表示します。保存に失敗したときは「保存できないため計測を停止しました。」と表示します。計測プロセスが動作中なら保存を自動で再試行し、停止時に確定できなかった区間を元のIDで保存します。保存が復旧した後は、対象と新しい操作を確認してから次の区間を計測します。

計測プロセスが異常終了して途中保存が残った場合、TimeInlayの次回起動時に、最後に保存できた時刻までを元のIDで確定します。

「TimeInlayを終了」を選ぶと、同じプロジェクト用のDBで接続中の各連携に停止を通知し、計測した区間を確定して終了します。本体が停止すると拡張の計測も終了します。確定に失敗した場合は「途中データを残して終了」を選べます。保存できた時刻までの復旧を次回起動時に試みます。「終了を取り消す」では画面に戻れます。

### ログイン時に起動

「設定」の「ログイン時に起動」は、現在の実行ファイルが端末のログイン時起動に登録されているかを表示します。「登録する」で現在の実行ファイルを登録し、「登録を解除」で解除できます。ログインから起動した場合は画面を非表示にして常駐します。

常駐中にTimeInlayを通常どおり開くと、既に起動している画面が再表示されます。登録先はWindowsでは現在の利用者のRunキー、macOSでは利用者のLaunchAgentsです。実行ファイルを移動した場合は、新しい場所のTimeInlayを開いて登録できます。[WindowsのRunキー](https://learn.microsoft.com/windows/win32/setupapi/run-and-runonce-registry-keys) · [macOSのLaunchAgents](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html)

開発環境では、ビルドした実行ファイルに `--login-startup` を渡すだけで、ログイン起動時の画面動作を試せます。

## OS間のデータ

macOS版とWindows 11版は画面・計測ルール・集計を共通化します。各端末の記録は独立し、端末間同期やデータ移行は行いません。

## 配布物を作成する

配布ビルドには、Rustと各OSのTauri開発環境、Node.js 22以上、同梱ツールを生成するmacOSのCommand Line ToolsまたはWindowsのMSVC Build Toolsが必要です。

| 成果物 | macOS | Windows 11 |
|---|---|---|
| 本体と両拡張 | `make -f Makefile.mac release` | `nmake /f Makefile.windows release` |
| 本体のみ | `make -f Makefile.mac release-app` | `nmake /f Makefile.windows release-app` |
| 拡張のみ | `make -f Makefile.mac release-extensions` | `nmake /f Makefile.windows release-extensions` |

- 本体は実行中のOS・CPU向けに生成し、同じCPU向けの計測ツールを同梱します。macOSはDMG、Windowsは現在の利用者向けのNSISインストーラーです。保存先は `target/<Rustターゲット>/release/bundle/` です。macOSのビルド設定では最低バージョンを11.0としています。サポート範囲は実機受入で確認します。 [Tauriの同梱バイナリ](https://v2.tauri.app/develop/sidecar/)
- 既定は署名なしのローカルビルドです。公開版はWindowsで署名し、macOSでDeveloper ID署名と公証を行う方針です。署名設定には `TIMEINLAY_SIGNING_CONFIG` でTauriの追加設定ファイルを指定します。Windowsで署名を指定した場合、今回のビルドで出力されたNSISの埋め込み署名をAuthenticodeで検証し、有効な署名を確認してから完了します。公証と公開は配布ビルドから独立しています。 [Tauriの署名設定](https://v2.tauri.app/reference/config/#bundleconfig)
- 初版は本体と拡張を同じ GitHub Release で配布する方針です。拡張は `target/release-extensions/` にVSIXとChrome用ZIPを作成します。VS Codeでは拡張ビューの「VSIXからインストール」でVSIXを選びます。ChromeではZIPを展開し、拡張機能画面の「パッケージ化されていない拡張機能を読み込む」で展開先を選びます。表示された拡張IDをTimeInlayの「設定」→「計測元」に入力してホストを登録します。 [VS CodeのVSIX導入](https://code.visualstudio.com/docs/configure/extensions/extension-marketplace#_install-from-a-vsix) · [Chromeの展開済み拡張導入](https://developer.chrome.com/docs/extensions/get-started/tutorial/hello-world#load-unpacked)

VS Codeの初回接続では、TimeInlayのインストール先にある `timeinlay-prototype.exe`、またはmacOSの `TimeInlay.app/Contents/MacOS/timeinlay-prototype` を選びます。本体を移動して連携先が変わった場合は、VS Codeの実行ファイル指定、Chromeホスト、Windows Terminal専用プロファイル、ログイン時起動のうち利用中の項目を設定し直します。

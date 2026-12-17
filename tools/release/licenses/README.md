# 配布用のライセンス原文

このディレクトリの原文には、各第三者のライセンスが適用されます。
通常は Cargo が取得したクレート内の原文を使います。ここには、クレートから
取得できない表示を [生成処理](../third-party-notices.mjs) で補うための原文を置いています。

| ファイル | 出典と対象 |
| --- | --- |
| `alloc-stdlib.txt` | [Dropbox の LICENSE](https://github.com/dropbox/rust-alloc-no-stdlib/blob/ae42d22078b98549e987d2f03d12df7b984fde47/LICENSE) 。alloc-stdlib 0.2.4 に適用 |
| `unic-copyright.txt` と `MIT.txt` | UNIC 0.9.0 の [COPYRIGHT.md](https://github.com/open-i18n/rust-unic/blob/5878605364af97a3358368a6eaef02104af2e016/COPYRIGHT.md) と [LICENSE-MIT](https://github.com/open-i18n/rust-unic/blob/5878605364af97a3358368a6eaef02104af2e016/LICENSE-MIT) 。unic-ucd-ident の [別リビジョン](https://github.com/open-i18n/rust-unic/tree/8a6ce83063d90b91ae2ce59eddb803edd393fca9) も同一の原文 |
| `objc2.txt` | [objc2 の LICENSE.md](https://github.com/madsmtm/objc2/blob/d7d2fa23ceaa5e6096c923b081040e5d81b3b9df/LICENSE.md) 。同文書が参照する MIT 許諾文を `MIT.txt` から補う。上流文書には個別の著作権表示がないため、原文と Apple SDK に関する注記をそのまま収録 |
| `webview2-rs.txt` | [Bill Avery の LICENSE](https://github.com/wravery/webview2-rs/blob/b74dc5e2b394044bea5191052868ce7a106c202c/LICENSE) 。webview2-com と webview2-com-sys の 0.38.2 に適用 |
| `webview2-loader.txt` | [Microsoft.Web.WebView2 1.0.3650.58 の LICENSE.txt](https://www.nuget.org/packages/Microsoft.Web.WebView2/1.0.3650.58/License) 。[上流の SDK 取得処理](https://github.com/wravery/webview2-rs/blob/b74dc5e2b394044bea5191052868ce7a106c202c/crates/update-bindings/src/main.rs) と x64・arm64 の `WebView2LoaderStatic.lib` の SHA-256 を照合済み |

依存の更新時はクレートの `.cargo_vcs_info.json` が指すコミットで対象の
原文と著作権表示を確認し、版の対応を生成処理に反映します。
同梱ライブラリが更新された場合はその配布元も確認します。
生成時にこの表のリンク先へアクセスする必要はありません。

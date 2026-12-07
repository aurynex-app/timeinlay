/** Tauri が読む出力ディレクトリへ画面とスタイルを配置する。 */

import { copyFile } from "node:fs/promises";

try {
  for (const name of ["index.html", "styles.css"]) {
    await copyFile(new URL(name, import.meta.url), new URL(`dist/${name}`, import.meta.url));
  }
} catch {
  console.error("集計画面のファイルを出力できませんでした。");
  process.exitCode = 1;
}

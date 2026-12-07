/** Chromeに読み込ませるビルド出力へマニフェストを配置する。 */
import { copyFile } from "node:fs/promises";

try {
  await copyFile(new URL("manifest.json", import.meta.url), new URL("out/manifest.json", import.meta.url));
} catch {
  console.error("Chrome診断用のマニフェストを出力できませんでした。");
  process.exitCode = 1;
}

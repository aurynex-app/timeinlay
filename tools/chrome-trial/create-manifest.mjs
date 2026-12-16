/** Chromeに登録する試験用ホストのマニフェストを生成する。 */
import { randomUUID } from "node:crypto";
import { mkdir, rename, rm, stat, writeFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";

const extensionId = process.argv[2];
if (process.argv.length !== 3 || extensionId.length !== 32 || !/^[a-p]{32}$/u.test(extensionId)) {
  console.error("Chrome拡張機能のIDを1つ指定してください。IDはaからpまでの小文字32文字です。");
  process.exit(1);
}

const hostName = "jp.timeinlay.chrome_trial";
const targetDirectory = new URL("../../target/", import.meta.url);
const hostFileName = process.platform === "win32" ? "timeinlay-chrome-host.exe" : "timeinlay-chrome-host";
const hostExecutable = new URL(`debug/${hostFileName}`, targetDirectory);
const hostFile = await stat(hostExecutable).catch(() => undefined);
if (!hostFile?.isFile()) {
  console.error("Chrome試験用ホストの実行ファイルを確認できません。先にホストをビルドしてください。");
  process.exit(1);
}
if (process.platform === "darwin") {
  const observerExecutable = new URL("debug/timeinlay-chrome-macos-observer", targetDirectory);
  const observerFile = await stat(observerExecutable).catch(() => undefined);
  if (!observerFile?.isFile()) {
    console.error("macOSの観測ヘルパーを確認できません。chrome-record-buildでビルドしてください。");
    process.exit(1);
  }
}

const manifest = {
  name: hostName,
  description: "TimeInlayのChrome文書計測を確認するための試験用ホスト",
  path: fileURLToPath(hostExecutable),
  type: "stdio",
  allowed_origins: [`chrome-extension://${extensionId}/`],
};

const trialDirectory = new URL("chrome-trial/", targetDirectory);
const manifestFile = new URL(`${hostName}.json`, trialDirectory);
const temporaryFile = new URL(`.${hostName}.${randomUUID()}.tmp`, trialDirectory);
try {
  await mkdir(trialDirectory, { recursive: true });
  try {
    await writeFile(temporaryFile, `${JSON.stringify(manifest, null, 2)}\n`, { encoding: "utf8", flag: "wx" });
    await rename(temporaryFile, manifestFile);
  } finally {
    await rm(temporaryFile, { force: true });
  }
  console.log(`試験用マニフェスト target/chrome-trial/${hostName}.json を作成しました。`);
} catch {
  console.error("Chrome試験用ホストのマニフェストを作成できませんでした。");
  process.exitCode = 1;
}

/** 今回生成したWindowsインストーラーの埋め込み署名を確認する。 */

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { lstatSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";

/** 同じファイルへの時刻変更と、新しいファイルへの置換を区別する。 */
function fingerprint(path) {
  const attributes = lstatSync(path, { bigint: true });
  if (!attributes.isFile()) {
    throw new Error("Windowsインストーラーの実体を確認できませんでした。");
  }
  const digest = createHash("sha256").update(readFileSync(path)).digest("hex");
  return `${attributes.dev}:${attributes.ino}:${digest}`;
}

/** NSIS出力先にある通常ファイルを、設定で変わる製品名やバージョンに依存せず控える。 */
export function snapshotWindowsNsis(directory) {
  let files;
  try {
    files = readdirSync(directory, { withFileTypes: true });
  } catch (error) {
    if (error.code === "ENOENT") {
      return new Map();
    }
    throw new Error("Windowsインストーラーの出力先を確認できませんでした。", { cause: error });
  }
  const setups = new Map();
  for (const file of files) {
    if (file.isFile() && file.name.toLowerCase().endsWith("-setup.exe")) {
      const path = join(directory, file.name);
      setups.set(path, fingerprint(path));
    }
  }
  return setups;
}

/** Windowsの署名検証で、有効な埋め込みAuthenticode署名だけを受け付ける。 */
export function requireWindowsAuthenticode(path) {
  const systemRoot = process.env.SystemRoot;
  if (!systemRoot) {
    throw new Error("Windowsの署名検証ツールを確認できませんでした。");
  }
  const powershell = join(systemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
  const script = `
    $ErrorActionPreference = 'Stop'
    $signature = Get-AuthenticodeSignature -LiteralPath $env:TIMEINLAY_NSIS_VERIFY_PATH
    if ($signature.Status -ne 'Valid' -or $signature.SignatureType -ne 'Authenticode') { exit 1 }
  `;
  const result = spawnSync(powershell, ["-NoProfile", "-NonInteractive", "-Command", script], {
    env: { ...process.env, TIMEINLAY_NSIS_VERIFY_PATH: path },
    stdio: "ignore",
    timeout: 60_000,
    windowsHide: true,
  });
  if (result.error || result.status !== 0) {
    throw new Error("今回のWindowsインストーラーに有効な埋め込み署名を確認できませんでした。");
  }
}

/** ビルドで追加または置換されたNSISを1件特定し、検証中も同じ実体かを照合する。 */
export function verifyNewWindowsNsis(directory, previous, verify = requireWindowsAuthenticode) {
  const oldFingerprints = new Set(previous.values());
  const fresh = [...snapshotWindowsNsis(directory)].filter(([, identity]) => !oldFingerprints.has(identity));
  if (fresh.length !== 1) {
    throw new Error("今回生成したWindowsインストーラーを1件に特定できませんでした。");
  }
  const [[path, identity]] = fresh;
  verify(path);
  if (fingerprint(path) !== identity) {
    throw new Error("Windowsインストーラーが署名の確認中に変更されました。");
  }
}

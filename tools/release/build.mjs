/** 各OSの配布用バンドルと拡張のアーカイブを、開発用成果物から分離して作る。 */

import { spawnSync } from "node:child_process";
import {
  copyFileSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { zipSync } from "fflate";
import { snapshotWindowsNsis, verifyNewWindowsNsis } from "./windows-signature.mjs";

const toolDirectory = fileURLToPath(new URL(".", import.meta.url));
const root = resolve(toolDirectory, "../..");
const targetDirectory = join(root, "target");
const sidecars = join(targetDirectory, "release-sidecars");
const tauri = join(toolDirectory, "node_modules", "@tauri-apps", "cli", "tauri.js");
const vsce = join(toolDirectory, "node_modules", "@vscode", "vsce", "vsce");

/** 既知の実行ファイルへ引数を直接渡し、失敗した工程を後続へ渡さない。 */
function run(command, args, options = {}) {
  const result = spawnSync(command, args, { cwd: root, stdio: "inherit", ...options });
  if (result.error || result.status !== 0) {
    throw new Error(`${command} の実行を完了できませんでした。`);
  }
  return result.stdout;
}

/** 同梱ツールと本体を同じOS・CPUでビルドするため、Rustコンパイラーのホストを取得する。 */
function hostTarget(platform) {
  const output = run("rustc", ["-vV"], { encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
  const target = /^host: (\S+)\r?$/m.exec(output)?.[1];
  const supported = platform === "windows"
    ? /^(?:x86_64|aarch64)-pc-windows-msvc$/
    : /^(?:x86_64|aarch64)-apple-darwin$/;
  if (!target || !supported.test(target)) {
    throw new Error("配布ビルドには、このOSの64ビット向けRustツールチェーンを使用してください。");
  }
  return target;
}

/** 配布するバイナリのエラー位置に開発者のホームやソースの絶対パスを残さない。 */
function releaseRustFlags(env) {
  const flags = env.CARGO_ENCODED_RUSTFLAGS?.split("\x1f") ?? (env.RUSTFLAGS ?? "").split(" ");
  // rustc は後の一致を優先するため、個別のディレクトリをホームより後に指定する。
  for (const [path, replacement] of [
    [homedir(), "/build/home"],
    [resolve(env.CARGO_HOME || join(homedir(), ".cargo")), "/build/cargo"],
    [root, "/build/timeinlay"],
  ]) {
    flags.push("--remap-path-prefix=" + path + "=" + replacement);
  }
  return flags.filter(Boolean).join("\x1f");
}

/** RustとSwiftの計測ツールをネイティブ向けにビルドし、Tauriへ渡す名前で揃える。 */
function buildDesktop() {
  const platform = process.platform === "win32" ? "windows" : process.platform === "darwin" ? "macos" : null;
  if (!platform) {
    throw new Error("Windows版はWindows上、macOS版はmacOS上で配布物を生成してください。");
  }
  const target = hostTarget(platform);
  const config = `src-tauri/tauri.release-${platform}.json`;
  const bundleConfig = JSON.parse(readFileSync(join(root, config), "utf8"));
  const minimumMacOS = bundleConfig.bundle.macOS?.minimumSystemVersion;
  const profile = join(targetDirectory, target, "release");
  const rust = ["timeinlay-prototype", "timeinlay-chrome-host",
    platform === "windows" ? "timeinlay-windows-observation" : "timeinlay-macos-terminal"];
  const env = { ...process.env, CARGO_TARGET_DIR: targetDirectory };
  env.CARGO_ENCODED_RUSTFLAGS = releaseRustFlags(env);
  if (minimumMacOS) {
    env.MACOSX_DEPLOYMENT_TARGET = minimumMacOS;
  }
  run("cargo", [
    "build", "--release", "--locked", "--target-dir", targetDirectory, "--target", target,
    ...rust.flatMap((name) => ["--bin", name]),
  ], { env });

  const observers = platform === "macos" ? ["timeinlay-chrome-macos-observer", "timeinlay-terminal-macos-observer"] : [];
  mkdirSync(sidecars, { recursive: true });
  run(process.execPath, [join(toolDirectory, "third-party-notices.mjs"), target], { env });
  if (platform === "macos") {
    const architecture = target.startsWith("aarch64-") ? "arm64" : "x86_64";
    run("make", [
      "-f", "Makefile.mac", "release-observers",
      `CHROME_OBSERVER=${relative(root, join(profile, observers[0]))}`,
      `TERMINAL_OBSERVER=${relative(root, join(profile, observers[1]))}`,
      `SWIFT_TARGET=-target ${architecture}-apple-macosx${minimumMacOS}`,
    ], { env });
    run(process.execPath, [tauri, "icon", "src-tauri/icons/icon.png", "--output", join(sidecars, "icons")]);
  }

  const suffix = platform === "windows" ? ".exe" : "";
  for (const name of [...rust, ...observers]) {
    copyFileSync(join(profile, `${name}${suffix}`), join(sidecars, `${name}-${target}${suffix}`));
  }
  if (platform === "windows") {
    copyFileSync(join(root, "tools", "windows-terminal-observation", "connect-catalog.ps1"), join(sidecars, "connect-catalog.ps1"));
  }
  const signing = process.env.TIMEINLAY_SIGNING_CONFIG;
  const signingOptions = signing ? ["--config", resolve(root, signing)] : [];
  if (!signing && platform === "windows") {
    signingOptions.push("--no-sign");
  }
  const windowsNsis = platform === "windows" && signing ? join(profile, "bundle", "nsis") : null;
  const previousNsis = windowsNsis === null ? null : snapshotWindowsNsis(windowsNsis);
  // 公証サービスへの送信は配布ビルドと独立。署名を指定した場合にも認証情報を渡さない。
  for (const key of ["APPLE_ID", "APPLE_PASSWORD", "APPLE_TEAM_ID", "APPLE_API_ISSUER",
    "APPLE_API_KEY", "APPLE_API_KEY_PATH", "APPLE_KEYCHAIN_PROFILE"]) {
    delete env[key];
  }
  const options = ["--target", target, "--config", config, ...signingOptions, "--ci"];
  if (platform === "macos") {
    // 新しいCargoの build/timeinlay-prototype ディレクトリと同名の実行ファイルが
    // tauri-build のコピー先で衝突するため、計測ツールは .app の作成時だけ同梱する。
    run(process.execPath, [
      tauri, "build", ...options, "--no-bundle", "--config", '{"bundle":{"externalBin":[]}}', "--", "--locked",
    ], { env });
    run(process.execPath, [tauri, "bundle", ...options], { env });
  } else {
    run(process.execPath, [tauri, "build", ...options, "--", "--locked"], { env });
  }
  if (previousNsis !== null) {
    verifyNewWindowsNsis(windowsNsis, previousNsis);
  }
  console.log(`デスクトップ配布物の保存先 ${join(profile, "bundle")}`);
}

/** コンパイル済みの拡張だけを選び、アーカイブにテストや開発依存関係を含めない。 */
function javascriptFiles(directory) {
  return readdirSync(directory, { withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith(".js")).map((entry) => entry.name).sort();
}

/** VSIXと展開可能なChrome拡張ZIPを、アプリと同じバージョンで作る。 */
function buildExtensions() {
  const output = join(targetDirectory, "release-extensions");
  mkdirSync(output, { recursive: true });
  const staging = mkdtempSync(join(output, "stage-"));
  try {
    packageExtensions(output, staging);
  } finally {
    const resolved = realpathSync(staging);
    if (dirname(resolved) !== realpathSync(output) || !basename(resolved).startsWith("stage-")) {
      throw new Error("拡張の作業フォルダーの場所を確認できませんでした。");
    }
    rmSync(resolved, { recursive: true, force: true });
  }
}

/** 既存の開発成果物を使わず、今回のコンパイルに含まれるファイルだけを梱包する。 */
function packageExtensions(output, staging) {
  const vscode = join(root, "extensions", "vscode");
  const chrome = join(root, "extensions", "chrome");
  const { version } = JSON.parse(readFileSync(join(root, "src-tauri", "tauri.conf.json"), "utf8"));
  const manifest = JSON.parse(readFileSync(join(vscode, "package.json"), "utf8"));
  const stage = join(staging, "vscode");
  const chromeOutput = join(staging, "chrome");
  for (const [extension, destination] of [[vscode, join(stage, "out")], [chrome, chromeOutput]]) {
    run(process.execPath, [
      join(extension, "node_modules", "typescript", "bin", "tsc"),
      "--project", join(extension, "tsconfig.json"), "--outDir", destination,
    ]);
  }
  const compiled = javascriptFiles(join(stage, "out"));
  if (!compiled.includes("extension.js")) {
    throw new Error("VS Code拡張を先にコンパイルしてください。");
  }
  const extension = { ...manifest };
  for (const field of ["devDependencies", "scripts", "private"]) {
    delete extension[field];
  }
  extension.version = version;
  extension.displayName = "TimeInlay";
  extension.description = "TimeInlayのプロジェクトにVS Codeの作業時間を記録します。";
  extension.contributes.commands = extension.contributes.commands.filter(({ command }) =>
    command === "timeinlay.startCatalogRecording" || command === "timeinlay.stopCatalogRecording");
  const viewIcon = "media/clock.svg";
  mkdirSync(dirname(join(stage, viewIcon)), { recursive: true });
  copyFileSync(join(vscode, viewIcon), join(stage, viewIcon));
  copyFileSync(join(root, "LICENSE"), join(stage, "LICENSE"));
  extension.files = ["README.md", "LICENSE", viewIcon, ...compiled.map((name) => `out/${name}`)];
  writeFileSync(join(stage, "package.json"), JSON.stringify(extension, null, 2));
  writeFileSync(join(stage, "README.md"),
    "# TimeInlay\n\nVS Codeの作業をTimeInlayのプロジェクトへ記録します。\n\n" +
    "1. TimeInlay 本体で自動計測をオンにし、作業フォルダーを「VS Code のフォルダー」として登録します。\n" +
    "   Mac では「システム設定」→「プライバシーとセキュリティ」→「アクセシビリティ」で Visual Studio Code をオンにします。許可は VS Code 全体に適用されます。\n" +
    "2. VS Code 左側の時計か下部の「TimeInlay」をクリックし、「接続する」を押します。\n" +
    "3. 選択画面が開いたら、Mac では TimeInlay.app を選びます。候補にない場合は「別の場所から選ぶ…」からアプリ本体を指定します。Windows ではインストール先の timeinlay-prototype.exe を選びます。\n" +
    "4. 「接続済み」になったら、登録したフォルダー内のファイルをエディターで操作します。\n\n" +
    "VS Code 内の Codex の計測は初期設定でオフです。Mac では TimeInlay 本体と拡張の両方に 0.1.4 以上が必要です。旧版から更新したら本体と VS Code を再起動してください。\n\n" +
    "登録したローカルフォルダーを1つだけ開き、時計パネルで「Codex の計測をオンにする」を押します。入力欄で新しく操作し、ステータスバーの「Codex 計測中」を確認します。前面で生成中の間は無操作でも計測が続きます。指示や回答の本文は保存しません。\n\n" +
    "パネルから次回起動時の自動接続を設定できます。今の接続を終了するときは「接続を解除」を押します。\n");
  run(process.execPath, [
    vsce, "package", "--no-dependencies", "--allow-missing-repository",
    "--out", join(output, `TimeInlay-VSCode-${version}.vsix`),
  ], { cwd: stage });

  const chromeManifest = JSON.parse(readFileSync(join(chrome, "manifest.json"), "utf8"));
  const chromeFiles = javascriptFiles(chromeOutput);
  if (!chromeFiles.includes(chromeManifest.background.service_worker)) {
    throw new Error("Chrome拡張を先にコンパイルしてください。");
  }
  chromeManifest.version = version;
  chromeManifest.icons = { 128: "icon.png" };
  const archive = Object.fromEntries(chromeFiles.map((name) => [name, readFileSync(join(chromeOutput, name))]));
  archive["manifest.json"] = Buffer.from(JSON.stringify(chromeManifest, null, 2));
  archive["icon.png"] = readFileSync(join(root, "src-tauri", "icons", "icon.png"));
  archive["LICENSE.txt"] = readFileSync(join(root, "LICENSE"));
  writeFileSync(join(output, `TimeInlay-Chrome-${version}.zip`), zipSync(archive));
  console.log(`拡張の配布物の保存先 ${output}`);
}

try {
  if (process.argv[2] === "app" && process.argv.length === 3) {
    buildDesktop();
  } else if (process.argv[2] === "extensions" && process.argv.length === 3) {
    buildExtensions();
  } else {
    throw new Error("配布物の種別に app または extensions を指定してください。");
  }
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}

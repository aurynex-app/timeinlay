import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(import.meta.url);
const root = resolve(dirname(script), "../..");
const licenses = join(dirname(script), "licenses");

// metadata ではビルド時だけ有効な機能が混ざるため、配布対象は tree で決める。
export function normalPackages(metadata, tree) {
  const packages = new Map(metadata.packages.map(pkg => [pkg.name + " v" + pkg.version, pkg]));
  const result = new Set();
  for (const line of tree.trim().split(/\r?\n/)) {
    const key = line.split(" (")[0];
    const pkg = packages.get(key);
    if (!pkg) throw new Error("依存元を特定できません: " + line);
    if (!pkg.source && ["timeinlay-prototype", "timeinlay-report"].includes(pkg.name)) continue;
    if (pkg.source !== "registry+https://github.com/rust-lang/crates.io-index") {
      throw new Error("取得元とライセンスの確認が必要です: " + key);
    }
    result.add(pkg);
  }
  return [...result];
}

function read(path) {
  const text = readFileSync(path, "utf8").replaceAll("\r\n", "\n").trimEnd();
  if (!text || /[\u0000\ufffd]/.test(text)) throw new Error("原文を読み取れません: " + path);
  return text;
}

// 公開 crate に原文がない場合は、その版の .cargo_vcs_info.json に対応する上流を確認。
// 更新時に別の版へ古い原文を流用しない。
function supplements(pkg) {
  const name = pkg.name + "@" + pkg.version;
  const files = {};
  const copy = file => read(join(licenses, file));
  if (name === "alloc-stdlib@0.2.4") {
    files["dropbox/rust-alloc-no-stdlib/LICENSE"] = copy("alloc-stdlib.txt");
  } else if (/^unic-(ucd-ident|ucd-version|char-property|char-range|common)@0\.9\.0$/.test(name)) {
    files["open-i18n/rust-unic/COPYRIGHT.md"] = copy("unic-copyright.txt");
    files["open-i18n/rust-unic/LICENSE-MIT"] = copy("MIT.txt");
  } else if ([
    "objc2@0.6.5", "objc2-encode@4.1.0", "objc2-exception-helper@0.1.1",
    "block2@0.6.2", "dispatch2@0.3.1",
    ...["app-kit", "core-foundation", "core-graphics", "foundation", "io-surface", "web-kit"]
      .map(framework => "objc2-" + framework + "@0.3.2"),
  ].includes(name)) {
    files["madsmtm/objc2/LICENSE.md"] = copy("objc2.txt");
    files["MIT"] = copy("MIT.txt");
  } else if (/^webview2-com(-sys)?@0\.38\.2$/.test(name)) {
    files["wravery/webview2-rs/LICENSE"] = copy("webview2-rs.txt");
    if (pkg.name === "webview2-com-sys") {
      files["https://www.nuget.org/packages/Microsoft.Web.WebView2/1.0.3650.58/License"] =
        copy("webview2-loader.txt");
    }
  } else if (pkg.name === "webview2-com-sys") {
    throw new Error("同梱 WebView2 Loader の版とライセンスを確認してください");
  }
  return files;
}

function licenseTexts(pkg) {
  const dir = dirname(pkg.manifest_path);
  const files = supplements(pkg);
  const names = readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter(file => file.isFile() && /^(?:licen[sc]e|copying|copyright|notice|unlicense)(?:[-_.].*)?$/i.test(file.name)
      && !file.name.endsWith(".rs"))
    .map(file => relative(dir, join(file.parentPath, file.name)).replaceAll("\\", "/"))
    .sort();
  if (!Object.keys(files).length && !names.some(name => /^(licen[sc]e|copying|unlicense)(?!\.spdx)/i.test(name))) {
    throw new Error("ライセンス原文がありません");
  }
  if (pkg.license?.includes(" AND ")) {
    const required = new Map([
      ["brotli@8.0.4", ["LICENSE.BSD-3-Clause", "LICENSE.MIT"]],
      ["dpi@0.1.2", ["LICENSE", "LICENSE-LIBM-MIT"]],
    ]).get(pkg.name + "@" + pkg.version);
    if (!required?.every(file => names.includes(file))) {
      throw new Error("すべてのライセンス原文を確認してください: " + pkg.license);
    }
  }
  for (const file of names) files[file] = read(join(dir, file));
  if (pkg.name === "libsqlite3-sys") {
    const header = read(join(dir, "sqlite3", "sqlite3.h"));
    const version = header.match(/^#define SQLITE_VERSION\s+"([\d.]+)"/m)?.[1];
    const notice = header.match(/^\*\* The author disclaims copyright[^]*?(?=\n\*{5})/m)?.[0];
    if (!version || !notice) throw new Error("同梱 SQLite の版と著作権表示を確認してください");
    files["SQLite " + version + " (https://www.sqlite.org/copyright.html)"] = notice;
  }
  return files;
}

export function renderNotices(target, packages) {
  const lines = [
    "TimeInlay — Third-party notices", "Target: " + target, "",
    "Rust dependencies of the application and its helper programs are listed below.",
    "For MPL-2.0 components, obtain the unmodified source code from the respective",
    "download URLs below. Numbers in brackets refer to the full texts at the end.", "",
  ];
  const texts = new Map();
  const errors = [];
  const unique = new Map(packages.map(pkg => [pkg.name + " " + pkg.version, pkg]));
  for (const name of [...unique.keys()].sort()) {
    const pkg = unique.get(name);
    try {
      const files = licenseTexts(pkg);
      lines.push(name + " (" + (pkg.license || "see license text") + ")",
        "https://crates.io/api/v1/crates/" + pkg.name + "/" + pkg.version + "/download");
      for (const [file, text] of Object.entries(files)) {
        if (!texts.has(text)) texts.set(text, texts.size + 1);
        lines.push("  [" + texts.get(text) + "] " + file);
      }
      lines.push("");
    } catch (error) {
      errors.push(name + ": " + error.message);
    }
  }
  if (!texts.size || errors.length) throw new Error("配布用ライセンスの確認が必要です\n" + errors.join("\n"));
  for (const [text, number] of texts) lines.push("========== [" + number + "] ==========", "", text, "");
  return lines.join("\n");
}

if (process.argv[1] && resolve(process.argv[1]) === script) {
  const [, , target, output = join(root, "target/release-sidecars/THIRD_PARTY_NOTICES.txt")] = process.argv;
  if (!target) throw new Error("node tools/release/third-party-notices.mjs <target> [output]");
  const packages = ["Cargo.toml", "src-tauri/Cargo.toml"].flatMap(manifest => {
    const cargo = (...args) => execFileSync("cargo", [
      ...args, "--locked", "--manifest-path", manifest, "--color", "never",
    ], { cwd: root, encoding: "utf8", maxBuffer: 32 * 1024 * 1024 });
    const metadata = cargo("metadata", "--format-version", "1", "--filter-platform", target);
    const tree = cargo("tree", "--target", target, "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}");
    return normalPackages(JSON.parse(metadata), tree);
  });
  const notices = renderNotices(target, packages);
  mkdirSync(dirname(output), { recursive: true });
  writeFileSync(output, notices);
  console.log("Third-party notices: " + output);
}

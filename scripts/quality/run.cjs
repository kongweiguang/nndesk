// @author kongweiguang
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { createHash } = require("node:crypto");
const { selectTrials } = require("./gate.cjs");
const { save, labels } = require("./report.cjs");
const { measure } = require("./session.cjs");
const { launch } = require("./browser.cjs");

// 记录实际运行的可执行文件、网页构建 ID 和测试程序指纹，避免仅凭仓库版本号误认未提交的改动。
function fingerprint(file) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

// 每个控制端使用相同的图。复制判据与原图，使归档在下次修改门槛后仍能独立复核。
function manifest(root, browser, {exe, server, web}) {
  const chart = path.resolve(__dirname, "../../crates/nndesk-desktop/tests/suites/quality/office.png");
  fs.copyFileSync(chart, path.join(root, "office.png"));
  fs.copyFileSync(path.join(__dirname, "README.md"), path.join(root, "criteria.md"));
  let buildId = null;
  if (web) {
    const source = fs.readFileSync(path.join(web, "transport.js"), "utf8");
    const match = source.match(/const WASM_BUILD_ID = "([a-f0-9]{12})"/);
    assert.ok(match, "网页未注入构建标识");
    buildId = match[1];
  }
  const info = {
    started: new Date().toISOString(), platform: process.platform, arch: process.arch,
    browser: browser?.version() ?? null, node: process.version, web: buildId, capKbps: 50000,
    sha256: {host: fingerprint(exe), server: fingerprint(server), chart: fingerprint(chart)},
  };
  fs.writeFileSync(path.join(root, "manifest.json"), JSON.stringify(info, null, 2));
}

// 只串行测量，避免同机编码、解码或编译相互争抢资源。单项失败后继续收集其他路径。
async function main() {
  const [root, exe, server, web, ...args] = process.argv.slice(2);
  const {selected, needsWeb} = selectTrials(args);
  const binaries = {exe, server, web: needsWeb ? web : null};
  const rows = [];
  const stop = new AbortController();
  for (const signal of ["SIGINT", "SIGTERM"]) process.once(signal, () => stop.abort());
  const browser = needsWeb ? await launch() : null;
  try {
    manifest(root, browser, binaries);
    let code = save(root, rows);
    for (const trial of selected) {
      if (stop.signal.aborted) break;
      const dir = path.join(root, trial.id);
      fs.mkdirSync(dir);
      let result;
      try {
        result = await measure(trial, dir, binaries, browser, stop.signal);
      } catch (error) {
        fs.writeFileSync(path.join(dir, "error.txt"), String(error.stack || error));
        result = {status: "error", error: error.message};
      }
      rows.push({...trial, ...result});
      code = save(root, rows);
      console.log(rows.length + "/" + selected.length, trial.id, labels[result.status], result.error || "");
    }
    console.log("验收报告", path.join(root, "report.md"));
    process.exitCode = code;
  } finally {
    await browser?.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 2;
});

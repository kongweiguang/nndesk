// @author kongweiguang
const assert = require("node:assert/strict");

// 分辨率、画面负载和网络各自固定，只换控制端与实际传输路径。逆序复跑减少热机顺序偏差。
function buildMatrix() {
  const cases = [];
  for (const [size, motion] of [["2k", "scroll"], ["4k", "dense"]]) {
    for (const [link, kbps] of [["direct", 0], ["relay", 3000], ["relay", 5000], ["relay", 0]]) {
      for (const viewer of ["native", "web"]) {
        const route = viewer + "-" + link;
        cases.push({ name: [route, kbps || "fast", size].join("-"), route, kbps, size, motion });
      }
    }
  }
  return [1, 2].flatMap(round => (round === 1 ? cases : [...cases].reverse())
    .map(c => ({...c, round, id: c.name + "-" + round})));
}
const matrix = buildMatrix();

// 构建脚本和执行入口共用同一份场次选择。只测原生时跳过网页依赖，空参数仍表示完整验收。
function selectTrials(args) {
  const selected = args.length === 0 ? matrix : matrix.filter(c => args.includes(c.id));
  assert.ok(!args.length || selected.length === args.length, "未知或重复的测试编号");
  return {selected, needsWeb: selected.some(c => c.route.startsWith("web-"))};
}

// 0 为完整通过，1 为已测出不达标，2 为缺证据或运行异常。子集不能冒充完整验收。
function outcome(rows) {
  const ids = new Set(rows.map(r => r.id));
  if (rows.length !== matrix.length || !matrix.every(c => ids.has(c.id))) return 2;
  if (rows.some(r => !["pass", "fail"].includes(r.status))) return 2;
  return rows.every(r => r.status === "pass") ? 0 : 1;
}

// 门槛只在 Rust 定义。这里核对报告内部一致性、实际出口和独立测试进程的退出原因。
function credit(trial, report, exit, meter, rejected) {
  assert.equal(report.profile, trial.kbps ? "Office" : "Fast");
  const results = [report.moving.legible, report.moving.fluent, report.resting.legible,
    report.prompt, report.resumed.legible, report.resumed.fluent];
  assert.ok(results.every(v => typeof v === "boolean"), "缺少验收项");
  assert.equal(report.passed, results.every(Boolean));
  assert.equal(exit, report.passed ? 0 : 101, "异常结束");
  assert.equal(rejected, !report.passed, "未按预期完成联合断言");
  if (trial.kbps) {
    assert.ok(meter.bytes >= 32768 && meter.peakKbps > 0, "限速器未观察到足够的中继流量");
    assert.ok(meter.peakKbps <= trial.kbps * 1.02, "实测出口明显超限");
  }
  return report.passed ? "pass" : "fail";
}

// 构建阶段会切换工作目录。外部产物只接受绝对路径，原生场次不额外要求 Web 环境。
function webMode(needsWeb, dist) {
  if (!needsWeb) return "native";
  if (!dist) return "build";
  assert.ok(require("node:path").isAbsolute(dist), "NNDESK_QUALITY_WEB_DIST 需要绝对路径");
  return "prebuilt";
}

module.exports = { matrix, outcome, credit, selectTrials, webMode };

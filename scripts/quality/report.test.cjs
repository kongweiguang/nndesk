// @author kongweiguang
const {test} = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const {matrix} = require("./gate.cjs");
const {save} = require("./report.cjs");

test("报告保留分项结论和缺项，不为根本没有收到的静态图生成链接", t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "quality-report-"));
  t.after(() => fs.rmSync(dir, {recursive: true, force: true}));
  const motion = {legible: true, fluent: true, fps: 53.1, weakest_line_f1: 91.5};
  const data = {moving: motion, resumed: motion, prompt: true, resting: {legible: false}};
  const missing = {...matrix[0], status: "fail", report: data};
  const stalled = {...matrix[1], status: "fail", report: {...data, resting: {legible: true}, prompt: false}};
  assert.equal(save(dir, [missing, stalled, {...matrix[2], status: "error"}]), 2);
  const text = fs.readFileSync(path.join(dir, "report.md"), "utf8");
  assert.ok(text.includes("证据不全"));
  assert.ok(text.includes("| 文字 | 53.1 / 53.1"));
  assert.ok(text.includes("| 流畅度 | 53.1 / 53.1"));
  assert.ok(!text.includes("resting.png"));
  assert.ok(text.includes(matrix[2].id + "/error.txt"));
});

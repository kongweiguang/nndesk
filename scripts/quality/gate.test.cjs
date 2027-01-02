// @author kongweiguang
const { test } = require("node:test");
const assert = require("node:assert/strict");
const { matrix, outcome, credit, selectTrials } = require("./gate.cjs");

test("纯原生排查无须浏览器，混合或完整验收仍需 Web，缺项绝不标成通过", () => {
  const id = "native-relay-5000-4k-1";
  const solo = selectTrials([id]);
  assert.deepEqual(solo.selected.map(c => c.id), [id]);
  assert.equal(solo.needsWeb, false);
  assert.equal(outcome([{id, status: "pass"}]), 2);
  assert.equal(selectTrials([id, "web-direct-fast-2k-2"]).needsWeb, true);
  assert.deepEqual(selectTrials([]), {selected: matrix, needsWeb: true});
  assert.throws(() => selectTrials([id, id]), /重复/);
  assert.throws(() => selectTrials(["native-direct-fast-8k-1"]), /未知/);
});

test("两个控制端均覆盖低速、高速与直连，每组首尾各一次", () => {
  assert.equal(matrix.length, 32);
  const ids = matrix.map(c => c.id);
  assert.equal(new Set(ids).size, ids.length);
  for (const viewer of ["native", "web"]) {
    for (const [route, kbps] of [["direct", 0], ["relay", 0], ["relay", 3000], ["relay", 5000]]) {
      for (const [size, motion] of [["2k", "scroll"], ["4k", "dense"]]) {
        assert.deepEqual(matrix.filter(c =>
          c.route === viewer + "-" + route && c.kbps === kbps && c.size === size && c.motion === motion
        ).map(c => c.round), [1, 2]);
      }
    }
  }
});

test("任一轮仅达标一半、证据缺失、重复或出错都不能让全套放行", () => {
  const ok = matrix.map(c => ({ id: c.id, status: "pass" }));
  assert.equal(outcome(ok), 0);
  assert.equal(outcome([...ok.slice(1), { ...ok[0], status: "fail" }]), 1);
  assert.equal(outcome([...ok.slice(1), { ...ok[0], status: "error" }]), 2);
  assert.equal(outcome([...ok.slice(1), ok[1]]), 2);
  assert.equal(outcome(ok.slice(1)), 2);
  assert.equal(outcome([]), 2);
});

test("不拿结束码不一致、断言前崩溃和未被限速器观察到的流量充数", () => {
  const trial = matrix.find(c => c.kbps === 3000);
  const metrics = { bytes: 250000, peakKbps: 2900 };
  const motion = { legible: true, fluent: true };
  const report = { profile: "Office", moving: motion, resting: {legible: true}, resumed: motion,
    prompt: true, passed: true };
  assert.equal(credit(trial, report, 0, metrics, false), "pass");
  const failed = { ...report, passed: false, moving: {...motion, legible: false} };
  assert.equal(credit(trial, failed, 101, metrics, true), "fail");
  assert.throws(() => credit(trial, failed, 101, metrics, false));
  assert.throws(() => credit(trial, failed, 0, metrics, true));
  assert.throws(() => credit(trial, {...failed, passed: true}, 0, metrics, false));
  assert.throws(() => credit(trial, report, 0, {...metrics, bytes: 0}, false));
  assert.throws(() => credit(trial, report, 0, {...metrics, peakKbps: 4000}, false));
  assert.throws(() => credit(trial, {...report, profile: "Fast"}, 0, metrics, false));
});

test("可用独立构建的旧版 Web 复核客户端，禁止把相对路径误解为构建目录", () => {
  const { webMode } = require("./gate.cjs");
  const dir = require("node:path").resolve("dist");
  assert.equal(webMode(true), "build");
  assert.equal(webMode(true, dir), "prebuilt");
  assert.equal(webMode(false, dir), "native");
  assert.equal(webMode(false, "dist"), "native");
  assert.throws(() => webMode(true, "dist"), /绝对路径/);
});

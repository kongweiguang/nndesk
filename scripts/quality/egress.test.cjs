// @author kongweiguang
const test = require("node:test");
const assert = require("node:assert/strict");
const { Rate } = require("./egress.cjs");

test("并发连接共享一条出口，计量按实际滑动一秒，空闲时不能攒下无限突发额度", async () => {
  for (const kbps of [3000, 5000]) {
    let clock = 0;
    const meter = new Rate(kbps, () => clock, async delta => { clock += delta; });
    const send = async () => {
      for (let i = 0; i < 200; i++) await meter.write(2048, () => true);
    };
    await Promise.all([send(), send()]);
    assert.ok(clock >= 819200 * 8 / kbps - 1);
    assert.equal(meter.stats().bytes, 819200);
    assert.ok(Math.abs(meter.stats().peakKbps - kbps) <= 18);
    clock += 5000;
    const start = clock;
    await send();
    assert.ok(clock - start >= 409600 * 8 / kbps - 3);
    await meter.write(2048, () => false);
    assert.equal(meter.stats().bytes, 1228800);
  }
});

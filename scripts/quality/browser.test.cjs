// @author kongweiguang
const test = require("node:test");
const assert = require("node:assert/strict");
const { selectMode, observe } = require("./browser.cjs");

test("旧表单既没有中继开关也没有传输入口时，只能实测直连", async () => {
  const absent = {count: async () => 0};
  await selectMode(absent, absent, false);
  await assert.rejects(selectMode(absent, absent, true), /中继/);
});

test("不改变默认画质，选中仅走中继后还需核对实际收到的视频包", async () => {
  let forced = false;
  const checkbox = {
    count: async () => 1,
    isChecked: async () => forced,
    setChecked: async value => { forced = value; },
  };
  const clarity = {count: async () => 1, isChecked: async () => false};
  await selectMode(checkbox, clarity, true);
  assert.equal(forced, true);
  await selectMode(checkbox, clarity, false);
  assert.equal(forced, false);
  await assert.rejects(selectMode(checkbox, {...clarity, isChecked: async () => true}, false));
});

test("旧协助表单通过传输层已有的 forceRelay 发起中继，只对缺少开关的中继场次生效", async () => {
  const absent = {count: async () => 0};
  let attempts = 0;
  const fallback = async () => { attempts++; };
  assert.equal(await selectMode(absent, absent, true, fallback), "transport");
  assert.equal(await selectMode(absent, absent, false, fallback), "default");
  const present = {count: async () => 1, setChecked: async () => {}};
  assert.equal(await selectMode(present, absent, true, fallback), "checkbox");
  assert.equal(attempts, 1);
});

test("旧网页缺少可用的传输层时报告未完成，不回退为直连", async () => {
  const absent = {count: async () => 0};
  const unavailable = async () => { throw new Error("缺少传输入口"); };
  await assert.rejects(selectMode(absent, absent, true, unavailable), /缺少传输入口/);
});

test("采样保留解码器递归重放候选关键帧时的标志、实例与返回值", async () => {
  class Decoder {
    // 新版 Web 在连续帧确认流重启后，通过同一入口重放此前暂存的候选帧。
    decodePacket(packet, replay = false) {
      if (packet.frameSeq === 2) return this.decodePacket(this.candidate, true);
      if (replay) this.accepted = packet;
      return replay;
    }
  }
  const modules = {
    "./media.js": { DisplayVideoDecoder: Decoder },
    "./webrtc_p2p.js": { WebRtcP2pUpgrade: class {} },
    "./popout.js": { SessionPopoutManager: class {} },
  };
  // 模拟页面独立的全局对象，与 Playwright 一样在没有 Node 闭包的环境内运行。
  const install = require("node:vm").runInNewContext(`(${observe})`, {
    window: {}, RTCPeerConnection: class {},
    OffscreenCanvas: class { getContext() { return {}; } },
  });
  await install({spec: {width: 1, height: 1}}, name => modules[name]);
  const decoder = new Decoder();
  const key = {frameSeq: 1, timestampUs: 1000};
  decoder.candidate = key;
  assert.equal(decoder.decodePacket(key), false);
  assert.equal(decoder.decodePacket({frameSeq: 2, timestampUs: 2000}), true);
  assert.equal(decoder.accepted, key);
});

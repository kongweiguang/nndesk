// @author kongweiguang
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");

// 函数在隔离的 Chromium 标签页执行。按视频包对象区分实际路径，按帧号关联成功绘制的主画面。
async function observe({size, spec}, load = url => import(url)) {
  const { WebRtcP2pUpgrade } = await load("./webrtc_p2p.js");
  const { DisplayVideoDecoder } = await load("./media.js");
  const { SessionPopoutManager } = await load("./popout.js");
  const state = window.lab = { frames: [], crops: [], errors: [], origin: 0, finished: false };
  const rtc = new WeakSet();
  const packets = new Map();
  const {left, top, width, height, periodUs, stopUs, resumeUs} = spec;
  const ctx = new OffscreenCanvas(width, height).getContext("2d", {willReadFrequently: true});
  const pixels = new Uint8Array(width * height);
  const now = () => Math.round((performance.timeOrigin + performance.now()) * 1000);
  let bucket = -1, resumed = false;
  // 本机测试只需主机候选，禁止浏览器联系外部 STUN 或 TURN。
  window.RTCPeerConnection = class extends RTCPeerConnection {
    constructor(options) { super({...options, iceServers: []}); }
  };
  const start = WebRtcP2pUpgrade.prototype.start;
  WebRtcP2pUpgrade.prototype.start = function (...args) {
    state.rtcStarted = true;
    const onVideo = this.onVideo;
    this.onVideo = pkt => {
      rtc.add(pkt);
      return onVideo(pkt);
    };
    return start.apply(this, args);
  };
  const decode = DisplayVideoDecoder.prototype.decodePacket;
  DisplayVideoDecoder.prototype.decodePacket = function (pkt, ...args) {
    packets.set(String(pkt.frameSeq), { source_us: Number(pkt.timestampUs), direct: rtc.has(pkt) });
    // 流重启时解码器会带重放标志再次调用此入口，采样不能令候选帧再次被暂存。
    return decode.call(this, pkt, ...args);
  };
  const acknowledge = SessionPopoutManager.prototype.acknowledgeFrame;
  SessionPopoutManager.prototype.acknowledgeFrame = function (id, seq, surface) {
    if (surface === "main" && !state.finished) {
      const at_us = now();
      const data = packets.get(String(seq));
      if (!data || !Number.isSafeInteger(data.source_us)) {
        state.errors.push("主画面缺少有效采集时间");
      } else if (this.mainCanvas.width !== size[0] || this.mainCanvas.height !== size[1]) {
        state.errors.push("解码尺寸与试验参数不符");
      } else {
        const elapsed = data.source_us - state.origin;
        const key = Math.floor(at_us / periodUs);
        const afterIdle = state.origin > 0 && elapsed >= resumeUs;
        const sampled = key !== bucket || (elapsed >= stopUs && elapsed < resumeUs)
          || (afterIdle && !resumed);
        resumed ||= afterIdle;
        bucket = key;
        state.frames.push({ ...data, at_us, sampled });
        if (sampled) {
          ctx.drawImage(this.mainCanvas, left, top, width, height, 0, 0, width, height);
          const rgba = ctx.getImageData(0, 0, width, height).data;
          for (let i = 0; i < pixels.length; i++) pixels[i] = rgba[i * 4 + 1];
          state.crops.push(pixels.toBase64());
        }
      }
    }
    return acknowledge.call(this, id, seq, surface);
  };
}

// 旧版协助表单没有开关，设备列表已经在使用这一连接参数。仅在本次隔离会话中
// 设置相同参数，不替换拨号、选路或收帧逻辑。未能应用时由实测端拒绝这场结果。
async function forceLegacyRelay() {
  const { NnDeskHybridTransport } = await import("./transport.js");
  const transport = NnDeskHybridTransport?.prototype;
  const connect = transport?.connect;
  if (typeof connect !== "function") throw new Error("当前网页没有可用的强制中继入口");
  transport.connect = function (options, ...args) {
    window.lab.forced = true;
    return connect.call(this, {...options, forceRelay: true}, ...args);
  };
}

// 优先用页面入口，旧版只对强制中继场次补传参数。两种方式都要检查视频包的实际路径。
async function selectMode(force, clarity, relay, fallback) {
  if (await clarity.count()) assert.equal(await clarity.isChecked(), false);
  if (await force.count()) {
    await force.setChecked(relay);
    return "checkbox";
  }
  if (!relay) return "default";
  assert.ok(fallback, "当前网页无法强制中继");
  await fallback();
  return "transport";
}

// 不使用用户日常浏览器、登录态或缓存。保持产品默认画质，只按测试用例选择是否强制中继。
async function prepare(browser, base, trial) {
  const context = await browser.newContext({
    viewport: {width: 1440, height: 900}, deviceScaleFactor: 1, serviceWorkers: "block",
  });
  try {
    await context.route("**/*", route => new URL(route.request().url()).origin === base
      ? route.continue() : route.abort());
    const page = await context.newPage();
    const errors = [];
    page.on("pageerror", e => errors.push(e.message));
    page.setDefaultTimeout(10000);
    await page.goto(base + "/web/");
    await page.waitForFunction(() => typeof document.querySelector("#assist-form").onsubmit === "function");
    const size = trial.size === "4k" ? [3840, 2160] : [2560, 1440];
    const key = await page.evaluate(async () => {
      const {ensureWasmLoaded} = await import("./transport.js");
      const wasm = await ensureWasmLoaded();
      return wasm.get_or_create_browser_identity().endpoint_id;
    });
    const relay = trial.route === "web-relay";
    const mode = await selectMode(page.locator("#assist-force-relay"),
      page.locator("#assist-text-clarity"), relay, () => page.evaluate(forceLegacyRelay));
    return { key, page, size, errors, mode, relay, close: () => context.close() };
  } catch (error) {
    await context.close();
    throw error;
  }
}

// 采集期间不向 Node 回传截图。完整覆盖两个运动窗口及静止期后一次性交付证据，再主动断开。
async function record(viewer, host, dir) {
  const {page, errors} = viewer;
  const [, target] = await host.until(/LAB_READY ([0-9a-f]{64}) /);
  const [, json] = await host.until(/LAB_SAMPLE (\{[^\n]+\})/);
  const spec = JSON.parse(json);
  await page.evaluate(observe, {size: viewer.size, spec});
  await page.locator("#assist-target").fill(target);
  await page.locator("#btn-assist-connect").click();
  const [, origin] = await host.until(/LAB_ORIGIN (\d+)\s/);
  await page.evaluate(us => { window.lab.origin = us; }, Number(origin));
  await page.waitForFunction(finishUs =>
    (performance.timeOrigin + performance.now()) * 1000 >= window.lab.origin + finishUs,
    spec.finishUs, { timeout: 28000, polling: 100 });
  const data = await page.evaluate(() => {
    const lab = window.lab;
    lab.finished = true;
    const text = id => document.getElementById(id).textContent;
    return { ...lab, path: text("hud-path"), codec: text("hud-codec"),
      closed: document.querySelector("#session-view").hidden || !document.querySelector("#stage-banner").hidden };
  });
  fs.writeFileSync(path.join(dir, "browser.json"), JSON.stringify({
    mode: viewer.mode, forced: !!data.forced, rtcStarted: !!data.rtcStarted,
    path: data.path, codec: data.codec, closed: data.closed, errors: [...errors, ...data.errors],
  }));
  if (viewer.mode === "transport") assert.ok(data.forced, "未应用传输层强制中继参数");
  if (viewer.relay) assert.ok(!data.rtcStarted, "强制中继时仍发起了 WebRTC 直连");
  assert.deepEqual([...errors, ...data.errors].slice(0, 2), [], "网页绘制或脚本出错");
  assert.ok(!data.closed && data.frames.length > 0, "浏览器未正常完成会话");
  fs.writeFileSync(path.join(dir, "frames.json"), JSON.stringify(data.frames));
  fs.writeFileSync(path.join(dir, "green.bin"), Buffer.concat(data.crops.map(s => Buffer.from(s, "base64"))));
  const menu = page.locator("#menu-disconnect");
  if (!await menu.isVisible()) await page.locator("#btn-ctrl-center").click();
  await menu.click();
}

// 使用带实际视频解码能力的完整 Chrome 无头模式。
async function launch() {
  const {chromium} = require("playwright");
  return chromium.launch({executablePath: process.env.CHROME || chromium.executablePath(),
    headless: true, args: ["--disable-background-networking", "--disable-component-update",
      "--no-first-run", "--no-proxy-server"]});
}

module.exports = { prepare, record, launch, selectMode, observe };

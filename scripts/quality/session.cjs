// @author kongweiguang
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once, EventEmitter } = require("node:events");
const fs = require("node:fs");
const net = require("node:net");
const path = require("node:path");
const { setTimeout: delay } = require("node:timers/promises");
const { credit } = require("./gate.cjs");
const { prepare, record } = require("./browser.cjs");
const { shape } = require("./egress.cjs");
const loopback = "127.0.0.1";

// 独立进程在空目录中运行，以真实就绪事件同步，保留完整日志。超时或取消只回收本次进程。
function start(dir, name, command, args, extra) {
  const env = {...process.env};
  for (const k of Object.keys(env)) if (k.startsWith("NNDESK_")) delete env[k];
  const child = spawn(command, args, {
    cwd: dir, stdio: ["ignore", "pipe", "pipe"],
    env: {...env, NO_PROXY: loopback + ",localhost", no_proxy: loopback + ",localhost", ...extra},
  });
  const signal = new EventEmitter();
  const output = fs.createWriteStream(path.join(dir, name + ".log"));
  let text = "", status;
  const capture = data => {
    output.write(data);
    text = (text + data).slice(-64000);
    signal.emit("change");
  };
  for (const stream of [child.stdout, child.stderr]) stream.setEncoding("utf8").on("data", capture);
  child.on("error", error => capture(error.message));
  const done = new Promise(resolve => child.on("close", (code, cause) => {
    status = cause || code;
    signal.emit("change");
    output.end(() => resolve(status));
  }));
  return {
    get log() { return text; },
    terminate() { if (status === undefined) child.kill("SIGTERM"); },
    async until(pattern) {
      const timeout = AbortSignal.timeout(24000);
      while (!timeout.aborted) {
        const match = text.match(pattern);
        if (match) return match;
        if (status !== undefined) break;
        await once(signal, "change", {signal: timeout});
      }
      throw new Error(name + " 没有就绪，请查看日志");
    },
    async exit(ms) {
      const result = await Promise.race([done, delay(ms, undefined, {ref: false})]);
      assert.notEqual(result, undefined, name + " 会话超时");
      return result;
    },
    async close() {
      if (status === undefined) {
        child.kill("SIGTERM");
        await Promise.race([done, delay(3500, undefined, {ref: false})]);
        if (status === undefined) child.kill("SIGKILL");
      }
      await done;
    },
  };
}

// 同时占用两个回环端口再释放，避免误选相同的端口。
async function ports() {
  const slots = [net.createServer(), net.createServer()];
  try {
    for (const server of slots) {
      server.listen(0, loopback);
      await once(server, "listening");
    }
    return slots.map(s => s.address().port);
  } finally {
    for (const s of slots) if (s.listening) s.close();
  }
}

// 逐场隔离数据库、公钥、网关、端点及浏览器会话。无论通过、未达标或异常，均按逆序关闭。
async function measure(trial, dir, binaries, browser, signal) {
  const [port, relay] = await ports();
  const data = path.join(dir, "gateway-data");
  const gateway = start(dir, "gateway", binaries.server, [
    "--bind", loopback + ":" + port, "--relay-bind", loopback + ":" + relay,
    "--disable-embedded-stun", "--disable-relay-quic", "--data-dir", data,
    ...(binaries.web ? ["--web-dir", binaries.web] : []),
  ], { RUST_LOG: "nndesk_server=info,iroh_relay=warn" });
  const resources = [gateway];
  // 中断时先停两个子进程，网关连接与浏览器上下文仍由 finally 统一释放一次。
  const cancel = () => { for (const r of resources) r.terminate?.(); };
  signal.addEventListener("abort", cancel, {once: true});
  try {
    signal.throwIfAborted();
    await gateway.until(/http_bind[^\n]*127[.]0[.]0[.]1:/);
    const meter = trial.kbps ? await shape(port, trial.kbps) : null;
    if (meter) resources.push(meter);
    const base = "http://" + loopback + ":" + (meter?.port ?? port);
    const check = await fetch(base + "/generate_204", {signal: AbortSignal.timeout(5000)});
    assert.equal(check.status, 204);
    const viewer = trial.route.startsWith("web-") ? await prepare(browser, base, trial) : null;
    if (viewer) resources.push(viewer);
    signal.throwIfAborted();
    const host = start(dir, "host", binaries.exe, [
      "--exact", "relay_browser::local_quality", "--ignored", "--nocapture", "--test-threads=1",
    ], {
      NNDESK_LAB_RELAY: base, NNDESK_LAB_VIEWER: viewer?.key || "",
      NNDESK_LAB_SIZE: trial.size, NNDESK_LAB_MOTION: trial.motion, NNDESK_LAB_CAP: "50000",
      NNDESK_QUALITY_DIR: dir, NNDESK_QUALITY_ROUTE: trial.route, NNDESK_QUALITY_EGRESS: String(trial.kbps),
    });
    resources.push(host);
    if (viewer) await record(viewer, host, dir);
    const exit = await host.exit(viewer ? 16000 : 60000);
    const stats = meter?.stats() ?? null;
    const reportFile = path.join(dir, "quality.json");
    if (!fs.existsSync(reportFile)) throw new Error("未生成有效报告，请检查 host.log");
    const report = JSON.parse(fs.readFileSync(reportFile, "utf8"));
    const rejected = host.log.includes("同一场次的文字和流畅度须同时达标");
    const status = credit(trial, report, exit, stats, rejected);
    return {status, report, stats};
  } finally {
    signal.removeEventListener("abort", cancel);
    const errors = [];
    for (const r of resources.reverse()) {
      try { await r.close(); } catch (err) { errors.push(err); }
    }
    fs.rmSync(data, {recursive: true, force: true});
    for (const file of ["green.bin", "frames.json"]) fs.rmSync(path.join(dir, file), {force: true});
    if (errors.length) throw new AggregateError(errors, "未能清理测试进程");
  }
}

module.exports = { measure };

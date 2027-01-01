// @author kongweiguang
const http = require("node:http");
const net = require("node:net");
const { once } = require("node:events");
const { setTimeout: delay } = require("node:timers/promises");
const host = "127.0.0.1";

// 上下行端点共用一个服务端出口。每块按真实长度计时，最多追赶 2ms 的定时误差，空闲不攒额度。
class Rate {
  constructor(kbps, now = () => performance.now(), wait = delay) {
    this.kbps = kbps;
    this.now = now;
    this.wait = wait;
    this.tail = Promise.resolve();
    this.next = null;
    this.recent = [];
    this.bytes = this.peak = this.window = 0;
  }

  // 将抢占同一出口的写操作串行化。计量从真正写出时开始，连接已经关闭的分块不计入。
  write(bytes, send) {
    this.tail = this.tail.then(async () => {
      const now = this.now();
      this.next = Math.max(this.next ?? now, now - 2) + bytes * 8 / this.kbps;
      const wait = this.next - now;
      if (wait > 0) await this.wait(wait);
      if (!send()) return;
      const at = this.now();
      this.bytes += bytes;
      this.window += bytes;
      this.recent.push({ at, bytes });
      while (this.recent[0].at <= at - 1000) this.window -= this.recent.shift().bytes;
      this.peak = Math.max(this.peak, this.window);
    });
    return this.tail;
  }

  // 十进制 kbps，峰值由任意连续一秒的实际字节数计算。
  stats() { return {bytes: this.bytes, peakKbps: this.peak * 8 / 1000}; }
}

// 独立限速器位于本机 HTTP 网关之外，静态页面正常加载，所有升级连接的服务端出口限速。
async function shape(port, kbps) {
  const meter = new Rate(kbps);
  const sockets = new Set();
  const errors = [];
  const server = http.createServer((req, res) => {
    const proxy = http.request({host, port, path: req.url, method: req.method, headers: req.headers}, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
    });
    proxy.on("error", err => res.destroy(err));
    req.pipe(proxy);
  });
  server.on("upgrade", (req, client, head) => {
    const upstream = net.connect(port, host);
    for (const socket of [client, upstream]) {
      sockets.add(socket);
      socket.setNoDelay();
      socket.once("close", () => {
        sockets.delete(socket);
        client.destroy();
        upstream.destroy();
      });
      socket.on("error", err => {
        if (!["ECONNRESET", "EPIPE"].includes(err.code)) errors.push(err);
      });
    }
    const headers = [req.method + " " + req.url + " HTTP/" + req.httpVersion];
    for (let i = 0; i < req.rawHeaders.length; i += 2) {
      headers.push(req.rawHeaders[i] + ": " + req.rawHeaders[i + 1]);
    }
    upstream.write(headers.join("\r\n") + "\r\n\r\n");
    if (head.length) upstream.write(head);
    client.pipe(upstream);
    forward(upstream, client, meter).catch(err => {
      if (!client.destroyed && !upstream.destroyed) errors.push(err);
      client.destroy();
    });
  });
  server.listen(0, host);
  await once(server, "listening");
  return {
    port: server.address().port,
    stats() {
      if (errors.length) throw errors[0];
      return meter.stats();
    },
    async close() {
      for (const socket of sockets) socket.destroy();
      server.close();
      server.closeAllConnections();
      await once(server, "close");
    },
  };
}

// 分块上界使两条长连接能轮流使用出口，按下游背压停止读取上游。
async function forward(upstream, client, meter) {
  for await (const buffer of upstream) {
    for (let i = 0; i < buffer.length; i += 2048) {
      const part = buffer.subarray(i, i + 2048);
      await meter.write(part.length, () => {
        if (client.destroyed) return false;
        client.write(part);
        return true;
      });
      if (client.destroyed) return;
      if (client.writableNeedDrain) await once(client, "drain");
    }
  }
  client.end();
}

module.exports = { Rate, shape };

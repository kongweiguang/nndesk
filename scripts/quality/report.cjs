// @author kongweiguang
const fs = require("node:fs");
const path = require("node:path");
const { matrix, outcome } = require("./gate.cjs");

const labels = {pass: "达标", fail: "未达标", error: "未完成"};
const number = n => Number.isFinite(n) ? n.toFixed(1) : "—";
const ms = us => us == null ? "—" : number(us / 1000);

// 仅展示已经过 Rust 判定的布尔项。保留原值，不从格式化、四舍五入后的表格再次判断。
function line(root, row) {
  const {id, route, size, kbps, round, report: r} = row;
  const viewer = route.startsWith("web") ? "Web" : "原生";
  const link = route.endsWith("direct") ? "P2P" : kbps ? (kbps / 1000) + " Mbps" : "不限速中继";
  const dir = "./" + id + "/";
  const name = [viewer, link, size.toUpperCase(), "第" + round + "轮"].join(" · ");
  if (!r) return ["[" + name + "](" + dir + "error.txt)", "未完成", ...Array(9).fill("—")];
  const phases = [r.moving, r.resumed];
  const text = phases.every(m => m.legible) && r.resting.legible;
  const smooth = phases.every(m => m.fluent) && r.prompt;
  const failures = [];
  if (!text) failures.push("文字");
  if (!smooth) failures.push("流畅度");
  const pair = fn => phases.map(fn).join(" / ");
  const image = (label, file) => {
    const link = dir + file + ".png";
    return fs.existsSync(path.join(root, link)) ? "[" + label + "](" + link + ")" : label;
  };
  return [
    "[" + name + "](" + dir + "quality.json)", failures.join("、") || labels[row.status],
    pair(m => number(m.fps)), pair(m => String(m.slowest_second)),
    pair(m => ms(m.p95_us)), pair(m => ms(m.longest_us)), pair(m => ms(m.age_p95_us)),
    image(number(r.moving.weakest_line_f1), "moving") + " / " + image(number(r.resumed.weakest_line_f1), "resumed"),
    image(ms(r.resting.stable_us), "resting"), ms(r.resume_us),
    row.stats ? number(row.stats.peakKbps / 1000) : "—",
  ];
}

// 每场结束就写进度。只有完整、逐轮通过的矩阵能产生通过结论。
function save(root, rows) {
  const code = outcome(rows);
  const counts = Object.keys(labels).map(k => rows.filter(r => r.status === k).length);
  const verdict = ["通过", "未通过", "证据不全，不能放行"][code];
  const lines = [
    "# nnDesk 文字与流畅度联合验收",
    "",
    "**" + verdict + "**　已记录 " + rows.length + " / " + matrix.length +
      " 场，达标 " + counts[0] + " 场，未达标 " + counts[1] + " 场，异常 " + counts[2] + " 场。",
    "",
    "每格依次为滚动、恢复后。点击场次查看原始判定，点击文字分数或停读时间查看取样图。— 表示未取得该值或未限速。",
    "2K 为 2560×1440 局部滚动，4K 为 3840×2160 多列滚动。两档使用同一张[小字原图](./office.png)。",
    "原生统计提交渲染前取出的新帧，Web 统计主画布成功绘制的新帧。时间单位为毫秒。间隔越短越好，文字分数越高越好。",
    "",
    "| 场次 | 未达标项 | fps | 最慢一秒帧数 | 帧间隔 P95 | 最长间隔 | 采集至接收或绘制 P95 | 最弱一行笔画分 | 停读变清 | 恢复首帧 | 限速出口峰值 Mbps |",
    "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ...rows.map(r => "| " + line(root, r).join(" | ") + " |"),
    "",
    "测试仅使用本机合成画面。静止看最终位置与持续清晰，不考核静止帧率。文字分为笔画 F1，还需通过易混字与对比度检查。",
    "本报告不测屏幕缩放、系统合成、真实鼠标输入和公网环境。详见[验收条件](./criteria.md)和[构建标识](./manifest.json)。",
    "",
  ];
  fs.writeFileSync(path.join(root, "summary.json"), JSON.stringify({code, rows}, null, 2));
  fs.writeFileSync(path.join(root, "report.md"), lines.join("\n"));
  return code;
}

module.exports = { save, labels };

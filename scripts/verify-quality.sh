#!/usr/bin/env bash
# @author kongweiguang
# 在相邻的三个工作树上构建、测量。所有写操作限于本机编译缓存和独立的测试目录。
set -euo pipefail
umask 077
client=$(cd "$(dirname "$0")/.." && pwd)
cd "$client/.."
root=$PWD
suite=$client/scripts/quality
lab=$root/.lab
mkdir -p "$lab"
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost
unset CARGO_TARGET_DIR
result=$(mktemp -d "$lab/quality-run-$(date -u +%Y%m%dT%H%M%SZ)-XXXXXX")
stage=$(mktemp -d "$result/build-XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
echo "结果目录 $result"
trap 'echo "验收未完成，请检查 $result/build.log 和控制台输出" >&2; exit 2' ERR

# Web 构建脚本会清理 dist，在隔离目录内使用它，只复用本机的 Cargo 编译缓存。
build_web() {
  mkdir -p "$stage/nndesk-web" nndesk-web/target
  ln -s "$client" "$stage/nndesk"
  ln -s "$root/nndesk-web/target" "$stage/nndesk-web/target"
  cp -R nndesk-web/{.cargo,build.sh,Cargo.toml,Cargo.lock,rust-toolchain.toml,src,web} "$stage/nndesk-web/"
  bash "$stage/nndesk-web/build.sh"
}

node --test "$suite"/*.test.cjs >"$result/build.log" 2>&1
(cd "$suite" && node -e 'require("playwright")')
echo "正在构建本机被控端、控制端、中继和 Web"
(cd "$client" && cargo test --locked --release -p nndesk-desktop --test e2e_loopback \
  --no-run --message-format=json-render-diagnostics) >"$stage/artifacts.jsonl" 2>>"$result/build.log"
exe=$(node -e '
  const all = require("node:fs").readFileSync(process.argv[1], "utf8").trim().split("\n").map(JSON.parse);
  const bins = all.filter(e => e.executable && e.target.name === "e2e_loopback");
  require("node:assert/strict").equal(bins.length, 1);
  process.stdout.write(bins[0].executable);
' "$stage/artifacts.jsonl")
"$exe" 'relay_browser::quality::' >>"$result/build.log" 2>&1
(cd nndesk-server && cargo build --release --locked --bin nndesk-server) >>"$result/build.log" 2>&1
build_web >>"$result/build.log" 2>&1
trap - ERR
node "$suite/run.cjs" "$result" "$exe" "$root/nndesk-server/target/release/nndesk-server" "$stage/nndesk-web/dist" "$@"

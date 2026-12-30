// @author kongweiguang
const test = require("node:test");
const assert = require("node:assert/strict");
const { selectMode } = require("./browser.cjs");

test("原版页面没有仅走中继开关，可以实测直连，不能标记为强制中继", async () => {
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

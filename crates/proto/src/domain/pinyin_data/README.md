<!-- @author kongweiguang -->

# NNDesk 拼音静态查表数据说明

本目录存放 `nndesk-domain` 拼音匹配引擎（`../pinyin_table.rs`）通过 `include_bytes!` 编译期嵌入的紧凑二进制数据文件，使 `nndesk-domain` 在零外部依赖的前提下完整覆盖 CJK 统一汉字基本区（`U+4E00..=U+9FFF`）。

## 数据来源与覆盖范围

- 离线数据源：Python `pypinyin 0.55.0`（基于 Unicode Unihan / cc-cedict 常用读音表），仅用于一次性离线生成，不作为构建或运行依赖。
- 码点区间：`U+4E00..=U+9FFF`（共 20,992 个槽位，完整包含 `U+4E00..=U+9FA5` 与全部 GB2312 一级/二级汉字）。
- 有效汉字读音数：20,924 字。
- 去重无声调小写音节数：419 个（静态常量定义在 `../pinyin_table.rs` 的 `SYLLABLES` 数组中，按字典序排列）。
- 多音字附加读音记录数：6,310 条（每字在主读音外最多保留 3 个备选读音）。

## 二进制格式

1. `pinyin_index.bin`（41,984 字节 = 20,992 × 2 字节）：
   - 按码点偏移 `offset = codepoint - 0x4E00` 顺序排列的小端 `u16`。
   - 值 `0` 表示无读音；非 `0` 值 `idx` 对应 `SYLLABLES[idx - 1]`，为该汉字最常用读音（用于 `char_pinyin` / `to_pinyin_full` / `to_pinyin_initials`）。
2. `pinyin_extra.bin`（25,240 字节 = 6,310 × 4 字节）：
   - 按 `offset` 升序排列的 `(offset: u16, syllable_idx: u16)` 小端记录，供 `matches_app_query` 通过二分查找读取多音字备选读音（例如 `乐` 的 `yue`、`重` 的 `chong`、`行` 的 `hang`）。

## 离线复现脚本

如需在本地重新生成（仅在升级字库时手动执行，不纳入构建流程）：

```python
# 需要本机临时安装: pip install --user pypinyin==0.55.0
import re
import struct
import sys
from pypinyin import Style, pinyin

BASE, END = 0x4E00, 0x9FFF
MAX_EXTRA = 3
out_dir = sys.argv[1]
is_valid = lambda s: re.fullmatch(r"[a-z]+", s) is not None

primary, extras = [], []
for cp in range(BASE, END + 1):
    ch = chr(cp)
    py = pinyin(ch, style=Style.NORMAL, heteronym=False, errors=lambda _: [""])
    s = (py[0][0] if py and py[0] else "").lower()
    s = s if is_valid(s) else ""
    primary.append(s)
    alts = []
    if s:
        hs = pinyin(ch, style=Style.NORMAL, heteronym=True, errors=lambda _: [""])
        for h in (hs[0] if hs else []):
            h = h.lower()
            if is_valid(h) and h != s and h not in alts:
                alts.append(h)
    extras.append(alts[:MAX_EXTRA])

syllables = sorted({s for s in primary if s} | {a for al in extras for a in al})
index = {s: i + 1 for i, s in enumerate(syllables)}

with open(f"{out_dir}/pinyin_index.bin", "wb") as f:
    for s in primary:
        f.write(struct.pack("<H", index.get(s, 0)))

with open(f"{out_dir}/pinyin_extra.bin", "wb") as f:
    for off, al in enumerate(extras):
        for a in al:
            f.write(struct.pack("<HH", off, index[a]))

print("syllables:", len(syllables), "covered:", sum(bool(s) for s in primary))
print(syllables)
```

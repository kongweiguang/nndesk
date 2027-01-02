//! 拼音匹配引擎：汉字转全拼/首字母，以及应用搜索的多候选模糊匹配。
//!
//! 纯 Rust 零依赖实现，数据来自 `pinyin_table` 的静态紧凑表（按码点 O(1) 查表），
//! 不做 I/O、不维护全局可变状态，适合在 UI 每次按键输入时同步调用。
//!
//! @author kongweiguang

mod pinyin_table;

/// 查询单个字符的最常用无声调小写拼音。
///
/// 设计原因：对外暴露最小粒度的查表能力，便于上层自行组合（例如高亮命中区间或做拼音排序）。
/// 约束：覆盖 CJK 统一汉字基本区 `U+4E00..=U+9FFF`，多音字取最常用读音；
/// 非汉字或表中无读音的字符返回 `None`。返回 `&'static str` 指向静态音节表，零分配。
pub fn char_pinyin(ch: char) -> Option<&'static str> {
    pinyin_table::lookup(ch)
}

/// 将文本转换为小写无声调全拼连写字符串。
///
/// 设计原因：搜索与索引场景需要把 `微信` 归一为 `weixin`，便于与拉丁字母输入做子串比对。
/// 约束：汉字转全拼（多音字取最常用读音），ASCII 字母数字转小写原样保留，
/// 其余字符（空白、标点、无读音字符）一律丢弃，保证输出只含 `[a-z0-9]`。
/// 取舍：不插入音节分隔符，使 `weix` 这类跨音节前缀也能直接子串命中。
pub fn to_pinyin_full(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if let Some(py) = char_pinyin(ch) {
            out.push_str(py);
        }
    }
    out
}

/// 将文本转换为拼音首字母串。
///
/// 设计原因：支持 `wx` 命中 `微信`、`wyy` 命中 `网易云音乐` 这类最常见的简拼检索。
/// 约束：汉字取最常用读音的首字母，ASCII 字母数字转小写原样保留，其他字符丢弃。
/// 取舍：ASCII 字母数字不折叠为单字符，避免 `QQ音乐` 之类混合名称的首字母串失真。
pub fn to_pinyin_initials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if let Some(first) = char_pinyin(ch).and_then(|py| py.chars().next()) {
            out.push(first);
        }
    }
    out
}

/// 判断应用是否命中搜索查询。
///
/// 设计原因：应用启动器需同时支持原文、英文名、窗口标题以及全拼/简拼搜索，
/// 统一收口在领域层，保证桌面端、移动端与 Web 端行为一致。
/// 约束：`query` 去首尾空白后为空时视为“不过滤”，返回 `true`；
/// 候选依次为 `name`、`english_name`、每个 `window_titles`，任一命中即返回 `true`。
/// 取舍：查询含汉字或标点时只做原文子串匹配（大小写不敏感、可忽略空白），不把查询转拼音，
/// 避免同音字（如 `未信`）误命中 `微信`；纯 ASCII 字母数字查询会启用多音字感知的全拼与首字母匹配，
/// 确保 `yinyue` / `wyyyy` 能命中 `网易云音乐`、`chongqing` 能命中 `重庆`。
pub fn matches_app_query(
    query: &str,
    name: &str,
    english_name: Option<&str>,
    window_titles: &[String],
) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let normalized = NormalizedQuery::new(query);
    std::iter::once(name)
        .chain(english_name)
        .chain(window_titles.iter().map(String::as_str))
        .any(|candidate| normalized.matches(candidate))
}

/// 预先归一化的查询对象，避免对同一应用的多个候选重复规范化。
///
/// 设计原因：单次查询会依次匹配名称、英文名及多个窗口标题，前置一次归一化可消除重复分配。
struct NormalizedQuery {
    /// 小写化后的原文查询（保留内部空白），用于直接大小写不敏感子串匹配。
    lower: String,
    /// 去除全部空白后的小写查询，用于忽略空白的原文子串匹配。
    compact: String,
    /// 仅含 ASCII `[a-z0-9]` 的拼音匹配键；查询包含汉字或标点时为 `None`。
    pinyin_key: Option<String>,
}

impl NormalizedQuery {
    /// 从已 trim 的非空查询构建归一化结构。
    ///
    /// 约束：仅当去除空白后的查询全部由 ASCII 字母数字构成时才启用拼音匹配键，
    /// 从而自动排除含汉字（避免同音误命中）及纯标点查询。
    fn new(query: &str) -> Self {
        let lower = query.to_lowercase();
        let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
        let pinyin_key = (!compact.is_empty()
            && compact.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| compact.clone());
        Self {
            lower,
            compact,
            pinyin_key,
        }
    }

    /// 判断单个候选文本是否命中当前查询。
    ///
    /// 设计原因：按由廉价到昂贵的顺序短路（原文子串 → 去空白子串 → 全拼 DP → 首字母 DP），
    /// 常见英文与中文原文命中无需触发拼音查表。
    fn matches(&self, candidate: &str) -> bool {
        let lower = candidate.to_lowercase();
        if lower.contains(&self.lower) {
            return true;
        }
        let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains(&self.compact) {
            return true;
        }
        let Some(key) = &self.pinyin_key else {
            return false;
        };
        matches_full_pinyin_polyphone(candidate, key.as_bytes())
            || matches_initials_polyphone(candidate, key.as_bytes())
    }
}

/// 多音字感知的全拼子串匹配器（动态规划，无组合爆炸）。
///
/// 设计原因：直接穷举多音字组合在长窗口标题上会呈指数级退化；
/// 改为按字符顺序推进前缀可达状态 `reached[0..=key.len()]`，时间复杂度稳定为 O(N * M * k)（k <= 4）。
/// 约束：`key` 必须非空且仅含小写 ASCII 字节；非 ASCII 字母数字且无拼音的字符按 `to_pinyin_full` 规则丢弃。
fn matches_full_pinyin_polyphone(candidate: &str, key: &[u8]) -> bool {
    let m = key.len();
    if m == 0 {
        return true;
    }
    let mut reached = vec![false; m + 1];
    let mut next = vec![false; m + 1];

    for ch in candidate.chars() {
        if ch.is_ascii_alphanumeric() {
            let byte = [ch.to_ascii_lowercase() as u8];
            next.fill(false);
            if step_full_pinyin_token(&byte, key, &reached, &mut next) {
                return true;
            }
            std::mem::swap(&mut reached, &mut next);
            continue;
        }

        let (readings, count) = pinyin_table::lookup_all(ch);
        if count == 0 {
            continue;
        }
        next.fill(false);
        for reading in &readings[..count] {
            if step_full_pinyin_token(reading.as_bytes(), key, &reached, &mut next) {
                return true;
            }
        }
        std::mem::swap(&mut reached, &mut next);
    }

    false
}

/// 将单个音节（或单字符 ASCII token）推进全拼 DP 状态。
///
/// 设计原因：同时处理三种子串落点——整段落在当前 token 内、在当前 token 后缀起头、
/// 以及承接上一字符的前缀状态并在当前 token 内收尾或继续延伸。
/// 约束：返回 `true` 表示已经完整命中 `key`，调用方可立即短路。
fn step_full_pinyin_token(token: &[u8], key: &[u8], reached: &[bool], next: &mut [bool]) -> bool {
    let m = key.len();
    if token.len() >= m && token.windows(m).any(|window| window == key) {
        return true;
    }
    for start in 0..token.len() {
        let suffix = &token[start..];
        if suffix.len() < m && key.starts_with(suffix) {
            next[suffix.len()] = true;
        }
    }
    for (matched_len, &is_active) in reached.iter().enumerate().take(m).skip(1) {
        if !is_active {
            continue;
        }
        let remaining = &key[matched_len..];
        if token.starts_with(remaining) {
            return true;
        }
        if remaining.starts_with(token) {
            next[matched_len + token.len()] = true;
        }
    }
    false
}

/// 多音字感知的拼音首字母子串匹配器（动态规划）。
///
/// 设计原因：支持“网易云音乐”同时命中 `wyyyl` 与 `wyyyy`、“重庆”同时命中 `cq` 与 `zq`。
/// 约束：`key` 必须非空且仅含小写 ASCII 字节；每个汉字取其所有可用读音的首字节集合（去重）。
fn matches_initials_polyphone(candidate: &str, key: &[u8]) -> bool {
    let m = key.len();
    if m == 0 {
        return true;
    }
    let mut reached = vec![false; m + 1];
    let mut next = vec![false; m + 1];
    reached[0] = true;

    for ch in candidate.chars() {
        let mut initials = [0u8; pinyin_table::MAX_READINGS_PER_CHAR];
        let count = collect_char_initials(ch, &mut initials);
        if count == 0 {
            continue;
        }
        next.fill(false);
        next[0] = true;
        for (matched_len, &is_active) in reached.iter().enumerate().take(m) {
            if !is_active {
                continue;
            }
            if initials[..count].contains(&key[matched_len]) {
                if matched_len + 1 == m {
                    return true;
                }
                next[matched_len + 1] = true;
            }
        }
        std::mem::swap(&mut reached, &mut next);
    }

    false
}

/// 提取单个字符在首字母匹配中的候选 ASCII 字节集合（原地写入定长缓冲区并去重）。
///
/// 设计原因：多音字的不同读音常共享同一首字母（例如 `le` 与 `luo`），去重后减少无效比对。
/// 约束：ASCII 字母数字返回其小写字节；非汉字且非 ASCII 字母数字返回 0。
fn collect_char_initials(ch: char, out: &mut [u8; pinyin_table::MAX_READINGS_PER_CHAR]) -> usize {
    if ch.is_ascii_alphanumeric() {
        out[0] = ch.to_ascii_lowercase() as u8;
        return 1;
    }
    let (readings, count) = pinyin_table::lookup_all(ch);
    let mut len = 0usize;
    for reading in &readings[..count] {
        if let Some(&first) = reading.as_bytes().first()
            && !out[..len].contains(&first)
        {
            out[len] = first;
            len += 1;
        }
    }
    len
}

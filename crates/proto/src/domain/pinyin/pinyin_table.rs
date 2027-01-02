//! 静态拼音查表数据：覆盖 CJK 统一汉字基本区（U+4E00..=U+9FFF）的全部常用汉字读音。
//!
//! 采用“去重音节表 + 码点偏移 u16 主索引表 + 有序多音字附加表”的紧凑二进制布局，
//! 通过 `include_bytes!` 在编译期静态嵌入，运行时按码点 O(1) 查询主读音、O(log N) 查询多音字读音，
//! 零外部依赖、零运行时堆分配。数据来源与离线生成脚本见 `pinyin_data/README.md`。
//!
//! @author kongweiguang

/// CJK 统一汉字基本区起始码点（含）。
const CJK_BASE: u32 = 0x4E00;

/// CJK 统一汉字基本区结束码点（含）。
const CJK_END: u32 = 0x9FFF;

/// 码点表覆盖的槽位总数（20992 个码点）。
const CJK_LEN: usize = (CJK_END - CJK_BASE + 1) as usize;

/// 单个汉字最多返回的读音数量（1 个最常用读音 + 最多 3 个多音字备选读音）。
pub(crate) const MAX_READINGS_PER_CHAR: usize = 4;

/// 主读音索引表：每个码点占 2 字节（小端 u16），0 表示无读音，非 0 为 `SYLLABLES` 下标加 1。
const PRIMARY_INDEX: &[u8] = include_bytes!("../pinyin_data/pinyin_index.bin");

/// 多音字附加读音表：每条记录占 4 字节（小端 `(offset: u16, syllable_idx: u16)`），按 `offset` 升序排列。
const EXTRA_RECORDS: &[u8] = include_bytes!("../pinyin_data/pinyin_extra.bin");

/// 单条多音字附加记录的字节宽度。
const EXTRA_RECORD_BYTES: usize = 4;

/// 去重并按字典序排列的无声调小写拼音音节表（共 419 项）。
const SYLLABLES: [&str; 419] = [
    "a", "ai", "an", "ang", "ao", "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng", "bi",
    "bian", "biao", "bie", "bin", "bing", "bo", "bu", "ca", "cai", "can", "cang", "cao", "ce",
    "cen", "ceng", "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi", "chong",
    "chou", "chu", "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo", "ci", "cong", "cou",
    "cu", "cuan", "cui", "cun", "cuo", "da", "dai", "dan", "dang", "dao", "de", "dei", "den",
    "deng", "di", "dia", "dian", "diao", "die", "ding", "diu", "dong", "dou", "du", "duan", "dui",
    "dun", "duo", "e", "ei", "en", "eng", "er", "fa", "fan", "fang", "fei", "fen", "feng", "fiao",
    "fo", "fou", "fu", "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong",
    "gou", "gu", "gua", "guai", "guan", "guang", "gui", "gun", "guo", "ha", "hai", "han", "hang",
    "hao", "he", "hei", "hen", "heng", "hm", "hng", "hong", "hou", "hu", "hua", "huai", "huan",
    "huang", "hui", "hun", "huo", "ji", "jia", "jian", "jiang", "jiao", "jie", "jin", "jing",
    "jiong", "jiu", "ju", "juan", "jue", "jun", "ka", "kai", "kan", "kang", "kao", "ke", "kei",
    "ken", "keng", "kong", "kou", "ku", "kua", "kuai", "kuan", "kuang", "kui", "kun", "kuo", "la",
    "lai", "lan", "lang", "lao", "le", "lei", "len", "leng", "li", "lia", "lian", "liang", "liao",
    "lie", "lin", "ling", "liu", "lo", "long", "lou", "lu", "luan", "lun", "luo", "lv", "lve", "m",
    "ma", "mai", "man", "mang", "mao", "me", "mei", "men", "meng", "mi", "mian", "miao", "mie",
    "min", "ming", "miu", "mo", "mou", "mu", "n", "na", "nai", "nan", "nang", "nao", "ne", "nei",
    "nen", "neng", "ng", "ni", "nian", "niang", "niao", "nie", "nin", "ning", "niu", "nong", "nou",
    "nu", "nuan", "nun", "nuo", "nv", "nve", "o", "ou", "pa", "pai", "pan", "pang", "pao", "pei",
    "pen", "peng", "pi", "pian", "piao", "pie", "pin", "ping", "po", "pou", "pu", "qi", "qia",
    "qian", "qiang", "qiao", "qie", "qin", "qing", "qiong", "qiu", "qu", "quan", "que", "qun",
    "ran", "rang", "rao", "re", "ren", "reng", "ri", "rong", "rou", "ru", "rua", "ruan", "rui",
    "run", "ruo", "sa", "sai", "san", "sang", "sao", "se", "sen", "seng", "sha", "shai", "shan",
    "shang", "shao", "she", "shei", "shen", "sheng", "shi", "shou", "shu", "shua", "shuai",
    "shuan", "shuang", "shui", "shun", "shuo", "si", "song", "sou", "su", "suan", "sui", "sun",
    "suo", "ta", "tai", "tan", "tang", "tao", "te", "tei", "teng", "ti", "tian", "tiao", "tie",
    "ting", "tong", "tou", "tu", "tuan", "tui", "tun", "tuo", "wa", "wai", "wan", "wang", "wei",
    "wen", "weng", "wo", "wu", "xi", "xia", "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong",
    "xiu", "xu", "xuan", "xue", "xun", "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo",
    "yong", "you", "yu", "yuan", "yue", "yun", "za", "zai", "zan", "zang", "zao", "ze", "zei",
    "zen", "zeng", "zha", "zhai", "zhan", "zhang", "zhao", "zhe", "zhei", "zhen", "zheng", "zhi",
    "zhong", "zhou", "zhu", "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo", "zi",
    "zong", "zou", "zu", "zuan", "zui", "zun", "zuo",
];

/// 按 Unicode 码点 O(1) 查询单个字符的最常用无声调小写拼音。
///
/// 设计原因：直接用 `cp - 0x4E00` 计算偏移查主索引表，避免构建哈希表或运行时初始化。
/// 约束：仅覆盖 `U+4E00..=U+9FFF` 范围内在数据表中有读音的字符；超出范围或索引为 0 返回 `None`。
/// 取舍：多音字在此接口只返回主读音，以保证 `to_pinyin_full` / `to_pinyin_initials` 输出唯一确定。
pub(crate) fn lookup(ch: char) -> Option<&'static str> {
    let offset = cjk_offset(ch)?;
    let idx = read_u16_le(PRIMARY_INDEX, usize::from(offset) * 2)?;
    syllable_by_index(idx)
}

/// 查询单个字符的全部可用读音（主读音排在首位，后跟多音字备选读音）。
///
/// 设计原因：应用搜索场景下用户常按词组读音输入（例如“音乐”搜 `yinyue`、“重庆”搜 `chongqing`），
/// 仅靠主读音会漏匹配；该方法返回定长数组与有效长度，避免堆分配。
/// 约束：非汉字或无读音字符返回 `(_, 0)`；单字最多返回 `MAX_READINGS_PER_CHAR` 个去重读音。
/// 取舍：通过二分查找有序附加表换取极小的二进制体积（仅 25 KiB），查询复杂度 O(log N)。
pub(crate) fn lookup_all(ch: char) -> ([&'static str; MAX_READINGS_PER_CHAR], usize) {
    let mut out = [""; MAX_READINGS_PER_CHAR];
    let Some(offset) = cjk_offset(ch) else {
        return (out, 0);
    };
    let Some(primary_idx) = read_u16_le(PRIMARY_INDEX, usize::from(offset) * 2) else {
        return (out, 0);
    };
    let Some(primary) = syllable_by_index(primary_idx) else {
        return (out, 0);
    };

    out[0] = primary;
    let mut count = 1usize;

    let record_count = EXTRA_RECORDS.len() / EXTRA_RECORD_BYTES;
    let mut cursor = first_extra_record_index(offset, record_count);
    while cursor < record_count && count < MAX_READINGS_PER_CHAR {
        let base = cursor * EXTRA_RECORD_BYTES;
        let Some(rec_offset) = read_u16_le(EXTRA_RECORDS, base) else {
            break;
        };
        if rec_offset != offset {
            break;
        }
        if let Some(syl_idx) = read_u16_le(EXTRA_RECORDS, base + 2)
            && let Some(syl) = syllable_by_index(syl_idx)
        {
            out[count] = syl;
            count += 1;
        }
        cursor += 1;
    }

    (out, count)
}

/// 计算字符在 CJK 基本区（U+4E00..=U+9FFF）中的相对偏移。
///
/// 设计原因：集中处理码点区间裁剪，保证后续表偏移一定落在 `u16` 与 `CJK_LEN` 合法范围内。
/// 约束：区外字符返回 `None`。
fn cjk_offset(ch: char) -> Option<u16> {
    let cp = u32::from(ch);
    let offset = cp.checked_sub(CJK_BASE)?;
    let offset_usize = usize::try_from(offset).ok()?;
    if offset_usize >= CJK_LEN {
        return None;
    }
    u16::try_from(offset_usize).ok()
}

/// 从字节切片的指定偏移安全读取一个小端 `u16`。
///
/// 设计原因：封装边界检查与字节序解码，杜绝越界 panic 与 `unsafe` 指针强转。
/// 约束：剩余不足 2 字节时返回 `None`。
fn read_u16_le(bytes: &[u8], byte_offset: usize) -> Option<u16> {
    let slice = bytes.get(byte_offset..byte_offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

/// 将 1-based 音节索引映射回静态音节切片。
///
/// 设计原因：以 0 作为“无读音”哨兵，避免为缺失槽位单独维护位图。
/// 约束：索引为 0 或越界时返回 `None`。
fn syllable_by_index(index: u16) -> Option<&'static str> {
    let pos = usize::from(index).checked_sub(1)?;
    SYLLABLES.get(pos).copied()
}

/// 在按 `offset` 升序排列的多音字附加表中，二分定位首个 `rec_offset >= target_offset` 的记录下标。
///
/// 设计原因：附加表只存有多音字的少数汉字，直接二分检索避免为全部 20992 个汉字维护二级偏移索引。
/// 约束：要求 `EXTRA_RECORDS` 严格按前 2 字节小端 `offset` 非降序排列。
fn first_extra_record_index(target_offset: u16, record_count: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = record_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let rec_offset = read_u16_le(EXTRA_RECORDS, mid * EXTRA_RECORD_BYTES).unwrap_or(u16::MAX);
        if rec_offset < target_offset {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

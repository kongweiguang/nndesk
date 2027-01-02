//! macOS `.app` 英文显示名解析：`InfoPlist.strings`（文本 / UTF-16 / 二进制 plist）与
//! `InfoPlist.loctable`（二进制或 XML plist）中的 `CFBundleDisplayName` / `CFBundleName`。
//!
//! 设计取舍：全部解析函数为纯函数（输入字节、输出名称），不依赖 macOS API，可在任意平台用假数据测试；
//! 不引入 plist 依赖，仅实现所需子集（字符串与字典），遇到无法识别的结构一律返回 `None` 而非猜测。
//!
//! @author kongweiguang

use std::{fs, path::Path};

/// 允许读取的本地化资源文件大小上限，避免异常大文件拖慢枚举。
const MAX_RESOURCE_BYTES: u64 = 1024 * 1024;

/// 二进制 plist 解析的最大嵌套深度。
const MAX_PLIST_DEPTH: usize = 6;

/// `InfoPlist.loctable` 中视为英文的语言键，按优先级排序。
const ENGLISH_LANGUAGE_KEYS: [&str; 5] = ["en", "English", "en_US", "en_GB", "Base"];

/// 英文本地化资源目录名，按优先级排序。
const ENGLISH_LPROJ_DIRS: [&str; 3] = ["en.lproj", "English.lproj", "Base.lproj"];

/// 展示名键优先于内部名键。
const NAME_KEYS: [&str; 2] = ["CFBundleDisplayName", "CFBundleName"];

/// 轻量 plist 值：仅保留字符串与字典，其余类型折叠为 `Other`。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlistValue {
    Str(String),
    Dict(Vec<(String, PlistValue)>),
    Other,
}

impl PlistValue {
    /// 在字典值中按键查找子值；非字典返回 `None`。
    pub fn get(&self, key: &str) -> Option<&PlistValue> {
        match self {
            Self::Dict(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// 读取字符串值。
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text.as_str()),
            _ => None,
        }
    }
}

/// 读取 `.app` 包内英文本地化的 `CFBundleDisplayName` / `CFBundleName`，缺失或无法解析返回 `None`。
pub fn read_app_english_name(app_dir: &Path) -> Option<String> {
    let resources = app_dir.join("Contents").join("Resources");
    for lproj in ENGLISH_LPROJ_DIRS {
        let base = resources.join(lproj);
        if let Some(bytes) = read_limited(&base.join("InfoPlist.strings"))
            && let Some(name) = parse_info_plist_strings_name(&bytes)
        {
            return Some(name);
        }
    }
    let loctable = read_limited(&resources.join("InfoPlist.loctable"))?;
    parse_loctable_english_name(&loctable)
}

/// 读取不超过上限的资源文件字节。
fn read_limited(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_RESOURCE_BYTES {
        return None;
    }
    fs::read(path).ok()
}

/// 解析 `InfoPlist.strings` 字节（UTF-8 / UTF-16 带 BOM / 二进制 plist）中的应用英文名。
pub fn parse_info_plist_strings_name(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"bplist00") {
        return pick_name(&parse_bplist(bytes)?);
    }
    let text = decode_text(bytes)?;
    let pairs = parse_strings_pairs(&text);
    NAME_KEYS.iter().find_map(|key| {
        pairs
            .iter()
            .find(|(k, v)| k == key && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_owned())
    })
}

/// 解析 `InfoPlist.loctable`（二进制或 XML plist，顶层为 语言 -> 字典）中的应用英文名。
pub fn parse_loctable_english_name(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"bplist00") {
        let root = parse_bplist(bytes)?;
        return ENGLISH_LANGUAGE_KEYS
            .iter()
            .find_map(|lang| root.get(lang).and_then(pick_name));
    }
    let text = decode_text(bytes)?;
    ENGLISH_LANGUAGE_KEYS.iter().find_map(|lang| {
        let section = xml_dict_after_key(&text, lang)?;
        NAME_KEYS
            .iter()
            .find_map(|key| xml_string_after_key(section, key))
    })
}

/// 从字典值中按 `CFBundleDisplayName` > `CFBundleName` 取非空字符串。
fn pick_name(dict: &PlistValue) -> Option<String> {
    NAME_KEYS.iter().find_map(|key| {
        dict.get(key)
            .and_then(PlistValue::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}

/// 将字节按 BOM 解码为文本（UTF-8 / UTF-16LE / UTF-16BE），无法解码返回 `None`。
fn decode_text(bytes: &[u8]) -> Option<String> {
    let decode_utf16 = |body: &[u8], big_endian: bool| -> Option<String> {
        if !body.len().is_multiple_of(2) {
            return None;
        }
        let units: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if big_endian {
                    u16::from_be_bytes(pair)
                } else {
                    u16::from_le_bytes(pair)
                }
            })
            .collect();
        String::from_utf16(&units).ok()
    };
    if let Some(body) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        decode_utf16(body, false)
    } else if let Some(body) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        decode_utf16(body, true)
    } else {
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        String::from_utf8(body.to_vec()).ok()
    }
}

/// 解析旧式 `.strings` 文本（`"key" = "value";`，支持注释、转义与无引号标识符）为键值对列表。
pub fn parse_strings_pairs(text: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut pos = 0usize;
    let mut pairs = Vec::new();
    while pos < chars.len() {
        skip_blank_and_comments(&chars, &mut pos);
        let Some(key) = read_strings_token(&chars, &mut pos) else {
            pos += 1;
            continue;
        };
        skip_blank_and_comments(&chars, &mut pos);
        if chars.get(pos) != Some(&'=') {
            continue;
        }
        pos += 1;
        skip_blank_and_comments(&chars, &mut pos);
        let Some(value) = read_strings_token(&chars, &mut pos) else {
            continue;
        };
        skip_blank_and_comments(&chars, &mut pos);
        if chars.get(pos) == Some(&';') {
            pos += 1;
        }
        pairs.push((key, value));
    }
    pairs
}

/// 跳过空白、`/* */` 与 `//` 注释。
fn skip_blank_and_comments(chars: &[char], pos: &mut usize) {
    loop {
        while chars.get(*pos).is_some_and(|c| c.is_whitespace()) {
            *pos += 1;
        }
        match (chars.get(*pos), chars.get(*pos + 1)) {
            (Some('/'), Some('*')) => {
                *pos += 2;
                while *pos < chars.len()
                    && !(chars[*pos] == '*' && chars.get(*pos + 1) == Some(&'/'))
                {
                    *pos += 1;
                }
                *pos = (*pos + 2).min(chars.len());
            }
            (Some('/'), Some('/')) => {
                while *pos < chars.len() && chars[*pos] != '\n' {
                    *pos += 1;
                }
            }
            _ => return,
        }
    }
}

/// 读取一个引号字符串或无引号标识符，无法读取时不移动游标并返回 `None`。
fn read_strings_token(chars: &[char], pos: &mut usize) -> Option<String> {
    match chars.get(*pos)? {
        '"' => {
            *pos += 1;
            let mut out = String::new();
            while let Some(&c) = chars.get(*pos) {
                *pos += 1;
                match c {
                    '"' => return Some(out),
                    '\\' => {
                        let esc = *chars.get(*pos)?;
                        *pos += 1;
                        match esc {
                            'n' => out.push('\n'),
                            't' => out.push('\t'),
                            'r' => out.push('\r'),
                            'u' | 'U' => {
                                let hex: String = chars.iter().skip(*pos).take(4).collect();
                                if let Some(ch) =
                                    u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
                                {
                                    out.push(ch);
                                    *pos += 4;
                                }
                            }
                            other => out.push(other),
                        }
                    }
                    other => out.push(other),
                }
            }
            None
        }
        c if c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '-' => {
            let start = *pos;
            while chars
                .get(*pos)
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | '$' | '/'))
            {
                *pos += 1;
            }
            Some(chars[start..*pos].iter().collect())
        }
        _ => None,
    }
}

/// 定位 `<key>KEY</key>` 之后的第一个 `<dict>…</dict>` 内部文本（不支持嵌套同名字典，足以覆盖 loctable）。
fn xml_dict_after_key<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("<key>{key}</key>");
    let after = &text[text.find(&marker)? + marker.len()..];
    let dict_start = after.find("<dict>")? + "<dict>".len();
    let rest = &after[dict_start..];
    let end = rest.find("</dict>")?;
    Some(&rest[..end])
}

/// 定位 `<key>KEY</key>` 之后紧随的 `<string>…</string>` 并反转义实体，空串视为缺失。
fn xml_string_after_key(text: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let after = &text[text.find(&marker)? + marker.len()..];
    let start = after.find("<string>")?;
    // 键后若先出现下一个 `<key>`，说明该键的值不是字符串。
    if after.find("<key>").is_some_and(|k| k < start) {
        return None;
    }
    let rest = &after[start + "<string>".len()..];
    let value = unescape_xml(&rest[..rest.find("</string>")?]);
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// 反转义 XML 五个预定义实体。
fn unescape_xml(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// 解析二进制 plist（`bplist00`）为轻量值树；格式非法、越界或嵌套过深返回 `None`。
pub fn parse_bplist(bytes: &[u8]) -> Option<PlistValue> {
    if !bytes.starts_with(b"bplist00") || bytes.len() < 8 + 32 {
        return None;
    }
    let trailer = &bytes[bytes.len() - 32..];
    let offset_size = usize::from(trailer[6]);
    let ref_size = usize::from(trailer[7]);
    let num_objects = be_uint(&trailer[8..16])?;
    let top_object = be_uint(&trailer[16..24])?;
    let table_offset = be_uint(&trailer[24..32])?;
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) || top_object >= num_objects
    {
        return None;
    }
    let reader = BplistReader {
        bytes,
        offset_size,
        ref_size,
        num_objects,
        table_offset,
    };
    reader.object(top_object, 0)
}

/// 大端无符号整数解码（最多 8 字节）。
fn be_uint(slice: &[u8]) -> Option<usize> {
    if slice.is_empty() || slice.len() > 8 {
        return None;
    }
    let value = slice.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
    usize::try_from(value).ok()
}

/// 二进制 plist 读取上下文。
struct BplistReader<'a> {
    bytes: &'a [u8],
    offset_size: usize,
    ref_size: usize,
    num_objects: usize,
    table_offset: usize,
}

impl BplistReader<'_> {
    /// 按对象索引解析一个对象；所有切片访问均做边界检查。
    fn object(&self, index: usize, depth: usize) -> Option<PlistValue> {
        if depth > MAX_PLIST_DEPTH || index >= self.num_objects {
            return None;
        }
        let entry = self
            .table_offset
            .checked_add(index.checked_mul(self.offset_size)?)?;
        let offset = be_uint(
            self.bytes
                .get(entry..entry.checked_add(self.offset_size)?)?,
        )?;
        let marker = *self.bytes.get(offset)?;
        let (kind, info) = (marker >> 4, usize::from(marker & 0x0F));
        match kind {
            0x5 | 0x6 => {
                let (len, body) = self.length(offset, info)?;
                if kind == 0x5 {
                    let raw = self.bytes.get(body..body.checked_add(len)?)?;
                    Some(PlistValue::Str(String::from_utf8_lossy(raw).into_owned()))
                } else {
                    let raw = self
                        .bytes
                        .get(body..body.checked_add(len.checked_mul(2)?)?)?;
                    let units: Vec<u16> = raw
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&p| u16::from_be_bytes(p))
                        .collect();
                    Some(PlistValue::Str(String::from_utf16_lossy(&units)))
                }
            }
            0xD => {
                let (count, body) = self.length(offset, info)?;
                let mut items = Vec::new();
                for i in 0..count {
                    let key_ref = self.reference(body, i)?;
                    let value_ref = self.reference(body, count.checked_add(i)?)?;
                    let PlistValue::Str(key) = self.object(key_ref, depth + 1)? else {
                        return None;
                    };
                    items.push((key, self.object(value_ref, depth + 1)?));
                }
                Some(PlistValue::Dict(items))
            }
            _ => Some(PlistValue::Other),
        }
    }

    /// 读取对象长度：低半字节小于 15 直接为长度，否则后随一个整数对象；返回（长度, 负载起点）。
    fn length(&self, offset: usize, info: usize) -> Option<(usize, usize)> {
        if info != 0x0F {
            return Some((info, offset + 1));
        }
        let int_marker = *self.bytes.get(offset + 1)?;
        if int_marker >> 4 != 0x1 {
            return None;
        }
        let width = 1usize << (int_marker & 0x0F);
        if width > 8 {
            return None;
        }
        let start = offset + 2;
        let value = be_uint(self.bytes.get(start..start.checked_add(width)?)?)?;
        Some((value, start + width))
    }

    /// 读取字典对象负载中第 `slot` 个对象引用。
    fn reference(&self, body: usize, slot: usize) -> Option<usize> {
        let start = body.checked_add(slot.checked_mul(self.ref_size)?)?;
        be_uint(self.bytes.get(start..start.checked_add(self.ref_size)?)?)
    }
}

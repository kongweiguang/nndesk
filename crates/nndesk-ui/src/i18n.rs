//! 界面层可扩展国际化（i18n）核心引擎：提供编译期内嵌的多语言词典、无锁全局语言切换与零分配查表。
//!
//! 设计要点：
//! - 所有词典 JSON 在编译期经由 `include_str!` 内嵌，严格遵守 `nndesk-ui` 禁访问文件系统/运行时的分层约束；
//! - 按业务域拆分为 `common`、`console`、`settings`、`session`、`tools`、`desktop` 六个 JSON 文件，
//!   便于多人并行补词且减少合并冲突；
//! - 新增语言只需扩展 [`Locale`] 枚举、添加 `locales/<bcp47>/*.json` 目录、补一条 [`SUPPORTED_LOCALES`] 描述符
//!   并在 [`raw_domain_files`] 增加一个分支即可完成接入；
//! - 全局语言状态使用 `AtomicU8` 存储，渲染热路径无锁无分配；默认语言固定为 `ZhCn`，
//!   避免英文 CI 环境导致既有断言出现非预期漂移；
//! - `LazyLock` 持有 `HashMap<String, String>` 的 `'static` 生命周期，查表直接返回 `&'static str`，
//!   零 `unsafe` 且无需 `Box::leak`。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        LazyLock,
        atomic::{AtomicU8, Ordering},
    },
};

use nndesk_session_core::ports::storage::LanguagePreference;

/// 受支持的界面语言标识；底层 `u8` 判别值用于 `AtomicU8` 无锁存储与快速还原。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum Locale {
    #[default]
    ZhCn = 0,
    EnUs = 1,
}

/// 单个受支持语言的静态元数据描述符，作为设置下拉选项、组件库同步与词典校验的单一来源。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocaleDescriptor {
    pub locale: Locale,
    pub preference: LanguagePreference,
    pub code: &'static str,
    pub gpui_component_code: &'static str,
    pub native_name: &'static str,
}

/// 全部受支持语言注册表。新增语言时在此登记即可自动被 UI 选项与测试校验覆盖。
pub const SUPPORTED_LOCALES: &[LocaleDescriptor] = &[
    LocaleDescriptor {
        locale: Locale::ZhCn,
        preference: LanguagePreference::ZhCn,
        code: "zh-CN",
        gpui_component_code: "zh-CN",
        native_name: "简体中文",
    },
    LocaleDescriptor {
        locale: Locale::EnUs,
        preference: LanguagePreference::EnUs,
        code: "en-US",
        gpui_component_code: "en",
        native_name: "English",
    },
];

impl Locale {
    /// 返回规范化 BCP-47 语言代码（例如 `"zh-CN"` / `"en-US"`）。
    pub const fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }

    /// 返回与 `gpui_kit::component::set_locale` 对齐的组件库语言代码。
    ///
    /// `gpui-component` 内部使用 `"en"` 而非 `"en-US"`，在此集中映射防止上层误传导致组件文案回退失败。
    pub const fn gpui_component_code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en",
        }
    }

    /// 返回该语言的自称名称，用于在设置页中不受当前界面语言影响地直接识别目标语言。
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::ZhCn => "简体中文",
            Self::EnUs => "English",
        }
    }

    /// 返回对应的持久化语言偏好枚举值。
    pub const fn preference(self) -> LanguagePreference {
        match self {
            Self::ZhCn => LanguagePreference::ZhCn,
            Self::EnUs => LanguagePreference::EnUs,
        }
    }

    /// 从原子存储值安全还原 [`Locale`]；遇到未知数值时回退为默认 `ZhCn` 避免越界 panic。
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::ZhCn,
            1 => Self::EnUs,
            _ => Self::ZhCn,
        }
    }

    /// 从语言代码字符串解析 [`Locale`]：忽略大小写并将 `_` 归一化为 `-`。
    ///
    /// 仅匹配当前受支持的语言家族（`zh`/`zh-*` -> `ZhCn`，`en`/`en-*` -> `EnUs`），
    /// 未知标签返回 `None`，由调用方决定是否回退。
    pub fn from_code(code: &str) -> Option<Self> {
        let normalized = normalize_locale_tag(code);
        if normalized.is_empty() {
            return None;
        }
        if is_family(&normalized, "zh") {
            Some(Self::ZhCn)
        } else if is_family(&normalized, "en") {
            Some(Self::EnUs)
        } else {
            None
        }
    }

    /// 返回该语言在 [`SUPPORTED_LOCALES`] 中的完整元数据描述符。
    pub fn descriptor(self) -> &'static LocaleDescriptor {
        // 用显式 match 静态绑定注册表索引，彻底消除运行期 `.expect()` 且在编译期确保所有变体均已覆盖。
        match self {
            Self::ZhCn => &SUPPORTED_LOCALES[0],
            Self::EnUs => &SUPPORTED_LOCALES[1],
        }
    }
}

/// 返回指定语言下全部 6 个业务域的内嵌 JSON 原文列表 `(domain_name, json_str)`。
///
/// 使用 `include_str!` 在编译期打包，保证运行时零 I/O 且完全满足 `nndesk-ui` 架构约束。
pub fn raw_domain_files(locale: Locale) -> &'static [(&'static str, &'static str)] {
    match locale {
        Locale::ZhCn => &[
            ("common", include_str!("../locales/zh-CN/common.json")),
            ("console", include_str!("../locales/zh-CN/console.json")),
            ("settings", include_str!("../locales/zh-CN/settings.json")),
            ("session", include_str!("../locales/zh-CN/session.json")),
            ("tools", include_str!("../locales/zh-CN/tools.json")),
            ("desktop", include_str!("../locales/zh-CN/desktop.json")),
        ],
        Locale::EnUs => &[
            ("common", include_str!("../locales/en-US/common.json")),
            ("console", include_str!("../locales/en-US/console.json")),
            ("settings", include_str!("../locales/en-US/settings.json")),
            ("session", include_str!("../locales/en-US/session.json")),
            ("tools", include_str!("../locales/en-US/tools.json")),
            ("desktop", include_str!("../locales/en-US/desktop.json")),
        ],
    }
}

/// 解析并合并指定语言的全部业务域词典，严格拦截非法 JSON 与跨文件重复键。
///
/// 供集成测试与审计工具在编译后立即暴露词典结构问题；生产热路径使用 [`CATALOG`] 容错加载。
pub fn parse_locale_domains(locale: Locale) -> Result<BTreeMap<String, String>, String> {
    let mut merged = BTreeMap::new();
    let mut key_sources: HashMap<String, &'static str> = HashMap::new();

    for &(domain, raw) in raw_domain_files(locale) {
        let entries: BTreeMap<String, String> = serde_json::from_str(raw).map_err(|err| {
            format!(
                "locale `{}` domain `{domain}` failed to parse: {err}",
                locale.code()
            )
        })?;
        for (key, value) in entries {
            if let Some(prev_domain) = key_sources.insert(key.clone(), domain) {
                return Err(format!(
                    "locale `{}` has duplicate key `{key}` in domains `{prev_domain}` and `{domain}`",
                    locale.code()
                ));
            }
            merged.insert(key, value);
        }
    }

    Ok(merged)
}

struct LocaleCatalog {
    entries: HashMap<Locale, HashMap<String, String>>,
}

static CATALOG: LazyLock<LocaleCatalog> = LazyLock::new(|| {
    let mut entries = HashMap::with_capacity(SUPPORTED_LOCALES.len());

    for desc in SUPPORTED_LOCALES {
        let locale = desc.locale;
        let mut locale_map = HashMap::new();
        for &(domain, raw) in raw_domain_files(locale) {
            let parsed = match serde_json::from_str::<BTreeMap<String, String>>(raw) {
                Ok(map) => map,
                Err(err) => {
                    tracing::error!(
                        locale = locale.code(),
                        domain,
                        error = %err,
                        "failed to parse embedded i18n domain JSON; skipping domain"
                    );
                    continue;
                }
            };
            for (key, value) in parsed {
                if locale_map.contains_key(&key) {
                    tracing::error!(
                        locale = locale.code(),
                        domain,
                        key = %key,
                        "duplicate embedded i18n key detected; keeping first definition"
                    );
                    continue;
                }
                locale_map.insert(key, value);
            }
        }
        entries.insert(locale, locale_map);
    }

    LocaleCatalog { entries }
});

/// 当前生效界面语言；默认 `ZhCn` 确保在任意 CI 系统区域设置下行为确定。
static ACTIVE_LOCALE: AtomicU8 = AtomicU8::new(Locale::ZhCn as u8);
/// 宿主启动时探测并固化的系统语言，供 `LanguagePreference::System` 动态解析使用。
static SYSTEM_LOCALE: AtomicU8 = AtomicU8::new(Locale::ZhCn as u8);

/// 归一化系统或外部语言标签：裁剪空白、截断 `.` 编码与 `@` 修饰符、`_` 转 `-` 并转小写。
fn normalize_locale_tag(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.split_once('.').map_or(trimmed, |(head, _)| head);
    let stripped = stripped.split_once('@').map_or(stripped, |(head, _)| head);
    stripped.trim().replace('_', "-").to_ascii_lowercase()
}

/// 按 BCP-47 主子标签边界判断语言家族，避免将未知三字母语言码误判为目标家族。
fn is_family(normalized: &str, primary: &str) -> bool {
    normalized == primary
        || normalized
            .strip_prefix(primary)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// 将宿主操作系统语言标签映射为受支持的 [`Locale`]。
///
/// 规则：
/// - `None` 或裁剪/剥离编码后缀后为空时回退为 `Locale::ZhCn`；
/// - `zh` / `zh-*` 家族映射为 `Locale::ZhCn`；
/// - 其他任意非空系统标签（如 `en-US`、`en_GB.UTF-8`、`ja-JP`、`de-DE`）统一映射为 `Locale::EnUs`。
pub fn parse_system_locale_tag(raw_os_tag: Option<&str>) -> Locale {
    let Some(raw) = raw_os_tag else {
        return Locale::ZhCn;
    };
    let normalized = normalize_locale_tag(raw);
    if normalized.is_empty() || is_family(&normalized, "zh") {
        Locale::ZhCn
    } else {
        Locale::EnUs
    }
}

/// 探测并记录宿主系统语言，供后续 [`apply_language_preference`] 解析 `System` 偏好。
pub fn init_system_locale(raw_os_tag: Option<&str>) -> Locale {
    let resolved = parse_system_locale_tag(raw_os_tag);
    SYSTEM_LOCALE.store(resolved as u8, Ordering::Release);
    resolved
}

/// 读取已缓存的宿主系统语言。
pub fn system_locale() -> Locale {
    Locale::from_u8(SYSTEM_LOCALE.load(Ordering::Acquire))
}

/// 将持久化的三态语言偏好解析为具体的运行时 [`Locale`]。
pub fn resolve_language_preference(pref: LanguagePreference, system_locale: Locale) -> Locale {
    match pref {
        LanguagePreference::System => system_locale,
        LanguagePreference::ZhCn => Locale::ZhCn,
        LanguagePreference::EnUs => Locale::EnUs,
    }
}

/// 切换全局生效语言，并同步更新 `gpui_kit::component` 内置组件库文案语言。
pub fn set_locale(locale: Locale) {
    ACTIVE_LOCALE.store(locale as u8, Ordering::Release);
    gpui_kit::component::set_locale(locale.gpui_component_code());
}

/// 按当前缓存的系统语言解析并应用持久化偏好，返回实际生效的 [`Locale`]。
pub fn apply_language_preference(pref: LanguagePreference) -> Locale {
    let resolved = resolve_language_preference(pref, system_locale());
    set_locale(resolved);
    resolved
}

/// 读取当前全局生效的 [`Locale`]（单次原子读，适用于渲染热路径）。
pub fn current_locale() -> Locale {
    Locale::from_u8(ACTIVE_LOCALE.load(Ordering::Acquire))
}

/// 在指定语言词典中按精确键名查找文案，不做回退。
pub fn lookup(locale: Locale, key: &str) -> Option<&'static str> {
    CATALOG
        .entries
        .get(&locale)
        .and_then(|map| map.get(key))
        .map(String::as_str)
}

/// 按当前生效语言查询静态键文案，回退链固定为：`active -> EnUs -> ZhCn -> key`。
///
/// 全程零分配且永不 panic，即使局部词典缺失也能保留可读键名便于排查。
pub fn t(key: &'static str) -> &'static str {
    let active = current_locale();
    lookup(active, key)
        .or_else(|| {
            (active != Locale::EnUs)
                .then(|| lookup(Locale::EnUs, key))
                .flatten()
        })
        .or_else(|| {
            (active != Locale::ZhCn)
                .then(|| lookup(Locale::ZhCn, key))
                .flatten()
        })
        .unwrap_or(key)
}

/// 查询模板文案并在单次扫描中替换 `{name}` 占位符。
///
/// 采用单遍状态扫描而非链式 `replace`：
/// - 已替换的参数值即使包含 `{other}` 也不会被二次解释，避免注入或串位；
/// - 缺失的占位符原样保留 `{name}` 且不 panic；
/// - 遇到形如 `{a {name}` 的文本时会回退输出 `{a ` 并正确识别内部的 `{name}`。
pub fn tf(key: &'static str, args: &[(&str, &str)]) -> String {
    let template = t(key);
    if args.is_empty() || !template.contains('{') {
        return template.to_owned();
    }

    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close_rel) = after_open.find(['{', '}']) else {
            out.push_str(&rest[open..]);
            return out;
        };
        if after_open.as_bytes()[close_rel] == b'{' {
            out.push_str(&rest[open..open + 1 + close_rel]);
            rest = &after_open[close_rel..];
            continue;
        }
        let name = &after_open[..close_rel];
        if let Some((_, value)) = args.iter().find(|(k, _)| *k == name) {
            out.push_str(value);
        } else {
            out.push('{');
            out.push_str(name);
            out.push('}');
        }
        rest = &after_open[close_rel + 1..];
    }
    out.push_str(rest);
    out
}

/// 提取文案模板中所有 `{name}` 占位符名称集合，供跨语言占位符一致性测试复用。
///
/// 与 [`tf`] 使用一致的 `{`/`}` 扫描边界，但忽略空 `{}` 与含空白的花括号片段。
pub fn extract_placeholders(template: &str) -> BTreeSet<String> {
    let mut placeholders = BTreeSet::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after_open = &rest[open + 1..];
        let Some(close_rel) = after_open.find(['{', '}']) else {
            break;
        };
        if after_open.as_bytes()[close_rel] == b'{' {
            rest = &after_open[close_rel..];
            continue;
        }
        let name = &after_open[..close_rel];
        if !name.is_empty() && !name.chars().any(char::is_whitespace) {
            placeholders.insert(name.to_owned());
        }
        rest = &after_open[close_rel + 1..];
    }
    placeholders
}

/// 返回指定语言词典中全部已加载键的排序列表，便于测试与覆盖率统计。
pub fn all_keys(locale: Locale) -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = CATALOG
        .entries
        .get(&locale)
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    keys
}

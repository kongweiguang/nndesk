//! `nndesk-ui::i18n` 词典完整性、系统语言解析、组件库同步与字面量引用键审计测试。
//!
//! 全局语言状态测试统一通过互斥锁与 RAII 还原守卫串行执行，避免并行测试之间污染
//! `ACTIVE_LOCALE`、`SYSTEM_LOCALE` 或 `gpui_kit::component::locale()`。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use nndesk_application::ports::storage::LanguagePreference;
use nndesk_ui::{
    gpui_kit,
    i18n::{
        Locale, SUPPORTED_LOCALES, apply_language_preference, current_locale, extract_placeholders,
        init_system_locale, parse_locale_domains, parse_system_locale_tag, raw_domain_files,
        resolve_language_preference, set_locale, system_locale, t, tf,
    },
};

static LOCALE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// 持有全局测试锁并在退出作用域时恢复所有全局语言状态的 RAII 守卫。
struct LocaleGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_active: Locale,
    prev_system: Locale,
    prev_component: String,
}

impl LocaleGuard {
    fn lock() -> Self {
        let lock = LOCALE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self {
            _lock: lock,
            prev_active: current_locale(),
            prev_system: system_locale(),
            prev_component: gpui_kit::component::locale().to_string(),
        }
    }
}

impl Drop for LocaleGuard {
    fn drop(&mut self) {
        set_locale(self.prev_active);
        let raw_tag = match self.prev_system {
            Locale::ZhCn => "zh-CN",
            Locale::EnUs => "en-US",
        };
        init_system_locale(Some(raw_tag));
        gpui_kit::component::set_locale(&self.prev_component);
    }
}

/// 加载全部受支持语言的合并词典，确保 6 个业务域均能无错误、无重复键地解析。
fn load_all_catalogs() -> Vec<(Locale, BTreeMap<String, String>)> {
    SUPPORTED_LOCALES
        .iter()
        .map(|desc| {
            let files = raw_domain_files(desc.locale);
            assert_eq!(
                files.len(),
                6,
                "locale `{}` must declare all 6 domain files",
                desc.code
            );
            let parsed = parse_locale_domains(desc.locale)
                .unwrap_or_else(|err| panic!("failed to parse locale domains: {err}"));
            (desc.locale, parsed)
        })
        .collect()
}

#[test]
fn all_supported_locale_domains_parse_without_duplicates() {
    let catalogs = load_all_catalogs();
    assert_eq!(catalogs.len(), SUPPORTED_LOCALES.len());

    let expected_domains: BTreeSet<&str> = [
        "common", "console", "settings", "session", "tools", "desktop",
    ]
    .into_iter()
    .collect();
    for desc in SUPPORTED_LOCALES {
        let domains: BTreeSet<&str> = raw_domain_files(desc.locale)
            .iter()
            .map(|&(domain, _)| domain)
            .collect();
        assert_eq!(
            domains, expected_domains,
            "locale `{}` domain set mismatch",
            desc.code
        );
        assert_eq!(desc.locale.descriptor(), desc);
        assert_eq!(desc.locale.code(), desc.code);
        assert_eq!(desc.locale.gpui_component_code(), desc.gpui_component_code);
        assert_eq!(desc.locale.native_name(), desc.native_name);
        assert_eq!(desc.locale.preference(), desc.preference);
    }
}

#[test]
fn all_supported_locales_share_identical_keys_non_empty_values_and_placeholders() {
    let catalogs = load_all_catalogs();
    let (base_locale, base_map) = &catalogs[0];
    let base_keys: BTreeSet<&str> = base_map.keys().map(String::as_str).collect();

    for (locale, map) in &catalogs {
        for (key, value) in map {
            assert!(
                !value.trim().is_empty(),
                "locale `{}` key `{key}` must not be empty or whitespace-only",
                locale.code()
            );
        }

        let keys: BTreeSet<&str> = map.keys().map(String::as_str).collect();
        let missing: Vec<&str> = base_keys.difference(&keys).copied().collect();
        let extra: Vec<&str> = keys.difference(&base_keys).copied().collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "key parity mismatch between `{}` and `{}`: missing={missing:?}, extra={extra:?}",
            base_locale.code(),
            locale.code()
        );

        for (key, base_value) in base_map {
            let other_value = &map[key];
            assert_eq!(
                extract_placeholders(base_value),
                extract_placeholders(other_value),
                "placeholder mismatch for key `{key}` between `{}` and `{}`",
                base_locale.code(),
                locale.code()
            );
        }
    }
}

#[test]
fn parse_system_locale_tag_handles_supported_regional_and_fallback_inputs() {
    let cases = [
        (Some("zh-CN"), Locale::ZhCn),
        (Some("zh_Hans_CN"), Locale::ZhCn),
        (Some("zh-TW"), Locale::ZhCn),
        (Some("zh_CN.UTF-8"), Locale::ZhCn),
        (Some("en-US"), Locale::EnUs),
        (Some("en_GB.UTF-8"), Locale::EnUs),
        (Some("ja-JP"), Locale::EnUs),
        (Some("de-DE"), Locale::EnUs),
        (Some(""), Locale::ZhCn),
        (Some("   "), Locale::ZhCn),
        (Some(".UTF-8"), Locale::ZhCn),
        (None, Locale::ZhCn),
    ];

    for (input, expected) in cases {
        assert_eq!(
            parse_system_locale_tag(input),
            expected,
            "unexpected locale for raw OS tag {input:?}"
        );
    }

    assert_eq!(Locale::from_code("zh_CN"), Some(Locale::ZhCn));
    assert_eq!(Locale::from_code("zh-hans"), Some(Locale::ZhCn));
    assert_eq!(Locale::from_code("EN_us.UTF-8"), Some(Locale::EnUs));
    assert_eq!(Locale::from_code("fr-FR"), None);
    assert_eq!(Locale::from_u8(0), Locale::ZhCn);
    assert_eq!(Locale::from_u8(1), Locale::EnUs);
    assert_eq!(Locale::from_u8(255), Locale::ZhCn);
}

#[test]
fn resolve_and_apply_language_preference_sync_component_locale() {
    let _guard = LocaleGuard::lock();

    assert_eq!(
        resolve_language_preference(LanguagePreference::System, Locale::ZhCn),
        Locale::ZhCn
    );
    assert_eq!(
        resolve_language_preference(LanguagePreference::System, Locale::EnUs),
        Locale::EnUs
    );
    assert_eq!(
        resolve_language_preference(LanguagePreference::ZhCn, Locale::EnUs),
        Locale::ZhCn
    );
    assert_eq!(
        resolve_language_preference(LanguagePreference::EnUs, Locale::ZhCn),
        Locale::EnUs
    );

    assert_eq!(init_system_locale(Some("en_US.UTF-8")), Locale::EnUs);
    assert_eq!(system_locale(), Locale::EnUs);

    assert_eq!(
        apply_language_preference(LanguagePreference::System),
        Locale::EnUs
    );
    assert_eq!(current_locale(), Locale::EnUs);
    assert_eq!(&*gpui_kit::component::locale(), "en");

    assert_eq!(
        apply_language_preference(LanguagePreference::ZhCn),
        Locale::ZhCn
    );
    assert_eq!(current_locale(), Locale::ZhCn);
    assert_eq!(&*gpui_kit::component::locale(), "zh-CN");

    assert_eq!(
        apply_language_preference(LanguagePreference::EnUs),
        Locale::EnUs
    );
    assert_eq!(current_locale(), Locale::EnUs);
    assert_eq!(&*gpui_kit::component::locale(), "en");
}

#[test]
fn lookup_fallback_and_single_pass_placeholder_formatting_are_safe() {
    let _guard = LocaleGuard::lock();
    set_locale(Locale::ZhCn);

    assert_eq!(t("unknown.missing.key"), "unknown.missing.key");
    assert_eq!(
        tf("{a} -> {b}", &[("a", "{b}"), ("b", "ok")]),
        "{b} -> ok",
        "single-pass substitution must not re-expand replacement values"
    );
    assert_eq!(
        tf("missing {a} {b}", &[("a", "1")]),
        "missing 1 {b}",
        "missing placeholder arguments must remain intact"
    );
    assert_eq!(
        tf("broken {prefix {a}", &[("a", "ok")]),
        "broken {prefix ok",
        "nested opening brace must not swallow following placeholders"
    );
    assert_eq!(
        extract_placeholders("已连接 {host}（{count} 个屏幕）{} { bad } {nested {id}"),
        ["count", "host", "id"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );
}

/// 递归收集目录下所有 `.rs` 文件路径，供 Wave 3 字面量翻译键覆盖检查复用。
fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// 从源码中提取所有非注释的 `i18n::t("...")` 与 `i18n::tf("..."` 字面量键调用。
///
/// 供 Wave 2 迁移期与 Wave 3 收尾门禁共用：跳过 `//` 行注释与 `/* ... */` 块注释，
/// 避免文档示例产生误报。
fn extract_literal_i18n_keys(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut keys = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        // 跳过行注释
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // 跳过块注释
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // 跳过字符字面量（如 `'"'`、`'/'`），避免单引号内的符号干扰后续字符串/注释扫描。
        // 仅在 1 字节或转义序列后紧跟闭合 `'` 时跳过，以免误伤 `'static` 等生命周期标注。
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\'') {
                i += 4;
                continue;
            }
            if bytes.get(i + 1).is_some_and(|b| *b != b'\\' && *b < 0x80)
                && bytes.get(i + 2) == Some(&b'\'')
            {
                i += 3;
                continue;
            }
        }
        // 跳过原始字符串字面量（如 `r"\\?\"`、`r#"..."#`、`br"..."`），避免反斜杠误转义右引号造成后续扫描反转
        if bytes[i] == b'r' || (bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'r')) {
            let prev_is_ident =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_is_ident {
                let mut j = if bytes[i] == b'b' { i + 2 } else { i + 1 };
                let mut hashes = 0usize;
                while bytes.get(j) == Some(&b'#') {
                    hashes += 1;
                    j += 1;
                }
                if bytes.get(j) == Some(&b'"') {
                    j += 1;
                    while j < bytes.len() {
                        if bytes[j] == b'"'
                            && j + hashes < bytes.len()
                            && bytes[j + 1..=j + hashes].iter().all(|b| *b == b'#')
                        {
                            j += 1 + hashes;
                            break;
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
        }
        // 跳过普通字符串字面量，避免把示例文案中的 i18n::t(...) 当作真实调用
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // 先判断当前字节为 ASCII `b'i'` 或 `b't'`，确保后续 `&source[i..]` 一定落在 UTF-8 字符边界上
        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_is_ident && (bytes[i] == b'i' || bytes[i] == b't') {
            let rest = &source[i..];
            let matched = rest
                .strip_prefix("i18n::tf")
                .or_else(|| rest.strip_prefix("i18n::t"))
                .or_else(|| {
                    // 支持 `use crate::i18n::{t, tf}` 后的非限定调用，通过已知域名前缀过滤无关同名函数
                    let prev_is_colon = i > 0 && bytes[i - 1] == b':';
                    if prev_is_colon {
                        None
                    } else {
                        rest.strip_prefix("tf").or_else(|| rest.strip_prefix('t'))
                    }
                });
            let is_qualified = rest.starts_with("i18n::");
            if let Some(after_fn) = matched {
                let after_ws = after_fn.trim_start();
                if let Some(after_paren) = after_ws.strip_prefix('(') {
                    let after_paren_ws = after_paren.trim_start();
                    if let Some(after_quote) = after_paren_ws.strip_prefix('"')
                        && let Some((key, consumed)) = read_string_literal_tail(after_quote)
                        && (is_qualified || has_known_i18n_domain_prefix(&key))
                    {
                        keys.push(key);
                        let offset = source.len() - after_quote.len() + consumed;
                        i = offset;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }

    keys
}

/// 读取已跳过左引号的字符串字面量内容及消耗字节数（含右引号）。
fn read_string_literal_tail(s: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, idx + 1)),
            '\\' => {
                let (_, escaped) = chars.next()?;
                match escaped {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn has_known_i18n_domain_prefix(key: &str) -> bool {
    const PREFIXES: [&str; 6] = [
        "common.",
        "console.",
        "settings.",
        "session.",
        "tools.",
        "desktop.",
    ];
    PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

#[test]
fn literal_i18n_calls_in_ui_and_desktop_sources_match_all_catalogs_with_no_orphans() {
    let catalogs = load_all_catalogs();
    let ui_src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let desktop_src_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .join("nndesk-desktop")
        .join("src");
    let mut files = Vec::new();
    collect_rs_files(&ui_src_root, &mut files);
    collect_rs_files(&desktop_src_root, &mut files);
    files.sort();

    let mut missing = Vec::new();
    let mut referenced = BTreeSet::new();
    for file in files {
        let content = fs::read_to_string(&file)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file.display()));
        for key in extract_literal_i18n_keys(&content) {
            referenced.insert(key.clone());
            for (locale, map) in &catalogs {
                if !map.contains_key(&key) {
                    missing.push(format!(
                        "{}: missing key `{key}` in locale `{}`",
                        file.display(),
                        locale.code()
                    ));
                }
            }
        }
    }

    assert!(
        missing.is_empty(),
        "found literal i18n keys missing from catalogs:\n{}",
        missing.join("\n")
    );

    let mut unused = Vec::new();
    if let Some((_, zh_map)) = catalogs.iter().find(|(loc, _)| *loc == Locale::ZhCn) {
        for key in zh_map.keys() {
            if !referenced.contains(key) {
                unused.push(key.clone());
            }
        }
    }
    assert!(
        unused.is_empty(),
        "found unused orphan i18n keys in catalogs:\n{}",
        unused.join("\n")
    );
}

#[test]
fn live_language_switching_updates_ui_helpers_and_component_locale() {
    let _guard = LocaleGuard::lock();
    let contains_cjk = |text: &str| text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));

    let env = nndesk_domain::PeerNetEnvSnapshot {
        nat_kind: nndesk_domain::NatTopologyKind::Cone,
        has_global_ipv6: true,
        tun_interface: None,
        proxy_detected: false,
        hw_encode: false,
        capture_backend: String::new(),
        missing_permissions: Vec::new(),
    };

    apply_language_preference(LanguagePreference::ZhCn);
    assert_eq!(&*gpui_kit::component::locale(), "zh-CN");
    let zh_tabs = nndesk_ui::SettingsTab::all();
    assert!(contains_cjk(zh_tabs[0].2));
    assert!(contains_cjk(&nndesk_ui::localize_permission_label(
        "screen_recording"
    )));
    assert!(contains_cjk(
        &nndesk_ui::link_diagnostics_panel::format_peer_net_env_line(&env)
    ));

    apply_language_preference(LanguagePreference::EnUs);
    assert_eq!(&*gpui_kit::component::locale(), "en");
    let en_tabs = nndesk_ui::SettingsTab::all();
    assert!(
        en_tabs
            .iter()
            .all(|(_, id, label)| !id.is_empty() && !label.is_empty() && !contains_cjk(label))
    );
    let en_perm = nndesk_ui::localize_permission_label("screen_recording");
    assert!(!contains_cjk(&en_perm) && !en_perm.is_empty());
    let en_nat = nndesk_ui::link_diagnostics_panel::format_peer_net_env_line(&env);
    assert!(!contains_cjk(&en_nat) && en_nat.contains("Cone NAT"));
}

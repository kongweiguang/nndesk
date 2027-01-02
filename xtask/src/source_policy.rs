//! 源码静态策略检查：
//! - 纯非 UI 模块允许内联 `#[cfg(test)] mod tests` 单元测试；`nndesk-ui` 继续强制测试外置与零 OS/I/O；
//! - 新增静态检测器：拦截 `#[async_trait]`、`unbounded_channel` 与跨 Crate `#[path = "..."]`。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use regex::Regex;
use serde_json::Value;

/// 单文件物理行数硬上限（`apps/*/src/`、`crates/*/src/` 与 `xtask/src/`）。
pub const MAX_SRC_FILE_LINES: usize = 500;

/// `apps/desktop/src/` 顶层直接条目数硬上限，防止百文件平铺回潮。
pub const MAX_DESKTOP_SRC_TOP_LEVEL_ENTRIES: usize = 12;

/// 校验工作区目录整洁度不变量：`apps/desktop/src/` 顶层收敛且 `crates/platform/src/platform` 已永久移除。
pub fn validate_layout_hygiene(workspace_root: &Path, violations: &mut Vec<String>) {
    let desktop_src = workspace_root.join("apps/desktop/src");
    if desktop_src.is_dir() {
        match fs::read_dir(&desktop_src) {
            Ok(entries) => {
                let mut count = 0usize;
                for entry in entries {
                    if entry.is_ok() {
                        count += 1;
                    }
                }
                if count > MAX_DESKTOP_SRC_TOP_LEVEL_ENTRIES {
                    violations.push(format!(
                        "apps/desktop/src/ has {count} top-level entries (max {MAX_DESKTOP_SRC_TOP_LEVEL_ENTRIES}); keep modules grouped under domain directories"
                    ));
                }
            }
            Err(error) => {
                violations.push(format!("cannot inspect {}: {error}", desktop_src.display()));
            }
        }
    }

    let nested_platform = workspace_root.join("crates/platform/src/platform");
    if nested_platform.exists() {
        violations.push(format!(
            "forbidden nested directory {} exists; keep capability modules flat under crates/platform/src/",
            nested_platform.display()
        ));
    }
}

/// 已清零三大编码禁令债务的包：违规立即阻断门禁；其余尚有 `#[async_trait]` 端口实现债务的包诚实记入审计告警。
pub fn is_strict_policy_package(name: &str) -> bool {
    matches!(
        name,
        "nndesk-proto"
            | "nndesk-testkit"
            | "nndesk-media"
            | "nndesk-agent"
            | "nndesk-client"
            | "nndesk-ui"
            | "nndesk-host"
            | "nndesk-update-helper"
            | "xtask"
    )
}

/// 扫描指定 crate 的 `src/` 目录，执行测试策略及三大编码禁令静态检查。
pub fn validate_external_tests(
    name: &str,
    package: &Value,
    violations: &mut Vec<String>,
    audit_warnings: &mut Vec<String>,
) {
    let Some(manifest) = package.get("manifest_path").and_then(Value::as_str) else {
        return;
    };
    let Some(package_root) = Path::new(manifest).parent() else {
        return;
    };
    let source_root = package_root.join("src");
    if !source_root.is_dir() {
        return;
    }

    let mut sources = Vec::new();
    if let Err(error) = collect_rust_sources(&source_root, &mut sources) {
        violations.push(format!("cannot inspect {name} source tree: {error}"));
        return;
    }

    let is_strict = is_strict_policy_package(name);

    for source in sources {
        match fs::read_to_string(&source) {
            Ok(contents) => {
                let target = if is_strict {
                    &mut *violations
                } else {
                    &mut *audit_warnings
                };
                validate_source_test_policy(name, package_root, &source, &contents, target);
                detect_async_trait(name, &source, &contents, target);
                detect_unbounded_channel(name, &source, &contents, target);
                detect_cross_crate_path(name, package_root, &source, &contents, target);
                detect_oversized_src_file(name, &source, &contents, violations);
            }
            Err(error) => violations.push(format!("cannot read {}: {error}", source.display())),
        }
    }
}

/// 对 `nndesk-ui` 保持严格外置测试策略；其余纯非 UI crate 允许内联 `#[cfg(test)] mod tests`。
pub fn validate_source_test_policy(
    package_name: &str,
    package_root: &Path,
    source: &Path,
    contents: &str,
    violations: &mut Vec<String>,
) {
    if package_name != "nndesk-ui" {
        return;
    }
    let Ok(test_attribute) =
        Regex::new(r#"^\s*#\s*\[\s*(?:test\s*\]|tokio\s*::\s*test(?:\s*\(|\s*\]))"#)
    else {
        return;
    };
    let Ok(cfg_attribute) = Regex::new(r#"^\s*#\s*\[\s*cfg\s*\((?P<expr>[^]]*)\)\s*\]\s*$"#) else {
        return;
    };
    let Ok(path_attribute) = Regex::new(r##"^\s*#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]\s*$"##) else {
        return;
    };
    let Ok(module_declaration) =
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*;")
    else {
        return;
    };
    let Ok(import_declaration) = Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?use\s+") else {
        return;
    };
    let lines = contents.lines().collect::<Vec<_>>();

    for (index, line) in lines.iter().enumerate() {
        if test_attribute.is_match(line) {
            violations.push(format!(
                "{package_name} contains inline test function in {}:{}; move tests under tests/",
                source.display(),
                index + 1
            ));
        }

        let Some(captures) = cfg_attribute.captures(line) else {
            continue;
        };
        let expression = captures.name("expr").map_or("", |m| m.as_str()).trim();
        if !cfg_expression_is_test_only(expression) {
            continue;
        }
        if next_test_module_path(&lines, index, &path_attribute, &module_declaration).is_some_and(
            |path| {
                path.as_deref()
                    .is_some_and(|rel| is_external_test_path(package_root, source, rel))
            },
        ) {
            continue;
        }
        if next_attribute_item(&lines, index).is_some_and(|item| import_declaration.is_match(item))
        {
            continue;
        }
        violations.push(format!(
            "{package_name} contains inline #[cfg(test)] item in {}:{}; move test implementation under tests/",
            source.display(),
            index + 1
        ));
    }
}

/// 静态拦截 `#[async_trait]` / `#[async_trait::async_trait]`，消除热路径 `Box<dyn Future>` 堆分配。
pub fn detect_async_trait(
    package_name: &str,
    source: &Path,
    contents: &str,
    out: &mut Vec<String>,
) {
    let Ok(pattern) = Regex::new(r"(?m)^\s*#\s*\[\s*(?:async_trait::)?async_trait\b") else {
        return;
    };
    let stripped = strip_line_comments(contents);
    for mat in pattern.find_iter(&stripped) {
        let line = line_number_at(&stripped, mat.start());
        out.push(format!(
            "{package_name} uses forbidden #[async_trait] in {}:{line}",
            source.display()
        ));
    }
}

/// 静态拦截 `unbounded_channel` / `crossbeam_channel::unbounded`，防止背压缺失导致 OOM。
pub fn detect_unbounded_channel(
    package_name: &str,
    source: &Path,
    contents: &str,
    out: &mut Vec<String>,
) {
    let Ok(pattern) =
        Regex::new(r"\b(?:unbounded_channel|crossbeam_channel::unbounded)\s*(?:::<|<|\()")
    else {
        return;
    };
    let stripped = strip_line_comments(contents);
    for mat in pattern.find_iter(&stripped) {
        let line = line_number_at(&stripped, mat.start());
        out.push(format!(
            "{package_name} uses forbidden unbounded channel in {}:{line}",
            source.display()
        ));
    }
}

/// 静态拦截跨 Crate 的 `#[path = "..."]`（相对路径跳出当前 crate 根目录）。
pub fn detect_cross_crate_path(
    package_name: &str,
    package_root: &Path,
    source: &Path,
    contents: &str,
    out: &mut Vec<String>,
) {
    let Ok(pattern) = Regex::new(r##"^\s*#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]"##) else {
        return;
    };
    let norm_root = normalize_lexical(package_root);
    let source_dir = source.parent().unwrap_or(package_root);
    for (idx, line) in contents.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let Some(captures) = pattern.captures(trimmed) else {
            continue;
        };
        let Some(rel) = captures.get(1).map(|m| m.as_str()) else {
            continue;
        };
        let resolved = normalize_lexical(&source_dir.join(rel));
        if !resolved.starts_with(&norm_root) {
            out.push(format!(
                "{package_name} contains cross-crate #[path = \"{rel}\"] in {}:{}",
                source.display(),
                idx + 1
            ));
        }
    }
}

/// 强制校验 `src/` 下单个 `.rs` 源文件不超过 `MAX_SRC_FILE_LINES`（500）物理行。
pub fn detect_oversized_src_file(
    package_name: &str,
    source: &Path,
    contents: &str,
    out: &mut Vec<String>,
) {
    let lines = contents.lines().count();
    if lines > MAX_SRC_FILE_LINES {
        out.push(format!(
            "{package_name} exceeds {MAX_SRC_FILE_LINES}-line limit ({lines} lines) in {}",
            source.display()
        ));
    }
}

/// 扫描 `nndesk-ui/src/`，禁止界面层直接访问文件系统、子进程、原始套接字或 `tokio`。
pub fn validate_ui_resource_sources(package: &Value, violations: &mut Vec<String>) {
    let Some(manifest) = package.get("manifest_path").and_then(Value::as_str) else {
        return;
    };
    let Some(package_root) = Path::new(manifest).parent() else {
        return;
    };
    let source_root = package_root.join("src");
    if !source_root.is_dir() {
        return;
    }

    let mut sources = Vec::new();
    if let Err(error) = collect_rust_sources(&source_root, &mut sources) {
        violations.push(format!("cannot inspect nndesk-ui source tree: {error}"));
        return;
    }
    for source in sources {
        match fs::read_to_string(&source) {
            Ok(contents) => validate_ui_source_text(&source, &contents, violations),
            Err(error) => violations.push(format!("cannot read {}: {error}", source.display())),
        }
    }
}

/// 剥离行注释后检查 UI 源码是否包含禁用的 `std::fs` / `std::process` / 原始网络套接字 / `tokio` 引用。
pub fn validate_ui_source_text(source: &Path, contents: &str, violations: &mut Vec<String>) {
    let fs_proc = Regex::new(r"\b(?:std|tokio)::(?:fs|process)(?:::|\b)").ok();
    let sockets = Regex::new(
        r"\b(?:std|tokio)::net::(?:TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener)\b",
    )
    .ok();
    let tokio_rt = Regex::new(r"\btokio::").ok();
    let stripped = strip_line_comments(contents);

    for (pattern, category) in [
        (fs_proc, "filesystem/process"),
        (sockets, "network socket"),
        (tokio_rt, "tokio runtime"),
    ] {
        let Some(regex) = pattern else {
            continue;
        };
        if let Some(found) = regex.find(&stripped) {
            let line_number = line_number_at(&stripped, found.start());
            violations.push(format!(
                "nndesk-ui source directly uses {category} API in {}:{line_number}; route access through client/agent",
                source.display()
            ));
        }
    }
}

fn strip_line_comments(contents: &str) -> String {
    contents
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                ""
            } else {
                trimmed.split_once("//").map_or(trimmed, |(code, _)| code)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn line_number_at(text: &str, byte_offset: usize) -> usize {
    text[..byte_offset].bytes().filter(|b| *b == b'\n').count() + 1
}

/// 纯词法路径归一化（支持不存在目标路径），用于准确判定跨 crate `#[path]` 越界与拓扑校验。
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(Component::ParentDir);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn next_test_module_path(
    lines: &[&str],
    cfg_index: usize,
    path_attribute: &Regex,
    module_declaration: &Regex,
) -> Option<Option<String>> {
    let mut path = None;
    for line in lines.iter().skip(cfg_index + 1) {
        let item = line.trim();
        if item.is_empty() || item.starts_with("//") {
            continue;
        }
        if item.starts_with("#[") {
            if let Some(captures) = path_attribute.captures(item) {
                path = captures.get(1).map(|m| m.as_str().to_owned());
            }
            continue;
        }
        return module_declaration.is_match(item).then_some(path);
    }
    None
}

fn is_external_test_path(package_root: &Path, source: &Path, relative_path: &str) -> bool {
    let Some(tests_root) = package_root.join("tests").canonicalize().ok() else {
        return false;
    };
    let Some(target) = source
        .parent()
        .map(|parent| parent.join(relative_path))
        .and_then(|path| path.canonicalize().ok())
    else {
        return false;
    };
    target.is_file() && target.starts_with(tests_root)
}

fn next_attribute_item<'a>(lines: &'a [&'a str], cfg_index: usize) -> Option<&'a str> {
    lines.iter().skip(cfg_index + 1).find_map(|line| {
        let item = line.trim();
        (!item.is_empty() && !item.starts_with('#') && !item.starts_with("//")).then_some(item)
    })
}

fn cfg_expression_is_test_only(expression: &str) -> bool {
    cfg_expression_without_test(expression) == Some(false)
}

fn cfg_expression_without_test(expression: &str) -> Option<bool> {
    let expression = expression.trim();
    if expression == "test" {
        return Some(false);
    }
    let open = expression.find('(')?;
    if !expression.ends_with(')') {
        return None;
    }
    let operator = expression[..open].trim();
    let inner = &expression[open + 1..expression.len() - 1];
    let values: Vec<Option<bool>> = split_cfg_arguments(inner)
        .into_iter()
        .map(cfg_expression_without_test)
        .collect();
    match operator {
        "all" if values.contains(&Some(false)) => Some(false),
        "all" if values.iter().all(|v| *v == Some(true)) => Some(true),
        "all" => None,
        "any" if values.contains(&Some(true)) => Some(true),
        "any" if values.iter().all(|v| *v == Some(false)) => Some(false),
        "any" => None,
        "not" if values.len() == 1 => values[0].map(|v| !v),
        _ => None,
    }
}

fn split_cfg_arguments(expression: &str) -> Vec<&str> {
    let mut args = Vec::new();
    let mut depth = 0u32;
    let mut start = 0usize;
    for (index, ch) in expression.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                args.push(expression[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    let tail = expression[start..].trim();
    if !tail.is_empty() {
        args.push(tail);
    }
    args
}

fn collect_rust_sources(directory: &Path, sources: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_rust_sources(&path, sources)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            sources.push(path);
        }
    }
    Ok(())
}

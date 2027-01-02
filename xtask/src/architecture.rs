//! NNDesk 工作区能力分层依赖 DAG、工具链版本与 GPUI 精确锁版本静态门禁。
//!
//! 强制校验单名词 `crates/*` 与 `apps/*` 拓扑、目录与包名 1:1 映射、可执行入口隔离、
//! 单向依赖矩阵、版本锁与源码策略。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::Path,
    process::Command,
};

use serde_json::Value;

use crate::{
    architecture_rules::{
        ALLOWED_WORKSPACE_PACKAGES, REQUIRED_WORKSPACE_PACKAGES, validate_layer_edges,
    },
    source_policy,
};

type CheckResult<T> = Result<T, Box<dyn Error>>;

/// 读取 `cargo metadata` 与 `Cargo.lock`，校验工作区能力 DAG、版本锁与源码策略。
pub fn check(root: &Path) -> CheckResult<()> {
    let output = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--locked", "--format-version", "1", "--no-deps"])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let packages = index_packages(&metadata)?;
    let workspace_root = metadata
        .get("workspace_root")
        .and_then(Value::as_str)
        .map(Path::new)
        .unwrap_or(root);
    let mut violations = Vec::new();
    let mut audit_warnings = Vec::new();
    validate_packages_with_layout(
        Some(workspace_root),
        &packages,
        &mut violations,
        &mut audit_warnings,
    );
    source_policy::validate_layout_hygiene(workspace_root, &mut violations);
    validate_lock_graph(root, &mut violations);

    if !audit_warnings.is_empty() {
        println!(
            "architecture audit (transitional Wave 1 debt): {} finding(s)",
            audit_warnings.len()
        );
        for warning in audit_warnings.iter().take(20) {
            println!("  [debt] {warning}");
        }
        if audit_warnings.len() > 20 {
            println!("  [debt] ... and {} more", audit_warnings.len() - 20);
        }
    }

    if violations.is_empty() {
        println!(
            "architecture boundaries: OK ({} workspace packages)",
            packages.len()
        );
        Ok(())
    } else {
        Err(violations.join("\n").into())
    }
}

fn index_packages(metadata: &Value) -> CheckResult<BTreeMap<String, Value>> {
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("cargo metadata did not return a package array")?;
    let mut indexed = BTreeMap::new();
    for package in packages {
        let name = package
            .get("name")
            .and_then(Value::as_str)
            .ok_or("cargo metadata package has no name")?;
        indexed.insert(name.to_owned(), package.clone());
    }
    Ok(indexed)
}

/// 校验包集合、版本声明、依赖 DAG 与源码策略（单元测试便捷入口）。
#[cfg(test)]
pub fn validate_packages(packages: &BTreeMap<String, Value>) -> Vec<String> {
    validate_packages_with_root(None, packages)
}

/// 在显式指定工作区根目录时校验包集合、目录拓扑、依赖 DAG 与源码策略。
#[cfg(test)]
pub fn validate_packages_with_root(
    workspace_root: Option<&Path>,
    packages: &BTreeMap<String, Value>,
) -> Vec<String> {
    let mut violations = Vec::new();
    let mut audit = Vec::new();
    validate_packages_with_layout(workspace_root, packages, &mut violations, &mut audit);
    violations
}

/// 校验包集合、1:1 目录命名与 `apps/`/`crates/` 隔离、依赖方向、版本锁与源码策略。
pub fn validate_packages_with_layout(
    workspace_root: Option<&Path>,
    packages: &BTreeMap<String, Value>,
    violations: &mut Vec<String>,
    audit_warnings: &mut Vec<String>,
) {
    let package_names: BTreeSet<String> = packages.keys().cloned().collect();
    validate_workspace_package_set(&package_names, violations);
    let app_packages = validate_layout_and_naming(workspace_root, packages, violations);

    for package in packages.values() {
        let Some(name) = package.get("name").and_then(Value::as_str) else {
            continue;
        };
        if package.get("edition").and_then(Value::as_str) != Some("2024") {
            violations.push(format!("{name} must use Rust edition 2024"));
        }
        if package.get("rust_version").and_then(Value::as_str) != Some("1.100") {
            violations.push(format!("{name} must declare rust-version = 1.100"));
        }
        if package.get("license").and_then(Value::as_str) != Some("GPL-3.0-or-later") {
            violations.push(format!("{name} must declare license = GPL-3.0-or-later"));
        }

        let deps = dependency_names(package);
        if deps.iter().any(|dep| dep.starts_with("tauri")) {
            violations.push(format!("{name} must not depend on Tauri: {deps:?}"));
        }

        // 任何工作区包（含 dev/build 依赖）不得反向依赖 `apps/*` 组合根。
        for dep in all_dependency_names(package) {
            if dep != name && app_packages.contains(&dep) {
                violations.push(format!(
                    "{name} must not depend on app package {dep} (apps/* are leaf composition roots)"
                ));
            }
        }

        validate_layer_edges(name, &deps, violations);
        validate_gpui_pins(name, package, violations);
        source_policy::validate_external_tests(name, package, violations, audit_warnings);
        if name == "nndesk-ui" {
            source_policy::validate_ui_resource_sources(package, violations);
        }
    }
}

/// 强制校验 1:1 目录-包名映射与 `apps/` vs `crates/` 二进制隔离律，并返回 `apps/*` 包名集合。
///
/// 设计原因：单名词目录与 `nndesk-<dir>` 一一对应可避免路径/包名双轨心智负担；
/// 将可复用库与可执行组合根物理分离并禁止反向依赖，防止未来出现跨应用耦合。
fn validate_layout_and_naming(
    workspace_root: Option<&Path>,
    packages: &BTreeMap<String, Value>,
    violations: &mut Vec<String>,
) -> BTreeSet<String> {
    let mut app_packages = BTreeSet::new();
    let norm_root = workspace_root.map(source_policy::normalize_lexical);

    for (name, package) in packages {
        let Some(manifest_str) = package.get("manifest_path").and_then(Value::as_str) else {
            violations.push(format!("{name} metadata is missing manifest_path"));
            continue;
        };
        let manifest = source_policy::normalize_lexical(Path::new(manifest_str));
        let Some(pkg_dir) = manifest.parent() else {
            violations.push(format!("{name} has invalid manifest_path: {manifest_str}"));
            continue;
        };
        let Some(dir_name) = pkg_dir.file_name().and_then(|s| s.to_str()) else {
            violations.push(format!(
                "{name} has invalid package directory: {manifest_str}"
            ));
            continue;
        };

        if name == "xtask" {
            let valid_root = norm_root
                .as_deref()
                .is_none_or(|root| pkg_dir.parent() == Some(root));
            if dir_name != "xtask" || !valid_root {
                violations.push(format!(
                    "xtask must reside at <root>/xtask/Cargo.toml, found {manifest_str}"
                ));
            }
            continue;
        }

        let Some(group_dir) = pkg_dir.parent() else {
            violations.push(format!(
                "{name} must reside under crates/<dir> or apps/<dir>, found {manifest_str}"
            ));
            continue;
        };
        let group_name = group_dir.file_name().and_then(|s| s.to_str());
        let valid_root = norm_root
            .as_deref()
            .is_none_or(|root| group_dir.parent() == Some(root));
        if !valid_root || !matches!(group_name, Some("crates" | "apps")) {
            violations.push(format!(
                "{name} must reside at <root>/crates/<dir>/Cargo.toml or <root>/apps/<dir>/Cargo.toml, found {manifest_str}"
            ));
            continue;
        }

        let expected_name = format!("nndesk-{dir_name}");
        if name != &expected_name {
            violations.push(format!(
                "{name} violates 1:1 naming law for {group_name:?}/{dir_name}: expected package name {expected_name}"
            ));
        }

        let has_bin = has_bin_target(package);
        match group_name {
            Some("crates") if has_bin => {
                violations.push(format!(
                    "{name} under crates/* must not define any \"bin\" target"
                ));
            }
            Some("apps") => {
                app_packages.insert(name.clone());
                if !has_bin {
                    violations.push(format!(
                        "{name} under apps/* must define at least one \"bin\" target"
                    ));
                }
            }
            _ => {}
        }
    }

    app_packages
}

fn has_bin_target(package: &Value) -> bool {
    package
        .get("targets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|target| {
            target
                .get("kind")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|kind| kind.as_str() == Some("bin"))
        })
}

fn all_dependency_names(package: &Value) -> BTreeSet<String> {
    package
        .get("dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|dep| {
            [
                dep.get("name").and_then(Value::as_str),
                dep.get("rename").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .map(str::to_owned)
        })
        .collect()
}

fn validate_workspace_package_set(names: &BTreeSet<String>, violations: &mut Vec<String>) {
    for required in REQUIRED_WORKSPACE_PACKAGES {
        if !names.contains(*required) {
            violations.push(format!("missing required workspace package: {required}"));
        }
    }
    let allowed: BTreeSet<&str> = ALLOWED_WORKSPACE_PACKAGES.iter().copied().collect();
    for name in names {
        if !allowed.contains(name.as_str()) {
            violations.push(format!("unexpected workspace package: {name}"));
        }
    }
}

fn dependency_names(package: &Value) -> BTreeSet<String> {
    package
        .get("dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|dep| {
            dep.get("kind").is_none_or(Value::is_null)
                || dep.get("kind").and_then(Value::as_str) == Some("normal")
        })
        .flat_map(|dep| {
            [
                dep.get("name").and_then(Value::as_str),
                dep.get("rename").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .map(str::to_owned)
        })
        .collect()
}

fn validate_gpui_pins(name: &str, package: &Value, violations: &mut Vec<String>) {
    if name == "nndesk-ui" || name == "nndesk-desktop" {
        check_requirement(package, "gpui-kit", "=1.2.0", name, violations);
        check_requirement(package, "gpui", "=0.3.0", name, violations);
    }
    if name == "nndesk-desktop" {
        check_requirement(package, "gpui_platform", "=0.3.0", name, violations);
    }
}

fn check_requirement(
    package: &Value,
    dependency_name: &str,
    expected: &str,
    package_name: &str,
    violations: &mut Vec<String>,
) {
    let renamed = dependency_name.replace('-', "_");
    let dependency = package
        .get("dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|dep| {
            dep.get("name").and_then(Value::as_str) == Some(dependency_name)
                || dep.get("rename").and_then(Value::as_str) == Some(renamed.as_str())
        });
    let found = dependency
        .and_then(|dep| dep.get("req"))
        .and_then(Value::as_str);
    if found != Some(expected) {
        violations.push(format!(
            "{package_name} must pin {dependency_name} to {expected}, found {found:?}"
        ));
    }
}

fn validate_lock_graph(root: &Path, violations: &mut Vec<String>) {
    let lock_path = root.join("Cargo.lock");
    let contents = match fs::read_to_string(&lock_path) {
        Ok(text) => text,
        Err(error) => {
            violations.push(format!("cannot read Cargo.lock: {error}"));
            return;
        }
    };
    let document: toml::Value = match toml::from_str(&contents) {
        Ok(doc) => doc,
        Err(error) => {
            violations.push(format!("cannot parse Cargo.lock: {error}"));
            return;
        }
    };
    let Some(packages) = document.get("package").and_then(toml::Value::as_array) else {
        violations.push("Cargo.lock does not contain a package array".to_owned());
        return;
    };

    for package in packages {
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let is_forbidden_webview = matches!(lower.as_str(), "wry" | "webview2-com" | "webkit2gtk")
            || ((lower == "tauri" || lower.starts_with("tauri-"))
                && lower != "tauri-winrt-notification");
        if is_forbidden_webview {
            violations.push(format!("Cargo.lock resolves forbidden package {name}"));
        }
        if name == "gpui-pre" || (name.starts_with("gpui-pre-") && name != "gpui-pre-macros") {
            violations.push(format!("Cargo.lock resolves legacy GPUI package {name}"));
        }
        if name == "gpui-pre-macros" {
            let version = package.get("version").and_then(toml::Value::as_str);
            if version != Some("0.3.16") {
                violations.push(format!(
                    "Cargo.lock resolves {name} to {version:?}, expected gpui-kit 1.2.0 macro dep 0.3.16"
                ));
            }
        }
        if name.starts_with("gpui_") {
            let version = package.get("version").and_then(toml::Value::as_str);
            if version != Some("0.3.0") {
                violations.push(format!(
                    "Cargo.lock resolves {name} to {version:?}, expected official GPUI 0.3.0"
                ));
            }
        }
    }

    for (name, expected) in [
        ("gpui-kit", "1.2.0"),
        ("gpui-base", "1.2.0"),
        ("gpui-component", "1.2.0"),
        ("gpui-kit-assets", "1.2.0"),
        ("gpui", "0.3.0"),
        ("gpui_platform", "0.3.0"),
        ("gpui-macros", "0.3.0"),
    ] {
        validate_locked_version(packages, name, expected, violations);
    }
}

fn validate_locked_version(
    packages: &[toml::Value],
    name: &str,
    expected: &str,
    violations: &mut Vec<String>,
) {
    let matching: Vec<&toml::Value> = packages
        .iter()
        .filter(|pkg| pkg.get("name").and_then(toml::Value::as_str) == Some(name))
        .collect();
    let versions: BTreeSet<&str> = matching
        .iter()
        .filter_map(|pkg| pkg.get("version").and_then(toml::Value::as_str))
        .collect();
    if matching.len() != 1 || versions.len() != 1 || !versions.contains(expected) {
        violations.push(format!(
            "Cargo.lock must resolve {name} exactly once at {expected}, found {versions:?}"
        ));
    }
}

#[cfg(test)]
#[path = "../tests/unit/architecture.rs"]
mod tests;

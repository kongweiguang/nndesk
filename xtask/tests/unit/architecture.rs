//! `xtask` 架构门禁单元测试：验证 DDD 依赖红线、版本锁、测试外置策略与 UI 资源隔离规则。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, path::Path};

use serde_json::{Value, json};

use super::validate_packages;
use crate::source_policy::{validate_source_test_policy, validate_ui_source_text};

fn make_pkg(name: &str, deps: &[(&str, &str)]) -> Value {
    let dependencies: Vec<Value> = deps
        .iter()
        .map(|(dep_name, req)| {
            json!({
                "name": dep_name,
                "req": req,
                "kind": null
            })
        })
        .collect();
    json!({
        "name": name,
        "edition": "2024",
        "rust_version": "1.98",
        "license": "GPL-3.0-or-later",
        "dependencies": dependencies
    })
}

fn valid_workspace() -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    map.insert(
        "nndesk-domain".to_owned(),
        make_pkg("nndesk-domain", &[("serde", "^1"), ("thiserror", "^2")]),
    );
    map.insert(
        "nndesk-protocol".to_owned(),
        make_pkg(
            "nndesk-protocol",
            &[("nndesk-domain", "^0.1"), ("postcard", "^1.2")],
        ),
    );
    map.insert(
        "nndesk-application".to_owned(),
        make_pkg(
            "nndesk-application",
            &[("nndesk-domain", "^0.1"), ("nndesk-protocol", "^0.1")],
        ),
    );
    map.insert(
        "nndesk-transport".to_owned(),
        make_pkg(
            "nndesk-transport",
            &[
                ("nndesk-domain", "^0.1"),
                ("nndesk-protocol", "^0.1"),
                ("nndesk-application", "^0.1"),
            ],
        ),
    );
    map.insert(
        "nndesk-media".to_owned(),
        make_pkg(
            "nndesk-media",
            &[
                ("nndesk-domain", "^0.1"),
                ("nndesk-protocol", "^0.1"),
                ("nndesk-application", "^0.1"),
            ],
        ),
    );
    map.insert(
        "nndesk-infrastructure".to_owned(),
        make_pkg(
            "nndesk-infrastructure",
            &[("nndesk-domain", "^0.1"), ("nndesk-application", "^0.1")],
        ),
    );
    map.insert(
        "nndesk-ui".to_owned(),
        make_pkg(
            "nndesk-ui",
            &[
                ("nndesk-domain", "^0.1"),
                ("nndesk-application", "^0.1"),
                ("gpui-kit", "=0.11.0"),
                ("gpui-pre", "=0.3.14"),
            ],
        ),
    );
    map.insert(
        "nndesk-host".to_owned(),
        make_pkg(
            "nndesk-host",
            &[
                ("nndesk-domain", "^0.1"),
                ("nndesk-application", "^0.1"),
                ("nndesk-transport", "^0.1"),
                ("nndesk-media", "^0.1"),
                ("nndesk-infrastructure", "^0.1"),
            ],
        ),
    );
    map.insert(
        "nndesk-desktop".to_owned(),
        make_pkg(
            "nndesk-desktop",
            &[
                ("nndesk-domain", "^0.1"),
                ("nndesk-application", "^0.1"),
                ("nndesk-transport", "^0.1"),
                ("nndesk-media", "^0.1"),
                ("nndesk-infrastructure", "^0.1"),
                ("nndesk-ui", "^0.1"),
                ("gpui-kit", "=0.11.0"),
                ("gpui-pre", "=0.3.14"),
            ],
        ),
    );
    map.insert("xtask".to_owned(), make_pkg("xtask", &[("regex", "^1")]));
    map
}

#[test]
fn valid_ddd_workspace_passes_all_checks() {
    let packages = valid_workspace();
    let violations = validate_packages(&packages);
    assert!(
        violations.is_empty(),
        "unexpected violations: {violations:?}"
    );
}

#[test]
fn catches_cross_layer_and_forbidden_runtime_dependencies() {
    let mut packages = valid_workspace();
    // domain 不允许引入 tokio
    packages.insert(
        "nndesk-domain".to_owned(),
        make_pkg("nndesk-domain", &[("serde", "^1"), ("tokio", "^1")]),
    );
    // transport 与 media 严禁横向依赖
    packages.insert(
        "nndesk-transport".to_owned(),
        make_pkg("nndesk-transport", &[("nndesk-media", "^0.1")]),
    );
    // ui 禁止依赖 tokio 与松散版本 gpui-kit
    packages.insert(
        "nndesk-ui".to_owned(),
        make_pkg(
            "nndesk-ui",
            &[
                ("nndesk-domain", "^0.1"),
                ("tokio", "^1"),
                ("gpui-kit", "^0.11.0"),
                ("gpui-pre", "=0.3.14"),
            ],
        ),
    );

    // infrastructure 严禁直接依赖 protocol
    packages.insert(
        "nndesk-infrastructure".to_owned(),
        make_pkg("nndesk-infrastructure", &[("nndesk-protocol", "^0.1")]),
    );

    let violations = validate_packages(&packages);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-domain has forbidden dependency tokio"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-transport has forbidden dependency nndesk-media"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-infrastructure has forbidden dependency nndesk-protocol"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-ui has forbidden dependency tokio"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-ui must pin gpui-kit to =0.11.0"))
    );
}

#[test]
fn rejects_pty_and_opus_leaks_into_pure_or_ui_layers() {
    let mut packages = valid_workspace();
    packages.insert(
        "nndesk-domain".to_owned(),
        make_pkg(
            "nndesk-domain",
            &[("serde", "^1"), ("portable-pty", "^0.9")],
        ),
    );
    packages.insert(
        "nndesk-protocol".to_owned(),
        make_pkg(
            "nndesk-protocol",
            &[("nndesk-domain", "^0.1"), ("opus1", "^0.3")],
        ),
    );
    packages.insert(
        "nndesk-application".to_owned(),
        make_pkg(
            "nndesk-application",
            &[
                ("nndesk-domain", "^0.1"),
                ("nndesk-protocol", "^0.1"),
                ("portable-pty", "^0.9"),
            ],
        ),
    );
    packages.insert(
        "nndesk-ui".to_owned(),
        make_pkg(
            "nndesk-ui",
            &[
                ("nndesk-domain", "^0.1"),
                ("nndesk-application", "^0.1"),
                ("gpui-kit", "=0.11.0"),
                ("gpui-pre", "=0.3.14"),
                ("portable-pty", "^0.9"),
                ("opus1", "^0.3"),
                ("sonora-aec3", "^0.3"),
            ],
        ),
    );

    let violations = validate_packages(&packages);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-domain has forbidden dependency portable-pty"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-protocol has forbidden dependency opus1"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-application has forbidden dependency portable-pty"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-ui has forbidden dependency portable-pty"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-ui has forbidden dependency opus1"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-ui has forbidden dependency sonora-aec3"))
    );
}

#[test]
fn catches_inline_tests_and_direct_ui_fs_usage() {
    let mut violations = Vec::new();
    validate_source_test_policy(
        "nndesk-domain",
        Path::new("crates/domain"),
        Path::new("crates/domain/src/lib.rs"),
        "#[cfg(all(test, windows))]\nmod tests {\n    #[test]\n    fn bad() {}\n}\n",
        &mut violations,
    );
    assert!(
        violations.len() >= 2,
        "expected inline test violations: {violations:?}"
    );

    let mut ui_violations = Vec::new();
    validate_ui_source_text(
        Path::new("crates/nndesk-ui/src/console/mod.rs"),
        "pub fn load() { let _ = std::fs::read_to_string(\"a\"); }\n",
        &mut ui_violations,
    );
    assert!(
        ui_violations
            .iter()
            .any(|v| v.contains("filesystem/process")),
        "expected UI fs violation: {ui_violations:?}"
    );
}

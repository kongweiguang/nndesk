//! `xtask` 架构门禁单元测试：验证最终 12 包能力分层 DAG 与三大静态禁令检测器。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, path::Path};

use serde_json::{Value, json};

use super::validate_packages;
use crate::source_policy::{
    MAX_SRC_FILE_LINES, detect_async_trait, detect_cross_crate_path, detect_oversized_src_file,
    detect_unbounded_channel, is_strict_policy_package, validate_source_test_policy,
    validate_ui_source_text,
};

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
        "rust_version": "1.100",
        "license": "GPL-3.0-or-later",
        "dependencies": dependencies
    })
}

fn valid_v2_workspace() -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    map.insert(
        "nndesk-proto".to_owned(),
        make_pkg("nndesk-proto", &[("serde", "^1"), ("postcard", "^1.2")]),
    );
    map.insert(
        "nndesk-testkit".to_owned(),
        make_pkg("nndesk-testkit", &[("nndesk-proto", "^0.1")]),
    );
    map.insert(
        "nndesk-session-core".to_owned(),
        make_pkg("nndesk-session-core", &[("nndesk-proto", "^0.1")]),
    );
    map.insert(
        "nndesk-net".to_owned(),
        make_pkg(
            "nndesk-net",
            &[("nndesk-proto", "^0.1"), ("nndesk-session-core", "^0.1")],
        ),
    );
    map.insert(
        "nndesk-media".to_owned(),
        make_pkg(
            "nndesk-media",
            &[("nndesk-proto", "^0.1"), ("nndesk-session-core", "^0.1")],
        ),
    );
    map.insert(
        "nndesk-platform".to_owned(),
        make_pkg(
            "nndesk-platform",
            &[("nndesk-proto", "^0.1"), ("nndesk-session-core", "^0.1")],
        ),
    );
    map.insert(
        "nndesk-host-runtime".to_owned(),
        make_pkg(
            "nndesk-host-runtime",
            &[
                ("nndesk-proto", "^0.1"),
                ("nndesk-session-core", "^0.1"),
                ("nndesk-net", "^0.1"),
                ("nndesk-media", "^0.1"),
                ("nndesk-platform", "^0.1"),
            ],
        ),
    );
    map.insert(
        "nndesk-client-runtime".to_owned(),
        make_pkg(
            "nndesk-client-runtime",
            &[
                ("nndesk-proto", "^0.1"),
                ("nndesk-session-core", "^0.1"),
                ("nndesk-net", "^0.1"),
                ("nndesk-media", "^0.1"),
                ("nndesk-platform", "^0.1"),
            ],
        ),
    );
    map.insert(
        "nndesk-ui".to_owned(),
        make_pkg(
            "nndesk-ui",
            &[
                ("nndesk-proto", "^0.1"),
                ("nndesk-session-core", "^0.1"),
                ("gpui-kit", "=1.2.0"),
                ("gpui", "=0.3.0"),
            ],
        ),
    );
    map.insert(
        "nndesk-host".to_owned(),
        make_pkg("nndesk-host", &[("nndesk-host-runtime", "^0.1")]),
    );
    map.insert(
        "nndesk-desktop".to_owned(),
        make_pkg(
            "nndesk-desktop",
            &[
                ("nndesk-client-runtime", "^0.1"),
                ("nndesk-host-runtime", "^0.1"),
                ("nndesk-ui", "^0.1"),
                ("gpui-kit", "=1.2.0"),
                ("gpui", "=0.3.0"),
                ("gpui_platform", "=0.3.0"),
            ],
        ),
    );
    map.insert("xtask".to_owned(), make_pkg("xtask", &[("regex", "^1")]));
    map
}

#[test]
fn valid_v2_capability_dag_passes_all_checks() {
    let violations = validate_packages(&valid_v2_workspace());
    assert!(
        violations.is_empty(),
        "unexpected violations: {violations:?}"
    );
}

#[test]
fn rejects_removed_legacy_crates_and_cross_layer_edges() {
    let mut packages = valid_v2_workspace();
    packages.insert(
        "nndesk-domain".to_owned(),
        make_pkg("nndesk-domain", &[("nndesk-proto", "^0.1")]),
    );
    packages.insert(
        "nndesk-proto".to_owned(),
        make_pkg("nndesk-proto", &[("serde", "^1"), ("tokio", "^1")]),
    );
    packages.insert(
        "nndesk-testkit".to_owned(),
        make_pkg("nndesk-testkit", &[("gpui", "=0.3.0")]),
    );
    packages.insert(
        "nndesk-net".to_owned(),
        make_pkg("nndesk-net", &[("nndesk-media", "^0.1")]),
    );
    packages.insert(
        "nndesk-ui".to_owned(),
        make_pkg(
            "nndesk-ui",
            &[
                ("nndesk-client-runtime", "^0.1"),
                ("gpui-kit", "=1.2.0"),
                ("gpui", "=0.3.0"),
            ],
        ),
    );

    let violations = validate_packages(&packages);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("unexpected workspace package: nndesk-domain"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-proto has forbidden dependency tokio"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-testkit has forbidden dependency gpui"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-net has forbidden dependency nndesk-media"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("nndesk-ui has forbidden dependency nndesk-client-runtime"))
    );
}

#[test]
fn allows_inline_tests_in_pure_non_ui_but_keeps_ui_strict() {
    let mut pure_violations = Vec::new();
    validate_source_test_policy(
        "nndesk-proto",
        Path::new("crates/proto"),
        Path::new("crates/proto/src/frame_recovery.rs"),
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn ok() {}\n}\n",
        &mut pure_violations,
    );
    assert!(
        pure_violations.is_empty(),
        "pure inline tests should be allowed: {pure_violations:?}"
    );

    let mut ui_test_violations = Vec::new();
    validate_source_test_policy(
        "nndesk-ui",
        Path::new("crates/nndesk-ui"),
        Path::new("crates/nndesk-ui/src/lib.rs"),
        "#[cfg(all(test, windows))]\nmod tests {\n    #[test]\n    fn bad() {}\n}\n",
        &mut ui_test_violations,
    );
    assert!(
        ui_test_violations.len() >= 2,
        "UI inline tests must remain forbidden: {ui_test_violations:?}"
    );

    let mut ui_io_violations = Vec::new();
    validate_ui_source_text(
        Path::new("crates/nndesk-ui/src/console/mod.rs"),
        "pub fn load() { let _ = std::fs::read_to_string(\"a\"); }\n",
        &mut ui_io_violations,
    );
    assert!(
        ui_io_violations
            .iter()
            .any(|v| v.contains("filesystem/process"))
    );
}

#[test]
fn detects_async_trait_unbounded_channel_and_cross_crate_path() {
    let mut v = Vec::new();
    detect_async_trait(
        "nndesk-net",
        Path::new("crates/net/src/conn.rs"),
        "// #[async_trait] ignored in comment\n#[async_trait::async_trait]\npub trait Foo {}\n",
        &mut v,
    );
    assert_eq!(v.len(), 1);
    assert!(v[0].contains("#[async_trait]"));

    v.clear();
    detect_unbounded_channel(
        "nndesk-host-runtime",
        Path::new("crates/host-runtime/src/ext.rs"),
        "let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<u8>();\nlet _ = crossbeam_channel::unbounded();\n",
        &mut v,
    );
    assert_eq!(v.len(), 2);

    v.clear();
    detect_cross_crate_path(
        "nndesk-desktop",
        Path::new("crates/nndesk-desktop"),
        Path::new("crates/nndesk-desktop/src/host_pumps.rs"),
        "#[path = \"../../nndesk-host/src/standalone_clipboard_bulk.rs\"]\nmod bulk;\n#[path = \"sub/local.rs\"]\nmod local;\n",
        &mut v,
    );
    assert_eq!(v.len(), 1);
    assert!(v[0].contains("cross-crate #[path"));
}

#[test]
fn enforces_500_line_src_limit_and_strict_package_promotions() {
    for pkg in ["nndesk-media", "nndesk-ui", "nndesk-host"] {
        assert!(
            is_strict_policy_package(pkg),
            "{pkg} must be promoted to strict policy package"
        );
    }

    let ok_src = "// line\n".repeat(MAX_SRC_FILE_LINES);
    let mut violations = Vec::new();
    detect_oversized_src_file(
        "nndesk-session-core",
        Path::new("crates/session-core/src/ok.rs"),
        &ok_src,
        &mut violations,
    );
    assert!(violations.is_empty(), "500 lines must pass: {violations:?}");

    let bad_src = "// line\n".repeat(MAX_SRC_FILE_LINES + 1);
    detect_oversized_src_file(
        "nndesk-session-core",
        Path::new("crates/session-core/src/too_big.rs"),
        &bad_src,
        &mut violations,
    );
    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("500-line limit (501 lines)"));
}

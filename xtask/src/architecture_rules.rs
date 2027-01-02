//! NNDesk 工作区能力分层依赖白名单、禁令表与层间边校验规则。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

pub(crate) const REQUIRED_WORKSPACE_PACKAGES: &[&str] = &["xtask", "nndesk-host", "nndesk-desktop"];

pub(crate) const ALLOWED_WORKSPACE_PACKAGES: &[&str] = &[
    // Layer 0 & 测试底座
    "nndesk-proto",
    "nndesk-testkit",
    // Layer 1 系统能力
    "nndesk-net",
    "nndesk-media",
    "nndesk-platform",
    // Layer 2 统一运行时
    "nndesk-host-runtime",
    "nndesk-client-runtime",
    // Layer 3 纯界面与薄宿主壳
    "nndesk-ui",
    "nndesk-host",
    "nndesk-desktop",
    "xtask",
    // Wave 1 过渡门面/旧包（Wave 2 收口后移除）
    "nndesk-domain",
    "nndesk-protocol",
    "nndesk-application",
    "nndesk-transport",
    "nndesk-infrastructure",
];

const PROTO_ALLOWED_DEPENDENCIES: &[&str] = &[
    "base64",
    "blake3",
    "bytes",
    "chrono",
    "postcard",
    "serde",
    "serde_json",
    "thiserror",
    "uuid",
];

const DOMAIN_ALLOWED_DEPENDENCIES: &[&str] =
    &["nndesk-proto", "chrono", "serde", "thiserror", "uuid"];

const PROTOCOL_ALLOWED_DEPENDENCIES: &[&str] = &[
    "nndesk-proto",
    "nndesk-domain",
    "blake3",
    "bytes",
    "postcard",
    "serde",
    "thiserror",
    "uuid",
];

const TESTKIT_ALLOWED_DEPENDENCIES: &[&str] = &[
    "nndesk-proto",
    "nndesk-domain",
    "nndesk-protocol",
    "bytes",
    "serde",
    "serde_json",
    "thiserror",
    "uuid",
];

const GPUI_CRATES: &[&str] = &[
    "gpui",
    "gpui-kit",
    "gpui-macros",
    "gpui_platform",
    "gpui-pre",
    "gpui-pre-platform",
];

const UI_FORBIDDEN_DEPENDENCIES: &[&str] = &[
    "nndesk-protocol",
    "nndesk-transport",
    "nndesk-net",
    "nndesk-media",
    "nndesk-infrastructure",
    "nndesk-platform",
    "nndesk-host-runtime",
    "nndesk-client-runtime",
    "nndesk-host",
    "nndesk-desktop",
    "arboard",
    "axum",
    "cpal",
    "dirs",
    "enigo",
    "gtk",
    "iroh",
    "iroh-mdns-address-lookup",
    "keyring",
    "objc2-web-kit",
    "openh264",
    "opus",
    "opus1",
    "opusic-sys",
    "audiopus",
    "audiopus_sys",
    "libopus_sys",
    "mousiki",
    "portable-pty",
    "reqwest",
    "rfd",
    "rusqlite",
    "sonora",
    "sonora-aec3",
    "sqlx",
    "tokio",
    "tokio-util",
    "webview2-com",
    "webkit2gtk",
    "windows",
    "windows-sys",
    "wry",
    "yuvutils-rs",
];

fn check_whitelist(
    name: &str,
    deps: &BTreeSet<String>,
    allowed: &[&str],
    reason: &str,
    violations: &mut Vec<String>,
) {
    for dep in deps {
        if !allowed.contains(&dep.as_str()) {
            violations.push(format!("{name} has forbidden dependency {dep} ({reason})"));
        }
    }
}

/// 强制校验能力分层单向依赖矩阵（支持新 DAG 与 Wave 1 过渡门面并行校验）。
pub(crate) fn validate_layer_edges(
    name: &str,
    deps: &BTreeSet<String>,
    violations: &mut Vec<String>,
) {
    match name {
        "nndesk-proto" => {
            check_whitelist(
                name,
                deps,
                PROTO_ALLOWED_DEPENDENCIES,
                "zero I/O, zero async, zero C deps allowed",
                violations,
            );
            return;
        }
        "nndesk-domain" => {
            check_whitelist(
                name,
                deps,
                DOMAIN_ALLOWED_DEPENDENCIES,
                "only pure domain deps or nndesk-proto facade allowed",
                violations,
            );
            return;
        }
        "nndesk-protocol" => {
            check_whitelist(
                name,
                deps,
                PROTOCOL_ALLOWED_DEPENDENCIES,
                "zero I/O or runtime deps allowed",
                violations,
            );
            return;
        }
        "nndesk-testkit" => {
            check_whitelist(
                name,
                deps,
                TESTKIT_ALLOWED_DEPENDENCIES,
                "testkit must stay lightweight and UI/runtime-free",
                violations,
            );
            return;
        }
        _ => {}
    }

    let forbidden: &[&str] = match name {
        "nndesk-application" => &[
            "nndesk-transport",
            "nndesk-net",
            "nndesk-media",
            "nndesk-infrastructure",
            "nndesk-platform",
            "nndesk-host-runtime",
            "nndesk-client-runtime",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
            "arboard",
            "cpal",
            "iroh",
            "keyring",
            "openh264",
            "opus1",
            "portable-pty",
            "rusqlite",
            "sonora",
            "sonora-aec3",
            "windows",
            "windows-sys",
            "yuvutils-rs",
        ],
        "nndesk-net" | "nndesk-transport" => &[
            "nndesk-media",
            "nndesk-infrastructure",
            "nndesk-platform",
            "nndesk-host-runtime",
            "nndesk-client-runtime",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
            "keyring",
            "openh264",
            "opus1",
            "portable-pty",
            "rusqlite",
            "sonora",
            "sonora-aec3",
            "yuvutils-rs",
        ],
        "nndesk-media" => &[
            "nndesk-transport",
            "nndesk-net",
            "nndesk-infrastructure",
            "nndesk-platform",
            "nndesk-host-runtime",
            "nndesk-client-runtime",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
            "iroh",
            "iroh-mdns-address-lookup",
            "keyring",
            "portable-pty",
            "rusqlite",
        ],
        "nndesk-platform" | "nndesk-infrastructure" => &[
            "nndesk-protocol",
            "nndesk-transport",
            "nndesk-net",
            "nndesk-media",
            "nndesk-host-runtime",
            "nndesk-client-runtime",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
            "iroh",
            "iroh-mdns-address-lookup",
            "openh264",
            "opus1",
            "sonora",
            "sonora-aec3",
            "yuvutils-rs",
        ],
        "nndesk-host-runtime" => &[
            "nndesk-client-runtime",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
        ],
        "nndesk-client-runtime" => &[
            "nndesk-host-runtime",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
        ],
        "nndesk-ui" => UI_FORBIDDEN_DEPENDENCIES,
        "nndesk-host" => &["nndesk-ui", "nndesk-desktop"],
        "nndesk-desktop" => &["nndesk-host"],
        "xtask" => &[
            "nndesk-proto",
            "nndesk-domain",
            "nndesk-protocol",
            "nndesk-application",
            "nndesk-transport",
            "nndesk-net",
            "nndesk-media",
            "nndesk-infrastructure",
            "nndesk-platform",
            "nndesk-host-runtime",
            "nndesk-client-runtime",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
        ],
        _ => &[],
    };

    let forbids_gpui = matches!(
        name,
        "nndesk-application"
            | "nndesk-net"
            | "nndesk-transport"
            | "nndesk-media"
            | "nndesk-platform"
            | "nndesk-infrastructure"
            | "nndesk-host-runtime"
            | "nndesk-client-runtime"
            | "nndesk-host"
    );
    for dep in forbidden
        .iter()
        .chain(if forbids_gpui { GPUI_CRATES } else { &[] })
    {
        if deps.contains(*dep) || deps.contains(&dep.replace('-', "_")) {
            violations.push(format!("{name} has forbidden dependency {dep}"));
        }
    }
}

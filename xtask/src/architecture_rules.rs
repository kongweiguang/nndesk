//! NNDesk 最终能力分层依赖白名单、禁令表与层间边校验规则（12 业务包 + `xtask`）。
//!
//! 设计原因：Phase 5A 落地单名词 `crates/*` 与 `apps/*` 拓扑，将核心/宿主/客户端运行时
//! 统一为 `core` / `agent` / `client`，并将可执行组合根迁至 `apps/host`、`apps/desktop`
//! 与独立无界面更新执行器 `apps/update-helper`。
//! 此处锁定干净的 13 包单向能力 DAG，严防逆向依赖与旧机械分层回流。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

pub(crate) const REQUIRED_WORKSPACE_PACKAGES: &[&str] = &[
    "nndesk-proto",
    "nndesk-testkit",
    "nndesk-core",
    "nndesk-net",
    "nndesk-media",
    "nndesk-platform",
    "nndesk-agent",
    "nndesk-client",
    "nndesk-ui",
    "nndesk-host",
    "nndesk-desktop",
    "nndesk-update-helper",
    "xtask",
];

pub(crate) const ALLOWED_WORKSPACE_PACKAGES: &[&str] = REQUIRED_WORKSPACE_PACKAGES;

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

const TESTKIT_ALLOWED_DEPENDENCIES: &[&str] = &[
    "nndesk-proto",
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
    "nndesk-net",
    "nndesk-media",
    "nndesk-platform",
    "nndesk-agent",
    "nndesk-client",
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

/// 强制校验最终 13 包能力分层单向依赖矩阵。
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
        "nndesk-core" => &[
            "nndesk-net",
            "nndesk-media",
            "nndesk-platform",
            "nndesk-agent",
            "nndesk-client",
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
        "nndesk-net" => &[
            "nndesk-media",
            "nndesk-platform",
            "nndesk-agent",
            "nndesk-client",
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
            "nndesk-net",
            "nndesk-platform",
            "nndesk-agent",
            "nndesk-client",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
            "iroh",
            "iroh-mdns-address-lookup",
            "keyring",
            "portable-pty",
            "rusqlite",
        ],
        "nndesk-platform" => &[
            "nndesk-net",
            "nndesk-media",
            "nndesk-agent",
            "nndesk-client",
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
        "nndesk-agent" => &[
            "nndesk-client",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
        ],
        "nndesk-client" => &["nndesk-agent", "nndesk-ui", "nndesk-host", "nndesk-desktop"],
        "nndesk-ui" => UI_FORBIDDEN_DEPENDENCIES,
        "nndesk-host" => &["nndesk-ui", "nndesk-desktop", "nndesk-update-helper"],
        "nndesk-desktop" => &["nndesk-host", "nndesk-update-helper"],
        "nndesk-update-helper" => &[
            "nndesk-net",
            "nndesk-media",
            "nndesk-agent",
            "nndesk-client",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
        ],
        "xtask" => &[
            "nndesk-proto",
            "nndesk-core",
            "nndesk-net",
            "nndesk-media",
            "nndesk-platform",
            "nndesk-agent",
            "nndesk-client",
            "nndesk-ui",
            "nndesk-host",
            "nndesk-desktop",
            "nndesk-update-helper",
        ],
        _ => &[],
    };

    let forbids_gpui = matches!(
        name,
        "nndesk-core"
            | "nndesk-net"
            | "nndesk-media"
            | "nndesk-platform"
            | "nndesk-agent"
            | "nndesk-client"
            | "nndesk-host"
            | "nndesk-update-helper"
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

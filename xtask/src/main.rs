//! NNDesk 统一质量门禁入口：`cargo xtask architecture|fmt|check|clippy|test|bench|loc-budget|ci`。
//!
//! @author kongweiguang

mod architecture;
mod architecture_rules;
mod command;
mod metrics;
mod source_policy;

use std::{env, error::Error};

/// 将命令行参数分发至固定质量门禁任务，确保本地与 CI 执行同一套检查顺序。
fn main() {
    if let Err(error) = dispatch(env::args().skip(1).collect()) {
        eprintln!("xtask failed: {error}");
        std::process::exit(1);
    }
}

/// 解析并执行 `xtask` 子命令；所有子命令固定以工作区根目录作为执行基准。
fn dispatch(arguments: Vec<String>) -> Result<(), Box<dyn Error>> {
    let root = command::workspace_root()?;
    let Some(task) = arguments.first().map(String::as_str) else {
        return Err(
            "expected a task: architecture, fmt, check, clippy, test, bench, loc-budget, ci".into(),
        );
    };

    match task {
        "architecture" => architecture::check(&root),
        "bench" => metrics::bench(&root),
        "loc-budget" => {
            let strict = match arguments.get(1).map(String::as_str) {
                None => false,
                Some("--strict") => true,
                Some(other) => return Err(format!("unknown loc-budget option: {other}").into()),
            };
            metrics::loc_budget(&root, strict)
        }
        "fmt" => {
            let write = match arguments.get(1).map(String::as_str) {
                None => false,
                Some("--write") => true,
                Some(other) => return Err(format!("unknown fmt option: {other}").into()),
            };
            command::rustfmt_workspace(&root, write)
        }
        "check" => command::cargo(
            &root,
            &["--locked", "check", "--workspace", "--all-targets"],
        ),
        "clippy" => command::cargo(
            &root,
            &[
                "--locked",
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ),
        "test" => command::cargo(&root, &["--locked", "test", "--workspace"]),
        "ci" | "verify" => {
            architecture::check(&root)?;
            command::rustfmt_workspace(&root, false)?;
            command::cargo(
                &root,
                &[
                    "--locked",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            )?;
            command::cargo(&root, &["--locked", "test", "--workspace"])
        }
        other => Err(format!("unknown xtask command: {other}").into()),
    }
}

//! 工作区代码规模预算（`loc-budget`）与稳态性能/零分配基准入口（`bench`）。
//!
//! @author kongweiguang

use std::{env, error::Error, fs, path::Path, process::Command};

use serde_json::Value;

/// `code/nndesk` 重构后目标总手写 Rust 代码量预算。
pub const WORKSPACE_LOC_BUDGET: usize = 280_000;
/// 集成测试二进制链接目标上限（由 460 收敛至 <= 10）。
pub const TEST_BINARY_BUDGET: usize = 10;

/// 统计各 workspace crate 的 `src/`、`tests/` 代码行数与集成测试可执行文件数量。
pub fn loc_budget(root: &Path, strict: bool) -> Result<(), Box<dyn Error>> {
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
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("cargo metadata missing packages array")?;

    let mut total_src = 0usize;
    let mut total_tests = 0usize;
    let mut total_bins = 0usize;

    println!(
        "{:<24} {:>9} {:>9} {:>10} {:>8}",
        "crate", "src_loc", "test_loc", "total_loc", "it_bins"
    );
    println!("{}", "-".repeat(66));

    for pkg in packages {
        let Some(name) = pkg.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(manifest) = pkg.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let Some(pkg_dir) = Path::new(manifest).parent() else {
            continue;
        };
        let src_loc = count_dir_lines(&pkg_dir.join("src"))?;
        let test_loc = count_dir_lines(&pkg_dir.join("tests"))?;
        let it_bins = count_integration_binaries(&pkg_dir.join("tests"))?;
        total_src += src_loc;
        total_tests += test_loc;
        total_bins += it_bins;
        println!(
            "{:<24} {:>9} {:>9} {:>10} {:>8}",
            name,
            src_loc,
            test_loc,
            src_loc + test_loc,
            it_bins
        );
    }

    let grand_total = total_src + total_tests;
    println!("{}", "-".repeat(66));
    println!(
        "{:<24} {:>9} {:>9} {:>10} {:>8}",
        "TOTAL", total_src, total_tests, grand_total, total_bins
    );
    println!(
        "budget: loc={grand_total}/{WORKSPACE_LOC_BUDGET}, it_bins={total_bins}/{TEST_BINARY_BUDGET}"
    );

    if strict {
        let mut errors = Vec::new();
        if grand_total > WORKSPACE_LOC_BUDGET {
            errors.push(format!(
                "workspace LOC {grand_total} exceeds budget {WORKSPACE_LOC_BUDGET}"
            ));
        }
        if total_bins > TEST_BINARY_BUDGET {
            errors.push(format!(
                "integration test binaries {total_bins} exceed budget {TEST_BINARY_BUDGET}"
            ));
        }
        if !errors.is_empty() {
            return Err(errors.join("\n").into());
        }
    }
    Ok(())
}

/// 在 release 模式下运行核心协议与 `nndesk-testkit` 零分配/仿真基准验证。
pub fn bench(root: &Path) -> Result<(), Box<dyn Error>> {
    let temp_cfg = env::var_os("NNDESK_CONFIG_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("nndesk-xtask-bench"));
    fs::create_dir_all(&temp_cfg)?;
    let status = Command::new("cargo")
        .current_dir(root)
        .env("NNDESK_CONFIG_ROOT", &temp_cfg)
        .args([
            "--locked",
            "test",
            "-p",
            "nndesk-proto",
            "-p",
            "nndesk-testkit",
            "--release",
            "--",
            "--nocapture",
        ])
        .status()?;
    if !status.success() {
        return Err(format!("bench suite exited with status {status}").into());
    }
    Ok(())
}

fn count_dir_lines(dir: &Path) -> Result<usize, Box<dyn Error>> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut lines = 0usize;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            lines += count_dir_lines(&path)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            let text = fs::read_to_string(&path)?;
            lines += text.lines().count();
        }
    }
    Ok(lines)
}

fn count_integration_binaries(tests_dir: &Path) -> Result<usize, Box<dyn Error>> {
    if !tests_dir.is_dir() {
        return Ok(0);
    }
    let mut count = 0usize;
    for entry in fs::read_dir(tests_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            count += 1;
        }
    }
    Ok(count)
}

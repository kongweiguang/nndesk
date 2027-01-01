//! 子进程执行封装：使用参数数组调用 `cargo` / `rustfmt`，避免 shell 转义与路径空格歧义。
//!
//! Windows 下 `cargo fmt --all` 会一次性向 `rustfmt` 传递 1,200+ 文件路径并触发 32KB 命令行上限
//! （`os error 206`）；此处改为经 `cargo metadata` 枚举工作区成员并按固定批次调用 `rustfmt --edition 2024`。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

use serde_json::Value;

const RUSTFMT_BATCH_SIZE: usize = 64;

/// 根据 `xtask` 自身 manifest 位置定位工作区根目录，不依赖调用者的当前工作目录。
pub fn workspace_root() -> Result<PathBuf, Box<dyn Error>> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask is not located under workspace root".into())
}

/// 在工作区根目录执行 `cargo` 子命令并严格校验退出状态码。
pub fn cargo(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("cargo")
        .current_dir(root)
        .args(arguments)
        .status()?;
    require_success("cargo", status)
}

/// 按 `RUSTFMT_BATCH_SIZE` 分批执行 `rustfmt --edition 2024`，彻底规避 Windows `os error 206`。
pub fn rustfmt_workspace(root: &Path, write: bool) -> Result<(), Box<dyn Error>> {
    let files = collect_workspace_rust_files(root)?;
    if files.is_empty() {
        return Err("no workspace .rs files discovered via cargo metadata".into());
    }
    for chunk in files.chunks(RUSTFMT_BATCH_SIZE) {
        let mut command = Command::new("rustfmt");
        command.current_dir(root).args(["--edition", "2024"]);
        if !write {
            command.arg("--check");
        }
        command.args(chunk);
        let status = command.status()?;
        require_success("rustfmt", status)?;
    }
    Ok(())
}

/// 通过 `cargo metadata --locked --format-version 1 --no-deps` 枚举成员并确定性收集全部 `.rs` 源文件。
fn collect_workspace_rust_files(root: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let output = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--locked", "--format-version", "1", "--no-deps"])
        .output()?;
    require_success("cargo metadata", output.status)?;

    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("cargo metadata missing packages array")?;

    let mut files = BTreeSet::new();
    for package in packages {
        let Some(manifest_str) = package.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let Some(pkg_dir) = Path::new(manifest_str).parent() else {
            continue;
        };
        for subdir in ["src", "tests", "benches", "examples"] {
            let dir = pkg_dir.join(subdir);
            if dir.is_dir() {
                collect_rs_recursive(&dir, &mut files)?;
            }
        }
        let build_rs = pkg_dir.join("build.rs");
        if build_rs.is_file() {
            files.insert(build_rs);
        }
    }
    Ok(files.into_iter().collect())
}

/// 递归收集目录下的 `.rs` 文件，显式跳过 `target/`、`vendor/` 与 `.worktrees/`。
fn collect_rs_recursive(dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            let name = entry.file_name();
            if matches!(name.to_str(), Some("target" | "vendor" | ".worktrees")) {
                continue;
            }
            collect_rs_recursive(&path, out)?;
        } else if file_type.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            out.insert(path);
        }
    }
    Ok(())
}

/// 将非零进程退出码转为可读错误，避免静默吞掉门禁失败。
fn require_success(program: &str, status: ExitStatus) -> Result<(), Box<dyn Error>> {
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with status {status}").into())
    }
}

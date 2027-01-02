//! Steam 音频与随包 MttVDD 驱动 `.inf` 发现及 `pnputil` / INF 纯文本解析校验工具。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

/// 纯函数：在指定 `CommonProgramFiles` 根目录下探测可一键启用的 Steam 官方 WHQL 虚拟音频驱动 `.inf` 文件。
///
/// 路径约定（对齐 `ref/Sunshine/src/platform/windows/audio.cpp`）：
/// - `<base>\Steam\drivers\Windows10\x64\SteamStreamingMicrophone.inf`（**必需**）
/// - `<base>\Steam\drivers\Windows10\x64\SteamStreamingSpeakers.inf`（同目录存在时一并附带）
///
/// 铁律约束：必须存在 `SteamStreamingMicrophone.inf` 才视为可一键启用成对虚拟麦克风；
/// 若目录中仅有单边 `SteamStreamingSpeakers.inf` 则返回空列表，根治点启用后永远无法配对虚拟麦的按钮死循环。
pub fn find_steam_audio_driver_infs_in(common_program_files_root: &Path) -> Vec<PathBuf> {
    let driver_dir = common_program_files_root
        .join("Steam")
        .join("drivers")
        .join("Windows10")
        .join("x64");
    let mic_inf = driver_dir.join("SteamStreamingMicrophone.inf");
    if !mic_inf.is_file() {
        return Vec::new();
    }
    let mut infs = Vec::with_capacity(2);
    let speakers_inf = driver_dir.join("SteamStreamingSpeakers.inf");
    if speakers_inf.is_file() {
        infs.push(speakers_inf);
    }
    infs.push(mic_inf);
    infs
}

/// 纯函数：按顺序去重检查多个 `CommonProgramFiles` 候选根目录，返回首个包含完整 `SteamStreamingMicrophone.inf` 的驱动 `.inf` 列表。
///
/// 设计原因：兼容 64 位 Windows（`CommonProgramFiles(x86)` 与 `CommonProgramFiles`）及自定义安装环境，
/// 同时按规范化路径去重并保证不会把目录 A 的单边 Speakers 与目录 B 的 Microphone 混拼。
pub fn find_steam_audio_driver_infs_in_roots<P: AsRef<Path>>(roots: &[P]) -> Vec<PathBuf> {
    let mut seen_keys = Vec::with_capacity(roots.len());
    for root in roots {
        let root_path = root.as_ref();
        let norm_key = root_path
            .to_string_lossy()
            .trim()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        if norm_key.is_empty() || seen_keys.contains(&norm_key) {
            continue;
        }
        seen_keys.push(norm_key);
        let found = find_steam_audio_driver_infs_in(root_path);
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

/// 只读探测本机 `CommonProgramFiles(x86)` 与 `CommonProgramFiles` 下可用的 Steam WHQL 虚拟音频 `.inf` 列表。
///
/// 铁律约束：依次去重检查 `CommonProgramFiles(x86)` 与 `CommonProgramFiles` 下的 `Steam\drivers\Windows10\x64`，
/// 且要求必须存在 `SteamStreamingMicrophone.inf`。非 Windows 平台直接返回空列表。
pub fn find_steam_audio_driver_infs() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let x86_base = std::env::var_os("CommonProgramFiles(x86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)\Common Files"));
        let native_base = std::env::var_os("CommonProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Common Files"));
        find_steam_audio_driver_infs_in_roots(&[x86_base, native_base])
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 纯函数：列出指定目录中所有常规 `.inf` 驱动安装文件（大小写不敏感、排序稳定，拒绝符号链接）。
pub fn find_inf_files_in_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut infs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let Ok(meta) = fs::symlink_metadata(path) else {
                return false;
            };
            !meta.file_type().is_symlink()
                && meta.file_type().is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("inf"))
        })
        .collect();
    infs.sort();
    infs
}

/// 纯函数：判断安装完成后是否应把刚注册的 `Root\MttVDD` 停用为空闲态。
///
/// 仅在宿主机存在其它活跃物理或非 MttVDD 显示输出时返回 `true`；无头机器保留 MttVDD 启用态
/// 以防黑屏。绝不根据友好名称判定，只依赖严格硬件 ID 与虚拟驱动分类。
pub fn should_disable_idle_mtt_for_setup(
    adapters: &[crate::platform::virtual_display::DisplayAdapterInfo],
) -> bool {
    adapters.iter().any(|adapter| {
        adapter.active
            && !adapter.mirroring_driver
            && adapter.detected_virtual_driver.is_none()
            && !crate::platform::virtual_display::is_mtt_vdd_adapter_device_id(&adapter.device_id)
    })
}

/// 纯函数：在给定可执行文件目录 `exe_dir` 下查找随包虚拟屏驱动目录 `{exe_dir}/drivers/vdd`（仅当内含 `.inf` 时返回 `Some`）。
pub fn find_bundled_vdd_dir_near(exe_dir: &Path) -> Option<PathBuf> {
    let candidate = exe_dir.join("drivers").join("vdd");
    if candidate.is_dir() && !find_inf_files_in_dir(&candidate).is_empty() {
        Some(candidate)
    } else {
        None
    }
}

/// 探测当前进程可执行文件同目录下的随包虚拟屏驱动目录 `{exe_dir}\drivers\vdd`。
pub fn find_bundled_vdd_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    find_bundled_vdd_dir_near(dir)
}

/// 纯函数：从当前可执行文件路径推导同目录 `nndesk-host.exe` 完整路径（仅当目标为真实常规文件时返回 `Some`）。
pub fn resolve_host_exe_path_from(current_exe: &Path) -> Option<PathBuf> {
    let parent = current_exe.parent()?;
    let candidate = parent.join("nndesk-host.exe");
    candidate.is_file().then_some(candidate)
}

/// 纯函数：校验驱动源 `.inf` 文件名是否合法（非空、以 `.inf` 结尾、无路径分隔符或空白字符），
/// 防止空串或短串在卸载查询时误命中系统无关 `oem0.inf`。
pub fn is_valid_inf_filename(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name || trimmed.contains("..") {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | ':'))
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".inf") else {
        return false;
    };
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// 纯函数：从 `pnputil /enum-drivers` 输出（兼容中英文 Windows）按**精确文件名 token** 匹配对应的 `oem<N>.inf`。
///
/// 安全约束：先校验 `source_inf_name` 为合法 `.inf` 文件名，再按词元边界精确比对，严禁宽泛子串 `contains`，
/// 防止被篡改或残缺标记误命中其他系统驱动并被强制卸载。
pub fn find_oem_inf_in_pnputil_enum(enum_output: &str, source_inf_name: &str) -> Option<String> {
    if !is_valid_inf_filename(source_inf_name) {
        return None;
    }
    let target = source_inf_name.trim();
    let mut current_oem: Option<String> = None;
    for line in enum_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            current_oem = None;
            continue;
        }
        if let Some(oem) = parse_published_oem_inf(trimmed) {
            current_oem = Some(oem);
            continue;
        }
        if let Some(ref oem) = current_oem {
            let exact_matched = trimmed
                .split(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ':' | '：' | ';' | ',' | '"' | '\'' | '(' | ')' | '[' | ']'
                        )
                })
                .any(|token| token.eq_ignore_ascii_case(target));
            if exact_matched {
                return Some(oem.clone());
            }
        }
    }
    None
}

/// 纯函数：校验 `oem<N>.inf` 发布驱动名称格式，防止被篡改的标记文件向 `pnputil` 注入非法参数。
pub fn is_valid_oem_inf_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("oem") else {
        return false;
    };
    let Some(digits) = rest.strip_suffix(".inf") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// 纯函数：从驱动 `.inf` 文本 `[Version]` 节中解析安全单文件名 `CatalogFile=<name>.cat`。
///
/// 安全约束：剥离 `;` 行注释，拒绝路径分隔符、`..` 与非 `.cat` 后缀，防止畸形 INF 导致目录穿越。
pub fn parse_inf_catalog_filename(inf_text: &str) -> Option<String> {
    for raw_line in inf_text.lines() {
        let line = raw_line.split(';').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("CatalogFile") {
            continue;
        }
        let candidate = value.trim().trim_matches('"');
        if candidate.is_empty()
            || candidate.contains("..")
            || candidate
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | ':'))
        {
            return None;
        }
        if candidate
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && ext.eq_ignore_ascii_case("cat"))
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// 纯函数：从驱动 `.inf` 文本中解析 Root 枚举硬件 ID（如 `Root\MttVDD`）。
///
/// 设计原因：`MttVDD 26.12.3` 的 `[Standard.NTamd64]` 定义 `%DeviceName%=MyDevice_Install, Root\MttVDD`，
/// 必须先创建对应 `Root\...` PnP 设备节点再绑定 INF，仅 `pnputil /add-driver /install` 无法在全新主机创建该设备。
pub fn parse_inf_root_hardware_id(inf_text: &str) -> Option<String> {
    for raw_line in inf_text.lines() {
        let line = raw_line.split(';').next().unwrap_or("").trim();
        let Some((_, rhs)) = line.split_once('=') else {
            continue;
        };
        for field in rhs.split(',').skip(1) {
            let token = field.trim().trim_matches('"');
            if token.len() > 5
                && token[..5].eq_ignore_ascii_case("root\\")
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'\\' | b'_' | b'-'))
            {
                return Some(token.to_owned());
            }
        }
    }
    None
}

/// 纯函数：从 `pnputil /add-driver` 输出（兼容中英文 Windows 本地化文本）中提取发布的 `oem<N>.inf` 名称。
pub fn parse_published_oem_inf(pnputil_output: &str) -> Option<String> {
    for token in pnputil_output.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ':' | '：' | ';' | ',' | '"' | '\'' | '(' | ')' | '[' | ']'
            )
    }) {
        let cleaned = token.trim();
        if is_valid_oem_inf_name(cleaned) {
            return Some(cleaned.to_ascii_lowercase());
        }
    }
    None
}

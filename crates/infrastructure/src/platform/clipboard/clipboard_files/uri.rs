//! 剪贴板文件列表 `blake3` 规范摘要与 RFC 8089 `file://` / `text/uri-list` 编解码。
//!
//! 拆分自 `clipboard_files/mod.rs`，隔离纯路径归一化与 URI 序列化逻辑。
//!
//! @author kongweiguang

use std::{collections::HashSet, path::PathBuf};

use crate::error::InfraError;

const FILES_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:files:v1:";
pub const MAX_CLIPBOARD_FILES_COUNT: usize = 4096;

/// 规范化 `arboard` 在 Linux 上从 `text/uri-list` 解析出的文件路径列表。
///
/// 设计原因与跨平台约束：
/// - `arboard 3.7.0` 的 `paths_from_uri_list` 仅剥离 `file://` 前缀，未处理 RFC 8089 的
///   `file://localhost/...`，导致返回相对形状的 `localhost/home/...`；此处剥离 `localhost/` 还原为 `/...`；
/// - 过滤空项、远端主机 URI（如 `remotehost/share/...`）、非绝对路径、根目录 `/` 及含 NUL 的异常项，
///   按首次出现顺序去重并截断至 `MAX_CLIPBOARD_FILES_COUNT`；
/// - 显式按 Unix `'/'` 前缀判定绝对性而非宿主 `Path::is_absolute()`，确保 Windows CI 单测与 Linux 运行期语义一致。
pub fn normalize_linux_clipboard_file_paths(raw: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in raw {
        if out.len() >= MAX_CLIPBOARD_FILES_COUNT {
            break;
        }
        let Some(text) = path.to_str() else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let normalized = if text.starts_with('/') {
            text.to_owned()
        } else if let Some((host, rest)) = text.split_once('/') {
            if host.eq_ignore_ascii_case("localhost") && !rest.is_empty() {
                format!("/{rest}")
            } else {
                continue;
            }
        } else {
            continue;
        };
        if normalized == "/" || normalized.contains('\0') {
            continue;
        }
        if seen.insert(normalized.clone()) {
            out.push(PathBuf::from(normalized));
        }
    }
    out
}

/// 计算文件列表的规范 `blake3` 摘要（统一正斜杠路径分隔符后参与哈希，防止跨平台斜杠差异破坏防回环）。
pub fn canonical_file_list_digest(paths: &[PathBuf]) -> Result<blake3::Hash, InfraError> {
    if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES_COUNT {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板文件列表数量非法（{} 项，允许 1..={MAX_CLIPBOARD_FILES_COUNT}）",
                paths.len()
            ),
        });
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(FILES_DIGEST_DOMAIN);
    hasher.update(&(paths.len() as u32).to_le_bytes());
    for p in paths {
        let normalized = p.to_string_lossy().replace('\\', "/");
        hasher.update(&(normalized.len() as u32).to_le_bytes());
        hasher.update(normalized.as_bytes());
    }
    Ok(hasher.finalize())
}

/// 将本地文件路径列表编码为符合 RFC 8089 / `text/uri-list` 规范的 `file://` 行列表文本。
pub fn encode_file_uri_list(paths: &[PathBuf]) -> Result<String, InfraError> {
    if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES_COUNT {
        return Err(InfraError::Clipboard {
            reason: "待编码剪贴板文件列表为空或超出数量上限".to_owned(),
        });
    }
    let mut out = String::new();
    for path in paths {
        let raw = path.to_string_lossy().replace('\\', "/");
        if raw.trim().is_empty() {
            continue;
        }
        out.push_str("file://");
        if !raw.starts_with('/') {
            out.push('/');
        }
        for byte in raw.as_bytes() {
            match *byte {
                b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'~'
                | b'/'
                | b':' => out.push(*byte as char),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// 将 `text/uri-list` 文本解析还原为本地 `PathBuf` 列表（忽略 `#` 注释行与空行）。
pub fn decode_file_uri_list(uri_list: &str) -> Result<Vec<PathBuf>, InfraError> {
    let mut result = Vec::new();
    for line in uri_list.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("file://") else {
            continue;
        };
        let decoded = percent_decode_utf8(rest)?;
        // Windows 盘符 URI 形如 `/C:/Users/...`，剥离前导 `/` 还原为 `C:/Users/...`。
        let normalized = if decoded.len() >= 3
            && decoded.as_bytes()[0] == b'/'
            && decoded.as_bytes()[1].is_ascii_alphabetic()
            && decoded.as_bytes()[2] == b':'
        {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
        result.push(PathBuf::from(normalized));
        if result.len() > MAX_CLIPBOARD_FILES_COUNT {
            return Err(InfraError::Clipboard {
                reason: "剪贴板文件列表超出最大条目限制".to_owned(),
            });
        }
    }
    Ok(result)
}

/// 解码 `file://` URI 中的百分号编码字节并验证为合法 UTF-8 字符串。
fn percent_decode_utf8(input: &str) -> Result<String, InfraError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|err| InfraError::Clipboard {
        reason: format!("剪贴板文件 URI 含非法 UTF-8 序列：{err}"),
    })
}

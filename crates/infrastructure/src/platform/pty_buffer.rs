//! 持久化 PTY 终端字节流无损拼接缓冲：`Utf8ChunkAccumulator`、`1 MiB` 环形回放缓冲与跨平台 Shell 探测。
//!
//! 设计原因与约束：
//! - 伪终端底层管道 `read()` 随时可能在 3 字节中文或 4 字节 Emoji 中间截断，`Utf8ChunkAccumulator`
//!   暂存末尾 1~3 个合法 UTF-8 前缀字节直至下一块到达，根除跨块 `U+FFFD` 乱码；
//! - `PtyReplayRingBuffer` 限制单会话最多保留 `1 MiB` 历史输出，并在滑窗淘汰旧字节时自动对齐下一个 UTF-8 字符起点；
//! - Windows 自动按 `pwsh.exe -> powershell.exe -> cmd.exe` 探测并注入 `chcp 65001` 与 UTF-8 控制台编码防中文乱码。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    env,
    path::{Path, PathBuf},
    time::Duration,
};

/// 单个持久化 PTY 会话环形历史回放缓冲容量上限（`1 MiB` = 1,048,576 字节）。
pub const PTY_REPLAY_RING_CAPACITY_BYTES: usize = 1024 * 1024;

/// 重连附着时强制 `vim` / `htop` / `claude` 全屏重绘的两阶段 `resize(rows-1) -> resize(rows)` 间隔（30ms）。
pub const PTY_REATTACH_REDRAW_DELAY: Duration = Duration::from_millis(30);

/// 防多字节 UTF-8 字符被 PTY `read()` 跨块截断的流式拼接器。
#[derive(Clone, Debug, Default)]
pub struct Utf8ChunkAccumulator {
    tail: [u8; 4],
    tail_len: usize,
}

impl Utf8ChunkAccumulator {
    /// 构造空的 UTF-8 跨块拼接器。
    pub const fn new() -> Self {
        Self {
            tail: [0u8; 4],
            tail_len: 0,
        }
    }

    /// 返回当前暂存待补齐的末尾不完整 UTF-8 字节数（`0..=3`）。
    pub const fn pending_len(&self) -> usize {
        self.tail_len
    }

    /// 喂入新读取的原始字节块，输出完整合法的 UTF-8 字节流，并将末尾未收齐的 1~3 字节留待下一块拼接。
    pub fn push_chunk(&mut self, incoming: &[u8]) -> Vec<u8> {
        if incoming.is_empty() {
            return Vec::new();
        }
        let mut combined = Vec::with_capacity(self.tail_len + incoming.len());
        if self.tail_len > 0 {
            combined.extend_from_slice(&self.tail[..self.tail_len]);
            self.tail_len = 0;
        }
        combined.extend_from_slice(incoming);

        let mut out = Vec::with_capacity(combined.len());
        let mut rest: &[u8] = &combined;
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.extend_from_slice(valid.as_bytes());
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        out.extend_from_slice(&rest[..valid_len]);
                    }
                    let after_valid = &rest[valid_len..];
                    match err.error_len() {
                        None => {
                            // `None` 代表末尾 1~3 字节是合法多字节字符的前半截，留到下一次 read 拼接。
                            let n = after_valid.len().min(3);
                            self.tail[..n].copy_from_slice(&after_valid[..n]);
                            self.tail_len = n;
                            break;
                        }
                        Some(invalid_len) => {
                            // 真正的非法字节：以标准替换符兜底并跳过损坏字节，绝不卡死后续流。
                            out.extend_from_slice("\u{FFFD}".as_bytes());
                            rest = &after_valid[invalid_len..];
                        }
                    }
                }
            }
        }
        out
    }

    /// 在子进程 EOF 退出时刷出残留的不完整尾字节（若有则转为替换符）。
    pub fn flush_eof(&mut self) -> Vec<u8> {
        if self.tail_len == 0 {
            return Vec::new();
        }
        self.tail_len = 0;
        "\u{FFFD}".as_bytes().to_vec()
    }
}

/// 固定容量（默认 `1 MiB`）、保证 UTF-8 字符起点对齐的终端历史回放环形缓冲区。
#[derive(Clone, Debug)]
pub struct PtyReplayRingBuffer {
    capacity: usize,
    buf: VecDeque<u8>,
}

impl Default for PtyReplayRingBuffer {
    fn default() -> Self {
        Self::new(PTY_REPLAY_RING_CAPACITY_BYTES)
    }
}

impl PtyReplayRingBuffer {
    /// 以指定字节上限构造环形历史回放缓冲。
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(64);
        Self {
            capacity: cap,
            buf: VecDeque::with_capacity(cap.min(64 * 1024)),
        }
    }

    /// 返回当前已缓存的历史字节数。
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// 判断历史回放缓冲是否为空。
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// 追加一段完整 UTF-8 终端输出；若超出容量则从头部淘汰旧字节并对齐至下一个合法 UTF-8 起始字节。
    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.capacity {
            self.buf.clear();
            let tail = &data[data.len() - self.capacity..];
            let aligned = trim_leading_utf8_continuations(tail);
            self.buf.extend(aligned.iter().copied());
            return;
        }

        let total = self.buf.len() + data.len();
        if total > self.capacity {
            let to_drop = total - self.capacity;
            for _ in 0..to_drop {
                let _ = self.buf.pop_front();
            }
            // 继续剥离最多 3 个 UTF-8 续字节（`10xxxxxx`），防止回放首字符残缺。
            let mut guard_steps = 0usize;
            while guard_steps < 3
                && self
                    .buf
                    .front()
                    .is_some_and(|&b| is_utf8_continuation_byte(b))
            {
                let _ = self.buf.pop_front();
                guard_steps += 1;
            }
        }
        self.buf.extend(data.iter().copied());
    }

    /// 导出当前环形缓冲的连续字节快照（供 `attach_session` 及 `Stdout { is_replay: true }` 发送）。
    pub fn snapshot(&self) -> Vec<u8> {
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }
}

const fn is_utf8_continuation_byte(byte: u8) -> bool {
    (byte & 0b1100_0000) == 0b1000_0000
}

fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut idx = 0usize;
    while idx < bytes.len() && idx < 3 && is_utf8_continuation_byte(bytes[idx]) {
        idx += 1;
    }
    &bytes[idx..]
}

/// 解析后的跨平台 Shell 启动规格（可执行文件路径、UTF-8/登录启动参数与界面显示标签）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedShellSpec {
    pub program: String,
    pub args: Vec<String>,
    pub display_name: String,
}

/// 探测并构造宿主机默认或指定 Shell 的启动规格：
/// - Windows：优先 `pwsh.exe -> powershell.exe -> cmd.exe`，自动注入 `chcp 65001` 与 UTF-8 编码防中文乱码；
/// - macOS / Linux：优先 `$SHELL -> /bin/zsh -> /bin/bash -> /bin/sh` 登录 Shell（`-l`）。
pub fn resolve_shell_spec(preferred: Option<&str>) -> ResolvedShellSpec {
    if let Some(explicit) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        return decorate_shell_program(explicit);
    }

    #[cfg(windows)]
    {
        for candidate in ["pwsh.exe", "powershell.exe", "cmd.exe"] {
            if let Some(found) = find_executable_in_path_or_standard(candidate) {
                return decorate_shell_program(&found.to_string_lossy());
            }
        }
        decorate_shell_program("cmd.exe")
    }

    #[cfg(not(windows))]
    {
        if let Ok(env_shell) = env::var("SHELL")
            && !env_shell.trim().is_empty()
            && Path::new(env_shell.trim()).exists()
        {
            return decorate_shell_program(env_shell.trim());
        }
        for candidate in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
            if Path::new(candidate).exists() {
                return decorate_shell_program(candidate);
            }
        }
        decorate_shell_program("/bin/sh")
    }
}

/// 根据给定的 Shell 程序名附加平台专属 UTF-8 编码初始化或登录 Shell 参数。
pub fn decorate_shell_program(program: &str) -> ResolvedShellSpec {
    let stem = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();

    if stem == "pwsh" || stem == "pwsh.exe" || stem == "powershell" || stem == "powershell.exe" {
        let utf8_init = "chcp 65001 >$null; [Console]::InputEncoding=[Console]::OutputEncoding=$OutputEncoding=[System.Text.UTF8Encoding]::new($false)";
        return ResolvedShellSpec {
            program: program.to_owned(),
            args: vec![
                "-NoLogo".to_owned(),
                "-NoExit".to_owned(),
                "-Command".to_owned(),
                utf8_init.to_owned(),
            ],
            display_name: if stem.starts_with("pwsh") {
                "PowerShell 7".to_owned()
            } else {
                "Windows PowerShell".to_owned()
            },
        };
    }

    if stem == "cmd" || stem == "cmd.exe" {
        return ResolvedShellSpec {
            program: program.to_owned(),
            args: vec!["/K".to_owned(), "chcp 65001 >nul".to_owned()],
            display_name: "Command Prompt".to_owned(),
        };
    }

    ResolvedShellSpec {
        program: program.to_owned(),
        args: vec!["-l".to_owned()],
        display_name: stem,
    }
}

#[cfg(windows)]
fn find_executable_in_path_or_standard(exe_name: &str) -> Option<PathBuf> {
    if exe_name.eq_ignore_ascii_case("pwsh.exe") {
        for standard in [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\Program Files\PowerShell\7-preview\pwsh.exe",
        ] {
            let p = PathBuf::from(standard);
            if is_real_unpackaged_binary(&p) {
                return Some(p);
            }
        }
    }
    if let Some(path_os) = env::var_os("PATH") {
        for dir in env::split_paths(&path_os) {
            // 跳过 WindowsApps 下的 0 字节 MSIX AppExecLink 重解析桩：
            // 该类桩在 Session 0 派生的用户令牌 `--terminal-helper` 下会触发 ERROR_CANT_ACCESS_FILE (1920) 且冷激活极慢。
            let dir_lower = dir.to_string_lossy().to_ascii_lowercase();
            if dir_lower.contains(r"\microsoft\windowsapps") {
                continue;
            }
            let full = dir.join(exe_name);
            if is_real_unpackaged_binary(&full) {
                return Some(full);
            }
        }
    }
    if exe_name.eq_ignore_ascii_case("powershell.exe") {
        let sys_ps = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        if is_real_unpackaged_binary(&sys_ps) {
            return Some(sys_ps);
        }
    }
    if exe_name.eq_ignore_ascii_case("cmd.exe") {
        let sys_cmd = PathBuf::from(r"C:\Windows\System32\cmd.exe");
        if is_real_unpackaged_binary(&sys_cmd) {
            return Some(sys_cmd);
        }
    }
    None
}

#[cfg(windows)]
fn is_real_unpackaged_binary(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

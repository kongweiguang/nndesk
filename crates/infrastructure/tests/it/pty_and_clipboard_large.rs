//! 持久化 PTY 会话池（5 会话上限、UTF-8 跨块防乱码、1MB 环形回放、30ms 两阶段重绘、4 步无死锁销毁）
//! 与剪贴板 >4MiB 大图压缩/无损分块及文件列表防回环集成测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, TerminalScreenGrid,
    ports::terminal::{PersistentTerminalPort, TerminalOutputChunk},
};
use nndesk_infrastructure::{
    ClipboardChunkAssembler, ConhostHandshakeFilter, MemoryClipboardBackend, PersistentPtyManager,
    PtyReplayRingBuffer, PtyTeardownPhase, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES, SystemClipboardPort,
    Utf8ChunkAccumulator, decode_file_uri_list, encode_file_uri_list, encode_rgba_to_png,
    encode_rgba_to_png_fitting_budget, split_clipboard_image_chunks,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 验证 `Utf8ChunkAccumulator`、`ConhostHandshakeFilter` 与 `TerminalScreenGrid` 在 1/2/3 字节任意跨块切分下：
/// - 3 字节中文、4 字节 Emoji 与 ANSI 24-bit 彩色序列零 `U+FFFD` 乱码；
/// - 跨块切分的 `\x1b[?9001h` + `\x1b[6n` 准确触发一次 DSR 应答且绝不在 `\x1b[?9001h` 阶段提前误标 `is_conhost_ready`；
/// - `PtyReplayRingBuffer` 滑窗截断落入 ANSI CSI 中间时自动跳过悬空参数尾部，不泄露 `38;2;...m` 残字。
#[test]
fn utf8_accumulator_and_replay_ring_preserve_multibyte_boundaries() -> TestResult {
    let sample = "\x1b[38;2;0;200;120m远程终端持久化测试🚀你好世界——UTF8跨块零乱码验证🔥\x1b[0mEND";
    let raw = sample.as_bytes();

    for chunk_size in [1usize, 2, 3, 5, 7] {
        let mut acc = Utf8ChunkAccumulator::new();
        let mut rebuilt = Vec::new();
        let mut grid = TerminalScreenGrid::new(24, 80, 200);
        for slice in raw.chunks(chunk_size) {
            let valid = acc.push_chunk(slice);
            assert!(
                std::str::from_utf8(&valid).is_ok(),
                "chunk_size={chunk_size} 输出了非完整 UTF-8 片段"
            );
            grid.feed_bytes(&valid);
            rebuilt.extend_from_slice(&valid);
        }
        let eof_tail = acc.flush_eof();
        grid.feed_bytes(&eof_tail);
        rebuilt.extend_from_slice(&eof_tail);
        let text = std::str::from_utf8(&rebuilt)?;
        assert_eq!(text, sample);
        assert!(!text.contains('\u{FFFD}'));
        let row0: String = grid
            .visible_row(0)
            .unwrap_or(&[])
            .iter()
            .filter(|c| !c.flags.wide_spacer)
            .map(|c| c.ch)
            .collect();
        assert!(row0.contains("远程终端持久化测试"));
        assert!(row0.contains("你好世界"));
    }

    // 验证 ConPTY 初始控制序列（即便先输出 `\x1b[?25l` 清屏属性后再跨块切分 `\x1b[?9001h\x1b[6n`）准确触发 DSR 应答
    let mut filter = ConhostHandshakeFilter::new();
    let r0 = filter.filter_chunk(b"\x1b[?25l");
    assert_eq!(r0.clean_bytes, b"\x1b[?25l");
    assert!(!r0.need_dsr_reply && !r0.is_conhost_ready);
    let r1 = filter.filter_chunk(b"\x1b[?90");
    assert!(r1.clean_bytes.is_empty() && !r1.need_dsr_reply && !r1.is_conhost_ready);
    let r2 = filter.filter_chunk(b"01h\x1b[");
    assert!(r2.clean_bytes.is_empty() && !r2.need_dsr_reply && !r2.is_conhost_ready);
    let r3 = filter.filter_chunk(b"6n");
    assert!(r3.clean_bytes.is_empty() && r3.need_dsr_reply && r3.is_conhost_ready);
    let r4 = filter.filter_chunk("中文提示符>".as_bytes());
    assert_eq!(std::str::from_utf8(&r4.clean_bytes)?, "中文提示符>");
    assert!(!r4.need_dsr_reply && r4.is_conhost_ready);

    // 验证环形缓冲在中文字符或 ANSI CSI 序列中间淘汰时，快照既无 `\u{FFFD}` 也无裸 `38;2;...m` 残片
    let mut ring = PtyReplayRingBuffer::new(64);
    for _ in 0..10 {
        ring.push(sample.as_bytes());
    }
    assert!(ring.len() <= 64);
    let snap = ring.snapshot();
    let snap_str = std::str::from_utf8(&snap)?;
    assert!(!snap_str.contains('\u{FFFD}'));
    assert!(!snap_str.starts_with("38;2;"));
    assert!(!snap_str.starts_with("[38;2;"));
    assert!(snap_str.ends_with("END"));
    Ok(())
}

/// 验证真实 `portable-pty` 5 会话硬上限、中文 UTF-8 回显、`attach_session` 历史回放 + 30ms 两阶段重绘，
/// 以及严格按「置退出位 -> 关输入流 -> 杀子进程释放 PTY -> join 读取线程」的 4 步无死锁销毁顺序。
#[test]
fn persistent_pty_enforces_5_cap_replays_utf8_and_tears_down_in_exact_4_steps() -> TestResult {
    let observer = Arc::new(Mutex::new(Vec::new()));
    let mgr = PersistentPtyManager::with_config_and_observer(1024 * 1024, observer.clone());

    // 1. 打开第 1 个默认自动探测 Shell 会话（验证自动探测 + UTF-8 中文编码注入），
    //    再打开 4 个轻量会话凑满 5 个上限，验证第 6 个会话必须被拒绝（InvalidState）
    let light_shell = if cfg!(windows) {
        Some("cmd.exe".to_owned())
    } else {
        Some("/bin/sh".to_owned())
    };
    for idx in 1..=5 {
        let shell = if idx == 1 { None } else { light_shell.clone() };
        let info = mgr.open_session(format!("term-{idx}"), format!("终端 {idx}"), shell, 24, 80)?;
        assert_eq!(info.name, format!("终端 {idx}"));
        assert!(info.alive);
    }
    assert_eq!(mgr.list_sessions()?.len(), 5);
    let sixth = mgr.open_session("term-6".to_owned(), "超限终端".to_owned(), None, 24, 80);
    assert!(matches!(sixth, Err(AppError::InvalidState(_))));

    // 2. 向 term-1 写入带中文标记的 echo 命令，通过 Condvar 事件驱动等待 UTF-8 输出与重连 1MB 环形回放
    mgr.rename_session("term-1", "主开发终端".to_owned())?;
    mgr.write_stdin("term-1", "echo NNDESK_UTF8_你好终端\r\n".as_bytes())?;

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut collected = String::new();
    while Instant::now() < deadline {
        for chunk in mgr.wait_output("term-1", Duration::from_millis(200))? {
            if let TerminalOutputChunk::Stdout {
                is_replay, data, ..
            } = chunk
            {
                assert!(!is_replay);
                collected.push_str(&String::from_utf8_lossy(&data));
            }
        }
        if collected.contains("NNDESK_UTF8_你好终端") {
            break;
        }
    }
    assert!(
        collected.contains("NNDESK_UTF8_你好终端"),
        "PTY 应回显中文标记，实际收到：{collected}"
    );

    // 断线重连附着：返回包含此前输出的回放字节，并触发两阶段 30ms resize(29)->resize(30)
    let (attached_info, replay) = mgr.attach_session("term-1", 30, 100)?;
    assert_eq!(attached_info.name, "主开发终端");
    assert_eq!(attached_info.rows, 30);
    assert_eq!(attached_info.cols, 100);
    assert!(String::from_utf8_lossy(&replay).contains("NNDESK_UTF8_你好终端"));

    // 3. 验证子进程自然退出时采集真实非零退出码（exit 42 -> exit_code == 42，绝非硬编码 0）
    mgr.write_stdin("term-2", "exit 42\r\n".as_bytes())?;
    let exit_deadline = Instant::now() + Duration::from_secs(6);
    let mut observed_exit_code = None;
    while Instant::now() < exit_deadline && observed_exit_code.is_none() {
        for chunk in mgr.wait_output("term-2", Duration::from_millis(200))? {
            if let TerminalOutputChunk::Exited { exit_code, .. } = chunk {
                observed_exit_code = Some(exit_code);
            }
        }
    }
    assert_eq!(observed_exit_code, Some(42));

    // 4. 销毁 term-1，严格断言无死锁 4 步销毁顺序
    observer.lock().unwrap().clear();
    mgr.kill_session("term-1")?;
    let phases: Vec<PtyTeardownPhase> = observer
        .lock()
        .unwrap()
        .iter()
        .filter(|(sid, _)| sid == "term-1")
        .map(|(_, p)| *p)
        .collect();
    assert_eq!(
        phases,
        vec![
            PtyTeardownPhase::SetClosingFlag,
            PtyTeardownPhase::CloseStdinStream,
            PtyTeardownPhase::KillChildAndDropPty,
            PtyTeardownPhase::JoinReaderThread,
        ]
    );

    // 清理剩余 4 个会话
    mgr.kill_all_sessions()?;
    assert!(mgr.list_sessions()?.is_empty());
    Ok(())
}

/// 验证 >4MiB 高熵大图自适应压缩、无损乱序分块重组（含篡改拦截）以及文件列表剪贴板编解码与防回环。
#[test]
fn clipboard_large_image_compression_chunking_and_file_list_sync() -> TestResult {
    // 构造伪随机高熵 RGBA 图像，使其原始 PNG 超过 4 MiB（例如 1400x1000 伪随机纹理 ≈ 5.6 MiB）
    let width = 1400u32;
    let height = 1000u32;
    let mut noisy_rgba = vec![0u8; (width * height * 4) as usize];
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for chunk in noisy_rgba.as_chunks_mut::<4>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk[0] = (state & 0xFF) as u8;
        chunk[1] = ((state >> 8) & 0xFF) as u8;
        chunk[2] = ((state >> 16) & 0xFF) as u8;
        chunk[3] = 255;
    }

    let raw_large_png = encode_rgba_to_png(width, height, &noisy_rgba)?;
    assert!(
        raw_large_png.len() > 4 * 1024 * 1024,
        "高熵原图 PNG 应大于 4 MiB，实际 {} 字节",
        raw_large_png.len()
    );

    // 1. 单帧安全预算压缩：确保压缩后严格 <= SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES (< 4 MiB)
    let fitted = encode_rgba_to_png_fitting_budget(
        width,
        height,
        &noisy_rgba,
        SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES,
    )?;
    assert!(fitted.len() <= SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES);

    // 2. 无损 >4MiB 分块与逆序重组 + BLAKE3 完整性校验
    let mut chunks = split_clipboard_image_chunks(42, &raw_large_png, 1024 * 1024)?;
    assert!(chunks.len() >= 5);
    chunks.reverse();
    let mut assembler = ClipboardChunkAssembler::new();
    let mut reassembled = None;
    for c in chunks {
        if let Some(done) = assembler.push_chunk(c)? {
            reassembled = Some(done);
        }
    }
    assert_eq!(reassembled.as_deref(), Some(raw_large_png.as_slice()));

    // 篡改任一字节必须在重组完成时被 BLAKE3 校验拦截
    let mut bad_chunks = split_clipboard_image_chunks(99, b"valid-bytes-payload", 8)?;
    bad_chunks[0].data[0] ^= 0xFF;
    let mut bad_asm = ClipboardChunkAssembler::new();
    let mut got_err = false;
    for bc in bad_chunks {
        if bad_asm.push_chunk(bc).is_err() {
            got_err = true;
            break;
        }
    }
    assert!(got_err, "篡改的分块必须在重组时被 BLAKE3 拒绝");

    // 3. 文件列表 URI 编解码（含空格与中文文件名）与防回环抑制
    let sample_files = vec![
        PathBuf::from("C:/Users/kong/Documents/项目报告 2026.pdf"),
        PathBuf::from("D:/Share/架构图.png"),
    ];
    let uri_text = encode_file_uri_list(&sample_files)?;
    let decoded_files = decode_file_uri_list(&uri_text)?;
    assert_eq!(decoded_files, sample_files);

    let mem_backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(mem_backend.clone());
    port.write_files(&sample_files)?;
    // 远端刚写入的文件列表在回读时必须命中防回环抑制
    assert_eq!(port.poll_changed_files()?, None);

    // 本地新复制其他文件时正常放行一次，二次轮询去重
    let local_files = vec![PathBuf::from("C:/Temp/new_archive.zip")];
    mem_backend.simulate_local_file_copy(local_files.clone())?;
    assert_eq!(port.poll_changed_files()?, Some(local_files));
    assert_eq!(port.poll_changed_files()?, None);
    Ok(())
}

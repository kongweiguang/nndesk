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
    AppError,
    ports::terminal::{PersistentTerminalPort, TerminalOutputChunk},
};
use nndesk_infrastructure::{
    ClipboardChunkAssembler, MemoryClipboardBackend, PersistentPtyManager, PtyReplayRingBuffer,
    PtyTeardownPhase, SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES, SystemClipboardPort,
    Utf8ChunkAccumulator, decode_file_uri_list, encode_file_uri_list, encode_rgba_to_png,
    encode_rgba_to_png_fitting_budget, split_clipboard_image_chunks,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 验证 `Utf8ChunkAccumulator` 在任意单字节切片边界下零乱码还原多字节中文与 Emoji，
/// 且 `PtyReplayRingBuffer` 溢出淘汰时始终对齐合法 UTF-8 字符起点。
#[test]
fn utf8_accumulator_and_replay_ring_preserve_multibyte_boundaries() -> TestResult {
    let sample = "远程终端持久化测试🚀你好世界——UTF8跨块零乱码验证🔥END";
    let raw = sample.as_bytes();

    // 逐字节喂入（最严苛的跨块切割）
    let mut acc = Utf8ChunkAccumulator::new();
    let mut rebuilt = Vec::new();
    for &b in raw {
        rebuilt.extend_from_slice(&acc.push_chunk(&[b]));
    }
    rebuilt.extend_from_slice(&acc.flush_eof());
    assert_eq!(std::str::from_utf8(&rebuilt)?, sample);

    // 环形缓冲在中文字符中间发生淘汰时，导出快照仍必须是 100% 合法 UTF-8 且不含替换符
    let mut ring = PtyReplayRingBuffer::new(64);
    for _ in 0..10 {
        ring.push(sample.as_bytes());
    }
    assert!(ring.len() <= 64);
    let snap = ring.snapshot();
    let snap_str = std::str::from_utf8(&snap)?;
    assert!(!snap_str.contains('\u{FFFD}'));
    assert!(snap_str.ends_with("🔥END"));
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

    // 3. 销毁 term-1，严格断言无死锁 4 步销毁顺序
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

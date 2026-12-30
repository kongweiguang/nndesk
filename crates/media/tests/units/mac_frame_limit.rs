//! 普通 Mac 录屏路径的缩放、像素布局、光标和尺寸上限回归测试。
//! @author kongweiguang

use super::*;
use nndesk_application::ports::media::CursorInfo;

/// 64×48 的带行尾填充测试图。使颜色分量不同，排除交换 U/V 或误用单通道缩小。
fn picture(format: PixelFormat, stride: u32, data: Vec<u8>) -> CapturedFrame {
    CapturedFrame {
        display_id: 2,
        width: 64,
        height: 48,
        stride,
        pixel_format: format,
        capture_timestamp_us: 534,
        cursor: Some(CursorInfo {
            x: 63,
            y: 47,
            visible: true,
            shape_update: None,
        }),
        dirty_rects: vec![DirtyRect {
            x: 62,
            y: 46,
            width: 2,
            height: 2,
        }],
        data,
    }
}

/// 屏幕切换、竖屏与奇数上限仍须等比，且不能把实际光标或脏区留在屏幕外。
#[test]
fn padded_bgra_preserves_channels_and_cursor_at_edge() {
    let mut pixels = vec![0; 272 * 48];
    for row in pixels.as_chunks_mut::<272>().0 {
        for px in row[..256].as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[21, 87, 151, 255]);
        }
    }
    let mut frame = picture(PixelFormat::Bgra8, 272, pixels);
    let pool = FrameBufferPool::new(2, 256 * 1024);
    fit_frame(&mut frame, (33, 40), Some(&pool)).unwrap();
    assert_eq!(
        (
            frame.display_id,
            frame.width,
            frame.height,
            frame.stride,
            frame.capture_timestamp_us
        ),
        (2, 32, 24, 128, 534)
    );
    assert_eq!(
        frame.cursor.as_ref().map(|c| (c.x, c.y, c.visible)),
        Some((31, 23, true))
    );
    assert_eq!(
        frame.dirty_rects,
        vec![DirtyRect {
            x: 0,
            y: 0,
            width: 32,
            height: 24
        }]
    );
    assert!(
        frame
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [21, 87, 151, 255])
    );
    let before = frame.data.as_ptr();
    fit_frame(&mut frame, (2560, 1440), Some(&pool)).unwrap();
    assert_eq!(frame.data.as_ptr(), before);
    assert_eq!(frame.data.len(), 32 * 24 * 4);
}

/// 带行尾的 NV12 不得混淆 UV 像素对、行宽与物理字节数。
#[test]
fn nv12_channels_and_padding_are_independent() {
    let mut data = vec![0; 80 * 72];
    for row in data[..80 * 48].as_chunks_mut::<80>().0 {
        row[..64].fill(67);
    }
    for row in data[80 * 48..].as_chunks_mut::<80>().0 {
        for uv in row[..64].as_chunks_mut::<2>().0 {
            uv.copy_from_slice(&[97, 204]);
        }
    }
    let mut frame = picture(PixelFormat::Nv12, 80, data);
    fit_frame(&mut frame, (32, 24), None).unwrap();
    assert_eq!(frame.stride, 32);
    assert_eq!(frame.data.len(), 32 * 36);
    assert!(frame.data[..32 * 24].iter().all(|&x| x == 67));
    assert!(
        frame.data[32 * 24..]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|p| *p == [97, 204])
    );
}

/// 高位对齐和两个独立的色度平面要保留；输出是编码器期望的紧凑行布局。
#[test]
fn planar_and_high_depth_formats_preserve_planes() {
    for (format, divisor) in [(PixelFormat::I420, 4), (PixelFormat::Yuv444, 1)] {
        let mut data = vec![64; 64 * 48];
        data.extend(vec![108; 64 * 48 / divisor]);
        data.extend(vec![191; 64 * 48 / divisor]);
        let mut frame = picture(format, 64, data);
        fit_frame(&mut frame, (32, 24), None).unwrap();
        let mut expected = vec![64; 32 * 24];
        expected.extend(vec![108; 32 * 24 / divisor]);
        expected.extend(vec![191; 32 * 24 / divisor]);
        assert!(frame.data == expected);
    }
    let mut words = vec![320u16 << 6; 64 * 48];
    words.extend([267u16 << 6, 851u16 << 6].repeat(64 * 12));
    let mut frame = picture(
        PixelFormat::P010,
        128,
        words.into_iter().flat_map(u16::to_le_bytes).collect(),
    );
    fit_frame(&mut frame, (32, 24), None).unwrap();
    assert_eq!((frame.stride, frame.data.len()), (64, 64 * 36));
    let words: Vec<_> = frame
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|w| u16::from_le_bytes(*w))
        .collect();
    assert!(words[..32 * 24].iter().all(|&w| w == 320 << 6));
    assert!(
        words[32 * 24..]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|w| *w == [267 << 6, 851 << 6])
    );
}

/// 缓冲区不完整或行步长失真时必须在进入 vImage 前拒绝，且不提交部分缩小的数据。
#[test]
fn invalid_capture_layout_never_publishes_a_partial_result() {
    for (format, stride) in [
        (PixelFormat::Bgra8, 240),
        (PixelFormat::Bgra8, 256),
        (PixelFormat::Nv12, 64),
        (PixelFormat::P010, 127),
    ] {
        let mut frame = picture(format, stride, vec![13; 512]);
        assert!(fit_frame(&mut frame, (32, 24), None).is_err());
        assert_eq!(
            (frame.width, frame.height, frame.stride, frame.data.len()),
            (64, 48, stride, 512)
        );
    }
}

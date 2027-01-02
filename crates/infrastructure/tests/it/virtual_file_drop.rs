//! 跨机虚拟文件按需拉流、Windows OLE `IStream`/`IDataObject` 与 macOS 文件承诺流式落盘测试。
//!
//! 约束：严禁触碰真实系统剪贴板（`OleSetClipboard`）或拖放循环（`DoDragDrop`）；
//! Windows 侧直接构造 `IStream`/`IDataObject` 验证 COM 契约，落盘侧全在 `tempfile::tempdir()` 内完成。
//!
//! @author kongweiguang

use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use nndesk_infrastructure::platform::{
    mac_file_promise_drop::{
        MacFilePromiseSession, infer_macos_uti, write_promised_file,
        write_promised_file_with_cancel,
    },
    virtual_file_source::{
        DEFAULT_VIRTUAL_FILE_CHUNK_BYTES as CHUNK_64K, MAX_VIRTUAL_FILE_NAME_UTF16_UNITS,
        SequentialVirtualFileStream as SeqStream, VirtualFileChunkSource, VirtualFileDescriptor,
        VirtualFileError as VfErr, VirtualSeekOrigin as SeekOrig, VirtualStreamState as StreamSt,
        sanitize_virtual_file_name as sanitize,
    },
    win_virtual_file_drop::{
        HRESULT_E_ABORT_CODE, HRESULT_E_INVALIDARG_CODE, HRESULT_STG_E_INVALIDFUNCTION_CODE,
        HRESULT_STG_E_READFAULT_CODE, encode_file_descriptor_utf16,
        map_virtual_file_error_to_hresult_code as map_hr, unix_secs_to_win32_filetime,
    },
};
use tempfile::tempdir;

/// 可观测内存拉流桩：记录 `read_chunk`/`cancel` 轨迹并支持截断、溢流、报错与中途取消注入。
#[derive(Default)]
struct MockSource {
    files: Vec<Vec<u8>>,
    calls: Mutex<Vec<(usize, u64, usize)>>,
    cancelled: Mutex<Vec<usize>>,
    fail_on: Option<(usize, VfErr)>,
    truncate: Option<usize>,
    overflow: usize,
    cancel_on: Option<(usize, Arc<AtomicBool>)>,
    seq: AtomicUsize,
}

impl MockSource {
    /// 构造基于内存字节负载的多文件拉流桩。
    fn new(files: Vec<Vec<u8>>) -> Self {
        Self {
            files,
            ..Self::default()
        }
    }

    /// 读取已记录的 `read_chunk` 参数列表。
    fn calls(&self) -> Vec<(usize, u64, usize)> {
        self.calls.lock().expect("calls").clone()
    }

    /// 读取已记录的 `cancel` 索引列表。
    fn cancels(&self) -> Vec<usize> {
        self.cancelled.lock().expect("cancels").clone()
    }
}

impl VirtualFileChunkSource for MockSource {
    /// 按偏移返回内存切片，并按配置注入错误、提前截断、溢流或中途取消。
    fn read_chunk(&self, idx: usize, offset: u64, max_len: usize) -> Result<Vec<u8>, VfErr> {
        let n = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.calls
            .lock()
            .expect("calls")
            .push((idx, offset, max_len));
        if let Some((target, err)) = &self.fail_on
            && n == *target
        {
            return Err(err.clone());
        }
        let data = self.files.get(idx).ok_or(VfErr::InvalidFileIndex {
            file_index: idx,
            total_files: self.files.len(),
        })?;
        let start = offset as usize;
        let limit = self.truncate.map_or(data.len(), |c| data.len().min(c));
        if start >= limit {
            return Ok(Vec::new());
        }
        let mut chunk = data[start..start.saturating_add(max_len).min(limit)].to_vec();
        chunk.extend(std::iter::repeat_n(0xEE, self.overflow));
        if let Some((target, flag)) = &self.cancel_on
            && n == *target
        {
            flag.store(true, Ordering::Release);
        }
        Ok(chunk)
    }

    /// 记录上游收到的取消通知。
    fn cancel(&self, idx: usize) {
        self.cancelled.lock().expect("cancels").push(idx);
    }
}

/// 便捷构造合法虚拟文件描述符。
fn vdesc(name: &str, size: usize) -> VirtualFileDescriptor {
    VirtualFileDescriptor::new(name, size as u64).expect("valid descriptor")
}

/// 生成确定性测试负载用于逐字节校验流式搬运完整性。
fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5) ^ usize::from(seed)) & 0xFF) as u8)
        .collect()
}

/// 校验目标目录下无任何 `.part` 临时残留。
fn assert_no_parts(dir: &Path) {
    for entry in fs::read_dir(dir).expect("read dir") {
        let name = entry.expect("entry").file_name();
        assert!(!name.to_string_lossy().ends_with(".part"), "残留: {name:?}");
    }
}

#[test]
fn sanitize_virtual_file_name_blocks_traversal_and_normalizes_cross_os_names() {
    for evil in [
        "",
        "   ",
        ".",
        "..",
        "...",
        "../secret.txt",
        "..\\Windows\\System32\\cmd.exe",
        "dir/sub/file.txt",
        "C:\\Users\\demo\\a.txt",
        "/etc/passwd",
        "bad\0name.txt",
    ] {
        assert!(sanitize(evil).is_err());
    }
    assert_eq!(
        sanitize("Screenshot 10:30:00?.png").unwrap(),
        "Screenshot 10_30_00_.png"
    );
    assert_eq!(sanitize("report.txt... ").unwrap(), "report.txt");
    assert_eq!(sanitize("CON").unwrap(), "_CON");
    assert_eq!(sanitize("nul.tar.gz").unwrap(), "_nul.tar.gz");
    assert_eq!(sanitize("计划书-最终版.pdf").unwrap(), "计划书-最终版.pdf");
    let cut = sanitize(&format!("{}.bin", "a".repeat(300))).unwrap();
    assert!(
        cut.encode_utf16().count() <= MAX_VIRTUAL_FILE_NAME_UTF16_UNITS && cut.ends_with(".bin")
    );
}

#[test]
fn sequential_stream_enforces_64k_chunks_seek_cancel_and_error_mapping() {
    let data = payload(CHUNK_64K * 2 + 12_345, 7);
    let src = Arc::new(MockSource::new(vec![data.clone(), Vec::new()]));
    let mut s = SeqStream::new(0, vdesc("archive.bin", data.len()), src.clone());

    assert_eq!(s.state(), StreamSt::Open);
    assert_eq!(s.seek_query(SeekOrig::Current, 0).unwrap(), 0);
    assert_eq!(s.seek_query(SeekOrig::Start, 0).unwrap(), 0);
    assert!(s.seek_query(SeekOrig::Start, 16).is_err());
    assert!(s.seek_query(SeekOrig::Current, 1).is_err());

    let (mut out, mut small) = (Vec::with_capacity(data.len()), [0u8; 4096]);
    for _ in 0..2 {
        assert_eq!(s.read_into(&mut small).unwrap(), 4096);
        out.extend_from_slice(&small);
    }
    assert_eq!((src.calls().len(), s.position()), (1, 8192));
    assert!(s.seek_query(SeekOrig::Start, 0).is_err());

    let mut big = vec![0u8; 150 * 1024];
    while let Ok(n) = s.read_into(&mut big)
        && n > 0
    {
        out.extend_from_slice(&big[..n]);
    }
    assert_eq!((out, s.state()), (data.clone(), StreamSt::Eof));
    assert_eq!(s.seek_query(SeekOrig::End, 0).unwrap(), data.len() as u64);
    assert!(src.calls().iter().all(|&(_, _, n)| n <= CHUNK_64K));
    drop(s);
    assert!(src.cancels().is_empty());

    // 未读完 Drop 自动取消一次；显式重复 cancel 幂等；0 字节文件 Drop 不取消
    {
        let mut p = SeqStream::new(0, vdesc("p.dat", data.len()), src.clone());
        assert_eq!(p.read_into(&mut [0u8; 512]).unwrap(), 512);
    }
    {
        let mut c = SeqStream::new(0, vdesc("c.dat", data.len()), src.clone());
        c.cancel();
        c.cancel();
        assert!(matches!(
            c.read_into(&mut [0u8; 8]),
            Err(VfErr::Cancelled { .. })
        ));
    }
    {
        let mut e = SeqStream::new(1, vdesc("e.txt", 0), src.clone());
        assert_eq!(
            (e.state(), e.read_into(&mut [0u8; 8]).unwrap()),
            (StreamSt::Eof, 0)
        );
    }
    assert_eq!(src.cancels(), vec![0, 0]);

    let mut t_mock = MockSource::new(vec![data.clone()]);
    t_mock.truncate = Some(70_000);
    let mut t = SeqStream::new(0, vdesc("t.bin", data.len()), Arc::new(t_mock));
    let err = t.read_into(&mut vec![0u8; 128 * 1024]).unwrap_err();
    assert!(matches!(err, VfErr::UnexpectedEof { .. }) && t.state() == StreamSt::Failed);
    assert_eq!(map_hr(&err), HRESULT_STG_E_READFAULT_CODE);

    let mut o_mock = MockSource::new(vec![data]);
    o_mock.overflow = 16;
    let mut o = SeqStream::new(0, vdesc("o.bin", 1024), Arc::new(o_mock));
    assert!(matches!(
        o.read_into(&mut vec![0u8; 4096]),
        Err(VfErr::SizeOverflow { .. })
    ));

    assert_eq!(
        map_hr(&VfErr::Cancelled { file_index: 0 }),
        HRESULT_E_ABORT_CODE
    );
    let sk = VfErr::UnsupportedSeek {
        file_index: 0,
        current_offset: 0,
        requested_offset: 5,
    };
    let ix = VfErr::InvalidFileIndex {
        file_index: 2,
        total_files: 1,
    };
    assert_eq!(map_hr(&sk), HRESULT_STG_E_INVALIDFUNCTION_CODE);
    assert_eq!(map_hr(&ix), HRESULT_E_INVALIDARG_CODE);
    assert_eq!(encode_file_descriptor_utf16("测试.txt")[6], 0);
    let (low, high) = unix_secs_to_win32_filetime(0);
    assert_eq!(
        (u64::from(high) << 32) | u64::from(low),
        116_444_736_000_000_000
    );
}

#[test]
fn mac_promised_file_streams_64k_to_part_renames_and_cleans_up_on_cancel_or_error() {
    let dir = tempdir().expect("tempdir");
    let data = payload(CHUNK_64K * 2 + 4096, 19);
    let src = Arc::new(MockSource::new(vec![data.clone(), Vec::new()]));

    let desc = vdesc("demo-video.mp4", data.len()).with_mime_type("video/mp4");
    assert_eq!(infer_macos_uti(&desc), "public.mpeg-4");
    let rep = write_promised_file(dir.path(), 0, &desc, src.clone()).unwrap();
    assert_eq!(rep.final_path, dir.path().join("demo-video.mp4"));
    assert_eq!((rep.bytes_written, rep.chunk_count), (data.len() as u64, 3));
    assert_eq!(fs::read(&rep.final_path).unwrap(), data);
    assert_no_parts(dir.path());

    let empty = vdesc("empty.txt", 0);
    assert_eq!(infer_macos_uti(&empty), "public.plain-text");
    let ep = write_promised_file(dir.path(), 1, &empty, src.clone()).unwrap();
    assert!(fs::read(&ep.final_path).unwrap().is_empty());

    let bad = VirtualFileDescriptor {
        name: "../escape.txt".into(),
        size: 16,
        modified_unix_secs: None,
        mime_type: None,
    };
    assert!(matches!(
        write_promised_file(dir.path(), 0, &bad, src),
        Err(VfErr::InvalidFileName { .. })
    ));

    let flag = Arc::new(AtomicBool::new(false));
    let mut c_mock = MockSource::new(vec![data.clone()]);
    c_mock.cancel_on = Some((1, Arc::clone(&flag)));
    let c_src = Arc::new(c_mock);
    let c_err = write_promised_file_with_cancel(
        dir.path(),
        0,
        &vdesc("cancelled.bin", data.len()),
        c_src.clone(),
        Some(flag.as_ref()),
    )
    .unwrap_err();
    assert!(matches!(c_err, VfErr::Cancelled { file_index: 0 }));
    assert!(!dir.path().join("cancelled.bin").exists() && c_src.cancels() == vec![0]);
    assert_no_parts(dir.path());

    let mut f_mock = MockSource::new(vec![data.clone()]);
    f_mock.fail_on = Some((
        2,
        VfErr::RemoteIo {
            file_index: 0,
            reason: "reset".into(),
        },
    ));
    let f_res = write_promised_file(
        dir.path(),
        0,
        &vdesc("failed.bin", data.len()),
        Arc::new(f_mock),
    );
    assert!(matches!(f_res, Err(VfErr::RemoteIo { file_index: 0, .. })));
    assert!(!dir.path().join("failed.bin").exists());
    assert_no_parts(dir.path());

    let pdf = vdesc("invoice.pdf", data.len());
    let sess = MacFilePromiseSession::new(vec![pdf], Arc::new(MockSource::new(vec![data.clone()])))
        .unwrap();
    assert_eq!(sess.specs()[0].uti, "com.adobe.pdf");
    let target = dir.path().join("invoice (1).pdf");
    assert_eq!(sess.fulfill_to_url(0, &target).unwrap().final_path, target);
    assert_eq!(fs::read(&target).unwrap(), data);
    assert_no_parts(dir.path());
}

#[cfg(windows)]
mod windows_ole_tests {
    use std::{ffi::c_void, mem::size_of, ptr, sync::Arc};

    use nndesk_infrastructure::platform::{
        virtual_file_source::DEFAULT_VIRTUAL_FILE_CHUNK_BYTES as CHUNK_64K,
        win_virtual_file_drop::{create_virtual_file_data_object, create_virtual_file_stream},
    };
    use windows::Win32::{
        Foundation::{
            DV_E_LINDEX, DV_E_TYMED, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
        },
        System::{
            Com::{
                CoTaskMemFree, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IStream, STATFLAG_DEFAULT,
                STATFLAG_NONAME, STATSTG, STGM_READ, STGTY_STREAM, STREAM_SEEK_CUR,
                STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GlobalLock, GlobalUnlock},
            Ole::ReleaseStgMedium,
        },
        UI::Shell::{
            CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI,
            FD_UNICODE, FILEDESCRIPTORW,
        },
    };

    use super::{MockSource, payload, vdesc};

    /// 便捷构造标准 `DVASPECT_CONTENT` 格式描述符。
    fn fmt_etc(cf: u16, lindex: i32, tymed: i32) -> FORMATETC {
        FORMATETC {
            cfFormat: cf,
            ptd: ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex,
            tymed: tymed as u32,
        }
    }

    /// 按固定分块尺寸从 COM `IStream` 顺序读至 EOF，返回完整字节序列。
    fn read_all_com(stream: &IStream, buf_size: usize) -> Vec<u8> {
        let (mut out, mut buf) = (Vec::new(), vec![0u8; buf_size]);
        loop {
            let mut got = 0u32;
            // SAFETY: `buf` 指向有效可写内存，长度与 `buf.len()` 一致。
            let hr = unsafe {
                stream.Read(
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len() as u32,
                    Some(&mut got),
                )
            };
            assert!(hr == S_OK || hr == S_FALSE);
            if got == 0 {
                break;
            }
            out.extend_from_slice(&buf[..got as usize]);
            if hr == S_FALSE {
                break;
            }
        }
        out
    }

    #[test]
    fn win32_istream_read_stat_seek_and_drop_cancel_without_real_clipboard() {
        let data = payload(CHUNK_64K + 7777, 42);
        let src = Arc::new(MockSource::new(vec![data.clone()]));
        let desc = vdesc("stream-check.bin", data.len()).with_modified_unix_secs(1_700_000_000);
        let stream = create_virtual_file_stream(0, desc, src.clone());

        let (mut st, mut named, mut wr, mut pos) =
            (STATSTG::default(), STATSTG::default(), 99u32, 999u64);
        // SAFETY: 直接调用自构造 COM `IStream` 的 `Stat`/`Write`/`Seek`，不触碰真实系统剪贴板。
        unsafe {
            stream.Stat(&mut st, STATFLAG_NONAME).expect("Stat NONAME");
            assert_eq!(
                (st.r#type, st.cbSize, st.grfMode),
                (STGTY_STREAM.0 as u32, data.len() as u64, STGM_READ)
            );
            assert!(st.pwcsName.is_null());

            stream
                .Stat(&mut named, STATFLAG_DEFAULT)
                .expect("Stat DEFAULT");
            assert_eq!(named.pwcsName.to_string().unwrap(), "stream-check.bin");
            CoTaskMemFree(Some(named.pwcsName.0.cast::<c_void>()));

            assert_eq!(
                stream.Write(b"test".as_ptr().cast::<c_void>(), 4, Some(&mut wr)),
                STG_E_ACCESSDENIED
            );
            assert_eq!(wr, 0);
            stream
                .Seek(0, STREAM_SEEK_CUR, Some(&mut pos))
                .expect("Seek CUR 0");
            assert_eq!(pos, 0);
            assert_eq!(
                stream
                    .Seek(32, STREAM_SEEK_SET, Some(&mut pos))
                    .unwrap_err()
                    .code(),
                STG_E_INVALIDFUNCTION
            );
        }
        assert_eq!(read_all_com(&stream, 32 * 1024), data);

        let abort = create_virtual_file_stream(0, vdesc("abort-me.bin", data.len()), src.clone());
        let (mut tiny, mut got) = ([0u8; 64], 0u32);
        // SAFETY: 仅读 64 字节后直接释放 COM `IStream` 模拟 Explorer 点击取消。
        assert_eq!(
            unsafe { abort.Read(tiny.as_mut_ptr().cast::<c_void>(), 64, Some(&mut got)) },
            S_OK
        );
        assert_eq!(got, 64);
        drop(abort);
        assert_eq!(src.cancels(), vec![0]);
    }

    #[test]
    fn win32_idataobject_serves_file_group_descriptor_and_indexed_streams() {
        let (p0, p1) = (payload(5000, 1), payload(CHUNK_64K + 321, 2));
        let src = Arc::new(MockSource::new(vec![p0.clone(), p1.clone()]));
        let obj = create_virtual_file_data_object(
            vec![vdesc("first.txt", p0.len()), vdesc("second.bin", p1.len())],
            src,
        )
        .expect("create IDataObject");

        // SAFETY: 注册标准 Shell 虚拟文件剪贴板格式名称。
        let (cf_desc, cf_cont) = unsafe {
            (
                RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16,
                RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16,
            )
        };
        let desc_fmt = fmt_etc(cf_desc, -1, TYMED_HGLOBAL.0);
        let cont_fmt = fmt_etc(cf_cont, 1, TYMED_ISTREAM.0);

        // SAFETY: 验证 `EnumFormatEtc`、`QueryGetData`、`GetData(FILEDESCRIPTORW)` 与 `GetData(FILECONTENTS)`。
        unsafe {
            let en = obj.EnumFormatEtc(DATADIR_GET.0 as u32).expect("enum");
            let (mut fmts, mut fetched) = ([FORMATETC::default(); 4], 0u32);
            assert_eq!(en.Next(&mut fmts, Some(&mut fetched)), S_FALSE);
            assert_eq!(
                (fetched, fmts[0].cfFormat, fmts[1].cfFormat),
                (2, cf_desc, cf_cont)
            );

            assert_eq!(obj.QueryGetData(&desc_fmt), S_OK);
            assert_eq!(
                obj.QueryGetData(&fmt_etc(cf_cont, 2, TYMED_ISTREAM.0)),
                DV_E_LINDEX
            );
            assert_eq!(
                obj.QueryGetData(&fmt_etc(cf_cont, 0, TYMED_HGLOBAL.0)),
                DV_E_TYMED
            );

            let mut dmed = obj.GetData(&desc_fmt).expect("GetData desc");
            let raw = GlobalLock(dmed.u.hGlobal).cast::<u8>();
            assert_eq!(ptr::read_unaligned(raw.cast::<u32>()), 2);
            let step = size_of::<FILEDESCRIPTORW>();
            let fd0 = ptr::read_unaligned(raw.add(size_of::<u32>()).cast::<FILEDESCRIPTORW>());
            let fd1 =
                ptr::read_unaligned(raw.add(size_of::<u32>() + step).cast::<FILEDESCRIPTORW>());
            let _ = GlobalUnlock(dmed.u.hGlobal);
            let flags = (FD_FILESIZE.0 | FD_PROGRESSUI.0 | FD_ATTRIBUTES.0 | FD_UNICODE.0) as u32;
            assert_eq!(fd0.dwFlags & flags, flags);
            assert_eq!(
                (fd0.nFileSizeLow, fd1.nFileSizeLow),
                (p0.len() as u32, p1.len() as u32)
            );
            let name = |f: FILEDESCRIPTORW| {
                let raw_name = f.cFileName;
                let len = raw_name.iter().position(|&c| c == 0).unwrap();
                String::from_utf16(&raw_name[..len]).unwrap()
            };
            assert_eq!(
                (name(fd0), name(fd1)),
                ("first.txt".into(), "second.bin".into())
            );
            ReleaseStgMedium(&mut dmed);

            let mut cmed = obj.GetData(&cont_fmt).expect("GetData contents");
            assert_eq!(cmed.tymed, TYMED_ISTREAM.0 as u32);
            let stream = cmed.u.pstm.as_ref().expect("stream").clone();
            assert_eq!(read_all_com(&stream, 40_000), p1);
            drop(stream);
            ReleaseStgMedium(&mut cmed);
        }
    }
}

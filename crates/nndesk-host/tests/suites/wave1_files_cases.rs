//! Wave 1 文件浏览、显式路径续传上传与零预读流式下载端到端测试子集。
//! @author kongweiguang

use super::*;

/// 验证 `FileBrowser`（`ListRoots`、`ListDir` 排序与盘符根 `parent == ""`、`CreateDir` 含路径穿越拦截）、
/// 显式 `Offer.remote_path` 上传（含 `.nndesk.part` 续传）与 `DownloadRequest` 流式下载全闭环。
#[tokio::test]
async fn file_browser_explicit_upload_resume_and_download_e2e() -> TestResult {
    let tmp = TempDirGuard::new("files")?;
    let layout = DataDirLayout::from_root(tmp.path().join("host-data"))?;
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(workspace.join("zeta_dir"))?;
    fs::create_dir_all(workspace.join("alpha_dir"))?;
    fs::write(workspace.join("b_file.txt"), b"hello-b")?;
    fs::write(workspace.join("a_file.txt"), b"hello-a-1234")?;

    let power = Arc::new(SlowMockPowerControl::new(Duration::from_millis(10)));
    let input_counter = Arc::new(AtomicUsize::new(0));
    let (host, viewer_ep, transport) =
        start_host_and_connect_viewer(layout.clone(), power, input_counter, true).await?;

    // 1. FileBrowser: ListRoots、CreateDir（合法与路径穿越拦截）与 ListDir 排序验证。
    let fb_stream = transport
        .open_bulk_stream(BulkChannelKind::FileBrowser)
        .await?;
    fb_stream
        .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::ListRoots))
        .await?;
    match fb_stream.recv_frame().await? {
        Some(BulkFrame::FileBrowser(FileBrowserFrame::DirListing {
            path,
            parent,
            entries,
            error,
        })) => {
            assert!(path.is_empty());
            assert_eq!(parent, None);
            assert_eq!(error, None);
            assert!(
                entries.iter().any(|e| e.kind == RemoteFsEntryKind::Drive),
                "ListRoots 必须至少返回一个盘符或根目录"
            );
        }
        other => return Err(format!("ListRoots 返回非预期帧：{other:?}").into()),
    }

    // 合法新建子目录
    fb_stream
        .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::CreateDir {
            parent_path: workspace.to_string_lossy().into_owned(),
            name: "mid_created".to_owned(),
        }))
        .await?;
    match fb_stream.recv_frame().await? {
        Some(BulkFrame::FileBrowser(FileBrowserFrame::OpResult { ok, error, .. })) => {
            assert!(ok, "合法目录名创建应成功：{error:?}");
            assert!(workspace.join("mid_created").is_dir());
        }
        other => return Err(format!("CreateDir 合法请求返回非预期帧：{other:?}").into()),
    }

    // 非法穿越目录名必须被拦截
    for bad_name in ["../escape", "sub/dir", "CON", "", ".."] {
        fb_stream
            .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::CreateDir {
                parent_path: workspace.to_string_lossy().into_owned(),
                name: bad_name.to_owned(),
            }))
            .await?;
        match fb_stream.recv_frame().await? {
            Some(BulkFrame::FileBrowser(FileBrowserFrame::OpResult { ok, error, .. })) => {
                assert!(!ok, "非法目录名 {bad_name:?} 必须被拒绝");
                assert!(error.is_some());
            }
            other => return Err(format!("CreateDir 非法名返回非预期帧：{other:?}").into()),
        }
    }

    // ListDir：验证包含 `..` 的路径穿越请求必须被显式拒绝
    for traversal in [
        "..".to_owned(),
        "../escape".to_owned(),
        format!("{}/../escape", workspace.to_string_lossy()),
    ] {
        fb_stream
            .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::ListDir {
                path: traversal.clone(),
            }))
            .await?;
        match fb_stream.recv_frame().await? {
            Some(BulkFrame::FileBrowser(FileBrowserFrame::DirListing {
                entries,
                parent,
                error,
                ..
            })) => {
                assert!(
                    entries.is_empty(),
                    "ListDir 含 `..` 路径 {traversal:?} 不得返回目录项"
                );
                assert_eq!(parent, None);
                assert!(
                    error.is_some(),
                    "ListDir 含 `..` 路径 {traversal:?} 必须返回明确错误"
                );
            }
            other => return Err(format!("ListDir 路径穿越返回非预期帧：{other:?}").into()),
        }
    }

    // ListDir：验证目录排在文件前、按名称排序且返回准确 parent
    fb_stream
        .send_frame(&BulkFrame::FileBrowser(FileBrowserFrame::ListDir {
            path: workspace.to_string_lossy().into_owned(),
        }))
        .await?;
    match fb_stream.recv_frame().await? {
        Some(BulkFrame::FileBrowser(FileBrowserFrame::DirListing {
            entries,
            parent,
            error,
            ..
        })) => {
            assert_eq!(error, None);
            assert_eq!(parent, Some(tmp.path().to_string_lossy().into_owned()));
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(
                names,
                vec![
                    "alpha_dir",
                    "mid_created",
                    "zeta_dir",
                    "a_file.txt",
                    "b_file.txt"
                ]
            );
            assert_eq!(entries[3].kind, RemoteFsEntryKind::File);
            assert_eq!(entries[3].size_bytes, 12);
        }
        other => return Err(format!("ListDir 返回非预期帧：{other:?}").into()),
    }
    let _ = fb_stream.close().await;

    // 校验盘符根目录（或 `/`）的 parent 返回 `Some("")` 以便跳回“此电脑”。
    #[cfg(windows)]
    let root_path = "C:\\";
    #[cfg(not(windows))]
    let root_path = "/";
    if let FileBrowserFrame::DirListing { parent, .. } = list_directory_blocking(root_path) {
        assert_eq!(parent, Some(String::new()));
    }

    // 2. 上传到显式 `Offer.remote_path` 目录（绝不可被忽略回落到 downloads/）。
    let explicit_dir = tmp.path().join("explicit-target");
    fs::create_dir_all(&explicit_dir)?;
    let upload_data: Vec<u8> = (0..150_000usize)
        .map(|i| ((i.wrapping_mul(29) ^ 0x5A) & 0xFF) as u8)
        .collect();
    let upload_hash = compute_blake3(&upload_data);
    let upload_id = TransferId::new();

    let up_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    up_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: upload_id,
            file_name: "placed-here.bin".to_owned(),
            remote_path: explicit_dir.to_string_lossy().into_owned(),
            total_bytes: upload_data.len() as u64,
            chunk_size: 65_536,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        up_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: upload_id,
            resume_offset: 0,
        }))
    );
    for (idx, chunk) in upload_data.chunks(65_536).enumerate() {
        up_stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: upload_id,
                offset: (idx * 65_536) as u64,
                data: chunk.to_vec(),
            }))
            .await?;
    }
    up_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: upload_id,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        up_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id: upload_id,
            next_offset: upload_data.len() as u64,
        }))
    );
    let _ = up_stream.close().await;

    assert_eq!(fs::read(explicit_dir.join("placed-here.bin"))?, upload_data);
    assert!(
        !layout
            .root()
            .join("downloads")
            .join("placed-here.bin")
            .exists()
    );

    // 3. 验证 `.nndesk.part` 真实断点续传：预写入前 64 KiB，宿主应回发 `resume_offset == 65536` 并校验全文件 BLAKE3。
    let resume_id = TransferId::new();
    let part_file = explicit_dir.join(format!(".{}.nndesk.part", resume_id.0));
    fs::write(&part_file, &upload_data[..65_536])?;

    let resume_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    resume_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: resume_id,
            file_name: "resumed.bin".to_owned(),
            remote_path: explicit_dir.to_string_lossy().into_owned(),
            total_bytes: upload_data.len() as u64,
            chunk_size: 65_536,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        resume_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: resume_id,
            resume_offset: 65_536,
        }))
    );
    let mut offset = 65_536usize;
    while offset < upload_data.len() {
        let end = (offset + 65_536).min(upload_data.len());
        resume_stream
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id: resume_id,
                offset: offset as u64,
                data: upload_data[offset..end].to_vec(),
            }))
            .await?;
        offset = end;
    }
    resume_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: resume_id,
            blake3_hash: upload_hash,
        }))
        .await?;
    assert_eq!(
        resume_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id: resume_id,
            next_offset: upload_data.len() as u64,
        }))
    );
    let _ = resume_stream.close().await;
    assert_eq!(fs::read(explicit_dir.join("resumed.bin"))?, upload_data);
    assert!(!part_file.exists());

    // 4. 下载（DownloadRequest -> Offer -> Accept -> Chunk -> Complete -> Ack + BLAKE3 核验）。
    let source_path = workspace.join("download-source.bin");
    let source_bytes: Vec<u8> = (0..200_000usize)
        .map(|i| ((i.wrapping_mul(73) + 17) & 0xFF) as u8)
        .collect();
    fs::write(&source_path, &source_bytes)?;
    let expected_dl_hash = compute_blake3(&source_bytes);
    let dl_id = TransferId::new();

    let dl_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    dl_stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id: dl_id,
                remote_path: source_path.to_string_lossy().into_owned(),
                resume_offset: 0,
            },
        ))
        .await?;

    match dl_stream.recv_frame().await? {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name,
            total_bytes,
            chunk_size,
            blake3_hash,
            ..
        })) => {
            assert_eq!(transfer_id, dl_id);
            assert_eq!(file_name, "download-source.bin");
            assert_eq!(total_bytes, source_bytes.len() as u64);
            assert_eq!(chunk_size, 65_536);
            assert_eq!(blake3_hash, [0u8; 32]);
        }
        other => return Err(format!("DownloadRequest 未收到预期 Offer：{other:?}").into()),
    }

    dl_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: dl_id,
            resume_offset: 0,
        }))
        .await?;

    let mut downloaded = Vec::with_capacity(source_bytes.len());
    loop {
        match dl_stream.recv_frame().await? {
            Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset,
                data,
            })) => {
                assert_eq!(transfer_id, dl_id);
                assert_eq!(offset, downloaded.len() as u64);
                downloaded.extend_from_slice(&data);
            }
            Some(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                transfer_id,
                blake3_hash,
            })) => {
                assert_eq!(transfer_id, dl_id);
                assert_eq!(blake3_hash, expected_dl_hash);
                break;
            }
            other => return Err(format!("下载流收到非预期帧：{other:?}").into()),
        }
    }
    assert_eq!(downloaded, source_bytes);
    assert_eq!(compute_blake3(&downloaded), expected_dl_hash);

    dl_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id: dl_id,
            next_offset: downloaded.len() as u64,
        }))
        .await?;
    let _ = dl_stream.close().await;

    // 下载目录路径必须被拒绝
    let bad_dl_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    bad_dl_stream
        .send_frame(&BulkFrame::FileTransfer(
            FileTransferFrame::DownloadRequest {
                transfer_id: TransferId::new(),
                remote_path: workspace.to_string_lossy().into_owned(),
                resume_offset: 0,
            },
        ))
        .await?;
    assert!(matches!(
        bad_dl_stream.recv_frame().await?,
        Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { .. }))
    ));
    let _ = bad_dl_stream.close().await;

    let _ = transport
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}

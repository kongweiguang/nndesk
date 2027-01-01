//! 延迟读取的所有者校验必须与选取数据源共用同一把锁。
//! @author kongweiguang

use super::*;
use std::sync::atomic::AtomicUsize;

struct CountingSource(AtomicUsize);

impl VirtualFileChunkSource for CountingSource {
    /// 只需一字节即可判定旧供给是否触发了新数据源的拉取。
    fn read_chunk(&self, _: usize, offset: u64, _: usize) -> Result<Vec<u8>, VirtualFileError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(if offset == 0 { vec![42] } else { Vec::new() })
    }

    /// 内存数据源没有需要中断的 I/O。
    fn cancel(&self, _: usize) {}
}

/// 同号新供给已经可用时，旧提供者的迟到回调不得读取、缓存或返回新文件。
#[test]
fn delayed_reader_rechecks_identity_under_the_cache_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cache = PasteboardPromiseStageCache::new(dir.path().join("offers"));
    let source = Arc::new(CountingSource(AtomicUsize::new(0)));
    let entry = PasteboardPromiseTreeEntry {
        relative_path: "item".to_owned(),
        is_dir: false,
        size_bytes: 1,
        modified_unix_secs: None,
        source_file_index: Some(0),
    };
    cache
        .install_offer(7, vec!["item".to_owned()], vec![entry], source.clone())
        .unwrap();
    let stale = cache.fulfill_if_current(7, || {
        assert!(matches!(
            cache.active.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        false
    });
    assert!(matches!(stale, Err(VirtualFileError::Cancelled { .. })));
    assert_eq!(source.0.load(Ordering::Relaxed), 0);
    let paths = cache.fulfill_if_current(7, || true).unwrap();
    assert_eq!(fs::read(&paths[0]).unwrap(), [42]);
    assert_eq!(source.0.load(Ordering::Relaxed), 1);
    assert_eq!(cache.fulfill_offer(7).unwrap(), paths);
    assert_eq!(source.0.load(Ordering::Relaxed), 1);
}

//! 真实文件 SQLite 规范 Schema v1 并发初始化幂等回归测试。
//!
//! @author kongweiguang

use std::sync::{Arc, Barrier};

use rusqlite::Connection;
use tempfile::tempdir;

#[test]
fn concurrent_canonical_v1_initialization_is_idempotent() {
    for round in 0..8 {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("canonical-concurrent.sqlite");
        let barrier = Arc::new(Barrier::new(4));
        let mut workers = Vec::new();
        for _ in 0..3 {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                nndesk_infrastructure::SqliteDeviceRepository::open(&path)
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            }));
        }
        barrier.wait();
        for worker in workers {
            let result = worker.join().expect("init worker panic");
            assert!(
                result.is_ok(),
                "规范 Schema v1 第 {round} 轮并发建库失败：{:?}",
                result.err()
            );
        }

        let conn = Connection::open(&path).expect("open initialized database");
        let actual_version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read version");
        assert_eq!(actual_version, 1);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 1",
                [],
                |row| row.get(0),
            )
            .expect("count migration");
        assert_eq!(count, 1, "规范 Schema v1 迁移记录必须只写入一次");
    }
}

//! The test binary installs the counting allocator and verifies accounting.
//! (Only one #[global_allocator] is allowed per test binary — this file is
//! the single integration-test crate for it.)
//!
//! 两用例串行进同一 #[test]（同二进制内多 #[test] 默认并行——env 探测
//! 的 OsString 分配会串扰 live_bytes 归零断言，workspace 调度下实测
//! 偶发 FAILED）。

#[global_allocator]
static GLOBAL: alloc_probe::CountingAlloc = alloc_probe::CountingAlloc;

#[test]
fn counts_and_live_bytes_track_allocations() {
    alloc_probe::reset_counts();
    let before = alloc_probe::stats();

    let mut keep = Vec::new();
    for i in 0..8u64 {
        keep.push(vec![0u8; 64 * (i as usize + 1)]);
    }
    let mid = alloc_probe::stats();
    let d = mid.delta_since(&before);
    assert!(d.alloc_count >= 8, "at least the 8 vec buffers counted: {d:?}");
    assert!(d.alloc_bytes >= 64 * 36, "allocated bytes accounted: {d:?}");
    assert!(d.bucket_le_64 + d.bucket_le_128 + d.bucket_le_256 + d.bucket_gt_256 >= 8);

    drop(keep);
    let after = alloc_probe::stats();
    let d2 = after.delta_since(&mid);
    assert_eq!(d2.live_bytes, 0, "dropping the buffers returns live bytes: {d2:?}");
    assert!(d2.dealloc_count >= 8);
    assert!(after.peak_bytes >= mid.live_bytes, "peak never under-reports live");

    // Must not panic and must not print when the env var is absent.
    alloc_probe::print_stats_if_env("ALLOC_PROBE_TEST_ENV_SHOULD_NOT_BE_SET");
}

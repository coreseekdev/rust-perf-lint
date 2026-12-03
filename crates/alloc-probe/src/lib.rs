//! Drop-in counting global allocator — the default allocation-analysis
//! mechanism for coreseekdev Rust programs.
//!
//! Embed three lines in your binary and every heap allocation is accounted:
//!
//! ```ignore
//! #[global_allocator]
//! static GLOBAL: alloc_probe::CountingAlloc = alloc_probe::CountingAlloc;
//!
//! // at exit (or anywhere):
//! alloc_probe::print_stats_if_env("MY_APP_ALLOC_STATS");
//! ```
//!
//! Counters are lock-free atomics taken on the hot path (`Relaxed` ordering);
//! overhead is a handful of adds per allocation. Peak tracking uses a small
//! CAS loop. Size buckets (<=16/<=32/<=48/<=64/<=128/<=256/>256) answer the
//! first allocation-shape question: many tiny boxes (scattered `Box<T>`) vs
//! few large buffers.
//!
//! This crate intentionally stays a *counter*: for call-site attribution use
//! jemalloc profiling (`MALLOC_CONF="prof:true"` + jeprof → flamegraph) or
//! `dhat` — see docs/PROFILING.md in the repository root.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Install as your `#[global_allocator]`. Delegates storage to
/// `std::alloc::System` and accounts every alloc/dealloc/realloc.
pub struct CountingAlloc;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static DEALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static BUCKET_16: AtomicU64 = AtomicU64::new(0);
static BUCKET_32: AtomicU64 = AtomicU64::new(0);
static BUCKET_48: AtomicU64 = AtomicU64::new(0);
static BUCKET_64: AtomicU64 = AtomicU64::new(0);
static BUCKET_128: AtomicU64 = AtomicU64::new(0);
static BUCKET_256: AtomicU64 = AtomicU64::new(0);
static BUCKET_BIG: AtomicU64 = AtomicU64::new(0);

#[inline]
fn record_bucket(sz: usize) {
    if sz <= 16 {
        BUCKET_16.fetch_add(1, Relaxed);
    } else if sz <= 32 {
        BUCKET_32.fetch_add(1, Relaxed);
    } else if sz <= 48 {
        BUCKET_48.fetch_add(1, Relaxed);
    } else if sz <= 64 {
        BUCKET_64.fetch_add(1, Relaxed);
    } else if sz <= 128 {
        BUCKET_128.fetch_add(1, Relaxed);
    } else if sz <= 256 {
        BUCKET_256.fetch_add(1, Relaxed);
    } else {
        BUCKET_BIG.fetch_add(1, Relaxed);
    }
}

#[inline]
fn add_live(sz: usize) {
    let cur = LIVE_BYTES.fetch_add(sz, Relaxed) + sz;
    let mut peak = PEAK_BYTES.load(Relaxed);
    while cur > peak {
        match PEAK_BYTES.compare_exchange_weak(peak, cur, Relaxed, Relaxed) {
            Ok(_) => break,
            Err(p) => peak = p,
        }
    }
}

/// Snapshot of all counters at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    pub alloc_count: u64,
    pub alloc_bytes: u64,
    pub dealloc_count: u64,
    pub dealloc_bytes: u64,
    pub realloc_count: u64,
    pub live_bytes: usize,
    pub peak_bytes: usize,
    pub bucket_le_16: u64,
    pub bucket_le_32: u64,
    pub bucket_le_48: u64,
    pub bucket_le_64: u64,
    pub bucket_le_128: u64,
    pub bucket_le_256: u64,
    pub bucket_gt_256: u64,
}

impl Stats {
    /// Pointwise difference to an earlier snapshot: what a section of code
    /// allocated/freed. `live_delta > 0` after a loop = that loop leaks or
    /// grows an arena.
    pub fn delta_since(&self, earlier: &Stats) -> Stats {
        Stats {
            alloc_count: self.alloc_count.saturating_sub(earlier.alloc_count),
            alloc_bytes: self.alloc_bytes.saturating_sub(earlier.alloc_bytes),
            dealloc_count: self.dealloc_count.saturating_sub(earlier.dealloc_count),
            dealloc_bytes: self.dealloc_bytes.saturating_sub(earlier.dealloc_bytes),
            realloc_count: self.realloc_count.saturating_sub(earlier.realloc_count),
            live_bytes: self.live_bytes.saturating_sub(earlier.live_bytes),
            peak_bytes: self.peak_bytes,
            bucket_le_16: self.bucket_le_16.saturating_sub(earlier.bucket_le_16),
            bucket_le_32: self.bucket_le_32.saturating_sub(earlier.bucket_le_32),
            bucket_le_48: self.bucket_le_48.saturating_sub(earlier.bucket_le_48),
            bucket_le_64: self.bucket_le_64.saturating_sub(earlier.bucket_le_64),
            bucket_le_128: self.bucket_le_128.saturating_sub(earlier.bucket_le_128),
            bucket_le_256: self.bucket_le_256.saturating_sub(earlier.bucket_le_256),
            bucket_gt_256: self.bucket_gt_256.saturating_sub(earlier.bucket_gt_256),
        }
    }
}

/// Snapshot all counters.
#[inline]
pub fn stats() -> Stats {
    Stats {
        alloc_count: ALLOC_COUNT.load(Relaxed),
        alloc_bytes: ALLOC_BYTES.load(Relaxed),
        dealloc_count: DEALLOC_COUNT.load(Relaxed),
        dealloc_bytes: DEALLOC_BYTES.load(Relaxed),
        realloc_count: REALLOC_COUNT.load(Relaxed),
        live_bytes: LIVE_BYTES.load(Relaxed),
        peak_bytes: PEAK_BYTES.load(Relaxed),
        bucket_le_16: BUCKET_16.load(Relaxed),
        bucket_le_32: BUCKET_32.load(Relaxed),
        bucket_le_48: BUCKET_48.load(Relaxed),
        bucket_le_64: BUCKET_64.load(Relaxed),
        bucket_le_128: BUCKET_128.load(Relaxed),
        bucket_le_256: BUCKET_256.load(Relaxed),
        bucket_gt_256: BUCKET_BIG.load(Relaxed),
    }
}

/// Zero all counters (live/peak are NOT reset — they describe the process,
/// not the measurement window; use `delta_since` for windows).
pub fn reset_counts() {
    ALLOC_COUNT.store(0, Relaxed);
    ALLOC_BYTES.store(0, Relaxed);
    DEALLOC_COUNT.store(0, Relaxed);
    DEALLOC_BYTES.store(0, Relaxed);
    REALLOC_COUNT.store(0, Relaxed);
    BUCKET_16.store(0, Relaxed);
    BUCKET_32.store(0, Relaxed);
    BUCKET_48.store(0, Relaxed);
    BUCKET_64.store(0, Relaxed);
    BUCKET_128.store(0, Relaxed);
    BUCKET_256.store(0, Relaxed);
    BUCKET_BIG.store(0, Relaxed);
}

/// One-line stderr report, gated on an environment variable so shipping the
/// allocator in release costs nothing unless asked:
/// `ALLOC_STATS allocs=… alloc_bytes=… … peak_bytes=… buckets=[<=16:…,…]`
pub fn print_stats_if_env(env_name: &str) {
    if std::env::var_os(env_name).is_some() {
        eprintln!(
            "ALLOC_STATS allocs={} alloc_bytes={} deallocs={} dealloc_bytes={} reallocs={} peak_bytes={} buckets=[<=16:{},<=32:{},<=48:{},<=64:{},<=128:{},<=256:{},>256:{}]",
            stats().alloc_count,
            stats().alloc_bytes,
            stats().dealloc_count,
            stats().dealloc_bytes,
            stats().realloc_count,
            stats().peak_bytes,
            stats().bucket_le_16,
            stats().bucket_le_32,
            stats().bucket_le_48,
            stats().bucket_le_64,
            stats().bucket_le_128,
            stats().bucket_le_256,
            stats().bucket_gt_256,
        );
    }
}

#[cfg(feature = "log-big")] // the threshold only matters to the log-big eprintln
const BIG_ALLOC_LOG_THRESHOLD: usize = 1 << 20; // 1 MiB

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let sz = layout.size();
            ALLOC_COUNT.fetch_add(1, Relaxed);
            ALLOC_BYTES.fetch_add(sz as u64, Relaxed);
            record_bucket(sz);
            add_live(sz);
            #[cfg(feature = "log-big")]
            if sz >= BIG_ALLOC_LOG_THRESHOLD {
                eprintln!("alloc-probe: big alloc {} bytes", sz);
            }
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let sz = layout.size();
        DEALLOC_COUNT.fetch_add(1, Relaxed);
        DEALLOC_BYTES.fetch_add(sz as u64, Relaxed);
        LIVE_BYTES.fetch_sub(sz, Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            let old_sz = layout.size();
            REALLOC_COUNT.fetch_add(1, Relaxed);
            if new_size >= old_sz {
                ALLOC_BYTES.fetch_add((new_size - old_sz) as u64, Relaxed);
                add_live(new_size - old_sz);
            } else {
                DEALLOC_BYTES.fetch_add((old_sz - new_size) as u64, Relaxed);
                LIVE_BYTES.fetch_sub(old_sz - new_size, Relaxed);
            }
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            let sz = layout.size();
            ALLOC_COUNT.fetch_add(1, Relaxed);
            ALLOC_BYTES.fetch_add(sz as u64, Relaxed);
            record_bucket(sz);
            add_live(sz);
        }
        p
    }
}

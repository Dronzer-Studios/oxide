//! Diagnostic build only (`live-stats`): once a minute, appends what a chunk cost to
//! `oxide-live-stats.log` in the working directory, next to two fixed probes. If the probes slow
//! down with the chunks, the machine did; if work per chunk grows, the caches missed.

use oxide_chunkgen::deco_stats::{Counter, DECORATE, GENERATE, TERRAIN, UNPACK, WRITES};
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static CHUNKS: AtomicU64 = AtomicU64::new(0);
static USER: AtomicU64 = AtomicU64::new(0);
static KERNEL: AtomicU64 = AtomicU64::new(0);
static FAULTS: AtomicU64 = AtomicU64::new(0);
static WALL: AtomicU64 = AtomicU64::new(0);
static LAST: Mutex<Option<(Instant, [u64; 14])>> = Mutex::new(None);

/// This thread's (user, kernel) CPU microseconds and minor page faults.
fn usage() -> (u64, u64, u64) {
    let mut raw = [0i64; 18];
    extern "C" {
        fn getrusage(who: i32, usage: *mut i64) -> i32;
    }
    // SAFETY: `struct rusage` on 64-bit Linux is two timevals and 14 longs: 18 words. 1 is
    // RUSAGE_THREAD.
    unsafe { getrusage(1, raw.as_mut_ptr()) };
    let micros = |at: usize| (raw[at] * 1_000_000 + raw[at + 1]) as u64;
    (micros(0), micros(2), raw[8] as u64)
}

/// Nanoseconds per step of an arithmetic loop that touches no memory.
fn core_probe() -> f64 {
    let start = Instant::now();
    let mut x = 1u64;
    for i in 0..1_000_000u64 {
        x = std::hint::black_box(x.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ i);
    }
    std::hint::black_box(x);
    start.elapsed().as_nanos() as f64 / 1e6
}

/// Nanoseconds per read when every read depends on the last and misses the caches.
fn memory_probe() -> f64 {
    static NEXT: OnceLock<Vec<u32>> = OnceLock::new();
    const N: usize = 1 << 24;
    let next = NEXT.get_or_init(|| {
        (0..N as u64)
            .map(|i| ((i * 1_664_525 + 1_013_904_223) % N as u64) as u32)
            .collect()
    });
    let mut at = CHUNKS.load(Relaxed) as usize % N;
    let start = Instant::now();
    for _ in 0..50_000 {
        at = next[at] as usize;
    }
    std::hint::black_box(at);
    start.elapsed().as_nanos() as f64 / 5e4
}

pub fn measured<T>(work: impl FnOnce() -> T) -> T {
    let (start, before) = (Instant::now(), usage());
    let result = work();
    let after = usage();
    USER.fetch_add(after.0 - before.0, Relaxed);
    KERNEL.fetch_add(after.1 - before.1, Relaxed);
    FAULTS.fetch_add(after.2 - before.2, Relaxed);
    WALL.fetch_add(start.elapsed().as_micros() as u64, Relaxed);
    CHUNKS.fetch_add(1, Relaxed);
    if let Ok(mut last) = LAST.try_lock() {
        let (since, old) = *last.get_or_insert_with(|| (Instant::now(), totals()));
        if since.elapsed().as_secs() >= 60 {
            let new = totals();
            *last = Some((Instant::now(), new));
            drop(last);
            write(
                since.elapsed().as_secs_f64(),
                &std::array::from_fn(|i| new[i] - old[i]),
            );
        }
    }
    result
}

fn totals() -> [u64; 14] {
    let both = |c: &Counter| [c.calls.load(Relaxed), c.nanos.load(Relaxed)];
    let [gc, gn] = both(&GENERATE);
    let [dc, dn] = both(&DECORATE);
    let [uc, un] = both(&UNPACK);
    let load = |a: &AtomicU64| a.load(Relaxed);
    [
        load(&CHUNKS),
        load(&USER),
        load(&KERNEL),
        load(&FAULTS),
        load(&WALL),
        gc,
        gn,
        dc,
        dn,
        uc,
        un,
        load(&TERRAIN.waited.nanos),
        load(&WRITES.waited.nanos),
        load(&WRITES.computed.calls),
    ]
}

fn write(seconds: f64, d: &[u64; 14]) {
    let n = d[0].max(1) as f64;
    let each = |nanos: u64, calls: u64| nanos as f64 / 1e6 / calls.max(1) as f64;
    let mut line = String::new();
    let _ = writeln!(
        line,
        "{} chunks={} cps={:.1} user_ms={:.1} kernel_ms={:.1} wall_ms={:.1} faults={:.0} \
         terrain_per_chunk={:.2} terrain_ms={:.1} features_per_chunk={:.2} features_ms={:.1} \
         unpacks_per_chunk={:.1} unpack_ms={:.2} waited_ms={:.1} core_ns={:.2} memory_ns={:.0}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |t| t.as_secs()),
        d[0],
        d[0] as f64 / seconds,
        d[1] as f64 / 1e3 / n,
        d[2] as f64 / 1e3 / n,
        d[4] as f64 / 1e3 / n,
        d[3] as f64 / n,
        d[5] as f64 / n,
        each(d[6], d[5]),
        d[7] as f64 / n,
        each(d[8], d[7]),
        d[9] as f64 / n,
        each(d[10], d[9]),
        (d[11] + d[12]) as f64 / 1e6 / n,
        core_probe(),
        memory_probe(),
    );
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("oxide-live-stats.log");
    if let Ok(mut file) = file {
        let _ = file.write_all(line.as_bytes());
    }
}

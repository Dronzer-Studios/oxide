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

/// This thread's CPU time in nanoseconds: unlike the wall clock it stops while another thread has
/// the core.
fn thread_nanos() -> u64 {
    let mut raw = [0i64; 2];
    extern "C" {
        fn clock_gettime(clock: i32, time: *mut i64) -> i32;
    }
    // SAFETY: `struct timespec` on 64-bit Linux is two words. 3 is CLOCK_THREAD_CPUTIME_ID.
    unsafe { clock_gettime(3, raw.as_mut_ptr()) };
    (raw[0] * 1_000_000_000 + raw[1]) as u64
}

/// A 64 MiB cycle of dependent reads, on huge pages or on 4 KiB pages.
fn cycle(huge: bool) -> &'static mut [u32] {
    const N: usize = 1 << 24;
    const HUGE: usize = 2 << 20;
    extern "C" {
        fn madvise(at: *mut core::ffi::c_void, bytes: usize, advice: i32) -> i32;
    }
    let layout = std::alloc::Layout::from_size_align(N * 4, HUGE).expect("valid layout");
    // SAFETY: the block is `N` u32s, aligned for them, never freed, and written in full below
    // before any read. 14 and 15 are MADV_HUGEPAGE and MADV_NOHUGEPAGE.
    let next = unsafe {
        let at = std::alloc::alloc(layout);
        assert!(!at.is_null());
        madvise(at.cast(), N * 4, if huge { 14 } else { 15 });
        std::ptr::write_bytes(at, 0, N * 4);
        std::slice::from_raw_parts_mut(at.cast::<u32>(), N)
    };
    for (i, slot) in next.iter_mut().enumerate() {
        *slot = ((i as u64 * 1_664_525 + 1_013_904_223) % N as u64) as u32;
    }
    next
}

/// Every 20 seconds, busy or idle, logs what memory reads cost in this thread's own CPU time.
pub fn watch_memory() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("oxide-probe".into())
            .spawn(|| {
                let (small, huge) = (cycle(false), cycle(true));
                let about = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
                let about: Vec<&str> = about.lines().take(9).collect();
                if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open("oxide-live-stats.log") {
                    let thp = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled").unwrap_or_default();
                    let defrag = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/defrag").unwrap_or_default();
                    let _ = writeln!(file, "machine {} thp={} defrag={}", about.join("; ").replace('\t', ""), thp.trim(), defrag.trim());
                }
                let mut at = 1usize;
                let mut chunks = 0;
                loop {
                    let mut chase = |next: &[u32]| {
                        let start = thread_nanos();
                        for _ in 0..50_000 {
                            at = next[at] as usize;
                        }
                        std::hint::black_box(at);
                        (thread_nanos() - start) as f64 / 5e4
                    };
                    let (a, b) = (chase(small), chase(huge));
                    let start = thread_nanos();
                    core_probe();
                    let core = (thread_nanos() - start) as f64 / 1e6;
                    let now = CHUNKS.load(Relaxed);
                    let machine = machine();
                    let line = format!(
                        "probe {} chunks={} small_page_ns={a:.0} huge_page_ns={b:.0} core_cpu_ns={core:.2} {machine}\n",
                        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_secs()),
                        now - chunks,
                    );
                    chunks = now;
                    if let Ok(mut file) =
                        std::fs::OpenOptions::new().create(true).append(true).open("oxide-live-stats.log")
                    {
                        let _ = file.write_all(line.as_bytes());
                    }
                    std::thread::sleep(std::time::Duration::from_secs(20));
                }
            });
    });
}

/// What the machine itself says: CPU ticks since boot (user, system, idle and those the host gave
/// to somebody else), memory on huge pages, and pages the kernel had to move or scan.
fn machine() -> String {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let mut out = String::new();
    if let Some(cpu) = read("/proc/stat").lines().next() {
        let ticks: Vec<&str> = cpu.split_ascii_whitespace().skip(1).collect();
        for (name, at) in [
            ("user", 0),
            ("nice", 1),
            ("system", 2),
            ("idle", 3),
            ("iowait", 4),
            ("irq", 5),
            ("softirq", 6),
            ("steal", 7),
        ] {
            let _ = write!(out, "{name}={} ", ticks.get(at).unwrap_or(&"?"));
        }
    }
    let wanted = [
        "MemAvailable:",
        "AnonHugePages:",
        "SwapFree:",
        "numa_hint_faults",
        "pswpin",
        "thp_fault_alloc",
        "thp_fault_fallback",
        "thp_collapse_alloc",
        "balloon_inflate",
        "compact_stall",
    ];
    for path in ["/proc/meminfo", "/proc/vmstat"] {
        for line in read(path).lines() {
            let mut fields = line.split_ascii_whitespace();
            if let (Some(name), Some(value)) = (fields.next(), fields.next()) {
                if wanted.contains(&name) {
                    let _ = write!(out, "{}={value} ", name.trim_end_matches(':'));
                }
            }
        }
    }
    for what in ["cpu", "io", "memory"] {
        for line in read(&format!("/proc/pressure/{what}")).lines() {
            if let (Some(kind), Some(total)) = (line.split(' ').next(), line.split("total=").nth(1))
            {
                let _ = write!(out, "{what}_{kind}={total} ");
            }
        }
    }
    let (mut kind, mut sizes) = (0, [[0u64; 2]; 4]);
    for line in read("/proc/self/smaps").lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(first), Some(second)) = (fields.next(), fields.next()) else {
            continue;
        };
        if !first.ends_with(':') {
            let file = fields.nth(2).is_some_and(|inode| inode != "0");
            kind = match (second.contains('x'), file) {
                (false, false) => 0,
                (true, false) => 1,
                (true, true) => 2,
                (false, true) => 3,
            };
        } else if first == "Rss:" {
            sizes[kind][0] += second.parse::<u64>().unwrap_or(0);
        } else if first == "AnonHugePages:" {
            sizes[kind][1] += second.parse::<u64>().unwrap_or(0);
        }
    }
    for (name, [all, huge]) in ["data", "jit_code", "file_code", "file_data"]
        .iter()
        .zip(sizes)
    {
        let _ = write!(out, "{name}_mb={}/{} ", huge / 1024, all / 1024);
    }
    let _ = write!(
        out,
        "gathered={} refused={} reason={} ",
        crate::huge_pages::GATHERED.load(Relaxed),
        crate::huge_pages::REFUSED.load(Relaxed),
        crate::huge_pages::LAST_REFUSAL.load(Relaxed)
    );
    let _ = write!(out, "kernel={}", read("/proc/sys/kernel/osrelease").trim());
    out
}

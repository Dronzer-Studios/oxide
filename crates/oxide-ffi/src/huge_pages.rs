//! Asks Linux for 2 MiB pages under everything large this process keeps in memory: this library's
//! allocations and the Java heap alike. With 4 KiB pages, most reads of a chunk server's working
//! set also miss the TLB, and in a virtual machine each such miss walks two page tables.
//!
//! Program code misses it the same way, so the JVM's compiled code is advised too, and this
//! library's own code is moved from the file's pages onto huge ones when it loads.
//!
//! Contents never change, and a kernel without support leaves things as they were.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering::Relaxed};
use std::sync::Once;
use std::time::Duration;

const HUGE: usize = 2 << 20;
/// Smaller mappings are thread stacks and the like, which would only waste memory.
const WORTHWHILE: usize = 8 << 20;
/// Compiled code grows a little at a time, and all of it is worth having.
const WORTHWHILE_CODE: usize = HUGE;
const MADV_HUGEPAGE: i32 = 14;
/// Linux 6.1: gather a range onto huge pages now rather than whenever the kernel gets to it.
const MADV_COLLAPSE: i32 = 25;

extern "C" {
    fn madvise(at: *mut core::ffi::c_void, bytes: usize, advice: i32) -> i32;
}

/// The address range of a `/proc/self/smaps` header line, if it is private, writable and
/// anonymous, and whether it is executable: the JVM's compiled code.
fn anonymous(line: &str) -> Option<(usize, usize, bool)> {
    let mut fields = line.split_ascii_whitespace();
    let (from, to) = fields.next()?.split_once('-')?;
    let permissions = fields.next()?;
    let (_offset, _device, inode) = (fields.next()?, fields.next()?, fields.next()?);
    let plain = fields.next().is_none_or(|name| name == "[heap]");
    let code = permissions == "rwxp";
    if !(code || permissions == "rw-p") || inode != "0" || !plain {
        return None;
    }
    Some((
        usize::from_str_radix(from, 16).ok()?,
        usize::from_str_radix(to, 16).ok()?,
        code,
    ))
}

/// Calls that gathered a range, calls the kernel refused, and its last reason for refusing.
pub static GATHERED: AtomicUsize = AtomicUsize::new(0);
pub static REFUSED: AtomicUsize = AtomicUsize::new(0);
pub static LAST_REFUSAL: AtomicI32 = AtomicI32::new(0);

/// Gathers what `from..to` holds onto huge pages; parts never touched stay untouched. The kernel
/// gives up on a whole call at the first page it cannot move, so each huge page is its own call.
fn collapse(from: usize, to: usize) {
    const ENOMEM: i32 = 12;
    const EINVAL: i32 = 22;
    let mut short = 0;
    for at in (from..to).step_by(HUGE) {
        // SAFETY: like MADV_HUGEPAGE this changes neither contents nor protection; a thread that
        // touches a page while it is being moved waits for it.
        if unsafe { madvise(at as *mut _, HUGE, MADV_COLLAPSE) } == 0 {
            GATHERED.fetch_add(1, Relaxed);
            short = 0;
            continue;
        }
        let reason = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        // Nothing there yet, or no longer: not a refusal.
        if reason == EINVAL {
            continue;
        }
        REFUSED.fetch_add(1, Relaxed);
        LAST_REFUSAL.store(reason, Relaxed);
        // The machine is out of huge pages: asking on would only evict what others use.
        short = if reason == ENOMEM { short + 1 } else { 0 };
        if short >= 8 {
            return;
        }
    }
}

/// Small pages worth gathering in one mapping, in KiB. A server fills gigabytes of its heap before
/// this library loads, and the kernel by itself hardly ever goes back over those.
const WORTH_GATHERING: usize = 16 << 10;
const WORTH_GATHERING_CODE: usize = 2 << 10;

/// Advises every large anonymous mapping not yet advised, and returns how many bytes that was.
/// With `gather`, also moves what the mappings already hold onto huge pages.
fn advise_all(gather: bool) -> std::io::Result<usize> {
    let maps = std::fs::read_to_string("/proc/self/smaps")?;
    let (mut range, mut advised, mut small) = (None, 0, 0usize);
    let kib = |line: &str| -> usize {
        line.split_ascii_whitespace()
            .nth(1)
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    for line in maps.lines() {
        if let Some(flags) = line.strip_prefix("VmFlags:") {
            let Some((from, to, code)) = range.take() else {
                continue;
            };
            let has = |flag| flags.split_ascii_whitespace().any(|f| f == flag);
            // Somebody asked for small pages here.
            if has("nh") {
                continue;
            }
            // SAFETY: MADV_HUGEPAGE leaves the contents and protection of a mapping alone, so it
            // is sound on memory owned by others. If the range has been unmapped since it was
            // read, the call fails or advises whatever took its place, which is as harmless.
            if !has("hg") && unsafe { madvise(from as *mut _, to - from, MADV_HUGEPAGE) } == 0 {
                advised += to - from;
            }
            let least = if code {
                WORTH_GATHERING_CODE
            } else {
                WORTH_GATHERING
            };
            if gather && small >= least {
                collapse(from, to);
            }
        } else if let Some((from, to, code)) = anonymous(line) {
            let (from, to) = (from.next_multiple_of(HUGE), to & !(HUGE - 1));
            let least = if code { WORTHWHILE_CODE } else { WORTHWHILE };
            range = (to.saturating_sub(from) >= least).then_some((from, to, code));
            small = 0;
        } else if line.starts_with("Rss:") {
            small = kib(line);
        } else if line.starts_with("AnonHugePages:") {
            small = small.saturating_sub(kib(line));
        } else if line
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            range = None;
        }
    }
    Ok(advised)
}

/// The file mapping that holds `inside`, given `/proc/self/maps`, and the whole huge pages to put
/// its code on. Those reach past the code into the library's own inaccessible padding, where there
/// is any, and otherwise stop short of its ends.
#[cfg(target_os = "linux")]
fn own_code(maps: &str, inside: usize) -> Option<[(usize, usize); 2]> {
    let parsed: Vec<(usize, usize, &str)> = maps
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let (from, to) = fields.next()?.split_once('-')?;
            Some((
                usize::from_str_radix(from, 16).ok()?,
                usize::from_str_radix(to, 16).ok()?,
                fields.next()?,
            ))
        })
        .collect();
    let at = parsed
        .iter()
        .position(|(from, to, _)| (*from..*to).contains(&inside))?;
    let (from, to, permissions) = parsed[at];
    if permissions != "r-xp" {
        return None;
    }
    let (mut start, mut end) = (from.next_multiple_of(HUGE), to & !(HUGE - 1));
    let padding = |entry: Option<&(usize, usize, &str)>| {
        entry
            .filter(|(_, _, permissions)| *permissions == "---p")
            .map(|(from, to, _)| (*from, *to))
    };
    let below = at.checked_sub(1).and_then(|i| padding(parsed.get(i)));
    if below.is_some_and(|(low, high)| high == from && low <= from & !(HUGE - 1)) {
        start = from & !(HUGE - 1);
    }
    let above = padding(parsed.get(at + 1));
    if above.is_some_and(|(low, high)| low == to && high >= to.next_multiple_of(HUGE)) {
        end = to.next_multiple_of(HUGE);
    }
    (start < end).then_some([(from, to), (start, end)])
}

/// Replaces this library's code pages, which are the file's 4 KiB ones, with a copy on huge pages
/// at the same address. Returns how many bytes moved.
#[cfg(target_os = "linux")]
fn move_own_code() -> usize {
    use core::ffi::c_void;
    extern "C" {
        fn mmap(
            at: *mut c_void,
            bytes: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
        ) -> *mut c_void;
        fn mprotect(at: *mut c_void, bytes: usize, prot: i32) -> i32;
        fn munmap(at: *mut c_void, bytes: usize) -> i32;
        fn mremap(at: *mut c_void, old: usize, new: usize, flags: i32, ...) -> *mut c_void;
    }
    const READ_WRITE: i32 = 1 | 2;
    const READ_EXEC: i32 = 1 | 4;
    const PRIVATE_ANONYMOUS: i32 = 0x02 | 0x20;
    const MAYMOVE_FIXED: i32 = 1 | 2;
    let failed = usize::MAX as *mut c_void;
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return 0;
    };
    let Some([code, (from, to)]) = own_code(&maps, move_own_code as *const () as usize) else {
        return 0;
    };
    let bytes = to - from;
    // SAFETY: the copy is made in a fresh mapping of our own, with room to start on a huge page.
    // `mremap` then puts it in place of `from..to`, which is this library's code and padding of
    // its own that nothing may touch, and holds the very same code; the kernel swaps them under the lock that page faults take,
    // so a thread running that code carries on in the copy. Code is never written or unloaded.
    unsafe {
        let room = mmap(
            std::ptr::null_mut(),
            bytes + HUGE,
            READ_WRITE,
            PRIVATE_ANONYMOUS,
            -1,
            0,
        );
        if room == failed {
            return 0;
        }
        let copy = (room as usize).next_multiple_of(HUGE);
        madvise(copy as *mut _, bytes, MADV_HUGEPAGE);
        let (first, last) = (from.max(code.0), to.min(code.1));
        std::ptr::copy_nonoverlapping(
            first as *const u8,
            (copy + (first - from)) as *mut u8,
            last - first,
        );
        let moved = mprotect(copy as *mut _, bytes, READ_EXEC) == 0
            && mremap(
                copy as *mut _,
                bytes,
                bytes,
                MAYMOVE_FIXED,
                from as *mut c_void,
            ) != failed;
        let lead = copy - room as usize;
        if lead > 0 {
            munmap(room, lead);
        }
        if !moved {
            munmap(copy as *mut _, bytes);
        }
        if HUGE > lead {
            munmap((copy + bytes) as *mut _, HUGE - lead);
        }
        if moved {
            bytes
        } else {
            0
        }
    }
}

/// Starts advising, once per process: at once, often while the server starts, then each minute.
/// `OXIDE_HUGE_PAGES=0` turns it off.
pub fn start() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var("OXIDE_HUGE_PAGES").is_ok_and(|v| v == "0") {
            return;
        }
        #[cfg(target_os = "linux")]
        move_own_code();
        let _ = advise_all(false);
        let _ = std::thread::Builder::new()
            .name("oxide-pages".into())
            .spawn(|| {
                for round in 0u64.. {
                    std::thread::sleep(Duration::from_secs(if round < 60 { 2 } else { 60 }));
                    if advise_all(true).is_err() {
                        return;
                    }
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_private_writable_anonymous_mappings() {
        assert_eq!(
            anonymous("7f0000000000-7f0001000000 rw-p 00000000 00:00 0 "),
            Some((0x7f00_0000_0000, 0x7f00_0100_0000, false))
        );
        assert_eq!(
            anonymous("7f0000000000-7f0001000000 rwxp 00000000 00:00 0 "),
            Some((0x7f00_0000_0000, 0x7f00_0100_0000, true))
        );
        assert!(anonymous(
            "55d000000000-55d001000000 rw-p 00000000 00:00 0                  [heap]"
        )
        .is_some());
        assert!(anonymous("7f0000000000-7f0001000000 r-xp 00000000 08:01 42 /lib/x.so").is_none());
        assert!(anonymous("7ffc00000000-7ffc01000000 rw-p 00000000 00:00 0 [stack]").is_none());
        assert!(anonymous("Rss:                 512 kB").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_whole_huge_pages_of_the_code() {
        let maps = |padding: &str| {
            format!(
                "7f0000000000-7f0000100000 {padding} 00000000 08:01 42 /x.so\n\
                 7f0000100000-7f0000900000 r-xp 00100000 08:01 42 /x.so\n\
                 7f0000900000-7f0000a00000 {padding} 00000000 08:01 42 /x.so\n"
            )
        };
        let code = (0x7f00_0010_0000, 0x7f00_0090_0000);
        assert_eq!(
            own_code(&maps("r--p"), 0x7f00_0050_0000),
            Some([code, (0x7f00_0020_0000, 0x7f00_0080_0000)])
        );
        assert_eq!(
            own_code(&maps("---p"), 0x7f00_0050_0000),
            Some([code, (0x7f00_0000_0000, 0x7f00_00a0_0000)])
        );
        assert_eq!(own_code(&maps("r--p"), 0x7f00_0000_1000), None);
        assert_eq!(own_code(&maps("r--p"), 0x7f00_00a0_0000), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn code_still_runs_once_moved() {
        let work = || (0..1000u64).map(|i| format!("{i:x}").len()).sum::<usize>();
        let before = work();
        std::thread::scope(|scope| {
            let busy: Vec<_> = (0..2)
                .map(|_| scope.spawn(|| (0..200).all(|_| work() == before)))
                .collect();
            move_own_code();
            assert!(busy.into_iter().all(|thread| thread.join().unwrap()));
        });
        assert_eq!(work(), before);
    }

    #[test]
    fn keeps_contents() {
        let mut block = vec![7u8; 32 << 20];
        block[12345] = 9;
        advise_all(false).expect("smaps is readable");
        advise_all(true).expect("smaps is readable");
        assert_eq!(block[12345], 9);
        assert_eq!(block.iter().filter(|&&b| b == 7).count(), (32 << 20) - 1);
    }
}

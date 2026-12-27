//! Asks Linux for 2 MiB pages under everything large this process keeps in memory: this library's
//! allocations and the Java heap alike. With 4 KiB pages, most reads of a chunk server's working
//! set also miss the TLB, and in a virtual machine each such miss walks two page tables.
//!
//! It is only advice. Contents never change, and a kernel without support ignores it.

use std::sync::Once;
use std::time::Duration;

const HUGE: usize = 2 << 20;
/// Smaller mappings are thread stacks and the like, which would only waste memory.
const WORTHWHILE: usize = 8 << 20;
const MADV_HUGEPAGE: i32 = 14;

extern "C" {
    fn madvise(at: *mut core::ffi::c_void, bytes: usize, advice: i32) -> i32;
}

/// The address range of a `/proc/self/smaps` header line, if it is private, writable and anonymous.
fn anonymous(line: &str) -> Option<(usize, usize)> {
    let mut fields = line.split_ascii_whitespace();
    let (from, to) = fields.next()?.split_once('-')?;
    let permissions = fields.next()?;
    let (_offset, _device, inode) = (fields.next()?, fields.next()?, fields.next()?);
    let plain = fields.next().is_none_or(|name| name == "[heap]");
    if permissions != "rw-p" || inode != "0" || !plain {
        return None;
    }
    Some((
        usize::from_str_radix(from, 16).ok()?,
        usize::from_str_radix(to, 16).ok()?,
    ))
}

/// Advises every large anonymous mapping not yet advised, and returns how many bytes that was.
fn advise_all() -> std::io::Result<usize> {
    let maps = std::fs::read_to_string("/proc/self/smaps")?;
    let (mut range, mut advised) = (None, 0);
    for line in maps.lines() {
        if let Some(flags) = line.strip_prefix("VmFlags:") {
            let Some((from, to)) = range.take() else {
                continue;
            };
            // hg: already advised. nh: somebody asked for small pages here.
            if flags
                .split_ascii_whitespace()
                .any(|f| f == "hg" || f == "nh")
            {
                continue;
            }
            // SAFETY: MADV_HUGEPAGE leaves the contents and protection of a mapping alone, so it
            // is sound on memory owned by others. If the range has been unmapped since it was
            // read, the call fails or advises whatever took its place, which is as harmless.
            if unsafe { madvise(from as *mut _, to - from, MADV_HUGEPAGE) } == 0 {
                advised += to - from;
            }
        } else if let Some((from, to)) = anonymous(line) {
            let (from, to) = (from.next_multiple_of(HUGE), to & !(HUGE - 1));
            range = (to.saturating_sub(from) >= WORTHWHILE).then_some((from, to));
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

/// Starts advising, once per process: at once, often while the server starts, then each minute.
/// `OXIDE_HUGE_PAGES=0` turns it off.
pub fn start() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var("OXIDE_HUGE_PAGES").is_ok_and(|v| v == "0") {
            return;
        }
        let _ = advise_all();
        let _ = std::thread::Builder::new()
            .name("oxide-pages".into())
            .spawn(|| {
                for round in 0u64.. {
                    std::thread::sleep(Duration::from_secs(if round < 60 { 2 } else { 60 }));
                    if advise_all().is_err() {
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
            Some((0x7f00_0000_0000, 0x7f00_0100_0000))
        );
        assert!(anonymous(
            "55d000000000-55d001000000 rw-p 00000000 00:00 0                  [heap]"
        )
        .is_some());
        assert!(anonymous("7f0000000000-7f0001000000 r-xp 00000000 08:01 42 /lib/x.so").is_none());
        assert!(anonymous("7ffc00000000-7ffc01000000 rw-p 00000000 00:00 0 [stack]").is_none());
        assert!(anonymous("Rss:                 512 kB").is_none());
    }

    #[test]
    fn keeps_contents() {
        let mut block = vec![7u8; 32 << 20];
        block[12345] = 9;
        advise_all().expect("smaps is readable");
        assert_eq!(block[12345], 9);
        assert_eq!(block.iter().filter(|&&b| b == 7).count(), (32 << 20) - 1);
    }
}

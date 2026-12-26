//! Decorated chunk throughput for the request pattern of a live server: several players flying
//! apart, each asking for one column of chunks after another, their requests interleaved.
//!
//!   live_frontiers <datapack> <old|new> [players] [steps] [threads] [seed]
//!
//! `old` leaves out the packed terrain behind the decoration cache. The digest covers every
//! block and biome in request order and must be the same for both. Build with
//! `--features deco-stats` for the terrain counts.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Chunks each player's front is wide: a view distance of 10.
const WIDTH: i32 = 21;

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let number = |i: usize, default: i64| args.get(i).map_or(default, |s| s.parse().unwrap());
    let (players, steps) = (number(3, 4) as i32, number(4, 6) as i32);
    let (threads, seed) = (number(5, 2) as usize, number(6, 12345));
    let mut handle =
        oxide_ffi::OxideGeneratorHandle::open(Path::new(&args[1]), "minecraft:overworld", seed)
            .expect("open");
    handle.set_decoration(true).expect("decoration");
    if args[2] == "old" {
        handle.resize_decoration_cache(256, 1024);
    }

    let mut requests = Vec::new();
    for step in 0..steps {
        for across in 0..WIDTH {
            for player in 0..players {
                requests.push((player * 400 + step, player * 400 + across));
            }
        }
    }
    let (blocks_len, biomes_len) = (handle.block_buffer_len(), handle.biome_buffer_len());
    let next = AtomicUsize::new(0);
    let chunks = Mutex::new(vec![Vec::new(); requests.len()]);
    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let (mut blocks, mut biomes) = (vec![0u16; blocks_len], vec![0u16; biomes_len]);
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(x, z)) = requests.get(index) else {
                        break;
                    };
                    handle
                        .generate_chunk(x, z, &mut blocks, &mut biomes)
                        .unwrap();
                    chunks.lock().unwrap()[index] = blocks.iter().chain(&biomes).copied().collect();
                }
            });
        }
    });
    let seconds = start.elapsed().as_secs_f64();

    // Palette numbers follow the order states were first seen, which threads race for, so the
    // digest goes by name.
    // SAFETY: the pointers are NUL-terminated names owned by the locked palettes.
    let name = |pointer| unsafe { std::ffi::CStr::from_ptr(pointer) }.to_bytes();
    let palette = handle.block_palette().read().unwrap();
    let block_names: Vec<u64> = (0..palette.len())
        .map(|i| fnv(FNV_START, name(palette.name_ptr(i))))
        .collect();
    let palette = handle.biome_palette().read().unwrap();
    let biome_names: Vec<u64> = (0..palette.len())
        .map(|i| fnv(FNV_START, name(palette.name_ptr(i))))
        .collect();
    let mut digest = FNV_START;
    for chunk in chunks.lock().unwrap().iter() {
        for (i, &entry) in chunk.iter().enumerate() {
            let names = if i < blocks_len {
                &block_names
            } else {
                &biome_names
            };
            digest = fnv(digest, &names[entry as usize].to_le_bytes());
        }
    }
    println!(
        "LIVE cache={} players={players} chunks={} threads={threads} secs={seconds:.2} cps={:.1} ms_per_chunk_core={:.2} digest={digest:016x}",
        args[2],
        requests.len(),
        requests.len() as f64 / seconds,
        seconds * 1000.0 * threads as f64 / requests.len() as f64,
    );
    if cfg!(feature = "deco-stats") {
        print!(
            "{}",
            oxide_chunkgen::deco_stats::report(requests.len() as u64)
        );
    }
}

fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

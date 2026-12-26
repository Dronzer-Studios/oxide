//! Relights a world the server saved and compares every cell with the light the server stored.
//!
//! `saved_world <region dir> <light_facts.tsv> [nosky] [min section, default -4] [sections, default 24]`

use std::collections::{BTreeMap, HashMap};

use oxide_light::{parse_facts, Blocks, Kind, LightWorld, Section};
use serde::Deserialize;

#[derive(Deserialize)]
struct Chunk {
    #[serde(rename = "xPos")]
    x: i32,
    #[serde(rename = "zPos")]
    z: i32,
    #[serde(rename = "Status")]
    status: String,
    #[serde(rename = "starlight.light_version", default)]
    light_version: i32,
    sections: Vec<Sec>,
}
#[derive(Deserialize)]
struct Sec {
    #[serde(rename = "Y")]
    y: i8,
    #[serde(default)]
    block_states: Option<States>,
    #[serde(rename = "BlockLight")]
    block: Option<fastnbt::ByteArray>,
    #[serde(rename = "SkyLight")]
    sky: Option<fastnbt::ByteArray>,
    #[serde(rename = "starlight.blocklight_state", default)]
    block_state: i32,
    #[serde(rename = "starlight.skylight_state", default)]
    sky_state: i32,
}
#[derive(Deserialize)]
struct States {
    palette: Vec<Entry>,
    data: Option<fastnbt::LongArray>,
}
#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Properties", default)]
    properties: BTreeMap<String, String>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sky = !args.iter().any(|a| a == "nosky");
    let nums: Vec<i32> = args[2..].iter().filter_map(|a| a.parse().ok()).collect();
    let (min, count) = (
        nums.first().copied().unwrap_or(-4),
        nums.get(1).copied().unwrap_or(24),
    );
    let (table, ids) = parse_facts(&std::fs::read_to_string(&args[1]).unwrap()).unwrap();
    let air = ids["minecraft:air"];
    let mut world = LightWorld::new(table);
    let mut saved: HashMap<(i32, i32), Vec<Sec>> = HashMap::new();
    for file in std::fs::read_dir(&args[0]).unwrap() {
        let path = file.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let part: Vec<i32> = name.split('.').filter_map(|p| p.parse().ok()).collect();
        if !name.ends_with(".mca")
            || part.len() != 2
            || std::fs::metadata(&path).unwrap().len() == 0
        {
            continue;
        }
        for i in 0..1024 {
            let pos = oxide_core::ChunkPos::new(part[0] * 32 + i % 32, part[1] * 32 + i / 32);
            let Some(bytes) = oxide_anvil::region::read_chunk(&path, &pos).unwrap() else {
                continue;
            };
            let chunk: Chunk = fastnbt::from_bytes(&bytes).unwrap();
            let lit =
                ["minecraft:light", "minecraft:spawn", "minecraft:full"].contains(&&*chunk.status);
            if !lit || chunk.light_version == 0 {
                continue;
            }
            let mut sections = vec![Section::Uniform(air); count as usize];
            for sec in &chunk.sections {
                let Some(states) = &sec.block_states else {
                    continue;
                };
                let palette: Vec<u16> = states
                    .palette
                    .iter()
                    .map(|e| {
                        let props: Vec<String> = e
                            .properties
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect();
                        let key = if props.is_empty() {
                            e.name.clone()
                        } else {
                            format!("{}[{}]", e.name, props.join(","))
                        };
                        *ids.get(&key)
                            .unwrap_or_else(|| panic!("unknown state {key}"))
                    })
                    .collect();
                sections[(i32::from(sec.y) - min) as usize] = match &states.data {
                    None => Section::Uniform(palette[0]),
                    Some(data) => {
                        let bits =
                            (usize::BITS - (palette.len() - 1).leading_zeros()).max(4) as usize;
                        let per = 64 / bits;
                        Section::Cells(Box::new(std::array::from_fn(|i| {
                            palette[((data[i / per] as u64 >> (i % per * bits)) & ((1 << bits) - 1))
                                as usize]
                        })))
                    }
                };
            }
            world.insert(chunk.x, chunk.z, Blocks { sections, air });
            saved.insert((chunk.x, chunk.z), chunk.sections);
        }
    }
    let mut order: Vec<_> = saved.keys().copied().collect();
    order.sort_unstable();
    let started = std::time::Instant::now();
    for &(x, z) in &order {
        world.light(x, z, sky);
    }
    let secs = started.elapsed().as_secs_f64();
    println!(
        "lit {} chunks in {secs:.2}s = {:.3} ms each on one thread",
        order.len(),
        secs * 1000.0 / order.len() as f64
    );

    // The server's states: 0 null (nothing stored), 1 all zero, 2 stored, 3 stored but hidden.
    for kind in [Kind::Block, Kind::Sky] {
        if kind == Kind::Sky && !sky {
            continue;
        }
        let mut partial = 0u64; // stored neither dark nor full: the cells that test spreading
        let (mut cells, mut wrong, mut bad_chunks, mut unstored) = (0u64, 0u64, 0, 0);
        let mut examples = Vec::new();
        for &(x, z) in &order {
            let layer = world.layer(x, z, kind).unwrap();
            let mut bad = 0;
            for sec in &saved[&(x, z)] {
                let (state, data) = match kind {
                    Kind::Block => (sec.block_state, &sec.block),
                    Kind::Sky => (sec.sky_state, &sec.sky),
                };
                let ours = layer.nibbles((i32::from(sec.y) - min + 1) as usize);
                let theirs: [u8; 2048] = match (state, data) {
                    (1, _) => [0; 2048],
                    (2 | 3, Some(d)) => std::array::from_fn(|i| d[i] as u8),
                    _ => {
                        unstored += 1;
                        // Absent block light reads as dark. Absent sky light depends on what is
                        // above it, so it is only counted.
                        if kind == Kind::Sky || ours.iter().all(|&b| b == 0) {
                            continue;
                        }
                        [0; 2048]
                    }
                };
                cells += 4096;
                for i in 0..4096usize {
                    let (a, b) = (
                        ours[i / 2] >> (i % 2 * 4) & 15,
                        theirs[i / 2] >> (i % 2 * 4) & 15,
                    );
                    partial += u64::from(b > 0 && b < 15);
                    if a != b {
                        bad += 1;
                        if examples.len() < 8 {
                            examples.push(format!(
                                "{} {} {}: ours {a}, server {b}, stored state {state}",
                                x * 16 + (i & 15) as i32,
                                i32::from(sec.y) * 16 + (i >> 8) as i32,
                                z * 16 + (i >> 4 & 15) as i32
                            ));
                        }
                    }
                }
            }
            wrong += bad;
            bad_chunks += u32::from(bad > 0);
        }
        println!("{kind:?}: {cells} cells compared ({partial} part-lit), {wrong} differ, in {bad_chunks} chunks; {unstored} sections not stored");
        for e in examples {
            println!("   {e}");
        }
    }
}

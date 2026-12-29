//! The engine against a direct relaxation of vanilla's rule over random worlds, lighting chunks in
//! random orders: the result must be the fixed point whatever the order.

use oxide_light::{Blocks, Kind, LightTable, LightWorld, Props, Section};

const SIDE: usize = 4; // chunks
const SECTIONS: usize = 3;

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }
}

/// Air, stone, water, leaves, a lamp, a bottom slab, a top slab, a glowing half-wall.
fn table() -> LightTable {
    let mut low = [0u64; 4];
    let mut high = [0u64; 4];
    for u in 0..16usize {
        for v in 0..16usize {
            let bit = u * 16 + v;
            // On the four side faces one of the two axes is y; use v so both slabs share it.
            if v < 8 {
                low[bit >> 6] |= 1 << (bit & 63)
            } else {
                high[bit >> 6] |= 1 << (bit & 63)
            }
        }
    }
    let plain = |emission, dampening| Props {
        emission,
        dampening,
        ..Props::default()
    };
    let shaped = |emission, faces| Props {
        emission,
        dampening: 0,
        shaped: true,
        faces,
    };
    LightTable::new(
        vec![
            plain(0, 0),
            plain(0, 15),
            plain(0, 1),
            plain(0, 3),
            plain(15, 0),
            shaped(0, [1, 0, 2, 2, 2, 2]),
            shaped(0, [0, 1, 3, 3, 3, 3]),
            shaped(9, [2, 3, 1, 0, 2, 3]),
        ],
        vec![[0; 4], [u64::MAX; 4], low, high],
    )
}

fn relax(world: &[u16], table: &LightTable, kind: Kind) -> Vec<u8> {
    let (w, h) = (SIDE * 16, (SECTIONS + 2) * 16);
    let at = |x: usize, y: usize, z: usize| (y * w + z) * w + x;
    let mut light = vec![0u8; w * w * h];
    const STEP: [(i32, i32, i32); 6] = [
        (0, -1, 0),
        (0, 1, 0),
        (0, 0, -1),
        (0, 0, 1),
        (-1, 0, 0),
        (1, 0, 0),
    ];
    loop {
        let mut changed = false;
        for y in (0..h).rev() {
            for z in 0..w {
                for x in 0..w {
                    let here = table.get(world[at(x, y, z)]);
                    let mut best = if kind == Kind::Block {
                        here.emission
                    } else {
                        0
                    };
                    if kind == Kind::Sky && y == h - 1 {
                        best = 15;
                    }
                    for (dir, s) in STEP.iter().enumerate() {
                        let (nx, ny, nz) = (x as i32 + s.0, y as i32 + s.1, z as i32 + s.2);
                        if !(0..w as i32).contains(&nx)
                            || !(0..w as i32).contains(&nz)
                            || !(0..h as i32).contains(&ny)
                        {
                            continue;
                        }
                        let n = at(nx as usize, ny as usize, nz as usize);
                        let from = table.get(world[n]);
                        let a = if from.shaped { from.faces[dir ^ 1] } else { 0 };
                        let b = if here.shaped { here.faces[dir] } else { 0 };
                        if table.occludes(a, b) {
                            continue;
                        }
                        let straight_down =
                            kind == Kind::Sky && dir == 1 && light[n] == 15 && here.dampening == 0;
                        let cost = if straight_down {
                            0
                        } else {
                            here.dampening.max(1)
                        };
                        best = best.max(light[n].saturating_sub(cost));
                    }
                    if best > light[at(x, y, z)] {
                        light[at(x, y, z)] = best;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return light;
        }
    }
}

#[test]
fn matches_the_fixed_point_in_any_order() {
    let table = table();
    let (w, h) = (SIDE * 16, (SECTIONS + 2) * 16);
    for seed in 1..=12u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let density = [2, 6, 20, 60][seed as usize % 4];
        // Solid-ish worlds, open worlds, and layers with holes in them.
        let mut world = vec![0u16; w * w * h];
        for y in 16..h - 16 {
            for i in 0..w * w {
                let floor = y % 12 == 0 && rng.below(40) != 0;
                world[y * w * w + i] = if floor {
                    1
                } else if rng.below(density) == 0 {
                    [1, 2, 3, 5, 6, 1, 2, 3, 5, 6, 7, 1][rng.below(12)]
                } else if rng.below(900) == 0 {
                    4
                } else {
                    0
                };
            }
            if seed % 3 == 0 && y >= 48 {
                world[y * w * w..(y + 1) * w * w].fill(0);
            }
        }
        let mut lit = LightWorld::new(table.clone());
        for cz in 0..SIDE {
            for cx in 0..SIDE {
                let sections = (0..SECTIONS)
                    .map(|s| {
                        let cells: Vec<u16> = (0..4096)
                            .map(|i| {
                                let (x, y, z) = (
                                    cx * 16 + (i & 15),
                                    (s + 1) * 16 + (i >> 8),
                                    cz * 16 + (i >> 4 & 15),
                                );
                                world[(y * w + z) * w + x]
                            })
                            .collect();
                        if cells.iter().all(|&c| c == cells[0]) {
                            Section::Uniform(cells[0])
                        } else {
                            Section::Cells(cells.into_boxed_slice().try_into().unwrap())
                        }
                    })
                    .collect();
                lit.insert(cx as i32, cz as i32, Blocks { sections, air: 0 });
            }
        }
        let mut order: Vec<usize> = (0..SIDE * SIDE).collect();
        for i in (1..order.len()).rev() {
            order.swap(i, rng.below(i + 1));
        }
        for &c in &order {
            lit.light((c % SIDE) as i32, (c / SIDE) as i32, true);
        }
        for kind in [Kind::Block, Kind::Sky] {
            let expected = relax(&world, &table, kind);
            for y in 0..h {
                for z in 0..w {
                    for x in 0..w {
                        let got = lit
                            .layer((x >> 4) as i32, (z >> 4) as i32, kind)
                            .unwrap()
                            .get(x & 15, y, z & 15);
                        assert_eq!(
                            got,
                            expected[(y * w + z) * w + x],
                            "seed {seed} {kind:?} at {x} {y} {z}"
                        );
                    }
                }
            }
        }
    }
}

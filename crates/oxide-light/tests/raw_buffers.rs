//! `light_raw` over the server's packed buffers against `LightWorld` over the same chunks.

use oxide_light::raw::{light, light_raw, Request, BLOCK_INTS};
use oxide_light::{Blocks, Kind, LightTable, LightWorld, Props, Section};

const SECTIONS: usize = 3;
const LAYERS: usize = SECTIONS + 2;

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

/// One section in every form the server stores: uniform, a 4 to 8 bit palette, or bare states.
fn pack(
    cells: &[u16; 4096],
    rng: &mut Rng,
    states: &mut Vec<u16>,
    words: &mut Vec<u64>,
) -> [i32; 4] {
    if cells.iter().all(|c| *c == cells[0]) {
        return [cells[0] as i32, 0, 0, 0];
    }
    let palette: Vec<u16> = if rng.below(4) == 0 {
        vec![]
    } else {
        vec![3, 0, 7, 1, 6, 2, 5, 4]
    };
    let bits = if palette.is_empty() {
        3
    } else {
        4 + rng.below(5)
    };
    let info = [
        states.len() as i32,
        palette.len() as i32,
        words.len() as i32,
        bits as i32,
    ];
    let per = 64 / bits;
    for run in cells.chunks(per) {
        words.push(run.iter().enumerate().fold(0, |word, (i, state)| {
            let entry = palette
                .iter()
                .position(|p| p == state)
                .unwrap_or(*state as usize);
            word | (entry as u64) << (i * bits)
        }));
    }
    states.extend(palette);
    info
}

#[test]
fn raw_buffers_give_the_same_light() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for round in 0..24 {
        let sky = round % 2 == 0;
        let kind = if sky { Kind::Sky } else { Kind::Block };
        let (mut blocks, mut states, mut words) = (vec![], vec![], vec![]);
        let mut world = LightWorld::new(table());
        for c in 0..9 {
            let mut sections = Vec::new();
            for s in 0..SECTIONS {
                let fill = [0, 1, 0][rng.below(3)];
                let odds = if s == 2 && rng.below(2) == 0 {
                    0
                } else {
                    1 + rng.below(40)
                };
                let mut cells = Box::new([fill; 4096]);
                for cell in cells.iter_mut() {
                    if rng.below(100) < odds {
                        *cell = rng.below(8) as u16;
                    }
                }
                blocks.extend(pack(&cells, &mut rng, &mut states, &mut words));
                sections.push(Section::Cells(cells));
            }
            world.insert(c % 3, c / 3, Blocks { sections, air: 0 });
        }
        assert_eq!(blocks.len(), 9 * SECTIONS * BLOCK_INTS);
        for c in 0..9 {
            if c != 4 && rng.below(4) > 0 {
                world.light(c % 3, c / 3, sky);
            }
        }
        let mut codes = vec![light::DARK; 9 * LAYERS];
        let mut nibbles = vec![0u8; 9 * LAYERS * 2048];
        for c in (0..9).filter(|c| *c != 4) {
            for s in 0..LAYERS {
                let at = c * LAYERS + s;
                codes[at] = match world.layer(c as i32 % 3, c as i32 / 3, kind) {
                    None => light::UNLIT,
                    Some(l) if l.uniform(s) == Some(0) => light::DARK,
                    Some(l) => {
                        nibbles[at * 2048..][..2048].copy_from_slice(&l.nibbles(s));
                        light::DATA
                    }
                };
            }
        }
        light_raw(
            &table(),
            Request {
                kind,
                sections: SECTIONS,
                air: 0,
                blocks: &blocks,
                states: &states,
                words: &words,
                light: &mut codes,
                nibbles: &mut nibbles,
            },
        )
        .expect("lit");
        world.light(1, 1, sky);
        for c in 0..9 {
            let Some(want) = world.layer(c as i32 % 3, c as i32 / 3, kind) else {
                assert!(codes[c * LAYERS..][..LAYERS]
                    .iter()
                    .all(|c| *c == light::UNLIT));
                continue;
            };
            for s in 0..LAYERS {
                let at = c * LAYERS + s;
                let got = match codes[at] {
                    light::DARK => [0; 2048],
                    light::FULL => [0xff; 2048],
                    _ => nibbles[at * 2048..][..2048].try_into().unwrap(),
                };
                assert!(
                    got == want.nibbles(s),
                    "round {round} chunk {c} section {s}"
                );
            }
        }
    }
}

#[test]
fn light_that_would_enter_an_absent_section_is_refused() {
    let table = table();
    // A lamp (4) filling the top block section, under a light section the server does not keep.
    let mut blocks = vec![0, 0, 0, -1].repeat(9 * SECTIONS);
    for s in 0..SECTIONS {
        blocks[(4 * SECTIONS + s) * BLOCK_INTS..][..BLOCK_INTS].copy_from_slice(&[
            if s == 2 { 4 } else { 0 },
            0,
            0,
            0,
        ]);
    }
    let mut run = |top: i32| {
        let mut codes = vec![light::UNLIT; 9 * LAYERS];
        codes[4 * LAYERS..][..LAYERS].fill(light::DARK);
        codes[4 * LAYERS + 4] = top;
        let mut nibbles = vec![0u8; 9 * LAYERS * 2048];
        light_raw(
            &table,
            Request {
                kind: Kind::Block,
                sections: SECTIONS,
                air: 0,
                blocks: &blocks,
                states: &[],
                words: &[],
                light: &mut codes,
                nibbles: &mut nibbles,
            },
        )
    };
    assert!(run(light::DARK).is_some());
    assert!(run(light::ABSENT).is_none());
}

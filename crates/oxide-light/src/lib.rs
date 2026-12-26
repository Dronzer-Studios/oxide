//! Block light and sky light for freshly generated chunks.
//!
//! Vanilla's light is a fixed point: each cell holds the most light any neighbour can hand it, less
//! `max(1, dampening)`, unless the two faces between them close the gap. That value does not depend
//! on the order cells or chunks are lit in, so this need not copy the server's queues to match it.
//!
//! Chunks are lit one at a time, as the server does: lighting one fills it, spreads into the lit
//! neighbours, and takes in what they spread back. Unlit neighbours are left alone; they take the
//! light in when their own turn comes. Light only ever rises here, which is enough for new chunks.
//! Later block changes stay with the server's engine.

mod table;

use ahash::AHashMap;
pub use table::{parse_facts, LightTable, Props};

const CELLS: usize = 4096;
/// Down, up, north, south, west, east: vanilla's `Direction` order, so `d ^ 1` is the opposite.
const STEP: [(i32, i32, i32); 6] = [
    (0, -1, 0),
    (0, 1, 0),
    (0, 0, -1),
    (0, 0, 1),
    (-1, 0, 0),
    (1, 0, 0),
];
const DOWN: usize = 0;
const ALL: u32 = 0b11_1111;

/// 16x16x16 state ids, entry `(y*16+z)*16+x`.
#[derive(Clone, Debug)]
pub enum Section {
    Uniform(u16),
    Cells(Box<[u16; CELLS]>),
}

impl Section {
    #[inline]
    fn get(&self, cell: usize) -> u16 {
        match self {
            Self::Uniform(state) => *state,
            Self::Cells(cells) => cells[cell],
        }
    }
}

/// A chunk's blocks, bottom section first.
#[derive(Clone, Debug)]
pub struct Blocks {
    pub sections: Vec<Section>,
    /// The id of air, which fills the light-only sections above and below the world.
    pub air: u16,
}

/// One kind of light for one chunk. It has a section more than the blocks at each end, as vanilla's
/// does: `sections[0]` lies below the world.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    sections: Vec<LightSection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LightSection {
    Uniform(u8),
    Cells(Box<[u8; CELLS]>),
}

impl Layer {
    fn dark(block_sections: usize) -> Self {
        Self {
            sections: vec![LightSection::Uniform(0); block_sections + 2],
        }
    }

    /// `y` counts from the bottom of the light-only section below the world.
    #[inline]
    #[must_use]
    pub fn get(&self, x: usize, y: usize, z: usize) -> u8 {
        match &self.sections[y >> 4] {
            LightSection::Uniform(level) => *level,
            LightSection::Cells(cells) => cells[cell(x, y, z)],
        }
    }

    #[inline]
    fn set(&mut self, x: usize, y: usize, z: usize, level: u8) {
        self.cells(y >> 4)[cell(x, y, z)] = level;
    }

    #[inline]
    fn cells(&mut self, section: usize) -> &mut [u8; CELLS] {
        let s = &mut self.sections[section];
        if let LightSection::Uniform(level) = *s {
            *s = LightSection::Cells(Box::new([level; CELLS]));
        }
        match s {
            LightSection::Cells(cells) => cells,
            LightSection::Uniform(_) => unreachable!(),
        }
    }

    #[must_use]
    pub fn section_count(&self) -> usize {
        self.sections.len()
    }

    /// The level a whole section shares, if it was never written cell by cell.
    #[must_use]
    pub fn uniform(&self, section: usize) -> Option<u8> {
        match self.sections[section] {
            LightSection::Uniform(level) => Some(level),
            LightSection::Cells(_) => None,
        }
    }

    /// A section as vanilla stores it: 4 bits a cell, the even cell in the low half.
    #[must_use]
    pub fn nibbles(&self, section: usize) -> [u8; CELLS / 2] {
        match &self.sections[section] {
            LightSection::Uniform(level) => [level * 0x11; CELLS / 2],
            LightSection::Cells(cells) => {
                std::array::from_fn(|i| cells[i * 2] | cells[i * 2 + 1] << 4)
            }
        }
    }
}

#[inline]
const fn cell(x: usize, y: usize, z: usize) -> usize {
    (y & 15) << 8 | (z & 15) << 4 | (x & 15)
}

/// Light still to spread, by level. Taking the brightest first settles each cell once.
#[derive(Default)]
struct Queue {
    levels: [Vec<u32>; 16],
}

impl Queue {
    /// `x` and `z` are window coordinates, 0 to 47; `dirs` are the ways it may still spread.
    #[inline]
    fn push(&mut self, x: usize, y: usize, z: usize, level: u8, dirs: u32) {
        self.levels[level as usize].push((x | z << 6 | y << 12) as u32 | dirs << 26);
    }
}

/// A chunk and its eight neighbours, at `z * 3 + x`. Neighbours that are missing, or have no light
/// of this kind yet, are `None`.
struct Window<'a> {
    table: &'a LightTable,
    blocks: [Option<&'a Blocks>; 9],
    light: [Option<&'a mut Layer>; 9],
    height: usize,
}

impl Window<'_> {
    /// The state at a cell of a chunk that is present.
    #[inline]
    fn state(&self, x: usize, y: usize, z: usize) -> u16 {
        let blocks = self.blocks[(z >> 4) * 3 + (x >> 4)].expect("lit chunk has blocks");
        match (y >> 4).checked_sub(1).and_then(|s| blocks.sections.get(s)) {
            Some(section) => section.get(cell(x, y, z)),
            None => blocks.air,
        }
    }

    /// Whether the faces between a cell and its neighbour in direction `dir` close the gap.
    #[inline]
    fn blocked(&self, from: &Props, to: &Props, dir: usize) -> bool {
        if !from.shaped && !to.shaped {
            return false;
        }
        let a = if from.shaped { from.faces[dir] } else { 0 };
        let b = if to.shaped { to.faces[dir ^ 1] } else { 0 };
        self.table.occludes(a, b)
    }

    fn spread(&mut self, queue: &mut Queue) {
        for level in (2..16u8).rev() {
            // Spreading only ever queues dimmer light, so this list cannot grow under us.
            let mut list = std::mem::take(&mut queue.levels[level as usize]);
            for entry in list.drain(..) {
                let (x, z) = ((entry & 63) as usize, (entry >> 6 & 63) as usize);
                let (y, dirs) = ((entry >> 12 & 0x3fff) as usize, entry >> 26);
                let here = self.light[(z >> 4) * 3 + (x >> 4)].as_ref();
                if here.is_none_or(|l| l.get(x & 15, y, z & 15) != level) {
                    continue; // Brighter light got here first, and spread from here itself.
                }
                let from = *self.table.get(self.state(x, y, z));
                for (dir, step) in STEP.iter().enumerate() {
                    if dirs & 1 << dir == 0 {
                        continue;
                    }
                    let (nx, ny, nz) = (x as i32 + step.0, y as i32 + step.1, z as i32 + step.2);
                    if !(0..48).contains(&nx)
                        || !(0..48).contains(&nz)
                        || !(0..self.height as i32).contains(&ny)
                    {
                        continue;
                    }
                    let (nx, ny, nz) = (nx as usize, ny as usize, nz as usize);
                    let chunk = (nz >> 4) * 3 + (nx >> 4);
                    let Some(current) = self.light[chunk]
                        .as_ref()
                        .map(|l| l.get(nx & 15, ny, nz & 15))
                    else {
                        continue;
                    };
                    if current >= level - 1 {
                        continue;
                    }
                    let to = *self.table.get(self.state(nx, ny, nz));
                    let target = level.saturating_sub(to.dampening.max(1));
                    if target <= current || self.blocked(&from, &to, dir) {
                        continue;
                    }
                    if let Some(light) = self.light[chunk].as_mut() {
                        light.set(nx & 15, ny, nz & 15, target);
                    }
                    if target > 1 {
                        queue.push(nx, ny, nz, target, ALL & !(1 << (dir ^ 1)));
                    }
                }
            }
            queue.levels[level as usize] = list; // Keep the allocation.
        }
        queue.levels[0].clear();
        queue.levels[1].clear();
    }

    /// Queues the light that crosses between the middle chunk and its lit neighbours, both ways.
    fn queue_borders(&self, queue: &mut Queue) {
        let centre = self.light[4]
            .as_ref()
            .expect("the middle chunk is being lit");
        for (dir, step) in STEP.iter().enumerate().skip(2) {
            let index = (4 + step.2 * 3 + step.0) as usize;
            let Some(other) = self.light[index].as_ref() else {
                continue;
            };
            for section in 0..centre.section_count() {
                if let (Some(a), Some(b)) = (centre.uniform(section), other.uniform(section)) {
                    if a.abs_diff(b) <= 1 {
                        continue;
                    }
                }
                for y in section * 16..section * 16 + 16 {
                    for i in 0..16 {
                        let (x, z) = match dir {
                            2 => (16 + i, 16),
                            3 => (16 + i, 31),
                            4 => (16, 16 + i),
                            _ => (31, 16 + i),
                        };
                        let (ox, oz) = ((x as i32 + step.0) as usize, (z as i32 + step.2) as usize);
                        let a = centre.get(x & 15, y, z & 15);
                        let b = other.get(ox & 15, y, oz & 15);
                        if a > b + 1 {
                            queue.push(x, y, z, a, 1 << dir);
                        } else if b > a + 1 {
                            queue.push(ox, y, oz, b, 1 << (dir ^ 1));
                        }
                    }
                }
            }
        }
    }

    fn block_sources(&mut self, queue: &mut Queue) {
        let blocks = self.blocks[4].expect("the middle chunk has blocks");
        for (s, section) in blocks.sections.iter().enumerate() {
            if let Section::Uniform(state) = section {
                if self.table.get(*state).emission == 0 {
                    continue;
                }
            }
            for i in 0..CELLS {
                let emission = self.table.get(section.get(i)).emission;
                if emission > 0 {
                    let (x, y, z) = (i & 15, (s + 1) * 16 + (i >> 8), i >> 4 & 15);
                    if let Some(light) = self.light[4].as_mut() {
                        light.set(x, y, z, emission);
                    }
                    queue.push(16 + x, y, 16 + z, emission, ALL);
                }
            }
        }
    }

    /// Full daylight straight down each column, then the sides where it meets a shaded column.
    fn sky_sources(&mut self, queue: &mut Queue) {
        let blocks = self.blocks[4].expect("the middle chunk has blocks");
        let table = self.table;
        let clear = |state: u16| {
            let p = table.get(state);
            p.dampening == 0 && !p.shaped
        };
        // Whole sections of clear air need no cell-by-cell work.
        let mut section = self.height >> 4;
        while section > 0 {
            let open = match section.checked_sub(2).and_then(|s| blocks.sections.get(s)) {
                Some(Section::Uniform(state)) => clear(*state),
                Some(Section::Cells(_)) => false,
                None => clear(blocks.air),
            };
            if !open {
                break;
            }
            section -= 1;
            self.light[4].as_mut().expect("lit").sections[section] = LightSection::Uniform(15);
        }
        // The lowest fully lit cell of each column, whose cell below is the first that is not.
        let mut floor = [section * 16; 256];
        let top = section * 16;
        for (column, lowest) in floor.iter_mut().enumerate() {
            let (x, z) = (column & 15, column >> 4);
            let mut above = Props::default();
            for y in (0..top).rev() {
                let here = *table.get(self.state(16 + x, y, 16 + z));
                if here.dampening > 0 || self.blocked(&above, &here, DOWN) {
                    break;
                }
                self.light[4].as_mut().expect("lit").set(x, y, z, 15);
                *lowest = y;
                above = here;
            }
        }
        for column in 0..256 {
            let (x, z) = (column & 15, column >> 4);
            let lowest = floor[column];
            queue.push(16 + x, lowest, 16 + z, 15, 1 << DOWN);
            for (dir, step) in STEP.iter().enumerate().skip(2) {
                let (nx, nz) = (x as i32 + step.0, z as i32 + step.2);
                if (0..16).contains(&nx) && (0..16).contains(&nz) {
                    for y in lowest..floor[(nz * 16 + nx) as usize] {
                        queue.push(16 + x, y, 16 + z, 15, 1 << dir);
                    }
                }
            }
        }
    }
}

/// Which light to compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Block,
    Sky,
}

/// Lights the middle of a 3x3 of chunks (`z * 3 + x`) and returns its layer. The neighbours' layers
/// are raised in place; one that is `None` is not lit yet and is left for its own turn. A
/// neighbour with light must have blocks.
///
/// # Panics
/// If the middle chunk has no blocks, or a lit neighbour has none or a different height.
#[must_use]
pub fn light_chunk(
    kind: Kind,
    table: &LightTable,
    blocks: [Option<&Blocks>; 9],
    neighbours: [Option<&mut Layer>; 9],
) -> Layer {
    let sections = blocks[4]
        .expect("the middle chunk needs blocks")
        .sections
        .len();
    let mut layer = Layer::dark(sections);
    let mut light = neighbours;
    for (blocks, light) in blocks.iter().zip(&light) {
        if let Some(light) = light {
            assert_eq!(light.section_count(), sections + 2, "mixed heights");
            assert!(blocks.is_some(), "a lit neighbour needs blocks");
        }
    }
    light[4] = Some(&mut layer);
    let mut window = Window {
        table,
        blocks,
        light,
        height: (sections + 2) * 16,
    };
    let mut queue = Queue::default();
    match kind {
        Kind::Block => window.block_sources(&mut queue),
        Kind::Sky => window.sky_sources(&mut queue),
    }
    window.queue_borders(&mut queue);
    window.spread(&mut queue);
    layer
}

/// Chunks lit so far, for lighting an area.
pub struct LightWorld {
    table: LightTable,
    chunks: AHashMap<(i32, i32), Lit>,
}

struct Lit {
    blocks: Blocks,
    block: Option<Layer>,
    sky: Option<Layer>,
}

impl Lit {
    fn layer(&mut self, kind: Kind) -> &mut Option<Layer> {
        match kind {
            Kind::Block => &mut self.block,
            Kind::Sky => &mut self.sky,
        }
    }
}

impl LightWorld {
    #[must_use]
    pub fn new(table: LightTable) -> Self {
        Self {
            table,
            chunks: AHashMap::new(),
        }
    }

    pub fn insert(&mut self, x: i32, z: i32, blocks: Blocks) {
        let lit = Lit {
            blocks,
            block: None,
            sky: None,
        };
        self.chunks.insert((x, z), lit);
    }

    /// Lights a chunk already inserted. Pass `sky: false` for a dimension without a sky.
    ///
    /// # Panics
    /// If the chunk was not inserted.
    pub fn light(&mut self, x: i32, z: i32, sky: bool) {
        let kinds: &[Kind] = if sky {
            &[Kind::Block, Kind::Sky]
        } else {
            &[Kind::Block]
        };
        for &kind in kinds {
            let at = |i: usize| (x + i as i32 % 3 - 1, z + i as i32 / 3 - 1);
            let mut taken: [Option<Layer>; 9] = std::array::from_fn(|i| {
                let chunk = self.chunks.get_mut(&at(i)).filter(|_| i != 4)?;
                chunk.layer(kind).take()
            });
            let layer = light_chunk(
                kind,
                &self.table,
                std::array::from_fn(|i| self.chunks.get(&at(i)).map(|c| &c.blocks)),
                taken.each_mut().map(Option::as_mut),
            );
            taken[4] = Some(layer);
            for (i, layer) in taken.into_iter().enumerate() {
                if let Some(chunk) = self.chunks.get_mut(&at(i)) {
                    *chunk.layer(kind) = layer;
                }
            }
        }
    }

    #[must_use]
    pub fn layer(&self, x: i32, z: i32, kind: Kind) -> Option<&Layer> {
        let chunk = self.chunks.get(&(x, z))?;
        match kind {
            Kind::Block => chunk.block.as_ref(),
            Kind::Sky => chunk.sky.as_ref(),
        }
    }
}

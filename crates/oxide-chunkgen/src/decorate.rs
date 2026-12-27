//! Decoration as a pure function of position, so chunks can be generated in any order.
//!
//! Vanilla decorates through shared mutable chunks: a chunk's features write into its eight
//! neighbours, and what they find there depends on which neighbour was decorated first. That
//! order comes from the chunk scheduler, and it is why two vanilla servers disagree on a few
//! blocks around the same spot. Oxide cannot adopt it: `generate_chunk` is called per chunk, in
//! whatever order players walk, on several Folia region threads at once, and the same chunk must
//! come out the same every time.
//!
//! So decoration is split in two pure steps:
//!
//! 1. **A chunk's writes.** Run every feature of chunk `N` against the *undecorated* terrain of
//!    the 3x3 chunks around it, and record the block writes instead of applying them
//!    ([`DecorationRegion`]). That list depends on the seed and on terrain only.
//! 2. **A finished chunk.** Chunk `C` is its terrain plus, from each of the nine chunks around
//!    it, the writes that land inside `C`, applied in one fixed order.
//!
//! Both steps are memoised ([`DecorationCache`]), each value computed once while it is cached (a
//! second thread asking waits for the first); evicting an entry costs work and cannot change
//! output.
//!
//! PARITY-CHECK: this is deliberately not vanilla's result wherever two chunks' features touch
//! the same blocks. A feature never sees a neighbour's decoration (a tree does not grow around
//! the tree next door, it overlaps it), and overlaps resolve by the fixed order below rather
//! than by scheduler order. Features that stay inside one chunk's own writes are unaffected.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use oxide_core::{
    BlockPos, BlockState, ChunkData, ChunkPos, ChunkStatus, FastHashMap, FastHashSet, Heightmap,
    HeightmapType, PackedChunk,
};
use oxide_datapack::{BlockFact, BlockFacts};

use crate::deco_stats::{self, MemoStats, Stopwatch};
use crate::decorator::block_entity;
use crate::fill::local_index;
use crate::region::{height_fact, BlockEntityData, ChunkExtras, DecorationRegion, SplitWrites};

/// Runs one chunk's features. The region's centre is the chunk being decorated.
pub trait Decorator: Sync {
    fn decorate(&self, region: &mut DecorationRegion<'_>);
}

/// A bounded map that forgets its oldest entry first. Only ever a memoisation.
struct Bounded<K, V> {
    capacity: usize,
    entries: HashMap<K, V>,
    age: VecDeque<K>,
}

impl<K: Hash + Eq + Clone, V: Clone> Bounded<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            age: VecDeque::new(),
        }
    }

    fn get(&self, key: &K) -> Option<V> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: K, value: V) {
        if self.entries.insert(key.clone(), value).is_none() {
            self.age.push_back(key);
            while self.age.len() > self.capacity {
                if let Some(oldest) = self.age.pop_front() {
                    self.entries.remove(&oldest);
                }
            }
        }
    }
}

/// Where [`DecorationCache::work_ahead`] looks: the second and third rings around a chunk,
/// nearest first.
const AHEAD: [(i32, i32); 40] = [
    (0, -2),
    (-2, 0),
    (2, 0),
    (0, 2),
    (-1, -2),
    (1, -2),
    (-2, -1),
    (2, -1),
    (-2, 1),
    (2, 1),
    (-1, 2),
    (1, 2),
    (-2, -2),
    (2, -2),
    (-2, 2),
    (2, 2),
    (0, -3),
    (-3, 0),
    (3, 0),
    (0, 3),
    (-1, -3),
    (1, -3),
    (-3, -1),
    (3, -1),
    (-3, 1),
    (3, 1),
    (-1, 3),
    (1, 3),
    (-2, -3),
    (2, -3),
    (-3, -2),
    (3, -2),
    (-3, 2),
    (3, 2),
    (-2, 3),
    (2, 3),
    (-3, -3),
    (3, -3),
    (-3, 3),
    (3, 3),
];

/// Lock shards per memo: neighbouring chunks land in different shards, so threads finishing
/// adjacent chunks rarely meet on one lock.
const SHARDS: usize = 16;

fn shard_of(pos: ChunkPos) -> usize {
    pos.x
        .wrapping_mul(31)
        .wrapping_add(pos.z)
        .rem_euclid(SHARDS as i32) as usize
}

/// A sharded, bounded memo of one value per chunk that computes each value once.
///
/// A thread asking for a value another thread is still computing waits for it instead of
/// computing it again: the slot is a `OnceLock` handed out under the shard's lock and filled
/// outside it.
struct Memo<V> {
    shards: Vec<Mutex<Bounded<ChunkPos, Slot<V>>>>,
    stats: &'static MemoStats,
}

/// One memoised value: filled once, by whichever thread asked first.
type Slot<V> = Arc<SlotState<V>>;

struct SlotState<V> {
    /// Set by the first thread to start on the value, so that others can tell before waiting.
    claimed: AtomicBool,
    value: OnceLock<Arc<V>>,
}

impl<V> Memo<V> {
    fn new(capacity: usize, stats: &'static MemoStats) -> Self {
        Self {
            shards: (0..SHARDS)
                .map(|_| Mutex::new(Bounded::new(capacity.div_ceil(SHARDS))))
                .collect(),
            stats,
        }
    }

    fn slot(&self, pos: ChunkPos) -> Slot<V> {
        let locking = Stopwatch::start();
        let mut map = self.shards[shard_of(pos)]
            .lock()
            .expect("decoration cache poisoned");
        locking.stop(&self.stats.lock);
        match map.get(&pos) {
            Some(slot) => slot,
            None => {
                let slot = Arc::new(SlotState {
                    claimed: AtomicBool::new(false),
                    value: OnceLock::new(),
                });
                map.insert(pos, slot.clone());
                slot
            }
        }
    }

    /// The values at `positions`, in that order. Those another thread is computing are left for
    /// last, so this thread does all the work it can before it waits: neighbouring chunks share
    /// most of what they need, and threads that waited in order ran one after the other.
    ///
    /// While what is left is still being computed elsewhere, `help` is called for a unit of other
    /// work at a time, until it answers `false`: only then does this thread sleep.
    fn get_all<const N: usize>(
        &self,
        positions: [ChunkPos; N],
        compute: impl Fn(ChunkPos) -> V,
        mut help: impl FnMut() -> bool,
    ) -> [Arc<V>; N] {
        let slots = positions.map(|pos| self.slot(pos));
        let mut values: [Option<Arc<V>>; N] = std::array::from_fn(|_| None);
        for (index, slot) in slots.iter().enumerate() {
            if slot.value.get().is_some() || !slot.claimed.swap(true, Ordering::Relaxed) {
                values[index] = Some(self.fill(slot, || compute(positions[index])));
            }
        }
        std::array::from_fn(|index| {
            values[index].take().unwrap_or_else(|| {
                while slots[index].value.get().is_none() && help() {}
                self.fill(&slots[index], || compute(positions[index]))
            })
        })
    }

    /// Whether some thread has asked for the value at `pos` and it is still remembered.
    fn knows(&self, pos: ChunkPos) -> bool {
        self.shards[shard_of(pos)]
            .lock()
            .expect("decoration cache poisoned")
            .entries
            .contains_key(&pos)
    }

    fn get_or_compute(&self, pos: ChunkPos, compute: impl FnOnce() -> V) -> Arc<V> {
        self.fill(&self.slot(pos), compute)
    }

    /// The slot's value: at hand, computed here, or waited for.
    fn fill(&self, slot: &SlotState<V>, compute: impl FnOnce() -> V) -> Arc<V> {
        if let Some(value) = slot.value.get() {
            deco_stats::hit(self.stats);
            return value.clone();
        }
        slot.claimed.store(true, Ordering::Relaxed);
        let timer = Stopwatch::start();
        let mut computed = false;
        let value = slot
            .value
            .get_or_init(|| {
                computed = true;
                Arc::new(compute())
            })
            .clone();
        timer.stop(if computed {
            &self.stats.computed
        } else {
            &self.stats.waited
        });
        value
    }
}

/// Undecorated chunks that fell out of the unpacked memo, packed and bounded by the bytes they
/// hold. Players in different places, or one long frontier, need far more terrain at hand than
/// fits unpacked, and unpacking a chunk costs a small part of generating it.
struct PackedTerrain {
    shards: Vec<Mutex<PackedShard>>,
    bytes_per_shard: usize,
}

#[derive(Default)]
struct PackedShard {
    entries: HashMap<ChunkPos, Arc<PackedChunk>>,
    age: VecDeque<ChunkPos>,
    bytes: usize,
}

impl PackedTerrain {
    fn new(bytes: usize) -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Mutex::default()).collect(),
            bytes_per_shard: bytes / SHARDS,
        }
    }

    fn shard(&self, pos: ChunkPos) -> std::sync::MutexGuard<'_, PackedShard> {
        self.shards[shard_of(pos)]
            .lock()
            .expect("packed terrain poisoned")
    }

    fn get(&self, pos: ChunkPos) -> Option<ChunkData> {
        let packed = self.shard(pos).entries.get(&pos).cloned();
        packed.map(|chunk| chunk.unpack())
    }

    fn holds(&self, pos: ChunkPos) -> bool {
        self.shard(pos).entries.contains_key(&pos)
    }

    fn insert(&self, chunk: &ChunkData) {
        if self.bytes_per_shard == 0 {
            return;
        }
        let packed = Arc::new(PackedChunk::pack(chunk));
        let mut shard = self.shard(chunk.pos);
        shard.bytes += packed.bytes();
        match shard.entries.insert(chunk.pos, packed) {
            Some(replaced) => shard.bytes -= replaced.bytes(),
            None => shard.age.push_back(chunk.pos),
        }
        while shard.bytes > self.bytes_per_shard {
            let Some(oldest) = shard.age.pop_front() else {
                break;
            };
            if let Some(evicted) = shard.entries.remove(&oldest) {
                shard.bytes -= evicted.bytes();
            }
        }
    }
}

/// Memoised terrain and decoration writes, shared by every thread generating one world.
pub struct DecorationCache {
    terrain: Memo<ChunkData>,
    packed: PackedTerrain,
    writes: Memo<SourceOutput>,
}

/// One chunk's features' output: block writes and the extras that came with them.
///
/// The writes are split by the chunk they land in (index `(dz + 1) * 3 + (dx + 1)` from the
/// source chunk), each in first-write order.
type SourceOutput = (SplitWrites, ChunkExtras);

impl DecorationCache {
    /// `terrain_chunks` unpacked chunks are kept ready to read: finishing one chunk touches the
    /// 5x5 around it. Behind them, `packed_bytes` of packed terrain saves generating it again;
    /// zero turns that off.
    pub fn new(terrain_chunks: usize, write_lists: usize, packed_bytes: usize) -> Self {
        Self {
            terrain: Memo::new(terrain_chunks.max(25), &deco_stats::TERRAIN),
            packed: PackedTerrain::new(packed_bytes),
            writes: Memo::new(write_lists.max(9), &deco_stats::WRITES),
        }
    }

    /// Computes and caches `pos`'s terrain now, so a later chunk finds it.
    pub fn prepare_terrain(
        &self,
        pos: ChunkPos,
        generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
    ) {
        self.terrain(pos, generate);
    }

    /// Computes and caches `pos`'s feature writes now, so a later chunk finds them.
    pub fn prepare_writes(
        &self,
        pos: ChunkPos,
        generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
        decorator: &dyn Decorator,
        facts: &BlockFacts,
    ) {
        self.writes(pos, generate, decorator, facts);
    }

    fn terrain(
        &self,
        pos: ChunkPos,
        generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
    ) -> Arc<ChunkData> {
        self.terrain
            .get_or_compute(pos, || self.load_terrain(pos, generate))
    }

    /// Terrain for the memo: unpacked if it was generated before, generated otherwise.
    fn load_terrain(
        &self,
        pos: ChunkPos,
        generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
    ) -> ChunkData {
        let timer = Stopwatch::start();
        if let Some(chunk) = self.packed.get(pos) {
            timer.stop(&deco_stats::UNPACK);
            return chunk;
        }
        let timer = Stopwatch::start();
        let chunk = generate(pos);
        timer.stop(&deco_stats::GENERATE);
        self.packed.insert(&chunk);
        chunk
    }

    /// One unit of work for a thread that would otherwise wait: the nearest terrain around `pos`
    /// that nobody has asked for yet. Finishing `pos` takes the terrain two chunks around it and
    /// finishing its neighbours takes the third ring, so what this makes is wanted next. `ring`
    /// remembers how far the search has come. `false` once there is nothing left to make.
    fn work_ahead(
        &self,
        pos: ChunkPos,
        ring: &mut usize,
        generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
    ) -> bool {
        while let Some(&(dx, dz)) = AHEAD.get(*ring) {
            *ring += 1;
            let at = ChunkPos::new(pos.x + dx, pos.z + dz);
            if self.terrain.knows(at) || self.packed.holds(at) {
                continue;
            }
            let slot = self.terrain.slot(at);
            if slot.claimed.swap(true, Ordering::Relaxed) {
                continue;
            }
            self.terrain.fill(&slot, || self.load_terrain(at, generate));
            return true;
        }
        false
    }

    fn writes(
        &self,
        pos: ChunkPos,
        generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
        decorator: &dyn Decorator,
        facts: &BlockFacts,
    ) -> Arc<SourceOutput> {
        self.writes
            .get_or_compute(pos, || self.run_features(pos, generate, decorator, facts))
    }

    fn run_features(
        &self,
        pos: ChunkPos,
        generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
        decorator: &dyn Decorator,
        facts: &BlockFacts,
    ) -> SourceOutput {
        // North to south, then west to east within a row: the order `DecorationRegion` takes.
        let around = std::array::from_fn(|index| {
            ChunkPos::new(pos.x + index as i32 % 3 - 1, pos.z + index as i32 / 3 - 1)
        });
        let mut ring_at = 0;
        let ring: [Arc<ChunkData>; 9] = self.terrain.get_all(
            around,
            |at| self.load_terrain(at, generate),
            || self.work_ahead(pos, &mut ring_at, generate),
        );
        let chunks: [&ChunkData; 9] = std::array::from_fn(|index| ring[index].as_ref());
        let timer = Stopwatch::start();
        let mut region = DecorationRegion::new(pos, chunks, facts);
        timer.stop(&deco_stats::REGION_NEW);
        let timer = Stopwatch::start();
        decorator.decorate(&mut region);
        timer.stop(&deco_stats::DECORATE);
        let timer = Stopwatch::start();
        let buckets = region.into_buckets();
        timer.stop(&deco_stats::BUCKETS);
        buckets
    }
}

/// The finished chunk at `pos`: its terrain with every decoration write that lands in it.
///
/// `generate` produces a chunk's undecorated terrain (noise, surface, carvers) and must be a
/// pure function of position.
pub fn decorated_chunk(
    pos: ChunkPos,
    generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
    decorator: &dyn Decorator,
    facts: &BlockFacts,
    cache: &DecorationCache,
) -> ChunkData {
    decorated_chunk_with_extras(pos, generate, decorator, facts, cache).0
}

/// [`decorated_chunk`] and the extras that land in it: block entities, scheduled ticks and
/// post-processing marks, from the same nine chunks' features in the same fixed order.
///
/// Block entities follow the blocks: one is listed for every block-entity block decoration left
/// standing in the chunk, with the data a feature filled in when the block it was filled in for
/// is still the block there, and vanilla's `{id:"DUMMY",x,y,z}` placeholder otherwise. Ticks are
/// deduplicated per position and type, first kept, as `ProtoChunkTicks.schedule` does; marks per
/// position.
pub fn decorated_chunk_with_extras(
    pos: ChunkPos,
    generate: &(dyn Fn(ChunkPos) -> ChunkData + Sync),
    decorator: &dyn Decorator,
    facts: &BlockFacts,
    cache: &DecorationCache,
) -> (ChunkData, ChunkExtras) {
    let whole = Stopwatch::start();
    let terrain = cache.terrain(pos, generate);
    let timer = Stopwatch::start();
    let mut chunk = (*terrain).clone();
    timer.stop(&deco_stats::CLONE);
    let timer = Stopwatch::start();
    let inside = |at: &BlockPos| {
        at.chunk_pos() == pos && at.y >= chunk.min_y && at.y < chunk.min_y + chunk.height
    };
    // West to east, then north to south within a column of chunks: fixed, so overlapping
    // writes from two neighbours resolve the same way whoever asks.
    let offset = |index: usize| (index as i32 / 3 - 1, index as i32 % 3 - 1);
    let around = std::array::from_fn(|index| {
        let (dx, dz) = offset(index);
        ChunkPos::new(pos.x + dx, pos.z + dz)
    });
    let mut ring_at = 0;
    let outputs: [Arc<SourceOutput>; 9] = cache.writes.get_all(
        around,
        |source| cache.run_features(source, generate, decorator, facts),
        || cache.work_ahead(pos, &mut ring_at, generate),
    );
    let sources: Vec<_> = outputs
        .into_iter()
        .enumerate()
        .map(|(index, output)| {
            // This chunk as seen from the source: the opposite offset.
            let (dx, dz) = offset(index);
            (output, ((1 - dz) * 3 + (1 - dx)) as usize)
        })
        .collect();
    timer.stop(&deco_stats::SOURCES);
    let timer = Stopwatch::start();
    // Every write of a block-entity block, numbered in application order. The last write to a
    // position decides its block, so such a write stands only if the finished chunk holds its
    // state there and no later write of a block-entity block went to the same position.
    let mut entity_writes: Vec<(usize, BlockPos, &BlockState)> = Vec::new();
    let mut sequence = 0;
    for (output, bucket) in &sources {
        let states = &output.0.states;
        // Each state's index in each section's palette, looked up at its first write there: the
        // palette gains states in write order, as it would looking them up every time.
        let mut entries = vec![u32::MAX; chunk.sections.len() * states.len()];
        for write in output.0.buckets[*bucket].iter() {
            let (section_index, slot) = write.section_and_slot();
            let Some(section) = chunk.sections.get_mut(section_index) else {
                continue;
            };
            let (state, bits) = &states[write.state as usize];
            let entry = &mut entries[section_index * states.len() + write.state as usize];
            if *entry == u32::MAX {
                *entry = section.block_states.index_of_or_insert(state.clone());
            }
            section.block_states.set_index(slot, *entry);
            if bits & BlockFact::BlockEntity as u32 != 0 {
                entity_writes.push((sequence, write.pos(pos, chunk.min_y), state));
            }
            sequence += 1;
        }
    }

    timer.stop(&deco_stats::APPLY);
    let timer = Stopwatch::start();
    let mut extras = ChunkExtras::default();
    let mut filled: FastHashMap<BlockPos, &BlockEntityData> = FastHashMap::default();
    for (output, _) in &sources {
        for entity in output.1.block_entities.iter().filter(|e| inside(&e.pos)) {
            filled.insert(entity.pos, entity);
        }
    }
    let mut latest: FastHashMap<BlockPos, usize> = FastHashMap::default();
    for (order, at, _) in &entity_writes {
        latest.insert(*at, *order);
    }
    let standing = entity_writes
        .iter()
        .filter(|(order, at, state)| latest[at] == *order && state_at(&chunk, *at) == *state);
    for &(_, at, state) in standing {
        extras.block_entities.push(match filled.get(&at) {
            Some(entity) if entity.block == state.name => (*entity).clone(),
            _ => BlockEntityData {
                pos: at,
                block: state.name.clone(),
                snbt: block_entity::dummy(at),
            },
        });
    }
    let (mut fluid_seen, mut block_seen, mut mark_seen) = (
        FastHashSet::default(),
        FastHashSet::default(),
        FastHashSet::default(),
    );
    for (output, _) in &sources {
        for tick in output.1.fluid_ticks.iter().filter(|(at, _)| inside(at)) {
            if fluid_seen.insert(tick) {
                extras.fluid_ticks.push(tick.clone());
            }
        }
        for tick in output.1.block_ticks.iter().filter(|(at, _)| inside(at)) {
            if block_seen.insert(tick) {
                extras.block_ticks.push(tick.clone());
            }
        }
        for at in output.1.post_process.iter().filter(|at| inside(at)) {
            if mark_seen.insert(at) {
                extras.post_process.push(*at);
            }
        }
    }

    timer.stop(&deco_stats::EXTRAS);
    let timer = Stopwatch::start();
    chunk.heightmaps = heightmaps(&chunk, facts);
    timer.stop(&deco_stats::HEIGHTMAPS);
    chunk.status = ChunkStatus::Features;
    whole.stop(&deco_stats::CHUNK);
    (chunk, extras)
}

/// The block at `pos`, which must lie inside `chunk`.
fn state_at(chunk: &ChunkData, pos: BlockPos) -> &BlockState {
    let y = pos.y - chunk.min_y;
    chunk.sections[(y >> 4) as usize]
        .block_states
        .get(local_index(
            (pos.x & 15) as usize,
            (y & 15) as usize,
            (pos.z & 15) as usize,
        ))
}

/// All six heightmaps from the game's own per-state predicates.
pub fn heightmaps(chunk: &ChunkData, facts: &BlockFacts) -> HashMap<HeightmapType, Heightmap> {
    const KINDS: [HeightmapType; 6] = [
        HeightmapType::WorldSurface,
        HeightmapType::WorldSurfaceWg,
        HeightmapType::OceanFloor,
        HeightmapType::OceanFloorWg,
        HeightmapType::MotionBlocking,
        HeightmapType::MotionBlockingNoLeaves,
    ];
    let mut maps: Vec<Heightmap> = KINDS.iter().map(|_| Heightmap::new(chunk.height)).collect();
    let bits = KINDS.map(|kind| height_fact(kind) as u32);
    // Columns of all six maps still unset. A column takes the first counted block from the top
    // and never changes after, so once every one is set the scan below has nothing to do.
    let mut unset = KINDS.len() * 256;
    'sections: for (section_index, section) in chunk.sections.iter().enumerate().rev() {
        // Per palette entry, which kinds count it: a section has a handful of distinct states,
        // each looked up once for all six kinds.
        let counted: Vec<[bool; 6]> = section
            .block_states
            .palette()
            .iter()
            .map(|state| {
                let facts = facts.bits(state);
                bits.map(|bit| facts & bit != 0)
            })
            .collect();
        if counted
            .iter()
            .all(|kinds| kinds.iter().all(|&counts| !counts))
        {
            continue;
        }
        let indices = section.block_states.indices();
        for local_y in (0..16usize).rev() {
            let above = (section_index * 16 + local_y + 1) as i32;
            for local_z in 0..16usize {
                for local_x in 0..16usize {
                    let entry = indices[local_index(local_x, local_y, local_z)] as usize;
                    for (kind, map) in maps.iter_mut().enumerate() {
                        if counted[entry][kind] && map.get(local_x, local_z) == 0 {
                            map.set(local_x, local_z, above);
                            unset -= 1;
                        }
                    }
                }
            }
            if unset == 0 {
                break 'sections;
            }
        }
    }
    KINDS.into_iter().zip(maps).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testutil::{block, facts, flat_chunk};
    use oxide_core::{BlockPos, ResourceLocation};
    use std::sync::atomic::AtomicUsize;

    /// Plants a three-block pole at each chunk's own corner and one block across each border.
    struct Poles;

    impl Decorator for Poles {
        fn decorate(&self, region: &mut DecorationRegion<'_>) {
            let center = region.center();
            let (x, z) = (center.min_block_x(), center.min_block_z());
            let top = region.height(HeightmapType::WorldSurface, x, z).unwrap();
            for y in top..top + 3 {
                region.set_block(BlockPos::new(x, y, z), block("oak_log"));
            }
            region.set_block(BlockPos::new(x - 1, top, z), block("oak_leaves"));
            region.set_block(BlockPos::new(x, top, z - 1), block("oak_leaves"));
        }
    }

    fn block_at(chunk: &ChunkData, x: i32, y: i32, z: i32) -> BlockState {
        let section = &chunk.sections[((y - chunk.min_y) >> 4) as usize];
        section
            .block_states
            .get(local_index(
                (x & 15) as usize,
                ((y - chunk.min_y) & 15) as usize,
                (z & 15) as usize,
            ))
            .clone()
    }

    /// Chunky's order: a square spiral out from the centre, ring by ring.
    fn spiral(radius: i32) -> Vec<ChunkPos> {
        let mut order = vec![ChunkPos::new(0, 0)];
        for r in 1..=radius {
            for x in -r..r {
                order.push(ChunkPos::new(x, -r));
            }
            for z in -r..r {
                order.push(ChunkPos::new(r, z));
            }
            for x in (-r + 1..=r).rev() {
                order.push(ChunkPos::new(x, r));
            }
            for z in (-r + 1..=r).rev() {
                order.push(ChunkPos::new(-r, z));
            }
        }
        order
    }

    /// Counts feature runs.
    struct Counting<'a>(&'a AtomicUsize);

    impl Decorator for Counting<'_> {
        fn decorate(&self, _region: &mut DecorationRegion<'_>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Not a check: prints terrain generations and feature runs per finished chunk when chunks
    /// are requested one by one in Chunky's spiral, for the live server's cache sizes and a few
    /// others. `cargo test -p oxide-chunkgen --release spiral_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn spiral_cost() {
        let facts = facts();
        let radius = 32;
        let order = spiral(radius);
        for (terrain_cap, writes_cap) in [(256, 1024), (1024, 1024), (2048, 2048), (4096, 4096)] {
            let generated = AtomicUsize::new(0);
            let runs = AtomicUsize::new(0);
            let terrain = |pos: ChunkPos| {
                generated.fetch_add(1, Ordering::Relaxed);
                flat_chunk(pos, 64)
            };
            let cache = DecorationCache::new(terrain_cap, writes_cap, 0);
            for &pos in &order {
                decorated_chunk(pos, &terrain, &Counting(&runs), &facts, &cache);
            }
            let n = order.len() as f64;
            println!(
                "SPIRAL r={radius} chunks={} terrain_cache={terrain_cap} write_cache={writes_cap} \
                 terrain_per_chunk={:.2} feature_runs_per_chunk={:.2}",
                order.len(),
                generated.load(Ordering::Relaxed) as f64 / n,
                runs.load(Ordering::Relaxed) as f64 / n,
            );
        }
    }

    #[test]
    fn values_come_back_in_order_and_free_work_is_done_before_waiting() {
        let memo: Memo<i32> = Memo::new(64, &deco_stats::WRITES);
        let at = |x| ChunkPos::new(x, 0);
        let (claimed, wait_claimed) = std::sync::mpsc::channel();
        let (done, wait_done) = std::sync::mpsc::channel();
        let (memo, wait_done) = (&memo, Mutex::new(wait_done));
        std::thread::scope(|scope| {
            scope.spawn(move || {
                memo.get_or_compute(at(0), || {
                    claimed.send(()).unwrap();
                    // Held until the other thread has computed everything else: waiting in
                    // order would never get there.
                    let limit = std::time::Duration::from_secs(20);
                    wait_done.lock().unwrap().recv_timeout(limit).unwrap();
                    100
                })
            });
            wait_claimed.recv().unwrap();
            let compute = |pos: ChunkPos| {
                if pos == at(2) {
                    done.send(()).unwrap();
                }
                pos.x
            };
            let values = memo.get_all([at(0), at(1), at(2)], compute, || false);
            assert_eq!(values.map(|value| *value), [100, 1, 2]);
        });
    }

    #[test]
    fn a_chunk_gets_its_own_writes_and_its_neighbours() {
        let facts = facts();
        let cache = DecorationCache::new(64, 64, 0);
        let terrain = |pos: ChunkPos| flat_chunk(pos, 64);
        let chunk = decorated_chunk(ChunkPos::new(0, 0), &terrain, &Poles, &facts, &cache);

        assert_eq!(block_at(&chunk, 0, 64, 0), block("oak_log"));
        assert_eq!(block_at(&chunk, 0, 66, 0), block("oak_log"));
        // The chunk to the east wrote one leaf across the border into x = 15.
        assert_eq!(block_at(&chunk, 15, 64, 0), block("oak_leaves"));
        assert_eq!(block_at(&chunk, 0, 64, 15), block("oak_leaves"));
        assert_eq!(block_at(&chunk, 5, 64, 5), block("air"));
        assert_eq!(chunk.status, ChunkStatus::Features);

        let surface = &chunk.heightmaps[&HeightmapType::WorldSurface];
        assert_eq!(surface.get(0, 0), 64 + 3 + 64);
        assert_eq!(surface.get(5, 5), 64 + 64);
        let no_leaves = &chunk.heightmaps[&HeightmapType::MotionBlockingNoLeaves];
        assert_eq!(
            no_leaves.get(15, 0),
            64 + 64,
            "a leaf does not raise this map"
        );
    }

    #[test]
    fn output_does_not_depend_on_request_order_or_on_the_cache() {
        let facts = facts();
        let terrain = |pos: ChunkPos| flat_chunk(pos, 60 + (pos.x + pos.z).rem_euclid(3));
        let targets = [
            ChunkPos::new(0, 0),
            ChunkPos::new(1, 0),
            ChunkPos::new(0, 1),
            ChunkPos::new(-1, -1),
        ];

        let warm = DecorationCache::new(64, 64, 0);
        let forward: Vec<ChunkData> = targets
            .iter()
            .map(|&pos| decorated_chunk(pos, &terrain, &Poles, &facts, &warm))
            .collect();
        // Reverse order, and a cache so small everything is evicted and recomputed.
        let cold = DecorationCache::new(1, 1, 0);
        let mut backward: Vec<ChunkData> = targets
            .iter()
            .rev()
            .map(|&pos| decorated_chunk(pos, &terrain, &Poles, &facts, &cold))
            .collect();
        backward.reverse();

        for (a, b) in forward.iter().zip(&backward) {
            for (left, right) in a.sections.iter().zip(&b.sections) {
                for slot in 0..4096 {
                    assert_eq!(left.block_states.get(slot), right.block_states.get(slot));
                }
            }
        }
    }

    /// In each chunk: a filled chest, a spawner with no data, a filled chest the chunk to the
    /// east overwrites with stone, and ticks and marks every neighbour repeats.
    struct Entities;

    impl Decorator for Entities {
        fn decorate(&self, region: &mut DecorationRegion<'_>) {
            let center = region.center();
            let (x, z) = (center.min_block_x(), center.min_block_z());
            let filled = BlockPos::new(x + 1, 64, z + 1);
            region.set_block(filled, block("chest"));
            region.put_block_entity(filled, format!("chest {x}"));
            region.set_block(BlockPos::new(x + 2, 64, z + 2), block("spawner"));
            let lost = BlockPos::new(x + 3, 64, z + 3);
            region.set_block(lost, block("chest"));
            region.put_block_entity(lost, "lost".into());
            region.set_block(BlockPos::new(x - 13, 64, z + 3), block("stone"));
            region.schedule_fluid_tick(
                BlockPos::new(0, 70, 0),
                ResourceLocation::minecraft("water"),
            );
            region.schedule_block_tick(filled, ResourceLocation::minecraft("chest"));
            region.mark_post_process(BlockPos::new(1, 70, 1));
        }
    }

    #[test]
    fn extras_follow_the_finished_blocks_and_are_deduplicated() {
        let facts = facts();
        let cache = DecorationCache::new(64, 64, 0);
        let terrain = |pos: ChunkPos| flat_chunk(pos, 64);
        let (chunk, extras) =
            decorated_chunk_with_extras(ChunkPos::new(0, 0), &terrain, &Entities, &facts, &cache);
        assert_eq!(block_at(&chunk, 3, 64, 3), block("stone"));
        let entities: Vec<(BlockPos, &str)> = extras
            .block_entities
            .iter()
            .map(|e| (e.pos, e.snbt.as_str()))
            .collect();
        assert_eq!(
            entities,
            vec![
                (BlockPos::new(1, 64, 1), "chest 0"),
                (BlockPos::new(2, 64, 2), r#"{id:"DUMMY",x:2,y:64,z:2}"#),
            ]
        );
        assert_eq!(
            extras.fluid_ticks,
            vec![(
                BlockPos::new(0, 70, 0),
                ResourceLocation::minecraft("water")
            )]
        );
        assert_eq!(
            extras.block_ticks,
            vec![(
                BlockPos::new(1, 64, 1),
                ResourceLocation::minecraft("chest")
            )]
        );
        assert_eq!(extras.post_process, vec![BlockPos::new(1, 70, 1)]);
        // A chunk the shared tick and mark do not land in gets neither.
        let (_, east) =
            decorated_chunk_with_extras(ChunkPos::new(1, 0), &terrain, &Entities, &facts, &cache);
        assert!(east.fluid_ticks.is_empty() && east.post_process.is_empty());
        assert_eq!(east.block_entities.len(), 2);
    }

    #[test]
    fn evicted_terrain_is_unpacked_instead_of_generated_again() {
        let facts = facts();
        let calls = AtomicUsize::new(0);
        let terrain = |pos: ChunkPos| {
            calls.fetch_add(1, Ordering::Relaxed);
            flat_chunk(pos, 60 + (pos.x + pos.z).rem_euclid(3))
        };
        // Far more chunks than the unpacked memo holds, asked for twice.
        let run = |cache: &DecorationCache| -> Vec<ChunkData> {
            (0..2)
                .flat_map(|_| (0..36).map(|i| ChunkPos::new(i % 6, i / 6)))
                .map(|pos| decorated_chunk(pos, &terrain, &Poles, &facts, cache))
                .collect()
        };
        let packed = run(&DecorationCache::new(1, 1, 64 << 20));
        // The 6x6 asked for and the two rings around it, once each.
        assert_eq!(calls.swap(0, Ordering::Relaxed), 10 * 10);
        let plain = run(&DecorationCache::new(1, 1, 0));
        assert!(calls.load(Ordering::Relaxed) > 10 * 10);
        for (a, b) in packed.iter().zip(&plain) {
            assert_eq!(a.heightmaps.len(), b.heightmaps.len());
            for (left, right) in a.sections.iter().zip(&b.sections) {
                assert_eq!(left.block_states.palette(), right.block_states.palette());
                assert_eq!(left.block_states.indices(), right.block_states.indices());
                assert_eq!(left.biomes.palette(), right.biomes.palette());
                assert_eq!(left.biomes.indices(), right.biomes.indices());
            }
        }
    }

    #[test]
    fn packed_terrain_stays_within_its_bytes() {
        let one = PackedChunk::pack(&flat_chunk(ChunkPos::new(0, 0), 64)).bytes();
        let store = PackedTerrain::new(one * SHARDS * 3);
        for x in 0..12 {
            for z in 0..12 {
                store.insert(&flat_chunk(ChunkPos::new(x, z), 64));
            }
        }
        for shard in &store.shards {
            let shard = shard.lock().unwrap();
            assert!(shard.bytes <= store.bytes_per_shard);
            assert_eq!(shard.entries.len(), shard.age.len());
            assert_eq!(
                shard.bytes,
                shard
                    .entries
                    .values()
                    .map(|chunk| chunk.bytes())
                    .sum::<usize>()
            );
        }
        assert!(store.get(ChunkPos::new(11, 11)).is_some());
        assert!(store.get(ChunkPos::new(0, 0)).is_none());
    }

    #[test]
    fn terrain_is_generated_once_per_chunk_while_cached() {
        let facts = facts();
        let cache = DecorationCache::new(64, 64, 0);
        let calls = AtomicUsize::new(0);
        let terrain = |pos: ChunkPos| {
            calls.fetch_add(1, Ordering::Relaxed);
            flat_chunk(pos, 64)
        };
        decorated_chunk(ChunkPos::new(0, 0), &terrain, &Poles, &facts, &cache);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            25,
            "the 5x5 around one chunk"
        );
        decorated_chunk(ChunkPos::new(1, 0), &terrain, &Poles, &facts, &cache);
        assert_eq!(calls.load(Ordering::Relaxed), 30, "one new column of five");
    }
}

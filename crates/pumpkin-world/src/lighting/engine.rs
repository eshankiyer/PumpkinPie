use crate::chunk_system::Chunk;
use crate::chunk_system::generation_cache::Cache;
use crate::generation::height_limit::HeightLimitView;
use crate::generation::proto_chunk::{GenerationCache, ProtoChunkCache};
use crate::lighting::storage::{get_block_light, get_sky_light, set_block_light, set_sky_light};
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::{Block, BlockDirection, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use std::collections::VecDeque;

use crate::ProtoChunk;

/// Returns the light dampening between two adjacent block states.
///
/// Vanilla's `LightEngine.getLightDampeningInto` returns the supplied opacity
/// unless the two touching occlusion faces close the shared face, in which case
/// it returns 16 (`LightEngine.java:50-60`).
#[must_use]
pub fn light_dampening_into(
    from_state: &'static pumpkin_data::BlockState,
    to_state: &'static pumpkin_data::BlockState,
    direction: BlockDirection,
    simple_opacity: u8,
) -> u8 {
    if pumpkin_data::light_shape_occludes(from_state, to_state, direction) {
        16
    } else {
        simple_opacity
    }
}

/// Trait to unify Block and Sky light logic
pub trait LightProvider {
    fn get_light(cache: &Cache, pos: BlockPos) -> u8;
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8);
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8;
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    );
    fn propagate_level(current_level: u8, opacity: u8, dir: BlockDirection) -> u8;
}

pub struct BlockLightProvider;
impl LightProvider for BlockLightProvider {
    #[inline]
    fn get_light(cache: &Cache, pos: BlockPos) -> u8 {
        get_block_light(cache, pos)
    }
    #[inline]
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8) {
        set_block_light(cache, pos, level);
    }
    #[inline]
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8 {
        chunk
            .light
            .block_light
            .get(section_idx)
            .map_or(0, |c| c.get(lx, ly, lz))
    }
    #[inline]
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    ) {
        if let Some(c) = chunk.light.block_light.get_mut(section_idx) {
            c.set(lx, ly, lz, level);
        }
    }
    #[inline]
    fn propagate_level(current_level: u8, opacity: u8, _dir: BlockDirection) -> u8 {
        current_level.saturating_sub(opacity.max(1))
    }
}

pub struct SkyLightProvider;
impl LightProvider for SkyLightProvider {
    #[inline]
    fn get_light(cache: &Cache, pos: BlockPos) -> u8 {
        get_sky_light(cache, pos)
    }
    #[inline]
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8) {
        set_sky_light(cache, pos, level);
    }
    #[inline]
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8 {
        chunk
            .light
            .sky_light
            .get(section_idx)
            .map_or(15, |c| c.get(lx, ly, lz))
    }
    #[inline]
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    ) {
        if let Some(c) = chunk.light.sky_light.get_mut(section_idx) {
            c.set(lx, ly, lz, level);
        }
    }
    #[inline]
    fn propagate_level(current_level: u8, opacity: u8, dir: BlockDirection) -> u8 {
        if current_level == 15 && dir == BlockDirection::Down && opacity == 0 {
            return 15;
        }

        current_level.saturating_sub(opacity.max(1))
    }
}

#[derive(Clone, Copy)]
pub struct PropagationEntry {
    pos: BlockPos,
    /// Vanilla `QueueEntry.increaseSkipOneDirection`: the direction the entry
    /// was reached from, which can never be brightened by it.
    skip_direction: Option<BlockDirection>,
    /// Vanilla `QueueEntry.getFromLevel`: the level the position held when
    /// this entry was queued. `skip_direction` is only valid while the stored
    /// level still equals it; vanilla drops such stale entries
    /// (`LightEngine.java:167`) and relies on the re-enqueued one, whereas the
    /// visited set here deduplicates, so a raised position instead propagates
    /// in every direction. Unused when `skip_direction` is `None`.
    level: u8,
}

/// Dense "currently queued" set over the cache's block volume.
///
/// A bit is set when a position is pushed onto the increase queue and cleared
/// again when it is popped, so a position whose level is raised again after it
/// was processed is re-queued (vanilla re-enqueues on every increase; a
/// visit-once set would leave light from a later, stronger source unspread).
/// Positions outside the tracked volume are never deduplicated: `test_and_set`
/// reports them as newly inserted so they are always enqueued.
pub struct VisitedBitSet {
    bits: Vec<u64>,
    min_x: i32,
    min_y: i32,
    min_z: i32,
    size_x: usize,
    size_y: usize,
    size_z: usize,
}

impl Default for VisitedBitSet {
    fn default() -> Self {
        Self::new()
    }
}

impl VisitedBitSet {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bits: Vec::new(),
            min_x: 0,
            min_y: 0,
            min_z: 0,
            size_x: 0,
            size_y: 0,
            size_z: 0,
        }
    }

    /// Makes the set cover the given volume. Existing bits are kept when the
    /// volume is unchanged (positions already queued stay deduplicated) and
    /// discarded when it changes, so stale bits never survive a re-layout.
    pub fn ensure_capacity(
        &mut self,
        min_x: i32,
        min_y: i32,
        min_z: i32,
        size_x: usize,
        size_y: usize,
        size_z: usize,
    ) {
        let total = size_x * size_y * size_z;
        let words = total.div_ceil(64);
        if self.min_x == min_x
            && self.min_y == min_y
            && self.min_z == min_z
            && self.size_x == size_x
            && self.size_y == size_y
            && self.size_z == size_z
            && self.bits.len() == words
        {
            return;
        }
        self.min_x = min_x;
        self.min_y = min_y;
        self.min_z = min_z;
        self.size_x = size_x;
        self.size_y = size_y;
        self.size_z = size_z;
        self.bits.clear();
        self.bits.resize(words, 0);
    }

    #[inline]
    pub fn clear(&mut self) {
        self.bits.fill(0);
    }

    #[inline]
    fn index(&self, x: i32, y: i32, z: i32) -> Option<usize> {
        let lx = x.wrapping_sub(self.min_x) as usize;
        let ly = y.wrapping_sub(self.min_y) as usize;
        let lz = z.wrapping_sub(self.min_z) as usize;
        if lx >= self.size_x || ly >= self.size_y || lz >= self.size_z {
            return None;
        }
        let idx = (ly * self.size_z + lz) * self.size_x + lx;
        (idx >> 6 < self.bits.len()).then_some(idx)
    }

    /// Marks the position as queued. Returns `true` if it was not already
    /// queued (or lies outside the tracked volume).
    #[inline]
    pub fn test_and_set(&mut self, x: i32, y: i32, z: i32) -> bool {
        let Some(idx) = self.index(x, y, z) else {
            return true;
        };
        let mask = 1u64 << (idx & 63);
        let w = &mut self.bits[idx >> 6];
        if *w & mask != 0 {
            return false;
        }
        *w |= mask;
        true
    }

    /// Clears the queued mark of the position.
    #[inline]
    pub fn remove(&mut self, x: i32, y: i32, z: i32) {
        if let Some(idx) = self.index(x, y, z) {
            self.bits[idx >> 6] &= !(1u64 << (idx & 63));
        }
    }

    #[inline]
    #[must_use]
    pub fn is_visited(&self, x: i32, y: i32, z: i32) -> bool {
        self.index(x, y, z)
            .is_some_and(|idx| self.bits[idx >> 6] & (1u64 << (idx & 63)) != 0)
    }
}

pub struct LightPropagator<P: LightProvider> {
    pub(crate) queue: VecDeque<PropagationEntry>,
    pub(crate) visited: VisitedBitSet,
    pub(crate) decrease_queue: VecDeque<(BlockPos, u8)>,
    _marker: std::marker::PhantomData<P>,
}

impl<P: LightProvider> LightPropagator<P> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(8192),
            visited: VisitedBitSet::new(),
            decrease_queue: VecDeque::new(),
            _marker: std::marker::PhantomData,
        }
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.visited.clear();
        self.decrease_queue.clear();
    }

    /// Sizes the queued-set to the cache's block volume.
    pub(crate) fn prepare_visited(&mut self, cache: &Cache) {
        let min_y = cache.bottom_y() as i32;
        let size_y = cache.height() as usize;
        let min_x = cache.x * 16;
        let min_z = cache.z * 16;
        let size_xz = (cache.size * 16) as usize;
        self.visited
            .ensure_capacity(min_x, min_y, min_z, size_xz, size_y, size_xz);
    }

    /// Core propagation logic (BFS).
    ///
    /// Reads and writes light directly through the light storage instead of a
    /// hashed shadow cache; the storage is the single source of truth.
    pub fn propagate(&mut self, cache: &mut Cache) {
        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;
        let min_y = cache.bottom_y() as i32;
        let max_y = min_y + cache.height() as i32;

        self.prepare_visited(cache);

        while let Some(entry) = self.queue.pop_front() {
            let pos = entry.pos;
            self.visited.remove(pos.0.x, pos.0.y, pos.0.z);

            let current_light = P::get_light(cache, pos);
            if current_light <= 1 {
                continue;
            }

            let from_state = cache.get_block_state(&pos.0).to_state();

            // The position may have been raised by another neighbour after it
            // was queued; its skip direction then points at a weaker node that
            // the stronger light must still reach.
            let skip_direction = entry
                .skip_direction
                .filter(|_| current_light == entry.level);
            for dir in BlockDirection::all() {
                if let Some(skip_dir) = skip_direction
                    && dir == skip_dir
                {
                    continue;
                }

                let neighbor_pos = pos.offset(dir.to_offset());
                let nx = neighbor_pos.0.x;
                let ny = neighbor_pos.0.y;
                let nz = neighbor_pos.0.z;

                // Skip neighbor if it's outside world bounds
                if ny < min_y || ny >= max_y {
                    continue;
                }

                let rel_x = (nx >> 4) - cache_x;
                let rel_z = (nz >> 4) - cache_z;
                if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                    continue;
                }

                let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                let local_x = (nx & 15) as usize;
                let local_z = (nz & 15) as usize;

                let section_idx = ((ny - min_y) >> 4) as usize;
                let local_y = (ny & 15) as usize;

                let (state_id, neighbor_light) = match &cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        let local_y_proto = ny - min_y;
                        let state_id =
                            c.get_block_state_raw(local_x as i32, local_y_proto, local_z as i32);
                        let light = P::get_light_proto(c, section_idx, local_x, local_y, local_z);
                        (state_id, light)
                    }
                    Chunk::Level(lvl) => {
                        let state_id = lvl
                            .section
                            .get_block_absolute_y(local_x, ny, local_z)
                            .unwrap_or(BlockStateId::AIR);
                        (state_id, P::get_light(cache, neighbor_pos))
                    }
                };
                let to_state = state_id.to_state();

                let new_level = P::propagate_level(current_light, to_state.opacity, dir);

                // Vanilla `getLightDampeningInto`: closed touching faces block
                // the step entirely.
                if new_level > neighbor_light
                    && !pumpkin_data::light_shape_occludes(from_state, to_state, dir)
                {
                    match &mut cache.chunks[chunk_idx] {
                        Chunk::Proto(c) => {
                            P::set_light_proto(
                                c,
                                section_idx,
                                local_x,
                                local_y,
                                local_z,
                                new_level,
                            );
                        }
                        Chunk::Level(_) => {
                            P::set_light(cache, neighbor_pos, new_level);
                        }
                    }

                    // Add to propagation queue if bright enough
                    if new_level > 1 && self.visited.test_and_set(nx, ny, nz) {
                        self.queue.push_back(PropagationEntry {
                            pos: neighbor_pos,
                            skip_direction: Some(dir.opposite()),
                            level: new_level,
                        });
                    }
                }
            }
        }
    }

    /// Handle light removal
    pub fn process_decrease_queue(&mut self, cache: &mut Cache) {
        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;

        self.prepare_visited(cache);

        while let Some((pos, old_val)) = self.decrease_queue.pop_front() {
            for dir in BlockDirection::all() {
                let neighbor_pos = pos.offset(dir.to_offset());

                let (cx, _rel) = neighbor_pos.chunk_and_chunk_relative_position();
                let rel_x = cx.x - cache_x;
                let rel_z = cx.y - cache_z;

                if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                    continue;
                }

                let neighbor_light = P::get_light(cache, neighbor_pos);
                if neighbor_light == 0 {
                    continue;
                }

                let state = cache.get_block_state(&neighbor_pos.0);
                let opacity = state.to_state().opacity;

                // Vanilla: a neighbour at most one level dimmer was lit by the
                // removed source (sky light additionally treats an undimmed
                // straight-down 15 as dependent); anything brighter is lit
                // from elsewhere and re-spreads into the darkened area.
                let predicted = P::propagate_level(old_val, opacity, dir);

                if neighbor_light == predicted || neighbor_light < old_val {
                    // Darken
                    P::set_light(cache, neighbor_pos, 0);
                    self.decrease_queue
                        .push_back((neighbor_pos, neighbor_light));
                } else if self.visited.test_and_set(
                    neighbor_pos.0.x,
                    neighbor_pos.0.y,
                    neighbor_pos.0.z,
                ) {
                    // Re-illuminate from this bright neighbor
                    self.queue.push_back(PropagationEntry {
                        pos: neighbor_pos,
                        skip_direction: None,
                        level: neighbor_light,
                    });
                }
            }
        }

        self.propagate(cache); // Re-propagate from survivors
    }
}

pub type BlockLightPropagator = LightPropagator<BlockLightProvider>;
pub type SkyLightPropagator = LightPropagator<SkyLightProvider>;

impl<P: LightProvider> Default for LightPropagator<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockLightPropagator {
    pub fn propagate_light(&mut self, cache: &mut Cache) {
        self.clear();

        let min_y = cache.bottom_y() as i32;
        let max_y = min_y + cache.height() as i32;
        let center_x = cache.x + (cache.size / 2);
        let center_z = cache.z + (cache.size / 2);

        let start_x = center_x * 16 - 1;
        let start_z = center_z * 16 - 1;
        let end_x = start_x + 18;
        let end_z = start_z + 18;

        self.prepare_visited(cache);

        for z in start_z..end_z {
            let rel_z = (z >> 4) - cache.z;
            let local_z = (z & 15) as usize;

            for x in start_x..end_x {
                let rel_x = (x >> 4) - cache.x;
                if rel_x < 0 || rel_x >= cache.size || rel_z < 0 || rel_z >= cache.size {
                    continue;
                }
                let chunk_idx = (rel_x * cache.size + rel_z) as usize;
                let local_x = (x & 15) as usize;

                match &mut cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        for y in min_y..max_y {
                            let local_y_proto = y - min_y;
                            let state_id = c.get_block_state_raw(
                                local_x as i32,
                                local_y_proto,
                                local_z as i32,
                            );
                            if state_id == BlockStateId::AIR {
                                continue;
                            }
                            let emission = state_id.to_state().luminance;
                            if emission > 0 {
                                let section_idx = (local_y_proto >> 4) as usize;
                                let local_y = (y & 15) as usize;
                                if section_idx < c.light.block_light.len() {
                                    c.light.block_light[section_idx]
                                        .set(local_x, local_y, local_z, emission);
                                }
                                if self.visited.test_and_set(x, y, z) {
                                    let pos = BlockPos(Vector3::new(x, y, z));
                                    // Block light propagates in all directions
                                    self.queue.push_back(PropagationEntry {
                                        pos,
                                        skip_direction: None,
                                        level: emission,
                                    });
                                }
                            }
                        }
                    }
                    Chunk::Level(lvl) => {
                        let mut light_engine = lvl
                            .light_engine
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        for y in min_y..max_y {
                            let state_id = lvl
                                .section
                                .get_block_absolute_y(local_x, y, local_z)
                                .unwrap_or(BlockStateId::AIR);
                            if state_id == BlockStateId::AIR {
                                continue;
                            }
                            let emission = state_id.to_state().luminance;
                            if emission > 0 {
                                let section_idx = ((y - min_y) >> 4) as usize;
                                let local_y = (y & 15) as usize;
                                if section_idx < light_engine.block_light.len() {
                                    light_engine.block_light[section_idx]
                                        .set(local_x, local_y, local_z, emission);
                                }
                                if self.visited.test_and_set(x, y, z) {
                                    let pos = BlockPos(Vector3::new(x, y, z));
                                    self.queue.push_back(PropagationEntry {
                                        pos,
                                        skip_direction: None,
                                        level: emission,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        self.propagate(cache);
    }
}

impl SkyLightPropagator {
    /// Lowest y of the column's direct-sky source run (vanilla
    /// `ChunkSkyLightSources`): scanning down from the top, the run ends at the
    /// first block that dampens light or whose touching faces close the edge.
    /// Computed from the block states rather than the `WORLD_SURFACE` heightmap,
    /// which disk chunks may lack.
    fn lowest_source_y(cache: &Cache, x: i32, z: i32, bottom_y: i32, max_y: i32) -> i32 {
        let mut top_state = Block::AIR.default_state;
        let mut top_y = max_y;

        for y in (bottom_y..max_y).rev() {
            let state = cache.get_block_state(&Vector3::new(x, y, z)).to_state();
            if state.opacity != 0
                || pumpkin_data::light_shape_occludes(top_state, state, BlockDirection::Down)
            {
                return top_y;
            }
            top_state = state;
            top_y = y;
        }

        bottom_y - 1
    }

    #[expect(clippy::too_many_lines)]
    pub fn convert_light(&mut self, cache: &mut Cache) {
        self.clear();

        let center_x = cache.x + (cache.size / 2);
        let center_z = cache.z + (cache.size / 2);
        let start_x = center_x * 16 - 1;
        let start_z = center_z * 16 - 1;
        let end_x = start_x + 18;
        let end_z = start_z + 18;

        let bottom_y = cache.bottom_y() as i32;
        let max_y = bottom_y + cache.height() as i32;

        self.prepare_visited(cache);

        // `source_y` per column of the 18x18 area, indexed `lx * 18 + lz`.
        let mut source_heights = [0i32; 18 * 18];

        for z in start_z..end_z {
            let chunk_z = z >> 4;
            let local_z = (z & 15) as usize;
            let lz = (z - start_z) as usize;

            for x in start_x..end_x {
                let chunk_x = x >> 4;
                let local_x = (x & 15) as usize;
                let lx = (x - start_x) as usize;

                let source_y = Self::lowest_source_y(cache, x, z, bottom_y, max_y);
                source_heights[lx * 18 + lz] = source_y;

                let rel_x = chunk_x - cache.x;
                let rel_z = chunk_z - cache.z;

                if rel_x < 0 || rel_x >= cache.size || rel_z < 0 || rel_z >= cache.size {
                    continue;
                }

                let chunk_idx = (rel_x * cache.size + rel_z) as usize;

                // Fill every direct-sky source node with 15 immediately.
                let source_local_y = (source_y.max(bottom_y) - bottom_y) as usize;
                let source_sec = source_local_y >> 4;
                let source_rem = source_local_y & 15;
                match &mut cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        let sky = &mut c.light.sky_light;
                        if source_sec < sky.len() {
                            sky[source_sec]
                                .set_column_y_range(local_x, local_z, source_rem, 16, 15);
                            for section in sky.iter_mut().skip(source_sec + 1) {
                                section.set_column_y_range(local_x, local_z, 0, 16, 15);
                            }
                        }
                    }
                    Chunk::Level(c) => {
                        let mut light_engine = c
                            .light_engine
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let sky = &mut light_engine.sky_light;
                        if source_sec < sky.len() {
                            sky[source_sec]
                                .set_column_y_range(local_x, local_z, source_rem, 16, 15);
                            for section in sky.iter_mut().skip(source_sec + 1) {
                                section.set_column_y_range(local_x, local_z, 0, 16, 15);
                            }
                        }
                    }
                }

                // Attenuate from the first non-source block downward.
                let mut light: i32 = 15;

                if source_y > bottom_y {
                    let mut above_state = if source_y >= max_y {
                        Block::AIR.default_state
                    } else {
                        cache
                            .get_block_state(&Vector3::new(x, source_y, z))
                            .to_state()
                    };
                    for y in (bottom_y..source_y).rev() {
                        let section_idx = ((y - bottom_y) >> 4) as usize;
                        let local_y = (y & 15) as usize;

                        let state = cache.get_block_state(&Vector3::new(x, y, z)).to_state();

                        // The direct column is blocked either by ordinary light
                        // dampening or by the pair of voxel faces that closes
                        // the edge. Vanilla's `SkyLightEngine` checks both
                        // (`LightEngine.shapeOccludes` and
                        // `ChunkSkyLightSources.isEdgeOccluded`).
                        if pumpkin_data::light_shape_occludes(
                            above_state,
                            state,
                            BlockDirection::Down,
                        ) {
                            light = 0;
                        } else {
                            light = light.saturating_sub(i32::from(state.opacity.max(1)));
                        }
                        above_state = state;

                        let light_val = if light <= 0 { 0 } else { light as u8 };

                        match &mut cache.chunks[chunk_idx] {
                            Chunk::Proto(c) => {
                                if section_idx < c.light.sky_light.len() {
                                    c.light.sky_light[section_idx]
                                        .set(local_x, local_y, local_z, light_val);
                                }
                            }
                            Chunk::Level(c) => {
                                let mut light_engine = c
                                    .light_engine
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if section_idx < light_engine.sky_light.len() {
                                    light_engine.sky_light[section_idx]
                                        .set(local_x, local_y, local_z, light_val);
                                }
                            }
                        }

                        // Early exit when light hits 0
                        if light <= 0 {
                            break;
                        }
                    }
                }
            }
        }

        // Enqueue horizontal propagation
        for z in start_z..end_z {
            let lz = (z - start_z) as usize;
            for x in start_x..end_x {
                let lx = (x - start_x) as usize;
                let top_y = source_heights[lx * 18 + lz];

                let north_top = if lz > 0 {
                    source_heights[lx * 18 + (lz - 1)]
                } else {
                    top_y
                };
                let south_top = if lz + 1 < 18 {
                    source_heights[lx * 18 + (lz + 1)]
                } else {
                    top_y
                };
                let west_top = if lx > 0 {
                    source_heights[(lx - 1) * 18 + lz]
                } else {
                    top_y
                };
                let east_top = if lx + 1 < 18 {
                    source_heights[(lx + 1) * 18 + lz]
                } else {
                    top_y
                };

                // We must check up to the highest neighbor to catch the "air sources"
                // `source_y` is a boundary, not an inclusive block coordinate.
                // Keep the scan half-open so a source at `max_y` never causes
                // a probe or enqueue outside the generation height limit.
                let max_check_y = top_y
                    .max(north_top)
                    .max(south_top)
                    .max(west_top)
                    .max(east_top)
                    .saturating_add(1)
                    .min(max_y);

                if max_check_y < bottom_y {
                    continue;
                }

                for y in (bottom_y..max_check_y).rev() {
                    let pos = BlockPos(Vector3::new(x, y, z));
                    let light = get_sky_light(cache, pos);

                    // Use continue, or only break if we are safely below all possible side-light
                    if light == 0 {
                        if y <= top_y {
                            break;
                        }
                        continue;
                    }

                    let is_at_surface = y == top_y;
                    let below_neighbor =
                        y < north_top || y < south_top || y < west_top || y < east_top;

                    if (is_at_surface || below_neighbor) && self.visited.test_and_set(x, y, z) {
                        // Everything above a source node is a 15 source too.
                        let skip_dir = (y >= top_y).then_some(BlockDirection::Up);

                        self.queue.push_back(PropagationEntry {
                            pos,
                            skip_direction: skip_dir,
                            level: light,
                        });
                    }
                }
            }
        }

        self.propagate(cache);
    }
}

pub struct LightEngine {
    block_light: BlockLightPropagator,
    sky_light: SkyLightPropagator,
}

impl LightEngine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            block_light: BlockLightPropagator::new(),
            sky_light: SkyLightPropagator::new(),
        }
    }

    pub fn initialize_light(
        &mut self,
        cache: &mut Cache,
        config: &LightingEngineConfig,
        has_skylight: bool,
    ) {
        if *config != LightingEngineConfig::Default {
            return;
        }

        let should_skip = {
            let center_chunk = cache.get_center_chunk();
            center_chunk.stage >= crate::chunk_system::chunk_state::StagedChunkEnum::Lighting
        };
        if should_skip {
            return;
        }

        if has_skylight {
            self.sky_light.convert_light(cache);
        }
        self.block_light.propagate_light(cache);

        self.block_light.clear();
        self.sky_light.clear();
    }

    pub fn update_block_light(
        &mut self,
        cache: &mut Cache,
        pos: BlockPos,
        old_luminance: u8,
        new_luminance: u8,
    ) {
        if old_luminance > new_luminance {
            let current_light = get_block_light(cache, pos);
            if current_light > 0 {
                self.block_light
                    .decrease_queue
                    .push_back((pos, current_light));
                set_block_light(cache, pos, 0);
            }
        }

        if new_luminance > 0 {
            set_block_light(cache, pos, new_luminance);
            self.block_light.prepare_visited(cache);
            if self
                .block_light
                .visited
                .test_and_set(pos.0.x, pos.0.y, pos.0.z)
            {
                self.block_light.queue.push_back(PropagationEntry {
                    pos,
                    skip_direction: None,
                    level: new_luminance,
                });
            }
        }
    }

    pub fn run_light_updates(&mut self, cache: &mut Cache) {
        if !self.block_light.decrease_queue.is_empty() {
            self.block_light.process_decrease_queue(cache);
        }
        if !self.block_light.queue.is_empty() {
            self.block_light.propagate(cache);
            self.block_light.visited.clear();
        }
        if !self.sky_light.decrease_queue.is_empty() {
            self.sky_light.process_decrease_queue(cache);
        }
        if !self.sky_light.queue.is_empty() {
            self.sky_light.propagate(cache);
            self.sky_light.visited.clear();
        }
    }
}

impl Default for LightEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod sky_light_heightmap_tests {
    use super::*;
    use crate::chunk::ChunkData;
    use crate::chunk::format::chunk_codec_tests::encode_terrain_chunk_without_world_surface;
    use crate::generation::get_world_gen;
    use crate::generation::proto_chunk::ProtoChunk;
    use pumpkin_data::Block;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::math::vector2::Vector2;
    use pumpkin_util::world_seed::Seed;

    /// A 3x3 cache of chunks all loaded from disk NBT that carries terrain but
    /// no `WORLD_SURFACE` heightmap, centered on chunk (0, 0).
    fn cache_from_heightmapless_disk_chunks() -> Cache {
        let world_gen = get_world_gen(
            Seed(42),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );

        let mut chunks = Vec::new();
        for dx in -1..=1 {
            for dz in -1..=1 {
                let bytes = encode_terrain_chunk_without_world_surface(dx, dz);
                let chunk_data = ChunkData::internal_from_bytes(&bytes, Vector2::new(dx, dz))
                    .expect("test chunk must parse");
                chunks.push(Chunk::Proto(Box::new(ProtoChunk::from_chunk_data(
                    &chunk_data,
                    &world_gen,
                ))));
            }
        }

        let mut cache = Cache::new(-1, -1, 3);
        cache.chunks = chunks;
        cache
    }

    /// A 3x3 cache of freshly generated proto chunks holding a synthetic ocean:
    /// stone from the world bottom up to `seabed_y`, water from `seabed_y + 1`
    /// up to `surface_y`, open air above.
    fn ocean_cache(seabed_y: i32, surface_y: i32) -> Cache {
        let world_gen = get_world_gen(
            Seed(42),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );

        let mut chunks = Vec::new();
        for dx in -1..=1 {
            for dz in -1..=1 {
                let mut proto = ProtoChunk::new(dx, dz, &world_gen);
                let bottom = proto.bottom_y() as i32;
                for x in (dx * 16)..(dx * 16 + 16) {
                    for z in (dz * 16)..(dz * 16 + 16) {
                        for y in bottom..=seabed_y {
                            proto.set_block_state(x, y, z, Block::STONE.default_state);
                        }
                        for y in (seabed_y + 1)..=surface_y {
                            proto.set_block_state(x, y, z, Block::WATER.default_state);
                        }
                    }
                }
                chunks.push(Chunk::Proto(Box::new(proto)));
            }
        }

        let mut cache = Cache::new(-1, -1, 3);
        cache.chunks = chunks;
        cache
    }

    /// Vanilla: water's `getLightBlock` is 1, and the sky light engine charges
    /// `max(1, opacity)` per step except straight down through a block that
    /// propagates sky light (which water does not). So a water column loses
    /// exactly one level per block: 15 in the air above the surface, 14 at the
    /// topmost water block, and 0 fifteen blocks below that. A deep ocean floor
    /// is genuinely pitch black. See <https://minecraft.wiki/w/Light>
    /// ("Sunlight ... decreases by one level for each block of water").
    #[test]
    fn sky_light_attenuates_one_level_per_water_block() {
        let surface_y = 62;
        let seabed_y = 20;
        let mut cache = ocean_cache(seabed_y, surface_y);
        let mut engine = LightEngine::new();
        engine.initialize_light(&mut cache, &LightingEngineConfig::Default, true);

        let at = |cache: &Cache, y: i32| get_sky_light(cache, BlockPos(Vector3::new(8, y, 8)));

        // Open air above the ocean surface.
        assert_eq!(at(&cache, surface_y + 1), 15, "air above the water surface");

        // One level per water block, down to darkness.
        for depth in 0..=14i32 {
            let y = surface_y - depth;
            assert_eq!(
                at(&cache, y),
                14 - depth as u8,
                "water at y={y} (depth {depth} below the surface)"
            );
        }

        // Fifteen blocks below the surface and everything under it is dark,
        // including the ocean floor.
        for y in (seabed_y..=(surface_y - 15)).rev() {
            assert_eq!(at(&cache, y), 0, "deep water / ocean floor at y={y}");
        }
    }

    /// Non-vacuity: the assertions above are not "everything is 0" or
    /// "everything is 15". A shallow pool lets a measurable, non-zero level
    /// reach the floor, and the value there is the depth-derived one.
    #[test]
    fn shallow_water_leaves_a_measurable_level_on_the_floor() {
        let surface_y = 62;
        let seabed_y = 57; // 5 water blocks: 58..=62
        let mut cache = ocean_cache(seabed_y, surface_y);
        let mut engine = LightEngine::new();
        engine.initialize_light(&mut cache, &LightingEngineConfig::Default, true);

        let at = |cache: &Cache, y: i32| get_sky_light(cache, BlockPos(Vector3::new(8, y, 8)));

        assert_eq!(at(&cache, surface_y + 1), 15);
        assert_eq!(at(&cache, 62), 14);
        assert_eq!(at(&cache, 58), 10, "lowest water block above the floor");
        assert_eq!(at(&cache, seabed_y), 0, "opaque stone floor");
    }

    #[test]
    fn deep_enclosed_block_stays_dark_without_a_world_surface_heightmap() {
        let mut cache = cache_from_heightmapless_disk_chunks();
        let mut engine = LightEngine::new();
        engine.initialize_light(&mut cache, &LightingEngineConfig::Default, true);

        // Sections -4..=3 are solid stone, so y = 0 is buried under 64 blocks of
        // it with no sky access. A missing `WORLD_SURFACE` heightmap used to
        // make `get_top_y` answer `min_y - 1`, i.e. "this column is empty", and
        // the producer then filled the whole column with 15 - straight through
        // the stone and out into neighbouring chunks.
        for pos in [
            BlockPos(Vector3::new(8, 0, 8)),
            BlockPos(Vector3::new(0, -60, 0)),
            BlockPos(Vector3::new(15, 32, 15)),
        ] {
            assert_eq!(
                get_sky_light(&cache, pos),
                0,
                "enclosed position {pos:?} must be dark"
            );
        }

        // The same run must still light open sky above the terrain, so the
        // assertions above are not just "everything is 0".
        assert_eq!(get_sky_light(&cache, BlockPos(Vector3::new(8, 100, 8))), 15);
    }

    #[test]
    fn initialization_can_disable_sky_light_for_ceiling_dimensions() {
        let mut cache = ocean_cache(20, 62);
        let mut engine = LightEngine::new();
        engine.initialize_light(&mut cache, &LightingEngineConfig::Default, false);

        assert_eq!(get_sky_light(&cache, BlockPos(Vector3::new(8, 100, 8))), 0);
        assert_eq!(
            get_block_light(&cache, BlockPos(Vector3::new(8, 100, 8))),
            0
        );
    }

    /// Vanilla `LightEngine.propagateIncreases` (`LightEngine.java:155-173`)
    /// ignores a queue entry whose stored level no longer matches the level it
    /// was queued with, so a node raised while queued spreads in every
    /// direction, including back toward the weaker node that first reached it
    /// (`BlockLightEngine.java:46-79`).
    #[test]
    fn light_raised_while_queued_spreads_back_toward_weaker_source() {
        // Stone up to y=0, open air above.
        let mut cache = ocean_cache(0, 0);
        let y = 64;
        let weak = BlockPos(Vector3::new(0, y, 0));
        let strong = BlockPos(Vector3::new(2, y, 0));
        set_block_light(&mut cache, weak, 5);
        set_block_light(&mut cache, strong, 15);

        let mut propagator = BlockLightPropagator::new();
        // The weak node is processed first: (1, y, 0) is queued at level 4
        // with its west side (toward `weak`) skipped, then raised to 14 by
        // `strong` before it is popped.
        for pos in [weak, strong] {
            propagator.queue.push_back(PropagationEntry {
                pos,
                skip_direction: None,
                level: get_block_light(&cache, pos),
            });
        }
        propagator.propagate(&mut cache);

        let at = |x: i32| get_block_light(&cache, BlockPos(Vector3::new(x, y, 0)));
        assert_eq!(at(1), 14);
        assert_eq!(
            at(0),
            13,
            "the 14 between the sources must spread back over the weak one"
        );
        assert_eq!(at(-1), 12);
    }

    #[test]
    fn light_dampening_uses_closed_adjacent_faces() {
        assert_eq!(
            light_dampening_into(
                Block::GRASS_BLOCK.default_state,
                Block::PISTON.default_state,
                BlockDirection::Up,
                0,
            ),
            16
        );
        assert_eq!(
            light_dampening_into(
                Block::GRASS_BLOCK.default_state,
                Block::AIR.default_state,
                BlockDirection::Up,
                0,
            ),
            0
        );
    }
}

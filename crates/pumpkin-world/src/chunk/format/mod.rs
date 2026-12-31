use std::{
    path::PathBuf,
    str::FromStr,
    sync::{
        RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use pumpkin_data::{Block, BlockStateId, chunk::ChunkStatus, fluid::Fluid};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::resource_location::{FromResourceLocation, ResourceLocation, ToResourceLocation};
use rustc_hash::FxHashMap;

use crate::{
    chunk::{
        ChunkEntityData, ChunkReadingError, ChunkSerializingError,
        format::anvil::{SingleChunkDataSerializer, WORLD_DATA_VERSION},
        io::{Dirtiable, file_manager::PathFromLevelFolder},
    },
    generation::section_coords,
    level::LevelFolder,
    tick::{ScheduledTick, TickPriority, scheduler::ChunkTickScheduler},
};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;

use super::{
    ChunkData, ChunkHeightmapType, ChunkHeightmaps, ChunkLight, ChunkParsingError, ChunkSections,
    palette::{BiomePalette, BlockPalette},
};
pub mod anvil;
pub mod linear;
pub mod pump;

impl SingleChunkDataSerializer for ChunkData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_bytes())
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl PathFromLevelFolder for ChunkData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.region_folder.join(file_name)
    }
}

impl Dirtiable for ChunkData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

/// The section stores `Y` as a byte, short, int or long depending on who wrote
/// the file. The datafixer writes ints. Reading only bytes would map every int
/// section to `Y = 0`, and they would overwrite each other.
fn section_y(section: &NbtCompound) -> i32 {
    use pumpkin_nbt::tag::NbtTag;

    match section.get("Y") {
        Some(NbtTag::Byte(value)) => i32::from(*value),
        Some(NbtTag::Short(value)) => i32::from(*value),
        Some(NbtTag::Int(value)) => *value,
        Some(NbtTag::Long(value)) => i32::try_from(*value).unwrap_or(0),
        _ => 0,
    }
}

/// What vanilla does when `yPos` is missing, for example after it upgrades a
/// world in place: the lowest section that stores biomes, and never above 0.
/// That gives `-4` in the Overworld and `0` in the Nether and End, which are
/// the section minimums of those dimensions.
fn lowest_biome_section_y(root_tag: &NbtCompound) -> Option<i32> {
    let sections = root_tag.get_list("sections")?;
    sections
        .iter()
        .filter_map(|tag| match tag {
            pumpkin_nbt::tag::NbtTag::Compound(compound) if compound.has("biomes") => {
                Some(section_y(compound))
            }
            _ => None,
        })
        .min()
        .map(|y| y.min(0))
}

fn extract_u16_array(tag: &pumpkin_nbt::tag::NbtTag) -> Option<Box<[BlockStateId]>> {
    match tag {
        pumpkin_nbt::tag::NbtTag::IntArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::ByteArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::LongArray(arr) => Some(
            arr.iter()
                .map(|&x| BlockStateId::new_or_air(x as u16))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::List(list) => {
            let ids: Box<[BlockStateId]> = list
                .iter()
                .map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Int(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::Short(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::Byte(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::Long(x) => BlockStateId::new_or_air(*x as u16),
                    pumpkin_nbt::tag::NbtTag::Compound(compound) => {
                        if let Ok(entry) =
                            crate::generation::structure::template::PaletteEntry::from_nbt_compound(
                                compound,
                            )
                            && let Some(state) =
                                crate::generation::structure::template::BlockStateResolver::resolve_simple(
                                    &entry,
                                )
                        {
                            return state.id;
                        }
                        BlockStateId::AIR
                    }
                    _ => BlockStateId::AIR,
                })
                .collect();
            Some(ids)
        }
        _ => None,
    }
}

fn extract_u8_array(tag: &pumpkin_nbt::tag::NbtTag) -> Option<Box<[u8]>> {
    match tag {
        pumpkin_nbt::tag::NbtTag::ByteArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        pumpkin_nbt::tag::NbtTag::IntArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        pumpkin_nbt::tag::NbtTag::List(list) => {
            let bytes: Box<[u8]> = list
                .iter()
                .map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Byte(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::Int(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::Short(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::String(s) => {
                        let name = s.strip_prefix("minecraft:").unwrap_or(s);
                        pumpkin_data::biome::Biome::from_name(name).map_or(0, |b| b.id)
                    }
                    _ => 0,
                })
                .collect();
            Some(bytes)
        }
        _ => None,
    }
}

fn parse_scheduled_tick<T>(nbt: &pumpkin_nbt::compound::NbtCompound) -> Option<ScheduledTick<T>>
where
    T: FromResourceLocation,
{
    let x = nbt.get_int("x")?;
    let y = nbt.get_int("y")?;
    let z = nbt.get_int("z")?;
    let delay = i64::from(nbt.get_int("t")?);
    let priority = TickPriority::try_from(nbt.get_int("p")?).ok()?;
    let res_loc_str = nbt.get_string("i")?;
    let res_loc = ResourceLocation::from_str(res_loc_str).ok()?;
    let value = T::from_resource_location(&res_loc)?;
    Some(ScheduledTick {
        delay,
        priority,
        position: BlockPos::new(x, y, z),
        value,
    })
}

/// Derives the sky light of a section whose `SkyLight` array was omitted from
/// the one directly above it, by taking that section's bottom 16x16 layer and
/// repeating it 16 times, as the chunk format specifies.
fn repeat_bottom_layer(above: &LightContainer) -> LightContainer {
    match above {
        // A uniform section's bottom layer is that same value everywhere.
        LightContainer::Empty(value) => LightContainer::Empty(*value),
        LightContainer::Full(data) => {
            // `LightContainer::index` is `y * 256 + z * 16 + x` at a nibble each,
            // so local y = 0 occupies the first 128 bytes.
            const LAYER_BYTES: usize = LightContainer::ARRAY_SIZE / LightContainer::DIM;
            let layer = &data[..LAYER_BYTES];
            let mut repeated = Vec::with_capacity(LightContainer::ARRAY_SIZE);
            for _ in 0..LightContainer::DIM {
                repeated.extend_from_slice(layer);
            }
            LightContainer::Full(repeated.into_boxed_slice())
        }
    }
}

impl ChunkData {
    #[allow(clippy::too_many_lines)]
    pub fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        let is_named = chunk_data.len() >= 3
            && chunk_data[0] == 0x0a
            && chunk_data[1] == 0x00
            && chunk_data[2] == 0x00;

        let mut cursor = std::io::Cursor::new(chunk_data);
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let nbt = if is_named {
            pumpkin_nbt::Nbt::read(&mut reader)
        } else {
            pumpkin_nbt::Nbt::read_unnamed(&mut reader)
        }
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;

        let root_tag = nbt.root_tag;
        let mut unknown_nbt = root_tag.clone();
        for key in [
            "DataVersion",
            "xPos",
            "zPos",
            "yPos",
            "Status",
            "Heightmaps",
            "sections",
            "block_ticks",
            "fluid_ticks",
            "block_entities",
            "isLightOn",
            "InhabitedTime",
        ] {
            unknown_nbt.child_tags.remove(key);
        }

        let x_pos = root_tag.get_int("xPos").ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing xPos".to_string())
        })?;
        let z_pos = root_tag.get_int("zPos").ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing zPos".to_string())
        })?;

        if x_pos != position.x || z_pos != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for chunk {},{} but got it for {},{}!",
                position.x, position.y, x_pos, z_pos,
            )));
        }

        // Vanilla omits yPos when it upgrades a world in place. It uses the
        // dimension minimum for such chunks, which is the lowest section that
        // stores biomes. Do the same instead of rejecting the chunk.
        let min_y_section = match root_tag.get_int("yPos") {
            Some(y_pos) => y_pos,
            None => lowest_biome_section_y(&root_tag).ok_or_else(|| {
                ChunkParsingError::ErrorDeserializingChunk("Missing yPos".to_string())
            })?,
        };

        let mut max_y_section = min_y_section as i8;
        if let Some(sections_list) = root_tag.get_list("sections") {
            for section_tag in sections_list {
                if let pumpkin_nbt::tag::NbtTag::Compound(section_compound) = section_tag {
                    let y = section_y(section_compound) as i8;
                    if y > max_y_section {
                        max_y_section = y;
                    }
                }
            }
        }

        let section_count = (max_y_section as i32 - min_y_section + 1).max(0) as usize;
        let mut block_lights = vec![LightContainer::Empty(0); section_count];
        let mut sky_lights = vec![LightContainer::Empty(0); section_count];
        let mut sky_light_present = vec![false; section_count];
        let mut block_palettes = vec![BlockPalette::default(); section_count];
        let mut biome_palettes = vec![BiomePalette::default(); section_count];
        let mut unknown_section_nbt = vec![NbtCompound::new(); section_count];

        if let Some(sections_list) = root_tag.get_list("sections") {
            for section_tag in sections_list {
                if let pumpkin_nbt::tag::NbtTag::Compound(section_compound) = section_tag {
                    let y = section_y(section_compound);
                    let index = (y - min_y_section) as usize;
                    if index >= section_count {
                        continue;
                    }

                    let mut unknown = section_compound.clone();
                    for key in ["Y", "BlockLight", "SkyLight"] {
                        unknown.child_tags.remove(key);
                    }
                    for key in ["block_states", "biomes"] {
                        match unknown.child_tags.get_mut(key) {
                            Some(pumpkin_nbt::tag::NbtTag::Compound(compound)) => {
                                compound.child_tags.remove("data");
                                compound.child_tags.remove("palette");
                            }
                            // Pumpkin serializes these known fields as compounds, so discard an
                            // incompatible representation rather than preventing the rewrite.
                            Some(_) => {
                                unknown.child_tags.remove(key);
                            }
                            None => {}
                        }
                    }
                    unknown_section_nbt[index] = unknown;

                    let block_light = section_compound
                        .get("BlockLight")
                        .and_then(|tag| tag.extract_byte_array())
                        .map(|arr| {
                            // SAFETY: `arr` is an `i8` slice (`&[i8]`). `u8` and `i8` have identical memory layout, alignment (1 byte), and lifetime.
                            unsafe {
                                Box::from(std::slice::from_raw_parts(
                                    arr.as_ptr().cast::<u8>(),
                                    arr.len(),
                                ))
                            }
                        });

                    let sky_light = section_compound
                        .get("SkyLight")
                        .and_then(|tag| tag.extract_byte_array())
                        .map(|arr| {
                            // SAFETY: `arr` is an `i8` slice (`&[i8]`). `u8` and `i8` have identical memory layout, alignment (1 byte), and lifetime.
                            unsafe {
                                Box::from(std::slice::from_raw_parts(
                                    arr.as_ptr().cast::<u8>(),
                                    arr.len(),
                                ))
                            }
                        });

                    block_lights[index] =
                        block_light.map_or(LightContainer::Empty(0), LightContainer::Full);
                    if let Some(sky_light) = sky_light {
                        sky_lights[index] = LightContainer::Full(sky_light);
                        sky_light_present[index] = true;
                    }

                    if let Some(bs_compound) = section_compound.get_compound("block_states") {
                        let data = bs_compound
                            .get_long_array("data")
                            .map(|arr| arr.to_vec().into_boxed_slice());
                        let palette = bs_compound
                            .get("palette")
                            .and_then(extract_u16_array)
                            .unwrap_or_else(|| vec![BlockStateId::AIR].into_boxed_slice());

                        block_palettes[index] =
                            BlockPalette::from_disk_nbt(ChunkSectionBlockStates { data, palette });
                    } else {
                        block_palettes[index] = BlockPalette::default();
                    }

                    if let Some(b_compound) = section_compound.get_compound("biomes") {
                        let data = b_compound
                            .get_long_array("data")
                            .map(|arr| arr.to_vec().into_boxed_slice());
                        let palette = b_compound
                            .get("palette")
                            .and_then(extract_u8_array)
                            .unwrap_or_else(|| vec![0].into_boxed_slice());

                        biome_palettes[index] =
                            BiomePalette::from_disk_nbt(ChunkSectionBiomes { data, palette });
                    } else {
                        biome_palettes[index] = BiomePalette::default();
                    }
                }
            }
        }

        // An omitted `SkyLight` array is not a stored "0", it is derived from the
        // section above. The chunk format specifies exactly how:
        //
        //   "If the sky light data for a section is omitted you should look at the
        //    light data of the section directly above it. Take the 16x16 layer at
        //    the bottom of that section and repeat that light data 16 times to
        //    recompute the data for the omitted section. If there is no section
        //    above the current one, you are at the top section of the chunk. The
        //    light data for this top section should be set as completely bright
        //    (0xF for each block)."
        //   -- https://minecraft.wiki/w/Chunk_format, `SkyLight`
        //
        // Repeating the *bottom layer* is not the same as cloning the whole array,
        // and the difference is only visible where the section above is not uniform
        // in y. An ocean is exactly that case: the section holding the water surface
        // carries a 15..0 vertical gradient, so cloning it downwards re-lights every
        // section beneath with a repeating 15..0 stripe and floods a seabed that must
        // be pitch black. Taking its bottom layer instead carries the 0 down, which is
        // both what the format says and what the light engine computed before saving.
        //
        // If no section in the chunk carries a `SkyLight` tag at all, this dimension
        // has no sky light and every section is dark (0).
        if let Some(top) = sky_light_present.iter().rposition(|&present| present) {
            for light in sky_lights.iter_mut().skip(top + 1) {
                *light = LightContainer::new_empty(15);
            }
            // Walking downwards means the section above is always resolved already,
            // and a repeated layer is uniform in y, so its own bottom layer is the
            // same layer - the rule chains correctly across runs of omitted sections.
            for i in (0..top).rev() {
                if !sky_light_present[i] {
                    sky_lights[i] = repeat_bottom_layer(&sky_lights[i + 1]);
                }
            }
        } else {
            for light in &mut sky_lights {
                *light = LightContainer::new_empty(0);
            }
        }

        // Assemble the LightEngine
        let light_engine = ChunkLight {
            block_light: block_lights.into_boxed_slice(),
            sky_light: sky_lights.into_boxed_slice(),
        };

        // Assemble the ChunkSections
        let min_y = section_coords::section_to_block(min_y_section);
        let (random_tick_sections, randomly_ticking_mask) =
            ChunkSections::build_random_tick_sections_cache(&block_palettes);
        let section = ChunkSections {
            block_sections: RwLock::new(block_palettes.into_boxed_slice()),
            random_tick_sections: RwLock::new(random_tick_sections),
            randomly_ticking_mask: std::sync::atomic::AtomicU32::new(randomly_ticking_mask),
            biome_sections: RwLock::new(biome_palettes.into_boxed_slice()),
            unknown_nbt: RwLock::new(unknown_section_nbt.into_boxed_slice()),
            min_y,
        };

        let mut heightmaps = ChunkHeightmaps::default();
        if let Some(h_compound) = root_tag.get_compound("Heightmaps") {
            // Vanilla `Heightmap.setRawData` (`Heightmap.java:126-133`) ignores malformed
            // arrays and primes the affected map from blocks; the load boundary keeps that
            // malformed data distinguishable from a valid empty heightmap.
            for (heightmap_type, key) in [
                (ChunkHeightmapType::WorldSurface, "WORLD_SURFACE"),
                (ChunkHeightmapType::MotionBlocking, "MOTION_BLOCKING"),
                (
                    ChunkHeightmapType::MotionBlockingNoLeaves,
                    "MOTION_BLOCKING_NO_LEAVES",
                ),
                (ChunkHeightmapType::OceanFloor, "OCEAN_FLOOR"),
            ] {
                if let Some(raw_data) = h_compound.get_long_array(key) {
                    heightmaps.set_raw_data(heightmap_type, raw_data);
                }
            }
        }
        let mut block_ticks = Vec::new();
        if let Some(list) = root_tag.get_list("block_ticks") {
            for tag in list {
                if let pumpkin_nbt::tag::NbtTag::Compound(compound) = tag
                    && let Some(tick) = parse_scheduled_tick::<&'static Block>(compound)
                {
                    block_ticks.push(tick);
                }
            }
        }

        let mut fluid_ticks = Vec::new();
        if let Some(list) = root_tag.get_list("fluid_ticks") {
            for tag in list {
                if let pumpkin_nbt::tag::NbtTag::Compound(compound) = tag
                    && let Some(tick) = parse_scheduled_tick::<&'static Fluid>(compound)
                {
                    fluid_ticks.push(tick);
                }
            }
        }

        let mut block_entities = FxHashMap::default();
        if let Some(list) = root_tag.get_list("block_entities") {
            for tag in list {
                if let pumpkin_nbt::tag::NbtTag::Compound(nbt) = tag {
                    let block_pos = block_entity_position_from_tag(position, nbt);
                    block_entities.insert(block_pos, nbt.clone());
                }
            }
        }

        let light_correct = root_tag.get_bool("isLightOn").unwrap_or(false);

        let status_str = root_tag.get_string("Status").unwrap_or("minecraft:empty");
        let status = match status_str {
            "minecraft:structure_starts" => ChunkStatus::StructureStarts,
            "minecraft:structure_references" => ChunkStatus::StructureReferences,
            "minecraft:biomes" => ChunkStatus::Biomes,
            "minecraft:noise" => ChunkStatus::Noise,
            "minecraft:surface" => ChunkStatus::Surface,
            "minecraft:carvers" => ChunkStatus::Carvers,
            "minecraft:features" => ChunkStatus::Features,
            "minecraft:initialize_light" => ChunkStatus::InitializeLight,
            "minecraft:light" => ChunkStatus::Light,
            "minecraft:spawn" => ChunkStatus::Spawn,
            "minecraft:full" => ChunkStatus::Full,
            _ => ChunkStatus::Empty,
        };

        let custom_data = root_tag
            .get_compound("PumpkinCustomData")
            .or_else(|| root_tag.get_compound("BukkitValues"))
            .cloned()
            .unwrap_or_default();

        let chunk = Self {
            section,
            heightmap: std::sync::Mutex::new(heightmaps),
            x: position.x,
            z: position.y,
            // This chunk is read from disk, so it has not been modified
            dirty: AtomicBool::new(false),
            block_ticks: ChunkTickScheduler::from_iter(block_ticks),
            fluid_ticks: ChunkTickScheduler::from_iter(fluid_ticks),
            pending_block_entities: std::sync::Mutex::new(block_entities),
            light_engine: std::sync::Mutex::new(light_engine),
            light_populated: AtomicBool::new(light_correct),
            status,
            blending_data: None,
            unknown_nbt,
            inhabited_time: AtomicU64::new(root_tag.get_long("InhabitedTime").unwrap_or(0) as u64),
            custom_data: std::sync::Mutex::new(custom_data),
        };

        chunk.prime_missing_heightmaps();

        Ok(chunk)
    }

    #[allow(clippy::expect_used, clippy::too_many_lines)]
    fn internal_to_bytes(&self) -> Bytes {
        use pumpkin_nbt::tag::NbtTag;

        fn extract_light_ref(light: Option<&LightContainer>) -> Option<&[u8]> {
            match light {
                Some(LightContainer::Full(data)) => Some(data.as_ref()),
                _ => None,
            }
        }

        let is_light_correct = self
            .light_populated
            .load(std::sync::atomic::Ordering::Relaxed);

        let block_entities_nbt = {
            let entities_guard = self
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entities_guard.values().cloned().collect::<Vec<_>>()
        };

        let light_lock = self
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let heightmap_lock = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_lock = self
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let biome_lock = self
            .section
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unknown_sections_lock = self
            .section
            .unknown_nbt
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let min_section_y = (self.section.min_y >> 4) as i8;

        let mut root_compound = self.unknown_nbt.clone();
        root_compound.put_int("DataVersion", WORLD_DATA_VERSION);
        root_compound.put_int("xPos", self.x);
        root_compound.put_int("zPos", self.z);
        root_compound.put_int("yPos", section_coords::block_to_section(self.section.min_y));

        let status_str = match self.status {
            ChunkStatus::Empty => "minecraft:empty",
            ChunkStatus::StructureStarts => "minecraft:structure_starts",
            ChunkStatus::StructureReferences => "minecraft:structure_references",
            ChunkStatus::Biomes => "minecraft:biomes",
            ChunkStatus::Noise => "minecraft:noise",
            ChunkStatus::Surface => "minecraft:surface",
            ChunkStatus::Carvers => "minecraft:carvers",
            ChunkStatus::Features => "minecraft:features",
            ChunkStatus::InitializeLight => "minecraft:initialize_light",
            ChunkStatus::Light => "minecraft:light",
            ChunkStatus::Spawn => "minecraft:spawn",
            ChunkStatus::Full => "minecraft:full",
        };
        root_compound.put_string("Status", status_str.to_string());

        let mut heightmaps_compound = NbtCompound::new();
        if let Some(ref arr) = heightmap_lock.world_surface {
            heightmaps_compound.put("WORLD_SURFACE", NbtTag::LongArray(arr.to_vec()));
        }
        if let Some(ref arr) = heightmap_lock.motion_blocking {
            heightmaps_compound.put("MOTION_BLOCKING", NbtTag::LongArray(arr.to_vec()));
        }
        if let Some(ref arr) = heightmap_lock.motion_blocking_no_leaves {
            heightmaps_compound.put("MOTION_BLOCKING_NO_LEAVES", NbtTag::LongArray(arr.to_vec()));
        }
        if let Some(ref arr) = heightmap_lock.ocean_floor {
            heightmaps_compound.put("OCEAN_FLOOR", NbtTag::LongArray(arr.to_vec()));
        }
        root_compound.put_compound("Heightmaps", heightmaps_compound);

        let mut sections_list = Vec::new();
        for i in 0..self.section.section_count() {
            let mut section_comp = unknown_sections_lock.get(i).cloned().unwrap_or_default();
            let y_val = i as i8 + min_section_y;
            section_comp.put_byte("Y", y_val);

            // block_states
            let block_states_nbt = block_lock[i].to_disk_nbt();
            let mut bs_comp = match section_comp.child_tags.remove("block_states") {
                Some(NbtTag::Compound(compound)) => compound,
                _ => NbtCompound::new(),
            };
            if let Some(ref data_arr) = block_states_nbt.data {
                bs_comp.put("data", NbtTag::LongArray(data_arr.to_vec()));
            }
            let palette_tags: Vec<NbtTag> = block_states_nbt
                .palette
                .iter()
                .map(|&id| {
                    let block = Block::from_state_id(id);
                    let mut comp = NbtCompound::new();
                    let name = if block.name.starts_with("minecraft:") {
                        block.name.to_string()
                    } else {
                        format!("minecraft:{}", block.name)
                    };
                    comp.put_string("Name", name);
                    if let Some(props) = block.properties(id) {
                        let prop_vec = props.to_props();
                        if !prop_vec.is_empty() {
                            let mut props_comp = NbtCompound::new();
                            for (k, v) in prop_vec {
                                props_comp.put_string(k, v.to_string());
                            }
                            comp.put_compound("Properties", props_comp);
                        }
                    }
                    NbtTag::Compound(comp)
                })
                .collect();
            bs_comp.put_list("palette", palette_tags);
            section_comp.put_compound("block_states", bs_comp);

            // biomes
            let biomes_nbt = biome_lock[i].to_disk_nbt();
            let mut b_comp = match section_comp.child_tags.remove("biomes") {
                Some(NbtTag::Compound(compound)) => compound,
                _ => NbtCompound::new(),
            };
            if let Some(ref data_arr) = biomes_nbt.data {
                b_comp.put("data", NbtTag::LongArray(data_arr.to_vec()));
            }
            let biome_palette_tags: Vec<NbtTag> = biomes_nbt
                .palette
                .iter()
                .map(|&val| {
                    let name = pumpkin_data::biome::Biome::from_id(val)
                        .map_or("plains", |b| b.registry_id);
                    let full_name = if name.starts_with("minecraft:") {
                        name.to_string()
                    } else {
                        format!("minecraft:{name}")
                    };
                    NbtTag::String(full_name.into())
                })
                .collect();
            b_comp.put_list("palette", biome_palette_tags);
            section_comp.put_compound("biomes", b_comp);

            // block_light
            if let Some(light_data) = extract_light_ref(light_lock.block_light.get(i)) {
                let bytes: Box<[i8]> = light_data.iter().map(|&x| x as i8).collect();
                section_comp.put("BlockLight", NbtTag::ByteArray(bytes));
            }

            // sky_light
            if let Some(light_data) = extract_light_ref(light_lock.sky_light.get(i)) {
                let bytes: Box<[i8]> = light_data.iter().map(|&x| x as i8).collect();
                section_comp.put("SkyLight", NbtTag::ByteArray(bytes));
            }

            sections_list.push(NbtTag::Compound(section_comp));
        }
        root_compound.put_list("sections", sections_list);

        let mut block_ticks_list = Vec::new();
        for tick in self.block_ticks.to_vec() {
            let mut tick_comp = NbtCompound::new();
            tick_comp.put_int("x", tick.position.0.x);
            tick_comp.put_int("y", tick.position.0.y);
            tick_comp.put_int("z", tick.position.0.z);
            tick_comp.put_int(
                "t",
                i32::try_from(tick.delay).expect("scheduled tick delay must fit vanilla's NBT int"),
            );
            tick_comp.put_int("p", tick.priority as i32);
            tick_comp.put_string("i", tick.value.to_resource_location());
            block_ticks_list.push(NbtTag::Compound(tick_comp));
        }
        root_compound.put_list("block_ticks", block_ticks_list);

        let mut fluid_ticks_list = Vec::new();
        for tick in self.fluid_ticks.to_vec() {
            let mut tick_comp = NbtCompound::new();
            tick_comp.put_int("x", tick.position.0.x);
            tick_comp.put_int("y", tick.position.0.y);
            tick_comp.put_int("z", tick.position.0.z);
            tick_comp.put_int(
                "t",
                i32::try_from(tick.delay).expect("scheduled tick delay must fit vanilla's NBT int"),
            );
            tick_comp.put_int("p", tick.priority as i32);
            tick_comp.put_string("i", tick.value.to_resource_location());
            fluid_ticks_list.push(NbtTag::Compound(tick_comp));
        }
        root_compound.put_list("fluid_ticks", fluid_ticks_list);

        let mut block_entities_list = Vec::new();
        for entity_comp in block_entities_nbt {
            block_entities_list.push(NbtTag::Compound(entity_comp));
        }
        root_compound.put_list("block_entities", block_entities_list);

        root_compound.put_bool("isLightOn", is_light_correct);
        root_compound.put_long(
            "InhabitedTime",
            self.inhabited_time.load(Ordering::Relaxed) as i64,
        );

        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !custom_data.is_empty() {
            root_compound.put_compound("PumpkinCustomData", custom_data.clone());
        }

        let nbt = pumpkin_nbt::Nbt::from(root_compound);
        nbt.write()
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: pumpkin_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<pumpkin_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }
}

/// Resolves a block entity's position like `BlockEntity.getPosFromTag`.
///
/// x/z are corrected into the chunk being read when malformed or migrated data
/// points at another chunk, while y is retained unchanged.
#[must_use]
pub fn block_entity_position_from_tag(base: Vector2<i32>, entity_tag: &NbtCompound) -> BlockPos {
    let x = entity_tag.get_int("x").unwrap_or(0);
    let y = entity_tag.get_int("y").unwrap_or(0);
    let z = entity_tag.get_int("z").unwrap_or(0);

    let resolved_x = if x.div_euclid(16) == base.x {
        x
    } else {
        base.x * 16 + x.rem_euclid(16)
    };
    let resolved_z = if z.div_euclid(16) == base.y {
        z
    } else {
        base.y * 16 + z.rem_euclid(16)
    };
    BlockPos::new(resolved_x, y, resolved_z)
}

impl PathFromLevelFolder for ChunkEntityData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.entities_folder.join(file_name)
    }
}

impl Dirtiable for ChunkEntityData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

impl SingleChunkDataSerializer for ChunkEntityData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_bytes())
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl ChunkEntityData {
    fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        let is_named = chunk_data.len() >= 3
            && chunk_data[0] == 0x0a
            && chunk_data[1] == 0x00
            && chunk_data[2] == 0x00;
        let mut cursor = std::io::Cursor::new(chunk_data);
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(
            pumpkin_nbt::deserializer::NbtStreamReader(&mut cursor),
        );
        let nbt = if is_named {
            pumpkin_nbt::Nbt::read(&mut reader)
        } else {
            pumpkin_nbt::Nbt::read_unnamed(&mut reader)
        }
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;

        let pos_array = match (nbt.get_int("Position-X"), nbt.get_int("Position-Z")) {
            (Some(x), Some(z)) => [x, z],
            _ => {
                if let Some(pumpkin_nbt::tag::NbtTag::IntArray(pos)) = nbt.get("Position") {
                    if pos.len() >= 2 {
                        [pos[0], pos[1]]
                    } else {
                        [0, 0]
                    }
                } else {
                    [0, 0]
                }
            }
        };

        if pos_array[0] != position.x || pos_array[1] != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for entity chunk {},{} but got it for {},{}!",
                position.x, position.y, pos_array[0], pos_array[1],
            )));
        }

        let entities = match nbt.get("Entities") {
            Some(pumpkin_nbt::tag::NbtTag::List(list)) => list
                .iter()
                .filter_map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Compound(c) => Some(c.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };

        Ok(Self {
            x: position.x,
            z: position.y,
            data: std::sync::Mutex::new(entities),
            dirty: AtomicBool::new(false),
        })
    }

    fn internal_to_bytes(&self) -> Bytes {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", WORLD_DATA_VERSION);
        root.put(
            "Position",
            pumpkin_nbt::tag::NbtTag::IntArray(vec![self.x, self.z]),
        );
        let entities_tag: Vec<pumpkin_nbt::tag::NbtTag> = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|c| pumpkin_nbt::tag::NbtTag::Compound(c.clone()))
            .collect();
        root.put_list("Entities", entities_tag);

        let nbt = pumpkin_nbt::Nbt::from(root);
        nbt.write()
    }
}

#[derive(Clone)]
pub struct ChunkSectionBiomes {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[u8]>,
}

#[derive(Clone)]
pub struct ChunkSectionBlockStates {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[BlockStateId]>,
}

#[derive(Debug, Clone)]
pub enum LightContainer {
    Empty(u8),
    Full(Box<[u8]>),
}

impl LightContainer {
    pub const DIM: usize = 16;
    pub const ARRAY_SIZE: usize = Self::DIM * Self::DIM * Self::DIM / 2;

    #[must_use]
    pub fn new_empty(default: u8) -> Self {
        assert!(default <= 15, "Default value must be between 0 and 15");
        Self::Empty(default)
    }

    #[must_use]
    pub fn new(data: Box<[u8]>) -> Self {
        assert!(
            data.len() == Self::ARRAY_SIZE,
            "Data length must be {}",
            Self::ARRAY_SIZE
        );
        Self::Full(data)
    }

    #[must_use]
    pub fn new_filled(default: u8) -> Self {
        assert!(default <= 15, "Default value must be between 0 and 15");
        let value = default << 4 | default;
        Self::Full([value; Self::ARRAY_SIZE].into())
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty(_))
    }

    #[inline]
    const fn index(x: usize, y: usize, z: usize) -> usize {
        y * 16 * 16 + z * 16 + x
    }

    #[inline]
    #[must_use]
    pub fn get(&self, x: usize, y: usize, z: usize) -> u8 {
        match self {
            Self::Full(data) => {
                let index = Self::index(x, y, z);
                (data[index >> 1] >> (4 * (index & 1))) & 0x0F
            }
            Self::Empty(default) => *default,
        }
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, z: usize, value: u8) {
        match self {
            Self::Full(data) => {
                let index = Self::index(x, y, z);
                let shift = 4 * (index & 1);
                let mask = 0x0F << shift;
                data[index >> 1] = (data[index >> 1] & !mask) | (value << shift);
            }
            Self::Empty(default) => {
                if value != *default {
                    *self = Self::new_filled(*default);
                    self.set(x, y, z, value);
                }
            }
        }
    }

    #[inline]
    pub fn set_column_y_range(
        &mut self,
        x: usize,
        z: usize,
        y_start: usize,
        y_end: usize,
        value: u8,
    ) {
        if y_start >= y_end {
            return;
        }
        match self {
            Self::Full(data) => {
                let shift = 4 * (x & 1);
                let mask = 0x0F << shift;
                let val = (value & 0x0F) << shift;
                let mut byte_idx = (y_start * 256 + z * 16 + x) >> 1;
                for _ in y_start..y_end {
                    data[byte_idx] = (data[byte_idx] & !mask) | val;
                    byte_idx += 128;
                }
            }
            Self::Empty(default) => {
                if value != *default {
                    *self = Self::new_filled(*default);
                    self.set_column_y_range(x, z, y_start, y_end, value);
                }
            }
        }
    }

    #[inline]
    pub fn fill(&mut self, value: u8) {
        // Match vanilla DataLayer.fill: a uniform layer stays implicit rather
        // than materializing a 2048-byte array. This matters for zero-filled
        // layers, which must remain absent from the client's data mask.
        *self = Self::new_empty(value);
    }
}

impl Default for LightContainer {
    fn default() -> Self {
        Self::new_empty(15)
    }
}

#[cfg(test)]
pub(crate) mod chunk_codec_tests {
    use super::*;
    use crate::chunk::ChunkHeightmapType;
    use pumpkin_nbt::tag::NbtTag;

    fn full_sky_light(value: u8) -> Box<[i8]> {
        let byte = ((value << 4) | value) as i8;
        vec![byte; LightContainer::ARRAY_SIZE].into_boxed_slice()
    }

    fn section(y: i8, sky_light: Option<u8>) -> NbtTag {
        let mut compound = NbtCompound::new();
        compound.put_byte("Y", y);
        if let Some(value) = sky_light {
            compound.put("SkyLight", NbtTag::ByteArray(full_sky_light(value)));
        }
        NbtTag::Compound(compound)
    }

    /// Encodes an overworld-shaped chunk whose lowest 8 sections are solid
    /// stone and which carries a `Heightmaps` compound *without* a
    /// `WORLD_SURFACE` entry - the shape vanilla writes for any chunk saved
    /// below `minecraft:full` that already contains terrain.
    pub fn encode_terrain_chunk_without_world_surface(chunk_x: i32, chunk_z: i32) -> Vec<u8> {
        encode_terrain_chunk_with_world_surface(chunk_x, chunk_z, None)
    }

    fn encode_terrain_chunk_with_world_surface(
        chunk_x: i32,
        chunk_z: i32,
        world_surface: Option<Vec<i64>>,
    ) -> Vec<u8> {
        const MIN_SECTION: i8 = -4;
        const MAX_SECTION: i8 = 19;
        const TOP_STONE_SECTION: i8 = 3;

        let stone = i32::from(Block::STONE.default_state.id.as_u16());

        let mut sections = Vec::new();
        for y in MIN_SECTION..=MAX_SECTION {
            let mut compound = NbtCompound::new();
            compound.put_byte("Y", y);
            if y <= TOP_STONE_SECTION {
                let mut block_states = NbtCompound::new();
                // Single-entry palette and no `data`: a uniform section.
                block_states.put("palette", NbtTag::IntArray(vec![stone]));
                compound.put_compound("block_states", block_states);
            }
            sections.push(NbtTag::Compound(compound));
        }

        let mut root = NbtCompound::new();
        root.put_int("xPos", chunk_x);
        root.put_int("zPos", chunk_z);
        root.put_int("yPos", i32::from(MIN_SECTION));
        root.put_list("sections", sections);
        root.put_string("Status", "minecraft:carvers".to_string());
        let mut heightmaps = NbtCompound::new();
        if let Some(world_surface) = world_surface {
            // `Heightmap.setRawData` receives the serialized long array
            // (`Heightmap.java:126-133`).
            heightmaps.put("WORLD_SURFACE", NbtTag::LongArray(world_surface));
        }
        // Present but empty, exactly as a pre-`full` vanilla chunk with no
        // status-eligible heightmap types is written.
        root.put_compound("Heightmaps", heightmaps);

        pumpkin_nbt::Nbt::from(root).write().to_vec()
    }

    #[test]
    fn missing_world_surface_heightmap_is_recomputed_from_blocks() {
        let bytes = encode_terrain_chunk_without_world_surface(0, 0);
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let min_y = chunk.section.min_y;
        let heightmap = chunk.heightmap.lock().unwrap();

        // Stone fills sections -4..=3, so the topmost non-air block is y = 63.
        // Without priming, `get` answers `min_y - 1` (-65), which reads as "this
        // column has no terrain at all" and makes the sky light producer flood
        // the entire column with 15.
        for (x, z) in [(0, 0), (7, 9), (15, 15)] {
            assert_eq!(
                heightmap.get(ChunkHeightmapType::WorldSurface, x, z, min_y),
                63,
                "column ({x}, {z}) must report its real surface, not the empty-column sentinel"
            );
        }
    }

    #[test]
    fn malformed_world_surface_heightmap_is_recomputed_from_blocks() {
        let bytes = encode_terrain_chunk_with_world_surface(0, 0, Some(vec![0]));
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let min_y = chunk.section.min_y;
        let heightmap = chunk.heightmap.lock().unwrap();

        // Vanilla `Heightmap.setRawData` (`Heightmap.java:126-133`) rejects the one-word array
        // before it can be read as heightmap storage.
        assert_eq!(
            heightmap.get(ChunkHeightmapType::WorldSurface, 0, 0, min_y),
            63
        );
    }

    fn encode_chunk(min_y_section: i32, sections: Vec<NbtTag>) -> Vec<u8> {
        let mut root = NbtCompound::new();
        root.put_int("xPos", 0);
        root.put_int("zPos", 0);
        root.put_int("yPos", min_y_section);
        root.put_list("sections", sections);
        root.put_bool("isLightOn", true);

        pumpkin_nbt::Nbt::from(root).write().to_vec()
    }

    #[test]
    fn missing_sky_light_above_terrain_derives_open_sky() {
        // Only the middle section carries a `SkyLight` tag, as a vanilla chunk
        // would for terrain with air above it.
        let sections = vec![
            section(0, None),
            section(1, Some(7)),
            section(2, None),
            section(3, None),
        ];
        let bytes = encode_chunk(0, sections);
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let light = chunk.light_engine.lock().unwrap();

        // Sections above the highest tagged section see open sky (15), not the
        // buggy default of reading a missing tag as `Empty(0)`.
        assert_eq!(light.sky_light[2].get(0, 0, 0), 15);
        assert_eq!(light.sky_light[3].get(0, 0, 0), 15);

        // A section below the highest tagged one with no tag of its own repeats
        // the nearest tagged layer above it, not a fixed default.
        assert_eq!(light.sky_light[0].get(0, 0, 0), 7);

        // The tagged section itself round-trips unchanged.
        assert_eq!(light.sky_light[1].get(0, 0, 0), 7);
    }

    /// Builds a `SkyLight` array whose value depends only on the local y layer,
    /// via `layer(local_y)`.
    fn graded_sky_light(layer: impl Fn(usize) -> u8) -> Box<[i8]> {
        let mut container = LightContainer::new_filled(0);
        for y in 0..16 {
            let value = layer(y);
            for z in 0..16 {
                for x in 0..16 {
                    container.set(x, y, z, value);
                }
            }
        }
        match container {
            LightContainer::Full(data) => data.iter().map(|&b| b as i8).collect(),
            LightContainer::Empty(_) => unreachable!(),
        }
    }

    fn section_with_sky_light(y: i8, sky_light: Box<[i8]>) -> NbtTag {
        let mut compound = NbtCompound::new();
        compound.put_byte("Y", y);
        compound.put("SkyLight", NbtTag::ByteArray(sky_light));
        NbtTag::Compound(compound)
    }

    /// An omitted `SkyLight` array repeats the *bottom* 16x16 layer of the
    /// section above, not a clone of that section's whole array.
    ///
    /// This is the ocean case. The section holding the water surface carries a
    /// vertical 15..0 gradient, and every section beneath it is uniformly dark,
    /// so the writer omits them. Cloning the gradient downwards re-lights the
    /// deep water and the seabed with a repeating 15..0 stripe - broadly lit,
    /// with no depth attenuation. Repeating the bottom layer carries the 0 down.
    #[test]
    fn omitted_sky_light_repeats_the_bottom_layer_not_the_whole_section() {
        // Section 1 is a water surface: local y = 15 sees open sky at 15 and each
        // block of water below costs one level, reaching 0 at local y = 0.
        let gradient = graded_sky_light(|y| y as u8);
        let sections = vec![
            section(0, None),
            section_with_sky_light(1, gradient),
            section(2, None),
        ];
        let bytes = encode_chunk(0, sections);
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let light = chunk.light_engine.lock().unwrap();

        // The tagged section round-trips unchanged.
        for y in 0..16 {
            assert_eq!(light.sky_light[1].get(3, y, 9), y as u8, "tagged layer {y}");
        }

        // The omitted section below is dark at every layer, because the bottom
        // layer of the section above is 0. Cloning the array instead would put
        // 15 at local y = 15 and a full gradient underneath it.
        for y in 0..16 {
            assert_eq!(
                light.sky_light[0].get(3, y, 9),
                0,
                "omitted section below the water surface must be dark at layer {y}"
            );
        }

        // Above the highest tagged section is still open sky, so this test is not
        // just asserting that everything is 0.
        assert_eq!(light.sky_light[2].get(3, 0, 9), 15);
    }

    /// Non-vacuity for the rule above: a non-zero bottom layer really is carried
    /// down, so `repeat_bottom_layer` is not just zeroing omitted sections.
    #[test]
    fn omitted_sky_light_carries_a_non_zero_bottom_layer_down() {
        // Bottom layer is 6, everything above it in the section is brighter.
        let gradient = graded_sky_light(|y| 6 + y as u8 / 2);
        let sections = vec![
            section(0, None),
            section_with_sky_light(1, gradient),
            section(2, None),
        ];
        let bytes = encode_chunk(0, sections);
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let light = chunk.light_engine.lock().unwrap();

        for y in 0..16 {
            assert_eq!(
                light.sky_light[0].get(11, y, 2),
                6,
                "omitted section must repeat the bottom layer value at layer {y}"
            );
        }
    }

    #[test]
    fn no_sky_light_tags_reads_as_dark_dimension() {
        // No section carries a `SkyLight` tag at all, as in a dimension without
        // sky light (e.g. the Nether). This must not be lit up as open sky.
        let sections = vec![section(0, None), section(1, None)];
        let bytes = encode_chunk(0, sections);
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let light = chunk.light_engine.lock().unwrap();

        assert_eq!(light.sky_light[0].get(0, 0, 0), 0);
        assert_eq!(light.sky_light[1].get(0, 0, 0), 0);
    }

    #[test]
    fn preserves_unknown_root_tags_when_reserializing() {
        let mut root = NbtCompound::new();
        root.put_int("xPos", 0);
        root.put_int("zPos", 0);
        root.put_int("yPos", 0);
        root.put_list("sections", vec![section(0, None)]);

        let mut future_data = NbtCompound::new();
        future_data.put_string("owner", "vanilla".to_string());
        root.put_compound("FutureData", future_data.clone());

        let bytes = pumpkin_nbt::Nbt::from(root).write();
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let encoded = chunk.internal_to_bytes();
        let mut cursor = std::io::Cursor::new(encoded.as_ref());
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let decoded = pumpkin_nbt::Nbt::read(&mut reader).unwrap();

        assert_eq!(
            decoded.root_tag.get_compound("FutureData"),
            Some(&future_data)
        );
        assert_eq!(
            decoded.root_tag.get_int("DataVersion"),
            Some(WORLD_DATA_VERSION)
        );
    }

    #[test]
    fn preserves_unknown_section_tags_when_reserializing() {
        let mut section_compound = NbtCompound::new();
        section_compound.put_byte("Y", 0);
        section_compound.put_string("FutureSectionField", "retained".to_string());

        let mut block_states = NbtCompound::new();
        block_states.put_list("palette", vec![NbtTag::Int(0)]);
        block_states.put_int("FutureBlockStatesField", 42);
        section_compound.put_compound("block_states", block_states);

        let mut biomes = NbtCompound::new();
        biomes.put_list("palette", vec![NbtTag::Byte(0)]);
        biomes.put_string("FutureBiomesField", "retained".to_string());
        section_compound.put_compound("biomes", biomes);

        let bytes = encode_chunk(0, vec![NbtTag::Compound(section_compound)]);
        let chunk = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
        let encoded = chunk.internal_to_bytes();
        let mut cursor = std::io::Cursor::new(encoded.as_ref());
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let decoded = pumpkin_nbt::Nbt::read(&mut reader).unwrap();
        let sections = decoded.root_tag.get_list("sections").unwrap();
        let NbtTag::Compound(section) = &sections[0] else {
            panic!("serialized section must be a compound");
        };

        assert_eq!(section.get_string("FutureSectionField"), Some("retained"));
        assert_eq!(
            section
                .get_compound("block_states")
                .and_then(|block_states| block_states.get_int("FutureBlockStatesField")),
            Some(42)
        );
        assert_eq!(
            section
                .get_compound("biomes")
                .and_then(|biomes| biomes.get_string("FutureBiomesField")),
            Some("retained")
        );
    }

    #[test]
    fn fill_keeps_uniform_light_layers_implicit() {
        let mut layer = LightContainer::new_filled(7);

        layer.fill(0);
        assert!(matches!(layer, LightContainer::Empty(0)));

        layer.fill(15);
        assert!(matches!(layer, LightContainer::Empty(15)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::Block;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_nbt::tag::NbtTag;

    fn test_section(y: i32, block: &str, with_biomes: bool) -> NbtCompound {
        let mut block_states = NbtCompound::new();
        let mut air = NbtCompound::new();
        air.put_string("Name", "minecraft:air".to_string());
        let mut solid = NbtCompound::new();
        solid.put_string("Name", block.to_string());
        block_states.put(
            "palette",
            NbtTag::List(vec![NbtTag::Compound(air), NbtTag::Compound(solid)]),
        );
        block_states.put("data", NbtTag::LongArray(vec![1; 256]));

        let mut section = NbtCompound::new();
        section.put_int("Y", y);
        section.put("block_states", NbtTag::Compound(block_states));
        if with_biomes {
            let mut biomes = NbtCompound::new();
            biomes.put(
                "palette",
                NbtTag::List(vec![NbtTag::String("minecraft:plains".into())]),
            );
            section.put("biomes", NbtTag::Compound(biomes));
        }
        section
    }

    fn test_chunk(sections: Vec<NbtCompound>) -> pumpkin_nbt::Nbt {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", 4903);
        root.put_int("xPos", 0);
        root.put_int("zPos", 0);
        root.put_string("Status", "minecraft:full".to_string());
        root.put(
            "sections",
            NbtTag::List(sections.into_iter().map(NbtTag::Compound).collect()),
        );
        pumpkin_nbt::Nbt::new(String::new(), root)
    }

    #[test]
    fn chunk_without_y_pos_uses_the_lowest_biome_section() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        // The datafixer writes Y as an int, so the test must too.
        let bytes = test_chunk(vec![test_section(-4, "minecraft:stone", true)]).write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("chunk without yPos parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, -64, 0),
            Some(Block::STONE.default_state.id)
        );
    }

    #[test]
    fn chunk_with_int_y_sections_keeps_every_section() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let bytes = test_chunk(vec![
            test_section(-4, "minecraft:stone", true),
            test_section(0, "minecraft:dirt", true),
        ])
        .write();
        let chunk = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("int Y chunk parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, -64, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::DIRT.default_state.id)
        );
    }

    #[test]
    fn chunk_with_mixed_numeric_y_tags_keeps_sections() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        // What a real upgraded chunk looks like: the map's own sections store Y
        // as a byte, the datafixer writes ints. The int section must still land
        // at its own height instead of collapsing to Y = 0.
        let mut byte_section = test_section(-4, "minecraft:air", true);
        byte_section.put_byte("Y", -4);

        let bytes = test_chunk(vec![
            byte_section,
            test_section(0, "minecraft:stone", true),
            test_section(4, "minecraft:dirt", true),
        ])
        .write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("mixed Y chunk parses");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 64, 0),
            Some(Block::DIRT.default_state.id)
        );
    }

    #[test]
    fn fallback_ignores_light_only_sections_below_zero() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        // Old worlds keep a light grid at Y = -1 after the upgrade. It has no
        // biomes and must not decide where the chunk starts.
        let mut light_section = NbtCompound::new();
        light_section.put_byte("Y", -1);
        light_section.put(
            "BlockLight",
            NbtTag::ByteArray(vec![0x0Fi8; 2048].into_boxed_slice()),
        );

        let bytes = test_chunk(vec![
            light_section,
            test_section(0, "minecraft:stone", true),
        ])
        .write();
        let chunk =
            ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("light section ignored");
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::STONE.default_state.id)
        );
        assert_eq!(chunk.section.get_block_absolute_y(0, -1, 0), None);
    }

    #[test]
    fn fallback_never_goes_above_zero() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let bytes = test_chunk(vec![test_section(1, "minecraft:stone", true)]).write();
        let chunk = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)).expect("caps at zero");
        // The only section sits at Y=1, so the cap has to bring the chunk down
        // to Y=0. Without the cap the chunk would start at Y=1 and a block at
        // Y=0 would be out of range.
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 0, 0),
            Some(Block::AIR.default_state.id)
        );
        assert_eq!(
            chunk.section.get_block_absolute_y(0, 16, 0),
            Some(Block::STONE.default_state.id)
        );
    }

    #[test]
    fn chunk_without_y_pos_or_biomes_still_fails() {
        use crate::chunk::ChunkData;
        use pumpkin_util::math::vector2::Vector2;

        let mut light_section = NbtCompound::new();
        light_section.put_byte("Y", -1);
        light_section.put(
            "BlockLight",
            NbtTag::ByteArray(vec![0x0Fi8; 2048].into_boxed_slice()),
        );

        let bytes = test_chunk(vec![light_section]).write();
        let Err(error) = ChunkData::from_bytes(&bytes, Vector2::new(0, 0)) else {
            panic!("chunk without yPos and without biomes must fail");
        };
        assert!(format!("{error:?}").contains("Missing yPos"));
    }

    #[test]
    fn extract_u16_array_from_vanilla_compound_palette() {
        let mut entry1 = NbtCompound::new();
        entry1.put_string("Name", "minecraft:stone".to_string());

        let mut entry2 = NbtCompound::new();
        entry2.put_string("Name", "minecraft:repeater".to_string());
        let mut props = NbtCompound::new();
        props.put_string("facing", "north".to_string());
        props.put_string("delay", "2".to_string());
        props.put_string("locked", "false".to_string());
        props.put_string("powered", "false".to_string());
        entry2.put_compound("Properties", props);

        let list_tag = NbtTag::List(vec![NbtTag::Compound(entry1), NbtTag::Compound(entry2)]);
        let result = extract_u16_array(&list_tag).expect("should extract palette");

        assert_eq!(result.len(), 2);
        assert_eq!(result[0], Block::STONE.default_state.id);

        let repeater_state = Block::REPEATER
            .from_properties(&[
                ("facing", "north"),
                ("delay", "2"),
                ("locked", "false"),
                ("powered", "false"),
            ])
            .to_state_id(&Block::REPEATER);
        assert_eq!(result[1], repeater_state);
    }

    #[test]
    fn extract_u8_array_from_vanilla_string_palette() {
        let list_tag = NbtTag::List(vec![
            NbtTag::String("minecraft:plains".to_string().into()),
            NbtTag::String("minecraft:the_void".to_string().into()),
        ]);
        let result = extract_u8_array(&list_tag).expect("should extract biome palette");

        assert_eq!(result.len(), 2);
        assert_eq!(
            result[0],
            pumpkin_data::biome::Biome::from_name("plains").unwrap().id
        );
        assert_eq!(
            result[1],
            pumpkin_data::biome::Biome::from_name("the_void")
                .unwrap()
                .id
        );
    }

    #[test]
    fn block_entity_position_is_corrected_into_chunk() {
        let mut tag = NbtCompound::new();
        tag.put_int("x", 33);
        tag.put_int("y", 70);
        tag.put_int("z", -17);

        assert_eq!(
            block_entity_position_from_tag(Vector2::new(-2, 3), &tag),
            BlockPos::new(-31, 70, 63)
        );
    }

    #[test]
    fn block_entity_position_defaults_missing_coordinates() {
        let tag = NbtCompound::new();

        assert_eq!(
            block_entity_position_from_tag(Vector2::new(4, -3), &tag),
            BlockPos::new(64, 0, -48)
        );
    }
}

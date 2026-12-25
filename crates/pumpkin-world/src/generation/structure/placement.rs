use pumpkin_data::structures::{
    ConcentricRingsStructurePlacement, FrequencyReductionMethod, RandomSpreadStructurePlacement,
    SpreadType, StructurePlacement, StructurePlacementCalculator, StructurePlacementType,
    StructureSet,
};
use pumpkin_util::{
    math::{floor_div, position::BlockPos, vector2::Vector2},
    random::{
        RandomGenerator, RandomImpl, get_large_feature_seed, get_region_seed,
        legacy_rand::LegacyRand,
    },
};
use std::f64::consts::PI;
use std::sync::OnceLock;

use crate::ProtoChunk;
use crate::biome::{ActiveBiomeSupplier, BiomeSupplier};
use crate::generation::{
    GlobalRandomConfig,
    noise::router::{
        multi_noise_sampler::{MultiNoiseSampler, MultiNoiseSamplerBuilderOptions},
        proto_noise_router::{ProtoMultiNoiseRouter, ProtoNoiseRouters},
    },
};
use dashmap::DashMap;
use pumpkin_data::biome::Biome;
use pumpkin_data::noise_router::BaseNoiseRouters;
use pumpkin_data::structures::StructureKeys;
use pumpkin_data::tag::{RegistryKey, get_tag_ids};

use super::structures::StructurePosition;
/// A thread-safe global cache for structures that require world-wide placement calculations
/// rather than localized chunk-based math (e.g., Strongholds using Concentric Rings).
///
/// This prevents chunk generation deadlocks by allowing chunks to query a pre-calculated
/// mathematical layout in `O(1)` time instead of triggering cascading chunk loads.
pub struct GlobalStructureCache {
    /// The ring positions of the strongholds, computed on first use.
    stronghold_chunks: OnceLock<Vec<(i32, i32)>>,
    /// What the ring positions are computed from; `None` when the biome source cannot
    /// generate a stronghold.
    stronghold_search: Option<StrongholdSearch>,
    /// Memoized structure starts, keyed by (structure, start chunk x, start chunk z).
    ///
    /// A jigsaw structure's placement is fully determined by its start chunk and the
    /// world seed, so it is computed once here instead of being recomputed for every
    /// surrounding chunk whose structure references overlap it.
    structure_starts: OnceLock<DashMap<(StructureKeys, i32, i32), Option<StructurePosition>>>,
}

/// The generator state that `ChunkGeneratorStructureState.generateRingPositions` reads.
pub struct StrongholdSearch {
    pub seed: u64,
    pub legacy_random_source: bool,
    pub base_router: &'static BaseNoiseRouters,
    pub biome_supplier: ActiveBiomeSupplier,
}

impl StrongholdSearch {
    /// Calculates the ring positions of the stronghold structure set.
    ///
    /// Runs on scoped threads rather than on rayon: the result is awaited inside a `OnceLock`
    /// by the generation workers, and a rayon worker that waits steals other chunk jobs, which
    /// could ask for the same `OnceLock` again on the same thread.
    fn run(&self) -> Vec<(i32, i32)> {
        let StructurePlacementType::ConcentricRings(placement) =
            &StructureSet::STRONGHOLDS.placement.placement_type
        else {
            return Vec::new();
        };
        let random_config = GlobalRandomConfig::new(self.seed, self.legacy_random_source);
        let routers = ProtoNoiseRouters::generate(self.base_router, &random_config);
        let preferred_biomes = preferred_biomes(placement);
        let mut tasks = ring_tasks(self.seed, placement);

        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let tasks_per_thread = tasks.len().div_ceil(threads).max(1);
        std::thread::scope(|scope| {
            let workers: Vec<_> = tasks
                .chunks_mut(tasks_per_thread)
                .map(|tasks| {
                    let multi_noise = &routers.multi_noise;
                    scope.spawn(move || {
                        find_ring_positions(
                            tasks,
                            &self.biome_supplier,
                            preferred_biomes,
                            multi_noise,
                        )
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| match worker.join() {
                    Ok(positions) => positions,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        })
    }
}

struct RingTask {
    initial_x: i32,
    initial_z: i32,
    search_random: LegacyRand,
}

fn preferred_biomes(placement: &ConcentricRingsStructurePlacement) -> &'static [u16] {
    get_tag_ids(
        RegistryKey::WorldgenBiome,
        placement
            .preferred_biomes
            .strip_prefix('#')
            .unwrap_or(placement.preferred_biomes),
    )
    .unwrap_or(&[])
}

/// The sequential part of `ChunkGeneratorStructureState.generateRingPositions`: the unbiased
/// position of every ring entry plus the random forked for its biome search.
fn ring_tasks(seed: u64, placement: &ConcentricRingsStructurePlacement) -> Vec<RingTask> {
    let distance = f64::from(placement.distance);
    let count = placement.count;
    let mut spread = placement.spread;

    let mut random = LegacyRand::from_seed(seed);
    let mut angle = random.next_f64() * PI * 2.0;
    let mut position_in_circle = 0;
    let mut circle = 0;

    let mut tasks = Vec::with_capacity(count as usize);
    for i in 0..count {
        let dist = 4.0 * distance
            + distance * f64::from(circle) * 6.0
            + (random.next_f64() - 0.5) * (distance * 2.5);
        tasks.push(RingTask {
            initial_x: (angle.cos() * dist + 0.5).floor() as i32,
            initial_z: (angle.sin() * dist + 0.5).floor() as i32,
            // `LegacyRandomSource.fork`
            search_random: LegacyRand::from_seed(random.next_i64() as u64),
        });

        angle += (PI * 2.0) / f64::from(spread);
        position_in_circle += 1;
        if position_in_circle == spread {
            circle += 1;
            position_in_circle = 0;
            spread += 2 * spread / (circle + 1);
            spread = spread.min(count - i);
            angle += random.next_f64() * PI * 2.0;
        }
    }
    tasks
}

/// Moves every ring entry to a random preferred biome within 112 blocks, as
/// `BiomeSource.findBiomeHorizontal` (and its `FixedBiomeSource` override) does.
fn find_ring_positions(
    tasks: &mut [RingTask],
    supplier: &ActiveBiomeSupplier,
    preferred_biomes: &[u16],
    multi_noise: &ProtoMultiNoiseRouter,
) -> Vec<(i32, i32)> {
    const SEARCH_RADIUS: i32 = 112;

    let options = MultiNoiseSamplerBuilderOptions::new(0, 0, 0);
    let mut sampler = MultiNoiseSampler::generate(multi_noise, &options);
    let is_preferred = |biome: &Biome| preferred_biomes.contains(&u16::from(biome.id));

    tasks
        .iter_mut()
        .map(|task| {
            let origin_x = (task.initial_x << 4) + 8;
            let origin_z = (task.initial_z << 4) + 8;
            let random = &mut task.search_random;
            let mut result = None;

            if let ActiveBiomeSupplier::Fixed(source) = supplier {
                if is_preferred(source.biome) {
                    let x =
                        origin_x - SEARCH_RADIUS + random.next_bounded_i32(SEARCH_RADIUS * 2 + 1);
                    let z =
                        origin_z - SEARCH_RADIUS + random.next_bounded_i32(SEARCH_RADIUS * 2 + 1);
                    result = Some((x >> 4, z >> 4));
                }
            } else {
                let quart_radius = SEARCH_RADIUS >> 2;
                let mut found = 0;
                for z in -quart_radius..=quart_radius {
                    for x in -quart_radius..=quart_radius {
                        let quart_x = (origin_x >> 2) + x;
                        let quart_z = (origin_z >> 2) + z;
                        if is_preferred(supplier.biome(quart_x, 0, quart_z, &mut sampler)) {
                            if result.is_none() || random.next_bounded_i32(found + 1) == 0 {
                                result = Some((quart_x >> 2, quart_z >> 2));
                            }
                            found += 1;
                        }
                    }
                }
            }

            result.unwrap_or((task.initial_x, task.initial_z))
        })
        .collect()
}

impl GlobalStructureCache {
    /// Creates a structure cache for a world without strongholds.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stronghold_chunks: OnceLock::new(),
            stronghold_search: None,
            structure_starts: OnceLock::new(),
        }
    }

    /// Creates a structure cache whose stronghold positions come from `search`. As vanilla's
    /// `ChunkGeneratorStructureState.generatePositions`, it has none when no structure of the
    /// set can generate in a biome of the source.
    #[must_use]
    pub fn with_stronghold_search(search: StrongholdSearch) -> Self {
        let can_generate = match &search.biome_supplier {
            ActiveBiomeSupplier::MultiNoise(source) => !source.is_nether(),
            ActiveBiomeSupplier::End(_) => false,
            ActiveBiomeSupplier::Fixed(source) => {
                ProtoChunk::get_allowed_biomes(&StructureSet::STRONGHOLDS)
                    .contains(&u16::from(source.biome.id))
            }
        };
        Self {
            stronghold_search: can_generate.then_some(search),
            ..Self::new()
        }
    }

    /// The start chunks of all strongholds. The first call computes them.
    pub fn get_stronghold_chunks(&self) -> &[(i32, i32)] {
        self.stronghold_chunks.get_or_init(|| {
            self.stronghold_search
                .as_ref()
                .map_or_else(Vec::new, StrongholdSearch::run)
        })
    }

    /// Returns the memoized structure start for the given structure and start chunk,
    /// computing it via `compute` on the first request and caching the result.
    ///
    /// Because a structure's placement depends only on its start chunk and the world
    /// seed, every chunk whose references overlap that structure can reuse the cached
    /// result instead of re-running the expensive jigsaw expansion.
    pub fn get_or_compute_structure_start(
        &self,
        key: StructureKeys,
        chunk_x: i32,
        chunk_z: i32,
        compute: impl FnOnce() -> Option<StructurePosition>,
    ) -> Option<StructurePosition> {
        let cache = self.structure_starts.get_or_init(DashMap::new);
        if let Some(cached) = cache.get(&(key, chunk_x, chunk_z)) {
            return cached.value().clone();
        }
        let computed = compute();
        cache.insert((key, chunk_x, chunk_z), computed.clone());
        computed
    }
}

impl Default for GlobalStructureCache {
    fn default() -> Self {
        Self::new()
    }
}

#[must_use]
pub fn should_generate_structure(
    placement: &StructurePlacement,
    calculator: &StructurePlacementCalculator,
    chunk_x: i32,
    chunk_z: i32,
    global_cache: &GlobalStructureCache,
) -> bool {
    is_start_chunk(
        &placement.placement_type,
        calculator,
        chunk_x,
        chunk_z,
        placement.salt,
        global_cache,
    ) && apply_frequency_reduction(
        placement.frequency_reduction_method,
        calculator.seed,
        chunk_x,
        chunk_z,
        placement.salt,
        placement.frequency.unwrap_or(1.0),
    ) && !placement.exclusion_zone.as_ref().is_some_and(|zone| {
        let set_name = zone
            .other_set
            .strip_prefix("minecraft:")
            .unwrap_or(zone.other_set);
        StructureSet::get(set_name).is_some_and(|set| {
            (chunk_x - zone.chunk_count..=chunk_x + zone.chunk_count).any(|x| {
                (chunk_z - zone.chunk_count..=chunk_z + zone.chunk_count).any(|z| {
                    should_generate_structure(&set.placement, calculator, x, z, global_cache)
                })
            })
        })
    })
}

fn apply_frequency_reduction(
    method: Option<FrequencyReductionMethod>,
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
    frequency: f32,
) -> bool {
    if frequency >= 1.0 {
        return true;
    }

    let method = method.unwrap_or(FrequencyReductionMethod::Default);
    should_generate_frequency(method, seed, chunk_x, chunk_z, salt, frequency)
}

fn should_generate_frequency(
    method: FrequencyReductionMethod,
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
    frequency: f32,
) -> bool {
    match method {
        FrequencyReductionMethod::Default => {
            let region_seed = get_region_seed(seed as u64, salt as i32, chunk_x, chunk_z as u32);
            let mut random = LegacyRand::from_seed(region_seed);
            random.next_f32() < frequency
        }
        FrequencyReductionMethod::LegacyType1 => {
            let x = chunk_x >> 4;
            let z = chunk_z >> 4;
            let mut random = LegacyRand::from_seed((i64::from(x ^ (z << 4)) ^ seed) as u64);
            random.next_i32();
            random.next_bounded_i32((1.0 / frequency) as i32) == 0
        }
        FrequencyReductionMethod::LegacyType2 => {
            let region_seed = get_region_seed(seed as u64, chunk_x, chunk_z, 10387320);
            let mut random = LegacyRand::from_seed(region_seed);
            random.next_f32() < frequency
        }
        // `legacyProbabilityReducerWithDouble` (`StructurePlacement.java:110-114`):
        // `setLargeFeatureSeed(seed, x, z)` then `nextDouble() < probability`.
        FrequencyReductionMethod::LegacyType3 => {
            let large_feature_seed = get_large_feature_seed(seed as u64, chunk_x, chunk_z);
            let mut random = LegacyRand::from_seed(large_feature_seed);
            random.next_f64() < f64::from(frequency)
        }
    }
}

fn is_start_chunk(
    placement_type: &StructurePlacementType,
    calculator: &StructurePlacementCalculator,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
    global_cache: &GlobalStructureCache,
) -> bool {
    match placement_type {
        StructurePlacementType::RandomSpread(placement) => {
            is_start_chunk_random_spread(placement, calculator, chunk_x, chunk_z, salt)
        }
        StructurePlacementType::ConcentricRings(_) => global_cache
            .get_stronghold_chunks()
            .contains(&(chunk_x, chunk_z)),
    }
}

/// Predicts the exact chunk (X, Z) where a structure will attempt to spawn in a given Region (rx, rz).
#[must_use]
pub fn get_structure_chunk_in_region(
    placement: &RandomSpreadStructurePlacement,
    seed: i64,
    rx: i32,
    rz: i32,
    salt: u32,
) -> (i32, i32) {
    let region_seed = get_region_seed(seed as u64, rx, rz, salt);
    let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(region_seed));

    let bound = placement.spacing - placement.separation;
    let spread_type = placement.spread_type.unwrap_or(SpreadType::Linear);

    let rand_x = spread_type.get(&mut random, bound);
    let rand_z = spread_type.get(&mut random, bound);

    (
        rx * placement.spacing + rand_x,
        rz * placement.spacing + rand_z,
    )
}

fn get_start_chunk_random_spread(
    placement: &RandomSpreadStructurePlacement,
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
) -> (i32, i32) {
    // 1. Find the region
    let rx = floor_div(chunk_x, placement.spacing);
    let rz = floor_div(chunk_z, placement.spacing);

    // 2. Get the structure chunk for that region
    get_structure_chunk_in_region(placement, seed, rx, rz, salt)
}

fn is_start_chunk_random_spread(
    placement: &RandomSpreadStructurePlacement,
    calculator: &StructurePlacementCalculator,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
) -> bool {
    let pos = get_start_chunk_random_spread(placement, calculator.seed, chunk_x, chunk_z, salt);
    (chunk_x == pos.0) && (chunk_z == pos.1)
}

/// Port of `StructurePlacement.getLocatePos` (StructurePlacement.java:98-100).
/// Returns the block position where the structure should be located for a given chunk position.
#[must_use]
pub const fn get_locate_pos(placement: &StructurePlacement, chunk_pos: Vector2<i32>) -> BlockPos {
    // Vanilla: new BlockPos(chunkPos.getMinBlockX(), 0, chunkPos.getMinBlockZ()).offset(this.locateOffset())
    // ChunkPos.getMinBlockX() = chunk_x << 4, getMinBlockZ() = chunk_z << 4
    BlockPos::new(
        (chunk_pos.x << 4) + placement.locate_offset.0.x,
        placement.locate_offset.0.y,
        (chunk_pos.y << 4) + placement.locate_offset.0.z,
    )
}

/// Port of `StructurePlacement.applyAdditionalChunkRestrictions` (StructurePlacement.java:88-90).
/// Checks frequency-based restrictions for structure generation.
#[must_use]
pub fn apply_additional_chunk_restrictions(
    placement: &StructurePlacement,
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
) -> bool {
    apply_frequency_reduction(
        placement.frequency_reduction_method,
        seed,
        chunk_x,
        chunk_z,
        placement.salt,
        placement.frequency.unwrap_or(1.0),
    )
}

/// Port of `StructurePlacement.applyInteractionsWithOtherStructures` (StructurePlacement.java:92-94).
/// Checks exclusion zone restrictions against other structures.
#[must_use]
pub fn apply_interactions_with_other_structures(
    placement: &StructurePlacement,
    calculator: &StructurePlacementCalculator,
    chunk_x: i32,
    chunk_z: i32,
    global_cache: &GlobalStructureCache,
) -> bool {
    placement.exclusion_zone.as_ref().is_none_or(|zone| {
        let set_name = zone
            .other_set
            .strip_prefix("minecraft:")
            .unwrap_or(zone.other_set);
        StructureSet::get(set_name).is_none_or(|set| {
            !(chunk_x - zone.chunk_count..=chunk_x + zone.chunk_count).any(|x| {
                (chunk_z - zone.chunk_count..=chunk_z + zone.chunk_count).any(|z| {
                    should_generate_structure(&set.placement, calculator, x, z, global_cache)
                })
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use pumpkin_data::structures::{
        RandomSpreadStructurePlacement, StructurePlacementCalculator, StructureSet,
    };
    use pumpkin_util::random::{
        RandomGenerator, RandomImpl, get_region_seed, legacy_rand::LegacyRand,
    };

    use crate::biome::{ActiveBiomeSupplier, FixedBiomeSupplier};
    use crate::generation::{
        GlobalRandomConfig,
        noise::router::proto_noise_router::ProtoNoiseRouters,
        structure::placement::{
            GlobalStructureCache, StrongholdSearch, apply_additional_chunk_restrictions,
            apply_frequency_reduction, find_ring_positions, get_locate_pos,
            get_start_chunk_random_spread, is_start_chunk, preferred_biomes, ring_tasks,
            should_generate_structure,
        },
    };
    use pumpkin_data::{
        biome::Biome,
        dimension::Dimension,
        noise_router::BaseNoiseRouters,
        structures::{StructurePlacement, StructurePlacementType},
    };
    use pumpkin_util::math::{position::BlockPos, vector2::Vector2};

    /// The first six stronghold ring positions for `seed`.
    fn first_ring_positions(seed: u64, supplier: &ActiveBiomeSupplier) -> Vec<(i32, i32)> {
        let StructurePlacementType::ConcentricRings(placement) =
            &StructureSet::STRONGHOLDS.placement.placement_type
        else {
            panic!("strongholds use concentric rings");
        };
        let routers = ProtoNoiseRouters::generate(
            BaseNoiseRouters::from_dimension(&Dimension::OVERWORLD),
            &GlobalRandomConfig::new(seed, false),
        );
        let mut tasks = ring_tasks(seed, placement);
        assert_eq!(tasks.len(), 128);
        find_ring_positions(
            &mut tasks[..6],
            supplier,
            preferred_biomes(placement),
            &routers.multi_noise,
        )
    }

    /// Reference values from the real vanilla 26.2 classes: a throwaway Java program on the
    /// `server-26.2.jar` classpath called `ChunkGeneratorStructureState.generateRingPositions`
    /// with the overworld biome source and with a plains `FixedBiomeSource`.
    #[test]
    fn stronghold_rings_match_vanilla() {
        let overworld = ActiveBiomeSupplier::from_dimension(&Dimension::OVERWORLD);
        assert_eq!(
            first_ring_positions(0, &overworld),
            [
                (-13, -106),
                (125, 57),
                (-87, 71),
                (-73, -346),
                (223, -203),
                (278, 96)
            ]
        );
        assert_eq!(
            first_ring_positions(42, &overworld),
            [
                (-25, -141),
                (107, 48),
                (-121, 96),
                (324, 13),
                (170, 312),
                (-170, 289)
            ]
        );

        let plains = ActiveBiomeSupplier::Fixed(FixedBiomeSupplier::new(&Biome::PLAINS));
        assert_eq!(
            first_ring_positions(-5i64 as u64, &plains),
            [
                (-10, 115),
                (-83, -73),
                (86, -44),
                (-309, -61),
                (-86, -270),
                (192, -219)
            ]
        );
    }

    #[test]
    fn only_sources_with_stronghold_biomes_have_rings() {
        let cache = |supplier| {
            GlobalStructureCache::with_stronghold_search(StrongholdSearch {
                seed: 42,
                legacy_random_source: false,
                base_router: BaseNoiseRouters::from_dimension(&Dimension::OVERWORLD),
                biome_supplier: supplier,
            })
        };
        let nether = cache(ActiveBiomeSupplier::from_dimension(&Dimension::THE_NETHER));
        assert_eq!(nether.get_stronghold_chunks().len(), 0);
        let end = cache(ActiveBiomeSupplier::from_dimension(&Dimension::THE_END));
        assert_eq!(end.get_stronghold_chunks().len(), 0);

        // A fixed source draws its positions without sampling any noise.
        let plains = cache(ActiveBiomeSupplier::Fixed(FixedBiomeSupplier::new(
            &Biome::PLAINS,
        )));
        let chunks = plains.get_stronghold_chunks();
        assert_eq!(chunks.len(), 128);
        assert_eq!(chunks[0], (-20, -136));
        assert_eq!(chunks[127], (685, 1352));
    }

    #[test]
    fn get_start_chunk_random() {
        let region_seed = get_region_seed(123, 1, 1, 14357620);
        let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(region_seed));
        assert_eq!(random.next_bounded_i32(32 - 8), 8);
    }

    #[test]
    fn get_start_chunk() {
        let random = RandomSpreadStructurePlacement {
            spacing: 32,
            separation: 8,
            spread_type: None,
        };
        let (x, z) = get_start_chunk_random_spread(&random, 123, 1, 1, 14357620);
        assert_eq!(x, 5);
        assert_eq!(z, 4);
    }

    #[test]
    fn pillager_outposts_respect_the_village_exclusion_zone() {
        let seed = 0;
        let calculator = StructurePlacementCalculator::new(seed);
        let cache = GlobalStructureCache::new();
        let outposts = &StructureSet::PILLAGER_OUTPOSTS;
        let villages = &StructureSet::VILLAGES;
        let excluded = (-1002, -595);
        assert!(is_start_chunk(
            &outposts.placement.placement_type,
            &calculator,
            excluded.0,
            excluded.1,
            outposts.placement.salt,
            &cache,
        ));
        assert!(apply_frequency_reduction(
            outposts.placement.frequency_reduction_method,
            seed,
            excluded.0,
            excluded.1,
            outposts.placement.salt,
            outposts.placement.frequency.unwrap(),
        ));
        assert!((-10..=10).any(|dx| {
            (-10..=10).any(|dz| {
                is_start_chunk(
                    &villages.placement.placement_type,
                    &calculator,
                    excluded.0 + dx,
                    excluded.1 + dz,
                    villages.placement.salt,
                    &cache,
                )
            })
        }));

        assert!(!should_generate_structure(
            &outposts.placement,
            &calculator,
            excluded.0,
            excluded.1,
            &cache,
        ));
    }

    #[test]
    fn get_locate_pos_with_zero_offset() {
        let placement = StructurePlacement {
            frequency_reduction_method: None,
            frequency: None,
            salt: 0,
            exclusion_zone: None,
            locate_offset: BlockPos::new(0, 0, 0),
            placement_type: pumpkin_data::structures::StructurePlacementType::RandomSpread(
                pumpkin_data::structures::RandomSpreadStructurePlacement {
                    spacing: 32,
                    separation: 8,
                    spread_type: None,
                },
            ),
        };
        let chunk_pos = Vector2::new(1, 2);
        let locate_pos = get_locate_pos(&placement, chunk_pos);
        // chunk (1, 2) -> min block (16, 0, 32)
        assert_eq!(locate_pos.0.x, 16);
        assert_eq!(locate_pos.0.y, 0);
        assert_eq!(locate_pos.0.z, 32);
    }

    #[test]
    fn get_locate_pos_with_custom_offset() {
        let placement = StructurePlacement {
            frequency_reduction_method: None,
            frequency: None,
            salt: 0,
            exclusion_zone: None,
            locate_offset: BlockPos::new(9, 0, 9),
            placement_type: pumpkin_data::structures::StructurePlacementType::RandomSpread(
                pumpkin_data::structures::RandomSpreadStructurePlacement {
                    spacing: 32,
                    separation: 8,
                    spread_type: None,
                },
            ),
        };
        let chunk_pos = Vector2::new(1, 2);
        let locate_pos = get_locate_pos(&placement, chunk_pos);
        // chunk (1, 2) -> min block (16, 0, 32) + offset (9, 0, 9) = (25, 0, 41)
        assert_eq!(locate_pos.0.x, 25);
        assert_eq!(locate_pos.0.y, 0);
        assert_eq!(locate_pos.0.z, 41);
    }

    #[test]
    fn apply_additional_chunk_restrictions_always_true_at_frequency_1() {
        let placement = StructurePlacement {
            frequency_reduction_method: None,
            frequency: Some(1.0),
            salt: 14357620,
            exclusion_zone: None,
            locate_offset: BlockPos::new(0, 0, 0),
            placement_type: pumpkin_data::structures::StructurePlacementType::RandomSpread(
                pumpkin_data::structures::RandomSpreadStructurePlacement {
                    spacing: 32,
                    separation: 8,
                    spread_type: None,
                },
            ),
        };
        let seed = 12345;
        // Should always return true at frequency 1.0
        assert!(apply_additional_chunk_restrictions(&placement, seed, 0, 0));
        assert!(apply_additional_chunk_restrictions(
            &placement, seed, 100, -50
        ));
    }
}

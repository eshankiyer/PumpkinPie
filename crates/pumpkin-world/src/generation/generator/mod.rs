use pumpkin_data::BlockState;
use pumpkin_data::chunk_gen_settings::GenerationSettings;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::noise_router::BaseNoiseRouters;

use super::noise::router::proto_noise_router::ProtoNoiseRouters;
use crate::generation::proto_chunk::TerrainCache;
use crate::generation::structure::placement::{GlobalStructureCache, StrongholdSearch};
use crate::generation::{GlobalRandomConfig, Seed};

pub mod biome_finder;
pub mod structure_finder;

pub trait GeneratorInit {
    fn new(seed: Seed, dimension: Dimension) -> Self;
}

use pumpkin_data::structures::{StructurePlacementCalculator, StructureSet};
use rustc_hash::FxHashMap;

use std::sync::Arc;

use crate::chunk_system::StagedChunkEnum;
use crate::generation::proto_chunk::ProtoChunk;

pub mod flat;

#[derive(Clone, Debug)]
pub struct FlatLayer {
    pub block: String,
    pub height: i32,
}

pub trait CustomChunkGenerator: Send + Sync {
    fn dimension(&self) -> &Dimension;
    fn seed(&self) -> u64;
    fn default_block(&self) -> &'static BlockState {
        pumpkin_data::Block::AIR.default_state
    }
    fn biome_mixer_seed(&self) -> i64 {
        0
    }
    fn global_structure_cache(&self) -> Option<&GlobalStructureCache> {
        None
    }

    fn step_to_biomes(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Biomes;
    }

    fn step_to_noise(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Noise;
    }

    fn step_to_surface(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Surface;
    }

    fn step_to_carvers(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Carvers;
    }

    fn step_to_features(
        &self,
        cache: &mut crate::chunk_system::generation_cache::Cache,
        _block_registry: &dyn crate::world::WorldPortalExt,
    ) {
        let mid = ((cache.size * cache.size) >> 1) as usize;
        cache.chunks[mid].get_proto_chunk_mut().stage = StagedChunkEnum::Features;
    }

    fn set_structure_starts(&self, _chunk: &mut ProtoChunk) {}
    fn set_structure_references(&self, _chunk: &mut ProtoChunk) {}
}

pub enum WorldGenerator {
    Noise(Box<VanillaGenerator>),
    Flat(Box<flat::FlatGenerator>),
    Custom(Arc<dyn CustomChunkGenerator>),
}

impl WorldGenerator {
    #[must_use]
    pub fn dimension(&self) -> &Dimension {
        match self {
            Self::Noise(noise_gen) => &noise_gen.dimension,
            Self::Flat(flat_gen) => &flat_gen.dimension,
            Self::Custom(custom_gen) => custom_gen.dimension(),
        }
    }

    #[must_use]
    pub fn seed(&self) -> u64 {
        match self {
            Self::Noise(noise_gen) => noise_gen.random_config.seed,
            Self::Flat(flat_gen) => flat_gen.seed,
            Self::Custom(custom_gen) => custom_gen.seed(),
        }
    }

    #[must_use]
    pub fn global_structure_cache(&self) -> Option<&GlobalStructureCache> {
        match self {
            Self::Noise(noise_gen) => Some(&noise_gen.global_structure_cache),
            Self::Flat(_) => None,
            Self::Custom(custom_gen) => custom_gen.global_structure_cache(),
        }
    }

    #[must_use]
    pub fn find_spawn_position(&self) -> pumpkin_util::math::position::BlockPos {
        match self {
            Self::Noise(noise_gen) => noise_gen.find_spawn_position(),
            _ => pumpkin_util::math::position::BlockPos::ZERO,
        }
    }
}

pub struct VanillaGenerator {
    pub random_config: GlobalRandomConfig,
    pub base_router: ProtoNoiseRouters,
    pub dimension: Dimension,
    pub settings: &'static GenerationSettings,
    pub biome_supplier: crate::biome::ActiveBiomeSupplier,
    pub biome_mixer_seed: i64,

    pub terrain_cache: TerrainCache,

    pub default_block: &'static BlockState,

    pub global_structure_cache: GlobalStructureCache,
    pub structure_calculator: StructurePlacementCalculator,
    pub structure_allowed_biomes: FxHashMap<usize, Vec<u16>>,
    pub enabled_structure_sets: Option<rustc_hash::FxHashSet<usize>>,
}

impl VanillaGenerator {
    #[must_use]
    pub fn find_spawn_position(&self) -> pumpkin_util::math::position::BlockPos {
        if self.settings.spawn_target.is_empty() {
            return pumpkin_util::math::position::BlockPos::ZERO;
        }
        let options = crate::generation::noise::router::multi_noise_sampler::MultiNoiseSamplerBuilderOptions::new(1, 1, 1);
        let mut sampler =
            crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler::generate(
                &self.base_router.multi_noise,
                &options,
            );
        crate::biome::position_finder::SpawnFinder::find_spawn_position(
            self.settings.spawn_target,
            &mut sampler,
        )
    }

    #[must_use]
    pub fn new_with_settings(
        seed: Seed,
        dimension: Dimension,
        settings_name: Option<&str>,
    ) -> Self {
        Self::new_with_all_settings(seed, dimension, settings_name, None, None)
    }

    /// Creates the generator for the noise settings `settings_name`, or for those of the
    /// dimension when there is no name or no router was generated for it.
    #[must_use]
    pub fn new_with_all_settings(
        seed: Seed,
        dimension: Dimension,
        settings_name: Option<&str>,
        biome_source: Option<&crate::world_info::BiomeSource>,
        structure_overrides: Option<&[String]>,
    ) -> Self {
        let named = settings_name.and_then(|name| {
            let named = GenerationSettings::from_name(name).zip(BaseNoiseRouters::from_name(name));
            if named.is_none() {
                tracing::error!("Unsupported noise settings {name}, using those of the dimension");
            }
            named
        });
        let (settings, base) = named.unwrap_or_else(|| {
            (
                GenerationSettings::from_dimension(&dimension),
                BaseNoiseRouters::from_dimension(&dimension),
            )
        });
        let biome_supplier =
            crate::biome::ActiveBiomeSupplier::from_biome_source(biome_source, &dimension);
        let random_config = GlobalRandomConfig::new(seed.0, settings.legacy_random_source);

        let terrain_cache = TerrainCache::from_random(&random_config);

        let default_block = settings.default_block;
        let base_router = ProtoNoiseRouters::generate(base, &random_config);
        let biome_mixer_seed = crate::biome::hash_seed(seed.0);

        let mut structure_allowed_biomes = FxHashMap::default();
        for (i, set) in StructureSet::ALL.iter().enumerate() {
            structure_allowed_biomes.insert(
                i,
                crate::generation::proto_chunk::ProtoChunk::get_allowed_biomes(set),
            );
        }

        let enabled_structure_sets: Option<rustc_hash::FxHashSet<usize>> =
            structure_overrides.map(|overrides| {
                overrides
                    .iter()
                    .filter_map(|s| {
                        let clean = s.strip_prefix("minecraft:").unwrap_or(s);
                        StructureSet::NAMES.iter().position(|&name| name == clean)
                    })
                    .collect()
            });

        let global_structure_cache =
            GlobalStructureCache::with_stronghold_search(StrongholdSearch {
                seed: seed.0,
                legacy_random_source: settings.legacy_random_source,
                base_router: base,
                biome_supplier,
            });

        Self {
            random_config,
            base_router,
            dimension,
            settings,
            biome_supplier,
            biome_mixer_seed,
            terrain_cache,
            default_block,
            global_structure_cache,
            structure_calculator: StructurePlacementCalculator::new(seed.0 as i64),
            structure_allowed_biomes,
            enabled_structure_sets,
        }
    }
}

impl GeneratorInit for VanillaGenerator {
    fn new(seed: Seed, dimension: Dimension) -> Self {
        Self::new_with_settings(seed, dimension, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::structure::{
        height_sampler::NoiseHeightSampler, structures::HeightSampler,
    };

    /// The `WORLD_SURFACE_WG` and `OCEAN_FLOOR_WG` base heights of a few columns.
    fn base_heights(generator: &VanillaGenerator) -> Vec<(i32, i32)> {
        [(0, 0), (200, -300), (1000, 1000), (-5000, 777)]
            .into_iter()
            .map(|(x, z)| {
                let mut sampler = NoiseHeightSampler::new(generator, x & !15, z & !15);
                (
                    sampler.estimate_height(x, z),
                    // `estimate_ocean_floor_height` is `getFirstOccupiedHeight`.
                    sampler.estimate_ocean_floor_height(x, z) + 1,
                )
            })
            .collect()
    }

    /// Reference values from the real vanilla 26.2 classes: a throwaway Java program on the
    /// `server-26.2.jar` classpath called `NoiseBasedChunkGenerator.getBaseHeight` for seed 42.
    #[test]
    fn vanilla_generator_settings() {
        let generator =
            |dimension, name| VanillaGenerator::new_with_settings(Seed(42), dimension, name);

        let default_gen = generator(Dimension::OVERWORLD, None);
        assert_eq!(
            base_heights(&default_gen),
            [(63, 43), (63, 46), (63, 46), (64, 64)]
        );

        let amplified_gen = generator(Dimension::OVERWORLD, Some("minecraft:amplified"));
        assert_eq!(
            base_heights(&amplified_gen),
            [(63, 43), (63, 39), (63, 46), (63, 58)]
        );

        let large_biomes_gen = generator(Dimension::OVERWORLD, Some("minecraft:large_biomes"));
        assert_eq!(
            base_heights(&large_biomes_gen),
            [(89, 89), (89, 89), (102, 102), (95, 95)]
        );

        let nether_gen = generator(Dimension::THE_NETHER, Some("minecraft:nether"));
        assert_eq!(nether_gen.settings.sea_level, 32);
        assert_eq!(nether_gen.settings.shape.height, 128);

        let end_gen = generator(Dimension::THE_END, Some("minecraft:end"));
        assert_eq!(end_gen.settings.sea_level, 0);
        assert_eq!(end_gen.settings.shape.height, 128);
    }

    #[test]
    fn vanilla_generator_structure_overrides() {
        let seed = Seed(42);

        // No overrides: None means all structure sets enabled
        let all_gen =
            VanillaGenerator::new_with_all_settings(seed, Dimension::OVERWORLD, None, None, None);
        assert!(all_gen.enabled_structure_sets.is_none());

        // Overrides with villages only
        let village_overrides = vec!["minecraft:villages".to_string()];
        let filtered_gen = VanillaGenerator::new_with_all_settings(
            seed,
            Dimension::OVERWORLD,
            None,
            None,
            Some(&village_overrides),
        );
        let enabled = filtered_gen
            .enabled_structure_sets
            .expect("should have enabled structure set filter");
        let village_idx = StructureSet::NAMES
            .iter()
            .position(|&n| n == "villages")
            .unwrap();
        let mineshaft_idx = StructureSet::NAMES
            .iter()
            .position(|&n| n == "mineshafts")
            .unwrap();
        assert!(enabled.contains(&village_idx));
        assert!(!enabled.contains(&mineshaft_idx));
    }

    #[test]
    fn vanilla_generator_fixed_biome_source() {
        use crate::biome::BiomeSupplier;

        let seed = Seed(42);
        let biome_source = crate::world_info::BiomeSource::Fixed {
            biome: "minecraft:desert".to_string(),
            biome_type: "minecraft:fixed".to_string(),
        };

        let desert_gen = VanillaGenerator::new_with_all_settings(
            seed,
            Dimension::OVERWORLD,
            None,
            Some(&biome_source),
            None,
        );

        let mut sampler =
            crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler::generate(
                &desert_gen.base_router.multi_noise,
                &crate::generation::noise::router::multi_noise_sampler::MultiNoiseSamplerBuilderOptions::new(0, 0, 0),
            );
        let sampled_biome = desert_gen.biome_supplier.biome(0, 64, 0, &mut sampler);
        assert_eq!(sampled_biome.registry_id, "desert");
    }
}

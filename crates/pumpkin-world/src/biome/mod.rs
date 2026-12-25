use sha2::{Digest, Sha256};
use std::cell::RefCell;

use pumpkin_data::chunk::{Biome, BiomeTree, NETHER_BIOME_SOURCE, OVERWORLD_BIOME_SOURCE};

use crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler;
pub mod end;
pub mod multi_noise;
pub mod position_finder;

/// Give each biome tree a single stable address. `OVERWORLD_BIOME_SOURCE` and
/// `NETHER_BIOME_SOURCE` are `const`, so taking a reference to them promotes an anonymous
/// static per use site with no guarantee that the addresses unify; the cache below
/// identifies trees by address and needs that guarantee.
static OVERWORLD_TREE: BiomeTree = OVERWORLD_BIOME_SOURCE;
static NETHER_TREE: BiomeTree = NETHER_BIOME_SOURCE;
pub use position_finder::{
    Climate, ClimateSampler, DistanceMetric, FittestPositionFinder, FittestPositionFinderResult,
    ParameterList, RTree, RTreeLeaf, RTreeNode, RTreeSubTree, SpawnFinder, SpawnFinderResult,
};
pub use pumpkin_data::chunk::{
    Parameter, ParameterPoint, ParameterRange, TargetPoint, quantize_coord, unquantize_coord,
};

thread_local! {
    /// A shortcut; check if last used biome is what we should use.
    ///
    /// Keyed by the tree the leaf came from. `BiomeTree::get` seeds its search distance from
    /// this leaf and only accepts strictly closer nodes, so a leaf cached from one dimension's
    /// tree would otherwise beat every node of another's and be returned unchanged. Vanilla
    /// stores `lastResult` on the `RTree` itself rather than sharing one across all of them.
    static LAST_RESULT_NODE: RefCell<Option<(&'static BiomeTree, &'static BiomeTree)>> =
        const { RefCell::new(None) };
}

pub trait BiomeSupplier {
    fn biome(&self, x: i32, y: i32, z: i32, noise: &mut MultiNoiseSampler<'_>) -> &'static Biome;
}

#[derive(Clone, Copy)]
pub struct MultiNoiseBiomeSupplier {
    source: &'static BiomeTree,
}

impl MultiNoiseBiomeSupplier {
    pub const OVERWORLD: Self = Self::new(&OVERWORLD_TREE);
    pub const NETHER: Self = Self::new(&NETHER_TREE);

    /// The vanilla multi noise presets, `MultiNoiseBiomeSourceParameterList.Preset`.
    #[must_use]
    pub fn from_preset(preset: &str) -> Option<Self> {
        let preset = preset.strip_prefix("minecraft:").unwrap_or(preset);
        match preset {
            "overworld" => Some(Self::OVERWORLD),
            "nether" => Some(Self::NETHER),
            _ => None,
        }
    }

    /// Whether this is the nether preset; the only other one is the overworld.
    #[must_use]
    pub fn is_nether(&self) -> bool {
        std::ptr::eq(self.source, &raw const NETHER_TREE)
    }

    const fn new(source: &'static BiomeTree) -> Self {
        Self { source }
    }
}

impl BiomeSupplier for MultiNoiseBiomeSupplier {
    fn biome(&self, x: i32, y: i32, z: i32, noise: &mut MultiNoiseSampler<'_>) -> &'static Biome {
        let point = noise.sample(x, y, z);
        let point_list = point.convert_to_list();
        LAST_RESULT_NODE.with_borrow_mut(|last_result| {
            let mut node = last_result
                .and_then(|(tree, node)| std::ptr::eq(tree, self.source).then_some(node));
            let biome = self.source.get(&point_list, &mut node);
            *last_result = node.map(|node| (self.source, node));
            biome
        })
    }
}

#[derive(Clone, Copy)]
pub struct FixedBiomeSupplier {
    pub biome: &'static Biome,
}

impl FixedBiomeSupplier {
    #[must_use]
    pub const fn new(biome: &'static Biome) -> Self {
        Self { biome }
    }
}

impl BiomeSupplier for FixedBiomeSupplier {
    fn biome(
        &self,
        _x: i32,
        _y: i32,
        _z: i32,
        _noise: &mut MultiNoiseSampler<'_>,
    ) -> &'static Biome {
        self.biome
    }
}

#[derive(Clone, Copy)]
pub enum ActiveBiomeSupplier {
    MultiNoise(MultiNoiseBiomeSupplier),
    End(end::TheEndBiomeSupplier),
    Fixed(FixedBiomeSupplier),
}

impl BiomeSupplier for ActiveBiomeSupplier {
    fn biome(&self, x: i32, y: i32, z: i32, noise: &mut MultiNoiseSampler<'_>) -> &'static Biome {
        match self {
            Self::MultiNoise(supplier) => supplier.biome(x, y, z, noise),
            Self::End(supplier) => supplier.biome(x, y, z, noise),
            Self::Fixed(supplier) => supplier.biome(x, y, z, noise),
        }
    }
}

impl ActiveBiomeSupplier {
    #[must_use]
    pub fn from_biome_source(
        source: Option<&crate::world_info::BiomeSource>,
        dimension: &pumpkin_data::dimension::Dimension,
    ) -> Self {
        match source {
            Some(crate::world_info::BiomeSource::Fixed { biome, .. }) => {
                let clean = biome.strip_prefix("minecraft:").unwrap_or(biome);
                let resolved = pumpkin_data::biome::Biome::from_name(clean)
                    .unwrap_or(&pumpkin_data::biome::Biome::PLAINS);
                Self::Fixed(FixedBiomeSupplier::new(resolved))
            }
            Some(crate::world_info::BiomeSource::WithPreset { preset, .. }) => {
                MultiNoiseBiomeSupplier::from_preset(preset)
                    .map_or_else(|| Self::from_dimension(dimension), Self::MultiNoise)
            }
            Some(crate::world_info::BiomeSource::Simple { biome_type }) => {
                let clean = biome_type.strip_prefix("minecraft:").unwrap_or(biome_type);
                if clean == "the_end" {
                    Self::End(end::TheEndBiomeSupplier)
                } else if clean == "the_nether" {
                    Self::MultiNoise(MultiNoiseBiomeSupplier::NETHER)
                } else {
                    Self::from_dimension(dimension)
                }
            }
            // Inline parameter lists and checkerboards are kept in the settings, but only the
            // dimension's own source can be sampled.
            Some(crate::world_info::BiomeSource::Compound(_)) | None => {
                Self::from_dimension(dimension)
            }
        }
    }

    #[must_use]
    pub fn from_dimension(dimension: &pumpkin_data::dimension::Dimension) -> Self {
        if dimension == &pumpkin_data::dimension::Dimension::THE_END {
            Self::End(end::TheEndBiomeSupplier)
        } else if dimension == &pumpkin_data::dimension::Dimension::THE_NETHER {
            Self::MultiNoise(MultiNoiseBiomeSupplier::NETHER)
        } else {
            Self::MultiNoise(MultiNoiseBiomeSupplier::OVERWORLD)
        }
    }
}

#[must_use]
pub fn hash_seed(seed: u64) -> i64 {
    let mut hasher = Sha256::new();
    hasher.update(seed.to_le_bytes());
    let result = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&result[..8]);
    i64::from_le_bytes(bytes)
}

#[cfg(test)]
mod test {
    use pumpkin_data::{chunk::Biome, dimension::Dimension};
    use pumpkin_util::read_data_from_file;
    use serde::Deserialize;

    use crate::{
        ProtoChunk,
        chunk::palette::BIOME_NETWORK_MAX_BITS,
        generation::noise::router::multi_noise_sampler::{
            MultiNoiseSampler, MultiNoiseSamplerBuilderOptions,
        },
    };

    use super::{BiomeSupplier, MultiNoiseBiomeSupplier, hash_seed};

    #[test]
    fn biome_desert() {
        use crate::generation::generator::{GeneratorInit, VanillaGenerator};
        use pumpkin_util::world_seed::Seed;
        let seed = 13579;
        let generator = VanillaGenerator::new(Seed(seed as u64), Dimension::OVERWORLD);
        let multi_noise_config = MultiNoiseSamplerBuilderOptions::new(1, 1, 1);
        let mut sampler =
            MultiNoiseSampler::generate(&generator.base_router.multi_noise, &multi_noise_config);
        let biome = MultiNoiseBiomeSupplier::OVERWORLD.biome(-24, 1, 8, &mut sampler);
        assert_eq!(biome, &Biome::DESERT);
    }

    /// The Nether biome tree must never return an Overworld biome, even when Overworld
    /// lookups ran first on the same thread.
    #[test]
    fn nether_lookup_is_not_poisoned_by_overworld_lookups() {
        use crate::generation::generator::{GeneratorInit, VanillaGenerator};
        use pumpkin_util::world_seed::Seed;

        const NETHER_BIOMES: [&Biome; 5] = [
            &Biome::NETHER_WASTES,
            &Biome::CRIMSON_FOREST,
            &Biome::WARPED_FOREST,
            &Biome::SOUL_SAND_VALLEY,
            &Biome::BASALT_DELTAS,
        ];

        let overworld = VanillaGenerator::new(Seed(0), Dimension::OVERWORLD);
        let nether = VanillaGenerator::new(Seed(0), Dimension::THE_NETHER);

        let config = MultiNoiseSamplerBuilderOptions::new(0, 0, 16);
        let mut overworld_sampler =
            MultiNoiseSampler::generate(&overworld.base_router.multi_noise, &config);
        let mut nether_sampler =
            MultiNoiseSampler::generate(&nether.base_router.multi_noise, &config);

        let mut leaked = Vec::new();
        for x in 0..16 {
            for z in 0..16 {
                for y in [0, 4, 8, 12] {
                    // Warm the cache with an Overworld result first.
                    let _ =
                        MultiNoiseBiomeSupplier::OVERWORLD.biome(x, y, z, &mut overworld_sampler);
                    let biome = MultiNoiseBiomeSupplier::NETHER.biome(x, y, z, &mut nether_sampler);
                    if !NETHER_BIOMES.contains(&biome) {
                        leaked.push((x, y, z, biome.registry_id));
                    }
                }
            }
        }
        assert!(
            leaked.is_empty(),
            "Nether biome lookup returned non-Nether biomes: {leaked:?}"
        );
    }

    #[test]
    fn wide_area_surface() {
        use crate::generation::generator::{GeneratorInit, VanillaGenerator, WorldGenerator};
        use crate::generation::noise::router::multi_noise_sampler::{
            MultiNoiseSampler, MultiNoiseSamplerBuilderOptions,
        };
        use crate::generation::{biome_coords, positions::chunk_pos};
        use pumpkin_util::world_seed::Seed;
        #[derive(Deserialize)]
        struct BiomeData {
            x: i32,
            z: i32,
            data: Vec<(i32, i32, i32, u8)>,
        }

        let expected_data: Vec<BiomeData> =
            read_data_from_file!("../../../../assets/tests/biome_no_blend_no_beard_0.json");

        let seed = 0;
        let world_gen = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
            Seed(seed as u64),
            Dimension::OVERWORLD,
        )));
        let WorldGenerator::Noise(generator) = &world_gen else {
            unreachable!()
        };

        for data in expected_data {
            let chunk_x = data.x;
            let chunk_z = data.z;

            let mut chunk = ProtoChunk::new(chunk_x, chunk_z, &world_gen);

            // Create MultiNoiseSampler for populate_biomes

            let start_x = chunk_pos::start_block_x(chunk_x);
            let start_z = chunk_pos::start_block_z(chunk_z);

            let horizontal_biome_end = biome_coords::from_block(16);
            let multi_noise_config = MultiNoiseSamplerBuilderOptions::new(
                biome_coords::from_block(start_x),
                biome_coords::from_block(start_z),
                horizontal_biome_end as usize,
            );
            let mut multi_noise_sampler = MultiNoiseSampler::generate(
                &generator.base_router.multi_noise,
                &multi_noise_config,
            );

            chunk.populate_biomes(generator, &mut multi_noise_sampler);

            for (biome_x, biome_y, biome_z, biome_id) in data.data {
                let calculated_biome = chunk.get_biome(biome_x, biome_y, biome_z);

                assert_eq!(
                    biome_id,
                    calculated_biome.id,
                    "Expected {:?} was {:?} at {},{},{} ({},{})",
                    Biome::from_id(biome_id),
                    calculated_biome,
                    biome_x,
                    biome_y,
                    biome_z,
                    data.x,
                    data.z
                );
            }
        }
    }

    #[test]
    fn hash_seed_test() {
        let hashed_seed = hash_seed(0);
        assert_eq!(8794265229978523055, hashed_seed);

        let hashed_seed = hash_seed((-777i64) as u64);
        assert_eq!(-1087248400229165450, hashed_seed);
    }

    #[test]
    fn proper_network_bits_per_entry() {
        let id_to_test = 1 << BIOME_NETWORK_MAX_BITS;
        assert!(
            Biome::from_id(id_to_test).is_none(),
            "We need to update our constants!"
        );
    }

    /// A leaf cached from one dimension's biome tree must never seed another dimension's
    /// search, or the Nether fills with overworld biomes (and their mobs and features).
    #[test]
    fn nether_chunks_only_contain_nether_biomes() {
        use crate::generation::generator::{GeneratorInit, VanillaGenerator, WorldGenerator};
        use pumpkin_util::world_seed::Seed;

        let fill = |dimension: Dimension, chunk_x: i32, chunk_z: i32| -> Vec<u8> {
            let world_gen =
                WorldGenerator::Noise(Box::new(VanillaGenerator::new(Seed(0), dimension)));
            let WorldGenerator::Noise(generator) = &world_gen else {
                unreachable!()
            };
            let mut chunk = ProtoChunk::new(chunk_x, chunk_z, &world_gen);
            // Same window `ProtoChunk::step_to_biomes` samples: one chunk of biome cells.
            let options = MultiNoiseSamplerBuilderOptions::new(chunk_x * 4, chunk_z * 4, 4);
            let mut sampler =
                MultiNoiseSampler::generate(&generator.base_router.multi_noise, &options);
            chunk.populate_biomes(generator, &mut sampler);
            let mut biomes = Vec::new();
            for y in 0..8 {
                for x in 0..4 {
                    for z in 0..4 {
                        biomes.push(chunk.get_biome(x, y, z).id);
                    }
                }
            }
            biomes
        };

        // Warm the thread-local leaf cache with overworld leaves, then generate a Nether
        // chunk on the same thread.
        let _ = fill(Dimension::OVERWORLD, 0, 0);
        let nether = fill(Dimension::THE_NETHER, 0, 0);

        let nether_ids: Vec<u8> = [
            "nether_wastes",
            "soul_sand_valley",
            "crimson_forest",
            "warped_forest",
            "basalt_deltas",
        ]
        .iter()
        .map(|name| Biome::from_name(name).unwrap().id)
        .collect();

        let leaked: Vec<&str> = nether
            .iter()
            .filter(|id| !nether_ids.contains(id))
            .filter_map(|id| Biome::from_id(*id).map(|biome| biome.registry_id))
            .collect();
        assert!(
            leaked.is_empty(),
            "non-Nether biomes generated in a Nether chunk: {leaked:?}"
        );
    }
}

/// Regression coverage for the overworld multi-noise biome search against a
/// vanilla-derived fixture of 724271 biome cells (biome coords -50..=50 on x/z,
/// -20..=50 on y, seed 0), sampled with one `MultiNoiseSampler` window per chunk
/// and in the same iteration order `ProtoChunk::populate_biomes` uses.
///
/// Every sample matches vanilla exactly except for 71 cells in the single biome
/// column (x=-49, z=-24), where the noise point is exactly equidistant from a
/// `forest` leaf and a `birch_forest` leaf at every y, so the winner is decided
/// purely by leaf order.
///
/// It used to be 943. The other 872 were every cell whose vanilla biome is
/// `sulfur_caves`: `assets/multi_noise_biome_tree.json` was extracted from a
/// pre-26.2 game and carries no leaf for it, so the search could never return the
/// biome however close the noise point came. The codegen now patches the leaf in
/// from `OverworldBiomeBuilder.java:880-888`. Fixing that exposed a second bug -
/// the emitted distance summed unsquared per-dimension distances where
/// `Climate.RTree.Node.distance` squares each (`Climate.java:424-431`) - without
/// which only 70 of the 872 resolved.
#[cfg(test)]
mod multi_noise_wide_area_test {
    use pumpkin_data::{chunk::Biome, dimension::Dimension};
    use pumpkin_util::read_data_from_file;
    use std::collections::{BTreeMap, HashMap};

    use crate::generation::noise::router::multi_noise_sampler::{
        MultiNoiseSampler, MultiNoiseSamplerBuilderOptions,
    };

    use super::{BiomeSupplier, MultiNoiseBiomeSupplier};

    const SULFUR_CAVES_ID: u8 = 53;
    /// The one biome column where the search hits an exact distance tie.
    const KNOWN_TIE_COLUMN: (i32, i32) = (-49, -24);

    type ChunkExpectations = HashMap<(i32, i32, i32), u8>;

    #[test]
    fn multi_noise_biome_source_wide_area() {
        use crate::generation::generator::{GeneratorInit, VanillaGenerator};
        use pumpkin_util::world_seed::Seed;

        let expected_data: Vec<(i32, i32, i32, u8)> =
            read_data_from_file!("../../../../assets/tests/multi_noise_biome_source_test.json");

        let generator = VanillaGenerator::new(Seed(0), Dimension::OVERWORLD);

        let mut by_chunk: BTreeMap<(i32, i32), ChunkExpectations> = BTreeMap::new();
        for entry in expected_data {
            by_chunk
                .entry((entry.0.div_euclid(4), entry.2.div_euclid(4)))
                .or_default()
                .insert((entry.0, entry.1, entry.2), entry.3);
        }

        let mut total = 0usize;
        let mut missing_sulfur_caves = 0usize;
        let mut tie_column_diffs = 0usize;
        let mut unexplained: Vec<String> = Vec::new();

        for ((chunk_x, chunk_z), entries) in &by_chunk {
            let options = MultiNoiseSamplerBuilderOptions::new(chunk_x * 4, chunk_z * 4, 4);
            let mut sampler =
                MultiNoiseSampler::generate(&generator.base_router.multi_noise, &options);

            // Match `populate_biomes`: section-major, then x, y, z. The search keeps a
            // thread-local "last result node" shortcut, so iteration order is load bearing.
            for section in -6i32..=13 {
                for x in 0..4 {
                    for y in 0..4 {
                        for z in 0..4 {
                            let biome_x = chunk_x * 4 + x;
                            let biome_y = section * 4 + y;
                            let biome_z = chunk_z * 4 + z;
                            let Some(&expected) = entries.get(&(biome_x, biome_y, biome_z)) else {
                                continue;
                            };
                            total += 1;
                            let actual = MultiNoiseBiomeSupplier::OVERWORLD.biome(
                                biome_x,
                                biome_y,
                                biome_z,
                                &mut sampler,
                            );
                            if actual.id == expected {
                                continue;
                            }
                            if expected == SULFUR_CAVES_ID {
                                missing_sulfur_caves += 1;
                            } else if (biome_x, biome_z) == KNOWN_TIE_COLUMN {
                                tie_column_diffs += 1;
                            } else if unexplained.len() < 20 {
                                unexplained.push(format!(
                                    "at biome({biome_x},{biome_y},{biome_z}) expected {:?} got {:?}",
                                    Biome::from_id(expected).map(|b| b.registry_id),
                                    actual.registry_id
                                ));
                            }
                        }
                    }
                }
            }
        }

        assert_eq!(total, 724271, "fixture coverage changed");
        assert!(
            unexplained.is_empty(),
            "unexplained biome mismatches vs vanilla: {unexplained:#?}"
        );
        assert_eq!(
            missing_sulfur_caves, 0,
            "every vanilla sulfur_caves cell must now resolve to sulfur_caves; the biome tree \
             asset carries the leaf and the climate metric squares per dimension"
        );
        assert_eq!(tie_column_diffs, 71, "tie-break column coverage changed");
    }
}

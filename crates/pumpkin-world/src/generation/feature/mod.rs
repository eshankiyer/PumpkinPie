pub mod configured_features;
// So first we go trough all the placed features and check if we should place a feature
// somewhere using `placed_features`. Then if we want to place a feature we place it
// using the `configured_features`, there is the logic for how we are going to place the
// feature.
pub mod placed_features;

pub mod features;
pub mod java_set;
mod size;

/// Proof that [`GenerationCache`] is implementable without a [`ProtoChunk`].
///
/// The runtime-placement blocker recorded for this repo was that `Feature::generate` needs a
/// cache whose contract includes `get_center_chunk_mut() -> &mut ProtoChunk`, which a live
/// `World` cannot supply. That method now lives on `ProtoChunkCache`, and no feature calls it -
/// vanilla features take a `WorldGenLevel`, which `ServerLevel` implements too. `FlatWorld` is
/// exactly the shape a live-world adapter would take: a flat block store, no chunks.
#[cfg(test)]
mod runtime_placement {
    use pumpkin_data::Block;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::math::vector3::Vector3;
    use pumpkin_util::random::{RandomGenerator, xoroshiro128::Xoroshiro};

    use super::features::void_start_platform::VoidStartPlatformFeature;
    use crate::generation::proto_chunk::GenerationCache;
    use crate::generation::proto_chunk::test_cache::FlatWorld;

    /// Runs `VoidStartPlatformFeature` for one chunk through the chunkless `FlatWorld`.
    fn place_platform(origin: BlockPos) -> FlatWorld {
        let mut world = FlatWorld::default();
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(1));
        let placed = VoidStartPlatformFeature.generate(
            &mut world,
            -64,
            384,
            pumpkin_data::placed_feature::PlacedFeature::Acacia,
            &mut random,
            origin,
        );
        // Vanilla `VoidStartPlatformFeature.place` returns true on every path.
        assert!(placed);
        world
    }

    /// Vanilla `VoidStartPlatformFeature.place`: the platform is centred on
    /// `PLATFORM_OFFSET = (8, 3, 8)` at `origin.y + 3`, covers every column of the current
    /// chunk within checkerboard distance 16 of (8, 8), puts cobblestone at the centre and
    /// stone everywhere else, and does nothing for chunks more than one chunk away from the
    /// platform origin chunk (0, 0).
    #[test]
    fn a_feature_places_through_a_chunkless_cache() {
        let stone = Block::STONE.default_state.id;
        let cobblestone = Block::COBBLESTONE.default_state.id;

        // Origin chunk (0, 0): every column is within distance 8 of the centre.
        let world = place_platform(BlockPos::new(5, 70, 11));
        assert_eq!(world.blocks.len(), 256);
        for x in 0..16 {
            for z in 0..16 {
                let pos = Vector3::new(x, 73, z);
                let expected = if x == 8 && z == 8 { cobblestone } else { stone };
                assert_eq!(
                    GenerationCache::get_block_state(&world, &pos),
                    expected,
                    "unexpected platform block at {pos:?}"
                );
            }
        }

        // Chunk (1, -1): the radius clips it to x in 16..=24, z in -8..=-1 (9 * 8 columns),
        // all stone, and the platform height follows the origin's y.
        let world = place_platform(BlockPos::new(20, 40, -5));
        assert_eq!(world.blocks.len(), 72);
        for x in 16..=24 {
            for z in -8..=-1 {
                let pos = Vector3::new(x, 43, z);
                assert_eq!(
                    GenerationCache::get_block_state(&world, &pos),
                    stone,
                    "expected stone at {pos:?}"
                );
            }
        }

        // Chunk (2, 0) is two chunks from the platform origin chunk: early return, nothing.
        let world = place_platform(BlockPos::new(40, 70, 8));
        assert!(world.blocks.is_empty());
    }
}

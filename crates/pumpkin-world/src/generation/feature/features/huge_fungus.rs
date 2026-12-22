use pumpkin_data::{Block, BlockState};
use pumpkin_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

use super::weeping_vines::WeepingVinesFeature;
use crate::{
    generation::{block_predicate::BlockPredicate, proto_chunk::GenerationCache},
    world::WorldPortalExt,
};

pub struct HugeFungusFeature {
    pub valid_base_block: &'static BlockState,
    pub stem_state: &'static BlockState,
    pub hat_state: &'static BlockState,
    pub decor_state: &'static BlockState,
    pub replaceable_blocks: BlockPredicate,
    pub planted: bool,
}

impl HugeFungusFeature {
    #[allow(clippy::too_many_arguments)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        _min_y: i8,
        height: u16,
        _feature: pumpkin_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let below = pos.down();
        let below_block = GenerationCache::get_block_state(chunk, &below.0).to_block_id();
        let valid_base_id = Block::from_state_id(self.valid_base_block.id).id;
        if below_block != valid_base_id {
            return false;
        }

        let mut total_height = random.next_inbetween_i32(4, 13);
        if random.next_bounded_i32(12) == 0 {
            total_height *= 2;
        }

        // Vanilla compares against `ChunkGenerator.getGenDepth()`, the noise settings height
        // passed in as `height`, not the dimension's build height.
        if !self.planted && pos.0.y + total_height + 1 >= i32::from(height) {
            return false;
        }

        let is_huge = !self.planted && random.next_f32() < 0.06;
        chunk.set_block_state(&pos.0, Block::AIR.default_state);
        self.place_stem(chunk, block_registry, random, pos, total_height, is_huge);
        self.place_hat(chunk, block_registry, random, pos, total_height, is_huge);
        true
    }

    fn is_replaceable<T: GenerationCache>(
        &self,
        chunk: &T,
        block_registry: &dyn WorldPortalExt,
        pos: BlockPos,
        check_non_replaceable_plants: bool,
    ) -> bool {
        // Vanilla `HugeFungusFeature.isReplaceable`: `BlockStateBase::canBeReplaced` first, then
        // the configured `replaceable_blocks` predicate when requested.
        if GenerationCache::get_block_state(chunk, &pos.0)
            .to_state()
            .replaceable()
        {
            true
        } else if check_non_replaceable_plants {
            self.replaceable_blocks.test(block_registry, chunk, &pos)
        } else {
            false
        }
    }

    fn place_stem<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        pos: BlockPos,
        total_height: i32,
        is_huge: bool,
    ) {
        let stem_radius = i32::from(is_huge);

        for dx in -stem_radius..=stem_radius {
            for dz in -stem_radius..=stem_radius {
                let corner_of_huge_stem =
                    is_huge && dx.abs() == stem_radius && dz.abs() == stem_radius;

                for dy in 0..total_height {
                    let block_pos = pos.add(dx, dy, dz);
                    if self.is_replaceable(chunk, block_registry, block_pos, true) {
                        if self.planted {
                            chunk.set_block_state(&block_pos.0, self.stem_state);
                        } else if corner_of_huge_stem {
                            if random.next_f32() < 0.1 {
                                chunk.set_block_state(&block_pos.0, self.stem_state);
                            }
                        } else {
                            chunk.set_block_state(&block_pos.0, self.stem_state);
                        }
                    }
                }
            }
        }
    }

    fn place_hat<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        pos: BlockPos,
        total_height: i32,
        is_huge: bool,
    ) {
        let place_vines = Block::from_state_id(self.hat_state.id).id == Block::NETHER_WART_BLOCK.id;
        let hat_height = (random.next_bounded_i32(1 + total_height / 3) + 5).min(total_height);
        let hat_start_y = total_height - hat_height;

        for dy in hat_start_y..=total_height {
            // Vanilla draws this taper roll unconditionally, before the `hat_height > 8`
            // override can discard it; keep it out front so the RNG stream matches.
            let taper = random.next_bounded_i32(3);
            let mut radius = if hat_height > 8 && dy < hat_start_y + 4 {
                3
            } else if dy < total_height - taper {
                2
            } else {
                1
            };
            if is_huge {
                radius += 1;
            }

            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    let is_edge_x = dx == -radius || dx == radius;
                    let is_edge_z = dz == -radius || dz == radius;
                    let inside = !is_edge_x && !is_edge_z && dy != total_height;
                    let corner = is_edge_x && is_edge_z;
                    let is_hat_bottom = dy < hat_start_y + 3;
                    let block_pos = pos.add(dx, dy, dz);

                    if self.is_replaceable(chunk, block_registry, block_pos, false) {
                        if is_hat_bottom {
                            if !inside {
                                self.place_hat_drop_block(chunk, random, block_pos, place_vines);
                            }
                        } else if inside {
                            self.place_hat_block(
                                chunk,
                                random,
                                block_pos,
                                0.1,
                                0.2,
                                if place_vines { 0.1 } else { 0.0 },
                            );
                        } else if corner {
                            self.place_hat_block(
                                chunk,
                                random,
                                block_pos,
                                0.01,
                                0.7,
                                if place_vines { 0.083 } else { 0.0 },
                            );
                        } else {
                            self.place_hat_block(
                                chunk,
                                random,
                                block_pos,
                                5.0e-4,
                                0.98,
                                if place_vines { 0.07 } else { 0.0 },
                            );
                        }
                    }
                }
            }
        }
    }

    fn place_hat_block<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        block_pos: BlockPos,
        decor_prob: f32,
        hat_prob: f32,
        vines_prob: f32,
    ) {
        if random.next_f32() < decor_prob {
            chunk.set_block_state(&block_pos.0, self.decor_state);
        } else if random.next_f32() < hat_prob {
            chunk.set_block_state(&block_pos.0, self.hat_state);
            if random.next_f32() < vines_prob {
                Self::try_place_weeping_vines(chunk, random, block_pos);
            }
        }
    }

    fn place_hat_drop_block<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        block_pos: BlockPos,
        place_vines: bool,
    ) {
        let below = block_pos.down();
        let below_id = GenerationCache::get_block_state(chunk, &below.0).to_block_id();
        let hat_id = Block::from_state_id(self.hat_state.id).id;

        if below_id == hat_id {
            chunk.set_block_state(&block_pos.0, self.hat_state);
        } else if random.next_f32() < 0.15 {
            chunk.set_block_state(&block_pos.0, self.hat_state);
            if place_vines && random.next_bounded_i32(11) == 0 {
                Self::try_place_weeping_vines(chunk, random, block_pos);
            }
        }
    }

    fn try_place_weeping_vines<T: GenerationCache>(
        chunk: &mut T,
        random: &mut RandomGenerator,
        hat_block_pos: BlockPos,
    ) {
        let place_pos = hat_block_pos.down();
        if chunk.is_air(&place_pos.0) {
            let mut goal_vine_height = random.next_inbetween_i32(1, 5);
            if random.next_bounded_i32(7) == 0 {
                goal_vine_height *= 2;
            }

            WeepingVinesFeature::place_weeping_vines_column(
                chunk,
                random,
                place_pos,
                goal_vine_height,
                23,
                25,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProtoChunk;
    use crate::generation::feature::configured_features::{CONFIGURED_FEATURES, ConfiguredFeature};
    use crate::generation::generator::{GeneratorInit, VanillaGenerator, WorldGenerator};
    use pumpkin_data::BlockStateId;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_data::placed_feature::PlacedFeature;
    use pumpkin_util::random::legacy_rand::LegacyRand;
    use pumpkin_util::world_seed::Seed;

    struct TestRegistry;
    impl WorldPortalExt for TestRegistry {
        fn can_place_at(
            &self,
            _block: &Block,
            _state: &BlockState,
            _block_accessor: &dyn crate::world::BlockAccessor,
            _block_pos: &BlockPos,
        ) -> bool {
            true
        }

        fn mirror(
            &self,
            block: &Block,
            state_id: BlockStateId,
            mirror: pumpkin_data::Mirror,
        ) -> &'static BlockState {
            block.mirror(state_id, mirror)
        }

        fn rotate(
            &self,
            block: &Block,
            state_id: BlockStateId,
            rotation: pumpkin_data::Rotation,
        ) -> &'static BlockState {
            block.rotate(state_id, rotation)
        }

        fn spawn_mobs_for_chunk_generation(
            &self,
            _cache: &mut dyn GenerationCache,
            _biome: &'static pumpkin_data::chunk::Biome,
            _chunk_x: i32,
            _chunk_z: i32,
        ) {
        }
    }

    fn configured(
        key: pumpkin_data::configured_feature::ConfiguredFeature,
    ) -> &'static HugeFungusFeature {
        match CONFIGURED_FEATURES.get(&key) {
            Some(ConfiguredFeature::HugeFungus(feature)) => feature,
            _ => panic!("{key:?} must be a huge fungus configured feature"),
        }
    }

    fn run(
        key: pumpkin_data::configured_feature::ConfiguredFeature,
        base: &'static BlockState,
    ) -> (bool, Vec<pumpkin_data::BlockId>) {
        let world_gen = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
            Seed(7),
            Dimension::THE_NETHER,
        )));
        let mut chunk = ProtoChunk::new(0, 0, &world_gen);
        let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(7));

        let pos = BlockPos::new(8, 40, 8);
        chunk.set_block_state(8, 39, 8, base);

        let placed = configured(key).generate(
            &mut chunk,
            &TestRegistry,
            0,
            128,
            PlacedFeature::CrimsonFungi,
            &mut random,
            pos,
        );

        let mut ids = Vec::new();
        for x in 0..16 {
            for z in 0..16 {
                for y in 40..80 {
                    let id = chunk
                        .get_block_state(&pumpkin_util::math::vector3::Vector3::new(x, y, z))
                        .to_block_id();
                    if id != Block::AIR.id {
                        ids.push(id);
                    }
                }
            }
        }
        (placed, ids)
    }

    /// `HugeFungusFeature.place` bails unless the block below the origin is the
    /// configured `validBaseState`. Without this gate every `count_on_every_layer(8)`
    /// candidate places.
    #[test]
    fn rejects_origin_that_is_not_on_the_configured_nylium() {
        use pumpkin_data::configured_feature::ConfiguredFeature as Key;
        let (placed, ids) = run(Key::CrimsonFungus, Block::NETHERRACK.default_state);
        assert!(!placed, "a fungus must not generate off nylium");
        assert!(ids.is_empty(), "a rejected fungus must place no blocks");

        let (placed, _) = run(Key::CrimsonFungus, Block::WARPED_NYLIUM.default_state);
        assert!(
            !placed,
            "the crimson fungus must not accept warped nylium as its base"
        );
    }

    /// The crimson/warped block set comes from the `HugeFungusConfiguration`. Guard both
    /// directions: the variant must follow the configured feature, not the RNG.
    #[test]
    fn block_set_follows_the_configured_feature_variant() {
        use pumpkin_data::configured_feature::ConfiguredFeature as Key;
        let (placed, ids) = run(Key::CrimsonFungus, Block::CRIMSON_NYLIUM.default_state);
        assert!(placed);
        assert!(ids.contains(&Block::CRIMSON_STEM.id));
        assert!(ids.contains(&Block::NETHER_WART_BLOCK.id));
        assert!(!ids.contains(&Block::WARPED_STEM.id));
        assert!(!ids.contains(&Block::WARPED_WART_BLOCK.id));

        let (placed, ids) = run(Key::WarpedFungus, Block::WARPED_NYLIUM.default_state);
        assert!(placed);
        assert!(ids.contains(&Block::WARPED_STEM.id));
        assert!(ids.contains(&Block::WARPED_WART_BLOCK.id));
        assert!(!ids.contains(&Block::CRIMSON_STEM.id));
        assert!(!ids.contains(&Block::NETHER_WART_BLOCK.id));
    }

    /// The fork originally recovered the crimson/warped block set from the placed feature that
    /// referenced the (then configuration-less) huge fungus. With upstream's configured feature
    /// table the variant comes from the configured feature the placed feature names; guard that
    /// the `crimson_fungi` / `warped_fungi` placed features still resolve to the right block set.
    #[test]
    fn block_set_follows_the_placed_feature_variant() {
        use crate::generation::feature::placed_features::{Feature, PLACED_FEATURES};
        use pumpkin_data::configured_feature::ConfiguredFeature as Key;

        let key_for = |placed: PlacedFeature| match PLACED_FEATURES.get(&placed).map(|p| &p.feature)
        {
            Some(Feature::Named(key)) => *key,
            _ => panic!("{placed:?} must name its configured feature"),
        };

        let crimson = key_for(PlacedFeature::CrimsonFungi);
        assert_eq!(crimson, Key::CrimsonFungus);
        let (placed, ids) = run(crimson, Block::CRIMSON_NYLIUM.default_state);
        assert!(placed);
        assert!(ids.contains(&Block::CRIMSON_STEM.id));
        assert!(ids.contains(&Block::NETHER_WART_BLOCK.id));
        assert!(!ids.contains(&Block::WARPED_STEM.id));
        assert!(!ids.contains(&Block::WARPED_WART_BLOCK.id));

        let warped = key_for(PlacedFeature::WarpedFungi);
        assert_eq!(warped, Key::WarpedFungus);
        let (placed, ids) = run(warped, Block::WARPED_NYLIUM.default_state);
        assert!(placed);
        assert!(ids.contains(&Block::WARPED_STEM.id));
        assert!(ids.contains(&Block::WARPED_WART_BLOCK.id));
        assert!(!ids.contains(&Block::CRIMSON_STEM.id));
        assert!(!ids.contains(&Block::NETHER_WART_BLOCK.id));
    }

    /// The fork set `planted` only for the bone-meal path (`*_planted` configured features);
    /// worldgen fungi must stay unplanted so the huge-stem roll and gen-depth check apply.
    #[test]
    fn only_the_planted_configured_features_are_planted() {
        use pumpkin_data::configured_feature::ConfiguredFeature as Key;
        assert!(!configured(Key::CrimsonFungus).planted);
        assert!(!configured(Key::WarpedFungus).planted);
        assert!(configured(Key::CrimsonFungusPlanted).planted);
        assert!(configured(Key::WarpedFungusPlanted).planted);
    }
}

use std::sync::Arc;

use pumpkin_data::configured_feature::ConfiguredFeature as FeatureKey;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockStateId, tag};
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use pumpkin_util::random::{RandomGenerator, RandomImpl};
use pumpkin_world::generation::feature::configured_features::{
    CONFIGURED_FEATURES, ConfiguredFeature,
};

use crate::world::World;
use crate::world::feature_placer::FeatureCache;

/// One entry of vanilla's `TreeGrower` table (`TreeGrower.java:29-69`).
///
/// The trees themselves are configured features, so growing one is the same operation as
/// worldgen placing one - see `crate::world::feature_placer`.
pub struct TreeGrower {
    secondary_chance: f32,
    mega: Option<FeatureKey>,
    secondary_mega: Option<FeatureKey>,
    tree: Option<FeatureKey>,
    secondary_tree: Option<FeatureKey>,
    flowers: Option<FeatureKey>,
    secondary_flowers: Option<FeatureKey>,
}

impl TreeGrower {
    pub const OAK: Self = Self {
        secondary_chance: 0.1,
        mega: None,
        secondary_mega: None,
        tree: Some(FeatureKey::Oak),
        secondary_tree: Some(FeatureKey::FancyOak),
        flowers: Some(FeatureKey::OakBees005),
        secondary_flowers: Some(FeatureKey::FancyOakBees005),
    };
    pub const SPRUCE: Self = Self {
        secondary_chance: 0.5,
        mega: Some(FeatureKey::MegaSpruce),
        secondary_mega: Some(FeatureKey::MegaPine),
        tree: Some(FeatureKey::Spruce),
        secondary_tree: None,
        flowers: None,
        secondary_flowers: None,
    };
    pub const MANGROVE: Self = Self {
        secondary_chance: 0.85,
        mega: None,
        secondary_mega: None,
        tree: Some(FeatureKey::Mangrove),
        secondary_tree: Some(FeatureKey::TallMangrove),
        flowers: None,
        secondary_flowers: None,
    };
    pub const AZALEA: Self = Self::simple(None, Some(FeatureKey::AzaleaTree), None);
    pub const BIRCH: Self = Self::simple(
        None,
        Some(FeatureKey::Birch),
        Some(FeatureKey::BirchBees005),
    );
    pub const JUNGLE: Self = Self::simple(
        Some(FeatureKey::MegaJungleTree),
        Some(FeatureKey::JungleTreeNoVine),
        None,
    );
    pub const ACACIA: Self = Self::simple(None, Some(FeatureKey::Acacia), None);
    pub const CHERRY: Self = Self::simple(
        None,
        Some(FeatureKey::Cherry),
        Some(FeatureKey::CherryBees005),
    );
    pub const DARK_OAK: Self = Self::simple(Some(FeatureKey::DarkOak), None, None);
    pub const PALE_OAK: Self = Self::simple(Some(FeatureKey::PaleOakBonemeal), None, None);

    /// `TreeGrower(name, megaTree, tree, flowers)` (`TreeGrower.java:79-86`).
    const fn simple(
        mega: Option<FeatureKey>,
        tree: Option<FeatureKey>,
        flowers: Option<FeatureKey>,
    ) -> Self {
        Self {
            secondary_chance: 0.0,
            mega,
            secondary_mega: None,
            tree,
            secondary_tree: None,
            flowers,
            secondary_flowers: None,
        }
    }

    /// The `TreeGrower` each `SaplingBlock` and azalea carries, from its `Blocks.java`
    /// registration.
    ///
    /// `mangrove_propagule` is in the saplings tag, but `plant/mangrove_propagule.rs` is
    /// registered after `SaplingBlock` and wins for it, so it never reaches here. It is left out
    /// deliberately: `MangrovePropaguleBlock` grows only when standing and not hanging
    /// (`MangrovePropaguleBlock.java:103-113`), and that file uses [`Self::MANGROVE`] itself.
    #[must_use]
    pub fn for_block(block: &Block) -> Option<&'static Self> {
        Some(match block {
            b if b == &Block::OAK_SAPLING => &Self::OAK,
            b if b == &Block::SPRUCE_SAPLING => &Self::SPRUCE,
            b if b == &Block::BIRCH_SAPLING => &Self::BIRCH,
            b if b == &Block::JUNGLE_SAPLING => &Self::JUNGLE,
            b if b == &Block::ACACIA_SAPLING => &Self::ACACIA,
            b if b == &Block::CHERRY_SAPLING => &Self::CHERRY,
            b if b == &Block::DARK_OAK_SAPLING => &Self::DARK_OAK,
            b if b == &Block::PALE_OAK_SAPLING => &Self::PALE_OAK,
            // `AzaleaBlock.performBonemeal` (`AzaleaBlock.java:57-60`) grows `TreeGrower.AZALEA`.
            b if b == &Block::AZALEA || b == &Block::FLOWERING_AZALEA => &Self::AZALEA,
            _ => return None,
        })
    }

    /// `TreeGrower.getConfiguredMegaFeature` (`TreeGrower.java:123-125`). Only rolls when a
    /// secondary mega tree exists, which keeps the random stream aligned with vanilla.
    fn mega_feature(&self, random: &mut RandomGenerator) -> Option<FeatureKey> {
        if self.secondary_mega.is_some() && random.next_f32() < self.secondary_chance {
            self.secondary_mega
        } else {
            self.mega
        }
    }

    /// `TreeGrower.getConfiguredFeature` (`TreeGrower.java:109-121`).
    fn feature(&self, random: &mut RandomGenerator, has_flowers: bool) -> Option<FeatureKey> {
        if random.next_f32() < self.secondary_chance {
            if has_flowers && self.secondary_flowers.is_some() {
                return self.secondary_flowers;
            }
            if self.secondary_tree.is_some() {
                return self.secondary_tree;
            }
        }
        if has_flowers && self.flowers.is_some() {
            self.flowers
        } else {
            self.tree
        }
    }

    /// `TreeGrower.getMinimumHeight` (`TreeGrower.java:199-209`), with the `orElse(0)` every
    /// caller applies: the trunk placer's base height of the ordinary tree.
    #[must_use]
    pub fn min_height(&self) -> i32 {
        match self.tree.and_then(|key| CONFIGURED_FEATURES.get(&key)) {
            Some(ConfiguredFeature::Tree(tree)) => i32::from(tree.trunk_placer.base_height),
            _ => 0,
        }
    }

    /// `TreeGrower.isTwoByTwoSapling` (`TreeGrower.java:181-187`): compares blocks, not states.
    fn is_two_by_two(world: &World, pos: &BlockPos, block: &Block, dx: i32, dz: i32) -> bool {
        Self::two_by_two(pos, dx, dz)
            .iter()
            .all(|position| world.get_block(position) == block)
    }

    fn two_by_two(pos: &BlockPos, dx: i32, dz: i32) -> [BlockPos; 4] {
        [(dx, dz), (dx + 1, dz), (dx, dz + 1), (dx + 1, dz + 1)]
            .map(|(x, z)| pos.offset(Vector3::new(x, 0, z)))
    }

    /// `TreeGrower.hasFlowers` (`TreeGrower.java:189-197`): any flower in the 5x3x5 box around
    /// the sapling selects the bee-nest variant.
    fn has_flowers(world: &World, pos: &BlockPos) -> bool {
        for dx in -2..=2 {
            for dy in -1..=1 {
                for dz in -2..=2 {
                    if world
                        .get_block(&pos.offset(Vector3::new(dx, dy, dz)))
                        .has_tag(&tag::Block::MINECRAFT_FLOWERS)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// `TreeGrower.growTree` (`TreeGrower.java:127-179`).
    ///
    /// The sapling is cleared before the feature runs and restored if the feature declines. Here
    /// both the clear and the tree are buffered in one [`FeatureCache`], so declining simply
    /// means never committing - see `crate::world::feature_placer`.
    pub fn grow_tree(
        &self,
        world: &Arc<World>,
        pos: &BlockPos,
        block: &Block,
        state_id: BlockStateId,
        random: &mut RandomGenerator,
    ) -> bool {
        if let Some(mega) = self.mega_feature(random) {
            for dx in [0, -1] {
                for dz in [0, -1] {
                    if !Self::is_two_by_two(world, pos, block, dx, dz) {
                        continue;
                    }
                    let mut cache = FeatureCache::new(world);
                    for position in Self::two_by_two(pos, dx, dz) {
                        cache.set_block(position, Block::AIR.default_state.id);
                    }
                    let base = pos.offset(Vector3::new(dx, 0, dz));
                    return cache.place(mega, base, random) && cache.commit();
                }
            }
        }

        let Some(feature) = self.feature(random, Self::has_flowers(world, pos)) else {
            return false;
        };
        // `getFluidState(pos).createLegacyBlock()`: water under a waterlogged propagule, air for
        // everything else.
        let cleared = if state_id.is_waterlogged() {
            Block::WATER.default_state.id
        } else {
            Block::AIR.default_state.id
        };
        let mut cache = FeatureCache::new(world);
        cache.set_block(*pos, cleared);
        cache.place(feature, *pos, random) && cache.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::TreeGrower;
    use pumpkin_data::Block;
    use pumpkin_data::configured_feature::ConfiguredFeature;
    use pumpkin_util::random::{RandomGenerator, xoroshiro128::Xoroshiro};
    use pumpkin_world::generation::feature::configured_features::CONFIGURED_FEATURES;

    /// Dark oak and pale oak carry only a mega tree (`TreeGrower.java:68-69`), so a lone sapling
    /// legitimately grows nothing.
    #[test]
    fn dark_oak_only_grows_as_a_two_by_two() {
        let grower =
            TreeGrower::for_block(&Block::DARK_OAK_SAPLING).expect("dark oak has a grower");
        assert!(grower.tree.is_none());
        assert_eq!(grower.mega, Some(ConfiguredFeature::DarkOak));
        assert_eq!(grower.min_height(), 0);
    }

    /// Mangrove propagules are in the saplings tag but are a separate block class here.
    #[test]
    fn mangrove_propagule_has_no_grower() {
        assert!(TreeGrower::for_block(&Block::MANGROVE_PROPAGULE).is_none());
    }

    /// `TreeFeatures.OAK` uses `StraightTrunkPlacer(4, 2, 0)`.
    #[test]
    fn minimum_height_is_the_trunk_base_height() {
        assert_eq!(TreeGrower::OAK.min_height(), 4);
    }

    /// `TreeGrower.MANGROVE` (`TreeGrower.java:49-58`) rolls the *tall* mangrove below the 0.85
    /// secondary chance and the ordinary one at or above it.
    #[test]
    fn secondary_roll_picks_the_tall_mangrove() {
        let mut low = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(1));
        let mut picked_tall = false;
        let mut picked_short = false;
        for _ in 0..200 {
            match TreeGrower::MANGROVE.feature(&mut low, false) {
                Some(ConfiguredFeature::TallMangrove) => picked_tall = true,
                Some(ConfiguredFeature::Mangrove) => picked_short = true,
                other => panic!("unexpected feature {other:?}"),
            }
        }
        assert!(picked_tall, "an 0.85 chance must produce tall mangroves");
        assert!(picked_short, "the remaining 15% must produce mangroves");
    }

    /// Every configured feature named by the table must exist, or growth silently does nothing.
    #[test]
    fn every_grower_feature_is_registered() {
        let growers = [
            &Block::OAK_SAPLING,
            &Block::SPRUCE_SAPLING,
            &Block::BIRCH_SAPLING,
            &Block::JUNGLE_SAPLING,
            &Block::ACACIA_SAPLING,
            &Block::CHERRY_SAPLING,
            &Block::DARK_OAK_SAPLING,
            &Block::PALE_OAK_SAPLING,
            &Block::AZALEA,
            &Block::FLOWERING_AZALEA,
        ]
        .map(|block| {
            (
                block.name,
                TreeGrower::for_block(block).expect("registered sapling"),
            )
        });
        for (name, grower) in growers
            .into_iter()
            .chain([("mangrove_propagule", &TreeGrower::MANGROVE)])
        {
            for feature in [
                grower.mega,
                grower.secondary_mega,
                grower.tree,
                grower.secondary_tree,
                grower.flowers,
                grower.secondary_flowers,
            ]
            .into_iter()
            .flatten()
            {
                assert!(
                    CONFIGURED_FEATURES.contains_key(&feature),
                    "{feature:?} missing for {name}"
                );
            }
        }
    }
}

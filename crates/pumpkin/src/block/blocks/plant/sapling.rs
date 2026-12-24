use pumpkin_data::{Block, BlockStateId};
use pumpkin_macros::pumpkin_block_from_tag;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::random::RandomGenerator;
use pumpkin_util::random::xoroshiro128::Xoroshiro;
use pumpkin_world::world::BlockFlags;
use rand::RngExt;
use std::sync::Arc;

const GROWTH_LIGHT: u8 = 9;

/// `SaplingBlock.isBonemealSuccess` (`SaplingBlock.java:69-72`).
const BONEMEAL_SUCCESS_CHANCE: f32 = 0.45;

use crate::block::blocks::plant::PlantBlockBase;
use crate::block::blocks::plant::tree_grower::TreeGrower;
use crate::block::{
    BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, RandomTickArgs,
};
use crate::plugin::api::events::world::structure_grow::{StructureGrowEvent, TreeType};
use crate::world::World;

#[pumpkin_block_from_tag("minecraft:saplings")]
pub struct SaplingBlock;

/// `SaplingBlock.randomTick`'s light gate: the raw brightness directly above the sapling
/// must be at least `GROWTH_LIGHT`.
const fn has_enough_light(light_above: u8) -> bool {
    light_above >= GROWTH_LIGHT
}

/// Reads the vanilla `STAGE` property generically, so blocks in the saplings tag that do not
/// carry one (the azaleas) simply report `None` and grow straight away.
fn stage_of(block: &Block, state_id: BlockStateId) -> Option<u8> {
    block.properties(state_id).and_then(|props| {
        props
            .to_props()
            .iter()
            .find(|(key, _)| *key == "stage")
            .and_then(|(_, value)| value.parse::<u8>().ok())
    })
}

fn with_stage(block: &Block, state_id: BlockStateId, stage: &str) -> Option<BlockStateId> {
    let props = block.properties(state_id)?;
    let updated: Vec<(&str, &str)> = props
        .to_props()
        .iter()
        .map(|(key, value)| {
            if *key == "stage" {
                (*key, stage)
            } else {
                (*key, *value)
            }
        })
        .collect();
    Some(block.from_properties(&updated).to_state_id(block))
}

impl SaplingBlock {
    #[must_use]
    pub fn get_tree_type(block: &Block) -> TreeType {
        match block.name {
            "oak_sapling" => TreeType::Oak,
            "spruce_sapling" => TreeType::Spruce,
            "birch_sapling" => TreeType::Birch,
            "jungle_sapling" => TreeType::Jungle,
            "acacia_sapling" => TreeType::Acacia,
            "dark_oak_sapling" | "pale_oak_sapling" => TreeType::DarkOak,
            "cherry_sapling" => TreeType::Cherry,
            "azalea" | "flowering_azalea" => TreeType::Azalea,
            "mangrove_propagule" => TreeType::Mangrove,
            _ => TreeType::Custom,
        }
    }

    /// `SaplingBlock.advanceTree` (`SaplingBlock.java:51-57`): stage 0 only ticks the stage up;
    /// from stage 1 the tree grows. Before growing, a `StructureGrowEvent` is fired so plugins
    /// can cancel the growth.
    pub fn advance_tree(
        world: &Arc<World>,
        pos: &BlockPos,
        block: &Block,
        state_id: BlockStateId,
        bone_meal: bool,
    ) {
        if stage_of(block, state_id) == Some(0) {
            if let Some(new_state_id) = with_stage(block, state_id, "1") {
                world.set_block_state(pos, new_state_id, BlockFlags::NOTIFY_ALL);
            }
            return;
        }

        let tree_type = Self::get_tree_type(block);
        let mut event = StructureGrowEvent::new(*pos, tree_type, bone_meal);
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let Some(grower) = TreeGrower::for_block(block) else {
            return;
        };
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(rand::rng().random()));
        grower.grow_tree(world, pos, block, state_id, &mut random);
    }
}

impl BlockBehaviour for SaplingBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        <Self as PlantBlockBase>::can_place_at(self, args.block_accessor, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        <Self as PlantBlockBase>::get_state_for_neighbor_update(
            self,
            args.world,
            args.position,
            args.state_id,
        )
    }

    /// `SaplingBlock.randomTick` (`SaplingBlock.java:44-49`).
    fn random_tick(&self, args: RandomTickArgs<'_>) {
        if !has_enough_light(args.world.get_max_local_raw_brightness(&args.position.up())) {
            return;
        }
        if rand::rng().random_range(0..7) != 0 {
            return;
        }
        let state_id = args.world.get_block_state_id(args.position);
        Self::advance_tree(args.world, args.position, args.block, state_id, false);
    }

    /// `SaplingBlock.isValidBonemealTarget` (`SaplingBlock.java:59-67`): the column up to the
    /// trunk placer's base height must be inside the build height.
    ///
    /// A tag member with no grower declines, leaving the generic stage-advance in
    /// `item/items/bone_meal.rs` to handle it exactly as before.
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        TreeGrower::for_block(args.block).is_some_and(|grower| {
            args.world
                .is_in_build_limit(args.position.up_height(grower.min_height()))
        })
    }

    /// `SaplingBlock.isBonemealSuccess` (`SaplingBlock.java:69-72`).
    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        rand::rng().random::<f32>() < BONEMEAL_SUCCESS_CHANCE
    }

    /// `SaplingBlock.performBonemeal` (`SaplingBlock.java:74-77`).
    fn perform_bonemeal(&self, args: BonemealArgs<'_>) {
        Self::advance_tree(args.world, args.position, args.block, args.state_id, true);
    }
}

impl PlantBlockBase for SaplingBlock {}

#[cfg(test)]
mod tests {
    use super::{GROWTH_LIGHT, has_enough_light};
    use pumpkin_data::Block;

    #[test]
    fn blocks_growth_below_threshold() {
        assert!(!has_enough_light(GROWTH_LIGHT - 1));
    }

    #[test]
    fn allows_growth_at_and_above_threshold() {
        assert!(has_enough_light(GROWTH_LIGHT));
        assert!(has_enough_light(15));
    }

    /// `AzaleaBlock` has no `.randomTicks()` in its `Blocks.java` registration
    /// (`Blocks.java:5387-5397`): azaleas grow only from bone meal. The tree path here is reached
    /// from `random_tick` too, so it stays correct only while the dispatcher's data flag says the
    /// azaleas are not random-ticked, and the oak-like saplings are.
    #[test]
    fn azaleas_are_not_random_ticked() {
        use pumpkin_data::block_properties::has_random_ticks;
        assert!(!has_random_ticks(Block::AZALEA.default_state.id));
        assert!(!has_random_ticks(Block::FLOWERING_AZALEA.default_state.id));
        assert!(has_random_ticks(Block::OAK_SAPLING.default_state.id));
    }
}

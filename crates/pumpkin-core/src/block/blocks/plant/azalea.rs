use pumpkin_data::fluid::Fluid;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{BlockId, BlockStateId, tag};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockAccessor;

use crate::block::blocks::plant::PlantBlockBase;
use crate::block::blocks::plant::sapling::SaplingBlock;
use crate::block::{
    BlockBehaviour, BlockMetadata, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs,
    PathComputationType,
};

/// `TreeGrower.AZALEA.getMinimumHeight` (`TreeGrower.java:199-209`): the base height of
/// `TreeFeatures.AZALEA_TREE`'s `BendingTrunkPlacer(4, 2, 0, 3, ...)` (`TreeFeatures.java:574-578`).
const AZALEA_TREE_BASE_HEIGHT: i32 = 4;

/// `AzaleaBlock.isValidBonemealTarget` (`AzaleaBlock.java:43-50`) probes
/// `pos.above(minHeight + 2)`.
fn bonemeal_height_probe(pos: &BlockPos) -> BlockPos {
    pos.up_height(AZALEA_TREE_BASE_HEIGHT + 2)
}

/// The decision half of `AzaleaBlock.isValidBonemealTarget` (`AzaleaBlock.java:48`): the probe
/// must be inside the build height and the block above must hold no fluid.
const fn is_valid_bonemeal_target_with(probe_in_build_height: bool, fluid_above: &Fluid) -> bool {
    probe_in_build_height && fluid_above.id == Fluid::EMPTY.id
}

pub struct AzaleaBlock;

impl BlockMetadata for AzaleaBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::AZALEA, BlockId::FLOWERING_AZALEA].into()
    }
}

impl BlockBehaviour for AzaleaBlock {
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

    /// `AzaleaBlock.isValidBonemealTarget` (`AzaleaBlock.java:43-50`).
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        is_valid_bonemeal_target_with(
            args.world
                .is_in_build_limit(bonemeal_height_probe(args.position)),
            args.world.get_fluid(&args.position.up()),
        )
    }

    /// `AzaleaBlock.isBonemealSuccess` (`AzaleaBlock.java:52-55`).
    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        rand::random::<f32>() < 0.45
    }

    /// `AzaleaBlock.performBonemeal` (`AzaleaBlock.java:57-60`) grows `TreeGrower.AZALEA`
    /// directly; azaleas have no `STAGE`, so `advance_tree` goes straight to the tree (and keeps
    /// the fork's `StructureGrowEvent`).
    fn perform_bonemeal(&self, args: BonemealArgs<'_>) {
        SaplingBlock::advance_tree(args.world, args.position, args.block, args.state_id, true);
    }

    /// `AzaleaBlock.isPathfindable` (`AzaleaBlock.java:62-65`).
    fn is_pathfindable(
        &self,
        _state: &pumpkin_data::BlockState,
        _computation_type: PathComputationType,
    ) -> bool {
        false
    }
}

impl PlantBlockBase for AzaleaBlock {
    /// `AzaleaBlock.mayPlaceOn` (`AzaleaBlock.java:37-40`); `#supports_azalea` already contains
    /// `#supports_vegetation` plus clay (`data/minecraft/tags/block/supports_azalea.json`).
    fn can_plant_on_top(&self, block_accessor: &dyn BlockAccessor, pos: &BlockPos) -> bool {
        block_accessor
            .get_block(pos)
            .has_tag(&tag::Block::MINECRAFT_SUPPORTS_AZALEA)
    }

    fn can_place_at(&self, block_accessor: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
        self.can_plant_on_top(block_accessor, &block_pos.down())
    }
}

#[cfg(test)]
mod tests {
    use super::{AzaleaBlock, bonemeal_height_probe, is_valid_bonemeal_target_with};
    use crate::block::blocks::plant::PlantBlockBase;
    use pumpkin_data::fluid::Fluid;
    use pumpkin_data::{Block, BlockState, BlockStateId};
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::world::BlockAccessor;
    use std::collections::HashMap;

    /// Minimal `BlockAccessor` mock. Unlisted positions are air.
    #[derive(Default)]
    struct MockAccessor {
        blocks: HashMap<BlockPos, &'static Block>,
    }

    impl BlockAccessor for MockAccessor {
        fn get_block(&self, position: &BlockPos) -> &'static Block {
            self.blocks.get(position).copied().unwrap_or(&Block::AIR)
        }

        fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
            self.get_block(position).default_state
        }

        fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
            self.get_block(position).default_state.id
        }

        fn get_block_and_state(
            &self,
            position: &BlockPos,
        ) -> (&'static Block, &'static BlockState) {
            (self.get_block(position), self.get_block_state(position))
        }

        fn get_fluid(&self, _position: &BlockPos) -> Fluid {
            Fluid::EMPTY
        }
    }

    /// `AzaleaBlock.mayPlaceOn` uses `#supports_azalea` (`AzaleaBlock.java:37-40`), which adds
    /// clay to `#supports_vegetation`.
    #[test]
    fn survives_on_supports_azalea_only() {
        let pos = BlockPos::new(0, 64, 0);
        for (below, expected) in [
            (&Block::GRASS_BLOCK, true),
            (&Block::CLAY, true),
            (&Block::STONE, false),
        ] {
            let mut world = MockAccessor::default();
            world.blocks.insert(pos.down(), below);
            assert_eq!(
                <AzaleaBlock as PlantBlockBase>::can_place_at(&AzaleaBlock, &world, &pos),
                expected,
                "azalea on {}",
                below.name
            );
        }
    }

    /// `AzaleaBlock.isValidBonemealTarget` (`AzaleaBlock.java:47-48`): probe at
    /// `pos.above(4 + 2)`, and any fluid directly above rejects the bone meal.
    #[test]
    fn bonemeal_target_needs_headroom_and_no_fluid_above() {
        assert_eq!(
            bonemeal_height_probe(&BlockPos::new(0, 64, 0)),
            BlockPos::new(0, 70, 0)
        );
        assert!(is_valid_bonemeal_target_with(true, &Fluid::EMPTY));
        assert!(!is_valid_bonemeal_target_with(false, &Fluid::EMPTY));
        assert!(!is_valid_bonemeal_target_with(true, &Fluid::FLOWING_WATER));
        assert!(!is_valid_bonemeal_target_with(true, &Fluid::FLOWING_LAVA));
    }
}

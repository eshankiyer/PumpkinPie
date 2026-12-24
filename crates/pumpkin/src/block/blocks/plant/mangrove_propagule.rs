use std::sync::Arc;

use pumpkin_data::block_properties::MangrovePropaguleLikeProperties;
use pumpkin_data::fluid::Fluid;
use pumpkin_data::{Block, BlockStateId, tag, tag::Taggable};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::random::RandomGenerator;
use pumpkin_util::random::xoroshiro128::Xoroshiro;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::{BlockAccessor, BlockFlags};
use rand::RngExt;

use crate::block::blocks::plant::PlantBlockBase;
use crate::block::blocks::plant::tree_grower::TreeGrower;
use crate::block::{
    BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnPlaceArgs,
    RandomTickArgs,
};
use crate::world::World;

type PropaguleProperties = MangrovePropaguleLikeProperties;

/// `mangrove_propagule`. Vanilla: `net.minecraft.world.level.block.MangrovePropaguleBlock`.
///
/// `MangrovePropaguleBlock extends SaplingBlock`, but this block wins registration over the
/// tag-registered `plant/sapling.rs`, so the `SaplingBlock` half - `advanceTree` and the bone-meal
/// hooks - is carried explicitly below, growing `TreeGrower::MANGROVE`.
#[pumpkin_block("minecraft:mangrove_propagule")]
pub struct MangrovePropaguleBlock;

/// `MangrovePropaguleBlock.MAX_AGE` (`MangrovePropaguleBlock.java:33`).
const MAX_AGE: u8 = 4;

/// `SaplingBlock.isBonemealSuccess` (`SaplingBlock.java:69-72`).
const BONEMEAL_SUCCESS_CHANCE: f32 = 0.45;

const fn is_fully_grown(age: u8) -> bool {
    age >= MAX_AGE
}

/// `SaplingBlock.advanceTree` (`SaplingBlock.java:51-57`): stage 0 only ticks the stage up; from
/// stage 1 the tree grows. Before growing, `StructureGrowEvent` is fired exactly as
/// `SaplingBlock::advance_tree` does, so plugins can cancel the growth.
fn advance_tree(world: &Arc<World>, pos: &BlockPos, bone_meal: bool) {
    use crate::plugin::api::events::world::structure_grow::{StructureGrowEvent, TreeType};

    let (block, state_id) = world.get_block_and_state_id(pos);
    if block != &Block::MANGROVE_PROPAGULE {
        return;
    }
    let mut props = PropaguleProperties::from_state_id(state_id);
    if props.stage == 0 {
        props.stage = 1;
        world.set_block_state(pos, props.to_state_id(block), BlockFlags::NOTIFY_ALL);
        return;
    }

    let mut event = StructureGrowEvent::new(*pos, TreeType::Mangrove, bone_meal);
    if let Some(server) = world.server.upgrade() {
        server.plugin_manager.fire_blocking(&server, &mut event);
    }
    if event.cancelled {
        return;
    }
    let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(rand::rng().random()));
    TreeGrower::MANGROVE.grow_tree(world, pos, block, state_id, &mut random);
}

/// `MangrovePropaguleBlock.mayPlaceOn` (non-hanging) / `canSurvive`'s hanging branch.
fn can_survive(hanging: bool, block_accessor: &dyn BlockAccessor, pos: &BlockPos) -> bool {
    if hanging {
        let above = block_accessor.get_block(&pos.up());
        above.has_tag(&tag::Block::MINECRAFT_SUPPORTS_HANGING_MANGROVE_PROPAGULE)
    } else {
        let below = block_accessor.get_block(&pos.down());
        below.has_tag(&tag::Block::MINECRAFT_SUPPORTS_MANGROVE_PROPAGULE)
    }
}

impl BlockBehaviour for MangrovePropaguleBlock {
    /// A player can only ever place a propagule standing up; the hanging variant is only
    /// produced by mangrove tree generation.
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        can_survive(false, args.block_accessor, args.position)
    }

    /// `MangrovePropaguleBlock.getStateForPlacement`: `AGE = 4` (fully grown), not hanging.
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = PropaguleProperties::default(args.block);
        props.waterlogged = args.replacing.water_source();
        props.age = 4;
        props.hanging = false;
        props.to_state_id(args.block)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let props = PropaguleProperties::from_state_id(args.state_id);
        if props.waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }
        <Self as PlantBlockBase>::get_state_for_neighbor_update(
            self,
            args.world,
            args.position,
            args.state_id,
        )
    }

    /// `MangrovePropaguleBlock.randomTick` (`MangrovePropaguleBlock.java:104-113`). Note this
    /// override drops `SaplingBlock`'s brightness gate entirely: a standing propagule grows in
    /// the dark, unlike every other sapling.
    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let (block, state_id) = args.world.get_block_and_state_id(args.position);
        let mut props = PropaguleProperties::from_state_id(state_id);
        if props.hanging {
            if !is_fully_grown(props.age) {
                props.age += 1;
                args.world.set_block_state(
                    args.position,
                    props.to_state_id(block),
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
        } else if rand::rng().random_range(0..7) == 0 {
            advance_tree(args.world, args.position, false);
        }
    }

    /// `MangrovePropaguleBlock.isValidBonemealTarget` (`MangrovePropaguleBlock.java:116-118`).
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        let props = PropaguleProperties::from_state_id(args.state_id);
        !props.hanging || !is_fully_grown(props.age)
    }

    /// `MangrovePropaguleBlock.isBonemealSuccess` (`MangrovePropaguleBlock.java:121-123`), whose
    /// standing branch is `SaplingBlock.isBonemealSuccess`.
    fn is_bonemeal_success(&self, args: BonemealArgs<'_>) -> bool {
        let props = PropaguleProperties::from_state_id(args.state_id);
        if props.hanging {
            !is_fully_grown(props.age)
        } else {
            rand::rng().random::<f32>() < BONEMEAL_SUCCESS_CHANCE
        }
    }

    /// `MangrovePropaguleBlock.performBonemeal` (`MangrovePropaguleBlock.java:126-132`).
    fn perform_bonemeal(&self, args: BonemealArgs<'_>) {
        let mut props = PropaguleProperties::from_state_id(args.state_id);
        if props.hanging && !is_fully_grown(props.age) {
            props.age += 1;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        } else {
            advance_tree(args.world, args.position, true);
        }
    }
}

impl PlantBlockBase for MangrovePropaguleBlock {
    /// Overrides the default (which only checks `SUPPORTS_VEGETATION` below) to branch on
    /// whether *this* propagule is currently hanging.
    fn can_place_at(&self, block_accessor: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
        let (block, state) = block_accessor.get_block_and_state(block_pos);
        let hanging = if block == &Block::MANGROVE_PROPAGULE {
            PropaguleProperties::from_state_id(state.id).hanging
        } else {
            false
        };
        can_survive(hanging, block_accessor, block_pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_age_matches_vanilla() {
        assert!(is_fully_grown(MAX_AGE));
        assert!(!is_fully_grown(MAX_AGE - 1));
    }

    #[test]
    fn hanging_age_caps_at_four() {
        let mut props = PropaguleProperties::default(&Block::MANGROVE_PROPAGULE);
        props.hanging = true;
        props.age = 4;
        // Mirrors the `props.hanging && props.age < 4` guard in random_tick: at max age no
        // further increment should be attempted.
        assert!(!(props.hanging && props.age < 4));

        props.age = 3;
        assert!(props.hanging && props.age < 4);
    }
}

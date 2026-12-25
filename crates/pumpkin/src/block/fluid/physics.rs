// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use pumpkin_data::BlockState;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{
    Block, BlockDirection, BlockStateId,
    fluid::{Fluid, FluidState},
    tag,
};

/// `FluidState.canBeReplacedWith` (`FluidState.java:116-118`) delegates to the owning fluid;
/// water and lava provide the live rules in `WaterFluid.java:117-119` and `LavaFluid.java:170-172`.
#[must_use]
pub fn can_be_replaced_with(
    fluid: &Fluid,
    state: &FluidState,
    other: &Fluid,
    direction: BlockDirection,
) -> bool {
    if fluid == &Fluid::EMPTY {
        return true;
    }

    if fluid.matches_type(&Fluid::WATER) {
        return direction == BlockDirection::Down && !other.matches_type(&Fluid::WATER);
    }

    fluid.matches_type(&Fluid::LAVA)
        && state.height >= 0.444_444_45
        && other.matches_type(&Fluid::WATER)
}

/// The fluid and block tests that `FlowingFluid.spread` and `FlowingFluid.canPassThrough` both
/// apply to the position `fluid` wants to enter.
#[must_use]
pub fn can_flow_into(
    target_state: &BlockState,
    target_block: &Block,
    (target_fluid, target_fluid_state): (&Fluid, &FluidState),
    fluid: &Fluid,
    direction: BlockDirection,
) -> bool {
    // `FlowingFluid.canHoldSpecificFluid`: the plants are `LiquidBlockContainer`s whose
    // `canPlaceLiquid` is always false (`KelpBlock.java:51-53`). `FlowingFluid.canHoldAnyFluid`
    // names the bubble column.
    if [
        Block::BUBBLE_COLUMN.id,
        Block::KELP.id,
        Block::KELP_PLANT.id,
        Block::SEAGRASS.id,
        Block::TALL_SEAGRASS.id,
    ]
    .contains(&target_block.id)
        || target_block.is_waterlogged(target_state.id)
    {
        return false;
    }
    if target_fluid == &Fluid::EMPTY {
        can_be_replaced(target_state, target_block, fluid)
    } else {
        can_be_replaced_with(target_fluid, target_fluid_state, fluid, direction)
    }
}

/// Check if a specific block can be replaced by fluid (based on block properties)
#[must_use]
pub fn can_be_replaced(block_state: &BlockState, block: &Block, fluid: &Fluid) -> bool {
    if fluid.matches_type(&Fluid::WATER)
        && block.has_tag(&tag::Block::MINECRAFT_SLABS)
        && !crate::block::blocks::slabs::can_place_liquid(block, block_state.id)
    {
        return false;
    }

    // An already waterlogged block retains its host state and is not replaceable.
    if block.is_waterlogged(block_state.id) {
        return false;
    }

    // Vanilla `LiquidBlockContainer` accepts water into a dry waterloggable block. The caller
    // must change it to the waterlogged state rather than replace the block with a fluid state.
    if fluid.matches_type(&Fluid::WATER) && block.with_waterlogged(block_state.id).is_some() {
        return true;
    }

    // Fluid Logic
    if let Some(other_fluid) = Fluid::from_state_id(block_state.id) {
        if !fluid.matches_type(other_fluid) {
            return true;
        }
        // Replace current fluid if it is a falling source
        if other_fluid.is_source(block_state.id) && other_fluid.is_falling(block_state.id) {
            return true;
        }
    }

    let id = block.id;

    // Water below counts as a hole for water, but `FlowingFluid.canHoldAnyFluid` keeps lava out.
    if id == Block::BUBBLE_COLUMN.id {
        return fluid.matches_type(&Fluid::WATER);
    }

    // Blocks that fluid should never replace
    if block.has_tag(&tag::Block::MINECRAFT_DOORS)
        || block.has_tag(&tag::Block::MINECRAFT_BEDS)
        || block.has_tag(&tag::Block::MINECRAFT_LEAVES)
        || block.has_tag(&tag::Block::MINECRAFT_PRESSURE_PLATES)
        || block.has_tag(&tag::Block::C_CLUSTERS)
        || block.has_tag(&tag::Block::MINECRAFT_WALL_CORALS)
        || block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
        || block.has_tag(&tag::Block::MINECRAFT_PORTALS)
        || id == Block::BELL.id
        || id == Block::BIG_DRIPLEAF.id
        || id == Block::BIG_DRIPLEAF_STEM.id
        || id == Block::SMALL_DRIPLEAF.id
        || id == Block::CAKE.id
        || id == Block::CONDUIT.id
        || id == Block::CAMPFIRE.id
        || id == Block::DRAGON_EGG.id
        || id == Block::KELP.id
        || id == Block::KELP_PLANT.id
        || id == Block::SEAGRASS.id
        || id == Block::TALL_SEAGRASS.id
        || id == Block::LADDER.id
        || id == Block::POINTED_DRIPSTONE.id
        || id == Block::SCAFFOLDING.id
    {
        return false;
    }

    // Only replace air, explicitly replaceable blocks, or carpets
    block_state.replaceable()
        || id == Block::AIR.id
        || block.has_tag(&tag::Block::MINECRAFT_WOOL_CARPETS)
        // Only use PistonBehavior::Destroy if it didn't pass the checks above
        || block_state.piston_behavior == pumpkin_data::block_state::PistonBehavior::Destroy
}

#[must_use]
pub fn waterlogged_replacement_state(
    block_state: &BlockState,
    block: &Block,
    fluid: &Fluid,
) -> Option<BlockStateId> {
    if fluid.matches_type(&Fluid::WATER)
        && block.has_tag(&tag::Block::MINECRAFT_SLABS)
        && !crate::block::blocks::slabs::can_place_liquid(block, block_state.id)
    {
        return None;
    }

    fluid
        .matches_type(&Fluid::WATER)
        .then(|| block.with_waterlogged(block_state.id))
        .flatten()
        .map(|state| {
            if block.has_tag(&tag::Block::MINECRAFT_CANDLES) {
                // The live fluid path calls `CandleBlock::place_liquid` first so it can perform
                // the vanilla extinguish side effects. This pure helper still clears `lit` for
                // callers that only need the resulting waterlogged state.
                let mut props = block
                    .properties(state.id)
                    .expect("waterlogged candle state has properties")
                    .to_props();
                if let Some((_, value)) = props.iter_mut().find(|(key, _)| *key == "lit") {
                    *value = "false";
                }
                block.from_properties(&props).to_state_id(block)
            } else {
                state.id
            }
        })
}

#[cfg(test)]
mod tests {
    use pumpkin_data::{Block, fluid::Fluid};

    use super::{
        can_be_replaced, can_be_replaced_with, can_flow_into, waterlogged_replacement_state,
    };

    #[test]
    fn lava_flows_down_into_water_but_not_into_plants_or_bubble_columns() {
        let source = &Fluid::WATER.states[0];
        let lava_enters = |block: &Block| {
            can_flow_into(
                block.default_state,
                block,
                (&Fluid::FLOWING_WATER, source),
                &Fluid::FLOWING_LAVA,
                pumpkin_data::BlockDirection::Down,
            )
        };
        assert!(lava_enters(&Block::WATER));
        for block in [
            &Block::BUBBLE_COLUMN,
            &Block::KELP,
            &Block::KELP_PLANT,
            &Block::SEAGRASS,
            &Block::TALL_SEAGRASS,
        ] {
            assert!(!lava_enters(block), "{}", block.name);
        }
    }

    // Covers `FluidState.canBeReplacedWith` and the water/lava overrides read at
    // `FluidState.java:116-118`, `WaterFluid.java:117-119`, and `LavaFluid.java:170-172`.
    #[test]
    fn fluid_state_replacement_matches_water_and_lava_rules() {
        assert!(can_be_replaced_with(
            &Fluid::EMPTY,
            &Fluid::EMPTY.states[0],
            &Fluid::LAVA,
            pumpkin_data::BlockDirection::North,
        ));
        assert!(can_be_replaced_with(
            &Fluid::WATER,
            &Fluid::WATER.states[0],
            &Fluid::LAVA,
            pumpkin_data::BlockDirection::Down,
        ));
        assert!(!can_be_replaced_with(
            &Fluid::WATER,
            &Fluid::WATER.states[0],
            &Fluid::LAVA,
            pumpkin_data::BlockDirection::North,
        ));
        assert!(!can_be_replaced_with(
            &Fluid::FLOWING_LAVA,
            &Fluid::FLOWING_LAVA.states[2],
            &Fluid::WATER,
            pumpkin_data::BlockDirection::North,
        ));
        assert!(can_be_replaced_with(
            &Fluid::FLOWING_LAVA,
            &Fluid::FLOWING_LAVA.states[3],
            &Fluid::WATER,
            pumpkin_data::BlockDirection::North,
        ));
    }

    #[test]
    fn water_flows_into_dry_waterloggable_blocks_without_replacing_them() {
        let block = &Block::OAK_SLAB;
        let dry = block.default_state;
        let waterlogged_id = waterlogged_replacement_state(dry, block, &Fluid::WATER)
            .expect("oak slabs have a waterlogged state");

        assert!(can_be_replaced(dry, block, &Fluid::WATER));
        assert!(block.is_waterlogged(waterlogged_id));
        assert!(waterlogged_replacement_state(dry, block, &Fluid::LAVA).is_none());
    }
}

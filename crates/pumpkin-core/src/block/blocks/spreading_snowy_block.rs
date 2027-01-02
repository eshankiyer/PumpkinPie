use std::sync::Arc;

use pumpkin_data::block_properties::{GrassBlockLikeProperties, SnowLikeProperties};
use pumpkin_data::fluid::Fluid;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockDirection, BlockState, BlockStateId};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use pumpkin_world::lighting::light_dampening_into;
use pumpkin_world::world::BlockFlags;

use crate::block::{BlockBehaviour, GetStateForNeighborUpdateArgs, OnPlaceArgs, RandomTickArgs};
use crate::world::World;

/// A covering block that dims light by at least this much makes the block below it die back
/// (`SpreadingSnowyBlock#canStayAlive`).
const MAX_LIGHT_LEVEL: u8 = 15;

/// The `FluidState#getAmount` of a full fluid column (a source, a falling fluid or the water held
/// by a waterlogged block). Vanilla's `canStayAlive` rejects exactly this value.
const FULL_FLUID_AMOUNT: i16 = 8;

/// Minimum `getMaxLocalRawBrightness` above the block for it to spread.
const MIN_SPREAD_BRIGHTNESS: u8 = 9;

/// How many spread attempts vanilla makes per random tick.
const SPREAD_ATTEMPTS: u8 = 4;

/// Base logic for snowy blocks, matching vanilla `net.minecraft.world.level.block.SnowyBlock`.
pub struct SnowyBlock;

impl SnowyBlock {
    /// `SnowyBlock#isSnowySetting` applied to the block covering `position`.
    #[must_use]
    pub fn is_snowy_setting(world: &World, position: &BlockPos) -> bool {
        world
            .get_block(&position.up())
            .has_tag(&tag::Block::MINECRAFT_SNOW)
    }

    /// `SnowyBlock#getStateForPlacement`: the `snowy` property follows the block covering it.
    #[must_use]
    pub fn on_place(block: &Block, world: &World, position: &BlockPos) -> BlockStateId {
        let mut props = GrassBlockLikeProperties::default(block);
        props.snowy = Self::is_snowy_setting(world, position);
        props.to_state_id(block)
    }

    /// `SnowyBlock#updateShape`: only the neighbour above affects `snowy`.
    #[must_use]
    pub fn get_state_for_neighbor_update(args: &GetStateForNeighborUpdateArgs<'_>) -> BlockStateId {
        if args.direction != BlockDirection::Up {
            return args.state_id;
        }
        let mut props = GrassBlockLikeProperties::from_state_id(args.state_id);
        let should_be_snowy = Self::is_snowy_setting(args.world, args.position);
        if props.snowy == should_be_snowy {
            return args.state_id;
        }
        props.snowy = should_be_snowy;
        props.to_state_id(args.block)
    }
}

/// Base logic for spreading snowy blocks (grass block, mycelium), matching vanilla
/// `net.minecraft.world.level.block.SpreadingSnowyBlock`.
pub struct SpreadingSnowyBlock;

impl SpreadingSnowyBlock {
    /// Whether the block at `position` reports a fluid state with an amount of 8
    /// (`FluidState#isFull`), i.e. a fluid source, a falling fluid or a waterlogged block.
    fn is_covered_by_full_fluid(world: &World, position: &BlockPos) -> bool {
        let state_id = world.get_block_state_id(position);

        Fluid::from_state_id(state_id).map_or_else(
            // Not a fluid block itself; a waterlogged block still carries a water source.
            || {
                world
                    .get_fluid(position)
                    .has_tag(&tag::Fluid::MINECRAFT_WATER)
            },
            |fluid| {
                fluid.states.iter().any(|state| {
                    state.block_state_id == state_id && state.level == FULL_FLUID_AMOUNT
                })
            },
        )
    }

    /// The part of `SpreadingSnowyBlock#canStayAlive` that depends only on the two states: a
    /// single snow layer always passes, otherwise the block above must not block all light.
    fn ceiling_lets_light_through(
        state: &'static BlockState,
        above_state: &'static BlockState,
    ) -> bool {
        // Deeper snow has a full bottom face, which vanilla's shape test rejects.
        if Block::from_state_id(above_state.id) == &Block::SNOW {
            return SnowLikeProperties::from_state_id(above_state.id).layers == 1;
        }

        light_dampening_into(state, above_state, BlockDirection::Up, above_state.opacity)
            < MAX_LIGHT_LEVEL
    }

    /// `SpreadingSnowyBlock#canStayAlive`: the block survives as long as whatever covers it
    /// neither holds a full fluid column nor blocks all light.
    fn can_stay_alive(state: &'static BlockState, world: &World, position: &BlockPos) -> bool {
        let above = position.up();
        !Self::is_covered_by_full_fluid(world, &above)
            && Self::ceiling_lets_light_through(state, world.get_block_state(&above))
    }

    /// `SpreadingSnowyBlock#canPropagate`: no spreading into a spot that has water on top.
    fn can_propagate(state: &'static BlockState, world: &World, position: &BlockPos) -> bool {
        Self::can_stay_alive(state, world, position)
            && !world
                .get_fluid(&position.up())
                .has_tag(&tag::Fluid::MINECRAFT_WATER)
    }

    /// `SpreadingSnowyBlock#randomTick`: a covered block turns back into `base_block`, otherwise
    /// it makes four attempts to spread `default_state` onto nearby `base_block`s.
    pub fn random_tick(
        world: &Arc<World>,
        position: &BlockPos,
        base_block: &'static Block,
        default_state: &'static BlockState,
    ) {
        // `snowy` changes neither the shape nor the occlusion, so the default state stands in
        // for the ticked one.
        if !Self::can_stay_alive(default_state, world, position) {
            world.set_block_state(
                position,
                base_block.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            return;
        }

        if world.get_max_local_raw_brightness(&position.up()) < MIN_SPREAD_BRIGHTNESS {
            return;
        }

        for _ in 0..SPREAD_ATTEMPTS {
            // Vanilla: `pos.offset(random.nextInt(3) - 1, random.nextInt(5) - 3, random.nextInt(3) - 1)`
            let target = position.offset(Vector3::new(
                rand::random_range(-1..=1),
                rand::random_range(-3..=1),
                rand::random_range(-1..=1),
            ));

            if world.get_block(&target) != base_block
                || !Self::can_propagate(default_state, world, &target)
            {
                continue;
            }

            world.set_block_state(
                &target,
                SnowyBlock::on_place(Block::from_state_id(default_state.id), world, &target),
                BlockFlags::NOTIFY_ALL,
            );
        }
    }
}

/// Podzol is a plain `SnowyBlock` (`Blocks.java`): it neither spreads nor dies back, it only
/// keeps the `snowy` property in sync with the block covering it.
#[pumpkin_block("minecraft:podzol")]
pub struct PodzolBlock;

impl BlockBehaviour for PodzolBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        SnowyBlock::on_place(args.block, args.world, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        SnowyBlock::get_state_for_neighbor_update(&args)
    }
}

/// `MyceliumBlock extends SpreadingSnowyBlock`, spreading onto and dying back to dirt.
///
/// Unlike `GrassBlock`, `MyceliumBlock` does not implement `BonemealableBlock`. Its
/// `animateTick` spore particle is client-side only and has no server counterpart.
#[pumpkin_block("minecraft:mycelium")]
pub struct MyceliumBlock;

impl BlockBehaviour for MyceliumBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        SnowyBlock::on_place(args.block, args.world, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        SnowyBlock::get_state_for_neighbor_update(&args)
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        SpreadingSnowyBlock::random_tick(
            args.world,
            args.position,
            &Block::DIRT,
            Block::MYCELIUM.default_state,
        );
    }
}

#[cfg(test)]
mod test {
    use super::{MIN_SPREAD_BRIGHTNESS, SPREAD_ATTEMPTS, SpreadingSnowyBlock};
    use pumpkin_data::{
        Block, BlockState,
        block_properties::{GrassBlockLikeProperties, SnowLikeProperties},
        tag::{self, Taggable},
    };

    fn ceiling_kills_mycelium(above_state: &'static BlockState) -> bool {
        !SpreadingSnowyBlock::ceiling_lets_light_through(Block::MYCELIUM.default_state, above_state)
    }

    #[test]
    fn spread_attempts_and_brightness_threshold_match_vanilla() {
        assert_eq!(SPREAD_ATTEMPTS, 4);
        assert_eq!(MIN_SPREAD_BRIGHTNESS, 9);
    }

    #[test]
    fn opaque_ceiling_kills_mycelium() {
        assert!(ceiling_kills_mycelium(Block::STONE.default_state));
    }

    #[test]
    fn transparent_ceiling_does_not_kill_mycelium() {
        assert!(!ceiling_kills_mycelium(Block::AIR.default_state));
    }

    #[test]
    fn single_snow_layer_does_not_kill_mycelium() {
        let mut props = SnowLikeProperties::default(&Block::SNOW);
        props.layers = 1;
        let state = BlockState::from_id(props.to_state_id(&Block::SNOW));
        assert!(!ceiling_kills_mycelium(state));
    }

    #[test]
    fn two_snow_layers_kill_mycelium() {
        let mut props = SnowLikeProperties::default(&Block::SNOW);
        props.layers = 2;
        let state = BlockState::from_id(props.to_state_id(&Block::SNOW));
        assert!(ceiling_kills_mycelium(state));
    }

    /// `isSnowySetting` keys off `BlockTags.SNOW`, which holds both the layer block and the full
    /// snow block; dirt-like ground above podzol must not set it.
    #[test]
    fn snow_tag_membership_matches_vanilla() {
        assert!(Block::SNOW.has_tag(&tag::Block::MINECRAFT_SNOW));
        assert!(Block::SNOW_BLOCK.has_tag(&tag::Block::MINECRAFT_SNOW));
        assert!(!Block::DIRT.has_tag(&tag::Block::MINECRAFT_SNOW));
        assert!(!Block::AIR.has_tag(&tag::Block::MINECRAFT_SNOW));
    }

    /// Podzol carries the same single `snowy` property `SnowyBlock` declares
    /// (SnowyBlock.java:57-60), and its default state is the un-snowy one (SnowyBlock.java:28).
    #[test]
    fn podzol_has_a_snowy_property_defaulting_to_false() {
        let props = GrassBlockLikeProperties::from_state_id(Block::PODZOL.default_state.id);
        assert!(!props.snowy);

        let mut snowy = GrassBlockLikeProperties::default(&Block::PODZOL);
        snowy.snowy = true;
        assert_ne!(
            snowy.to_state_id(&Block::PODZOL),
            Block::PODZOL.default_state.id
        );
    }
}

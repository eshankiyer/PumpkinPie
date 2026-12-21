use crate::block::blocks::copper_weathering;
use crate::block::blocks::redstone::block_receives_redstone_power;
use crate::block::{
    BlockBehaviour, BlockMetadata, GetComparatorOutputArgs, OnNeighborUpdateArgs, OnPlaceArgs,
    PlacedArgs, RandomTickArgs,
};
use pumpkin_data::BlockId;
use pumpkin_data::BlockStateId;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_world::world::BlockFlags;

type CopperBulbLikeProperties = pumpkin_data::block_properties::CopperBulbLikeProperties;

pub struct CopperBulbBlock;

impl BlockMetadata for CopperBulbBlock {
    fn ids() -> Box<[BlockId]> {
        [
            BlockId::COPPER_BULB,
            BlockId::EXPOSED_COPPER_BULB,
            BlockId::WEATHERED_COPPER_BULB,
            BlockId::OXIDIZED_COPPER_BULB,
            BlockId::WAXED_COPPER_BULB,
            BlockId::WAXED_EXPOSED_COPPER_BULB,
            BlockId::WAXED_WEATHERED_COPPER_BULB,
            BlockId::WAXED_OXIDIZED_COPPER_BULB,
        ]
        .into()
    }
}

impl BlockBehaviour for CopperBulbBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = CopperBulbLikeProperties::default(args.block);
        let is_receiving_power = block_receives_redstone_power(args.world, args.position);
        if is_receiving_power {
            props.lit = true;
            args.world.play_block_sound(
                Sound::BlockCopperBulbTurnOn,
                SoundCategory::Blocks,
                *args.position,
            );
            props.powered = true;
        }
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        // `CopperBulbBlock.onPlace` (CopperBulbBlock.java:148-152) runs `checkAndFlip` on every
        // arrival, not just a player placement, so a bulb pushed into a powered spot by a
        // piston or written by /setblock still flips. `on_place` above only covers the
        // player-placement path.
        if pumpkin_data::Block::from_state_id(args.old_state_id) == args.block {
            return;
        }
        Self::check_and_flip(args.world, args.block, args.position);
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        Self::check_and_flip(args.world, args.block, args.position);
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        // `WeatheringCopperBulbBlock.randomTick` -> `ChangeOverTimeBlock.changeOverTime`
        // (ChangeOverTimeBlock.java:16-21); the next stage keeps LIT/POWERED.
        let oxidation_stages = [
            &pumpkin_data::Block::COPPER_BULB,
            &pumpkin_data::Block::EXPOSED_COPPER_BULB,
            &pumpkin_data::Block::WEATHERED_COPPER_BULB,
            &pumpkin_data::Block::OXIDIZED_COPPER_BULB,
        ];

        let current_state_id = args.world.get_block_state_id(args.position);
        let current_props = CopperBulbLikeProperties::from_state_id(current_state_id);

        copper_weathering::try_oxidize_copper(
            args.world,
            args.position,
            args.block,
            &oxidation_stages,
            |next_block| {
                let mut new_props = CopperBulbLikeProperties::default(next_block);
                new_props.lit = current_props.lit;
                new_props.powered = current_props.powered;
                new_props.to_state_id(next_block)
            },
        );
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        let props = CopperBulbLikeProperties::from_state_id(args.state.id);
        Some(if props.lit { 15 } else { 0 })
    }
}

impl CopperBulbBlock {
    /// `CopperBulbBlock.checkAndFlip` (CopperBulbBlock.java:163-174).
    fn check_and_flip(
        world: &std::sync::Arc<crate::world::World>,
        block: &pumpkin_data::Block,
        position: &pumpkin_util::math::position::BlockPos,
    ) {
        let state = world.get_block_state(position);
        let mut props = CopperBulbLikeProperties::from_state_id(state.id);
        let signal = block_receives_redstone_power(world, position);
        if props.powered == signal {
            return;
        }
        if !props.powered {
            props.lit = !props.lit;
            world.play_block_sound(
                if props.lit {
                    Sound::BlockCopperBulbTurnOn
                } else {
                    Sound::BlockCopperBulbTurnOff
                },
                SoundCategory::Blocks,
                *position,
            );
        }
        props.powered = signal;
        world.set_block_state(position, props.to_state_id(block), BlockFlags::NOTIFY_ALL);
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        let props = CopperBulbLikeProperties::from_state_id(args.state.id);
        if props.lit { Some(15) } else { Some(0) }
    }
}

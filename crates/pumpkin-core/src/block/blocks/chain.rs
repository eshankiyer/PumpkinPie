use crate::block::blocks::copper_weathering;
use crate::block::{BlockBehaviour, BlockMetadata, OnPlaceArgs, RandomTickArgs};
use pumpkin_data::Block;
use pumpkin_data::block_properties::Axis;
use pumpkin_data::{BlockDirection, BlockId, BlockStateId};

type ChainLikeProperties = pumpkin_data::block_properties::IronChainLikeProperties;

// Iron chain plus the whole copper_chain family, unwaxed and waxed. `is_pathfindable` is not
// overridden: the centralized `pathfindable::is_pathfindable` already returns false for every
// block in the `minecraft:chains` tag, matching vanilla `ChainBlock.isPathfindable`.
pub struct ChainBlock;

impl BlockMetadata for ChainBlock {
    fn ids() -> Box<[BlockId]> {
        [
            BlockId::IRON_CHAIN,
            BlockId::COPPER_CHAIN,
            BlockId::EXPOSED_COPPER_CHAIN,
            BlockId::WEATHERED_COPPER_CHAIN,
            BlockId::OXIDIZED_COPPER_CHAIN,
            BlockId::WAXED_COPPER_CHAIN,
            BlockId::WAXED_EXPOSED_COPPER_CHAIN,
            BlockId::WAXED_WEATHERED_COPPER_CHAIN,
            BlockId::WAXED_OXIDIZED_COPPER_CHAIN,
        ]
        .into()
    }
}

impl BlockBehaviour for ChainBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = ChainLikeProperties::default(args.block);
        props.r#waterlogged = args.replacing.water_source();
        props.r#axis = match args.direction {
            BlockDirection::East | BlockDirection::West => Axis::X,
            BlockDirection::Up | BlockDirection::Down => Axis::Y,
            BlockDirection::North | BlockDirection::South => Axis::Z,
        };

        props.to_state_id(args.block)
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        // No tag gate needed: the oxidation_stages table below only contains the
        // copper_chain family, so this is a no-op for iron_chain.
        let current_state_id = args.world.get_block_state_id(args.position);
        let current_props = ChainLikeProperties::from_state_id(current_state_id);

        let oxidation_stages = [
            &Block::COPPER_CHAIN,
            &Block::EXPOSED_COPPER_CHAIN,
            &Block::WEATHERED_COPPER_CHAIN,
            &Block::OXIDIZED_COPPER_CHAIN,
        ];

        copper_weathering::try_oxidize_copper(
            args.world,
            args.position,
            args.block,
            &oxidation_stages,
            |next_block| {
                let mut new_props = ChainLikeProperties::default(next_block);
                new_props.r#waterlogged = current_props.r#waterlogged;
                new_props.r#axis = current_props.r#axis;
                new_props.to_state_id(next_block)
            },
        );
    }
}

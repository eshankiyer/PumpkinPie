use super::TreeDecorator;
use crate::generation::proto_chunk::GenerationCache;
use pumpkin_data::{
    Block, BlockState,
    block_properties::{BlockProperties, VineLikeProperties},
};
use pumpkin_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

pub struct TrunkVineTreeDecorator;

impl TrunkVineTreeDecorator {
    pub fn generate<T: GenerationCache>(
        chunk: &mut T,
        random: &mut RandomGenerator,
        log_positions: &[BlockPos],
        decorations: &mut Vec<BlockPos>,
    ) {
        for pos in log_positions {
            if random.next_bounded_i32(3) > 0 && chunk.is_air(&pos.west().0) {
                let mut vine = VineLikeProperties::default(&Block::VINE);
                vine.east = true;
                TreeDecorator::set_decoration(
                    chunk,
                    decorations,
                    pos.west(),
                    BlockState::from_id(vine.to_state_id(&Block::VINE)),
                );
            }

            if random.next_bounded_i32(3) > 0 && chunk.is_air(&pos.east().0) {
                let mut vine = VineLikeProperties::default(&Block::VINE);
                vine.west = true;
                TreeDecorator::set_decoration(
                    chunk,
                    decorations,
                    pos.east(),
                    BlockState::from_id(vine.to_state_id(&Block::VINE)),
                );
            }

            if random.next_bounded_i32(3) > 0 && chunk.is_air(&pos.north().0) {
                let mut vine = VineLikeProperties::default(&Block::VINE);
                vine.south = true;
                TreeDecorator::set_decoration(
                    chunk,
                    decorations,
                    pos.north(),
                    BlockState::from_id(vine.to_state_id(&Block::VINE)),
                );
            }

            if random.next_bounded_i32(3) > 0 && chunk.is_air(&pos.south().0) {
                let mut vine = VineLikeProperties::default(&Block::VINE);
                vine.north = true;
                TreeDecorator::set_decoration(
                    chunk,
                    decorations,
                    pos.south(),
                    BlockState::from_id(vine.to_state_id(&Block::VINE)),
                );
            }
        }
    }
}

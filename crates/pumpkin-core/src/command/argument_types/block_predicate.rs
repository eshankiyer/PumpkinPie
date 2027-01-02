use crate::world::World;
pub use pumpkin_command::argument_types::block_predicate::*;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;

pub trait BlockPredicateExt {
    /// Whether the block at `pos`, with its block entity, matches.
    fn test(&self, world: &World, pos: &BlockPos) -> bool;
}

impl BlockPredicateExt for BlockPredicate {
    fn test(&self, world: &World, pos: &BlockPos) -> bool {
        let (block, state_id) = world.get_block_and_state_id(pos);
        self.test_with(block, state_id, || {
            world.get_block_entity(pos).map(|block_entity| {
                let mut nbt = NbtCompound::new();
                block_entity.write_internal(&mut nbt);
                nbt
            })
        })
    }
}

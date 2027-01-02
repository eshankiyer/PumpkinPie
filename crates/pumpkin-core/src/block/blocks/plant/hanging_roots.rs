use pumpkin_data::block_properties::MangroveRootsLikeProperties as HangingRootsLikeProperties;
use pumpkin_data::fluid::Fluid;
use pumpkin_data::{Block, BlockDirection, BlockStateId};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockAccessor;

use crate::block::{BlockBehaviour, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnPlaceArgs};

/// `HangingRootsBlock` (`net/minecraft/world/level/block/HangingRootsBlock.java:22`).
///
/// A hanging plant with exactly two behaviours: it needs a downward-sturdy face above it, and it
/// is waterloggable.
#[pumpkin_block("minecraft:hanging_roots")]
pub struct HangingRootsBlock;

impl HangingRootsBlock {
    /// `HangingRootsBlock#canSurvive` (HangingRootsBlock.java:58-63): the block above must present
    /// a sturdy DOWN face. Vanilla checks nothing else, so this reads the actual state above, not
    /// any property of that block's default state.
    #[must_use]
    pub fn can_survive(world: &dyn BlockAccessor, pos: &BlockPos) -> bool {
        world
            .get_block_state(&pos.up())
            .is_side_solid(BlockDirection::Down)
    }
}

impl BlockBehaviour for HangingRootsBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        Self::can_survive(args.block_accessor, args.position)
    }

    /// `HangingRootsBlock#getStateForPlacement` (HangingRootsBlock.java:47-56).
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = HangingRootsLikeProperties::default(args.block);
        props.waterlogged = args.replacing.water_source();
        props.to_state_id(args.block)
    }

    /// `HangingRootsBlock#updateShape` (HangingRootsBlock.java:70-90): only an update from above
    /// can break the roots, and losing that support breaks them immediately rather than
    /// scheduling a tick. Otherwise a waterlogged block schedules a water tick.
    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.direction == BlockDirection::Up && !Self::can_survive(args.world, args.position) {
            return Block::AIR.default_state.id;
        }

        let props = HangingRootsLikeProperties::from_state_id(args.state_id);
        if props.waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }

        args.state_id
    }
}

#[cfg(test)]
mod test {
    use super::HangingRootsBlock;
    use pumpkin_data::block_properties::MangroveRootsLikeProperties;
    use pumpkin_data::fluid::Fluid;
    use pumpkin_data::{Block, BlockDirection, BlockState, BlockStateId};
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::world::BlockAccessor;

    /// Holds one block state directly above the origin; everything else is air.
    struct Above(&'static BlockState);

    impl BlockAccessor for Above {
        fn get_block(&self, position: &BlockPos) -> &'static Block {
            Block::from_state_id(self.get_block_state(position).id)
        }

        fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
            if *position == BlockPos::ZERO.up() {
                self.0
            } else {
                Block::AIR.default_state
            }
        }

        fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
            self.get_block_state(position).id
        }

        fn get_block_and_state(
            &self,
            position: &BlockPos,
        ) -> (&'static Block, &'static BlockState) {
            let state = self.get_block_state(position);
            (Block::from_state_id(state.id), state)
        }

        fn get_fluid(&self, _position: &BlockPos) -> Fluid {
            Fluid::EMPTY
        }
    }

    /// Vanilla's support test is `isFaceSturdy(..., Direction.DOWN)` on the block above, so a full
    /// block holds the roots up and air does not.
    #[test]
    fn support_face_test_separates_stone_from_air() {
        assert!(HangingRootsBlock::can_survive(
            &Above(Block::STONE.default_state),
            &BlockPos::ZERO
        ));
        assert!(!HangingRootsBlock::can_survive(
            &Above(Block::AIR.default_state),
            &BlockPos::ZERO
        ));
    }

    /// `canSurvive` is exactly `isFaceSturdy(DOWN)` of the state above, for every block state.
    /// An extra condition (such as the supporting block's default state being solid) would refuse
    /// supports vanilla allows.
    #[test]
    fn survival_is_exactly_the_down_face_of_the_state_above() {
        for raw in 0..BlockStateId::COUNT {
            let state = BlockStateId::new(raw).unwrap().to_state();
            assert_eq!(
                HangingRootsBlock::can_survive(&Above(state), &BlockPos::ZERO),
                state.is_side_solid(BlockDirection::Down),
                "state {raw}"
            );
        }
    }

    /// `HangingRootsBlock` declares exactly one property, `WATERLOGGED`
    /// (HangingRootsBlock.java:37-40), so it has two states and defaults to dry.
    #[test]
    fn hanging_roots_is_waterloggable_and_defaults_dry() {
        assert_eq!(Block::HANGING_ROOTS.states.len(), 2);
        let props =
            MangroveRootsLikeProperties::from_state_id(Block::HANGING_ROOTS.default_state.id);
        assert!(!props.waterlogged);
    }
}

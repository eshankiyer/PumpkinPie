use pumpkin_data::block_properties::{BlockProperties, CocoaLikeProperties, HorizontalFacing};
use pumpkin_data::{
    Block, BlockDirection, BlockStateId, HorizontalFacingExt,
    tag::{self, Taggable},
};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::{BlockAccessor, BlockFlags};
use rand::RngExt;

use crate::block::blocks::vine::get_nearest_looking_directions;
use crate::block::{
    BlockBehaviour, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnPlaceArgs,
    RandomTickArgs,
};
use crate::entity::player::Player;
use pumpkin_protocol::java::server::play::SUseItemOn;

/// `CocoaBlock` (`net/minecraft/world/level/block/CocoaBlock.java:28`).
///
/// Cocoa had no behaviour at all: pods never ripened, never responded to bone meal, and stayed
/// floating when the jungle log they hung on was mined.
#[pumpkin_block("minecraft:cocoa")]
pub struct CocoaBlock;

/// `CocoaBlock.MAX_AGE` (CocoaBlock.java:30).
const MAX_AGE: u8 = 2;

/// `CocoaBlock#randomTick` grows on a 1-in-5 roll (CocoaBlock.java:53).
const GROWTH_CHANCE: i32 = 5;

/// `CocoaBlock#canSurvive` (CocoaBlock.java:61-65): the block the pod FACES must be in
/// `BlockTags.SUPPORTS_COCOA` - unlike most wall-mounted blocks, cocoa's `FACING` points AT its
/// support rather than away from it.
fn can_survive(world: &dyn BlockAccessor, position: &BlockPos, facing: BlockDirection) -> bool {
    world
        .get_block(&position.offset(facing.to_offset()))
        .has_tag(&tag::Block::MINECRAFT_SUPPORTS_COCOA)
}

/// The facing loop of `CocoaBlock#getStateForPlacement` (CocoaBlock.java:72-88): the first
/// horizontal direction in the placer's nearest-looking order whose block supports cocoa, or
/// `None` when vanilla returns `null` and the placement fails.
fn placement_facing(
    world: &dyn BlockAccessor,
    position: &BlockPos,
    looking_order: impl IntoIterator<Item = BlockDirection>,
) -> Option<HorizontalFacing> {
    looking_order
        .into_iter()
        .filter_map(|direction| direction.to_horizontal_facing())
        .find(|facing| can_survive(world, position, facing.to_block_direction()))
}

/// `BlockPlaceContext.getNearestLookingDirections` for a player placement. `toward_clicked` is
/// the direction Pumpkin hands placement hooks: from the placed position toward the clicked block,
/// i.e. the opposite of the clicked face. Vanilla moves exactly that direction to the front unless
/// the clicked block itself is being replaced (`replaceClicked`), which is the case when the
/// placement position is the clicked position.
fn player_looking_order(
    player: &Player,
    position: &BlockPos,
    toward_clicked: BlockDirection,
    use_item_on: &SUseItemOn,
) -> [BlockDirection; 6] {
    let replace_clicked = *position == use_item_on.position;
    get_nearest_looking_directions(player, replace_clicked, toward_clicked.opposite())
}

fn facing_of(state_id: BlockStateId) -> BlockDirection {
    CocoaLikeProperties::from_state_id(state_id, &Block::COCOA)
        .facing
        .to_block_direction()
}

impl BlockBehaviour for CocoaBlock {
    /// `CocoaBlock#getStateForPlacement` (CocoaBlock.java:72-88): `FACING` is the first
    /// horizontal direction in `context.getNearestLookingDirections()` that can support the pod.
    /// That order starts with the side the player clicked, so a pod placed against a log attaches
    /// to that log even when another log is nearer the player's look direction.
    /// `can_place_at` has already rejected placements where no direction works.
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let looking_order =
            player_looking_order(args.player, args.position, args.direction, args.use_item_on);
        let Some(facing) = placement_facing(args.world, args.position, looking_order) else {
            return BlockStateId::AIR;
        };
        let mut props = CocoaLikeProperties::default(args.block);
        props.facing = facing;
        props.to_state_id(args.block)
    }

    /// A player placement succeeds exactly when `getStateForPlacement` finds a facing; any other
    /// caller checks `canSurvive` (CocoaBlock.java:61-65) against the state's own `FACING`.
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        if let (Some(player), Some(direction), Some(use_item_on)) =
            (args.player, args.direction, args.use_item_on)
        {
            let looking_order = player_looking_order(player, args.position, direction, use_item_on);
            return placement_facing(args.block_accessor, args.position, looking_order).is_some();
        }
        can_survive(args.block_accessor, args.position, facing_of(args.state.id))
    }

    /// `CocoaBlock#randomTick` (CocoaBlock.java:51-59). `isRandomlyTicking` stops at age 2
    /// (CocoaBlock.java:46-49), which the age check below reproduces.
    fn random_tick(&self, args: RandomTickArgs<'_>) {
        if rand::rng().random_range(0..GROWTH_CHANCE) != 0 {
            return;
        }
        let state_id = args.world.get_block_state_id(args.position);
        let mut props = CocoaLikeProperties::from_state_id(state_id, args.block);
        if props.age >= MAX_AGE {
            return;
        }
        props.age += 1;
        args.world.set_block_state(
            args.position,
            props.to_state_id(args.block),
            BlockFlags::NOTIFY_LISTENERS,
        );
    }

    /// `CocoaBlock#updateShape` (CocoaBlock.java:90-104): only the neighbour the pod faces can
    /// break it, and it breaks immediately rather than scheduling a tick.
    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let facing = facing_of(args.state_id);
        if args.direction == facing && !can_survive(args.world, args.position, facing) {
            return BlockStateId::AIR;
        }
        args.state_id
    }

    /// `CocoaBlock#isValidBonemealTarget` (CocoaBlock.java:106-109).
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        CocoaLikeProperties::from_state_id(args.state_id, args.block).age < MAX_AGE
    }

    /// `CocoaBlock#isBonemealSuccess` (CocoaBlock.java:111-114) is unconditionally true.
    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        true
    }

    /// `CocoaBlock#performBonemeal` (CocoaBlock.java:116-119) advances one age step, with no
    /// feature placement, so it is fully portable.
    fn perform_bonemeal(&self, args: BonemealArgs<'_>) {
        let mut props = CocoaLikeProperties::from_state_id(args.state_id, args.block);
        if props.age >= MAX_AGE {
            return;
        }
        props.age += 1;
        args.world.set_block_state(
            args.position,
            props.to_state_id(args.block),
            BlockFlags::NOTIFY_LISTENERS,
        );
    }
}

#[cfg(test)]
mod test {
    use super::{MAX_AGE, facing_of, placement_facing};
    use crate::block::blocks::vine::nearest_looking_directions;
    use pumpkin_data::block_properties::{BlockProperties, CocoaLikeProperties, HorizontalFacing};
    use pumpkin_data::fluid::Fluid;
    use pumpkin_data::{
        Block, BlockDirection, BlockState, BlockStateId,
        tag::{self, Taggable},
    };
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

    /// `getStateForPlacement` walks the nearest-looking directions, skips vertical ones, and
    /// takes the first horizontal one with a jungle log (CocoaBlock.java:77-84).
    #[test]
    fn placement_takes_first_supported_looking_direction() {
        let pos = BlockPos::new(0, 64, 0);
        let mut world = MockAccessor::default();
        world.blocks.insert(
            pos.offset(BlockDirection::East.to_offset()),
            &Block::JUNGLE_LOG,
        );
        world.blocks.insert(
            pos.offset(BlockDirection::West.to_offset()),
            &Block::JUNGLE_LOG,
        );
        world.blocks.insert(
            pos.offset(BlockDirection::Down.to_offset()),
            &Block::JUNGLE_LOG,
        );

        let looking = [
            BlockDirection::Down,
            BlockDirection::North,
            BlockDirection::West,
            BlockDirection::East,
            BlockDirection::South,
            BlockDirection::Up,
        ];
        assert_eq!(
            placement_facing(&world, &pos, looking),
            Some(HorizontalFacing::West)
        );

        // Only a log below: vertical directions never count, so placement fails.
        let mut below_only = MockAccessor::default();
        below_only.blocks.insert(
            pos.offset(BlockDirection::Down.to_offset()),
            &Block::JUNGLE_LOG,
        );
        assert_eq!(placement_facing(&below_only, &pos, looking), None);
    }

    /// `BlockPlaceContext.getNearestLookingDirections` puts the opposite of the clicked face
    /// first, so with logs on two sides the pod attaches to the log that was clicked, not the
    /// one nearest the player's look direction.
    #[test]
    fn placement_prefers_the_clicked_log() {
        let pos = BlockPos::new(0, 64, 0);
        let mut world = MockAccessor::default();
        world.blocks.insert(
            pos.offset(BlockDirection::East.to_offset()),
            &Block::JUNGLE_LOG,
        );
        world.blocks.insert(
            pos.offset(BlockDirection::West.to_offset()),
            &Block::JUNGLE_LOG,
        );

        // Player looks mostly west; they clicked the WEST face of the east log.
        let facing_order = [
            BlockDirection::West,
            BlockDirection::Down,
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::Up,
            BlockDirection::East,
        ];
        let looking = nearest_looking_directions(facing_order, false, BlockDirection::West);
        assert_eq!(looking[0], BlockDirection::East);
        assert_eq!(
            placement_facing(&world, &pos, looking),
            Some(HorizontalFacing::East)
        );

        // When the clicked block itself is replaced, no reordering happens.
        let looking = nearest_looking_directions(facing_order, true, BlockDirection::West);
        assert_eq!(
            placement_facing(&world, &pos, looking),
            Some(HorizontalFacing::West)
        );
    }

    /// `AGE_2` gives three ages and `FACING` four horizontals: twelve states
    /// (CocoaBlock.java:121-124).
    #[test]
    fn cocoa_has_three_ages_in_four_directions() {
        assert_eq!(MAX_AGE, 2);
        assert_eq!(Block::COCOA.states.len(), 12);
    }

    /// Vanilla keys survival off `BlockTags.SUPPORTS_COCOA` (CocoaBlock.java:64), which is the
    /// jungle log family, not any solid block.
    #[test]
    fn supports_cocoa_tag_is_jungle_logs() {
        assert!(Block::JUNGLE_LOG.has_tag(&tag::Block::MINECRAFT_SUPPORTS_COCOA));
        assert!(Block::JUNGLE_WOOD.has_tag(&tag::Block::MINECRAFT_SUPPORTS_COCOA));
        assert!(!Block::STONE.has_tag(&tag::Block::MINECRAFT_SUPPORTS_COCOA));
        assert!(!Block::OAK_LOG.has_tag(&tag::Block::MINECRAFT_SUPPORTS_COCOA));
    }

    /// Cocoa's `FACING` points AT the log, so the support is one step along the facing, not
    /// against it - the opposite convention from wall banners and amethyst clusters.
    #[test]
    fn facing_points_at_the_support() {
        for (facing, expected) in [
            (HorizontalFacing::North, BlockDirection::North),
            (HorizontalFacing::South, BlockDirection::South),
            (HorizontalFacing::East, BlockDirection::East),
            (HorizontalFacing::West, BlockDirection::West),
        ] {
            let mut props = CocoaLikeProperties::default(&Block::COCOA);
            props.facing = facing;
            assert_eq!(facing_of(props.to_state_id(&Block::COCOA)), expected);
        }
    }
}

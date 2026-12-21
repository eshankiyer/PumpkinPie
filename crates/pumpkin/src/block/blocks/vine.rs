use crate::{
    block::{
        BlockBehaviour, CanPlaceAtArgs, CanUpdateAtArgs, GetStateForNeighborUpdateArgs,
        OnPlaceArgs, RandomTickArgs, UseWithItemArgs, blocks::abstract_multiface::can_attach_to,
        registry::BlockActionResult,
    },
    entity::{EntityBase, player::Player},
    world::World,
};
use pumpkin_data::{
    Block, BlockDirection, BlockState, BlockStateId, FacingExt, HorizontalFacingExt,
    block_properties::{BlockProperties, VineLikeProperties},
    block_rotation::{Mirror, Rotation},
    item::Item,
};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::{BlockAccessor, BlockFlags};
use rand::RngExt;

#[pumpkin_block("minecraft:vine")]
pub struct VineBlock;

/// Every face a vine can carry (`VineBlock.PROPERTY_BY_DIRECTION`: all directions but `DOWN`).
const FACE_COUNT: usize = 5;

impl BlockBehaviour for VineBlock {
    /// `VineBlock.randomTick` (`VineBlock.java:169-248`).
    fn random_tick(&self, args: RandomTickArgs<'_>) {
        if !args.world.level_info.load().game_rules.spread_vines {
            return;
        }
        if rand::rng().random_range(0..4) != 0 {
            return;
        }
        spread(args.world, args.position);
    }

    /// `VineBlock.getStateForPlacement`: the first of the player's nearest looking directions
    /// (excluding `DOWN`) that is not already occupied and can support a face gets one.
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let (clicked_block, clicked_state_id) = args.world.get_block_and_state_id(args.position);
        let clicked_is_vine = clicked_block == &Block::VINE;
        let result = if clicked_is_vine {
            VineLikeProperties::from_state_id(clicked_state_id, args.block)
        } else {
            VineLikeProperties::default(args.block)
        };

        let nearest_directions =
            get_nearest_looking_directions(args.player, clicked_is_vine, args.direction);

        for direction in nearest_directions {
            if direction != BlockDirection::Down {
                let face_occupied = clicked_is_vine && face(result, direction);
                if !face_occupied && can_support_at_face(args.world, args.position, direction) {
                    return with_face(result, direction, true).to_state_id(args.block);
                }
            }
        }

        if clicked_is_vine && count_faces(result) > 0 {
            result.to_state_id(args.block)
        } else {
            Block::AIR.default_state.id
        }
    }

    /// Placement check mirroring `getStateForPlacement` returning non-null.
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        let (clicked_block, clicked_state) = args.block_accessor.get_block_and_state(args.position);
        let clicked_is_vine = clicked_block == &Block::VINE;
        let result = if clicked_is_vine {
            VineLikeProperties::from_state_id(clicked_state.id, args.block)
        } else {
            VineLikeProperties::default(args.block)
        };

        if clicked_is_vine && count_faces(result) >= FACE_COUNT {
            return false;
        }

        let nearest_directions = args.player.map_or_else(
            || {
                args.direction.map_or(
                    [
                        BlockDirection::North,
                        BlockDirection::South,
                        BlockDirection::West,
                        BlockDirection::East,
                        BlockDirection::Up,
                        BlockDirection::Down,
                    ],
                    |click_dir| {
                        [
                            click_dir.opposite(),
                            BlockDirection::Up,
                            BlockDirection::North,
                            BlockDirection::South,
                            BlockDirection::West,
                            BlockDirection::East,
                        ]
                    },
                )
            },
            |player| {
                let click_dir = args.direction.unwrap_or(BlockDirection::Down);
                get_nearest_looking_directions(player, clicked_is_vine, click_dir)
            },
        );

        for direction in nearest_directions {
            if direction != BlockDirection::Down {
                let face_occupied = clicked_is_vine && face(result, direction);
                if !face_occupied
                    && can_support_at_face(args.block_accessor, args.position, direction)
                {
                    return true;
                }
            }
        }

        clicked_is_vine && count_faces(result) > 0
    }

    /// `VineBlock.updateShape` (`VineBlock.java:150-165`).
    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.direction == BlockDirection::Down {
            return args.state_id;
        }

        let updated = get_updated_state(
            VineLikeProperties::from_state_id(args.state_id, args.block),
            args.world,
            args.position,
        );
        if count_faces(updated) == 0 {
            Block::AIR.default_state.id
        } else {
            updated.to_state_id(args.block)
        }
    }

    /// `VineBlock.canBeReplaced`: a vine can take another face while it has fewer than five.
    fn can_update_at(&self, args: CanUpdateAtArgs<'_>) -> bool {
        let (clicked_block, clicked_state) = args.world.get_block_and_state(args.position);
        if clicked_block != &Block::VINE {
            return false;
        }
        let props = VineLikeProperties::from_state_id(clicked_state.id, clicked_block);
        count_faces(props) < FACE_COUNT
    }

    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        if args.item_stack.item.id != Item::VINE.id {
            return BlockActionResult::Pass;
        }

        let state = args.world.get_block_state(args.position);
        let props = VineLikeProperties::from_state_id(state.id, args.block);
        if count_faces(props) >= FACE_COUNT {
            return BlockActionResult::Pass;
        }

        let nearest_directions =
            get_nearest_looking_directions(args.player, true, BlockDirection::Down);

        for direction in nearest_directions {
            if direction != BlockDirection::Down
                && !face(props, direction)
                && can_support_at_face(args.world.as_ref(), args.position, direction)
            {
                args.world.set_block_state(
                    args.position,
                    with_face(props, direction, true).to_state_id(args.block),
                    BlockFlags::NOTIFY_ALL,
                );
                return BlockActionResult::Consume;
            }
        }

        BlockActionResult::Pass
    }

    /// `VineBlock.rotate`.
    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        let props = VineLikeProperties::from_state_id(state_id, block);
        let mut rotated_props = props;
        match rotation {
            Rotation::Rotate180 => {
                rotated_props.north = props.south;
                rotated_props.east = props.west;
                rotated_props.south = props.north;
                rotated_props.west = props.east;
            }
            Rotation::CounterClockwise90 => {
                rotated_props.north = props.east;
                rotated_props.east = props.south;
                rotated_props.south = props.west;
                rotated_props.west = props.north;
            }
            Rotation::Clockwise90 => {
                rotated_props.north = props.west;
                rotated_props.east = props.north;
                rotated_props.south = props.east;
                rotated_props.west = props.south;
            }
            Rotation::None => {}
        }
        BlockState::from_id(rotated_props.to_state_id(block))
    }

    /// `VineBlock.mirror`.
    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        let props = VineLikeProperties::from_state_id(state_id, block);
        let mut mirrored_props = props;
        match mirror {
            Mirror::LeftRight => {
                mirrored_props.north = props.south;
                mirrored_props.south = props.north;
            }
            Mirror::FrontBack => {
                mirrored_props.east = props.west;
                mirrored_props.west = props.east;
            }
            Mirror::None => {}
        }
        BlockState::from_id(mirrored_props.to_state_id(block))
    }
}

/// `BlockPlaceContext.getNearestLookingDirections`: the player's facing order, with the
/// opposite of the clicked face moved to the front unless the clicked block is being replaced.
#[must_use]
pub fn get_nearest_looking_directions(
    player: &Player,
    replace_clicked: bool,
    clicked_face: BlockDirection,
) -> [BlockDirection; 6] {
    let fs = player.get_entity().get_entity_facing_order();
    nearest_looking_directions(
        fs.map(|facing| facing.to_block_direction()),
        replace_clicked,
        clicked_face,
    )
}

/// The ordering step of `BlockPlaceContext.getNearestLookingDirections`, given the placer's
/// `Direction.orderedByNearest` facing order. `clicked_face` is the face of the clicked block
/// that was hit (`hitResult.getDirection()`), not the direction from the placed block toward it.
#[must_use]
pub fn nearest_looking_directions(
    mut directions: [BlockDirection; 6],
    replace_clicked: bool,
    clicked_face: BlockDirection,
) -> [BlockDirection; 6] {
    if !replace_clicked {
        let target = clicked_face.opposite();
        let mut index = 0;
        while index < directions.len() && directions[index] != target {
            index += 1;
        }

        if index > 0 && index < directions.len() {
            directions.copy_within(0..index, 1);
            directions[0] = target;
        }
    }
    directions
}

/// `VineBlock.countFaces`.
const fn count_faces(props: VineLikeProperties) -> usize {
    props.up as usize
        + props.north as usize
        + props.south as usize
        + props.west as usize
        + props.east as usize
}

/// `VineBlock.getUpdatedState` (`VineBlock.java:124-148`).
fn get_updated_state(
    mut props: VineLikeProperties,
    accessor: &dyn BlockAccessor,
    pos: &BlockPos,
) -> VineLikeProperties {
    let above_pos = pos.up();
    if props.up {
        // Vanilla passes `Direction.DOWN` here (not `UP`), so `canAttachTo` tests the face of
        // the block above that points *up*; kept as-is for parity.
        props.up = is_acceptable_neighbour(accessor, &above_pos, BlockDirection::Down);
    }

    let mut above_props: Option<Option<VineLikeProperties>> = None;
    for direction in [
        BlockDirection::North,
        BlockDirection::East,
        BlockDirection::South,
        BlockDirection::West,
    ] {
        if face(props, direction) {
            let mut can_support = can_support_at_face(accessor, pos, direction);
            if !can_support {
                let above = above_props.get_or_insert_with(|| {
                    let (above_block, above_state) = accessor.get_block_and_state(&above_pos);
                    (above_block == &Block::VINE)
                        .then(|| VineLikeProperties::from_state_id(above_state.id, above_block))
                });
                can_support = above.is_some_and(|above| face(above, direction));
            }
            props = with_face(props, direction, can_support);
        }
    }

    props
}

/// `VineBlock.getPropertyForFace` read (`VineBlock.java:343`). `DOWN` has no property in
/// vanilla; the callers below never pass it.
const fn face(props: VineLikeProperties, direction: BlockDirection) -> bool {
    match direction {
        BlockDirection::Down => false,
        BlockDirection::Up => props.up,
        BlockDirection::North => props.north,
        BlockDirection::South => props.south,
        BlockDirection::West => props.west,
        BlockDirection::East => props.east,
    }
}

const fn with_face(
    mut props: VineLikeProperties,
    direction: BlockDirection,
    value: bool,
) -> VineLikeProperties {
    match direction {
        BlockDirection::Down => (),
        BlockDirection::Up => props.up = value,
        BlockDirection::North => props.north = value,
        BlockDirection::South => props.south = value,
        BlockDirection::West => props.west = value,
        BlockDirection::East => props.east = value,
    }
    props
}

/// `VineBlock.hasHorizontalConnection` (`VineBlock.java:262-264`).
const fn has_horizontal_connection(props: VineLikeProperties) -> bool {
    props.north || props.east || props.south || props.west
}

/// `VineBlock.isAcceptableNeighbour` (`VineBlock.java:118-120`), which forwards to
/// `MultifaceBlock.canAttachTo` on the state *at* `neighbour_pos`.
fn is_acceptable_neighbour(
    accessor: &dyn BlockAccessor,
    neighbour_pos: &BlockPos,
    direction_to_neighbour: BlockDirection,
) -> bool {
    can_attach_to(
        accessor.get_block_state(neighbour_pos),
        direction_to_neighbour,
    )
}

/// `VineBlock.canSupportAtFace` (`VineBlock.java:99-116`).
fn can_support_at_face(
    accessor: &dyn BlockAccessor,
    pos: &BlockPos,
    direction: BlockDirection,
) -> bool {
    if direction == BlockDirection::Down {
        return false;
    }
    if is_acceptable_neighbour(accessor, &pos.offset(direction.to_offset()), direction) {
        return true;
    }
    if direction == BlockDirection::Up {
        return false;
    }
    let above_pos = pos.up();
    let (above_block, above_state) = accessor.get_block_and_state(&above_pos);
    above_block == &Block::VINE
        && face(
            VineLikeProperties::from_state_id(above_state.id, above_block),
            direction,
        )
}

/// `VineBlock.canSpread` (`VineBlock.java:266-281`): at most four other vines in the
/// 9x3x9 box centred on `pos`.
fn can_spread(accessor: &dyn BlockAccessor, pos: &BlockPos) -> bool {
    let mut remaining = 5;
    for x in -4..=4 {
        for y in -1..=1 {
            for z in -4..=4 {
                let probe = BlockPos::new(pos.0.x + x, pos.0.y + y, pos.0.z + z);
                if accessor.get_block(&probe) == &Block::VINE {
                    remaining -= 1;
                    if remaining <= 0 {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// `VineBlock.copyRandomFaces` (`VineBlock.java:249-260`).
fn copy_random_faces(from: VineLikeProperties, mut to: VineLikeProperties) -> VineLikeProperties {
    for direction in BlockDirection::horizontal_worldgen() {
        let direction = direction.to_block_direction();
        if rand::rng().random::<bool>() && face(from, direction) {
            to = with_face(to, direction, true);
        }
    }
    to
}

/// `VineBlock.randomTick`'s body (`VineBlock.java:171-247`), entered once the
/// `nextInt(4) == 0` gate and the `spreadVines` game rule have both passed.
#[expect(clippy::too_many_lines)]
fn spread(world: &std::sync::Arc<World>, pos: &BlockPos) {
    let (block, state_id) = world.get_block_and_state_id(pos);
    if block != &Block::VINE {
        return;
    }
    let state = VineLikeProperties::from_state_id(state_id, block);
    let test_direction = BlockDirection::all()[rand::rng().random_range(0..6usize)];
    let above_pos = pos.up();

    if test_direction.is_horizontal() && !face(state, test_direction) {
        if !can_spread(world.as_ref(), pos) {
            return;
        }
        let test_pos = pos.offset(test_direction.to_offset());
        if world.get_block_state(&test_pos).is_air() {
            let cw = test_direction.rotate_clockwise();
            let ccw = test_direction.rotate_counter_clockwise();
            let cw_connected = face(state, cw);
            let ccw_connected = face(state, ccw);
            let cw_test_pos = test_pos.offset(cw.to_offset());
            let ccw_test_pos = test_pos.offset(ccw.to_offset());

            if cw_connected && is_acceptable_neighbour(world.as_ref(), &cw_test_pos, cw) {
                place_vine(world, &test_pos, cw);
            } else if ccw_connected && is_acceptable_neighbour(world.as_ref(), &ccw_test_pos, ccw) {
                place_vine(world, &test_pos, ccw);
            } else {
                let opposite = test_direction.opposite();
                if cw_connected
                    && world.get_block_state(&cw_test_pos).is_air()
                    && is_acceptable_neighbour(
                        world.as_ref(),
                        &pos.offset(cw.to_offset()),
                        opposite,
                    )
                {
                    place_vine(world, &cw_test_pos, opposite);
                } else if ccw_connected
                    && world.get_block_state(&ccw_test_pos).is_air()
                    && is_acceptable_neighbour(
                        world.as_ref(),
                        &pos.offset(ccw.to_offset()),
                        opposite,
                    )
                {
                    place_vine(world, &ccw_test_pos, opposite);
                } else if rand::rng().random::<f32>() < 0.05
                    && is_acceptable_neighbour(world.as_ref(), &test_pos.up(), BlockDirection::Up)
                {
                    place_vine(world, &test_pos, BlockDirection::Up);
                }
            }
        } else if is_acceptable_neighbour(world.as_ref(), &test_pos, test_direction) {
            let grown = with_face(state, test_direction, true);
            world.set_block_state(
                pos,
                grown.to_state_id(&Block::VINE),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
        return;
    }

    if test_direction == BlockDirection::Up && pos.0.y < world.get_top_y() {
        if can_support_at_face(world.as_ref(), pos, test_direction) {
            let grown = with_face(state, BlockDirection::Up, true);
            world.set_block_state(
                pos,
                grown.to_state_id(&Block::VINE),
                BlockFlags::NOTIFY_LISTENERS,
            );
            return;
        }

        if world.get_block_state(&above_pos).is_air() {
            if !can_spread(world.as_ref(), pos) {
                return;
            }
            let mut above_state = state;
            for direction in BlockDirection::horizontal_worldgen() {
                let direction = direction.to_block_direction();
                if rand::rng().random::<bool>()
                    || !is_acceptable_neighbour(
                        world.as_ref(),
                        &above_pos.offset(direction.to_offset()),
                        direction,
                    )
                {
                    above_state = with_face(above_state, direction, false);
                }
            }
            if has_horizontal_connection(above_state) {
                world.set_block_state(
                    &above_pos,
                    above_state.to_state_id(&Block::VINE),
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
            return;
        }
    }

    if pos.0.y > world.get_bottom_y() {
        let below_pos = pos.down();
        let (below_block, below_state) = world.get_block_and_state(&below_pos);
        if below_state.is_air() || below_block == &Block::VINE {
            let before = if below_state.is_air() {
                VineLikeProperties::default(&Block::VINE)
            } else {
                VineLikeProperties::from_state_id(below_state.id, below_block)
            };
            let after = copy_random_faces(state, before);
            if before != after && has_horizontal_connection(after) {
                world.set_block_state(
                    &below_pos,
                    after.to_state_id(&Block::VINE),
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
        }
    }
}

fn place_vine(world: &std::sync::Arc<World>, pos: &BlockPos, direction: BlockDirection) {
    let props = with_face(VineLikeProperties::default(&Block::VINE), direction, true);
    world.set_block_state(
        pos,
        props.to_state_id(&Block::VINE),
        BlockFlags::NOTIFY_LISTENERS,
    );
}

#[cfg(test)]
mod tests {
    use super::{face, has_horizontal_connection, with_face};
    use pumpkin_data::{
        Block, BlockDirection,
        block_properties::{BlockProperties, VineLikeProperties},
    };

    #[test]
    fn down_has_no_face_property() {
        // VineBlock.java:343 - getPropertyForFace has no DOWN entry.
        let props = VineLikeProperties::default(&Block::VINE);
        assert!(!face(props, BlockDirection::Down));
        assert_eq!(with_face(props, BlockDirection::Down, true), props);
    }

    #[test]
    fn faces_round_trip() {
        let mut props = VineLikeProperties::default(&Block::VINE);
        for direction in [
            BlockDirection::Up,
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::West,
            BlockDirection::East,
        ] {
            props = with_face(props, direction, true);
            assert!(face(props, direction));
        }
    }

    #[test]
    fn horizontal_connection_ignores_up() {
        // VineBlock.java:262-264 checks NORTH/EAST/SOUTH/WEST only.
        let up_only = with_face(
            VineLikeProperties::default(&Block::VINE),
            BlockDirection::Up,
            true,
        );
        assert!(!has_horizontal_connection(up_only));
        assert!(has_horizontal_connection(with_face(
            up_only,
            BlockDirection::North,
            true
        )));
    }
}

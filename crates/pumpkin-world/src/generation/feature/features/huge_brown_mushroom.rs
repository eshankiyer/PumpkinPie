use pumpkin_data::{
    Block, BlockState,
    block_properties::{BlockProperties, BrownMushroomBlockLikeProperties, is_air},
    tag,
};
use pumpkin_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::proto_chunk::GenerationCache;

/// Vanilla `AbstractHugeMushroomFeature.getTreeHeight`.
pub fn mushroom_tree_height(random: &mut RandomGenerator) -> i32 {
    let mut height = random.next_bounded_i32(3) + 4;
    if random.next_bounded_i32(12) == 0 {
        height *= 2;
    }
    height
}

/// Vanilla `AbstractHugeMushroomFeature.isValidPosition` height bounds: the origin must sit
/// above the bottom block and the whole tree plus one block must fit below `getMaxY()`.
pub(super) fn mushroom_fits_height<T: GenerationCache>(
    chunk: &T,
    pos: BlockPos,
    tree_height: i32,
) -> bool {
    let min_y = i32::from(chunk.bottom_y());
    // `HeightLimitView::top_y` is exclusive; vanilla `getMaxY` is the last buildable block.
    let max_y = i32::from(chunk.top_y()) - 1;
    pos.0.y >= min_y + 1 && pos.0.y + tree_height + 1 <= max_y
}

/// Vanilla `AbstractHugeMushroomFeature.placeMushroomBlock`: only air or blocks tagged
/// `replaceable_by_mushrooms` are overwritten.
pub(super) fn place_mushroom_block<T: GenerationCache>(
    chunk: &mut T,
    pos: BlockPos,
    state: &'static BlockState,
) {
    let current = GenerationCache::get_block_state(chunk, &pos.0);
    if is_air(current)
        || current
            .to_block_id()
            .has_tag(tag::Block::MINECRAFT_REPLACEABLE_BY_MUSHROOMS)
    {
        chunk.set_block_state(&pos.0, state);
    }
}

/// Vanilla `AbstractHugeMushroomFeature.placeTrunk` with the configured stem provider from
/// `TreeFeatures` (mushroom stem, `up = false`, `down = false`).
pub(super) fn place_mushroom_trunk<T: GenerationCache>(
    chunk: &mut T,
    pos: BlockPos,
    tree_height: i32,
) {
    let mut stem_props = BrownMushroomBlockLikeProperties::default(&Block::MUSHROOM_STEM);
    stem_props.up = false;
    stem_props.down = false;
    let stem_state = BlockState::from_id(stem_props.to_state_id(&Block::MUSHROOM_STEM));
    for dy in 0..tree_height {
        let stem_pos = BlockPos::new(pos.0.x, pos.0.y + dy, pos.0.z);
        place_mushroom_block(chunk, stem_pos, stem_state);
    }
}

pub struct HugeBrownMushroomFeature;

const FOLIAGE_RADIUS: i32 = 3;

/// Vanilla `HugeBrownMushroomFeature.getTreeRadiusForHeight`
/// (`HugeBrownMushroomFeature.java:58-61`) for the configured foliage radius from
/// `TreeFeatures.java:350-359`.
const fn get_tree_radius_for_height(yo: i32) -> i32 {
    if yo <= 3 { 0 } else { FOLIAGE_RADIUS }
}

impl HugeBrownMushroomFeature {
    /// Vanilla `AbstractHugeMushroomFeature.isValidPosition`: the tree must fit in the world
    /// height, the ground below the origin must match `huge_brown_mushroom_can_place_on`, and
    /// every block the trunk/cap will occupy must currently be air or leaves, or vanilla aborts
    /// placement entirely rather than overwriting it (e.g. water).
    #[allow(clippy::unused_self)]
    fn is_valid_position<T: GenerationCache>(&self, chunk: &T, pos: BlockPos, height: i32) -> bool {
        if !mushroom_fits_height(chunk, pos, height) {
            return false;
        }

        let below = GenerationCache::get_block_state(chunk, &pos.down().0).to_block_id();
        if !below.has_tag(tag::Block::MINECRAFT_HUGE_BROWN_MUSHROOM_CAN_PLACE_ON) {
            return false;
        }

        let check = |dx: i32, dy: i32, dz: i32| -> bool {
            let check_pos = BlockPos::new(pos.0.x + dx, pos.0.y + dy, pos.0.z + dz);
            let state_id = GenerationCache::get_block_state(chunk, &check_pos.0);
            is_air(state_id) || state_id.to_block_id().has_tag(tag::Block::MINECRAFT_LEAVES)
        };

        // Vanilla AbstractHugeMushroomFeature checks every radius returned by
        // getTreeRadiusForHeight for dy in 0..=treeHeight.
        for dy in 0..=height {
            let radius = get_tree_radius_for_height(dy);
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    if !check(dx, dy, dz) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Vanilla `HugeBrownMushroomFeature.makeCap` (`HugeBrownMushroomFeature.java:17-56`)
    /// with the configured radius and brown cap provider from `TreeFeatures.java:350-359`.
    fn make_cap<T: GenerationCache>(chunk: &mut T, pos: BlockPos, height: i32) {
        let radius = FOLIAGE_RADIUS;
        let cap_y = pos.0.y + height;
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                let min_x = dx == -radius;
                let max_x = dx == radius;
                let min_z = dz == -radius;
                let max_z = dz == radius;
                let x_edge = min_x || max_x;
                let z_edge = min_z || max_z;
                if !x_edge || !z_edge {
                    let west = min_x || (z_edge && dx == 1 - radius);
                    let east = max_x || (z_edge && dx == radius - 1);
                    let north = min_z || (x_edge && dz == 1 - radius);
                    let south = max_z || (x_edge && dz == radius - 1);
                    let mut state =
                        BrownMushroomBlockLikeProperties::default(&Block::BROWN_MUSHROOM_BLOCK);
                    state.up = true;
                    state.down = false;
                    state.west = west;
                    state.east = east;
                    state.north = north;
                    state.south = south;
                    let cap_pos = BlockPos::new(pos.0.x + dx, cap_y, pos.0.z + dz);
                    place_mushroom_block(
                        chunk,
                        cap_pos,
                        BlockState::from_id(state.to_state_id(&Block::BROWN_MUSHROOM_BLOCK)),
                    );
                }
            }
        }
    }

    /// Vanilla `AbstractHugeMushroomFeature.place`: tree height, validity check, cap, trunk.
    #[allow(clippy::unused_self)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        _min_y: i8,
        _height: u16,
        _feature: pumpkin_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let tree_height = mushroom_tree_height(random);

        if !self.is_valid_position(chunk, pos, tree_height) {
            return false;
        }

        Self::make_cap(chunk, pos, tree_height);
        place_mushroom_trunk(chunk, pos, tree_height);
        true
    }
}

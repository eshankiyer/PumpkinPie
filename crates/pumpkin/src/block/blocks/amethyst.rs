use crate::block::BlockBehaviour;
use crate::block::BlockMetadata;
use crate::block::CanPlaceAtArgs;
use crate::block::GetStateForNeighborUpdateArgs;
use crate::block::OnPlaceArgs;
use crate::block::OnProjectileHitArgs;
use crate::block::RandomTickArgs;
use crate::block::blocks::abstract_wall_mounting::WallMountedBlock;
use pumpkin_data::Block;
use pumpkin_data::BlockDirection;
use pumpkin_data::BlockId;
use pumpkin_data::BlockStateId;
use pumpkin_data::FacingExt;
use pumpkin_data::block_properties::AmethystClusterLikeProperties;
use pumpkin_data::block_properties::BlockProperties;
use pumpkin_data::block_properties::Facing;
use pumpkin_data::block_properties::WaterLikeProperties;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_world::world::BlockFlags;
use rand::RngExt;

pub struct AmethystBlock;

impl BlockMetadata for AmethystBlock {
    fn ids() -> Box<[BlockId]> {
        [
            BlockId::SMALL_AMETHYST_BUD,
            BlockId::MEDIUM_AMETHYST_BUD,
            BlockId::LARGE_AMETHYST_BUD,
            BlockId::AMETHYST_CLUSTER,
        ]
        .into()
    }
}

impl BlockBehaviour for AmethystBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props =
            AmethystClusterLikeProperties::from_state_id(args.block.default_state.id, args.block);
        props.facing = clicked_face_facing(args.direction);
        props.waterlogged = args.replacing.water_source();
        props.to_state_id(args.block)
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        // Use the provided direction, or fallback to the current state's direction if missing
        let direction = args
            .direction
            .unwrap_or_else(|| self.get_direction(args.state.id, args.block));

        WallMountedBlock::can_place_at(self, args.block_accessor, args.position, direction)
    }

    fn on_projectile_hit(&self, args: OnProjectileHitArgs<'_>) {
        play_chime(&args);
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        WallMountedBlock::get_state_for_neighbor_update(self, args)
    }
}

impl WallMountedBlock for AmethystBlock {
    fn get_direction(&self, state_id: BlockStateId, block: &Block) -> BlockDirection {
        let props = AmethystClusterLikeProperties::from_state_id(state_id, block);
        props.facing.to_block_direction()
    }
}

/// `AmethystClusterBlock#getStateForPlacement` (`AmethystClusterBlock.java:88`) sets `FACING` to
/// `context.getClickedFace()`. `OnPlaceArgs::direction` points from the new block toward its
/// support (the registry passes `face.opposite()`), so the clicked face is its opposite. Buds
/// therefore face away from their support, the same way `BuddingAmethystBlock` grows them
/// (`facing = grow_direction`).
const fn clicked_face_facing(direction: BlockDirection) -> Facing {
    direction.to_facing().opposite()
}

/// `AmethystBlock#onProjectileHit` (`net/minecraft/world/level/block/AmethystBlock.java:25-31`):
/// a projectile striking any amethyst block rings the chime at a random pitch. The guard there is
/// `!level.isClientSide()`, so this is server-side behaviour, not a client particle effect.
///
/// `AmethystClusterBlock` and `BuddingAmethystBlock` both extend `AmethystBlock`, so every bud,
/// cluster, budding block and plain amethyst block shares it.
fn play_chime(args: &OnProjectileHitArgs<'_>) {
    let pitch = 0.5 + rand::rng().random::<f32>() * 1.2;
    args.world.play_sound_fine(
        Sound::BlockAmethystBlockChime,
        SoundCategory::Blocks,
        &args.position.to_f64().add_raw(0.5, 0.5, 0.5),
        1.0,
        pitch,
    );
}

/// `amethyst_block`, registered straight as `AmethystBlock` in `Blocks.java`. The chime is its
/// only behaviour; the wall-mounting in `AmethystBlock` above belongs to `AmethystClusterBlock`.
pub struct SolidAmethystBlock;

impl BlockMetadata for SolidAmethystBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::AMETHYST_BLOCK].into()
    }
}

impl BlockBehaviour for SolidAmethystBlock {
    fn on_projectile_hit(&self, args: OnProjectileHitArgs<'_>) {
        play_chime(&args);
    }
}

/// `budding_amethyst`: randomly spawns/grows amethyst buds on an adjacent face.
///
/// Vanilla: `net.minecraft.world.level.block.BuddingAmethystBlock`.
pub struct BuddingAmethystBlock;

impl BlockMetadata for BuddingAmethystBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::BUDDING_AMETHYST].into()
    }
}

/// Port of `BuddingAmethystBlock.canClusterGrowAtState`.
///
/// True for `state.isAir()` (air, cave air, void air), or a water block whose fluid state
/// `isFull()`. `LiquidBlock#getFluidState` maps level 0 to the source and levels 8..=15 to
/// falling flow with amount 8, both of which are full.
#[must_use]
pub fn can_cluster_grow_at_state(block: &Block, state_id: BlockStateId) -> bool {
    if block.default_state.is_air() {
        return true;
    }
    if block == &Block::WATER {
        let level = WaterLikeProperties::from_state_id(state_id, block).level;
        return level == 0 || level >= 8;
    }
    false
}

/// Whether `relative_state`'s fluid is water: either the block itself is a water source/flow,
/// or (for an existing amethyst bud/cluster) its own `waterlogged` property is set. Mirrors
/// `relativeState.getFluidState().is(Fluids.WATER)` used when building the grown block's state.
fn relative_state_is_water(block: &Block, state_id: BlockStateId) -> bool {
    if block == &Block::WATER {
        return true;
    }
    if AmethystClusterLikeProperties::handles_block_id(block.id) {
        return AmethystClusterLikeProperties::from_state_id(state_id, block).waterlogged;
    }
    false
}

/// Returns the amethyst bud/cluster stage `relative_state` would grow into when a budding
/// amethyst block extends toward it from `grow_direction`, or `None` if it can't grow there.
/// Mirrors the if/else-if chain in `BuddingAmethystBlock.randomTick`.
fn next_growth_stage(
    relative_block: &'static Block,
    relative_state_id: BlockStateId,
    grow_direction: BlockDirection,
) -> Option<&'static Block> {
    let facing_matches = |props_block: &Block| -> bool {
        AmethystClusterLikeProperties::from_state_id(relative_state_id, props_block).facing
            == grow_direction.to_facing()
    };
    if can_cluster_grow_at_state(relative_block, relative_state_id) {
        Some(&Block::SMALL_AMETHYST_BUD)
    } else if relative_block == &Block::SMALL_AMETHYST_BUD && facing_matches(relative_block) {
        Some(&Block::MEDIUM_AMETHYST_BUD)
    } else if relative_block == &Block::MEDIUM_AMETHYST_BUD && facing_matches(relative_block) {
        Some(&Block::LARGE_AMETHYST_BUD)
    } else if relative_block == &Block::LARGE_AMETHYST_BUD && facing_matches(relative_block) {
        Some(&Block::AMETHYST_CLUSTER)
    } else {
        None
    }
}

impl BlockBehaviour for BuddingAmethystBlock {
    fn random_tick(&self, args: RandomTickArgs<'_>) {
        // GROWTH_CHANCE = 5 -> `random.nextInt(5) == 0`
        if rand::rng().random_range(0..5) != 0 {
            return;
        }
        let directions = BlockDirection::all();
        let grow_direction = directions[rand::rng().random_range(0..directions.len())];
        let grow_pos = args.position.offset(grow_direction.to_offset());
        let (relative_block, relative_state_id) = args.world.get_block_and_state_id(&grow_pos);

        if let Some(next_stage) =
            next_growth_stage(relative_block, relative_state_id, grow_direction)
        {
            let mut props = AmethystClusterLikeProperties::default(next_stage);
            props.facing = grow_direction.to_facing();
            props.waterlogged = relative_state_is_water(relative_block, relative_state_id);
            args.world.set_block_state(
                &grow_pos,
                props.to_state_id(next_stage),
                BlockFlags::NOTIFY_ALL,
            );
        }
    }

    fn on_projectile_hit(&self, args: OnProjectileHitArgs<'_>) {
        play_chime(&args);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::BlockState;
    use pumpkin_data::fluid::Fluid;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::world::BlockAccessor;
    use std::collections::HashMap;

    /// Minimal `BlockAccessor` mock for the survival checks. Unlisted positions are air.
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

    fn bud_facing(direction: BlockDirection) -> BlockStateId {
        let mut props = AmethystClusterLikeProperties::default(&Block::SMALL_AMETHYST_BUD);
        props.facing = direction.to_facing();
        props.to_state_id(&Block::SMALL_AMETHYST_BUD)
    }

    #[test]
    fn placed_bud_faces_the_clicked_face() {
        // Clicking the top of a block: the support is below the new bud, so OnPlaceArgs carries
        // Down and vanilla's getClickedFace() is Up.
        assert_eq!(
            clicked_face_facing(BlockDirection::Down),
            BlockDirection::Up.to_facing()
        );
        assert_eq!(
            clicked_face_facing(BlockDirection::North),
            BlockDirection::South.to_facing()
        );
    }

    #[test]
    fn bud_support_is_opposite_its_facing() {
        // AmethystClusterBlock.canSurvive checks pos.relative(FACING.getOpposite()); the
        // WallMountedBlock survival check looks toward get_direction().opposite().
        let state = bud_facing(BlockDirection::Up);
        let direction = AmethystBlock.get_direction(state, &Block::SMALL_AMETHYST_BUD);
        assert_eq!(direction, BlockDirection::Up);
        assert_eq!(direction.opposite(), BlockDirection::Down);
    }

    #[test]
    fn bud_survives_only_while_its_support_is_solid() {
        let pos = BlockPos::new(0, 64, 0);
        let state = bud_facing(BlockDirection::Up);
        let support_dir = AmethystBlock
            .get_direction(state, &Block::SMALL_AMETHYST_BUD)
            .opposite();

        let mut accessor = MockAccessor::default();
        accessor
            .blocks
            .insert(pos.offset(BlockDirection::Down.to_offset()), &Block::STONE);
        assert!(WallMountedBlock::can_place_at(
            &AmethystBlock,
            &accessor,
            &pos,
            support_dir
        ));

        // A solid block above (in front of the bud) is not its support.
        let mut only_above = MockAccessor::default();
        only_above
            .blocks
            .insert(pos.offset(BlockDirection::Up.to_offset()), &Block::STONE);
        assert!(!WallMountedBlock::can_place_at(
            &AmethystBlock,
            &only_above,
            &pos,
            support_dir
        ));
    }

    #[test]
    fn grown_bud_is_supported_by_its_budding_block() {
        // BuddingAmethystBlock grows a bud at `budding + grow_direction` with facing
        // grow_direction, so the bud's support direction points back at the budding block.
        for grow_direction in BlockDirection::all() {
            let state = bud_facing(grow_direction);
            let support_dir = AmethystBlock
                .get_direction(state, &Block::SMALL_AMETHYST_BUD)
                .opposite();
            assert_eq!(support_dir, grow_direction.opposite());
        }
    }

    #[test]
    fn air_can_grow_small_bud() {
        assert!(can_cluster_grow_at_state(
            &Block::AIR,
            Block::AIR.default_state.id
        ));
    }

    #[test]
    fn cave_air_and_full_water_can_grow_small_bud() {
        assert!(can_cluster_grow_at_state(
            &Block::CAVE_AIR,
            Block::CAVE_AIR.default_state.id
        ));
        assert!(can_cluster_grow_at_state(
            &Block::WATER,
            Block::WATER.default_state.id
        ));
        let falling = WaterLikeProperties { level: 8 }.to_state_id(&Block::WATER);
        assert!(can_cluster_grow_at_state(&Block::WATER, falling));
        let flowing = WaterLikeProperties { level: 3 }.to_state_id(&Block::WATER);
        assert!(!can_cluster_grow_at_state(&Block::WATER, flowing));
    }

    #[test]
    fn non_full_water_and_solid_blocks_cannot_grow() {
        assert!(!can_cluster_grow_at_state(
            &Block::STONE,
            Block::STONE.default_state.id
        ));
    }

    #[test]
    fn next_stage_chain_follows_facing() {
        // A small bud facing Up, approached from Up (grow_direction = Up), advances to medium.
        let mut props = AmethystClusterLikeProperties::default(&Block::SMALL_AMETHYST_BUD);
        props.facing = BlockDirection::Up.to_facing();
        let state_id = props.to_state_id(&Block::SMALL_AMETHYST_BUD);

        assert_eq!(
            next_growth_stage(&Block::SMALL_AMETHYST_BUD, state_id, BlockDirection::Up),
            Some(&Block::MEDIUM_AMETHYST_BUD)
        );
        // Wrong facing direction blocks growth.
        assert_eq!(
            next_growth_stage(&Block::SMALL_AMETHYST_BUD, state_id, BlockDirection::Down),
            None
        );
    }
}

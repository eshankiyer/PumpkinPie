use std::sync::Arc;

use pumpkin_data::block_properties::{CaveVinesLikeProperties, CaveVinesPlantLikeProperties};
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::{Block, BlockDirection, BlockId, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::{BlockAccessor, BlockFlags};
use rand::RngExt;

use crate::block::{
    BlockBehaviour, BlockMetadata, BonemealArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs,
    NormalUseArgs, OnScheduledTickArgs, RandomTickArgs, registry::BlockActionResult,
};
use crate::world::World;

/// `CaveVinesBlock`'s `growPerTickProbability`, passed to the `GrowingPlantHeadBlock`
/// constructor: `super(properties, Direction.DOWN, SHAPE, false, 0.1)`.
const GROW_PER_TICK_PROBABILITY: f64 = 0.1;

/// `CaveVinesBlock.CHANCE_OF_BERRIES_ON_GROWTH`, rolled in `getGrowIntoState` for the
/// newly grown segment: `random.nextFloat() < 0.11F`.
const CHANCE_OF_BERRIES_ON_GROWTH: f32 = 0.11;

/// Vanilla's `GrowingPlantHeadBlock.MAX_AGE`.
const MAX_AGE: u8 = 25;

/// Growth/spread `random_tick` for cave vines (glow berries).
///
/// Only `CAVE_VINES` (the head block) grows on a random tick. `CAVE_VINES_PLANT` (the
/// body block, `CaveVinesPlantBlock`) never gets `.randomTicks()` in vanilla's
/// `Blocks.java` registration and `GrowingPlantBodyBlock` never overrides `randomTick`,
/// so the body segment is inert here — matching vanilla.
pub struct CaveVinesBlock;

impl BlockMetadata for CaveVinesBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::CAVE_VINES, BlockId::CAVE_VINES_PLANT].into()
    }
}

impl CaveVinesBlock {
    /// `GrowingPlantBlock.canSurvive` (`GrowingPlantBlock.java:47-55`) with cave vines'
    /// `growthDirection = DOWN`: the block above must be a cave-vine head/body or have a
    /// sturdy bottom face (`canAttachTo` is the default `true`).
    #[must_use]
    pub fn can_survive(world: &dyn BlockAccessor, pos: &BlockPos) -> bool {
        let support_pos = pos.up();
        let (support_block, support_state) = world.get_block_and_state(&support_pos);
        is_cave_vines(support_block) || support_state.is_side_solid(BlockDirection::Down)
    }
}

const fn is_cave_vines(block: &Block) -> bool {
    block.id == Block::CAVE_VINES.id || block.id == Block::CAVE_VINES_PLANT.id
}

impl BlockBehaviour for CaveVinesBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        Self::can_survive(args.block_accessor, args.position)
    }

    /// `GrowingPlantHeadBlock.updateShape` (head) and `GrowingPlantBodyBlock.updateShape`
    /// (body): losing support schedules a 1-tick destroy; a head that gains a vine below it
    /// becomes a body (`CaveVinesBlock.updateBodyAfterConvertedFromHead` keeps BERRIES), and a
    /// body that loses its vine below becomes a head with a random age
    /// (`GrowingPlantHeadBlock.getStateForPlacement(RandomSource)`,
    /// `CaveVinesPlantBlock.updateHeadAfterConvertedFromBody` keeps BERRIES).
    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.direction == BlockDirection::Up && !Self::can_survive(args.world, args.position) {
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
        }
        if args.direction != BlockDirection::Down {
            return args.state_id;
        }
        let neighbor_is_vine = is_cave_vines(Block::from_state_id(args.neighbor_state_id));
        if args.block == &Block::CAVE_VINES && neighbor_is_vine {
            let berries = CaveVinesLikeProperties::from_state_id(args.state_id).berries;
            return CaveVinesPlantLikeProperties { berries }.to_state_id(&Block::CAVE_VINES_PLANT);
        }
        if args.block == &Block::CAVE_VINES_PLANT && !neighbor_is_vine {
            let berries = CaveVinesPlantLikeProperties::from_state_id(args.state_id).berries;
            return CaveVinesLikeProperties {
                age: rand::rng().random_range(0..MAX_AGE),
                berries,
            }
            .to_state_id(&Block::CAVE_VINES);
        }
        args.state_id
    }

    /// `GrowingPlantBlock.tick` (`GrowingPlantBlock.java:58-62`): an unsupported vine is
    /// destroyed with drops.
    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !Self::can_survive(args.world.as_ref(), args.position) {
            args.world
                .break_block(args.position, None, BlockFlags::NOTIFY_ALL);
        }
    }

    /// `CaveVinesBlock.isValidBonemealTarget` uses the inherited head-growth target check
    /// (`GrowingPlantHeadBlock.java:113-117`), while the body only checks BERRIES
    /// (`CaveVinesPlantBlock.java:59-62`).
    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        if args.block == &Block::CAVE_VINES {
            let grow_pos = args.position.down();
            return args.world.is_in_height_limit(grow_pos.0.y)
                && args.world.get_block_state(&grow_pos).is_air();
        }

        has_berries(args.block, args.state_id).is_some_and(|berries| !berries)
    }

    /// Both vanilla cave-vine classes return true from `isBonemealSuccess`
    /// (`CaveVinesBlock.java:81-84`, `CaveVinesPlantBlock.java:64-67`).
    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        true
    }

    /// `GrowingPlantHeadBlock.performBonemeal` grows one segment for the cave-vine head
    /// (`GrowingPlantHeadBlock.java:124-135`, `CaveVinesBlock.java:33-36`); the body override
    /// sets BERRIES directly (`CaveVinesPlantBlock.java:69-72`).
    fn perform_bonemeal(&self, args: BonemealArgs<'_>) {
        if args.block == &Block::CAVE_VINES {
            let grow_pos = args.position.down();
            if !args.world.is_in_height_limit(grow_pos.0.y)
                || !args.world.get_block_state(&grow_pos).is_air()
            {
                return;
            }

            let props = CaveVinesLikeProperties::from_state_id(args.state_id);
            let new_head = CaveVinesLikeProperties {
                age: bonemeal_age(props.age),
                berries: props.berries,
            };
            args.world.set_block_state(
                &grow_pos,
                new_head.to_state_id(&Block::CAVE_VINES),
                BlockFlags::NOTIFY_ALL,
            );

            // `GrowingPlantHeadBlock.updateShape` converts the old head to its body
            // (`GrowingPlantHeadBlock.java:86-95`); apply that conversion explicitly because
            // the cave-vine growth path owns both writes in Pumpkin.
            let new_body = CaveVinesPlantLikeProperties {
                berries: props.berries,
            };
            args.world.set_block_state(
                args.position,
                new_body.to_state_id(&Block::CAVE_VINES_PLANT),
                BlockFlags::NOTIFY_ALL,
            );
            return;
        }

        let Some(false) = has_berries(args.block, args.state_id) else {
            return;
        };
        let state_id = set_berries(args.block, args.state_id, true);
        args.world
            .set_block_state(args.position, state_id, BlockFlags::NOTIFY_LISTENERS);
    }

    /// `CaveVines.useWithoutItem` delegates to `CaveVines.use`
    /// (`CaveVinesBlock.java:63-68`, `CaveVinesPlantBlock.java:47-52`).
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        let state_id = args.world.get_block_state_id(args.position);
        let Some(true) = has_berries(args.block, state_id) else {
            return BlockActionResult::Pass;
        };

        // `CaveVines.use` (`CaveVines.java:23-45`) drops the harvest loot, plays the
        // pick-berries sound, clears BERRIES, and emits BLOCK_CHANGE with the new state.
        args.world.drop_stack(
            args.position,
            ItemStack::new(1, &pumpkin_data::item::Item::GLOW_BERRIES),
        );
        let pitch = rand::rng().random_range(0.8f32..1.2f32);
        args.world.play_sound_fine(
            Sound::BlockCaveVinesPickBerries,
            SoundCategory::Blocks,
            &args.position.to_centered_f64(),
            1.0,
            pitch,
        );

        let new_state_id = set_berries(args.block, state_id, false);
        args.world
            .set_block_state(args.position, new_state_id, BlockFlags::NOTIFY_LISTENERS);
        crate::world::game_event::emit_game_event(
            args.world,
            &GameEvent::BlockChange,
            args.position.to_centered_f64(),
            &crate::world::game_event::GameEventContext::of_entity_with_block_state(
                args.player.clone(),
                new_state_id,
            ),
        );

        BlockActionResult::Success
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        if args.block != &Block::CAVE_VINES {
            return;
        }
        grow(args.world, args.position);
    }
}

fn has_berries(block: &Block, state_id: BlockStateId) -> Option<bool> {
    if block == &Block::CAVE_VINES {
        Some(CaveVinesLikeProperties::from_state_id(state_id).berries)
    } else if block == &Block::CAVE_VINES_PLANT {
        Some(CaveVinesPlantLikeProperties::from_state_id(state_id).berries)
    } else {
        None
    }
}

fn set_berries(block: &Block, state_id: BlockStateId, berries: bool) -> BlockStateId {
    if block == &Block::CAVE_VINES {
        let mut props = CaveVinesLikeProperties::from_state_id(state_id);
        props.berries = berries;
        props.to_state_id(block)
    } else if block == &Block::CAVE_VINES_PLANT {
        CaveVinesPlantLikeProperties { berries }.to_state_id(block)
    } else {
        state_id
    }
}

/// Mirrors `GrowingPlantHeadBlock.randomTick` + `CaveVinesBlock.getGrowIntoState`.
///
/// Vanilla:
/// ```java
/// if (state.getValue(AGE) < 25 && random.nextDouble() < this.growPerTickProbability) {
///    BlockPos growthPos = pos.relative(this.growthDirection); // DOWN
///    if (this.canGrowInto(level.getBlockState(growthPos))) {  // isAir()
///       level.setBlockAndUpdate(growthPos, this.getGrowIntoState(state, level.getRandom()));
///    }
/// }
/// ```
/// `setBlockAndUpdate` at `growthPos` cascades a neighbor update back onto the old head
/// at `pos`, which `GrowingPlantHeadBlock.updateShape` turns into the body block via
/// `updateBodyAfterConvertedFromHead`, which `CaveVinesBlock` overrides to carry the old
/// head's berries onto the new body state. Both writes are applied explicitly below
/// since pumpkin has no registered neighbor-update chain for cave vines to rely on.
fn grow(world: &Arc<World>, pos: &BlockPos) {
    let (block, state_id) = world.get_block_and_state_id(pos);
    if block != &Block::CAVE_VINES {
        return;
    }
    let props = CaveVinesLikeProperties::from_state_id(state_id);
    if !should_attempt_growth(props.age, rand::rng().random::<f64>()) {
        return;
    }

    let grow_pos = pos.down();
    if !world.get_block_state(&grow_pos).is_air() {
        return;
    }

    let new_age = next_age(props.age);
    let new_berries = rand::rng().random::<f32>() < CHANCE_OF_BERRIES_ON_GROWTH;
    let new_head_props = CaveVinesLikeProperties {
        age: new_age,
        berries: new_berries,
    };
    world.set_block_state(
        &grow_pos,
        new_head_props.to_state_id(&Block::CAVE_VINES),
        BlockFlags::NOTIFY_NEIGHBORS,
    );

    // Old head converts into the body block, carrying over its own (pre-growth) berries.
    let new_body_props = CaveVinesPlantLikeProperties {
        berries: props.berries,
    };
    world.set_block_state(
        pos,
        new_body_props.to_state_id(&Block::CAVE_VINES_PLANT),
        BlockFlags::NOTIFY_NEIGHBORS,
    );
}

/// Pure growth gate mirroring `state.getValue(AGE) < 25 && random.nextDouble() < growPerTickProbability`.
const fn should_attempt_growth(age: u8, roll: f64) -> bool {
    age < MAX_AGE && roll < GROW_PER_TICK_PROBABILITY
}

/// Mirrors `BlockState#cycle(AGE)` used by `getGrowIntoState`. Only ever called when
/// `age < MAX_AGE` (see `should_attempt_growth`), so the wrap-to-0 branch is unreachable
/// in practice; it is kept to faithfully mirror `cycle`'s general wraparound semantics.
const fn next_age(age: u8) -> u8 {
    if age >= MAX_AGE { 0 } else { age + 1 }
}

/// `GrowingPlantHeadBlock.performBonemeal` clamps its next age at `MAX_AGE`
/// (`GrowingPlantHeadBlock.java:126-134`), unlike random-tick state cycling.
const fn bonemeal_age(age: u8) -> u8 {
    let next = age.saturating_add(1);
    if next > MAX_AGE { MAX_AGE } else { next }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_growing_at_max_age() {
        assert!(!should_attempt_growth(MAX_AGE, 0.0));
    }

    #[test]
    fn growth_gate_respects_probability() {
        assert!(should_attempt_growth(0, 0.0));
        assert!(should_attempt_growth(
            0,
            GROW_PER_TICK_PROBABILITY - f64::EPSILON
        ));
        assert!(!should_attempt_growth(0, GROW_PER_TICK_PROBABILITY));
        assert!(!should_attempt_growth(0, 1.0));
    }

    #[test]
    fn next_age_increments_then_wraps() {
        assert_eq!(next_age(0), 1);
        assert_eq!(next_age(24), 25);
        assert_eq!(next_age(25), 0);
    }

    #[test]
    fn bonemeal_age_clamps_at_max_age() {
        assert_eq!(bonemeal_age(0), 1);
        assert_eq!(bonemeal_age(24), 25);
        assert_eq!(bonemeal_age(25), 25);
    }
}

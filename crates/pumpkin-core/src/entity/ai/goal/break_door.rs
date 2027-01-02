use pumpkin_data::BlockStateId;
use pumpkin_data::world::WorldEvent;
use pumpkin_util::Difficulty;
use pumpkin_world::world::BlockFlags;
use rand::RngExt;

use super::door_interact::DoorInteractGoal;
use super::{Controls, Goal};
use crate::entity::mob::Mob;
use crate::world::BlockBreakingProgress;

/// Vanilla `BreakDoorGoal.DEFAULT_DOOR_BREAK_TIME`.
const DEFAULT_DOOR_BREAK_TIME: i32 = 240;

/// Vanilla `BreakDoorGoal`'s `Predicate<Difficulty> validDifficulties`.
pub type DifficultyPredicate = fn(Difficulty) -> bool;

/// Vanilla: `BreakDoorGoal` (also via `Vindicator.VindicatorBreakDoorGoal`).
///
/// Ports `net.minecraft.world.entity.ai.goal.BreakDoorGoal`: extends `DoorInteractGoal`'s door
/// discovery, but breaks the door open over time (removing the block) rather than opening it,
/// gated on the `MOB_GRIEFING` gamerule and a caller-supplied valid-difficulty predicate. Note
/// vanilla's `getDoorBreakTime` is `Math.max(240, doorBreakTime)`, so the `seconds` constructor
/// parameter (Vindicator passes `6`) is irrelevant in practice -- break time is always at least
/// 240 ticks (12 seconds).
///
/// The base `BreakDoorGoal.canUse`/`canContinueToUse` (`BreakDoorGoal.java:30-53`) has no raid
/// check at all -- that's added only by Vindicator's private `VindicatorBreakDoorGoal` inner
/// class, and only as an extra `canContinueToUse` clause (`Vindicator.java:188-192`:
/// `vindicator.hasActiveRaid() && super.canContinueToUse()`), not `canUse`. `raid_gated` opts a
/// caller into that same extra clause; other users (e.g. `Zombie`, whose `DOOR_BREAKING_PREDICATE`
/// is plain `d == Difficulty.HARD` with no raid involvement) leave it off.
pub struct BreakDoorGoal {
    pub door_interact_goal: DoorInteractGoal,
    valid_difficulties: DifficultyPredicate,
    only_during_raid: bool,
    pub break_time: i32,
    pub last_break_progress: i32,
    pub door_break_time: i32,
}

impl BreakDoorGoal {
    #[must_use]
    pub const fn new(valid_difficulties: DifficultyPredicate) -> Self {
        Self {
            door_interact_goal: DoorInteractGoal::new(),
            valid_difficulties,
            only_during_raid: false,
            break_time: 0,
            last_break_progress: -1,
            door_break_time: -1,
        }
    }

    /// Vanilla `BreakDoorGoal(mob, seconds, validDifficulties)`.
    #[must_use]
    pub const fn with_door_break_time(
        door_break_time: i32,
        valid_difficulties: DifficultyPredicate,
    ) -> Self {
        let mut goal = Self::new(valid_difficulties);
        goal.door_break_time = door_break_time;
        goal
    }

    /// Vanilla: `Vindicator.VindicatorBreakDoorGoal.canContinueToUse` -- gates continued use on
    /// `hasActiveRaid()`. See the struct doc for why this is a builder rather than baked in.
    #[must_use]
    pub const fn raid_gated(mut self, only_during_raid: bool) -> Self {
        self.only_during_raid = only_during_raid;
        self
    }

    /// Vanilla `BreakDoorGoal.getDoorBreakTime`: `Math.max(240, doorBreakTime)`.
    #[must_use]
    pub const fn get_door_break_time(&self) -> i32 {
        if self.door_break_time > DEFAULT_DOOR_BREAK_TIME {
            self.door_break_time
        } else {
            DEFAULT_DOOR_BREAK_TIME
        }
    }

    #[must_use]
    pub fn is_valid_difficulty(&self, difficulty: Difficulty) -> bool {
        (self.valid_difficulties)(difficulty)
    }
}

impl Default for BreakDoorGoal {
    fn default() -> Self {
        Self::new(hard_only)
    }
}

impl Goal for BreakDoorGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if !self.door_interact_goal.can_use(mob) {
            return false;
        }
        let world = mob.get_entity().world.load();
        let level_info = world.level_info.load();
        if !level_info.game_rules.mob_griefing {
            return false;
        }
        self.is_valid_difficulty(level_info.difficulty) && !self.door_interact_goal.is_open(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        if self.only_during_raid && !mob.get_mob_entity().living_entity.has_active_raid() {
            return false;
        }
        let world = mob.get_entity().world.load();
        let difficulty = world.level_info.load().difficulty;
        // `doorPos.closerToCenterThan(mob.position(), 2.0)`.
        let dist_sq = self
            .door_interact_goal
            .door_pos
            .to_centered_f64()
            .squared_distance_to_vec(&mob.get_entity().pos.load());

        self.break_time <= self.get_door_break_time()
            && !self.door_interact_goal.is_open(mob)
            && dist_sq < 4.0
            && self.is_valid_difficulty(difficulty)
    }

    fn start(&mut self, mob: &dyn Mob) {
        // Vanilla `start` runs `DoorInteractGoal.start` and resets only `breakTime`.
        self.door_interact_goal.start_interaction(mob);
        self.break_time = 0;
    }

    fn stop(&mut self, mob: &dyn Mob) {
        // Vanilla: `level.destroyBlockProgress(mob.getId(), doorPos, -1)`.
        let entity = mob.get_entity();
        let world = entity.world.load();
        world.set_block_breaking(
            entity,
            self.door_interact_goal.door_pos,
            BlockBreakingProgress::Stop,
        );
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.door_interact_goal.tick_interaction(mob);
        let entity = mob.get_entity();
        let world = entity.world.load_full();
        let door_pos = self.door_interact_goal.door_pos;

        if mob.get_random().random_range(0..20) == 0 {
            world.sync_world_event(WorldEvent::SoundZombieWoodenDoor, door_pos, 0);
            mob.get_mob_entity().living_entity.swing_hand();
        }

        self.break_time += 1;
        let progress = (self.break_time as f32 / self.get_door_break_time() as f32 * 10.0) as i32;
        if progress != self.last_break_progress {
            world.set_block_breaking(
                entity,
                door_pos,
                BlockBreakingProgress::Update {
                    stage: progress,
                    speed: None,
                },
            );
            self.last_break_progress = progress;
        }

        if self.break_time == self.get_door_break_time()
            && self.is_valid_difficulty(world.level_info.load().difficulty)
        {
            let mut event =
                crate::plugin::api::events::entity::entity_break_door::EntityBreakDoorEvent::new(
                    entity.entity_id,
                    door_pos,
                );
            if let Some(server) = world.server.upgrade() {
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return;
                }
            }
            // Vanilla `level.removeBlock(doorPos, false)`.
            world.set_block_state(&door_pos, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
            world.sync_world_event(WorldEvent::SoundZombieDoorCrash, door_pos, 0);
            // Vanilla reads `getBlockState(doorPos)` after the removal for event 2001.
            let (_, block_state_id) = world.get_block_and_state_id(&door_pos);
            world.sync_world_event(
                WorldEvent::ParticlesDestroyBlock,
                door_pos,
                i32::from(block_state_id.as_u16()),
            );
        }
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn controls(&self) -> Controls {
        // `BreakDoorGoal`/`DoorInteractGoal` never call `setFlags`.
        Controls::empty()
    }
}

/// Vanilla: `Vindicator.DOOR_BREAKING_PREDICATE` (`d -> d == Difficulty.NORMAL || d ==
/// Difficulty.HARD`).
#[must_use]
pub const fn normal_or_hard(difficulty: Difficulty) -> bool {
    matches!(difficulty, Difficulty::Normal | Difficulty::Hard)
}

/// Vanilla: `Zombie.DOOR_BREAKING_PREDICATE` (`d -> d == Difficulty.HARD`).
#[must_use]
pub const fn hard_only(difficulty: Difficulty) -> bool {
    matches!(difficulty, Difficulty::Hard)
}

#[cfg(test)]
mod tests {
    use super::{BreakDoorGoal, hard_only, normal_or_hard};
    use pumpkin_util::Difficulty;

    #[test]
    fn door_break_predicate_excludes_easy_and_peaceful() {
        assert!(!normal_or_hard(Difficulty::Peaceful));
        assert!(!normal_or_hard(Difficulty::Easy));
        assert!(normal_or_hard(Difficulty::Normal));
        assert!(normal_or_hard(Difficulty::Hard));
    }

    #[test]
    fn zombie_door_break_predicate_is_hard_only() {
        assert!(!hard_only(Difficulty::Peaceful));
        assert!(!hard_only(Difficulty::Easy));
        assert!(!hard_only(Difficulty::Normal));
        assert!(hard_only(Difficulty::Hard));
    }

    #[test]
    fn door_break_time_default_and_custom() {
        let default_goal = BreakDoorGoal::default();
        assert_eq!(default_goal.get_door_break_time(), 240);

        let custom_goal = BreakDoorGoal::with_door_break_time(300, hard_only);
        assert_eq!(custom_goal.get_door_break_time(), 300);

        let low_goal = BreakDoorGoal::with_door_break_time(100, hard_only);
        assert_eq!(low_goal.get_door_break_time(), 240);
    }

    #[test]
    fn valid_difficulty() {
        let hard_only_goal = BreakDoorGoal::new(|d| d == Difficulty::Hard);
        assert!(hard_only_goal.is_valid_difficulty(Difficulty::Hard));
        assert!(!hard_only_goal.is_valid_difficulty(Difficulty::Normal));
        assert!(!hard_only_goal.is_valid_difficulty(Difficulty::Easy));
        assert!(!hard_only_goal.is_valid_difficulty(Difficulty::Peaceful));
    }

    #[test]
    fn break_progress_calculation() {
        let break_time = 120;
        let total_time = 240;
        let progress = (break_time as f32 / total_time as f32 * 10.0) as i32;
        assert_eq!(progress, 5);

        let end_progress = (240.0f32 / 240.0f32 * 10.0) as i32;
        assert_eq!(end_progress, 10);
    }
}

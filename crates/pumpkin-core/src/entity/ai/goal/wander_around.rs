use super::{Controls, Goal, to_goal_ticks};
use crate::block::pathfindable::{PathComputationType, is_pathfindable};
use crate::entity::ai::util::{default_random_pos, land_random_pos};
use crate::entity::{ai::pathfinder::NavigatorGoal, mob::Mob};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;
use std::sync::atomic::Ordering;

pub struct WanderAroundGoal {
    goal_control: Controls,
    speed: f64,
    target: Option<Vector3<f64>>,
    chance: i32,
    force_trigger: bool,
    /// Vanilla: `WaterAvoidingRandomStrollGoal` overrides `getPosition()` to reject candidate
    /// positions inside a liquid.
    avoid_water: bool,
    /// Vanilla: `RandomSwimmingGoal.getPosition()` keeps only positions that are pathfindable
    /// for WATER through `BehaviorUtils.getRandomSwimmablePos`.
    swim_only: bool,
    probability: f32,
}

impl WanderAroundGoal {
    /// Vanilla: `RandomStrollGoal.DEFAULT_INTERVAL` (`RandomStrollGoal.java`).
    const DEFAULT_INTERVAL: i32 = 120;

    #[must_use]
    pub const fn new(speed: f64) -> Self {
        Self::new_with_interval(speed, Self::DEFAULT_INTERVAL)
    }

    /// Vanilla: `RandomStrollGoal(mob, speedModifier, interval)` / `RandomSwimmingGoal`, whose
    /// callers pass a mob-specific interval instead of the 120-tick default.
    #[must_use]
    pub const fn new_with_interval(speed: f64, interval: i32) -> Self {
        Self {
            goal_control: Controls::MOVE,
            speed,
            target: None,
            chance: to_goal_ticks(interval),
            force_trigger: false,
            avoid_water: false,
            swim_only: false,
            probability: 0.0,
        }
    }

    /// Vanilla: `WaterAvoidingRandomStrollGoal`.
    #[must_use]
    pub const fn new_water_avoiding(speed: f64) -> Self {
        Self {
            goal_control: Controls::MOVE,
            speed,
            target: None,
            chance: to_goal_ticks(Self::DEFAULT_INTERVAL),
            force_trigger: false,
            avoid_water: true,
            swim_only: false,
            probability: 0.001,
        }
    }

    /// Vanilla `WaterAvoidingRandomStrollGoal(mob, speed, probability)`.
    #[must_use]
    pub const fn new_water_avoiding_with_probability(speed: f64, probability: f32) -> Self {
        Self {
            goal_control: Controls::MOVE,
            speed,
            target: None,
            chance: to_goal_ticks(Self::DEFAULT_INTERVAL),
            force_trigger: false,
            avoid_water: true,
            swim_only: false,
            probability,
        }
    }

    /// `RandomSwimmingGoal(PathfinderMob, speedModifier, interval)`
    /// (`RandomSwimmingGoal.java:8-11`) uses the ordinary random-stroll lifecycle but replaces
    /// its target search with `BehaviorUtils.getRandomSwimmablePos` (`BehaviorUtils.java:159-168`).
    #[must_use]
    pub const fn new_swimming_with_interval(speed: f64, interval: i32) -> Self {
        Self {
            goal_control: Controls::MOVE,
            speed,
            target: None,
            chance: to_goal_ticks(interval),
            force_trigger: false,
            avoid_water: false,
            swim_only: true,
            probability: 0.0,
        }
    }

    /// Vanilla: `RandomStrollGoal#setInterval`, e.g. `ElderGuardian`'s constructor
    /// overriding its inherited `randomStrollGoal` interval from 80 to 400.
    #[must_use]
    pub const fn with_interval(mut self, interval: i32) -> Self {
        self.chance = to_goal_ticks(interval);
        self
    }

    /// Whether this is vanilla's `WaterAvoidingRandomStrollGoal` rather than the plain
    /// `RandomStrollGoal`.
    #[must_use]
    pub const fn avoids_water(&self) -> bool {
        self.avoid_water
    }

    /// Vanilla `RandomStrollGoal.trigger` bypasses the interval for the next attempt.
    pub const fn trigger(&mut self) {
        self.force_trigger = true;
    }

    /// `DefaultRandomPos.getPos(mob, 10, 7)` (`RandomStrollGoal.java`).
    fn default_position(mob: &dyn Mob) -> Option<Vector3<f64>> {
        default_random_pos::get_pos(mob, 10, 7)
    }

    /// `BehaviorUtils.getRandomSwimmablePos(mob, 10, 7)` (`BehaviorUtils.java:159-168`).
    fn swimmable_position(mob: &dyn Mob) -> Option<Vector3<f64>> {
        let world = mob.get_entity().world.load();
        let mut position = Self::default_position(mob);
        for _ in 0..10 {
            let candidate = position?;
            let state = world.get_block_state(&BlockPos::floored_v(candidate));
            if is_pathfindable(state, PathComputationType::Water) {
                break;
            }
            position = Self::default_position(mob);
        }
        position
    }

    /// `RandomStrollGoal.getPosition` and its `WaterAvoidingRandomStrollGoal` and
    /// `RandomSwimmingGoal` overrides.
    fn get_position(&self, mob: &dyn Mob) -> Option<Vector3<f64>> {
        if self.swim_only {
            return Self::swimmable_position(mob);
        }
        if !self.avoid_water {
            return Self::default_position(mob);
        }
        if mob.get_entity().was_touching_water.load(Ordering::Relaxed) {
            return land_random_pos::get_pos(mob, 15, 7).or_else(|| Self::default_position(mob));
        }
        if mob.get_random().random::<f32>() >= self.probability {
            land_random_pos::get_pos(mob, 10, 7)
        } else {
            Self::default_position(mob)
        }
    }
}

impl Goal for WanderAroundGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if mob.has_controlling_passenger() {
            return false;
        }

        if mob.get_mob_entity().is_schooling_follower() {
            return false;
        }

        if !self.force_trigger {
            if mob.get_mob_entity().no_action_time.load(Ordering::Relaxed) >= 100 {
                return false;
            }

            if mob.get_random().random_range(0..self.chance) != 0 {
                return false;
            }
        }

        self.target = self.get_position(mob);
        if self.target.is_some() {
            self.force_trigger = false;
            true
        } else {
            false
        }
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        !mob.is_navigator_idle() && !mob.has_controlling_passenger()
    }

    fn start(&mut self, mob: &dyn Mob) {
        if let Some(target) = self.target {
            let pos = mob.get_mob_entity().living_entity.entity.pos.load();
            mob.get_mob_entity()
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_progress(NavigatorGoal::new(pos, target, self.speed));
        }
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.target = None;
        mob.get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stop();
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_interval_overrides_default_chance() {
        let default_goal = WanderAroundGoal::new(1.0);
        let overridden = WanderAroundGoal::new(1.0).with_interval(400);
        assert_ne!(default_goal.chance, overridden.chance);
        // Vanilla `ElderGuardian`'s override: `randomStrollGoal.setInterval(400)`.
        assert_eq!(overridden.chance, 200);
    }

    #[test]
    fn default_interval_matches_vanilla() {
        let goal = WanderAroundGoal::new(1.0);
        assert_eq!(goal.chance, to_goal_ticks(120));
    }

    #[test]
    fn custom_interval_is_applied() {
        // Fish family: AbstractFish.FishSwimGoal uses interval 40.
        let goal = WanderAroundGoal::new_with_interval(1.0, 40);
        assert_eq!(goal.chance, to_goal_ticks(40));
        assert_ne!(goal.chance, to_goal_ticks(120));
    }

    #[test]
    fn water_avoiding_keeps_default_interval() {
        let goal = WanderAroundGoal::new_water_avoiding(0.4);
        assert_eq!(goal.chance, to_goal_ticks(120));
        assert!(goal.avoid_water);
        assert_eq!(goal.probability, 0.001);
    }

    #[test]
    fn water_avoiding_probability_is_configurable() {
        let goal = WanderAroundGoal::new_water_avoiding_with_probability(0.4, 0.00001);
        assert_eq!(goal.probability, 0.00001);
    }
}

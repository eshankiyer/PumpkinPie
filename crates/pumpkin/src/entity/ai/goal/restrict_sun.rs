//! Port of vanilla `RestrictSunGoal`
//! (`net/minecraft/world/entity/ai/goal/RestrictSunGoal.java:8-33`).
//!
//! While the mob stands in daylight without head armor, this goal flags its ground navigator's
//! avoid-sun mode (`GroundPathNavigation.setAvoidSun(true)`), which makes every navigation tick
//! truncate the active path before its first sky-exposed node so shade-followers (skeletons)
//! never path into daylight. The navigation half lives in
//! [`crate::entity::ai::pathfinder::Navigator::trim_avoiding_sun`].
//!
//! Registered at priority 2 for all skeleton variants (`AbstractSkeleton.java:76`); pumpkin has
//! no other `RestrictSunGoal` registrant.

use super::{Controls, Goal};
use crate::entity::ai::pathfinder::{NavigationKind, Navigator};
use crate::entity::mob::{Mob, sun_burn};

pub struct RestrictSunGoal;

impl RestrictSunGoal {
    #[must_use]
    pub fn new() -> Box<Self> {
        Box::new(Self)
    }

    /// `GoalUtils.hasGroundPathNavigation` (`GoalUtils.java`): the mob navigates on the ground.
    const fn has_ground_navigation(navigator: &Navigator) -> bool {
        matches!(navigator.navigation_kind(), NavigationKind::Ground)
    }

    /// Bright outside and unprotected: `Level.isBrightOutside()` and no item in the mob's
    /// sun-protection slot (HEAD for skeletons, as vanilla checks HEAD).
    fn is_exposed(mob: &dyn Mob) -> bool {
        mob.get_entity().world.load().is_bright_outside() && !sun_burn::is_protected(mob)
    }
}

impl Default for RestrictSunGoal {
    fn default() -> Self {
        Self
    }
}

impl Goal for RestrictSunGoal {
    /// Vanilla `canUse` (`RestrictSunGoal.java:16-18`):
    /// `level().isBrightOutside() && getItemBySlot(HEAD).isEmpty() && hasGroundPathNavigation(mob)`.
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if !Self::is_exposed(mob) {
            return false;
        }

        let navigator = mob
            .get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::has_ground_navigation(&navigator)
    }

    /// Vanilla `RestrictSunGoal` has no `canContinueToUse` override; `Goal` defaults it to
    /// `canUse()`.
    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.can_start(mob)
    }

    /// Vanilla `start` (`RestrictSunGoal.java:21-25`): `pathNavigation.setAvoidSun(true)`.
    fn start(&mut self, mob: &dyn Mob) {
        let mut navigator = mob
            .get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Self::has_ground_navigation(&navigator) {
            navigator.set_avoid_sun(true);
        }
    }

    /// Vanilla `stop` (`RestrictSunGoal.java:28-32`): clears the flag on the same guard.
    fn stop(&mut self, mob: &dyn Mob) {
        let mut navigator = mob
            .get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Self::has_ground_navigation(&navigator) {
            navigator.set_avoid_sun(false);
        }
    }

    /// Vanilla `RestrictSunGoal` registers no `Goal.Flag` set.
    fn controls(&self) -> Controls {
        Controls::empty()
    }
}

// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::{Controls, Goal};
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::ai::util::land_random_pos;
use crate::entity::mob::Mob;
use pumpkin_data::data_component_impl::KineticWeaponImpl;
use pumpkin_util::math::vector3::Vector3;

/// `SpearUseGoal.MIN_REPOSITION_DISTANCE` / `MAX_REPOSITION_DISTANCE`: distance band the mob
/// backs off to mid-charge, before re-closing for the stab.
const MIN_REPOSITION_DISTANCE: f64 = 6.0;
const MAX_REPOSITION_DISTANCE: f64 = 7.0;
/// `SpearUseGoal.MIN_COOLDOWN_DISTANCE` / `MAX_COOLDOWN_DISTANCE`: retreat band used once the
/// stab has landed, keeping the mob clear of normal melee range while it recovers.
const MIN_COOLDOWN_DISTANCE: f64 = 9.0;
const MAX_COOLDOWN_DISTANCE: f64 = 11.0;
/// `SpearUseGoal.MAX_FLEEING_TIME = reducedTickDelay(100)` (`Mth.positiveCeilDiv(100, 2)`).
const MAX_FLEEING_TIME: i32 = reduced_tick_delay(100);
/// `LandRandomPos.getPosAway` vertical search radius argument (`7`) passed by `SpearUseGoal`.
const REPOSITION_VERTICAL_RANGE: i32 = 7;

/// Vanilla derives the windup duration from the held item's `KineticWeapon` data component:
/// `SpearUseGoal.getKineticWeaponUseDuration` (`SpearUseGoal.java:53-58`) is
/// `reducedTickDelay(KineticWeapon.computeDamageUseDuration())`, and
/// `computeDamageUseDuration` (`KineticWeapon.java:97-99`) is
/// `delayTicks + damageConditions.maxDurationTicks`.
///
/// Pumpkin's `KineticWeaponImpl` is a marker with no stored per-material fields, so every
/// spear uses a single fixed duration instead: the `wooden_spear` baseline from
/// `Item.Properties.spear` (`Item.java:486-497`, called at `Items.java:1660` with
/// `delay = 0.75`, `damageTime = 15.0`). Those are seconds, so
/// `delayTicks = 0.75 * 20 = 15` and `maxDurationTicks = 15.0 * 20 = 300`
/// (`Item.java:503,509`), giving `computeDamageUseDuration = 315` and
/// `reducedTickDelay(315) = Mth.positiveCeilDiv(315, 2) = 158` (`Goal.java:53-55`).
///
/// Note `should_run_every_tick` does not exempt this: `getKineticWeaponUseDuration` calls
/// the static `reducedTickDelay` directly, not `adjustedTickDelay`.
const ENGAGE_TICKS: i32 =
    reduced_tick_delay(WOODEN_SPEAR_DELAY_TICKS + WOODEN_SPEAR_DAMAGE_TIME_TICKS);

/// `Item.Properties.spear` delay for `wooden_spear`: `0.75s * 20` (`Items.java:1660`,
/// `Item.java:503`).
const WOODEN_SPEAR_DELAY_TICKS: i32 = 15;
/// `Item.Properties.spear` `damageTime` for `wooden_spear`: `15.0s * 20` (`Items.java:1660`,
/// `Item.java:509`).
const WOODEN_SPEAR_DAMAGE_TIME_TICKS: i32 = 300;

/// `Goal.reducedTickDelay` (`Goal.java:53-55`): `Mth.positiveCeilDiv(ticks, 2)`.
const fn reduced_tick_delay(ticks: i32) -> i32 {
    (ticks + 1) / 2
}

struct SpearState {
    engage_time: i32,
    fleeing_time: i32,
    away_pos: Option<Vector3<f64>>,
    done: bool,
}

impl SpearState {
    const fn new() -> Self {
        Self {
            engage_time: -1,
            fleeing_time: -1,
            away_pos: None,
            done: false,
        }
    }

    const fn not_engaged_yet(&self) -> bool {
        self.engage_time < 0
    }

    const fn start_engagement(&mut self, ticks: i32) {
        self.engage_time = ticks;
    }

    const fn tick_and_check_engagement(&mut self) -> bool {
        if self.engage_time > 0 {
            self.engage_time -= 1;
            if self.engage_time == 0 {
                return true;
            }
        }
        false
    }

    const fn tick_and_check_fleeing(&mut self) -> bool {
        if self.fleeing_time > 0 {
            self.fleeing_time += 1;
            if self.fleeing_time > MAX_FLEEING_TIME {
                self.done = true;
                return true;
            }
        }
        false
    }
}

/// Port of vanilla's `SpearUseGoal`: approach to spear range, thrust, then reposition/retreat
/// so the mob isn't standing in normal melee range while its spear recovers.
pub struct SpearUseGoal {
    charging_speed: f64,
    repositioning_speed: f64,
    approach_distance_sq: f64,
    target_in_range_radius_sq: f64,
    state: Option<SpearState>,
}

impl SpearUseGoal {
    #[must_use]
    pub fn new(
        charging_speed: f64,
        repositioning_speed: f64,
        approach_distance: f64,
        target_in_range_radius: f64,
    ) -> Box<Self> {
        Box::new(Self {
            charging_speed,
            repositioning_speed,
            approach_distance_sq: approach_distance * approach_distance,
            target_in_range_radius_sq: target_in_range_radius * target_in_range_radius,
            state: None,
        })
    }

    fn able_to_attack(mob: &dyn Mob) -> bool {
        let target = mob
            .get_mob_entity()
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(target) = target.as_ref() else {
            return false;
        };
        if !target.get_entity().is_alive() {
            return false;
        }

        let living_entity = &mob.get_mob_entity().living_entity;
        let held_item = living_entity.held_item(&living_entity.entity);
        held_item
            .get_data_component::<KineticWeaponImpl>()
            .is_some()
    }

    fn move_to(mob: &dyn Mob, destination: Vector3<f64>, speed: f64) {
        let mob_pos = mob.get_entity().pos.load();
        mob.get_mob_entity()
            .navigator
            .lock()
            .unwrap()
            .set_progress(NavigatorGoal::new(mob_pos, destination, speed));
    }

    fn navigator_idle(mob: &dyn Mob) -> bool {
        mob.get_mob_entity().navigator.lock().unwrap().is_idle()
    }

    fn charge_speed_modifier(mob: &dyn Mob) -> f64 {
        // Vanilla `SpearUseGoal` reads the root vehicle's `Mob.chargeSpeedModifier`
        // (`SpearUseGoal.java:84-98`). Follow the existing vehicle links to preserve that
        // lookup for mounted spear users.
        let mut vehicle = mob
            .get_entity()
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        while let Some(current) = vehicle {
            let next = current
                .get_entity()
                .vehicle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if next.is_none() {
                return current.get_mob().map_or(1.0, |vehicle_mob| {
                    f64::from(vehicle_mob.charge_speed_modifier())
                });
            }
            vehicle = next;
        }
        1.0
    }
}

impl Goal for SpearUseGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        Self::able_to_attack(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        match &self.state {
            Some(state) if !state.done => Self::able_to_attack(mob),
            _ => false,
        }
    }

    fn start(&mut self, mob: &dyn Mob) {
        mob.get_mob_entity().set_attacking(true);
        self.state = Some(SpearState::new());
    }

    fn stop(&mut self, mob: &dyn Mob) {
        mob.get_mob_entity().navigator.lock().unwrap().stop();
        mob.get_mob_entity().set_attacking(false);
        self.state = None;
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(target) = mob
            .get_mob_entity()
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let Some(state) = self.state.as_mut() else {
            return;
        };

        let mob_pos = mob.get_entity().pos.load();
        let target_pos = target.get_entity().pos.load();
        let target_dist_sq = mob_pos.squared_distance_to_vec(&target_pos);
        let charge_speed_modifier = Self::charge_speed_modifier(mob);
        let mount_distance = if mob.get_entity().has_vehicle() {
            2.0
        } else {
            0.0
        };

        mob.get_mob_entity()
            .look_control
            .lock()
            .unwrap()
            .look_at_entity_with_range(&target, 30.0, 30.0);

        if state.not_engaged_yet() {
            if target_dist_sq > self.approach_distance_sq {
                Self::move_to(
                    mob,
                    target_pos,
                    charge_speed_modifier * self.repositioning_speed,
                );
                return;
            }
            state.start_engagement(ENGAGE_TICKS);
        }

        if state.tick_and_check_engagement() {
            if mob.get_mob_entity().is_in_attack_range(target.as_ref()) {
                mob.get_mob_entity().living_entity.swing_hand();
                mob.try_attack(target.as_ref());
            }

            let distance = target_dist_sq.sqrt();
            state.away_pos = land_random_pos::get_pos_away(
                mob,
                (MIN_COOLDOWN_DISTANCE + mount_distance - distance).max(0.0),
                (MAX_COOLDOWN_DISTANCE + mount_distance - distance).max(1.0),
                REPOSITION_VERTICAL_RANGE,
                target_pos,
            );
            state.fleeing_time = 1;
        }

        if !state.tick_and_check_fleeing() {
            if let Some(away_pos) = state.away_pos {
                Self::move_to(
                    mob,
                    away_pos,
                    charge_speed_modifier * self.repositioning_speed,
                );
                if Self::navigator_idle(mob) {
                    if state.fleeing_time > 0 {
                        state.done = true;
                        return;
                    }
                    state.away_pos = None;
                }
            } else {
                Self::move_to(mob, target_pos, charge_speed_modifier * self.charging_speed);
                if target_dist_sq < self.target_in_range_radius_sq || Self::navigator_idle(mob) {
                    let distance = target_dist_sq.sqrt();
                    state.away_pos = land_random_pos::get_pos_away(
                        mob,
                        MIN_REPOSITION_DISTANCE + mount_distance - distance,
                        MAX_REPOSITION_DISTANCE + mount_distance - distance,
                        REPOSITION_VERTICAL_RANGE,
                        target_pos,
                    );
                }
            }
        }
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ENGAGE_TICKS, MAX_FLEEING_TIME, SpearState, WOODEN_SPEAR_DAMAGE_TIME_TICKS,
        WOODEN_SPEAR_DELAY_TICKS, reduced_tick_delay,
    };

    #[test]
    fn engage_ticks_is_the_wooden_spear_kinetic_weapon_use_duration() {
        // `KineticWeapon.computeDamageUseDuration` (`KineticWeapon.java:97-99`).
        let damage_use_duration = WOODEN_SPEAR_DELAY_TICKS + WOODEN_SPEAR_DAMAGE_TIME_TICKS;
        assert_eq!(damage_use_duration, 315);
        // `SpearUseGoal.getKineticWeaponUseDuration` (`SpearUseGoal.java:53-58`).
        assert_eq!(reduced_tick_delay(damage_use_duration), 158);
        // The pre-fix value was 54, from swapping `damageTime` (15.0s) with
        // `damageThreshold` (4.6, dimensionless) in the `spear()` signature.
        assert_eq!(ENGAGE_TICKS, 158);
    }

    #[test]
    fn reduced_tick_delay_rounds_up_like_positive_ceil_div() {
        assert_eq!(reduced_tick_delay(100), 50);
        assert_eq!(reduced_tick_delay(101), 51);
        assert_eq!(reduced_tick_delay(0), 0);
        assert_eq!(reduced_tick_delay(1), 1);
    }

    #[test]
    fn starts_unengaged_and_not_fleeing() {
        let state = SpearState::new();
        assert!(state.not_engaged_yet());
        assert!(!state.done);
    }

    #[test]
    fn engagement_fires_exactly_once_when_the_countdown_reaches_zero() {
        let mut state = SpearState::new();
        state.start_engagement(3);
        assert!(!state.not_engaged_yet());
        assert!(!state.tick_and_check_engagement());
        assert!(!state.tick_and_check_engagement());
        assert!(state.tick_and_check_engagement());
        // Countdown is spent; further ticks must not fire again.
        assert!(!state.tick_and_check_engagement());
    }

    #[test]
    fn engagement_of_zero_ticks_never_fires() {
        // Vanilla: `tickAndCheckEngagement` only returns true when it decrements *down to*
        // zero; starting already at zero never enters the `engageTime > 0` branch.
        let mut state = SpearState::new();
        state.start_engagement(0);
        assert!(!state.tick_and_check_engagement());
    }

    #[test]
    fn fleeing_is_inert_until_started() {
        let mut state = SpearState::new();
        assert!(!state.tick_and_check_fleeing());
        assert!(!state.done);
    }

    #[test]
    fn fleeing_times_out_after_max_fleeing_time() {
        let mut state = SpearState::new();
        state.fleeing_time = 1;
        for _ in 0..MAX_FLEEING_TIME - 1 {
            assert!(!state.tick_and_check_fleeing());
        }
        assert!(state.tick_and_check_fleeing());
        assert!(state.done);
    }
}

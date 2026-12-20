// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::sync::{Arc, atomic::Ordering};

use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_protocol::IdOr;
use pumpkin_protocol::java::client::play::CSoundEffect;
use pumpkin_util::Hand;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;

use crate::entity::ai::goal::{Controls, Goal};
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::mob::Mob;
use crate::entity::projectile::arrow::{ArrowEntity, ArrowPickup};
use crate::entity::{Entity, EntityBase};
use crate::item::items::crossbow::{charge_duration_ticks, piercing_count};
use pumpkin_data::Enchantment;

/// Vanilla: `RangedCrossbowAttackGoal.CrossbowState`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CrossbowState {
    Uncharged,
    Charging,
    Charged,
    ReadyToAttack,
}

/// Vanilla `BehaviorUtils.isWithinAttackRange` requires a projectile weapon and the mob's
/// `canUseNonMeleeWeapon` predicate (`BehaviorUtils.java:115-121`).
#[must_use]
const fn should_use_crossbow(is_crossbow: bool, can_use_non_melee_weapon: bool) -> bool {
    is_crossbow && can_use_non_melee_weapon
}

/// Vanilla `CrossbowItem.getChargingSounds` (`CrossbowItem.java:202-235,255-257`;
/// `quick_charge.json`): the start/mid/end loading sounds for the held crossbow.
fn charging_sounds(stack: &ItemStack) -> (Option<Sound>, Option<Sound>, Sound) {
    match stack.get_enchantment_level(&Enchantment::QUICK_CHARGE) {
        1 => (
            Some(Sound::ItemCrossbowQuickCharge1),
            None,
            Sound::ItemCrossbowLoadingEnd,
        ),
        2 => (
            Some(Sound::ItemCrossbowQuickCharge2),
            None,
            Sound::ItemCrossbowLoadingEnd,
        ),
        3.. => (
            Some(Sound::ItemCrossbowQuickCharge3),
            None,
            Sound::ItemCrossbowLoadingEnd,
        ),
        _ => (
            Some(Sound::ItemCrossbowLoadingStart),
            Some(Sound::ItemCrossbowLoadingMiddle),
            Sound::ItemCrossbowLoadingEnd,
        ),
    }
}

pub struct RangedCrossbowAttackGoal {
    state: CrossbowState,
    speed_modifier: f64,
    attack_radius_sqr: f64,
    see_time: i32,
    attack_delay: i32,
    update_path_delay: i32,
    /// Vanilla `CrossbowItem.startSoundPlayed`.
    start_sound_played: bool,
    /// Vanilla `CrossbowItem.midLoadSoundPlayed`.
    mid_load_sound_played: bool,
}

impl RangedCrossbowAttackGoal {
    #[must_use]
    pub const fn new(range: f64) -> Self {
        Self {
            state: CrossbowState::Uncharged,
            speed_modifier: 1.0,
            attack_radius_sqr: range * range,
            see_time: 0,
            attack_delay: 0,
            update_path_delay: 0,
            start_sound_played: false,
            mid_load_sound_played: false,
        }
    }

    fn has_crossbow(mob: &dyn Mob) -> bool {
        let stack = mob.get_mob_entity().living_entity.held_item(mob);
        // Vanilla `BehaviorUtils.isWithinAttackRange` requires both a projectile weapon and
        // `Mob.canUseNonMeleeWeapon` (`BehaviorUtils.java:115-121`; `Mob.java:260-262`).
        should_use_crossbow(
            stack.item.id == Item::CROSSBOW.id,
            mob.can_use_non_melee_weapon(&stack),
        )
    }

    fn has_line_of_sight(mob: &dyn Mob, target: &dyn EntityBase) -> bool {
        mob.get_mob_entity().has_line_of_sight(target)
    }

    /// Vanilla `CrossbowAttackMob.performCrossbowAttack` -> `CrossbowItem.performShooting`
    /// with the held crossbow as the weapon (`CrossbowAttackMob.java:18-26`).
    fn shoot(mob: &dyn Mob, target: &dyn EntityBase) {
        let weapon = mob.get_mob_entity().living_entity.held_item(mob);
        let shooter = mob.get_entity();
        let world = shooter.world.load_full();
        let arrow_entity = Entity::new(world.clone(), shooter.pos.load(), &EntityType::ARROW);
        let arrow_item = ItemStack::new(1, &Item::ARROW);
        let arrow =
            ArrowEntity::new_shot(arrow_entity, shooter, &arrow_item, ArrowPickup::Disallowed);
        // `CrossbowItem.createProjectile` (`CrossbowItem.java:150-163`): arrows get CROSSBOW_HIT.
        arrow.set_sound_event(Sound::ItemCrossbowHit);
        // `Projectile.spawnProjectile` applies the weapon's Piercing to the arrow.
        let pierce = piercing_count(weapon.get_enchantment_level(&Enchantment::PIERCING));
        if pierce > 0 {
            arrow.set_pierce_level(pierce);
        }
        let shooter_pos = shooter.get_eye_pos();
        let target_pos = target.get_entity().pos.load();
        let dx = target_pos.x - shooter_pos.x;
        let dz = target_pos.z - shooter_pos.z;
        let horizontal = dx.hypot(dz);
        let direction = Vector3::new(
            dx,
            target_pos.y + target.get_entity().get_eye_height() / 3.0 - shooter_pos.y
                + horizontal * 0.2,
            dz,
        );
        // `CrossbowAttackMob.java:24`: uncertainty is `14 - difficultyId * 4`.
        let difficulty = world.level_info.load().difficulty as i32;
        let uncertainty = f64::from(14 - difficulty * 4);
        arrow.set_velocity(direction.x, direction.y, direction.z, 1.6, uncertainty);

        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::entity::entity_shoot_bow::EntityShootBowEvent::new(
                    shooter.entity_id,
                    "minecraft:crossbow".to_string(),
                    1.0,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        world.spawn_entity(Arc::new(arrow));

        let sound = CSoundEffect::new(
            IdOr::Id(Sound::ItemCrossbowShoot as u16),
            SoundCategory::Hostile,
            &shooter.pos.load(),
            1.0,
            1.0,
            0.0,
        );
        world.broadcast_to_chunk(shooter.chunk_pos.load(), &sound);
    }
}

impl RangedCrossbowAttackGoal {
    /// Vanilla `CrossbowItem.onUseTick` (`CrossbowItem.java:202-237`) as run for the mob's
    /// in-use crossbow: the start sound at 20% charge, the mid sound at 50%, and the end sound
    /// once fully charged (a mob always has a projectile to load).
    fn play_charging_sounds(&mut self, mob: &dyn Mob, held: &ItemStack, charge_duration: i32) {
        let entity = mob.get_entity();
        let world = entity.world.load();
        let pos = entity.pos.load();
        let (start, mid, end) = charging_sounds(held);
        let tick_percent = self.attack_delay as f32 / charge_duration.max(1) as f32;
        if tick_percent < 0.2 {
            self.start_sound_played = false;
            self.mid_load_sound_played = false;
        }
        if tick_percent >= 0.2 && !self.start_sound_played {
            self.start_sound_played = true;
            if let Some(sound) = start {
                world.play_sound_fine(sound, SoundCategory::Players, &pos, 0.5, 1.0);
            }
        }
        if tick_percent >= 0.5 && !self.mid_load_sound_played {
            self.mid_load_sound_played = true;
            if let Some(sound) = mid {
                world.play_sound_fine(sound, SoundCategory::Players, &pos, 0.5, 1.0);
            }
        }
        if tick_percent >= 1.0 {
            let pitch = 1.0 / rand::rng().random::<f32>().mul_add(0.5, 1.0) + 0.2;
            world.play_sound_fine(end, SoundCategory::Hostile, &pos, 1.0, pitch);
        }
    }
}

impl Goal for RangedCrossbowAttackGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        Self::has_crossbow(mob)
            && mob
                .get_mob_entity()
                .get_target()
                .is_some_and(|target| target.get_entity().is_alive())
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        Self::has_crossbow(mob)
            && mob
                .get_mob_entity()
                .get_target()
                .is_some_and(|target| target.get_entity().is_alive())
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.state = CrossbowState::Uncharged;
        self.see_time = 0;
        self.attack_delay = 0;
        self.update_path_delay = 0;
        mob.get_mob_entity().set_attacking(true);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        mob.get_mob_entity().set_target(None);
        mob.get_mob_entity().set_attacking(false);
        self.see_time = 0;
        self.state = CrossbowState::Uncharged;
        // Vanilla: `if (mob.isUsingItem()) { mob.stopUsingItem(); mob.setChargingCrossbow(false); }`.
        mob.get_mob_entity().living_entity.clear_active_hand();
        mob.set_charging_crossbow(false);
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(target) = mob.get_mob_entity().get_target() else {
            return;
        };
        let entity = mob.get_entity();
        let target_pos = target.get_entity().pos.load();
        let distance_squared = entity.pos.load().squared_distance_to_vec(&target_pos);

        let has_line_of_sight = Self::has_line_of_sight(mob, target.as_ref());
        let had_line_of_sight = self.see_time > 0;
        if has_line_of_sight != had_line_of_sight {
            self.see_time = 0;
        }
        if has_line_of_sight {
            self.see_time += 1;
        } else {
            self.see_time -= 1;
        }

        let needs_to_move = (distance_squared > self.attack_radius_sqr || self.see_time < 5)
            && self.attack_delay == 0;

        if needs_to_move {
            self.update_path_delay -= 1;
            if self.update_path_delay <= 0 {
                let speed = if self.state == CrossbowState::Uncharged {
                    self.speed_modifier
                } else {
                    self.speed_modifier * 0.5
                };
                mob.get_mob_entity()
                    .navigator
                    .lock()
                    .unwrap()
                    .set_progress(NavigatorGoal {
                        current_progress: entity.pos.load(),
                        destination: target_pos,
                        speed,
                    });
                self.update_path_delay = rand::rng().random_range(20..=40);
            }
        } else {
            self.update_path_delay = 0;
            mob.get_mob_entity().navigator.lock().unwrap().stop();
        }

        mob.get_mob_entity()
            .look_control
            .lock()
            .unwrap()
            .look_at_entity_with_range(&target, 30.0, 30.0);

        match self.state {
            CrossbowState::Uncharged => {
                if !needs_to_move {
                    // Vanilla `mob.startUsingItem(ProjectileUtil.getWeaponHoldingHand(mob,
                    // Items.CROSSBOW))`.
                    let held = mob.get_mob_entity().living_entity.held_item(mob);
                    mob.get_mob_entity()
                        .living_entity
                        .set_active_hand(Hand::Right, held, i32::MAX);
                    self.state = CrossbowState::Charging;
                    mob.set_charging_crossbow(true);
                }
            }
            CrossbowState::Charging => {
                // Pumpkin has no generic mob item-use-ticks counter to drive this the way
                // vanilla's `getTicksUsingItem()` does; the goal tracks its own elapsed ticks
                // instead, which is equivalent since nothing else can interrupt the "use".
                self.attack_delay += 1;
                // `CrossbowItem.getChargeDuration(useItem, mob)`: Quick Charge shortens it.
                let held = mob.get_mob_entity().living_entity.held_item(mob);
                let charge_duration = charge_duration_ticks(&held);
                self.play_charging_sounds(mob, &held, charge_duration);
                if self.attack_delay >= charge_duration {
                    // Vanilla `mob.releaseUsingItem()`.
                    mob.get_mob_entity().living_entity.clear_active_hand();
                    self.state = CrossbowState::Charged;
                    self.attack_delay = 20 + rand::rng().random_range(0..20);
                    mob.set_charging_crossbow(false);
                }
            }
            CrossbowState::Charged => {
                self.attack_delay -= 1;
                if self.attack_delay <= 0 {
                    self.state = CrossbowState::ReadyToAttack;
                }
            }
            CrossbowState::ReadyToAttack => {
                if has_line_of_sight {
                    Self::shoot(mob, target.as_ref());
                    // `CrossbowAttackMob.onCrossbowAttackPerformed`
                    // (`Piglin.java:310-313`, `Pillager`): `noActionTime = 0`.
                    mob.get_mob_entity()
                        .no_action_time
                        .store(0, Ordering::Relaxed);
                    self.state = CrossbowState::Uncharged;
                    self.attack_delay = 0;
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
    use super::should_use_crossbow;

    /// `BehaviorUtils.java:115-121`: both weapon type and mob capability are required.
    #[test]
    fn crossbow_selection_requires_both_predicates() {
        assert!(should_use_crossbow(true, true));
        assert!(!should_use_crossbow(true, false));
        assert!(!should_use_crossbow(false, true));
    }
}

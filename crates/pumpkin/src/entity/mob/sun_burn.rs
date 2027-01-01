use std::sync::atomic::Ordering::Relaxed;

use pumpkin_data::item_stack::ItemStack;
use pumpkin_util::math::position::BlockPos;

use crate::entity::Entity;
use crate::entity::mob::Mob;
use crate::world::brightness::DAYLIGHT_BRIGHTNESS;

/// Fire an unprotected mob is set alight for.
const BURN_SECONDS: f32 = 8.0;

/// Vanilla `isSunBurnTick` dice: rarer the dimmer the sun. `roll` is 0..1.
#[must_use]
pub fn passes_burn_roll(sunlight: f32, roll: f32) -> bool {
    sunlight > DAYLIGHT_BRIGHTNESS && roll * 30.0 < (sunlight - 0.4) * 2.0
}

/// Vanilla `Mob.isSunBurnTick` (`Mob.java:504-515`).
fn is_sun_burn_tick(entity: &Entity) -> bool {
    let world = entity.world.load();
    let pos = entity.pos.load();
    let feet = BlockPos::floored_v(pos);
    let eye = BlockPos::floored(pos.x, entity.get_eye_y(), pos.z);

    if !world.monsters_burn(&feet) || !world.level.is_chunk_loaded(&eye.chunk_position()) {
        return false;
    }
    // One sky light read serves the brightness and the open-sky check.
    let sky_light = world.get_sky_light_level(&eye);
    // Vanilla getLightLevelDependentMagicValue: block light counts too.
    let brightness = world.light_level_dependent_magic_value_with_sky(&eye, sky_light);
    // Nearly every tick ends at the roll: the sky and wet checks stay behind it.
    if !passes_burn_roll(brightness, rand::random()) {
        return false;
    }
    if !world.can_see_sky_with_light(&eye, sky_light) {
        return false;
    }

    // `Entity.isInRain` looks at the feet and at the top of the bounding box.
    let head = BlockPos::floored(pos.x, entity.bounding_box.load().max.y, pos.z);
    !(entity.touching_water.load(Relaxed)
        || entity.is_in_powder_snow()
        || entity.was_in_powder_snow.load(Relaxed)
        || world.is_raining_at(&feet)
        || world.is_raining_at(&head))
}

/// An item in the protection slot takes the sun instead of the mob.
#[must_use]
pub fn is_protected(mob: &dyn Mob) -> bool {
    !mob.get_mob_entity()
        .living_entity
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&mob.sun_protection_slot())
        .is_empty()
}

/// Vanilla `Mob.burnUndead` (`Mob.java:485-502`) past the sun check: wears the protection item
/// down, or sets an unprotected mob on fire.
fn burn(mob: &dyn Mob) {
    let living = &mob.get_mob_entity().living_entity;
    let slot = mob.sun_protection_slot();

    let mut stack = living
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&slot);

    if stack.is_empty() {
        mob.set_on_fire_for(BURN_SECONDS);
        return;
    }
    // Vanilla sets the damage value directly, so Unbreaking does not help here.
    if !stack.is_damageable() || stack.is_unbreakable() || rand::random_range(0..2) == 0 {
        return;
    }

    let new_damage = stack.get_damage() + 1;
    if stack
        .get_max_damage()
        .is_some_and(|max_damage| new_damage >= max_damage)
    {
        // Runs before the slot is cleared (`Mob.java:493-495`).
        living.on_equipped_item_broken(&stack, &slot);
        stack = ItemStack::EMPTY.clone();
    } else {
        stack.set_damage(new_damage);
    }
    living
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .put(&slot, stack.clone());
    living.send_equipment_changes(&[(slot, stack)]);
}

/// Daylight burning, once per tick for every mob.
pub fn tick(mob: &dyn Mob) {
    let living = &mob.get_mob_entity().living_entity;
    if living.is_dead_or_dying() || living.entity.is_removed() || !mob.burns_in_daylight() {
        return;
    }
    if is_sun_burn_tick(&living.entity) {
        burn(mob);
    }
}

#[cfg(test)]
mod tests {
    use super::passes_burn_roll;

    #[test]
    fn dim_light_never_burns() {
        for roll in [0.0, 0.5, 0.99] {
            assert!(!passes_burn_roll(0.5, roll));
            assert!(!passes_burn_roll(0.1, roll));
        }
    }

    #[test]
    fn full_sun_burns_on_a_low_roll_only() {
        // (1.0 - 0.4) * 2 = 1.2, so the roll has to land under 1.2 / 30 = 0.04.
        assert!(passes_burn_roll(1.0, 0.0));
        assert!(passes_burn_roll(1.0, 0.039));
        assert!(!passes_burn_roll(1.0, 0.041));
        assert!(!passes_burn_roll(1.0, 0.99));
    }

    #[test]
    fn dimmer_sun_burns_less_often() {
        assert!(passes_burn_roll(1.0, 0.03));
        assert!(!passes_burn_roll(0.6, 0.03));
    }
}

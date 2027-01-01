//! Vanilla `GoalUtils` (`net/minecraft/world/entity/ai/util/GoalUtils.java`).

use pumpkin_data::tag::{self, Taggable};
use pumpkin_util::math::position::BlockPos;
use std::sync::Arc;

use crate::entity::mob::Mob;
use crate::world::World;

/// `GoalUtils.mobRestricted` (`GoalUtils.java:16-18`): the mob has a home *and* is currently
/// close enough to it that the home radius can actually constrain a candidate.
#[must_use]
pub fn mob_restricted(mob: &dyn Mob, horizontal_dist: f64) -> bool {
    let mob_entity = mob.get_mob_entity();
    if !mob_entity.has_position_target() {
        return false;
    }
    let home = mob_entity.position_target.load();
    let radius = f64::from(
        mob_entity
            .position_target_range
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let limit = radius + horizontal_dist + 1.0;
    home.to_centered_f64()
        .squared_distance_to_vec(&mob_entity.living_entity.entity.pos.load())
        < limit * limit
}

#[must_use]
pub const fn is_outside_limits(pos: &BlockPos, world: &World) -> bool {
    pos.0.y < world.dimension.min_y || pos.0.y >= world.dimension.min_y + world.dimension.height
}

#[must_use]
pub fn is_restricted(restrict: bool, mob: &dyn Mob, pos: &BlockPos) -> bool {
    restrict && !mob.get_mob_entity().is_in_position_target_range_pos(pos)
}

/// `GoalUtils.isNotStable` (`GoalUtils.java:32-34`): what counts as a stable destination depends
/// on the navigation kind. Takes the navigation lock, so callers must not already hold it.
#[must_use]
pub fn is_not_stable(mob: &dyn Mob, world: &World, pos: &BlockPos) -> bool {
    !mob.get_mob_entity()
        .navigator
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_stable_destination(world, pos)
}

#[must_use]
pub fn is_water(world: &World, pos: &BlockPos) -> bool {
    world.get_fluid(pos).has_tag(&tag::Fluid::MINECRAFT_WATER)
}

/// `GoalUtils.hasMalus` (`GoalUtils.java:40-42`). Takes the navigation lock, so callers must not
/// already hold it.
#[must_use]
pub fn has_malus(mob: &dyn Mob, world: &Arc<World>, pos: &BlockPos) -> bool {
    mob.get_mob_entity()
        .navigator
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .has_pathfinding_malus(world, pos)
}

#[must_use]
pub fn is_solid(world: &World, pos: &BlockPos) -> bool {
    world.get_block_state(pos).is_solid()
}

const ALERT_RANGE_Y: f64 = 10.0;

/// Nearby mobs of the same type that are free to take over `mob`'s grievance.
/// Anchored on a unit cube at the mob's feet, so a wide hitbox does not widen the call.
pub fn nearby_same_type(mob: &dyn Mob) -> Vec<std::sync::Arc<dyn crate::entity::EntityBase>> {
    use crate::entity::predicate::EntityPredicate;
    use pumpkin_data::attributes::Attributes;
    use pumpkin_util::math::boundingbox::BoundingBox;

    let mob_entity = mob.get_mob_entity();
    let entity = &mob_entity.living_entity.entity;
    let within = mob_entity
        .living_entity
        .get_attribute_value(&Attributes::FOLLOW_RANGE);

    let world = entity.world.load();
    let pos = entity.pos.load();
    let search_box =
        BoundingBox::new(pos, pos.add_raw(1.0, 1.0, 1.0)).expand(within, ALERT_RANGE_Y, within);

    world
        .get_entities_at_box(&search_box)
        .into_iter()
        .filter(|other| {
            let other_entity = other.get_entity();
            other_entity.entity_id != entity.entity_id
                && other_entity.entity_type == entity.entity_type
                && EntityPredicate::ExceptSpectator.test(other_entity)
        })
        .collect()
}

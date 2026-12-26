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

//! Vanilla `LandRandomPos` (`net/minecraft/world/entity/ai/util/LandRandomPos.java`).

use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;
use std::sync::Arc;

use super::{goal_utils, random_pos};
use crate::entity::mob::Mob;
use crate::world::World;

/// Like [`super::default_random_pos::get_pos`], but the candidate is pushed up out of solid blocks
/// and water is rejected (`LandRandomPos.getPos`, `LandRandomPos.java:10-23`).
#[must_use]
pub fn get_pos(mob: &dyn Mob, horizontal_dist: i32, vertical_dist: i32) -> Option<Vector3<f64>> {
    let mut supplier = candidate_supplier(mob, horizontal_dist, vertical_dist);
    random_pos::generate_random_pos(&mut supplier, |pos| {
        f64::from(mob.get_walk_target_value(pos))
    })
}

/// The candidate positions of `LandRandomPos.getPos(mob, horizontal, vertical, weight)`.
///
/// This is `LandRandomPos.java:15-22` before `RandomPos.generateRandomPos`
/// (`RandomPos.java:96-112`) keeps the one with the highest weight.
///
/// [`get_pos`] scores candidates with `getWalkTargetValue`. A goal with its own weight, such as
/// `MoveThroughVillageGoal`'s village-distance one, takes the candidates and scores them itself.
/// Candidates rejected by the stability, restriction, water or malus checks are simply absent, as
/// `null` suppliers are in vanilla.
#[must_use]
pub fn get_candidates(mob: &dyn Mob, horizontal_dist: i32, vertical_dist: i32) -> Vec<BlockPos> {
    let mut supplier = candidate_supplier(mob, horizontal_dist, vertical_dist);
    (0..random_pos::RANDOM_POS_ATTEMPTS)
        .filter_map(|_| supplier())
        .collect()
}

fn candidate_supplier(
    mob: &dyn Mob,
    horizontal_dist: i32,
    vertical_dist: i32,
) -> impl FnMut() -> Option<BlockPos> + '_ {
    let restrict = goal_utils::mob_restricted(mob, f64::from(horizontal_dist));
    let world = mob.get_entity().world.load_full();
    let mut rng = mob.get_random();
    move || {
        let direction =
            random_pos::generate_random_direction(&mut rng, horizontal_dist, vertical_dist);
        let pos = toward_direction(
            mob,
            &world,
            f64::from(horizontal_dist),
            restrict,
            direction,
            &mut rng,
        )?;
        move_pos_up_out_of_solid(mob, &world, pos)
    }
}

/// `LandRandomPos.getPosAway` (`LandRandomPos.java:31-45`); the plain overload passes a
/// `min_horizontal_dist` of 0.
#[must_use]
pub fn get_pos_away(
    mob: &dyn Mob,
    min_horizontal_dist: f64,
    max_horizontal_dist: f64,
    vertical_dist: i32,
    avoid_pos: Vector3<f64>,
) -> Option<Vector3<f64>> {
    let mut dir_away = mob.get_entity().pos.load() - avoid_pos;
    if dir_away.length_squared() == 0.0 {
        let mut rng = mob.get_random();
        dir_away = Vector3::new(rng.random::<f64>() - 0.5, 0.0, rng.random::<f64>() - 0.5);
    }
    get_pos_in_direction(
        mob,
        min_horizontal_dist,
        max_horizontal_dist,
        vertical_dist,
        dir_away,
    )
}

/// `LandRandomPos.getPosTowards` (`LandRandomPos.java:25-29`), which routes through
/// `getPosInDirection` with a minimum distance of 0 and a fixed `PI/2` cone
/// (`LandRandomPos.java:54`).
#[must_use]
pub fn get_pos_towards(
    mob: &dyn Mob,
    horizontal_dist: i32,
    vertical_dist: i32,
    towards_pos: Vector3<f64>,
) -> Option<Vector3<f64>> {
    let dir = towards_pos - mob.get_entity().pos.load();
    get_pos_in_direction(mob, 0.0, f64::from(horizontal_dist), vertical_dist, dir)
}

/// `LandRandomPos.getPosInDirection` (`LandRandomPos.java:47-64`).
fn get_pos_in_direction(
    mob: &dyn Mob,
    min_horizontal_dist: f64,
    max_horizontal_dist: f64,
    vertical_dist: i32,
    dir: Vector3<f64>,
) -> Option<Vector3<f64>> {
    let restrict = goal_utils::mob_restricted(mob, max_horizontal_dist);
    let world = mob.get_entity().world.load_full();
    let mut rng = mob.get_random();

    random_pos::generate_random_pos(
        || {
            let direction = random_pos::generate_random_direction_within_radians(
                &mut rng,
                min_horizontal_dist,
                max_horizontal_dist,
                vertical_dist,
                0,
                dir.x,
                dir.z,
                std::f64::consts::FRAC_PI_2,
            )?;
            let pos = toward_direction(
                mob,
                &world,
                max_horizontal_dist,
                restrict,
                direction,
                &mut rng,
            )?;
            move_pos_up_out_of_solid(mob, &world, pos)
        },
        |pos| f64::from(mob.get_walk_target_value(pos)),
    )
}

#[must_use]
pub fn move_pos_up_out_of_solid(
    mob: &dyn Mob,
    world: &Arc<World>,
    pos: BlockPos,
) -> Option<BlockPos> {
    let max_y = world.dimension.min_y + world.dimension.height - 1;
    let pos = random_pos::move_up_out_of_solid(pos, max_y, |candidate| {
        goal_utils::is_solid(world, candidate)
    });
    (!goal_utils::is_water(world, &pos) && !goal_utils::has_malus(mob, world, &pos)).then_some(pos)
}

/// Unlike the default variant, the malus check is left to [`move_pos_up_out_of_solid`].
pub fn toward_direction(
    mob: &dyn Mob,
    world: &World,
    horizontal_dist: f64,
    restrict: bool,
    direction: Vector3<i32>,
    rng: &mut impl RngExt,
) -> Option<BlockPos> {
    let pos =
        random_pos::generate_random_pos_toward_direction(mob, horizontal_dist, rng, direction);
    (!goal_utils::is_outside_limits(&pos, world)
        && !goal_utils::is_restricted(restrict, mob, &pos)
        && !goal_utils::is_not_stable(mob, world, &pos))
    .then_some(pos)
}

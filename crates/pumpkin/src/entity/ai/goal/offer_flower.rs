use std::sync::Arc;

use pumpkin_data::entity::EntityStatus;
use pumpkin_data::tag::{self, Taggable};
use rand::RngExt;

use super::fox_behavior::is_bright_outside;
use super::{Controls, Goal};
use crate::entity::{EntityBase, mob::Mob};

/// Vanilla: `OfferFlowerGoal.OFFER_TICKS` -- how long the golem holds the offering pose.
pub const OFFER_TICKS: i32 = 400;
/// Vanilla: `OfferFlowerGoal.OFFER_TARGET_CONTEXT` -- `TargetingConditions.forNonCombat().range(6.0)`.
const OFFER_RANGE: f64 = 6.0;
/// Vanilla rolls `golem.getRandom().nextInt(8000) != 0` every tick the goal isn't running.
const START_CHANCE: i32 = 8000;

/// Makes an iron golem periodically walk up to and face a nearby villager (or copper golem) and
/// hold out a poppy for a while.
///
/// Vanilla source: `net/minecraft/world/entity/ai/goal/OfferFlowerGoal.java`.
///
/// Scope reduction: current decompiled vanilla (`OfferFlowerGoal.stop`) actually *gives* the
/// poppy by inserting it into `CopperGolem.EQUIPMENT_SLOT_ANTENNA` on entities tagged
/// `ACCEPTS_IRON_GOLEM_GIFT` (which in this snapshot is `copper_golem` only -- villagers are
/// merely a valid *target to walk up to and face*, tagged `CANDIDATE_FOR_IRON_GOLEM_GIFT` along
/// with `copper_golem`, but no longer receive an item directly). This port keeps the
/// walk/face/hold gesture (visible to clients via `EntityStatus::OfferFlower`/`StopOfferFlower`,
/// matching vanilla's entity events 11/34) and does not yet confer the antenna-slot item.
pub struct OfferFlowerGoal {
    goal_control: Controls,
    /// Vanilla `OfferFlowerGoal.entity`.
    entity: Option<Arc<dyn EntityBase>>,
    /// Vanilla `OfferFlowerGoal.tick`.
    tick: i32,
}

impl OfferFlowerGoal {
    #[must_use]
    pub fn new() -> Box<Self> {
        Box::new(Self {
            goal_control: Controls::MOVE | Controls::LOOK,
            entity: None,
            tick: 0,
        })
    }

    /// Vanilla `ServerLevel.getNearestEntity(CANDIDATE_FOR_IRON_GOLEM_GIFT, OFFER_TARGET_CONTEXT,
    /// golem, x, y, z, getGolemBoundingBox())`: the nearest living candidate inside the golem's
    /// bounding box inflated by `(6, 2, 6)` that also passes the 6-block targeting range.
    fn find_candidate(mob: &dyn Mob) -> Option<Arc<dyn EntityBase>> {
        let self_entity = mob.get_entity();
        let self_id = self_entity.entity_id;
        let pos = self_entity.pos.load();
        let world = self_entity.world.load();
        let search_box = self_entity.bounding_box.load().expand(6.0, 2.0, 6.0);

        let mut best: Option<(Arc<dyn EntityBase>, f64)> = None;
        for candidate in world.get_entities_at_box(&search_box) {
            let candidate_entity = candidate.get_entity();
            if candidate_entity.entity_id == self_id {
                continue;
            }
            if !candidate_entity
                .entity_type
                .has_tag(&tag::EntityType::MINECRAFT_CANDIDATE_FOR_IRON_GOLEM_GIFT)
            {
                continue;
            }
            if candidate.get_living_entity().is_none() || !candidate_entity.is_alive() {
                continue;
            }

            let dist_sq = candidate_entity.pos.load().squared_distance_to_vec(&pos);
            if dist_sq > OFFER_RANGE * OFFER_RANGE {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(_, best_dist)| dist_sq < *best_dist)
            {
                best = Some((candidate, dist_sq));
            }
        }

        best.map(|(entity, _)| entity)
    }
}

impl Default for OfferFlowerGoal {
    fn default() -> Self {
        *Self::new()
    }
}

impl Goal for OfferFlowerGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let world = mob.get_entity().world.load();
        // Vanilla: `golem.level().isBrightOutside()`.
        if !is_bright_outside(&world) {
            return false;
        }

        if mob.get_random().random_range(0..START_CHANCE) != 0 {
            return false;
        }

        self.entity = Self::find_candidate(mob);
        self.entity.is_some()
    }

    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        self.tick > 0
    }

    fn start(&mut self, mob: &dyn Mob) {
        // Vanilla: `this.tick = this.adjustedTickDelay(400)`.
        self.tick = self.get_tick_count(OFFER_TICKS);
        // Vanilla: `this.golem.offerFlower(true)`.
        if let Some(golem) = mob.as_iron_golem() {
            golem.offer_flower(true);
        } else {
            let entity = mob.get_entity();
            let world = entity.world.load();
            world.send_entity_status(entity, EntityStatus::OfferFlower, None);
        }
    }

    fn stop(&mut self, mob: &dyn Mob) {
        // Vanilla: `this.golem.offerFlower(false)`.
        if let Some(golem) = mob.as_iron_golem() {
            golem.offer_flower(false);
        } else {
            let entity = mob.get_entity();
            let world = entity.world.load();
            world.send_entity_status(entity, EntityStatus::StopOfferFlower, None);
        }
        self.entity = None;
    }

    fn tick(&mut self, mob: &dyn Mob) {
        if let Some(entity) = self.entity.as_ref() {
            mob.get_mob_entity()
                .look_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .look_at_entity_with_range(entity, 30.0, 30.0);
        }
        self.tick -= 1;
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_flower_goal_lifecycle() {
        let mut goal = OfferFlowerGoal::new();
        assert_eq!(goal.tick, 0);
        assert!(goal.entity.is_none());

        goal.tick = OFFER_TICKS;
        assert_eq!(goal.tick, 400);
        let controls = goal.controls();
        assert!(controls.get(Controls::MOVE));
        assert!(controls.get(Controls::LOOK));
    }
}

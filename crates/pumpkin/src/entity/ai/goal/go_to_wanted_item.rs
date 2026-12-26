//! Goal-system port of `GoToWantedItem` (`GoToWantedItem.java:13-51`) plus the
//! `NearestItemSensor` scan that feeds it (`NearestItemSensor.java:24-34`).
//!
//! Vanilla splits this in two: `NearestItemSensor` writes the nearest wanted item into
//! `NEAREST_VISIBLE_WANTED_ITEM`, and `GoToWantedItem` turns that memory into a walk target.
//! `ai/brain/` here already carries both halves, but only for a mob that owns a `Brain`
//! (today just the allay). The piglin is driven entirely by the goal system, the shape
//! `warden.rs` established, so the two halves are collapsed into one goal: scan, then walk.
//!
//! What the goal keeps from vanilla:
//! * `maxDistToWalk` (`PiglinAi.java:218` passes 9), used as both the scan radius and the
//!   give-up distance. Vanilla's sensor sees 32 blocks but the behavior refuses to walk to
//!   anything past `maxDistToWalk`, so a single radius of 9 is the honest merge.
//! * The `canPickUpLoot` gate (`GoToWantedItem.java:39`) and the item filter, both routed
//!   through `Mob::can_pick_up_loot`/`Mob::wants_to_pick_up_item`, so this goal is generic
//!   over whatever mob registers it.
//! * The line-of-sight filter (`NearestItemSensor.java:31`), through the mob's per-tick
//!   `Sensing` cache and only for the nearest candidates until one is wanted.
//! * The world-border bounds check (`GoToWantedItem.java:38`).
//! * `Sensor`'s 20-tick scan interval, rather than re-boxing the world every tick.
//!
//! What it does not keep:
//! * `ITEM_PICKUP_COOLDOWN_TICKS` (`GoToWantedItem.java:37`), which no piglin behavior sets.
//!
//! The pickup itself is not here: `Mob::mob_try_pick_up_items` already runs vanilla's
//! `Mob.aiStep` looting loop (`Mob.java:461-477`) every tick, so this goal only has to close
//! the distance until the item falls inside that loop's reach box.

use std::sync::{Arc, PoisonError};

use pumpkin_util::math::vector3::Vector3;

use super::{Controls, Goal, to_goal_ticks};
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::item::ItemEntity;
use crate::entity::mob::Mob;
use crate::world::World;

/// `Sensor.getScanRate` default, which `NearestItemSensor` inherits.
const SCAN_INTERVAL_TICKS: i32 = 20;

/// `FollowMobGoal`-style path recalculation cadence; a dropped item barely moves, so there is
/// no need to re-path more often than this.
const RECALC_PATH_INTERVAL: i32 = 10;

pub struct GoToWantedItemGoal {
    speed_modifier: f64,
    /// `GoToWantedItem.create(..., maxDistToWalk)`.
    max_dist_to_walk: f64,
    max_dist_to_walk_sq: f64,
    scan_countdown: i32,
    time_to_recalc_path: i32,
    wanted: Option<Arc<ItemEntity>>,
    /// `GoToWantedItem.create`'s `predicate` together with the activity the behavior runs in.
    predicate: Option<WantedItemPredicate>,
}

type WantedItemPredicate = Box<dyn Fn() -> bool + Send + Sync>;

impl GoToWantedItemGoal {
    #[must_use]
    pub fn new(speed_modifier: f64, max_dist_to_walk: f64) -> Box<Self> {
        Box::new(Self {
            speed_modifier,
            max_dist_to_walk,
            max_dist_to_walk_sq: max_dist_to_walk * max_dist_to_walk,
            scan_countdown: 0,
            time_to_recalc_path: 0,
            wanted: None,
            predicate: None,
        })
    }

    /// Walks only while `predicate` holds, checked before every scan and every tick.
    #[must_use]
    pub fn only_while(
        mut self: Box<Self>,
        predicate: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Box<Self> {
        self.predicate = Some(Box::new(predicate));
        self
    }

    fn is_allowed(&self) -> bool {
        self.predicate.as_ref().is_none_or(|predicate| predicate())
    }

    /// The scan half of `NearestItemSensor.doTick`, narrowed to `maxDistToWalk`.
    fn find_wanted_item(&self, mob: &dyn Mob) -> Option<Arc<ItemEntity>> {
        let entity = mob.get_entity();
        let world = entity.world.load();
        let mob_pos = entity.pos.load();
        let search_box = entity.bounding_box.load().expand(
            self.max_dist_to_walk,
            self.max_dist_to_walk,
            self.max_dist_to_walk,
        );

        let mut candidates: Vec<(f64, Arc<ItemEntity>)> = Vec::new();
        for candidate in world.get_entities_at_box(&search_box) {
            let Ok(item_entity) = Arc::downcast::<ItemEntity>(candidate.clone()) else {
                continue;
            };
            if !item_entity.get_entity().is_alive() {
                continue;
            }
            let distance = candidate
                .get_entity()
                .pos
                .load()
                .squared_distance_to_vec(&mob_pos);
            if distance > self.max_dist_to_walk_sq {
                continue;
            }
            candidates.push((distance, item_entity));
        }
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));

        for (_, item_entity) in candidates {
            // Clone the stack out of its mutex and drop the guard before
            // anything else, the way `ai/brain/sensor/nearest_item.rs` does.
            let stack = item_entity
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if stack.is_empty() {
                continue;
            }
            if mob.wants_to_pick_up_item(&world, &stack)
                && mob.get_mob_entity().has_line_of_sight(item_entity.as_ref())
            {
                // The behavior only ever sees the sensor's nearest visible item, so an item
                // outside the border is not skipped in favour of a farther one.
                return Self::is_within_border(&world, &item_entity).then_some(item_entity);
            }
        }
        None
    }

    fn is_within_border(world: &World, item_entity: &ItemEntity) -> bool {
        let block = item_entity.get_entity().block_pos.load();
        world
            .worldborder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_block(block.0.x, block.0.z)
    }

    /// Whether the remembered item is still there and still wanted -- vanilla re-derives this
    /// every sensor tick by rewriting the memory, and `Brain` erases the memory when the item
    /// entity dies.
    fn wanted_still_valid(&self, mob: &dyn Mob) -> bool {
        let Some(item_entity) = self.wanted.as_ref() else {
            return false;
        };
        if !item_entity.get_entity().is_alive() {
            return false;
        }
        let entity = mob.get_entity();
        let distance = item_entity
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&entity.pos.load());
        if distance > self.max_dist_to_walk_sq {
            return false;
        }
        let world = entity.world.load();
        if !Self::is_within_border(&world, item_entity) {
            return false;
        }
        let stack = item_entity
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        !stack.is_empty() && mob.wants_to_pick_up_item(&world, &stack)
    }
}

impl Goal for GoToWantedItemGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if !mob.can_pick_up_loot() || !self.is_allowed() {
            return false;
        }
        if self.scan_countdown > 0 {
            self.scan_countdown -= 1;
            return false;
        }
        self.scan_countdown = SCAN_INTERVAL_TICKS;
        self.wanted = self.find_wanted_item(mob);
        self.wanted.is_some()
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        mob.can_pick_up_loot() && self.is_allowed() && self.wanted_still_valid(mob)
    }

    fn start(&mut self, _mob: &dyn Mob) {
        self.time_to_recalc_path = 0;
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.wanted = None;
        mob.get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stop();
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(item_entity) = self.wanted.clone() else {
            return;
        };
        let mob_entity = mob.get_mob_entity();
        let item_pos = item_entity.get_entity().pos.load();

        // `lookTarget.set(new EntityTracker(item, true))` (`GoToWantedItem.java:42`).
        mob_entity
            .look_control
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .look_at(mob, item_pos.x, item_pos.y, item_pos.z);

        self.time_to_recalc_path -= 1;
        if self.time_to_recalc_path > 0 {
            return;
        }
        self.time_to_recalc_path = to_goal_ticks(RECALC_PATH_INTERVAL);

        // `walkTarget.set(new WalkTarget(new EntityTracker(item, false), speed, 0))`
        // (`GoToWantedItem.java:41`): the acceptable radius is 0, so the mob walks all the
        // way onto the item and `Mob.aiStep`'s looting box does the rest.
        let self_pos = mob.get_entity().pos.load();
        let dest = Vector3::new(item_pos.x, item_pos.y, item_pos.z);
        mob_entity
            .navigator
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_progress(NavigatorGoal::new(self_pos, dest, self.speed_modifier));
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}

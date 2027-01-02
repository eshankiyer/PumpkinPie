use std::sync::Arc;

use super::{Controls, Goal};
use crate::entity::ai::util::default_random_pos;
use crate::entity::{EntityBase, ai::pathfinder::NavigatorGoal, living::LivingEntity, mob::Mob};
use pumpkin_data::entity::{EntityType, MobCategory};
use pumpkin_util::math::vector3::Vector3;

const FAST_DISTANCE_SQ: f64 = 49.0;
const HORIZONTAL_RANGE: i32 = 16;
const VERTICAL_RANGE: i32 = 7;

/// Extra per-candidate gate beyond the base "alive, not spectator" check.
///
/// E.g. vanilla Fox's `entity -> AVOID_PLAYERS.test(entity) && !this.trusts(entity) &&
/// !this.isDefending()`. Plain `dyn Fn`, not the `EntityPredicate`/`TargetPredicate`
/// machinery elsewhere in this crate, since every candidate check needed so far is a
/// synchronously-readable flag/attribute check and `get_closest_player_where`/
/// `get_closest_entity_where` already take sync closures.
pub type AvoidEntityPredicate = Arc<dyn Fn(&dyn EntityBase) -> bool + Send + Sync>;

/// What the goal flees from. Vanilla's `AvoidEntityGoal` is generic over a `Class<T>`, which
/// callers instantiate with either a concrete entity class (`Wolf.class`) or an abstract
/// supertype (`Monster.class`, used by `Rabbit.registerGoals` line 103). Rust has no class
/// hierarchy to match on, so the abstract case is expressed as a `MobCategory` test - the same
/// stand-in `armadillo_curl_up.rs` and `conduit.rs` already use for vanilla's `Monster`.
#[derive(Clone, Copy)]
enum FleeSelector {
    Type(&'static EntityType),
    Category(&'static MobCategory),
}

pub struct AvoidEntityGoal {
    goal_control: Controls,
    flee_from: FleeSelector,
    flee_distance: f64,
    slow_speed: f64,
    fast_speed: f64,
    extra_predicate: Option<AvoidEntityPredicate>,
    target: Option<Arc<dyn EntityBase>>,
    flee_pos: Option<Vector3<f64>>,
}

impl AvoidEntityGoal {
    #[must_use]
    pub fn new(
        flee_type: &'static EntityType,
        flee_distance: f64,
        slow_speed: f64,
        fast_speed: f64,
    ) -> Self {
        Self::from_selector(
            FleeSelector::Type(flee_type),
            flee_distance,
            slow_speed,
            fast_speed,
        )
    }

    /// Flees any entity in `category` rather than one concrete type. Vanilla's
    /// `new AvoidEntityGoal<>(this, Monster.class, ...)`.
    #[must_use]
    pub fn new_for_category(
        category: &'static MobCategory,
        flee_distance: f64,
        slow_speed: f64,
        fast_speed: f64,
    ) -> Self {
        Self::from_selector(
            FleeSelector::Category(category),
            flee_distance,
            slow_speed,
            fast_speed,
        )
    }

    fn from_selector(
        flee_from: FleeSelector,
        flee_distance: f64,
        slow_speed: f64,
        fast_speed: f64,
    ) -> Self {
        Self {
            goal_control: Controls::MOVE,
            flee_from,
            flee_distance,
            slow_speed,
            fast_speed,
            extra_predicate: None,
            target: None,
            flee_pos: None,
        }
    }

    /// Adds a per-candidate gate (see [`AvoidEntityPredicate`]). Checked per candidate inside the
    /// nearest-entity search (not as a whole-goal `can_start` gate), so a gated-out candidate
    /// standing closest can't hide a valid threat standing behind it.
    #[must_use]
    pub fn with_predicate(mut self, predicate: AvoidEntityPredicate) -> Self {
        self.extra_predicate = Some(predicate);
        self
    }

    fn find_threat(&self, mob: &dyn Mob) -> Option<Arc<dyn EntityBase>> {
        let entity = &mob.get_mob_entity().living_entity.entity;
        let pos = entity.pos.load();
        let world = entity.world.load();

        // The validity check runs per candidate inside the search, so a nearer but invalid threat
        // (a dead entity or a spectator) does not hide a valid one standing behind it.
        if matches!(self.flee_from, FleeSelector::Type(t) if t == &EntityType::PLAYER) {
            world
                .get_closest_player_where(pos, self.flee_distance, |player| {
                    player.living_entity.is_part_of_game()
                        && !player.is_creative()
                        && self
                            .extra_predicate
                            .as_ref()
                            .is_none_or(|p| p(player as &dyn EntityBase))
                })
                .map(|p| p as Arc<dyn EntityBase>)
        } else {
            // `get_closest_entity_where` applies the type filter and the predicate to the same
            // candidate, so the category case can leave the type filter open (`None`) and test
            // the category per candidate without changing the search's shape.
            let types: Option<[&'static EntityType; 1]> = match self.flee_from {
                FleeSelector::Type(t) => Some([t]),
                FleeSelector::Category(_) => None,
            };
            let category = match self.flee_from {
                FleeSelector::Category(c) => Some(c),
                FleeSelector::Type(_) => None,
            };

            world.get_closest_entity_where(
                pos,
                self.flee_distance,
                types.as_ref().map(|t| &t[..]),
                |entity| {
                    category.is_none_or(|c| entity.get_entity().entity_type.category.id == c.id)
                        && entity
                            .get_living_entity()
                            .is_some_and(LivingEntity::is_part_of_game)
                        && self.extra_predicate.as_ref().is_none_or(|p| p(entity))
                },
            )
        }
    }
}

impl Goal for AvoidEntityGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(target) = self.find_threat(mob) else {
            return false;
        };

        let threat_pos = target.get_entity().pos.load();
        let Some(flee_pos) =
            default_random_pos::get_pos_away(mob, HORIZONTAL_RANGE, VERTICAL_RANGE, threat_pos)
        else {
            return false;
        };

        // Give up when the escape route does not gain any distance.
        let mob_pos = mob.get_entity().pos.load();
        if threat_pos.squared_distance_to_vec(&flee_pos)
            < threat_pos.squared_distance_to_vec(&mob_pos)
        {
            return false;
        }

        self.target = Some(target);
        self.flee_pos = Some(flee_pos);
        true
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        let navigator = mob
            .get_mob_entity()
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !navigator.is_idle()
    }

    fn start(&mut self, mob: &dyn Mob) {
        if let Some(flee_pos) = self.flee_pos {
            let mob_pos = mob.get_mob_entity().living_entity.entity.pos.load();
            let mut navigator = mob
                .get_mob_entity()
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            navigator.set_progress(NavigatorGoal::new(mob_pos, flee_pos, self.slow_speed));
        }
    }

    fn tick(&mut self, mob: &dyn Mob) {
        if let Some(target) = &self.target {
            let mob_pos = mob.get_mob_entity().living_entity.entity.pos.load();
            let threat_pos = target.get_entity().pos.load();
            let dist_sq = mob_pos.squared_distance_to_vec(&threat_pos);
            let speed = if dist_sq < FAST_DISTANCE_SQ {
                self.fast_speed
            } else {
                self.slow_speed
            };
            let mut navigator = mob
                .get_mob_entity()
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            navigator.set_speed(speed);
        }
    }

    fn stop(&mut self, _mob: &dyn Mob) {
        self.target = None;
        self.flee_pos = None;
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

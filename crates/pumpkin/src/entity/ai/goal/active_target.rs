// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::{Controls, Goal, to_goal_ticks};

use crate::entity::ageable::AgeableMob;
use crate::entity::ai::goal::revenge::MobFilter;
use crate::entity::ai::goal::track_target::TrackTargetGoal;
use crate::entity::ai::target_predicate::TargetPredicate;
use crate::entity::living::LivingEntity;
use crate::entity::mob::Mob;
use crate::entity::mob::neutral::{NeutralMob, find_by_uuid};
use crate::entity::{EntityBase, mob::MobEntity};
use crate::world::World;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityType;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;
use std::sync::Arc;
use uuid::Uuid;

const DEFAULT_RECIPROCAL_CHANCE: i32 = 10;

/// Extra gate on top of the target predicate, for mobs that pick targets conditionally.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum TargetCondition {
    #[default]
    Always,
    /// Only what the mob holds a grudge against. Neutral mobs.
    AngryAt,
    /// Nothing at all in daylight. Spiders.
    NoDaylight,
    /// Nothing at all while the mob is a baby. (Polar bears hunting foxes)
    Adult,
}

impl TargetCondition {
    /// Checked once per search attempt.
    fn allows_search(self, mob: &dyn Mob) -> bool {
        match self {
            Self::NoDaylight => !mob.get_mob_entity().is_in_daylight(),
            // A calm mob matches nobody: skip the search. Grudge check first, it is lock-free.
            Self::AngryAt => mob.as_neutral().is_some_and(|neutral| {
                neutral.get_persistent_anger_target().is_some() || neutral.is_angry()
            }),
            Self::Adult => !mob.as_ageable().is_some_and(AgeableMob::is_baby),
            Self::Always => true,
        }
    }

    /// Fixed candidate the grudge points at. Replaces the area search.
    /// Universal anger has no such target and still searches.
    fn grudge_target(self, mob: &dyn Mob) -> Option<Uuid> {
        match self {
            Self::AngryAt => mob
                .as_neutral()
                .and_then(NeutralMob::get_persistent_anger_target),
            Self::Always | Self::NoDaylight | Self::Adult => None,
        }
    }

    /// Checked per candidate during the search.
    /// The grudge target is already filtered by the search.
    fn allows_target(self, mob: &dyn Mob, target: &dyn EntityBase, world: &World) -> bool {
        match self {
            Self::AngryAt => mob
                .as_neutral()
                .is_some_and(|neutral| neutral.is_angry_at(target, world)),
            Self::Always | Self::NoDaylight | Self::Adult => true,
        }
    }
}

pub struct ActiveTargetGoal {
    track_target_goal: TrackTargetGoal,
    target: Option<Arc<dyn EntityBase>>,
    reciprocal_chance: i32,
    target_type: Option<&'static EntityType>,
    target_types: Option<&'static [&'static EntityType]>,
    target_predicate: TargetPredicate,
    follow_distance_multiplier: f64,
    condition: TargetCondition,
    gate: Option<MobFilter>,
}

impl ActiveTargetGoal {
    pub fn new<F>(
        mob: &MobEntity,
        target_type: &'static EntityType,
        reciprocal_chance: i32,
        check_visibility: bool,
        check_can_navigate: bool,
        predicate: Option<F>,
    ) -> Self
    where
        F: Fn(&LivingEntity, &World) -> bool + Send + Sync + 'static,
    {
        let track_target_goal = TrackTargetGoal::new(check_visibility, check_can_navigate);
        let mut target_predicate = TargetPredicate::create_attackable();
        target_predicate.base_max_distance = mob
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE);

        if let Some(predicate) = predicate {
            target_predicate.set_predicate(predicate);
        }

        Self {
            track_target_goal,
            target: None,
            reciprocal_chance: to_goal_ticks(reciprocal_chance),
            target_type: Some(target_type),
            target_types: None,
            target_predicate,
            follow_distance_multiplier: 1.0,
            condition: TargetCondition::Always,
            gate: None,
        }
    }

    pub fn new_types<F>(
        mob: &MobEntity,
        target_types: &'static [&'static EntityType],
        reciprocal_chance: i32,
        check_visibility: bool,
        check_can_navigate: bool,
        predicate: Option<F>,
    ) -> Self
    where
        F: Fn(&LivingEntity, &World) -> bool + Send + Sync + 'static,
    {
        let track_target_goal = TrackTargetGoal::new(check_visibility, check_can_navigate);
        let mut target_predicate = TargetPredicate::create_attackable();
        target_predicate.base_max_distance = mob
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE);

        if let Some(predicate) = predicate {
            target_predicate.set_predicate(predicate);
        }

        Self {
            track_target_goal,
            target: None,
            reciprocal_chance: to_goal_ticks(reciprocal_chance),
            target_type: None,
            target_types: Some(target_types),
            target_predicate,
            follow_distance_multiplier: 1.0,
            condition: TargetCondition::Always,
            gate: None,
        }
    }

    /// Chains onto any of the constructors, including the boxed ones.
    #[must_use]
    pub fn when(mut self: Box<Self>, condition: TargetCondition) -> Box<Self> {
        self.condition = condition;
        self
    }

    /// Extra condition for starting and for continuing, e.g. an angry, unspent bee.
    #[must_use]
    pub fn gated_by(mut self: Box<Self>, gate: MobFilter) -> Box<Self> {
        self.gate = Some(gate);
        self
    }

    #[must_use]
    pub fn with_default(
        mob: &MobEntity,
        target_type: &'static EntityType,
        check_visibility: bool,
    ) -> Box<Self> {
        Self::with_default_and_memory(mob, target_type, check_visibility, 60)
    }

    #[must_use]
    pub fn with_default_and_memory(
        mob: &MobEntity,
        target_type: &'static EntityType,
        check_visibility: bool,
        unseen_memory_ticks: i32,
    ) -> Box<Self> {
        let track_target_goal = TrackTargetGoal::with_default(check_visibility);
        let track_target_goal = track_target_goal.set_unseen_memory_ticks(unseen_memory_ticks);
        let mut target_predicate = TargetPredicate::create_attackable();
        target_predicate.base_max_distance = mob
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE);

        Box::new(Self {
            track_target_goal,
            target: None,
            reciprocal_chance: to_goal_ticks(DEFAULT_RECIPROCAL_CHANCE),
            target_type: Some(target_type),
            target_types: None,
            target_predicate,
            follow_distance_multiplier: 1.0,
            condition: TargetCondition::Always,
            gate: None,
        })
    }

    /// Targets the closest entity of any type passing `predicate`, like vanilla's
    /// class-agnostic `NearestAttackableTargetGoal` (e.g. iron golems targeting
    /// every `Enemy` but creepers). All candidates are tested, so an invalid
    /// entity nearest to the mob cannot block a valid one farther away.
    pub fn predicated(
        mob: &MobEntity,
        reciprocal_chance: i32,
        check_visibility: bool,
        predicate: impl Fn(&LivingEntity, &World) -> bool + Send + Sync + 'static,
    ) -> Box<Self> {
        let track_target_goal = TrackTargetGoal::new(check_visibility, false);
        let mut target_predicate = TargetPredicate::create_attackable();
        target_predicate.base_max_distance = mob
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE);
        target_predicate.set_predicate(predicate);

        Box::new(Self {
            track_target_goal,
            target: None,
            reciprocal_chance: to_goal_ticks(reciprocal_chance),
            target_type: None,
            target_types: None,
            target_predicate,
            follow_distance_multiplier: 1.0,
            condition: TargetCondition::Always,
            gate: None,
        })
    }

    #[must_use]
    pub fn with_default_types(
        mob: &MobEntity,
        target_types: &'static [&'static EntityType],
        check_visibility: bool,
    ) -> Box<Self> {
        Self::with_default_types_and_memory(mob, target_types, check_visibility, 60)
    }

    #[must_use]
    pub fn with_default_types_and_memory(
        mob: &MobEntity,
        target_types: &'static [&'static EntityType],
        check_visibility: bool,
        unseen_memory_ticks: i32,
    ) -> Box<Self> {
        let track_target_goal = TrackTargetGoal::with_default(check_visibility);
        let track_target_goal = track_target_goal.set_unseen_memory_ticks(unseen_memory_ticks);
        let mut target_predicate = TargetPredicate::create_attackable();
        target_predicate.base_max_distance = mob
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE);

        Box::new(Self {
            track_target_goal,
            target: None,
            reciprocal_chance: to_goal_ticks(DEFAULT_RECIPROCAL_CHANCE),
            target_type: None,
            target_types: Some(target_types),
            target_predicate,
            follow_distance_multiplier: 1.0,
            condition: TargetCondition::Always,
            gate: None,
        })
    }

    /// Vanilla `PolarBearAttackPlayersGoal.getFollowDistance`: the bear tracks targets at half
    /// its `FOLLOW_RANGE` attribute (PolarBear.java:276-279).
    #[must_use]
    pub fn set_follow_distance_multiplier(mut self, multiplier: f64) -> Self {
        self.follow_distance_multiplier = multiplier;
        self.track_target_goal = self
            .track_target_goal
            .set_follow_distance_multiplier(multiplier);
        self
    }

    pub fn set_target(&mut self, target: Option<Arc<dyn EntityBase>>) {
        self.target = target;
    }

    fn find_closest_target(&mut self, mob: &dyn Mob) {
        let mob_entity = mob.get_mob_entity();
        let follow_range = mob_entity
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE)
            * self.follow_distance_multiplier;

        // Vanilla updates the target conditions with the current follow distance on every search
        self.target_predicate.base_max_distance = follow_range;

        let world = mob_entity.living_entity.entity.world.load();

        // Vanilla searches using getEyeY(), so we offset the position by the eye height
        let mut search_pos = mob_entity.living_entity.entity.pos.load();
        search_pos.y += mob_entity
            .living_entity
            .entity
            .entity_dimension
            .load()
            .eye_height as f64;

        // Vanilla evaluates the target conditions per candidate inside the search, so the result is
        // the nearest *valid* target. Testing only the nearest candidate would make a single
        // invalid entity (for example an invulnerable creative player) hide every target behind it.
        // Candidates are gathered first, sorted by distance and tested in order.
        let predicate = &self.target_predicate;
        let condition = self.condition;
        let target_types = self.target_types;
        let target_type = self.target_type;
        let sort_by_distance = |a: &Vector3<f64>, b: &Vector3<f64>| {
            a.squared_distance_to_vec(&search_pos)
                .partial_cmp(&b.squared_distance_to_vec(&search_pos))
                .unwrap()
        };

        // A fixed grudge target replaces the area search (upstream `TargetCondition::AngryAt`).
        // Same range rule as the area search: follow range from the eye. The type check covers
        // both the fork's multi-type list and the single type.
        // `None` here means "no grudge target", not "grudge target rejected": a rejected
        // grudge candidate must not fall through to the area search.
        let grudge_search = condition.grudge_target(mob).map(|uuid| {
            find_by_uuid(&world, uuid).filter(|candidate| {
                let entity = candidate.get_entity();
                let matches_type = match (target_types, target_type) {
                    (Some(target_types), _) => target_types.contains(&entity.entity_type),
                    (None, Some(target_type)) => entity.entity_type == target_type,
                    (None, None) => true,
                };
                matches_type
                    && entity.pos.load().squared_distance_to_vec(&search_pos)
                        <= follow_range * follow_range
                    && predicate.test(&world, Some(mob), candidate.as_ref())
                    && condition.allows_target(mob, candidate.as_ref(), &world)
            })
        });

        self.target = match grudge_search {
            Some(grudge) => grudge,
            None if target_types.is_none() && target_type == Some(&EntityType::PLAYER) => {
                let mut candidates = world.get_nearby_players(search_pos, follow_range);
                candidates.sort_by(|a, b| {
                    sort_by_distance(&a.get_entity().pos.load(), &b.get_entity().pos.load())
                });
                let mut result = None;
                for player in candidates {
                    if predicate.test(&world, Some(mob), player.as_ref())
                        && condition.allows_target(mob, player.as_ref(), &world)
                    {
                        result = Some(player as Arc<dyn EntityBase>);
                        break;
                    }
                }
                result
            }
            None => {
                // Vanilla `getTargetSearchArea` inflates the mob's bounding box before
                // `findTarget` queries entities in that area (`NearestAttackableTargetGoal.java:58-60,66-72`).
                let search_box = mob_entity
                    .living_entity
                    .entity
                    .bounding_box
                    .load()
                    .expand_all(follow_range);
                let mut candidates: Vec<Arc<dyn EntityBase>> = world
                    .get_all_at_box(&search_box)
                    .into_iter()
                    .filter(|entity| match (target_types, target_type) {
                        (Some(target_types), _) => {
                            target_types.contains(&entity.get_entity().entity_type)
                        }
                        (None, Some(target_type)) => entity.get_entity().entity_type == target_type,
                        // `predicated`: the target predicate alone decides.
                        (None, None) => true,
                    })
                    .collect();
                candidates.sort_by(|a, b| {
                    sort_by_distance(&a.get_entity().pos.load(), &b.get_entity().pos.load())
                });
                let mut result = None;
                for entity in candidates {
                    if predicate.test(&world, Some(mob), entity.as_ref())
                        && condition.allows_target(mob, entity.as_ref(), &world)
                    {
                        result = Some(entity);
                        break;
                    }
                }
                result
            }
        };
    }
}

impl Goal for ActiveTargetGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if self.gate.is_some_and(|gate| !gate(mob)) {
            return false;
        }
        if self.reciprocal_chance > 0
            && mob.get_random().random_range(0..self.reciprocal_chance) != 0
        {
            return false;
        }
        if !self.condition.allows_search(mob) {
            return false;
        }
        self.find_closest_target(mob);
        self.target.is_some()
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        if self.gate.is_some_and(|gate| !gate(mob)) {
            self.target = None;
            return false;
        }
        // Like vanilla TargetGoal.canContinueToUse, the condition only gates the search.
        self.track_target_goal.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        mob.set_mob_target(self.target.clone());
        self.track_target_goal.start(mob);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.track_target_goal.stop(mob);
    }

    fn controls(&self) -> Controls {
        self.track_target_goal.controls()
    }
}

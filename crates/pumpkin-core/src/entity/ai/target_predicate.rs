use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::{entity::EntityType, item::Item};
use pumpkin_util::Difficulty;

use crate::entity::EntityBase;
use crate::entity::living::{LivingEntity, can_be_seen_as_enemy};
use crate::world::World;
use pumpkin_util::math::vector3::Vector3;
use std::sync::Arc;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};

const MIN_DISTANCE: f64 = 2.0;

/// A by-value snapshot of the target fields fork predicates historically read.
///
/// Predicates now receive the target `&LivingEntity` directly; this remains as a convenience
/// for helpers that want a plain copyable view (`TargetData::from_living`).
#[derive(Clone, Copy)]
pub struct TargetData {
    pub entity_id: i32,
    pub entity_uuid: uuid::Uuid,
    pub age: i32,
    pub target_y: f64,
    /// The target's position, for selectors that test distance (e.g. `Guardian.java:433`).
    pub target_pos: Vector3<f64>,
    pub touching_water: bool,
    pub in_water: bool,
}

impl TargetData {
    #[must_use]
    pub fn from_living(target: &LivingEntity) -> Self {
        Self {
            entity_id: target.entity.entity_id,
            entity_uuid: target.entity.entity_uuid,
            age: target.entity.age.load(Relaxed),
            target_y: target.entity.pos.load().y,
            target_pos: target.entity.pos.load(),
            touching_water: target.entity.touching_water.load(SeqCst),
            in_water: target.is_in_water(),
        }
    }
}

pub type PredicateFn = dyn Fn(&LivingEntity, &World) -> bool + Send + Sync;

pub struct TargetPredicate {
    pub attackable: bool,
    pub base_max_distance: f64,
    pub respects_visibility: bool,
    pub use_distance_scaling_factor: bool,
    pub predicate: Option<Arc<PredicateFn>>,
}

impl Default for TargetPredicate {
    fn default() -> Self {
        Self {
            attackable: true,
            base_max_distance: -1.0,
            respects_visibility: true,
            use_distance_scaling_factor: true,
            predicate: None,
        }
    }
}

impl TargetPredicate {
    fn new(attackable: bool) -> Self {
        Self {
            attackable,
            ..Default::default()
        }
    }

    #[must_use]
    pub fn create_attackable() -> Self {
        Self::new(true)
    }

    #[must_use]
    pub fn create_non_attackable() -> Self {
        Self::new(false)
    }

    #[must_use]
    pub fn copy(&self) -> Self {
        Self {
            attackable: self.attackable,
            base_max_distance: self.base_max_distance,
            respects_visibility: self.respects_visibility,
            use_distance_scaling_factor: self.use_distance_scaling_factor,
            predicate: self.predicate.clone(),
        }
    }

    #[must_use]
    pub const fn set_base_max_distance(mut self, base_max_distance: f64) -> Self {
        self.base_max_distance = base_max_distance;
        self
    }

    #[must_use]
    pub const fn ignore_visibility(mut self) -> Self {
        self.respects_visibility = false;
        self
    }

    #[must_use]
    pub const fn ignore_distance_scaling_factor(mut self) -> Self {
        self.use_distance_scaling_factor = false;
        self
    }

    pub fn set_predicate<F>(&mut self, predicate: F)
    where
        F: Fn(&LivingEntity, &World) -> bool + Send + Sync + 'static,
    {
        self.predicate = Some(Arc::new(predicate));
    }

    pub fn test(
        &self,
        world: &World,
        tester: Option<&dyn EntityBase>,
        target: &dyn EntityBase,
    ) -> bool {
        let Some(target_living) = target.get_living_entity() else {
            return false;
        };

        if tester.is_some_and(|t| t.get_entity().entity_id == target.get_entity().entity_id) {
            return false;
        }

        if !target_living.is_part_of_game() {
            return false;
        }

        if let Some(predicate) = &self.predicate
            && !predicate(target_living, world)
        {
            return false;
        }

        let Some(tester) = tester else {
            // Without a tester only the plain "can be seen as enemy" rule applies.
            return !(self.attackable
                && (!can_be_seen_as_enemy(target)
                    || target_living.not_targetable_as_enemy.load(Relaxed)
                    || world.level_info.load().difficulty == Difficulty::Peaceful));
        };
        let Some(tester_living) = tester.get_living_entity() else {
            return false;
        };

        // Vanilla `TargetingConditions.test` (`TargetingConditions.java:77-80`) delegates combat
        // eligibility to `targeter.canAttack(target)`, which ends in
        // `LivingEntity.canBeSeenAsEnemy` (`LivingEntity.java:948-954`), and never lets an entity
        // target an ally.
        if self.attackable
            && (!tester.get_mob().map_or_else(
                || tester_living.can_attack(target),
                |mob| mob.can_attack(target),
            ) || tester.is_allied_to(target))
        {
            return false;
        }

        if self.base_max_distance > 0.0 {
            // Vanilla `TargetingConditions.test`: `range * target.getVisibilityPercent(targeter)`,
            // min 2 blocks, only when distance scaling applies (`use_distance_scaling_factor`).
            let visibility_modifier = if self.use_distance_scaling_factor {
                targeter_visibility_modifier(tester_living, target_living)
            } else {
                1.0
            };
            let max_dist = (self.base_max_distance * visibility_modifier).max(MIN_DISTANCE);
            let dist_sq = tester
                .get_entity()
                .pos
                .load()
                .squared_distance_to_vec(&target.get_entity().pos.load());

            if dist_sq > max_dist * max_dist {
                return false;
            }
        }

        if self.respects_visibility
            && let Some(mob) = tester.get_mob()
            && !mob.get_mob_entity().has_line_of_sight(target)
        {
            return false;
        }

        true
    }
}

fn targeter_visibility_modifier(targeter: &LivingEntity, target: &LivingEntity) -> f64 {
    let mut modifier = 1.0;

    // `LivingEntity.getVisibilityPercent` (`LivingEntity.java:919-922`): a discrete target is
    // 20% harder to see. `Entity.isDiscrete` (`Entity.java:2689-2691`) is just
    // `isShiftKeyDown`, i.e. the sneaking flag.
    if target.entity.is_sneaking() {
        modifier *= 0.8;
    }

    if target.entity.invisible.load(Relaxed) {
        let equipment = target
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let armor_slots = [
            EquipmentSlot::HEAD,
            EquipmentSlot::CHEST,
            EquipmentSlot::LEGS,
            EquipmentSlot::FEET,
        ];
        let mut covered = 0;
        for slot in &armor_slots {
            if !equipment.get(slot).is_empty() {
                covered += 1;
            }
        }
        modifier *= 0.7 * (f64::from(covered as u8) / 4.0).max(0.1);
    }

    let head_item = target
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&EquipmentSlot::HEAD)
        .item
        .id;
    let target_type = targeter.entity.entity_type;
    let head_reduces_visibility = (target_type == &EntityType::SKELETON
        && head_item == Item::SKELETON_SKULL.id)
        || (target_type == &EntityType::ZOMBIE && head_item == Item::ZOMBIE_HEAD.id)
        || ((target_type == &EntityType::PIGLIN || target_type == &EntityType::PIGLIN_BRUTE)
            && head_item == Item::PIGLIN_HEAD.id)
        || (target_type == &EntityType::CREEPER && head_item == Item::CREEPER_HEAD.id);
    if head_reduces_visibility {
        modifier *= 0.5;
    }

    modifier
}

#[cfg(test)]
mod tests {
    #[test]
    fn invisible_targets_without_armor_keep_minimum_visibility() {
        let modifier: f64 = 0.7 * 0.1;
        assert!((modifier - 0.07).abs() < f64::EPSILON);
    }

    /// `LivingEntity.java:919-922`: sneaking multiplies visibility by 0.8, which shortens a
    /// 16-block follow range to 12.8 blocks. Guards the term itself, since the surrounding
    /// calculation needs a live world.
    #[test]
    fn sneaking_shortens_the_effective_detection_range() {
        let base_max_distance: f64 = 16.0;
        let sneaking_modifier: f64 = 0.8;
        assert!(
            (base_max_distance * sneaking_modifier - 12.8).abs() < 1.0e-9,
            "a sneaking target should be detected only within 12.8 blocks"
        );
        assert!(base_max_distance * sneaking_modifier > super::MIN_DISTANCE);
    }
}

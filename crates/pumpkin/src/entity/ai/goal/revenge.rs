use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use super::{Controls, Goal};
use crate::entity::EntityBase;
use crate::entity::ai::goal::track_target::TrackTargetGoal;
use crate::entity::ai::target_predicate::TargetPredicate;
use crate::entity::mob::Mob;
use crate::entity::passive::panda::PandaEntity;
use crate::entity::predicate::EntityPredicate;
use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityType;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_util::math::boundingbox::BoundingBox;

/// Stands in for vanilla's `Class` arguments; a function pointer also covers whole hierarchies,
/// like every raider.
pub type EntityTypeFilter = fn(&'static EntityType) -> bool;

/// `HurtByTargetGoal.ALERT_RANGE_Y`.
const ALERT_RANGE_Y: f64 = 10.0;

/// Vanilla `Raider.class` membership check, approximated via the `#minecraft:raiders` tag
/// (Witch, Pillager, Vindicator, Evoker, Illusioner, Ravager, Ravager rider Pillager, etc.).
#[must_use]
pub fn is_raider(entity_type: &EntityType) -> bool {
    entity_type.has_tag(&tag::EntityType::MINECRAFT_RAIDERS)
}

pub struct RevengeGoal {
    track_target_goal: TrackTargetGoal,
    target: Option<Arc<dyn EntityBase>>,
    last_attacked_time: i32,
    target_predicate: TargetPredicate,
    /// Vanilla `HurtByTargetGoal`'s `toIgnoreDamage`: an attacker of these types is ignored
    /// entirely.
    ignore_damage_from: Option<EntityTypeFilter>,
    /// Vanilla `PolarBear.PolarBearHurtByTargetGoal::alertOther` override: only alert nearby
    /// same-species mobs that aren't babies (`PolarBear.java:296-301`).
    alert_only_adults: bool,
    /// Vanilla `PolarBear.PolarBearHurtByTargetGoal` never calls `setAlertOthers()`; its
    /// `start()` override calls `alertOthers()` only when the hurt bear is a baby
    /// (`PolarBear.java:284-291`). When set, gates the opt-in alert loop below on that condition.
    alert_only_when_self_is_baby: bool,
    /// Vanilla `HurtByTargetGoal.setAlertOthers` (`HurtByTargetGoal.java:53-57`) is opt-in.
    alert_others: bool,
    /// `PandaHurtByTargetGoal.alertOther` (`Panda.java:868-871`) only alerts aggressive pandas.
    alert_only_aggressive: bool,
}

impl RevengeGoal {
    #[must_use]
    pub fn new(check_visibility: bool) -> Self {
        let target_predicate = TargetPredicate::create_attackable()
            .ignore_visibility()
            .ignore_distance_scaling_factor();
        Self {
            track_target_goal: TrackTargetGoal::with_default(check_visibility),
            target: None,
            last_attacked_time: 0,
            target_predicate,
            ignore_damage_from: None,
            alert_only_adults: false,
            alert_only_when_self_is_baby: false,
            alert_others: false,
            alert_only_aggressive: false,
        }
    }

    /// Never fight back against attackers accepted by `filter`, e.g. a shulker against other
    /// shulkers (`Shulker.java`).
    #[must_use]
    pub const fn ignoring(mut self, filter: EntityTypeFilter) -> Self {
        self.ignore_damage_from = Some(filter);
        self
    }

    /// `HurtByTargetGoal(this, Raider.class)`: raid-mates don't retaliate against friendly fire
    /// from other raiders. Used by Vex (`Vex.java:93`) and Witch (`Witch.java:72`).
    #[must_use]
    pub const fn exclude_raiders(self) -> Self {
        self.ignoring(is_raider)
    }

    #[must_use]
    pub const fn alert_only_adults(mut self) -> Self {
        self.alert_only_adults = true;
        self
    }

    #[must_use]
    pub const fn alert_only_when_self_is_baby(mut self) -> Self {
        self.alert_only_when_self_is_baby = true;
        self
    }

    /// Mirrors `HurtByTargetGoal.setAlertOthers` (`HurtByTargetGoal.java:53-57`); callers opt into
    /// the `alertOthers` loop from `HurtByTargetGoal.start` (`HurtByTargetGoal.java:60-70`).
    #[must_use]
    pub const fn alert_others(mut self) -> Self {
        self.alert_others = true;
        self
    }

    /// Mirrors Panda's `alertOther` species filter (`Panda.java:868-871`).
    #[must_use]
    pub const fn alert_only_aggressive(mut self) -> Self {
        self.alert_only_aggressive = true;
        self
    }

    /// `HurtByTargetGoal.alertOthers` (`HurtByTargetGoal.java:72-111`): wakes up nearby mobs of
    /// the same kind.
    fn alert_nearby(&self, mob: &dyn Mob, attacker: &Arc<dyn EntityBase>) {
        let mob_entity = mob.get_mob_entity();
        let entity = &mob_entity.living_entity.entity;
        let within = mob_entity
            .living_entity
            .get_attribute_value(&Attributes::FOLLOW_RANGE);

        let world = entity.world.load();
        // Anchored on a unit cube at the mob's feet, so a wide hitbox does not widen the call.
        let pos = entity.pos.load();
        let search_box =
            BoundingBox::new(pos, pos.add_raw(1.0, 1.0, 1.0)).expand(within, ALERT_RANGE_Y, within);

        for other in world.get_entities_at_box(&search_box) {
            let other_entity = other.get_entity();
            if other_entity.entity_id == entity.entity_id
                || other_entity.entity_type != entity.entity_type
                || !EntityPredicate::ExceptSpectator.test(other_entity)
            {
                continue;
            }
            let Some(other_mob) = other.get_mob() else {
                continue;
            };
            if other_mob.get_mob_entity().get_target().is_some() {
                continue;
            }
            // Two `TamableAnimal`s must share their owner; an untamed one has none.
            if (mob.is_tamed() || other_mob.is_tamed())
                && mob.get_owner_uuid() != other_mob.get_owner_uuid()
            {
                continue;
            }
            if other.is_allied_to(attacker.as_ref()) {
                continue;
            }
            let other_is_aggressive = other
                .cast_any()
                .downcast_ref::<PandaEntity>()
                .is_some_and(PandaEntity::is_aggressive_gene);
            if !should_alert_other(
                self.alert_others,
                self.alert_only_aggressive,
                other_is_aggressive,
            ) {
                continue;
            }
            if self.alert_only_adults && other_entity.age.load(Relaxed) < 0 {
                continue;
            }
            other_mob.set_mob_target(Some(attacker.clone()));
        }
    }
}

const fn should_alert_other(
    alert_others: bool,
    alert_only_aggressive: bool,
    other_is_aggressive: bool,
) -> bool {
    // `HurtByTargetGoal.start` enters `alertOthers` only when `alertSameType` is set
    // (`HurtByTargetGoal.java:60-67`).
    alert_others && (!alert_only_aggressive || other_is_aggressive)
}

impl Goal for RevengeGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let mob_entity = mob.get_mob_entity();
        let living = &mob_entity.living_entity;

        // `LivingEntity.getLastHurtByMobTimestamp` supplies this revenge-goal timestamp
        // (`LivingEntity.java:629-631`).
        let attacked_time = living.get_last_hurt_by_mob_timestamp();
        if attacked_time == self.last_attacked_time {
            return false;
        }

        let attacker_id = living.last_attacker_id.load(Relaxed);
        if attacker_id == 0 {
            return false;
        }

        let world = living.entity.world.load();
        let Some(attacker) = world.get_entity_by_id(attacker_id) else {
            return false;
        };

        // Universal anger is handled by its own goal instead.
        if attacker.get_entity().entity_type == &EntityType::PLAYER
            && world.level_info.load().game_rules.universal_anger
        {
            return false;
        }

        if self
            .ignore_damage_from
            .is_some_and(|filter| filter(attacker.get_entity().entity_type))
        {
            return false;
        }

        // Vanilla `TamableAnimal::canAttack` unconditionally excludes the mob's own owner
        // from any attack target, regardless of which targeting goal found them. Other
        // ownable mobs, like a llama, do fight back.
        if mob.is_tamed() && mob.get_owner_uuid() == Some(attacker.get_entity().entity_uuid) {
            return false;
        }

        // `TargetGoal.canAttack` runs `TargetingConditions.test`, whose combat branch
        // (`TargetingConditions.java:78`) consults `targeter.canAttack(target)`. This is what
        // stops a player-created iron golem from retaliating against the player who punched it.
        if !self
            .track_target_goal
            .can_track(mob, Some(attacker.as_ref()), &self.target_predicate)
        {
            return false;
        }

        self.target = Some(attacker);
        true
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.track_target_goal.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        mob.set_mob_target(self.target.clone());

        let mob_entity = mob.get_mob_entity();
        self.track_target_goal
            .set_target_mob(mob_entity.get_target());
        self.last_attacked_time = mob_entity.living_entity.get_last_hurt_by_mob_timestamp();
        self.track_target_goal.max_time_without_visibility = 300;

        // A hurt bear alerts others only as a baby, see `alert_only_when_self_is_baby`.
        let may_alert =
            !self.alert_only_when_self_is_baby || mob.get_entity().age.load(Relaxed) < 0;
        if self.alert_others
            && may_alert
            && let Some(attacker) = self.target.as_ref()
        {
            self.alert_nearby(mob, attacker);
        }

        self.track_target_goal.start(mob);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.target = None;
        self.track_target_goal.stop(mob);
    }

    fn controls(&self) -> Controls {
        self.track_target_goal.controls()
    }
}

#[cfg(test)]
mod tests {
    use super::{is_raider, should_alert_other};
    use pumpkin_data::entity::EntityType;

    #[test]
    fn raid_mates_are_raiders() {
        assert!(is_raider(&EntityType::WITCH));
        assert!(is_raider(&EntityType::PILLAGER));
        assert!(is_raider(&EntityType::EVOKER));
        assert!(is_raider(&EntityType::RAVAGER));
        assert!(is_raider(&EntityType::VINDICATOR));
        assert!(is_raider(&EntityType::ILLUSIONER));
    }

    #[test]
    fn non_raiders_are_not_raiders() {
        // Vex is a raid participant but not tagged `#minecraft:raiders` in vanilla data,
        // matching `Vex` not extending `Raider` (it implements `OwnableEntity` instead).
        assert!(!is_raider(&EntityType::VEX));
        assert!(!is_raider(&EntityType::ZOMBIE));
        assert!(!is_raider(&EntityType::PLAYER));
    }

    #[test]
    // `setAlertOthers` is opt-in before `HurtByTargetGoal.start` invokes `alertOthers`
    // (`HurtByTargetGoal.java:53-67`).
    fn alert_others_is_opt_in() {
        assert!(!should_alert_other(false, false, true));
        assert!(should_alert_other(true, false, false));
        assert!(should_alert_other(true, true, true));
        assert!(!should_alert_other(true, true, false));
    }
}

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityType;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tracked_data;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::boundingbox::EntityDimensions;

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::goal::{
        active_target::ActiveTargetGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, melee_attack::MeleeAttackGoal, revenge::RevengeGoal,
        swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity, hoglin_gore},
};
use crate::world::World;

/// `Zoglin#finalizeSpawn`: a fifth of newly spawned zoglins are babies.
const BABY_SPAWN_CHANCE: f32 = 0.2;
/// `Zoglin#BABY_ATTACK_DAMAGE`, applied by `Zoglin#setBaby`.
const BABY_ATTACK_DAMAGE: f64 = 0.5;

pub struct ZoglinEntity {
    pub mob_entity: MobEntity,
    pub is_baby: AtomicBool,
}

impl ZoglinEntity {
    pub const XP_REWARD: u32 = 5;

    pub const BABY_DIMENSIONS: EntityDimensions = EntityDimensions {
        width: 0.75,
        height: 0.85,
        eye_height: 0.625,
        fixed: false,
    };

    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let zoglin = Self {
            mob_entity,
            is_baby: AtomicBool::new(false),
        };
        let mob_arc = Arc::new(zoglin);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let mut goal_selector = mob_arc
                .mob_entity
                .goals_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(4, Box::new(MeleeAttackGoal::new(1.0, true)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let mut target_selector = mob_arc
                .mob_entity
                .target_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Vanilla `Zoglin.hurtServer` retargets the attacker (`setAttackTarget`).
            target_selector.add_goal(1, Box::new(RevengeGoal::new(true)));
            target_selector.add_goal(
                2,
                ActiveTargetGoal::with_default(&mob_arc.mob_entity, &EntityType::PLAYER, true),
            );
        };

        mob_arc
    }

    #[must_use]
    pub fn is_baby(&self) -> bool {
        self.is_baby.load(Ordering::Relaxed)
    }

    /// Vanilla `Zoglin.setBaby`; growing up keeps the lowered attack damage, as in vanilla.
    /// Setting the state a zoglin already has is a no-op.
    pub fn set_baby(&self, baby: bool) {
        if self.is_baby() == baby {
            return;
        }
        self.mob_entity
            .set_baby_flag(&self.is_baby, tracked_data::zoglin::DATA_BABY_ID, baby);
        let living = &self.mob_entity.living_entity;
        living.entity.entity_dimension.store(if baby {
            Self::BABY_DIMENSIONS
        } else {
            Entity::type_dimensions(living.entity.entity_type)
        });
        if baby {
            living.set_attribute_base(&Attributes::ATTACK_DAMAGE, BABY_ATTACK_DAMAGE);
        }
    }
}

impl NBTStorage for ZoglinEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("IsBaby", self.is_baby());
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.set_baby(nbt.get_bool("IsBaby").unwrap_or(false));
    }
}

impl Mob for ZoglinEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn finalize_spawn(
        &self,
        _world: &Arc<World>,
        group_data: Option<crate::entity::mob::spawn::SpawnGroupData>,
    ) -> Option<crate::entity::mob::spawn::SpawnGroupData> {
        if rand::random::<f32>() < BABY_SPAWN_CHANCE {
            self.set_baby(true);
        }
        self.mob_entity.finalize_spawn_base();
        group_data
    }

    fn spawn_as_baby(&self) -> bool {
        self.set_baby(true);
        true
    }

    fn mob_init_data_tracker(&self) {
        if self.is_baby() {
            self.mob_entity
                .living_entity
                .entity
                .set_synced_data(tracked_data::zoglin::BABY_ID, true);
        }
    }

    /// Vanilla `Zoglin.doHurtTarget`.
    fn try_attack(&self, target: &dyn EntityBase) -> bool {
        if target.get_living_entity().is_none() {
            return false;
        }
        let entity = &self.mob_entity.living_entity.entity;
        entity.world.load().play_sound(
            Sound::EntityZoglinAttack,
            SoundCategory::Hostile,
            &entity.pos.load(),
        );
        hoglin_gore::try_gore_attack(&self.mob_entity, self.is_baby(), target)
    }
}

#[cfg(test)]
mod tests {
    use super::{BABY_ATTACK_DAMAGE, BABY_SPAWN_CHANCE};
    use pumpkin_data::attributes::Attributes;
    use pumpkin_data::entity::EntityType;

    #[test]
    fn matches_vanilla_zoglin_constants() {
        assert!((BABY_SPAWN_CHANCE - 0.2).abs() < f32::EPSILON);
        assert!((BABY_ATTACK_DAMAGE - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn adult_attack_damage_comes_from_the_generated_attribute_table() {
        let adult = EntityType::ZOGLIN
            .attributes
            .iter()
            .find(|(attribute, _)| attribute.id == Attributes::ATTACK_DAMAGE.id)
            .expect("zoglin has an attack damage attribute")
            .1;
        assert!((adult - 6.0).abs() < f64::EPSILON);
        assert!(adult > BABY_ATTACK_DAMAGE);
    }
}

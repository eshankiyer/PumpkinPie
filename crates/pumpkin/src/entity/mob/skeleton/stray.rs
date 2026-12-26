use std::sync::Arc;

use pumpkin_data::sound::Sound;

use crate::entity::{
    Entity, NBTStorage,
    mob::{Mob, MobEntity, skeleton::SkeletonEntityBase},
};

pub struct StraySkeletonEntity {
    entity: Arc<SkeletonEntityBase>,
}

impl StraySkeletonEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let entity = SkeletonEntityBase::new(entity);
        let stray = Self { entity };
        Arc::new(stray)
    }
}

impl NBTStorage for StraySkeletonEntity {}

impl Mob for StraySkeletonEntity {
    /// Vanilla `getPreferredWeaponType` (`AbstractSkeleton.java:187-189`).
    fn get_preferred_weapon_type(&self) -> Option<&'static pumpkin_data::tag::Tag> {
        Some(&pumpkin_data::tag::Item::MINECRAFT_SKELETON_PREFERRED_WEAPONS)
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.entity.mob_entity
    }

    /// `Stray.getStepSound` returns the stray step event.
    /// Vanilla: `Stray.java:55-57` (emitted by `AbstractSkeleton.playStepSound`,
    /// `AbstractSkeleton.java:94-98`).
    fn get_step_sound(&self) -> Option<Sound> {
        Some(Sound::EntityStrayStep)
    }

    fn pre_ai_tick(&self) {
        self.entity.reassess_weapon_goal(self);
    }
}

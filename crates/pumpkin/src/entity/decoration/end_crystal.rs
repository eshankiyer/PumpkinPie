use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam::atomic::AtomicCell;

use crate::entity::{Entity, EntityBase, NBTStorage, living::LivingEntity};
use pumpkin_data::damage::DamageType;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_protocol::java::client::play::Metadata;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

pub struct EndCrystalEntity {
    entity: Entity,
    beam_target: AtomicCell<Option<BlockPos>>,
    show_bottom: AtomicBool,
}

impl EndCrystalEntity {
    #[must_use]
    pub const fn new(entity: Entity) -> Self {
        Self {
            entity,
            beam_target: AtomicCell::new(None),
            show_bottom: AtomicBool::new(true),
        }
    }

    /// Vanilla `EndCrystal.setBeamTarget` (`EndCrystal.java:124-126`).
    pub fn set_beam_target(&self, target: Option<BlockPos>) {
        self.beam_target.store(target);
        self.entity.send_meta_data(
            &[Metadata::new(
                pumpkin_data::tracked_data::end_crystal::DATA_BEAM_TARGET,
                target,
            )],
            None,
        );
    }

    /// Vanilla `EndCrystal.getBeamTarget` (`EndCrystal.java:128-130`).
    #[must_use]
    pub fn get_beam_target(&self) -> Option<BlockPos> {
        self.beam_target.load()
    }

    /// Alias of [`Self::get_beam_target`].
    #[must_use]
    pub fn beam_target(&self) -> Option<BlockPos> {
        self.get_beam_target()
    }

    /// Vanilla `EndCrystal.setShowBottom` (`EndCrystal.java:132-134`).
    pub fn set_show_bottom(&self, show_bottom: bool) {
        self.show_bottom.store(show_bottom, Ordering::Relaxed);
        self.entity.send_meta_data(
            &[Metadata::new(
                pumpkin_data::tracked_data::end_crystal::SHOW_BOTTOM,
                show_bottom,
            )],
            None,
        );
    }

    /// Vanilla `EndCrystal.showsBottom` (`EndCrystal.java:136-138`).
    #[must_use]
    pub fn shows_bottom(&self) -> bool {
        self.show_bottom.load(Ordering::Relaxed)
    }

    /// Alias of [`Self::shows_bottom`].
    #[must_use]
    pub fn show_bottom(&self) -> bool {
        self.shows_bottom()
    }

    /// Sets the entity-level `Invulnerable` flag (vanilla `Entity.setInvulnerable`), which
    /// `EndCrystal.hurtServer` honours through `isInvulnerableToBase`.
    pub fn set_invulnerable(&self, invulnerable: bool) {
        self.entity.set_invulnerable(invulnerable);
    }

    #[must_use]
    pub fn is_invulnerable(&self) -> bool {
        self.entity.invulnerable.load(Ordering::Relaxed)
    }

    /// Vanilla `EndCrystal.getPickResult` (`EndCrystal.java:145-148`).
    #[must_use]
    pub const fn get_pick_result() -> ItemStack {
        ItemStack::static_new_java(1, &pumpkin_data::item::Item::END_CRYSTAL)
    }
}

impl NBTStorage for EndCrystalEntity {}

impl EntityBase for EndCrystalEntity {
    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn is_pickable(&self) -> bool {
        true
    }

    /// Vanilla `EndCrystal.hurtServer` (`EndCrystal.java:89-108`).
    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        if self.entity.is_invulnerable_to(&damage_type) {
            return false;
        }

        if source.is_some_and(|source| {
            source.get_entity().entity_type == &pumpkin_data::entity::EntityType::ENDER_DRAGON
        }) {
            return false;
        }

        if self.entity.is_removed() {
            return true;
        }

        self.entity.remove();
        let world = self.entity.world.load();
        if !is_explosion_damage(&damage_type) {
            let pos = self.entity.pos.load();
            world.explode(pos, 6.0, crate::world::ExplosionInteraction::Block);
        }

        if let Some(ref fight_mutex) = world.dragon_fight {
            crate::world::dragon_fight::DragonFight::report_crystal_destroyed(
                fight_mutex,
                &world,
                self.entity.entity_uuid,
            );
        }

        true
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

const fn is_explosion_damage(damage_type: &DamageType) -> bool {
    damage_type.id == DamageType::FIREWORKS.id
        || damage_type.id == DamageType::EXPLOSION.id
        || damage_type.id == DamageType::PLAYER_EXPLOSION.id
        || damage_type.id == DamageType::BAD_RESPAWN_POINT.id
}

#[cfg(test)]
mod tests {
    use super::is_explosion_damage;
    use pumpkin_data::damage::DamageType;

    #[test]
    fn all_vanilla_explosion_sources_are_recognized() {
        assert!(is_explosion_damage(&DamageType::FIREWORKS));
        assert!(is_explosion_damage(&DamageType::EXPLOSION));
        assert!(is_explosion_damage(&DamageType::PLAYER_EXPLOSION));
        assert!(is_explosion_damage(&DamageType::BAD_RESPAWN_POINT));
        assert!(!is_explosion_damage(&DamageType::MAGIC));
    }
}

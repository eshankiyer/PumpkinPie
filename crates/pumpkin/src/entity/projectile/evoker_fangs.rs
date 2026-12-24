use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};

use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::{EntityStatus, EntityType};
use pumpkin_util::math::vector3::Vector3;

use crate::entity::ai::goal::track_target::TrackTargetGoal;
use crate::entity::{Entity, EntityBase, NBTStorage};
use crate::server::Server;
use crate::world::World;

/// Vanilla: `EvokerFangs`. A short-lived hazard that telegraphs for `warmup_delay_ticks`, then
/// bites once and lingers briefly before despawning.
pub struct EvokerFangsEntity {
    pub entity: Entity,
    warmup_delay_ticks: AtomicI32,
    life_ticks: AtomicI32,
    sent_spike_event: AtomicBool,
    owner_id: Option<i32>,
}

impl EvokerFangsEntity {
    /// The entity id of the evoker that cast the fangs.
    #[must_use]
    pub const fn owner_id(&self) -> Option<i32> {
        self.owner_id
    }

    /// Used when restoring from disk or `/summon`, where there is no casting owner.
    pub const fn orphan(entity: Entity) -> Self {
        Self {
            entity,
            warmup_delay_ticks: AtomicI32::new(0),
            life_ticks: AtomicI32::new(22),
            sent_spike_event: AtomicBool::new(false),
            owner_id: None,
        }
    }

    /// Vanilla: `EvokerFangs(Level, double, double, double, float, int, LivingEntity)`.
    /// `yaw_radians` matches the angle vanilla passes in (it stores yaw in degrees internally).
    pub fn new_spell(
        world: &Arc<World>,
        pos: Vector3<f64>,
        yaw_radians: f32,
        warmup_delay_ticks: i32,
        owner: &Entity,
    ) -> Self {
        let entity = Entity::new(world.clone(), pos, &EntityType::EVOKER_FANGS);
        entity.set_rotation(yaw_radians.to_degrees(), 0.0);
        Self {
            entity,
            warmup_delay_ticks: AtomicI32::new(warmup_delay_ticks),
            life_ticks: AtomicI32::new(22),
            sent_spike_event: AtomicBool::new(false),
            owner_id: Some(owner.entity_id),
        }
    }

    /// Constructor used by `EvokerEntity`'s fang volleys: the entity is built by the
    /// caller, `yaw_radians` matches vanilla's constructor argument.
    #[must_use]
    pub fn new(
        entity: Entity,
        warmup_delay_ticks: u32,
        yaw_radians: f32,
        owner_id: Option<i32>,
    ) -> Self {
        entity.set_rotation(yaw_radians.to_degrees(), 0.0);
        Self {
            entity,
            warmup_delay_ticks: AtomicI32::new(warmup_delay_ticks as i32),
            life_ticks: AtomicI32::new(22),
            sent_spike_event: AtomicBool::new(false),
            owner_id,
        }
    }

    fn bite_nearby(&self, caller: &dyn EntityBase) {
        let world = self.entity.world.load();
        let bb = self.entity.bounding_box.load().expand(0.2, 0.0, 0.2);
        let owner = self.owner_id.and_then(|id| world.get_entity_by_id(id));

        for candidate in world.get_all_at_box(&bb) {
            let target_entity = candidate.get_entity();
            if candidate.get_living_entity().is_none()
                || !target_entity.is_alive()
                || target_entity.invulnerable.load(Relaxed)
                || Some(target_entity.entity_id) == self.owner_id
            {
                continue;
            }

            // `EvokerFangs.dealDamageTo` (`EvokerFangs.java:111`): `currentOwner.isAlliedTo(entity)`.
            if let Some(owner) = &owner
                && TrackTargetGoal::entities_allied(owner.as_ref(), candidate.as_ref())
            {
                continue;
            }
            let damage_type = if owner.is_some() {
                DamageType::INDIRECT_MAGIC
            } else {
                DamageType::MAGIC
            };
            // `indirectMagic(this, owner)`: the fangs are the direct entity (`source`), the
            // evoker the causing one (`cause`); ownerless fangs deal plain `magic()`, which
            // carries no entity.
            let (direct, causing) = owner
                .as_deref()
                .map_or((None, None), |owner| (Some(caller), Some(owner)));
            candidate.damage_with_context(
                candidate.as_ref(),
                6.0,
                damage_type,
                None,
                direct,
                causing,
            );
        }
    }
}

impl NBTStorage for EvokerFangsEntity {
    /// Vanilla `EvokerFangs.addAdditionalSaveData` persists only the warmup counter.
    fn write_nbt(&self, nbt: &mut pumpkin_nbt::compound::NbtCompound) {
        nbt.put_int("Warmup", self.warmup_delay_ticks.load(Relaxed));
    }

    fn read_nbt_non_mut(&self, nbt: &pumpkin_nbt::compound::NbtCompound) {
        if let Some(warmup) = nbt.get_int("Warmup") {
            self.warmup_delay_ticks.store(warmup, Relaxed);
        }
    }
}

impl EntityBase for EvokerFangsEntity {
    fn tick(&self, caller: &dyn EntityBase, _server: &Server) {
        let warmup = self.warmup_delay_ticks.fetch_sub(1, Relaxed) - 1;
        if warmup < 0 {
            // Vanilla: `ATTACK_TRIGGER_TICKS = 14` client-side counts down from `lifeTicks`
            // after the spike starts; server damage instead fires 8 ticks after warmup ends.
            if warmup == -8 {
                self.bite_nearby(caller);
            }

            if !self.sent_spike_event.swap(true, Relaxed) {
                self.entity.world.load().send_entity_status(
                    &self.entity,
                    EntityStatus::StartAttacking,
                    None,
                );
            }

            if self.life_ticks.fetch_sub(1, Relaxed) - 1 < 0 {
                self.entity.remove();
            }
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

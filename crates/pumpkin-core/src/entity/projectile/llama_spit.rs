use std::sync::atomic::{AtomicBool, Ordering};

use pumpkin_data::damage::DamageType;
use pumpkin_util::math::vector3::Vector3;

use crate::{
    entity::{
        Entity, EntityBase, NBTStorage,
        living::LivingEntity,
        projectile::{ProjectileHit, ThrownItemEntity},
    },
    server::Server,
};

/// `LlamaSpit.getDefaultGravity` (`LlamaSpit.java:37-40`).
pub const LLAMA_SPIT_GRAVITY: f64 = 0.06;

/// A llama's ranged spit attack. `LlamaSpit.java`.
pub struct LlamaSpitEntity {
    pub thrown: ThrownItemEntity,
}

impl LlamaSpitEntity {
    /// Bare constructor for generic entity-type lookup (`entity::type::from_type`), with no
    /// owner (`LlamaSpit(EntityType, Level)`, `LlamaSpit.java:23-25`).
    #[must_use]
    pub const fn new(entity: Entity) -> Self {
        let thrown = ThrownItemEntity {
            entity,
            owner_id: None,
            collides_with_projectiles: false,
            has_hit: AtomicBool::new(false),
            gravity: LLAMA_SPIT_GRAVITY,
        };

        Self { thrown }
    }

    /// `LlamaSpit(Level, Llama)` (`LlamaSpit.java:27-35`): the spit spawns beside the
    /// shooter's mouth, offset by `(bbWidth + 1) * 0.5` along its body yaw, at eye height - 0.1.
    #[must_use]
    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        let owner_pos = shooter.pos.load();
        let body_yaw_rad = f64::from(shooter.body_yaw.load()).to_radians();
        let bb_width = f64::from(shooter.entity_dimension.load().width);
        let offset = f64::midpoint(bb_width, 1.0);
        let x = owner_pos.x - offset * body_yaw_rad.sin();
        let y = owner_pos.y + shooter.get_eye_height() - 0.1;
        let z = owner_pos.z + offset * body_yaw_rad.cos();
        entity.pos.store(Vector3::new(x, y, z));
        // `Projectile.getAddEntityPacket` (`Projectile.java:346-349`): the spawn packet's
        // generic "data" int carries the owner's entity id.
        entity.data.store(shooter.entity_id, Ordering::Relaxed);

        let thrown = ThrownItemEntity {
            entity,
            owner_id: Some(shooter.entity_id),
            collides_with_projectiles: false,
            has_hit: AtomicBool::new(false),
            gravity: LLAMA_SPIT_GRAVITY,
        };

        Self { thrown }
    }
}

impl NBTStorage for LlamaSpitEntity {}

impl EntityBase for LlamaSpitEntity {
    fn get_owner_id(&self) -> Option<i32> {
        self.thrown.owner_id
    }

    /// `LlamaSpit.tick` (`LlamaSpit.java:42-60`): spit that ends up in water is discarded.
    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        if self.get_entity().touching_water.load(Ordering::Relaxed) {
            self.get_entity().remove();
            return;
        }
        self.thrown.process_tick(caller, server);
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    /// `LlamaSpit.onHitEntity` (`LlamaSpit.java:67-76`): 1 damage from the `spit` damage source,
    /// attributed to the owner, and only when the owner is a living entity.
    fn on_hit(&self, hit: ProjectileHit) {
        if let ProjectileHit::Entity {
            ref entity,
            hit_pos,
            ..
        } = hit
        {
            let world = self.get_entity().world.load();
            let Some(owner) = self
                .thrown
                .owner_id
                .and_then(|id| world.get_entity_by_id(id))
            else {
                return;
            };
            if owner.get_living_entity().is_none() {
                return;
            }

            let _ = entity.damage_with_context(
                entity.as_ref(),
                1.0,
                DamageType::SPIT,
                Some(hit_pos),
                Some(self),
                Some(owner.as_ref()),
            );
        }
    }
}

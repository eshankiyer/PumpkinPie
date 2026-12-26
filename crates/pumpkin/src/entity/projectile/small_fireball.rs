use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;

use crate::{
    entity::{
        Entity, EntityBase, NBTStorage,
        projectile::{
            ProjectileHit, ThrownItemEntity,
            fireball::{INITIAL_ACCELERATION_POWER, accelerate_and_apply_inertia},
        },
    },
    server::Server,
};

const GRAVITY: f64 = 0.0;

pub struct SmallFireballEntity {
    pub thrown: ThrownItemEntity,
    /// `AbstractHurtingProjectile.accelerationPower` as `f64` bits.
    acceleration_power: AtomicU64,
}

impl SmallFireballEntity {
    #[must_use]
    pub const fn new(entity: Entity) -> Self {
        let thrown = ThrownItemEntity {
            entity,
            owner_id: None,
            collides_with_projectiles: false,
            has_hit: AtomicBool::new(false),
            gravity: GRAVITY,
        };

        Self {
            thrown,
            acceleration_power: AtomicU64::new(INITIAL_ACCELERATION_POWER.to_bits()),
        }
    }

    /// `SmallFireball(level, x, y, z, direction)` (`SmallFireball.java:29-31`): a fireball
    /// nobody shot, as dispensers launch it.
    #[must_use]
    pub fn new_directional(entity: Entity, direction: Vector3<f64>) -> Self {
        let this = Self::new(entity);
        this.assign_directional_movement(direction);
        this
    }

    #[must_use]
    pub fn new_shot(entity: Entity, shooter: &Entity, direction: Vector3<f64>) -> Self {
        let this = Self {
            thrown: ThrownItemEntity::new(entity, shooter, GRAVITY),
            acceleration_power: AtomicU64::new(INITIAL_ACCELERATION_POWER.to_bits()),
        };
        this.assign_directional_movement(direction);
        this
    }

    fn acceleration_power(&self) -> f64 {
        f64::from_bits(self.acceleration_power.load(Ordering::Relaxed))
    }

    /// `AbstractHurtingProjectile.assignDirectionalMovement`
    /// (`AbstractHurtingProjectile.java:180-182`). The start is slow; `tick` speeds the
    /// fireball up.
    fn assign_directional_movement(&self, direction: Vector3<f64>) {
        let accel = self.acceleration_power();
        self.thrown
            .entity
            .velocity
            .store(direction.normalize().multiply(accel, accel, accel));
    }
}

impl NBTStorage for SmallFireballEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_double("acceleration_power", self.acceleration_power());
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        if let Some(accel) = nbt.get_double("acceleration_power") {
            self.acceleration_power
                .store(accel.to_bits(), Ordering::Relaxed);
        }
    }
}

impl EntityBase for SmallFireballEntity {
    fn get_owner_id(&self) -> Option<i32> {
        self.thrown.owner_id
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        accelerate_and_apply_inertia(self.get_entity(), self.acceleration_power());
        self.thrown.process_tick(caller, server);
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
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

    fn on_hit(&self, hit: ProjectileHit) {
        match hit {
            ProjectileHit::Entity { ref entity, .. } => {
                let world = self.get_entity().world.load();
                let owner = self
                    .thrown
                    .owner_id
                    .and_then(|id| world.get_entity_by_id(id));
                let target = entity.get_entity();
                let remaining_fire_ticks = target.fire_ticks.load(Ordering::Relaxed);
                target.set_on_fire_for(5.0);
                // `SmallFireball.onHitEntity`: damage source is `fireball(this, owner)`.
                let hurt = entity.damage_with_context(
                    entity.as_ref(),
                    5.0,
                    pumpkin_data::damage::DamageType::FIREBALL,
                    None,
                    Some(self),
                    owner.as_deref(),
                );
                if !hurt {
                    target
                        .fire_ticks
                        .store(remaining_fire_ticks, Ordering::Relaxed);
                }
            }
            ProjectileHit::Block { pos, face, .. } => {
                let world = self.get_entity().world.load();

                let owner = self
                    .thrown
                    .owner_id
                    .and_then(|id| world.get_entity_by_id(id));
                let owner_is_mob = owner.is_some_and(|owner| owner.get_player().is_none());
                let mob_griefing = world.level_info.load().game_rules.mob_griefing;

                if !owner_is_mob || mob_griefing {
                    let block_to_place = match face {
                        pumpkin_data::BlockDirection::Up => pos.up(),
                        pumpkin_data::BlockDirection::Down => pos.down(),
                        pumpkin_data::BlockDirection::North => pos.north(),
                        pumpkin_data::BlockDirection::South => pos.south(),
                        pumpkin_data::BlockDirection::West => pos.west(),
                        pumpkin_data::BlockDirection::East => pos.east(),
                    };
                    if world
                        .get_block_state_if_loaded(&block_to_place)
                        .is_some_and(pumpkin_data::BlockState::is_air)
                    {
                        // `SmallFireball#onHitBlock` (SmallFireball.java:58) places
                        // `BaseFireBlock.getState(level, pos)`, which yields SOUL_FIRE
                        // when the block below can host soul fire
                        // (BaseFireBlock.java:45-48).
                        let fire_state = crate::block::blocks::fire::FireBlockBase::get_fire_type(
                            &world,
                            &block_to_place,
                        )
                        .default_state
                        .id;
                        world.set_block_state(
                            &block_to_place,
                            fire_state,
                            pumpkin_world::world::BlockFlags::NOTIFY_ALL,
                        );
                    }
                }
            }
        }
        self.get_entity().remove();
    }
}

#[cfg(test)]
mod tests {
    use super::SmallFireballEntity;
    use crate::{
        entity::{Entity, EntityBase, projectile::fireball::accelerate_and_apply_inertia},
        world::test_support::test_server,
    };
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::math::vector3::Vector3;

    /// `AbstractHurtingProjectile.assignDirectionalMovement` starts at the acceleration power,
    /// and `applyInertia` then computes `(movement + direction * 0.1) * 0.95` every tick.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fireball_starts_slow_and_accelerates() {
        let (_directory, _server, world) = test_server().await;
        let entity = Entity::new(
            world,
            Vector3::new(0.0, 80.0, 0.0),
            &EntityType::SMALL_FIREBALL,
        );
        let fireball = SmallFireballEntity::new_directional(entity, Vector3::new(5.0, 0.0, 0.0));
        let entity = &fireball.thrown.entity;
        assert!((entity.velocity.load().x - 0.1).abs() < 1.0e-9);

        accelerate_and_apply_inertia(entity, fireball.acceleration_power());
        assert!((entity.velocity.load().x - 0.19).abs() < 1.0e-9);
    }

    /// `AbstractHurtingProjectile.tick` slows the fireball once per tick, not a second time
    /// with the drag of a thrown item.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_ticking_fireball_is_slowed_once() {
        let (_directory, server, world) = test_server().await;
        let entity = Entity::new(
            world,
            Vector3::new(0.0, 80.0, 0.0),
            &EntityType::SMALL_FIREBALL,
        );
        let fireball = SmallFireballEntity::new_directional(entity, Vector3::new(5.0, 0.0, 0.0));
        fireball.tick(&fireball, &server);
        assert!((fireball.get_entity().velocity.load().x - 0.19).abs() < 1.0e-9);
    }
}

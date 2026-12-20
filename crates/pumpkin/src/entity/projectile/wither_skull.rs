use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    entity::{
        Entity, EntityBase, NBTStorage,
        projectile::{ProjectileHit, ThrownItemEntity},
    },
    server::Server,
    world::{
        World,
        explosion::{DefaultExplosionDamageCalculator, Explosion, ExplosionDamageCalculator},
    },
};
use pumpkin_data::damage::DamageType;
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::potion::Effect;
use pumpkin_data::tracked_data;
use pumpkin_data::{Block, tag::Taggable};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::java::client::play::Metadata;
use pumpkin_util::Difficulty;

/// `WitherSkull.getBlockExplosionResistance` (`WitherSkull.java:50-55`): a "dangerous"
/// (charged-boss) skull caps a destructible block's resistance at 0.8, matching
/// `WitherBoss.canDestroy` (`WitherBoss.java:355-357`: not air, not wither-immune).
struct WitherSkullExplosionCalculator {
    dangerous: bool,
}

impl ExplosionDamageCalculator for WitherSkullExplosionCalculator {
    fn get_block_explosion_resistance(
        &self,
        explosion: &Explosion,
        world: &World,
        pos: &pumpkin_util::math::position::BlockPos,
        block: &Block,
        fluid: &pumpkin_data::fluid::FluidState,
    ) -> Option<f32> {
        let resistance = DefaultExplosionDamageCalculator
            .get_block_explosion_resistance(explosion, world, pos, block, fluid)?;
        if self.dangerous
            && !block.default_state.is_air()
            && !block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_WITHER_IMMUNE)
        {
            Some(resistance.min(0.8))
        } else {
            Some(resistance)
        }
    }
}

/// `AbstractHurtingProjectile.getInertia` (`AbstractHurtingProjectile.java:155-157`).
pub const AIR_INERTIA: f64 = 0.95;
/// `AbstractHurtingProjectile.getLiquidInertia` (`AbstractHurtingProjectile.java:159-161`).
pub const WATER_INERTIA: f64 = 0.8;
/// `WitherSkull.getInertia` (`WitherSkull.java:41-44`): a `dangerous` (charged-boss) skull
/// decelerates much harder in air.
pub const DANGEROUS_INERTIA: f64 = 0.73;
/// `AbstractHurtingProjectile.accelerationPower` default (`AbstractHurtingProjectile.java:24`).
const ACCELERATION_POWER: f64 = 0.1;

const EXPLOSION_POWER: f32 = 1.0;
const GRAVITY: f64 = 0.0;
const OWNER_DAMAGE: f32 = 8.0;
const NO_OWNER_DAMAGE: f32 = 5.0;
const OWNER_HEAL_ON_KILL: f32 = 5.0;
const WITHER_AMPLIFIER: u8 = 1;

/// `WitherSkull#onHitEntity` (WitherSkull.java): the Wither effect's duration is picked from
/// the world's `Difficulty`, not from the skull's `dangerous` flag. `dangerous` only changes
/// flight inertia and which blocks the resulting explosion can destroy (see `getInertia` /
/// `getBlockExplosionResistance`), neither of which affects this duration.
const fn wither_duration_ticks(difficulty: Difficulty) -> i32 {
    match difficulty {
        Difficulty::Normal => 20 * 10,
        Difficulty::Hard => 20 * 40,
        Difficulty::Peaceful | Difficulty::Easy => 0,
    }
}

pub struct WitherSkullEntity {
    pub thrown: ThrownItemEntity,
    /// Fired by charged Wither boss attacks (`WitherSkull.DATA_DANGEROUS`). Drives the
    /// dangerous-skull inertia and block-resistance overrides.
    pub dangerous: AtomicBool,
}

impl WitherSkullEntity {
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
            dangerous: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn new_shot(entity: Entity, shooter: &Entity, dangerous: bool) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        Self {
            thrown,
            dangerous: AtomicBool::new(dangerous),
        }
    }

    #[must_use]
    pub fn is_dangerous(&self) -> bool {
        self.dangerous.load(Ordering::Relaxed)
    }

    /// `WitherSkull.setDangerous` (`WitherSkull.java`): stores the flag in the synched
    /// `DATA_DANGEROUS` entry so clients render the blue charged skull.
    pub fn set_dangerous(&self, value: bool) {
        self.dangerous.store(value, Ordering::Relaxed);
        self.thrown.entity.send_meta_data(
            &[Metadata::new(
                tracked_data::wither_skull::DATA_DANGEROUS,
                value,
            )],
            None,
        );
    }
}

impl NBTStorage for WitherSkullEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("dangerous", self.is_dangerous());
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.set_dangerous(nbt.get_bool("dangerous").unwrap_or(false));
    }
}

impl EntityBase for WitherSkullEntity {
    fn init_data_tracker(&self) {
        self.get_entity().send_meta_data(
            &[Metadata::new(
                tracked_data::wither_skull::DATA_DANGEROUS,
                self.is_dangerous(),
            )],
            None,
        );
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        // `AbstractHurtingProjectile.applyInertia`
        // (`AbstractHurtingProjectile.java:102-127`): v' = (v + normalize(v) *
        // accelerationPower) * inertia. `WitherSkull.getInertia`
        // (`WitherSkull.java:41-44`) overrides the base 0.95F with 0.73F while the
        // skull is `dangerous`; water always uses the liquid inertia 0.8F
        // (`AbstractHurtingProjectile.java:159-161`), which the dangerous override
        // does not touch.
        let entity = self.get_entity();
        let velocity = entity.velocity.load();

        let inertia = if entity.touching_water.load(Ordering::Relaxed) {
            WATER_INERTIA
        } else if self.is_dangerous() {
            DANGEROUS_INERTIA
        } else {
            AIR_INERTIA
        };

        // `Vec3::normalize()` already returns a zero vector for a zero-length input, so
        // this needs no separate near-zero-speed guard - vanilla applies the inertia
        // multiply unconditionally, even when velocity is (near) zero.
        let norm = velocity.normalize();
        let velocity = norm
            .multiply(ACCELERATION_POWER, ACCELERATION_POWER, ACCELERATION_POWER)
            .add(&velocity)
            .multiply(inertia, inertia, inertia);
        entity.velocity.store(velocity);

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
        let world = self.get_entity().world.load();

        if let ProjectileHit::Entity { ref entity, .. } = hit {
            let owner = self
                .thrown
                .owner_id
                .and_then(|id| world.get_entity_by_id(id));
            let owner_living = owner.as_ref().and_then(|o| o.get_living_entity());

            let was_hurt = owner_living.map_or_else(
                || entity.damage(self, NO_OWNER_DAMAGE, DamageType::MAGIC),
                |owner_living| {
                    let hurt = entity.damage(self, OWNER_DAMAGE, DamageType::WITHER_SKULL);
                    if hurt && !entity.get_entity().is_alive() {
                        owner_living.heal(OWNER_HEAL_ON_KILL);
                    }
                    hurt
                },
            );

            if was_hurt && let Some(living) = entity.get_living_entity() {
                let difficulty = world.level_info.load().difficulty;
                let duration = wither_duration_ticks(difficulty);
                if duration > 0 {
                    let effect = Effect {
                        effect_type: &StatusEffect::WITHER,
                        duration,
                        amplifier: WITHER_AMPLIFIER,
                        ambient: false,
                        show_particles: true,
                        show_icon: true,
                        blend: true,
                    };
                    if let Some(player) = entity.get_player() {
                        player.send_effect(&effect);
                    }
                    living.add_effect(effect);
                }
            }
        }

        let hit_pos = hit.hit_pos();
        // Vanilla `WitherSkull.onHit` (WitherSkull.java:97) always explodes with
        // `ExplosionInteraction.MOB`; the `mobGriefing` game rule is applied inside
        // `World::get_block_interaction`, which demotes a MOB blast to `Keep`. A
        // dangerous skull additionally caps destructible-block resistance at 0.8
        // (`WitherSkull.getBlockExplosionResistance`, WitherSkull.java:50-55).
        world.explode_with_calculator(
            hit_pos,
            EXPLOSION_POWER,
            crate::world::ExplosionInteraction::Mob,
            Some(Arc::new(WitherSkullExplosionCalculator {
                dangerous: self.is_dangerous(),
            })),
        );
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn wither_duration_scales_with_difficulty_not_dangerous() {
        assert_eq!(wither_duration_ticks(Difficulty::Peaceful), 0);
        assert_eq!(wither_duration_ticks(Difficulty::Easy), 0);
        assert_eq!(wither_duration_ticks(Difficulty::Normal), 200);
        assert_eq!(wither_duration_ticks(Difficulty::Hard), 800);
    }
}

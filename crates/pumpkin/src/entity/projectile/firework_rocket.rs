use crate::{
    entity::{
        Entity, EntityBase, NBTStorage,
        projectile::{ProjectileHit, ThrownItemEntity},
    },
    server::Server,
    world::{
        World,
        game_event::{GameEventContext, emit_game_event},
    },
};
use pumpkin_data::{
    damage::DamageType, data_component_impl::FireworksImpl, entity::EntityStatus,
    game_event::GameEvent, item::Item, item_stack::ItemStack, sound::Sound, sound::SoundCategory,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;
use pumpkin_protocol::codec::{
    item_stack_seralizer::ItemStackSerializer, optional_int::OptionalInt,
};
use pumpkin_util::{
    Hand,
    math::vector3::Vector3,
    random::{RandomGenerator, RandomImpl, get_seed, xoroshiro128::Xoroshiro},
};
use std::sync::atomic::AtomicBool;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicI32, Ordering},
};

const GRAVITY: f64 = 0.0;

pub struct FireworkRocketEntity {
    pub entity: ThrownItemEntity,
    item_stack: ItemStack,
    life: AtomicI32,
    life_time: AtomicI32,
    /// Vanilla `DATA_SHOT_AT_ANGLE`: true for a rocket fired from a crossbow, or a
    /// dispenser-fired-at-a-non-default-angle rocket (dispenser wiring for fireworks is
    /// out of scope here). Either way it skips the normal self-propelled acceleration
    /// branch entirely and flies a plain ballistic arc.
    shot_at_angle: AtomicBool,
    /// Vanilla `attachedToEntity`: the elytra-flying entity this rocket boosts. Distinct from
    /// the projectile owner, which a block-placed or crossbow-fired rocket also has.
    attached_to: Option<i32>,
    /// Whether plugins let this rocket boost its shooter; unset until the first boost.
    boost_allowed: OnceLock<bool>,
}

impl FireworkRocketEntity {
    pub fn new(entity: Entity) -> Self {
        Self::new_with_item(entity, &ItemStack::new(1, &Item::FIREWORK_ROCKET))
    }

    pub fn new_with_item(entity: Entity, item_stack: &ItemStack) -> Self {
        Self::new_with_item_and_angle(entity, item_stack, false)
    }

    /// Vanilla `FireworkRocketItem#asProjectile`: `new FireworkRocketEntity(level, stack, x, y,
    /// z, true)`. Keeps the dispensed stack and flies ballistically (`shot_at_angle`).
    pub fn new_dispensed(entity: Entity, item_stack: &ItemStack) -> Self {
        Self::new_with_item_and_angle(entity, item_stack, true)
    }

    /// Vanilla `FireworkRocketEntity(level, owner, x, y, z, stack)`, used by
    /// `FireworkRocketItem#useOn`: a block-placed rocket owned by the player, but not attached
    /// to it.
    pub fn new_placed(entity: Entity, owner: &Entity, item_stack: &ItemStack) -> Self {
        let mut rocket = Self::new_with_item_and_angle(entity, item_stack, false);
        // `Projectile.getAddEntityPacket` carries the owner's entity id as spawn data.
        rocket
            .entity
            .entity
            .data
            .store(owner.entity_id, Ordering::Relaxed);
        rocket.entity.owner_id = Some(owner.entity_id);
        rocket
    }

    fn new_with_item_and_angle(
        entity: Entity,
        item_stack: &ItemStack,
        shot_at_angle: bool,
    ) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));

        entity.set_velocity(Vector3::new(
            random.next_triangular(0.0, 0.002_297),
            0.05,
            random.next_triangular(0.0, 0.002_297),
        ));
        Self {
            entity: ThrownItemEntity {
                entity,
                owner_id: None,
                collides_with_projectiles: false,
                has_hit: AtomicBool::new(false),
                gravity: GRAVITY,
            },
            item_stack: item_stack.clone(),
            life: 0.into(),
            life_time: firework_lifetime(
                flight_duration(item_stack),
                random.next_bounded_i32(6),
                random.next_bounded_i32(7),
            )
            .into(),
            shot_at_angle: AtomicBool::new(shot_at_angle),
            attached_to: None,
            boost_allowed: OnceLock::new(),
        }
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        Self::new_shot_with_item(entity, shooter, &ItemStack::new(1, &Item::FIREWORK_ROCKET))
    }

    pub fn new_shot_with_item(entity: Entity, shooter: &Entity, item_stack: &ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));

        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.set_velocity(Vector3::new(
            random.next_triangular(0.0, 0.002_297),
            0.05,
            random.next_triangular(0.0, 0.002_297),
        ));

        let rocket = Self {
            entity: thrown,
            item_stack: item_stack.clone(),
            life: 0.into(),
            life_time: firework_lifetime(
                flight_duration(item_stack),
                random.next_bounded_i32(6),
                random.next_bounded_i32(7),
            )
            .into(),
            shot_at_angle: AtomicBool::new(false),
            attached_to: Some(shooter.entity_id),
            boost_allowed: OnceLock::new(),
        };

        rocket.entity.entity.set_synced_data(
            pumpkin_data::tracked_data::firework_rocket::ATTACHED_TO_TARGET,
            OptionalInt(Some(shooter.entity_id)),
        );

        rocket
    }

    /// Sets this rocket's velocity from a shot direction, matching the same shot-vector
    /// math `ArrowEntity::set_velocity_from_rotation` uses.
    pub fn set_shot_velocity(
        &self,
        shooter: &Entity,
        pitch: f32,
        yaw: f32,
        roll: f32,
        speed: f32,
        divergence: f32,
    ) {
        self.entity
            .set_velocity_from(shooter, pitch, yaw, roll, speed, divergence);
    }

    /// Vanilla `CrossbowItem#createProjectile`'s firework branch: `new FireworkRocketEntity(
    /// level, projectile, shooter, x, y, z, true)`. Unlike `new_shot_with_item` (the
    /// elytra-boost throw), this does not send `ATTACHED_TO_TARGET` - a crossbow-fired
    /// rocket is a one-shot projectile, not a rendering-follow boost effect - and it flags
    /// `shot_at_angle` so `tick` gives it a normal ballistic arc.
    pub fn new_crossbow_shot(entity: Entity, shooter: &Entity, item_stack: &ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        Self {
            entity: thrown,
            item_stack: item_stack.clone(),
            life: 0.into(),
            life_time: firework_lifetime(
                flight_duration(item_stack),
                random.next_bounded_i32(6),
                random.next_bounded_i32(7),
            )
            .into(),
            shot_at_angle: AtomicBool::new(true),
            attached_to: None,
            boost_allowed: OnceLock::new(),
        }
    }

    /// Fires `PlayerElytraBoostEvent` the first time this rocket would boost its shooter, and
    /// remembers the verdict for the rest of the flight.
    fn may_boost(&self, world: &World, shooter: &dyn EntityBase) -> bool {
        *self.boost_allowed.get_or_init(|| {
            let shooter_id = shooter.get_entity().entity_id;
            let Some(player) = world.get_player_by_id(shooter_id) else {
                return true;
            };
            let Some(server) = world.server.upgrade() else {
                return true;
            };
            let mut event =
                crate::plugin::api::events::player::player_elytra_boost::PlayerElytraBoostEvent {
                    player,
                    firework_id: self.get_entity().entity_id,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            !event.cancelled
        })
    }

    pub fn explode_and_remove(&self, world: &Arc<World>) {
        let entity = self.get_entity();
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::entity::firework_explode::FireworkExplodeEvent {
                    entity_id: entity.entity_id,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                // The rocket is spent either way: left alive it would explode again next tick.
                entity.remove();
                return;
            }
        }
        world.send_entity_status(
            entity,
            EntityStatus::FireworksExplode,
            Some(ActorEventID::FireworksExplode),
        );

        // Vanilla `explode`: `gameEvent(EXPLODE, getOwner())`.
        let owner = self
            .entity
            .owner_id
            .and_then(|owner_id| world.get_entity_by_id(owner_id));
        emit_game_event(
            world,
            &GameEvent::Explode,
            entity.pos.load(),
            &owner
                .clone()
                .map_or_else(GameEventContext::none, GameEventContext::of_entity),
        );

        let explosion_count = self
            .item_stack
            .get_data_component::<FireworksImpl>()
            .map_or(0, |fireworks| fireworks.explosions.len());
        if explosion_count > 0 {
            let damage = 5.0 + (explosion_count as f32 * 2.0);
            let rocket_pos = entity.pos.load();
            // Vanilla's flat, un-falloff damage and the loop-exclusion below apply only to
            // `attachedToEntity` - the player holding the rocket during an elytra boost. A
            // crossbow-fired or block-placed rocket only has an `owner`, which is a normal
            // target: it takes falloff damage like anyone else, not this exemption.
            let attached_to_entity = self.attached_to;
            if let Some(attached_id) = attached_to_entity
                && let Some(attached) = world.get_entity_by_id(attached_id)
            {
                attached.damage_with_context(
                    attached.as_ref(),
                    damage,
                    DamageType::FIREWORKS,
                    None,
                    // `damageSources().fireworks(this, getOwner())`
                    // (`FireworkRocketEntity.java:230, 251`): the rocket is the direct
                    // entity, its owner (if any) the causing one.
                    Some(self),
                    owner.as_deref(),
                );
            }
            let targets = world.get_all_at_box(&entity.bounding_box.load().expand(5.0, 5.0, 5.0));

            for target in targets {
                let target_entity = target.get_entity();
                if !target_entity.is_alive()
                    || attached_to_entity
                        .is_some_and(|owner_id| owner_id == target_entity.entity_id)
                {
                    continue;
                }

                let distance = rocket_pos
                    .squared_distance_to_vec(&target_entity.pos.load())
                    .sqrt();
                let Some(amount) = firework_damage(damage, distance) else {
                    continue;
                };

                // Vanilla `dealExplosionDamage`: tests line-of-sight to the target twice, at
                // `getY(0)` (feet) and `getY(0.5)` (bounding-box midpoint), taking the first
                // clear one - not a single eye-height raycast.
                let target_pos = target_entity.pos.load();
                let target_bb = target_entity.bounding_box.load();
                let mid_y = target_bb.min.y + (target_bb.max.y - target_bb.min.y) * 0.5;
                let mut can_see = false;
                for test_y in [target_bb.min.y, mid_y] {
                    let to = Vector3::new(target_pos.x, test_y, target_pos.z);
                    if world
                        .raycast(rocket_pos, to, |block_pos, world| {
                            world.get_block_state(block_pos).is_solid()
                        })
                        .is_none()
                    {
                        can_see = true;
                        break;
                    }
                }
                if !can_see {
                    continue;
                }
                target.damage_with_context(
                    target.as_ref(),
                    amount,
                    DamageType::FIREWORKS,
                    None,
                    // `damageSources().fireworks(this, getOwner())`
                    // (`FireworkRocketEntity.java:230, 251`): the rocket is the direct
                    // entity, its owner (if any) the causing one.
                    Some(self),
                    owner.as_deref(),
                );
            }
        }

        entity.remove();
    }
}

/// Matches `FireworkRocketEntity(Level, ..., ItemStack)`: vanilla adds one to the
/// data-component duration, then adds its two independent random lifetime offsets.
const fn firework_lifetime(flight_duration: i32, first_random: i32, second_random: i32) -> i32 {
    10i32
        .wrapping_mul(1i32.wrapping_add(flight_duration))
        .wrapping_add(first_random)
        .wrapping_add(second_random)
}

fn flight_duration(item_stack: &ItemStack) -> i32 {
    item_stack
        .get_data_component::<FireworksImpl>()
        .map_or(0, |fireworks| fireworks.flight_duration)
}

fn has_explosion(item_stack: &ItemStack) -> bool {
    item_stack
        .get_data_component::<FireworksImpl>()
        .is_some_and(|fireworks| !fireworks.explosions.is_empty())
}

fn firework_damage(base_damage: f32, distance: f64) -> Option<f32> {
    if !(0.0..=5.0).contains(&distance) {
        return None;
    }
    Some(base_damage * (((5.0 - distance) / 5.0).sqrt() as f32))
}

/// `FireworkRocketEntity.addAdditionalSaveData` / `readAdditionalSaveData`
/// (`FireworkRocketEntity.java:276-292`). Without this a rocket reloaded mid-flight restarted
/// its fuse from zero and lost its shot-at-angle flag.
///
/// `FireworksItem` is not restored: the stack is held by value here, so there is nothing to
/// write it back into.
impl NBTStorage for FireworkRocketEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_int("Life", self.life.load(Ordering::Relaxed));
        nbt.put_int("LifeTime", self.life_time.load(Ordering::Relaxed));
        nbt.put_bool("ShotAtAngle", self.shot_at_angle.load(Ordering::Relaxed));
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.life
            .store(nbt.get_int("Life").unwrap_or(0), Ordering::Relaxed);
        self.life_time
            .store(nbt.get_int("LifeTime").unwrap_or(0), Ordering::Relaxed);
        self.shot_at_angle.store(
            nbt.get_bool("ShotAtAngle").unwrap_or(false),
            Ordering::Relaxed,
        );
    }
}

impl EntityBase for FireworkRocketEntity {
    fn get_owner_id(&self) -> Option<i32> {
        self.entity.owner_id
    }

    fn init_data_tracker(&self) {
        let item = ItemStackSerializer::from(self.item_stack.clone());
        self.get_entity().set_synced_data(
            pumpkin_data::tracked_data::firework_rocket::ID_FIREWORKS_ITEM,
            item,
        );
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.entity.process_tick(caller, server);

        let entity = self.get_entity();
        let world = entity.world.load();
        let mut velocity = entity.velocity.load();

        let boosting_elytra_owner = self
            .attached_to
            .and_then(|shooter_id| world.get_entity_by_id(shooter_id))
            .filter(|shooter| shooter.get_entity().is_fall_flying())
            .filter(|shooter| self.may_boost(&world, shooter.as_ref()));

        if let Some(shooter) = boosting_elytra_owner {
            // Logic for boosting Elytra flight
            let shooter_entity = shooter.get_entity();
            let rotation = shooter_entity.rotation().to_f64();
            let shooter_vel = shooter_entity.velocity.load();

            let new_shooter_vel =
                shooter_vel + (rotation * 0.1 + (rotation * 1.5 - shooter_vel) * 0.5);

            shooter_entity.set_velocity(new_shooter_vel);

            // Vanilla `FireworkRocketEntity.tick` (`FireworkRocketEntity.java:125-144`)
            // places an attached rocket at `getHandHoldingItemAngle`, selecting the
            // off-hand only when it alone holds a matching rocket.
            let hand_angle = shooter
                .get_player()
                .map_or_else(Vector3::default, |player| {
                    let main_hand = player.inventory().held_item();
                    let off_hand = player.inventory().off_hand_item();
                    let item_only_in_offhand = off_hand.item.id == Item::FIREWORK_ROCKET.id
                        && main_hand.item.id != Item::FIREWORK_ROCKET.id;
                    let main_arm_right = matches!(player.config.load().main_hand, Hand::Right);
                    shooter_entity.get_hand_holding_item_angle(if item_only_in_offhand {
                        !main_arm_right
                    } else {
                        main_arm_right
                    })
                });

            entity.set_pos(shooter_entity.pos.load() + hand_angle);
            entity.set_velocity(new_shooter_vel);
        } else if !self.shot_at_angle.load(Ordering::Relaxed) {
            // Standard firework rocket flight logic: not applied to a crossbow- or
            // dispenser-fired-at-angle rocket (`shot_at_angle`), which instead flies a
            // normal ballistic arc. Vanilla: `horizontalAcceleration = horizontalCollision
            // ? 1.0 : 1.15`.
            let horizontal_acceleration = if entity.horizontal_collision.load(Ordering::Relaxed) {
                1.0
            } else {
                1.15
            };
            velocity.x *= horizontal_acceleration;
            velocity.z *= horizontal_acceleration;
            velocity.y += 0.04;
            entity.set_velocity(velocity);
        }

        // Vanilla: `if (this.life == 0 && !this.isSilent()) { playSound(FIREWORK_ROCKET_LAUNCH...) }`,
        // called before `this.life++`. Pumpkin entities have no `isSilent` flag yet, so the
        // silence check is not modelled. The client-side `FIREWORK` particle trail
        // (`this.level().isClientSide()`-guarded in vanilla) is intentionally not ported: it
        // is generated by the client itself, and spawning it server-side would double it.
        if self.life.load(Ordering::Relaxed) == 0 {
            let pos = entity.pos.load();
            world.play_sound_raw(
                Sound::EntityFireworkRocketLaunch as u16,
                SoundCategory::Ambient,
                &pos,
                3.0,
                1.0,
            );
        }

        // Increment life and check for explosion
        let current_life = self.life.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if current_life > self.life_time.load(Ordering::Relaxed) {
            self.explode_and_remove(&world);
        }
    }

    fn get_entity(&self) -> &crate::entity::Entity {
        &self.entity.entity
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }

    /// Vanilla `FireworkRocketEntity.isAttackable` (`FireworkRocketEntity.java:305-308`).
    fn is_attackable(&self) -> bool {
        false
    }

    /// Vanilla `FireworkRocketEntity.calculateHorizontalHurtKnockbackDirection`
    /// (`FireworkRocketEntity.java:314-319`) uses the vector from the rocket to the hurt entity,
    /// rather than the generic projectile flight vector.
    fn calculate_horizontal_hurt_knockback_direction(
        &self,
        hurt_entity: &crate::entity::living::LivingEntity,
    ) -> (f64, f64) {
        let hurt_pos = hurt_entity.entity.pos.load();
        let rocket_pos = self.get_entity().pos.load();
        (hurt_pos.x - rocket_pos.x, hurt_pos.z - rocket_pos.z)
    }

    fn on_hit(&self, hit: ProjectileHit) {
        let should_explode = match hit {
            ProjectileHit::Entity { .. } => true,
            ProjectileHit::Block { .. } => has_explosion(&self.item_stack),
        };
        if should_explode {
            let world = self.get_entity().world.load_full();
            self.explode_and_remove(&world);
        }
    }

    fn as_nbt_storage(&self) -> &dyn crate::entity::NBTStorage {
        self
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{firework_damage, firework_lifetime};

    #[test]
    fn explosion_damage_falls_off_at_radius() {
        assert_eq!(firework_damage(7.0, 0.0), Some(7.0));
        assert_eq!(firework_damage(7.0, 5.0), Some(0.0));
        assert_eq!(firework_damage(7.0, 5.1), None);
    }

    #[test]
    fn lifetime_includes_default_flight_duration() {
        // The default Fireworks component has flight_duration 1, so vanilla starts
        // at 20 ticks before adding its two random offsets.
        assert_eq!(firework_lifetime(1, 0, 0), 20);
        assert_eq!(firework_lifetime(1, 5, 6), 31);
    }

    #[test]
    fn lifetime_scales_with_component_flight_duration() {
        assert_eq!(firework_lifetime(3, 0, 0), 40);
        assert_eq!(firework_lifetime(3, 5, 6), 51);
    }
}

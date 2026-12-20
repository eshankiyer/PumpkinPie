// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::tracked_data;
use pumpkin_data::world::WorldEvent;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::{
    codec::var_int::VarInt,
    java::client::play::{CWorldEvent, Metadata},
};
use pumpkin_util::Difficulty;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;
use rand::RngExt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use uuid::Uuid;

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::control::flying_move_control::FlyingMoveControl,
    ai::goal::{
        Controls, Goal, look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal,
        revenge::RevengeGoal, track_target::TrackTargetGoal,
    },
    ai::pathfinder::NavigatorGoal,
    ai::target_predicate::TargetPredicate,
    item::ItemEntity,
    living::LivingEntity,
    mob::{Mob, MobEntity},
    projectile::wither_skull::WitherSkullEntity,
};
use crate::world::World;
use crate::world::bossbar::{Bossbar, BossbarColor, BossbarDivisions, BossbarFlags};

/// `WitherBoss.INVULNERABLE_TICKS` (`WitherBoss.java:66`).
const INVULNERABLE_TICKS: i32 = 220;
/// Pumpkin has no `startSeenByPlayer`/`stopSeenByPlayer` hook, so the boss bar is shown to the
/// players within this radius instead of to the wither's trackers.
const BOSSBAR_RADIUS: f64 = 50.0;

pub struct WitherEntity {
    pub mob_entity: MobEntity,
    invulnerable_ticks: AtomicI32,
    /// `WitherBoss.nextHeadUpdate` for the two side heads.
    next_head_update: [AtomicI32; 2],
    /// `WitherBoss.idleHeadUpdates` for the two side heads.
    idle_head_updates: [AtomicI32; 2],
    /// `DATA_TARGET_A/B/C`: the entity id each head is aiming at (0 = none).
    alternative_targets: [AtomicI32; 3],
    /// `WitherBoss.destroyBlocksTick`.
    destroy_blocks_tick: AtomicI32,
    /// `WitherBoss.bossEvent`.
    bossbar_uuid: Uuid,
    bossbar_players: Mutex<Vec<Uuid>>,
}

impl WitherEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        // `WitherBoss` installs `new FlyingMoveControl<>(this, 10, false)` in its
        // constructor. The controller is responsible for FLYING_SPEED and vertical input.
        *mob_entity.move_control.lock().unwrap() = Box::new(FlyingMoveControl::new(10.0, false));
        {
            let mut navigator = mob_entity.navigator.lock().unwrap();
            navigator.set_flying(true);
            navigator.set_can_float(true);
            navigator.set_can_open_doors(false);
        };
        let wither = Self {
            mob_entity,
            invulnerable_ticks: AtomicI32::new(0),
            next_head_update: [AtomicI32::new(0), AtomicI32::new(0)],
            idle_head_updates: [AtomicI32::new(0), AtomicI32::new(0)],
            alternative_targets: [AtomicI32::new(0), AtomicI32::new(0), AtomicI32::new(0)],
            destroy_blocks_tick: AtomicI32::new(0),
            bossbar_uuid: Uuid::new_v4(),
            bossbar_players: Mutex::new(Vec::new()),
        };
        let mob_arc = Arc::new(wither);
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

            // `WitherBoss.registerGoals` (`boss/wither/WitherBoss.java:98-107`).
            goal_selector.add_goal(0, Box::new(WitherDoNothingGoal));
            goal_selector.add_goal(2, Box::new(WitherRangedAttackGoal::new()));
            goal_selector.add_goal(5, Box::new(WitherRandomFlightGoal::new()));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let mut target_selector = mob_arc.mob_entity.target_selector.lock().unwrap();
            target_selector.add_goal(1, Box::new(RevengeGoal::new(false)));
            target_selector.add_goal(2, Box::new(WitherNearestTargetGoal::new()));
        };

        mob_arc
    }

    #[must_use]
    pub fn invulnerable_ticks(&self) -> i32 {
        self.invulnerable_ticks.load(Ordering::Relaxed)
    }

    /// `WitherBoss.makeInvulnerable` (`WitherBoss.java:334-338`).
    pub fn make_invulnerable(&self) {
        self.set_invulnerable_ticks(INVULNERABLE_TICKS);
        self.mob_entity
            .living_entity
            .set_health(self.mob_entity.living_entity.get_max_health() / 3.0);
    }

    /// `WitherBoss.setInvulnerableTicks`: the value is synced as `DATA_ID_INV`.
    fn set_invulnerable_ticks(&self, ticks: i32) {
        let ticks = ticks.max(0);
        self.invulnerable_ticks.store(ticks, Ordering::Relaxed);
        self.mob_entity.living_entity.entity.send_meta_data(
            &[Metadata::new(
                tracked_data::wither::DATA_ID_INV,
                VarInt(ticks),
            )],
            None,
        );
    }

    /// `WitherBoss.getAlternativeTarget`.
    #[must_use]
    pub fn get_alternative_target(&self, head: usize) -> i32 {
        self.alternative_targets
            .get(head)
            .map_or(0, |target| target.load(Ordering::Relaxed))
    }

    /// `WitherBoss.setAlternativeTarget`: synced as `DATA_TARGET_A/B/C`.
    pub fn set_alternative_target(&self, head: usize, entity_id: i32) {
        let Some(slot) = self.alternative_targets.get(head) else {
            return;
        };
        if slot.swap(entity_id, Ordering::Relaxed) == entity_id {
            return;
        }
        let tracker_id = match head {
            0 => tracked_data::wither::DATA_TARGET_A,
            1 => tracked_data::wither::DATA_TARGET_B,
            _ => tracked_data::wither::DATA_TARGET_C,
        };
        self.mob_entity
            .living_entity
            .entity
            .send_meta_data(&[Metadata::new(tracker_id, VarInt(entity_id))], None);
    }

    #[must_use]
    fn is_powered(&self) -> bool {
        self.mob_entity.living_entity.health.load()
            <= self.mob_entity.living_entity.get_max_health() / 2.0
    }

    /// `WitherBoss.canDestroy` (`WitherBoss.java:330-332`).
    #[must_use]
    pub fn can_destroy(block: &pumpkin_data::Block) -> bool {
        block != &pumpkin_data::Block::AIR
            && block != &pumpkin_data::Block::CAVE_AIR
            && block != &pumpkin_data::Block::VOID_AIR
            && !block.has_tag(&tag::Block::MINECRAFT_WITHER_IMMUNE)
    }

    fn head_angle(&self, head: usize) -> f32 {
        (self.mob_entity.living_entity.entity.body_yaw.load() + 180.0 * (head as f32 - 1.0))
            .to_radians()
    }

    /// `WitherBoss.getHeadX` (`WitherBoss.java:358-366`).
    fn get_head_x(&self, head: usize) -> f64 {
        let x = self.mob_entity.living_entity.entity.pos.load().x;
        if head == 0 {
            return x;
        }
        x + f64::from(self.head_angle(head).cos()) * 1.3
    }

    /// `WitherBoss.getHeadY` (`WitherBoss.java:368-371`).
    fn get_head_y(&self, head: usize) -> f64 {
        let height = if head == 0 { 3.0 } else { 2.2 };
        self.mob_entity.living_entity.entity.pos.load().y + height
    }

    /// `WitherBoss.getHeadZ` (`WitherBoss.java:373-381`).
    fn get_head_z(&self, head: usize) -> f64 {
        let z = self.mob_entity.living_entity.entity.pos.load().z;
        if head == 0 {
            return z;
        }
        z + f64::from(self.head_angle(head).sin()) * 1.3
    }

    /// `WitherBoss.performRangedAttack(int, LivingEntity)` (`WitherBoss.java:395-397`).
    fn perform_ranged_attack_at(&self, head: usize, target: &dyn EntityBase) {
        let target_entity = target.get_entity();
        let target_pos = target_entity.pos.load();
        let dangerous = head == 0 && self.get_random().random::<f32>() < 0.001;
        self.perform_ranged_attack(
            head,
            target_pos.x,
            target_pos.y + target_entity.get_eye_height() * 0.5,
            target_pos.z,
            dangerous,
        );
    }

    /// `WitherBoss.performRangedAttack(int, double, double, double, boolean)`
    /// (`WitherBoss.java:399-418`).
    fn perform_ranged_attack(
        &self,
        head: usize,
        target_x: f64,
        target_y: f64,
        target_z: f64,
        dangerous: bool,
    ) {
        let shooter = &self.mob_entity.living_entity.entity;
        let world = shooter.world.load_full();
        if !shooter.is_silent() {
            world.sync_world_event(
                WorldEvent::SoundWitherBossShoot,
                shooter.block_pos.load(),
                0,
            );
        }

        let head_pos = Vector3::new(
            self.get_head_x(head),
            self.get_head_y(head),
            self.get_head_z(head),
        );
        let direction = Vector3::new(
            target_x - head_pos.x,
            target_y - head_pos.y,
            target_z - head_pos.z,
        );
        let projectile_entity = Entity::new(world.clone(), head_pos, &EntityType::WITHER_SKULL);
        let skull = WitherSkullEntity::new_shot(projectile_entity, shooter, dangerous);
        skull
            .thrown
            .set_velocity(direction.x, direction.y, direction.z, 1.0, 0.0);
        world.spawn_entity(Arc::new(skull));
    }

    fn make_bossbar(&self, progress: f32) -> Bossbar {
        Bossbar {
            uuid: self.bossbar_uuid,
            title: self.get_display_name(),
            health: progress,
            color: BossbarColor::Purple,
            division: BossbarDivisions::NoDivision,
            flags: BossbarFlags::DARKEN_SKY,
        }
    }

    /// `bossEvent.setProgress` plus the add/remove-player bookkeeping vanilla does from
    /// `startSeenByPlayer`/`stopSeenByPlayer`.
    fn update_bossbar(&self, world: &World, progress: f32) {
        let pos = self.mob_entity.living_entity.entity.pos.load();
        let players = world.players.load();
        let in_range: Vec<Uuid> = players
            .iter()
            .filter(|player| {
                player
                    .living_entity
                    .entity
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    < BOSSBAR_RADIUS * BOSSBAR_RADIUS
            })
            .map(|player| player.gameprofile.id)
            .collect();

        let mut shown = self
            .bossbar_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        shown.retain(|uuid| {
            if in_range.contains(uuid) {
                return true;
            }
            if let Some(player) = players.iter().find(|p| &p.gameprofile.id == uuid) {
                player.remove_bossbar(self.bossbar_uuid);
            }
            false
        });

        for player in players.iter() {
            let uuid = player.gameprofile.id;
            if !in_range.contains(&uuid) {
                continue;
            }
            if shown.contains(&uuid) {
                player.update_bossbar_health(&self.bossbar_uuid, progress);
            } else {
                player.send_bossbar(&self.make_bossbar(progress));
                shown.push(uuid);
            }
        }
    }

    fn remove_all_bossbar(&self, world: &World) {
        let mut shown = self
            .bossbar_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if shown.is_empty() {
            return;
        }
        for player in world.players.load().iter() {
            if shown.contains(&player.gameprofile.id) {
                player.remove_bossbar(self.bossbar_uuid);
            }
        }
        shown.clear();
    }

    /// The movement half of `WitherBoss.aiStep` (`WitherBoss.java:155-175`): the wither follows
    /// its main head's target directly rather than relying on ground navigation. The generic
    /// living movement tick supplies collision handling and drag after this updates the
    /// velocity.
    fn ai_step_movement(&self, world: &World) {
        let entity = &self.mob_entity.living_entity.entity;
        let mut velocity = entity.velocity.load().multiply(1.0, 0.6, 1.0);
        let main_target = self.get_alternative_target(0);
        if main_target > 0
            && let Some(target) = world.get_entity_by_id(main_target)
        {
            let target_pos = target.get_entity().pos.load();
            let pos = entity.pos.load();
            if pos.y < target_pos.y || (!self.is_powered() && pos.y < target_pos.y + 5.0) {
                velocity.y = velocity.y.max(0.0);
                velocity.y += 0.3 - velocity.y * 0.6;
            }

            let horizontal = Vector3::new(target_pos.x - pos.x, 0.0, target_pos.z - pos.z);
            if horizontal.length_squared() > 9.0 {
                let direction = horizontal.normalize();
                velocity.x += direction.x * 0.3 - velocity.x * 0.6;
                velocity.z += direction.z * 0.3 - velocity.z * 0.6;
            }
        }
        entity.set_velocity(velocity);
        if velocity.horizontal_length_squared() > 0.05 {
            entity
                .yaw
                .store((velocity.z.atan2(velocity.x).to_degrees() - 90.0) as f32);
        }
    }

    /// The side-head targeting loop of `WitherBoss.customServerAiStep`
    /// (`WitherBoss.java:258-292`).
    fn tick_side_heads(&self, world: &World) {
        let entity = &self.mob_entity.living_entity.entity;
        let tick_count = entity.age.load(Ordering::Relaxed);
        let difficulty = world.level_info.load().difficulty;
        let mut rng = self.get_random();

        for i in 1..3usize {
            let slot = i - 1;
            if tick_count < self.next_head_update[slot].load(Ordering::Relaxed) {
                continue;
            }
            self.next_head_update[slot]
                .store(tick_count + 10 + rng.random_range(0..10), Ordering::Relaxed);

            if matches!(difficulty, Difficulty::Normal | Difficulty::Hard)
                && self.idle_head_updates[slot].fetch_add(1, Ordering::Relaxed) > 15
            {
                let pos = entity.pos.load();
                let xt = pos.x - 10.0 + rng.random::<f64>() * 20.0;
                let yt = pos.y - 5.0 + rng.random::<f64>() * 10.0;
                let zt = pos.z - 10.0 + rng.random::<f64>() * 20.0;
                self.perform_ranged_attack(i + 1, xt, yt, zt, true);
                self.idle_head_updates[slot].store(0, Ordering::Relaxed);
            }

            let head_target = self.get_alternative_target(i);
            if head_target > 0 {
                let current = world.get_entity_by_id(head_target).filter(|current| {
                    current
                        .get_living_entity()
                        .is_some_and(LivingEntity::can_be_seen_as_enemy)
                        && self.can_attack(current.get_entity())
                        && entity
                            .pos
                            .load()
                            .squared_distance_to_vec(&current.get_entity().pos.load())
                            <= 900.0
                        && self.mob_entity.has_line_of_sight(current.as_ref())
                });
                if let Some(current) = current {
                    self.perform_ranged_attack_at(i + 1, current.as_ref());
                    self.next_head_update[slot]
                        .store(tick_count + 40 + rng.random_range(0..20), Ordering::Relaxed);
                    self.idle_head_updates[slot].store(0, Ordering::Relaxed);
                } else {
                    self.set_alternative_target(i, 0);
                }
            } else {
                // `level.getNearbyEntities(LivingEntity.class, TARGETING_CONDITIONS, this,
                // getBoundingBox().inflate(20.0, 8.0, 20.0))`.
                let conditions = TargetPredicate::create_attackable().set_base_max_distance(20.0);
                let search_box = entity.bounding_box.load().expand(20.0, 8.0, 20.0);
                let candidates: Vec<Arc<dyn EntityBase>> = world
                    .get_all_at_box(&search_box)
                    .into_iter()
                    .filter(|candidate| {
                        candidate.get_entity().entity_id != entity.entity_id
                            && is_wither_target(candidate.as_ref())
                            && candidate.get_living_entity().is_some_and(|living| {
                                conditions.test(world, Some(&self.mob_entity.living_entity), living)
                            })
                    })
                    .collect();
                if !candidates.is_empty() {
                    let selected = &candidates[rng.random_range(0..candidates.len())];
                    self.set_alternative_target(i, selected.get_entity().entity_id);
                }
            }
        }
    }

    /// The block-breaking part of `WitherBoss.customServerAiStep` (`WitherBoss.java:300-323`).
    fn tick_destroy_blocks(&self, world: &Arc<World>) {
        let destroy_tick = self.destroy_blocks_tick.load(Ordering::Relaxed);
        if destroy_tick <= 0 {
            return;
        }
        let next = destroy_tick - 1;
        self.destroy_blocks_tick.store(next, Ordering::Relaxed);
        if next != 0 || !world.level_info.load().game_rules.mob_griefing {
            return;
        }

        let entity = &self.mob_entity.living_entity.entity;
        let dimensions = entity.entity_dimension.load();
        let width = (dimensions.width / 2.0 + 1.0).floor() as i32;
        let height = dimensions.height.floor() as i32;
        let origin = entity.block_pos.load();
        let mut destroyed = false;
        for dx in -width..=width {
            for dy in 0..=height {
                for dz in -width..=width {
                    let pos = BlockPos::new(origin.0.x + dx, origin.0.y + dy, origin.0.z + dz);
                    if Self::can_destroy(world.get_block(&pos)) {
                        // `level.destroyBlock(blockPos, true, this)`.
                        destroyed |= world
                            .break_block(&pos, None, BlockFlags::NOTIFY_ALL)
                            .is_some();
                    }
                }
            }
        }

        if destroyed {
            world.sync_world_event(WorldEvent::SoundWitherBlockBreak, origin, 0);
        }
    }

    /// `WitherBoss.customServerAiStep` (`WitherBoss.java:236-327`).
    fn custom_server_ai_step(&self, world: &Arc<World>) {
        let entity = &self.mob_entity.living_entity.entity;
        let tick_count = entity.age.load(Ordering::Relaxed);
        let invulnerable = self.invulnerable_ticks();
        if invulnerable > 0 {
            let next = invulnerable - 1;
            self.update_bossbar(world, 1.0 - next as f32 / INVULNERABLE_TICKS as f32);
            if next <= 0 {
                world.explode(
                    entity.get_eye_pos(),
                    7.0,
                    crate::world::ExplosionInteraction::Mob,
                );
                if !entity.is_silent() {
                    // `level.globalLevelEvent(1023, blockPosition(), 0)`.
                    world.broadcast_packet_all(&CWorldEvent::new(
                        WorldEvent::SoundWitherBossSpawn as i32,
                        entity.block_pos.load(),
                        0,
                        true,
                    ));
                }
            }
            self.set_invulnerable_ticks(next);
            if tick_count % 10 == 0 {
                self.mob_entity.living_entity.heal(10.0);
            }
            return;
        }

        self.tick_side_heads(world);

        let main_target = self
            .mob_entity
            .get_target()
            .map_or(0, |target| target.get_entity().entity_id);
        self.set_alternative_target(0, main_target);

        self.tick_destroy_blocks(world);

        if tick_count % 20 == 0 {
            self.mob_entity.living_entity.heal(1.0);
        }

        let living = &self.mob_entity.living_entity;
        self.update_bossbar(world, living.health.load() / living.get_max_health());
    }
}

/// `WitherBoss.LIVING_ENTITY_SELECTOR` (`WitherBoss.java:74-79`).
fn is_wither_target(candidate: &dyn EntityBase) -> bool {
    !candidate
        .get_entity()
        .entity_type
        .has_tag(&tag::EntityType::MINECRAFT_WITHER_FRIENDS)
        && candidate
            .get_living_entity()
            .is_some_and(LivingEntity::is_valid_ai_target)
}

impl NBTStorage for WitherEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        nbt.put_int("Invul", self.invulnerable_ticks());
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        self.set_invulnerable_ticks(nbt.get_int("Invul").unwrap_or(0));
    }
}

impl Mob for WitherEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    /// `WitherBoss.defineSynchedData` (`WitherBoss.java:110-116`).
    fn mob_init_data_tracker(&self) {
        self.mob_entity.living_entity.entity.send_meta_data(
            &[
                Metadata::new(
                    tracked_data::wither::DATA_TARGET_A,
                    VarInt(self.get_alternative_target(0)),
                ),
                Metadata::new(
                    tracked_data::wither::DATA_TARGET_B,
                    VarInt(self.get_alternative_target(1)),
                ),
                Metadata::new(
                    tracked_data::wither::DATA_TARGET_C,
                    VarInt(self.get_alternative_target(2)),
                ),
                Metadata::new(
                    tracked_data::wither::DATA_ID_INV,
                    VarInt(self.invulnerable_ticks()),
                ),
            ],
            None,
        );
    }

    /// Vanilla `WitherBoss.canRide` (`WitherBoss.java:548-550`) refuses every vehicle.
    fn mob_can_ride(&self, _vehicle: &dyn EntityBase) -> bool {
        false
    }

    /// Vanilla `WitherBoss.checkDespawn` only removes the wither in Peaceful;
    /// otherwise it resets `noActionTime` instead of applying distance despawn.
    fn check_despawn(&self) {
        let entity = self.get_entity();
        if entity.is_removed() {
            return;
        }

        let world = entity.world.load();
        if world.level_info.load().difficulty == Difficulty::Peaceful
            && !entity.entity_type.allowed_in_peaceful
        {
            self.remove_all_bossbar(&world);
            entity.remove();
        } else {
            self.mob_entity.no_action_time.store(0, Ordering::Relaxed);
        }
    }

    fn can_attack(&self, target: &Entity) -> bool {
        !target
            .entity_type
            .has_tag(&tag::EntityType::MINECRAFT_WITHER_FRIENDS)
    }

    fn get_mob_gravity(&self) -> f64 {
        0.0
    }

    /// `WitherBoss.hurtServer` (`WitherBoss.java:425-457`): ignores damage while the summon
    /// countdown is active, and the wither-friends tag is also used for the boss's blanket
    /// immunity to friendly undead. An accepted hit arms the block-breaking countdown and
    /// hurries the side heads' idle volleys before `super.hurtServer` runs.
    fn pre_damage(&self, damage_type: DamageType, source: Option<&dyn EntityBase>) -> bool {
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_WITHER_IMMUNE_TO)
            || (self.invulnerable_ticks() > 0
                && !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY))
        {
            return false;
        }

        if self.is_powered()
            && source.is_some_and(|source| {
                let source_type = source.get_entity().entity_type;
                source_type == &EntityType::ARROW
                    || source_type == &EntityType::SPECTRAL_ARROW
                    || source_type == &EntityType::WIND_CHARGE
                    || source_type == &EntityType::BREEZE_WIND_CHARGE
            })
        {
            return false;
        }

        if source.is_some_and(|source| {
            source
                .get_entity()
                .entity_type
                .has_tag(&tag::EntityType::MINECRAFT_WITHER_FRIENDS)
        }) {
            return false;
        }

        if self.destroy_blocks_tick.load(Ordering::Relaxed) <= 0 {
            self.destroy_blocks_tick.store(20, Ordering::Relaxed);
        }
        for idle in &self.idle_head_updates {
            idle.fetch_add(3, Ordering::Relaxed);
        }
        true
    }

    /// `WitherBoss.aiStep` movement followed by `WitherBoss.customServerAiStep`.
    fn mob_tick(&self, _caller: &dyn EntityBase) {
        let world = self.mob_entity.living_entity.entity.world.load_full();
        self.ai_step_movement(&world);
        self.custom_server_ai_step(&world);
    }

    /// Clears the boss bar once the wither is dead or gone; vanilla does this from
    /// `stopSeenByPlayer` as the entity stops being tracked.
    fn post_tick(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        if !entity.is_alive() || entity.is_removed() {
            let world = entity.world.load();
            self.remove_all_bossbar(&world);
        }
    }

    /// `WitherBoss.dropCustomDeathLoot` (`WitherBoss.java:459-466`): a nether star with an
    /// extended despawn timer, gated like the rest of the death loot by `shouldDropLoot`
    /// (the `mob_drops` game rule; the wither is a monster, so the baby check never applies).
    fn drop_death_inventory(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        let world = entity.world.load_full();
        if !world.level_info.load().game_rules.mob_drops {
            return;
        }
        let nether_star = ItemEntity::new(
            Entity::new(world.clone(), entity.pos.load(), &EntityType::ITEM),
            ItemStack::new(1, &Item::NETHER_STAR),
        );
        nether_star.set_extended_lifetime();
        world.spawn_entity(Arc::new(nether_star));
    }
}

/// `WitherBoss.WitherDoNothingGoal` (`WitherBoss.java:586-599`).
struct WitherDoNothingGoal;

impl Goal for WitherDoNothingGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        mob.cast_any()
            .downcast_ref::<WitherEntity>()
            .is_some_and(|wither| wither.invulnerable_ticks() > 0)
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK | Controls::JUMP
    }
}

/// `RangedAttackGoal(this, 1.0, 40, 20.0F)` from `WitherBoss.registerGoals`.
struct WitherRangedAttackGoal {
    target: Option<Arc<dyn EntityBase>>,
    attack_time: i32,
    see_time: i32,
}

impl WitherRangedAttackGoal {
    const fn new() -> Self {
        Self {
            target: None,
            attack_time: -1,
            see_time: 0,
        }
    }
}

impl Goal for WitherRangedAttackGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let target = mob.get_mob_entity().get_target();
        if target
            .as_ref()
            .is_some_and(|target| target.get_entity().is_alive())
        {
            self.target = target;
            true
        } else {
            false
        }
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        if let Some(target) = mob.get_mob_entity().get_target()
            && target.get_entity().is_alive()
        {
            self.target = Some(target);
            return true;
        }

        self.target.as_ref().is_some_and(|target| {
            target.get_entity().is_alive()
                && !mob.get_mob_entity().navigator.lock().unwrap().is_idle()
        })
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.attack_time = -1;
        self.see_time = 0;
        mob.get_mob_entity().set_attacking(true);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.target = None;
        self.see_time = 0;
        self.attack_time = -1;
        mob.get_mob_entity().set_attacking(false);
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let entity = mob.get_entity();
        let target_pos = target.get_entity().pos.load();
        let distance_squared = entity.pos.load().squared_distance_to_vec(&target_pos);
        let has_line_of_sight = mob.get_mob_entity().has_line_of_sight(target.as_ref());
        if has_line_of_sight {
            self.see_time += 1;
        } else {
            self.see_time = 0;
        }

        if distance_squared > 400.0 || self.see_time < 5 {
            mob.get_mob_entity()
                .navigator
                .lock()
                .unwrap()
                .set_progress(NavigatorGoal::new(entity.pos.load(), target_pos, 1.0));
        } else {
            mob.get_mob_entity().navigator.lock().unwrap().stop();
        }

        mob.get_mob_entity()
            .look_control
            .lock()
            .unwrap()
            .look_at_entity_with_range(&target, 30.0, 30.0);

        self.attack_time -= 1;
        if self.attack_time == 0 {
            if !has_line_of_sight {
                return;
            }
            let distance = distance_squared.sqrt() / 20.0;
            let _power = distance.clamp(0.1, 1.0);
            // `WitherBoss.performRangedAttack(LivingEntity, float)` fires from the main head.
            if let Some(wither) = mob.cast_any().downcast_ref::<WitherEntity>() {
                wither.perform_ranged_attack_at(0, target.as_ref());
            }
            self.attack_time = 40;
        } else if self.attack_time < 0 {
            self.attack_time = 40;
        }
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}

/// The `WaterAvoidingRandomFlyingGoal` slot from `WitherBoss.registerGoals`.
/// Wither flight is driven by `WitherBoss.aiStep`; this goal supplies the idle drift when there
/// is no combat target instead of handing the flying mob to the ground navigator.
struct WitherRandomFlightGoal {
    cooldown: i32,
}

impl WitherRandomFlightGoal {
    const fn new() -> Self {
        Self { cooldown: 0 }
    }
}

impl Goal for WitherRandomFlightGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        mob.get_mob_entity().get_target().is_none()
            && mob
                .cast_any()
                .downcast_ref::<WitherEntity>()
                .is_some_and(|wither| wither.invulnerable_ticks() == 0)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.can_start(mob)
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.cooldown -= 1;
        if self.cooldown > 0 {
            return;
        }
        let mut rng = mob.get_random();
        let direction = Vector3::new(
            rng.random_range(-1.0..=1.0),
            rng.random_range(-0.5..=0.5),
            rng.random_range(-1.0..=1.0),
        )
        .normalize()
            * 0.1;
        let velocity = mob.get_entity().velocity.load().multiply(0.8, 0.8, 0.8) + direction;
        mob.get_entity().set_velocity(velocity);
        self.cooldown = rng.random_range(20..60);
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }
}

/// `NearestAttackableTargetGoal<LivingEntity>` with the `WITHER_FRIENDS` exclusion from
/// `WitherBoss.LIVING_ENTITY_SELECTOR` (`WitherBoss.java:74-79`).
struct WitherNearestTargetGoal {
    tracker: TrackTargetGoal,
    target: Option<Arc<dyn EntityBase>>,
    target_predicate: TargetPredicate,
}

impl WitherNearestTargetGoal {
    fn new() -> Self {
        Self {
            tracker: TrackTargetGoal::with_default(false),
            target: None,
            target_predicate: TargetPredicate::create_attackable().set_base_max_distance(40.0),
        }
    }

    fn find_target(&mut self, mob: &dyn Mob) {
        let entity = mob.get_entity();
        let world = entity.world.load();
        let mut search_pos = entity.pos.load();
        search_pos.y += entity.get_eye_height();
        let mut candidates: Vec<Arc<dyn EntityBase>> = world
            .get_nearby_entities(search_pos, 40.0)
            .into_values()
            .filter(|candidate| {
                candidate.get_entity().entity_id != entity.entity_id
                    && is_wither_target(candidate.as_ref())
            })
            .collect();
        candidates.sort_by(|a, b| {
            let distance = |candidate: &Arc<dyn EntityBase>| {
                candidate
                    .get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&search_pos)
            };
            distance(a).partial_cmp(&distance(b)).unwrap()
        });

        self.target = None;
        for candidate in candidates {
            let Some(living) = candidate.get_living_entity() else {
                continue;
            };
            if !TrackTargetGoal::is_allied(mob, candidate.as_ref())
                && mob.can_attack(candidate.get_entity())
                && self.target_predicate.test(
                    &world,
                    Some(&mob.get_mob_entity().living_entity),
                    living,
                )
            {
                self.target = Some(candidate);
                break;
            }
        }
    }
}

impl Goal for WitherNearestTargetGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        self.find_target(mob);
        self.target.is_some()
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.tracker.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        mob.set_mob_target(self.target.clone());
        self.tracker.start(mob);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.target = None;
        self.tracker.stop(mob);
    }

    fn controls(&self) -> Controls {
        Controls::TARGET
    }
}

use std::sync::{
    Arc,
    atomic::{AtomicI32, Ordering},
};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::{entity::EntityType, world::WorldEvent};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

use crate::{block::entities::BlockEntity, entity::mob::spawn::finalize_spawn, world::World};

/// The tunable fields of a `BaseSpawner` (BaseSpawner.java:53-59), split from
/// the mutable delay so both the spawner block entity and the spawner minecart
/// can share one `serverTick` implementation.
#[derive(Clone, Copy)]
pub(crate) struct BaseSpawnerConfig {
    pub min_delay: i32,
    pub max_delay: i32,
    pub spawn_count: i32,
    pub spawn_range: i32,
    pub max_nearby_entities: i32,
    pub required_player_range: i32,
}

pub struct MobSpawnerBlockEntity {
    pub position: BlockPos,
    pub delay: AtomicI32,
    pub max_delay: i32,
    pub min_delay: i32,
    pub spawn_count: i32,
    pub spawn_range: i32,
    pub max_nearby_entities: i32,
    pub required_player_range: i32,
    pub entity_type: AtomicCell<Option<&'static EntityType>>,
}

impl MobSpawnerBlockEntity {
    pub const ID: &'static str = "minecraft:mob_spawner";
    pub const DEFAULT_DELAY: i32 = 20;
    pub const DEFAULT_MAX_SPAWN_DELAY: i32 = 800;
    pub const DEFAULT_MIN_SPAWN_DELAY: i32 = 200;
    pub const DEFAULT_SPAWN_COUNT: i32 = 4;
    pub const DEFAULT_SPAWN_RANGE: i32 = 4;
    pub const DEFAULT_MAX_NEARBY_ENTITIES: i32 = 6;
    pub const DEFAULT_REQUIRED_PLAYER_RANGE: i32 = 16;

    #[must_use]
    pub const fn new(position: BlockPos, entity_type: Option<&'static EntityType>) -> Self {
        Self {
            position,
            delay: AtomicI32::new(Self::DEFAULT_DELAY),
            max_delay: Self::DEFAULT_MAX_SPAWN_DELAY,
            min_delay: Self::DEFAULT_MIN_SPAWN_DELAY,
            spawn_count: Self::DEFAULT_SPAWN_COUNT,
            spawn_range: Self::DEFAULT_SPAWN_RANGE,
            max_nearby_entities: Self::DEFAULT_MAX_NEARBY_ENTITIES,
            required_player_range: Self::DEFAULT_REQUIRED_PLAYER_RANGE,
            entity_type: AtomicCell::new(entity_type),
        }
    }

    pub fn write_spawner_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_short("Delay", self.delay.load(Ordering::Relaxed) as i16);
        nbt.put_short("MinSpawnDelay", self.min_delay as i16);
        nbt.put_short("MaxSpawnDelay", self.max_delay as i16);
        nbt.put_short("SpawnCount", self.spawn_count as i16);
        nbt.put_short("SpawnRange", self.spawn_range as i16);
        nbt.put_short("MaxNearbyEntities", self.max_nearby_entities as i16);
        nbt.put_short("RequiredPlayerRange", self.required_player_range as i16);

        if let Some(entity_type) = self.entity_type.load() {
            let mut spawn_entry = NbtCompound::new();

            let mut entity_nbt = NbtCompound::new();
            entity_nbt.put_string("id", format!("minecraft:{}", entity_type.resource_name));

            spawn_entry.put_compound("entity", entity_nbt);

            nbt.put_compound("SpawnData", spawn_entry);
        }
    }
}

impl MobSpawnerBlockEntity {
    pub(crate) const fn config(&self) -> BaseSpawnerConfig {
        BaseSpawnerConfig {
            min_delay: self.min_delay,
            max_delay: self.max_delay,
            spawn_count: self.spawn_count,
            spawn_range: self.spawn_range,
            max_nearby_entities: self.max_nearby_entities,
            required_player_range: self.required_player_range,
        }
    }

    pub fn set_entity_type(&self, entity_type: &'static EntityType) {
        self.entity_type.store(Some(entity_type));
    }
}

impl BlockEntity for MobSpawnerBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn tick(&self, world: &Arc<World>) {
        // For the block form, vanilla's `broadcastEvent` override is
        // `level.blockEvent(pos, this, 1, 0)`; the shared core returns whether
        // vanilla reached a `delay()` call site so the notification stays here.
        if base_spawner_server_tick(
            world,
            self.position,
            &self.delay,
            self.config(),
            self.entity_type.load(),
        ) {
            world.add_synced_block_event(self.position, 1, 0);
        }
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let get_num = |name: &str| nbt.get_int(name);

        let delay = get_num("Delay").unwrap_or(Self::DEFAULT_DELAY);
        let min_delay = get_num("MinSpawnDelay").unwrap_or(Self::DEFAULT_MIN_SPAWN_DELAY);
        let max_delay = get_num("MaxSpawnDelay").unwrap_or(Self::DEFAULT_MAX_SPAWN_DELAY);
        let spawn_count = get_num("SpawnCount").unwrap_or(Self::DEFAULT_SPAWN_COUNT);
        let spawn_range = get_num("SpawnRange").unwrap_or(Self::DEFAULT_SPAWN_RANGE);
        let max_nearby_entities =
            get_num("MaxNearbyEntities").unwrap_or(Self::DEFAULT_MAX_NEARBY_ENTITIES);
        let required_player_range =
            get_num("RequiredPlayerRange").unwrap_or(Self::DEFAULT_REQUIRED_PLAYER_RANGE);

        let entity_type = nbt
            .get_compound("SpawnData")
            .and_then(|data| {
                data.get_compound("entity")
                    .and_then(|entity| entity.get_string("id"))
                    .or_else(|| data.get_string("id"))
            })
            .or_else(|| {
                nbt.get_list("SpawnPotentials")
                    .and_then(|list| list.first())
                    .and_then(|tag| tag.extract_compound())
                    .and_then(|entry| {
                        entry
                            .get_compound("data")
                            .and_then(|data| {
                                data.get_compound("entity")
                                    .and_then(|entity| entity.get_string("id"))
                                    .or_else(|| data.get_string("id"))
                            })
                            .or_else(|| {
                                entry
                                    .get_compound("entity")
                                    .and_then(|entity| entity.get_string("id"))
                            })
                    })
            })
            .or_else(|| nbt.get_string("EntityId"))
            .and_then(EntityType::from_name);

        Self {
            position,
            delay: AtomicI32::new(delay),
            max_delay,
            min_delay,
            spawn_count,
            spawn_range,
            max_nearby_entities,
            required_player_range,
            entity_type: AtomicCell::new(entity_type),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_spawner_nbt(nbt);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut final_nbt = NbtCompound::new();
        final_nbt.put_short("Delay", self.delay.load(Ordering::Relaxed) as i16);
        final_nbt.put_short("MinSpawnDelay", self.min_delay as i16);
        final_nbt.put_short("MaxSpawnDelay", self.max_delay as i16);
        final_nbt.put_short("SpawnCount", self.spawn_count as i16);
        final_nbt.put_short("SpawnRange", self.spawn_range as i16);
        final_nbt.put_short("MaxNearbyEntities", self.max_nearby_entities as i16);
        final_nbt.put_short("RequiredPlayerRange", self.required_player_range as i16);

        if let Some(entity_type) = self.entity_type.load() {
            let mut spawn_entry = NbtCompound::new();

            let mut entity_nbt = NbtCompound::new();
            entity_nbt.put_string("id", format!("minecraft:{}", entity_type.resource_name));

            spawn_entry.put_compound("entity", entity_nbt);

            final_nbt.put_compound("SpawnData", spawn_entry);
        }
        Some(final_nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn spawn_offset(r1: f64, r2: f64, range: f64) -> f64 {
    (r1 - r2) * range
}

/// `BaseSpawner.delay` (BaseSpawner.java:194-200): roll a fresh spawn delay
/// between `minSpawnDelay` and `maxSpawnDelay`.
fn roll_delay(delay: &AtomicI32, config: BaseSpawnerConfig) {
    let next_delay = if config.max_delay <= config.min_delay {
        config.min_delay
    } else {
        config.min_delay + rand::random_range(0..config.max_delay - config.min_delay)
    };
    delay.store(next_delay, Ordering::Relaxed);
}

/// Random spawn position around the spawner (`BaseSpawner.serverTick`, BaseSpawner.java:108-111).
fn random_spawn_pos(pos: Vector3<i32>, spawn_range: f64) -> Vector3<f64> {
    Vector3::new(
        f64::from(pos.x) + spawn_offset(rand::random(), rand::random(), spawn_range) + 0.5,
        f64::from(pos.y + rand::random_range(0..3) - 1),
        f64::from(pos.z) + spawn_offset(rand::random(), rand::random(), spawn_range) + 0.5,
    )
}

/// Core of `BaseSpawner.serverTick` (BaseSpawner.java:88-192), shared by the
/// spawner block entity and the minecart spawner, whose only difference in
/// vanilla is the `broadcastEvent` override (a block event for the block,
/// MinecartSpawner.java:19-21 routes it to an entity event on the cart).
///
/// Returns `true` when vanilla reached one of the three `delay()` call sites
/// (BaseSpawner.java:91, 149, 186); the caller emits the matching event-1
/// notification. The delay reset itself happens here so both callers stay in
/// lockstep with vanilla's ordering.
pub(crate) fn base_spawner_server_tick(
    world: &Arc<World>,
    position: BlockPos,
    delay: &AtomicI32,
    config: BaseSpawnerConfig,
    entity_type: Option<&'static EntityType>,
) -> bool {
    let Some(entity_type) = entity_type else {
        return false;
    };
    // `BaseSpawner.serverTick` (BaseSpawner.java:89) gates the whole tick on
    // `ServerLevel.isSpawnerBlockEnabled`, i.e. the `spawner_blocks_work` game rule
    // (ServerLevel.java:1889-1891). Ordinary spawners ignored it entirely; only the
    // trial spawner honoured it.
    if !world.level_info.load().game_rules.spawner_blocks_work {
        return false;
    }
    if world
        .get_closest_player_where(
            position.to_centered_f64(),
            f64::from(config.required_player_range),
            |player| !player.is_spectator() && player.living_entity.health.load() > 0.0,
        )
        .is_none()
    {
        return false;
    }
    // `BaseSpawner.serverTick` (BaseSpawner.java:88-96): the -1 sentinel only seeds a
    // fresh delay, and the countdown is a separate branch, so the tick the delay
    // reaches 0 is the tick that spawns. Decrementing unconditionally instead made
    // the delay go negative, skipped the 0 tick, and rolled a new delay twice.
    let mut notify = if delay.load(Ordering::Relaxed) == -1 {
        roll_delay(delay, config);
        true
    } else {
        false
    };
    if delay.load(Ordering::Relaxed) > 0 {
        delay.fetch_sub(1, Ordering::Relaxed);
        return notify;
    }
    let mut update_spawns = false;
    for _ in 0..config.spawn_count {
        let pos = position.0;

        let spawn_pos = random_spawn_pos(pos, f64::from(config.spawn_range));
        // `BaseSpawner.serverTick` (BaseSpawner.java:118) tests `getSpawnAABB`, which
        // applies the spawn dimension scale; the raw registry dimensions used before
        // checked a quarter-size box for slimes and magma cubes.
        if !world.is_space_empty(BoundingBox::new_from_pos(
            spawn_pos.x,
            spawn_pos.y,
            spawn_pos.z,
            &crate::world::natural_spawner::spawn_dimensions(entity_type),
        )) {
            continue;
        }
        // `BaseSpawner.serverTick` (BaseSpawner.java:142-151): count the same entity
        // type inside the spawner block inflated by `spawnRange`, ignoring spectators,
        // and give up for this cycle once `maxNearbyEntities` is reached. Without this
        // the spawner ignored its own cap and kept spawning forever.
        let nearby_box = BoundingBox::new(
            Vector3::new(f64::from(pos.x), f64::from(pos.y), f64::from(pos.z)),
            Vector3::new(
                f64::from(pos.x) + 1.0,
                f64::from(pos.y) + 1.0,
                f64::from(pos.z) + 1.0,
            ),
        )
        .expand_all(f64::from(config.spawn_range));
        let nearby = world
            .get_all_at_box(&nearby_box)
            .iter()
            .filter(|entity| {
                !entity.is_spectator() && entity.get_entity().entity_type.id == entity_type.id
            })
            .count();
        if is_nearby_cap_reached(nearby, config.max_nearby_entities) {
            roll_delay(delay, config);
            return true;
        }

        let entity =
            crate::entity::r#type::from_type(entity_type, spawn_pos, world, uuid::Uuid::new_v4());
        // `BaseSpawner.serverTick` (BaseSpawner.java:153) randomises yaw on spawn.
        entity
            .get_entity()
            .set_rotation(rand::random::<f32>() * 360.0, 0.0);

        let mut event = crate::plugin::api::events::entity::spawner_spawn::SpawnerSpawnEvent::new(
            entity.get_entity().entity_id,
            position,
        );
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            // A cancelled spawn counts as a completed attempt, so the spawner goes on its normal
            // cooldown instead of retrying every tick for as long as a plugin keeps cancelling.
            update_spawns = true;
            continue;
        }

        // TODO: support SpawnData NBT (`entity` tag, custom_spawn_rules, equipment). Until then the
        // spawn data is only an id, which is when vanilla finalizes the mob.
        finalize_spawn(&entity, world, None);
        world.spawn_entity(entity.clone());
        // `BaseSpawner.serverTick` (`BaseSpawner.java:169-177`) invokes `Mob.spawnAnim` after
        // the entity has been added to the level.
        if let Some(mob) = entity.get_mob() {
            mob.spawn_anim();
        }
        world.sync_world_event(WorldEvent::ParticlesMobblockSpawn, position, 0);
        update_spawns = true;
    }
    if update_spawns {
        // `if (delay) this.delay(level, pos)` (BaseSpawner.java:185-187): a finished cycle rolls a
        // new delay, otherwise the spawner would act again on the very next tick.
        roll_delay(delay, config);
        notify = true;
    }
    notify
}

/// `BaseSpawner.serverTick` (BaseSpawner.java:148) aborts the whole spawn cycle once the
/// nearby count reaches `maxNearbyEntities`; the comparison is `>=`, not `>`.
const fn is_nearby_cap_reached(nearby: usize, max_nearby_entities: i32) -> bool {
    max_nearby_entities <= 0 || nearby >= max_nearby_entities as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_offset_is_symmetric_around_zero() {
        assert!(spawn_offset(0.1, 0.9, 4.0) < 0.0);
        assert!(spawn_offset(0.9, 0.1, 4.0) > 0.0);
        assert_eq!(spawn_offset(0.5, 0.5, 4.0), 0.0);
    }

    #[test]
    fn nearby_cap_matches_vanilla_boundary() {
        assert!(!is_nearby_cap_reached(5, 6));
        assert!(is_nearby_cap_reached(6, 6));
        assert!(is_nearby_cap_reached(7, 6));
        assert!(is_nearby_cap_reached(0, 0));
    }

    #[test]
    fn nbt_round_trip_preserves_spawner_fields() {
        let position = BlockPos::new(1, 2, 3);
        let entity = MobSpawnerBlockEntity {
            position,
            delay: AtomicI32::new(123),
            max_delay: 900,
            min_delay: 300,
            spawn_count: 5,
            spawn_range: 6,
            max_nearby_entities: 8,
            required_player_range: 12,
            entity_type: AtomicCell::new(None),
        };

        let mut nbt = NbtCompound::new();
        entity.write_nbt(&mut nbt);

        let restored = MobSpawnerBlockEntity::from_nbt(&nbt, position);

        assert_eq!(restored.delay.load(Ordering::Relaxed), 123);
        assert_eq!(restored.max_delay, 900);
        assert_eq!(restored.min_delay, 300);
        assert_eq!(restored.spawn_count, 5);
        assert_eq!(restored.spawn_range, 6);
        assert_eq!(restored.max_nearby_entities, 8);
        assert_eq!(restored.required_player_range, 12);
    }
}

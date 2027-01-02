// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use crate::block::entities::BlockEntity;
use dashmap::DashMap;
use pumpkin_data::chunk::Biome;
use pumpkin_data::item::{BedrockItem, BedrockItemVersion};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::bedrock::client::item_registry::{CItemRegistry, ItemData};
use pumpkin_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};
use pumpkin_protocol::bedrock::client::{
    CBiomeDefinitionList, CJigsawStructureData, CVoxelShapes, block_actor_data::CBlockActorData,
};
use pumpkin_protocol::bedrock::network_item::NetworkItemDescriptor;
use pumpkin_protocol::codec::data_component::data_to_proto_sound;
use pumpkin_world::generation::proto_chunk::GenerationCache;
use rayon::prelude::*;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Weak};
use std::{
    collections::{BTreeMap, HashMap},
    sync::atomic::{AtomicI32, AtomicU8, Ordering},
};
use tracing::{debug, error, info, trace, warn};

mod active_chunks;
pub mod brightness;
pub mod chunker;
#[cfg(test)]
mod entity_storage_tests;
pub mod explosion;
pub mod game_event;
pub mod loot;
pub mod map;
pub mod portal;
pub mod random_sequences;
pub mod stopwatches;
#[cfg(test)]
pub mod test_support;
pub mod time;
pub mod villager_poi;

use crate::block::{HandlePrecipitationArgs, Precipitation, RandomTickArgs};
use crate::world::chunker::is_within_chebyshev_distance;
use crate::world::loot::LootContextParameters;
use crate::{block::BlockEvent, entity::item::ItemEntity};
use crate::{
    block::{
        self,
        registry::BlockRegistry,
        {OnNeighborUpdateArgs, OnScheduledTickArgs},
    },
    command::client_suggestions,
    entity::{Entity, EntityBase, RemovalReason, mob::Mob, player::Player, r#type::from_type},
    error::PumpkinError,
    net::{
        ClientPlatform,
        bedrock::BedrockClient,
        java::{ChunkLightExt, JavaClient},
    },
    plugin::{
        block::block_break::BlockBreakEvent,
        player::{
            player_change_world::PlayerChangeWorldEvent, player_join::PlayerJoinEvent,
            player_leave::PlayerLeaveEvent, player_respawn::PlayerRespawnEvent,
        },
    },
    server::Server,
};
use active_chunks::{ActiveChunkTracker, ActivePlayerArea};
use arc_swap::ArcSwap;
use border::Worldborder;
pub use explosion::{
    BlockInteraction, DefaultExplosionDamageCalculator, Explosion, ExplosionDamageCalculator,
    ExplosionInteraction, SimpleExplosionDamageCalculator,
};
use pumpkin_config::BasicConfiguration;
use pumpkin_data::block_properties::{SnowLikeProperties, blocks_movement, is_air};
use pumpkin_data::block_rotation::{Mirror, Rotation};
use pumpkin_data::chunk_gen_settings::GenerationSettings;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::MobCategory;
use pumpkin_data::fluid::{Falling, FluidProperties, FluidState};
use pumpkin_data::game_rules::{GameRule, GameRuleValue};
use pumpkin_data::{
    Block, BlockId, BlockStateId,
    entity::{EntityStatus, EntityType},
    fluid::Fluid,
    item_stack::ItemStack,
    particle::Particle,
    sound::{Sound, SoundCategory},
    sound_id_remap::remap_sound_id_for_version,
    world::{RAW, WorldEvent},
};
use pumpkin_data::{
    BlockDirection, BlockState, HorizontalFacingExt,
    block_properties::{ChestLikeProperties, ChestType},
    tag::{self, Taggable},
    translation,
};
use pumpkin_inventory::crafting::recipe_provider::RecipeProvider;
use pumpkin_inventory::screen_handler::InventoryPlayer;
use pumpkin_inventory::{Clearable, Inventory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::bedrock::client::set_actor_data::{CSetActorData, PropertySyncData};
use pumpkin_protocol::bedrock::client::start_game::{CStartGame, ServerTelemetryData};
use pumpkin_protocol::java::client::play::{
    CBlockUpdate, CDisguisedChatMessage, CExplosion, CLightUpdate, CRespawn, CSetBlockDestroyStage,
    CWorldEvent, PlayerSpawnData,
};
use pumpkin_protocol::java::client::play::{
    CPlayerSpawnPosition, CRecipeBookAdd, CRecipeBookSettings, CSystemChatMessage,
};
use pumpkin_protocol::{
    BClientPacket, ClientPacket, IdOr, SoundEvent,
    bedrock::{
        client::{
            block_event::CBlockEvent as CBedrockBlockEvent,
            common::BuildPlatform,
            creative_content::{
                CCreativeContent, CreativeCategory, CreativeGroupInfoPayload,
                CreativeItemEntryPayload,
            },
            level_sound_event::CLevelSoundEvent,
            player_list::{CPlayerList, PlayerListEntry, Skin},
            remove_actor::CRemoveActor,
            start_game::{Experiments, GamePublishSetting, LevelSettings},
            update_attributes::{AttributeData, CUpdateAttributes},
        },
        server::{
            actor_event::{ActorEventID, SActorEvent},
            text::SText,
        },
    },
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    java::{
        self,
        client::play::{
            CBlockEntityData, CDamageEvent, CEntityStatus, CGameEvent, CLogin, CMultiBlockUpdate,
            CPlayerInfoUpdate, CRemoveEntities, CRemovePlayerInfo, CSetSelectedSlot, CSoundEffect,
            GameEvent, InitChat, PlayerAction, PlayerInfoFlags,
        },
        server::play::SChatMessage,
    },
};
use pumpkin_world::world_info::data_files::WorldBorderData;

type RayShapeCheck =
    fn(&World, &BlockPos, Vector3<f64>, Vector3<f64>) -> (bool, Option<BlockDirection>);
use pumpkin_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::client::play::{
        CBlockEvent, CParticle, CRemoveMobEffect, CSetEquipment, CUpdateMobEffect,
    },
};
use pumpkin_util::resource_location::ResourceLocation;
use pumpkin_util::text::{TextComponent, color::NamedColor};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_util::{
    Difficulty, GameMode,
    math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3},
};
use pumpkin_util::{
    math::{get_section_cord, position::chunk_section_from_pos, vector2::Vector2},
    random::{RandomImpl, get_seed, xoroshiro128::Xoroshiro},
};
use pumpkin_world::world::{GetBlockError, WorldPortalExt};
use pumpkin_world::{
    CURRENT_BEDROCK_MC_VERSION, biome,
    chunk::{io::Dirtiable, palette::bedrock_water_state},
};
use pumpkin_world::{chunk::ChunkData, world::BlockAccessor};
use pumpkin_world::{
    level::{EntityStorage, Level},
    tick::{OrderedTick, TickPriority},
};
pub use pumpkin_world::{world::BlockFlags, world_info::LevelData};
use rand::seq::SliceRandom;
use rand::{RngExt, rng};
use scoreboard::Scoreboard;
use time::LevelTime;

pub mod block_placer;
pub mod border;
pub mod bossbar;
pub mod custom_bossbar;
pub mod custom_spawners;
pub mod dragon_fight;
pub mod end_podium;
pub mod entity_tracker;
pub mod environment;
pub mod feature_placer;
pub mod natural_spawner;
pub mod raid;
pub mod scoreboard;
pub mod spawn_finder;
pub mod village_poi;
pub mod weather;

pub use environment::EnvironmentAttributes;
pub use pumpkin_data::environment_attribute::{Activity, MoonPhase};

use crate::world::natural_spawner::{SpawnState, spawn_for_chunk};
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::effect::StatusEffect;
use pumpkin_world::chunk::ChunkHeightmapType::{self, MotionBlocking};
use uuid::Uuid;
use weather::Weather;

type FlowingFluidProperties = pumpkin_data::fluid::FlowingWaterLikeFluidProperties;

use rustc_hash::{FxHashMap, FxHashSet};

/// The highest light level a block position can have, vanilla `LightLayer#getMaxLightLevel`.
const MAX_LIGHT_LEVEL: u8 = 15;

fn comparator_notification_target(
    direct_position: BlockPos,
    direction_offset: Vector3<i32>,
    direct_block: &Block,
    direct_state: &BlockState,
    through_conductor_block: &Block,
) -> Option<BlockPos> {
    if direct_block == &Block::COMPARATOR {
        Some(direct_position)
    } else if direct_state.is_solid_block() && through_conductor_block == &Block::COMPARATOR {
        Some(direct_position.offset(direction_offset))
    } else {
        None
    }
}

// `FlowingFluid.affectsFlow` accepts empty neighbors as well as the same fluid
// (`FlowingFluid.java:55-64, 102-104`).
fn fluid_affects_flow(neighbor: &Fluid, fluid: &Fluid) -> bool {
    neighbor == &Fluid::EMPTY || neighbor.matches_type(fluid)
}

/// Vanilla also runs the removal hook when the replacement remains a rail block, because rail
/// state changes need the same support notifications (`LevelChunk.java:304-320`).
fn block_change_needs_removal_hook(old_block: &Block, new_block: &Block) -> bool {
    old_block != new_block || new_block.has_tag(&tag::Block::MINECRAFT_RAILS)
}

// Vanilla Level.setBlockState only sends the block update when flag 2 is present
// (`Level.java:238-248`), which is the live equivalent of ChunkHolder.blockChanged.
const fn should_notify_block_listeners(flags: BlockFlags) -> bool {
    flags.contains(BlockFlags::NOTIFY_LISTENERS)
}

/// Runs one vanilla chunk-tick phase in collection order.
///
/// Vanilla runs all scheduled block ticks, then scheduled fluid ticks, and finally chunk random
/// ticks. Serial execution makes writes from an earlier tick observable to the next tick in the
/// same world tick.
fn run_chunk_tick_phase<T, F>(ticks: impl IntoIterator<Item = T>, mut run: F)
where
    F: FnMut(T),
{
    for tick in ticks {
        run(tick);
    }
}

fn bedrock_chest_block_actor(state_id: BlockStateId, position: BlockPos) -> Option<NbtCompound> {
    let (block, _) = BlockState::from_id_with_block(state_id);
    if !block.has_tag(&pumpkin_data::tag::Block::C_CHESTS_WOODEN)
        && !block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_COPPER_CHESTS)
    {
        return None;
    }

    // Block actor tags describe the chest itself. Container contents are synchronized
    // through inventory packets and must not be exposed in chunk data.
    let mut nbt = NbtCompound::new();
    nbt.put_string("id", "Chest".to_string());
    nbt.put_int("x", position.0.x);
    nbt.put_int("y", position.0.y);
    nbt.put_int("z", position.0.z);
    nbt.put_bool("isMovable", true);

    let properties = ChestLikeProperties::from_state_id(state_id);
    if properties.r#type != ChestType::Single {
        let direction = if properties.r#type == ChestType::Left {
            properties.facing.rotate_clockwise()
        } else {
            properties.facing.rotate_counter_clockwise()
        };
        let pair = position.offset(direction.to_offset());
        nbt.put_int("pairx", pair.0.x);
        nbt.put_int("pairz", pair.0.z);
        if properties.r#type == ChestType::Right {
            nbt.put_bool("pairlead", true);
        }
    }

    Some(nbt)
}

impl PumpkinError for GetBlockError {
    fn is_kick(&self) -> bool {
        false
    }

    fn severity(&self) -> tracing::Level {
        tracing::Level::WARN
    }

    fn client_kick_reason(&self) -> Option<String> {
        None
    }
}

/// Represents a Minecraft world, containing entities, players, and the underlying level data.
///
/// Each dimension (Overworld, Nether, End) typically has its own `World`.
///
/// **Key Responsibilities:**
///
/// - Manages the `Level` instance for handling chunk-related operations.
/// - Stores and tracks active `Player` entities within the world.
/// - Provides a central hub for interacting with the world's entities and environment.
pub struct World {
    /// Represents the World's Unique Identifier
    pub uuid: Uuid,
    /// The underlying level, responsible for chunk management and terrain generation.
    pub level: Arc<Level>,
    pub level_info: Arc<ArcSwap<LevelData>>,
    /// A map of active players within the world, keyed by their unique UUID.
    pub players: ArcSwap<Vec<Arc<Player>>>,
    /// A map of active entities within the world, keyed by their unique UUID.
    /// This does not include players.
    pub entities: ArcSwap<Vec<Arc<dyn EntityBase>>>,
    /// The world's scoreboard, used for tracking scores, objectives, and display information.
    /// Shared scoreboard across all dimensions.
    pub scoreboard: Arc<std::sync::Mutex<Scoreboard>>,
    /// The world's worldborder, defining the playable area and controlling its expansion or contraction.
    pub worldborder: std::sync::Mutex<Worldborder>,
    /// The world's time, including counting ticks for weather, time cycles, and statistics.
    pub level_time: std::sync::Mutex<LevelTime>,
    /// How much the sky light is dimmed by the time of day, from `0` at
    /// midday to `11` at night.
    pub sky_darken: AtomicU8,
    /// The type of dimension the world is in.
    pub dimension: Dimension,
    pub sea_level: i32,
    pub min_y: i32,
    /// The world's weather, including rain and thunder levels.
    pub weather: std::sync::Mutex<Weather>,
    /// Block Behaviour
    pub block_registry: Arc<BlockRegistry>,
    pub server: Weak<Server>,
    synced_block_event_queue: std::sync::Mutex<Vec<BlockEvent>>,
    /// A map of unsent block changes, keyed by block position.
    unsent_block_changes: std::sync::Mutex<HashMap<BlockPos, BlockStateId>>,
    /// Generation of the most recent mutation at each block position.
    block_mutation_versions: DashMap<BlockPos, u64>,
    /// Persisted vanilla POI storage for portal and villager lookups.
    pub portal_poi: std::sync::Mutex<portal::PortalPoiStorage>,
    /// Villager job sites and their current owners.
    pub villager_poi: std::sync::Mutex<villager_poi::VillagerPoiStorage>,
    /// Active raids for this world (`Raids` `SavedData` in vanilla).
    pub raids: std::sync::Mutex<raid::Raids>,
    /// End Dragon fight manager (only present in `THE_END` dimension).
    pub dragon_fight: Option<std::sync::Mutex<dragon_fight::DragonFight>>,
    pub spawn_state: ArcSwap<SpawnState>,
    /// Snapshot of the ticking chunks, replaced by [`World::update_active_chunks`] only when the
    /// set changed. Lock-free on purpose: the tick keeps it while block and entity code reads it
    /// again or, through `/forceload`, updates it.
    pub active_chunks: ArcSwap<FxHashSet<Vector2<i32>>>,
    active_chunk_tracker: std::sync::Mutex<ActiveChunkTracker>,
    /// Block entities indexed by chunk, so ticking only visits the currently
    /// active chunks instead of scanning every loaded block entity each tick.
    pub block_entities: DashMap<Vector2<i32>, FxHashMap<BlockPos, Arc<dyn BlockEntity>>>,
    /// Registered game event listeners (sculk sensors, and future consumers such as
    /// the Warden or Allays). See `world::game_event` module docs for the deliberate
    /// flat-registry simplification vs. vanilla's per-chunk-section sharding.
    pub game_event_listeners: std::sync::Mutex<Vec<Arc<dyn game_event::GameEventListener>>>,
    /// Positions with a block scheduled tick collected into the current game tick's batch but
    /// not yet dispatched. Mirrors vanilla `LevelTicks.toRunThisTickSet` (`willTickThisTick`):
    /// entries are removed the moment they're picked to run, unlike `hasScheduledTick`, which
    /// only reflects ticks still pending in the scheduler.
    block_ticks_this_tick: std::sync::Mutex<FxHashSet<(BlockPos, BlockId)>>,
    /// Vanilla's per-level `RECENT_TOGGLES` map for `RedstoneTorchBlock` burnout tracking.
    redstone_torch_toggles:
        std::sync::Mutex<crate::block::blocks::redstone::redstone_torch::RecentToggles>,
    /// Countdown state for the custom per-tick spawners (`PhantomSpawner`,
    /// `CatSpawner`, `WanderingTraderSpawner`). See `world::custom_spawners`.
    pub phantom_spawn_tick: AtomicI32,
    pub cat_spawn_tick: AtomicI32,
    pub trader_tick_delay: AtomicI32,
    pub trader_spawn_delay: AtomicI32,
    pub trader_spawn_chance: AtomicI32,
    /// Per-level state of the village siege spawner (`VillageSiege`).
    /// See `world::custom_spawners::VillageSiegeState`.
    pub village_siege: custom_spawners::VillageSiegeState,
    pending_block_entity_migrations: crossbeam::queue::SegQueue<Vector2<i32>>,
    /// Persistent custom data for the world (matching Bukkit's `PersistentDataHolder`)
    pub custom_data: std::sync::Mutex<NbtCompound>,
    /// Persistent custom data for block entities at specific positions
    pub custom_block_entity_data: DashMap<BlockPos, NbtCompound>,
    /// The generic `components` map of block entities (`BlockEntity.components`,
    /// `BlockEntity.java:49`), kept in its serialized form: the item components that
    /// `applyComponents` did not consume as implicit ones, plus whatever a loaded chunk carried
    /// under `components`. It is written back next to the entity's own fields.
    block_entity_components: DashMap<BlockPos, NbtCompound>,
    /// Entity tracker responsible for tracking entity visibility and sending delta/status packets to watchers.
    pub entity_tracker: entity_tracker::EntityTracker,
}

#[derive(Clone, Copy)]
pub(crate) enum BlockBreakingProgress {
    Start { stage: i32, speed: f32 },
    Update { stage: i32, speed: Option<f32> },
    Stop,
}

impl PartialEq for World {
    fn eq(&self, other: &Self) -> bool {
        self.uuid == other.uuid
    }
}

impl Eq for World {}

/// A predicate run against the world before a block placement is committed.
pub type BlockPlacementValidator = Arc<dyn Fn(&World) -> bool + Send + Sync>;

impl World {
    const TAB_LIST_ADD_FLAGS: u8 = PlayerInfoFlags::ADD_PLAYER.bits()
        | PlayerInfoFlags::UPDATE_LISTED.bits()
        | PlayerInfoFlags::UPDATE_GAME_MODE.bits()
        | PlayerInfoFlags::UPDATE_LATENCY.bits()
        | PlayerInfoFlags::UPDATE_LIST_PRIORITY.bits()
        | PlayerInfoFlags::UPDATE_HAT.bits();

    pub async fn get_block_state_id_async(&self, position: &BlockPos) -> BlockStateId {
        if !self.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level
            .get_or_fetch_chunk(chunk_coordinate, |chunk| {
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .unwrap_or(Block::AIR.default_state.id)
            })
            .await
    }

    pub async fn get_block_state_async(&self, position: &BlockPos) -> &'static BlockState {
        let id = self.get_block_state_id_async(position).await;
        BlockState::from_id(id)
    }

    pub async fn get_heightmap_height_async(
        &self,
        height_map: ChunkHeightmapType,
        x: i32,
        z: i32,
    ) -> i32 {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .get_or_fetch_chunk(chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .await
    }

    #[must_use]
    pub fn load(
        level: Arc<Level>,
        level_info: Arc<ArcSwap<LevelData>>,
        scoreboard: Arc<std::sync::Mutex<Scoreboard>>,
        dimension: Dimension,
        block_registry: Arc<BlockRegistry>,
        server: Weak<Server>,
    ) -> Self {
        let generation_settings = GenerationSettings::from_dimension(&dimension);
        let persisted_level_info = level_info.load();
        let mut level_time = LevelTime::with_time_of_day(persisted_level_info.day_time);
        level_time.load_from(
            persisted_level_info.day_time,
            persisted_level_info.game_time,
        );
        let weather = Weather::from_persisted(
            persisted_level_info.clear_weather_time,
            persisted_level_info.rain_time,
            persisted_level_info.raining,
            persisted_level_info.thunder_time,
            persisted_level_info.thundering,
        );
        // Vanilla stores the border as the `minecraft:world_border` saved data
        // (`WorldBorder.java:25-27`); `LevelData` carries it in from there.
        let worldborder = Worldborder::from_settings(&WorldBorderData {
            center_x: persisted_level_info.border_center_x,
            center_z: persisted_level_info.border_center_z,
            damage_per_block: persisted_level_info.border_damage_per_block,
            safe_zone: persisted_level_info.border_safe_zone,
            warning_blocks: persisted_level_info.border_warning_blocks as i32,
            warning_time: persisted_level_info.border_warning_time as i32,
            size: persisted_level_info.border_size,
            lerp_time: persisted_level_info.border_size_lerp_time,
            lerp_target: persisted_level_info.border_size_lerp_target,
        });
        drop(persisted_level_info);

        // Load portal POI from disk (PoiStorage::new automatically loads from disk if files exist)
        let portal_poi = portal::PortalPoiStorage::new(level.level_folder.poi_folder.clone());
        let dragon_fight = (dimension.minecraft_name == Dimension::THE_END.minecraft_name)
            .then(|| std::sync::Mutex::new(dragon_fight::DragonFight::new()));

        let custom_data_path = level
            .level_folder
            .root_folder
            .join("pumpkin_custom_data.nbt");
        let custom_data = if custom_data_path.exists()
            && let Ok(bytes) = std::fs::read(&custom_data_path)
            && let Ok(nbt) = pumpkin_nbt::Nbt::read_unnamed(
                &mut pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut std::io::Cursor::new(
                    bytes,
                )),
            ) {
            nbt.root_tag
        } else {
            NbtCompound::new()
        };

        Self {
            uuid: Uuid::new_v4(),
            level,
            level_info,
            players: ArcSwap::new(Arc::new(Vec::new())),
            entities: ArcSwap::new(Arc::new(Vec::new())),
            scoreboard,
            worldborder: std::sync::Mutex::new(worldborder),
            level_time: std::sync::Mutex::new(level_time),
            sky_darken: AtomicU8::new(0),
            dimension,
            weather: std::sync::Mutex::new(weather),
            block_registry,
            sea_level: generation_settings.sea_level,
            min_y: i32::from(generation_settings.shape.min_y),
            synced_block_event_queue: std::sync::Mutex::new(Vec::new()),
            unsent_block_changes: std::sync::Mutex::new(HashMap::new()),
            block_mutation_versions: DashMap::new(),
            portal_poi: std::sync::Mutex::new(portal_poi),
            villager_poi: std::sync::Mutex::new(villager_poi::VillagerPoiStorage::default()),
            raids: std::sync::Mutex::new(raid::Raids::new()),
            dragon_fight,
            spawn_state: ArcSwap::new(Arc::new(SpawnState::empty())),
            active_chunks: ArcSwap::new(Arc::new(FxHashSet::default())),
            active_chunk_tracker: std::sync::Mutex::new(ActiveChunkTracker::default()),
            server,
            block_entities: DashMap::new(),
            game_event_listeners: std::sync::Mutex::new(Vec::new()),
            block_ticks_this_tick: std::sync::Mutex::new(FxHashSet::default()),
            redstone_torch_toggles: std::sync::Mutex::new(
                crate::block::blocks::redstone::redstone_torch::RecentToggles::default(),
            ),
            phantom_spawn_tick: AtomicI32::new(0),
            cat_spawn_tick: AtomicI32::new(0),
            trader_tick_delay: AtomicI32::new(1200),
            trader_spawn_delay: AtomicI32::new(24000),
            trader_spawn_chance: AtomicI32::new(25),
            village_siege: custom_spawners::VillageSiegeState::new(),
            pending_block_entity_migrations: crossbeam::queue::SegQueue::new(),
            custom_data: std::sync::Mutex::new(custom_data),
            custom_block_entity_data: DashMap::new(),
            block_entity_components: DashMap::new(),
            entity_tracker: entity_tracker::EntityTracker::new(),
        }
    }

    pub fn register_game_event_listener(&self, listener: Arc<dyn game_event::GameEventListener>) {
        self.game_event_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(listener);
    }

    pub fn unregister_game_event_listener_at(&self, pos: &BlockPos) {
        self.game_event_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).retain(|listener| {
            !matches!(listener.listener_source(), game_event::PositionSource::Block(listener_pos) if listener_pos == *pos)
        });
    }

    /// Removes any registered listener whose `PositionSource` is the given entity. Entity-backed
    /// listeners (e.g. Warden/Allay vibration listeners) have no other removal hook, unlike
    /// block-backed ones which are unregistered when their block entity is torn down; without
    /// this, a despawned mob's listener would sit dead but never removed from the flat registry
    /// (see `game_event/mod.rs` module doc comment on the vanilla per-chunk-section registry this
    /// replaces). Called from `remove_entity` below.
    pub fn unregister_game_event_listener_for_entity(&self, uuid: uuid::Uuid) {
        self.game_event_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).retain(|listener| {
            !matches!(listener.listener_source(), game_event::PositionSource::Entity(listener_uuid) if listener_uuid == uuid)
        });
    }

    pub fn update_active_chunks(&self) {
        let server = self.server.upgrade();
        // `ChunkMap.skipPlayer`: only spectators with `spectatorsGenerateChunks` off (it
        // defaults to on) are left out of the distance manager's ticking area.
        let spectators_generate_chunks =
            self.level_info.load().game_rules.spectators_generate_chunks;
        let mut forced_chunks = FxHashSet::default();
        self.level.extend_with_forced_chunks(&mut forced_chunks);

        let mut tracker = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut newly_active = Vec::new();
        let mut current_players = FxHashSet::default();
        for player in self.players.load().iter() {
            if player.is_spectator() && !spectators_generate_chunks {
                continue;
            }
            let simulation_distance =
                server
                    .as_ref()
                    .map_or(10, |server| match player.client.as_ref() {
                        ClientPlatform::Java(_) => server
                            .advanced_config
                            .networking
                            .java
                            .simulation_distance
                            .get(),
                        ClientPlatform::Bedrock(_) => server
                            .advanced_config
                            .networking
                            .bedrock
                            .simulation_distance
                            .get(),
                    });
            let id = player.gameprofile.id;
            current_players.insert(id);
            tracker.update_player(
                id,
                ActivePlayerArea {
                    center: player.get_entity().chunk_pos.load(),
                    simulation_distance: i32::from(simulation_distance),
                },
                &mut newly_active,
            );
        }
        tracker.retain_players(&current_players);
        tracker.sync_forced_chunks(&forced_chunks, &mut newly_active);

        let mut pending_migrations = FxHashSet::default();
        for pos in newly_active {
            if self.level.is_chunk_loaded(&pos) && tracker.set_loaded(pos) {
                pending_migrations.insert(pos);
            }
        }
        for change in self.level.loaded_chunk_changes() {
            match change {
                pumpkin_world::level::LoadedChunkChange::Loaded(pos) => {
                    // A chunk that was unloaded and loaded again since the last update is still
                    // listed as loaded, but its block entities have to be woken again.
                    if self.level.is_chunk_loaded(&pos) && tracker.is_active(pos) {
                        tracker.set_loaded(pos);
                        pending_migrations.insert(pos);
                    }
                }
                pumpkin_world::level::LoadedChunkChange::Unloaded(pos) => {
                    if !self.level.is_chunk_loaded(&pos) {
                        tracker.set_unloaded(pos);
                    }
                }
            }
        }
        while let Some(pos) = self.pending_block_entity_migrations.pop() {
            if tracker.is_active(pos) && self.level.is_chunk_loaded(&pos) {
                pending_migrations.insert(pos);
            }
        }
        let spawnable_chunks = tracker.loaded_active_chunk_count() as i32;
        if let Some(active_chunks) = tracker.take_changed_snapshot() {
            self.active_chunks.store(Arc::new(active_chunks));
        }
        drop(tracker);

        for pos in pending_migrations {
            self.migrate_pending_block_entities(pos);
        }

        self.spawn_state.store(Arc::new(SpawnState::new(
            spawnable_chunks,
            &self.entities,
            self,
        )));
    }

    pub fn get_lighting_config(&self) -> LightingEngineConfig {
        self.server
            .upgrade()
            .map(|s| s.advanced_config.world.lighting)
            .unwrap_or_default()
    }

    /// Get the world folder name (e.g., `world`, `world_nether`, `world_the_end`).
    /// Falls back to "world" if the name cannot be determined.
    pub fn get_world_name(&self) -> &str {
        self.level
            .level_folder
            .root_folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("world")
    }

    /// The per-save (not per-dimension) root directory vanilla calls the "world path", used
    /// as the base for `LevelResource.GENERATED_DIR` (`generated`) among other shared data.
    ///
    /// The nether/end store their region files under `<world>/DIM-1` and `<world>/DIM1`
    /// (see `pumpkin_world::dimension::into_level`), so `level_folder.root_folder` is
    /// dimension-specific; this walks back up to the shared save root the same way
    /// `Level::from_root_folder`'s local `main_folder` does.
    pub fn save_root_folder(&self) -> std::path::PathBuf {
        let root = &self.level.level_folder.root_folder;
        if self.dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name {
            root.clone()
        } else {
            root.parent().unwrap_or(root).to_path_buf()
        }
    }

    /// Returns the configured shared world spawn block position and rotation.
    #[must_use]
    pub fn get_spawn_location(&self) -> (BlockPos, f32, f32) {
        let level_info = self.level_info.load();
        (
            BlockPos::new(level_info.spawn_x, level_info.spawn_y, level_info.spawn_z),
            level_info.spawn_yaw,
            level_info.spawn_pitch,
        )
    }

    pub async fn shutdown(&self) {
        let chunks: Vec<Vector2<i32>> = self
            .block_entities
            .iter()
            .map(|chunk_block_entities| *chunk_block_entities.key())
            .collect();
        for chunk_pos in chunks {
            self.save_block_entities(chunk_pos);
        }

        // Save portal POI to disk
        let save_result = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_all();
        if let Err(e) = save_result {
            error!("Failed to save portal POI: {e}");
        }

        // Scoreboard is global and saved by Server::shutdown() (vanilla: single global scoreboard)

        // The generator adds the animals of new chunks until it is stopped.
        self.level.stop_tasks().await;
        self.snapshot_entities();
        self.level.shutdown().await;
    }

    /// The NBT a live entity is stored with, or `None` if it is not stored at all.
    ///
    /// The world's entity list is the truth for every entity in it. A chunk record may still hold
    /// an older copy, because records are only brought up to date by a snapshot
    /// ([`Self::snapshot_entities`]) and on unload. So the result has to replace what the record
    /// says about the entity; adding it would leave two copies.
    fn save_entity(entity: &dyn EntityBase) -> Option<NbtCompound> {
        // Vanilla `Entity.saveAsPassenger` refuses to serialize a type whose
        // `EntityType.canSerialize()` is false, and `EnderDragonPart` additionally
        // overrides `shouldBeSaved()` to false.
        if !entity.should_be_saved() || entity.get_entity().is_removed() {
            return None;
        }
        Some(crate::entity::save_entity_nbt(entity))
    }

    /// The chunk an entity is stored in, and in which the tracker looks for it. Not
    /// `Entity::chunk_pos`: minecarts and projectiles move without updating it, and a logout
    /// vehicle among them would not be found in the chunk its rider receives.
    fn storage_chunk(entity: &dyn EntityBase) -> Vector2<i32> {
        BlockPos::floored_v(entity.get_entity().pos.load()).chunk_position()
    }

    /// Brings the entity records of all chunks up to date in memory. `Level::save_entity_chunks`
    /// writes them.
    ///
    /// Entities may move and merge while this reads them one by one, so while the world ticks it
    /// has to be called from the tick.
    fn snapshot_entities(&self) {
        let mut storage = self.level.entity_storage();
        let mut entities: FxHashMap<Vector2<i32>, Vec<NbtCompound>> = FxHashMap::default();
        for entity in self.entities.load().iter() {
            if let Some(nbt) = Self::save_entity(entity.as_ref()) {
                entities
                    .entry(Self::storage_chunk(entity.as_ref()))
                    .or_default()
                    .push(nbt);
            }
        }
        storage.store_snapshot(entities);
    }

    /// Serializes the live block entities of a chunk back into that chunk's block
    /// entity data. The live map is the source of truth while a chunk is loaded -
    /// `get_block_entity` takes the saved NBT out of the chunk when it wakes an
    /// entity up - so this has to run before the chunk is dropped, or everything
    /// the entity did since it was loaded is lost.
    fn save_block_entities(&self, chunk_pos: Vector2<i32>) {
        let Some(block_entities) = self
            .block_entities
            .get(&chunk_pos)
            .map(|chunk_block_entities| chunk_block_entities.values().cloned().collect::<Vec<_>>())
        else {
            return;
        };

        for block_entity in block_entities {
            let nbt = self.save_block_entity_with_metadata(block_entity.as_ref());
            self.add_block_entity_nbt(block_entity.get_position(), &nbt);
        }
    }

    /// `BlockEntity.saveWithFullMetadata` (`BlockEntity.java:110-139`): everything a block
    /// entity persists, including its id, position and `components`.
    #[must_use]
    pub fn save_block_entity_with_metadata(&self, block_entity: &dyn BlockEntity) -> NbtCompound {
        let position = block_entity.get_position();
        let mut nbt = NbtCompound::new();
        block_entity.write_internal(&mut nbt);
        if let Some(custom_data) = self.custom_block_entity_data.get(&position)
            && !custom_data.is_empty()
        {
            nbt.put_compound("PumpkinCustomData", custom_data.clone());
        }
        // `BlockEntity.saveWithoutMetadata` stores `components` after `saveAdditional`
        // (`BlockEntity.java:136-139`).
        if let Some(components) = self.get_block_entity_components(&position) {
            nbt.put_compound("components", components);
        }
        nbt
    }

    /// Loads `nbt` into the block entity at `block_pos`, as `BlockDataAccessor.setData`
    /// (`BlockDataAccessor.java`) does: `loadWithComponents`, `setChanged` and a block update.
    /// The tag cannot change the entity's type or position. Returns `false` if there is no
    /// block entity to load into.
    pub fn load_block_entity_data(
        self: &Arc<Self>,
        block_pos: BlockPos,
        nbt: &NbtCompound,
    ) -> bool {
        let Some(current) = self.get_block_entity(&block_pos) else {
            return false;
        };
        let mut nbt = nbt.clone();
        nbt.put_string("id", current.resource_location().to_string());
        nbt.put_int("x", block_pos.0.x);
        nbt.put_int("y", block_pos.0.y);
        nbt.put_int("z", block_pos.0.z);
        let Some(entity) = crate::block::entities::block_entity_from_nbt_at(&nbt, block_pos) else {
            return false;
        };

        // Block entities are rebuilt from their tag rather than changed in place, so an open
        // screen would keep moving items in and out of the replaced one. A double chest can be
        // open through its other half.
        self.close_container_screens_at(&block_pos);
        let block = self.get_block(&block_pos);
        let is_copper_chest = block.has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS);
        if block == &Block::CHEST || block == &Block::TRAPPED_CHEST || is_copper_chest {
            for direction in BlockDirection::horizontal() {
                self.close_container_screens_at(&block_pos.offset(direction.to_offset()));
            }
        }

        // The containers notice in their tick that the last viewer left, and the replaced one
        // never ticks again: close the lid or the barrel now.
        if [
            &Block::CHEST,
            &Block::TRAPPED_CHEST,
            &Block::BARREL,
            &Block::ENDER_CHEST,
        ]
        .contains(&block)
            || is_copper_chest
            || block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
        {
            current.tick(self);
        }

        match nbt.get_compound("PumpkinCustomData") {
            Some(custom_data) => {
                self.custom_block_entity_data
                    .insert(block_pos, custom_data.clone());
            }
            None => {
                self.custom_block_entity_data.remove(&block_pos);
            }
        }
        self.set_block_entity_components(
            &block_pos,
            nbt.get_compound("components").cloned().unwrap_or_default(),
        );
        self.block_entities
            .entry(block_pos.chunk_position())
            .or_default()
            .insert(block_pos, entity.clone());
        self.update_block_entity(&entity);
        self.update_comparators(&block_pos, block);
        true
    }

    /// Broadcasts an entity status update / event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastEntityEvent(entity, event)`.
    pub fn broadcast_entity_event(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: Option<ActorEventID>,
    ) {
        let je_packet = CEntityStatus::new(entity.entity_id, java_status as i8);
        if let Some(be_event) = bedrock_status {
            let be_packet = SActorEvent {
                target_runtime_id: VarULong(entity.entity_id as u64),
                event_id: be_event,
                data: VarInt(0),
                fire_at_position: None,
            };
            self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
        } else {
            self.send_to_tracking_players_and_self(entity, &je_packet);
        }
    }

    /// Broadcasts a damage event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastDamageEvent(entity, source)`.
    pub fn broadcast_damage_event(
        &self,
        entity: &Entity,
        damage_type_id: i32,
        source_entity_id: Option<i32>,
        cause_entity_id: Option<i32>,
        position: Option<Vector3<f64>>,
    ) {
        let je_packet = CDamageEvent::new(
            entity.entity_id.into(),
            damage_type_id.into(),
            source_entity_id.map(Into::into),
            cause_entity_id.map(Into::into),
            position,
        );
        self.send_to_tracking_players_and_self(entity, &je_packet);
    }

    /// Sends an entity status update to all players tracking the specified entity.
    pub fn send_entity_status(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: Option<ActorEventID>,
    ) {
        self.broadcast_entity_event(entity, java_status, bedrock_status);
    }

    pub fn send_remove_mob_effect(&self, entity: &Entity, effect_type: &'static StatusEffect) {
        let je_packet =
            CRemoveMobEffect::new(entity.entity_id.into(), VarInt(i32::from(effect_type.id)));

        let be_packet = pumpkin_protocol::bedrock::client::CMobEffect {
            target_runtime_id: VarULong(entity.entity_id as u64),
            event_id: pumpkin_protocol::bedrock::client::CMobEffect::EVENT_REMOVE,
            effect_id: VarInt(effect_type.to_bedrock_id()),
            effect_amplifier: VarInt(0),
            show_particles: false,
            effect_duration_ticks: VarInt(0),
            tick: VarULong(0),
            ambient: false,
        };
        self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
    }

    pub fn send_add_mob_effect(&self, entity: &Entity, effect: &pumpkin_data::potion::Effect) {
        let mut flags: i8 = 0;
        if effect.ambient {
            flags |= 0x01;
        }
        if effect.show_particles {
            flags |= 0x02;
        }
        if effect.show_icon {
            flags |= 0x04;
        }

        let je_packet = CUpdateMobEffect::new(
            VarInt(entity.entity_id),
            VarInt(i32::from(effect.effect_type.id)),
            VarInt(i32::from(effect.amplifier)),
            VarInt(effect.duration),
            flags,
        );

        let be_packet = pumpkin_protocol::bedrock::client::CMobEffect {
            target_runtime_id: VarULong(entity.entity_id as u64),
            event_id: pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD,
            effect_id: VarInt(effect.effect_type.to_bedrock_id()),
            effect_amplifier: VarInt(i32::from(effect.amplifier)),
            show_particles: effect.show_particles,
            effect_duration_ticks: VarInt(effect.duration),
            tick: VarULong(0),
            ambient: effect.ambient,
        };

        self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, entity: &Entity, packet: &P) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players(packet, self);
        }
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_bedrock(packet, self);
        }
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_editioned(je_packet, be_packet, self);
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self(packet, self);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self_editioned(je_packet, be_packet, self);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        entity: &Entity,
        packet: &P,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered(packet, self, filter);
        }
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered_editioned(je_packet, be_packet, self, filter);
        }
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity: &Entity) -> bool {
        self.entity_tracker
            .is_tracked_by_any_player(entity.entity_id)
    }

    pub fn set_difficulty(&self, difficulty: Difficulty) {
        let current_info = self.level_info.load();
        let mut new_info = (**current_info).clone();
        new_info.difficulty = difficulty;
        self.level_info.store(Arc::new(new_info));
    }

    pub fn get_game_rule(&self, rule: &GameRule) -> GameRuleValue<i64, bool> {
        let level_info = self.level_info.load();
        match level_info.game_rules.get(rule) {
            GameRuleValue::Int(v) => GameRuleValue::Int(*v),
            GameRuleValue::Bool(v) => GameRuleValue::Bool(*v),
        }
    }

    pub fn set_game_rule(&self, rule: &GameRule, value: GameRuleValue<i64, bool>) {
        let current_info = self.level_info.load();
        let mut new_info = (**current_info).clone();
        match (new_info.game_rules.get_mut(rule), value) {
            (GameRuleValue::Int(target), GameRuleValue::Int(val)) => {
                *target = val;
            }
            (GameRuleValue::Bool(target), GameRuleValue::Bool(val)) => {
                *target = val;
            }
            _ => {}
        }
        self.level_info.store(Arc::new(new_info));
        if *rule == GameRule::AdvanceTime {
            // Vanilla `MinecraftServer.onGameRuleChanged` broadcasts the clock
            // sync to every player, not just the players of the world the rule
            // was set from. `level_info` is shared by all worlds, so each world
            // must resend its own clock state to its own players.
            if let Some(server) = self.server.upgrade() {
                let worlds: Vec<_> = server.worlds.load().iter().cloned().collect();
                if worlds.is_empty() {
                    self.broadcast_clock_sync();
                } else {
                    for world in worlds {
                        world.broadcast_clock_sync();
                    }
                }
            } else {
                self.broadcast_clock_sync();
            }
        }
    }

    /// Resends this world's clock state to its players, honouring the current
    /// `advance_time` value (frozen when it is off).
    fn broadcast_clock_sync(&self) {
        let level_time = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        level_time.send_time(self);
    }

    pub fn add_synced_block_event(&self, pos: BlockPos, r#type: u8, data: u8) {
        let mut queue = self
            .synced_block_event_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.push(BlockEvent { pos, r#type, data });
    }

    pub fn flush_synced_block_events(self: &Arc<Self>) {
        // THIS IS IMPORTANT
        // it prevents deadlocks and also removes the need to wait for a lock when adding a new synced block
        let events = {
            let mut queue = self
                .synced_block_event_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *queue)
        };

        for event in events {
            let block = self.get_block(&event.pos);
            if !self.block_registry.on_synced_block_event(
                block,
                self,
                &event.pos,
                event.r#type,
                event.data,
            ) {
                continue;
            }
            let chunk_pos = event.pos.chunk_position();
            self.broadcast_to_chunk_editioned(
                chunk_pos,
                &CBlockEvent::new(
                    event.pos,
                    event.r#type,
                    event.data,
                    VarInt(block.id.as_u16() as i32),
                ),
                &CBedrockBlockEvent {
                    block_position: event.pos,
                    event_type: event.r#type.into(),
                    event_value: event.data.into(),
                },
            );
        }
    }

    /// Keyed by encode version: always `CURRENT_MC_VERSION`, older clients are converted
    /// per connection on enqueue by the multiversion plugin.
    // TODO: collapse to a plain recipient list with a single serialize.
    pub(crate) fn collect_java_recipients_by_version<'a>(
        players: impl Iterator<Item = &'a Arc<Player>>,
    ) -> BTreeMap<JavaMinecraftVersion, Vec<&'a JavaClient>> {
        let mut recipients_by_version: BTreeMap<JavaMinecraftVersion, Vec<&'a JavaClient>> =
            BTreeMap::new();
        for player in players {
            if let ClientPlatform::Java(java_client) = player.client.as_ref() {
                recipients_by_version
                    .entry(CURRENT_MC_VERSION)
                    .or_default()
                    .push(java_client);
            }
        }
        recipients_by_version
    }

    pub fn broadcast_java_clients<'a, P: ClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a JavaClient>,
    ) {
        let mut recipients_by_version: BTreeMap<JavaMinecraftVersion, Vec<&JavaClient>> =
            BTreeMap::new();
        for client in recipients {
            recipients_by_version
                .entry(CURRENT_MC_VERSION)
                .or_default()
                .push(client);
        }
        Self::broadcast_java_grouped(packet, recipients_by_version);
    }

    fn broadcast_java_grouped<P: ClientPacket>(
        packet: &P,
        recipients_by_version: BTreeMap<JavaMinecraftVersion, Vec<&JavaClient>>,
    ) {
        for (version, recipients) in recipients_by_version {
            let packet_data = match JavaClient::serialize_packet_for_version(packet, version) {
                Ok(packet_data) => packet_data,
                Err(pumpkin_protocol::ser::WritingError::UnsupportedVersion(_)) => {
                    continue;
                }
                Err(err) => {
                    error!(
                        "Failed to serialize packet {} for version {:?}: {}",
                        std::any::type_name::<P>(),
                        version,
                        err
                    );
                    continue;
                }
            };

            for recipient in recipients {
                recipient.try_enqueue_packet(packet_data.clone());
            }
        }
    }

    fn broadcast_bedrock_grouped<'a, P: BClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a Arc<BedrockClient>>,
    ) {
        for recipient in recipients {
            match recipient.serialize_packet(packet) {
                Ok(packet_data) => recipient.try_enqueue_packet(packet_data),
                Err(err) => {
                    error!(
                        "Failed to serialize bedrock packet {}: {}",
                        std::any::type_name::<P>(),
                        err
                    );
                }
            }
        }
    }

    /// Broadcasts a packet to all connected players within the world.
    /// Please avoid this as we want to replace it with `broadcast_editioned`
    ///
    /// Sends the specified packet to every player currently logged in to the world.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_all<P: ClientPacket>(&self, packet: &P) {
        let players = self.players.load();
        let recipients_by_version = Self::collect_java_recipients_by_version(players.iter());
        Self::broadcast_java_grouped(packet, recipients_by_version);
    }

    pub fn broadcast_system_message(&self, message: &TextComponent, overlay: bool) {
        let je_packet = CSystemChatMessage::new(message, overlay);
        let be_packet = Self::component_to_bedrock_text(message);
        self.broadcast_editioned(&je_packet, &be_packet);
    }

    fn component_to_bedrock_text(message: &TextComponent) -> SText<'static> {
        match &*message.0.content {
            pumpkin_util::text::TextContent::Translate {
                translate,
                bedrock_translate,
                with,
            } => {
                let key = bedrock_translate.as_deref().unwrap_or(translate.as_ref());
                let parameters = with
                    .iter()
                    .map(pumpkin_util::text::TextComponentBase::to_bedrock_string)
                    .collect();
                SText::translation(key.to_string(), parameters)
            }
            _ => SText::system_message(
                message
                    .0
                    .to_bedrock_legacy(pumpkin_util::translation::Locale::EnUs),
            ),
        }
    }

    pub fn broadcast_message(
        &self,
        message: &TextComponent,
        sender_name: &TextComponent,
        chat_type: u8,
        target_name: Option<&TextComponent>,
    ) {
        let be_packet = SText::new(message.clone().get_text(), sender_name.clone().get_text());
        let je_packet =
            CDisguisedChatMessage::new(message, (chat_type + 1).into(), sender_name, target_name);

        self.broadcast_editioned(&je_packet, &be_packet);
    }

    // This should replace broadcast_packet_all at some point
    pub fn broadcast_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let je_recipients_by_version = Self::collect_java_recipients_by_version(players.iter());

        Self::broadcast_java_grouped(je_packet, je_recipients_by_version);
        Self::broadcast_bedrock_grouped(
            be_packet,
            players.iter().filter_map(|p| match p.client.as_ref() {
                ClientPlatform::Bedrock(be) => Some(be),
                ClientPlatform::Java(_) => None,
            }),
        );
    }

    pub fn broadcast_chat_message(
        &self,
        message: &crate::net::chat::PlayerChatMessage,
        is_filtered: impl Fn(&Player) -> bool,
        sender_player: Option<&Arc<Player>>,
        chat_type: VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        let tracked = crate::net::chat::OutgoingChatMessage::create(message.clone());
        let mut was_fully_filtered = false;

        let players = self.players.load();
        for player in players.iter() {
            let filtered = is_filtered(player);
            tracked.send_to_player(player, filtered, chat_type, sender_name, target_name);
            was_fully_filtered |= filtered && message.is_fully_filtered();
        }

        if was_fully_filtered && let Some(sender) = sender_player {
            let filter_notice =
                TextComponent::translate(pumpkin_data::translation::java::CHAT_FILTERED_FULL, [])
                    .color_named(pumpkin_util::text::color::NamedColor::Red)
                    .italic();
            sender.send_system_message(&filter_notice);
        }
    }

    pub fn broadcast_secure_player_chat(
        &self,
        sender: &Arc<Player>,
        chat_message: &SChatMessage<'_>,
        decorated_message: &TextComponent,
    ) {
        let messages_sent: i32 = sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent;
        let sender_last_seen = {
            let cache = sender
                .signature_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.last_seen.as_ref().to_vec()
        };

        let link = crate::net::chat::SignedMessageLink::new(
            messages_sent,
            sender.gameprofile.id,
            Uuid::nil(),
        );
        let signed_body = crate::net::chat::SignedMessageBody::new(
            chat_message.message.to_string(),
            chat_message.timestamp,
            chat_message.salt,
            sender_last_seen,
        );
        let player_chat_msg = crate::net::chat::PlayerChatMessage::new(
            link,
            chat_message.signature.map(std::convert::Into::into),
            signed_body,
            Some(decorated_message.clone()),
            crate::net::chat::FilterMask::PassThrough,
        );

        self.broadcast_chat_message(
            &player_chat_msg,
            Player::is_text_filtering_enabled,
            Some(sender),
            (RAW + 1).into(),
            &TextComponent::empty(),
            None,
        );

        sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent += 1;
    }

    pub fn broadcast_packet_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        for p in players.iter() {
            if except.contains(&p.gameprofile.id) {
                continue;
            }
            match p.client.as_ref() {
                ClientPlatform::Java(_) => java_recipients.push(p),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }

        let recipients_by_version =
            Self::collect_java_recipients_by_version(java_recipients.into_iter());
        Self::broadcast_java_grouped(je_packet, recipients_by_version);
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    /// Broadcasts a packet to all connected players within the world, excluding the specified players.
    ///
    /// Sends the specified packet to every player currently logged in to the world, excluding the players listed in the `except` parameter.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_except<P: ClientPacket>(&self, except: &[uuid::Uuid], packet: &P) {
        let players = self.players.load();
        let recipients_by_version = Self::collect_java_recipients_by_version(
            players
                .iter()
                .filter(|candidate| !except.contains(&candidate.gameprofile.id)),
        );
        Self::broadcast_java_grouped(packet, recipients_by_version);
    }

    pub fn spawn_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle: Particle,
    ) {
        for player in self.players.load().iter() {
            player.spawn_particle(position, offset, max_speed, particle_count, particle);
        }
    }

    pub fn spawn_particle_with_data(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle: Particle,
        data: &[u8],
    ) {
        for player in self.players.load().iter() {
            player.spawn_particle_with_data(
                position,
                offset,
                max_speed,
                particle_count,
                particle,
                data,
            );
        }
    }

    pub fn play_sound(&self, sound: Sound, category: SoundCategory, position: &Vector3<f64>) {
        self.play_sound_raw(sound as u16, category, position, 1.0, 1.0);
    }

    pub fn play_sound_event(
        &self,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        // Existing event callers use the default volume and pitch; NoteBlock uses the fine
        // variant for `NoteBlock.triggerEvent` (`NoteBlock.java:171-173`).
        self.play_sound_event_fine(sound, category, position, 1.0, 1.0);
    }

    /// Vanilla `NoteBlock.triggerEvent` (`NoteBlock.java:159-173`) sends the selected sound
    /// event with the note block's volume and pitch.
    pub fn play_sound_event_fine(
        &self,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rng().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        self.broadcast_packet_all(&packet);
    }

    pub fn play_sound_event_expect(
        &self,
        player: &Player,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        let seed = rng().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            1.0,
            1.0,
            seed,
        );
        self.broadcast_packet_except(&[player.gameprofile.id], &packet);
    }

    pub fn play_sound_fine(
        &self,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_raw(sound as u16, category, position, volume, pitch);
    }

    /// Plays a custom sound event by identifier for all players in range.
    pub fn play_custom_sound(
        &self,
        sound_name: &str,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::random::<i64>();
        let packet = CSoundEffect::new(
            pumpkin_protocol::IdOr::Value(pumpkin_protocol::SoundEvent {
                sound_name: sound_name.into(),
                range: None,
            }),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        self.broadcast_packet_all(&packet);
    }

    /// Spawns a cluster of particles in the world for all players in range.
    pub fn spawn_particles(
        &self,
        particle: pumpkin_data::particle::Particle,
        pos: Vector3<f64>,
        count: u32,
        offset: Vector3<f32>,
        max_speed: f32,
    ) {
        let packet = CParticle::new(
            false,
            false,
            pos,
            offset,
            max_speed,
            count as i32,
            (particle.to_id() as i32).into(),
            &[],
        );
        self.broadcast_packet_all(&packet);
    }

    /// Plays a Bedrock level sound for players close enough to hear it.
    pub fn play_bedrock_level_sound(
        &self,
        sound_id: &str,
        position: &Vector3<f64>,
        extra_data: i32,
    ) {
        let packet = CLevelSoundEvent {
            sound_event: sound_id.to_string(),
            position: Vector3::new(position.x as f32, position.y as f32, position.z as f32),
            data: VarInt(extra_data),
            actor_identifier: String::new(),
            is_baby: false,
            is_global: false,
            actor_unique_id: 0,
            fire_at_position: None,
        };
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        for player in self.players.load().iter() {
            if is_within_chebyshev_distance(chunk_pos, player.get_entity().chunk_pos.load(), 1)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && let Ok(data) = client.serialize_packet(&packet)
            {
                client.try_enqueue_packet(data);
            }
        }
    }

    pub fn play_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        self.play_sound_raw_expect(player, sound as u16, category, position, 1.0, 1.0);
    }

    pub fn play_sound_raw(
        &self,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::rng().random::<i64>();
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        // Calculate the number of chunks the sound can be heard from based on its volume.
        let audible_chunks = f64::from(volume.max(1.0)).ceil() as i32;
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        let players = self.players.load();
        let recipients = players.iter().filter(|p| {
            let center = p.get_entity().chunk_pos.load();
            // If the sound reaches their chunk, send it!
            is_within_chebyshev_distance(chunk_pos, center, audible_chunks)
        });

        let recipients_by_version = Self::collect_java_recipients_by_version(recipients);
        Self::broadcast_java_grouped(&packet, recipients_by_version);
    }

    pub fn play_sound_raw_expect(
        &self,
        player: &Player,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::rng().random::<i64>();
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        let audible_chunks = f64::from(volume.max(1.0)).ceil() as i32;
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        let players = self.players.load();
        let recipients = players.iter().filter(|p| {
            // Skip the expected player
            if p.gameprofile.id == player.gameprofile.id {
                return false;
            }

            let center = p.get_entity().chunk_pos.load();
            is_within_chebyshev_distance(chunk_pos, center, audible_chunks)
        });

        let recipients_by_version = Self::collect_java_recipients_by_version(recipients);
        Self::broadcast_java_grouped(&packet, recipients_by_version);
    }

    pub fn play_block_sound(&self, sound: Sound, category: SoundCategory, position: BlockPos) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound(sound, category, &new_vec);
    }

    pub fn play_block_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: BlockPos,
    ) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound_expect(player, sound, category, &new_vec);
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick(self: &Arc<Self>, server: &Arc<Server>) {
        const ENTITY_TICK_BATCH_SIZE: usize = 16;

        let start = std::time::Instant::now();

        self.flush_block_updates();
        self.flush_synced_block_events();
        self.update_active_chunks();
        self.tick_environment();
        // Raids (and the patrol spawner) tick on a value taken out of the mutex, so raid
        // spawning can reach code that locks `self.raids` without deadlocking.
        let mut raids = self
            .raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_for_tick();
        raids.tick(self);
        self.raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .merge_after_tick(raids);

        let t_chunks = std::time::Instant::now();
        self.tick_chunks(server);
        let chunk_elapsed = t_chunks.elapsed();

        let handle = server.runtime.clone();

        let players = self.players.load();
        let player_count = players.len();
        let players_cache: Vec<_> = players
            .par_iter()
            .map(|player| {
                let entity = player.get_entity();
                let pos = entity.pos.load();
                let bb = entity.bounding_box.load().expand(1.0, 0.5, 1.0);
                let chunk_pos = Vector2::new(
                    get_section_cord(pos.x.floor() as i32),
                    get_section_cord(pos.z.floor() as i32),
                );
                (player, pos, bb, chunk_pos)
            })
            .collect();

        let t_players = std::time::Instant::now();
        let player_handle = handle.clone();
        players.par_iter().for_each(|player| {
            let _guard = player_handle.enter();
            player.tick(server);
        });
        let player_elapsed = t_players.elapsed();

        let entities_to_tick = self.entities.load();
        let entity_count = entities_to_tick.len();
        let active_chunks = self.active_chunks.load();
        let level_for_entities = self.level.clone();
        let entity_handle = handle.clone();

        let t_entities = std::time::Instant::now();
        let tickable: Vec<_> = entities_to_tick
            .par_iter()
            .filter_map(|entity| {
                if entity.get_entity().is_removed() {
                    return None;
                }
                entity.check_despawn();

                // Only tick entities that sit in an active (ticking) chunk — the
                // same set block-entity ticking and mob spawning already use, and
                // like vanilla, which ticks entities only within the simulation
                // distance. Use the live position: fast movers such as minecarts
                // and projectiles write `pos` directly and leave the cached
                // chunk_pos stale.
                let entity_pos = entity.get_entity().pos.load();
                let entity_chunk = Vector2::new(
                    get_section_cord(entity_pos.x.floor() as i32),
                    get_section_cord(entity_pos.z.floor() as i32),
                );
                if !active_chunks.contains(&entity_chunk) {
                    return None;
                }
                // A chunk stays active while it is still being generated. Mobs spawned by
                // the generator are added to the world before their chunk is published, and
                // every block read in a missing chunk reports air, so ticking them here
                // would let them fall through the terrain that is about to appear.
                if !level_for_entities.is_chunk_loaded(&entity_chunk) {
                    return None;
                }
                Some((entity, entity_chunk))
            })
            .collect();

        let server_ref = server.as_ref();
        tickable
            .par_chunks(ENTITY_TICK_BATCH_SIZE)
            .for_each(|batch| {
                let _guard = entity_handle.enter();

                for (entity, entity_chunk) in batch {
                    entity.get_entity().age.fetch_add(1, Relaxed);
                    entity.tick(entity.as_ref(), server_ref);

                    let entity_inner = entity.get_entity();
                    let entity_pos = entity_inner.pos.load();
                    let entity_bb = entity_inner.bounding_box.load();

                    for (player, player_pos, player_bb, player_chunk) in &players_cache {
                        if (player_chunk.x - entity_chunk.x).abs() <= 1
                            && (player_chunk.y - entity_chunk.y).abs() <= 1
                            && (player_pos.x - entity_pos.x).abs() < 5.0
                            && (player_pos.y - entity_pos.y).abs() < 5.0
                            && (player_pos.z - entity_pos.z).abs() < 5.0
                            && player_bb.intersects(&entity_bb)
                        {
                            entity.on_player_collision(player);
                            break;
                        }
                    }
                }
            });
        let entity_elapsed = t_entities.elapsed();

        for player in self.players.load().iter() {
            chunker::refresh_outdated_view(player, self);
        }
        self.entity_tracker.update_all(self);

        let mut block_entities: Vec<Arc<dyn BlockEntity>> = Vec::new();
        {
            // `LevelChunk.isTicking` only ticks inside the world border (`LevelChunk.java:411-418`).
            let worldborder = self
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut collect = |chunk_block_entities: &FxHashMap<BlockPos, Arc<dyn BlockEntity>>| {
                block_entities.extend(
                    chunk_block_entities
                        .iter()
                        .filter(|(position, _)| {
                            worldborder.contains_block(position.0.x, position.0.z)
                        })
                        .map(|(_, block_entity)| block_entity.clone()),
                );
            };
            // Walk whichever of the two sets is smaller.
            if self.block_entities.len() < active_chunks.len() {
                for chunk_block_entities in &self.block_entities {
                    if active_chunks.contains(chunk_block_entities.key()) {
                        collect(chunk_block_entities.value());
                    }
                }
            } else {
                for chunk_pos in active_chunks.iter() {
                    if let Some(chunk_block_entities) = self.block_entities.get(chunk_pos) {
                        collect(chunk_block_entities.value());
                    }
                }
            }
        }
        let block_entity_count = block_entities.len();

        let t_be = std::time::Instant::now();
        let be_handle = handle;
        block_entities.par_chunks(16).for_each(|batch| {
            let _guard = be_handle.enter();
            for be in batch {
                // `BoundTickingBlockEntity.tick` skips a removed entity and one whose
                // type no longer accepts the block at its position
                // (`LevelChunk.java:738-751`). The snapshot above can outlive both.
                if !self.is_block_entity_registered(be)
                    || !be.is_valid_block_state(self.get_block_state_id(&be.get_position()))
                {
                    continue;
                }
                be.tick(self);
                // The entity may have been removed while it ticked; writing its packed
                // tag back would resurrect it.
                if be.is_dirty() && self.is_block_entity_registered(be) {
                    self.update_block_entity(be);
                    be.clear_dirty();
                }
            }
        });
        // Drained after all ticks, so changes (hopper -> chest) land in the same tick.
        let guard = be_handle.enter();
        self.flush_comparator_updates(&block_entities);
        drop(guard);
        let block_entity_elapsed = t_be.elapsed();

        self.level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_change();

        if let Some(ref fight_mutex) = self.dragon_fight {
            dragon_fight::DragonFight::tick(fight_mutex, self);
        }

        let total_elapsed = start.elapsed();
        if total_elapsed.as_millis() > 50 {
            debug!(
                "Slow Tick [{}ms]: Chunks: {:?} | Players({}): {:?} | Entities({}): {:?} | Block Entities({}): {:?}",
                total_elapsed.as_millis(),
                chunk_elapsed,
                player_count,
                player_elapsed,
                entity_count,
                entity_elapsed,
                block_entity_count,
                block_entity_elapsed,
            );
        }
    }

    pub fn register_block_change(&self, position: BlockPos, block_state_id: BlockStateId) {
        self.unsent_block_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(position, block_state_id);
    }

    /// Queues block state changes for broadcast to nearby players.
    ///
    /// Call [`flush_block_updates`](Self::flush_block_updates) afterward to send the packets.
    pub fn queue_block_updates(&self, changes: &[(BlockPos, BlockStateId)]) {
        let mut guard = self
            .unsent_block_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pos, state_id) in changes {
            guard.insert(*pos, *state_id);
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn flush_block_updates(&self) {
        let mut block_state_updates_by_chunk_section: HashMap<
            Vector3<i32>,
            Vec<(BlockPos, BlockStateId)>,
        > = HashMap::new();
        let changes = {
            let mut guard = self
                .unsent_block_changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for (position, block_state_id) in changes {
            let chunk_section = chunk_section_from_pos(&position);
            block_state_updates_by_chunk_section
                .entry(chunk_section)
                .or_default()
                .push((position, block_state_id));
        }

        // TODO: only send block packets to players who have the chunks loaded
        for (chunk_section, updates) in block_state_updates_by_chunk_section {
            if updates.is_empty() {
                continue;
            }
            let chunk_pos = Vector2::new(chunk_section.x, chunk_section.z);
            if updates.len() == 1 {
                let (block_pos, block_state_id) = updates[0];
                let be_block_id = BlockState::to_be_network_id(block_state_id);
                self.broadcast_to_chunk_editioned(
                    chunk_pos,
                    &CBlockUpdate::new(block_pos, i32::from(block_state_id.as_u16()).into()),
                    &pumpkin_protocol::bedrock::client::CUpdateBlock::new(block_pos, be_block_id),
                );
                if let Some(block_entity) = self.get_block_entity(&block_pos)
                    && let Some(nbt) = block_entity.chunk_data_nbt()
                {
                    let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
                    self.broadcast_to_chunk(
                        chunk_pos,
                        &CBlockEntityData::new(
                            block_pos,
                            VarInt(block_entity.get_id() as i32),
                            bytes.as_ref().into(),
                        ),
                    );
                }
                if let Some(data) = self.bedrock_block_entity_data(block_state_id, block_pos) {
                    self.broadcast_to_chunk_bedrock(
                        chunk_pos,
                        &CBlockActorData::new(block_pos, data),
                    );
                }
            } else {
                let players = self.players.load();
                let mut java_recipients = Vec::new();

                let recipients = players.iter().filter(|p| {
                    p.watched_section
                        .load()
                        .is_within_distance(chunk_pos.x, chunk_pos.y)
                });

                let mut bedrock_packets = Vec::new();
                for (block_pos, block_state_id) in &updates {
                    let be_block_id = BlockState::to_be_network_id(*block_state_id);
                    let update_packet = pumpkin_protocol::bedrock::client::CUpdateBlock::new(
                        *block_pos,
                        be_block_id,
                    );
                    let actor_packet = self
                        .bedrock_block_entity_data(*block_state_id, *block_pos)
                        .map(|data| CBlockActorData::new(*block_pos, data));
                    bedrock_packets.push((update_packet, actor_packet));
                }

                let mut bedrock_recipients = Vec::new();
                for p in recipients {
                    match p.client.as_ref() {
                        ClientPlatform::Java(_) => java_recipients.push(p),
                        ClientPlatform::Bedrock(be_client) => {
                            bedrock_recipients.push(be_client);
                        }
                    }
                }

                for be_client in bedrock_recipients {
                    for (update_packet, actor_packet) in &bedrock_packets {
                        if let Ok(data) = be_client.serialize_packet(update_packet) {
                            be_client.try_enqueue_packet(data);
                        }
                        if let Some(actor_packet) = actor_packet
                            && let Ok(data) = be_client.serialize_packet(actor_packet)
                        {
                            be_client.try_enqueue_packet(data);
                        }
                    }
                }

                let recipients_by_version =
                    Self::collect_java_recipients_by_version(java_recipients.into_iter());
                Self::broadcast_java_grouped(
                    &CMultiBlockUpdate::new(&updates),
                    recipients_by_version,
                );

                for (block_pos, _) in &updates {
                    if let Some(block_entity) = self.get_block_entity(block_pos)
                        && let Some(nbt) = block_entity.chunk_data_nbt()
                    {
                        let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
                        self.broadcast_to_chunk(
                            chunk_pos,
                            &CBlockEntityData::new(
                                *block_pos,
                                VarInt(block_entity.get_id() as i32),
                                bytes.as_ref().into(),
                            ),
                        );
                    }
                }
            }

            let mut bedrock_water_packets = Vec::new();
            for (block_pos, block_state_id) in &updates {
                let water_state = bedrock_water_state(*block_state_id);
                let packet = pumpkin_protocol::bedrock::client::CUpdateBlock::with_layer(
                    *block_pos,
                    BlockState::to_be_network_id(water_state),
                    1,
                );
                bedrock_water_packets.push(packet);
            }

            if !bedrock_water_packets.is_empty() {
                let players = self.players.load();
                let recipients = players.iter().filter(|player| {
                    player
                        .watched_section
                        .load()
                        .is_within_distance(chunk_pos.x, chunk_pos.y)
                });
                for player in recipients {
                    if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                        for packet in &bedrock_water_packets {
                            if let Ok(data) = client.serialize_packet(packet) {
                                client.try_enqueue_packet(data);
                            }
                        }
                    }
                }
            }
        }

        // Vanilla's ServerChunkCache sends a light update for the sections the light engine
        // marked, including neighboring chunks when propagation crosses a chunk border. The
        // runtime engine records those section indices while it updates the light arrays.
        for (chunk_pos, sections) in self.level.light_engine.take_dirty_sections() {
            self.level.read_chunk_sync(&chunk_pos, |chunk| {
                // Upstream's 1.7-26.2 support made this packet version-dependent and
                // fallible, so it can no longer be built once and broadcast: recipients in
                // one chunk may be on different protocol versions. Build per version group.
                let players = self.players.load();
                for player in players.iter() {
                    if !player
                        .watched_section
                        .load()
                        .is_within_distance(chunk_pos.x, chunk_pos.y)
                    {
                        continue;
                    }
                    let ClientPlatform::Java(java) = player.client.as_ref() else {
                        continue;
                    };
                    let version = java.version.load();
                    match CLightUpdate::sections(chunk.as_ref(), &sections, version) {
                        Ok(packet) => {
                            if let Ok(data) =
                                JavaClient::serialize_packet_for_version(&packet, version)
                            {
                                java.try_enqueue_packet(data);
                            }
                        }
                        Err(err) => {
                            error!("Failed to build light update for {chunk_pos:?}: {err:?}");
                        }
                    }
                }
            });
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick_environment(self: &Arc<Self>) {
        let (time_of_day, autosave_due) = {
            let mut level_time = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let advance_time = self.level_info.load().game_rules.advance_time;
            // Vanilla `ServerLevel.tickTime`. Periodic `CUpdateTime` is
            // `forceGameTimeSynchronization` in `Server::tick_worlds`, *before*
            // this increment.
            level_time.tick(advance_time);

            // Auto-save logic
            if level_time.world_age % 100 == 0 {
                self.level.should_unload.store(true, Relaxed);
                let cleaned_chunks = self.level.clean_memory();
                if !cleaned_chunks.is_empty() {
                    let world_clone = self.clone();
                    if let Some(server) = self.server.upgrade() {
                        server.spawn_task(async move {
                            world_clone.remove_entities_in_chunks(&cleaned_chunks).await;
                            world_clone.level.clean_entity_chunks(&cleaned_chunks);
                        });
                    }
                }
                // If autosave is configured and this tick will trigger an autosave, don't double notify
                if self.level.autosave_ticks == 0 {
                    self.level.level_channel.notify();
                } else {
                    let autosave = self.level.autosave_ticks as i64;
                    if autosave == 0 || level_time.world_age % autosave != 0 {
                        self.level.level_channel.notify();
                    }
                }
            }
            let mut autosave_due = false;
            if self.level.autosave_ticks > 0 && self.level.save_enabled.load(Relaxed) {
                let autosave = self.level.autosave_ticks as i64;
                if autosave > 0 && level_time.world_age % autosave == 0 {
                    autosave_due = true;
                    self.level.should_save.store(true, Relaxed);
                    self.level.level_channel.notify();
                }
            }
            (level_time.time_of_day, autosave_due)
        };

        for position in self.level.sleeping_entity_chunks() {
            self.wake_entity_chunk(position);
        }

        // The entities are read here, where none of them ticks. Compressing and writing them is
        // left to a task. `/save-all` waits for this snapshot, too, and writes it itself.
        let snapshot_requests = self.level.take_entity_snapshot_requests();
        if autosave_due || !snapshot_requests.is_empty() {
            self.snapshot_entities();
        }
        for request in snapshot_requests {
            let _ = request.send(());
        }
        if autosave_due {
            let level = self.level.clone();
            self.level
                .spawn_task(async move { level.save_entity_chunks().await });
        }

        let (should_reset_weather, weather_cycle_enabled) = {
            let mut weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            weather.tick_weather(self);
            (
                weather.raining || weather.thundering,
                weather.weather_cycle_enabled,
            )
        };

        let mut worldborder = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        worldborder.tick(self);
        drop(worldborder);

        // `ServerLevel.tick` (`ServerLevel.java:366-378`) does not ask for the time of day: a
        // thunderstorm can be slept through at noon.
        if self.should_skip_night() {
            // The clock only moves when the advance_time rule allows it,
            // and `wakeUpAllPlayers` wakes the players who are actually asleep.
            if self.level_info.load().game_rules.advance_time {
                let level_time = {
                    let mut guard = self
                        .level_time
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let time = time_of_day + 24000;
                    guard.set_time(time - time % 24000);
                    guard.clone()
                };
                level_time.send_time(self);
            }

            for player in self.players.load().iter() {
                player.wake_up();
            }

            if self.level_info.load().game_rules.advance_weather
                && weather_cycle_enabled
                && should_reset_weather
            {
                let mut weather = self
                    .weather
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                weather.reset_weather_cycle(self);
            }
        }

        let time_of_day = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .time_of_day;
        let (rain_level, thunder_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (weather.rain_level, weather.thunder_level)
        };
        self.sky_darken.store(
            Self::sky_darken_for_time(&self.dimension, time_of_day, rain_level, thunder_level),
            Relaxed,
        );
    }

    /// `EnvironmentAttributes.SKY_LIGHT_LEVEL` of a dimension: its base value, scaled by the day
    /// timeline (`Timelines.java:81-85`) and blended towards `4` by rain and thunder
    /// (`WeatherAttributes.java`). Takes the raw weather levels.
    #[must_use]
    pub fn sky_light_level(
        dimension: &Dimension,
        time_of_day: i64,
        rain_level: f32,
        thunder_level: f32,
    ) -> f32 {
        use pumpkin_data::environment_attribute::{DayTimeline, sample_float_track};

        let mut level = dimension.effective_sky_light_level();
        // The Nether and the End have neither the day timeline nor weather.
        if dimension.has_skylight && !dimension.has_fixed_time {
            level *= sample_float_track(
                DayTimeline::SKY_LIGHT_LEVEL_KEYFRAMES,
                DayTimeline::PERIOD_TICKS,
                time_of_day,
            );
            if !dimension.has_ceiling {
                // `Level.getThunderLevel` is scaled by the rain level (`Level.java:918-930`),
                // and thunder replaces the share of rain it overlaps.
                let thunder = thunder_level * rain_level;
                let rain = (rain_level - thunder).max(0.0);
                level += rain * 0.3125 * (4.0 - level);
                level += thunder * 0.52734375 * (4.0 - level);
            }
        }
        level.clamp(0.0, 15.0)
    }

    /// The ambient darkness sky light is reduced by, `0` at midday and `11` at night
    /// (`Level.updateSkyBrightness`, `Level.java:740-742`: truncated, not rounded).
    fn sky_darken_for_time(
        dimension: &Dimension,
        time_of_day: i64,
        rain_level: f32,
        thunder_level: f32,
    ) -> u8 {
        (15.0 - Self::sky_light_level(dimension, time_of_day, rain_level, thunder_level)) as u8
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick_chunks(self: &Arc<Self>, server: &Arc<Server>) {
        const INHABITED_TIME_BATCH_SIZE: usize = 1024;
        let active_chunks = self.active_chunks.load();
        // Read the ArcSwap-backed level data once. Random tick sampling for this tick must use
        // the current `randomTickSpeed` rule without holding a world-info guard while chunks are
        // inspected.
        let random_tick_speed = self.level_info.load().game_rules.random_tick_speed;
        // Vanilla `ServerLevel.startTickingChunk` (`ServerLevel.java:1749-1751`) anchors chunk
        // tick delays to the live game time before the scheduled-tick phase.
        let current_tick = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .world_age;
        let tick_data = self
            .level
            .get_tick_data(&active_chunks, random_tick_speed, current_tick);
        let handle = server.runtime.clone();

        for chunk_pos in active_chunks.iter().copied() {
            if rng().random_range(0..48) == 0 {
                self.tick_precipitation_chunk(chunk_pos);
            }
        }

        // Vanilla executes these three phases serially, so writes from an earlier tick are
        // observable to the next one in the same world tick. Only the independent natural-spawn
        // work afterwards runs in parallel.

        // 1. Scheduled block ticks (`ServerLevel::tickBlock`).
        self.begin_block_tick_batch(&tick_data.block_ticks);
        run_chunk_tick_phase(tick_data.block_ticks, |scheduled_tick| {
            let pos = scheduled_tick.position;
            self.consume_will_tick_this_tick(&pos, scheduled_tick.value);
            let block = self.get_block(&pos);
            if let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id) {
                pumpkin_block.on_scheduled_tick(OnScheduledTickArgs {
                    world: self,
                    block,
                    position: &pos,
                });
            }
        });
        self.end_block_tick_batch();

        // 2. Scheduled fluid ticks (`ServerLevel::tickFluid`).
        run_chunk_tick_phase(tick_data.fluid_ticks, |scheduled_tick| {
            let pos = scheduled_tick.position;
            let fluid = self.get_fluid(&pos);
            if let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id) {
                pumpkin_fluid.on_scheduled_tick(self, fluid, &pos);
            }
        });

        // 3. Random block/fluid ticks (`ServerLevel::tickChunk`).
        run_chunk_tick_phase(tick_data.random_ticks, |scheduled_tick| {
            let pos = scheduled_tick.position;
            let (block, fluid) = match (scheduled_tick.tick_block, scheduled_tick.tick_fluid) {
                (true, true) => {
                    let (b, f) = self.get_block_and_fluid(&pos);
                    (Some(b), Some(f))
                }
                (true, false) => (Some(self.get_block(&pos)), None),
                (false, true) => (None, Some(self.get_fluid(&pos))),
                (false, false) => (None, None),
            };

            if let Some(block) = block
                && let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id)
            {
                pumpkin_block.random_tick(RandomTickArgs {
                    world: self,
                    block,
                    position: &pos,
                });
            }

            if let Some(fluid) = fluid
                && let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id)
            {
                pumpkin_fluid.random_tick(fluid, self, &pos);
            }
        });

        // 4. Calculate Spawn List (Sequential setup)
        let spawn_state = self.spawn_state.load();
        let (spawn_mobs, spawn_monsters, peaceful) = {
            let lock = self.level_info.load();
            (
                lock.game_rules.spawn_mobs,
                lock.game_rules.spawn_monsters,
                lock.difficulty == Difficulty::Peaceful,
            )
        };
        let spawn_passives = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .opens_persistent_spawn_gate();
        let spawn_enemies = !peaceful && spawn_monsters && spawn_mobs;
        let spawn_passives = spawn_passives && spawn_mobs;

        let spawn_list = Arc::new(natural_spawner::get_filtered_spawning_categories(
            &spawn_state,
            spawn_mobs,
            spawn_enemies,
            spawn_passives,
        ));

        // Custom per-tick spawners (`PhantomSpawner`, `CatSpawner`,
        // `WanderingTraderSpawner`, `VillageSiege`), independent of the biome-based
        // spawn list above. Vanilla passes `spawnEnemies` into every
        // `CustomSpawner.tick`; the phantom and siege spawners are the two that
        // consume it.
        if spawn_mobs {
            if spawn_enemies {
                custom_spawners::tick_phantom_spawner(self);
                custom_spawners::tick_village_siege(self, spawn_enemies);
            }
            custom_spawners::tick_cat_spawner(self);
            custom_spawners::tick_wandering_trader_spawner(self);
        }

        // 5. Spawn independent chunk-spawner work after all tick phases.
        if !spawn_list.is_empty() {
            let mut spawning_chunks = Vec::new();
            for pos in active_chunks.iter() {
                if let Some(chunk) = self.level.read_chunk_sync(pos, std::clone::Clone::clone) {
                    spawning_chunks.push((*pos, chunk));
                }
            }

            spawning_chunks.shuffle(&mut rng());

            let world = self.clone();
            let spawn_handle = handle;
            spawning_chunks.par_chunks(8).for_each(|batch| {
                let _guard = spawn_handle.enter();
                let world = world.clone();
                let s_list = spawn_list.clone();
                let s_state = spawn_state.clone();
                for (pos, chunk) in batch {
                    world.tick_spawning_chunk(*pos, chunk, &s_list, &s_state);
                }
            });
        }

        // Batch these cheap lookups and atomic increments to avoid waking Rayon
        // workers for tiny tasks every tick, while retaining parallelism for large sets.
        let loaded_chunks = self.level.loaded_chunks.clone();
        let active_chunks_vec: Vec<_> = active_chunks.iter().copied().collect();
        active_chunks_vec
            .par_iter()
            .with_min_len(INHABITED_TIME_BATCH_SIZE)
            .for_each(|pos| {
                if let Some(chunk) = loaded_chunks.get(pos) {
                    chunk.inhabited_time.fetch_add(1, Relaxed);
                }
            });
    }

    /// `Biome#shouldFreeze(level, pos, true)`. `pos` is vanilla's `belowPos`
    /// (`topPos.below()`), not the exposed column position itself.
    fn should_freeze_at(&self, biome: &'static Biome, pos: &BlockPos) -> bool {
        if biome
            .weather
            .warm_enough_to_rain(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
        {
            return false;
        }
        if !self.is_in_height_limit(pos.0.y) || self.get_block_light_level(pos).unwrap_or(0) >= 10 {
            return false;
        }
        // `fluidState.is(Fluids.WATER)`: the exact WATER *source* fluid object, not
        // FLOWING_WATER (never fires here), not LAVA/FLOWING_LAVA (a source lava block is
        // also `is_source`, so that check alone is not enough to exclude it), and not a
        // waterlogged non-liquid block (that also reports the source fluid state but fails
        // vanilla's accompanying `blockState.getBlock() instanceof LiquidBlock` check).
        // Reading the fluid from the block's own state id, rather than through `get_fluid`
        // (which maps waterlogged blocks to FLOWING_WATER), excludes waterlogged blocks here
        // the same way vanilla's `instanceof LiquidBlock` does. `Fluid`'s `PartialEq` compares
        // registry id, so this is the exact-object comparison vanilla's `.is()` performs.
        let state_id = self.get_block_state_id(pos);
        if Fluid::from_state_id(state_id) != Some(&Fluid::WATER) {
            return false;
        }
        // A lake freezes from its edges inward: a source water block only freezes if at least
        // one horizontal neighbor is not itself water. `LevelReader#isWaterAt` is tag-based, so
        // it also counts waterlogged non-liquid blocks (fences, stairs, kelp, ...) as water.
        [pos.west(), pos.east(), pos.north(), pos.south()]
            .iter()
            .any(|neighbor| !self.is_water_at(neighbor))
    }

    /// `LevelReader#isWaterAt`: `getFluidState(pos).is(FluidTags.WATER)`. Tag-based, so
    /// waterlogged non-liquid blocks count as water too.
    fn is_water_at(&self, pos: &BlockPos) -> bool {
        self.get_fluid(pos)
            .has_tag(&pumpkin_data::tag::Fluid::MINECRAFT_WATER)
    }

    /// `Biome#shouldSnow`. `pos` is vanilla's `topPos`, the exposed heightmap column position.
    fn should_snow_at(&self, biome: &'static Biome, pos: &BlockPos) -> bool {
        if !biome
            .weather
            .is_snow_at(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
        {
            return false;
        }
        if !self.is_in_height_limit(pos.0.y) || self.get_block_light_level(pos).unwrap_or(0) >= 10 {
            return false;
        }
        let block = self.get_block(pos);
        (block == &Block::AIR || block == &Block::SNOW)
            && crate::block::blocks::snow::can_place_at(self, pos)
    }

    fn tick_precipitation_chunk(self: &Arc<Self>, chunk_pos: Vector2<i32>) {
        let local_x = rng().random_range(0..16);
        let local_z = rng().random_range(0..16);
        let x = (chunk_pos.x << 4) + local_x;
        let z = (chunk_pos.y << 4) + local_z;
        let surface_y = self.get_heightmap_height(MotionBlocking, x, z);
        let top = BlockPos::new(x, surface_y + 1, z);
        let below = top.down();
        // Whether it snows/freezes here is a property of the biome. With no resolvable
        // biome there is nothing to decide from, so skip this chunk's precipitation tick
        // instead of applying some other biome's weather.
        let Some(biome) = self.level.get_rough_biome(&top) else {
            return;
        };

        // Freezing is unconditional on rain/snow falling right now: only temperature, light and
        // the lake-edge rule gate it (`ServerLevel#tickPrecipitation`, before the `isRaining`
        // check).
        if self.should_freeze_at(biome, &below) {
            self.set_block_state(&below, Block::ICE.default_state.id, BlockFlags::NOTIFY_ALL);
        }

        if !self
            .weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .raining
        {
            return;
        }

        let maximum_layers = self
            .level_info
            .load()
            .game_rules
            .max_snow_accumulation_height
            .clamp(0, 8) as u8;
        if maximum_layers > 0 && self.should_snow_at(biome, &top) {
            let state_id = self.get_block_state_id(&top);
            if state_id == Block::SNOW.default_state.id {
                let mut properties = SnowLikeProperties::from_state_id(state_id);
                if properties.layers < maximum_layers {
                    properties.layers += 1;
                    self.set_block_state(
                        &top,
                        properties.to_state_id(&Block::SNOW),
                        BlockFlags::NOTIFY_ALL,
                    );
                }
            } else {
                self.set_block_state(&top, Block::SNOW.default_state.id, BlockFlags::NOTIFY_ALL);
            }
        }

        // `Biome#getPrecipitationAt(belowPos, seaLevel)` + `Block#handlePrecipitation`: fills
        // cauldrons standing in the open. Independent of the freeze/snow branches above, and
        // evaluated at `below`, not `top`.
        let precipitation =
            if biome
                .weather
                .is_snow_at(below.0.x, below.0.y, below.0.z, self.sea_level)
            {
                Some(Precipitation::Snow)
            } else if biome
                .weather
                .is_rain_at(below.0.x, below.0.y, below.0.z, self.sea_level)
            {
                Some(Precipitation::Rain)
            } else {
                None
            };
        if let Some(precipitation) = precipitation {
            let below_state_id = self.get_block_state_id(&below);
            let below_block = Block::from_state_id(below_state_id);
            if let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(below_block.id) {
                pumpkin_block.handle_precipitation(HandlePrecipitationArgs {
                    world: self,
                    block: below_block,
                    state_id: below_state_id,
                    position: &below,
                    precipitation,
                });
            }
        }
    }

    pub fn get_fluid_collisions(self: &Arc<Self>, bounding_box: BoundingBox) -> Vec<&Fluid> {
        let mut collisions = Vec::new();

        let min = bounding_box.min_block_pos();

        let max = bounding_box.max_block_pos();

        for x in min.0.x..=max.0.x {
            for y in min.0.y..=max.0.y {
                for z in min.0.z..=max.0.z {
                    let pos = BlockPos::new(x, y, z);

                    let (fluid, state) = self.get_fluid_and_fluid_state(&pos);

                    if fluid.id != Fluid::EMPTY.id {
                        let height = f64::from(self.get_fluid_height(&pos, fluid, &state));

                        if height >= bounding_box.min.y {
                            collisions.push(fluid);
                        }
                    }
                }
            }
        }

        collisions
    }

    pub fn check_fluid_collision(&self, bounding_box: BoundingBox) -> bool {
        let min = bounding_box.min_block_pos();

        let max = bounding_box.max_block_pos();

        for x in min.0.x..=max.0.x {
            for y in min.0.y..=max.0.y {
                for z in min.0.z..=max.0.z {
                    let pos = BlockPos::new(x, y, z);

                    let (fluid, state) = self.get_fluid_and_fluid_state(&pos);

                    if fluid.id != Fluid::EMPTY.id {
                        let height = f64::from(self.get_fluid_height(&pos, fluid, &state));

                        if height >= bounding_box.min.y {
                            return true;
                        }
                    }
                }
            }
        }

        false
    }

    pub fn contains_any_liquid(&self, bounding_box: BoundingBox) -> bool {
        let min_x = bounding_box.min.x.floor() as i32;
        let max_x = bounding_box.max.x.ceil() as i32;
        let min_y = bounding_box.min.y.floor() as i32;
        let max_y = bounding_box.max.y.ceil() as i32;
        let min_z = bounding_box.min.z.floor() as i32;
        let max_z = bounding_box.max.z.ceil() as i32;

        for x in min_x..max_x {
            for y in min_y..max_y {
                for z in min_z..max_z {
                    let pos = BlockPos::new(x, y, z);
                    if self.get_fluid_and_fluid_state(&pos).0.id != Fluid::EMPTY.id {
                        return true;
                    }
                }
            }
        }

        false
    }

    // FlowingFluid.getFlow()
    pub fn get_fluid_velocity(
        &self,
        pos0: BlockPos,
        fluid0: &Fluid,
        state0: &FluidState,
    ) -> Vector3<f64> {
        let mut velo = Vector3::default();

        for dir in BlockDirection::horizontal() {
            let offset = dir.to_offset();
            let pos = pos0.offset(offset);

            let (neighbor_fluid, neighbor_state) = self.get_fluid_and_fluid_state(&pos);

            if fluid_affects_flow(neighbor_fluid, fluid0) {
                let mut neighbor_height = neighbor_state.height;
                let mut amplitude = 0.0;

                if neighbor_height == 0.0 {
                    let state_id = self.get_block_state_id(&pos);
                    let block_id = state_id.to_block_id();
                    let block_state = state_id.to_state();

                    let blocks_movement = blocks_movement(block_state, block_id);

                    if !blocks_movement {
                        let down_pos = pos.down();
                        let (down_fluid, down_state) = self.get_fluid_and_fluid_state(&down_pos);

                        if down_fluid.matches_type(fluid0) {
                            neighbor_height = down_state.height;
                            if neighbor_height > 0.0 {
                                amplitude = f64::from(state0.height)
                                    - (f64::from(neighbor_height) - 0.888_888_9);
                            }
                        }
                    }
                } else if neighbor_height > 0.0 {
                    amplitude = f64::from(state0.height) - f64::from(neighbor_height);
                }

                if amplitude != 0.0 {
                    velo.x += f64::from(offset.x) * amplitude;
                    velo.z += f64::from(offset.z) * amplitude;
                }
            }
        }

        if state0.falling {
            for dir in BlockDirection::horizontal() {
                let pos = pos0.offset(dir.to_offset());

                if self.is_solid_face(fluid0.id, pos, dir.to_block_direction())
                    || self.is_solid_face(fluid0.id, pos.up(), dir.to_block_direction())
                {
                    if velo.length_squared() != 0.0 {
                        velo = velo.normalize();
                    }

                    velo.y -= 6.0;
                    break;
                }
            }
        }

        if velo.length_squared() == 0.0 {
            velo
        } else {
            velo.normalize()
        }
    }

    // FlowingFluid.isSolidFace()
    fn is_solid_face(&self, fluid0_id: u16, pos: BlockPos, direction: BlockDirection) -> bool {
        let id = self.get_block_state_id(&pos);

        let fluid = Fluid::from_state_id(id).unwrap_or(&Fluid::EMPTY);

        if Fluid::same_fluid_type(fluid.id, fluid0_id) {
            return false;
        }

        if direction == BlockDirection::Up {
            return true;
        }

        let block = Block::from_state_id(id);
        let state = BlockState::from_id(id);

        // Doesn't count blue ice or packed ice

        if block == &Block::ICE || block == &Block::FROSTED_ICE {
            return false;
        }

        state.is_side_solid(direction)
    }

    pub fn check_outline<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_outline_shape: bool,
        mut using_outline_shape: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        if state.outline_shapes.is_empty() {
            // Apparently we need this for air and moving pistons

            return true;
        }

        let mut inside = false;
        'shapes: for shape in state.get_block_outline_shapes_at(&pos) {
            let outline_shape = shape.at_pos(pos);

            if outline_shape.intersects(bounding_box) {
                inside = true;

                if !use_outline_shape {
                    break 'shapes;
                }

                using_outline_shape(&outline_shape);
            }
        }

        inside
    }

    pub fn check_collision<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_collision_shape: bool,
        mut on_collision: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        // Vanilla's `BlockCollisions` admits non-solid legacy states when the caller is testing
        // suffocation, then applies `isSuffocating` before its shape intersection
        // (`BlockCollisions.java:89-101`). The live suffocation caller passes `true` here.
        if state.is_air() || (!state.is_solid() && !use_collision_shape) {
            return false;
        }

        let mut shapes = state
            .get_block_collision_shapes_at(&pos)
            .map(|shape| shape.at_pos(pos));

        if use_collision_shape {
            let mut collided = false;
            for collision_shape in shapes {
                if collision_shape.intersects(bounding_box) {
                    collided = true;
                    // Convert to BB and trigger the callback
                    on_collision(&collision_shape);
                }
            }
            collided
        } else {
            shapes.any(|s| s.intersects(bounding_box))
        }
    }

    /// `LiquidBlock.getCollisionShape` (`LiquidBlock.java:82-96`): a source lava block is solid
    /// only for a mob that can stand on lava, from above, and only as that mob's liquid collision
    /// shape (`Strider.getLiquidCollisionShape`); flowing lava has no collision shape at all.
    fn lava_standing_shape(
        &self,
        state: &pumpkin_data::BlockState,
        pos: &BlockPos,
        entity: &dyn EntityBase,
    ) -> Option<BoundingBox> {
        if state.id != Block::LAVA.default_state.id {
            return None;
        }
        let mob = entity.get_mob()?;
        if !mob.can_stand_on_fluid(&Fluid::FLOWING_LAVA) {
            return None;
        }
        let height = mob.liquid_collision_height()?;
        // `EntityCollisionContext.isAbove` uses the entity's feet Y
        // (`EntityCollisionContext.java:73-75`) and `canStandOnFluid` requires the fluid above
        // to be of another type (`EntityCollisionContext.java:60-65`).
        let above_shape =
            entity.get_entity().pos.load().y > f64::from(pos.0.y) + height - f64::from(1.0E-5f32);
        if !above_shape || self.get_fluid(&pos.up()).id == Fluid::FLOWING_LAVA.id {
            return None;
        }
        let (x, y, z) = (f64::from(pos.0.x), f64::from(pos.0.y), f64::from(pos.0.z));
        Some(BoundingBox::new(
            Vector3::new(x, y, z),
            Vector3::new(x + 1.0, y + height, z + 1.0),
        ))
    }

    // For adjusting movement
    pub fn get_block_collisions(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
    ) -> (Vec<BoundingBox>, Vec<(usize, BlockPos)>) {
        let mut collisions = Vec::new();

        let mut positions = Vec::new();

        let query_min = BlockPos::floored_v(bounding_box.min.add_raw(0.0, -0.50001, 0.0));
        let query_max = bounding_box.max_block_pos();
        // `BlockCollisions` scans one block beyond the box and admits those
        // candidates only when `hasLargeCollisionShape()` is true
        // (`BlockCollisions.java:86-101`). This catches offset and out-of-unit
        // shapes that overlap the box from an adjacent block position.
        let min = BlockPos::new(
            query_min.0.x.saturating_sub(1),
            query_min.0.y.saturating_sub(1),
            query_min.0.z.saturating_sub(1),
        );
        let max = BlockPos::new(
            query_max.0.x.saturating_add(1),
            query_max.0.y.saturating_add(1),
            query_max.0.z.saturating_add(1),
        );
        let pos_iter = BlockPos::iterate(min, max);

        for pos in pos_iter {
            let state = self.get_block_state(&pos);

            let outside_query = pos.0.x < query_min.0.x
                || pos.0.y < query_min.0.y
                || pos.0.z < query_min.0.z
                || pos.0.x > query_max.0.x
                || pos.0.y > query_max.0.y
                || pos.0.z > query_max.0.z;
            if outside_query && !state.has_large_collision_shape() {
                continue;
            }

            if state.is_air() {
                continue;
            }

            let block = Block::from_state_id(state.id);
            let mut collided = false;

            if block == &Block::POWDER_SNOW {
                if let Some(shape) =
                    crate::block::blocks::powder_snow::collision_shape_for_entity(entity, &pos)
                {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        collisions.push(shape);
                    }
                }
            } else if block == &Block::SCAFFOLDING {
                // `ScaffoldingBlock.getCollisionShape` (`ScaffoldingBlock.java:137-145`) depends
                // on whether the entity is above the block and whether it is descending; the
                // generated state table alone cannot represent that collision context.
                let entity_box = entity.get_entity().bounding_box.load();
                let descending = entity.get_entity().velocity.load().y < 0.0;
                let block_y = f64::from(pos.0.y);
                let above_block = entity_box.min.y >= block_y + 1.0;
                let above_below_block = entity_box.min.y >= block_y;
                for shape in crate::block::blocks::scaffolding::ScaffoldingBlock::collision_shapes_for_context(
                    state.id,
                    above_block,
                    above_below_block,
                    descending,
                ) {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        collisions.push(shape);
                    }
                }
            } else if block == &Block::LAVA {
                if let Some(shape) = self.lava_standing_shape(state, &pos, entity)
                    && shape.intersects(&bounding_box)
                {
                    collided = true;
                    collisions.push(shape);
                }
            } else {
                for shape in state.get_block_collision_shapes_at(&pos) {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        collisions.push(shape);
                    }
                }
            }

            if collided {
                positions.push((collisions.len(), pos));
            }
        }

        // Vanilla `CollisionGetter.getBlockCollisionsFromContext` adds the
        // world-border collision shape when the source is close to the border
        // (`CollisionGetter.java:104-110`). Keep these after block positions so
        // the movement solver can use them for horizontal collision without
        // treating an infinite border wall as a supporting block.
        let entity_position = entity.get_entity().pos.load();
        let worldborder = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if worldborder.is_inside_close_to_border(
            entity_position.x,
            entity_position.z,
            bounding_box.max.x - bounding_box.min.x,
            bounding_box.max.z - bounding_box.min.z,
        ) {
            collisions.extend(worldborder.collision_boxes(bounding_box));
        }

        (collisions, positions)
    }

    pub fn is_space_empty(&self, bounding_box: BoundingBox) -> bool {
        let query_min = bounding_box.min_block_pos();
        let query_max = bounding_box.max_block_pos();
        // The vanilla block-collision cursor includes adjacent positions for
        // large collision shapes (`BlockCollisions.java:86-101`).
        let min = BlockPos::new(
            query_min.0.x.saturating_sub(1),
            query_min.0.y.saturating_sub(1),
            query_min.0.z.saturating_sub(1),
        );
        let max = BlockPos::new(
            query_max.0.x.saturating_add(1),
            query_max.0.y.saturating_add(1),
            query_max.0.z.saturating_add(1),
        );

        for pos in BlockPos::iterate(min, max) {
            let state = self.get_block_state(&pos);
            let outside_query = pos.0.x < query_min.0.x
                || pos.0.y < query_min.0.y
                || pos.0.z < query_min.0.z
                || pos.0.x > query_max.0.x
                || pos.0.y > query_max.0.y
                || pos.0.z > query_max.0.z;
            if outside_query && !state.has_large_collision_shape() {
                continue;
            }
            let collided = Self::check_collision(&bounding_box, pos, state, false, |_| ());

            if collided {
                return false;
            }
        }
        true
    }

    /// Vanilla's `BlockView.getDismountHeight()`.
    /// Returns the Y surface height for dismounting at the given block position,
    /// or `f64::NEG_INFINITY` if no valid surface exists.
    pub fn get_dismount_height(&self, pos: &BlockPos) -> f64 {
        let state = self.get_block_state(pos);
        let max_y = state
            .get_block_collision_shapes_at(pos)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if max_y != f64::NEG_INFINITY {
            return max_y;
        }
        // No collision at pos — check block below
        let below = BlockPos(Vector3::new(pos.0.x, pos.0.y - 1, pos.0.z));
        let below_state = self.get_block_state(&below);
        let below_max_y = below_state
            .get_block_collision_shapes_at(&below)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if below_max_y >= 1.0 {
            below_max_y - 1.0
        } else {
            f64::NEG_INFINITY
        }
    }

    pub fn tick_spawning_chunk(
        self: &Arc<Self>,
        chunk_pos: Vector2<i32>,
        chunk: &Arc<ChunkData>,
        spawn_list: &Vec<&'static MobCategory>,
        spawn_state: &Arc<SpawnState>,
    ) {
        // this.level.tickThunder(chunk);
        //TODO check in simulation distance
        let (is_raining, is_thundering) = (self.is_raining(), self.is_thundering());

        if is_raining && is_thundering && rng().random_range(0..100_000) == 0 {
            let local_x = rng().random_range(0..16);
            let local_z = rng().random_range(0..16);
            let x = (chunk_pos.x << 4) + local_x;
            let z = (chunk_pos.y << 4) + local_z;
            let y = self.get_heightmap_height(MotionBlocking, x, z) + 1;
            let target = lightning_target_position(chunk_pos, local_x, local_z, y);

            if self.is_raining_at_unchecked(&target) {
                let spawn_mobs = self.level_info.load().game_rules.spawn_mobs;
                // `ServerLevel.java:548-552`: the trap chance is the local effective difficulty
                // times 0.01 (0.0 on Peaceful).
                let effective_difficulty = f64::from(
                    crate::entity::mob::equipment::RegionalDifficulty::at(self, target.to_f64())
                        .effective_difficulty,
                );
                let is_trap = lightning_trap_allowed(
                    spawn_mobs,
                    rng().random::<f64>() < effective_difficulty * 0.01,
                    // `ServerLevel.java:552` tests `BlockTags.LIGHTNING_RODS`, so any weathered or
                    // waxed rod suppresses the skeleton-horse trap, not just the unaffected one.
                    self.get_block(&target.down())
                        .has_tag(&tag::Block::MINECRAFT_LIGHTNING_RODS),
                );
                if is_trap {
                    let horse = crate::entity::r#type::from_type(
                        &EntityType::SKELETON_HORSE,
                        target.to_f64(),
                        self,
                        Uuid::new_v4(),
                    );
                    // `setAge(0)` is a no-op: new entities already start at age 0.
                    if let Some(horse) = horse
                        .cast_any()
                        .downcast_ref::<crate::entity::passive::skeleton_horse::SkeletonHorseEntity>()
                    {
                        horse.set_trap(true);
                    }
                    self.spawn_entity(horse);
                }
                let bolt = crate::entity::r#type::from_type(
                    &EntityType::LIGHTNING_BOLT,
                    target.to_f64().add_raw(0.5, 0., 0.5),
                    self,
                    Uuid::new_v4(),
                );
                if let Some(bolt) = bolt
                    .cast_any()
                    .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
                {
                    bolt.set_visual_only(is_trap);
                }
                self.spawn_entity(bolt);
            }
        }

        if spawn_list.is_empty() {
            return;
        }
        // TODO this.level.canSpawnEntitiesInChunk(chunkPos)
        let entities = spawn_for_chunk(
            self,
            chunk_pos,
            chunk,
            spawn_state,
            spawn_list,
            is_thundering,
        );
        // The full spawn path runs `init_data_tracker` (spawn equipment via
        // `equip_mob_on_spawn`), the plugin spawn event, equipment packets and the
        // duplicate-UUID guard, all of which natural spawns need.
        for entity in entities {
            self.spawn_entity(entity);
        }
    }

    pub fn get_world_age(&self) -> i64 {
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .world_age
    }

    /// `ServerLevel.getRaidAt` (`ServerLevel.java:1562-1565`) narrowed to the pre-raid activity
    /// needed by `RingBell` (`VillagerGoalPackages.java:231-245`).
    #[must_use]
    pub fn is_raid_pre_raid_at(&self, position: BlockPos) -> bool {
        self.raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_pre_raid_at(position)
    }

    /// `ServerLevel.getRaidAt` narrowed to "an active, not yet finished raid is here"
    /// (`Villager.customServerAiStep`, `Villager.java:263-268`).
    #[must_use]
    pub fn is_raid_active_at(&self, position: BlockPos) -> bool {
        self.raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_active_raid_at(position)
    }

    /// `ServerLevel.isRaided` (`ServerLevel.java:1566-1568`).
    pub fn is_raided_at(&self, position: BlockPos) -> bool {
        self.raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_raided_at(position)
    }

    /// Vanilla `MinecraftServer.forceGameTimeSynchronization`.
    ///
    /// Broadcasts current overworld `getGameTime()` with an empty clock map.
    /// Must run before [`crate::world::time::LevelTime::tick`]: the client
    /// already advanced to this number in `ClientLevel.tickTime()`. Sending the
    /// post-increment value, or a clock snapshot, makes `getGameTime()` hold
    /// for two client ticks, so `Entity.limitPistonMovement` does not reset
    /// `pistonDeltas` and clips the second honey/piston step at ±0.51.
    pub fn force_game_time_synchronization(&self, server: &Server) {
        let level_time = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        level_time.send_game_time_sync(server);
    }

    pub fn get_time_of_day(&self) -> i64 {
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .time_of_day
    }

    pub fn set_time_of_day(&self, time: i64) {
        let level_time = {
            let mut guard = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.set_time(time);
            guard.clone()
        };
        level_time.send_time(self);
    }

    pub fn is_raining(&self) -> bool {
        self.weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .raining
    }

    pub fn set_raining(&self, raining: bool) {
        if let Some(server) = self.server.upgrade() {
            let world_arc = server.get_world_from_dimension(&self.dimension);
            let mut event =
                crate::plugin::api::events::world::weather_change::WeatherChangeEvent::new(
                    world_arc, raining,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let mut weather = self
            .weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if weather.raining != raining {
            let thunder = weather.thundering;
            weather.set_weather_parameters(self, 0, 0, raining, thunder);
        }
    }

    pub fn is_thundering(&self) -> bool {
        self.weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thundering
    }

    pub fn set_thundering(&self, thundering: bool) {
        if let Some(server) = self.server.upgrade() {
            let world_arc = server.get_world_from_dimension(&self.dimension);
            let mut event =
                crate::plugin::api::events::world::weather_change::ThunderChangeEvent::new(
                    world_arc, thundering,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let mut weather = self
            .weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if weather.thundering != thundering {
            let raining = weather.raining;
            weather.set_weather_parameters(self, 0, 0, raining, thundering);
        }
    }

    /// Whether rain is currently falling onto `pos`.
    ///
    /// Mirrors vanilla `Level#isRainingAt`: it has to be raining, the topmost
    /// motion blocking block has to be at or below `pos`, the position has to
    /// see the sky, and the biome there has to have rain as its precipitation
    /// (so not snow, and not "no precipitation").
    pub fn is_raining_at(&self, pos: &BlockPos) -> bool {
        self.is_raining() && self.is_raining_at_unchecked(pos)
    }

    /// [`Self::is_raining_at`] without re-checking that it is raining at all.
    ///
    /// Callers that already know the world is raining use this so a single
    /// check does not take the weather lock once per position.
    pub(crate) fn is_raining_at_unchecked(&self, pos: &BlockPos) -> bool {
        // The heightmap runs first: it is cheaper than reaching into the light
        // engine and it is maintained on every block change.
        //
        // `get_heightmap_height` returns the Y of the topmost matching block,
        // whereas vanilla's `Heightmap#getFirstAvailable` returns that Y plus
        // one, hence the `+ 1` before comparing.
        if self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1 > pos.0.y {
            return false;
        }
        if !self.can_see_sky(pos) {
            return false;
        }
        // An unresolvable biome means "not raining here". Rain/snow is a biome property,
        // so with no biome there is nothing to evaluate; this matches the prior fix's
        // `tick_precipitation_chunk` skipping on the same failure. (Note: CLAUDE.md already
        // tracks `isRainingAt` as separately known-broken; this is not a fix for that row.)
        self.get_biome(pos).is_some_and(|biome| {
            biome
                .weather
                .is_rain_at(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
        })
    }

    /// Gets the y position of the first non air block from the top down
    pub fn get_top_block(&self, position: Vector2<i32>) -> i32 {
        let chunk_pos = Vector2::new(position.x >> 4, position.y >> 4);
        let relative_x = (position.x & 15) as usize;
        let relative_z = (position.y & 15) as usize;

        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let height = chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(
                        ChunkHeightmapType::WorldSurface,
                        position.x,
                        position.y,
                        self.dimension.min_y,
                    );

                if height >= self.dimension.min_y {
                    return height;
                }

                for y in (self.dimension.min_y..self.dimension.min_y + self.dimension.height).rev()
                {
                    if let Some(block_id) = chunk
                        .section
                        .get_block_absolute_y(relative_x, y, relative_z)
                        && !is_air(block_id)
                    {
                        return y;
                    }
                }
                self.dimension.min_y
            })
            .unwrap_or(self.dimension.min_y)
    }

    pub fn get_heightmap_height(&self, height_map: ChunkHeightmapType, x: i32, z: i32) -> i32 {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .unwrap_or(self.min_y)
    }

    #[allow(clippy::too_many_lines)]
    pub async fn spawn_bedrock_player(
        &self,
        base_config: &BasicConfiguration,
        player: Arc<Player>,
        server: &Arc<Server>,
    ) {
        static CREATIVE_CONTENT: std::sync::OnceLock<(
            Vec<CreativeGroupInfoPayload>,
            Vec<CreativeItemEntryPayload>,
        )> = std::sync::OnceLock::new();

        let level_info = server.level_info.load();
        let (rain_level, lightning_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (weather.rain_level, weather.thunder_level)
        };
        let runtime_id = player.entity_id() as u64;
        let (position, yaw, pitch) = if player.has_played_before.load(Ordering::Relaxed) {
            let position = player.position();
            let yaw = player.get_entity().yaw.load(); //info.spawn_angle;
            let pitch = player.get_entity().pitch.load();

            (position, yaw, pitch)
        } else {
            let spawn_position = Vector2::new(level_info.spawn_x, level_info.spawn_z);
            let chunk_pos = Vector2::new(level_info.spawn_x >> 4, level_info.spawn_z >> 4);
            self.level.get_or_fetch_chunk(chunk_pos, |_| ()).await;
            let top = self.get_top_block(spawn_position);
            let pos_y = if top > self.dimension.min_y {
                top + 1
            } else {
                level_info.spawn_y
            };

            let position = Vector3::new(
                f64::from(level_info.spawn_x) + 0.5,
                f64::from(pos_y),
                f64::from(level_info.spawn_z) + 0.5,
            );
            (position, level_info.spawn_yaw, level_info.spawn_pitch)
        };

        // Keep the server-side transform aligned with the StartGame position. In
        // particular, this ensures an early disconnect persists the real spawn.
        player.living_entity.entity.set_pos(position);
        player.living_entity.entity.set_rotation(yaw, pitch);
        player.living_entity.entity.last_pos.store(position);

        // Todo make the data less spread
        let level_settings = LevelSettings {
            seed: self.level.seed.0,
            spawn_biome_type: 0,
            custom_biome_name: String::new(),
            dimension: VarInt(0),
            generator_type: VarInt(1),
            world_gamemode: server
                .defaultgamemode
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .gamemode
                .into(),
            hardcore: base_config.hardcore,
            difficulty: VarInt(level_info.difficulty as i32),
            spawn_position: BlockPos::new(
                level_info.spawn_x,
                level_info.spawn_y,
                level_info.spawn_z,
            ),
            has_achievements_disabled: false,
            editor_world_type: VarInt(0),
            is_created_in_editor: false,
            is_exported_from_editor: false,
            day_cycle_stop_time: VarInt(-1),
            education_edition_offer: VarUInt(0),
            has_education_features_enabled: false,
            education_product_id: String::new(),
            rain_level,
            lightning_level,
            has_confirmed_platform_locked_content: false,
            was_multiplayer_intended: true,
            was_lan_broadcasting_intended: true,
            xbox_live_broadcast_setting: GamePublishSetting::Public,
            platform_broadcast_setting: GamePublishSetting::Public,
            commands_enabled: level_info.allow_commands,
            is_texture_packs_required: false,
            rule_data: Vec::new(),
            experiments: Experiments {
                toggles: Vec::new(),
                experiments_ever_toggled: false,
            },
            bonus_chest: false,
            has_start_with_map_enabled: false,
            // TODO Bedrock permission level are different
            permission_level: 2,
            server_simulation_distance: server
                .advanced_config
                .networking
                .bedrock
                .simulation_distance
                .get()
                .into(),
            has_locked_behavior_pack: false,
            has_locked_resource_pack: false,
            is_from_locked_world_template: false,
            is_using_msa_gamertags_only: false,
            is_from_world_template: false,
            is_world_template_option_locked: false,
            is_only_spawning_v1_villagers: false,
            is_disabling_personas: false,
            is_disabling_custom_skins: false,
            emote_chat_muted: false,
            game_version: CURRENT_BEDROCK_MC_VERSION.into(),
            limited_world_width: 0,
            limited_world_height: 0,
            new_nether: true,
            edu_shared_uri_button_name: String::new(),
            edu_shared_uri_link_uri: String::new(),
            override_force_experimental_gameplay_has_value: false,
            chat_restriction_level: 0,
            disable_player_interactions: false,
            server_editor_connection_policy: VarInt(0),
            allow_anonymous_block_drops_in_editor_worlds: false,
        };
        drop(level_info);

        let Some(client) = player.client.bedrock() else {
            return;
        };

        let start_game = CStartGame {
            entity_id: VarLong(runtime_id as _),
            runtime_entity_id: VarULong(runtime_id),
            player_gamemode: player.gamemode.load().into(),
            // Bedrock represents the local player at eye height; Pumpkin stores feet position.
            position: Vector3::new(
                position.x as f32,
                position.y as f32 + player.get_entity().entity_type.eye_height,
                position.z as f32,
            ),
            pitch,
            yaw,
            level_settings,
            level_id: String::new(),
            level_name: "Pumpkin world".to_string(),
            premium_world_template_id: String::new(),
            is_trial: false,
            rewind_history_size: VarInt(0),
            server_authoritative_block_breaking: true,
            current_level_time: self.get_world_age() as _,
            enchantment_seed: VarInt(0),
            block_properties_size: VarUInt(0),
            // TODO Make this unique
            multiplayer_correlation_id: Uuid::default().to_string(),
            enable_itemstack_net_manager: true,
            server_version: "Pumpkin Rust Server".to_string(),
            compound_id: 10,
            compound_len: VarUInt(0),
            compound_end: 0,
            block_registry_checksum: 0,
            world_template_id: Uuid::nil(),
            enable_clientside_generation: false,
            blocknetwork_ids_are_hashed: true,
            server_auth_sounds: true,
            server_join_information: None,
            telemetry: ServerTelemetryData {
                server_id: String::new(),
                scenario_id: String::new(),
                world_id: String::new(),
                owner_id: String::new(),
            },
        };
        client.send_packet(&CJigsawStructureData).await;
        client.send_packet(&CVoxelShapes).await;
        if let Ok(data) = client.serialize_packet(&start_game) {
            client.send_game_packet(data).await;
        }

        if let Ok(data) = client.serialize_packet(&CBiomeDefinitionList) {
            client.send_game_packet(data).await;
        }

        let item_registry = CItemRegistry {
            items: BedrockItem::ALL_BEDROCK_ITEMS
                .iter()
                .map(|b| ItemData {
                    item_name: b.registry_key.into(),
                    item_id: b.id,
                    is_component_based: b.component_based,
                    item_version: VarInt::from(match b.version {
                        BedrockItemVersion::Legacy => 0,
                        BedrockItemVersion::DataDriven => 1,
                        BedrockItemVersion::None => 2,
                    }),
                    component_data: b.definition_components.into(),
                })
                .collect::<Vec<_>>(),
        };
        if let Ok(data) = client.serialize_packet(&item_registry) {
            client.send_game_packet(data).await;
        }

        let (groups, entries) = CREATIVE_CONTENT.get_or_init(|| {
            let groups = pumpkin_data::bedrock_creative::CREATIVE_GROUPS
                .iter()
                .map(|g| {
                    let creative_category = match g.category {
                        1 => CreativeCategory::Construction,
                        2 => CreativeCategory::Nature,
                        3 => CreativeCategory::Equipment,
                        4 => CreativeCategory::Items,
                        5 => CreativeCategory::ItemCommandOnly,
                        _ => CreativeCategory::Undefined,
                    };
                    let icon_item = if g.icon_item_id != 0 {
                        NetworkItemDescriptor {
                            id: VarInt::from(g.icon_item_id),
                            stack_size: 1,
                            aux_value: VarUInt(g.icon_item_aux_value),
                            block_runtime_id: VarInt(0),
                            nbt_data: pumpkin_nbt::Nbt::default(),
                            place_on_blocks: Vec::new(),
                            destroy_blocks: Vec::new(),
                            shield_blocking_tick: 0,
                        }
                    } else {
                        NetworkItemDescriptor::default()
                    };

                    CreativeGroupInfoPayload {
                        creative_category,
                        name: g.name.to_string(),
                        group_icon_item: icon_item,
                    }
                })
                .collect::<Vec<_>>();

            let entries = pumpkin_data::bedrock_creative::CREATIVE_ENTRIES
                .iter()
                .enumerate()
                .map(|(i, e)| CreativeItemEntryPayload {
                    id: VarUInt((i + 1) as u32),
                    item: NetworkItemDescriptor {
                        id: VarInt::from(e.item_id),
                        stack_size: 1,
                        aux_value: VarUInt(e.item_aux_value),
                        block_runtime_id: VarInt(0),
                        nbt_data: pumpkin_nbt::Nbt::default(),
                        place_on_blocks: Vec::new(),
                        destroy_blocks: Vec::new(),
                        shield_blocking_tick: 0,
                    },
                    group_index: VarUInt(e.group_index),
                })
                .collect::<Vec<_>>();

            (groups, entries)
        });
        let creative_content = CCreativeContent { groups, entries };
        if let Ok(data) = client.serialize_packet(&creative_content) {
            client.send_game_packet(data).await;
        }

        let crafting_data = pumpkin_protocol::bedrock::client::CCraftingData {
            recipes: crate::net::bedrock::recipe::crafting_data().to_vec(),
            clean_recipes: false,
        };
        if let Ok(data) = client.serialize_packet(&crafting_data) {
            client.send_game_packet(data).await;
        }

        player.on_screen_handler_opened(&player.player_screen_handler);

        {
            let mut abilities = player
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            abilities.set_for_gamemode(player.gamemode.load());
        };

        let entity = &player.get_entity();
        let metadata = entity.bedrock_metadata();

        let actor_data = CSetActorData {
            target_runtime_id: VarULong(runtime_id),
            actor_data: metadata,
            synced_properties: PropertySyncData {
                int_entries_list: HashMap::new(),
                float_entries_list: HashMap::new(),
            },
            tick: VarULong(0),
        };
        if let Ok(data) = client.serialize_packet(&actor_data) {
            client.send_game_packet(data).await;
        }
        player.send_abilities_update();

        {
            let command_dispatcher = server.command_dispatcher.load();
            client_suggestions::send_bedrock_commands_packet(&player, server, &command_dispatcher);
        };

        client
            .enqueue_client_packet(&CUpdateAttributes {
                target_runtime_id: VarULong(runtime_id),
                attribute_list: vec![
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.1,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.1,
                        name: "minecraft:movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.02,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.02,
                        name: "minecraft:underwater_movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 1.0,
                        current_value: 0.08,
                        default_min_value: 0.0,
                        default_max_value: 1.0,
                        default_value: 0.08,
                        name: "minecraft:gravity".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 400.0,
                        current_value: 400.0,
                        default_min_value: 0.0,
                        default_max_value: 400.0,
                        default_value: 400.0,
                        name: "minecraft:air".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.living_entity.health.load(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:health".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.hunger_manager.level.load().into(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:player.hunger".to_string(),
                        modifiers: Vec::new(),
                    },
                ],
                tick: VarULong(0),
            })
            .await;

        // --- MULTIPLAYER BROADCASTING ---

        let gameprofile = &player.gameprofile;

        // 1. Broadcast the new Bedrock player to everyone else (Java + Bedrock)
        let bedrock_player_list = CPlayerList {
            action: CPlayerList::ACTION_ADD,
            entries: vec![PlayerListEntry {
                uuid: gameprofile.id,
                entity_unique_id: VarLong(runtime_id as i64),
                username: gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: (**player.bedrock_skin.load()).clone(),
                is_teacher: false,
                is_host: false,
                is_sub_client: false,
                player_color: [0, 0, 0, 0],
            }],
        };

        let gamemode = player.gamemode.load();
        self.broadcast_packet_except_editioned(
            &[gameprofile.id],
            &CPlayerInfoUpdate::new(
                (PlayerInfoFlags::ADD_PLAYER
                    | PlayerInfoFlags::UPDATE_GAME_MODE
                    | PlayerInfoFlags::UPDATE_LISTED
                    | PlayerInfoFlags::UPDATE_LATENCY
                    | PlayerInfoFlags::UPDATE_LIST_PRIORITY
                    | PlayerInfoFlags::UPDATE_HAT)
                    .bits(),
                &[pumpkin_protocol::java::client::play::Player {
                    uuid: gameprofile.id,
                    actions: &[
                        PlayerAction::AddPlayer {
                            name: &gameprofile.name,
                            properties: &gameprofile.properties.load(),
                        },
                        PlayerAction::UpdateGameMode(VarInt(gamemode as i32)),
                        PlayerAction::UpdateListed(true),
                        PlayerAction::UpdateLatency(VarInt(0)),
                        PlayerAction::UpdateListOrder(VarInt(0)),
                        PlayerAction::UpdateHat(true),
                    ],
                }],
            ),
            &bedrock_player_list,
        );

        // 2. Send existing players' list entries to our new Bedrock client
        let players = self.players.load();

        for existing_player in players
            .iter()
            .filter(|p| p.gameprofile.id != gameprofile.id)
        {
            client
                .send_packet(&existing_player.bedrock_player_list())
                .await;
        }

        // Vanilla `PlayerList.placeNewPlayer` calls `ServerLevel.addNewPlayer` after the
        // player-info packets; the entity tracker then spawns this player (`AddPlayer` for
        // Bedrock viewers) for everyone in range, and every tracked player/entity in range for
        // this client.
        self.track_joined_player(&player);
        self.send_player_equipment(&player);

        player.has_played_before.store(true, Ordering::Relaxed);

        // 3. Trigger Join Event and Broadcast Join Message
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_JOINED,
            translation::bedrock::MULTIPLAYER_PLAYER_JOINED,
            [TextComponent::text(player.gameprofile.name.clone())],
        )
        .color_named(NamedColor::Yellow);

        let mut event = PlayerJoinEvent::new(player.clone(), msg_comp);
        server.plugin_manager.fire(server, &mut event).await;

        if !event.cancelled {
            self.broadcast_system_message(&event.join_message, false);
            info!("{}", event.join_message.to_pretty_console());
        }
    }

    #[expect(clippy::too_many_lines)]
    pub async fn spawn_java_player(
        &self,
        base_config: &BasicConfiguration,
        player: &Arc<Player>,
        server: &Arc<Server>,
    ) {
        let dimensions: Vec<ResourceLocation> = server
            .dimensions
            .iter()
            .map(|d| ResourceLocation::from(d.minecraft_name))
            .collect();

        // This code follows the vanilla packet order
        let entity_id = player.entity_id();
        let gamemode = player.gamemode.load();
        let level_info = self.level_info.load();
        // `ServerPlayer.createCommonSpawnInfo` includes the persisted last-death location in
        // the login spawn data (`ServerPlayer.java:2168-2180`).
        let last_death_location = player.get_last_death_location();
        debug!(
            "spawning player {}, entity id {}",
            player.gameprofile.name, entity_id
        );

        let Some(client) = player.client.java() else {
            return;
        };
        // Send the login packet for our new player
        client
            .send_packet(&CLogin::new(
                entity_id,
                base_config.hardcore,
                &dimensions,
                server
                    .advanced_config
                    .networking
                    .java
                    .max_players
                    .try_into()
                    .unwrap_or(u16::MAX.into()),
                server
                    .advanced_config
                    .networking
                    .java
                    .view_distance
                    .get()
                    .into(), //  TODO: view distance
                server
                    .advanced_config
                    .networking
                    .java
                    .simulation_distance
                    .get()
                    .into(), // TODO: sim view dinstance
                level_info.game_rules.reduced_debug_info,
                !level_info.game_rules.immediate_respawn,
                level_info.game_rules.limited_crafting,
                PlayerSpawnData::new(
                    self.dimension.clone(),
                    biome::hash_seed(self.level.seed.0), // seed
                    gamemode as u8,
                    player
                        .previous_gamemode
                        .load()
                        .map_or(-1, |gamemode| gamemode as i8),
                    false,
                    false,
                    last_death_location,
                    VarInt(player.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                    self.sea_level.into(),
                ),
                server.advanced_config.networking.java.online_mode,
                // This should stay true even when reports are disabled.
                // It prevents the annoying popup when joining the server.
                true,
            ))
            .await;

        // Send the current ticking state to the new player so they are in sync.
        server.tick_rate_manager.update_joining_player(player).await;

        // Permissions, i.e. the commands a player may use.
        player.send_permission_lvl_update();

        // The recipe book, sent right after permissions as `PlayerList.java:191` does.
        player.send_initial_recipe_book();

        // Difficulty of the world
        player.send_difficulty_update();
        {
            let command_dispatcher = server.command_dispatcher.load();

            client_suggestions::send_c_commands_packet(player, server, &command_dispatcher);
        };
        if client.version.load() < JavaMinecraftVersion::V_1_20_2
            && client.version.load() >= JavaMinecraftVersion::V_1_13
        {
            let version = client.version.load();
            let mut tags = Vec::new();
            for &key in pumpkin_data::tag::RegistryKey::NETWORK_KEYS {
                if pumpkin_data::tag::get_registry_key_tags(version, key)
                    .is_some_and(|map| !map.is_empty())
                {
                    tags.push(key);
                }
            }
            let packet = pumpkin_protocol::java::client::play::CUpdateTagsPlay::new(&tags);
            client.send_packet(&packet).await;
        }

        let (position, yaw, pitch) = if player.has_played_before.load(Ordering::Relaxed) {
            let position = player.position();
            let yaw = player.get_entity().yaw.load(); //info.spawn_angle;
            let pitch = player.get_entity().pitch.load();

            (position, yaw, pitch)
        } else {
            let info = &self.level_info.load();
            let position = spawn_finder::find_safe_world_spawn(
                self,
                BlockPos(Vector3::new(info.spawn_x, info.spawn_y, info.spawn_z)),
            )
            .await;
            (position, info.spawn_yaw, info.spawn_pitch)
        };

        // Load chunks around the real spawn position before teleporting the client there.
        player.living_entity.entity.set_pos(position);
        player.living_entity.entity.set_rotation(yaw, pitch);
        player.living_entity.entity.last_pos.store(position);
        chunker::update_position(player);

        let center_chunk = player.living_entity.entity.chunk_pos.load();
        let chunk = self
            .level
            .get_or_fetch_chunk(center_chunk, std::clone::Clone::clone)
            .await;
        if let Some(server) = self.server.upgrade() {
            let mut event =
                crate::plugin::world::chunk_send::ChunkSend::new(player.world(), chunk.clone());
            server.plugin_manager.fire(&server, &mut event).await;
            if event.cancelled {
                return;
            }
        }
        client.send_chunks(&[chunk]).await;
        player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_sent_out_of_band(center_chunk);

        debug!("Sending player teleport to {}", player.gameprofile.name);
        player.request_teleport(position, yaw, pitch);

        let gameprofile = &player.gameprofile;
        let bedrock_player_list = CPlayerList {
            action: CPlayerList::ACTION_ADD,
            entries: vec![PlayerListEntry {
                uuid: gameprofile.id,
                entity_unique_id: VarLong(entity_id as i64),
                username: gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: (**player.bedrock_skin.load()).clone(),
                is_teacher: false,
                is_host: false,
                is_sub_client: false,
                player_color: [0, 0, 0, 0],
            }],
        };

        let player_actions = [
            PlayerAction::AddPlayer {
                name: &gameprofile.name,
                properties: &gameprofile.properties.load(),
            },
            PlayerAction::UpdateGameMode(VarInt(gamemode as i32)),
            PlayerAction::UpdateListed(true),
            PlayerAction::UpdateLatency(VarInt(0)),
            PlayerAction::UpdateListOrder(VarInt(0)),
            PlayerAction::UpdateHat(true),
        ];
        let java_player = [pumpkin_protocol::java::client::play::Player {
            uuid: gameprofile.id,
            actions: &player_actions,
        }];
        let player_info_update = CPlayerInfoUpdate::new(Self::TAB_LIST_ADD_FLAGS, &java_player);

        self.broadcast_editioned(&player_info_update, &bedrock_player_list);

        // If the player has a custom tab_list_name, send an update for it
        if let Some(tab_list_name) = player.get_tab_list_name() {
            let actions = [PlayerAction::UpdateDisplayName(Some(&tab_list_name))];
            let java_player = [pumpkin_protocol::java::client::play::Player {
                uuid: gameprofile.id,
                actions: &actions,
            }];
            self.broadcast_packet_all(&CPlayerInfoUpdate::new(
                PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
                &java_player,
            ));
        }

        // Here, we send all the infos of players who already joined.
        let mut players_tab_list_names = Vec::new();
        {
            let players = self.players.load();
            let mut data_to_process = Vec::new();
            for p in players
                .iter()
                .filter(|p| p.gameprofile.id != player.gameprofile.id)
            {
                let props_guard = p.gameprofile.properties.load();
                data_to_process.push((props_guard, p));
            }

            let mut current_player_data = Vec::new();
            for (properties, player) in &data_to_process {
                let chat_session = player
                    .chat_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tab_list_name = player.get_tab_list_name();

                let mut player_actions = vec![PlayerAction::AddPlayer {
                    name: &player.gameprofile.name,
                    properties,
                }];

                if base_config.allow_chat_reports {
                    let initialized = chat_session.session_id != uuid::Uuid::nil()
                        && !chat_session.public_key.is_empty()
                        && !chat_session.signature.is_empty();
                    player_actions.push(PlayerAction::InitializeChat(initialized.then(|| {
                        InitChat {
                            session_id: chat_session.session_id,
                            expires_at: chat_session.expires_at,
                            public_key: chat_session.public_key.clone(),
                            signature: chat_session.signature.clone(),
                        }
                    })));
                }

                player_actions.extend([
                    PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
                    PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
                    PlayerAction::UpdateLatency(VarInt(
                        player.tab_list_latency.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateListOrder(VarInt(
                        player.tab_list_order.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateHat(true),
                ]);
                drop(chat_session);

                current_player_data.push((&player.gameprofile.id, player_actions));

                // Collect tab_list_names for sending later
                if tab_list_name.is_some() {
                    players_tab_list_names.push((player.gameprofile.id, tab_list_name));
                }
            }

            let mut action_flags = PlayerInfoFlags::ADD_PLAYER
                | PlayerInfoFlags::UPDATE_LISTED
                | PlayerInfoFlags::UPDATE_LATENCY
                | PlayerInfoFlags::UPDATE_LIST_PRIORITY
                | PlayerInfoFlags::UPDATE_GAME_MODE
                | PlayerInfoFlags::UPDATE_HAT;
            if base_config.allow_chat_reports {
                action_flags |= PlayerInfoFlags::INITIALIZE_CHAT;
            }

            let entries = current_player_data
                .iter()
                .map(|(id, actions)| java::client::play::Player {
                    uuid: **id,
                    actions,
                })
                .collect::<Vec<_>>();

            debug!("Sending player info to {}", player.gameprofile.name);
            client
                .enqueue_client_packet(&CPlayerInfoUpdate::new(action_flags.bits(), &entries))
                .await;

            // Send tab_list_names for existing players with custom names
            for (player_id, tab_list_name) in &players_tab_list_names {
                if let Some(name) = tab_list_name {
                    let actions = [PlayerAction::UpdateDisplayName(Some(name))];
                    let java_player = [pumpkin_protocol::java::client::play::Player {
                        uuid: *player_id,
                        actions: &actions,
                    }];
                    client
                        .enqueue_client_packet(&CPlayerInfoUpdate::new(
                            PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
                            &java_player,
                        ))
                        .await;
                }
            }
        };

        player.send_client_information();

        player.send_abilities_update();

        // Sync selected slot
        player.enqueue_set_held_item_packet(&CSetSelectedSlot::new(
            player.get_inventory().get_selected_slot() as i8,
        ));

        if client.version.load() >= JavaMinecraftVersion::V_1_20_2 {
            // Start waiting for level chunks. Sets the "Loading Terrain" screen (Added in 1.20.2)
            debug!("Sending waiting chunks to {}", player.gameprofile.name);
            client
                .send_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0))
                .await;
        }

        self.worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .init_client(client);

        // Sends initial time
        player.send_time(self);

        // Sends initial scoreboard state
        player.send_scoreboard();

        let (spawn_block_pos, yaw, pitch) = {
            let level_info_lock = self.level_info.load();
            (
                BlockPos::new(
                    level_info_lock.spawn_x,
                    level_info_lock.spawn_y,
                    level_info_lock.spawn_z,
                ),
                level_info_lock.spawn_yaw,
                level_info_lock.spawn_pitch,
            )
        };

        client
            .send_packet(&CPlayerSpawnPosition::new(
                spawn_block_pos,
                yaw,
                pitch,
                self.dimension.minecraft_name.to_owned(),
            ))
            .await;

        // Send initial weather state
        let (is_raining, rain_level, thunder_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                weather.raining,
                weather.rain_level.clamp(0.0, 1.0),
                weather.thunder_level.clamp(0.0, 1.0),
            )
        };
        if is_raining {
            client
                .enqueue_client_packet(&CGameEvent::new(GameEvent::BeginRaining, 0.0))
                .await;

            client
                .enqueue_client_packet(&CGameEvent::new(GameEvent::RainLevelChange, rain_level))
                .await;
            client
                .enqueue_client_packet(&CGameEvent::new(
                    GameEvent::ThunderLevelChange,
                    thunder_level,
                ))
                .await;
        }

        // Vanilla `PlayerList.placeNewPlayer` calls `ServerLevel.addNewPlayer` after the
        // player-info packets and `sendLevelInfo`; the entity tracker then spawns this player
        // for everyone in range and every tracked player/entity in range for this client.
        self.track_joined_player(player);

        let player_bossbars = server
            .bossbars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_player_bars(&player.gameprofile.id)
            .map(|bars| bars.into_iter().cloned().collect::<Vec<_>>());
        if let Some(bossbars) = player_bossbars {
            for bossbar in &bossbars {
                player.send_bossbar(bossbar);
            }
        }

        player.has_played_before.store(true, Ordering::Relaxed);
        player.on_screen_handler_opened(&player.player_screen_handler);

        player.send_active_effects();
        player.breath_manager.send_air_supply(player);
        self.send_player_equipment(player);

        // PlayerList.placeNewPlayer sends ClientboundUpdateRecipesPacket (furnace/smithing
        // slot item sets and the stonecutter buttons) regardless of the recipe book.
        if let crate::net::ClientPlatform::Java(java_client) = player.client.as_ref()
            && java_client.version.load() >= JavaMinecraftVersion::V_1_21_2
        {
            let dynamic_recipes = server.recipe_manager.get_dynamic_recipes_internal();
            let update_packet =
                pumpkin_protocol::java::client::play::CUpdateRecipes::new(&dynamic_recipes);
            if let Ok(data) = java_client.serialize_packet(&update_packet) {
                java_client.send_packet_now(data).await;
            }
        }

        if let crate::net::ClientPlatform::Java(java_client) = player.client.as_ref()
            && server.advanced_config.recipe.send_recipes
            && java_client.version.load() >= JavaMinecraftVersion::V_1_21_2
        {
            let settings_packet = CRecipeBookSettings::default_closed();
            if let Ok(data) = java_client.serialize_packet(&settings_packet) {
                java_client.send_packet_now(data).await;
            }
            // Additive, not a replace: `send_initial_recipe_book` has already sent this
            // player's own unlocked set, and `replace = true` here would wipe it. Dynamic
            // plugin recipes are an extension on top of that set, not a substitute for it.
            let dynamic_recipes = server.recipe_manager.get_dynamic_recipes();
            let add_packet = CRecipeBookAdd::new(false, &dynamic_recipes);
            if let Ok(data) = java_client.serialize_packet(&add_packet) {
                java_client.send_packet_now(data).await;
            }
        }
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_JOINED,
            translation::bedrock::MULTIPLAYER_PLAYER_JOINED,
            [TextComponent::text(player.gameprofile.name.clone())],
        )
        .color_named(NamedColor::Yellow);
        let mut event = PlayerJoinEvent::new(player.clone(), msg_comp);

        // Send scoreboard state (tracked objectives + display slots + scores) to joining player
        self.scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_state_to_player(player.as_ref());

        server.plugin_manager.fire(server, &mut event).await;

        if !event.cancelled {
            self.broadcast_system_message(&event.join_message, false);
            // TODO: Switch to structured logging, e.g. info!(player = %name, "connected")
            info!("{}", event.join_message.to_pretty_console());
        }
    }

    fn send_player_equipment(&self, from: &Player) {
        let held_item = from.inventory.held_item();
        let mut equipment_list = vec![(EquipmentSlot::MAIN_HAND.discriminant(), held_item.clone())];

        let equipment_guard = from
            .inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (slot, item_stack) in &equipment_guard.equipment {
            equipment_list.push((slot.discriminant(), item_stack.clone()));
        }
        drop(equipment_guard);

        let equipment: Vec<(i8, ItemStackSerializer)> = equipment_list
            .iter()
            .map(|(slot, stack)| (*slot, ItemStackSerializer::from(stack.clone())))
            .collect();
        let je_packet = CSetEquipment::new(from.entity_id().into(), equipment);

        let be_mob_equipment = pumpkin_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (from.entity_id() as u64).into(),
            item: (&held_item).into(),
            slot: 0,
            selected_slot: 0,
            container_id: 0,
        };

        self.send_to_tracking_players_editioned(from.get_entity(), &je_packet, &be_mob_equipment);
    }

    pub fn send_world_info(&self, player: &Arc<Player>) {
        if let ClientPlatform::Java(client) = player.client.as_ref() {
            self.worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .init_client(client);
        }

        // Vanilla `PlayerList.sendLevelInfo` (`PlayerList.java:650`) sends
        // `clockManager().createFullSyncPacket()` here. The player missed
        // every periodic `send_game_time_sync` broadcast while in another
        // dimension, so without this full sync their sky stays at the time
        // they left with until the next `/time`, sleep, or relog.
        player.send_time(self);

        // TODO: World spawn (compass stuff)

        if let ClientPlatform::Java(client) = player.client.as_ref()
            && client.version.load() >= JavaMinecraftVersion::V_1_20_2
        {
            player.try_send_client_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0));
        }

        // Other players receive this player's spawn through the entity tracker pairing
        // (`World::track_respawned_player`), as vanilla only pairs via `ChunkMap.TrackedEntity`.

        player.send_client_information();
        // The client just re-created the player entity (respawn or dimension change), so
        // it dropped its entity data; push it again or things like the second skin layer
        // stay hidden until the next change.
        player.get_entity().refresh_synced_data();

        chunker::start_watching(player);
        // Update commands

        player.set_health(20.0);
    }

    pub fn explode(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        self.explode_with_calculator(position, power, interaction, None);
    }

    pub fn explode_with_calculator(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
        damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    ) {
        self.explode_with_calculator_from(position, power, interaction, None, damage_calculator);
    }

    /// Runs an explosion while preserving the source type needed by the vanilla
    /// `Entity.onExplosionHit` callback (`ServerExplosion.java:201-208`).
    pub fn explode_with_calculator_from(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
        source_type: Option<&'static pumpkin_data::entity::EntityType>,
        damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    ) {
        let block_interaction = self.get_block_interaction(interaction);
        let mut explosion = Explosion::new(power, position, block_interaction);
        if let Some(source_type) = source_type {
            explosion = explosion.with_source_type(source_type);
        }
        if let Some(calc) = damage_calculator {
            explosion = explosion.with_damage_calculator(calc);
        }
        self.run_explosion(&explosion, position, power);
    }

    pub fn explode_tnt_minecart(self: &Arc<Self>, position: Vector3<f64>, power: f32) {
        let block_interaction = self.get_block_interaction(ExplosionInteraction::Tnt);
        let explosion = Explosion::new(power, position, block_interaction).preserving_rails();
        self.run_explosion(&explosion, position, power);
    }

    #[must_use]
    pub fn get_block_interaction(&self, interaction: ExplosionInteraction) -> BlockInteraction {
        let game_rules = &self.level_info.load().game_rules;
        match interaction {
            ExplosionInteraction::None => BlockInteraction::Keep,
            ExplosionInteraction::Block => {
                Self::get_destroy_type(game_rules.block_explosion_drop_decay)
            }
            ExplosionInteraction::Mob => {
                if game_rules.mob_griefing {
                    Self::get_destroy_type(game_rules.mob_explosion_drop_decay)
                } else {
                    BlockInteraction::Keep
                }
            }
            ExplosionInteraction::Tnt => {
                Self::get_destroy_type(game_rules.tnt_explosion_drop_decay)
            }
            ExplosionInteraction::Trigger => BlockInteraction::TriggerBlock,
        }
    }

    #[must_use]
    pub const fn get_destroy_type(drop_decay: bool) -> BlockInteraction {
        if drop_decay {
            BlockInteraction::DestroyWithDecay
        } else {
            BlockInteraction::Destroy
        }
    }

    /// `Level.explode(..., fire = true)`: the blast that leaves fires behind (ghast and blaze
    /// fireballs, a respawn anchor detonating outside the Nether). Vanilla passes the same
    /// game-rule-derived flag for fire as for block destruction, so a blast that was demoted to
    /// `Keep` (mob griefing off) also places no fire.
    pub fn explode_with_fire(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        let block_interaction = self.get_block_interaction(interaction);
        let mut explosion = Explosion::new(power, position, block_interaction);
        if block_interaction != BlockInteraction::Keep {
            explosion = explosion.creating_fire();
        }
        self.run_explosion(&explosion, position, power);
    }

    /// Like [`Self::explode_with_fire`], but with a custom [`ExplosionDamageCalculator`]
    /// (e.g. `RespawnAnchorBlock.explode`'s water-softened resistance at its own position,
    /// `RespawnAnchorBlock.java:159-176`).
    pub fn explode_with_fire_and_calculator(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
        damage_calculator: Arc<dyn ExplosionDamageCalculator>,
    ) {
        let block_interaction = self.get_block_interaction(interaction);
        let mut explosion = Explosion::new(power, position, block_interaction)
            .with_damage_calculator(damage_calculator);
        if block_interaction != BlockInteraction::Keep {
            explosion = explosion.creating_fire();
        }
        self.run_explosion(&explosion, position, power);
    }

    /// Damage-less, block-preserving knockback used by enchantment effect components
    /// such as Wind Burst (`minecraft:explode` with no `damage_type`).
    pub fn explode_knockback_only(
        self: &Arc<Self>,
        position: Vector3<f64>,
        radius: f64,
        knockback_multiplier: f32,
    ) {
        Explosion::new_knockback_only(position, radius, knockback_multiplier).explode(self);

        // Vanilla passes the gust emitters and `BREEZE_WIND_CHARGE_BURST` to `Level.explode`,
        // so a wind burst is seen and heard rather than being an invisible shove.
        let particle = if radius < 2.0 {
            Particle::GustEmitterSmall
        } else {
            Particle::GustEmitterLarge
        };
        self.send_explosion_effect(
            position,
            radius as f32,
            0,
            particle,
            Sound::EntityBreezeWindBurst,
        );
    }

    fn run_explosion(self: &Arc<Self>, explosion: &Explosion, position: Vector3<f64>, power: f32) {
        let mut event = crate::plugin::api::events::entity::entity_explode::EntityExplodeEvent::new(
            0, position, power,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return;
        }

        let block_count = explosion.explode(self);
        let particle = if power < 2.0 {
            Particle::Explosion
        } else {
            Particle::ExplosionEmitter
        };
        self.send_explosion_effect(
            position,
            power,
            block_count as i32,
            particle,
            Sound::EntityGenericExplode,
        );
    }

    /// The client half of an explosion: `Level.explode` always follows the server-side work with
    /// an explosion packet carrying the particle and sound for that kind of blast.
    fn send_explosion_effect(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        block_count: i32,
        particle: Particle,
        sound: Sound,
    ) {
        for player in self.players.load().iter() {
            if player.position().squared_distance_to_vec(&position) > 4096.0 {
                continue;
            }

            let mut sound_id = sound as u16;
            if let ClientPlatform::Java(java_client) = player.client.as_ref() {
                sound_id = remap_sound_id_for_version(sound_id, java_client.version.load());
            }

            player.try_send_client_packet(&CExplosion::new(
                position,
                power,
                block_count,
                None,
                VarInt(particle as i32),
                IdOr::<SoundEvent>::Id(sound_id),
            ));
        }
    }

    pub(crate) fn despawn_dead_java_player_for_bedrock(&self, subject: &Entity) {
        let Some(player) = self.get_player_by_id(subject.entity_id) else {
            return;
        };
        if matches!(player.client.as_ref(), ClientPlatform::Java(_)) {
            self.broadcast_to_chunk_bedrock(
                subject.chunk_pos.load(),
                &CRemoveActor::new(VarLong(subject.entity_id.into())),
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    pub async fn respawn_player(self: &Arc<Self>, player: &Arc<Player>, alive: bool) {
        // `ServerPlayer.createCommonSpawnInfo` forwards `getLastDeathLocation`
        // (`ServerPlayer.java:2168-2180`).
        let last_death_location = player.get_last_death_location();

        let data_kept = u8::from(alive);
        let was_spectator = player.gamemode.load() == GameMode::Spectator;

        let server = self.server.upgrade();
        let default_world = server.as_ref().map_or_else(
            || self.clone(),
            |s| s.get_world_from_dimension(&Dimension::OVERWORLD),
        );

        // Copy spawn info from default world level_info to avoid holding lock across await
        let (spawn_x, spawn_y, spawn_z, spawn_yaw, spawn_pitch, keep_inventory) = {
            let info = default_world.level_info.load();
            (
                info.spawn_x,
                info.spawn_y,
                info.spawn_z,
                info.spawn_yaw,
                info.spawn_pitch,
                info.game_rules.keep_inventory,
            )
        };

        // Get respawn position and dimension
        let (position, yaw, pitch, respawn_dimension) = if let Some(respawn) =
            player.calculate_respawn_point().await
        {
            (
                respawn.position,
                respawn.yaw,
                respawn.pitch,
                respawn.dimension,
            )
        } else {
            // `ServerPlayer.findRespawnPositionAndUseSpawnBlock` (`ServerPlayer.java:1009-1027`):
            // a set respawn point whose level exists but yields no position is
            // `missingRespawnBlock` -- forced (`/spawnpoint`) points included -- so `PlayerList.respawn`
            // (`PlayerList.java:396-407`) drops the config and sends `NO_RESPAWN_BLOCK_AVAILABLE`.
            // A point whose level is missing takes `createDefault` instead and keeps its config.
            let missing_respawn_block = {
                let mut guard = player
                    .respawn_point
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let level_exists = guard.as_ref().is_some_and(|point| {
                    server.as_ref().is_none_or(|s| {
                        s.worlds
                            .load()
                            .iter()
                            .any(|w| w.dimension.minecraft_name == point.dimension.minecraft_name)
                    })
                });
                if level_exists {
                    *guard = None;
                }
                level_exists
            };
            if missing_respawn_block {
                player
                    .send_client_packet(&CGameEvent::new(GameEvent::NoRespawnBlockAvailable, 0.0))
                    .await;
            }

            // `ServerPlayer.findRespawnPositionAndUseSpawnBlock`: without a respawn block the
            // player goes to the world spawn, which lives in the default (overworld) level,
            // adjusted by `PlayerSpawnFinder` (`adjustSpawnLocation`).
            let spawn_pos = spawn_finder::find_safe_world_spawn(
                &default_world,
                BlockPos(Vector3::new(spawn_x, spawn_y, spawn_z)),
            )
            .await;

            (
                spawn_pos,
                spawn_yaw,
                spawn_pitch,
                default_world.dimension.clone(),
            )
        };

        let mut spawn_loc_event = crate::plugin::api::events::player::player_spawn_location::PlayerSpawnLocationEvent::new(
            player.clone(),
            position,
        );
        if let Some(ref s) = server {
            s.plugin_manager.fire(s, &mut spawn_loc_event).await;
        }
        let position = spawn_loc_event.spawn_pos;

        // Candidate destination world for a cross-dimension respawn.
        let candidate_world = if respawn_dimension == self.dimension {
            None
        } else {
            server.as_ref().map_or_else(
                || {
                    warn!("Could not get server for cross-dimension respawn");
                    None
                },
                |s| {
                    let worlds = s.worlds.load();
                    worlds
                        .iter()
                        .find(|w| w.dimension == respawn_dimension)
                        .cloned()
                },
            )
        };

        // Fire PlayerChangeWorldEvent (cancellable) before the transfer; it runs before
        // the non-cancellable PlayerRespawnEvent, which observes the resolved world.
        let (resolved_world, position, yaw, pitch) = if let Some(new_world) = candidate_world {
            if let Some(ref s) = server {
                let mut event = PlayerChangeWorldEvent {
                    player: player.clone(),
                    previous_world: self.clone(),
                    new_world: new_world.clone(),
                    position,
                    yaw,
                    pitch,
                    cancelled: false,
                };
                s.plugin_manager.fire(s, &mut event).await;

                if event.cancelled {
                    (None, position, yaw, pitch)
                } else {
                    let destination = event.new_world;
                    let position = event.position;
                    let yaw = event.yaw;
                    let pitch = event.pitch;

                    // Skip the transfer if redirected back to the current world.
                    if destination.uuid != self.uuid {
                        debug!(
                            "Cross-dimension respawn: {} -> {}",
                            self.dimension.minecraft_name, destination.dimension.minecraft_name
                        );

                        // Detach from the old world before publishing into the new one, so no
                        // observer sees the player in a world whose chunk manager doesn't match.
                        self.remove_player(player, false).await;
                        player.unload_watched_chunks(self).await;
                        player.change_world_chunks(&self.level, &destination);
                        player.living_entity.entity.set_world(destination.clone());
                        destination.players.rcu(|current_list| {
                            let mut new_list = (**current_list).clone();
                            new_list.push(player.clone());
                            new_list
                        });
                    }

                    (Some(destination), position, yaw, pitch)
                }
            } else {
                warn!("Server dropped during cross-dimension respawn");
                (None, position, yaw, pitch)
            }
        } else {
            if respawn_dimension != self.dimension {
                warn!(
                    "Target world {:?} not found, using world spawn in {:?}",
                    respawn_dimension, self.dimension
                );
            }
            (None, position, yaw, pitch)
        };

        // Cancelled or unresolved cross-dimension respawns fall back to the current
        // world's spawn below; otherwise the resolved values from the event apply.
        let (target_world, position, yaw, pitch) = if let Some(ref new_world) = resolved_world {
            (new_world.clone(), position, yaw, pitch)
        } else if respawn_dimension != self.dimension {
            let fallback_pos = spawn_finder::find_safe_world_spawn(
                self,
                BlockPos(Vector3::new(spawn_x, spawn_y, spawn_z)),
            )
            .await;
            (self.clone(), fallback_pos, spawn_yaw, spawn_pitch)
        } else {
            (self.clone(), position, yaw, pitch)
        };

        // Notify plugins that the player has respawned (non-cancellable).
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire(
                    &server,
                    &mut PlayerRespawnEvent::new(
                        player.clone(),
                        self.clone(),
                        target_world.clone(),
                        position,
                        yaw,
                        pitch,
                        alive,
                    ),
                )
                .await;
        }

        // Send respawn packet with target dimension (using send_packet_now to ensure proper order)
        player
            .send_client_packet(&CRespawn::new(
                PlayerSpawnData::new(
                    target_world.dimension.clone(),
                    biome::hash_seed(target_world.level.seed.0),
                    player.gamemode.load() as u8,
                    player.gamemode.load() as i8,
                    false,
                    false,
                    last_death_location,
                    VarInt(player.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                    target_world.sea_level.into(),
                ),
                data_kept,
            ))
            .await;

        // Inform the client of the default spawn position so the client doesn't
        // fall back to (0, 2, 0) while the world reloads (fixes rubberbanding).
        // This must be sent after the CRespawn packet for proper client positioning.
        let spawn_block_pos = BlockPos(Vector3::new(
            position.x.round() as i32,
            position.y.round() as i32,
            position.z.round() as i32,
        ));
        let bedrock_dimension = match target_world.dimension.minecraft_name {
            "minecraft:the_nether" => 1,
            "minecraft:the_end" => 2,
            _ => 0,
        };
        player
            .send_packet_now_editioned(
                &CPlayerSpawnPosition::new(
                    spawn_block_pos,
                    yaw,
                    pitch,
                    target_world.dimension.minecraft_name.to_string(),
                ),
                &pumpkin_protocol::bedrock::client::CSetSpawnPosition {
                    spawn_position_type:
                        pumpkin_protocol::bedrock::client::SpawnPositionType::WorldRespawn,
                    block_position: spawn_block_pos,
                    dimension_type: bedrock_dimension.into(),
                    spawn_block_pos,
                },
            )
            .await;

        player.living_entity.reset_state();
        // `data_kept` never carries `KEEP_ENTITY_DATA`, so the client built its new local
        // player from default entity data. Vanilla's fresh `ServerPlayer` re-dirties every
        // restored value (`restoreFrom`); the reused synched data here would deduplicate them,
        // so replay all non-default values (skin layers, main hand, ...) to the client.
        player.get_entity().send_tracked_data_to(&player.client);

        player.send_permission_lvl_update();

        player.hunger_manager.restart();

        // `ServerPlayer.restoreFrom` (`ServerPlayer.java:1618-1623`) keeps the inventory and XP
        // for `KEEP_INVENTORY || oldPlayer.isSpectator()`; a spectator's loot is never dropped
        // on death (`ServerPlayer.java:921`), so it must not be wiped either.
        if !keep_inventory && !was_spectator {
            player.set_experience(0, 0.0, 0);
            player.inventory.clear();
        }

        // Set entity position BEFORE loading chunks, so chunks load at the right location
        // This mirrors the initial spawn flow where update_position is called before teleport
        player.get_entity().set_pos(position);
        player.get_entity().set_rotation(yaw, pitch);
        player.get_entity().last_pos.store(position);
        // `PlayerList.respawn` -> `ServerLevel.addRespawnedPlayer` -> `ChunkMap.addEntity`:
        // the respawned player is (re)registered with the target world's tracker after the
        // client received `CRespawn`, for same-world and cross-dimension respawns alike.
        if target_world.uuid == self.uuid {
            // Clients never remove a dead entity themselves, so this also takes the corpse from
            // the viewers.
            target_world.track_respawned_player(player);
        } else {
            target_world.add_arriving_player(player);
        }

        // TODO: difficulty, exp bar, status effect

        // Load chunks and send world info FIRST (before teleport packet)
        target_world.send_world_info(player);
        target_world.send_center_chunk(player).await;

        // Send teleport packet after at least the center chunk was delivered
        player.request_teleport(position, yaw, pitch);
    }

    /// Whether enough players sleep deeply to skip the night: `SleepStatus.areEnoughDeepSleeping`
    /// (`SleepStatus.java:17-24`). Spectators do not count (`SleepStatus.java:40-47`).
    pub fn should_skip_night(&self) -> bool {
        let mut active_players = 0usize;
        let mut deep_sleepers = 0usize;
        for player in self.players.load().iter() {
            if !player.is_spectator() {
                active_players += 1;
                deep_sleepers += usize::from(player.is_sleeping_long_enough());
            }
        }

        // The rule has no upper limit. More than 100 % asks for more sleepers than there are.
        let sleep_percentage = self
            .level_info
            .load()
            .game_rules
            .players_sleeping_percentage;
        let sleepers_needed =
            (active_players as f32 * sleep_percentage as f32 / 100.0).ceil() as usize;

        deep_sleepers >= sleepers_needed.max(1)
    }

    // NOTE: This function doesn't actually await on anything, it just spawns two tokio tasks
    /// IMPORTANT: Chunks have to be non-empty
    fn spawn_world_entity_chunks(self: &Arc<Self>, player: Arc<Player>, chunks: Vec<Vector2<i32>>) {
        #[cfg(debug_assertions)]
        let inst = std::time::Instant::now();

        // Note: `chunks` originates from `Cylindrical::changed_chunks`, which is
        // already ordered from closest to farthest from center by the precompiled
        // cylindrical chunk view LUT. No re-sorting needed.

        let mut entity_receiver = self.level.receive_entity_chunks(chunks);
        let level = self.level.clone();
        let world = self.clone();

        player.clone().spawn_task(async move {
            loop {
                let recv_result = tokio::select! {
                    () = player.client.await_close_interrupt() => {
                        debug!("Canceling player packet processing");
                        None
                    },
                    recv_result = entity_receiver.recv() => {
                        recv_result
                    }
                };

                let Some(position) = recv_result else {
                    break;
                };

                if !level.is_chunk_watched(&position) {
                    // No longer watched: don't make its entities live. Leave the
                    // serialized data untouched so the normal unload path persists
                    // it as-is (nothing went live, so there is nothing to save).
                    trace!(
                        "Received entity chunk {:?}, but it is no longer watched; leaving it for the unload path",
                        &position
                    );
                    continue;
                }

                // The tracker pairs this player with the entities once the chunk is sent, also with
                // those another watcher made live already, and restores the logout vehicle then.
                world.wake_entity_chunk(position);
            }

            #[cfg(debug_assertions)]
            debug!("Chunks queued after {}ms", inst.elapsed().as_millis());
        });
    }

    /// Adds the stored entities of a loaded chunk to the world, the first time someone who watches
    /// the chunk receives it. From then on the world's entity list is the truth about them.
    /// Returns `None` if they are in the world already, or if nobody watches the chunk any more.
    fn wake_entity_chunk(
        self: &Arc<Self>,
        position: Vector2<i32>,
    ) -> Option<Vec<Arc<dyn EntityBase>>> {
        let (attempt, entity_nbts) = self.level.entity_storage().begin_waking(&position)?;

        let mut entities_to_add: Vec<Arc<dyn EntityBase>> = Vec::with_capacity(entity_nbts.len());
        let mut unknown = Vec::new();
        for entity_nbt in entity_nbts {
            let Some(id) = entity_nbt.get_string("id") else {
                debug!("Entity has no ID");
                unknown.push(entity_nbt);
                continue;
            };
            let Some(entity_type) =
                EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id))
            else {
                warn!("Entity has no valid Entity Type {id}");
                unknown.push(entity_nbt);
                continue;
            };

            // Keep the persisted UUID so the entity keeps its identity
            // across reloads (matching vanilla); only fall back to a
            // fresh one if it is missing/corrupt.
            let uuid = entity_nbt.get_uuid("UUID").unwrap_or_else(Uuid::new_v4);
            // Pos is zero since it will be read from nbt.
            let entity = from_type(entity_type, Vector3::new(0.0, 0.0, 0.0), self, uuid);
            // Mirrors the write side: the base data is restored first so
            // types with an empty `NBTStorage` impl still get their
            // position, health and effects back.
            crate::entity::load_entity_nbt(entity.as_ref(), &entity_nbt);
            entity.init_data_tracker();

            // Clear velocity so the client does not replay the drop
            // animation; residual velocity from the original drop is
            // stale data.
            entity.get_entity().velocity.store(Vector3::default());
            entities_to_add.push(entity);
        }

        // Held until the entities are in the world: a snapshot in between would not find them
        // and store the chunk without them.
        let mut storage = self.level.entity_storage();
        if !storage.finish_waking(&position, attempt, unknown) {
            return None;
        }

        // Vanilla `EntityCallbacks.onTrackingStart` -> `ChunkMap.addEntity`:
        // loaded entities join the tracker like any other, which pairs them
        // with every player in range (spawn + `sendPairingData`) and lets
        // removal, entity events and effects reach those players later.
        let added = self.add_loaded_entities(entities_to_add);
        drop(storage);

        // Mounting calls plugins, which may save the world, so it waits for the storage.
        for entity in &added {
            self.entity_tracker.restore_riders(entity, self);
        }
        Some(added)
    }

    /// Gets a `Player` by an entity id
    pub fn get_player_by_id(&self, id: i32) -> Option<Arc<Player>> {
        for player in self.players.load().iter() {
            if player.entity_id() == id {
                return Some(player.clone());
            }
        }
        None
    }

    /// Gets an entity by an entity id
    pub fn get_entity_by_id(&self, id: i32) -> Option<Arc<dyn EntityBase>> {
        for entity in self.entities.load().iter() {
            if entity.get_entity().entity_id == id {
                return Some(entity.clone());
            }
        }
        for player in self.players.load().iter() {
            if player.get_entity().entity_id == id {
                return Some(player.clone() as Arc<dyn EntityBase>);
            }
        }
        None
    }

    /// Gets an entity or an Ender Dragon part by entity id, matching vanilla's
    /// `ServerLevel.getEntityOrPart`. Dragon parts are registered in the world
    /// on the dragon's first AI tick, so inspect the dragon's subentities too
    /// for packets that arrive before that tick.
    pub fn get_entity_or_part(&self, id: i32) -> Option<Arc<dyn EntityBase>> {
        if let Some(entity) = self.get_entity_by_id(id) {
            return Some(entity);
        }

        for entity in self.entities.load().iter() {
            let Some(dragon) = entity
                .cast_any()
                .downcast_ref::<crate::entity::boss::ender_dragon::EnderDragonEntity>(
            ) else {
                continue;
            };

            if let Some(part) = dragon.parts.iter().find(|part| part.entity.entity_id == id) {
                return Some(part.clone() as Arc<dyn EntityBase>);
            }
        }

        None
    }

    /// Gets a `Player` by a username
    pub fn get_player_by_name(&self, name: &str) -> Option<Arc<Player>> {
        for player in self.players.load().iter() {
            if player.gameprofile.name.eq_ignore_ascii_case(name) {
                return Some(player.clone());
            }
        }
        None
    }

    // Gets all entities at a Box
    pub fn get_all_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        let entities_guard = self.entities.load();
        let players_guard = self.players.load();

        entities_guard
            .iter()
            .map(|e| e.clone() as Arc<dyn EntityBase>)
            .chain(
                players_guard
                    .iter()
                    .map(|p| p.clone() as Arc<dyn EntityBase>),
            )
            .filter(|entity| entity.get_entity().bounding_box.load().intersects(aabb))
            .collect()
    }

    // Gets all non Player entities at a Box
    pub fn get_entities_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        self.entities
            .load()
            .iter()
            .filter(|entity| entity.get_entity().bounding_box.load().intersects(aabb))
            .cloned()
            .collect()
    }

    // Gets all Player entities at a Box
    pub fn get_players_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<Player>> {
        let players_guard = self.players.load();
        players_guard
            .iter()
            .filter(|player| player.get_entity().bounding_box.load().intersects(aabb))
            .cloned()
            .collect()
    }

    /// Retrieves a player by their unique UUID.
    ///
    /// This function searches the world's active player list for a player with the specified UUID.
    /// If found, it returns an `Arc<Player>` reference to the player. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the player to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Player>>` containing the player if found, or `None` if not.
    pub fn get_player_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<Player>> {
        self.players
            .load()
            .iter()
            .find(|p| p.gameprofile.id == id)
            .cloned()
    }

    /// Retrieves an entity by their unique UUID.
    ///
    /// This function searches the world's entities for one with the specified UUID.
    /// If found, it returns an `Arc<dyn EntityBase>` reference to that entity. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the entity to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<dyn EntityBase>>` containing the player if found, or `None` if not.
    pub fn get_entity_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<dyn EntityBase>> {
        self.entities
            .load()
            .iter()
            .find(|p| p.get_entity().entity_uuid == id)
            .cloned()
    }

    /// Gets a list of players whose location equals the given position in the world.
    ///
    /// It iterates through the players in the world and checks their location. If the player's location matches the
    /// given position, it will add this to a `Vec` which it later returns. If no
    /// player was found in that position, it will just return an empty `Vec`.
    ///
    /// # Arguments
    ///
    /// * `position`: The position the function will check.
    pub fn get_players_by_pos(&self, position: BlockPos) -> Vec<Arc<Player>> {
        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_block_pos = player.get_entity().block_pos.load().0;
                (position.0.x == player_block_pos.x
                    && position.0.y == player_block_pos.y
                    && position.0.z == player_block_pos.z)
                    .then(|| Arc::clone(player))
            })
            .collect::<_>()
    }

    /// Gets the nearby players around a given world position.
    /// It "creates" a sphere and checks if whether players are inside
    /// and returns a `HashMap` where the UUID is the key and the `Player`
    /// object is the value.
    ///
    /// # Arguments
    /// * `pos`: The center of the sphere.
    /// * `radius`: The radius of the sphere. The higher the radius, the more area will be checked (in every direction).
    pub fn get_nearby_players(&self, pos: Vector3<f64>, radius: f64) -> Vec<Arc<Player>> {
        let radius_squared = radius.powi(2);

        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_pos = player.get_entity().pos.load();
                (player_pos.squared_distance_to_vec(&pos) <= radius_squared).then(|| player.clone())
            })
            .collect()
    }

    pub fn get_nearby_entities(
        &self,
        pos: Vector3<f64>,
        radius: f64,
    ) -> HashMap<uuid::Uuid, Arc<dyn EntityBase>> {
        let radius_squared = radius.powi(2);

        self.entities
            .load()
            .iter()
            .filter_map(|entity| {
                let entity_pos = entity.get_entity().pos.load();
                (entity_pos.squared_distance_to_vec(&pos) <= radius_squared)
                    .then(|| (entity.get_entity().entity_uuid, entity.clone()))
            })
            .collect()
    }

    pub fn get_closest_player(&self, pos: Vector3<f64>, radius: f64) -> Option<Arc<Player>> {
        self.get_closest_player_where(pos, radius, |_| true)
    }

    /// Gets the closest player to a position that satisfies a predicate.
    ///
    /// The predicate is evaluated for every candidate inside the search, so the returned player is
    /// the nearest one that *passes* it, not merely the nearest one overall. This mirrors vanilla,
    /// where the targeting conditions are part of the search instead of a check applied afterwards.
    ///
    /// # Arguments
    ///
    /// * `pos` - The position to search around.
    /// * `radius` - The radius to search within.
    /// * `predicate` - A predicate function, which has to be `true` for a player to be considered.
    ///
    /// # Returns
    ///
    /// The closest player that passes the predicate, or None if no player does.
    pub fn get_closest_player_where(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        predicate: impl Fn(&Player) -> bool,
    ) -> Option<Arc<Player>> {
        self.get_nearby_players(pos, radius)
            .into_iter()
            .filter(|player| predicate(player))
            .min_by(|a, b| {
                a.get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
            })
    }

    /// Gets the closest entity to a position, with optional filtering by entity type.
    ///
    /// # Arguments
    ///
    /// * `pos` - The position to search around.
    /// * `radius` - The radius to search within.
    /// * `entity_types` - Optional array of entity types to filter by. If None, all entity types are included.
    ///
    /// # Returns
    ///
    /// The closest entity that matches the filter criteria, or None if no entities are found.
    pub fn get_closest_entity(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
    ) -> Option<Arc<dyn EntityBase>> {
        self.get_closest_entity_where(pos, radius, entity_types, |_| true)
    }

    /// Gets the closest entity to a position that satisfies a predicate, with optional filtering
    /// by entity type.
    ///
    /// The predicate is evaluated for every candidate inside the search, so the returned entity is
    /// the nearest one that *passes* it, not merely the nearest one overall. This mirrors vanilla,
    /// where the targeting conditions are part of the search instead of a check applied afterwards.
    ///
    /// # Arguments
    ///
    /// * `pos` - The position to search around.
    /// * `radius` - The radius to search within.
    /// * `entity_types` - Optional array of entity types to filter by. If None, all entity types are included.
    /// * `predicate` - A predicate function, which has to be `true` for an entity to be considered.
    ///
    /// # Returns
    ///
    /// The closest entity that matches the filter criteria and passes the predicate, or None if no
    /// entity does.
    pub fn get_closest_entity_where(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) -> Option<Arc<dyn EntityBase>> {
        self.get_nearby_entities(pos, radius)
            .into_values()
            .filter(|entity| {
                entity_types.is_none_or(|types| types.contains(&entity.get_entity().entity_type))
                    && predicate(entity.as_ref())
            })
            .min_by(|a, b| {
                a.get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
            })
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition and are
    /// present in the provided [`BoundingBox`].
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `bounding_box`: The bounding box to filter any added entities.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_in_box_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        bounding_box: BoundingBox,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        self.extend_entities_where(list, max_list_capacity, |e| {
            bounding_box.intersects(&e.get_entity().bounding_box.load()) && predicate(e)
        });
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition.
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        if list.len() >= max_list_capacity {
            return;
        }
        // Loop the players.
        for player in self.players.load().iter() {
            if !predicate(player.as_ref()) {
                continue;
            }
            // We add the player to the list.
            list.push(player.clone());
            // Check if the list is too big.
            if list.len() > max_list_capacity {
                return;
            }
        }
        // Same with entities.
        for entity in self.entities.load().iter() {
            if !predicate(entity.as_ref()) {
                continue;
            }
            list.push(entity.clone());
            if list.len() > max_list_capacity {
                return;
            }
            // TODO: Implement ender dragon handling
        }
    }

    /// Adds a player to the world and broadcasts a join message if enabled.
    ///
    /// This function takes a player's UUID and an `Arc<Player>` reference.
    /// It inserts the player into the world's `current_players` map using the UUID as the key.
    /// Additionally, it broadcasts a join message to all connected players in the world.
    ///
    /// # Arguments
    ///
    /// * `player`: An `Arc<Player>` reference to the player object.
    pub fn add_player(&self, player: &Arc<Player>) -> Result<(), String> {
        self.players.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            new_list.push(player.clone());
            new_list
        });
        // Entity tracking starts later, in `track_joined_player`, once the client has its
        // level and the player-info entries (vanilla `PlayerList.placeNewPlayer` only calls
        // `ServerLevel.addNewPlayer` after the login and player-info packets).
        Ok(())
    }

    /// Tab-list add entry for `player` from its stored state, as Java and Bedrock packets.
    fn with_player_list_entry<R>(
        player: &Player,
        f: impl FnOnce(&CPlayerInfoUpdate<'_>, &CPlayerList) -> R,
    ) -> R {
        let profile = &player.gameprofile;
        let properties = profile.properties.load();
        let actions = [
            PlayerAction::AddPlayer {
                name: &profile.name,
                properties: &properties,
            },
            PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
            PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
            PlayerAction::UpdateLatency(VarInt(player.tab_list_latency.load(Ordering::Relaxed))),
            PlayerAction::UpdateListOrder(VarInt(player.tab_list_order.load(Ordering::Relaxed))),
            PlayerAction::UpdateHat(true),
        ];
        let entry = [pumpkin_protocol::java::client::play::Player {
            uuid: profile.id,
            actions: &actions,
        }];
        f(
            &CPlayerInfoUpdate::new(Self::TAB_LIST_ADD_FLAGS, &entry),
            &player.bedrock_player_list(),
        )
    }

    /// Publishes a player from another world: the tab list first, because Java drops spawns
    /// without it, then the tracker.
    pub fn add_arriving_player(&self, player: &Arc<Player>) {
        let id = player.gameprofile.id;
        Self::with_player_list_entry(player, |java, bedrock| {
            self.broadcast_packet_except_editioned(&[id], java, bedrock);
        });
        for existing in self
            .players
            .load()
            .iter()
            .filter(|p| p.gameprofile.id != id)
        {
            Self::with_player_list_entry(existing, |java, bedrock| {
                player.client.try_enqueue_packet_editioned(java, bedrock);
            });
        }

        self.track_respawned_player(player);
    }

    /// Sends the centre chunk ahead of the teleport and records it as held.
    pub async fn send_center_chunk(&self, player: &Player) {
        let ClientPlatform::Java(java_client) = player.client.as_ref() else {
            return;
        };
        let center_chunk = player.get_entity().chunk_pos.load();
        let chunk = self
            .level
            .get_or_fetch_chunk(center_chunk, std::clone::Clone::clone)
            .await;
        java_client.send_chunks(&[chunk]).await;
        player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_sent_out_of_band(center_chunk);
    }

    /// Registers a joining player with this world's entity tracker, pairing it both ways with
    /// every player and entity in range.
    ///
    /// Vanilla `PlayerList.placeNewPlayer` sends `ClientboundLoginPacket`, the
    /// player-info updates and the level info before `ServerLevel.addNewPlayer` ->
    /// `ChunkMap.addEntity` pairs the player, so this must run after those packets.
    pub fn track_joined_player(&self, player: &Arc<Player>) {
        // An update that was running when this player last disconnected can have put it back
        // among the viewers of an entity, which would then never be spawned for it again.
        self.entity_tracker.remove_entity(player.as_ref(), self);
        player.entity_tracking_ready.store(true, Ordering::Release);
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);
    }

    /// Re-registers a player that is already in [`World::players`] with this world's entity
    /// tracker after a respawn or dimension change.
    ///
    /// Vanilla removes the old player entity from its level (`ChunkMap.removeEntity`, which
    /// also unpairs the player from everything it saw) and adds the new one through
    /// `ChunkMap.addEntity`. Mirroring that removes from the client what it no longer sees, since
    /// it only drops its entities by itself when `CRespawn` changes the dimension, and pairs the
    /// player both ways with everything in range, so tracker-routed packets (entity events,
    /// effects, removals) reach it again.
    pub fn track_respawned_player(&self, player: &Arc<Player>) {
        player.entity_tracking_ready.store(true, Ordering::Release);
        let entity = player.clone() as Arc<dyn EntityBase>;
        self.entity_tracker.remove_entity(entity.as_ref(), self);
        self.entity_tracker.add_entity(&entity, self);
        // `remove_player` takes the player off the list before it untracks it. If it ran while
        // the player respawned, it may have come too early to find this entry.
        let still_here = self
            .players
            .load()
            .iter()
            .any(|other| Arc::ptr_eq(other, player));
        if !still_here {
            // The same account may be back by now, and what that player sees is kept by UUID.
            self.entity_tracker
                .remove_entry(player.get_entity().entity_id, self);
        }
    }

    /// Removes a player from the world and broadcasts a disconnect message if enabled.
    ///
    /// This function removes a player from the world based on their `Player` reference.
    /// It performs the following actions:
    ///
    /// 1. Removes the player from the `current_players` map using their UUID.
    /// 2. Broadcasts a `CRemovePlayerInfo` packet to all connected players to inform them about the player leaving.
    /// 3. Removes the player's entity from the world using its entity ID.
    /// 4. Optionally sends a disconnect message to all other players notifying them about the player leaving.
    ///
    /// # Arguments
    ///
    /// * `player`: A reference to the `Player` object to be removed.
    /// * `fire_event`: A boolean flag indicating whether to fire a `PlayerLeaveEvent` event.
    ///
    /// # Notes
    ///
    /// - This function assumes `broadcast_packet_expect` and `remove_entity` are defined elsewhere.
    /// - The disconnect message sending is currently optional. Consider making it a configurable option.
    pub async fn remove_player(
        &self,
        player: &Arc<Player>,
        fire_event: bool,
    ) -> Option<Arc<Player>> {
        let mut removed_player: Option<Arc<Player>> = None;

        self.players.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            // Find the player before we filter them out
            let pos = new_list
                .iter()
                .position(|p| p.gameprofile.id == player.gameprofile.id);
            if let Some(pos) = pos {
                removed_player = Some(new_list.remove(pos));
            }
            new_list
        });
        if let Some(ref player) = removed_player {
            self.entity_tracker
                .remove_entity(player.as_ref() as &dyn EntityBase, self);
            let uuid = player.gameprofile.id;
            let entity_id = player.entity_id();

            let bedrock_remove_player = CPlayerList {
                action: CPlayerList::ACTION_REMOVE,
                entries: vec![PlayerListEntry {
                    uuid,
                    entity_unique_id: VarLong(entity_id as i64),
                    username: player.gameprofile.name.clone(),
                    xuid: String::new(),
                    platform_chat_id: String::new(),
                    build_platform: BuildPlatform::Unknown,
                    skin: Skin::steve(),
                    is_teacher: false,
                    is_host: false,
                    is_sub_client: false,
                    player_color: [0, 0, 0, 0],
                }],
            };

            self.broadcast_editioned(&CRemovePlayerInfo::new(&[uuid]), &bedrock_remove_player);

            self.broadcast_editioned(
                &CRemoveEntities::new(&[entity_id.into()]),
                &CRemoveActor::new(VarLong(entity_id as i64)),
            );

            if fire_event {
                let msg_comp = TextComponent::translate_cross(
                    translation::java::MULTIPLAYER_PLAYER_LEFT,
                    translation::bedrock::MULTIPLAYER_PLAYER_LEFT,
                    [TextComponent::text(player.gameprofile.name.clone())],
                )
                .color_named(NamedColor::Yellow);
                let mut event = PlayerLeaveEvent::new(player.clone(), msg_comp);

                if let Some(server) = self.server.upgrade() {
                    server.plugin_manager.fire(&server, &mut event).await;

                    if !event.cancelled {
                        for player in self.players.load().iter() {
                            player.send_system_message(&event.leave_message);
                        }
                        info!("{}", event.leave_message.to_pretty_console());
                    }
                }
            }
        }
        removed_player
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn spawn_entity_non_save(&self, entity: Arc<dyn EntityBase>) {
        let _base_entity = entity.get_entity();
        self.entity_tracker.add_entity(&entity, self);
        // `Mob.finalizeSpawn` invokes the concrete `playSpawnSound` before the entity is added
        // (`CopperGolem.java:370-380`); natural spawning uses this non-saving insertion path.
        if let Some(sound) = entity.get_mob().and_then(Mob::get_spawn_sound) {
            self.play_sound(
                sound,
                SoundCategory::Neutral,
                &entity.get_entity().pos.load(),
            );
        }
        self.spawn_state.load().add_entity(self, entity.as_ref());

        self.entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.push(entity.clone());
            new_entities
        });
        self.add_pending_riders(&entity);
    }

    /// Adds the riders a mob queued while being finalized (vanilla `addFreshEntityWithPassengers`).
    fn add_pending_riders(&self, vehicle: &Arc<dyn EntityBase>) {
        let Some(mob) = vehicle.get_mob() else {
            return;
        };
        for rider in mob.get_mob_entity().take_pending_riders() {
            rider.init_data_tracker();
            self.add_entity_silent(rider.clone());
            vehicle.get_entity().add_passenger(vehicle.clone(), rider);
        }
    }

    /// Returns `false` when a plugin cancels the [`EntitySpawnEvent`].
    ///
    /// [`EntitySpawnEvent`]: crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent
    pub fn spawn_entity(self: &Arc<Self>, entity: Arc<dyn EntityBase>) -> bool {
        let mut event = crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent::new(
            entity.get_entity().entity_id,
            entity.get_entity().entity_type.id.to_string(),
            entity.get_entity().pos.load(),
            self.clone(),
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return false;
        }

        entity.init_data_tracker();
        // `Mob.finalizeSpawn` invokes the concrete `playSpawnSound` before the entity is added
        // (`CopperGolem.java:370-380`); this is the ordinary accepted spawn insertion path.
        if let Some(sound) = entity.get_mob().and_then(Mob::get_spawn_sound) {
            self.play_sound(
                sound,
                SoundCategory::Neutral,
                &entity.get_entity().pos.load(),
            );
        }
        // Spawn packet, tracked data and equipment reach watchers through the entity tracker
        // pairing (`ServerEntity.sendPairingData`) inside `add_entity_silent`.
        self.add_entity_silent(entity);
        true
    }

    /// Fires [`CreatureSpawnEvent`], then spawns the entity; `false` if either event is cancelled.
    ///
    /// [`CreatureSpawnEvent`]: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent
    pub fn spawn_creature(
        self: &Arc<Self>,
        entity: Arc<dyn EntityBase>,
        reason: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason,
        player: Option<Arc<Player>>,
    ) -> bool {
        let base = entity.get_entity();
        let mut event = crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent::new(
            base.entity_id,
            base.entity_type.resource_name.to_string(),
            base.pos.load(),
            self.clone(),
            reason,
            player,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return false;
        }
        self.spawn_entity(entity)
    }

    /// Makes entities read from a loaded chunk live: vanilla
    /// `PersistentEntitySectionManager.addEntity` followed by `EntityCallbacks.onTrackingStart`
    /// (`ChunkMap.addEntity`). Entities whose UUID is already live are skipped, as vanilla
    /// refuses duplicate UUIDs. Returns the entities that were actually added.
    ///
    /// Runs while the entity storage is held, so it does not put players back on their logout
    /// vehicle. The caller does that afterwards ([`EntityTracker::restore_riders`]).
    fn add_loaded_entities(&self, entities: Vec<Arc<dyn EntityBase>>) -> Vec<Arc<dyn EntityBase>> {
        if entities.is_empty() {
            return entities;
        }
        let mut accepted = Vec::new();
        self.entities.rcu(|current_entities| {
            accepted = select_new_by_uuid(
                current_entities.iter().map(|e| e.get_entity().entity_uuid),
                entities
                    .iter()
                    .map(|e| (e.get_entity().entity_uuid, e.clone())),
            );
            let mut new_entities = (**current_entities).clone();
            new_entities.extend(accepted.iter().cloned());
            new_entities
        });
        for entity in &accepted {
            self.spawn_state.load().add_entity(self, entity.as_ref());
            self.entity_tracker.add_loaded_entity(entity, self);
        }
        accepted
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn add_entity_silent(&self, entity: Arc<dyn EntityBase>) {
        let base_entity = entity.get_entity();

        // Guard against duplicate entities with the same UUID.
        // This can happen when chunk entity data is loaded while the entity
        // already exists in the world (e.g. another player is still tracking it).
        let already_exists = self
            .entities
            .load()
            .iter()
            .any(|e| e.get_entity().entity_uuid == base_entity.entity_uuid);
        if already_exists {
            return;
        }

        // The entity stays live-only: a save or the unload of its chunk writes it
        // to the chunk's record (see `save_entity`), never the spawn.
        self.spawn_state.load().add_entity(self, entity.as_ref());
        self.entity_tracker.add_entity(&entity, self);

        self.entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.push(entity.clone());
            new_entities
        });
        self.add_pending_riders(&entity);
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase) {
        let base_entity = entity.get_entity();
        // Vanilla removal ejects passengers and detaches the vehicle before the entity leaves the
        // level (`Entity.java:3930-3933`); this also covers direct remove_entity callers.
        base_entity.un_ride();
        self.unregister_game_event_listener_for_entity(base_entity.entity_uuid);
        if base_entity
            .removal_reason
            .swap(Some(RemovalReason::Discarded))
            .is_some()
        {
            return;
        }
        base_entity.removed.store(true, Ordering::Release);

        self.spawn_state.load().remove_entity(self, entity);
        self.entity_tracker.remove_entity(entity, self);
        self.entities.rcu(|current_entities| {
            let mut new_entities = (**current_entities).clone();
            new_entities.retain(|e| e.get_entity().entity_uuid != base_entity.entity_uuid);
            new_entities
        });

        // Vanilla `EntityCallbacks.onTrackingEnd` drops an `EnderDragon`'s parts from
        // `ServerLevel.dragonParts` together with the dragon.
        // `Entity::remove` passes the base `Entity`, so the parts are found by owner UUID.
        if base_entity.entity_type.id == EntityType::ENDER_DRAGON.id {
            let parts: Vec<_> = self
                .entities
                .load()
                .iter()
                .filter(|e| {
                    e.cast_any()
                        .downcast_ref::<crate::entity::boss::ender_dragon::EnderDragonPart>()
                        .is_some_and(|part| part.dragon_uuid == base_entity.entity_uuid)
                })
                .cloned()
                .collect();
            for part in parts {
                self.remove_entity(part.as_ref());
            }
        }
    }

    /// Takes the entities and block entities of chunks nobody watches out of the world and stores
    /// them in the chunks. Chunks that are watched again by now are left alone.
    pub async fn remove_entities_in_chunks(
        &self,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) {
        let mut chunks_set: FxHashSet<_> = chunks.into_iter().map(|c| *c.borrow()).collect();
        if chunks_set.is_empty() {
            return;
        }

        let mut tried: FxHashSet<Vector2<i32>> = FxHashSet::default();
        loop {
            // An entity can stand in a chunk whose record was never read. It has to be read
            // before the entity can be added to it. If that fails the entity stays in the world.
            let unread: FxHashSet<_> = {
                let mut storage = self.level.entity_storage();
                chunks_set.retain(|pos| !self.level.is_chunk_watched(pos));
                let unread: FxHashSet<_> = self
                    .entities
                    .load()
                    .iter()
                    .map(|entity| Self::storage_chunk(entity.as_ref()))
                    .filter(|pos| {
                        chunks_set.contains(pos) && !storage.is_read(pos) && !tried.contains(pos)
                    })
                    .collect();
                if unread.is_empty() {
                    self.store_unloaded_entities(&mut storage, &chunks_set);
                }
                unread
            };
            if unread.is_empty() {
                break;
            }
            tried.extend(&unread);
            let unread: Vec<_> = unread.into_iter().collect();
            self.level.read_entity_chunks(&unread).await;
        }

        for chunk_pos in &chunks_set {
            self.save_block_entities(*chunk_pos);
            self.block_entities.remove(chunk_pos);
        }
        // Their `components` were just written into the packed tags above.
        self.block_entity_components
            .retain(|position, _| !chunks_set.contains(&position.chunk_position()));
    }

    /// Moves the entities of `chunks` from the world to the chunk records.
    fn store_unloaded_entities(
        &self,
        storage: &mut EntityStorage<'_>,
        chunks: &FxHashSet<Vector2<i32>>,
    ) {
        let mut unloaded = Vec::new();
        self.entities.rcu(|current_entities| {
            // This runs again when someone else changed the list meanwhile.
            unloaded.clear();
            let mut new_entities = (**current_entities).clone();
            new_entities.retain(|entity| {
                let pos = Self::storage_chunk(entity.as_ref());
                // One that has just moved into a chunk without a record in memory stays.
                let unload = chunks.contains(&pos) && storage.is_read(&pos);
                if unload {
                    unloaded.push((pos, entity.clone()));
                }
                !unload
            });
            new_entities
        });

        let mut stored: FxHashMap<Vector2<i32>, Vec<NbtCompound>> = FxHashMap::default();
        for (pos, entity) in unloaded {
            let base_entity = entity.get_entity();
            // Before it counts as removed: a rider whose vehicle was removed is set down beside
            // it, and one that was teleported away would be pulled back.
            base_entity.un_ride();
            // A tick that is still running may have the entity in its list. Marked as removed,
            // nobody picks it up or merges it after its NBT was taken.
            if base_entity
                .removal_reason
                .swap(Some(RemovalReason::UnloadedToChunk))
                .is_some()
            {
                // `remove_entity` was faster and does the rest.
                continue;
            }
            base_entity.removed.store(true, Ordering::Release);

            self.entity_tracker.remove_entity(entity.as_ref(), self);
            if entity.should_be_saved() {
                let nbt = crate::entity::save_entity_nbt(entity.as_ref());
                stored.entry(pos).or_default().push(nbt);
            }
            self.spawn_state.load().remove_entity(self, entity.as_ref());
        }
        for pos in chunks {
            storage.store_unloaded(pos, stored.remove(pos).unwrap_or_default());
        }
    }

    pub(crate) fn set_block_breaking(
        &self,
        from: &Entity,
        location: BlockPos,
        progress: BlockBreakingProgress,
    ) {
        let chunk_pos = location.chunk_position(); // pumpkin's BlockPos already has this method
        let (stage, bedrock_event) = match progress {
            BlockBreakingProgress::Start { stage, speed } => (
                stage,
                Some((
                    LevelEvent::BlockStartBreak,
                    bedrock_block_breaking_rate(speed),
                )),
            ),
            BlockBreakingProgress::Update { stage, speed } => (
                stage,
                speed.map(|speed| {
                    (
                        LevelEvent::BlockUpdateBreak,
                        bedrock_block_breaking_rate(speed),
                    )
                }),
            ),
            BlockBreakingProgress::Stop => (-1, Some((LevelEvent::BlockStopBreak, 0))),
        };
        let je_packet = CSetBlockDestroyStage::new(from.entity_id.into(), location, stage as i8);

        if let Some((event_id, data)) = bedrock_event {
            let be_packet = CLevelEvent {
                event_id: VarInt(event_id as i32),
                position: Vector3::new(
                    location.0.x as f32,
                    location.0.y as f32,
                    location.0.z as f32,
                ),
                data: VarInt(data),
            };

            if let Some(player) = self.get_player_by_uuid(from.entity_uuid)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && let Ok(packet_data) = client.serialize_packet(&be_packet)
            {
                client.try_enqueue_packet(packet_data);
            }

            self.broadcast_to_chunk_except_editioned(
                chunk_pos,
                &[from.entity_uuid],
                &je_packet,
                &be_packet,
            );
        } else {
            self.broadcast_to_chunk_except(chunk_pos, &[from.entity_uuid], &je_packet);
        }
    }

    /// Sets a block and returns the old block id
    ///
    /// **DO NOT LOCK `world.portal_poi` BEFORE RUNNING THIS, AS IT WILL CAUSE A DEADLOCK**
    pub fn set_block_state(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
    ) -> BlockStateId {
        self.set_block_state_internal(position, None, block_state_id, flags, None)
            .unwrap_or(Block::AIR.default_state.id)
    }

    /// Replaces a block only when its current state is `expected_state`.
    ///
    /// The comparison and replacement happen under the chunk's synchronous
    /// mutation boundary, so a caller that read the state earlier cannot delete a
    /// block that another thread placed in the meantime.
    pub fn set_block_state_if(
        self: &Arc<Self>,
        position: &BlockPos,
        expected_state: BlockStateId,
        block_state_id: BlockStateId,
        flags: BlockFlags,
    ) -> bool {
        self.set_block_state_internal(position, Some(expected_state), block_state_id, flags, None)
            .is_some()
    }

    pub fn set_block_state_if_validated(
        self: &Arc<Self>,
        position: &BlockPos,
        expected_state: BlockStateId,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        validator: Arc<dyn Fn(&Self) -> bool + Send + Sync>,
    ) -> bool {
        self.set_block_state_internal(
            position,
            Some(expected_state),
            block_state_id,
            flags,
            Some(validator),
        )
        .is_some()
    }

    #[expect(clippy::too_many_lines)]
    fn set_block_state_internal(
        self: &Arc<Self>,
        position: &BlockPos,
        expected_state: Option<BlockStateId>,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        validator: Option<BlockPlacementValidator>,
    ) -> Option<BlockStateId> {
        // `Level.setBlock` (`Level.java:221-224`): positions outside the build height are
        // rejected before the chunk is touched.
        if !self.is_in_build_limit(*position) {
            return None;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        // Serialize the chunk mutation with its broadcast queue insertion. Without
        // this guard, two threads can mutate in order A/B but enqueue B/A.
        let mut unsent_block_changes = self
            .unsent_block_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(validator) = validator
            && !validator(self)
        {
            return None;
        }
        let replaced_block_state_id = self
            .level
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                let replaced_block_state_id = expected_state.map_or_else(
                    || {
                        Some(chunk.set_block_absolute_y(
                            relative.x as usize,
                            relative.y,
                            relative.z as usize,
                            block_state_id,
                        ))
                    },
                    |expected_state| {
                        chunk.set_block_absolute_y_if(
                            relative.x as usize,
                            relative.y,
                            relative.z as usize,
                            block_state_id,
                            |current| current == expected_state,
                        )
                    },
                )?;
                // Mark chunk dirty if it isn't already
                if replaced_block_state_id != block_state_id && !chunk.is_dirty() {
                    chunk.mark_dirty(true);
                }
                Some(replaced_block_state_id)
            })
            .flatten()
            .or_else(|| {
                expected_state
                    .is_none()
                    .then_some(Block::AIR.default_state.id)
            })?;

        if replaced_block_state_id == block_state_id {
            return Some(block_state_id);
        }

        let mutation_version = {
            let mutation_version = self
                .block_mutation_versions
                .entry(*position)
                .and_modify(|version| *version = version.saturating_add(1))
                .or_insert(1);
            *mutation_version
        };
        if should_notify_block_listeners(flags) {
            // Vanilla ChunkHolder.blockChanged records updates only for its ticking chunk
            // (`ChunkHolder.java:123-139`); the loaded-chunk map is Pumpkin's equivalent.
            unsent_block_changes.insert(*position, block_state_id);
        }
        drop(unsent_block_changes);

        let is_current_mutation = || {
            self.block_mutation_versions
                .get(position)
                .is_some_and(|version| *version == mutation_version)
                && self.get_block_state_id(position) == block_state_id
        };
        let clear_mutation_version = || {
            self.block_mutation_versions
                .remove_if(position, |_, version| *version == mutation_version);
        };
        if !is_current_mutation() {
            clear_mutation_version();
            return None;
        }

        let old_block = Block::from_state_id(replaced_block_state_id);
        let new_block = Block::from_state_id(block_state_id);

        self.villager_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update_block(*position, new_block);

        let block_moved = flags.contains(BlockFlags::MOVED);
        let is_new_block = old_block != new_block;
        // CopperChestBlock::shouldChangedStateKeepBlockEntity retains the
        // chest entity across copper oxidation and waxing transitions.
        let keeps_copper_chest_entity = old_block
            .has_tag(&pumpkin_data::tag::Block::MINECRAFT_COPPER_CHESTS)
            && new_block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_COPPER_CHESTS);
        // `CopperGolemStatueBlock.shouldChangedStateKeepBlockEntity` retains the statue entity
        // across oxidation and waxing transitions (`CopperGolemStatueBlock.java:135-138`).
        let keeps_copper_golem_statue_entity =
            crate::block::blocks::copper_golem_statue::should_keep_block_entity(
                old_block, new_block,
            );

        // PoiManager reacting to onBlockStateChange: keep the village POI
        // registry (village_poi.rs) in sync with bed/job-site/bell blocks.
        if is_new_block {
            let old_poi_type = village_poi::classify_block(old_block, replaced_block_state_id);
            let new_poi_type = village_poi::classify_block(new_block, block_state_id);
            if old_poi_type.is_some() || new_poi_type.is_some() {
                let mut poi_storage = self
                    .portal_poi
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !is_current_mutation() {
                    clear_mutation_version();
                    return None;
                }
                if old_poi_type.is_some() {
                    poi_storage.remove(position);
                }
                if let Some(poi_type) = new_poi_type {
                    poi_storage.add(*position, poi_type);
                }
            }
        }

        // WorldChunk.java line 305-314
        if is_new_block
            && old_block.default_state.block_entity_type != u16::MAX
            && !keeps_copper_chest_entity
            && !keeps_copper_golem_statue_entity
        {
            if let Some(entity) = self.get_block_entity(position) {
                if !is_current_mutation() {
                    clear_mutation_version();
                    return None;
                }
                // `sideEffects = (flags & 256) == 0` gates only `preRemoveSideEffects`
                // (`LevelChunk.java:305-316`); the removal below always runs.
                if !flags.contains(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK) {
                    entity.clone().pre_remove_side_effects(self, position);
                    if !is_current_mutation() {
                        clear_mutation_version();
                        return None;
                    }
                }
                entity.on_block_replaced(self, position);
            }
            if !is_current_mutation() {
                clear_mutation_version();
                return None;
            }
            // `LevelChunk.removeBlockEntity` runs even when no live entity was found, so a
            // stale packed tag of the old block cannot outlive it.
            self.remove_block_entity(position);
        }

        // WorldChunk.java line 317
        if block_change_needs_removal_hook(old_block, new_block)
            && (flags.contains(BlockFlags::NOTIFY_NEIGHBORS) || block_moved)
        {
            if !is_current_mutation() {
                clear_mutation_version();
                return None;
            }
            self.block_registry.on_state_replaced(
                self,
                old_block,
                position,
                replaced_block_state_id,
                block_moved,
            );
            if !is_current_mutation() {
                clear_mutation_version();
                return None;
            }
        }

        // WorldChunk.java line 318
        if !flags.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK) && new_block != old_block {
            if !is_current_mutation() {
                clear_mutation_version();
                return None;
            }
            self.block_registry.on_placed(
                self,
                new_block,
                block_state_id,
                position,
                replaced_block_state_id,
                block_moved,
            );
            if !is_current_mutation() {
                clear_mutation_version();
                return None;
            }
            let new_fluid = self.get_fluid(position);
            self.block_registry.on_placed_fluid(
                self,
                new_fluid,
                block_state_id,
                position,
                replaced_block_state_id,
                block_moved,
            );
            if !is_current_mutation() {
                clear_mutation_version();
                return None;
            }
        }

        // Ig they do this cause it could be modified in chunkPos.setBlockState?
        if is_current_mutation() {
            if flags.contains(BlockFlags::NOTIFY_LISTENERS) {
                // Mob AI update
            }

            if flags.contains(BlockFlags::NOTIFY_NEIGHBORS) {
                // `Level.setBlock` (`Level.java:250-255`) names the replaced block as the source
                // of the neighbour update, and only notifies comparators when the new state
                // advertises analog output.
                self.update_neighbors_at(position, old_block, None);
                if !is_current_mutation() {
                    clear_mutation_version();
                    return None;
                }
                if block_state_id.has_analog_output_signal() {
                    self.update_comparators(position, new_block);
                    if !is_current_mutation() {
                        clear_mutation_version();
                        return None;
                    }
                }
            }

            // `Level.setBlock` (`Level.java:256-261`): `(flags & UPDATE_KNOWN_SHAPE) == 0`
            // gates the shape updates, which run with `flags & ~(UPDATE_NEIGHBORS |
            // UPDATE_SUPPRESS_DROPS)`. Pumpkin's `SKIP_DROPS` carries the
            // `UPDATE_SUPPRESS_DROPS` meaning, so only `NOTIFY_NEIGHBORS` and
            // `SKIP_DROPS` are stripped; `SKIP_REDSTONE_WIRE_STATE_REPLACEMENT`
            // (vanilla `UPDATE_SKIP_SHAPE_UPDATE_ON_WIRE`) is kept for
            // `replace_with_state_for_neighbor_update`. The fork's `FORCE_STATE` writes skip
            // them too; `MOVED` does not (`UPDATE_MOVE_BY_PISTON` never gates them).
            if !flags.intersects(BlockFlags::UPDATE_KNOWN_SHAPE | BlockFlags::FORCE_STATE) {
                let mut new_flags = flags;
                new_flags.remove(BlockFlags::NOTIFY_NEIGHBORS);
                new_flags.remove(BlockFlags::SKIP_DROPS);
                self.block_registry.prepare(
                    self,
                    position,
                    old_block,
                    replaced_block_state_id,
                    new_flags,
                );
                if !is_current_mutation() {
                    clear_mutation_version();
                    return None;
                }
                self.block_registry
                    .update_neighbors(self, position, new_flags);
                if !is_current_mutation() {
                    clear_mutation_version();
                    return None;
                }
                self.block_registry
                    .prepare(self, position, new_block, block_state_id, new_flags);
                if !is_current_mutation() {
                    clear_mutation_version();
                    return None;
                }
            }
        }

        if is_current_mutation() {
            self.level.light_engine.update_lighting_at_with_states(
                &self.level,
                *position,
                replaced_block_state_id.to_state(),
                block_state_id.to_state(),
            );
        }
        clear_mutation_version();

        Some(replaced_block_state_id)
    }

    /// Count of POIs of `poi_type` within a `radius`-block sphere of
    /// `center` matching `occupancy` - vanilla `PoiManager.getCountInRange`.
    /// See `pumpkin::world::village_poi` module docs for why `HasSpace` and
    /// `IsOccupied` are different filters that must not be conflated.
    pub fn poi_count_in_range(
        &self,
        poi_type: &str,
        center: BlockPos,
        radius: i32,
        occupancy: village_poi::Occupancy,
    ) -> usize {
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        storage
            .get_in_square_with_tickets(center, radius, Some(poi_type))
            .into_iter()
            .filter(|(candidate, free, max)| {
                village_poi::in_sphere(center, *candidate, radius) && occupancy.matches(*free, *max)
            })
            .count()
    }

    /// Chebyshev distance, in chunk sections, from `pos` to the nearest
    /// *occupied* village-tag POI (`home`/`meeting`/job-site) - vanilla
    /// `PoiManager.sectionsToVillage`/`isVillageCenter`, which filters on
    /// `Occupancy.IS_OCCUPIED` (only claimed POIs count as a village
    /// center). Capped at `village_poi::MAX_VILLAGE_DISTANCE`, matching
    /// vanilla's `DistanceTracker` "no source in range" sentinel.
    pub fn sections_to_village(&self, pos: BlockPos) -> i32 {
        let block_radius = (village_poi::MAX_VILLAGE_DISTANCE + 1) * 16;
        let mut best = village_poi::MAX_VILLAGE_DISTANCE + 1;
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for poi_type in village_poi::VILLAGE_TAG_POI_TYPES {
            for (candidate, free, max) in
                storage.get_in_square_with_tickets(pos, block_radius, Some(poi_type))
            {
                if !village_poi::Occupancy::IsOccupied.matches(free, max) {
                    continue;
                }
                let distance = village_poi::section_chebyshev_distance(pos, candidate);
                if distance < best {
                    best = distance;
                }
            }
        }
        best.min(village_poi::MAX_VILLAGE_DISTANCE + 1)
    }

    /// Vanilla `ServerLevel.isCloseToVillage`. `section_distance` above
    /// `village_poi::MAX_VILLAGE_DISTANCE` always reports `false`, matching
    /// vanilla's early return.
    pub fn is_close_to_village(&self, pos: BlockPos, section_distance: i32) -> bool {
        if section_distance > village_poi::MAX_VILLAGE_DISTANCE {
            return false;
        }
        self.sections_to_village(pos) <= section_distance
    }

    /// Positions of *occupied* village-tag POIs (`home`/`meeting`/job-site) within a
    /// `radius`-block sphere of `center` - vanilla `Raids.createOrExtendRaid`'s
    /// `getInRange(e -> e.is(PoiTypeTags.VILLAGE), raidPosition, 64, IS_OCCUPIED)`.
    pub fn village_poi_positions_in_range(&self, center: BlockPos, radius: i32) -> Vec<BlockPos> {
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut positions = Vec::new();
        for poi_type in village_poi::VILLAGE_TAG_POI_TYPES {
            positions.extend(
                storage
                    .get_in_square_with_tickets(center, radius, Some(poi_type))
                    .into_iter()
                    .filter(|(candidate, free, max)| {
                        village_poi::in_sphere(center, *candidate, radius)
                            && village_poi::Occupancy::IsOccupied.matches(*free, *max)
                    })
                    .map(|(candidate, _, _)| candidate),
            );
        }
        positions
    }

    /// Vanilla `PoiManager.take`/`AcquirePoi`: finds the closest POI of `poi_type` with a
    /// free ticket (`Occupancy.HAS_SPACE`, not `IS_OCCUPIED` - see `village_poi` module docs)
    /// and atomically claims it. `None` if no unclaimed POI exists in range.
    pub fn acquire_poi(&self, poi_type: &str, center: BlockPos, radius: i32) -> Option<BlockPos> {
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut candidates: Vec<BlockPos> = storage
            .get_in_square(center, radius, Some(poi_type))
            .into_iter()
            .filter(|candidate| village_poi::in_sphere(center, *candidate, radius))
            .collect();
        candidates.sort_by_key(|candidate| village_poi::distance_sq(center, *candidate));
        candidates
            .into_iter()
            .find(|candidate| storage.acquire_ticket(candidate))
    }

    /// Vanilla `PoiManager.release`. Returns `false` if there was no ticket to release.
    pub fn release_poi(&self, pos: BlockPos) -> bool {
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        storage.release_ticket(&pos)
    }

    /// Like [`Self::acquire_poi`], but additionally requires the block at the candidate
    /// position to satisfy `predicate` - needed where `poi_type` is a coarser bucket than
    /// vanilla's per-profession POI types (see `village_poi::POI_TYPE_JOB_SITE`'s doc
    /// comment) and a caller must only claim a POI whose block matches a specific
    /// profession, e.g. a librarian must not claim a composter even though both are
    /// `minecraft:job_site`.
    pub fn acquire_poi_where(
        &self,
        poi_type: &str,
        center: BlockPos,
        radius: i32,
        predicate: impl Fn(&Block) -> bool,
    ) -> Option<BlockPos> {
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut candidates: Vec<BlockPos> = storage
            .get_in_square(center, radius, Some(poi_type))
            .into_iter()
            .filter(|candidate| village_poi::in_sphere(center, *candidate, radius))
            .collect();
        candidates.sort_by_key(|candidate| village_poi::distance_sq(center, *candidate));
        for candidate in candidates {
            let (block, _state) = self.get_block_and_state(&candidate);
            if predicate(block) && storage.acquire_ticket(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    /// The greater of the block light and the sky light reduced by
    /// `ambient_darkness`, matching vanilla's `getRawBrightness`.
    ///
    /// Pass `0` for checks that must ignore the time of day, such as crop
    /// growth.
    pub fn get_raw_brightness(&self, pos: &BlockPos, ambient_darkness: u8) -> u8 {
        let sky_light = self
            .get_sky_light_level(pos)
            .saturating_sub(ambient_darkness);
        let block_light = self.get_block_light_level(pos).unwrap_or(0);
        sky_light.max(block_light)
    }

    // Return new state
    pub fn break_block(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
    ) -> Option<BlockStateId> {
        self.break_block_with_hook(position, cause, flags, |_| {})
    }

    /// [`Self::break_block`] with a hook for side effects that need the block to still be there.
    /// It runs only once no plugin has cancelled the break, and is told whether loot will drop.
    #[allow(clippy::too_many_lines)]
    pub fn break_block_with_hook(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
        before_removal: impl FnOnce(bool),
    ) -> Option<BlockStateId> {
        let (broken_block, broken_block_state) = self.get_block_and_state_id(position);
        if is_air(broken_block_state) {
            return None;
        }
        let mut event = BlockBreakEvent::new(
            cause.cloned(),
            broken_block,
            *position,
            0,
            !flags.contains(BlockFlags::SKIP_DROPS),
        );

        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking::<BlockBreakEvent>(&server, &mut event);
        }

        if !event.cancelled {
            let mut flags = flags;
            if event.drop {
                flags.remove(BlockFlags::SKIP_DROPS);
            } else {
                flags.insert(BlockFlags::SKIP_DROPS);
            }
            before_removal(event.drop);
            // The hook may have changed the state, which decides the drops (a cracked pot).
            let (broken_block, broken_block_state) = self.get_block_and_state_id(position);
            if is_air(broken_block_state) {
                return None;
            }
            // `DecoratedPotBlock.getDrops` (`DecoratedPotBlock.java:181-191`) and
            // `ShulkerBoxBlock.getDrops` (`ShulkerBoxBlock.java:127-139`) both receive the block
            // entity while the old state still exists; retain it across state replacement for the
            // loot-table dynamic and component-copy functions.
            let block_entity = self.get_block_entity(position);
            let new_state_id = if broken_block
                .properties(broken_block_state)
                .and_then(|properties| {
                    properties
                        .to_props()
                        .into_iter()
                        .find(|p| p.0 == "waterlogged")
                        .map(|(_, value)| value == "true")
                })
                .unwrap_or(false)
            {
                let mut water_props = FlowingFluidProperties::default(&Fluid::FLOWING_WATER);
                water_props.level = pumpkin_data::fluid::Level::L8;
                water_props.falling = Falling::False;
                water_props.to_state_id(&Fluid::FLOWING_WATER)
            } else {
                BlockStateId::AIR
            };

            // `CopyComponentsFunction` reads `BlockEntity.collectComponents` while the block is
            // still there; removing it clears the stored `components` map.
            let block_entity_components =
                block_entity.as_ref().map_or_else(Vec::new, |block_entity| {
                    crate::block::entities::collect_components(self, block_entity.as_ref())
                });
            self.set_block_state(position, new_state_id, flags);

            // Level.java destroyBlock, line 298: emitted once the block is actually gone.
            let context = cause.map_or_else(game_event::GameEventContext::none, |player| {
                game_event::GameEventContext::of_entity(player.clone() as Arc<dyn EntityBase>)
            });
            game_event::emit_game_event(
                self,
                &pumpkin_data::game_event::GameEvent::BlockDestroy,
                Vector3::new(
                    f64::from(position.0.x) + 0.5,
                    f64::from(position.0.y) + 0.5,
                    f64::from(position.0.z) + 0.5,
                ),
                &context,
            );

            // Close container screens for any players viewing this block
            self.close_container_screens_at(position);

            // `Player.getLuck` supplies the breaker luck used by block loot
            // (`Player.java:1858-1861`; `BlockBehaviour.java:560-703`).
            let luck = cause.map_or(0.0, |player| player.get_luck());

            // Vanilla emits the destroy event from the original state before replacing the block
            // (`Level.java:280-298`), except for both `BaseFireBlock`s.
            if broken_block != &Block::FIRE && broken_block != &Block::SOUL_FIRE {
                let je_particles_packet = CWorldEvent::new(
                    WorldEvent::ParticlesDestroyBlock as i32,
                    *position,
                    broken_block_state.as_u16().into(),
                    false,
                );
                let be_particles_packet = CLevelEvent {
                    event_id: VarInt(LevelEvent::ParticlesDestroyBlock as i32),
                    position: position.to_centered_f64().to_f32_lossy(),
                    data: VarInt(BlockState::to_be_network_id(broken_block_state) as i32),
                };
                let chunk_pos = position.chunk_position();
                match cause {
                    Some(player) => {
                        if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                            client.try_enqueue_client_packet(&be_particles_packet);
                        }
                        self.broadcast_to_chunk_except_editioned(
                            chunk_pos,
                            &[player.get_entity().entity_uuid],
                            &je_particles_packet,
                            &be_particles_packet,
                        );
                    }
                    None => self.broadcast_to_chunk_editioned(
                        chunk_pos,
                        &je_particles_packet,
                        &be_particles_packet,
                    ),
                }
            }
            if !flags.contains(BlockFlags::SKIP_DROPS) {
                let tool = cause.and_then(|player| {
                    let hand_stack = player
                        .inventory()
                        .get_stack_in_hand(pumpkin_util::Hand::Right);
                    (!hand_stack.is_empty()).then_some(hand_stack)
                });

                let is_raining = self.is_raining();
                let is_thundering = self.is_thundering();

                let params = LootContextParameters {
                    // `getDrops` receives the adjusted state captured before removal; the
                    // replacement state is only the world's new block (`BlockBehaviour.java:272-280`;
                    // `ServerPlayerGameMode.java:279-298`).
                    block_state: Some(crate::block::block_drop_state(broken_block_state)),
                    luck,
                    position: Some(pumpkin_util::math::vector3::Vector3::new(
                        position.0.x as f64,
                        position.0.y as f64,
                        position.0.z as f64,
                    )),
                    world_time: self.level_info.load().day_time as u64,
                    tool,
                    // Vanilla `Block.getDrops` adds `LootContextParams.THIS_ENTITY` from its
                    // breaker overload (`Block.java:369-382`); retain the player type for the
                    // existing `LootCondition::EntityProperties` lookup.
                    this_entity: cause.map(|player| player.get_entity().entity_type),
                    is_raining: Some(is_raining),
                    is_thundering: Some(is_thundering),
                    block_entity,
                    block_entity_components,
                    ..Default::default()
                };
                block::drop_loot(self, broken_block, position, true, &params);
            }
            return Some(new_state_id);
        }
        None
    }

    #[must_use]
    pub const fn environment_attributes(&self) -> EnvironmentAttributes<'_> {
        EnvironmentAttributes::new(self)
    }

    /// `Level.getSkyDarken`: the value cached by the last [`World::tick_environment`].
    #[must_use]
    pub fn get_sky_darken(&self) -> i32 {
        i32::from(self.sky_darken.load(Relaxed))
    }

    #[must_use]
    pub fn is_bright_outside(&self) -> bool {
        !self.dimension.has_fixed_time && self.get_sky_darken() < 4
    }

    #[must_use]
    pub fn is_dark_outside(&self) -> bool {
        !self.dimension.has_fixed_time && !self.is_bright_outside()
    }

    /// Checks if daylight burns undead monsters (`EnvironmentAttributes.MONSTERS_BURN`).
    #[must_use]
    pub fn monsters_burn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayMonstersBurn,
            pos,
        )
    }

    /// Checks if bees should stay inside beehives/nests (`EnvironmentAttributes.BEES_STAY_IN_HIVE`).
    #[must_use]
    pub fn bees_stay_in_hive(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayBeesStayInHive,
            pos,
        )
    }

    /// Checks if a creaking heart is active (`EnvironmentAttributes.CREAKING_ACTIVE`).
    #[must_use]
    pub fn creaking_active(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayCreakingActive,
            pos,
        )
    }

    /// Checks if an eyeblossom flower should be open (`EnvironmentAttributes.EYEBLOSSOM_OPEN`).
    #[must_use]
    pub fn eyeblossom_open(&self, pos: &BlockPos) -> Option<bool> {
        self.environment_attributes().get_value_tri_state(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayEyeblossomOpen,
            pos,
        )
    }

    #[must_use]
    pub fn get_effective_sky_brightness(&self, pos: &BlockPos) -> i32 {
        self.effective_sky_brightness_from(self.get_sky_light_level(pos))
    }

    fn effective_sky_brightness_from(&self, sky_light: u8) -> i32 {
        i32::from(sky_light) - self.get_sky_darken()
    }

    #[must_use]
    pub fn get_sun_angle(&self, pos: &BlockPos) -> f32 {
        let sun_angle_deg = self.environment_attributes().get_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::VisualSunAngle,
            pos,
        );
        sun_angle_deg * (std::f32::consts::PI / 180.0)
    }

    #[must_use]
    pub fn get_moon_phase(&self) -> MoonPhase {
        self.environment_attributes()
            .get_dimension_value_moon_phase()
    }

    #[must_use]
    pub fn can_pillager_patrol_spawn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayCanPillagerPatrolSpawn,
            pos,
        )
    }

    #[must_use]
    pub fn surface_slime_spawn_chance(&self, pos: &BlockPos) -> f32 {
        self.environment_attributes().get_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplaySurfaceSlimeSpawnChance,
            pos,
        )
    }

    #[must_use]
    pub fn villager_activity(&self, pos: &BlockPos, baby: bool) -> Activity {
        self.environment_attributes().get_value_activity(baby, pos)
    }

    pub fn get_max_local_raw_brightness(&self, pos: &BlockPos) -> u8 {
        self.get_raw_brightness(pos, self.sky_darken.load(Relaxed))
    }

    /// local brightness through the dimension curve.
    #[must_use]
    pub fn get_light_level_dependent_magic_value(&self, pos: &BlockPos) -> f32 {
        self.light_level_dependent_magic_value_with_sky(pos, self.get_sky_light_level(pos))
    }

    /// [`Self::get_light_level_dependent_magic_value`] for a sky light the caller already read.
    #[must_use]
    pub fn light_level_dependent_magic_value_with_sky(&self, pos: &BlockPos, sky_light: u8) -> f32 {
        let sky_light = sky_light.saturating_sub(self.get_sky_darken() as u8);
        let block_light = self.get_block_light_level(pos).unwrap_or(0);
        brightness::light_level_curve(sky_light.max(block_light), self.dimension.ambient_light)
    }

    pub fn get_block_light_level(&self, position: &BlockPos) -> Option<u8> {
        self.level
            .light_engine
            .get_block_light_level(&self.level, position)
    }

    pub fn get_sky_light_level(&self, position: &BlockPos) -> u8 {
        self.level
            .light_engine
            .get_sky_light_level(&self.level, position)
    }

    /// Whether `position` has an unobstructed view of the sky.
    ///
    /// Mirrors vanilla `BlockAndTintGetter#canSeeSky`, which checks the raw
    /// (not day/night darkened) sky light against the maximum light level.
    #[must_use]
    pub fn can_see_sky(&self, position: &BlockPos) -> bool {
        self.is_within_build_height(position)
            && self.get_sky_light_level(position) >= MAX_LIGHT_LEVEL
    }

    /// [`Self::can_see_sky`] for a sky light the caller already read.
    #[must_use]
    pub const fn can_see_sky_with_light(&self, position: &BlockPos, sky_light: u8) -> bool {
        self.is_within_build_height(position) && sky_light >= MAX_LIGHT_LEVEL
    }

    /// Out of range lookups report full sky light, so a position below or above the world must
    /// not claim to see the sky.
    const fn is_within_build_height(&self, position: &BlockPos) -> bool {
        position.0.y >= self.dimension.min_y
            && position.0.y < self.dimension.min_y + self.dimension.height
    }

    #[must_use]
    pub fn can_see_sky_from_below_water(&self, position: &BlockPos) -> bool {
        if position.0.y >= self.sea_level {
            return self.can_see_sky(position);
        }

        let sea_level_pos = BlockPos::new(position.0.x, self.sea_level, position.0.z);
        if !self.can_see_sky(&sea_level_pos) {
            return false;
        }

        for y in (position.0.y + 1)..self.sea_level {
            let state = self.get_block_state(&BlockPos::new(position.0.x, y, position.0.z));
            if state.is_solid_block() && !state.is_liquid() {
                return false;
            }
        }
        true
    }

    pub fn set_block_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_block_light_level(&self.level, position, light_level);
    }

    pub fn set_sky_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_sky_light_level(&self.level, position, light_level);
    }

    /// Returns the biome at `position`, or `None` if it cannot be resolved (chunk not
    /// loaded, or no biome data for that y). There is no vanilla-correct "default biome"
    /// to fall back to - vanilla does not invent one - so each caller decides.
    ///
    /// This is the exact operation `Level::get_rough_biome` performs (the old inline body
    /// masked x/z with `& 15`, which agrees with `chunk_relative_position`'s `rem_euclid(16)`,
    /// and passed absolute `y`, which is what `chunk_relative_position` also carries through),
    /// so it delegates rather than duplicating the fallback semantics a second time.
    pub fn get_biome(&self, position: &BlockPos) -> Option<&'static Biome> {
        self.level.get_rough_biome(position)
    }

    pub fn schedule_block_tick(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        self.level
            .schedule_block_tick(block, block_pos, delay, priority);
    }

    /// Same as [`Self::schedule_block_tick`], for delays that do not fit in a `u8`.
    pub fn schedule_block_tick_long(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: i64,
        priority: TickPriority,
    ) {
        self.level
            .schedule_block_tick_long(block, block_pos, delay, priority);
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &Fluid,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        self.level
            .schedule_fluid_tick(fluid, block_pos, delay, priority);
    }

    pub fn is_block_tick_scheduled(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.level.is_block_tick_scheduled(block_pos, block)
    }

    pub fn is_fluid_tick_scheduled(&self, block_pos: &BlockPos, fluid: &Fluid) -> bool {
        self.level.is_fluid_tick_scheduled(block_pos, fluid)
    }

    /// Vanilla `LevelTicks::willTickThisTick`: true only while this block's tick is part of the
    /// current game tick's collected batch and hasn't been dispatched yet. Narrower than
    /// `is_block_tick_scheduled`, which also matches ticks scheduled for a future tick.
    pub fn will_tick_this_tick(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.block_ticks_this_tick
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&(*block_pos, block.id))
    }

    fn begin_block_tick_batch(&self, ticks: &[OrderedTick<&'static Block>]) {
        let batch = ticks.iter().map(|tick| (tick.position, tick.value.id));
        *self
            .block_ticks_this_tick
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = batch.collect();
    }

    fn consume_will_tick_this_tick(&self, block_pos: &BlockPos, block: &Block) {
        self.block_ticks_this_tick
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(*block_pos, block.id));
    }

    fn end_block_tick_batch(&self) {
        self.block_ticks_this_tick
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn is_redstone_torch_toggled_too_frequently(
        &self,
        pos: BlockPos,
        now: i64,
        add: bool,
    ) -> bool {
        self.redstone_torch_toggles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_toggled_too_frequently(pos, now, add)
    }

    pub fn prune_redstone_torch_toggles(&self, now: i64) {
        self.redstone_torch_toggles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prune(now);
    }

    /// Close container screens for all players who have a container open at the given block position.
    pub fn close_container_screens_at(&self, position: &BlockPos) {
        let players = self.players.load();
        for player in players.iter() {
            if player.open_container_pos.load() == Some(*position) {
                player.close_handled_screen();
            }
        }
    }

    pub fn drop_stack(self: &Arc<Self>, pos: &BlockPos, stack: ItemStack) {
        if stack.is_empty() {
            return;
        }

        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;
        let spawn_pos = {
            let mut r = rand::rng();
            Vector3::new(
                f64::from(pos.0.x) + 0.5 + r.random_range(-0.25..0.25),
                f64::from(pos.0.y) + 0.5 + r.random_range(-0.25..0.25) - half_height,
                f64::from(pos.0.z) + 0.5 + r.random_range(-0.25..0.25),
            )
        };

        let entity = Entity::new(self.clone(), spawn_pos, &EntityType::ITEM);
        let mut item_event = crate::plugin::api::events::entity::item_spawn::ItemSpawnEvent::new(
            entity.entity_id,
            spawn_pos,
            stack.item.registry_key.to_string(),
        );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut item_event);
        }
        if item_event.cancelled {
            return;
        }

        let item_entity = Arc::new(ItemEntity::new(entity, stack));
        self.spawn_entity(item_entity);
    }

    /// Vanilla `Block.popResourceFromFace`: spawns `stack` just outside `face` of `pos` with a
    /// small outward velocity, honouring the `BLOCK_DROPS` game rule.
    pub fn pop_resource_from_face(
        self: &Arc<Self>,
        pos: &BlockPos,
        face: BlockDirection,
        stack: ItemStack,
    ) {
        if stack.is_empty() || !self.level_info.load().game_rules.block_drops {
            return;
        }
        let step = face.to_offset();
        let half_width = f64::from(EntityType::ITEM.dimension[0]) / 2.0;
        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;
        let (spawn_pos, velocity) = {
            let mut r = rand::rng();
            let x = f64::from(pos.0.x)
                + 0.5
                + if step.x == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step.x) * (0.5 + half_width)
                };
            let y = f64::from(pos.0.y)
                + 0.5
                + if step.y == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step.y) * (0.5 + half_height)
                }
                - half_height;
            let z = f64::from(pos.0.z)
                + 0.5
                + if step.z == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step.z) * (0.5 + half_width)
                };
            let delta_x = if step.x == 0 {
                r.random_range(-0.1..0.1)
            } else {
                f64::from(step.x) * 0.1
            };
            let delta_y = if step.y == 0 {
                r.random_range(0.0..0.1)
            } else {
                f64::from(step.y) * 0.1 + 0.1
            };
            let delta_z = if step.z == 0 {
                r.random_range(-0.1..0.1)
            } else {
                f64::from(step.z) * 0.1
            };
            (
                Vector3::new(x, y, z),
                Vector3::new(delta_x, delta_y, delta_z),
            )
        };

        let entity = Entity::new(self.clone(), spawn_pos, &EntityType::ITEM);
        let mut item_event = crate::plugin::api::events::entity::item_spawn::ItemSpawnEvent::new(
            entity.entity_id,
            spawn_pos,
            stack.item.registry_key.to_string(),
        );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut item_event);
        }
        if item_event.cancelled {
            return;
        }

        // `setDefaultPickUpDelay`: 10 ticks.
        let item_entity = Arc::new(ItemEntity::new_with_velocity(entity, stack, velocity, 10));
        self.spawn_entity(item_entity);
    }

    pub fn strike_lightning(self: &Arc<Self>, pos: Vector3<f64>, effect_only: bool) {
        use pumpkin_data::entity::EntityType;
        use uuid::Uuid;
        let server_ref = self.server.upgrade();
        if let Some(server_ref) = server_ref {
            let mut event =
                crate::plugin::api::events::world::lightning_strike::LightningStrikeEvent::new(
                    pos,
                    effect_only,
                );
            server_ref
                .plugin_manager
                .fire_blocking(&server_ref, &mut event);
            if event.cancelled {
                return;
            }
        }

        let lightning = crate::entity::r#type::from_type(
            &EntityType::LIGHTNING_BOLT,
            pos,
            self,
            Uuid::new_v4(),
        );

        if let Some(bolt) = lightning
            .cast_any()
            .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
        {
            bolt.set_visual_only(effect_only);
        }

        self.spawn_entity(lightning);
    }

    /* ItemScatterer.java */
    pub fn scatter_inventory(
        self: &Arc<Self>,
        position: &BlockPos,
        inventory: &Arc<dyn Inventory>,
    ) {
        for i in 0..inventory.size() {
            self.scatter_stack(
                f64::from(position.0.x),
                f64::from(position.0.y),
                f64::from(position.0.z),
                inventory.remove_stack(i),
            );
        }
    }
    pub fn scatter_stack(self: &Arc<Self>, x: f64, y: f64, z: f64, mut stack: ItemStack) {
        const TRIANGULAR_DEVIATION: f64 = 0.114_850_001_711_398_36;

        const XZ_MODE: f64 = 0.0;
        const Y_MODE: f64 = 0.2;

        let width = f64::from(EntityType::ITEM.dimension[0]);
        let half_width = width / 2.0;
        let spawn_area = 1.0 - width;

        let mut rng = Xoroshiro::from_seed(get_seed());

        // TODO: Use world random here: world.random.nextDouble()
        let x = rng.next_f64().mul_add(spawn_area, x.floor()) + half_width;
        let y = rng.next_f64().mul_add(spawn_area, y.floor());
        let z = rng.next_f64().mul_add(spawn_area, z.floor()) + half_width;

        while !stack.is_empty() {
            let item = stack.split((rng.next_bounded_i32(21) + 10) as u8);
            let velocity = Vector3::new(
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(Y_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
            );

            let entity = Entity::new(self.clone(), Vector3::new(x, y, z), &EntityType::ITEM);
            let entity = Arc::new(ItemEntity::new_with_velocity(entity, item, velocity, 10));
            self.spawn_entity(entity);
        }
    }
    /* End ItemScatterer.java */

    pub fn sync_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        let chunk_pos = position.chunk_position();
        self.broadcast_to_chunk(
            chunk_pos,
            &CWorldEvent::new(world_event as i32, position, data, false),
        );
    }

    /// `ServerLevel.globalLevelEvent` (`ServerLevel.java:1083-1104`): every player on the server
    /// hears the event, from at most 32 blocks away in the direction of its origin.
    pub fn sync_global_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        if !self.level_info.load().game_rules.global_sound_events {
            self.sync_world_event(world_event, position, data);
            return;
        }
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let origin = position.to_centered_f64();
        for player in server.get_all_players() {
            let player_pos = player.position();
            let sound_pos = if player.world().as_ref() != self {
                player_pos
            } else if player_pos.squared_distance_to_vec(&origin) < 32.0 * 32.0 {
                origin
            } else {
                player_pos + (origin - player_pos).normalize() * 32.0
            };
            player.try_send_client_packet(&CWorldEvent::new(
                world_event as i32,
                BlockPos::floored_v(sound_pos),
                data,
                true,
            ));
        }
    }

    pub fn set_block_destroy_stage(&self, entity_id: i32, location: BlockPos, stage: i8) {
        let chunk_pos = location.chunk_position();
        let packet = CSetBlockDestroyStage::new(entity_id.into(), location, stage);
        self.broadcast_to_chunk(chunk_pos, &packet);
    }
    #[must_use]
    pub fn is_valid(dest: BlockPos) -> bool {
        Self::is_valid_horizontally(dest) && Self::is_valid_vertically(dest.0.y)
    }
    #[must_use]
    pub fn is_valid_horizontally(dest: BlockPos) -> bool {
        // Note: 30_000_000 is not valid, but -30_000_000 is.
        (-30_000_000..30_000_000).contains(&dest.0.x)
            && (-30_000_000..30_000_000).contains(&dest.0.z)
    }
    #[must_use]
    pub fn is_valid_vertically(y: i32) -> bool {
        // Note: 20_000_000 is not valid, but -20_000_000 is.
        (-20_000_000..20_000_000).contains(&y)
    }
    #[must_use]
    pub fn is_in_build_limit(&self, dest: BlockPos) -> bool {
        self.is_in_height_limit(dest.0.y) && Self::is_valid_horizontally(dest)
    }
    #[must_use]
    pub fn is_in_height_limit(&self, y: i32) -> bool {
        (self.get_bottom_y()..=self.get_top_y()).contains(&y)
    }
    pub const fn get_bottom_y(&self) -> i32 {
        self.dimension.min_y
    }
    pub const fn get_top_y(&self) -> i32 {
        self.dimension.min_y + self.dimension.height - 1
    }
    /// Gets a `Block` from the block registry. Returns `Block::AIR` if the block was not found.
    pub fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }

    #[must_use]
    pub fn get_block_state_id_if_loaded(&self, position: &BlockPos) -> Option<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return None;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level.read_chunk_sync(&chunk_coordinate, |chunk| {
            chunk
                .section
                .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
        })?
    }

    #[must_use]
    pub fn get_block_state_if_loaded(&self, position: &BlockPos) -> Option<&'static BlockState> {
        self.get_block_state_id_if_loaded(position)
            .map(BlockState::from_id)
    }

    #[must_use]
    pub fn is_loaded(&self, position: &BlockPos) -> bool {
        self.get_block_state_id_if_loaded(position).is_some()
    }

    fn get_fluid_from_state_id(id: BlockStateId) -> &'static pumpkin_data::fluid::Fluid {
        if let Some(fluid) = Fluid::from_state_id(id) {
            return fluid.to_flowing();
        }
        // These blocks contain source water without a `waterlogged` property.
        if matches!(
            id.to_block_id(),
            pumpkin_data::BlockId::KELP
                | pumpkin_data::BlockId::KELP_PLANT
                | pumpkin_data::BlockId::SEAGRASS
                | pumpkin_data::BlockId::TALL_SEAGRASS
                | pumpkin_data::BlockId::BUBBLE_COLUMN
        ) || id.is_waterlogged()
        {
            &Fluid::FLOWING_WATER
        } else {
            &Fluid::EMPTY
        }
    }

    fn fluid_state_from_block_state(id: BlockStateId) -> (&'static Fluid, FluidState) {
        let fluid = Self::get_fluid_from_state_id(id);
        let source = if fluid.matches_type(&Fluid::WATER) {
            &Fluid::WATER
        } else if fluid.matches_type(&Fluid::LAVA) {
            &Fluid::LAVA
        } else {
            &Fluid::EMPTY
        };
        let mut state = source.states[source.default_state_index as usize].clone();

        if matches!(
            id.to_block_id(),
            pumpkin_data::BlockId::WATER | pumpkin_data::BlockId::LAVA
        ) {
            // LiquidBlock#getFluidState: source, amounts 7..1, then falling amount 8.
            // The fluid family's first state is not the state of the actual block.
            let level =
                pumpkin_data::block_properties::WaterLikeProperties::from_state_id(id).level;
            let amount = if level == 0 || level >= 8 {
                8
            } else {
                8 - level
            };
            state.height = f32::from(amount) / 9.0;
            state.level = i16::from(amount);
            state.is_source = level == 0;
            state.is_still = state.is_source;
            state.falling = level >= 8;
            state.block_state_id = pumpkin_data::block_properties::WaterLikeProperties {
                level: level.min(8),
            }
            .to_state_id(id.to_block());
        }

        // Keep the normalized family used by fluid callbacks, independently of source state.
        (fluid, state)
    }

    pub fn get_fluid(&self, position: &BlockPos) -> &'static pumpkin_data::fluid::Fluid {
        let id = self.get_block_state_id(position);
        Self::get_fluid_from_state_id(id)
    }

    pub fn get_block_and_fluid(
        &self,
        position: &BlockPos,
    ) -> (
        &'static pumpkin_data::Block,
        &'static pumpkin_data::fluid::Fluid,
    ) {
        let id = self.get_block_state_id(position);
        (id.to_block(), Self::get_fluid_from_state_id(id))
    }

    pub fn get_fluid_and_fluid_state(&self, position: &BlockPos) -> (&'static Fluid, FluidState) {
        let id = self.get_block_state_id(position);
        Self::fluid_state_from_block_state(id)
    }

    /// `FluidState#getHeight` includes the full block when the same fluid is above.
    /// Keep `state.height` as the own height used by flow-velocity calculations.
    pub fn get_fluid_height(&self, position: &BlockPos, fluid: &Fluid, state: &FluidState) -> f32 {
        if state.is_empty {
            0.0
        } else if fluid.matches_type(self.get_fluid(&position.up())) {
            1.0
        } else {
            state.height
        }
    }

    pub fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    /// Gets the `BlockState` from the block registry. Returns Air if the block state was not found.
    pub fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        let id = self.get_block_state_id(position);
        BlockState::from_id(id)
    }

    /// Gets the Block + Block state from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state(
        &self,
        position: &BlockPos,
    ) -> (&'static Block, &'static BlockState) {
        let id = self.get_block_state_id(position);
        BlockState::from_id_with_block(id)
    }

    /// Gets the Block + state id from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state_id(&self, position: &BlockPos) -> (&'static Block, BlockStateId) {
        let id = self.get_block_state_id(position);
        (Block::from_state_id(id), id)
    }

    /// Updates neighboring blocks of a block with a specified source block
    pub fn update_neighbors_at(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        source_block: &Block,
        except: Option<BlockDirection>,
    ) {
        for direction in BlockDirection::update_order() {
            if except.is_some_and(|d| d == direction) {
                continue;
            }

            let neighbor_pos = block_pos.offset(direction.to_offset());
            let (neighbor_block, neighbor_fluid) = self.get_block_and_fluid(&neighbor_pos);

            let mut event =
                crate::plugin::api::events::block::block_physics::BlockPhysicsEvent::new(
                    neighbor_pos,
                    *block_pos,
                );
            if let Some(server) = self.server.upgrade() {
                server.plugin_manager.fire_blocking(&server, &mut event);
            }
            if event.cancelled {
                continue;
            }

            if let Some(neighbor_pumpkin_block) =
                self.block_registry.get_pumpkin_block(neighbor_block.id)
            {
                neighbor_pumpkin_block.on_neighbor_update(OnNeighborUpdateArgs {
                    world: self,
                    block: neighbor_block,
                    position: &neighbor_pos,
                    source_block,
                    notify: false,
                });
            }

            if let Some(neighbor_pumpkin_fluid) =
                self.block_registry.get_pumpkin_fluid(neighbor_fluid.id)
            {
                neighbor_pumpkin_fluid.on_neighbor_update(
                    self,
                    neighbor_fluid,
                    &neighbor_pos,
                    false,
                );
            }
        }
    }

    /// Updates neighboring blocks of a block
    pub fn update_neighbors(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        except: Option<BlockDirection>,
    ) {
        let source_block = self.get_block(block_pos);
        self.update_neighbors_at(block_pos, source_block, except);
    }

    pub fn update_neighbor(self: &Arc<Self>, neighbor_block_pos: &BlockPos, source_block: &Block) {
        let neighbor_block = self.get_block(neighbor_block_pos);

        let mut event = crate::plugin::api::events::block::block_physics::BlockPhysicsEvent::new(
            *neighbor_block_pos,
            *neighbor_block_pos,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return;
        }

        if let Some(neighbor_pumpkin_block) =
            self.block_registry.get_pumpkin_block(neighbor_block.id)
        {
            neighbor_pumpkin_block.on_neighbor_update(OnNeighborUpdateArgs {
                world: self,
                block: neighbor_block,
                position: neighbor_block_pos,
                source_block,
                notify: false,
            });
        }
    }

    /// `Level.updateNeighboursOnBlockSet`: the deferred neighbour pass for a block that was set
    /// without `UPDATE_NEIGHBORS` (as `/fill` does). A changed block first lets the old state
    /// affect its neighbours after removal, then neighbours and comparators are notified.
    pub fn update_neighbors_on_block_set(
        self: &Arc<Self>,
        position: &BlockPos,
        old_state_id: BlockStateId,
    ) {
        let (new_block, new_state_id) = self.get_block_and_state_id(position);
        let old_block = Block::from_state_id(old_state_id);
        if old_block != new_block {
            self.block_registry
                .on_state_replaced(self, old_block, position, old_state_id, false);
        }
        self.update_neighbors_at(position, new_block, None);
        if new_state_id.has_analog_output_signal() {
            self.update_comparators(position, new_block);
        }
    }

    /// Notifies comparators adjacent to a changed block and those reached through one solid
    /// conductor, matching `Level.updateNeighbourForOutputSignal`.
    pub fn update_comparators(self: &Arc<Self>, position: &BlockPos, changed_block: &Block) {
        for direction in BlockDirection::horizontal() {
            let direct_pos = position.offset(direction.to_offset());
            let (direct_block, direct_state) = self.get_block_and_state(&direct_pos);
            let through_conductor_pos = direct_pos.offset(direction.to_offset());
            let through_conductor_block = self.get_block(&through_conductor_pos);
            if let Some(target) = comparator_notification_target(
                direct_pos,
                direction.to_offset(),
                direct_block,
                direct_state,
                through_conductor_block,
            ) {
                self.update_neighbor(&target, changed_block);
            }
        }
    }

    /// Sends output-signal updates for block entities changed this tick, in list order.
    fn flush_comparator_updates(self: &Arc<Self>, block_entities: &[Arc<dyn BlockEntity>]) {
        for be in block_entities {
            // Vanilla `BlockEntity.setChanged` -> `Level.updateNeighbourForOutputSignal`.
            if !be.is_comparator_dirty() {
                continue;
            }
            be.clear_comparator_dirty();
            let pos = be.get_position();
            // The list is a snapshot, so the chunk may be gone by now.
            if let Some(state_id) = self.get_block_state_id_if_loaded(&pos) {
                self.update_comparators(&pos, state_id.to_block());
            }
        }
    }

    pub fn update_from_neighbor_shapes(
        self: &Arc<Self>,
        state_id: BlockStateId,
        pos: &BlockPos,
    ) -> BlockStateId {
        let mut current_state_id = state_id;
        let block = Block::from_state_id(state_id);
        for direction in BlockDirection::all() {
            let neighbor_pos = pos.offset(direction.to_offset());
            let neighbor_state_id = self.get_block_state_id(&neighbor_pos);
            current_state_id = self.block_registry.get_state_for_neighbor_update(
                self,
                block,
                current_state_id,
                pos,
                direction,
                &neighbor_pos,
                neighbor_state_id,
            );
        }
        current_state_id
    }

    pub fn update_from_neighbor_shapes_vanilla(
        self: &Arc<Self>,
        state_id: BlockStateId,
        pos: &BlockPos,
    ) -> BlockStateId {
        let mut current_state_id = state_id;
        let directions = [
            BlockDirection::West,
            BlockDirection::East,
            BlockDirection::North,
            BlockDirection::South,
            BlockDirection::Down,
            BlockDirection::Up,
        ];

        for direction in directions {
            let neighbor_pos = pos.offset(direction.to_offset());
            let neighbor_state_id = self.get_block_state_id(&neighbor_pos);
            let block = Block::from_state_id(current_state_id);
            current_state_id = self.block_registry.get_state_for_neighbor_update(
                self,
                block,
                current_state_id,
                pos,
                direction,
                &neighbor_pos,
                neighbor_state_id,
            );
        }
        current_state_id
    }

    pub fn replace_with_state_for_neighbor_update(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        flags: BlockFlags,
    ) {
        let (block, block_state_id) = self.get_block_and_state_id(block_pos);

        if flags.contains(BlockFlags::SKIP_REDSTONE_WIRE_STATE_REPLACEMENT)
            && *block == Block::REDSTONE_WIRE
        {
            return;
        }

        let neighbor_pos = block_pos.offset(direction.to_offset());
        let neighbor_state_id = self.get_block_state_id(&neighbor_pos);

        let new_state_id = self.block_registry.get_state_for_neighbor_update(
            self,
            block,
            block_state_id,
            block_pos,
            direction,
            &neighbor_pos,
            neighbor_state_id,
        );

        if new_state_id != block_state_id {
            if is_air(new_state_id) {
                self.break_block(block_pos, None, flags | BlockFlags::NOTIFY_ALL);
            } else {
                self.set_block_state(block_pos, new_state_id, flags);
            }
        }
    }

    /// Returns whether monsters can be spawned in the world
    pub fn should_spawn_monsters(&self) -> bool {
        let level_data = self.level_info.load();
        level_data.game_rules.spawn_mobs
            && level_data.game_rules.spawn_monsters
            && level_data.difficulty != Difficulty::Peaceful
    }

    pub fn get_block_entity(&self, block_pos: &BlockPos) -> Option<Arc<dyn BlockEntity>> {
        let chunk_pos = block_pos.chunk_position();
        if let Some(entity) = self
            .block_entities
            .get(&chunk_pos)
            .and_then(|m| m.get(block_pos).cloned())
        {
            return Some(entity);
        }

        let nbt = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(block_pos)
                    .cloned()
            })
            .flatten()?;
        let entity = crate::block::entities::block_entity_from_nbt_at(&nbt, *block_pos)?;
        if !entity.is_valid_block_state(self.get_block_state_id(block_pos)) {
            return None;
        }
        if let Some(custom_data) = nbt
            .get_compound("PumpkinCustomData")
            .or_else(|| nbt.get_compound("BukkitValues"))
        {
            self.custom_block_entity_data
                .insert(*block_pos, custom_data.clone());
        }
        // `BlockEntity.loadWithComponents` reads `components` after `loadAdditional`
        // (`BlockEntity.java:98-101`); a tag without one leaves the map empty.
        self.block_entity_components.remove(block_pos);
        if let Some(components) = nbt.get_compound("components")
            && !components.is_empty()
        {
            self.block_entity_components
                .insert(*block_pos, components.clone());
        }
        self.block_entities
            .entry(chunk_pos)
            .or_default()
            .insert(*block_pos, entity.clone());
        Some(entity)
    }

    fn bedrock_block_entity_data(
        &self,
        state_id: BlockStateId,
        position: BlockPos,
    ) -> Option<NbtCompound> {
        self.get_block_entity(&position)?
            .bedrock_block_actor_data(state_id)
    }

    /// Builds Bedrock block actor tags that are not represented by Java block states alone.
    pub fn bedrock_chunk_block_actors(&self, chunk: &ChunkData) -> Vec<NbtCompound> {
        let chunk_pos = Vector2::new(chunk.x, chunk.z);
        let live_entities: FxHashMap<_, _> = self
            .block_entities
            .get(&chunk_pos)
            .map(|entities| {
                entities
                    .iter()
                    .map(|(position, entity)| (*position, entity.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let pending = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        live_entities
            .iter()
            .filter_map(|(position, entity)| {
                let relative = position.chunk_relative_position();
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .and_then(|state_id| {
                        bedrock_chest_block_actor(state_id, *position)
                            .or_else(|| entity.bedrock_block_actor_data(state_id))
                    })
            })
            .chain(
                pending
                    .iter()
                    .filter(|(position, _)| !live_entities.contains_key(position))
                    .filter_map(|(position, nbt)| {
                        let relative = position.chunk_relative_position();
                        let state_id = chunk.section.get_block_absolute_y(
                            relative.x as usize,
                            relative.y,
                            relative.z as usize,
                        )?;
                        bedrock_chest_block_actor(state_id, *position).or_else(|| {
                            let entity =
                                crate::block::entities::block_entity_from_nbt_at(nbt, *position)?;
                            entity
                                .is_valid_block_state(state_id)
                                .then(|| entity.bedrock_block_actor_data(state_id))
                                .flatten()
                        })
                    }),
            )
            .collect()
    }

    pub fn add_block_entity(&self, block_entity: Arc<dyn BlockEntity>) {
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();
        let block_entity_nbt =
            block_entity.chunk_data_nbt_with_state(self.get_block_state_id(&block_pos));
        let entity_id = block_entity.resource_location().to_string();

        if let Some(nbt) = &block_entity_nbt {
            let bytes = pumpkin_nbt::Nbt::from(nbt.clone()).write_unnamed();
            self.broadcast_to_chunk(
                chunk_pos,
                &CBlockEntityData::new(
                    block_entity.get_position(),
                    VarInt(block_entity.get_id() as i32),
                    bytes.as_ref().into(),
                ),
            );
        }

        self.block_entities
            .entry(chunk_pos)
            .or_default()
            .insert(block_pos, block_entity);

        if let Some(nbt) = block_entity_nbt {
            let mut full_nbt = nbt;
            full_nbt.put_string("id", entity_id);
            full_nbt.put_int("x", block_pos.0.x);
            full_nbt.put_int("y", block_pos.0.y);
            full_nbt.put_int("z", block_pos.0.z);
            self.add_block_entity_nbt(block_pos, &full_nbt);
        }

        self.level.read_chunk_sync(&chunk_pos, |chunk| {
            chunk.mark_dirty(true);
        });
    }

    /// Replaces a freshly placed block entity with the state carried by its item component.
    /// This is the server-side `BlockItem.updateBlockEntityComponents` step
    /// (`BlockItem.java:101-106`), including the typed-data permission gate from
    /// `BlockItem.updateCustomBlockEntityTag` (`BlockItem.java:148-170`), which runs before the
    /// placement callbacks. Returns whether an item component was successfully applied.
    #[must_use]
    pub fn apply_block_entity_item_components(
        &self,
        block_pos: &BlockPos,
        item_stack: &pumpkin_data::item_stack::ItemStack,
        can_use_game_master_blocks: bool,
    ) -> bool {
        let Some(entity) = self.get_block_entity(block_pos) else {
            return false;
        };
        // `BlockEntity.applyComponents` replaces the stored map with the item components the
        // entity did not consume as implicit ones, even when that leaves it empty
        // (`BlockEntity.java:298-300`).
        self.set_block_entity_components(
            block_pos,
            crate::block::entities::leftover_components(entity.as_ref(), item_stack),
        );
        let Some(entity) = crate::block::entities::apply_components_from_item_stack_with_permission(
            entity.as_ref(),
            item_stack,
            can_use_game_master_blocks,
        ) else {
            return false;
        };
        self.block_entities
            .entry(block_pos.chunk_position())
            .or_default()
            .insert(*block_pos, entity.clone());
        self.update_block_entity(&entity);
        true
    }

    pub fn add_block_entity_nbt(&self, block_pos: BlockPos, nbt: &NbtCompound) {
        if self
            .level
            .read_chunk_sync(&block_pos.chunk_position(), |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(block_pos, nbt.clone());
                chunk.mark_dirty(true);
            })
            .is_some()
        {
            self.pending_block_entity_migrations
                .push(block_pos.chunk_position());
        }
    }

    /// Whether `block_entity` is still the entity registered at its position. Vanilla tracks
    /// this as `!BlockEntity.isRemoved()`: `LevelChunk.setBlockEntity` clears the flag on the
    /// entity it registers and sets it on a different previous entry, and `removeBlockEntity`
    /// sets it on the removed one (`LevelChunk.java:443-446, 470-481`).
    #[must_use]
    pub fn is_block_entity_registered(&self, block_entity: &Arc<dyn BlockEntity>) -> bool {
        let position = block_entity.get_position();
        self.block_entities
            .get(&position.chunk_position())
            .and_then(|chunk_block_entities| {
                chunk_block_entities
                    .get(&position)
                    .map(|registered| Arc::ptr_eq(registered, block_entity))
            })
            .unwrap_or(false)
    }

    pub fn remove_block_entity(&self, block_pos: &BlockPos) {
        let chunk_pos = block_pos.chunk_position();
        let removed =
            self.block_entities
                .get_mut(&chunk_pos)
                .is_some_and(|mut chunk_block_entities| {
                    chunk_block_entities.remove(block_pos).is_some()
                });
        // Vanilla never keeps the packed tag of a removed entity (`ProtoChunk.removeBlockEntity`
        // drops it, `LevelChunk` consumes its pending tags when they are loaded). Here the
        // packed tag doubles as the chunk's saved copy, so it has to go with the entity or a
        // block of the same type placed later would wake the old contents in
        // `get_block_entity`.
        let dropped_packed_tag = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(block_pos)
                    .is_some()
            })
            .unwrap_or(false);
        let dropped_components = self.block_entity_components.remove(block_pos).is_some();
        if removed {
            self.custom_block_entity_data.remove(block_pos);
            // Drop the chunk's map once its last block entity is gone.
            self.block_entities
                .remove_if(&chunk_pos, |_, entities| entities.is_empty());
        }
        if removed || dropped_packed_tag || dropped_components {
            self.level.read_chunk_sync(&chunk_pos, |chunk| {
                chunk.mark_dirty(true);
            });
        }
    }

    /// The `components` map of the block entity at `block_pos` (`BlockEntity.components()`,
    /// `BlockEntity.java:316-318`), in its serialized form: component id to component value.
    #[must_use]
    pub fn get_block_entity_components(&self, block_pos: &BlockPos) -> Option<NbtCompound> {
        self.block_entity_components
            .get(block_pos)
            .map(|components| components.value().clone())
    }

    /// `BlockEntity.setComponents` (`BlockEntity.java:320-322`). An empty map clears the entry.
    pub fn set_block_entity_components(&self, block_pos: &BlockPos, components: NbtCompound) {
        let changed = if components.is_empty() {
            self.block_entity_components.remove(block_pos).is_some()
        } else {
            let unchanged = self
                .block_entity_components
                .get(block_pos)
                .is_some_and(|stored| *stored.value() == components);
            if !unchanged {
                self.block_entity_components.insert(*block_pos, components);
            }
            !unchanged
        };
        if changed {
            self.level
                .read_chunk_sync(&block_pos.chunk_position(), |chunk| {
                    chunk.mark_dirty(true);
                });
        }
    }

    fn migrate_pending_block_entities(&self, chunk_pos: Vector2<i32>) {
        let positions: Vec<BlockPos> = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        for pos in positions {
            let already_loaded = self
                .block_entities
                .get(&chunk_pos)
                .is_some_and(|m| m.contains_key(&pos));
            if !already_loaded && let Some(entity) = self.get_block_entity(&pos) {
                self.update_block_entity(&entity);
            }
        }
    }

    pub fn update_block_entity(&self, block_entity: &Arc<dyn BlockEntity>) {
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();
        let block_entity_nbt =
            block_entity.chunk_data_nbt_with_state(self.get_block_state_id(&block_pos));

        if let Some(nbt) = &block_entity_nbt {
            let bytes = pumpkin_nbt::Nbt::from(nbt.clone()).write_unnamed();
            self.broadcast_to_chunk(
                chunk_pos,
                &CBlockEntityData::new(
                    block_entity.get_position(),
                    VarInt(block_entity.get_id() as i32),
                    bytes.as_ref().into(),
                ),
            );
            let mut full_nbt = nbt.clone();
            full_nbt.put_string("id", block_entity.resource_location().to_string());
            let pos = block_entity.get_position();
            full_nbt.put_int("x", pos.0.x);
            full_nbt.put_int("y", pos.0.y);
            full_nbt.put_int("z", pos.0.z);
            self.add_block_entity_nbt(block_pos, &full_nbt);
        }
        self.level.read_chunk_sync(&chunk_pos, |chunk| {
            chunk.mark_dirty(true);
        });
    }

    fn intersects_aabb_with_direction(
        from: Vector3<f64>,
        to: Vector3<f64>,
        min: Vector3<f64>,
        max: Vector3<f64>,
    ) -> Option<(BlockDirection, f64)> {
        let dir = to.sub(&from);
        let mut tmin: f64 = 0.0;
        let mut tmax: f64 = 1.0;

        let mut hit_axis = None;
        let mut hit_is_min = false;

        macro_rules! check_axis {
            ($axis:ident, $dir_axis:ident, $min_axis:ident, $max_axis:ident, $direction_min:expr, $direction_max:expr) => {{
                if dir.$dir_axis.abs() < 1e-8 {
                    if from.$dir_axis < min.$min_axis || from.$dir_axis > max.$max_axis {
                        return None;
                    }
                } else {
                    let inv_d = 1.0 / dir.$dir_axis;
                    let t_near = (min.$min_axis - from.$dir_axis) * inv_d;
                    let t_far = (max.$max_axis - from.$dir_axis) * inv_d;

                    // Determine entry and exit points based on ray direction
                    let (t_entry, t_exit, is_min_face) = if inv_d >= 0.0 {
                        (t_near, t_far, true)
                    } else {
                        (t_far, t_near, false)
                    };

                    if t_entry > tmin {
                        tmin = t_entry;
                        hit_axis = Some(stringify!($axis));
                        hit_is_min = is_min_face;
                    }
                    tmax = tmax.min(t_exit);
                    if tmax < tmin {
                        return None;
                    }
                }
            }};
        }

        check_axis!(x, x, x, x, BlockDirection::West, BlockDirection::East);
        check_axis!(y, y, y, y, BlockDirection::Down, BlockDirection::Up);
        check_axis!(z, z, z, z, BlockDirection::North, BlockDirection::South);

        match (hit_axis, hit_is_min) {
            (Some("x"), true) => Some((BlockDirection::West, tmin)),
            (Some("x"), false) => Some((BlockDirection::East, tmin)),
            (Some("y"), true) => Some((BlockDirection::Down, tmin)),
            (Some("y"), false) => Some((BlockDirection::Up, tmin)),
            (Some("z"), true) => Some((BlockDirection::North, tmin)),
            (Some("z"), false) => Some((BlockDirection::South, tmin)),
            _ => None,
        }
    }

    fn ray_outline_check(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> (bool, Option<BlockDirection>) {
        let state = self.get_block_state(block_pos);

        if state.outline_shapes.is_empty() {
            return (true, None);
        }

        let bounding_boxes = state.get_block_outline_shapes_at(block_pos);

        let mut outline_hit = None;
        for shape in bounding_boxes {
            let world_min = shape.min.add(&block_pos.0.to_f64());
            let world_max = shape.max.add(&block_pos.0.to_f64());

            let Some((direction, distance)) =
                Self::intersects_aabb_with_direction(from, to, world_min, world_max)
            else {
                continue;
            };
            if outline_hit.is_none_or(|(_, closest_distance)| distance < closest_distance) {
                outline_hit = Some((direction, distance));
            }
        }

        let Some((outline_direction, outline_distance)) = outline_hit else {
            return (false, None);
        };

        // `BlockGetter.clipWithInteractionOverride` (`BlockGetter.java:82-90`) replaces the outline hit
        // direction only when the block's interaction shape is hit closer.
        if Block::from_state_id(state.id) == &Block::HOPPER {
            let mut interaction_hit = None;
            for shape in crate::block::blocks::hopper::interaction_shapes_at(state.id, block_pos) {
                if let Some((direction, distance)) =
                    Self::intersects_aabb_with_direction(from, to, shape.min, shape.max)
                    && interaction_hit
                        .is_none_or(|(_, closest_distance)| distance < closest_distance)
                {
                    interaction_hit = Some((direction, distance));
                }
            }
            if let Some((direction, distance)) = interaction_hit
                && distance < outline_distance
            {
                return (true, Some(direction));
            }
        }

        // `ScaffoldingBlock.getInteractionShape` (`ScaffoldingBlock.java:67-69`) returns a full
        // cube even when its context-dependent collision shape is not selectable by the outline.
        if Block::from_state_id(state.id) == &Block::SCAFFOLDING {
            let shape = crate::block::blocks::scaffolding::ScaffoldingBlock::interaction_shape_at(
                block_pos,
            );
            if let Some((direction, distance)) =
                Self::intersects_aabb_with_direction(from, to, shape.min, shape.max)
                && distance < outline_distance
            {
                return (true, Some(direction));
            }
        }

        // `ComposterBlock.getInteractionShape` (`ComposterBlock.java:230-233`)
        // overrides the outline hit direction with a full-cube hit when that
        // interaction shape is closer. The outline is still required to select the
        // block, so preserve the loop's collision test and only replace its direction.
        if Block::from_state_id(state.id) == &Block::COMPOSTER {
            let block_min = block_pos.0.to_f64();
            let block_max = block_min.add(&Vector3::new(1.0, 1.0, 1.0));
            if let Some((interaction_direction, interaction_distance)) =
                Self::intersects_aabb_with_direction(from, to, block_min, block_max)
                && interaction_distance < outline_distance
            {
                return (true, Some(interaction_direction));
            }
        }

        // `AbstractCauldronBlock.getInteractionShape` (`AbstractCauldronBlock.java:75-77`) uses
        // the same interior column for plain, water, lava, and powder-snow cauldrons.
        if matches!(
            Block::from_state_id(state.id).id,
            pumpkin_data::BlockId::CAULDRON
                | pumpkin_data::BlockId::WATER_CAULDRON
                | pumpkin_data::BlockId::LAVA_CAULDRON
                | pumpkin_data::BlockId::POWDER_SNOW_CAULDRON
        ) {
            let shape = crate::block::blocks::cauldron::interaction_shape_at(block_pos);
            if let Some((interaction_direction, interaction_distance)) =
                Self::intersects_aabb_with_direction(from, to, shape.min, shape.max)
                && interaction_distance < outline_distance
            {
                return (true, Some(interaction_direction));
            }
        }

        (true, Some(outline_direction))
    }

    fn ray_collision_check(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> (bool, Option<BlockDirection>) {
        let state = self.get_block_state(block_pos);
        for shape in state.get_block_collision_shapes() {
            let world_min = shape.min.add(&block_pos.0.to_f64());
            let world_max = shape.max.add(&block_pos.0.to_f64());

            if let Some((direction, _)) =
                Self::intersects_aabb_with_direction(from, to, world_min, world_max)
            {
                return (true, Some(direction));
            }
        }

        (false, None)
    }

    #[must_use]
    pub fn intersects_aabb_with_hit(
        from: Vector3<f64>,
        to: Vector3<f64>,
        min: Vector3<f64>,
        max: Vector3<f64>,
    ) -> Option<(f64, BlockDirection, Vector3<f64>)> {
        let dir = to.sub(&from);
        let mut tmin: f64 = 0.0;
        let mut tmax: f64 = 1.0;

        let mut hit_axis = None;
        let mut hit_is_min = false;

        macro_rules! check_axis {
            ($axis:ident, $dir_axis:ident, $min_axis:ident, $max_axis:ident) => {{
                if dir.$dir_axis.abs() < 1e-8 {
                    if from.$dir_axis < min.$min_axis || from.$dir_axis > max.$max_axis {
                        return None;
                    }
                } else {
                    let inv_d = 1.0 / dir.$dir_axis;
                    let t_near = (min.$min_axis - from.$dir_axis) * inv_d;
                    let t_far = (max.$max_axis - from.$dir_axis) * inv_d;

                    let (t_entry, t_exit, is_min_face) = if inv_d >= 0.0 {
                        (t_near, t_far, true)
                    } else {
                        (t_far, t_near, false)
                    };

                    if t_entry > tmin {
                        tmin = t_entry;
                        hit_axis = Some(stringify!($axis));
                        hit_is_min = is_min_face;
                    }
                    tmax = tmax.min(t_exit);
                    if tmax < tmin {
                        return None;
                    }
                }
            }};
        }

        check_axis!(x, x, x, x);
        check_axis!(y, y, y, y);
        check_axis!(z, z, z, z);

        if tmax < 0.0 || tmin > 1.0 {
            return None;
        }

        let direction = match (hit_axis, hit_is_min) {
            (Some("x"), true) => BlockDirection::West,
            (Some("x"), false) => BlockDirection::East,
            (Some("y"), true) => BlockDirection::Down,
            (Some("y"), false) => BlockDirection::Up,
            (Some("z"), true) => BlockDirection::North,
            (Some("z"), false) => BlockDirection::South,
            _ => {
                if dir.y < 0.0 {
                    BlockDirection::Up
                } else if dir.y > 0.0 {
                    BlockDirection::Down
                } else {
                    BlockDirection::North
                }
            }
        };

        let t_hit = tmin.max(0.0);
        let hit_pos = from + dir * t_hit;
        Some((t_hit, direction, hit_pos))
    }

    /// Clips the segment against the outline shapes of `state`. A shapeless block,
    /// air above all, cannot be hit.
    fn clip_outline_shapes(
        state: &BlockState,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        let mut closest_hit: Option<(f64, BlockDirection, Vector3<f64>)> = None;

        for shape in state.get_block_outline_shapes_at(block_pos) {
            let world_min = shape.min.add(&block_pos.0.to_f64());
            let world_max = shape.max.add(&block_pos.0.to_f64());

            if let Some((t, dir, hit_pos)) =
                Self::intersects_aabb_with_hit(from, to, world_min, world_max)
                && closest_hit
                    .as_ref()
                    .is_none_or(|(closest_t, _, _)| t < *closest_t)
            {
                closest_hit = Some((t, dir, hit_pos));
            }
        }

        closest_hit.map(|(_, dir, hit_pos)| (dir, hit_pos))
    }

    pub fn ray_outline_check_detailed(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        Self::clip_outline_shapes(self.get_block_state(block_pos), block_pos, from, to)
    }

    #[allow(clippy::too_many_lines)]
    pub fn ray_trace_block(
        &self,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        include_fluids: bool,
    ) -> Option<(BlockPos, BlockDirection, Vector3<f64>)> {
        if start_pos == end_pos {
            return None;
        }

        let adjust = -1.0e-7f64;
        let to = end_pos.lerp(&start_pos, adjust);
        let from = start_pos.lerp(&end_pos, adjust);

        let mut block = BlockPos::floored(from.x, from.y, from.z);

        let state = self.get_block_state(&block);
        let valid_start = if include_fluids {
            !state.is_air()
        } else {
            !state.is_air() && !state.is_liquid()
        };
        if valid_start
            && let Some((dir, hit_pos)) = self.ray_outline_check_detailed(&block, from, to)
        {
            return Some((block, dir, hit_pos));
        }

        let difference = to.sub(&from);
        let step = difference.sign();

        let delta = Vector3::new(
            if step.x == 0 {
                f64::MAX
            } else {
                (f64::from(step.x)) / difference.x
            },
            if step.y == 0 {
                f64::MAX
            } else {
                (f64::from(step.y)) / difference.y
            },
            if step.z == 0 {
                f64::MAX
            } else {
                (f64::from(step.z)) / difference.z
            },
        );

        let mut next = Vector3::new(
            delta.x
                * (if step.x > 0 {
                    1.0 - (from.x - from.x.floor())
                } else {
                    from.x - from.x.floor()
                }),
            delta.y
                * (if step.y > 0 {
                    1.0 - (from.y - from.y.floor())
                } else {
                    from.y - from.y.floor()
                }),
            delta.z
                * (if step.z > 0 {
                    1.0 - (from.z - from.z.floor())
                } else {
                    from.z - from.z.floor()
                }),
        );

        while next.x <= 1.0 || next.y <= 1.0 || next.z <= 1.0 {
            let block_direction = match (next.x, next.y, next.z) {
                (x, y, z) if x < y && x < z => {
                    block.0.x += step.x;
                    next.x += delta.x;
                    if step.x > 0 {
                        BlockDirection::West
                    } else {
                        BlockDirection::East
                    }
                }
                (_, y, z) if y < z => {
                    block.0.y += step.y;
                    next.y += delta.y;
                    if step.y > 0 {
                        BlockDirection::Down
                    } else {
                        BlockDirection::Up
                    }
                }
                _ => {
                    block.0.z += step.z;
                    next.z += delta.z;
                    if step.z > 0 {
                        BlockDirection::North
                    } else {
                        BlockDirection::South
                    }
                }
            };

            let state = self.get_block_state(&block);
            let hit = if include_fluids {
                !state.is_air()
            } else {
                !state.is_air() && !state.is_liquid()
            };

            if hit {
                if let Some((dir, hit_pos)) = self.ray_outline_check_detailed(&block, from, to) {
                    return Some((block, dir, hit_pos));
                }
                let block_min = block.0.to_f64();
                let block_max = block_min.add_raw(1.0, 1.0, 1.0);
                if let Some((_, dir, hit_pos)) =
                    Self::intersects_aabb_with_hit(from, to, block_min, block_max)
                {
                    return Some((block, dir, hit_pos));
                }
                return Some((block, block_direction, to));
            }
        }

        None
    }

    pub fn ray_trace_entities(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Vec<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        if start == end {
            return Vec::new();
        }

        let min_x = start.x.min(end.x) - 1.0;
        let max_x = start.x.max(end.x) + 1.0;
        let min_y = start.y.min(end.y) - 1.0;
        let max_y = start.y.max(end.y) + 1.0;
        let min_z = start.z.min(end.z) - 1.0;
        let max_z = start.z.max(end.z) + 1.0;
        let ray_box = BoundingBox::new(
            Vector3::new(min_x, min_y, min_z),
            Vector3::new(max_x, max_y, max_z),
        );

        let mut hits = Vec::new();

        for entity in self.entities.load().iter() {
            let bb = entity.get_entity().bounding_box.load();
            if bb.intersects(&ray_box)
                && let Some((t, _, hit_pos)) =
                    Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((entity.clone(), hit_pos, distance, t));
            }
        }

        for player in self.players.load().iter() {
            let bb = player.get_entity().bounding_box.load();
            if bb.intersects(&ray_box)
                && let Some((t, _, hit_pos)) =
                    Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((player.clone() as Arc<dyn EntityBase>, hit_pos, distance, t));
            }
        }

        hits.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal));
        hits.into_iter()
            .map(|(ent, hit_pos, dist, _)| (ent, hit_pos, dist))
            .collect()
    }

    /// Returns the closest entity the segment from `start` to `end` hits, or
    /// `None`. Convenience wrapper over [`Self::ray_trace_entities`].
    pub fn ray_trace_entity(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Option<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        self.ray_trace_entities(start, end).into_iter().next()
    }

    /// Traces the block grid from `start_pos` to `end_pos` (vanilla
    /// `Block.clip` semantics) and returns the first block the ray actually
    /// passes through whose outline collides and whose `hit_check` returns
    /// true, together with the direction reported for that hit. The start
    /// block is tested like any other; since the ray begins inside it, the
    /// reported direction there is a fallback rather than a true entry face.
    /// Returns `None` when nothing is hit or the ray starts and ends in the
    /// same block.
    pub fn raycast(
        self: &Arc<Self>,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        hit_check: impl Fn(&BlockPos, &Arc<Self>) -> bool,
    ) -> Option<(BlockPos, BlockDirection)> {
        self.raycast_with_check(start_pos, end_pos, hit_check, Self::ray_outline_check)
    }

    pub fn raycast_collision(
        self: &Arc<Self>,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        hit_check: impl Fn(&BlockPos, &Arc<Self>) -> bool,
    ) -> Option<(BlockPos, BlockDirection)> {
        self.raycast_with_check(start_pos, end_pos, hit_check, Self::ray_collision_check)
    }

    fn raycast_with_check(
        self: &Arc<Self>,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        hit_check: impl Fn(&BlockPos, &Arc<Self>) -> bool,
        shape_check: RayShapeCheck,
    ) -> Option<(BlockPos, BlockDirection)> {
        if start_pos == end_pos {
            return None;
        }

        let adjust = -1.0e-7f64;
        let to = end_pos.lerp(&start_pos, adjust);
        let from = start_pos.lerp(&end_pos, adjust);

        let mut block = BlockPos::floored(from.x, from.y, from.z);

        if hit_check(&block, self) {
            let (collision, direction) = shape_check(self, &block, from, to);
            if let Some(dir) = direction
                && collision
            {
                return Some((block, dir));
            }
        }

        let difference = to.sub(&from);

        let step = difference.sign();

        let delta = Vector3::new(
            if step.x == 0 {
                f64::MAX
            } else {
                (f64::from(step.x)) / difference.x
            },
            if step.y == 0 {
                f64::MAX
            } else {
                (f64::from(step.y)) / difference.y
            },
            if step.z == 0 {
                f64::MAX
            } else {
                (f64::from(step.z)) / difference.z
            },
        );

        let mut next = Vector3::new(
            delta.x
                * (if step.x > 0 {
                    1.0 - (from.x - from.x.floor())
                } else {
                    from.x - from.x.floor()
                }),
            delta.y
                * (if step.y > 0 {
                    1.0 - (from.y - from.y.floor())
                } else {
                    from.y - from.y.floor()
                }),
            delta.z
                * (if step.z > 0 {
                    1.0 - (from.z - from.z.floor())
                } else {
                    from.z - from.z.floor()
                }),
        );

        while next.x <= 1.0 || next.y <= 1.0 || next.z <= 1.0 {
            let block_direction = match (next.x, next.y, next.z) {
                (x, y, z) if x < y && x < z => {
                    block.0.x += step.x;
                    next.x += delta.x;
                    if step.x > 0 {
                        BlockDirection::West
                    } else {
                        BlockDirection::East
                    }
                }
                (_, y, z) if y < z => {
                    block.0.y += step.y;
                    next.y += delta.y;
                    if step.y > 0 {
                        BlockDirection::Down
                    } else {
                        BlockDirection::Up
                    }
                }
                _ => {
                    block.0.z += step.z;
                    next.z += delta.z;
                    if step.z > 0 {
                        BlockDirection::North
                    } else {
                        BlockDirection::South
                    }
                }
            };

            if hit_check(&block, self) {
                let (collision, direction) = shape_check(self, &block, from, to);
                if collision {
                    if let Some(dir) = direction {
                        return Some((block, dir));
                    }
                    return Some((block, block_direction));
                }
            }
        }

        None
    }

    /// Broadcasts a packet to all players who currently have the target chunk loaded.
    pub fn broadcast_to_chunk<P: ClientPacket>(&self, chunk_pos: Vector2<i32>, packet: &P) {
        let players = self.players.load();

        let recipients = players.iter().filter(|p| {
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        let recipients_by_version = Self::collect_java_recipients_by_version(recipients);
        Self::broadcast_java_grouped(packet, recipients_by_version);
    }

    pub fn broadcast_to_chunk_bedrock<P: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        packet: &P,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter_map(|player| {
            if player
                .watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
            {
                return Some(client);
            }
            None
        });
        Self::broadcast_bedrock_grouped(packet, recipients);
    }

    pub fn broadcast_to_chunk_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        let recipients = players.iter().filter(|p| {
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(_) => java_recipients.push(p),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }

        let recipients_by_version =
            Self::collect_java_recipients_by_version(java_recipients.into_iter());
        Self::broadcast_java_grouped(je_packet, recipients_by_version);
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    /// Broadcasts a packet to chunk watchers, excluding specific players.
    pub fn broadcast_to_chunk_except<P: ClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        packet: &P,
    ) {
        let players = self.players.load();

        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        let recipients_by_version = Self::collect_java_recipients_by_version(recipients);
        Self::broadcast_java_grouped(packet, recipients_by_version);
    }

    pub fn broadcast_to_chunk_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(_) => java_recipients.push(p),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }

        let je_recipients_by_version =
            Self::collect_java_recipients_by_version(java_recipients.into_iter());
        Self::broadcast_java_grouped(je_packet, je_recipients_by_version);
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    pub fn emit_game_event(&self, event_key: impl Into<String>, position: Vector3<f64>) {
        let mut event = crate::plugin::api::events::world::generic_game::GenericGameEvent::new(
            event_key.into(),
            position,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
    }

    pub async fn unload(self: &Arc<Self>) {
        let mut event =
            crate::plugin::api::events::world::world_load::WorldUnloadEvent::new(self.clone());
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, &mut event).await;
        }
    }

    pub async fn save(&self) {
        // The tick takes the snapshot, so no entity is caught halfway through one. Nothing ticks
        // while the game is frozen, or while the ticker thread itself runs this for a plugin that
        // saves from a tick event. The wait has a limit, because a world's tick may be waiting for
        // this very call when a plugin makes it from an event in there. If a tick just takes that
        // long, the snapshot runs beside it, and two items that merge meanwhile may be stored wrong.
        let on_ticker = std::thread::current().name() == Some("Server-Ticker");
        let ticking = !on_ticker
            && self.server.upgrade().is_some_and(|server| {
                server.tick_rate_manager.runs_normally() || server.tick_rate_manager.is_sprinting()
            });
        let taken = ticking
            && tokio::time::timeout(
                std::time::Duration::from_millis(500),
                self.level.request_entity_snapshot(),
            )
            .await
            .is_ok_and(|answer| answer.is_ok());
        if !taken {
            self.snapshot_entities();
        }
        self.level.save_entity_chunks().await;

        let chunks: Vec<Vector2<i32>> = self
            .block_entities
            .iter()
            .map(|chunk_block_entities| *chunk_block_entities.key())
            .collect();
        for chunk_pos in chunks {
            self.save_block_entities(chunk_pos);
        }

        if let Ok(mut portal_poi) = self.portal_poi.try_lock() {
            let _ = portal_poi.save_all();
        }

        {
            let custom_data = self
                .custom_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !custom_data.is_empty() {
                let custom_data_path = self
                    .level
                    .level_folder
                    .root_folder
                    .join("pumpkin_custom_data.nbt");
                let nbt = pumpkin_nbt::Nbt::from(custom_data.clone());
                let _ = std::fs::write(custom_data_path, nbt.write());
            }
        }

        self.level
            .should_save
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.level.level_channel.notify();

        let mut save_event = crate::plugin::api::events::world::world_save::WorldSaveEvent::new(
            format!("{:?}", self.dimension),
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, &mut save_event).await;
        }
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: pumpkin_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<pumpkin_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }

    pub fn set_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
        value: pumpkin_nbt::tag::NbtTag,
    ) {
        let mut entry = self.custom_block_entity_data.entry(*pos).or_default();
        let mut namespace_data = entry
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        entry.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
    }

    pub fn get_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
    ) -> Option<pumpkin_nbt::tag::NbtTag> {
        self.custom_block_entity_data
            .get(pos)?
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) {
        if let Some(mut entry) = self.custom_block_entity_data.get_mut(pos) {
            let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
                entry.child_tags.remove(namespace)
            else {
                return;
            };

            namespace_data.child_tags.remove(key);
            if !namespace_data.is_empty() {
                entry.child_tags.insert(
                    namespace.into(),
                    pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
                );
            }
        }
    }

    pub fn has_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) -> bool {
        self.get_block_entity_custom_data(pos, namespace, key)
            .is_some()
    }

    pub fn populate_chunk(&self, chunk_pos: Vector2<i32>) {
        let mut populate_event =
            crate::plugin::api::events::world::chunk_populate::ChunkPopulateEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut populate_event);
        }
    }

    pub fn unload_chunk(&self, chunk_pos: Vector2<i32>) {
        let mut unload_event =
            crate::plugin::api::events::world::chunk_unload::ChunkUnloadEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut unload_event);
        }
    }

    pub fn load_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let mut load_event =
            crate::plugin::api::events::world::entities_load::EntitiesLoadEvent::new(
                chunk_pos,
                entity_count,
            );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut load_event);
        }
    }

    pub fn unload_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let mut unload_event =
            crate::plugin::api::events::world::entities_unload::EntitiesUnloadEvent::new(
                chunk_pos,
                entity_count,
            );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut unload_event);
        }
    }

    #[must_use]
    pub fn get_loot_table(&self, key: &str) -> Option<crate::world::loot::LootTableHandle> {
        self.server.upgrade().map_or_else(
            || {
                let full_key = if key.contains(':') {
                    key.to_string()
                } else {
                    format!("minecraft:{key}")
                };
                pumpkin_data::loot_table::get_loot_table(key)
                    .or_else(|| pumpkin_data::loot_table::get_loot_table(&full_key))
                    .map(crate::world::loot::LootTableHandle::Static)
            },
            |server| server.datapack_manager.get_loot_table(key),
        )
    }

    pub fn generate_loot(&self, loot_table: String) {
        let mut loot_event =
            crate::plugin::api::events::world::loot_generate::LootGenerateEvent::new(loot_table);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut loot_event);
        }
    }

    pub fn skip_time(&self, skip_amount: i64) {
        let mut time_event =
            crate::plugin::api::events::world::time_skip::TimeSkipEvent::new(skip_amount);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut time_event);
        }
    }

    pub fn trigger_raid(&self, pos: BlockPos) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_trigger::RaidTriggerEvent::new(pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn spawn_raid_wave(&self, wave: u32, pos: BlockPos) {
        let mut wave_event =
            crate::plugin::api::events::raid::raid_spawn_wave::RaidSpawnWaveEvent::new(wave, pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut wave_event);
        }
    }

    pub fn finish_raid(&self, victory: bool) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_finish::RaidFinishEvent::new(victory);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn stop_raid(&self, reason: String) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_stop::RaidStopEvent::new(reason);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn async_structure_generate(
        &self,
        world_name: String,
        structure_name: String,
        pos: BlockPos,
    ) {
        let mut event = crate::plugin::api::events::world::async_structure_generate::AsyncStructureGenerateEvent::new(
            world_name,
            structure_name,
            pos,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
    }

    pub fn async_structure_spawn(&self, world_name: String, structure_name: String, pos: BlockPos) {
        let mut event =
            crate::plugin::api::events::world::async_structure_spawn::AsyncStructureSpawnEvent::new(
                world_name,
                structure_name,
                pos,
            );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
    }
}

/// Keeps the candidates whose UUID is neither already live nor repeated earlier in the batch,
/// in order. Vanilla `PersistentEntitySectionManager.addEntityUuid` rejects a duplicate UUID.
fn select_new_by_uuid<T>(
    existing: impl IntoIterator<Item = Uuid>,
    candidates: impl IntoIterator<Item = (Uuid, T)>,
) -> Vec<T> {
    let mut seen: FxHashSet<Uuid> = existing.into_iter().collect();
    candidates
        .into_iter()
        .filter_map(|(uuid, value)| seen.insert(uuid).then_some(value))
        .collect()
}

const fn lightning_target_position(
    chunk_pos: Vector2<i32>,
    local_x: i32,
    local_z: i32,
    surface_y: i32,
) -> BlockPos {
    BlockPos(Vector3::new(
        (chunk_pos.x << 4) + local_x,
        surface_y,
        (chunk_pos.y << 4) + local_z,
    ))
}

const fn lightning_trap_allowed(spawn_mobs: bool, chance_hit: bool, below_is_rod: bool) -> bool {
    spawn_mobs && chance_hit && !below_is_rod
}

impl BlockAccessor for World {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }
    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        self.get_block_state_id_if_loaded(position)
            .map_or(Block::AIR.default_state, BlockState::from_id)
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        let id = self
            .get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id);
        BlockState::from_id_with_block(id)
    }

    fn get_fluid(&self, position: &BlockPos) -> pumpkin_data::fluid::Fluid {
        Self::get_fluid(self, position).clone()
    }

    /// A live world does have a light engine, so the trait's "no light information" `None` is
    /// replaced by the real `LevelReader.getRawBrightness` value.
    fn get_raw_brightness(&self, position: &BlockPos, ambient_darkness: u8) -> Option<u8> {
        Some(Self::get_raw_brightness(self, position, ambient_darkness))
    }
    fn get_biome(&self, position: &BlockPos) -> Option<&'static Biome> {
        Self::get_biome(self, position)
    }
}

fn bedrock_block_breaking_rate(speed: f32) -> i32 {
    (speed.clamp(0.0, 1.0) * f32::from(u16::MAX)) as i32
}

pub struct WorldPortal(pub Arc<World>);

// Pure Beauty :cap:
impl WorldPortalExt for WorldPortal {
    fn can_place_at(
        &self,
        block: &pumpkin_data::Block,
        state: &BlockState,
        block_accessor: &dyn BlockAccessor,
        block_pos: &BlockPos,
    ) -> bool {
        self.0.block_registry.can_place_at(
            None,
            Some(&self.0),
            block_accessor,
            None,
            block,
            state,
            block_pos,
            None,
            None,
        )
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        self.0.block_registry.mirror(block, state_id, mirror)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        self.0.block_registry.rotate(block, state_id, rotation)
    }

    fn spawn_mobs_for_chunk_generation(
        &self,
        cache: &mut dyn GenerationCache,
        biome: &'static Biome,
        chunk_x: i32,
        chunk_z: i32,
    ) {
        natural_spawner::spawn_mobs_for_chunk_generation(&self.0, cache, biome, chunk_x, chunk_z);
    }

    fn spawn_structure_entities(&self, entities: Vec<NbtCompound>) {
        for nbt in entities {
            let Some(id) = nbt.get_string("id") else {
                continue;
            };
            let Some(entity_type) =
                EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id))
            else {
                warn!("Unknown structure entity type: {id}");
                continue;
            };
            let entity = from_type(
                entity_type,
                Vector3::new(0.0, 0.0, 0.0),
                &self.0,
                Uuid::new_v4(),
            );
            crate::entity::load_entity_nbt(entity.as_ref(), &nbt);
            // Reading the template tag marks the entity as restored from disk, which
            // suppresses the `Mob.finalizeSpawn` work. A structure entity is not a reload:
            // `StructureTemplate.placeEntities` (`StructureTemplate.java:512-513`) calls
            // `finalizeSpawn` right before adding it, so clear the flag again.
            entity
                .get_entity()
                .restored_from_nbt
                .store(false, std::sync::atomic::Ordering::Relaxed);
            self.0.spawn_entity(entity);
        }
    }
}

struct CubicCurve {
    a: f32,
    b: f32,
    c: f32,
}

impl CubicCurve {
    fn new(v1: f32, v2: f32) -> Self {
        Self {
            a: 3.0 * v1 - 3.0 * v2 + 1.0,
            b: -6.0 * v1 + 3.0 * v2,
            c: 3.0 * v1,
        }
    }

    fn sample(&self, t: f32) -> f32 {
        ((self.a * t + self.b) * t + self.c) * t
    }

    fn sample_gradient(&self, t: f32) -> f32 {
        (3.0 * self.a * t + 2.0 * self.b) * t + self.c
    }
}

/// Calculates the celestial (sun) angle fraction in `[0.0, 1.0]`.
/// Matches vanilla 26.2 `EnvironmentAttributes.SUN_ANGLE` easing with `symmetricCubicBezier(0.362, 0.241)`.
#[must_use]
pub fn calculate_celestial_angle(time_of_day: i64) -> f32 {
    let ticks = time_of_day.rem_euclid(24000);
    let alpha = if ticks < 6000 {
        (ticks + 18000) as f32 / 24000.0
    } else {
        (ticks - 6000) as f32 / 24000.0
    };

    let x_curve = CubicCurve::new(0.362, 0.638);
    let y_curve = CubicCurve::new(0.241, 0.759);

    let mut t = alpha;
    let mut solved = false;
    for _ in 0..4 {
        let error = x_curve.sample(t) - alpha;
        if error.abs() < 1e-5 {
            solved = true;
            break;
        }
        let gradient = x_curve.sample_gradient(t);
        if gradient < 1e-5 {
            break;
        }
        t -= (error / gradient).clamp(-0.25, 0.25);
    }

    if !solved {
        let mut t0 = 0.0f32;
        let mut t1 = 1.0f32;
        for _ in 0..64 {
            if t0 >= t1 {
                break;
            }
            let error = x_curve.sample(t) - alpha;
            if error.abs() < 1e-5 {
                break;
            }
            if error < 0.0 {
                t0 = t;
            } else {
                t1 = t;
            }
            t = f32::midpoint(t1, t0);
        }
    }

    y_curve.sample(t)
}

#[cfg(test)]
mod tests {
    use pumpkin_data::{
        Block,
        block_properties::{ChestLikeProperties, ChestType, HorizontalFacing, WaterLikeProperties},
        fluid::Fluid,
    };
    use pumpkin_util::math::position::BlockPos;

    use super::{World, bedrock_block_breaking_rate, bedrock_chest_block_actor};

    #[test]
    fn liquid_block_states_preserve_source_flow_and_falling_depths() {
        // Liquid block level and fluid amount are different: all falling levels
        // resolve to amount 8, rather than wrapping through the fluid state array.
        let amounts = [8, 7, 6, 5, 4, 3, 2, 1, 8, 8, 8, 8, 8, 8, 8, 8];
        for (block, expected_fluid) in [
            (&Block::WATER, &Fluid::FLOWING_WATER),
            (&Block::LAVA, &Fluid::FLOWING_LAVA),
        ] {
            for (level, amount) in amounts.into_iter().enumerate() {
                let id = WaterLikeProperties { level: level as u8 }.to_state_id(block);
                let (fluid, state) = World::fluid_state_from_block_state(id);
                assert_eq!(fluid.id, expected_fluid.id);
                assert_eq!(state.level, amount);
                assert!((state.height - f32::from(amount) / 9.0).abs() < f32::EPSILON);
                assert_eq!(state.is_source, level == 0);
                assert_eq!(state.is_still, level == 0);
                assert_eq!(state.falling, level >= 8);
                assert!(!state.is_empty);
                assert_eq!(
                    state.block_state_id,
                    WaterLikeProperties {
                        level: level.min(8) as u8
                    }
                    .to_state_id(block)
                );
            }
        }
    }

    #[test]
    fn aquatic_and_waterlogged_blocks_contain_source_water() {
        let wet_stairs = Block::OAK_STAIRS
            .set_waterlogged(Block::OAK_STAIRS.default_state.id, true)
            .unwrap();
        for id in [
            Block::KELP.default_state.id,
            Block::KELP_PLANT.default_state.id,
            Block::SEAGRASS.default_state.id,
            Block::TALL_SEAGRASS.default_state.id,
            Block::BUBBLE_COLUMN.default_state.id,
            wet_stairs,
        ] {
            let (fluid, state) = World::fluid_state_from_block_state(id);
            assert!(fluid.matches_type(&Fluid::WATER));
            assert!(state.is_source && state.is_still && !state.is_empty && !state.falling);
            assert_eq!(state.level, 8);
            assert!((state.height - 8.0 / 9.0).abs() < f32::EPSILON);
        }

        for block in [&Block::AIR, &Block::OAK_STAIRS, &Block::WATER_CAULDRON] {
            let (fluid, state) = World::fluid_state_from_block_state(block.default_state.id);
            assert_eq!(fluid.id, Fluid::EMPTY.id);
            assert!(state.is_empty);
            assert_eq!(state.height, 0.0);
        }
    }

    use super::*;

    #[test]
    fn loaded_entities_skip_live_and_repeated_uuids() {
        let live = Uuid::from_u128(1);
        let fresh = Uuid::from_u128(2);
        let other = Uuid::from_u128(3);
        let accepted = select_new_by_uuid(
            [live],
            [
                (live, "dup-live"),
                (fresh, "a"),
                (fresh, "dup-batch"),
                (other, "b"),
            ],
        );
        assert_eq!(accepted, vec!["a", "b"]);
    }

    #[test]
    fn sky_darken_applies_weather_blending() {
        assert_eq!(
            World::sky_darken_for_time(&Dimension::OVERWORLD, 6_000, 0.0, 0.0),
            0
        );
        assert!(World::sky_darken_for_time(&Dimension::OVERWORLD, 6_000, 1.0, 0.0) > 0);
        assert!(
            World::sky_darken_for_time(&Dimension::OVERWORLD, 6_000, 1.0, 1.0)
                > World::sky_darken_for_time(&Dimension::OVERWORLD, 6_000, 1.0, 0.0)
        );
    }

    #[test]
    fn lightning_target_uses_chunk_column_surface() {
        assert_eq!(
            lightning_target_position(Vector2::new(-2, 3), 7, 11, 96),
            BlockPos::new(-25, 96, 59)
        );
    }

    #[test]
    fn lightning_traps_follow_spawn_mobs_and_rod_rules() {
        assert!(lightning_trap_allowed(true, true, false));
        assert!(!lightning_trap_allowed(false, true, false));
        assert!(!lightning_trap_allowed(true, true, true));
        assert!(!lightning_trap_allowed(true, false, false));
    }

    #[test]
    fn comparator_notifications_reach_direct_and_conductor_targets() {
        let origin = BlockPos::new(4, 64, 4);
        let direct = origin.offset(BlockDirection::East.to_offset());

        assert_eq!(
            comparator_notification_target(
                direct,
                BlockDirection::East.to_offset(),
                &Block::COMPARATOR,
                Block::COMPARATOR.default_state,
                &Block::AIR,
            ),
            Some(direct)
        );
        assert_eq!(
            comparator_notification_target(
                direct,
                BlockDirection::East.to_offset(),
                &Block::STONE,
                Block::STONE.default_state,
                &Block::COMPARATOR,
            ),
            Some(origin.offset(Vector3::new(2, 0, 0)))
        );
        assert_eq!(
            comparator_notification_target(
                direct,
                BlockDirection::East.to_offset(),
                &Block::AIR,
                Block::AIR.default_state,
                &Block::COMPARATOR,
            ),
            None
        );
    }

    #[test]
    // Empty and same-type neighbors affect flow; a different fluid does not
    // (`FlowingFluid.java:55-64, 102-104`).
    fn fluid_flow_predicate_matches_vanilla_affects_flow() {
        assert!(fluid_affects_flow(&Fluid::EMPTY, &Fluid::FLOWING_WATER));
        assert!(fluid_affects_flow(&Fluid::WATER, &Fluid::FLOWING_WATER));
        assert!(!fluid_affects_flow(&Fluid::LAVA, &Fluid::FLOWING_WATER));
    }

    #[test]
    fn removal_hook_runs_for_same_block_rail_state_changes() {
        // `LevelChunk.setBlockState` includes rail replacements even when the block identity is
        // unchanged (`LevelChunk.java:304-320`).
        assert!(block_change_needs_removal_hook(&Block::RAIL, &Block::RAIL));
        assert!(block_change_needs_removal_hook(&Block::STONE, &Block::RAIL));
        assert!(block_change_needs_removal_hook(&Block::RAIL, &Block::AIR));
        assert!(!block_change_needs_removal_hook(
            &Block::STONE,
            &Block::STONE
        ));
    }

    #[test]
    // Vanilla Level.setBlockState uses update flag 2 for client notification
    // (`Level.java:244-248`).
    fn block_listener_notifications_follow_update_flags() {
        assert!(should_notify_block_listeners(BlockFlags::NOTIFY_LISTENERS));
        assert!(should_notify_block_listeners(BlockFlags::NOTIFY_ALL));
        assert!(!should_notify_block_listeners(BlockFlags::NOTIFY_NEIGHBORS));
        assert!(!should_notify_block_listeners(BlockFlags::empty()));
    }

    #[test]
    fn chunk_tick_phases_complete_in_collection_order() {
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));

        for phase in [vec![1, 2], vec![3], vec![4, 5]] {
            let observed = observed.clone();
            run_chunk_tick_phase(phase, move |tick| {
                observed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(tick);
            });
        }

        assert_eq!(
            *observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![1, 2, 3, 4, 5]
        );
    }
    #[test]
    fn a_shapeless_block_never_stops_a_ray() {
        // The ray always starts inside a block, usually air, and that block must not
        // count as a hit or every raycast would stop where it began.
        let pos = BlockPos::new(10, 64, 10);
        let from = pumpkin_util::math::vector3::Vector3::new(10.5, 64.5, 10.5);
        let to = pumpkin_util::math::vector3::Vector3::new(20.5, 64.5, 10.5);

        assert!(
            super::World::clip_outline_shapes(Block::AIR.default_state, &pos, from, to).is_none()
        );
        assert!(
            super::World::clip_outline_shapes(Block::STONE.default_state, &pos, from, to).is_some()
        );
    }

    #[test]
    fn bedrock_block_breaking_rate_uses_progress_per_tick() {
        assert_eq!(bedrock_block_breaking_rate(0.0), 0);
        assert_eq!(bedrock_block_breaking_rate(1.0 / 30.0), 2_184);
        assert_eq!(bedrock_block_breaking_rate(1.0), 65_535);
    }

    #[test]
    fn bedrock_double_chest_block_actor_identifies_pair_and_lead() {
        let position = BlockPos::new(5, 64, 7);
        let properties = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Right,
            waterlogged: false,
        };
        let actor =
            bedrock_chest_block_actor(properties.to_state_id(&Block::CHEST), position).unwrap();

        assert_eq!(actor.get_int("pairx"), Some(4));
        assert_eq!(actor.get_int("pairz"), Some(7));
        assert_eq!(actor.get_bool("pairlead"), Some(true));
    }

    #[test]
    fn game_rules_registry() {
        use pumpkin_data::game_rules::{GameRule, GameRuleRegistry, GameRuleValue};

        let mut registry = GameRuleRegistry::default();
        match registry.get(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => assert!(!v),
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get_mut(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => *v = true,
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => assert!(v),
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => assert_eq!(*v, 3),
            GameRuleValue::Bool(_) => panic!("expected int"),
        }

        match registry.get_mut(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => *v = 20,
            GameRuleValue::Bool(_) => panic!("expected int"),
        }

        match registry.get(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => assert_eq!(*v, 20),
            GameRuleValue::Bool(_) => panic!("expected int"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn storage_chunk_uses_current_position_not_stale_chunk_pos() {
        let (_directory, world) = crate::world::test_support::test_world();
        let entity = from_type(
            &EntityType::PIG,
            Vector3::new(8.0, 64.0, 8.0),
            &world,
            Uuid::new_v4(),
        );
        assert_eq!(entity.get_entity().chunk_pos.load(), Vector2::new(0, 0));

        // Minecarts and projectiles move by storing `pos` directly, bypassing
        // `set_pos`, so `chunk_pos` stays behind. The vehicle has moved into
        // chunk (1, 0) even though `chunk_pos` still says (0, 0).
        entity.get_entity().pos.store(Vector3::new(20.0, 64.0, 8.0));
        assert_eq!(entity.get_entity().chunk_pos.load(), Vector2::new(0, 0));

        assert_eq!(World::storage_chunk(entity.as_ref()), Vector2::new(1, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn world_load_restores_game_time_from_level_dat() {
        use std::sync::{Mutex, Weak};

        use pumpkin_config::world::LevelConfig;
        use pumpkin_util::world_seed::Seed;
        use pumpkin_world::{
            dimension::into_level,
            world_info::{WorldInfoReader, WorldInfoWriter, anvil::AnvilLevelInfo},
        };

        // Acceptance test for the `World::load` wiring: a level.dat written
        // with vanilla's `Time` key must restore `world_age`, not just
        // `LevelData.game_time` (see `game_time_round_trips_through_level_dat_as_time`).
        // Reverting the `level_time.load_from(...)` call in `World::load`
        // leaves `get_world_age()` at 0 and fails this test.
        let directory = tempfile::tempdir().expect("a temporary directory");
        let mut level_data = LevelData::default(Seed(0));
        level_data.day_time = 12_345;
        level_data.game_time = 1_000_000;
        AnvilLevelInfo
            .write_world_info(&level_data, directory.path())
            .expect("a level.dat");
        let reloaded = AnvilLevelInfo
            .read_world_info(directory.path())
            .expect("the level.dat just written");
        assert_eq!(reloaded.game_time, 1_000_000);

        let world = World::load(
            into_level(
                Dimension::OVERWORLD,
                &LevelConfig::default(),
                directory.path().to_path_buf(),
                0,
            ),
            Arc::new(ArcSwap::from_pointee(reloaded)),
            Arc::new(Mutex::new(Scoreboard::default())),
            Dimension::OVERWORLD,
            crate::block::registry::default_registry(),
            Weak::new(),
        );

        assert_eq!(world.get_world_age(), 1_000_000);
        assert_eq!(world.get_time_of_day(), 12_345);
    }
}

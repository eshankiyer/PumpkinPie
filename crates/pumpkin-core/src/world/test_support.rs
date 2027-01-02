//! Worlds, servers and players for tests that need real ones.

use std::sync::{Arc, Mutex, RwLock, Weak};

use arc_swap::ArcSwap;
use pumpkin_config::{
    AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::LevelConfig,
};
use pumpkin_data::{Block, dimension::Dimension};
use pumpkin_util::{GameMode, math::vector2::Vector2, world_seed::Seed};
use pumpkin_world::{
    chunk::{ChunkData, format::LightContainer},
    dimension::into_level,
    world_info::{LevelData, WorldInfoWriter, anvil::AnvilLevelInfo},
};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use super::{World, scoreboard::Scoreboard};
use crate::{
    data::VanillaData,
    entity::player::Player,
    net::{
        ClientPlatform, GameProfile, PlayerConfig,
        java::{JavaClient, pending::PendingConnection},
        packet_limiter::PacketRateLimiter,
    },
    server::Server,
};

/// Builds an overworld in a temporary directory, which is deleted with the returned handle.
/// Needs a multi-threaded Tokio runtime.
#[must_use]
pub fn test_world() -> (TempDir, Arc<World>) {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let level = into_level(
        Dimension::OVERWORLD,
        &LevelConfig::default(),
        directory.path().to_path_buf(),
        0,
    );
    let world = Arc::new(World::load(
        level,
        Arc::new(ArcSwap::from_pointee(LevelData::default(Seed(0)))),
        Arc::new(Mutex::new(Scoreboard::default())),
        Dimension::OVERWORLD,
        crate::block::registry::default_registry(),
        Weak::new(),
    ));
    (directory, world)
}

/// Builds a server with only an overworld.
///
/// Its temporary directory is deleted with the returned handle. It listens on no port and
/// nothing ticks it. The chunks around the origin are loaded and empty above a bedrock floor:
/// sky light that reaches the void below the world never comes to rest. Needs a multi-threaded
/// Tokio runtime.
pub async fn test_server() -> (TempDir, Arc<Server>, Arc<World>) {
    let directory = tempfile::tempdir().expect("a temporary directory");
    // An initialized world skips the search for a spawn point, which would generate terrain.
    let mut level_data = LevelData::default(Seed(0));
    level_data.initialized = true;
    AnvilLevelInfo
        .write_world_info(&level_data, directory.path())
        .expect("a level.dat");

    let basic_config = BasicConfiguration {
        seed: Seed(0),
        allow_nether: false,
        allow_end: false,
        default_level_name: directory.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut advanced_config = AdvancedConfiguration::default();
    // Online mode downloads keys.
    advanced_config.networking.java.online_mode = false;
    advanced_config.networking.bedrock.online_mode = false;
    // `VanillaData::load` would write to the working directory.
    let vanilla_data = VanillaData {
        banned_ip_list: RwLock::default(),
        banned_player_list: RwLock::default(),
        operator_config: RwLock::default(),
        user_cache: RwLock::default(),
        whitelist_config: RwLock::default(),
    };
    let server = Server::new(
        basic_config,
        advanced_config,
        TelemetryConfig {
            enabled: false,
            ..Default::default()
        },
        vanilla_data,
        Vec::new(),
    )
    .await
    .expect("a new server");
    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
    for x in -1..=1 {
        for z in -1..=1 {
            let chunk = ChunkData::empty_sync(x, z);
            for block_x in 0..16 {
                for block_z in 0..16 {
                    chunk.set_block_absolute_y(
                        block_x,
                        world.dimension.min_y,
                        block_z,
                        Block::BEDROCK.default_state.id,
                    );
                }
            }
            let sections = (world.dimension.height / 16) as usize;
            let mut light = chunk.light_engine.lock().expect("a new chunk");
            light.sky_light = vec![LightContainer::new_empty(15); sections].into();
            light.block_light = vec![LightContainer::new_empty(0); sections].into();
            drop(light);
            world.level.loaded_chunks.insert(Vector2::new(x, z), chunk);
        }
    }
    (directory, server, world)
}

/// Adds a survival player with a Java client to the world, without the join sequence. The packets
/// it is sent stay in the client's queue.
pub async fn test_player(world: &Arc<World>, name: &str) -> Arc<Player> {
    let player = Arc::new(absent_player(world, name).await);
    world.add_player(&player).expect("a new player");
    player
}

/// The player of [`test_player`] before it joins the world.
pub async fn absent_player(world: &Arc<World>, name: &str) -> Player {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let address = listener.local_addr().expect("a local address");
    let (connection, _) = tokio::join!(TcpStream::connect(address), listener.accept());
    let pending = PendingConnection::new(
        connection.expect("a connection"),
        address,
        0,
        PacketRateLimiter::new(false, 0.0, 0.0),
        world.server.clone(),
    );
    let profile = GameProfile {
        id: Uuid::new_v4(),
        name: name.to_string(),
        properties: ArcSwap::from_pointee(Vec::new()),
        profile_actions: None,
    };
    let client = JavaClient::from_pending(pending, profile.clone(), PlayerConfig::default());
    Player::new(
        Arc::new(ClientPlatform::Java(client)),
        profile,
        PlayerConfig::default(),
        world,
        GameMode::Survival,
    )
}

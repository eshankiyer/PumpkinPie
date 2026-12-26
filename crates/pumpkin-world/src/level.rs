use crate::chunk::format::linear::LinearV2File;
use crate::chunk::format::pump::PumpFile;
use crate::chunk_system::{ChunkListener, ChunkLoading, GenerationSchedule, LevelChannel};
use crate::generation::generator::WorldGenerator;
use crate::lighting::DynamicLightEngine;
use crate::{
    chunk::{
        ChunkData, ChunkEntityData,
        format::anvil::AnvilChunkFile,
        io::{
            Dirtiable, FileIO, LoadedData,
            file_manager::{ChunkFileManager, LevelFileIO},
        },
        palette::has_random_ticking_fluid,
    },
    generation::get_world_gen_with_all_settings,
    tick::{OrderedTick, ScheduledTick, TickPriority},
    world::WorldPortalExt,
};
use arc_swap::ArcSwap;
use crossbeam::queue::SegQueue;
use dashmap::{DashMap, Entry};
use pumpkin_config::{chunk::ChunkConfig, lighting::LightingEngineConfig, world::LevelConfig};
use pumpkin_data::biome::Biome;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::{Block, BlockStateId, block_properties::has_random_ticks, fluid::Fluid};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{position::BlockPos, vector2::Vector2};
use pumpkin_util::world_seed::Seed;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};
// use tokio::runtime::Handle;
use tokio::{
    select,
    sync::{
        mpsc::{self, Receiver},
        oneshot,
    },
    task::JoinHandle,
};
use tokio_util::task::TaskTracker;

pub type SyncChunk = Arc<ChunkData>;
pub type SyncEntityChunk = Arc<ChunkEntityData>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadedChunkChange {
    Loaded(Vector2<i32>),
    Unloaded(Vector2<i32>),
}

pub type ChunkSaver =
    LevelFileIO<LinearV2File<ChunkData>, AnvilChunkFile<ChunkData>, PumpFile<ChunkData>>;

pub type EntitySaver = LevelFileIO<
    LinearV2File<ChunkEntityData>,
    AnvilChunkFile<ChunkEntityData>,
    PumpFile<ChunkEntityData>,
>;

/// The `Level` module provides functionality for working with chunks within or outside a Minecraft world.
///
/// Key features include:
///
/// - **Chunk Loading:** Efficiently loads chunks from disk.
/// - **Chunk Caching:** Stores accessed chunks in memory for faster access.
/// - **Chunk Generation:** Generates new chunks on-demand using a specified `WorldGenerator`.
///
/// For more details on world generation, refer to the `WorldGenerator` module.
pub struct Level {
    pub seed: Seed,
    pub world_portal: ArcSwap<Option<Arc<dyn WorldPortalExt>>>,
    pub level_folder: Arc<LevelFolder>,
    pub lighting_config: LightingEngineConfig,

    /// Counts the number of ticks that have been scheduled for this world
    schedule_tick_counts: AtomicU64,

    // Chunks that are paired with chunk watchers. When a chunk is no longer watched, it is removed
    // from the loaded chunks map and sent to the underlying ChunkIO
    pub loaded_chunks: Arc<DashMap<Vector2<i32>, SyncChunk>>,
    pub(crate) loaded_chunk_changes: Arc<SegQueue<LoadedChunkChange>>,
    loaded_entity_chunks: Arc<DashMap<Vector2<i32>, SyncEntityChunk>>,
    pub chunks_with_scheduled_ticks: Arc<dashmap::DashSet<Vector2<i32>>>,
    pub chunk_loading: Mutex<ChunkLoading>,

    /// Chunks kept loaded by `/forceload add`, independent of any player.
    /// Mutated only through `set_chunk_forced` / `clear_forced_chunks`, which keep this set and
    /// the `chunk_loading` ticket multiset in sync.
    forced_chunks: Mutex<FxHashSet<Vector2<i32>>>,

    chunk_watchers: Arc<DashMap<Vector2<i32>, usize>>,

    pub chunk_saver: Arc<ChunkSaver>,
    entity_saver: Arc<EntitySaver>,

    pub world_gen: ArcSwap<WorldGenerator>,

    /// Handles runtime lighting updates
    pub light_engine: DynamicLightEngine,

    /// Tracks tasks associated with this world instance
    tasks: TaskTracker,
    pub chunk_system_tasks: TaskTracker,
    /// Notification that interrupts tasks for shutdown
    pub cancel_token: CancellationToken,

    pub shut_down_chunk_system: AtomicBool,
    pub should_save: AtomicBool,
    pub should_unload: AtomicBool,
    /// Whether periodic autosaving is enabled. Toggled by `/save-off` and `/save-on`;
    /// a manual `/save-all` still saves while this is `false`.
    pub save_enabled: AtomicBool,
    /// Number of ticks between autosave checks. If 0, autosave is disabled.
    pub autosave_ticks: u64,

    /// See [`EntityStorage`].
    entity_chunks: Arc<Mutex<EntityChunks>>,
    /// Saves that wait for the tick to take a snapshot of the entities.
    entity_snapshot_requests: Mutex<Vec<oneshot::Sender<()>>>,

    pub level_channel: Arc<LevelChannel>,
    pub thread_tracker: Mutex<Vec<thread::JoinHandle<()>>>,
    pub chunk_listener: Arc<ChunkListener>,
}

pub struct TickData {
    pub block_ticks: Vec<OrderedTick<&'static Block>>,
    pub fluid_ticks: Vec<OrderedTick<&'static Fluid>>,
    pub random_ticks: Vec<RandomTickSample>,
}

#[derive(Clone, Copy)]
pub struct RandomTickSample {
    pub position: BlockPos,
    pub tick_block: bool,
    pub tick_fluid: bool,
}

/// Converts the `randomTickSpeed` game rule into the number of positions sampled in each
/// randomly-ticking section. This mirrors vanilla's signed loop bound: zero and negative values
/// skip random block and fluid ticking.
#[inline]
fn random_tick_samples_per_section(random_tick_speed: i64) -> usize {
    random_tick_speed.max(0) as usize
}

pub struct LevelFolder {
    pub root_folder: PathBuf,
    pub dim_folder: PathBuf,
    pub region_folder: PathBuf,
    pub entities_folder: PathBuf,
    pub poi_folder: PathBuf,
}

/// What is known about the record of an entity chunk.
enum EntityChunkState {
    /// Live entities stand in a chunk whose record was never read, so it cannot be written yet.
    /// Holds what the last snapshot found.
    Unread(Vec<NbtCompound>),
    Read {
        /// Holds the record as it has to be on disk.
        chunk: SyncEntityChunk,
        phase: EntityChunkPhase,
        /// The entities of the record that are not in the world: all that were read before the
        /// chunk goes live, and those that could not be created after that.
        dormant: Vec<NbtCompound>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntityChunkPhase {
    /// The stored entities are not in the world.
    Dormant,
    /// Someone is creating the stored entities. Holds the number of that attempt.
    Waking(u64),
    /// The stored entities were added to the world. From then on the world's entity list decides
    /// what the record holds.
    Live,
}

#[derive(Default)]
struct EntityChunks {
    states: FxHashMap<Vector2<i32>, EntityChunkState>,
    /// Chunks that are being read from disk, and by how many. What was read may be outdated by the
    /// time it arrives, so the state of these chunks is not forgotten meanwhile.
    reading: FxHashMap<Vector2<i32>, usize>,
    /// Chunks someone began to watch, until they are known to be live.
    newly_watched: FxHashSet<Vector2<i32>>,
    wake_attempts: u64,
}

/// Counts chunks as being read until it is dropped.
struct EntityChunkRead {
    entity_chunks: Arc<Mutex<EntityChunks>>,
    positions: Vec<Vector2<i32>>,
}

impl Drop for EntityChunkRead {
    fn drop(&mut self) {
        let mut chunks = self
            .entity_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pos in &self.positions {
            if let std::collections::hash_map::Entry::Occupied(mut readers) =
                chunks.reading.entry(*pos)
            {
                *readers.get_mut() -= 1;
                if *readers.get() == 0 {
                    readers.remove();
                }
            }
        }
    }
}

impl EntityChunkState {
    /// Replaces the record with the dormant entities and those found alive in the chunk.
    fn set_record(chunk: &SyncEntityChunk, dormant: &mut Vec<NbtCompound>, live: Vec<NbtCompound>) {
        if !live.is_empty() {
            // An entity that is in the world makes every stored copy of it an outdated one.
            let uuids: FxHashSet<_> = live.iter().filter_map(|nbt| nbt.get_uuid("UUID")).collect();
            dormant.retain(|nbt| {
                nbt.get_uuid("UUID")
                    .is_none_or(|uuid| !uuids.contains(&uuid))
            });
        }
        let mut record = dormant.clone();
        record.extend(live);

        let mut data = chunk
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *data != record {
            *data = record;
            chunk.mark_dirty(true);
        }
    }
}

/// Exclusive access to the bookkeeping that decides for every entity whether the world or a chunk
/// record has it.
///
/// Whoever moves entities between the two holds this over the whole step: loading a chunk,
/// unloading it and taking a snapshot for a save. Otherwise a snapshot could miss an entity that is
/// on its way, or find it twice. Nothing that can call a plugin may run meanwhile, because the
/// plugin may save the world.
///
/// A chunk's record always holds what its file should hold. A snapshot replaces the record, it never
/// adds to it.
pub struct EntityStorage<'a> {
    level: &'a Level,
    chunks: MutexGuard<'a, EntityChunks>,
}

impl EntityStorage<'_> {
    /// Whether the record of the chunk is in memory.
    #[must_use]
    pub fn is_read(&self, pos: &Vector2<i32>) -> bool {
        matches!(
            self.chunks.states.get(pos),
            Some(EntityChunkState::Read { .. })
        )
    }

    /// Takes in a chunk that was read from disk, unless a newer one is in memory already.
    fn insert(&mut self, chunk: SyncEntityChunk) {
        let pos = Vector2::new(chunk.x, chunk.z);
        let live = match self.chunks.states.remove(&pos) {
            Some(EntityChunkState::Unread(live)) => live,
            Some(read) => {
                self.chunks.states.insert(pos, read);
                return;
            }
            None => Vec::new(),
        };
        let mut dormant = chunk
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        EntityChunkState::set_record(&chunk, &mut dormant, live);
        self.chunks.states.insert(
            pos,
            EntityChunkState::Read {
                chunk,
                phase: EntityChunkPhase::Dormant,
                dormant,
            },
        );
    }

    /// Counts a chunk whose record is in memory as loaded.
    fn load(&self, pos: Vector2<i32>) -> Option<SyncEntityChunk> {
        let EntityChunkState::Read { chunk, .. } = self.chunks.states.get(&pos)? else {
            return None;
        };
        self.level.loaded_entity_chunks.insert(pos, chunk.clone());
        Some(chunk.clone())
    }

    fn is_dormant(&self, pos: Vector2<i32>) -> bool {
        matches!(
            self.chunks.states.get(&pos),
            Some(EntityChunkState::Read {
                phase: EntityChunkPhase::Dormant,
                ..
            })
        )
    }

    /// Begins to let a loaded chunk go live. Returns the stored entities the caller has to create,
    /// and the number of the attempt for [`Self::finish_waking`]. Until then the record still
    /// counts. Returns `None` if the chunk is not loaded, or if its entities are in the world or
    /// about to be.
    pub fn begin_waking(&mut self, pos: &Vector2<i32>) -> Option<(u64, Vec<NbtCompound>)> {
        if !self.level.loaded_entity_chunks.contains_key(pos) {
            return None;
        }
        self.chunks.wake_attempts += 1;
        let attempt = self.chunks.wake_attempts;
        match self.chunks.states.get_mut(pos)? {
            EntityChunkState::Read {
                phase: phase @ EntityChunkPhase::Dormant,
                dormant,
                ..
            } => {
                *phase = EntityChunkPhase::Waking(attempt);
                Some((attempt, dormant.clone()))
            }
            _ => None,
        }
    }

    /// Makes a chunk live. If this returns `true` the caller has to add the created entities to
    /// the world before it lets go of the storage. `unknown` are those that could not be created;
    /// they stay in the record, so that the next save does not erase them.
    ///
    /// Returns `false` if the chunk was unloaded meanwhile or nobody watches it any more.
    pub fn finish_waking(
        &mut self,
        pos: &Vector2<i32>,
        attempt: u64,
        unknown: Vec<NbtCompound>,
    ) -> bool {
        let wanted =
            self.level.is_chunk_watched(pos) && self.level.loaded_entity_chunks.contains_key(pos);
        let Some(EntityChunkState::Read { phase, dormant, .. }) = self.chunks.states.get_mut(pos)
        else {
            return false;
        };
        if *phase != EntityChunkPhase::Waking(attempt) {
            return false;
        }
        if wanted {
            *phase = EntityChunkPhase::Live;
            *dormant = unknown;
        } else {
            *phase = EntityChunkPhase::Dormant;
        }
        wanted
    }

    /// Replaces the records with a snapshot of all entities of the world, by the chunk they stand
    /// in. As in vanilla's `PersistentEntitySectionManager.storeChunkSections`, a live chunk
    /// without entities is stored empty, a chunk that is not live is left alone, and one that was
    /// never read is read before it is stored ([`Level::save_entity_chunks`] does that).
    pub fn store_snapshot(&mut self, mut entities: FxHashMap<Vector2<i32>, Vec<NbtCompound>>) {
        self.chunks.states.retain(|pos, state| {
            let entities = entities.remove(pos).unwrap_or_default();
            match state {
                EntityChunkState::Read { chunk, dormant, .. } => {
                    EntityChunkState::set_record(chunk, dormant, entities);
                    true
                }
                EntityChunkState::Unread(found) => {
                    *found = entities;
                    !found.is_empty()
                }
            }
        });
        for (pos, entities) in entities {
            self.chunks
                .states
                .insert(pos, EntityChunkState::Unread(entities));
        }
    }

    /// Hands the entities of a chunk, which the caller has taken out of the world, back to its
    /// record. The record has to be in memory ([`Self::is_read`]).
    pub fn store_unloaded(&mut self, pos: &Vector2<i32>, entities: Vec<NbtCompound>) {
        if let Some(EntityChunkState::Read {
            chunk,
            phase,
            dormant,
        }) = self.chunks.states.get_mut(pos)
        {
            EntityChunkState::set_record(chunk, dormant, entities);
            // This also ends an attempt to wake the chunk, which knows only the old record.
            *phase = EntityChunkPhase::Dormant;
            dormant.clone_from(
                &chunk
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
    }

    /// Drops the records nobody needs: the chunk is not loaded, no entity in the world belongs to
    /// it, and there is nothing to write.
    fn forget_unused(&mut self) {
        let loaded = &self.level.loaded_entity_chunks;
        let EntityChunks {
            states, reading, ..
        } = &mut *self.chunks;
        states.retain(|pos, state| match state {
            EntityChunkState::Unread(_) => true,
            EntityChunkState::Read {
                chunk,
                phase,
                dormant,
            } => {
                let stored = chunk
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len();
                *phase != EntityChunkPhase::Dormant
                    || chunk.is_dirty()
                    || stored != dormant.len()
                    || loaded.contains_key(pos)
                    || reading.contains_key(pos)
            }
        });
    }

    fn begin_read(&mut self, positions: Vec<Vector2<i32>>) -> EntityChunkRead {
        for pos in &positions {
            *self.chunks.reading.entry(*pos).or_default() += 1;
        }
        EntityChunkRead {
            entity_chunks: self.level.entity_chunks.clone(),
            positions,
        }
    }
}

impl Level {
    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn from_root_folder(
        level_config: &LevelConfig,
        root_folder: PathBuf,
        seed: i64,
        dimension: Dimension,
    ) -> Arc<Self> {
        let (namespace, name) = match dimension.minecraft_name.split_once(':') {
            Some((ns, n)) => (ns, n),
            None => ("minecraft", dimension.minecraft_name),
        };

        // 26.2 canonical layout: root_folder/dimensions/<namespace>/<name>
        let canonical_dim_folder = root_folder.join("dimensions").join(namespace).join(name);

        // Check if canonical 26.2 folder exists, or fall back to pre-26.2 legacy folders
        let dim_folder = if canonical_dim_folder.exists() {
            canonical_dim_folder
        } else if dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name
            && root_folder.join("region").exists()
        {
            root_folder.clone()
        } else if dimension.minecraft_name == Dimension::THE_NETHER.minecraft_name
            && root_folder.join("DIM-1").join("region").exists()
        {
            root_folder.join("DIM-1")
        } else if dimension.minecraft_name == Dimension::THE_END.minecraft_name
            && root_folder.join("DIM1").join("region").exists()
        {
            root_folder.join("DIM1")
        } else {
            canonical_dim_folder
        };

        let region_folder = dim_folder.join("region");
        let entities_folder = dim_folder.join("entities");
        let poi_folder = dim_folder.join("poi");

        let _ = std::fs::create_dir_all(&region_folder);
        let _ = std::fs::create_dir_all(&entities_folder);
        let _ = std::fs::create_dir_all(&poi_folder);

        let level_folder = Arc::new(LevelFolder {
            root_folder,
            dim_folder,
            region_folder,
            entities_folder,
            poi_folder,
        });

        let main_folder = &level_folder.root_folder;

        let mut is_flat = false;
        let mut flat_layers = Vec::new();
        let mut flat_biome = "minecraft:plains".to_string();
        let mut generator_settings_name: Option<String> = None;
        let mut biome_source: Option<crate::world_info::BiomeSource> = None;
        let mut structure_overrides: Option<Vec<String>> = None;

        if let Some(wgs) = crate::world_info::data_files::read_world_gen_settings(main_folder)
            && let Some(dim_settings) = wgs.dimensions.get(dimension.minecraft_name)
        {
            biome_source.clone_from(&dim_settings.generator.biome_source);

            if dim_settings.generator.generator_type == "minecraft:flat" {
                is_flat = true;
                let flat_settings = dim_settings
                    .generator
                    .settings
                    .as_ref()
                    .and_then(crate::world_info::GeneratorSettings::as_flat_settings)
                    .or_else(|| {
                        crate::world_info::FlatLevelGeneratorPreset::from_name("classic_flat")
                            .map(|p| p.settings)
                    });
                if let Some(flat_settings) = flat_settings {
                    flat_layers = flat_settings.to_flat_layers();
                    structure_overrides = flat_settings.structure_overrides_vec();
                    flat_biome = flat_settings.biome;
                }
            } else if let Some(crate::world_info::GeneratorSettings::Reference(s)) =
                &dim_settings.generator.settings
            {
                generator_settings_name = Some(s.clone());
            }
        }

        let dim_min_y = dimension.min_y;
        let dim_height = dimension.height;
        let seed = Seed(seed as u64);
        let world_gen: Arc<WorldGenerator> = Arc::from(get_world_gen_with_all_settings(
            seed,
            dimension,
            is_flat,
            flat_layers,
            flat_biome,
            generator_settings_name.as_deref(),
            biome_source.as_ref(),
            structure_overrides.as_deref(),
        ));

        let chunk_saver = match &level_config.chunk {
            ChunkConfig::Linear => Arc::new(ChunkSaver::Linear(ChunkFileManager::new(()))),
            ChunkConfig::Anvil(config) => {
                Arc::new(ChunkSaver::Anvil(ChunkFileManager::new(config.clone())))
            }
            ChunkConfig::Pump => Arc::new(ChunkSaver::Pump(ChunkFileManager::new(()))),
        };
        let entity_saver = match &level_config.chunk {
            ChunkConfig::Linear => Arc::new(EntitySaver::Linear(ChunkFileManager::new(()))),
            ChunkConfig::Anvil(config) => {
                Arc::new(EntitySaver::Anvil(ChunkFileManager::new(config.clone())))
            }
            ChunkConfig::Pump => Arc::new(EntitySaver::Pump(ChunkFileManager::new(()))),
        };

        let level_channel = Arc::new(LevelChannel::new());
        let thread_tracker = Mutex::new(Vec::new());
        let chunks_with_scheduled_ticks = Arc::new(dashmap::DashSet::new());
        let listener = Arc::new(ChunkListener::new(chunks_with_scheduled_ticks.clone()));

        let level_ref = Arc::new(Self {
            seed,
            world_portal: ArcSwap::new(Arc::new(None)),
            world_gen: ArcSwap::new(world_gen),
            level_folder,
            lighting_config: level_config.lighting,
            light_engine: DynamicLightEngine::new(dim_min_y, dim_min_y + dim_height),
            chunk_saver,
            entity_saver,
            schedule_tick_counts: AtomicU64::new(0),
            loaded_chunks: Arc::new(DashMap::new()),
            loaded_chunk_changes: Arc::new(SegQueue::new()),
            loaded_entity_chunks: Arc::new(DashMap::new()),
            chunks_with_scheduled_ticks,
            chunk_loading: Mutex::new(ChunkLoading::new(level_channel.clone())),
            forced_chunks: Mutex::new(FxHashSet::default()),
            chunk_watchers: Arc::new(DashMap::new()),
            tasks: TaskTracker::new(),
            chunk_system_tasks: TaskTracker::new(),
            cancel_token: CancellationToken::new(),
            shut_down_chunk_system: AtomicBool::new(false),
            should_save: AtomicBool::new(false),
            should_unload: AtomicBool::new(false),
            save_enabled: AtomicBool::new(true),
            autosave_ticks: level_config.autosave_ticks,
            entity_chunks: Arc::default(),
            entity_snapshot_requests: Mutex::default(),
            level_channel: level_channel.clone(),
            thread_tracker,
            chunk_listener: listener.clone(),
        });

        GenerationSchedule::create(
            4,
            level_ref.clone(),
            level_channel,
            listener,
            level_ref
                .thread_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut(),
        );

        level_ref
    }

    pub fn set_world_gen(&self, generator: Arc<WorldGenerator>) {
        self.world_gen.store(generator);
    }

    #[must_use]
    pub fn world_gen(&self) -> Arc<WorldGenerator> {
        self.world_gen.load_full()
    }

    /// Spawns a task associated with this world. All tasks spawned with this method are awaited
    /// when the client. This means tasks should complete in a reasonable (no looping) amount of time.
    pub fn spawn_task<F>(&self, task: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.tasks.spawn(task)
    }

    /// Stops the chunk generation and waits for all tasks of the level. After this nothing in here
    /// adds entities to the world any more.
    pub async fn stop_tasks(&self) {
        let world_id = self.level_folder.root_folder.display();
        self.cancel_token.cancel();
        self.shut_down_chunk_system.store(true, Ordering::Relaxed);
        self.level_channel.notify();

        self.tasks.close();
        self.chunk_system_tasks.close();

        let handles = {
            let mut lock = self
                .thread_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.drain(..).collect::<Vec<_>>()
        };

        let handle_count = handles.len();
        info!("Joining {} threads for {}...", handle_count, world_id);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = std::thread::Builder::new()
            .name("Thread-Joiner".into())
            .spawn(move || {
                let mut failed_count = 0;
                for handle in handles {
                    if handle.join().is_err() {
                        failed_count += 1;
                    }
                }
                let _ = tx.send(failed_count);
            });

        match timeout(Duration::from_secs(3), rx).await {
            Ok(Ok(failed_count)) => {
                if failed_count > 0 {
                    warn!(
                        "{} threads failed to join properly for {}.",
                        failed_count, world_id
                    );
                }
            }
            Ok(Err(_)) => {
                warn!("Thread join task panicked for {}.", world_id);
            }
            Err(_) => {
                warn!("Timed out waiting for threads to join for {}.", world_id);
            }
        }

        self.tasks.wait().await;
        self.chunk_system_tasks.wait().await;
    }

    pub async fn shutdown(&self) {
        let world_id = self.level_folder.root_folder.display();
        info!("Saving level ({})...", world_id);
        self.stop_tasks().await;

        info!("Flushing chunk data to disk for {}...", world_id);
        self.chunk_saver.block_and_await_ongoing_tasks().await;
        // Only what an earlier write could not put on disk is still pending here.
        if let Err(error) = self.chunk_saver.flush_all().await {
            error!("Failed writing chunks to disk: {error}");
        }
        info!("Flushing entity data to disk for {}...", world_id);
        self.entity_saver.block_and_await_ongoing_tasks().await;

        self.save_entity_chunks().await;
        self.loaded_entity_chunks.clear();

        // TODO: I think the chunk_saver should be at the server level
        self.entity_saver.clear_watched_chunks().await;
    }

    pub fn loaded_chunk_count(&self) -> usize {
        self.loaded_chunks.len()
    }

    pub fn list_cached(&self) {
        for entry in self.loaded_chunks.iter() {
            debug!("In map: {:?}", entry.key());
        }
    }

    /// Marks chunks as "watched" by a unique player. When no players are watching a chunk,
    /// it is removed from memory. Should only be called on chunks the player was not watching
    /// before
    pub async fn mark_chunks_as_newly_watched(&self, chunks: &[Vector2<i32>]) {
        for chunk in chunks {
            self.chunk_watchers
                .entry(*chunk)
                .and_modify(|count| *count = count.saturating_add(1))
                .or_insert(1);
        }

        // Only after they count as watched: see `sleeping_entity_chunks`.
        self.entity_storage()
            .chunks
            .newly_watched
            .extend(chunks.iter().copied());

        self.entity_saver
            .watch_chunks(&self.level_folder, chunks)
            .await;
    }

    /// Marks chunks no longer "watched" by a unique player. When no players are watching a chunk,
    /// it is removed from memory. Should only be called on chunks the player was watching before
    pub async fn mark_chunks_as_not_watched(
        &self,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) -> Vec<Vector2<i32>> {
        let mut chunks_to_clean = Vec::new();
        let chunks_vec: Vec<Vector2<i32>> = chunks.into_iter().map(|c| *c.borrow()).collect();

        for chunk in &chunks_vec {
            if let Entry::Occupied(mut entry) = self.chunk_watchers.entry(*chunk) {
                *entry.get_mut() = entry.get().saturating_sub(1);
                if *entry.get() == 0 {
                    entry.remove();
                    chunks_to_clean.push(*chunk);
                }
            }
        }

        self.entity_saver
            .unwatch_chunks(&self.level_folder, &chunks_vec)
            .await;
        chunks_to_clean
    }

    /// Returns whether the chunk should be removed from memory
    #[inline]
    pub async fn mark_chunk_as_not_watched(&self, chunk: Vector2<i32>) -> bool {
        !self.mark_chunks_as_not_watched([chunk]).await.is_empty()
    }

    /// Drops chunks nobody watches from memory and writes what changed in them. The caller has taken
    /// their entities out of the world before; a chunk that is still live is left for the next call.
    pub fn clean_entity_chunks(
        self: &Arc<Self>,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) {
        let mut storage = self.entity_storage();
        let mut chunks_to_write = Vec::new();
        for pos in chunks {
            let pos = pos.borrow();
            if self.is_chunk_watched(pos) || !storage.is_dormant(*pos) {
                continue;
            }
            self.loaded_entity_chunks.remove(pos);
            if let Some(EntityChunkState::Read { chunk, .. }) = storage.chunks.states.get(pos)
                && chunk.is_dirty()
            {
                chunks_to_write.push((*pos, chunk.clone()));
            }
        }
        // The chunks to write stay in memory until they are written. Someone who comes back
        // earlier must not get the old record from disk.
        storage.forget_unused();
        drop(storage);

        if chunks_to_write.is_empty() {
            return;
        }

        let level = self.clone();
        self.spawn_task(async move {
            debug!("Writing {} entity chunks to disk", chunks_to_write.len());
            level.write_entity_chunks(chunks_to_write).await;
            level.entity_storage().forget_unused();
        });
    }

    pub fn entity_storage(&self) -> EntityStorage<'_> {
        EntityStorage {
            level: self,
            chunks: self
                .entity_chunks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }

    /// Asks the tick for a snapshot of the entities. The receiver resolves once it is taken.
    pub fn request_entity_snapshot(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        self.entity_snapshot_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(sender);
        receiver
    }

    /// The requests that are still waited for. The tick answers them after it took the snapshot.
    pub fn take_entity_snapshot_requests(&self) -> Vec<oneshot::Sender<()>> {
        let mut requests = std::mem::take(
            &mut *self
                .entity_snapshot_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        requests.retain(|request| !request.is_closed());
        requests
    }

    /// Reads the records of chunks that are not in memory, without loading the chunks.
    ///
    /// One that cannot be read stays unread, so nothing overwrites what is on disk. Vanilla does the
    /// same: such a chunk stays `PENDING`, which `storeChunkSections` never stores.
    pub async fn read_entity_chunks(&self, chunks: &[Vector2<i32>]) {
        if chunks.is_empty() {
            return;
        }
        let _reading = self.entity_storage().begin_read(chunks.to_vec());
        self.fetch_entity_chunks(chunks).await;
    }

    /// The caller has to hold an [`EntityChunkRead`] for the chunks.
    async fn fetch_entity_chunks(&self, chunks: &[Vector2<i32>]) {
        let (sender, mut receiver) = mpsc::channel(chunks.len().max(1));
        self.entity_saver
            .fetch_chunks(&self.level_folder, chunks, sender)
            .await;

        while let Some(data) = receiver.recv().await {
            let chunk = match data {
                LoadedData::Loaded(chunk) => chunk,
                LoadedData::Missing(pos) => Self::empty_entity_chunk(pos),
                LoadedData::Error((pos, error)) => {
                    // An unreadable file answers for one of its chunks only.
                    error!("Failed to read entity chunk {pos:?}: {error}");
                    continue;
                }
            };
            self.entity_storage().insert(chunk);
        }
    }

    /// Watched chunks that did not go live. The tick has to wake them.
    ///
    /// Who loads a chunk for a player wakes it, too. But watching, unloading and loading run in
    /// separate tasks. The chunk may not count as watched yet when it arrives, or an unload that
    /// began before the player came back may finish after that.
    pub fn sleeping_entity_chunks(self: &Arc<Self>) -> Vec<Vector2<i32>> {
        let mut storage = self.entity_storage();
        if storage.chunks.newly_watched.is_empty() {
            return Vec::new();
        }
        let mut loaded = Vec::new();
        let mut missing = Vec::new();
        for pos in std::mem::take(&mut storage.chunks.newly_watched) {
            if !self.is_chunk_watched(&pos) {
                continue;
            }
            let phase = match storage.chunks.states.get(&pos) {
                Some(EntityChunkState::Read { phase, .. }) => Some(*phase),
                _ => None,
            };
            match phase {
                Some(EntityChunkPhase::Live) => {}
                Some(EntityChunkPhase::Dormant) => {
                    storage.load(pos);
                    loaded.push(pos);
                }
                Some(EntityChunkPhase::Waking(_)) => {
                    storage.chunks.newly_watched.insert(pos);
                }
                None if storage.chunks.reading.contains_key(&pos) => {
                    storage.chunks.newly_watched.insert(pos);
                }
                None => missing.push(pos),
            }
        }
        if !missing.is_empty() {
            let reading = storage.begin_read(missing);
            let level = self.clone();
            self.spawn_task(async move {
                level.fetch_entity_chunks(&reading.positions).await;
                // Those that cannot be read are given up until someone watches them again.
                let mut storage = level.entity_storage();
                for pos in &reading.positions {
                    if storage.is_read(pos) {
                        storage.chunks.newly_watched.insert(*pos);
                    }
                }
                // `reading` locks the storage when it is dropped.
                drop(storage);
            });
        }
        loaded
    }

    /// Writes the records the last snapshot changed. Unlike the writes on unload these do not wait
    /// for the region to be left: when this returns, they are on disk.
    pub async fn save_entity_chunks(&self) {
        let unread: Vec<_> = self
            .entity_storage()
            .chunks
            .states
            .iter()
            .filter(|(_, state)| matches!(state, EntityChunkState::Unread(_)))
            .map(|(pos, _)| *pos)
            .collect();
        self.read_entity_chunks(&unread).await;

        let changed: Vec<_> = self
            .entity_storage()
            .chunks
            .states
            .iter()
            .filter_map(|(pos, state)| match state {
                EntityChunkState::Read { chunk, .. } if chunk.is_dirty() => {
                    Some((*pos, chunk.clone()))
                }
                _ => None,
            })
            .collect();
        debug!("Saving {} entity chunks", changed.len());
        self.write_entity_chunks(changed).await;
        if let Err(error) = self.entity_saver.flush_all().await {
            error!("Failed writing entity chunks to disk: {error}");
        }
        self.entity_storage().forget_unused();
    }

    fn empty_entity_chunk(pos: Vector2<i32>) -> SyncEntityChunk {
        Arc::new(ChunkEntityData {
            x: pos.x,
            z: pos.y,
            data: Mutex::new(Vec::new()),
            dirty: AtomicBool::new(false),
        })
    }

    /// Collects the ticks due for active chunks using a snapshot of the world's random-tick rule.
    ///
    /// The caller owns the game-rule snapshot so this crate stays independent from the server's
    /// atomic world-info store. Negative values intentionally produce no samples, as vanilla's
    /// `for (int i = 0; i < tickSpeed; i++)` loop does.
    pub fn get_tick_data(
        &self,
        active_chunks: &FxHashSet<Vector2<i32>>,
        random_tick_speed: i64,
        current_tick: i64,
    ) -> TickData {
        let random_tick_samples_per_section = random_tick_samples_per_section(random_tick_speed);
        let mut ticks = TickData {
            block_ticks: Vec::new(),
            fluid_ticks: Vec::new(),
            // This is only a small initial allocation: a sampled block may not actually tick,
            // and an arbitrarily large game-rule value must not cause eager allocation.
            random_ticks: Vec::with_capacity(active_chunks.len() * 3),
        };

        // 1. Process active chunks (random ticks, block entities)
        for pos in active_chunks {
            if let Some(chunk) = self.loaded_chunks.get(pos) {
                let chunk = chunk.value();
                // Vanilla `ServerLevel.startTickingChunk` (`ServerLevel.java:1749-1751`) calls
                // `LevelChunk.unpackTicks` before the first scheduled tick at this game time.
                chunk.block_ticks.unpack(current_tick);
                chunk.fluid_ticks.unpack(current_tick);
                let chunk_x_base = chunk.x * 16;
                let chunk_z_base = chunk.z * 16;
                let section_count = chunk.section.section_count();

                // Use the bitmask to skip sections
                let mask = chunk.section.randomly_ticking_mask.load(Ordering::Relaxed);
                if mask != 0 {
                    let sections = chunk
                        .section
                        .block_sections
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let min_y = chunk.section.min_y;

                    for i in 0..section_count {
                        if (mask & (1 << i)) == 0 {
                            continue;
                        }
                        let y_base = min_y + (i as i32 * 16);
                        for _ in 0..random_tick_samples_per_section {
                            let r = rand::random::<u32>();
                            let x_offset = (r & 0xF) as usize;
                            let z_offset = (r >> 8 & 0xF) as usize;
                            let y_in_section = ((r >> 4) & 0xF) as usize;

                            let block_state_id = sections[i].get(x_offset, y_in_section, z_offset);
                            let tick_block = has_random_ticks(block_state_id);
                            let tick_fluid = has_random_ticking_fluid(block_state_id);
                            if tick_block || tick_fluid {
                                ticks.random_ticks.push(RandomTickSample {
                                    position: BlockPos::new(
                                        chunk_x_base + x_offset as i32,
                                        y_base + y_in_section as i32,
                                        chunk_z_base + z_offset as i32,
                                    ),
                                    tick_block,
                                    tick_fluid,
                                });
                            }
                        }
                    }
                }
            }
        }

        // 2. Process chunks with scheduled ticks
        // We collect keys first to avoid holding DashSet shard lock while accessing loaded_chunks (deadlock risk)
        let scheduled_chunk_pos: Vec<_> = self
            .chunks_with_scheduled_ticks
            .iter()
            .map(|p| *p)
            .collect();
        for pos in scheduled_chunk_pos {
            if let Some(chunk) = self.loaded_chunks.get(&pos) {
                let chunk = chunk.value();
                // Vanilla `ServerLevel.startTickingChunk` (`ServerLevel.java:1749-1751`) must
                // also initialize a chunk that enters the scheduled-tick set before it enters
                // the active random-tick set.
                chunk.block_ticks.unpack(current_tick);
                chunk.fluid_ticks.unpack(current_tick);
                ticks.block_ticks.append(&mut chunk.block_ticks.step_tick());
                ticks.fluid_ticks.append(&mut chunk.fluid_ticks.step_tick());

                // Remove from set if it no longer has ticks
                if !chunk.block_ticks.has_ticks() && !chunk.fluid_ticks.has_ticks() {
                    self.chunks_with_scheduled_ticks.remove(&pos);
                }
            } else {
                self.chunks_with_scheduled_ticks.remove(&pos); // Chunk unloaded
            }
        }

        ticks.block_ticks.sort_unstable();
        ticks.fluid_ticks.sort_unstable();

        ticks
    }

    pub fn clean_entity_chunk(self: &Arc<Self>, chunk: &Vector2<i32>) {
        self.clean_entity_chunks([*chunk]);
    }

    pub fn is_chunk_watched(&self, chunk: &Vector2<i32>) -> bool {
        self.chunk_watchers.get(chunk).is_some()
    }

    pub fn clean_memory(self: &Arc<Self>) -> Vec<Vector2<i32>> {
        self.chunk_watchers.retain(|_, watcher| *watcher != 0);

        let entity_chunks_to_remove: Vec<_> = self
            .loaded_entity_chunks
            .iter()
            .filter(|entry| !self.chunk_watchers.contains_key(entry.key()))
            .map(|entry| *entry.key())
            .collect();

        // We do not clean them here because we want the caller to save any active entities in them first.

        // if the difference is too big, we can shrink the loaded chunks
        // (1024 chunks is the equivalent to a 32x32 chunks area)
        if self.chunk_watchers.capacity() - self.chunk_watchers.len() >= 4096 {
            self.chunk_watchers.shrink_to_fit();
        }

        if self.loaded_chunks.capacity() - self.loaded_chunks.len() >= 4096 {
            self.loaded_chunks.shrink_to_fit();
        }

        if self.loaded_entity_chunks.capacity() - self.loaded_entity_chunks.len() >= 4096 {
            self.loaded_entity_chunks.shrink_to_fit();
        }
        entity_chunks_to_remove
    }

    /// Load level held by a `/forceload`ed chunk.
    ///
    /// Vanilla gives forced chunks a ticket with load level 31 (minecraft.wiki, Commands/forceload:
    /// "Forced chunks get load ticket with load level of 31, the same level as the ticket caused by
    /// a player, which means that the said chunks process all aspects of the game"). Vanilla's full
    /// level is 33, so that is two levels below full, i.e. the entity-ticking level. Pumpkin's
    /// scale is offset: `ChunkLoading::FULL_CHUNK_LEVEL` is 43, so the same "two below full" is
    /// expressed here through Pumpkin's own helper rather than by copying the literal 31.
    pub const FORCED_CHUNK_LEVEL: i8 = ChunkLoading::get_level_from_simulation_distance(2);

    /// Adds or removes a `/forceload` ticket for `pos`.
    ///
    /// Returns `true` if the forced set actually changed. The ticket is only issued/dropped on a
    /// real change, because `ChunkLoading::ticket` is a multiset: issuing two tickets for one
    /// `forceload add` would leave the chunk pinned after `forceload remove`.
    #[allow(clippy::unwrap_used)]
    pub fn set_chunk_forced(&self, pos: Vector2<i32>, forced: bool) -> bool {
        let changed = {
            let mut set = self.forced_chunks.lock().unwrap();
            if forced {
                set.insert(pos)
            } else {
                set.remove(&pos)
            }
        };
        if changed {
            let mut lock = self.chunk_loading.lock().unwrap();
            if forced {
                lock.add_ticket(pos, Self::FORCED_CHUNK_LEVEL);
            } else {
                lock.remove_ticket(pos, Self::FORCED_CHUNK_LEVEL);
            }
            lock.send_change();
        }
        changed
    }

    /// Drops every `/forceload` ticket. Returns the number of chunks that were forced.
    #[allow(clippy::unwrap_used)]
    pub fn clear_forced_chunks(&self) -> usize {
        let removed: Vec<_> = {
            let mut set = self.forced_chunks.lock().unwrap();
            set.drain().collect()
        };
        if !removed.is_empty() {
            let mut lock = self.chunk_loading.lock().unwrap();
            for pos in &removed {
                lock.remove_ticket(*pos, Self::FORCED_CHUNK_LEVEL);
            }
            lock.send_change();
        }
        removed.len()
    }

    #[must_use]
    #[allow(clippy::unwrap_used)]
    pub fn is_chunk_forced(&self, pos: &Vector2<i32>) -> bool {
        self.forced_chunks.lock().unwrap().contains(pos)
    }

    #[allow(clippy::unwrap_used)]
    #[must_use]
    pub fn forced_chunks(&self) -> Vec<Vector2<i32>> {
        self.forced_chunks.lock().unwrap().iter().copied().collect()
    }

    /// Allocation-free variant of `forced_chunks` for the per-tick active-chunk sweep.
    #[allow(clippy::unwrap_used)]
    pub fn extend_with_forced_chunks(&self, out: &mut FxHashSet<Vector2<i32>>) {
        out.extend(self.forced_chunks.lock().unwrap().iter().copied());
    }

    pub async fn get_or_fetch_chunk<R, F: Fn(&SyncChunk) -> R>(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        f: F,
    ) -> R {
        // Check if already in memory
        if let Some(res) = self.read_chunk_sync(&pos, &f) {
            return res;
        }
        let chunk = self.fetch_chunk(pos).await;
        if self.loaded_chunks.insert(pos, chunk.clone()).is_none() {
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Loaded(pos));
        }
        f(&chunk)
    }

    pub fn loaded_chunk_changes(&self) -> impl Iterator<Item = LoadedChunkChange> + '_ {
        std::iter::from_fn(|| self.loaded_chunk_changes.pop())
    }

    async fn fetch_chunk(self: &Arc<Self>, pos: Vector2<i32>) -> SyncChunk {
        let recv = self.chunk_listener.add_single_chunk_listener(pos);

        {
            let mut lock = self
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.add_ticket(pos, ChunkLoading::FULL_CHUNK_LEVEL);
            lock.send_change();
        };

        let chunk = recv
            .await
            .unwrap_or_else(|_| ChunkData::empty_sync(pos.x, pos.y));

        {
            let mut lock = self
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.remove_ticket(pos, ChunkLoading::FULL_CHUNK_LEVEL);
            lock.send_change();
        };

        chunk
    }

    /// Loads entity chunks. The receiver gets each position once its chunk is loaded. Chunks that
    /// cannot be read are left out.
    pub fn receive_entity_chunks(
        self: &Arc<Self>,
        chunks: Vec<Vector2<i32>>,
    ) -> Receiver<Vector2<i32>> {
        let (sender, receiver) = mpsc::channel(64);
        let (in_memory, reading) = {
            let mut storage = self.entity_storage();
            let (in_memory, to_read): (Vec<_>, Vec<_>) = chunks
                .into_iter()
                .partition(|pos| storage.load(*pos).is_some());
            (in_memory, storage.begin_read(to_read))
        };
        let level = self.clone();

        self.spawn_task(async move {
            let cancel_notifier = level.cancel_token.cancelled();

            let fetch_task = async {
                for pos in in_memory {
                    let _ = sender.send(pos).await;
                }
                if reading.positions.is_empty() {
                    return;
                }
                level.fetch_entity_chunks(&reading.positions).await;
                let loaded: Vec<_> = {
                    let storage = level.entity_storage();
                    let positions = reading.positions.iter().copied();
                    positions
                        .filter(|pos| storage.load(*pos).is_some())
                        .collect()
                };
                for pos in loaded {
                    let _ = sender.send(pos).await;
                }
            };

            select! {
                () = cancel_notifier => {},
                () = fetch_task => {}
            }
        });

        receiver
    }

    pub async fn get_entity_chunk(self: &Arc<Self>, pos: Vector2<i32>) -> SyncEntityChunk {
        let loaded = self.entity_storage().load(pos);
        if let Some(chunk) = loaded {
            return chunk;
        }
        self.read_entity_chunks(&[pos]).await;
        // One that cannot be read looks empty, but it does not count as read.
        let loaded = self.entity_storage().load(pos);
        loaded.unwrap_or_else(|| Self::empty_entity_chunk(pos))
    }

    pub fn get_block_state(&self, position: &BlockPos) -> BlockStateId {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        let id = self
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                chunk.section.get_block_absolute_y(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                )
            })
            .flatten();

        id.unwrap_or(Block::VOID_AIR.default_state.id)
    }

    pub fn set_block_state(
        &self,
        position: &BlockPos,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.read_chunk_sync(&chunk_coordinate, |chunk| {
            let replaced_block_state_id = chunk.set_block_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
                block_state_id,
            );
            if replaced_block_state_id != block_state_id {
                chunk.mark_dirty(true);
            }
            replaced_block_state_id
        })
        .unwrap_or(Block::VOID_AIR.default_state.id)
    }

    pub async fn write_chunks(&self, chunks_to_write: Vec<(Vector2<i32>, SyncChunk)>) {
        if chunks_to_write.is_empty() {
            return;
        }

        let chunk_saver = self.chunk_saver.clone();
        let level_folder = self.level_folder.clone();

        trace!("Sending chunks to ChunkIO {:}", chunks_to_write.len());
        if let Err(error) = chunk_saver
            .save_chunks(&level_folder, chunks_to_write)
            .await
        {
            error!("Failed writing Chunk to disk {error}");
        }
    }

    pub async fn write_entity_chunks(&self, chunks_to_write: Vec<(Vector2<i32>, SyncEntityChunk)>) {
        if chunks_to_write.is_empty() {
            return;
        }

        let chunk_saver = self.entity_saver.clone();
        let level_folder = self.level_folder.clone();

        trace!("Sending chunks to ChunkIO {:}", chunks_to_write.len());
        if let Err(error) = chunk_saver
            .save_chunks(&level_folder, chunks_to_write)
            .await
        {
            error!("Failed writing Chunk to disk {error}");
        }
    }

    pub fn is_chunk_loaded(&self, coordinates: &Vector2<i32>) -> bool {
        self.loaded_chunks.contains_key(coordinates)
    }

    pub fn read_chunk_sync<R, F: Fn(&SyncChunk) -> R>(
        &self,
        coordinates: &Vector2<i32>,
        f: F,
    ) -> Option<R> {
        self.loaded_chunks.get(coordinates).map(|x| f(x.value()))
    }

    pub fn read_entity_chunk_sync<R, F: Fn(&SyncEntityChunk) -> R>(
        &self,
        coordinates: &Vector2<i32>,
        f: F,
    ) -> Option<R> {
        self.loaded_entity_chunks
            .get(coordinates)
            .map(|x| f(x.value()))
    }

    /// Resolves an optional biome id into a biome. The id is missing when the chunk is
    /// not loaded or when the chunk carries no biome entry for that y; either way this
    /// returns `None` rather than substituting an id.
    ///
    /// Substituting id 0 is not neutral: `Biome::from_id(0)` is `BADLANDS`, a real
    /// Overworld biome whose monster spawn table includes `minecraft:slime`
    /// (see `Biome::BADLANDS` in `pumpkin-data/src/generated/biome.rs`), so a failed
    /// lookup used to make Overworld mobs legal spawns anywhere, the Nether included.
    fn resolve_rough_biome(id: Option<u8>) -> Option<&'static Biome> {
        Biome::from_id(id?)
    }

    /// Returns the biome at `position`, or `None` if it cannot be resolved (chunk not
    /// loaded, or no biome data for that y). Callers decide what a failed lookup means
    /// for them; there is no vanilla-correct "default biome" to fall back to.
    pub fn get_rough_biome(&self, position: &BlockPos) -> Option<&'static Biome> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        let id = self.read_chunk_sync(&chunk_coordinate, |chunk| {
            chunk.section.get_rough_biome_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )
        });
        Self::resolve_rough_biome(id.flatten())
    }

    pub fn get_entity_chunk_sync(&self, pos: &Vector2<i32>) -> Option<SyncEntityChunk> {
        self.loaded_entity_chunks
            .get(pos)
            .map(|x| x.value().clone())
    }

    pub async fn get_or_fetch_entity_chunk<R, F: Fn(&SyncEntityChunk) -> R>(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        f: F,
    ) -> R {
        if let Some(res) = self.read_entity_chunk_sync(&pos, &f) {
            return res;
        }
        let chunk = self.get_entity_chunk(pos).await;
        f(&chunk)
    }

    pub fn try_get_entity_chunk(
        &self,
        coordinates: Vector2<i32>,
    ) -> Option<dashmap::mapref::one::Ref<'_, Vector2<i32>, Arc<ChunkEntityData>>> {
        self.loaded_entity_chunks.try_get(&coordinates).try_unwrap()
    }

    pub fn schedule_block_tick(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        self.schedule_block_tick_long(block, block_pos, i64::from(delay), priority);
    }

    /// Same as [`Self::schedule_block_tick`], but for delays that do not fit in a `u8`. Vanilla
    /// stores a scheduled tick's delay as a signed int, and blocks such as frogspawn
    /// (3600-12000 ticks) and the dried ghast (5000) depend on that range.
    pub fn schedule_block_tick_long(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: i64,
        priority: TickPriority,
    ) {
        let tick_order = self.schedule_tick_counts.fetch_add(1, Ordering::Relaxed);
        let scheduled_tick = ScheduledTick {
            delay,
            position: block_pos,
            priority,
            // SAFETY: `block` is a valid reference that outlives this function call for scheduling.
            value: unsafe { &*std::ptr::from_ref::<Block>(block) },
        };

        let chunk_pos = block_pos.chunk_position();
        if self
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.block_ticks.schedule_tick(&scheduled_tick, tick_order);
            })
            .is_some()
        {
            self.chunks_with_scheduled_ticks.insert(chunk_pos);
        }
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &Fluid,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        let tick_order = self.schedule_tick_counts.fetch_add(1, Ordering::Relaxed);
        let scheduled_tick = ScheduledTick {
            delay: i64::from(delay),
            position: block_pos,
            priority,
            // SAFETY: `fluid` is a valid reference that outlives this function call for scheduling.
            value: unsafe { &*std::ptr::from_ref::<Fluid>(fluid) },
        };

        let chunk_pos = block_pos.chunk_position();
        if self
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.fluid_ticks.schedule_tick(&scheduled_tick, tick_order);
            })
            .is_some()
        {
            self.chunks_with_scheduled_ticks.insert(chunk_pos);
        }
    }

    pub fn is_block_tick_scheduled(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.read_chunk_sync(&block_pos.chunk_position(), |chunk| {
            chunk.block_ticks.is_scheduled(*block_pos, block)
        })
        .unwrap_or(false)
    }

    pub fn is_fluid_tick_scheduled(&self, block_pos: &BlockPos, fluid: &Fluid) -> bool {
        self.read_chunk_sync(&block_pos.chunk_position(), |chunk| {
            chunk.fluid_ticks.is_scheduled(*block_pos, fluid)
        })
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::random_tick_samples_per_section;

    #[test]
    fn zero_random_tick_speed_disables_section_sampling() {
        assert_eq!(random_tick_samples_per_section(0), 0);
    }

    #[test]
    fn configured_random_tick_speed_controls_section_sampling_count() {
        assert_eq!(random_tick_samples_per_section(1), 1);
        assert_eq!(random_tick_samples_per_section(8), 8);
    }

    #[test]
    fn negative_random_tick_speed_disables_section_sampling() {
        assert_eq!(random_tick_samples_per_section(-1), 0);
    }

    /// A biome lookup that fails must not resolve to a real, spawnable biome.
    ///
    /// The previous `unwrap_or(0)` turned both failure modes (chunk not loaded, and
    /// chunk loaded but no biome entry for that y) into `Biome::from_id(0)` ==
    /// `BADLANDS`, whose generated `spawners.monster` table lists `minecraft:slime`
    /// (`pumpkin-data/src/generated/biome.rs`). Natural spawning then treated an
    /// unresolvable position as badlands and let Overworld monsters spawn there.
    #[test]
    fn failed_biome_lookup_does_not_resolve_to_a_spawnable_biome() {
        use pumpkin_data::biome::Biome;

        // Guard the premise: id 0 really is BADLANDS and it really lists slime.
        let zero = Biome::from_id(0).expect("biome id 0 exists");
        assert_eq!(zero.registry_id, "badlands");
        assert!(
            zero.spawners
                .monster
                .iter()
                .any(|s| s.r#type == "minecraft:slime"),
            "premise changed: badlands no longer lists slime"
        );

        // Both failure modes reach the resolver as a missing id: the chunk not being
        // loaded (outer `None` from `read_chunk_sync`) and the chunk carrying no biome
        // entry for that y (inner `None`), which `get_rough_biome` flattens together.
        let chunk_not_loaded: Option<Option<u8>> = None;
        let no_biome_entry: Option<Option<u8>> = Some(None);
        assert!(Level::resolve_rough_biome(chunk_not_loaded.flatten()).is_none());
        assert!(Level::resolve_rough_biome(no_biome_entry.flatten()).is_none());
        // A resolvable id still resolves.
        assert_eq!(
            Level::resolve_rough_biome(Some(0)).map(|b| b.registry_id),
            Some("badlands")
        );
    }

    use super::Level;
    use crate::chunk_system::StagedChunkEnum;
    use pumpkin_config::world::LevelConfig;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::math::vector2::Vector2;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;

    /// Minimal `WorldPortalExt` so the generation workers can run without the `pumpkin` crate.
    struct TestPortal;

    impl crate::world::WorldPortalExt for TestPortal {
        fn can_place_at(
            &self,
            _block: &pumpkin_data::Block,
            _state: &pumpkin_data::BlockState,
            _block_accessor: &dyn crate::world::BlockAccessor,
            _block_pos: &pumpkin_util::math::position::BlockPos,
        ) -> bool {
            true
        }

        fn mirror(
            &self,
            block: &pumpkin_data::Block,
            state_id: pumpkin_data::BlockStateId,
            mirror: pumpkin_data::Mirror,
        ) -> &'static pumpkin_data::BlockState {
            block.mirror(state_id, mirror)
        }

        fn rotate(
            &self,
            block: &pumpkin_data::Block,
            state_id: pumpkin_data::BlockStateId,
            rotation: pumpkin_data::Rotation,
        ) -> &'static pumpkin_data::BlockState {
            block.rotate(state_id, rotation)
        }

        fn spawn_mobs_for_chunk_generation(
            &self,
            _cache: &mut dyn crate::generation::proto_chunk::GenerationCache,
            _biome: &'static pumpkin_data::biome::Biome,
            _chunk_x: i32,
            _chunk_z: i32,
        ) {
        }
    }

    fn test_level(temp: &tempfile::TempDir) -> Arc<Level> {
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            temp.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        level.world_portal.store(Arc::new(Some(
            Arc::new(TestPortal) as Arc<dyn crate::world::WorldPortalExt>
        )));
        level
    }

    /// The forced-chunk level must map to the fully-loaded chunk stage, otherwise a forceloaded
    /// chunk would stop short of `Full` and still not be in `loaded_chunks`.
    #[test]
    fn forced_chunk_level_maps_to_full_stage() {
        assert_eq!(
            StagedChunkEnum::level_to_stage(Level::FORCED_CHUNK_LEVEL),
            StagedChunkEnum::Full
        );
    }

    /// `ChunkLoading::ticket` is a multiset, so a repeated `forceload add` must not stack tickets:
    /// one `forceload remove` has to fully release the chunk.
    #[tokio::test]
    async fn forced_chunk_tickets_do_not_stack() {
        let temp = tempfile::TempDir::new().unwrap();
        let level = test_level(&temp);
        let pos = Vector2::new(4, 4);

        assert!(level.set_chunk_forced(pos, true));
        assert!(
            !level.set_chunk_forced(pos, true),
            "second add must be a no-op"
        );
        assert_eq!(
            level.chunk_loading.lock().unwrap().ticket.get(&pos),
            Some(&vec![Level::FORCED_CHUNK_LEVEL])
        );

        assert!(level.set_chunk_forced(pos, false));
        assert!(!level.is_chunk_forced(&pos));
        assert!(
            !level
                .chunk_loading
                .lock()
                .unwrap()
                .ticket
                .contains_key(&pos),
            "a single remove must drop the ticket"
        );

        level.shutdown().await;
    }

    /// Regression test for `/forceload add` reporting success while the chunk never loads.
    ///
    /// This drives the real chunk scheduler with no players and no watchers, and asserts the
    /// target chunk actually reaches `Level::loaded_chunks` - which is exactly what
    /// `BlockPosArgumentType::get_loaded_block_pos` checks before running `/setblock`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn forceload_ticket_loads_the_chunk_with_no_players() {
        let temp = tempfile::TempDir::new().unwrap();
        let level = test_level(&temp);
        let pos = Vector2::new(0, 0);

        assert!(
            !level.is_chunk_loaded(&pos),
            "chunk must not be loaded before the forceload"
        );

        assert!(level.set_chunk_forced(pos, true));
        assert_eq!(
            level.chunk_loading.lock().unwrap().pos_level.get(&pos),
            Some(&Level::FORCED_CHUNK_LEVEL),
            "forceload must raise the chunk's load level"
        );

        let loaded = tokio::time::timeout(Duration::from_mins(3), async {
            while !level.is_chunk_loaded(&pos) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok();

        assert!(
            loaded,
            "forceloaded chunk never reached the loaded state; /setblock would still report \
             argument.pos.unloaded"
        );

        // ...and stays loaded with nobody watching it. `clean_memory` is the periodic sweep run
        // from `World::tick`; it only prunes `chunk_watchers`/`loaded_entity_chunks`, block chunks
        // are added to and removed from `loaded_chunks` solely by the generation scheduler
        // (`schedule.rs` `public_chunk_map`). A forced chunk has zero watchers, so this asserts the
        // sweep does not take it away.
        assert!(!level.is_chunk_watched(&pos));
        let _ = level.clean_memory();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            level.is_chunk_loaded(&pos),
            "forceloaded chunk must stay loaded while the ticket is held"
        );

        // Removing the forceload must actually release it, otherwise the assertion above could be
        // passing on incidental retention rather than on the ticket.
        assert!(level.set_chunk_forced(pos, false));
        let unloaded = tokio::time::timeout(Duration::from_mins(1), async {
            while level.is_chunk_loaded(&pos) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok();

        level.shutdown().await;
        assert!(
            unloaded,
            "chunk must be released once the forceload ticket is dropped"
        );
    }

    #[tokio::test]
    async fn dimension_paths_26_2() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        let config = LevelConfig::default();

        let overworld_level =
            Level::from_root_folder(&config, root.clone(), 0, Dimension::OVERWORLD);
        assert_eq!(
            overworld_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("overworld")
        );
        assert_eq!(
            overworld_level.level_folder.region_folder,
            root.join("dimensions")
                .join("minecraft")
                .join("overworld")
                .join("region")
        );

        let nether_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_NETHER);
        assert_eq!(
            nether_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("the_nether")
        );

        let end_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_END);
        assert_eq!(
            end_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("the_end")
        );
    }

    #[tokio::test]
    async fn legacy_dimension_fallback() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        let config = LevelConfig::default();

        // Create legacy directories
        std::fs::create_dir_all(root.join("region")).unwrap();
        std::fs::create_dir_all(root.join("DIM-1").join("region")).unwrap();
        std::fs::create_dir_all(root.join("DIM1").join("region")).unwrap();

        let overworld_level =
            Level::from_root_folder(&config, root.clone(), 0, Dimension::OVERWORLD);
        assert_eq!(overworld_level.level_folder.dim_folder, root);

        let nether_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_NETHER);
        assert_eq!(nether_level.level_folder.dim_folder, root.join("DIM-1"));

        let end_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_END);
        assert_eq!(end_level.level_folder.dim_folder, root.join("DIM1"));
    }
}

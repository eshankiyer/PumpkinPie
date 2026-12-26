use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::future::join_all;
use pumpkin_util::math::vector2::Vector2;
use tokio::{
    join,
    sync::{Mutex, OnceCell, RwLock, mpsc},
};
use tracing::{debug, error, trace};

use crate::{
    chunk::{ChunkReadingError, ChunkWritingError, io::Dirtiable},
    level::LevelFolder,
};

use super::{ChunkSerializer, FileIO, LoadedData, run_blocking};

/// A simple implementation of the `ChunkSerializer` trait that loads and saves data
/// to disk using parallelism and a lazy-loading cache keyed by file path.
///
/// ### Concurrency model
///
/// * `file_locks` — one `Arc<RwLock<S>>` per on-disk file, created lazily.
///   All readers/writers for the same region file share this lock, so there
///   are never two concurrent writers for the same file.
/// * `watchers` — a ref-count per path.  While a path has active watchers the
///   serializer is **not** evicted from the cache and saves only change the
///   serializer.  They reach the disk when the last watcher leaves, or before
///   that through [`ChunkFileManager::flush_all`].
/// * `sync` — per file, whether the serializer holds saves the disk does not
///   have.  An entry is never evicted while it does.
///
/// ### Lock ordering (must never be violated to avoid deadlocks)
///
/// 1. `file_locks`  (outer)
/// 2. individual `RwLock<S>` inside each loader  (inner)
/// 3. `sync` of the same loader
/// 4. `watchers`  (independent — never held at the same time as any above)
///
/// `watchers` is always acquired in its own critical section, after all
/// serializer locks are released, which keeps it strictly independent.
pub struct ChunkFileManager<S: ChunkSerializer<WriteBackend = PathBuf>> {
    file_locks: RwLock<BTreeMap<PathBuf, Arc<ChunkSerializerLazyLoader<S>>>>,
    watchers: RwLock<BTreeMap<PathBuf, usize>>,
    chunk_config: S::ChunkConfig,
}

pub(crate) trait PathFromLevelFolder {
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf;
}

/// How a cached serializer relates to its file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SyncState {
    /// Nothing changed since the file was read.
    Unchanged,
    /// It holds saves that are not on disk.
    Unsaved,
    /// The file was written from it. The positions of the chunks in the file may differ from what
    /// the serializer remembers, so it has to be read again before the next save.
    Written,
}

struct ChunkSerializerLazyLoader<S: ChunkSerializer<WriteBackend = PathBuf>> {
    path: PathBuf,
    /// Initialised at most once; subsequent calls reuse the same Arc.
    internal: OnceCell<Arc<RwLock<S>>>,
    /// Set to `Unsaved` under the serializer's write lock.  Held while writing, so
    /// a file never has two writers.
    sync: Mutex<SyncState>,
}

impl<S: ChunkSerializer<WriteBackend = PathBuf> + 'static> ChunkSerializerLazyLoader<S> {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            internal: OnceCell::new(),
            sync: Mutex::new(SyncState::Unchanged),
        }
    }

    /// Returns `true` only when no outside caller still holds a clone of this
    /// loader *or* the inner serializer, and nothing in it is missing on disk.
    ///
    /// # Safety requirement
    /// **Must be called while the write-lock on the parent `file_locks` map is
    /// held.**  That guarantees no new `Arc` clones can be issued while we
    /// inspect the strong counts.
    fn can_remove(loader: &Arc<Self>) -> bool {
        // The map itself holds 1 strong count; anything above that means an
        // active caller still has a handle.
        if Arc::strong_count(loader) > 1 {
            return false;
        }
        let unused = loader
            .internal
            .get()
            .is_none_or(|arc| Arc::strong_count(arc) == 1);
        // Nobody else can hold this lock, because nobody else has the loader.
        unused
            && loader
                .sync
                .try_lock()
                .is_ok_and(|sync| *sync != SyncState::Unsaved)
    }

    /// Writes the saves the disk does not have yet.  After an error they are
    /// still pending.
    async fn flush(&self) -> Result<(), std::io::Error> {
        let Some(serializer) = self.internal.get() else {
            return Ok(());
        };
        // A read lock suffices: writing does not change the serializer.
        let serializer = serializer.read().await;
        let mut sync = self.sync.lock().await;
        if *sync == SyncState::Unsaved {
            debug!("Flushing {} to disk", self.path.display());
            serializer.write(&self.path).await?;
            *sync = SyncState::Written;
        }
        Ok(())
    }

    /// Returns the serializer, initialising it from disk on the first call.
    async fn get(&self) -> Result<Arc<RwLock<S>>, ChunkReadingError> {
        self.internal
            .get_or_try_init(|| async {
                let serializer = self.read_from_disk().await?;
                Ok(Arc::new(RwLock::new(serializer)))
            })
            .await
            .cloned()
    }

    async fn read_from_disk(&self) -> Result<S, ChunkReadingError> {
        trace!("Opening file from disk: {}", self.path.display());

        match tokio::fs::read(&self.path).await {
            Ok(bytes) => {
                if bytes.is_empty() {
                    trace!(
                        "File is empty (0 bytes), using default for: {}",
                        self.path.display()
                    );
                    return Ok(S::default());
                }
                let value = run_blocking(move || S::read(bytes.into()))
                    .await
                    .map_err(|_| {
                        ChunkReadingError::IoError(std::io::Error::other(
                            "chunk deserialization task failed",
                        ))
                    })??;
                trace!("Successfully read file from disk: {}", self.path.display());
                Ok(value)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                trace!("File not found, using default for: {}", self.path.display());
                Ok(S::default())
            }
            Err(err) => Err(ChunkReadingError::IoError(err)),
        }
    }
}

impl<S: ChunkSerializer<WriteBackend = PathBuf>> ChunkFileManager<S> {
    pub fn new(chunk_config: S::ChunkConfig) -> Self {
        Self {
            file_locks: RwLock::new(BTreeMap::new()),
            watchers: RwLock::new(BTreeMap::new()),
            chunk_config,
        }
    }
}

impl<S: ChunkSerializer<WriteBackend = PathBuf>> ChunkFileManager<S> {
    /// Returns the loader for `path`, inserting one if absent.
    ///
    /// Uses an optimistic read-first pattern: in the common case (cache hit)
    /// we never need a write-lock on the map.
    async fn get_loader(&self, path: &Path) -> Arc<ChunkSerializerLazyLoader<S>> {
        if let Some(loader) = self.file_locks.read().await.get(path) {
            return loader.clone();
        }

        self.file_locks
            .write()
            .await
            .entry(path.into())
            .or_insert_with(|| Arc::new(ChunkSerializerLazyLoader::new(path.into())))
            .clone()
        // Locks dropped here — `loader.get()` may block on I/O and must not hold
        // the map lock.
    }

    /// Returns the serializer for `path`, reading the file if it is not cached.
    async fn get_serializer(&self, path: &Path) -> Result<Arc<RwLock<S>>, ChunkReadingError> {
        self.get_loader(path).await.get().await
    }

    async fn is_watched(&self, path: &Path) -> bool {
        self.watchers
            .read()
            .await
            .get(path)
            .is_some_and(|&count| count > 0)
    }

    /// Writes every save the disk does not have yet, also those of watched files.
    /// Returns the first error. What could not be written stays pending.
    pub async fn flush_all(&self) -> Result<(), ChunkWritingError> {
        let (paths, loaders): (Vec<_>, Vec<_>) = self
            .file_locks
            .read()
            .await
            .iter()
            .map(|(path, loader)| (path.clone(), loader.clone()))
            .unzip();
        let results = join_all(loaders.iter().map(|loader| loader.flush())).await;
        // The last watcher of a file may have left while this held it.
        drop(loaders);
        for (path, result) in paths.iter().zip(&results) {
            if result.is_ok() {
                self.maybe_evict(path).await;
            }
        }
        results
            .into_iter()
            .collect::<Result<(), _>>()
            .map_err(ChunkWritingError::IoError)
    }

    /// Attempt to evict the cached serializer for `path`.
    ///
    /// Saves that are still pending are written first.  The entry is only removed
    /// when *all* conditions hold:
    /// 1. No watcher still references the path.
    /// 2. No other `Arc` clone is live (ensured via `can_remove`).
    /// 3. Everything in it is on disk (ensured via `can_remove`).
    async fn maybe_evict(&self, path: &PathBuf) {
        // Check watchers independently of file_locks to honour lock ordering.
        if self.is_watched(path).await {
            return;
        }

        let loader = self.file_locks.read().await.get(path).cloned();
        let Some(loader) = loader else {
            return;
        };
        if let Err(err) = loader.flush().await {
            // The entry holds the only copy of these saves. The next save, eviction
            // or `flush_all` tries again.
            error!("Failed to write {}: {err}", path.display());
            return;
        }
        // Whoever drops the last handle removes the entry.
        drop(loader);

        let mut locks = self.file_locks.write().await;
        let removable = locks
            .get(path)
            .is_some_and(ChunkSerializerLazyLoader::can_remove);

        if removable {
            locks.remove(path);
            trace!("Evicted serializer cache for {}", path.display());
        } else {
            trace!(
                "Skipping eviction for {} — references still live",
                path.display()
            );
        }
    }
}

impl<P, S> FileIO for ChunkFileManager<S>
where
    P: PathFromLevelFolder + Send + Sync + Sized + Dirtiable + 'static,
    S: ChunkSerializer<Data = P, WriteBackend = PathBuf>,
    S::ChunkConfig: Send + Sync,
{
    type Data = Arc<S::Data>;

    async fn watch_chunks<'a>(&'a self, folder: &'a LevelFolder, chunks: &'a [Vector2<i32>]) {
        let paths: Vec<_> = chunks
            .iter()
            .map(|c| P::file_path(folder, &S::get_chunk_key(c)))
            .collect();

        let mut watchers = self.watchers.write().await;
        for path in paths {
            *watchers.entry(path).or_insert(0) += 1;
        }
    }

    async fn unwatch_chunks<'a>(&'a self, folder: &'a LevelFolder, chunks: &'a [Vector2<i32>]) {
        let paths: Vec<_> = chunks
            .iter()
            .map(|c| P::file_path(folder, &S::get_chunk_key(c)))
            .collect();

        let mut paths_to_evict = Vec::new();
        {
            let mut watchers = self.watchers.write().await;
            for path in paths {
                if let std::collections::btree_map::Entry::Occupied(mut e) = watchers.entry(path) {
                    let count = e.get_mut();
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        let (path, _) = e.remove_entry();
                        paths_to_evict.push(path);
                    }
                }
            }
        }

        for path in paths_to_evict {
            self.maybe_evict(&path).await;
        }
    }

    async fn clear_watched_chunks(&self) {
        self.watchers.write().await.clear();
        // Not only the files that were watched: one that could not be written when its
        // last watcher left is still here.
        let paths: Vec<PathBuf> = self.file_locks.read().await.keys().cloned().collect();
        for path in paths {
            self.maybe_evict(&path).await;
        }
    }

    async fn fetch_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunk_coords: &'a [Vector2<i32>],
        stream: mpsc::Sender<LoadedData<Self::Data, ChunkReadingError>>,
    ) {
        // Group requested chunk coords by their region file.
        let mut regions_chunks: BTreeMap<String, Vec<Vector2<i32>>> = BTreeMap::new();
        for at in chunk_coords {
            regions_chunks
                .entry(S::get_chunk_key(at))
                .or_default()
                .push(*at);
        }

        let region_tasks = regions_chunks.into_iter().map(|(file_name, chunks)| {
            let task_stream = stream.clone();
            async move {
                let path = P::file_path(folder, &file_name);

                let chunk_serializer = match self.get_serializer(&path).await {
                    Ok(s) => s,
                    Err(ChunkReadingError::ChunkNotExist) => {
                        return;
                    }
                    Err(err) => {
                        // Best-effort: report the error for the first coord in the batch.
                        let _ = task_stream.send(LoadedData::Error((chunks[0], err))).await;
                        return;
                    }
                };

                // A bounded channel of 1 keeps backpressure between the
                // serializer and the caller without unbounded buffering.
                let (send, mut recv) = mpsc::channel::<LoadedData<S::Data, ChunkReadingError>>(1);

                // Forward received chunks, wrapping them in `Arc`.
                // Captured move is intentional — `task_stream` is consumed here.
                let forward = async move {
                    while let Some(data) = recv.recv().await {
                        let wrapped = data.map_loaded(Arc::new);
                        if task_stream.send(wrapped).await.is_err() {
                            // Receiver dropped; abort early to avoid wasted work.
                            return;
                        }
                    }
                };

                // Hold the read lock only for the duration of `get_chunks`.
                let read = async move {
                    let serializer = chunk_serializer.read().await;
                    serializer.get_chunks(chunks, send).await;
                };

                join!(forward, read);

                // Evict if not watched and references are dropped
                self.maybe_evict(&path).await;
            }
        });

        join_all(region_tasks).await;
    }

    async fn save_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunks_data: Vec<(Vector2<i32>, Self::Data)>,
    ) -> Result<(), ChunkWritingError> {
        // Group chunks by region file.
        let mut regions_chunks: BTreeMap<String, Vec<Self::Data>> = BTreeMap::new();
        for (at, chunk) in chunks_data {
            regions_chunks
                .entry(S::get_chunk_key(&at))
                .or_default()
                .push(chunk);
        }

        let tasks = regions_chunks
            .into_iter()
            .map(|(file_name, chunk_locks)| async move {
                let path = P::file_path(folder, &file_name);
                trace!("Saving chunks into {}", path.display());

                let loader = self.get_loader(&path).await;
                let chunk_serializer = match loader.get().await {
                    Ok(s) => s,
                    Err(ChunkReadingError::ChunkNotExist) => {
                        return Err(ChunkWritingError::IoError(std::io::Error::other(
                            "get_serializer returned ChunkNotExist",
                        )));
                    }
                    Err(ChunkReadingError::IoError(err)) => {
                        error!("I/O error reading region before write: {err}");
                        return Err(ChunkWritingError::IoError(err));
                    }
                    Err(err) => {
                        return Err(ChunkWritingError::IoError(std::io::Error::other(
                            err.to_string(),
                        )));
                    }
                };

                let mut result = Ok(());
                {
                    let mut writer = chunk_serializer.write().await;
                    let written = *loader.sync.lock().await == SyncState::Written;
                    if written {
                        match loader.read_from_disk().await {
                            Ok(serializer) => {
                                *writer = serializer;
                                *loader.sync.lock().await = SyncState::Unchanged;
                            }
                            // Keep `Written` and the chunks dirty: the in-memory
                            // serializer still holds pre-rewrite positions, so
                            // updating it in place could write over a chunk
                            // that a full rewrite has moved. A later save must
                            // reload the file before trusting those positions.
                            Err(ChunkReadingError::IoError(err)) => {
                                return Err(ChunkWritingError::IoError(err));
                            }
                            Err(err) => {
                                error!("{} is damaged: {err}", path.display());
                                return Err(ChunkWritingError::IoError(std::io::Error::other(
                                    err.to_string(),
                                )));
                            }
                        }
                    }
                    for chunk in &chunk_locks {
                        // Another save may have written it already. The flag must not be
                        // cleared then: a mutation may set it at this very moment.
                        if !chunk.is_dirty() {
                            continue;
                        }
                        // Cleared before we write so that any mutation that races in
                        // *during* this serialisation round will mark dirty again
                        // correctly.
                        chunk.mark_dirty(false);

                        match writer.update_chunk(chunk.clone(), &self.chunk_config).await {
                            Ok(()) => *loader.sync.lock().await = SyncState::Unsaved,
                            Err(err) => {
                                // The record is still the old one.
                                chunk.mark_dirty(true);
                                if result.is_ok() {
                                    result = Err(err);
                                }
                            }
                        }
                    }
                    // Write-lock released here — flush can proceed under a read-lock.
                }

                trace!("Chunk data updated for {}", path.display());

                // We check watchers *after* releasing the write-lock to honour
                // lock ordering (serializer lock → watchers, never the reverse).
                // A watcher that leaves after this check finds the file `Unsaved`.
                let flushed = if self.is_watched(&path).await {
                    Ok(())
                } else {
                    loader.flush().await.map_err(ChunkWritingError::IoError)
                };

                // Drop our handles so `can_remove` may succeed.
                drop(chunk_serializer);
                drop(loader);

                // Evict the cache entry when no longer needed. After an error it
                // has to stay, with the saves it still holds.
                if flushed.is_ok() {
                    self.maybe_evict(&path).await;
                }
                result.and(flushed)
            });

        // Collect all region results; surface the first error encountered.
        let results: Vec<Result<(), ChunkWritingError>> = join_all(tasks).await;
        results.into_iter().find(Result::is_err).unwrap_or(Ok(()))
    }

    /// Blocks until all in-flight serialiser operations have completed by
    /// acquiring (and immediately releasing) a write-lock on every cached
    /// serialiser.
    ///
    /// This is a linearisation point: after this future resolves no mutation
    /// started before the call is still running.
    async fn block_and_await_ongoing_tasks(&self) {
        // Snapshot the current set of loaders under a read-lock so we do
        // not block new insertions longer than necessary.
        let loaders: Vec<Arc<ChunkSerializerLazyLoader<S>>> =
            { self.file_locks.read().await.values().cloned().collect() };

        // For each loader that has been initialised, acquire a write-lock
        // and release it immediately.  This guarantees that any concurrent
        // read or write operation that was in progress has finished.
        let drain_tasks = loaders.into_iter().map(|loader| async move {
            if let Some(serializer_arc) = loader.internal.get() {
                // Acquiring + immediately dropping the write-lock acts as a
                // barrier: it can only succeed once all current lock holders
                // have released their guards.
                let _guard = serializer_arc.write().await;
            }
        });

        join_all(drain_tasks).await;
    }
}

pub enum LevelFileIO<Linear, Anvil, Pump>
where
    Linear: ChunkSerializer<WriteBackend = PathBuf>,
    Anvil: ChunkSerializer<WriteBackend = PathBuf>,
    Pump: ChunkSerializer<WriteBackend = PathBuf>,
{
    Linear(ChunkFileManager<Linear>),
    Anvil(ChunkFileManager<Anvil>),
    Pump(ChunkFileManager<Pump>),
}

impl<Linear, Anvil, Pump> LevelFileIO<Linear, Anvil, Pump>
where
    Linear: ChunkSerializer<WriteBackend = PathBuf>,
    Anvil: ChunkSerializer<WriteBackend = PathBuf>,
    Pump: ChunkSerializer<WriteBackend = PathBuf>,
{
    /// See [`ChunkFileManager::flush_all`].
    pub async fn flush_all(&self) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.flush_all().await,
            Self::Anvil(io) => io.flush_all().await,
            Self::Pump(io) => io.flush_all().await,
        }
    }
}

impl<P, Linear, Anvil, Pump> FileIO for LevelFileIO<Linear, Anvil, Pump>
where
    P: PathFromLevelFolder + Send + Sync + Sized + Dirtiable + 'static,
    Linear: ChunkSerializer<Data = P, WriteBackend = PathBuf>,
    Anvil: ChunkSerializer<Data = P, WriteBackend = PathBuf>,
    Pump: ChunkSerializer<Data = P, WriteBackend = PathBuf>,
    Linear::ChunkConfig: Send + Sync,
    Anvil::ChunkConfig: Send + Sync,
    Pump::ChunkConfig: Send + Sync,
{
    type Data = Arc<P>;

    async fn fetch_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunk_coords: &'a [Vector2<i32>],
        stream: tokio::sync::mpsc::Sender<LoadedData<Self::Data, ChunkReadingError>>,
    ) {
        match self {
            Self::Linear(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
            Self::Anvil(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
            Self::Pump(io) => io.fetch_chunks(folder, chunk_coords, stream).await,
        }
    }

    async fn save_chunks<'a>(
        &'a self,
        folder: &'a LevelFolder,
        chunks_data: Vec<(Vector2<i32>, Self::Data)>,
    ) -> Result<(), ChunkWritingError> {
        match self {
            Self::Linear(io) => io.save_chunks(folder, chunks_data).await,
            Self::Anvil(io) => io.save_chunks(folder, chunks_data).await,
            Self::Pump(io) => io.save_chunks(folder, chunks_data).await,
        }
    }

    async fn watch_chunks<'a>(&'a self, folder: &'a LevelFolder, chunks: &'a [Vector2<i32>]) {
        match self {
            Self::Linear(io) => io.watch_chunks(folder, chunks).await,
            Self::Anvil(io) => io.watch_chunks(folder, chunks).await,
            Self::Pump(io) => io.watch_chunks(folder, chunks).await,
        }
    }

    async fn unwatch_chunks<'a>(&'a self, folder: &'a LevelFolder, chunks: &'a [Vector2<i32>]) {
        match self {
            Self::Linear(io) => io.unwatch_chunks(folder, chunks).await,
            Self::Anvil(io) => io.unwatch_chunks(folder, chunks).await,
            Self::Pump(io) => io.unwatch_chunks(folder, chunks).await,
        }
    }

    async fn clear_watched_chunks(&self) {
        match self {
            Self::Linear(io) => io.clear_watched_chunks().await,
            Self::Anvil(io) => io.clear_watched_chunks().await,
            Self::Pump(io) => io.clear_watched_chunks().await,
        }
    }

    async fn block_and_await_ongoing_tasks(&self) {
        match self {
            Self::Linear(io) => io.block_and_await_ongoing_tasks().await,
            Self::Anvil(io) => io.block_and_await_ongoing_tasks().await,
            Self::Pump(io) => io.block_and_await_ongoing_tasks().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, atomic::AtomicBool};

    use pumpkin_config::chunk::AnvilChunkConfig;
    use pumpkin_nbt::compound::NbtCompound;
    use tempfile::TempDir;

    use super::*;
    use crate::chunk::{
        ChunkEntityData,
        format::{anvil::AnvilChunkFile, linear::LinearV2File, pump::PumpFile},
    };

    /// Two chunks of one region.
    const A: Vector2<i32> = Vector2::new(1, 2);
    const B: Vector2<i32> = Vector2::new(3, 4);

    fn level_folder(directory: &TempDir) -> LevelFolder {
        let root = directory.path().to_path_buf();
        let entities_folder = root.join("entities");
        std::fs::create_dir_all(&entities_folder).unwrap();
        LevelFolder {
            dim_folder: root.clone(),
            region_folder: root.join("region"),
            entities_folder,
            poi_folder: root.join("poi"),
            root_folder: root,
        }
    }

    fn entity_chunk(at: Vector2<i32>, entities: usize) -> (Vector2<i32>, Arc<ChunkEntityData>) {
        let entity = |number| {
            let mut nbt = NbtCompound::new();
            nbt.put_string("id", "minecraft:item".to_string());
            nbt.put_int("Number", number as i32);
            nbt
        };
        let chunk = ChunkEntityData {
            x: at.x,
            z: at.y,
            data: Mutex::new((0..entities).map(entity).collect()),
            dirty: AtomicBool::new(true),
        };
        (at, Arc::new(chunk))
    }

    /// The number of entities stored for a chunk, or `None` without a record.
    async fn stored_entities<S>(
        manager: &ChunkFileManager<S>,
        folder: &LevelFolder,
        at: Vector2<i32>,
    ) -> Option<usize>
    where
        S: ChunkSerializer<Data = ChunkEntityData, WriteBackend = PathBuf>,
        S::ChunkConfig: Send + Sync,
    {
        let (sender, mut receiver) = mpsc::channel(1);
        manager.fetch_chunks(folder, &[at], sender).await;
        match receiver.recv().await.expect("an answer") {
            LoadedData::Loaded(chunk) => Some(chunk.data.lock().unwrap().len()),
            LoadedData::Missing(_) => None,
            LoadedData::Error((_, error)) => panic!("{error}"),
        }
    }

    async fn leaving_a_region_writes_its_buffered_saves<S>(new: impl Fn() -> ChunkFileManager<S>)
    where
        S: ChunkSerializer<Data = ChunkEntityData, WriteBackend = PathBuf>,
        S::ChunkConfig: Send + Sync,
    {
        let directory = TempDir::new().unwrap();
        let folder = level_folder(&directory);

        let manager = new();
        manager.watch_chunks(&folder, &[A, B]).await;
        manager
            .save_chunks(&folder, vec![entity_chunk(A, 1)])
            .await
            .unwrap();
        manager.unwatch_chunks(&folder, &[A]).await;
        manager.unwatch_chunks(&folder, &[B]).await;
        assert_eq!(stored_entities(&new(), &folder, A).await, Some(1));

        let manager = new();
        manager.watch_chunks(&folder, &[A, B]).await;
        manager
            .save_chunks(&folder, vec![entity_chunk(A, 3)])
            .await
            .unwrap();
        manager.clear_watched_chunks().await;
        assert_eq!(stored_entities(&new(), &folder, A).await, Some(3));
        assert_eq!(stored_entities(&new(), &folder, B).await, None);
    }

    #[tokio::test]
    async fn leaving_an_anvil_region_writes_its_buffered_saves() {
        for write_in_place in [false, true] {
            leaving_a_region_writes_its_buffered_saves(|| {
                ChunkFileManager::<AnvilChunkFile<ChunkEntityData>>::new(AnvilChunkConfig {
                    write_in_place,
                    ..Default::default()
                })
            })
            .await;
        }
    }

    #[tokio::test]
    async fn leaving_a_linear_region_writes_its_buffered_saves() {
        leaving_a_region_writes_its_buffered_saves(|| {
            ChunkFileManager::<LinearV2File<ChunkEntityData>>::new(())
        })
        .await;
    }

    #[tokio::test]
    async fn leaving_a_pump_region_writes_its_buffered_saves() {
        leaving_a_region_writes_its_buffered_saves(|| {
            ChunkFileManager::<PumpFile<ChunkEntityData>>::new(())
        })
        .await;
    }

    /// A failed write must not cost the only copy of the saves.
    #[tokio::test]
    async fn a_failed_write_keeps_the_saves_for_the_next_try() {
        let new = || {
            ChunkFileManager::<AnvilChunkFile<ChunkEntityData>>::new(AnvilChunkConfig::default())
        };
        let directory = TempDir::new().unwrap();
        let folder = level_folder(&directory);
        let manager = new();
        manager.watch_chunks(&folder, &[A]).await;
        manager
            .save_chunks(&folder, vec![entity_chunk(A, 2)])
            .await
            .unwrap();

        std::fs::remove_dir(&folder.entities_folder).unwrap();
        assert!(manager.flush_all().await.is_err());
        manager.unwatch_chunks(&folder, &[A]).await;
        assert_eq!(stored_entities(&manager, &folder, A).await, Some(2));

        std::fs::create_dir(&folder.entities_folder).unwrap();
        assert_eq!(stored_entities(&new(), &folder, A).await, None);
        manager.clear_watched_chunks().await;
        assert_eq!(stored_entities(&new(), &folder, A).await, Some(2));
        assert!(manager.file_locks.read().await.is_empty());
    }

    /// Reading a region must not create or rewrite its file.
    #[tokio::test]
    async fn a_region_that_was_only_read_is_not_written() {
        let directory = TempDir::new().unwrap();
        let folder = level_folder(&directory);
        let manager = ChunkFileManager::<PumpFile<ChunkEntityData>>::new(());
        manager.watch_chunks(&folder, &[A]).await;
        assert_eq!(stored_entities(&manager, &folder, A).await, None);
        manager.flush_all().await.unwrap();
        manager.unwatch_chunks(&folder, &[A]).await;
        assert!(manager.file_locks.read().await.is_empty());
        assert_eq!(
            std::fs::read_dir(&folder.entities_folder).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn flushing_writes_a_region_that_is_still_watched() {
        let new = || ChunkFileManager::<LinearV2File<ChunkEntityData>>::new(());
        let directory = TempDir::new().unwrap();
        let folder = level_folder(&directory);
        let manager = new();
        manager.watch_chunks(&folder, &[A]).await;
        manager
            .save_chunks(&folder, vec![entity_chunk(A, 2)])
            .await
            .unwrap();
        assert_eq!(stored_entities(&new(), &folder, A).await, None);
        manager.flush_all().await.unwrap();
        assert_eq!(stored_entities(&new(), &folder, A).await, Some(2));
    }

    /// A watched file stays cached after it was written. In-place writes must not trust the
    /// positions from before a full rewrite.
    #[tokio::test]
    async fn repeated_flushes_of_a_growing_chunk_keep_the_file_intact() {
        let new = || {
            ChunkFileManager::<AnvilChunkFile<ChunkEntityData>>::new(AnvilChunkConfig {
                write_in_place: true,
                ..Default::default()
            })
        };
        let directory = TempDir::new().unwrap();
        let folder = level_folder(&directory);
        let manager = new();
        manager.watch_chunks(&folder, &[A, B]).await;
        for (a, b) in [
            (1, 1),
            (1, 9000),
            (1, 9001),
            (9000, 9001),
            (9001, 1),
            (2, 2),
        ] {
            for chunk in [entity_chunk(A, a), entity_chunk(B, b)] {
                manager.save_chunks(&folder, vec![chunk]).await.unwrap();
                manager.flush_all().await.unwrap();
            }
            assert_eq!(stored_entities(&new(), &folder, A).await, Some(a));
            assert_eq!(stored_entities(&new(), &folder, B).await, Some(b));
        }
    }

    /// A damaged file must not be overwritten from a stale in-memory Anvil
    /// serializer. A full rewrite moves chunks, so the offsets remembered
    /// before it no longer match the file; an in-place save using them would
    /// write over a neighbouring chunk. The save must fail, keep the chunk
    /// dirty and leave the file untouched so a later save can reload it.
    #[tokio::test]
    async fn a_damaged_reload_after_a_rewrite_does_not_use_stale_offsets() {
        let new = || {
            ChunkFileManager::<AnvilChunkFile<ChunkEntityData>>::new(AnvilChunkConfig {
                write_in_place: true,
                ..Default::default()
            })
        };
        let directory = TempDir::new().unwrap();
        let folder = level_folder(&directory);
        let manager = new();
        manager.watch_chunks(&folder, &[A, B]).await;
        // B first, so its in-memory offset precedes A's, while a full
        // rewrite stores them in index order (A, then B).
        manager
            .save_chunks(&folder, vec![entity_chunk(B, 1), entity_chunk(A, 1)])
            .await
            .unwrap();
        manager.flush_all().await.unwrap();
        // Growing the last chunk forces a full rewrite.
        manager
            .save_chunks(&folder, vec![entity_chunk(B, 9000)])
            .await
            .unwrap();
        manager.flush_all().await.unwrap();
        assert_eq!(stored_entities(&new(), &folder, A).await, Some(1));
        assert_eq!(stored_entities(&new(), &folder, B).await, Some(9000));

        let mut entries = std::fs::read_dir(&folder.entities_folder).unwrap();
        let path = entries.next().expect("region file").unwrap().path();
        std::fs::write(&path, b"damaged").unwrap();

        let (at, chunk) = entity_chunk(A, 1);
        assert!(
            manager
                .save_chunks(&folder, vec![(at, chunk.clone())])
                .await
                .is_err()
        );
        assert!(chunk.is_dirty());
        assert_eq!(std::fs::read(&path).unwrap(), b"damaged");
    }
}

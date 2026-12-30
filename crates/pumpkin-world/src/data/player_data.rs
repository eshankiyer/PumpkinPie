use pumpkin_nbt::compound::NbtCompound;
use std::{
    collections::HashMap,
    fs::{File, OpenOptions, create_dir_all},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::{debug, error};
use uuid::Uuid;

/// Manages the storage and retrieval of player data from disk and memory cache.
///
/// This struct provides functions to load and save player data to/from NBT files,
/// with a memory cache to handle player disconnections temporarily.
pub struct PlayerDataStorage {
    /// Path to the directory where player data is stored
    data_path: PathBuf,
    /// Whether player data saving is enabled
    save_enabled: bool,
    /// Monotonic counter handing out snapshot sequence numbers.
    next_sequence: AtomicU64,
    /// Highest sequence already written per player; older snapshots are dropped.
    last_saved_sequence: Mutex<HashMap<Uuid, u64>>,
    /// Per-player write locks so overlapping saves cannot interleave renames.
    player_locks: Mutex<HashMap<Uuid, Arc<Mutex<()>>>>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlayerDataError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("NBT error: {0}")]
    Nbt(String),
}

impl PlayerDataStorage {
    /// Creates a new `PlayerDataStorage` with the specified data path and cache expiration time.
    pub fn new(data_path: impl Into<PathBuf>, enabled: bool) -> Self {
        let path = data_path.into();
        if !path.exists()
            && let Err(e) = create_dir_all(&path)
        {
            error!(
                "Failed to create player data directory at {}: {e}",
                path.display()
            );
        }

        Self {
            data_path: path,
            save_enabled: enabled,
            next_sequence: AtomicU64::new(0),
            last_saved_sequence: Mutex::new(HashMap::new()),
            player_locks: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub const fn get_data_path(&self) -> &PathBuf {
        &self.data_path
    }

    #[must_use]
    pub const fn is_save_enabled(&self) -> bool {
        self.save_enabled
    }

    pub const fn set_save_enabled(&mut self, enabled: bool) {
        self.save_enabled = enabled;
    }

    /// Returns the path for a player's data file based on their UUID.
    #[must_use]
    pub fn get_player_data_path(&self, uuid: &Uuid) -> PathBuf {
        self.get_data_path().join(format!("{uuid}.dat"))
    }

    /// Loads player data from NBT file or cache.
    ///
    /// This function first checks if player data exists in the cache.
    /// If not, it attempts to load the data from a .dat file on disk.
    ///
    /// # Arguments
    ///
    /// * `uuid` - The UUID of the player to load data for.
    ///
    /// # Returns
    ///
    /// A Result containing either the player's NBT data or an error.
    /// Hands out the next snapshot sequence number. Callers must assign one
    /// when they *take* a snapshot, not when they write it, so a snapshot
    /// taken earlier can be recognised as stale after a newer one is saved.
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn temp_path(&self, uuid: &Uuid, sequence: u64) -> PathBuf {
        self.data_path.join(format!("{uuid}-{sequence}.tmp.dat"))
    }

    fn backup_path(&self, uuid: &Uuid) -> PathBuf {
        self.data_path.join(format!("{uuid}.dat_old"))
    }

    fn lock_for(&self, uuid: &Uuid) -> Arc<Mutex<()>> {
        let mut locks = self
            .player_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks
            .entry(*uuid)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn try_read(path: &Path) -> Result<Option<NbtCompound>, PlayerDataError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(PlayerDataError::Io(e)),
        };
        pumpkin_nbt::nbt_compress::read_gzip_compound_tag(file)
            .map(Some)
            .map_err(|e| PlayerDataError::Nbt(e.to_string()))
    }

    fn keep_corrupted_copy(&self, uuid: &Uuid, path: &Path) {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let corrupted = self
            .data_path
            .join(format!("{uuid}_corrupted_{millis}.dat"));
        if let Err(e) = std::fs::copy(path, &corrupted) {
            error!("Failed to keep corrupted copy of {uuid} data: {e}");
        }
    }

    pub fn load_player_data(&self, uuid: &Uuid) -> Result<(bool, NbtCompound), PlayerDataError> {
        // If player data saving is disabled, return empty data
        if !self.is_save_enabled() {
            return Ok((false, NbtCompound::new()));
        }

        let path = self.get_player_data_path(uuid);
        match Self::try_read(&path) {
            Ok(Some(nbt)) => {
                debug!("Loaded player data for {uuid} from disk");
                Ok((true, nbt))
            }
            Ok(None) => Ok(Self::try_read(&self.backup_path(uuid))?.map_or_else(
                || {
                    debug!("No player data file found for {uuid}");
                    (false, NbtCompound::new())
                },
                |nbt| {
                    debug!("Loaded player data for {uuid} from .dat_old");
                    (true, nbt)
                },
            )),
            Err(e) => {
                error!("Failed to read player data for {uuid}: {e}");
                self.keep_corrupted_copy(uuid, &path);
                match Self::try_read(&self.backup_path(uuid)) {
                    Ok(Some(nbt)) => {
                        debug!(
                            "Loaded player data for {uuid} from .dat_old after corrupt main file"
                        );
                        Ok((true, nbt))
                    }
                    _ => Err(e),
                }
            }
        }
    }

    /// Saves player data to NBT file and updates cache.
    ///
    /// This function saves the player's data to a .dat file on disk and also
    /// updates the in-memory cache with the latest data.
    ///
    /// # Arguments
    ///
    /// * `uuid` - The UUID of the player to save data for.
    /// * `data` - The NBT compound data to save.
    ///
    /// # Returns
    ///
    /// A Result indicating success or the error that occurred.
    pub fn save_player_data(&self, uuid: &Uuid, data: NbtCompound) -> Result<(), PlayerDataError> {
        let sequence = self.next_sequence();
        self.save_player_data_with_sequence(uuid, data, sequence)
    }

    /// Saves a snapshot taken with the given sequence number.
    ///
    /// Port of vanilla `PlayerDataStorage.save`: write a unique temp file,
    /// sync it, rotate the live file to `.dat_old`, then rename the temp file
    /// into place. A failure before the final rename leaves the previous
    /// file untouched. A snapshot older than one already saved is dropped,
    /// so a periodic save cannot overwrite a newer leave save.
    pub fn save_player_data_with_sequence(
        &self,
        uuid: &Uuid,
        data: NbtCompound,
        sequence: u64,
    ) -> Result<(), PlayerDataError> {
        if !self.is_save_enabled() {
            return Ok(());
        }

        let path = self.get_player_data_path(uuid);
        if let Some(parent) = path.parent()
            && let Err(e) = create_dir_all(parent)
        {
            error!("Failed to create player data directory for {uuid}: {e}");
            return Err(PlayerDataError::Io(e));
        }

        let player_lock = self.lock_for(uuid);
        let _guard = player_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let last_saved = self
                .last_saved_sequence
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last_saved.get(uuid).is_some_and(|&saved| sequence <= saved) {
                debug!("Dropping stale player data snapshot for {uuid} (sequence {sequence})");
                return Ok(());
            }
        }

        let temp_path = self.temp_path(uuid, sequence);
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&temp_path);
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp_path)?
            }
            Err(e) => {
                error!("Failed to create temp player data file for {uuid}: {e}");
                return Err(PlayerDataError::Io(e));
            }
        };

        if let Err(e) = pumpkin_nbt::nbt_compress::write_gzip_compound_tag(data, &mut file) {
            let _ = std::fs::remove_file(&temp_path);
            error!("Failed to write compressed player data for {uuid}: {e}");
            return Err(PlayerDataError::Nbt(e.to_string()));
        }
        if let Err(e) = file.sync_all() {
            let _ = std::fs::remove_file(&temp_path);
            error!("Failed to sync player data file for {uuid}: {e}");
            return Err(PlayerDataError::Io(e));
        }
        drop(file);

        let backup_path = self.backup_path(uuid);
        let had_current = path.exists();
        if had_current {
            if backup_path.exists() {
                std::fs::remove_file(&backup_path)?;
            }
            std::fs::rename(&path, &backup_path)?;
        }

        if let Err(e) = std::fs::rename(&temp_path, &path) {
            if had_current && let Err(rollback_error) = std::fs::rename(&backup_path, &path) {
                error!("Failed to restore player data for {uuid}: {rollback_error}");
            }
            let _ = std::fs::remove_file(&temp_path);
            return Err(PlayerDataError::Io(e));
        }

        self.last_saved_sequence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(*uuid, sequence);
        debug!("Saved player data for {uuid} to disk");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn marker(value: &str) -> NbtCompound {
        let mut nbt = NbtCompound::new();
        nbt.put_string("Marker", value.to_string());
        nbt
    }

    fn load_marker(storage: &PlayerDataStorage, uuid: &Uuid) -> String {
        let (loaded, nbt) = storage.load_player_data(uuid).unwrap();
        assert!(loaded);
        nbt.get_string("Marker").unwrap().to_string()
    }

    #[test]
    fn corrupt_main_file_falls_back_to_dat_old_and_keeps_corrupted_copy() {
        let dir = tempfile::tempdir().unwrap();
        let storage = PlayerDataStorage::new(dir.path(), true);
        let uuid = Uuid::new_v4();
        storage.save_player_data(&uuid, marker("A")).unwrap();
        storage.save_player_data(&uuid, marker("B")).unwrap();

        // Simulate an interrupted write truncating the live file.
        let path = storage.get_player_data_path(&uuid);
        fs::write(&path, b"0123456789").unwrap();

        assert_eq!(load_marker(&storage, &uuid), "A");
        let corrupted: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{uuid}_corrupted_"))
            })
            .collect();
        assert_eq!(corrupted.len(), 1, "corrupt file must be kept as a copy");
    }

    #[test]
    fn failed_save_before_rename_leaves_previous_file_readable() {
        let dir = tempfile::tempdir().unwrap();
        let storage = PlayerDataStorage::new(dir.path(), true);
        let uuid = Uuid::new_v4();
        storage.save_player_data(&uuid, marker("A")).unwrap();

        // Block the temp file for sequence 2 so the write fails before any rename.
        fs::create_dir(storage.temp_path(&uuid, 2)).unwrap();
        let result = storage.save_player_data_with_sequence(&uuid, marker("B"), 2);
        assert!(result.is_err());
        assert_eq!(load_marker(&storage, &uuid), "A");
    }

    #[test]
    fn older_snapshot_does_not_replace_newer_save() {
        let dir = tempfile::tempdir().unwrap();
        let storage = PlayerDataStorage::new(dir.path(), true);
        let uuid = Uuid::new_v4();
        storage
            .save_player_data_with_sequence(&uuid, marker("newer"), 2)
            .unwrap();
        storage
            .save_player_data_with_sequence(&uuid, marker("older"), 1)
            .unwrap();
        assert_eq!(load_marker(&storage, &uuid), "newer");
    }
}

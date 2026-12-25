//! A world without a server, for tests that need real entities.

use std::sync::{Arc, Mutex, Weak};

use arc_swap::ArcSwap;
use pumpkin_config::world::LevelConfig;
use pumpkin_data::dimension::Dimension;
use pumpkin_util::world_seed::Seed;
use pumpkin_world::{dimension::into_level, world_info::LevelData};
use tempfile::TempDir;

use super::{World, scoreboard::Scoreboard};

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

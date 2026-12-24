use serde::{Deserialize, Serialize};

use crate::{chunk::ChunkConfig, lighting::LightingEngineConfig};

/// Configuration for world and level-specific settings.
///
/// Currently, it includes chunk-related options; more settings may be added later.
#[derive(Deserialize, Serialize, Clone)]
pub struct LevelConfig {
    /// Configuration for chunk behaviour and management.
    pub chunk: ChunkConfig,
    /// Configuration for lighting engine propagation mode.
    #[serde(default)]
    pub lighting: LightingEngineConfig,
    /// EXPERIMENTAL: offload block-light propagation to a GPU compute shader.
    /// Needs the `gpu-experimental-lighting` Cargo feature, and is not production
    /// ready. Only pays off for bulk relighting of a large region held resident on a
    /// discrete GPU; it lost to the CPU on integrated graphics at every size tested.
    #[serde(default)]
    pub gpu_experimental_lighting: bool,
    /// EXPERIMENTAL: offload terrain density noise to a GPU compute shader.
    /// Needs the `gpu-experimental-noise` Cargo feature, and is not production ready.
    /// Only pays off in bulk, roughly nine chunks or more per dispatch; generating a
    /// single chunk is much slower on the GPU than on the CPU.
    #[serde(default)]
    pub gpu_experimental_terrain_noise: bool,
    /// Number of ticks between autosave checks. If 0, autosave is disabled.
    #[serde(default = "default_autosave_ticks")]
    pub autosave_ticks: u64,
    // TODO: More options
}

const fn default_autosave_ticks() -> u64 {
    6000 // Default to 5 minutes at 20 TPS
}

impl Default for LevelConfig {
    fn default() -> Self {
        Self {
            chunk: ChunkConfig::default(),
            lighting: LightingEngineConfig::default(),
            gpu_experimental_lighting: false,
            gpu_experimental_terrain_noise: false,
            autosave_ticks: default_autosave_ticks(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_level_config_enables_autosave() {
        assert_eq!(LevelConfig::default().autosave_ticks, 6000);
    }

    #[test]
    fn generated_config_round_trip_keeps_autosave_enabled() {
        let generated = toml::to_string(&LevelConfig::default()).unwrap();
        let reloaded: LevelConfig = toml::from_str(&generated).unwrap();
        assert_eq!(reloaded.autosave_ticks, 6000);
    }

    #[test]
    fn an_explicit_zero_still_disables_autosave() {
        let disabled = LevelConfig {
            autosave_ticks: 0,
            ..LevelConfig::default()
        };
        let generated = toml::to_string(&disabled).unwrap();
        let reloaded: LevelConfig = toml::from_str(&generated).unwrap();
        assert_eq!(reloaded.autosave_ticks, 0);
    }
}

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Instant;

use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;

/// A single named stopwatch tracking elapsed time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopwatch {
    pub start_time: u64,
    pub accumulated_elapsed_time: u64,
}

impl Stopwatch {
    #[must_use]
    pub const fn new(current_time: u64) -> Self {
        Self {
            start_time: current_time,
            accumulated_elapsed_time: 0,
        }
    }

    #[must_use]
    pub const fn new_with_accumulated(current_time: u64, accumulated_elapsed_time: u64) -> Self {
        Self {
            start_time: current_time,
            accumulated_elapsed_time,
        }
    }

    #[must_use]
    pub const fn elapsed_milliseconds(&self, current_time: u64) -> u64 {
        current_time
            .saturating_sub(self.start_time)
            .saturating_add(self.accumulated_elapsed_time)
    }

    #[must_use]
    pub fn elapsed_seconds(&self, current_time: u64) -> f64 {
        self.elapsed_milliseconds(current_time) as f64 / 1000.0
    }
}

/// Persistent manager for all server stopwatches.
#[derive(Debug, Clone, Default)]
pub struct Stopwatches {
    stopwatches: HashMap<String, Stopwatch>,
    dirty: bool,
}

impl Stopwatches {
    #[must_use]
    pub fn new() -> Self {
        Self {
            stopwatches: HashMap::new(),
            dirty: false,
        }
    }

    #[must_use]
    pub fn current_time() -> u64 {
        // Monotonic, so a clock adjustment never changes a running stopwatch. Only elapsed
        // time is saved, so the base does not have to survive a restart.
        static BASE: LazyLock<Instant> = LazyLock::new(Instant::now);
        BASE.elapsed().as_millis() as u64
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Stopwatch> {
        self.stopwatches.get(id)
    }

    pub fn add(&mut self, id: String, stopwatch: Stopwatch) -> bool {
        if let std::collections::hash_map::Entry::Vacant(e) = self.stopwatches.entry(id) {
            e.insert(stopwatch);
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn update(&mut self, id: &str, update: impl FnOnce(&Stopwatch) -> Stopwatch) -> bool {
        if let Some(stopwatch) = self.stopwatches.get_mut(id) {
            *stopwatch = update(stopwatch);
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let removed = self.stopwatches.remove(id).is_some();
        if removed {
            self.dirty = true;
        }
        removed
    }

    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.stopwatches.keys().cloned().collect();
        ids.sort();
        ids
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty || !self.stopwatches.is_empty()
    }

    pub const fn set_dirty(&mut self) {
        self.dirty = true;
    }

    #[must_use]
    pub fn unpack(map: &HashMap<String, u64>) -> Self {
        let mut result = Self::new();
        let now = Self::current_time();
        for (id, accumulated) in map {
            result.stopwatches.insert(
                id.clone(),
                Stopwatch::new_with_accumulated(now, *accumulated),
            );
        }
        result
    }

    #[must_use]
    pub fn pack(&self) -> HashMap<String, u64> {
        let now = Self::current_time();
        let mut result = HashMap::new();
        for (id, stopwatch) in &self.stopwatches {
            result.insert(id.clone(), stopwatch.elapsed_milliseconds(now));
        }
        result
    }

    #[must_use]
    pub fn to_nbt(&self) -> NbtCompound {
        let mut stopwatches_tag = NbtCompound::new();
        let now = Self::current_time();
        for (id, stopwatch) in &self.stopwatches {
            stopwatches_tag.put_long(id, stopwatch.elapsed_milliseconds(now) as i64);
        }
        let mut data = NbtCompound::new();
        data.put_compound("stopwatches", stopwatches_tag);
        data
    }

    #[must_use]
    pub fn from_nbt(nbt: &NbtCompound) -> Self {
        let mut result = Self::new();
        let now = Self::current_time();
        if let Some(NbtTag::Compound(stopwatches_tag)) = nbt.get("stopwatches") {
            for (id, tag) in &stopwatches_tag.child_tags {
                if let NbtTag::Long(accumulated) = tag {
                    result.stopwatches.insert(
                        id.to_string(),
                        Stopwatch::new_with_accumulated(now, *accumulated as u64),
                    );
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_accumulates_from_creation() {
        let start = 1_000;
        let stopwatch = Stopwatch::new(start);
        let later = start + 1_500;
        assert_eq!(stopwatch.elapsed_milliseconds(later), 1_500);
        assert!((stopwatch.elapsed_seconds(later) - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn add_refuses_duplicate_ids() {
        let mut stopwatches = Stopwatches::default();
        let now = Stopwatches::current_time();
        assert!(stopwatches.add("minecraft:a".to_string(), Stopwatch::new(now)));
        assert!(!stopwatches.add("minecraft:a".to_string(), Stopwatch::new(now)));
        assert_eq!(stopwatches.ids().len(), 1);
    }

    #[test]
    fn update_and_remove_report_missing_ids() {
        let mut stopwatches = Stopwatches::default();
        let now = Stopwatches::current_time();
        assert!(!stopwatches.update("minecraft:a", |s| *s));
        assert!(!stopwatches.remove("minecraft:a"));

        assert!(stopwatches.add("minecraft:a".to_string(), Stopwatch::new(now)));
        assert!(stopwatches.update("minecraft:a", |_| Stopwatch::new(now)));
        assert!(stopwatches.remove("minecraft:a"));
        assert!(stopwatches.get("minecraft:a").is_none());
    }

    #[test]
    fn restart_drops_accumulated_time() {
        let start = 5_000;
        let mut stopwatches = Stopwatches::default();
        assert!(stopwatches.add("minecraft:a".to_string(), Stopwatch::new(start)));

        let restart_at = start + 10_000;
        assert!(stopwatches.update("minecraft:a", |_| Stopwatch::new(restart_at)));

        let query_at = restart_at + 2_000;
        assert_eq!(
            stopwatches
                .get("minecraft:a")
                .unwrap()
                .elapsed_milliseconds(query_at),
            2_000
        );
    }
}

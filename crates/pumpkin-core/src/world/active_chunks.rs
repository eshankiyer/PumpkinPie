use pumpkin_util::math::vector2::Vector2;
use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ActivePlayerArea {
    pub center: Vector2<i32>,
    pub simulation_distance: i32,
}

impl ActivePlayerArea {
    const fn contains(self, pos: Vector2<i32>) -> bool {
        (pos.x - self.center.x).abs() <= self.simulation_distance
            && (pos.y - self.center.y).abs() <= self.simulation_distance
    }

    fn chunks(self) -> impl Iterator<Item = Vector2<i32>> {
        pumpkin_data::chunk_view_lut::get_chebyshev_square(self.simulation_distance.max(0) as u8)
            .iter()
            .map(move |&(dx, dz)| self.center.add_raw(i32::from(dx), i32::from(dz)))
    }
}

/// Keeps the set of ticking chunks up to date by applying only what changed since the last tick.
#[derive(Default)]
pub(super) struct ActiveChunkTracker {
    players: FxHashMap<Uuid, ActivePlayerArea>,
    loaded_active_chunks: FxHashSet<Vector2<i32>>,
    /// How many player areas and forced chunks keep a chunk active.
    watcher_counts: FxHashMap<Vector2<i32>, u32>,
    forced_chunks: FxHashSet<Vector2<i32>>,
    /// Whether the active set differs from the last [`Self::take_changed_snapshot`].
    changed: bool,
}

impl ActiveChunkTracker {
    fn add_chunk(&mut self, pos: Vector2<i32>, newly_active: &mut Vec<Vector2<i32>>) {
        let count = self.watcher_counts.entry(pos).or_default();
        *count += 1;
        if *count == 1 {
            self.changed = true;
            newly_active.push(pos);
        }
    }

    fn remove_chunk(&mut self, pos: Vector2<i32>) {
        let Some(count) = self.watcher_counts.get_mut(&pos) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            self.watcher_counts.remove(&pos);
            self.loaded_active_chunks.remove(&pos);
            self.changed = true;
        }
    }

    pub fn update_player(
        &mut self,
        id: Uuid,
        area: ActivePlayerArea,
        newly_active: &mut Vec<Vector2<i32>>,
    ) {
        let previous = self.players.insert(id, area);
        if previous == Some(area) {
            return;
        }
        // Added before the old area is removed, so chunks in both never drop to zero.
        for pos in area.chunks() {
            if !previous.is_some_and(|previous| previous.contains(pos)) {
                self.add_chunk(pos, newly_active);
            }
        }
        if let Some(previous) = previous {
            for pos in previous.chunks() {
                if !area.contains(pos) {
                    self.remove_chunk(pos);
                }
            }
        }
    }

    pub fn remove_player(&mut self, id: Uuid) {
        if let Some(area) = self.players.remove(&id) {
            for pos in area.chunks() {
                self.remove_chunk(pos);
            }
        }
    }

    /// Drops the areas of all players that are not in `current`.
    pub fn retain_players(&mut self, current: &FxHashSet<Uuid>) {
        let removed: Vec<_> = self
            .players
            .keys()
            .filter(|id| !current.contains(id))
            .copied()
            .collect();
        for id in removed {
            self.remove_player(id);
        }
    }

    pub fn sync_forced_chunks(
        &mut self,
        forced_chunks: &FxHashSet<Vector2<i32>>,
        newly_active: &mut Vec<Vector2<i32>>,
    ) {
        if self.forced_chunks == *forced_chunks {
            return;
        }
        let previous = std::mem::replace(&mut self.forced_chunks, forced_chunks.clone());
        for pos in forced_chunks.difference(&previous) {
            self.add_chunk(*pos, newly_active);
        }
        for pos in previous.difference(forced_chunks) {
            self.remove_chunk(*pos);
        }
    }

    pub fn is_active(&self, pos: Vector2<i32>) -> bool {
        self.watcher_counts.contains_key(&pos)
    }

    /// Marks an active chunk as loaded. Returns `false` if it already was.
    pub fn set_loaded(&mut self, pos: Vector2<i32>) -> bool {
        self.loaded_active_chunks.insert(pos)
    }

    pub fn set_unloaded(&mut self, pos: Vector2<i32>) {
        self.loaded_active_chunks.remove(&pos);
    }

    pub fn loaded_active_chunk_count(&self) -> usize {
        self.loaded_active_chunks.len()
    }

    /// The active set, if it changed since the last call.
    pub fn take_changed_snapshot(&mut self) -> Option<FxHashSet<Vector2<i32>>> {
        std::mem::take(&mut self.changed).then(|| self.watcher_counts.keys().copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, z: i32, simulation_distance: i32) -> ActivePlayerArea {
        ActivePlayerArea {
            center: Vector2::new(x, z),
            simulation_distance,
        }
    }

    fn active(tracker: &ActiveChunkTracker) -> FxHashSet<Vector2<i32>> {
        tracker.watcher_counts.keys().copied().collect()
    }

    #[test]
    fn active_chunks_use_configured_simulation_distance() {
        let mut tracker = ActiveChunkTracker::default();
        tracker.update_player(Uuid::from_u128(1), area(12, -7, 2), &mut Vec::new());

        let chunks = active(&tracker);
        assert_eq!(chunks.len(), 25);
        assert!(chunks.contains(&Vector2::new(10, -9)));
        assert!(chunks.contains(&Vector2::new(14, -5)));
        assert!(!chunks.contains(&Vector2::new(9, -7)));
        assert!(!chunks.contains(&Vector2::new(12, -4)));
    }

    #[test]
    fn overlapping_simulation_areas_are_deduplicated() {
        let mut tracker = ActiveChunkTracker::default();
        let mut newly_active = Vec::new();
        tracker.update_player(Uuid::from_u128(1), area(0, 0, 1), &mut newly_active);
        tracker.update_player(Uuid::from_u128(2), area(1, 0, 1), &mut newly_active);

        assert_eq!(active(&tracker).len(), 12);
        assert_eq!(newly_active.len(), 12);
    }

    #[test]
    fn follows_player_boundary_crossing() {
        let id = Uuid::from_u128(1);
        let mut tracker = ActiveChunkTracker::default();
        let mut newly_active = Vec::new();

        tracker.update_player(id, area(0, 0, 1), &mut newly_active);
        assert_eq!(active(&tracker).len(), 9);
        newly_active.clear();

        tracker.update_player(id, area(1, 0, 1), &mut newly_active);

        let chunks = active(&tracker);
        assert_eq!(chunks.len(), 9);
        assert_eq!(newly_active.len(), 3);
        assert!(!chunks.contains(&Vector2::new(-1, 0)));
        assert!(chunks.contains(&Vector2::new(2, 0)));
    }

    #[test]
    fn removes_chunks_when_player_leaves() {
        let id = Uuid::from_u128(1);
        let mut tracker = ActiveChunkTracker::default();

        tracker.update_player(id, area(0, 0, 1), &mut Vec::new());
        tracker.remove_player(id);

        assert!(active(&tracker).is_empty());
        assert!(tracker.watcher_counts.is_empty());
    }

    #[test]
    fn keeps_overlaps_active_until_both_players_leave() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let mut tracker = ActiveChunkTracker::default();

        tracker.update_player(first, area(0, 0, 1), &mut Vec::new());
        tracker.update_player(second, area(0, 0, 1), &mut Vec::new());
        tracker.remove_player(first);

        assert_eq!(active(&tracker).len(), 9);
        assert!(tracker.watcher_counts.values().all(|count| *count == 1));

        tracker.remove_player(second);
        assert!(active(&tracker).is_empty());
    }

    #[test]
    fn snapshot_is_only_taken_after_a_change() {
        let id = Uuid::from_u128(1);
        let forced = FxHashSet::from_iter([Vector2::new(40, 40)]);
        let mut tracker = ActiveChunkTracker::default();
        assert!(tracker.take_changed_snapshot().is_none());

        tracker.update_player(id, area(0, 0, 1), &mut Vec::new());
        tracker.sync_forced_chunks(&forced, &mut Vec::new());
        assert_eq!(
            tracker.take_changed_snapshot().map(|set| set.len()),
            Some(10)
        );

        tracker.update_player(id, area(0, 0, 1), &mut Vec::new());
        tracker.sync_forced_chunks(&forced, &mut Vec::new());
        assert!(tracker.take_changed_snapshot().is_none());

        tracker.retain_players(&FxHashSet::default());
        assert_eq!(tracker.take_changed_snapshot(), Some(forced));
    }
}

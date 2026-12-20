use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

use pumpkin_nbt::compound::NbtCompound;
use rand::RngExt;
use std::sync::Mutex;
use uuid::Uuid;

// Vanilla `Wolf`/`ZombifiedPiglin`/`Bee`/`PolarBear`/`IronGolem`/`EnderMan`:
// `PERSISTENT_ANGER_TIME = TimeUtil.rangeOfSeconds(20, 39)`.
pub const PERSISTENT_ANGER_MIN_TICKS: i32 = 20 * 20;
pub const PERSISTENT_ANGER_MAX_TICKS: i32 = 39 * 20;

/// Shared `NeutralMob`-equivalent state: a timed grudge against a specific entity, surviving reloads.
///
/// Tracks a remaining-tick counter decremented in `tick`; vanilla's absolute `anger_end_time`
/// game tick is converted at the NBT boundary.
pub struct PersistentAnger {
    angry_at: Mutex<Option<Uuid>>,
    remaining_ticks: AtomicI32,
}

impl Default for PersistentAnger {
    fn default() -> Self {
        Self {
            angry_at: Mutex::new(None),
            remaining_ticks: AtomicI32::new(0),
        }
    }
}

impl PersistentAnger {
    pub fn angry_at(&self) -> Option<Uuid> {
        *self
            .angry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn is_angry(&self) -> bool {
        self.remaining_ticks.load(Relaxed) > 0
    }

    pub fn is_angry_at(&self, target: Uuid) -> bool {
        self.is_angry()
            && *self
                .angry_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                == Some(target)
    }

    /// Vanilla `NeutralMob.isAngryAtAllPlayers`: true while angry with no specific grudge
    /// target, gated behind the `universal_anger` game rule (checked by the caller).
    pub fn is_angry_at_all_players(&self, universal_anger_rule: bool) -> bool {
        universal_anger_rule
            && self.is_angry()
            && self
                .angry_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
    }

    /// Vanilla `NeutralMob.forgetCurrentTargetAndRefreshUniversalAnger`: `stopBeingAngry()`
    /// then `startPersistentAngerTimer()`, leaving `angry_at` cleared so `isAngryAtAllPlayers`
    /// becomes true for the duration of the new timer.
    pub fn forget_current_target_and_refresh_universal_anger(&self) {
        self.stop_being_angry();
        self.start_timer();
    }

    pub fn set_angry_at(&self, target: Option<Uuid>) {
        *self
            .angry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = target;
    }

    /// Vanilla `startPersistentAngerTimer`: `setTimeToRemainAngry(PERSISTENT_ANGER_TIME.sample(random))`.
    pub fn start_timer(&self) {
        let ticks =
            rand::rng().random_range(PERSISTENT_ANGER_MIN_TICKS..=PERSISTENT_ANGER_MAX_TICKS);
        self.remaining_ticks.store(ticks, Relaxed);
    }

    /// Vanilla `stopBeingAngry`: clears target and anger end time (last-hurt-by/target
    /// clearing is the consumer's responsibility since it touches entity/AI state).
    pub fn stop_being_angry(&self) {
        *self
            .angry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.remaining_ticks.store(0, Relaxed);
    }

    /// Per-tick decrement, auto-clearing the target once the timer expires.
    pub fn tick(&self) {
        let prev = self.remaining_ticks.fetch_sub(1, Relaxed);
        if prev <= 0 {
            self.remaining_ticks.store(0, Relaxed);
        } else if prev == 1 {
            *self
                .angry_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// Vanilla `NeutralMob.addPersistentAngerSaveData` (`NeutralMob.java:34-37`): the absolute
    /// `anger_end_time` (`-1` when not angry).  The legacy `AngerTime` int is read only.
    pub fn write_nbt(&self, nbt: &mut NbtCompound, game_time: i64) {
        let remaining = self.remaining_ticks.load(Relaxed).max(0);
        nbt.put_long("anger_end_time", anger_end_time(remaining, game_time));
        if let Some(uuid) = self.angry_at() {
            nbt.put_uuid("angry_at", uuid);
        }
    }

    /// Vanilla `NeutralMob.readPersistentAngerSaveData` (`NeutralMob.java:39-57`): the absolute
    /// `anger_end_time` wins; otherwise the legacy relative `AngerTime` int.
    pub fn read_nbt(&self, nbt: &NbtCompound, game_time: i64) {
        let remaining = nbt.get_long("anger_end_time").map_or_else(
            || nbt.get_int("AngerTime").unwrap_or(0).max(0),
            |end| remaining_from_end_time(end, game_time),
        );
        self.remaining_ticks.store(remaining, Relaxed);
        *self
            .angry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nbt.get_uuid("angry_at");
    }
}

/// `NeutralMob.NO_ANGER_END_TIME` is `-1`; otherwise `gameTime + remaining`.
const fn anger_end_time(remaining: i32, game_time: i64) -> i64 {
    if remaining > 0 {
        game_time + remaining as i64
    } else {
        -1
    }
}

/// Inverse of [`anger_end_time`]: remaining ticks, clamped to the `i32` counter.
fn remaining_from_end_time(end: i64, game_time: i64) -> i32 {
    (end - game_time).clamp(0, i64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn fresh_is_not_angry() {
        let anger = PersistentAnger::default();
        assert!(!anger.is_angry());
    }

    #[test]
    fn start_timer_sets_angry_in_range() {
        let anger = PersistentAnger::default();
        anger.start_timer();
        assert!(anger.is_angry());
        let ticks = anger.remaining_ticks.load(Relaxed);
        assert!((PERSISTENT_ANGER_MIN_TICKS..=PERSISTENT_ANGER_MAX_TICKS).contains(&ticks));
    }

    #[test]
    fn tick_decrements_and_expires() {
        let anger = PersistentAnger::default();
        let target = Uuid::new_v4();
        anger.set_angry_at(Some(target));
        anger.remaining_ticks.store(2, Relaxed);

        anger.tick();
        assert!(anger.is_angry());
        assert!(anger.is_angry_at(target));

        anger.tick();
        assert!(!anger.is_angry());
        assert_eq!(anger.angry_at(), None);
    }

    #[test]
    fn tick_on_expired_timer_is_noop() {
        let anger = PersistentAnger::default();
        anger.tick();
        assert!(!anger.is_angry());
    }

    #[test]
    fn stop_being_angry_clears_state() {
        let anger = PersistentAnger::default();
        anger.set_angry_at(Some(Uuid::new_v4()));
        anger.start_timer();

        anger.stop_being_angry();

        assert!(!anger.is_angry());
        assert_eq!(anger.angry_at(), None);
    }

    #[test]
    fn nbt_round_trip() {
        let anger = PersistentAnger::default();
        let target = Uuid::new_v4();
        anger.set_angry_at(Some(target));
        anger.remaining_ticks.store(123, Relaxed);

        let mut nbt = NbtCompound::new();
        anger.write_nbt(&mut nbt, 1000);

        let restored = PersistentAnger::default();
        restored.read_nbt(&nbt, 1000);

        assert_eq!(restored.remaining_ticks.load(Relaxed), 123);
        assert_eq!(restored.angry_at(), Some(target));
    }

    #[test]
    fn absolute_end_time_is_preferred_over_legacy() {
        let mut nbt = NbtCompound::new();
        nbt.put_long("anger_end_time", 1500);
        nbt.put_int("AngerTime", 5);
        let anger = PersistentAnger::default();
        anger.read_nbt(&nbt, 1000);
        assert_eq!(anger.remaining_ticks.load(Relaxed), 500);

        // An end time already in the past (or -1) means no anger.
        nbt.put_long("anger_end_time", -1);
        anger.read_nbt(&nbt, 1000);
        assert_eq!(anger.remaining_ticks.load(Relaxed), 0);
    }
}

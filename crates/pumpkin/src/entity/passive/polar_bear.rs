use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicI32, Ordering::Relaxed},
};

use pumpkin_data::entity::EntityType;
use pumpkin_data::sound::Sound;
use pumpkin_data::tracked_data;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::java::client::play::Metadata;

use crate::entity::{
    Entity, EntityBase, EntityBaseFuture, NBTStorage, NbtFuture,
    ageable::{AgeableData, AgeableMob},
    ai::goal::{
        active_target::ActiveTargetGoal, escape_danger::EscapeDangerGoal,
        follow_parent::FollowParentGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, polar_bear_attack_players::PolarBearAttackPlayersGoal,
        polar_bear_hurt_by_target::PolarBearHurtByTargetGoal,
        polar_bear_melee_attack::PolarBearMeleeAttackGoal,
        reset_universal_anger_target::ResetUniversalAngerTargetGoal, swim::SwimGoal,
        wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity},
    persistent_anger::PersistentAnger,
};
use crate::world::World;
use pumpkin_util::math::boundingbox::EntityDimensions;

/// Represents a Polar Bear, a neutral mob found in cold biomes.
///
/// Wiki: <https://minecraft.wiki/w/Polar_Bear>
pub struct PolarBearEntity {
    pub mob_entity: MobEntity,
    pub persistent_anger: PersistentAnger,
    /// Vanilla `AgeableMob` state inherited by `PolarBear`.
    pub ageable_data: AgeableData,
    /// Vanilla `PolarBear.DATA_STANDING_ID`: server-driven rearing-up state that the client
    /// plays the stand animation off of.
    is_standing: AtomicBool,
    /// Vanilla `PolarBear.warningSoundTicks`.
    warning_sound_ticks: AtomicI32,
}

impl PolarBearEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let polar_bear = Self {
            mob_entity,
            persistent_anger: PersistentAnger::default(),
            ageable_data: AgeableData::default(),
            is_standing: AtomicBool::new(false),
            warning_sound_ticks: AtomicI32::new(0),
        };
        let mob_arc = Arc::new(polar_bear);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let mut goal_selector = mob_arc
                .mob_entity
                .goals_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            // Priorities follow vanilla `PolarBear.registerGoals`.
            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(1, PolarBearMeleeAttackGoal::new());
            goal_selector.add_goal(1, EscapeDangerGoal::new(2.0));
            goal_selector.add_goal(4, Box::new(FollowParentGoal::new(1.25)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let mut target_selector = mob_arc
                .mob_entity
                .target_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Vanilla priority 1: a baby bear alerts nearby adults and doesn't fight back.
            target_selector.add_goal(1, PolarBearHurtByTargetGoal::new());
            // Vanilla priority 2: an adult with a cub nearby attacks players on sight.
            target_selector.add_goal(2, PolarBearAttackPlayersGoal::new(&mob_arc.mob_entity));

            // Vanilla priority 3: `NearestAttackableTargetGoal<Player>(..., this::isAngryAt)`.
            // The predicate only sees the candidate, not the mob, so it closes over a weak
            // handle back to this bear to consult its own `PersistentAnger` state.
            let angry_weak = mob_weak.clone();
            target_selector.add_goal(
                3,
                Box::new(ActiveTargetGoal::new(
                    &mob_arc.mob_entity,
                    &EntityType::PLAYER,
                    10,
                    true,
                    false,
                    Some(
                        move |target: crate::entity::ai::target_predicate::TargetData,
                              world: Arc<World>| {
                            let angry_weak = angry_weak.clone();
                            async move {
                                let Some(mob) = angry_weak.upgrade() else {
                                    return false;
                                };
                                let Some(anger) = mob.persistent_anger() else {
                                    return false;
                                };
                                if anger.is_angry_at(target.entity_uuid).await {
                                    return true;
                                }
                                let universal_anger =
                                    world.level_info.load().game_rules.universal_anger;
                                anger.is_angry_at_all_players(universal_anger).await
                            }
                        },
                    ),
                )),
            );

            // Vanilla priority 4: `(target, level) -> !this.isBaby()`. The predicate ignores
            // the candidate fox and tests this bear's own age, so it closes over a weak
            // handle back to the bear rather than reading `target`.
            let baby_weak = mob_weak.clone();
            target_selector.add_goal(
                4,
                Box::new(ActiveTargetGoal::new(
                    &mob_arc.mob_entity,
                    &EntityType::FOX,
                    10,
                    true,
                    true,
                    Some(
                        move |_target: crate::entity::ai::target_predicate::TargetData,
                              _world: Arc<World>| {
                            let baby_weak = baby_weak.clone();
                            async move {
                                let Some(mob) = baby_weak.upgrade() else {
                                    return false;
                                };
                                mob.get_entity().age.load(Relaxed) >= 0
                            }
                        },
                    ),
                )),
            );

            target_selector.add_goal(5, ResetUniversalAngerTargetGoal::new(false));
        };

        mob_arc
    }

    #[must_use]
    pub fn is_standing(&self) -> bool {
        self.is_standing.load(Relaxed)
    }

    /// Vanilla `PolarBear::setStanding`.
    pub fn set_standing(&self, value: bool) {
        if self.is_standing.swap(value, Relaxed) != value {
            self.mob_entity.living_entity.entity.send_meta_data(
                &[Metadata::new(tracked_data::polar_bear::STANDING_ID, value)],
                None,
            );
        }
    }

    /// Vanilla `PolarBear::playWarningSound`.
    pub fn play_warning_sound(&self) {
        if self.warning_sound_ticks.load(Relaxed) <= 0 {
            self.mob_entity
                .living_entity
                .entity
                .play_sound(Sound::EntityPolarBearWarning);
            self.warning_sound_ticks.store(40, Relaxed);
        }
    }

    /// Vanilla `PolarBear.finalizeSpawn` supplies `AgeableMobGroupData(1.0F)`, so the first
    /// group member is adult and every later member is a baby (`PolarBear.java:244-251`,
    /// `AgeableMob.java:47-62`).
    pub fn finalize_spawn(&self, group_size: i32) {
        if should_spawn_as_baby(group_size) {
            self.set_baby(true);
        }
    }
}

#[must_use]
const fn should_spawn_as_baby(group_size: i32) -> bool {
    group_size > 0
}

impl AgeableMob for PolarBearEntity {
    fn get_ageable_data(&self) -> &AgeableData {
        &self.ageable_data
    }

    /// `PolarBear.BABY_DIMENSIONS` (`PolarBear.java:67-69`).
    fn baby_dimensions(&self) -> Option<EntityDimensions> {
        Some(EntityDimensions::new(0.7, 0.7, 0.34375))
    }
}

impl NBTStorage for PolarBearEntity {
    fn write_nbt<'a>(&'a self, nbt: &'a mut NbtCompound) -> NbtFuture<'a, ()> {
        Box::pin(async {
            self.mob_entity.living_entity.write_nbt(nbt).await;
            self.write_ageable_nbt(nbt);
            self.persistent_anger
                .write_nbt(
                    nbt,
                    self.mob_entity
                        .living_entity
                        .entity
                        .world
                        .load()
                        .get_world_age()
                        .await,
                )
                .await;
        })
    }

    fn read_nbt_non_mut<'a>(&'a self, nbt: &'a NbtCompound) -> NbtFuture<'a, ()> {
        Box::pin(async {
            self.mob_entity.living_entity.read_nbt_non_mut(nbt).await;
            self.read_ageable_nbt(nbt);
            self.persistent_anger
                .read_nbt(
                    nbt,
                    self.mob_entity
                        .living_entity
                        .entity
                        .world
                        .load()
                        .get_world_age()
                        .await,
                )
                .await;
        })
    }
}

impl Mob for PolarBearEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    /// `PolarBear.getAmbientSound` (`PolarBear.java:157-159`). Ambient sounds are
    /// emitted by the shared server-side `Mob::tick_ambient_sound` cadence.
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(
            if self.mob_entity.living_entity.entity.age.load(Relaxed) < 0 {
                Sound::EntityPolarBearAmbientBaby
            } else {
                Sound::EntityPolarBearAmbient
            },
        )
    }

    /// `PolarBear.playStepSound` (`PolarBear.java:171-174`). The shared living
    /// movement sound path calls this hook for grounded movement.
    fn get_step_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPolarBearStep)
    }

    fn persistent_anger(&self) -> Option<&PersistentAnger> {
        Some(&self.persistent_anger)
    }

    fn mob_tick<'a>(&'a self, _caller: &'a Arc<dyn EntityBase>) -> EntityBaseFuture<'a, ()> {
        Box::pin(async move {
            self.ageable_ai_step();
            self.persistent_anger.tick().await;

            // Vanilla `PolarBear::tick`: `if (warningSoundTicks > 0) warningSoundTicks--;`.
            let ticks = self.warning_sound_ticks.load(Relaxed);
            if ticks > 0 {
                self.warning_sound_ticks.store(ticks - 1, Relaxed);
            }

            // Simplified `NeutralMob::updatePersistentAnger(level, true)`: whenever this bear
            // currently has a live target (set by e.g. `PolarBearHurtByTargetGoal`), adopt it as
            // the anger target and (re)start the timer, mirroring `WolfEntity::mob_tick`.
            let current_target = self.mob_entity.target.lock().await.clone();
            if let Some(target) = current_target {
                let target_uuid = target.get_entity().entity_uuid;
                if !self.persistent_anger.is_angry_at(target_uuid).await {
                    self.persistent_anger.set_angry_at(Some(target_uuid)).await;
                    self.persistent_anger.start_timer();
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::should_spawn_as_baby;

    #[test]
    fn only_non_first_group_members_are_babies() {
        // `AgeableMob.finalizeSpawn` checks groupSize > 0 before the 1.0F baby chance
        // (`AgeableMob.java:54-61`).
        assert!(!should_spawn_as_baby(0));
        assert!(should_spawn_as_baby(1));
        assert!(should_spawn_as_baby(3));
    }
}

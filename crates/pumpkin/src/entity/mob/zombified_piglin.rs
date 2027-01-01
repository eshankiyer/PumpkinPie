use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicI32, Ordering::Relaxed},
};

use pumpkin_data::{
    attributes::Attributes,
    entity::EntityType,
    sound::{Sound, SoundCategory},
    tracked_data,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::boundingbox::{BoundingBox, EntityDimensions};
use rand::RngExt;

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::behavior::neutral::apply_targets,
    ai::goal::{
        destroy_egg::DestroyEggGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, revenge::RevengeGoal, spear_use::SpearUseGoal,
        wander_around::WanderAroundGoal, zombie_attack::ZombieAttackGoal,
    },
    ai::util::goal_utils,
    attributes::{Modifier, ModifierOperation, send_attribute_updates_for_living},
    mob::{
        Mob, MobEntity,
        neutral::{NeutralData, NeutralMob},
    },
};

/// Vanilla `ZombifiedPiglin.java:52-55`: `SPEED_MODIFIER_ATTACKING`, +0.05 `ADD_VALUE`
/// movement speed while angry.
const SPEED_MODIFIER_ATTACKING_ID: &str = "minecraft:attacking";
const SPEED_MODIFIER_ATTACKING: f64 = 0.05;

/// Vanilla `ZombifiedPiglin.java:56`: `FIRST_ANGER_SOUND_DELAY = rangeOfSeconds(0, 1)`.
const FIRST_ANGER_SOUND_DELAY_MAX_TICKS: i32 = 20;

/// Vanilla `ZombifiedPiglin.java:61-62`: `ALERT_INTERVAL = rangeOfSeconds(4, 6)`.
const ALERT_INTERVAL_MIN_TICKS: i32 = 4 * 20;
const ALERT_INTERVAL_MAX_TICKS: i32 = 6 * 20;

/// Vanilla `Zombie.java:72-75`: `SPEED_MODIFIER_BABY`, `ADD_MULTIPLIED_BASE` x0.5 while baby.
const SPEED_MODIFIER_BABY_ID: &str = "minecraft:baby";
const SPEED_MODIFIER_BABY_AMOUNT: f64 = 0.5;

/// Vanilla `ZombifiedPiglin.java:60-62`: `BABY_DIMENSIONS`, 0.49 x 0.98, eye height 0.78.
const BABY_DIMENSIONS: EntityDimensions = EntityDimensions {
    width: 0.49,
    height: 0.98,
    eye_height: 0.78,
    fixed: false,
};

pub struct ZombifiedPiglinEntity {
    pub mob_entity: MobEntity,
    neutral_data: NeutralData,
    play_first_anger_sound_in: AtomicI32,
    ticks_until_next_alert: AtomicI32,
    speed_boosted: AtomicBool,
    /// Vanilla `Zombie::isBaby` (`Zombie.java:173-176`): a permanent synced flag, never
    /// aged up. `Entity::age` cannot stand in for it -- it is a tick counter, not a
    /// breeding age, and nothing ever increments it for this mob.
    is_baby: AtomicBool,
}

impl ZombifiedPiglinEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let piglin = Self {
            mob_entity,
            neutral_data: NeutralData::default(),
            play_first_anger_sound_in: AtomicI32::new(0),
            ticks_until_next_alert: AtomicI32::new(0),
            speed_boosted: AtomicBool::new(false),
            is_baby: AtomicBool::new(false),
        };
        let mob_arc = Arc::new(piglin);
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

            // Vanilla `ZombifiedPiglin.java:72-74` registers only spear use, zombie attack,
            // and water-avoiding random stroll in the goal selector.
            goal_selector.add_goal(1, SpearUseGoal::new(1.0, 1.0, 10.0, 2.0));
            goal_selector.add_goal(2, ZombieAttackGoal::new(1.0, false));
            goal_selector.add_goal(7, Box::new(WanderAroundGoal::new_water_avoiding(1.0)));
            // Inherited `Zombie.registerGoals` (`Zombie.java:112-117`): turtle egg trampling at 4,
            // look at player and random look around at 8 (no `MoveThroughVillageGoal`: the
            // piglin's `addBehaviourGoals` override omits it).
            goal_selector.add_goal(4, DestroyEggGoal::new(1.0, 3));
            goal_selector.add_goal(
                8,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(8, Box::new(RandomLookAroundGoal::default()));

            let mut target_selector = mob_arc
                .mob_entity
                .target_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Zombified piglins are neutral: vanilla `ZombifiedPiglin.java:75-77` registers no
            // unconditional player target, only `HurtByTargetGoal(this).setAlertOthers()` plus
            // the anger-gated player target below.
            target_selector.add_goal(1, Box::new(RevengeGoal::new(true).alerting_others()));

            // Vanilla `ZombifiedPiglin.java:76-77`: a player only while holding a grudge, which
            // re-acquires them after the melee target is lost, plus the universal-anger reset.
            apply_targets(&mut target_selector, &mob_arc.mob_entity, 2, 3, true);
        };

        mob_arc
    }

    /// Vanilla `Zombie::isBaby` (`Zombie.java:173-176`).
    #[must_use]
    pub fn is_baby(&self) -> bool {
        self.is_baby.load(Relaxed)
    }

    /// Vanilla `Zombie::setBaby` (`Zombie.java:187-197`) together with the
    /// `onSyncedDataUpdated` reaction to `DATA_BABY_ID` (`Zombie.java:199-206`): publishes
    /// the synced flag, swaps the `minecraft:baby` movement-speed modifier and resizes the
    /// hitbox. Babyhood is permanent, so this never ages back up.
    pub fn set_baby(&self, baby: bool) {
        self.mob_entity
            .set_baby_flag(&self.is_baby, tracked_data::zombie::DATA_BABY_ID, baby);
        let living = &self.mob_entity.living_entity;
        let entity = &living.entity;
        living.update_attribute(&Attributes::MOVEMENT_SPEED, |instance| {
            instance.remove_modifier(SPEED_MODIFIER_BABY_ID);
            if baby {
                instance.add_or_update_transient_modifier(Modifier {
                    id: SPEED_MODIFIER_BABY_ID.to_string(),
                    amount: SPEED_MODIFIER_BABY_AMOUNT,
                    operation: ModifierOperation::MultiplyBase,
                });
            }
        });
        send_attribute_updates_for_living(living, vec![Attributes::MOVEMENT_SPEED]);

        let dimensions = if baby {
            BABY_DIMENSIONS
        } else {
            EntityDimensions::new(
                entity.entity_type.dimension[0],
                entity.entity_type.dimension[1],
                entity.entity_type.eye_height,
            )
        };
        entity.base_dimension.store(dimensions);
        entity.entity_dimension.store(dimensions);
        let pos = entity.pos.load();
        entity
            .bounding_box
            .store(BoundingBox::new_from_pos(pos.x, pos.y, pos.z, &dimensions));
    }

    /// Vanilla `ZombifiedPiglin.java:98-108`: a transient +0.05 movement speed modifier held
    /// exactly while angry. A baby never gains it.
    fn update_attacking_speed(&self) {
        let living = &self.mob_entity.living_entity;

        if self.is_angry() {
            if !self.is_baby() && !self.speed_boosted.swap(true, Relaxed) {
                living.update_attribute(&Attributes::MOVEMENT_SPEED, |inst| {
                    inst.add_or_replace_modifier(Modifier {
                        id: SPEED_MODIFIER_ATTACKING_ID.to_string(),
                        amount: SPEED_MODIFIER_ATTACKING,
                        operation: ModifierOperation::Add,
                    });
                });
                send_attribute_updates_for_living(living, vec![Attributes::MOVEMENT_SPEED]);
            }
            self.maybe_play_first_anger_sound();
        } else if self.speed_boosted.swap(false, Relaxed) {
            living.update_attribute(&Attributes::MOVEMENT_SPEED, |inst| {
                inst.remove_modifier(SPEED_MODIFIER_ATTACKING_ID);
            });
            send_attribute_updates_for_living(living, vec![Attributes::MOVEMENT_SPEED]);
        }
    }

    /// Vanilla `ZombifiedPiglin.java:118-125` plus `playAngerSound` at `:151-153`. Vanilla's
    /// pitch is `getVoicePitch() * 1.8`, where `getVoicePitch` is randomized per call; Pumpkin
    /// has no voice-pitch model, so the unrandomized `1.0` base is used.
    fn maybe_play_first_anger_sound(&self) {
        if self
            .play_first_anger_sound_in
            .fetch_update(Relaxed, Relaxed, |ticks| (ticks > 0).then_some(ticks - 1))
            == Ok(1)
        {
            let entity = &self.mob_entity.living_entity.entity;
            entity.world.load().play_sound_fine(
                Sound::EntityZombifiedPiglinAngry,
                SoundCategory::Hostile,
                &entity.pos.load(),
                2.0,
                1.8,
            );
        }
    }

    /// Vanilla `ZombifiedPiglin.java:127-137`: every 4-6 seconds, if the current target is in
    /// line of sight, spread it to the pack.
    fn maybe_alert_others(&self, target: &Arc<dyn EntityBase>) {
        if self
            .ticks_until_next_alert
            .fetch_update(Relaxed, Relaxed, |ticks| (ticks > 0).then_some(ticks - 1))
            .is_ok()
        {
            return;
        }

        if self.has_line_of_sight(target) {
            self.alert_others(target);
        }

        self.ticks_until_next_alert.store(
            rand::rng().random_range(ALERT_INTERVAL_MIN_TICKS..=ALERT_INTERVAL_MAX_TICKS),
            Relaxed,
        );
    }

    fn has_line_of_sight(&self, target: &Arc<dyn EntityBase>) -> bool {
        self.mob_entity.has_line_of_sight(target.as_ref())
    }

    /// Vanilla `ZombifiedPiglin.alertOthers` (`ZombifiedPiglin.java:139-149`): hand this piglin's
    /// target to every nearby zombified piglin that has none of its own.
    fn alert_others(&self, target: &Arc<dyn EntityBase>) {
        for other in goal_utils::nearby_same_type(self) {
            let Some(other_mob) = other.get_mob() else {
                continue;
            };
            if other_mob.get_mob_entity().get_target().is_none()
                && !other.is_allied_to(target.as_ref())
            {
                other_mob.set_mob_target(Some(target.clone()));
            }
        }
    }
}

impl NeutralMob for ZombifiedPiglinEntity {
    fn get_neutral_data(&self) -> &NeutralData {
        &self.neutral_data
    }

    fn updates_anger_in_ai_step(&self) -> bool {
        true
    }
}

impl NBTStorage for ZombifiedPiglinEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_anger_nbt(nbt);
        // `Zombie::addAdditionalSaveData` (`Zombie.java:399-405`).
        nbt.put_bool("IsBaby", self.is_baby());
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.read_anger_nbt(nbt);
        // `Zombie::readAdditionalSaveData` (`Zombie.java:407-419`).
        self.set_baby(nbt.get_bool("IsBaby").unwrap_or(false));
    }
}

impl Mob for ZombifiedPiglinEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn spawn_as_baby(&self) -> bool {
        self.set_baby(true);
        true
    }

    fn as_neutral(&self) -> Option<&dyn NeutralMob> {
        Some(self)
    }

    /// Vanilla `ZombifiedPiglin.isPreventingPlayerRest` (`ZombifiedPiglin.java:240-242`)
    /// delegates to `NeutralMob.isAngryAt`, which returns false when `!canAttack(entity)`
    /// (e.g. an invulnerable player or Peaceful), before the universal-anger and
    /// specific-grudge checks. `universal_anger` is read from the world by
    /// `is_angry_at`, the same source the caller passes it from.
    fn is_preventing_player_rest(&self, player_uuid: uuid::Uuid, _universal_anger: bool) -> bool {
        let world = self.get_entity().world.load();
        let Some(player) = world.get_player_by_uuid(player_uuid) else {
            return false;
        };
        self.is_angry_at(player.as_ref(), &world)
    }

    /// Vanilla `ZombifiedPiglin.getAmbientSound` (`ZombifiedPiglin.java:224-227`).
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(if self.is_angry() {
            Sound::EntityZombifiedPiglinAngry
        } else {
            Sound::EntityZombifiedPiglinAmbient
        })
    }

    /// Vanilla `ZombifiedPiglin.java:156-163`: a `null -> non-null` target transition arms the
    /// one-shot anger sound and the first pack-alert interval.
    fn set_mob_target(&self, target: Option<Arc<dyn EntityBase>>) {
        let target = self.as_valid_target(target);
        let mut mob_target = self
            .mob_entity
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if mob_target.is_none() && target.is_some() {
            let mut rng = rand::rng();
            self.play_first_anger_sound_in.store(
                rng.random_range(0..=FIRST_ANGER_SOUND_DELAY_MAX_TICKS),
                Relaxed,
            );
            self.ticks_until_next_alert.store(
                rng.random_range(ALERT_INTERVAL_MIN_TICKS..=ALERT_INTERVAL_MAX_TICKS),
                Relaxed,
            );
        }
        *mob_target = target;
    }

    /// Mirrors `ZombifiedPiglin.customServerAiStep` (`ZombifiedPiglin.java:98-116`), in order.
    fn mob_tick(&self, _caller: &dyn EntityBase) {
        self.update_attacking_speed();
        self.update_persistent_anger();

        let target = self
            .mob_entity
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(target) = target {
            self.maybe_alert_others(&target);
        }
    }
}

#[cfg(test)]
mod tests {
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::{Difficulty, math::vector3::Vector3};

    use super::ZombifiedPiglinEntity;
    use crate::entity::mob::Mob;
    use crate::entity::mob::neutral::NeutralMob;
    use crate::entity::{Entity, NBTStorage};
    use crate::world::test_support::{test_player, test_server};

    #[tokio::test(flavor = "multi_thread")]
    async fn a_grudge_does_not_block_sleep_when_the_player_cannot_be_attacked() {
        let (_directory, _server, world) = test_server().await;
        let player = test_player(&world, "Steve").await;
        let piglin = ZombifiedPiglinEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::ZOMBIFIED_PIGLIN,
        ));
        piglin.set_persistent_anger_target(Some(player.gameprofile.id));

        // Attackable: the specific grudge blocks sleep.
        assert!(piglin.is_preventing_player_rest(player.gameprofile.id, false));

        // Invulnerable: `canAttack` is false, so the grudge no longer blocks sleep.
        player
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable = true;
        assert!(!piglin.is_preventing_player_rest(player.gameprofile.id, false));
        player
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable = false;

        // Peaceful: `canAttack` is false for players, so the grudge no longer blocks sleep.
        world.set_difficulty(Difficulty::Peaceful);
        assert!(!piglin.is_preventing_player_rest(player.gameprofile.id, false));
    }

    /// Babyhood is a permanent `Zombie`-style flag, not an age: `spawn_as_baby` must
    /// shrink the hitbox and survive an NBT round-trip, and an adult must not be baby.
    #[tokio::test(flavor = "multi_thread")]
    async fn spawn_as_baby_sets_a_permanent_baby_flag_and_nbt() {
        let (_directory, _server, world) = test_server().await;
        let make = |world: &std::sync::Arc<crate::world::World>| {
            ZombifiedPiglinEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::ZOMBIFIED_PIGLIN,
            ))
        };

        let adult = make(&world);
        assert!(!adult.is_baby());

        let baby = make(&world);
        assert!(baby.spawn_as_baby());
        assert!(baby.is_baby());
        assert_eq!(
            baby.mob_entity
                .living_entity
                .entity
                .entity_dimension
                .load()
                .height,
            0.98
        );

        let mut nbt = pumpkin_nbt::compound::NbtCompound::new();
        NBTStorage::write_nbt(&*baby, &mut nbt);
        assert_eq!(nbt.get_bool("IsBaby"), Some(true));

        let loaded = make(&world);
        loaded.read_nbt_non_mut(&nbt);
        assert!(loaded.is_baby());
        assert_eq!(
            loaded
                .mob_entity
                .living_entity
                .entity
                .entity_dimension
                .load()
                .height,
            0.98
        );
    }
}

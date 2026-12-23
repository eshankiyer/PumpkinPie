use std::sync::{Arc, Weak};

use pumpkin_data::{
    damage::DamageType,
    entity::EntityType,
    sound::{Sound, SoundCategory},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::Difficulty;

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::goal::{
        active_target::ActiveTargetGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, melee_attack::MeleeAttackGoal, open_door::OpenDoorGoal,
        swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    mob::{
        Mob, MobEntity, piglin_shared,
        zombification::{self, ZombificationTimer},
        zombified_piglin::ZombifiedPiglinEntity,
    },
};

pub struct PiglinBruteEntity {
    pub mob_entity: MobEntity,
    /// `AbstractPiglin.timeInOverworld`/`IsImmuneToZombification`
    /// (`AbstractPiglin.java:26-33`); brutes inherit the whole conversion path unchanged
    /// apart from the sound (`PiglinBrute.java:141-144`).
    zombification: ZombificationTimer,
}

impl PiglinBruteEntity {
    /// `PiglinBrute` constructor: `this.xpReward = 20` (`PiglinBrute.java:46`).
    pub const XP_REWARD: u32 = 20;

    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let piglin = Self {
            mob_entity,
            zombification: ZombificationTimer::new(),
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

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(1, Box::new(OpenDoorGoal::new(true)));
            goal_selector.add_goal(2, Box::new(MeleeAttackGoal::new(1.0, true)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let mut target_selector = mob_arc
                .mob_entity
                .target_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Retaliation is `PiglinBruteAi.wasHurtBy`, handled in `on_damage` below (it skips
            // piglin attackers, which a generic revenge goal would not).
            // Piglin brutes are always hostile to players (even with gold armor)
            target_selector.add_goal(
                1,
                ActiveTargetGoal::with_default(&mob_arc.mob_entity, &EntityType::PLAYER, true),
            );
            target_selector.add_goal(
                2,
                ActiveTargetGoal::with_default(
                    &mob_arc.mob_entity,
                    &EntityType::WITHER_SKELETON,
                    true,
                ),
            );
            target_selector.add_goal(
                2,
                ActiveTargetGoal::with_default(&mob_arc.mob_entity, &EntityType::WITHER, true),
            );
        };

        mob_arc
    }

    /// `AbstractPiglin.isImmuneToZombification` (`AbstractPiglin.java:55-57`).
    #[must_use]
    pub fn is_immune_to_zombification(&self) -> bool {
        self.zombification.is_immune()
    }

    /// `AbstractPiglin.setImmuneToZombification` (`AbstractPiglin.java:51-53`): updates the
    /// synced `DATA_IMMUNE_TO_ZOMBIFICATION` flag.
    pub fn set_immune_to_zombification(&self, immune: bool) {
        self.zombification.set_immune(immune);
        self.mob_entity.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::piglin_brute::DATA_IMMUNE_TO_ZOMBIFICATION,
            immune,
        );
    }
}

impl NBTStorage for PiglinBruteEntity {
    /// `AbstractPiglin.addAdditionalSaveData` (`AbstractPiglin.java:65-70`).
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        self.zombification.write_nbt(nbt);
    }

    /// `AbstractPiglin.readAdditionalSaveData` (`AbstractPiglin.java:72-78`).
    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        self.zombification.read_nbt(nbt);
        self.mob_entity.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::piglin_brute::DATA_IMMUNE_TO_ZOMBIFICATION,
            self.zombification.is_immune(),
        );
    }
}

impl Mob for PiglinBruteEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    /// `PiglinBrute.getAmbientSound` (`PiglinBrute.java:117-120`).
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPiglinBruteAmbient)
    }

    /// `PiglinBrute.getHurtSound` (`PiglinBrute.java:122-125`).
    fn get_hurt_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPiglinBruteHurt)
    }

    /// `PiglinBrute.playStepSound` (`PiglinBrute.java:132-135`).
    fn get_step_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPiglinBruteStep)
    }

    fn get_base_experience_reward(&self) -> u32 {
        Self::XP_REWARD
    }

    /// `PiglinBruteAi.wasHurtBy`: unlike `Piglin`, brutes have no baby-flee or
    /// hoglin-outnumbered branch -- any non-piglin attacker is retaliated against
    /// directly via the same `maybeRetaliate`/`broadcastAngerTarget` piglins use.
    fn on_damage(
        &self,
        _damage_type: DamageType,
        _direct: Option<&dyn EntityBase>,
        source: Option<&dyn EntityBase>,
    ) {
        // `PiglinBrute.hurtServer` (`PiglinBrute.java:110`): only a living causing entity.
        if let Some(source) = source.filter(|s| s.get_living_entity().is_some()) {
            if source.get_entity().entity_type.id == EntityType::PIGLIN.id
                || source.get_entity().entity_type.id == EntityType::PIGLIN_BRUTE.id
            {
                return;
            }
            piglin_shared::retaliate_and_alert_piglins(self, source);
        }
    }

    /// `AbstractPiglin.customServerAiStep` (`AbstractPiglin.java:80-96`): the overworld
    /// zombification timer, with `PiglinBrute.playConvertedSound`
    /// (`PiglinBrute.java:141-144`) for the conversion sound.
    fn mob_tick(&self, _caller: &dyn EntityBase) {
        // `PiglinBruteAi.maybePlayActivitySound` (`PiglinBruteAi.java:150-161`) is
        // reached from `PiglinBrute.customServerAiStep` (`PiglinBrute.java:92-100`).
        if self.mob_entity.get_target().is_some() && rand::random::<f32>() < 0.0125 {
            let entity = &self.mob_entity.living_entity.entity;
            entity.world.load().play_sound_fine(
                Sound::EntityPiglinBruteAngry,
                SoundCategory::Hostile,
                &entity.pos.load(),
                1.0,
                1.0,
            );
        }

        if self.zombification.tick(&self.mob_entity) {
            if self
                .mob_entity
                .living_entity
                .entity
                .world
                .load()
                .level_info
                .load()
                .difficulty
                != Difficulty::Peaceful
            {
                zombification::play_converted_sound(
                    &self.mob_entity,
                    Sound::EntityPiglinBruteConvertedToZombified,
                );
            }
            zombification::convert_to(
                &self.mob_entity,
                &EntityType::ZOMBIFIED_PIGLIN,
                true,
                ZombifiedPiglinEntity::new,
            );
        }
    }
}

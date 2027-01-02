use std::sync::{Arc, Weak};

use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::EntityType;
use pumpkin_data::potion::Effect;
use pumpkin_data::sound::Sound;
use pumpkin_util::difficulty::Difficulty;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;
use uuid::Uuid;

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::goal::{
        Controls, Goal,
        active_target::{ActiveTargetGoal, TargetCondition},
        avoid_entity::AvoidEntityGoal,
        look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal,
        revenge::RevengeGoal,
        spider_attack::SpiderAttackGoal as SharedSpiderAttackGoal,
        swim::SwimGoal,
        wander_around::WanderAroundGoal,
    },
    mob::{
        Mob, MobEntity,
        equipment::RegionalDifficulty,
        spawn::{SpawnGroupData, finalize_spawn},
    },
    r#type::from_type,
};
use crate::world::World;

/// Vanilla `Spider.SpiderAttackGoal` (`Spider.java:191-209`): the shared
/// upstream melee goal, which drops the target in daylight via the
/// light-level-dependent magic value, plus the fork's `!isVehicle()` gate
/// on `canUse`. Vanilla passes `pauseWhenMobIdle = true`.
struct SpiderAttackGoal {
    melee: Box<SharedSpiderAttackGoal>,
}

impl SpiderAttackGoal {
    fn new() -> Self {
        Self {
            melee: SharedSpiderAttackGoal::new(1.0, true),
        }
    }
}

impl Goal for SpiderAttackGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        self.melee.can_start(mob) && !mob.get_entity().is_vehicle()
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.melee.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.melee.start(mob);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.melee.stop(mob);
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.melee.tick(mob);
    }

    fn should_run_every_tick(&self) -> bool {
        self.melee.should_run_every_tick()
    }

    fn controls(&self) -> Controls {
        self.melee.controls()
    }
}

struct SpiderTargetGoal {
    inner: Box<ActiveTargetGoal>,
}

impl SpiderTargetGoal {
    fn new(mob: &MobEntity, target_type: &'static EntityType) -> Self {
        Self {
            inner: ActiveTargetGoal::with_default(mob, target_type, true)
                .when(TargetCondition::NoDaylight),
        }
    }

    /// Vanilla `Spider.SpiderTargetGoal.canUse` (`Spider.java:232-237`):
    /// no targeting once the light-level-dependent magic value reaches
    /// 0.5, which is what `is_in_daylight` checks.
    fn is_dark(mob: &dyn Mob) -> bool {
        !mob.get_mob_entity().is_in_daylight()
    }
}

impl Goal for SpiderTargetGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if !Self::is_dark(mob) {
            self.inner.set_target(None);
            return false;
        }
        self.inner.can_start(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        Self::is_dark(mob) && self.inner.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.inner.start(mob);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.inner.stop(mob);
    }

    fn controls(&self) -> Controls {
        self.inner.controls()
    }
}

struct SpiderLeapGoal;

impl Goal for SpiderLeapGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let entity = &mob.get_mob_entity().living_entity.entity;
        if !entity.on_ground.load(std::sync::atomic::Ordering::Relaxed)
            || mob.get_random().random_range(0..5) != 0
        {
            return false;
        }
        let Some(target) = mob
            .get_mob_entity()
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return false;
        };
        let distance = entity
            .pos
            .load()
            .squared_distance_to_vec(&target.get_entity().pos.load());
        (4.0..=16.0).contains(&distance)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        !mob.get_mob_entity()
            .living_entity
            .entity
            .on_ground
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn start(&mut self, mob: &dyn Mob) {
        let entity = &mob.get_mob_entity().living_entity.entity;
        let Some(target) = mob
            .get_mob_entity()
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let target_pos = target.get_entity().pos.load();
        let pos = entity.pos.load();
        let delta = Vector3::new(target_pos.x - pos.x, 0.0, target_pos.z - pos.z);
        if delta.length_squared() <= 1.0e-7 {
            return;
        }
        let movement = delta.normalize() * 0.4 + entity.velocity.load() * 0.2;
        entity.set_velocity(Vector3::new(movement.x, 0.4, movement.z));
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::JUMP
    }
}

pub struct SpiderEntity {
    pub mob_entity: MobEntity,
}

impl SpiderEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        mob_entity.navigator.lock().unwrap().set_wall_climber(true);
        let spider = Self { mob_entity };
        let mob_arc = Arc::new(spider);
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
            let mut target_selector = mob_arc
                .mob_entity
                .target_selector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            goal_selector.add_goal(1, Box::new(SwimGoal::default()));
            // Spider.java:59: `AvoidEntityGoal<>(this, Armadillo.class, 6.0F, 1.0, 1.2,
            // entity -> !((Armadillo)entity).isScared())`. Also covers CaveSpider, which
            // shares this goal selector via `SpiderEntity::new`. The `!isScared()` predicate
            // is not ported: Pumpkin's ArmadilloEntity does not expose curl/scare state
            // outside `ArmadilloCurlUpGoal`'s own private field, so it is deferred.
            // Priorities 3/4 below (leap/attack) are bumped by one from their prior 2/3 to
            // keep vanilla's exact ordering (Float=1, Avoid=2, Leap=3, Attack=4) now that
            // priority 2 is taken by this goal.
            goal_selector.add_goal(
                2,
                Box::new(AvoidEntityGoal::new(&EntityType::ARMADILLO, 6.0, 1.0, 1.2)),
            );
            goal_selector.add_goal(3, Box::new(SpiderLeapGoal));
            goal_selector.add_goal(4, Box::new(SpiderAttackGoal::new()));
            // Spider.java:62: `WaterAvoidingRandomStrollGoal(this, 0.8)`.
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new_water_avoiding(0.8)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(6, Box::new(RandomLookAroundGoal::default()));

            target_selector.add_goal(1, Box::new(RevengeGoal::new(true)));
            target_selector.add_goal(
                2,
                Box::new(SpiderTargetGoal::new(
                    &mob_arc.mob_entity,
                    &EntityType::PLAYER,
                )),
            );
            target_selector.add_goal(
                3,
                Box::new(SpiderTargetGoal::new(
                    &mob_arc.mob_entity,
                    &EntityType::IRON_GOLEM,
                )),
            );
        };

        mob_arc
    }
}

impl NBTStorage for SpiderEntity {}

/// Vanilla `Spider.finalizeSpawn` (also used by the cave spider): a skeleton jockey,
/// and on hard difficulty a random effect shared by the whole spawn group.
pub fn finalize_spider_spawn(
    mob: &MobEntity,
    world: &Arc<World>,
    group_data: Option<SpawnGroupData>,
) -> Option<SpawnGroupData> {
    mob.finalize_spawn_base();
    let mut rng = rand::rng();
    let entity = &mob.living_entity.entity;
    let pos = entity.pos.load();

    if rng.random_range(0..100) == 0 {
        let skeleton = from_type(&EntityType::SKELETON, pos, world, Uuid::new_v4());
        skeleton.get_entity().set_rotation(entity.yaw.load(), 0.0);
        finalize_spawn(&skeleton, world, None);
        mob.add_pending_rider(skeleton);
    }

    let group_data = group_data.unwrap_or_else(|| {
        let difficulty = RegionalDifficulty::at(world, pos);
        let effect = (difficulty.base_difficulty == Difficulty::Hard
            && rng.random::<f32>() < 0.1 * difficulty.special_multiplier)
            .then(|| match rng.random_range(0..5) {
                0 | 1 => &StatusEffect::SPEED,
                2 => &StatusEffect::STRENGTH,
                3 => &StatusEffect::REGENERATION,
                _ => &StatusEffect::INVISIBILITY,
            });
        SpawnGroupData::SpiderEffects(effect)
    });

    let SpawnGroupData::SpiderEffects(effect) = &group_data;
    if let Some(effect_type) = effect {
        mob.living_entity.add_effect(Effect {
            effect_type,
            duration: -1,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        });
    }
    Some(group_data)
}

impl Mob for SpiderEntity {
    fn finalize_spawn(
        &self,
        world: &Arc<World>,
        group_data: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        finalize_spider_spawn(&self.mob_entity, world, group_data)
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    /// `Spider.playStepSound` (`Spider.java:108-111`) ignores the block and plays
    /// `SPIDER_STEP` at `0.15` volume and `1.0` pitch, which is the default step volume.
    fn get_step_sound(&self) -> Option<Sound> {
        Some(Sound::EntitySpiderStep)
    }
}

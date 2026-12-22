use std::sync::{
    Arc, Weak,
    atomic::{AtomicI8, Ordering},
};

use pumpkin_data::entity::EntityType;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;

use crate::entity::{
    Entity, NBTStorage,
    ai::goal::{
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal,
        nearest_hostile_target::NearestHostileTargetGoal,
        ranged_snowball_attack::RangedSnowballAttackGoal, wander_around::WanderAroundGoal,
    },
    item::ItemEntity,
    mob::{Mob, MobEntity},
    player::Player,
};
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};

pub struct SnowGolemEntity {
    pub mob_entity: MobEntity,
    pumpkin_flags: AtomicI8,
}

impl SnowGolemEntity {
    /// Vanilla `SnowGolem.hasPumpkin` (`SnowGolem.java:164-166`).
    #[must_use]
    pub fn has_pumpkin(&self) -> bool {
        self.pumpkin_flags.load(Ordering::Relaxed) & 16 != 0
    }

    /// Vanilla `SnowGolem.setPumpkin` (`SnowGolem.java:168-175`).
    pub fn set_pumpkin(&self, pumpkin: bool) {
        let next = if pumpkin {
            self.pumpkin_flags.fetch_or(16, Ordering::Relaxed) | 16
        } else {
            self.pumpkin_flags.fetch_and(!16, Ordering::Relaxed) & !16
        };
        self.mob_entity
            .living_entity
            .entity
            .set_synced_data(pumpkin_data::tracked_data::snow_golem::PUMPKIN_ID, next);
    }

    /// Vanilla `SnowGolem.readyForShearing` (`SnowGolem.java:159-162`).
    #[must_use]
    pub fn ready_for_shearing(&self) -> bool {
        self.has_pumpkin()
    }

    /// Vanilla `SnowGolem.shear` (`SnowGolem.java:153-157`): plays the shear sound, removes the
    /// pumpkin and drops the `shear/snow_golem` loot (one carved pumpkin) at eye height via
    /// `spawnAtLocation(level, drop, getEyeHeight())`, which offsets only Y
    /// (`Entity.java:2235-2248`).
    pub fn shear(&self, world: &Arc<World>) {
        let entity = &self.mob_entity.living_entity.entity;
        let pos = entity.pos.load();
        world.play_sound(Sound::EntitySnowGolemShear, SoundCategory::Players, &pos);
        self.set_pumpkin(false);
        let drop_pos = Vector3::new(pos.x, pos.y + entity.get_eye_height(), pos.z);
        let item_entity = Arc::new(ItemEntity::new(
            Entity::new(world.clone(), drop_pos, &EntityType::ITEM),
            ItemStack::new(1, &Item::CARVED_PUMPKIN),
        ));
        world.spawn_entity(item_entity);
    }

    /// Vanilla `SnowGolem.getLeashOffset` (`SnowGolem.java:192-195`).
    #[must_use]
    pub fn get_leash_offset(&self) -> Vector3<f64> {
        let entity = &self.mob_entity.living_entity.entity;
        let dimensions = entity.entity_dimension.load();
        Vector3::new(
            0.0,
            entity.get_eye_height() * 0.75,
            f64::from(dimensions.width) * 0.4,
        )
    }

    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let snow_golem = Self {
            mob_entity,
            pumpkin_flags: AtomicI8::new(16),
        };
        let mob_arc = Arc::new(snow_golem);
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

            // `SnowGolem.java`'s `registerGoals`: priorities 1 (attack), 2 (wander), 3 (look at
            // player), 4 (random look around).
            goal_selector.add_goal(1, Box::new(RangedSnowballAttackGoal::new(20, 10.0)));
            goal_selector.add_goal(
                2,
                Box::new(WanderAroundGoal::new_water_avoiding_with_probability(
                    1.0, 0.00001,
                )),
            );
            goal_selector.add_goal(
                3,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(4, Box::new(RandomLookAroundGoal::default()));

            // `SnowGolem.java`'s `targetSelector.addGoal(1, new NearestAttackableTargetGoal<>(
            // this, Mob.class, 10, true, false, (target, level) -> target instanceof Enemy))`
            // -- any hostile mob (including creepers), not just zombies.
            target_selector.add_goal(
                1,
                NearestHostileTargetGoal::new_for_snow_golem(&mob_arc.mob_entity),
            );
        };

        mob_arc
    }
}

impl NBTStorage for SnowGolemEntity {
    /// `SnowGolem.addAdditionalSaveData` (`SnowGolem.java:74-78`).
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        nbt.put_bool("Pumpkin", self.has_pumpkin());
    }

    /// `SnowGolem.readAdditionalSaveData` (`SnowGolem.java:80-84`): a missing tag means a
    /// pumpkin is worn.
    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        self.set_pumpkin(nbt.get_bool("Pumpkin").unwrap_or(true));
    }
}

impl Mob for SnowGolemEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    /// Vanilla `SnowGolem.getAmbientSound` (`SnowGolem.java:178-180`), overriding
    /// `AbstractGolem`'s silent default.
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(Sound::EntitySnowGolemAmbient)
    }

    /// `SnowGolem.isSensitiveToWater` (`SnowGolem.java:86-88`).
    fn mob_is_sensitive_to_water(&self) -> bool {
        true
    }

    /// `SnowGolem.mobInteract` (`SnowGolem.java:137-150`): shears on a pumpkin-wearing golem
    /// shear it, emit `GameEvent.SHEAR` and damage the shears; anything else passes.
    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        // Vanilla `Mob.interact` runs `Entity.interact` (leash / unleash / cut leash) before
        // `mobInteract`, so a lead on a snow golem is handled before the shears branch.
        if self
            .mob_entity
            .mob_interact(player, item_stack, self.can_be_leashed())
        {
            return true;
        }
        if item_stack.item.id != Item::SHEARS.id || !self.ready_for_shearing() {
            return false;
        }
        let world = self.mob_entity.living_entity.entity.world.load();
        self.shear(&world);
        emit_game_event(
            &world,
            &GameEvent::Shear,
            self.mob_entity.living_entity.entity.pos.load(),
            &GameEventContext::of_entity(player.clone()),
        );
        // `hurtAndBreak` is a no-op for players with infinite materials (creative).
        let _ = item_stack.damage_item_unless_creative(player.gamemode.load(), 1);
        true
    }
}

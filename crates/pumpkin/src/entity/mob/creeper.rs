use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicI32, Ordering},
};

use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{
    entity::EntityType,
    item::Item,
    sound::{Sound, SoundCategory},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::{codec::var_int::VarInt, java::client::play::Metadata};

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ai::goal::{
        active_target::ActiveTargetGoal, avoid_entity::AvoidEntityGoal,
        creeper_ignite::CreeperIgniteGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, melee_attack::MeleeAttackGoal, revenge::RevengeGoal,
        swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity},
    player::Player,
};
use crate::world::game_event::{GameEventContext, emit_game_event};

const DEFAULT_FUSE_TIME: i32 = 30;
const DEFAULT_EXPLOSION_RADIUS: i32 = 3;

fn can_attack_target(entity_type: &EntityType) -> bool {
    entity_type != &EntityType::GHAST
}

fn can_set_target(entity_type: &EntityType) -> bool {
    entity_type != &EntityType::GOAT && can_attack_target(entity_type)
}

pub struct CreeperEntity {
    pub mob_entity: MobEntity,
    pub fuse_speed: AtomicI32,
    pub current_fuse_time: AtomicI32,
    pub last_fuse_time: AtomicI32,
    pub fuse_time: AtomicI32,
    pub explosion_radius: AtomicI32,
    pub ignited: AtomicBool,
    pub charged: AtomicBool,
}

impl CreeperEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let entity = Self {
            mob_entity,
            fuse_speed: AtomicI32::new(-1),
            current_fuse_time: AtomicI32::new(0),
            last_fuse_time: AtomicI32::new(0),
            fuse_time: AtomicI32::new(DEFAULT_FUSE_TIME),
            explosion_radius: AtomicI32::new(DEFAULT_EXPLOSION_RADIUS),
            ignited: AtomicBool::new(false),
            charged: AtomicBool::new(false),
        };
        let mob_arc = Arc::new(entity);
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
            goal_selector.add_goal(2, Box::new(CreeperIgniteGoal::new(mob_arc.clone())));
            // Creeper.java:67-68: `AvoidEntityGoal<>(this, Ocelot.class, 6.0F, 1.0, 1.2)` /
            // `AvoidEntityGoal<>(this, Cat.class, 6.0F, 1.0, 1.2)`.
            goal_selector.add_goal(
                3,
                Box::new(AvoidEntityGoal::new(&EntityType::OCELOT, 6.0, 1.0, 1.2)),
            );
            goal_selector.add_goal(
                3,
                Box::new(AvoidEntityGoal::new(&EntityType::CAT, 6.0, 1.0, 1.2)),
            );
            goal_selector.add_goal(4, Box::new(MeleeAttackGoal::new(1.0, false)));
            // Creeper.java:70: `WaterAvoidingRandomStrollGoal(this, 0.8)`.
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new_water_avoiding(0.8)));

            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(6, Box::new(RandomLookAroundGoal::default()));

            target_selector.add_goal(
                1,
                ActiveTargetGoal::with_default(&mob_arc.mob_entity, &EntityType::PLAYER, true),
            );
            target_selector.add_goal(2, Box::new(RevengeGoal::new(true)));
        };

        mob_arc
    }

    pub fn set_fuse_speed(&self, speed: i32) {
        // Vanilla keeps this in synched entity data, which only marks the entry dirty (and so
        // only broadcasts) when the value actually changes.
        if self.fuse_speed.swap(speed, Ordering::Relaxed) == speed {
            return;
        }
        // Creeper "State (idle = -1, fuse = 1)" is index 16 on 26.x (`DATA_SWELL_DIR`,
        // exposed here as `FUSE_ID`), a VarInt.
        // 26.2 tables: https://minecraft.wiki/w/Java_Edition_protocol/Entity_metadata
        self.mob_entity.living_entity.entity.send_meta_data(
            &[Metadata::new(
                pumpkin_data::tracked_data::creeper::FUSE_ID,
                VarInt(speed),
            )],
            None,
        );
    }

    /// Vanilla `Creeper.ignite` (`Creeper.java:180-182`): sets `DATA_IS_IGNITED`, which only
    /// broadcasts when the value changes.
    fn ignite(&self) {
        if !self.ignited.swap(true, Ordering::Relaxed) {
            self.mob_entity.living_entity.entity.send_meta_data(
                &[Metadata::new(
                    pumpkin_data::tracked_data::creeper::IS_IGNITED,
                    true,
                )],
                None,
            );
        }
    }

    pub fn explode(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        let radius = self.explosion_radius.load(Ordering::Relaxed) as f32;
        let multiplier = if self.charged.load(Ordering::Relaxed) {
            2.0
        } else {
            1.0
        };
        self.mob_entity
            .living_entity
            .dead
            .store(true, Ordering::Relaxed);
        let world = entity.world.load();
        let pos = entity.pos.load();
        world.explode(
            pos,
            radius * multiplier,
            crate::world::ExplosionInteraction::Mob,
        );

        let effects = self
            .mob_entity
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|effect| {
                (
                    effect.effect_type,
                    effect.duration,
                    effect.amplifier,
                    effect.ambient,
                    effect.show_particles,
                    effect.show_icon,
                )
            })
            .collect::<Vec<_>>();
        if !effects.is_empty() {
            let cloud_entity = Entity::new(world.clone(), pos, &EntityType::AREA_EFFECT_CLOUD);
            let cloud = crate::entity::area_effect_cloud::AreaEffectCloudEntity::create(
                cloud_entity,
                ItemStack::new(0, &Item::DRAGON_BREATH),
                effects,
                300,
                2.5,
                20,
                10,
                -0.5,
                0,
                -2.5 / 300.0,
            );
            world.spawn_entity(cloud);
        }
        entity.remove();
    }
}

impl NBTStorage for CreeperEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        nbt.put_bool("powered", self.charged.load(Ordering::Relaxed));
        nbt.put_short("Fuse", self.fuse_time.load(Ordering::Relaxed) as i16);
        nbt.put_byte(
            "ExplosionRadius",
            self.explosion_radius.load(Ordering::Relaxed) as i8,
        );
        nbt.put_bool("ignited", self.ignited.load(Ordering::Relaxed));
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        if let Some(powered) = nbt.get_bool("powered") {
            self.charged.store(powered, Ordering::Relaxed);
        }
        if let Some(fuse) = nbt.get_short("Fuse") {
            self.fuse_time.store(i32::from(fuse), Ordering::Relaxed);
        }
        if let Some(radius) = nbt.get_byte("ExplosionRadius") {
            self.explosion_radius
                .store(i32::from(radius), Ordering::Relaxed);
        }
        // Creeper.java:113-115: `readAdditionalSaveData` calls `ignite()` when set.
        if nbt.get_bool("ignited") == Some(true) {
            self.ignite();
        }
    }
}

impl Mob for CreeperEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    /// The default `Mob` init publishes `DATA_BABY_ID` at index 16, which is `DATA_SWELL_DIR`
    /// on a creeper, so this replaces it with the creeper's own synched data. NBT load runs
    /// before the entity has viewers, so its broadcasts reach nobody; publish them here.
    fn mob_init_data_tracker(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        entity.send_meta_data(
            &[Metadata::new(
                pumpkin_data::tracked_data::creeper::FUSE_ID,
                VarInt(self.fuse_speed.load(Ordering::Relaxed)),
            )],
            None,
        );
        if self.charged.load(Ordering::Relaxed) {
            entity.send_meta_data(
                &[Metadata::new(
                    pumpkin_data::tracked_data::creeper::CHARGED,
                    true,
                )],
                None,
            );
        }
        if self.ignited.load(Ordering::Relaxed) {
            entity.send_meta_data(
                &[Metadata::new(
                    pumpkin_data::tracked_data::creeper::IS_IGNITED,
                    true,
                )],
                None,
            );
        }
    }

    /// Vanilla `Creeper.doHurtTarget` (`Creeper.java:147-150`) just returns true: a creeper's
    /// melee swing never damages or knocks back its target.
    fn try_attack(&self, _target: &dyn EntityBase) -> bool {
        true
    }

    fn mob_on_lightning_strike(
        &self,
        caller: &dyn EntityBase,
        lightning: &crate::entity::lightning::LightningBoltEntity,
    ) {
        self.charged.store(true, Ordering::Relaxed);
        self.mob_entity.living_entity.entity.send_meta_data(
            &[Metadata::new(
                pumpkin_data::tracked_data::creeper::CHARGED,
                true,
            )],
            None,
        );
        self.mob_entity
            .living_entity
            .on_lightning_strike(caller, lightning);
    }

    /// Match vanilla's inherited `Mob.canAttack`: ghasts are never valid
    /// combat targets. The Creeper-specific goat exclusion is enforced by
    /// `set_mob_target`, matching `Creeper.setTarget`.
    fn can_attack(&self, target: &Entity) -> bool {
        can_attack_target(target.entity_type)
    }

    fn set_mob_target(&self, target: Option<Arc<dyn EntityBase>>) {
        let target = target.filter(|target| can_set_target(target.get_entity().entity_type));
        let mut mob_target = self
            .mob_entity
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *mob_target = target;
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        let entity = &self.mob_entity.living_entity.entity;
        if !entity.is_alive() {
            return;
        }

        self.last_fuse_time.store(
            self.current_fuse_time.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );

        if self.ignited.load(Ordering::Relaxed) {
            self.set_fuse_speed(1);
        }

        let fuse_speed = self.fuse_speed.load(Ordering::Relaxed);
        let current = self.current_fuse_time.load(Ordering::Relaxed);

        if fuse_speed > 0 && current == 0 {
            let world = entity.world.load();
            world.play_sound_fine(
                Sound::EntityCreeperPrimed,
                SoundCategory::Hostile,
                &entity.pos.load(),
                1.0,
                0.5,
            );
            // Creeper.java:136 (`tick`, `swellDir > 0 && this.swell == 0`): fires
            // PRIME_FUSE with itself as source entity the tick the fuse starts.
            emit_game_event(
                &world,
                &GameEvent::PrimeFuse,
                entity.pos.load(),
                &world
                    .get_entity_by_id(entity.entity_id)
                    .map_or_else(GameEventContext::none, GameEventContext::of_entity),
            );
        }

        let fuse_time = self.fuse_time.load(Ordering::Relaxed);
        let new_fuse = (current + fuse_speed).max(0);
        self.current_fuse_time.store(new_fuse, Ordering::Relaxed);

        if new_fuse >= fuse_time {
            self.current_fuse_time.store(fuse_time, Ordering::Relaxed);
            self.explode();
        }
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        // Creeper.java:183: `itemStack.is(ItemTags.CREEPER_IGNITERS)`.
        if !item_stack
            .item
            .has_tag(&pumpkin_data::tag::Item::MINECRAFT_CREEPER_IGNITERS)
        {
            return self
                .mob_entity
                .mob_interact(player, item_stack, self.can_be_leashed());
        }

        let entity = &self.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let pos = entity.pos.load();

        let sound = if item_stack.item.id == Item::FIRE_CHARGE.id {
            Sound::ItemFirechargeUse
        } else {
            Sound::ItemFlintandsteelUse
        };
        world.play_sound_fine(
            sound,
            SoundCategory::Hostile,
            &pos,
            1.0,
            rand::random::<f32>() * 0.4 + 0.8,
        );

        self.ignite();

        // Creeper.java:190-194: non-damageable igniters (fire charge) are shrunk, even in
        // creative; damageable ones take `hurtAndBreak`, which is a no-op in creative.
        if !item_stack.is_damageable() {
            item_stack.decrement(1);
            if item_stack.item_count == 0 {
                item_stack.clear();
            }
        } else if player.gamemode.load() != pumpkin_util::GameMode::Creative
            && item_stack.damage_item(1) == pumpkin_data::item_stack::DamageResult::Broken
        {
            player.increment_stat(
                pumpkin_data::statistic::StatisticCategory::Broken,
                item_stack.item.id as i32,
                1,
            );
            world.send_entity_status(
                &player.living_entity.entity,
                crate::entity::equipment_break_status(
                    &pumpkin_data::data_component_impl::EquipmentSlot::MAIN_HAND,
                ),
                None,
            );
            *item_stack = ItemStack::EMPTY.clone();
            player.sync_hand_slot(
                player.inventory.get_selected_slot() as usize,
                item_stack.clone(),
            );
        }

        true
    }
}

impl CreeperEntity {
    pub fn is_charged(&self) -> bool {
        self.charged.load(Ordering::Relaxed)
    }

    pub fn set_charged(&self, charged: bool) {
        self.charged.store(charged, Ordering::Relaxed);
        let entity = &self.mob_entity.living_entity.entity;
        entity.send_meta_data(
            &[Metadata::new(
                pumpkin_data::tracked_data::creeper::CHARGED,
                charged,
            )],
            None,
        );
    }

    pub fn is_ignited(&self) -> bool {
        self.ignited.load(Ordering::Relaxed)
    }

    pub fn set_ignited(&self, ignited: bool) {
        self.ignited.store(ignited, Ordering::Relaxed);
        let entity = &self.mob_entity.living_entity.entity;
        entity.send_meta_data(
            &[Metadata::new(
                pumpkin_data::tracked_data::creeper::IS_IGNITED,
                ignited,
            )],
            None,
        );
    }

    pub fn get_fuse(&self) -> i32 {
        self.fuse_time.load(Ordering::Relaxed)
    }

    pub fn set_fuse(&self, fuse: i32) {
        self.fuse_time.store(fuse, Ordering::Relaxed);
    }

    pub fn get_explosion_radius(&self) -> i32 {
        self.explosion_radius.load(Ordering::Relaxed)
    }

    pub fn set_explosion_radius(&self, radius: i32) {
        self.explosion_radius.store(radius, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::{can_attack_target, can_set_target};
    use pumpkin_data::entity::EntityType;

    #[test]
    fn creepers_reject_goats_when_setting_targets_and_ghasts_when_attacking() {
        assert!(!can_set_target(&EntityType::GOAT));
        assert!(!can_set_target(&EntityType::GHAST));
        assert!(can_set_target(&EntityType::PLAYER));
        assert!(can_attack_target(&EntityType::GOAT));
        assert!(!can_attack_target(&EntityType::GHAST));
        assert!(can_attack_target(&EntityType::PLAYER));
    }
}

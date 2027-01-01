use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::pig_sound_variant::PigSoundVariant;
use pumpkin_data::pig_variant::PigVariant;
use pumpkin_data::sound::Sound;
use pumpkin_data::{data_component_impl::EquipmentSlot, entity::EntityType, item::Item};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::boundingbox::EntityDimensions;

use crate::entity::EntityBase;
use crate::entity::custom_sound::CustomSound;
use crate::entity::item_steerable::{ItemBasedSteering, ItemSteerable};
use crate::entity::{
    Entity, NBTStorage,
    ageable::AgeableMob,
    ai::goal::{
        breed::BreedGoal, escape_danger::EscapeDangerGoal, follow_parent::FollowParentGoal,
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal, swim::SwimGoal,
        tempt::TemptGoal, wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity, zombified_piglin::ZombifiedPiglinEntity},
    passive::animal::Animal,
    player::Player,
};

/// Vanilla `PigSoundVariants.pickRandomSoundVariant` (`PigSoundVariants.java`): a uniform pick
/// over the whole `pig_sound_variant` registry, which holds exactly the three entries in
/// [`PigSoundVariant::ALL`]. Called from `Pig.finalizeSpawn` (`Pig.java:315`).
fn pick_random_sound_variant<R: rand::RngExt>(rng: &mut R) -> PigSoundVariant {
    PigSoundVariant::ALL[rng.random_range(0..PigSoundVariant::ALL.len())]
}

/// Vanilla `Pig.getBreedOffspring` (`Pig.java:245`): the baby's variant is one of the
/// parents', chosen at random. Pure so the pick can be unit-tested without a `PigEntity`.
fn inherited_variant<R: rand::RngExt>(
    rng: &mut R,
    self_variant: PigVariant,
    mate_variant: PigVariant,
) -> PigVariant {
    if rng.random_bool(0.5) {
        self_variant
    } else {
        mate_variant
    }
}

/// Ambient sound for a stored `sound_variant` id, resolving an unknown id to the
/// `Classic` default exactly as the `CustomSound` impls do. Pure so the
/// variant/baby mapping can be unit-tested without constructing a `PigEntity`.
fn ambient_sound_for(sound_variant_id: u8, is_baby: bool) -> Sound {
    PigSoundVariant::from_id(sound_variant_id)
        .unwrap_or_default()
        .ambient_sound(is_baby)
}

const PIG_FOOD: &[&Item] = &[
    &Item::CARROT,
    &Item::POTATO,
    &Item::BEETROOT,
    &Item::CARROT_ON_A_STICK,
];

/// Represents a Pig, a common passive mob that provides porkchops.
///
/// Wiki: <https://minecraft.wiki/w/Pig>
pub struct PigEntity {
    pub mob_entity: MobEntity,
    pub ageable_data: crate::entity::ageable::AgeableData,
    pub steering: ItemBasedSteering,
    pub saddled: AtomicBool,
    pub variant: AtomicU8,
    pub sound_variant: AtomicU8,
}

impl PigEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let world = entity.world.load();
        let variant = world
            .get_biome(&entity.block_pos.load())
            .map_or(PigVariant::Temperate, |biome| {
                PigVariant::select_for_biome(biome.registry_id)
            });
        let mob_entity = MobEntity::new(entity);
        let pig = Self {
            mob_entity,
            ageable_data: crate::entity::ageable::AgeableData::default(),
            steering: ItemBasedSteering::default(),
            saddled: AtomicBool::new(false),
            variant: AtomicU8::new(variant.id()),
            sound_variant: AtomicU8::new(PigSoundVariant::Classic as u8),
        };
        let mob_arc = Arc::new(pig);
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
            goal_selector.add_goal(1, EscapeDangerGoal::new(1.25));
            goal_selector.add_goal(2, BreedGoal::new(1.0));
            goal_selector.add_goal(3, Box::new(TemptGoal::new(1.2, PIG_FOOD, false)));
            goal_selector.add_goal(4, Box::new(FollowParentGoal::new(1.1)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new_water_avoiding(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));
        };

        mob_arc
    }

    pub fn get_variant(&self) -> PigVariant {
        PigVariant::from_id(self.variant.load(Ordering::Relaxed)).unwrap_or_default()
    }

    pub fn set_variant(&self, variant: PigVariant) {
        self.variant.store(variant.id(), Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::pig::DATA_VARIANT_ID,
            VarInt(variant.id() as i32),
        );
    }

    pub fn set_sound_variant(&self, sound_variant: PigSoundVariant) {
        self.sound_variant
            .store(sound_variant as u8, Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::pig::DATA_SOUND_VARIANT_ID,
            VarInt(sound_variant as u8 as i32),
        );
    }
}

impl CustomSound for PigEntity {
    fn death_sound(&self) -> Option<Sound> {
        let is_baby = self.is_baby();
        let sound_variant = PigSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
            .unwrap_or_default();
        Some(sound_variant.death_sound(is_baby))
    }

    fn hurt_sound(&self) -> Option<Sound> {
        let is_baby = self.is_baby();
        let sound_variant = PigSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
            .unwrap_or_default();
        Some(sound_variant.hurt_sound(is_baby))
    }
}

impl crate::entity::ageable::AgeableMob for PigEntity {
    fn get_ageable_data(&self) -> &crate::entity::ageable::AgeableData {
        &self.ageable_data
    }

    fn baby_dimensions(&self) -> Option<EntityDimensions> {
        Some(EntityDimensions::new(0.45, 0.45, 0.40625))
    }
}

impl NBTStorage for PigEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        self.write_ageable_nbt(nbt);
        self.write_animal_nbt(nbt);
        nbt.put_bool("Saddle", self.is_saddled());
        let variant = PigVariant::from_id(self.variant.load(Ordering::Relaxed)).unwrap_or_default();
        nbt.put_string("variant", format!("minecraft:{}", variant.to_name()));
        let sound_variant = PigSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
            .unwrap_or_default();
        nbt.put_string(
            "sound_variant",
            format!("minecraft:{}", sound_variant.to_name()),
        );
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        self.read_ageable_nbt(nbt);
        self.read_animal_nbt(nbt);
        if let Some(saddle) = nbt.get_byte("Saddle") {
            self.set_saddled(saddle == 1);
        }
        if let Some(variant_str) = nbt.get_string("variant")
            && let Some(variant) = PigVariant::from_name(variant_str)
        {
            self.variant.store(variant.id(), Ordering::Relaxed);
        }
        if let Some(sound_str) = nbt.get_string("sound_variant")
            && let Some(sound_variant) = PigSoundVariant::from_name(sound_str)
        {
            self.sound_variant
                .store(sound_variant as u8, Ordering::Relaxed);
        }
    }
}

impl super::animal::Animal for PigEntity {
    fn as_ageable_mob(&self) -> Option<&dyn crate::entity::ageable::AgeableMob> {
        Some(self)
    }

    fn is_food(&self, item_stack: &ItemStack) -> bool {
        use pumpkin_data::tag::Taggable;
        item_stack
            .item
            .has_tag(&pumpkin_data::tag::Item::MINECRAFT_PIG_FOOD)
            || PIG_FOOD.iter().any(|i| i.id == item_stack.item.id)
    }
}

impl Mob for PigEntity {
    /// Vanilla `Pig.finalizeSpawn` (`Pig.java:315`): freshly spawned pigs get a random sound
    /// variant. The `Classic` default in `new` is only a pre-spawn placeholder (e.g. for pigs
    /// loaded from NBT, whose stored variant overwrites it); without this, `Big` and `Mini`
    /// would be unreachable on natural spawn.
    fn finalize_spawn(
        &self,
        _world: &Arc<crate::world::World>,
        group_data: Option<crate::entity::mob::spawn::SpawnGroupData>,
    ) -> Option<crate::entity::mob::spawn::SpawnGroupData> {
        self.set_sound_variant(pick_random_sound_variant(&mut rand::rng()));
        self.mob_entity.finalize_spawn_base();
        group_data
    }

    /// Vanilla `Pig.getBreedOffspring` (`Pig.java:242-250`): the baby inherits one
    /// parent's variant at random. `Pig::new`'s biome-based variant (and its `Classic`
    /// sound-variant default, which vanilla breeding also keeps) is only the
    /// pre-inheritance value; the sound variant is not inherited.
    fn create_offspring(
        &self,
        mate: &dyn EntityBase,
        world: &Arc<crate::world::World>,
    ) -> Option<Arc<dyn EntityBase>> {
        let entity = self.get_entity();
        let baby = crate::entity::r#type::from_type(
            entity.entity_type,
            entity.pos.load(),
            world,
            uuid::Uuid::new_v4(),
        );

        if let Some(baby_pig) = baby.cast_any().downcast_ref::<Self>()
            && let Some(mate_pig) = mate.cast_any().downcast_ref::<Self>()
        {
            let variant =
                inherited_variant(&mut rand::rng(), self.get_variant(), mate_pig.get_variant());
            baby_pig.set_variant(variant);
        }

        Some(baby)
    }

    fn as_ageable(&self) -> Option<&dyn AgeableMob> {
        Some(self)
    }

    fn as_custom_sound(&self) -> Option<&dyn CustomSound> {
        Some(self)
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        let is_baby = self.is_baby();
        if is_baby {
            entity.set_synced_data(pumpkin_data::tracked_data::pig::DATA_BABY_ID, true);
        }
        entity.set_synced_data(
            pumpkin_data::tracked_data::pig::DATA_VARIANT_ID,
            VarInt(self.variant.load(Ordering::Relaxed) as i32),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::pig::DATA_SOUND_VARIANT_ID,
            VarInt(self.sound_variant.load(Ordering::Relaxed) as i32),
        );
    }

    fn mob_set_variant_name(&self, name: &str) {
        if let Some(v) = PigVariant::from_name(name) {
            self.set_variant(v);
        }
    }

    fn mob_set_sound_variant_name(&self, name: &str) {
        if let Some(v) = PigSoundVariant::from_name(name) {
            self.set_sound_variant(v);
        }
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn as_animal(&self) -> Option<&dyn super::animal::Animal> {
        Some(self)
    }

    fn get_item_steerable(&self) -> Option<&dyn ItemSteerable> {
        Some(self)
    }

    fn is_saddled(&self) -> bool {
        self.saddled.load(Ordering::Relaxed)
    }

    fn can_be_saddled(&self) -> bool {
        self.mob_entity.living_entity.entity.is_alive() && !self.is_baby()
    }

    fn set_saddled(&self, saddled: bool) {
        self.saddled.store(saddled, Ordering::Relaxed);
    }

    /// Vanilla `Pig.getControllingPassenger` (`Pig.java:96-101`): a saddled pig is controlled
    /// only by its first player passenger while that player holds a carrot on a stick.
    fn has_controlling_passenger(&self) -> bool {
        let saddle = {
            let equipment = self
                .mob_entity
                .living_entity
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            equipment.get(&EquipmentSlot::SADDLE)
        };
        let saddled = self.get_entity().is_alive()
            && !self.is_baby()
            && super::equine::is_valid_saddle_item(&saddle, self.get_entity().entity_type);
        if !saddled {
            return self.default_has_controlling_passenger();
        }

        let passenger = self
            .get_entity()
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first()
            .cloned();
        let Some(passenger) = passenger else {
            return self.default_has_controlling_passenger();
        };
        let Some(player) = passenger.get_player() else {
            return self.default_has_controlling_passenger();
        };
        let main_hand = player.inventory().held_item().item.id;
        if main_hand == Item::CARROT_ON_A_STICK.id {
            return true;
        }
        player.inventory().off_hand_item().item.id == Item::CARROT_ON_A_STICK.id
            || self.default_has_controlling_passenger()
    }

    /// `Pig.thunderHit` (`Pig.java:198-210`): outside Peaceful the pig becomes a zombified
    /// piglin (its saddle is not kept, `keepEquipment = false`) holding a golden sword, or
    /// rarely a golden spear, instead of taking lightning damage.
    fn mob_on_lightning_strike(
        &self,
        caller: &dyn EntityBase,
        lightning: &crate::entity::lightning::LightningBoltEntity,
    ) {
        use crate::entity::mob::zombification;
        use rand::RngExt;

        let world = self.get_entity().world.load_full();
        if world.level_info.load().difficulty != pumpkin_util::Difficulty::Peaceful
            && !self.get_entity().is_removed()
        {
            let zombified = zombification::prepare_conversion_with_equipment(
                &self.mob_entity,
                &EntityType::ZOMBIFIED_PIGLIN,
                false,
                ZombifiedPiglinEntity::new,
            );
            zombified.set_persistence_required();
            // `ZombifiedPiglin.populateDefaultEquipmentSlots` (`ZombifiedPiglin.java:224-226`).
            let weapon = if rand::rng().random_range(0..20) == 0 {
                &Item::GOLDEN_SPEAR
            } else {
                &Item::GOLDEN_SWORD
            };
            if let Some(living) = zombified.get_living_entity() {
                living
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .put(&EquipmentSlot::MAIN_HAND, ItemStack::new(1, weapon));
            }
            zombification::complete_conversion(&self.mob_entity, &zombified);
            return;
        }
        self.mob_entity
            .living_entity
            .on_lightning_strike(caller, lightning);
    }

    /// Vanilla `Pig.getAmbientSound` (`Pig.java:140-142`): `getSoundSet().ambientSound()`,
    /// i.e. the pig's stored sound variant, not always `Classic`. Without this override
    /// the `Mob` default returns `None` and `tick_ambient_sound` never plays an idle sound.
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(ambient_sound_for(
            self.sound_variant.load(Ordering::Relaxed),
            self.is_baby(),
        ))
    }

    /// `Pig.playStepSound` (`Pig.java:145-148`).
    fn get_step_sound(&self) -> Option<Sound> {
        use crate::entity::ageable::AgeableMob;
        Some(if self.is_baby() {
            Sound::EntityBabyPigStep
        } else {
            Sound::EntityPigStep
        })
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        self.steering.tick_ridden(self);
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        use super::animal::Animal;

        let has_food = self.is_food(item_stack);
        let is_saddled = {
            let equipment = self
                .mob_entity
                .living_entity
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let saddle = equipment.get(&EquipmentSlot::SADDLE);
            self.get_entity().is_alive()
                && !self.is_baby()
                && super::equine::is_valid_saddle_item(&saddle, self.get_entity().entity_type)
        };
        if !has_food
            && is_saddled
            && self
                .get_entity()
                .passengers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            && !player.get_entity().is_sneaking()
        {
            super::equine::mount_player(&self.mob_entity, player);
            return true;
        }

        let sound_variant = PigSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
            .unwrap_or_default();
        if self.animal_interact(
            player,
            item_stack,
            sound_variant.ambient_sound(self.is_baby()),
        ) {
            return true;
        }

        let can_equip = {
            let equipment = self
                .mob_entity
                .living_entity
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let saddle = equipment.get(&EquipmentSlot::SADDLE);
            saddle.is_empty()
                && self.get_entity().is_alive()
                && !self.is_baby()
                && super::equine::saddle_equip_on_interact(
                    item_stack,
                    self.get_entity().entity_type,
                )
        };
        if can_equip {
            super::equine::equip_saddle_item(&self.mob_entity, player, item_stack);
            return true;
        }
        false
    }
}

impl ItemSteerable for PigEntity {
    fn boost(&self) -> bool {
        let Some(total) = self.steering.boost() else {
            return false;
        };
        // Vanilla syncs the new length through `DATA_BOOST_TIME`; the riding client reads it
        // to start its own boost timer (`Pig.onSyncedDataUpdated`).
        self.mob_entity.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::pig::DATA_BOOST_TIME,
            pumpkin_protocol::codec::var_int::VarInt(total),
        );
        true
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};

    /// Vanilla `Pig.getAmbientSound` resolves through `getSoundSet()`: each sound
    /// variant has its own adult ambient sound, babies all use the baby ambient
    /// sound, and an unknown stored id falls back to `Classic`.
    #[test]
    fn ambient_sound_for_is_variant_aware() {
        assert_eq!(
            ambient_sound_for(PigSoundVariant::Big.id(), false),
            Sound::EntityPigBigAmbient
        );
        assert_eq!(
            ambient_sound_for(PigSoundVariant::Classic.id(), false),
            Sound::EntityPigAmbient
        );
        assert_eq!(
            ambient_sound_for(PigSoundVariant::Mini.id(), false),
            Sound::EntityPigMiniAmbient
        );
        for variant in PigSoundVariant::ALL {
            assert_eq!(
                ambient_sound_for(variant.id(), true),
                Sound::EntityBabyPigAmbient
            );
        }
        assert_eq!(ambient_sound_for(99, false), Sound::EntityPigAmbient);
    }

    /// Vanilla `Pig.getBreedOffspring` (`Pig.java:245`) picks either parent's variant
    /// at random, so with distinct parents both must be reachable, and identical
    /// parents must always produce that variant.
    #[test]
    fn inherited_variant_picks_either_parent() {
        let mut rng = StdRng::seed_from_u64(0x9a17);
        let mut seen_self = false;
        let mut seen_mate = false;
        for _ in 0..300 {
            match inherited_variant(&mut rng, PigVariant::Cold, PigVariant::Warm) {
                PigVariant::Cold => seen_self = true,
                PigVariant::Warm => seen_mate = true,
                other @ PigVariant::Temperate => {
                    panic!("inherited variant {other:?} is neither parent")
                }
            }
        }
        assert!(seen_self && seen_mate, "both parents must be reachable");
        for _ in 0..20 {
            assert_eq!(
                inherited_variant(&mut rng, PigVariant::Temperate, PigVariant::Temperate),
                PigVariant::Temperate
            );
        }
    }

    /// Vanilla `PigSoundVariants.pickRandomSoundVariant` picks uniformly over all three
    /// registered variants, so a spawn must be able to land on each of them - not only on
    /// the `Classic` default used before `finalizeSpawn` runs.
    #[test]
    fn pick_random_sound_variant_reaches_every_variant() {
        let mut rng = StdRng::seed_from_u64(0x5a17);
        let mut seen = [false; 3];
        for _ in 0..300 {
            let variant = pick_random_sound_variant(&mut rng);
            assert!(PigSoundVariant::ALL.contains(&variant));
            seen[variant as usize] = true;
        }
        assert!(
            seen.iter().all(|&reached| reached),
            "expected all three sound variants to be reachable, got {seen:?}"
        );
    }
}

use std::sync::{
    Arc, Weak,
    atomic::{AtomicU8, Ordering},
};

use pumpkin_data::cow_sound_variant::CowSoundVariant;
use pumpkin_data::cow_variant::CowVariant;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::Sound;
use pumpkin_data::{entity::EntityType, item::Item};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::boundingbox::EntityDimensions;
use rand::RngExt;

use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ageable::AgeableMob,
    ai::goal::{
        breed::BreedGoal, escape_danger::EscapeDangerGoal, follow_parent::FollowParentGoal,
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal, swim::SwimGoal,
        tempt::TemptGoal, wander_around::WanderAroundGoal,
    },
    custom_sound::CustomSound,
    mob::{Mob, MobEntity},
    passive::animal::Animal,
    player::Player,
};
use crate::world::World;

const TEMPT_ITEMS: &[&Item] = &[&Item::WHEAT];

/// Vanilla `AbstractCow.registerGoals` (AbstractCow.java:42): `new PanicGoal(this, 2.0)`.
const ESCAPE_DANGER_SPEED: f64 = 2.0;

/// Represents a Cow, a common passive mob that provides milk, leather, and beef.
///
/// Wiki: <https://minecraft.wiki/w/Cow>
pub struct CowEntity {
    pub mob_entity: MobEntity,
    pub ageable_data: crate::entity::ageable::AgeableData,
    /// Vanilla `DATA_VARIANT_ID` (Cow.java:33): the registry id of the cow's
    /// [`CowVariant`] entry, synced to clients so they pick the model/texture.
    pub variant: AtomicU8,
    /// Vanilla `DATA_SOUND_VARIANT_ID` (Cow.java:34-36): the registry id of the cow's
    /// [`CowSoundVariant`] entry, synced to clients so they pick the sound set.
    pub sound_variant: AtomicU8,
}

impl CowEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        // Vanilla `Cow.finalizeSpawn` (Cow.java:76-82) selects the variant from the
        // spawn biome; `get_biome` returns `None` outside loaded chunks, in which
        // case fall back to the default temperate variant.
        let world = entity.world.load();
        let variant = world
            .get_biome(&entity.block_pos.load())
            .map_or(CowVariant::Temperate, |biome| {
                CowVariant::select_for_biome(biome.registry_id)
            });
        let mob_entity = MobEntity::new(entity);
        let cow = Self {
            mob_entity,
            ageable_data: crate::entity::ageable::AgeableData::default(),
            variant: AtomicU8::new(variant.id()),
            sound_variant: AtomicU8::new(CowSoundVariant::Classic as u8),
        };
        let mob_arc = Arc::new(cow);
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
            goal_selector.add_goal(1, EscapeDangerGoal::new(ESCAPE_DANGER_SPEED));
            goal_selector.add_goal(2, BreedGoal::new(1.0));
            goal_selector.add_goal(3, Box::new(TemptGoal::new(1.25, TEMPT_ITEMS, false)));
            goal_selector.add_goal(4, Box::new(FollowParentGoal::new(1.25)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new_water_avoiding(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));
        };

        mob_arc
    }

    pub fn get_variant(&self) -> CowVariant {
        CowVariant::from_id(self.variant.load(Ordering::Relaxed)).unwrap_or_default()
    }

    pub fn set_variant(&self, variant: CowVariant) {
        self.variant.store(variant.id(), Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::cow::DATA_VARIANT_ID,
            VarInt(variant.id() as i32),
        );
    }

    pub fn get_sound_variant(&self) -> CowSoundVariant {
        CowSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed)).unwrap_or_default()
    }

    pub fn set_sound_variant(&self, sound_variant: CowSoundVariant) {
        self.sound_variant
            .store(sound_variant as u8, Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::cow::DATA_SOUND_VARIANT_ID,
            VarInt(sound_variant as u8 as i32),
        );
    }
}

impl CustomSound for CowEntity {
    fn death_sound(&self) -> Option<Sound> {
        let is_baby = self.is_baby();
        let sound_variant = CowSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
            .unwrap_or_default();
        Some(sound_variant.death_sound(is_baby))
    }

    fn hurt_sound(&self) -> Option<Sound> {
        let is_baby = self.is_baby();
        let sound_variant = CowSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
            .unwrap_or_default();
        Some(sound_variant.hurt_sound(is_baby))
    }
}

impl AgeableMob for CowEntity {
    fn baby_dimensions(&self) -> Option<EntityDimensions> {
        // Vanilla `Cow.BABY_DIMENSIONS` (Cow.java:42-45).
        Some(EntityDimensions::new(0.45, 0.7, 0.69))
    }

    fn get_ageable_data(&self) -> &crate::entity::ageable::AgeableData {
        &self.ageable_data
    }
}

impl NBTStorage for CowEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        self.write_ageable_nbt(nbt);
        self.write_animal_nbt(nbt);
        // Vanilla `Cow.addAdditionalSaveData` (Cow.java:54-62): the variant via
        // `VariantUtils.writeVariant` (namespaced string under `variant`) and the
        // sound variant under `sound_variant`.
        nbt.put_string(
            "variant",
            format!("minecraft:{}", self.get_variant().to_name()),
        );
        nbt.put_string(
            "sound_variant",
            format!("minecraft:{}", self.get_sound_variant().to_name()),
        );
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        self.read_ageable_nbt(nbt);
        self.read_animal_nbt(nbt);
        // `new()` already rolled a biome-based variant; a stored tag wins over
        // that roll, matching vanilla `readAdditionalSaveData` (Cow.java:64-72).
        if let Some(name) = nbt.get_string("variant")
            && let Some(variant) = CowVariant::from_name(name)
        {
            self.set_variant(variant);
        }
        if let Some(name) = nbt.get_string("sound_variant")
            && let Some(sound_variant) = CowSoundVariant::from_name(name)
        {
            self.set_sound_variant(sound_variant);
        }
    }
}

impl super::animal::Animal for CowEntity {
    fn as_ageable_mob(&self) -> Option<&dyn crate::entity::ageable::AgeableMob> {
        Some(self)
    }

    fn is_food(&self, item_stack: &ItemStack) -> bool {
        use pumpkin_data::tag::Taggable;
        item_stack
            .item
            .has_tag(&pumpkin_data::tag::Item::MINECRAFT_COW_FOOD)
            || TEMPT_ITEMS.iter().any(|i| i.id == item_stack.item.id)
    }
}

impl Mob for CowEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn as_custom_sound(&self) -> Option<&dyn CustomSound> {
        Some(self)
    }

    fn as_animal(&self) -> Option<&dyn Animal> {
        Some(self)
    }

    /// Vanilla `Cow.getAmbientSound` (Cow.java:120-122) via `getSoundSet`.
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(self.get_sound_variant().ambient_sound(self.is_baby()))
    }

    /// Vanilla `AbstractCow.playStepSound` (AbstractCow.java:121-123) via `getSoundSet`.
    fn get_step_sound(&self) -> Option<Sound> {
        Some(self.get_sound_variant().step_sound(self.is_baby()))
    }

    /// Vanilla `Cow.applyImplicitComponent(COW_VARIANT)` (Cow.java:130-133).
    fn mob_set_variant_name(&self, name: &str) {
        if let Some(variant) = CowVariant::from_name(name) {
            self.set_variant(variant);
        }
    }

    /// Vanilla `Cow.applyImplicitComponent(COW_SOUND_VARIANT)` (Cow.java:134-137).
    fn mob_set_sound_variant_name(&self, name: &str) {
        if let Some(sound_variant) = CowSoundVariant::from_name(name) {
            self.set_sound_variant(sound_variant);
        }
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        if self.is_baby() {
            entity.set_synced_data(pumpkin_data::tracked_data::cow::DATA_BABY_ID, true);
        }
        entity.set_synced_data(
            pumpkin_data::tracked_data::cow::DATA_VARIANT_ID,
            VarInt(self.variant.load(Ordering::Relaxed) as i32),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::cow::DATA_SOUND_VARIANT_ID,
            VarInt(self.sound_variant.load(Ordering::Relaxed) as i32),
        );
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        if item_stack.item.id == Item::BUCKET.id && !self.is_baby() {
            // Vanilla `AbstractCow.mobInteract` (AbstractCow.java:90-100) plays
            // `SoundEvents.COW_MILK` before filling the bucket.
            let entity = self.get_entity();
            let world = entity.world.load();
            world.play_sound(
                Sound::EntityCowMilk,
                pumpkin_data::sound::SoundCategory::Neutral,
                &entity.pos.load(),
            );
            super::goat::fill_bucket_with_milk(player, item_stack);
            return true;
        }

        // Vanilla `Animal.mobInteract` plays the eating sound via
        // `getAmbientSound()`, which for a cow resolves through `getSoundSet()`
        // (Cow.java:107-109) -- the cow's sound variant, not always Classic.
        self.animal_interact(
            player,
            item_stack,
            self.get_sound_variant().ambient_sound(self.is_baby()),
        )
    }

    /// Vanilla `Cow.getBreedOffspring` (Cow.java:68-77): the calf inherits one
    /// parent's variant, chosen at random.
    fn create_offspring(
        &self,
        mate: &dyn EntityBase,
        world: &Arc<World>,
    ) -> Option<Arc<dyn EntityBase>> {
        let entity = self.get_entity();
        let baby = crate::entity::r#type::from_type(
            entity.entity_type,
            entity.pos.load(),
            world,
            uuid::Uuid::new_v4(),
        );

        if let Some(baby_cow) = baby.cast_any().downcast_ref::<Self>()
            && let Some(mate_cow) = mate.cast_any().downcast_ref::<Self>()
        {
            let variant = if rand::rng().random_bool(0.5) {
                self.get_variant()
            } else {
                mate_cow.get_variant()
            };
            baby_cow.set_variant(variant);
        }

        Some(baby)
    }
}

#[cfg(test)]
mod tests {
    use super::ESCAPE_DANGER_SPEED;

    #[test]
    fn escape_danger_speed_matches_vanilla_panic_goal() {
        // Vanilla `AbstractCow.registerGoals` (AbstractCow.java:42) uses
        // `new PanicGoal(this, 2.0)`; 1.4 is the chicken's speed, not the cow's.
        assert_eq!(ESCAPE_DANGER_SPEED, 2.0);
    }
}

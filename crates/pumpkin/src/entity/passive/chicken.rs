use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering, Ordering::Relaxed},
};

use pumpkin_data::chicken_sound_variant::ChickenSoundVariant;
use pumpkin_data::chicken_variant::ChickenVariant;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::Sound;
use pumpkin_data::{entity::EntityType, item::Item};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::boundingbox::EntityDimensions;
use rand::RngExt;

use crate::entity::custom_sound::CustomSound;
use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ageable::AgeableMob,
    ai::goal::{
        breed::BreedGoal, escape_danger::EscapeDangerGoal, follow_parent::FollowParentGoal,
        look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal, swim::SwimGoal,
        tempt::TemptGoal, wander_around::WanderAroundGoal,
    },
    mob::{Mob, MobEntity},
    passive::animal::Animal,
    player::Player,
};
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};
use pumpkin_data::game_event::GameEvent;

const TEMPT_ITEMS: &[&Item] = &[
    &Item::WHEAT_SEEDS,
    &Item::MELON_SEEDS,
    &Item::PUMPKIN_SEEDS,
    &Item::BEETROOT_SEEDS,
    &Item::TORCHFLOWER_SEEDS,
    &Item::PITCHER_POD,
];

/// Sentinel meaning "no variant rolled yet" -- `mob_init_data_tracker` rolls a biome-based
/// variant the same way `SheepEntity`'s `COLOR_UNSET` does (sheep.rs:48-63): NBT restore runs
/// before `init_data_tracker` (entity/mod.rs:4916-4921), so a loaded chicken keeps its stored
/// variant while a fresh spawn gets rolled.
const VARIANT_UNSET: u8 = 0xFF;

/// Vanilla `ChickenSoundVariants.pickRandomSoundVariant` (`ChickenSoundVariants.java:31`): a
/// uniform pick over the whole `chicken_sound_variant` registry, which holds exactly the two
/// entries in [`ChickenSoundVariant::ALL`]. Called from `Chicken.finalizeSpawn` (`Chicken.java:189`).
fn pick_random_sound_variant<R: rand::RngExt>(rng: &mut R) -> ChickenSoundVariant {
    ChickenSoundVariant::ALL[rng.random_range(0..ChickenSoundVariant::ALL.len())]
}

/// Ambient sound for a stored `sound_variant` id, resolving an unknown id to the
/// `Classic` default exactly as the `CustomSound` impls do. Pure so the
/// variant/baby mapping can be unit-tested without constructing a `ChickenEntity`.
fn ambient_sound_for(sound_variant_id: u8, is_baby: bool) -> Sound {
    ChickenSoundVariant::from_id(sound_variant_id)
        .unwrap_or_default()
        .ambient_sound(is_baby)
}

/// Vanilla registry ids of the `minecraft:chicken_variant` entries
/// (`data/minecraft/chicken_variant/{cold,temperate,warm}.json`; identical ordering in
/// Pumpkin's generated `registry.rs`): cold = 0, temperate = 1, warm = 2. This is the value
/// vanilla syncs through `DATA_VARIANT_ID` (Chicken.java:62) and stores under the `variant`
/// NBT key via `VariantUtils.writeVariant`/`readVariant` (VariantUtils.java:26-32,
/// Chicken.java:216,227). The existing cold/temperate/warm mapping below predates this
/// module-level naming and matches it exactly.
mod chicken_variant {
    pub const COLD: u8 = 0;
    pub const TEMPERATE: u8 = 1;
    pub const WARM: u8 = 2;

    /// Vanilla `Chicken.finalizeSpawn`'s `VariantUtils.selectVariantToSpawn` over
    /// `Registries.CHICKEN_VARIANT` (Chicken.java:188): `cold.json`'s priority-1 selector
    /// gates on `#minecraft:spawns_cold_variant_farm_animals`, `warm.json`'s on
    /// `#minecraft:spawns_warm_variant_farm_animals`, and temperate is the unconditional
    /// priority-0 fallback. The two tags are disjoint in vanilla data, so a positive test of
    /// each in order reproduces `PriorityProvider.pick`; an unresolved biome is in neither,
    /// which selects temperate.
    pub fn select_spawn_variant(biome: Option<&'static pumpkin_data::biome::Biome>) -> u8 {
        use pumpkin_data::tag::{Taggable, WorldgenBiome};
        let has = |t: &'static pumpkin_data::tag::Tag| biome.is_some_and(|b| b.has_tag(t));
        if has(&WorldgenBiome::MINECRAFT_SPAWNS_WARM_VARIANT_FARM_ANIMALS) {
            WARM
        } else if has(&WorldgenBiome::MINECRAFT_SPAWNS_COLD_VARIANT_FARM_ANIMALS) {
            COLD
        } else {
            TEMPERATE
        }
    }
}

/// Represents a Chicken, a passive mob that lays eggs and is immune to fall damage.
///
/// Wiki: <https://minecraft.wiki/w/Chicken>
pub struct ChickenEntity {
    pub mob_entity: MobEntity,
    pub variant: AtomicU8,
    pub sound_variant: AtomicU8,
    egg_lay_time: AtomicI32,
    /// Vanilla `Chicken.isChickenJockey` (Chicken.java:66).
    chicken_jockey: AtomicBool,
    pub ageable_data: crate::entity::ageable::AgeableData,
}

impl ChickenEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let egg_lay_time = rand::rng().random_range(6000..12000);
        let chicken = Self {
            mob_entity,
            // Rolled from the spawn biome in `mob_init_data_tracker` (see `VARIANT_UNSET`).
            variant: AtomicU8::new(VARIANT_UNSET),
            sound_variant: AtomicU8::new(ChickenSoundVariant::Classic as u8),
            egg_lay_time: AtomicI32::new(egg_lay_time),
            chicken_jockey: AtomicBool::new(false),
            ageable_data: crate::entity::ageable::AgeableData::default(),
        };
        let mob_arc = Arc::new(chicken);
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
            goal_selector.add_goal(1, EscapeDangerGoal::new(1.4));
            goal_selector.add_goal(2, BreedGoal::new(1.0));
            goal_selector.add_goal(3, Box::new(TemptGoal::new(1.0, TEMPT_ITEMS, false)));
            goal_selector.add_goal(4, Box::new(FollowParentGoal::new(1.1)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak, &EntityType::PLAYER, 6.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));
        };

        mob_arc
    }

    pub fn set_variant(&self, variant: ChickenVariant) {
        self.variant.store(variant.id(), Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::chicken::DATA_VARIANT_ID,
            VarInt(variant.id() as i32),
        );
    }

    pub fn set_sound_variant(&self, sound_variant: ChickenSoundVariant) {
        self.sound_variant
            .store(sound_variant as u8, Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::chicken::DATA_SOUND_VARIANT_ID,
            VarInt(sound_variant as u8 as i32),
        );
    }
}

impl CustomSound for ChickenEntity {
    fn death_sound(&self) -> Option<Sound> {
        let is_baby = self.is_baby();
        let sound_variant =
            ChickenSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
                .unwrap_or_default();
        Some(sound_variant.death_sound(is_baby))
    }

    fn hurt_sound(&self) -> Option<Sound> {
        let is_baby = self.is_baby();
        let sound_variant =
            ChickenSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
                .unwrap_or_default();
        Some(sound_variant.hurt_sound(is_baby))
    }
}

impl crate::entity::ageable::AgeableMob for ChickenEntity {
    fn get_ageable_data(&self) -> &crate::entity::ageable::AgeableData {
        &self.ageable_data
    }

    fn baby_dimensions(&self) -> Option<EntityDimensions> {
        Some(EntityDimensions::new(0.3, 0.4, 0.28125))
    }
}

impl ChickenEntity {
    /// Vanilla `Chicken.setChickenJockey` (Chicken.java:289-291).
    pub fn set_chicken_jockey(&self, jockey: bool) {
        self.chicken_jockey.store(jockey, Ordering::Relaxed);
    }
}

impl NBTStorage for ChickenEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        self.write_ageable_nbt(nbt);
        self.write_animal_nbt(nbt);
        nbt.put_bool(
            "IsChickenJockey",
            self.chicken_jockey.load(Ordering::Relaxed),
        );
        nbt.put_int("EggLayTime", self.egg_lay_time.load(Ordering::Relaxed));
        let variant =
            ChickenVariant::from_id(self.variant.load(Ordering::Relaxed)).unwrap_or_default();
        nbt.put_string("variant", format!("minecraft:{}", variant.to_name()));
        let sound_variant =
            ChickenSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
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
        self.chicken_jockey.store(
            nbt.get_bool("IsChickenJockey").unwrap_or(false),
            Ordering::Relaxed,
        );
        self.egg_lay_time
            .store(nbt.get_int("EggLayTime").unwrap_or(6000), Ordering::Relaxed);
        if let Some(variant_str) = nbt.get_string("variant")
            && let Some(variant) = ChickenVariant::from_name(variant_str)
        {
            self.variant.store(variant.id(), Ordering::Relaxed);
        }
        if let Some(sound_str) = nbt.get_string("sound_variant")
            && let Some(sound_variant) = ChickenSoundVariant::from_name(sound_str)
        {
            self.sound_variant
                .store(sound_variant as u8, Ordering::Relaxed);
        }
    }
}

impl super::animal::Animal for ChickenEntity {
    fn as_ageable_mob(&self) -> Option<&dyn crate::entity::ageable::AgeableMob> {
        Some(self)
    }

    fn is_food(&self, item_stack: &ItemStack) -> bool {
        use pumpkin_data::tag::Taggable;
        item_stack
            .item
            .has_tag(&pumpkin_data::tag::Item::MINECRAFT_CHICKEN_FOOD)
            || TEMPT_ITEMS.iter().any(|i| i.id == item_stack.item.id)
    }
}

impl Mob for ChickenEntity {
    /// Vanilla `Chicken.finalizeSpawn` (`Chicken.java:189`): freshly spawned chickens get a
    /// random sound variant. The `Classic` default in `new` is only a pre-spawn placeholder
    /// (e.g. for chickens loaded from NBT, whose stored variant overwrites it); without this,
    /// `Picky` would be unreachable on natural spawn. The visual variant is still rolled
    /// biome-based in `mob_init_data_tracker`.
    fn finalize_spawn(
        &self,
        _world: &Arc<crate::world::World>,
        group_data: Option<crate::entity::mob::spawn::SpawnGroupData>,
    ) -> Option<crate::entity::mob::spawn::SpawnGroupData> {
        self.set_sound_variant(pick_random_sound_variant(&mut rand::rng()));
        self.mob_entity.finalize_spawn_base();
        group_data
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn as_custom_sound(&self) -> Option<&dyn CustomSound> {
        Some(self)
    }

    fn as_animal(&self) -> Option<&dyn super::animal::Animal> {
        Some(self)
    }

    fn is_chicken_jockey(&self) -> bool {
        self.chicken_jockey.load(Ordering::Relaxed)
    }

    /// Vanilla `Chicken.getBaseExperienceReward` (Chicken.java:198-201).
    fn get_base_experience_reward(&self) -> u32 {
        if self.is_chicken_jockey() {
            10
        } else {
            self.get_entity().entity_type.experience_reward
        }
    }

    /// Vanilla `Chicken.getAmbientSound` via `getSoundSet` (Chicken.java:104-106,156-158):
    /// the stored sound variant's ambient sound, not always `Classic`.
    fn get_ambient_sound(&self) -> Option<Sound> {
        Some(ambient_sound_for(
            self.sound_variant.load(Ordering::Relaxed),
            self.is_baby(),
        ))
    }

    /// Vanilla `Chicken.playStepSound` (Chicken.java:171-173): the sound set's step sound at
    /// 0.15 / 1.0, the trait's default volume and pitch.
    fn get_step_sound(&self) -> Option<Sound> {
        Some(if self.is_baby() {
            Sound::EntityBabyChickenStep
        } else {
            Sound::EntityChickenStep
        })
    }

    fn mob_set_variant_name(&self, name: &str) {
        if let Some(v) = ChickenVariant::from_name(name) {
            self.set_variant(v);
        }
    }

    fn mob_set_sound_variant_name(&self, name: &str) {
        if let Some(v) = ChickenSoundVariant::from_name(name) {
            self.set_sound_variant(v);
        }
    }

    /// Vanilla `Chicken.getBreedOffspring` (Chicken.java:178): the chick takes one of its
    /// parents' variants at random.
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

        if let Some(mate_chicken) = mate.cast_any().downcast_ref::<Self>() {
            // Normalize through the same table write_nbt uses so an unset parent
            // contributes temperate rather than the raw sentinel.
            let normalize = |v: u8| match v {
                0 => chicken_variant::COLD,
                2 => chicken_variant::WARM,
                _ => chicken_variant::TEMPERATE,
            };
            let picked = if rand::rng().random_bool(0.5) {
                normalize(self.variant.load(Ordering::Relaxed))
            } else {
                normalize(mate_chicken.variant.load(Ordering::Relaxed))
            };
            if let Some(chick) = baby.cast_any().downcast_ref::<Self>() {
                chick.variant.store(picked, Ordering::Relaxed);
            }
        }

        Some(baby)
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();

        // `Chicken.finalizeSpawn` (Chicken.java:188): roll the variant from the spawn
        // biome once, before first sync. A value already settled by NBT restore,
        // `mob_set_variant_name` or `create_offspring` is kept as-is.
        if self.variant.load(Ordering::Relaxed) == VARIANT_UNSET {
            let world = entity.world.load();
            let pos = entity.block_pos.load();
            let variant = chicken_variant::select_spawn_variant(world.get_biome(&pos));
            self.variant.store(variant, Ordering::Relaxed);
        }

        let is_baby = entity.age.load(Ordering::Relaxed) < 0;
        if is_baby {
            entity.set_synced_data(pumpkin_data::tracked_data::chicken::BABY_ID, true);
        }
        entity.set_synced_data(
            pumpkin_data::tracked_data::chicken::DATA_VARIANT_ID,
            VarInt(self.variant.load(Ordering::Relaxed) as i32),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::chicken::DATA_SOUND_VARIANT_ID,
            VarInt(self.sound_variant.load(Ordering::Relaxed) as i32),
        );
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        if self.mob_entity.living_entity.dead.load(Relaxed) {
            return;
        }
        let entity = &self.mob_entity.living_entity.entity;
        let current_velocity = entity.velocity.load();
        let on_ground = entity.on_ground.load(Ordering::Relaxed);

        // TODO: move velocity logic to physics tick when implemented
        if (!on_ground) && current_velocity.y < 0.0 {
            entity.set_velocity(current_velocity.multiply(1.0, 0.6, 1.0));
        }
        // Chicken.aiStep (Chicken.java:135): the countdown only runs for adult non-jockeys.
        if !self.is_baby()
            && !self.is_chicken_jockey()
            && self.egg_lay_time.fetch_sub(1, Ordering::Relaxed) <= 1
        {
            let next_time = rand::rng().random_range(6000..12000);
            let world = entity.world.load_full();
            let pos = entity.block_pos.load();
            let entity_id = entity.entity_id;
            let mut drop_event =
                crate::plugin::api::events::entity::entity_drop_item::EntityDropItemEvent::new(
                    entity_id,
                    "minecraft:egg".to_string(),
                    1,
                );
            if let Some(server) = world.server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut drop_event);
            }
            if !drop_event.cancelled {
                world.drop_stack(&pos, ItemStack::new(1, &Item::EGG));
                let f = {
                    let mut rng = rand::rng();
                    rng.random::<f32>() - rng.random::<f32>()
                };
                let entity_pos = entity.pos.load();
                world.play_sound_fine(
                    Sound::EntityChickenEgg,
                    self.get_sound_source(),
                    &entity_pos,
                    1.0,
                    f * 0.2 + 1.0,
                );
                emit_game_event(
                    &world,
                    &GameEvent::EntityPlace,
                    entity_pos,
                    &world
                        .get_entity_by_id(entity_id)
                        .map_or_else(GameEventContext::none, GameEventContext::of_entity),
                );
            }
            self.egg_lay_time.store(next_time, Ordering::Relaxed);
        }
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        let sound_variant =
            ChickenSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed))
                .unwrap_or_default();
        self.animal_interact(
            player,
            item_stack,
            sound_variant.ambient_sound(self.is_baby()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};

    /// Vanilla `Chicken.getAmbientSound` resolves through `getSoundSet()`: adult
    /// `Picky` chickens use the picky ambient sound (not the classic one), babies
    /// of every variant use the baby ambient sound, and an unknown stored id
    /// falls back to `Classic`.
    #[test]
    fn ambient_sound_for_is_variant_aware() {
        assert_eq!(
            ambient_sound_for(ChickenSoundVariant::Classic.id(), false),
            Sound::EntityChickenAmbient
        );
        assert_eq!(
            ambient_sound_for(ChickenSoundVariant::Picky.id(), false),
            Sound::EntityChickenPickyAmbient
        );
        for variant in ChickenSoundVariant::ALL {
            assert_eq!(
                ambient_sound_for(variant.id(), true),
                Sound::EntityBabyChickenAmbient
            );
        }
        assert_eq!(ambient_sound_for(99, false), Sound::EntityChickenAmbient);
    }

    /// Vanilla `ChickenSoundVariants.pickRandomSoundVariant` picks uniformly over both
    /// registered variants, so a spawn must be able to land on each of them - not only on
    /// the `Classic` default used before `finalizeSpawn` runs.
    #[test]
    fn pick_random_sound_variant_reaches_every_variant() {
        let mut rng = StdRng::seed_from_u64(0x5a17);
        let mut seen = [false; 2];
        for _ in 0..300 {
            let variant = pick_random_sound_variant(&mut rng);
            assert!(ChickenSoundVariant::ALL.contains(&variant));
            seen[variant as usize] = true;
        }
        assert!(
            seen.iter().all(|&reached| reached),
            "expected both sound variants to be reachable, got {seen:?}"
        );
    }
}

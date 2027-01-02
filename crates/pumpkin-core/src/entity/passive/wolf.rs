// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
};

use pumpkin_data::entity::{EntityStatus, EntityType};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::particle::Particle;
use pumpkin_data::sound::Sound;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::wolf_sound_variant::WolfSoundVariant;
use pumpkin_data::wolf_variant::WolfVariant;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;

use crate::block::entities::sign::DyeColor;
use crate::entity::custom_sound::CustomSound;
use crate::entity::{
    Entity, EntityBase, NBTStorage,
    ageable::{AgeableData, AgeableMob},
    ai::behavior::neutral::apply_targets,
    ai::goal::{
        active_target::ActiveTargetGoal, avoid_entity::AvoidEntityGoal, beg::BegGoal,
        breed::BreedGoal, escape_danger::EscapeDangerGoal, follow_owner::FollowOwnerGoal,
        leap_at_target::LeapAtTargetGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, melee_attack::MeleeAttackGoal,
        non_tame_random_target::NonTameRandomTargetGoal,
        owner_hurt_by_target::OwnerHurtByTargetGoal, owner_hurt_target::OwnerHurtTargetGoal,
        revenge::RevengeGoal, sit::SitGoal, swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    mob::{
        Mob, MobEntity,
        neutral::{NeutralData, NeutralMob},
    },
    passive::animal::Animal,
    player::Player,
};

// Vanilla Wolf.java: `private static final DyeColor DEFAULT_COLLAR_COLOR = DyeColor.RED;`
const DEFAULT_COLLAR_COLOR: u8 = DyeColor::Red as u8;

/// Vanilla `Wolf.PREY_SELECTOR` target types (the selector predicate itself is trivial --
/// "is one of these three types" -- so it's folded directly into the type list here rather than
/// ported as a separate closure).
const WOLF_PREY_TYPES: &[&EntityType] =
    &[&EntityType::SHEEP, &EntityType::RABBIT, &EntityType::FOX];

/// Vanilla `AbstractSkeleton` covers `Skeleton`/`Stray`/`WitherSkeleton`; Pumpkin has no shared
/// class hierarchy for these three, so target-selector priority 7 registers one
/// `ActiveTargetGoal` per concrete type below rather than extending `ActiveTargetGoal` to
/// search multiple types at once.
const SKELETON_FAMILY: &[&EntityType] = &[
    &EntityType::SKELETON,
    &EntityType::STRAY,
    &EntityType::WITHER_SKELETON,
];

/// Vanilla Wolf.java `tick()`'s shake-splash particle count:
/// `(int)(Mth.sin((shakeAnim - 0.4F) * PI) * 7.0F)`, clamped to non-negative since a negative
/// Java int loop bound simply skips the loop.
#[must_use]
fn shake_particle_count(shake_anim: f32) -> i32 {
    (((shake_anim - 0.4) * std::f32::consts::PI).sin() * 7.0).max(0.0) as i32
}

pub struct WolfEntity {
    pub mob_entity: MobEntity,
    pub variant: AtomicU8,
    pub sound_variant: AtomicU8,
    collar_color: AtomicU8,
    pub neutral_data: NeutralData,
    // Vanilla Wolf.java shake/wet animation state (`isWet`/`isShaking`/`shakeAnim`). The
    // render-only companions (`interestedAngle`, `getTailAngle`, `getWetShade`, ...) are
    // deliberately not ported: they're pure client-side lerp values nothing server-side
    // branches on. `shake_anim` stores an `f32` bit pattern (see `entity::attributes` for the
    // same convention with `f64`).
    is_wet: AtomicBool,
    is_shaking: AtomicBool,
    shake_anim: AtomicU32,
    pub ageable_data: AgeableData,
}

impl WolfEntity {
    #[allow(clippy::too_many_lines)]
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let wolf = Self {
            mob_entity,
            variant: AtomicU8::new(WolfVariant::Pale.id()),
            sound_variant: AtomicU8::new(WolfSoundVariant::Classic as u8),
            collar_color: AtomicU8::new(DEFAULT_COLLAR_COLOR),
            neutral_data: NeutralData::default(),
            is_wet: AtomicBool::new(false),
            is_shaking: AtomicBool::new(false),
            shake_anim: AtomicU32::new(0),
            ageable_data: AgeableData::default(),
        };
        let mob_arc = Arc::new(wolf);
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

            // Wolf.java:129-140.
            goal_selector.add_goal(1, Box::new(SwimGoal::default()));
            // 1: TamableAnimalPanicGoal
            goal_selector.add_goal(1, EscapeDangerGoal::new_tamable(1.5));
            goal_selector.add_goal(2, SitGoal::new());
            // 3: WolfAvoidEntityGoal<Llama>
            goal_selector.add_goal(
                3,
                Box::new(AvoidEntityGoal::new(&EntityType::LLAMA, 24.0, 1.5, 1.5)),
            );
            // Wolf.java:133
            goal_selector.add_goal(4, LeapAtTargetGoal::new(0.4));
            // 5: MeleeAttackGoal
            goal_selector.add_goal(5, Box::new(MeleeAttackGoal::new(1.0, true)));
            goal_selector.add_goal(6, FollowOwnerGoal::new(1.0, 10.0, 2.0));
            goal_selector.add_goal(7, BreedGoal::new(1.0));
            // Wolf.java:137 -- 8: WaterAvoidingRandomStrollGoal(this, 1.0)
            goal_selector.add_goal(8, Box::new(WanderAroundGoal::new_water_avoiding(1.0)));
            goal_selector.add_goal(9, BegGoal::new(8.0));
            goal_selector.add_goal(
                10,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(10, Box::new(RandomLookAroundGoal::default()));

            let mut target_selector = mob_arc.mob_entity.target_selector.lock().unwrap();
            target_selector.add_goal(1, OwnerHurtByTargetGoal::new());
            target_selector.add_goal(2, OwnerHurtTargetGoal::new());
            // `Wolf.java:143` calls `setAlertOthers` on this revenge goal.
            target_selector.add_goal(3, Box::new(RevengeGoal::new(true).alerting_others()));

            // Vanilla priorities 4 and 8: a player only while holding a grudge, plus the
            // universal-anger reset.
            apply_targets(&mut target_selector, &mob_arc.mob_entity, 4, 8, true);

            target_selector.add_goal(
                5,
                NonTameRandomTargetGoal::without_predicate(
                    &mob_arc.mob_entity,
                    WOLF_PREY_TYPES,
                    false,
                ),
            );
            target_selector.add_goal(
                6,
                NonTameRandomTargetGoal::new(
                    &mob_arc.mob_entity,
                    crate::entity::ai::goal::non_tame_random_target::TURTLE_TYPES,
                    false,
                    Some(crate::entity::ai::goal::non_tame_random_target::baby_turtle_on_land),
                ),
            );

            // Vanilla priority 7: one `ActiveTargetGoal` per skeleton-family type (see
            // `SKELETON_FAMILY` above).
            for skeleton_type in SKELETON_FAMILY {
                target_selector.add_goal(
                    7,
                    ActiveTargetGoal::with_default(&mob_arc.mob_entity, skeleton_type, false),
                );
            }
        };

        mob_arc
    }

    pub fn set_variant(&self, variant: WolfVariant) {
        self.variant.store(variant.id(), Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::WOLF_VARIANT_ID,
            VarInt(variant.id() as i32),
        );
    }

    pub fn set_sound_variant(&self, sound_variant: WolfSoundVariant) {
        self.sound_variant
            .store(sound_variant as u8, Ordering::Relaxed);
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::DATA_SOUND_VARIANT_ID,
            VarInt(sound_variant as u8 as i32),
        );
    }

    /// Vanilla `TamableAnimal` flag byte: bit 0 sitting, bit 2 tame.
    pub fn get_tame_flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.mob_entity.is_ordered_to_sit() {
            flags |= 0x01;
        }
        if self.mob_entity.is_tamed() {
            flags |= 0x04;
        }
        flags
    }

    /// Pushes the tameable flag byte and owner (vanilla `TamableAnimal` synched data) to
    /// clients after taming changes them.
    fn sync_tame_metadata(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::TAMEABLE_FLAGS,
            self.get_tame_flags(),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::OWNER_UUID,
            self.mob_entity.owner.load(),
        );
    }

    /// Vanilla `Wolf.getCollarColor` (legacy dye-color id 0-15).
    #[must_use]
    pub fn get_collar_color(&self) -> u8 {
        self.collar_color.load(Ordering::Relaxed)
    }

    pub fn set_collar_color(&self, color: u8) {
        self.collar_color.store(color, Ordering::Relaxed);
        self.mob_entity.living_entity.entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::COLLAR_COLOR,
            VarInt(i32::from(color)),
        );
    }

    /// Ports Wolf.java's `aiStep`/`tick` shake-off-water state machine (server-observable
    /// subset only: sound, splash particles, `ShakeWetness`/`CancelShakeWetness` entity
    /// events). The rain half of vanilla's `isInWaterOrRain()` trigger is intentionally not
    /// ported: `isRainingAt` is a known-broken, unfixed check (see repo CLAUDE.md), so this
    /// only reacts to standing water.
    fn tick_shake_animation(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let touching_water = entity.touching_water.load(Ordering::SeqCst);
        let on_ground = entity.on_ground.load(Ordering::Relaxed);
        let is_pathfinding = !self
            .mob_entity
            .navigator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_idle();

        // Vanilla's `aiStep` gates the shake start on the *latched* `isWet` flag (set by the
        // previous tick's `tick()` while in water and surviving until the shake cycle ends),
        // not on being in water right now -- the wolf actually starts shaking after it has
        // already left the water. Read the flag before this tick's `touching_water` update
        // below overwrites it.
        let was_wet = self.is_wet.load(Ordering::Relaxed);
        if was_wet && !self.is_shaking.load(Ordering::Relaxed) && !is_pathfinding && on_ground {
            self.is_shaking.store(true, Ordering::Relaxed);
            self.shake_anim.store(0f32.to_bits(), Ordering::Relaxed);
            world.send_entity_status(entity, EntityStatus::ShakeWetness, None);
        }

        if touching_water {
            self.is_wet.store(true, Ordering::Relaxed);
            if self.is_shaking.load(Ordering::Relaxed) {
                world.send_entity_status(entity, EntityStatus::CancelShakeWetness, None);
                self.is_shaking.store(false, Ordering::Relaxed);
                self.shake_anim.store(0f32.to_bits(), Ordering::Relaxed);
            }
            return;
        }

        if !self.is_shaking.load(Ordering::Relaxed) {
            return;
        }

        let shake_anim = f32::from_bits(self.shake_anim.load(Ordering::Relaxed));
        if shake_anim == 0.0 {
            entity.play_sound(Sound::EntityWolfShake);
        }

        let new_shake_anim = shake_anim + 0.05;

        if shake_anim >= 2.0 {
            self.is_wet.store(false, Ordering::Relaxed);
            self.is_shaking.store(false, Ordering::Relaxed);
            self.shake_anim.store(0f32.to_bits(), Ordering::Relaxed);
            return;
        }

        self.shake_anim
            .store(new_shake_anim.to_bits(), Ordering::Relaxed);

        if new_shake_anim > 0.4 {
            let width = entity.entity_dimension.load().width;
            let count = shake_particle_count(new_shake_anim);
            let pos = entity.pos.load();
            world.spawn_particle(
                Vector3::new(pos.x, pos.y + 0.8, pos.z),
                Vector3::new(width * 0.5, 0.0, width * 0.5),
                1.0,
                count,
                Particle::Splash,
            );
        }
    }
}

impl AgeableMob for WolfEntity {
    fn get_ageable_data(&self) -> &AgeableData {
        &self.ageable_data
    }
}

impl Animal for WolfEntity {
    fn as_ageable_mob(&self) -> Option<&dyn crate::entity::ageable::AgeableMob> {
        Some(self)
    }

    fn is_food(&self, item_stack: &ItemStack) -> bool {
        let item = item_stack.get_item();
        item.has_tag(&tag::Item::MINECRAFT_WOLF_FOOD) || item == &Item::BONE
    }
}

impl WolfEntity {
    fn sound_variant(&self) -> WolfSoundVariant {
        WolfSoundVariant::from_id(self.sound_variant.load(Ordering::Relaxed)).unwrap_or_default()
    }

    fn ambient_sound(&self) -> Sound {
        self.sound_variant().ambient_sound(self.is_baby())
    }
}

impl CustomSound for WolfEntity {
    fn death_sound(&self) -> Option<Sound> {
        Some(self.sound_variant().death_sound(self.is_baby()))
    }

    fn hurt_sound(&self) -> Option<Sound> {
        Some(self.sound_variant().hurt_sound(self.is_baby()))
    }
}

impl NeutralMob for WolfEntity {
    fn get_neutral_data(&self) -> &NeutralData {
        &self.neutral_data
    }
}

impl NBTStorage for WolfEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.mob_entity.living_entity.write_nbt(nbt);
        self.write_ageable_nbt(nbt);
        self.write_animal_nbt(nbt);
        // Vanilla Wolf.java persists collar color as a legacy dye-color id (0-15).
        nbt.put_byte(
            "CollarColor",
            self.collar_color.load(Ordering::Relaxed) as i8,
        );
        let variant_id = self.variant.load(Ordering::Relaxed);
        let variant_str = WolfVariant::all()
            .get(variant_id as usize)
            .map_or("minecraft:pale", WolfVariant::asset_id);
        nbt.put_string("variant", variant_str.to_string());
        nbt.put_string(
            "sound_variant",
            format!("minecraft:{}", self.sound_variant().to_name()),
        );
        nbt.put_bool("Sitting", self.mob_entity.is_ordered_to_sit());
        if let Some(owner) = self.mob_entity.owner.load() {
            nbt.put_uuid("Owner", owner);
        }
        self.write_anger_nbt(nbt);
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.mob_entity.living_entity.read_nbt_non_mut(nbt);
        self.read_ageable_nbt(nbt);
        self.read_animal_nbt(nbt);
        self.read_anger_nbt(nbt);
        if let Some(variant_str) = nbt.get_string("variant") {
            let variant =
                WolfVariant::from_name(variant_str).map_or(WolfVariant::Pale.id(), |v| v.id());
            self.variant.store(variant, Ordering::Relaxed);
        }
        if let Some(sound_str) = nbt.get_string("sound_variant")
            && let Some(sound_variant) = WolfSoundVariant::from_name(sound_str)
        {
            self.sound_variant
                .store(sound_variant as u8, Ordering::Relaxed);
        }
        if let Some(color) = nbt.get_byte("CollarColor") {
            self.collar_color.store(color as u8, Ordering::Relaxed);
        } else if let Some(color) = nbt.get_int("CollarColor") {
            self.collar_color.store(color as u8, Ordering::Relaxed);
        }
        if let Some(sitting) = nbt.get_bool("Sitting") {
            self.mob_entity.set_ordered_to_sit(sitting);
        }
        if let Some(owner) = nbt.get_uuid("Owner") {
            self.mob_entity.set_owner(owner);
        }
    }
}

impl Mob for WolfEntity {
    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn as_custom_sound(&self) -> Option<&dyn CustomSound> {
        Some(self)
    }

    fn as_neutral(&self) -> Option<&dyn NeutralMob> {
        Some(self)
    }

    fn as_animal(&self) -> Option<&dyn Animal> {
        Some(self)
    }

    /// Vanilla `Wolf.canMate` (Wolf.java:620-633): both wolves must be tamed, the partner must
    /// not be sitting, and both must be in love.
    fn can_breed_with(&self, mate: &dyn EntityBase) -> bool {
        if mate.get_entity().entity_uuid == self.get_entity().entity_uuid
            || !self.mob_entity.is_tamed()
            || mate.get_entity().entity_type != &EntityType::WOLF
        {
            return false;
        }
        let Some(mate_mob) = mate.get_mob() else {
            return false;
        };
        let mate_entity = mate_mob.get_mob_entity();
        // Vanilla tests `isInSittingPose()`; Pumpkin's wolf derives its sitting state from the
        // ordered-to-sit flag, so that is used as the approximation.
        mate_entity.is_tamed()
            && !mate_entity.is_ordered_to_sit()
            && self.mob_entity.is_in_love()
            && mate_entity.is_in_love()
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        self.tick_shake_animation();
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        // Vanilla Wolf.java#mobInteract: a tamed wolf, held item in the collar-dye tag,
        // and owned by the interacting player recolors the collar instead of anything else.
        if self.mob_entity.is_tamed() {
            if self.is_food(item_stack)
                && self.mob_entity.living_entity.health.load()
                    < self.mob_entity.living_entity.get_max_health()
            {
                // TamableAnimal.feed (TamableAnimal.java:135-140) is the first tamed-wolf
                // interaction branch (Wolf.java:453-459), before collar or sitting logic.
                crate::entity::passive::tamable::feed(
                    player,
                    item_stack,
                    &self.mob_entity.living_entity,
                    2.0,
                    2.0,
                    None,
                );
                return true;
            }

            let owned_by_player = self.mob_entity.owner.load() == Some(player.gameprofile.id);
            if tag::Item::MINECRAFT_WOLF_COLLAR_DYES
                .1
                .contains(&item_stack.item.id)
                && owned_by_player
            {
                if let Some(color_name) = item_stack.item.registry_key.strip_suffix("_dye") {
                    let new_color = DyeColor::from(color_name) as u8;
                    if new_color != self.collar_color.load(Ordering::Relaxed) {
                        self.set_collar_color(new_color);
                        item_stack.decrement_unless_creative(player.gamemode.load(), 1);
                        return true;
                    }
                }
            } else {
                // Wolf.java:481-490: `super.mobInteract` (the `Animal` feeding/breeding path)
                // first; if that does not consume the action, the owner toggles sitting, which
                // also stops navigation and clears the attack target.
                let parent_interaction =
                    self.animal_interact(player, item_stack, self.ambient_sound());
                if !parent_interaction && owned_by_player {
                    self.mob_entity
                        .set_ordered_to_sit(!self.mob_entity.is_ordered_to_sit());
                    self.mob_entity
                        .navigator
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .stop();
                    self.mob_entity.set_target(None);
                    self.sync_tame_metadata();
                    return true;
                }
                return parent_interaction;
            }
            // Wolf.java:505: a same-colour collar dye falls through to `super.mobInteract`.
            return self.animal_interact(player, item_stack, self.ambient_sound());
        }

        // Wolf.java:499: an angry wolf cannot be tamed with a bone.
        if item_stack.item.id != Item::BONE.id || self.is_angry() {
            return self.animal_interact(player, item_stack, self.ambient_sound());
        }

        item_stack.decrement_unless_creative(player.gamemode.load(), 1);

        let entity = &self.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let pos = entity.pos.load() + Vector3::new(0.0, f64::from(entity.height()), 0.0);

        if self.get_random().random_range(0..3) == 0 {
            self.mob_entity.set_owner(player.gameprofile.id);
            // Wolf.tryToTame (Wolf.java:508-518): navigation stopped, target cleared and
            // the fresh pet ordered to sit.
            self.mob_entity
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stop();
            self.mob_entity.set_target(None);
            self.mob_entity.set_ordered_to_sit(true);
            self.sync_tame_metadata();
            // TamableAnimal.setTame invokes Wolf.applyTamingSideEffects
            // (TamableAnimal.java:119-133; Wolf.java:432-440): a tamed wolf has a
            // 40-health maximum and is healed to that value.
            self.mob_entity.living_entity.set_max_health(40.0);
            self.mob_entity
                .living_entity
                .set_health(self.mob_entity.living_entity.get_max_health());
            world.spawn_particle(pos, Vector3::new(0.5, 0.5, 0.5), 1.0, 7, Particle::Heart);
        } else {
            world.spawn_particle(pos, Vector3::new(0.5, 0.5, 0.5), 1.0, 7, Particle::Smoke);
        }

        true
    }

    /// Vanilla `Wolf.wantsToAttack` (Wolf.java:638-648). The player/pvp branch checks only the
    /// server's pvp toggle, not scoreboard team allied-friendly-fire (`Player.canHarmPlayer`,
    /// Player.java:727-735) since Pumpkin has no team-alliance query wired to entities yet.
    /// The tamed-horse branch (`AbstractHorse.isTamed()`) is folded into the generic
    /// "any tamed `Mob`" check below since Pumpkin does not track horse taming separately.
    fn can_attack_with_owner(&self, target: &dyn EntityBase, owner: &dyn EntityBase) -> bool {
        let entity_type = target.get_entity().entity_type;

        if entity_type == &EntityType::CREEPER
            || entity_type == &EntityType::GHAST
            || entity_type == &EntityType::ARMOR_STAND
        {
            return false;
        }

        if entity_type == &EntityType::WOLF {
            let owner_uuid = owner.get_entity().entity_uuid;
            return target.get_mob().is_none_or(|target_mob| {
                !target_mob.get_mob_entity().is_tamed()
                    || target_mob.get_owner_uuid() != Some(owner_uuid)
            });
        }

        if target.get_player().is_some() && owner.get_player().is_some() {
            let world = self.get_entity().world.load_full();
            if let Some(server) = world.server.upgrade()
                && !server.advanced_config.pvp.enabled
            {
                return false;
            }
            return true;
        }

        !target
            .get_mob()
            .is_some_and(|target_mob| target_mob.get_mob_entity().is_tamed())
    }

    fn mob_set_variant_name(&self, name: &str) {
        let variant = WolfVariant::from_name(name).map_or(WolfVariant::Pale.id(), |v| v.id());
        self.variant.store(variant, Ordering::Relaxed);
    }

    fn mob_set_sound_variant_name(&self, name: &str) {
        if let Some(v) = WolfSoundVariant::from_name(name) {
            self.set_sound_variant(v);
        }
    }

    fn mob_init_data_tracker(&self) {
        let entity = self.get_entity();
        let is_baby = entity.age.load(Ordering::Relaxed) < 0;
        if is_baby {
            entity.set_synced_data(pumpkin_data::tracked_data::wolf::BABY_ID, true);
        }
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::WOLF_VARIANT_ID,
            VarInt(self.variant.load(Ordering::Relaxed) as i32),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::DATA_SOUND_VARIANT_ID,
            VarInt(self.sound_variant.load(Ordering::Relaxed) as i32),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::COLLAR_COLOR,
            VarInt(i32::from(self.collar_color.load(Ordering::Relaxed))),
        );
        // Vanilla syncs the tameable flag byte and owner so a sitting/tamed wolf renders
        // as such; `SitGoal` alone never pushed this to clients.
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::TAMEABLE_FLAGS,
            self.get_tame_flags(),
        );
        entity.set_synced_data(
            pumpkin_data::tracked_data::wolf::OWNER_UUID,
            self.mob_entity.owner.load(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::shake_particle_count;

    #[test]
    fn shake_particle_count_is_zero_at_threshold() {
        assert_eq!(shake_particle_count(0.4), 0);
    }

    #[test]
    fn shake_particle_count_peaks_near_quarter_cycle() {
        // sin((0.9 - 0.4) * PI) == sin(PI/2) == 1.0, so count should hit the full 7.
        assert_eq!(shake_particle_count(0.9), 7);
    }

    #[test]
    fn shake_particle_count_never_negative() {
        for i in 0..40 {
            let anim = i as f32 * 0.05;
            assert!(shake_particle_count(anim) >= 0);
        }
    }
}

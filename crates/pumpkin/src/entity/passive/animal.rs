use std::sync::Arc;

use pumpkin_data::particle::Particle;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::{Block, item_stack::ItemStack};

use crate::entity::{
    ageable::{AgeableMob, speed_up_seconds_when_feeding},
    mob::Mob,
    player::Player,
};
use crate::world::World;
use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};

/// `LevelReader.getPathfindingCostFromLightLevels` (`LevelReader.java:108-116`), negative in
/// the dark.
#[must_use]
pub fn pathfinding_cost_from_light_levels(world: &World, pos: &BlockPos) -> f32 {
    let brightness = f32::from(world.get_max_local_raw_brightness(pos)) / 15.0;
    let curved = brightness / 3.0f32.mul_add(-brightness, 4.0);
    (1.0 - curved).mul_add(world.dimension.ambient_light, curved) - 0.5
}

/// `Animal.getWalkTargetValue` (`Animal.java:92-94`).
#[must_use]
pub fn animal_walk_target_value(world: &World, pos: &BlockPos) -> f32 {
    if world.get_block(&pos.down()).id == Block::GRASS_BLOCK.id {
        return 10.0;
    }
    pathfinding_cost_from_light_levels(world, pos)
}

pub trait Animal: Mob {
    fn is_food(&self, item_stack: &ItemStack) -> bool;

    /// Vanilla `Animal.getWalkTargetValue` (`Animal.java:92`): grass is preferred, otherwise the
    /// position's light-dependent pathfinding cost is used. Reached through
    /// `Mob::get_walk_target_value`, which species with their own rule override.
    fn animal_walk_target_value(&self, pos: &BlockPos) -> f32 {
        let world = self.get_entity().world.load();
        animal_walk_target_value(&world, pos)
    }

    /// `ZombieHorse.canAgeUp` overrides this to `false` so babies never grow up from food.
    /// Every other current `Animal` implementor keeps the default (vanilla's own default is
    /// also `true`).
    fn can_age_up(&self) -> bool {
        true
    }

    /// This animal's `AgeableMob` view, for the feeding path (`Animal.mobInteract` calls
    /// `ageUp`). Animals that implement `AgeableMob` override it to return `Some(self)`; the rest
    /// (horses, llamas, cats, ocelots, nautilus) have no age-lock/forced-age state to route through.
    fn as_ageable_mob(&self) -> Option<&dyn AgeableMob> {
        None
    }

    fn play_eating_sound(&self, sound: Sound) {
        let mob_entity = self.get_mob_entity();
        let entity = &mob_entity.living_entity.entity;
        let world = entity.world.load();
        world.play_sound(sound, SoundCategory::Neutral, &entity.pos.load());
    }

    fn write_animal_nbt(&self, nbt: &mut pumpkin_nbt::compound::NbtCompound) {
        let mob_entity = self.get_mob_entity();
        let in_love = mob_entity
            .love_ticks
            .load(std::sync::atomic::Ordering::Relaxed);
        nbt.put_int("InLove", in_love);
        if let Some(uuid) = mob_entity.breeder.load() {
            nbt.put_uuid("LoveCause", uuid);
        }
    }

    fn read_animal_nbt(&self, nbt: &pumpkin_nbt::compound::NbtCompound) {
        let mob_entity = self.get_mob_entity();
        let in_love = nbt.get_int("InLove").unwrap_or(0);
        let love_cause = nbt.get_uuid("LoveCause");
        mob_entity.set_love_ticks(in_love, love_cause);
    }

    fn animal_interact(
        &self,
        player: &Arc<Player>,
        item_stack: &mut ItemStack,
        ambient_sound: Sound,
    ) -> bool {
        let mob_entity = self.get_mob_entity();
        if self.is_food(item_stack) {
            let age = mob_entity
                .living_entity
                .entity
                .age
                .load(std::sync::atomic::Ordering::Relaxed);

            if age >= 0 && mob_entity.is_breeding_ready() && !mob_entity.is_in_love() {
                item_stack.decrement_unless_creative(player.gamemode.load(), 1);

                mob_entity.set_love_ticks(600, Some(player.gameprofile.id));
                let entity = &mob_entity.living_entity.entity;
                let world = entity.world.load();
                let pos = entity.pos.load();

                world.send_entity_status(
                    entity,
                    pumpkin_data::entity::EntityStatus::InLoveHearts,
                    Some(ActorEventID::InLoveHearts),
                );

                world.spawn_particle(
                    pos + Vector3::new(0.0, f64::from(entity.height()), 0.0),
                    Vector3::new(0.5, 0.5, 0.5),
                    1.0,
                    7,
                    Particle::Heart,
                );
                world.play_sound(ambient_sound, SoundCategory::Neutral, &entity.pos.load());
                return true;
            }

            // Vanilla `Animal.mobInteract` (`Animal.java:141-146`): `canAgeUp()` is
            // `isBaby() && !isAgeLocked()`; an age-locked baby falls through to `Mob`.
            let ageable = self.as_ageable_mob();
            let can_age_up = self.can_age_up() && ageable.map_or(age < 0, AgeableMob::can_age_up);
            if can_age_up {
                item_stack.decrement_unless_creative(player.gamemode.load(), 1);
                let seconds = speed_up_seconds_when_feeding(-age);
                if let Some(ageable) = ageable {
                    ageable.age_up(seconds, true);
                } else {
                    // No age state to route through (see `as_ageable_mob`): same arithmetic
                    // as `AgeableMob.ageUp` without the forced-age bookkeeping.
                    let new_age = (age + seconds * 20).min(0);
                    mob_entity
                        .living_entity
                        .entity
                        .age
                        .store(new_age, std::sync::atomic::Ordering::Relaxed);
                }

                let entity = &mob_entity.living_entity.entity;
                let world = entity.world.load();
                let pos = entity.pos.load();

                world.spawn_particle(
                    pos + Vector3::new(0.0, f64::from(entity.height()), 0.0),
                    Vector3::new(0.5, 0.5, 0.5),
                    1.0,
                    7,
                    Particle::HappyVillager,
                );
                self.play_eating_sound(ambient_sound);
                return true;
            }
        }

        mob_entity.mob_interact(player, item_stack, self.can_be_leashed())
    }
}

#[must_use]
pub fn get_dye_color_from_item(item: &pumpkin_data::item::Item) -> Option<u8> {
    match item.registry_key {
        "white_dye" => Some(0),
        "orange_dye" => Some(1),
        "magenta_dye" => Some(2),
        "light_blue_dye" => Some(3),
        "yellow_dye" => Some(4),
        "lime_dye" => Some(5),
        "pink_dye" => Some(6),
        "gray_dye" => Some(7),
        "light_gray_dye" => Some(8),
        "cyan_dye" => Some(9),
        "purple_dye" => Some(10),
        "blue_dye" => Some(11),
        "brown_dye" => Some(12),
        "green_dye" => Some(13),
        "red_dye" => Some(14),
        "black_dye" => Some(15),
        _ => None,
    }
}

#[must_use]
pub const fn get_wool_item_for_color(color: u8) -> &'static pumpkin_data::item::Item {
    match color {
        0 => &pumpkin_data::item::Item::WHITE_WOOL,
        1 => &pumpkin_data::item::Item::ORANGE_WOOL,
        2 => &pumpkin_data::item::Item::MAGENTA_WOOL,
        3 => &pumpkin_data::item::Item::LIGHT_BLUE_WOOL,
        4 => &pumpkin_data::item::Item::YELLOW_WOOL,
        5 => &pumpkin_data::item::Item::LIME_WOOL,
        6 => &pumpkin_data::item::Item::PINK_WOOL,
        7 => &pumpkin_data::item::Item::GRAY_WOOL,
        8 => &pumpkin_data::item::Item::LIGHT_GRAY_WOOL,
        9 => &pumpkin_data::item::Item::CYAN_WOOL,
        10 => &pumpkin_data::item::Item::PURPLE_WOOL,
        11 => &pumpkin_data::item::Item::BLUE_WOOL,
        12 => &pumpkin_data::item::Item::BROWN_WOOL,
        13 => &pumpkin_data::item::Item::GREEN_WOOL,
        14 => &pumpkin_data::item::Item::RED_WOOL,
        _ => &pumpkin_data::item::Item::BLACK_WOOL,
    }
}

#[must_use]
pub fn get_carpet_color_from_item(item: &pumpkin_data::item::Item) -> Option<u8> {
    match item.registry_key {
        "white_carpet" => Some(0),
        "orange_carpet" => Some(1),
        "magenta_carpet" => Some(2),
        "light_blue_carpet" => Some(3),
        "yellow_carpet" => Some(4),
        "lime_carpet" => Some(5),
        "pink_carpet" => Some(6),
        "gray_carpet" => Some(7),
        "light_gray_carpet" => Some(8),
        "cyan_carpet" => Some(9),
        "purple_carpet" => Some(10),
        "blue_carpet" => Some(11),
        "brown_carpet" => Some(12),
        "green_carpet" => Some(13),
        "red_carpet" => Some(14),
        "black_carpet" => Some(15),
        _ => None,
    }
}

use std::any::Any;
use std::sync::Arc;

use crate::entity::player::Player;
use crate::entity::projectile::arrow::ArrowPickup;
use crate::entity::projectile::trident::TridentEntity;
use crate::entity::{Entity, EntityBase};
use crate::item::{ItemBehaviour, ItemMetadata};
use pumpkin_data::Enchantment;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::Sound;
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_util::GameMode;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::inventory::Inventory;

pub struct TridentItem;

impl ItemMetadata for TridentItem {
    fn ids() -> Box<[u16]> {
        [Item::TRIDENT.id].into()
    }
}

impl ItemBehaviour for TridentItem {
    fn normal_use(&self, _item: &Item, player: &Player) {
        let inventory = player.inventory();
        let stack = inventory.held_item();

        // Vanilla `TridentItem.use` (`TridentItem.java:122-135`) refuses a trident that
        // would break and refuses Riptide outside water or rain before starting use.
        let in_water_or_rain = player.living_entity.entity.is_in_water_or_rain();
        if !can_start_use(
            &stack,
            stack.get_enchantment_level(&Enchantment::RIPTIDE),
            in_water_or_rain,
        ) {
            return;
        }

        player
            .living_entity
            .set_active_hand(pumpkin_util::Hand::Right, stack, 72000);
    }

    #[expect(clippy::too_many_lines)]
    fn on_stopped_using(&self, _stack: &ItemStack, player: &Player) {
        let use_ticks = player
            .living_entity
            .item_use_time
            .load(std::sync::atomic::Ordering::Relaxed);
        let use_ticks = 72000 - use_ticks;

        if use_ticks < 10 {
            return;
        }

        let world = player.world();
        let mut stack_guard = player.inventory().held_item();

        // Check Riptide level
        let mut riptide_level = 0u32;
        if let Some(enchantments) =
            stack_guard.get_data_component::<pumpkin_data::data_component_impl::EnchantmentsImpl>()
        {
            for (enchantment, level) in enchantments.enchantment.iter() {
                if **enchantment == pumpkin_data::Enchantment::RIPTIDE {
                    riptide_level = *level as u32;
                }
            }
        }

        if riptide_level > 0 {
            // Vanilla `TridentItem.releaseUsing` (`TridentItem.java:69`): with a spin-attack
            // enchantment the release only does anything while the player is in water or
            // rain and is not riding another entity.
            let is_touching_water = player
                .living_entity
                .entity
                .touching_water
                .load(std::sync::atomic::Ordering::Relaxed);
            let block_pos = player.get_entity().block_pos.load();
            let rain_pos = BlockPos::floored(
                f64::from(block_pos.0.x),
                player.get_entity().bounding_box.load().max.y,
                f64::from(block_pos.0.z),
            );
            let is_raining = world.is_raining_at(&block_pos) || world.is_raining_at(&rain_pos);
            let is_passenger = player.get_entity().has_vehicle();

            if !(is_touching_water || is_raining) || is_passenger {
                player.living_entity.clear_active_hand();
                return;
            }
        }

        // `ItemStack.nextDamageWillBreak` and `awardStat(ITEM_USED)` apply to both the
        // spin-attack and the throw branch (`TridentItem.java:71-77`).
        if stack_guard.is_damageable()
            && stack_guard
                .get_max_damage()
                .is_some_and(|max| stack_guard.get_damage() + 1 >= max)
        {
            player.living_entity.clear_active_hand();
            return;
        }
        player.increment_stat(StatisticCategory::Used, Item::TRIDENT.id as i32, 1);

        if riptide_level > 0 {
            if let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
                && let Some(server) = world.server.upgrade()
            {
                let mut event =
                    crate::plugin::api::events::player::player_riptide::PlayerRiptideEvent {
                        player: player_arc,
                        item_name: "trident".to_string(),
                        cancelled: false,
                    };
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    player.living_entity.clear_active_hand();
                    return;
                }
            }

            let (yaw, pitch) = player.rotation();
            let look_vec = Vector3::rotation_vector(pitch as f64, yaw as f64);
            // Riptide's `trident_spin_attack_strength` is
            // `LevelBasedValue.perLevel(1.5F, 0.75F)` (`Enchantments.java:993`), i.e.
            // 1.5 at level 1 and +0.75 per level above the first.
            let speed = f64::from(riptide_level - 1).mul_add(0.75, 1.5);
            let launch_velocity = look_vec.multiply(speed, speed, speed);

            if player.gamemode.load() != GameMode::Creative {
                player.damage_held_item(1);
            }
            let spin_item = stack_guard.clone();
            player.get_entity().add_velocity(launch_velocity);
            if player
                .get_entity()
                .on_ground
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                player
                    .get_entity()
                    .move_self_with_collisions(player, Vector3::new(0.0, 1.2, 0.0));
            }
            player
                .living_entity
                .start_auto_spin_attack(20, 8.0, spin_item);

            let sound = match riptide_level {
                1 => Sound::ItemTridentRiptide1,
                2 => Sound::ItemTridentRiptide2,
                _ => Sound::ItemTridentRiptide3,
            };
            world.play_sound(
                sound,
                pumpkin_data::sound::SoundCategory::Players,
                &player.position(),
            );

            player.living_entity.clear_active_hand();
            return;
        }

        // Normal throw - spawn thrown trident
        // `TridentItem.releaseUsing` damages the stack without breaking it before
        // `consumeAndReturn(1, player)` creates the projectile stack
        // (`TridentItem.java:69-82`; `ItemStack.java:1088-1092`).
        if player.gamemode.load() != GameMode::Creative {
            stack_guard.hurt_without_breaking(1);
        }
        let thrown_item_stack = stack_guard.consume_and_return(1, player.is_creative());
        let (yaw, pitch) = player.rotation();
        let entity = Entity::new(world.clone(), player.position(), &EntityType::TRIDENT);
        let trident = TridentEntity::new_shot(
            entity,
            player.get_entity(),
            thrown_item_stack.clone(),
            // `TridentItem.java:96-98`: infinite materials make the trident creative-only.
            if player.is_creative() {
                ArrowPickup::CreativeOnly
            } else {
                ArrowPickup::Allowed
            },
        );
        trident.shoot_from_rotation(player.get_entity(), pitch, yaw, 0.0, 2.5, 1.0);
        // `ThrownTrident(level, owner, pickupItemStack)` passes the thrown stack as
        // `firedFromWeapon`, so `EnchantmentHelper.onProjectileSpawned` runs against it.
        trident.apply_on_projectile_spawned(&thrown_item_stack);
        world.spawn_entity(Arc::new(trident));

        world.play_sound(
            Sound::ItemTridentThrow,
            pumpkin_data::sound::SoundCategory::Players,
            &player.position(),
        );

        if player.gamemode.load() != GameMode::Creative {
            let inventory = player.inventory();
            let selected_slot = inventory.get_selected_slot() as usize;

            let main_hand_item = inventory.get_stack(selected_slot);
            if main_hand_item.item.id == Item::TRIDENT.id {
                inventory.set_stack(selected_slot, stack_guard.clone());
                player.sync_hand_slot(selected_slot, stack_guard.clone());
            } else {
                let off_hand_slot =
                    pumpkin_inventory::player::player_inventory::PlayerInventory::OFF_HAND_SLOT;
                let off_hand_item = inventory.get_stack(off_hand_slot);
                if off_hand_item.item.id == Item::TRIDENT.id {
                    inventory.set_stack(off_hand_slot, ItemStack::EMPTY.clone());
                    player.sync_hand_slot(off_hand_slot, ItemStack::EMPTY.clone());
                }
            }
        }

        player.living_entity.clear_active_hand();
    }

    fn can_mine(&self, player: &Player) -> bool {
        player.gamemode.load() != GameMode::Creative
    }

    fn get_use_duration(&self) -> i32 {
        72000
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// Vanilla `TridentItem.use` (`TridentItem.java:125-130`) applies both checks before
// `startUsingItem`.
fn can_start_use(stack: &ItemStack, riptide_level: i32, in_water_or_rain: bool) -> bool {
    if stack.is_damageable()
        && stack
            .get_max_damage()
            .is_some_and(|max| stack.get_damage() + 1 >= max)
    {
        return false;
    }

    riptide_level <= 0 || in_water_or_rain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trident_use_rejects_breaking_and_dry_riptide() {
        let mut trident = ItemStack::new(1, &Item::TRIDENT);
        trident.set_damage(249);

        assert!(!can_start_use(&trident, 0, false));
        assert!(!can_start_use(&ItemStack::new(1, &Item::TRIDENT), 1, false));
        assert!(can_start_use(&ItemStack::new(1, &Item::TRIDENT), 1, true));
        assert!(can_start_use(&ItemStack::new(1, &Item::TRIDENT), 0, false));
    }
}

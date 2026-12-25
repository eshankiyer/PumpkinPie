#[allow(clippy::wildcard_imports)]
use super::*;
use pumpkin_util::version::JavaMinecraftVersion;

impl JavaClient {
    pub fn handle_use_item(&self, player: &Arc<Player>, use_item: &SUseItem, server: &Arc<Server>) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();

        self.update_sequence(use_item.sequence.0);
        let inventory = player.inventory();
        let Ok(hand) = Hand::from_packet_id(use_item.hand.0) else {
            self.try_kick(&TextComponent::text("InvalidHand"));
            return;
        };
        // Clients before 1.21 do not send a rotation with this packet; the server already holds
        // the one they mean.
        let (use_yaw, use_pitch) = if self.version.load() >= JavaMinecraftVersion::V_1_21 {
            if !use_item.yaw.is_finite() || !use_item.pitch.is_finite() {
                self.try_kick(&TextComponent::text("Invalid item use rotation"));
                return;
            }
            (use_item.yaw, use_item.pitch)
        } else {
            player.rotation()
        };

        let mut item_in_hand = inventory.get_stack_in_hand(hand);
        if item_in_hand.is_empty() {
            return;
        }

        let entity = player.get_entity();
        let target_yaw = wrap_degrees(use_yaw) % 360.0;
        let target_pitch = wrap_degrees(use_pitch);
        if target_yaw != entity.yaw.load() || target_pitch != entity.pitch.load() {
            entity.set_rotation(target_yaw, target_pitch);
        }

        // Vanilla ServerPlayerGameMode.useItem returns PASS for spectators after
        // packet bookkeeping, but before touching the held item or firing events.
        if player.gamemode.load() == GameMode::Spectator {
            return;
        }

        // ServerPlayerGameMode.useItem returns PASS when the stack's cooldown group is
        // active, before the item is read, consumed or dispatched. ItemCooldowns keys
        // the cooldown by the use_cooldown component's group, falling back to the item
        // id, so the lookup happens for every stack and not only for stacks carrying
        // the component.
        let cooldown_group = item_in_hand
            .get_use_cooldown()
            .and_then(|cooldown| cooldown.cooldown_group.clone())
            .unwrap_or_else(|| item_in_hand.item.registry_key.to_string());
        if player.is_on_cooldown(&cooldown_group) {
            return;
        }

        let mut consume_event =
            crate::plugin::api::events::player::player_item_consume::PlayerItemConsumeEvent::new(
                player.clone(),
                item_in_hand.item.registry_key.to_string(),
            );
        server
            .plugin_manager
            .fire_blocking(server, &mut consume_event);
        if consume_event.cancelled {
            return;
        }

        let hit_result = player.world().raycast(
            player.eye_position(),
            player
                .eye_position()
                .add(&(Vector3::rotation_vector(f64::from(use_pitch), f64::from(use_yaw)) * 4.5)),
            |pos, world| {
                let block = world.get_block(pos);
                block != &Block::AIR && block != &Block::WATER && block != &Block::LAVA
            },
        );

        let event = if let Some((hit_pos, _hit_dir)) = hit_result {
            PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                player.world().get_block(&hit_pos),
                Some(hit_pos),
            )
        } else {
            PlayerInteractEvent::new(player, InteractAction::RightClickAir, &Block::AIR, None)
        };
        let (item_for_use, stack_for_use) = (item_in_hand.item, item_in_hand.clone());
        Self::prepare_hand_item_for_use(player, hand, &mut item_in_hand);

        if !Self::should_continue_use_after_fish_event(server, player, hand, item_for_use) {
            return;
        }

        send_cancellable_blocking! {{
            server;
            event;
            'after: {
                server
                    .item_registry
                    .on_use_with_rotation(&stack_for_use, player, use_yaw, use_pitch);
            }
        }}
    }

    fn prepare_hand_item_for_use(player: &Arc<Player>, hand: Hand, held: &mut ItemStack) {
        let inventory = player.inventory();

        // Vanilla `Item.use` starts consumables, shields, and kinetic weapons
        // (`Item.java:189-209`); all three use the stack's long-use duration
        // (`Item.java:310-316`).
        if held.get_data_component::<ConsumableImpl>().is_some()
            || held.get_data_component::<BlocksAttacksImpl>().is_some()
            || held.get_data_component::<KineticWeaponImpl>().is_some()
        {
            // If its food we want to make sure we can actually consume it
            if let Some(food) = held.get_data_component::<FoodImpl>() {
                if player
                    .abilities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .invulnerable
                    || food.can_always_eat
                    || player.hunger_manager.level.load() < 20
                {
                    player.living_entity.set_active_hand(
                        hand,
                        held.clone(),
                        held.get_max_use_time(),
                    );
                }
            } else {
                player
                    .living_entity
                    .set_active_hand(hand, held.clone(), held.get_max_use_time());
            }
        }
        let equipment_slot = held
            .get_data_component::<EquippableImpl>()
            .filter(|equippable| equippable.swappable)
            .map(|equippable| equippable.slot.clone());
        if let Some(slot) = equipment_slot {
            // The equipment lock has to be released before touching the hand again:
            // the off hand lives in the same map, so holding it here would deadlock.
            let current_equipped = inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&slot);
            if current_equipped.are_items_and_components_equal(held) {
                return;
            }

            player.enqueue_equipment_change(&slot, held);

            let equipped = if current_equipped.is_empty() {
                let equipped = held.clone();
                held.decrement_unless_creative(player.gamemode.load(), 1);
                equipped
            } else {
                std::mem::replace(held, current_equipped)
            };
            inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(&slot, equipped);
            inventory.set_stack_in_hand(hand, held.clone());
        }
    }

    fn should_continue_use_after_fish_event(
        server: &Arc<Server>,
        player: &Arc<Player>,
        hand: Hand,
        item_for_use: &Item,
    ) -> bool {
        if item_for_use.id != Item::FISHING_ROD.id {
            return true;
        }

        // TODO: Apply fishing rod durability on retrieval based on catch type.
        let mut fish_event = PlayerFishEvent::new(
            player.clone(),
            None,
            uuid::Uuid::nil(),
            String::new(),
            PlayerFishState::Fishing,
            hand,
            0,
        );
        server.plugin_manager.fire_blocking(server, &mut fish_event);
        !fish_event.cancelled
    }
}

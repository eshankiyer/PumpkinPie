#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::registry::{ItemRegistry, should_try_block_placement};
use pumpkin_data::tag::Taggable;

/// `AxeItem.useOn` (`AxeItem.java:64-66`) does not use a main-hand axe while an
/// off-hand `BLOCKS_ATTACKS` item is active, except during secondary use.
fn axe_use_blocked_by_offhand(
    hand: Hand,
    item: &ItemStack,
    off_hand_item: &ItemStack,
    secondary_use_active: bool,
) -> bool {
    uses_main_hand(hand)
        && item
            .get_item()
            .has_tag(&pumpkin_data::tag::Item::MINECRAFT_AXES)
        && off_hand_item
            .get_data_component::<BlocksAttacksImpl>()
            .is_some()
        && !secondary_use_active
}

/// `ServerGamePacketListenerImpl.handleUseItemOn`'s hit-location guard
/// (ServerGamePacketListenerImpl.java:1346-1348): the packet carries the hit point relative to
/// the block, so vanilla accepts only points within 1.0000001 of the block centre on every axis.
fn valid_block_hit_cursor(cursor_pos: &Vector3<f32>) -> bool {
    const LIMIT: f64 = 1.0000001;

    (f64::from(cursor_pos.x) - 0.5).abs() < LIMIT
        && (f64::from(cursor_pos.y) - 0.5).abs() < LIMIT
        && (f64::from(cursor_pos.z) - 0.5).abs() < LIMIT
}

impl JavaClient {
    #[allow(clippy::too_many_lines)]
    pub fn handle_use_item_on(
        &self,
        player: &Arc<Player>,
        use_item_on: &SUseItemOn,
        server: &Arc<Server>,
    ) -> Result<(), BlockPlacingError> {
        if !player.has_client_loaded() {
            return Ok(());
        }
        player.update_last_action_time();
        self.update_sequence(use_item_on.sequence.0);

        let position = use_item_on.position;
        let cursor_pos = use_item_on.cursor_pos;

        let mut should_try_decrement = false;

        if !player.can_interact_with_block_at(&position, 1.0) {
            // TODO: maybe log?
            return Err(BlockPlacingError::BlockOutOfReach);
        }

        if !valid_block_hit_cursor(&cursor_pos) {
            tracing::warn!(
                ?position,
                ?cursor_pos,
                "rejecting invalid block hit location"
            );
            return Ok(());
        }

        let Ok(face) = BlockDirection::try_from(use_item_on.face.0) else {
            return Err(BlockPlacingError::InvalidBlockFace);
        };

        let Ok(hand) = Hand::from_packet_id(use_item_on.hand.0) else {
            return Err(BlockPlacingError::InvalidHand);
        };

        let entity = &player.get_entity();
        let world = entity.world.load_full();

        // ServerGamePacketListenerImpl.handleUseItemOn reports the build limit to the
        // player instead of silently dropping an out-of-range interaction, using the overlay
        // channel (`ServerPlayer.java:1798-1805`).
        if position.0.y > world.get_top_y() {
            player.send_overlay_message(
                &TextComponent::translate_cross(
                    translation::java::BUILD_TOOHIGH,
                    translation::bedrock::BUILD_TOOHIGH,
                    vec![TextComponent::text(world.get_top_y().to_string())],
                )
                .color_named(pumpkin_util::text::color::NamedColor::Red),
            );
            return Ok(());
        }
        if position.0.y < world.get_bottom_y() {
            player.send_overlay_message(
                &TextComponent::translate_cross(
                    translation::java::BUILD_TOOLOW,
                    translation::bedrock::BUILD_TOOLOW,
                    vec![TextComponent::text(world.get_bottom_y().to_string())],
                )
                .color_named(pumpkin_util::text::color::NamedColor::Red),
            );
            return Ok(());
        }
        // isUnderSpawnProtection and ServerLevel.mayInteract both gate the
        // interaction before ServerPlayerGameMode.useItemOn runs.
        if player.is_under_spawn_protection(server, &world, &position)
            || !world
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_block(position.0.x, position.0.z)
        {
            return Ok(());
        }

        let block = world.get_block(&position);

        // ServerPlayerGameMode.useItemOn asks the block for a menu provider when the
        // player is a spectator and never runs the normal block-use callback.
        if player.gamemode.load() == GameMode::Spectator {
            let event = PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                block,
                Some(position),
            );

            send_cancellable_blocking! {{
                server;
                event;
                'cancelled: {
                    let state_id = world.get_block_state_id(&position);
                    player.try_send_client_packet(&CBlockUpdate::new(
                        position,
                        VarInt(i32::from(state_id.as_u16())),
                    ));
                    return Ok(());
                }
            }}

            let hit = BlockHitResult {
                face: &face,
                cursor_pos: &cursor_pos,
            };
            server
                .block_registry
                .on_use_for_spectator(block, player, &position, &hit, server, &world);
            return Ok(());
        }

        let inventory = player.inventory();
        let held_item = inventory.held_item();
        let off_hand_item = inventory.off_hand_item();
        let held_item_empty = held_item.is_empty();
        let off_hand_item_empty = off_hand_item.is_empty();

        let mut item = inventory.get_stack_in_hand(hand);
        let stack_before_block_use = item.clone();
        let item_id = item.item.id;
        player.increment_stat(StatisticCategory::Used, item_id as i32, 1);

        let event = PlayerInteractEvent::new(
            player,
            InteractAction::RightClickBlock,
            block,
            Some(position),
        );

        send_cancellable_blocking! {{
            server;
            event;
            'cancelled: {
                let state_id = world.get_block_state_id(&position);
                player.try_send_client_packet(&CBlockUpdate::new(
                    position,
                    VarInt(i32::from(state_id.as_u16())),
                ));
                return Ok(());
            }
        }}

        let equipment_slot = if uses_main_hand(hand) {
            EquipmentSlot::MAIN_HAND
        } else {
            EquipmentSlot::OFF_HAND
        };

        let sneaking = player.get_entity().is_sneaking();

        // Code based on the java class ServerPlayerInteractionManager
        if !(sneaking && (!held_item_empty || !off_hand_item_empty)) {
            let result = Self::call_use_item_on(
                player,
                hand,
                &position,
                &cursor_pos,
                face,
                &mut item,
                &equipment_slot,
                &world,
                block,
                server,
            );
            if result.consumes_action() {
                // TODO: Trigger ANY_BLOCK_USE Criteria

                player.write_back_used_stack(hand, &stack_before_block_use, item);
                if matches!(result, BlockActionResult::SuccessServer) {
                    player.swing_hand(hand, true);
                }
                return Ok(());
            }
        }

        let slot_index = if uses_main_hand(hand) {
            inventory.get_selected_slot() as usize
        } else {
            PlayerInventory::OFF_HAND_SLOT
        };

        // `ServerPlayerGameMode.useItemOn` (`ServerPlayerGameMode.java:386-404`) passes for an
        // empty hand and for a stack on cooldown, which also covers block placement.
        if item.is_empty() || ItemRegistry::is_on_cooldown(&item, player) {
            return Ok(());
        }

        let before = item.clone();

        // Vanilla `ItemStack.useOn` checks `canPlaceOnBlockInAdventureMode` before dispatching
        // to the item (`ItemStack.java:357-365`); `ServerPlayerGameMode.useItemOn` reaches this
        // fallback after block interaction (`ServerPlayerGameMode.java:386-395`).
        if player.gamemode.load() == GameMode::Adventure
            && !player
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .allow_modify_world
            && !item.can_place_on_block_in_adventure_mode(block, world.get_block_state(&position))
        {
            return Ok(());
        }

        // `AxeItem.useOn` (`AxeItem.java:64-66`) passes when the main-hand axe is
        // blocked by an off-hand item with `BLOCKS_ATTACKS`, unless secondary use is active.
        if axe_use_blocked_by_offhand(hand, &item, &off_hand_item, sneaking) {
            return Ok(());
        }

        let item_result = server
            .item_registry
            .use_on_block(&mut item, player, position, face, cursor_pos, block, server);

        // Check if the item is a block, because not every item can be placed :D
        let item_id = item.item.id;
        // `PlaceOnWaterBlockItem.useOn` returns PASS: lily pads and frogspawn are only placed
        // by `use`, which aims at the fluid surface (`item/items/place_on_water.rs`).
        if should_try_block_placement(&item_result)
            && let Some(block) = Block::from_item_id(item_id)
            && !places_only_on_water(item_id)
        {
            should_try_decrement =
                Self::run_is_block_place(player, block, server, use_item_on, position, face)?;
        }

        if should_try_decrement {
            // TODO: Config
            // Decrease block count
            if player.gamemode.load() != GameMode::Creative {
                item.decrement(1);
            }
        }

        let after = item.clone();

        // `ServerGamePacketListenerImpl.handleUseItemOn` swings the hand for SUCCESS_SERVER; the
        // client already swings by itself for SUCCESS.
        if matches!(item_result, BlockActionResult::SuccessServer) {
            player.swing_hand(hand, true);
        }

        // NOTE: the equipment-break entity status (item_break sound/particles) is NOT
        // broadcast here. A stack reaching zero via placement/consumption (spawn eggs,
        // the last block in a stack, ...) is not the same event as a damageable item's
        // durability reaching zero -- vanilla only plays the break effect for the latter.
        // Actual tool-durability breakage already broadcasts this status correctly,
        // gated on `DamageResult::Broken`, in `Player::damage_item_in_slot`.

        if !after.are_equal(&before) {
            player.sync_hand_slot(slot_index, after.clone());
            inventory.set_stack_in_hand(hand, after);
        }

        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn call_use_item_on(
        player: &Arc<Player>,
        hand: Hand,
        position: &BlockPos,
        cursor_pos: &Vector3<f32>,
        face: BlockDirection,
        held_item: &mut ItemStack,
        equipment_slot: &EquipmentSlot,
        world: &Arc<World>,
        block: &Block,
        server: &Arc<Server>,
    ) -> BlockActionResult {
        let result = server.block_registry.use_with_item(
            block,
            player,
            position,
            &BlockHitResult {
                face: &face,
                cursor_pos,
            },
            held_item,
            equipment_slot,
            server,
            world,
        );

        if result.consumes_action() {
            // TODO: Trigger ITEM_USED_ON_BLOCK Criteria
            return result;
        }

        // BlockState.useItemOn only falls back to useWithoutItem for the main hand,
        // so an off-hand pass must stay passive.
        if uses_main_hand(hand) && matches!(result, BlockActionResult::PassToDefaultBlockAction) {
            let result = server.block_registry.on_use(
                block,
                player,
                position,
                &BlockHitResult {
                    face: &face,
                    cursor_pos,
                },
                server,
                world,
            );

            if result.consumes_action() {
                // TODO: Trigger DEFAULT_BLOCK_USE Criteria
                return result;
            }
        }

        BlockActionResult::Pass
    }

    fn run_is_block_place(
        player: &Arc<Player>,
        block: &'static Block,
        server: &Arc<Server>,
        use_item_on: &SUseItemOn,
        location: BlockPos,
        face: BlockDirection,
    ) -> Result<bool, BlockPlacingError> {
        match server
            .block_registry
            .place_block(player, block, server, use_item_on, location, face)
        {
            Ok(Some((final_block_pos, new_state))) => {
                player.try_send_client_packet(&CBlockUpdate::new(
                    final_block_pos,
                    VarInt(i32::from(new_state.as_u16())),
                ));
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(crate::block::registry::BlockPlacingError::InvalidGamemode) => {
                Err(BlockPlacingError::InvalidGamemode)
            }
            Err(crate::block::registry::BlockPlacingError::BlockOutOfWorld) => {
                Err(BlockPlacingError::BlockOutOfWorld)
            }
        }
    }
}

/// Items backed by vanilla `PlaceOnWaterBlockItem`, whose `useOn` always passes.
const fn places_only_on_water(item_id: u16) -> bool {
    item_id == pumpkin_data::item::Item::LILY_PAD.id
        || item_id == pumpkin_data::item::Item::FROGSPAWN.id
}

#[cfg(test)]
mod tests {
    use super::{axe_use_blocked_by_offhand, places_only_on_water};

    #[test]
    fn place_on_water_items_skip_use_on_placement() {
        assert!(places_only_on_water(Item::LILY_PAD.id));
        assert!(places_only_on_water(Item::FROGSPAWN.id));
        assert!(!places_only_on_water(Item::STONE.id));
        assert!(!places_only_on_water(Item::SEA_PICKLE.id));
    }
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_util::Hand;

    #[test]
    // `AxeItem.useOn` (`AxeItem.java:64-66`) only blocks the main-hand action.
    fn axe_use_respects_offhand_attack_blocking() {
        let axe = ItemStack::static_new_java(1, &Item::IRON_AXE);
        let shield = ItemStack::static_new_java(1, &Item::SHIELD);

        assert!(axe_use_blocked_by_offhand(
            Hand::Right,
            &axe,
            &shield,
            false
        ));
        assert!(!axe_use_blocked_by_offhand(
            Hand::Right,
            &axe,
            &shield,
            true
        ));
        assert!(!axe_use_blocked_by_offhand(
            Hand::Left,
            &axe,
            &shield,
            false
        ));
    }
}

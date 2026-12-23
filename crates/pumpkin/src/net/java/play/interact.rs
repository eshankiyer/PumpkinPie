#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    #[expect(clippy::too_many_lines)]
    pub fn handle_interact(
        &self,
        player: &Arc<Player>,
        interact: &SInteract,
        server: &Arc<Server>,
    ) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();
        let entity_id = interact.entity_id;

        let sneaking = interact.sneaking;
        let player_entity = &player.get_entity();
        if player_entity.is_sneaking() != sneaking {
            player_entity.set_sneaking(sneaking);
        }
        let Ok(action) = ActionType::try_from(interact.r#type.0) else {
            self.try_kick(&TextComponent::text("Invalid action type"));
            return;
        };

        // Resolve the target entity for the event
        let world = player_entity.world.load_full();
        let player_target = world.get_player_by_id(entity_id.0);
        let target: Option<Arc<dyn EntityBase>> = player_target
            .as_ref()
            .map(|p| Arc::clone(p) as Arc<dyn EntityBase>)
            .or_else(|| world.get_entity_by_id(entity_id.0));

        if let Some(target) = target {
            // `ServerGamePacketListenerImpl.handleInteract` (`ServerGamePacketListenerImpl.java:
            // 1837-1840`) rejects an entity interaction outside the player's interaction range
            // before dispatching either spectator camera selection or the interaction event.
            if target.get_entity().is_removed()
                || !player.is_within_entity_interaction_range(
                    target.get_entity().bounding_box.load(),
                    3.0,
                )
            {
                return;
            }

            if player.gamemode.load() == GameMode::Spectator {
                player.camera_target_id.store(Some(entity_id.0));
                player.try_send_client_packet(&CSetCamera::new(entity_id));
                return;
            }
            send_cancellable_blocking! {{
                server;
                PlayerInteractEntityEvent::new(
                    player,
                    Arc::clone(&target),
                    action,
                    interact.target_position,
                    sneaking,
                );

                'after: {
                    match event.action {
                        ActionType::Attack => {
                            let config = &server.advanced_config.pvp;
                            if entity_id.0 == player.entity_id() {
                                self.try_kick(&TextComponent::translate_cross(translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, []));
                                return;
                            }

                            let main_hand = player.inventory().held_item();
                            // `Player.isWithinAttackRange` uses the held weapon's attack range
                            // for attack interactions (`Player.java:2010-2012`).
                            if !player.is_within_attack_range(
                                &main_hand,
                                event.target.get_entity().bounding_box.load(),
                                ATTACK_PACKET_RANGE_BUFFER,
                            ) {
                                return;
                            }

                            if !pvp_allows_attack(config.enabled, player_target.is_some()) {
                                return;
                            }

                            if let Some(player_victim) = &player_target {
                                if player_victim.living_entity.health.load() <= 0.0 {
                                    return;
                                }
                                if config.protect_creative
                                    && player_victim.gamemode.load() == GameMode::Creative
                                {
                                    world.play_sound(
                                        Sound::EntityPlayerAttackNodamage,
                                        SoundCategory::Players,
                                        &player_victim.position(),
                                    );
                                    return;
                                }
                            }
                            player.attack(&event.target);
                        }
                        ActionType::Interact | ActionType::InteractAt => {
                            if event.action == ActionType::InteractAt
                                && let Some(pos) = interact.target_position
                            {
                                let mut at_event = crate::plugin::api::events::player::player_interact_at_entity::PlayerInteractAtEntityEvent::new(
                                    player.clone(),
                                    entity_id.0,
                                    pos.x,
                                    pos.y,
                                    pos.z,
                                    u8::from(interact.hand.map_or(0, |h| h.0) != 0),
                                );
                                server.plugin_manager.fire_blocking(server, &mut at_event);
                                if at_event.cancelled {
                                    return;
                                }
                            }
                            let mut stack = player.inventory().held_item();
                            let original_stack = stack.clone();
                            let creative = player.gamemode.load() == GameMode::Creative;
                            // CuredZombieVillager fires when conversion actually completes
                            // (ZombieVillagerEntity::finish_conversion), gated on the zombie
                            // villager having Weakness -- not immediately on this click,
                            // regardless of whether curing even started.
                            let target_entity = event.target.get_entity();
                            if target_entity.entity_type.resource_name == "zombie_villager"
                                && stack.item.registry_key == "golden_apple"
                            {
                                player.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::CuredZombieVillager);
                            }

                            let item_id = stack.item.id;
                            let before = stack.clone();
                            let interacted = event.target.interact(player, &mut stack);
                            if interacted {
                                if creative {
                                    // `Player.interactOn` restores a creative stack's count
                                    // after a consuming entity interaction (`Player.java:832-840`).
                                    crate::entity::player::restore_creative_interaction_count(
                                        &mut stack,
                                        original_stack.item_count,
                                    );
                                }
                            } else {
                                if creative {
                                    // `Player.interactOn` uses a clone for item interaction in
                                    // infinite-materials mode (`Player.java:841-847`).
                                    stack = original_stack.clone();
                                }
                                server
                                    .item_registry
                                    .use_on_entity(&mut stack, player, event.target);
                                if creative {
                                    stack = original_stack;
                                }
                            }
                            // `hurtAndBreak` reports a break once (ITEM_BROKEN and the break
                            // event); interactions that empty the passed stack leave that to
                            // this one place. Vanilla `Player.interactOn` awards no ITEM_USED.
                            // Only a changed stack is written back, so a handler that damaged
                            // the held slot directly is not undone by the stale copy.
                            if !stack.are_equal(&before) {
                                if before.is_damageable() && stack.is_empty() {
                                    player.increment_stat(
                                        StatisticCategory::Broken,
                                        item_id as i32,
                                        1,
                                    );
                                    player.world().send_entity_status(
                                        player.get_entity(),
                                        crate::entity::equipment_break_status(&EquipmentSlot::MAIN_HAND),
                                        None,
                                    );
                                }
                                player.inventory().set_held_item(stack);
                            }
                        }
                    }
                }
            }}
        } else {
            // Entity not found
            send_cancellable_blocking! {{
                server;
                PlayerInteractUnknownEntityEvent::new(player, entity_id.0, action);

                'after: {
                    if event.action == ActionType::Attack {
                        error!(
                            "Player id {} interacted with entity id {}, which was not found.",
                            player.entity_id(),
                            event.entity_id
                        );
                        self.try_kick(&TextComponent::translate_cross(translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED, []));
                    }
                }
            }}
        }
    }
}

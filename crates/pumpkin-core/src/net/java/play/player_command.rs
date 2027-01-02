#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    #[expect(clippy::too_many_lines)]
    pub fn handle_player_command(
        &self,
        player: &Arc<Player>,
        command: &SPlayerCommand,
        server: &Arc<Server>,
    ) {
        if command.entity_id != player.entity_id().into() {
            return;
        }
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();

        let entity = &player.get_entity();
        let jump_boost = command.jump_boost.0;
        match command.action {
            Action::StartSprinting => {
                if !entity.is_sprinting() {
                    send_cancellable_blocking! {{
                        server;
                        PlayerToggleSprintEvent::new(player.clone(), true);
                        'after: {
                            player.set_sprinting(event.is_sprinting);
                            player.update_player_pose();
                        }
                    }}
                }
            }
            Action::StopSprinting => {
                if entity.is_sprinting() {
                    send_cancellable_blocking! {{
                        server;
                        PlayerToggleSprintEvent::new(player.clone(), false);
                        'after: {
                            player.set_sprinting(event.is_sprinting);
                            player.update_player_pose();
                        }
                    }}
                }
            }
            Action::LeaveBed => player.wake_up(),

            Action::StartHorseJump => {
                // `ServerGamePacketListenerImpl.handlePlayerCommand` checks `canJump`, then
                // calls `handleStartJump` (`ServerGamePacketListenerImpl.java:1721-1727`).
                let vehicle = entity
                    .vehicle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let controls_vehicle = controls_vehicle(player, vehicle.as_ref());
                if let Some(vehicle) = vehicle
                    && controls_vehicle
                    && let Some(mob) = vehicle.get_mob()
                    && jump_boost > 0
                    && mob.can_jump()
                {
                    // `AbstractHorse.onPlayerJump` stores the charge for `tickRidden`
                    // (`AbstractHorse.java:720-738,878-895`); the shared Mob hooks expose that
                    // server-side path to the packet handler.
                    mob.on_player_jump(jump_boost);
                    mob.handle_start_jump(jump_boost);
                }
            }
            Action::StopHorseJump => {
                // `ServerGamePacketListenerImpl.handlePlayerCommand` forwards stop-jump to the
                // controlled vehicle (`ServerGamePacketListenerImpl.java:1729-1732`).
                let vehicle = entity
                    .vehicle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(vehicle) = vehicle
                    && let Some(mob) = vehicle.get_mob()
                {
                    mob.handle_stop_jump();
                }
            }
            Action::OpenVehicleInventory => {
                // Vanilla dispatches OPEN_INVENTORY to the ridden vehicle's custom inventory
                // hook (`ServerGamePacketListenerImpl.java:1734-1737`); the horse and nautilus
                // implementations eventually use `ServerPlayer.openHorseInventory` and
                // `openNautilusInventory` (`ServerPlayer.java:1372-1395`).
                let vehicle = entity
                    .vehicle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(vehicle) = vehicle
                    && let Some(mob) = vehicle.get_mob()
                {
                    mob.open_custom_inventory_screen(player);
                }
            }
            Action::StartFlyingElytra => {
                // Vanilla `ServerGamePacketListenerImpl.handlePlayerCommand` START_FALL_FLYING
                // (`ServerGamePacketListenerImpl.java:1739-1742`): `Player.tryToStartFallFlying`
                // starts the glide only when not already gliding, a valid glider passes
                // `canGlide`, and the player is not in water; otherwise `stopFallFlying`
                // resyncs the shared flag so the client ends its glide animation.
                let living = &player.living_entity;
                let caller: Arc<dyn EntityBase> = player.clone();
                let try_start = player.try_to_start_fall_flying(&caller);
                if try_start {
                    let mut event = crate::plugin::api::events::entity::entity_toggle_glide::EntityToggleGlideEvent::new(
                        living.entity.entity_id,
                        true,
                    );
                    server.plugin_manager.fire_blocking(server, &mut event);
                    if event.cancelled || !event.is_gliding {
                        living.entity.stop_fall_flying();
                    } else {
                        player.start_fall_flying();
                    }
                } else {
                    living.entity.stop_fall_flying();
                }
            }
            // <= 1.21.5
            Action::StartSneaking | Action::StopSneaking => {
                self.handle_player_input(
                    player,
                    &SPlayerInput {
                        input: SPlayerInput::SNEAK,
                    },
                    server,
                );
            }
        }
    }
}

/// `Player.getControlledVehicle`: only the vehicle's first passenger controls it.
fn controls_vehicle(player: &Arc<Player>, vehicle: Option<&Arc<dyn EntityBase>>) -> bool {
    let Some(vehicle) = vehicle else {
        return false;
    };
    vehicle
        .get_entity()
        .passengers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .first()
        .is_some_and(|passenger| passenger.get_entity().entity_id == player.entity_id())
}

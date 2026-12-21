#[allow(clippy::wildcard_imports)]
use super::*;

impl BedrockClient {
    #[expect(clippy::match_same_arms)]
    #[expect(clippy::too_many_lines)]
    pub fn handle_player_action(
        &self,
        player: &Arc<Player>,
        server: &Server,
        packet: SPlayerAction,
    ) {
        if !player.has_client_loaded()
            || ((player.living_entity.dead.load(Ordering::Relaxed)
                || player.living_entity.health.load() <= 0.0)
                && !matches!(packet.action, PlayerAction::Respawn))
        {
            return;
        }
        player.update_last_action_time();

        match packet.action {
            PlayerAction::StartDestroyBlock
            | PlayerAction::CreativeDestroyBlock
            | PlayerAction::ContinueDestroyBlock => {
                // The player tick advances the delayed destroy state under the same
                // lock, so a break action must not interleave with it.
                let _mining_action = player
                    .mining_action_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let location = packet.block_position;
                if !player.can_interact_with_block_at(&location, 1.0) {
                    return;
                }

                let entity = &player.get_entity();
                let world = entity.world.load_full();
                let (block, state) = world.get_block_and_state(&location);

                // ServerPlayerGameMode rejects any block action above the level's
                // maximum build height, and checks isUnderSpawnProtection plus
                // ServerLevel.mayInteract when a destroy action starts.
                if location.0.y > world.get_top_y()
                    || (matches!(packet.action, PlayerAction::StartDestroyBlock)
                        && (player.is_under_spawn_protection(server, &world, &location)
                            || !world
                                .worldborder
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .contains_block(location.0.x, location.0.z)))
                {
                    let runtime_id = pumpkin_data::BlockState::to_be_network_id(state.id);
                    self.try_enqueue_client_packet(&CUpdateBlock::new(location, runtime_id as u32));
                    return;
                }

                // Vanilla checks Player.blockActionRestricted at the start of a destroy
                // action and defers the held item's destruction rules to
                // ServerPlayerGameMode.destroyBlock.
                if !player.can_start_block_break(block, state) {
                    let runtime_id = pumpkin_data::BlockState::to_be_network_id(state.id);
                    self.try_enqueue_client_packet(&CUpdateBlock::new(location, runtime_id as u32));
                    return;
                }

                if player.mining.load(Ordering::Relaxed)
                    && *player
                        .mining_pos
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        != location
                {
                    player.stop_mining();
                }

                if player.gamemode.load() == GameMode::Creative {
                    let finished = player.finish_block_break(server, &world, location);
                    if !finished {
                        let runtime_id = pumpkin_data::BlockState::to_be_network_id(state.id);
                        self.try_enqueue_client_packet(&CUpdateBlock::new(
                            location,
                            runtime_id as u32,
                        ));
                    }
                } else if !state.is_air() {
                    let speed = crate::block::calc_block_breaking(player, state, block);
                    if speed >= 1.0 {
                        player.stop_mining();
                        let broken_state = world.get_block_state(&location);
                        let finished = player.finish_block_break(server, &world, location);
                        if !finished {
                            let runtime_id =
                                pumpkin_data::BlockState::to_be_network_id(broken_state.id);
                            self.try_enqueue_client_packet(&CUpdateBlock::new(
                                location,
                                runtime_id as u32,
                            ));
                        }
                    } else {
                        let mut mining_pos = player
                            .mining_pos
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let starts_breaking =
                            !player.mining.load(Ordering::Relaxed) || *mining_pos != location;
                        let progress = if starts_breaking {
                            player.start_mining_time.store(
                                player.tick_counter.load(Ordering::Relaxed),
                                Ordering::Relaxed,
                            );
                            player.mining.store(true, Ordering::Relaxed);
                            *mining_pos = location;
                            (speed * 10.0) as i32
                        } else {
                            player.current_block_destroy_stage.load(Ordering::Relaxed)
                        };
                        drop(mining_pos);
                        let old_speed = player
                            .current_block_breaking_speed
                            .swap(speed.to_bits(), Ordering::Relaxed);
                        if starts_breaking {
                            if block == &pumpkin_data::Block::NOTE_BLOCK {
                                let props =
                                    pumpkin_data::block_properties::NoteBlockLikeProperties::from_state_id(
                                        state.id,
                                    );
                                crate::block::blocks::note::NoteBlock::play_note(
                                    &props,
                                    &world,
                                    &location,
                                    &crate::world::game_event::GameEventContext::of_entity(
                                        player.clone() as Arc<dyn crate::entity::EntityBase>,
                                    ),
                                );
                                player.increment_stat(
                                    pumpkin_data::statistic::StatisticCategory::Custom,
                                    pumpkin_data::statistic::CustomStatistic::PlayNoteblock as i32,
                                    1,
                                );
                            }
                            world.set_block_breaking(
                                entity,
                                location,
                                BlockBreakingProgress::Start {
                                    stage: progress,
                                    speed,
                                },
                            );
                            player
                                .current_block_destroy_stage
                                .store(progress, Ordering::Relaxed);
                        } else if old_speed != speed.to_bits() {
                            world.set_block_breaking(
                                entity,
                                location,
                                BlockBreakingProgress::Update {
                                    stage: progress,
                                    speed: Some(speed),
                                },
                            );
                        }
                    }
                }
            }
            action @ (PlayerAction::PredictDestroyBlock | PlayerAction::StopDestroyBlock) => {
                // The player tick advances the delayed destroy state under the same
                // lock, so a break action must not interleave with it.
                let _mining_action = player
                    .mining_action_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let location = packet.block_position;
                if !player.can_interact_with_block_at(&location, 1.0) {
                    return;
                }

                let entity = &player.get_entity();
                let world = entity.world.load_full();

                let (block, state) = world.get_block_and_state(&location);
                // ServerPlayerGameMode rejects any block action above the level's
                // maximum build height, including STOP_DESTROY_BLOCK.
                if location.0.y > world.get_top_y() {
                    let runtime_id = pumpkin_data::BlockState::to_be_network_id(state.id);
                    self.try_enqueue_client_packet(&CUpdateBlock::new(location, runtime_id as u32));
                    return;
                }
                if player.gamemode.load() != GameMode::Creative && !state.is_air() {
                    let speed = crate::block::calc_block_breaking(player, state, block);
                    let elapsed = player.tick_counter.load(Ordering::Relaxed)
                        - player.start_mining_time.load(Ordering::Relaxed)
                        + 1;
                    let same_block = *player
                        .mining_pos
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        == location;
                    if player.mining.load(Ordering::Relaxed)
                        && same_block
                        && speed * elapsed as f32 >= MIN_PREDICTED_BREAK_PROGRESS
                    {
                        player.stop_mining();

                        let finished = player.finish_block_break(server, &world, location);
                        if !finished {
                            let runtime_id = pumpkin_data::BlockState::to_be_network_id(state.id);
                            self.try_enqueue_client_packet(&CUpdateBlock::new(
                                location,
                                runtime_id as u32,
                            ));
                        }
                    } else {
                        // ServerPlayerGameMode records a delayed destroy when the stop
                        // arrives before the destroy threshold, so the block still
                        // finishes breaking from the player tick.
                        if player.mining.load(Ordering::Relaxed)
                            && same_block
                            && !player.delayed_mining.load(Ordering::Relaxed)
                        {
                            *player
                                .delayed_mining_pos
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = location;
                            player.delayed_mining_start_time.store(
                                player.start_mining_time.load(Ordering::Relaxed),
                                Ordering::Relaxed,
                            );
                            player.delayed_mining.store(true, Ordering::Relaxed);
                        }
                        let runtime_id = pumpkin_data::BlockState::to_be_network_id(state.id);
                        self.try_enqueue_client_packet(&CUpdateBlock::new(
                            location,
                            runtime_id as u32,
                        ));
                        if matches!(action, PlayerAction::StopDestroyBlock) {
                            player.stop_mining();
                        } else {
                            world.set_block_breaking(
                                entity,
                                location,
                                BlockBreakingProgress::Update {
                                    stage: player
                                        .current_block_destroy_stage
                                        .load(Ordering::Relaxed),
                                    speed: Some(speed),
                                },
                            );
                        }
                    }
                } else if matches!(action, PlayerAction::StopDestroyBlock) {
                    player.stop_mining();
                }
            }
            PlayerAction::CrackBlock => {
                // Don't do anything for this action. It is no longer used. Block
                // cracking is done fully server-side.
            }
            PlayerAction::AbortDestroyBlock => {
                // The player tick advances the delayed destroy state under the same
                // lock, so a break action must not interleave with it.
                let _mining_action = player
                    .mining_action_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let location = packet.block_position;
                let entity = &player.get_entity();
                let world = entity.world.load_full();

                // ABORT_DESTROY_BLOCK clears the crack animation for the tracked
                // target as well as for the position the client named.
                let active_position = *player
                    .mining_pos
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                player.delayed_mining.store(false, Ordering::Relaxed);
                player.stop_mining();
                if active_position != location {
                    world.set_block_breaking(entity, location, BlockBreakingProgress::Stop);
                }
            }
            PlayerAction::DropItem => {
                player.drop_held_item(false);
            }
            PlayerAction::Respawn
                if player.living_entity.dead.load(Ordering::Relaxed)
                    || player.living_entity.health.load() <= 0.0 =>
            {
                let player_c = player.clone();
                player.spawn_task(async move {
                    player_c.world().respawn_player(&player_c, false).await;
                });
            }
            // TODO
            _ => {}
        }
    }
}

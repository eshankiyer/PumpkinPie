use pumpkin_util::math::vector2::Vector2;
use std::{
    num::NonZero,
    sync::{Arc, MutexGuard},
};

use pumpkin_protocol::{
    bedrock::client::network_chunk_publisher_update::CNetworkChunkPublisherUpdate,
    java::client::play::CCenterChunk,
};
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;

use crate::{
    entity::{
        EntityBase,
        player::{ChunkViewState, Player},
    },
    net::{ChunkSender, ClientPlatform},
    world::World,
};

pub fn get_view_distance(player: &Player) -> NonZero<u8> {
    let fallback = NonZero::new(2).unwrap_or(NonZero::<u8>::MIN);
    let Some(server) = player.world().server.upgrade() else {
        return fallback;
    };
    let max_view_distance = match player.client.as_ref() {
        ClientPlatform::Java(_) => server.advanced_config.networking.java.view_distance,
        ClientPlatform::Bedrock(_) => server.advanced_config.networking.bedrock.view_distance,
    };
    player
        .config
        .load()
        .view_distance
        .clamp(fallback, max_view_distance)
}

// Checks if the target chunk is within Chebyshev distance (L_infinity) of the center chunk.
#[must_use]
#[inline]
pub fn is_within_chebyshev_distance(
    center: Vector2<i32>,
    target: Vector2<i32>,
    distance: i32,
) -> bool {
    (target.x - center.x).abs().max((target.y - center.y).abs()) <= distance
}

/// The negation of `ChunkMap.skipPlayer`, which drops both the player ticket and the simulation
/// ticket.
fn generates_chunks(player: &Player, world: &World) -> bool {
    !player.is_spectator()
        || world
            .level_info
            .load()
            .game_rules
            .spectators_generate_chunks
}

/// `ChunkMap.move` compares `ignored(player)` with `skipPlayer(player)`: a changed game mode or
/// `spectatorsGenerateChunks` rule adds or removes the tickets without the player leaving its
/// chunk. A player that holds no entry was cleaned up and must not get tickets again.
fn chunk_tickets_outdated(player: &Player, world: &World) -> bool {
    let held_tickets = *player
        .held_chunk_tickets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    held_tickets
        .is_some_and(|(_, view_level, _)| view_level.is_some() != generates_chunks(player, world))
}

/// Replaces the player's chunk tickets with the ones it needs at `center`.
fn update_chunk_tickets(
    player: &Player,
    world: &World,
    center: Vector2<i32>,
    view_distance: NonZero<u8>,
) {
    let mut held_tickets = player
        .held_chunk_tickets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let generates_chunks = generates_chunks(player, world);
    let view_level = generates_chunks.then(|| {
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_view_distance(
            u8::from(view_distance) + 1,
        )
    });
    let sim_level = generates_chunks.then(|| {
        let sim_dist = world.server.upgrade().map_or(10, |s| {
            s.advanced_config.networking.java.simulation_distance.get()
        });
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_simulation_distance(sim_dist)
    });

    let mut lock = world
        .level
        .chunk_loading
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(view) = view_level {
        lock.add_ticket(center, view);
    }
    if let Some(sim) = sim_level {
        lock.add_ticket(center, sim);
    }

    // The held tickets remember the centre they were added at, so they come off exactly
    // there even if the watched section was reset or moved in between.
    if let Some((held_center, held_view, held_sim)) =
        held_tickets.replace((center, view_level, sim_level))
    {
        if let Some(view) = held_view {
            lock.remove_ticket(held_center, view);
        }
        if let Some(sim) = held_sim {
            lock.remove_ticket(held_center, sim);
        }
    }
    lock.send_change();
}

/// Whether the chunks a player watches no longer match its position or view distance
/// (`ChunkMap.updateChunkTracking`).
fn is_view_outdated(
    watched: Cylindrical,
    center: Vector2<i32>,
    view_distance: NonZero<u8>,
) -> bool {
    watched != Cylindrical::new(center, view_distance)
}

/// `ChunkMap.tick` starts with `updateChunkTracking` for every player.
///
/// Position packets keep the view of a walking player current, but a passenger's client sends
/// none that move it, and entity tracking and chunk broadcasts follow the watched section.
pub fn refresh_outdated_view(player: &Arc<Player>, world: &World) {
    if !is_view_outdated(
        player.watched_section.load(),
        player.get_entity().chunk_pos.load(),
        get_view_distance(player),
    ) {
        return;
    }
    let sender = player
        .chunk_sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A joining player holds no tickets yet. Its view is set up by the join, not here.
    let is_watching = player
        .held_chunk_tickets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some();
    if is_watching && std::ptr::eq(Arc::as_ptr(&player.world()), world) {
        update_position_with_sender(player, sender);
    }
}

/// Moves the player's chunk view to its position.
///
/// Does nothing while the player is between two worlds: its connection keeps handling packets
/// there, and a view of the world it is leaving would hide the same chunks of the next one from
/// [`start_watching`].
pub fn update_position(player: &Arc<Player>) {
    let sender = player
        .chunk_sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    update_position_with_sender(player, sender);
}

/// Starts the view of a player that entered a world.
///
/// `Player::unload_watched_chunks` emptied it on the way out. The player's world and position must be the new ones, and its client must know
/// about the change, or it drops the chunks with its old world.
pub fn start_watching(player: &Arc<Player>) {
    let sender = player
        .chunk_sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if player.chunk_view_state.load() == ChunkViewState::Suspended {
        player.chunk_view_state.store(ChunkViewState::Open);
    }
    update_position_with_sender(player, sender);
}

/// The sender lock is held until the watched section is stored: the world tick and the player's
/// connection both get here, and two updates that start from the same old section would count
/// its chunks twice.
#[allow(clippy::too_many_lines)]
fn update_position_with_sender(player: &Arc<Player>, mut sender: MutexGuard<'_, ChunkSender>) {
    if player.chunk_view_state.load() != ChunkViewState::Open {
        return;
    }
    let entity = &player.get_entity();
    let new_chunk_center = entity.chunk_pos.load();
    let old_cylindrical = player.watched_section.load();

    // This does break when a new player spawns
    // if old_cylindrical.center == new_chunk_center {
    //     return;
    // }

    let view_distance = get_view_distance(player);
    let new_cylindrical = Cylindrical::new(new_chunk_center, view_distance);

    if old_cylindrical == new_cylindrical {
        drop(sender);
        // The watched chunks stay the same, but the entities in range may not.
        let world = player.world();
        if chunk_tickets_outdated(player, &world) {
            update_chunk_tickets(player, &world, new_chunk_center, view_distance);
        }
        world.entity_tracker.update_player_position(player, &world);
        return;
    }

    match player.client.as_ref() {
        ClientPlatform::Java(java_client) => {
            java_client.try_send_packet(&CCenterChunk {
                chunk_x: new_chunk_center.x.into(),
                chunk_z: new_chunk_center.y.into(),
            });
        }
        ClientPlatform::Bedrock(bedrock_client) => {
            if let Ok(data) = bedrock_client.serialize_packet(&CNetworkChunkPublisherUpdate::new(
                player.get_entity().block_pos.load(),
                u32::from(view_distance.get()) * 16,
            )) {
                bedrock_client.try_enqueue_packet(data);
            }
        }
    }
    let (loading_iter, unloading_iter) =
        Cylindrical::changed_chunks(old_cylindrical, new_cylindrical);
    let loading_chunks: Vec<_> = loading_iter.collect();
    let unloading_chunks: Vec<_> = unloading_iter.collect();

    let world = player.world();
    update_chunk_tickets(player, &world, new_chunk_center, view_distance);

    for pos in &unloading_chunks {
        sender.unload_chunk(&player.client, *pos);
    }
    for pos in &loading_chunks {
        sender.enqueue_chunk(*pos);
    }
    player.watched_section.store(new_cylindrical);
    drop(sender);

    // Make sure the watched section and the chunk watcher updates are async atomic. We want to
    // ensure what we unload when the player disconnects is correct.
    if !loading_chunks.is_empty() || !unloading_chunks.is_empty() {
        let level = world.level.clone();
        let world_clone = world.clone();
        let loading_chunks_clone = loading_chunks.clone();
        let unloading_chunks_clone = unloading_chunks;

        if let Some(server) = world.server.upgrade() {
            server.spawn_task(async move {
                level
                    .mark_chunks_as_newly_watched(&loading_chunks_clone)
                    .await;
                let chunks_to_clean = level
                    .mark_chunks_as_not_watched(&unloading_chunks_clone)
                    .await;

                if !chunks_to_clean.is_empty() {
                    world_clone
                        .remove_entities_in_chunks(&chunks_to_clean)
                        .await;
                    world_clone.level.clean_entity_chunks(&chunks_to_clean);
                }
            });
        }
    }

    if !loading_chunks.is_empty() {
        world.spawn_world_entity_chunks(player.clone(), loading_chunks);
    }
    world.entity_tracker.update_player_position(player, &world);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_is_outdated_after_a_chunk_or_view_distance_change() {
        let distance = NonZero::new(8).unwrap();
        let center = Vector2::new(3, -4);
        let watched = Cylindrical::new(center, distance);
        assert!(!is_view_outdated(watched, center, distance));
        assert!(is_view_outdated(watched, Vector2::new(4, -4), distance));
        assert!(is_view_outdated(watched, center, NonZero::new(9).unwrap()));
    }

    use pumpkin_config::world::LevelConfig;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::{GameMode, math::vector3::Vector3};
    use pumpkin_world::dimension::into_level;

    use crate::world::test_support::{test_player, test_server};

    const ORIGIN: Vector2<i32> = Vector2::new(0, 0);

    /// A second world of the same server.
    fn nether_beside(world: &World, directory: &std::path::Path) -> Arc<World> {
        let level = into_level(
            Dimension::THE_NETHER,
            &LevelConfig::default(),
            directory.to_path_buf(),
            0,
        );
        Arc::new(World::load(
            level,
            world.level_info.clone(),
            world.scoreboard.clone(),
            Dimension::THE_NETHER,
            crate::block::registry::default_registry(),
            world.server.clone(),
        ))
    }

    /// A player whose view is the smallest one around the origin. It is a spectator that
    /// generates no chunks, so its tickets are held but start no world generation.
    async fn watching_player(world: &Arc<World>) -> Arc<Player> {
        world.level_info.rcu(|info| {
            let mut info = (**info).clone();
            info.game_rules.spectators_generate_chunks = false;
            info
        });
        let player = test_player(world, "traveller").await;
        player.gamemode.store(GameMode::Spectator);
        let mut config = (**player.config.load()).clone();
        config.view_distance = NonZero::new(2).unwrap();
        player.config.store(Arc::new(config));
        player.get_entity().set_pos(Vector3::new(8.0, 64.0, 8.0));
        update_position(&player);
        wait_until_watched(world).await;
        player
    }

    async fn wait_until_watched(world: &World) {
        for _ in 0..500 {
            if world.level.is_chunk_watched(&ORIGIN) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the origin chunk is not watched");
    }

    fn assert_no_view(player: &Player) {
        assert_eq!(
            player.watched_section.load().all_chunks_within().len(),
            0,
            "the view is not empty"
        );
        assert!(player.held_chunk_tickets.lock().unwrap().is_none());
    }

    /// The connection handles movement while `teleport_world` and `respawn_player` wait. The
    /// view must not come back before the next world, or its chunks at the same coordinates
    /// count as watched already.
    #[tokio::test(flavor = "multi_thread")]
    async fn movement_during_a_world_change_does_not_hide_the_next_world() {
        let (directory, _server, old_world) = test_server().await;
        let new_world = nether_beside(&old_world, &directory.path().join("next"));
        let player = watching_player(&old_world).await;

        player.unload_watched_chunks(&old_world).await;
        update_position(&player);
        refresh_outdated_view(&player, &old_world);
        assert_no_view(&player);

        player.change_world_chunks(&old_world.level, &new_world);
        update_position(&player);
        assert_no_view(&player);

        player.get_entity().set_world(new_world.clone());
        // The client has not been told about the new world yet.
        update_position(&player);
        assert_no_view(&player);

        new_world.send_world_info(&player, player.position(), 0.0, 0.0);
        let view = Cylindrical::new(ORIGIN, NonZero::new(2).unwrap());
        assert!(player.watched_section.load() == view);
        {
            let sender = player.chunk_sender.lock().unwrap();
            for chunk in view.all_chunks_within() {
                assert!(sender.pending_chunks.contains(&chunk), "{chunk:?} not sent");
            }
        }
        wait_until_watched(&new_world).await;
        assert!(!old_world.level.is_chunk_watched(&ORIGIN));

        // The view follows the player again.
        player.get_entity().set_pos(Vector3::new(40.0, 64.0, 8.0));
        update_position(&player);
        assert_eq!(player.watched_section.load().center, Vector2::new(2, 0));
    }

    /// A world change that is still running when the player disconnects must not watch chunks
    /// for a player nobody will remove again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removed_player_watches_nothing_again() {
        let (_directory, _server, world) = test_server().await;
        let player = watching_player(&world).await;

        player.remove().await;
        update_position(&player);
        assert_no_view(&player);

        player.unload_watched_chunks(&world).await;
        start_watching(&player);
        assert_no_view(&player);
        assert!(!world.level.is_chunk_watched(&ORIGIN));
    }
}

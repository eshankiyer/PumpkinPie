use std::sync::Arc;
use std::sync::atomic::Ordering;

use pumpkin_data::Block;
use pumpkin_data::block_properties::HorizontalAxis;
use pumpkin_data::dimension::Dimension;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;

use super::World;

pub mod end;
pub mod nether;
pub mod poi;

pub use nether::{NetherPortal, PortalSearchResult};
pub use poi::PortalPoiStorage;

#[derive(Clone)]
pub struct SourcePortalInfo {
    pub lower_corner: BlockPos,
    pub axis: HorizontalAxis,
    pub width: u32,
    pub height: u32,
}

impl From<&PortalSearchResult> for SourcePortalInfo {
    fn from(result: &PortalSearchResult) -> Self {
        Self {
            lower_corner: result.lower_corner,
            axis: result.axis,
            width: result.width,
            height: result.height,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PortalType {
    Nether,
    End,
}

impl PortalType {
    pub fn get_portal_transition_time(
        &self,
        current_world: &World,
        entity: &dyn crate::entity::EntityBase,
    ) -> u32 {
        match self {
            Self::End => 0,
            Self::Nether => {
                let entity_type = entity.get_entity().entity_type;
                let level_info = current_world.level_info.load();
                match entity_type.id {
                    id if id == pumpkin_data::entity::EntityType::PLAYER.id => (current_world
                        .get_player_by_id(entity.get_entity().entity_id))
                    .map_or(80, |player| match player.gamemode.load() {
                        pumpkin_util::GameMode::Creative => {
                            level_info.game_rules.players_nether_portal_creative_delay as u32
                        }
                        _ => level_info.game_rules.players_nether_portal_default_delay as u32,
                    }),
                    _ => 0,
                }
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    pub fn get_portal_destination(
        &self,
        current_level: &World,
        dest_world: Arc<World>,
        caller: &dyn crate::entity::EntityBase,
        source_portal: Option<&SourcePortalInfo>,
    ) -> Option<TeleportTransition> {
        match self {
            Self::End => {
                let is_end_portal = dest_world.dimension == Dimension::THE_END
                    || current_level.dimension == Dimension::THE_END;

                if is_end_portal {
                    if dest_world.dimension == Dimension::THE_END {
                        // Entering the End: spawn on the obsidian platform at (100, 49, 0) for players, or (100, 50, 0) for other entities
                        let is_player = caller
                            .get_living_entity()
                            .is_some_and(crate::entity::living::LivingEntity::is_player);
                        let y = if is_player { 49.0 } else { 50.0 };

                        let platform_pos = BlockPos::new(100, 49, 0);

                        // Ensure every chunk covering the 5x5 platform is loaded/generated:
                        // vanilla `EndPlatformFeature.createEndPlatform` (EndPlatformFeature.java:21-37)
                        // sets all blocks via `ServerLevel.setBlock`, which loads chunks, while our
                        // sync `set_block_state` silently drops writes to unloaded chunks. The
                        // platform at z = -2..=2 spans chunks (6,-1) and (6,0).
                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                            tokio::task::block_in_place(|| {
                                handle.block_on(async {
                                    for chunk in end_platform_chunks(platform_pos) {
                                        dest_world.level.get_or_fetch_chunk(chunk, |_| ()).await;
                                    }
                                });
                            });
                        }

                        // Generate/regenerate the obsidian platform (5x5 obsidian at Y=48, and 5x5x3 air above it)
                        for dx in -2..=2 {
                            for dz in -2..=2 {
                                for dy in -1..3 {
                                    let block = if dy == -1 {
                                        Block::OBSIDIAN
                                    } else {
                                        Block::AIR
                                    };
                                    let target_pos = BlockPos::new(
                                        platform_pos.0.x + dx,
                                        platform_pos.0.y + dy,
                                        platform_pos.0.z + dz,
                                    );
                                    dest_world.set_block_state(
                                        &target_pos,
                                        block.default_state.id,
                                        BlockFlags::NOTIFY_ALL,
                                    );
                                }
                            }
                        }

                        Some(TeleportTransition {
                            new_world: dest_world,
                            position: Vector3::new(100.5f64, y, 0.5f64),
                            yaw: Some(90.0f32),
                            pitch: None,
                        })
                    } else {
                        // Leaving the End through the exit portal.
                        //
                        // EndPortalBlock.java:64-71: the FIRST crossing ever
                        // (!player.seenCredits) shows the end credits instead of teleporting --
                        // ServerPlayer.showEndCredits (ServerPlayer.java:1083-1090) sends
                        // WIN_GAME with param 0.0F (gated by the separate `wonGame` field, which
                        // this port collapses into `seen_credits` since both are set together
                        // in the same first-crossing branch) and does NOT call
                        // setAsInsidePortal, i.e. no teleport happens this crossing. Only once
                        // seenCredits is already true does the normal portal teleport run, and
                        // WIN_GAME is never sent again. What happens to the player during/after
                        // the client-side credits sequence on that first crossing is not
                        // modeled here (out of scope) -- we simply skip the teleport by
                        // returning None.
                        let player = current_level.get_player_by_id(caller.get_entity().entity_id);
                        let already_seen_credits = player
                            .as_ref()
                            .is_some_and(|player| player.seen_credits.load(Ordering::Relaxed));

                        if let Some(player) = &player
                            && !already_seen_credits
                        {
                            player.seen_credits.store(true, Ordering::Relaxed);
                            match player.client.as_ref() {
                                crate::net::ClientPlatform::Java(client) => {
                                    if let Ok(data) = client.serialize_packet(&pumpkin_protocol::java::client::play::CGameEvent::new(
                                        pumpkin_protocol::java::client::play::GameEvent::WinGame,
                                        0.0,
                                    )) {
                                        client.try_enqueue_packet(data);
                                    }
                                }
                                crate::net::ClientPlatform::Bedrock(client) => {
                                    // Vanilla's seenCredits mechanic is Java-only; there's no
                                    // decompiled Bedrock reference for this. Assumption: gate it
                                    // the same one-time way as Java rather than sending the
                                    // credits packet on every single exit-portal crossing, since
                                    // repeating it every time is clearly not the intended
                                    // behavior even without an exact source to confirm against.
                                    if let Ok(data) = client.serialize_packet(
                                        &pumpkin_protocol::bedrock::client::CShowCredits {
                                            player_runtime_id: (caller.get_entity().entity_id
                                                as u64)
                                                .into(),
                                            credits_state: 0.into(),
                                        },
                                    ) {
                                        client.try_enqueue_packet(data);
                                    }
                                }
                            }
                            return None;
                        }

                        let spawn_pos = {
                            let info = dest_world.level_info.load();
                            let suggestion =
                                BlockPos::new(info.spawn_x, info.spawn_y, info.spawn_z);
                            caller
                                .get_entity()
                                .adjust_spawn_location(&dest_world, suggestion)
                        };
                        Some(TeleportTransition {
                            new_world: dest_world,
                            // `TeleportTransition.findAdjustedSharedSpawnPos` uses the entity's
                            // adjusted bottom-center position (`TeleportTransition.java:93-95`).
                            position: Vector3::new(
                                f64::from(spawn_pos.0.x) + 0.5,
                                f64::from(spawn_pos.0.y),
                                f64::from(spawn_pos.0.z) + 0.5,
                            ),
                            yaw: None,
                            pitch: None,
                        })
                    }
                } else {
                    None
                }
            }
            Self::Nether => {
                let pos = caller.get_entity().pos.load();
                let current_yaw = caller.get_entity().yaw.load();
                let dimensions = caller.get_entity().entity_dimension.load();
                let scale_factor_new = dest_world.dimension.coordinate_scale;
                let scale_factor_current = current_level.dimension.coordinate_scale;

                let teleportation_scale = scale_factor_current / scale_factor_new;
                let worldborder = dest_world
                    .worldborder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (clamped_x, clamped_z) = worldborder.clamp_block(
                    (pos.x * teleportation_scale).floor() as i32,
                    (pos.z * teleportation_scale).floor() as i32,
                );
                drop(worldborder);

                let approximate_exit_pos =
                    BlockPos::new(clamped_x, pos.y.floor() as i32, clamped_z);
                let source_portal_axis = source_portal.map_or(HorizontalAxis::X, |p| p.axis);

                let exit_portal = NetherPortal::search_for_portal(
                    &dest_world,
                    approximate_exit_pos,
                )
                .or_else(|| {
                    // Ensure the chunks around approximate_exit_pos are generated/loaded in dest_world
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        tokio::task::block_in_place(|| {
                            handle.block_on(async {
                                let center_chunk = Vector2::new(
                                    approximate_exit_pos.0.x >> 4,
                                    approximate_exit_pos.0.z >> 4,
                                );
                                for dx in -1..=1 {
                                    for dz in -1..=1 {
                                        let chunk_pos =
                                            Vector2::new(center_chunk.x + dx, center_chunk.y + dz);
                                        dest_world
                                            .level
                                            .get_or_fetch_chunk(chunk_pos, |_| ())
                                            .await;
                                    }
                                }
                            });
                        });
                    }

                    if let Some((build_pos, axis, is_fallback)) = NetherPortal::find_safe_location(
                        &dest_world,
                        approximate_exit_pos,
                        source_portal_axis,
                    ) {
                        NetherPortal::build_portal_frame(&dest_world, build_pos, axis, is_fallback);
                        Some(PortalSearchResult {
                            lower_corner: build_pos,
                            axis,
                            width: 2,
                            height: 3,
                        })
                    } else {
                        None
                    }
                });

                let (final_pos, yaw) = exit_portal.map_or_else(
                    || (approximate_exit_pos.0.to_f64(), None),
                    |exit_portal| {
                        let relative_offset = source_portal.map_or_else(
                            || Vector3::new(0.5, 0.0, 0.0),
                            |source| {
                                let source_result = PortalSearchResult {
                                    lower_corner: source.lower_corner,
                                    axis: source.axis,
                                    width: source.width,
                                    height: source.height,
                                };
                                let relative_pos =
                                    source_result.entity_pos_in_portal(pos, &dimensions);
                                // Vanilla living entities clear the portal-forward offset before
                                // calculating the exit (`LivingEntity.java:3385-3387`).
                                caller.get_living_entity().map_or(relative_pos, |_| {
                                    crate::entity::living::LivingEntity::reset_forward_direction_of_relative_portal_position(
                                        relative_pos,
                                    )
                                })
                            },
                        );
                        let target_pos =
                            exit_portal.calculate_exit_position(relative_offset, &dimensions);
                        let collision_free_pos =
                            exit_portal.find_open_position(&dest_world, target_pos, &dimensions);
                        let yaw = exit_portal
                            .calculate_teleport_yaw(current_yaw, source_portal.map(|p| p.axis));
                        (collision_free_pos, Some(yaw))
                    },
                );

                Some(TeleportTransition {
                    new_world: dest_world,
                    position: final_pos,
                    yaw,
                    pitch: None,
                })
            }
        }
    }
}

pub struct TeleportTransition {
    pub new_world: Arc<World>,
    pub position: Vector3<f64>,
    pub yaw: Option<f32>,
    pub pitch: Option<f32>,
}

pub struct PortalProcessor {
    pub portal_type: PortalType,
    pub entry_position: BlockPos,
    pub portal_time: u32,
    pub inside_portal_this_tick: bool,
    pub destination_world: Arc<World>,
    pub source_portal: Option<SourcePortalInfo>,
}

impl PortalProcessor {
    pub const fn new(
        portal_type: PortalType,
        entry_position: BlockPos,
        destination_world: Arc<World>,
    ) -> Self {
        Self {
            portal_type,
            entry_position,
            portal_time: 0,
            inside_portal_this_tick: true,
            destination_world,
            source_portal: None,
        }
    }

    pub const fn set_source_portal(&mut self, info: SourcePortalInfo) {
        self.source_portal = Some(info);
    }

    /// `PortalProcessor.isSamePortal` (`PortalProcessor.java:67-69`). Pumpkin represents the
    /// vanilla portal instance with its supported portal kind, so a change between Nether and End
    /// portals must replace the processor rather than reusing its old destination.
    #[must_use]
    pub fn is_same_portal(&self, portal_type: PortalType) -> bool {
        self.portal_type == portal_type
    }

    pub fn process_portal_teleportation(
        &mut self,
        current_world: &World,
        entity: &dyn crate::entity::EntityBase,
        allowed_to_teleport: bool,
    ) -> bool {
        if self.inside_portal_this_tick {
            self.inside_portal_this_tick = false;
            if allowed_to_teleport {
                let transition_time = self
                    .portal_type
                    .get_portal_transition_time(current_world, entity);
                let (ready, new_portal_time) = portal_tick_step(self.portal_time, transition_time);
                self.portal_time = new_portal_time;
                ready
            } else {
                false
            }
        } else {
            self.decay_tick();
            false
        }
    }

    pub const fn decay_tick(&mut self) {
        self.portal_time = self.portal_time.saturating_sub(4);
    }

    #[must_use]
    pub const fn has_expired(&self) -> bool {
        self.portal_time == 0
    }
}

/// Chunk coordinates covered by the 5x5 End platform centred on `center`
/// (EndPlatformFeature.java:24-25, dx/dz in -2..=2).
fn end_platform_chunks(center: BlockPos) -> Vec<Vector2<i32>> {
    let mut chunks = Vec::new();
    for cx in (center.0.x - 2) >> 4..=(center.0.x + 2) >> 4 {
        for cz in (center.0.z - 2) >> 4..=(center.0.z + 2) >> 4 {
            chunks.push(Vector2::new(cx, cz));
        }
    }
    chunks
}

const fn portal_tick_step(portal_time: u32, transition_time: u32) -> (bool, u32) {
    (portal_time >= transition_time, portal_time + 1)
}

#[cfg(test)]
mod tests {
    use super::{end_platform_chunks, portal_tick_step};
    use pumpkin_util::math::{position::BlockPos, vector2::Vector2};

    // EndPlatformFeature.java:24-25: the platform at (100,49,0) spans z = -2..=2, i.e. both
    // chunk (6,-1) and chunk (6,0).
    #[test]
    fn end_platform_covers_both_chunks() {
        let chunks = end_platform_chunks(BlockPos::new(100, 49, 0));
        assert_eq!(chunks, vec![Vector2::new(6, -1), Vector2::new(6, 0)]);
    }

    #[test]
    fn not_ready_before_transition_time_elapsed() {
        let transition_time = 4;
        let mut portal_time = 0;
        for _ in 0..transition_time {
            let (ready, new_portal_time) = portal_tick_step(portal_time, transition_time);
            assert!(!ready);
            portal_time = new_portal_time;
        }
        assert_eq!(portal_time, transition_time);
    }

    #[test]
    fn ready_exactly_at_transition_time() {
        let transition_time = 4;
        let (ready, _) = portal_tick_step(transition_time, transition_time);
        assert!(ready);
    }

    #[test]
    fn zero_transition_time_is_ready_immediately() {
        let (ready, _) = portal_tick_step(0, 0);
        assert!(ready);
    }
}

use std::num::NonZeroI32;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU32,
    Ordering::{self, Relaxed},
};
use std::sync::{Arc, Mutex};

use bytes::BufMut;
use crossbeam::atomic::AtomicCell;
use dashmap::DashMap;
use dashmap::DashSet;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::entity::EntityType;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::bedrock::client::CSetActorMotion;
use pumpkin_protocol::bedrock::client::mob_equipment::CMobEquipment;
use pumpkin_protocol::bedrock::client::move_actor_delta::{
    CMoveActorDelta, MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW, MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
    MOVE_ACTOR_DELTA_FLAG_HAS_X, MOVE_ACTOR_DELTA_FLAG_HAS_Y, MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
    MOVE_ACTOR_DELTA_FLAG_HAS_Z, MOVE_ACTOR_DELTA_FLAG_ON_GROUND,
};
use pumpkin_protocol::bedrock::client::remove_actor::CRemoveActor;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::codec::var_long::VarLong;
use pumpkin_protocol::codec::var_ulong::VarULong;
use pumpkin_protocol::java::client::play::{
    CEntityPositionSync, CEntityVelocity, CHeadRot, CRemoveEntities, CSetEntityMetadata,
    CSetEquipment, CUpdateEntityPos, CUpdateEntityPosRot, CUpdateEntityRot, Metadata,
};
use pumpkin_protocol::{BClientPacket, ClientPacket};
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::{get_section_cord, pack_degrees};
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;
use rustc_hash::FxHashSet;
use uuid::Uuid;

use crate::entity::boss::ender_dragon::EnderDragonPart;
use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase, should_send_position_sync};
use crate::net::ClientPlatform;
use crate::net::java::JavaClient;
use crate::world::World;
use crate::world::chunker::get_view_distance;

/// A player that may see tracked entities, with what [`TrackedEntity::update_viewer`] needs of it
/// read once instead of once per entity.
struct Viewer<'a> {
    player: &'a Arc<Player>,
    view_distance: i32,
    /// The chunks the client was told to load (`ServerPlayer.getChunkTrackingView`).
    watched: Cylindrical,
}

impl<'a> Viewer<'a> {
    /// `None` for a joining player: it is in `World::players` before its client has a level and
    /// the player-info entries; pairing then would send spawns the client drops, and `seen_by`
    /// would stop them from ever being resent (`World::track_joined_player`).
    fn new(player: &'a Arc<Player>) -> Option<Self> {
        player
            .entity_tracking_ready
            .load(std::sync::atomic::Ordering::Acquire)
            .then(|| Self {
                player,
                view_distance: NonZeroI32::from(get_view_distance(player)).get(),
                watched: player.watched_section.load(),
            })
    }
}

/// Vanilla `VecDeltaCodec.encode`: Java `Math.round` on the 1/4096
fn encode_pos(value: f64) -> i64 {
    (value * 4096.0 + 0.5).floor() as i64
}

/// Vanilla `ServerEntity.sendChanges` packet choice.
#[derive(Clone, Copy)]
enum MoveSync {
    Pos(Vector3<i16>),
    Rot,
    PosRot(Vector3<i16>),
    Absolute,
}

impl MoveSync {
    const fn sends_position(self) -> bool {
        !matches!(self, Self::Rot)
    }

    const fn sends_rotation(self) -> bool {
        !matches!(self, Self::Pos(_))
    }
}

pub struct TrackedEntity {
    pub entity: Arc<dyn EntityBase>,
    pub entity_id: i32,
    pub tracking_range: u32,
    pub update_interval: u32,
    pub track_deltas: bool,
    pub seen_by: DashSet<Uuid>,
    /// Bedrock players in `seen_by`.
    bedrock_watchers: AtomicU32,
    pub last_section_pos: AtomicCell<Vector3<i32>>,
    tick_count: AtomicU32,
    teleport_delay: AtomicI32,
    was_on_ground: AtomicBool,
    was_riding: AtomicBool,
    bedrock_pos: AtomicCell<Vector3<f64>>,
    /// Packed pitch, yaw, head yaw.
    bedrock_rot: AtomicCell<[u8; 3]>,
    /// The [`viewer_state`] seen by the last [`EntityTracker::update_all`]; `None` for
    /// anything but a player.
    last_viewer_state: AtomicCell<Option<(bool, i32)>>,
    /// Whether the entity left the tracker. Held while a viewer is added or removed together
    /// with the packet that tells it, because players are updated from several threads:
    /// otherwise a spawn could overtake a removal and leave a ghost on the client.
    removed: Mutex<bool>,
}

/// What `ServerPlayer.broadcastToPlayer` (`ServerPlayer.java:1171-1177`) reads from a player:
/// whether it is a spectator and which entity its camera follows. A change shows or hides
/// players without anybody moving.
fn viewer_state(entity: &dyn EntityBase) -> Option<(bool, i32)> {
    entity.get_player().map(|player| {
        (
            player.is_spectator(),
            player
                .camera_target_id
                .load()
                .unwrap_or_else(|| player.entity_id()),
        )
    })
}

impl TrackedEntity {
    #[must_use]
    pub fn new(
        entity: Arc<dyn EntityBase>,
        range: u32,
        update_interval: u32,
        track_deltas: bool,
    ) -> Self {
        let base = entity.get_entity();
        let entity_id = base.entity_id;
        let pos = base.pos.load();
        let on_ground = base.on_ground.load(Relaxed);
        let bedrock_pos = entity.bedrock_pos();
        let rot = [
            pack_degrees(base.pitch.load()),
            pack_degrees(base.yaw.load()),
            pack_degrees(base.head_yaw.load()),
        ];
        // Vanilla `ServerEntity` ctor: sync state starts at the current values.
        base.last_sent_pos.store(pos);
        base.last_sent_velocity.store(base.velocity.load());
        base.last_sent_pitch.store(rot[0], Relaxed);
        base.last_sent_yaw.store(rot[1], Relaxed);
        base.last_sent_head_yaw.store(rot[2], Relaxed);
        let last_section_pos = Vector3::new(
            get_section_cord(pos.x.floor() as i32),
            get_section_cord(pos.y.floor() as i32),
            get_section_cord(pos.z.floor() as i32),
        );
        let last_viewer_state = AtomicCell::new(viewer_state(entity.as_ref()));
        Self {
            entity,
            entity_id,
            tracking_range: range,
            update_interval,
            track_deltas,
            seen_by: DashSet::new(),
            bedrock_watchers: AtomicU32::new(0),
            last_section_pos: AtomicCell::new(last_section_pos),
            tick_count: AtomicU32::new(0),
            teleport_delay: AtomicI32::new(0),
            was_on_ground: AtomicBool::new(on_ground),
            was_riding: AtomicBool::new(false),
            bedrock_pos: AtomicCell::new(bedrock_pos),
            bedrock_rot: AtomicCell::new(rot),
            last_viewer_state,
            removed: Mutex::new(false),
        }
    }

    #[must_use]
    pub fn has_bedrock_watchers(&self) -> bool {
        self.bedrock_watchers.load(Relaxed) > 0
    }

    /// Vanilla `ServerEntity.sendChanges`. Non-player entities only.
    pub fn send_changes(&self, world: &World) {
        let entity = self.entity.get_entity();
        self.send_bedrock_move(entity, world);
        let tick = self.tick_count.fetch_add(1, Relaxed);
        let needs_sync = entity.velocity_dirty.swap(false, Ordering::SeqCst);
        // Head yaw stays live every tick, only position/rotation sync is throttled.
        if tick.is_multiple_of(self.update_interval.max(1))
            || needs_sync
            || entity.synched_data.is_dirty()
        {
            let yaw = pack_degrees(entity.yaw.load());
            let pitch = pack_degrees(entity.pitch.load());
            let rot_changed = yaw != entity.last_sent_yaw.load(Relaxed)
                || pitch != entity.last_sent_pitch.load(Relaxed);

            if self.entity.is_passenger() {
                if rot_changed {
                    self.send_move(entity, MoveSync::Rot, yaw, pitch, world);
                    entity.last_sent_yaw.store(yaw, Relaxed);
                    entity.last_sent_pitch.store(pitch, Relaxed);
                }
                entity.last_sent_pos.store(entity.pos.load());
                entity.send_dirty_entity_data();
                self.was_riding.store(true, Relaxed);
            } else {
                let pos = entity.pos.load();
                let sync = self.pick_move(entity, pos, tick, rot_changed);
                if needs_sync || self.track_deltas || entity.is_fall_flying() {
                    self.send_motion(entity, world);
                }
                if let Some(sync) = sync {
                    self.send_move(entity, sync, yaw, pitch, world);
                }
                entity.send_dirty_entity_data();
                if let Some(sync) = sync {
                    if sync.sends_position() {
                        entity.last_sent_pos.store(pos);
                    }
                    if sync.sends_rotation() {
                        entity.last_sent_yaw.store(yaw, Relaxed);
                        entity.last_sent_pitch.store(pitch, Relaxed);
                    }
                }
                self.was_riding.store(false, Relaxed);
            }
        }

        // Java `CHeadRot` is per-tick. Bedrock watchers of this entity get head yaw from
        // `send_bedrock_move` (`MoveActorDelta` HAS_HEAD_YAW), not from this packet.
        let head_yaw = pack_degrees(entity.head_yaw.load());
        if head_yaw != entity.last_sent_head_yaw.load(Relaxed) {
            self.send_to_tracking_players(&CHeadRot::new(VarInt(self.entity_id), head_yaw), world);
            entity.last_sent_head_yaw.store(head_yaw, Relaxed);
        }
    }

    fn pick_move(
        &self,
        entity: &Entity,
        pos: Vector3<f64>,
        tick: u32,
        rot_changed: bool,
    ) -> Option<MoveSync> {
        let teleport_delay = self.teleport_delay.fetch_add(1, Relaxed) + 1;
        let base = entity.last_sent_pos.load();
        let send_pos = (pos - base).length_squared() >= f64::from(7.629_394_5e-6f32)
            || tick.is_multiple_of(60);
        let encoded = Vector3::new(
            encode_pos(pos.x) - encode_pos(base.x),
            encode_pos(pos.y) - encode_pos(base.y),
            encode_pos(pos.z) - encode_pos(base.z),
        );
        let on_ground = entity.on_ground.load(Relaxed);
        let is_arrow = [
            &EntityType::ARROW,
            &EntityType::SPECTRAL_ARROW,
            &EntityType::TRIDENT,
        ]
        .contains(&entity.entity_type);

        if self.was_riding.load(Relaxed)
            || should_send_position_sync(
                entity.get_requires_precise_position(),
                encoded,
                teleport_delay,
                on_ground,
                self.was_on_ground.load(Relaxed),
            )
        {
            self.was_on_ground.store(on_ground, Relaxed);
            self.teleport_delay.store(0, Relaxed);
            return Some(MoveSync::Absolute);
        }

        // The sync above caught every delta that does not fit.
        let delta = Vector3::new(encoded.x as i16, encoded.y as i16, encoded.z as i16);
        if (send_pos && rot_changed) || is_arrow {
            Some(MoveSync::PosRot(delta))
        } else if send_pos {
            Some(MoveSync::Pos(delta))
        } else if rot_changed {
            Some(MoveSync::Rot)
        } else {
            None
        }
    }

    fn send_motion(&self, entity: &Entity, world: &World) {
        let velocity = entity.velocity.load();
        let diff = (velocity - entity.last_sent_velocity.load()).length_squared();
        if diff > 1.0e-7 || (diff > 0.0 && velocity.length_squared() == 0.0) {
            entity.last_sent_velocity.store(velocity);
            self.send_to_tracking_players_editioned(
                &CEntityVelocity::new(VarInt(self.entity_id), velocity),
                &CSetActorMotion {
                    target_runtime_id: VarULong(self.entity_id as u64),
                    motion: Vector3::new(velocity.x as f32, velocity.y as f32, velocity.z as f32),
                    tick: VarULong(0),
                },
                world,
            );
        }
    }

    /// Java only -> Bedrock uses [`Self::send_bedrock_move`].
    fn send_move(&self, entity: &Entity, sync: MoveSync, yaw: u8, pitch: u8, world: &World) {
        let on_ground = entity.on_ground.load(Relaxed);
        let id = VarInt(self.entity_id);
        match sync {
            MoveSync::Pos(delta) => {
                self.send_to_tracking_players(&CUpdateEntityPos::new(id, delta, on_ground), world);
            }
            MoveSync::Rot => {
                self.send_to_tracking_players(
                    &CUpdateEntityRot::new(id, yaw, pitch, on_ground),
                    world,
                );
            }
            MoveSync::PosRot(delta) => self.send_to_tracking_players(
                &CUpdateEntityPosRot::new(id, delta, yaw, pitch, on_ground),
                world,
            ),
            MoveSync::Absolute => self.send_to_tracking_players(
                &CEntityPositionSync::new(
                    id,
                    entity.pos.load(),
                    entity.velocity.load(),
                    entity.yaw.load(),
                    entity.pitch.load(),
                    on_ground,
                ),
                world,
            ),
        }
    }

    /// Bedrock -> every tick, only changed fields.
    fn send_bedrock_move(&self, entity: &Entity, world: &World) {
        let pos = self.entity.bedrock_pos();
        let rot = [
            pack_degrees(entity.pitch.load()),
            pack_degrees(entity.yaw.load()),
            pack_degrees(entity.head_yaw.load()),
        ];
        let last_pos = self.bedrock_pos.load();
        let last_rot = self.bedrock_rot.load();

        let mut flags = 0;
        if !self.entity.is_passenger() {
            for (now, last, flag) in [
                (pos.x, last_pos.x, MOVE_ACTOR_DELTA_FLAG_HAS_X),
                (pos.y, last_pos.y, MOVE_ACTOR_DELTA_FLAG_HAS_Y),
                (pos.z, last_pos.z, MOVE_ACTOR_DELTA_FLAG_HAS_Z),
            ] {
                if (now as f32).to_bits() != (last as f32).to_bits() {
                    flags |= flag;
                }
            }
        }
        for (i, flag) in [
            MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
            MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
            MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW,
        ]
        .into_iter()
        .enumerate()
        {
            if rot[i] != last_rot[i] {
                flags |= flag;
            }
        }
        if flags == 0 {
            return;
        }

        if flags
            & (MOVE_ACTOR_DELTA_FLAG_HAS_X
                | MOVE_ACTOR_DELTA_FLAG_HAS_Y
                | MOVE_ACTOR_DELTA_FLAG_HAS_Z)
            != 0
        {
            self.bedrock_pos.store(pos);
        }
        self.bedrock_rot.store(rot);
        if !self.has_bedrock_watchers() {
            return;
        }
        if entity.on_ground.load(Relaxed) {
            flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
        }
        self.send_to_tracking_players_bedrock(
            &CMoveActorDelta::new(
                VarULong(self.entity_id as u64),
                flags,
                pos.x as f32,
                pos.y as f32,
                pos.z as f32,
                rot[0],
                rot[1],
                rot[2],
            ),
            world,
        );
    }

    fn collect_indirect_passengers(
        entity: &Arc<dyn EntityBase>,
        result: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        let passengers = entity
            .get_entity()
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            Self::collect_indirect_passengers(&passenger, result);
            result.push(passenger);
        }
    }

    #[must_use]
    pub fn get_effective_range(&self) -> u32 {
        let mut effective_range = self.tracking_range;
        let mut passengers = Vec::new();
        Self::collect_indirect_passengers(&self.entity, &mut passengers);
        for passenger in passengers {
            let passenger_range = passenger.get_entity().entity_type.client_tracking_range;
            if passenger_range > effective_range {
                effective_range = passenger_range;
            }
        }
        effective_range
    }

    /// Vanilla `ChunkMap.TrackedEntity.updatePlayer` gates pairing on
    /// `Entity.broadcastToPlayer`, which `ServerPlayer` overrides for spectators and cameras.
    fn broadcast_to_player(&self, player: &Player) -> bool {
        self.entity.broadcast_to_player(player)
    }

    /// Vanilla `ChunkMap.TrackedEntity.updatePlayer`, followed by the return to a logout vehicle.
    fn update_viewer(&self, viewer: &Viewer<'_>) {
        // The client knows the entity now, so a passenger link to it is valid. Mounting sends
        // packets to the viewers and calls plugins, so it runs without the lock.
        if self.update_pairing(viewer) {
            viewer.player.try_restore_vehicle(&self.entity);
        }
    }

    /// Shows the entity to the viewer or hides it. Returns whether it was newly shown. Calls no
    /// plugins.
    fn update_pairing(&self, viewer: &Viewer<'_>) -> bool {
        let player = viewer.player;
        if player.get_entity().entity_id == self.entity_id {
            return false;
        }
        let player_id = &player.gameprofile.id;
        // Most pairs are far apart. They are settled without the lock or a look at passengers.
        if !self.is_in_view_distance(viewer) && !self.seen_by.contains(player_id) {
            return false;
        }

        let removed = self
            .removed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *removed {
            return false;
        }
        let is_visible = self.is_in_view_distance(viewer)
            && self.is_in_tracking_range(player)
            && self.broadcast_to_player(player)
            && self.is_chunk_ready(player);
        let mut newly_paired = false;
        if is_visible {
            if self.seen_by.insert(*player_id) {
                if matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
                    self.bedrock_watchers.fetch_add(1, Relaxed);
                }
                self.add_pairing(player);
                newly_paired = true;
            }
        } else if self.seen_by.remove(player_id).is_some() {
            self.remove_pairing(player);
        }
        drop(removed);
        newly_paired
    }

    /// The sender half of `ChunkMap.isChunkTracked` (`ChunkMap.java:227-229`): an entity is not
    /// spawned before the chunk it stands in. [`EntityTracker::update_player_chunks`] pairs it
    /// once the chunk is on its way.
    fn is_chunk_ready(&self, player: &Player) -> bool {
        let chunk = World::storage_chunk(self.entity.as_ref());
        player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_chunk_ready(&chunk)
    }

    fn horizontal_distance_squared(&self, player: &Player) -> f64 {
        let player_pos = player.get_entity().pos.load();
        let entity_pos = self.entity.get_entity().pos.load();
        let dx = player_pos.x - entity_pos.x;
        let dz = player_pos.z - entity_pos.z;
        dx.mul_add(dx, dz * dz)
    }

    /// The view-distance half of `visibleRange` and the view half of `ChunkMap.isChunkTracked`
    /// (`ChunkMap.java:227-229,1390-1397`).
    fn is_in_view_distance(&self, viewer: &Viewer<'_>) -> bool {
        let chunk = World::storage_chunk(self.entity.as_ref());
        self.horizontal_distance_squared(viewer.player)
            <= chunks_to_blocks_squared(viewer.view_distance)
            && viewer.watched.is_within_distance(chunk.x, chunk.y)
    }

    /// Passengers can only extend the range, so they matter only beyond the entity's own.
    fn is_in_tracking_range(&self, player: &Player) -> bool {
        let distance_squared = self.horizontal_distance_squared(player);
        distance_squared <= chunks_to_blocks_squared(self.tracking_range as i32)
            || distance_squared <= chunks_to_blocks_squared(self.get_effective_range() as i32)
    }

    fn update_viewers(&self, viewers: &[Viewer<'_>]) {
        for viewer in viewers {
            self.update_viewer(viewer);
        }
    }

    #[allow(clippy::too_many_lines)]
    pub fn add_pairing(&self, player: &Arc<Player>) {
        player.client.try_enqueue_spawn_packet(&self.entity);
        // Vanilla `ServerEntity.sendPairingData`: non-default tracked data, client-syncable
        // attributes, equipment, passengers/vehicle and leash links follow the spawn packet.
        self.entity.send_pairing_data_to(player);

        if let Some(target_player) = self.entity.get_player() {
            let skin_parts = target_player.config.load().skin_parts;
            let target_entity = target_player.get_entity();
            let target_id = target_entity.entity_id;

            if let ClientPlatform::Java(client) = player.client.as_ref() {
                let version = CURRENT_MC_VERSION;
                let mut buf = Vec::new();
                for meta in [
                    Metadata::new(
                        pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
                        skin_parts,
                    ),
                    Metadata::new(
                        pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
                        skin_parts,
                    ),
                ] {
                    let _ = meta.write(&mut buf, &version);
                }
                buf.put_u8(255);
                let meta_packet = CSetEntityMetadata::new(target_id.into(), buf.into());
                if let Ok(packet_data) =
                    JavaClient::serialize_packet_for_version(&meta_packet, version)
                {
                    client.try_enqueue_packet(packet_data);
                }

                let head_yaw = target_entity.head_yaw.load();
                // TODO: use `pumpkin_util::math::pack_degrees`.
                let head_rot_packet = CHeadRot::new(
                    target_id.into(),
                    (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
                );
                if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                    client.try_enqueue_packet(data);
                }
            }

            // `ServerEntity.sendPairingData` sends every non-empty equipment slot, and a
            // player's main hand is its selected hotbar slot, which lives in the inventory
            // rather than the shared armor/off-hand equipment sent by `send_pairing_data_to`.
            let held_item = target_player.inventory.held_item();
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    if !held_item.is_empty() {
                        let packet = CSetEquipment::new(
                            target_id.into(),
                            vec![(
                                EquipmentSlot::MAIN_HAND.discriminant(),
                                ItemStackSerializer::from(held_item),
                            )],
                        );
                        if let Ok(data) = client.serialize_packet(&packet) {
                            client.try_enqueue_packet(data);
                        }
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let packet = CMobEquipment {
                        target_runtime_id: (target_id as u64).into(),
                        item: (&held_item).into(),
                        slot: 0,
                        selected_slot: 0,
                        container_id: 0,
                    };
                    if let Ok(data) = client.serialize_packet(&packet) {
                        client.try_enqueue_packet(data);
                    }
                }
            }
        } else if self.entity.get_living_entity().is_some()
            && let ClientPlatform::Java(client) = player.client.as_ref()
        {
            let head_yaw = self.entity.get_entity().head_yaw.load();
            // TODO: use `pumpkin_util::math::pack_degrees`.
            let head_rot_packet = CHeadRot::new(
                self.entity_id.into(),
                (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
            );
            if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                client.try_enqueue_packet(data);
            }
        }

        let vel = self.entity.get_entity().velocity.load();
        if vel.length_squared() > 1e-4
            && let ClientPlatform::Java(client) = player.client.as_ref()
        {
            let motion = CEntityVelocity::new(self.entity_id.into(), vel);
            if let Ok(data) = client.serialize_packet(&motion) {
                client.try_enqueue_packet(data);
            }
        }
    }

    pub fn remove_pairing(&self, player: &Player) {
        let entity_ids = [self.entity_id.into()];
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                let packet = CRemoveEntities::new(&entity_ids);
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                let packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
        }
    }

    pub fn broadcast_removed(&self, world: &World) {
        let mut removed = self
            .removed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *removed = true;
        if self.seen_by.is_empty() {
            drop(removed);
            return;
        }
        let entity_ids = [self.entity_id.into()];
        let je_packet = CRemoveEntities::new(&entity_ids);
        let be_packet = CRemoveActor::new(VarLong(i64::from(self.entity_id)));

        let players = world.players.load();
        let recipients = players
            .iter()
            .filter(|p| self.seen_by.contains(&p.gameprofile.id));

        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(_) => java_recipients.push(p),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }
        let recipients_by_version =
            World::collect_java_recipients_by_version(java_recipients.into_iter());
        World::broadcast_java_grouped(&je_packet, recipients_by_version);
        World::broadcast_bedrock_grouped(&be_packet, bedrock_recipients.into_iter());

        self.seen_by.clear();
        self.bedrock_watchers.store(0, Relaxed);
        drop(removed);
    }

    /// Vanilla `ChunkMap.TrackedEntity.removePlayer`. The client is told, because it keeps its
    /// entities when a respawn leaves it in the same dimension.
    pub fn remove_player(&self, player: &Player) {
        let removed = self
            .removed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.seen_by.remove(&player.gameprofile.id).is_some() {
            if matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
                self.bedrock_watchers.fetch_sub(1, Relaxed);
            }
            self.remove_pairing(player);
        }
        drop(removed);
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, packet: &P, world: &World) {
        if self.seen_by.is_empty() {
            return;
        }
        let players = world.players.load();
        let recipients = players
            .iter()
            .filter(|p| self.seen_by.contains(&p.gameprofile.id));
        let recipients_by_version = World::collect_java_recipients_by_version(recipients);
        World::broadcast_java_grouped(packet, recipients_by_version);
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
    ) {
        if !self.has_bedrock_watchers() {
            return;
        }
        let players = world.players.load();
        let recipients = players.iter().filter_map(|p| {
            if self.seen_by.contains(&p.gameprofile.id)
                && let ClientPlatform::Bedrock(client) = p.client.as_ref()
            {
                return Some(client);
            }
            None
        });
        World::broadcast_bedrock_grouped(packet, recipients);
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        if self.seen_by.is_empty() {
            return;
        }
        let players = world.players.load();
        let recipients = players
            .iter()
            .filter(|p| self.seen_by.contains(&p.gameprofile.id));

        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(_) => java_recipients.push(p),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }
        let recipients_by_version =
            World::collect_java_recipients_by_version(java_recipients.into_iter());
        World::broadcast_java_grouped(je_packet, recipients_by_version);
        World::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
    ) {
        self.send_to_tracking_players(packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_send_client_packet(packet);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        self.send_to_tracking_players_editioned(je_packet, be_packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        packet: &P,
        world: &World,
        filter: F,
    ) {
        let players = world.players.load();
        let recipients = players
            .iter()
            .filter(|p| self.seen_by.contains(&p.gameprofile.id) && filter(p));
        let recipients_by_version = World::collect_java_recipients_by_version(recipients);
        World::broadcast_java_grouped(packet, recipients_by_version);
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
        filter: F,
    ) {
        let players = world.players.load();
        let recipients = players
            .iter()
            .filter(|p| self.seen_by.contains(&p.gameprofile.id) && filter(p));

        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(_) => java_recipients.push(p),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }
        let recipients_by_version =
            World::collect_java_recipients_by_version(java_recipients.into_iter());
        World::broadcast_java_grouped(je_packet, recipients_by_version);
        World::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }
}

fn viewers(players: &[Arc<Player>]) -> Vec<Viewer<'_>> {
    players.iter().filter_map(Viewer::new).collect()
}

fn chunks_to_blocks_squared(chunks: i32) -> f64 {
    let blocks = f64::from(chunks * 16);
    blocks * blocks
}

/// Vanilla `ChunkMap.addEntity` never tracks `EnderDragonPart`s (they live in
/// `ServerLevel.dragonParts` and are hit through the dragon) and skips entity types whose
/// client tracking range is zero.
#[must_use]
pub const fn chunk_map_tracks(is_dragon_part: bool, client_tracking_range: u32) -> bool {
    !is_dragon_part && client_tracking_range != 0
}

pub struct EntityTracker {
    entity_map: DashMap<i32, Arc<TrackedEntity>>,
    /// The values of `entity_map`, built when asked for and dropped when an entity is added or
    /// removed. Every movement packet walks them.
    snapshot: Mutex<Option<Arc<[Arc<TrackedEntity>]>>>,
}

impl Default for EntityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl EntityTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entity_map: DashMap::new(),
            snapshot: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn get_tracked_entity(&self, entity_id: i32) -> Option<Arc<TrackedEntity>> {
        self.entity_map.get(&entity_id).map(|r| r.value().clone())
    }

    #[must_use]
    pub fn has_entity_with_id(&self, entity_id: i32) -> bool {
        self.entity_map.contains_key(&entity_id)
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity_id: i32) -> bool {
        self.entity_map
            .get(&entity_id)
            .is_some_and(|t| !t.seen_by.is_empty())
    }

    /// The tracked entities, copied out so that pairing never runs while a shard of the map is
    /// locked: the callbacks look entities up again, which deadlocks once a writer is waiting.
    fn snapshot(&self) -> Arc<[Arc<TrackedEntity>]> {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(|| {
                self.entity_map
                    .iter()
                    .map(|entry| entry.value().clone())
                    .collect()
            })
            .clone()
    }

    /// Has to follow every change of `entity_map`.
    fn invalidate_snapshot(&self) {
        *self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub fn for_each_entity_tracked_by<F: FnMut(&Arc<dyn EntityBase>)>(
        &self,
        player: &Player,
        mut f: F,
    ) {
        for tracked in self.snapshot().iter() {
            if tracked.seen_by.contains(&player.gameprofile.id) {
                f(&tracked.entity);
            }
        }
    }

    pub fn add_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        self.add_loaded_entity(entity, world);
        self.restore_riders(entity, world);
    }

    /// Puts players who see `entity` and logged out on it back on it.
    pub fn restore_riders(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        let Some(tracked) = self.get_tracked_entity(entity.get_entity().entity_id) else {
            return;
        };
        for player in world.players.load().iter() {
            if tracked.seen_by.contains(&player.gameprofile.id) {
                player.try_restore_vehicle(entity);
            }
        }
    }

    /// [`Self::add_entity`] without the return of riders to their logout vehicle, because that
    /// calls plugins. The caller has to follow up with [`Self::restore_riders`].
    pub fn add_loaded_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        let entity_type = entity.get_entity().entity_type;
        let range = entity_type.client_tracking_range;
        if !chunk_map_tracks(entity.cast_any().is::<EnderDragonPart>(), range) {
            return;
        }
        let update_interval = entity_type.update_interval;
        let track_deltas = entity_type.track_deltas;
        let entity_id = entity.get_entity().entity_id;

        let tracked = Arc::new(TrackedEntity::new(
            entity.clone(),
            range,
            update_interval,
            track_deltas,
        ));
        self.entity_map.insert(entity_id, tracked.clone());
        self.invalidate_snapshot();

        let players = world.players.load();
        for viewer in viewers(&players) {
            tracked.update_pairing(&viewer);
        }

        if let Some(player) = entity.get_player()
            && let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
            && let Some(viewer) = Viewer::new(&player_arc)
        {
            for other in self.snapshot().iter() {
                other.update_viewer(&viewer);
            }
        }
    }

    /// Pairs entities in chunks whose packet was just queued for `player`.
    pub fn update_player_chunks(&self, player: &Arc<Player>, chunks: &[Vector2<i32>]) {
        let Some(viewer) = Viewer::new(player) else {
            return;
        };
        let chunks: FxHashSet<_> = chunks.iter().copied().collect();
        for tracked in self.snapshot().iter() {
            if chunks.contains(&World::storage_chunk(tracked.entity.as_ref())) {
                tracked.update_viewer(&viewer);
            }
        }
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase, world: &World) {
        let entity_id = entity.get_entity().entity_id;
        if let Some(player) = entity.get_player() {
            for tracked in self.snapshot().iter() {
                tracked.remove_player(player);
            }
        }

        self.remove_entry(entity_id, world);
    }

    /// Stops tracking an entity for its viewers. Unlike [`Self::remove_entity`] this leaves alone
    /// what the entity sees itself, if it is a player.
    pub fn remove_entry(&self, entity_id: i32, world: &World) {
        if let Some((_, tracked)) = self.entity_map.remove(&entity_id) {
            self.invalidate_snapshot();
            tracked.broadcast_removed(world);
        }
    }

    /// `ChunkMap.move` (`ChunkMap.java`): re-evaluates who sees `player` and what `player`
    /// sees. Vanilla runs it for every movement of a player, not only between sections.
    pub fn update_player_position(&self, player: &Arc<Player>, world: &World) {
        let pos = player.get_entity().pos.load();
        let new_pos = Vector3::new(
            get_section_cord(pos.x.floor() as i32),
            get_section_cord(pos.y.floor() as i32),
            get_section_cord(pos.z.floor() as i32),
        );
        if let Some(tracked) = self.entity_map.get(&player.get_entity().entity_id) {
            tracked.last_section_pos.store(new_pos);
        }
        let viewer = Viewer::new(player);
        for tracked in self.snapshot().iter() {
            if tracked.entity_id == player.get_entity().entity_id {
                tracked.update_viewers(&viewers(&world.players.load()));
            } else if let Some(viewer) = &viewer {
                tracked.update_viewer(viewer);
            }
        }
    }

    pub fn update_entity_position(&self, entity: &dyn EntityBase, world: &World) {
        if let Some(tracked) = self.get_tracked_entity(entity.get_entity().entity_id) {
            let pos = entity.get_entity().pos.load();
            let new_pos = Vector3::new(
                get_section_cord(pos.x.floor() as i32),
                get_section_cord(pos.y.floor() as i32),
                get_section_cord(pos.z.floor() as i32),
            );
            tracked.last_section_pos.store(new_pos);
            tracked.update_viewers(&viewers(&world.players.load()));
        }
    }

    pub fn update_all(&self, world: &World) {
        let players = world.players.load();
        let all_viewers = viewers(&players);
        let mut moved_players = Vec::new();
        let tracked_entities = self.snapshot();

        for tracked in tracked_entities.iter() {
            let pos = tracked.entity.get_entity().pos.load();
            let new_pos = Vector3::new(
                get_section_cord(pos.x.floor() as i32),
                get_section_cord(pos.y.floor() as i32),
                get_section_cord(pos.z.floor() as i32),
            );
            let old_pos = tracked.last_section_pos.load();
            let viewer_state = viewer_state(tracked.entity.as_ref());
            let viewer_changed = tracked.last_viewer_state.swap(viewer_state) != viewer_state;
            if old_pos != new_pos || viewer_changed {
                tracked.update_viewers(&all_viewers);
                if let Some(player) = tracked.entity.get_player()
                    && let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
                {
                    moved_players.push(player_arc);
                }
                tracked.last_section_pos.store(new_pos);
            }
        }

        if !moved_players.is_empty() {
            let moved_viewers = viewers(&moved_players);
            for tracked in tracked_entities.iter() {
                tracked.update_viewers(&moved_viewers);
            }
        }

        for tracked in tracked_entities.iter() {
            if tracked.entity.get_player().is_none() {
                tracked.send_changes(world);
            } else if tracked.entity.get_entity().synched_data.is_dirty() {
                tracked.entity.get_entity().send_dirty_entity_data();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EntityTracker, chunk_map_tracks};

    #[test]
    fn chunk_map_skips_dragon_parts_and_untracked_types() {
        // `ChunkMap.addEntity` starts with `!(entity instanceof EnderDragonPart)` and returns
        // for a zero `clientTrackingRange`.
        assert!(chunk_map_tracks(false, 10));
        assert!(!chunk_map_tracks(true, 10));
        assert!(!chunk_map_tracks(false, 0));
        assert!(!chunk_map_tracks(true, 0));
    }

    #[test]
    fn empty_tracker_knows_no_entities() {
        let tracker = EntityTracker::default();
        assert!(!tracker.has_entity_with_id(1));
        assert!(!tracker.is_tracked_by_any_player(1));
        assert!(tracker.get_tracked_entity(1).is_none());
    }
}

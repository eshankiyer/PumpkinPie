use core::f32;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::entity::{Entity, EntityBase, NBTStorage, living::LivingEntity};
use crossbeam::atomic::AtomicCell;
use pumpkin_data::BlockDirection;
use pumpkin_data::damage::DamageType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::painting_variant::PaintingVariant;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tracked_data;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::CSpawnEntity;
use pumpkin_util::GameMode;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

/// The world stores a painting facing as a horizontal value: 0 south, 1 west,
/// 2 north, 3 east (`Direction.get2DDataValue`). The entity data, and the spawn
/// packet built from it, use the 3D index instead: north 2, south 3, west 4,
/// east 5. Sending the raw horizontal value makes the client read 0 as down,
/// fail the horizontal check in `HangingEntity.setDirection` and disconnect.
const fn facing_from_horizontal(value: u8) -> BlockDirection {
    match value & 3 {
        1 => BlockDirection::West,
        2 => BlockDirection::North,
        3 => BlockDirection::East,
        _ => BlockDirection::South,
    }
}

/// Vanilla reads the field with `getByte`, which yields 0 (south) when it is
/// absent, so a partial entity file keeps a horizontal default.
///
/// Earlier versions of this fork saved the 3D direction id instead (north 2, south 3, west 4,
/// east 5). Vanilla never writes 4 or 5, and a 3 is told apart by `pos`: the centre of a painting
/// is 1/32 of a block in front of the wall it hangs on.
fn facing_from_nbt(nbt: &NbtCompound, pos: Vector3<f64>) -> BlockDirection {
    match nbt.get_byte("facing").unwrap_or(0) {
        4 => BlockDirection::West,
        5 => BlockDirection::East,
        3 if (pos.z.rem_euclid(1.0) - 0.031_25).abs() < 1.0e-6 => BlockDirection::South,
        facing => facing_from_horizontal(facing as u8),
    }
}

const fn facing_to_horizontal(direction: BlockDirection) -> u8 {
    match direction {
        BlockDirection::West => 1,
        BlockDirection::North => 2,
        BlockDirection::East => 3,
        _ => 0,
    }
}

pub struct PaintingEntity {
    entity: Entity,
    variant_id: AtomicU32,
    /// `BlockAttachedEntity.pos` (`BlockAttachedEntity.java:25`): the block the painting
    /// hangs on the face of. This is not `Entity::block_pos`, which floors the bounding
    /// box centre and therefore names a different block for even-sized paintings.
    anchor: AtomicCell<BlockPos>,
}

impl PaintingEntity {
    /// `Painting.DEPTH` (`Painting.java:44`).
    pub const DEPTH: f64 = 0.0625;

    pub fn new(entity: Entity) -> Self {
        let anchor = entity.block_pos.load();
        Self {
            entity,
            // `Painting.defineSynchedData` starts from `VariantUtils.getAny`.
            variant_id: AtomicU32::new(PaintingVariant::Alban.id()),
            anchor: AtomicCell::new(anchor),
        }
    }

    #[must_use]
    pub fn anchor(&self) -> BlockPos {
        self.anchor.load()
    }

    #[must_use]
    pub fn facing(&self) -> BlockDirection {
        BlockDirection::from_index(self.entity.data.load(Ordering::Relaxed) as u8)
            .unwrap_or(BlockDirection::South)
    }

    /// `Painting.offsetForPaintingSize` (`Painting.java:167-169`).
    const fn offset_for_painting_size(size: i32) -> f64 {
        if size % 2 == 0 { 0.5 } else { 0.0 }
    }

    /// `Painting.calculateBoundingBox` (`Painting.java:152-165`), for a painting of
    /// `width` x `height` blocks hung on the `facing` side of `pos`.
    #[must_use]
    pub fn calculate_bounding_box(
        pos: BlockPos,
        facing: BlockDirection,
        width: i32,
        height: i32,
    ) -> BoundingBox {
        let step = facing.to_offset();
        // `Vec3.atCenterOf(pos).relative(direction, -0.46875)`.
        let attached = Vector3::new(
            f64::from(pos.0.x) + 0.5 - f64::from(step.x) * 0.468_75,
            f64::from(pos.0.y) + 0.5 - f64::from(step.y) * 0.468_75,
            f64::from(pos.0.z) + 0.5 - f64::from(step.z) * 0.468_75,
        );
        let left = facing.rotate_counter_clockwise().to_offset();
        let horizontal_offset = Self::offset_for_painting_size(width);
        let vertical_offset = Self::offset_for_painting_size(height);
        let centre = Vector3::new(
            attached.x + f64::from(left.x) * horizontal_offset,
            attached.y + vertical_offset,
            attached.z + f64::from(left.z) * horizontal_offset,
        );
        let horizontal = f64::from(width);
        let (size_x, size_z) = if facing.to_axis() == pumpkin_data::block_properties::Axis::X {
            (Self::DEPTH, horizontal)
        } else {
            (horizontal, Self::DEPTH)
        };
        let size_y = f64::from(height);
        // `AABB.ofSize(position, xSize, ySize, zSize)`.
        BoundingBox::new(
            Vector3::new(
                centre.x - size_x / 2.0,
                centre.y - size_y / 2.0,
                centre.z - size_z / 2.0,
            ),
            Vector3::new(
                centre.x + size_x / 2.0,
                centre.y + size_y / 2.0,
                centre.z + size_z / 2.0,
            ),
        )
    }

    /// `Painting(level, blockPos, direction, variant)` (`Painting.java:130-134`): the
    /// variant and direction together fix the bounding box, and
    /// `HangingEntity.recalculateBoundingBox` (`HangingEntity.java:70-77`) then moves the
    /// entity to its centre.
    pub fn set_placement(
        &self,
        anchor: BlockPos,
        facing: BlockDirection,
        variant: PaintingVariant,
    ) {
        self.anchor.store(anchor);
        self.set_variant(variant);
        // `HangingEntity.setDirection` (`HangingEntity.java:60-67`): the spawn packet's
        // data field carries the 3D direction id and the yaw is `get2DDataValue() * 90`.
        self.entity
            .data
            .store(i32::from(facing.to_index()), Ordering::Relaxed);
        let yaw = match facing {
            BlockDirection::West => 90.0,
            BlockDirection::North => 180.0,
            BlockDirection::East => 270.0,
            _ => 0.0,
        };
        self.entity.set_rotation(yaw, 0.0);
        let bounding_box = Self::calculate_bounding_box(
            anchor,
            facing,
            variant.width() as i32,
            variant.height() as i32,
        );
        let centre = Vector3::new(
            f64::midpoint(bounding_box.min.x, bounding_box.max.x),
            f64::midpoint(bounding_box.min.y, bounding_box.max.y),
            f64::midpoint(bounding_box.min.z, bounding_box.max.z),
        );
        self.entity.pos.store(centre);
        self.entity.bounding_box.store(bounding_box);
    }

    #[must_use]
    pub fn variant(&self) -> PaintingVariant {
        PaintingVariant::all()
            .get(self.variant_id.load(Ordering::Relaxed) as usize)
            .copied()
            .unwrap_or(PaintingVariant::Alban)
    }

    /// Sets the variant together with the entity size it implies.
    pub fn set_variant(&self, variant: PaintingVariant) {
        self.variant_id.store(variant.id(), Ordering::Relaxed);
        // `PaintingVariant.width()`/`height()` are already in blocks
        // (`Painting.java:161-163` feeds them straight into `AABB.ofSize`).
        let dimensions = pumpkin_util::math::boundingbox::EntityDimensions {
            width: variant.width() as f32,
            height: variant.height() as f32,
            eye_height: 0.0,
            fixed: false,
        };
        self.entity.base_dimension.store(dimensions);
        self.entity.entity_dimension.store(dimensions);
        self.sync_variant();
    }

    /// `PaintingVariant.STREAM_CODEC` is `ByteBufCodecs.holder`, which writes a registry
    /// reference as its id plus one and keeps 0 for an inline variant.
    const fn holder_id(variant: PaintingVariant) -> VarInt {
        VarInt(variant.id() as i32 + 1)
    }

    fn sync_variant(&self) {
        self.entity.set_synced_data(
            tracked_data::painting::DATA_PAINTING_VARIANT_ID,
            Self::holder_id(self.variant()),
        );
    }

    /// `Painting.dropItem` (`Painting.java:172-179`).
    fn drop_item(&self, caused_by: Option<&dyn EntityBase>) {
        let world = self.entity.world.load();
        if !world.level_info.load().game_rules.entity_drops {
            return;
        }
        world.play_sound(
            Sound::EntityPaintingBreak,
            SoundCategory::Blocks,
            &self.entity.pos.load(),
        );
        let has_infinite_materials = caused_by
            .and_then(EntityBase::get_player)
            .is_some_and(|player| player.gamemode.load() == GameMode::Creative);
        if !has_infinite_materials {
            world.drop_stack(
                &self.entity.block_pos.load(),
                ItemStack::new(1, &Item::PAINTING),
            );
        }
    }
}

impl NBTStorage for PaintingEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.entity.write_nbt(nbt);
        nbt.put_byte("facing", facing_to_horizontal(self.facing()) as i8);
        nbt.put_string("variant", format!("minecraft:{}", self.variant().to_name()));
        // `BlockAttachedEntity.addAdditionalSaveData` (`BlockAttachedEntity.java:119-121`).
        let anchor = self.anchor.load();
        nbt.put(
            "block_pos",
            NbtTag::IntArray(vec![anchor.0.x, anchor.0.y, anchor.0.z]),
        );
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        self.entity.read_nbt_non_mut(nbt);
        // `BlockAttachedEntity.readAdditionalSaveData` (`BlockAttachedEntity.java:124-131`)
        // ignores a stored position 16 blocks or more away.
        let current = self.entity.block_pos.load();
        let anchor = match nbt.get_int_array("block_pos") {
            Some(&[x, y, z])
                if Vector3::new(x, y, z)
                    .to_f64()
                    .squared_distance_to_vec(&current.0.to_f64())
                    < 256.0 =>
            {
                BlockPos(Vector3::new(x, y, z))
            }
            _ => current,
        };
        let variant = nbt
            .get_string("variant")
            .or_else(|| nbt.get_string("Motive"))
            .and_then(PaintingVariant::from_name)
            .unwrap_or_else(|| self.variant());
        // `Painting.readAdditionalSaveData` (`Painting.java:143-150`) ends in `setDirection`,
        // which derives the rotation, box and position again.
        let facing = facing_from_nbt(nbt, self.entity.pos.load());
        self.set_placement(anchor, facing, variant);
    }
}

impl EntityBase for PaintingEntity {
    /// Vanilla `BlockAttachedEntity.thunderHit` (`BlockAttachedEntity.java:152`) is empty.
    fn on_lightning_strike(
        &self,
        _caller: &dyn EntityBase,
        _lightning: &crate::entity::lightning::LightningBoltEntity,
    ) {
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn is_pickable(&self) -> bool {
        true
    }

    fn can_hit(&self) -> bool {
        self.entity.is_alive()
    }

    fn init_data_tracker(&self) {
        self.sync_variant();
    }

    fn set_variant_name(&self, name: &str) {
        if let Some(variant) = PaintingVariant::from_name(name) {
            self.set_placement(self.anchor(), self.facing(), variant);
        }
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        // `BlockAttachedEntity.hurtServer` (`BlockAttachedEntity.java:74-90`).
        let causer = cause.or(source);
        if self.entity.is_invulnerable_to(&damage_type, causer) {
            return false;
        }
        if causer.is_some_and(|causer| causer.get_mob().is_some())
            && !self
                .entity
                .world
                .load()
                .level_info
                .load()
                .game_rules
                .mob_griefing
        {
            return false;
        }
        if !self.entity.is_removed() {
            self.entity.remove();
            self.drop_item(causer);
        }
        true
    }

    /// `Painting.getAddEntityPacket` (`Painting.java:196-199`): the painting sends the
    /// block it hangs on (`trackingPosition`, `Painting.java:191-194`) rather than its
    /// bounding-box centre, because the client rebuilds the box from the variant itself.
    fn send_java_spawn_packet(&self, client: &crate::net::java::JavaClient) {
        let anchor = self.anchor.load();
        let packet = CSpawnEntity::new(
            VarInt(self.entity.entity_id),
            self.entity.entity_uuid,
            VarInt(i32::from(self.entity.entity_type.id)),
            Vector3::new(
                f64::from(anchor.0.x),
                f64::from(anchor.0.y),
                f64::from(anchor.0.z),
            ),
            self.entity.pitch.load(),
            self.entity.yaw.load(),
            self.entity.head_yaw.load(),
            self.entity.data.load(Ordering::Relaxed).into(),
            Vector3::new(0.0, 0.0, 0.0),
        );
        if let Ok(data) = client.serialize_packet(&packet) {
            client.try_enqueue_packet(data);
        }
    }

    fn as_nbt_storage(&self) -> &dyn NBTStorage {
        self
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizontal_and_3d_facings_round_trip() {
        for horizontal in 0u8..4 {
            let direction = facing_from_horizontal(horizontal);
            assert!(direction.is_horizontal(), "{direction:?} is vertical");
            assert_eq!(facing_to_horizontal(direction), horizontal);
        }
    }

    #[test]
    fn south_two_is_not_down_zero() {
        // The old bug: south (0 in the world file) was sent as index 0, which the
        // client reads as down and rejects.
        assert_eq!(facing_from_horizontal(0), BlockDirection::South);
        assert_eq!(facing_from_horizontal(0).to_index(), 3);
    }

    #[test]
    fn missing_facing_defaults_to_south() {
        let nbt = NbtCompound::new();
        assert_eq!(
            facing_from_nbt(&nbt, Vector3::new(0.5, 0.5, 0.031_25)),
            BlockDirection::South
        );
        assert_eq!(
            facing_from_nbt(&nbt, Vector3::new(0.5, 0.5, 0.031_25)).to_index(),
            3
        );

        let mut with_facing = NbtCompound::new();
        with_facing.put_byte("facing", 1);
        assert_eq!(
            facing_from_nbt(&with_facing, Vector3::new(0.968_75, 0.5, 0.5)),
            BlockDirection::West
        );
    }

    #[test]
    fn facings_saved_as_3d_ids_by_older_builds_are_understood() {
        let read = |facing, pos| {
            let mut nbt = NbtCompound::new();
            nbt.put_byte("facing", facing);
            facing_from_nbt(&nbt, pos)
        };
        let (near, far, centre) = (0.031_25, 0.968_75, 0.5);
        assert_eq!(
            read(2, Vector3::new(centre, centre, far)),
            BlockDirection::North
        );
        assert_eq!(
            read(3, Vector3::new(-7.0, centre, -12.0 + near)),
            BlockDirection::South
        );
        assert_eq!(
            read(4, Vector3::new(far, centre, centre)),
            BlockDirection::West
        );
        assert_eq!(
            read(5, Vector3::new(near, centre, centre)),
            BlockDirection::East
        );
        // Vanilla's own 3 is east: on that wall the offset is on the other axis.
        for z in [centre, 1.0] {
            assert_eq!(read(3, Vector3::new(near, centre, z)), BlockDirection::East);
        }
    }

    #[test]
    fn out_of_range_values_wrap_into_horizontal_directions() {
        assert!(facing_from_horizontal(4).is_horizontal());
        assert!(facing_from_horizontal(255).is_horizontal());
    }

    #[test]
    fn variant_is_sent_as_a_holder_id() {
        assert_eq!(PaintingEntity::holder_id(PaintingVariant::Alban).0, 1);
        assert_eq!(
            PaintingVariant::from_name("minecraft:kebab"),
            Some(PaintingVariant::Kebab)
        );
        assert_eq!(
            PaintingVariant::from_name("kebab"),
            Some(PaintingVariant::Kebab)
        );
        assert_eq!(PaintingVariant::from_name("invalid"), None);
    }

    #[test]
    fn bounding_box_centre_follows_the_size_and_facing() {
        // The wall block is (10, 64, 20); the painting hangs in the block in front of it.
        let centre = |anchor, facing, width, height| {
            let b = PaintingEntity::calculate_bounding_box(anchor, facing, width, height);
            Vector3::new(
                f64::midpoint(b.min.x, b.max.x),
                f64::midpoint(b.min.y, b.max.y),
                f64::midpoint(b.min.z, b.max.z),
            )
        };
        let north = BlockPos::new(10, 64, 19);
        for (width, height, x, y) in [
            (1, 1, 10.5, 64.5),
            (2, 1, 10.0, 64.5),
            (2, 2, 10.0, 65.0),
            (4, 4, 10.0, 65.0),
        ] {
            let pos = centre(north, BlockDirection::North, width, height);
            assert_eq!(pos, Vector3::new(x, y, 19.96875), "{width}x{height}");
        }
        let south = centre(BlockPos::new(10, 64, 21), BlockDirection::South, 1, 1);
        assert_eq!(south, Vector3::new(10.5, 64.5, 21.03125));
    }
}

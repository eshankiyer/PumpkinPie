use core::f32;
use std::sync::atomic::Ordering;

use crate::entity::{Entity, EntityBase, NBTStorage, living::LivingEntity};
use arc_swap::ArcSwap;
use crossbeam::atomic::AtomicCell;
use pumpkin_data::BlockDirection;
use pumpkin_data::damage::DamageType;
use pumpkin_data::tracked_data;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{CSpawnEntity, Metadata};
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

/// Painting variant information (width and height in quads / 16px units)
/// Based on vanilla PaintingVariants.java (MC 1.26.2)
pub struct PaintingVariantInfo {
    pub name: &'static str,
    pub width_quads: i32,
    pub height_quads: i32,
}

/// All vanilla painting variants with their dimensions
/// Source: net.minecraft.world.entity.decoration.painting.PaintingVariants (MC 1.26.2)
pub const PAINTING_VARIANTS: &[PaintingVariantInfo] = &[
    PaintingVariantInfo {
        name: "minecraft:kebab",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:aztec",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:alban",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:aztec2",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:bomb",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:plant",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:wasteland",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:pool",
        width_quads: 2,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:courbet",
        width_quads: 2,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:sea",
        width_quads: 2,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:sunset",
        width_quads: 2,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:creebet",
        width_quads: 2,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:wanderer",
        width_quads: 1,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:graham",
        width_quads: 1,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:match",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:bust",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:stage",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:void",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:skull_and_roses",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:wither",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:fighters",
        width_quads: 4,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:pointer",
        width_quads: 4,
        height_quads: 4,
    },
    PaintingVariantInfo {
        name: "minecraft:pigscene",
        width_quads: 4,
        height_quads: 4,
    },
    PaintingVariantInfo {
        name: "minecraft:burning_skull",
        width_quads: 4,
        height_quads: 4,
    },
    PaintingVariantInfo {
        name: "minecraft:skeleton",
        width_quads: 4,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:earth",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:wind",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:water",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:fire",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:donkey_kong",
        width_quads: 4,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:baroque",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:humble",
        width_quads: 2,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:meditative",
        width_quads: 1,
        height_quads: 1,
    },
    PaintingVariantInfo {
        name: "minecraft:prairie_ride",
        width_quads: 1,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:unpacked",
        width_quads: 4,
        height_quads: 4,
    },
    PaintingVariantInfo {
        name: "minecraft:backyard",
        width_quads: 3,
        height_quads: 4,
    },
    PaintingVariantInfo {
        name: "minecraft:bouquet",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:cavebird",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:changing",
        width_quads: 4,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:cotan",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:endboss",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:fern",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:finding",
        width_quads: 4,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:lowmist",
        width_quads: 4,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:orb",
        width_quads: 4,
        height_quads: 4,
    },
    PaintingVariantInfo {
        name: "minecraft:owlemons",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:passage",
        width_quads: 4,
        height_quads: 2,
    },
    PaintingVariantInfo {
        name: "minecraft:pond",
        width_quads: 3,
        height_quads: 4,
    },
    PaintingVariantInfo {
        name: "minecraft:sunflowers",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:tides",
        width_quads: 3,
        height_quads: 3,
    },
    PaintingVariantInfo {
        name: "minecraft:dennis",
        width_quads: 3,
        height_quads: 3,
    },
];

/// Placeable painting variants (from pumpkin-data tag.rs - `MINECRAFT_PLACEABLE`)
/// All variants except: earth, wind, water, fire
pub const PLACEABLE_VARIANTS: &[&str] = &[
    "minecraft:kebab",
    "minecraft:aztec",
    "minecraft:alban",
    "minecraft:aztec2",
    "minecraft:bomb",
    "minecraft:plant",
    "minecraft:wasteland",
    "minecraft:pool",
    "minecraft:courbet",
    "minecraft:sea",
    "minecraft:sunset",
    "minecraft:creebet",
    "minecraft:wanderer",
    "minecraft:graham",
    "minecraft:match",
    "minecraft:bust",
    "minecraft:stage",
    "minecraft:void",
    "minecraft:skull_and_roses",
    "minecraft:wither",
    "minecraft:fighters",
    "minecraft:pointer",
    "minecraft:pigscene",
    "minecraft:burning_skull",
    "minecraft:skeleton",
    "minecraft:donkey_kong",
    "minecraft:baroque",
    "minecraft:humble",
    "minecraft:meditative",
    "minecraft:prairie_ride",
    "minecraft:unpacked",
    "minecraft:backyard",
    "minecraft:bouquet",
    "minecraft:cavebird",
    "minecraft:changing",
    "minecraft:cotan",
    "minecraft:endboss",
    "minecraft:fern",
    "minecraft:finding",
    "minecraft:lowmist",
    "minecraft:orb",
    "minecraft:owlemons",
    "minecraft:passage",
    "minecraft:pond",
    "minecraft:sunflowers",
    "minecraft:tides",
    "minecraft:dennis",
];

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
    /// The painting variant (registry name like "kebab", "aztec", etc.)
    variant: ArcSwap<String>,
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
            variant: ArcSwap::new(std::sync::Arc::new("minecraft:kebab".to_string())),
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
    pub fn set_placement(&self, anchor: BlockPos, facing: BlockDirection, variant: &str) {
        self.anchor.store(anchor);
        self.set_variant_with_dimensions(variant);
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
        let (width, height) = self.get_current_dimensions();
        let bounding_box = Self::calculate_bounding_box(anchor, facing, width, height);
        let centre = Vector3::new(
            f64::midpoint(bounding_box.min.x, bounding_box.max.x),
            f64::midpoint(bounding_box.min.y, bounding_box.max.y),
            f64::midpoint(bounding_box.min.z, bounding_box.max.z),
        );
        self.entity.pos.store(centre);
        self.entity.bounding_box.store(bounding_box);
    }

    pub fn get_variant(&self) -> String {
        self.variant.load().to_string()
    }

    pub fn set_variant(&self, variant: String) {
        self.variant.store(std::sync::Arc::new(variant));
    }

    /// Get the dimensions of a painting variant in quads
    #[must_use]
    pub fn get_variant_dimensions(variant: &str) -> Option<(i32, i32)> {
        PAINTING_VARIANTS
            .iter()
            .find(|v| v.name == variant)
            .map(|v| (v.width_quads, v.height_quads))
    }

    /// Get the dimensions of the current variant in quads
    pub fn get_current_dimensions(&self) -> (i32, i32) {
        let variant = self.get_variant();
        Self::get_variant_dimensions(&variant).unwrap_or((1, 1))
    }

    /// Pick a random placeable variant
    /// This is a simplified selection that doesn't check fit - it just picks
    /// a random variant that can be placed.
    #[must_use]
    pub fn pick_random_variant() -> String {
        use rand::seq::IndexedRandom;
        let mut rng = rand::rng();
        PLACEABLE_VARIANTS
            .choose(&mut rng)
            .map_or_else(|| "minecraft:kebab".to_string(), ToString::to_string)
    }

    /// Set the variant and optionally update the entity dimensions.
    /// Painting dimensions in pixels are: `width_quads` * 16, `height_quads` * 16
    pub fn set_variant_with_dimensions(&self, variant: &str) {
        self.set_variant(variant.to_string());
        if let Some((width_quads, height_quads)) = Self::get_variant_dimensions(variant) {
            // `PaintingVariant.width()`/`height()` are already in blocks
            // (`Painting.java:161-163` feeds them straight into `AABB.ofSize`).
            let width = width_quads as f32;
            let height = height_quads as f32;

            let dimensions = pumpkin_util::math::boundingbox::EntityDimensions {
                width,
                height,
                eye_height: 0.0,
                fixed: false,
            };
            self.entity.base_dimension.store(dimensions);
            self.entity.entity_dimension.store(dimensions);
        }
    }
}

impl NBTStorage for PaintingEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.entity.write_nbt(nbt);
        nbt.put_byte("facing", facing_to_horizontal(self.facing()) as i8);
        nbt.put_string("variant", self.get_variant());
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
            .map_or_else(|| self.get_variant(), ToString::to_string);
        // `Painting.readAdditionalSaveData` (`Painting.java:143-150`) ends in `setDirection`,
        // which derives the rotation, box and position again.
        let facing = facing_from_nbt(nbt, self.entity.pos.load());
        self.set_placement(anchor, facing, &variant);
    }
}

impl EntityBase for PaintingEntity {
    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }

    fn is_pickable(&self) -> bool {
        true
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        entity.send_meta_data(
            &[Metadata::new(
                tracked_data::painting::PAINTING_VARIANT_ID,
                self.get_variant(),
            )],
            None,
        );
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        // TODO
        self.entity.remove();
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
}

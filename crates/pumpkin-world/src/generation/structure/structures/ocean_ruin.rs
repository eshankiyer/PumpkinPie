use std::sync::Arc;

use pumpkin_data::{
    Block, BlockState, Mirror, Rotation,
    block_properties::ChestLikeProperties,
    tag::{self, Taggable},
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::{
    HeightMap,
    math::{block_box::BlockBox, int_provider::IntProvider, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::{
    ProtoChunk,
    generation::proto_chunk::GenerationCache,
    generation::structure::{
        piece::StructurePieceType,
        structures::{
            StructureGenerator, StructureGeneratorContext, StructurePiece, StructurePieceBase,
            StructurePiecesCollector, StructurePosition, WorldPortalExt,
        },
        template::{
            StructurePlaceSettings, StructureProcessor, StructureTemplate, get_template,
            place_template,
            processor::{BlockEntityModifier, IgnoredBlock, PosRuleTest, ProcessorRule, RuleTest},
        },
    },
};

const WARM_RUINS: &[&str] = &[
    "underwater_ruin/warm_1",
    "underwater_ruin/warm_2",
    "underwater_ruin/warm_3",
    "underwater_ruin/warm_4",
    "underwater_ruin/warm_5",
    "underwater_ruin/warm_6",
    "underwater_ruin/warm_7",
    "underwater_ruin/warm_8",
];

const BIG_WARM_RUINS: &[&str] = &[
    "underwater_ruin/big_warm_4",
    "underwater_ruin/big_warm_5",
    "underwater_ruin/big_warm_6",
    "underwater_ruin/big_warm_7",
];

const RUINS_BRICK: &[&str] = &[
    "underwater_ruin/brick_1",
    "underwater_ruin/brick_2",
    "underwater_ruin/brick_3",
    "underwater_ruin/brick_4",
    "underwater_ruin/brick_5",
    "underwater_ruin/brick_6",
    "underwater_ruin/brick_7",
    "underwater_ruin/brick_8",
];

const RUINS_CRACKED: &[&str] = &[
    "underwater_ruin/cracked_1",
    "underwater_ruin/cracked_2",
    "underwater_ruin/cracked_3",
    "underwater_ruin/cracked_4",
    "underwater_ruin/cracked_5",
    "underwater_ruin/cracked_6",
    "underwater_ruin/cracked_7",
    "underwater_ruin/cracked_8",
];

const RUINS_MOSSY: &[&str] = &[
    "underwater_ruin/mossy_1",
    "underwater_ruin/mossy_2",
    "underwater_ruin/mossy_3",
    "underwater_ruin/mossy_4",
    "underwater_ruin/mossy_5",
    "underwater_ruin/mossy_6",
    "underwater_ruin/mossy_7",
    "underwater_ruin/mossy_8",
];

const BIG_RUINS_BRICK: &[&str] = &[
    "underwater_ruin/big_brick_1",
    "underwater_ruin/big_brick_2",
    "underwater_ruin/big_brick_3",
    "underwater_ruin/big_brick_8",
];

const BIG_RUINS_CRACKED: &[&str] = &[
    "underwater_ruin/big_cracked_1",
    "underwater_ruin/big_cracked_2",
    "underwater_ruin/big_cracked_3",
    "underwater_ruin/big_cracked_8",
];

const BIG_RUINS_MOSSY: &[&str] = &[
    "underwater_ruin/big_mossy_1",
    "underwater_ruin/big_mossy_2",
    "underwater_ruin/big_mossy_3",
    "underwater_ruin/big_mossy_8",
];

/// `OceanRuinStructure.largeProbability` / `clusterProbability` as vanilla 26.2's
/// `worldgen/structure/ocean_ruin_{cold,warm}.json` set them.
pub const VANILLA_LARGE_PROBABILITY: f32 = 0.3;
pub const VANILLA_CLUSTER_PROBABILITY: f32 = 0.9;

pub struct OceanRuinGenerator {
    pub is_warm: bool,
    /// The structure's `large_probability` field.
    pub large_probability: f32,
    /// The structure's `cluster_probability` field.
    pub cluster_probability: f32,
}

impl StructureGenerator for OceanRuinGenerator {
    fn get_structure_position(
        &self,
        mut context: StructureGeneratorContext<'_>,
    ) -> Option<StructurePosition> {
        let start_x = context.chunk_x << 4;
        let start_z = context.chunk_z << 4;
        let position = Vector3::new(start_x, 90, start_z);

        let rotation_idx = context.random.next_bounded_i32(4) as u8;
        let rotation = Rotation::from_index(rotation_idx);

        let mut collector = StructurePiecesCollector::default();
        add_pieces(
            &mut collector,
            position,
            rotation,
            &mut context.random,
            self.is_warm,
            self.large_probability,
            self.cluster_probability,
        );

        Some(StructurePosition {
            start_pos: BlockPos::new(start_x + 8, 64, start_z + 8),
            collector: Arc::new(collector.into()),
        })
    }
}

fn add_pieces(
    collector: &mut StructurePiecesCollector,
    position: Vector3<i32>,
    rotation: Rotation,
    random: &mut RandomGenerator,
    is_warm: bool,
    large_probability: f32,
    cluster_probability: f32,
) {
    let is_large = random.next_f32() <= large_probability;
    let base_integrity = if is_large { 0.9 } else { 0.8 };
    add_piece(
        collector,
        position,
        rotation,
        random,
        is_warm,
        is_large,
        base_integrity,
    );
    if is_large && random.next_f32() <= cluster_probability {
        add_cluster_ruins(collector, random, rotation, position, is_warm);
    }
}

fn add_cluster_ruins(
    collector: &mut StructurePiecesCollector,
    random: &mut RandomGenerator,
    rotation: Rotation,
    p: Vector3<i32>,
    is_warm: bool,
) {
    let parent_pos = Vector3::new(p.x, 90, p.z);
    let parent_corner = StructureTemplate::transform_block_pos(
        Vector3::new(15, 0, 15),
        Mirror::None,
        rotation,
        Vector3::new(0, 0, 0),
    ) + parent_pos;

    let parent_bb = BlockBox::new(
        parent_pos.x.min(parent_corner.x),
        parent_pos.y.min(parent_corner.y),
        parent_pos.z.min(parent_corner.z),
        parent_pos.x.max(parent_corner.x),
        parent_pos.y.max(parent_corner.y),
        parent_pos.z.max(parent_corner.z),
    );

    let parent_bottom_left = Vector3::new(
        parent_pos.x.min(parent_corner.x),
        parent_pos.y,
        parent_pos.z.min(parent_corner.z),
    );

    let mut all_positions = generate_cluster_positions(random, parent_bottom_left);
    let ruins_count = random.next_bounded_i32(5) + 4;

    for _ in 0..ruins_count {
        if all_positions.is_empty() {
            break;
        }
        let idx = random.next_bounded_i32(all_positions.len() as i32) as usize;
        // Vanilla `list.remove(k)`: order-preserving, which later picks depend on.
        let pos = all_positions.remove(idx);
        let next_rotation = Rotation::from_index(random.next_bounded_i32(4) as u8);
        let next_corner = StructureTemplate::transform_block_pos(
            Vector3::new(5, 0, 6),
            Mirror::None,
            next_rotation,
            Vector3::new(0, 0, 0),
        ) + pos;

        let next_bb = BlockBox::new(
            pos.x.min(next_corner.x),
            pos.y.min(next_corner.y),
            pos.z.min(next_corner.z),
            pos.x.max(next_corner.x),
            pos.y.max(next_corner.y),
            pos.z.max(next_corner.z),
        );

        if !next_bb.intersects(&parent_bb) {
            add_piece(collector, pos, next_rotation, random, is_warm, false, 0.8);
        }
    }
}

fn generate_cluster_positions(
    random: &mut RandomGenerator,
    origin: Vector3<i32>,
) -> Vec<Vector3<i32>> {
    vec![
        origin
            + Vector3::new(
                -16 + random.next_bounded_i32(8) + 1,
                0,
                16 + random.next_bounded_i32(7) + 1,
            ),
        origin
            + Vector3::new(
                -16 + random.next_bounded_i32(8) + 1,
                0,
                random.next_bounded_i32(7) + 1,
            ),
        origin
            + Vector3::new(
                -16 + random.next_bounded_i32(8) + 1,
                0,
                -16 + random.next_bounded_i32(5) + 4,
            ),
        origin
            + Vector3::new(
                random.next_bounded_i32(7) + 1,
                0,
                16 + random.next_bounded_i32(7) + 1,
            ),
        origin
            + Vector3::new(
                random.next_bounded_i32(7) + 1,
                0,
                -16 + random.next_bounded_i32(3) + 4,
            ),
        origin
            + Vector3::new(
                16 + random.next_bounded_i32(7) + 1,
                0,
                16 + random.next_bounded_i32(6) + 3,
            ),
        origin
            + Vector3::new(
                16 + random.next_bounded_i32(7) + 1,
                0,
                random.next_bounded_i32(7) + 1,
            ),
        origin
            + Vector3::new(
                16 + random.next_bounded_i32(7) + 1,
                0,
                -16 + random.next_bounded_i32(5) + 4,
            ),
    ]
}

fn add_piece(
    collector: &mut StructurePiecesCollector,
    position: Vector3<i32>,
    rotation: Rotation,
    random: &mut RandomGenerator,
    is_warm: bool,
    is_large: bool,
    base_integrity: f32,
) {
    if is_warm {
        let pool = if is_large { BIG_WARM_RUINS } else { WARM_RUINS };
        let template_idx = random.next_bounded_i32(pool.len() as i32) as usize;
        let template_name = pool[template_idx];
        if let Some(template) = get_template(template_name) {
            collector.add_piece(Box::new(OceanRuinPiece::new(
                template,
                template_name.to_string(),
                position,
                rotation,
                base_integrity,
                is_warm,
                is_large,
            )));
        }
    } else {
        let (bricks, cracked, mossy) = if is_large {
            (BIG_RUINS_BRICK, BIG_RUINS_CRACKED, BIG_RUINS_MOSSY)
        } else {
            (RUINS_BRICK, RUINS_CRACKED, RUINS_MOSSY)
        };
        let idx = random.next_bounded_i32(bricks.len() as i32) as usize;
        if let Some(template) = get_template(bricks[idx]) {
            collector.add_piece(Box::new(OceanRuinPiece::new(
                template,
                bricks[idx].to_string(),
                position,
                rotation,
                base_integrity,
                is_warm,
                is_large,
            )));
        }
        if let Some(template) = get_template(cracked[idx]) {
            collector.add_piece(Box::new(OceanRuinPiece::new(
                template,
                cracked[idx].to_string(),
                position,
                rotation,
                0.7,
                is_warm,
                is_large,
            )));
        }
        if let Some(template) = get_template(mossy[idx]) {
            collector.add_piece(Box::new(OceanRuinPiece::new(
                template,
                mossy[idx].to_string(),
                position,
                rotation,
                0.5,
                is_warm,
                is_large,
            )));
        }
    }
}

pub struct OceanRuinPiece {
    pub piece: StructurePiece,
    pub template: Arc<StructureTemplate>,
    pub template_name: String,
    pub template_position: Vector3<i32>,
    pub rotation: Rotation,
    pub integrity: f32,
    pub is_warm: bool,
    pub is_large: bool,
    /// Set once the piece rests on the sea floor. The piece is placed one chunk at a time, and
    /// every slice has to use the same height.
    height_adjusted: bool,
}

impl OceanRuinPiece {
    #[must_use]
    pub fn new(
        template: Arc<StructureTemplate>,
        template_name: String,
        position: Vector3<i32>,
        rotation: Rotation,
        integrity: f32,
        is_warm: bool,
        is_large: bool,
    ) -> Self {
        let place_settings = StructurePlaceSettings::new()
            .set_rotation(rotation)
            .set_mirror(Mirror::None);
        let bounding_box = template.get_bounding_box(&place_settings, position);
        Self {
            piece: StructurePiece::new(StructurePieceType::OceanTemple, bounding_box, 0),
            template,
            template_name,
            template_position: position,
            rotation,
            integrity,
            is_warm,
            is_large,
            height_adjusted: false,
        }
    }

    /// Vanilla `OceanRuinPiece.makeSettings`: `BlockRotProcessor(integrity)`,
    /// `BlockIgnoreProcessor.STRUCTURE_AND_AIR` and the capped (5) archaeology rule that turns
    /// sand (warm) / gravel (cold) into the suspicious variant with archaeology loot.
    fn processors(&self) -> Vec<StructureProcessor> {
        let (original, suspicious, loot_table) = if self.is_warm {
            (
                &Block::SAND,
                &Block::SUSPICIOUS_SAND,
                "minecraft:archaeology/ocean_ruin_warm",
            )
        } else {
            (
                &Block::GRAVEL,
                &Block::SUSPICIOUS_GRAVEL,
                "minecraft:archaeology/ocean_ruin_cold",
            )
        };
        vec![
            StructureProcessor::BlockRot {
                integrity: self.integrity,
                rottable_blocks: None,
            },
            StructureProcessor::BlockIgnore(vec![
                IgnoredBlock {
                    block_id: Block::STRUCTURE_BLOCK.id,
                    properties: None,
                },
                IgnoredBlock {
                    block_id: Block::AIR.id,
                    properties: None,
                },
            ]),
            StructureProcessor::Capped {
                limit: IntProvider::Constant(5),
                delegate: Box::new(StructureProcessor::Rule(vec![ProcessorRule {
                    position_predicate: PosRuleTest::AlwaysTrue,
                    input_predicate: RuleTest::BlockMatch(original.id),
                    location_predicate: RuleTest::AlwaysTrue,
                    output_state: suspicious.default_state,
                    block_entity_modifier: Some(BlockEntityModifier::AppendLoot {
                        loot_table: loot_table.to_string(),
                    }),
                }])),
            },
        ]
    }

    /// Implements `OceanRuinPieces.OceanRuinPiece.handleDataMarker`.
    /// Vanilla: `OceanRuinPieces.java:318-340`.
    fn handle_data_markers(
        &self,
        chunk: &mut ProtoChunk,
        chunk_box: &BlockBox,
        origin: pumpkin_util::math::vector3::Vector3<i32>,
        random: &mut RandomGenerator,
    ) {
        for block in &self.template.blocks {
            let palette = &self.template.palette[block.state as usize];
            if palette.name != "minecraft:structure_block" {
                continue;
            }
            let Some(marker) = block
                .nbt
                .as_ref()
                .and_then(|nbt| nbt.get_string("metadata"))
            else {
                continue;
            };
            let local = self.rotation.transform_pos(block.pos, self.template.size);
            let position = pumpkin_util::math::vector3::Vector3::new(
                origin.x + local.x,
                origin.y + local.y,
                origin.z + local.z,
            );
            if !chunk_box.contains_pos(&position) {
                continue;
            }

            if marker == "chest" {
                let mut props = ChestLikeProperties::default(&Block::CHEST);
                props.waterlogged =
                    chunk.get_block_state(&position).to_block_id() == Block::WATER.id;
                chunk.set_block_state(
                    position.x,
                    position.y,
                    position.z,
                    BlockState::from_id(props.to_state_id(&Block::CHEST)),
                );
                let mut nbt = NbtCompound::new();
                nbt.put_string("id", "minecraft:chest".to_string());
                nbt.put_int("x", position.x);
                nbt.put_int("y", position.y);
                nbt.put_int("z", position.z);
                nbt.put_string(
                    "LootTable",
                    if self.is_large {
                        "minecraft:chests/underwater_ruin_big"
                    } else {
                        "minecraft:chests/underwater_ruin_small"
                    }
                    .to_string(),
                );
                nbt.put_long("LootTableSeed", random.next_i64());
                chunk.add_block_entity(nbt);
            } else if marker == "drowned" {
                let mut nbt = NbtCompound::new();
                nbt.put_string("id", "minecraft:drowned".to_string());
                nbt.put(
                    "Pos",
                    NbtTag::List(vec![
                        (f64::from(position.x) + 0.5).into(),
                        f64::from(position.y).into(),
                        (f64::from(position.z) + 0.5).into(),
                    ]),
                );
                nbt.put("Rotation", NbtTag::List(vec![0.0f32.into(), 0.0f32.into()]));
                nbt.put_bool("PersistenceRequired", true);
                chunk.add_structure_entity(nbt);
                chunk.set_block_state(
                    position.x,
                    position.y,
                    position.z,
                    if position.y > chunk.sea_level() {
                        Block::AIR.default_state
                    } else {
                        Block::WATER.default_state
                    },
                );
            }
        }
    }

    /// Vanilla `OceanRuinPiece.postProcess` (`OceanRuinPieces.java:343-363`) up to the
    /// `super.postProcess` call: rests the piece on the ocean floor and sinks it if that floor
    /// is uneven.
    ///
    /// `floor_height` is the `OCEAN_FLOOR_WG` height of a column, and `is_open` tells whether a
    /// block is air, water or ice. Both must answer for the whole footprint of the piece.
    fn settle(
        &mut self,
        min_y: i32,
        floor_height: impl Fn(i32, i32) -> i32,
        is_open: impl Fn(&Vector3<i32>) -> bool,
    ) {
        if self.height_adjusted {
            return;
        }
        self.height_adjusted = true;

        let position = &mut self.template_position;
        position.y = floor_height(position.x, position.z);
        let size = self.template.size;
        let corner = StructureTemplate::transform_block_pos(
            Vector3::new(size.x - 1, 0, size.z - 1),
            Mirror::None,
            self.rotation,
            Vector3::new(0, 0, 0),
        ) + *position;
        position.y = Self::get_height(min_y, *position, corner, is_open);

        let place_settings = StructurePlaceSettings::new()
            .set_rotation(self.rotation)
            .set_mirror(Mirror::None);
        self.piece.bounding_box = self
            .template
            .get_bounding_box(&place_settings, self.template_position);
    }

    /// Vanilla `OceanRuinPiece.getHeight` (`OceanRuinPieces.java:365-397`).
    fn get_height(
        min_y: i32,
        pos: Vector3<i32>,
        corner: Vector3<i32>,
        is_open: impl Fn(&Vector3<i32>) -> bool,
    ) -> i32 {
        let mut lowest_floor = 512;
        let top_y = pos.y - 1;
        let mut area = 0;
        for x in pos.x.min(corner.x)..=pos.x.max(corner.x) {
            for z in pos.z.min(corner.z)..=pos.z.max(corner.z) {
                let mut floor_y = top_y;
                while floor_y > min_y + 1 && is_open(&Vector3::new(x, floor_y, z)) {
                    floor_y -= 1;
                }
                lowest_floor = lowest_floor.min(floor_y);
                if floor_y < top_y - 2 {
                    area += 1;
                }
            }
        }
        let width = (pos.x - corner.x).abs();
        if top_y - lowest_floor > 2 && area > width - 2 {
            lowest_floor + 1
        } else {
            pos.y
        }
    }
}

impl StructurePieceBase for OceanRuinPiece {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get_structure_piece(&self) -> &StructurePiece {
        &self.piece
    }

    fn get_structure_piece_mut(&mut self) -> &mut StructurePiece {
        &mut self.piece
    }

    fn translate(&mut self, x: i32, y: i32, z: i32) {
        self.piece.translate(x, y, z);
        self.template_position += Vector3::new(x, y, z);
    }

    fn adjust_to_terrain(&mut self, level: &dyn GenerationCache) {
        self.settle(
            i32::from(level.bottom_y()),
            |x, z| level.get_top_y(&HeightMap::OceanFloorWg, x, z),
            |pos| {
                let state = GenerationCache::get_block_state(level, pos);
                state.to_state().is_air()
                    || Block::from_state_id(state).has_tag(&tag::Block::MINECRAFT_ICE)
                    || level
                        .get_fluid_and_fluid_state(pos)
                        .0
                        .has_tag(&tag::Fluid::MINECRAFT_WATER)
            },
        );
    }

    /// Vanilla `TemplateStructurePiece.postProcess`: place the template, then handle the data
    /// markers. The height was settled by [`StructurePieceBase::adjust_to_terrain`].
    fn place(
        &mut self,
        chunk: &mut ProtoChunk,
        _block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        _seed: i64,
        chunk_box: &BlockBox,
    ) {
        // `place_template` rotates inside the template bounds, so anchoring it at the rotated
        // bounding-box minimum reproduces vanilla's pivot-zero transform + `templatePosition`.
        let origin = self.piece.bounding_box.min;
        let processors = self.processors();
        place_template(
            chunk,
            &self.template,
            origin,
            (0, 0),
            self.rotation,
            true, // skip air
            true, // apply waterlogging
            &processors,
            Some(chunk_box),
        );

        self.handle_data_markers(chunk, chunk_box, origin, random);
    }
}

#[cfg(test)]
mod tests {
    use super::{OceanRuinPiece, VANILLA_CLUSTER_PROBABILITY, VANILLA_LARGE_PROBABILITY};
    use crate::generation::structure::template::get_template;
    use pumpkin_data::{Rotation, structures::Structure};
    use pumpkin_util::math::vector3::Vector3;

    /// A ruin crossing a chunk border is placed once per chunk. Its height must come from its
    /// whole footprint and stay the same for every slice.
    #[test]
    fn ruin_crossing_a_chunk_border_has_one_height() {
        let name = "underwater_ruin/big_brick_1";
        let template = get_template(name).expect("vanilla template");
        assert!(
            template.size.x > 8,
            "the test needs a border-crossing piece"
        );
        let mut piece = OceanRuinPiece::new(
            template,
            name.to_string(),
            Vector3::new(8, 90, 0),
            Rotation::None,
            0.9,
            false,
            true,
        );
        // The sea floor is at 40 in chunk 0 and drops to 30 in chunk 1.
        let floor = |x: i32| if x < 16 { 40 } else { 30 };
        piece.settle(-64, |x, _| floor(x) + 1, |pos| pos.y > floor(pos.x));
        assert_eq!(piece.template_position, Vector3::new(8, 31, 0));
        assert_eq!(piece.piece.bounding_box.min.y, 31);

        // The next chunk sees the blocks the first one placed, and must not move the piece.
        piece.settle(-64, |_, _| 60, |_| false);
        assert_eq!(piece.template_position, Vector3::new(8, 31, 0));
    }

    /// Vanilla 26.2 `ocean_ruin_{cold,warm}.json`: `cluster_probability` 0.9,
    /// `large_probability` 0.3. The merge hard-coded a cluster chance of 0.7.
    #[test]
    fn ocean_ruin_probabilities_match_vanilla_data() {
        for structure in [Structure::OCEAN_RUIN_COLD, Structure::OCEAN_RUIN_WARM] {
            assert_eq!(structure.cluster_probability, Some(0.9));
            assert_eq!(structure.large_probability, Some(0.3));
        }
        assert_eq!(VANILLA_CLUSTER_PROBABILITY, 0.9);
        assert_eq!(VANILLA_LARGE_PROBABILITY, 0.3);
    }
}

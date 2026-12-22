use std::sync::Arc;

use pumpkin_data::{
    Block, BlockState,
    block_properties::{HorizontalFacing, OakStairsLikeProperties},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    BlockDirection, HeightMap,
    math::vector3::Vector3,
    math::{block_box::BlockBox, position::BlockPos},
    random::{
        RandomDeriverImpl, RandomGenerator, RandomImpl, hash_block_pos, legacy_rand::LegacyRand,
        xoroshiro128::Xoroshiro,
    },
};

use crate::{
    ProtoChunk,
    generation::{
        positions::chunk_pos::{start_block_x, start_block_z},
        structure::{
            piece::StructurePieceType,
            structures::{
                StructureGenerator, StructureGeneratorContext, StructurePiece, StructurePieceBase,
                StructurePiecesCollector, StructurePosition, get_lowest_y,
            },
        },
    },
};

const WIDTH: i32 = 21;
const HEIGHT: i32 = 15;
const DEPTH: i32 = 21;

pub struct DesertPyramidGenerator;

impl StructureGenerator for DesertPyramidGenerator {
    fn get_structure_position(
        &self,
        mut context: StructureGeneratorContext<'_>,
    ) -> Option<StructurePosition> {
        let x = start_block_x(context.chunk_x);
        let z = start_block_z(context.chunk_z);

        // Port of `SinglePieceStructure.findGenerationPoint`
        // (`net/minecraft/world/level/levelgen/structure/SinglePieceStructure.java:24-29`):
        // the structure is rejected when the lowest corner surface height of its
        // 21x21 footprint (`getLowestY`, see [`get_lowest_y`]) is below sea level. Like
        // vanilla, this runs before any random values are consumed.
        if let Some(sampler) = context.height_sampler.as_deref_mut()
            && get_lowest_y(sampler, x, z, WIDTH, DEPTH) < context.sea_level
        {
            return None;
        }

        let facing = BlockDirection::get_random_horizontal_direction(&mut context.random);

        let mut piece = StructurePiece::new(
            StructurePieceType::DesertTemple,
            BlockBox::create_box(x, 64, z, facing.get_axis(), WIDTH, HEIGHT, DEPTH),
            0,
        );
        piece.set_facing(Some(facing));

        let mut collector = StructurePiecesCollector::default();
        collector.add_piece(Box::new(DesertPyramidPiece {
            piece,
            height_adjusted: false,
            has_placed_chest: [false; 4],
            potential_suspicious_sand_world_positions: Vec::new(),
            random_collapsed_roof_pos: BlockPos::ZERO,
        }));

        Some(StructurePosition {
            start_pos: BlockPos::new(x + (WIDTH / 2), 64, z + (DEPTH / 2)),
            collector: Arc::new(collector.into()),
        })
    }
}

pub struct DesertPyramidPiece {
    piece: StructurePiece,
    height_adjusted: bool,
    has_placed_chest: [bool; 4],
    potential_suspicious_sand_world_positions: Vec<BlockPos>,
    random_collapsed_roof_pos: BlockPos,
}

impl DesertPyramidPiece {
    fn sandstone_stairs(facing: HorizontalFacing) -> &'static BlockState {
        let mut props = OakStairsLikeProperties::default(&Block::SANDSTONE_STAIRS);
        props.facing = facing;
        BlockState::from_id(props.to_state_id(&Block::SANDSTONE_STAIRS))
    }

    fn adjust_height(&mut self, chunk: &ProtoChunk, random: &mut RandomGenerator) -> bool {
        if self.height_adjusted {
            return true;
        }

        let ground_offset = -(random.next_bounded_i32(3));
        let bb = self.piece.bounding_box;
        let mut lowest = i32::MAX;

        for z in bb.min.z..=bb.max.z {
            for x in bb.min.x..=bb.max.x {
                let y = chunk.get_top_y(&HeightMap::MotionBlockingNoLeaves, x, z);
                lowest = lowest.min(y);
            }
        }

        if lowest == i32::MAX {
            return false;
        }

        let shift_y = lowest - self.piece.bounding_box.min.y + ground_offset;
        self.piece.bounding_box.move_pos(0, shift_y, 0);
        self.height_adjusted = true;
        true
    }

    /// Vanilla `DesertPyramidPiece.placeSand` records every sand position for the structure's
    /// archaeology pass (`DesertPyramidPiece.java:390-393`).
    fn place_sand(&mut self, chunk: &mut ProtoChunk, bb: &BlockBox, x: i32, y: i32, z: i32) {
        self.potential_suspicious_sand_world_positions.push({
            let world_pos = self.piece.offset_pos(x, y, z);
            BlockPos::new(world_pos.x, world_pos.y, world_pos.z)
        });
        self.piece
            .add_block(chunk, Block::SAND.default_state, x, y, z, bb);
    }

    #[expect(clippy::too_many_arguments)]
    fn place_sand_box(
        &mut self,
        chunk: &mut ProtoChunk,
        bb: &BlockBox,
        x0: i32,
        y0: i32,
        z0: i32,
        x1: i32,
        y1: i32,
        z1: i32,
    ) {
        for y in y0..=y1 {
            for x in x0..=x1 {
                for z in z0..=z1 {
                    self.place_sand(chunk, bb, x, y, z);
                }
            }
        }
    }

    fn place_collapsed_roof_piece(
        &self,
        chunk: &mut ProtoChunk,
        bb: &BlockBox,
        random: &mut RandomGenerator,
        x: i32,
        y: i32,
        z: i32,
    ) {
        let state = if random.next_f32() < 0.33 {
            Block::SANDSTONE.default_state
        } else {
            Block::SAND.default_state
        };

        self.piece.add_block(chunk, state, x, y, z, bb);
    }

    #[expect(clippy::too_many_arguments)]
    fn place_collapsed_roof(
        &mut self,
        chunk: &mut ProtoChunk,
        bb: &BlockBox,
        random: &mut RandomGenerator,
        seed: i64,
        x0: i32,
        y0: i32,
        z0: i32,
        x1: i32,
        z1: i32,
    ) {
        for x in x0..=x1 {
            for z in z0..=z1 {
                self.place_collapsed_roof_piece(chunk, bb, random, x, y0, z);
            }
        }
        // Vanilla seeds this from the world seed through a legacy (LCG) positional random
        // anchored at the roof's first corner, not through the Xoroshiro world random.
        let origin = self.piece.offset_pos(x0, y0, z0);
        let mut roof_random = vanilla_positional_random(seed, origin);
        let roof_x = roof_random.next_inbetween_i32(x0, x1);
        let roof_z = roof_random.next_inbetween_i32(z0, z1);
        let roof_pos = self.piece.offset_pos(roof_x, y0, roof_z);
        self.random_collapsed_roof_pos = BlockPos::new(roof_pos.x, roof_pos.y, roof_pos.z);
    }

    fn try_place_chest(
        &mut self,
        chunk: &mut ProtoChunk,
        bb: &BlockBox,
        index: usize,
        x: i32,
        y: i32,
        z: i32,
    ) {
        if self.has_placed_chest[index] {
            return;
        }

        let world_pos = self.piece.offset_pos(x, y, z);
        if !bb.contains_pos(&world_pos) {
            return;
        }

        self.piece
            .add_block(chunk, Block::CHEST.default_state, x, y, z, bb);

        let mut nbt = NbtCompound::new();
        nbt.put_int("x", world_pos.x);
        nbt.put_int("y", world_pos.y);
        nbt.put_int("z", world_pos.z);
        nbt.put_string("id", "minecraft:chest".to_string());
        nbt.put_string("LootTable", "minecraft:chests/desert_pyramid".to_string());

        let mut random =
            LegacyRand::from_seed(hash_block_pos(world_pos.x, world_pos.y, world_pos.z) as u64);
        nbt.put_long("LootTableSeed", random.next_i64());

        chunk.add_block_entity(nbt);
        self.has_placed_chest[index] = true;
    }

    fn add_cellar(
        &mut self,
        chunk: &mut ProtoChunk,
        bb: &BlockBox,
        random: &mut RandomGenerator,
        seed: i64,
    ) {
        self.add_cellar_stairs(chunk, bb, random);
        self.add_cellar_room(chunk, bb, random, seed);
    }

    fn add_cellar_stairs(
        &self,
        chunk: &mut ProtoChunk,
        bb: &BlockBox,
        random: &mut RandomGenerator,
    ) {
        let west_stairs = Self::sandstone_stairs(HorizontalFacing::West);
        self.piece.add_block(chunk, west_stairs, 13, -1, 17, bb);
        self.piece.add_block(chunk, west_stairs, 14, -2, 17, bb);
        self.piece.add_block(chunk, west_stairs, 15, -3, 17, bb);

        let sand = Block::SAND.default_state;
        let sandstone = Block::SANDSTONE.default_state;
        let (x, y, z) = (16, -4, 13);
        let variant = random.next_bool();

        self.piece.add_block(chunk, sand, x - 4, y + 4, z + 4, bb);
        self.piece.add_block(chunk, sand, x - 3, y + 4, z + 4, bb);
        self.piece.add_block(chunk, sand, x - 2, y + 4, z + 4, bb);
        self.piece.add_block(chunk, sand, x - 1, y + 4, z + 4, bb);
        self.piece.add_block(chunk, sand, x, y + 4, z + 4, bb);
        self.piece.add_block(chunk, sand, x - 2, y + 3, z + 4, bb);
        self.piece.add_block(
            chunk,
            if variant { sand } else { sandstone },
            x - 1,
            y + 3,
            z + 4,
            bb,
        );
        self.piece.add_block(
            chunk,
            if variant { sandstone } else { sand },
            x,
            y + 3,
            z + 4,
            bb,
        );
        self.piece.add_block(chunk, sand, x - 1, y + 2, z + 4, bb);
        self.piece.add_block(chunk, sandstone, x, y + 2, z + 4, bb);
        self.piece.add_block(chunk, sand, x, y + 1, z + 4, bb);
    }

    #[expect(clippy::too_many_lines)]
    fn add_cellar_room(
        &mut self,
        chunk: &mut ProtoChunk,
        bb: &BlockBox,
        random: &mut RandomGenerator,
        seed: i64,
    ) {
        let (x, y, z) = (16, -4, 13);
        let cut = Block::CUT_SANDSTONE.default_state;
        let chiseled = Block::CHISELED_SANDSTONE.default_state;
        let orange = Block::ORANGE_TERRACOTTA.default_state;
        let blue = Block::BLUE_TERRACOTTA.default_state;
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            y + 1,
            z - 3,
            x - 3,
            y + 1,
            z + 2,
            cut,
            cut,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x + 3,
            y + 1,
            z - 3,
            x + 3,
            y + 1,
            z + 2,
            cut,
            cut,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            y + 1,
            z - 3,
            x + 3,
            y + 1,
            z - 2,
            cut,
            cut,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            y + 1,
            z + 3,
            x + 3,
            y + 1,
            z + 3,
            cut,
            cut,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            y + 2,
            z - 3,
            x - 3,
            y + 2,
            z + 2,
            chiseled,
            chiseled,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x + 3,
            y + 2,
            z - 3,
            x + 3,
            y + 2,
            z + 2,
            chiseled,
            chiseled,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            y + 2,
            z - 3,
            x + 3,
            y + 2,
            z - 2,
            chiseled,
            chiseled,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            y + 2,
            z + 3,
            x + 3,
            y + 2,
            z + 3,
            chiseled,
            chiseled,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            -1,
            z - 3,
            x - 3,
            -1,
            z + 2,
            cut,
            cut,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x + 3,
            -1,
            z - 3,
            x + 3,
            -1,
            z + 2,
            cut,
            cut,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            -1,
            z - 3,
            x + 3,
            -1,
            z - 2,
            cut,
            cut,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            true,
            x - 3,
            -1,
            z + 3,
            x + 3,
            -1,
            z + 3,
            cut,
            cut,
        );

        self.place_sand_box(chunk, bb, x - 2, y + 1, z - 2, x + 2, y + 3, z + 2);
        self.place_collapsed_roof(chunk, bb, random, seed, x - 2, y + 4, z - 2, x + 2, z + 2);
        self.piece.add_block(chunk, blue, x, y, z, bb);
        self.piece.add_block(chunk, orange, x + 1, y, z - 1, bb);
        self.piece.add_block(chunk, orange, x + 1, y, z + 1, bb);
        self.piece.add_block(chunk, orange, x - 1, y, z - 1, bb);
        self.piece.add_block(chunk, orange, x - 1, y, z + 1, bb);
        self.piece.add_block(chunk, orange, x + 2, y, z, bb);
        self.piece.add_block(chunk, orange, x - 2, y, z, bb);
        self.piece.add_block(chunk, orange, x, y, z + 2, bb);
        self.piece.add_block(chunk, orange, x, y, z - 2, bb);

        self.piece.add_block(chunk, orange, x + 3, y, z, bb);
        self.place_sand(chunk, bb, x + 3, y + 1, z);
        self.place_sand(chunk, bb, x + 3, y + 2, z);
        self.piece.add_block(chunk, cut, x + 4, y + 1, z, bb);
        self.piece.add_block(chunk, chiseled, x + 4, y + 2, z, bb);

        self.piece.add_block(chunk, orange, x - 3, y, z, bb);
        self.place_sand(chunk, bb, x - 3, y + 1, z);
        self.place_sand(chunk, bb, x - 3, y + 2, z);
        self.piece.add_block(chunk, cut, x - 4, y + 1, z, bb);
        self.piece.add_block(chunk, chiseled, x - 4, y + 2, z, bb);

        self.piece.add_block(chunk, orange, x, y, z + 3, bb);
        self.place_sand(chunk, bb, x, y + 1, z + 3);
        self.place_sand(chunk, bb, x, y + 2, z + 3);

        self.piece.add_block(chunk, orange, x, y, z - 3, bb);
        self.place_sand(chunk, bb, x, y + 1, z - 3);
        self.place_sand(chunk, bb, x, y + 2, z - 3);
        self.piece.add_block(chunk, cut, x, y + 1, z - 4, bb);
        self.piece.add_block(chunk, chiseled, x, -2, z - 4, bb);
    }

    /// Vanilla `DesertPyramidStructure.afterPlace`: the collapsed-roof position always becomes
    /// suspicious sand, then the de-duplicated candidates are shuffled with a random derived
    /// only from the world seed and the structure's bounding-box centre. The first
    /// `min(unique.size(), nextInt(5, 8))` become suspicious sand and the rest are reset to
    /// plain sand.
    ///
    /// Every chunk the pyramid covers runs this with the same inputs, so all chunks agree on
    /// one structure-wide selection. The chunk decorator random is deliberately not used
    /// (vanilla's `afterPlace` ignores the random it is given).
    fn place_suspicious_sand(&self, chunk: &mut ProtoChunk, bb: &BlockBox, seed: i64) {
        Self::place_suspicious_sand_at(chunk, bb, self.random_collapsed_roof_pos);

        // Single-piece structure: the piece box is `pieces.calculateBoundingBox()`.
        let center = block_box_center(&self.piece.bounding_box);
        let (selected, rest) = select_suspicious_sand(
            seed,
            center,
            &self.potential_suspicious_sand_world_positions,
        );
        for pos in selected {
            Self::place_suspicious_sand_at(chunk, bb, pos);
        }
        for pos in rest {
            if bb.contains_pos(&pos.0) {
                chunk.set_block_state(pos.0.x, pos.0.y, pos.0.z, Block::SAND.default_state);
            }
        }
    }

    /// Vanilla `DesertPyramidStructure.placeSuspiciousSand`: suspicious sand with the
    /// `archaeology/desert_pyramid` loot table seeded by `pos.asLong()`.
    fn place_suspicious_sand_at(chunk: &mut ProtoChunk, bb: &BlockBox, pos: BlockPos) {
        if !bb.contains_pos(&pos.0) {
            return;
        }
        chunk.set_block_state(
            pos.0.x,
            pos.0.y,
            pos.0.z,
            Block::SUSPICIOUS_SAND.default_state,
        );
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", "minecraft:brushable_block".to_string());
        nbt.put_int("x", pos.0.x);
        nbt.put_int("y", pos.0.y);
        nbt.put_int("z", pos.0.z);
        nbt.put_string(
            "LootTable",
            "minecraft:archaeology/desert_pyramid".to_string(),
        );
        nbt.put_long("LootTableSeed", pos.as_long());
        chunk.add_block_entity(nbt);
    }

    /// Returns the sand positions collected for the structure archaeology pass
    /// (consumed by [`Self::place_suspicious_sand`]).
    ///
    /// Vanilla `DesertPyramidPiece.getPotentialSuspiciousSandWorldPositions` returns this list
    /// (`DesertPyramidPiece.java:428-430`).
    #[must_use]
    pub fn get_potential_suspicious_sand_world_positions(&self) -> &[BlockPos] {
        &self.potential_suspicious_sand_world_positions
    }

    /// Returns the positional-random collapsed-roof sand position (always turned into
    /// suspicious sand by [`Self::place_suspicious_sand`]).
    ///
    /// Vanilla `DesertPyramidPiece.getRandomCollapsedRoofPos` returns this position
    /// (`DesertPyramidPiece.java:432-434`).
    #[must_use]
    pub const fn get_random_collapsed_roof_pos(&self) -> BlockPos {
        self.random_collapsed_roof_pos
    }
}

impl StructurePieceBase for DesertPyramidPiece {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn get_structure_piece(&self) -> &StructurePiece {
        &self.piece
    }

    fn get_structure_piece_mut(&mut self) -> &mut StructurePiece {
        &mut self.piece
    }

    #[expect(clippy::too_many_lines)]
    fn place(
        &mut self,
        chunk: &mut ProtoChunk,
        _block_registry: &dyn crate::world::WorldPortalExt,
        random: &mut RandomGenerator,
        seed: i64,
        chunk_box: &BlockBox,
    ) {
        if !self.adjust_height(chunk, random) {
            return;
        }
        // `place_sand` records every candidate regardless of chunk clipping, so each call
        // rebuilds the full list; clearing keeps it from growing once per covered chunk.
        self.potential_suspicious_sand_world_positions.clear();

        let origin = self.piece.bounding_box.min;
        let mut level_random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(seed as u64));
        let splitter = level_random.next_splitter();
        let mut level_random = splitter.split_pos(origin.x, origin.y, origin.z);

        let bb = chunk_box;
        let ss = Block::SANDSTONE.default_state;
        let air = Block::AIR.default_state;
        let cut = Block::CUT_SANDSTONE.default_state;
        let chiseled = Block::CHISELED_SANDSTONE.default_state;
        let orange = Block::ORANGE_TERRACOTTA.default_state;
        let blue = Block::BLUE_TERRACOTTA.default_state;
        let slab = Block::SANDSTONE_SLAB.default_state;

        let north_stairs = Self::sandstone_stairs(HorizontalFacing::North);
        let south_stairs = Self::sandstone_stairs(HorizontalFacing::South);
        let east_stairs = Self::sandstone_stairs(HorizontalFacing::East);
        let west_stairs = Self::sandstone_stairs(HorizontalFacing::West);

        self.piece
            .fill_with_outline(chunk, bb, false, 0, -4, 0, WIDTH - 1, 0, DEPTH - 1, ss, ss);

        for pos in 1..=9 {
            self.piece.fill_with_outline(
                chunk,
                bb,
                false,
                pos,
                pos,
                pos,
                WIDTH - 1 - pos,
                pos,
                DEPTH - 1 - pos,
                ss,
                ss,
            );
            self.piece.fill_with_outline(
                chunk,
                bb,
                false,
                pos + 1,
                pos,
                pos + 1,
                WIDTH - 2 - pos,
                pos,
                DEPTH - 2 - pos,
                air,
                air,
            );
        }

        for x in 0..WIDTH {
            for z in 0..DEPTH {
                self.piece.fill_downwards(chunk, ss, x, -5, z, bb);
            }
        }

        self.piece
            .fill_with_outline(chunk, bb, false, 0, 0, 0, 4, 9, 4, ss, air);
        self.piece
            .fill_with_outline(chunk, bb, false, 1, 10, 1, 3, 10, 3, ss, ss);
        self.piece.add_block(chunk, north_stairs, 2, 10, 0, bb);
        self.piece.add_block(chunk, south_stairs, 2, 10, 4, bb);
        self.piece.add_block(chunk, east_stairs, 0, 10, 2, bb);
        self.piece.add_block(chunk, west_stairs, 4, 10, 2, bb);

        self.piece
            .fill_with_outline(chunk, bb, false, WIDTH - 5, 0, 0, WIDTH - 1, 9, 4, ss, air);
        self.piece
            .fill_with_outline(chunk, bb, false, WIDTH - 4, 10, 1, WIDTH - 2, 10, 3, ss, ss);
        self.piece
            .add_block(chunk, north_stairs, WIDTH - 3, 10, 0, bb);
        self.piece
            .add_block(chunk, south_stairs, WIDTH - 3, 10, 4, bb);
        self.piece
            .add_block(chunk, east_stairs, WIDTH - 5, 10, 2, bb);
        self.piece
            .add_block(chunk, west_stairs, WIDTH - 1, 10, 2, bb);

        self.piece
            .fill_with_outline(chunk, bb, false, 8, 0, 0, 12, 4, 4, ss, air);
        self.piece
            .fill_with_outline(chunk, bb, false, 9, 1, 0, 11, 3, 4, air, air);
        self.piece.add_block(chunk, cut, 9, 1, 1, bb);
        self.piece.add_block(chunk, cut, 9, 2, 1, bb);
        self.piece.add_block(chunk, cut, 9, 3, 1, bb);
        self.piece.add_block(chunk, cut, 10, 3, 1, bb);
        self.piece.add_block(chunk, cut, 11, 3, 1, bb);
        self.piece.add_block(chunk, cut, 11, 2, 1, bb);
        self.piece.add_block(chunk, cut, 11, 1, 1, bb);

        self.piece
            .fill_with_outline(chunk, bb, false, 4, 1, 1, 8, 3, 3, ss, air);
        self.piece
            .fill_with_outline(chunk, bb, false, 4, 1, 2, 8, 2, 2, air, air);
        self.piece
            .fill_with_outline(chunk, bb, false, 12, 1, 1, 16, 3, 3, ss, air);
        self.piece
            .fill_with_outline(chunk, bb, false, 12, 1, 2, 16, 2, 2, air, air);

        self.piece
            .fill_with_outline(chunk, bb, false, 5, 4, 5, WIDTH - 6, 4, DEPTH - 6, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, 9, 4, 9, 11, 4, 11, air, air);

        self.piece
            .fill_with_outline(chunk, bb, false, 8, 1, 8, 8, 3, 8, cut, cut);
        self.piece
            .fill_with_outline(chunk, bb, false, 12, 1, 8, 12, 3, 8, cut, cut);
        self.piece
            .fill_with_outline(chunk, bb, false, 8, 1, 12, 8, 3, 12, cut, cut);
        self.piece
            .fill_with_outline(chunk, bb, false, 12, 1, 12, 12, 3, 12, cut, cut);

        self.piece
            .fill_with_outline(chunk, bb, false, 1, 1, 5, 4, 4, 11, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, WIDTH - 5, 1, 5, WIDTH - 2, 4, 11, ss, ss);

        self.piece
            .fill_with_outline(chunk, bb, false, 6, 7, 9, 6, 7, 11, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, WIDTH - 7, 7, 9, WIDTH - 7, 7, 11, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, 5, 5, 9, 5, 7, 11, cut, cut);
        self.piece.fill_with_outline(
            chunk,
            bb,
            false,
            WIDTH - 6,
            5,
            9,
            WIDTH - 6,
            7,
            11,
            cut,
            cut,
        );

        self.piece.add_block(chunk, air, 5, 5, 10, bb);
        self.piece.add_block(chunk, air, 5, 6, 10, bb);
        self.piece.add_block(chunk, air, 6, 6, 10, bb);
        self.piece.add_block(chunk, air, WIDTH - 6, 5, 10, bb);
        self.piece.add_block(chunk, air, WIDTH - 6, 6, 10, bb);
        self.piece.add_block(chunk, air, WIDTH - 7, 6, 10, bb);

        self.piece
            .fill_with_outline(chunk, bb, false, 2, 4, 4, 2, 6, 4, air, air);
        self.piece
            .fill_with_outline(chunk, bb, false, WIDTH - 3, 4, 4, WIDTH - 3, 6, 4, air, air);
        self.piece.add_block(chunk, north_stairs, 2, 4, 5, bb);
        self.piece.add_block(chunk, north_stairs, 2, 3, 4, bb);
        self.piece
            .add_block(chunk, north_stairs, WIDTH - 3, 4, 5, bb);
        self.piece
            .add_block(chunk, north_stairs, WIDTH - 3, 3, 4, bb);

        self.piece
            .fill_with_outline(chunk, bb, false, 1, 1, 3, 2, 2, 3, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, WIDTH - 3, 1, 3, WIDTH - 2, 2, 3, ss, ss);
        self.piece.add_block(chunk, ss, 1, 1, 2, bb);
        self.piece.add_block(chunk, ss, WIDTH - 2, 1, 2, bb);
        self.piece.add_block(chunk, slab, 1, 2, 2, bb);
        self.piece.add_block(chunk, slab, WIDTH - 2, 2, 2, bb);
        self.piece.add_block(chunk, west_stairs, 2, 1, 2, bb);
        self.piece
            .add_block(chunk, east_stairs, WIDTH - 3, 1, 2, bb);

        self.piece
            .fill_with_outline(chunk, bb, false, 4, 3, 5, 4, 3, 17, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, WIDTH - 5, 3, 5, WIDTH - 5, 3, 17, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, 3, 1, 5, 4, 2, 16, air, air);
        self.piece.fill_with_outline(
            chunk,
            bb,
            false,
            WIDTH - 6,
            1,
            5,
            WIDTH - 5,
            2,
            16,
            air,
            air,
        );

        for z in (5..=17).step_by(2) {
            self.piece.add_block(chunk, cut, 4, 1, z, bb);
            self.piece.add_block(chunk, chiseled, 4, 2, z, bb);
            self.piece.add_block(chunk, cut, WIDTH - 5, 1, z, bb);
            self.piece.add_block(chunk, chiseled, WIDTH - 5, 2, z, bb);
        }

        self.piece.add_block(chunk, orange, 10, 0, 7, bb);
        self.piece.add_block(chunk, orange, 10, 0, 8, bb);
        self.piece.add_block(chunk, orange, 9, 0, 9, bb);
        self.piece.add_block(chunk, orange, 11, 0, 9, bb);
        self.piece.add_block(chunk, orange, 8, 0, 10, bb);
        self.piece.add_block(chunk, orange, 12, 0, 10, bb);
        self.piece.add_block(chunk, orange, 7, 0, 10, bb);
        self.piece.add_block(chunk, orange, 13, 0, 10, bb);
        self.piece.add_block(chunk, orange, 9, 0, 11, bb);
        self.piece.add_block(chunk, orange, 11, 0, 11, bb);
        self.piece.add_block(chunk, orange, 10, 0, 12, bb);
        self.piece.add_block(chunk, orange, 10, 0, 13, bb);
        self.piece.add_block(chunk, blue, 10, 0, 10, bb);

        for x in [0, WIDTH - 1] {
            self.piece.add_block(chunk, cut, x, 2, 1, bb);
            self.piece.add_block(chunk, orange, x, 2, 2, bb);
            self.piece.add_block(chunk, cut, x, 2, 3, bb);
            self.piece.add_block(chunk, cut, x, 3, 1, bb);
            self.piece.add_block(chunk, orange, x, 3, 2, bb);
            self.piece.add_block(chunk, cut, x, 3, 3, bb);
            self.piece.add_block(chunk, orange, x, 4, 1, bb);
            self.piece.add_block(chunk, chiseled, x, 4, 2, bb);
            self.piece.add_block(chunk, orange, x, 4, 3, bb);
            self.piece.add_block(chunk, cut, x, 5, 1, bb);
            self.piece.add_block(chunk, orange, x, 5, 2, bb);
            self.piece.add_block(chunk, cut, x, 5, 3, bb);
            self.piece.add_block(chunk, orange, x, 6, 1, bb);
            self.piece.add_block(chunk, chiseled, x, 6, 2, bb);
            self.piece.add_block(chunk, orange, x, 6, 3, bb);
            self.piece.add_block(chunk, orange, x, 7, 1, bb);
            self.piece.add_block(chunk, orange, x, 7, 2, bb);
            self.piece.add_block(chunk, orange, x, 7, 3, bb);
            self.piece.add_block(chunk, cut, x, 8, 1, bb);
            self.piece.add_block(chunk, cut, x, 8, 2, bb);
            self.piece.add_block(chunk, cut, x, 8, 3, bb);
        }

        for x in [2, WIDTH - 3] {
            self.piece.add_block(chunk, cut, x - 1, 2, 0, bb);
            self.piece.add_block(chunk, orange, x, 2, 0, bb);
            self.piece.add_block(chunk, cut, x + 1, 2, 0, bb);
            self.piece.add_block(chunk, cut, x - 1, 3, 0, bb);
            self.piece.add_block(chunk, orange, x, 3, 0, bb);
            self.piece.add_block(chunk, cut, x + 1, 3, 0, bb);
            self.piece.add_block(chunk, orange, x - 1, 4, 0, bb);
            self.piece.add_block(chunk, chiseled, x, 4, 0, bb);
            self.piece.add_block(chunk, orange, x + 1, 4, 0, bb);
            self.piece.add_block(chunk, cut, x - 1, 5, 0, bb);
            self.piece.add_block(chunk, orange, x, 5, 0, bb);
            self.piece.add_block(chunk, cut, x + 1, 5, 0, bb);
            self.piece.add_block(chunk, orange, x - 1, 6, 0, bb);
            self.piece.add_block(chunk, chiseled, x, 6, 0, bb);
            self.piece.add_block(chunk, orange, x + 1, 6, 0, bb);
            self.piece.add_block(chunk, orange, x - 1, 7, 0, bb);
            self.piece.add_block(chunk, orange, x, 7, 0, bb);
            self.piece.add_block(chunk, orange, x + 1, 7, 0, bb);
            self.piece.add_block(chunk, cut, x - 1, 8, 0, bb);
            self.piece.add_block(chunk, cut, x, 8, 0, bb);
            self.piece.add_block(chunk, cut, x + 1, 8, 0, bb);
        }

        self.piece
            .fill_with_outline(chunk, bb, false, 8, 4, 0, 12, 6, 0, cut, cut);
        self.piece.add_block(chunk, air, 8, 6, 0, bb);
        self.piece.add_block(chunk, air, 12, 6, 0, bb);
        self.piece.add_block(chunk, orange, 9, 5, 0, bb);
        self.piece.add_block(chunk, chiseled, 10, 5, 0, bb);
        self.piece.add_block(chunk, orange, 11, 5, 0, bb);

        self.piece
            .fill_with_outline(chunk, bb, false, 8, -14, 8, 12, -11, 12, cut, cut);
        self.piece
            .fill_with_outline(chunk, bb, false, 8, -10, 8, 12, -10, 12, chiseled, chiseled);
        self.piece
            .fill_with_outline(chunk, bb, false, 8, -9, 8, 12, -9, 12, cut, cut);
        self.piece
            .fill_with_outline(chunk, bb, false, 8, -8, 8, 12, -1, 12, ss, ss);
        self.piece
            .fill_with_outline(chunk, bb, false, 9, -11, 9, 11, -1, 11, air, air);
        self.piece.add_block(
            chunk,
            Block::STONE_PRESSURE_PLATE.default_state,
            10,
            -11,
            10,
            bb,
        );
        self.piece.fill_with_outline(
            chunk,
            bb,
            false,
            9,
            -13,
            9,
            11,
            -13,
            11,
            Block::TNT.default_state,
            air,
        );

        self.piece.add_block(chunk, air, 8, -11, 10, bb);
        self.piece.add_block(chunk, air, 8, -10, 10, bb);
        self.piece.add_block(chunk, chiseled, 7, -10, 10, bb);
        self.piece.add_block(chunk, cut, 7, -11, 10, bb);
        self.piece.add_block(chunk, air, 12, -11, 10, bb);
        self.piece.add_block(chunk, air, 12, -10, 10, bb);
        self.piece.add_block(chunk, chiseled, 13, -10, 10, bb);
        self.piece.add_block(chunk, cut, 13, -11, 10, bb);
        self.piece.add_block(chunk, air, 10, -11, 8, bb);
        self.piece.add_block(chunk, air, 10, -10, 8, bb);
        self.piece.add_block(chunk, chiseled, 10, -10, 7, bb);
        self.piece.add_block(chunk, cut, 10, -11, 7, bb);
        self.piece.add_block(chunk, air, 10, -11, 12, bb);
        self.piece.add_block(chunk, air, 10, -10, 12, bb);
        self.piece.add_block(chunk, chiseled, 10, -10, 13, bb);
        self.piece.add_block(chunk, cut, 10, -11, 13, bb);

        for (index, x, z) in [(0, 10, 12), (1, 8, 10), (2, 10, 8), (3, 12, 10)] {
            self.try_place_chest(chunk, bb, index, x, -11, z);
        }

        self.add_cellar(chunk, bb, &mut level_random, seed);

        // This structure has exactly one piece, so the structure-level archaeology pass
        // (`DesertPyramidStructure.afterPlace`, run after the pieces are placed) can run here.
        // It is seeded from the world seed only and leaves the chunk random untouched.
        self.place_suspicious_sand(chunk, bb, seed);
    }
}

/// `RandomSource.createThreadLocalInstance(seed).forkPositional().at(pos)`: a single-threaded
/// legacy (LCG) random whose positional factory is seeded with its first `nextLong()`, and
/// `at` XORs that with `Mth.getSeed(pos)`.
fn vanilla_positional_random(seed: i64, pos: Vector3<i32>) -> RandomGenerator {
    let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(seed as u64));
    random.next_splitter().split_pos(pos.x, pos.y, pos.z)
}

/// `BoundingBox.getCenter`: `min + (max - min + 1) / 2` on each axis.
const fn block_box_center(bb: &BlockBox) -> Vector3<i32> {
    Vector3::new(
        bb.min.x + (bb.max.x - bb.min.x + 1) / 2,
        bb.min.y + (bb.max.y - bb.min.y + 1) / 2,
        bb.min.z + (bb.max.z - bb.min.z + 1) / 2,
    )
}

/// Structure-wide suspicious-sand selection of `DesertPyramidStructure.afterPlace`.
///
/// Returns `(suspicious, plain)`: the candidates are de-duplicated in `Vec3i.compareTo`
/// order (y, then z, then x, as `SortedArraySet` does), shuffled with `Util.shuffle` using
/// the positional random at `center`, and the first `min(unique, nextInt(5, 8))` are chosen.
/// The result depends only on `seed`, `center` and the candidate set.
fn select_suspicious_sand(
    seed: i64,
    center: Vector3<i32>,
    candidates: &[BlockPos],
) -> (Vec<BlockPos>, Vec<BlockPos>) {
    let mut unique = candidates.to_vec();
    unique.sort_unstable_by_key(|p| (p.0.y, p.0.z, p.0.x));
    unique.dedup();

    let mut random = vanilla_positional_random(seed, center);
    // `Util.shuffle(List, RandomSource)`
    for i in (2..=unique.len()).rev() {
        let j = random.next_bounded_i32(i as i32) as usize;
        unique.swap(i - 1, j);
    }
    // `RandomSource.nextInt(5, 8)` is `5 + nextInt(3)`.
    let count = (unique.len() as i32).min(5 + random.next_bounded_i32(3)) as usize;
    let rest = unique.split_off(count);
    (unique, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::get_world_gen;
    use crate::world::WorldPortalExt;
    use pumpkin_data::BlockStateId;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::world_seed::Seed;

    // Golden values below come from an independent reference built on `java.util.Random`
    // (the same LCG and seed scrambling as vanilla's `SingleThreadedRandomSource` and
    // `LegacyRandomSource`):
    //   positional(seed, p) = new Random(Mth.getSeed(p) ^ new Random(seed).nextLong())
    //   roof:      r = positional(seed, (98, 70, -42)); x = r.nextInt(5) + 14; z = r.nextInt(5) + 11
    //   selection: candidates x 100..=104, y 60..=62, z -40..=-36 in (y, z, x) order,
    //              p = positional(seed, (106, 69, -38)); `Util.shuffle(list, p)`;
    //              n = min(size, 5 + p.nextInt(3)); first n entries.

    fn candidate_box() -> Vec<BlockPos> {
        let mut out = Vec::new();
        for y in 60..=62 {
            for z in -40..=-36 {
                for x in 100..=104 {
                    out.push(BlockPos::new(x, y, z));
                }
            }
        }
        out
    }

    fn positions(list: &[(i32, i32, i32)]) -> Vec<BlockPos> {
        list.iter()
            .map(|&(x, y, z)| BlockPos::new(x, y, z))
            .collect()
    }

    #[test]
    fn collapsed_roof_random_matches_vanilla_legacy_positional() {
        for (seed, expected) in [(12345i64, (14, 13)), (-7_349_816_127, (16, 14))] {
            let mut r = vanilla_positional_random(seed, Vector3::new(98, 70, -42));
            let x = r.next_inbetween_i32(14, 18);
            let z = r.next_inbetween_i32(11, 15);
            assert_eq!((x, z), expected, "seed {seed}");
        }
    }

    #[test]
    fn suspicious_sand_selection_matches_vanilla() {
        let center = Vector3::new(106, 69, -38);
        let (selected, rest) = select_suspicious_sand(12345, center, &candidate_box());
        assert_eq!(
            selected,
            positions(&[
                (102, 62, -40),
                (103, 60, -36),
                (100, 60, -39),
                (100, 61, -36),
                (104, 61, -40),
                (102, 61, -40),
                (103, 62, -39),
            ])
        );
        assert_eq!(selected.len() + rest.len(), 75);

        let (selected, _) = select_suspicious_sand(-7_349_816_127, center, &candidate_box());
        assert_eq!(
            selected,
            positions(&[
                (103, 61, -40),
                (103, 60, -36),
                (103, 61, -39),
                (102, 61, -38),
                (100, 61, -39),
            ])
        );
    }

    /// Vanilla de-duplicates through a `SortedArraySet`, so the input order and repeated
    /// entries (the piece re-records its sand on every chunk placement) must not matter.
    #[test]
    fn suspicious_sand_selection_ignores_order_and_duplicates() {
        let center = Vector3::new(106, 69, -38);
        let sorted = candidate_box();
        let expected = select_suspicious_sand(12345, center, &sorted);

        let mut messy: Vec<BlockPos> = sorted.iter().rev().copied().collect();
        messy.extend(sorted.iter().step_by(3).copied());
        messy.extend(sorted.iter().copied());
        assert_eq!(select_suspicious_sand(12345, center, &messy), expected);

        // Fewer unique candidates than the roll: all of them are chosen.
        let few = &sorted[..3];
        let (selected, rest) = select_suspicious_sand(12345, center, &[few, few].concat());
        assert_eq!(selected.len(), 3);
        assert_eq!(rest, Vec::<BlockPos>::new());
    }

    struct TestRegistry;
    impl WorldPortalExt for TestRegistry {
        fn can_place_at(
            &self,
            _block: &Block,
            _state: &BlockState,
            _accessor: &dyn crate::world::BlockAccessor,
            _pos: &BlockPos,
        ) -> bool {
            true
        }
        fn mirror(
            &self,
            block: &Block,
            state_id: BlockStateId,
            mirror: pumpkin_data::Mirror,
        ) -> &'static BlockState {
            block.mirror(state_id, mirror)
        }
        fn rotate(
            &self,
            block: &Block,
            state_id: BlockStateId,
            rotation: pumpkin_data::Rotation,
        ) -> &'static BlockState {
            block.rotate(state_id, rotation)
        }
        fn spawn_mobs_for_chunk_generation(
            &self,
            _cache: &mut dyn crate::generation::proto_chunk::GenerationCache,
            _biome: &'static pumpkin_data::chunk::Biome,
            _chunk_x: i32,
            _chunk_z: i32,
        ) {
        }
    }

    /// A pyramid spanning four chunks, each placed with a different decorator random, must
    /// end up with one structure-wide selection: the collapsed-roof block plus 5-7 of the
    /// candidates, exactly as `DesertPyramidStructure.afterPlace` picks them. Before the fix
    /// each chunk shuffled and counted with its own random, so the union disagreed with any
    /// single selection.
    #[test]
    fn suspicious_sand_is_one_selection_across_chunks() {
        let seed = 12345i64;
        let world_gen = get_world_gen(
            Seed(seed as u64),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );

        let facing = BlockDirection::North;
        let mut piece = StructurePiece::new(
            StructurePieceType::DesertTemple,
            BlockBox::create_box(8, 64, 8, facing.get_axis(), WIDTH, HEIGHT, DEPTH),
            0,
        );
        piece.set_facing(Some(facing));
        let mut pyramid = DesertPyramidPiece {
            piece,
            height_adjusted: true,
            has_placed_chest: [false; 4],
            potential_suspicious_sand_world_positions: Vec::new(),
            random_collapsed_roof_pos: BlockPos::ZERO,
        };
        let bounds = pyramid.piece.bounding_box;

        let mut found = Vec::new();
        for (i, (cx, cz)) in [(0, 0), (1, 0), (0, 1), (1, 1)].into_iter().enumerate() {
            let mut chunk = ProtoChunk::new(cx, cz, &world_gen);
            let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(1000 + i as u64));
            let (x0, z0) = (start_block_x(cx), start_block_z(cz));
            let chunk_box =
                BlockBox::new(x0, chunk.bottom_y() as i32, z0, x0 + 15, i32::MAX, z0 + 15);
            pyramid.place(&mut chunk, &TestRegistry, &mut random, seed, &chunk_box);

            // The cellar (`addCellar`) reaches below the piece's bounding box.
            for y in (bounds.min.y - 20)..=bounds.max.y {
                for z in z0.max(bounds.min.z)..=(z0 + 15).min(bounds.max.z) {
                    for x in x0.max(bounds.min.x)..=(x0 + 15).min(bounds.max.x) {
                        let state = chunk.get_block_state(&Vector3::new(x, y, z));
                        if state == Block::SUSPICIOUS_SAND.default_state.id {
                            found.push(BlockPos::new(x, y, z));
                        }
                    }
                }
            }
        }
        found.sort_unstable_by_key(|p| (p.0.y, p.0.z, p.0.x));

        let center = block_box_center(&bounds);
        let (selected, _) = select_suspicious_sand(
            seed,
            center,
            pyramid.get_potential_suspicious_sand_world_positions(),
        );
        assert!((5..=7).contains(&selected.len()), "{selected:?}");
        let mut expected = selected;
        expected.push(pyramid.get_random_collapsed_roof_pos());
        expected.sort_unstable_by_key(|p| (p.0.y, p.0.z, p.0.x));
        expected.dedup();
        assert_eq!(found, expected);
    }
}

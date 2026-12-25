use pumpkin_data::{Block, BlockId, BlockState, block_properties::blocks_movement};
use pumpkin_util::math::floor_div;
use rustc_hash::FxHashMap;
use std::ops::ControlFlow;

use crate::generation::{
    biome_coords,
    generator::VanillaGenerator,
    noise::{
        ChunkNoiseGenerator,
        aquifer_sampler::FluidLevel,
        router::surface_height_sampler::{
            SurfaceHeightEstimateSampler, SurfaceHeightSamplerBuilderOptions,
        },
    },
    proto_chunk::StandardChunkFluidLevelSampler,
};

use super::structures::HeightSampler;

pub struct NoiseHeightSampler<'a> {
    generator: &'a VanillaGenerator,
    preliminary: SurfaceHeightEstimateSampler<'a>,
    heights: FxHashMap<(i32, i32), i32>,
    ocean_floor_heights: FxHashMap<(i32, i32), i32>,
    columns: FxHashMap<(i32, i32), Vec<&'static BlockState>>,
}

impl<'a> NoiseHeightSampler<'a> {
    pub fn new(generator: &'a VanillaGenerator, start_x: i32, start_z: i32) -> Self {
        let shape = &generator.settings.shape;
        let horizontal_biome_end = biome_coords::from_block(16) as usize;
        let preliminary = SurfaceHeightEstimateSampler::generate(
            &generator.base_router.surface_estimator,
            &SurfaceHeightSamplerBuilderOptions::new(
                biome_coords::from_block(start_x),
                biome_coords::from_block(start_z),
                horizontal_biome_end,
                i32::from(shape.min_y),
                i32::from(shape.max_y()),
                shape.vertical_cell_block_count() as usize,
            ),
        );
        Self {
            generator,
            preliminary,
            heights: FxHashMap::default(),
            ocean_floor_heights: FxHashMap::default(),
            columns: FxHashMap::default(),
        }
    }

    /// Vanilla `NoiseBasedChunkGenerator.iterateNoiseColumn`: visits the blocks of the column
    /// from top to bottom until `visit` breaks, and returns the value it broke with.
    fn iterate_column<R>(
        &mut self,
        x: i32,
        z: i32,
        mut visit: impl FnMut(i32, &'static BlockState) -> ControlFlow<R>,
    ) -> Option<R> {
        let settings = self.generator.settings;
        let shape = &settings.shape;
        let horizontal = i32::from(shape.horizontal_cell_block_count());
        let vertical = i32::from(shape.vertical_cell_block_count());
        let start_x = floor_div(x, horizontal) * horizontal;
        let start_z = floor_div(z, horizontal) * horizontal;
        let local_x = x.rem_euclid(horizontal);
        let local_z = z.rem_euclid(horizontal);
        let fluid_sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );
        let mut noise = ChunkNoiseGenerator::new(
            &self.generator.base_router.noise,
            &self.generator.random_config,
            1,
            start_x,
            start_z,
            shape,
            fluid_sampler,
            settings.aquifers_enabled,
            false,
            Vec::new(),
            Vec::new(),
            None,
        );

        noise.sample_start_density();
        noise.sample_end_density(0);
        let minimum_cell_y = floor_div(i32::from(noise.min_y()), vertical);
        let cell_count = i32::from(noise.height()) / vertical;
        for cell_y in (0..cell_count).rev() {
            noise.on_sampled_cell_corners(0, cell_y, 0);
            let sample_start_y = (minimum_cell_y + cell_y) * vertical;
            for local_y in (0..vertical).rev() {
                noise.interpolate_y(f64::from(local_y) / f64::from(vertical));
                noise.interpolate_x(f64::from(local_x) / f64::from(horizontal));
                noise.interpolate_z(f64::from(local_z) / f64::from(horizontal));
                let state = noise
                    .sample_block_state(
                        &self.generator.random_config.ore_random_deriver,
                        start_x,
                        sample_start_y,
                        start_z,
                        local_x,
                        local_y,
                        local_z,
                        &mut self.preliminary,
                    )
                    .unwrap_or(self.generator.default_block);
                if let ControlFlow::Break(result) = visit(sample_start_y + local_y, state) {
                    return Some(result);
                }
            }
        }

        None
    }

    fn sample_column(&mut self, x: i32, z: i32, ocean_floor: bool) -> i32 {
        self.iterate_column(x, z, |y, state| {
            let occupied = if ocean_floor {
                blocks_movement(state, BlockId::from_state_id(state.id))
            } else {
                !state.is_air()
            };
            if occupied {
                ControlFlow::Break(y + 1)
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap_or_else(|| i32::from(self.generator.settings.shape.min_y))
    }

    /// Vanilla `NoiseBasedChunkGenerator.getBaseColumn`: every block of the column, bottom first.
    fn base_column(&mut self, x: i32, z: i32) -> Vec<&'static BlockState> {
        let mut blocks = Vec::with_capacity(usize::from(self.generator.settings.shape.height));
        let _: Option<()> = self.iterate_column(x, z, |_, state| {
            blocks.push(state);
            ControlFlow::Continue(())
        });
        blocks.reverse();
        blocks
    }
}

impl HeightSampler for NoiseHeightSampler<'_> {
    fn estimate_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        let key = (block_x, block_z);
        if let Some(height) = self.heights.get(&key) {
            return *height;
        }
        let height = self.sample_column(block_x, block_z, false);
        self.heights.insert(key, height);
        height
    }

    fn estimate_ocean_floor_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        let key = (block_x, block_z);
        if let Some(height) = self.ocean_floor_heights.get(&key) {
            return *height;
        }
        // Vanilla's structure helper asks for the highest occupied block, while
        // heightmaps store the first free block above it.
        let height = self.sample_column(block_x, block_z, true) - 1;
        self.ocean_floor_heights.insert(key, height);
        height
    }

    fn sample_column_block(
        &mut self,
        block_x: i32,
        block_z: i32,
        y: i32,
    ) -> Option<&'static BlockState> {
        let key = (block_x, block_z);
        if !self.columns.contains_key(&key) {
            let column = self.base_column(block_x, block_z);
            self.columns.insert(key, column);
        }
        // Vanilla `NoiseColumn.getBlock` is air outside the column.
        let index = usize::try_from(y - i32::from(self.generator.settings.shape.min_y)).ok();
        let state = index.and_then(|index| self.columns.get(&key)?.get(index).copied());
        Some(state.unwrap_or(Block::AIR.default_state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::generator::GeneratorInit;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::world_seed::Seed;

    /// Reference columns from the real vanilla 26.2 classes: a throwaway Java program on the
    /// `server-26.2.jar` classpath called `NoiseBasedChunkGenerator.getBaseColumn` for seed 42
    /// with the nether settings. Each entry is the first y of a run and its block.
    #[test]
    fn nether_base_columns_match_vanilla() {
        type Column = (i32, i32, &'static [(i32, &'static Block)]);
        let expected: [Column; 3] = [
            (
                0,
                0,
                &[
                    (-1, &Block::AIR),
                    (0, &Block::NETHERRACK),
                    (24, &Block::LAVA),
                    (32, &Block::AIR),
                    (49, &Block::NETHERRACK),
                    (128, &Block::AIR),
                ],
            ),
            (
                37,
                -91,
                &[
                    (-1, &Block::AIR),
                    (0, &Block::NETHERRACK),
                    (31, &Block::LAVA),
                    (32, &Block::AIR),
                    (44, &Block::NETHERRACK),
                    (70, &Block::AIR),
                    (75, &Block::NETHERRACK),
                    (99, &Block::AIR),
                    (105, &Block::NETHERRACK),
                    (128, &Block::AIR),
                ],
            ),
            (
                500,
                500,
                &[
                    (-1, &Block::AIR),
                    (0, &Block::NETHERRACK),
                    (22, &Block::LAVA),
                    (32, &Block::AIR),
                    (46, &Block::NETHERRACK),
                    (49, &Block::AIR),
                    (107, &Block::NETHERRACK),
                    (128, &Block::AIR),
                ],
            ),
        ];

        let generator = VanillaGenerator::new(Seed(42), Dimension::THE_NETHER);
        for (x, z, runs) in expected {
            let mut sampler = NoiseHeightSampler::new(&generator, x & !15, z & !15);
            let mut actual: Vec<(i32, &str)> = Vec::new();
            for y in -1..=129 {
                let state = sampler.sample_column_block(x, z, y).unwrap();
                let name = Block::from_state_id(state.id).name;
                if actual.last().is_none_or(|(_, last)| *last != name) {
                    actual.push((y, name));
                }
            }
            let runs: Vec<_> = runs.iter().map(|(y, block)| (*y, block.name)).collect();
            assert_eq!(actual, runs, "column {x}, {z}");
        }
    }
}

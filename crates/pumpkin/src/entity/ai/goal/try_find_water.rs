use std::sync::atomic::Ordering;

use pumpkin_data::tag::{self, Taggable};
use pumpkin_util::math::position::{BlockPos, BlockPosIterator};
use pumpkin_util::math::vector3::Vector3;

use super::{Controls, Goal};
use crate::entity::mob::Mob;
use crate::world::World;

/// `TryFindWaterGoal.java`: a stranded, grounded mob heads back to the nearest water block.
///
/// Searches a small box around itself (`Mth.floor(x-2)..=Mth.floor(x+2)`,
/// `Mth.floor(y-2)..=blockY`, `Mth.floor(z-2)..=Mth.floor(z+2)`) in `BlockPos.betweenClosed`
/// order, first match wins, no distance comparison.
pub struct TryFindWaterGoal;

impl Default for TryFindWaterGoal {
    fn default() -> Self {
        Self
    }
}

impl TryFindWaterGoal {
    #[must_use]
    pub fn new() -> Box<Self> {
        Box::new(Self)
    }

    /// Vanilla `level.getFluidState(pos).is(FluidTags.WATER)`.
    pub fn is_water(world: &World, pos: &BlockPos) -> bool {
        let (fluid, _) = world.get_fluid_and_fluid_state(pos);
        fluid.has_tag(&tag::Fluid::MINECRAFT_WATER)
    }

    /// The inclusive search box of `TryFindWaterGoal.start` (`TryFindWaterGoal.java:24-31`).
    #[must_use]
    pub fn find_water_range(pos: Vector3<f64>) -> (BlockPos, BlockPos) {
        let min_x = (pos.x - 2.0).floor() as i32;
        let min_y = (pos.y - 2.0).floor() as i32;
        let min_z = (pos.z - 2.0).floor() as i32;
        let max_x = (pos.x + 2.0).floor() as i32;
        let max_y = pos.y.floor() as i32;
        let max_z = (pos.z + 2.0).floor() as i32;

        (
            BlockPos::new(min_x, min_y, min_z),
            BlockPos::new(max_x, max_y, max_z),
        )
    }
}

impl Goal for TryFindWaterGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let entity = mob.get_entity();
        if !entity.on_ground.load(Ordering::Relaxed) {
            return false;
        }
        let pos = entity.block_pos.load();
        let world = entity.world.load();
        !Self::is_water(&world, &pos)
    }

    fn start(&mut self, mob: &dyn Mob) {
        let entity = mob.get_entity();
        let world = entity.world.load();

        let (min_pos, max_pos) = Self::find_water_range(entity.pos.load());
        // `BlockPosIterator` walks x fastest, then y, then z, like `BlockPos.betweenClosed`.
        let water_pos = BlockPosIterator::new(
            min_pos.0.x,
            min_pos.0.y,
            min_pos.0.z,
            max_pos.0.x,
            max_pos.0.y,
            max_pos.0.z,
        )
        .find(|pos| Self::is_water(&world, pos));

        // Vanilla `this.mob.getMoveControl().setWantedPosition(x, y, z, 1.0)`
        // (`TryFindWaterGoal.java:39-41`), not a navigation path.
        if let Some(pos) = water_pos {
            mob.get_mob_entity()
                .move_control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_wanted_position(
                    f64::from(pos.0.x),
                    f64::from(pos.0.y),
                    f64::from(pos.0.z),
                    1.0,
                );
        }
    }

    /// Vanilla `TryFindWaterGoal` never calls `setFlags`, so it claims no control.
    fn controls(&self) -> Controls {
        Controls::empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_water_range_calculation() {
        let pos = Vector3::new(10.5, 64.0, -5.2);
        let (min, max) = TryFindWaterGoal::find_water_range(pos);

        assert_eq!(min.0.x, 8);
        assert_eq!(min.0.y, 62);
        assert_eq!(min.0.z, -8);

        assert_eq!(max.0.x, 12);
        assert_eq!(max.0.y, 64);
        assert_eq!(max.0.z, -4);
    }
}

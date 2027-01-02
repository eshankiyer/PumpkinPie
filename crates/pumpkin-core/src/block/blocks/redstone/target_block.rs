use std::sync::Arc;

use pumpkin_data::BlockDirection;
use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::{Axis, LightWeightedPressurePlateLikeProperties};
use pumpkin_data::entity::EntityType;
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockFlags;

use crate::block::{
    BlockBehaviour, BlockIsReplacing, EmitsRedstonePowerArgs, GetRedstonePowerArgs, OnPlaceArgs,
    OnProjectileHitArgs, OnScheduledTickArgs, PlacedArgs,
};
use crate::world::World;

/// The `target` block shares its state layout (a single `power` property) with the
/// weighted pressure plates, so the generated properties type is named after them.
type TargetProperties = LightWeightedPressurePlateLikeProperties;

#[pumpkin_block("minecraft:target")]
pub struct TargetBlock;

impl TargetBlock {
    /// Signal strength of a dead centre hit.
    pub const MAX_POWER: u8 = 15;
    /// Ticks a target stays powered after being hit by an arrow or a trident.
    pub const PERSISTENT_PROJECTILE_DELAY: u8 = 20;
    /// Ticks a target stays powered after being hit by any other projectile.
    pub const PROJECTILE_DELAY: u8 = 8;

    /// Applies the redstone power of a projectile hit and schedules the reset back to zero.
    ///
    /// Returns the signal strength the hit is worth. As in vanilla, the power is only
    /// applied when no reset is queued for this position yet, so a target that is already
    /// lit up keeps its original signal until the reset runs.
    pub fn trigger(
        world: &Arc<World>,
        position: &BlockPos,
        face: BlockDirection,
        hit_pos: Vector3<f64>,
        delay: u8,
    ) -> u8 {
        let power = Self::calculate_power(face, hit_pos);
        let (block, state_id) = world.get_block_and_state_id(position);
        if world.is_block_tick_scheduled(position, block) {
            return power;
        }

        let mut props = TargetProperties::from_state_id(state_id);
        props.power = power;
        world.set_block_state(position, props.to_state_id(block), BlockFlags::NOTIFY_ALL);
        world.schedule_block_tick(block, *position, delay, TickPriority::Normal);
        power
    }

    /// `TargetBlock.updateRedstoneOutput` (`TargetBlock.java:50-58`): an `AbstractArrow`
    /// (arrow, spectral arrow, trident) keeps the target lit for 20 ticks, every other
    /// projectile for 8.
    fn hit_delay(entity_type: &EntityType) -> u8 {
        if entity_type == &EntityType::ARROW
            || entity_type == &EntityType::SPECTRAL_ARROW
            || entity_type == &EntityType::TRIDENT
        {
            Self::PERSISTENT_PROJECTILE_DELAY
        } else {
            Self::PROJECTILE_DELAY
        }
    }

    /// The closer the hit is to the centre of the hit face, the stronger the signal.
    /// `offset` is the largest of the two in face distances from that centre, so the
    /// signal only reaches 15 on a dead centre hit.
    fn calculate_power(face: BlockDirection, hit_pos: Vector3<f64>) -> u8 {
        let x = (hit_pos.x - hit_pos.x.floor() - 0.5).abs();
        let y = (hit_pos.y - hit_pos.y.floor() - 0.5).abs();
        let z = (hit_pos.z - hit_pos.z.floor() - 0.5).abs();
        let offset = match face.to_axis() {
            Axis::X => y.max(z),
            Axis::Y => x.max(z),
            Axis::Z => x.max(y),
        };
        let power =
            (f64::from(Self::MAX_POWER) * ((0.5 - offset) / 0.5).clamp(0.0, 1.0)).ceil() as u8;
        power.max(1)
    }
}

impl BlockBehaviour for TargetBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        // Vanilla resets a carried-over nonzero OUTPUT_POWER when the block
        // identity at this position changes (TargetBlock.onPlace).
        let mut props = if let BlockIsReplacing::Itself(old_state_id) = args.replacing {
            TargetProperties::from_state_id(old_state_id)
        } else {
            TargetProperties::default(args.block)
        };
        props.power = 0;
        props.to_state_id(args.block)
    }

    /// Vanilla `TargetBlock.onProjectileHit` (`TargetBlock.java:42-48`), reached from
    /// `Projectile.onHitBlock` for every projectile, not just arrows and tridents.
    fn on_projectile_hit(&self, args: OnProjectileHitArgs<'_>) {
        let hit_pos = Vector3::new(
            f64::from(args.position.0.x),
            f64::from(args.position.0.y),
            f64::from(args.position.0.z),
        )
        .add(&args.hit.cursor_pos.to_f64());
        let delay = Self::hit_delay(args.projectile.get_entity().entity_type);
        let owner = crate::entity::projectile::projectile_owner_id(args.projectile);
        crate::entity::projectile::on_target_block_hit(
            args.world,
            args.position,
            *args.hit.face,
            hit_pos,
            owner,
            delay,
        );
    }

    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }

    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        TargetProperties::from_state_id(args.state.id).power
    }

    // Vanilla only overrides `getWeakRedstonePower` for the target block, so strong power
    // stays at the default of 0 and a target never powers the block it is next to.

    fn placed(&self, args: PlacedArgs<'_>) {
        // `TargetBlock.onPlace` (TargetBlock.java:107-113): a target that ARRIVES already lit
        // with no reset queued - pushed by a piston, written by /setblock, restored from a
        // structure - would emit its carried power forever, because nothing is left to run the
        // scheduled tick that clears it.
        if pumpkin_data::Block::from_state_id(args.old_state_id) == args.block {
            return;
        }
        let mut props = TargetProperties::from_state_id(args.state_id);
        if props.power > 0
            && !args
                .world
                .is_block_tick_scheduled(args.position, args.block)
        {
            props.power = 0;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let state = args.world.get_block_state(args.position);
        let mut props = TargetProperties::from_state_id(state.id);
        if props.power != 0 {
            props.power = 0;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_ALL,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TargetBlock;
    use pumpkin_data::BlockDirection;
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::math::vector3::Vector3;

    /// `entity instanceof AbstractArrow ? 20 : 8` (`TargetBlock.java:52`).
    #[test]
    fn hit_delay_matches_abstract_arrow_split() {
        for persistent in [
            &EntityType::ARROW,
            &EntityType::SPECTRAL_ARROW,
            &EntityType::TRIDENT,
        ] {
            assert_eq!(TargetBlock::hit_delay(persistent), 20);
        }
        for thrown in [
            &EntityType::SNOWBALL,
            &EntityType::EGG,
            &EntityType::SPLASH_POTION,
        ] {
            assert_eq!(TargetBlock::hit_delay(thrown), 8);
        }
    }

    /// `TargetBlock.getRedstoneStrength` (`TargetBlock.java:60-76`).
    #[test]
    fn power_follows_distance_from_face_centre() {
        // Dead centre of the top face.
        assert_eq!(
            TargetBlock::calculate_power(BlockDirection::Up, Vector3::new(3.5, 5.0, -2.5)),
            15
        );
        // Corner of the top face still yields the minimum of 1.
        assert_eq!(
            TargetBlock::calculate_power(BlockDirection::Up, Vector3::new(3.0, 5.0, -3.0)),
            1
        );
        // On the north face the axis distance (z) is ignored: x and y are centred.
        assert_eq!(
            TargetBlock::calculate_power(BlockDirection::North, Vector3::new(0.5, 0.5, 0.0)),
            15
        );
        // Halfway between centre and edge on x: ceil(15 * 0.5) = 8.
        assert_eq!(
            TargetBlock::calculate_power(BlockDirection::North, Vector3::new(0.75, 0.5, 0.0)),
            8
        );
    }
}

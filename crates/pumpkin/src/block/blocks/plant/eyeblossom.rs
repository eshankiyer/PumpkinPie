use std::sync::Arc;

use pumpkin_data::{
    Block, BlockId, BlockStateId,
    dimension::Dimension,
    effect::StatusEffect,
    entity::EntityType,
    particle::Particle,
    sound::{Sound, SoundCategory},
};
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::ser::NetworkWriteExt;
use pumpkin_util::{
    Difficulty,
    math::{position::BlockPos, vector3::Vector3},
};
use pumpkin_world::{tick::TickPriority, world::BlockFlags};
use rand::RngExt;

use crate::{
    block::{
        BlockBehaviour, BlockMetadata, CanPlaceAtArgs, GetStateForNeighborUpdateArgs,
        OnEntityCollisionArgs, OnScheduledTickArgs, RandomTickArgs, blocks::plant::PlantBlockBase,
    },
    world::World,
};

const EYEBLOSSOM_XZ_RANGE: i32 = 3;
const EYEBLOSSOM_Y_RANGE: i32 = 2;
/// `EyeblossomBlock.Type.OPEN` / `CLOSED` `particleColor` (`EyeblossomBlock.java:119-120`).
const EYEBLOSSOM_OPEN_COLOR: i32 = 16_545_810;
const EYEBLOSSOM_CLOSED_COLOR: i32 = 6_250_335;

/// The `minecraft:gameplay/eyeblossom_open` track of `data/minecraft/timeline/day.json`
/// (period 24000): a step keyframe that turns `true` at tick 12600 and `false` at tick 23401.
const EYEBLOSSOM_OPEN_START: i64 = 12_600;
const EYEBLOSSOM_OPEN_END: i64 = 23_401;

/// `EnvironmentAttributes.EYEBLOSSOM_OPEN` sampled from the overworld day timeline at
/// `time_of_day`.
fn is_eyeblossom_open_time(time_of_day: i64) -> bool {
    (EYEBLOSSOM_OPEN_START..EYEBLOSSOM_OPEN_END).contains(&time_of_day.rem_euclid(24_000))
}

/// Vanilla `EyeblossomBlock.Type.spawnTransformParticle`: a trail particle drifting from
/// the block's center to a random nearby point, over a random 0.5-1.5s lifetime.
fn spawn_transform_particle(world: &World, position: &BlockPos, color: i32) {
    let start = position.to_centered_f64();
    let mut rng = rand::rng();
    let lifetime = 0.5 + rng.random::<f64>();
    let velocity = Vector3::new(
        rng.random::<f64>() - 0.5,
        rng.random::<f64>() + 1.0,
        rng.random::<f64>() - 0.5,
    );
    let target = start + velocity * lifetime;
    let duration = (20.0 * lifetime) as i32;

    // `TrailParticleOption`: Vec3 target, int color, VarInt duration.
    let mut data = Vec::new();
    let _ = data.write_f64_be(target.x);
    let _ = data.write_f64_be(target.y);
    let _ = data.write_f64_be(target.z);
    let _ = data.write_i32_be(color);
    let _ = VarInt(duration).encode(&mut data);

    world.spawn_particle_with_data(
        start,
        Vector3::new(0.0, 0.0, 0.0),
        0.0,
        1,
        Particle::Trail,
        &data,
    );
}

pub struct EyeblossomBlock;

impl BlockMetadata for EyeblossomBlock {
    fn ids() -> Box<[BlockId]> {
        Box::new([BlockId::OPEN_EYEBLOSSOM, BlockId::CLOSED_EYEBLOSSOM])
    }
}

impl BlockBehaviour for EyeblossomBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        <Self as PlantBlockBase>::can_place_at(self, args.block_accessor, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        <Self as PlantBlockBase>::get_state_for_neighbor_update(
            self,
            args.world,
            args.position,
            args.state_id,
        )
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !<Self as PlantBlockBase>::can_place_at(self, args.world.as_ref(), args.position) {
            args.world
                .break_block(args.position, None, BlockFlags::empty());
            return;
        }

        let was_open = args.block == &Block::OPEN_EYEBLOSSOM;
        if try_changing_state(args.world, args.block, args.position) {
            let sound = if was_open {
                Sound::BlockEyeblossomClose
            } else {
                Sound::BlockEyeblossomOpen
            };
            args.world.play_sound(
                sound,
                SoundCategory::Blocks,
                &args.position.to_centered_f64(),
            );
        }
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let was_open = args.block == &Block::OPEN_EYEBLOSSOM;
        if try_changing_state(args.world, args.block, args.position) {
            let sound = if was_open {
                Sound::BlockEyeblossomCloseLong
            } else {
                Sound::BlockEyeblossomOpenLong
            };
            args.world.play_sound(
                sound,
                SoundCategory::Blocks,
                &args.position.to_centered_f64(),
            );
        }
    }

    fn on_entity_collision(&self, args: OnEntityCollisionArgs<'_>) {
        {
            if args.world.level_info.load().difficulty == Difficulty::Peaceful {
                return;
            }

            if args.entity.get_entity().entity_type == &EntityType::BEE
                && let Some(living_entity) = args.entity.get_living_entity()
            {
                let effect = pumpkin_data::potion::Effect {
                    effect_type: &StatusEffect::POISON,
                    duration: 25,
                    amplifier: 0,
                    ambient: false,
                    show_particles: true,
                    show_icon: true,
                    blend: true,
                };
                living_entity.add_effect(effect);
            }
        }
    }
}

impl PlantBlockBase for EyeblossomBlock {}

pub fn try_changing_state(world: &Arc<World>, current_block: &Block, pos: &BlockPos) -> bool {
    let is_open = current_block == &Block::OPEN_EYEBLOSSOM;
    let should_be_open = if world.dimension == Dimension::OVERWORLD
        || world.dimension == Dimension::OVERWORLD_CAVES
    {
        let time_of_day = world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .time_of_day;
        is_eyeblossom_open_time(time_of_day)
    } else {
        is_open
    };

    if should_be_open == is_open {
        return false;
    }

    let (new_block, new_color) = if is_open {
        (&Block::CLOSED_EYEBLOSSOM, EYEBLOSSOM_CLOSED_COLOR)
    } else {
        (&Block::OPEN_EYEBLOSSOM, EYEBLOSSOM_OPEN_COLOR)
    };

    world.set_block_state(pos, new_block.default_state.id, BlockFlags::NOTIFY_ALL);

    // `newType.spawnTransformParticle(level, pos, random)` uses the new type's colour.
    spawn_transform_particle(world, pos, new_color);

    let mut rng = rand::rng();
    for dx in -EYEBLOSSOM_XZ_RANGE..=EYEBLOSSOM_XZ_RANGE {
        for dy in -EYEBLOSSOM_Y_RANGE..=EYEBLOSSOM_Y_RANGE {
            for dz in -EYEBLOSSOM_XZ_RANGE..=EYEBLOSSOM_XZ_RANGE {
                if dx == 0 && dy == 0 && dz == 0 {
                    continue;
                }
                let nearby_pos = pos.offset(Vector3::new(dx, dy, dz));
                let nearby_block = world.get_block(&nearby_pos);
                if nearby_block == current_block {
                    let dist_sqr = (dx * dx + dy * dy + dz * dz) as f64;
                    let distance = dist_sqr.sqrt();
                    let min_delay = (distance * 5.0) as u8;
                    let max_delay = (distance * 10.0) as u8;
                    let delay = if min_delay >= max_delay {
                        min_delay
                    } else {
                        rng.random_range(min_delay..=max_delay)
                    };
                    world.schedule_block_tick(
                        current_block,
                        nearby_pos,
                        delay.max(1),
                        TickPriority::Normal,
                    );
                }
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eyeblossom_open_window_follows_day_timeline() {
        assert!(!is_eyeblossom_open_time(0));
        assert!(!is_eyeblossom_open_time(12_000));
        assert!(!is_eyeblossom_open_time(12_599));
        assert!(is_eyeblossom_open_time(12_600));
        assert!(is_eyeblossom_open_time(18_000));
        assert!(is_eyeblossom_open_time(23_400));
        assert!(!is_eyeblossom_open_time(23_401));
        assert!(!is_eyeblossom_open_time(23_999));
        // Later days wrap with the 24000-tick period.
        assert!(is_eyeblossom_open_time(24_000 * 5 + 13_000));
        assert!(!is_eyeblossom_open_time(24_000 * 5 + 1_000));
    }
}

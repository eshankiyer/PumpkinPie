use std::sync::Arc;

use crate::block::BlockBehaviour;
use crate::block::CanPlaceAtArgs;
use crate::block::GetStateForNeighborUpdateArgs;
use crate::block::OnLandedUponArgs;
use crate::block::OnPlaceArgs;
use crate::block::OnScheduledTickArgs;
use crate::block::PathComputationType;
use crate::block::RandomTickArgs;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};
use pumpkin_data::Block;
use pumpkin_data::BlockDirection;
use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::FarmlandLikeProperties;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::tag;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockDirection, BlockState, BlockStateId};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockAccessor;
use pumpkin_world::world::BlockFlags;
use rand::RngExt;

type FarmlandProperties = FarmlandLikeProperties;

/// `FarmlandBlock.MAX_MOISTURE`.
const MAX_MOISTURE: u8 = 7;

#[pumpkin_block("minecraft:farmland")]
pub struct FarmlandBlock;

impl BlockBehaviour for FarmlandBlock {
    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !can_place_at(args.world.as_ref(), args.position) {
            turn_to_dirt(args.world, args.position);
        }
    }

    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        let Some(living) = args.entity.get_living_entity() else {
            return;
        };
        let can_grief = args.entity.get_player().is_some()
            || args.world.level_info.load().game_rules.mob_griefing;
        let dimensions = living.entity.entity_dimension.load();
        if can_grief
            && dimensions.width * dimensions.width * dimensions.height > 0.512
            && rand::rng().random::<f32>() < args.fall_distance - 0.5
        {
            turn_to_dirt(args.world, args.position);
        }

        // `FarmlandBlock#fallOn` ends with `super.fallOn`, so normal fall damage still
        // applies whether or not the trample roll succeeded.
        living.handle_fall_damage(args.entity, args.fall_distance, 1.0);
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if !can_place_at(args.world, args.position) {
            return Block::DIRT.default_state.id;
        }
        args.block.default_state.id
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.direction == BlockDirection::Up && !can_place_at(args.world, args.position) {
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
        }
        args.state_id
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        can_place_at(args.block_accessor, args.position)
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let state_id = args.world.get_block_state_id(args.position);
        let mut props = FarmlandProperties::from_state_id(state_id);
        if is_water_nearby(args.world, args.position)
            || args.world.is_raining_at(&args.position.up())
        {
            if props.moisture < MAX_MOISTURE {
                let mut event = crate::plugin::block::moisture_change::MoistureChangeEvent {
                    block_pos: *args.position,
                    world: args.world.clone(),
                    new_moisture: i32::from(MAX_MOISTURE),
                    cancelled: false,
                };
                if let Some(server) = args.world.server.upgrade() {
                    server.plugin_manager.fire_blocking(&server, &mut event);
                }
                if !event.cancelled {
                    props.moisture = event.new_moisture.clamp(0, i32::from(MAX_MOISTURE)) as u8;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_LISTENERS,
                    );
                }
            }
        } else if props.moisture > 0 {
            let mut event = crate::plugin::block::moisture_change::MoistureChangeEvent {
                block_pos: *args.position,
                world: args.world.clone(),
                new_moisture: i32::from(props.moisture) - 1,
                cancelled: false,
            };
            if let Some(server) = args.world.server.upgrade() {
                server.plugin_manager.fire_blocking(&server, &mut event);
            }
            if !event.cancelled {
                props.moisture = event.new_moisture.clamp(0, i32::from(MAX_MOISTURE)) as u8;
                args.world.set_block_state(
                    args.position,
                    props.to_state_id(args.block),
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
        } else if !args
            .world
            .get_block(&args.position.up())
            .has_tag(&tag::Block::MINECRAFT_MAINTAINS_FARMLAND)
        {
            let mut event = crate::plugin::api::events::block::block_fade::BlockFadeEvent::new(
                *args.position,
                &Block::DIRT,
            );
            if let Some(server) = args.world.server.upgrade() {
                server.plugin_manager.fire_blocking(&server, &mut event);
            }
            if event.cancelled {
                return;
            }

            turn_to_dirt(args.world, args.position);
        }
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

/// `FarmlandBlock#turnToDirt`.
fn turn_to_dirt(world: &Arc<World>, block_pos: &BlockPos) {
    push_up_entities(world, block_pos);
    world.set_block_state(
        block_pos,
        Block::DIRT.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    emit_game_event(
        world,
        &GameEvent::BlockChange,
        block_pos.to_centered_f64(),
        &GameEventContext::none(),
    );
}

fn can_place_at(world: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
    let (block, state) = world.get_block_and_state(&block_pos.up());
    !state.is_solid() || block.has_tag(&tag::Block::MINECRAFT_MAINTAINS_FARMLAND)
}

/// Simplified port of vanilla's `Block.pushEntitiesUp`: teleports any entity
/// overlapping the 1x1x1 column at `block_pos` up by one block, rather than
/// vanilla's exact old-shape/new-shape collision diff.
fn push_up_entities(world: &Arc<World>, block_pos: &BlockPos) {
    let min = Vector3::new(
        f64::from(block_pos.0.x),
        f64::from(block_pos.0.y),
        f64::from(block_pos.0.z),
    );
    let max = Vector3::new(min.x + 1.0, min.y + 1.0, min.z + 1.0);
    let aabb = BoundingBox::new(min, max);
    for entity in world.get_entities_at_box(&aabb) {
        let entity = entity.get_entity();
        let pos = entity.pos.load();
        entity.pos.store(Vector3::new(pos.x, pos.y + 1.0, pos.z));
    }
}

/// Mirrors vanilla `FarmBlock#isNearWater`, which tests the *fluid* state of every
/// position in the box so that waterlogged blocks count as a water source too.
fn is_water_nearby(world: &Arc<World>, block_pos: &BlockPos) -> bool {
    for dx in -4..=4 {
        for dy in 0..=1 {
            for dz in -4..=4 {
                let check_pos = block_pos.offset(Vector3 {
                    x: dx,
                    y: dy,
                    z: dz,
                });
                if world
                    .get_fluid(&check_pos)
                    .has_tag(&tag::Fluid::MINECRAFT_WATER)
                {
                    return true;
                }
            }
        }
    }
    false
}

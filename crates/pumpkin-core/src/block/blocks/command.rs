use std::sync::{Arc, atomic::Ordering};

use super::redstone::block_receives_redstone_power;
use crate::block::entities::{BlockEntity, command_block::CommandBlockEntity};
use crate::entity::EntityBase;
use crate::{
    block::{
        BlockBehaviour, BlockMetadata, CanPlaceAtArgs, NormalUseArgs, OnNeighborUpdateArgs,
        OnPlaceArgs, OnScheduledTickArgs, PlacedArgs, registry::BlockActionResult,
    },
    server::Server,
    world::World,
};
use pumpkin_data::{
    Block, BlockId, BlockState, BlockStateId, FacingExt, Rotation,
    block_properties::CommandBlockLikeProperties,
};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::tick::TickPriority;
use tracing::warn;

pub struct CommandBlock;

impl CommandBlock {
    /// Mirrors vanilla `CommandBlock.setPoweredAndUpdate` (`CommandBlock.java:72-86`): only a
    /// power edge mutates the powered state, and a REDSTONE-mode rising edge records the
    /// condition and schedules execution one tick later. Chain and automatic blocks do not
    /// schedule themselves from the edge.
    fn update(
        world: &World,
        block: &Block,
        command_block: &CommandBlockEntity,
        pos: &BlockPos,
        powered: bool,
    ) {
        if command_block.powered.load(Ordering::Relaxed) == powered {
            return;
        }

        command_block.powered.store(powered, Ordering::Relaxed);
        if !powered
            || command_block.auto.load(Ordering::Relaxed)
            || block.id == Block::CHAIN_COMMAND_BLOCK.id
        {
            return;
        }

        command_block.mark_condition_met(world);
        world.schedule_block_tick(block, *pos, 1, TickPriority::Normal);
    }

    /// Port of `BaseCommandBlock.performCommand` (`BaseCommandBlock.java:89-130`). Returns
    /// `false` if the block already ran in this tick.
    fn execute(
        server: &Arc<Server>,
        world: &Arc<World>,
        block_entity: Arc<dyn BlockEntity>,
        command: &str,
    ) -> bool {
        let command_blocks_work = { world.level_info.load().game_rules.command_blocks_work };
        if !command_blocks_work {
            return true;
        }

        let Ok(command_entity) = Arc::downcast::<CommandBlockEntity>(block_entity) else {
            warn!("Failed to downcast block entity to CommandBlockEntity");
            return true;
        };
        let game_time = world.get_world_age();
        if command_entity.has_executed_at(game_time) {
            return false;
        }

        if command.is_empty() {
            command_entity.success_count.store(0, Ordering::Release);
        } else {
            let source = command_entity.counting_source(world.clone(), server);

            server
                .command_dispatcher
                .load()
                .handle_command(&source, command);
        }
        command_entity.record_execution(game_time);
        // `/data` replaces the block entity where vanilla loads into it, so a command that
        // changed its own block leaves another one behind.
        if let Some(current) = world.get_block_entity(&command_entity.position.load())
            && let Some(current) = current.as_any().downcast_ref::<CommandBlockEntity>()
            && !std::ptr::eq(current, &raw const *command_entity)
        {
            current.success_count.store(
                command_entity.success_count.load(Ordering::Acquire),
                Ordering::Release,
            );
            current.record_execution(game_time);
        }
        true
    }

    fn chain_execute(server: &Arc<Server>, world: &Arc<World>, start: BlockPos) {
        let limit = world
            .level_info
            .load()
            .game_rules
            .max_command_sequence_length
            .max(0);
        let mut i = limit;
        let mut pos = start;

        while i > 0 {
            let command_blocks_work = { world.level_info.load().game_rules.command_blocks_work };
            if !command_blocks_work {
                return;
            }
            let (block, state_id) = world.get_block_and_state_id(&pos);

            if block.id != Block::CHAIN_COMMAND_BLOCK.id {
                break;
            }
            let Some(block_entity) = world.get_block_entity(&pos) else {
                warn!("Missing command block entity");
                break;
            };

            let Some(command_entity) = block_entity.as_any().downcast_ref::<CommandBlockEntity>()
            else {
                warn!("Block entity at {} is not a command block", pos);
                break;
            };
            let powered = command_entity.powered.load(Ordering::Relaxed);
            let auto = command_entity.auto.load(Ordering::Relaxed);
            let props = CommandBlockLikeProperties::from_state_id(state_id);

            if powered || auto {
                if command_entity.mark_condition_met(world) {
                    let command = command_entity
                        .command
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let Some(entity) = world.get_block_entity(&pos) else {
                        warn!("Command block entity disappeared during execution");
                        break;
                    };
                    // A chain that leads back into itself ends at the first block that
                    // already ran in this tick (`CommandBlock.java:202-204`).
                    if !Self::execute(server, world, entity, &command) {
                        break;
                    }
                    world.update_comparators(&pos, block);
                } else if props.conditional {
                    command_entity.success_count.store(0, Ordering::Release);
                }
            }

            // `executeChain` follows each chain block's own FACING, so chains can turn
            // (`CommandBlock.java:214`).
            pos = pos.offset(props.facing.to_block_direction().to_offset());

            i -= 1;
            if i == 0 {
                warn!(
                    "Command Block chain tried to execute more than {} steps!",
                    limit
                );
            }
        }
    }
}

impl BlockMetadata for CommandBlock {
    fn ids() -> Box<[BlockId]> {
        [
            BlockId::COMMAND_BLOCK,
            BlockId::CHAIN_COMMAND_BLOCK,
            BlockId::REPEATING_COMMAND_BLOCK,
        ]
        .into()
    }
}

impl BlockBehaviour for CommandBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = CommandBlockLikeProperties::default(args.block);
        props.facing = args.player.get_entity().get_facing().opposite();
        props.to_state_id(args.block)
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        // `CommandBlock.useWithoutItem` requires `Player.canUseGameMasterBlocks`
        // (`CommandBlock.java:131-133`; `Player.java:1863-1865`).
        if !args.player.can_use_game_master_blocks() {
            return BlockActionResult::Pass;
        }
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return BlockActionResult::Pass;
        };
        let Some(command_entity) = block_entity.as_any().downcast_ref::<CommandBlockEntity>()
        else {
            return BlockActionResult::Pass;
        };
        // `ServerPlayer.openCommandBlock` sends the custom tag only to the interacting
        // player (`ServerPlayer.java:1408-1411`); a world update would leak it to trackers.
        args.player.open_command_block(command_entity);
        BlockActionResult::SuccessServer
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        let command_blocks_work = { args.world.level_info.load().game_rules.command_blocks_work };
        if !command_blocks_work {
            return;
        }
        if let Some(block_entity) = args.world.get_block_entity(args.position) {
            if block_entity.resource_location() != CommandBlockEntity::ID {
                return;
            }
            let Some(command_entity) = block_entity.as_any().downcast_ref::<CommandBlockEntity>()
            else {
                warn!("Block entity at {} is not a command block", args.position);
                return;
            };

            Self::update(
                args.world,
                args.block,
                command_entity,
                args.position,
                block_receives_redstone_power(args.world, args.position),
            );
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let command_blocks_work = { args.world.level_info.load().game_rules.command_blocks_work };
        if !command_blocks_work {
            return;
        }
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return;
        };
        if block_entity.resource_location() != CommandBlockEntity::ID {
            return;
        }

        let Some(command_entity) = block_entity.as_any().downcast_ref::<CommandBlockEntity>()
        else {
            warn!("Block entity at {} is not a command block", args.position);
            return;
        };
        let Some(server) = args.world.server.upgrade() else {
            return;
        };
        let props =
            CommandBlockLikeProperties::from_state_id(args.world.get_block_state_id(args.position));

        let block = args.world.get_block(args.position);
        let was_condition_met = command_entity.condition_met.load(Ordering::Acquire);
        if block == &Block::REPEATING_COMMAND_BLOCK {
            // Vanilla computes the next condition before using the condition captured
            // for this tick.
            command_entity.mark_condition_met(args.world);
        }

        // Chain command blocks execute only as part of a chain (`CommandBlock.java:97-116`).
        if block != &Block::CHAIN_COMMAND_BLOCK {
            if was_condition_met {
                let command = command_entity
                    .command
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                Self::execute(&server, args.world, block_entity.clone(), &command);
                Self::chain_execute(
                    &server,
                    args.world,
                    args.position
                        .offset(props.facing.to_block_direction().to_offset()),
                );
            } else if props.conditional {
                command_entity.success_count.store(0, Ordering::Release);
            }
        }

        let is_auto = command_entity.auto.load(Ordering::Relaxed);
        let can_run = command_entity.powered.load(Ordering::Relaxed) || is_auto;
        if block == &Block::REPEATING_COMMAND_BLOCK && can_run {
            args.world
                .schedule_block_tick(block, *args.position, 1, TickPriority::Normal);
        }
        args.world.update_comparators(args.position, block);
    }

    /// Vanilla `GameMasterBlockItem.getPlacementState` (GameMasterBlockItem.java:15-18): only
    /// blocks placement when a player IS present and cannot use game-master blocks -
    /// `player != null && !canUseGameMasterBlocks() ? null : super.getPlacementState(...)`, so a
    /// `None` player (a dispenser or other non-player placement) proceeds normally, matching
    /// `JigsawBlock::can_place_at`. `Player.canUseGameMasterBlocks` (Player.java:1863-1865)
    /// requires instabuild plus permission level 2.
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        let Some(player) = args.player else {
            return true;
        };

        player.can_use_game_master_blocks()
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let send_command_feedback = {
            let game_rules = &args.world.level_info.load().game_rules;
            game_rules.send_command_feedback
        };

        let entity = CommandBlockEntity::new(
            *args.position,
            send_command_feedback,
            args.block.id == Block::CHAIN_COMMAND_BLOCK.id,
        );
        args.world.add_block_entity(Arc::new(entity));
    }

    fn get_comparator_output(&self, args: crate::block::GetComparatorOutputArgs<'_>) -> Option<u8> {
        let entity = args.world.get_block_entity(args.position);

        entity.map_or_else(
            || {
                warn!("Command block is missing its corresponding block entity");
                None
            },
            |entity| {
                let command_block_entity: Option<&CommandBlockEntity> =
                    entity.as_any().downcast_ref();
                command_block_entity.map(|e| e.success_count.load(Ordering::Acquire) as u8)
            },
        )
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        let mut props = CommandBlockLikeProperties::from_state_id(state_id);
        props.facing = rotation
            .rotate(props.facing.to_block_direction())
            .to_facing();
        BlockState::from_id(props.to_state_id(block))
    }
}

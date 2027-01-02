use pumpkin_data::translation;
use pumpkin_data::{BlockState, BlockStateId};
use pumpkin_util::PermissionLvl;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;
use pumpkin_world::world::BlockFlags;

use crate::command::argument_builder::{
    ArgumentBuilder, RequiredArgumentBuilder, argument, command, literal,
};
use crate::command::argument_types::block::BlockArgumentType;
use crate::command::argument_types::block_predicate::{
    BlockPredicate, BlockPredicateArgumentType, BlockPredicateExt,
};
use crate::command::argument_types::coordinates::block_pos::BlockPosArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Fills all or parts of a region with a specific block.";
const PERMISSION: &str = "minecraft:command.fill";

const ERROR_AREA_TOO_LARGE: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_FILL_TOOBIG,
    translation::java::COMMANDS_FILL_TOOBIG,
);

const ERROR_FAILED: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_FILL_FAILED,
    translation::java::COMMANDS_FILL_FAILED,
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum FillMode {
    Replace,
    Outline,
    Hollow,
    Destroy,
    Keep,
}

#[derive(Clone, Copy)]
enum FilterMode {
    None,
    WithFilter,
    KeepAir,
}

/// `Block.UPDATE_CLIENTS | UPDATE_SKIP_BLOCK_ENTITY_SIDEEFFECTS` (`2 | 256`), the non-strict
/// placement flags of `FillCommand.fillBlocks`. A replaced container's contents are discarded,
/// not dropped; neighbours are notified afterwards through `updateNeighboursOnBlockSet`.
const FILL_PLACE_FLAGS: BlockFlags =
    BlockFlags::NOTIFY_LISTENERS.union(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK);

/// `2 | 816` for `strict`: additionally `UPDATE_KNOWN_SHAPE | UPDATE_SUPPRESS_DROPS |
/// UPDATE_SKIP_ON_PLACE`, so neither shape updates nor `onPlace` run.
const FILL_STRICT_PLACE_FLAGS: BlockFlags = FILL_PLACE_FLAGS
    .union(BlockFlags::FORCE_STATE)
    .union(BlockFlags::SKIP_DROPS)
    .union(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK);

/// The state `FillCommand.Mode`'s filter places at `pos`, or `None` to leave it untouched.
const fn state_for_mode(
    mode: FillMode,
    target_state_id: BlockStateId,
    is_edge: bool,
) -> Option<BlockStateId> {
    match mode {
        FillMode::Outline => {
            if is_edge {
                Some(target_state_id)
            } else {
                None
            }
        }
        FillMode::Hollow => {
            if is_edge {
                Some(target_state_id)
            } else {
                Some(BlockStateId::AIR)
            }
        }
        FillMode::Replace | FillMode::Destroy | FillMode::Keep => Some(target_state_id),
    }
}

/// Vanilla `FillCommand.fillBlocks`. Every position goes through `Level.setBlock` one at a
/// time, so block-entity removal, `onPlace` and `affectNeighborsAfterRemoval` behave as they do
/// for any other block change. No chunk lock is held while a block is broken or placed.
fn fill_blocks(
    source: &CommandSource,
    from: BlockPos,
    to: BlockPos,
    target_block: &'static BlockState,
    mode: FillMode,
    filter: Option<&BlockPredicate>,
    strict: bool,
) -> Result<i32, CommandSyntaxError> {
    let min_x = from.0.x.min(to.0.x);
    let min_y = from.0.y.min(to.0.y);
    let min_z = from.0.z.min(to.0.z);
    let max_x = from.0.x.max(to.0.x);
    let max_y = from.0.y.max(to.0.y);
    let max_z = from.0.z.max(to.0.z);

    let x_span = i64::from(max_x - min_x + 1);
    let y_span = i64::from(max_y - min_y + 1);
    let z_span = i64::from(max_z - min_z + 1);
    let area = x_span * y_span * z_span;

    let world = source.world().clone();
    let max_block_modifications = {
        let level_info = world.level_info.load();
        level_info.game_rules.max_block_modifications
    };

    if area > max_block_modifications {
        return Err(ERROR_AREA_TOO_LARGE.create_without_context(
            TextComponent::text(max_block_modifications.to_string()),
            TextComponent::text(area.to_string()),
        ));
    }

    // The block argument carries a full block state (`BlockStateArgument`), so place
    // exactly that state rather than the block's default.
    let target_state_id = target_block.id;
    let place_flags = if strict {
        FILL_STRICT_PLACE_FLAGS
    } else {
        FILL_PLACE_FLAGS
    };

    let mut count: i32 = 0;
    let mut update_positions: Vec<(BlockPos, BlockStateId)> = Vec::new();

    // `BlockPos.betweenClosed` walks x fastest, then y, then z.
    for z in min_z..=max_z {
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let pos = BlockPos(Vector3::new(x, y, z));
                let (old_block, old_state_id) = world.get_block_and_state_id(&pos);

                let passes_filter = match mode {
                    // `keep` is the `isEmptyBlock` filter.
                    FillMode::Keep => old_block.is_air(),
                    _ => filter.is_none_or(|f| f.test(&world, &pos)),
                };
                if !passes_filter {
                    continue;
                }

                // `Mode.DESTROY`'s affector is `level.destroyBlock(pos, true)`: the old block
                // drops its loot before the new state goes in.
                let affected = mode == FillMode::Destroy
                    && world
                        .break_block(&pos, None, BlockFlags::NOTIFY_ALL)
                        .is_some();

                let is_edge = x == min_x
                    || x == max_x
                    || y == min_y
                    || y == max_y
                    || z == min_z
                    || z == max_z;

                let placed = state_for_mode(mode, target_state_id, is_edge).is_some_and(|state| {
                    // `Level.setBlock` returns false when the state is unchanged.
                    world.set_block_state(&pos, state, place_flags) != state
                });

                if placed {
                    if !strict {
                        update_positions.push((pos, old_state_id));
                    }
                    count += 1;
                } else if affected {
                    count += 1;
                }
            }
        }
    }

    for (pos, old_state_id) in &update_positions {
        world.update_neighbors_on_block_set(pos, *old_state_id);
    }
    world.flush_block_updates();

    if count == 0 {
        return Err(ERROR_FAILED.create_without_context());
    }

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_FILL_SUCCESS,
            translation::java::COMMANDS_FILL_SUCCESS,
            [TextComponent::text(count.to_string())],
        ),
        true,
    );

    Ok(count)
}

struct FillExecutor {
    mode: FillMode,
    filter_mode: FilterMode,
    strict: bool,
}

impl CommandExecutor for FillExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let from = BlockPosArgumentType::get_loaded_block_pos(context, "from")?;
        let to = BlockPosArgumentType::get_loaded_block_pos(context, "to")?;
        let block = BlockArgumentType::get(context, "block")?;

        let filter = if matches!(self.filter_mode, FilterMode::WithFilter) {
            Some(BlockPredicateArgumentType::get(context, "filter")?)
        } else {
            None
        };

        fill_blocks(
            &context.source,
            from,
            to,
            block,
            self.mode,
            filter.as_ref(),
            self.strict,
        )
    }
}

fn wrap_with_mode(builder: RequiredArgumentBuilder, has_filter: bool) -> RequiredArgumentBuilder {
    let filter_mode = if has_filter {
        FilterMode::WithFilter
    } else {
        FilterMode::None
    };

    builder
        .executes(FillExecutor {
            mode: FillMode::Replace,
            filter_mode,
            strict: false,
        })
        .then(literal("outline").executes(FillExecutor {
            mode: FillMode::Outline,
            filter_mode,
            strict: false,
        }))
        .then(literal("hollow").executes(FillExecutor {
            mode: FillMode::Hollow,
            filter_mode,
            strict: false,
        }))
        .then(literal("destroy").executes(FillExecutor {
            mode: FillMode::Destroy,
            filter_mode,
            strict: false,
        }))
        .then(literal("strict").executes(FillExecutor {
            mode: FillMode::Replace,
            filter_mode,
            strict: true,
        }))
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let filter_arg = wrap_with_mode(argument("filter", BlockPredicateArgumentType), true);

    let replace_literal = literal("replace")
        .executes(FillExecutor {
            mode: FillMode::Replace,
            filter_mode: FilterMode::None,
            strict: false,
        })
        .then(filter_arg);

    let keep_literal = literal("keep").executes(FillExecutor {
        mode: FillMode::Keep,
        filter_mode: FilterMode::KeepAir,
        strict: false,
    });

    let block_arg = wrap_with_mode(argument("block", BlockArgumentType), false)
        .then(replace_literal)
        .then(keep_literal);

    dispatcher.register(
        command("fill", DESCRIPTION).requires(PERMISSION).then(
            argument("from", BlockPosArgumentType)
                .then(argument("to", BlockPosArgumentType).then(block_arg)),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::Block;

    #[test]
    fn mode_filter_matches_vanilla() {
        let stone = Block::STONE.default_state.id;
        for edge in [true, false] {
            assert_eq!(state_for_mode(FillMode::Replace, stone, edge), Some(stone));
            assert_eq!(state_for_mode(FillMode::Destroy, stone, edge), Some(stone));
            assert_eq!(state_for_mode(FillMode::Keep, stone, edge), Some(stone));
        }
        assert_eq!(state_for_mode(FillMode::Outline, stone, true), Some(stone));
        assert_eq!(state_for_mode(FillMode::Outline, stone, false), None);
        assert_eq!(state_for_mode(FillMode::Hollow, stone, true), Some(stone));
        assert_eq!(
            state_for_mode(FillMode::Hollow, stone, false),
            Some(BlockStateId::AIR)
        );
    }

    #[test]
    fn placement_flags_match_vanilla() {
        // 2 | 256: clients are told, neighbours are deferred, block entities lose contents.
        assert!(FILL_PLACE_FLAGS.contains(BlockFlags::NOTIFY_LISTENERS));
        assert!(FILL_PLACE_FLAGS.contains(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK));
        assert!(!FILL_PLACE_FLAGS.contains(BlockFlags::NOTIFY_NEIGHBORS));
        assert!(!FILL_PLACE_FLAGS.contains(BlockFlags::FORCE_STATE));
        assert!(!FILL_PLACE_FLAGS.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK));
        // 2 | 816 adds known-shape, suppress-drops and skip-on-place.
        assert!(FILL_STRICT_PLACE_FLAGS.contains(FILL_PLACE_FLAGS));
        assert!(FILL_STRICT_PLACE_FLAGS.contains(BlockFlags::FORCE_STATE));
        assert!(FILL_STRICT_PLACE_FLAGS.contains(BlockFlags::SKIP_DROPS));
        assert!(FILL_STRICT_PLACE_FLAGS.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK));
        assert!(!FILL_STRICT_PLACE_FLAGS.contains(BlockFlags::NOTIFY_NEIGHBORS));
    }
}

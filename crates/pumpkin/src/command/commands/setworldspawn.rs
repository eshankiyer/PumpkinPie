use std::sync::Arc;

use pumpkin_data::dimension::Dimension;
use pumpkin_data::translation;
use pumpkin_util::PermissionLvl;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::coordinates::block_pos::BlockPosArgumentType;
use crate::command::argument_types::coordinates::rotation::RotationArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::plugin::world::spawn_change::SpawnChangeEvent;

const DESCRIPTION: &str = "Sets the world spawn point.";
const PERMISSION: &str = "minecraft:command.setworldspawn";

/// The world spawn lives in the level data, which records no dimension, so it can only be
/// set from the overworld.
const ERROR_NOT_OVERWORLD: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_SETWORLDSPAWN_FAILURE_NOT_OVERWORLD,
    translation::java::COMMANDS_SETWORLDSPAWN_FAILURE_NOT_OVERWORLD,
);

enum SetWorldSpawnMode {
    SelfPos,
    PosOnly,
    PosAndRotation,
}

struct SetWorldSpawnExecutor(SetWorldSpawnMode);

impl CommandExecutor for SetWorldSpawnExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let (pos, (pitch, yaw)) = match self.0 {
            SetWorldSpawnMode::SelfPos => {
                let block_pos = BlockPos::floored_v(context.source.position);
                (block_pos, (0.0, 0.0))
            }
            SetWorldSpawnMode::PosOnly => {
                let block_pos = BlockPosArgumentType::get_block_pos(context, "pos")?;
                (block_pos, (0.0, 0.0))
            }
            SetWorldSpawnMode::PosAndRotation => {
                let block_pos = BlockPosArgumentType::get_block_pos(context, "pos")?;
                let rot = RotationArgumentType::get(context, "rotation")?.rotation(&context.source);
                (block_pos, (rot.x, rot.y))
            }
        };

        let world = context.source.world();
        if !sets_world_spawn_in(&world.dimension) {
            return Err(ERROR_NOT_OVERWORLD.create_without_context());
        }
        let server = context.source.server();
        let current_info = server.level_info.load();
        let previous_position = BlockPos::new(
            current_info.spawn_x,
            current_info.spawn_y,
            current_info.spawn_z,
        );
        let mut new_position = pos;
        let previous_yaw = current_info.spawn_yaw;
        let previous_pitch = current_info.spawn_pitch;
        let mut new_yaw = yaw;
        let mut new_pitch = pitch;
        let mut event = SpawnChangeEvent::new(
            world.clone(),
            previous_position,
            previous_yaw,
            previous_pitch,
            new_position,
            new_yaw,
            new_pitch,
        );
        if let Some(server_arc) = world.server.upgrade() {
            server_arc
                .plugin_manager
                .fire_blocking(&server_arc, &mut event);
            // Plugins may adjust the new spawn; honour their changes.
            new_position = event.new_position;
            new_yaw = event.new_yaw;
            new_pitch = event.new_pitch;
        }

        let mut new_info = (**current_info).clone();

        new_info.spawn_x = new_position.0.x;
        new_info.spawn_y = new_position.0.y;
        new_info.spawn_z = new_position.0.z;
        new_info.spawn_yaw = new_yaw;
        new_info.spawn_pitch = new_pitch;

        server.level_info.store(Arc::new(new_info));

        context.source.send_feedback(
            TextComponent::translate_cross(
                // The six-argument "[yaw, pitch] in dimension" message; the plain
                // `success` key only has four placeholders.
                translation::java::COMMANDS_SETWORLDSPAWN_SUCCESS_NEW,
                translation::java::COMMANDS_SETWORLDSPAWN_SUCCESS_NEW,
                [
                    TextComponent::text(new_position.0.x.to_string()),
                    TextComponent::text(new_position.0.y.to_string()),
                    TextComponent::text(new_position.0.z.to_string()),
                    TextComponent::text(new_yaw.to_string()),
                    TextComponent::text(new_pitch.to_string()),
                    TextComponent::text(world.dimension.minecraft_name),
                ],
            ),
            true,
        );

        Ok(1)
    }
}

/// Whether `/setworldspawn` may run in `dimension`.
fn sets_world_spawn_in(dimension: &Dimension) -> bool {
    *dimension == Dimension::OVERWORLD || *dimension == Dimension::OVERWORLD_CAVES
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("setworldspawn", DESCRIPTION)
            .requires(PERMISSION)
            .executes(SetWorldSpawnExecutor(SetWorldSpawnMode::SelfPos))
            .then(
                argument("pos", BlockPosArgumentType)
                    .executes(SetWorldSpawnExecutor(SetWorldSpawnMode::PosOnly))
                    .then(
                        argument("rotation", RotationArgumentType)
                            .executes(SetWorldSpawnExecutor(SetWorldSpawnMode::PosAndRotation)),
                    ),
            ),
    );
}

#[cfg(test)]
mod tests {
    use super::sets_world_spawn_in;
    use pumpkin_data::dimension::Dimension;

    #[test]
    fn world_spawn_is_overworld_only() {
        assert!(sets_world_spawn_in(&Dimension::OVERWORLD));
        assert!(sets_world_spawn_in(&Dimension::OVERWORLD_CAVES));
        assert!(!sets_world_spawn_in(&Dimension::THE_NETHER));
        assert!(!sets_world_spawn_in(&Dimension::THE_END));
    }
}

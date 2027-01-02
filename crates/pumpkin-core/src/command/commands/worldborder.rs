use pumpkin_data::translation;
use pumpkin_util::PermissionLvl;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::coordinates::vec2::Vec2ArgumentType;
use crate::command::argument_types::core::double::DoubleArgumentType;
use crate::command::argument_types::core::float::FloatArgumentType;
use crate::command::argument_types::core::integer::IntegerArgumentType;
use crate::command::argument_types::time::TimeArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Manages the world border.";
const PERMISSION: &str = "minecraft:command.worldborder";

/// Vanilla `WorldBorder.MAX_SIZE` (`5.999997E7F`, i.e. the float rounds to this).
const MAX_SIZE: f64 = 5.999_996_8E7;
/// Vanilla `WorldBorder.MAX_CENTER_COORDINATE`.
const MAX_CENTER_COORDINATE: f64 = 2.999_998_4E7;

const ERROR_SAME_CENTER: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_CENTER_FAILED,
    translation::java::COMMANDS_WORLDBORDER_CENTER_FAILED,
);
const ERROR_SAME_SIZE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_NOCHANGE,
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_NOCHANGE,
);
const ERROR_TOO_SMALL: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_SMALL,
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_SMALL,
);
/// Vanilla `ERROR_TOO_BIG` carries `5.999997E7F` as its argument.
const ERROR_TOO_BIG: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_BIG,
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_BIG,
);
/// Vanilla `ERROR_TOO_FAR_OUT` carries `2.9999984E7` as its argument.
const ERROR_TOO_FAR_OUT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_FAR,
    translation::java::COMMANDS_WORLDBORDER_SET_FAILED_FAR,
);
const ERROR_SAME_WARNING_TIME: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_WARNING_TIME_FAILED,
    translation::java::COMMANDS_WORLDBORDER_WARNING_TIME_FAILED,
);
const ERROR_SAME_WARNING_DISTANCE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_WARNING_DISTANCE_FAILED,
    translation::java::COMMANDS_WORLDBORDER_WARNING_DISTANCE_FAILED,
);
const ERROR_SAME_DAMAGE_BUFFER: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_DAMAGE_BUFFER_FAILED,
    translation::java::COMMANDS_WORLDBORDER_DAMAGE_BUFFER_FAILED,
);
const ERROR_SAME_DAMAGE_AMOUNT: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_WORLDBORDER_DAMAGE_AMOUNT_FAILED,
    translation::java::COMMANDS_WORLDBORDER_DAMAGE_AMOUNT_FAILED,
);

/// Vanilla `WorldBorderCommand.formatTicksToSeconds`.
fn format_ticks_to_seconds(ticks: i64) -> String {
    format!("{:.2}", ticks as f64 / 20.0)
}

/// Vanilla `WorldBorderCommand.setSize`: compares against the current (interpolated)
/// `border.getSize()` and lerps over `ticks` game ticks when `ticks > 0`.
fn set_size(source: &CommandSource, distance: f64, ticks: i64) -> Result<i32, CommandSyntaxError> {
    let world = source.world().clone();
    let current = {
        let mut border = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = border.size();

        if current == distance {
            return Err(ERROR_SAME_SIZE.create_without_context());
        }
        if distance < 1.0 {
            return Err(ERROR_TOO_SMALL.create_without_context());
        }
        if distance > MAX_SIZE {
            return Err(ERROR_TOO_BIG.create_without_context(TextComponent::text("5.9999968E7")));
        }

        border.set_diameter(&world, distance, (ticks > 0).then_some(ticks));
        current
    };

    let formatted_distance = format!("{distance:.1}");
    if ticks > 0 {
        let seconds = format_ticks_to_seconds(ticks);
        let (java, bedrock) = if distance > current {
            (
                translation::java::COMMANDS_WORLDBORDER_SET_GROW,
                translation::bedrock::COMMANDS_WORLDBORDER_SETSLOWLY_GROW_SUCCESS,
            )
        } else {
            (
                translation::java::COMMANDS_WORLDBORDER_SET_SHRINK,
                translation::bedrock::COMMANDS_WORLDBORDER_SETSLOWLY_SHRINK_SUCCESS,
            )
        };
        source.send_feedback(
            TextComponent::translate_cross(
                java,
                bedrock,
                [
                    TextComponent::text(formatted_distance),
                    TextComponent::text(seconds),
                ],
            ),
            true,
        );
    } else {
        source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_WORLDBORDER_SET_IMMEDIATE,
                translation::bedrock::COMMANDS_WORLDBORDER_SET_SUCCESS,
                [
                    TextComponent::text(formatted_distance),
                    TextComponent::text(format!("{current:.1}")),
                ],
            ),
            true,
        );
    }

    Ok((distance - current) as i32)
}

fn set_center(source: &CommandSource, center: Vector2<f64>) -> Result<i32, CommandSyntaxError> {
    let world = source.world().clone();
    let mut border = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if border.center_x == center.x && border.center_z == center.y {
        return Err(ERROR_SAME_CENTER.create_without_context());
    }

    if center.x.abs() > MAX_CENTER_COORDINATE || center.y.abs() > MAX_CENTER_COORDINATE {
        return Err(ERROR_TOO_FAR_OUT.create_without_context(TextComponent::text("2.9999984E7")));
    }

    border.set_center(&world, center.x, center.y);

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_WORLDBORDER_CENTER_SUCCESS,
            translation::bedrock::COMMANDS_WORLDBORDER_CENTER_SUCCESS,
            [
                TextComponent::text(format!("{:.2}", center.x)),
                TextComponent::text(format!("{:.2}", center.y)),
            ],
        ),
        true,
    );

    Ok(0)
}

/// Vanilla `WorldBorderCommand.getSize`: reports the current interpolated size
/// (`%.0f`) and returns `Mth.floor(size + 0.5)`.
#[allow(clippy::unnecessary_wraps)]
fn get_size(source: &CommandSource) -> Result<i32, CommandSyntaxError> {
    let world = source.world().clone();
    let size = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .size();
    let rounded = (size + 0.5).floor();

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_WORLDBORDER_GET,
            translation::bedrock::COMMANDS_WORLDBORDER_GET_SUCCESS,
            [TextComponent::text(format!("{rounded:.0}"))],
        ),
        false,
    );

    Ok(rounded as i32)
}

fn set_damage_amount(
    source: &CommandSource,
    damage_per_block: f32,
) -> Result<i32, CommandSyntaxError> {
    let world = source.world().clone();
    let mut border = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if border.damage_per_block == damage_per_block {
        return Err(ERROR_SAME_DAMAGE_AMOUNT.create_without_context());
    }

    let old_damage = format!("{:.2}", border.damage_per_block);
    // Vanilla `WorldBorderCommand.setDamageAmount` delegates to
    // `WorldBorder.setDamagePerBlock` (`WorldBorder.java:238-248`).
    border.set_damage_per_block(damage_per_block);

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_WORLDBORDER_DAMAGE_AMOUNT_SUCCESS,
            translation::bedrock::COMMANDS_WORLDBORDER_DAMAGE_AMOUNT_SUCCESS,
            [
                TextComponent::text(format!("{damage_per_block:.2}")),
                TextComponent::text(old_damage),
            ],
        ),
        true,
    );

    Ok(damage_per_block as i32)
}

fn set_damage_buffer(source: &CommandSource, distance: f32) -> Result<i32, CommandSyntaxError> {
    let world = source.world().clone();
    let mut border = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if border.buffer == distance {
        return Err(ERROR_SAME_DAMAGE_BUFFER.create_without_context());
    }

    let old_buffer = format!("{:.2}", border.buffer);
    // Vanilla `WorldBorderCommand.setDamageBuffer` delegates to
    // `WorldBorder.setSafeZone` (`WorldBorder.java:225-236`).
    border.set_safe_zone(distance);

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_WORLDBORDER_DAMAGE_BUFFER_SUCCESS,
            translation::bedrock::COMMANDS_WORLDBORDER_DAMAGE_BUFFER_SUCCESS,
            [
                TextComponent::text(format!("{distance:.2}")),
                TextComponent::text(old_buffer),
            ],
        ),
        true,
    );

    Ok(distance as i32)
}

fn set_warning_distance(source: &CommandSource, distance: i32) -> Result<i32, CommandSyntaxError> {
    let world = source.world().clone();
    let mut border = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if border.warning_blocks == distance {
        return Err(ERROR_SAME_WARNING_DISTANCE.create_without_context());
    }

    let old_distance = border.warning_blocks.to_string();
    border.set_warning_distance(&world, distance);

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_WORLDBORDER_WARNING_DISTANCE_SUCCESS,
            translation::bedrock::COMMANDS_WORLDBORDER_WARNING_DISTANCE_SUCCESS,
            [
                TextComponent::text(distance.to_string()),
                TextComponent::text(old_distance),
            ],
        ),
        true,
    );

    Ok(distance)
}

fn set_warning_time(source: &CommandSource, ticks: i32) -> Result<i32, CommandSyntaxError> {
    let world = source.world().clone();
    let mut border = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if border.warning_time == ticks {
        return Err(ERROR_SAME_WARNING_TIME.create_without_context());
    }

    border.set_warning_delay(&world, ticks);

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_WORLDBORDER_WARNING_TIME_SUCCESS,
            translation::bedrock::COMMANDS_WORLDBORDER_WARNING_TIME_SUCCESS,
            [TextComponent::text(format_ticks_to_seconds(i64::from(
                ticks,
            )))],
        ),
        true,
    );

    Ok(ticks)
}

struct SetSizeExecutor {
    is_add: bool,
    has_time: bool,
}

impl CommandExecutor for SetSizeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let distance = DoubleArgumentType::get(context, "distance")?;
        let time = if self.has_time {
            i64::from(TimeArgumentType::get(context, "time")?)
        } else {
            0
        };

        if self.is_add {
            // Vanilla `add`: `setSize(border.getSize() + distance, border.getLerpTime() + time)`
            // (the lerp time is only added when a time argument is given).
            let (current, lerp_time) = {
                let border = context
                    .source
                    .world()
                    .worldborder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (border.size(), border.lerp_time())
            };
            let ticks = if self.has_time { lerp_time + time } else { 0 };
            set_size(&context.source, current + distance, ticks)
        } else {
            set_size(&context.source, distance, time)
        }
    }
}

struct CenterExecutor;

impl CommandExecutor for CenterExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let center = Vec2ArgumentType::get_vector2(context, "pos")?;
        set_center(&context.source, center)
    }
}

struct GetSizeExecutor;

impl CommandExecutor for GetSizeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        get_size(&context.source)
    }
}

struct DamageAmountExecutor;

impl CommandExecutor for DamageAmountExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let damage = FloatArgumentType::get(context, "damagePerBlock")?;
        set_damage_amount(&context.source, damage)
    }
}

struct DamageBufferExecutor;

impl CommandExecutor for DamageBufferExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let distance = FloatArgumentType::get(context, "distance")?;
        set_damage_buffer(&context.source, distance)
    }
}

struct WarningDistanceExecutor;

impl CommandExecutor for WarningDistanceExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let distance = IntegerArgumentType::get(context, "distance")?;
        set_warning_distance(&context.source, distance)
    }
}

struct WarningTimeExecutor;

impl CommandExecutor for WarningTimeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let time = TimeArgumentType::get(context, "time")?;
        set_warning_time(&context.source, time)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    // `WorldBorderCommand` registers `distance` as `doubleArg(-MAX_SIZE, MAX_SIZE)` for
    // both `set` and `add`; the resulting size is range-checked in `setSize` instead.
    dispatcher.register(
        command("worldborder", DESCRIPTION)
            .requires(PERMISSION)
            .then(
                literal("add").then(
                    argument("distance", DoubleArgumentType::new(-MAX_SIZE, MAX_SIZE))
                        .executes(SetSizeExecutor {
                            is_add: true,
                            has_time: false,
                        })
                        .then(argument("time", TimeArgumentType::new(0)).executes(
                            SetSizeExecutor {
                                is_add: true,
                                has_time: true,
                            },
                        )),
                ),
            )
            .then(
                literal("set").then(
                    argument("distance", DoubleArgumentType::new(-MAX_SIZE, MAX_SIZE))
                        .executes(SetSizeExecutor {
                            is_add: false,
                            has_time: false,
                        })
                        .then(argument("time", TimeArgumentType::new(0)).executes(
                            SetSizeExecutor {
                                is_add: false,
                                has_time: true,
                            },
                        )),
                ),
            )
            .then(
                literal("center")
                    .then(argument("pos", Vec2ArgumentType::Default).executes(CenterExecutor)),
            )
            .then(
                literal("damage")
                    .then(
                        literal("amount").then(
                            argument("damagePerBlock", FloatArgumentType::with_min(0.0))
                                .executes(DamageAmountExecutor),
                        ),
                    )
                    .then(
                        literal("buffer").then(
                            argument("distance", FloatArgumentType::with_min(0.0))
                                .executes(DamageBufferExecutor),
                        ),
                    ),
            )
            .then(literal("get").executes(GetSizeExecutor))
            .then(
                literal("warning")
                    .then(
                        literal("distance").then(
                            argument("distance", IntegerArgumentType::with_min(0))
                                .executes(WarningDistanceExecutor),
                        ),
                    )
                    .then(literal("time").then(
                        argument("time", TimeArgumentType::new(0)).executes(WarningTimeExecutor),
                    )),
            ),
    );
}

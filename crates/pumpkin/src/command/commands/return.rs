use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};

use crate::command::argument_builder::{
    ArgumentBuilder, CommandArgumentBuilder, argument, command, literal,
};
use crate::command::argument_types::core::integer::IntegerArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::ReturnValue;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult, RedirectModifier, Redirection};
use crate::data::datapack;

const DESCRIPTION: &str = "Controls execution flow in functions and sets return values.";
const PERMISSION: &str = "minecraft:command.return";

struct ReturnValueExecutor;

impl CommandExecutor for ReturnValueExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let value = IntegerArgumentType::get(context, "value")?;
        datapack::return_value(ReturnValue::Success(value));
        Ok(value)
    }

    fn handles_return(&self) -> bool {
        true
    }
}

struct ReturnFailExecutor;

impl CommandExecutor for ReturnFailExecutor {
    fn execute(&self, _context: &CommandContext) -> CommandExecutorResult {
        datapack::return_value(ReturnValue::Failure);
        Ok(0)
    }

    fn handles_return(&self) -> bool {
        true
    }

    fn completion(&self, _result: i32) -> ReturnValue {
        ReturnValue::Failure
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(return_command().requires(PERMISSION));
}

fn return_command() -> CommandArgumentBuilder {
    command("return", DESCRIPTION)
        .then(argument("value", IntegerArgumentType::any()).executes(ReturnValueExecutor))
        .then(literal("fail").executes(ReturnFailExecutor))
        .then(literal("run").redirect_with_modifier(Redirection::Root, RedirectModifier::Return))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::return_command;
    use crate::command::argument_builder::{ArgumentBuilder, command, literal};
    use crate::command::context::command_context::CommandContext;
    use crate::command::context::command_source::{CommandSource, ReturnValue};
    use crate::command::node::dispatcher::CommandDispatcher;
    use crate::command::node::{CommandExecutorResult, RedirectModifier, Redirection};
    use crate::data::datapack::outcome_of_line;

    #[test]
    fn return_ends_the_function_with_its_value() {
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(return_command());
        let nine: fn(&CommandContext) -> CommandExecutorResult = |_| Ok(9);
        dispatcher.register(command("nine", "Returns 9").executes(nine));
        dispatcher.register(
            command("gate", "A condition that fails").redirect_with_modifier(
                Redirection::Root,
                RedirectModifier::Custom(Arc::new(|_| Ok(vec![]))),
            ),
        );
        dispatcher.register(command("twice", "Forks").then(literal("run").fork(
            Redirection::Root,
            RedirectModifier::Custom(Arc::new(|context| {
                Ok(vec![context.source.clone(), context.source.clone()])
            })),
        )));
        let outcome = |line: &str| {
            outcome_of_line(|| {
                dispatcher
                    .execute_input(line, &CommandSource::dummy())
                    .unwrap();
            })
        };

        let success = |value| Some(ReturnValue::Success(value));
        assert_eq!(outcome("nine"), (false, None));
        assert_eq!(outcome("return 4"), (false, success(4)));
        assert_eq!(outcome("return fail"), (false, Some(ReturnValue::Failure)));
        assert_eq!(outcome("return run nine"), (true, success(9)));
        assert_eq!(outcome("twice run return run nine"), (true, success(9)));
        assert_eq!(outcome("return run return 4"), (true, success(4)));
        // A guard that does not hold leaves the function running...
        assert_eq!(outcome("gate return 4"), (false, None));
        assert_eq!(outcome("gate return run nine"), (false, None));
        // ...but as the command to return it fails the function.
        assert_eq!(
            outcome("return run gate nine"),
            (true, Some(ReturnValue::Failure))
        );
    }
}

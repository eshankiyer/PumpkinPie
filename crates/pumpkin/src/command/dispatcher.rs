pub use crate::command::node::dispatcher::*;

#[cfg(test)]
mod test {
    use pumpkin_data::translation;
    use pumpkin_util::permission::PermissionManager;
    use pumpkin_util::text::TextContent;
    use pumpkin_util::text::click::ClickEvent;
    use pumpkin_util::text::color::{Color, NamedColor};

    use super::CommandDispatcher;
    use crate::command::argument_builder::{
        ArgumentBuilder, CommandArgumentBuilder, LiteralArgumentBuilder, RequiredArgumentBuilder,
    };
    use crate::command::argument_types::core::integer::IntegerArgumentType;
    use crate::command::commands::default_dispatcher;
    use crate::command::context::command_context::CommandContext;
    use crate::command::context::command_source::CommandSource;
    use crate::command::errors::error_types;
    use crate::command::node::CommandExecutorResult;
    use crate::command::string_reader::StringReader;

    fn component_plain_text(component: &pumpkin_util::text::TextComponentBase) -> Option<&str> {
        if let TextContent::Text { text } = component.content.as_ref() {
            Some(text.as_ref())
        } else {
            None
        }
    }

    fn unknown_argument_syntax_error(
        input: &str,
        cursor: usize,
    ) -> crate::command::errors::command_syntax_error::CommandSyntaxError {
        let mut reader = StringReader::new(input);
        reader.set_cursor(cursor);
        error_types::DISPATCHER_UNKNOWN_ARGUMENT.create(&reader)
    }

    #[test]
    fn dynamic_command() {
        let commands_config = pumpkin_config::CommandsConfig::default();
        let manager = PermissionManager::new();
        let mut dispatcher = default_dispatcher(&manager, &commands_config);
        assert!(!dispatcher.has_command("test"));

        let executor: fn(&CommandContext) -> CommandExecutorResult = |_| Ok(7);
        dispatcher.register(CommandArgumentBuilder::new("test", "test_desc").executes(executor));

        assert!(dispatcher.has_command("test"));
        assert_eq!(
            dispatcher.execute_input("test", &CommandSource::dummy()),
            Ok(7)
        );
    }

    #[test]
    fn pumpkin_command_aliases() {
        let commands_config = pumpkin_config::CommandsConfig::default();
        let manager = PermissionManager::new();
        let dispatcher = default_dispatcher(&manager, &commands_config);

        let commands = dispatcher.get_all_commands();

        // `/pumpkin` and its aliases are all registered with the same description.
        let pumpkin = commands.get("pumpkin").expect("/pumpkin is registered");
        assert_eq!(commands.get("pumpkinpie"), Some(pumpkin));
        assert_eq!(commands.get("ver"), Some(pumpkin));

        // `version` is the vanilla `/version` command, not a `/pumpkin` alias.
        let version = commands.get("version").expect("/version is registered");
        assert_ne!(version, pumpkin);
    }

    #[test]
    fn syntax_renderer_outputs_two_messages_with_context_styling() {
        let input = "0123456789abcdefghij";
        let error = unknown_argument_syntax_error(input, 15);
        let (message, context) = CommandDispatcher::render_error_messages(error, input);

        assert_eq!(message.0.style.color, Some(Color::Named(NamedColor::Red)));

        let context = context
            .expect("error with a cursor renders a context line")
            .0;
        assert_eq!(context.style.color, Some(Color::Named(NamedColor::Gray)));
        assert_eq!(
            context.style.click_event,
            Some(ClickEvent::SuggestCommand {
                command: format!("/{input}").into()
            })
        );
        assert_eq!(context.extra.len(), 4);

        assert_eq!(component_plain_text(&context.extra[0]), Some("..."));
        assert_eq!(component_plain_text(&context.extra[1]), Some("56789abcde"));
        assert_eq!(component_plain_text(&context.extra[2]), Some("fghij"));
        assert_eq!(
            context.extra[2].style.color,
            Some(Color::Named(NamedColor::Red))
        );
        assert_eq!(context.extra[2].style.underlined, Some(true));

        let here_component = &context.extra[3];
        if let TextContent::Translate { translate, .. } = here_component.content.as_ref() {
            assert_eq!(translate, translation::java::COMMAND_CONTEXT_HERE);
        } else {
            panic!("expected translate component for command.context.here");
        }
        assert_eq!(
            here_component.style.color,
            Some(Color::Named(NamedColor::Red))
        );
        assert_eq!(here_component.style.italic, Some(true));
    }

    /// The node dispatcher (Brigadier) reports the error from the path that
    /// consumed the most input: a literal that matches takes precedence over a
    /// sibling argument, and the argument error below it carries the farthest cursor.
    #[test]
    fn parse_error_selection_prefers_farthest_cursor_then_progress() {
        let executor: fn(&CommandContext) -> CommandExecutorResult = |_| Ok(1);
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            CommandArgumentBuilder::new("test", "test")
                .then(
                    LiteralArgumentBuilder::new("one").then(
                        RequiredArgumentBuilder::new("n", IntegerArgumentType::any())
                            .executes(executor),
                    ),
                )
                .then(
                    RequiredArgumentBuilder::new("m", IntegerArgumentType::any())
                        .executes(executor),
                ),
        );

        let error = dispatcher
            .execute_input("test one two", &CommandSource::dummy())
            .unwrap_err();
        let expected: &'static dyn error_types::AnyCommandErrorType =
            &error_types::READER_EXPECTED_INT;
        assert_eq!(error.error_type, expected);
        assert_eq!(error.context.map(|context| context.cursor), Some(9));
    }

    #[test]
    fn parse_error_selection_synthesizes_unknown_argument_for_tied_syntax_errors() {
        let executor: fn(&CommandContext) -> CommandExecutorResult = |_| Ok(1);
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            CommandArgumentBuilder::new("alpha", "alpha")
                .then(LiteralArgumentBuilder::new("beta").executes(executor))
                .then(LiteralArgumentBuilder::new("delta").executes(executor)),
        );

        let error = dispatcher
            .execute_input("alpha gamma", &CommandSource::dummy())
            .unwrap_err();
        assert!(error.is(&error_types::DISPATCHER_UNKNOWN_ARGUMENT));
        assert_eq!(error.context.map(|context| context.cursor), Some(6));
    }

    #[test]
    fn parse_error_selection_can_synthesize_unknown_command_when_not_matched() {
        let dispatcher = CommandDispatcher::new();
        let error = dispatcher
            .execute_input("abc", &CommandSource::dummy())
            .unwrap_err();
        assert!(error.is(&error_types::DISPATCHER_UNKNOWN_COMMAND));
    }

    #[test]
    fn double_slash_command_registration_and_lookup() {
        let mut dispatcher = CommandDispatcher::default();
        let executor: fn(&CommandContext) -> CommandExecutorResult = |_| Ok(1);
        dispatcher.register(
            CommandArgumentBuilder::new("//set", "WorldEdit set block").executes(executor),
        );

        assert!(dispatcher.has_command("//set"));
        assert!(dispatcher.has_command("/set"));
        assert_eq!(dispatcher.primary_command_name("/set"), "//set");
        assert_eq!(dispatcher.primary_command_name("//set"), "//set");
        assert!(!dispatcher.has_command("set"));
        assert_eq!(
            dispatcher.tree_alias_names("//set"),
            vec!["/set".to_string()]
        );

        // Unregistering the primary name must also take its alias down (the
        // node tree cannot free nodes, so unregistering disables them).
        dispatcher.disable_command_and_aliases("//set");
        assert!(dispatcher.is_disabled("//set"));
        assert!(dispatcher.is_disabled("/set"));
        assert!(
            dispatcher
                .execute_input("/set", &CommandSource::dummy())
                .is_err()
        );
        assert!(
            dispatcher
                .execute_input("//set", &CommandSource::dummy())
                .is_err()
        );
    }
}

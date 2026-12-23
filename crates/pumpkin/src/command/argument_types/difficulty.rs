use crate::command::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::string_reader::StringReader;
use crate::command::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
use pumpkin_data::translation;
use pumpkin_protocol::java::client::play::{StringProtoArgBehavior, SuggestionProviders};
use pumpkin_util::Difficulty;
use pumpkin_util::text::TextComponent;
use std::str::FromStr;

pub const INVALID_ERROR_TYPE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_ENUM_INVALID,
    translation::java::ARGUMENT_ENUM_INVALID,
);

/// Parses a [`Difficulty`] by name. Vanilla has no such argument (`/difficulty` uses literals);
/// plugins can ask for one, and clients see it as a single word with server suggestions.
pub struct DifficultyArgumentType;

impl ArgumentType for DifficultyArgumentType {
    type Item = Difficulty;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let string = reader.read_unquoted_string();
        Difficulty::from_str(&string)
            .map_err(|_| INVALID_ERROR_TYPE.create(reader, TextComponent::text(string)))
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::String(StringProtoArgBehavior::SingleWord)
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext,
        mut builder: SuggestionsBuilder,
    ) -> Suggestions {
        for difficulty in ["easy", "normal", "hard", "peaceful"] {
            builder = builder.filter_and_suggest_one(difficulty);
        }
        builder.build()
    }

    fn override_suggestion_providers(&self) -> Option<SuggestionProviders> {
        Some(SuggestionProviders::AskServer)
    }

    fn examples(&self) -> Vec<String> {
        examples!("easy", "hard")
    }
}

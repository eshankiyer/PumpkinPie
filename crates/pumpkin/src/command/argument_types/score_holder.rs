use pumpkin_data::translation;

use crate::command::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::command::argument_types::entity::{EntityArgumentType, NO_ENTITIES_ERROR_TYPE};
use crate::command::argument_types::entity_selector::EntitySelector;
use crate::command::argument_types::entity_selector::parser::EntitySelectorParserSuggestions;
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::string_reader::StringReader;
use crate::command::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
use crate::entity::EntityBase;

/// A [`CommandErrorType`] to tell that `*` stands for nobody here.
pub const NO_SCORE_HOLDERS_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_SCOREHOLDER_EMPTY,
    translation::java::ARGUMENT_SCOREHOLDER_EMPTY,
);

/// Who a score belongs to: the entities of a selector, or any name, which does not need to be a
/// player's (`#timer`).
pub enum ScoreHolders {
    Selector(Box<EntitySelector>),
    Wildcard,
    Name(String),
}

/// Vanilla `ScoreHolderArgument`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum ScoreHolderArgumentType {
    Single,
}

impl ArgumentType<CommandSource> for ScoreHolderArgumentType {
    type Item = ScoreHolders;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        if reader.peek() == Some('@') {
            return EntityArgumentType::Entity
                .parse(reader)
                .map(|selector| ScoreHolders::Selector(Box::new(selector)));
        }
        Ok(Self::parse_name(reader))
    }

    fn parse_with_source(
        &self,
        reader: &mut StringReader,
        source: &CommandSource,
    ) -> Result<Self::Item, CommandSyntaxError> {
        if reader.peek() == Some('@') {
            return EntityArgumentType::Entity
                .parse_with_source(reader, source)
                .map(|selector| ScoreHolders::Selector(Box::new(selector)));
        }
        Ok(Self::parse_name(reader))
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        // Bit 0 allows several holders.
        JavaClientArgumentType::ScoreHolder { flags: 0 }
    }

    fn examples(&self) -> Vec<String> {
        examples!("Player", "0123", "*", "@e")
    }

    fn list_suggestions(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        EntitySelectorParserSuggestions::list_suggestions(context, &builder)
    }
}

impl ScoreHolderArgumentType {
    fn parse_name(reader: &mut StringReader) -> ScoreHolders {
        let mut name = String::new();
        while let Some(c) = reader.peek().filter(|c| *c != ' ') {
            name.push(c);
            reader.skip();
        }
        if name == "*" {
            ScoreHolders::Wildcard
        } else {
            ScoreHolders::Name(name)
        }
    }

    /// The name a single holder's scores are stored under.
    pub fn get_name(context: &CommandContext, name: &str) -> Result<String, CommandSyntaxError> {
        match context.get_argument::<ScoreHolders>(name)? {
            ScoreHolders::Selector(selector) => selector
                .find_entities(context.source.as_ref())?
                .first()
                .map(|entity| scoreboard_name(entity.as_ref()))
                .ok_or_else(|| NO_ENTITIES_ERROR_TYPE.create_without_context()),
            ScoreHolders::Wildcard => Err(NO_SCORE_HOLDERS_ERROR_TYPE.create_without_context()),
            ScoreHolders::Name(name) if name.starts_with('#') => Ok(name.clone()),
            ScoreHolders::Name(name) => Ok(uuid::Uuid::parse_str(name)
                .map_or_else(
                    |_| {
                        let player = context.server().get_player_by_name(name)?;
                        Some(player.gameprofile.name.clone())
                    },
                    |uuid| {
                        let entity = context.server().get_entity_by_uuid(uuid)?;
                        Some(scoreboard_name(entity.as_ref()))
                    },
                )
                .unwrap_or_else(|| name.clone())),
        }
    }
}

/// `Entity.getScoreboardName`
fn scoreboard_name(entity: &dyn EntityBase) -> String {
    entity.get_player().map_or_else(
        || entity.get_entity().entity_uuid.to_string(),
        |player| player.gameprofile.name.clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::{ScoreHolderArgumentType, ScoreHolders};
    use crate::command::argument_types::argument_type::ArgumentType;
    use crate::command::string_reader::StringReader;

    #[test]
    fn a_name_ends_at_the_next_space() {
        for name in ["#timer", "$a.b", "%x/y:z", "Player"] {
            let input = format!("{name} objective");
            let mut reader = StringReader::new(&input);
            let holder = ScoreHolderArgumentType::Single.parse(&mut reader);
            assert!(matches!(holder, Ok(ScoreHolders::Name(parsed)) if parsed == name));
            assert_eq!(reader.peek(), Some(' '));
        }
    }

    #[test]
    fn a_single_holder_rejects_a_selector_for_several() {
        let parse = |input| ScoreHolderArgumentType::Single.parse(&mut StringReader::new(input));
        assert!(parse("@e").is_err());
        assert!(parse("@a").is_err());
        assert!(matches!(parse("@s"), Ok(ScoreHolders::Selector(_))));
        assert!(matches!(
            parse("@e[limit=1]"),
            Ok(ScoreHolders::Selector(_))
        ));
        assert!(matches!(parse("*"), Ok(ScoreHolders::Wildcard)));
    }
}

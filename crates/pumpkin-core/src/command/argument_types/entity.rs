use crate::command::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::command::argument_types::entity_selector::EntitySelector;
use crate::command::argument_types::entity_selector::parser::{
    EntitySelectorParser, EntitySelectorParserSuggestions,
};
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::string_reader::StringReader;
use crate::command::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
use crate::entity::EntityBase;
use crate::entity::player::Player;
use pumpkin_data::translation;
use std::sync::Arc;

/// A [`CommandErrorType`] to tell that no entities could be found.
pub const NO_ENTITIES_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_NOTFOUND_ENTITY,
    translation::java::ARGUMENT_ENTITY_NOTFOUND_ENTITY,
);

/// A [`CommandErrorType`] to tell that no players could be found.
pub const NO_PLAYERS_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_NOTFOUND_PLAYER,
    translation::java::ARGUMENT_ENTITY_NOTFOUND_PLAYER,
);

/// A [`CommandErrorType`] to tell that only players are allowed for an entity selector.
pub const ONLY_PLAYERS_ALLOWED_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_PLAYER_ENTITIES,
    translation::java::ARGUMENT_PLAYER_ENTITIES,
);

/// A [`CommandErrorType`] to tell that only 1 entity is allowed for an entity selector.
pub const NOT_SINGLE_ENTITY_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_TOOMANY,
    translation::java::ARGUMENT_ENTITY_TOOMANY,
);

/// A [`CommandErrorType`] to tell that only 1 player is allowed for an entity selector.
pub const NOT_SINGLE_PLAYER_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_PLAYER_TOOMANY,
    translation::java::ARGUMENT_PLAYER_TOOMANY,
);

pub const ENTITY_SELECTOR_PERMISSION: &str = "minecraft:command.selector";

/// Represents an argument type used to select entities.
///
/// The following variants of this argument type are:
/// - [`EntityArgumentType::Entity`], for a single entity.
/// - [`EntityArgumentType::Entities`], for any number of entities.
/// - [`EntityArgumentType::Player`], for a single player.
/// - [`EntityArgumentType::Players`], for any number of players.
///
/// Though this argument type does parse an `EntitySelector`, it should not be used directly.
/// Instead, use one of these associated functions accepting a [`CommandContext`]
/// and your argument's name:
/// - [`EntityArgumentType::get_entity`]
/// - [`EntityArgumentType::get_entities`]
/// - [`EntityArgumentType::get_player`]
/// - [`EntityArgumentType::get_players`]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum EntityArgumentType {
    Entity,
    Entities,
    Player,
    Players,
}

impl EntityArgumentType {
    const fn is_single(self) -> bool {
        matches!(self, Self::Entity | Self::Player)
    }

    const fn is_players_only(self) -> bool {
        matches!(self, Self::Player | Self::Players)
    }
}

impl ArgumentType<CommandSource> for EntityArgumentType {
    type Item = EntitySelector;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        self.parse_with_allow_selectors(reader, true)
    }

    fn parse_with_source(
        &self,
        reader: &mut StringReader,
        source: &CommandSource,
    ) -> Result<Self::Item, CommandSyntaxError> {
        self.parse_with_allow_selectors(reader, source.has_permission(ENTITY_SELECTOR_PERMISSION))
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::Entity {
            flags: (self.is_single() as u8 * JavaClientArgumentType::ENTITY_FLAG_ONLY_SINGLE)
                | (self.is_players_only() as u8 * JavaClientArgumentType::ENTITY_FLAG_PLAYERS_ONLY),
        }
    }

    fn examples(&self) -> Vec<String> {
        examples!(
            "Herobrine",
            "98765",
            "@a",
            "@p[limit=2]",
            "@e[type=creeper]",
            "5e5677dc-bb96-4669-a4ab-60468b574e8e"
        )
    }

    fn list_suggestions(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        EntitySelectorParserSuggestions::list_suggestions(context, &builder)
    }
}

impl EntityArgumentType {
    fn parse_with_allow_selectors(
        self,
        reader: &mut StringReader,
        allow_selectors: bool,
    ) -> Result<<Self as ArgumentType<CommandSource>>::Item, CommandSyntaxError> {
        let selector = {
            let parser = EntitySelectorParser::new(reader, allow_selectors);
            parser.parse_and_consume()?
        };
        if selector.max_selected > 1 && self.is_single() {
            reader.set_cursor(0);
            Err(if self.is_players_only() {
                NOT_SINGLE_PLAYER_ERROR_TYPE.create(reader)
            } else {
                NOT_SINGLE_ENTITY_ERROR_TYPE.create(reader)
            })
        } else if selector.includes_entities
            && self.is_players_only()
            && !selector.is_current_entity
        {
            reader.set_cursor(0);
            Err(ONLY_PLAYERS_ALLOWED_ERROR_TYPE.create(reader))
        } else {
            Ok(selector)
        }
    }

    /// Tries to get a single entity from a parsed argument of the provided [`CommandContext`].
    pub fn get_entity(
        context: &CommandContext<'_>,
        name: &str,
    ) -> Result<Arc<dyn EntityBase>, CommandSyntaxError> {
        context
            .get_argument::<EntitySelector>(name)?
            .find_single_entity(context.source.as_ref())
    }

    /// Tries to get at least 1 entity from a parsed argument of the provided [`CommandContext`].
    pub fn get_entities(
        context: &CommandContext<'_>,
        name: &str,
    ) -> Result<Vec<Arc<dyn EntityBase>>, CommandSyntaxError> {
        let entities = Self::get_optional_entities(context, name)?;
        if entities.is_empty() {
            Err(NO_ENTITIES_ERROR_TYPE.create_without_context())
        } else {
            Ok(entities)
        }
    }

    /// Tries to get any number of entities from a parsed argument of the provided [`CommandContext`].
    pub fn get_optional_entities(
        context: &CommandContext<'_>,
        name: &str,
    ) -> Result<Vec<Arc<dyn EntityBase>>, CommandSyntaxError> {
        context
            .get_argument::<EntitySelector>(name)?
            .find_entities(context.source.as_ref())
    }

    /// Tries to get a single player from a parsed argument of the provided [`CommandContext`].
    pub fn get_player(
        context: &CommandContext<'_>,
        name: &str,
    ) -> Result<Arc<Player>, CommandSyntaxError> {
        context
            .get_argument::<EntitySelector>(name)?
            .find_single_player(context.source.as_ref())
    }

    /// Tries to get at least 1 player from a parsed argument of the provided [`CommandContext`].
    pub fn get_players(
        context: &CommandContext<'_>,
        name: &str,
    ) -> Result<Vec<Arc<Player>>, CommandSyntaxError> {
        let players = Self::get_optional_players(context, name)?;
        if players.is_empty() {
            Err(NO_PLAYERS_ERROR_TYPE.create_without_context())
        } else {
            Ok(players)
        }
    }

    /// Tries to get any number of players from a parsed argument of the provided [`CommandContext`].
    pub fn get_optional_players(
        context: &CommandContext<'_>,
        name: &str,
    ) -> Result<Vec<Arc<Player>>, CommandSyntaxError> {
        context
            .get_argument::<EntitySelector>(name)?
            .find_players(context.source.as_ref())
    }
}

#[cfg(test)]
mod test {
    use super::{EntityArgumentType, ONLY_PLAYERS_ALLOWED_ERROR_TYPE};
    use crate::command::argument_types::argument_type::ArgumentType;
    use crate::command::errors::error_types::AnyCommandErrorType;
    use crate::command::string_reader::StringReader;
    use pumpkin_data::translation;

    fn translate_key(
        error: &crate::command::errors::command_syntax_error::CommandSyntaxError,
    ) -> &str {
        match error.message.0.content.as_ref() {
            pumpkin_util::text::TextContent::Translate { translate, .. } => translate.as_ref(),
            _ => "",
        }
    }

    /// A selector option error points inside the selector token, at the option
    /// value, rather than at the start of the argument (vanilla
    /// `EntitySelectorOptions` `sort` handler rolls back to the value start).
    #[test]
    fn selector_parse_error_points_inside_token() {
        let input = "ban @e[sort=invalid]";
        let mut reader = StringReader::new(input);
        reader.set_cursor(4);

        let Err(error) = EntityArgumentType::Players.parse(&mut reader) else {
            panic!("expected selector parsing to fail");
        };
        assert_eq!(
            translate_key(&error),
            translation::java::ARGUMENT_ENTITY_OPTIONS_SORT_IRREVERSIBLE
        );
        let cursor = error.context.expect("Error should have context").cursor;
        assert_eq!(cursor, input.find("invalid").expect("value start"));
        assert!(
            cursor > 4,
            "the cursor must point inside the selector token"
        );
    }

    /// A players-only argument given `@e` reports `argument.player.entities`.
    /// Vanilla `EntityArgument.parse` (`EntityArgument.java:118-120`) resets the
    /// reader cursor to 0 before creating the error, so the context starts at the
    /// beginning of the input.
    #[test]
    fn player_only_error_points_to_selector_start() {
        let input = "ban @e";
        let mut reader = StringReader::new(input);
        reader.set_cursor(4);

        let Err(error) = EntityArgumentType::Players.parse(&mut reader) else {
            panic!("expected `@e` to be rejected by a players-only argument");
        };
        let expected: &'static dyn AnyCommandErrorType = &ONLY_PLAYERS_ALLOWED_ERROR_TYPE;
        assert_eq!(error.error_type, expected);
        assert_eq!(
            translate_key(&error),
            translation::java::ARGUMENT_PLAYER_ENTITIES
        );
        assert_eq!(error.context.expect("Error should have context").cursor, 0);

        // `@s` is exempt from the players-only check (`isSelfSelector`).
        let mut reader = StringReader::new("@s");
        assert!(EntityArgumentType::Player.parse(&mut reader).is_ok());
    }
}

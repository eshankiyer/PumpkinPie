use std::fmt::{Display, Formatter};

use pumpkin_data::translation;
use pumpkin_util::identifier::Identifier;
use pumpkin_util::text::TextComponent;

use crate::command::{
    argument_types::{
        FromStringReader,
        argument_type::{ArgumentType, JavaClientArgumentType},
    },
    context::command_context::CommandContext,
    errors::{command_syntax_error::CommandSyntaxError, error_types::CommandErrorType},
    string_reader::StringReader,
};

pub const ERROR_UNKNOWN_FUNCTION: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_FUNCTION_UNKNOWN,
    translation::java::ARGUMENTS_FUNCTION_UNKNOWN,
);

pub const ERROR_UNKNOWN_TAG: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_FUNCTION_TAG_UNKNOWN,
    translation::java::ARGUMENTS_FUNCTION_TAG_UNKNOWN,
);

/// The id of a datapack function, or of a function tag when written with a leading `#`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionId {
    pub id: Identifier,
    pub is_tag: bool,
}

impl FunctionId {
    /// The `arguments.function.unknown` or `arguments.function.tag.unknown` error for this id
    /// (`FunctionArgument.java:72-83`).
    #[must_use]
    pub fn unknown_error(&self) -> CommandSyntaxError {
        let id = TextComponent::text(self.id.to_string());
        if self.is_tag {
            ERROR_UNKNOWN_TAG.create_without_context(id)
        } else {
            ERROR_UNKNOWN_FUNCTION.create_without_context(id)
        }
    }
}

impl Display for FunctionId {
    /// Writes the key the datapack manager uses: `namespace:path` or `#namespace:path`.
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if self.is_tag {
            f.write_str("#")?;
        }
        write!(f, "{}", self.id)
    }
}

/// Vanilla `FunctionArgument.functions()`: `namespace:path` or `#namespace:path`.
pub struct FunctionArgumentType;

impl ArgumentType for FunctionArgumentType {
    type Item = FunctionId;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let is_tag = reader.peek() == Some('#');
        if is_tag {
            reader.skip();
        }
        let id = Identifier::from_reader(reader)?;
        Ok(FunctionId { id, is_tag })
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::Function
    }

    fn examples(&self) -> Vec<String> {
        examples!("foo", "foo:bar", "#foo")
    }
}

impl FunctionArgumentType {
    pub fn get<'a>(
        context: &'a CommandContext,
        name: &str,
    ) -> Result<&'a FunctionId, CommandSyntaxError> {
        context.get_argument::<FunctionId>(name)
    }
}

#[cfg(test)]
mod test {
    use super::{FunctionArgumentType, FunctionId};
    use crate::command::{
        argument_types::argument_type::ArgumentType, string_reader::StringReader,
    };

    fn parse(input: &str) -> (FunctionId, usize) {
        let mut reader = StringReader::new(input);
        let id = FunctionArgumentType
            .parse(&mut reader)
            .unwrap_or_else(|_| panic!("{input} should parse"));
        (id, reader.cursor())
    }

    #[test]
    fn reads_whole_function_ids() {
        let (function, cursor) = parse("my_pack:dir/tick 5s");
        assert_eq!(function.to_string(), "my_pack:dir/tick");
        assert!(!function.is_tag);
        assert_eq!(cursor, "my_pack:dir/tick".len());

        assert_eq!(parse("foo").0.to_string(), "minecraft:foo");
    }

    #[test]
    fn reads_function_tags() {
        let (function, cursor) = parse("#my_pack:load 1t");
        assert_eq!(function.to_string(), "#my_pack:load");
        assert!(function.is_tag);
        assert_eq!(cursor, "#my_pack:load".len());
    }
}

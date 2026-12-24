use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{RegistryKey, get_tag_ids};
use pumpkin_data::translation;
use pumpkin_util::text::TextComponent;

use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::{CommandErrorType, READER_EXPECTED_SYMBOL};
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

pub const ERROR_UNKNOWN_ITEM: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_ITEM_ID_INVALID,
    translation::java::ARGUMENT_ITEM_ID_INVALID,
);

pub const ERROR_UNKNOWN_TAG: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_TAG_UNKNOWN,
    translation::java::ARGUMENTS_ITEM_TAG_UNKNOWN,
);

#[derive(Clone)]
pub enum ItemPredicate {
    Item(&'static Item),
    Tag(Vec<u16>),
    Any,
}

impl ItemPredicate {
    #[must_use]
    pub fn test(&self, stack: &ItemStack) -> bool {
        match self {
            Self::Any => true,
            Self::Item(item) => stack.get_item().id == item.id,
            Self::Tag(tag) => tag.contains(&stack.get_item().id),
        }
    }
}

pub struct ItemPredicateArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for ItemPredicateArgumentType {
    type Item = ItemPredicate;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        if reader.peek() == Some('#') {
            reader.skip();
            let start = reader.cursor();
            while let Some(c) = reader.peek() {
                if c.is_alphanumeric() || c == '_' || c == ':' || c == '/' || c == '.' || c == '-' {
                    reader.skip();
                } else {
                    break;
                }
            }
            let tag_str = &reader.string()[start..reader.cursor()];
            let normalized = if tag_str.contains(':') {
                tag_str.to_string()
            } else {
                format!("minecraft:{tag_str}")
            };
            let stripped = normalized.strip_prefix("minecraft:").unwrap_or(&normalized);

            let tag_ids = get_tag_ids(RegistryKey::Item, &normalized)
                .or_else(|| get_tag_ids(RegistryKey::Item, stripped));

            let items = match tag_ids {
                Some(ids) => ids.to_vec(),
                None => {
                    return Err(ERROR_UNKNOWN_TAG.create(reader, TextComponent::text(normalized)));
                }
            };

            skip_components(reader)?;

            Ok(ItemPredicate::Tag(items))
        } else {
            let start = reader.cursor();
            while let Some(c) = reader.peek() {
                if c.is_alphanumeric()
                    || c == '_'
                    || c == ':'
                    || c == '/'
                    || c == '.'
                    || c == '-'
                    || c == '*'
                {
                    reader.skip();
                } else {
                    break;
                }
            }
            let item_str = &reader.string()[start..reader.cursor()];
            if item_str == "*" {
                return Ok(ItemPredicate::Any);
            }

            let normalized = if item_str.contains(':') {
                item_str.to_string()
            } else {
                format!("minecraft:{item_str}")
            };
            let stripped = normalized.strip_prefix("minecraft:").unwrap_or(&normalized);

            let item = Item::from_registry_key(&normalized)
                .or_else(|| Item::from_registry_key(stripped))
                .ok_or_else(|| {
                    ERROR_UNKNOWN_ITEM.create(reader, TextComponent::text(normalized))
                })?;

            skip_components(reader)?;

            Ok(ItemPredicate::Item(item))
        }
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::ItemPredicate
    }

    fn examples(&self) -> Vec<String> {
        vec![
            "stick".to_string(),
            "minecraft:stick".to_string(),
            "#stick".to_string(),
            "#stick[count=1]".to_string(),
        ]
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        builder.build()
    }
}

/// Skips a `[...]` component filter, which is not applied. A `{...}` after the item is not part of
/// the argument (`ComponentPredicateParser`), so it is left for the dispatcher to reject.
fn skip_components(reader: &mut StringReader) -> Result<(), CommandSyntaxError> {
    if reader.peek() != Some('[') {
        return Ok(());
    }
    reader.skip();
    let mut depth = 1;
    let mut quote = None;
    while depth > 0 {
        match (reader.read(), quote) {
            (Some('\\'), Some(_)) => {
                reader.skip();
            }
            (Some(c), Some(open)) => {
                if c == open {
                    quote = None;
                }
            }
            (Some(c @ ('"' | '\'')), None) => quote = Some(c),
            (Some('['), None) => depth += 1,
            (Some(']'), None) => depth -= 1,
            (Some(_), None) => {}
            (None, _) => {
                return Err(READER_EXPECTED_SYMBOL.create(reader, TextComponent::text("]")));
            }
        }
    }
    Ok(())
}

impl ItemPredicateArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<ItemPredicate, CommandSyntaxError> {
        Ok(context.get_argument::<ItemPredicate>(name)?.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::ItemPredicateArgumentType;
    use crate::argument_types::argument_type::ArgumentType;
    use crate::source::DummySource;
    use crate::string_reader::StringReader;

    /// A filter that is dropped instead of refused makes `/clear` take every stack of the item.
    #[test]
    fn a_filter_that_cannot_be_read_is_not_dropped() {
        let rest = |input| {
            let mut reader = StringReader::new(input);
            ArgumentType::<DummySource>::parse(&ItemPredicateArgumentType, &mut reader)
                .ok()
                .map(|_| reader.remaining_length())
        };
        assert_eq!(rest("stick"), Some(0));
        assert_eq!(rest("stick[count=1]"), Some(0));
        assert_eq!(rest("stick[lore=[a]] 5"), Some(2));
        assert_eq!(rest(r#"stick[custom_name="a[\"b"] 5"#), Some(2));
        assert_eq!(rest("stick[count=1"), None);
        assert_eq!(rest("stick{Damage:5}"), Some(10));
    }
}

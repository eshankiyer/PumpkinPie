use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::DataComponentImpl;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::translation;
use pumpkin_util::text::TextComponent;

use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::CommandErrorType;
use crate::snbt::SnbtParser;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

pub const ERROR_UNKNOWN_ITEM: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_ITEM_ID_INVALID,
    translation::java::ARGUMENT_ITEM_ID_INVALID,
);
pub const ERROR_UNKNOWN_COMPONENT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_UNKNOWN,
    translation::java::ARGUMENTS_ITEM_COMPONENT_UNKNOWN,
);
pub const ERROR_MALFORMED_COMPONENT: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_MALFORMED,
    translation::java::ARGUMENTS_ITEM_COMPONENT_MALFORMED,
);
pub const ERROR_EXPECTED_COMPONENT: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_EXPECTED,
    translation::java::ARGUMENTS_ITEM_COMPONENT_EXPECTED,
);
pub const ERROR_REPEATED_COMPONENT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_REPEATED,
    translation::java::ARGUMENTS_ITEM_COMPONENT_REPEATED,
);
pub const ERROR_STACK_TOO_BIG: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_OVERSTACKED,
    translation::java::ARGUMENTS_ITEM_OVERSTACKED,
);
pub const ERROR_MALFORMED_ITEM: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_MALFORMED,
    translation::java::ARGUMENTS_ITEM_MALFORMED,
);

type ComponentPatch = Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>;

/// Vanilla `ItemParser.readComponentType` (`ItemParser.java:190-207`).
fn read_component_type(reader: &mut StringReader) -> Result<DataComponent, CommandSyntaxError> {
    if !reader.can_read_char() {
        return Err(ERROR_EXPECTED_COMPONENT.create(reader));
    }
    let start = reader.cursor();
    while let Some(c) = reader.peek() {
        if c.is_alphanumeric() || c == '_' || c == ':' || c == '/' || c == '.' || c == '-' {
            reader.skip();
        } else {
            break;
        }
    }
    let key = reader.string()[start..reader.cursor()].to_string();
    DataComponent::try_from_name(&key).ok_or_else(|| {
        reader.set_cursor(start);
        let full_name = if key.contains(':') {
            key.clone()
        } else {
            format!("minecraft:{key}")
        };
        ERROR_UNKNOWN_COMPONENT.create(reader, TextComponent::text(full_name))
    })
}

/// Vanilla `ItemParser.readComponents` (`ItemParser.java:143-187`): every component is
/// either `!name` (removal) or `name=<snbt>`; unknown, repeated and malformed components
/// are rejected instead of being silently dropped.
fn read_components(reader: &mut StringReader) -> Result<ComponentPatch, CommandSyntaxError> {
    reader.expect('[')?;
    let mut patch: ComponentPatch = Vec::new();

    while reader.can_read_char() && reader.peek() != Some(']') {
        reader.skip_whitespace();
        let removed = reader.peek() == Some('!');
        if removed {
            reader.skip();
        }
        let component = read_component_type(reader)?;
        if patch.iter().any(|(existing, _)| *existing == component) {
            return Err(ERROR_REPEATED_COMPONENT
                .create_without_context(TextComponent::text(component.to_name().to_string())));
        }

        if removed {
            patch.push((component, None));
        } else {
            reader.skip_whitespace();
            reader.expect('=')?;
            reader.skip_whitespace();
            let value_start = reader.cursor();
            let nbt_tag = SnbtParser::parse_for_commands(reader)?;
            let Some(value) = pumpkin_data::data_component_impl::read_data(component, &nbt_tag)
            else {
                reader.set_cursor(value_start);
                return Err(ERROR_MALFORMED_COMPONENT.create(
                    reader,
                    TextComponent::text(component.to_name().to_string()),
                    TextComponent::text(format!("{nbt_tag:?}")),
                ));
            };
            patch.push((component, Some(value)));
        }
        // Both vanilla branches end with `reader.skipWhitespace()`.
        reader.skip_whitespace();

        if reader.peek() != Some(',') {
            break;
        }
        reader.skip();
        reader.skip_whitespace();
        if !reader.can_read_char() {
            return Err(ERROR_EXPECTED_COMPONENT.create(reader));
        }
    }

    reader.expect(']')?;
    Ok(patch)
}

#[derive(Clone, Copy)]
pub struct ItemStackArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for ItemStackArgumentType {
    type Item = ItemStack;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let start = reader.cursor();
        while let Some(c) = reader.peek() {
            if c.is_alphanumeric() || c == '_' || c == ':' || c == '/' || c == '.' || c == '-' {
                reader.skip();
            } else {
                break;
            }
        }
        let raw_id = &reader.string()[start..reader.cursor()];
        let item = Item::from_registry_key(raw_id).ok_or_else(|| {
            let full_name = if raw_id.contains(':') {
                raw_id.to_string()
            } else {
                format!("minecraft:{raw_id}")
            };
            ERROR_UNKNOWN_ITEM.create(reader, TextComponent::text(full_name))
        })?;

        let mut stack = ItemStack::new(1, item);

        // Optional components `[...]`, following vanilla `ItemParser.readComponents`
        // (`ItemParser.java:143-187`).
        if reader.peek() == Some('[') {
            stack.patch = read_components(reader)?;
        }

        Ok(stack)
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::ItemStack
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        builder.build()
    }
}

impl ItemStackArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<ItemStack, CommandSyntaxError> {
        context.get_argument::<ItemStack>(name).cloned()
    }

    /// Vanilla `ItemInput.createItemStack` (`ItemInput.java:21-28`) constructs the
    /// requested count, rejects overstacked results, and validates component data.
    pub fn create_item_stack(
        stack: &ItemStack,
        count: i32,
    ) -> Result<ItemStack, CommandSyntaxError> {
        let max_stack_size = i32::from(stack.get_max_stack_size());
        if count > max_stack_size {
            return Err(ERROR_STACK_TOO_BIG.create_without_context(
                TextComponent::text(format!("minecraft:{}", stack.item.registry_key)),
                TextComponent::text(max_stack_size.to_string()),
            ));
        }

        let mut result = stack.clone();
        result.item_count = u8::try_from(count).map_err(|_| {
            ERROR_MALFORMED_ITEM
                .create_without_context(TextComponent::text(format!("invalid item count {count}")))
        })?;
        Ok(result)
    }
}

#[cfg(test)]
mod test {
    use super::ItemStackArgumentType;
    use crate::argument_types::argument_type::ArgumentType;
    use crate::source::DummySource;
    use crate::string_reader::StringReader;
    use pumpkin_data::data_component::DataComponent;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    fn parse(
        input: &str,
    ) -> Result<ItemStack, crate::errors::command_syntax_error::CommandSyntaxError> {
        let mut reader = StringReader::new(input);
        ArgumentType::<DummySource>::parse(&ItemStackArgumentType, &mut reader)
    }

    #[test]
    fn parse_plain_item() {
        let stack = parse("minecraft:stick").unwrap();
        assert_eq!(stack.item.registry_key, "stick");
        assert!(stack.patch.is_empty());
    }

    #[test]
    fn parse_item_with_profile_component() {
        let stack = parse("player_head[minecraft:profile={name:\"Username\"}]").unwrap();
        assert_eq!(stack.item.registry_key, "player_head");
        assert_eq!(stack.patch.len(), 1);
        assert_eq!(stack.patch[0].0.to_id(), DataComponent::Profile.to_id());
    }

    #[test]
    fn parse_item_with_custom_name() {
        let stack = parse("stick[minecraft:custom_name=\"Magic wand\"]").unwrap();
        assert_eq!(stack.item.registry_key, "stick");
        assert_eq!(stack.patch.len(), 1);
        assert_eq!(stack.patch[0].0.to_id(), DataComponent::CustomName.to_id());
    }

    #[test]
    fn reject_overstacked_item_input() {
        let stack = ItemStack::new(1, &Item::ENDER_PEARL);
        assert!(ItemStackArgumentType::create_item_stack(&stack, 17).is_err());
        assert!(ItemStackArgumentType::create_item_stack(&stack, 16).is_ok());
    }

    #[test]
    fn reject_malformed_item_component() {
        // Missing `=value` (`ItemParser.java:166`).
        assert!(parse("stick[minecraft:custom_name]").is_err());
        // Unknown component (`ItemParser.java:205-206`).
        assert!(parse("stick[minecraft:not_a_component=1]").is_err());
        // Repeated component (`ItemParser.java:161-164`).
        assert!(parse("stick[custom_name=\"a\",custom_name=\"b\"]").is_err());
        // Unterminated component list (`ItemParser.java:185`).
        assert!(parse("stick[custom_name=\"a\"").is_err());
        // Trailing separator without a component (`ItemParser.java:181-182`).
        assert!(parse("stick[custom_name=\"a\",").is_err());
    }
}

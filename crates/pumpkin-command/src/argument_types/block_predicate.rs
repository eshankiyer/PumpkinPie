use std::collections::HashMap;

use pumpkin_data::tag::{RegistryKey, get_tag_ids};
use pumpkin_data::{Block, BlockStateId, translation};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::text::TextComponent;

use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::argument_types::block::INVALID_BLOCK_ERROR_TYPE;
use crate::argument_types::nbt::NbtCompoundArgumentType;
use crate::argument_types::nbt_path::compare_nbt;
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::CommandErrorType;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

pub const ERROR_UNKNOWN_TAG: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_BLOCK_TAG_UNKNOWN,
    translation::java::ARGUMENTS_BLOCK_TAG_UNKNOWN,
);

pub const ERROR_UNKNOWN_PROPERTY: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNKNOWN,
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNKNOWN,
);

pub const ERROR_INVALID_PROPERTY: CommandErrorType<3> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_INVALID,
    translation::java::ARGUMENT_BLOCK_PROPERTY_INVALID,
);

pub const ERROR_NO_VALUE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_NOVALUE,
    translation::java::ARGUMENT_BLOCK_PROPERTY_NOVALUE,
);

pub const ERROR_UNCLOSED_PROPERTIES: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNCLOSED,
    translation::java::ARGUMENT_BLOCK_PROPERTY_UNCLOSED,
);

#[derive(Clone, Debug)]
pub enum BlockPredicate {
    Block {
        block: &'static Block,
        properties: HashMap<String, String>,
        nbt: Option<NbtCompound>,
    },
    Tag {
        tag_name: String,
        block_ids: Vec<u16>,
        properties: HashMap<String, String>,
        nbt: Option<NbtCompound>,
    },
}

impl BlockPredicate {
    /// Whether the block state matches, leaving block entity data aside.
    #[must_use]
    pub fn test_state(&self, block: &Block, state_id: BlockStateId) -> bool {
        let (block_matches, properties) = match self {
            Self::Block {
                block: expected,
                properties,
                ..
            } => (block.id == expected.id, properties),
            Self::Tag {
                block_ids,
                properties,
                ..
            } => (block_ids.contains(&block.id.as_u16()), properties),
        };
        block_matches
            && (properties.is_empty() || {
                let actual = state_properties(block, state_id);
                properties.iter().all(|(key, value)| {
                    actual
                        .iter()
                        .any(|(name, current)| name == key && current == value)
                })
            })
    }

    /// Vanilla `BlockPredicateArgument` test: block or tag, every given property, and the given
    /// NBT as a subset of the block entity's. `block_entity` is only called when NBT was given.
    #[must_use]
    pub fn test_with(
        &self,
        block: &Block,
        state_id: BlockStateId,
        block_entity: impl FnOnce() -> Option<NbtCompound>,
    ) -> bool {
        if !self.test_state(block, state_id) {
            return false;
        }
        let (Self::Block { nbt, .. } | Self::Tag { nbt, .. }) = self;
        nbt.as_ref().is_none_or(|expected| {
            block_entity().is_some_and(|actual| {
                compare_nbt(
                    &NbtTag::Compound(expected.clone()),
                    &NbtTag::Compound(actual),
                )
            })
        })
    }

    #[must_use]
    pub const fn requires_nbt(&self) -> bool {
        match self {
            Self::Block { nbt, .. } | Self::Tag { nbt, .. } => nbt.is_some(),
        }
    }
}

fn state_properties(block: &Block, state_id: BlockStateId) -> Vec<(&'static str, &'static str)> {
    block
        .properties(state_id)
        .map(|properties| properties.to_props())
        .unwrap_or_default()
}

/// `BlockStateParser.readProperties` rejects properties the block lacks and values the property
/// cannot have. Tags are not checked, as in vanilla.
fn check_properties(
    reader: &StringReader,
    block: &'static Block,
    properties: &HashMap<String, String>,
) -> Result<(), CommandSyntaxError> {
    let name = || TextComponent::text(format!("minecraft:{}", block.name));
    for (key, value) in properties {
        let mut values = block
            .states
            .iter()
            .flat_map(|state| state_properties(block, state.id))
            .filter(|(property, _)| property == key)
            .peekable();
        if values.peek().is_none() {
            return Err(ERROR_UNKNOWN_PROPERTY.create(
                reader,
                name(),
                TextComponent::text(key.clone()),
            ));
        }
        if !values.any(|(_, possible)| possible == value) {
            return Err(ERROR_INVALID_PROPERTY.create(
                reader,
                name(),
                TextComponent::text(value.clone()),
                TextComponent::text(key.clone()),
            ));
        }
    }
    Ok(())
}

fn parse_properties(
    reader: &mut StringReader,
) -> Result<HashMap<String, String>, CommandSyntaxError> {
    let mut properties = HashMap::new();
    if reader.peek() == Some('[') {
        reader.skip();
        reader.skip_whitespace();
        while reader.can_read_char() && reader.peek() != Some(']') {
            let start_key = reader.cursor();
            while let Some(c) = reader.peek() {
                if c.is_alphanumeric() || c == '_' || c == '-' {
                    reader.skip();
                } else {
                    break;
                }
            }
            let key = reader.string()[start_key..reader.cursor()].to_string();
            reader.skip_whitespace();
            if reader.peek() != Some('=') {
                return Err(ERROR_NO_VALUE.create(reader, TextComponent::text(key)));
            }
            reader.skip();
            reader.skip_whitespace();
            let start_val = reader.cursor();
            while let Some(c) = reader.peek() {
                if c.is_alphanumeric() || c == '_' || c == '-' {
                    reader.skip();
                } else {
                    break;
                }
            }
            let val = reader.string()[start_val..reader.cursor()].to_string();
            properties.insert(key, val);
            reader.skip_whitespace();
            if reader.peek() == Some(',') {
                reader.skip();
                reader.skip_whitespace();
            } else if reader.peek() == Some(']') {
                break;
            } else {
                return Err(ERROR_UNCLOSED_PROPERTIES.create_without_context());
            }
        }
        if reader.peek() == Some(']') {
            reader.skip();
        } else {
            return Err(ERROR_UNCLOSED_PROPERTIES.create_without_context());
        }
    }
    Ok(properties)
}

fn parse_nbt(reader: &mut StringReader) -> Result<Option<NbtCompound>, CommandSyntaxError> {
    if reader.peek() == Some('{') {
        let tag =
            ArgumentType::<crate::source::DummySource>::parse(&NbtCompoundArgumentType, reader)?;
        Ok(Some(tag))
    } else {
        Ok(None)
    }
}

pub struct BlockPredicateArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for BlockPredicateArgumentType {
    type Item = BlockPredicate;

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

            let tag_ids = get_tag_ids(RegistryKey::Block, &normalized)
                .or_else(|| get_tag_ids(RegistryKey::Block, stripped));

            let block_ids = match tag_ids {
                Some(ids) => ids.to_vec(),
                None => {
                    return Err(ERROR_UNKNOWN_TAG.create(reader, TextComponent::text(normalized)));
                }
            };

            let properties = parse_properties(reader)?;
            let nbt = parse_nbt(reader)?;

            Ok(BlockPredicate::Tag {
                tag_name: normalized,
                block_ids,
                properties,
                nbt,
            })
        } else {
            let start = reader.cursor();
            while let Some(c) = reader.peek() {
                if c.is_alphanumeric() || c == '_' || c == ':' || c == '/' || c == '.' || c == '-' {
                    reader.skip();
                } else {
                    break;
                }
            }
            let block_str = &reader.string()[start..reader.cursor()];
            let normalized = if block_str.contains(':') {
                block_str.to_string()
            } else {
                format!("minecraft:{block_str}")
            };

            let block = Block::from_name(&normalized).ok_or_else(|| {
                INVALID_BLOCK_ERROR_TYPE.create(reader, TextComponent::text(normalized))
            })?;

            let properties = parse_properties(reader)?;
            check_properties(reader, block, &properties)?;
            let nbt = parse_nbt(reader)?;

            Ok(BlockPredicate::Block {
                block,
                properties,
                nbt,
            })
        }
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::BlockPredicate
    }

    fn examples(&self) -> Vec<String> {
        vec![
            "stone".to_string(),
            "minecraft:stone".to_string(),
            "stone[foo=bar]".to_string(),
            "#stone".to_string(),
            "#stone[foo=bar]{baz=nbt}".to_string(),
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

impl BlockPredicateArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<BlockPredicate, CommandSyntaxError> {
        Ok(context.get_argument::<BlockPredicate>(name)?.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockPredicate, BlockPredicateArgumentType};
    use crate::argument_types::argument_type::ArgumentType;
    use crate::source::DummySource;
    use crate::string_reader::StringReader;
    use pumpkin_data::Block;

    fn parse(input: &str) -> Option<BlockPredicate> {
        ArgumentType::<DummySource>::parse(
            &BlockPredicateArgumentType,
            &mut StringReader::new(input),
        )
        .ok()
    }

    /// `/fill ... replace wheat[age=7]` must leave younger wheat alone.
    #[test]
    fn properties_take_part_in_the_test() {
        let block = &Block::WHEAT;
        for predicate in ["wheat[age=7]", "#minecraft:crops[age=7]"] {
            let predicate = parse(predicate).expect("valid predicate");
            let matching = block
                .states
                .iter()
                .filter(|state| predicate.test_state(block, state.id))
                .count();
            assert_eq!(matching, 1);
        }
        let any = parse("wheat").expect("valid predicate");
        assert!(block.states.iter().all(|s| any.test_state(block, s.id)));
    }

    #[test]
    fn unknown_properties_and_values_are_errors() {
        assert!(parse("wheat[foo=1]").is_none());
        assert!(parse("wheat[age=8]").is_none());
        assert!(parse("stone[age=1]").is_none());
    }
}

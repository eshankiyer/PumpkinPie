#![allow(
    clippy::too_many_lines,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::option_if_let_else,
    clippy::trivially_copy_pass_by_ref,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::missing_const_for_fn,
    clippy::redundant_closure_for_method_calls
)]

use std::sync::Arc;

use pumpkin_data::translation;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::PermissionLvl;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::color::NamedColor;

use crate::command::argument_builder::{
    ArgumentBuilder, CommandArgumentBuilder, RequiredArgumentBuilder, argument, command, literal,
};
use crate::command::argument_types::coordinates::block_pos::BlockPosArgumentType;
use crate::command::argument_types::core::double::DoubleArgumentType;
use crate::command::argument_types::core::integer::IntegerArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::identifier::IdentifierArgumentType;
use crate::command::argument_types::nbt::{NbtCompoundArgumentType, NbtTagArgumentType};
use crate::command::argument_types::nbt_path::{
    ERROR_DATA_TOO_DEEP, NbtPath, NbtPathArgumentType, is_too_deep, merge_compound,
};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::EntityBase;
use crate::server::Server;
use crate::world::World;

const DESCRIPTION: &str = "Queries or modifies NBT data of entities, blocks, and storages.";
const PERMISSION: &str = "minecraft:command.data";

pub const ERROR_MERGE_UNCHANGED: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_MERGE_FAILED,
    translation::java::COMMANDS_DATA_MERGE_FAILED,
);

pub const ERROR_GET_NOT_NUMBER: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_GET_INVALID,
    translation::java::COMMANDS_DATA_GET_INVALID,
);

pub const ERROR_GET_NON_EXISTENT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_GET_UNKNOWN,
    translation::java::COMMANDS_DATA_GET_UNKNOWN,
);

pub const ERROR_MULTIPLE_TAGS: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_GET_MULTIPLE,
    translation::java::COMMANDS_DATA_GET_MULTIPLE,
);

pub const ERROR_EXPECTED_OBJECT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_MODIFY_EXPECTED_OBJECT,
    translation::java::COMMANDS_DATA_MODIFY_EXPECTED_OBJECT,
);

pub const ERROR_EXPECTED_VALUE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_MODIFY_EXPECTED_VALUE,
    translation::java::COMMANDS_DATA_MODIFY_EXPECTED_VALUE,
);

pub const ERROR_INVALID_SUBSTRING: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_MODIFY_INVALID_SUBSTRING,
    translation::java::COMMANDS_DATA_MODIFY_INVALID_SUBSTRING,
);

pub const ERROR_BLOCK_INVALID: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_BLOCK_INVALID,
    translation::java::COMMANDS_DATA_BLOCK_INVALID,
);

pub const ERROR_ENTITY_INVALID: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_DATA_ENTITY_INVALID,
    translation::java::COMMANDS_DATA_ENTITY_INVALID,
);

/// `TextComponentTagVisitor.MAX_DEPTH`: containers nested this deep are shown as `<...>`.
const SNBT_MAX_DEPTH: usize = 64;
/// `TextComponentTagVisitor.MAX_LENGTH`: elements shown of an array.
const SNBT_MAX_LENGTH: usize = 128;

/// `StringTag.quoteAndEscape` (`StringTag.java:107-143`): picks the quote that does not need
/// escaping (the opposite of the first quote found, `"` by default) and escapes backslashes,
/// that quote and control characters. Returns the quote and the escaped content.
fn snbt_quote_and_escape(input: &str) -> (char, String) {
    use std::fmt::Write;

    let mut quote = None;
    let mut result = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '\\' => result.push_str("\\\\"),
            '"' | '\'' => {
                let quote = *quote.get_or_insert(if c == '"' { '\'' } else { '"' });
                if quote == c {
                    result.push('\\');
                }
                result.push(c);
            }
            // SnbtGrammar.escapeControlCharacters (SnbtGrammar.java:149-158)
            '\x08' => result.push_str("\\b"),
            '\t' => result.push_str("\\t"),
            '\n' => result.push_str("\\n"),
            '\x0c' => result.push_str("\\f"),
            '\r' => result.push_str("\\r"),
            c if c < ' ' => {
                let _ = write!(result, "\\x{:02X}", c as u32);
            }
            c => result.push(c),
        }
    }
    (quote.unwrap_or('"'), result)
}

/// Java's `String.valueOf` for `float`/`double`, given Rust's shortest plain (`{:?}`) and
/// scientific (`{:E}`) forms: plain with at least one decimal in `1e-3..1e7`, else `1.0E10`.
fn java_decimal(magnitude: f64, plain: String, scientific: String) -> String {
    if magnitude.is_nan() {
        "NaN".to_string()
    } else if magnitude.is_infinite() {
        if plain.starts_with('-') {
            "-Infinity".to_string()
        } else {
            "Infinity".to_string()
        }
    } else if magnitude == 0.0 || (1.0e-3..1.0e7).contains(&magnitude) {
        plain
    } else {
        match scientific.split_once('E') {
            Some((mantissa, exponent)) if !mantissa.contains('.') => {
                format!("{mantissa}.0E{exponent}")
            }
            _ => scientific,
        }
    }
}

/// The text `/data get` shows for a tag: vanilla `TextComponentTagVisitor` with no indentation
/// and `RichStyling`, as `NbtUtils.toPrettyComponent` builds it. `depth` is the nesting depth
/// of `tag`; start at 0.
#[must_use]
pub fn snbt_colorful_display(tag: &NbtTag, depth: usize) -> TextComponent {
    fn text(value: impl Into<String>) -> TextComponent {
        TextComponent::text(value.into())
    }
    fn number(value: String, suffix: &'static str) -> TextComponent {
        let number = TextComponent::empty().add_child(text(value).color_named(NamedColor::Gold));
        if suffix.is_empty() {
            number
        } else {
            number.add_child(text(suffix).color_named(NamedColor::Red))
        }
    }
    fn quoted(value: &str, color: NamedColor) -> TextComponent {
        let (quote, escaped) = snbt_quote_and_escape(value);
        text(quote)
            .add_child(text(escaped).color_named(color))
            .add_child(text(quote))
    }
    fn folded() -> TextComponent {
        text("<...>").color_named(NamedColor::Gray)
    }
    fn array<T: ToString>(prefix: &'static str, suffix: &'static str, data: &[T]) -> TextComponent {
        let mut content = text("[")
            .add_child(text(prefix).color_named(NamedColor::Red))
            .add_child(text(";"));
        for (index, value) in data.iter().take(SNBT_MAX_LENGTH).enumerate() {
            content = content
                .add_child(text(" "))
                .add_child(number(value.to_string(), suffix));
            if index + 1 != data.len() {
                content = content.add_child(text(","));
            }
        }
        if data.len() > SNBT_MAX_LENGTH {
            content = content.add_child(folded());
        }
        content.add_child(text("]"))
    }

    match tag {
        NbtTag::End => TextComponent::empty(),
        NbtTag::Byte(value) => number(value.to_string(), "b"),
        NbtTag::Short(value) => number(value.to_string(), "s"),
        NbtTag::Int(value) => number(value.to_string(), ""),
        NbtTag::Long(value) => number(value.to_string(), "L"),
        NbtTag::Float(value) => number(
            java_decimal(
                f64::from(value.abs()),
                format!("{value:?}"),
                format!("{value:E}"),
            ),
            "f",
        ),
        NbtTag::Double(value) => number(
            java_decimal(value.abs(), format!("{value:?}"), format!("{value:E}")),
            "d",
        ),
        NbtTag::String(value) => quoted(value, NamedColor::Green),
        NbtTag::ByteArray(value) => array("B", "b", value),
        NbtTag::IntArray(value) => array("I", "", value),
        NbtTag::LongArray(value) => array("L", "L", value),
        NbtTag::List(value) if value.is_empty() => text("[]"),
        NbtTag::List(_) if depth >= SNBT_MAX_DEPTH => {
            text("[").add_child(folded()).add_child(text("]"))
        }
        NbtTag::List(value) => {
            // Vanilla only caps lists that `shouldWrapListElements` accepts, and those have fewer
            // than 8 elements, so a list is never cut off.
            let mut content = text("[");
            for (index, element) in value.iter().enumerate() {
                content = content.add_child(snbt_colorful_display(element, depth + 1));
                if index + 1 != value.len() {
                    content = content.add_child(text(", "));
                }
            }
            content.add_child(text("]"))
        }
        NbtTag::Compound(value) if value.child_tags.is_empty() => text("{}"),
        NbtTag::Compound(_) if depth >= SNBT_MAX_DEPTH => {
            text("{").add_child(folded()).add_child(text("}"))
        }
        NbtTag::Compound(value) => {
            let mut content = text("{");
            let mut entries: Vec<_> = value.child_tags.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            let last = entries.len() - 1;
            for (index, (key, element)) in entries.into_iter().enumerate() {
                // `handleEscapePretty`: keys outside `[A-Za-z0-9._+-]+` are quoted.
                let simple = !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
                content = content
                    .add_child(if simple {
                        text(key.to_string()).color_named(NamedColor::Aqua)
                    } else {
                        quoted(key, NamedColor::Aqua)
                    })
                    .add_child(text(": "))
                    .add_child(snbt_colorful_display(element, depth + 1));
                if index != last {
                    content = content.add_child(text(", "));
                }
            }
            content.add_child(text("}"))
        }
    }
}

// ---------------- DATA ACCESSOR ABSTRACTION ----------------

pub trait DataAccessor: Send + Sync {
    fn set_data(&self, data: &NbtCompound) -> Result<(), CommandSyntaxError>;
    fn get_data(&self) -> Result<NbtCompound, CommandSyntaxError>;
    fn get_modified_success(&self) -> TextComponent;
    fn get_print_success(&self, data: &NbtTag) -> TextComponent;
    fn get_print_scaled_success(&self, path: &NbtPath, scale: f64, value: i32) -> TextComponent;
}

pub struct EntityDataAccessor {
    entity: Arc<dyn EntityBase>,
}

impl EntityDataAccessor {
    #[must_use]
    pub fn new(entity: Arc<dyn EntityBase>) -> Self {
        Self { entity }
    }
}

impl DataAccessor for EntityDataAccessor {
    fn set_data(&self, tag: &NbtCompound) -> Result<(), CommandSyntaxError> {
        if self.entity.get_player().is_some() {
            return Err(ERROR_ENTITY_INVALID.create_without_context());
        }
        crate::entity::reload_live_entity_nbt(self.entity.as_ref(), tag);
        Ok(())
    }

    fn get_data(&self) -> Result<NbtCompound, CommandSyntaxError> {
        // `NbtPredicate.getEntityTagToCompare` starts from `saveWithoutId`.
        let mut nbt = crate::entity::save_entity_nbt(self.entity.as_ref());
        nbt.child_tags.remove("id");
        Ok(nbt)
    }

    fn get_modified_success(&self) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_ENTITY_MODIFIED,
            translation::java::COMMANDS_DATA_ENTITY_MODIFIED,
            [self.entity.get_display_name()],
        )
    }

    fn get_print_success(&self, data: &NbtTag) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_ENTITY_QUERY,
            translation::java::COMMANDS_DATA_ENTITY_QUERY,
            [
                self.entity.get_display_name(),
                snbt_colorful_display(data, 0),
            ],
        )
    }

    fn get_print_scaled_success(&self, path: &NbtPath, scale: f64, value: i32) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_ENTITY_GET,
            translation::java::COMMANDS_DATA_ENTITY_GET,
            [
                TextComponent::text(path.as_str().to_string()),
                self.entity.get_display_name(),
                TextComponent::text(format!("{scale:.2}")),
                TextComponent::text(value.to_string()),
            ],
        )
    }
}

pub struct BlockDataAccessor {
    pos: BlockPos,
    world: Arc<World>,
}

impl BlockDataAccessor {
    pub fn new(pos: BlockPos, world: Arc<World>) -> Result<Self, CommandSyntaxError> {
        if world.get_block_entity(&pos).is_none() {
            return Err(ERROR_BLOCK_INVALID.create_without_context());
        }
        Ok(Self { pos, world })
    }
}

impl DataAccessor for BlockDataAccessor {
    fn set_data(&self, tag: &NbtCompound) -> Result<(), CommandSyntaxError> {
        if self.world.load_block_entity_data(self.pos, tag) {
            Ok(())
        } else {
            Err(ERROR_BLOCK_INVALID.create_without_context())
        }
    }

    fn get_data(&self) -> Result<NbtCompound, CommandSyntaxError> {
        if let Some(block_entity) = self.world.get_block_entity(&self.pos) {
            Ok(self
                .world
                .save_block_entity_with_metadata(block_entity.as_ref()))
        } else {
            Err(ERROR_BLOCK_INVALID.create_without_context())
        }
    }

    fn get_modified_success(&self) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_BLOCK_MODIFIED,
            translation::java::COMMANDS_DATA_BLOCK_MODIFIED,
            [
                TextComponent::text(self.pos.0.x.to_string()),
                TextComponent::text(self.pos.0.y.to_string()),
                TextComponent::text(self.pos.0.z.to_string()),
            ],
        )
    }

    fn get_print_success(&self, data: &NbtTag) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_BLOCK_QUERY,
            translation::java::COMMANDS_DATA_BLOCK_QUERY,
            [
                TextComponent::text(self.pos.0.x.to_string()),
                TextComponent::text(self.pos.0.y.to_string()),
                TextComponent::text(self.pos.0.z.to_string()),
                snbt_colorful_display(data, 0),
            ],
        )
    }

    fn get_print_scaled_success(&self, path: &NbtPath, scale: f64, value: i32) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_BLOCK_GET,
            translation::java::COMMANDS_DATA_BLOCK_GET,
            [
                TextComponent::text(path.as_str().to_string()),
                TextComponent::text(format!("{}", self.pos.0.x)),
                TextComponent::text(format!("{}", self.pos.0.y)),
                TextComponent::text(format!("{}", self.pos.0.z)),
                TextComponent::text(format!("{scale:.2}")),
                TextComponent::text(value.to_string()),
            ],
        )
    }
}

pub struct StorageDataAccessor {
    id: String,
    server: Arc<Server>,
}

impl StorageDataAccessor {
    #[must_use]
    pub fn new(id: String, server: Arc<Server>) -> Self {
        Self { id, server }
    }
}

impl DataAccessor for StorageDataAccessor {
    fn set_data(&self, tag: &NbtCompound) -> Result<(), CommandSyntaxError> {
        let mut storage = self
            .server
            .command_storage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        storage.insert(self.id.clone(), tag.clone());
        Ok(())
    }

    fn get_data(&self) -> Result<NbtCompound, CommandSyntaxError> {
        let storage = self
            .server
            .command_storage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(storage.get(&self.id).cloned().unwrap_or_default())
    }

    fn get_modified_success(&self) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_STORAGE_MODIFIED,
            translation::java::COMMANDS_DATA_STORAGE_MODIFIED,
            [TextComponent::text(self.id.clone())],
        )
    }

    fn get_print_success(&self, data: &NbtTag) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_STORAGE_QUERY,
            translation::java::COMMANDS_DATA_STORAGE_QUERY,
            [
                TextComponent::text(self.id.clone()),
                snbt_colorful_display(data, 0),
            ],
        )
    }

    fn get_print_scaled_success(&self, path: &NbtPath, scale: f64, value: i32) -> TextComponent {
        TextComponent::translate_cross(
            translation::java::COMMANDS_DATA_STORAGE_GET,
            translation::java::COMMANDS_DATA_STORAGE_GET,
            [
                TextComponent::text(path.as_str().to_string()),
                TextComponent::text(self.id.clone()),
                TextComponent::text(format!("{scale:.2}")),
                TextComponent::text(value.to_string()),
            ],
        )
    }
}

pub fn get_single_tag(
    path: &NbtPath,
    accessor: &dyn DataAccessor,
) -> Result<NbtTag, CommandSyntaxError> {
    let data = accessor.get_data()?;
    let root = NbtTag::Compound(data);
    let tags = path.get(&root)?;
    match tags.len() {
        0 => Err(ERROR_GET_NON_EXISTENT
            .create_without_context(TextComponent::text(path.as_str().to_string()))),
        1 => Ok(tags.into_iter().next().unwrap()),
        _ => Err(ERROR_MULTIPLE_TAGS.create_without_context()),
    }
}

fn get_as_text(tag: &NbtTag) -> Result<String, CommandSyntaxError> {
    match tag {
        NbtTag::String(s) => Ok(s.to_string()),
        // `PrimitiveTag.toString` keeps the type suffix, as in `1b`.
        NbtTag::Byte(_)
        | NbtTag::Short(_)
        | NbtTag::Int(_)
        | NbtTag::Long(_)
        | NbtTag::Float(_)
        | NbtTag::Double(_) => Ok(snbt_colorful_display(tag, 0).get_text()),
        _ => Err(ERROR_EXPECTED_VALUE.create_without_context(snbt_colorful_display(tag, 0))),
    }
}

fn substring(input: &str, start: i32, end: Option<i32>) -> Result<String, CommandSyntaxError> {
    let len = input.chars().count() as i32;
    let abs_start = if start >= 0 { start } else { len + start };
    let abs_end = match end {
        Some(e) => {
            if e >= 0 {
                e
            } else {
                len + e
            }
        }
        None => len,
    };
    if abs_start >= 0 && abs_end <= len && abs_start <= abs_end {
        let chars: Vec<char> = input.chars().collect();
        Ok(chars[(abs_start as usize)..(abs_end as usize)]
            .iter()
            .collect())
    } else {
        Err(ERROR_INVALID_SUBSTRING.create_without_context(
            TextComponent::text(start.to_string()),
            TextComponent::text(end.unwrap_or(len).to_string()),
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Entity,
    Block,
    Storage,
}

impl TargetKind {
    /// The name of the argument that selects the data, as in the vanilla data providers.
    fn argument_name(self, prefix: &str) -> String {
        match self {
            Self::Entity | Self::Storage => prefix.to_string(),
            Self::Block => format!("{prefix}Pos"),
        }
    }

    pub fn access(
        &self,
        context: &CommandContext,
        prefix: &str,
    ) -> Result<Box<dyn DataAccessor>, CommandSyntaxError> {
        let name = &self.argument_name(prefix);
        match self {
            Self::Entity => {
                let entity = EntityArgumentType::get_entity(context, name)?;
                Ok(Box::new(EntityDataAccessor::new(entity)))
            }
            Self::Block => {
                let pos = BlockPosArgumentType::get_block_pos(context, name)?;
                let world = context.world().clone();
                let accessor = BlockDataAccessor::new(pos, world)?;
                Ok(Box::new(accessor))
            }
            Self::Storage => {
                let id = context.get_argument::<pumpkin_util::identifier::Identifier>(name)?;
                let server = context.server().clone();
                Ok(Box::new(StorageDataAccessor::new(id.to_string(), server)))
            }
        }
    }
}

// ---------------- EXECUTION LOGIC ----------------

fn execute_get(
    context: &CommandContext,
    target_kind: TargetKind,
    has_path: bool,
    has_scale: bool,
) -> CommandExecutorResult {
    let accessor = target_kind.access(context, "target")?;
    if !has_path {
        let data = accessor.get_data()?;
        context
            .source
            .send_feedback(accessor.get_print_success(&NbtTag::Compound(data)), false);
        return Ok(1);
    }

    let path = context.get_argument::<NbtPath>("path")?;
    if has_scale {
        let scale = DoubleArgumentType::get(context, "scale")?;
        let tag = get_single_tag(path, accessor.as_ref())?;
        let num = match &tag {
            NbtTag::Byte(b) => *b as f64,
            NbtTag::Short(s) => *s as f64,
            NbtTag::Int(i) => *i as f64,
            NbtTag::Long(l) => *l as f64,
            NbtTag::Float(f) => *f as f64,
            NbtTag::Double(d) => *d,
            _ => {
                return Err(ERROR_GET_NOT_NUMBER
                    .create_without_context(TextComponent::text(path.as_str().to_string())));
            }
        };
        let result = (num * scale).floor() as i32;
        context.source.send_feedback(
            accessor.get_print_scaled_success(path, scale, result),
            false,
        );
        return Ok(result);
    }

    let tag = get_single_tag(path, accessor.as_ref())?;
    let result = match &tag {
        NbtTag::Byte(b) => *b as i32,
        NbtTag::Short(s) => *s as i32,
        NbtTag::Int(i) => *i,
        // `Mth.floor` of the double value, which saturates.
        NbtTag::Long(l) => *l as f64 as i32,
        NbtTag::Float(f) => f.floor() as i32,
        NbtTag::Double(d) => d.floor() as i32,
        NbtTag::ByteArray(arr) => arr.len() as i32,
        NbtTag::IntArray(arr) => arr.len() as i32,
        NbtTag::LongArray(arr) => arr.len() as i32,
        NbtTag::String(s) => s.encode_utf16().count() as i32,
        NbtTag::List(list) => list.len() as i32,
        NbtTag::Compound(compound) => compound.child_tags.len() as i32,
        NbtTag::End => {
            return Err(ERROR_GET_NON_EXISTENT
                .create_without_context(TextComponent::text(path.as_str().to_string())));
        }
    };
    context
        .source
        .send_feedback(accessor.get_print_success(&tag), false);
    Ok(result)
}

fn execute_merge(context: &CommandContext, target_kind: TargetKind) -> CommandExecutorResult {
    let accessor = target_kind.access(context, "target")?;
    let nbt = NbtCompoundArgumentType::get(context, "nbt")?.clone();
    if is_too_deep(&NbtTag::Compound(nbt.clone()), 0) {
        return Err(ERROR_DATA_TOO_DEEP.create_without_context());
    }
    let old = accessor.get_data()?;
    let mut updated = old.clone();
    merge_compound(&mut updated, &nbt);
    if old == updated {
        return Err(ERROR_MERGE_UNCHANGED.create_without_context());
    }
    accessor.set_data(&updated)?;
    context
        .source
        .send_feedback(accessor.get_modified_success(), true);
    Ok(1)
}

fn execute_remove(context: &CommandContext, target_kind: TargetKind) -> CommandExecutorResult {
    let accessor = target_kind.access(context, "target")?;
    let path = context.get_argument::<NbtPath>("path")?;
    let mut data = accessor.get_data()?;
    let mut root = NbtTag::Compound(data.clone());
    let count = path.remove(&mut root);
    if count == 0 {
        return Err(ERROR_MERGE_UNCHANGED.create_without_context());
    }
    if let NbtTag::Compound(new_compound) = root {
        data = new_compound;
    }
    accessor.set_data(&data)?;
    context
        .source
        .send_feedback(accessor.get_modified_success(), true);
    Ok(count)
}

#[derive(Clone, Copy)]
pub enum ModifyMode {
    Insert(i32),
    Prepend,
    Append,
    Set,
    Merge,
}

#[derive(Clone, Copy)]
pub enum SourceMode {
    From {
        has_path: bool,
    },
    String {
        has_path: bool,
        has_start: bool,
        has_end: bool,
    },
    Value,
}

fn resolve_source_tags(
    context: &CommandContext,
    source_kind: Option<TargetKind>,
    source_mode: SourceMode,
) -> Result<Vec<NbtTag>, CommandSyntaxError> {
    match source_mode {
        SourceMode::Value => {
            let val = NbtTagArgumentType::get(context, "value")?.clone();
            Ok(vec![val])
        }
        SourceMode::From { has_path } => {
            let source_accessor = source_kind.unwrap().access(context, "source")?;
            let data = source_accessor.get_data()?;
            if has_path {
                let source_path = context.get_argument::<NbtPath>("sourcePath")?;
                source_path.get(&NbtTag::Compound(data))
            } else {
                Ok(vec![NbtTag::Compound(data)])
            }
        }
        SourceMode::String {
            has_path,
            has_start,
            has_end,
        } => {
            let source_accessor = source_kind.unwrap().access(context, "source")?;
            let data = source_accessor.get_data()?;
            let tags = if has_path {
                let source_path = context.get_argument::<NbtPath>("sourcePath")?;
                source_path.get(&NbtTag::Compound(data))?
            } else {
                vec![NbtTag::Compound(data)]
            };

            let start = if has_start {
                IntegerArgumentType::get(context, "start")?
            } else {
                0
            };
            let end = if has_end {
                Some(IntegerArgumentType::get(context, "end")?)
            } else {
                None
            };

            let mut string_tags = Vec::with_capacity(tags.len());
            for tag in tags {
                let text = get_as_text(&tag)?;
                let sub = substring(&text, start, end)?;
                string_tags.push(NbtTag::String(sub.into_boxed_str()));
            }
            Ok(string_tags)
        }
    }
}

fn execute_modify(
    context: &CommandContext,
    target_kind: TargetKind,
    modify_mode: ModifyMode,
    source_kind: Option<TargetKind>,
    source_mode: SourceMode,
) -> CommandExecutorResult {
    let target_accessor = target_kind.access(context, "target")?;
    let target_path = context.get_argument::<NbtPath>("targetPath")?;
    let mut target_data = target_accessor.get_data()?;
    let mut root = NbtTag::Compound(target_data.clone());
    let source_tags = resolve_source_tags(context, source_kind, source_mode)?;

    let result = match modify_mode {
        ModifyMode::Insert(idx) => target_path.insert(idx, &mut root, &source_tags)?,
        ModifyMode::Prepend => target_path.insert(0, &mut root, &source_tags)?,
        ModifyMode::Append => target_path.insert(-1, &mut root, &source_tags)?,
        ModifyMode::Set => {
            let last_tag = source_tags.last().cloned().unwrap_or(NbtTag::End);
            target_path.set(&mut root, last_tag)?
        }
        ModifyMode::Merge => {
            let mut combined = NbtCompound::new();
            for tag in &source_tags {
                if is_too_deep(tag, 0) {
                    return Err(ERROR_DATA_TOO_DEEP.create_without_context());
                }
                if let NbtTag::Compound(c) = tag {
                    merge_compound(&mut combined, c);
                } else {
                    return Err(
                        ERROR_EXPECTED_OBJECT.create_without_context(snbt_colorful_display(tag, 0))
                    );
                }
            }

            target_path.merge(&mut root, &combined)?.ok_or_else(|| {
                ERROR_EXPECTED_OBJECT
                    .create_without_context(TextComponent::text(target_path.as_str().to_string()))
            })?
        }
    };

    if result == 0 {
        return Err(ERROR_MERGE_UNCHANGED.create_without_context());
    }

    if let NbtTag::Compound(new_compound) = root {
        target_data = new_compound;
    }
    target_accessor.set_data(&target_data)?;
    context
        .source
        .send_feedback(target_accessor.get_modified_success(), true);
    Ok(result)
}

// ---------------- EXECUTOR STRUCTS ----------------

struct GetExecutor {
    target_kind: TargetKind,
    has_path: bool,
    has_scale: bool,
}

impl CommandExecutor for GetExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        execute_get(context, self.target_kind, self.has_path, self.has_scale)
    }
}

struct MergeExecutor {
    target_kind: TargetKind,
}

impl CommandExecutor for MergeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        execute_merge(context, self.target_kind)
    }
}

struct RemoveExecutor {
    target_kind: TargetKind,
}

impl CommandExecutor for RemoveExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        execute_remove(context, self.target_kind)
    }
}

struct ModifyExecutor {
    target_kind: TargetKind,
    modify_mode: ModifyMode,
    source_kind: Option<TargetKind>,
    source_mode: SourceMode,
}

impl CommandExecutor for ModifyExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let modify_mode = match self.modify_mode {
            ModifyMode::Insert(_) => {
                let idx = IntegerArgumentType::get(context, "index")?;
                ModifyMode::Insert(idx)
            }
            other => other,
        };
        execute_modify(
            context,
            self.target_kind,
            modify_mode,
            self.source_kind,
            self.source_mode,
        )
    }
}

// ---------------- REGISTRATION ----------------

const ALL_TARGET_KINDS: [(TargetKind, &str); 3] = [
    (TargetKind::Entity, "entity"),
    (TargetKind::Block, "block"),
    (TargetKind::Storage, "storage"),
];

fn make_target_arg(kind: TargetKind, prefix: &str) -> RequiredArgumentBuilder {
    let name = kind.argument_name(prefix);
    match kind {
        TargetKind::Entity => argument(name, EntityArgumentType::Entity),
        TargetKind::Block => argument(name, BlockPosArgumentType),
        TargetKind::Storage => argument(name, IdentifierArgumentType),
    }
}

/// Adds the sources of `/data modify` (`value`, `from` and `string`) below `parent`.
fn with_modify_sources<B: ArgumentBuilder>(
    parent: B,
    target_kind: TargetKind,
    modify_mode: ModifyMode,
) -> B {
    let executor = |source_kind, source_mode| ModifyExecutor {
        target_kind,
        modify_mode,
        source_kind,
        source_mode,
    };

    let mut parent =
        parent.then(literal("value").then(
            argument("value", NbtTagArgumentType).executes(executor(None, SourceMode::Value)),
        ));
    for (source_kind, source_name) in ALL_TARGET_KINDS {
        let from = |has_path| executor(Some(source_kind), SourceMode::From { has_path });
        let string = |has_path, has_start, has_end| {
            executor(
                Some(source_kind),
                SourceMode::String {
                    has_path,
                    has_start,
                    has_end,
                },
            )
        };

        // from <source> [<sourcePath>]
        parent = parent.then(
            literal("from").then(
                literal(source_name).then(
                    make_target_arg(source_kind, "source")
                        .executes(from(false))
                        .then(argument("sourcePath", NbtPathArgumentType).executes(from(true))),
                ),
            ),
        );
        // string <source> [<sourcePath>] [<start>] [<end>]
        parent = parent.then(
            literal("string").then(
                literal(source_name).then(
                    make_target_arg(source_kind, "source")
                        .executes(string(false, false, false))
                        .then(
                            argument("sourcePath", NbtPathArgumentType)
                                .executes(string(true, false, false))
                                .then(
                                    argument("start", IntegerArgumentType::any())
                                        .executes(string(true, true, false))
                                        .then(
                                            argument("end", IntegerArgumentType::any())
                                                .executes(string(true, true, true)),
                                        ),
                                ),
                        ),
                ),
            ),
        );
    }
    parent
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(data_command().requires(PERMISSION));
}

fn data_command() -> CommandArgumentBuilder {
    let mut data_cmd = command("data", DESCRIPTION);

    // The subcommands repeat for every kind of target; `then` merges them.
    for (target_kind, name) in ALL_TARGET_KINDS {
        let get = |has_path, has_scale| GetExecutor {
            target_kind,
            has_path,
            has_scale,
        };
        let mut target_path = argument("targetPath", NbtPathArgumentType).then(
            literal("insert").then(with_modify_sources(
                argument("index", IntegerArgumentType::any()),
                target_kind,
                ModifyMode::Insert(0),
            )),
        );
        for (mode_name, mode) in [
            ("prepend", ModifyMode::Prepend),
            ("append", ModifyMode::Append),
            ("set", ModifyMode::Set),
            ("merge", ModifyMode::Merge),
        ] {
            target_path =
                target_path.then(with_modify_sources(literal(mode_name), target_kind, mode));
        }

        data_cmd = data_cmd
            // data merge <target> <nbt>
            .then(
                literal("merge").then(
                    literal(name).then(
                        make_target_arg(target_kind, "target").then(
                            argument("nbt", NbtCompoundArgumentType)
                                .executes(MergeExecutor { target_kind }),
                        ),
                    ),
                ),
            )
            // data get <target> [<path>] [<scale>]
            .then(
                literal("get").then(
                    literal(name).then(
                        make_target_arg(target_kind, "target")
                            .executes(get(false, false))
                            .then(
                                argument("path", NbtPathArgumentType)
                                    .executes(get(true, false))
                                    .then(
                                        argument("scale", DoubleArgumentType::any())
                                            .executes(get(true, true)),
                                    ),
                            ),
                    ),
                ),
            )
            // data remove <target> <path>
            .then(literal("remove").then(literal(name).then(
                make_target_arg(target_kind, "target").then(
                    argument("path", NbtPathArgumentType).executes(RemoveExecutor { target_kind }),
                ),
            )))
            // data modify <target> <targetPath> <mode> <source>
            .then(literal("modify").then(
                literal(name).then(make_target_arg(target_kind, "target").then(target_path)),
            ));
    }

    data_cmd
}

#[cfg(test)]
mod tests {
    use super::{
        NbtPathArgumentType, NbtTagArgumentType, data_command, java_decimal, snbt_colorful_display,
    };
    use crate::command::argument_types::argument_type::ArgumentType;
    use crate::command::context::command_source::CommandSource;
    use crate::command::node::dispatcher::CommandDispatcher;
    use crate::command::node::tree::ROOT_NODE_ID;
    use crate::command::string_reader::StringReader;
    use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};

    /// Every subcommand takes an entity, a block or a storage. Literals of the same name once
    /// replaced each other, which left only the last kind.
    #[test]
    fn every_target_and_source_parses() {
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(data_command());
        // Parsing an entity needs a server for the permission check, so the nodes are followed by
        // name: every path below has to end in one that can be executed.
        let assert_executes = |path: &str| {
            let mut node = ROOT_NODE_ID;
            for name in path.split(' ') {
                node = *dispatcher.tree[node]
                    .children_ref()
                    .get(name)
                    .unwrap_or_else(|| panic!("no `{name}` in `{path}`"));
            }
            assert!(dispatcher.tree[node].command().is_some(), "{path}");
        };
        for target in ["entity target", "block targetPos", "storage target"] {
            assert_executes(&format!("data get {target}"));
            assert_executes(&format!("data get {target} path"));
            assert_executes(&format!("data get {target} path scale"));
            assert_executes(&format!("data merge {target} nbt"));
            assert_executes(&format!("data remove {target} path"));
            for mode in ["insert index", "prepend", "append", "set", "merge"] {
                let modify = format!("data modify {target} targetPath {mode}");
                assert_executes(&format!("{modify} value value"));
                for source in ["entity source", "block sourcePos", "storage source"] {
                    assert_executes(&format!("{modify} from {source}"));
                    assert_executes(&format!("{modify} from {source} sourcePath"));
                    assert_executes(&format!("{modify} string {source}"));
                    assert_executes(&format!("{modify} string {source} sourcePath start end"));
                }
            }
        }

        let unread = |input: &str| {
            let parsed = dispatcher.parse_input(input, &CommandSource::dummy());
            parsed.reader.remaining_length()
        };
        assert_eq!(unread("data get block ~ ~1 ~ a.b[0] 2.5"), 0);
        assert_eq!(unread("data modify block 1 2 3 a insert -1 value {c:2}"), 0);
        assert_eq!(
            unread("data modify storage a:b c set string block 1 2 3 d 1 -1"),
            0
        );
        assert!(unread("data modify storage a:b c insert value 1") > 0);
    }

    fn plain(tag: &NbtTag) -> String {
        snbt_colorful_display(tag, 0).get_text()
    }

    /// `TextComponentTagVisitor.visitList`/`visitCompound` fold at depth 64. The merge ignored
    /// the depth, so deeply nested data was expanded in full.
    #[test]
    fn nesting_folds_at_vanilla_max_depth() {
        let nest =
            |levels: usize| (0..levels).fold(NbtTag::Int(7), |inner, _| NbtTag::List(vec![inner]));
        assert_eq!(
            plain(&nest(64)),
            format!("{}7{}", "[".repeat(64), "]".repeat(64))
        );
        assert_eq!(
            plain(&nest(65)),
            format!("{}<...>{}", "[".repeat(65), "]".repeat(65))
        );
        assert_eq!(plain(&nest(200)), plain(&nest(65)));

        let mut compound = NbtTag::Int(7);
        for _ in 0..65 {
            let mut outer = NbtCompound::new();
            outer.put("a", compound);
            compound = NbtTag::Compound(outer);
        }
        assert!(plain(&compound).contains("{<...>}"));
        // An empty container is shown as such at any depth.
        let deep_empty = (0..64).fold(NbtTag::List(vec![]), |inner, _| NbtTag::List(vec![inner]));
        assert!(!plain(&deep_empty).contains("<...>"));
    }

    /// `StringTag.quoteAndEscape`.
    #[test]
    fn strings_are_quoted_and_escaped() {
        let show = |value: &str| plain(&NbtTag::String(value.into()));
        assert_eq!(show("plain"), r#""plain""#);
        assert_eq!(show(r"a\b"), r#""a\\b""#);
        assert_eq!(show("a\nb\t\r\x0c\x08\x01"), r#""a\nb\t\r\f\b\x01""#);
        // The other quote is used when the string holds one; only clashes are escaped.
        assert_eq!(show(r#"say "hi""#), r#"'say "hi"'"#);
        assert_eq!(show("it's"), r#""it's""#);
        assert_eq!(show(r#"it's "x""#), r#""it's \"x\"""#);
    }

    /// `/data ... merge` keeps what the source does not mention, at every level.
    #[test]
    fn merging_keeps_other_keys() {
        let tag = |snbt: &str| {
            ArgumentType::<CommandSource>::parse(&NbtTagArgumentType, &mut StringReader::new(snbt))
                .expect("valid SNBT")
        };
        let NbtTag::Compound(source) = tag("{count:5,components:{b:2}}") else {
            panic!("expected a compound");
        };
        for (path, root, expected) in [
            (
                "Item",
                "{Item:{id:\"a\",components:{a:1}},x:1}",
                "{Item:{id:\"a\",count:5,components:{a:1,b:2}},x:1}",
            ),
            (
                "l[]",
                "{l:[{n:1},{n:2,count:0}]}",
                "{l:[{n:1,count:5,components:{b:2}},{n:2,count:5,components:{b:2}}]}",
            ),
            (
                "l[{id:\"x\"}]",
                "{l:[{id:\"y\"}]}",
                "{l:[{id:\"y\"},{id:\"x\",count:5,components:{b:2}}]}",
            ),
            (
                "o{id:\"x\"}",
                "{}",
                "{o:{id:\"x\",count:5,components:{b:2}}}",
            ),
            ("new", "{}", "{new:{count:5,components:{b:2}}}"),
            ("{}", "{y:1}", "{y:1,count:5,components:{b:2}}"),
        ] {
            let path = ArgumentType::<CommandSource>::parse(
                &NbtPathArgumentType,
                &mut StringReader::new(path),
            )
            .expect("valid path");
            let mut root = tag(root);
            assert!(
                path.merge(&mut root, &source)
                    .unwrap()
                    .is_some_and(|n| n > 0)
            );
            assert_eq!(root, tag(expected));
            assert_eq!(path.merge(&mut root, &source).unwrap(), Some(0));
        }
        let path =
            ArgumentType::<CommandSource>::parse(&NbtPathArgumentType, &mut StringReader::new("x"))
                .expect("valid path");
        assert_eq!(path.merge(&mut tag("{x:1}"), &source).unwrap(), None);
    }

    #[test]
    fn keys_numbers_and_arrays_match_vanilla() {
        let mut compound = NbtCompound::new();
        compound.put("minecraft:b", NbtTag::Double(1.0));
        compound.put("a", NbtTag::Float(0.5));
        assert_eq!(
            plain(&NbtTag::Compound(compound)),
            r#"{a: 0.5f, "minecraft:b": 1.0d}"#
        );
        assert_eq!(plain(&NbtTag::IntArray(vec![1, 2])), "[I; 1, 2]");
        assert!(plain(&NbtTag::LongArray(vec![0; 129])).ends_with("0L,<...>]"));

        let java = |v: f64| java_decimal(v.abs(), format!("{v:?}"), format!("{v:E}"));
        assert_eq!(java(1.0e10), "1.0E10");
        assert_eq!(java(-1.25e-5), "-1.25E-5");
        assert_eq!(java(1234567.0), "1234567.0");
        assert_eq!(java(0.001), "0.001");
        assert_eq!(java(-0.0), "-0.0");
    }
}

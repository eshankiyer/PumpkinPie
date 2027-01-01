#![allow(
    clippy::too_many_lines,
    clippy::collapsible_if,
    clippy::unnecessary_wraps,
    clippy::significant_drop_in_scrutinee,
    clippy::nonminimal_bool,
    clippy::if_not_else,
    clippy::explicit_auto_deref,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::match_same_arms,
    clippy::struct_excessive_bools
)]

use crate::command::argument_builder::{
    ArgumentBuilder, LiteralArgumentBuilder, argument, command, literal,
};
use crate::command::argument_types::block_predicate::{
    BlockPredicateArgumentType, BlockPredicateExt,
};
use crate::command::argument_types::coordinates::block_pos::BlockPosArgumentType;
use crate::command::argument_types::coordinates::block_pos::NOT_LOADED_ERROR_TYPE;
use crate::command::argument_types::coordinates::rotation::RotationArgumentType;
use crate::command::argument_types::coordinates::swizzle::SwizzleArgumentType;
use crate::command::argument_types::coordinates::vec3::Vec3ArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::entity_anchor::EntityAnchorArgumentType;
use crate::command::argument_types::function::{FunctionArgumentType, FunctionId};
use crate::command::argument_types::heightmap::HeightmapTypeArgumentType;
use crate::command::argument_types::identifier::IdentifierArgumentType;
use crate::command::argument_types::nbt_path::{NbtPath, NbtPathArgumentType};
use crate::command::argument_types::objective::ObjectiveArgumentType;
use crate::command::argument_types::range::{FloatRangeArgumentType, IntRangeArgumentType};
use crate::command::argument_types::resource::{ENTITY_TYPE_ARGUMENT, ResourceArgument};
use crate::command::argument_types::resource_key::{BIOME_REGISTRY, ResourceKeyArgument};
use crate::command::argument_types::resource_or_tag::{ResourceOrTag, ResourceOrTagArgument};
use crate::command::argument_types::score_holder::ScoreHolderArgumentType;
use crate::command::commands::data::{
    BlockDataAccessor, DataAccessor, EntityDataAccessor, StorageDataAccessor,
};
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::attached::{CommandNodeId, NodeId};
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::tree::Tree;
use crate::command::node::{RedirectModifier, Redirection};
use crate::data::datapack::ExecuteFunctionError;
use crate::entity::EntityBase;
use crate::entity::item::ItemEntity;
use crate::entity::mob::Mob;
use crate::entity::mob::vex::VexEntity;
use crate::entity::projectile::evoker_fangs::EvokerFangsEntity;
use crate::entity::projectile::projectile_owner_id;
use crate::entity::r#type::from_type;
use crate::entity::vehicle::boat::BoatEntity;
use crate::entity::vehicle::chest_boat::ChestBoatEntity;
use crate::world::scoreboard::Scoreboard;
use crate::world::stopwatches::Stopwatches;
use pumpkin_data::biome::Biome;
use pumpkin_data::tag::{self, RegistryKey};
use pumpkin_data::{Block, translation};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::PermissionLvl;
use pumpkin_util::identifier::Identifier;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;
use std::sync::Arc;
use uuid::Uuid;

const DESCRIPTION: &str = "Execute a command with a modified context.";
const PERMISSION: &str = "minecraft:command.execute";

static ERROR_INVALID_DIMENSION: CommandErrorType<1> =
    CommandErrorType::new("argument.dimension.invalid", "argument.dimension.invalid");

static ERROR_CONDITIONAL_FAILED: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_EXECUTE_CONDITIONAL_FAIL,
    translation::java::COMMANDS_EXECUTE_CONDITIONAL_FAIL,
);

static ERROR_CONDITIONAL_FAILED_COUNT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_EXECUTE_CONDITIONAL_FAIL_COUNT,
    translation::java::COMMANDS_EXECUTE_CONDITIONAL_FAIL_COUNT,
);

static DIMENSION_REGISTRY: &Identifier = &Identifier::vanilla_static("dimension");

static ERROR_FUNCTION_INSTANTIATION_FAILURE: CommandErrorType<2> = CommandErrorType::new(
    pumpkin_data::translation::java::COMMANDS_EXECUTE_FUNCTION_INSTANTIATIONFAILURE,
    pumpkin_data::translation::java::COMMANDS_EXECUTE_FUNCTION_INSTANTIATIONFAILURE,
);

fn execute_as_modifier(context: &CommandContext) -> crate::command::node::RedirectModifierResult {
    let targets = EntityArgumentType::get_optional_entities(context, "targets")?;
    let mut sources = Vec::new();
    for target in targets {
        let mut source = context.source.as_ref().clone();
        let display_name = target.get_display_name();
        let name = target.get_name().get_text();
        source.entity = Some(target.clone());
        source.name = name;
        source.display_name = display_name;
        sources.push(Arc::new(source));
    }
    Ok(sources)
}

fn execute_at_modifier(context: &CommandContext) -> crate::command::node::RedirectModifierResult {
    let targets = EntityArgumentType::get_optional_entities(context, "targets")?;
    let mut sources = Vec::new();
    for target in targets {
        let entity = target.get_entity();
        let mut source = context.source.as_ref().clone();
        source.position = entity.pos.load();
        source.rotation = entity.rotation_vector();
        source.world = Some(entity.world.load().clone());
        sources.push(Arc::new(source));
    }
    Ok(sources)
}

fn execute_in_modifier(context: &CommandContext) -> crate::command::node::RedirectModifierResult {
    let dimension_key = ResourceKeyArgument::get_registry_key(
        context,
        "dimension",
        &Identifier::vanilla_static("dimension"),
        &ERROR_INVALID_DIMENSION,
    )?;
    let dimension_name = dimension_key.identifier.to_string();
    let server = context.server();
    let worlds = server.worlds.load();
    let target_world = worlds
        .iter()
        .find(|w| w.dimension.minecraft_name == dimension_name);

    target_world.map_or_else(
        || Err(ERROR_INVALID_DIMENSION.create_without_context(TextComponent::text(dimension_name))),
        |target_world| {
            let mut source = context.source.as_ref().clone();
            source.world = Some(target_world.clone());
            Ok(vec![Arc::new(source)])
        },
    )
}

fn execute_positioned_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let pos = Vec3ArgumentType::get_vector3(context, "pos")?;
    let mut source = context.source.as_ref().clone();
    source.position = pos;
    Ok(vec![Arc::new(source)])
}

fn execute_positioned_as_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let targets = EntityArgumentType::get_optional_entities(context, "targets")?;
    let mut sources = Vec::new();
    for target in targets {
        let mut source = context.source.as_ref().clone();
        source.position = target.get_entity().pos.load();
        sources.push(Arc::new(source));
    }
    Ok(sources)
}

/// Ported from vanilla `ExecuteCommand.executeOver`
/// (`net/minecraft/server/commands/ExecuteCommand.java:192-203`): moves the source
/// to the Y of the given heightmap type at the source's current X/Z, erroring when
/// the containing chunk is not loaded.
fn execute_positioned_over_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let heightmap_type = HeightmapTypeArgumentType::get(context, "heightmap")?;
    let world = context.source.world();
    let x = context.source.position.x.floor() as i32;
    let z = context.source.position.z.floor() as i32;
    // Vanilla throws `BlockPosArgument.ERROR_NOT_LOADED` from `level.hasChunk`
    // (`net/minecraft/server/commands/ExecuteCommand.java:197-199`).
    if !world.is_loaded(&BlockPos::new(x, world.min_y, z)) {
        return Err(NOT_LOADED_ERROR_TYPE.create_without_context());
    }
    let height = world.get_heightmap_height(heightmap_type, x, z);
    let mut source = context.source.as_ref().clone();
    source.position.y = f64::from(height);
    Ok(vec![Arc::new(source)])
}

fn execute_rotated_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let rot_coords = RotationArgumentType::get(context, "rotation")?;
    let rot = rot_coords.rotation(&context.source);
    let mut source = context.source.as_ref().clone();
    source.rotation = rot;
    Ok(vec![Arc::new(source)])
}

fn execute_rotated_as_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let targets = EntityArgumentType::get_optional_entities(context, "targets")?;
    let mut sources = Vec::new();
    for target in targets {
        let entity = target.get_entity();
        let mut source = context.source.as_ref().clone();
        source.rotation = entity.rotation_vector();
        sources.push(Arc::new(source));
    }
    Ok(sources)
}

fn execute_align_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let swizzle = SwizzleArgumentType::get(context, "axes")?;
    let mut source = context.source.as_ref().clone();

    source.position = swizzle.align(source.position);

    Ok(vec![Arc::new(source)])
}

fn execute_anchored_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let anchor = EntityAnchorArgumentType::get(context, "anchor")?;
    let mut source = context.source.as_ref().clone();
    source.entity_anchor = anchor;
    Ok(vec![Arc::new(source)])
}

fn execute_facing_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let pos = Vec3ArgumentType::get_vector3(context, "pos")?;
    let source = context.source.as_ref().clone();
    Ok(vec![Arc::new(source.with_looking_at_pos(pos))])
}

fn execute_facing_entity_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let targets = EntityArgumentType::get_optional_entities(context, "targets")?;
    let anchor = EntityAnchorArgumentType::get(context, "anchor")?;
    let mut sources = Vec::new();

    for target in targets {
        let source = context.source.as_ref().clone();
        sources.push(Arc::new(source.with_looking_at_entity(&target, anchor)));
    }
    Ok(sources)
}

/// What a condition found out about its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Condition {
    Met(bool),
    /// A condition that counts what it matched. `None` is no match; `if blocks ... masked` also
    /// matches an area without a single block to compare.
    Counted(Option<i32>),
}

impl Condition {
    const fn from_count(count: usize) -> Self {
        Self::Counted(if count == 0 { None } else { Some(count as i32) })
    }

    const fn is_met(self) -> bool {
        matches!(self, Self::Met(true) | Self::Counted(Some(_)))
    }

    /// The result of an `execute` command that ends in this condition.
    fn result(self, expected: bool) -> Result<(i32, TextComponent), CommandSyntaxError> {
        match self {
            Self::Counted(Some(count)) if expected => Ok((
                count,
                TextComponent::translate_cross(
                    translation::java::COMMANDS_EXECUTE_CONDITIONAL_PASS_COUNT,
                    translation::java::COMMANDS_EXECUTE_CONDITIONAL_PASS_COUNT,
                    [TextComponent::text(count.to_string())],
                ),
            )),
            Self::Counted(Some(count)) => Err(ERROR_CONDITIONAL_FAILED_COUNT
                .create_without_context(TextComponent::text(count.to_string()))),
            _ if self.is_met() == expected => Ok((
                1,
                TextComponent::translate_cross(
                    translation::java::COMMANDS_EXECUTE_CONDITIONAL_PASS,
                    translation::java::COMMANDS_EXECUTE_CONDITIONAL_PASS,
                    [],
                ),
            )),
            _ => Err(ERROR_CONDITIONAL_FAILED.create_without_context()),
        }
    }
}

type ConditionTest = fn(&CommandContext) -> Result<Condition, CommandSyntaxError>;

/// `ExecuteCommand.addConditional`: the condition decides whether the command goes on, and may
/// also end it.
fn add_condition<B: ArgumentBuilder>(builder: B, expected: bool, test: ConditionTest) -> B {
    builder
        .fork(
            Redirection::Root,
            RedirectModifier::Custom(Arc::new(move |context: &CommandContext| {
                Ok(if test(context)?.is_met() == expected {
                    vec![context.source.clone()]
                } else {
                    vec![]
                })
            })),
        )
        .executes(move |context: &CommandContext| {
            let (result, message) = test(context)?.result(expected)?;
            context.source.send_feedback(message, false);
            Ok(result)
        })
}

fn check_entity(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let targets = EntityArgumentType::get_optional_entities(context, "targets")?;
    Ok(Condition::from_count(targets.len()))
}

fn check_block(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let pos = BlockPosArgumentType::get_loaded_block_pos(context, "pos")?;
    let predicate = BlockPredicateArgumentType::get(context, "block")?;
    Ok(Condition::Met(predicate.test(context.source.world(), &pos)))
}

fn check_loaded(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let pos = BlockPosArgumentType::get_block_pos(context, "pos")?;
    Ok(Condition::Met(context.source.world().is_loaded(&pos)))
}

fn check_dimension(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let dimension_key = ResourceKeyArgument::get_registry_key(
        context,
        "dimension",
        &Identifier::vanilla_static("dimension"),
        &ERROR_INVALID_DIMENSION,
    )?;
    let dimension_name = dimension_key.identifier.to_string();
    Ok(Condition::Met(
        context.source.world().dimension.minecraft_name == dimension_name,
    ))
}

fn map_function_condition_error(
    error: ExecuteFunctionError,
    function: &FunctionId,
) -> CommandSyntaxError {
    match error {
        ExecuteFunctionError::Unknown(_) | ExecuteFunctionError::NoFunctions(_) => {
            function.unknown_error()
        }
        ExecuteFunctionError::InstantiationFailure {
            function_id,
            reason,
        } => ERROR_FUNCTION_INSTANTIATION_FAILURE
            .create_without_context(TextComponent::text(function_id), reason),
    }
}

/// The value the function returned, which is 0 for `return fail` or without any `return`.
const fn function_condition_matches(result: i32, expected: bool) -> bool {
    (result != 0) == expected
}

/// Implements the function branch of vanilla `ExecuteCommand.scheduleFunctionConditionsAndTest`
/// (`ExecuteCommand.java:652-657,1057-1113`) using the existing datapack function executor.
fn execute_function_modifier(
    context: &CommandContext,
    expected: bool,
) -> crate::command::node::RedirectModifierResult {
    let function = FunctionArgumentType::get(context, "name")?;
    let result = context
        .server()
        .datapack_manager
        .execute_function_condition(context.server(), &context.source, &function.to_string());
    // `ExecuteCommand.java:1078-1079`: without a function to run, neither `if` nor `unless`
    // continues, and there is no error.
    if matches!(result, Err(ExecuteFunctionError::NoFunctions(_))) {
        return Ok(vec![]);
    }
    let result = result.map_err(|error| map_function_condition_error(error, function))?;

    // Without a result the function was cut off by the command limit.
    if result.is_some_and(|value| function_condition_matches(value.result_value(), expected)) {
        Ok(vec![context.source.clone()])
    } else {
        Ok(vec![])
    }
}

fn check_biome(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let pos = BlockPosArgumentType::get_loaded_block_pos(context, "pos")?;
    let Some(biome) = context.source.world().get_biome(&pos) else {
        return Ok(Condition::Met(false));
    };
    let is_biome = |name: &str| Biome::from_name(name).is_some_and(|other| other.id == biome.id);
    Ok(Condition::Met(
        match context.get_argument::<ResourceOrTag>("biome")? {
            ResourceOrTag::Resource(id) => is_biome(id.path()),
            ResourceOrTag::Tag(id) => {
                tag::get_tag_values(RegistryKey::WorldgenBiome, &id.to_string())
                    .into_iter()
                    .flatten()
                    .any(|name| is_biome(name))
            }
        },
    ))
}

fn get_score_value(
    scoreboard: &Scoreboard,
    holder: &str,
    objective: &str,
) -> Result<Option<i32>, CommandSyntaxError> {
    ObjectiveArgumentType::objective_or_error(scoreboard, objective)?;
    Ok(scoreboard
        .get_score(holder, objective)
        .map(|score| score.value.0))
}

fn get_score(
    context: &CommandContext,
    holder: &str,
    objective: &str,
) -> Result<Option<i32>, CommandSyntaxError> {
    let holder = ScoreHolderArgumentType::get_score_holder(context, holder)?.name;
    let objective = ObjectiveArgumentType::get(context, objective)?;
    let scoreboard = context
        .source
        .world()
        .scoreboard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    get_score_value(&scoreboard, &holder, objective)
}

fn check_score_range(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let range = IntRangeArgumentType::get(context, "range")?;
    let score = get_score(context, "target", "target_obj")?;
    Ok(Condition::Met(
        score.is_some_and(|score| range.matches(score)),
    ))
}

/// Compares two scores; without either one the comparison fails.
fn check_scores(
    context: &CommandContext,
    compare: fn(&i32, &i32) -> bool,
) -> Result<Condition, CommandSyntaxError> {
    let target = get_score(context, "target", "target_obj")?;
    let source = get_score(context, "source", "source_obj")?;
    Ok(Condition::Met(
        target
            .zip(source)
            .is_some_and(|(target, source)| compare(&target, &source)),
    ))
}

const SCORE_COMPARISONS: [(&str, ConditionTest); 5] = [
    ("=", |context| check_scores(context, i32::eq)),
    ("<", |context| check_scores(context, i32::lt)),
    ("<=", |context| check_scores(context, i32::le)),
    (">", |context| check_scores(context, i32::gt)),
    (">=", |context| check_scores(context, i32::ge)),
];

/// `ExecuteCommand.MAX_TEST_AREA` (`ExecuteCommand.java:129`)
const MAX_TEST_AREA: i64 = 32768;

const ERROR_AREA_TOO_LARGE: CommandErrorType<2> = CommandErrorType::new(
    pumpkin_data::translation::java::COMMANDS_EXECUTE_BLOCKS_TOOBIG,
    pumpkin_data::translation::java::COMMANDS_EXECUTE_BLOCKS_TOOBIG,
);

/// Compares two areas and counts the blocks compared, or returns `None` if they differ.
fn count_matching_blocks(
    context: &CommandContext,
    masked: bool,
) -> Result<Option<i32>, CommandSyntaxError> {
    let start = BlockPosArgumentType::get_loaded_block_pos(context, "start")?;
    let end = BlockPosArgumentType::get_loaded_block_pos(context, "end")?;
    let destination = BlockPosArgumentType::get_loaded_block_pos(context, "destination")?;

    let world = context.source.world();
    let min_x = start.0.x.min(end.0.x);
    let max_x = start.0.x.max(end.0.x);
    let min_y = start.0.y.min(end.0.y);
    let max_y = start.0.y.max(end.0.y);
    let min_z = start.0.z.min(end.0.z);
    let max_z = start.0.z.max(end.0.z);

    let span = |min: i32, max: i32| i64::from(max) - i64::from(min) + 1;
    let area = span(min_x, max_x)
        .saturating_mul(span(min_y, max_y))
        .saturating_mul(span(min_z, max_z));
    if area > MAX_TEST_AREA {
        return Err(ERROR_AREA_TOO_LARGE.create_without_context(
            TextComponent::text(MAX_TEST_AREA.to_string()),
            TextComponent::text(area.to_string()),
        ));
    }
    let block_entity_data = |pos: &BlockPos| {
        world.get_block_entity(pos).map(|block_entity| {
            let mut nbt = NbtCompound::new();
            block_entity.write_nbt(&mut nbt);
            nbt
        })
    };

    let dx = destination.0.x - min_x;
    let dy = destination.0.y - min_y;
    let dz = destination.0.z - min_z;

    let mut count = 0;
    for y in min_y..=max_y {
        for z in min_z..=max_z {
            for x in min_x..=max_x {
                let src_pos = BlockPos::new(x, y, z);
                let dst_pos = BlockPos::new(x + dx, y + dy, z + dz);
                let (src_block, src_state) = world.get_block_and_state_id(&src_pos);

                if masked && src_block == &Block::AIR {
                    continue;
                }
                if src_state != world.get_block_state_id(&dst_pos) {
                    return Ok(None);
                }
                if let Some(src_data) = block_entity_data(&src_pos)
                    && block_entity_data(&dst_pos).as_ref() != Some(&src_data)
                {
                    return Ok(None);
                }
                count += 1;
            }
        }
    }
    Ok(Some(count))
}

fn check_blocks_all(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    count_matching_blocks(context, false).map(Condition::Counted)
}

fn check_blocks_masked(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    count_matching_blocks(context, true).map(Condition::Counted)
}

/// A path without a match is a failed condition, not an error.
fn count_data(
    context: &CommandContext,
    accessor: &dyn DataAccessor,
) -> Result<Condition, CommandSyntaxError> {
    let path = context.get_argument::<NbtPath>("path")?;
    let data = NbtTag::Compound(accessor.get_data()?);
    Ok(Condition::from_count(path.count_matching(&data)))
}

fn check_data_block(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let pos = BlockPosArgumentType::get_loaded_block_pos(context, "pos")?;
    count_data(
        context,
        &BlockDataAccessor::new(pos, context.source.world().clone())?,
    )
}

fn check_data_entity(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let entity = EntityArgumentType::get_entity(context, "target")?;
    count_data(context, &EntityDataAccessor::new(entity))
}

fn check_data_storage(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let id = context.get_argument::<Identifier>("id")?;
    count_data(
        context,
        &StorageDataAccessor::new(id.to_string(), context.server().clone()),
    )
}

fn check_stopwatch(context: &CommandContext) -> Result<Condition, CommandSyntaxError> {
    let id = context.get_argument::<Identifier>("id")?;
    let range = FloatRangeArgumentType::get(context, "range")?;
    let stopwatches = context
        .server()
        .stopwatches
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let id_str = id.to_string();
    let Some(stopwatch) = stopwatches.get(&id_str) else {
        return Err(crate::command::commands::stopwatch::ERROR_DOES_NOT_EXIST
            .create_without_context(TextComponent::text(id_str)));
    };
    let now = Stopwatches::current_time();
    let elapsed = stopwatch.elapsed_seconds(now);
    Ok(Condition::Met(range.matches(elapsed)))
}

fn execute_summon_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let entity_type = ResourceArgument::get_summonable_entity_type(context, "entity_type")?;
    let entity = from_type(
        entity_type,
        context.source.position,
        context.source.world(),
        Uuid::new_v4(),
    );
    context.source.world().spawn_entity(entity.clone());
    let mut source = context.source.as_ref().clone();
    source.entity = Some(entity);
    Ok(vec![Arc::new(source)])
}

fn execute_on_owner_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let mut sources = Vec::new();
    if let Some(ref entity) = context.source.entity {
        let world = context.source.world();
        if let Some(mob) = entity.get_mob() {
            if let Some(owner_uuid) = mob.get_owner_uuid() {
                if let Some(owner) = world.get_player_by_uuid(owner_uuid) {
                    let mut source = context.source.as_ref().clone();
                    let name = owner.get_name().get_text();
                    let display_name = owner.get_display_name();
                    source.entity = Some(owner);
                    source.name = name;
                    source.display_name = display_name;
                    sources.push(Arc::new(source));
                }
            }
        }
    }
    Ok(sources)
}

fn execute_on_leasher_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let mut sources = Vec::new();
    if let Some(ref entity) = context.source.entity {
        if let Some(leasher) = entity
            .get_entity()
            .leashed_to
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            let mut source = context.source.as_ref().clone();
            let name = leasher.get_name().get_text();
            let display_name = leasher.get_display_name();
            source.entity = Some(leasher);
            source.name = name;
            source.display_name = display_name;
            sources.push(Arc::new(source));
        }
    }
    Ok(sources)
}

fn execute_on_target_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let mut sources = Vec::new();
    if let Some(ref entity) = context.source.entity {
        if let Some(mob) = entity.get_mob() {
            if let Some(target) = mob.get_mob_entity().get_target() {
                let mut source = context.source.as_ref().clone();
                let name = target.get_name().get_text();
                let display_name = target.get_display_name();
                source.entity = Some(target);
                source.name = name;
                source.display_name = display_name;
                sources.push(Arc::new(source));
            }
        }
    }
    Ok(sources)
}

fn execute_on_attacker_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let mut sources = Vec::new();
    if let Some(ref entity) = context.source.entity {
        if let Some(living) = entity.get_living_entity() {
            let attacker_id = living
                .last_attacker_id
                .load(std::sync::atomic::Ordering::Relaxed);
            if attacker_id != 0 {
                let world = context.source.world();
                if let Some(attacker) = world.get_entity_by_id(attacker_id) {
                    let mut source = context.source.as_ref().clone();
                    let name = attacker.get_name().get_text();
                    let display_name = attacker.get_display_name();
                    source.entity = Some(attacker);
                    source.name = name;
                    source.display_name = display_name;
                    sources.push(Arc::new(source));
                }
            }
        }
    }
    Ok(sources)
}

fn execute_on_vehicle_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let mut sources = Vec::new();
    if let Some(ref entity) = context.source.entity {
        if let Some(vehicle) = entity
            .get_entity()
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            let mut source = context.source.as_ref().clone();
            let name = vehicle.get_name().get_text();
            let display_name = vehicle.get_display_name();
            source.entity = Some(vehicle);
            source.name = name;
            source.display_name = display_name;
            sources.push(Arc::new(source));
        }
    }
    Ok(sources)
}

/// The source of an `on` relation that leads to at most one entity.
fn source_of_relative(
    context: &CommandContext,
    relative: Option<Arc<dyn EntityBase>>,
) -> Vec<Arc<CommandSource>> {
    relative
        .filter(|relative| !relative.get_entity().is_removed())
        .map(|relative| Arc::new(context.source.as_ref().clone().with_entity(relative)))
        .into_iter()
        .collect()
}

/// `Entity.getControllingPassenger`: the first passenger, if it steers the vehicle.
fn controlling_passenger(vehicle: &dyn EntityBase) -> Option<Arc<dyn EntityBase>> {
    let first = vehicle
        .get_entity()
        .passengers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .first()
        .cloned()?;
    let any = vehicle.cast_any();
    let controls = vehicle.get_mob().map_or_else(
        || {
            (any.is::<BoatEntity>() || any.is::<ChestBoatEntity>())
                && first.get_living_entity().is_some()
        },
        Mob::has_controlling_passenger,
    );
    controls.then_some(first)
}

fn execute_on_controller_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let entity = context.source.entity.as_ref();
    let controller = entity.and_then(|entity| controlling_passenger(entity.as_ref()));
    Ok(source_of_relative(context, controller))
}

/// `TraceableEntity.getOwner`: who shot, threw, dropped or summoned the entity. Primed TNT and
/// area effect clouds do not keep track of theirs.
fn origin_of(entity: &dyn EntityBase) -> Option<Arc<dyn EntityBase>> {
    let world = entity.get_entity().world.load();
    let any = entity.cast_any();
    if let Some(item) = any.downcast_ref::<ItemEntity>() {
        return item
            .get_thrower()
            .and_then(|thrower| world.server.upgrade()?.get_entity_by_uuid(thrower));
    }
    let owner_id = any.downcast_ref::<EvokerFangsEntity>().map_or_else(
        || {
            any.downcast_ref::<VexEntity>()
                .map_or_else(|| projectile_owner_id(entity), VexEntity::owner_id)
        },
        EvokerFangsEntity::owner_id,
    );
    owner_id.and_then(|id| world.get_entity_by_id(id))
}

fn execute_on_origin_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let entity = context.source.entity.as_ref();
    let origin = entity.and_then(|entity| origin_of(entity.as_ref()));
    Ok(source_of_relative(context, origin))
}

fn execute_on_passengers_modifier(
    context: &CommandContext,
) -> crate::command::node::RedirectModifierResult {
    let mut sources = Vec::new();
    if let Some(ref entity) = context.source.entity {
        let passengers = entity
            .get_entity()
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            let mut source = context.source.as_ref().clone();
            let name = passenger.get_name().get_text();
            let display_name = passenger.get_display_name();
            source.entity = Some(passenger);
            source.name = name;
            source.display_name = display_name;
            sources.push(Arc::new(source));
        }
    }
    Ok(sources)
}

/// `ExecuteCommand.addConditionals`: everything below `if` and `unless`.
fn add_conditions(parent: LiteralArgumentBuilder, expected: bool) -> LiteralArgumentBuilder {
    let mut target_objective =
        argument("target_obj", ObjectiveArgumentType).then(literal("matches").then(add_condition(
            argument("range", IntRangeArgumentType),
            expected,
            check_score_range,
        )));
    for (operator, test) in SCORE_COMPARISONS {
        target_objective = target_objective.then(literal(operator).then(
            argument("source", ScoreHolderArgumentType::Single).then(add_condition(
                argument("source_obj", ObjectiveArgumentType),
                expected,
                test,
            )),
        ));
    }
    let data_path =
        |test: ConditionTest| add_condition(argument("path", NbtPathArgumentType), expected, test);

    parent
        .then(literal("entity").then(add_condition(
            argument("targets", EntityArgumentType::Entities),
            expected,
            check_entity,
        )))
        .then(
            literal("block").then(argument("pos", BlockPosArgumentType).then(add_condition(
                argument("block", BlockPredicateArgumentType),
                expected,
                check_block,
            ))),
        )
        .then(literal("loaded").then(add_condition(
            argument("pos", BlockPosArgumentType),
            expected,
            check_loaded,
        )))
        .then(literal("dimension").then(add_condition(
            argument("dimension", ResourceKeyArgument(DIMENSION_REGISTRY)),
            expected,
            check_dimension,
        )))
        .then(
            // The only condition that cannot end the command.
            literal("function").then(
                argument("name", FunctionArgumentType)
                    // Vanilla attaches FunctionCommand.SUGGEST_FUNCTION here
                    // (`ExecuteCommand.java:652-656`).
                    .suggests(super::function::FunctionSuggestionProvider)
                    .fork(
                        Redirection::Root,
                        RedirectModifier::Custom(Arc::new(move |context: &CommandContext| {
                            execute_function_modifier(context, expected)
                        })),
                    ),
            ),
        )
        .then(
            literal("biome").then(argument("pos", BlockPosArgumentType).then(add_condition(
                argument("biome", ResourceOrTagArgument(BIOME_REGISTRY.clone())),
                expected,
                check_biome,
            ))),
        )
        .then(
            literal("blocks").then(
                argument("start", BlockPosArgumentType).then(
                    argument("end", BlockPosArgumentType).then(
                        argument("destination", BlockPosArgumentType)
                            .then(add_condition(literal("all"), expected, check_blocks_all))
                            .then(add_condition(
                                literal("masked"),
                                expected,
                                check_blocks_masked,
                            )),
                    ),
                ),
            ),
        )
        .then(
            literal("score")
                .then(argument("target", ScoreHolderArgumentType::Single).then(target_objective)),
        )
        .then(
            literal("data")
                .then(
                    literal("block").then(
                        argument("pos", BlockPosArgumentType).then(data_path(check_data_block)),
                    ),
                )
                .then(
                    literal("entity").then(
                        argument("target", EntityArgumentType::Entity)
                            .then(data_path(check_data_entity)),
                    ),
                )
                .then(literal("storage").then(
                    argument("id", IdentifierArgumentType).then(data_path(check_data_storage)),
                )),
        )
        .then(
            literal("stopwatch").then(argument("id", IdentifierArgumentType).then(add_condition(
                argument("range", FloatRangeArgumentType),
                expected,
                check_stopwatch,
            ))),
        )
}

#[allow(clippy::too_many_lines)]
pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let builder = command("execute", DESCRIPTION)
        .requires(PERMISSION)
        .then(literal("run").redirect(Redirection::Root))
        .then(
            literal("as").then(argument("targets", EntityArgumentType::Entities).fork(
                Redirection::Root,
                RedirectModifier::Custom(Arc::new(execute_as_modifier)),
            )),
        )
        .then(
            literal("at").then(argument("targets", EntityArgumentType::Entities).fork(
                Redirection::Root,
                RedirectModifier::Custom(Arc::new(execute_at_modifier)),
            )),
        )
        .then(literal("in").then(
            argument("dimension", ResourceKeyArgument(DIMENSION_REGISTRY)).redirect_with_modifier(
                Redirection::Root,
                RedirectModifier::Custom(Arc::new(execute_in_modifier)),
            ),
        ))
        .then(
            literal("positioned")
                .then(
                    literal("as").then(argument("targets", EntityArgumentType::Entities).fork(
                        Redirection::Root,
                        RedirectModifier::Custom(Arc::new(execute_positioned_as_modifier)),
                    )),
                )
                .then(literal("over").then(
                    argument("heightmap", HeightmapTypeArgumentType).redirect_with_modifier(
                        Redirection::Root,
                        RedirectModifier::Custom(Arc::new(execute_positioned_over_modifier)),
                    ),
                ))
                .then(
                    argument("pos", Vec3ArgumentType::Default).redirect_with_modifier(
                        Redirection::Root,
                        RedirectModifier::Custom(Arc::new(execute_positioned_modifier)),
                    ),
                ),
        )
        .then(
            literal("rotated")
                .then(
                    literal("as").then(argument("targets", EntityArgumentType::Entities).fork(
                        Redirection::Root,
                        RedirectModifier::Custom(Arc::new(execute_rotated_as_modifier)),
                    )),
                )
                .then(
                    argument("rotation", RotationArgumentType).redirect_with_modifier(
                        Redirection::Root,
                        RedirectModifier::Custom(Arc::new(execute_rotated_modifier)),
                    ),
                ),
        )
        .then(literal("align").then(
            argument("axes", SwizzleArgumentType).redirect_with_modifier(
                Redirection::Root,
                RedirectModifier::Custom(Arc::new(execute_align_modifier)),
            ),
        ))
        .then(literal("anchored").then(
            argument("anchor", EntityAnchorArgumentType).redirect_with_modifier(
                Redirection::Root,
                RedirectModifier::Custom(Arc::new(execute_anchored_modifier)),
            ),
        ))
        .then(
            literal("facing")
                .then(literal("entity").then(
                    argument("targets", EntityArgumentType::Entities).then(
                        argument("anchor", EntityAnchorArgumentType).fork(
                            Redirection::Root,
                            RedirectModifier::Custom(Arc::new(execute_facing_entity_modifier)),
                        ),
                    ),
                ))
                .then(
                    argument("pos", Vec3ArgumentType::Default).redirect_with_modifier(
                        Redirection::Root,
                        RedirectModifier::Custom(Arc::new(execute_facing_modifier)),
                    ),
                ),
        )
        .then(literal("summon").then(
            argument("entity_type", ENTITY_TYPE_ARGUMENT.clone()).redirect_with_modifier(
                Redirection::Root,
                RedirectModifier::Custom(Arc::new(execute_summon_modifier)),
            ),
        ))
        .then(
            literal("on")
                .then(literal("owner").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_owner_modifier)),
                ))
                .then(literal("leasher").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_leasher_modifier)),
                ))
                .then(literal("target").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_target_modifier)),
                ))
                .then(literal("attacker").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_attacker_modifier)),
                ))
                .then(literal("vehicle").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_vehicle_modifier)),
                ))
                .then(literal("controller").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_controller_modifier)),
                ))
                .then(literal("origin").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_origin_modifier)),
                ))
                .then(literal("passengers").fork(
                    Redirection::Root,
                    RedirectModifier::Custom(Arc::new(execute_on_passengers_modifier)),
                )),
        )
        .then(add_conditions(literal("if"), true))
        .then(add_conditions(literal("unless"), false));

    let execute_node_id = dispatcher.register(builder);

    set_redirects_to_execute(
        &mut dispatcher.tree,
        NodeId::from(execute_node_id),
        execute_node_id,
    );
}

fn set_redirects_to_execute(tree: &mut Tree, parent: NodeId, execute_id: CommandNodeId) {
    for child_id in tree.get_children(parent) {
        if let Some(redirect) = tree[child_id].redirect()
            && matches!(redirect, Redirection::Root)
            && tree[child_id].name() != "run"
        {
            tree[child_id].set_redirect(Some(Redirection::Local(NodeId::from(execute_id))));
        }
        set_redirects_to_execute(tree, child_id, execute_id);
    }
}

#[cfg(test)]
mod tests {
    use super::{Condition, add_conditions, function_condition_matches, get_score_value, register};
    use crate::command::argument_builder::command;
    use crate::command::argument_builder::{ArgumentBuilder, literal};
    use crate::command::context::command_source::CommandSource;
    use crate::command::node::dispatcher::CommandDispatcher;
    use crate::world::scoreboard::{NoTarget, Scoreboard, ScoreboardObjective};
    use pumpkin_data::translation;
    use pumpkin_protocol::java::client::play::RenderType;
    use pumpkin_util::permission::PermissionRegistry;
    use pumpkin_util::text::TextComponent;
    use std::sync::Arc;

    #[test]
    fn a_condition_ends_the_command_with_its_count() {
        let value = |condition: Condition, expected| {
            condition.result(expected).ok().map(|(value, _)| value)
        };
        assert_eq!(value(Condition::Met(true), true), Some(1));
        assert_eq!(value(Condition::Met(true), false), None);
        assert_eq!(value(Condition::Met(false), true), None);
        assert_eq!(value(Condition::Met(false), false), Some(1));
        assert_eq!(value(Condition::from_count(3), true), Some(3));
        assert_eq!(value(Condition::from_count(3), false), None);
        assert_eq!(value(Condition::from_count(0), true), None);
        assert_eq!(value(Condition::from_count(0), false), Some(1));
        // `blocks ... masked` over nothing but air.
        assert_eq!(value(Condition::Counted(Some(0)), true), Some(0));
        assert_eq!(value(Condition::Counted(Some(0)), false), None);
    }

    #[test]
    fn conditions_can_end_the_command() {
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            command("execute", "")
                .then(add_conditions(literal("if"), true))
                .then(add_conditions(literal("unless"), false)),
        );
        for condition in [
            "biome ~ ~ ~ #minecraft:is_ocean",
            "biome ~ ~ ~ plains",
            "block ~ ~-1 ~ #minecraft:logs",
            "blocks 0 0 0 1 1 1 5 5 5 all",
            "blocks 0 0 0 1 1 1 5 5 5 masked",
            "data block 0 0 0 Items[0]",
            "data storage a:b c",
            "loaded ~ ~ ~",
            "score #timer ticks matches 1..",
            "score %x a = $y b",
            "score a/b a >= * b",
            "stopwatch a:b 1.5..",
        ] {
            for prefix in ["if", "unless"] {
                let input = format!("execute {prefix} {condition}");
                let parsed = dispatcher.parse_input(&input, &CommandSource::dummy());
                assert_eq!(parsed.reader.remaining_length(), 0, "{input}");
                assert!(parsed.context.command.is_some(), "{input}");
            }
        }
    }

    #[test]
    fn function_condition_uses_nonzero_execution_result() {
        // Vanilla tests the function callback result in `scheduleFunctionConditionsAndTest`
        // (`ExecuteCommand.java:1094-1099`).
        assert!(function_condition_matches(1, true));
        assert!(!function_condition_matches(0, true));
        assert!(function_condition_matches(0, false));
        assert!(!function_condition_matches(1, false));
    }

    #[test]
    fn score_lookup_distinguishes_missing_objectives_and_scores() {
        let mut scoreboard = Scoreboard::new();
        let error = get_score_value(&scoreboard, "#target", "missing").unwrap_err();
        let message = serde_json::to_value(error.message).unwrap();
        assert_eq!(
            message["translate"],
            translation::java::ARGUMENTS_OBJECTIVE_NOTFOUND
        );
        assert_eq!(message["with"][0]["text"], "missing");

        for criterion in ["dummy", "health"] {
            scoreboard.add_objective(ScoreboardObjective::new(
                criterion,
                TextComponent::text(criterion),
                RenderType::Integer,
                None,
                criterion,
            ));
            assert_eq!(
                get_score_value(&scoreboard, "#target", criterion).unwrap(),
                None
            );
            assert!(scoreboard.get_score("#target", criterion).is_none());
            for value in [0, -7, i32::MAX] {
                scoreboard.set_score_value(&NoTarget, "#target", criterion, value);
                assert_eq!(
                    get_score_value(&scoreboard, "#target", criterion).unwrap(),
                    Some(value)
                );
            }
        }
    }

    #[test]
    fn add_conditionals_accept_single_score_holders() {
        let mut dispatcher = CommandDispatcher::new();
        register(&mut dispatcher, &PermissionRegistry::default());
        let source = Arc::new(CommandSource::dummy());
        for condition in ["if", "unless"] {
            for holder in ["Fake", "#temp", "$x", "@s", "@e[limit=1]"] {
                for comparison in [
                    "matches 1..",
                    "= @s other",
                    "< @e[limit=1] other",
                    "<= $reference other",
                    "> #reference other",
                    ">= Fake other",
                ] {
                    let input = format!("execute {condition} score {holder} test {comparison}");
                    let result = dispatcher.parse_input(&input, &source);
                    assert!(result.errors.is_empty(), "{input}: {:?}", result.errors);
                    assert_eq!(result.reader.remaining_length(), 0, "{input}");
                    assert!(result.context.build(&input).command.is_some(), "{input}");
                }
            }
        }
    }

    #[test]
    fn add_conditionals_reject_multiple_holder_selectors() {
        let mut dispatcher = CommandDispatcher::new();
        register(&mut dispatcher, &PermissionRegistry::default());
        let source = Arc::new(CommandSource::dummy());
        for condition in ["if", "unless"] {
            for arguments in [
                "@a test matches 1",
                "@e test matches 1",
                "Fake test = @a other",
                "@s test >= @e other",
            ] {
                let input = format!("execute {condition} score {arguments}");
                let result = dispatcher.parse_input(&input, &source);
                assert!(!result.errors.is_empty(), "{input}");
            }
        }
    }
}

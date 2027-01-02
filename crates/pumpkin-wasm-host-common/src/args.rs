use std::{collections::HashMap, sync::Arc};

use pumpkin_protocol::java::client::play::StringProtoArgBehavior;
use pumpkin_util::{
    identifier::Identifier,
    math::{position::BlockPos, vector2::Vector2},
    text::TextComponent,
};

use pumpkin_core::{
    command::{
        argument_types::{
            argument_type::{AnyArgumentType, JavaClientArgumentType},
            coordinates::{Coordinates, WorldCoordinate},
            difficulty::DifficultyArgumentType,
            entity::EntityArgumentType,
            entity_anchor::EntityAnchor,
        },
        context::command_context::CommandContext,
        errors::{
            command_syntax_error::CommandSyntaxError, error_types::DISPATCHER_PARSE_EXCEPTION,
        },
        node::attached::AttachedNode,
    },
    entity::player::Player,
};

#[derive(Clone, Copy, Debug)]
pub enum Number {
    F64(f64),
    F32(f32),
    I32(i32),
    I64(i64),
}

#[derive(Clone, Copy, Debug)]
pub enum NotInBounds {
    LowerBound(Number, Number),
    UpperBound(Number, Number),
}

#[derive(Clone)]
pub enum OwnedArg {
    Entities(Vec<Arc<dyn pumpkin_core::entity::EntityBase>>),
    Entity(Arc<dyn pumpkin_core::entity::EntityBase>),
    Players(Vec<Arc<Player>>),
    GameProfiles(Vec<pumpkin_core::net::GameProfile>),
    BlockPos(pumpkin_util::math::position::BlockPos),
    Pos3D(pumpkin_util::math::vector3::Vector3<f64>),
    Pos2D(pumpkin_util::math::vector2::Vector2<f64>),
    Rotation(f32, bool, f32, bool),
    GameMode(pumpkin_util::GameMode),
    Difficulty(pumpkin_util::Difficulty),
    Item(String),
    ItemPredicate(String),
    ResourceLocation(String),
    Block(String),
    BlockPredicate(String),
    BossbarColor(pumpkin_core::world::bossbar::BossbarColor),
    BossbarStyle(pumpkin_core::world::bossbar::BossbarDivisions),
    Particle(pumpkin_data::particle::Particle),
    Msg(String),
    TextComponent(TextComponent),
    Time(i32),
    Num(Result<Number, NotInBounds>),
    Bool(bool),
    Simple(String),
    SoundCategory(pumpkin_data::sound::SoundCategory),
    DamageType(pumpkin_data::damage::DamageType),
    Effect(&'static pumpkin_data::effect::StatusEffect),
    Enchantment(&'static pumpkin_data::Enchantment),
    EntityAnchor(EntityAnchor),
    Advancement(&'static pumpkin_data::Advancement),
}

/// Converts the parsed arguments of a plugin command into the values plugins can receive.
///
/// Several argument types parse to the same Rust type (block positions, vectors and rotations
/// are all [`Coordinates`]; times and integers are both `i32`), so the conversion goes by the
/// type each argument was *declared* with. An argument that cannot be converted fails the
/// command: plugins would otherwise see an empty string in its place.
pub fn build_consumed_args_from_context(
    context: &CommandContext,
) -> Result<HashMap<String, OwnedArg>, CommandSyntaxError> {
    let mut map = HashMap::new();
    for parsed in &context.nodes {
        if let AttachedNode::Argument(node) = &context.tree[parsed.node] {
            let name = node.meta.name.as_ref();
            let arg = convert_argument(context, name, node.meta.argument_type.as_ref())?;
            map.insert(name.to_string(), arg);
        }
    }
    Ok(map)
}

fn convert_argument(
    context: &CommandContext,
    name: &str,
    argument_type: &dyn AnyArgumentType<pumpkin_core::command::CommandSource>,
) -> Result<OwnedArg, CommandSyntaxError> {
    let source = context.source.as_ref();
    let coordinates = || context.get_argument::<Coordinates>(name).copied();
    // Items, blocks and predicates reach plugins the way they were typed.
    let raw = || {
        context
            .arguments
            .get(name)
            .map(|parsed| parsed.range.substring_slice(&context.input).to_string())
            .unwrap_or_default()
    };

    if argument_type.as_any().is::<DifficultyArgumentType>() {
        return Ok(OwnedArg::Difficulty(*context.get_argument(name)?));
    }

    Ok(match argument_type.client_side_parser() {
        JavaClientArgumentType::Bool => OwnedArg::Bool(*context.get_argument(name)?),
        JavaClientArgumentType::Float { .. } => {
            OwnedArg::Num(Ok(Number::F32(*context.get_argument(name)?)))
        }
        JavaClientArgumentType::Double { .. } => {
            OwnedArg::Num(Ok(Number::F64(*context.get_argument(name)?)))
        }
        JavaClientArgumentType::Integer { .. } => {
            OwnedArg::Num(Ok(Number::I32(*context.get_argument(name)?)))
        }
        JavaClientArgumentType::Long { .. } => {
            OwnedArg::Num(Ok(Number::I64(*context.get_argument(name)?)))
        }
        JavaClientArgumentType::Time { .. } => OwnedArg::Time(*context.get_argument(name)?),
        JavaClientArgumentType::String(StringProtoArgBehavior::GreedyPhrase) => {
            OwnedArg::Msg(context.get_argument::<String>(name)?.clone())
        }
        JavaClientArgumentType::String(_) => {
            OwnedArg::Simple(context.get_argument::<String>(name)?.clone())
        }
        JavaClientArgumentType::Entity { flags }
            if flags & JavaClientArgumentType::ENTITY_FLAG_PLAYERS_ONLY != 0 =>
        {
            OwnedArg::Players(EntityArgumentType::get_optional_players(context, name)?)
        }
        JavaClientArgumentType::Entity { .. } => {
            // Plugins have no entity value yet, but a selection made only of players is one
            // they can use.
            let entities = EntityArgumentType::get_optional_entities(context, name)?;
            // Taken from the same result: selecting again could pick someone else.
            let players: Option<Vec<_>> = entities
                .iter()
                .map(|entity| {
                    let player = entity.get_player()?;
                    source.server().get_player_by_uuid(player.gameprofile.id)
                })
                .collect();
            match players {
                Some(players) if !players.is_empty() => OwnedArg::Players(players),
                _ => OwnedArg::Entities(entities),
            }
        }
        JavaClientArgumentType::BlockPos => {
            OwnedArg::BlockPos(BlockPos::floored_v(coordinates()?.resolve(source)))
        }
        JavaClientArgumentType::Vec3 => OwnedArg::Pos3D(coordinates()?.resolve(source)),
        JavaClientArgumentType::Vec2 => {
            let position = coordinates()?.resolve(source);
            OwnedArg::Pos2D(Vector2::new(position.x, position.z))
        }
        JavaClientArgumentType::ColumnPos => {
            let column = BlockPos::floored_v(coordinates()?.resolve(source));
            OwnedArg::Pos2D(Vector2::new(f64::from(column.0.x), f64::from(column.0.z)))
        }
        JavaClientArgumentType::Rotation => {
            // Pitch is stored in `x` and yaw in `y`.
            let Coordinates::World(rotation) = coordinates()? else {
                return Err(unsupported_argument(name));
            };
            let (yaw, yaw_relative) = rotation_component(rotation.y);
            let (pitch, pitch_relative) = rotation_component(rotation.x);
            OwnedArg::Rotation(yaw, yaw_relative, pitch, pitch_relative)
        }
        JavaClientArgumentType::ItemStack => OwnedArg::Item(raw()),
        JavaClientArgumentType::ItemPredicate => OwnedArg::ItemPredicate(raw()),
        JavaClientArgumentType::BlockState => OwnedArg::Block(raw()),
        JavaClientArgumentType::BlockPredicate => OwnedArg::BlockPredicate(raw()),
        JavaClientArgumentType::ResourceLocation => {
            OwnedArg::ResourceLocation(context.get_argument::<Identifier>(name)?.to_string())
        }
        JavaClientArgumentType::Component => {
            OwnedArg::TextComponent(context.get_argument::<TextComponent>(name)?.clone())
        }
        JavaClientArgumentType::EntityAnchor => {
            OwnedArg::EntityAnchor(*context.get_argument(name)?)
        }
        JavaClientArgumentType::Gamemode => OwnedArg::GameMode(*context.get_argument(name)?),
        _ => return Err(unsupported_argument(name)),
    })
}

/// The value of a rotation component and whether it is relative. Absolute angles are wrapped to
/// `-180.0..180.0`.
fn rotation_component(coordinate: WorldCoordinate) -> (f32, bool) {
    match coordinate {
        WorldCoordinate::Relative(value) => (value as f32, true),
        WorldCoordinate::Absolute(value) => {
            let mut value = value as f32 % 360.0;
            if value >= 180.0 {
                value -= 360.0;
            }
            (value, false)
        }
    }
}

fn unsupported_argument(name: &str) -> CommandSyntaxError {
    DISPATCHER_PARSE_EXCEPTION.create_without_context(TextComponent::text(format!(
        "Argument '{name}' has a type that cannot be passed to plugins"
    )))
}

pub struct ConsumedArgsResource {
    pub provider: HashMap<String, OwnedArg>,
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use pumpkin_util::{Difficulty, GameMode, math::vector3::Vector3};

    use super::{Number, OwnedArg, build_consumed_args_from_context};
    use pumpkin_core::command::{
        argument_builder::{ArgumentBuilder, argument, command},
        argument_types::{
            argument_type::ArgumentType,
            block::BlockArgumentType,
            block_predicate::BlockPredicateArgumentType,
            coordinates::{
                block_pos::BlockPosArgumentType, column_pos::ColumnPosArgumentType,
                rotation::RotationArgumentType, vec2::Vec2ArgumentType, vec3::Vec3ArgumentType,
            },
            core::{integer::IntegerArgumentType, string::StringArgumentType},
            difficulty::DifficultyArgumentType,
            gamemode::GameModeArgumentType,
            identifier::IdentifierArgumentType,
            item::ItemStackArgumentType,
            item_predicate::ItemPredicateArgumentType,
            time::TimeArgumentType,
            uuid::UuidArgumentType,
        },
        context::{command_context::CommandContext, command_source::CommandSource},
        errors::command_syntax_error::CommandSyntaxError,
        node::{CommandExecutor, CommandExecutorResult, dispatcher::CommandDispatcher},
    };

    struct Capture(Arc<Mutex<Option<OwnedArg>>>);

    impl CommandExecutor for Capture {
        fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
            let mut args = build_consumed_args_from_context(context)?;
            *self.0.lock().unwrap() = args.remove("value");
            Ok(1)
        }
    }

    /// Runs `/plugin <value>` as a source standing at (10.5, 64, -3.5).
    fn run<A: ArgumentType<CommandSource, Item: 'static> + 'static>(
        argument_type: A,
        value: &str,
    ) -> Result<OwnedArg, CommandSyntaxError> {
        let captured = Arc::new(Mutex::new(None));
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            command("plugin", "A plugin command")
                .then(argument("value", argument_type).executes(Capture(captured.clone()))),
        );
        let mut source = CommandSource::dummy();
        source.position = Vector3::new(10.5, 64.0, -3.5);
        dispatcher.execute_input(&format!("plugin {value}"), &source)?;
        let arg = captured.lock().unwrap().take();
        Ok(arg.expect("the argument must reach the plugin"))
    }

    macro_rules! assert_arg {
        ($argument_type:expr, $value:expr, $pattern:pat $(if $guard:expr)?) => {
            assert!(
                matches!(run($argument_type, $value), Ok($pattern) $(if $guard)?),
                "wrong value for {:?}",
                $value
            );
        };
    }

    /// The merge converted by the parsed Rust type only, so all of these reached plugins as an
    /// empty string.
    #[test]
    fn coordinates_follow_the_declared_type() {
        assert_arg!(BlockPosArgumentType, "1 ~2 ~-1", OwnedArg::BlockPos(p)
            if p.0 == Vector3::new(1, 66, -5));
        assert_arg!(Vec3ArgumentType::Default, "1 2 ~1.5", OwnedArg::Pos3D(v)
            if v == Vector3::new(1.5, 2.0, -2.0));
        assert_arg!(Vec2ArgumentType::Default, "~1 7.25", OwnedArg::Pos2D(v)
            if v.x == 11.5 && v.y == 7.25);
        assert_arg!(ColumnPosArgumentType, "~ 7", OwnedArg::Pos2D(v)
            if v.x == 10.0 && v.y == 7.0);
        assert_arg!(RotationArgumentType, "270 ~5",
            OwnedArg::Rotation(yaw, false, pitch, true) if yaw == -90.0 && pitch == 5.0);
    }

    #[test]
    fn items_blocks_and_identifiers_reach_plugins() {
        assert_arg!(ItemStackArgumentType, "minecraft:stone", OwnedArg::Item(s)
            if s == "minecraft:stone");
        assert_arg!(ItemPredicateArgumentType, "stone", OwnedArg::ItemPredicate(s)
            if s == "stone");
        assert_arg!(BlockArgumentType, "stone", OwnedArg::Block(s) if s == "stone");
        assert_arg!(BlockPredicateArgumentType, "stone", OwnedArg::BlockPredicate(s)
            if s == "stone");
        assert_arg!(IdentifierArgumentType, "foo", OwnedArg::ResourceLocation(s)
            if s == "minecraft:foo");
    }

    #[test]
    fn types_sharing_a_rust_type_stay_apart() {
        assert_arg!(TimeArgumentType::new(0), "2s", OwnedArg::Time(40));
        assert_arg!(
            IntegerArgumentType::new(0, 9),
            "4",
            OwnedArg::Num(Ok(Number::I32(4)))
        );
        assert_arg!(
            DifficultyArgumentType,
            "hard",
            OwnedArg::Difficulty(Difficulty::Hard)
        );
        assert!(run(DifficultyArgumentType, "impossible").is_err());
        assert_arg!(
            GameModeArgumentType,
            "creative",
            OwnedArg::GameMode(GameMode::Creative)
        );
        assert_arg!(StringArgumentType::SingleWord, "word", OwnedArg::Simple(s) if s == "word");
        assert_arg!(StringArgumentType::GreedyPhrase, "two words", OwnedArg::Msg(s)
            if s == "two words");
    }

    /// A type without a plugin value fails the command instead of passing an empty string.
    #[test]
    fn unsupported_types_are_an_error() {
        assert!(run(UuidArgumentType, "5e5677dc-bb96-4669-a4ab-60468b574e8e").is_err());
    }
}

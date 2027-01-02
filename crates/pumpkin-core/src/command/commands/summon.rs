use pumpkin_data::entity::EntityType;
use pumpkin_data::translation;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::PermissionLvl;
use pumpkin_util::difficulty::Difficulty;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;
use std::sync::Arc;
use uuid::Uuid;

use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::coordinates::vec3::Vec3ArgumentType;
use crate::command::argument_types::nbt::NbtCompoundArgumentType;
use crate::command::argument_types::resource::{ENTITY_TYPE_ARGUMENT, ResourceArgument};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::mob::spawn::finalize_spawn;
use crate::entity::r#type::from_type;
use crate::entity::{EntityBase, load_entity_nbt};
use crate::world::World;

const DESCRIPTION: &str = "Spawns an entity at position.";
const PERMISSION: &str = "minecraft:command.summon";

const ERROR_FAILED_PEACEFUL: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_SUMMON_FAILED_PEACEFUL,
    translation::bedrock::COMMANDS_SUMMON_FAILED,
);
const ERROR_DUPLICATE_UUID: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_SUMMON_FAILED_UUID,
    translation::bedrock::COMMANDS_SUMMON_FAILED,
);
const INVALID_POSITION: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_SUMMON_INVALIDPOSITION,
    translation::bedrock::COMMANDS_SUMMON_OUTOFWORLD,
);

/// An entity about to be summoned and the vehicle it rides.
type SummonedEntity = (Arc<dyn EntityBase>, Option<Arc<dyn EntityBase>>);

/// `EntityType.loadEntityRecursive` (`EntityType.java:368-397`) with the processor of
/// `SummonCommand.createEntity`, which puts every entity at the summon position. Vehicles come
/// before their passengers.
fn load_summoned_entities(
    entity_type: &'static EntityType,
    nbt: &NbtCompound,
    pos: Vector3<f64>,
    world: &Arc<World>,
    vehicle: Option<Arc<dyn EntityBase>>,
    summoned: &mut Vec<SummonedEntity>,
) {
    let uuid = nbt.get_uuid("UUID").unwrap_or_else(Uuid::new_v4);
    let entity = from_type(entity_type, pos, world, uuid);
    load_entity_nbt(entity.as_ref(), nbt);
    let base = entity.get_entity();
    base.set_pos(pos);
    base.last_pos.store(pos);
    base.last_sent_pos.store(pos);
    summoned.push((entity.clone(), vehicle));

    let passengers = nbt.get_list("Passengers").unwrap_or_default();
    for passenger in passengers.iter().filter_map(NbtTag::extract_compound) {
        let passenger_type = passenger
            .get_string("id")
            .and_then(|id| EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id)));
        // Vanilla skips a passenger it cannot create, together with its own passengers.
        let Some(passenger_type) = passenger_type.filter(|t| *t != &EntityType::PLAYER) else {
            continue;
        };
        load_summoned_entities(
            passenger_type,
            passenger,
            pos,
            world,
            Some(entity.clone()),
            summoned,
        );
    }
}

struct SummonExecutor {
    has_pos: bool,
    has_nbt: bool,
}

impl CommandExecutor for SummonExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let entity_type = ResourceArgument::get_summonable_entity_type(context, "entity")?;
        let pos = if self.has_pos {
            Vec3ArgumentType::get_coordinates(context, "pos")?.resolve(&context.source)
        } else {
            context.source.position
        };

        let block_pos = BlockPos::floored_v(pos);
        if !World::is_valid(block_pos) {
            return Err(INVALID_POSITION.create_without_context());
        }

        let world = context.source.world();
        let difficulty = world.level_info.load().difficulty;
        if difficulty == Difficulty::Peaceful && !entity_type.allowed_in_peaceful {
            return Err(ERROR_FAILED_PEACEFUL.create_without_context());
        }

        let mut summoned = Vec::new();
        if self.has_nbt {
            let nbt = NbtCompoundArgumentType::get(context, "nbt")?;
            load_summoned_entities(entity_type, nbt, pos, world, None, &mut summoned);
        } else {
            // Without a tag the entity is finalized like a natural spawn.
            summoned.push((from_type(entity_type, pos, world, Uuid::new_v4()), None));
        }

        // `ServerLevel.tryAddFreshEntityWithPassengers`: one known UUID refuses them all.
        let live = world.entities.load();
        if summoned.iter().any(|(entity, _)| {
            live.iter()
                .any(|e| e.get_entity().entity_uuid == entity.get_entity().entity_uuid)
        }) {
            return Err(ERROR_DUPLICATE_UUID.create_without_context());
        }

        let name = summoned[0].0.get_display_name();
        for (entity, vehicle) in summoned {
            // Vanilla only finalizes the spawn when no NBT argument was given.
            if !self.has_nbt {
                finalize_spawn(&entity, world, None);
            }
            world.spawn_entity(entity.clone());
            // Clients must know both entities before the passenger link. A plugin can have
            // cancelled either spawn.
            if let Some(vehicle) = vehicle
                && [&vehicle, &entity].iter().all(|e| {
                    world
                        .get_entity_by_uuid(e.get_entity().entity_uuid)
                        .is_some()
                })
            {
                vehicle.get_entity().add_passenger(vehicle.clone(), entity);
            }
        }

        context.source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_SUMMON_SUCCESS,
                translation::bedrock::COMMANDS_SUMMON_SUCCESS,
                [name],
            ),
            true,
        );

        Ok(1)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("summon", DESCRIPTION).requires(PERMISSION).then(
            argument("entity", ENTITY_TYPE_ARGUMENT.clone())
                .executes(SummonExecutor {
                    has_pos: false,
                    has_nbt: false,
                })
                .then(
                    argument("pos", Vec3ArgumentType::Default)
                        .executes(SummonExecutor {
                            has_pos: true,
                            has_nbt: false,
                        })
                        .then(
                            argument("nbt", NbtCompoundArgumentType).executes(SummonExecutor {
                                has_pos: true,
                                has_nbt: true,
                            }),
                        ),
                ),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::commands::fetchprofile;
    use crate::command::context::command_source::CommandSource;
    use std::sync::Arc;

    #[test]
    fn parse_summon_cat() {
        let mut dispatcher = CommandDispatcher::new();
        let registry = PermissionRegistry::default();

        // Register fetchprofile first to ensure its "entity" argument doesn't collide
        fetchprofile::register(&mut dispatcher, &registry);
        register(&mut dispatcher, &registry);

        let source = Arc::new(CommandSource::dummy());
        let result = dispatcher.parse_input("summon cat", &source);
        assert!(result.errors.is_empty());
        let context = result.context.build("summon cat");
        let entity_type = ResourceArgument::get_summonable_entity_type(&context, "entity")
            .expect("Should resolve summonable cat entity type");
        assert_eq!(entity_type.resource_name, "cat");
    }

    fn compound(snbt: &str) -> NbtCompound {
        let mut dispatcher = CommandDispatcher::new();
        let registry = PermissionRegistry::default();
        register(&mut dispatcher, &registry);
        let command = format!("summon cat ~ ~ ~ {snbt}");
        let result = dispatcher.parse_input(&command, &Arc::new(CommandSource::dummy()));
        assert!(result.errors.is_empty(), "{snbt}");
        let context = result.context.build(&command);
        NbtCompoundArgumentType::get(&context, "nbt")
            .expect("Should resolve NBT argument")
            .clone()
    }

    fn summon(entity_type: &'static EntityType, snbt: &str) -> Vec<SummonedEntity> {
        let (_directory, world) = crate::world::test_support::test_world();
        let mut summoned = Vec::new();
        load_summoned_entities(
            entity_type,
            &compound(snbt),
            Vector3::new(1.5, 80.0, 2.5),
            &world,
            None,
            &mut summoned,
        );
        summoned
    }

    /// The base data applies to every type, whether or not it reads any tags itself, and a tag
    /// without `Health` leaves the entity at full health (`LivingEntity.java:813`).
    #[tokio::test(flavor = "multi_thread")]
    async fn partial_nbt_keeps_every_type_alive_and_applies_base_data() {
        let (_directory, world) = crate::world::test_support::test_world();
        let nbt = compound(r#"{CustomName:"Bob",Tags:["a"],NoAI:1b,Invulnerable:1b}"#);
        let mut living_types = 0;
        for entity_type in EntityType::ALL.iter().filter(|t| t.summonable) {
            let mut summoned = Vec::new();
            load_summoned_entities(
                entity_type,
                &nbt,
                Vector3::new(1.5, 80.0, 2.5),
                &world,
                None,
                &mut summoned,
            );
            let name = entity_type.resource_name;
            assert_eq!(summoned.len(), 1);
            let entity = summoned[0].0.as_ref();
            let base = entity.get_entity();
            assert!(base.custom_name.load().is_some(), "{name} lost its name");
            assert!(
                base.scoreboard_tags.lock().unwrap().contains("a"),
                "{name} lost its tags"
            );
            assert!(
                base.invulnerable.load(std::sync::atomic::Ordering::Relaxed),
                "{name} lost Invulnerable"
            );
            assert_eq!(base.pos.load(), Vector3::new(1.5, 80.0, 2.5), "{name}");
            if entity_type.mob {
                assert!(
                    base.no_ai.load(std::sync::atomic::Ordering::Relaxed),
                    "{name} lost NoAI"
                );
            }
            if let Some(living) = entity.get_living_entity() {
                living_types += 1;
                assert!(living.health.load() > 0.0, "{name} has no health");
                assert_eq!(living.health.load(), living.get_max_health(), "{name}");
            }
        }
        assert!(living_types > 60, "only {living_types} living types");
    }

    /// `setHealth` clamps to the maximum, which `attributes` can raise, and a slime's maximum
    /// follows its size (`AbstractCubeMob.java:107-111`).
    #[tokio::test(flavor = "multi_thread")]
    async fn health_follows_the_maximum_of_the_tag() {
        let health = |entity_type, snbt| {
            summon(entity_type, snbt)[0]
                .0
                .get_living_entity()
                .expect("a living entity")
                .health
                .load()
        };
        assert_eq!(health(&EntityType::CREEPER, "{powered:1b}"), 20.0);
        assert_eq!(health(&EntityType::SKELETON, "{Health:5f}"), 5.0);
        assert_eq!(health(&EntityType::SKELETON, "{Health:500f}"), 20.0);
        assert_eq!(
            health(
                &EntityType::SKELETON,
                r#"{Health:80f,attributes:[{id:"minecraft:max_health",base:100.0}]}"#
            ),
            80.0
        );
        assert_eq!(health(&EntityType::SLIME, "{Size:3}"), 16.0);
        // `SulfurCube.java:919`: four per size, and the tag holds the size less one.
        assert_eq!(health(&EntityType::SULFUR_CUBE, "{Size:1}"), 8.0);
    }

    /// `EntityType.loadPassengersRecursive` (`EntityType.java:386-397`).
    #[tokio::test(flavor = "multi_thread")]
    async fn passengers_are_summoned_with_their_vehicle() {
        let summoned = summon(
            &EntityType::SPIDER,
            r#"{Passengers:[{id:"minecraft:skeleton",Passengers:[{id:"bat"}]},{id:"minecraft:nothing"}]}"#,
        );
        let types: Vec<_> = summoned
            .iter()
            .map(|(entity, vehicle)| {
                (
                    entity.get_entity().entity_type.resource_name,
                    vehicle
                        .as_ref()
                        .map(|vehicle| vehicle.get_entity().entity_type.resource_name),
                )
            })
            .collect();
        assert_eq!(
            types,
            [
                ("spider", None),
                ("skeleton", Some("spider")),
                ("bat", Some("skeleton"))
            ]
        );
    }

    /// Hand-written tags: vanilla's names, plain numbers, and optional fields left out.
    #[tokio::test(flavor = "multi_thread")]
    async fn vanilla_tag_formats_are_read() {
        use crate::entity::NBTStorage;
        use pumpkin_data::data_component_impl::EquipmentSlot;
        use std::sync::atomic::Ordering::Relaxed;

        let zombie = &summon(
            &EntityType::ZOMBIE,
            r#"{NoAI:1,Health:7,equipment:{mainhand:{id:"minecraft:stick"},head:{id:"minecraft:iron_helmet",count:1}},active_effects:[{id:"speed",duration:200}]}"#,
        )[0]
        .0;
        assert!(zombie.get_entity().no_ai.load(Relaxed));
        let living = zombie.get_living_entity().unwrap();
        assert_eq!(living.health.load(), 7.0);
        let held = |slot| {
            let stack = living.entity_equipment.lock().unwrap().get(slot);
            (stack.item.registry_key, stack.item_count)
        };
        assert_eq!(held(&EquipmentSlot::MAIN_HAND), ("stick", 1));
        assert_eq!(held(&EquipmentSlot::HEAD), ("iron_helmet", 1));
        let effect = living
            .get_effect(&pumpkin_data::effect::StatusEffect::SPEED)
            .expect("the effect");
        assert!(effect.show_particles && effect.show_icon);

        // A malformed player id must not take the command down.
        summon(
            &EntityType::ZOMBIE_VILLAGER,
            "{ConversionTime:100,ConversionPlayer:[I;1]}",
        );

        for (entity_type, snbt, key, value) in [
            (&EntityType::SHULKER, "{Peek:30b}", "Peek", 30),
            (&EntityType::SHULKER, "{PeekAmount:30b}", "Peek", 30),
            (&EntityType::SHULKER, "{Color:3}", "Color", 3),
        ] {
            let mut saved = NbtCompound::new();
            summon(entity_type, snbt)[0].0.write_nbt(&mut saved);
            assert_eq!(saved.get_int(key), Some(value), "{snbt}");
        }

        let mut saved = NbtCompound::new();
        summon(
            &EntityType::HORSE,
            r#"{equipment:{saddle:{id:"saddle"},body:{id:"iron_horse_armor"}}}"#,
        )[0]
        .0
        .get_living_entity()
        .unwrap()
        .write_nbt(&mut saved);
        let equipment = saved.get_compound("equipment").expect("the equipment");
        for (slot, item) in [
            ("saddle", "minecraft:saddle"),
            ("body", "minecraft:iron_horse_armor"),
        ] {
            let stack = equipment.get_compound(slot).expect(slot);
            assert_eq!(stack.get_string("id"), Some(item));
        }

        let mut saved = NbtCompound::new();
        summon(
            &EntityType::BLOCK_DISPLAY,
            r#"{block_state:{Name:"minecraft:oak_log",Properties:{axis:"x"}}}"#,
        )[0]
        .0
        .write_nbt(&mut saved);
        let state = saved.get_compound("block_state").expect("a compound");
        assert_eq!(state.get_string("Name"), Some("minecraft:oak_log"));
        assert_eq!(
            state.get_compound("Properties").unwrap().get_string("axis"),
            Some("x")
        );
    }

    #[test]
    fn parse_summon_cat_with_pos_and_nbt() {
        let mut dispatcher = CommandDispatcher::new();
        let registry = PermissionRegistry::default();

        fetchprofile::register(&mut dispatcher, &registry);
        register(&mut dispatcher, &registry);

        let source = Arc::new(CommandSource::dummy());
        let result = dispatcher.parse_input("summon cat ~ ~ ~ {NoAI:1b}", &source);
        assert!(result.errors.is_empty());
        let context = result.context.build("summon cat ~ ~ ~ {NoAI:1b}");
        let entity_type = ResourceArgument::get_summonable_entity_type(&context, "entity")
            .expect("Should resolve summonable cat entity type");
        assert_eq!(entity_type.resource_name, "cat");
        let nbt =
            NbtCompoundArgumentType::get(&context, "nbt").expect("Should resolve NBT argument");
        assert_eq!(nbt.get_byte("NoAI"), Some(1));
    }
}

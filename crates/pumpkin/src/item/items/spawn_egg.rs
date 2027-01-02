use std::sync::Arc;

use crate::block::entities::mob_spawner::MobSpawnerBlockEntity;
use crate::block::entities::trial_spawner::TrialSpawnerBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::entity::mob::spawn::finalize_spawn;
use crate::entity::player::Player;
use crate::entity::r#type::from_type;
use crate::entity::{EntityBase, load_entity_nbt, save_entity_nbt};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason;
use crate::server::Server;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};
use pumpkin_data::data_component_impl::{
    AxolotlVariantImpl, CatVariantImpl, ChickenVariantImpl, CowVariantImpl, EntityDataImpl,
    FoxVariantImpl, FrogVariantImpl, HorseVariantImpl, LlamaVariantImpl, MooshroomVariantImpl,
    ParrotVariantImpl, PigVariantImpl, RabbitVariantImpl, SheepColorImpl, ShulkerColorImpl,
    VillagerVariantImpl, WolfVariantImpl, ZombieNautilusVariantImpl,
};
use pumpkin_data::entity::{EntityType, entity_from_egg};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{Block, BlockDirection, translation};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use pumpkin_util::permission::PermissionLvl;
use pumpkin_util::text::TextComponent;
use uuid::Uuid;

/// Vanilla `EntityType.getYOffset` (`EntityType.java:214-222`): with `tryMoveDown` the entity
/// starts one block above `spawn_pos` and is lowered onto the highest collision surface found in
/// the spawn cell (and the cell below when `moved_up`), by at most 1 block (2 when `moved_up`).
fn spawn_y_offset(world: &World, spawn_pos: BlockPos, moved_up: bool, width: f64) -> f64 {
    const EPSILON: f64 = 1.0E-7;
    let (x, y, z) = (spawn_pos.0.x, spawn_pos.0.y, spawn_pos.0.z);
    let half_width = width / 2.0;
    let (min_x, max_x) = (
        f64::from(x) + 0.5 - half_width,
        f64::from(x) + 0.5 + half_width,
    );
    let (min_z, max_z) = (
        f64::from(z) + 0.5 - half_width,
        f64::from(z) + 0.5 + half_width,
    );
    let entity_min_y = f64::from(y) + 1.0;
    let query_min_y = f64::from(y) - if moved_up { 1.0 } else { 0.0 };
    let query_max_y = f64::from(y) + 1.0;

    let mut distance: f64 = if moved_up { -2.0 } else { -1.0 };
    // The query box spans y-1..y+1 when moved up, so tall shapes (fences) from y-2 can overlap it.
    let lowest_cell = if moved_up { y - 2 } else { y - 1 };
    for cell_y in (lowest_cell..=y).rev() {
        let cell = BlockPos::new(x, cell_y, z);
        let state = world.get_block_state(&cell);
        for shape in state
            .get_block_collision_shapes_at(&cell)
            .map(|shape| shape.at_pos(cell))
        {
            // `getCollisions(null, aabb)` only yields shapes overlapping the unit query box.
            if shape.min.y >= query_max_y
                || shape.max.y <= query_min_y
                || shape.min.x >= f64::from(x) + 1.0
                || shape.max.x <= f64::from(x)
                || shape.min.z >= f64::from(z) + 1.0
                || shape.max.z <= f64::from(z)
            {
                continue;
            }
            if distance.abs() < EPSILON {
                return 1.0;
            }
            // `VoxelShape.collideX` (`VoxelShape.java:251-296`): only shapes overlapping the
            // entity footprint whose top is not above the entity's feet lower the entity.
            if shape.max.x > min_x + EPSILON
                && shape.min.x < max_x - EPSILON
                && shape.max.z > min_z + EPSILON
                && shape.min.z < max_z - EPSILON
            {
                let new_distance = shape.max.y - entity_min_y;
                if new_distance <= EPSILON {
                    distance = distance.max(new_distance);
                }
            }
        }
    }
    if distance.abs() < EPSILON {
        return 1.0;
    }
    1.0 + distance
}

pub struct SpawnEggItem;

impl ItemMetadata for SpawnEggItem {
    fn ids() -> Box<[u16]> {
        pumpkin_data::entity::spawn_egg_ids()
    }
}

/// Vanilla's `EntityTypes.OP_ONLY_CUSTOM_DATA`: types whose `entity_data` only a server
/// operator may set. None of them has a spawn egg today, but a datapack-authored loot table
/// can still hand out an item with this component, so the gate is checked here too.
fn only_op_can_set_nbt(entity_type: &EntityType) -> bool {
    std::ptr::eq(entity_type, &EntityType::FALLING_BLOCK)
        || std::ptr::eq(entity_type, &EntityType::COMMAND_BLOCK_MINECART)
        || std::ptr::eq(entity_type, &EntityType::SPAWNER_MINECART)
}

/// Permission node for op-only `entity_data`, so permission plugins can grant or deny it.
pub const NBT_PLACE_PERMISSION: &str = "minecraft:nbt.place";

/// Vanilla `PlayerList.isOp`: any ops list entry, whatever its level, passes the node's
/// `Op(One)` default, so without plugins or attachments the result matches vanilla.
fn can_place_op_nbt(player: &Player) -> bool {
    let world = player.world();
    let Some(server) = world.server.upgrade() else {
        return false;
    };
    let Some(player) = world.get_player_by_uuid(player.gameprofile.id) else {
        return false;
    };
    let is_op = server
        .data
        .operator_config
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_entry(&player.gameprofile.id)
        .is_some();
    let level = if is_op {
        PermissionLvl::Four
    } else {
        PermissionLvl::Zero
    };
    player.has_permission_at_level(&server, NBT_PLACE_PERMISSION, level)
}

/// The stack's `entity_data` NBT, if it may be loaded into the mob. Identity and placement are
/// left out, they stay as spawned.
///
/// `user` is the player who caused the spawn, matching vanilla's `updateCustomEntityTag` user
/// argument; it is `None` for non-player sources such as a dispenser.
fn loadable_entity_data(
    item: &ItemStack,
    mob: &dyn EntityBase,
    user: Option<&Player>,
) -> Option<NbtCompound> {
    let nbt = item
        .get_data_component::<EntityDataImpl>()
        .and_then(|comp| comp.nbt.as_ref())?;
    let entity_type = mob.get_entity().entity_type;
    // Vanilla EntityType.updateCustomEntityTag loads the data only into the type it names.
    if let Some(id) = nbt.get_string("id")
        && id.strip_prefix("minecraft:").unwrap_or(id) != entity_type.resource_name
    {
        return None;
    }
    if only_op_can_set_nbt(entity_type) && !user.is_some_and(can_place_op_nbt) {
        return None;
    }
    let mut nbt = nbt.clone();
    for key in ["id", "UUID", "Pos"] {
        nbt.child_tags.remove(key);
    }
    (!nbt.is_empty()).then_some(nbt)
}

/// Vanilla `EntityType.appendDefaultStackConfig`: item components first, `entity_data` last.
pub(crate) fn apply_entity_variant(item: &ItemStack, mob: &dyn EntityBase, user: Option<&Player>) {
    apply_variant(item, mob);
    mob.get_entity().apply_components_from_item_stack(item);
    if let Some(nbt) = loadable_entity_data(item, mob, user) {
        // Vanilla TypedEntityData.loadInto merges into the mob's own save so unset keys keep their state.
        let mut merged = save_entity_nbt(mob);
        merged.merge(&nbt);
        load_entity_nbt(mob, &merged);
    }
}

fn apply_variant(item: &ItemStack, mob: &dyn EntityBase) {
    macro_rules! apply_variant {
        ($($ty:ty),+ $(,)?) => {
            $(
                if let Some(comp) = item.get_data_component::<$ty>() {
                    mob.set_variant_name(&comp.value);
                    return;
                }
            )+
        };
    }
    apply_variant!(
        ChickenVariantImpl,
        FrogVariantImpl,
        WolfVariantImpl,
        CatVariantImpl,
        VillagerVariantImpl,
        FoxVariantImpl,
        MooshroomVariantImpl,
        RabbitVariantImpl,
        PigVariantImpl,
        CowVariantImpl,
        HorseVariantImpl,
        LlamaVariantImpl,
        AxolotlVariantImpl,
        SheepColorImpl,
        ShulkerColorImpl,
        ZombieNautilusVariantImpl,
        ParrotVariantImpl,
    );
}

/// Finalizes a mob spawned by a spawn egg, then applies the egg's components (vanilla order).
pub(crate) fn prepare_egg_mob(
    item: &ItemStack,
    mob: &Arc<dyn EntityBase>,
    world: &Arc<World>,
    user: Option<&Player>,
) {
    finalize_spawn(mob, world, None);
    // The equipment, baby and variant rolls of `finalizeSpawn` live in `init_data_tracker`, which
    // skips them for a mob that has read NBT. Roll them before the data is merged over them.
    if loadable_entity_data(item, mob.as_ref(), user).is_some() {
        mob.init_data_tracker();
    }
    apply_entity_variant(item, mob.as_ref(), user);
}

fn spawn_egg_mob(
    entity_type: &'static EntityType,
    stack: &ItemStack,
    world: &Arc<World>,
    pos: Vector3<f64>,
    y_offset: f64,
    player: &Player,
) -> bool {
    // Create rotation like Vanilla
    let yaw = wrap_degrees(rand::random::<f32>() * 360.0) % 360.0;

    // `EntityType.create` places the entity at `spawnPos.y + yOff` (`EntityType.java:200-208`).
    let mob = from_type(
        entity_type,
        Vector3::new(pos.x, pos.y + y_offset, pos.z),
        world,
        Uuid::new_v4(),
    );

    // Set the rotation
    mob.get_entity().set_rotation(yaw, 0.0);

    prepare_egg_mob(stack, &mob, world, Some(player));

    let player_arc = world.get_player_by_id(player.get_entity().entity_id);
    if !world.spawn_creature(mob, CreatureSpawnReason::SpawnerEgg, player_arc.clone()) {
        return false;
    }

    // `SpawnEggItem.spawn` emits ENTITY_PLACE after a successful spawn (`SpawnEggItem.java:90-93`).
    if let Some(player_arc) = player_arc {
        emit_game_event(
            world,
            &pumpkin_data::game_event::GameEvent::EntityPlace,
            pos,
            &GameEventContext::of_entity(player_arc),
        );
    }
    true
}

impl ItemBehaviour for SpawnEggItem {
    /// Vanilla `SpawnEggItem.use` (SpawnEggItem.java:100-131): right-clicking without hitting
    /// a block raycasts with `ClipContext.Fluid.SOURCE_ONLY` and, if the hit block is a
    /// `LiquidBlock`, spawns the mob inside the fluid itself (`tryMoveDown = false`).
    /// Without this, water/lava mob eggs (cod, squid, dolphin, strider, ...) do nothing when
    /// used on the surface of a fluid.
    fn normal_use(&self, item: &Item, player: &Player) {
        let Some(entity_type) = entity_from_egg(item.id) else {
            return;
        };
        let world = player.world();
        let (start_pos, end_pos) = self.get_start_and_end_pos(player);

        // ClipContext.Fluid.SOURCE_ONLY: stop on any non-air block outline and on
        // full fluid source blocks, but pass through flowing fluid.
        let checker = |pos: &BlockPos, world_inner: &Arc<World>| {
            let state_id = world_inner.get_block_state_id(pos);
            let block = Block::from_state_id(state_id);
            if state_id == Block::AIR.default_state.id {
                return false;
            }
            if block.id == Block::WATER.id || block.id == Block::LAVA.id {
                return state_id == block.default_state.id;
            }
            true
        };

        let Some((pos, face)) = world.raycast(start_pos, end_pos, checker) else {
            return;
        };

        // SpawnEggItem.java:114: only a LiquidBlock is spawned into by `use`; anything
        // else is left to `useOn`.
        let hit_block = world.get_block(&pos);
        if hit_block.id != Block::WATER.id && hit_block.id != Block::LAVA.id {
            return;
        }

        let inventory = player.inventory();
        let held = inventory.held_item();
        let (mut stack, hand) = if !held.is_empty() && held.item.id == item.id {
            (held, Hand::Right)
        } else {
            let off_hand = inventory.off_hand_item();
            if !off_hand.is_empty() && off_hand.item.id == item.id {
                (off_hand, Hand::Left)
            } else {
                return;
            }
        };

        // `SpawnEggItem.use` gates liquid spawning with `Player.mayUseItemAt`
        // (`SpawnEggItem.java:112-119`)
        // and `ServerLevel.mayInteract` (spawn protection and world border,
        // `ServerLevel.java:869-871`).
        let Some(server) = world.server.upgrade() else {
            return;
        };
        if player.is_under_spawn_protection(&server, &world, &pos)
            || !world
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_block(pos.0.x, pos.0.z)
        {
            return;
        }
        if !player.may_use_item_at(&pos, face, &stack) {
            return;
        }

        let spawn_pos = Vector3::new(
            f64::from(pos.0.x) + 0.5,
            f64::from(pos.0.y),
            f64::from(pos.0.z) + 0.5,
        );
        if !spawn_egg_mob(entity_type, &stack, &world, spawn_pos, 0.0, player) {
            return;
        }
        // `SpawnEggItem.use` awards ITEM_USED after a successful liquid spawn
        // (`SpawnEggItem.java:118-122`).
        player.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Used,
            item.id as i32,
            1,
        );
        stack.decrement_unless_creative(player.gamemode.load(), 1);
        inventory.set_stack_in_hand(hand, stack);
    }

    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        _block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        if let Some(entity_type) = entity_from_egg(item.item.id) {
            let world = player.world();

            // `SpawnEggItem.useOn` (`SpawnEggItem.java:55-61`): a spawner block entity is
            // only retargeted while the `spawner_blocks_work` rule is on; otherwise the
            // player is told and nothing is consumed.
            if !world.level_info.load().game_rules.spawner_blocks_work
                && let Some(block_entity) = world.get_block_entity(&location)
                && (block_entity
                    .as_any()
                    .downcast_ref::<MobSpawnerBlockEntity>()
                    .is_some()
                    || block_entity
                        .as_any()
                        .downcast_ref::<TrialSpawnerBlockEntity>()
                        .is_some())
            {
                player.send_system_message(&TextComponent::translate(
                    translation::java::ADVMODE_NOTENABLED_SPAWNER,
                    vec![],
                ));
                return BlockActionResult::Fail;
            }

            if let Some(block_entity) = player.world().get_block_entity(&location)
                && let Some(spawner) = block_entity
                    .as_any()
                    .downcast_ref::<MobSpawnerBlockEntity>()
            {
                spawner.set_entity_type(entity_type);
                world.update_block_entity(&block_entity);
                // `SpawnEggItem.useOn` emits BLOCK_CHANGE after retargeting a spawner
                // (`SpawnEggItem.java:62-65`).
                if let Some(player_arc) = world.get_player_by_id(player.get_entity().entity_id) {
                    emit_game_event(
                        &world,
                        &pumpkin_data::game_event::GameEvent::BlockChange,
                        location.to_centered_f64(),
                        &GameEventContext::of_entity(player_arc),
                    );
                }
                item.decrement_unless_creative(player.gamemode.load(), 1);
                return BlockActionResult::Success;
            }
            // Vanilla `SpawnEggItem#useOn` (SpawnEggItem.java:54): the `Spawner`
            // check also matches trial spawner block entities, whose
            // `setEntityId` overrides the entity they spawn.
            if let Some(block_entity) = player.world().get_block_entity(&location)
                && let Some(trial_spawner) = block_entity
                    .as_any()
                    .downcast_ref::<TrialSpawnerBlockEntity>()
            {
                trial_spawner.set_entity_id(&world, entity_type);
                world.update_block_entity(&block_entity);
                // `SpawnEggItem.useOn` emits BLOCK_CHANGE after retargeting a spawner
                // (`SpawnEggItem.java:62-65`).
                if let Some(player_arc) = world.get_player_by_id(player.get_entity().entity_id) {
                    emit_game_event(
                        &world,
                        &pumpkin_data::game_event::GameEvent::BlockChange,
                        location.to_centered_f64(),
                        &GameEventContext::of_entity(player_arc),
                    );
                }
                item.decrement_unless_creative(player.gamemode.load(), 1);
                return BlockActionResult::Success;
            }
            // Vanilla `SpawnEggItem#useOn`: the mob is placed inside the clicked block when
            // that block has no collision shape (grass, torches, ...), and only otherwise on
            // the block adjacent to the clicked face.
            let spawn_pos = if world
                .get_block_state(&location)
                .get_block_collision_shapes()
                .next()
                .is_none()
            {
                location
            } else {
                BlockPos(location.0 + face.to_offset())
            };
            let moved_up = spawn_pos != location && face == BlockDirection::Up;
            let y_offset = spawn_y_offset(
                &world,
                spawn_pos,
                moved_up,
                f64::from(entity_type.dimension[0]),
            );
            let pos = Vector3::new(
                f64::from(spawn_pos.0.x) + 0.5,
                f64::from(spawn_pos.0.y),
                f64::from(spawn_pos.0.z) + 0.5,
            );
            if !spawn_egg_mob(entity_type, item, &world, pos, y_offset, player) {
                return BlockActionResult::Fail;
            }
            item.decrement_unless_creative(player.gamemode.load(), 1);
            BlockActionResult::Success
        } else {
            BlockActionResult::Fail
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pumpkin_data::data_component::DataComponent;
    use pumpkin_data::data_component_impl::{DataComponentImpl, EntityDataImpl, EquipmentSlot};
    use pumpkin_data::entity::EntityType;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_util::math::vector3::Vector3;
    use uuid::Uuid;

    use super::prepare_egg_mob;
    use crate::entity::EntityBase;
    use crate::entity::r#type::from_type;
    use crate::world::World;
    use crate::world::test_support::test_server;

    /// Spawns a mob from an egg with `entity_data`, as the egg item and the dispenser do.
    fn spawn_from_egg(
        world: &Arc<World>,
        egg: &'static Item,
        entity_type: &'static EntityType,
        mut nbt: NbtCompound,
    ) -> Arc<dyn EntityBase> {
        nbt.put_string("id", format!("minecraft:{}", entity_type.resource_name));
        let stack = ItemStack::new_with_component(
            1,
            egg,
            vec![(
                DataComponent::EntityData,
                Some(EntityDataImpl { nbt: Some(nbt) }.to_dyn()),
            )],
        );
        let mob = from_type(
            entity_type,
            Vector3::new(0.5, 64.0, 0.5),
            world,
            Uuid::new_v4(),
        );
        prepare_egg_mob(&stack, &mob, world, None);
        assert!(world.spawn_entity(mob.clone()));
        mob
    }

    fn equipped(mob: &Arc<dyn EntityBase>, slot: &EquipmentSlot) -> &'static Item {
        mob.get_living_entity()
            .expect("a living entity")
            .entity_equipment
            .lock()
            .expect("the equipment")
            .get(slot)
            .item
    }

    /// The skeleton's own `NBTStorage` impl is empty, so the data has to reach the base entity.
    #[tokio::test(flavor = "multi_thread")]
    async fn entity_data_loads_into_a_mob_without_its_own_nbt() {
        let (_directory, _server, world) = test_server().await;
        let mut nbt = NbtCompound::new();
        nbt.put_string("CustomName", "Bob".to_string());
        nbt.put_bool("NoAI", true);
        nbt.put_bool("Silent", true);
        let skeleton = spawn_from_egg(
            &world,
            &Item::SKELETON_SPAWN_EGG,
            &EntityType::SKELETON,
            nbt,
        );

        let entity = skeleton.get_entity();
        let name = (**entity.custom_name.load()).clone().expect("a name");
        assert_eq!(name.get_text(), "Bob");
        assert!(entity.no_ai.load(std::sync::atomic::Ordering::Relaxed));
        assert!(entity.is_silent());
        assert_eq!(equipped(&skeleton, &EquipmentSlot::MAIN_HAND), &Item::BOW);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn entity_data_equipment_replaces_the_rolled_slot() {
        let (_directory, _server, world) = test_server().await;
        let mut sword = NbtCompound::new();
        sword.put_string("id", "minecraft:iron_sword".to_string());
        sword.put_int("count", 1);
        let mut equipment = NbtCompound::new();
        equipment.put_compound("mainhand", sword);
        let mut nbt = NbtCompound::new();
        nbt.put_compound("equipment", equipment);
        let skeleton = spawn_from_egg(
            &world,
            &Item::SKELETON_SPAWN_EGG,
            &EntityType::SKELETON,
            nbt,
        );

        assert_eq!(
            equipped(&skeleton, &EquipmentSlot::MAIN_HAND),
            &Item::IRON_SWORD
        );
    }

    /// Drowned hold something in 10% of spawns and a few are babies: an unrelated tag must not
    /// take the rolls away, and a tag that names the rolled state must win over them.
    #[tokio::test(flavor = "multi_thread")]
    async fn zombies_from_eggs_with_entity_data_still_roll_their_spawn_state() {
        let (_directory, _server, world) = test_server().await;
        let (mut armed, mut babies) = (0, 0);
        for _ in 0..400 {
            let mut nbt = NbtCompound::new();
            nbt.put_string("CustomName", "Bob".to_string());
            let drowned =
                spawn_from_egg(&world, &Item::DROWNED_SPAWN_EGG, &EntityType::DROWNED, nbt);
            armed += u32::from(equipped(&drowned, &EquipmentSlot::MAIN_HAND) != &Item::AIR);
            babies += u32::from(
                crate::entity::save_entity_nbt(drowned.as_ref()).get_bool("IsBaby") == Some(true),
            );

            let mut nbt = NbtCompound::new();
            nbt.put_bool("IsBaby", false);
            let adult = spawn_from_egg(&world, &Item::DROWNED_SPAWN_EGG, &EntityType::DROWNED, nbt);
            assert_eq!(
                crate::entity::save_entity_nbt(adult.as_ref()).get_bool("IsBaby"),
                Some(false)
            );
        }
        assert!(armed > 0, "no drowned was armed");
        assert!(babies > 0, "no drowned was a baby");
    }

    /// The tracker data is initialized again when the mob enters the world.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_init_keeps_the_loaded_door_breaking_of_a_leader() {
        let (_directory, _server, world) = test_server().await;
        let pos = Vector3::new(0.5, 64.0, 0.5);
        let zombie = crate::entity::mob::zombie::zombie::ZombieEntity::new(
            crate::entity::Entity::new(world, pos, &EntityType::ZOMBIE),
        );
        let base = crate::entity::mob::zombie::ZombieFamily::zombie_base(&*zombie);
        base.is_leader
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let mut nbt = NbtCompound::new();
        nbt.put_bool("CanBreakDoors", false);
        crate::entity::load_entity_nbt(&*zombie, &nbt);
        zombie.init_data_tracker();
        assert_eq!(
            crate::entity::save_entity_nbt(&*zombie).get_bool("CanBreakDoors"),
            Some(false)
        );
    }
}

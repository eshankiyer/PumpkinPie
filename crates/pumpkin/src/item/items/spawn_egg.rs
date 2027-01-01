use std::sync::Arc;

use crate::block::entities::mob_spawner::MobSpawnerBlockEntity;
use crate::block::entities::trial_spawner::TrialSpawnerBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::entity::mob::spawn::finalize_spawn;
use crate::entity::player::Player;
use crate::entity::r#type::from_type;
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

/// Loads the stack's `entity_data` NBT into the mob. Identity and placement stay as spawned.
///
/// `user` is the player who caused the spawn, matching vanilla's `updateCustomEntityTag` user
/// argument; it is `None` for non-player sources such as a dispenser.
fn apply_entity_data(item: &ItemStack, mob: &dyn EntityBase, user: Option<&Player>) {
    let Some(nbt) = item
        .get_data_component::<EntityDataImpl>()
        .and_then(|comp| comp.nbt.as_ref())
    else {
        return;
    };
    let entity_type = mob.get_entity().entity_type;
    // Vanilla EntityType.updateCustomEntityTag loads the data only into the type it names.
    if let Some(id) = nbt.get_string("id")
        && id.strip_prefix("minecraft:").unwrap_or(id) != entity_type.resource_name
    {
        return;
    }
    if only_op_can_set_nbt(entity_type) && !user.is_some_and(can_place_op_nbt) {
        return;
    }
    let mut nbt = nbt.clone();
    for key in ["id", "UUID", "Pos"] {
        nbt.child_tags.remove(key);
    }
    if !nbt.is_empty() {
        // Vanilla TypedEntityData.loadInto merges into the mob's own save so unset keys keep their state.
        let mut merged = NbtCompound::new();
        mob.as_nbt_storage().write_nbt(&mut merged);
        merged.merge(&nbt);
        mob.as_nbt_storage().read_nbt_non_mut(&merged);
    }
}

/// Vanilla `EntityType.appendDefaultStackConfig`: item components first, `entity_data` last.
pub(crate) fn apply_entity_variant(item: &ItemStack, mob: &dyn EntityBase, user: Option<&Player>) {
    apply_variant(item, mob);
    mob.get_entity().apply_components_from_item_stack(item);
    apply_entity_data(item, mob, user);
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

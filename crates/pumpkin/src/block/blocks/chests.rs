use std::sync::Arc;

use crate::block::entities::BlockEntity;
use crate::block::entities::chest::ChestBlockEntity;
use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::{ChestLikeProperties, ChestType, HorizontalFacing};
use pumpkin_data::entity::{EntityPose, EntityType};
use pumpkin_data::fluid::Fluid;
use pumpkin_data::loot_table::get_loot_table;
use pumpkin_data::sound::Sound;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockDirection, BlockId, HorizontalFacingExt, tag, translation};
use pumpkin_inventory::double::DoubleInventory;
use pumpkin_inventory::generic_container_screen_handler::{create_generic_9x3, create_generic_9x6};
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use pumpkin_macros::{pumpkin_block, pumpkin_block_from_tag};
use pumpkin_util::GameMode;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use pumpkin_world::inventory::Inventory;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockFlags;
use std::sync::Mutex;

use crate::block::blocks::copper_weathering;
use crate::block::{
    BlockBehaviour, BrokenArgs, EmitsRedstonePowerArgs, GetComparatorOutputArgs,
    GetRedstonePowerArgs, GetScreenHandlerFactoryArgs, GetStateForNeighborUpdateArgs,
    NormalUseArgs, OnPlaceArgs, OnStateReplacedArgs, OnSyncedBlockEventArgs, PathComputationType,
    PlacedArgs, PlayerPlacedArgs, RandomTickArgs, registry::BlockActionResult,
};
use crate::entity::EntityBase;
use crate::entity::mob::piglin_shared;
use crate::entity::player::Player;
use crate::world::World;
use crate::world::loot::fill_chest_inventory;
use pumpkin_data::BlockState;

struct ChestScreenFactory(Arc<dyn Inventory>);

impl ScreenHandlerFactory for ChestScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let concrete_handler = if self.0.size() > 27 {
            create_generic_9x6(sync_id, player_inventory, self.0.clone(), player)
        } else {
            create_generic_9x3(sync_id, player_inventory, self.0.clone(), player)
        };

        let concrete_arc = Arc::new(Mutex::new(concrete_handler));

        Some(concrete_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        if self.0.size() > 27 {
            pumpkin_macros::translate_cross!(
                translation::java::CONTAINER_CHESTDOUBLE,
                translation::bedrock::CONTAINER_CHESTDOUBLE
            )
        } else {
            pumpkin_macros::translate_cross!(
                translation::java::CONTAINER_CHEST,
                translation::bedrock::CONTAINER_CHEST
            )
        }
    }
}

// Shared chest behavior implementations
const LID_ANIMATION_EVENT_TYPE: u8 = 1;

/// `CopperChestBlock.getHingeSound` (`CopperChestBlock.java:57-63`).
pub(crate) const fn chest_sound_for_block(block: &Block, open: bool) -> Sound {
    match block.id {
        BlockId::WEATHERED_COPPER_CHEST | BlockId::WAXED_WEATHERED_COPPER_CHEST => {
            if open {
                Sound::BlockCopperChestWeatheredOpen
            } else {
                Sound::BlockCopperChestWeatheredClose
            }
        }
        BlockId::OXIDIZED_COPPER_CHEST | BlockId::WAXED_OXIDIZED_COPPER_CHEST => {
            if open {
                Sound::BlockCopperChestOxidizedOpen
            } else {
                Sound::BlockCopperChestOxidizedClose
            }
        }
        BlockId::COPPER_CHEST
        | BlockId::EXPOSED_COPPER_CHEST
        | BlockId::WAXED_COPPER_CHEST
        | BlockId::WAXED_EXPOSED_COPPER_CHEST => {
            if open {
                Sound::BlockCopperChestOpen
            } else {
                Sound::BlockCopperChestClose
            }
        }
        _ => {
            if open {
                Sound::BlockChestOpen
            } else {
                Sound::BlockChestClose
            }
        }
    }
}

const fn copper_chest_is_waxed(block: &Block) -> bool {
    matches!(
        block.id,
        BlockId::WAXED_COPPER_CHEST
            | BlockId::WAXED_EXPOSED_COPPER_CHEST
            | BlockId::WAXED_WEATHERED_COPPER_CHEST
            | BlockId::WAXED_OXIDIZED_COPPER_CHEST
    )
}

const fn unwaxed_copper_chest(block: &Block) -> &Block {
    match block.id {
        BlockId::WAXED_COPPER_CHEST => &Block::COPPER_CHEST,
        BlockId::WAXED_EXPOSED_COPPER_CHEST => &Block::EXPOSED_COPPER_CHEST,
        BlockId::WAXED_WEATHERED_COPPER_CHEST => &Block::WEATHERED_COPPER_CHEST,
        BlockId::WAXED_OXIDIZED_COPPER_CHEST => &Block::OXIDIZED_COPPER_CHEST,
        _ => block,
    }
}

fn least_oxidized_copper_state(
    world: &World,
    position: &BlockPos,
    block: &Block,
    state_id: BlockStateId,
) -> BlockStateId {
    let props = ChestLikeProperties::from_state_id(state_id);
    let connected_direction = match props.r#type {
        ChestType::Single => return state_id,
        ChestType::Left => props.facing.rotate_clockwise(),
        ChestType::Right => props.facing.rotate_counter_clockwise(),
    };
    let connected_position = position.offset(connected_direction.to_offset());
    let connected_block = world.get_block(&connected_position);
    if !connected_block.has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS) {
        return state_id;
    }
    let wax_status_differs = copper_chest_is_waxed(block) != copper_chest_is_waxed(connected_block);
    let own_block = if wax_status_differs {
        unwaxed_copper_chest(block)
    } else {
        block
    };
    let other_block = if wax_status_differs {
        unwaxed_copper_chest(connected_block)
    } else {
        connected_block
    };
    let own = copper_weathering::oxidation_level_of(own_block).unwrap_or(0);
    let other = copper_weathering::oxidation_level_of(other_block).unwrap_or(0);
    props.to_state_id(if own <= other { own_block } else { other_block })
}

fn can_connect_chests(block: &Block, neighbor: &Block, copper: bool) -> bool {
    if copper {
        neighbor.has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS)
    } else {
        neighbor == block
    }
}

fn on_place_chest_impl(args: &OnPlaceArgs<'_>, copper: bool) -> BlockStateId {
    let mut chest_props = ChestLikeProperties::default(args.block);
    chest_props.waterlogged = args.replacing.water_source();

    let (r#type, facing) = compute_chest_props(
        args.world,
        args.player,
        args.block,
        args.position,
        args.direction,
        copper,
    );
    chest_props.facing = facing;
    chest_props.r#type = r#type;

    let state_id = chest_props.to_state_id(args.block);
    if copper {
        least_oxidized_copper_state(args.world, args.position, args.block, state_id)
    } else {
        state_id
    }
}

fn placed_chest_impl<E: BlockEntity + 'static>(
    args: &PlacedArgs<'_>,
    create_entity: impl FnOnce(BlockPos) -> E,
    copper: bool,
) {
    // LevelChunk.setBlockState retains an existing block entity when
    // CopperChestBlock.shouldChangedStateKeepBlockEntity accepts the state
    // transition; do not replace that entity during the placed callback.
    if args.world.get_block_entity(args.position).is_none() {
        let chest = create_entity(*args.position);
        args.world.add_block_entity(Arc::new(chest));
    }

    let chest_props = ChestLikeProperties::from_state_id(args.state_id);
    let connected_towards = match chest_props.r#type {
        ChestType::Single => return,
        ChestType::Left => chest_props.facing.rotate_clockwise(),
        ChestType::Right => chest_props.facing.rotate_counter_clockwise(),
    };

    if let Some(mut neighbor_props) = get_chest_properties_if_can_connect(
        args.world,
        args.block,
        args.position,
        chest_props.facing,
        connected_towards,
        ChestType::Single,
        copper,
    ) {
        neighbor_props.r#type = chest_props.r#type.opposite();
        let neighbor_pos = args.position.offset(connected_towards.to_offset());
        let neighbor_block = args.world.get_block(&neighbor_pos);

        args.world.set_block_state(
            &neighbor_pos,
            neighbor_props.to_state_id(neighbor_block),
            BlockFlags::NOTIFY_LISTENERS,
        );
    }
}

fn player_placed_chest_impl(args: &PlayerPlacedArgs<'_>) {
    let position = pumpkin_util::math::vector3::Vector3::new(
        args.position.0.x as f64 + 0.5,
        args.position.0.y as f64 + 0.5,
        args.position.0.z as f64 + 0.5,
    );
    args.world.play_bedrock_level_sound(
        "place",
        &position,
        i32::from(pumpkin_data::BlockState::to_be_network_id(args.state_id)),
    );
}

fn get_chest_comparator_output(args: &GetComparatorOutputArgs<'_>) -> Option<u8> {
    // Vanilla DoubleBlockCombiner.combineWithNeigbour (DoubleBlockCombiner.java:29-30, 47-49):
    // a blocked chest (solid block above / sitting cat) combines to `acceptNone`, so its
    // comparator reads 0 rather than the fill level.
    if is_chest_blocked(args.world, args.position) {
        return None;
    }

    let state = args.world.get_block_state_id(args.position);
    let first_chest = args.world.get_block_entity(args.position);
    let first_inventory = first_chest.and_then(BlockEntity::get_inventory)?;

    let chest_props = ChestLikeProperties::from_state_id(state);
    let connected_towards = match chest_props.r#type {
        ChestType::Single => None,
        ChestType::Left => Some(chest_props.facing.rotate_clockwise()),
        ChestType::Right => Some(chest_props.facing.rotate_counter_clockwise()),
    };

    if let Some(direction) = connected_towards
        && !is_chest_blocked(args.world, &args.position.offset(direction.to_offset()))
        && let Some(second_inventory) = args
            .world
            .get_block_entity(&args.position.offset(direction.to_offset()))
            .and_then(BlockEntity::get_inventory)
    {
        let double_inventory = if matches!(chest_props.r#type, ChestType::Right) {
            DoubleInventory::new(first_inventory, second_inventory)
        } else {
            DoubleInventory::new(second_inventory, first_inventory)
        };
        Some(crate::block::calculate_comparator_output(
            double_inventory.as_ref(),
        ))
    } else {
        Some(crate::block::calculate_comparator_output(
            first_inventory.as_ref(),
        ))
    }
}

fn unpack_chest_loot(entity: &Arc<dyn BlockEntity>) {
    if let Some((loot_key, seed)) = entity.take_loot_table()
        && let Some(table) = get_loot_table(&loot_key)
        && let Some(inventory) = entity.clone().get_inventory()
    {
        fill_chest_inventory(&inventory, table, seed);
        inventory.mark_dirty();
    }
}

/// `ChestBlock.getMenuProvider` (`ChestBlock.java:98-102`): `None` when a half is blocked or
/// the opener is a spectator and a half still has a deferred loot table
/// (`RandomizableContainerBlockEntity.canOpen`).
fn get_chest_screen_handler_factory(
    args: GetScreenHandlerFactoryArgs<'_>,
) -> Option<Box<dyn ScreenHandlerFactory>> {
    let state = args.world.get_block_state_id(args.position);
    let first_chest = args.world.get_block_entity(args.position);

    // Spectators cannot open chests with a pending loot table.
    // The loot is only generated on first open by a non-spectator.
    let player_is_spectator = args.player.gamemode.load() == GameMode::Spectator;
    if player_is_spectator
        && let Some(ref entity) = first_chest
        && entity.has_loot_table()
    {
        return None;
    }

    let chest_props = ChestLikeProperties::from_state_id(state);
    let connected_towards = match chest_props.r#type {
        ChestType::Single => None,
        ChestType::Left => Some(chest_props.facing.rotate_clockwise()),
        ChestType::Right => Some(chest_props.facing.rotate_counter_clockwise()),
    };

    // Vanilla's menu provider combines both halves before opening a double
    // chest. A spectator cannot open it if either half still has a deferred
    // loot table.
    if player_is_spectator
        && let Some(direction) = connected_towards
        && let Some(second_entity) = args
            .world
            .get_block_entity(&args.position.offset(direction.to_offset()))
        && second_entity.has_loot_table()
    {
        return None;
    }

    if is_chest_blocked(args.world, args.position) {
        return None;
    }

    if let Some(direction) = connected_towards {
        let neighbor_pos = args.position.offset(direction.to_offset());
        if is_chest_blocked(args.world, &neighbor_pos) {
            return None;
        }
    }

    let first_chest = first_chest?;

    // Vanilla's double-chest menu provider unpacks both halves only after both
    // halves are allowed to open (ChestBlock.java:98-102).
    unpack_chest_loot(&first_chest);
    let first_inventory = first_chest.clone().get_inventory()?;

    let second_entity = connected_towards.and_then(|direction| {
        args.world
            .get_block_entity(&args.position.offset(direction.to_offset()))
    });
    if let Some(entity) = &second_entity {
        unpack_chest_loot(entity);
    }

    let inventory = if let Some(_direction) = connected_towards
        && let Some(second_inventory) = second_entity.and_then(BlockEntity::get_inventory)
    {
        // Vanilla: chestType == ChestType.RIGHT ? DoubleBlockProperties.Type.FIRST : DoubleBlockProperties.Type.SECOND;
        if matches!(chest_props.r#type, ChestType::Right) {
            DoubleInventory::new(first_inventory, second_inventory)
        } else {
            DoubleInventory::new(second_inventory, first_inventory)
        }
    } else {
        first_inventory
    };

    Some(Box::new(ChestScreenFactory(inventory)))
}

fn normal_use_chest_impl(
    args: &NormalUseArgs<'_>,
    open_stat: pumpkin_data::statistic::CustomStatistic,
) -> BlockActionResult {
    // Vanilla ChestBlock.useWithoutItem (ChestBlock.java:255-268) opens the menu provider and,
    // only when one exists, awards the open statistic and angers nearby piglins.
    if let Some(factory) = get_chest_screen_handler_factory(GetScreenHandlerFactoryArgs {
        server: args.server,
        world: args.world,
        block: args.block,
        position: args.position,
        player: args.player,
    }) {
        args.player
            .open_handled_screen(factory.as_ref(), Some(*args.position));
        args.player.increment_interaction_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            open_stat as i32,
            1,
        );
        piglin_shared::anger_nearby_piglins(args.world, args.player);
    }

    BlockActionResult::Success
}

// Vanilla ChestBlock.updateShape (ChestBlock.java:169-171): a waterlogged chest keeps
// rescheduling its own water fluid tick whenever a neighbor changes.
fn get_state_for_neighbor_update_chest_impl(
    args: &GetStateForNeighborUpdateArgs<'_>,
    copper: bool,
) -> BlockStateId {
    let props = ChestLikeProperties::from_state_id(args.state_id);
    if props.waterlogged {
        args.world.schedule_fluid_tick(
            &Fluid::WATER,
            *args.position,
            Fluid::WATER.flow_speed as u8,
            TickPriority::Normal,
        );
    }

    // ChestBlock.updateShape (ChestBlock.java:169-185) combines matching single chests on a
    // horizontal neighbor update and splits a half when its partner is no longer compatible.
    let neighbor_block = args.world.get_block(args.neighbor_position);
    let mut result_props = props;
    if args.direction.to_horizontal_facing().is_some()
        && can_connect_chests(args.block, neighbor_block, copper)
    {
        let neighbor_props = ChestLikeProperties::from_state_id(args.neighbor_state_id);
        if let Some(r#type) = combined_chest_type(props, neighbor_props, args.direction) {
            result_props.r#type = r#type;
        }
    } else if connected_direction(props) == args.direction {
        result_props.r#type = ChestType::Single;
    }

    // CopperChestBlock.updateShape (CopperChestBlock.java:104-117): a joined half is replaced by
    // the partner's block so both halves share weathering and wax state.
    if copper
        && neighbor_block.has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS)
        && copper_half_adopts_partner(result_props, args.direction)
    {
        return result_props.to_state_id(neighbor_block);
    }

    if result_props.r#type == props.r#type {
        args.state_id
    } else {
        result_props.to_state_id(args.block)
    }
}

// Condition of CopperChestBlock.updateShape (CopperChestBlock.java:112-113) on the state
// returned by ChestBlock.updateShape.
fn copper_half_adopts_partner(props: ChestLikeProperties, direction: BlockDirection) -> bool {
    props.r#type != ChestType::Single && connected_direction(props) == direction
}

// ChestBlock.getConnectedDirection (ChestBlock.java:200-203) maps LEFT clockwise and all other
// chest types counter-clockwise from the facing direction.
pub(crate) fn connected_direction(props: ChestLikeProperties) -> BlockDirection {
    match props.r#type {
        ChestType::Left => props.facing.rotate_clockwise().to_block_direction(),
        ChestType::Right | ChestType::Single => {
            props.facing.rotate_counter_clockwise().to_block_direction()
        }
    }
}

// ChestBlock.updateShape (ChestBlock.java:173-180): the new half takes the opposite type of the
// existing partner only when both chests face the same way and point at one another.
fn combined_chest_type(
    props: ChestLikeProperties,
    neighbor_props: ChestLikeProperties,
    direction: BlockDirection,
) -> Option<ChestType> {
    (props.r#type == ChestType::Single
        && neighbor_props.r#type != ChestType::Single
        && props.facing == neighbor_props.facing
        && connected_direction(neighbor_props) == direction.opposite())
    .then_some(neighbor_props.r#type.opposite())
}

fn broken_chest_impl(args: &BrokenArgs<'_>, copper: bool) {
    let chest_props = ChestLikeProperties::from_state_id(args.state.id);
    let connected_towards = match chest_props.r#type {
        ChestType::Single => return,
        ChestType::Left => chest_props.facing.rotate_clockwise(),
        ChestType::Right => chest_props.facing.rotate_counter_clockwise(),
    };

    if let Some(mut neighbor_props) = get_chest_properties_if_can_connect(
        args.world,
        args.block,
        args.position,
        chest_props.facing,
        connected_towards,
        chest_props.r#type.opposite(),
        copper,
    ) {
        neighbor_props.r#type = ChestType::Single;
        let neighbor_pos = args.position.offset(connected_towards.to_offset());
        let neighbor_block = args.world.get_block(&neighbor_pos);

        args.world.set_block_state(
            &neighbor_pos,
            neighbor_props.to_state_id(neighbor_block),
            BlockFlags::NOTIFY_LISTENERS,
        );
    }
}

fn on_state_replaced_chest_impl(args: &OnStateReplacedArgs<'_>) {
    // Vanilla ChestBlock.affectNeighborsAfterRemoval (ChestBlock.java:251-253) updates
    // adjacent comparators using the old chest state before the block is removed.
    args.world.update_comparators(args.position, args.block);
}

#[pumpkin_block_from_tag("c:chests/wooden")]
pub struct ChestBlock;

impl BlockBehaviour for ChestBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        on_place_chest_impl(&args, false)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        args.r#type == LID_ANIMATION_EVENT_TYPE
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        placed_chest_impl(&args, ChestBlockEntity::new, false);
    }

    fn player_placed(&self, args: PlayerPlacedArgs<'_>) {
        player_placed_chest_impl(&args);
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        normal_use_chest_impl(&args, pumpkin_data::statistic::CustomStatistic::OpenChest)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        get_state_for_neighbor_update_chest_impl(&args, false)
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        get_chest_screen_handler_factory(args)
    }

    fn broken(&self, args: BrokenArgs<'_>) {
        broken_chest_impl(&args, false);
    }

    // ChestBlock.affectNeighborsAfterRemoval (ChestBlock.java:251-253) is a live removal hook.
    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        on_state_replaced_chest_impl(&args);
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        get_chest_comparator_output(&args)
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

/// Copper chests have the same behavior as wooden chests but also oxidize over time.
#[pumpkin_block_from_tag("minecraft:copper_chests")]
pub struct CopperChestBlock;

impl BlockBehaviour for CopperChestBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        on_place_chest_impl(&args, true)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        args.r#type == LID_ANIMATION_EVENT_TYPE
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        placed_chest_impl(&args, ChestBlockEntity::new, true);
    }

    fn player_placed(&self, args: PlayerPlacedArgs<'_>) {
        player_placed_chest_impl(&args);
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        normal_use_chest_impl(&args, pumpkin_data::statistic::CustomStatistic::OpenChest)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        get_state_for_neighbor_update_chest_impl(&args, true)
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        get_chest_screen_handler_factory(args)
    }

    fn broken(&self, args: BrokenArgs<'_>) {
        broken_chest_impl(&args, true);
    }

    // CopperChestBlock inherits ChestBlock.affectNeighborsAfterRemoval (ChestBlock.java:251-253).
    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        on_state_replaced_chest_impl(&args);
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let current_state_id = args.world.get_block_state_id(args.position);
        let chest_props = ChestLikeProperties::from_state_id(current_state_id);

        // Only oxidize LEFT or SINGLE chests (not RIGHT) to prevent double oxidation
        if chest_props.r#type == ChestType::Right {
            return;
        }

        // Only oxidize if no players are viewing the chest
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(chest_entity) = block_entity.as_any().downcast_ref::<ChestBlockEntity>()
            && chest_entity.get_viewer_count() > 0
        {
            return;
        }

        // `WeatheringCopperChestBlock.randomTick` delegates to
        // `ChangeOverTimeBlock.changeOverTime` (`WeatheringCopperChestBlock.java`).
        let oxidation_stages = [
            &Block::COPPER_CHEST,
            &Block::EXPOSED_COPPER_CHEST,
            &Block::WEATHERED_COPPER_CHEST,
            &Block::OXIDIZED_COPPER_CHEST,
        ];
        copper_weathering::try_oxidize_copper(
            args.world,
            args.position,
            args.block,
            &oxidation_stages,
            |next_block| chest_props.to_state_id(next_block),
        );
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        get_chest_comparator_output(&args)
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

/// Trapped chests have the same behavior as wooden chests but also emit redstone power based on viewer count.
#[pumpkin_block("minecraft:trapped_chest")]
pub struct TrappedChestBlock;

impl BlockBehaviour for TrappedChestBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        on_place_chest_impl(&args, false)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        args.r#type == LID_ANIMATION_EVENT_TYPE
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        use crate::block::entities::trapped_chest::TrappedChestBlockEntity;
        placed_chest_impl(&args, TrappedChestBlockEntity::new, false);
    }

    fn player_placed(&self, args: PlayerPlacedArgs<'_>) {
        player_placed_chest_impl(&args);
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        // Vanilla TrappedChestBlock.getOpenChestStat (TrappedChestBlock.java:36-39):
        // trapped chests award TRIGGER_TRAPPED_CHEST, not the regular OPEN_CHEST stat.
        normal_use_chest_impl(
            &args,
            pumpkin_data::statistic::CustomStatistic::TriggerTrappedChest,
        )
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        get_state_for_neighbor_update_chest_impl(&args, false)
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        get_chest_screen_handler_factory(args)
    }

    fn broken(&self, args: BrokenArgs<'_>) {
        broken_chest_impl(&args, false);
    }

    // TrappedChestBlock inherits ChestBlock.affectNeighborsAfterRemoval (ChestBlock.java:251-253).
    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        on_state_replaced_chest_impl(&args);
    }

    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }

    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        use crate::block::entities::trapped_chest::TrappedChestBlockEntity;

        // Get viewer count from this chest
        let viewer_count = if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(trapped_chest) = block_entity
                .as_any()
                .downcast_ref::<TrappedChestBlockEntity>()
        {
            trapped_chest.get_viewer_count()
        } else {
            0
        };

        viewer_count.min(15) as u8
    }

    fn get_strong_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        // Strong power emitted to the block beneath the trapped chest
        // The block below queries with direction Up (from below looking up at the chest)
        if args.direction == BlockDirection::Up {
            self.get_weak_redstone_power(args)
        } else {
            0
        }
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        get_chest_comparator_output(&args)
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

fn compute_chest_props(
    world: &World,
    player: &Player,
    block: &Block,
    block_pos: &BlockPos,
    face: BlockDirection,
    copper: bool,
) -> (ChestType, HorizontalFacing) {
    let player_facing = player.get_entity().get_horizontal_facing();
    let chest_facing = player_facing.opposite();

    if player.get_entity().pose.load() == EntityPose::Crouching {
        let Some(face) = face.to_horizontal_facing() else {
            return (ChestType::Single, chest_facing);
        };

        let (clicked_block, clicked_block_state) =
            world.get_block_and_state_id(&block_pos.offset(face.to_offset()));

        if can_connect_chests(block, clicked_block, copper) {
            let clicked_props = ChestLikeProperties::from_state_id(clicked_block_state);

            if clicked_props.r#type != ChestType::Single {
                return (ChestType::Single, chest_facing);
            }

            if clicked_props.facing.rotate_clockwise() == face {
                return (ChestType::Left, clicked_props.facing);
            } else if clicked_props.facing.rotate_counter_clockwise() == face {
                return (ChestType::Right, clicked_props.facing);
            }
        }

        return (ChestType::Single, chest_facing);
    }

    if get_chest_properties_if_can_connect(
        world,
        block,
        block_pos,
        chest_facing,
        chest_facing.rotate_clockwise(),
        ChestType::Single,
        copper,
    )
    .is_some()
    {
        (ChestType::Left, chest_facing)
    } else if get_chest_properties_if_can_connect(
        world,
        block,
        block_pos,
        chest_facing,
        chest_facing.rotate_counter_clockwise(),
        ChestType::Single,
        copper,
    )
    .is_some()
    {
        (ChestType::Right, chest_facing)
    } else {
        (ChestType::Single, chest_facing)
    }
}

fn get_chest_properties_if_can_connect(
    world: &World,
    block: &Block,
    block_pos: &BlockPos,
    facing: HorizontalFacing,
    direction: HorizontalFacing,
    wanted_type: ChestType,
    copper: bool,
) -> Option<ChestLikeProperties> {
    let (neighbor_block, neighbor_block_state) =
        world.get_block_and_state_id(&block_pos.offset(direction.to_offset()));

    if !can_connect_chests(block, neighbor_block, copper) {
        return None;
    }

    let neighbor_props = ChestLikeProperties::from_state_id(neighbor_block_state);
    if neighbor_props.facing == facing && neighbor_props.r#type == wanted_type {
        return Some(neighbor_props);
    }

    None
}

// Vanilla ChestBlock.isChestBlockedAt (ChestBlock.java:332-334): blocked by a
// redstone-conducting block above, or a cat sitting on top.
fn is_chest_blocked(world: &World, block_pos: &BlockPos) -> bool {
    has_block_on_top(world, block_pos) || is_cat_sitting_on_chest(world, block_pos)
}
fn has_block_on_top(world: &World, block_pos: &BlockPos) -> bool {
    let above_pos = block_pos.up();
    let above_state = world.get_block_state(&above_pos);
    above_state.is_solid_block()
}

// Vanilla ChestBlock.isCatSittingOnChest (ChestBlock.java:341-352): any cat with
// `isInSittingPose()` inside the 1x1x1 box directly above the chest.
// Pumpkin doesn't track the cat's settled sitting-pose flag separately, so
// `is_ordered_to_sit()` (the sit command state) is used as the closest available proxy.
fn is_cat_sitting_on_chest(world: &World, block_pos: &BlockPos) -> bool {
    let x = f64::from(block_pos.0.x);
    let y = f64::from(block_pos.0.y);
    let z = f64::from(block_pos.0.z);
    let aabb = BoundingBox {
        min: Vector3::new(x, y + 1.0, z),
        max: Vector3::new(x + 1.0, y + 2.0, z + 1.0),
    };

    world.get_entities_at_box(&aabb).iter().any(|entity| {
        // EntityBase::as_any carries a `where Self: Sized` bound, so it cannot be called
        // on a trait object; get_mob reaches the shared MobEntity without downcasting.
        entity.get_entity().entity_type == &EntityType::CAT
            && entity
                .get_mob()
                .is_some_and(|cat| cat.get_mob_entity().is_ordered_to_sit())
    })
}

trait ChestTypeExt {
    fn opposite(&self) -> ChestType;
}

impl ChestTypeExt for ChestType {
    fn opposite(&self) -> Self {
        match self {
            Self::Single => Self::Single,
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copper_chest_hinge_sounds_follow_weathering_state() {
        assert!(matches!(
            chest_sound_for_block(&Block::COPPER_CHEST, true),
            Sound::BlockCopperChestOpen
        ));
        assert!(matches!(
            chest_sound_for_block(&Block::WEATHERED_COPPER_CHEST, false),
            Sound::BlockCopperChestWeatheredClose
        ));
        assert!(matches!(
            chest_sound_for_block(&Block::WAXED_OXIDIZED_COPPER_CHEST, true),
            Sound::BlockCopperChestOxidizedOpen
        ));
    }

    #[test]
    fn copper_chests_connect_across_weathering_and_waxing_variants() {
        assert!(can_connect_chests(
            &Block::COPPER_CHEST,
            &Block::WAXED_OXIDIZED_COPPER_CHEST,
            true
        ));
        assert!(!can_connect_chests(
            &Block::CHEST,
            &Block::TRAPPED_CHEST,
            false
        ));
    }

    #[test]
    fn copper_half_adopts_partner_only_toward_connected_side() {
        let left = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Left,
            waterlogged: false,
        };
        assert!(copper_half_adopts_partner(left, connected_direction(left)));
        assert!(!copper_half_adopts_partner(
            left,
            connected_direction(left).opposite()
        ));
        let single = ChestLikeProperties {
            r#type: ChestType::Single,
            ..left
        };
        assert!(!copper_half_adopts_partner(
            single,
            connected_direction(single)
        ));
    }

    #[test]
    fn connected_direction_treats_single_as_counter_clockwise() {
        let props = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Single,
            waterlogged: false,
        };

        assert_eq!(connected_direction(props), BlockDirection::West);
    }

    #[test]
    fn matching_single_and_left_chest_form_right_half() {
        // ChestBlock.java:173-180 requires the partner to point back at the new chest.
        let single = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Single,
            waterlogged: false,
        };
        let left = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Left,
            waterlogged: false,
        };

        assert_eq!(
            combined_chest_type(single, left, BlockDirection::West),
            Some(ChestType::Right)
        );
    }
}

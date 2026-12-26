use std::sync::Arc;

use crate::block::{
    GetComparatorOutputArgs, OnPlaceArgs, OnStateReplacedArgs, OnSyncedBlockEventArgs, PlacedArgs,
};
use crate::block::{
    registry::BlockActionResult,
    {BlockBehaviour, NormalUseArgs},
};

use crate::block::entities::{BlockEntity, collect_components, shulker_box::ShulkerBoxBlockEntity};
use crate::entity::{Entity, item::ItemEntity};
use pumpkin_data::BlockStateId;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::translation;
use pumpkin_data::{BlockDirection, FacingExt};
use pumpkin_inventory::Inventory;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use pumpkin_inventory::shulker_box_screen_handler::ShulkerBoxScreenHandler;
use pumpkin_macros::pumpkin_block_from_tag;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::text::TextComponent;
use std::sync::Mutex;

/// Inventory plus whether the opener is a spectator (not counted as a viewer).
struct ShulkerBoxScreenFactory(Arc<dyn Inventory>, bool);

fn unpack_shulker_loot(entity: &Arc<dyn BlockEntity>) {
    let Some((loot_key, seed)) = entity.take_loot_table() else {
        return;
    };
    let Some(table) = pumpkin_data::chest_loot_table::get_chest_loot_table(&loot_key) else {
        return;
    };
    let Some(inventory) = entity.clone().get_inventory() else {
        return;
    };
    // `RandomizableContainerBlockEntity.createMenu` (`RandomizableContainerBlockEntity.java:84-87`)
    // unpacks deferred loot immediately before creating the menu.
    crate::world::loot::fill_chest_inventory(&inventory, table, seed);
    inventory.mark_dirty();
}

/// `Shulker.getProgressDeltaAabb` (`Shulker.java:262-274`) for a closed-to-half-open lid,
/// used by `ShulkerBoxBlock.canOpen` (`ShulkerBoxBlock.java:90-97`).
fn lid_open_bounding_box(
    position: &pumpkin_util::math::position::BlockPos,
    facing: BlockDirection,
) -> BoundingBox {
    let block = BoundingBox::from_block(position);
    let offset = facing.to_offset();
    let mut min = block.min;
    let mut max = block.max;

    if offset.x < 0 {
        min.x += f64::from(offset.x) * 0.5;
        max.x += f64::from(offset.x);
    } else if offset.x > 0 {
        min.x += f64::from(offset.x);
        max.x += f64::from(offset.x) * 0.5;
    }
    if offset.y < 0 {
        min.y += f64::from(offset.y) * 0.5;
        max.y += f64::from(offset.y);
    } else if offset.y > 0 {
        min.y += f64::from(offset.y);
        max.y += f64::from(offset.y) * 0.5;
    }
    if offset.z < 0 {
        min.z += f64::from(offset.z) * 0.5;
        max.z += f64::from(offset.z);
    } else if offset.z > 0 {
        min.z += f64::from(offset.z);
        max.z += f64::from(offset.z) * 0.5;
    }

    BoundingBox::new(min, max).contract_all(1.0e-6)
}

impl ScreenHandlerFactory for ShulkerBoxScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        _player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        // `ShulkerBoxMenu.java:17-32`: a shulker box is MenuType.SHULKER_BOX with
        // `ShulkerBoxSlot`s, not a generic 9x3 chest - the slots refuse items that
        // cannot nest inside container items (`BlockItem.java:193-196`).
        let handler =
            ShulkerBoxScreenHandler::new(sync_id, player_inventory, self.0.clone(), self.1);
        let screen_handler_arc = Arc::new(Mutex::new(handler));

        Some(screen_handler_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        pumpkin_macros::translate_cross!(
            translation::java::CONTAINER_SHULKERBOX,
            translation::bedrock::CONTAINER_SHULKERBOX
        )
    }
}

#[pumpkin_block_from_tag("minecraft:shulker_boxes")]
pub struct ShulkerBoxBlock;

type EndRodLikeProperties = pumpkin_data::block_properties::EndRodLikeProperties;

impl BlockBehaviour for ShulkerBoxBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = EndRodLikeProperties::default(args.block);
        props.facing = args.direction.to_facing().opposite();
        props.to_state_id(args.block)
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        // On the server, we don't need the Animation steps for now, because the client is responsible for that.
        // TODO: Do not open the shulker box when it is currently closing
        args.r#type == Self::OPEN_ANIMATION_EVENT_TYPE
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let barrel_block_entity = ShulkerBoxBlockEntity::new(*args.position);
        args.world.add_block_entity(Arc::new(barrel_block_entity));
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if let Some(block_entity) = args.world.get_block_entity(args.position) {
            // `RandomizableContainerBlockEntity.canOpen` (`RandomizableContainerBlockEntity.java:79-81`)
            // keeps spectators from opening a container whose loot has not been generated.
            if args.player.is_spectator() && block_entity.has_loot_table() {
                return BlockActionResult::Success;
            }
            if !args.player.is_spectator() {
                unpack_shulker_loot(&block_entity);
            }
            let Some(inventory) = block_entity.clone().get_inventory() else {
                return BlockActionResult::Success;
            };
            if let Some(shulker) = block_entity
                .as_any()
                .downcast_ref::<ShulkerBoxBlockEntity>()
                && shulker.get_animation_status()
                    == crate::block::entities::shulker_box::AnimationStatus::Closed
            {
                let state_id = args.world.get_block_state_id(args.position);
                let facing = EndRodLikeProperties::from_state_id(state_id)
                    .facing
                    .to_block_direction();
                let lid_box = lid_open_bounding_box(args.position, facing);
                // `ShulkerBoxBlock.canOpen` (`ShulkerBoxBlock.java:90-97`) refuses to open
                // when the closed-to-half-open lid volume collides with a block or entity.
                if !args.world.is_space_empty(lid_box)
                    || !args.world.get_entities_at_box(&lid_box).is_empty()
                {
                    return BlockActionResult::Success;
                }
            }

            args.player.increment_interaction_stat(
                pumpkin_data::statistic::StatisticCategory::Custom,
                pumpkin_data::statistic::CustomStatistic::OpenShulkerBox as i32,
                1,
            );
            args.player.open_handled_screen(
                &ShulkerBoxScreenFactory(inventory, args.player.is_spectator()),
                Some(*args.position),
            );
        }

        BlockActionResult::Success
    }

    fn player_will_destroy(&self, args: crate::block::PlayerWillDestroyArgs<'_>) {
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return;
        };
        // `ShulkerBoxBlock.playerWillDestroy` (`ShulkerBoxBlock.java:110-124`): `isEmpty` unpacks
        // deferred loot (`RandomizableContainerBlockEntity.java:48-51`), as does the other branch,
        // before the block is removed and its contents are copied to drops.
        unpack_shulker_loot(&block_entity);
        let is_empty = block_entity
            .clone()
            .get_inventory()
            .is_none_or(|inventory| inventory.is_empty());
        if args.player.is_creative() && !args.drops_loot && !is_empty {
            // Creative players get no block drops, so a filled box drops here itself.
            let Some(item) = Item::from_id(args.block.item_id) else {
                return;
            };
            let stack = ItemStack::new_with_component(
                1,
                item,
                collect_components(args.world, block_entity.as_ref()),
            );
            let entity = Entity::new(
                args.world.clone(),
                args.position.to_centered_f64(),
                &EntityType::ITEM,
            );
            args.world
                .spawn_entity(Arc::new(ItemEntity::new(entity, stack)));
        }
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        // `ShulkerBoxBlock.affectNeighborsAfterRemoval` (`ShulkerBoxBlock.java:141-144`)
        // refreshes comparator outputs using the removed block's state.
        args.world.update_comparators(args.position, args.block);
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        crate::block::container_comparator_output(&args)
    }
}

impl ShulkerBoxBlock {
    pub const OPEN_ANIMATION_EVENT_TYPE: u8 = 1;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::lid_open_bounding_box;
    use crate::{
        plugin::{BoxFuture, EventHandler, EventPriority, block::block_break::BlockBreakEvent},
        server::Server,
        world::test_support::{test_player, test_server},
    };
    use crossbeam::atomic::AtomicCell;
    use pumpkin_data::{Block, BlockDirection, item::Item, item_stack::ItemStack};
    use pumpkin_util::{GameMode, math::position::BlockPos};
    use pumpkin_world::world::BlockFlags;

    /// What the plugin does with the break event.
    #[derive(Clone, Copy)]
    enum Plugin {
        Cancels,
        ForcesDrops,
        Allows,
    }

    struct BreakHandler(AtomicCell<Plugin>);

    impl EventHandler<BlockBreakEvent> for BreakHandler {
        fn handle_blocking<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut BlockBreakEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                match self.0.load() {
                    Plugin::Cancels => event.cancelled = true,
                    Plugin::ForcesDrops => event.drop = true,
                    Plugin::Allows => {}
                }
            })
        }
    }

    /// `ShulkerBoxBlock.playerWillDestroy` drops the filled box of a creative player, but only
    /// when the box really goes, and never next to the ordinary drop.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_creative_break_drops_a_filled_box_exactly_once() {
        let (_directory, server, world) = test_server().await;
        let player = test_player(&world, "Builder").await;
        player.gamemode.store(GameMode::Creative);
        let handler = Arc::new(BreakHandler(AtomicCell::new(Plugin::Cancels)));
        server.plugin_manager.register::<BlockBreakEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        let position = BlockPos::new(2, world.dimension.min_y + 1, 2);
        let boxes = || {
            world
                .entities
                .load()
                .iter()
                .filter(|entity| entity.get_item_entity().is_some())
                .count()
        };

        let mut expected = 0;
        for (plugin, drops) in [
            (Plugin::Cancels, 0),
            (Plugin::Allows, 1),
            (Plugin::ForcesDrops, 1),
        ] {
            handler.0.store(plugin);
            world.set_block_state(
                &position,
                Block::SHULKER_BOX.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            world
                .get_block_entity(&position)
                .and_then(crate::block::entities::BlockEntity::get_inventory)
                .expect("a shulker box inventory")
                .set_stack(0, ItemStack::new(5, &Item::DIAMOND));

            let broken = player.finish_block_break(&server, &world, position);
            assert_eq!(broken, drops == 1);
            expected += drops;
            assert_eq!(boxes(), expected);
        }
    }

    #[test]
    fn lid_open_box_extends_half_a_block_from_the_closed_box() {
        // `Shulker.getProgressDeltaAabb` (`Shulker.java:262-274`) uses the 0.0-to-0.5
        // animation interval for `ShulkerBoxBlock.canOpen` (`ShulkerBoxBlock.java:90-97`).
        let position = BlockPos::new(10, 64, -4);
        let east = lid_open_bounding_box(&position, BlockDirection::East);
        assert!((east.min.x - 11.000001).abs() < 1.0e-9);
        assert!((east.max.x - 11.499999).abs() < 1.0e-9);
        assert!((east.min.y - 64.000001).abs() < 1.0e-9);
        assert!((east.max.y - 64.999999).abs() < 1.0e-9);

        let down = lid_open_bounding_box(&position, BlockDirection::Down);
        assert!((down.min.y - 63.500001).abs() < 1.0e-9);
        assert!((down.max.y - 63.999999).abs() < 1.0e-9);
    }
}

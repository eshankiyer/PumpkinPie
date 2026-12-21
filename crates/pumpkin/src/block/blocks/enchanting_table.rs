use std::sync::Arc;
use std::sync::Mutex;

use crate::block::entities::enchanting_table::EnchantingTableBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, GetScreenHandlerFactoryArgs, NormalUseArgs, PathComputationType, PlacedArgs,
};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockState, translation};
use pumpkin_inventory::enchanting::enchanting_screen_handler::EnchantingTableScreenHandler;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::text::TextComponent;
use pumpkin_world::inventory::{Inventory, SimpleInventory};

#[pumpkin_block("minecraft:enchanting_table")]
pub struct EnchantingTableBlock;

impl BlockBehaviour for EnchantingTableBlock {
    fn placed(&self, args: PlacedArgs<'_>) {
        let entity = EnchantingTableBlockEntity::new(*args.position);
        args.world.add_block_entity(Arc::new(entity));
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if let Some(factory) = self.get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server: args.server,
            world: args.world,
            block: args.block,
            position: args.position,
            player: args.player,
        }) {
            args.player
                .open_handled_screen(factory.as_ref(), Some(*args.position));
        }
        BlockActionResult::Success
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        // EnchantingTableBlock.BOOKSHELF_OFFSETS / isValidBookShelf (26.2 decompile): every
        // (x,y,z) with x,z in -2..=2, y in 0..=1 and (|x| == 2 or |z| == 2) is a candidate
        // shelf position, gated by the gap at (x/2, y, z/2) — integer division truncating
        // toward zero, same as Java's, so the gap sits exactly between the table and the
        // shelf — being in `#minecraft:enchantment_power_transmitter` (air, water, lava,
        // short grass, snow, vines, fire, seagrass, etc, not just air).
        let mut bookshelf_count = 0;
        for off_x in -2i32..=2 {
            for off_z in -2i32..=2 {
                if off_x.abs() != 2 && off_z.abs() != 2 {
                    continue;
                }
                for off_y in 0..=1 {
                    let gap = args.position.add(off_x / 2, off_y, off_z / 2);
                    let gap_state = args.world.get_block_state(&gap);
                    let gap_block = Block::from_state_id(gap_state.id);
                    if !gap_block.has_tag(&tag::Block::MINECRAFT_ENCHANTMENT_POWER_TRANSMITTER) {
                        continue;
                    }
                    if Self::is_bookshelf(args.world, &args.position.add(off_x, off_y, off_z)) {
                        bookshelf_count += 1;
                    }
                }
            }
        }
        // EnchantmentHelper.getEnchantmentCost (EnchantmentHelper.java:510-512) clamps the
        // raw count to 15 before using it; done here since Pumpkin's screen handler doesn't
        // re-clamp its own `bookshelf_count` field.
        let bookshelf_count = bookshelf_count.min(15);

        let seed = args.player.enchantment_seed();
        Some(Box::new(EnchantingTableScreenFactory {
            bookshelf_count,
            seed,
        }))
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

impl EnchantingTableBlock {
    fn is_bookshelf(world: &Arc<crate::world::World>, pos: &BlockPos) -> bool {
        let state = world.get_block_state(pos);
        let block = pumpkin_data::Block::from_state_id(state.id);
        block == &Block::BOOKSHELF
    }
}

struct EnchantingTableScreenFactory {
    bookshelf_count: i32,
    seed: i32,
}

impl ScreenHandlerFactory for EnchantingTableScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        _player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let inventory: Arc<dyn Inventory> = Arc::new(SimpleInventory::new(2));
        let handler = EnchantingTableScreenHandler::new(
            sync_id,
            player_inventory,
            &inventory,
            self.seed,
            self.bookshelf_count,
        );
        let screen_handler_arc = Arc::new(Mutex::new(handler));
        Some(screen_handler_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        pumpkin_macros::translate_cross!(
            translation::java::CONTAINER_ENCHANT,
            translation::bedrock::CONTAINER_ENCHANT
        )
    }
}

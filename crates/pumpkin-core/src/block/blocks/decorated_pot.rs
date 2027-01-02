use std::sync::Arc;

use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::DecoratedPotLikeProperties;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{DataComponentImpl, PotDecorationsImpl};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Enchantment, tag};
use pumpkin_inventory::screen_handler::InventoryPlayer;
use pumpkin_macros::pumpkin_block;

use crate::block::entities::decorated_pot::{DecoratedPotBlockEntity, WobbleStyle};
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, BrokenArgs, GetCloneItemStackArgs, GetComparatorOutputArgs, NormalUseArgs,
    OnPlaceArgs, OnStateReplacedArgs, OnSyncedBlockEventArgs, PlacedArgs, PlayerWillDestroyArgs,
    UseWithItemArgs,
};
use pumpkin_world::world::BlockFlags;

#[pumpkin_block("minecraft:decorated_pot")]
pub struct DecoratedPotBlock;

impl BlockBehaviour for DecoratedPotBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = DecoratedPotLikeProperties::from_state_id(args.block.default_state.id);
        props.facing = args
            .player
            .living_entity
            .entity
            .get_horizontal_facing()
            .opposite();
        props.waterlogged = args.replacing.water_source();
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let entity = DecoratedPotBlockEntity::new(*args.position);
        args.world.add_block_entity(Arc::new(entity));
    }

    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        if args.item_stack.item_count == 0 {
            return self.normal_use(NormalUseArgs {
                server: args.server,
                world: args.world,
                block: args.block,
                position: args.position,
                player: args.player,
                hit: args.hit,
            });
        }

        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(pot_entity) = block_entity
                .as_any()
                .downcast_ref::<DecoratedPotBlockEntity>()
        {
            // `itemStack.consumeAndReturn(1, player)`: infinite materials keep the held stack.
            let held_count = args.item_stack.item_count;
            if pot_entity.try_insert_item(args.item_stack, 1) {
                if args.player.has_infinite_materials() {
                    args.item_stack.set_count(held_count);
                }
                // `DecoratedPotBlock.useItemOn` wobbles positively on a successful
                // insert (`DecoratedPotBlock.java:104`).
                pot_entity.wobble(args.world, WobbleStyle::Positive);
                args.world.play_sound(
                    Sound::BlockDecoratedPotInsert,
                    SoundCategory::Blocks,
                    &args.position.to_f64(),
                );
                // Vanilla `BlockEntity.setChanged` notifies comparators.
                args.world.update_comparators(args.position, args.block);
            } else {
                args.world.play_sound(
                    Sound::BlockDecoratedPotInsertFail,
                    SoundCategory::Blocks,
                    &args.position.to_f64(),
                );
            }
            return BlockActionResult::Success;
        }

        BlockActionResult::Pass
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        args.world.play_sound(
            Sound::BlockDecoratedPotInsertFail,
            SoundCategory::Blocks,
            &args.position.to_f64(),
        );
        // `DecoratedPotBlock.useWithoutItem` wobbles negatively on a failed
        // interaction (`DecoratedPotBlock.java:140`).
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(pot_entity) = block_entity
                .as_any()
                .downcast_ref::<DecoratedPotBlockEntity>()
        {
            pot_entity.wobble(args.world, WobbleStyle::Negative);
        }
        BlockActionResult::Success
    }

    /// `DecoratedPotBlockEntity.triggerEvent` (`DecoratedPotBlockEntity.java:167-175`):
    /// accept only the pot-wobble event; the client plays the animation. Returning true
    /// lets the world broadcast `ClientboundBlockEventPacket`.
    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        args.r#type == DecoratedPotBlockEntity::EVENT_POT_WOBBLES && args.data < 2
    }

    fn broken(&self, args: BrokenArgs<'_>) {
        // `DecoratedPotBlock.getDrops` (`DecoratedPotBlock.java:181-191`) is dispatched
        // by `World::break_block` while its captured block entity is available; this
        // post-break hook only retains the shatter sound.
        args.world.play_sound(
            Sound::BlockDecoratedPotShatter,
            SoundCategory::Blocks,
            &args.position.to_f64(),
        );
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        // `DecoratedPotBlock.affectNeighborsAfterRemoval`
        // (`DecoratedPotBlock.java:176-178`) refreshes comparator inputs after removal.
        args.world.update_comparators(args.position, args.block);
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(pot_entity) = block_entity
                .as_any()
                .downcast_ref::<DecoratedPotBlockEntity>()
        {
            Some(pot_entity.get_comparator_output())
        } else {
            Some(0)
        }
    }

    /// `DecoratedPotBlock.playerWillDestroy` (`DecoratedPotBlock.java:195-203`): tools in
    /// `#minecraft:breaks_decorated_pots` crack the state unless they have an enchantment in
    /// `#minecraft:prevents_decorated_pot_shattering` (currently Silk Touch).
    fn player_will_destroy(&self, args: PlayerWillDestroyArgs<'_>) {
        let tool = args.player.inventory().held_item();
        if tool
            .item
            .has_tag(&tag::Item::MINECRAFT_BREAKS_DECORATED_POTS)
            && tool.get_enchantment_level(&Enchantment::SILK_TOUCH) == 0
        {
            let mut props = DecoratedPotLikeProperties::from_state_id(args.state.id);
            props.cracked = true;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::empty(),
            );
        }
    }

    /// `DecoratedPotBlock.getCloneItemStack` (`DecoratedPotBlock.java:226-233`): creative
    /// pick-block preserves the pot-decoration component from the block entity.
    fn get_clone_item_stack(&self, args: GetCloneItemStackArgs<'_>) -> Option<ItemStack> {
        let entity = args.world.get_block_entity(args.position)?;
        let pot = entity.as_any().downcast_ref::<DecoratedPotBlockEntity>()?;
        let decorations = pot.decorations()?;
        Some(ItemStack::new_with_component(
            1,
            &Item::DECORATED_POT,
            vec![(
                DataComponent::PotDecorations,
                Some(Box::new(PotDecorationsImpl { decorations }).to_dyn()),
            )],
        ))
    }
}

use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::screen_handler::InventoryPlayer;

use crate::entity::player::Player;

/// `ItemUtils.createFilledResult(itemStack, player, newItemStack, limitCreativeStackSize)`
/// (`ItemUtils.java:15-37`). One held item is consumed, unless the player has infinite
/// materials; the result replaces an emptied stack, and otherwise goes to the inventory or is
/// dropped. With `limit_creative_stack_size` an infinite-materials player keeps the held stack
/// and only receives the result if no equal stack is already in the inventory.
///
/// `held` is the caller's copy of the hand stack, so the caller has to write it back.
pub fn create_filled_result(
    held: &mut ItemStack,
    player: &Player,
    new_stack: ItemStack,
    limit_creative_stack_size: bool,
) {
    if limit_creative_stack_size && player.has_infinite_materials() {
        let already_has = player
            .inventory
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|stack| ItemStack::is_same_item_same_components(stack, &new_stack));
        if !already_has {
            let mut new_stack = new_stack;
            player.inventory.insert_stack_anywhere(&mut new_stack);
        }
        return;
    }

    held.decrement_unless_creative(player.gamemode.load(), 1);
    if held.is_empty() {
        *held = new_stack;
        return;
    }
    player.inventory.offer_or_drop_stack(new_stack, player);
}

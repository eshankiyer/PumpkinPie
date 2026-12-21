//! Grindstone menu: repairs/combines two damageable items, or strips non-curse enchantments
//! from a single item, awarding XP based on the enchantments removed.
//!
//! Mirrors `net/minecraft/world/inventory/GrindstoneMenu.java` (26.2 decompile). Slot layout,
//! `quickMoveStack` ranges (`INV_SLOT_START`/`END` = 3/30, `USE_ROW_SLOT_START`/`END` = 30/39,
//! result at 2) and `computeResult`/`mergeItems`/`removeNonCursesFrom` are transcribed from that
//! file. The experience orb and the `1042` level event of the result slot's `onTake`
//! (GrindstoneMenu.java:66-77) need the world, so they are delegated to
//! `InventoryPlayer::use_grindstone`.

use std::any::Any;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{EnchantmentsImpl, MaxDamageImpl, StoredEnchantmentsImpl};
use pumpkin_data::enchantment::Enchantment;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::screen::WindowType;
use pumpkin_data::tag::Enchantment as EnchantmentTag;
use pumpkin_data::tag::Taggable;
use pumpkin_protocol::java::server::play::SlotActionType;
use pumpkin_world::inventory::Inventory;

use crate::{
    anvil::anvil_screen_handler::calculate_increased_repair_cost,
    player::player_inventory::PlayerInventory,
    screen_handler::{InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, offer_or_drop_stack},
    slot::Slot,
};

pub struct GrindstoneInputSlot {
    pub inventory: Arc<dyn Inventory>,
    pub index: usize,
    pub id: AtomicU8,
}

impl GrindstoneInputSlot {
    #[must_use]
    pub fn new(inventory: Arc<dyn Inventory>, index: usize) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
        }
    }
}

impl Slot for GrindstoneInputSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn can_insert(&self, stack: &ItemStack) -> bool {
        stack.is_damageable() || has_any_enchantments(stack)
    }

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

pub struct GrindstoneResultSlot {
    pub inventory: Arc<dyn Inventory>,
    pub index: usize,
    pub id: AtomicU8,
}

impl GrindstoneResultSlot {
    #[must_use]
    pub fn new(inventory: Arc<dyn Inventory>, index: usize) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
        }
    }
}

impl Slot for GrindstoneResultSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn can_insert(&self, _stack: &ItemStack) -> bool {
        false
    }

    fn on_take_item(&self, player: &dyn InventoryPlayer, _stack: &ItemStack) {
        let input = self
            .inventory
            .get_stack(GrindstoneScreenHandler::INPUT_SLOT);
        let additional = self
            .inventory
            .get_stack(GrindstoneScreenHandler::ADDITIONAL_SLOT);
        let xp_amount = GrindstoneScreenHandler::calculate_experience_amount(&input, &additional);

        player.use_grindstone(xp_amount);

        self.inventory.set_stack(
            GrindstoneScreenHandler::INPUT_SLOT,
            ItemStack::EMPTY.clone(),
        );
        self.inventory.set_stack(
            GrindstoneScreenHandler::ADDITIONAL_SLOT,
            ItemStack::EMPTY.clone(),
        );
        self.mark_dirty();
    }

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

#[must_use]
pub fn get_enchantments_for_crafting(stack: &ItemStack) -> Vec<(&'static Enchantment, i32)> {
    if stack.is_empty() {
        return Vec::new();
    }
    if stack.item == &Item::ENCHANTED_BOOK {
        if let Some(stored) = stack.get_data_component::<StoredEnchantmentsImpl>() {
            return stored
                .enchantment
                .iter()
                .map(|(e, lvl)| (*e, *lvl))
                .collect();
        }
    } else if let Some(ench) = stack.get_data_component::<EnchantmentsImpl>() {
        return ench.enchantment.iter().map(|(e, lvl)| (*e, *lvl)).collect();
    }
    Vec::new()
}

/// `EnchantmentHelper.hasAnyEnchantments` (EnchantmentHelper.java:85-88): checks both the
/// `ENCHANTMENTS` and `STORED_ENCHANTMENTS` components regardless of the item type.
#[must_use]
pub fn has_any_enchantments(stack: &ItemStack) -> bool {
    stack
        .get_data_component::<EnchantmentsImpl>()
        .is_some_and(|c| !c.enchantment.is_empty())
        || stack
            .get_data_component::<StoredEnchantmentsImpl>()
            .is_some_and(|c| !c.enchantment.is_empty())
}

/// Vanilla `GrindstoneMenu` refreshes after repair-slot changes and after result `onTake`
/// clears those slots (`GrindstoneMenu.java:66-77, 110-120, 242-252`).
const fn refreshes_result_for_slot(slot_index: i32) -> bool {
    slot_index >= 0 && slot_index <= GrindstoneScreenHandler::RESULT_SLOT as i32
}

pub fn set_enchantments(result: &mut ItemStack, enchantments: Vec<(&'static Enchantment, i32)>) {
    if result.is_empty() {
        return;
    }
    if enchantments.is_empty() {
        result.patch.retain(|(id, _)| {
            *id != DataComponent::Enchantments && *id != DataComponent::StoredEnchantments
        });
        return;
    }
    if result.item == &Item::ENCHANTED_BOOK
        || result
            .get_data_component::<StoredEnchantmentsImpl>()
            .is_some()
    {
        let stored = StoredEnchantmentsImpl {
            enchantment: Cow::Owned(enchantments),
        };
        result.set_data_component(stored);
    } else {
        let ench = EnchantmentsImpl {
            enchantment: Cow::Owned(enchantments),
        };
        result.set_data_component(ench);
    }
}

pub struct GrindstoneScreenHandler {
    pub inventory: Arc<dyn Inventory>,
    behaviour: ScreenHandlerBehaviour,
}

impl GrindstoneScreenHandler {
    pub const MAX_NAME_LENGTH: usize = 35;
    pub const INPUT_SLOT: usize = 0;
    pub const ADDITIONAL_SLOT: usize = 1;
    pub const RESULT_SLOT: usize = 2;
    pub const INV_SLOT_START: i32 = 3;
    pub const INV_SLOT_END: i32 = 30;
    pub const USE_ROW_SLOT_START: i32 = 30;
    pub const USE_ROW_SLOT_END: i32 = 39;

    pub fn new(
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        inventory: Arc<dyn Inventory>,
    ) -> Self {
        let mut handler = Self {
            inventory: inventory.clone(),
            behaviour: ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Grindstone)),
        };

        // Slot 0: Input slot
        handler.add_slot(Arc::new(GrindstoneInputSlot::new(
            inventory.clone(),
            Self::INPUT_SLOT,
        )));
        // Slot 1: Additional slot
        handler.add_slot(Arc::new(GrindstoneInputSlot::new(
            inventory.clone(),
            Self::ADDITIONAL_SLOT,
        )));
        // Slot 2: Result slot
        handler.add_slot(Arc::new(GrindstoneResultSlot::new(
            inventory,
            Self::RESULT_SLOT,
        )));

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        handler.add_player_slots(&player_inventory);

        handler
    }

    pub fn create_result(&mut self) {
        let input = self.inventory.get_stack(Self::INPUT_SLOT);
        let additional = self.inventory.get_stack(Self::ADDITIONAL_SLOT);
        let result = Self::compute_result(&input, &additional);
        self.inventory.set_stack(Self::RESULT_SLOT, result);
    }

    #[must_use]
    pub fn compute_result(input: &ItemStack, additional: &ItemStack) -> ItemStack {
        let has_an_item = !input.is_empty() || !additional.is_empty();
        if !has_an_item {
            return ItemStack::EMPTY.clone();
        }

        if input.item_count <= 1 && additional.item_count <= 1 {
            let has_both_items = !input.is_empty() && !additional.is_empty();
            if has_both_items {
                Self::merge_items(input, additional)
            } else {
                let item = if input.is_empty() { additional } else { input };
                if has_any_enchantments(item) {
                    Self::remove_non_curses_from(item.clone())
                } else {
                    ItemStack::EMPTY.clone()
                }
            }
        } else {
            ItemStack::EMPTY.clone()
        }
    }

    #[must_use]
    pub fn merge_items(input: &ItemStack, additional: &ItemStack) -> ItemStack {
        if input.item != additional.item {
            return ItemStack::EMPTY.clone();
        }

        let max_damage1 = input.get_max_damage().unwrap_or(0);
        let max_damage2 = additional.get_max_damage().unwrap_or(0);
        let durability = max_damage1.max(max_damage2);
        let remaining1 = max_damage1 - input.get_damage();
        let remaining2 = max_damage2 - additional.get_damage();
        let remaining = remaining1 + remaining2 + durability * 5 / 100;
        let count = if input.is_damageable() {
            1
        } else {
            // `ItemStack.isSameItemSameComponents` (GrindstoneMenu.java:155).
            if input.get_max_stack_size() < 2 || !input.are_items_and_components_equal(additional)
            {
                return ItemStack::EMPTY.clone();
            }
            2
        };

        let mut new_item = input.copy_with_count(count);
        if new_item.is_damageable() {
            new_item.set_data_component(MaxDamageImpl {
                max_damage: durability,
            });
            new_item.set_damage((durability - remaining).max(0));
        }

        Self::merge_enchants_from(&mut new_item, additional);
        Self::remove_non_curses_from(new_item)
    }

    pub fn merge_enchants_from(target: &mut ItemStack, source: &ItemStack) {
        let mut target_enchantments = get_enchantments_for_crafting(target);
        let source_enchantments = get_enchantments_for_crafting(source);

        for (enchant, level) in source_enchantments {
            let is_curse = enchant.has_tag(&EnchantmentTag::MINECRAFT_CURSE);
            if let Some(target_entry) = target_enchantments.iter_mut().find(|(e, _)| *e == enchant)
            {
                if !is_curse || target_entry.1 == 0 {
                    target_entry.1 = target_entry.1.max(level);
                }
            } else {
                target_enchantments.push((enchant, level));
            }
        }

        set_enchantments(target, target_enchantments);
    }

    #[must_use]
    pub fn remove_non_curses_from(mut item: ItemStack) -> ItemStack {
        let enchantments = get_enchantments_for_crafting(&item);
        let curses: Vec<(&'static Enchantment, i32)> = enchantments
            .into_iter()
            .filter(|(ench, _)| ench.has_tag(&EnchantmentTag::MINECRAFT_CURSE))
            .collect();

        let curses_count = curses.len();

        if item.item == &Item::ENCHANTED_BOOK && curses_count == 0 {
            item.item = &Item::BOOK;
        }

        set_enchantments(&mut item, curses);

        let mut repair_cost = 0;
        for _ in 0..curses_count {
            repair_cost = calculate_increased_repair_cost(repair_cost);
        }

        item.set_repair_cost(repair_cost);
        item
    }

    #[must_use]
    pub fn calculate_experience_amount(input: &ItemStack, additional: &ItemStack) -> i32 {
        let mut amount = 0;
        amount += Self::get_experience_from_item(input);
        amount += Self::get_experience_from_item(additional);

        if amount > 0 {
            let half_amount = ((f64::from(amount)) / 2.0).ceil() as i32;
            let random_bonus = if half_amount > 0 {
                (rand::random::<u32>() as usize % half_amount as usize) as i32
            } else {
                0
            };
            half_amount + random_bonus
        } else {
            0
        }
    }

    #[must_use]
    pub fn get_experience_from_item(item: &ItemStack) -> i32 {
        let mut amount = 0;
        let enchantments = get_enchantments_for_crafting(item);

        for (enchant, lvl) in enchantments {
            if !enchant.has_tag(&EnchantmentTag::MINECRAFT_CURSE) {
                amount += enchant.min_cost.calculate(lvl);
            }
        }

        amount
    }
}

impl ScreenHandler for GrindstoneScreenHandler {
    /// Port of `GrindstoneMenu.java:207-209`: the block at the opening position must still be
    /// `Blocks.GRINDSTONE` and the player must still be within
    /// `blockInteractionRange() + 4.0` (`AbstractContainerMenu.java:93-95`).
    fn container_access(&self) -> crate::screen_handler::ContainerAccess {
        crate::screen_handler::ContainerAccess::Block(|block| {
            block.id == pumpkin_data::Block::GRINDSTONE.id
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        self.inventory.on_close();
        for i in 0..2 {
            let stack = self.inventory.remove_stack(i);
            if !stack.is_empty() {
                offer_or_drop_stack(player, stack);
            }
        }
        self.inventory
            .set_stack(Self::RESULT_SLOT, ItemStack::EMPTY.clone());
    }

    /// `GrindstoneMenu.quickMoveStack` (GrindstoneMenu.java:211-252).
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let slot = self.get_behaviour().slots.get(slot_index as usize).cloned();

        let Some(slot) = slot else {
            return ItemStack::EMPTY.clone();
        };
        if !slot.has_stack() {
            return ItemStack::EMPTY.clone();
        }

        let mut item = slot.get_cloned_stack();
        let stack_left = item.clone();

        if slot_index as usize == Self::RESULT_SLOT {
            if !self.insert_item(
                &mut item,
                Self::INV_SLOT_START,
                Self::USE_ROW_SLOT_END,
                true,
            ) {
                return ItemStack::EMPTY.clone();
            }
            slot.on_quick_move_crafted(item.clone(), stack_left.clone());
        } else if slot_index as usize != Self::INPUT_SLOT
            && slot_index as usize != Self::ADDITIONAL_SLOT
        {
            let input_empty = self.inventory.get_stack(Self::INPUT_SLOT).is_empty();
            let additional_empty = self.inventory.get_stack(Self::ADDITIONAL_SLOT).is_empty();

            if !input_empty && !additional_empty {
                if (Self::INV_SLOT_START..Self::INV_SLOT_END).contains(&slot_index) {
                    if !self.insert_item(
                        &mut item,
                        Self::USE_ROW_SLOT_START,
                        Self::USE_ROW_SLOT_END,
                        false,
                    ) {
                        return ItemStack::EMPTY.clone();
                    }
                } else if (Self::USE_ROW_SLOT_START..Self::USE_ROW_SLOT_END).contains(&slot_index)
                    && !self.insert_item(
                        &mut item,
                        Self::INV_SLOT_START,
                        Self::INV_SLOT_END,
                        false,
                    )
                {
                    return ItemStack::EMPTY.clone();
                }
            } else if !self.insert_item(
                &mut item,
                Self::INPUT_SLOT as i32,
                Self::RESULT_SLOT as i32,
                false,
            ) {
                return ItemStack::EMPTY.clone();
            }
        } else if !self.insert_item(
            &mut item,
            Self::INV_SLOT_START,
            Self::USE_ROW_SLOT_END,
            false,
        ) {
            return ItemStack::EMPTY.clone();
        }

        if item.is_empty() {
            slot.set_stack(ItemStack::EMPTY.clone());
        } else {
            slot.set_stack(item.clone());
        }

        if item.item_count == stack_left.item_count {
            return ItemStack::EMPTY.clone();
        }

        slot.on_take_item(player, &item);
        self.create_result();
        self.send_content_updates();
        stack_left
    }

    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        self.internal_on_slot_click(slot_index, button, action_type, player);
        if refreshes_result_for_slot(slot_index) {
            self.create_result();
            self.send_content_updates();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_equipment_slots, entity_equipment::EntityEquipment};
    use pumpkin_world::inventory::SimpleInventory;
    use std::sync::Mutex;

    fn handler() -> GrindstoneScreenHandler {
        let player_inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        GrindstoneScreenHandler::new(0, &player_inventory, Arc::new(SimpleInventory::new(3)))
    }

    #[test]
    fn repair_cost_matches_vanilla_formula() {
        assert_eq!(calculate_increased_repair_cost(0), 1);
        assert_eq!(calculate_increased_repair_cost(1), 3);
        assert_eq!(calculate_increased_repair_cost(3), 7);
        // Saturates rather than overflowing i32.
        assert_eq!(calculate_increased_repair_cost(i32::MAX), i32::MAX);
        assert_eq!(calculate_increased_repair_cost(i32::MAX / 2), i32::MAX);
    }

    #[test]
    fn merging_two_damaged_swords_averages_durability_plus_bonus() {
        let mut a = ItemStack::new(1, &Item::IRON_PICKAXE);
        a.set_damage(100);
        let mut b = ItemStack::new(1, &Item::IRON_PICKAXE);
        b.set_damage(150);

        let result = GrindstoneScreenHandler::merge_items(&a, &b);
        assert!(result.item == &Item::IRON_PICKAXE);
        // durability = max_damage(250); remaining = (250-100)+(250-150)+250*5/100 = 150+100+12 = 262
        // damage = max(250-262, 0) = 0
        assert_eq!(result.get_damage(), 0);
    }

    #[test]
    fn merging_mismatched_items_returns_empty() {
        let a = ItemStack::new(1, &Item::IRON_PICKAXE);
        let b = ItemStack::new(1, &Item::DIAMOND_PICKAXE);
        assert!(GrindstoneScreenHandler::merge_items(&a, &b).is_empty());
    }

    #[test]
    fn non_damageable_stack_of_two_matching_books_merges() {
        let a = ItemStack::new(1, &Item::BOOK);
        let b = ItemStack::new(1, &Item::BOOK);
        let result = GrindstoneScreenHandler::merge_items(&a, &b);
        assert!(result.item == &Item::BOOK);
        assert_eq!(result.item_count, 2);
    }

    #[test]
    fn non_damageable_stack_of_two_non_matching_items_is_empty() {
        let a = ItemStack::new(1, &Item::BOOK);
        let mut b = ItemStack::new(1, &Item::BOOK);
        b.set_custom_name("Different".to_string());
        assert!(GrindstoneScreenHandler::merge_items(&a, &b).is_empty());
    }

    #[test]
    fn single_enchanted_item_strips_non_curses() {
        let mut item = ItemStack::new(1, &Item::IRON_PICKAXE);
        item.enchant(&Enchantment::EFFICIENCY, 3);
        item.enchant(&Enchantment::VANISHING_CURSE, 1);

        let result = GrindstoneScreenHandler::compute_result(&item, &ItemStack::EMPTY.clone());
        assert_eq!(result.get_enchantment_level(&Enchantment::EFFICIENCY), 0);
        assert_eq!(
            result.get_enchantment_level(&Enchantment::VANISHING_CURSE),
            1
        );
        // One remaining curse: `calculateIncreasedRepairCost(0)` (GrindstoneMenu.java:192-196).
        assert_eq!(result.get_repair_cost(), 1);
    }

    #[test]
    fn plain_item_alone_yields_no_result() {
        let item = ItemStack::new(1, &Item::IRON_PICKAXE);
        let result = GrindstoneScreenHandler::compute_result(&item, &ItemStack::EMPTY.clone());
        assert!(result.is_empty());
    }

    #[test]
    fn curse_transfers_onto_a_merge_target_that_lacks_it() {
        let mut a = ItemStack::new(1, &Item::IRON_PICKAXE);
        a.enchant(&Enchantment::EFFICIENCY, 2);
        let mut b = ItemStack::new(1, &Item::IRON_PICKAXE);
        b.enchant(&Enchantment::VANISHING_CURSE, 1);

        let result = GrindstoneScreenHandler::merge_items(&a, &b);
        // `a` has no vanishing curse yet, so vanilla's `newEnchantments.getLevel(enchant) == 0`
        // check lets it transfer during the merge; `remove_non_curses_from` then strips the
        // non-curse Efficiency but keeps the curse.
        assert_eq!(
            result.get_enchantment_level(&Enchantment::VANISHING_CURSE),
            1
        );
        assert_eq!(result.get_enchantment_level(&Enchantment::EFFICIENCY), 0);
    }

    #[test]
    fn enchanted_book_with_no_remaining_enchantments_becomes_a_plain_book() {
        let mut book = ItemStack::new(1, &Item::ENCHANTED_BOOK);
        set_enchantments(&mut book, vec![(&Enchantment::EFFICIENCY, 3)]);

        let result = GrindstoneScreenHandler::remove_non_curses_from(book);
        assert!(result.item == &Item::BOOK);
    }

    /// `EnchantmentHelper.hasAnyEnchantments` looks at both components, so a non-book item
    /// carrying only stored enchantments is still accepted by the repair slots.
    #[test]
    fn has_any_enchantments_checks_both_components() {
        let mut book = ItemStack::new(1, &Item::ENCHANTED_BOOK);
        set_enchantments(&mut book, vec![(&Enchantment::EFFICIENCY, 3)]);
        assert!(has_any_enchantments(&book));
        let mut pickaxe = ItemStack::new(1, &Item::IRON_PICKAXE);
        assert!(!has_any_enchantments(&pickaxe));
        pickaxe.enchant(&Enchantment::EFFICIENCY, 1);
        assert!(has_any_enchantments(&pickaxe));
    }

    #[test]
    fn experience_from_item_sums_non_curse_min_costs() {
        let mut item = ItemStack::new(1, &Item::IRON_PICKAXE);
        item.enchant(&Enchantment::EFFICIENCY, 1);
        item.enchant(&Enchantment::VANISHING_CURSE, 1);

        let expected = Enchantment::EFFICIENCY.min_cost.calculate(1);
        assert_eq!(
            GrindstoneScreenHandler::get_experience_from_item(&item),
            expected
        );
    }

    #[test]
    fn taking_result_refreshes_the_output_after_inputs_are_cleared() {
        // `GrindstoneMenu.onTake` clears both inputs and `slotsChanged` recreates the result
        // (`GrindstoneMenu.java:66-77, 110-120`).
        assert!(refreshes_result_for_slot(0));
        assert!(refreshes_result_for_slot(1));
        assert!(refreshes_result_for_slot(2));
        assert!(!refreshes_result_for_slot(3));
        assert!(!refreshes_result_for_slot(-999));
    }

    #[test]
    fn placing_two_matching_pickaxes_refreshes_the_merged_result() {
        let mut handler = handler();
        handler
            .inventory
            .set_stack(0, ItemStack::new(1, &Item::IRON_PICKAXE));
        handler
            .inventory
            .set_stack(1, ItemStack::new(1, &Item::IRON_PICKAXE));
        handler.create_result();

        let result_slot = handler.get_behaviour().slots[2].clone();
        assert!(result_slot.has_stack());
        assert!(result_slot.get_cloned_stack().item == &Item::IRON_PICKAXE);
    }
}

use crate::block::entities::{BlockEntity, PropertyDelegate};
use crate::world::World;
use pumpkin_data::BlockDirection;
use pumpkin_data::block_properties::CrafterLikeProperties;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::crafting::recipes::RecipeInputInventory;
use pumpkin_inventory::{Clearable, Inventory, sync_write_items_to_nbt};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;
use std::any::Any;
use std::array::from_fn;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub struct CrafterBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    pub crafting_ticks_remaining: AtomicI32,
    pub triggered: AtomicBool,
    pub disabled_slots: [AtomicBool; Self::INVENTORY_SIZE],
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
}

impl BlockEntity for CrafterBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sync_write_items_to_nbt(items.as_slice(), nbt);
        nbt.put_int(
            "crafting_ticks_remaining",
            self.crafting_ticks_remaining.load(Ordering::Relaxed),
        );
        // `addDisabledSlots` always writes the array, even when empty, and `addTriggered`
        // writes an int (`CrafterBlockEntity.java:212-226`).
        self.write_disabled_slots(nbt);
        nbt.put_int(
            "triggered",
            i32::from(self.triggered.load(Ordering::Relaxed)),
        );
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let disabled_slots: [AtomicBool; Self::INVENTORY_SIZE] =
            from_fn(|_| AtomicBool::new(false));
        if let Some(disabled_indices) = nbt.get_int_array("disabled_slots") {
            for &index in disabled_indices {
                if let Ok(slot) = usize::try_from(index)
                    && slot < Self::INVENTORY_SIZE
                {
                    disabled_slots[slot].store(true, Ordering::Relaxed);
                }
            }
        }

        let crafter = Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            crafting_ticks_remaining: AtomicI32::new(
                nbt.get_int("crafting_ticks_remaining").unwrap_or(0),
            ),
            // Vanilla `getIntOr("triggered", 0)`; older Pumpkin saves wrote a boolean.
            triggered: AtomicBool::new(
                nbt.get_int("triggered")
                    .map_or_else(|| nbt.get_bool("triggered").unwrap_or(false), |t| t == 1),
            ),
            disabled_slots,
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        };

        let mut items = crafter
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crafter.read_data(nbt, &mut *items);
        drop(items);

        // Vanilla loadAdditional only keeps a loaded disabled flag if the slot is
        // still empty once items are loaded (slotCanBeDisabled gates both directions).
        for slot in 0..Self::INVENTORY_SIZE {
            if crafter.disabled_slots[slot].load(Ordering::Relaxed)
                && !crafter
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)[slot]
                    .is_empty()
            {
                crafter.disabled_slots[slot].store(false, Ordering::Relaxed);
            }
        }
        crafter
    }

    /// Vanilla `CrafterBlockEntity.serverTick` (`CrafterBlockEntity.java:236-245`):
    /// counts the crafting animation down and clears `CRAFTING` when it reaches zero.
    fn tick(&self, world: &Arc<World>) {
        let remaining = self.crafting_ticks_remaining.load(Ordering::Relaxed) - 1;
        if remaining < 0 {
            return;
        }
        self.crafting_ticks_remaining
            .store(remaining, Ordering::Relaxed);
        if remaining != 0 {
            return;
        }
        let block = world.get_block(&self.position);
        let state = world.get_block_state(&self.position);
        let mut props = CrafterLikeProperties::from_state_id(state.id);
        if !props.crafting {
            return;
        }
        props.crafting = false;
        world.set_block_state(
            &self.position,
            props.to_state_id(block),
            BlockFlags::NOTIFY_ALL,
        );
    }

    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self)
    }

    fn is_comparator_dirty(&self) -> bool {
        self.comparator_dirty.load(Ordering::Relaxed)
    }

    fn clear_comparator_dirty(&self) {
        self.comparator_dirty.store(false, Ordering::Relaxed);
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sync_write_items_to_nbt(items.as_slice(), &mut nbt);
        drop(items);
        nbt.put_int(
            "crafting_ticks_remaining",
            self.crafting_ticks_remaining.load(Ordering::Relaxed),
        );
        self.write_disabled_slots(&mut nbt);
        nbt.put_int(
            "triggered",
            i32::from(self.triggered.load(Ordering::Relaxed)),
        );
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_property_delegate(self: Arc<Self>) -> Option<Arc<dyn PropertyDelegate>> {
        Some(self)
    }
}

/// Vanilla's anonymous `ContainerData` on `CrafterBlockEntity`
/// (`CrafterBlockEntity.java:38-59`): ten entries, indices 0-8 are the per-slot disabled
/// flags and index 9 is `triggered`.
impl PropertyDelegate for CrafterBlockEntity {
    fn get_property(&self, index: i32) -> i32 {
        match index {
            Self::TRIGGERED_PROPERTY_INDEX => i32::from(self.triggered.load(Ordering::Relaxed)),
            _ => usize::try_from(index)
                .ok()
                .and_then(|slot| self.disabled_slots.get(slot))
                .map_or(0, |disabled| i32::from(disabled.load(Ordering::Relaxed))),
        }
    }

    fn set_property(&self, index: i32, value: i32) {
        match index {
            Self::TRIGGERED_PROPERTY_INDEX => {
                self.triggered.store(value == 1, Ordering::Relaxed);
            }
            _ => {
                if let Ok(slot) = usize::try_from(index)
                    && let Some(disabled) = self.disabled_slots.get(slot)
                {
                    disabled.store(value == 1, Ordering::Relaxed);
                }
            }
        }
    }

    fn get_properties_size(&self) -> i32 {
        Self::PROPERTY_COUNT
    }
}

impl CrafterBlockEntity {
    pub const INVENTORY_SIZE: usize = 9;
    pub const ID: &'static str = "minecraft:crafter";
    /// `ContainerData` index of the `triggered` flag (`CrafterBlockEntity.java:44`).
    pub const TRIGGERED_PROPERTY_INDEX: i32 = 9;
    /// `ContainerData.getCount` (`CrafterBlockEntity.java:57`).
    pub const PROPERTY_COUNT: i32 = 10;

    /// Vanilla `CrafterBlockEntity.setTriggered` (`CrafterBlockEntity.java:228-230`),
    /// called from `CrafterBlock.setBlockEntityTriggered` (`CrafterBlock.java:100-104`).
    pub fn set_triggered(&self, triggered: bool) {
        self.triggered.store(triggered, Ordering::Relaxed);
        self.mark_dirty();
    }

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            crafting_ticks_remaining: AtomicI32::new(0),
            triggered: AtomicBool::new(false),
            disabled_slots: from_fn(|_| AtomicBool::new(false)),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        }
    }

    /// Vanilla `CrafterBlockEntity.slotCanBeDisabled`: a slot can only be toggled
    /// while it currently holds no item.
    pub fn slot_can_be_disabled(&self, slot: usize) -> bool {
        slot < Self::INVENTORY_SIZE
            && self
                .items
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[slot]
                .is_empty()
    }

    /// Vanilla `CrafterBlockEntity.setSlotState`.
    pub fn set_slot_state(&self, slot: usize, enabled: bool) {
        if self.slot_can_be_disabled(slot) {
            self.disabled_slots[slot].store(!enabled, Ordering::Relaxed);
            self.mark_dirty();
        }
    }

    /// Vanilla `CrafterBlockEntity.setCraftingTicksRemaining`
    /// (`CrafterBlockEntity.java:247-249`).
    pub fn set_crafting_ticks_remaining(&self, ticks: i32) {
        self.crafting_ticks_remaining
            .store(ticks, Ordering::Relaxed);
    }

    /// Vanilla `CrafterBlockEntity.isTriggered` (`CrafterBlockEntity.java:233-235`).
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Relaxed)
    }

    /// Vanilla `CrafterBlockEntity.getRedstoneSignal` (`CrafterBlockEntity.java:251-262`):
    /// counts slots that hold an item or are disabled.
    #[must_use]
    pub fn get_redstone_signal(&self) -> u8 {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut count = 0;
        for (slot, stack) in items.iter().enumerate() {
            if !stack.is_empty() || self.disabled_slots[slot].load(Ordering::Relaxed) {
                count += 1;
            }
        }
        count
    }

    /// Vanilla `CrafterBlockEntity.addDisabledSlots` (`CrafterBlockEntity.java:212-222`).
    fn write_disabled_slots(&self, nbt: &mut NbtCompound) {
        let disabled_indices: Vec<i32> = self
            .disabled_slots
            .iter()
            .enumerate()
            .filter(|(_, disabled)| disabled.load(Ordering::Relaxed))
            .map(|(slot, _)| slot as i32)
            .collect();
        nbt.put("disabled_slots", NbtTag::IntArray(disabled_indices));
    }

    /// Vanilla `CrafterBlockEntity.isSlotDisabled`.
    #[must_use]
    pub fn is_slot_disabled(&self, slot: usize) -> bool {
        slot < Self::INVENTORY_SIZE && self.disabled_slots[slot].load(Ordering::Relaxed)
    }
}

impl Inventory for CrafterBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.iter().all(ItemStack::is_empty)
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items[slot].clone()
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone());
        self.mark_dirty();
        removed
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = if !items[slot].is_empty() && amount > 0 {
            items[slot].split(amount)
        } else {
            ItemStack::EMPTY.clone()
        };
        self.mark_dirty();
        res
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        // Vanilla `setItem`: placing an item into a disabled slot re-enables it.
        if self.is_slot_disabled(slot) {
            self.set_slot_state(slot, true);
        }
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items[slot] = stack;
        self.mark_dirty();
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn can_insert_through_face(
        &self,
        slot: usize,
        _stack: &ItemStack,
        _direction: BlockDirection,
    ) -> bool {
        !self.is_slot_disabled(slot)
    }

    /// Vanilla `CrafterBlockEntity.canPlaceItem` (`CrafterBlockEntity.java:88-100`):
    /// inputs are distributed across enabled slots by count, preserving the first later
    /// empty or smaller matching stack as the insertion target.
    fn can_place_item(&self, slot: usize, _stack: &ItemStack) -> bool {
        if slot >= Self::INVENTORY_SIZE || self.is_slot_disabled(slot) {
            return false;
        }

        let current = self.get_stack(slot);
        if current.item_count >= current.get_max_stack_size() {
            return false;
        }
        if current.is_empty() {
            return true;
        }

        for later_slot in slot + 1..Self::INVENTORY_SIZE {
            if self.is_slot_disabled(later_slot) {
                continue;
            }
            let later = self.get_stack(later_slot);
            if later.is_empty()
                || (later.item_count < current.item_count
                    && later.are_items_and_components_equal(&current))
            {
                return false;
            }
        }

        true
    }
}

/// Vanilla `CrafterBlockEntity.getWidth`/`getHeight` (`CrafterBlockEntity.java:195-203`):
/// the crafter is a `CraftingContainer`, so its nine slots are a 3x3 recipe grid.
/// Disabled slots are simply empty ones, so they need no special handling here -
/// `asCraftInput` (`CraftingContainer.java:15-21`) reads the raw item list.
impl RecipeInputInventory for CrafterBlockEntity {
    fn get_width(&self) -> usize {
        3
    }

    fn get_height(&self) -> usize {
        3
    }
}

impl Clearable for CrafterBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.fill_with(|| ItemStack::EMPTY.clone());
        self.mark_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::CrafterBlockEntity;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_inventory::Inventory;
    use pumpkin_inventory::crafting::crafting_screen_handler::match_crafting_recipe;
    use pumpkin_util::math::position::BlockPos;

    fn crafter() -> CrafterBlockEntity {
        CrafterBlockEntity::new(BlockPos::new(0, 0, 0))
    }

    /// The crafter is a `CraftingContainer`, so `CrafterBlock.dispenseFrom` can look a
    /// recipe up straight out of its nine slots (`CrafterBlock.java:152-153`).
    #[test]
    fn crafter_contents_are_a_recipe_input() {
        let crafter = crafter();
        for slot in [0, 1, 3, 4] {
            crafter.set_stack(slot, ItemStack::new(1, &Item::OAK_PLANKS));
        }
        let result =
            match_crafting_recipe(&crafter, None).expect("four planks are a crafting table");
        assert_eq!(result.item_id, "minecraft:crafting_table");
    }

    /// A disabled slot is an empty one, so it just shrinks the trimmed input.
    #[test]
    fn a_disabled_slot_does_not_block_a_match() {
        let crafter = crafter();
        crafter.set_slot_state(8, false);
        for slot in [0, 1, 3, 4] {
            crafter.set_stack(slot, ItemStack::new(1, &Item::OAK_PLANKS));
        }
        assert!(crafter.is_slot_disabled(8));
        assert!(match_crafting_recipe(&crafter, None).is_some());
    }

    /// `saveAdditional` writes `triggered` as an int and always writes `disabled_slots`
    /// (`CrafterBlockEntity.java:138-148`, `212-226`).
    #[test]
    fn nbt_uses_vanilla_triggered_and_disabled_slots_shapes() {
        use crate::block::entities::BlockEntity;
        use pumpkin_nbt::compound::NbtCompound;

        let crafter = crafter();
        crafter.set_triggered(true);
        let mut nbt = NbtCompound::new();
        crafter.write_nbt(&mut nbt);
        assert_eq!(nbt.get_int("triggered"), Some(1));
        assert_eq!(nbt.get_int_array("disabled_slots"), Some(&[][..]));

        let loaded = CrafterBlockEntity::from_nbt(&nbt, BlockPos::new(0, 0, 0));
        assert!(loaded.is_triggered());
    }

    #[test]
    fn an_unmatched_grid_yields_no_recipe() {
        let crafter = crafter();
        crafter.set_stack(0, ItemStack::new(1, &Item::DIRT));
        crafter.set_stack(4, ItemStack::new(1, &Item::DIRT));
        assert!(match_crafting_recipe(&crafter, None).is_none());
    }
}

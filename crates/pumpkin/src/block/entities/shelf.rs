use crate::block::entities::BlockEntity;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::{Clearable, Inventory, sync_write_items_to_nbt};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;
use std::any::Any;
use std::array::from_fn;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};

pub struct ShelfBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    /// `ShelfBlockEntity.alignItemsToBottom` (`ShelfBlockEntity.java:36`), saved and loaded
    /// under `align_items_to_bottom` (`ShelfBlockEntity.java:47,54`) and repeated in the
    /// update tag (`:66`) because the renderer reads it.
    pub align_items_to_bottom: AtomicBool,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
}

impl BlockEntity for ShelfBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_inventory_nbt(nbt, true);
        nbt.put_bool(
            "align_items_to_bottom",
            self.align_items_to_bottom.load(Ordering::Relaxed),
        );
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut shelf = Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            align_items_to_bottom: AtomicBool::new(
                nbt.get_bool("align_items_to_bottom").unwrap_or(false),
            ),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        };

        pumpkin_inventory::sync_read_items_from_nbt(
            nbt,
            shelf
                .items
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );

        shelf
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
        nbt.put_bool(
            "align_items_to_bottom",
            self.align_items_to_bottom.load(Ordering::Relaxed),
        );
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ShelfBlockEntity {
    pub const INVENTORY_SIZE: usize = 3;
    pub const ID: &'static str = "minecraft:shelf";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            align_items_to_bottom: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        }
    }

    /// `ShelfBlockEntity.getAlignItemsToBottom` (`ShelfBlockEntity.java:135-137`).
    pub fn get_align_items_to_bottom(&self) -> bool {
        self.align_items_to_bottom.load(Ordering::Relaxed)
    }

    /// `ShelfBlockEntity.swapItemNoUpdate` (`ShelfBlockEntity.java:81-85`): returns the stack
    /// currently in `slot` and puts `held_item_stack` in its place.
    pub fn swap_item_no_update(&self, slot: usize, held_item_stack: ItemStack) -> ItemStack {
        let retrieved_item = self.remove_stack(slot);
        self.set_stack(slot, held_item_stack);
        retrieved_item
    }

    /// `ShelfBlockEntity.setChanged(GameEvent)` (`ShelfBlockEntity.java:87-97`): flags the chunk,
    /// optionally posts a vibration, and re-sends the block entity data to viewers
    /// (`sendBlockUpdated(pos, state, state, 3)`), which is how clients see shelf contents change
    /// without a block-state edit.
    ///
    /// The vanilla caller (`ShelfBlock.swapSingleItem`, `ShelfBlock.java:213-217`) suppresses the
    /// vibration only when the new item carries a `minecraft:use_effects` component with
    /// `interact_vibrations=false`; that flag is not modelled in this fork's component data
    /// (vanilla defaults it to `true`, `UseEffects.java:9`), so callers here always pass
    /// [`Some`] to keep the default vibration behaviour.
    pub fn set_changed_with_game_event(&self, world: &Arc<World>, event: Option<GameEvent>) {
        self.mark_dirty();
        let state_id = world.get_block_state_id(&self.position);
        if let Some(event) = event {
            emit_game_event(
                world,
                &event,
                self.position.to_centered_f64(),
                &GameEventContext {
                    source_entity: None,
                    affected_block_state: Some(state_id),
                },
            );
        }
        // Vanilla `ShelfBlockEntity.setChanged(GameEvent)` sends the block update immediately
        // (`ShelfBlockEntity.java:87-95`), including when the block state itself is unchanged.
        if let Some(block_entity) = world.get_block_entity(&self.position) {
            world.update_block_entity(&block_entity);
            let changed_block = world.get_block(&self.position);
            world.update_comparators(&self.position, changed_block);
            self.clear_dirty();
        } else {
            world.set_block_state(&self.position, state_id, BlockFlags::NOTIFY_ALL);
        }
    }
}

impl Inventory for ShelfBlockEntity {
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
}

impl Clearable for ShelfBlockEntity {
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
    use super::ShelfBlockEntity;
    use crate::block::entities::BlockEntity;
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_util::math::position::BlockPos;
    use std::sync::atomic::Ordering;

    #[test]
    fn align_items_to_bottom_round_trips_through_nbt() {
        let pos = BlockPos::new(1, 64, 2);
        let entity = ShelfBlockEntity::new(pos);
        entity.align_items_to_bottom.store(true, Ordering::Relaxed);

        let mut nbt = NbtCompound::new();
        entity.write_nbt(&mut nbt);
        assert_eq!(nbt.get_bool("align_items_to_bottom"), Some(true));

        let loaded = ShelfBlockEntity::from_nbt(&nbt, pos);
        assert!(loaded.align_items_to_bottom.load(Ordering::Relaxed));
    }

    #[test]
    fn align_items_to_bottom_defaults_to_false() {
        let loaded = ShelfBlockEntity::from_nbt(&NbtCompound::new(), BlockPos::new(0, 0, 0));
        assert!(!loaded.align_items_to_bottom.load(Ordering::Relaxed));
    }
}

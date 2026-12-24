use super::BlockEntity;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};
use pumpkin_data::block_properties::CampfireLikeProperties;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::recipes::{CookingRecipeKind, get_cooking_recipe_with_ingredient};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::chunk::io::Dirtiable;
use pumpkin_world::inventory::{Clearable, Inventory, sync_write_items_to_nbt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub struct CampfireBlockEntity {
    pub position: BlockPos,
    pub items: [Arc<Mutex<ItemStack>>; Self::SLOT_COUNT],
    pub cooking_times: [Mutex<i32>; Self::SLOT_COUNT],
    pub cooking_total_times: [Mutex<i32>; Self::SLOT_COUNT],
    pub dirty: AtomicBool,
}

impl BlockEntity for CampfireBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut items = std::array::from_fn(|_| Arc::new(Mutex::new(ItemStack::EMPTY.clone())));
        if let Some(list) = nbt.get_list("Items") {
            for tag in list {
                if let Some(compound) = tag.extract_compound() {
                    let slot = compound.get_byte("Slot").unwrap_or(0) as usize;
                    if slot < 4
                        && let Some(stack) = ItemStack::read_item_stack(compound)
                    {
                        items[slot] = Arc::new(Mutex::new(stack));
                    }
                }
            }
        }
        let mut cooking_times = [Mutex::new(0), Mutex::new(0), Mutex::new(0), Mutex::new(0)];
        if let Some(arr) = nbt.get_int_array("CookingTimes") {
            for (i, &val) in arr.iter().enumerate().take(4) {
                cooking_times[i] = Mutex::new(val);
            }
        }
        let mut cooking_total_times = [Mutex::new(0), Mutex::new(0), Mutex::new(0), Mutex::new(0)];
        if let Some(arr) = nbt.get_int_array("CookingTotalTimes") {
            for (i, &val) in arr.iter().enumerate().take(4) {
                cooking_total_times[i] = Mutex::new(val);
            }
        }

        Self {
            position,
            items,
            cooking_times,
            cooking_total_times,
            dirty: AtomicBool::new(false),
        }
    }

    fn tick(&self, world: &Arc<World>) {
        let (_block, state) = world.get_block_and_state(&self.position);
        // The campfire block entity ticker is `cooldownTick` while unlit and `cookTick` while
        // lit (`CampfireBlock.java:309-322`).
        if !CampfireLikeProperties::from_state_id(state.id).lit {
            if self.cool_down() {
                self.mark_chunk_dirty(world);
            }
            return;
        }

        let mut changed = false;
        for slot in 0..Self::SLOT_COUNT {
            let stack = self.get_stack(slot);
            if stack.is_empty() {
                continue;
            }
            changed = true;

            let finished = {
                let mut progress = self.cooking_times[slot]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *progress += 1;
                *progress
                    >= *self.cooking_total_times[slot]
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
            };
            if !finished {
                continue;
            }

            // `CampfireBlockEntity.cookTick` (CampfireBlockEntity.java:64-75) drops the item
            // itself when no campfire recipe matches it.
            let mut result = Self::cooking_result(&stack).unwrap_or_else(|| stack.clone());
            if let Some(server) = world.server.upgrade() {
                let mut event = crate::plugin::api::events::block::block_cook::BlockCookEvent::new(
                    self.position,
                    world.clone(),
                    stack,
                    result,
                );
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    continue;
                }
                result = event.result;
            }

            // `CampfireBlockEntity.cookTick` (CampfireBlockEntity.java:67-75) DROPS the
            // finished food with `Containers.dropItemStack` and empties the slot; it never
            // writes the result back onto the campfire. Replacing the raw item in place left
            // cooked food sitting on the campfire forever, so nothing ever popped off and the
            // slot could never be reused.
            world.scatter_stack(
                f64::from(self.position.0.x),
                f64::from(self.position.0.y),
                f64::from(self.position.0.z),
                result,
            );
            // Marks the entity dirty, which sends the emptied slot to clients after this tick.
            self.set_stack(slot, ItemStack::EMPTY.clone());
            emit_game_event(
                world,
                &GameEvent::BlockChange,
                self.position.to_centered_f64(),
                &GameEventContext {
                    source_entity: None,
                    affected_block_state: Some(state.id),
                },
            );
        }

        if changed {
            self.mark_chunk_dirty(world);
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let mut list = Vec::new();
        for (i, item_mutex) in self.items.iter().enumerate() {
            let stack = item_mutex.lock().unwrap_or_else(PoisonError::into_inner);
            if !stack.is_empty() {
                let mut item_nbt = NbtCompound::new();
                item_nbt.put_byte("Slot", i as i8);
                stack.write_item_stack(&mut item_nbt);
                list.push(NbtTag::Compound(item_nbt));
            }
        }
        nbt.put_list("Items", list);

        let mut times = Vec::new();
        for m in &self.cooking_times {
            if let Ok(t) = m.lock() {
                times.push(*t);
            }
        }
        nbt.put("CookingTimes", NbtTag::IntArray(times));

        let mut total_times = Vec::new();
        for m in &self.cooking_total_times {
            if let Ok(t) = m.lock() {
                total_times.push(*t);
            }
        }
        nbt.put("CookingTotalTimes", NbtTag::IntArray(total_times));
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        // `CampfireBlockEntity.getUpdateTag` (`CampfireBlockEntity.java:159-177`) sends the
        // current item list to clients; expose the same payload for block-entity updates.
        let mut items: [ItemStack; 4] = std::array::from_fn(|_| ItemStack::EMPTY.clone());
        for (index, item) in self.items.iter().enumerate() {
            if let Ok(guard) = item.try_lock() {
                items[index] = guard.clone();
            }
        }
        let mut nbt = NbtCompound::new();
        sync_write_items_to_nbt(&items, &mut nbt);
        Some(nbt)
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self)
    }
}

impl CampfireBlockEntity {
    pub const ID: &'static str = "minecraft:campfire";
    pub const SLOT_COUNT: usize = 4;

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: std::array::from_fn(|_| Arc::new(Mutex::new(ItemStack::EMPTY.clone()))),
            cooking_times: [Mutex::new(0), Mutex::new(0), Mutex::new(0), Mutex::new(0)],
            cooking_total_times: [Mutex::new(0), Mutex::new(0), Mutex::new(0), Mutex::new(0)],
            dirty: AtomicBool::new(false),
        }
    }

    /// `CampfireBlockEntity.placeFood` (`CampfireBlockEntity.java:179-198`) without the client
    /// update and game event, which the block sends.
    pub fn add_item(&self, world: &Arc<World>, stack: &mut ItemStack, creative: bool) -> bool {
        let Some(slot) = (0..Self::SLOT_COUNT).find(|&slot| self.get_stack(slot).is_empty()) else {
            return false;
        };
        let Some(recipe) =
            get_cooking_recipe_with_ingredient(stack.item, CookingRecipeKind::CampfireCooking)
        else {
            return false;
        };

        let mut cooking_time = recipe.cookingtime;
        // No slot lock is held here: a plugin handler may inspect this campfire.
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::block::campfire_start::CampfireStartEvent::new(
                    self.position,
                    world.clone(),
                    stack.copy_with_count(1),
                    slot as u8,
                    cooking_time,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
            cooking_time = event.cooking_time;
        }

        *self.cooking_total_times[slot]
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cooking_time;
        *self.cooking_times[slot]
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = 0;
        self.set_stack(slot, stack.copy_with_count(1));
        if !creative {
            stack.decrement(1);
        }
        true
    }

    fn cooking_result(stack: &ItemStack) -> Option<ItemStack> {
        let recipe =
            get_cooking_recipe_with_ingredient(stack.item, CookingRecipeKind::CampfireCooking)?;
        let item = Item::from_registry_key(
            recipe
                .result
                .id
                .strip_prefix("minecraft:")
                .unwrap_or(recipe.result.id),
        )?;
        Some(ItemStack::new(recipe.result.count, item))
    }

    /// `CampfireBlockEntity.cooldownTick` (`CampfireBlockEntity.java:83-96`).
    fn cool_down(&self) -> bool {
        let mut changed = false;
        for (progress, total) in self.cooking_times.iter().zip(&self.cooking_total_times) {
            let total = *total.lock().unwrap_or_else(PoisonError::into_inner);
            let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
            if *progress > 0 {
                *progress = (*progress - 2).clamp(0, total.max(0));
                changed = true;
            }
        }
        changed
    }

    /// `BlockEntity.setChanged` for progress that clients do not see: the chunk is saved, but no
    /// block entity packet is sent.
    fn mark_chunk_dirty(&self, world: &Arc<World>) {
        let _ = world
            .level
            .read_chunk_sync(&self.position.chunk_position(), |chunk| {
                chunk.mark_dirty(true);
            });
    }
}

impl Inventory for CampfireBlockEntity {
    fn size(&self) -> usize {
        self.items.len()
    }

    fn is_empty(&self) -> bool {
        self.items.iter().all(|slot| {
            slot.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        })
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        self.items[slot]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut removed = ItemStack::EMPTY.clone();
        std::mem::swap(
            &mut removed,
            &mut *self.items[slot]
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.dirty.store(true, Ordering::Relaxed);
        removed
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let removed = self.items[slot]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .split(amount);
        self.dirty.store(true, Ordering::Relaxed);
        removed
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        *self.items[slot]
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = stack;
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Clearable for CampfireBlockEntity {
    fn clear(&self) {
        for slot in &self.items {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = ItemStack::EMPTY.clone();
        }
        self.dirty.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockEntity, CampfireBlockEntity};
    use pumpkin_data::{item::Item, item_stack::ItemStack};
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_world::inventory::Inventory;

    #[test]
    fn chunk_data_contains_campfire_items() {
        // `CampfireBlockEntity.getUpdateTag` (`CampfireBlockEntity.java:159-163`) includes items.
        let campfire = CampfireBlockEntity::new(BlockPos::new(0, 64, 0));
        campfire.set_stack(2, ItemStack::new(1, &Item::BEEF));

        let nbt = campfire.chunk_data_nbt().expect("campfire update data");
        let items = nbt.get_list("Items").expect("serialized item list");
        let item = items[0].extract_compound().expect("item compound");
        assert_eq!(item.get_byte("Slot"), Some(2));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn unlit_campfire_cools_two_ticks_at_a_time() {
        // `CampfireBlockEntity.cooldownTick` (`CampfireBlockEntity.java:83-96`).
        let campfire = CampfireBlockEntity::new(BlockPos::new(0, 64, 0));
        *campfire.cooking_times[0].lock().unwrap() = 3;
        *campfire.cooking_total_times[0].lock().unwrap() = 600;

        assert!(campfire.cool_down());
        assert_eq!(*campfire.cooking_times[0].lock().unwrap(), 1);
        assert!(campfire.cool_down());
        assert_eq!(*campfire.cooking_times[0].lock().unwrap(), 0);
        assert!(!campfire.cool_down());
    }

    #[test]
    fn cooking_result_uses_the_campfire_recipe() {
        let cooked = CampfireBlockEntity::cooking_result(&ItemStack::new(1, &Item::BEEF))
            .expect("beef cooks on a campfire");
        assert_eq!(cooked.item.id, Item::COOKED_BEEF.id);
        assert!(CampfireBlockEntity::cooking_result(&ItemStack::new(1, &Item::STICK)).is_none());
    }
}

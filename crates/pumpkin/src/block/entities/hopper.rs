use crate::block::blocks::composter;
use crate::block::entities::BlockEntity;
use crate::entity::EntityBase;
use crate::world::World;
use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::{BlockProperties, FacingHopper, HopperLikeProperties};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockDirection, entity::EntityType, tag};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::inventory::{Clearable, Inventory, sync_write_items_to_nbt};
use std::any::Any;
use std::array::from_fn;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64};

pub struct HopperBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    pub dirty: AtomicBool,
    pub facing: FacingHopper,
    pub cooldown_time: AtomicI32,
    pub ticked_game_time: AtomicI64,
}

#[must_use]
pub fn to_offset(facing: &FacingHopper) -> Vector3<i32> {
    match facing {
        FacingHopper::Down => (0, -1, 0),
        FacingHopper::North => (0, 0, -1),
        FacingHopper::South => (0, 0, 1),
        FacingHopper::West => (-1, 0, 0),
        FacingHopper::East => (1, 0, 0),
    }
    .into()
}

fn output_position(position: BlockPos, state: HopperLikeProperties) -> BlockPos {
    position.offset(to_offset(&state.facing))
}

/// The face of the block in front of a hopper that the hopper itself touches: the opposite of
/// the hopper's own facing, which is the `Direction` vanilla passes to
/// `WorldlyContainer.canPlaceItemThroughFace`.
const fn target_face(facing: FacingHopper) -> BlockDirection {
    match facing {
        FacingHopper::Down => BlockDirection::Up,
        FacingHopper::North => BlockDirection::South,
        FacingHopper::South => BlockDirection::North,
        FacingHopper::West => BlockDirection::East,
        FacingHopper::East => BlockDirection::West,
    }
}

/// `Hopper.SUCK_AABB` is `Block.column(16.0, 11.0, 32.0)`, i.e. the hopper's own
/// column starting at its inner floor, so items resting in the funnel count too.
fn suck_box(position: BlockPos) -> BoundingBox {
    let min = Vector3::new(
        f64::from(position.0.x),
        f64::from(position.0.y) + 11.0 / 16.0,
        f64::from(position.0.z),
    );
    BoundingBox::new(min, min.add_raw(1.0, 32.0 / 16.0 - 11.0 / 16.0, 1.0))
}

fn blocks_hopper_suction(block: &Block, state: &pumpkin_data::BlockState) -> bool {
    state.is_full_cube() && !block.has_tag(&tag::Block::MINECRAFT_DOES_NOT_BLOCK_HOPPERS)
}

fn can_merge_hopper_stack(destination: &ItemStack, source: &ItemStack) -> bool {
    destination.item_count < destination.get_max_stack_size()
        && destination.are_items_and_components_equal(source)
}

impl BlockEntity for HopperBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put(
            "TransferCooldown",
            NbtTag::Int(self.cooldown_time.load(Ordering::Relaxed)),
        );
        self.write_inventory_nbt(nbt, true);
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut hopper = Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            dirty: AtomicBool::new(false),
            facing: FacingHopper::Down,
            cooldown_time: AtomicI32::from(nbt.get_int("TransferCooldown").unwrap_or(-1)),
            ticked_game_time: AtomicI64::new(0),
        };

        pumpkin_world::inventory::sync_read_items_from_nbt(
            nbt,
            hopper
                .items
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );

        hopper
    }

    fn tick(&self, world: &Arc<World>) {
        self.ticked_game_time
            .store(world.get_world_age(), Ordering::Relaxed);
        // `pushItemsTick` decrements first and then tests `cooldownTime > 0`, so the hopper
        // acts when the value BEFORE the decrement is at most one. Testing the pre-decrement
        // value against zero delayed every transfer by a tick, making hoppers move an item
        // every nine ticks instead of every eight.
        if self.cooldown_time.fetch_sub(1, Ordering::Relaxed) <= 1 {
            self.cooldown_time.store(0, Ordering::Relaxed);
            let state = HopperLikeProperties::from_state_id(
                world.get_block_state(&self.position).id,
                &Block::HOPPER,
            );
            // Only the block entity registered at this position moves items, so a stale copy
            // that is still being ticked cannot duplicate transfers.
            if state.enabled
                && let Some(entity) = world.get_block_entity(&self.position)
                && let Some(hopper) = entity.as_any().downcast_ref::<Self>()
            {
                hopper.try_move_items(&state, world);
            }
        }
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

    fn set_block_state(&mut self, block_state: BlockStateId) {
        self.facing = HopperLikeProperties::from_state_id(block_state, &Block::HOPPER).facing;
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        nbt.put(
            "TransferCooldown",
            NbtTag::Int(self.cooldown_time.load(Ordering::Relaxed)),
        );
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sync_write_items_to_nbt(items.as_slice(), &mut nbt);
        drop(items);
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl HopperBlockEntity {
    pub const INVENTORY_SIZE: usize = 5;
    pub const ID: &'static str = "minecraft:hopper";

    /// `HopperBlockEntity.entityInside` (`HopperBlockEntity.java:446-452`): an item entity
    /// intersecting the hopper's suction box is offered to the hopper immediately, using the
    /// same transfer cooldown path as the regular hopper tick.
    pub fn entity_inside(world: &Arc<World>, position: &BlockPos, entity: &dyn EntityBase) {
        if entity.get_entity().entity_type != &EntityType::ITEM {
            return;
        }

        let item_entity_base = world.get_entity_by_id(entity.get_entity().entity_id);
        let Some(item_entity) = item_entity_base
            .as_deref()
            .and_then(EntityBase::get_item_entity)
        else {
            return;
        };

        let local_offset = BoundingBox::new(
            Vector3::new(
                -f64::from(position.0.x),
                -f64::from(position.0.y),
                -f64::from(position.0.z),
            ),
            Vector3::new(
                -f64::from(position.0.x),
                -f64::from(position.0.y),
                -f64::from(position.0.z),
            ),
        );
        if !item_entity
            .get_entity()
            .bounding_box
            .load()
            .offset(local_offset)
            .intersects(&suck_box(*position))
        {
            return;
        }

        let Some(block_entity) = world.get_block_entity(position) else {
            return;
        };
        let Some(hopper) = block_entity.as_any().downcast_ref::<Self>() else {
            return;
        };
        let state =
            HopperLikeProperties::from_state_id(world.get_block_state(position).id, &Block::HOPPER);
        if !state.enabled || hopper.cooldown_time.load(Ordering::Relaxed) > 0 {
            return;
        }

        let mut item = item_entity
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if item.is_empty() {
            return;
        }
        let one_item = item.split(1);
        let mut inserted = false;
        for slot in 0..Self::INVENTORY_SIZE {
            if !hopper.is_valid_slot_for(slot, &one_item) {
                continue;
            }
            let mut destination = hopper.get_stack(slot);
            if destination.is_empty() {
                hopper.set_stack(slot, one_item.clone());
                inserted = true;
                break;
            }
            if can_merge_hopper_stack(&destination, &one_item) {
                destination.item_count += 1;
                hopper.set_stack(slot, destination);
                inserted = true;
                break;
            }
        }
        if inserted {
            hopper.mark_dirty();
            hopper.cooldown_time.store(8, Ordering::Relaxed);
            let item_empty = item.is_empty();
            drop(item);
            if item_empty {
                item_entity.get_entity().remove();
            } else {
                item_entity.init_data_tracker();
            }
        }
    }

    #[must_use]
    pub fn new(position: BlockPos, facing: FacingHopper) -> Self {
        Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            dirty: AtomicBool::new(false),
            facing,
            cooldown_time: AtomicI32::new(-1),
            ticked_game_time: AtomicI64::new(0),
        }
    }
    fn try_move_items(&self, state: &HopperLikeProperties, world: &Arc<World>) {
        if self.cooldown_time.load(Ordering::Relaxed) <= 0 && state.enabled {
            let mut success = if self.is_empty() {
                false
            } else {
                self.eject_items(state, world)
            };
            if !self.inventory_full() {
                success |= self.suck_in_items(world);
            }
            if success {
                self.cooldown_time.store(8, Ordering::Relaxed);
                self.mark_dirty();
            }
        }
    }

    fn inventory_full(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for item in items.iter() {
            if item.is_empty() || item.item_count != item.get_max_stack_size() {
                return false;
            }
        }
        true
    }

    #[expect(clippy::too_many_lines)]
    fn suck_in_items(&self, world: &Arc<World>) -> bool {
        // TODO getEntityContainer
        let pos_up = &self.position.up();
        let mut search_event = crate::plugin::api::events::inventory::hopper_inventory_search::HopperInventorySearchEvent::new(
            self.position,
            *pos_up,
        );
        if let Some(server) = world.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut search_event);
        }
        if search_event.cancelled {
            return false;
        }

        if let Some(entity) = world.get_block_entity(pos_up)
            && let Some(container) = entity.clone().get_inventory()
        {
            // The hopper sits below the container, i.e. touches its bottom (Down) face.
            let slots = container.slots_for_face(pumpkin_data::BlockDirection::Down);
            for i in slots {
                let mut item = container.get_stack(i);
                if !item.is_empty()
                    && container.can_transfer_to(self, i, &item)
                    // Vanilla `Container.canTakeItem` is a source-to-destination gate
                    // (`JukeboxBlockEntity.java:147-150`).
                    && container.can_take_item(self, i, &item)
                    && container.can_extract_through_face(
                        i,
                        &item,
                        pumpkin_data::BlockDirection::Down,
                    )
                {
                    let one_item = item.split(1);
                    if Self::add_one_item(container.as_ref(), self, &one_item, &[0, 1, 2, 3, 4]) {
                        container.set_stack(i, item);
                        crate::block::blocks::jukebox::JukeboxBlock::refresh_after_inventory_transfer(
                            world, pos_up,
                        );
                        crate::block::blocks::chiseled_bookshelf::ChiseledBookshelfBlock::refresh_after_inventory_transfer(
                            world, pos_up,
                        );
                        // A hopper pulls through the raw container, so it never runs the result
                        // slot's take hook: vanilla banks the furnace's experience until a player
                        // takes the output or breaks the block. Popping orbs at the hopper turned
                        // every auto-smelter into an orb fountain.
                        return true;
                    }
                }
            }
            return false;
        }
        // A composter has no block entity: vanilla reaches it through
        // `WorldlyContainerHolder.getContainer` (`ComposterBlock.java:365-373`) instead, so the
        // block-entity lookup above never finds one. `getSourceContainer` still returns a
        // container for a composter at any level, so a hopper under one never falls through to
        // sucking up dropped items.
        if world.get_block(pos_up) == &Block::COMPOSTER {
            if composter::hopper_output_ready(world, pos_up, BlockDirection::Down) {
                let bone_meal = ItemStack::new(1, &pumpkin_data::item::Item::BONE_MEAL);
                if Self::add_one_item(self, self, &bone_meal, &[0, 1, 2, 3, 4]) {
                    composter::hopper_take_output(world, pos_up);
                    return true;
                }
            }
            return false;
        }

        let (block, state) = world.get_block_and_state(pos_up);
        if !blocks_hopper_suction(block, state) {
            let entities = world.get_entities_at_box(&suck_box(self.position));
            for entity_base in entities {
                // `getItemsAtAndAbove` applies `EntitySelector.ENTITY_STILL_ALIVE` to the
                // suction query (`HopperBlockEntity.java:358-360`).
                if !entity_base.get_entity().is_alive() {
                    continue;
                }
                if let Some(item_entity) = entity_base.get_item_entity() {
                    // The stack lock is released while the plugin event runs, so a handler that
                    // inspects the item entity cannot deadlock against this hopper.
                    let registry_key = {
                        let stack = item_entity
                            .get_item_stack()
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if stack.is_empty() {
                            continue;
                        }
                        stack.item.registry_key.to_string()
                    };
                    let mut pickup_event = crate::plugin::api::events::inventory::inventory_pickup_item::InventoryPickupItemEvent::new(
                        self.position,
                        item_entity.get_entity().entity_id,
                        registry_key,
                    );
                    if let Some(server) = world.server.upgrade() {
                        server
                            .plugin_manager
                            .fire_blocking(&server, &mut pickup_event);
                    }
                    if pickup_event.cancelled {
                        continue;
                    }
                    let mut stack = item_entity
                        .get_item_stack()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    // `HopperBlockEntity.addItem(container, entity)` offers the WHOLE stack and
                    // leaves whatever did not fit on the entity, so a dropped stack of 64 is
                    // swallowed in one tick rather than one item every eight ticks. Only the
                    // container-to-container path moves a single item per cycle.
                    let mut moved = false;
                    while !stack.is_empty() {
                        let one_item = stack.split(1);
                        let count = one_item.item_count;
                        if Self::add_one_item(self, self, &one_item, &[0, 1, 2, 3, 4]) {
                            moved = true;
                        } else {
                            stack.item_count += count;
                            break;
                        }
                    }
                    if moved {
                        let now_empty = stack.is_empty();
                        drop(stack);
                        if now_empty {
                            item_entity.get_entity().remove();
                        }
                        return true;
                    }
                }
            }
        }
        false
    }

    fn eject_items(&self, state: &HopperLikeProperties, world: &Arc<World>) -> bool {
        // TODO getEntityContainer

        let target_face = target_face(state.facing);
        // Same story as the suction path: the composter's `InputContainer`
        // (`ComposterBlock.java:396-437`) is not a block entity.
        if world.get_block(&output_position(self.position, *state)) == &Block::COMPOSTER {
            return self.eject_into_composter(state, world, target_face);
        }

        if let Some(entity) = world.get_block_entity(&output_position(self.position, *state))
            && let Some(container) = entity.get_inventory()
        {
            // The face of the target container the hopper touches is the face pointing
            // back at the hopper, i.e. the opposite of the hopper's own facing.
            let target_slots = container.slots_for_face(target_face);

            let mut is_full = true;
            for &i in &target_slots {
                let item = container.get_stack(i);
                if item.item_count < item.get_max_stack_size() {
                    is_full = false;
                    break;
                }
            }
            if is_full {
                return false;
            }
            let target_pos = output_position(self.position, *state);
            for i in 0..self.size() {
                let item = self.get_stack(i);
                if !item.is_empty() {
                    let mut move_event = crate::plugin::api::events::inventory::inventory_move_item::InventoryMoveItemEvent::new(
                        self.position,
                        target_pos,
                        item.item.registry_key.to_string(),
                        1,
                    );
                    if let Some(server) = world.server.upgrade() {
                        server
                            .plugin_manager
                            .fire_blocking(&server, &mut move_event);
                    }
                    if move_event.cancelled {
                        continue;
                    }
                    let mut insertable_slots = Vec::new();
                    for &slot in &target_slots {
                        if container.can_insert_through_face(slot, &item, target_face) {
                            insertable_slots.push(slot);
                        }
                    }
                    let mut item_clone = item.clone();
                    let one_item = item_clone.split(1);
                    if Self::add_one_item(self, container.as_ref(), &one_item, &insertable_slots) {
                        self.remove_stack_specific(i, 1);
                        crate::block::blocks::jukebox::JukeboxBlock::refresh_after_inventory_transfer(
                            world, &target_pos,
                        );
                        crate::block::blocks::chiseled_bookshelf::ChiseledBookshelfBlock::refresh_after_inventory_transfer(
                            world, &target_pos,
                        );
                        return true;
                    }
                }
            }
        }
        false
    }
    /// `HopperBlockEntity.ejectItems` against the composter's `InputContainer`
    /// (`ComposterBlock.java:396-437`): one item leaves the hopper and is consumed whether or
    /// not the composter level rises.
    fn eject_into_composter(
        &self,
        state: &HopperLikeProperties,
        world: &Arc<World>,
        target_face: BlockDirection,
    ) -> bool {
        let target_pos = output_position(self.position, *state);
        for i in 0..self.size() {
            let item = self.get_stack(i);
            if item.is_empty() {
                continue;
            }
            let mut move_event = crate::plugin::api::events::inventory::inventory_move_item::InventoryMoveItemEvent::new(
                self.position,
                target_pos,
                item.item.registry_key.to_string(),
                1,
            );
            if let Some(server) = world.server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut move_event);
            }
            if move_event.cancelled {
                continue;
            }
            if composter::hopper_insert_item(world, &target_pos, target_face, item.item.id) {
                self.remove_stack_specific(i, 1);
                return true;
            }
        }
        false
    }

    pub fn add_one_item(
        from: &dyn Inventory,
        to: &dyn Inventory,
        item: &ItemStack,
        to_slots: &[usize],
    ) -> bool {
        let mut success = false;
        let to_empty = to.is_empty();
        for &j in to_slots {
            if to.can_place_item(j, item) {
                let mut dst = to.get_stack(j);
                if dst.is_empty() {
                    dst = item.clone();
                    to.set_stack(j, dst);
                    success = true;
                } else if can_merge_hopper_stack(&dst, item) {
                    dst.item_count += 1;
                    to.set_stack(j, dst);
                    success = true;
                }
                if success {
                    if to_empty
                        && let Some(hopper) = to.as_any().downcast_ref::<Self>()
                        && hopper.cooldown_time.load(Ordering::Relaxed) <= 8
                    {
                        if let Some(from_hopper) = from.as_any().downcast_ref::<Self>() {
                            // The destination gets a shorter cooldown when it has
                            // already ticked at least as recently as the source.
                            if hopper.ticked_game_time.load(Ordering::Relaxed)
                                >= from_hopper.ticked_game_time.load(Ordering::Relaxed)
                            {
                                hopper.cooldown_time.store(7, Ordering::Relaxed);
                            } else {
                                hopper.cooldown_time.store(8, Ordering::Relaxed);
                            }
                        } else {
                            hopper.cooldown_time.store(8, Ordering::Relaxed);
                        }
                    }
                    to.mark_dirty();
                    return true;
                }
            }
        }
        false
    }
}

impl Inventory for HopperBlockEntity {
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
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for HopperBlockEntity {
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
    use super::{
        blocks_hopper_suction, can_merge_hopper_stack, output_position, suck_box, target_face,
    };
    use pumpkin_data::block_properties::{BlockProperties, FacingHopper, HopperLikeProperties};
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_data::{Block, BlockDirection};
    use pumpkin_util::math::boundingbox::BoundingBox;
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn hopper_output_uses_current_facing() {
        let position = BlockPos::new(4, 20, -3);
        let mut state = HopperLikeProperties::default(&Block::HOPPER);
        state.facing = FacingHopper::West;

        assert_eq!(output_position(position, state), BlockPos::new(3, 20, -3));
    }

    /// The `Direction` vanilla hands `canPlaceItemThroughFace` is the face of the target the
    /// hopper touches, so only a downward-facing hopper reaches a composter's UP face
    /// (`ComposterBlock.java:420-422`).
    #[test]
    fn hopper_target_face_is_the_opposite_of_its_facing() {
        assert_eq!(target_face(FacingHopper::Down), BlockDirection::Up);
        assert_eq!(target_face(FacingHopper::North), BlockDirection::South);
        assert_eq!(target_face(FacingHopper::South), BlockDirection::North);
        assert_eq!(target_face(FacingHopper::West), BlockDirection::East);
        assert_eq!(target_face(FacingHopper::East), BlockDirection::West);
    }

    #[test]
    fn hopper_does_not_merge_stacks_with_different_components() {
        let plain = ItemStack::new(1, &Item::BOW);
        let mut named = plain.clone();
        named.set_custom_name("named".into());

        assert!(!can_merge_hopper_stack(&plain, &named));
        assert!(!can_merge_hopper_stack(&named, &plain));
    }

    #[test]
    fn full_cubes_block_hopper_suction_except_beehives() {
        for block in [&Block::STONE, &Block::GLASS] {
            assert!(blocks_hopper_suction(block, block.default_state));
        }

        for block in [&Block::BEEHIVE, &Block::BEE_NEST, &Block::OAK_SLAB] {
            assert!(!blocks_hopper_suction(block, block.default_state));
        }
    }

    #[test]
    fn suck_box_covers_the_hopper_funnel_and_the_block_above() {
        let box_ = suck_box(BlockPos::new(4, 20, -3));

        assert_eq!(box_.min, Vector3::new(4.0, 20.6875, -3.0));
        assert_eq!(box_.max, Vector3::new(5.0, 22.0, -2.0));

        // An item resting on the hopper's inner floor.
        assert!(box_.intersects(&BoundingBox::new(
            Vector3::new(4.375, 20.6875, -2.625),
            Vector3::new(4.625, 20.9375, -2.375),
        )));
    }
}

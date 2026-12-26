use std::any::Any;
use std::sync::{
    Arc, Mutex as StdMutex, RwLock,
    atomic::AtomicI32,
    atomic::{AtomicBool, Ordering},
};

use crate::block::entities::PropertyDelegate;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{DataComponentImpl, PotionContentsImpl};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::potion_brewing::{ITEM_RECIPES, POTION_RECIPES};
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_inventory::{Inventory, sync_read_items_from_nbt, sync_write_items_to_nbt};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

pub struct BrewingStandBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    pub brew_time: AtomicI32,
    pub fuel: AtomicI32,
    pub last_potion_count: StdMutex<Option<[bool; 3]>>,
    pub ingredient_item: StdMutex<Option<&'static pumpkin_data::item::Item>>,
}

impl BrewingStandBlockEntity {
    pub const INVENTORY_SIZE: usize = 5; // 3 potion slots + 1 ingredient + 1 fuel
    pub const ID: &'static str = "minecraft:brewing_stand";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        use std::array::from_fn;
        Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            brew_time: AtomicI32::new(0),
            fuel: AtomicI32::new(0),
            last_potion_count: StdMutex::new(None),
            ingredient_item: StdMutex::new(None),
        }
    }

    /// Vanilla `PotionBrewing.isIngredient`: an item usable as the ingredient of any
    /// container mix or potion mix, regardless of what is currently in the bottle slots.
    #[must_use]
    pub fn is_brewing_ingredient(stack: &ItemStack) -> bool {
        let id = stack.get_item().id;
        ITEM_RECIPES
            .iter()
            .any(|recipe| recipe.ingredient().iter().any(|i| i.id == id))
            || POTION_RECIPES
                .iter()
                .any(|recipe| recipe.ingredient().iter().any(|i| i.id == id))
    }

    /// Saves the entity without a comparator update: the output only depends on the slots, not
    /// on the brewing or fuel timers.
    fn mark_timer_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }
    /// Check if the current ingredient matches the stored ingredient
    fn ingredient_matches(&self, ingredient: &ItemStack) -> bool {
        self.ingredient_item
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|stored| !ingredient.is_empty() && ingredient.get_item().id == stored.id)
    }

    /// Check if any potion slot has a valid recipe with the ingredient
    fn is_brewable(&self, ingredient: &ItemStack) -> bool {
        if ingredient.is_empty() {
            return false;
        }

        let ingredient_id = ingredient.get_item().id;

        // Check potion recipes (water bottle -> potions, potion upgrades, etc.)
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot_idx in 0..3usize {
            let slot = &items[slot_idx];
            if slot.is_empty() {
                continue;
            }

            // Check item recipes first (potion -> splash potion, splash -> lingering)
            for recipe in &ITEM_RECIPES {
                if slot.get_item().id == recipe.from().id
                    && recipe.ingredient().iter().any(|i| i.id == ingredient_id)
                {
                    return true;
                }
            }

            // Check potion recipes (modify potion type)
            if let Some(pc) =
                slot.get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
                && let Some(potion_id) = pc.potion_id
            {
                for recipe in &POTION_RECIPES {
                    if recipe.from().id as i32 == potion_id
                        && recipe.ingredient().iter().any(|i| i.id == ingredient_id)
                    {
                        return true;
                    }
                }
            }
        }

        false
    }

    /// `PotionBrewing.mix` (`PotionBrewing.java`): what the bottle `source` becomes, or `None` if
    /// it stays as it is. The result is always one fresh bottle holding nothing but the potion
    /// (`PotionContents.createItemStack`), and a bottle without a potion never changes.
    fn mix(ingredient_id: u16, source: &ItemStack) -> Option<ItemStack> {
        let potion_id = source
            .get_data_component::<PotionContentsImpl>()
            .and_then(|contents| contents.potion_id)?;

        let item_id = source.get_item().id;
        let (item, potion_id) = ITEM_RECIPES
            .iter()
            .find(|recipe| {
                recipe.from().id == item_id
                    && recipe.ingredient().iter().any(|i| i.id == ingredient_id)
            })
            .map(|recipe| (recipe.to(), potion_id))
            .or_else(|| {
                POTION_RECIPES
                    .iter()
                    .find(|recipe| {
                        i32::from(recipe.from().id) == potion_id
                            && recipe.ingredient().iter().any(|i| i.id == ingredient_id)
                    })
                    .map(|recipe| (source.get_item(), i32::from(recipe.to().id)))
            })?;

        let contents = PotionContentsImpl {
            potion_id: Some(potion_id),
            custom_color: None,
            custom_effects: Vec::new(),
            custom_name: None,
        };
        Some(ItemStack::new_with_component(
            1,
            item,
            vec![(DataComponent::PotionContents, Some(contents.to_dyn()))],
        ))
    }

    // Vanilla `BrewingStandBlockEntity.doBrew` (`BrewingStandBlockEntity.java:173-193`)
    // returns an ingredient remainder when the consumed stack is exhausted and drops it when
    // another ingredient item remains.
    fn apply_ingredient_remainder(ingredient: &mut ItemStack) -> Option<ItemStack> {
        let remainder =
            pumpkin_data::recipe_remainder::get_recipe_remainder_id(ingredient.get_item().id)
                .and_then(Item::from_id)
                .map(|item| ItemStack::new(1, item));

        ingredient.decrement(1);

        let remainder = remainder?;

        if ingredient.is_empty() {
            *ingredient = remainder;
            None
        } else {
            Some(remainder)
        }
    }

    // Vanilla `BrewingStandBlockEntity.getPotionBits` (`BrewingStandBlockEntity.java:141-150`)
    // exposes presence, not potion-component validity, for the three bottle properties.
    fn potion_bits(items: &[ItemStack]) -> [bool; 3] {
        std::array::from_fn(|index| !items[index].is_empty())
    }

    /// Starts a brewing cycle, unless a plugin cancels it. Returns whether it started.
    fn start_brewing(&self, world: &Arc<crate::world::World>, ingredient: &ItemStack) -> bool {
        let mut brew_time = 400;
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::block::brewing_start::BrewingStartEvent::new(
                    self.position,
                    world.clone(),
                    brew_time,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
            brew_time = event.brewing_time;
        }

        self.fuel.fetch_sub(1, Ordering::Relaxed);
        self.brew_time.store(brew_time, Ordering::Relaxed);
        *self
            .ingredient_item
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ingredient.get_item());
        true
    }

    /// Perform brewing on all valid potion slots
    fn do_brew(&self, world: &Arc<crate::world::World>, ingredient: &ItemStack) {
        let ingredient_id = ingredient.get_item().id;

        // Fired before anything changes, so a cancelled brew leaves bottles and ingredient alone.
        let mut event = crate::plugin::api::events::inventory::brew::BrewEvent::new(
            self.position,
            self.fuel.load(std::sync::atomic::Ordering::Relaxed) as u8,
        );
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return;
        }

        // Apply recipes to each slot
        for slot_idx in 0..3usize {
            let items = self
                .items
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let slot = &items[slot_idx];
            if slot.is_empty() {
                continue;
            }

            let new_stack_opt = Self::mix(ingredient_id, slot);
            drop(items);

            // Update the slot using set_stack if a recipe was applied
            if let Some(new_stack) = new_stack_opt {
                self.set_stack(slot_idx, new_stack);
            }
        }

        // Consume ingredient and preserve the vanilla crafting remainder behavior.
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remainder = Self::apply_ingredient_remainder(&mut items[3]);
        self.mark_dirty();
        drop(items);

        if let Some(remainder) = remainder {
            world.drop_stack(&self.position, remainder);
        }

        // Play sound at the center of the block
        let pos = Vector3::new(
            self.position.0.x as f64 + 0.5,
            self.position.0.y as f64 + 0.5,
            self.position.0.z as f64 + 0.5,
        );
        world.play_sound(Sound::BlockBrewingStandBrew, SoundCategory::Blocks, &pos);

        // Mark dirty to trigger update
        self.mark_dirty();
    }
}

impl pumpkin_inventory::Inventory for BrewingStandBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in items.iter() {
            if !slot.is_empty() {
                return false;
            }
        }
        true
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
        let taken = if items[slot].item_count <= amount {
            std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone())
        } else {
            let mut taken = items[slot].clone();
            taken.item_count = amount;
            items[slot].item_count -= amount;
            taken
        };
        self.mark_dirty();
        taken
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items[slot] = stack;
        self.mark_dirty();
    }

    fn on_open(&self) {}

    fn on_close(&self) {}

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    /// Port of `BrewingStandBlockEntity.canPlaceItem` (`BrewingStandBlockEntity.java:217-226`).
    fn can_place_item(&self, slot: usize, stack: &ItemStack) -> bool {
        self.is_valid_slot_for(slot, stack)
            && (slot > 2
                || self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)[slot]
                    .is_empty())
    }

    fn slots_for_face(&self, direction: pumpkin_data::BlockDirection) -> Vec<usize> {
        match direction {
            pumpkin_data::BlockDirection::Up => vec![3],
            pumpkin_data::BlockDirection::Down => vec![0, 1, 2, 3],
            _ => vec![0, 1, 2, 4],
        }
    }

    fn can_insert_through_face(
        &self,
        slot: usize,
        stack: &ItemStack,
        _direction: pumpkin_data::BlockDirection,
    ) -> bool {
        // Vanilla's `canPlaceItem` additionally refuses to top up an occupied bottle
        // slot; that part needs to read the slot, so it cannot live in the slot-only
        // `is_valid_slot_for`.
        self.is_valid_slot_for(slot, stack)
            && (slot > 2
                || self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)[slot]
                    .is_empty())
    }

    fn can_extract_through_face(
        &self,
        slot: usize,
        stack: &ItemStack,
        _direction: pumpkin_data::BlockDirection,
    ) -> bool {
        slot != 3 || stack.get_item().id == Item::GLASS_BOTTLE.id
    }

    fn is_valid_slot_for(&self, slot: usize, stack: &ItemStack) -> bool {
        if stack.is_empty() {
            return true;
        }

        match slot {
            // Slots 0-2 - potion bottles (matches vanilla's PotionSlot.mayPlaceItem)
            0..=2 => {
                let id = stack.get_item().id;
                id == Item::POTION.id
                    || id == Item::SPLASH_POTION.id
                    || id == Item::LINGERING_POTION.id
                    || id == Item::GLASS_BOTTLE.id
            }
            // Slot 3 - ingredient
            3 => Self::is_brewing_ingredient(stack),
            // Slot 4 - fuel
            4 => stack.get_item().has_tag(&tag::Item::MINECRAFT_BREWING_FUEL),
            _ => false,
        }
    }
}

impl pumpkin_inventory::Clearable for BrewingStandBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.fill_with(|| ItemStack::EMPTY.clone());
        self.mark_dirty();
    }
}

impl crate::block::entities::BlockEntity for BrewingStandBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut entity = Self::new(position);

        // Load brew time / fuel if present in NBT
        // Vanilla writes these as Short and Byte. Older Pumpkin worlds hold Ints; `get_int`
        // reads every numeric tag.
        if let Some(bt) = nbt.get_int("BrewTime") {
            entity.brew_time.store(bt, Ordering::Relaxed);
        }
        if let Some(f) = nbt.get_int("Fuel") {
            entity.fuel.store(f, Ordering::Relaxed);
        }

        // Load inventory items from NBT
        let items = entity
            .items
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sync_read_items_from_nbt(nbt, items);

        // If there's an ingredient in slot 3, remember its base item for matching
        let ingredient_item = (!items[3].is_empty()).then(|| items[3].get_item());

        // Recompute last_potion_count so visuals are correct after load
        let mut current: [bool; 3] = [false; 3];
        for (i, slot) in items.iter().take(3).enumerate() {
            current[i] = !slot.is_empty()
                && (slot
                    .get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
                    .is_some()
                    || slot.get_item().id == pumpkin_data::item::Item::GLASS_BOTTLE.id);
        }

        if let Some(item) = ingredient_item {
            *entity
                .ingredient_item
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(item);
        }

        *entity
            .last_potion_count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(current);

        entity
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        // Persist brew state
        nbt.put_short("BrewTime", self.brew_time.load(Ordering::Relaxed) as i16);
        nbt.put_byte("Fuel", self.fuel.load(Ordering::Relaxed) as i8);

        // Save inventory contents to NBT
        self.write_inventory_nbt(nbt, true);
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self)
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        nbt.put_short("BrewTime", self.brew_time.load(Ordering::Relaxed) as i16);
        nbt.put_byte("Fuel", self.fuel.load(Ordering::Relaxed) as i8);
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sync_write_items_to_nbt(items.as_slice(), &mut nbt);
        drop(items);
        Some(nbt)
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

    fn as_any(&self) -> &dyn Any {
        self
    }

    #[expect(clippy::too_many_lines)]
    fn tick(&self, world: &Arc<crate::world::World>) {
        // Refill fuel counter from fuel item if needed
        let fuel_refilled = if self.fuel.load(Ordering::Relaxed) <= 0 {
            let has_fuel = {
                let items = self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                !items[4].is_empty()
                    && items[4]
                        .get_item()
                        .has_tag(&tag::Item::MINECRAFT_BREWING_FUEL)
            };
            if has_fuel {
                let mut fuel_event = crate::plugin::api::events::inventory::brewing_stand_fuel::BrewingStandFuelEvent::new(
                    self.position,
                    20,
                );
                // The items guard is not held here: `fire_blocking` runs plugin handlers on
                // this thread, and a handler touching this inventory would re-lock `items`.
                if let Some(server) = world.server.upgrade() {
                    server
                        .plugin_manager
                        .fire_blocking(&server, &mut fuel_event);
                }
                if fuel_event.cancelled {
                    false
                } else {
                    let mut items = self
                        .items
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    // A handler may have emptied the fuel slot; vanilla only consumes fuel that
                    // is still present (`BrewingStandBlockEntity.java:99-101`).
                    if !items[4].is_empty()
                        && items[4]
                            .get_item()
                            .has_tag(&tag::Item::MINECRAFT_BREWING_FUEL)
                    {
                        self.fuel
                            .store(fuel_event.fuel_power as i32, Ordering::Relaxed);
                        items[4].decrement(1);
                        // The fuel slot shrank, which a comparator can read.
                        self.comparator_dirty.store(true, Ordering::Relaxed);
                        true
                    } else {
                        false
                    }
                }
            } else {
                false
            }
        } else {
            false
        };

        // Get current ingredient and check brewing state
        let ingredient = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[3]
            .clone();
        let brewable = self.is_brewable(&ingredient);
        let is_brewing = self.brew_time.load(Ordering::Relaxed) > 0;

        // Handle brewing state machine
        if is_brewing {
            // Decrement brew time
            let new_brew_time = self.brew_time.fetch_sub(1, Ordering::Relaxed) - 1;
            let is_done_brewing = new_brew_time == 0;

            if is_done_brewing && brewable {
                // Brewing complete
                self.do_brew(world, &ingredient);
            } else if !brewable || !self.ingredient_matches(&ingredient) {
                // Cancel brewing
                self.brew_time.store(0, Ordering::Relaxed);
                self.mark_timer_dirty();
            } else {
                // Continue brewing
                self.mark_timer_dirty();
            }
        } else {
            let started = brewable
                && self.fuel.load(Ordering::Relaxed) > 0
                && self.start_brewing(world, &ingredient);
            // A refill alone still has to update the fuel indicator.
            if started || fuel_refilled {
                self.mark_timer_dirty();
            }
        }

        // Ensure clients are notified when potion slot contents (and their data) change.
        // Compute current presence bits for the three bottle slots
        let items_guard = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = Self::potion_bits(items_guard.as_slice());
        drop(items_guard);

        // If potion presence changed, update last_potion_count and update block state so clients
        let mut needs_update = false;
        {
            let mut last_guard = self
                .last_potion_count
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last_guard.as_ref() != Some(&current) {
                *last_guard = Some(current);
                needs_update = true;
            }
        }

        if needs_update {
            // Update the block state properties for the brewing stand to reflect bottle presence
            let world = world.clone();
            let (block, state) = world.get_block_and_state(&self.position);
            // Use generated block properties helper to produce a new state id with the bits set
            let mut props =
                pumpkin_data::block_properties::BrewingStandLikeProperties::from_state_id(state.id);
            // Generated field names use raw identifiers for clarity
            props.r#has_bottle_0 = current[0];
            props.r#has_bottle_1 = current[1];
            props.r#has_bottle_2 = current[2];

            world.set_block_state(
                &self.position,
                props.to_state_id(block),
                crate::world::BlockFlags::NOTIFY_ALL,
            );

            // Also mark dirty so inventory/container updates are sent to open screens.
            // The slot change that flipped these bits already flagged the comparator.
            self.mark_timer_dirty();
        }
    }

    fn to_property_delegate(self: Arc<Self>) -> Option<Arc<dyn PropertyDelegate>> {
        Some(self as Arc<dyn PropertyDelegate>)
    }
}

impl PropertyDelegate for BrewingStandBlockEntity {
    fn get_property(&self, index: i32) -> i32 {
        match index {
            0 => self.brew_time.load(Ordering::Relaxed),
            1 => self.fuel.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    fn set_property(&self, _index: i32, _value: i32) {}

    fn get_properties_size(&self) -> i32 {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::BrewingStandBlockEntity;
    use pumpkin_data::data_component::DataComponent;
    use pumpkin_data::data_component_impl::{DataComponentImpl, PotionContentsImpl};
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_data::potion::Potion;

    #[test]
    fn only_brewing_mix_ingredients_are_accepted() {
        for item in [
            &Item::NETHER_WART,
            &Item::GLOWSTONE_DUST,
            &Item::REDSTONE,
            &Item::FERMENTED_SPIDER_EYE,
            &Item::GUNPOWDER,
            &Item::DRAGON_BREATH,
        ] {
            assert!(BrewingStandBlockEntity::is_brewing_ingredient(
                &ItemStack::new(1, item)
            ));
        }

        // Blaze powder is deliberately absent: it is both the fuel and the strength
        // ingredient, so vanilla accepts it in slot 3 as well.
        for item in [&Item::COBBLESTONE, &Item::POTION, &Item::GLASS_BOTTLE] {
            assert!(!BrewingStandBlockEntity::is_brewing_ingredient(
                &ItemStack::new(1, item)
            ));
        }
    }

    fn bottle(item: &'static Item, contents: PotionContentsImpl) -> ItemStack {
        ItemStack::new_with_component(
            1,
            item,
            vec![(DataComponent::PotionContents, Some(contents.to_dyn()))],
        )
    }

    fn contents(potion: Option<&Potion>, custom_color: Option<i32>) -> PotionContentsImpl {
        PotionContentsImpl {
            potion_id: potion.map(|potion| i32::from(potion.id)),
            custom_color,
            custom_effects: Vec::new(),
            custom_name: None,
        }
    }

    fn mixed(ingredient: &Item, source: &ItemStack) -> Option<(u16, Option<i32>, Option<i32>)> {
        BrewingStandBlockEntity::mix(ingredient.id, source).map(|stack| {
            let contents = stack
                .get_data_component::<PotionContentsImpl>()
                .expect("a brewed bottle holds a potion");
            (
                stack.get_item().id,
                contents.potion_id,
                contents.custom_color,
            )
        })
    }

    /// `addVanillaMixes` turns every potion into a splash one, including luck, which the data
    /// driven recipes of later versions leave out.
    #[test]
    fn container_mix_keeps_the_potion() {
        for potion in [&Potion::WATER, &Potion::LUCK] {
            let source = bottle(&Item::POTION, contents(Some(potion), None));
            assert_eq!(
                mixed(&Item::GUNPOWDER, &source),
                Some((Item::SPLASH_POTION.id, Some(i32::from(potion.id)), None))
            );
        }
    }

    #[test]
    fn potion_mix_keeps_the_bottle_and_drops_custom_contents() {
        let source = bottle(
            &Item::SPLASH_POTION,
            contents(Some(&Potion::AWKWARD), Some(0x00FF_0000)),
        );
        assert_eq!(
            mixed(&Item::SUGAR, &source),
            Some((
                Item::SPLASH_POTION.id,
                Some(i32::from(Potion::SWIFTNESS.id)),
                None
            ))
        );
        assert_eq!(mixed(&Item::NETHER_WART, &source), None);
    }

    #[test]
    fn bottle_without_a_potion_does_not_change() {
        let source = bottle(&Item::POTION, contents(None, Some(0x00FF_0000)));
        assert_eq!(mixed(&Item::GUNPOWDER, &source), None);
    }

    #[test]
    fn ingredient_remainder_replaces_exhausted_stack() {
        let mut ingredient = ItemStack::new(1, &Item::MUSHROOM_STEW);

        assert!(BrewingStandBlockEntity::apply_ingredient_remainder(&mut ingredient).is_none());
        assert_eq!(ingredient.get_item().id, Item::BOWL.id);
        assert_eq!(ingredient.item_count, 1);
    }

    #[test]
    fn ingredient_remainder_is_dropped_when_stack_survives() {
        let mut ingredient = ItemStack::new(2, &Item::MUSHROOM_STEW);

        let remainder = BrewingStandBlockEntity::apply_ingredient_remainder(&mut ingredient)
            .expect("a surviving ingredient stack drops its remainder");
        assert_eq!(remainder.get_item().id, Item::BOWL.id);
        assert_eq!(ingredient.get_item().id, Item::MUSHROOM_STEW.id);
        assert_eq!(ingredient.item_count, 1);
    }

    #[test]
    fn potion_bits_track_any_non_empty_slot() {
        let items = [
            ItemStack::new(1, &Item::POTION),
            ItemStack::new(1, &Item::GLASS_BOTTLE),
            ItemStack::EMPTY.clone(),
        ];

        assert_eq!(
            BrewingStandBlockEntity::potion_bits(&items),
            [true, true, false]
        );
    }
}

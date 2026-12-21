//! Loom menu: banner/dye/pattern slots, pattern selection and result computation.
//!
//! Mirrors `net/minecraft/world/inventory/LoomMenu.java` (26.2 decompile) for slot layout
//! (`INV_SLOT_START`/`END` = 4/31, `USE_ROW_SLOT_START`/`END` = 31/40, banner/dye/pattern/result
//! at 0/1/2/3), `slotsChanged` (LoomMenu.java:155-203), `clickMenuButton`
//! (LoomMenu.java:126-134), `setupResultSlot` (LoomMenu.java:269-288) and `quickMoveStack`
//! (LoomMenu.java:211-261).

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};

use pumpkin_data::data_component_impl::{
    BannerPatternLayer, BannerPatternsImpl, DyeImpl, ProvidesBannerPatternsImpl,
};
use pumpkin_data::dye_color::DyeColor;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::screen::WindowType;
use pumpkin_data::sound::Sound;
use pumpkin_data::tag::{BannerPattern, Item as ItemTag, RegistryKey, Taggable, get_tag_values};
use pumpkin_protocol::java::server::play::SlotActionType;
use pumpkin_world::block::entities::PropertyDelegate;
use pumpkin_world::inventory::Inventory;
use pumpkin_world::inventory::SimpleInventory;

use crate::player::player_inventory::PlayerInventory;
use crate::screen_handler::{
    InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, ScreenProperty,
};
use crate::slot::Slot;

// `LoomMenu.java:27-30,64-88,211-245` fixes the four input/result slots and the two
// player-inventory ranges used by quick-move routing.
const BANNER_SLOT: i32 = 0;
const DYE_SLOT: i32 = 1;
const PATTERN_SLOT: i32 = 2;
const RESULT_SLOT: i32 = 3;
const INV_SLOT_START: i32 = 4;
const INV_SLOT_END: i32 = 31;
const USE_ROW_SLOT_START: i32 = 31;
const USE_ROW_SLOT_END: i32 = 40;

/// `BannerPatternLayers` holds at most six layers before the loom refuses a new one
/// (`LoomMenu.java:190-192`).
const MAX_PATTERN_LAYERS: usize = 6;

pub const NO_ITEM_REQUIRED_PATTERNS: &[&str] = BannerPattern::MINECRAFT_NO_ITEM_REQUIRED.0;

/// `LoomMenu.java:64-68`: the banner slot accepts any `BannerItem`.
fn is_banner(stack: &ItemStack) -> bool {
    stack.item.has_tag(&ItemTag::MINECRAFT_BANNERS)
}

/// `LoomMenu.isDyeItem` (LoomMenu.java:118-120).
fn is_dye_item(stack: &ItemStack) -> bool {
    stack.item.has_tag(&ItemTag::MINECRAFT_LOOM_DYES)
        && stack.get_data_component::<DyeImpl>().is_some()
}

/// `LoomMenu.isPatternItem` (LoomMenu.java:114-116).
fn is_pattern_item(stack: &ItemStack) -> bool {
    stack.item.has_tag(&ItemTag::MINECRAFT_LOOM_PATTERNS)
        && stack
            .get_data_component::<ProvidesBannerPatternsImpl>()
            .is_some()
}

/// The `DataComponents.DYE` value of a dye stack (`LoomMenu.java:275`).
///
/// Pumpkin's `DyeImpl` carries no color, so the color is recovered from the `<color>_dye` registry key, which is the
/// component value of every vanilla `loom_dyes` item.
#[must_use]
pub fn get_dye_color(stack: &ItemStack) -> Option<DyeColor> {
    stack.get_data_component::<DyeImpl>()?;
    stack
        .item
        .registry_key
        .strip_suffix("_dye")
        .and_then(DyeColor::by_name)
}

fn namespaced(pattern: &str) -> String {
    if pattern.contains(':') {
        pattern.to_string()
    } else {
        format!("minecraft:{pattern}")
    }
}

/// `LoomMenu.getSelectablePatterns` (LoomMenu.java:136-143).
///
/// An empty pattern slot offers the
/// `#minecraft:no_item_required` patterns, otherwise the pattern item's
/// `DataComponents.PROVIDES_BANNER_PATTERNS` holder set. Every vanilla pattern item provides
/// `#minecraft:pattern_item/<name>` for `<name>_banner_pattern`.
#[must_use]
pub fn get_selectable_patterns(pattern_stack: &ItemStack) -> Vec<String> {
    if pattern_stack.is_empty() {
        return NO_ITEM_REQUIRED_PATTERNS
            .iter()
            .map(|s| namespaced(s))
            .collect();
    }
    if pattern_stack
        .get_data_component::<ProvidesBannerPatternsImpl>()
        .is_none()
    {
        return Vec::new();
    }

    let item_key = pattern_stack
        .item
        .registry_key
        .strip_suffix("_banner_pattern")
        .unwrap_or(pattern_stack.item.registry_key);
    let tag_name = format!("minecraft:pattern_item/{item_key}");
    get_tag_values(RegistryKey::BannerPattern, &tag_name).map_or_else(Vec::new, |values| {
        values.iter().map(|s| namespaced(s)).collect()
    })
}

/// The `selectedBannerPatternIndex` data slot (`LoomMenu.java:33,109`).
pub struct LoomPropertyDelegate(Arc<AtomicI32>);

impl PropertyDelegate for LoomPropertyDelegate {
    fn get_property(&self, index: i32) -> i32 {
        if index == 0 {
            self.0.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    fn set_property(&self, index: i32, value: i32) {
        if index == 0 {
            self.0.store(value, Ordering::Relaxed);
        }
    }

    fn get_properties_size(&self) -> i32 {
        1
    }
}

pub struct LoomScreenHandler {
    behaviour: ScreenHandlerBehaviour,
    pub input_inventory: Arc<SimpleInventory>,
    pub output_inventory: Arc<SimpleInventory>,
    pub selected_banner_pattern_index: Arc<AtomicI32>,
    pub selectable_patterns: Vec<String>,
}

impl LoomScreenHandler {
    /// `LoomMenu.PATTERN_NOT_SET` (LoomMenu.java:26).
    pub const PATTERN_NOT_SET: i32 = -1;

    pub fn new(sync_id: u8, player_inventory: &Arc<PlayerInventory>) -> Self {
        let behaviour = ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Loom));
        let input_inventory = Arc::new(SimpleInventory::new(3));
        let output_inventory = Arc::new(SimpleInventory::new(1));
        let selected_banner_pattern_index = Arc::new(AtomicI32::new(Self::PATTERN_NOT_SET));

        let property_delegate =
            Arc::new(LoomPropertyDelegate(selected_banner_pattern_index.clone()));

        let mut handler = Self {
            behaviour,
            input_inventory: input_inventory.clone(),
            output_inventory: output_inventory.clone(),
            selected_banner_pattern_index: selected_banner_pattern_index.clone(),
            selectable_patterns: Vec::new(),
        };

        handler.add_slot(Arc::new(LoomInputSlot::new(
            input_inventory.clone() as Arc<dyn Inventory>,
            0,
            is_banner,
        )));
        handler.add_slot(Arc::new(LoomInputSlot::new(
            input_inventory.clone() as Arc<dyn Inventory>,
            1,
            is_dye_item,
        )));
        handler.add_slot(Arc::new(LoomInputSlot::new(
            input_inventory.clone() as Arc<dyn Inventory>,
            2,
            is_pattern_item,
        )));
        handler.add_slot(Arc::new(LoomResultSlot::new(
            output_inventory as Arc<dyn Inventory>,
            input_inventory as Arc<dyn Inventory>,
            selected_banner_pattern_index,
            0,
        )));

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        handler.add_player_slots(&player_inventory);

        // `LoomMenu.java:108-109`: the data slot is added after the player inventory slots.
        handler.add_property(ScreenProperty::new(property_delegate, 0));

        handler
    }

    /// `LoomMenu.slotsChanged` (LoomMenu.java:155-203).
    pub fn slots_changed(&mut self) {
        let banner_stack = self.input_inventory.get_stack(0);
        let dye_stack = self.input_inventory.get_stack(1);
        let pattern_stack = self.input_inventory.get_stack(2);

        if !banner_stack.is_empty() && !dye_stack.is_empty() {
            let selected_pattern = self.selected_banner_pattern_index.load(Ordering::Relaxed);
            let valid_pattern_index = selected_pattern >= 0
                && (selected_pattern as usize) < self.selectable_patterns.len();
            let previous_selectable_patterns = std::mem::take(&mut self.selectable_patterns);
            self.selectable_patterns = get_selectable_patterns(&pattern_stack);

            let pattern_to_display = if self.selectable_patterns.len() == 1 {
                self.selected_banner_pattern_index
                    .store(0, Ordering::Relaxed);
                self.selectable_patterns.first().cloned()
            } else if !valid_pattern_index {
                self.selected_banner_pattern_index
                    .store(Self::PATTERN_NOT_SET, Ordering::Relaxed);
                None
            } else {
                let selected_value = &previous_selectable_patterns[selected_pattern as usize];
                if let Some(new_selected_index) = self
                    .selectable_patterns
                    .iter()
                    .position(|p| p == selected_value)
                {
                    self.selected_banner_pattern_index
                        .store(new_selected_index as i32, Ordering::Relaxed);
                    Some(selected_value.clone())
                } else {
                    self.selected_banner_pattern_index
                        .store(Self::PATTERN_NOT_SET, Ordering::Relaxed);
                    None
                }
            };

            if let Some(pattern) = pattern_to_display {
                let layers_count = banner_stack
                    .get_data_component::<BannerPatternsImpl>()
                    .map_or(0, |bp| bp.layers.len());
                if layers_count >= MAX_PATTERN_LAYERS {
                    self.selected_banner_pattern_index
                        .store(Self::PATTERN_NOT_SET, Ordering::Relaxed);
                    self.output_inventory.set_stack(0, ItemStack::EMPTY.clone());
                } else {
                    self.setup_result_slot(&pattern);
                }
            } else {
                self.output_inventory.set_stack(0, ItemStack::EMPTY.clone());
            }
        } else {
            self.output_inventory.set_stack(0, ItemStack::EMPTY.clone());
            self.selectable_patterns = Vec::new();
            self.selected_banner_pattern_index
                .store(Self::PATTERN_NOT_SET, Ordering::Relaxed);
        }
    }

    /// `LoomMenu.setupResultSlot` (LoomMenu.java:269-288).
    fn setup_result_slot(&self, pattern: &str) {
        let banner_stack = self.input_inventory.get_stack(0);
        let dye_stack = self.input_inventory.get_stack(1);
        let result = banner_result(&banner_stack, &dye_stack, pattern);

        let current_result = self.output_inventory.get_stack(0);
        if !(current_result.item_count == result.item_count
            && current_result.are_items_and_components_equal(&result))
        {
            self.output_inventory.set_stack(0, result);
        }
    }
}

/// The result computed by `LoomMenu.setupResultSlot` (LoomMenu.java:272-281): one banner with
/// `pattern` in `dye`'s color appended to its existing `BANNER_PATTERNS` layers.
fn banner_result(banner_stack: &ItemStack, dye_stack: &ItemStack, pattern: &str) -> ItemStack {
    if banner_stack.is_empty() || dye_stack.is_empty() {
        return ItemStack::EMPTY.clone();
    }
    let Some(pattern_color) = get_dye_color(dye_stack) else {
        return ItemStack::EMPTY.clone();
    };
    let mut result = banner_stack.copy_with_count(1);
    let mut layers = result
        .get_data_component::<BannerPatternsImpl>()
        .cloned()
        .unwrap_or_default();
    layers.layers.push(BannerPatternLayer {
        pattern: pattern.to_string(),
        color: pattern_color,
    });
    result.set_data_component(layers);
    result
}

impl ScreenHandler for LoomScreenHandler {
    /// Port of `LoomMenu.java:120-122`: the block at the opening position must still be
    /// `Blocks.LOOM` and the player must still be within
    /// `blockInteractionRange() + 4.0` (`AbstractContainerMenu.java:93-95`).
    fn container_access(&self) -> crate::screen_handler::ContainerAccess {
        crate::screen_handler::ContainerAccess::Block(|block| {
            block.id == pumpkin_data::Block::LOOM.id
        })
    }

    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        self.internal_on_slot_click(slot_index, button, action_type, player);
        // Vanilla runs `slotsChanged` from the input container's `setChanged`
        // (`LoomMenu.java:41-47`). The screen handler has no inventory listener, and drags,
        // pickup-all and swaps can touch the inputs from any clicked slot, so refresh after
        // every click; `slots_changed` is idempotent when nothing moved.
        self.slots_changed();
    }

    /// `LoomMenu.clickMenuButton` (LoomMenu.java:126-134).
    fn on_button_click(&mut self, _player: &dyn InventoryPlayer, button_id: i32) -> bool {
        if button_id >= 0 && (button_id as usize) < self.selectable_patterns.len() {
            self.selected_banner_pattern_index
                .store(button_id, Ordering::Relaxed);
            let pattern = self.selectable_patterns[button_id as usize].clone();
            self.setup_result_slot(&pattern);
            // `ServerGamePacketListenerImpl.handleContainerButtonClick` broadcasts the menu
            // after a successful button click.
            self.send_content_updates();
            true
        } else {
            false
        }
    }

    /// `LoomMenu.removed` (LoomMenu.java:263-267): the inputs go back to the player.
    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        self.drop_inventory(player, self.input_inventory.clone());
    }

    /// `LoomMenu.quickMoveStack` (LoomMenu.java:211-261).
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let mut stack_left = ItemStack::EMPTY.clone();
        let slot = self.get_behaviour().slots.get(slot_index as usize).cloned();

        let Some(slot) = slot else {
            return stack_left;
        };
        if !slot.has_stack() {
            return stack_left;
        }

        let mut item = slot.get_cloned_stack();
        stack_left = item.clone();

        if slot_index == RESULT_SLOT {
            if !self.insert_item(&mut item, INV_SLOT_START, USE_ROW_SLOT_END, true) {
                return ItemStack::EMPTY.clone();
            }
            slot.on_quick_move_crafted(item.clone(), stack_left.clone());
        } else if slot_index != BANNER_SLOT && slot_index != DYE_SLOT && slot_index != PATTERN_SLOT
        {
            if is_banner(&item) {
                if !self.insert_item(&mut item, BANNER_SLOT, BANNER_SLOT + 1, false) {
                    return ItemStack::EMPTY.clone();
                }
            } else if is_dye_item(&item) {
                if !self.insert_item(&mut item, DYE_SLOT, DYE_SLOT + 1, false) {
                    return ItemStack::EMPTY.clone();
                }
            } else if is_pattern_item(&item) {
                if !self.insert_item(&mut item, PATTERN_SLOT, PATTERN_SLOT + 1, false) {
                    return ItemStack::EMPTY.clone();
                }
            } else if (INV_SLOT_START..INV_SLOT_END).contains(&slot_index) {
                if !self.insert_item(&mut item, USE_ROW_SLOT_START, USE_ROW_SLOT_END, false) {
                    return ItemStack::EMPTY.clone();
                }
            } else if (USE_ROW_SLOT_START..USE_ROW_SLOT_END).contains(&slot_index)
                && !self.insert_item(&mut item, INV_SLOT_START, INV_SLOT_END, false)
            {
                return ItemStack::EMPTY.clone();
            }
        } else if !self.insert_item(&mut item, INV_SLOT_START, USE_ROW_SLOT_END, false) {
            return ItemStack::EMPTY.clone();
        }

        if item.is_empty() {
            slot.set_stack(ItemStack::EMPTY.clone());
        } else {
            slot.set_stack(item.clone());
        }

        if item.item_count == stack_left.item_count {
            self.slots_changed();
            return ItemStack::EMPTY.clone();
        }

        slot.on_take_item(player, &item);
        self.slots_changed();
        stack_left
    }
}

/// `mayPlace` for the banner/dye/pattern input slots (LoomMenu.java:64-81).
struct LoomInputSlot {
    inventory: Arc<dyn Inventory>,
    index: usize,
    id: AtomicU8,
    predicate: fn(&ItemStack) -> bool,
}

impl LoomInputSlot {
    fn new(inventory: Arc<dyn Inventory>, index: usize, predicate: fn(&ItemStack) -> bool) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
            predicate,
        }
    }
}

impl Slot for LoomInputSlot {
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
        (self.predicate)(stack)
    }

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

/// Result slot (LoomMenu.java:82-105). Never accepts items; taking the result consumes one
/// banner and one dye.
pub struct LoomResultSlot {
    inventory: Arc<dyn Inventory>,
    input_inventory: Arc<dyn Inventory>,
    selected_pattern_index: Arc<AtomicI32>,
    index: usize,
    id: AtomicU8,
}

impl LoomResultSlot {
    pub fn new(
        inventory: Arc<dyn Inventory>,
        input_inventory: Arc<dyn Inventory>,
        selected_pattern_index: Arc<AtomicI32>,
        index: usize,
    ) -> Self {
        Self {
            inventory,
            input_inventory,
            selected_pattern_index,
            index,
            id: AtomicU8::new(0),
        }
    }
}

impl Slot for LoomResultSlot {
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

    /// `LoomMenu.java:88-104`: remove one banner and one dye, reset the selected pattern once
    /// either input runs out, then play `UI_LOOM_TAKE_RESULT`. The plain `Slot.onTake` super call
    /// only marks the slot changed (no crafting statistic, unlike `ResultSlot`).
    fn on_take_item(&self, player: &dyn InventoryPlayer, _stack: &ItemStack) {
        self.input_inventory.remove_stack_specific(0, 1);
        self.input_inventory.remove_stack_specific(1, 1);
        if self.input_inventory.get_stack(0).is_empty()
            || self.input_inventory.get_stack(1).is_empty()
        {
            self.selected_pattern_index
                .store(LoomScreenHandler::PATTERN_NOT_SET, Ordering::Relaxed);
        }
        player.play_sound(Sound::UiLoomTakeResult);
        self.mark_dirty();
    }

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_equipment_slots, entity_equipment::EntityEquipment};
    use pumpkin_data::item::Item;
    use std::sync::Mutex;

    fn handler() -> LoomScreenHandler {
        let player_inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        LoomScreenHandler::new(0, &player_inventory)
    }

    #[test]
    fn banner_predicate_matches_only_banners() {
        assert!(is_banner(&ItemStack::new(1, &Item::WHITE_BANNER)));
        assert!(!is_banner(&ItemStack::new(1, &Item::WHITE_DYE)));
    }

    #[test]
    fn dye_predicate_matches_only_dyes() {
        assert!(is_dye_item(&ItemStack::new(1, &Item::WHITE_DYE)));
        assert!(!is_dye_item(&ItemStack::new(1, &Item::WHITE_BANNER)));
    }

    #[test]
    fn pattern_predicate_matches_only_loom_pattern_items() {
        assert!(is_pattern_item(&ItemStack::new(
            1,
            &Item::FLOWER_BANNER_PATTERN
        )));
        assert!(!is_pattern_item(&ItemStack::new(1, &Item::WHITE_DYE)));
    }

    #[test]
    fn banner_slot_rejects_non_banner_items() {
        let handler = handler();
        let slot = handler.get_behaviour().slots[0].clone();
        assert!(!slot.can_insert(&ItemStack::new(1, &Item::WHITE_DYE)));
        assert!(slot.can_insert(&ItemStack::new(1, &Item::WHITE_BANNER)));
    }

    #[test]
    fn result_slot_never_accepts_items() {
        let handler = handler();
        let result_slot = handler.get_behaviour().slots[3].clone();
        assert!(!result_slot.can_insert(&ItemStack::new(1, &Item::WHITE_BANNER)));
    }

    #[test]
    fn slot_layout_matches_vanilla_ranges() {
        // `LoomMenu.java:27-30,64-88,106` defines slots 0-3 followed by 36 player slots.
        let handler = handler();
        assert_eq!(
            handler.get_behaviour().slots.len(),
            USE_ROW_SLOT_END as usize
        );
        assert_eq!(handler.get_behaviour().slots[0].get_index(), 0);
        assert_eq!(handler.get_behaviour().slots[1].get_index(), 1);
        assert_eq!(handler.get_behaviour().slots[2].get_index(), 2);
        assert_eq!(handler.get_behaviour().slots[3].get_index(), 0);
    }

    /// `LoomMenu.getSelectablePatterns` (LoomMenu.java:136-143): the flower pattern item
    /// provides exactly `#minecraft:pattern_item/flower`.
    #[test]
    fn pattern_item_provides_its_tagged_patterns() {
        let patterns = get_selectable_patterns(&ItemStack::new(1, &Item::FLOWER_BANNER_PATTERN));
        assert_eq!(patterns, vec!["minecraft:flower".to_string()]);
        assert_ne!(
            get_selectable_patterns(&ItemStack::EMPTY.clone()),
            [] as [std::string::String; 0]
        );
    }

    /// `LoomMenu.setupResultSlot` (LoomMenu.java:272-281) appends one layer in the dye's color
    /// to a single banner.
    #[test]
    fn result_appends_dyed_layer_to_single_banner() {
        let result = banner_result(
            &ItemStack::new(3, &Item::WHITE_BANNER),
            &ItemStack::new(1, &Item::RED_DYE),
            "minecraft:flower",
        );
        assert_eq!(result.item.id, Item::WHITE_BANNER.id);
        assert_eq!(result.item_count, 1);
        let layers = result
            .get_data_component::<BannerPatternsImpl>()
            .expect("banner patterns")
            .layers
            .clone();
        assert_eq!(
            layers,
            vec![BannerPatternLayer {
                pattern: "minecraft:flower".to_string(),
                color: DyeColor::Red,
            }]
        );
    }

    /// With a single selectable pattern, `slotsChanged` auto-selects it (LoomMenu.java:166-168);
    /// a banner already carrying six layers clears the result (LoomMenu.java:189-194).
    #[test]
    fn slots_changed_auto_selects_single_pattern_and_caps_layers() {
        let mut handler = handler();
        handler
            .input_inventory
            .set_stack(0, ItemStack::new(1, &Item::WHITE_BANNER));
        handler
            .input_inventory
            .set_stack(1, ItemStack::new(1, &Item::RED_DYE));
        handler
            .input_inventory
            .set_stack(2, ItemStack::new(1, &Item::FLOWER_BANNER_PATTERN));
        handler.slots_changed();
        assert_eq!(
            handler
                .selected_banner_pattern_index
                .load(Ordering::Relaxed),
            0
        );
        assert!(!handler.output_inventory.get_stack(0).is_empty());

        let mut full = ItemStack::new(1, &Item::WHITE_BANNER);
        full.set_data_component(BannerPatternsImpl {
            layers: vec![
                BannerPatternLayer {
                    pattern: "minecraft:flower".to_string(),
                    color: DyeColor::Red,
                };
                MAX_PATTERN_LAYERS
            ],
        });
        handler.input_inventory.set_stack(0, full);
        handler.slots_changed();
        assert_eq!(
            handler
                .selected_banner_pattern_index
                .load(Ordering::Relaxed),
            LoomScreenHandler::PATTERN_NOT_SET
        );
        assert!(handler.output_inventory.get_stack(0).is_empty());
    }
}

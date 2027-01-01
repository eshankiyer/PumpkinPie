//! Crafting screen handler implementation.
//!
//! This module provides screen handlers for crafting mechanics:
//! - [`CraftingScreenHandler`] - Trait for crafting screen handlers
//! - [`CraftingTableScreenHandler`] - The 3x3 crafting table UI
//! - [`ResultSlot`] - The special result slot that shows crafted items
//!
//! # Recipe Matching
//!
//! Crafting recipes are matched against the items in the crafting grid.
//! The system supports:
//! - Shaped recipes (specific patterns)
//! - Shapeless recipes (any arrangement)
//! - Transmute recipes (upgrading items)
//! - Special recipes (like decorated pots)

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use super::recipe_provider::{GenericRecipe, RecipeProvider};
use super::recipes::{RecipeFinderScreenHandler, RecipeInputInventory};
use crate::crafting::crafting_inventory::CraftingInventory;
use crate::player::player_inventory::PlayerInventory;
use crate::screen_handler::{
    InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, ScreenHandlerListener,
};
use crate::slot::{NormalSlot, Slot};

use crate::inventory::Inventory;
use pumpkin_data::Enchantment;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    DamageImpl, DataComponentImpl, DyeImpl, DyedColorImpl, EnchantmentsImpl, FireworkExplosionImpl,
    FireworkExplosionShape, FireworksImpl, MaxDamageImpl, PotDecorationsImpl, PotionContentsImpl,
    WrittenBookContentImpl,
};
use pumpkin_data::dye_color::DyeColor;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::recipe_remainder::get_recipe_remainder_id;
use pumpkin_data::recipes::{CraftingRecipeTypes, RECIPES_CRAFTING};
use pumpkin_data::screen::WindowType;
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_data::tag;
use pumpkin_data::tag::Taggable;
use pumpkin_protocol::codec::recipe::{DynamicRecipe, OwnedCraftingRecipe};
use std::sync::Mutex;

/// The result slot in a crafting screen.
pub struct ResultSlot {
    /// The crafting inventory (grid) that provides recipe input.
    pub inventory: Arc<dyn RecipeInputInventory>,
    /// Protocol ID for this slot (assigned by screen handler).
    pub id: AtomicU8,
    /// The cached result item stack.
    pub result: Arc<Mutex<ItemStack>>,
    /// Provider for dynamic recipes.
    pub recipe_provider: Option<Arc<dyn RecipeProvider>>,
    /// Cached `RecipeResult::remaining_items` from the last match, consulted by
    /// `on_take_item` in place of the static per-item remainder table.
    pub remaining_items: Arc<Mutex<Vec<(usize, ItemStack)>>>,
}

pub struct RecipeResult {
    pub item_id: String,
    pub count: u8,
    /// Components copied from a transmuted input, matching vanilla's
    /// `TransmuteRecipe::createWithOriginalComponents`.
    pub component_patch: Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>,
    /// Per-recipe `Recipe::getRemainingItems` override (26.2 decompile
    /// `Recipe.java`'s default, overridden by e.g. `BookCloningRecipe.java:127-143`):
    /// absolute inventory-slot index paired with the exact stack that survives the
    /// craft in that slot. Empty means "use the static per-item crafting-remainder
    /// table for every consumed slot", the prior/default behavior.
    pub remaining_items: Vec<(usize, ItemStack)>,
}

impl RecipeResult {
    /// Builds the crafted stack, matching vanilla `CraftingRecipe::assemble`.
    #[must_use]
    pub fn to_item_stack(&self) -> ItemStack {
        let key = self
            .item_id
            .strip_prefix("minecraft:")
            .unwrap_or(&self.item_id);
        let item = Item::from_registry_key(key).unwrap_or(&Item::AIR);
        ItemStack::new_with_component(self.count, item, self.component_patch.clone())
    }

    fn with_component_patch(
        mut self,
        patch: Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>,
    ) -> Self {
        self.component_patch = patch;
        self
    }

    fn new(item_id: String, count: u8) -> Self {
        Self {
            item_id,
            count,
            component_patch: Vec::new(),
            remaining_items: Vec::new(),
        }
    }

    fn transmuted(item_id: String, count: u8, input: &ItemStack) -> Self {
        Self {
            item_id,
            count,
            component_patch: input.patch.clone(),
            remaining_items: Vec::new(),
        }
    }
}

/// Checks if a recipe pattern is symmetrical horizontally.
fn is_symmetrical_horizontally(pattern: &[&str]) -> bool {
    let width = pattern.first().map_or(0, |s| s.len());
    for row in pattern {
        if row.len() != width {
            return false;
        }
        for j in 0..width / 2 {
            if row.chars().nth(j) != row.chars().nth(width - j - 1) {
                return false;
            }
        }
    }
    true
}

/// Checks if a crafting recipe matches the current inventory state.
#[expect(clippy::too_many_lines)]
fn recipe_matches(
    recipe: GenericRecipe<'_>,
    input_height: usize,
    input_width: usize,
    top_x: usize,
    top_y: usize,
    count: usize,
    inventory: &dyn RecipeInputInventory,
) -> Option<RecipeResult> {
    match recipe {
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingShaped {
            key,
            pattern,
            result,
            ..
        }) => {
            #[allow(clippy::redundant_closure_for_method_calls)]
            if pattern.len() != input_height
                || pattern.first().map_or(0, |f| f.len()) != input_width
            {
                return None;
            }

            if count
                != pattern
                    .iter()
                    .map(|l| l.chars().filter(|c| *c != ' ').count())
                    .sum::<usize>()
            {
                return None;
            }

            let x_offset = top_x;
            let y_offset = top_y;

            let mut matched = true;
            'outer: for (y, row_str) in pattern.iter().enumerate() {
                for (x, current_key) in row_str.chars().enumerate() {
                    let slot = inventory
                        .get_stack((y + y_offset) * inventory.get_width() + (x + x_offset));
                    if current_key == ' ' {
                        if !slot.is_empty() {
                            matched = false;
                            break 'outer;
                        }
                        continue;
                    }

                    let Some(ingredient) = key
                        .iter()
                        .find_map(|(k, v)| (*k == current_key).then_some(v))
                    else {
                        matched = false;
                        break 'outer;
                    };

                    if !ingredient.match_item(slot.item) {
                        matched = false;
                        break 'outer;
                    }
                }
            }

            if !matched && !is_symmetrical_horizontally(pattern) {
                matched = true;
                'outer: for y in 0..pattern.len() {
                    for x in 0..pattern[y].len() {
                        let Some(current_key) = pattern[y].chars().nth(x) else {
                            matched = false;
                            break 'outer;
                        };
                        let slot = inventory.get_stack(
                            (y + y_offset) * inventory.get_height()
                                + (x_offset + input_width - 1 - x),
                        );
                        if current_key == ' ' {
                            if !slot.is_empty() {
                                matched = false;
                                break 'outer;
                            }
                            continue;
                        }
                        let Some(ingredient) = key
                            .iter()
                            .find_map(|(k, v)| (*k == current_key).then_some(v))
                        else {
                            matched = false;
                            break 'outer;
                        };
                        if !ingredient.match_item(slot.item) {
                            matched = false;
                            break 'outer;
                        }
                    }
                }
            }

            matched.then(|| {
                // The result's own components, e.g. a suspicious stew's effect. Distinct
                // from the transmute patch below, which copies from the INPUT.
                RecipeResult::new(result.id.to_string(), result.count)
                    .with_component_patch(result.component_patch())
            })
        }
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingShapeless {
            ingredients,
            result,
            ..
        }) => {
            if count != ingredients.len() {
                return None;
            }
            let mut ingredient_used = vec![false; ingredients.len()];
            'next_slot: for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue 'next_slot;
                }
                for i in 0..ingredients.len() {
                    if !ingredient_used[i] && ingredients[i].match_item(slot.item) {
                        ingredient_used[i] = true;
                        continue 'next_slot;
                    }
                }
                return None;
            }
            Some(
                RecipeResult::new(result.id.to_string(), result.count)
                    .with_component_patch(result.component_patch()),
            )
        }
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingDye {
            target,
            dye,
            result,
            ..
        }) => match_dye_recipe(inventory, count, target, dye, result.id, result.count),
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingImbue {
            source,
            material,
            result,
            ..
        }) => match_imbue_recipe(
            inventory,
            input_height,
            input_width,
            top_x,
            top_y,
            count,
            source,
            material,
            result.id,
            result.count,
        ),
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingTransmute {
            input,
            material,
            result,
            ..
        }) => {
            // Vanilla transmute recipes require one input stack and their configured
            // material count. Built-in recipes currently use the default of one
            // material stack.
            const MATERIAL_COUNT: usize = 1;
            if count != MATERIAL_COUNT + 1 {
                return None;
            }

            let mut input_count = 0;
            let mut material_count = 0;
            let mut input_stack = None;
            'item_stack: for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue 'item_stack;
                }

                // This ordering matches TransmuteRecipe::matches: a stack that
                // satisfies both ingredients is the input, never the material.
                if input.match_item(slot.item) {
                    input_count += 1;
                    input_stack = Some(slot);
                } else if material.match_item(slot.item) {
                    material_count += 1;
                } else {
                    return None;
                }
            }

            if input_count != 1 || material_count != MATERIAL_COUNT {
                return None;
            }

            let input_stack = input_stack?;

            Some(RecipeResult::transmuted(
                result.id.to_string(),
                result.count,
                &input_stack,
            ))
        }
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingDecoratedPot { .. }) => {
            if count != 4 || inventory.get_width() != 3 || inventory.get_height() != 3 {
                return None;
            }
            let mut decorations = Vec::with_capacity(4);
            for position in (1..=7).step_by(2) {
                let slot = inventory.get_stack(position);
                if slot.is_empty()
                    || !slot
                        .item
                        .has_tag(&tag::Item::MINECRAFT_DECORATED_POT_INGREDIENTS)
                {
                    return None;
                }
                decorations.push(std::borrow::Cow::Borrowed(slot.item.registry_key));
            }
            let Ok(decorations) = decorations.try_into() else {
                return None;
            };
            Some(RecipeResult {
                item_id: "minecraft:decorated_pot".to_string(),
                count: 1,
                component_patch: vec![(
                    DataComponent::PotDecorations,
                    Some(PotDecorationsImpl { decorations }.to_dyn()),
                )],
                remaining_items: Vec::new(),
            })
        }
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Shaped {
            pattern,
            key,
            result,
            ..
        }) => {
            #[allow(clippy::redundant_closure_for_method_calls)]
            if pattern.len() != input_height
                || pattern.first().map_or(0, |f| f.len()) != input_width
            {
                return None;
            }
            if count
                != pattern
                    .iter()
                    .map(|l| l.chars().filter(|c| *c != ' ').count())
                    .sum::<usize>()
            {
                return None;
            }
            let x_offset = top_x;
            let y_offset = top_y;
            let mut matched = true;
            'outer: for (y, row_str) in pattern.iter().enumerate() {
                for (x, current_key) in row_str.chars().enumerate() {
                    let slot = inventory
                        .get_stack((y + y_offset) * inventory.get_width() + (x + x_offset));
                    if current_key == ' ' {
                        if !slot.is_empty() {
                            matched = false;
                            break 'outer;
                        }
                        continue;
                    }
                    let Some(ingredient) =
                        key.iter().find(|(k, _)| *k == current_key).map(|(_, v)| v)
                    else {
                        matched = false;
                        break 'outer;
                    };
                    if !ingredient.match_item(slot.item) {
                        matched = false;
                        break 'outer;
                    }
                }
            }
            matched.then(|| RecipeResult::new(result.item_id.clone(), result.count))
        }
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Shapeless {
            ingredients,
            result,
            ..
        }) => {
            if count != ingredients.len() {
                return None;
            }
            let mut ingredient_used = vec![false; ingredients.len()];
            'next_slot: for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue 'next_slot;
                }
                for i in 0..ingredients.len() {
                    if !ingredient_used[i] && ingredients[i].match_item(slot.item) {
                        ingredient_used[i] = true;
                        continue 'next_slot;
                    }
                }
                return None;
            }
            Some(RecipeResult::new(result.item_id.clone(), result.count))
        }
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Dye {
            target,
            dye,
            result,
            ..
        }) => match_dye_recipe(inventory, count, target, dye, &result.item_id, result.count),
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Imbue {
            source,
            material,
            result,
            ..
        }) => match_imbue_recipe(
            inventory,
            input_height,
            input_width,
            top_x,
            top_y,
            count,
            source,
            material,
            &result.item_id,
            result.count,
        ),
        _ => None,
    }
}

/// Vanilla `DyeRecipe::matches`/`assemble`, `DyeRecipe.java:62-125`: exactly one target is
/// accepted, every other occupied slot must be a dye carrying `DataComponents.DYE`, and the
/// result receives the vanilla weighted-average `DyedItemColor` calculation from
/// `DyedItemColor.java:32-78`.
fn match_dye_recipe<I>(
    inventory: &dyn RecipeInputInventory,
    count: usize,
    target: &I,
    dye: &I,
    result_id: &str,
    result_count: u8,
) -> Option<RecipeResult>
where
    I: RecipeIngredientMatcher + ?Sized,
{
    if count < 2 {
        return None;
    }
    let mut target_stack = None;
    let mut colors = Vec::new();
    for index in 0..inventory.size() {
        let stack = inventory.get_stack(index);
        if stack.is_empty() {
            continue;
        }
        if target.matches(stack.item) {
            if target_stack.is_some() {
                return None;
            }
            target_stack = Some(stack);
        } else if dye.matches(stack.item) && stack.get_data_component::<DyeImpl>().is_some() {
            colors.push(dye_color(stack.item)?);
        } else {
            return None;
        }
    }
    let target_stack = target_stack?;
    Some(dyed_result(&target_stack, result_id, result_count, &colors))
}

/// Vanilla `ImbueRecipe::matches`/`assemble`, `ImbueRecipe.java:59-86`: the source occupies the
/// center of a full 3x3 grid, the material occupies the other eight slots, and the source potion
/// contents are copied onto the result.
#[expect(clippy::too_many_arguments)]
fn match_imbue_recipe<I>(
    inventory: &dyn RecipeInputInventory,
    input_height: usize,
    input_width: usize,
    top_x: usize,
    top_y: usize,
    count: usize,
    source: &I,
    material: &I,
    result_id: &str,
    result_count: u8,
) -> Option<RecipeResult>
where
    I: RecipeIngredientMatcher + ?Sized,
{
    if input_width != 3 || input_height != 3 || count != 9 {
        return None;
    }
    let mut source_stack = None;
    for y in 0..3 {
        for x in 0..3 {
            let stack = inventory.get_stack((y + top_y) * inventory.get_width() + x + top_x);
            if stack.is_empty() {
                return None;
            }
            if x == 1 && y == 1 {
                if !source.matches(stack.item) {
                    return None;
                }
                source_stack = Some(stack);
            } else if !material.matches(stack.item) {
                return None;
            }
        }
    }
    let source_stack = source_stack?;
    let potion = source_stack
        .get_data_component::<PotionContentsImpl>()?
        .clone();
    Some(
        RecipeResult::new(result_id.to_owned(), result_count)
            .with_component_patch(vec![(DataComponent::PotionContents, Some(potion.to_dyn()))]),
    )
}

trait RecipeIngredientMatcher {
    fn matches(&self, item: &Item) -> bool;
}

impl RecipeIngredientMatcher for pumpkin_data::recipes::RecipeIngredientTypes {
    fn matches(&self, item: &Item) -> bool {
        self.match_item(item)
    }
}

impl RecipeIngredientMatcher for pumpkin_protocol::codec::recipe::OwnedRecipeIngredient {
    fn matches(&self, item: &Item) -> bool {
        self.match_item(item)
    }
}

fn dye_color(item: &Item) -> Option<DyeColor> {
    Some(match item.registry_key {
        "white_dye" => DyeColor::White,
        "orange_dye" => DyeColor::Orange,
        "magenta_dye" => DyeColor::Magenta,
        "light_blue_dye" => DyeColor::LightBlue,
        "yellow_dye" => DyeColor::Yellow,
        "lime_dye" => DyeColor::Lime,
        "pink_dye" => DyeColor::Pink,
        "gray_dye" => DyeColor::Gray,
        "light_gray_dye" => DyeColor::LightGray,
        "cyan_dye" => DyeColor::Cyan,
        "purple_dye" => DyeColor::Purple,
        "blue_dye" => DyeColor::Blue,
        "brown_dye" => DyeColor::Brown,
        "green_dye" => DyeColor::Green,
        "red_dye" => DyeColor::Red,
        "black_dye" => DyeColor::Black,
        _ => return None,
    })
}

/// Vanilla `DyedItemColor.applyDyes`, `DyedItemColor.java:40-78`.
fn dyed_result(
    target: &ItemStack,
    result_id: &str,
    result_count: u8,
    dyes: &[DyeColor],
) -> RecipeResult {
    let mut red_total = 0;
    let mut green_total = 0;
    let mut blue_total = 0;
    let mut intensity_total = 0;
    let mut color_count = 0;
    if let Some(current) = target.get_data_component::<DyedColorImpl>() {
        let color = current.rgb as u32;
        let (red, green, blue) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
        intensity_total += red.max(green).max(blue);
        red_total += red;
        green_total += green;
        blue_total += blue;
        color_count += 1;
    }
    for dye in dyes {
        let color = dye.texture_diffuse_color();
        let (red, green, blue) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
        intensity_total += red.max(green).max(blue);
        red_total += red;
        green_total += green;
        blue_total += blue;
        color_count += 1;
    }
    let red = red_total / color_count;
    let green = green_total / color_count;
    let blue = blue_total / color_count;
    let average_intensity = intensity_total as f32 / color_count as f32;
    let result_intensity = red.max(green).max(blue) as f32;
    let rgb = (((red as f32 * average_intensity / result_intensity) as u32) << 16)
        | (((green as f32 * average_intensity / result_intensity) as u32) << 8)
        | (blue as f32 * average_intensity / result_intensity) as u32;
    let mut patch = target.patch.clone();
    patch.retain(|(id, _)| *id != DataComponent::DyedColor);
    patch.push((
        DataComponent::DyedColor,
        Some(DyedColorImpl { rgb: rgb as i32 }.to_dyn()),
    ));
    RecipeResult::new(result_id.to_owned(), result_count).with_component_patch(patch)
}

/// Dye item -> vanilla firework explosion color. 26.2 decompile
/// `net/minecraft/world/item/DyeColor.java:29-45,102-104` (the `fireworkColor`
/// constructor argument, in enum declaration order white..black).
fn firework_dye_color(item: &Item) -> Option<i32> {
    Some(match item.registry_key {
        "white_dye" => 15_790_320,
        "orange_dye" => 15_435_844,
        "magenta_dye" => 12_801_229,
        "light_blue_dye" => 6_719_955,
        "yellow_dye" => 14_602_026,
        "lime_dye" => 4_312_372,
        "pink_dye" => 14_188_952,
        "gray_dye" => 4_408_131,
        "light_gray_dye" => 11_250_603,
        "cyan_dye" => 2_651_799,
        "purple_dye" => 8_073_150,
        "blue_dye" => 2_437_522,
        "brown_dye" => 5_320_730,
        "green_dye" => 3_887_386,
        "red_dye" => 11_743_532,
        "black_dye" => 1_973_019,
        _ => return None,
    })
}

/// Firework star shape ingredient, from `FireworkStarRecipe.shapes` as loaded
/// from `assets/recipes.json` (`minecraft:firework_star`).
fn firework_star_shape(item: &Item) -> Option<FireworkExplosionShape> {
    match item.registry_key {
        "feather" => Some(FireworkExplosionShape::Burst),
        "fire_charge" => Some(FireworkExplosionShape::LargeBall),
        "gold_nugget" => Some(FireworkExplosionShape::Star),
        "player_head"
        | "creeper_head"
        | "zombie_head"
        | "skeleton_skull"
        | "wither_skeleton_skull"
        | "dragon_head"
        | "piglin_head" => Some(FireworkExplosionShape::Creeper),
        _ => None,
    }
}

/// `FireworkRocketRecipe::matches`/`assemble`, 26.2 decompile
/// `FireworkRocketRecipe.java:52-96`. Only reached once the plain
/// `firework_rocket_simple` shapeless recipe (paper + one gunpowder) has
/// already failed to match; that recipe already covers the star-less,
/// single-gunpowder case with an identical result.
fn match_firework_rocket(items: &[ItemStack]) -> Option<RecipeResult> {
    if items.len() < 2 {
        return None;
    }
    let mut has_shell = false;
    let mut fuel_count = 0;
    let mut explosions = Vec::new();
    for stack in items {
        if stack.item == &Item::PAPER {
            if has_shell {
                return None;
            }
            has_shell = true;
        } else if stack.item == &Item::GUNPOWDER {
            fuel_count += 1;
            if fuel_count > 3 {
                return None;
            }
        } else if stack.item == &Item::FIREWORK_STAR {
            if let Some(explosion) = stack.get_data_component::<FireworkExplosionImpl>() {
                explosions.push(explosion.clone());
            }
        } else {
            return None;
        }
    }
    if !has_shell || fuel_count < 1 {
        return None;
    }
    Some(RecipeResult {
        item_id: "minecraft:firework_rocket".to_string(),
        count: 3,
        component_patch: vec![(
            DataComponent::Fireworks,
            Some(FireworksImpl::new(fuel_count, explosions).to_dyn()),
        )],
        remaining_items: Vec::new(),
    })
}

/// `FireworkStarRecipe::matches`/`assemble`, 26.2 decompile
/// `FireworkStarRecipe.java:87-160`.
fn match_firework_star(items: &[ItemStack]) -> Option<RecipeResult> {
    if items.len() < 2 {
        return None;
    }
    let mut has_fuel = false;
    let mut has_dye = false;
    let mut has_trail = false;
    let mut has_twinkle = false;
    let mut has_shape = false;
    let mut shape = FireworkExplosionShape::SmallBall;
    let mut colors = Vec::new();
    for stack in items {
        if stack.item == &Item::GLOWSTONE_DUST {
            if has_twinkle {
                return None;
            }
            has_twinkle = true;
        } else if stack.item == &Item::DIAMOND {
            if has_trail {
                return None;
            }
            has_trail = true;
        } else if stack.item == &Item::GUNPOWDER {
            if has_fuel {
                return None;
            }
            has_fuel = true;
        } else if let Some(color) = firework_dye_color(stack.item) {
            has_dye = true;
            colors.push(color);
        } else {
            let found_shape = firework_star_shape(stack.item)?;
            if has_shape {
                return None;
            }
            has_shape = true;
            shape = found_shape;
        }
    }
    if !has_fuel || !has_dye {
        return None;
    }
    Some(RecipeResult {
        item_id: "minecraft:firework_star".to_string(),
        count: 1,
        component_patch: vec![(
            DataComponent::FireworkExplosion,
            Some(
                FireworkExplosionImpl::new(shape, colors, Vec::new(), has_trail, has_twinkle)
                    .to_dyn(),
            ),
        )],
        remaining_items: Vec::new(),
    })
}

/// `FireworkStarFadeRecipe::matches`/`assemble`, 26.2 decompile
/// `FireworkStarFadeRecipe.java:44-88`. Copies the target star's component
/// patch and overwrites only `fade_colors`, matching
/// `FireworkExplosion::withFadeColors`.
fn match_firework_star_fade(items: &[ItemStack]) -> Option<RecipeResult> {
    if items.len() < 2 {
        return None;
    }
    let mut target = None;
    let mut colors = Vec::new();
    for stack in items {
        if let Some(color) = firework_dye_color(stack.item) {
            colors.push(color);
        } else if stack.item == &Item::FIREWORK_STAR {
            if target.is_some() {
                return None;
            }
            target = Some(stack);
        } else {
            return None;
        }
    }
    let target = target?;
    if colors.is_empty() {
        return None;
    }
    let explosion = target
        .get_data_component::<FireworkExplosionImpl>()
        .cloned()
        .unwrap_or_else(|| {
            FireworkExplosionImpl::new(
                FireworkExplosionShape::SmallBall,
                Vec::new(),
                Vec::new(),
                false,
                false,
            )
        });
    let mut patch = target.patch.clone();
    patch.retain(|(id, _)| *id != DataComponent::FireworkExplosion);
    patch.push((
        DataComponent::FireworkExplosion,
        Some(
            FireworkExplosionImpl {
                fade_colors: colors,
                ..explosion
            }
            .to_dyn(),
        ),
    ));
    Some(RecipeResult {
        item_id: "minecraft:firework_star".to_string(),
        count: 1,
        component_patch: patch,
        remaining_items: Vec::new(),
    })
}

/// Curse enchantments carried over from both inputs, keeping the higher
/// level of each. 26.2 decompile `RepairItemRecipe.java:71-79`: only
/// `EnchantmentTags.CURSE` survives a crafting-grid repair; everything else
/// is dropped (the anvil is the path that preserves ordinary enchantments).
fn merged_curse_enchantments(
    first: &ItemStack,
    second: &ItemStack,
) -> Vec<(&'static Enchantment, i32)> {
    let mut merged: Vec<(&'static Enchantment, i32)> = Vec::new();
    for stack in [first, second] {
        let Some(data) = stack.get_data_component::<EnchantmentsImpl>() else {
            continue;
        };
        for (enchantment, level) in data.enchantment.iter() {
            if !enchantment.has_tag(&tag::Enchantment::MINECRAFT_CURSE) {
                continue;
            }
            if let Some(existing) = merged.iter_mut().find(|(e, _)| *e == *enchantment) {
                existing.1 = existing.1.max(*level);
            } else {
                merged.push((*enchantment, *level));
            }
        }
    }
    merged
}

/// `RepairItemRecipe::matches`/`assemble`, 26.2 decompile
/// `RepairItemRecipe.java:24-79`.
fn match_repair_item(items: &[ItemStack]) -> Option<RecipeResult> {
    let [first, second] = items else {
        return None;
    };
    if first.item != second.item || first.item_count != 1 || second.item_count != 1 {
        return None;
    }
    let (Some(first_max), Some(second_max)) = (first.get_max_damage(), second.get_max_damage())
    else {
        return None;
    };

    let durability = first_max.max(second_max);
    let remaining = (first_max - first.get_damage())
        + (second_max - second.get_damage())
        + durability * 5 / 100;
    let damage = (durability - remaining).max(0);

    let mut patch = vec![(
        DataComponent::MaxDamage,
        Some(
            MaxDamageImpl {
                max_damage: durability,
            }
            .to_dyn(),
        ),
    )];
    if damage > 0 {
        patch.push((DataComponent::Damage, Some(DamageImpl { damage }.to_dyn())));
    }
    let enchantments = merged_curse_enchantments(first, second);
    if !enchantments.is_empty() {
        patch.push((
            DataComponent::Enchantments,
            Some(
                EnchantmentsImpl {
                    enchantment: std::borrow::Cow::Owned(enchantments),
                }
                .to_dyn(),
            ),
        ));
    }

    Some(RecipeResult {
        item_id: format!("minecraft:{}", first.item.registry_key),
        count: 1,
        component_patch: patch,
        remaining_items: Vec::new(),
    })
}

/// `BookCloningRecipe::matches`/`assemble`/`getRemainingItems`, 26.2 decompile
/// `BookCloningRecipe.java:58-143`. `book_cloning.json` does not override
/// `allowed_generations`, so `DEFAULT_BOOK_GENERATION_RANGES` (line 18,
/// `MinMaxBounds.Ints.between(0, 1)`) applies: only generation 0 (an original)
/// or 1 (a copy of an original) may be cloned; a copy of a copy cannot be.
/// The source book is never consumed as an ingredient -- it is returned via
/// `remaining_items` (line 128-143), one slot short of the material count so
/// its own occupied slot does not count toward the copies produced.
fn match_book_cloning(items: &[(usize, ItemStack)]) -> Option<RecipeResult> {
    if items.len() < 2 {
        return None;
    }
    let mut source: Option<(usize, &ItemStack)> = None;
    let mut material_count: u8 = 0;
    for (slot, stack) in items {
        if stack.item == &Item::WRITTEN_BOOK {
            if source.is_some() {
                return None;
            }
            source = Some((*slot, stack));
        } else if stack
            .item
            .has_tag(&tag::Item::MINECRAFT_BOOK_CLONING_TARGET)
        {
            material_count += 1;
        } else {
            return None;
        }
    }
    let (source_slot, source_stack) = source?;
    if material_count == 0 {
        return None;
    }
    let content = source_stack.get_data_component::<WrittenBookContentImpl>()?;
    if !(0..=1).contains(&content.generation) {
        return None;
    }

    let mut copied = content.clone();
    copied.generation += 1;
    let mut patch = source_stack.patch.clone();
    patch.retain(|(id, _)| *id != DataComponent::WrittenBookContent);
    patch.push((DataComponent::WrittenBookContent, Some(copied.to_dyn())));

    Some(RecipeResult {
        item_id: "minecraft:written_book".to_string(),
        count: material_count,
        component_patch: patch,
        remaining_items: vec![(source_slot, source_stack.copy_with_count(1))],
    })
}

/// Vanilla's `CustomRecipe` special recipes (`CraftingSpecial` in
/// `pumpkin-data`'s generated recipe types carries no data to dispatch on,
/// since each one is a Java class rather than JSON shape data), tried after
/// every data-driven recipe has failed to match.
fn match_special_recipe(items: &[(usize, ItemStack)]) -> Option<RecipeResult> {
    let unindexed: Vec<ItemStack> = items.iter().map(|(_, s)| s.clone()).collect();
    match_firework_rocket(&unindexed)
        .or_else(|| match_firework_star(&unindexed))
        .or_else(|| match_firework_star_fade(&unindexed))
        .or_else(|| match_repair_item(&unindexed))
        .or_else(|| match_book_cloning(items))
}

impl ResultSlot {
    pub fn new(
        inventory: Arc<dyn RecipeInputInventory>,
        provider: Option<Arc<dyn RecipeProvider>>,
    ) -> Self {
        Self {
            inventory,
            id: AtomicU8::new(0),
            result: Arc::new(Mutex::new(ItemStack::EMPTY.clone())),
            recipe_provider: provider,
            remaining_items: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn match_recipe(&self) -> Option<RecipeResult> {
        match_crafting_recipe(&*self.inventory, self.recipe_provider.as_deref())
    }

    fn refill_output(&self) -> ItemStack {
        let (result, remaining_items) = if let Some(matched) = self.match_recipe() {
            (matched.to_item_stack(), matched.remaining_items)
        } else {
            (ItemStack::EMPTY.clone(), Vec::new())
        };
        *self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = result.clone();
        *self
            .remaining_items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = remaining_items;
        result
    }
}

/// Looks up the crafting recipe a grid currently satisfies.
///
/// This is vanilla's `RecipeManager::getRecipeFor(RecipeTypes.CRAFTING, input, level)`,
/// reached from `AbstractCraftingMenu.slotsChanged` for menus and from
/// `CrafterBlock.getPotentialResults` (`CrafterBlock.java:184-186`) for the crafter
/// block. Vanilla's `CraftingInput.ofPositioned` (`CraftingContainer.java:19-21`) trims
/// the empty border of the grid before matching, which is what the bounding box below
/// reproduces.
pub fn match_crafting_recipe(
    inventory: &dyn RecipeInputInventory,
    recipe_provider: Option<&dyn RecipeProvider>,
) -> Option<RecipeResult> {
    let mut count: usize = 0;
    let inventory_width = inventory.get_width();
    let mut top_x = 9;
    let mut top_y = 9;
    let mut bottom_x = 0;
    let mut bottom_y = 0;
    for i in 0..inventory.size() {
        let x = i % inventory_width;
        let y = i / inventory_width;
        let slot = inventory.get_stack(i);
        if !slot.is_empty() {
            top_x = top_x.min(x);
            top_y = top_y.min(y);
            bottom_x = bottom_x.max(x);
            bottom_y = bottom_y.max(y);
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    let input_width = bottom_x + 1 - top_x;
    let input_height = bottom_y + 1 - top_y;

    for recipe in RECIPES_CRAFTING {
        if let Some(result) = recipe_matches(
            GenericRecipe::Vanilla(recipe),
            input_height,
            input_width,
            top_x,
            top_y,
            count,
            inventory,
        ) {
            return Some(result);
        }
    }

    if let Some(provider) = recipe_provider {
        let dynamic = provider.get_dynamic_recipes();
        for recipe in &dynamic {
            if let DynamicRecipe::Crafting(crafting) = recipe
                && let Some(result) = recipe_matches(
                    GenericRecipe::Dynamic(crafting),
                    input_height,
                    input_width,
                    top_x,
                    top_y,
                    count,
                    inventory,
                )
            {
                return Some(result);
            }
        }
    }

    let mut items = Vec::with_capacity(count);
    for i in 0..inventory.size() {
        let slot = inventory.get_stack(i);
        if !slot.is_empty() {
            items.push((i, slot));
        }
    }
    match_special_recipe(&items)
}

/// Applies vanilla's crafting-remainder precedence to one input slot.
///
/// The ingredient has already been consumed when this is called. A remainder
/// replaces an empty slot, merges with an equal surviving stack, or is returned
/// for insertion into the player's inventory (and dropping if that is full).
fn apply_recipe_remainder(input: &mut ItemStack, remainder: ItemStack) -> Option<ItemStack> {
    if remainder.is_empty() {
        return None;
    }

    if input.is_empty() {
        *input = remainder;
        None
    } else if input.are_items_and_components_equal(&remainder) {
        input.increment(remainder.item_count);
        None
    } else {
        Some(remainder)
    }
}

impl Slot for ResultSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }
    fn get_index(&self) -> usize {
        999
    }
    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }
    fn on_quick_move_crafted(&self, _stack: ItemStack, _stack_prev: ItemStack) {
        self.refill_output();
    }
    fn on_take_item(&self, player: &dyn InventoryPlayer, stack: &ItemStack) {
        player.increment_stat(
            StatisticCategory::Crafted,
            stack.item.id as i32,
            stack.item_count as i32,
        );
        let recipe_remaining_items = self
            .remaining_items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for i in 0..self.inventory.size() {
            let mut stack = self.inventory.get_stack(i);
            if !stack.is_empty() {
                // A per-recipe remaining item (`Recipe::getRemainingItems`, e.g.
                // `BookCloningRecipe.java:127-143`) overrides the static per-item
                // crafting-remainder table for its slot. Guarded by item identity:
                // the cache is filled at match time but consulted here only on take,
                // so a slot whose contents changed in between
                // (a second concurrent take) must not hand back a stale item.
                let remainder = if let Some((_, item)) = recipe_remaining_items
                    .iter()
                    .find(|(slot, item)| *slot == i && item.item == stack.item)
                {
                    Some(item.clone())
                } else {
                    get_recipe_remainder_id(stack.item.id)
                        .and_then(pumpkin_data::item::Item::from_id)
                        .map(|item| ItemStack::new(1, item))
                };
                stack.decrement(1);
                let overflow =
                    remainder.and_then(|remainder| apply_recipe_remainder(&mut stack, remainder));
                self.inventory.set_stack(i, stack);
                if let Some(mut remainder) = overflow {
                    player.get_inventory().insert_stack_anywhere(&mut remainder);
                    if !remainder.is_empty() {
                        player.drop_item(remainder, false);
                    }
                }
            }
        }
        // Vanilla's `craftSlots.removeItem` and `setItem` reach `CraftingMenu.slotsChanged`,
        // which looks the recipe up again. Without that, a caller that takes in a loop
        // (Ctrl+Q) crafts from an empty grid forever.
        self.refill_output();
        self.mark_dirty();
    }
    fn can_insert(&self, _stack: &ItemStack) -> bool {
        false
    }
    fn get_stack(&self) -> ItemStack {
        self.result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn get_cloned_stack(&self) -> ItemStack {
        self.result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn has_stack(&self) -> bool {
        !self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
    fn set_stack(&self, _stack: ItemStack) {
        self.refill_output();
    }
    fn set_stack_prev(&self, _stack: ItemStack, _previous_stack: ItemStack) {
        self.refill_output();
    }
    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
    fn get_max_item_count(&self) -> u8 {
        let mut count = u8::MAX;
        for i in 0..self.inventory.size() {
            let slot = self.inventory.get_stack(i);
            if !slot.is_empty() {
                count = count.min(slot.item_count);
            }
        }
        count
    }
    fn take_stack(&self, _amount: u8) -> ItemStack {
        if self.has_stack() {
            self.result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        } else {
            ItemStack::EMPTY.clone()
        }
    }

    /// `ResultSlot.isFake` (ResultSlot.java:122-124): result slots are fake
    /// (recipe-book) slots.
    fn is_fake(&self) -> bool {
        true
    }
}

impl ScreenHandlerListener for ResultSlot {
    fn on_slot_update(&self, screen_handler: &ScreenHandlerBehaviour, slot: u8, _stack: ItemStack) {
        if (0..=(self.inventory.get_width() * self.inventory.get_height()))
            .contains(&(slot as usize))
        {
            let result = self.refill_output();
            let next_revision = screen_handler.next_revision();
            if let Some(sync_handler) = screen_handler.sync_handler.as_ref() {
                sync_handler.update_slot(screen_handler, 0, &result, next_revision);
            }
        }
    }
}

pub trait CraftingScreenHandler<I: RecipeInputInventory>:
    RecipeFinderScreenHandler + ScreenHandler
{
    fn add_recipe_slots(
        &mut self,
        crafing_inventory: Arc<dyn RecipeInputInventory>,
        provider: Option<Arc<dyn RecipeProvider>>,
    ) {
        let result_slot = Arc::new(ResultSlot::new(crafing_inventory.clone(), provider));
        self.add_slot(result_slot.clone());
        let width = crafing_inventory.get_width();
        let height = crafing_inventory.get_height();
        for i in 0..width {
            for j in 0..height {
                let input_slot = NormalSlot::new(crafing_inventory.clone(), j + i * width);
                self.add_slot(Arc::new(input_slot));
            }
        }
        self.add_listener(result_slot);
    }
}

pub struct CraftingTableScreenHandler {
    behaviour: ScreenHandlerBehaviour,
    crafting_inventory: Arc<dyn RecipeInputInventory>,
}

impl CraftingTableScreenHandler {
    pub fn new(
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        provider: Option<Arc<dyn RecipeProvider>>,
    ) -> Self {
        let crafting_inventory: Arc<dyn RecipeInputInventory> =
            Arc::new(CraftingInventory::new(3, 3));
        let mut crafting_table_handler = Self {
            behaviour: ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Crafting)),
            crafting_inventory: crafting_inventory.clone(),
        };
        crafting_table_handler.add_recipe_slots(crafting_inventory, provider);
        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        crafting_table_handler.add_player_slots(&player_inventory);
        crafting_table_handler
    }
}

impl RecipeFinderScreenHandler for CraftingTableScreenHandler {}

impl ScreenHandler for CraftingTableScreenHandler {
    /// Port of `CraftingMenu.java:104-106`: the block at the opening position must still be
    /// `Blocks.CRAFTING_TABLE` and the player must still be within
    /// `blockInteractionRange() + 4.0` (`AbstractContainerMenu.java:93-95`).
    fn container_access(&self) -> crate::screen_handler::ContainerAccess {
        crate::screen_handler::ContainerAccess::Block(|block| {
            block.id == pumpkin_data::Block::CRAFTING_TABLE.id
        })
    }

    /// Excludes the crafting result from pickup-all, matching the separate
    /// `resultSlots` container in `CraftingMenu.java:155-158`.
    fn can_take_item_for_pick_all(&self, _carried: &ItemStack, target: &dyn Slot) -> bool {
        !target.is_fake()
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
        self.drop_inventory(player, self.crafting_inventory.clone());
    }
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let slot = self.get_behaviour().slots[slot_index as usize].clone();
        if slot.has_stack() {
            let mut slot_stack = slot.get_stack();
            let stack_prev = slot_stack.clone();
            if slot_index == 0 {
                if !self.insert_item(&mut slot_stack, 10, 46, true) {
                    return ItemStack::EMPTY.clone();
                }
            } else if (1..=9).contains(&slot_index) {
                if !self.insert_item(&mut slot_stack, 10, 46, false) {
                    return ItemStack::EMPTY.clone();
                }
            } else if (10..46).contains(&slot_index) {
                if !self.insert_item(&mut slot_stack, 1, 10, false) {
                    if slot_index < 37 {
                        if !self.insert_item(&mut slot_stack, 37, 46, false) {
                            return ItemStack::EMPTY.clone();
                        }
                    } else if !self.insert_item(&mut slot_stack, 10, 37, false) {
                        return ItemStack::EMPTY.clone();
                    }
                }
            } else if !self.insert_item(&mut slot_stack, 10, 46, false) {
                return ItemStack::EMPTY.clone();
            }
            let stack = slot_stack.clone();
            drop(slot_stack);
            if stack.is_empty() {
                slot.set_stack_prev(ItemStack::EMPTY.clone(), stack_prev.clone());
            } else {
                // `slot_stack` is a copy. Vanilla shrinks the stack in the slot itself.
                slot.set_stack(stack.clone());
            }
            if stack.item_count == stack_prev.item_count {
                return ItemStack::EMPTY.clone();
            }

            let mut taken_stack = stack_prev.clone();
            taken_stack.set_count(stack_prev.item_count - stack.item_count);
            slot.on_take_item(player, &taken_stack);

            if slot_index == 0 {
                slot.on_quick_move_crafted(stack.clone(), stack_prev.clone());
                if !stack.is_empty() {
                    player.drop_item(stack, false);
                }
            }
            return stack_prev;
        }
        ItemStack::EMPTY.clone()
    }
}

impl CraftingScreenHandler<CraftingInventory> for CraftingTableScreenHandler {}

#[cfg(test)]
mod recipe_remainder_tests {
    use super::apply_recipe_remainder;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    #[test]
    fn cake_milk_bucket_remainder_replaces_consumed_ingredient() {
        let mut consumed_milk_bucket = ItemStack::new(0, &Item::MILK_BUCKET);
        let bucket = ItemStack::new(1, &Item::BUCKET);

        assert!(apply_recipe_remainder(&mut consumed_milk_bucket, bucket).is_none());
        assert!(consumed_milk_bucket.are_equal(&ItemStack::new(1, &Item::BUCKET)));
    }

    #[test]
    fn remainder_merges_with_a_surviving_equal_input_stack() {
        let mut buckets = ItemStack::new(2, &Item::BUCKET);
        let bucket = ItemStack::new(1, &Item::BUCKET);

        assert!(apply_recipe_remainder(&mut buckets, bucket).is_none());
        assert_eq!(buckets.item_count, 3);
    }

    #[test]
    fn book_cloning_source_survives_via_remaining_item() {
        // `ResultSlot.onTake` (26.2 decompile `ResultSlot.java:100-115`) decrements the
        // consumed slot by 1 first, then applies the recipe's remaining item exactly
        // like a static crafting remainder. A written book has stack size 1, so the
        // source slot is empty by the time this runs.
        let mut consumed_source = ItemStack::new(0, &Item::WRITTEN_BOOK);
        let returned_original = ItemStack::new(1, &Item::WRITTEN_BOOK);

        assert!(apply_recipe_remainder(&mut consumed_source, returned_original).is_none());
        assert_eq!(consumed_source.item, &Item::WRITTEN_BOOK);
        assert_eq!(consumed_source.item_count, 1);
    }
}

#[cfg(test)]
mod crafting_menu_tests {
    use super::*;
    use crate::{build_equipment_slots, entity_equipment::EntityEquipment};
    use std::sync::Mutex;

    #[test]
    fn pickup_all_excludes_the_result_slot() {
        // `CraftingMenu.canTakeItemForPickAll` excludes `resultSlots`
        // (`CraftingMenu.java:155-158`) while allowing the crafting-grid slots.
        let player_inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(build_equipment_slots()),
        ));
        let handler = CraftingTableScreenHandler::new(0, &player_inventory, None);
        let result_slot = handler.get_behaviour().slots[0].clone();
        let input_slot = handler.get_behaviour().slots[1].clone();
        let carried = ItemStack::EMPTY.clone();

        assert!(!handler.can_take_item_for_pick_all(&carried, result_slot.as_ref()));
        assert!(handler.can_take_item_for_pick_all(&carried, input_slot.as_ref()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crafting::crafting_inventory::CraftingInventory;
    use pumpkin_data::item::Item;
    use pumpkin_data::recipes::{RecipeCategoryTypes, RecipeIngredientTypes, RecipeResultStruct};

    fn transmute_recipe() -> CraftingRecipeTypes {
        CraftingRecipeTypes::CraftingTransmute {
            category: RecipeCategoryTypes::Misc,
            group: None,
            input: RecipeIngredientTypes::Simple("minecraft:shulker_box"),
            material: RecipeIngredientTypes::Simple("minecraft:black_dye"),
            result: RecipeResultStruct {
                id: "minecraft:black_shulker_box",
                count: 1,
                components: &[],
            },
        }
    }

    fn matches_transmute(stacks: &[&'static Item]) -> bool {
        let inventory = CraftingInventory::new(3, 3);
        for (slot, item) in stacks.iter().enumerate() {
            inventory.set_stack(slot, ItemStack::new(1, item));
        }

        let recipe = transmute_recipe();
        recipe_matches(
            GenericRecipe::Vanilla(&recipe),
            1,
            stacks.len(),
            0,
            0,
            stacks.len(),
            &inventory,
        )
        .is_some()
    }

    #[test]
    fn transmute_matches_one_input_and_one_material() {
        assert!(matches_transmute(&[&Item::SHULKER_BOX, &Item::BLACK_DYE]));
    }

    #[test]
    fn transmute_rejects_two_material_stacks() {
        assert!(!matches_transmute(&[
            &Item::SHULKER_BOX,
            &Item::BLACK_DYE,
            &Item::BLACK_DYE,
        ]));
    }

    #[test]
    fn transmute_rejects_duplicate_input_stacks() {
        assert!(!matches_transmute(&[
            &Item::SHULKER_BOX,
            &Item::SHULKER_BOX
        ]));
    }

    #[test]
    fn transmute_preserves_the_input_component_patch() {
        let inventory = CraftingInventory::new(3, 3);
        let mut input = ItemStack::new(1, &Item::SHULKER_BOX);
        input.patch.push((
            DataComponent::Damage,
            Some(DamageImpl { damage: 26 }.to_dyn()),
        ));
        inventory.set_stack(0, input);
        inventory.set_stack(1, ItemStack::new(1, &Item::BLACK_DYE));

        let recipe = transmute_recipe();
        let result = recipe_matches(GenericRecipe::Vanilla(&recipe), 1, 2, 0, 0, 2, &inventory)
            .expect("transmute recipe should match");
        let output = ItemStack::new_with_component(
            result.count,
            &Item::BLACK_SHULKER_BOX,
            result.component_patch,
        );

        assert_eq!(
            output
                .get_data_component::<pumpkin_data::data_component_impl::DamageImpl>()
                .map(|damage| damage.damage),
            Some(26)
        );
        assert_eq!(output.get_damage(), 0);
    }

    #[test]
    fn decorated_pot_preserves_sherd_order_in_its_component() {
        let inventory = CraftingInventory::new(3, 3);
        for (slot, item) in [
            (1, &Item::ANGLER_POTTERY_SHERD),
            (3, &Item::ARCHER_POTTERY_SHERD),
            (5, &Item::ARMS_UP_POTTERY_SHERD),
            (7, &Item::BLADE_POTTERY_SHERD),
        ] {
            inventory.set_stack(slot, ItemStack::new(1, item));
        }

        let recipe = CraftingRecipeTypes::CraftingDecoratedPot {
            category: RecipeCategoryTypes::Misc,
        };
        let result = recipe_matches(GenericRecipe::Vanilla(&recipe), 3, 3, 0, 0, 4, &inventory)
            .expect("decorated pot recipe should match");
        let output = ItemStack::new_with_component(
            result.count,
            &Item::DECORATED_POT,
            result.component_patch,
        );
        let decorations = output
            .get_data_component::<PotDecorationsImpl>()
            .expect("decorated pot output has decorations");

        assert_eq!(
            decorations.decorations,
            [
                std::borrow::Cow::Borrowed("angler_pottery_sherd"),
                std::borrow::Cow::Borrowed("archer_pottery_sherd"),
                std::borrow::Cow::Borrowed("arms_up_pottery_sherd"),
                std::borrow::Cow::Borrowed("blade_pottery_sherd"),
            ]
        );
    }
}

#[cfg(test)]
mod special_recipe_tests {
    use super::{
        DataComponent, DataComponentImpl, FireworkExplosionImpl, FireworkExplosionShape,
        FireworksImpl, match_firework_rocket, match_firework_star, match_repair_item,
    };
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    fn star_with_explosion(shape: FireworkExplosionShape, colors: Vec<i32>) -> ItemStack {
        ItemStack::new_with_component(
            1,
            &Item::FIREWORK_STAR,
            vec![(
                DataComponent::FireworkExplosion,
                Some(FireworkExplosionImpl::new(shape, colors, Vec::new(), false, false).to_dyn()),
            )],
        )
    }

    fn output_of(result: super::RecipeResult, item: &'static Item) -> ItemStack {
        ItemStack::new_with_component(result.count, item, result.component_patch)
    }

    #[test]
    fn firework_rocket_counts_gunpowder_and_collects_star_explosions() {
        let items = vec![
            ItemStack::new(1, &Item::PAPER),
            ItemStack::new(1, &Item::GUNPOWDER),
            ItemStack::new(1, &Item::GUNPOWDER),
            star_with_explosion(FireworkExplosionShape::Star, vec![11_743_532]),
        ];
        let result = match_firework_rocket(&items).expect("recipe should match");
        assert_eq!(result.item_id, "minecraft:firework_rocket");
        let output = output_of(result, &Item::FIREWORK_ROCKET);
        let fireworks = output
            .get_data_component::<FireworksImpl>()
            .expect("fireworks component present");
        assert_eq!(fireworks.flight_duration, 2);
        assert_eq!(fireworks.explosions.len(), 1);
        assert_eq!(fireworks.explosions[0].shape, FireworkExplosionShape::Star);
    }

    #[test]
    fn firework_rocket_rejects_more_than_three_gunpowder() {
        let items = vec![
            ItemStack::new(1, &Item::PAPER),
            ItemStack::new(1, &Item::GUNPOWDER),
            ItemStack::new(1, &Item::GUNPOWDER),
            ItemStack::new(1, &Item::GUNPOWDER),
            ItemStack::new(1, &Item::GUNPOWDER),
        ];
        assert!(match_firework_rocket(&items).is_none());
    }

    #[test]
    fn firework_star_reads_shape_and_dye_color() {
        let items = vec![
            ItemStack::new(1, &Item::GUNPOWDER),
            ItemStack::new(1, &Item::RED_DYE),
            ItemStack::new(1, &Item::GOLD_NUGGET),
        ];
        let result = match_firework_star(&items).expect("recipe should match");
        let output = output_of(result, &Item::FIREWORK_STAR);
        let explosion = output
            .get_data_component::<FireworkExplosionImpl>()
            .expect("explosion component present");
        assert_eq!(explosion.shape, FireworkExplosionShape::Star);
        assert_eq!(explosion.colors, vec![11_743_532]);
    }

    #[test]
    fn firework_star_rejects_two_shape_items() {
        let items = vec![
            ItemStack::new(1, &Item::GUNPOWDER),
            ItemStack::new(1, &Item::WHITE_DYE),
            ItemStack::new(1, &Item::FEATHER),
            ItemStack::new(1, &Item::FIRE_CHARGE),
        ];
        assert!(match_firework_star(&items).is_none());
    }

    fn damaged_iron_pickaxe(damage: i32, count: u8) -> ItemStack {
        let mut stack = ItemStack::new(count, &Item::IRON_PICKAXE);
        stack.set_damage(damage);
        stack
    }

    #[test]
    fn repair_item_combines_durability_with_five_percent_bonus() {
        // Vanilla RepairItemRecipe.java:69-73: durability = max(maxDamage),
        // remaining = (max-dmg1) + (max-dmg2) + durability*5/100.
        // Both inputs: max_damage 250, damage 200 -> remaining 50 each.
        // remaining = 50 + 50 + 250*5/100 (=12) = 112; damage = 250-112 = 138.
        let items = vec![damaged_iron_pickaxe(200, 1), damaged_iron_pickaxe(200, 1)];
        let result = match_repair_item(&items).expect("recipe should match");
        assert_eq!(result.item_id, "minecraft:iron_pickaxe");
        let output = output_of(result, &Item::IRON_PICKAXE);
        assert_eq!(output.get_max_damage(), Some(250));
        assert_eq!(output.get_damage(), 138);
    }

    #[test]
    fn repair_item_rejects_stacked_inputs() {
        let items = vec![damaged_iron_pickaxe(50, 2), damaged_iron_pickaxe(50, 1)];
        assert!(match_repair_item(&items).is_none());
    }

    #[test]
    fn repair_item_keeps_only_curse_enchantments_at_the_higher_level() {
        let mut first = damaged_iron_pickaxe(50, 1);
        first.add_enchantment(&pumpkin_data::Enchantment::VANISHING_CURSE, 1);
        let mut second = damaged_iron_pickaxe(50, 1);
        second.add_enchantment(&pumpkin_data::Enchantment::UNBREAKING, 3);

        let result = match_repair_item(&[first, second]).expect("recipe should match");
        let output = output_of(result, &Item::IRON_PICKAXE);
        assert_eq!(
            output.get_enchantment_level(&pumpkin_data::Enchantment::VANISHING_CURSE),
            1
        );
        assert_eq!(
            output.get_enchantment_level(&pumpkin_data::Enchantment::UNBREAKING),
            0
        );
    }

    fn written_book(generation: i32) -> ItemStack {
        ItemStack::new_with_component(
            1,
            &Item::WRITTEN_BOOK,
            vec![(
                DataComponent::WrittenBookContent,
                Some(
                    super::WrittenBookContentImpl {
                        title: "title".to_string(),
                        author: "author".to_string(),
                        pages: vec![pumpkin_util::text::TextComponent::text("hi")],
                        generation,
                    }
                    .to_dyn(),
                ),
            )],
        )
    }

    #[test]
    fn book_cloning_bumps_generation_and_returns_the_original() {
        let items = vec![
            (0, written_book(0)),
            (1, ItemStack::new(1, &Item::WRITABLE_BOOK)),
            (4, ItemStack::new(1, &Item::WRITABLE_BOOK)),
        ];
        let result = super::match_book_cloning(&items).expect("recipe should match");
        assert_eq!(result.count, 2);
        assert_eq!(result.remaining_items.len(), 1);
        let (returned_slot, returned_stack) = &result.remaining_items[0];
        assert_eq!(*returned_slot, 0);
        assert_eq!(returned_stack.item, &Item::WRITTEN_BOOK);
        assert_eq!(returned_stack.item_count, 1);
        assert_eq!(
            returned_stack
                .get_data_component::<super::WrittenBookContentImpl>()
                .expect("original keeps its content")
                .generation,
            0
        );

        let output = output_of(result, &Item::WRITTEN_BOOK);
        let content = output
            .get_data_component::<super::WrittenBookContentImpl>()
            .expect("written book content present");
        assert_eq!(content.generation, 1);
    }

    #[test]
    fn book_cloning_rejects_a_copy_of_a_copy() {
        let items = vec![
            (0, written_book(2)),
            (1, ItemStack::new(1, &Item::WRITABLE_BOOK)),
        ];
        assert!(super::match_book_cloning(&items).is_none());
    }

    #[test]
    fn book_cloning_rejects_two_written_books() {
        let items = vec![
            (0, written_book(0)),
            (1, written_book(0)),
            (2, ItemStack::new(1, &Item::WRITABLE_BOOK)),
        ];
        assert!(super::match_book_cloning(&items).is_none());
    }
}

#[cfg(test)]
mod match_crafting_recipe_tests {
    use super::*;
    use crate::crafting::crafting_inventory::CraftingInventory;
    use pumpkin_data::item::Item;

    fn grid(slots: &[(usize, &'static Item)]) -> CraftingInventory {
        let inventory = CraftingInventory::new(3, 3);
        for (slot, item) in slots {
            inventory.set_stack(*slot, ItemStack::new(1, item));
        }
        inventory
    }

    #[test]
    fn empty_grid_matches_nothing() {
        let inventory = grid(&[]);
        assert!(match_crafting_recipe(&inventory, None).is_none());
    }

    /// A shaped recipe in the top-left corner: `CraftingInput.ofPositioned` trims the
    /// empty border, so the 2x2 pattern matches inside a 3x3 grid.
    #[test]
    fn shaped_recipe_matches_in_a_trimmed_corner() {
        let inventory = grid(&[
            (0, &Item::OAK_PLANKS),
            (1, &Item::OAK_PLANKS),
            (3, &Item::OAK_PLANKS),
            (4, &Item::OAK_PLANKS),
        ]);
        let result =
            match_crafting_recipe(&inventory, None).expect("four planks are a crafting table");
        assert_eq!(result.item_id, "minecraft:crafting_table");
        assert_eq!(result.to_item_stack().item, &Item::CRAFTING_TABLE);
    }

    /// The same four planks offset into the bottom-right corner must still match.
    #[test]
    fn shaped_recipe_matches_when_offset() {
        let inventory = grid(&[
            (4, &Item::OAK_PLANKS),
            (5, &Item::OAK_PLANKS),
            (7, &Item::OAK_PLANKS),
            (8, &Item::OAK_PLANKS),
        ]);
        let result =
            match_crafting_recipe(&inventory, None).expect("four planks are a crafting table");
        assert_eq!(result.item_id, "minecraft:crafting_table");
    }

    #[test]
    fn an_uncraftable_ingredient_matches_nothing() {
        let inventory = grid(&[(0, &Item::DIRT), (1, &Item::DIRT)]);
        assert!(match_crafting_recipe(&inventory, None).is_none());
    }

    /// A one-slot shapeless recipe still matches after trimming to a 1x1 input.
    #[test]
    fn single_slot_recipe_matches() {
        let inventory = grid(&[(4, &Item::OAK_PLANKS)]);
        let result = match_crafting_recipe(&inventory, None).expect("one plank is a button");
        assert_eq!(result.item_id, "minecraft:oak_button");
    }
}

#[cfg(test)]
mod result_take_tests {
    use super::*;
    use crate::entity_equipment::EntityEquipment;
    use crate::player::player_screen_handler::PlayerScreenHandler;
    use pumpkin_data::data_component_impl::EquipmentSlot;
    use pumpkin_data::sound::Sound;
    use pumpkin_protocol::java::client::play::{
        CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
        CSetPlayerInventory, CSetSelectedSlot,
    };
    use pumpkin_protocol::java::server::play::SlotActionType;

    /// Records what it is told to drop. It panics on the eleventh drop, so a throw that never
    /// ends fails the test instead of hanging it.
    struct TestPlayer {
        inventory: Arc<PlayerInventory>,
        drops: Mutex<Vec<(&'static str, u8)>>,
    }

    impl TestPlayer {
        fn new() -> Self {
            Self {
                inventory: Arc::new(PlayerInventory::new(
                    Arc::new(Mutex::new(EntityEquipment::new())),
                    Arc::new(crate::build_equipment_slots()),
                )),
                drops: Mutex::new(Vec::new()),
            }
        }

        fn drops(&self) -> Vec<(&'static str, u8)> {
            self.drops.lock().unwrap().clone()
        }

        /// Everything the player holds, added up per item.
        fn count(&self, item: &Item) -> u32 {
            (0..self.inventory.size())
                .map(|slot| self.inventory.get_stack(slot))
                .filter(|stack| !stack.is_empty() && stack.item.id == item.id)
                .map(|stack| u32::from(stack.item_count))
                .sum()
        }
    }

    impl InventoryPlayer for TestPlayer {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn drop_item(&self, item: ItemStack, _retain_ownership: bool) {
            let mut drops = self.drops.lock().unwrap();
            drops.push((item.item.registry_key, item.item_count));
            let count = drops.len();
            drop(drops);
            assert!(count <= 10, "the throw does not end");
        }
        fn play_sound(&self, _sound: Sound) {}
        fn play_block_sound(&self, _sound: Sound, _pitch: f32) {}
        fn get_inventory(&self) -> Arc<PlayerInventory> {
            self.inventory.clone()
        }
        fn has_infinite_materials(&self) -> bool {
            false
        }
        fn is_creative(&self) -> bool {
            false
        }
        fn experience_level(&self) -> i32 {
            0
        }
        fn add_experience_levels(&self, _levels: i32) {}
        fn enchantment_seed(&self) -> i32 {
            0
        }
        fn set_enchantment_seed(&self, _seed: i32) {}
        fn enqueue_inventory_packet(
            &self,
            _packet: &CSetContainerContent,
            _window_type: Option<WindowType>,
        ) {
        }
        fn enqueue_slot_packet(
            &self,
            _packet: &CSetContainerSlot,
            _window_type: Option<WindowType>,
            _total_slots: usize,
        ) {
        }
        fn enqueue_cursor_packet(&self, _packet: &CSetCursorItem) {}
        fn enqueue_property_packet(&self, _packet: &CSetContainerProperty) {}
        fn enqueue_slot_set_packet(&self, _packet: &CSetPlayerInventory) {}
        fn enqueue_set_held_item_packet(&self, _packet: &CSetSelectedSlot) {}
        fn enqueue_equipment_change(&self, _slot: &EquipmentSlot, _stack: &ItemStack) {}
        fn award_experience(&self, _amount: i32) {}
        fn increment_stat(&self, _category: StatisticCategory, _stat_id: i32, _amount: i32) {}
    }

    const RESULT: i32 = 0;
    const DROP_ALL: i32 = 1;

    /// The crafting table and the 2x2 grid of the player's inventory, with their grid sizes.
    fn both_handlers(player: &TestPlayer) -> [(Box<dyn ScreenHandler>, usize); 2] {
        [
            (
                Box::new(CraftingTableScreenHandler::new(1, &player.inventory, None)),
                9,
            ),
            (
                Box::new(PlayerScreenHandler::new(&player.inventory, None, 0, None)),
                4,
            ),
        ]
    }

    /// Fills menu slots and lets the menu notice, as the end of a click packet does.
    fn fill(handler: &mut dyn ScreenHandler, stacks: &[(usize, u8, &'static Item)]) {
        for (slot, count, item) in stacks {
            handler.get_behaviour().slots[*slot].set_stack(ItemStack::new(*count, item));
        }
        handler.send_content_updates();
    }

    fn stack_in(handler: &dyn ScreenHandler, slot: usize) -> (&'static str, u8) {
        let stack = handler.get_behaviour().slots[slot].get_cloned_stack();
        if stack.is_empty() {
            ("air", 0)
        } else {
            (stack.item.registry_key, stack.item_count)
        }
    }

    fn assert_empty(handler: &dyn ScreenHandler, slots: std::ops::RangeInclusive<usize>) {
        for slot in slots {
            assert_eq!(stack_in(handler, slot), ("air", 0), "slot {slot}");
        }
    }

    /// `AbstractContainerMenu.doClick` (`AbstractContainerMenu.java:523-531`) throws until the
    /// result slot no longer holds the item; `ResultSlot.onTake` empties it with the last log.
    #[test]
    fn throwing_all_crafts_until_the_grid_is_empty() {
        for index in 0..2 {
            let player = TestPlayer::new();
            let (mut handler, grid) = both_handlers(&player).into_iter().nth(index).unwrap();
            fill(&mut *handler, &[(1, 3, &Item::OAK_LOG)]);

            handler.on_slot_click(RESULT, DROP_ALL, SlotActionType::Throw, &player);

            assert_eq!(player.drops(), [("oak_planks", 4); 3]);
            assert_empty(&*handler, 0..=grid);
        }
    }

    #[test]
    fn throwing_one_crafts_once() {
        for index in 0..2 {
            let player = TestPlayer::new();
            let (mut handler, _) = both_handlers(&player).into_iter().nth(index).unwrap();
            fill(&mut *handler, &[(1, 3, &Item::OAK_LOG)]);

            handler.on_slot_click(RESULT, 0, SlotActionType::Throw, &player);

            assert_eq!(player.drops(), [("oak_planks", 4)]);
            assert_eq!(stack_in(&*handler, 1), ("oak_log", 2));
            assert_eq!(stack_in(&*handler, 0), ("oak_planks", 4));
        }
    }

    /// Two planks above one another are sticks. The plank that is left is a button, which is a
    /// different item, so the throw stops there.
    #[test]
    fn throwing_all_stops_when_the_grid_matches_another_recipe() {
        for (index, below) in [(0, 4), (1, 3)] {
            let player = TestPlayer::new();
            let (mut handler, _) = both_handlers(&player).into_iter().nth(index).unwrap();
            fill(
                &mut *handler,
                &[(1, 2, &Item::OAK_PLANKS), (below, 1, &Item::OAK_PLANKS)],
            );
            assert_eq!(stack_in(&*handler, 0), ("stick", 4));

            handler.on_slot_click(RESULT, DROP_ALL, SlotActionType::Throw, &player);

            assert_eq!(player.drops(), [("stick", 4)]);
            assert_eq!(stack_in(&*handler, 0), ("oak_button", 1));
            assert_eq!(stack_in(&*handler, 1), ("oak_planks", 1));
        }
    }

    /// `ItemStack.isSameItem` ignores the components. The slot with a single gunpowder is empty
    /// after the first craft, so the second one gives rockets that fly less high.
    #[test]
    fn throwing_all_goes_on_when_only_the_components_change() {
        for index in 0..2 {
            let player = TestPlayer::new();
            let (mut handler, grid) = both_handlers(&player).into_iter().nth(index).unwrap();
            fill(
                &mut *handler,
                &[
                    (1, 2, &Item::PAPER),
                    (2, 2, &Item::GUNPOWDER),
                    (3, 1, &Item::GUNPOWDER),
                ],
            );

            handler.on_slot_click(RESULT, DROP_ALL, SlotActionType::Throw, &player);

            assert_eq!(player.drops(), [("firework_rocket", 3); 2]);
            assert_empty(&*handler, 0..=grid);
        }
    }

    /// `CraftingMenu.quickMoveStack` shrinks the stack in the slot itself, so what does not fit
    /// stays there and nothing is copied.
    #[test]
    fn shift_click_out_of_the_grid_moves_what_fits() {
        for index in 0..2 {
            let player = TestPlayer::new();
            for slot in 0..PlayerInventory::MAIN_SIZE {
                player
                    .inventory
                    .set_stack(slot, ItemStack::new(64, &Item::DIRT));
            }
            player
                .inventory
                .set_stack(0, ItemStack::new(54, &Item::COBBLESTONE));
            let (mut handler, _) = both_handlers(&player).into_iter().nth(index).unwrap();
            fill(&mut *handler, &[(1, 64, &Item::COBBLESTONE)]);

            handler.on_slot_click(1, 0, SlotActionType::QuickMove, &player);

            assert_eq!(player.count(&Item::COBBLESTONE), 64);
            assert_eq!(stack_in(&*handler, 1), ("cobblestone", 54));
        }
    }

    const CAKE: [(usize, u8, &Item); 9] = [
        (1, 1, &Item::MILK_BUCKET),
        (2, 1, &Item::MILK_BUCKET),
        (3, 1, &Item::MILK_BUCKET),
        (4, 2, &Item::SUGAR),
        (5, 2, &Item::EGG),
        (6, 2, &Item::SUGAR),
        (7, 2, &Item::WHEAT),
        (8, 2, &Item::WHEAT),
        (9, 2, &Item::WHEAT),
    ];

    /// The milk is gone after the first cake, though the other ingredients last for two.
    #[test]
    fn throwing_all_leaves_the_remainders_in_the_grid() {
        let player = TestPlayer::new();
        let mut handler = CraftingTableScreenHandler::new(1, &player.inventory, None);
        fill(&mut handler, &CAKE);

        handler.on_slot_click(RESULT, DROP_ALL, SlotActionType::Throw, &player);

        assert_eq!(player.drops(), [("cake", 1)]);
        assert_empty(&handler, 0..=0);
        for slot in 1..=3 {
            assert_eq!(stack_in(&handler, slot), ("bucket", 1));
        }
        assert_eq!(stack_in(&handler, 5), ("egg", 1));
    }

    #[test]
    fn shift_click_crafts_once_per_input() {
        for index in 0..2 {
            let player = TestPlayer::new();
            let (mut handler, grid) = both_handlers(&player).into_iter().nth(index).unwrap();
            fill(&mut *handler, &[(1, 3, &Item::OAK_LOG)]);

            handler.on_slot_click(RESULT, 0, SlotActionType::QuickMove, &player);

            assert_eq!(player.count(&Item::OAK_PLANKS), 12);
            assert_eq!(player.drops(), []);
            assert_empty(&*handler, 0..=grid);
        }
    }

    #[test]
    fn shift_click_crafts_one_cake_from_three_milk_buckets() {
        let player = TestPlayer::new();
        let mut handler = CraftingTableScreenHandler::new(1, &player.inventory, None);
        fill(&mut handler, &CAKE);

        handler.on_slot_click(RESULT, 0, SlotActionType::QuickMove, &player);

        assert_eq!(player.count(&Item::CAKE), 1);
        assert_empty(&handler, 0..=0);
        assert_eq!(stack_in(&handler, 1), ("bucket", 1));
    }

    /// The result is up to date right after the take: a second click in the same tick must not
    /// hand out what the grid no longer pays for.
    #[test]
    fn swap_and_pickup_craft_once_and_update_the_result() {
        for index in 0..2 {
            let player = TestPlayer::new();
            let (mut handler, grid) = both_handlers(&player).into_iter().nth(index).unwrap();
            fill(&mut *handler, &[(1, 2, &Item::OAK_LOG)]);

            handler.on_slot_click(RESULT, 4, SlotActionType::Swap, &player);
            assert_eq!(player.inventory.get_stack(4).item_count, 4);
            assert_eq!(stack_in(&*handler, 1), ("oak_log", 1));
            assert_eq!(stack_in(&*handler, 0), ("oak_planks", 4));

            handler.on_slot_click(RESULT, 0, SlotActionType::Pickup, &player);
            assert_empty(&*handler, 0..=grid);

            handler.on_slot_click(RESULT, 0, SlotActionType::Pickup, &player);
            let cursor = handler.get_behaviour().cursor_stack.lock().unwrap().clone();
            assert_eq!(cursor.item_count, 4);
            assert_eq!(player.count(&Item::OAK_PLANKS), 4);
        }
    }
}

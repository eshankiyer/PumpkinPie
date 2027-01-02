use crate::block::entities::BlockEntity;
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    ContainerImpl, ContainerLootImpl, CustomNameImpl, DataComponentImpl, FireworkExplosionImpl,
    FireworkExplosionShape, FireworksImpl, ItemNameImpl, StoredEnchantmentsImpl,
    WrittenBookContentImpl,
};
use pumpkin_data::entity::EntityType;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag;
use pumpkin_data::{Block, BlockState, item::Item};
use std::sync::Arc;

use crate::block::entities::decorated_pot::DecoratedPotBlockEntity;
use crate::data::datapack::test_loader::json_value_to_nbt;
use pumpkin_util::{
    loot_table::{
        DynamicLootCondition, DynamicLootEntry, DynamicLootTable, LootBonusFormula, LootCondition,
        LootFireworkExplosionOperation, LootFunction, LootFunctionBonusParameter,
        LootFunctionNumberProvider, LootFunctionTypes, LootNameTarget, LootPoolEntry,
        LootPoolEntryTypes, LootTable, LootTableType,
    },
    random::{RandomGenerator, RandomImpl, get_seed, xoroshiro128::Xoroshiro},
    text::TextComponent,
};
use rand::RngExt;

#[derive(Default, Clone)]
pub struct LootContextParameters {
    pub explosion_radius: Option<f32>,
    pub block_state: Option<&'static BlockState>,
    pub killed_by_player: Option<bool>,
    pub luck: f32,
    pub this_entity: Option<&'static EntityType>,
    pub killer_entity: Option<&'static EntityType>,
    pub direct_killer_entity: Option<&'static EntityType>,
    pub position: Option<pumpkin_util::math::vector3::Vector3<f64>>,
    pub world_time: u64,
    pub damage_type: Option<DamageType>,
    pub tool: Option<ItemStack>,
    pub is_raining: Option<bool>,
    pub is_thundering: Option<bool>,
    /// Optional entity loot seed; zero is represented by `None` because vanilla treats a zero
    /// optional seed as an unseeded random source (`LootTable.java:103-104`; `LootContext.java:121-123`).
    pub loot_table_seed: Option<i64>,
    /// Whether the killed entity was on fire at death time.
    /// Computed from `Entity.fire_ticks > 0`.
    pub is_on_fire: Option<bool>,
    /// World seed used by named random sequences.
    /// Mirrors `MinecraftServer.getRandomSequence` (`MinecraftServer.java:1766-1767`).
    pub world_seed: u64,
    /// Block entity captured before removal, read by block loot functions such as
    /// `ShulkerBoxBlock.getDrops` (`ShulkerBoxBlock.java:127-139`) and
    /// `DecoratedPotBlock.getDrops` (`DecoratedPotBlock.java:181-191`).
    pub block_entity: Option<Arc<dyn BlockEntity>>,
    /// `BlockEntity.collectComponents` of `block_entity`, gathered by the caller while the entity
    /// still exists (`CopyComponentsFunction.BlockEntitySource`, `CopyComponentsFunction.java:106-108`).
    pub block_entity_components: Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>,
}

/// Vanilla `LootTable.createStackSplitter` (`LootTable.java:66-82`): a roll whose count is at
/// or above the item's max stack size is emitted as several stacks of at most `max_stack_size`
/// rather than one oversized stack.
///
/// The `isItemEnabled` feature-flag half of the vanilla lambda has no analogue here and is
/// deliberately not modelled.
fn push_split_stack(stacks: &mut Vec<ItemStack>, stack: ItemStack) {
    let max = stack.get_max_stack_size().max(1);
    if stack.item_count < max {
        stacks.push(stack);
        return;
    }

    let mut remaining = stack.item_count;
    while remaining > 0 {
        let count = max.min(remaining);
        stacks.push(stack.copy_with_count(count));
        remaining -= count;
    }
}

fn random_sequence_seed(world_seed: u64, key: &str) -> (u64, u64) {
    // `RandomSequences.createSequence` upgrades the world seed, xors the key hash, and mixes
    // the result before constructing the Xoroshiro source (`RandomSequences.java:50-58`;
    // `RandomSequence.java:29-40`).
    let low = world_seed ^ 0x6a09_e667_f3bc_c909u64;
    let high = low.wrapping_add((-7_046_029_254_386_353_131i64) as u64);
    let hash = md5::compute(key.as_bytes());
    let key_low = u64::from_be_bytes(hash[0..8].try_into().unwrap_or([0; 8]));
    let key_high = u64::from_be_bytes(hash[8..16].try_into().unwrap_or([0; 8]));
    (low ^ key_low, high ^ key_high)
}

/// Resolves an item tag's members. Shared by `TagEntry.createItemStack` (`TagEntry.java:46-48`,
/// `expand: false`) below and by the pool-level `expand: true` fan-out
/// (`TagEntry.expandTag`, `TagEntry.java:50-65`) in `LootTableExt::get_loot`.
fn resolve_tag_items(name: &str) -> Vec<&'static Item> {
    // `get_tag_values` keys its map by the full namespaced id (e.g. `"minecraft:wool"`,
    // `crates/pumpkin-data/src/generated/tag.rs`), unlike `Item::from_registry_key` below,
    // which wants the bare path with no namespace.
    pumpkin_data::tag::get_tag_values(tag::RegistryKey::Item, name)
        .unwrap_or_default()
        .iter()
        .filter_map(|registry_key| {
            let item_key = registry_key
                .strip_prefix("minecraft:")
                .unwrap_or(registry_key);
            Item::from_registry_key(item_key)
        })
        .collect()
}

pub trait LootTableExt {
    fn get_loot(&self, params: LootContextParameters) -> Vec<ItemStack>;
}

impl LootTableExt for LootTable {
    fn get_loot(&self, params: LootContextParameters) -> Vec<ItemStack> {
        let mut stacks = Vec::new();
        // `LootContext.Builder.create` prefers an explicit seed, then the table's named random
        // sequence, and otherwise the level random (`LootContext.java:121-142`; `LootTable.java:84-127`).
        let mut random = if let Some(seed) = params.loot_table_seed.filter(|seed| *seed != 0) {
            RandomGenerator::Xoroshiro(Xoroshiro::from_seed(seed as u64))
        } else if let Some(sequence) = self.random_sequence {
            let (low, high) = random_sequence_seed(params.world_seed, sequence);
            RandomGenerator::Xoroshiro(Xoroshiro::from_seed128(low, high))
        } else {
            RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()))
        };
        roll_table(self, &params, &mut random, &mut stacks);
        stacks
    }
}

/// `LootTable.getRandomItemsRaw` (`LootTable.java:91-105`): rolls every pool with the random
/// source of the outermost table, so a nested table does not start a sequence of its own.
fn roll_table(
    table: &LootTable,
    params: &LootContextParameters,
    random: &mut RandomGenerator,
    stacks: &mut Vec<ItemStack>,
) {
    if let Some(pools) = table.pools {
        for pool in pools {
            if let Some(conditions) = pool.conditions
                && !conditions.iter().all(|cond| cond.is_fulfilled(params))
            {
                continue;
            }

            let rolls = pool.rolls.get(random) as i32
                + (pool.bonus_rolls.get(random) * params.luck).floor() as i32;

            for _ in 0..rolls {
                let mut total_weight = 0;
                // `Option<&Item>` fans an `expand: true` tag entry out into one candidate
                // per tag item, each carrying the entry's own weight (`LootPool.addRandomItem`
                // calling `LootPoolEntryContainer.expand`, `LootPool.java:70-77`, driven by
                // `TagEntry.expandTag`, `TagEntry.java:50-65`), rather than contributing the
                // entry's weight once and choosing an item internally.
                let mut valid_entries: Vec<(&LootPoolEntry, i32, Option<&Item>)> = Vec::new();

                for entry in pool.entries {
                    if entry
                        .conditions
                        .as_ref()
                        .is_none_or(|c| c.iter().all(|cond| cond.is_fulfilled(params)))
                    {
                        let weight = (entry.weight as f32 + entry.quality as f32 * params.luck)
                            .floor() as i32;
                        let weight = weight.max(0);

                        if let LootPoolEntryTypes::Tag(tag) = &entry.content
                            && tag.expand
                        {
                            for item in resolve_tag_items(tag.name) {
                                total_weight += weight;
                                valid_entries.push((entry, weight, Some(item)));
                            }
                        } else {
                            total_weight += weight;
                            valid_entries.push((entry, weight, None));
                        }
                    }
                }

                if total_weight == 0 || valid_entries.is_empty() {
                    continue;
                }

                let mut r = random.next_bounded_i32(total_weight);

                for (entry, weight, forced_item) in valid_entries {
                    r -= weight;
                    if r < 0 {
                        let loot = forced_item.map_or_else(
                            || entry.get_loot(params, random),
                            |item| {
                                let mut item_stacks = vec![ItemStack::new(1, item)];
                                if let Some(functions) = entry.functions {
                                    for function in functions {
                                        function.apply(&mut item_stacks, params);
                                    }
                                }
                                Some(item_stacks)
                            },
                        );
                        if let Some(mut loot) = loot {
                            // Vanilla decorates each selected entry with the pool's functions
                            // before the result consumer receives it (`LootPool.java:97-103`).
                            if let Some(functions) = pool.functions {
                                for function in functions {
                                    function.apply(&mut loot, params);
                                }
                            }
                            for stack in loot {
                                if stack.item_count > 0 {
                                    push_split_stack(stacks, stack);
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
    }
}

trait LootPoolEntryExt {
    fn get_loot(
        &self,
        params: &LootContextParameters,
        random: &mut RandomGenerator,
    ) -> Option<Vec<ItemStack>>;
}

trait LootFunctionExt {
    fn apply(&self, stacks: &mut Vec<ItemStack>, params: &LootContextParameters);
}

fn apply_bonus(
    stacks: &mut [ItemStack],
    enchantment_name: &str,
    formula: &str,
    parameters: Option<&LootFunctionBonusParameter>,
    params: &LootContextParameters,
) {
    let enchantment_level = params.tool.as_ref().map_or(0, |tool| {
        pumpkin_data::Enchantment::from_name(enchantment_name)
            .map_or(0, |enchantment| tool.get_enchantment_level(enchantment))
    });
    if enchantment_level > 0 {
        for stack in stacks {
            match formula {
                "minecraft:binomial_with_bonus_count" => {
                    if let Some(LootFunctionBonusParameter::Probability { extra, probability }) =
                        parameters
                    {
                        let n = enchantment_level + *extra;
                        let mut extra_items = 0;
                        for _ in 0..n {
                            if rand::rng().random::<f32>() < *probability {
                                extra_items += 1;
                            }
                        }
                        stack.item_count = stack.item_count.saturating_add(extra_items as u8);
                    }
                }
                "minecraft:uniform_bonus_count" => {
                    if let Some(LootFunctionBonusParameter::Multiplier { bonus_multiplier }) =
                        parameters
                    {
                        let extra =
                            rand::rng().random_range(0..=(enchantment_level * *bonus_multiplier));
                        stack.item_count = stack.item_count.saturating_add(extra as u8);
                    }
                }
                "minecraft:ore_drops" if enchantment_level > 0 => {
                    let multiplier = rand::rng().random_range(0..=(enchantment_level + 1));
                    if multiplier > 0 {
                        stack.item_count = stack.item_count.saturating_mul(multiplier as u8);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Implements `SetBookCoverFunction.run` and `apply` from
/// `net/minecraft/world/level/storage/loot/functions/SetBookCoverFunction.java:42-54`.
/// The raw title is retained because Pumpkin has no server-side text-filtering service;
/// pages and the component's other fields remain unchanged when their loot fields are absent.
fn apply_set_book_cover(
    stack: &mut ItemStack,
    title: Option<&str>,
    author: Option<&str>,
    generation: Option<i32>,
) {
    let original = stack
        .get_data_component::<WrittenBookContentImpl>()
        .cloned()
        .unwrap_or_else(|| WrittenBookContentImpl {
            title: String::new(),
            author: String::new(),
            pages: Vec::new(),
            generation: 0,
        });
    let updated = WrittenBookContentImpl {
        title: title.map_or(original.title.clone(), str::to_owned),
        author: author.map_or(original.author.clone(), str::to_owned),
        pages: original.pages,
        generation: generation.unwrap_or(original.generation),
    };

    if let Some(content) = stack.get_data_component_mut::<WrittenBookContentImpl>() {
        *content = updated;
    } else {
        stack
            .patch
            .push((DataComponent::WrittenBookContent, Some(updated.to_dyn())));
    }
}

/// Implements `SetFireworkExplosion.run` and `apply` from
/// `net/minecraft/world/level/storage/loot/functions/SetFireworkExplosionFunction.java:53-65`.
/// The vanilla default is the small-ball explosion with empty colors and both flags false
/// (`SetFireworkExplosionFunction.java:29`), matching the component representation here.
fn apply_set_firework_explosion(
    stack: &mut ItemStack,
    shape: Option<&str>,
    colors: Option<&[i32]>,
    fade_colors: Option<&[i32]>,
    trail: Option<bool>,
    twinkle: Option<bool>,
) {
    let original = stack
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
    let updated = FireworkExplosionImpl::new(
        shape
            .and_then(FireworkExplosionShape::from_name)
            .unwrap_or(original.shape),
        colors.map_or(original.colors.clone(), <[i32]>::to_vec),
        fade_colors.map_or(original.fade_colors.clone(), <[i32]>::to_vec),
        trail.unwrap_or(original.has_trail),
        twinkle.unwrap_or(original.has_twinkle),
    );

    if let Some(explosion) = stack.get_data_component_mut::<FireworkExplosionImpl>() {
        *explosion = updated;
    } else {
        stack
            .patch
            .push((DataComponent::FireworkExplosion, Some(updated.to_dyn())));
    }
}

/// Implements `SetEnchantmentsFunction.run` from
/// `net/minecraft/world/level/storage/loot/functions/SetEnchantmentsFunction.java:53-75`.
/// Books are transmuted to enchanted books (`SetEnchantmentsFunction.java:54-56`), which use
/// stored enchantments; all other items use the ordinary enchantments component. Levels are
/// rounded by `NumberProvider.getInt` (`NumberProvider.java:7-12`) and clamped to 0..255 as in
/// `SetEnchantmentsFunction.java:61-72`.
fn apply_set_enchantments(
    stack: &mut ItemStack,
    enchantments: &[(&str, LootFunctionNumberProvider)],
    add: bool,
) {
    if stack.item.id == Item::BOOK.id {
        // Vanilla `SetEnchantmentsFunction.run` uses `ItemStack.transmuteCopy` here
        // (`SetEnchantmentsFunction.java:53-56`; `ItemStack.java:599-608`).
        *stack = stack.transmute_copy(&Item::ENCHANTED_BOOK);
    }

    let stored = stack.item.id == Item::ENCHANTED_BOOK.id;
    for (name, provider) in enchantments {
        let Some(enchantment) = pumpkin_data::Enchantment::from_name(name) else {
            continue;
        };
        let level = provider.generate().round().clamp(0.0, 255.0) as i32;

        if stored {
            if let Some(data) = stack.get_data_component_mut::<StoredEnchantmentsImpl>() {
                set_enchantment_level(&mut data.enchantment, enchantment, level, add);
            } else {
                stack.patch.push((
                    DataComponent::StoredEnchantments,
                    Some(
                        StoredEnchantmentsImpl {
                            enchantment: std::borrow::Cow::Owned(vec![(enchantment, level)]),
                        }
                        .to_dyn(),
                    ),
                ));
            }
        } else if let Some(data) =
            stack.get_data_component_mut::<pumpkin_data::data_component_impl::EnchantmentsImpl>()
        {
            set_enchantment_level(&mut data.enchantment, enchantment, level, add);
        } else {
            stack.patch.push((
                DataComponent::Enchantments,
                Some(
                    pumpkin_data::data_component_impl::EnchantmentsImpl {
                        enchantment: std::borrow::Cow::Owned(vec![(enchantment, level)]),
                    }
                    .to_dyn(),
                ),
            ));
        }
    }
}

/// `SetComponentsFunction.run` (`SetComponentsFunction.java:31-34`): applies a component patch.
fn apply_set_components(stack: &mut ItemStack, components: &[(&str, &str)]) {
    for (name, raw_value) in components {
        let component = DataComponent::try_from_name(name);
        let value = serde_json::from_str(raw_value)
            .ok()
            .map(|value| json_value_to_nbt(&value));
        let (Some(component), Some(value)) = (component, value) else {
            tracing::warn!("Unknown component {name} in a set_components loot function");
            continue;
        };
        let Some(value) = pumpkin_data::data_component_impl::read_data(component, &value) else {
            tracing::warn!("Invalid value for component {name} in a set_components loot function");
            continue;
        };
        stack.patch.retain(|(existing, _)| *existing != component);
        stack.patch.push((component, Some(value)));
    }
}

fn set_enchantment_level(
    levels: &mut std::borrow::Cow<'static, [(&'static pumpkin_data::Enchantment, i32)]>,
    enchantment: &'static pumpkin_data::Enchantment,
    level: i32,
    add: bool,
) {
    if let Some((_, current)) = levels
        .to_mut()
        .iter_mut()
        .find(|(existing, _)| *existing == enchantment)
    {
        *current = if add {
            (*current + level).clamp(0, 255)
        } else {
            level
        };
    } else {
        levels.to_mut().push((enchantment, level));
    }
}

/// Implements `SetFireworksFunction.run` and `apply` from
/// `net/minecraft/world/level/storage/loot/functions/SetFireworksFunction.java:39-49`.
/// Its default component is `new Fireworks(0, List.of())` from line 26; list behavior follows
/// `ListOperation.java:35-39,55-62,77-91,108-110,132-153`.
fn apply_set_fireworks(
    stack: &mut ItemStack,
    explosions: Option<&LootFireworkExplosionOperation>,
    flight_duration: Option<u8>,
) {
    let original = stack
        .get_data_component::<FireworksImpl>()
        .cloned()
        .unwrap_or_else(|| FireworksImpl::new(0, Vec::new()));
    let explosions = explosions.map_or_else(
        || original.explosions.clone(),
        |operation| {
            let values = operation
                .values
                .iter()
                .map(|value| {
                    FireworkExplosionImpl::new(
                        FireworkExplosionShape::from_name(value.shape)
                            .unwrap_or(FireworkExplosionShape::SmallBall),
                        value.colors.to_vec(),
                        value.fade_colors.to_vec(),
                        value.has_trail,
                        value.has_twinkle,
                    )
                })
                .collect::<Vec<_>>();
            operation
                .operation
                .apply(&original.explosions, &values, 256)
        },
    );
    let updated = FireworksImpl::new(
        flight_duration.map_or(original.flight_duration, i32::from),
        explosions,
    );

    if let Some(fireworks) = stack.get_data_component_mut::<FireworksImpl>() {
        *fireworks = updated;
    } else {
        stack
            .patch
            .push((DataComponent::Fireworks, Some(updated.to_dyn())));
    }
}

/// Implements `SetNameFunction.run` plus the `Target.component()` mapping from
/// `net/minecraft/world/level/storage/loot/functions/SetNameFunction.java:91-94,106-128`.
/// The name arrives exactly as codegen captured it: text-component JSON or a plain
/// string. Vanilla's optional entity-resolution half (`createResolver`,
/// `SetNameFunction.java:69-88`) needs a command source stack the headless loot
/// context does not carry, and no shipped loot table passes `entity`.
fn apply_set_name(stack: &mut ItemStack, raw_name: &str, target: LootNameTarget) {
    match target {
        LootNameTarget::CustomName => {
            let name = serde_json::from_str::<TextComponent>(raw_name)
                .unwrap_or_else(|_| TextComponent::text(raw_name.to_string()));
            if let Some(component) = stack.get_data_component_mut::<CustomNameImpl>() {
                component.name = name;
            } else {
                stack.patch.push((
                    DataComponent::CustomName,
                    Some(Box::new(CustomNameImpl { name }).to_dyn()),
                ));
            }
        }
        LootNameTarget::ItemName => {
            // Mirrors what `ItemNameImpl.read_data` accepts: a translate key, a literal
            // text key, or a bare string (see `ItemNameImpl` in
            // `crates/pumpkin-data/src/data_component_impl/basic.rs`).
            let name = match serde_json::from_str::<serde_json::Value>(raw_name) {
                Ok(serde_json::Value::Object(map)) => map
                    .get("translate")
                    .or_else(|| map.get("text"))
                    .and_then(serde_json::Value::as_str)
                    .map_or_else(|| raw_name.to_string(), ToString::to_string),
                Ok(serde_json::Value::String(value)) => value,
                _ => raw_name.to_string(),
            };
            let name = std::borrow::Cow::Owned(name);
            if let Some(component) = stack.get_data_component_mut::<ItemNameImpl>() {
                component.name = name;
            } else {
                stack.patch.push((
                    DataComponent::ItemName,
                    Some(Box::new(ItemNameImpl { name }).to_dyn()),
                ));
            }
        }
    }
}

impl LootFunctionExt for LootFunction {
    #[allow(clippy::too_many_lines)]
    fn apply(&self, stacks: &mut Vec<ItemStack>, params: &LootContextParameters) {
        if let Some(conditions) = self.conditions
            && !conditions.iter().all(|cond| cond.is_fulfilled(params))
        {
            return;
        }

        match &self.content {
            // `DiscardItem.run` (`DiscardItem.java:23-25`) returns `ItemStack.EMPTY`; clearing
            // the vector is the equivalent for this evaluator's multi-stack representation.
            LootFunctionTypes::DiscardItem => stacks.clear(),
            LootFunctionTypes::SetCount { count, add } => {
                for stack in stacks {
                    if *add {
                        stack.item_count += count.generate().round() as u8;
                    } else {
                        stack.item_count = count.generate().round() as u8;
                    }
                }
            }
            // `SetItemDamageFunction.run` (`SetItemDamageFunction.java:46-56`) computes a
            // remaining-durability fraction, then floors it into the item's damage component.
            LootFunctionTypes::SetItemDamage { damage, add } => {
                for stack in stacks {
                    let Some(max_damage) = stack.get_max_damage() else {
                        tracing::warn!("Couldn't set damage of loot item");
                        continue;
                    };
                    let base = if *add {
                        1.0 - stack.get_damage() as f32 / max_damage as f32
                    } else {
                        0.0
                    };
                    let remaining = 1.0 - (damage.generate() + base).clamp(0.0, 1.0);
                    stack.set_damage((remaining * max_damage as f32).floor() as i32);
                }
            }
            // `SetContainerLootTable.run` (`SetContainerLootTable.java:50-57`) stores the
            // table key and seed and leaves empty stacks unchanged.
            LootFunctionTypes::SetContainerLootTable { name, seed } => {
                for stack in stacks {
                    if stack.is_empty() {
                        continue;
                    }
                    if let Some(loot) = stack.get_data_component_mut::<ContainerLootImpl>() {
                        (*name).clone_into(&mut loot.loot_table);
                        loot.seed = *seed;
                    } else {
                        stack.patch.push((
                            DataComponent::ContainerLoot,
                            Some(Box::new(ContainerLootImpl {
                                loot_table: (*name).to_owned(),
                                seed: *seed,
                            })),
                        ));
                    }
                }
            }
            LootFunctionTypes::SetEnchantments { enchantments, add } => {
                for stack in stacks {
                    apply_set_enchantments(stack, enchantments, *add);
                }
            }
            LootFunctionTypes::SetComponents { components } => {
                for stack in stacks.iter_mut() {
                    apply_set_components(stack, components);
                }
            }
            LootFunctionTypes::LimitCount { min, max } => {
                if let Some(min) = min.map(|min| min.round() as u8) {
                    for stack in stacks.iter_mut() {
                        if stack.item_count < min {
                            stack.item_count = min;
                        }
                    }
                }

                if let Some(max) = max.map(|max| max.round() as u8) {
                    for stack in stacks.iter_mut() {
                        if stack.item_count > max {
                            stack.item_count = max;
                        }
                    }
                }
            }
            LootFunctionTypes::ExplosionDecay => {
                if let Some(radius) = params.explosion_radius {
                    let survival_chance = 1.0 / radius;
                    for stack in stacks.iter_mut() {
                        let mut survived = 0;
                        for _ in 0..stack.item_count {
                            if rand::rng().random::<f32>() <= survival_chance {
                                survived += 1;
                            }
                        }
                        stack.item_count = survived;
                    }
                    // Remove empty stacks
                    stacks.retain(|stack| stack.item_count > 0);
                }
            }
            LootFunctionTypes::ApplyBonus {
                enchantment,
                formula,
                parameters,
            } => {
                apply_bonus(stacks, enchantment, formula, parameters.as_ref(), params);
            }
            LootFunctionTypes::EnchantedCountIncrease {
                enchantment,
                count,
                limit,
            } => {
                let level = params.tool.as_ref().map_or(0.0, |tool| {
                    pumpkin_data::Enchantment::from_name(enchantment)
                        .map_or(0.0, |enc| tool.get_enchantment_level(enc) as f32)
                });
                let mut additional = (count.generate() * level).round() as u32;
                if let Some(lim) = limit {
                    let lim_u32 = lim.round() as u32;
                    if additional > lim_u32 {
                        additional = lim_u32;
                    }
                }
                for stack in stacks {
                    stack.item_count = stack.item_count.saturating_add(additional as u8);
                }
            }
            LootFunctionTypes::CopyComponents { source, include } => {
                if *source == "block_entity" {
                    // `CopyComponentsFunction.run` applies the collected components that pass the
                    // include filter to the stack, replacing a component of the same type
                    // (`CopyComponentsFunction.java:77-96`; `ItemStack.applyComponents`).
                    for stack in stacks {
                        for (component, data) in &params.block_entity_components {
                            if !include.contains(&component.to_name()) {
                                continue;
                            }
                            stack.patch.retain(|(id, _)| id != component);
                            stack.patch.push((*component, data.clone()));
                        }
                    }
                } else {
                    tracing::warn!(
                        "CopyComponents not supported from source: {} for {:?}",
                        source,
                        include
                    );
                }
            }
            LootFunctionTypes::CopyState {
                block: _,
                properties,
            } => {
                if let Some(state) = params.block_state
                    && let Some(props_data) =
                        Block::properties(Block::from_state_id(state.id), state.id)
                {
                    let actual_props = props_data.to_props();
                    let mut properties_to_copy = std::collections::BTreeMap::new();
                    for &prop_name in *properties {
                        if let Some((_, value)) = actual_props.iter().find(|(k, _)| k == &prop_name)
                        {
                            properties_to_copy.insert(prop_name.to_string(), value.to_string());
                        }
                    }
                    if !properties_to_copy.is_empty() {
                        for stack in stacks.iter_mut() {
                            if let Some(block_state_comp) = stack.get_data_component_mut::<pumpkin_data::data_component_impl::BlockStateImpl>() {
                                    let mut props = block_state_comp.properties.to_mut().clone();
                                    for (k, v) in &properties_to_copy {
                                        if let Some(pos) = props.iter().position(|(pk, _)| pk.as_ref() == k) {
                                            props[pos].1 = std::borrow::Cow::Owned(v.clone());
                                        } else {
                                            props.push((std::borrow::Cow::Owned(k.clone()), std::borrow::Cow::Owned(v.clone())));
                                        }
                                    }
                                    block_state_comp.properties = std::borrow::Cow::Owned(props);
                                } else {
                                    let properties: Vec<(std::borrow::Cow<'static, str>, std::borrow::Cow<'static, str>)> = properties_to_copy
                                        .iter()
                                        .map(|(k, v)| (std::borrow::Cow::Owned(k.clone()), std::borrow::Cow::Owned(v.clone())))
                                        .collect();
                                    stack.patch.push((
                                        pumpkin_data::data_component::DataComponent::BlockState,
                                        Some(Box::new(pumpkin_data::data_component_impl::BlockStateImpl {
                                            properties: std::borrow::Cow::Owned(properties),
                                        })),
                                    ));
                                }
                        }
                    }
                }
            }
            LootFunctionTypes::SetOminousBottleAmplifier => {
                let amplifier = rand::random_range(0..5); // Random 0 to 4
                for stack in stacks.iter_mut() {
                    if let Some(amplifier_comp) = stack.get_data_component_mut::<pumpkin_data::data_component_impl::OminousBottleAmplifierImpl>() {
                        amplifier_comp.amplifier = amplifier;
                    } else {
                        stack.patch.push((
                            pumpkin_data::data_component::DataComponent::OminousBottleAmplifier,
                            Some(Box::new(pumpkin_data::data_component_impl::OminousBottleAmplifierImpl {
                                amplifier,
                            })),
                        ));
                    }
                }
            }
            LootFunctionTypes::SetPotion { id } => {
                let name = id.strip_prefix("minecraft:").unwrap_or(id);
                if let Some(potion) = pumpkin_data::potion::Potion::from_name(name) {
                    let potion_id = Some(potion.id as i32);
                    for stack in stacks.iter_mut() {
                        if let Some(potion_contents) = stack.get_data_component_mut::<pumpkin_data::data_component_impl::PotionContentsImpl>() {
                            potion_contents.potion_id = potion_id;
                        } else {
                            stack.patch.push((
                                pumpkin_data::data_component::DataComponent::PotionContents,
                                Some(Box::new(pumpkin_data::data_component_impl::PotionContentsImpl {
                                    potion_id,
                                    custom_color: None,
                                    custom_effects: Vec::new(),
                                    custom_name: None,
                                })),
                            ));
                        }
                    }
                }
            }
            LootFunctionTypes::FurnaceSmelt => {
                for stack in stacks.iter_mut() {
                    for recipe_type in pumpkin_data::recipes::RECIPES_COOKING {
                        if let pumpkin_data::recipes::CookingRecipeType::Smelting(recipe) =
                            recipe_type
                            && recipe.ingredient.match_item(stack.item)
                        {
                            let result_key = recipe
                                .result
                                .id
                                .strip_prefix("minecraft:")
                                .unwrap_or(recipe.result.id);
                            if let Some(smelted_item) = Item::from_registry_key(result_key) {
                                stack.item = smelted_item;
                            }
                            break;
                        }
                    }
                }
            }
            LootFunctionTypes::SetBookCover {
                title,
                author,
                generation,
            } => {
                for stack in stacks {
                    apply_set_book_cover(stack, *title, *author, *generation);
                }
            }
            LootFunctionTypes::SetFireworkExplosion {
                shape,
                colors,
                fade_colors,
                trail,
                twinkle,
            } => {
                for stack in stacks {
                    apply_set_firework_explosion(
                        stack,
                        *shape,
                        *colors,
                        *fade_colors,
                        *trail,
                        *twinkle,
                    );
                }
            }
            LootFunctionTypes::SetItem { item } => {
                if let Some(item) = Item::from_registry_key(item) {
                    for stack in stacks {
                        // Vanilla `SetItemFunction.run` returns `transmuteCopy` here
                        // (`SetItemFunction.java:28-31`; `ItemStack.java:599-608`).
                        *stack = stack.transmute_copy(item);
                    }
                }
            }
            LootFunctionTypes::SetFireworks {
                explosions,
                flight_duration,
            } => {
                for stack in stacks {
                    apply_set_fireworks(stack, explosions.as_ref(), *flight_duration);
                }
            }
            LootFunctionTypes::SetName { name, target } => {
                for stack in stacks {
                    apply_set_name(stack, name, *target);
                }
            }
            // `SetContainerContents.run`
            // (`net/minecraft/world/level/storage/loot/functions/SetContainerContents.java:47-56`):
            // expand every entry through the regular pool-entry machinery, split oversized
            // stacks with the table splitter (`LootTable.createStackSplitter`), and store
            // them slot-indexed in the container component; empty stacks are untouched
            // (:48-50).
            LootFunctionTypes::SetContainerContents { entries } => {
                for stack in stacks.iter_mut() {
                    if stack.is_empty() {
                        continue;
                    }
                    let mut contents: Vec<ItemStack> = Vec::new();
                    let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
                    for entry in *entries {
                        if let Some(loot) = entry.get_loot(params, &mut random) {
                            for item_stack in loot {
                                if item_stack.item_count > 0 {
                                    push_split_stack(&mut contents, item_stack);
                                }
                            }
                        }
                    }
                    let items: Vec<(u8, ItemStack)> = contents
                        .into_iter()
                        .enumerate()
                        .map(|(slot, item_stack)| (slot as u8, item_stack))
                        .collect();
                    if let Some(container) = stack.get_data_component_mut::<ContainerImpl>() {
                        container.items = items;
                    } else {
                        stack.patch.push((
                            DataComponent::Container,
                            Some(Box::new(ContainerImpl { items }).to_dyn()),
                        ));
                    }
                }
            }
        }
    }
}

impl LootPoolEntryExt for LootPoolEntry {
    fn get_loot(
        &self,
        params: &LootContextParameters,
        random: &mut RandomGenerator,
    ) -> Option<Vec<ItemStack>> {
        if let Some(conditions) = self.conditions
            && !conditions.iter().all(|cond| cond.is_fulfilled(params))
        {
            return None;
        }

        let mut stacks = self.content.get_stacks(params, random);

        if let Some(functions) = self.functions {
            for function in functions {
                function.apply(&mut stacks, params);
            }
        }

        Some(stacks)
    }
}

trait LootPoolEntryTypesExt {
    fn get_stacks(
        &self,
        params: &LootContextParameters,
        random: &mut RandomGenerator,
    ) -> Vec<ItemStack>;
}

impl LootPoolEntryTypesExt for LootPoolEntryTypes {
    fn get_stacks(
        &self,
        params: &LootContextParameters,
        random: &mut RandomGenerator,
    ) -> Vec<ItemStack> {
        match self {
            // `DecoratedPotBlock.getDrops` (`DecoratedPotBlock.java:181-188`) supplies
            // the four stored decorations for the cracked-pot `sherds` dynamic drop.
            Self::Dynamic(entry) if entry.name == "minecraft:sherds" => params
                .block_entity
                .as_ref()
                .and_then(|block_entity| {
                    block_entity
                        .as_any()
                        .downcast_ref::<DecoratedPotBlockEntity>()
                })
                .and_then(DecoratedPotBlockEntity::decorations)
                .map_or_else(Vec::new, |decorations| {
                    decorations
                        .iter()
                        .filter_map(|decoration| {
                            Item::from_registry_key(
                                decoration.strip_prefix("minecraft:").unwrap_or(decoration),
                            )
                        })
                        .map(|item| ItemStack::new(1, item))
                        .collect()
                }),
            // An empty pool and an unhandled dynamic drop both yield nothing.
            Self::Empty | Self::Dynamic(_) => Vec::new(),
            Self::LootTable(entry) => {
                let key = entry
                    .value
                    .strip_prefix("minecraft:")
                    .unwrap_or(entry.value);
                // Only equipment tables are resolved from the full model: the per-color sheep
                // tables hang on `minecraft:sheep/color` predicates that the generated data
                // does not carry, so every sheep would drop white wool.
                if let Some(table) = pumpkin_data::loot_table::get_loot_table(key)
                    && table.r#type == LootTableType::Equipment
                {
                    let mut stacks = Vec::new();
                    roll_table(table, params, random, &mut stacks);
                    return stacks;
                }
                pumpkin_data::loot_table::get_chest_loot_table(&format!("minecraft:{key}"))
                    .map_or_else(Vec::new, |chest_table| {
                        // We don't have a seed here, but we can generate a random one.
                        let seed: i64 = rand::random();
                        generate_chest_loot(chest_table, seed)
                    })
            }
            Self::InlineLootTable(table) => {
                let mut stacks = Vec::new();
                roll_table(table, params, random, &mut stacks);
                stacks
            }
            Self::Item(item_entry) => {
                let key = item_entry
                    .name
                    .strip_prefix("minecraft:")
                    .unwrap_or(item_entry.name);
                Item::from_registry_key(key)
                    .map_or_else(Vec::new, |item| vec![ItemStack::new(1, item)])
            }
            Self::Tag(tag) => {
                let items = resolve_tag_items(tag.name);
                if items.is_empty() {
                    return Vec::new();
                }

                // `TagEntry.createItemStack` (`TagEntry.java:46-48`) yields one stack for every
                // member when the entry is evaluated inside a nested sequence, group, or
                // alternative. Pool-level `TagEntry.expandTag` fan-out remains in
                // `LootTableExt::get_loot` (`TagEntry.java:50-65`).
                items
                    .into_iter()
                    .map(|item| ItemStack::new(1, item))
                    .collect()
            }
            Self::Alternatives(alternative_entry) => {
                for entry in alternative_entry.children {
                    if let Some(loot) = entry.get_loot(params, random) {
                        return loot;
                    }
                }
                Vec::new()
            }
            Self::Sequence(sequence_entry) => {
                let mut stacks = Vec::new();
                for entry in sequence_entry.children {
                    if entry
                        .conditions
                        .as_ref()
                        .is_some_and(|c| !c.iter().all(|cond| cond.is_fulfilled(params)))
                    {
                        break;
                    }

                    match entry.get_loot(params, random) {
                        Some(loot) => stacks.extend(loot),
                        // get_loot returning None also signals failure — stop.
                        None => break,
                    }
                }
                stacks
            }

            Self::Group(group_entry) => {
                let mut stacks = Vec::new();
                for entry in group_entry.children {
                    if let Some(loot) = entry.get_loot(params, random) {
                        stacks.extend(loot);
                    }
                }
                stacks
            }
        }
    }
}

trait LootConditionExt {
    fn is_fulfilled(&self, params: &LootContextParameters) -> bool;
}

fn compare_entity_type(expected_type: &str, actual: &EntityType) -> bool {
    let expected = expected_type
        .strip_prefix("minecraft:")
        .unwrap_or(expected_type);
    let actual = actual
        .resource_name
        .strip_prefix("minecraft:")
        .unwrap_or(actual.resource_name);
    expected == actual
}

fn check_block_state_property(state: &BlockState, properties: &[(&str, &str)]) -> bool {
    let block_actual_properties = match Block::properties(Block::from_state_id(state.id), state.id)
    {
        Some(props_data) => props_data.to_props(), // Assuming to_props() returns HashMap<String, String>
        None => {
            return properties.is_empty();
        }
    };

    properties.iter().all(|(expected_key, expected_value)| {
        block_actual_properties
            .iter()
            .find(|(actual_key, _)| actual_key == expected_key)
            .is_some_and(|(_, actual_value_string)| actual_value_string == expected_value)
    })
}

fn check_damage_source_properties(
    params: &LootContextParameters,
    expected_source_type: Option<&str>,
    expected_direct_type: Option<&str>,
) -> bool {
    if params.damage_type.is_none() {
        return false;
    }
    if let Some(expected) = expected_source_type {
        if let Some(actual) = params.killer_entity {
            if !compare_entity_type(expected, actual) {
                return false;
            }
        } else {
            return false;
        }
    }
    if let Some(expected) = expected_direct_type {
        if let Some(actual) = params.direct_killer_entity {
            if !compare_entity_type(expected, actual) {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

impl LootConditionExt for LootCondition {
    #[allow(clippy::too_many_lines)]
    fn is_fulfilled(&self, params: &LootContextParameters) -> bool {
        match self {
            Self::SurvivesExplosion => {
                if let Some(radius) = params.explosion_radius {
                    return rand::rng().random::<f32>() <= 1.0 / radius;
                }
                true
            }
            Self::RandomChance { chance } => rand::rng().random::<f32>() < *chance,
            Self::EntityProperties {
                entity,
                expected_type,
                is_on_fire,
                mainhand_enchantment_tag,
            } => {
                // Mirrors vanilla `EntityTarget` resolution from `LootContext.java:148-186`.
                let target = match *entity {
                    "this" => params.this_entity,
                    "attacker" | "killer" | "attacking_player" => params.killer_entity,
                    "direct_attacker" | "direct_killer" => params.direct_killer_entity,
                    _ => None,
                };
                if let Some(target) = target {
                    if let Some(expected) = expected_type
                        && !compare_entity_type(expected, target)
                    {
                        return false;
                    }
                    // Mirrors vanilla `EntityFlagsPredicate.isOnFire` check.
                    if let Some(expected_fire) = is_on_fire {
                        let actual_fire = params.is_on_fire.unwrap_or(false);
                        if actual_fire != *expected_fire {
                            return false;
                        }
                    }
                    // Mirrors vanilla enchantment tag lookup for smelts_loot.
                    if let Some(tag_name) = mainhand_enchantment_tag {
                        let tag = tag_name.strip_prefix('#').unwrap_or(tag_name);
                        let has_enchant = params.tool.as_ref().is_some_and(|tool| {
                            pumpkin_data::tag::get_tag_ids(
                                pumpkin_data::tag::RegistryKey::Enchantment,
                                tag,
                            )
                            .is_some_and(|tag_ids| {
                                tag_ids.iter().any(|&ench_id| {
                                    pumpkin_data::Enchantment::from_id(ench_id as u8)
                                        .is_some_and(|enc| tool.get_enchantment_level(enc) > 0)
                                })
                            })
                        });
                        if !has_enchant {
                            return false;
                        }
                    }
                    true
                } else {
                    false
                }
            }
            Self::KilledByPlayer => params.killed_by_player.unwrap_or(false),
            Self::BlockStateProperty {
                block: _,
                properties,
            } => {
                if let Some(state) = &params.block_state {
                    return check_block_state_property(state, properties);
                }
                false
            }
            Self::Inverted(term) => !term.is_fulfilled(params),
            Self::AnyOf(terms) => terms.iter().any(|cond| cond.is_fulfilled(params)),
            Self::AllOf(terms) => terms.iter().all(|cond| cond.is_fulfilled(params)),
            Self::RandomChanceWithEnchantedBonus {
                enchantment,
                chances,
            } => chances.as_ref().is_some_and(|chances| {
                let level = params.tool.as_ref().map_or(0, |tool| {
                    pumpkin_data::Enchantment::from_name(enchantment)
                        .map_or(0, |enc| tool.get_enchantment_level(enc) as usize)
                });
                let chance = chances.get(level).unwrap_or(chances.last().unwrap_or(&0.0));
                rand::rng().random::<f32>() < *chance
            }),
            Self::TableBonus {
                enchantment,
                chances,
            } => {
                let level = params.tool.as_ref().map_or(0, |tool| {
                    pumpkin_data::Enchantment::from_name(enchantment)
                        .map_or(0, |enc| tool.get_enchantment_level(enc) as usize)
                });
                let chance = chances.get(level).unwrap_or(chances.last().unwrap_or(&0.0));
                rand::rng().random::<f32>() < *chance
            }
            Self::TimeCheck { range, period } => {
                let mut time = params.world_time;
                if let Some(period) = period {
                    time %= period;
                }
                let (min, max) = range;
                let val = time as f32;
                min.is_none_or(|min| val >= min) && max.is_none_or(|max| val <= max)
            }
            Self::ValueCheck { value, range } => {
                let mut rng = Xoroshiro::from_seed(get_seed());
                let val = value.get(&mut rng);
                let (min, max) = range;
                min.is_none_or(|min| val >= min) && max.is_none_or(|max| val <= max)
            }
            Self::DamageSourceProperties {
                expected_source_type,
                expected_direct_type,
            } => {
                check_damage_source_properties(params, *expected_source_type, *expected_direct_type)
            }
            Self::WeatherCheck {
                raining,
                thundering,
            } => {
                let r_match = raining.is_none_or(|r| params.is_raining.unwrap_or(false) == r);
                let t_match = thundering.is_none_or(|t| params.is_thundering.unwrap_or(false) == t);
                r_match && t_match
            }
            Self::MatchTool { items } => params.tool.as_ref().is_some_and(|tool| {
                items.as_ref().map_or_else(
                    || {
                        pumpkin_data::Enchantment::from_name("minecraft:silk_touch")
                            .is_some_and(|silk_touch| tool.get_enchantment_level(silk_touch) > 0)
                    },
                    |items| {
                        items.iter().any(|&item_name| {
                            let expected =
                                item_name.strip_prefix("minecraft:").unwrap_or(item_name);
                            let actual = tool
                                .item
                                .registry_key
                                .strip_prefix("minecraft:")
                                .unwrap_or(tool.item.registry_key);
                            expected == actual
                        })
                    },
                )
            }),
            Self::LocationCheck { expected_biome, .. } => expected_biome.is_none(),
            Self::EntityScores { entity } => {
                tracing::warn!("EntityScores check not supported for entity: {}", entity);
                false
            }
            Self::Reference { name } => {
                tracing::warn!("Loot condition reference not supported: {}", name);
                false
            }
            Self::EnchantmentActiveCheck { active } => {
                params.tool.as_ref().map_or(!*active, |tool| {
                    let has_enchantments = tool
                        .get_data_component::<pumpkin_data::data_component_impl::EnchantmentsImpl>()
                        .is_some_and(|e| !e.enchantment.is_empty());
                    has_enchantments == *active
                })
            }
        }
    }
}

trait LootFunctionNumberProviderExt {
    fn generate(&self) -> f32;
}

impl LootFunctionNumberProviderExt for LootFunctionNumberProvider {
    fn generate(&self) -> f32 {
        match self {
            Self::Constant { value } => *value,
            Self::Uniform { min, max } => rand::random::<f32>() * (max - min) + min,
            Self::Binomial { n, p } => (0..n.floor() as u32).fold(0.0, |c, _| {
                if rand::rng().random_bool(f64::from(*p)) {
                    c + 1.0
                } else {
                    c
                }
            }),
        }
    }
}

/// Vanilla `EnchantRandomlyFunction.run` + `enchantItem`
/// (`net/minecraft/world/level/storage/loot/functions/EnchantRandomlyFunction.java:71-102`):
/// resolves the function's candidate enchantments (a `#`-prefixed tag key expands
/// to its members; an empty list is vanilla's absent-`options` default of every
/// registered enchantment), drops candidates incompatible with the target item,
/// picks one uniformly (`Util.getRandomSafe`, :80) and rolls a level with
/// `Mth.nextInt(random, getMinLevel(), getMaxLevel())` (:91) - every enchantment's
/// minimum level is 1.
///
/// Books bypass the compatibility filter and are transmuted to enchanted books
/// carrying a stored-enchantments component (:73,92-94). The
/// `include_additional_cost_component` half of `enchantItem` (:97-99) only fires
/// for villager-trade loot contexts that allow the additional-cost parameter and
/// has no chest-loot analogue here.
pub(crate) fn apply_enchant_randomly(
    stack: &mut ItemStack,
    options: &[&'static str],
    rng: &mut Xoroshiro,
) {
    let mut candidates: Vec<&'static pumpkin_data::Enchantment> = options
        .iter()
        .flat_map(|option| {
            option.strip_prefix('#').map_or_else(
                || {
                    pumpkin_data::Enchantment::from_name(option)
                        .into_iter()
                        .collect::<Vec<_>>()
                },
                |tag_key| {
                    pumpkin_data::tag::get_tag_ids(
                        pumpkin_data::tag::RegistryKey::Enchantment,
                        tag_key,
                    )
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|id| pumpkin_data::Enchantment::from_id(u8::try_from(*id).ok()?))
                    .collect::<Vec<_>>()
                },
            )
        })
        .collect();

    // `shouldCheckCompatibility = !targetIsBook && this.onlyCompatible`
    // (:73-74); no shipped chest table disables `only_compatible`.
    if stack.item.id != Item::BOOK.id {
        let item = stack.item;
        candidates.retain(|enchantment| enchantment.can_enchant(item));
    }

    let Some(enchantment) = candidates.get(rng.next_bounded_i32(candidates.len() as i32) as usize)
    else {
        tracing::warn!(
            "Couldn't find a compatible enchantment for {}",
            stack.item.registry_key
        );
        return;
    };
    let level = rng.next_bounded_i32(enchantment.max_level) + 1;

    if stack.item.id == Item::BOOK.id {
        // Vanilla `itemStack.enchant` on a book writes the stored-enchantments
        // component of an enchanted book (:92-96).
        *stack = ItemStack::new_with_component(
            stack.item_count,
            &Item::ENCHANTED_BOOK,
            vec![(
                DataComponent::StoredEnchantments,
                Some(Box::new(StoredEnchantmentsImpl {
                    enchantment: std::borrow::Cow::Owned(vec![(*enchantment, level)]),
                }) as Box<dyn DataComponentImpl>),
            )],
        );
    } else {
        stack.enchant(enchantment, level);
    }
}

/// Generates a list of items from a `ChestLootTable` using a deterministic seed.
#[must_use]
pub fn generate_chest_loot(
    table: &pumpkin_util::loot_table::ChestLootTable,
    seed: i64,
) -> Vec<ItemStack> {
    use pumpkin_util::random::RandomImpl;

    let mut rng = Xoroshiro::from_seed(seed as u64);
    let mut items_to_place: Vec<ItemStack> = Vec::new();

    for pool in table.pools {
        let range = pool.max_rolls - pool.min_rolls;
        let rolls = pool.min_rolls
            + if range > 0 {
                rng.next_bounded_i32(range + 1)
            } else {
                0
            };

        for _ in 0..rolls {
            let entry_weight: i32 = pool.entries.iter().map(|e| e.weight).sum();
            let total_weight = entry_weight + pool.empty_weight;
            if total_weight == 0 {
                continue;
            }

            let mut pick = rng.next_bounded_i32(total_weight);

            // Subtract empty weight first (if the pick lands here, it yields nothing).
            pick -= pool.empty_weight;
            if pick < 0 {
                continue;
            }

            for entry in pool.entries {
                pick -= entry.weight;
                if pick < 0 {
                    let count_range = entry.max_count - entry.min_count;
                    let count = entry.min_count
                        + if count_range > 0 {
                            rng.next_bounded_i32(count_range + 1)
                        } else {
                            0
                        };

                    // Strip "minecraft:" prefix because from_registry_key uses short keys.
                    let item_key = entry.item.strip_prefix("minecraft:").unwrap_or(entry.item);

                    if let Some(item) = Item::from_registry_key(item_key) {
                        let mut stack = ItemStack::new(count as u8, item);
                        if let Some(options) = entry.enchant_randomly {
                            apply_enchant_randomly(&mut stack, options, &mut rng);
                        }
                        items_to_place.push(stack);
                    }
                    break;
                }
            }
        }
    }

    items_to_place
}

fn check_dynamic_condition(
    cond: &DynamicLootCondition,
    has_silk_touch: bool,
    has_shears: bool,
    fortune_level: i32,
    params: &LootContextParameters,
    rng: &mut Xoroshiro,
) -> bool {
    match cond {
        DynamicLootCondition::None => true,
        DynamicLootCondition::SilkTouch => has_silk_touch,
        DynamicLootCondition::NoSilkTouch => !has_silk_touch,
        DynamicLootCondition::Shears => has_shears,
        DynamicLootCondition::SilkTouchOrShears => has_silk_touch || has_shears,
        DynamicLootCondition::NoSilkTouchOrShears => !has_silk_touch && !has_shears,
        DynamicLootCondition::KilledByPlayer => params.killed_by_player.unwrap_or(false),
        DynamicLootCondition::SurvivesExplosion => params
            .explosion_radius
            .is_none_or(|radius| rng.next_f32() <= 1.0 / radius),
        DynamicLootCondition::RandomChance { chance } => rng.next_f32() < *chance,
        DynamicLootCondition::RandomChanceWithEnchantedBonus {
            unenchanted_chance,
            enchanted_chance_base,
            enchanted_chance_per_level_above_first,
        } => {
            let chance = if fortune_level > 0 {
                enchanted_chance_base
                    + enchanted_chance_per_level_above_first * (fortune_level - 1) as f32
            } else {
                *unenchanted_chance
            };
            rng.next_f32() < chance
        }
        DynamicLootCondition::TableBonus { chances } => {
            let index = (fortune_level.max(0) as usize).min(chances.len().saturating_sub(1));
            chances
                .get(index)
                .is_some_and(|chance| rng.next_f32() < *chance)
        }
        DynamicLootCondition::AllOf(conditions) => conditions.iter().all(|c| {
            check_dynamic_condition(c, has_silk_touch, has_shears, fortune_level, params, rng)
        }),
        DynamicLootCondition::AnyOf(conditions) => conditions.iter().any(|c| {
            check_dynamic_condition(c, has_silk_touch, has_shears, fortune_level, params, rng)
        }),
        DynamicLootCondition::Inverted(cond) => {
            !check_dynamic_condition(cond, has_silk_touch, has_shears, fortune_level, params, rng)
        }
        DynamicLootCondition::EntityOnFire => params.is_on_fire.unwrap_or(false),
        DynamicLootCondition::WeatherCheck {
            raining,
            thundering,
        } => {
            if let Some(r) = raining
                && params.is_raining != Some(*r)
            {
                return false;
            }
            if let Some(t) = thundering
                && params.is_thundering != Some(*t)
            {
                return false;
            }
            true
        }
    }
}

fn apply_bonus_formula(
    base_count: i32,
    bonus: LootBonusFormula,
    fortune_level: i32,
    rng: &mut Xoroshiro,
) -> i32 {
    match bonus {
        LootBonusFormula::OreDrops => {
            if fortune_level > 0 {
                let bonus = (rng.next_bounded_i32(fortune_level + 2) - 1).max(0);
                base_count * (bonus + 1)
            } else {
                base_count
            }
        }
        LootBonusFormula::UniformBonusCount(bonus_multiplier) => {
            let max_bonus = fortune_level * bonus_multiplier;
            let extra = if max_bonus > 0 {
                rng.next_bounded_i32(max_bonus + 1)
            } else {
                0
            };
            base_count + extra
        }
        LootBonusFormula::BinomialWithBonusCount { extra, probability } => {
            let n = fortune_level + extra;
            let mut bonus_count = 0;
            for _ in 0..n {
                if rng.next_f32() < probability {
                    bonus_count += 1;
                }
            }
            base_count + bonus_count
        }
    }
}

#[must_use]
pub fn generate_dynamic_loot(table: &DynamicLootTable, seed: i64) -> Vec<ItemStack> {
    generate_dynamic_loot_with_context(table, seed, &LootContextParameters::default())
}

#[must_use]
pub fn generate_dynamic_loot_with_context(
    table: &DynamicLootTable,
    seed: i64,
    params: &LootContextParameters,
) -> Vec<ItemStack> {
    let mut rng = Xoroshiro::from_seed(seed as u64);
    let mut items_to_place: Vec<ItemStack> = Vec::new();

    let has_silk_touch = params.tool.as_ref().is_some_and(|tool| {
        pumpkin_data::Enchantment::from_name("silk_touch")
            .is_some_and(|e| tool.get_enchantment_level(e) > 0)
    });

    let has_shears = params.tool.as_ref().is_some_and(|tool| {
        let name = tool
            .item
            .registry_key
            .strip_prefix("minecraft:")
            .unwrap_or(tool.item.registry_key);
        name == "shears"
    });

    let fortune_level = params.tool.as_ref().map_or(0, |tool| {
        let fortune = pumpkin_data::Enchantment::from_name("fortune")
            .map_or(0, |e| tool.get_enchantment_level(e));
        let looting = pumpkin_data::Enchantment::from_name("looting")
            .map_or(0, |e| tool.get_enchantment_level(e));
        fortune.max(looting)
    });

    for pool in &table.pools {
        if !check_dynamic_condition(
            &pool.condition,
            has_silk_touch,
            has_shears,
            fortune_level,
            params,
            &mut rng,
        ) {
            continue;
        }

        let eligible_entries: Vec<&DynamicLootEntry> = pool
            .entries
            .iter()
            .filter(|e| {
                check_dynamic_condition(
                    &e.condition,
                    has_silk_touch,
                    has_shears,
                    fortune_level,
                    params,
                    &mut rng,
                )
            })
            .collect();

        if eligible_entries.is_empty() && pool.empty_weight == 0 {
            continue;
        }

        let range = pool.max_rolls - pool.min_rolls;
        let rolls = pool.min_rolls
            + if range > 0 {
                rng.next_bounded_i32(range + 1)
            } else {
                0
            };

        roll_dynamic_entries(
            rolls,
            pool.empty_weight,
            &eligible_entries,
            fortune_level,
            &mut rng,
            &mut items_to_place,
        );
    }

    items_to_place
}

fn roll_dynamic_entries(
    rolls: i32,
    empty_weight: i32,
    eligible_entries: &[&DynamicLootEntry],
    fortune_level: i32,
    rng: &mut Xoroshiro,
    items_to_place: &mut Vec<ItemStack>,
) {
    for _ in 0..rolls {
        let entry_weight: i32 = eligible_entries.iter().map(|e| e.weight).sum();
        let total_weight = entry_weight + empty_weight;
        if total_weight == 0 {
            continue;
        }

        let mut pick = rng.next_bounded_i32(total_weight);
        pick -= empty_weight;
        if pick < 0 {
            continue;
        }

        for entry in eligible_entries {
            pick -= entry.weight;
            if pick < 0 {
                let count_range = entry.max_count - entry.min_count;
                let base_count = entry.min_count
                    + if count_range > 0 {
                        rng.next_bounded_i32(count_range + 1)
                    } else {
                        0
                    };

                let mut final_count = base_count;
                if let Some(bonus) = entry.bonus_formula {
                    final_count = apply_bonus_formula(final_count, bonus, fortune_level, rng);
                }

                if final_count > 0 {
                    let item_key = entry.item.strip_prefix("minecraft:").unwrap_or(&entry.item);
                    if let Some(item) = Item::from_registry_key(item_key) {
                        items_to_place.push(ItemStack::new(final_count as u8, item));
                    }
                }
                break;
            }
        }
    }
}

/// A handle to either a compile-time static loot table or a datapack dynamic loot table.
#[derive(Clone, Debug)]
pub enum LootTableHandle {
    Static(&'static LootTable),
    Dynamic(std::sync::Arc<DynamicLootTable>),
}

impl From<&'static LootTable> for LootTableHandle {
    fn from(t: &'static LootTable) -> Self {
        Self::Static(t)
    }
}

impl From<std::sync::Arc<DynamicLootTable>> for LootTableHandle {
    fn from(t: std::sync::Arc<DynamicLootTable>) -> Self {
        Self::Dynamic(t)
    }
}

impl LootTableHandle {
    #[must_use]
    pub fn generate_loot(&self, seed: i64) -> Vec<ItemStack> {
        self.generate_loot_with_context(seed, &LootContextParameters::default())
    }

    #[must_use]
    pub fn generate_loot_with_context(
        &self,
        seed: i64,
        params: &LootContextParameters,
    ) -> Vec<ItemStack> {
        generate_loot_from_handle(self, seed, params)
    }
}

#[must_use]
pub fn get_loot_table(key: &str) -> Option<LootTableHandle> {
    let full_key = if key.contains(':') {
        key.to_string()
    } else {
        format!("minecraft:{key}")
    };
    pumpkin_data::loot_table::get_loot_table(key)
        .or_else(|| pumpkin_data::loot_table::get_loot_table(&full_key))
        .map(LootTableHandle::Static)
}

#[must_use]
pub fn generate_loot_from_handle(
    handle: &LootTableHandle,
    seed: i64,
    params: &LootContextParameters,
) -> Vec<ItemStack> {
    match handle {
        LootTableHandle::Static(table) => {
            let mut params = params.clone();
            params.loot_table_seed = Some(seed);
            table.get_loot(params)
        }
        LootTableHandle::Dynamic(table) => generate_dynamic_loot_with_context(table, seed, params),
    }
}

/// Vanilla `LootTable.fill`.
///
/// The empty slots are collected and shuffled first (`getAvailableSlots`), then stacks are
/// split/shuffled against that count (`shuffleAndSplitItems`), and over-filling logs a warning
/// instead of overwriting.
fn place_items_in_chest(
    inventory: &std::sync::Arc<dyn pumpkin_inventory::Inventory>,
    mut items_to_place: Vec<ItemStack>,
    seed: i64,
) {
    if items_to_place.is_empty() {
        return;
    }

    let inv_size = inventory.size();
    let mut rng = Xoroshiro::from_seed(seed as u64);

    // `LootTable.getAvailableSlots`: only empty slots, shuffled.
    let mut available_slots: Vec<usize> = (0..inv_size)
        .filter(|&slot| inventory.get_stack(slot).is_empty())
        .collect();

    for i in (1..available_slots.len()).rev() {
        let j = rng.next_bounded_i32((i + 1) as i32) as usize;
        available_slots.swap(i, j);
    }

    shuffle_and_split_items(&mut items_to_place, available_slots.len(), &mut rng);

    for item in items_to_place {
        let Some(slot) = available_slots.pop() else {
            tracing::warn!("Tried to over-fill a container");
            return;
        };
        inventory.set_stack(slot, item);
    }
}

pub fn fill_chest_inventory_handle(
    inventory: &std::sync::Arc<dyn pumpkin_inventory::Inventory>,
    handle: &LootTableHandle,
    seed: i64,
) {
    let items_to_place = generate_loot_from_handle(handle, seed, &LootContextParameters::default());
    place_items_in_chest(inventory, items_to_place, seed);
}

pub fn fill_chest_inventory(
    inventory: &std::sync::Arc<dyn pumpkin_inventory::Inventory>,
    table: &pumpkin_util::loot_table::ChestLootTable,
    seed: i64,
) {
    let items_to_place = generate_chest_loot(table, seed);
    place_items_in_chest(inventory, items_to_place, seed);
}

/// Vanilla `LootTable.shuffleAndSplitItems`: empty stacks are dropped, multi-count stacks are
/// split at a random point while free slots remain, each half re-entering the splittable pool
/// only on a coin flip, then everything is shuffled.
fn shuffle_and_split_items(
    result: &mut Vec<ItemStack>,
    available_slots: usize,
    rng: &mut Xoroshiro,
) {
    let mut splittable: Vec<ItemStack> = Vec::new();
    let mut i = 0;
    while i < result.len() {
        if result[i].is_empty() {
            result.swap_remove(i);
        } else if result[i].item_count > 1 {
            splittable.push(result.swap_remove(i));
        } else {
            i += 1;
        }
    }

    while available_slots > result.len() + splittable.len() && !splittable.is_empty() {
        let idx = rng.next_bounded_i32(splittable.len() as i32) as usize;
        let mut stack = splittable.swap_remove(idx);

        let count = stack.item_count as i32;
        // Split off [1, count/2] items.
        let split_off = 1 + rng.next_bounded_i32(count / 2);
        stack.item_count = (count - split_off) as u8;
        let mut copy = stack.clone();
        copy.item_count = split_off as u8;

        if stack.item_count > 1 && rng.next_bool() {
            splittable.push(stack);
        } else {
            result.push(stack);
        }
        if copy.item_count > 1 && rng.next_bool() {
            splittable.push(copy);
        } else {
            result.push(copy);
        }
    }

    result.extend(splittable);

    let n = result.len();
    for i in (1..n).rev() {
        let j = rng.next_bounded_i32((i + 1) as i32) as usize;
        result.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::Enchantment;
    use pumpkin_data::damage::DamageType;
    use pumpkin_data::entity::EntityType;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_data::tag::Taggable;
    use pumpkin_data::{
        data_component_impl::ContainerImpl, data_component_impl::ContainerLootImpl,
        data_component_impl::CustomNameImpl, data_component_impl::FireworkExplosionShape,
        data_component_impl::FireworksImpl, data_component_impl::ItemNameImpl,
        data_component_impl::StoredEnchantmentsImpl,
    };
    use pumpkin_nbt::tag::NbtTag;
    use pumpkin_util::loot_table::{LootFireworkExplosion, LootListOperation};

    #[test]
    fn discard_item_removes_all_selected_stacks() {
        let mut stacks = vec![
            ItemStack::new(3, &Item::MAP),
            ItemStack::new(1, &Item::PAPER),
        ];
        let function = LootFunction {
            content: LootFunctionTypes::DiscardItem,
            conditions: None,
        };

        function.apply(&mut stacks, &LootContextParameters::default());

        assert!(stacks.is_empty());
    }

    #[test]
    fn set_name_custom_name_accepts_json_and_plain_strings() {
        let mut stacks = vec![ItemStack::new(1, &Item::MAP)];
        let function = LootFunction {
            content: LootFunctionTypes::SetName {
                name: r#""Exotic Map""#,
                target: LootNameTarget::CustomName,
            },
            conditions: None,
        };

        function.apply(&mut stacks, &LootContextParameters::default());

        let name = stacks[0]
            .get_data_component::<CustomNameImpl>()
            .expect("set_name installs custom_name")
            .name
            .clone()
            .get_text();
        assert_eq!(name, "Exotic Map");

        // The translate-object form must also parse instead of falling back to raw JSON.
        let mut stacks = vec![ItemStack::new(1, &Item::MAP)];
        let function = LootFunction {
            content: LootFunctionTypes::SetName {
                name: r#"{"translate":"filled_map.buried_treasure"}"#,
                target: LootNameTarget::CustomName,
            },
            conditions: None,
        };
        function.apply(&mut stacks, &LootContextParameters::default());
        assert!(stacks[0].get_data_component::<CustomNameImpl>().is_some());
    }

    #[test]
    fn set_name_item_name_extracts_translate_key() {
        let mut stacks = vec![ItemStack::new(1, &Item::MAP)];
        let function = LootFunction {
            content: LootFunctionTypes::SetName {
                name: r#"{"translate":"filled_map.buried_treasure"}"#,
                target: LootNameTarget::ItemName,
            },
            conditions: None,
        };

        function.apply(&mut stacks, &LootContextParameters::default());

        let component = stacks[0]
            .get_data_component::<ItemNameImpl>()
            .expect("set_name installs item_name");
        assert_eq!(component.name, "filled_map.buried_treasure");
    }

    #[test]
    fn set_container_contents_fills_slots_and_skips_empty_stacks() {
        let entries: &'static [LootPoolEntry] = &[LootPoolEntry {
            content: LootPoolEntryTypes::Item(pumpkin_util::loot_table::ItemEntry {
                name: "minecraft:diamond",
            }),
            weight: 1,
            quality: 0,
            conditions: None,
            functions: None,
        }];
        let function = LootFunction {
            content: LootFunctionTypes::SetContainerContents { entries },
            conditions: None,
        };
        let mut stacks = vec![ItemStack::new(1, &Item::CHEST), ItemStack::EMPTY.clone()];

        function.apply(&mut stacks, &LootContextParameters::default());

        let container = stacks[0]
            .get_data_component::<ContainerImpl>()
            .expect("set_contents installs the container component");
        assert_eq!(container.items.len(), 1);
        assert_eq!(container.items[0].0, 0);
        assert_eq!(container.items[0].1.item.registry_key, "diamond");
        assert_eq!(container.items[0].1.item_count, 1);
        assert!(stacks[1].get_data_component::<ContainerImpl>().is_none());
    }

    #[test]
    fn stack_splitter_passes_through_a_stack_below_max() {
        let mut out = Vec::new();
        push_split_stack(&mut out, ItemStack::new(40, &Item::COBBLESTONE));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].item_count, 40);
    }

    #[test]
    fn set_item_preserves_count_and_changes_item() {
        let mut stacks = vec![ItemStack::new(3, &Item::DIRT)];
        let function = LootFunction {
            content: LootFunctionTypes::SetItem {
                item: "minecraft:stone",
            },
            conditions: None,
        };

        function.apply(&mut stacks, &LootContextParameters::default());

        assert_eq!(stacks[0].item.registry_key, "stone");
        assert_eq!(stacks[0].item_count, 3);
    }

    #[test]
    fn set_item_damage_matches_vanilla_fraction_and_add_mode() {
        let mut stacks = vec![ItemStack::new(1, &Item::DIAMOND_SWORD)];
        let function = LootFunction {
            content: LootFunctionTypes::SetItemDamage {
                damage: LootFunctionNumberProvider::Constant { value: 0.25 },
                add: false,
            },
            conditions: None,
        };

        function.apply(&mut stacks, &LootContextParameters::default());
        assert_eq!(stacks[0].get_damage(), 1170);

        stacks[0].set_damage(1500);
        let function = LootFunction {
            content: LootFunctionTypes::SetItemDamage {
                damage: LootFunctionNumberProvider::Constant { value: 0.1 },
                add: true,
            },
            conditions: None,
        };
        function.apply(&mut stacks, &LootContextParameters::default());
        assert_eq!(stacks[0].get_damage(), 1343);
    }

    #[test]
    fn set_container_loot_table_installs_component_and_skips_empty_stack() {
        let function = LootFunction {
            content: LootFunctionTypes::SetContainerLootTable {
                name: "minecraft:chests/simple_dungeon",
                seed: 42,
            },
            conditions: None,
        };
        let mut stacks = vec![ItemStack::new(1, &Item::CHEST), ItemStack::EMPTY.clone()];

        function.apply(&mut stacks, &LootContextParameters::default());

        let loot = stacks[0]
            .get_data_component::<ContainerLootImpl>()
            .expect("set_loot_table installs container loot");
        assert_eq!(loot.loot_table, "minecraft:chests/simple_dungeon");
        assert_eq!(loot.seed, 42);
        assert!(
            stacks[1]
                .get_data_component::<ContainerLootImpl>()
                .is_none()
        );
    }

    #[test]
    fn set_enchantments_transmutes_books_and_clamps_levels() {
        let function = LootFunction {
            content: LootFunctionTypes::SetEnchantments {
                enchantments: &[(
                    "minecraft:sharpness",
                    LootFunctionNumberProvider::Constant { value: 300.0 },
                )],
                add: false,
            },
            conditions: None,
        };
        let mut stacks = vec![ItemStack::new(1, &Item::BOOK)];

        function.apply(&mut stacks, &LootContextParameters::default());

        assert_eq!(stacks[0].item.id, Item::ENCHANTED_BOOK.id);
        let stored = stacks[0]
            .get_data_component::<StoredEnchantmentsImpl>()
            .expect("book enchantment is stored on the enchanted book");
        assert_eq!(stored.enchantment[0].1, 255);
    }

    #[test]
    fn set_enchantments_add_mode_updates_existing_level() {
        let function = LootFunction {
            content: LootFunctionTypes::SetEnchantments {
                enchantments: &[(
                    "minecraft:sharpness",
                    LootFunctionNumberProvider::Constant { value: 2.0 },
                )],
                add: true,
            },
            conditions: None,
        };
        let mut stacks = vec![ItemStack::new(1, &Item::DIAMOND_SWORD)];
        stacks[0].enchant(&Enchantment::SHARPNESS, 3);

        function.apply(&mut stacks, &LootContextParameters::default());

        assert_eq!(stacks[0].get_enchantment_level(&Enchantment::SHARPNESS), 5);
    }

    #[test]
    fn set_fireworks_applies_values_and_flight_duration() {
        let mut stacks = vec![ItemStack::new(1, &Item::FIREWORK_ROCKET)];
        let function = LootFunction {
            content: LootFunctionTypes::SetFireworks {
                explosions: Some(LootFireworkExplosionOperation {
                    values: &[LootFireworkExplosion {
                        shape: "star",
                        colors: &[11_743_532],
                        fade_colors: &[],
                        has_trail: true,
                        has_twinkle: false,
                    }],
                    operation: LootListOperation::ReplaceAll,
                }),
                flight_duration: Some(2),
            },
            conditions: None,
        };

        function.apply(&mut stacks, &LootContextParameters::default());

        let fireworks = stacks[0]
            .get_data_component::<FireworksImpl>()
            .expect("set_fireworks installs its component");
        assert_eq!(fireworks.flight_duration, 2);
        assert_eq!(fireworks.explosions.len(), 1);
        assert_eq!(fireworks.explosions[0].shape, FireworkExplosionShape::Star);
        assert!(fireworks.explosions[0].has_trail);
    }

    #[test]
    fn stack_splitter_splits_an_oversized_stack() {
        let max = ItemStack::new(1, &Item::COBBLESTONE).get_max_stack_size();
        assert_eq!(max, 64);
        let mut out = Vec::new();
        push_split_stack(&mut out, ItemStack::new(150, &Item::COBBLESTONE));
        assert_eq!(
            out.iter().map(|s| u32::from(s.item_count)).sum::<u32>(),
            150
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].item_count, 64);
        assert_eq!(out[1].item_count, 64);
        assert_eq!(out[2].item_count, 22);
    }

    #[test]
    fn stack_splitter_respects_a_non_default_max_stack_size() {
        let max = ItemStack::new(1, &Item::ENDER_PEARL).get_max_stack_size();
        assert_eq!(max, 16);
        let mut out = Vec::new();
        push_split_stack(&mut out, ItemStack::new(40, &Item::ENDER_PEARL));
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].item_count, 16);
        assert_eq!(out[1].item_count, 16);
        assert_eq!(out[2].item_count, 8);
    }

    /// `DecoratedPotBlock.getDrops` (`DecoratedPotBlock.java:181-191`) chooses the dynamic
    /// sherd entry from the cracked state and reads all four decorations from the block entity.
    #[test]
    fn decorated_pot_dynamic_drops_use_block_entity_decorations() {
        use crate::block::entities::decorated_pot::DecoratedPotBlockEntity;
        use pumpkin_util::math::position::BlockPos;
        use std::sync::Arc;

        let pot = Arc::new(DecoratedPotBlockEntity::new(BlockPos::new(0, 0, 0)));
        *pot.sherds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(vec![
            NbtTag::String("minecraft:brick".into()),
            NbtTag::String("minecraft:brick".into()),
            NbtTag::String("minecraft:brick".into()),
            NbtTag::String("minecraft:brick".into()),
        ]);

        let entry = LootPoolEntryTypes::Dynamic(pumpkin_util::loot_table::DynamicEntry {
            name: "minecraft:sherds",
        });
        let stacks = entry.get_stacks(
            &LootContextParameters {
                block_entity: Some(pot),
                ..Default::default()
            },
            &mut RandomGenerator::Xoroshiro(Xoroshiro::from_seed(0)),
        );

        assert_eq!(stacks.len(), 4);
        assert!(stacks.iter().all(|stack| stack.item == &Item::BRICK));
    }

    /// `DecoratedPotBlock.getDrops` (`DecoratedPotBlock.java:181-191`) copies the
    /// `pot_decorations` component for the uncracked pot-item branch.
    #[test]
    fn decorated_pot_copy_components_preserves_decorations() {
        use crate::block::entities::decorated_pot::DecoratedPotBlockEntity;
        use pumpkin_data::data_component_impl::PotDecorationsImpl;
        use pumpkin_util::math::position::BlockPos;
        use std::sync::Arc;

        let pot = Arc::new(DecoratedPotBlockEntity::new(BlockPos::new(0, 0, 0)));
        *pot.sherds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(vec![
            NbtTag::String("minecraft:brick".into()),
            NbtTag::String("minecraft:brick".into()),
            NbtTag::String("minecraft:brick".into()),
            NbtTag::String("minecraft:brick".into()),
        ]);

        let function = LootFunction {
            content: LootFunctionTypes::CopyComponents {
                source: "block_entity",
                include: &["minecraft:pot_decorations"],
            },
            conditions: None,
        };
        let mut stacks = vec![ItemStack::new(1, &Item::DECORATED_POT)];
        let block_entity_components =
            crate::block::entities::collect_components_from_block_entity(pot.as_ref());
        function.apply(
            &mut stacks,
            &LootContextParameters {
                block_entity: Some(pot),
                block_entity_components,
                ..Default::default()
            },
        );
        // Only the included component is copied; the pot's CONTAINER is not in the filter.
        assert!(
            stacks[0]
                .patch
                .iter()
                .all(|(id, _)| *id != pumpkin_data::data_component::DataComponent::Container)
        );

        let decorations = stacks[0]
            .get_data_component::<PotDecorationsImpl>()
            .expect("pot decoration component should be copied");
        assert_eq!(decorations.decorations.len(), 4);
        assert!(
            decorations
                .decorations
                .iter()
                .all(|item| item == "minecraft:brick")
        );
    }

    #[test]
    fn set_book_cover_updates_only_requested_fields() {
        let function = LootFunction {
            content: LootFunctionTypes::SetBookCover {
                title: Some("Treasure"),
                author: None,
                generation: Some(2),
            },
            conditions: None,
        };
        let mut stacks = vec![ItemStack::new(1, &Item::WRITTEN_BOOK)];

        function.apply(&mut stacks, &LootContextParameters::default());

        let content = stacks[0]
            .get_data_component::<WrittenBookContentImpl>()
            .expect("set_book_cover installs written book content");
        assert_eq!(content.title, "Treasure");
        assert_eq!(content.author, "");
        assert_eq!(content.generation, 2);
        assert_eq!(content.pages.len(), 0);
    }

    #[test]
    fn set_firework_explosion_uses_vanilla_defaults_for_missing_component() {
        let function = LootFunction {
            content: LootFunctionTypes::SetFireworkExplosion {
                shape: Some("burst"),
                colors: Some(&[0x12_3456]),
                fade_colors: None,
                trail: Some(true),
                twinkle: None,
            },
            conditions: None,
        };
        let mut stacks = vec![ItemStack::new(1, &Item::FIREWORK_STAR)];

        function.apply(&mut stacks, &LootContextParameters::default());

        let explosion = stacks[0]
            .get_data_component::<FireworkExplosionImpl>()
            .expect("set_firework_explosion installs explosion content");
        assert_eq!(explosion.shape, FireworkExplosionShape::Burst);
        assert_eq!(explosion.colors, vec![0x12_3456]);
        assert_eq!(explosion.fade_colors.len(), 0);
        assert!(explosion.has_trail);
        assert!(!explosion.has_twinkle);
    }

    /// Vanilla `TagEntry.expandTag` (`TagEntry.java:50-65`), driven from
    /// `LootPool.addRandomItem` (`LootPool.java:70-77`): an `expand: true` tag entry fans out
    /// into one weighted candidate per tag item, each carrying the entry's own weight, rather
    /// than contributing its weight once and choosing an item internally. With a 16-item tag
    /// (`minecraft:wool`) at weight 1 against a single sibling entry also at weight 1, the tag
    /// should win roughly 16-in-17 rolls, not roughly half.
    #[test]
    fn expand_tag_entry_contributes_one_candidate_per_item() {
        let tag_entry = LootPoolEntry {
            content: LootPoolEntryTypes::Tag(pumpkin_util::loot_table::TagEntry {
                name: "minecraft:wool",
                expand: true,
            }),
            weight: 1,
            quality: 0,
            conditions: None,
            functions: None,
        };
        let item_entry = LootPoolEntry {
            content: LootPoolEntryTypes::Item(pumpkin_util::loot_table::ItemEntry {
                name: "minecraft:stone",
            }),
            weight: 1,
            quality: 0,
            conditions: None,
            functions: None,
        };
        let entries: &'static [LootPoolEntry] =
            Box::leak(vec![tag_entry, item_entry].into_boxed_slice());
        let pool = pumpkin_util::loot_table::LootPool {
            entries,
            rolls: pumpkin_util::loot_table::LootNumberProviderTypes::Constant(1.0),
            bonus_rolls: pumpkin_util::loot_table::LootNumberProviderTypes::Constant(0.0),
            conditions: None,
            functions: None,
        };
        let pools: &'static [pumpkin_util::loot_table::LootPool] =
            Box::leak(vec![pool].into_boxed_slice());
        let table = LootTable {
            r#type: pumpkin_util::loot_table::LootTableType::Chest,
            random_sequence: None,
            pools: Some(pools),
        };

        let trials: u32 = 4000;
        let mut wool_rolls = 0u32;
        for _ in 0..trials {
            let loot = table.get_loot(LootContextParameters::default());
            assert_eq!(loot.len(), 1);
            if loot[0].item != &Item::STONE {
                wool_rolls += 1;
            }
        }

        // Expected ~16/17 = 0.941; the old single-candidate-per-tag behavior would land near
        // 0.5. 0.85 is a wide margin that only the correct fan-out clears.
        let wool_fraction = f64::from(wool_rolls) / f64::from(trials);
        assert!(
            wool_fraction > 0.85,
            "expected the 16-item expand tag to dominate the roll (~0.94), got {wool_fraction}"
        );
    }

    #[test]
    fn nested_expanded_tag_yields_each_tag_member() {
        // `TagEntry.createItemStack` (`TagEntry.java:46-48`) emits every tag member when
        // nested evaluation reaches the entry itself; `expandTag` (`TagEntry.java:50-65`) only
        // changes pool-level candidate expansion.
        let entry = LootPoolEntryTypes::Tag(pumpkin_util::loot_table::TagEntry {
            name: "minecraft:wool",
            expand: true,
        });

        let stacks = entry.get_stacks(
            &LootContextParameters::default(),
            &mut RandomGenerator::Xoroshiro(Xoroshiro::from_seed(0)),
        );

        assert_eq!(stacks.len(), 16);
        assert!(
            stacks
                .iter()
                .all(|stack| stack.item.has_tag(&pumpkin_data::tag::Item::MINECRAFT_WOOL))
        );
    }

    /// Pool functions decorate the selected entry's output before it is emitted, as in
    /// `LootPool.addRandomItems` (`LootPool.java:97-103`).
    #[test]
    fn pool_functions_are_applied_to_selected_loot() {
        let entry = LootPoolEntry {
            content: LootPoolEntryTypes::Item(pumpkin_util::loot_table::ItemEntry {
                name: "minecraft:stone",
            }),
            weight: 1,
            quality: 0,
            conditions: None,
            functions: None,
        };
        let entries: &'static [LootPoolEntry] = Box::leak(vec![entry].into_boxed_slice());
        let pool = pumpkin_util::loot_table::LootPool {
            entries,
            rolls: pumpkin_util::loot_table::LootNumberProviderTypes::Constant(1.0),
            bonus_rolls: pumpkin_util::loot_table::LootNumberProviderTypes::Constant(0.0),
            conditions: None,
            functions: Some(&[LootFunction {
                content: LootFunctionTypes::SetCount {
                    count: LootFunctionNumberProvider::Constant { value: 7.0 },
                    add: false,
                },
                conditions: None,
            }]),
        };
        let pools: &'static [pumpkin_util::loot_table::LootPool] =
            Box::leak(vec![pool].into_boxed_slice());
        let table = LootTable {
            r#type: pumpkin_util::loot_table::LootTableType::Chest,
            random_sequence: None,
            pools: Some(pools),
        };

        let loot = table.get_loot(LootContextParameters::default());
        assert_eq!(loot.len(), 1);
        assert_eq!(loot[0].item.id, Item::STONE.id);
        assert_eq!(loot[0].item_count, 7);
    }

    fn base_params() -> LootContextParameters {
        LootContextParameters {
            killed_by_player: Some(true),
            this_entity: Some(&EntityType::PIG),
            killer_entity: Some(&EntityType::PLAYER),
            direct_killer_entity: Some(&EntityType::PLAYER),
            damage_type: Some(DamageType::GENERIC),
            ..Default::default()
        }
    }

    /// Vanilla `LootTable.getRandomItems` uses a non-zero optional seed to build the loot
    /// context's random source (`LootTable.java:103-104, 122-123`).
    #[test]
    fn explicit_loot_seed_repeats_entity_table_rolls() {
        let entries: &'static [LootPoolEntry] = Box::leak(
            vec![
                LootPoolEntry {
                    content: LootPoolEntryTypes::Item(pumpkin_util::loot_table::ItemEntry {
                        name: "minecraft:stone",
                    }),
                    weight: 1,
                    quality: 0,
                    conditions: None,
                    functions: None,
                },
                LootPoolEntry {
                    content: LootPoolEntryTypes::Item(pumpkin_util::loot_table::ItemEntry {
                        name: "minecraft:dirt",
                    }),
                    weight: 1,
                    quality: 0,
                    conditions: None,
                    functions: None,
                },
            ]
            .into_boxed_slice(),
        );
        let pools: &'static [pumpkin_util::loot_table::LootPool] = Box::leak(
            vec![pumpkin_util::loot_table::LootPool {
                entries,
                rolls: pumpkin_util::loot_table::LootNumberProviderTypes::Constant(1.0),
                bonus_rolls: pumpkin_util::loot_table::LootNumberProviderTypes::Constant(0.0),
                conditions: None,
                functions: None,
            }]
            .into_boxed_slice(),
        );
        let table = LootTable {
            r#type: pumpkin_util::loot_table::LootTableType::Entity,
            random_sequence: None,
            pools: Some(pools),
        };
        let params = LootContextParameters {
            loot_table_seed: Some(1234),
            ..Default::default()
        };

        let first = table.get_loot(params.clone());
        let second = table.get_loot(params);
        assert_eq!(first[0].item.id, second[0].item.id);
    }

    #[test]
    fn named_random_sequence_seed_depends_on_world_and_sequence() {
        // `RandomSequences.createSequence` includes the world seed and sequence identifier in
        // each named source (`RandomSequences.java:50-58`; `RandomSequence.java:29-40`).
        assert_ne!(
            random_sequence_seed(1234, "minecraft:entities/pig"),
            random_sequence_seed(5678, "minecraft:entities/pig")
        );
        assert_ne!(
            random_sequence_seed(1234, "minecraft:entities/pig"),
            random_sequence_seed(1234, "minecraft:entities/cow")
        );
    }

    #[test]
    fn copy_components_preserves_shulker_contents() {
        // `ShulkerBoxBlock.getDrops` (`ShulkerBoxBlock.java:127-139`) copies the container
        // component into the dropped shulker box instead of scattering its contents.
        let entity: Arc<dyn BlockEntity> = Arc::new(
            crate::block::entities::shulker_box::ShulkerBoxBlockEntity::new(
                pumpkin_util::math::position::BlockPos::new(0, 64, 0),
            ),
        );
        let inventory = entity.clone().get_inventory().expect("shulker inventory");
        inventory.set_stack(3, ItemStack::new(5, &Item::DIAMOND));

        let mut stacks = vec![ItemStack::new(1, &Item::SHULKER_BOX)];
        let block_entity_components =
            crate::block::entities::collect_components_from_block_entity(entity.as_ref());
        let params = LootContextParameters {
            block_entity: Some(entity),
            block_entity_components,
            ..Default::default()
        };
        let function = LootFunction {
            content: LootFunctionTypes::CopyComponents {
                source: "block_entity",
                include: &["minecraft:container"],
            },
            conditions: None,
        };

        function.apply(&mut stacks, &params);

        let container = stacks[0]
            .get_data_component::<ContainerImpl>()
            .expect("container component");
        assert_eq!(container.items.len(), 1);
        assert_eq!(container.items[0].0, 3);
        assert_eq!(container.items[0].1.get_item().id, Item::DIAMOND.id);
        assert_eq!(container.items[0].1.item_count, 5);
    }

    fn fire_aspect_sword(level: i32) -> ItemStack {
        let mut sword = ItemStack::new(1, &Item::DIAMOND_SWORD);
        sword.enchant(&Enchantment::FIRE_ASPECT, level);
        sword
    }

    #[test]
    fn entity_properties_this_matches_expected_type() {
        let params = base_params();
        let cond = LootCondition::EntityProperties {
            entity: "this",
            expected_type: Some("minecraft:pig"),
            is_on_fire: None,
            mainhand_enchantment_tag: None,
        };
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn entity_properties_this_rejects_wrong_type() {
        let params = base_params();
        let cond = LootCondition::EntityProperties {
            entity: "this",
            expected_type: Some("minecraft:cow"),
            is_on_fire: None,
            mainhand_enchantment_tag: None,
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn entity_properties_direct_attacker_resolves() {
        let params = base_params();
        let cond = LootCondition::EntityProperties {
            entity: "direct_attacker",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: None,
        };
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn entity_properties_direct_attacker_no_direct_killer() {
        let mut params = base_params();
        params.direct_killer_entity = None;
        let cond = LootCondition::EntityProperties {
            entity: "direct_attacker",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: None,
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn entity_properties_unknown_entity_returns_false() {
        let params = base_params();
        let cond = LootCondition::EntityProperties {
            entity: "target_entity",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: None,
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn is_on_fire_true_when_burning() {
        let params = LootContextParameters {
            is_on_fire: Some(true),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "this",
            expected_type: None,
            is_on_fire: Some(true),
            mainhand_enchantment_tag: None,
        };
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn is_on_fire_true_fails_when_not_burning() {
        let params = LootContextParameters {
            is_on_fire: Some(false),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "this",
            expected_type: None,
            is_on_fire: Some(true),
            mainhand_enchantment_tag: None,
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn is_on_fire_false_matches_not_burning() {
        let params = LootContextParameters {
            is_on_fire: Some(false),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "this",
            expected_type: None,
            is_on_fire: Some(false),
            mainhand_enchantment_tag: None,
        };
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn is_on_fire_true_fails_when_context_none() {
        let params = LootContextParameters {
            is_on_fire: None,
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "this",
            expected_type: None,
            is_on_fire: Some(true),
            mainhand_enchantment_tag: None,
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn none_is_on_fire_skips_check() {
        let params = LootContextParameters {
            is_on_fire: Some(true),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "this",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: None,
        };
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn enchantment_tag_matches_fire_aspect() {
        let params = LootContextParameters {
            tool: Some(fire_aspect_sword(1)),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "direct_attacker",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: Some("minecraft:smelts_loot"),
        };
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn enchantment_tag_fails_without_enchantment() {
        let params = LootContextParameters {
            tool: Some(ItemStack::new(1, &Item::DIAMOND_SWORD)),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "direct_attacker",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: Some("minecraft:smelts_loot"),
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn enchantment_tag_rejects_unrelated_enchantment() {
        let mut sword = ItemStack::new(1, &Item::DIAMOND_SWORD);
        sword.enchant(&Enchantment::SHARPNESS, 5);
        let params = LootContextParameters {
            tool: Some(sword),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "direct_attacker",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: Some("minecraft:smelts_loot"),
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn enchantment_tag_fails_with_no_tool() {
        let params = LootContextParameters {
            tool: None,
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "direct_attacker",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: Some("minecraft:smelts_loot"),
        };
        assert!(!cond.is_fulfilled(&params));
    }

    #[test]
    fn none_enchantment_tag_skips_check() {
        let params = LootContextParameters {
            tool: Some(fire_aspect_sword(2)),
            ..base_params()
        };
        let cond = LootCondition::EntityProperties {
            entity: "direct_attacker",
            expected_type: None,
            is_on_fire: None,
            mainhand_enchantment_tag: None,
        };
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn anyof_passes_when_entity_on_fire() {
        let params = LootContextParameters {
            is_on_fire: Some(true),
            tool: Some(ItemStack::new(1, &Item::DIAMOND_SWORD)),
            ..base_params()
        };
        let cond = LootCondition::AnyOf(&[
            LootCondition::EntityProperties {
                entity: "this",
                expected_type: None,
                is_on_fire: Some(true),
                mainhand_enchantment_tag: None,
            },
            LootCondition::EntityProperties {
                entity: "direct_attacker",
                expected_type: None,
                is_on_fire: None,
                mainhand_enchantment_tag: Some("minecraft:smelts_loot"),
            },
        ]);
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn anyof_passes_when_weapon_has_fire_aspect() {
        let params = LootContextParameters {
            is_on_fire: Some(false),
            tool: Some(fire_aspect_sword(1)),
            ..base_params()
        };
        let cond = LootCondition::AnyOf(&[
            LootCondition::EntityProperties {
                entity: "this",
                expected_type: None,
                is_on_fire: Some(true),
                mainhand_enchantment_tag: None,
            },
            LootCondition::EntityProperties {
                entity: "direct_attacker",
                expected_type: None,
                is_on_fire: None,
                mainhand_enchantment_tag: Some("minecraft:smelts_loot"),
            },
        ]);
        assert!(cond.is_fulfilled(&params));
    }

    #[test]
    fn anyof_fails_without_fire_or_fire_aspect() {
        let params = LootContextParameters {
            is_on_fire: Some(false),
            tool: Some(ItemStack::new(1, &Item::DIAMOND_SWORD)),
            ..base_params()
        };
        let cond = LootCondition::AnyOf(&[
            LootCondition::EntityProperties {
                entity: "this",
                expected_type: None,
                is_on_fire: Some(true),
                mainhand_enchantment_tag: None,
            },
            LootCondition::EntityProperties {
                entity: "direct_attacker",
                expected_type: None,
                is_on_fire: None,
                mainhand_enchantment_tag: Some("minecraft:smelts_loot"),
            },
        ]);
        assert!(!cond.is_fulfilled(&params));
    }

    fn single_entry_chest_table(
        entry: pumpkin_util::loot_table::ChestLootEntry,
    ) -> pumpkin_util::loot_table::ChestLootTable {
        let entries: &'static [pumpkin_util::loot_table::ChestLootEntry] =
            Box::leak(vec![entry].into_boxed_slice());
        let pools: &'static [pumpkin_util::loot_table::ChestLootPool] = Box::leak(
            vec![pumpkin_util::loot_table::ChestLootPool {
                entries,
                min_rolls: 1,
                max_rolls: 1,
                empty_weight: 0,
            }]
            .into_boxed_slice(),
        );
        pumpkin_util::loot_table::ChestLootTable { pools }
    }

    /// Vanilla `EnchantRandomlyFunction.enchantItem`
    /// (`EnchantRandomlyFunction.java:89-102`): books are transmuted to enchanted
    /// books whose stored-enchantments component carries the rolled enchantment
    /// at a level within `[min_level, max_level]`.
    #[test]
    fn chest_enchant_randomly_transmutes_books_to_stored_enchantments() {
        let table = single_entry_chest_table(pumpkin_util::loot_table::ChestLootEntry {
            item: "minecraft:book",
            weight: 1,
            min_count: 1,
            max_count: 1,
            enchant_randomly: Some(&["minecraft:sharpness"]),
        });

        let loot = generate_chest_loot(&table, 42);

        assert_eq!(loot.len(), 1);
        assert_eq!(loot[0].item.id, Item::ENCHANTED_BOOK.id);
        let stored = loot[0]
            .get_data_component::<StoredEnchantmentsImpl>()
            .expect("enchanted book carries stored enchantments");
        assert_eq!(stored.enchantment[0].0.id, Enchantment::SHARPNESS.id);
        assert!(
            (1..=Enchantment::SHARPNESS.max_level).contains(&stored.enchantment[0].1),
            "level {} outside the enchantment's bounds",
            stored.enchantment[0].1
        );
    }

    /// Vanilla `EnchantRandomlyFunction.run` (:73-78): non-book targets keep the
    /// default `only_compatible` filter, so an incompatible candidate is dropped;
    /// the enchantment lands in the regular enchantments component (:96).
    #[test]
    fn chest_enchant_randomly_filters_incompatible_candidates_for_gear() {
        let table = single_entry_chest_table(pumpkin_util::loot_table::ChestLootEntry {
            item: "minecraft:golden_axe",
            weight: 1,
            min_count: 1,
            max_count: 1,
            // Protection is armor-only and must be filtered out for an axe.
            enchant_randomly: Some(&["minecraft:protection", "minecraft:efficiency"]),
        });

        let loot = generate_chest_loot(&table, 7);

        assert_eq!(loot.len(), 1);
        assert_eq!(loot[0].item.registry_key, "golden_axe");
        let efficiency_level = loot[0].get_enchantment_level(&Enchantment::EFFICIENCY);
        assert!(
            (1..=Enchantment::EFFICIENCY.max_level).contains(&efficiency_level),
            "efficiency level {efficiency_level} outside its bounds"
        );
        assert_eq!(loot[0].get_enchantment_level(&Enchantment::PROTECTION), 0);
    }

    /// A `#`-prefixed `options` value resolves through its enchantment tag's members.
    #[test]
    fn chest_enchant_randomly_expands_tag_options() {
        let table = single_entry_chest_table(pumpkin_util::loot_table::ChestLootEntry {
            item: "minecraft:diamond_sword",
            weight: 1,
            min_count: 1,
            max_count: 1,
            // The smelts-loot tag holds exactly fire_aspect, which applies to swords.
            enchant_randomly: Some(&["#minecraft:smelts_loot"]),
        });

        let loot = generate_chest_loot(&table, 3);

        assert_eq!(loot.len(), 1);
        let fire_aspect_level = loot[0].get_enchantment_level(&Enchantment::FIRE_ASPECT);
        assert!(
            (1..=Enchantment::FIRE_ASPECT.max_level).contains(&fire_aspect_level),
            "fire_aspect level {fire_aspect_level} outside its bounds"
        );
    }
}

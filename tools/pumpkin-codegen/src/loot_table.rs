use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use heck::ToShoutySnakeCase;
use proc_macro2::{Ident, Span, TokenStream};
use pumpkin_util::loot_table::{LootNameTarget, LootNumberProviderTypes};
use quote::{ToTokens, format_ident, quote};
use serde::Deserialize;
use syn::LitStr;

/// Deserialized loot table as stored in the asset files.
///
/// These are required to be defined twice because serde can't deserialize into static context for obvious reasons.
#[derive(Deserialize, Clone, Debug)]
pub struct LootTableStruct {
    /// Category of this loot table (block, entity, chest, etc.). Inline tables have none;
    /// vanilla then uses `LootTable.DEFAULT_PARAM_SET`, which checks nothing.
    #[serde(default)]
    r#type: LootTableTypeStruct,
    /// Namespaced random-sequence key used for deterministic rolls, if any.
    random_sequence: Option<String>,
    /// Roll pools contained in this table, if any.
    pools: Option<Vec<LootPoolStruct>>,
}

impl ToTokens for LootTableStruct {
    /// Emits a `LootTable { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let loot_table_type = self.r#type.to_token_stream();
        let random_sequence = if let Some(seq) = &self.random_sequence {
            quote! { Some(#seq) }
        } else {
            quote! { None }
        };
        let pools = if let Some(pools) = &self.pools {
            let pool_tokens: Vec<_> = pools.iter().map(ToTokens::to_token_stream).collect();
            quote! { Some(&[#(#pool_tokens),*]) }
        } else {
            quote! { None }
        };

        tokens.extend(quote! {
            LootTable {
                r#type: #loot_table_type,
                random_sequence: #random_sequence,
                pools: #pools,
            }
        });
    }
}

/// Deserialized loot pool describing a group of entries rolled together.
#[derive(Deserialize, Clone, Debug)]
pub struct LootPoolStruct {
    /// Entries that can be selected during a roll of this pool.
    entries: Vec<LootPoolEntryStruct>,
    /// Number of times the pool is rolled.
    rolls: LootNumberProviderTypes,
    /// Extra rolls granted by luck-related enchantments.
    #[serde(default = "default_bonus_rolls")]
    bonus_rolls: LootNumberProviderTypes,
    /// Conditions that must all pass for this pool to be rolled, if any.
    conditions: Option<Vec<LootConditionStruct>>,
    /// Functions applied to the selected entries, if any.
    functions: Option<Vec<LootFunctionStruct>>,
}

fn default_bonus_rolls() -> LootNumberProviderTypes {
    LootNumberProviderTypes::Constant(0.0)
}

impl ToTokens for LootPoolStruct {
    /// Emits a `LootPool { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let entries_tokens: Vec<_> = self.entries.iter().map(ToTokens::to_token_stream).collect();
        let rolls = &self.rolls;
        let bonus_rolls = &self.bonus_rolls;
        let conditions_tokens = if let Some(conds) = &self.conditions {
            let cond_tokens: Vec<_> = conds.iter().map(ToTokens::to_token_stream).collect();
            quote! { Some(&[#(#cond_tokens),*]) }
        } else {
            quote! { None }
        };
        let functions_tokens = if let Some(fns) = &self.functions {
            let cond_tokens: Vec<_> = fns.iter().map(ToTokens::to_token_stream).collect();
            quote! { Some(&[#(#cond_tokens),*]) }
        } else {
            quote! { None }
        };

        tokens.extend(quote! {
            LootPool {
                entries: &[#(#entries_tokens),*],
                rolls: #rolls,
                bonus_rolls: #bonus_rolls,
                conditions: #conditions_tokens,
                functions: #functions_tokens,
            }
        });
    }
}

/// Deserialized single-item loot entry holding the item's registry key.
#[derive(Deserialize, Clone, Debug)]
pub struct ItemEntryStruct {
    /// Namespaced item key (e.g., `"minecraft:diamond"`).
    name: String,
}

impl ToTokens for ItemEntryStruct {
    /// Emits an `ItemEntry { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = LitStr::new(&self.name, Span::call_site());

        tokens.extend(quote! {
            ItemEntry {
                name: #name,
            }
        });
    }
}

/// Deserialized nested loot table entry (`NestedLootTable`).
#[derive(Deserialize, Clone, Debug)]
pub struct LootTableEntryStruct {
    value: NestedLootTableStruct,
}

/// The table of a nested entry: a namespaced key or a whole inline table.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum NestedLootTableStruct {
    Key(String),
    Inline(Box<LootTableStruct>),
}

impl ToTokens for LootTableEntryStruct {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(match &self.value {
            NestedLootTableStruct::Key(key) => {
                quote! { LootPoolEntryTypes::LootTable(LootTableEntry { value: #key }) }
            }
            NestedLootTableStruct::Inline(table) => {
                let table = table.to_token_stream();
                quote! { LootPoolEntryTypes::InlineLootTable(&#table) }
            }
        });
    }
}

/// Deserialized alternatives loot entry that tries each child in order until one succeeds.
#[derive(Deserialize, Clone, Debug)]
pub struct AlternativeEntryStruct {
    /// Child entries evaluated sequentially until the first successful one.
    children: Vec<LootPoolEntryStruct>,
}

impl ToTokens for AlternativeEntryStruct {
    /// Emits an `AlternativeEntry { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let children = self.children.iter().map(ToTokens::to_token_stream);

        tokens.extend(quote! {
            AlternativeEntry {
                children: &[#(#children),*],
            }
        });
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct SequenceEntryStruct {
    /// Child entries evaluated in order until the first condition failure.
    children: Vec<LootPoolEntryStruct>,
}

impl ToTokens for SequenceEntryStruct {
    /// Emits a `SequenceEntry { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let children = self.children.iter().map(ToTokens::to_token_stream);

        tokens.extend(quote! {
            SequenceEntry {
                children: &[#(#children),*],
            }
        });
    }
}

/// Deserialized group loot entry that evaluates all children regardless of individual success.
#[derive(Deserialize, Clone, Debug)]
pub struct GroupEntryStruct {
    /// Child entries all evaluated unconditionally.
    children: Vec<LootPoolEntryStruct>,
}

impl ToTokens for GroupEntryStruct {
    /// Emits a `GroupEntry { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let children = self.children.iter().map(ToTokens::to_token_stream);

        tokens.extend(quote! {
            GroupEntry {
                children: &[#(#children),*],
            }
        });
    }
}

/// Deserialized dynamic loot entry holding the dynamic drop's namespaced key.
#[derive(Deserialize, Clone, Debug)]
pub struct DynamicEntryStruct {
    /// Namespaced key identifying the dynamic drop type (e.g., `"minecraft:contents"`).
    name: String,
}

impl ToTokens for DynamicEntryStruct {
    /// Emits a `DynamicEntry { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = LitStr::new(&self.name, Span::call_site());

        tokens.extend(quote! {
            DynamicEntry {
                name: #name,
            }
        });
    }
}

/// Deserialized tag loot entry holding the item tag's namespaced key.
#[derive(Deserialize, Clone, Debug)]
pub struct TagEntryStruct {
    /// Namespaced item tag key (e.g., `"minecraft:planks"`).
    name: String,
    /// If `true`, yields one random item from the tag instead of all items.
    #[serde(default)]
    expand: bool,
}

impl ToTokens for TagEntryStruct {
    /// Emits a `TagEntry { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = LitStr::new(&self.name, Span::call_site());
        let expand = self.expand;

        tokens.extend(quote! {
            TagEntry {
                name: #name,
                expand: #expand,
            }
        });
    }
}

/// Deserialized variant of a loot pool entry, tagged by the `"type"` field.
#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "type")]
pub enum LootPoolEntryTypesStruct {
    /// Yields nothing.
    #[serde(rename = "minecraft:empty")]
    Empty,
    /// Yields a specific item.
    #[serde(rename = "minecraft:item")]
    Item(ItemEntryStruct),
    /// References another loot table by namespaced key.
    #[serde(rename = "minecraft:loot_table")]
    LootTable(LootTableEntryStruct),
    /// Yields dynamically determined drops (e.g., shulker box contents).
    #[serde(rename = "minecraft:dynamic")]
    Dynamic(DynamicEntryStruct),
    /// Yields all items (or one random item) in an item tag.
    #[serde(rename = "minecraft:tag")]
    Tag(TagEntryStruct),
    /// Tries each child entry until one succeeds.
    #[serde(rename = "minecraft:alternatives")]
    Alternatives(AlternativeEntryStruct),
    /// Evaluates all children in order, stopping on the first failure.
    #[serde(rename = "minecraft:sequence")]
    Sequence(SequenceEntryStruct),
    /// Evaluates all children regardless of individual success.
    #[serde(rename = "minecraft:group")]
    Group(GroupEntryStruct),
}

impl ToTokens for LootPoolEntryTypesStruct {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        match self {
            Self::Empty => {
                tokens.extend(quote! { LootPoolEntryTypes::Empty });
            }
            Self::Item(item) => {
                tokens.extend(quote! { LootPoolEntryTypes::Item(#item) });
            }
            Self::LootTable(entry) => {
                entry.to_tokens(tokens);
            }
            Self::Dynamic(entry) => {
                tokens.extend(quote! { LootPoolEntryTypes::Dynamic(#entry) });
            }
            Self::Tag(entry) => {
                tokens.extend(quote! { LootPoolEntryTypes::Tag(#entry) });
            }
            Self::Alternatives(alt) => {
                tokens.extend(quote! { LootPoolEntryTypes::Alternatives(#alt) });
            }
            Self::Sequence(seq) => {
                tokens.extend(quote! { LootPoolEntryTypes::Sequence(#seq) });
            }
            Self::Group(grp) => {
                tokens.extend(quote! { LootPoolEntryTypes::Group(#grp) });
            }
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum StringOrVec {
    String(String),
    Vec(Vec<String>),
}

#[derive(Deserialize, Clone, Debug)]
pub struct ItemPredicateStruct {
    pub items: Option<StringOrVec>,
}

/// Entity flags predicate from loot table JSON.
/// Mirrors vanilla `EntityFlagsPredicate`. Only `is_on_fire` is extracted;
/// other flags (is_on_ground, is_baby, etc.) are ignored until needed.
#[derive(Deserialize, Clone, Debug)]
pub struct EntityFlagsPredicateStruct {
    /// Whether the entity must be on fire. Mirrors vanilla `isOnFire: Optional<Boolean>`.
    #[serde(default)]
    pub is_on_fire: Option<bool>,
}

/// Entity equipment predicate from loot table JSON.
/// Mirrors vanilla `EntityEquipmentPredicate`. Only mainhand enchantment tag is extracted;
/// other slots (head, chest, legs, feet, offhand) and full item predicates are ignored.
#[derive(Deserialize, Clone, Debug)]
pub struct EntityEquipmentPredicatesStruct {
    /// Mainhand slot predicate. Only enchantment tag is forwarded to runtime.
    /// Mirrors vanilla `EntityEquipmentPredicate.mainhand`.
    #[serde(default)]
    pub mainhand: Option<EntityMainhandPredicateStruct>,
}

/// Mainhand item predicate for equipment slot checks.
/// Mirrors vanilla `ItemPredicate` used inside `EntityEquipmentPredicate.mainhand`.
#[derive(Deserialize, Clone, Debug)]
pub struct EntityMainhandPredicateStruct {
    /// Component predicates for the item. Mirrors vanilla `DataComponentMatchers`.
    #[serde(default)]
    pub predicates: Option<EntityEquipmentPredicatesInner>,
}

/// Inner predicates structure for equipment slot checks.
/// Contains the actual enchantment tag to match against.
#[derive(Deserialize, Clone, Debug)]
pub struct EntityEquipmentPredicatesInner {
    /// Enchantment tag to match (e.g. `"minecraft:smelts_loot"` → Fire Aspect).
    /// Mirrors vanilla `EnchantmentPredicate.enchantments` as a `HolderSet` reference.
    #[serde(default, rename = "minecraft:enchantments")]
    pub minecraft_enchantments: Option<Vec<EntityEnchantmentPredicate>>,
}

/// Single enchantment predicate entry from loot table JSON.
/// Mirrors one entry in vanilla's `EnchantmentPredicate.enchantments` array.
#[derive(Deserialize, Clone, Debug)]
pub struct EntityEnchantmentPredicate {
    /// The enchantment(s) to check — single ID or tag reference (e.g. `"#minecraft:smelts_loot"`).
    pub enchantments: Option<StringOrVec>,
}

/// Entity predicate from loot table JSON.
/// Mirrors vanilla `EntityPredicate` — a conjunction of sub-predicates.
/// Currently extracts entity_type, flags.is_on_fire, and equipment.mainhand.
/// Other sub-predicates (effects, distance, location, nbt) are silently ignored.
#[derive(Deserialize, Clone, Debug)]
pub struct EntityPredicateStruct {
    /// Entity type to match. Mirrors vanilla `EntityTypePredicate`.
    #[serde(rename = "minecraft:entity_type")]
    pub entity_type: Option<StringOrVec>,
    /// Entity state flags. Mirrors vanilla `EntityFlagsPredicate`.
    #[serde(rename = "minecraft:flags")]
    pub flags: Option<EntityFlagsPredicateStruct>,
    /// Equipment slot predicates. Mirrors vanilla `EntityEquipmentPredicate`.
    #[serde(rename = "minecraft:equipment")]
    pub equipment: Option<EntityEquipmentPredicatesStruct>,
}

impl ToTokens for EntityPredicateStruct {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(quote! {});
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct DamageSourcePredicateStruct {
    pub source_entity: Option<EntityPredicateStruct>,
    pub direct_entity: Option<EntityPredicateStruct>,
}

impl ToTokens for DamageSourcePredicateStruct {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(quote! { () });
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct LocationPredicateStruct {
    pub biome: Option<StringOrVec>,
    pub dimension: Option<StringOrVec>,
}

impl ToTokens for LocationPredicateStruct {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        tokens.extend(quote! { () });
    }
}

/// Deserialized loot condition, tagged by the `"condition"` field.
#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "condition")]
pub enum LootConditionStruct {
    /// Passes if the wrapped condition fails.
    #[serde(rename = "minecraft:inverted")]
    Inverted { term: Box<LootConditionStruct> },
    /// Passes if any of the child conditions pass.
    #[serde(rename = "minecraft:any_of")]
    AnyOf { terms: Vec<LootConditionStruct> },
    /// Passes if all child conditions pass.
    #[serde(rename = "minecraft:all_of")]
    AllOf { terms: Vec<LootConditionStruct> },
    /// Passes with the given probability.
    #[serde(rename = "minecraft:random_chance")]
    RandomChance { chance: f32 },
    /// Passes with probability scaled by an enchantment level.
    #[serde(rename = "minecraft:random_chance_with_enchanted_bonus")]
    RandomChanceWithEnchantedBonus {
        enchantment: String,
        chances: Option<Vec<f32>>,
    },
    /// Passes based on entity NBT predicates.
    #[serde(rename = "minecraft:entity_properties")]
    EntityProperties {
        entity: Option<String>,
        predicate: Option<EntityPredicateStruct>,
    },
    /// Passes if the block was killed by a player.
    #[serde(rename = "minecraft:killed_by_player")]
    KilledByPlayer,
    /// Passes based on entity scoreboard values.
    #[serde(rename = "minecraft:entity_scores")]
    EntityScores {
        entity: Option<String>,
        scores: Option<BTreeMap<String, StringOrVec>>,
    },
    /// Passes if the source block has the specified block-state properties.
    #[serde(rename = "minecraft:block_state_property")]
    BlockStateProperty {
        /// Namespaced block key to match.
        block: String,
        /// Required block-state property key-value pairs.
        properties: BTreeMap<String, String>,
    },
    /// Passes if the tool matches an item predicate.
    #[serde(rename = "minecraft:match_tool")]
    MatchTool {
        predicate: Option<ItemPredicateStruct>,
    },
    /// Passes with probability based on an enchantment's level.
    #[serde(rename = "minecraft:table_bonus")]
    TableBonus {
        enchantment: String,
        chances: Vec<f32>,
    },
    /// Passes if the item survives an explosion.
    #[serde(rename = "minecraft:survives_explosion")]
    SurvivesExplosion,
    /// Passes based on the damage source's properties.
    #[serde(rename = "minecraft:damage_source_properties")]
    DamageSourceProperties {
        predicate: Option<DamageSourcePredicateStruct>,
    },
    /// Passes based on the block's location.
    #[serde(rename = "minecraft:location_check")]
    LocationCheck {
        predicate: Option<LocationPredicateStruct>,
        #[serde(rename = "offsetX")]
        offset_x: Option<i32>,
        #[serde(rename = "offsetY")]
        offset_y: Option<i32>,
        #[serde(rename = "offsetZ")]
        offset_z: Option<i32>,
    },
    /// Passes based on current weather conditions.
    #[serde(rename = "minecraft:weather_check")]
    WeatherCheck {
        raining: Option<bool>,
        thundering: Option<bool>,
    },
    /// References an external predicate by ID.
    #[serde(rename = "minecraft:reference")]
    Reference { name: String },
    /// Passes based on the current in-game time.
    #[serde(rename = "minecraft:time_check")]
    TimeCheck {
        #[serde(rename = "value")]
        range: LootFunctionLimitCountStruct,
        period: Option<u64>,
    },
    /// Passes based on a numeric value range check.
    #[serde(rename = "minecraft:value_check")]
    ValueCheck {
        value: LootFunctionNumberProviderStruct,
        range: LootFunctionLimitCountStruct,
    },
    /// Passes if an enchantment is currently active.
    #[serde(rename = "minecraft:enchantment_active_check")]
    EnchantmentActiveCheck { active: bool },
}

impl ToTokens for LootConditionStruct {
    /// Emits the matching `LootCondition::*` token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = match self {
            Self::Inverted { term } => quote! { LootCondition::Inverted(&#term) },
            Self::AnyOf { terms } => quote! { LootCondition::AnyOf(&[#(#terms),*]) },
            Self::AllOf { terms } => quote! { LootCondition::AllOf(&[#(#terms),*]) },
            Self::RandomChance { chance } => {
                quote! { LootCondition::RandomChance { chance: #chance } }
            }
            Self::RandomChanceWithEnchantedBonus {
                enchantment,
                chances,
            } => {
                let e = LitStr::new(enchantment, Span::call_site());
                if let Some(chances) = chances {
                    quote! { LootCondition::RandomChanceWithEnchantedBonus { enchantment: #e, chances: Some(&[#(#chances),*]) } }
                } else {
                    quote! { LootCondition::RandomChanceWithEnchantedBonus { enchantment: #e, chances: None } }
                }
            }
            Self::EntityProperties { entity, predicate } => {
                let entity = entity.as_deref().unwrap_or("this");
                let e = LitStr::new(entity, Span::call_site());
                let expected_type = predicate
                    .as_ref()
                    .and_then(|p| p.entity_type.as_ref())
                    .map(|t| match t {
                        StringOrVec::String(s) => quote! { Some(#s) },
                        StringOrVec::Vec(v) => {
                            v.first().map_or(quote! { None }, |s| quote! { Some(#s) })
                        }
                    })
                    .unwrap_or(quote! { None });

                let is_on_fire = predicate
                    .as_ref()
                    .and_then(|p| p.flags.as_ref())
                    .and_then(|f| f.is_on_fire)
                    .map(|v| quote! { Some(#v) })
                    .unwrap_or(quote! { None });

                let mainhand_enchantment_tag = predicate
                    .as_ref()
                    .and_then(|p| p.equipment.as_ref())
                    .and_then(|eq| eq.mainhand.as_ref())
                    .and_then(|mh| mh.predicates.as_ref())
                    .and_then(|pred| pred.minecraft_enchantments.as_ref())
                    .and_then(|enchs| enchs.first())
                    .and_then(|ench| ench.enchantments.as_ref())
                    .map(|t| match t {
                        StringOrVec::String(s) => quote! { Some(#s) },
                        StringOrVec::Vec(v) => {
                            v.first().map_or(quote! { None }, |s| quote! { Some(#s) })
                        }
                    })
                    .unwrap_or(quote! { None });

                quote! { LootCondition::EntityProperties { entity: #e, expected_type: #expected_type, is_on_fire: #is_on_fire, mainhand_enchantment_tag: #mainhand_enchantment_tag } }
            }
            Self::KilledByPlayer => quote! { LootCondition::KilledByPlayer },
            Self::EntityScores { entity, scores: _ } => {
                let entity = entity.as_deref().unwrap_or("this");
                let e = LitStr::new(entity, Span::call_site());
                quote! { LootCondition::EntityScores { entity: #e } }
            }
            Self::BlockStateProperty { block, properties } => {
                let properties: Vec<_> = properties
                    .iter()
                    .map(|(k, v)| quote! { (#k, #v) })
                    .collect();
                quote! { LootCondition::BlockStateProperty { block: #block, properties: &[#(#properties),*] } }
            }
            Self::MatchTool { predicate } => {
                if let Some(pred) = predicate {
                    if let Some(items) = &pred.items {
                        match items {
                            StringOrVec::String(s) => {
                                let s = LitStr::new(s, Span::call_site());
                                quote! { LootCondition::MatchTool { items: Some(&[#s]) } }
                            }
                            StringOrVec::Vec(v) => {
                                let v = v.iter().map(|s| LitStr::new(s, Span::call_site()));
                                quote! { LootCondition::MatchTool { items: Some(&[#(#v),*]) } }
                            }
                        }
                    } else {
                        quote! { LootCondition::MatchTool { items: None } }
                    }
                } else {
                    quote! { LootCondition::MatchTool { items: None } }
                }
            }
            Self::TableBonus {
                enchantment,
                chances,
            } => {
                let e = LitStr::new(enchantment, Span::call_site());
                quote! { LootCondition::TableBonus { enchantment: #e, chances: &[#(#chances),*] } }
            }
            Self::SurvivesExplosion => quote! { LootCondition::SurvivesExplosion },
            Self::DamageSourceProperties { predicate } => {
                let expected_source_type = predicate
                    .as_ref()
                    .and_then(|p| p.source_entity.as_ref())
                    .and_then(|e| e.entity_type.as_ref())
                    .map(|t| match t {
                        StringOrVec::String(s) => quote! { Some(#s) },
                        StringOrVec::Vec(v) => {
                            v.first().map_or(quote! { None }, |s| quote! { Some(#s) })
                        }
                    })
                    .unwrap_or(quote! { None });

                let expected_direct_type = predicate
                    .as_ref()
                    .and_then(|p| p.direct_entity.as_ref())
                    .and_then(|e| e.entity_type.as_ref())
                    .map(|t| match t {
                        StringOrVec::String(s) => quote! { Some(#s) },
                        StringOrVec::Vec(v) => {
                            v.first().map_or(quote! { None }, |s| quote! { Some(#s) })
                        }
                    })
                    .unwrap_or(quote! { None });

                quote! { LootCondition::DamageSourceProperties { expected_source_type: #expected_source_type, expected_direct_type: #expected_direct_type } }
            }
            Self::LocationCheck {
                predicate,
                offset_x,
                offset_y,
                offset_z,
            } => {
                let ox = offset_x.unwrap_or(0);
                let oy = offset_y.unwrap_or(0);
                let oz = offset_z.unwrap_or(0);
                let expected_biome = predicate
                    .as_ref()
                    .and_then(|p| p.biome.as_ref())
                    .map(|b| match b {
                        StringOrVec::String(s) => quote! { Some(#s) },
                        StringOrVec::Vec(v) => {
                            v.first().map_or(quote! { None }, |s| quote! { Some(#s) })
                        }
                    })
                    .unwrap_or(quote! { None });
                quote! { LootCondition::LocationCheck { offset_x: #ox, offset_y: #oy, offset_z: #oz, expected_biome: #expected_biome } }
            }
            Self::WeatherCheck {
                raining,
                thundering,
            } => {
                let r = raining
                    .map(|b| quote! { Some(#b) })
                    .unwrap_or(quote! { None });
                let t = thundering
                    .map(|b| quote! { Some(#b) })
                    .unwrap_or(quote! { None });
                quote! { LootCondition::WeatherCheck { raining: #r, thundering: #t } }
            }
            Self::Reference { name } => {
                let n = LitStr::new(name, Span::call_site());
                quote! { LootCondition::Reference { name: #n } }
            }
            Self::TimeCheck { range, period } => {
                let r = range.to_token_stream();
                let p = period
                    .map(|val| quote! { Some(#val) })
                    .unwrap_or(quote! { None });
                quote! { LootCondition::TimeCheck { range: #r, period: #p } }
            }
            Self::ValueCheck { value, range } => {
                let v = value.to_token_stream();
                let r = range.to_token_stream();
                quote! { LootCondition::ValueCheck { value: #v, range: #r } }
            }
            Self::EnchantmentActiveCheck { active } => {
                quote! { LootCondition::EnchantmentActiveCheck { active: #active } }
            }
        };

        tokens.extend(name);
    }
}

/// Deserialized loot function wrapper combining a function type with optional conditions.
#[derive(Deserialize, Clone, Debug)]
pub struct LootFunctionStruct {
    /// The concrete function to apply (e.g., set count, apply bonus).
    #[serde(flatten)]
    content: LootFunctionTypesStruct,
    /// Conditions that must all pass for this function to be applied, if any.
    conditions: Option<Vec<LootConditionStruct>>,
}

impl ToTokens for LootFunctionStruct {
    /// Emits a `LootFunction { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let functions_tokens = &self.content.to_token_stream();

        let conditions_tokens = if let Some(conds) = &self.conditions {
            let cond_tokens: Vec<_> = conds.iter().map(ToTokens::to_token_stream).collect();
            quote! { Some(&[#(#cond_tokens),*]) }
        } else {
            quote! { None }
        };

        tokens.extend(quote! {
            LootFunction {
                content: #functions_tokens,
                conditions: #conditions_tokens,
            }
        });
    }
}

/// The vanilla `Filterable<String>` codec accepts either a plain string or an
/// object containing a raw string.  The headless loot path has no text-filtering
/// service, so code generation preserves the raw value.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum LootFilterableStringStruct {
    Simple(String),
    Structured {
        raw: String,
        #[serde(default)]
        filtered: Option<String>,
    },
}

impl LootFilterableStringStruct {
    fn raw(&self) -> &str {
        match self {
            Self::Simple(value) => value,
            Self::Structured { raw, .. } => raw,
        }
    }
}

/// Deserialized loot function variant, tagged by the `"function"` field.
#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "function")]
pub enum LootFunctionTypesStruct {
    /// Sets the stack count using a number provider.
    #[serde(rename = "minecraft:set_count")]
    SetCount {
        /// Number provider determining the new stack size.
        count: LootFunctionNumberProviderStruct,
        /// If `true`, adds to the existing count instead of replacing it.
        add: Option<bool>,
    },
    /// Discards the selected item stack.
    #[serde(rename = "minecraft:discard")]
    DiscardItem,
    /// Sets item durability from a number provider.
    #[serde(rename = "minecraft:set_damage")]
    SetItemDamage {
        /// Number provider determining the damage fraction.
        damage: LootFunctionNumberProviderStruct,
        /// If `true`, applies the value relative to current durability.
        add: Option<bool>,
    },
    /// Attaches a seeded container-loot reference to the item.
    #[serde(rename = "minecraft:set_loot_table")]
    SetContainerLootTable {
        /// Loot table key stored in the container-loot component.
        name: String,
        /// Optional seed; vanilla defaults it to zero.
        seed: Option<i64>,
        /// Vanilla block-entity type discriminator, retained for decoding.
        #[serde(rename = "type")]
        container_type: String,
    },
    /// Sets enchantment levels on the item, optionally adding to existing levels.
    #[serde(rename = "minecraft:set_enchantments")]
    SetEnchantments {
        /// Enchantment ids mapped to number providers for their levels.
        enchantments: BTreeMap<String, LootFunctionNumberProviderStruct>,
        /// If `true`, adds the generated level to the existing level.
        #[serde(default)]
        add: bool,
    },
    /// Applies a component patch to the stack.
    #[serde(rename = "minecraft:set_components")]
    SetComponents {
        /// Component ids mapped to their values, emitted as raw JSON.
        components: BTreeMap<String, serde_json::Value>,
    },
    /// Increases count based on the level of a relevant enchantment.
    #[serde(rename = "minecraft:enchanted_count_increase")]
    EnchantedCountIncrease {
        enchantment: String,
        count: LootFunctionNumberProviderStruct,
        limit: Option<f32>,
    },
    /// Smelts the item as if processed in a furnace.
    #[serde(rename = "minecraft:furnace_smelt")]
    FurnaceSmelt,
    /// Sets the potion type on the item.
    #[serde(rename = "minecraft:set_potion")]
    SetPotion { id: String },
    /// Sets the amplifier on an ominous bottle item.
    #[serde(rename = "minecraft:set_ominous_bottle_amplifier")]
    SetOminousBottleAmplifier,
    /// Clamps the stack count to a min/max range.
    #[serde(rename = "minecraft:limit_count")]
    LimitCount {
        /// The min/max bounds to clamp the count to.
        limit: LootFunctionLimitCountStruct,
    },
    /// Applies an enchantment bonus using a named formula.
    #[serde(rename = "minecraft:apply_bonus")]
    ApplyBonus {
        /// Namespaced enchantment ID whose level feeds the formula.
        enchantment: String,
        /// Name of the bonus formula to apply.
        formula: String,
        /// Optional numeric parameters for the chosen formula.
        parameters: Option<LootFunctionBonusParameterStruct>,
    },
    /// Copies data components from the block entity source to the dropped item.
    #[serde(rename = "minecraft:copy_components")]
    CopyComponents {
        /// The source to copy components from (e.g., `"block_entity"`).
        source: String,
        /// List of component keys to copy.
        include: Vec<String>,
    },
    /// Copies specified block-state properties onto the item's `block_state` component.
    #[serde(rename = "minecraft:copy_state")]
    CopyState {
        /// Namespaced block whose state properties are copied.
        block: String,
        /// Names of the block-state properties to copy.
        properties: Vec<String>,
    },
    /// Randomly removes items from the stack to simulate explosion damage.
    #[serde(rename = "minecraft:explosion_decay")]
    ExplosionDecay,
    /// Sets written-book cover fields while preserving unspecified component fields.
    #[serde(rename = "minecraft:set_book_cover")]
    SetBookCover {
        title: Option<LootFilterableStringStruct>,
        author: Option<String>,
        generation: Option<i32>,
    },
    /// Sets firework explosion fields while preserving unspecified component fields.
    #[serde(rename = "minecraft:set_firework_explosion")]
    SetFireworkExplosion {
        shape: Option<String>,
        colors: Option<Vec<i32>>,
        fade_colors: Option<Vec<i32>>,
        trail: Option<bool>,
        twinkle: Option<bool>,
    },
    /// Replaces the selected stack's item while preserving its component patch.
    #[serde(rename = "minecraft:set_item")]
    SetItem { item: String },
    /// Updates fireworks data using vanilla's standalone list operation.
    #[serde(rename = "minecraft:set_fireworks")]
    SetFireworks {
        explosions: Option<FireworkExplosionOperationStruct>,
        flight_duration: Option<u8>,
    },
    /// Writes the item's custom or item-name component from a text component.
    #[serde(rename = "minecraft:set_name")]
    SetName {
        /// The vanilla text component (object or plain string), emitted as raw JSON.
        name: serde_json::Value,
        /// Which component to write; vanilla defaults to `custom_name`.
        target: Option<String>,
    },
    /// Fills a container item's contents component from nested loot entries.
    #[serde(rename = "minecraft:set_contents")]
    SetContainerContents {
        /// The container-component manipulator; only `minecraft:container` is modelled.
        #[serde(rename = "component")]
        manipulator: String,
        /// Nested entries expanded into the item's container slots in order.
        entries: Vec<LootPoolEntryStruct>,
    },
}

#[derive(Deserialize, Clone, Debug)]
pub struct FireworkExplosionStruct {
    shape: String,
    #[serde(default)]
    colors: Vec<i32>,
    #[serde(default)]
    fade_colors: Vec<i32>,
    #[serde(default)]
    has_trail: bool,
    #[serde(default)]
    has_twinkle: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct ListOperationStruct {
    mode: String,
    offset: Option<usize>,
    size: Option<usize>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct FireworkExplosionOperationStruct {
    values: Vec<FireworkExplosionStruct>,
    operation: ListOperationStruct,
}

impl ToTokens for LootFunctionTypesStruct {
    /// Emits the matching `LootFunctionTypes::*` token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = match self {
            Self::SetCount { count, add } => {
                let count = count.to_token_stream();
                let add = add.unwrap_or(false);
                quote! { LootFunctionTypes::SetCount { count: #count, add: #add } }
            }
            Self::DiscardItem => {
                quote! { LootFunctionTypes::DiscardItem }
            }
            Self::SetItemDamage { damage, add } => {
                let damage = damage.to_token_stream();
                let add = add.unwrap_or(false);
                quote! { LootFunctionTypes::SetItemDamage { damage: #damage, add: #add } }
            }
            Self::SetContainerLootTable { name, seed, .. } => {
                let name = LitStr::new(name, Span::call_site());
                let seed = seed.unwrap_or(0);
                quote! { LootFunctionTypes::SetContainerLootTable { name: #name, seed: #seed } }
            }
            Self::SetEnchantments { enchantments, add } => {
                let enchantments = enchantments.iter().map(|(enchantment, level)| {
                    let enchantment = LitStr::new(enchantment, Span::call_site());
                    quote! { (#enchantment, #level) }
                });
                quote! {
                    LootFunctionTypes::SetEnchantments {
                        enchantments: &[#(#enchantments),*],
                        add: #add,
                    }
                }
            }
            Self::SetComponents { components } => {
                let components = components.iter().map(|(component, value)| {
                    let value = value.to_string();
                    quote! { (#component, #value) }
                });
                quote! { LootFunctionTypes::SetComponents { components: &[#(#components),*] } }
            }
            Self::SetOminousBottleAmplifier => {
                quote! { LootFunctionTypes::SetOminousBottleAmplifier }
            }
            Self::FurnaceSmelt => {
                quote! { LootFunctionTypes::FurnaceSmelt }
            }
            Self::SetPotion { id } => {
                let i = LitStr::new(id, Span::call_site());
                quote! { LootFunctionTypes::SetPotion { id: #i } }
            }
            Self::EnchantedCountIncrease {
                enchantment,
                count,
                limit,
            } => {
                let e = LitStr::new(enchantment, Span::call_site());
                let c = count.to_token_stream();
                let l = limit
                    .map(|val| quote! { Some(#val) })
                    .unwrap_or(quote! { None });
                quote! { LootFunctionTypes::EnchantedCountIncrease { enchantment: #e, count: #c, limit: #l } }
            }
            Self::LimitCount { limit } => {
                let min = if let Some(min) = limit.min {
                    quote! { Some(#min) }
                } else {
                    quote! { None }
                };
                let max = if let Some(max) = limit.max {
                    quote! { Some(#max) }
                } else {
                    quote! { None }
                };
                quote! { LootFunctionTypes::LimitCount { min: #min, max: #max } }
            }
            Self::ApplyBonus {
                enchantment,
                formula,
                parameters,
            } => {
                let parameters = if let Some(params) = parameters {
                    let params = params.to_token_stream();
                    quote! { Some(#params) }
                } else {
                    quote! { None }
                };

                quote! {
                    LootFunctionTypes::ApplyBonus {
                        enchantment: #enchantment,
                        formula: #formula,
                        parameters: #parameters,
                    }
                }
            }
            Self::CopyComponents { source, include } => {
                quote! {
                    LootFunctionTypes::CopyComponents {
                        source: #source,
                        include: &[#(#include),*],
                    }
                }
            }
            Self::CopyState { block, properties } => {
                quote! {
                    LootFunctionTypes::CopyState {
                        block: #block,
                        properties: &[#(#properties),*],
                    }
                }
            }
            Self::ExplosionDecay => {
                quote! { LootFunctionTypes::ExplosionDecay }
            }
            Self::SetBookCover {
                title,
                author,
                generation,
            } => {
                let title = title
                    .as_ref()
                    .map(|value| LitStr::new(value.raw(), Span::call_site()))
                    .map(|value| quote! { Some(#value) })
                    .unwrap_or_else(|| quote! { None });
                let author = author
                    .as_ref()
                    .map(|value| LitStr::new(value, Span::call_site()))
                    .map(|value| quote! { Some(#value) })
                    .unwrap_or_else(|| quote! { None });
                let generation = generation
                    .map(|value| quote! { Some(#value) })
                    .unwrap_or_else(|| quote! { None });
                quote! {
                    LootFunctionTypes::SetBookCover {
                        title: #title,
                        author: #author,
                        generation: #generation,
                    }
                }
            }
            Self::SetFireworkExplosion {
                shape,
                colors,
                fade_colors,
                trail,
                twinkle,
            } => {
                let shape = shape
                    .as_ref()
                    .map(|value| LitStr::new(value, Span::call_site()))
                    .map(|value| quote! { Some(#value) })
                    .unwrap_or_else(|| quote! { None });
                let colors = colors
                    .as_ref()
                    .map(|values| quote! { Some(&[#(#values),*]) })
                    .unwrap_or_else(|| quote! { None });
                let fade_colors = fade_colors
                    .as_ref()
                    .map(|values| quote! { Some(&[#(#values),*]) })
                    .unwrap_or_else(|| quote! { None });
                let trail = trail
                    .map(|value| quote! { Some(#value) })
                    .unwrap_or_else(|| quote! { None });
                let twinkle = twinkle
                    .map(|value| quote! { Some(#value) })
                    .unwrap_or_else(|| quote! { None });
                quote! {
                    LootFunctionTypes::SetFireworkExplosion {
                        shape: #shape,
                        colors: #colors,
                        fade_colors: #fade_colors,
                        trail: #trail,
                        twinkle: #twinkle,
                    }
                }
            }
            Self::SetItem { item } => {
                let item = LitStr::new(item, Span::call_site());
                quote! { LootFunctionTypes::SetItem { item: #item } }
            }
            Self::SetName { name, target } => {
                let raw = serde_json::to_string(name).unwrap_or_default();
                let name = LitStr::new(&raw, Span::call_site());
                let target = match target.as_deref() {
                    Some("item_name") => quote! { LootNameTarget::ItemName },
                    // `SetNameFunction.Target.CODEC` defaults to `CUSTOM_NAME`
                    // (`SetNameFunction.java:38`).
                    _ => quote! { LootNameTarget::CustomName },
                };
                quote! { LootFunctionTypes::SetName { name: #name, target: #target } }
            }
            Self::SetContainerContents {
                manipulator,
                entries,
            } => {
                if manipulator != "minecraft:container" {
                    panic!("unsupported SetContainerContents manipulator: {manipulator}");
                }
                let entries = entries.iter().map(ToTokens::to_token_stream);
                quote! { LootFunctionTypes::SetContainerContents { entries: &[#(#entries),*] } }
            }
            Self::SetFireworks {
                explosions,
                flight_duration,
            } => {
                let explosions = explosions.as_ref().map_or_else(
                    || quote! { None },
                    |operation| {
                        let values = operation.values.iter().map(|value| {
                            let shape = LitStr::new(&value.shape, Span::call_site());
                            let colors = &value.colors;
                            let fade_colors = &value.fade_colors;
                            let has_trail = value.has_trail;
                            let has_twinkle = value.has_twinkle;
                            quote! {
                                LootFireworkExplosion {
                                    shape: #shape,
                                    colors: &[#(#colors),*],
                                    fade_colors: &[#(#fade_colors),*],
                                    has_trail: #has_trail,
                                    has_twinkle: #has_twinkle,
                                }
                            }
                        });
                        let operation = match operation.operation.mode.as_str() {
                            "replace_all" => quote! { LootListOperation::ReplaceAll },
                            "append" => quote! { LootListOperation::Append },
                            "insert" => {
                                let offset = operation.operation.offset.unwrap_or(0);
                                quote! { LootListOperation::Insert { offset: #offset } }
                            }
                            "replace_section" => {
                                let offset = operation.operation.offset.unwrap_or(0);
                                let size = operation
                                    .operation
                                    .size
                                    .map_or_else(|| quote! { None }, |size| quote! { Some(#size) });
                                quote! { LootListOperation::ReplaceSection { offset: #offset, size: #size } }
                            }
                            mode => panic!("unsupported SetFireworks list operation: {mode}"),
                        };
                        quote! {
                            Some(LootFireworkExplosionOperation {
                                values: &[#(#values),*],
                                operation: #operation,
                            })
                        }
                    },
                );
                let flight_duration = flight_duration
                    .map_or_else(|| quote! { None }, |value| quote! { Some(#value) });
                quote! {
                    LootFunctionTypes::SetFireworks {
                        explosions: #explosions,
                        flight_duration: #flight_duration,
                    }
                }
            }
        };

        tokens.extend(name);
    }
}

/// Deserialized number provider for loot function count values.
#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "type")]
pub enum LootFunctionNumberProviderStruct {
    /// Draws a uniformly random value between `min` and `max` (inclusive).
    #[serde(rename = "minecraft:uniform")]
    Uniform {
        /// Lower bound of the uniform range.
        min: f32,
        /// Upper bound of the uniform range.
        max: f32,
    },
    /// Draws from a binomial distribution with `n` trials and success probability `p`.
    #[serde(rename = "minecraft:binomial")]
    Binomial {
        /// Number of trials.
        n: f32,
        /// Probability of success per trial.
        p: f32,
    },
    /// Always returns the fixed value.
    #[serde(rename = "minecraft:constant", untagged)]
    Constant(f32),
}

impl ToTokens for LootFunctionNumberProviderStruct {
    /// Emits the matching `LootFunctionNumberProvider::*` token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = match self {
            Self::Constant(value) => {
                quote! { LootFunctionNumberProvider::Constant { value: #value } }
            }
            Self::Uniform { min, max } => {
                quote! { LootFunctionNumberProvider::Uniform { min: #min, max: #max } }
            }
            Self::Binomial { n, p } => {
                quote! { LootFunctionNumberProvider::Binomial { n: #n, p: #p } }
            }
        };

        tokens.extend(name);
    }
}

/// Deserialized min/max bounds used by the `LimitCount` loot function.
#[derive(Deserialize, Clone, Debug)]
pub struct LootFunctionLimitCountStruct {
    /// Inclusive lower bound; count will not go below this value.
    min: Option<f32>,
    /// Inclusive upper bound; count will not exceed this value.
    max: Option<f32>,
}

impl ToTokens for LootFunctionLimitCountStruct {
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let min = self
            .min
            .map(|val| quote! { Some(#val) })
            .unwrap_or(quote! { None });
        let max = self
            .max
            .map(|val| quote! { Some(#val) })
            .unwrap_or(quote! { None });
        tokens.extend(quote! { (#min, #max) });
    }
}

/// Deserialized bonus parameters for the `ApplyBonus` loot function.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum LootFunctionBonusParameterStruct {
    /// A flat multiplier applied to the enchantment level.
    Multiplier {
        /// The bonus multiplier value.
        #[serde(rename = "bonusMultiplier")]
        bonus_multiplier: i32,
    },
    /// Probability-based bonus using extra attempts per enchantment level.
    Probability {
        /// Extra drop attempts added per enchantment level.
        extra: i32,
        /// Per-attempt success probability.
        probability: f32,
    },
}

impl ToTokens for LootFunctionBonusParameterStruct {
    /// Emits the matching `LootFunctionBonusParameter::*` token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = match self {
            Self::Multiplier { bonus_multiplier } => {
                quote! { LootFunctionBonusParameter::Multiplier { bonus_multiplier: #bonus_multiplier } }
            }
            Self::Probability { extra, probability } => {
                quote! { LootFunctionBonusParameter::Probability { extra: #extra, probability: #probability } }
            }
        };

        tokens.extend(name);
    }
}

/// Deserialized loot pool entry combining an entry type with optional conditions and functions.
#[derive(Deserialize, Clone, Debug)]
pub struct LootPoolEntryStruct {
    /// The concrete entry type (item, alternatives, etc.).
    #[serde(flatten)]
    content: LootPoolEntryTypesStruct,
    /// Relative probability weight; higher values are more likely.
    #[serde(default = "default_weight")]
    weight: i32,
    /// Quality of the entry, used to modify weight based on luck.
    #[serde(default)]
    quality: i32,
    /// Conditions that must all pass for this entry to be evaluated.
    conditions: Option<Vec<LootConditionStruct>>,
    /// Functions applied to the item if this entry is selected.
    functions: Option<Vec<LootFunctionStruct>>,
}

fn default_weight() -> i32 {
    1
}

impl ToTokens for LootPoolEntryStruct {
    /// Emits a `LootPoolEntry { … }` struct literal token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let content = &self.content;
        let weight = self.weight;
        let quality = self.quality;
        let conditions_tokens = if let Some(conds) = &self.conditions {
            let cond_tokens: Vec<_> = conds.iter().map(ToTokens::to_token_stream).collect();
            quote! { Some(&[#(#cond_tokens),*]) }
        } else {
            quote! { None }
        };
        let functions_tokens = if let Some(fns) = &self.functions {
            let cond_tokens: Vec<_> = fns.iter().map(ToTokens::to_token_stream).collect();
            quote! { Some(&[#(#cond_tokens),*]) }
        } else {
            quote! { None }
        };

        tokens.extend(quote! {
            LootPoolEntry {
                content: #content,
                weight: #weight,
                quality: #quality,
                conditions: #conditions_tokens,
                functions: #functions_tokens,
            }
        });
    }
}

/// Deserialized loot table category, tagged by its `"type"` field.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename = "snake_case")]
pub enum LootTableTypeStruct {
    /// Nothing will be dropped.
    #[default]
    #[serde(rename = "minecraft:empty")]
    Empty,
    /// Entity loot will be dropped.
    #[serde(rename = "minecraft:entity")]
    Entity,
    /// Block drops will be generated.
    #[serde(rename = "minecraft:block")]
    Block,
    /// Chest loot will be generated.
    #[serde(rename = "minecraft:chest")]
    Chest,
    /// Mob equipment will be generated.
    #[serde(rename = "minecraft:equipment")]
    Equipment,
}

impl ToTokens for LootTableTypeStruct {
    /// Emits the matching `LootTableType::*` token stream for code generation.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = match self {
            Self::Empty => quote! { LootTableType::Empty },
            Self::Entity => quote! { LootTableType::Entity },
            Self::Block => quote! { LootTableType::Block },
            Self::Chest => quote! { LootTableType::Chest },
            Self::Equipment => quote! { LootTableType::Equipment },
        };

        tokens.extend(name);
    }
}

/// Root of the vanilla loot-table datapack directory, relative to the codegen crate.
const LOOT_TABLE_DIR: &str = "../../assets/datapack/data/minecraft/loot_table";

/// Directories whose tables are generated with the full loot model
/// ([`LootTableStruct`]): block drops, entity drops and mob equipment.
const FULL_MODEL_DIRS: [&str; 3] = ["blocks", "entities", "equipment"];

/// Converts a relative table path (e.g. `"blocks/stone"`) to the identifier of
/// its generated static (e.g. `BLOCKS_STONE`).
fn table_ident(relative: &str) -> Ident {
    format_ident!("{}", relative.replace('/', "_").to_shouty_snake_case())
}

fn table_exists(relative: &str) -> bool {
    Path::new(LOOT_TABLE_DIR)
        .join(format!("{relative}.json"))
        .is_file()
}

/// The loot table a block drops, as a `&'static LootTable` expression, or
/// `None` for blocks without one (e.g. air).
///
/// Vanilla keys a block's table by its own id (`blocks/<name>`), except for the
/// wall-mounted variants that copy the floor block's table via
/// `BlockBehaviour.Properties.overrideLootTable` / `dropsLike` (`wall_torch` drops
/// `blocks/torch`, `oak_wall_sign` drops `blocks/oak_sign`, ...). None of those has a
/// file of its own, so they resolve to the table of the name with `wall_` removed.
pub fn block_loot_table_tokens(block_name: &str) -> TokenStream {
    let own = format!("blocks/{block_name}");
    let relative = if table_exists(&own) {
        Some(own)
    } else if block_name.contains("wall_") {
        let floor = format!("blocks/{}", block_name.replacen("wall_", "", 1));
        table_exists(&floor).then_some(floor)
    } else {
        None
    };
    match relative {
        Some(relative) => {
            let ident = table_ident(&relative);
            quote! { Some(&crate::loot_table::#ident) }
        }
        None => quote! { None },
    }
}

/// The default loot table of an entity type (`entities/<name>`), as a
/// `&'static LootTable` expression, or `None` if vanilla has no such table.
pub fn entity_loot_table_tokens(entity_name: &str) -> TokenStream {
    let relative = format!("entities/{entity_name}");
    if table_exists(&relative) {
        let ident = table_ident(&relative);
        quote! { Some(&crate::loot_table::#ident) }
    } else {
        quote! { None }
    }
}

/// Recursively collects `(relative_stem_path, path)` for every `*.json` file
/// under `dir`, with forward-slash relative paths rooted at `base`.
fn collect_json_paths(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let entries =
        fs::read_dir(dir).unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()));
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_json_paths(base, &path, out);
        } else if path.extension().is_some_and(|ext| ext == "json") {
            let relative = path
                .strip_prefix(base)
                .unwrap()
                .with_extension("")
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((relative, path));
        }
    }
}

/// Generates `pumpkin-data/src/generated/loot_table.rs`:
///
/// - one full-model `LootTable` static per block, entity and equipment table, looked up by
///   [`get_loot_table`] and referenced from `Block::loot_table` /
///   `EntityType::loot_table`;
/// - one `ChestLootTable` static per chest table, looked up by
///   `get_chest_loot_table`.
///
/// Both lookups accept the namespaced key (`minecraft:blocks/stone`) and the bare
/// path (`blocks/stone`).
pub fn build() -> TokenStream {
    let base = Path::new(LOOT_TABLE_DIR);
    let mut all_tokens = TokenStream::new();

    let mut files = Vec::new();
    for dir in FULL_MODEL_DIRS {
        collect_json_paths(base, &base.join(dir), &mut files);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    // Emit one set of statics per file
    let mut lookup_rows: Vec<(String, Ident)> = Vec::with_capacity(files.len() * 2);
    for (relative, path) in &files {
        let content = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let table: LootTableStruct = serde_json::from_str(&content)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
        let ident = table_ident(relative);
        all_tokens.extend(quote! {
            pub static #ident: LootTable = #table;
        });
        lookup_rows.push((format!("minecraft:{relative}"), ident.clone()));
        lookup_rows.push((relative.clone(), ident));
    }
    lookup_rows.sort_by(|a, b| a.0.cmp(&b.0));
    let lookup_len = lookup_rows.len();
    let lookup_rows = lookup_rows
        .iter()
        .map(|(key, ident)| quote! { (#key, &#ident) });

    let chest_lookup = chest::build(base, &mut all_tokens);
    let chest_keys = chest_lookup.iter().map(|(key, _, _)| key);
    let chest_short_keys = chest_lookup.iter().map(|(_, short, _)| short);
    let chest_idents = chest_lookup.iter().map(|(_, _, ident)| ident);

    quote! {
        pub use pumpkin_util::loot_table::*;

        #all_tokens

        static LOOT_TABLES_BY_KEY: [(&str, &LootTable); #lookup_len] = [#(#lookup_rows),*];

        /// Looks up a block, entity or equipment loot table by key (`minecraft:blocks/stone`
        /// or `blocks/stone`).
        #[must_use]
        pub fn get_loot_table(key: &str) -> Option<&'static LootTable> {
            LOOT_TABLES_BY_KEY
                .binary_search_by_key(&key, |&(k, _)| k)
                .ok()
                .map(|i| LOOT_TABLES_BY_KEY[i].1)
        }

        /// Looks up a chest loot table by key (`minecraft:chests/simple_dungeon` or
        /// `chests/simple_dungeon`).
        #[must_use]
        pub fn get_chest_loot_table(key: &str) -> Option<&'static ChestLootTable> {
            match key {
                #(#chest_keys | #chest_short_keys => Some(&#chest_idents),)*
                _ => None,
            }
        }
    }
}

/// The chest-loot model (`ChestLootTable`), used for every `loot_table/chests/`
/// table. It keeps the item entries, their `set_count` ranges and any
/// `minecraft:enchant_randomly` options, which is what the chest-filling path in
/// `pumpkin::world::loot` consumes.
mod chest {
    use std::{fs, path::Path};

    use heck::ToShoutySnakeCase;
    use proc_macro2::{Ident, Span, TokenStream};
    use quote::{format_ident, quote};
    use serde::Deserialize;
    use syn::LitStr;

    /// `rolls` can be a bare float or an object with `type/min/max`.
    #[derive(Deserialize, Clone, Debug)]
    #[serde(untagged)]
    enum RollsStruct {
        Constant(f32),
        Provider {
            #[allow(dead_code)]
            #[serde(rename = "type")]
            provider_type: String,
            #[allow(dead_code)]
            #[serde(default)]
            min: f32,
            #[serde(default)]
            max: f32,
        },
    }

    impl RollsStruct {
        fn min(&self) -> i32 {
            match self {
                Self::Constant(v) => v.round() as i32,
                Self::Provider { min, .. } => min.round() as i32,
            }
        }
        fn max(&self) -> i32 {
            match self {
                Self::Constant(v) => v.round() as i32,
                Self::Provider { max, .. } => max.round() as i32,
            }
        }
    }

    /// A `set_count` count provider (uniform or constant).
    #[derive(Deserialize, Clone, Debug)]
    #[serde(untagged)]
    enum CountStruct {
        Constant(f32),
        Provider {
            #[serde(rename = "type")]
            #[allow(dead_code)]
            provider_type: String,
            #[serde(default)]
            min: f32,
            #[serde(default)]
            max: f32,
        },
    }

    impl CountStruct {
        fn min(&self) -> i32 {
            match self {
                Self::Constant(v) => v.round() as i32,
                Self::Provider { min, .. } => min.round() as i32,
            }
        }
        fn max(&self) -> i32 {
            match self {
                Self::Constant(v) => v.round() as i32,
                Self::Provider { max, .. } => max.round() as i32,
            }
        }
    }

    /// `options` of an `minecraft:enchant_randomly` function: either a single
    /// enchantment id, a `#`-prefixed enchantment tag key, or an explicit id list.
    #[derive(Deserialize, Clone, Debug)]
    #[serde(untagged)]
    enum EnchantRandomlyOptionsStruct {
        Single(String),
        Multiple(Vec<String>),
    }

    #[derive(Deserialize, Clone, Debug)]
    struct EntryFunctionStruct {
        function: String,
        count: Option<CountStruct>,
        options: Option<EnchantRandomlyOptionsStruct>,
    }

    /// A single entry inside a pool.
    #[derive(Deserialize, Clone, Debug)]
    struct PoolEntryStruct {
        #[serde(rename = "type")]
        entry_type: String,
        /// Item name (only for `minecraft:item`).
        name: Option<String>,
        /// Weight (default 1 if absent).
        #[serde(default = "default_weight")]
        weight: i32,
        /// Optional list of functions.
        #[serde(default)]
        functions: Vec<EntryFunctionStruct>,
    }

    fn default_weight() -> i32 {
        1
    }

    #[derive(Deserialize, Clone, Debug)]
    struct PoolStruct {
        entries: Vec<PoolEntryStruct>,
        rolls: RollsStruct,
    }

    /// Top-level chest loot table JSON.
    #[derive(Deserialize, Clone, Debug)]
    struct ChestLootTableJson {
        pools: Vec<PoolStruct>,
    }

    /// Convert a relative path (e.g. `"trial_chambers/entrance"`) to a Minecraft
    /// namespaced key (e.g. `"minecraft:chests/trial_chambers/entrance"`).
    fn path_to_key(relative: &str) -> String {
        format!("minecraft:chests/{relative}")
    }

    /// Convert a file stem path to a valid Rust SCREAMING_SNAKE_CASE identifier prefix.
    /// e.g. `"trial_chambers/entrance"` -> `"CHESTS_TRIAL_CHAMBERS_ENTRANCE"`
    fn path_to_ident(relative: &str) -> String {
        format!("chests/{relative}")
            .replace('/', "_")
            .to_shouty_snake_case()
    }

    /// Reads every chest loot JSON under `loot_table/chests/` (recursively) and
    /// emits one `ChestLootTable` static per file (`CHESTS_<PATH>`), returning the
    /// statics plus the `(full key, short key, ident)` triples for the lookup.
    pub(super) fn build(base: &Path, tokens: &mut TokenStream) -> Vec<(LitStr, LitStr, Ident)> {
        let base = base.join("chests");

        // Collect all JSON files recursively, sorted for deterministic output.
        let mut files: Vec<(String, ChestLootTableJson)> = collect_json_files(&base, &base);
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut lookup = Vec::new();

        for (relative_path, table) in &files {
            let prefix = path_to_ident(relative_path);
            let key = path_to_key(relative_path);
            let table_ident = format_ident!("{}", prefix);

            let pool_tokens = emit_table(&prefix, table, tokens);

            let pools_ident = format_ident!("{}_POOLS", prefix);
            tokens.extend(quote! {
                static #pools_ident: &[ChestLootPool] = &[#(#pool_tokens),*];
                pub static #table_ident: ChestLootTable = ChestLootTable { pools: #pools_ident };
            });

            lookup.push((
                LitStr::new(&key, Span::call_site()),
                LitStr::new(&format!("chests/{relative_path}"), Span::call_site()),
                table_ident,
            ));
        }

        lookup
    }

    /// Emit static entry arrays and pool literals for one table.
    /// Returns the list of `ChestLootPool` literals (one per pool).
    fn emit_table(
        prefix: &str,
        table: &ChestLootTableJson,
        tokens: &mut TokenStream,
    ) -> Vec<TokenStream> {
        let mut pool_literals = Vec::new();

        for (pool_idx, pool) in table.pools.iter().enumerate() {
            let min_rolls = pool.rolls.min();
            let max_rolls = pool.rolls.max();

            let mut entry_literals = Vec::new();
            let mut empty_weight: i32 = 0;

            for entry in &pool.entries {
                match entry.entry_type.as_str() {
                    "minecraft:empty" => {
                        empty_weight += entry.weight;
                    }
                    "minecraft:item" => {
                        let name = match &entry.name {
                            Some(n) => n.clone(),
                            None => continue, // malformed, skip
                        };
                        let weight = entry.weight;

                        // Extract min/max count from the first `set_count` function.
                        let (min_count, max_count) = entry
                            .functions
                            .iter()
                            .find(|f| f.function == "minecraft:set_count")
                            .and_then(|f| f.count.as_ref())
                            .map(|c| (c.min(), c.max()))
                            .unwrap_or((1, 1));

                        // Capture the `options` of an `minecraft:enchant_randomly`
                        // function, if any. Vanilla resolves an absent `options`
                        // field to every registered enchantment
                        // (`EnchantRandomlyFunction.java:75-77`), encoded here as an
                        // empty candidate list.
                        let enchant_randomly = entry
                            .functions
                            .iter()
                            .find(|f| f.function == "minecraft:enchant_randomly")
                            .map(|f| match &f.options {
                                Some(EnchantRandomlyOptionsStruct::Single(value)) => {
                                    vec![LitStr::new(value, Span::call_site())]
                                }
                                Some(EnchantRandomlyOptionsStruct::Multiple(values)) => values
                                    .iter()
                                    .map(|value| LitStr::new(value, Span::call_site()))
                                    .collect(),
                                None => Vec::new(),
                            });
                        let enchant_randomly_tokens = enchant_randomly.map_or_else(
                            || quote! { None },
                            |options| quote! { Some(&[#(#options),*]) },
                        );

                        let name_lit = LitStr::new(&name, Span::call_site());
                        entry_literals.push(quote! {
                            ChestLootEntry {
                                item: #name_lit,
                                weight: #weight,
                                min_count: #min_count,
                                max_count: #max_count,
                                enchant_randomly: #enchant_randomly_tokens,
                            }
                        });
                    }
                    _ => {} // skip loot_table refs, dynamic, etc.
                }
            }

            // Emit the entries static array.
            let entries_ident = format_ident!("{}_POOL{}_ENTRIES", prefix, pool_idx);
            tokens.extend(quote! {
                static #entries_ident: &[ChestLootEntry] = &[#(#entry_literals),*];
            });

            pool_literals.push(quote! {
                ChestLootPool {
                    entries: #entries_ident,
                    min_rolls: #min_rolls,
                    max_rolls: #max_rolls,
                    empty_weight: #empty_weight,
                }
            });
        }

        pool_literals
    }

    /// Recursively collect all `*.json` files under `dir`, returning a vec of
    /// `(relative_stem_path, parsed_table)`.
    fn collect_json_files(base: &Path, dir: &Path) -> Vec<(String, ChestLootTableJson)> {
        let mut result = Vec::new();
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return result,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                result.extend(collect_json_files(base, &path));
            } else if path.extension().and_then(|s| s.to_str()) == Some("json") {
                // Build relative stem: e.g. "trial_chambers/entrance"
                let rel = path.strip_prefix(base).unwrap();
                let stem = rel.with_extension("");
                // Use forward slashes on all platforms.
                let relative = stem
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");

                let raw = match fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("Warning: could not read {}: {e}", path.display());
                        continue;
                    }
                };

                match serde_json::from_str::<ChestLootTableJson>(&raw) {
                    Ok(table) => result.push((relative, table)),
                    Err(e) => eprintln!("Warning: could not parse {}: {e}", path.display()),
                }
            }
        }

        result
    }
}

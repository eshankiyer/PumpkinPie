#![allow(
    unused,
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    clippy::undocumented_unsafe_blocks,
    clippy::if_then_some_else_none,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

#[rustfmt::skip]
#[path = "generated/chunk_view_lut.rs"]
pub mod chunk_view_lut;

#[rustfmt::skip]
#[path = "generated/loot_table.rs"]
pub mod loot_table;
pub use loot_table as chest_loot_table;

#[cfg(feature = "item")]
#[rustfmt::skip]
#[path = "generated/item.rs"]
pub mod item;

#[cfg(feature = "item")]
pub mod item_stack;

#[cfg(feature = "item")]
pub mod trim;

#[cfg(feature = "packet")]
#[rustfmt::skip]
#[path = "generated/packet.rs"]
pub mod packet;

#[cfg(feature = "jukebox_song")]
#[rustfmt::skip]
#[path = "generated/jukebox_song.rs"]
pub mod jukebox_song;

#[cfg(feature = "translation")]
#[rustfmt::skip]
#[path = "generated/translation.rs"]
pub mod translation;

#[cfg(feature = "registry")]
#[rustfmt::skip]
#[path = "generated/registry.rs"]
pub mod registry;

#[cfg(feature = "screen")]
#[rustfmt::skip]
#[path = "generated/screen.rs"]
pub mod screen;

#[cfg(feature = "particle")]
#[rustfmt::skip]
#[path = "generated/particle.rs"]
pub mod particle;

#[cfg(feature = "statistic")]
#[rustfmt::skip]
#[path = "generated/statistic.rs"]
pub mod statistic;

#[cfg(feature = "sound")]
#[rustfmt::skip]
#[path = "generated/sound_category.rs"]
mod sound_category;

#[cfg(feature = "sound")]
#[rustfmt::skip]
#[path = "generated/sound.rs"]
mod sound_enum;

#[cfg(feature = "sound")]
pub mod sound {
    pub use crate::sound_category::*;
    pub use crate::sound_enum::*;
}

#[cfg(feature = "advancement")]
#[rustfmt::skip]
#[path = "generated/advancement.rs"]
pub mod advancement;

#[cfg(feature = "advancement")]
pub mod advancement_data;

#[cfg(feature = "advancement")]
pub use advancement::*;

#[cfg(feature = "recipes")]
#[rustfmt::skip]
#[path = "generated/recipes.rs"]
pub mod recipes;

#[cfg(all(feature = "recipes", feature = "item"))]
pub mod smithing;

#[cfg(feature = "data_component")]
#[rustfmt::skip]
#[path = "generated/data_component.rs"]
pub mod data_component;

#[cfg(feature = "item")]
#[rustfmt::skip]
#[path = "generated/item_id_remap.rs"]
pub mod item_id_remap;

#[cfg(feature = "data_component")]
#[rustfmt::skip]
#[path = "generated/data_component_type_id_remap.rs"]
pub mod data_component_type_id_remap;

#[cfg(feature = "data_component")]
pub mod data_component_impl;

#[cfg(feature = "attributes")]
#[rustfmt::skip]
#[path = "generated/attributes.rs"]
pub mod attributes;

#[cfg(feature = "attributes")]
#[rustfmt::skip]
#[path = "generated/attribute_id_remap.rs"]
pub mod attribute_id_remap;

#[cfg(feature = "tracked_data")]
#[rustfmt::skip]
#[path = "generated/tracked_data.rs"]
pub mod tracked_data;

#[cfg(feature = "meta_data_type")]
#[rustfmt::skip]
#[path = "generated/meta_data_type.rs"]
pub mod meta_data_type;

#[cfg(feature = "noise_parameter")]
#[rustfmt::skip]
#[path = "generated/noise_parameter.rs"]
pub mod noise_parameter;

#[cfg(feature = "biome")]
#[expect(clippy::unreachable)]
#[rustfmt::skip]
#[path = "generated/biome.rs"]
pub mod biome;

#[cfg(feature = "chunk_status")]
#[rustfmt::skip]
#[path = "generated/chunk_status.rs"]
pub mod chunk_status;

#[cfg(feature = "chunk")]
pub mod chunk {
    #[cfg(feature = "biome")]
    pub use super::biome::*;
    #[cfg(feature = "chunk_status")]
    pub use super::chunk_status::ChunkStatus;
    #[cfg(feature = "noise_parameter")]
    pub use super::noise_parameter::*;
}

#[cfg(feature = "game_event")]
#[rustfmt::skip]
#[path = "generated/game_event.rs"]
pub mod game_event;

#[cfg(feature = "game_rules")]
#[rustfmt::skip]
#[path ="generated/game_rules.rs"]
pub mod game_rules;

#[cfg(feature = "entity_pose")]
#[rustfmt::skip]
#[path = "generated/entity_pose.rs"]
mod entity_pose;

#[cfg(feature = "entity_status")]
#[rustfmt::skip]
#[path = "generated/entity_status.rs"]
pub mod entity_status;

#[cfg(feature = "entity_type")]
#[rustfmt::skip]
#[path = "generated/entity_type.rs"]
mod entity_type;

#[cfg(feature = "spawn_egg")]
#[rustfmt::skip]
#[path = "generated/spawn_egg.rs"]
mod spawn_egg;

#[cfg(feature = "dimension")]
#[rustfmt::skip]
#[path = "generated/dimension.rs"]
pub mod dimension;

#[cfg(feature = "environment_attribute")]
#[rustfmt::skip]
#[path = "generated/environment_attribute.rs"]
pub mod environment_attribute;

#[cfg(feature = "environment_attribute")]
pub use environment_attribute::*;

#[cfg(feature = "enchantment")]
#[rustfmt::skip]
#[path = "generated/enchantment.rs"]
pub mod enchantment;

#[cfg(feature = "enchantment")]
pub use enchantment::*;

#[cfg(feature = "entity")]
pub mod entity {
    #[cfg(feature = "entity_pose")]
    pub use super::entity_pose::*;
    #[cfg(feature = "entity_status")]
    pub use super::entity_status::*;
    #[cfg(feature = "entity_type")]
    pub use super::entity_type::*;
    #[cfg(feature = "spawn_egg")]
    pub use super::spawn_egg::*;
}

#[cfg(feature = "world_event")]
#[rustfmt::skip]
#[path = "generated/world_event.rs"]
mod world_event;

#[cfg(feature = "message_type")]
#[rustfmt::skip]
#[path = "generated/message_type.rs"]
mod message_type;

#[cfg(feature = "world")]
pub mod world {
    #[cfg(feature = "message_type")]
    pub use super::message_type::*;
    #[cfg(feature = "world_event")]
    pub use super::world_event::*;
}

#[rustfmt::skip]
#[path = "generated/placed_feature.rs"]
pub mod placed_feature;

#[rustfmt::skip]
#[path = "generated/configured_feature.rs"]
pub mod configured_feature;

#[cfg(feature = "scoreboard")]
#[rustfmt::skip]
#[path = "generated/scoreboard_slot.rs"]
pub mod scoreboard;

#[cfg(feature = "damage")]
#[rustfmt::skip]
#[path = "generated/damage_type.rs"]
pub mod damage;

#[cfg(feature = "fluid")]
#[rustfmt::skip]
#[path = "generated/fluid.rs"]
pub mod fluid;

#[cfg(feature = "block")]
#[expect(clippy::unreachable)]
#[rustfmt::skip]
#[path = "generated/block.rs"]
pub mod block_properties;

#[cfg(feature = "block")]
#[rustfmt::skip]
#[path = "generated/block_state_remap.rs"]
pub mod block_state_remap;

#[cfg(feature = "entity")]
#[rustfmt::skip]
#[path = "generated/entity_id_remap.rs"]
pub mod entity_id_remap;

#[cfg(feature = "sound")]
#[rustfmt::skip]
#[path = "generated/sound_id_remap.rs"]
pub mod sound_id_remap;

#[cfg(feature = "particle")]
#[rustfmt::skip]
#[path = "generated/particle_id_remap.rs"]
pub mod particle_id_remap;

#[cfg(feature = "screen")]
#[rustfmt::skip]
#[path = "generated/menu_id_remap.rs"]
pub mod menu_id_remap;

#[cfg(feature = "recipes")]
#[rustfmt::skip]
#[path = "generated/recipe_serializer_id_remap.rs"]
pub mod recipe_serializer_id_remap;

#[cfg(feature = "packet")]
#[rustfmt::skip]
#[path = "generated/argument_type_id_remap.rs"]
pub mod argument_type_id_remap;

#[cfg(feature = "block")]
#[rustfmt::skip]
#[path = "generated/block_entity_type_id_remap.rs"]
pub mod block_entity_type_id_remap;

#[cfg(feature = "statistic")]
#[rustfmt::skip]
#[path = "generated/custom_stat_id_remap.rs"]
pub mod custom_stat_id_remap;

#[cfg(feature = "enchantment")]
#[rustfmt::skip]
#[path = "generated/enchantment_id_remap.rs"]
pub mod enchantment_id_remap;

#[cfg(feature = "environment_attribute")]
#[rustfmt::skip]
#[path = "generated/environment_attribute_id_remap.rs"]
pub mod environment_attribute_id_remap;

#[cfg(feature = "entity")]
#[rustfmt::skip]
#[path = "generated/painting_variant_id_remap.rs"]
pub mod painting_variant_id_remap;

#[cfg(feature = "recipes")]
#[rustfmt::skip]
#[path = "generated/slot_display_id_remap.rs"]
pub mod slot_display_id_remap;

#[cfg(feature = "bedrock_creative")]
#[rustfmt::skip]
#[path = "generated/bedrock_creative.rs"]
pub mod bedrock_creative;

#[cfg(feature = "bedrock_biome")]
#[rustfmt::skip]
#[path = "generated/bedrock_biome.rs"]
pub mod bedrock_biome;

#[cfg(feature = "tag")]
#[rustfmt::skip]
#[path = "generated/tag.rs"]
pub mod tag;

#[cfg(all(test, feature = "damage", feature = "tag"))]
mod damage_tag_tests {
    use super::{
        damage::DamageType,
        tag::{self, Taggable},
    };

    #[test]
    fn damage_tags_match_registry_names() {
        assert!(DamageType::SONIC_BOOM.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_ENCHANTMENTS));
        assert!(DamageType::PLAYER_EXPLOSION.has_tag(&tag::DamageType::MINECRAFT_IS_EXPLOSION));
        assert!(DamageType::CAMPFIRE.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_SHIELD));
    }
}

#[cfg(all(test, feature = "tag"))]
mod registry_key_version_tests {
    use super::tag::{RegistryKey, get_registry_key_tags};
    use pumpkin_util::version::JavaMinecraftVersion as V;

    #[test]
    fn is_valid_for_version_gates_categories_by_introduction_version() {
        // Block/Item/Fluid: 1.13
        for key in [RegistryKey::Block, RegistryKey::Item, RegistryKey::Fluid] {
            assert!(
                !key.is_valid_for_version(V::V_1_12_2),
                "{key:?} before 1.13"
            );
            assert!(key.is_valid_for_version(V::V_1_13), "{key:?} at 1.13");
        }
        // EntityType: 1.14
        assert!(!RegistryKey::EntityType.is_valid_for_version(V::V_1_13_2));
        assert!(RegistryKey::EntityType.is_valid_for_version(V::V_1_14));
        // GameEvent: 1.17
        assert!(!RegistryKey::GameEvent.is_valid_for_version(V::V_1_16_4));
        assert!(RegistryKey::GameEvent.is_valid_for_version(V::V_1_17));
        // WorldgenBiome: 1.18
        assert!(!RegistryKey::WorldgenBiome.is_valid_for_version(V::V_1_17_1));
        assert!(RegistryKey::WorldgenBiome.is_valid_for_version(V::V_1_18));
        // BannerPattern/Instrument/PaintingVariant/PointOfInterestType: 1.19
        for key in [
            RegistryKey::BannerPattern,
            RegistryKey::Instrument,
            RegistryKey::PaintingVariant,
            RegistryKey::PointOfInterestType,
        ] {
            assert!(
                !key.is_valid_for_version(V::V_1_18_2),
                "{key:?} before 1.19"
            );
            assert!(key.is_valid_for_version(V::V_1_19), "{key:?} at 1.19");
        }
        // DamageType: 1.20
        assert!(!RegistryKey::DamageType.is_valid_for_version(V::V_1_19_4));
        assert!(RegistryKey::DamageType.is_valid_for_version(V::V_1_20));
        // Enchantment/Potion: 1.20.5
        for key in [RegistryKey::Enchantment, RegistryKey::Potion] {
            assert!(
                !key.is_valid_for_version(V::V_1_20_3),
                "{key:?} before 1.20.5"
            );
            assert!(key.is_valid_for_version(V::V_1_20_5), "{key:?} at 1.20.5");
        }
        // Dialog: 1.21.6
        assert!(!RegistryKey::Dialog.is_valid_for_version(V::V_1_21_5));
        assert!(RegistryKey::Dialog.is_valid_for_version(V::V_1_21_6));
        // Timeline: 1.21.11
        assert!(!RegistryKey::Timeline.is_valid_for_version(V::V_1_21_9));
        assert!(RegistryKey::Timeline.is_valid_for_version(V::V_1_21_11));
    }

    #[test]
    fn is_valid_for_version_rejects_unsynced_and_accepts_all_network_keys_on_latest() {
        for key in RegistryKey::ALL {
            assert!(!key.is_valid_for_version(V::V_1_8), "{key:?} on 1.8");
            if !key.is_network_synced() {
                assert!(!key.is_valid_for_version(V::V_26_2), "{key:?} unsynced");
            }
        }
        for key in RegistryKey::NETWORK_KEYS {
            assert!(key.is_valid_for_version(V::V_26_2), "{key:?} on 26.2");
        }
    }

    #[test]
    fn get_registry_key_tags_uses_version_specific_membership() {
        // 1.13 `minecraft:logs` contains the original log names and no
        // Nether stems (added much later); 26.2 `minecraft:logs` is the
        // opposite. Returning the latest map for old clients fails both.
        let logs_1_13 = get_registry_key_tags(V::V_1_13, RegistryKey::Block)
            .expect("Block tags for 1.13")
            .get("minecraft:logs")
            .expect("minecraft:logs in 1.13");
        assert!(logs_1_13.0.contains(&"oak_log"));
        assert!(!logs_1_13.0.contains(&"crimson_stem"));

        let logs_26_2 = get_registry_key_tags(V::V_26_2, RegistryKey::Block)
            .expect("Block tags for 26.2")
            .get("minecraft:logs")
            .expect("minecraft:logs in 26.2");
        assert!(logs_26_2.0.contains(&"crimson_stem"));

        // Patch releases share the nearest datapack.
        let logs_1_13_2 = get_registry_key_tags(V::V_1_13_2, RegistryKey::Block)
            .expect("Block tags for 1.13.2")
            .get("minecraft:logs")
            .expect("minecraft:logs in 1.13.2");
        assert_eq!(logs_1_13.0, logs_1_13_2.0);

        // Categories introduced later have no tags for older clients.
        assert!(get_registry_key_tags(V::V_1_13, RegistryKey::EntityType).is_none());
    }
}

#[cfg(feature = "noise_router")]
#[rustfmt::skip]
#[path = "generated/noise_router.rs"]
pub mod noise_router;

#[cfg(feature = "composter")]
#[rustfmt::skip]
#[path = "generated/composter_increase_chance.rs"]
pub mod composter_increase_chance;

#[cfg(feature = "flower_pot")]
#[rustfmt::skip]
#[path = "generated/flower_pot_transformations.rs"]
pub mod flower_pot_transformations;

#[cfg(feature = "fuels")]
#[rustfmt::skip]
#[path = "generated/fuels.rs"]
pub mod fuels;

#[cfg(feature = "effect")]
#[rustfmt::skip]
#[path = "generated/effect.rs"]
pub mod effect;

#[cfg(feature = "effect")]
#[rustfmt::skip]
#[path = "generated/status_effect.rs"]
pub mod status_effect;

#[cfg(feature = "structures")]
#[rustfmt::skip]
#[path = "generated/structures.rs"]
pub mod structures;

#[cfg(feature = "structures")]
#[rustfmt::skip]
#[path = "generated/template_pool.rs"]
pub mod template_pool;

#[cfg(feature = "structures")]
#[rustfmt::skip]
#[path = "generated/processor_list.rs"]
pub mod processor_list;

#[cfg(feature = "structures")]
#[rustfmt::skip]
#[path = "generated/structure_metadata.rs"]
pub mod structure_metadata;

#[cfg(feature = "structures")]
#[rustfmt::skip]
#[path = "generated/structure_template.rs"]
pub mod structure_template;

#[cfg(feature = "test_instance")]
#[rustfmt::skip]
#[path = "generated/test_instance.rs"]
pub mod test_instance;

#[cfg(feature = "painting_variant")]
#[rustfmt::skip]
#[path = "generated/painting_variant.rs"]
pub mod painting_variant;

#[cfg(feature = "context_provider")]
#[rustfmt::skip]
#[path = "generated/context_provider.rs"]
pub mod context_provider;

#[cfg(feature = "instrument")]
#[rustfmt::skip]
#[path = "generated/instrument.rs"]
pub mod instrument;

#[cfg(feature = "wolf_variant")]
#[rustfmt::skip]
#[path = "generated/wolf_variant.rs"]
pub mod wolf_variant;

#[cfg(feature = "cat_variant")]
#[rustfmt::skip]
#[path = "generated/cat_variant.rs"]
pub mod cat_variant;

#[cfg(feature = "frog_variant")]
#[rustfmt::skip]
#[path = "generated/frog_variant.rs"]
pub mod frog_variant;

#[cfg(feature = "cow_variant")]
#[rustfmt::skip]
#[path = "generated/cow_variant.rs"]
pub mod cow_variant;

#[cfg(feature = "cow_sound_variant")]
#[rustfmt::skip]
#[path = "generated/cow_sound_variant.rs"]
pub mod cow_sound_variant;

#[cfg(feature = "pig_variant")]
#[rustfmt::skip]
#[path = "generated/pig_variant.rs"]
pub mod pig_variant;

#[cfg(feature = "pig_sound_variant")]
#[rustfmt::skip]
#[path = "generated/pig_sound_variant.rs"]
pub mod pig_sound_variant;

#[cfg(feature = "chicken_variant")]
#[rustfmt::skip]
#[path = "generated/chicken_variant.rs"]
pub mod chicken_variant;

#[cfg(feature = "chicken_sound_variant")]
#[rustfmt::skip]
#[path = "generated/chicken_sound_variant.rs"]
pub mod chicken_sound_variant;

#[cfg(feature = "cat_sound_variant")]
#[rustfmt::skip]
#[path = "generated/cat_sound_variant.rs"]
pub mod cat_sound_variant;

#[cfg(feature = "wolf_sound_variant")]
#[rustfmt::skip]
#[path = "generated/wolf_sound_variant.rs"]
pub mod wolf_sound_variant;

#[cfg(feature = "zombie_nautilus_variant")]
#[rustfmt::skip]
#[path = "generated/zombie_nautilus_variant.rs"]
pub mod zombie_nautilus_variant;

#[cfg(feature = "trim_material")]
#[rustfmt::skip]
#[path = "generated/trim_material.rs"]
pub mod trim_material;

#[cfg(feature = "trim_pattern")]
#[rustfmt::skip]
#[path = "generated/trim_pattern.rs"]
pub mod trim_pattern;

#[cfg(feature = "banner_pattern")]
#[rustfmt::skip]
#[path = "generated/banner_pattern.rs"]
pub mod banner_pattern;

#[cfg(feature = "decorated_pot_pattern")]
#[rustfmt::skip]
#[path = "generated/decorated_pot_pattern.rs"]
pub mod decorated_pot_pattern;

#[cfg(feature = "chat_type")]
#[rustfmt::skip]
#[path = "generated/chat_type.rs"]
pub mod chat_type;

#[cfg(feature = "enchantment_provider")]
#[rustfmt::skip]
#[path = "generated/enchantment_provider.rs"]
pub mod enchantment_provider;

#[cfg(feature = "potion")]
#[rustfmt::skip]
#[path = "generated/potion.rs"]
pub mod potion;

#[cfg(feature = "potion_brewing")]
#[rustfmt::skip]
#[path = "generated/potion_brewing.rs"]
pub mod potion_brewing;

#[cfg(feature = "recipe_remainder")]
#[rustfmt::skip]
#[path = "generated/recipe_remainder.rs"]
pub mod recipe_remainder;

#[cfg(feature = "block")]
mod block_direction;
#[cfg(feature = "block")]
pub mod block_rotation;
#[cfg(feature = "block")]
pub mod block_state;
#[cfg(feature = "block")]
mod blocks;

#[cfg(feature = "block")]
pub use block_direction::{BlockDirection, FacingExt, HorizontalFacingExt};
#[cfg(feature = "block")]
pub use block_rotation::{Mirror, Rotation, transform_block_properties, transform_rail_shape};
#[cfg(feature = "block")]
pub use block_state::{BlockState, BlockStateId, light_shape_occludes};
#[cfg(feature = "block")]
pub use blocks::{Block, BlockId, SpawnFloorPredicate};

#[cfg(feature = "chunk_gen_settings")]
#[rustfmt::skip]
#[path = "generated/chunk_gen_settings.rs"]
pub mod chunk_gen_settings;

#[cfg(feature = "carver")]
#[rustfmt::skip]
#[path = "generated/carver.rs"]
pub mod carver;

#[cfg(feature = "villager")]
#[rustfmt::skip]
#[path = "generated/villager.rs"]
pub mod villager;

#[cfg(feature = "slot_ranges")]
#[rustfmt::skip]
#[path = "generated/slot_ranges.rs"]
pub mod slot_ranges;

#[cfg(feature = "map_color")]
#[rustfmt::skip]
#[path = "generated/map_color.rs"]
pub mod map_color;

#[cfg(feature = "map_decoration")]
#[rustfmt::skip]
#[path = "generated/map_decoration.rs"]
pub mod map_decoration;

#[cfg(feature = "dye_color")]
#[rustfmt::skip]
#[path = "generated/dye_color.rs"]
pub mod dye_color;

#[cfg(feature = "block_transformer")]
#[rustfmt::skip]
#[path = "generated/block_transformer.rs"]
pub mod block_transformer;

#[cfg(feature = "trial_spawner")]
#[rustfmt::skip]
#[path = "generated/trial_spawner.rs"]
pub mod trial_spawner;

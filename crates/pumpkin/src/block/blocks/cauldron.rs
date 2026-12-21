use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, BlockMetadata, GetComparatorOutputArgs, HandlePrecipitationArgs,
    OnEntityCollisionArgs, PathComputationType, Precipitation, UseWithItemArgs,
};
use crate::entity::player::Player;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};
use pumpkin_data::block_properties::WaterCauldronLikeProperties;
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{BannerPatternsImpl, DyedColorImpl};
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockId, BlockState};
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;
use rand::{RngExt, rng};

pub struct CauldronBlock;

/// `AbstractCauldronBlock.getInteractionShape` (`AbstractCauldronBlock.java:28,75-77`) returns
/// the twelve-by-four-by-twelve interior column for every cauldron variant.
pub(crate) fn interaction_shape_at(position: &BlockPos) -> BoundingBox {
    BoundingBox::new_array(
        [2.0 / 16.0, 0.0, 2.0 / 16.0],
        [14.0 / 16.0, 4.0 / 16.0, 14.0 / 16.0],
    )
    .shift(position.0.to_f64())
}

impl BlockMetadata for CauldronBlock {
    fn ids() -> Box<[BlockId]> {
        [
            BlockId::CAULDRON,
            BlockId::WATER_CAULDRON,
            BlockId::LAVA_CAULDRON,
            BlockId::POWDER_SNOW_CAULDRON,
        ]
        .into()
    }
}

fn fire_cauldron_change(
    world: &std::sync::Arc<crate::world::World>,
    pos: pumpkin_util::math::position::BlockPos,
    old_level: i32,
    new_level: i32,
    reason: crate::plugin::block::cauldron_level_change::CauldronChangeReason,
    entity: Option<std::sync::Arc<dyn crate::entity::EntityBase>>,
) -> bool {
    let mut event = crate::plugin::block::cauldron_level_change::CauldronLevelChangeEvent {
        block_pos: pos,
        world: world.clone(),
        old_level,
        new_level,
        reason,
        entity,
        cancelled: false,
    };
    if let Some(server) = world.server.upgrade() {
        server.plugin_manager.fire_blocking(&server, &mut event);
    }
    !event.cancelled
}

impl BlockBehaviour for CauldronBlock {
    fn on_entity_collision(&self, args: OnEntityCollisionArgs<'_>) {
        let entity = args.entity.get_entity();
        match args.block.id {
            BlockId::LAVA_CAULDRON => {
                if !entity.entity_type.fire_immune && !entity.fire_immune.load(Ordering::Relaxed) {
                    args.entity.set_on_fire_for(15.0);
                    args.entity.damage(args.entity, 4.0, DamageType::LAVA);
                }
            }
            BlockId::WATER_CAULDRON | BlockId::POWDER_SNOW_CAULDRON => {
                if entity.fire_ticks.load(Ordering::Relaxed) > 0 {
                    lower_fill_level(args.world, args.position, args.block);
                }
                entity.extinguish();
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        let item_id = args.item_stack.item.id;
        let block_id = args.block.id;
        let gamemode = args.player.gamemode.load();

        // Filling empty cauldron with buckets
        if block_id == BlockId::CAULDRON {
            if item_id == Item::WATER_BUCKET.id {
                if !fire_cauldron_change(
                    args.world,
                    *args.position,
                    0,
                    3,
                    crate::plugin::block::cauldron_level_change::CauldronChangeReason::BucketEmpty,
                    Some(Arc::clone(args.player) as Arc<dyn crate::entity::EntityBase>),
                ) {
                    return BlockActionResult::Pass;
                }
                let state_id = Block::WATER_CAULDRON
                    .from_properties(&[("level", "3")])
                    .to_state_id(&Block::WATER_CAULDRON);
                args.world
                    .set_block_state(args.position, state_id, BlockFlags::NOTIFY_ALL);
                args.world.play_sound(
                    Sound::ItemBucketEmpty,
                    SoundCategory::Blocks,
                    &args.position.to_f64(),
                );
                args.item_stack.decrement_unless_creative(gamemode, 1);
                args.player
                    .inventory
                    .offer_or_drop_stack(ItemStack::new(1, &Item::BUCKET), args.player.as_ref());
                // `CauldronInteractions.emptyBucket` awards `Stats.FILL_CAULDRON`.
                args.player.increment_stat(
                    pumpkin_data::statistic::StatisticCategory::Custom,
                    pumpkin_data::statistic::CustomStatistic::FillCauldron as i32,
                    1,
                );
                return BlockActionResult::Success;
            } else if item_id == Item::LAVA_BUCKET.id {
                args.world.set_block_state(
                    args.position,
                    Block::LAVA_CAULDRON.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
                args.world.play_sound(
                    Sound::ItemBucketEmptyLava,
                    SoundCategory::Blocks,
                    &args.position.to_f64(),
                );
                args.item_stack.decrement_unless_creative(gamemode, 1);
                args.player
                    .inventory
                    .offer_or_drop_stack(ItemStack::new(1, &Item::BUCKET), args.player.as_ref());
                // `CauldronInteractions.emptyBucket` awards `Stats.FILL_CAULDRON`.
                args.player.increment_stat(
                    pumpkin_data::statistic::StatisticCategory::Custom,
                    pumpkin_data::statistic::CustomStatistic::FillCauldron as i32,
                    1,
                );
                return BlockActionResult::Success;
            } else if item_id == Item::POWDER_SNOW_BUCKET.id {
                let state_id = Block::POWDER_SNOW_CAULDRON
                    .from_properties(&[("level", "3")])
                    .to_state_id(&Block::POWDER_SNOW_CAULDRON);
                args.world
                    .set_block_state(args.position, state_id, BlockFlags::NOTIFY_ALL);
                args.world.play_sound(
                    Sound::ItemBucketEmptyPowderSnow,
                    SoundCategory::Blocks,
                    &args.position.to_f64(),
                );
                args.item_stack.decrement_unless_creative(gamemode, 1);
                args.player
                    .inventory
                    .offer_or_drop_stack(ItemStack::new(1, &Item::BUCKET), args.player.as_ref());
                // `CauldronInteractions.emptyBucket` awards `Stats.FILL_CAULDRON`.
                args.player.increment_stat(
                    pumpkin_data::statistic::StatisticCategory::Custom,
                    pumpkin_data::statistic::CustomStatistic::FillCauldron as i32,
                    1,
                );
                return BlockActionResult::Success;
            } else if item_id == Item::POTION.id {
                let state_id = Block::WATER_CAULDRON
                    .from_properties(&[("level", "1")])
                    .to_state_id(&Block::WATER_CAULDRON);
                args.world
                    .set_block_state(args.position, state_id, BlockFlags::NOTIFY_ALL);
                args.world.play_sound(
                    Sound::ItemBottleEmpty,
                    SoundCategory::Blocks,
                    &args.position.to_f64(),
                );
                args.item_stack.decrement_unless_creative(gamemode, 1);
                args.player.inventory.offer_or_drop_stack(
                    ItemStack::new(1, &Item::GLASS_BOTTLE),
                    args.player.as_ref(),
                );
                // Water bottle interactions award `Stats.USE_CAULDRON` (`CauldronInteractions`).
                args.player.increment_stat(
                    pumpkin_data::statistic::StatisticCategory::Custom,
                    pumpkin_data::statistic::CustomStatistic::UseCauldron as i32,
                    1,
                );
                return BlockActionResult::Success;
            }
        }

        // Collecting fluid from full cauldrons into empty bucket
        if item_id == Item::BUCKET.id {
            let state_id = args.world.get_block_state_id(args.position);
            let (filled_item, sound) = if block_id == BlockId::WATER_CAULDRON {
                let props = WaterCauldronLikeProperties::from_state_id(state_id);
                if props.level == 3 {
                    (Some(&Item::WATER_BUCKET), Sound::ItemBucketFill)
                } else {
                    (None, Sound::ItemBucketFill)
                }
            } else if block_id == BlockId::LAVA_CAULDRON {
                (Some(&Item::LAVA_BUCKET), Sound::ItemBucketFillLava)
            } else if block_id == BlockId::POWDER_SNOW_CAULDRON {
                let props = WaterCauldronLikeProperties::from_state_id(state_id);
                if props.level == 3 {
                    (
                        Some(&Item::POWDER_SNOW_BUCKET),
                        Sound::ItemBucketFillPowderSnow,
                    )
                } else {
                    (None, Sound::ItemBucketFillPowderSnow)
                }
            } else {
                (None, Sound::ItemBucketFill)
            };

            if let Some(result_item) = filled_item {
                args.world.set_block_state(
                    args.position,
                    Block::CAULDRON.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
                args.world
                    .play_sound(sound, SoundCategory::Blocks, &args.position.to_f64());
                args.item_stack.decrement_unless_creative(gamemode, 1);
                args.player
                    .inventory
                    .offer_or_drop_stack(ItemStack::new(1, result_item), args.player.as_ref());
                // `CauldronInteractions.fillBucket` awards `Stats.USE_CAULDRON`.
                args.player.increment_stat(
                    pumpkin_data::statistic::StatisticCategory::Custom,
                    pumpkin_data::statistic::CustomStatistic::UseCauldron as i32,
                    1,
                );
                return BlockActionResult::Success;
            }
        }

        // Adding water bottle to non-full water cauldron
        if block_id == BlockId::WATER_CAULDRON && item_id == Item::POTION.id {
            let state_id = args.world.get_block_state_id(args.position);
            let props = WaterCauldronLikeProperties::from_state_id(state_id);
            if props.level < 3 {
                let next_level_str = match props.level {
                    1 => "2",
                    _ => "3",
                };
                let new_state_id = Block::WATER_CAULDRON
                    .from_properties(&[("level", next_level_str)])
                    .to_state_id(&Block::WATER_CAULDRON);
                args.world
                    .set_block_state(args.position, new_state_id, BlockFlags::NOTIFY_ALL);
                args.world.play_sound(
                    Sound::ItemBottleEmpty,
                    SoundCategory::Blocks,
                    &args.position.to_f64(),
                );
                args.item_stack.decrement_unless_creative(gamemode, 1);
                args.player.inventory.offer_or_drop_stack(
                    ItemStack::new(1, &Item::GLASS_BOTTLE),
                    args.player.as_ref(),
                );
                // Water bottle interactions award `Stats.USE_CAULDRON` (`CauldronInteractions`).
                args.player.increment_stat(
                    pumpkin_data::statistic::StatisticCategory::Custom,
                    pumpkin_data::statistic::CustomStatistic::UseCauldron as i32,
                    1,
                );
                return BlockActionResult::Success;
            }
        }

        if block_id == BlockId::WATER_CAULDRON
            && let Some(result) = clean_in_water_cauldron(args)
        {
            return result;
        }

        BlockActionResult::PassToDefaultBlockAction
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        match args.block.id {
            BlockId::WATER_CAULDRON | BlockId::POWDER_SNOW_CAULDRON => {
                let state_id = args.world.get_block_state_id(args.position);
                let props = WaterCauldronLikeProperties::from_state_id(state_id);
                Some(props.level)
            }
            BlockId::LAVA_CAULDRON => Some(3),
            _ => Some(0),
        }
    }

    fn handle_precipitation(&self, args: HandlePrecipitationArgs<'_>) {
        if !should_handle_precipitation(args.precipitation) {
            return;
        }

        let new_state_id = match (args.block.id, args.precipitation) {
            (BlockId::CAULDRON, Precipitation::Rain) => Block::WATER_CAULDRON.default_state.id,
            (BlockId::CAULDRON, Precipitation::Snow) => {
                Block::POWDER_SNOW_CAULDRON.default_state.id
            }
            (BlockId::WATER_CAULDRON, Precipitation::Rain)
            | (BlockId::POWDER_SNOW_CAULDRON, Precipitation::Snow) => {
                let mut props = WaterCauldronLikeProperties::from_state_id(args.state_id);
                if props.level >= 3 {
                    return;
                }
                props.level += 1;
                props.to_state_id(args.block)
            }
            _ => return,
        };

        args.world
            .set_block_state(args.position, new_state_id, BlockFlags::NOTIFY_ALL);
        emit_game_event(
            args.world,
            &GameEvent::BlockChange,
            args.position.to_centered_f64(),
            &GameEventContext::none(),
        );
    }

    /// `AbstractCauldronBlock.isPathfindable` returns `false`.
    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

/// The water-cauldron cleaning interactions from `CauldronInteractions`: dyed shulker boxes
/// (`shulkerBoxInteraction`), banners (`bannerInteraction`) and items in
/// `#cauldron_can_remove_dye` (`dyedItemIteration`). Each lowers the fill level through
/// `LayeredCauldronBlock.lowerFillLevel`. Returns `None` when the held item has no cleaning
/// interaction, so the default item/block path runs (`TRY_WITH_EMPTY_HAND`).
fn clean_in_water_cauldron(args: UseWithItemArgs<'_>) -> Option<BlockActionResult> {
    let item = args.item_stack.item;
    if item.has_tag(&tag::Item::MINECRAFT_SHULKER_BOXES) && item.id != Item::SHULKER_BOX.id {
        // `itemInHand.transmuteCopy(Blocks.SHULKER_BOX, 1)`.
        let mut cleaned = args.item_stack.transmute_copy(&Item::SHULKER_BOX);
        cleaned.set_count(1);
        replace_with_filled_result(args.item_stack, args.player, cleaned);
        args.player.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            pumpkin_data::statistic::CustomStatistic::CleanShulkerBox as i32,
            1,
        );
        lower_fill_level(args.world, args.position, args.block);
        return Some(BlockActionResult::Success);
    }

    if item.has_tag(&tag::Item::MINECRAFT_BANNERS) {
        let layers = args
            .item_stack
            .get_data_component::<BannerPatternsImpl>()
            .map(|patterns| patterns.layers.clone())
            .unwrap_or_default();
        if layers.is_empty() {
            return None;
        }
        // `BannerPatternLayers.removeLast` drops only the top-most layer.
        let mut remaining = layers;
        remaining.pop();
        let mut cleaned = args.item_stack.copy_with_count(1);
        cleaned.set_data_component(BannerPatternsImpl { layers: remaining });
        replace_with_filled_result(args.item_stack, args.player, cleaned);
        args.player.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            pumpkin_data::statistic::CustomStatistic::CleanBanner as i32,
            1,
        );
        lower_fill_level(args.world, args.position, args.block);
        return Some(BlockActionResult::Success);
    }

    if item.has_tag(&tag::Item::MINECRAFT_CAULDRON_CAN_REMOVE_DYE) {
        if args
            .item_stack
            .get_data_component::<DyedColorImpl>()
            .is_none()
        {
            return None;
        }
        args.item_stack
            .remove_data_component(DataComponent::DyedColor);
        args.player.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            pumpkin_data::statistic::CustomStatistic::CleanArmor as i32,
            1,
        );
        lower_fill_level(args.world, args.position, args.block);
        return Some(BlockActionResult::Success);
    }

    None
}

/// `ItemUtils.createFilledResult(itemInHand, player, result, false)` (`ItemUtils.java:27-34`):
/// consume one held item unless the player has infinite materials; an emptied hand takes the
/// result directly, otherwise the result goes to the inventory or is dropped.
fn replace_with_filled_result(held: &mut ItemStack, player: &Arc<Player>, result: ItemStack) {
    held.decrement_unless_creative(player.gamemode.load(), 1);
    if held.is_empty() {
        *held = result;
    } else {
        player
            .inventory
            .offer_or_drop_stack(result, player.as_ref());
    }
}

fn should_handle_precipitation(precipitation: Precipitation) -> bool {
    match precipitation {
        Precipitation::Rain => rng().random::<f32>() < 0.05,
        Precipitation::Snow => rng().random::<f32>() < 0.1,
    }
}

fn lower_fill_level(world: &Arc<World>, position: &BlockPos, block: &Block) {
    let state_id = world.get_block_state_id(position);
    let level = WaterCauldronLikeProperties::from_state_id(state_id).level;

    let new_state_id = if level <= 1 {
        Block::CAULDRON.default_state.id
    } else {
        let mut props = WaterCauldronLikeProperties::default(&Block::WATER_CAULDRON);
        props.level = level - 1;
        props.to_state_id(&Block::WATER_CAULDRON)
    };

    world.set_block_state(position, new_state_id, BlockFlags::NOTIFY_ALL);
    emit_game_event(
        world,
        &GameEvent::BlockChange,
        position.to_centered_f64(),
        &GameEventContext::none(),
    );
}

#[cfg(test)]
mod tests {
    use super::interaction_shape_at;
    use pumpkin_util::math::position::BlockPos;

    #[test]
    fn cauldron_interaction_shape_is_the_four_pixel_interior() {
        // `AbstractCauldronBlock.java:28,75-77` selects SHAPE_INSIDE for interaction.
        let shape = interaction_shape_at(&BlockPos::new(3, 64, -2));
        assert_eq!(shape.min.x, 3.125);
        assert_eq!(shape.min.y, 64.0);
        assert_eq!(shape.min.z, -1.875);
        assert_eq!(shape.max.x, 3.875);
        assert_eq!(shape.max.y, 64.25);
        assert_eq!(shape.max.z, -1.125);
    }
}

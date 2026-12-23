use std::any::Any;
use std::sync::Arc;

use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_data::{Block, BlockDirection};
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;

pub struct GlassBottleItem;

/// `ItemUtils.createFilledResult(itemStack, player, newItemStack)` with
/// `limitCreativeStackSize = true` (`ItemUtils.java:15-37`). An infinite-materials player
/// keeps the held stack and only receives the result if no equal stack is already in the
/// inventory; otherwise one item is consumed and the result either replaces the emptied
/// stack or is added to the inventory, falling back to `player.drop(stack, false)`.
fn create_filled_result(held: &mut ItemStack, player: &Player, new_stack: ItemStack) {
    if player.is_creative() {
        let already_has = player
            .inventory
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|stack| ItemStack::is_same_item_same_components(stack, &new_stack));
        if !already_has {
            let mut new_stack = new_stack;
            player.inventory.insert_stack_anywhere(&mut new_stack);
        }
        return;
    }

    held.decrement(1);
    if held.is_empty() {
        *held = new_stack;
        return;
    }
    player.inventory.offer_or_drop_stack(new_stack, player);
}

impl ItemMetadata for GlassBottleItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::GLASS_BOTTLE.id])
    }
}

impl ItemBehaviour for GlassBottleItem {
    /// `BottleItem.use` (`BottleItem.java:30-71`), water branch: the POV ray uses
    /// `ClipContext.Fluid.SOURCE_ONLY`, so it passes through flowing water and stops at the
    /// first solid block or water source (including waterlogged blocks).
    fn normal_use(&self, item: &Item, player: &Player) {
        let world = player.world();
        let (start_pos, end_pos) = self.get_start_and_end_pos(player);
        let checker = |pos: &BlockPos, world_inner: &Arc<World>| {
            let state_id = world_inner.get_block_state_id(pos);
            if state_id == Block::AIR.default_state.id {
                return false;
            }
            let block = Block::from_state_id(state_id);
            if block.id == Block::WATER.id || block.id == Block::LAVA.id {
                return state_id == block.default_state.id;
            }
            true
        };

        let Some((hit_pos, _)) = world.raycast(start_pos, end_pos, checker) else {
            return;
        };
        let (hit_block, hit_state_id) = world.get_block_and_state_id(&hit_pos);
        let is_water = (hit_block.id == Block::WATER.id
            && hit_state_id == Block::WATER.default_state.id)
            || hit_block.is_waterlogged(hit_state_id);
        if !is_water {
            return;
        }
        // `level.mayInteract(player, pos)` (`BottleItem.java:52-54`).
        if let Some(server) = world.server.upgrade()
            && player.is_under_spawn_protection(&server, &world, &hit_pos)
        {
            return;
        }

        let inventory = player.inventory();
        let hand = if inventory.held_item().item.id == item.id {
            Hand::Right
        } else if inventory.off_hand_item().item.id == item.id {
            Hand::Left
        } else {
            return;
        };

        // `level.playSound(player, ..., BOTTLE_FILL, SoundSource.NEUTRAL, 1.0F, 1.0F)` at the
        // player, excluding the player, then `gameEvent(player, FLUID_PICKUP, pos)`.
        world.play_sound_expect(
            player,
            Sound::ItemBottleFill,
            SoundCategory::Neutral,
            &player.position(),
        );
        if let Some(player_arc) = world.get_player_by_id(player.entity_id()) {
            emit_game_event(
                &world,
                &GameEvent::FluidPickup,
                hit_pos.to_f64(),
                &GameEventContext::of_entity(player_arc),
            );
        }

        // `turnBottleIntoItem` (`BottleItem.java:73-76`): award ITEM_USED, then
        // `createFilledResult`.
        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);
        let mut held = inventory.get_stack_in_hand(hand);
        create_filled_result(&mut held, player, ItemStack::new(1, &Item::POTION));
        inventory.set_stack_in_hand(hand, held);
    }

    /// Only the water cauldron's `CauldronInteraction` for a glass bottle lives here. Plain
    /// water is `BottleItem.use` (`normal_use` above): vanilla `BottleItem` has no `useOn`, so
    /// the client follows a passed block click with a use-item packet, and filling here as
    /// well would fill two bottles per click.
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        _server: &Server,
    ) {
        let world = player.world();

        if block.id != Block::WATER_CAULDRON.id {
            return;
        }
        let check_pos = location;
        let (check_block, check_state_id) = world.get_block_and_state_id(&check_pos);

        if check_block.id == Block::WATER_CAULDRON.id {
            let cauldron_action = (check_block.id == Block::WATER_CAULDRON.id)
                .then(|| {
                    check_block.properties(check_state_id).and_then(|props| {
                        let prop_map = props.to_props();
                        prop_map
                            .iter()
                            .find(|(k, _)| *k == "level")
                            .and_then(|(_, level_str)| level_str.parse::<u8>().ok())
                            .map(|level| {
                                if level > 1 {
                                    let new_level = (level - 1).to_string();
                                    let new_props: Vec<(&str, &str)> = prop_map
                                        .iter()
                                        .map(|(k, v)| {
                                            if *k == "level" {
                                                (*k, new_level.as_str())
                                            } else {
                                                (*k, *v)
                                            }
                                        })
                                        .collect();
                                    check_block
                                        .from_properties(&new_props)
                                        .to_state_id(check_block)
                                } else {
                                    Block::CAULDRON.default_state.id
                                }
                            })
                    })
                })
                .flatten();

            if let Some(new_state_id) = cauldron_action {
                world.set_block_state(&check_pos, new_state_id, BlockFlags::NOTIFY_ALL);
                player.increment_stat(
                    pumpkin_data::statistic::StatisticCategory::Custom,
                    pumpkin_data::statistic::CustomStatistic::UseCauldron as i32,
                    1,
                );
            }

            world.play_sound(
                Sound::ItemBottleFill,
                SoundCategory::Players,
                &check_pos.to_f64(),
            );

            // `ItemUtils.createFilledResult` (`ItemUtils.java:15-37`): `ItemStack::new` gives
            // POTION its water contents.
            create_filled_result(item, player, ItemStack::new(1, &Item::POTION));
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

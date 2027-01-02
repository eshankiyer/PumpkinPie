use std::any::Any;
use std::sync::Arc;

use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::world::World;
use pumpkin_data::item::Item;
use pumpkin_data::{Block, BlockStateId};
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::CBlockUpdate;
use pumpkin_protocol::java::server::play::SUseItemOn;
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

pub struct PlaceOnWaterBlockItem;

impl ItemMetadata for PlaceOnWaterBlockItem {
    fn ids() -> Box<[u16]> {
        [Item::LILY_PAD.id, Item::FROGSPAWN.id].into()
    }
}

/// `ClipContext.Fluid.SOURCE_ONLY` with `ClipContext.Block.OUTLINE`: the ray stops at any
/// non-air block and at fluid *source* blocks, but passes through flowing fluid.
fn source_only_stops_at(state_id: BlockStateId) -> bool {
    if state_id == Block::AIR.default_state.id {
        return false;
    }
    let block = Block::from_state_id(state_id);
    if block.id == Block::WATER.id || block.id == Block::LAVA.id {
        return state_id == block.default_state.id;
    }
    true
}

impl ItemBehaviour for PlaceOnWaterBlockItem {
    /// Vanilla `PlaceOnWaterBlockItem.use`: raycast with `ClipContext.Fluid.SOURCE_ONLY`, move
    /// the hit to the block above, and run the normal `BlockItem.useOn` placement there. The
    /// shared placement pipeline handles replaceability, `canSurvive` (lily pads and frogspawn
    /// only survive on water), entity obstruction, the place sound, `GameEvent.BLOCK_PLACE`
    /// and `setPlacedBy`; the item is consumed only when a block was placed.
    fn normal_use(&self, item: &Item, player: &Player) {
        let world = player.world();
        let (start_pos, end_pos) = self.get_start_and_end_pos(player);
        let checker = |pos: &BlockPos, world_inner: &Arc<World>| {
            source_only_stops_at(world_inner.get_block_state_id(pos))
        };
        let Some((hit_pos, face)) = world.raycast(start_pos, end_pos, checker) else {
            return;
        };
        let Some(placed_block) = Block::from_item_id(item.id) else {
            return;
        };

        let inventory = player.inventory();
        let hand = if inventory.held_item().item.id == item.id {
            Hand::Right
        } else if inventory.off_hand_item().item.id == item.id {
            Hand::Left
        } else {
            return;
        };

        let Some(server) = world.server.upgrade() else {
            return;
        };
        let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id) else {
            return;
        };

        // `hitResult.withPosition(hitResult.getBlockPos().above())`: same face, block above.
        let place_pos = hit_pos.up();
        let use_item_on = SUseItemOn {
            hand: VarInt(match hand {
                Hand::Right => 0,
                Hand::Left => 1,
            }),
            position: place_pos,
            face: VarInt(i32::from(face.to_index())),
            cursor_pos: Vector3::new(0.5, 0.5, 0.5),
            inside_block: false,
            is_against_world_border: false,
            sequence: VarInt(0),
        };
        let Ok(Some((final_pos, new_state))) =
            server.block_registry.place_block_bypassing_adventure(
                &player_arc,
                placed_block,
                &server,
                &use_item_on,
                place_pos,
                face,
            )
        else {
            return;
        };
        player.try_send_client_packet(&CBlockUpdate::new(
            final_pos,
            VarInt(i32::from(new_state.as_u16())),
        ));

        // `BlockItem.place`: `itemStack.consume(1, player)`.
        let mut stack = inventory.get_stack_in_hand(hand);
        stack.decrement_unless_creative(player.gamemode.load(), 1);
        inventory.set_stack_in_hand(hand, stack);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::source_only_stops_at;
    use pumpkin_data::Block;
    use pumpkin_data::block_properties::WaterLikeProperties;

    #[test]
    fn source_only_clip_stops_at_solids_and_sources() {
        assert!(!source_only_stops_at(Block::AIR.default_state.id));
        assert!(source_only_stops_at(Block::STONE.default_state.id));
        assert!(source_only_stops_at(Block::WATER.default_state.id));
        assert!(source_only_stops_at(Block::LAVA.default_state.id));

        let mut flowing = WaterLikeProperties::default(&Block::WATER);
        flowing.level = 3;
        let flowing_id = flowing.to_state_id(&Block::WATER);
        assert_ne!(flowing_id, Block::WATER.default_state.id);
        assert!(!source_only_stops_at(flowing_id));
    }
}

use std::any::Any;

use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use pumpkin_data::item::Item;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_util::Hand;

pub struct WritableBookItem;

impl ItemMetadata for WritableBookItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::WRITABLE_BOOK.id, Item::WRITTEN_BOOK.id])
    }
}

impl ItemBehaviour for WritableBookItem {
    /// `WritableBookItem.use` (`WritableBookItem.java:14-20`) and
    /// `WrittenBookItem.use` (`WrittenBookItem.java:14-20`): opens the book
    /// and awards the `ITEM_USED` statistic.
    fn normal_use_with_hand(
        &self,
        item: &Item,
        player: &Player,
        _yaw: f32,
        _pitch: f32,
        hand: Hand,
    ) {
        // The client opens a book and quill by itself when the player uses it.
        // Sending the open-book packet for it makes the client open the book
        // again and it lands in the read-only view, where nothing can be
        // written. A signed book is not opened by the client, so the server has
        // to send the packet for that one.
        if item.id == Item::WRITTEN_BOOK.id {
            player.open_book(hand);
            player.world().play_sound(
                Sound::ItemBookPageTurn,
                SoundCategory::Players,
                &player.position(),
            );
        }
        player.increment_stat(StatisticCategory::Used, item.id as i32, 1);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

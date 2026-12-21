use std::any::Any;

use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;

pub struct CarrotOnAStickItem;
pub struct WarpedFungusOnAStickItem;

impl ItemMetadata for CarrotOnAStickItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::CARROT_ON_A_STICK.id])
    }
}

impl ItemBehaviour for CarrotOnAStickItem {
    fn normal_use(&self, _item: &Item, player: &Player) {
        let vehicle_opt = player
            .get_entity()
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(vehicle) = vehicle_opt
            && vehicle.get_entity().entity_type.id == EntityType::PIG.id
            && let Some(steerable) = vehicle.get_item_steerable()
            && steerable.boost()
        {
            // `FoodOnAStickItem.use` converts a broken stick to a fishing rod
            // (`FoodOnAStickItem.java:24-37`).
            player.damage_held_item_and_convert_on_break(7, &Item::FISHING_ROD);
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl ItemMetadata for WarpedFungusOnAStickItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::WARPED_FUNGUS_ON_A_STICK.id])
    }
}

impl ItemBehaviour for WarpedFungusOnAStickItem {
    fn normal_use(&self, _item: &Item, player: &Player) {
        let vehicle_opt = player
            .get_entity()
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(vehicle) = vehicle_opt
            && vehicle.get_entity().entity_type.id == EntityType::STRIDER.id
            && let Some(steerable) = vehicle.get_item_steerable()
            && steerable.boost()
        {
            // `FoodOnAStickItem.use` converts a broken stick to a fishing rod
            // (`FoodOnAStickItem.java:24-37`); the warped fungus variant costs 1 durability
            // per boost (`Items.WARPED_FUNGUS_ON_A_STICK`, `consumeItemDamage = 1`).
            player.damage_held_item_and_convert_on_break(1, &Item::FISHING_ROD);
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

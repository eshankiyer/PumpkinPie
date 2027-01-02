use std::sync::Arc;

use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use pumpkin_data::data_component_impl::CustomNameImpl;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;

pub struct NameTagItem;

impl ItemMetadata for NameTagItem {
    fn ids() -> Box<[u16]> {
        [Item::NAME_TAG.id].into()
    }
}

impl ItemBehaviour for NameTagItem {
    fn use_on_entity(&self, item: &mut ItemStack, player: &Player, entity: Arc<dyn EntityBase>) {
        Self::apply(item, player, entity.as_ref());
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl NameTagItem {
    /// `NameTagItem.interactLivingEntity` (`NameTagItem.java:17-32`). Returns whether the tag
    /// was used, which ends the interaction.
    pub fn apply(item: &mut ItemStack, player: &Player, target: &dyn EntityBase) -> bool {
        let entity = target.get_entity();
        // Vanilla `NameTagItem#interactLivingEntity` requires `target.isAlive()` before
        // mutating the entity or consuming the tag (`NameTagItem.java:19-27`).
        // `Player.interactOn` offers items to living entities only.
        if target.get_living_entity().is_some()
            && entity.entity_type.saveable
            && entity.is_alive()
            && let Some(name) = item.get_data_component::<CustomNameImpl>()
        {
            // Vanilla `NameTagItem#interactLivingEntity` only calls `setCustomName`; it never
            // calls `setCustomNameVisible`, so a named mob shows its name on hover only.
            entity.set_custom_name(name.name.clone());
            if let Some(mob) = target.get_mob() {
                mob.set_persistence_required();
            }
            item.decrement_unless_creative(player.gamemode.load(), 1);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::NameTagItem;
    use crate::item::ItemMetadata;
    use pumpkin_data::item::Item;

    #[test]
    fn name_tag_registers_only_the_name_tag_item() {
        assert_eq!(NameTagItem::ids().as_ref(), [Item::NAME_TAG.id]);
    }
}

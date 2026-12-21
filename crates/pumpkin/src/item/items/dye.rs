use std::sync::Arc;

use crate::block::entities::{
    BlockEntity,
    sign::{DyeColor, Text},
};
use crate::entity::EntityBase;
use crate::entity::passive::sheep::SheepEntity;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag;
use pumpkin_util::GameMode;

use crate::{
    block::{UseWithItemArgs, registry::BlockActionResult},
    entity::player::Player,
    item::{ItemBehaviour, ItemMetadata},
};

use crate::entity::EntityBase;
use pumpkin_data::item_stack::ItemStack;

pub struct DyeItem;

impl ItemMetadata for DyeItem {
    fn ids() -> Box<[u16]> {
        tag::Item::C_DYES.1.into()
    }
}

impl ItemBehaviour for DyeItem {
    fn use_on_entity(&self, item: &mut ItemStack, player: &Player, entity: Arc<dyn EntityBase>) {
        if let Some(sheep) = entity
            .cast_any()
            .downcast_ref::<crate::entity::passive::sheep::SheepEntity>()
            && let Some(color) =
                crate::entity::passive::animal::get_dye_color_from_item(item.get_item())
            && !sheep.is_sheared()
            && color != sheep.get_color()
        {
            sheep.set_color(color);
            let ent = entity.get_entity();
            let world = ent.world.load();
            world.play_sound(
                pumpkin_data::sound::Sound::ItemDyeUse,
                pumpkin_data::sound::SoundCategory::Players,
                &ent.pos.load(),
            );
            item.decrement_unless_creative(player.gamemode.load(), 1);
        }
    }

    fn can_mine(&self, player: &Player) -> bool {
        player.gamemode.load() != GameMode::Creative
    }

    // Vanilla DyeItem.java#interactLivingEntity: only sheep, only alive, only unsheared,
    // no-op (no consume) if already the target color.
    fn use_on_entity(&self, item: &mut ItemStack, player: &Player, entity: Arc<dyn EntityBase>) {
        let Some(sheep) = entity.cast_any().downcast_ref::<SheepEntity>() else {
            return;
        };
        // DyeItem.java:21 requires `sheep.isAlive()`, which is LivingEntity.isAlive:
        // not removed AND health above zero. A dying sheep is not dyeable.
        if entity.get_entity().is_removed()
            || sheep.mob_entity.living_entity.health.load() <= 0.0
            || sheep.is_sheared()
        {
            return;
        }
        let Some(color_name) = item.item.registry_key.strip_suffix("_dye") else {
            return;
        };
        let new_color = DyeColor::from(color_name) as u8;
        if new_color == sheep.get_color() {
            return;
        }

        let world = entity.get_entity().world.load();
        world.play_sound(
            Sound::ItemDyeUse,
            SoundCategory::Players,
            &entity.get_entity().pos.load(),
        );
        sheep.set_color(new_color);
        item.decrement_unless_creative(player.gamemode.load(), 1);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl DyeItem {
    pub fn apply_to_sign(
        &self,
        args: &UseWithItemArgs<'_>,
        block_entity: &Arc<dyn BlockEntity>,
        text: &Text,
        color_name: &str,
    ) -> BlockActionResult {
        let dye_color = DyeColor::by_name(color_name).unwrap_or_default();
        if text.get_color() == dye_color {
            return BlockActionResult::PassToDefaultBlockAction;
        }

        text.set_color(dye_color);

        args.world.update_block_entity(block_entity);
        args.world.play_block_sound(
            pumpkin_data::sound::Sound::ItemDyeUse,
            pumpkin_data::sound::SoundCategory::Blocks,
            *args.position,
        );
        BlockActionResult::Success
    }
}

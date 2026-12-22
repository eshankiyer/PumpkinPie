use pumpkin_data::Block;
use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::TntLikeProperties;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::entity::EntityType;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::sound::SoundCategory;
use pumpkin_data::translation;
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use pumpkin_util::{GameMode, Hand};
use pumpkin_world::world::BlockFlags;
use rand::RngExt;
use std::sync::Arc;

use super::redstone::block_receives_redstone_power;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, ExplodeArgs, OnNeighborUpdateArgs, OnProjectileHitArgs, PlacedArgs,
    PlayerWillDestroyArgs, UseWithItemArgs,
};
use crate::entity::Entity;
use crate::entity::tnt::TNTEntity;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};

#[pumpkin_block("minecraft:tnt")]
pub struct TNTBlock;

const DEFAULT_FUSE: u32 = 80;
const DEFAULT_POWER: f32 = 4.0;

impl TNTBlock {
    pub fn prime(world: &Arc<World>, location: &BlockPos) -> bool {
        // TntBlock.java:87-96: prime refuses to create PrimedTnt when TNT_EXPLODES is false.
        if !world.level_info.load().game_rules.tnt_explodes {
            return false;
        }

        let mut event = crate::plugin::api::events::block::tnt_prime::TNTPrimeEvent::new(
            *location,
            "REDSTONE".to_string(),
        );
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return false;
        }

        let spawn_pos = Vector3::new(
            location.0.x as f64 + 0.5,
            location.0.y as f64,
            location.0.z as f64 + 0.5,
        );
        let entity = Entity::new(world.clone(), spawn_pos, &EntityType::TNT);
        let mut prime_event =
            crate::plugin::api::events::entity::explosion_prime::ExplosionPrimeEvent::new(
                entity.entity_id,
                DEFAULT_POWER,
                false,
            );
        if let Some(server) = world.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut prime_event);
        }
        if prime_event.cancelled {
            return false;
        }

        let tnt = Arc::new(TNTEntity::new(entity, DEFAULT_POWER, DEFAULT_FUSE));
        world.spawn_entity(tnt);
        world.play_sound(
            pumpkin_data::sound::Sound::EntityTntPrimed,
            SoundCategory::Blocks,
            &spawn_pos,
        );
        // TntBlock.java:92 (`prime`): fires PRIME_FUSE with no source entity for every
        // priming path pumpkin routes through this function (flint & steel/fire charge,
        // initial redstone power, post-place redstone power, and fire spreading onto the
        // block in fire.rs).
        emit_game_event(
            world,
            &GameEvent::PrimeFuse,
            spawn_pos,
            &GameEventContext::none(),
        );
        true
    }
}

impl BlockBehaviour for TNTBlock {
    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        let item = args.item_stack.item;
        if item != &Item::FLINT_AND_STEEL && item != &Item::FIRE_CHARGE {
            return BlockActionResult::Pass;
        }
        let world = args.player.world();
        // TntBlock.java:100-128: consume the flint-and-steel durability or fire charge
        // only after prime succeeds; a disabled TNT gamerule leaves the action unhandled.
        if !Self::prime(&world, args.position) {
            // TntBlock.java:124-127: with TNT_EXPLODES off the player gets the overlay message.
            if !world.level_info.load().game_rules.tnt_explodes {
                args.player.send_system_message_raw(
                    &TextComponent::translate(translation::java::BLOCK_MINECRAFT_TNT_DISABLED, []),
                    true,
                );
            }
            return BlockActionResult::Pass;
        }
        // TntBlock.java:113-120: useItemOn removes the block after prime succeeds.
        world.set_block_state(args.position, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);

        if item == &Item::FLINT_AND_STEEL {
            args.player.damage_item_in_slot(args.equipment_slot, 1);
        } else {
            args.item_stack
                .decrement_unless_creative(args.player.gamemode.load(), 1);
            let hand = if args.equipment_slot == &EquipmentSlot::MAIN_HAND {
                Hand::Right
            } else {
                Hand::Left
            };
            let slot = if hand == Hand::Right {
                args.player.inventory().get_selected_slot() as usize
            } else {
                pumpkin_inventory::player::player_inventory::PlayerInventory::OFF_HAND_SLOT
            };
            args.player
                .inventory()
                .set_stack_in_hand(hand, args.item_stack.clone());
            args.player.sync_hand_slot(slot, args.item_stack.clone());
        }

        BlockActionResult::Success
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        // TntBlock.java:46-53: onPlace only primes when the block itself changed.
        if args.block != Block::from_state_id(args.old_state_id)
            && block_receives_redstone_power(args.world, args.position)
            && Self::prime(args.world, args.position)
        {
            // TntBlock.java:48-52: onPlace removes the TNT after a successful prime.
            args.world
                .set_block_state(args.position, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
        }
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        if block_receives_redstone_power(args.world, args.position)
            && Self::prime(args.world, args.position)
        {
            // TntBlock.java:57-63: neighborChanged removes the TNT after a successful prime.
            args.world
                .set_block_state(args.position, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
        }
    }

    fn player_will_destroy(&self, args: PlayerWillDestroyArgs<'_>) {
        // TntBlock.java:65-72: playerWillDestroy runs before removal, so unstable TNT can
        // still be primed from the original block state.
        let props = TntLikeProperties::from_state_id(args.state.id);
        if props.r#unstable && args.player.gamemode.load() != GameMode::Creative {
            Self::prime(args.world, args.position);
        }
    }

    fn on_projectile_hit(&self, args: OnProjectileHitArgs<'_>) {
        // TntBlock.java:153-163: a burning projectile primes the TNT, which is then removed,
        // but only where `Projectile.mayInteract` allows it (spawn protection / world border
        // for a player owner, `mobGriefing` for any other owner), checked before priming.
        if args.projectile.get_entity().is_on_fire()
            && crate::entity::projectile::projectile_may_interact(
                args.projectile,
                args.server,
                args.world,
                args.position,
            )
            && Self::prime(args.world, args.position)
        {
            args.world
                .set_block_state(args.position, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
        }
    }

    fn explode(&self, args: ExplodeArgs<'_>) {
        // TntBlock.java:75-83 (`wasExploded`): only spawns the TNT entity when the
        // `tntExplodes` game rule is enabled. The PrimedTnt constructor's random kick is
        // applied by `TNTEntity::init_data_tracker`.
        if !args.world.level_info.load().game_rules.tnt_explodes {
            return;
        }
        let spawn_pos = Vector3::new(
            args.position.0.x as f64 + 0.5,
            args.position.0.y as f64,
            args.position.0.z as f64 + 0.5,
        );
        let entity = Entity::new(args.world.clone(), spawn_pos, &EntityType::TNT);
        let fuse = rand::rng().random_range(0..DEFAULT_FUSE / 4) + DEFAULT_FUSE / 8;
        let tnt = Arc::new(TNTEntity::new(entity, DEFAULT_POWER, fuse));
        args.world.spawn_entity(tnt);
    }

    fn should_drop_items_on_explosion(&self) -> bool {
        false
    }
}

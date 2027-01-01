use pumpkin_data::Block;
use pumpkin_data::BlockStateId;
use pumpkin_data::block_properties::TntLikeProperties;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::sound::SoundCategory;
use pumpkin_data::translation;
use pumpkin_macros::pumpkin_block;
use pumpkin_util::GameMode;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::text::TextComponent;
use pumpkin_world::world::BlockFlags;
use std::sync::Arc;

use super::redstone::block_receives_redstone_power;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, ExplodeArgs, OnNeighborUpdateArgs, OnProjectileHitArgs, PlacedArgs,
    PlayerWillDestroyArgs, UseWithItemArgs,
};
use crate::entity::EntityBase;
use crate::entity::tnt::TNTEntity;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};

#[pumpkin_block("minecraft:tnt")]
pub struct TNTBlock;

impl TNTBlock {
    /// Vanilla `TntBlock.prime` plus the block removal its callers do.
    pub fn prime(world: &Arc<World>, location: &BlockPos) -> bool {
        // TntBlock.java:87-96: prime refuses to create PrimedTnt when TNT_EXPLODES is false.
        if !world.level_info.load().game_rules.tnt_explodes {
            return false;
        }

        // Claim the block atomically: if another task replaced the TNT in the meantime, its
        // block stays untouched and only one caller ever ignites this TNT.
        let tnt_state = world.get_block_state_id(location);
        if Block::from_state_id(tnt_state) != &Block::TNT
            || !world.set_block_state_if(
                location,
                tnt_state,
                BlockStateId::AIR,
                BlockFlags::NOTIFY_ALL,
            )
        {
            return false;
        }

        if Self::spawn_primed(world, location) {
            return true;
        }

        // A plugin cancelled priming: put the TNT back unless something else took its place.
        // Skipping `placed` keeps powered TNT from re-priming itself in a loop.
        world.set_block_state_if(
            location,
            BlockStateId::AIR,
            tnt_state,
            BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
        );
        false
    }

    /// Primes a TNT block that the caller itself takes out of the world.
    pub fn spawn_primed(world: &Arc<World>, location: &BlockPos) -> bool {
        let Some(tnt) = Self::prepare(world, location) else {
            return false;
        };
        Self::ignite(world, location, tnt);
        true
    }

    /// Gamerule and plugin events; `None` when priming is denied.
    fn prepare(world: &Arc<World>, location: &BlockPos) -> Option<Arc<TNTEntity>> {
        if !world.level_info.load().game_rules.tnt_explodes {
            return None;
        }
        let mut event = crate::plugin::api::events::block::tnt_prime::TNTPrimeEvent::new(
            *location,
            "REDSTONE".to_string(),
        );
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return None;
        }

        let tnt = TNTEntity::primed(world, location, TNTEntity::DEFAULT_FUSE);
        let mut prime_event =
            crate::plugin::api::events::entity::explosion_prime::ExplosionPrimeEvent::new(
                tnt.get_entity().entity_id,
                TNTEntity::DEFAULT_POWER,
                false,
            );
        if let Some(server) = world.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut prime_event);
        }
        if prime_event.cancelled {
            return None;
        }

        Some(tnt)
    }

    fn ignite(world: &Arc<World>, location: &BlockPos, tnt: Arc<TNTEntity>) {
        let pos = tnt.get_entity().pos.load();
        world.spawn_entity(tnt);
        world.play_sound(
            pumpkin_data::sound::Sound::EntityTntPrimed,
            SoundCategory::Blocks,
            &pos,
        );
        // TntBlock.java:92 (`prime`): fires PRIME_FUSE with no source entity for every
        // priming path pumpkin routes through `prime` (flint & steel/fire charge,
        // initial redstone power, post-place redstone power, and fire spreading onto the
        // block in fire.rs). `emit_game_event` reaches vibration listeners; the
        // `World::emit_game_event` call below tells plugins (`GenericGameEvent`).
        let event_pos = location.to_centered_f64();
        emit_game_event(
            world,
            &GameEvent::PrimeFuse,
            event_pos,
            &GameEventContext::none(),
        );
        world.emit_game_event(GameEvent::PrimeFuse.name(), event_pos);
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
        if item == &Item::FLINT_AND_STEEL {
            args.player.damage_item_in_slot(args.equipment_slot, 1);
        } else {
            args.item_stack
                .decrement_unless_creative(args.player.gamemode.load(), 1);
        }

        BlockActionResult::Success
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        // TntBlock.java:46-53: onPlace only primes when the block itself changed.
        if args.block != Block::from_state_id(args.old_state_id)
            && block_receives_redstone_power(args.world, args.position)
        {
            Self::prime(args.world, args.position);
        }
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        if block_receives_redstone_power(args.world, args.position) {
            Self::prime(args.world, args.position);
        }
    }

    fn player_will_destroy(&self, args: PlayerWillDestroyArgs<'_>) {
        // TntBlock.java:65-72: playerWillDestroy runs before removal, so unstable TNT can
        // still be primed from the original block state. The player's break removes it.
        let props = TntLikeProperties::from_state_id(args.state.id);
        if props.r#unstable && args.player.gamemode.load() != GameMode::Creative {
            Self::spawn_primed(args.world, args.position);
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
        {
            Self::prime(args.world, args.position);
        }
    }

    fn explode(&self, args: ExplodeArgs<'_>) {
        // Vanilla `TntBlock.wasExploded` (TntBlock.java:75-83): gated on
        // `GameRules.TNT_EXPLODES`, no sound. `TNTEntity::primed` applies the
        // PrimedTnt constructor's random kick and `random_short_fuse` the short fuse.
        if !args.world.level_info.load().game_rules.tnt_explodes {
            return;
        }
        let fuse = TNTEntity::random_short_fuse(TNTEntity::DEFAULT_FUSE);
        let tnt = TNTEntity::primed(args.world, args.position, fuse);
        args.world.spawn_entity(tnt);
    }

    fn should_drop_items_on_explosion(&self) -> bool {
        false
    }
}

use std::sync::Arc;
use std::sync::atomic::Ordering;

use pumpkin_data::entity::EntityType;
use pumpkin_macros::pumpkin_block;

use crate::block::entities::end_gateway::EndGatewayBlockEntity;
use crate::block::{BlockBehaviour, OnEntityCollisionArgs, OnSyncedBlockEventArgs, PlacedArgs};

/// `end_gateway` (`EndGatewayBlock.java`).
#[pumpkin_block("minecraft:end_gateway")]
pub struct EndGatewayBlock;

/// `Entity.getDimensionChangingDelay` (300 ticks; `ServerPlayer` overrides it to 10).
fn dimension_changing_delay(entity_type: &EntityType) -> u32 {
    if entity_type == &EntityType::PLAYER {
        10
    } else {
        300
    }
}

impl BlockBehaviour for EndGatewayBlock {
    /// `EndGatewayBlock.entityInside` (`EndGatewayBlock.java:88-99`) plus the destination lookup
    /// from `EndGatewayBlock.getPortalDestination` (`EndGatewayBlock.java:101-123`).
    fn on_entity_collision(&self, args: OnEntityCollisionArgs<'_>) {
        let entity = args.entity.get_entity();

        // `Entity.canUsePortal(false)`: alive, and not a passenger.
        if !entity.is_alive() || entity.has_vehicle() {
            return;
        }

        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return;
        };
        let Some(end_gateway) = block_entity
            .as_any()
            .downcast_ref::<EndGatewayBlockEntity>()
        else {
            return;
        };

        if end_gateway.is_cooling_down() {
            return;
        }

        end_gateway.trigger_cooldown(args.world, *args.position);

        // `Entity.setAsInsidePortal`: an entity still on portal cooldown only has that cooldown
        // refreshed instead of starting a teleport.
        let cooldown = dimension_changing_delay(entity.entity_type);
        if entity.portal_cooldown.load(Ordering::Relaxed) > 0 {
            entity.portal_cooldown.store(cooldown, Ordering::Relaxed);
            return;
        }

        if let Some(destination) = end_gateway.get_portal_position(args.world, *args.position) {
            // `getPortalDestination` keeps the entity's rotation and velocity
            // (`Relative.union(Relative.DELTA, Relative.ROTATION)`).
            let yaw = entity.yaw.load();
            let pitch = entity.pitch.load();
            entity.portal_cooldown.store(cooldown, Ordering::Relaxed);
            args.entity
                .teleport(destination, Some(yaw), Some(pitch), args.world.clone());
        }
    }

    fn on_synced_block_event(&self, args: OnSyncedBlockEventArgs<'_>) -> bool {
        if let Some(block_entity) = args.world.get_block_entity(args.position)
            && let Some(end_gateway) = block_entity
                .as_any()
                .downcast_ref::<EndGatewayBlockEntity>()
        {
            end_gateway.trigger_event(args.r#type, args.data)
        } else {
            args.r#type == EndGatewayBlockEntity::EVENT_COOLDOWN
        }
    }

    /// `EndGatewayBlock.newBlockEntity` (`EndGatewayBlock.java:40-43`).
    fn placed(&self, args: PlacedArgs<'_>) {
        let block_entity = EndGatewayBlockEntity::new(*args.position);
        args.world.add_block_entity(Arc::new(block_entity));
    }
}

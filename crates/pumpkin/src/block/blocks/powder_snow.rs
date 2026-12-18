use pumpkin_data::Block;
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;

use crate::block::{BlockBehaviour, BlockFuture, OnEntityCollisionArgs, OnLandedUponArgs};
use crate::entity::EntityBase;

#[pumpkin_block("minecraft:powder_snow")]
pub struct PowderSnowBlock;

const FALLING_COLLISION_SHAPE: BoundingBox =
    BoundingBox::new_array([0.0, 0.0, 0.0], [1.0, 0.9, 1.0]);
// `EntityCollisionContext.isAbove` compares against `1.0E-5F` (a float literal).
const WALK_ON_EPSILON: f32 = 1.0e-5;

pub(crate) async fn can_entity_walk_on_powder_snow(entity: &dyn EntityBase) -> bool {
    let base = entity.get_entity();
    if base
        .entity_type
        .has_tag(&tag::EntityType::MINECRAFT_POWDER_SNOW_WALKABLE_MOBS)
    {
        return true;
    }

    let Some(living) = entity.get_living_entity() else {
        return false;
    };

    let equipment = living.entity_equipment.lock().await;
    equipment
        .equipment
        .get(&EquipmentSlot::FEET)
        .is_some_and(|boots| boots.item == &Item::LEATHER_BOOTS)
}

fn is_entity_above_block(entity: &crate::entity::Entity, position: &BlockPos) -> bool {
    let bb = entity.bounding_box.load();
    let block_top = f64::from(position.0.y) + 1.0;
    // `EntityCollisionContext.isAbove`: `entityBottom > pos.y + shape.maxY - 1.0E-5F`.
    bb.min.y > block_top - f64::from(WALK_ON_EPSILON)
}

fn is_entity_descending(entity: &crate::entity::Entity) -> bool {
    // `Entity.isDescending` is `isShiftKeyDown` (`Entity.java:2693-2695`), not the vertical velocity.
    entity.is_sneaking()
}

pub(crate) async fn collision_shape_for_entity(
    entity: &dyn EntityBase,
    position: &BlockPos,
) -> Option<BoundingBox> {
    let fall_distance = entity
        .get_living_entity()
        .map_or(0.0, |living| living.fall_distance.load());

    if fall_distance > 2.5f32 {
        return Some(FALLING_COLLISION_SHAPE);
    }

    let base = entity.get_entity();
    if base.entity_type == &EntityType::FALLING_BLOCK {
        return Some(BoundingBox::full_block());
    }

    if can_entity_walk_on_powder_snow(entity).await
        && is_entity_above_block(base, position)
        && !is_entity_descending(base)
    {
        return Some(BoundingBox::full_block());
    }

    None
}

pub(crate) async fn inside_collision_shape_for_entity(
    entity: &dyn EntityBase,
    position: &BlockPos,
) -> BoundingBox {
    collision_shape_for_entity(entity, position)
        .await
        .unwrap_or_else(BoundingBox::full_block)
}

impl BlockBehaviour for PowderSnowBlock {
    fn on_landed_upon<'a>(&'a self, args: OnLandedUponArgs<'a>) -> BlockFuture<'a, ()> {
        Box::pin(async move {
            if args.entity.get_living_entity().is_some() && args.fall_distance >= 4.0 {
                // `LivingEntity.getFallSounds` picks the entity's own small/big pair; the trait
                // hook splits at `> 4`, so feed it a value on the right side of vanilla's 7.
                let sound =
                    args.entity
                        .get_fall_sound(if args.fall_distance < 7.0 { 0 } else { 5 });
                args.entity.get_entity().play_sound(sound);
            }
        })
    }

    fn on_entity_collision<'a>(&'a self, args: OnEntityCollisionArgs<'a>) -> BlockFuture<'a, ()> {
        Box::pin(async move {
            let entity = args.entity.get_entity();
            // `PowderSnowBlock.entityInside`: a living entity is only slowed by the powder snow it
            // is actually standing in, not by every powder snow block its hitbox touches. Without
            // the check, snow at head height slowed a player standing on solid ground.
            let stuck_in_snow = args.entity.get_living_entity().is_none()
                || args.world.get_block(&entity.block_pos.load()) == &Block::POWDER_SNOW;
            if stuck_in_snow {
                let multiplier = Vector3::new(0.9, 1.5, 0.9);
                if let Some(player) = args.entity.get_player() {
                    // `Player.makeStuckInBlock` is the player-specific collision hook
                    // (`Player.java:1515-1520`).
                    player.make_stuck_in_block(args.state, multiplier).await;
                } else {
                    entity.slow_movement(args.state, multiplier).await;
                }
            }

            if entity.fire_ticks.load(std::sync::atomic::Ordering::Relaxed) > 0 {
                let can_destroy = args.entity.get_player().is_some()
                    || args.world.level_info.load().game_rules.mob_griefing;
                if can_destroy {
                    let _ = args
                        .world
                        .break_block(
                            args.position,
                            None,
                            BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
                        )
                        .await;
                }
            }

            entity.extinguish();
        })
    }
}

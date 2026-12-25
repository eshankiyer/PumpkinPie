// Legacy invariant checks retained for vanilla behavior; migrate these paths before removing this allow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::sync::Arc;

use crate::block::entities::bed::BedBlockEntity;
use pumpkin_data::block_properties::BedPart;
use pumpkin_data::block_properties::CampfireLikeProperties;
use pumpkin_data::entity::{EntityPose, EntityType};
use pumpkin_data::tag::Taggable;
use pumpkin_data::translation;
use pumpkin_data::{Block, BlockStateId};
use pumpkin_macros::pumpkin_block_from_tag;
use pumpkin_util::GameMode;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;
use uuid::Uuid;

use crate::block::OnLandedUponArgs;
use crate::block::UpdateEntityMovementAfterFallOnArgs;
use crate::block::bounce_entity_after_fall;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, BrokenArgs, CanPlaceAtArgs, NormalUseArgs, OnPlaceArgs, OnStateReplacedArgs,
    PlacedArgs,
};
use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::world::World;

type BedProperties = pumpkin_data::block_properties::WhiteBedLikeProperties;

const NO_SLEEP_IDS: &[u16] = &[
    EntityType::BLAZE.id,
    EntityType::BOGGED.id,
    EntityType::SKELETON.id,
    EntityType::STRAY.id,
    EntityType::WITHER_SKELETON.id,
    EntityType::BREEZE.id,
    EntityType::CREAKING.id,
    EntityType::CREEPER.id,
    EntityType::DROWNED.id,
    EntityType::ENDERMITE.id,
    EntityType::EVOKER.id,
    EntityType::GIANT.id,
    EntityType::GUARDIAN.id,
    EntityType::ELDER_GUARDIAN.id,
    EntityType::ILLUSIONER.id,
    EntityType::OCELOT.id,
    EntityType::PIGLIN.id,
    EntityType::PIGLIN_BRUTE.id,
    EntityType::PILLAGER.id,
    EntityType::PHANTOM.id,
    EntityType::RAVAGER.id,
    EntityType::SILVERFISH.id,
    EntityType::SPIDER.id,
    EntityType::CAVE_SPIDER.id,
    EntityType::VEX.id,
    EntityType::VINDICATOR.id,
    EntityType::WARDEN.id,
    EntityType::WITCH.id,
    EntityType::WITHER.id,
    EntityType::ZOGLIN.id,
    EntityType::ZOMBIE.id,
    EntityType::ZOMBIE_VILLAGER.id,
    EntityType::HUSK.id,
    EntityType::ENDERMAN.id,
    EntityType::ZOMBIFIED_PIGLIN.id,
];

#[pumpkin_block_from_tag("minecraft:beds")]
pub struct BedBlock;

impl BlockBehaviour for BedBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        if let Some(player) = args.player {
            let facing = player.get_entity().get_horizontal_facing();
            return args
                .block_accessor
                .get_block_state(args.position)
                .replaceable()
                && args
                    .block_accessor
                    .get_block_state(&args.position.offset(facing.to_offset()))
                    .replaceable();
        }
        false
    }

    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        if let Some(living) = args.entity.get_living_entity() {
            living.handle_fall_damage(args.entity, args.fall_distance * 0.5, 1.0);
        }
    }

    fn update_entity_movement_after_fall_on(&self, args: UpdateEntityMovementAfterFallOnArgs<'_>) {
        bounce_entity_after_fall(args.entity, 0.66);
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut bed_props = BedProperties::default(args.block);

        bed_props.facing = args.player.get_entity().get_horizontal_facing();
        bed_props.part = BedPart::Foot;

        bed_props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let bed_entity = BedBlockEntity::new(*args.position);
        args.world.add_block_entity(Arc::new(bed_entity));

        let mut bed_head_props = BedProperties::default(args.block);
        bed_head_props.facing = BedProperties::from_state_id(args.state_id).facing;
        bed_head_props.part = BedPart::Head;

        let bed_head_pos = args.position.offset(bed_head_props.facing.to_offset());
        args.world.set_block_state(
            &bed_head_pos,
            bed_head_props.to_state_id(args.block),
            BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
        );

        let bed_head_entity = BedBlockEntity::new(bed_head_pos);
        args.world.add_block_entity(Arc::new(bed_head_entity));
    }

    fn broken(&self, args: BrokenArgs<'_>) {
        let bed_props = BedProperties::from_state_id(args.state.id);
        let other_half_pos = if bed_props.part == BedPart::Head {
            args.position
                .offset(bed_props.facing.opposite().to_offset())
        } else {
            args.position.offset(bed_props.facing.to_offset())
        };

        let neighbor_state_id = args.world.get_block_state_id(&other_half_pos);
        if neighbor_state_id.to_block_id() != args.block.id {
            args.world.update_neighbors(&other_half_pos, None);
            return;
        }

        let is_creative = args.player.gamemode.load() == GameMode::Creative;
        let flags = if bed_props.part == BedPart::Foot && !is_creative {
            // Breaking foot in survival -> allow head to drop
            BlockFlags::NOTIFY_ALL
        } else {
            // Breaking head OR creative mode -> skip drops
            BlockFlags::SKIP_DROPS | BlockFlags::NOTIFY_ALL
        };

        args.world
            .break_block(&other_half_pos, Some(args.player), flags);
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        if args.moved {
            return;
        }

        // If the block is being replaced with air (i.e., broken), the `broken` callback
        // will handle breaking the other half with the correct drop flags. Only handle it here
        // if the block is being replaced with something else (e.g., piston movement).
        // Handling the air case here would remove the head with `SKIP_DROPS` before `broken`
        // runs, losing the bed drop when the foot is broken in survival (vanilla removes the
        // head through `BedBlock.updateShape` -> `destroyBlock(pos, true)`).
        let new_state_id = args.world.get_block_state_id(args.position);
        let new_block = Block::from_state_id(new_state_id);
        if new_block == &Block::AIR {
            return;
        }

        let bed_props = BedProperties::from_state_id(args.old_state_id);
        let other_half_pos = if bed_props.part == BedPart::Head {
            args.position
                .offset(bed_props.facing.opposite().to_offset())
        } else {
            args.position.offset(bed_props.facing.to_offset())
        };

        let (other_block, other_state) = args.world.get_block_and_state(&other_half_pos);
        if other_block == args.block {
            let other_props = BedProperties::from_state_id(other_state.id);
            if other_props.part != bed_props.part {
                args.world.break_block(
                    &other_half_pos,
                    None,
                    BlockFlags::SKIP_DROPS | BlockFlags::NOTIFY_ALL,
                );
            }
        }
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        Self::use_bed(args.world, args.player, args.block, args.position)
    }
}

impl BedBlock {
    #[expect(clippy::too_many_lines)]
    fn use_bed(
        world: &Arc<World>,
        player: &Arc<Player>,
        block: &Block,
        position: &BlockPos,
    ) -> BlockActionResult {
        let state_id = world.get_block_state_id(position);
        let bed_props = BedProperties::from_state_id(state_id);

        let (bed_head_pos, bed_foot_pos) = if bed_props.part == BedPart::Head {
            (
                *position,
                position.offset(bed_props.facing.opposite().to_offset()),
            )
        } else {
            (position.offset(bed_props.facing.to_offset()), *position)
        };

        // `BedBlock.useWithoutItem` (`BedBlock.java:84-90`): a foot without its head does nothing.
        if bed_props.part == BedPart::Foot && world.get_block(&bed_head_pos) != block {
            return BlockActionResult::Consume;
        }

        // Explode if bed rule explodes (EnvironmentAttributes.BED_RULE)
        if world.dimension.bed_rule.explodes {
            world.break_block(&bed_head_pos, None, BlockFlags::SKIP_DROPS);
            world.break_block(&bed_foot_pos, None, BlockFlags::SKIP_DROPS);

            world.explode(
                bed_head_pos.to_centered_f64(),
                5.0,
                crate::world::ExplosionInteraction::Block,
            );

            return BlockActionResult::SuccessServer;
        }

        let is_dark = world.is_dark_outside();
        let can_sleep = world.dimension.bed_rule.can_sleep(is_dark);
        let can_set_spawn = world.dimension.bed_rule.can_set_spawn(is_dark);

        // `ServerPlayer.startSleepInBed` rejects a bed that can do neither before any
        // other check.
        if !can_set_spawn && !can_sleep {
            player.send_overlay_message(&pumpkin_macros::translate_cross!(
                translation::java::BLOCK_MINECRAFT_BED_NO_SLEEP,
                translation::bedrock::TILE_BED_NOSLEEP
            ));
            return BlockActionResult::SuccessServer;
        }

        // `ServerPlayer.bedBlocked` uses `Player.freeAt`, whose suffocation predicate
        // differs from a generic solid-block check (`ServerPlayer.java:1261-1263`).
        if !player.free_at(&bed_head_pos.up()) || !player.free_at(&bed_foot_pos.up()) {
            // Vanilla uses `ServerPlayer.sendOverlayMessage` for bed failure feedback
            // (`ServerPlayer.java:1798-1805`).
            player.send_overlay_message(&pumpkin_macros::translate_cross!(
                translation::java::BLOCK_MINECRAFT_BED_OBSTRUCTED,
                translation::bedrock::TILE_BED_OBSTRUCTED
            ));
            return BlockActionResult::SuccessServer;
        }

        // Make sure the bed is not occupied
        if bed_props.occupied {
            // Vanilla BedBlock.kickVillagerOutOfBed: a sleeping villager in this
            // bed is woken up instead of showing the "occupied" message.
            let aabb = pumpkin_util::math::boundingbox::BoundingBox::new(
                bed_head_pos.to_f64(),
                Vector3::new(
                    f64::from(bed_head_pos.0.x) + 1.0,
                    f64::from(bed_head_pos.0.y) + 1.0,
                    f64::from(bed_head_pos.0.z) + 1.0,
                ),
            );
            let sleeping_villager =
                world
                    .get_entities_at_box(&aabb)
                    .into_iter()
                    .find_map(|entity| {
                        let villager = entity
                            .cast_any()
                            .downcast_ref::<crate::entity::passive::villager::VillagerEntity>(
                        )?;
                        (villager.get_entity().pose.load() == EntityPose::Sleeping)
                            .then(|| entity.clone())
                    });

            if let Some(entity) = sleeping_villager {
                let villager = entity
                    .cast_any()
                    .downcast_ref::<crate::entity::passive::villager::VillagerEntity>()
                    .unwrap();
                villager.stop_sleeping(world);
                return BlockActionResult::SuccessServer;
            }

            player.send_overlay_message(&pumpkin_macros::translate_cross!(
                translation::java::BLOCK_MINECRAFT_BED_OCCUPIED,
                translation::bedrock::TILE_BED_OCCUPIED
            ));
            return BlockActionResult::SuccessServer;
        }

        // `ServerPlayer.startSleepInBed` (`ServerPlayer.java:1188`) refuses without a message. A
        // sleeper who took a second bed would leave the first one occupied for good.
        if player.is_sleeping() || player.living_entity.health.load() <= 0.0 {
            return BlockActionResult::SuccessServer;
        }

        // Make sure player is close enough
        if !player
            .position()
            .is_within_bounds(bed_head_pos.to_f64(), 3.0, 2.0, 3.0)
            && !player
                .position()
                .is_within_bounds(bed_foot_pos.to_f64(), 3.0, 2.0, 3.0)
        {
            player.send_overlay_message(&pumpkin_macros::translate_cross!(
                translation::java::BLOCK_MINECRAFT_BED_TOO_FAR_AWAY,
                translation::bedrock::TILE_BED_TOOFAR
            ));
            return BlockActionResult::SuccessServer;
        }

        // Set respawn point
        if can_set_spawn
            && player.set_respawn_point(
                world.dimension.clone(),
                bed_head_pos,
                player.get_entity().yaw.load(),
                player.get_entity().pitch.load(),
                false,
            )
        {
            player.send_system_message(&pumpkin_macros::translate_cross!(
                translation::java::BLOCK_MINECRAFT_SET_SPAWN,
                translation::bedrock::TILE_BED_RESPAWNSET
            ));
        }

        // Make sure the time and weather allows sleep
        if !can_sleep {
            player.send_overlay_message(&pumpkin_macros::translate_cross!(
                translation::java::BLOCK_MINECRAFT_BED_NO_SLEEP,
                translation::bedrock::TILE_BED_NOSLEEP
            ));
            return BlockActionResult::SuccessServer;
        }

        // Make sure there are no monsters nearby
        let universal_anger = world.level_info.load().game_rules.universal_anger;
        for entity in world.entities.load().iter() {
            if !entity_prevents_sleep(entity.as_ref(), player.gameprofile.id, universal_anger) {
                continue;
            }

            let pos = entity.get_entity().pos.load();
            if pos.is_within_bounds(bed_head_pos.to_f64(), 8.0, 5.0, 8.0)
                || pos.is_within_bounds(bed_foot_pos.to_f64(), 8.0, 5.0, 8.0)
            {
                player.send_overlay_message(&pumpkin_macros::translate_cross!(
                    translation::java::BLOCK_MINECRAFT_BED_NOT_SAFE,
                    translation::bedrock::TILE_BED_NOTSAFE
                ));
                return BlockActionResult::SuccessServer;
            }
        }

        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::player::player_bed::PlayerBedEnterEvent::new(
                    player.clone(),
                    bed_head_pos,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return BlockActionResult::SuccessServer;
            }
        }

        if !player.sleep(bed_head_pos) {
            return BlockActionResult::SuccessServer;
        }
        player.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::SleptInBed,
        );
        player.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            pumpkin_data::statistic::CustomStatistic::SleepInBed as i32,
            1,
        );
        Self::set_occupied(true, world, block, position, state_id);

        BlockActionResult::SuccessServer
    }

    /// `BedBlock.findStandUpPosition`'s danger predicate
    /// (`net/minecraft/world/level/block/BedBlock.java:206-264`, via `DismountHelper`).
    fn is_dangerous_stand_position(
        world: &World,
        position: &BlockPos,
        entity_type: &EntityType,
    ) -> bool {
        let state = world.get_block_state(position);
        let block = Block::from_state_id(state.id);
        let burning = block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_FIRE)
            || block == &Block::LAVA
            || block == &Block::MAGMA_BLOCK
            || block == &Block::LAVA_CAULDRON
            || ((block == &Block::CAMPFIRE || block == &Block::SOUL_CAMPFIRE)
                && CampfireLikeProperties::from_state_id(state.id).lit);
        (!entity_type.fire_immune && burning)
            || block == &Block::WITHER_ROSE
            || block == &Block::SWEET_BERRY_BUSH
            || block == &Block::CACTUS
            || block == &Block::POWDER_SNOW
    }

    /// Checks a single candidate offset from `base` for a safe, collision-free stand-up spot.
    fn find_stand_up_candidate(
        world: &World,
        base: &BlockPos,
        offsets: &[(i32, i32)],
        check_dangerous: bool,
        entity_type: &EntityType,
    ) -> Option<Vector3<f64>> {
        offsets.iter().find_map(|(dx, dz)| {
            let candidate = BlockPos(Vector3::new(base.0.x + dx, base.0.y, base.0.z + dz));
            if check_dangerous && Self::is_dangerous_stand_position(world, &candidate, entity_type)
            {
                return None;
            }

            let floor_height = world.get_dismount_height(&candidate);
            if !floor_height.is_finite() || floor_height >= 1.0 {
                return None;
            }
            if check_dangerous
                && floor_height <= 0.0
                && Self::is_dangerous_stand_position(world, &candidate.down(), entity_type)
            {
                return None;
            }

            let position = Vector3::new(
                f64::from(candidate.0.x) + 0.5,
                f64::from(candidate.0.y) + floor_height,
                f64::from(candidate.0.z) + 0.5,
            );
            let half_width = f64::from(entity_type.dimension[0]) / 2.0;
            let bounding_box = pumpkin_util::math::boundingbox::BoundingBox::new(
                Vector3::new(position.x - half_width, position.y, position.z - half_width),
                Vector3::new(
                    position.x + half_width,
                    position.y + f64::from(entity_type.dimension[1]),
                    position.z + half_width,
                ),
            );
            let invalid_player_spawn = entity_type == &EntityType::PLAYER
                && (world
                    .get_block(&candidate)
                    .has_tag(&pumpkin_data::tag::Block::MINECRAFT_INVALID_SPAWN_INSIDE)
                    || world
                        .get_block(&candidate.up())
                        .has_tag(&pumpkin_data::tag::Block::MINECRAFT_INVALID_SPAWN_INSIDE));
            (!invalid_player_spawn && world.is_space_empty(bounding_box)).then_some(position)
        })
    }

    /// Finds the first collision-free position around a bed where a sleeping entity can stand.
    ///
    /// This follows `BedBlock.findStandUpPosition` and its offset ordering from
    /// `net/minecraft/world/level/block/BedBlock.java:206-264`.  Pumpkin's world exposes the
    /// equivalent floor-height and block-collision queries directly, so the helper is shared by
    /// players and villagers when they leave a bed.
    pub fn find_stand_up_position(
        world: &World,
        bed_pos: &BlockPos,
        forward: pumpkin_data::BlockDirection,
        yaw: f32,
        entity_type: &EntityType,
    ) -> Option<Vector3<f64>> {
        let right = forward.rotate_clockwise();
        let look_radians = yaw.to_radians();
        let facing_right = match right {
            pumpkin_data::BlockDirection::North => look_radians.cos() < 0.0,
            pumpkin_data::BlockDirection::South => look_radians.cos() > 0.0,
            pumpkin_data::BlockDirection::West => look_radians.sin() > 0.0,
            pumpkin_data::BlockDirection::East => look_radians.sin() < 0.0,
            _ => false,
        };
        let side = if facing_right {
            right.opposite()
        } else {
            right
        };

        let step = |direction: pumpkin_data::BlockDirection| {
            let offset = direction.to_offset();
            (offset.x, offset.z)
        };
        let (forward_x, forward_z) = step(forward);
        let (side_x, side_z) = step(side);
        let surround_offsets = [
            (side_x, side_z),
            (side_x - forward_x, side_z - forward_z),
            (side_x - forward_x * 2, side_z - forward_z * 2),
            (-forward_x * 2, -forward_z * 2),
            (-side_x - forward_x * 2, -side_z - forward_z * 2),
            (-side_x - forward_x, -side_z - forward_z),
            (-side_x, -side_z),
            (-side_x + forward_x, -side_z + forward_z),
            (forward_x, forward_z),
            (side_x + forward_x, side_z + forward_z),
        ];
        let above_offsets = [(0, 0), (-forward_x, -forward_z)];
        let is_bunk = world
            .get_block(&bed_pos.down())
            .has_tag(&pumpkin_data::tag::Block::MINECRAFT_BEDS);

        let mut offsets = surround_offsets.to_vec();
        if !is_bunk {
            offsets.extend(above_offsets);
        }

        if is_bunk {
            for check_dangerous in [true, false] {
                if let Some(position) = Self::find_stand_up_candidate(
                    world,
                    bed_pos,
                    &surround_offsets,
                    check_dangerous,
                    entity_type,
                ) {
                    return Some(position);
                }
                if let Some(position) = Self::find_stand_up_candidate(
                    world,
                    &bed_pos.down(),
                    &surround_offsets,
                    check_dangerous,
                    entity_type,
                ) {
                    return Some(position);
                }
                if let Some(position) = Self::find_stand_up_candidate(
                    world,
                    bed_pos,
                    &above_offsets,
                    check_dangerous,
                    entity_type,
                ) {
                    return Some(position);
                }
            }
        } else {
            for check_dangerous in [true, false] {
                if let Some(position) = Self::find_stand_up_candidate(
                    world,
                    bed_pos,
                    &offsets,
                    check_dangerous,
                    entity_type,
                ) {
                    return Some(position);
                }
            }
        }
        None
    }

    /// Sets `occupied` on both halves of the bed whose half at `block_pos` is in `state_id`.
    ///
    /// A half that has changed in the meantime is left alone, so that a bed broken at the same
    /// moment does not come back. Vanilla reaches the other half through `BedBlock.updateShape`,
    /// which copies the value only from a bed of the same kind.
    pub fn set_occupied(
        occupied: bool,
        world: &Arc<World>,
        block: &Block,
        block_pos: &BlockPos,
        state_id: BlockStateId,
    ) {
        let mut bed_props = BedProperties::from_state_id(state_id);
        bed_props.occupied = occupied;
        world.set_block_state_if(
            block_pos,
            state_id,
            bed_props.to_state_id(block),
            BlockFlags::NOTIFY_LISTENERS,
        );

        let other_half_pos = if bed_props.part == BedPart::Head {
            block_pos.offset(bed_props.facing.opposite().to_offset())
        } else {
            block_pos.offset(bed_props.facing.to_offset())
        };
        bed_props.part = if bed_props.part == BedPart::Head {
            BedPart::Foot
        } else {
            BedPart::Head
        };
        let (other_block, other_state) = world.get_block_and_state_id(&other_half_pos);
        if other_block == block && BedProperties::from_state_id(other_state).part == bed_props.part
        {
            world.set_block_state_if(
                &other_half_pos,
                other_state,
                bed_props.to_state_id(block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }
}

fn entity_prevents_sleep(
    entity: &dyn EntityBase,
    player_uuid: Uuid,
    universal_anger: bool,
) -> bool {
    if entity.get_entity().entity_type.id == EntityType::ZOMBIFIED_PIGLIN.id {
        if let Some(mob) = entity.get_mob() {
            return mob.is_preventing_player_rest(player_uuid, universal_anger);
        }
        return false;
    }

    NO_SLEEP_IDS.contains(&entity.get_entity().entity_type.id)
}

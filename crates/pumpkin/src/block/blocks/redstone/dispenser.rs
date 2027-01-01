use crate::block::GetScreenHandlerFactoryArgs;
use rand::{Rng, RngExt, rng};
use std::sync::Arc;
use std::sync::Mutex;
use uuid::Uuid;

use crate::block::blocks::beehive;
use crate::block::blocks::carved_pumpkin::CarvedPumpkinBlock;
use crate::block::blocks::redstone::block_receives_redstone_power;
use crate::block::blocks::respawn_anchor::RespawnAnchorBlock;
use crate::block::blocks::tnt::TNTBlock;
use crate::block::blocks::wither_skull::can_spawn_mob as can_spawn_wither;
use crate::block::entities::beehive::{BeeReleaseStatus, MAX_HONEY_LEVELS};
use crate::block::registry::{
    BlockActionResult, BlockRegistry, block_item_place_sound, can_replace_with_other_block,
};
use crate::block::{
    BlockBehaviour, GetComparatorOutputArgs, NormalUseArgs, OnNeighborUpdateArgs, OnPlaceArgs,
    OnScheduledTickArgs, OnStateReplacedArgs, PlacedArgs,
};
use crate::entity::decoration::armor_stand::ArmorStandEntity;
use crate::entity::item::ItemEntity;
use crate::entity::mob::sulfur_cube::SulfurCubeEntity;
use crate::entity::passive::sheep::SheepEntity;
use crate::entity::passive::snow_golem::SnowGolemEntity;
use crate::entity::projectile::ThrownItemEntity;
use crate::entity::projectile::arrow::{ArrowEntity, ArrowPickup};
use crate::entity::projectile::egg::EggEntity;
use crate::entity::projectile::experience_bottle::ExperienceBottleEntity;
use crate::entity::projectile::firework_rocket::FireworkRocketEntity;
use crate::entity::projectile::lingering_potion::LingeringPotionEntity;
use crate::entity::projectile::small_fireball::SmallFireballEntity;
use crate::entity::projectile::snowball::SnowballEntity;
use crate::entity::projectile::splash_potion::SplashPotionEntity;
use crate::entity::projectile::trident::TridentEntity;
use crate::entity::tnt::TNTEntity;
use crate::entity::r#type::from_type;
use crate::entity::vehicle::minecart::MinecartEntity;
use crate::entity::{Entity, EntityBase};
use crate::item::ItemMetadata;
use crate::item::items::boat::BoatItem;
use crate::item::items::bucket::{
    FilledBucketItem, play_bucket_evaporation, should_evaporate_in_nether, try_pickup_fluid_at,
    try_place_filled_bucket,
};
use crate::item::items::honeycomb::try_wax_block;
use crate::item::items::ignite::ignition::Ignition;
use crate::item::items::minecart::MinecartItem;
use crate::item::items::spawn_egg::prepare_egg_mob;
use crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason;
use crate::world::World;
use crate::world::game_event::{GameEventContext, emit_game_event};

use crate::block::entities::dispenser::DispenserBlockEntity;
use pumpkin_data::Block;
use pumpkin_data::BlockStateId;
use pumpkin_data::FacingExt;
use pumpkin_data::block_properties::{
    BeeNestLikeProperties, BlockProperties, EndRodLikeProperties, Facing,
    PoweredRailLikeProperties, RailLikeProperties, RespawnAnchorLikeProperties,
    SkeletonSkullLikeProperties,
};
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{EquippableImpl, PotionContentsImpl};
use pumpkin_data::entity::{EntityType, entity_from_egg};
use pumpkin_data::fluid::Fluid;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::particle::Particle;
use pumpkin_data::potion::Potion;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::translation;
use pumpkin_data::world::WorldEvent;
use pumpkin_inventory::Inventory;
use pumpkin_inventory::generic_container_screen_handler::create_generic_3x3;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::boundingbox::{BoundingBox, EntityDimensions};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::wrap_degrees;
use pumpkin_util::text::TextComponent;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockFlags;

struct DispenserScreenFactory(Arc<dyn Inventory>);

impl ScreenHandlerFactory for DispenserScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        let handler = create_generic_3x3(sync_id, player_inventory, self.0.clone(), player);
        let screen_handler_arc = Arc::new(Mutex::new(handler));

        Some(screen_handler_arc as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        pumpkin_macros::translate_cross!(
            translation::java::CONTAINER_DISPENSER,
            translation::bedrock::CONTAINER_DISPENSER
        )
    }
}

#[pumpkin_block("minecraft:dispenser")]
pub struct DispenserBlock;

type DispenserLikeProperties = pumpkin_data::block_properties::DispenserLikeProperties;

struct DispenseContext<'a> {
    world: &'a Arc<World>,
    position: &'a BlockPos,
    facing: Facing,
}

impl<'a> DispenseContext<'a> {
    const fn new(args: &OnScheduledTickArgs<'a>, facing: Facing) -> Self {
        Self {
            world: args.world,
            position: args.position,
            facing,
        }
    }
}

fn triangle<R: Rng>(rng: &mut R, min: f64, max: f64) -> f64 {
    (rng.random::<f64>() - rng.random::<f64>()).mul_add(max, min)
}

const fn to_normal(facing: Facing) -> Vector3<f64> {
    match facing {
        Facing::North => Vector3::new(0., 0., -1.),
        Facing::East => Vector3::new(1., 0., 0.),
        Facing::South => Vector3::new(0., 0., 1.),
        Facing::West => Vector3::new(-1., 0., 0.),
        Facing::Up => Vector3::new(0., 1., 0.),
        Facing::Down => Vector3::new(0., -1., 0.),
    }
}

const fn to_data3d(facing: Facing) -> i32 {
    match facing {
        Facing::North => 2,
        Facing::East => 5,
        Facing::South => 3,
        Facing::West => 4,
        Facing::Up => 1,
        Facing::Down => 0,
    }
}

/// Vanilla `RotationSegment.convertToSegment(Direction)`.
const fn to_rotation16(facing: Facing) -> u8 {
    match facing {
        Facing::South | Facing::Up | Facing::Down => 0,
        Facing::West => 4,
        Facing::North => 8,
        Facing::East => 12,
    }
}

fn water_bottle() -> ItemStack {
    ItemStack::new_with_component(
        1,
        &Item::POTION,
        vec![(
            DataComponent::PotionContents,
            Some(Box::new(PotionContentsImpl {
                potion_id: Some(i32::from(Potion::WATER.id)),
                custom_color: None,
                custom_effects: Vec::new(),
                custom_name: None,
            }) as Box<_>),
        )],
    )
}

/// Vanilla `PotionContents.is(Potions.WATER)` (`PotionContents.java:79-81`).
fn is_water_bottle(stack: &ItemStack) -> bool {
    stack.item.id == Item::POTION.id
        && stack
            .get_data_component::<PotionContentsImpl>()
            .is_some_and(|contents| {
                contents.potion_id == Some(i32::from(Potion::WATER.id))
                    && contents.custom_effects.is_empty()
            })
}

impl BlockBehaviour for DispenserBlock {
    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        if let Some(factory) = self.get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server: args.server,
            world: args.world,
            block: args.block,
            position: args.position,
            player: args.player,
        }) {
            args.player.increment_stat(
                pumpkin_data::statistic::StatisticCategory::Custom,
                pumpkin_data::statistic::CustomStatistic::InspectDispenser as i32,
                1,
            );
            args.player
                .open_handled_screen(factory.as_ref(), Some(*args.position));
        }
        BlockActionResult::Success
    }

    fn get_screen_handler_factory(
        &self,
        args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        let block_entity = args.world.get_block_entity(args.position)?;
        let inventory = block_entity.get_inventory()?;
        Some(Box::new(DispenserScreenFactory(inventory)))
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = DispenserLikeProperties::default(args.block);
        props.facing = args.player.get_entity().get_facing().opposite();
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let dispenser_block_entity = DispenserBlockEntity::new(*args.position);
        args.world
            .add_block_entity(Arc::new(dispenser_block_entity));
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        let powered = block_receives_redstone_power(args.world, args.position)
            || block_receives_redstone_power(args.world, &args.position.up());

        let mut props =
            DispenserLikeProperties::from_state_id(args.world.get_block_state(args.position).id);

        if powered && !props.triggered {
            args.world
                .schedule_block_tick(args.block, *args.position, 4, TickPriority::Normal);
            props.triggered = true;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        } else if !powered && props.triggered {
            props.triggered = false;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if let Some(block_entity) = args.world.get_block_entity(args.position) {
            let Some(dispenser) = block_entity.as_any().downcast_ref::<DispenserBlockEntity>()
            else {
                return;
            };

            if let Some((slot_index, mut item)) = dispenser.get_random_slot() {
                let props = DispenserLikeProperties::from_state_id(
                    args.world.get_block_state(args.position).id,
                );
                let ctx = DispenseContext::new(&args, props.facing);
                Self::dispense(&ctx, dispenser, &mut item);
                dispenser.set_stack(slot_index, item);
            } else {
                args.world
                    .sync_world_event(WorldEvent::SoundDispenserFail, *args.position, 0);
                // Vanilla `DispenserBlock.dispenseFrom` emits BLOCK_ACTIVATE for an empty
                // dispenser (`DispenserBlock.java:88-105`).
                emit_game_event(
                    args.world,
                    &GameEvent::BlockActivate,
                    args.position.to_centered_f64(),
                    &GameEventContext {
                        source_entity: None,
                        affected_block_state: Some(args.world.get_block_state(args.position).id),
                    },
                );
            }
        }
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        // Vanilla `DispenserBlock.affectNeighborsAfterRemoval`
        // (`DispenserBlock.java:156-159`) refreshes adjacent comparator inputs on every
        // removal; unlike most blocks it does not gate on `movedByPiston`.
        args.world.update_comparators(args.position, args.block);
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        crate::block::container_comparator_output(&args)
    }
}

impl DispenserBlock {
    // Velocity values match the vanilla dispenser projectile settings.
    const DEFAULT_PROJECTILE_POWER: f64 = 1.1;
    const DEFAULT_PROJECTILE_UNCERTAINTY: f64 = 6.0;
    const EXPERIENCE_BOTTLE_PROJECTILE_POWER: f64 = 1.375;
    const EXPERIENCE_BOTTLE_PROJECTILE_UNCERTAINTY: f64 = 3.0;
    const POTION_PROJECTILE_POWER: f64 = 1.375;
    const POTION_PROJECTILE_UNCERTAINTY: f64 = 3.0;
    // Fire charges and wind charges declare `power(1.0F)` / `uncertainty(6.6666665F)` in their
    // `createDispenseConfig`, but both override `ProjectileItem.shoot` as a no-op
    // (FireChargeItem.java:75-87, WindChargeItem.java:68-79), so those values never reach the
    // projectile; `dispense_fire_charge` / `dispense_wind_charge` apply `asProjectile`'s own
    // spread instead and need no power/uncertainty constants.
    const FIREWORK_PROJECTILE_POWER: f64 = 0.5;
    const FIREWORK_PROJECTILE_UNCERTAINTY: f64 = 1.0;
    /// `FireworkRocketItem.getEntityJustOutsideOfBlockPos` (FireworkRocketItem.java:92-95).
    const FIREWORK_JUST_OUTSIDE_OF_BLOCK: f64 = 0.500_009_999_999_747_4;

    fn dispense(ctx: &DispenseContext<'_>, dispenser: &DispenserBlockEntity, item: &mut ItemStack) {
        let mut event = crate::plugin::api::events::block::block_dispense::BlockDispenseEvent::new(
            *ctx.position,
            item.item.registry_key.to_string(),
        );
        if let Some(server) = ctx.world.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            ctx.world
                .sync_world_event(WorldEvent::SoundDispenserFail, *ctx.position, 0);
            return;
        }

        // Still missing some specific dispenser behavior that you can find here:
        // https://minecraft.wiki/w/Dispenser#Usage
        let arrows = [
            Item::ARROW.id,
            Item::TIPPED_ARROW.id,
            Item::SPECTRAL_ARROW.id,
        ];
        let boats = BoatItem::ids();

        if arrows.contains(&item.item.id) {
            // Arrows
            Self::fire_arrow(ctx, item);
        } else if item.item.id == Item::TRIDENT.id {
            // `ProjectileItem.asProjectile` (`ProjectileItem.java:12-20`) is used by the
            // projectile dispenser behavior; `TridentItem.asProjectile`
            // (`TridentItem.java:138-141`) creates an allowed-pickup trident.
            Self::fire_trident(ctx, item);
        } else if boats.contains(&item.item.id) {
            // Boats
            if !Self::dispense_boat(ctx, item) {
                Self::drop_item(ctx, item);
            }
        } else if MinecartItem::ids().contains(&item.item.id) {
            // Minecarts
            if !Self::dispense_minecart(ctx, item) {
                Self::drop_item(ctx, item);
            }
        } else if item.item.id == Item::ARMOR_STAND.id {
            // Armor stands
            if !Self::dispense_armor_stand(ctx, item) {
                Self::drop_item(ctx, item);
            }
        } else if item.item.id == Item::TNT.id {
            // The registered TNT behavior first offers the stack to a sulfur cube
            // (`DispenseItemBehavior.java:198-218`) through the same special behavior used by
            // the swallowable-item default (`DispenserBlock.java:108-124`).
            if Self::dispense_sulfur_cube(ctx, item) {
                Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            } else {
                Self::dispense_tnt(ctx, item);
            }
        } else if item.item.id == Item::SNOWBALL.id {
            Self::dispense_snowball(ctx, item);
        } else if item.item.id == Item::EGG.id {
            Self::dispense_egg(ctx, item);
        } else if item.item.id == Item::EXPERIENCE_BOTTLE.id {
            Self::dispense_experience_bottle(ctx, item);
        } else if item.item.id == Item::SPLASH_POTION.id {
            Self::dispense_splash_potion(ctx, item);
        } else if item.item.id == Item::LINGERING_POTION.id {
            Self::dispense_lingering_potion(ctx, item);
        } else if item.item.id == Item::FIRE_CHARGE.id {
            Self::dispense_fire_charge(ctx, item);
        } else if item.item.id == Item::WIND_CHARGE.id {
            Self::dispense_wind_charge(ctx, item);
        } else if item.item.id == Item::FIREWORK_ROCKET.id {
            Self::dispense_firework_rocket(ctx, item);
        } else if item.item.id == Item::BUCKET.id {
            // Empty buckets pick up the fluid in front of the dispenser
            Self::dispense_empty_bucket(ctx, dispenser, item);
        } else if FilledBucketItem::ids().contains(&item.item.id) {
            // Filled buckets place their fluid in front of the dispenser
            Self::dispense_filled_bucket(ctx, item);
        } else if item.item.id == Item::FLINT_AND_STEEL.id {
            // Flint and steel light fires and prime TNT
            Self::dispense_flint_and_steel(ctx, item);
        } else if item.item.id == Item::CARVED_PUMPKIN.id {
            // Vanilla registers a dedicated behavior for this item
            // (DispenseItemBehavior.java:249-265): it only places when doing so completes
            // a golem build.
            Self::dispense_carved_pumpkin(ctx, item);
        } else if item.item.id == Item::WITHER_SKELETON_SKULL.id {
            Self::dispense_wither_skull(ctx, item);
        } else if item.item.id == Item::HONEYCOMB.id {
            // Honeycombs wax copper blocks
            Self::dispense_honeycomb(ctx, item);
        } else if entity_from_egg(item.item.id).is_some() {
            // Spawn eggs
            Self::dispense_spawn_egg(ctx, item);
        } else if item.is_shears() {
            // `ShearsDispenseItemBehavior`: never falls back to dropping the item, a failure
            // just plays the fail sound and leaves the shears in the dispenser.
            Self::dispense_shears(ctx, item);
        } else {
            Self::dispense_rest(ctx, dispenser, item);
        }
    }

    /// The registered behaviors for bottles, glowstone and shulker boxes, then the default one.
    fn dispense_rest(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) {
        if item.item.id == Item::GLASS_BOTTLE.id {
            // Glass bottles fill from water and full beehives
            if !Self::dispense_glass_bottle(ctx, dispenser, item) {
                Self::drop_item_with_sound(ctx, item, WorldEvent::SoundDispenserFail);
            }
        } else if is_water_bottle(item) {
            // Water bottles convert dirt-likes into mud
            if !Self::dispense_water_bottle(ctx, dispenser, item) {
                Self::drop_item(ctx, item);
            }
        } else if item.item.id == Item::GLOWSTONE.id {
            match Self::dispense_glowstone(ctx, item) {
                Some(true) => Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense),
                Some(false) => Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail),
                None => Self::drop_item(ctx, item),
            }
        } else if Block::from_item_id(item.item.id)
            .is_some_and(|block| block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES))
        {
            // Shulker boxes place themselves
            let sound = if Self::dispense_shulker_box(ctx, item) {
                WorldEvent::SoundDispenserDispense
            } else {
                WorldEvent::SoundDispenserFail
            };
            Self::play_dispense_effects(ctx, sound);
        } else if item.get_data_component::<EquippableImpl>().is_some() {
            // The default dispenser method selects equipment first
            // (`DispenserBlock.java:115-124`); the live equipment behavior equips the first
            // eligible entity in the front block (`EquipmentDispenseItemBehavior.java:12-36`).
            if Self::dispense_equipment(ctx, item) {
                Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            } else {
                Self::drop_item(ctx, item);
            }
        } else if item
            .item
            .has_tag(&tag::Item::MINECRAFT_SULFUR_CUBE_SWALLOWABLE)
        {
            // `DispenserBlock.getDefaultDispenseMethod` selects the sulfur-cube behavior for
            // this tag (`DispenserBlock.java:115-124`). It equips in the front block and only
            // falls back to the default item drop when no cube accepts it
            // (`SulfurCubeBlockDispenseItemBehavior.java:14-28`).
            if Self::dispense_sulfur_cube(ctx, item) {
                Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
            } else {
                Self::drop_item(ctx, item);
            }
        } else {
            // TODO: Bone meal, chests onto llamas, brushes onto armadillos
            // Default / Drop
            Self::drop_item(ctx, item);
        }
    }

    /// Vanilla `EquipmentDispenseItemBehavior.dispenseEquipment`
    /// (`EquipmentDispenseItemBehavior.java:20-34`) equips the first eligible living entity in
    /// the block directly in front of the dispenser and marks mob equipment as persistent.
    fn dispense_equipment(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target = Self::target_position(ctx);
        let aabb = BoundingBox::from_block(&target);

        // `getEntitiesOfClass(LivingEntity.class, ...)` includes players, which the world keeps in
        // a list of their own.
        let players = ctx
            .world
            .get_players_at_box(&aabb)
            .into_iter()
            .map(|player| player as Arc<dyn EntityBase>);

        let mut selected = None;
        for entity in ctx
            .world
            .get_entities_at_box(&aabb)
            .into_iter()
            .chain(players)
        {
            if let Some(living) = entity.get_living_entity()
                && living.can_equip_with_dispenser(item)
                // `Mob.canDispenserEquipIntoSlot` is the mob-specific gate (`Mob.java:1117-1118`).
                && entity.get_mob().is_none_or(|mob| {
                    mob.can_dispenser_equip_into_slot(&living.equipment_slot_for_item(item))
                })
            {
                selected = Some(entity);
                break;
            }
        }
        let Some(entity) = selected else {
            return false;
        };
        // The selection predicate above only admits living entities.
        let Some(living) = entity.get_living_entity() else {
            return false;
        };
        let slot = living.equipment_slot_for_item(item);
        let equipped = item.split(1);
        {
            let mut equipment = living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            equipment.put(&slot, equipped.clone());
        };
        if let Some(mob) = entity.get_mob() {
            living
                .equipment_drop_chances
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                // `EquipmentDispenseItemBehavior` calls `Mob.setGuaranteedDrop`
                // (`EquipmentDispenseItemBehavior.java:29-33`, `DropChances.java:28-29`).
                .insert(slot.clone(), 2.0);
            mob.get_mob_entity().set_persistence_required();
        }
        living.send_equipment_changes(&[(slot, equipped)]);
        true
    }

    fn dispense_sulfur_cube(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target = Self::target_position(ctx);
        let aabb = BoundingBox::from_block(&target);

        for entity in ctx.world.get_entities_at_box(&aabb) {
            if let Some(cube) = entity.cast_any().downcast_ref::<SulfurCubeEntity>()
                && cube.equip_item(item)
            {
                item.decrement(1);
                return true;
            }
        }

        false
    }

    fn projectile_spawn_position(ctx: &DispenseContext<'_>) -> Vector3<f64> {
        ctx.position
            .to_centered_f64()
            .add(&(to_normal(ctx.facing) * 0.7))
    }

    fn launch_thrown(
        ctx: &DispenseContext<'_>,
        thrown: &ThrownItemEntity,
        power: f64,
        uncertainty: f64,
    ) {
        let facing = to_normal(ctx.facing);
        // `ProjectileDispenseBehavior.execute` (ProjectileDispenseBehavior.java:30-39) hands
        // `direction.getStepY()` straight to `Projectile.spawnProjectileUsingShoot`
        // (Projectile.java:208-219) with no bias. The `+ 0.1` here is the pre-1.17
        // `AbstractProjectileDispenseBehavior` formula, and it tilted every dispensed
        // projectile upwards: a downward-facing dispenser fired at a slant instead of straight
        // down.
        thrown.set_velocity(facing.x, facing.y, facing.z, power, uncertainty);
    }

    fn finish_projectile_launch(
        ctx: &DispenseContext<'_>,
        projectile: Arc<dyn EntityBase>,
        launch_event: WorldEvent,
    ) {
        ctx.world.spawn_entity(projectile);
        Self::play_dispense_effects(ctx, launch_event);
    }

    fn play_dispense_effects(ctx: &DispenseContext<'_>, sound_event: WorldEvent) {
        ctx.world.sync_world_event(sound_event, *ctx.position, 0);
        ctx.world.sync_world_event(
            WorldEvent::ParticlesShootSmoke,
            *ctx.position,
            to_data3d(ctx.facing),
        );
    }

    fn fire_arrow(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let projectile = item.split(1);

        let facing = to_normal(ctx.facing);
        let arrow_entity = Entity::new(
            ctx.world.clone(),
            Self::projectile_spawn_position(ctx),
            ArrowEntity::entity_type_for_item(projectile.item),
        );
        let arrow =
            ArrowEntity::new_with_item(arrow_entity, None, &projectile, ArrowPickup::Allowed);
        arrow.apply_on_projectile_spawned(&projectile);

        // No `+ 0.1` Y bias: see `launch_thrown`.
        arrow.set_velocity(
            facing.x,
            facing.y,
            facing.z,
            Self::DEFAULT_PROJECTILE_POWER,
            Self::DEFAULT_PROJECTILE_UNCERTAINTY,
        );

        Self::finish_projectile_launch(
            ctx,
            Arc::new(arrow),
            WorldEvent::SoundDispenserProjectileLaunch,
        );
    }

    fn fire_trident(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let projectile = item.split(1);
        let entity = Entity::new(
            ctx.world.clone(),
            Self::projectile_spawn_position(ctx),
            &EntityType::TRIDENT,
        );
        let trident = TridentEntity::new(entity, None);
        *trident
            .item_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = projectile;
        trident.pickup.store(ArrowPickup::Allowed);

        // `ProjectileItem.DispenseConfig` (`ProjectileItem.java:30-36`) supplies these
        // defaults before `ProjectileItem.shoot` (`ProjectileItem.java:19-20`) launches it.
        let facing = to_normal(ctx.facing);
        trident.set_velocity(
            facing.x,
            facing.y,
            facing.z,
            Self::DEFAULT_PROJECTILE_POWER,
            Self::DEFAULT_PROJECTILE_UNCERTAINTY,
        );

        Self::finish_projectile_launch(
            ctx,
            Arc::new(trident),
            WorldEvent::SoundDispenserProjectileLaunch,
        );
    }

    fn target_position(ctx: &DispenseContext<'_>) -> BlockPos {
        let facing = to_normal(ctx.facing);
        ctx.position.offset(Vector3::new(
            facing.x as i32,
            facing.y as i32,
            facing.z as i32,
        ))
    }

    fn has_room_for(
        ctx: &DispenseContext<'_>,
        spawn_pos: Vector3<f64>,
        size: &EntityDimensions,
    ) -> bool {
        let bounding_box = BoundingBox::new_from_pos(spawn_pos.x, spawn_pos.y, spawn_pos.z, size);
        ctx.world.is_space_empty(bounding_box)
            && ctx.world.get_entities_at_box(&bounding_box).is_empty()
    }

    fn dispense_boat(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target = Self::target_position(ctx);
        let is_water = |id: u16| id == Fluid::WATER.id || id == Fluid::FLOWING_WATER.id;

        let spawn_pos = if is_water(ctx.world.get_fluid(&target).id) {
            target.to_f64()
        } else if ctx.world.get_block_state(&target).is_air()
            && is_water(ctx.world.get_fluid(&target.down()).id)
        {
            target.down().to_f64()
        } else {
            return false;
        };

        let entity_type = BoatItem::item_to_entity(item.item);
        let dimensions = EntityDimensions::new(
            entity_type.dimension[0],
            entity_type.dimension[1],
            entity_type.eye_height,
        );
        if !Self::has_room_for(ctx, spawn_pos, &dimensions) {
            return false;
        }

        let _ = item.split(1);
        let facing = to_normal(ctx.facing);
        let boat = from_type(entity_type, spawn_pos, ctx.world, Uuid::new_v4());
        boat.get_entity()
            .set_rotation(facing.x.atan2(facing.z) as f32 * 57.295_776, 0.0);
        ctx.world.spawn_entity(boat);

        ctx.world
            .sync_world_event(WorldEvent::SoundDispenserDispense, *ctx.position, 0);
        true
    }

    fn dispense_armor_stand(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let target = Self::target_position(ctx);
        let spawn_pos = target.to_f64();
        let dimensions = EntityDimensions::new(
            EntityType::ARMOR_STAND.dimension[0],
            EntityType::ARMOR_STAND.dimension[1],
            EntityType::ARMOR_STAND.eye_height,
        );
        if !Self::has_room_for(ctx, spawn_pos, &dimensions) {
            return false;
        }

        let _ = item.split(1);
        let facing = to_normal(ctx.facing);
        let entity = Entity::new(ctx.world.clone(), spawn_pos, &EntityType::ARMOR_STAND);
        entity.set_rotation(facing.x.atan2(facing.z) as f32 * 57.295_776, 0.0);

        ctx.world.play_sound(
            Sound::EntityArmorStandPlace,
            SoundCategory::Blocks,
            &spawn_pos,
        );
        ctx.world
            .spawn_entity(Arc::new(ArmorStandEntity::new(entity)));

        ctx.world
            .sync_world_event(WorldEvent::SoundDispenserDispense, *ctx.position, 0);
        true
    }

    fn dispense_tnt(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        // Vanilla keeps the item and plays the fail click when TNT is disabled.
        if !ctx.world.level_info.load().game_rules.tnt_explodes {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail);
            return;
        }

        let _ = item.split(1);
        let target = Self::target_position(ctx);

        let tnt = TNTEntity::primed(ctx.world, &target, TNTEntity::DEFAULT_FUSE);
        let spawn_pos = tnt.get_entity().pos.load();
        ctx.world.spawn_entity(tnt);
        ctx.world
            .play_sound(Sound::EntityTntPrimed, SoundCategory::Blocks, &spawn_pos);
        // Vanilla `DispenseItemBehavior`'s TNT behavior calls
        // `level.gameEvent(null, GameEvent.ENTITY_PLACE, target)` (`DispenseItemBehavior.java:215`).
        // `emit_game_event` reaches vibration listeners; this one tells plugins (`GenericGameEvent`).
        emit_game_event(
            ctx.world,
            &GameEvent::EntityPlace,
            target.to_centered_f64(),
            &GameEventContext::none(),
        );
        ctx.world
            .emit_game_event(GameEvent::EntityPlace.name(), target.to_centered_f64());

        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
    }

    /// Vanilla `WindChargeItem`. `asProjectile` spreads the launch direction per-axis via
    /// `random.triangle(direction.component, 0.11485)` and sets it as the wind charge's
    /// delta movement directly (no normalization, no power scaling). `WindChargeItem.shoot`
    /// is overridden to a no-op, so `createDispenseConfig`'s `uncertainty = 6.6666665F` /
    /// `power = 1.0F` are declared but never actually applied by the generic dispenser
    /// machinery for this item - `asProjectile`'s own spread is the only randomization that
    /// happens. Do NOT route this through `ThrownItemEntity::set_velocity`'s uncertainty/power
    /// pipeline (`0.0172275`-scaled normalize-then-scale): that is vanilla's *generic*
    /// `Projectile.spawnProjectileUsingShoot` formula, a different one from this item's own,
    /// and using it here would both double the spread and incorrectly renormalize direction.
    fn dispense_wind_charge(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let _ = item.split(1);
        let facing = to_normal(ctx.facing);
        // Vanilla: `DispenserBlock.getDispensePosition(source, 1.0, Vec3.ZERO)` - a full
        // block offset along facing, no extra vector.
        let spawn_pos = ctx.position.to_centered_f64().add(&(facing * 1.0));

        let dir = {
            let mut random = rng();
            Vector3::new(
                triangle(&mut random, facing.x, 0.11485),
                triangle(&mut random, facing.y, 0.11485),
                triangle(&mut random, facing.z, 0.11485),
            )
        };

        let entity = Entity::new(ctx.world.clone(), spawn_pos, &EntityType::WIND_CHARGE);
        entity.velocity.store(dir);
        let len = dir.horizontal_length();
        entity.set_rotation(
            dir.x.atan2(dir.z) as f32 * 57.295_776,
            dir.y.atan2(len) as f32 * 57.295_776,
        );

        let thrown = crate::entity::projectile::ThrownItemEntity {
            entity,
            owner_id: None,
            collides_with_projectiles: false,
            has_hit: std::sync::atomic::AtomicBool::new(false),
            gravity: crate::entity::projectile::wind_charge::WIND_CHARGE_GRAVITY,
        };
        let wind_charge =
            Arc::new(crate::entity::projectile::wind_charge::WindChargeEntity::new_normal(thrown));
        ctx.world.spawn_entity(wind_charge);

        // Vanilla `overrideDispenseEvent = 1051`, a level-event id distinct from the generic
        // dispense sound/smoke fired by the other branches above.
        ctx.world
            .sync_world_event(WorldEvent::SoundWindChargeShoot, *ctx.position, 0);
    }

    fn dispense_spawn_egg(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let Some(entity_type) = entity_from_egg(item.item.id) else {
            return;
        };

        let spawn_pos = Self::target_position(ctx).to_f64();

        let mob = from_type(entity_type, spawn_pos, ctx.world, Uuid::new_v4());
        let yaw = wrap_degrees(rng().random::<f32>() * 360.0) % 360.0;
        mob.get_entity().set_rotation(yaw, 0.0);
        // A dispenser has no acting player, matching vanilla's null `user` for this source.
        prepare_egg_mob(item, &mob, ctx.world, None);

        // Vanilla SpawnEggItemBehavior keeps the egg when nothing spawned.
        if ctx
            .world
            .spawn_creature(mob, CreatureSpawnReason::DispenseEgg, None)
        {
            item.decrement(1);
        }

        ctx.world
            .sync_world_event(WorldEvent::SoundDispenserDispense, *ctx.position, 0);
    }

    fn dispense_snowball(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let _ = item.split(1);
        let entity = Entity::new(
            ctx.world.clone(),
            Self::projectile_spawn_position(ctx),
            &EntityType::SNOWBALL,
        );
        let snowball = SnowballEntity::new(entity);
        Self::launch_thrown(
            ctx,
            &snowball.thrown,
            Self::DEFAULT_PROJECTILE_POWER,
            Self::DEFAULT_PROJECTILE_UNCERTAINTY,
        );
        Self::finish_projectile_launch(
            ctx,
            Arc::new(snowball),
            WorldEvent::SoundDispenserProjectileLaunch,
        );
    }

    fn dispense_egg(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let projectile = item.split(1);
        let entity = Entity::new(
            ctx.world.clone(),
            Self::projectile_spawn_position(ctx),
            &EntityType::EGG,
        );
        let egg = EggEntity::new(entity);
        egg.set_item_stack(projectile);
        Self::launch_thrown(
            ctx,
            &egg.thrown,
            Self::DEFAULT_PROJECTILE_POWER,
            Self::DEFAULT_PROJECTILE_UNCERTAINTY,
        );
        Self::finish_projectile_launch(
            ctx,
            Arc::new(egg),
            WorldEvent::SoundDispenserProjectileLaunch,
        );
    }

    /// Implements `ExperienceBottleItem.asProjectile` and its dispenser configuration
    /// (`ExperienceBottleItem.java:44-53`): create a thrown experience bottle and use half
    /// the default projectile uncertainty with 1.25 times the default projectile power.
    fn dispense_experience_bottle(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let _ = item.split(1);
        let entity = Entity::new(
            ctx.world.clone(),
            Self::projectile_spawn_position(ctx).add(&Vector3::new(0.0, 0.1, 0.0)),
            &EntityType::EXPERIENCE_BOTTLE,
        );
        let bottle = ExperienceBottleEntity::new(entity);
        Self::launch_thrown(
            ctx,
            &bottle.thrown,
            Self::EXPERIENCE_BOTTLE_PROJECTILE_POWER,
            Self::EXPERIENCE_BOTTLE_PROJECTILE_UNCERTAINTY,
        );
        Self::finish_projectile_launch(
            ctx,
            Arc::new(bottle),
            WorldEvent::SoundDispenserProjectileLaunch,
        );
    }

    fn dispense_splash_potion(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let projectile = item.split(1);
        let entity = Entity::new(
            ctx.world.clone(),
            Self::projectile_spawn_position(ctx),
            &EntityType::SPLASH_POTION,
        );
        let potion = SplashPotionEntity::new(entity);
        potion.set_item_stack(projectile);
        Self::launch_thrown(
            ctx,
            &potion.thrown,
            Self::POTION_PROJECTILE_POWER,
            Self::POTION_PROJECTILE_UNCERTAINTY,
        );
        Self::finish_projectile_launch(
            ctx,
            Arc::new(potion),
            WorldEvent::SoundDispenserProjectileLaunch,
        );
    }

    fn dispense_lingering_potion(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let projectile = item.split(1);
        let entity = Entity::new(
            ctx.world.clone(),
            Self::projectile_spawn_position(ctx),
            &EntityType::LINGERING_POTION,
        );
        let potion = LingeringPotionEntity::new(entity);
        potion.set_item_stack(projectile);
        Self::launch_thrown(
            ctx,
            &potion.thrown,
            Self::POTION_PROJECTILE_POWER,
            Self::POTION_PROJECTILE_UNCERTAINTY,
        );
        Self::finish_projectile_launch(
            ctx,
            Arc::new(potion),
            WorldEvent::SoundDispenserProjectileLaunch,
        );
    }

    fn dispense_fire_charge(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let _ = item.split(1);
        // `FireChargeItem.createDispenseConfig` (FireChargeItem.java:80-86) positions the
        // fireball with `DispenserBlock.getDispensePosition(source, 1.0, Vec3.ZERO)`: a full
        // block along the facing, not the generic 0.7 of `projectile_spawn_position`.
        let spawn_pos = ctx
            .position
            .to_centered_f64()
            .add(&(to_normal(ctx.facing) * 1.0));
        let entity = Entity::new(ctx.world.clone(), spawn_pos, &EntityType::SMALL_FIREBALL);
        let facing = to_normal(ctx.facing);
        let dir = Vector3::new(
            triangle(&mut rng(), facing.x, 0.114_850_000_000_000_01),
            triangle(&mut rng(), facing.y, 0.114_850_000_000_000_01),
            triangle(&mut rng(), facing.z, 0.114_850_000_000_000_01),
        )
        .normalize();
        // `FireChargeItem.asProjectile` only sets the direction (FireChargeItem.java:64-73): the
        // fireball starts slow and accelerates.
        let fireball = SmallFireballEntity::new_directional(entity, dir);
        let len = dir.horizontal_length();
        fireball.get_entity().set_rotation(
            dir.x.atan2(dir.z) as f32 * 57.295_776,
            dir.y.atan2(len) as f32 * 57.295_776,
        );
        Self::finish_projectile_launch(ctx, Arc::new(fireball), WorldEvent::SoundBlazeFireball);
    }

    fn dispense_firework_rocket(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        // `asProjectile` launches `itemStack.copyWithCount(1)`, so the rocket keeps its
        // Fireworks component (flight duration and explosions).
        let stack = item.split(1);
        let facing = to_normal(ctx.facing);
        // `FireworkRocketItem.getEntityJustOutsideOfBlockPos` (FireworkRocketItem.java:92-95)
        // is the block centre pushed 0.5000099999997474 along the facing, with no vertical
        // offset at all.
        let position = ctx
            .position
            .to_centered_f64()
            .add(&(facing * Self::FIREWORK_JUST_OUTSIDE_OF_BLOCK));
        let entity = Entity::new(ctx.world.clone(), position, &EntityType::FIREWORK_ROCKET);
        let rocket = FireworkRocketEntity::new_dispensed(entity, &stack);

        // `FireworkRocketEntity` does not expose its inner projectile, so replicate
        // `ThrownItemEntity::set_velocity` here.
        let deviation = 0.017_227_5 * Self::FIREWORK_PROJECTILE_UNCERTAINTY;
        // No `+ 0.1` Y bias: see `launch_thrown`.
        let velocity = Vector3::new(facing.x, facing.y, facing.z)
            .normalize()
            .add_raw(
                triangle(&mut rng(), 0.0, deviation),
                triangle(&mut rng(), 0.0, deviation),
                triangle(&mut rng(), 0.0, deviation),
            )
            .multiply(
                Self::FIREWORK_PROJECTILE_POWER,
                Self::FIREWORK_PROJECTILE_POWER,
                Self::FIREWORK_PROJECTILE_POWER,
            );
        let rocket_entity = rocket.get_entity();
        rocket_entity.set_velocity(velocity);
        rocket_entity.set_rotation(
            velocity.x.atan2(velocity.z) as f32 * 57.295_776,
            velocity.y.atan2(velocity.horizontal_length()) as f32 * 57.295_776,
        );

        Self::finish_projectile_launch(ctx, Arc::new(rocket), WorldEvent::SoundFireworkShoot);
    }

    fn dispense_empty_bucket(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) {
        let front = Self::target_position(ctx);
        let Some(filled) = try_pickup_fluid_at(ctx.world, front, false) else {
            Self::drop_item(ctx, item);
            return;
        };

        Self::consume_with_remainder(ctx, dispenser, item, ItemStack::new(1, filled));
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
    }

    /// Places `stack` into the first empty slot, returning it back if every slot is occupied.
    /// The slot currently being dispensed from still holds its pre-dispense stack, so it is
    /// never considered free.
    fn add_to_first_free_slot(
        dispenser: &DispenserBlockEntity,
        stack: ItemStack,
    ) -> Option<ItemStack> {
        let mut items = dispenser
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in items.iter_mut() {
            if slot.is_empty() {
                *slot = stack;
                dispenser.mark_dirty();
                return None;
            }
        }
        Some(stack)
    }

    fn dispense_filled_bucket(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let front = Self::target_position(ctx);

        // TODO: Spawn the stored entity for axolotl/fish/tadpole buckets, like the player path.
        let emptied = if should_evaporate_in_nether(item.item, ctx.world) {
            play_bucket_evaporation(ctx.world, &front.to_f64());
            true
        } else {
            try_place_filled_bucket(
                ctx.world,
                item.item,
                *ctx.position,
                ctx.facing.to_block_direction(),
                false,
            )
            .is_some()
        };

        if emptied {
            *item = ItemStack::new(1, &Item::BUCKET);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else {
            Self::drop_item(ctx, item);
        }
    }

    fn dispense_flint_and_steel(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let front = Self::target_position(ctx);
        let front_block = ctx.world.get_block(&front);

        let ignited = if front_block == &Block::TNT {
            TNTBlock::prime(ctx.world, &front)
        } else {
            Ignition::ignite_block(
                |world: Arc<World>, pos: BlockPos, new_state_id: BlockStateId| {
                    world.set_block_state(&pos, new_state_id, BlockFlags::NOTIFY_ALL);
                },
                ctx.world,
                front,
                front,
                front_block,
            )
        };

        if ignited {
            // `damage_item` already consumes the tool from the stack when it breaks.
            let _ = item.damage_item(1);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail);
        }
    }

    /// Vanilla `DispenseItemBehavior`'s carved-pumpkin behavior
    /// (DispenseItemBehavior.java:249-265): when the target block is empty and placing a
    /// carved pumpkin there would complete a golem (`CarvedPumpkinBlock.canSpawnGolem`,
    /// CarvedPumpkinBlock.java:59-63), place the default state with update flag 3, fire
    /// `BLOCK_PLACE` and consume the stack - the resulting `onPlace` spawns the golem. On
    /// failure vanilla falls back to equipping the pumpkin as head armor
    /// (`EquipmentDispenseItemBehavior.dispenseEquipment`); the shared equipment behavior
    /// handles that fallback (`EquipmentDispenseItemBehavior.java:17-34`).
    fn dispense_carved_pumpkin(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let target = Self::target_position(ctx);
        if ctx.world.get_block_state(&target).is_air()
            && CarvedPumpkinBlock::can_spawn_golem(ctx.world, &target)
        {
            let _ = item.split(1);
            ctx.world.set_block_state(
                &target,
                Block::CARVED_PUMPKIN.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            emit_game_event(
                ctx.world,
                &GameEvent::BlockPlace,
                target.to_centered_f64(),
                &GameEventContext::none(),
            );
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else if Self::dispense_equipment(ctx, item) {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail);
        }
    }

    /// Vanilla `DispenseItemBehavior`'s wither-skull behavior
    /// (`DispenseItemBehavior.java:229-247`) places the skull, turned with
    /// `RotationSegment.convertToSegment(direction)`, only when `WitherSkullBlock.canSpawnMob`
    /// accepts the target. `check_spawn` runs through `placed()` from `set_block_state`.
    fn dispense_wither_skull(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let target = Self::target_position(ctx);
        if ctx.world.get_block_state(&target).is_air() && can_spawn_wither(ctx.world, &target, item)
        {
            item.decrement(1);
            let mut props = SkeletonSkullLikeProperties::default(&Block::WITHER_SKELETON_SKULL);
            props.rotation = to_rotation16(ctx.facing);
            ctx.world.set_block_state(
                &target,
                props.to_state_id(&Block::WITHER_SKELETON_SKULL),
                BlockFlags::NOTIFY_ALL,
            );
            emit_game_event(
                ctx.world,
                &GameEvent::BlockPlace,
                target.to_centered_f64(),
                &GameEventContext::none(),
            );
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else if Self::dispense_equipment(ctx, item) {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail);
        }
    }

    fn dispense_honeycomb(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        let front = Self::target_position(ctx);
        let front_block = ctx.world.get_block(&front);

        if try_wax_block(ctx.world, front, front_block).is_some() {
            item.decrement(1);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail);
        }
    }

    /// Vanilla `MinecartDispenseItemBehavior.execute` (`MinecartDispenseItemBehavior.java`): only a
    /// rail in front of the dispenser, or below the air in front of it, takes the minecart.
    fn dispense_minecart(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        fn rail_is_ascending(world: &Arc<World>, pos: &BlockPos) -> Option<bool> {
            let (block, state_id) = world.get_block_and_state_id(pos);
            if !block.has_tag(&tag::Block::MINECRAFT_RAILS) {
                return None;
            }
            Some(if PoweredRailLikeProperties::handles_block_id(block.id) {
                PoweredRailLikeProperties::from_state_id(state_id)
                    .shape
                    .is_ascending()
            } else {
                RailLikeProperties::from_state_id(state_id)
                    .shape
                    .is_ascending()
            })
        }

        let target = Self::target_position(ctx);
        let height = if let Some(ascending) = rail_is_ascending(ctx.world, &target) {
            if ascending { 0.6 } else { 0.1 }
        } else if ctx.world.get_block_state(&target).is_air()
            && let Some(ascending) = rail_is_ascending(ctx.world, &target.down())
        {
            if ascending && ctx.facing != Facing::Down {
                -0.4
            } else {
                -0.9
            }
        } else {
            return false;
        };

        let entity_type = MinecartItem::item_to_entity(item.item);
        let _ = item.split(1);

        let normal = to_normal(ctx.facing);
        let center = ctx.position.to_centered_f64();
        let spawn_pos = Vector3::new(
            normal.x.mul_add(1.125, center.x),
            f64::from(ctx.position.0.y) + normal.y + height,
            normal.z.mul_add(1.125, center.z),
        );

        let entity = Entity::new(ctx.world.clone(), spawn_pos, entity_type);
        ctx.world
            .spawn_entity(Arc::new(MinecartEntity::new(entity)));

        // `MinecartDispenseItemBehavior` only overrides `playSound`; the smoke still plays.
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        true
    }

    fn dispense_shears(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        if Self::shear_beehive(ctx) || Self::shear_entity_in_front(ctx) {
            // `damage_item` already consumes the tool from the stack when it breaks.
            let _ = item.damage_item(1);
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        } else {
            Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserFail);
        }
    }

    /// `ShearsDispenseItemBehavior.tryShearBeehive`.
    fn shear_beehive(ctx: &DispenseContext<'_>) -> bool {
        let target = Self::target_position(ctx);
        let (block, state_id) = ctx.world.get_block_and_state_id(&target);
        if !Self::is_full_beehive(block, state_id) {
            return false;
        }

        ctx.world
            .play_block_sound(Sound::BlockBeehiveShear, SoundCategory::Blocks, target);
        beehive::drop_honeycomb(ctx.world, &target);
        beehive::release_bees_and_reset_honey_level(
            ctx.world,
            block,
            &target,
            state_id,
            None,
            BeeReleaseStatus::BeeReleased,
        );
        emit_game_event(
            ctx.world,
            &GameEvent::Shear,
            target.to_centered_f64(),
            &GameEventContext::none(),
        );
        true
    }

    /// `ShearsDispenseItemBehavior.tryShearEntity`. Only sheep and snow golems are covered: the
    /// other `Shearable`s have no shearing that works without a player yet.
    fn shear_entity_in_front(ctx: &DispenseContext<'_>) -> bool {
        let target = Self::target_position(ctx);

        for entity in ctx
            .world
            .get_entities_at_box(&BoundingBox::from_block(&target))
        {
            if entity
                .get_entity()
                .shear_off_all_leash_connections(SoundCategory::Blocks)
            {
                return true;
            }
            if !entity.get_entity().is_alive() {
                continue;
            }
            if let Some(sheep) = entity.cast_any().downcast_ref::<SheepEntity>()
                && sheep.ready_for_shearing()
            {
                sheep.shear(ctx.world);
            } else if let Some(golem) = entity.cast_any().downcast_ref::<SnowGolemEntity>()
                && golem.ready_for_shearing()
            {
                golem.shear(ctx.world);
            } else {
                continue;
            }
            emit_game_event(
                ctx.world,
                &GameEvent::Shear,
                target.to_centered_f64(),
                &GameEventContext::none(),
            );
            return true;
        }

        false
    }

    fn is_full_beehive(block: &Block, state_id: BlockStateId) -> bool {
        block.has_tag(&tag::Block::MINECRAFT_BEEHIVES)
            && BeeNestLikeProperties::from_state_id(state_id).honey_level >= MAX_HONEY_LEVELS
    }

    /// The glass bottle behavior of `DispenseItemBehavior.java`: honey from a full hive, else a
    /// water bottle from water. Returns `false` when there is nothing to fill it with.
    fn dispense_glass_bottle(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> bool {
        let target = Self::target_position(ctx);
        let (block, state_id) = ctx.world.get_block_and_state_id(&target);

        let filled = if Self::is_full_beehive(block, state_id) {
            beehive::release_bees_and_reset_honey_level(
                ctx.world,
                block,
                &target,
                state_id,
                None,
                BeeReleaseStatus::BeeReleased,
            );
            ItemStack::new(1, &Item::HONEY_BOTTLE)
        } else if ctx.world.get_fluid(&target).matches_type(&Fluid::WATER) {
            water_bottle()
        } else {
            return false;
        };

        // `takeLiquid` emits FLUID_PICKUP at the dispenser itself.
        emit_game_event(
            ctx.world,
            &GameEvent::FluidPickup,
            ctx.position.to_centered_f64(),
            &GameEventContext::none(),
        );
        Self::consume_with_remainder(ctx, dispenser, item, filled);
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        true
    }

    /// The potion behavior of `DispenseItemBehavior.java`: a water bottle turns the block in front
    /// into mud. Particles, sound and game event are placed at the dispenser, as in vanilla.
    fn dispense_water_bottle(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
    ) -> bool {
        let target = Self::target_position(ctx);
        if !ctx
            .world
            .get_block(&target)
            .has_tag(&tag::Block::MINECRAFT_CONVERTABLE_TO_MUD)
        {
            return false;
        }

        for _ in 0..5 {
            ctx.world.spawn_particle(
                Vector3::new(
                    f64::from(ctx.position.0.x) + rng().random::<f64>(),
                    f64::from(ctx.position.0.y + 1),
                    f64::from(ctx.position.0.z) + rng().random::<f64>(),
                ),
                Vector3::new(0.0, 0.0, 0.0),
                1.0,
                1,
                Particle::Splash,
            );
        }
        ctx.world
            .play_block_sound(Sound::ItemBottleEmpty, SoundCategory::Blocks, *ctx.position);
        emit_game_event(
            ctx.world,
            &GameEvent::FluidPlace,
            ctx.position.to_centered_f64(),
            &GameEventContext::none(),
        );
        ctx.world
            .set_block_state(&target, Block::MUD.default_state.id, BlockFlags::NOTIFY_ALL);

        Self::consume_with_remainder(ctx, dispenser, item, ItemStack::new(1, &Item::GLASS_BOTTLE));
        Self::play_dispense_effects(ctx, WorldEvent::SoundDispenserDispense);
        true
    }

    /// The glowstone behavior of `DispenseItemBehavior.java`: `None` if there is no respawn anchor
    /// in front, otherwise whether it could still be charged.
    fn dispense_glowstone(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> Option<bool> {
        let target = Self::target_position(ctx);
        let (block, state_id) = ctx.world.get_block_and_state_id(&target);
        if block != &Block::RESPAWN_ANCHOR {
            return None;
        }
        if RespawnAnchorLikeProperties::from_state_id(state_id).charges
            >= RespawnAnchorBlock::MAX_CHARGES
        {
            return Some(false);
        }

        RespawnAnchorBlock::charge(ctx.world, &target, state_id, None);
        item.decrement(1);
        Some(true)
    }

    /// Vanilla `ShulkerBoxDispenseBehavior.execute`, which goes through `BlockItem.place`
    /// (`BlockItem.java:51-98`) with a `DirectionalPlaceContext`.
    fn dispense_shulker_box(ctx: &DispenseContext<'_>, item: &mut ItemStack) -> bool {
        let Some(block) = Block::from_item_id(item.item.id) else {
            return false;
        };

        let target = Self::target_position(ctx);
        let (replaced_block, replaced_state) = ctx.world.get_block_and_state(&target);
        if !can_replace_with_other_block(replaced_block, replaced_state)
            || BlockRegistry::has_blocking_entity_in_box(
                ctx.world,
                &BoundingBox::from_block(&target),
            )
        {
            return false;
        }

        let mut props = EndRodLikeProperties::default(block);
        props.facing = if ctx.world.get_block_state(&target.down()).is_air() {
            ctx.facing
        } else {
            Facing::Up
        };

        // Outside the build height nothing is placed, and the box must keep its contents.
        if !ctx.world.set_block_state_if(
            &target,
            replaced_state.id,
            props.to_state_id(block),
            BlockFlags::NOTIFY_ALL,
        ) {
            return false;
        }
        // The contents travel with the item; there is no player who could use op-only data.
        let _ = ctx
            .world
            .apply_block_entity_item_components(&target, item, false);

        let (sound, volume, pitch) = block_item_place_sound(block);
        ctx.world.play_sound_fine(
            sound,
            SoundCategory::Blocks,
            &target.to_centered_f64(),
            volume,
            pitch,
        );
        emit_game_event(
            ctx.world,
            &GameEvent::BlockPlace,
            target.to_centered_f64(),
            &GameEventContext::none(),
        );
        item.decrement(1);
        true
    }

    /// Vanilla `DefaultDispenseItemBehavior.consumeWithRemainder`.
    fn consume_with_remainder(
        ctx: &DispenseContext<'_>,
        dispenser: &DispenserBlockEntity,
        item: &mut ItemStack,
        remainder: ItemStack,
    ) {
        item.decrement(1);
        if item.is_empty() {
            *item = remainder;
        } else if let Some(rest) = Self::add_to_first_free_slot(dispenser, remainder) {
            Self::eject_item(ctx, rest);
        }
    }

    fn drop_item(ctx: &DispenseContext<'_>, item: &mut ItemStack) {
        Self::drop_item_with_sound(ctx, item, WorldEvent::SoundDispenserDispense);
    }

    fn drop_item_with_sound(ctx: &DispenseContext<'_>, item: &mut ItemStack, sound: WorldEvent) {
        let drop_item = item.split(1);
        Self::eject_item(ctx, drop_item);
        Self::play_dispense_effects(ctx, sound);
    }

    fn eject_item(ctx: &DispenseContext<'_>, stack: ItemStack) {
        let facing = to_normal(ctx.facing);
        let mut position = ctx.position.to_centered_f64().add(&(facing * 0.7));

        position.y -= match ctx.facing {
            Facing::Up | Facing::Down => 0.125,
            _ => 0.15625,
        };

        let entity = Entity::new(ctx.world.clone(), position, &EntityType::ITEM);
        let rd = rng().random::<f64>().mul_add(0.1, 0.2);

        let velocity = Vector3::new(
            triangle(&mut rng(), facing.x * rd, 0.017_227_5 * 6.),
            triangle(&mut rng(), 0.2, 0.017_227_5 * 6.),
            triangle(&mut rng(), facing.z * rd, 0.017_227_5 * 6.),
        );

        // `DefaultDispenseItemBehavior.spawnItem` never calls `setDefaultPickUpDelay`, so a
        // dispensed stack is pickable immediately.
        let item_entity = Arc::new(ItemEntity::new_with_velocity(entity, stack, velocity, 0));
        ctx.world.spawn_entity(item_entity);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{DispenseContext, DispenserBlock, to_normal};
    use crate::world::World;
    use crate::world::game_event::{GameEventContext, GameEventListener, PositionSource};
    use crate::world::test_support::test_server;
    use pumpkin_data::block_properties::Facing;
    use pumpkin_data::game_event::GameEvent;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_data::tag::{self, Taggable};
    use pumpkin_util::math::position::BlockPos;
    use pumpkin_util::math::vector3::Vector3;

    /// `BlockItem.place` (`BlockItem.java:67-69`) fails before the item is consumed when the
    /// block cannot be set.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shulker_box_is_kept_when_it_cannot_be_placed() {
        let (_directory, _server, world) = test_server().await;
        let top = world.dimension.min_y + world.dimension.height - 1;
        for (y, placed) in [(top, false), (top - 1, true)] {
            let position = BlockPos::new(2, y, 2);
            let ctx = DispenseContext {
                world: &world,
                position: &position,
                facing: Facing::Up,
            };
            let mut item = ItemStack::new(1, &Item::SHULKER_BOX);
            assert_eq!(
                DispenserBlock::dispense_shulker_box(&ctx, &mut item),
                placed
            );
            assert_eq!(item.is_empty(), placed);
        }
    }

    struct RecordingListener {
        pos: BlockPos,
        seen: Arc<Mutex<Vec<GameEvent>>>,
    }

    impl GameEventListener for RecordingListener {
        fn listener_source(&self) -> PositionSource {
            PositionSource::Block(self.pos)
        }

        fn listener_radius(&self) -> i32 {
            16
        }

        fn checks_vibration_occlusion(&self) -> bool {
            false
        }

        fn handle_game_event(
            &self,
            _world: &Arc<World>,
            event: &GameEvent,
            _context: &GameEventContext,
            _source_position: Vector3<f64>,
        ) -> bool {
            self.seen.lock().unwrap().push(*event);
            true
        }
    }

    /// Vanilla `DispenseItemBehavior`'s TNT behavior calls
    /// `level.gameEvent(null, GameEvent.ENTITY_PLACE, target)` (`DispenseItemBehavior.java:215`),
    /// which reaches vibration listeners (warden/sculk), not only plugin `GenericGameEvent`s.
    #[tokio::test(flavor = "multi_thread")]
    async fn dispensing_tnt_notifies_game_event_listeners() {
        let (_directory, _server, world) = test_server().await;
        let position = BlockPos::new(2, world.dimension.min_y + 2, 2);
        let target = BlockPos::new(2, world.dimension.min_y + 3, 2);
        let seen = Arc::new(Mutex::new(Vec::new()));
        world.register_game_event_listener(Arc::new(RecordingListener {
            pos: target,
            seen: Arc::clone(&seen),
        }));
        let ctx = DispenseContext {
            world: &world,
            position: &position,
            facing: Facing::Up,
        };
        let mut item = ItemStack::new(1, &Item::TNT);
        DispenserBlock::dispense_tnt(&ctx, &mut item);
        assert_eq!(*seen.lock().unwrap(), vec![GameEvent::EntityPlace]);
    }

    /// `DispenserBlock.getDefaultDispenseMethod` checks the swallowable item tag
    /// (`DispenserBlock.java:108-124`) before choosing `SulfurCubeBlockDispenseItemBehavior`
    /// (`SulfurCubeBlockDispenseItemBehavior.java:14-28`).
    #[test]
    fn sulfur_cube_dispense_items_use_the_special_behavior_tag() {
        assert!(Item::TNT.has_tag(&tag::Item::MINECRAFT_SULFUR_CUBE_SWALLOWABLE));
        assert!(!Item::DIAMOND.has_tag(&tag::Item::MINECRAFT_SULFUR_CUBE_SWALLOWABLE));
    }

    /// `Projectile.shoot` (Projectile.java:208-219) normalizes the raw direction before adding
    /// the uncertainty term, and `ProjectileDispenseBehavior.execute`
    /// (ProjectileDispenseBehavior.java:30-39) feeds it `direction.getStep{X,Y,Z}()` unmodified.
    /// With the old `+ 0.1` Y bias a downward-facing dispenser aimed at `(0, -0.9, 0)`, which
    /// normalizes to itself and so fired straight down only by accident of the sign; a
    /// north-facing one aimed measurably upward.
    #[test]
    fn dispensed_projectile_direction_has_no_vertical_bias() {
        for facing in [
            Facing::North,
            Facing::East,
            Facing::South,
            Facing::West,
            Facing::Up,
            Facing::Down,
        ] {
            let normal = to_normal(facing);
            let normalized = normal.normalize();
            assert!(
                (normalized.x - normal.x).abs() < 1e-9
                    && (normalized.y - normal.y).abs() < 1e-9
                    && (normalized.z - normal.z).abs() < 1e-9,
                "facing {facing:?} must aim exactly along its axis"
            );
        }
    }

    /// `FireworkRocketItem.getEntityJustOutsideOfBlockPos` (FireworkRocketItem.java:92-95):
    /// block centre plus `0.5000099999997474 * step`, and nothing else.
    #[test]
    fn firework_spawns_just_outside_the_dispenser_face() {
        let centre = Vector3::new(10.5, 64.5, -3.5);
        let offset = DispenserBlock::FIREWORK_JUST_OUTSIDE_OF_BLOCK;
        assert!((offset - 0.500_009_999_999_747_4).abs() < 1e-12);

        let up = centre.add(&(to_normal(Facing::Up) * offset));
        assert!((up.x - centre.x).abs() < 1e-12);
        assert!((up.z - centre.z).abs() < 1e-12);
        assert!((up.y - (centre.y + offset)).abs() < 1e-12);

        let north = centre.add(&(to_normal(Facing::North) * offset));
        assert!(
            (north.y - centre.y).abs() < 1e-12,
            "no vertical offset is applied"
        );
        assert!((north.z - (centre.z - offset)).abs() < 1e-12);
    }
}

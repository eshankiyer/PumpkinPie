use std::{pin::Pin, sync::Arc};

use crate::{
    block::blocks::campfire::CampfireBlock,
    block::blocks::candles::CandleBlock,
    block::entities::sign::DyeColor,
    entity::EntityBase,
    entity::passive::{
        salmon::{SalmonEntity, SalmonVariant},
        tropical_fish::{Pattern, TropicalFishEntity},
    },
    entity::player::Player,
    entity::r#type::from_type,
    entity::{ageable::AgeableMob, mob::sulfur_cube::SulfurCubeEntity},
    item::{ItemBehaviour, ItemMetadata},
};
use pumpkin_data::{
    Block, BlockDirection, BlockStateId,
    data_component::DataComponent,
    data_component_impl::{
        DataComponentImpl, SalmonSizeImpl, TropicalFishBaseColorImpl, TropicalFishPatternColorImpl,
        TropicalFishPatternImpl,
    },
    dimension::Dimension,
    entity::EntityType,
    fluid::Fluid,
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    tag::Taggable,
};
use pumpkin_util::{
    GameMode,
    math::{position::BlockPos, vector3::Vector3},
};
use pumpkin_world::{inventory::Inventory, tick::TickPriority, world::BlockFlags};
use uuid::Uuid;

use crate::world::World;

pub struct EmptyBucketItem;
pub struct FilledBucketItem;
pub struct MilkBucketItem;

impl ItemMetadata for EmptyBucketItem {
    fn ids() -> Box<[u16]> {
        [Item::BUCKET.id].into()
    }
}

impl ItemMetadata for FilledBucketItem {
    fn ids() -> Box<[u16]> {
        [
            Item::WATER_BUCKET.id,
            Item::LAVA_BUCKET.id,
            Item::POWDER_SNOW_BUCKET.id,
            Item::AXOLOTL_BUCKET.id,
            Item::COD_BUCKET.id,
            Item::SALMON_BUCKET.id,
            Item::TROPICAL_FISH_BUCKET.id,
            Item::PUFFERFISH_BUCKET.id,
            Item::TADPOLE_BUCKET.id,
            Item::SULFUR_CUBE_BUCKET.id,
        ]
        .into()
    }
}

impl ItemMetadata for MilkBucketItem {
    fn ids() -> Box<[u16]> {
        [Item::MILK_BUCKET.id].into()
    }
}

fn get_start_and_end_pos(player: &Player) -> (Vector3<f64>, Vector3<f64>) {
    let start_pos = player.eye_position();
    let (yaw, pitch) = player.rotation();
    let (yaw_rad, pitch_rad) = (f64::from(yaw.to_radians()), f64::from(pitch.to_radians()));
    let block_interaction_range = 4.5; // This is not the same as the block_interaction_range in the
    // player entity.
    let direction = Vector3::new(
        -yaw_rad.sin() * pitch_rad.cos() * block_interaction_range,
        -pitch_rad.sin() * block_interaction_range,
        pitch_rad.cos() * yaw_rad.cos() * block_interaction_range,
    );

    let end_pos = start_pos.add(&direction);
    (start_pos, end_pos)
}

pub(crate) fn waterlogged_check(block: &Block, state: BlockStateId) -> Option<bool> {
    if block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_SLABS)
        && !crate::block::blocks::slabs::can_place_liquid(block, state)
    {
        return None;
    }
    block.properties(state).and_then(|properties| {
        properties
            .to_props()
            .into_iter()
            .find(|p| p.0 == "waterlogged")
            .map(|(_, value)| value == "true")
    })
}

pub(crate) fn is_waterlogged(block: &Block, state: BlockStateId) -> bool {
    waterlogged_check(block, state).unwrap_or(false)
}

pub(crate) fn set_waterlogged(
    block: &Block,
    state: BlockStateId,
    waterlogged: bool,
) -> BlockStateId {
    let Some(props) = block.properties(state) else {
        return state;
    };
    let original_props = &props.to_props();
    let waterlogged = waterlogged.to_string();
    let props: Vec<(&str, &str)> = original_props
        .iter()
        .map(|(key, value)| {
            if *key == "waterlogged" {
                ("waterlogged", waterlogged.as_str())
            } else {
                (*key, *value)
            }
        })
        .collect();
    block.from_properties(&props).to_state_id(block)
}

/// `limit_creative_stack_size` is vanilla's `ItemUtils.createFilledResult`'s
/// `limitCreativeStackSize` flag (`ItemUtils.java:16-25`): only the plain fluid-fill path
/// passes `true`. `Bucketable.bucketMobPickup` always passes `false`
/// (`Bucketable.java:86`), so catching a mob never dedups against an existing stack.
async fn give_player_bucket_item(
    player: &Player,
    mut item_stack: ItemStack,
    limit_creative_stack_size: bool,
) {
    let item = item_stack.item;
    let is_creative = player.gamemode.load() == GameMode::Creative;
    if limit_creative_stack_size && is_creative {
        let inventory = player.inventory.main_inventory.read().await;
        for i in 0..inventory.len() {
            if player.inventory.main_inventory.read().await[i].item.id == item.id {
                return;
            }
        }
        player
            .inventory
            .insert_stack_anywhere(&mut item_stack)
            .await;
    } else if is_creative {
        // `ItemStack.consume` (ItemStack.java:1082-1084) is a no-op for infinite-materials
        // players, so a creative player's held bucket is never shrunk or replaced here --
        // only the new item is granted.
        player
            .inventory
            .offer_or_drop_stack(item_stack, player)
            .await;
    } else {
        let item_stack = ItemStack::new(1, item);
        let mut held_stack = player.inventory.held_item().await;

        if held_stack.item_count == 1 {
            player.inventory.set_held_item(item_stack).await;
        } else {
            held_stack.decrement(1);
            player.inventory.set_held_item(held_stack).await;
            player
                .inventory
                .offer_or_drop_stack(item_stack, player)
                .await;
        }
    }
}

/// Tries to pick up powder snow, a waterlogged block, or a fluid source block at `block_pos`,
/// returning the matching filled bucket item on success.
pub(crate) async fn try_pickup_fluid_at(
    world: &Arc<World>,
    block_pos: BlockPos,
    user_is_creative: bool,
) -> Option<&'static Item> {
    let (block, state) = world.get_block_and_state_id(&block_pos);

    if block == &Block::POWDER_SNOW {
        world
            .break_block(
                &block_pos,
                None,
                BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
            )
            .await;
        return Some(&Item::POWDER_SNOW_BUCKET);
    }

    // `BubbleColumnBlock.pickupBlock` (`BubbleColumnBlock.java:203-206`): the only other
    // vanilla `BucketPickup` implementor; picking up a bubble column replaces it with air
    // and yields a water bucket. The column below reconciles through its neighbour update.
    if block == &Block::BUBBLE_COLUMN {
        world
            .set_block_state(
                &block_pos,
                Block::AIR.default_state.id,
                BlockFlags::NOTIFY_NEIGHBORS,
            )
            .await;
        return Some(&Item::WATER_BUCKET);
    }

    if is_waterlogged(block, state)
        && (block != &Block::BARRIER
            || crate::block::blocks::barrier::can_pickup_liquid(user_is_creative))
    {
        let state_id = set_waterlogged(block, state, false);
        world
            .set_block_state(&block_pos, state_id, BlockFlags::NOTIFY_NEIGHBORS)
            .await;
        world.schedule_fluid_tick(&Fluid::WATER, block_pos, 5, TickPriority::Normal);
        return Some(&Item::WATER_BUCKET);
    }

    if state == Block::LAVA.default_state.id || state == Block::WATER.default_state.id {
        world
            .break_block(&block_pos, None, BlockFlags::NOTIFY_NEIGHBORS)
            .await;
        world
            .set_block_state(
                &block_pos,
                Block::AIR.default_state.id,
                BlockFlags::NOTIFY_NEIGHBORS,
            )
            .await;
        return Some(if state == Block::LAVA.default_state.id {
            &Item::LAVA_BUCKET
        } else {
            &Item::WATER_BUCKET
        });
    }

    None
}

/// Returns the bucket item obtained and the position of the block actually acted on
/// (needed for `GameEvent::FluidPickup`, which vanilla emits at that exact position --
/// `BucketItem.java:77` -- not always `block_pos` itself, since the waterlogged-neighbor
/// branch below acts on `target_pos` instead).
async fn try_pickup_bucket_item(
    world: &Arc<World>,
    block_pos: BlockPos,
    direction: BlockDirection,
    user_is_creative: bool,
) -> Option<(&'static Item, BlockPos)> {
    if let Some(item) = try_pickup_fluid_at(world, block_pos, user_is_creative).await {
        return Some((item, block_pos));
    }

    let target_pos = block_pos.offset(direction.to_offset());
    let (block, state) = world.get_block_and_state_id(&target_pos);
    if waterlogged_check(block, state).is_some()
        && (block != &Block::BARRIER
            || crate::block::blocks::barrier::can_pickup_liquid(user_is_creative))
    {
        let state_id = set_waterlogged(block, state, false);
        world
            .set_block_state(&target_pos, state_id, BlockFlags::NOTIFY_NEIGHBORS)
            .await;
        world.schedule_fluid_tick(&Fluid::WATER, target_pos, 5, TickPriority::Normal);
        return Some((&Item::WATER_BUCKET, target_pos));
    }

    None
}

pub(crate) fn should_evaporate_in_nether(item: &Item, world: &World) -> bool {
    item.id != Item::LAVA_BUCKET.id
        && item.id != Item::POWDER_SNOW_BUCKET.id
        && !holds_no_fluid(item)
        && world.dimension == Dimension::THE_NETHER
}

/// Whether this bucket's `content` is `Fluids.EMPTY`, which so far is true only of the sulfur
/// cube bucket (`Items.java:1275-1279`).
///
/// `MobBucketItem.emptyContents` (`MobBucketItem.java:61-68`) short-circuits for such a bucket:
/// it plays the empty sound and reports success without ever reaching `BucketItem.emptyContents`,
/// so no fluid is placed and the water-evaporates branch is never taken either. The mob is still
/// spawned afterwards by `checkExtraContent` (`BucketItem.java:60-61`).
pub(crate) const fn holds_no_fluid(item: &Item) -> bool {
    item.id == Item::SULFUR_CUBE_BUCKET.id
}

/// Returns the aquatic entity carried by a vanilla mob bucket.
///
/// The bucket's `bucket_entity_data` component is currently an opaque marker in
/// Pumpkin, so entity-specific NBT (such as a custom name or tropical-fish
/// variant) cannot yet be restored here.  Spawning the correct base entity is
/// still required after the water has been successfully placed.
const fn mob_bucket_entity_type(item: &Item) -> Option<&'static EntityType> {
    match item.id {
        id if id == Item::AXOLOTL_BUCKET.id => Some(&EntityType::AXOLOTL),
        id if id == Item::COD_BUCKET.id => Some(&EntityType::COD),
        id if id == Item::SALMON_BUCKET.id => Some(&EntityType::SALMON),
        id if id == Item::TROPICAL_FISH_BUCKET.id => Some(&EntityType::TROPICAL_FISH),
        id if id == Item::PUFFERFISH_BUCKET.id => Some(&EntityType::PUFFERFISH),
        id if id == Item::TADPOLE_BUCKET.id => Some(&EntityType::TADPOLE),
        // `Items.java:1275-1279`: `MobBucketItem(EntityTypes.SULFUR_CUBE, Fluids.EMPTY, ...)`.
        id if id == Item::SULFUR_CUBE_BUCKET.id => Some(&EntityType::SULFUR_CUBE),
        _ => None,
    }
}

/// Reverse of `mob_bucket_entity_type`: the filled bucket item obtained by catching
/// this species with an empty bucket.
const fn bucket_item_for_entity_type(entity_type: &EntityType) -> Option<&'static Item> {
    match entity_type.id {
        id if id == EntityType::AXOLOTL.id => Some(&Item::AXOLOTL_BUCKET),
        id if id == EntityType::COD.id => Some(&Item::COD_BUCKET),
        id if id == EntityType::SALMON.id => Some(&Item::SALMON_BUCKET),
        id if id == EntityType::TROPICAL_FISH.id => Some(&Item::TROPICAL_FISH_BUCKET),
        id if id == EntityType::PUFFERFISH.id => Some(&Item::PUFFERFISH_BUCKET),
        id if id == EntityType::TADPOLE.id => Some(&Item::TADPOLE_BUCKET),
        // `SulfurCube.getBucketItemStack` (`SulfurCube.java:207-210`); the mob implements
        // `Bucketable` (`SulfurCube.java:80`) and is caught through the shared
        // `Bucketable.bucketMobPickup` path (`SulfurCube.java:474`).
        id if id == EntityType::SULFUR_CUBE.id => Some(&Item::SULFUR_CUBE_BUCKET),
        _ => None,
    }
}

/// Vanilla `Bucketable.getPickupSound` per species (Axolotl/Tadpole have their own
/// sound, the four fish species all share `item.bucket.fill_fish`).
const fn pickup_sound_for_entity_type(entity_type: &EntityType) -> Option<Sound> {
    match entity_type.id {
        id if id == EntityType::AXOLOTL.id => Some(Sound::ItemBucketFillAxolotl),
        id if id == EntityType::TADPOLE.id => Some(Sound::ItemBucketFillTadpole),
        id if id == EntityType::COD.id
            || id == EntityType::SALMON.id
            || id == EntityType::TROPICAL_FISH.id
            || id == EntityType::PUFFERFISH.id =>
        {
            Some(Sound::ItemBucketFillFish)
        }
        // `SulfurCube.getPickupSound` (`SulfurCube.java:163-166`).
        id if id == EntityType::SULFUR_CUBE.id => Some(Sound::ItemBucketFillSulfurCube),
        _ => None,
    }
}

const fn mob_bucket_empty_sound(item: &Item) -> Option<Sound> {
    match item.id {
        id if id == Item::AXOLOTL_BUCKET.id => Some(Sound::ItemBucketEmptyAxolotl),
        id if id == Item::TADPOLE_BUCKET.id => Some(Sound::ItemBucketEmptyTadpole),
        id if id == Item::COD_BUCKET.id
            || id == Item::SALMON_BUCKET.id
            || id == Item::TROPICAL_FISH_BUCKET.id
            || id == Item::PUFFERFISH_BUCKET.id =>
        {
            Some(Sound::ItemBucketEmptyFish)
        }
        // `Items.java:1275-1279`: `SoundEvents.BUCKET_EMPTY_SULFUR_CUBE`.
        id if id == Item::SULFUR_CUBE_BUCKET.id => Some(Sound::ItemBucketEmptySulfurCube),
        _ => None,
    }
}

/// Vanilla `BucketItem#emptyContents` evaporation branch:
/// `level.playSound(user, pos, FIRE_EXTINGUISH, BLOCKS, 0.5F, 2.6F + (rnd - rnd) * 0.8F)`,
/// i.e. at the target block, for everyone nearby except the acting player.
fn play_bucket_evaporation_by_player(world: &Arc<World>, player: &Player, pos: BlockPos) {
    world.play_sound_raw_expect(
        player,
        Sound::BlockFireExtinguish as u16,
        SoundCategory::Blocks,
        &block_center(pos),
        0.5,
        (rand::random::<f32>() - rand::random::<f32>()).mul_add(0.8, 2.6),
    );
}

/// Same sound without an acting player, for dispensers.
pub(crate) fn play_bucket_evaporation(world: &Arc<World>, position: &Vector3<f64>) {
    world.play_sound_raw(
        Sound::BlockFireExtinguish as u16,
        SoundCategory::Blocks,
        position,
        0.5,
        (rand::random::<f32>() - rand::random::<f32>()).mul_add(0.8, 2.6),
    );
}

fn block_center(pos: BlockPos) -> Vector3<f64> {
    Vector3::new(
        f64::from(pos.0.x) + 0.5,
        f64::from(pos.0.y) + 0.5,
        f64::from(pos.0.z) + 0.5,
    )
}

/// Vanilla `BucketItem#playEmptySound`: `BUCKET_EMPTY_LAVA` for lava, `BUCKET_EMPTY` otherwise,
/// `SoundSource.BLOCKS`, volume 1.0, pitch 1.0. Mob buckets override it with their own sound and
/// `SolidBucketItem` uses its own place sound, so neither goes through here.
const fn bucket_empty_sound(item: &Item) -> Option<Sound> {
    if item.id == Item::LAVA_BUCKET.id {
        Some(Sound::ItemBucketEmptyLava)
    } else if item.id == Item::WATER_BUCKET.id {
        Some(Sound::ItemBucketEmpty)
    } else {
        None
    }
}

/// Vanilla `BucketItem#use` plays `BucketPickup#getPickupSound` through `Player#playSound`, i.e.
/// `SoundSource.PLAYERS`, volume 1.0, pitch 1.0, at the player, for everyone except the player.
/// Sounds come from `WaterFluid#getPickupSound`, `LavaFluid#getPickupSound` and
/// `PowderSnowBlock#getPickupSound`.
const fn bucket_fill_sound(filled: &Item) -> Option<Sound> {
    if filled.id == Item::WATER_BUCKET.id {
        Some(Sound::ItemBucketFill)
    } else if filled.id == Item::LAVA_BUCKET.id {
        Some(Sound::ItemBucketFillLava)
    } else if filled.id == Item::POWDER_SNOW_BUCKET.id {
        Some(Sound::ItemBucketFillPowderSnow)
    } else {
        None
    }
}

/// `TropicalFish.applyImplicitComponents`/`get`: reads back each independently present
/// pattern/base/pattern-color component a bucket picked up a tropical fish saved
/// (`TropicalFish.java:166-197, 200-206`). Vanilla applies every present component separately;
/// absent components therefore remain at the freshly spawned fish's values.
///
/// A bucket with no fish data (e.g. from `/give`) returns `None` here and leaves the freshly
/// spawned fish at whatever `TropicalFishEntity::new` rolled. This matches vanilla:
/// `EntityType.create` (EntityType.java:200-204) always calls `finalizeSpawn` -- which for
/// `TropicalFish` unconditionally rolls the 90/10 variant regardless of spawn reason -- and only
/// *afterward* does `MobBucketItem.spawn`'s `postSpawnConfig` (EntityType.java:207-209)
/// overwrite it from `BUCKET_ENTITY_DATA` if present, so a variant-less bucket also produces a
/// random vanilla fish, not `DEFAULT_VARIANT`.
fn read_tropical_fish_variant(
    stack: &ItemStack,
) -> Option<(Option<Pattern>, Option<DyeColor>, Option<DyeColor>)> {
    let pattern = stack
        .get_data_component::<TropicalFishPatternImpl>()
        .map(|value| Pattern::from_name(&value.value));
    let base_color = stack
        .get_data_component::<TropicalFishBaseColorImpl>()
        .map(|value| DyeColor::from(value.value.as_ref()));
    let pattern_color = stack
        .get_data_component::<TropicalFishPatternColorImpl>()
        .map(|value| DyeColor::from(value.value.as_ref()));
    (pattern.is_some() || base_color.is_some() || pattern_color.is_some()).then_some((
        pattern,
        base_color,
        pattern_color,
    ))
}

/// Fish variant data a filled bucket carries (`saveToBucketTag` components).
enum BucketVariant {
    Tropical(Option<Pattern>, Option<DyeColor>, Option<DyeColor>),
    Salmon(SalmonVariant),
}

async fn try_place_powder_snow(
    world: &Arc<World>,
    pos: BlockPos,
    direction: BlockDirection,
) -> bool {
    let state = world.get_block_state(&pos);
    let target_pos = if state.replaceable() {
        pos
    } else {
        pos.offset(direction.to_offset())
    };
    let target_state = world.get_block_state(&target_pos);
    if !target_state.is_air() && !target_state.is_liquid() && !target_state.replaceable() {
        return false;
    }
    world
        .set_block_state(
            &target_pos,
            Block::POWDER_SNOW.default_state.id,
            BlockFlags::NOTIFY_NEIGHBORS,
        )
        .await;
    true
}

pub(crate) async fn try_place_filled_bucket(
    world: &Arc<World>,
    item: &Item,
    pos: BlockPos,
    direction: BlockDirection,
    user_is_creative: bool,
) -> Option<BlockPos> {
    let (block, state) = world.get_block_and_state(&pos);
    if item.id == Item::POWDER_SNOW_BUCKET.id {
        return try_place_powder_snow(world, pos, direction)
            .await
            .then_some(pos.offset(direction.to_offset()));
    }

    if block == &Block::BARRIER
        && item.id == Item::WATER_BUCKET.id
        && crate::block::blocks::barrier::can_place_liquid(state.id, user_is_creative)
    {
        let state_id = set_waterlogged(block, state.id, true);
        world
            .set_block_state(&pos, state_id, BlockFlags::NOTIFY_NEIGHBORS)
            .await;
        world.schedule_fluid_tick(&Fluid::WATER, pos, 5, TickPriority::Normal);
        return Some(pos);
    }

    if is_waterlogged(block, state.id)
        && item.id == Item::WATER_BUCKET.id
        && (block != &Block::BARRIER
            || crate::block::blocks::barrier::can_place_liquid(state.id, user_is_creative))
    {
        let state_id = set_waterlogged(block, state.id, true);
        world
            .set_block_state(&pos, state_id, BlockFlags::NOTIFY_NEIGHBORS)
            .await;
        world.schedule_fluid_tick(&Fluid::WATER, pos, 5, TickPriority::Normal);
        return Some(pos);
    }

    let target_pos = pos.offset(direction.to_offset());
    let (block, state) = world.get_block_and_state(&target_pos);

    if waterlogged_check(block, state.id).is_some()
        && (block != &Block::BARRIER
            || crate::block::blocks::barrier::can_place_liquid(state.id, user_is_creative))
    {
        if item.id == Item::LAVA_BUCKET.id {
            return None;
        }
        if item.id == Item::WATER_BUCKET.id
            && (block == &Block::CAMPFIRE || block == &Block::SOUL_CAMPFIRE)
            && CampfireBlock::place_liquid(world, &target_pos, block, state.id, &Fluid::WATER).await
        {
            return Some(target_pos);
        }
        if item.id == Item::WATER_BUCKET.id
            && block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_CANDLES)
            && CandleBlock::place_liquid(world, &target_pos, block, state.id, &Fluid::WATER).await
        {
            return Some(target_pos);
        }
        let state_id = set_waterlogged(block, state.id, true);
        world
            .set_block_state(&target_pos, state_id, BlockFlags::NOTIFY_NEIGHBORS)
            .await;
        world.schedule_fluid_tick(&Fluid::WATER, target_pos, 5, TickPriority::Normal);
        return Some(target_pos);
    }

    // `BucketItem.emptyContents` (`BucketItem.java:114,140-146`): `canBeReplaced(fluid)` is
    // `replaceable || !solid` (`BlockBehaviour.java:268-270`); a replaceable non-liquid block
    // (grass, flowers, snow layers, torches...) is destroyed with drops before the fluid goes in.
    let may_replace = state.replaceable() || !state.is_solid();
    if state.is_air() || may_replace {
        if may_replace && !state.is_air() && !state.is_liquid() {
            world
                .break_block(&target_pos, None, BlockFlags::NOTIFY_NEIGHBORS)
                .await;
        }
        world
            .set_block_state(
                &target_pos,
                if item.id == Item::LAVA_BUCKET.id {
                    Block::LAVA.default_state.id
                } else {
                    Block::WATER.default_state.id
                },
                BlockFlags::NOTIFY_NEIGHBORS,
            )
            .await;
        return Some(target_pos);
    }

    None
}

async fn spawn_mob_bucket_entity(
    world: &Arc<World>,
    item: &Item,
    pos: BlockPos,
    player: Option<Arc<Player>>,
    user: &Player,
    evaporated: bool,
    bucket_variant: Option<BucketVariant>,
) {
    let Some(entity_type) = mob_bucket_entity_type(item) else {
        return;
    };

    // MobBucketItem.checkExtraContent adds its entity at the successfully
    // filled fluid block, rather than at the clicked block.
    let spawn_pos = Vector3::new(
        f64::from(pos.0.x) + 0.5,
        f64::from(pos.0.y) + 0.5,
        f64::from(pos.0.z) + 0.5,
    );
    let entity = from_type(entity_type, spawn_pos, world, Uuid::new_v4());
    // `AbstractFish.removeWhenFarAway` keeps entities released from a mob bucket.
    // Pumpkin models that state with the shared persistence flag.
    entity
        .get_entity()
        .persistence_required
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // `TropicalFish.saveToBucketTag`/`applyImplicitComponents`: restore the exact caught
    // variant instead of leaving the fresh (random-rolled) one from construction.
    match bucket_variant {
        Some(BucketVariant::Tropical(pattern, base_color, pattern_color)) => {
            if let Some(fish) = entity.cast_any().downcast_ref::<TropicalFishEntity>() {
                fish.set_variant(
                    pattern.unwrap_or_else(|| fish.pattern()),
                    base_color.unwrap_or_else(|| fish.base_color()),
                    pattern_color.unwrap_or_else(|| fish.pattern_color()),
                );
            }
        }
        // `Salmon.applyImplicitComponent`: SALMON_SIZE overrides the `finalizeSpawn` roll.
        Some(BucketVariant::Salmon(variant)) => {
            if let Some(salmon) = entity.cast_any().downcast_ref::<SalmonEntity>() {
                salmon.set_variant(variant);
            }
        }
        None => {}
    }
    if entity_type.id == EntityType::SULFUR_CUBE.id
        && let Some(cube) = entity.cast_any().downcast_ref::<SulfurCubeEntity>()
    {
        // SulfurCube.java:159-161 (`setFromBucket`): entities released from a mob bucket retain
        // the from-bucket marker.
        cube.set_from_bucket(true);
    }
    world.spawn_entity(entity).await;
    // Vanilla `MobBucketItem#playEmptySound`: `level.playSound(user, pos, emptySound, NEUTRAL,
    // 1.0F, 1.0F)`. `emptyContents` returns from the evaporation branch before reaching it, while
    // `checkExtraContent` still spawns the mob, so an evaporated mob bucket is silent.
    if !evaporated && let Some(sound) = mob_bucket_empty_sound(item) {
        world.play_sound_raw_expect(
            user,
            sound as u16,
            SoundCategory::Neutral,
            &spawn_pos,
            1.0,
            1.0,
        );
    }

    // MobBucketItem.checkExtraContent, line 37: level.gameEvent(user, GameEvent.ENTITY_PLACE, pos)
    if let Some(player) = player {
        crate::world::game_event::emit_game_event(
            world,
            pumpkin_data::game_event::GameEvent::EntityPlace,
            Vector3::new(
                f64::from(pos.0.x) + 0.5,
                f64::from(pos.0.y) + 0.5,
                f64::from(pos.0.z) + 0.5,
            ),
            crate::world::game_event::GameEventContext::of_entity(player),
        )
        .await;
    }
}

impl ItemBehaviour for EmptyBucketItem {
    fn normal_use<'a>(
        &'a self,
        _block: &'a Item,
        player: &'a Player,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let world = player.world();
            let (start_pos, end_pos) = get_start_and_end_pos(player);

            let checker = async |pos: &BlockPos, world_inner: &Arc<World>| {
                let state_id = world_inner.get_block_state_id(pos);

                let block = Block::from_state_id(state_id);

                if state_id == Block::AIR.default_state.id {
                    return false;
                }

                (block.id != Block::WATER.id && block.id != Block::LAVA.id)
                    || ((block.id == Block::WATER.id && state_id == Block::WATER.default_state.id)
                        || (block.id == Block::LAVA.id && state_id == Block::LAVA.default_state.id))
            };

            let Some((block_pos, direction)) = world.raycast(start_pos, end_pos, checker).await
            else {
                return;
            };

            // `BucketItem.use` (`BucketItem.java:57`) gates the pickup path too, on
            // `Level.mayInteract` (spawn protection) and `Player.mayUseItemAt`.
            if let Some(server) = world.server.upgrade()
                && player
                    .is_under_spawn_protection(&server, &world, &block_pos)
                    .await
            {
                return;
            }
            if !world
                .worldborder
                .lock()
                .await
                .contains_block(block_pos.0.x, block_pos.0.z)
            {
                return;
            }
            let held_stack = player.inventory().held_item().await;
            let held_stack = if held_stack.item.id == Item::BUCKET.id {
                held_stack
            } else {
                player.inventory().off_hand_item().await
            };
            if !player
                .may_use_item_at(
                    &block_pos.offset(direction.to_offset()),
                    direction,
                    &held_stack,
                )
                .await
            {
                return;
            }

            let Some((item, acted_pos)) = try_pickup_bucket_item(
                &world,
                block_pos,
                direction,
                player.gamemode.load() == GameMode::Creative,
            )
            .await
            else {
                return;
            };

            if let Some(server) = world.server.upgrade()
                && let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
            {
                let mut event =
                    crate::plugin::api::events::player::player_bucket::PlayerBucketFillEvent::new(
                        player_arc,
                        block_pos,
                        item.registry_key.to_string(),
                    );
                server.plugin_manager.fire(&server, &mut event).await;
                if event.cancelled {
                    return;
                }
            }

            // BucketItem.java:77: level.gameEvent(player, GameEvent.FLUID_PICKUP, pos)
            if let Some(player_arc) = world.get_player_by_id(player.get_entity().entity_id) {
                crate::world::game_event::emit_game_event(
                    &world,
                    pumpkin_data::game_event::GameEvent::FluidPickup,
                    Vector3::new(
                        f64::from(acted_pos.0.x) + 0.5,
                        f64::from(acted_pos.0.y) + 0.5,
                        f64::from(acted_pos.0.z) + 0.5,
                    ),
                    crate::world::game_event::GameEventContext::of_entity(player_arc),
                )
                .await;
            }

            if let Some(sound) = bucket_fill_sound(item) {
                world.play_sound_raw_expect(
                    player,
                    sound as u16,
                    SoundCategory::Players,
                    &player.position(),
                    1.0,
                    1.0,
                );
            }

            give_player_bucket_item(player, ItemStack::new(1, item), true).await;
        })
    }

    fn use_on_entity<'a>(
        &'a self,
        _item: &'a mut ItemStack,
        player: &'a Player,
        entity: Arc<dyn EntityBase>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let entity_type = entity.get_entity().entity_type;
            let Some(bucket_item) = bucket_item_for_entity_type(entity_type) else {
                return;
            };
            let is_alive = entity
                .get_living_entity()
                .is_some_and(|living| living.health.load() > 0.0);
            if !is_alive {
                return;
            }

            if entity_type.id == EntityType::SULFUR_CUBE.id
                && let Some(cube) = entity.cast_any().downcast_ref::<SulfurCubeEntity>()
                && (cube.is_baby() || cube.is_primed())
            {
                // SulfurCube.mobInteract (`SulfurCube.java:436-452`): a baby falls through to
                // `super.mobInteract` and a primed cube returns PASS; only an unprimed adult
                // reaches `Bucketable.bucketMobPickup`.
                return;
            }

            if entity_type.id == EntityType::SULFUR_CUBE.id
                && let Some(cube) = entity.cast_any().downcast_ref::<SulfurCubeEntity>()
                && !cube.can_be_picked_from_inside().await
            {
                // SulfurCube.java:928-930 (`canBePickedFromInside`): carrying an item blocks
                // empty-bucket capture.
                return;
            }

            if let Some(sound) = pickup_sound_for_entity_type(entity_type) {
                player.world().play_sound(
                    sound,
                    SoundCategory::Neutral,
                    &entity.get_entity().pos.load(),
                );
            }

            // `TropicalFish.saveToBucketTag` (TropicalFish.java:200-206): copies the pattern
            // and both colors onto the bucket item as data components so re-emptying it
            // restores the exact same variant instead of a fresh random roll.
            let components = entity
                .cast_any()
                .downcast_ref::<TropicalFishEntity>()
                .map_or_else(
                    || {
                        // `Salmon.saveToBucketTag` (Salmon.java:107-111): SALMON_SIZE copied
                        // from the salmon's variant.
                        entity
                            .cast_any()
                            .downcast_ref::<SalmonEntity>()
                            .map_or_else(Vec::new, |salmon| {
                                vec![(
                                    DataComponent::SalmonSize,
                                    Some(
                                        SalmonSizeImpl {
                                            value: salmon.variant().name().into(),
                                        }
                                        .to_dyn(),
                                    ),
                                )]
                            })
                    },
                    |fish| {
                        vec![
                            (
                                DataComponent::TropicalFishPattern,
                                Some(
                                    TropicalFishPatternImpl {
                                        value: fish.pattern().name().into(),
                                    }
                                    .to_dyn(),
                                ),
                            ),
                            (
                                DataComponent::TropicalFishBaseColor,
                                Some(
                                    TropicalFishBaseColorImpl {
                                        value: String::from(fish.base_color()).into(),
                                    }
                                    .to_dyn(),
                                ),
                            ),
                            (
                                DataComponent::TropicalFishPatternColor,
                                Some(
                                    TropicalFishPatternColorImpl {
                                        value: String::from(fish.pattern_color()).into(),
                                    }
                                    .to_dyn(),
                                ),
                            ),
                        ]
                    },
                );
            let bucket_stack = ItemStack::new_with_component(1, bucket_item, components);

            give_player_bucket_item(player, bucket_stack, false).await;
            player.world().remove_entity(entity.as_ref()).await;
        })
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for FilledBucketItem {
    #[expect(clippy::too_many_lines)]
    fn normal_use<'a>(
        &'a self,
        item: &'a Item,
        player: &'a Player,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let world = player.world();

            // Read off the caught variant before the held stack is overwritten below.
            let bucket_variant = if item.id == Item::TROPICAL_FISH_BUCKET.id {
                let held_stack = player.inventory.held_item().await;
                read_tropical_fish_variant(&held_stack).map(|(pattern, base, pattern_color)| {
                    BucketVariant::Tropical(pattern, base, pattern_color)
                })
            } else if item.id == Item::SALMON_BUCKET.id {
                let held_stack = player.inventory.held_item().await;
                held_stack
                    .get_data_component::<SalmonSizeImpl>()
                    .map(|value| BucketVariant::Salmon(SalmonVariant::from_name(&value.value)))
            } else {
                None
            };

            let (start_pos, end_pos) = get_start_and_end_pos(player);
            let checker = async |pos: &BlockPos, world_inner: &Arc<World>| {
                let state_id = world_inner.get_block_state_id(pos);
                if Fluid::from_state_id(state_id).is_some() {
                    return false;
                }
                state_id != Block::AIR.default_state.id
            };

            let Some((pos, direction)) = world.raycast(start_pos, end_pos, checker).await else {
                return;
            };

            // `BucketItem.use` checks `Player.mayUseItemAt` for the adjacent placement
            // position (`BucketItem.java:54-60`).
            let placement_pos = pos.offset(direction.to_offset());
            if let Some(server) = world.server.upgrade()
                && player
                    .is_under_spawn_protection(&server, &world, &pos)
                    .await
            {
                return;
            }
            if !world
                .worldborder
                .lock()
                .await
                .contains_block(pos.0.x, pos.0.z)
            {
                return;
            }
            let held_stack = player.inventory().held_item().await;
            let permission_stack = if held_stack.item.id == item.id {
                held_stack
            } else {
                player.inventory().off_hand_item().await
            };
            if !player
                .may_use_item_at(&placement_pos, direction, &permission_stack)
                .await
            {
                return;
            }

            let player_arc = world.get_player_by_id(player.get_entity().entity_id);

            // BucketItem.emptyContents: the water-evaporates branch still returns true (a
            // successful use), it just skips placing the fluid -- checkExtraContent (which
            // spawns the bucketed mob) still runs afterward. Pumpkin previously returned
            // early here, silently losing both the water AND the mob for a mob bucket used
            // in the Nether.
            let evaporated = should_evaporate_in_nether(item, &world);
            let placed_pos = if holds_no_fluid(item) {
                // `MobBucketItem.emptyContents` (`MobBucketItem.java:61-68`) returns before any
                // placement for a `Fluids.EMPTY` bucket. `BucketItem.use` (`BucketItem.java:59`)
                // only prefers the clicked block itself for a water bucket in a liquid
                // container, so the mob lands on the face that was clicked.
                pos.offset(direction.to_offset())
            } else if evaporated {
                play_bucket_evaporation_by_player(&world, player, pos);
                pos
            } else {
                let Some(placed_pos) = try_place_filled_bucket(
                    &world,
                    item,
                    pos,
                    direction,
                    player.gamemode.load() == GameMode::Creative,
                )
                .await
                else {
                    return;
                };
                placed_pos
            };

            // BucketItem.playEmptySound / SolidBucketItem.emptyContents: both call
            // level.gameEvent(user, GameEvent.FLUID_PLACE, pos) (BucketItem.java:157,
            // SolidBucketItem.java, emptyContents) -- but the evaporation branch returns
            // before either is reached (BucketItem.java:122-130), so no fluid was actually
            // placed and no event fires. MobBucketItem also overrides playEmptySound
            // (MobBucketItem.java:42-44) without that call, so mob buckets (axolotl/fish/
            // tadpole/etc.) must not emit FLUID_PLACE here either.
            if !evaporated
                && mob_bucket_entity_type(item).is_none()
                && let Some(player_arc) = player_arc.clone()
            {
                crate::world::game_event::emit_game_event(
                    &world,
                    pumpkin_data::game_event::GameEvent::FluidPlace,
                    Vector3::new(
                        f64::from(placed_pos.0.x) + 0.5,
                        f64::from(placed_pos.0.y) + 0.5,
                        f64::from(placed_pos.0.z) + 0.5,
                    ),
                    crate::world::game_event::GameEventContext::of_entity(player_arc),
                )
                .await;
            }

            if let Some(server) = world.server.upgrade()
                && let Some(player_arc) = world.get_player_by_uuid(player.gameprofile.id)
            {
                let mut event =
                    crate::plugin::api::events::player::player_bucket::PlayerBucketEmptyEvent::new(
                        player_arc,
                        pos,
                        item.registry_key.to_string(),
                    );
                server.plugin_manager.fire(&server, &mut event).await;
            }

            if !evaporated && let Some(sound) = bucket_empty_sound(item) {
                world.play_sound_raw_expect(
                    player,
                    sound as u16,
                    SoundCategory::Blocks,
                    &block_center(placed_pos),
                    1.0,
                    1.0,
                );
            }

            spawn_mob_bucket_entity(
                &world,
                item,
                placed_pos,
                player_arc,
                player,
                evaporated,
                bucket_variant,
            )
            .await;
            if player.gamemode.load() != GameMode::Creative {
                let item_stack = ItemStack::new(1, &Item::BUCKET);
                player
                    .inventory
                    .set_stack(player.inventory.get_selected_slot().into(), item_stack)
                    .await;
            }
        })
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for MilkBucketItem {
    fn normal_use<'a>(
        &'a self,
        _item: &'a Item,
        player: &'a Player,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let stack = player.inventory().held_item().await;
            player
                .living_entity
                .set_active_hand(pumpkin_util::Hand::Right, stack, 32)
                .await;
        })
    }

    fn on_stopped_using<'a>(
        &'a self,
        _stack: &'a ItemStack,
        _player: &'a Player,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    fn get_use_duration(&self) -> i32 {
        32
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mob_buckets_map_to_their_vanilla_entity_types() {
        let cases = [
            (&Item::AXOLOTL_BUCKET, &EntityType::AXOLOTL),
            (&Item::COD_BUCKET, &EntityType::COD),
            (&Item::SALMON_BUCKET, &EntityType::SALMON),
            (&Item::TROPICAL_FISH_BUCKET, &EntityType::TROPICAL_FISH),
            (&Item::PUFFERFISH_BUCKET, &EntityType::PUFFERFISH),
            (&Item::TADPOLE_BUCKET, &EntityType::TADPOLE),
            (&Item::SULFUR_CUBE_BUCKET, &EntityType::SULFUR_CUBE),
        ];

        for (bucket, entity_type) in cases {
            assert_eq!(mob_bucket_entity_type(bucket), Some(entity_type));
        }
        assert_eq!(mob_bucket_entity_type(&Item::WATER_BUCKET), None);
        assert_eq!(mob_bucket_entity_type(&Item::LAVA_BUCKET), None);
    }

    #[test]
    fn sulfur_cube_bucket_round_trips_and_holds_no_fluid() {
        // `SulfurCube.getBucketItemStack` (`SulfurCube.java:207-210`).
        assert_eq!(
            bucket_item_for_entity_type(&EntityType::SULFUR_CUBE).map(|item| item.id),
            Some(Item::SULFUR_CUBE_BUCKET.id)
        );
        // `SulfurCube.getPickupSound` (`SulfurCube.java:163-166`).
        assert_eq!(
            pickup_sound_for_entity_type(&EntityType::SULFUR_CUBE),
            Some(Sound::ItemBucketFillSulfurCube)
        );
        // `Items.java:1275-1279`: the only mob bucket built with `Fluids.EMPTY`.
        assert!(holds_no_fluid(&Item::SULFUR_CUBE_BUCKET));
        assert!(!holds_no_fluid(&Item::AXOLOTL_BUCKET));
        assert!(!holds_no_fluid(&Item::WATER_BUCKET));
    }

    #[test]
    fn mob_buckets_use_vanilla_empty_sounds() {
        assert_eq!(
            mob_bucket_empty_sound(&Item::AXOLOTL_BUCKET),
            Some(Sound::ItemBucketEmptyAxolotl)
        );
        assert_eq!(
            mob_bucket_empty_sound(&Item::TADPOLE_BUCKET),
            Some(Sound::ItemBucketEmptyTadpole)
        );
        assert_eq!(
            mob_bucket_empty_sound(&Item::COD_BUCKET),
            Some(Sound::ItemBucketEmptyFish)
        );
        assert_eq!(mob_bucket_empty_sound(&Item::WATER_BUCKET), None);
    }

    #[test]
    fn tropical_fish_bucket_applies_components_independently() {
        // `TropicalFish.applyImplicitComponents` applies each present component independently
        // (`TropicalFish.java:177-181`), so a bucket carrying only a pattern must still be read.
        let stack = ItemStack::new_with_component(
            1,
            &Item::TROPICAL_FISH_BUCKET,
            vec![(
                DataComponent::TropicalFishPattern,
                Some(
                    TropicalFishPatternImpl {
                        value: "stripey".into(),
                    }
                    .to_dyn(),
                ),
            )],
        );
        let (pattern, base_color, pattern_color) =
            read_tropical_fish_variant(&stack).expect("the present pattern component is read");
        assert_eq!(pattern, Some(Pattern::Stripey));
        assert_eq!(base_color, None);
        assert_eq!(pattern_color, None);
    }
}
